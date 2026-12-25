//! The Petrel server: JSON under `/v1` with a bearer token, and a WebSocket that goes on from the
//! last event this had. Both over TLS, to the one certificate the pairing link names.

pub mod client;
#[cfg(test)]
pub(crate) mod fake;
pub mod map;
mod stream;
#[cfg(test)]
mod tests;

use std::sync::Arc;
use std::time::Duration;

use petrel_proto::{DEFAULT_PORT, Pairing};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{CertificateError, ClientConfig, DigitallySignedStruct, OtherError, SignatureScheme};
use sha2::{Digest, Sha256};
use url::Url;

use crate::config::ServerConfig;

pub use client::{PetrelOptions, PetrelTransport};
pub use petrel_proto as proto;

const SCHEME: &str = "petrel://";
/// A Mac that went to sleep takes no connection.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// Whether a configured server URL, or a pairing link, is one of Petrel's.
pub fn is_petrel(url: &str) -> bool {
    url.trim_start().starts_with(SCHEME)
}

/// A whole pairing link the way it is kept: the address as the URL, and the rest, which is
/// the secret, as the password. None for anything else.
pub fn split_link(link: &str) -> Option<ServerConfig> {
    let link: Pairing = link.parse().ok()?;
    let secret = link.to_string().split_once("/#")?.1.to_owned();
    Some(ServerConfig { url: format!("{SCHEME}{}", link.address), password: secret })
}

/// Whether an address and a password are the two halves of a pairing link.
pub fn is_linked(url: &str, password: &str) -> bool {
    pairing(url, password).is_ok()
}

fn pairing(url: &str, password: &str) -> Result<Pairing, String> {
    let link = if url.contains("/#") {
        url.to_owned()
    } else {
        format!("{}/#{}", url.trim().trim_end_matches('/'), password.trim())
    };
    link.parse().map_err(|error: petrel_proto::PairingError| error.to_string())
}

/// Where a Petrel server is, what it takes as proof, and the only certificate it can have.
#[derive(Clone)]
pub struct Server {
    base: Url,
    token: String,
    certificate: String,
    tls: Arc<ClientConfig>,
}

impl Server {
    /// `password` is what `split_link` made of the link. One that is still whole in `url` is read too.
    pub fn new(url: &str, password: &str) -> Result<Self, String> {
        let link = pairing(url, password)?;
        let unusable = || "the address in the pairing link cannot be used".to_owned();
        // Parsed under a scheme with no port of its own: `https` would hide a 443 that was written.
        let address = Url::parse(&format!("{SCHEME}{}", link.address)).map_err(|_| unusable())?;
        let host = address.host_str().filter(|host| !host.is_empty()).ok_or_else(unusable)?;
        let base = Url::parse(&format!("https://{host}:{}/v1/", address.port().unwrap_or(DEFAULT_PORT)))
            .map_err(|_| unusable())?;
        let certificate = link.fingerprint.iter().map(|byte| format!("{byte:02x}")).collect();
        Ok(Self { base, token: link.token, certificate, tls: Arc::new(only(link.fingerprint)?) })
    }

    /// The SHA-256 of the certificate, in hex.
    pub fn certificate(&self) -> &str {
        &self.certificate
    }

    pub(crate) fn token(&self) -> &str {
        &self.token
    }

    pub(crate) fn tls(&self) -> Arc<ClientConfig> {
        self.tls.clone()
    }

    /// For requests to this server alone: a redirect would take the token elsewhere, and is an error.
    pub fn http(&self) -> reqwest::Result<reqwest::Client> {
        reqwest::Client::builder()
            .use_preconfigured_tls((*self.tls).clone())
            .https_only(true)
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .connect_timeout(CONNECT_TIMEOUT)
            .build()
    }

    /// `path` is one segment per item, as it is: a chat's guid can hold anything.
    pub fn url(&self, path: &[&str], query: &[(&str, String)]) -> Url {
        let mut url = self.base.clone();
        url.path_segments_mut().expect("an https URL").pop_if_empty().extend(path);
        if !query.is_empty() {
            url.query_pairs_mut().extend_pairs(query);
        }
        url
    }

    pub fn request(
        &self,
        http: &reqwest::Client,
        method: reqwest::Method,
        path: &[&str],
        query: &[(&str, String)],
    ) -> reqwest::RequestBuilder {
        http.request(method, self.url(path, query)).bearer_auth(&self.token)
    }
}

/// TLS that ends at the one certificate, whoever signed it and whatever name is in it.
fn only(certificate: [u8; 32]) -> Result<ClientConfig, String> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let verifier = Arc::new(Pinned { certificate, provider: provider.clone() });
    let config = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|error| error.to_string())?;
    Ok(config.dangerous().with_custom_certificate_verifier(verifier).with_no_client_auth())
}

#[derive(Debug, thiserror::Error)]
#[error("another certificate than the one in the pairing link")]
struct OtherCertificate;

#[derive(Debug)]
struct Pinned {
    certificate: [u8; 32],
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for Pinned {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        if Sha256::digest(end_entity)[..] == self.certificate {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(CertificateError::Other(OtherError(Arc::new(OtherCertificate))).into())
        }
    }

    // Anyone can show the certificate. The signature is what proves who has its key.

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}

/// The error with everything behind it, and without the URL.
pub fn describe(error: reqwest::Error) -> String {
    explain(crate::bluebubbles::client::describe(error))
}

/// rustls names the error `Pinned` refused with by its type.
pub(crate) fn explain(error: String) -> String {
    if error.contains("OtherCertificate") { WRONG_SERVER.to_owned() } else { error }
}

const WRONG_SERVER: &str = "This is not the server the pairing link was made for.";

#[cfg(test)]
mod link_tests {
    use super::*;

    fn link(address: &str) -> String {
        Pairing { address: address.into(), token: "s3cr3t".into(), fingerprint: [0xab; 32] }.to_string()
    }

    #[test]
    fn a_link_is_kept_as_an_address_and_a_secret() {
        let kept = split_link(&format!("  {}\n", link("mac.example:7337"))).unwrap();
        assert_eq!(kept.url, "petrel://mac.example:7337");
        assert_eq!(kept.password, format!("s3cr3t.{}", "ab".repeat(32)));
        assert!(split_link("http://mac.example:1234").is_none());
        assert!(split_link("petrel://mac.example:7337").is_none());
        for (url, password) in [(kept.url.as_str(), kept.password.as_str()), (&link("mac.example:7337"), "")] {
            let server = Server::new(url, password).unwrap();
            assert_eq!((server.base.as_str(), server.token.as_str()), ("https://mac.example:7337/v1/", "s3cr3t"));
            assert_eq!(server.certificate(), "ab".repeat(32));
        }
        assert!(Server::new("petrel://mac.example:7337", "").is_err());
        assert!(
            is_linked(&kept.url, &kept.password)
                && !is_linked(&kept.url, "")
                && !is_linked("http://mac.example", &kept.password)
        );
    }

    #[test]
    fn the_port_is_the_one_written_or_petrels_own() {
        let base = |address: &str| Server::new(&link(address), "").unwrap().url(&["info"], &[]).to_string();
        assert_eq!(base("mac.example"), "https://mac.example:7337/v1/info");
        assert_eq!(base("mac.example:443"), "https://mac.example/v1/info");
        assert_eq!(base("[fd7a::1]:7337"), "https://[fd7a::1]:7337/v1/info");
    }

    #[test]
    fn a_guid_stays_one_segment() {
        let server = Server::new(&link("mac"), "").unwrap();
        let url = server.url(&["chats", "any;-;a/b?c#d%", "messages"], &[("before", "5.1".into())]);
        assert_eq!(url.as_str(), "https://mac:7337/v1/chats/any;-;a%2Fb%3Fc%23d%25/messages?before=5.1");
    }
}
