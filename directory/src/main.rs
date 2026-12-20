//! Joins this computer to an organisation's sign-in server (Kanidm), so its
//! staff can log in here with their own accounts, or takes it out again.
//!
//! ```text
//! candle-directory join [--ember-cloud ADDRESS]
//! candle-directory join --server ADDRESS [--group GROUP] [--admin-group GROUP]
//! candle-directory leave
//! candle-directory status
//! ```
//!
//! `join` asks for the computer's join code, from the Computers page of Ember
//! Cloud, such as K7Q-F3M-XP9-D2H, or reads it from the first line of
//! standard input when that isn't a terminal (as Candle Settings sends it),
//! so that it's never on a command line. Ember Cloud swaps it, once, for the
//! computer's own key to the sign-in server, a read-only Kanidm API token,
//! and says which server that is. Ember Cloud is found at `--ember-cloud`,
//! then where the last join found it (/etc/candle/ember-cloud), then where
//! this build was told (CANDLE_EMBER_CLOUD at build time); at a terminal it
//! asks if none of those say.
//!
//! `join --server` is for a sign-in server that isn't on Ember Cloud. It
//! asks for the computer's key the same way, or none for a server that lets
//! anyone look people up.
//!
//! Needs Kanidm's client (kanidm-unixd, from Kanidm's own packages, which the
//! Candle ISO has). Its packages set up PAM themselves; this writes its
//! settings, puts it in front of /etc/passwd and /etc/group (as Kanidm
//! asks), and tells the login screen to offer "Other user". People in the
//! admin group are administrators here too: Kanidm adds them to this
//! computer's sudo group, which is what sudo, the "an administrator needs to
//! allow this" prompts and Candle Settings all go by.
//!
//! Progress goes to standard output and what went wrong to standard error,
//! last, which is what Candle Settings shows.

/// To standard output, as println! does, but carrying on if nobody's reading
/// it any more (`candle-directory status | head -1`) rather than panicking.
macro_rules! say {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stdout(), $($arg)*);
    }};
}

mod code;
mod net;
mod system;

use std::fmt;
use std::process::ExitCode;
use std::time::Duration;

use system::{Backup, Files};

/// Who can log in, unless --group says otherwise. Ember Cloud puts everyone
/// its staff page adds in this group.
const DEFAULT_GROUP: &str = "candle_staff";
/// Who's an administrator, unless --admin-group says otherwise: those its
/// staff page makes admins. Harmless if the server hasn't got the group.
const DEFAULT_ADMIN_GROUP: &str = "candle_admins";

/// Where Ember Cloud is, if this build was told.
const BUILT_IN_EMBER_CLOUD: Option<&str> = option_env!("CANDLE_EMBER_CLOUD");

const USAGE: &str = "\
usage: candle-directory join [--ember-cloud ADDRESS]
       candle-directory join --server ADDRESS [--group GROUP] [--admin-group GROUP]
       candle-directory leave
       candle-directory status";

/// Something that stopped it, said to whoever ran it.
#[derive(Debug)]
pub struct Failure {
    message: String,
    usage: bool,
}

impl Failure {
    pub fn new(message: impl Into<String>) -> Self {
        Self { message: message.into(), usage: false }
    }

    fn usage() -> Self {
        Self { message: USAGE.to_owned(), usage: true }
    }

    pub fn cancelled() -> Self {
        Self::new("stopped: nothing was changed")
    }

    fn with(mut self, more: &str) -> Self {
        self.message = format!("{} {more}", self.message);
        self
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl From<std::io::Error> for Failure {
    fn from(e: std::io::Error) -> Self {
        Self::new(e.to_string())
    }
}

#[derive(Debug, PartialEq)]
enum Action {
    /// With a join code, from Ember Cloud.
    Join {
        ember_cloud: Option<String>,
    },
    /// With a sign-in server's address, and maybe a key.
    JoinServer {
        server: String,
        group: String,
        admin_group: String,
    },
    Leave,
    Status,
}

fn parse(args: &[String]) -> Result<Action, Failure> {
    let mut args = args.iter().map(String::as_str);
    let action = match args.next() {
        Some("join") => {
            let (mut ember_cloud, mut server, mut group, mut admin_group) = (None, None, None, None);
            while let Some(arg) = args.next() {
                let mut value = || args.next().map(str::to_owned).ok_or_else(Failure::usage);
                match arg {
                    "--ember-cloud" => ember_cloud = Some(value()?),
                    "--server" => server = Some(value()?),
                    "--group" => group = Some(value()?),
                    "--admin-group" => admin_group = Some(value()?),
                    // As it used to be: the sign-in server's address on its own.
                    address if !address.starts_with('-') && server.is_none() => {
                        server = Some(address.to_owned())
                    }
                    _ => return Err(Failure::usage()),
                }
            }
            match server {
                Some(server) if ember_cloud.is_none() => Action::JoinServer {
                    server,
                    group: group.unwrap_or_else(|| DEFAULT_GROUP.to_owned()),
                    admin_group: admin_group.unwrap_or_else(|| DEFAULT_ADMIN_GROUP.to_owned()),
                },
                // Ember Cloud says which groups.
                None if group.is_none() && admin_group.is_none() => Action::Join { ember_cloud },
                _ => return Err(Failure::usage()),
            }
        }
        Some("leave") => Action::Leave,
        Some("status") => Action::Status,
        _ => return Err(Failure::usage()),
    };
    match args.next() {
        None => Ok(action),
        Some(_) => Err(Failure::usage()),
    }
}

fn main() -> ExitCode {
    // Whatever started it: what it writes is root's, and only root's to change.
    rustix::process::umask(rustix::fs::Mode::from_raw_mode(0o022));
    let args: Vec<String> = std::env::args().skip(1).collect();
    let files = Files::new("/");
    let result = parse(&args).and_then(|action| match action {
        Action::Join { ember_cloud } => join_with_code(&files, ember_cloud),
        Action::JoinServer { server, group, admin_group } => {
            join_server(&files, &server, &group, &admin_group)
        }
        Action::Leave => leave(&files),
        Action::Status => {
            status(&files);
            Ok(())
        }
    });
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(failure) if failure.usage => {
            eprintln!("{failure}");
            ExitCode::from(2)
        }
        Err(failure) => {
            eprintln!("candle-directory: {failure}");
            ExitCode::FAILURE
        }
    }
}

fn need_root(what: &str) -> Result<(), Failure> {
    if rustix::process::geteuid().is_root() {
        Ok(())
    } else {
        Err(Failure::new(format!("run this as root (sudo candle-directory {what})")))
    }
}

fn need_kanidm() -> Result<(), Failure> {
    if system::find_program("kanidm_unixd").is_some() && system::find_program("kanidm-unix").is_some() {
        Ok(())
    } else {
        Err(Failure::new(
            "Kanidm's client isn't installed (apt install kanidm-unixd, from Kanidm's packages)",
        ))
    }
}

fn check_groups(group: &str, admin_group: &str) -> Result<(), Failure> {
    for name in [group, admin_group] {
        if !net::valid_group(name) {
            return Err(Failure::new(format!("\"{name}\" isn't a group name")));
        }
    }
    if group == admin_group {
        return Err(Failure::new(
            "the admin group can't be the same as the group who can log in, or everyone would be an administrator",
        ));
    }
    Ok(())
}

/// Where to find Ember Cloud, from what was asked, then what's known.
fn ember_cloud_address(files: &Files, given: Option<String>) -> Result<String, Failure> {
    let known = given
        .or_else(|| files.read(system::EMBER_CLOUD).map(|s| s.trim().to_owned()).filter(|s| !s.is_empty()))
        .or_else(|| BUILT_IN_EMBER_CLOUD.map(str::to_owned));
    match known {
        Some(address) => net::ember_cloud(&address),
        None if code::at_terminal() => {
            net::ember_cloud(&code::ask("Ember Cloud's address (it's on the page with the join code): ")?)
        }
        None => Err(Failure::new(
            "this computer doesn't know where Ember Cloud is: give its address with --ember-cloud",
        )),
    }
}

fn join_with_code(files: &Files, ember_cloud: Option<String>) -> Result<(), Failure> {
    need_root("join")?;
    need_kanidm()?;
    let ember_cloud = ember_cloud_address(files, ember_cloud)?;
    let code = code::read_code()?;
    let http = net::agent();

    say!("Asking Ember Cloud for this computer's key");
    let joined = net::redeem(&http, &ember_cloud, &code)?;
    let name = net::sanitise(&joined.name);
    // The code is used up now. If what follows fails, the computer is on
    // Ember Cloud's list, but can't use its key.
    let used = format!(
        "The join code has been used: remove {name} on the Computers page of Ember Cloud, then add it again for a new one."
    );
    check_groups(&joined.group, &joined.admin_group).map_err(|f| f.with(&used))?;
    net::check_server(&http, &joined.server, &joined.group, Some(&joined.token))
        .map_err(|f| f.with(&used))?;
    join(files, &joined.server, &joined.group, &joined.admin_group, Some(&joined.token), Some(&ember_cloud))
        .map_err(|f| f.with(&used))?;

    let whose =
        joined.organisation.as_deref().map(|o| format!(" for {}", net::sanitise(o))).unwrap_or_default();
    say!("This computer is {name}{whose}.");
    Ok(())
}

fn join_server(files: &Files, server: &str, group: &str, admin_group: &str) -> Result<(), Failure> {
    let host = net::host_of(server)?;
    check_groups(group, admin_group)?;
    need_root("join --server")?;
    need_kanidm()?;
    let key = code::read_secret(
        "The computer's key for this sign-in server (leave it empty if the server lets anyone look people up): ",
    )?;
    let key = match key.as_str() {
        "" => None,
        key if net::valid_key(key) => Some(key),
        _ => return Err(Failure::new("that isn't a key: copy it again")),
    };
    net::check_server(&net::agent(), &host, group, key)?;
    join(files, &host, group, admin_group, key, None)
}

/// Joins, or puts everything back as it was.
fn join(
    files: &Files,
    host: &str,
    group: &str,
    admin_group: &str,
    key: Option<&str>,
    ember_cloud: Option<&str>,
) -> Result<(), Failure> {
    let backup = Backup::take(files)?;
    match change(files, host, group, admin_group, key, ember_cloud) {
        Ok(()) => {
            say!(
                "Joined {host}. People in its {group} group can now log in here with their UNIX password, and those also in {admin_group} are administrators."
            );
            Ok(())
        }
        Err(failure) => {
            // Not on standard error: the last thing there is what went wrong.
            say!("Putting the settings back as they were");
            backup.restore(files);
            system::run_quietly("systemctl", &["daemon-reload"]);
            system::run_quietly("systemctl", &["restart", "kanidm-unixd.service"]);
            Err(failure)
        }
    }
}

fn change(
    files: &Files,
    host: &str,
    group: &str,
    admin_group: &str,
    key: Option<&str>,
    ember_cloud: Option<&str>,
) -> Result<(), Failure> {
    say!("Joining {host}");
    files.write(system::CONFIG, &system::config(host), 0o644)?;
    files.write(system::UNIXD, &system::unixd(group, admin_group), 0o644)?;
    files.write_key(key)?;
    system::run("systemctl", &["daemon-reload"])?;
    files.change_nsswitch(true)?;
    // In case it was turned off; Kanidm's packages turn it on.
    system::run_quietly("pam-auth-update", &["--enable", "kanidm"]);
    system::run_quietly("systemctl", &["enable", "kanidm-unixd.service", "kanidm-unixd-tasks.service"]);
    system::run("systemctl", &["restart", "kanidm-unixd.service"])?;
    // Forget anyone it remembers from a server it was joined to before.
    system::run_quietly("kanidm-unix", &["cache-clear", "--really"]);

    if !system::wait_until_online(Duration::from_secs(30)) {
        if let Some(status) = system::unixd_status() {
            eprint!("{status}");
        }
        return Err(Failure::new(format!(
            "can't reach https://{host}. Check the address and that this computer is online."
        )));
    }
    files.write(system::MARKER, &format!("{host}\n"), 0o644)?;
    if let Some(ember_cloud) = ember_cloud {
        files.write(system::EMBER_CLOUD, &format!("{ember_cloud}\n"), 0o644)?;
    }
    Ok(())
}

fn leave(files: &Files) -> Result<(), Failure> {
    need_root("leave")?;
    need_kanidm()?;
    let host = files.read(system::MARKER).map(|h| h.trim().to_owned());
    say!("Leaving {}", host.as_deref().unwrap_or("the sign-in server"));
    files.change_nsswitch(false)?;
    files.write(system::UNIXD, system::UNIXD_DEFAULT, 0o644)?;
    files.write(system::CONFIG, "", 0o644)?;
    files.remove(system::MARKER)?;
    files.write_key(None)?;
    system::run("systemctl", &["daemon-reload"])?;
    system::run("systemctl", &["restart", "kanidm-unixd.service"])?;
    // Nobody from there can log in from what this computer remembers, even offline.
    system::run_quietly("kanidm-unix", &["cache-clear", "--really"]);
    say!("Done. Their home folders are still in /home; delete them if they aren't wanted.");
    Ok(())
}

fn status(files: &Files) {
    match files.read(system::MARKER) {
        Some(host) => say!(
            "Joined: {}, {}",
            host.trim(),
            if files.exists(system::TOKEN) { "with the computer's own key" } else { "without a key" }
        ),
        None => say!("Not joined to a sign-in server"),
    }
    if let Some(ember_cloud) = files.read(system::EMBER_CLOUD) {
        say!("Ember Cloud: {}", ember_cloud.trim());
    }
    match system::unixd_status() {
        Some(status) => {
            use std::io::Write as _;
            let _ = write!(std::io::stdout(), "{status}");
        }
        None if system::find_program("kanidm-unix").is_none() => say!("Kanidm's client isn't installed"),
        None => say!("Kanidm's client isn't running"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(args: &str) -> Result<Action, Failure> {
        parse(&args.split_whitespace().map(str::to_owned).collect::<Vec<_>>())
    }

    #[test]
    fn joining_with_a_code_or_an_address() {
        assert_eq!(parsed("join").unwrap(), Action::Join { ember_cloud: None });
        assert_eq!(
            parsed("join --ember-cloud https://embercloud.example.com").unwrap(),
            Action::Join { ember_cloud: Some("https://embercloud.example.com".into()) }
        );
        let server = |server: &str, group: &str, admin_group: &str| Action::JoinServer {
            server: server.into(),
            group: group.into(),
            admin_group: admin_group.into(),
        };
        assert_eq!(
            parsed("join --server id.acme.com").unwrap(),
            server("id.acme.com", "candle_staff", "candle_admins")
        );
        // As Candle Settings used to ask.
        assert_eq!(
            parsed("join id.acme.com").unwrap(),
            server("id.acme.com", "candle_staff", "candle_admins")
        );
        assert_eq!(
            parsed("join id.acme.com --group staff --admin-group admins").unwrap(),
            server("id.acme.com", "staff", "admins")
        );
        for bad in [
            "",
            "join --group staff",
            "join --ember-cloud",
            "join --ember-cloud x --server y",
            "join a b",
            "join --server",
            "leave now",
            "status --all",
            "frobnicate",
        ] {
            assert!(parsed(bad).is_err_and(|f| f.usage), "{bad:?}");
        }
        assert_eq!(parsed("leave").unwrap(), Action::Leave);
        assert_eq!(parsed("status").unwrap(), Action::Status);
    }

    #[test]
    fn groups_must_be_names_and_different() {
        assert!(check_groups("candle_staff", "candle_admins").is_ok());
        assert!(check_groups("candle_staff", "candle_staff").is_err());
        assert!(check_groups("Staff", "candle_admins").is_err());
        assert!(check_groups("candle_staff", "\"x\"").is_err());
    }
}
