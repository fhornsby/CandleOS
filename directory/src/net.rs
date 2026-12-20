//! Talking to Ember Cloud and to sign-in servers, over HTTPS that trusts the
//! computer's own certificate authorities.

use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;
use ureq::Agent;
use ureq::tls::{Certificate, RootCerts, TlsConfig, TlsProvider};

use crate::Failure;

/// Never follows a redirect, with a key in hand or not.
// rustls marks ring's provider deprecated as it has no post-quantum key
// exchange; the alternative it means is aws-lc, in C. ring is still
// maintained, and what's said here is short-lived.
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
        .user_agent(concat!("candle-directory/", env!("CARGO_PKG_VERSION")))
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
        Err(Failure::new(format!("\"{address}\" isn't an address like id.acme.example.com")))
    }
}

/// Kanidm's group names, as kanidm-unixd's settings take them.
pub fn valid_group(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes.next().is_some_and(|b| b.is_ascii_lowercase())
        && bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'.' | b'-'))
        && name.len() <= 64
}

/// A Kanidm API token, or a key some other server gave, as it goes in a header.
pub fn valid_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 4096
        && key.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

/// Ember Cloud's address, from however someone typed it: https, or http
/// for a test copy on this computer or its local network.
pub fn ember_cloud(typed: &str) -> Result<String, Failure> {
    let bad = || {
        Failure::new(format!(
            "\"{typed}\" isn't Ember Cloud's address, such as https://embercloud.example.com"
        ))
    };
    let typed = typed.trim();
    let with_scheme = if typed.contains("://") { typed.to_owned() } else { format!("https://{typed}") };
    let uri: ureq::http::Uri = with_scheme.parse().map_err(|_| bad())?;
    let (Some(scheme), Some(authority)) = (uri.scheme_str(), uri.authority()) else {
        return Err(bad());
    };
    if uri.query().is_some()
        || authority.as_str().contains('@')
        || with_scheme.contains('#')
        || with_scheme.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(bad());
    }
    match scheme {
        "https" => {}
        "http" if local(authority.host()) => {}
        "http" => {
            return Err(Failure::new(
                "Ember Cloud's address has to start with https://, unless it's on this computer or its local network",
            ));
        }
        _ => return Err(bad()),
    }
    let path = uri.path().trim_end_matches('/');
    Ok(format!("{scheme}://{}{path}", authority.as_str().to_ascii_lowercase()))
}

/// This computer, or an address only its local network can reach.
fn local(host: &str) -> bool {
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    match host.trim_start_matches('[').trim_end_matches(']').parse::<IpAddr>() {
        Ok(IpAddr::V4(ip)) => ip.is_loopback() || ip.is_private() || ip.is_link_local(),
        Ok(IpAddr::V6(ip)) => {
            ip.is_loopback() || (ip.segments()[0] & 0xfe00) == 0xfc00 || (ip.segments()[0] & 0xffc0) == 0xfe80
        }
        Err(_) => false,
    }
}

/// What Ember Cloud gives a computer for its join code.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Joined {
    pub server: String,
    pub token: String,
    pub group: String,
    pub admin_group: String,
    pub name: String,
    pub organisation: Option<String>,
}

#[derive(Deserialize)]
struct Problem {
    problem: Option<String>,
}

/// Swaps the join code for the computer's key. Works once: from here on,
/// the code is used up.
pub fn redeem(http: &Agent, ember_cloud: &str, code: &str) -> Result<Joined, Failure> {
    let unreachable = |e: ureq::Error| {
        Failure::new(format!(
            "can't reach Ember Cloud at {ember_cloud}. Check the address and that this computer is online. ({e})"
        ))
    };
    let mut response = http
        .post(format!("{ember_cloud}/computer-api/join"))
        .send_json(serde_json::json!({ "code": code }))
        .map_err(unreachable)?;
    let status = response.status().as_u16();
    let body = response.body_mut().with_config().limit(64 * 1024).read_to_string().map_err(unreachable)?;
    if status == 200 {
        let joined: Joined = serde_json::from_str(&body)
            .map_err(|_| Failure::new(format!("{ember_cloud} didn't answer as Ember Cloud does")))?;
        host_of(&joined.server)?;
        if !valid_group(&joined.group) || !valid_group(&joined.admin_group) || !valid_key(&joined.token) {
            return Err(Failure::new(format!("{ember_cloud} didn't answer as Ember Cloud does")));
        }
        return Ok(joined);
    }
    let problem = serde_json::from_str::<Problem>(&body).ok().and_then(|p| p.problem);
    Err(Failure::new(match (status, problem) {
        (429, _) => {
            "there have been too many tries from this network. Please wait ten minutes, then try again."
                .to_owned()
        }
        (_, Some(problem)) => sanitise(&problem),
        (404, None) => format!("{ember_cloud} isn't Ember Cloud, or doesn't join computers"),
        (status, None) => format!("Ember Cloud had a problem ({status}). Please try again in a few minutes."),
    }))
}

/// What a server said, as one line with nothing that could upset a terminal.
pub fn sanitise(text: &str) -> String {
    let line: String = text.chars().map(|c| if c.is_control() { ' ' } else { c }).take(500).collect();
    line.trim().to_owned()
}

/// Whether the sign-in server lets this computer look people up, before
/// anything is changed: with its key, or anonymously if it hasn't one.
pub fn check_server(http: &Agent, host: &str, group: &str, key: Option<&str>) -> Result<(), Failure> {
    let unreachable = || {
        Failure::new(format!(
            "can't reach https://{host}. Check the address and that this computer is online."
        ))
    };
    let mut status = http.get(format!("https://{host}/status")).call().map_err(|_| unreachable())?;
    let answer = status.body_mut().with_config().limit(1024).read_to_string().unwrap_or_default();
    if status.status().as_u16() != 200 || answer.trim() != "true" {
        return Err(unreachable());
    }
    match key {
        Some(key) => {
            let response = http
                .get(format!("https://{host}/v1/group/{group}"))
                .header("authorization", format!("Bearer {key}"))
                .call()
                .map_err(|_| unreachable())?;
            match response.status().as_u16() {
                200 => Ok(()),
                401 | 403 => Err(Failure::new(format!(
                    "{host} didn't accept the computer's key. The computer may have been removed from the Computers page of Ember Cloud."
                ))),
                404 => Err(Failure::new(format!("{host} hasn't got a group called {group}."))),
                status => Err(Failure::new(format!(
                    "{host} had a problem checking the computer's key ({status}). Try again in a minute."
                ))),
            }
        }
        None => {
            let mut response = http
                .post(format!("https://{host}/v1/auth"))
                .send_json(serde_json::json!({ "step": { "init": "anonymous" } }))
                .map_err(|_| unreachable())?;
            let answer =
                response.body_mut().with_config().limit(64 * 1024).read_to_string().unwrap_or_default();
            if answer.contains("denied") {
                Err(Failure::new(format!(
                    "{host} needs a join code. Add this computer on the Computers page of Ember Cloud to get one."
                )))
            } else {
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sign_in_servers_are_named_as_ember_cloud_shows_them() {
        assert_eq!(host_of("https://ID.Acme.example.com/").unwrap(), "id.acme.example.com");
        assert_eq!(host_of(" id.acme.example.com ").unwrap(), "id.acme.example.com");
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
    fn group_names_and_keys() {
        assert!(valid_group("candle_staff") && valid_group("a.b-c_9"));
        assert!(
            !valid_group("")
                && !valid_group("Staff")
                && !valid_group("9x")
                && !valid_group("a b")
                && !valid_group("a\"b")
        );
        assert!(valid_key("eyJhbGciOiJFUzI1NiJ9.eyJzIjoxfQ.c2ln-_"));
        assert!(!valid_key("") && !valid_key("a b") && !valid_key("a\"b") && !valid_key(&"a".repeat(4097)));
    }

    #[test]
    fn ember_cloud_is_https_unless_its_close_by() {
        for (typed, address) in [
            ("embercloud.example.com", "https://embercloud.example.com"),
            ("https://EmberCloud.example.com/", "https://embercloud.example.com"),
            ("https://example.com/ember/", "https://example.com/ember"),
            ("http://127.0.0.1:5041", "http://127.0.0.1:5041"),
            ("http://192.168.1.20:5041/", "http://192.168.1.20:5041"),
            ("http://localhost:5041", "http://localhost:5041"),
            ("http://[fd00::1]:5041", "http://[fd00::1]:5041"),
        ] {
            assert_eq!(ember_cloud(typed).unwrap(), address, "{typed:?}");
        }
        for bad in [
            "http://embercloud.example.com",
            "http://8.8.8.8",
            "ftp://embercloud.example.com",
            "https://embercloud.example.com/?x=1",
            "https://user@embercloud.example.com",
            "https://ember cloud.com",
            "",
        ] {
            assert!(ember_cloud(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn what_servers_say_is_one_safe_line() {
        assert_eq!(sanitise("That join code isn't right.\n\x1b[2J"), "That join code isn't right.  [2J");
        assert_eq!(sanitise("A join code is 12 letters"), "A join code is 12 letters");
    }
}
