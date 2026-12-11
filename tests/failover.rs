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
    room::{RelayOptions, RelayPolicy, RoomGuest, RoomHost},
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
    time::{Instant, sleep, timeout},
};

#[tokio::test]
async fn only_the_client_with_blocked_udp_falls_back_to_tcp_within_five_seconds() -> Result<()> {
    timeout(Duration::from_secs(15), async {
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
        let guest =
            RoomGuest::join_with(Arc::new(Identity::generate()?), &invite, 0, options.clone())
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

        let fault = Instant::now();
        *loss.lock().unwrap() = Some(UdpLoss {
            peer: blocked_peer,
            drop_every: 1,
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
    seen: [usize; 2],
}

fn drop_packet(loss: &Mutex<Option<UdpLoss>>, peer: SocketAddr, direction: usize) -> bool {
    let mut rule = loss.lock().unwrap();
    if let Some(fault) = rule.as_mut()
        && fault.peer == peer
    {
        fault.seen[direction] += 1;
        return fault.seen[direction].is_multiple_of(fault.drop_every);
    }
    false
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
        let (size, peer) = front.recv_from(&mut bytes).await?;
        if drop_packet(&loss, peer, 0) {
            continue;
        }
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
                    while let Ok(size) = socket.recv(&mut bytes).await {
                        if drop_packet(&loss, peer, 1) {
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
        socket.send(&bytes[..size]).await?;
    }
}
