use std::{collections::HashSet, fs::File, io::BufReader, path::Path, sync::Arc};

use anyhow::{Context, Result, ensure};
use rustls::{
    CertificateError, ClientConfig, DigitallySignedStruct, DistinguishedName, Error, RootCertStore,
    ServerConfig, SignatureScheme,
    client::{Resumption, danger::HandshakeSignatureValid},
    crypto::{CryptoProvider, verify_tls13_signature},
    pki_types::{CertificateDer, PrivateKeyDer, UnixTime},
    server::{
        NoServerSessionStorage, ParsedCertificate, WebPkiClientVerifier,
        danger::{ClientCertVerified, ClientCertVerifier},
    },
    version::TLS13,
};

pub(crate) const ALPN: &[u8] = b"linker-relay/4";
// RFC 8410 encodes id-Ed25519 without parameters, followed by a 32-byte public key.
const ED25519_SPKI_PREFIX: &[u8] = &[
    0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
];

pub struct ClientCredentials {
    certificate: CertificateDer<'static>,
    key: PrivateKeyDer<'static>,
}

impl ClientCredentials {
    pub fn load(path_cert: &Path, path_key: &Path) -> Result<Self> {
        let mut chain = certificates(path_cert)?;
        ensure!(
            chain.len() == 1,
            "中继准入凭据需要单张 Ed25519 自签名客户端证书"
        );
        let certificate = chain.remove(0);
        ed25519_key(&certificate).context("中继准入证书不是有效的 Ed25519 证书")?;
        Ok(Self {
            certificate,
            key: private_key(path_key)?,
        })
    }
}

pub fn certificates(path: &Path) -> Result<Vec<CertificateDer<'static>>> {
    let mut input = BufReader::new(File::open(path).context("无法打开 TLS 证书文件")?);
    let certificates = rustls_pemfile::certs(&mut input).collect::<std::io::Result<Vec<_>>>()?;
    ensure!(!certificates.is_empty(), "证书文件中缺少 PEM 证书");
    Ok(certificates)
}

fn private_key(path: &Path) -> Result<PrivateKeyDer<'static>> {
    let mut input = BufReader::new(File::open(path).context("无法打开 TLS 私钥文件")?);
    rustls_pemfile::private_key(&mut input)?.context("TLS 文件中缺少私钥")
}

pub(crate) fn client_config(
    extra_ca: &[CertificateDer<'static>],
    credentials: Option<&ClientCredentials>,
) -> Result<ClientConfig> {
    let mut roots = RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    for cert in extra_ca {
        roots.add(cert.clone()).context("中继信任证书无效")?;
    }

    let builder =
        ClientConfig::builder_with_protocol_versions(&[&TLS13]).with_root_certificates(roots);
    let mut config = match credentials {
        Some(credentials) => builder
            .with_client_auth_cert(
                vec![credentials.certificate.clone()],
                credentials.key.clone_key(),
            )
            .context("中继准入证书与私钥不匹配")?,
        None => builder.with_no_client_auth(),
    };
    config.alpn_protocols.push(ALPN.to_vec());
    if credentials.is_some() {
        config.resumption = Resumption::disabled();
        config.enable_early_data = false;
    }
    Ok(config)
}

pub(crate) fn server_config(
    cert: &Path,
    key: &Path,
    allowlist: &[CertificateDer<'static>],
) -> Result<ServerConfig> {
    let builder = ServerConfig::builder_with_protocol_versions(&[&TLS13]);
    let mut config = if allowlist.is_empty() {
        builder.with_no_client_auth()
    } else {
        let keys = allowlist
            .iter()
            .map(ed25519_key)
            .collect::<std::result::Result<HashSet<_>, _>>()
            .context("中继白名单包含无效的 Ed25519 证书")?;
        let provider = CryptoProvider::get_default()
            .context("TLS 加密提供程序未初始化")?
            .clone();
        builder.with_client_cert_verifier(Arc::new(PinnedClients { keys, provider }))
    }
    .with_single_cert(certificates(cert)?, private_key(key)?)?;
    config.alpn_protocols.push(ALPN.to_vec());
    if !allowlist.is_empty() {
        config.session_storage = Arc::new(NoServerSessionStorage {});
        config.send_tls13_tickets = 0;
        config.max_early_data_size = 0;
    }
    Ok(config)
}

fn ed25519_key(cert: &CertificateDer<'_>) -> std::result::Result<[u8; 32], Error> {
    let spki = ParsedCertificate::try_from(cert)?.subject_public_key_info();
    spki.as_ref()
        .strip_prefix(ED25519_SPKI_PREFIX)
        .and_then(|key| key.try_into().ok())
        .ok_or_else(|| CertificateError::BadEncoding.into())
}

#[derive(Debug)]
struct PinnedClients {
    keys: HashSet<[u8; 32]>,
    provider: Arc<CryptoProvider>,
}

impl ClientCertVerifier for PinnedClients {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        now: UnixTime,
    ) -> std::result::Result<ClientCertVerified, Error> {
        if !self.keys.contains(&ed25519_key(end_entity)?) || !intermediates.is_empty() {
            return Err(CertificateError::UnknownIssuer.into());
        }

        // The pin supplies trust. A temporary root lets WebPKI validate this self-signed leaf's
        // signature, validity, and client-auth usage, including a reissued certificate for the key.
        let mut roots = RootCertStore::empty();
        roots.add(end_entity.clone().into_owned())?;
        let verifier = WebPkiClientVerifier::builder_with_provider(
            Arc::new(roots),
            Arc::clone(&self.provider),
        )
        .build()
        .map_err(|_| Error::InvalidCertificate(CertificateError::BadEncoding))?;
        verifier.verify_client_cert(end_entity, &[], now)
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, Error> {
        Err(Error::General("Linker 中继要求 TLS 1.3".into()))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, Error> {
        if dss.scheme != SignatureScheme::ED25519 {
            return Err(CertificateError::BadSignature.into());
        }
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![SignatureScheme::ED25519]
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use rcgen::{CertificateParams, ExtendedKeyUsagePurpose, KeyPair, PKCS_ED25519, date_time_ymd};
    use rustls::{ClientConnection, HandshakeKind, ServerConnection, pki_types::ServerName};

    use super::*;

    fn issue_client(key: &KeyPair, name: &str, expired: bool) -> Result<ClientCredentials> {
        let mut params = CertificateParams::new(vec![name.into()])?;
        params
            .extended_key_usages
            .push(ExtendedKeyUsagePurpose::ClientAuth);
        if expired {
            params.not_after = date_time_ymd(2000, 1, 1);
        }
        Ok(ClientCredentials {
            certificate: params.self_signed(key)?.der().clone(),
            key: rustls::pki_types::PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
        })
    }

    fn handshake(
        client_config: Arc<ClientConfig>,
        server_config: Arc<ServerConfig>,
    ) -> Result<HandshakeKind> {
        let mut client = ClientConnection::new(client_config, ServerName::try_from("localhost")?)?;
        let mut server = ServerConnection::new(server_config)?;

        for _ in 0..6 {
            if !client.is_handshaking() && !server.is_handshaking() {
                assert_eq!(server.alpn_protocol(), Some(ALPN));
                return server.handshake_kind().context("缺少 TLS 握手方式");
            }
            let mut buffer = Vec::new();
            client.write_tls(&mut buffer)?;
            if !buffer.is_empty() {
                server.read_tls(&mut Cursor::new(&buffer))?;
                server.process_new_packets()?;
            }
            buffer.clear();
            server.write_tls(&mut buffer)?;
            if !buffer.is_empty() {
                client.read_tls(&mut Cursor::new(&buffer))?;
                client.process_new_packets()?;
            }
        }
        anyhow::bail!("TLS 握手未完成");
    }

    #[test]
    fn friend_mode_requires_full_handshake_with_an_allowed_ed25519_key() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let key_path = dir.path().join("relay-key.pem");
        let cert_path = dir.path().join("relay-cert.pem");
        let relay = rcgen::generate_simple_self_signed(vec!["localhost".into()])?;
        std::fs::write(&cert_path, relay.cert.pem())?;
        std::fs::write(&key_path, relay.signing_key.serialize_pem())?;

        let key = KeyPair::generate_for(&PKCS_ED25519)?;
        let allowed = issue_client(&key, "original", false)?;
        let renewed = issue_client(&key, "renewed", false)?;
        let expired = issue_client(&key, "expired", true)?;
        let wrong_key = KeyPair::generate_for(&PKCS_ED25519)?;
        let wrong = issue_client(&wrong_key, "unknown", false)?;
        let trust = [relay.cert.der().clone()];
        let pinned = Arc::new(server_config(
            &cert_path,
            &key_path,
            &[allowed.certificate],
        )?);
        let valid = Arc::new(client_config(&trust, Some(&renewed))?);

        for _ in 0..2 {
            assert_eq!(
                handshake(Arc::clone(&valid), Arc::clone(&pinned))?,
                HandshakeKind::Full
            );
        }
        for credentials in [None, Some(&wrong), Some(&expired)] {
            assert!(
                handshake(
                    Arc::new(client_config(&trust, credentials)?),
                    Arc::clone(&pinned)
                )
                .is_err()
            );
        }
        let mut corrupt_der = renewed.certificate.as_ref().to_vec();
        *corrupt_der.last_mut().context("证书为空")? ^= 1;
        let corrupt = ClientCredentials {
            certificate: corrupt_der.into(),
            key: renewed.key.clone_key(),
        };
        assert!(
            handshake(
                Arc::new(client_config(&trust, Some(&corrupt))?),
                Arc::clone(&pinned)
            )
            .is_err()
        );
        let wrong_signer = CryptoProvider::get_default()
            .context("TLS 加密提供程序未初始化")?
            .key_provider
            .load_private_key(wrong.key.clone_key())?;
        let mismatched =
            rustls::sign::CertifiedKey::new(vec![renewed.certificate.clone()], wrong_signer);
        let mut invalid_proof = client_config(&trust, None)?;
        invalid_proof.client_auth_cert_resolver =
            Arc::new(rustls::sign::SingleCertAndKey::from(mismatched));
        assert!(handshake(Arc::new(invalid_proof), pinned).is_err());
        assert!(server_config(&cert_path, &key_path, &trust).is_err());

        let open = Arc::new(server_config(&cert_path, &key_path, &[])?);
        assert_eq!(
            handshake(Arc::new(client_config(&trust, None)?), open)?,
            HandshakeKind::Full
        );
        Ok(())
    }
}
