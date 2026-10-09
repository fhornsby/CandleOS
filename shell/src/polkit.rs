//! Polkit authentication agent: the password prompt when an app needs
//! administrator rights (mounting a disk, changing system settings,
//! installing software).
//!
//! polkitd asks the agent registered for the session to authenticate the
//! user (`BeginAuthentication`). The agent never checks the password
//! itself: it runs polkit's helper (through `/run/polkit/agent-helper.socket`
//! where polkit has one, else the setuid `polkit-agent-helper-1`), relays
//! the PAM conversation between the helper and the dialog, and the helper
//! reports the result to polkitd. The protocol is the one libpolkit-agent
//! speaks: user name and cookie lines in, `PAM_PROMPT_ECHO_OFF …`,
//! `PAM_ERROR_MSG …`, `SUCCESS` or `FAILURE` lines out.

use std::{
    collections::HashMap,
    ffi::CStr,
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

use iced::{
    Subscription,
    futures::{SinkExt, StreamExt, channel::mpsc},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader},
    sync::mpsc as tmpsc,
};
use tracing::{debug, info, warn};
use zbus::zvariant::{OwnedValue, Value};

const AGENT_PATH: &str = "/org/freedesktop/PolicyKit1/AuthenticationAgent";
const HELPER_SOCKET: &str = "/run/polkit/agent-helper.socket";
const HELPERS: &[&str] = &["/usr/lib/polkit-1/polkit-agent-helper-1", "/usr/libexec/polkit-agent-helper-1"];

#[derive(Debug, Clone)]
pub struct Request {
    pub id: u64,
    /// What the app wants to do, from the action's policy.
    pub message: String,
    /// Who has to authenticate: the user's display name.
    pub user: String,
    /// Some actions need an administrator other than the user.
    pub is_other_user: bool,
}

#[derive(Debug, Clone)]
pub enum Event {
    Begin(Request),
    /// The helper asks for input: usually "Password: ".
    Prompt {
        id: u64,
        prompt: String,
        echo: bool,
    },
    /// A message to show, e.g. "Your password has expired".
    Message {
        id: u64,
        text: String,
        error: bool,
    },
    /// The password was wrong; the conversation starts again.
    Failed {
        id: u64,
    },
    /// Done, cancelled or impossible: close the dialog.
    End {
        id: u64,
    },
}

#[derive(Debug)]
pub enum Reply {
    Response(String),
    Cancel,
}

/// Open conversations by id: their cookie and where the dialog's replies go.
type Pending = HashMap<u64, (String, tmpsc::UnboundedSender<Reply>)>;
static PENDING: Mutex<Option<Pending>> = Mutex::new(None);
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// Answer the helper's prompt, or cancel the request.
pub fn reply(id: u64, reply: Reply) {
    if let Some((_, sender)) = PENDING.lock().unwrap().as_ref().and_then(|p| p.get(&id)) {
        let _ = sender.send(reply);
    }
}

#[derive(Debug, zbus::DBusError)]
#[zbus(prefix = "org.freedesktop.PolicyKit1.Error")]
enum PolkitError {
    #[zbus(error)]
    ZBus(zbus::Error),
    Failed(String),
    Cancelled(String),
}

struct Agent {
    events: mpsc::UnboundedSender<Event>,
}

enum Outcome {
    Success,
    /// Wrong password (after at least one prompt): try again.
    Failure,
    Cancelled,
    /// The helper could not be run or ended without asking anything.
    Unavailable,
}

#[zbus::interface(name = "org.freedesktop.PolicyKit1.AuthenticationAgent")]
impl Agent {
    async fn begin_authentication(
        &self,
        action_id: String,
        message: String,
        _icon_name: String,
        _details: HashMap<String, String>,
        cookie: String,
        identities: Vec<(String, HashMap<String, OwnedValue>)>,
    ) -> Result<(), PolkitError> {
        let Some(uid) = choose_identity(&identities) else {
            return Err(PolkitError::Failed("No user to authenticate as".into()));
        };
        let Some((login, display)) = user(uid) else {
            return Err(PolkitError::Failed(format!("Unknown user {uid}")));
        };
        info!(action_id, user = login, "Authentication requested");
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let (sender, mut replies) = tmpsc::unbounded_channel();
        PENDING.lock().unwrap().get_or_insert_default().insert(id, (cookie.clone(), sender));
        let request = Request {
            id,
            message,
            user: display,
            // SAFETY: getuid cannot fail.
            is_other_user: uid != unsafe { libc::getuid() },
        };
        let _ = self.events.unbounded_send(Event::Begin(request));

        let result = loop {
            match converse(id, &login, &cookie, &mut replies, &self.events).await {
                Outcome::Success => break Ok(()),
                Outcome::Failure => {
                    let _ = self.events.unbounded_send(Event::Failed { id });
                }
                Outcome::Cancelled => break Err(PolkitError::Cancelled("Cancelled by the user".into())),
                Outcome::Unavailable => {
                    break Err(PolkitError::Failed("The polkit helper is not available".into()));
                }
            }
        };
        PENDING.lock().unwrap().get_or_insert_default().remove(&id);
        let _ = self.events.unbounded_send(Event::End { id });
        result
    }

    async fn cancel_authentication(&self, cookie: String) {
        let pending = PENDING.lock().unwrap();
        if let Some((_, sender)) = pending.as_ref().and_then(|p| p.values().find(|(c, _)| *c == cookie)) {
            let _ = sender.send(Reply::Cancel);
        }
    }
}

/// The current user if polkit accepts them, else the first administrator
/// it offers.
fn choose_identity(identities: &[(String, HashMap<String, OwnedValue>)]) -> Option<u32> {
    let uids: Vec<u32> = identities
        .iter()
        .filter(|(kind, _)| kind == "unix-user")
        .filter_map(|(_, details)| u32::try_from(&**details.get("uid")?).ok())
        .collect();
    // SAFETY: getuid cannot fail.
    let me = unsafe { libc::getuid() };
    uids.iter().copied().find(|uid| *uid == me).or(uids.first().copied())
}

/// Login name and display name of a user.
fn user(uid: u32) -> Option<(String, String)> {
    // SAFETY: getpwuid returns static storage or null; the strings are
    // copied before any other passwd call.
    unsafe {
        let pw = libc::getpwuid(uid);
        if pw.is_null() {
            return None;
        }
        let login = CStr::from_ptr((*pw).pw_name).to_string_lossy().into_owned();
        let gecos = if (*pw).pw_gecos.is_null() {
            String::new()
        } else {
            CStr::from_ptr((*pw).pw_gecos).to_string_lossy().split(',').next().unwrap_or("").trim().to_owned()
        };
        let display = if gecos.is_empty() { login.clone() } else { gecos };
        Some((login, display))
    }
}

/// One run of the helper: relay its PAM conversation until it says how it
/// went.
async fn converse(
    id: u64,
    login: &str,
    cookie: &str,
    replies: &mut tmpsc::UnboundedReceiver<Reply>,
    events: &mpsc::UnboundedSender<Event>,
) -> Outcome {
    let (reader, mut writer, _child): (
        Box<dyn tokio::io::AsyncRead + Unpin + Send>,
        Box<dyn AsyncWrite + Unpin + Send>,
        _,
    ) = match tokio::net::UnixStream::connect(HELPER_SOCKET).await {
        Ok(stream) => {
            let (read, mut write) = stream.into_split();
            if write.write_all(format!("{login}\n").as_bytes()).await.is_err() {
                return Outcome::Unavailable;
            }
            (Box::new(read), Box::new(write), None)
        }
        Err(_) => {
            let Some(helper) = HELPERS.iter().find(|h| std::path::Path::new(h).exists()) else {
                warn!("No polkit helper found");
                return Outcome::Unavailable;
            };
            let child = tokio::process::Command::new(helper)
                .arg(login)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .kill_on_drop(true)
                .spawn();
            let mut child = match child {
                Ok(child) => child,
                Err(err) => {
                    warn!("Cannot run {helper}: {err}");
                    return Outcome::Unavailable;
                }
            };
            let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
                return Outcome::Unavailable;
            };
            (Box::new(stdout), Box::new(stdin), Some(child))
        }
    };
    // The cookie goes in on stdin, where other processes cannot see it.
    if writer.write_all(format!("{cookie}\n").as_bytes()).await.is_err() {
        return Outcome::Unavailable;
    }
    let mut lines = BufReader::new(reader).lines();
    let mut prompted = false;
    loop {
        let line = tokio::select! {
            line = lines.next_line() => line,
            reply = replies.recv() => match reply {
                Some(Reply::Cancel) | None => return Outcome::Cancelled,
                // An answer nobody asked for: ignore it.
                Some(Reply::Response(_)) => continue,
            },
        };
        let Ok(Some(line)) = line else {
            return if prompted { Outcome::Failure } else { Outcome::Unavailable };
        };
        let line = unescape(&line);
        debug!(line = line.split(' ').next(), "polkit helper");
        let (prompt, echo) = if let Some(prompt) = line.strip_prefix("PAM_PROMPT_ECHO_OFF ") {
            (prompt, false)
        } else if let Some(prompt) = line.strip_prefix("PAM_PROMPT_ECHO_ON ") {
            (prompt, true)
        } else if let Some(text) = line.strip_prefix("PAM_ERROR_MSG ") {
            let _ = events.unbounded_send(Event::Message { id, text: text.to_owned(), error: true });
            continue;
        } else if let Some(text) = line.strip_prefix("PAM_TEXT_INFO ") {
            let _ = events.unbounded_send(Event::Message { id, text: text.to_owned(), error: false });
            continue;
        } else if line.starts_with("SUCCESS") {
            return Outcome::Success;
        } else if line.starts_with("FAILURE") {
            return if prompted { Outcome::Failure } else { Outcome::Unavailable };
        } else {
            warn!("Unexpected line from the polkit helper");
            return Outcome::Unavailable;
        };
        prompted = true;
        let _ = events.unbounded_send(Event::Prompt { id, prompt: prompt.to_owned(), echo });
        let response = match replies.recv().await {
            Some(Reply::Response(response)) => response,
            Some(Reply::Cancel) | None => return Outcome::Cancelled,
        };
        if writer.write_all(format!("{response}\n").as_bytes()).await.is_err() {
            return Outcome::Failure;
        }
    }
}

/// Undo `g_strescape`: C escapes and octal bytes.
fn unescape(line: &str) -> String {
    let bytes = line.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'\\' || i + 1 == bytes.len() {
            out.push(bytes[i]);
            i += 1;
            continue;
        }
        i += 1;
        match bytes[i] {
            b'n' => out.push(b'\n'),
            b't' => out.push(b'\t'),
            b'r' => out.push(b'\r'),
            b'b' => out.push(8),
            b'f' => out.push(12),
            b'v' => out.push(11),
            b'0'..=b'7' => {
                let mut value = 0u32;
                let mut digits = 0;
                while digits < 3 && i < bytes.len() && (b'0'..=b'7').contains(&bytes[i]) {
                    value = value * 8 + u32::from(bytes[i] - b'0');
                    i += 1;
                    digits += 1;
                }
                out.push(value as u8);
                continue;
            }
            other => out.push(other),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The logind session this shell runs in, which polkit asks about.
async fn session_id(system: &zbus::Connection) -> Option<String> {
    if let Ok(id) = std::env::var("XDG_SESSION_ID") {
        return Some(id);
    }
    let manager = zbus::Proxy::new(
        system,
        "org.freedesktop.login1",
        "/org/freedesktop/login1",
        "org.freedesktop.login1.Manager",
    )
    .await
    .ok()?;
    let path: zbus::zvariant::OwnedObjectPath =
        manager.call("GetSessionByPID", &(std::process::id())).await.ok()?;
    let session = zbus::Proxy::new(system, "org.freedesktop.login1", path, "org.freedesktop.login1.Session")
        .await
        .ok()?;
    session.get_property("Id").await.ok()
}

pub fn subscription() -> Subscription<Event> {
    Subscription::run(|| {
        iced::stream::channel(16, async |mut output: mpsc::Sender<Event>| {
            let (events, mut rx) = mpsc::unbounded();
            let result = async {
                let system = zbus::connection::Builder::system()?
                    .serve_at(AGENT_PATH, Agent { events })?
                    .build()
                    .await?;
                let Some(session) = session_id(&system).await else {
                    return Err(zbus::Error::Failure("not in a logind session".into()));
                };
                let authority = zbus::Proxy::new(
                    &system,
                    "org.freedesktop.PolicyKit1",
                    "/org/freedesktop/PolicyKit1/Authority",
                    "org.freedesktop.PolicyKit1.Authority",
                )
                .await?;
                let subject =
                    ("unix-session", HashMap::from([("session-id", Value::from(session.as_str()))]));
                let locale = std::env::var("LANG").unwrap_or_else(|_| "C.UTF-8".into());
                authority
                    .call::<_, _, ()>("RegisterAuthenticationAgent", &(subject, locale, AGENT_PATH))
                    .await?;
                info!(session, "Polkit authentication agent registered");
                Ok(system)
            }
            .await;
            let system = match result {
                Ok(system) => system,
                Err(err) => {
                    // No polkit, no session, or another agent already
                    // serves this session.
                    warn!("Polkit agent unavailable: {err}");
                    return;
                }
            };
            while let Some(event) = rx.next().await {
                if output.send(event).await.is_err() {
                    break;
                }
            }
            drop(system);
        })
    })
}

#[cfg(test)]
mod tests {
    use super::unescape;

    #[test]
    fn helper_lines() {
        assert_eq!(unescape(r"PAM_PROMPT_ECHO_OFF Password: "), "PAM_PROMPT_ECHO_OFF Password: ");
        assert_eq!(unescape(r"a\nb\\c\303\251"), "a\nb\\cé");
    }
}
