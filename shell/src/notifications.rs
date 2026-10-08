//! Notification daemon: `org.freedesktop.Notifications` on the session bus.
//!
//! The D-Bus side runs inside an iced subscription (zbus on tokio); every
//! `Notify` becomes an [`Event::Show`] for the UI, which shows toasts above
//! the taskbar. Closing and actions go back out as D-Bus signals through
//! the [`Bus`] handle.

use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
    time::Duration,
};

use iced::{
    Subscription,
    futures::{SinkExt, StreamExt, channel::mpsc},
};
use tracing::{info, warn};
use zbus::{connection, object_server::SignalEmitter, zvariant::OwnedValue};

const PATH: &str = "/org/freedesktop/Notifications";

/// Why a notification closed (spec values).
#[derive(Debug, Clone, Copy)]
pub enum CloseReason {
    Expired = 1,
    Dismissed = 2,
    Closed = 3,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Image {
    /// Icon name or file path.
    Icon(String),
    /// Raw RGBA pixels from the `image-data` hint.
    Pixels { width: u32, height: u32, rgba: Arc<Vec<u8>> },
}

#[derive(Debug, Clone)]
pub struct Notification {
    pub id: u32,
    pub app_name: String,
    pub summary: String,
    pub body: String,
    pub image: Option<Image>,
    /// (key, label) pairs; the "default" action is a click on the toast.
    pub actions: Vec<(String, String)>,
    /// `None`: stays until dismissed.
    pub timeout: Option<Duration>,
    pub critical: bool,
}

impl Notification {
    pub fn has_default_action(&self) -> bool {
        self.actions.iter().any(|(k, _)| k == "default")
    }
}

#[derive(Debug, Clone)]
pub enum Event {
    Ready(Bus),
    Show(Notification),
    /// A client asked to close it.
    Close(u32),
}

/// Sends signals back to clients.
#[derive(Debug, Clone)]
pub struct Bus(zbus::Connection);

impl Bus {
    pub async fn closed(self, id: u32, reason: CloseReason) {
        let result = self
            .0
            .emit_signal(
                None::<()>,
                PATH,
                "org.freedesktop.Notifications",
                "NotificationClosed",
                &(id, reason as u32),
            )
            .await;
        if let Err(err) = result {
            warn!("NotificationClosed: {err}");
        }
    }

    pub async fn action(self, id: u32, key: String) {
        let result = self
            .0
            .emit_signal(None::<()>, PATH, "org.freedesktop.Notifications", "ActionInvoked", &(id, key))
            .await;
        if let Err(err) = result {
            warn!("ActionInvoked: {err}");
        }
    }
}

struct Server {
    next_id: AtomicU32,
    events: mpsc::UnboundedSender<Event>,
}

/// Strip the small HTML subset of `body-markup`; we show plain text.
fn plain_text(body: &str) -> String {
    let mut out = String::with_capacity(body.len());
    let mut in_tag = false;
    let mut chars = body.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            // A tag starts with a letter or '/'; a lone '<' is text.
            '<' if chars.peek().is_some_and(|n| n.is_ascii_alphabetic() || *n == '/') => in_tag = true,
            '>' if in_tag => in_tag = false,
            c if !in_tag => out.push(c),
            _ => {}
        }
    }
    out.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
}

fn image_data(value: &OwnedValue) -> Option<Image> {
    // (iiibiiay): width, height, rowstride, has_alpha, bits, channels, data
    let (width, height, rowstride, has_alpha, _bits, channels, data): (
        i32,
        i32,
        i32,
        bool,
        i32,
        i32,
        Vec<u8>,
    ) = value.try_clone().ok()?.try_into().ok()?;
    if width <= 0 || height <= 0 || channels < 3 || rowstride < width * channels {
        return None;
    }
    let mut rgba = Vec::with_capacity((width * height * 4) as usize);
    for y in 0..height {
        let row = data.get((y * rowstride) as usize..)?;
        for x in 0..width {
            let p = row.get((x * channels) as usize..(x * channels + channels) as usize)?;
            rgba.extend_from_slice(&[p[0], p[1], p[2], if has_alpha && channels >= 4 { p[3] } else { 255 }]);
        }
    }
    Some(Image::Pixels { width: width as u32, height: height as u32, rgba: Arc::new(rgba) })
}

#[zbus::interface(name = "org.freedesktop.Notifications")]
impl Server {
    #[allow(clippy::too_many_arguments)]
    async fn notify(
        &self,
        app_name: String,
        replaces_id: u32,
        app_icon: String,
        summary: String,
        body: String,
        actions: Vec<String>,
        hints: HashMap<String, OwnedValue>,
        expire_timeout: i32,
    ) -> u32 {
        let id = if replaces_id != 0 { replaces_id } else { self.next_id.fetch_add(1, Ordering::Relaxed) };
        let critical = hints.get("urgency").and_then(|v| u8::try_from(v).ok()) == Some(2);
        let image = hints
            .get("image-data")
            .or_else(|| hints.get("image_data"))
            .or_else(|| hints.get("icon_data"))
            .and_then(image_data)
            .or_else(|| {
                hints
                    .get("image-path")
                    .or_else(|| hints.get("image_path"))
                    .and_then(|v| String::try_from(v.try_clone().ok()?).ok())
                    .map(Image::Icon)
            })
            .or_else(|| (!app_icon.is_empty()).then(|| Image::Icon(app_icon.clone())));
        let actions =
            actions.chunks(2).filter(|c| c.len() == 2).map(|c| (c[0].clone(), c[1].clone())).collect();
        let timeout = match expire_timeout {
            _ if critical => None,
            0 => None,
            t if t > 0 => Some(Duration::from_millis(t as u64)),
            _ => Some(Duration::from_secs(6)),
        };
        let notification = Notification {
            id,
            app_name,
            summary,
            body: plain_text(&body),
            image,
            actions,
            timeout,
            critical,
        };
        let _ = self.events.unbounded_send(Event::Show(notification));
        id
    }

    async fn close_notification(&self, id: u32) {
        let _ = self.events.unbounded_send(Event::Close(id));
    }

    fn get_capabilities(&self) -> Vec<&'static str> {
        vec!["body", "actions", "icon-static", "persistence"]
    }

    fn get_server_information(&self) -> (&'static str, &'static str, &'static str, &'static str) {
        ("Lindos", "Lindos", env!("CARGO_PKG_VERSION"), "1.2")
    }

    #[zbus(signal)]
    async fn notification_closed(emitter: &SignalEmitter<'_>, id: u32, reason: u32) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn action_invoked(emitter: &SignalEmitter<'_>, id: u32, action_key: String) -> zbus::Result<()>;
}

pub fn subscription() -> Subscription<Event> {
    Subscription::run(|| {
        iced::stream::channel(16, async |mut output: mpsc::Sender<Event>| {
            let (events, mut rx) = mpsc::unbounded();
            let server = Server { next_id: AtomicU32::new(1), events };
            let connection = connection::Builder::session()
                .and_then(|b| b.name("org.freedesktop.Notifications"))
                .and_then(|b| b.serve_at(PATH, server));
            let connection = match connection {
                Ok(builder) => builder.build().await,
                Err(err) => Err(err),
            };
            let connection = match connection {
                Ok(connection) => connection,
                Err(err) => {
                    // Another notification daemon owns the name, or there is
                    // no session bus.
                    warn!("Notifications unavailable: {err}");
                    return;
                }
            };
            info!("Notification daemon running");
            let _ = output.send(Event::Ready(Bus(connection.clone()))).await;
            while let Some(event) = rx.next().await {
                if output.send(event).await.is_err() {
                    break;
                }
            }
            drop(connection);
        })
    })
}

#[cfg(test)]
mod tests {
    use super::plain_text;

    #[test]
    fn markup_is_stripped() {
        assert_eq!(plain_text("<b>Hello</b> &amp; <i>bye</i>"), "Hello & bye");
        assert_eq!(plain_text("a < b"), "a < b");
    }
}
