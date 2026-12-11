use std::{collections::HashSet, fs, net::SocketAddr, sync::Arc, time::Duration};

use anyhow::{Context, Result};
use linker::{
    identity::Identity,
    mapping::{Compression, HostMapping},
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
            let (conn, _) = tcp_target.accept().await?;
            let (mut read, mut write) = conn.into_split();
            tokio::io::copy(&mut read, &mut write).await?;
            write.shutdown().await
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
                    chunk_bytes: 1024,
                    compression: Compression::Lz4 { min_bytes: 128 },
                },
                HostMapping::Udp {
                    target: udp_a,
                    max_payload: 900,
                    idle_seconds: 1,
                    compression: Compression::Off,
                },
                HostMapping::Udp {
                    target: udp_b,
                    max_payload: 8192,
                    idle_seconds: 1,
                    compression: Compression::Lz4 { min_bytes: 128 },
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
        let payload = vec![7; 17 * 1024 + 3];
        tcp_client.write_all(&payload).await?;
        let mut echoed = vec![0; payload.len()];
        tcp_client.read_exact(&mut echoed).await?;
        assert_eq!(echoed, payload);
        tcp_client.shutdown().await?;
        let tcp = &guest.snapshot().counters.mappings[0];
        assert!(tcp.compressed_frames > 0);
        assert_eq!(tcp.tx_input_bytes, payload.len() as u64);
        assert_eq!(tcp.rx_payload_bytes, payload.len() as u64);
        assert!(tcp.tx_encoded_bytes < tcp.tx_input_bytes);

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
        let mut incompressible = vec![0; budget + 1];
        getrandom::fill(&mut incompressible).map_err(|error| anyhow::anyhow!("{error}"))?;
        echo(&other_mapping, &incompressible[..budget]).await?;
        assert_eq!(udp_b_events.recv().await.unwrap().1.len(), budget);
        echo(&other_mapping, &[42; 4096]).await?;
        assert_eq!(udp_b_events.recv().await.unwrap().1, vec![42; 4096]);
        let udp = &guest.snapshot().counters.mappings[2];
        assert_eq!(udp.compressed_frames, 1);
        assert!(udp.tx_encoded_bytes < udp.tx_input_bytes);
        sources[0].send(&[8; 4096]).await?;
        other_mapping.send(&incompressible).await?;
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

        let tag = guest
            .snapshot()
            .counters
            .circuit_tag
            .context("missing circuit tag")?;
        assert_eq!(host.snapshot()[0].counters.circuit_tag.as_ref(), Some(&tag));
        let guest_id = guest.snapshot().id;
        guest.set_policy(RelayPolicy::TcpOnly);
        wait_for_path(&guest, RelayPath::Tcp).await?;
        assert_eq!(host.link_snapshot().path, Some(RelayPath::Quic));
        assert_eq!(guest.snapshot().id, guest_id);
        assert_eq!(guest.mappings()[1].address, ports[1]);
        echo(&sources[0], b"mixed access").await?;
        let switched = guest
            .snapshot()
            .counters
            .circuit_tag
            .context("missing switched tag")?;
        assert_ne!(tag, switched);
        assert_eq!(
            host.snapshot()[0].counters.circuit_tag.as_ref(),
            Some(&switched)
        );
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
