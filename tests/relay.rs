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
