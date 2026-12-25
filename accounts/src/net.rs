//! HTTPS to the sign-in server and the work server, trusting the computer's
//! own certificate authorities, as candle-directory does.

use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use ureq::Agent;
use ureq::tls::{Certificate, RootCerts, TlsConfig, TlsProvider};

use crate::Failure;

/// Never follows a redirect: a token is never sent anywhere it wasn't meant for.
// rustls marks ring's provider deprecated as it has no post-quantum key
// exchange; the alternative it means is aws-lc, in C.
#[allow(deprecated)]
pub fn agent() -> Agent {
    let roots: Vec<Certificate<'static>> = rustls_native_certs::load_native_certs()
        .certs
        .iter()
        .map(|der| Certificate::from_der(der.as_ref()).to_owned())
        .collect();
    let tls = TlsConfig::builder()
        .provider(TlsProvider::Rustls)
        .root_certs(RootCerts::new_with_certs(&roots))
        .unversioned_rustls_crypto_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .build();
    Agent::config_builder()
        .tls_config(tls)
        .timeout_global(Some(Duration::from_secs(20)))
        .http_status_as_error(false)
        .max_redirects(0)
        .https_only(true)
        .user_agent(concat!("candle-accounts/", env!("CARGO_PKG_VERSION")))
        .build()
        .into()
}

/// A sign-in server's name, from what Ember Cloud shows
/// ("https://id.acme.example.com") or just the name.
pub fn host_of(address: &str) -> Result<String, Failure> {
    let host = address.trim();
    let host = host.strip_prefix("https://").unwrap_or(host);
    let host = host.split('/').next().unwrap_or_default().to_ascii_lowercase();
    let label = |l: &str| {
        !l.is_empty()
            && l.len() <= 63
            && l.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            && !l.starts_with('-')
            && !l.ends_with('-')
    };
    if host.len() <= 253 && host.contains('.') && host.split('.').all(label) {
        Ok(host)
    } else {
        Err(Failure::new(format!("\"{}\" isn't an address like id.acme.example.com", sanitise(address))))
    }
}

/// What a server said, as one short line.
pub fn sanitise(text: &str) -> String {
    let line: String = text.chars().map(|c| if c.is_control() { ' ' } else { c }).take(300).collect();
    line.trim().to_owned()
}

/// An answer: its status, and its body as JSON if it was (null if not).
pub struct Answer {
    pub status: u16,
    pub json: Value,
}

fn answer(
    result: Result<ureq::http::Response<ureq::Body>, ureq::Error>,
    host: &str,
) -> Result<Answer, Unreachable> {
    let mut response =
        result.map_err(|e| Unreachable(format!("Can't reach {host}: {}", sanitise(&e.to_string()))))?;
    let status = response.status().as_u16();
    let body = response
        .body_mut()
        .with_config()
        .limit(1024 * 1024)
        .read_to_string()
        .map_err(|e| Unreachable(format!("{host} stopped answering: {}", sanitise(&e.to_string()))))?;
    Ok(Answer { status, json: serde_json::from_str(&body).unwrap_or(Value::Null) })
}

/// The network, or the server, isn't there: worth trying again later.
#[derive(Debug)]
pub struct Unreachable(pub String);

pub fn get(http: &Agent, url: &str, bearer: Option<&str>) -> Result<Answer, Unreachable> {
    let mut request = http.get(url).header("accept", "application/json");
    if let Some(token) = bearer {
        request = request.header("authorization", format!("Bearer {token}"));
    }
    answer(request.call(), host_in(url))
}

pub fn post_form(http: &Agent, url: &str, fields: &[(&str, &str)]) -> Result<Answer, Unreachable> {
    answer(
        http.post(url).header("accept", "application/json").send_form(fields.iter().copied()),
        host_in(url),
    )
}

fn host_in(url: &str) -> &str {
    url.strip_prefix("https://").unwrap_or(url).split('/').next().unwrap_or(url)
}

/// A string from a JSON object, or "".
pub fn text<'a>(json: &'a Value, key: &str) -> &'a str {
    json.get(key).and_then(Value::as_str).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sign_in_servers_are_named_as_ember_cloud_shows_them() {
        assert_eq!(host_of("https://ID.Acme.example.com/").unwrap(), "id.acme.example.com");
        assert_eq!(host_of(" id.acme.example.com\n").unwrap(), "id.acme.example.com");
        for bad in [
            "localhost",
            "id.acme..com",
            "-id.acme.com",
            "id acme.com",
            "http://id.acme.com",
            "id.acme.com:8443",
            "",
        ] {
            assert!(host_of(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn what_servers_say_is_one_safe_line() {
        assert_eq!(sanitise("No.\n\x1b[2J"), "No.  [2J");
        assert_eq!(sanitise(&"a".repeat(400)).len(), 300);
    }
}
