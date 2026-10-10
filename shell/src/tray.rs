//! The system tray: the little icons apps (chat, sync, VPN, music…) put
//! next to the clock, through StatusNotifierItem and dbusmenu, the D-Bus
//! protocols KDE, libappindicator, Electron and Qt apps use.
//!
//! The shell is the `org.kde.StatusNotifierWatcher` (apps register their
//! items with it) unless another program already is, and the host that
//! shows them. A click activates the app; a right click shows its menu.

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicI32, Ordering},
    },
    time::Duration,
};

use iced::{
    Alignment, Element, Length, Task,
    futures::{SinkExt, StreamExt, channel::mpsc},
    widget::{Column, Space, button, column, container, image, mouse_area, row, svg, text},
    window::Id,
};
use iced_layershell::reexport::{Anchor, KeyboardInteractivity, Layer, NewLayerShellSettings, OutputOption};
use tracing::{debug, info, warn};
use zbus::{
    Connection,
    message::Header,
    proxy::CacheProperties,
    zvariant::{OwnedObjectPath, OwnedValue, Value},
};

use crate::{
    Message, Shell,
    glyphs::{self, icon},
    theme,
};

const WATCHER: &str = "org.kde.StatusNotifierWatcher";
const WATCHER_PATH: &str = "/StatusNotifierWatcher";
const ITEM: &str = "org.kde.StatusNotifierItem";
const MENU: &str = "com.canonical.dbusmenu";

#[derive(Debug, Clone)]
pub enum TrayIcon {
    Raster(image::Handle),
    Vector(svg::Handle),
}

#[derive(Debug, Clone)]
pub struct TrayItem {
    /// `bus/path`, as watchers list items.
    pub key: String,
    bus: String,
    path: String,
    pub title: String,
    pub icon: Option<TrayIcon>,
    /// Passive items are hidden, as the spec suggests.
    pub passive: bool,
    menu: Option<OwnedObjectPath>,
    /// The item only has a menu: a click shows it.
    item_is_menu: bool,
}

/// A dbusmenu entry.
#[derive(Debug, Clone)]
pub struct MenuEntry {
    pub id: i32,
    pub label: String,
    pub enabled: bool,
    pub separator: bool,
    /// Checkbox or radio state, if it has one.
    pub checked: Option<bool>,
    pub children: Vec<MenuEntry>,
}

#[derive(Debug, Clone)]
pub enum Event {
    Ready(Connection),
    Items(Arc<Vec<TrayItem>>),
}

/// The taskbar's width, kept up to date without a message: menus open
/// within it.
pub static BAR_WIDTH: AtomicI32 = AtomicI32::new(1920);
/// Height of the screen the taskbar is on (from the wallpaper surface).
pub static SCREEN_HEIGHT: AtomicI32 = AtomicI32::new(1080);

/// Where an app should show its own window or menu: just above the
/// taskbar at the pointer.
fn anchor() -> (i32, i32) {
    (crate::pointer::position().0, SCREEN_HEIGHT.load(Ordering::Relaxed) - theme::TASKBAR_HEIGHT as i32)
}

/// Note surface sizes, for placing menus: the taskbar's width and the
/// screen's height (from a wallpaper surface).
pub fn note_size(wallpaper: bool, size: iced::Size) {
    if wallpaper {
        SCREEN_HEIGHT.store(size.height.round() as i32, Ordering::Relaxed);
    } else if size.height.round() as u32 == theme::TASKBAR_HEIGHT {
        BAR_WIDTH.store(size.width.round() as i32, Ordering::Relaxed);
    }
}

// ------------------------------------------------------------- watcher

/// Changes the host loop acts on.
enum Internal {
    Added(String),
    Removed(String),
    Updated(TrayItem),
}

struct Watcher {
    items: Arc<Mutex<Vec<String>>>,
    tx: mpsc::UnboundedSender<Internal>,
}

#[zbus::interface(name = "org.kde.StatusNotifierWatcher")]
impl Watcher {
    async fn register_status_notifier_item(
        &self,
        service: String,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] connection: &Connection,
    ) {
        let sender = header.sender().map(|s| s.to_string()).unwrap_or_default();
        // Apps pass their bus name, or (libappindicator) an object path on
        // their own connection.
        let key = if service.starts_with('/') {
            format!("{sender}{service}")
        } else {
            format!("{service}/StatusNotifierItem")
        };
        {
            let mut items = self.items.lock().unwrap();
            if items.contains(&key) {
                return;
            }
            items.push(key.clone());
        }
        debug!(key, "Tray item registered");
        let _ = connection
            .emit_signal(None::<()>, WATCHER_PATH, WATCHER, "StatusNotifierItemRegistered", &(key.as_str(),))
            .await;
        let _ = self.tx.unbounded_send(Internal::Added(key));
    }

    async fn register_status_notifier_host(
        &self,
        _service: String,
        #[zbus(connection)] connection: &Connection,
    ) {
        let _ = connection
            .emit_signal(None::<()>, WATCHER_PATH, WATCHER, "StatusNotifierHostRegistered", &())
            .await;
    }

    #[zbus(property)]
    fn registered_status_notifier_items(&self) -> Vec<String> {
        self.items.lock().unwrap().clone()
    }

    #[zbus(property)]
    fn is_status_notifier_host_registered(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn protocol_version(&self) -> i32 {
        0
    }
}

fn split_key(key: &str) -> (String, String) {
    match key.find('/') {
        Some(slash) => (key[..slash].to_owned(), key[slash..].to_owned()),
        None => (key.to_owned(), "/StatusNotifierItem".to_owned()),
    }
}

async fn proxy<'a>(
    connection: &Connection,
    bus: &'a str,
    path: &'a str,
    iface: &'a str,
) -> zbus::Result<zbus::Proxy<'a>> {
    zbus::proxy::Builder::new(connection)
        .destination(bus)?
        .path(path)?
        .interface(iface)?
        .cache_properties(CacheProperties::No)
        .build()
        .await
}

/// Read an item's properties.
async fn read_item(connection: &Connection, key: &str, theme: &str) -> zbus::Result<TrayItem> {
    let (bus, path) = split_key(key);
    let item = proxy(connection, &bus, &path, ITEM).await?;
    let title: String = item.get_property("Title").await.unwrap_or_default();
    let id: String = item.get_property("Id").await.unwrap_or_default();
    let status: String = item.get_property("Status").await.unwrap_or_default();
    let attention = status == "NeedsAttention";
    let name_property = if attention { "AttentionIconName" } else { "IconName" };
    let icon_name: String = item.get_property(name_property).await.unwrap_or_default();
    let theme_path: String = item.get_property("IconThemePath").await.unwrap_or_default();
    let pixmap_property = if attention { "AttentionIconPixmap" } else { "IconPixmap" };
    let pixmaps: Vec<(i32, i32, Vec<u8>)> = item.get_property(pixmap_property).await.unwrap_or_default();
    let menu: Option<OwnedObjectPath> =
        item.get_property("Menu").await.ok().filter(|p: &OwnedObjectPath| p.as_str() != "/");
    let item_is_menu: bool = item.get_property("ItemIsMenu").await.unwrap_or(false);

    let icon = icon_from_name(&icon_name, &theme_path, theme).or_else(|| icon_from_pixmaps(pixmaps));
    Ok(TrayItem {
        key: key.to_owned(),
        bus,
        path,
        title: if title.is_empty() { id } else { title },
        icon,
        passive: status == "Passive",
        menu,
        item_is_menu,
    })
}

fn icon_from_name(name: &str, theme_path: &str, theme: &str) -> Option<TrayIcon> {
    if name.is_empty() {
        return None;
    }
    let in_theme_path = (!theme_path.is_empty())
        .then(|| {
            ["svg", "png"].iter().find_map(|ext| {
                let path = std::path::Path::new(theme_path).join(format!("{name}.{ext}"));
                path.exists().then_some(path)
            })
        })
        .flatten();
    let path = in_theme_path.or_else(|| crate::apps::find_icon(name, theme))?;
    Some(if path.extension().is_some_and(|e| e == "svg") {
        TrayIcon::Vector(svg::Handle::from_path(path))
    } else {
        TrayIcon::Raster(image::Handle::from_path(path))
    })
}

/// The biggest pixmap up to 64 px; ARGB32 in network byte order.
fn icon_from_pixmaps(pixmaps: Vec<(i32, i32, Vec<u8>)>) -> Option<TrayIcon> {
    let (w, h, argb) = pixmaps
        .into_iter()
        .filter(|(w, h, data)| *w > 0 && *h > 0 && data.len() >= (*w * *h * 4) as usize)
        .min_by_key(|(w, _, _)| if *w <= 64 { 64 - w } else { w + 64 })?;
    let rgba: Vec<u8> = argb.as_chunks::<4>().0.iter().flat_map(|p| [p[1], p[2], p[3], p[0]]).collect();
    Some(TrayIcon::Raster(image::Handle::from_rgba(w as u32, h as u32, rgba)))
}

/// Keep one item up to date: re-read it whenever it signals a change.
async fn follow_item(
    connection: Connection,
    key: String,
    theme: String,
    tx: mpsc::UnboundedSender<Internal>,
) {
    let (bus, path) = split_key(&key);
    let Ok(item) = proxy(&connection, &bus, &path, ITEM).await else {
        let _ = tx.unbounded_send(Internal::Removed(key));
        return;
    };
    let Ok(mut signals) = item.receive_all_signals().await else {
        return;
    };
    loop {
        match read_item(&connection, &key, &theme).await {
            Ok(item) => {
                if tx.unbounded_send(Internal::Updated(item)).is_err() {
                    return;
                }
            }
            Err(err) => {
                debug!(key, "Tray item unreadable: {err}");
                let _ = tx.unbounded_send(Internal::Removed(key));
                return;
            }
        }
        if signals.next().await.is_none() {
            return;
        }
        // Apps often send several changes at once.
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

pub fn subscription(theme: String) -> iced::Subscription<Event> {
    iced::Subscription::run_with(theme, |theme| {
        let theme = theme.clone();
        iced::stream::channel(16, async move |mut output: mpsc::Sender<Event>| {
            if let Err(err) = host(&mut output, theme).await {
                warn!("System tray unavailable: {err}");
            }
        })
    })
}

async fn host(output: &mut mpsc::Sender<Event>, theme: String) -> zbus::Result<()> {
    let connection = Connection::session().await?;
    let (tx, mut rx) = mpsc::unbounded();
    let registered = Arc::new(Mutex::new(Vec::new()));
    connection
        .object_server()
        .at(WATCHER_PATH, Watcher { items: registered.clone(), tx: tx.clone() })
        .await?;
    let own_watcher = connection.request_name(WATCHER).await.is_ok();
    let watcher = proxy(&connection, WATCHER, WATCHER_PATH, WATCHER).await?;
    if own_watcher {
        info!("System tray: watching for items");
    } else {
        // Someone else watches: take its items and follow its signals.
        info!("System tray: using the running StatusNotifierWatcher");
        let items: Vec<String> =
            watcher.get_property("RegisteredStatusNotifierItems").await.unwrap_or_default();
        for key in items {
            let _ = tx.unbounded_send(Internal::Added(key));
        }
        let mut added = watcher.receive_signal("StatusNotifierItemRegistered").await?;
        let mut removed = watcher.receive_signal("StatusNotifierItemUnregistered").await?;
        let added_tx = tx.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    Some(message) = added.next() => {
                        if let Ok(key) = message.body().deserialize::<String>() {
                            let _ = added_tx.unbounded_send(Internal::Added(key));
                        }
                    }
                    Some(message) = removed.next() => {
                        if let Ok(key) = message.body().deserialize::<String>() {
                            let _ = added_tx.unbounded_send(Internal::Removed(key));
                        }
                    }
                    else => break,
                }
            }
        });
    }
    let host_name = format!("org.kde.StatusNotifierHost-{}", std::process::id());
    let _ = connection.request_name(host_name.as_str()).await;
    let _ = watcher.call_method("RegisterStatusNotifierHost", &(host_name.as_str(),)).await;
    let _ = output.send(Event::Ready(connection.clone())).await;

    // Items go away with their app.
    let dbus = zbus::fdo::DBusProxy::new(&connection).await?;
    let mut owners = dbus.receive_name_owner_changed().await?;

    let mut items: Vec<TrayItem> = Vec::new();
    loop {
        tokio::select! {
            change = owners.next() => {
                let Some(change) = change else { break };
                let Ok(args) = change.args() else { continue };
                if args.new_owner().is_some() {
                    continue;
                }
                let gone = args.name().to_string();
                let keys: Vec<String> = registered.lock().unwrap().iter().filter(|k| split_key(k).0 == gone).cloned().collect();
                for key in keys {
                    let _ = tx.unbounded_send(Internal::Removed(key));
                }
            }
            internal = rx.next() => {
                let Some(internal) = internal else { break };
                match internal {
                    Internal::Added(key) => {
                        if own_watcher {
                            let mut list = registered.lock().unwrap();
                            if !list.contains(&key) {
                                list.push(key.clone());
                            }
                        }
                        tokio::spawn(follow_item(connection.clone(), key, theme.clone(), tx.clone()));
                    }
                    Internal::Removed(key) => {
                        registered.lock().unwrap().retain(|k| *k != key);
                        if own_watcher {
                            let _ = connection
                                .emit_signal(None::<()>, WATCHER_PATH, WATCHER, "StatusNotifierItemUnregistered", &(key.as_str(),))
                                .await;
                        }
                        items.retain(|i| i.key != key);
                    }
                    Internal::Updated(item) => match items.iter_mut().find(|i| i.key == item.key) {
                        Some(existing) => *existing = item,
                        None => items.push(item),
                    },
                }
                if output.send(Event::Items(Arc::new(items.clone()))).await.is_err() {
                    break;
                }
            }
        }
    }
    Ok(())
}

// --------------------------------------------------------------- actions

/// A click: Activate, or the menu for menu-only items (and for apps whose
/// Activate does nothing but report an error).
pub async fn activate(connection: Connection, item: TrayItem) -> Option<Vec<MenuEntry>> {
    let (x, y) = anchor();
    if !item.item_is_menu
        && let Ok(proxy) = proxy(&connection, &item.bus, &item.path, ITEM).await
        && proxy.call_method("Activate", &(x, y)).await.is_ok()
    {
        return None;
    }
    menu(connection, item).await
}

pub async fn secondary_activate(connection: Connection, item: TrayItem) {
    let (x, y) = anchor();
    if let Ok(proxy) = proxy(&connection, &item.bus, &item.path, ITEM).await {
        let _ = proxy.call_method("SecondaryActivate", &(x, y)).await;
    }
}

/// A dbusmenu node: id, properties and children (`(ia{sv}av)`).
type Layout = (i32, HashMap<String, OwnedValue>, Vec<OwnedValue>);

/// The item's menu, or `None` if it has none.
pub async fn menu(connection: Connection, item: TrayItem) -> Option<Vec<MenuEntry>> {
    let path = item.menu.clone()?;
    let menu = proxy(&connection, &item.bus, path.as_str(), MENU).await.ok()?;
    let _ = menu.call_method("AboutToShow", &(0i32,)).await;
    let (_revision, (_root, _props, children)): (u32, Layout) =
        menu.call("GetLayout", &(0i32, -1i32, Vec::<String>::new())).await.ok()?;
    Some(children.iter().filter_map(|child| parse_layout(child)).collect())
}

pub async fn menu_clicked(connection: Connection, item: TrayItem, id: i32) {
    let Some(path) = item.menu.clone() else {
        return;
    };
    if let Ok(menu) = proxy(&connection, &item.bus, path.as_str(), MENU).await {
        let timestamp = 0u32;
        let _ = menu.call_method("Event", &(id, "clicked", Value::from(0i32), timestamp)).await;
    }
}

/// `(ia{sv}av)`: id, properties, children.
/// The value inside a variant (`v`), however deeply wrapped.
fn unwrap_variant<'a, 'b>(value: &'a Value<'b>) -> &'a Value<'b> {
    match value {
        Value::Value(inner) => unwrap_variant(inner),
        other => other,
    }
}

fn parse_layout(value: &Value<'_>) -> Option<MenuEntry> {
    let value = unwrap_variant(value);
    let Value::Structure(structure) = value else {
        return None;
    };
    let fields = structure.fields();
    let id = i32::try_from(fields.first()?).ok()?;
    let props: HashMap<String, OwnedValue> = match fields.get(1)? {
        Value::Dict(dict) => dict
            .iter()
            .filter_map(|(k, v)| {
                let key = String::try_from(unwrap_variant(k).try_clone().ok()?).ok()?;
                Some((key, OwnedValue::try_from(unwrap_variant(v).try_clone().ok()?).ok()?))
            })
            .collect(),
        _ => HashMap::new(),
    };
    let children = match fields.get(2)? {
        Value::Array(array) => array.iter().filter_map(parse_layout).collect(),
        _ => Vec::new(),
    };
    let string = |key: &str| props.get(key).and_then(|v| String::try_from(v.try_clone().ok()?).ok());
    let boolean = |key: &str| props.get(key).and_then(|v| bool::try_from(&**v).ok());
    let visible = boolean("visible").unwrap_or(true);
    if !visible {
        return None;
    }
    let toggle = string("toggle-type").filter(|t| !t.is_empty());
    let state = props.get("toggle-state").and_then(|v| i32::try_from(&**v).ok());
    Some(MenuEntry {
        id,
        // Mnemonics: "_Quit" is "Quit", "__" an underscore.
        label: string("label")
            .unwrap_or_default()
            .replace("__", "\u{0}")
            .replace('_', "")
            .replace('\u{0}', "_"),
        enabled: boolean("enabled").unwrap_or(true),
        separator: string("type").as_deref() == Some("separator"),
        checked: toggle.map(|_| state == Some(1)),
        children,
    })
}

// ------------------------------------------------------------------- UI

pub const ITEM_WIDTH: f32 = 32.0;
const MENU_WIDTH: f32 = 240.0;
const MENU_ROW: f32 = 32.0;
const SEPARATOR: f32 = 9.0;
const PAD: f32 = 16.0;

/// An open tray menu.
#[derive(Debug)]
pub struct TrayMenu {
    pub id: Id,
    pub backdrop: Id,
    pub key: String,
    pub entries: Vec<MenuEntry>,
}

/// Entries flattened for display: submenus are shown indented under their
/// parent.
fn flatten(entries: &[MenuEntry], depth: u8, out: &mut Vec<(u8, MenuEntry)>) {
    for entry in entries {
        out.push((depth, entry.clone()));
        if !entry.children.is_empty() {
            flatten(&entry.children, depth + 1, out);
        }
    }
}

impl Shell {
    /// The visible tray icons, for the taskbar.
    pub fn tray_view(&self) -> Option<Element<'_, Message>> {
        let items: Vec<&TrayItem> = self.tray_items.iter().filter(|i| !i.passive).collect();
        if items.is_empty() {
            return None;
        }
        let icons = items.into_iter().map(|item| {
            let glyph: Element<'_, Message> = match &item.icon {
                Some(TrayIcon::Raster(handle)) => image(handle.clone()).width(18).height(18).into(),
                Some(TrayIcon::Vector(handle)) => svg(handle.clone()).width(18).height(18).into(),
                None => icon(glyphs::apps(), 16.0, theme::text()),
            };
            let key = item.key.clone();
            let clickable = button(container(glyph).center(Length::Fill))
                .width(ITEM_WIDTH)
                .height(ITEM_WIDTH)
                .padding(0)
                .style(theme::ghost(8.0, false))
                .on_press(Message::TrayActivate(key.clone()));
            mouse_area(clickable)
                .on_right_press(Message::TrayMenu(key.clone()))
                .on_middle_press(Message::TraySecondary(key))
                .into()
        });
        Some(row(icons).spacing(0).align_y(Alignment::Center).into())
    }

    pub fn tray_item(&self, key: &str) -> Option<TrayItem> {
        self.tray_items.iter().find(|i| i.key == key).cloned()
    }

    pub fn open_tray_menu(&mut self, key: String, entries: Vec<MenuEntry>) -> Task<Message> {
        let close = Task::batch([
            self.close_menu(),
            self.close_quick(),
            self.close_task_menu(),
            self.close_tray_menu(),
        ]);
        if entries.is_empty() {
            return close;
        }
        let mut rows = Vec::new();
        flatten(&entries, 0, &mut rows);
        let height: f32 =
            rows.iter().map(|(_, e)| if e.separator { SEPARATOR } else { MENU_ROW }).sum::<f32>()
                + 12.0
                + 14.0;
        let size = ((MENU_WIDTH + 2.0 * PAD) as u32, (height + 2.0 * PAD).ceil() as u32);
        let x = crate::pointer::position().0 as f32;
        let bar = BAR_WIDTH.load(Ordering::Relaxed) as f32;
        // Centred on the pointer, kept on the screen.
        let left =
            (x - MENU_WIDTH / 2.0 - PAD).clamp(-PAD, (bar - MENU_WIDTH - PAD).max(-PAD)).round() as i32;
        let id = Id::unique();
        let backdrop = Id::unique();
        self.tray_menu = Some(TrayMenu { id, backdrop, key, entries });
        close
            .chain(Task::done(Message::NewLayerShell {
                settings: crate::start_menu::backdrop_surface(),
                id: backdrop,
            }))
            .chain(Task::done(Message::NewLayerShell {
                settings: NewLayerShellSettings {
                    size: Some(size),
                    layer: Layer::Top,
                    anchor: Anchor::Bottom | Anchor::Left,
                    exclusive_zone: None,
                    margin: Some((0, 0, 6 - PAD as i32, left)),
                    keyboard_interactivity: KeyboardInteractivity::None,
                    output_option: OutputOption::LastOutput,
                    events_transparent: false,
                    namespace: Some("lindos-popup".into()),
                },
                id,
            }))
    }

    pub fn close_tray_menu(&mut self) -> Task<Message> {
        match self.tray_menu.take() {
            Some(menu) => iced::window::close::<Message>(menu.id).chain(iced::window::close(menu.backdrop)),
            None => Task::none(),
        }
    }

    pub fn tray_menu_view<'a>(&'a self, menu: &'a TrayMenu) -> Element<'a, Message> {
        let mut rows = Vec::new();
        flatten(&menu.entries, 0, &mut rows);
        let mut list = Column::new();
        for (depth, entry) in rows {
            if entry.separator {
                list = list.push(
                    container(container(Space::new()).width(Length::Fill).height(1).style(|_| {
                        container::Style {
                            background: Some(iced::Background::Color(theme::separator())),
                            ..Default::default()
                        }
                    }))
                    .padding([4, 8])
                    .height(SEPARATOR),
                );
                continue;
            }
            let mark: Element<'_, Message> = match entry.checked {
                Some(true) => icon(glyphs::check(), 13.0, theme::text()),
                _ => Space::new().width(13).into(),
            };
            let color = if entry.enabled { theme::text() } else { theme::text_secondary() };
            let line = row![
                Space::new().width(depth as f32 * 14.0),
                mark,
                text(entry.label.clone()).size(13).color(color)
            ]
            .spacing(8)
            .align_y(Alignment::Center);
            let mut item = button(container(line).center_y(Length::Fill))
                .padding([0, 8])
                .height(MENU_ROW)
                .width(Length::Fill)
                .style(theme::ghost(6.0, false));
            if entry.enabled && entry.children.is_empty() {
                item = item.on_press(Message::TrayMenuClicked(entry.id));
            }
            list = list.push(item);
        }
        let card = container(column![list]).padding(6).width(MENU_WIDTH).style(crate::taskbar::bubble(12.0));
        container(card)
            .padding(PAD)
            .width(Length::Fill)
            .height(Length::Fill)
            .align_x(Alignment::Center)
            .align_y(Alignment::End)
            .into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys() {
        assert_eq!(
            split_key(":1.42/org/ayatana/NotificationItem/x"),
            (":1.42".into(), "/org/ayatana/NotificationItem/x".into())
        );
        assert_eq!(split_key("org.kde.foo"), ("org.kde.foo".into(), "/StatusNotifierItem".into()));
    }

    #[test]
    fn layout() {
        let child = Value::Structure(
            zbus::zvariant::StructureBuilder::new()
                .add_field(5i32)
                .add_field(HashMap::from([("label".to_owned(), Value::from("_Quit"))]))
                .add_field(Vec::<Value>::new())
                .build()
                .unwrap(),
        );
        let root = Value::Structure(
            zbus::zvariant::StructureBuilder::new()
                .add_field(0i32)
                .add_field(HashMap::<String, Value>::new())
                .add_field(vec![Value::Value(Box::new(child))])
                .build()
                .unwrap(),
        );
        let entry = parse_layout(&root).unwrap();
        assert_eq!(entry.children.len(), 1);
        assert_eq!(entry.children[0].label, "Quit");
        assert_eq!(entry.children[0].id, 5);
    }
}
