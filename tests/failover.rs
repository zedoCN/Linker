use std::{
    collections::HashMap,
    fs,
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result};
use linker::{
    identity::Identity,
    mapping::{Compression, HostMapping},
    relay::{RelayLimits, RelayLink, RelayPath, quic_endpoint, serve_mixed, tls_server},
    relay_tls::ClientCredentials,
    room::{LinkQualityCause, LinkQualityState, RelayOptions, RelayPolicy, RoomGuest, RoomHost},
};
use rcgen::{
    CertificateParams, CertifiedKey, ExtendedKeyUsagePurpose, KeyPair, PKCS_ED25519,
    generate_simple_self_signed,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream, UdpSocket},
    sync::mpsc,
    task::JoinSet,
    time::{Instant, MissedTickBehavior, interval, sleep, timeout},
};

#[tokio::test]
async fn only_the_guest_with_degraded_or_blocked_udp_switches_transport() -> Result<()> {
    timeout(Duration::from_secs(45), async {
        let CertifiedKey { cert, signing_key } =
            generate_simple_self_signed(vec!["127.0.0.1".into()])?;
        let fixture = tempfile::tempdir()?;
        let cert_path = fixture.path().join("cert.pem");
        let key_path = fixture.path().join("key.pem");
        fs::write(&cert_path, cert.pem())?;
        fs::write(&key_path, signing_key.serialize_pem())?;
        let client_cert_path = fixture.path().join("client.pem");
        let client_key_path = fixture.path().join("client-key.pem");
        let mut params = CertificateParams::new(Vec::new())?;
        params
            .extended_key_usages
            .push(ExtendedKeyUsagePurpose::ClientAuth);
        let client_key = KeyPair::generate_for(&PKCS_ED25519)?;
        let client_cert = params.self_signed(&client_key)?;
        fs::write(&client_cert_path, client_cert.pem())?;
        fs::write(&client_key_path, client_key.serialize_pem())?;
        let tls = tls_server(&cert_path, &key_path, &[client_cert.der().clone()])?;
        let quic = quic_endpoint("127.0.0.1:0".parse()?, tls.clone())?;
        let tcp = TcpListener::bind("127.0.0.1:0").await?;
        let address = tcp.local_addr()?;
        let frontend = UdpSocket::bind(address).await?;
        let (observer, mut peers) = mpsc::unbounded_channel();
        let loss = Arc::new(Mutex::new(None));
        let proxy = tokio::spawn(udp_proxy(
            frontend,
            quic.local_addr()?,
            Arc::clone(&loss),
            observer,
        ));
        let relay = tokio::spawn(serve_mixed(quic.clone(), tcp, tls, RelayLimits::default()));

        let target = TcpListener::bind("127.0.0.1:0").await?;
        let target_address = target.local_addr()?;
        let game = tokio::spawn(echo_server(target));
        let udp_target = UdpSocket::bind("127.0.0.1:0").await?;
        let udp_address = udp_target.local_addr()?;
        let udp_game = tokio::spawn(async move {
            let mut packet = [0; 1024];
            while let Ok((size, source)) = udp_target.recv_from(&mut packet).await {
                let _ = udp_target.send_to(&packet[..size], source).await;
            }
        });
        let options = RelayOptions {
            trust: vec![cert.der().clone()],
            credentials: Some(Arc::new(ClientCredentials::load(
                &client_cert_path,
                &client_key_path,
            )?)),
            ..Default::default()
        };
        let relay_address = address.to_string();
        let host = RoomHost::open_mappings(
            Arc::new(Identity::generate()?),
            relay_address.clone(),
            vec![
                HostMapping::tcp(target_address),
                HostMapping::Udp {
                    target: udp_address,
                    max_payload: 1024,
                    idle_seconds: 10,
                    compression: Compression::Off,
                },
            ],
            None,
            options.clone(),
        )
        .await?;
        let host_peer = peers.recv().await.context("expected host UDP source")?;
        let invite = host.invitation()?.context("expected invite")?;
        let guest = RoomGuest::join_with(
            Arc::new(Identity::generate()?),
            &invite,
            0,
            RelayOptions {
                tcp_links: Some(2),
                ..options.clone()
            },
        )
        .await?;
        let blocked_peer = peers.recv().await.context("expected guest UDP source")?;
        assert_ne!(host_peer, blocked_peer);
        let healthy =
            RoomGuest::join_with(Arc::new(Identity::generate()?), &invite, 0, options.clone())
                .await?;
        let other_peer = peers
            .recv()
            .await
            .context("expected independent UDP source")?;
        assert_ne!(blocked_peer, other_peer);
        assert_eq!(host.link_snapshot().path, Some(RelayPath::Quic));
        assert_eq!(guest.link_snapshot().path, Some(RelayPath::Quic));
        let mut old_stream = TcpStream::connect(guest.address()).await?;
        echo(&mut old_stream, b"before fault").await?;
        let mut healthy_stream = TcpStream::connect(healthy.address()).await?;
        echo(&mut healthy_stream, b"healthy before").await?;
        let guest_udp = game_udp(&guest).await?;
        let healthy_udp = game_udp(&healthy).await?;
        tokio::try_join!(
            echo_datagram(&guest_udp, b"guest native"),
            echo_datagram(&healthy_udp, b"other guest native"),
        )?;
        let identity = guest.snapshot().id;

        *loss.lock().unwrap() = Some(UdpLoss {
            peer: blocked_peer,
            drop_every: 10,
            delay: Duration::ZERO,
            seen: [0; 2],
        });
        for sequence in 0u32..32 {
            echo(&mut old_stream, &sequence.to_be_bytes()).await?;
        }
        {
            let policy = loss.lock().unwrap();
            assert!(policy.as_ref().unwrap().seen.iter().all(|seen| *seen >= 10));
        }
        assert_eq!(guest.link_snapshot().path, Some(RelayPath::Quic));

        let host_epoch = host.link_snapshot().wire_epoch;
        let healthy_epoch = healthy.link_snapshot().wire_epoch;
        let original_epoch = guest.link_snapshot().wire_epoch;
        *loss.lock().unwrap() = Some(UdpLoss {
            peer: blocked_peer,
            drop_every: 20,
            delay: Duration::from_millis(12),
            seen: [0; 2],
        });
        let load = tokio::spawn(drive_udp_load(game_udp(&guest).await?));
        let mut queue_drops = 0;
        let first_window = timeout(Duration::from_secs(9), async {
            loop {
                queue_drops = queue_drops.max(guest.snapshot().counters.udp_send_full);
                let snapshot = guest.link_snapshot();
                if snapshot.quality.state == LinkQualityState::Degraded
                    && snapshot.quality.consecutive_windows == 1
                {
                    assert_eq!(snapshot.path, Some(RelayPath::Quic));
                    assert_eq!(snapshot.wire_epoch, original_epoch);
                    break snapshot.quality.window.unwrap();
                }
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .context("5% UDP loss at game load did not degrade QUIC")?;
        assert_eq!(first_window.cause, Some(LinkQualityCause::QuicLoss));
        assert_eq!(first_window.probe_timeouts, 0);
        assert!(first_window.sent_packets.unwrap() >= 200);
        assert!(first_window.loss_percent.unwrap() < 20.0);
        timeout(Duration::from_secs(7), async {
            loop {
                queue_drops = queue_drops.max(guest.snapshot().counters.udp_send_full);
                if guest.link_snapshot().path == Some(RelayPath::Tcp) {
                    break;
                }
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .context("sustained degraded QUIC did not switch to TCP/TLS")?;
        load.abort();
        println!("first degraded window: {first_window:?}, game queue drops: {queue_drops}");
        assert!(
            queue_drops > 0,
            "test did not reproduce game UDP queue pressure"
        );
        wait_for_echo(&guest, RelayPath::Tcp).await?;
        echo_datagram(&guest_udp, b"guest UDP on proactive TCP fallback").await?;
        let fallback = guest.link_snapshot();
        assert_ne!(fallback.wire_epoch, original_epoch);
        assert_eq!(fallback.tcp_links, Some(2));
        assert_eq!(fallback.quality.state, LinkQualityState::CoolingDown);
        assert!(
            fallback
                .reason
                .is_some_and(|reason| reason.contains("丢包"))
        );
        assert_eq!(host.link_snapshot().wire_epoch, host_epoch);
        assert_eq!(healthy.link_snapshot().wire_epoch, healthy_epoch);
        echo(&mut healthy_stream, b"healthy during degrade").await?;
        echo_datagram(&healthy_udp, b"healthy native during degrade").await?;
        assert_eq!(guest.snapshot().id, identity);
        assert!(peers.try_recv().is_err(), "QUIC re-opened during cooldown");

        *loss.lock().unwrap() = None;
        let mut fallback_stream = TcpStream::connect(guest.address()).await?;
        echo(&mut fallback_stream, b"TCP while cooling down").await?;
        timeout(Duration::from_secs(13), async {
            loop {
                let snapshot = guest.link_snapshot();
                if snapshot.quality.state == LinkQualityState::ProbingQuic
                    && snapshot.quality.consecutive_windows == 1
                {
                    assert_eq!(snapshot.wire_epoch, fallback.wire_epoch);
                    assert_eq!(snapshot.path, Some(RelayPath::Tcp));
                    break;
                }
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .context("Auto did not measure an alternate QUIC connection after cooldown")?;
        echo(
            &mut fallback_stream,
            b"TCP while QUIC is still being measured",
        )
        .await?;
        wait_for_echo(&guest, RelayPath::Quic).await?;
        echo_datagram(&guest_udp, b"guest UDP on recovered QUIC").await?;
        let restored = guest.link_snapshot();
        assert_ne!(restored.wire_epoch, original_epoch);
        assert_ne!(restored.wire_epoch, fallback.wire_epoch);
        assert!(
            restored
                .reason
                .is_some_and(|reason| reason.contains("持续稳定"))
        );
        assert_eq!(guest.snapshot().id, identity);
        assert_eq!(host.link_snapshot().wire_epoch, host_epoch);
        assert_eq!(healthy.link_snapshot().wire_epoch, healthy_epoch);
        let restored_peer = peers.try_recv().context("expected recovered QUIC source")?;
        assert!(
            peers.try_recv().is_err(),
            "an unaffected QUIC access reopened"
        );
        let mut old_stream = TcpStream::connect(guest.address()).await?;
        echo(&mut old_stream, b"QUIC after stable recovery").await?;

        let fault = Instant::now();
        *loss.lock().unwrap() = Some(UdpLoss {
            peer: restored_peer,
            drop_every: 1,
            delay: Duration::ZERO,
            seen: [0; 2],
        });
        timeout(Duration::from_secs(5), async {
            tokio::try_join!(
                async {
                    wait_for_echo(&guest, RelayPath::Tcp).await?;
                    println!("game TCP restored after {} ms", fault.elapsed().as_millis());
                    Ok::<_, anyhow::Error>(())
                },
                async {
                    loop {
                        if guest.link_snapshot().path == Some(RelayPath::Tcp)
                            && echo_datagram(&guest_udp, b"guest framed").await.is_ok()
                        {
                            println!("game UDP restored after {} ms", fault.elapsed().as_millis());
                            break Ok(());
                        }
                        sleep(Duration::from_millis(20)).await;
                    }
                },
            )
        })
        .await
        .context("TCP and UDP game probes did not recover within five seconds")??;
        guest.set_policy(RelayPolicy::TcpOnly);
        let tcp_only_started = Instant::now();
        assert_eq!(guest.snapshot().id, identity);
        assert!(guest.link_snapshot().reason.is_some());
        assert_eq!(host.link_snapshot().path, Some(RelayPath::Quic));
        echo(&mut healthy_stream, b"healthy after").await?;
        echo_datagram(&healthy_udp, b"other guest still native").await?;
        assert!(peers.try_recv().is_err(), "a healthy QUIC access reopened");
        timeout(Duration::from_secs(2), async {
            while !host.snapshot().iter().any(|member| {
                member.id == identity
                    && member.counters.remote_relay_path == Some(RelayPath::Tcp)
                    && member.counters.remote_relay_rtt_ms.is_some()
                    && member.counters.rtt_ms.is_some()
            }) {
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .context("host did not get the switched member's path and RTT")?;

        let mut closed = [0u8; 1];
        let ended = timeout(Duration::from_secs(1), old_stream.read(&mut closed)).await?;
        assert!(matches!(ended, Ok(0) | Err(_)));

        let healthy_id = healthy.snapshot().id;
        host.set_policy(RelayPolicy::TcpOnly);
        timeout(Duration::from_secs(3), async {
            while host.link_snapshot().path != Some(RelayPath::Tcp) {
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await?;
        wait_for_echo(&healthy, RelayPath::Quic)
            .await
            .context("guest did not rejoin using its existing QUIC access")?;
        assert_eq!(host.link_snapshot().path, Some(RelayPath::Tcp));
        assert_eq!(host.link_snapshot().tcp_links, Some(1));
        assert_eq!(healthy.snapshot().id, healthy_id);
        assert!(peers.try_recv().is_err(), "a guest QUIC access reopened");
        wait_for_echo(&guest, RelayPath::Tcp).await?;
        assert_eq!(guest.snapshot().id, identity);

        for path in [RelayPath::Quic, RelayPath::Tcp] {
            let without_cert = async {
                RelayLink::connect_on(&relay_address, &options.trust, None, path)
                    .await?
                    .probe()
                    .await
            };
            assert!(
                timeout(Duration::from_secs(2), without_cert)
                    .await?
                    .is_err()
            );
        }

        // Only the unauthenticated QUIC test above may open a new UDP source here.
        let _ = peers
            .try_recv()
            .context("expected unauthenticated QUIC source")?;
        sleep(Duration::from_secs(11).saturating_sub(tcp_only_started.elapsed())).await;
        assert_eq!(
            guest.link_snapshot().quality.state,
            LinkQualityState::Disabled
        );
        assert!(
            peers.try_recv().is_err(),
            "TCP-only mode opened a QUIC probe"
        );
        wait_for_echo(&guest, RelayPath::Tcp).await?;

        drop(healthy);
        drop(guest);
        drop(host);
        quic.close(0u8.into(), b"test done");
        relay.await?;
        proxy.abort();
        game.abort();
        udp_game.abort();
        Ok(())
    })
    .await?
}

async fn drive_udp_load(socket: UdpSocket) -> Result<()> {
    let mut tick = interval(Duration::from_micros(2_222));
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let payload = [7; 900];
    let mut echoed = [0; 1024];
    loop {
        tokio::select! {
            _ = tick.tick() => { socket.send(&payload).await?; }
            value = socket.recv(&mut echoed) => { value?; }
        }
    }
}

async fn game_udp(guest: &RoomGuest) -> Result<UdpSocket> {
    let socket = UdpSocket::bind("127.0.0.1:0").await?;
    socket.connect(guest.mappings()[1].address).await?;
    Ok(socket)
}

async fn echo_datagram(socket: &UdpSocket, payload: &[u8]) -> Result<()> {
    socket.send(payload).await?;
    let mut returned = [0; 1024];
    let size = timeout(Duration::from_millis(350), socket.recv(&mut returned)).await??;
    assert_eq!(&returned[..size], payload);
    Ok(())
}

async fn wait_for_echo(guest: &RoomGuest, path: RelayPath) -> Result<()> {
    timeout(Duration::from_secs(5), async {
        loop {
            if guest.link_snapshot().path == Some(path)
                && let Ok(mut socket) = TcpStream::connect(guest.address()).await
                && matches!(
                    timeout(
                        Duration::from_millis(350),
                        echo(&mut socket, b"after fallback")
                    )
                    .await,
                    Ok(Ok(()))
                )
            {
                break;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await?;
    Ok(())
}

async fn echo(socket: &mut TcpStream, data: &[u8]) -> Result<()> {
    socket.write_all(data).await?;
    let mut actual = vec![0; data.len()];
    socket.read_exact(&mut actual).await?;
    assert_eq!(data, actual);
    Ok(())
}

async fn echo_server(listener: TcpListener) {
    let mut tasks = JoinSet::new();
    while let Ok((socket, _)) = listener.accept().await {
        while tasks.try_join_next().is_some() {}
        tasks.spawn(async move {
            let (mut reader, mut writer) = socket.into_split();
            let _ = tokio::io::copy(&mut reader, &mut writer).await;
            let _ = writer.shutdown().await;
        });
    }
}

struct UdpLoss {
    peer: SocketAddr,
    drop_every: usize,
    delay: Duration,
    seen: [usize; 2],
}

fn packet_delay(
    loss: &Mutex<Option<UdpLoss>>,
    peer: SocketAddr,
    direction: usize,
) -> Option<Duration> {
    let mut rule = loss.lock().unwrap();
    if let Some(fault) = rule.as_mut()
        && fault.peer == peer
    {
        fault.seen[direction] += 1;
        return (!fault.seen[direction].is_multiple_of(fault.drop_every)).then_some(fault.delay);
    }
    Some(Duration::ZERO)
}

async fn udp_proxy(
    front: UdpSocket,
    backend: SocketAddr,
    loss: Arc<Mutex<Option<UdpLoss>>>,
    observer: mpsc::UnboundedSender<SocketAddr>,
) -> Result<()> {
    let front = Arc::new(front);
    let mut backends = HashMap::<SocketAddr, Arc<UdpSocket>>::new();
    let mut tasks = JoinSet::new();
    let mut bytes = vec![0; 65_536];
    loop {
        while tasks.try_join_next().is_some() {}
        let (size, peer) = front.recv_from(&mut bytes).await?;
        let Some(delay) = packet_delay(&loss, peer, 0) else {
            continue;
        };
        let socket = if let Some(socket) = backends.get(&peer) {
            socket
        } else {
            let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await?);
            socket.connect(backend).await?;
            let _ = observer.send(peer);
            tasks.spawn({
                let socket = Arc::clone(&socket);
                let front = Arc::clone(&front);
                let loss = Arc::clone(&loss);
                async move {
                    let mut bytes = vec![0; 65_536];
                    let mut delayed = JoinSet::new();
                    while let Ok(size) = socket.recv(&mut bytes).await {
                        while delayed.try_join_next().is_some() {}
                        let Some(delay) = packet_delay(&loss, peer, 1) else {
                            continue;
                        };
                        if !delay.is_zero() {
                            let packet = bytes[..size].to_vec();
                            let front = Arc::clone(&front);
                            delayed.spawn(async move {
                                sleep(delay).await;
                                let _ = front.send_to(&packet, peer).await;
                            });
                            continue;
                        }
                        if front.send_to(&bytes[..size], peer).await.is_err() {
                            break;
                        }
                    }
                }
            });
            backends.entry(peer).or_insert(socket)
        };
        if delay.is_zero() {
            socket.send(&bytes[..size]).await?;
        } else {
            let packet = bytes[..size].to_vec();
            let socket = Arc::clone(socket);
            tasks.spawn(async move {
                sleep(delay).await;
                let _ = socket.send(&packet).await;
            });
        }
    }
}
