//! Minimal typed client for the WEEX Futures v3 REST API (USDT-M perpetuals).
//!
//! The crate is a library for a dedicated copier broker. It only signs and
//! sends requests to a closed, crate-private allowlist of endpoints; there
//! is no generic request method, and no withdrawal, transfer or sub-account
//! endpoint exists here. Closing a position always names both the symbol and
//! the position id: WEEX closes every position in the account when both are
//! omitted, so that call cannot be expressed.
//!
//! Prices and quantities are [`Decimal`] and go to WEEX as plain decimal
//! strings. [`math`] holds the pure sizing and rounding helpers.
//!
//! Failures distinguish a request that WEEX definitely did not execute from a
//! state-changing request whose outcome is unknown ([`WeexError::OutcomeUnknown`]).
//! The caller must reconcile the latter through the client order id and never
//! retry it blindly.

use std::fmt;

use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use hmac::{Hmac, KeyInit, Mac};
use rust_decimal::Decimal;
use sha2::Sha256;
use zeroize::Zeroizing;

mod client;
mod endpoint;
pub mod math;
mod types;

pub use client::Client;
use endpoint::{Endpoint, Method};
pub use types::*;

/// WEEX futures environment. There is deliberately no `Default`: production
/// is only reachable by naming [`Environment::Production`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Environment {
    /// Simulated trading: same paths, parameters and signing as production.
    Simulation,
    /// Live trading with real funds.
    Production,
}

impl Environment {
    pub fn base_url(self) -> &'static str {
        match self {
            Self::Simulation => "https://api-sim.weex.com",
            Self::Production => "https://api-contract.weex.com",
        }
    }
}

/// API key, secret and passphrase. Zeroized on drop, redacted in `Debug`,
/// and neither `Display` nor `Serialize`. Known limit: the per-request HMAC
/// state and the header values handed to reqwest are transient copies that
/// are not zeroized.
pub struct Credentials {
    key: Zeroizing<String>,
    secret: Zeroizing<String>,
    passphrase: Zeroizing<String>,
}

impl Credentials {
    /// Takes ownership so no unzeroized copy stays with the caller. Each part
    /// must be non-empty visible ASCII, since it travels in an HTTP header.
    pub fn new(key: String, secret: String, passphrase: String) -> Result<Self, WeexError> {
        let (key, secret, passphrase) = (
            Zeroizing::new(key),
            Zeroizing::new(secret),
            Zeroizing::new(passphrase),
        );
        for (part, error) in [
            (&key, "API key must be 1-256 visible ASCII characters"),
            (&secret, "API secret must be 1-256 visible ASCII characters"),
            (
                &passphrase,
                "API passphrase must be 1-256 visible ASCII characters",
            ),
        ] {
            if part.is_empty() || part.len() > 256 || !part.bytes().all(|b| b.is_ascii_graphic()) {
                return Err(WeexError::InvalidInput(error));
            }
        }
        Ok(Self {
            key,
            secret,
            passphrase,
        })
    }
}

impl fmt::Debug for Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Credentials { .. }")
    }
}

/// `ACCESS-SIGN`: base64(HMAC-SHA256(secret, timestamp + METHOD + path +
/// ["?" + query] + body)). The `?` is only added for a non-empty query.
pub(crate) fn sign(
    secret: &[u8],
    timestamp_ms: u64,
    method: Method,
    path: &str,
    query: &str,
    body: &str,
) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret).expect("HMAC takes any key length");
    mac.update(timestamp_ms.to_string().as_bytes());
    mac.update(method.as_str().as_bytes());
    mac.update(path.as_bytes());
    if !query.is_empty() {
        mac.update(b"?");
        mac.update(query.as_bytes());
    }
    mac.update(body.as_bytes());
    B64.encode(mac.finalize().into_bytes())
}

/// Errors from the WEEX client. None carries a request path, header,
/// credential or request body.
#[derive(Debug, thiserror::Error)]
pub enum WeexError {
    /// Refused locally; nothing was sent.
    #[error("invalid WEEX request: {0}")]
    InvalidInput(&'static str),
    /// WEEX answered and did not execute the request.
    #[error("WEEX rejected the request (HTTP {http_status}, code {code:?}): {message}")]
    Rejected {
        http_status: u16,
        code: Option<i64>,
        message: String,
    },
    /// A signed read was answered with 401 (invalid API key) or 403 (access
    /// denied): the key does not work, or not for this.
    #[error("WEEX refused the API key (HTTP {0})")]
    KeyRefused(u16),
    /// HTTP 429. Stop sending; WEEX bans the IP for 10 s on further abuse.
    #[error("WEEX rate limit hit")]
    RateLimited { retry_after_secs: Option<u64> },
    /// A state-changing request was (possibly) sent but no reliable answer
    /// came back. It may or may not have been executed: reconcile by client
    /// order id, never retry blindly.
    #[error("WEEX outcome unknown: {0}")]
    OutcomeUnknown(&'static str),
    /// A read failed in transport, or a request could not be sent at all.
    #[error("WEEX request failed")]
    Http(#[source] reqwest::Error),
    #[error("WEEX response exceeds the size cap")]
    TooLarge,
    #[error("WEEX response has an unexpected shape")]
    Decode(#[source] serde_json::Error),
}

const UNCLEAR_CODE: &str = "WEEX answered without a code that says whether the request ran";
const NO_ORDER_ID: &str = "accepted without an order id";

impl WeexError {
    /// True when WEEX certainly did not execute the request.
    pub fn definitely_not_executed(&self) -> bool {
        !matches!(self, Self::OutcomeUnknown(_))
    }

    /// WEEX handled the request and answered, with a refusal or with
    /// something that does not tell whether it ran. False for a rate limit,
    /// a server error and no answer.
    pub fn is_answer(&self) -> bool {
        match self {
            Self::Rejected { .. } => true,
            Self::OutcomeUnknown(text) => [UNCLEAR_CODE, NO_ORDER_ID].contains(text),
            _ => false,
        }
    }
}

/// Plain decimal string without trailing zeros, the format WEEX documents.
fn plain(value: &Decimal) -> String {
    value.normalize().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signature_matches_independent_vectors() {
        // Messages are the documented examples; the expected values were
        // computed with `openssl dgst -sha256 -hmac <secret> -binary | base64`.
        let secret = b"test-secret-not-real";
        assert_eq!(
            sign(
                secret,
                1_591_089_508_404,
                Method::Get,
                "/api/v3/market/depth",
                "symbol=BTCUSDT&limit=20",
                ""
            ),
            "UXpaUzY9BrXi6wZsTHQLHd3EU7WhT3oHT31BzMoHoPw="
        );
        let body = r#"{"symbol":"BTCUSDT","side":"BUY","type":"LIMIT","timeInForce":"GTC","quantity":"1","price":"68900","newClientOrderId":"my-order-001"}"#;
        assert_eq!(
            sign(
                secret,
                1_561_022_985_382,
                Method::Post,
                "/api/v3/order",
                "",
                body
            ),
            "cyolJVrrtYDR1yWzjLSeGhwDL/R8uWuSSv6Sy14ypSQ="
        );
    }

    #[test]
    fn empty_query_adds_no_question_mark() {
        let a = sign(b"k", 1, Method::Get, "/p", "", "");
        let b = sign(b"k", 1, Method::Get, "/p?", "", "");
        assert_ne!(a, b);
        assert_eq!(a, sign(b"k", 1, Method::Get, "/p", "", ""));
    }

    #[test]
    fn credentials_never_show_their_values() {
        let creds = Credentials::new("KEY123".into(), "SECRET456".into(), "PASS789".into())
            .expect("valid credentials");
        let text = format!("{creds:?}");
        for secret in ["KEY123", "SECRET456", "PASS789"] {
            assert!(!text.contains(secret), "{text}");
        }
    }

    #[test]
    fn credentials_reject_header_unsafe_values() {
        for (k, s, p) in [
            ("", "s", "p"),
            ("k", "s\n", "p"),
            ("k", "s", "p p"),
            ("k\u{e9}", "s", "p"),
        ] {
            let error = Credentials::new(k.into(), s.into(), p.into()).unwrap_err();
            let text = format!("{error} {error:?}");
            assert!(!text.contains("s\n"), "{text}");
        }
    }

    #[test]
    fn environments_map_to_documented_hosts() {
        assert_eq!(
            Environment::Simulation.base_url(),
            "https://api-sim.weex.com"
        );
        assert_eq!(
            Environment::Production.base_url(),
            "https://api-contract.weex.com"
        );
    }

    #[test]
    fn decimals_are_plain_strings() {
        use std::str::FromStr;
        assert_eq!(plain(&Decimal::from_str("0.0100").unwrap()), "0.01");
        assert_eq!(plain(&Decimal::from_str("68900").unwrap()), "68900");
        assert_eq!(plain(&Decimal::from_str("1E-7").unwrap()), "0.0000001");
    }
}
