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
    let CertifiedKey { cert, signing_key } = generate_simple_self_signed(vec!["localhost".into()])?;
    let fixture = tempfile::tempdir()?;
    let cert_path = fixture.path().join("cert.pem");
    let key_path = fixture.path().join("key.pem");
    fs::write(&cert_path, cert.pem())?;
    fs::write(&key_path, signing_key.serialize_pem())?;
    let endpoint = server_endpoint("127.0.0.1:0".parse()?, &cert_path, &key_path)?;
    let address = format!("localhost:{}", endpoint.local_addr()?.port());
    let runner = tokio::spawn(serve(endpoint.clone(), RelayLimits::default()));

    assert!(RelayLink::connect(&address, &[]).await.is_err());
    let trust = [cert.der().clone()];
    let mut unversioned = quinn::Endpoint::client("127.0.0.1:0".parse()?)?;
    let mut roots = rustls::RootCertStore::empty();
    roots.add(cert.der().clone())?;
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

    let CertifiedKey { cert, signing_key } = generate_simple_self_signed(vec!["127.0.0.1".into()])?;
    let fixture = tempfile::tempdir()?;
    let cert_path = fixture.path().join("cert.pem");
    let key_path = fixture.path().join("key.pem");
    fs::write(&cert_path, cert.pem())?;
    fs::write(&key_path, signing_key.serialize_pem())?;
    let endpoint = server_endpoint("127.0.0.1:0".parse()?, &cert_path, &key_path)?;
    let runner = tokio::spawn(serve(endpoint.clone(), RelayLimits::default()));
    let trust = [cert.der().clone()];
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
    assert!(socket_a.read(&mut response).await.is_err() || !guest_a.snapshot().online);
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
