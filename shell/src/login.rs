//! The login manager: systemd's logind, or ConsoleKit2 where there is no
//! systemd (FreeBSD, and Linux distributions without it).
//!
//! ConsoleKit2's D-Bus API mirrors logind's for everything the shell uses:
//! `Reboot`, `PowerOff` and `Suspend`, sleep inhibitors, `PrepareForSleep`,
//! and the session's `Lock` signal, `SetLockedHint` and `LockedHint`. What
//! differs is how the session is found and what polkit calls it.

use zbus::{Connection, Proxy, zvariant::OwnedObjectPath};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoginManager {
    pub name: &'static str,
    bus: &'static str,
    path: &'static str,
    interface: &'static str,
    session_interface: &'static str,
}

pub const LOGIND: LoginManager = LoginManager {
    name: "logind",
    bus: "org.freedesktop.login1",
    path: "/org/freedesktop/login1",
    interface: "org.freedesktop.login1.Manager",
    session_interface: "org.freedesktop.login1.Session",
};

pub const CONSOLEKIT: LoginManager = LoginManager {
    name: "ConsoleKit2",
    bus: "org.freedesktop.ConsoleKit",
    path: "/org/freedesktop/ConsoleKit/Manager",
    interface: "org.freedesktop.ConsoleKit.Manager",
    session_interface: "org.freedesktop.ConsoleKit.Session",
};

/// The login manager on the system bus: logind if it runs, else
/// ConsoleKit2 (which D-Bus starts on first use).
pub async fn find(system: &Connection) -> zbus::Result<LoginManager> {
    let dbus = zbus::fdo::DBusProxy::new(system).await?;
    let activatable = dbus.list_activatable_names().await.unwrap_or_default();
    for manager in [LOGIND, CONSOLEKIT] {
        let name = zbus::names::BusName::try_from(manager.bus)?;
        if dbus.name_has_owner(name).await.unwrap_or(false)
            || activatable.iter().any(|n| n.as_str() == manager.bus)
        {
            return Ok(manager);
        }
    }
    Err(zbus::Error::Failure("neither logind nor ConsoleKit2 is available".into()))
}

impl LoginManager {
    pub async fn manager<'a>(&self, system: &Connection) -> zbus::Result<Proxy<'a>> {
        Proxy::new(system, self.bus, self.path, self.interface).await
    }

    /// The session this process runs in.
    pub async fn session<'a>(&self, system: &Connection) -> zbus::Result<Proxy<'a>> {
        let manager = self.manager(system).await?;
        let path: OwnedObjectPath = if *self == LOGIND {
            let id = std::env::var("XDG_SESSION_ID").unwrap_or_else(|_| "auto".into());
            manager.call("GetSession", &(id.as_str())).await?
        } else {
            manager.call("GetSessionForUnixProcess", &(std::process::id())).await?
        };
        Proxy::new(system, self.bus, path, self.session_interface).await
    }

    /// The session's id as polkit knows it: logind's `Id`, or for
    /// ConsoleKit2 the session's object path.
    pub async fn polkit_session_id(&self, system: &Connection) -> zbus::Result<String> {
        let session = self.session(system).await?;
        if *self == LOGIND { session.get_property("Id").await } else { Ok(session.path().to_string()) }
    }
}

/// Call a manager method that takes `interactive` (`Reboot`, `PowerOff`,
/// `Suspend`) on whichever login manager runs.
pub async fn power(method: &str) -> zbus::Result<()> {
    let system = Connection::system().await?;
    let manager = find(&system).await?.manager(&system).await?;
    manager.call::<_, _, ()>(method, &(false)).await
}

/// Tell the login manager whether the session is locked (`LockedHint`).
pub async fn set_locked_hint(locked: bool) -> zbus::Result<()> {
    let system = Connection::system().await?;
    let session = find(&system).await?.session(&system).await?;
    session.call::<_, _, ()>("SetLockedHint", &(locked)).await
}

/// What to run when no login manager can restart, shut down or suspend:
/// FreeBSD's own tools, which members of the `operator` group may run
/// (`shutdown` is setuid for them; `zzz` needs to write /dev/acpi, theirs too).
#[cfg(target_os = "freebsd")]
pub fn power_command(method: &str) -> Option<&'static [&'static str]> {
    match method {
        "Reboot" => Some(&["shutdown", "-r", "now"]),
        "PowerOff" => Some(&["shutdown", "-p", "now"]),
        "Suspend" => Some(&["zzz"]),
        _ => None,
    }
}

#[cfg(not(target_os = "freebsd"))]
pub fn power_command(_method: &str) -> Option<&'static [&'static str]> {
    None
}

/// [`power`], falling back to [`power_command`].
pub async fn power_or_command(method: &str) -> Result<(), String> {
    let Err(err) = power(method).await else {
        return Ok(());
    };
    let Some((program, args)) = power_command(method).and_then(|c| c.split_first()) else {
        return Err(err.to_string());
    };
    match tokio::process::Command::new(program).args(args).status().await {
        Ok(status) if status.success() => Ok(()),
        Ok(status) => Err(format!("{err}; {program}: {status}")),
        Err(run_err) => Err(format!("{err}; {program}: {run_err}")),
    }
}
