use std::{collections::HashSet, fs, net::SocketAddr, sync::Arc, time::Duration};

use anyhow::{Context, Result};
use linker::{
    identity::Identity,
    mapping::HostMapping,
    relay::{RelayLimits, RelayPath, quic_endpoint, serve_mixed, tls_server},
    room::{RelayOptions, RelayPolicy, RoomGuest, RoomHost},
};
use rcgen::{CertifiedKey, generate_simple_self_signed};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream, UdpSocket},
    sync::mpsc,
    time::{sleep, timeout},
};

#[tokio::test]
async fn udp_mapping_preserves_packets_and_sources_across_relay_paths() -> Result<()> {
    timeout(Duration::from_secs(15), async {
        let CertifiedKey { cert, signing_key } =
            generate_simple_self_signed(vec!["127.0.0.1".into()])?;
        let fixture = tempfile::tempdir()?;
        let cert_path = fixture.path().join("cert.pem");
        let key_path = fixture.path().join("key.pem");
        fs::write(&cert_path, cert.pem())?;
        fs::write(&key_path, signing_key.serialize_pem())?;
        let tls = tls_server(&cert_path, &key_path, &[])?;
        let quic = quic_endpoint("127.0.0.1:0".parse()?, tls.clone())?;
        let relay_address = quic.local_addr()?;
        let tcp = TcpListener::bind(relay_address).await?;
        let relay = tokio::spawn(serve_mixed(quic.clone(), tcp, tls, RelayLimits::default()));

        let tcp_target = TcpListener::bind("127.0.0.1:0").await?;
        let tcp_target_addr = tcp_target.local_addr()?;
        let tcp_game = tokio::spawn(async move {
            let (mut conn, _) = tcp_target.accept().await?;
            let mut input = [0; 8];
            conn.read_exact(&mut input).await?;
            conn.write_all(&input).await
        });
        let (udp_a, mut udp_a_events, game_a) = udp_game().await?;
        let (udp_b, mut udp_b_events, game_b) = udp_game().await?;
        let options = RelayOptions {
            trust: vec![cert.der().clone()],
            ..Default::default()
        };
        let host = RoomHost::open_mappings(
            Arc::new(Identity::generate()?),
            relay_address.to_string(),
            vec![
                HostMapping::Tcp {
                    target: tcp_target_addr,
                },
                HostMapping::Udp {
                    target: udp_a,
                    max_payload: 900,
                    idle_seconds: 1,
                },
                HostMapping::Udp {
                    target: udp_b,
                    max_payload: 8192,
                    idle_seconds: 1,
                },
            ],
            None,
            options.clone(),
        )
        .await?;
        let invite = host.invitation()?.context("missing invite")?;
        let guest = RoomGuest::join_mappings(
            Arc::new(Identity::generate()?),
            &invite,
            &[],
            options.clone(),
        )
        .await?;
        let ports: Vec<_> = guest
            .mappings()
            .iter()
            .map(|mapping| mapping.address)
            .collect();
        assert_eq!(ports.len(), 3);
        assert_eq!(host.link_snapshot().path, Some(RelayPath::Quic));
        assert_eq!(guest.link_snapshot().path, Some(RelayPath::Quic));

        let mut tcp_client = TcpStream::connect(ports[0]).await?;
        tcp_client.write_all(b"tcp echo").await?;
        let mut echoed = [0; 8];
        tcp_client.read_exact(&mut echoed).await?;
        assert_eq!(&echoed, b"tcp echo");

        let mut sources = Vec::new();
        for _ in 0..3 {
            let socket = UdpSocket::bind("127.0.0.1:0").await?;
            socket.connect(ports[1]).await?;
            sources.push(socket);
        }
        let other_mapping = UdpSocket::bind("127.0.0.1:0").await?;
        other_mapping.connect(ports[2]).await?;
        let mut mapped_sources = HashSet::new();
        for (index, source) in sources.iter().enumerate() {
            for len in [0, 20, 64, 900] {
                let payload = vec![index as u8 + 1; len];
                echo(source, &payload).await?;
                let (remote, received) =
                    udp_a_events.recv().await.context("missing game datagram")?;
                assert_eq!(received, payload);
                if len == 0 {
                    assert!(
                        mapped_sources.insert(remote),
                        "sources shared the same host socket"
                    );
                } else {
                    assert!(mapped_sources.contains(&remote));
                }
            }
        }
        echo(&other_mapping, b"second mapping").await?;
        assert_eq!(udp_b_events.recv().await.unwrap().1, b"second mapping");
        assert!(udp_a_events.try_recv().is_err());
        assert_eq!(guest.snapshot().counters.udp_associations, 4);
        assert_eq!(host.snapshot()[0].counters.udp_associations, 4);

        let budget = guest
            .snapshot()
            .counters
            .udp_budget
            .context("missing path budget")? as usize;
        assert!((900..8192).contains(&budget));
        echo(&other_mapping, &vec![7; budget]).await?;
        assert_eq!(udp_b_events.recv().await.unwrap().1.len(), budget);
        sources[0].send(&[8; 4096]).await?;
        other_mapping.send(&vec![9; budget + 1]).await?;
        timeout(Duration::from_secs(1), async {
            while guest.snapshot().counters.udp_oversize < 2 {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        assert!(udp_a_events.try_recv().is_err());
        assert!(udp_b_events.try_recv().is_err());

        timeout(Duration::from_secs(3), async {
            while guest.snapshot().counters.udp_associations != 0
                || host.snapshot()[0].counters.udp_associations != 0
            {
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await?;
        echo(&sources[0], b"after idle").await?;
        assert_eq!(udp_a_events.recv().await.unwrap().1, b"after idle");

        let guest_id = guest.snapshot().id;
        guest.set_policy(RelayPolicy::TcpOnly);
        wait_for_path(&guest, RelayPath::Tcp).await?;
        assert_eq!(host.link_snapshot().path, Some(RelayPath::Quic));
        assert_eq!(guest.snapshot().id, guest_id);
        assert_eq!(guest.mappings()[1].address, ports[1]);
        echo(&sources[0], b"mixed access").await?;
        assert_eq!(udp_a_events.recv().await.unwrap().1, b"mixed access");

        host.set_policy(RelayPolicy::TcpOnly);
        timeout(Duration::from_secs(3), async {
            while host.link_snapshot().path != Some(RelayPath::Tcp) {
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await?;
        timeout(Duration::from_secs(4), async {
            loop {
                if matches!(echo(&other_mapping, &[42; 8192]).await, Ok(())) {
                    break;
                }
                sleep(Duration::from_millis(25)).await;
            }
        })
        .await?;
        assert_eq!(udp_b_events.recv().await.unwrap().1, vec![42; 8192]);
        assert_eq!(guest.snapshot().id, guest_id);
        assert_eq!(guest.mappings()[2].address, ports[2]);

        host.revoke(guest_id)?;
        timeout(Duration::from_secs(2), async {
            while guest.snapshot().online {
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await?;
        sources[0].send(b"revoked").await?;
        assert!(
            timeout(Duration::from_millis(150), udp_a_events.recv())
                .await
                .is_err()
        );
        assert!(host.snapshot().is_empty());

        drop((guest, host));
        game_a.abort();
        game_b.abort();
        tcp_game.await??;
        quic.close(0u8.into(), b"test done");
        relay.await?;
        Ok(())
    })
    .await?
}

async fn udp_game() -> Result<(
    SocketAddr,
    mpsc::Receiver<(SocketAddr, Vec<u8>)>,
    tokio::task::JoinHandle<Result<()>>,
)> {
    let socket = UdpSocket::bind("127.0.0.1:0").await?;
    let addr = socket.local_addr()?;
    let (events, received) = mpsc::channel(32);
    let task = tokio::spawn(async move {
        let mut buffer = vec![0; 65_536];
        loop {
            let (length, source) = socket.recv_from(&mut buffer).await?;
            events.send((source, buffer[..length].to_vec())).await?;
            socket.send_to(&buffer[..length], source).await?;
        }
    });
    Ok((addr, received, task))
}

async fn echo(socket: &UdpSocket, payload: &[u8]) -> Result<()> {
    socket.send(payload).await?;
    let mut actual = vec![0; 65_536];
    let length = timeout(Duration::from_millis(500), socket.recv(&mut actual)).await??;
    assert_eq!(&actual[..length], payload);
    Ok(())
}

async fn wait_for_path(guest: &RoomGuest, path: RelayPath) -> Result<()> {
    timeout(Duration::from_secs(4), async {
        while guest.link_snapshot().path != Some(path) {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await?;
    Ok(())
}
