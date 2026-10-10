//! Desktop settings for apps: `org.freedesktop.appearance` (dark mode,
//! accent colour, contrast, reduced motion), which every toolkit reads, and
//! the GNOME desktop keys GTK and Electron apps look for (fonts, icon and
//! cursor themes, title bar buttons).
//!
//! They live in gsettings for now, where Laurel Settings writes them; read
//! with the `gsettings` tool and followed with `gsettings monitor`.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::Command,
};
use tracing::{debug, warn};
use zbus::{
    Connection, interface,
    object_server::SignalEmitter,
    zvariant::{OwnedValue, Value},
};

use crate::{PATH, request::value};

const APPEARANCE: &str = "org.freedesktop.appearance";
const INTERFACE: &str = "org.gnome.desktop.interface";
const A11Y: &str = "org.gnome.desktop.a11y.interface";
/// The schemas passed on to apps, as they are.
const SCHEMAS: &[&str] = &[INTERFACE, "org.gnome.desktop.wm.preferences", A11Y, "org.gnome.desktop.sound"];

/// The accent colours Laurel Settings offers (GNOME's), as sRGB.
const ACCENTS: &[(&str, u32)] = &[
    ("blue", 0x3584e4),
    ("teal", 0x2190a4),
    ("green", 0x3a944a),
    ("yellow", 0xc88800),
    ("orange", 0xed5b00),
    ("red", 0xe62d42),
    ("pink", 0xd56199),
    ("purple", 0x9141ac),
    ("slate", 0x6f8396),
];

type Namespace = HashMap<String, OwnedValue>;

#[derive(Default)]
pub struct Store {
    namespaces: HashMap<String, Namespace>,
}

impl Store {
    fn get(&self, namespace: &str, key: &str) -> Option<&OwnedValue> {
        self.namespaces.get(namespace)?.get(key)
    }

    fn string(&self, namespace: &str, key: &str) -> Option<String> {
        self.get(namespace, key).and_then(|v| v.try_clone().ok()).and_then(|v| String::try_from(v).ok())
    }

    fn bool(&self, namespace: &str, key: &str) -> Option<bool> {
        self.get(namespace, key).and_then(|v| bool::try_from(v).ok())
    }

    /// Work out `org.freedesktop.appearance` from the GNOME keys. Returns
    /// the keys whose values changed.
    fn derive_appearance(&mut self) -> Vec<String> {
        let scheme = match self.string(INTERFACE, "color-scheme").as_deref() {
            Some("prefer-dark") => 1u32,
            Some("prefer-light") => 2,
            _ => 0,
        };
        let accent = self
            .string(INTERFACE, "accent-color")
            .and_then(|name| ACCENTS.iter().find(|(n, _)| *n == name).map(|(_, rgb)| *rgb))
            .unwrap_or(ACCENTS[0].1);
        let channel = |shift: u32| f64::from((accent >> shift) & 0xff) / 255.0;
        let contrast = u32::from(self.bool(A11Y, "high-contrast").unwrap_or(false));
        let reduced_motion = u32::from(!self.bool(INTERFACE, "enable-animations").unwrap_or(true));

        let fresh = [
            ("color-scheme", value(scheme)),
            ("accent-color", value((channel(16), channel(8), channel(0)))),
            ("contrast", value(contrast)),
            ("reduced-motion", value(reduced_motion)),
        ];
        let appearance = self.namespaces.entry(APPEARANCE.to_owned()).or_default();
        let mut changed = Vec::new();
        for (key, value) in fresh {
            if appearance.get(key) != Some(&value) {
                appearance.insert(key.to_owned(), value);
                changed.push(key.to_owned());
            }
        }
        changed
    }
}

pub struct Settings {
    store: Arc<Mutex<Store>>,
}

impl Settings {
    pub async fn load() -> Self {
        let mut store = Store::default();
        for schema in SCHEMAS {
            store.namespaces.insert((*schema).to_owned(), read_schema(schema).await);
        }
        store.derive_appearance();
        Self { store: Arc::new(Mutex::new(store)) }
    }

    pub fn store(&self) -> Arc<Mutex<Store>> {
        self.store.clone()
    }
}

#[derive(Debug, zbus::DBusError)]
#[zbus(prefix = "org.freedesktop.portal.Error")]
enum PortalError {
    #[zbus(error)]
    ZBus(zbus::Error),
    NotFound(String),
}

#[interface(name = "org.freedesktop.impl.portal.Settings")]
impl Settings {
    /// All keys of the namespaces asked for (`org.gnome.*` globs allowed;
    /// none means all).
    fn read_all(&self, namespaces: Vec<String>) -> HashMap<String, Namespace> {
        let store = self.store.lock().unwrap_or_else(|e| e.into_inner());
        store
            .namespaces
            .iter()
            .filter(|(name, _)| namespaces.is_empty() || namespaces.iter().any(|p| matches(p, name)))
            .map(|(name, keys)| {
                let keys = keys.iter().filter_map(|(k, v)| Some((k.clone(), v.try_clone().ok()?))).collect();
                (name.clone(), keys)
            })
            .collect()
    }

    fn read(&self, namespace: &str, key: &str) -> Result<OwnedValue, PortalError> {
        let store = self.store.lock().unwrap_or_else(|e| e.into_inner());
        store
            .get(namespace, key)
            .and_then(|v| v.try_clone().ok())
            .ok_or_else(|| PortalError::NotFound(format!("{namespace} {key}")))
    }

    #[zbus(signal)]
    async fn setting_changed(
        emitter: &SignalEmitter<'_>,
        namespace: &str,
        key: &str,
        value: Value<'_>,
    ) -> zbus::Result<()>;

    #[zbus(property)]
    fn version(&self) -> u32 {
        2
    }
}

/// `org.gnome.*` matches `org.gnome.desktop.interface`.
fn matches(pattern: &str, name: &str) -> bool {
    match pattern.strip_suffix('*') {
        Some(prefix) => name.starts_with(prefix),
        None => pattern == name,
    }
}

async fn read_schema(schema: &str) -> Namespace {
    let output = Command::new("gsettings").args(["list-recursively", schema]).output().await;
    let Ok(output) = output.inspect_err(|err| debug!("gsettings: {err}")) else {
        return Namespace::new();
    };
    // "schema key value" per line.
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            let mut parts = line.splitn(3, ' ');
            let (_, key, text) = (parts.next()?, parts.next()?, parts.next()?);
            Some((key.to_owned(), parse(text)?))
        })
        .collect()
}

/// Follow every schema and tell apps about each change.
pub async fn watch(connection: Connection, store: Arc<Mutex<Store>>) {
    let mut tasks = Vec::new();
    for schema in SCHEMAS {
        let (connection, store) = (connection.clone(), store.clone());
        tasks.push(tokio::spawn(async move { monitor(schema, connection, store).await }));
    }
    for task in tasks {
        let _ = task.await;
    }
}

async fn monitor(schema: &'static str, connection: Connection, store: Arc<Mutex<Store>>) {
    let child = Command::new("gsettings")
        .args(["monitor", schema])
        .stdout(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn();
    let mut child = match child {
        Ok(child) => child,
        Err(err) => {
            warn!("Cannot follow {schema}: {err}");
            return;
        }
    };
    let Some(stdout) = child.stdout.take() else { return };
    let mut lines = BufReader::new(stdout).lines();
    // Lines look like "color-scheme: 'prefer-dark'".
    while let Ok(Some(line)) = lines.next_line().await {
        let Some((key, text)) = line.split_once(": ") else { continue };
        let Some(parsed) = parse(text) else { continue };
        let mut changes = Vec::new();
        {
            let mut store = store.lock().unwrap_or_else(|e| e.into_inner());
            if let Ok(v) = parsed.try_clone() {
                changes.push((schema.to_owned(), key.to_owned(), v));
            }
            store.namespaces.entry(schema.to_owned()).or_default().insert(key.to_owned(), parsed);
            for key in store.derive_appearance() {
                if let Some(v) = store.get(APPEARANCE, &key).and_then(|v| v.try_clone().ok()) {
                    changes.push((APPEARANCE.to_owned(), key, v));
                }
            }
        }
        for (namespace, key, v) in changes {
            debug!(namespace, key, "Setting changed");
            if let Err(err) = emit(&connection, &namespace, &key, v).await {
                warn!("Cannot announce {namespace} {key}: {err}");
            }
        }
    }
}

async fn emit(connection: &Connection, namespace: &str, key: &str, v: OwnedValue) -> zbus::Result<()> {
    let emitter = SignalEmitter::new(connection, PATH)?;
    Settings::setting_changed(&emitter, namespace, key, Value::from(v)).await
}

// ------------------------------------------------------- GVariant text

/// A value as gsettings prints it (GVariant text format): strings, numbers,
/// booleans and arrays of those, which is what desktop settings hold.
pub fn parse(text: &str) -> Option<OwnedValue> {
    let mut parser = Parser { rest: text.trim() };
    let parsed = parser.value()?;
    parser.rest.trim().is_empty().then_some(parsed)
}

#[derive(Debug, Clone, PartialEq)]
enum Parsed {
    Str(String),
    Bool(bool),
    Int(i32),
    UInt(u32),
    Int64(i64),
    UInt64(u64),
    Double(f64),
    Strings(Vec<String>),
    Ints(Vec<i32>),
}

struct Parser<'a> {
    rest: &'a str,
}

impl Parser<'_> {
    fn value(&mut self) -> Option<OwnedValue> {
        Some(match self.item()? {
            Parsed::Str(s) => value(s),
            Parsed::Bool(b) => value(b),
            Parsed::Int(i) => value(i),
            Parsed::UInt(u) => value(u),
            Parsed::Int64(i) => value(i),
            Parsed::UInt64(u) => value(u),
            Parsed::Double(d) => value(d),
            Parsed::Strings(v) => value(v),
            Parsed::Ints(v) => value(v),
        })
    }

    fn item(&mut self) -> Option<Parsed> {
        self.skip_space();
        // Type annotations: "uint32 5", "@as []".
        for (prefix, kind) in
            [("uint32 ", 'u'), ("int64 ", 'x'), ("uint64 ", 't'), ("byte ", 'y'), ("@as ", 's')]
        {
            if let Some(rest) = self.rest.strip_prefix(prefix) {
                self.rest = rest;
                let inner = self.item()?;
                return Some(match (kind, inner) {
                    ('u', Parsed::Int(i)) => Parsed::UInt(u32::try_from(i).ok()?),
                    ('x', Parsed::Int(i)) => Parsed::Int64(i64::from(i)),
                    ('x', Parsed::Int64(i)) => Parsed::Int64(i),
                    ('t', Parsed::Int(i)) => Parsed::UInt64(u64::try_from(i).ok()?),
                    ('t', Parsed::Int64(i)) => Parsed::UInt64(u64::try_from(i).ok()?),
                    ('y', Parsed::Int(i)) => Parsed::UInt(u32::try_from(i).ok()?),
                    ('s', Parsed::Ints(v)) if v.is_empty() => Parsed::Strings(Vec::new()),
                    (_, other) => other,
                });
            }
        }
        let first = self.rest.chars().next()?;
        match first {
            '\'' | '"' => self.string().map(Parsed::Str),
            '[' => self.array(),
            't' if self.rest.starts_with("true") => {
                self.rest = &self.rest[4..];
                Some(Parsed::Bool(true))
            }
            'f' if self.rest.starts_with("false") => {
                self.rest = &self.rest[5..];
                Some(Parsed::Bool(false))
            }
            _ => self.number(),
        }
    }

    fn skip_space(&mut self) {
        self.rest = self.rest.trim_start();
    }

    fn string(&mut self) -> Option<String> {
        let mut chars = self.rest.char_indices();
        let (_, quote) = chars.next()?;
        let mut out = String::new();
        while let Some((i, c)) = chars.next() {
            match c {
                '\\' => {
                    let (_, escaped) = chars.next()?;
                    out.push(match escaped {
                        'n' => '\n',
                        't' => '\t',
                        other => other,
                    });
                }
                c if c == quote => {
                    self.rest = &self.rest[i + c.len_utf8()..];
                    return Some(out);
                }
                c => out.push(c),
            }
        }
        None
    }

    fn array(&mut self) -> Option<Parsed> {
        self.rest = &self.rest[1..];
        let mut items = Vec::new();
        loop {
            self.skip_space();
            if let Some(rest) = self.rest.strip_prefix(']') {
                self.rest = rest;
                break;
            }
            items.push(self.item()?);
            self.skip_space();
            if let Some(rest) = self.rest.strip_prefix(',') {
                self.rest = rest;
            }
        }
        if items.is_empty() {
            return Some(Parsed::Ints(Vec::new()));
        }
        if items.iter().all(|i| matches!(i, Parsed::Str(_))) {
            return Some(Parsed::Strings(
                items
                    .into_iter()
                    .filter_map(|i| if let Parsed::Str(s) = i { Some(s) } else { None })
                    .collect(),
            ));
        }
        if items.iter().all(|i| matches!(i, Parsed::Int(_))) {
            return Some(Parsed::Ints(
                items
                    .into_iter()
                    .filter_map(|i| if let Parsed::Int(n) = i { Some(n) } else { None })
                    .collect(),
            ));
        }
        None
    }

    fn number(&mut self) -> Option<Parsed> {
        let end = self
            .rest
            .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '+' | '.')))
            .unwrap_or(self.rest.len());
        let (token, rest) = self.rest.split_at(end);
        self.rest = rest;
        if let Some(hex) = token.strip_prefix("0x") {
            return i32::from_str_radix(hex, 16).ok().map(Parsed::Int);
        }
        if let Ok(i) = token.parse::<i32>() {
            return Some(Parsed::Int(i));
        }
        if let Ok(i) = token.parse::<i64>() {
            return Some(Parsed::Int64(i));
        }
        token.parse::<f64>().ok().map(Parsed::Double)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(text: &str) -> Option<Parsed> {
        Parser { rest: text }.item()
    }

    #[test]
    fn gvariant_text() {
        assert_eq!(parsed("'prefer-dark'"), Some(Parsed::Str("prefer-dark".into())));
        assert_eq!(parsed(r"'it\'s'"), Some(Parsed::Str("it's".into())));
        assert_eq!(parsed("true"), Some(Parsed::Bool(true)));
        assert_eq!(parsed("uint32 24"), Some(Parsed::UInt(24)));
        assert_eq!(parsed("1.25"), Some(Parsed::Double(1.25)));
        assert_eq!(parsed("-3"), Some(Parsed::Int(-3)));
        assert_eq!(parsed("@as []"), Some(Parsed::Strings(Vec::new())));
        assert_eq!(parsed("['a', 'b']"), Some(Parsed::Strings(vec!["a".into(), "b".into()])));
        assert!(parse("'Cantarell 11'").is_some());
        assert!(parse("('a', 1)").is_none());
    }

    #[test]
    fn appearance_from_gnome_keys() {
        let mut store = Store::default();
        let interface = store.namespaces.entry(INTERFACE.into()).or_default();
        interface.insert("color-scheme".into(), value("prefer-dark"));
        interface.insert("accent-color".into(), value("red"));
        let changed = store.derive_appearance();
        assert!(changed.contains(&"color-scheme".to_owned()));
        assert_eq!(store.get(APPEARANCE, "color-scheme"), Some(&value(1u32)));
        let accent: (f64, f64, f64) =
            store.get(APPEARANCE, "accent-color").unwrap().try_clone().unwrap().try_into().unwrap();
        assert!((accent.0 - 0xe6 as f64 / 255.0).abs() < 1e-9);
        assert!(store.derive_appearance().is_empty());
    }
}
