//! Compositor configuration.
//!
//! The file lives at `$XDG_CONFIG_HOME/candle/compositor.toml`. Every field is
//! optional; a missing file is equivalent to an empty one. Unknown keys are
//! rejected so that typos are reported instead of silently ignored.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    str::FromStr,
};

use anyhow::{Context, bail};
use serde::{Deserialize, Deserializer, de};
use smithay::{
    input::keyboard::{Keysym, ModifiersState, XkbConfig, xkb},
    utils::Transform,
};
use tracing::info;

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct Config {
    pub input: InputConfig,
    pub cursor: CursorConfig,
    #[serde(rename = "output")]
    pub outputs: Vec<OutputConfig>,
    pub xwayland: XwaylandConfig,
    /// Extra environment variables for every process the compositor spawns.
    pub environment: BTreeMap<String, String>,
    /// Commands started once the compositor is ready. Defaults to the
    /// Candle shell, which also sets the wallpaper.
    pub spawn_at_startup: StartupCommands,
    pub keybindings: Keybindings,
    pub blur: BlurConfig,
    pub decorations: DecorationsConfig,
}

/// Background blur behind translucent surfaces.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct BlurConfig {
    pub enable: bool,
    /// Down/up-sampling passes (1..=6): each one doubles the blur radius.
    pub passes: u32,
    /// Sample offset per pass, in pixels (0.5..=10).
    pub offset: f32,
    /// Colour saturation of the blurred backdrop (1 = unchanged).
    pub saturation: f32,
    /// Brightness of the blurred backdrop (1 = unchanged).
    pub brightness: f32,
    /// Dithering noise against banding (0..=0.1).
    pub noise: f32,
    /// Layer-shell namespaces that get blur wherever they are translucent,
    /// without asking for it through a protocol (the Candle shell).
    pub layer_namespaces: Vec<String>,
    /// Window app IDs (Wayland `app_id` or X11 class) treated the same way.
    /// Avalonia's Wayland backend has no blur API, so this is how Avalonia
    /// apps get blur behind their translucent parts.
    pub app_ids: Vec<String>,
    /// Surface alpha above which blur shows behind `layer-namespaces`
    /// surfaces; their lower-alpha parts (drop shadows) stay unblurred.
    pub layer_alpha_threshold: f32,
    /// The same for `app-ids` windows. Lower, so that light translucent
    /// sidebars are blurred too; client-side shadows fainter than this stay
    /// sharp.
    pub window_alpha_threshold: f32,
}

impl Default for BlurConfig {
    fn default() -> Self {
        Self {
            enable: true,
            passes: 3,
            offset: 3.0,
            saturation: 1.7,
            brightness: 1.02,
            noise: 0.025,
            layer_namespaces: vec![
                "candle-shell".into(),
                "candle-start-menu".into(),
                "candle-notifications".into(),
                // Taskbar tooltips and menus.
                "candle-popup".into(),
            ],
            app_ids: Vec::new(),
            layer_alpha_threshold: 0.5,
            window_alpha_threshold: 0.2,
        }
    }
}

/// Server-side window decorations.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct DecorationsConfig {
    /// Mode for Wayland windows that support xdg-decoration but state no
    /// preference. Windows that ask for a mode always get it.
    pub default: DecorationModeConfig,
    /// Decorate X11 windows unless they opt out through `_MOTIF_WM_HINTS`.
    pub x11: bool,
    /// Title bar buttons, left to right, placed at the right end.
    pub buttons: Vec<TitlebarButton>,
}

impl Default for DecorationsConfig {
    fn default() -> Self {
        Self {
            default: DecorationModeConfig::Server,
            x11: true,
            buttons: vec![TitlebarButton::Minimize, TitlebarButton::Maximize, TitlebarButton::Close],
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DecorationModeConfig {
    Client,
    Server,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TitlebarButton {
    Close,
    Minimize,
    Maximize,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct InputConfig {
    pub keyboard: KeyboardConfig,
    pub touchpad: TouchpadConfig,
    pub mouse: MouseConfig,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct KeyboardConfig {
    pub rules: String,
    pub model: String,
    pub layout: String,
    pub variant: String,
    pub options: Option<String>,
    /// Key repeat rate in characters per second.
    pub repeat_rate: i32,
    /// Delay before key repeat starts, in milliseconds.
    pub repeat_delay: i32,
}

impl Default for KeyboardConfig {
    fn default() -> Self {
        Self {
            rules: String::new(),
            model: String::new(),
            layout: String::new(),
            variant: String::new(),
            options: None,
            repeat_rate: 25,
            repeat_delay: 600,
        }
    }
}

/// Where distributions store the system keyboard layout: Debian and Ubuntu
/// (`dpkg-reconfigure keyboard-configuration`), systemd's `localectl`
/// (vconsole.conf since systemd 251, the Xorg snippet before), and on
/// FreeBSD the Xorg snippets under /usr/local, as its handbook names them.
const SYSTEM_KEYBOARD_FILES: &[&str] = &[
    "/etc/default/keyboard",
    "/etc/vconsole.conf",
    "/etc/X11/xorg.conf.d/00-keyboard.conf",
    "/usr/local/etc/X11/xorg.conf.d/00-keyboard.conf",
    "/usr/local/etc/X11/xorg.conf.d/keyboard.conf",
    "/usr/local/etc/X11/xorg.conf.d/kbd-layout-multi.conf",
];

/// A keyboard setting read from a system file.
#[derive(Debug, Default, PartialEq, Eq)]
struct SystemKeyboard {
    model: String,
    layout: String,
    variant: String,
    options: String,
}

impl SystemKeyboard {
    /// `XKBLAYOUT="gb"` lines (shell syntax) or `Option "XkbLayout" "gb"`
    /// lines (Xorg syntax).
    fn parse(text: &str) -> Self {
        let mut keyboard = Self::default();
        for line in text.lines().map(str::trim) {
            let (key, value) = if let Some(rest) = line.strip_prefix("Option") {
                let mut parts = rest.split('"').map(str::trim).filter(|p| !p.is_empty());
                let (Some(key), value) = (parts.next(), parts.next()) else {
                    continue;
                };
                (key.to_ascii_uppercase(), value.unwrap_or_default().to_owned())
            } else if let Some((key, value)) = line.split_once('=') {
                let value = value.trim();
                let value = value.strip_prefix('"').and_then(|v| v.strip_suffix('"')).unwrap_or(value);
                (key.trim().to_owned(), value.to_owned())
            } else {
                continue;
            };
            match key.as_str() {
                "XKBMODEL" => keyboard.model = value,
                "XKBLAYOUT" => keyboard.layout = value,
                "XKBVARIANT" => keyboard.variant = value,
                "XKBOPTIONS" => keyboard.options = value,
                _ => {}
            }
        }
        keyboard
    }
}

impl KeyboardConfig {
    /// Without a `layout` in the config, use the system's keyboard setting,
    /// as X11 sessions do. `XKB_DEFAULT_LAYOUT` still wins over it, since
    /// libxkbcommon reads that itself.
    fn use_system_layout(&mut self) {
        if !self.layout.is_empty() || std::env::var_os("XKB_DEFAULT_LAYOUT").is_some() {
            return;
        }
        let Some((path, system)) = SYSTEM_KEYBOARD_FILES.iter().find_map(|path| {
            let system = SystemKeyboard::parse(&std::fs::read_to_string(path).ok()?);
            (!system.layout.is_empty()).then_some((path, system))
        }) else {
            return;
        };
        info!(
            layout = system.layout,
            variant = system.variant,
            from = path,
            "Using the system keyboard layout"
        );
        self.apply_system(system);
    }

    fn apply_system(&mut self, system: SystemKeyboard) {
        self.layout = system.layout;
        if self.variant.is_empty() {
            self.variant = system.variant;
        }
        if self.model.is_empty() {
            self.model = system.model;
        }
        if self.options.is_none() && !system.options.is_empty() {
            self.options = Some(system.options);
        }
    }

    pub fn xkb_config(&self) -> XkbConfig<'_> {
        XkbConfig {
            rules: &self.rules,
            model: &self.model,
            layout: &self.layout,
            variant: &self.variant,
            options: self.options.clone(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct TouchpadConfig {
    pub tap: bool,
    pub natural_scroll: bool,
    pub disable_while_typing: bool,
    pub accel_speed: f64,
    pub left_handed: bool,
    pub middle_emulation: bool,
}

impl Default for TouchpadConfig {
    fn default() -> Self {
        Self {
            tap: true,
            natural_scroll: true,
            disable_while_typing: true,
            accel_speed: 0.0,
            left_handed: false,
            middle_emulation: false,
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct MouseConfig {
    pub natural_scroll: bool,
    pub accel_speed: f64,
    /// `adaptive` (libinput default) or `flat`.
    pub accel_profile: Option<AccelProfile>,
    pub left_handed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AccelProfile {
    Adaptive,
    Flat,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct CursorConfig {
    /// XCursor theme name. Falls back to `$XCURSOR_THEME`, then `default`.
    pub theme: Option<String>,
    /// Nominal cursor size in logical pixels. Falls back to `$XCURSOR_SIZE`.
    pub size: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct OutputConfig {
    /// Connector name, e.g. `eDP-1` or `HDMI-A-1`.
    pub name: String,
    #[serde(default = "default_true")]
    pub enable: bool,
    /// Preferred mode as `WIDTHxHEIGHT` or `WIDTHxHEIGHT@HZ`.
    pub mode: Option<ModeConfig>,
    /// Fractional scale factor. Defaults to an automatic guess from the DPI.
    pub scale: Option<f64>,
    #[serde(default)]
    pub transform: TransformConfig,
    /// Position in the global logical coordinate space.
    pub position: Option<PositionConfig>,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PositionConfig {
    pub x: i32,
    pub y: i32,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ModeConfig {
    pub width: u16,
    pub height: u16,
    /// Refresh rate in Hz, if specified.
    pub refresh: Option<f64>,
}

impl ModeConfig {
    /// Whether a display running `mode` already shows this one (the
    /// refresh rate within half a hertz, as the settings app rounds it).
    pub fn matches(&self, mode: &smithay::output::Mode) -> bool {
        mode.size == (i32::from(self.width), i32::from(self.height)).into()
            && self.refresh.is_none_or(|hz| (f64::from(mode.refresh) / 1000.0 - hz).abs() < 0.5)
    }
}

impl FromStr for ModeConfig {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (size, refresh) = match s.split_once('@') {
            Some((size, refresh)) => (size, Some(refresh)),
            None => (s, None),
        };
        let (w, h) = size
            .split_once('x')
            .with_context(|| format!("mode `{s}` must look like 1920x1080 or 1920x1080@60"))?;
        let width = w.trim().parse().context("invalid mode width")?;
        let height = h.trim().parse().context("invalid mode height")?;
        let refresh = refresh
            .map(|r| r.trim().trim_end_matches("Hz").parse::<f64>())
            .transpose()
            .context("invalid refresh rate")?;
        if width == 0 || height == 0 {
            bail!("mode `{s}` has a zero dimension");
        }
        Ok(Self { width, height, refresh })
    }
}

impl<'de> Deserialize<'de> for ModeConfig {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        s.parse().map_err(de::Error::custom)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TransformConfig {
    #[default]
    Normal,
    #[serde(rename = "90")]
    Rotate90,
    #[serde(rename = "180")]
    Rotate180,
    #[serde(rename = "270")]
    Rotate270,
    Flipped,
    #[serde(rename = "flipped-90")]
    Flipped90,
    #[serde(rename = "flipped-180")]
    Flipped180,
    #[serde(rename = "flipped-270")]
    Flipped270,
}

impl From<TransformConfig> for Transform {
    fn from(value: TransformConfig) -> Self {
        match value {
            TransformConfig::Normal => Transform::Normal,
            TransformConfig::Rotate90 => Transform::_90,
            TransformConfig::Rotate180 => Transform::_180,
            TransformConfig::Rotate270 => Transform::_270,
            TransformConfig::Flipped => Transform::Flipped,
            TransformConfig::Flipped90 => Transform::Flipped90,
            TransformConfig::Flipped180 => Transform::Flipped180,
            TransformConfig::Flipped270 => Transform::Flipped270,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct XwaylandConfig {
    /// Start Xwayland so that X11 applications work. Stock Avalonia (without
    /// `UseWayland()`) is an X11 client, so this is on by default.
    pub enable: bool,
}

impl Default for XwaylandConfig {
    fn default() -> Self {
        Self { enable: true }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpawnConfig {
    pub command: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(transparent)]
pub struct StartupCommands(pub Vec<SpawnConfig>);

impl Default for StartupCommands {
    fn default() -> Self {
        Self(vec![SpawnConfig { command: vec!["candle-shell".into()] }])
    }
}

/// An action bound to a key combination.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Action {
    Quit,
    Spawn(Vec<String>),
    CloseWindow,
    ToggleMaximize,
    ToggleFullscreen,
    Minimize,
    FocusNextWindow,
    FocusPreviousWindow,
    /// Save the output under the pointer and copy it to the clipboard.
    Screenshot,
    /// Same for the focused window.
    ScreenshotWindow,
    /// Open the default terminal (see `utils::TERMINALS`).
    Terminal,
    /// Snap the focused window to the left or right half, the Windows way
    /// (Super+Left/Right); from the other half it goes back to its size.
    SnapLeft,
    SnapRight,
    /// Super+Up: a half becomes a quarter, anything else maximizes.
    SnapUp,
    /// Super+Down: a half becomes a quarter, maximized goes back to its
    /// size, and a plain window is minimized.
    SnapDown,
    /// Virtual desktops: go to the next or previous one, add one (and go
    /// there), close the current one, or take the focused window along.
    WorkspaceNext,
    WorkspacePrevious,
    WorkspaceNew,
    WorkspaceClose,
    MoveToWorkspaceNext,
    MoveToWorkspacePrevious,
    /// Nothing: unbinds a default binding.
    None,
}

impl Action {
    /// `candle-shell screen-reader`, which works even on the lock screen.
    pub fn is_screen_reader_toggle(&self) -> bool {
        matches!(self, Self::Spawn(command) if command == &["candle-shell", "screen-reader"])
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Modifiers {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub logo: bool,
}

impl Modifiers {
    pub fn from_state(state: &ModifiersState) -> Self {
        Self { ctrl: state.ctrl, alt: state.alt, shift: state.shift, logo: state.logo }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct KeyCombo {
    pub modifiers: Modifiers,
    /// Lower-cased keysym so that `Super+Q` and `Super+Shift+q` resolve the
    /// way users expect regardless of the shift level.
    pub keysym: Keysym,
}

impl FromStr for KeyCombo {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let mut modifiers = Modifiers { ctrl: false, alt: false, shift: false, logo: false };
        // A lone `Super` is a tap binding: it fires when Super is pressed
        // and released without any other key or button in between.
        if matches!(s.trim().to_ascii_lowercase().as_str(), "super" | "logo" | "mod4" | "win") {
            return Ok(Self { modifiers, keysym: Keysym::Super_L });
        }
        let mut parts: Vec<&str> = s.split('+').map(str::trim).collect();
        let key = parts.pop().filter(|k| !k.is_empty()).context("empty key binding")?;
        for part in parts {
            match part.to_ascii_lowercase().as_str() {
                "ctrl" | "control" => modifiers.ctrl = true,
                "alt" | "mod1" => modifiers.alt = true,
                "shift" => modifiers.shift = true,
                "super" | "logo" | "mod4" | "win" => modifiers.logo = true,
                other => bail!("unknown modifier `{other}` in `{s}`"),
            }
        }
        let keysym = xkb::keysym_from_name(key, xkb::KEYSYM_CASE_INSENSITIVE);
        if keysym.raw() == xkb::keysyms::KEY_NoSymbol {
            bail!("unknown key `{key}` in `{s}`");
        }
        Ok(Self { modifiers, keysym: normalize_keysym(keysym) })
    }
}

/// Map a keysym to its lower-case form so bindings are shift-level agnostic.
pub fn normalize_keysym(keysym: Keysym) -> Keysym {
    match keysym.key_char() {
        Some(c) if c.is_uppercase() => {
            let mut lower = c.to_lowercase();
            match (lower.next(), lower.next()) {
                (Some(l), None) => Keysym::from_char(l),
                _ => keysym,
            }
        }
        _ => keysym,
    }
}

#[derive(Debug, Clone)]
pub struct Keybindings(pub Vec<(KeyCombo, Action)>);

impl Keybindings {
    pub fn action_for(&self, modifiers: &ModifiersState, keysym: Keysym) -> Option<&Action> {
        let combo =
            KeyCombo { modifiers: Modifiers::from_state(modifiers), keysym: normalize_keysym(keysym) };
        self.0.iter().find(|(c, _)| *c == combo).map(|(_, a)| a)
    }

    /// Action bound to tapping Super, if any.
    pub fn super_tap(&self) -> Option<&Action> {
        let tap = KeyCombo {
            modifiers: Modifiers { ctrl: false, alt: false, shift: false, logo: false },
            keysym: Keysym::Super_L,
        };
        self.0.iter().find(|(c, _)| *c == tap).map(|(_, a)| a)
    }
}

impl Default for Keybindings {
    fn default() -> Self {
        let defaults: &[(&str, Action)] = &[
            ("Super", Action::Spawn(vec!["candle-shell".into(), "toggle-start-menu".into()])),
            ("Super+Shift+E", Action::Quit),
            ("Super+Q", Action::CloseWindow),
            ("Super+Up", Action::SnapUp),
            ("Super+Left", Action::SnapLeft),
            ("Super+Right", Action::SnapRight),
            ("Super+F", Action::ToggleFullscreen),
            ("Super+Down", Action::SnapDown),
            // Desktops, with the Windows keys.
            ("Ctrl+Super+Right", Action::WorkspaceNext),
            ("Ctrl+Super+Left", Action::WorkspacePrevious),
            ("Ctrl+Super+D", Action::WorkspaceNew),
            ("Ctrl+Super+F4", Action::WorkspaceClose),
            ("Ctrl+Super+Shift+Right", Action::MoveToWorkspaceNext),
            ("Ctrl+Super+Shift+Left", Action::MoveToWorkspacePrevious),
            ("Super+L", Action::Spawn(vec!["candle-shell".into(), "lock".into()])),
            // The screen reader, as on GNOME.
            ("Super+Alt+S", shell("screen-reader")),
            ("Super+Return", Action::Terminal),
            ("Print", Action::Screenshot),
            ("Alt+Print", Action::ScreenshotWindow),
            ("Alt+Tab", Action::FocusNextWindow),
            ("Alt+Shift+Tab", Action::FocusPreviousWindow),
            // Media keys: the shell changes the level and shows it.
            ("XF86AudioRaiseVolume", shell("volume-up")),
            ("XF86AudioLowerVolume", shell("volume-down")),
            ("XF86AudioMute", shell("volume-mute")),
            ("XF86AudioMicMute", shell("mic-mute")),
            ("XF86MonBrightnessUp", shell("brightness-up")),
            ("XF86MonBrightnessDown", shell("brightness-down")),
            ("XF86AudioPlay", shell("play-pause")),
            ("XF86AudioPause", shell("play-pause")),
            ("XF86AudioNext", shell("next")),
            ("XF86AudioPrev", shell("previous")),
            ("XF86AudioStop", shell("stop")),
        ];
        Self(
            defaults
                .iter()
                .map(|(combo, action)| (combo.parse().expect("invalid default binding"), action.clone()))
                .collect(),
        )
    }
}

/// A command for the shell's control socket.
fn shell(command: &str) -> Action {
    Action::Spawn(vec!["candle-shell".into(), command.into()])
}

impl<'de> Deserialize<'de> for Keybindings {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // The user table goes over the defaults, so new defaults (and keys
        // the user never thought of) keep working; `"none"` unbinds one.
        let table = BTreeMap::<String, Action>::deserialize(deserializer)?;
        let mut seen = Vec::with_capacity(table.len());
        let mut bindings = Self::default().0;
        for (combo, action) in table {
            let combo: KeyCombo = combo.parse().map_err(de::Error::custom)?;
            if seen.contains(&combo) {
                return Err(de::Error::custom(format!("duplicate key binding for {combo:?}")));
            }
            seen.push(combo);
            bindings.retain(|(c, _)| *c != combo);
            if action != Action::None {
                bindings.push((combo, action));
            }
        }
        Ok(Self(bindings))
    }
}

impl Config {
    pub fn default_path() -> Option<PathBuf> {
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))?;
        Some(base.join("candle").join("compositor.toml"))
    }

    /// The login screen's: nothing to start, no shortcuts (a terminal there
    /// would run as the greeter's user), no X11.
    pub fn greeter() -> Self {
        let mut config = Self {
            spawn_at_startup: StartupCommands(Vec::new()),
            keybindings: Keybindings(Vec::new()),
            ..Self::default()
        };
        config.xwayland.enable = false;
        config.input.keyboard.use_system_layout();
        config
    }

    pub fn load(path: Option<&Path>) -> anyhow::Result<Self> {
        let mut config = Self::load_file(path)?;
        config.input.keyboard.use_system_layout();
        Ok(config)
    }

    fn load_file(path: Option<&Path>) -> anyhow::Result<Self> {
        let (path, explicit) = match path {
            Some(path) => (path.to_path_buf(), true),
            None => match Self::default_path() {
                Some(path) => (path, false),
                None => return Ok(Self::default()),
            },
        };
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound && !explicit => {
                return Ok(Self::default());
            }
            Err(err) => return Err(err).with_context(|| format!("reading {}", path.display())),
        };
        Self::parse(&text).with_context(|| format!("parsing {}", path.display()))
    }

    pub fn parse(text: &str) -> anyhow::Result<Self> {
        let config: Self = toml::from_str(text)?;
        let blur = &config.blur;
        if !(1..=6).contains(&blur.passes) {
            bail!("blur.passes must be between 1 and 6");
        }
        if !(0.5..=10.0).contains(&blur.offset) || !(0.0..=0.1).contains(&blur.noise) {
            bail!("blur.offset must be in 0.5..=10 and blur.noise in 0..=0.1");
        }
        let mut seen = std::collections::HashSet::new();
        if !config.decorations.buttons.iter().all(|b| seen.insert(*b)) {
            bail!("decorations.buttons lists a button twice");
        }
        for output in &config.outputs {
            if let Some(scale) = output.scale
                && !(0.25..=10.0).contains(&scale)
            {
                bail!("output {}: scale {scale} is out of range (0.25..=10)", output.name);
            }
        }
        Ok(config)
    }

    pub fn output(&self, name: &str) -> Option<&OutputConfig> {
        self.outputs.iter().find(|o| o.name == name)
    }

    pub fn cursor_theme(&self) -> String {
        self.cursor
            .theme
            .clone()
            .or_else(|| std::env::var("XCURSOR_THEME").ok())
            .unwrap_or_else(|| "default".to_owned())
    }

    pub fn cursor_size(&self) -> u32 {
        self.cursor
            .size
            .or_else(|| std::env::var("XCURSOR_SIZE").ok().and_then(|s| s.parse().ok()))
            .filter(|size| *size > 0)
            .unwrap_or(24)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_config_is_default() {
        let config = Config::parse("").unwrap();
        assert!(config.xwayland.enable);
        assert_eq!(config.input.keyboard.repeat_rate, 25);
        assert!(!config.keybindings.0.is_empty());
        assert_eq!(config.spawn_at_startup.0[0].command, ["candle-shell"]);
    }

    #[test]
    fn mode_matches_the_running_one() {
        let running = smithay::output::Mode { size: (1280, 800).into(), refresh: 74_934 };
        assert!("1280x800@75".parse::<ModeConfig>().unwrap().matches(&running));
        assert!("1280x800".parse::<ModeConfig>().unwrap().matches(&running));
        assert!(!"1280x800@60".parse::<ModeConfig>().unwrap().matches(&running));
        assert!(!"1920x1080@75".parse::<ModeConfig>().unwrap().matches(&running));
    }

    #[test]
    fn greeter_starts_nothing_and_binds_nothing() {
        let config = Config::greeter();
        assert!(!config.xwayland.enable);
        assert!(config.keybindings.0.is_empty());
        assert!(config.spawn_at_startup.0.is_empty());
    }

    #[test]
    fn parses_full_config() {
        let config = Config::parse(
            r#"
            environment = { QT_QPA_PLATFORM = "wayland" }

            [input.keyboard]
            layout = "us,de"
            options = "grp:alt_shift_toggle"
            repeat-rate = 30

            [input.touchpad]
            tap = false

            [cursor]
            theme = "Adwaita"
            size = 32

            [[output]]
            name = "eDP-1"
            mode = "2560x1600@120"
            scale = 1.5
            transform = "90"
            position = { x = 0, y = 0 }

            [[spawn-at-startup]]
            command = ["candle-shell"]

            [keybindings]
            "Super+Return" = { spawn = ["foot"] }
            "Ctrl+Alt+Delete" = "quit"
            "#,
        )
        .unwrap();
        let output = config.output("eDP-1").unwrap();
        assert_eq!(output.mode, Some(ModeConfig { width: 2560, height: 1600, refresh: Some(120.0) }));
        assert_eq!(output.transform, TransformConfig::Rotate90);
        assert_eq!(config.cursor_size(), 32);
        // Super+Return replaces a default; Ctrl+Alt+Delete is new.
        assert_eq!(config.keybindings.0.len(), Keybindings::default().0.len() + 1);
        assert!(!config.input.touchpad.tap);
        assert_eq!(config.environment["QT_QPA_PLATFORM"], "wayland");
    }

    #[test]
    fn system_keyboard_files() {
        let debian = "# KEYBOARD CONFIGURATION FILE\nXKBMODEL=\"pc105\"\nXKBLAYOUT=\"gb\"\nXKBVARIANT=\"\"\nXKBOPTIONS=\"\"\n\nBACKSPACE=\"guess\"\n";
        assert_eq!(
            SystemKeyboard::parse(debian),
            SystemKeyboard { model: "pc105".into(), layout: "gb".into(), ..Default::default() }
        );
        let vconsole = "KEYMAP=uk\nXKBLAYOUT=gb\nXKBVARIANT=extd\n";
        assert_eq!(SystemKeyboard::parse(vconsole).variant, "extd");
        let xorg = "Section \"InputClass\"\n        Identifier \"system-keyboard\"\n        MatchIsKeyboard \"on\"\n        Option \"XkbLayout\" \"gb,us\"\n        Option \"XkbOptions\" \"grp:alt_shift_toggle\"\nEndSection\n";
        let xorg = SystemKeyboard::parse(xorg);
        assert_eq!((xorg.layout.as_str(), xorg.options.as_str()), ("gb,us", "grp:alt_shift_toggle"));

        // The config's own variant and options win over the system's.
        let mut config = KeyboardConfig { options: Some("caps:escape".into()), ..Default::default() };
        config.apply_system(SystemKeyboard::parse("XKBLAYOUT=gb\nXKBOPTIONS=compose:ralt"));
        assert_eq!((config.layout.as_str(), config.options.as_deref()), ("gb", Some("caps:escape")));
    }

    #[test]
    fn example_config_parses() {
        let config = Config::parse(include_str!("../../resources/compositor.example.toml")).unwrap();
        // The example repeats defaults; nothing is lost or added.
        assert_eq!(config.keybindings.0.len(), Keybindings::default().0.len());
        assert_eq!(config.spawn_at_startup.0.len(), 1);
    }

    #[test]
    fn rejects_unknown_keys_and_bad_values() {
        assert!(Config::parse("[cursor]\nthem = \"x\"").is_err());
        assert!(Config::parse("[[output]]\nname = \"a\"\nscale = 0").is_err());
        assert!(Config::parse("[[output]]\nname = \"a\"\nmode = \"1920\"").is_err());
        assert!(Config::parse("[keybindings]\n\"Hyper+Q\" = \"quit\"").is_err());
    }

    #[test]
    fn keybinding_matching_ignores_case() {
        let bindings = Keybindings::default();
        let mods = ModifiersState { logo: true, ..Default::default() };
        assert_eq!(bindings.action_for(&mods, Keysym::Q), Some(&Action::CloseWindow));
        assert_eq!(bindings.action_for(&mods, Keysym::q), Some(&Action::CloseWindow));
    }

    #[test]
    fn super_tap_binding() {
        assert!(Keybindings::default().super_tap().is_some());
        let config = Config::parse("[keybindings]\n\"Super+Q\" = \"quit\"").unwrap();
        assert!(config.keybindings.super_tap().is_some(), "user bindings go over the defaults");
        let config = Config::parse("[keybindings]\nSuper = \"none\"").unwrap();
        assert!(config.keybindings.super_tap().is_none());
        let config = Config::parse("[keybindings]\nSuper = \"quit\"").unwrap();
        assert_eq!(config.keybindings.super_tap(), Some(&Action::Quit));
    }
}
