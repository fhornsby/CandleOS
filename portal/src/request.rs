//! Requests the user answers in a dialog, and their `Request` objects.
//!
//! The frontend can close a request (the app cancelled it): each running
//! dialog is exported at its handle with a `Close` method that ends it.

use std::{collections::HashMap, sync::Arc};

use tokio::{process::Command, sync::Notify};
use tracing::{debug, warn};
use zbus::{
    ObjectServer, interface,
    zvariant::{ObjectPath, OwnedValue},
};

pub type Options = HashMap<String, OwnedValue>;
pub type Results = HashMap<String, OwnedValue>;

pub const SUCCESS: u32 = 0;
pub const CANCELLED: u32 = 1;
pub const FAILED: u32 = 2;

struct Request {
    closed: Arc<Notify>,
}

#[interface(name = "org.freedesktop.impl.portal.Request")]
impl Request {
    async fn close(&self) {
        self.closed.notify_one();
    }
}

/// Run a dialog program for the request at `handle`; its standard output
/// when it accepted (exit status 0), `None` when cancelled or closed.
pub async fn run_dialog(
    server: &ObjectServer,
    handle: &ObjectPath<'_>,
    mut command: Command,
) -> Result<Option<String>, u32> {
    let closed = Arc::new(Notify::new());
    if let Err(err) = server.at(handle, Request { closed: closed.clone() }).await {
        warn!("Cannot export request {handle}: {err}");
    }
    command.kill_on_drop(true).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::piped());
    let result = match command.spawn() {
        Ok(child) => tokio::select! {
            output = child.wait_with_output() => match output {
                Ok(output) if output.status.success() => Ok(Some(String::from_utf8_lossy(&output.stdout).into_owned())),
                Ok(_) => Ok(None),
                Err(err) => {
                    warn!("Dialog failed: {err}");
                    Err(FAILED)
                }
            },
            // Dropping the child kills it.
            () = closed.notified() => {
                debug!("Request {handle} closed by the app");
                Ok(None)
            }
        },
        Err(err) => {
            warn!("Cannot start {:?}: {err}", command.as_std().get_program());
            Err(FAILED)
        }
    };
    let _ = server.remove::<Request, _>(handle).await;
    result
}

/// A `file://` URI for a path.
pub fn file_uri(path: &str) -> String {
    let mut uri = String::from("file://");
    for byte in path.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'-' | b'_' | b'.' | b'~' => {
                uri.push(byte as char)
            }
            _ => uri.push_str(&format!("%{byte:02X}")),
        }
    }
    uri
}

pub fn option<T: TryFrom<OwnedValue>>(options: &Options, key: &str) -> Option<T> {
    options.get(key).and_then(|v| v.try_clone().ok()).and_then(|v| T::try_from(v).ok())
}

/// A path option (`ay`, NUL-terminated).
pub fn path_option(options: &Options, key: &str) -> Option<String> {
    let bytes: Vec<u8> = option(options, key)?;
    let bytes = bytes.strip_suffix(&[0]).unwrap_or(&bytes);
    (!bytes.is_empty()).then(|| String::from_utf8_lossy(bytes).into_owned())
}

pub fn value(v: impl Into<zbus::zvariant::Value<'static>>) -> OwnedValue {
    OwnedValue::try_from(v.into()).expect("plain values have no file descriptors")
}

/// The program that shows our dialogs: Candle Files (or
/// `CANDLE_PORTAL_PICKER`, for testing).
pub fn picker() -> Command {
    Command::new(std::env::var("CANDLE_PORTAL_PICKER").unwrap_or_else(|_| "candle-files".into()))
}
