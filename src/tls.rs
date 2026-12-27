//! TLS 1.3 where both sides must present a known certificate.

use crate::config::{Identity, fingerprint};
use crate::error::{Error, Kind, Result};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, ring, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{CertificateError, ClientConfig, DigitallySignedStruct, DistinguishedName, ServerConfig, SignatureScheme};
use std::sync::Arc;

#[derive(Debug, Clone)]
pub enum Trust {
    /// Only for pairing, where the code proves who is on the other side.
    Anyone,
    Only(Vec<String>),
}

#[derive(Debug)]
struct Pinned {
    trust: Trust,
    provider: Arc<CryptoProvider>,
}

impl Pinned {
    fn check(&self, cert: &CertificateDer) -> std::result::Result<(), rustls::Error> {
        match &self.trust {
            Trust::Anyone => Ok(()),
            Trust::Only(list) if list.contains(&fingerprint(cert)) => Ok(()),
            Trust::Only(_) => Err(CertificateError::ApplicationVerificationFailure.into()),
        }
    }

    fn signature(
        &self,
        message: &[u8],
        cert: &CertificateDer,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }
}

macro_rules! signature_methods {
    () => {
        fn verify_tls12_signature(
            &self,
            _: &[u8],
            _: &CertificateDer<'_>,
            _: &DigitallySignedStruct,
        ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
            Err(rustls::Error::General("TLS 1.2 is not allowed".into()))
        }
        fn verify_tls13_signature(
            &self,
            message: &[u8],
            cert: &CertificateDer<'_>,
            dss: &DigitallySignedStruct,
        ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
            self.signature(message, cert, dss)
        }
        fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
            self.provider.signature_verification_algorithms.supported_schemes()
        }
    };
}

impl ServerCertVerifier for Pinned {
    fn verify_server_cert(
        &self,
        cert: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        self.check(cert).map(|_| ServerCertVerified::assertion())
    }
    signature_methods!();
}

impl ClientCertVerifier for Pinned {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }
    fn verify_client_cert(
        &self,
        cert: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: UnixTime,
    ) -> std::result::Result<ClientCertVerified, rustls::Error> {
        self.check(cert).map(|_| ClientCertVerified::assertion())
    }
    signature_methods!();
}

// The marked function only lacks post-quantum key exchange. The alternative needs
// extra build tools, and this traffic stays on a LAN or inside Tailscale.
#[allow(deprecated)]
fn parts(id: &Identity, trust: Trust) -> (Arc<CryptoProvider>, Arc<Pinned>, CertificateDer<'static>, PrivatePkcs8KeyDer<'static>) {
    let provider = Arc::new(ring::default_provider());
    let pinned = Arc::new(Pinned { trust, provider: provider.clone() });
    (provider, pinned, CertificateDer::from(id.cert.clone()), PrivatePkcs8KeyDer::from(id.key.clone()))
}

fn bad(e: rustls::Error) -> Error {
    Error::new(Kind::Setup, format!("cannot set up encryption: {e}"))
}

pub fn client(id: &Identity, trust: Trust) -> Result<Arc<ClientConfig>> {
    let (provider, pinned, cert, key) = parts(id, trust);
    let config = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(bad)?
        .dangerous()
        .with_custom_certificate_verifier(pinned)
        .with_client_auth_cert(vec![cert], key.into())
        .map_err(bad)?;
    Ok(Arc::new(config))
}

pub fn server(id: &Identity, trust: Trust) -> Result<Arc<ServerConfig>> {
    let (provider, pinned, cert, key) = parts(id, trust);
    let mut config = ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(bad)?
        .with_client_cert_verifier(pinned)
        .with_single_cert(vec![cert], key.into())
        .map_err(bad)?;
    // Without tickets, the only data a client receives is a message we sent.
    config.send_tls13_tickets = 0;
    Ok(Arc::new(config))
}
