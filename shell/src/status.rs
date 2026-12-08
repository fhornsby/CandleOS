//! System status for the taskbar and quick settings: battery, backlight,
//! volume, network and Bluetooth.
//!
//! Sources, chosen to avoid linking GLib/GTK client libraries:
//! * battery and backlight: the kernel's sysfs (on FreeBSD, the ACPI
//!   battery sysctls and the backlight(9) devices);
//! * brightness changes: logind's `SetBrightness` (no root needed; on
//!   FreeBSD the backlight device, which the `video` group may write);
//! * volume: `pactl` (works with PulseAudio and PipeWire's pulse server),
//!   with `pactl subscribe` for live updates;
//! * network: NetworkManager's D-Bus API; Bluetooth: BlueZ's, via zbus.
//!
//! Every source is optional: what is missing is simply not shown.

#[cfg(not(target_os = "freebsd"))]
use std::path::PathBuf;
use std::{sync::LazyLock, time::Duration};

use iced::{
    Subscription,
    futures::{SinkExt, channel::mpsc},
};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::Command,
    sync::Notify,
};
use tracing::{debug, warn};
use zbus::{proxy::CacheProperties, zvariant::OwnedObjectPath};

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Battery {
    pub percent: u8,
    pub charging: bool,
    pub full: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Backlight {
    pub name: String,
    pub value: u32,
    pub max: u32,
}

impl Backlight {
    pub fn percent(&self) -> f32 {
        if self.max == 0 { 0.0 } else { self.value as f32 * 100.0 / self.max as f32 }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Audio {
    pub volume: u8,
    pub muted: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Connection {
    Wifi { name: String, strength: u8 },
    Wired { name: String },
    Other { name: String },
    None,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Network {
    pub connection: Connection,
    pub wifi_enabled: bool,
    /// A Wi-Fi radio exists and is not hard-blocked.
    pub wifi_available: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Bluetooth {
    pub adapter: OwnedObjectPath,
    pub powered: bool,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Status {
    pub battery: Option<Battery>,
    pub backlight: Option<Backlight>,
    pub audio: Option<Audio>,
    pub network: Option<Network>,
    pub bluetooth: Option<Bluetooth>,
}

/// Wakes the poller after a change made from the UI.
static REFRESH: LazyLock<Notify> = LazyLock::new(Notify::new);

/// Root of sysfs; overridable for tests.
#[cfg(not(target_os = "freebsd"))]
fn sysfs() -> PathBuf {
    std::env::var_os("CANDLE_SYSFS").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/sys"))
}

#[cfg(not(target_os = "freebsd"))]
fn read(path: PathBuf) -> Option<String> {
    std::fs::read_to_string(path).ok().map(|s| s.trim().to_owned())
}

#[cfg(not(target_os = "freebsd"))]
fn battery() -> Option<Battery> {
    let dir = sysfs().join("class/power_supply");
    let mut total = (0u64, 0u64);
    let mut status = None;
    for entry in std::fs::read_dir(&dir).ok()?.flatten() {
        let path = entry.path();
        if read(path.join("type")).as_deref() != Some("Battery")
            || read(path.join("scope")).as_deref() == Some("Device")
        {
            continue;
        }
        // Prefer energy/charge figures (correct for several batteries).
        let now_full = ["energy", "charge"].iter().find_map(|kind| {
            let now: u64 = read(path.join(format!("{kind}_now")))?.parse().ok()?;
            let full: u64 = read(path.join(format!("{kind}_full")))?.parse().ok()?;
            Some((now, full))
        });
        match now_full {
            Some((now, full)) => {
                total.0 += now;
                total.1 += full;
            }
            None => {
                let capacity: u64 = read(path.join("capacity"))?.parse().ok()?;
                total.0 += capacity;
                total.1 += 100;
            }
        }
        status = read(path.join("status")).or(status);
    }
    if total.1 == 0 {
        return None;
    }
    let percent = (total.0 * 100 / total.1).min(100) as u8;
    let status = status.unwrap_or_default();
    Some(Battery { percent, charging: status == "Charging", full: status == "Full" })
}

#[cfg(not(target_os = "freebsd"))]
fn backlight() -> Option<Backlight> {
    let dir = sysfs().join("class/backlight");
    let mut best: Option<Backlight> = None;
    for entry in std::fs::read_dir(&dir).ok()?.flatten() {
        let path = entry.path();
        let max: u32 = read(path.join("max_brightness"))?.parse().ok()?;
        let value: u32 = read(path.join("brightness"))?.parse().ok()?;
        let name = entry.file_name().to_string_lossy().into_owned();
        // The finest-grained device is usually the panel itself.
        if best.as_ref().is_none_or(|b| max > b.max) {
            best = Some(Backlight { name, value, max });
        }
    }
    best
}

/// The batteries together, from acpi_battery(4)'s sysctls.
#[cfg(target_os = "freebsd")]
fn battery() -> Option<Battery> {
    fn sysctl(name: &std::ffi::CStr) -> Option<i32> {
        let mut value: libc::c_int = 0;
        let mut len = size_of::<libc::c_int>();
        // SAFETY: the kernel writes at most `len` bytes into `value`.
        let ok = unsafe {
            libc::sysctlbyname(name.as_ptr(), (&raw mut value).cast(), &mut len, std::ptr::null(), 0) == 0
        };
        ok.then_some(value)
    }
    // Bits of hw.acpi.battery.state (acpiio.h).
    const DISCHARGING: i32 = 0x1;
    const CHARGING: i32 = 0x2;
    const NOT_PRESENT: i32 = 0x7;
    if sysctl(c"hw.acpi.battery.units")? < 1 {
        return None;
    }
    let state = sysctl(c"hw.acpi.battery.state")?;
    let life = sysctl(c"hw.acpi.battery.life")?;
    if state == NOT_PRESENT || life < 0 {
        return None;
    }
    let charging = state & CHARGING != 0;
    let on_power = sysctl(c"hw.acpi.acline") == Some(1);
    let full = on_power && !charging && state & DISCHARGING == 0 && life >= 100;
    Some(Battery { percent: life.min(100) as u8, charging, full })
}

/// backlight(9) devices (FreeBSD 13 and newer).
#[cfg(target_os = "freebsd")]
mod freebsd_backlight {
    use std::{fs::File, os::fd::AsRawFd, path::Path};

    pub const DIR: &str = "/dev/backlight";

    /// `struct backlight_props` (sys/backlight.h); brightness is 0-100.
    #[repr(C)]
    pub struct Props {
        pub brightness: u32,
        nlevels: u32,
        levels: [u32; 100],
    }

    // _IOWR('G', 0 and 1, struct backlight_props).
    const GET_STATUS: libc::c_ulong =
        0xc000_0000 | ((size_of::<Props>() as libc::c_ulong) << 16) | (b'G' as libc::c_ulong) << 8;
    const UPDATE_STATUS: libc::c_ulong = GET_STATUS | 1;

    fn ioctl(file: &File, request: libc::c_ulong, props: &mut Props) -> std::io::Result<()> {
        // SAFETY: both requests read and write one `struct backlight_props`.
        if unsafe { libc::ioctl(file.as_raw_fd(), request, props as *mut Props) } == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }

    pub fn get(name: &str) -> std::io::Result<Props> {
        let file = File::open(Path::new(DIR).join(name))?;
        let mut props = Props { brightness: 0, nlevels: 0, levels: [0; 100] };
        ioctl(&file, GET_STATUS, &mut props)?;
        Ok(props)
    }

    pub fn set(name: &str, percent: u32) -> std::io::Result<()> {
        let file = std::fs::OpenOptions::new().read(true).write(true).open(Path::new(DIR).join(name))?;
        let mut props = get(name)?;
        props.brightness = percent.min(100);
        ioctl(&file, UPDATE_STATUS, &mut props)
    }
}

#[cfg(target_os = "freebsd")]
fn backlight() -> Option<Backlight> {
    let mut names: Vec<String> = std::fs::read_dir(freebsd_backlight::DIR)
        .ok()?
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    // backlight0 is usually the panel; keyboards come later.
    names.sort();
    names.into_iter().find_map(|name| {
        let props = freebsd_backlight::get(&name).ok()?;
        Some(Backlight { name, value: props.brightness, max: 100 })
    })
}

async fn pactl(args: &[&str]) -> Option<String> {
    let output = Command::new("pactl").args(args).output().await.ok()?;
    output.status.success().then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

async fn audio() -> Option<Audio> {
    let volume = pactl(&["get-sink-volume", "@DEFAULT_SINK@"]).await?;
    // "Volume: front-left: 32768 /  50% / -18.06 dB,   front-right: ..."
    let volume = volume.split('/').nth(1)?.trim().trim_end_matches('%').trim().parse::<u32>().ok()?;
    let muted = pactl(&["get-sink-mute", "@DEFAULT_SINK@"]).await?.contains("yes");
    Some(Audio { volume: volume.min(255) as u8, muted })
}

async fn proxy<'a>(
    conn: &zbus::Connection,
    dest: &'a str,
    path: impl TryInto<zbus::zvariant::ObjectPath<'a>, Error = zbus::zvariant::Error>,
    iface: &'a str,
) -> zbus::Result<zbus::Proxy<'a>> {
    zbus::proxy::Builder::new(conn)
        .destination(dest)?
        .path(path)?
        .interface(iface)?
        .cache_properties(CacheProperties::No)
        .build()
        .await
}

const NM: &str = "org.freedesktop.NetworkManager";

async fn network(conn: &zbus::Connection) -> zbus::Result<Network> {
    let nm = proxy(conn, NM, "/org/freedesktop/NetworkManager", NM).await?;
    let wifi_enabled: bool = nm.get_property("WirelessEnabled").await?;
    let wifi_available: bool = nm.get_property("WirelessHardwareEnabled").await?;
    let primary: OwnedObjectPath = nm.get_property("PrimaryConnection").await?;
    if primary.as_str() == "/" {
        return Ok(Network { connection: Connection::None, wifi_enabled, wifi_available });
    }
    let active =
        proxy(conn, NM, primary.as_str(), "org.freedesktop.NetworkManager.Connection.Active").await?;
    let name: String = active.get_property("Id").await?;
    let kind: String = active.get_property("Type").await?;
    let connection = match kind.as_str() {
        "802-11-wireless" => {
            let devices: Vec<OwnedObjectPath> = active.get_property("Devices").await?;
            let mut strength = 0;
            if let Some(device) = devices.first() {
                let wireless =
                    proxy(conn, NM, device.as_str(), "org.freedesktop.NetworkManager.Device.Wireless")
                        .await?;
                let ap: OwnedObjectPath = wireless.get_property("ActiveAccessPoint").await?;
                if ap.as_str() != "/" {
                    let ap =
                        proxy(conn, NM, ap.as_str(), "org.freedesktop.NetworkManager.AccessPoint").await?;
                    strength = ap.get_property("Strength").await?;
                }
            }
            Connection::Wifi { name, strength }
        }
        "802-3-ethernet" => Connection::Wired { name },
        _ => Connection::Other { name },
    };
    Ok(Network { connection, wifi_enabled, wifi_available })
}

async fn bluetooth(conn: &zbus::Connection) -> zbus::Result<Option<Bluetooth>> {
    let manager = proxy(conn, "org.bluez", "/", "org.freedesktop.DBus.ObjectManager").await?;
    type Objects = std::collections::HashMap<
        OwnedObjectPath,
        std::collections::HashMap<String, std::collections::HashMap<String, zbus::zvariant::OwnedValue>>,
    >;
    let objects: Objects = manager.call("GetManagedObjects", &()).await?;
    let Some((path, ifaces)) = objects.into_iter().find(|(_, i)| i.contains_key("org.bluez.Adapter1")) else {
        return Ok(None);
    };
    let powered =
        ifaces["org.bluez.Adapter1"].get("Powered").and_then(|v| bool::try_from(v).ok()).unwrap_or(false);
    Ok(Some(Bluetooth { adapter: path, powered }))
}

async fn collect(system: Option<&zbus::Connection>) -> Status {
    let mut status =
        Status { battery: battery(), backlight: backlight(), audio: audio().await, ..Default::default() };
    if let Some(conn) = system {
        status.network = network(conn).await.inspect_err(|e| debug!("NetworkManager: {e}")).ok();
        status.bluetooth = bluetooth(conn).await.inspect_err(|e| debug!("BlueZ: {e}")).ok().flatten();
    }
    status
}

pub fn subscription() -> Subscription<Status> {
    Subscription::run(|| {
        iced::stream::channel(4, async |mut output: mpsc::Sender<Status>| {
            let system = zbus::Connection::system().await.inspect_err(|e| warn!("No system bus: {e}")).ok();
            // Volume changes arrive as "Event 'change' on sink #N" lines.
            let mut events = Command::new("pactl")
                .arg("subscribe")
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null())
                .kill_on_drop(true)
                .spawn()
                .ok()
                .and_then(|mut child| {
                    let stdout = child.stdout.take()?;
                    Some((child, BufReader::new(stdout).lines()))
                });
            let mut last = None;
            let mut interval = tokio::time::interval(Duration::from_secs(5));
            loop {
                let status = collect(system.as_ref()).await;
                if last.as_ref() != Some(&status) {
                    last = Some(status.clone());
                    if output.send(status).await.is_err() {
                        return;
                    }
                }
                tokio::select! {
                    _ = interval.tick() => {}
                    _ = REFRESH.notified() => {}
                    line = async {
                        match events.as_mut() {
                            Some((_, lines)) => lines.next_line().await,
                            None => std::future::pending().await,
                        }
                    } => {
                        match line {
                            Ok(Some(line)) if line.contains("sink") || line.contains("server") => {}
                            Ok(Some(_)) => continue,
                            // pactl went away (no sound server): poll only.
                            _ => events = None,
                        }
                    }
                }
            }
        })
    })
}

fn refresh_soon() {
    REFRESH.notify_one();
}

pub async fn set_volume(percent: u8) {
    let _ = pactl(&["set-sink-volume", "@DEFAULT_SINK@", &format!("{percent}%")]).await;
    if percent > 0 {
        let _ = pactl(&["set-sink-mute", "@DEFAULT_SINK@", "0"]).await;
    }
    refresh_soon();
}

pub async fn toggle_mute() {
    let _ = pactl(&["set-sink-mute", "@DEFAULT_SINK@", "toggle"]).await;
    refresh_soon();
}

/// Mute or unmute the default microphone; its new state, if there is one.
pub async fn toggle_mic() -> Option<bool> {
    pactl(&["set-source-mute", "@DEFAULT_SOURCE@", "toggle"]).await?;
    Some(pactl(&["get-source-mute", "@DEFAULT_SOURCE@"]).await?.contains("yes"))
}

#[cfg(target_os = "freebsd")]
pub async fn set_brightness(device: String, value: u32) {
    if let Err(err) = freebsd_backlight::set(&device, value) {
        warn!("Cannot set brightness: {err}");
    }
    refresh_soon();
}

#[cfg(not(target_os = "freebsd"))]
pub async fn set_brightness(device: String, value: u32) {
    let result = async {
        let conn = zbus::Connection::system().await?;
        let session = proxy(
            &conn,
            "org.freedesktop.login1",
            "/org/freedesktop/login1/session/auto",
            "org.freedesktop.login1.Session",
        )
        .await?;
        session.call::<_, _, ()>("SetBrightness", &("backlight", device.as_str(), value)).await
    }
    .await;
    if let Err(err) = result {
        warn!("Cannot set brightness: {err}");
    }
    refresh_soon();
}

pub async fn set_wifi(enabled: bool) {
    let result = async {
        let conn = zbus::Connection::system().await?;
        let nm = proxy(&conn, NM, "/org/freedesktop/NetworkManager", NM).await?;
        nm.set_property("WirelessEnabled", enabled).await.map_err(zbus::Error::from)
    }
    .await;
    if let Err(err) = result {
        warn!("Cannot switch Wi-Fi: {err}");
    }
    refresh_soon();
}

pub async fn set_bluetooth(adapter: OwnedObjectPath, powered: bool) {
    let result = async {
        let conn = zbus::Connection::system().await?;
        let adapter = proxy(&conn, "org.bluez", adapter.as_str(), "org.bluez.Adapter1").await?;
        adapter.set_property("Powered", powered).await.map_err(zbus::Error::from)
    }
    .await;
    if let Err(err) = result {
        warn!("Cannot switch Bluetooth: {err}");
    }
    refresh_soon();
}

// The sysfs readers are Linux's.
#[cfg(all(test, not(target_os = "freebsd")))]
mod tests {
    use super::*;

    #[test]
    fn reads_fake_sysfs() {
        let dir = std::env::temp_dir().join(format!("candle-sysfs-{}", std::process::id()));
        let bat = dir.join("class/power_supply/BAT0");
        let bl = dir.join("class/backlight/intel_backlight");
        std::fs::create_dir_all(&bat).unwrap();
        std::fs::create_dir_all(&bl).unwrap();
        for (file, value) in
            [("type", "Battery"), ("energy_now", "30"), ("energy_full", "40"), ("status", "Charging")]
        {
            std::fs::write(bat.join(file), value).unwrap();
        }
        std::fs::write(bl.join("max_brightness"), "1000").unwrap();
        std::fs::write(bl.join("brightness"), "250").unwrap();
        // SAFETY: tests in this module do not read the variable concurrently.
        unsafe { std::env::set_var("CANDLE_SYSFS", &dir) };
        assert_eq!(battery(), Some(Battery { percent: 75, charging: true, full: false }));
        assert_eq!(backlight().map(|b| b.percent().round() as i32), Some(25));
        unsafe { std::env::remove_var("CANDLE_SYSFS") };
        let _ = std::fs::remove_dir_all(dir);
    }
}
