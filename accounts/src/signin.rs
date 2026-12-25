//! Signing in to the organisation's sign-in server, as the app Ember Cloud
//! made for its calendars, contacts and mail (candle-mail): OpenID Connect's
//! authorisation code flow with PKCE, through the person's browser and back to
//! 127.0.0.1, on a port of the service's own (RFC 8252). Then refreshing, and
//! giving the refresh token back when they sign out.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::fd::AsFd;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rustix::event::{PollFd, PollFlags, poll};
use serde_json::Value;
use sha2::{Digest, Sha256};
use ureq::Agent;

use crate::Failure;
use crate::net::{self, Unreachable, text};

/// The app on the sign-in server that the organisation's server takes tokens
/// for. Ember Cloud makes it when Calendars is added to the organisation.
pub const CLIENT_ID: &str = "candle-mail";

/// Who they are, and their calendars and contacts. Mail joins when there's a
/// mail app.
pub const SCOPES: &str =
    "openid profile email urn:ietf:params:oauth:scope:calendars urn:ietf:params:oauth:scope:contacts";

/// Where to sign in, from the sign-in server's discovery document.
#[derive(Clone, Debug)]
pub struct Server {
    pub host: String,
    pub issuer: String,
    pub authorize: String,
    pub token: String,
    pub user_info: String,
    pub revocation: Option<String>,
}

pub struct Person {
    pub username: String,
    pub name: String,
    pub email: String,
}

#[derive(Clone)]
pub struct Tokens {
    pub access: String,
    pub refresh: Option<String>,
    /// When the access token stops working, a little early.
    pub expires: Instant,
}

impl Tokens {
    pub fn fresh(&self) -> bool {
        Instant::now() < self.expires
    }

    pub fn seconds_left(&self) -> u64 {
        self.expires.saturating_duration_since(Instant::now()).as_secs()
    }
}

/// Why new tokens couldn't be had.
pub enum RefreshFailure {
    /// The sign-in server won't take the refresh token any more.
    SignInAgain,
    /// Offline, or the sign-in server's down: try again later.
    Unreachable(String),
}

pub fn discover(http: &Agent, host: &str) -> Result<Server, Failure> {
    let url = format!("https://{host}/oauth2/openid/{CLIENT_ID}/.well-known/openid-configuration");
    let answer = net::get(http, &url, None).map_err(|Unreachable(why)| Failure::new(why))?;
    match answer.status {
        200 => {}
        401 | 403 | 404 => {
            return Err(Failure::new(format!(
                "{host} isn't set up for work accounts yet. In Ember Cloud, add Calendars to the organisation, then try again."
            )));
        }
        status => {
            return Err(Failure::new(format!("{host} answered HTTP {status} when asked how to sign in.")));
        }
    }
    let d = &answer.json;
    let server = Server {
        host: host.to_owned(),
        issuer: text(d, "issuer").to_owned(),
        authorize: text(d, "authorization_endpoint").to_owned(),
        token: text(d, "token_endpoint").to_owned(),
        user_info: text(d, "userinfo_endpoint").to_owned(),
        revocation: Some(text(d, "revocation_endpoint").to_owned()).filter(|r| r.starts_with("https://")),
    };
    for endpoint in [&server.authorize, &server.token, &server.user_info] {
        if !endpoint.starts_with("https://") {
            return Err(Failure::new(format!("{host}'s answer isn't one Candle understands.")));
        }
    }
    if !server.issuer.starts_with(&format!("https://{host}/")) {
        return Err(Failure::new(format!("{host} says it's {}.", net::sanitise(&server.issuer))));
    }
    Ok(server)
}

/// A sign-in waiting for the browser.
pub struct Pending {
    listener: TcpListener,
    return_address: String,
    verifier: String,
    state: String,
    nonce: String,
    /// Where the person signs in, in their browser.
    pub url: String,
}

pub fn start(server: &Server) -> Result<Pending, Failure> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let return_address = format!("http://127.0.0.1:{}/", listener.local_addr()?.port());
    let verifier = random_text(32)?;
    let state = random_text(16)?;
    let nonce = random_text(16)?;
    let url = format!(
        "{}?{}",
        server.authorize,
        form(&[
            ("response_type", "code"),
            ("client_id", CLIENT_ID),
            ("redirect_uri", &return_address),
            ("scope", SCOPES),
            ("state", &state),
            ("nonce", &nonce),
            ("code_challenge", &challenge_of(&verifier)),
            ("code_challenge_method", "S256"),
        ])
    );
    Ok(Pending { listener, return_address, verifier, state, nonce, url })
}

/// Waits for the browser to come back, while the app that asked is still
/// there (`app`: its connection, which it closes to cancel), for as long as
/// `patience`. Then swaps what the browser brought for tokens.
pub fn finish(
    http: &Agent,
    server: &Server,
    pending: Pending,
    app: &impl AsFd,
    patience: Duration,
) -> Result<(Person, Tokens), Failure> {
    let back = wait(&pending, app, patience)?;
    let field = |name: &str| back.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str());
    if field("state") != Some(pending.state.as_str()) {
        return Err(Failure::new("The browser came back from a different sign-in. Please try again."));
    }
    if let Some(error) = field("error") {
        return Err(Failure::new(refusal(error, field("error_description").unwrap_or_default())));
    }
    let code = field("code")
        .filter(|c| !c.is_empty())
        .ok_or_else(|| Failure::new("The browser came back without a sign-in."))?;

    let answer = net::post_form(
        http,
        &server.token,
        &[
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", &pending.return_address),
            ("code_verifier", &pending.verifier),
            ("client_id", CLIENT_ID),
        ],
    )
    .map_err(|Unreachable(why)| Failure::new(why))?;
    if answer.status != 200 {
        return Err(Failure::new(refusal(
            text(&answer.json, "error"),
            text(&answer.json, "error_description"),
        )));
    }
    let tokens = tokens_from(&answer.json, None)
        .ok_or_else(|| Failure::new("The sign-in server didn't give its tokens."))?;
    if tokens.refresh.is_none() {
        return Err(Failure::new("The sign-in server didn't give a way to stay signed in."));
    }
    let claims = claims_of(text(&answer.json, "id_token"))
        .ok_or_else(|| Failure::new("The sign-in server didn't say who signed in."))?;
    check_id_token(&claims, server, &pending.nonce, now())?;

    // Kanidm's ID token doesn't always say everything; its user info does
    let info = net::get(http, &server.user_info, Some(&tokens.access))
        .map_err(|Unreachable(why)| Failure::new(why))?;
    let user = if info.status == 200 { info.json } else { Value::Null };
    if info.status == 200 && text(&user, "sub") != text(&claims, "sub") {
        return Err(Failure::new("The sign-in server's answers are about two different people."));
    }
    let either = |key: &str| {
        let said = text(&user, key);
        net::sanitise(if said.is_empty() { text(&claims, key) } else { said })
    };
    let person =
        Person { username: either("preferred_username"), name: either("name"), email: either("email") };
    if person.username.is_empty() {
        return Err(Failure::new("The sign-in server didn't say who signed in."));
    }
    Ok((person, tokens))
}

/// New tokens for a refresh token. The refresh token that comes back may be
/// new: the old one may not work again.
pub fn refresh(http: &Agent, server: &Server, refresh_token: &str) -> Result<Tokens, RefreshFailure> {
    let answer = net::post_form(
        http,
        &server.token,
        &[("grant_type", "refresh_token"), ("refresh_token", refresh_token), ("client_id", CLIENT_ID)],
    )
    .map_err(|Unreachable(why)| RefreshFailure::Unreachable(why))?;
    if answer.status == 200 {
        return tokens_from(&answer.json, Some(refresh_token))
            .ok_or_else(|| RefreshFailure::Unreachable(format!("{} gave no token.", server.host)));
    }
    match text(&answer.json, "error") {
        "invalid_grant" | "invalid_request" | "unauthorized_client" | "invalid_client" | "invalid_scope" => {
            Err(RefreshFailure::SignInAgain)
        }
        _ => Err(RefreshFailure::Unreachable(format!("{} answered HTTP {}.", server.host, answer.status))),
    }
}

/// Gives a refresh token back (RFC 7009) so it can't be used again, if the
/// server takes them. Whether it did or not, it's forgotten here.
pub fn revoke(http: &Agent, server: &Server, refresh_token: &str) -> bool {
    let Some(revocation) = &server.revocation else { return false };
    net::post_form(
        http,
        revocation,
        &[("token", refresh_token), ("token_type_hint", "refresh_token"), ("client_id", CLIENT_ID)],
    )
    .is_ok_and(|a| a.status == 200)
}

fn tokens_from(answer: &Value, old_refresh: Option<&str>) -> Option<Tokens> {
    let access = text(answer, "access_token");
    if access.is_empty() {
        return None;
    }
    let refresh =
        Some(text(answer, "refresh_token")).filter(|r| !r.is_empty()).or(old_refresh).map(str::to_owned);
    let lasts = answer.get("expires_in").and_then(Value::as_u64).filter(|&s| s > 0).unwrap_or(300);
    // A minute early, or a tenth of it for short ones, so it's not used as it runs out
    let margin = if lasts > 600 { 60 } else { lasts / 10 };
    Some(Tokens {
        access: access.to_owned(),
        refresh,
        expires: Instant::now() + Duration::from_secs(lasts - margin),
    })
}

fn refusal(error: &str, description: &str) -> String {
    let said = match error {
        "access_denied" => "The sign-in was refused, or you said no to it.".to_owned(),
        "invalid_request" | "invalid_grant" => "The sign-in server refused the sign-in.".to_owned(),
        "unauthorized_client" | "invalid_client" => "The sign-in server won't let this computer sign in.".to_owned(),
        "invalid_scope" => {
            "The sign-in server won't let you use your organisation's calendars. You might not be in the group that can."
                .to_owned()
        }
        other => format!("The sign-in server refused the sign-in ({}).", net::sanitise(other)),
    };
    if description.is_empty() { said } else { format!("{said} It said: {}", net::sanitise(description)) }
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Checks the ID token is the one this sign-in should have: who it's from, who
/// it's for, for which sign-in, and still current. It came straight from the
/// server over HTTPS, so its signature isn't what vouches for it here.
fn check_id_token(claims: &Value, server: &Server, nonce: &str, now: u64) -> Result<(), Failure> {
    if text(claims, "iss") != server.issuer {
        return Err(Failure::new("The sign-in is from another sign-in server."));
    }
    let audience = claims.get("aud");
    let for_us = match audience {
        Some(Value::String(a)) => a == CLIENT_ID,
        Some(Value::Array(all)) => all.iter().any(|a| a.as_str() == Some(CLIENT_ID)),
        _ => false,
    };
    if !for_us {
        return Err(Failure::new("The sign-in is for another app."));
    }
    if text(claims, "nonce") != nonce {
        return Err(Failure::new("The sign-in is from another attempt. Please try again."));
    }
    if claims.get("exp").and_then(Value::as_u64).unwrap_or(0) <= now {
        return Err(Failure::new("The sign-in has expired already: is this computer's clock right?"));
    }
    Ok(())
}

/// What's in a JWT, unchecked.
fn claims_of(jwt: &str) -> Option<Value> {
    let mut parts = jwt.split('.');
    let (_, payload, _, None) = (parts.next()?, parts.next()?, parts.next()?, parts.next()) else {
        return None;
    };
    let bytes = URL_SAFE_NO_PAD.decode(payload.trim_end_matches('=')).ok()?;
    serde_json::from_slice::<Value>(&bytes).ok().filter(Value::is_object)
}

/// `bytes` of the kernel's randomness, as base64url.
fn random_text(bytes: usize) -> Result<String, Failure> {
    let mut random = vec![0u8; bytes];
    getrandom::fill(&mut random).map_err(|_| Failure::new("This computer couldn't make a random number."))?;
    Ok(URL_SAFE_NO_PAD.encode(random))
}

/// The S256 challenge for a PKCE verifier (RFC 7636).
fn challenge_of(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

fn form(fields: &[(&str, &str)]) -> String {
    fields.iter().map(|(k, v)| format!("{}={}", encode(k), encode(v))).collect::<Vec<_>>().join("&")
}

fn encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < bytes.len()
                && bytes[i + 1].is_ascii_hexdigit()
                && bytes[i + 2].is_ascii_hexdigit() =>
            {
                let hex = |b: u8| (b as char).to_digit(16).unwrap_or(0) as u8;
                out.push(hex(bytes[i + 1]) * 16 + hex(bytes[i + 2]));
                i += 2;
            }
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn query_of(target: &str) -> Vec<(String, String)> {
    let Some((_, query)) = target.split_once('?') else { return Vec::new() };
    query
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let (k, v) = p.split_once('=').unwrap_or((p, ""));
            (decode(k), decode(v))
        })
        .collect()
}

// ---- Where the browser comes back to ----

fn wait(pending: &Pending, app: &impl AsFd, patience: Duration) -> Result<Vec<(String, String)>, Failure> {
    let until = Instant::now() + patience;
    loop {
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(Failure::cancelled("Nobody signed in in the browser, so Candle stopped waiting."));
        }
        let mut fds =
            [PollFd::new(&pending.listener, PollFlags::IN), PollFd::new(app, PollFlags::IN | PollFlags::HUP)];
        let timeout = rustix::event::Timespec::try_from(left.min(Duration::from_secs(1))).ok();
        match poll(&mut fds, timeout.as_ref()) {
            Ok(_) | Err(rustix::io::Errno::INTR) => {}
            Err(e) => return Err(Failure::new(format!("Couldn't wait for the browser: {e}"))),
        }
        // The app closed its end (or said something, which it shouldn't): it's cancelled
        if !fds[1].revents().is_empty() {
            return Err(Failure::cancelled("Cancelled."));
        }
        if fds[0].revents().is_empty() {
            continue;
        }
        let Ok((mut browser, _)) = pending.listener.accept() else { continue };
        let Some(target) = read_request(&mut browser) else { continue };
        let path = target.split('?').next().unwrap_or_default();
        if path != "/" {
            reply(&mut browser, "404 Not Found", "Not here.");
            continue;
        }
        let fields = query_of(&target);
        let has = |name: &str| fields.iter().any(|(k, _)| k == name);
        if !has("code") && !has("error") {
            reply(&mut browser, "400 Bad Request", "This address is only for a sign-in coming back.");
            continue;
        }
        reply(
            &mut browser,
            "200 OK",
            if has("error") {
                "The sign-in didn't finish. Go back to the app to see why."
            } else {
                "You're signed in. You can close this tab and go back to the app."
            },
        );
        return Ok(fields);
    }
}

/// The target of a GET, "/?code=…", or None.
fn read_request(browser: &mut TcpStream) -> Option<String> {
    browser.set_nonblocking(false).ok()?;
    browser.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    let mut request = Vec::new();
    let mut buffer = [0u8; 4096];
    while request.len() < 32 * 1024 && !request.windows(4).any(|w| w == b"\r\n\r\n") {
        match browser.read(&mut buffer) {
            Ok(0) | Err(_) => break,
            Ok(n) => request.extend_from_slice(&buffer[..n]),
        }
    }
    let request = String::from_utf8_lossy(&request);
    let line = request.split("\r\n").next()?;
    let words: Vec<&str> = line.split(' ').collect();
    match words[..] {
        ["GET", target, _] => Some(target.to_owned()),
        _ => None,
    }
}

fn reply(browser: &mut TcpStream, status: &str, message: &str) {
    let page = format!(
        "<!DOCTYPE html><html lang=\"en\"><head><meta charset=\"utf-8\"><title>Candle</title>\
         <style>body{{font:16px system-ui,sans-serif;margin:4em auto;max-width:32em;padding:0 1em}}</style></head>\
         <body><h1>Your work account</h1><p>{message}</p></body></html>"
    );
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\n\
         Cache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nConnection: close\r\n\r\n",
        page.len()
    );
    let _ = browser.write_all(head.as_bytes());
    let _ = browser.write_all(page.as_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn server() -> Server {
        Server {
            host: "id.acme.test".into(),
            issuer: "https://id.acme.test/oauth2/openid/candle-mail".into(),
            authorize: "https://id.acme.test/ui/oauth2".into(),
            token: "https://id.acme.test/oauth2/token".into(),
            user_info: "https://id.acme.test/oauth2/openid/candle-mail/userinfo".into(),
            revocation: None,
        }
    }

    #[test]
    fn pkce_as_rfc_7636_says() {
        assert_eq!(
            challenge_of("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
        assert_eq!(random_text(32).unwrap().len(), 43);
        assert_ne!(random_text(16).unwrap(), random_text(16).unwrap());
    }

    #[test]
    fn addresses_encoded_and_read_back() {
        assert_eq!(encode("http://127.0.0.1:4000/"), "http%3A%2F%2F127.0.0.1%3A4000%2F");
        assert_eq!(form(&[("a", "b c"), ("d", "é")]), "a=b%20c&d=%C3%A9");
        assert_eq!(
            query_of("/?code=a%2Fb&state=x+y&bad=%zz&end=%4"),
            vec![
                ("code".into(), "a/b".into()),
                ("state".into(), "x y".into()),
                ("bad".into(), "%zz".into()),
                ("end".into(), "%4".into())
            ]
        );
        assert!(query_of("/").is_empty());
    }

    #[test]
    fn tokens_last_a_little_less_than_they_say() {
        let t = tokens_from(&json!({"access_token": "a", "expires_in": 900}), Some("old")).unwrap();
        assert_eq!(t.refresh.as_deref(), Some("old"));
        assert!(t.fresh() && (838..=840).contains(&t.seconds_left()));
        let t = tokens_from(&json!({"access_token": "a", "refresh_token": "new"}), Some("old")).unwrap();
        assert_eq!(t.refresh.as_deref(), Some("new"));
        assert!(t.seconds_left() <= 270);
        assert!(tokens_from(&json!({"refresh_token": "new"}), None).is_none());
    }

    #[test]
    fn id_tokens_checked() {
        let good =
            json!({"iss": server().issuer, "aud": "candle-mail", "nonce": "n", "exp": 2000, "sub": "s"});
        assert!(check_id_token(&good, &server(), "n", 1000).is_ok());
        let mut listed = good.clone();
        listed["aud"] = json!(["other", "candle-mail"]);
        assert!(check_id_token(&listed, &server(), "n", 1000).is_ok());
        for (key, value) in [
            ("iss", json!("https://evil.test/")),
            ("aud", json!("other")),
            ("nonce", json!("m")),
            ("exp", json!(999)),
        ] {
            let mut bad = good.clone();
            bad[key] = value;
            assert!(check_id_token(&bad, &server(), "n", 1000).is_err(), "{key}");
        }
        let jwt = format!("x.{}.y", URL_SAFE_NO_PAD.encode(good.to_string()));
        assert_eq!(claims_of(&jwt), Some(good));
        assert!(
            claims_of("x.y").is_none() && claims_of("a.b.c.d").is_none() && claims_of("x.!!.y").is_none()
        );
    }

    #[test]
    fn what_the_server_refused_in_words() {
        assert_eq!(refusal("access_denied", ""), "The sign-in was refused, or you said no to it.");
        assert!(refusal("weird\nthing", "and\x1b more").ends_with("(weird thing). It said: and  more"));
    }

    #[test]
    fn the_browser_comes_back_or_the_app_gives_up() {
        let pending = start(&server()).unwrap();
        assert!(pending.url.starts_with("https://id.acme.test/ui/oauth2?response_type=code&client_id=candle-mail&redirect_uri=http%3A%2F%2F127.0.0.1%3A"));
        assert!(pending.url.contains("code_challenge_method=S256"));
        let port = pending.listener.local_addr().unwrap().port();
        let (app, _app_end) = std::os::unix::net::UnixStream::pair().unwrap();
        let state = pending.state.clone();
        let browser = std::thread::spawn(move || {
            let get = |target: &str| {
                let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
                s.write_all(format!("GET {target} HTTP/1.1\r\nHost: x\r\n\r\n").as_bytes()).unwrap();
                let mut answer = String::new();
                s.read_to_string(&mut answer).unwrap();
                answer
            };
            assert!(get("/favicon.ico").starts_with("HTTP/1.1 404"));
            assert!(get("/?nothing=here").starts_with("HTTP/1.1 400"));
            assert!(get(&format!("/?code=abc&state={state}")).contains("You're signed in"));
        });
        let back = wait(&pending, &app, Duration::from_secs(10)).unwrap();
        browser.join().unwrap();
        assert!(back.contains(&("code".into(), "abc".into())));

        // The app hangs up: cancelled, at once
        let pending = start(&server()).unwrap();
        let (app, app_end) = std::os::unix::net::UnixStream::pair().unwrap();
        drop(app_end);
        let started = Instant::now();
        let e = wait(&pending, &app, Duration::from_secs(10)).err().unwrap();
        assert!(e.cancelled && started.elapsed() < Duration::from_secs(2));
        // Nobody comes
        let (app, _app_end) = std::os::unix::net::UnixStream::pair().unwrap();
        assert!(wait(&pending, &app, Duration::from_millis(300)).err().unwrap().cancelled);
    }
}
