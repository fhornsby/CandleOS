//! Icons on the desktop: what is in `~/Desktop` (folders, files and app
//! launchers), on the wallpaper of the first screen, as on Windows.
//!
//! A click selects an icon, a double click opens it (a launcher starts its
//! app; anything else opens in its default app, folders in the file
//! manager). Right-click an icon for Open, Show in Files and Move to Trash,
//! or the desktop for New Folder, Open Desktop in Files and Change
//! Wallpaper. Launchers only run when their file is executable, so a
//! downloaded `.desktop` file cannot run a command by being clicked; an
//! untrusted one says so, and its menu has Allow Launching (as on GNOME).

use std::{
    hash::{DefaultHasher, Hash, Hasher},
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::atomic::Ordering,
    time::{Duration, Instant},
};

use iced::{
    Alignment, Background, Border, Color, Element, Length, Task,
    widget::{Column, Row, button, column, container, image, mouse_area, responsive, stack, svg, text},
    window::Id,
};
use iced_layershell::reexport::{Anchor, KeyboardInteractivity, Layer, NewLayerShellSettings, OutputOption};
use tracing::{info, warn};

use crate::{
    Icon, Message, Shell,
    apps::{self, App},
    glyphs::{self, icon},
    theme,
};

const CELL_W: f32 = 96.0;
const CELL_H: f32 = 100.0;
const ICON: f32 = 48.0;
const MARGIN: f32 = 14.0;
const DOUBLE_CLICK: Duration = Duration::from_millis(450);
const MENU_WIDTH: f32 = 220.0;
const MENU_ROW: f32 = 32.0;
const PAD: f32 = 16.0;
/// Our own toast's id, out of the way of the notification daemon's.
const UNTRUSTED_TOAST: u32 = u32::MAX - 1;

#[derive(Debug, Clone)]
pub struct DesktopItem {
    pub path: PathBuf,
    pub name: String,
    pub icon: Icon,
    /// A trusted launcher: opening it starts this app.
    pub app: Option<App>,
    pub is_dir: bool,
    /// A launcher that is not executable: it neither runs nor opens.
    pub untrusted: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DesktopAction {
    Open,
    AllowLaunching,
    ShowInFiles,
    Trash,
    NewFolder,
    OpenDesktopFolder,
    ChangeWallpaper,
}

#[derive(Debug)]
pub struct DesktopMenu {
    pub id: Id,
    pub backdrop: Id,
    /// The icon right-clicked, or `None` for the desktop itself.
    target: Option<PathBuf>,
}

#[derive(Debug, Default)]
pub struct DesktopIcons {
    pub items: Vec<DesktopItem>,
    selected: Option<PathBuf>,
    last_click: Option<(PathBuf, Instant)>,
    fingerprint: u64,
    pub menu: Option<DesktopMenu>,
}

pub fn desktop_dir() -> PathBuf {
    apps::user_dir("Desktop")
}

/// Changes whenever something in ~/Desktop is added, removed, renamed,
/// edited or made executable.
fn fingerprint(dir: &Path) -> u64 {
    let mut hasher = DefaultHasher::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        let mut names: Vec<(PathBuf, Option<(std::time::SystemTime, u32)>)> = entries
            .flatten()
            .map(|e| {
                (
                    e.path(),
                    std::fs::metadata(e.path()).ok().and_then(|m| Some((m.modified().ok()?, m.mode()))),
                )
            })
            .collect();
        names.sort();
        names.hash(&mut hasher);
    }
    hasher.finish()
}

fn is_executable(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.permissions().mode() & 0o111 != 0)
}

/// The theme icon name for a file, from its extension.
fn file_icon_name(path: &Path) -> &'static str {
    let ext = path.extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase).unwrap_or_default();
    match ext.as_str() {
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "svg" | "bmp" | "tif" | "tiff" | "heic" => {
            "image-x-generic"
        }
        "mp3" | "flac" | "ogg" | "wav" | "m4a" | "opus" => "audio-x-generic",
        "mp4" | "mkv" | "webm" | "avi" | "mov" => "video-x-generic",
        "pdf" => "application-pdf",
        "zip" | "tar" | "gz" | "xz" | "7z" | "rar" | "bz2" | "zst" => "package-x-generic",
        "odt" | "doc" | "docx" | "rtf" => "x-office-document",
        "ods" | "xls" | "xlsx" | "csv" => "x-office-spreadsheet",
        "odp" | "ppt" | "pptx" => "x-office-presentation",
        "html" | "htm" => "text-html",
        "sh" | "py" | "rs" | "c" | "js" | "ts" | "cs" | "json" | "toml" | "xml" => "text-x-script",
        "deb" => "application-x-deb",
        _ => "text-x-generic",
    }
}

fn themed_icon(names: &[&str], theme: &str, fallback: &str) -> Icon {
    for name in names {
        if let Some(path) = apps::find_icon(name, theme) {
            return if path.extension().is_some_and(|e| e == "svg") {
                Icon::Vector(svg::Handle::from_path(path))
            } else {
                Icon::Raster(image::Handle::from_path(path))
            };
        }
    }
    Icon::Letter(fallback.to_owned())
}

/// Photos show themselves (only formats we decode, and not huge files).
fn is_thumbnailable(path: &Path) -> bool {
    let ext = path.extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase);
    matches!(ext.as_deref(), Some("png" | "jpg" | "jpeg"))
        && std::fs::metadata(path).is_ok_and(|m| m.len() < 16 * 1024 * 1024)
}

/// Read ~/Desktop: folders first, then by name.
fn scan(dir: &Path, theme: &str) -> Vec<DesktopItem> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut items: Vec<DesktopItem> = entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            let file_name = path.file_name()?.to_string_lossy().into_owned();
            if file_name.starts_with('.') {
                return None;
            }
            let is_dir = path.is_dir();
            if !is_dir && path.extension().is_some_and(|e| e == "desktop") && is_executable(&path) {
                let app = App::from_file(&path, theme)?;
                let icon = match &app.icon {
                    Some(p) if p.extension().is_some_and(|e| e == "svg") => {
                        Icon::Vector(svg::Handle::from_path(p))
                    }
                    Some(p) => Icon::Raster(image::Handle::from_path(p)),
                    None => Icon::Letter(app.name.clone()),
                };
                return Some(DesktopItem {
                    path,
                    name: app.name.clone(),
                    icon,
                    app: Some(app),
                    is_dir,
                    untrusted: false,
                });
            }
            let icon = if is_dir {
                themed_icon(&["folder"], theme, &file_name)
            } else if is_thumbnailable(&path) {
                Icon::Raster(image::Handle::from_path(&path))
            } else {
                themed_icon(&[file_icon_name(&path), "text-x-generic", "unknown"], theme, &file_name)
            };
            let untrusted = !is_dir && path.extension().is_some_and(|e| e == "desktop");
            Some(DesktopItem { path, name: file_name, icon, app: None, is_dir, untrusted })
        })
        .collect();
    items.sort_by(|a, b| {
        b.is_dir.cmp(&a.is_dir).then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    items
}

/// Move a file to the freedesktop trash (where file managers find it).
fn trash(path: &Path) -> std::io::Result<()> {
    let data = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
        .ok_or_else(|| std::io::Error::other("no home folder"))?
        .join("Trash");
    let (files, info) = (data.join("files"), data.join("info"));
    std::fs::create_dir_all(&files)?;
    std::fs::create_dir_all(&info)?;
    let name = path.file_name().ok_or_else(|| std::io::Error::other("no file name"))?.to_string_lossy();
    let mut target = name.to_string();
    let mut n = 2;
    while files.join(&target).exists() || info.join(format!("{target}.trashinfo")).exists() {
        target = format!("{name}.{n}");
        n += 1;
    }
    let now = chrono::Local::now().format("%Y-%m-%dT%H:%M:%S");
    let escaped: String = path
        .to_string_lossy()
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect();
    std::fs::write(
        info.join(format!("{target}.trashinfo")),
        format!("[Trash Info]\nPath={escaped}\nDeletionDate={now}\n"),
    )?;
    if let Err(err) = std::fs::rename(path, files.join(&target)) {
        let _ = std::fs::remove_file(info.join(format!("{target}.trashinfo")));
        return Err(err);
    }
    Ok(())
}

impl Shell {
    /// Rescan ~/Desktop if it changed (checked with the app list).
    pub fn check_desktop(&mut self) {
        let dir = desktop_dir();
        let print = fingerprint(&dir);
        if print != self.desktop_icons.fingerprint {
            self.desktop_icons.fingerprint = print;
            self.desktop_icons.items = scan(&dir, &self.icon_theme);
        }
    }

    /// The screen the icons are on: the first one by name (eDP-1 before
    /// HDMI-A-1), as a laptop's own screen is usually the main one.
    pub fn icons_output(&self) -> Option<&String> {
        self.wallpapers.values().min()
    }

    pub fn desktop_click(&mut self, path: Option<PathBuf>) -> Task<Message> {
        let icons = &mut self.desktop_icons;
        let Some(path) = path else {
            icons.selected = None;
            return self.close_desktop_menu();
        };
        let double =
            icons.last_click.as_ref().is_some_and(|(p, at)| *p == path && at.elapsed() < DOUBLE_CLICK);
        icons.selected = Some(path.clone());
        if double {
            icons.last_click = None;
            return self.open_desktop_item(&path);
        }
        icons.last_click = Some((path, Instant::now()));
        Task::none()
    }

    fn open_desktop_item(&mut self, path: &Path) -> Task<Message> {
        let Some(item) = self.desktop_icons.items.iter().find(|i| i.path == path) else {
            return Task::none();
        };
        if let Some(app) = &item.app {
            app.launch(&self.config.terminal);
        } else if item.untrusted {
            let notification = crate::notifications::Notification {
                id: UNTRUSTED_TOAST,
                app_name: "Desktop".into(),
                summary: format!("“{}” is not trusted", item.name),
                body: "To run it, right-click it and choose Allow Launching.".into(),
                image: None,
                actions: Vec::new(),
                timeout: Some(Duration::from_secs(6)),
                critical: false,
            };
            return self.show_toast(notification);
        } else {
            apps::open_path(path.to_path_buf());
        }
        Task::none()
    }

    pub fn desktop_right_click(&mut self, target: Option<PathBuf>) -> Task<Message> {
        if target.is_some() {
            self.desktop_icons.selected = target.clone();
        }
        let close = Task::batch([
            self.close_menu(),
            self.close_quick(),
            self.close_task_menu(),
            self.close_desktop_menu(),
        ]);
        // Three rows either way, the card's padding and some slack.
        let size = ((MENU_WIDTH + 2.0 * PAD) as u32, (3.0 * MENU_ROW + 12.0 + 6.0 + 2.0 * PAD).ceil() as u32);
        // At the pointer, kept on the screen.
        let (x, y) = crate::pointer::position();
        let screen_width = crate::tray::BAR_WIDTH.load(Ordering::Relaxed);
        let screen_height = crate::tray::SCREEN_HEIGHT.load(Ordering::Relaxed) - theme::TASKBAR_HEIGHT as i32;
        let x = (x - PAD as i32).min(screen_width - size.0 as i32 + PAD as i32);
        let y = (y - PAD as i32).min(screen_height - size.1 as i32 + PAD as i32);
        let id = Id::unique();
        let backdrop = Id::unique();
        self.desktop_icons.menu = Some(DesktopMenu { id, backdrop, target });
        close
            .chain(Task::done(Message::NewLayerShell {
                settings: crate::start_menu::backdrop_surface(),
                id: backdrop,
            }))
            .chain(Task::done(Message::NewLayerShell {
                settings: NewLayerShellSettings {
                    size: Some(size),
                    layer: Layer::Top,
                    anchor: Anchor::Top | Anchor::Left,
                    exclusive_zone: None,
                    margin: Some((y.max(0), 0, 0, x.max(0))),
                    keyboard_interactivity: KeyboardInteractivity::None,
                    output_option: OutputOption::LastOutput,
                    events_transparent: false,
                    namespace: Some("lindos-popup".into()),
                },
                id,
            }))
    }

    pub fn close_desktop_menu(&mut self) -> Task<Message> {
        match self.desktop_icons.menu.take() {
            Some(menu) => iced::window::close::<Message>(menu.id).chain(iced::window::close(menu.backdrop)),
            None => Task::none(),
        }
    }

    pub fn desktop_action(&mut self, action: DesktopAction) -> Task<Message> {
        let target = self.desktop_icons.menu.as_ref().and_then(|m| m.target.clone());
        let close = self.close_desktop_menu();
        let dir = desktop_dir();
        match (action, target) {
            (DesktopAction::Open, Some(path)) => return close.chain(self.open_desktop_item(&path)),
            (DesktopAction::AllowLaunching, Some(path)) => {
                let allowed = std::fs::metadata(&path).and_then(|m| {
                    let mut permissions = m.permissions();
                    permissions.set_mode(permissions.mode() | 0o100);
                    std::fs::set_permissions(&path, permissions)
                });
                match allowed {
                    Ok(()) => self.check_desktop(),
                    Err(err) => warn!(path = %path.display(), "Cannot allow launching: {err}"),
                }
            }
            (DesktopAction::ShowInFiles, Some(path)) => {
                apps::open_path(path.parent().map(Path::to_path_buf).unwrap_or(dir));
            }
            (DesktopAction::Trash, Some(path)) => match trash(&path) {
                Ok(()) => {
                    info!(path = %path.display(), "Moved to the trash");
                    self.check_desktop();
                }
                Err(err) => warn!(path = %path.display(), "Cannot move to the trash: {err}"),
            },
            (DesktopAction::NewFolder, _) => {
                let mut name = "New Folder".to_owned();
                let mut n = 2;
                while dir.join(&name).exists() {
                    name = format!("New Folder {n}");
                    n += 1;
                }
                match std::fs::create_dir_all(dir.join(&name)) {
                    Ok(()) => self.check_desktop(),
                    Err(err) => warn!("Cannot create a folder on the desktop: {err}"),
                }
            }
            (DesktopAction::OpenDesktopFolder, _) => {
                let _ = std::fs::create_dir_all(&dir);
                apps::open_path(dir);
            }
            (DesktopAction::ChangeWallpaper, _) => {
                // Laurel Settings opens on a page given by name.
                let mut command = self.config.settings_command.clone();
                if command.len() == 1 && command[0].ends_with("laurel-settings") {
                    command.push("wallpaper".to_owned());
                }
                apps::spawn(&command);
            }
            _ => {}
        }
        close
    }

    pub fn desktop_menu_view<'a>(&'a self, menu: &'a DesktopMenu) -> Element<'a, Message> {
        let untrusted = menu
            .target
            .as_ref()
            .is_some_and(|t| self.desktop_icons.items.iter().any(|i| i.path == *t && i.untrusted));
        let entries: &[(DesktopAction, &str)] = if untrusted {
            &[
                (DesktopAction::AllowLaunching, "Allow Launching"),
                (DesktopAction::ShowInFiles, "Show in Files"),
                (DesktopAction::Trash, "Move to Trash"),
            ]
        } else if menu.target.is_some() {
            &[
                (DesktopAction::Open, "Open"),
                (DesktopAction::ShowInFiles, "Show in Files"),
                (DesktopAction::Trash, "Move to Trash"),
            ]
        } else {
            &[
                (DesktopAction::NewFolder, "New Folder"),
                (DesktopAction::OpenDesktopFolder, "Open Desktop in Files"),
                (DesktopAction::ChangeWallpaper, "Change Wallpaper…"),
            ]
        };
        let rows = entries.iter().map(|(action, label)| {
            button(container(text(*label).size(13)).center_y(Length::Fill))
                .padding([0, 10])
                .height(MENU_ROW)
                .width(Length::Fill)
                .style(theme::ghost(6.0, false))
                .on_press(Message::DesktopAction(*action))
                .into()
        });
        let card = container(Column::with_children(rows))
            .padding(6)
            .width(MENU_WIDTH)
            .style(crate::taskbar::bubble(12.0));
        container(card).padding(PAD).into()
    }

    /// The wallpaper, with the desktop icons over it on their screen.
    pub fn desktop_view(&self, id: Id) -> Element<'_, Message> {
        let wallpaper = self.wallpaper.view();
        let on_icons_output = self.wallpapers.get(&id).is_some_and(|name| Some(name) == self.icons_output());
        if !on_icons_output {
            return wallpaper;
        }
        // Icons fill columns top to bottom, left to right, above the taskbar.
        let columns = responsive(move |size| {
            let height = size.height - theme::TASKBAR_HEIGHT as f32 - 2.0 * MARGIN;
            let per_column = ((height / CELL_H).floor() as usize).max(1);
            let mut columns = Row::new();
            for chunk in self.desktop_icons.items.chunks(per_column) {
                columns =
                    columns.push(Column::with_children(chunk.iter().map(|item| self.desktop_cell(item))));
            }
            container(columns).padding(MARGIN).into()
        });
        // Clicks on an icon stop at the icon; the rest reach the desktop.
        let desktop = mouse_area(container(columns).width(Length::Fill).height(Length::Fill))
            .on_press(Message::DesktopClick(None))
            .on_right_press(Message::DesktopRightClick(None));
        stack![wallpaper, desktop].into()
    }

    fn desktop_cell<'a>(&'a self, item: &'a DesktopItem) -> Element<'a, Message> {
        let selected = self.desktop_icons.selected.as_ref() == Some(&item.path);
        let picture: Element<'a, Message> = match &item.icon {
            Icon::Raster(handle) => image(handle.clone()).width(ICON).height(ICON).into(),
            Icon::Vector(handle) => svg(handle.clone()).width(ICON).height(ICON).into(),
            Icon::Letter(_) => icon(glyphs::documents(), ICON - 8.0, Color::WHITE),
        };
        let label = container(
            text(&item.name)
                .size(12)
                .color(Color::WHITE)
                .align_x(Alignment::Center)
                .width(Length::Fill)
                .wrapping(text::Wrapping::WordOrGlyph),
        )
        .max_height(34.0)
        .clip(true)
        .padding([1, 4])
        .style(|_| container::Style {
            background: Some(Background::Color(Color { a: 0.32, ..Color::BLACK })),
            border: Border { radius: 6.0.into(), ..Default::default() },
            ..Default::default()
        });
        let cell = container(column![picture, label].spacing(6).align_x(Alignment::Center))
            .padding(6)
            .width(CELL_W)
            .height(CELL_H)
            .style(move |_| container::Style {
                background: selected.then_some(Background::Color(Color { a: 0.35, ..theme::accent() })),
                border: Border {
                    radius: 10.0.into(),
                    color: if selected { Color { a: 0.8, ..theme::accent() } } else { Color::TRANSPARENT },
                    width: if selected { 1.0 } else { 0.0 },
                },
                ..Default::default()
            });
        mouse_area(cell)
            .on_press(Message::DesktopClick(Some(item.path.clone())))
            .on_right_press(Message::DesktopRightClick(Some(item.path.clone())))
            .into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trash_and_scan() {
        let home = std::env::temp_dir().join(format!("lindos-desktop-{}", std::process::id()));
        let desktop = home.join("Desktop");
        std::fs::create_dir_all(desktop.join("Photos")).unwrap();
        std::fs::write(desktop.join("notes.txt"), "hi").unwrap();
        std::fs::write(desktop.join(".hidden"), "").unwrap();
        // Not executable: shown as a file, not run.
        std::fs::write(
            desktop.join("evil.desktop"),
            "[Desktop Entry]\nType=Application\nName=Evil\nExec=rm -rf ~\n",
        )
        .unwrap();
        let items = scan(&desktop, "Adwaita");
        let names: Vec<&str> = items.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(names, ["Photos", "evil.desktop", "notes.txt"]);
        assert!(items.iter().all(|i| i.app.is_none()));
        assert!(items.iter().find(|i| i.name == "evil.desktop").is_some_and(|i| i.untrusted));

        // SAFETY: only this test reads XDG_DATA_HOME in this process.
        unsafe { std::env::set_var("XDG_DATA_HOME", home.join("data")) };
        trash(&desktop.join("notes.txt")).unwrap();
        assert!(home.join("data/Trash/files/notes.txt").exists());
        let info = std::fs::read_to_string(home.join("data/Trash/info/notes.txt.trashinfo")).unwrap();
        assert!(info.contains("Path=") && info.contains("notes.txt"));
        std::fs::remove_dir_all(&home).unwrap();
    }
}
