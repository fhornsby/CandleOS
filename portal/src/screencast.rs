//! Screen sharing for apps (video calls, recording): the ScreenCast
//! portal.
//!
//! An app opens a session, says what it would like (screens, windows, the
//! pointer drawn in or not) and starts it. Starting asks the compositor,
//! which asks the user what to share (or whether to share at all) and
//! hands back a PipeWire stream; the portal frontend gives the app access
//! to that stream alone. Closing the session stops it.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use futures_util::StreamExt;
use tracing::{info, warn};
use zbus::{
    Connection, ObjectServer, interface,
    object_server::SignalEmitter,
    zvariant::{ObjectPath, OwnedObjectPath},
};

use crate::request::{CANCELLED, FAILED, Options, Results, SUCCESS, option, value};

/// Source types (the portal's bit flags).
const MONITOR: u32 = 1;
const WINDOW: u32 = 2;
/// Cursor modes: hidden, or drawn into the picture.
const CURSOR_HIDDEN: u32 = 1;
const CURSOR_EMBEDDED: u32 = 2;

const COMPOSITOR: &str = "io.github.fhornsby.Candle.Compositor";
const COMPOSITOR_PATH: &str = "/io/github/fhornsby/Candle/Compositor";
const COMPOSITOR_INTERFACE: &str = "io.github.fhornsby.Candle.Compositor1";

#[derive(Default)]
struct SessionState {
    types: u32,
    cursor: bool,
    /// The compositor's streams for this session.
    streams: Vec<u64>,
}

type Sessions = Arc<Mutex<HashMap<OwnedObjectPath, SessionState>>>;

#[derive(Default)]
pub struct ScreenCast {
    sessions: Sessions,
}

impl ScreenCast {
    /// Close sessions whose sharing the compositor ended (the taskbar's
    /// Stop button, the shared window closed), so the app knows.
    pub fn watch_later(
        &self,
    ) -> impl FnOnce(Connection) -> std::pin::Pin<Box<dyn Future<Output = ()> + Send>> + use<> {
        let sessions = self.sessions.clone();
        move |connection| {
            Box::pin(async move {
                let result: zbus::Result<()> = async {
                    let compositor =
                        zbus::Proxy::new(&connection, COMPOSITOR, COMPOSITOR_PATH, COMPOSITOR_INTERFACE)
                            .await?;
                    let mut stopped = compositor.receive_signal("ScreencastStopped").await?;
                    while let Some(message) = stopped.next().await {
                        let Ok(id) = message.body().deserialize::<u64>() else {
                            continue;
                        };
                        let ended: Vec<OwnedObjectPath> = {
                            let mut sessions = sessions.lock().unwrap_or_else(|e| e.into_inner());
                            let ended: Vec<OwnedObjectPath> = sessions
                                .iter_mut()
                                .filter(|(_, s)| s.streams.contains(&id))
                                .filter_map(|(path, s)| {
                                    s.streams.retain(|s| *s != id);
                                    s.streams.is_empty().then(|| path.clone())
                                })
                                .collect();
                            for path in &ended {
                                sessions.remove(path);
                            }
                            ended
                        };
                        for path in ended {
                            info!("Screen sharing ended; closing the session");
                            if let Ok(emitter) = SignalEmitter::new(&connection, path.clone()) {
                                let _ = Session::closed(&emitter).await;
                            }
                            let _ = connection.object_server().remove::<Session, _>(&path).await;
                        }
                    }
                    Ok(())
                }
                .await;
                if let Err(err) = result {
                    warn!("Not following screen sharing: {err}");
                }
            })
        }
    }
}

/// One app's screen sharing session, exported where the frontend said.
struct Session {
    path: OwnedObjectPath,
    sessions: Sessions,
}

#[interface(name = "org.freedesktop.impl.portal.Session")]
impl Session {
    /// The app is done: stop sharing.
    async fn close(
        &self,
        #[zbus(connection)] connection: &Connection,
        #[zbus(object_server)] server: &ObjectServer,
    ) {
        let state = self.sessions.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.path);
        if let Some(state) = state {
            stop(connection, &state.streams).await;
        }
        let _ = server.remove::<Session, _>(&self.path).await;
    }

    #[zbus(signal)]
    async fn closed(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;

    #[zbus(property)]
    fn version(&self) -> u32 {
        1
    }
}

/// Ask the compositor to end streams.
async fn stop(connection: &Connection, streams: &[u64]) {
    for id in streams {
        let stopped = connection
            .call_method(
                Some(COMPOSITOR),
                COMPOSITOR_PATH,
                Some(COMPOSITOR_INTERFACE),
                "StopScreencast",
                &(*id,),
            )
            .await;
        if let Err(err) = stopped {
            warn!("Stopping screen sharing: {err}");
        }
    }
    if !streams.is_empty() {
        info!("Screen sharing stopped");
    }
}

/// What to call the app in the picker: its desktop entry's name, else its
/// id (empty for apps outside a sandbox, which can't be told apart).
fn app_name(app_id: &str) -> String {
    if app_id.is_empty() {
        return String::new();
    }
    let dirs = std::env::var("XDG_DATA_DIRS").unwrap_or_else(|_| "/usr/local/share:/usr/share".into());
    let home = std::env::var("XDG_DATA_HOME")
        .ok()
        .or_else(|| std::env::var("HOME").ok().map(|h| format!("{h}/.local/share")));
    let file = format!("applications/{app_id}.desktop");
    for dir in home.into_iter().chain(dirs.split(':').map(str::to_owned)) {
        let Ok(text) = std::fs::read_to_string(format!("{dir}/{file}")) else {
            continue;
        };
        let name = text
            .lines()
            .skip_while(|l| l.trim() != "[Desktop Entry]")
            .skip(1)
            .take_while(|l| !l.starts_with('['))
            .find_map(|l| l.strip_prefix("Name="));
        if let Some(name) = name {
            return name.trim().to_owned();
        }
    }
    app_id.to_owned()
}

#[interface(name = "org.freedesktop.impl.portal.ScreenCast")]
impl ScreenCast {
    async fn create_session(
        &self,
        _handle: ObjectPath<'_>,
        session_handle: ObjectPath<'_>,
        app_id: &str,
        _options: Options,
        #[zbus(object_server)] server: &ObjectServer,
    ) -> (u32, Results) {
        let path = OwnedObjectPath::from(session_handle.to_owned());
        let session = Session { path: path.clone(), sessions: self.sessions.clone() };
        if let Err(err) = server.at(&path, session).await {
            warn!("Cannot export screen sharing session {path}: {err}");
            return (FAILED, Results::new());
        }
        info!(app_id, "Screen sharing session");
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(path, SessionState { types: MONITOR | WINDOW, cursor: true, streams: Vec::new() });
        (SUCCESS, Results::new())
    }

    async fn select_sources(
        &self,
        _handle: ObjectPath<'_>,
        session_handle: ObjectPath<'_>,
        _app_id: &str,
        options: Options,
    ) -> (u32, Results) {
        let mut sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let Some(session) = sessions.get_mut(&OwnedObjectPath::from(session_handle.to_owned())) else {
            return (FAILED, Results::new());
        };
        let types = option::<u32>(&options, "types").unwrap_or(MONITOR) & (MONITOR | WINDOW);
        session.types = if types == 0 { MONITOR } else { types };
        session.cursor = option::<u32>(&options, "cursor_mode").unwrap_or(CURSOR_EMBEDDED) != CURSOR_HIDDEN;
        (SUCCESS, Results::new())
    }

    async fn start(
        &self,
        _handle: ObjectPath<'_>,
        session_handle: ObjectPath<'_>,
        app_id: &str,
        _parent_window: &str,
        _options: Options,
        #[zbus(connection)] connection: &Connection,
    ) -> (u32, Results) {
        let path = OwnedObjectPath::from(session_handle.to_owned());
        let (types, cursor) = {
            let sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            let Some(session) = sessions.get(&path) else {
                return (FAILED, Results::new());
            };
            (session.types, session.cursor)
        };
        // The compositor asks the user, which takes as long as it takes.
        let reply = connection
            .call_method(
                Some(COMPOSITOR),
                COMPOSITOR_PATH,
                Some(COMPOSITOR_INTERFACE),
                "Screencast",
                &(app_name(app_id), types, cursor),
            )
            .await
            .and_then(|message| message.body().deserialize::<(u64, u32, i32, i32, u32)>());
        let (id, node, width, height, source_type) = match reply {
            Ok(started) => started,
            Err(zbus::Error::MethodError(_, Some(message), _)) if message == "Cancelled" => {
                return (CANCELLED, Results::new());
            }
            Err(err) => {
                warn!("Screen sharing failed: {err}");
                return (FAILED, Results::new());
            }
        };
        let still_open = {
            let mut sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            sessions.get_mut(&path).map(|s| s.streams.push(id)).is_some()
        };
        if !still_open {
            // The app gave up while the user was choosing.
            stop(connection, &[id]).await;
            return (CANCELLED, Results::new());
        }
        info!(app_id, node, width, height, "Screen sharing started");
        let properties: HashMap<String, zbus::zvariant::OwnedValue> = HashMap::from([
            ("size".to_owned(), value((width, height))),
            ("source_type".to_owned(), value(source_type)),
        ]);
        let streams: Vec<(u32, HashMap<String, zbus::zvariant::OwnedValue>)> = vec![(node, properties)];
        (SUCCESS, Results::from([("streams".to_owned(), value(streams))]))
    }

    #[zbus(property)]
    fn available_source_types(&self) -> u32 {
        MONITOR | WINDOW
    }

    #[zbus(property)]
    fn available_cursor_modes(&self) -> u32 {
        CURSOR_HIDDEN | CURSOR_EMBEDDED
    }

    #[zbus(property)]
    fn version(&self) -> u32 {
        5
    }
}
