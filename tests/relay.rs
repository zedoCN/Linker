use std::{fs, time::Duration};

use anyhow::Result;
use linker::{
    identity::Identity,
    relay::{RelayLimits, RelayLink, serve, server_endpoint},
    secure::SecureChannel,
};
use rcgen::{CertifiedKey, generate_simple_self_signed};

#[tokio::test]
async fn relay_carries_authenticated_room_stream_and_requires_trusted_certificate() -> Result<()> {
    tokio::time::timeout(Duration::from_secs(15), exercise_relay()).await?
}

async fn exercise_relay() -> Result<()> {
    let (endpoint, trust) = relay_fixture("localhost")?;
    let address = format!("localhost:{}", endpoint.local_addr()?.port());
    let runner = tokio::spawn(serve(endpoint.clone(), RelayLimits::default()));

    assert!(RelayLink::connect(&address, &[]).await.is_err());
    let mut unversioned = quinn::Endpoint::client("127.0.0.1:0".parse()?)?;
    let mut roots = rustls::RootCertStore::empty();
    roots.add(trust[0].clone())?;
    unversioned.set_default_client_config(quinn::ClientConfig::with_root_certificates(
        std::sync::Arc::new(roots),
    )?);
    assert!(
        unversioned
            .connect(endpoint.local_addr()?, "localhost")?
            .await
            .is_err()
    );
    let target = RelayLink::connect(&address, &trust).await?;
    let source = RelayLink::connect(&address, &trust).await?;
    assert!(source.join([0; 16]).await.is_err());
    let registration = target.register().await?;
    let ((host_read, host_write), (guest_read, guest_write)) =
        tokio::try_join!(target.accept(&registration), source.join(registration.id))?;

    let host = Identity::generate()?;
    let guest = Identity::generate()?;
    let (mut a, mut b) = tokio::try_join!(
        SecureChannel::respond(host_read, host_write, &host, [5; 16]),
        SecureChannel::initiate(guest_read, guest_write, &guest, [5; 16], host.public_key()),
    )?;
    a.writer.send(b"hello").await?;
    assert_eq!(b.reader.receive().await?, b"hello");
    b.writer.send(b"reply").await?;
    assert_eq!(a.reader.receive().await?, b"reply");

    endpoint.close(0u8.into(), b"test done");
    runner.await?;
    Ok(())
}

#[tokio::test]
async fn room_forwards_game_tcp_and_revokes_invites_without_disrupting_other_members() -> Result<()>
{
    tokio::time::timeout(Duration::from_secs(20), exercise_room()).await?
}

async fn exercise_room() -> Result<()> {
    use std::sync::Arc;

    use linker::room::{RoomGuest, RoomHost};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
    };

    let (endpoint, trust) = relay_fixture("127.0.0.1")?;
    let runner = tokio::spawn(serve(endpoint.clone(), RelayLimits::default()));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let target = listener.local_addr()?;
    let game = tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            tokio::spawn(async move {
                let (mut read, mut write) = socket.into_split();
                let _ = tokio::io::copy(&mut read, &mut write).await;
                let _ = write.shutdown().await;
            });
        }
    });
    let host = RoomHost::open(
        Arc::new(Identity::generate()?),
        endpoint.local_addr()?.to_string(),
        &trust,
        target,
        None,
    )
    .await?;
    let invite = host.invitation()?.expect("invite");
    let guest_a_key = Arc::new(Identity::generate()?);
    let guest_b_key = Arc::new(Identity::generate()?);
    let guest_a = RoomGuest::join(Arc::clone(&guest_a_key), &invite, &trust, 0).await?;
    let guest_b = RoomGuest::join(Arc::clone(&guest_b_key), &invite, &trust, 0).await?;
    assert!(
        RoomGuest::join(
            Arc::clone(&guest_a_key),
            &invite,
            &trust,
            guest_b.address().port()
        )
        .await
        .is_err()
    );

    let mut socket_a = TcpStream::connect(guest_a.address()).await?;
    socket_a.write_all(b"hello").await?;
    let mut response = [0; 5];
    socket_a.read_exact(&mut response).await?;
    assert_eq!(&response, b"hello");
    let mut socket_b = TcpStream::connect(guest_b.address()).await?;
    socket_b.write_all(b"other").await?;
    socket_b.read_exact(&mut response).await?;
    assert_eq!(&response, b"other");
    assert!(
        host.snapshot()
            .iter()
            .all(|member| member.online && member.counters.received == 5)
    );

    host.revoke(guest_a.snapshot().id)?;
    assert!(matches!(socket_a.read(&mut response).await, Ok(0) | Err(_)));
    tokio::time::timeout(Duration::from_secs(2), async {
        // Transport loss precedes the host’s authenticated rejection of rejoin.
        while guest_a.snapshot().online
            || guest_a.link_snapshot().reason != Some("房主拒绝了重新接入")
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await?;
    assert!(
        RoomGuest::join(Arc::new(Identity::generate()?), &invite, &trust, 0)
            .await
            .is_err()
    );
    let rotated = host.invitation()?.expect("rotated invite");
    assert_ne!(rotated, invite);
    assert!(
        RoomGuest::join(guest_a_key, &rotated, &trust, 0)
            .await
            .is_err()
    );

    socket_b.write_all(b"still").await?;
    socket_b.read_exact(&mut response).await?;
    assert_eq!(&response, b"still");
    let stable_id = guest_b.snapshot().id;
    drop(socket_b);
    drop(guest_b);
    let returning = RoomGuest::join(guest_b_key, &invite, &trust, 0).await?;
    assert_eq!(stable_id, returning.snapshot().id);
    let mut returning_socket = TcpStream::connect(returning.address()).await?;
    let payload = vec![0x42; 256 * 1024];
    let (mut read, mut write) = returning_socket.split();
    let ((), echoed) = tokio::try_join!(
        async {
            write.write_all(&payload).await?;
            write.shutdown().await
        },
        async {
            let mut data = Vec::new();
            read.read_to_end(&mut data).await?;
            Ok(data)
        },
    )?;
    assert_eq!(echoed, payload);

    drop(returning);
    drop(guest_a);
    drop(host);
    game.abort();
    endpoint.close(0u8.into(), b"test done");
    runner.await?;
    Ok(())
}

fn relay_fixture(
    name: &str,
) -> Result<(
    quinn::Endpoint,
    [rustls::pki_types::CertificateDer<'static>; 1],
)> {
    let CertifiedKey { cert, signing_key } = generate_simple_self_signed(vec![name.into()])?;
    let fixture = tempfile::tempdir()?;
    let cert_path = fixture.path().join("cert.pem");
    let key_path = fixture.path().join("key.pem");
    fs::write(&cert_path, cert.pem())?;
    fs::write(&key_path, signing_key.serialize_pem())?;
    let endpoint = server_endpoint("127.0.0.1:0".parse()?, &cert_path, &key_path)?;
    Ok((endpoint, [cert.der().clone()]))
}

#[tokio::test]
async fn relay_keeps_the_sustained_limit_after_the_initial_burst() -> Result<()> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    tokio::time::timeout(Duration::from_secs(10), async {
        let (endpoint, trust) = relay_fixture("127.0.0.1")?;
        let limits = RelayLimits {
            connections: 8,
            bytes_per_second_per_direction: 64 * 1024,
            ..Default::default()
        };
        let runner = tokio::spawn(serve(endpoint.clone(), limits));
        let address = endpoint.local_addr()?.to_string();
        let host = RelayLink::connect(&address, &trust).await?;
        let guest = RelayLink::connect(&address, &trust).await?;
        let registration = host.register().await?;
        let ((mut host_read, _host_write), (_guest_read, mut guest_write)) =
            tokio::try_join!(host.accept(&registration), guest.join(registration.id),)?;
        let payload = vec![0x37; 32 * 1024];
        let mut received = vec![0; payload.len()];
        let started = tokio::time::Instant::now();
        tokio::try_join!(
            guest_write.write_all(&payload),
            host_read.read_exact(&mut received),
        )?;
        assert_eq!(payload, received);
        assert!(
            started.elapsed() >= Duration::from_millis(350),
            "relay exceeded the configured rate"
        );
        endpoint.close(0u8.into(), b"test done");
        runner.await?;
        Ok(())
    })
    .await?
}

#[tokio::test]
async fn bonded_tls_counts_physical_slots_and_releases_them_as_a_group() -> Result<()> {
    use linker::relay::{RelayPath, quic_endpoint, serve_mixed, tls_server};
    use tokio::{
        net::TcpListener,
        time::{sleep, timeout},
    };

    timeout(Duration::from_secs(10), async {
        let CertifiedKey { cert, signing_key } =
            generate_simple_self_signed(vec!["127.0.0.1".into()])?;
        let fixture = tempfile::tempdir()?;
        let cert_path = fixture.path().join("relay.pem");
        let key_path = fixture.path().join("relay.key");
        fs::write(&cert_path, cert.pem())?;
        fs::write(&key_path, signing_key.serialize_pem())?;
        let tls = tls_server(&cert_path, &key_path, &[])?;
        let endpoint = quic_endpoint("127.0.0.1:0".parse()?, tls.clone())?;
        let address = endpoint.local_addr()?;
        let tcp = TcpListener::bind(address).await?;
        let runner = tokio::spawn(serve_mixed(
            endpoint.clone(),
            tcp,
            tls,
            RelayLimits {
                connections: 3,
                ..Default::default()
            },
        ));
        let trust = [cert.der().clone()];
        let address = address.to_string();
        let connect =
            |count| RelayLink::connect_with_links(&address, &trust, None, RelayPath::Tcp, count);
        assert!(connect(0).await.is_err());
        assert!(connect(5).await.is_err());
        let group = connect(2).await?;
        let single = connect(1).await?;
        assert_eq!(group.tcp_links(), Some(2));
        group.probe().await?;
        single.probe().await?;
        assert!(connect(1).await.is_err());
        drop(group);
        let replacement = loop {
            sleep(Duration::from_millis(20)).await;
            if let Ok(new) = connect(2).await {
                break new;
            }
        };
        replacement.probe().await?;
        single.probe().await?;
        endpoint.close(0u8.into(), b"test done");
        runner.await?;
        Ok::<_, anyhow::Error>(())
    })
    .await?
}

#[tokio::test]
async fn live_traffic_policy_does_not_reconnect_or_reorder_an_open_socket() -> Result<()> {
    use linker::{
        room::{RoomGuest, RoomHost},
        traffic::{Adaptive, TrafficPolicy},
    };
    use std::sync::Arc;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
    };

    tokio::time::timeout(Duration::from_secs(10), async {
        let (endpoint, trust) = relay_fixture("127.0.0.1")?;
        let relay = tokio::spawn(serve(endpoint.clone(), RelayLimits::default()));
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let target = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await?;
            let (mut read, mut write) = socket.into_split();
            tokio::io::copy(&mut read, &mut write).await
        });
        let host = RoomHost::open(
            Arc::new(Identity::generate()?),
            endpoint.local_addr()?.to_string(),
            &trust,
            target,
            None,
        )
        .await?;
        let guest = RoomGuest::join(
            Arc::new(Identity::generate()?),
            &host.invitation()?.unwrap(),
            &trust,
            0,
        )
        .await?;
        // The tunnel task publishes the circuit tag after join returns.
        let tag = loop {
            if let Some(tag) = guest.snapshot().counters.circuit_tag {
                break tag;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        };
        let epoch = guest.link_snapshot().wire_epoch;
        let mut socket = TcpStream::connect(guest.address()).await?;
        let auto = TrafficPolicy {
            adaptive: Some(Adaptive::default()),
            interactive_bytes: 128,
            ..Default::default()
        };
        let fixed = TrafficPolicy {
            uplink_kib: Some(96),
            udp_priority: 0,
            ..Default::default()
        };
        let policies = [
            TrafficPolicy::default(),
            fixed,
            auto,
            TrafficPolicy {
                adaptive: Some(Adaptive {
                    queue_guard: true,
                    ..Default::default()
                }),
                ..auto
            },
            TrafficPolicy::default(),
        ];
        for policy in policies {
            guest.set_traffic(policy)?;
            host.set_traffic(policy)?;
            assert!(
                guest
                    .set_traffic(TrafficPolicy {
                        udp_priority: 91,
                        ..policy
                    })
                    .is_err()
            );
            assert_eq!(guest.traffic(), policy);
            let payload: Vec<u8> = (0..32768).map(|n| (n % 251) as u8).collect();
            let mut echo = vec![0; payload.len()];
            socket.write_all(&payload).await?;
            socket.read_exact(&mut echo).await?;
            assert_eq!(echo, payload);
            let counters = guest.snapshot().counters;
            assert_eq!(counters.circuit_tag.as_ref(), Some(&tag));
            assert_eq!(guest.link_snapshot().wire_epoch, epoch);
            assert_eq!(counters.feedback.is_some(), policy.adaptive.is_some());
            if policy.adaptive.is_none() {
                assert_eq!(counters.uplink_kib, policy.uplink_kib.unwrap_or(0));
            }
        }
        socket.shutdown().await?;
        assert_eq!(server.await??, policies.len() as u64 * 32768);
        endpoint.close(0u8.into(), b"done");
        relay.await?;
        Ok(())
    })
    .await?
}
