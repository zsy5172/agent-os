//! 只认公钥的 TLS（19）：TLS 1.3、Ed25519，不查证书有效期、名称和签发者。

use std::sync::Arc;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{WebPkiSupportedAlgorithms, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{
    ClientConfig, DigitallySignedStruct, DistinguishedName, Error, PeerIncompatible, ServerConfig,
    SignatureScheme,
};

use super::identity::{Identity, cert_key};

fn algs() -> WebPkiSupportedAlgorithms {
    crate::tls::provider().signature_verification_algorithms
}

fn check_tls13(
    msg: &[u8],
    cert: &CertificateDer<'_>,
    dss: &DigitallySignedStruct,
) -> Result<HandshakeSignatureValid, Error> {
    if dss.scheme != SignatureScheme::ED25519 {
        return Err(Error::PeerIncompatible(
            PeerIncompatible::NoSignatureSchemesInCommon,
        ));
    }
    verify_tls13_signature(msg, cert, dss, &algs())
}

fn bad_cert() -> Error {
    Error::InvalidCertificate(rustls::CertificateError::BadEncoding)
}

/// Node 校验 Main：证书公钥必须等于邀请固定的公钥。
#[derive(Debug)]
struct PinnedServer {
    key: [u8; 32],
}

impl ServerCertVerifier for PinnedServer {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        match cert_key(end_entity) {
            Some(k) if k == self.key => Ok(ServerCertVerified::assertion()),
            Some(_) => Err(Error::InvalidCertificate(
                rustls::CertificateError::ApplicationVerificationFailure,
            )),
            None => Err(bad_cert()),
        }
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        Err(Error::General("节点连接只用 TLS 1.3".into()))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        check_tls13(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![SignatureScheme::ED25519]
    }
}

/// Main 校验 Node：要求证书，公钥为 Ed25519 即可，是否注册由 `join`/`hello` 决定。
#[derive(Debug)]
struct AnyEd25519Client;

impl ClientCertVerifier for AnyEd25519Client {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> Result<ClientCertVerified, Error> {
        cert_key(end_entity)
            .map(|_| ClientCertVerified::assertion())
            .ok_or_else(bad_cert)
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        Err(Error::General("节点连接只用 TLS 1.3".into()))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        check_tls13(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![SignatureScheme::ED25519]
    }
}

/// Main 的节点入口配置。
pub fn server_config(id: &Identity) -> anyhow::Result<Arc<ServerConfig>> {
    let mut c = ServerConfig::builder_with_provider(crate::tls::provider())
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_client_cert_verifier(Arc::new(AnyEd25519Client))
        .with_single_cert(vec![id.cert()], id.private_key())?;
    c.alpn_protocols = vec![super::ALPN.to_vec()];
    Ok(Arc::new(c))
}

/// Node 连接 Main 的配置，固定 Main 公钥。
pub fn client_config(id: &Identity, main_key: [u8; 32]) -> anyhow::Result<Arc<ClientConfig>> {
    let mut c = ClientConfig::builder_with_provider(crate::tls::provider())
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(PinnedServer { key: main_key }))
        .with_client_auth_cert(vec![id.cert()], id.private_key())?;
    c.alpn_protocols = vec![super::ALPN.to_vec()];
    Ok(Arc::new(c))
}

/// 握手中出示的对端公钥。
pub fn peer_key(certs: Option<&[CertificateDer<'_>]>) -> Option<[u8; 32]> {
    certs.and_then(|c| c.first()).and_then(cert_key)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn expired(label: &str) -> Identity {
        let past = time::OffsetDateTime::now_utc() - time::Duration::days(400);
        Identity::generate(label)
            .unwrap()
            .with_validity(past - time::Duration::days(1), past, label)
            .unwrap()
    }

    async fn handshake(main: &Identity, node: &Identity, pinned: [u8; 32]) -> bool {
        let (a, b) = tokio::io::duplex(64 * 1024);
        let srv = tokio_rustls::TlsAcceptor::from(server_config(main).unwrap());
        let cli = tokio_rustls::TlsConnector::from(client_config(node, pinned).unwrap());
        let name = rustls::pki_types::ServerName::try_from("x").unwrap();
        let (s, c) = tokio::join!(srv.accept(a), cli.connect(name, b));
        match (s, c) {
            (Ok(s), Ok(_)) => {
                peer_key(s.get_ref().1.peer_certificates()) == Some(node.public_raw())
            }
            _ => false,
        }
    }

    #[tokio::test]
    async fn pins_key_and_ignores_validity() {
        let main = expired("main");
        let node = expired("node");
        assert!(handshake(&main, &node, main.public_raw()).await);
        let other = Identity::generate("other").unwrap();
        assert!(!handshake(&main, &node, other.public_raw()).await);
    }
}
