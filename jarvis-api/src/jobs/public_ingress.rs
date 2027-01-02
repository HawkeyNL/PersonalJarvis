//! Whether the owner's devices can still reach this Home Node over its public
//! hostname, for the morning check (docs/SCHEDULED_JOBS.md). Core makes two
//! TLS connections and sends no request: one to the local reverse proxy, for
//! its certificate, and one to whatever the hostname resolves to. Another
//! certificate there means the DNS record holds an old address or a proxy in
//! between, which also keeps Caddy from renewing (TLS-ALPN-01).

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::WebPkiServerVerifier;
use rustls::crypto::ring;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, Error, RootCertStore, SignatureScheme};
use tokio::net::TcpStream;

const HTTPS: u16 = 443;
/// One DNS lookup, or one connection with its handshake.
const STEP_TIMEOUT: Duration = Duration::from_secs(4);
const RETRY_PAUSE: Duration = Duration::from_secs(2);
/// Caddy renews with a third of the lifetime left: 30 days of 90, 15 of 45.
/// Fewer days than this left means that renewing fails.
const EXPIRES_SOON: Duration = Duration::from_secs(14 * 24 * 60 * 60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Certificate {
    Valid,
    ExpiresSoon,
    /// None, expired, for another name or not trusted; or nothing answers.
    Unusable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Ingress {
    pub certificate: Certificate,
    /// Whether the hostname leads here. `None` when that is unknown: the
    /// lookup failed, or there is no local certificate to compare with.
    pub reaches_us: Option<bool>,
}

impl Ingress {
    /// A failed lookup is the only thing that leaves a question open.
    pub fn read(&self) -> bool {
        self.certificate == Certificate::Unusable || self.reaches_us.is_some()
    }
}

/// Check the public `hostname`; `None` when it is not a DNS name.
pub(super) async fn check(hostname: &str) -> Option<Ingress> {
    let name = ServerName::try_from(hostname.to_owned()).ok()?;
    let roots = Arc::new(RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    });
    let first = check_once(hostname, &name, &roots).await;
    if first.certificate != Certificate::Unusable && first.reaches_us == Some(true) {
        return Some(first);
    }
    // A reload, a renewal between both connections or a network hiccup.
    tokio::time::sleep(RETRY_PAUSE).await;
    Some(check_once(hostname, &name, &roots).await)
}

async fn check_once(
    hostname: &str,
    name: &ServerName<'static>,
    roots: &Arc<RootCertStore>,
) -> Ingress {
    let local = SocketAddr::from((Ipv4Addr::LOCALHOST, HTTPS));
    let Some(ours) = served(local, name, roots).await else {
        return Ingress {
            certificate: Certificate::Unusable,
            reaches_us: None,
        };
    };
    let reaches_us = match resolve(hostname).await {
        Some(address) => Some(
            served(address, name, roots)
                .await
                .is_some_and(|theirs| theirs.certificate == ours.certificate),
        ),
        None => None,
    };
    Ingress {
        certificate: if ours.expires_soon {
            Certificate::ExpiresSoon
        } else {
            Certificate::Valid
        },
        reaches_us,
    }
}

/// The hostname's first IPv4 address, else its first address.
async fn resolve(hostname: &str) -> Option<SocketAddr> {
    let found = tokio::time::timeout(STEP_TIMEOUT, tokio::net::lookup_host((hostname, HTTPS)))
        .await
        .ok()?
        .ok()?
        .collect::<Vec<_>>();
    found
        .iter()
        .find(|address| address.is_ipv4())
        .or(found.first())
        .copied()
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Served {
    certificate: CertificateDer<'static>,
    expires_soon: bool,
}

/// The valid certificate `address` serves for `name`.
async fn served(
    address: SocketAddr,
    name: &ServerName<'static>,
    roots: &Arc<RootCertStore>,
) -> Option<Served> {
    let verifier = Arc::new(Verifier::new(roots.clone())?);
    let config = ClientConfig::builder_with_provider(Arc::new(ring::default_provider()))
        .with_safe_default_protocol_versions()
        .ok()?
        .dangerous()
        .with_custom_certificate_verifier(verifier.clone())
        .with_no_client_auth();
    let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
    tokio::time::timeout(STEP_TIMEOUT, async {
        let stream = TcpStream::connect(address).await?;
        connector.connect(name.clone(), stream).await
    })
    .await
    .ok()?
    .ok()?;
    let served = verifier.served.lock().ok()?.take();
    served
}

/// rustls's own verification, unchanged, that also keeps the certificate and
/// whether it still verifies [`EXPIRES_SOON`] from now.
#[derive(Debug)]
struct Verifier {
    webpki: Arc<WebPkiServerVerifier>,
    served: Mutex<Option<Served>>,
}

impl Verifier {
    fn new(roots: Arc<RootCertStore>) -> Option<Self> {
        let provider = Arc::new(ring::default_provider());
        Some(Self {
            webpki: WebPkiServerVerifier::builder_with_provider(roots, provider)
                .build()
                .ok()?,
            served: Mutex::new(None),
        })
    }
}

impl ServerCertVerifier for Verifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        let verify = |at| {
            self.webpki.verify_server_cert(
                end_entity,
                intermediates,
                server_name,
                ocsp_response,
                at,
            )
        };
        let verified = verify(now)?;
        let later = UnixTime::since_unix_epoch(Duration::from_secs(now.as_secs()) + EXPIRES_SOON);
        if let Ok(mut served) = self.served.lock() {
            *served = Some(Served {
                certificate: end_entity.clone().into_owned(),
                expires_soon: verify(later).is_err(),
            });
        }
        Ok(verified)
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.webpki.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.webpki.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.webpki.supported_verify_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A throwaway CA and its 90-day certificate for `jarvis.example.com`
    /// (public parts only; the keys are gone).
    const CA: &str = "\
         308201973082013da003020102021461655ff131ea1cb13d3b5ea8fac92760eb08cd29300a06082a8648ce3d\
         04030230193117301506035504030c0e4a61727669732074657374204341301e170d32373031303230373133\
         33375a170d3436313232383037313333375a30193117301506035504030c0e4a617276697320746573742043\
         413059301306072a8648ce3d020106082a8648ce3d03010703420004e84e611be94fbcd3cdab7ce2d85d41f8\
         8a077a89667867cc7d08d828fce66c0f2d1619e49d241744b772b9d490faa975bb21626ec88b50c747e93897\
         06ad9c2ea3633061301d0603551d0e0416041418832e50df17cf3d95e0780cd67b910115b7c16b301f060355\
         1d2304183016801418832e50df17cf3d95e0780cd67b910115b7c16b300f0603551d130101ff040530030101\
         ff300e0603551d0f0101ff040403020204300a06082a8648ce3d0403020348003045022100b8293facb827ab\
         f426e4910bd4acc55d472fd052f0bea29e257dae15770305e10220670b172e7b3951d79625cb23595675aee3\
         0a3caa05e91a50f017ed0c367ba6ff";
    const LEAF: &str = "\
         308201b930820160a00302010202145353466b121c56357ec308071674ddf3fa261b54300a06082a8648ce3d\
         04030230193117301506035504030c0e4a61727669732074657374204341301e170d32373031303230373133\
         33375a170d3237303430323037313333375a301d311b301906035504030c126a61727669732e6578616d706c\
         652e636f6d3059301306072a8648ce3d020106082a8648ce3d03010703420004c1386358a58b6542da0d80ef\
         e43da369bd62dba6b468987833de93c4f7326b1b6bdd318852a77831adf6a02ed80763c789ad418c529a6ecc\
         ebc17e18cebd0b1ba38181307f301d0603551d110416301482126a61727669732e6578616d706c652e636f6d\
         30090603551d130402300030130603551d25040c300a06082b06010505070301301d0603551d0e0416041488\
         3019dedde4241cff7dbf04ee6878fefe0936ab301f0603551d2304183016801418832e50df17cf3d95e0780c\
         d67b910115b7c16b300a06082a8648ce3d04030203470030440220488833c3e0cfc606e311dc382975a87a4a\
         2f80b0df49cf6a6df455d00bfd61e702201ecbd17b434925a4e839ec0c431b3254dd7cc071e5a7e64a53ad8c\
         637680b2df";
    const LEAF_NOT_AFTER: u64 = 1_806_650_017;
    const DAY: u64 = 24 * 60 * 60;

    fn roots() -> Arc<RootCertStore> {
        let mut roots = RootCertStore::empty();
        roots.add(hex::decode(CA).unwrap().into()).unwrap();
        Arc::new(roots)
    }

    /// What the verifier keeps of the test certificate, `left` seconds before
    /// it expires (negative: after).
    fn keeps(name: &'static str, left: i64) -> Option<Served> {
        let verifier = Verifier::new(roots()).unwrap();
        let now = LEAF_NOT_AFTER.checked_add_signed(-left).unwrap();
        let verified = verifier.verify_server_cert(
            &hex::decode(LEAF).unwrap().into(),
            &[],
            &ServerName::try_from(name).unwrap(),
            &[],
            UnixTime::since_unix_epoch(Duration::from_secs(now)),
        );
        let served = verifier.served.lock().unwrap().take();
        assert_eq!(verified.is_ok(), served.is_some());
        served
    }

    #[test]
    fn a_certificate_expires_soon_from_fourteen_days_left() {
        let day = DAY as i64;
        let expires_soon =
            |left| keeps("jarvis.example.com", left).map(|served| served.expires_soon);
        assert_eq!(expires_soon(60 * day), Some(false));
        assert_eq!(expires_soon(15 * day), Some(false));
        assert_eq!(expires_soon(13 * day), Some(true));
        assert_eq!(expires_soon(60), Some(true));
        assert_eq!(expires_soon(-60), None);
    }

    #[test]
    fn a_certificate_for_another_name_is_refused() {
        assert_eq!(keeps("other.example.com", 60 * DAY as i64), None);
    }

    #[test]
    fn only_a_failed_lookup_leaves_the_check_unread() {
        let read = |certificate, reaches_us| {
            Ingress {
                certificate,
                reaches_us,
            }
            .read()
        };
        assert!(read(Certificate::Valid, Some(true)));
        assert!(read(Certificate::ExpiresSoon, Some(false)));
        assert!(read(Certificate::Unusable, None));
        assert!(!read(Certificate::Valid, None));
    }

    #[tokio::test]
    async fn nothing_listening_serves_no_certificate() {
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let name = ServerName::try_from("jarvis.example.com").unwrap();
        assert_eq!(served(address, &name, &roots()).await, None);
    }

    #[tokio::test]
    async fn a_hostname_that_is_no_dns_name_is_not_checked() {
        assert_eq!(check("not a name").await, None);
    }
}
