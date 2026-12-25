//! candle-accounts: keeps the work account of each person on this computer,
//! and gives Candle's apps short-lived tokens for it, so they sign in once,
//! for calendars, contacts and in time mail, and no app keeps a refresh token.
//!
//! It's only on this computer: it listens on a Unix socket, which systemd
//! makes, readable and writable by the candle-accounts group alone. Candle's
//! apps are installed set-group-ID candle-accounts, and only programs running
//! as that group are listened to: a program someone runs can't ask for their
//! tokens, and as the kernel won't let other programs look inside a
//! set-group-ID one, can't take them from Candle's apps either. Who's asking
//! is the kernel's word (SO_PEERCRED), and each person only ever gets their
//! own account.
//!
//! The refresh tokens are in files only this service can read, encrypted
//! with a key that systemd keeps for it (see store.rs). Access tokens are only
//! in memory, here and in the apps, and last a quarter of an hour.
//!
//! An app sends one request, a line of JSON, and gets one answer (sign-in
//! gets two), then the connection's closed:
//!   {"ask":"status"}   → {"account":{…}|null,"joined":"id.acme.example.com"|null}
//!   {"ask":"token"}    → {"token":"…","expiresIn":840,"server":"https://mail.acme.example.com"}
//!                        ("renew":true for a new one, when the old one was refused)
//!   {"ask":"sign-in"}  → {"browse":"https://…"}, which the app opens in the browser, then
//!                        {"account":{…}} once they've signed in. Closing the connection cancels.
//!                        ("server":"id.acme.example.com" if this computer hasn't joined one)
//!   {"ask":"sign-out"} → {"done":true}
//! or {"error":"sign-in-again"|"no-account"|"unreachable"|"refused"|"cancelled","message":"…"}.

mod net;
mod signin;
mod store;

use std::collections::HashMap;
use std::fmt;
use std::io::{self, Read, Write};
use std::os::fd::FromRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};
use ureq::Agent;

use signin::{RefreshFailure, Server, Tokens};
use store::{Store, Stored};

/// What went wrong, in words for the person using the app.
#[derive(Debug)]
pub struct Failure {
    pub message: String,
    pub cancelled: bool,
}

impl Failure {
    pub fn new(message: impl Into<String>) -> Self {
        Self { message: message.into(), cancelled: false }
    }

    pub fn cancelled(message: impl Into<String>) -> Self {
        Self { message: message.into(), cancelled: true }
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl From<io::Error> for Failure {
    fn from(e: io::Error) -> Self {
        Failure::new(e.to_string())
    }
}

struct Settings {
    /// For testing: a socket of its own, rather than systemd's.
    socket: Option<PathBuf>,
    state: PathBuf,
    key: PathBuf,
    /// The group Candle's apps run as.
    group: u32,
    /// Where candle-directory says which sign-in server this computer joined.
    joined: PathBuf,
    /// For testing: the organisation's server, rather than mail. and the organisation's address.
    server: Option<String>,
}

fn settings(args: &[String]) -> Result<Settings, String> {
    let mut socket = None;
    let mut state = std::env::var_os("STATE_DIRECTORY").map(PathBuf::from);
    let mut key =
        std::env::var_os("CREDENTIALS_DIRECTORY").map(|d| PathBuf::from(d).join("candle-accounts.key"));
    let mut group_name = "candle-accounts".to_owned();
    let mut group_id = None;
    let mut joined = PathBuf::from("/etc/candle/directory");
    let mut server = None;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let mut value = || args.next().cloned().ok_or_else(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--socket" => socket = Some(PathBuf::from(value()?)),
            "--state" => state = Some(PathBuf::from(value()?)),
            "--key" => key = Some(PathBuf::from(value()?)),
            "--group" => group_name = value()?,
            "--group-id" => group_id = Some(value()?.parse().map_err(|_| "--group-id is a number")?),
            "--joined" => joined = PathBuf::from(value()?),
            "--server" => server = Some(value()?.trim_end_matches('/').to_owned()),
            other => return Err(format!("candle-accounts doesn't know {other:?}")),
        }
    }
    let group = match group_id {
        Some(id) => id,
        None => group_id_of(&group_name).ok_or_else(|| format!("there's no group called {group_name}"))?,
    };
    Ok(Settings {
        socket,
        state: state.ok_or("where's its folder? (--state, or systemd's StateDirectory=)")?,
        key: key.ok_or("where's its key? (--key, or systemd's LoadCredentialEncrypted=)")?,
        group,
        joined,
        server,
    })
}

fn group_id_of(name: &str) -> Option<u32> {
    std::fs::read_to_string("/etc/group")
        .ok()?
        .lines()
        .map(|l| l.split(':').collect::<Vec<_>>())
        .find(|f| f.len() >= 3 && f[0] == name)
        .and_then(|f| f[2].parse().ok())
}

/// Where the service's key is kept, sealed by systemd-creds: with the TPM
/// where there is one, otherwise with the computer's own credential secret.
const KEY_CREDENTIAL: &str = "/etc/credstore.encrypted/candle-accounts.key";

/// Makes the service's key, unless the one there can still be opened, from
/// candle-accounts-key.service, as root, before the service starts. One that
/// can't be (a new TPM, say) is replaced, and the accounts it kept are
/// forgotten: people sign in again.
fn make_key() -> io::Result<()> {
    use std::process::{Command, Stdio};
    let path = std::path::Path::new(KEY_CREDENTIAL);
    let creds = || {
        let mut c = Command::new("systemd-creds");
        c.arg("--name=candle-accounts.key");
        c
    };
    if path.exists()
        && creds().args(["decrypt", KEY_CREDENTIAL, "-"]).stdout(Stdio::null()).status()?.success()
    {
        return Ok(());
    }
    if path.exists() {
        eprintln!("The work accounts' key can't be opened any more, so a new one's being made");
    }
    std::fs::create_dir_all(path.parent().expect("a folder"))?;
    let mut key = [0u8; 32];
    getrandom::fill(&mut key).map_err(|e| io::Error::other(e.to_string()))?;
    let new = path.with_extension("new");
    let _ = std::fs::remove_file(&new);
    // The key goes on systemd-creds' standard input, never its command line.
    // No PCRs: an update to the firmware or boot loader mustn't lose it.
    let mut child = creds()
        .args(["encrypt", "--with-key=auto", "--tpm2-pcrs=", "-"])
        .arg(&new)
        .stdin(Stdio::piped())
        .spawn()?;
    child.stdin.take().expect("piped").write_all(&key)?;
    if !child.wait()?.success() {
        return Err(io::Error::other("systemd-creds couldn't seal the key"));
    }
    std::fs::rename(&new, path)
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args == ["--make-key"] {
        if let Err(e) = make_key() {
            eprintln!("candle-accounts: {e}");
            std::process::exit(1);
        }
        return;
    }
    let settings = match settings(&args) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("candle-accounts: {e}");
            std::process::exit(2);
        }
    };
    if let Err(e) = run(settings) {
        eprintln!("candle-accounts: {e}");
        std::process::exit(1);
    }
}

fn run(settings: Settings) -> io::Result<()> {
    let key = std::fs::read(&settings.key)?;
    let store = Store::new(settings.state.clone(), &key)?;
    drop(key);
    let listener = match &settings.socket {
        Some(path) => {
            let _ = std::fs::remove_file(path);
            UnixListener::bind(path)?
        }
        None => systemds_socket()
            .ok_or_else(|| io::Error::other("start it from candle-accounts.socket, or give it --socket"))?,
    };
    let service =
        Arc::new(Service { settings, store, http: net::agent(), people: Mutex::new(HashMap::new()) });
    let open = Arc::new(AtomicUsize::new(0));
    for connection in listener.incoming() {
        let Ok(connection) = connection else { continue };
        // Many at once is something going wrong, not people using apps
        if open.fetch_add(1, Ordering::SeqCst) >= 64 {
            open.fetch_sub(1, Ordering::SeqCst);
            continue;
        }
        let (service, open) = (service.clone(), open.clone());
        std::thread::spawn(move || {
            service.serve(connection);
            open.fetch_sub(1, Ordering::SeqCst);
        });
    }
    Ok(())
}

/// The socket systemd listens on for it (sd_listen_fds), if it was started that way.
fn systemds_socket() -> Option<UnixListener> {
    let ours = std::env::var("LISTEN_PID").ok()?.parse::<u32>().ok()? == std::process::id();
    let one = std::env::var("LISTEN_FDS").ok()? == "1";
    // SAFETY: systemd passed exactly one socket, as file descriptor 3, to this process.
    (ours && one).then(|| unsafe { UnixListener::from_raw_fd(3) })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    ask: String,
    #[serde(default)]
    renew: bool,
    #[serde(default)]
    server: Option<String>,
}

/// One person's account, as far as it's been read, and their tokens.
#[derive(Default)]
struct Slot {
    read: bool,
    stored: Option<Stored>,
    server: Option<Server>,
    tokens: Option<Tokens>,
}

struct Service {
    settings: Settings,
    store: Store,
    http: Agent,
    people: Mutex<HashMap<u32, Arc<Mutex<Slot>>>>,
}

fn error(kind: &str, message: impl fmt::Display) -> Value {
    json!({ "error": kind, "message": message.to_string() })
}

fn account_json(s: &Stored) -> Value {
    json!({
        "signIn": s.sign_in,
        "server": s.server,
        "username": s.username,
        "name": s.name,
        "email": s.email,
        "needsSignIn": s.refresh_token.is_none(),
    })
}

impl Service {
    fn serve(&self, mut connection: UnixStream) {
        let Some((uid, gid)) = peer(&connection) else { return };
        if gid != self.settings.group {
            // The socket's permissions should mean this never happens
            eprintln!("Refused a program of user {uid} that isn't one of Candle's apps");
            return;
        }
        let Some(request) = read_request(&mut connection) else {
            let _ =
                send(&mut connection, &error("refused", "That isn't something candle-accounts understands."));
            return;
        };
        let answer = match request.ask.as_str() {
            "status" => self.status(uid),
            "token" => self.token(uid, request.renew),
            "sign-in" => self.sign_in(uid, request.server.as_deref(), &mut connection),
            "sign-out" => self.sign_out(uid),
            _ => error("refused", "That isn't something candle-accounts understands."),
        };
        let _ = send(&mut connection, &answer);
    }

    fn slot(&self, uid: u32) -> Arc<Mutex<Slot>> {
        self.people.lock().unwrap_or_else(|e| e.into_inner()).entry(uid).or_default().clone()
    }

    /// Their slot, with what's kept of their account read in.
    fn read(&self, uid: u32, slot: &mut Slot) -> Result<(), Value> {
        if !slot.read {
            slot.stored = self
                .store
                .load(uid)
                .map_err(|e| error("refused", format!("Couldn't read your work account: {e}")))?;
            slot.read = true;
        }
        Ok(())
    }

    fn joined(&self) -> Option<String> {
        net::host_of(&std::fs::read_to_string(&self.settings.joined).ok()?).ok()
    }

    /// The organisation's server for calendars, contacts and mail: Ember Cloud
    /// puts an organisation's services under one address, so id.acme.example.com's
    /// is mail.acme.example.com.
    fn server_for(&self, sign_in: &str) -> String {
        if let Some(testing) = &self.settings.server {
            return testing.clone();
        }
        let organisation = sign_in.split_once('.').map_or(sign_in, |(_, rest)| rest);
        format!("https://mail.{organisation}")
    }

    fn status(&self, uid: u32) -> Value {
        let slot = self.slot(uid);
        let mut slot = slot.lock().unwrap_or_else(|e| e.into_inner());
        if let Err(e) = self.read(uid, &mut slot) {
            return e;
        }
        json!({ "account": slot.stored.as_ref().map(account_json), "joined": self.joined() })
    }

    fn token(&self, uid: u32, renew: bool) -> Value {
        let slot = self.slot(uid);
        // Held while refreshing: refresh tokens change each time, so only one at once
        let mut slot = slot.lock().unwrap_or_else(|e| e.into_inner());
        if let Err(e) = self.read(uid, &mut slot) {
            return e;
        }
        let Some(stored) = slot.stored.clone() else {
            return error("no-account", "You haven't signed in to your work account on this computer.");
        };
        let Some(refresh_token) = stored.refresh_token.clone() else {
            return error("sign-in-again", "Your work account needs you to sign in again.");
        };
        let answer =
            |t: &Tokens| json!({ "token": t.access, "expiresIn": t.seconds_left(), "server": stored.server });
        if let Some(tokens) = slot.tokens.as_ref().filter(|t| !renew && t.fresh()) {
            return answer(tokens);
        }
        if slot.server.is_none() {
            match signin::discover(&self.http, &stored.sign_in) {
                Ok(server) => slot.server = Some(server),
                Err(e) => return error("unreachable", e),
            }
        }
        let server = slot.server.clone().expect("discovered");
        match signin::refresh(&self.http, &server, &refresh_token) {
            Ok(tokens) => {
                if tokens.refresh != stored.refresh_token {
                    // The old one may not work again, so the new one's kept before it's used
                    let mut kept = stored.clone();
                    kept.refresh_token = tokens.refresh.clone();
                    if let Err(e) = self.store.save(uid, &kept) {
                        return error("refused", format!("Couldn't keep your work account: {e}"));
                    }
                    slot.stored = Some(kept);
                }
                let reply = answer(&tokens);
                slot.tokens = Some(tokens);
                reply
            }
            Err(RefreshFailure::SignInAgain) => {
                let mut kept = stored.clone();
                kept.refresh_token = None;
                let _ = self.store.save(uid, &kept);
                slot.stored = Some(kept);
                slot.tokens = None;
                eprintln!("User {uid}'s work account needs them to sign in again");
                error("sign-in-again", "Your work account needs you to sign in again.")
            }
            Err(RefreshFailure::Unreachable(why)) => error("unreachable", why),
        }
    }

    fn sign_in(&self, uid: u32, typed: Option<&str>, connection: &mut UnixStream) -> Value {
        let host = match (self.joined(), typed) {
            (Some(joined), None) => joined,
            (Some(joined), Some(typed)) if net::host_of(typed).ok().as_deref() == Some(joined.as_str()) => {
                joined
            }
            (Some(joined), Some(_)) => {
                return error(
                    "refused",
                    format!("This computer belongs to the organisation at {joined}, so it signs in there."),
                );
            }
            (None, Some(typed)) => match net::host_of(typed) {
                Ok(host) => host,
                Err(e) => return error("refused", e),
            },
            (None, None) => {
                return error(
                    "refused",
                    "Type your organisation's sign-in server, such as id.acme.example.com.",
                );
            }
        };
        let server_url = self.server_for(&host);
        // Its server is there, before they sign in for nothing
        if let Err(net::Unreachable(why)) =
            net::get(&self.http, &format!("{server_url}/.well-known/caldav"), None)
        {
            return error(
                "unreachable",
                format!(
                    "Can't reach your organisation's calendars at {server_url}. They may not be set up yet. ({why})"
                ),
            );
        }
        let server = match signin::discover(&self.http, &host) {
            Ok(server) => server,
            Err(e) => return error("refused", e),
        };
        let pending = match signin::start(&server) {
            Ok(p) => p,
            Err(e) => return error("refused", e),
        };
        if send(connection, &json!({ "browse": pending.url })).is_err() {
            return error("cancelled", "Cancelled.");
        }
        let (person, tokens) =
            match signin::finish(&self.http, &server, pending, connection, Duration::from_secs(600)) {
                Ok(done) => done,
                Err(e) if e.cancelled => return error("cancelled", e),
                Err(e) => return error("refused", e),
            };
        let stored = Stored {
            sign_in: host.clone(),
            server: server_url,
            username: person.username,
            name: person.name,
            email: person.email,
            refresh_token: tokens.refresh.clone(),
        };
        let slot = self.slot(uid);
        let mut slot = slot.lock().unwrap_or_else(|e| e.into_inner());
        let _ = self.read(uid, &mut slot);
        if let Err(e) = self.store.save(uid, &stored) {
            return error("refused", format!("Couldn't keep your work account: {e}"));
        }
        // Signed in again, or as someone else: the old refresh token's given back
        let old = slot.stored.take().and_then(|s| s.refresh_token.map(|t| (slot.server.clone(), t)));
        slot.stored = Some(stored.clone());
        slot.server = Some(server.clone());
        slot.tokens = Some(tokens);
        drop(slot);
        if let Some((old_server, old_token)) = old {
            signin::revoke(&self.http, &old_server.unwrap_or(server), &old_token);
        }
        eprintln!("User {uid} signed in to {host} as {}", stored.username);
        json!({ "account": account_json(&stored) })
    }

    fn sign_out(&self, uid: u32) -> Value {
        let slot = self.slot(uid);
        let mut slot = slot.lock().unwrap_or_else(|e| e.into_inner());
        let _ = self.read(uid, &mut slot);
        if let Err(e) = self.store.remove(uid) {
            return error("refused", format!("Couldn't forget your work account: {e}"));
        }
        let stored = slot.stored.take();
        let server = slot.server.take();
        slot.tokens = None;
        drop(slot);
        if let Some(Stored { sign_in, refresh_token: Some(token), .. }) = stored {
            let server = server.or_else(|| signin::discover(&self.http, &sign_in).ok());
            let given_back = server.is_some_and(|s| signin::revoke(&self.http, &s, &token));
            eprintln!(
                "User {uid} signed out of {sign_in}{}",
                if given_back { "" } else { ", but the sign-in server couldn't be told" }
            );
        }
        json!({ "done": true })
    }
}

/// Who's at the other end, as the kernel says: their user ID, and the group
/// they were running as when they connected (their effective ones).
#[cfg(any(target_os = "linux", target_os = "android"))]
fn peer(connection: &UnixStream) -> Option<(u32, u32)> {
    let cred = rustix::net::sockopt::socket_peercred(connection).ok()?;
    Some((cred.uid.as_raw(), cred.gid.as_raw()))
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn peer(connection: &UnixStream) -> Option<(u32, u32)> {
    use std::os::fd::AsRawFd;
    let (mut uid, mut gid) = (0, 0);
    // SAFETY: a connected Unix socket, and two places for the answer.
    (unsafe { libc::getpeereid(connection.as_raw_fd(), &mut uid, &mut gid) } == 0).then_some((uid, gid))
}

/// One line of JSON, and nothing after it.
fn read_request(connection: &mut UnixStream) -> Option<Request> {
    connection.set_read_timeout(Some(Duration::from_secs(10))).ok()?;
    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        match connection.read(&mut byte) {
            Ok(1) if byte[0] == b'\n' => break,
            Ok(1) if line.len() < 4096 => line.push(byte[0]),
            _ => return None,
        }
    }
    connection.set_read_timeout(None).ok()?;
    serde_json::from_slice(&line).ok()
}

fn send(connection: &mut UnixStream, answer: &Value) -> io::Result<()> {
    let mut line = serde_json::to_vec(answer)?;
    line.push(b'\n');
    connection.write_all(&line)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_from_its_options() {
        let args: Vec<String> = [
            "--socket",
            "/tmp/s",
            "--state",
            "/tmp/st",
            "--key",
            "/tmp/k",
            "--group-id",
            "996",
            "--server",
            "https://mail.acme.test:9443/",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let s = settings(&args).unwrap();
        assert_eq!(s.group, 996);
        assert_eq!(s.server.as_deref(), Some("https://mail.acme.test:9443"));
        assert!(settings(&["--nonsense".to_string()]).is_err());
        assert!(settings(&["--group-id".to_string()]).is_err());
    }

    #[test]
    fn the_kernel_says_whos_asking() {
        let (a, _b) = UnixStream::pair().unwrap();
        assert_eq!(
            peer(&a),
            Some((rustix::process::geteuid().as_raw(), rustix::process::getegid().as_raw()))
        );
    }

    #[test]
    fn one_line_of_json_only() {
        let ask = |bytes: &[u8]| {
            let (mut a, mut b) = UnixStream::pair().unwrap();
            b.write_all(bytes).unwrap();
            drop(b);
            read_request(&mut a)
        };
        assert_eq!(
            ask(b"{\"ask\":\"token\",\"renew\":true}\n").map(|r| (r.ask, r.renew)),
            Some(("token".into(), true))
        );
        assert!(ask(b"{\"ask\":\"token\"}").is_none()); // no end of line
        assert!(ask(b"{\"ask\":\"token\",\"extra\":1}\n").is_none());
        assert!(ask(b"not json\n").is_none());
        let mut long = vec![b' '; 5000];
        long.extend_from_slice(b"{\"ask\":\"status\"}\n");
        assert!(ask(&long).is_none());
    }
}
