//! The computer's own files and services: Kanidm's settings, the computer's
//! key, nsswitch.conf, and the note for the login screen.
//!
//! Every path goes through [`Files`], so that tests can work in a folder of
//! their own.

use std::fs::{self, OpenOptions, Permissions};
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use crate::Failure;

/// Read by the login screen (candle-shell's greeter): this computer has
/// people from an organisation, who aren't in /etc/passwd until they've
/// logged in. Holds the sign-in server's name.
pub const MARKER: &str = "etc/candle/directory";
/// Where Ember Cloud is, once a join code has worked, so the next join
/// needn't ask.
pub const EMBER_CLOUD: &str = "etc/candle/ember-cloud";
pub const CONFIG: &str = "etc/kanidm/config";
pub const UNIXD: &str = "etc/kanidm/unixd";
pub const NSSWITCH: &str = "etc/nsswitch.conf";
/// The computer's key, for root only. Kanidm's client runs as a user of its
/// own that systemd makes up, so it's handed over as a systemd credential, as
/// Kanidm's own service file suggests.
pub const TOKEN: &str = "etc/kanidm/unixd-token";
pub const DROPIN: &str = "etc/systemd/system/kanidm-unixd.service.d/candle-directory.conf";

/// The computer's own group of administrators, as on any Debian computer.
pub const LOCAL_ADMIN_GROUP: &str = "sudo";

const DROPIN_TEXT: &str = "\
# Written by candle-directory join: the computer's key, which it looks
# people up on its sign-in server with. candle-directory leave takes it away.
[Service]
LoadCredential=unixd_token:/etc/kanidm/unixd-token
Environment=KANIDM_SERVICE_ACCOUNT_TOKEN_PATH=%d/unixd_token
";

/// The computer's files, under `/`, or a test's folder.
pub struct Files {
    root: PathBuf,
}

impl Files {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn path(&self, path: &str) -> PathBuf {
        self.root.join(path)
    }

    pub fn read(&self, path: &str) -> Option<String> {
        fs::read_to_string(self.path(path)).ok()
    }

    pub fn exists(&self, path: &str) -> bool {
        self.path(path).exists()
    }

    /// All at once, so that nothing ever sees half a file, and with its mode
    /// from the start, so a key is never readable by others.
    pub fn write(&self, path: &str, contents: &str, mode: u32) -> io::Result<()> {
        let path = self.path(path);
        let folder = path.parent().expect("files are in folders");
        fs::create_dir_all(folder)?;
        let temporary = folder.join(format!(
            ".{}.candle-directory",
            path.file_name().expect("files have names").to_string_lossy()
        ));
        let _ = fs::remove_file(&temporary);
        let mut file = OpenOptions::new().write(true).create_new(true).mode(mode).open(&temporary)?;
        file.set_permissions(Permissions::from_mode(mode))?;
        file.write_all(contents.as_bytes())?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temporary, &path)
    }

    pub fn remove(&self, path: &str) -> io::Result<()> {
        match fs::remove_file(self.path(path)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }

    /// Hands the key to Kanidm's client, or makes sure there isn't one.
    pub fn write_key(&self, key: Option<&str>) -> io::Result<()> {
        match key {
            Some(key) => {
                self.write(TOKEN, &format!("{key}\n"), 0o600)?;
                self.write(DROPIN, DROPIN_TEXT, 0o644)
            }
            None => {
                self.remove(TOKEN)?;
                self.remove(DROPIN)?;
                // Only if it's empty.
                let _ = fs::remove_dir(self.path(DROPIN).parent().expect("in a folder"));
                Ok(())
            }
        }
    }

    /// Puts Kanidm in front for passwd and group, or takes it out.
    pub fn change_nsswitch(&self, kanidm: bool) -> io::Result<()> {
        let path = self.path(NSSWITCH);
        let text = fs::read_to_string(&path)?;
        let changed = if kanidm { nss_add(&text) } else { nss_remove(&text) };
        if changed != text {
            let mode = fs::metadata(&path)?.permissions().mode() & 0o7777;
            self.write(NSSWITCH, &changed, mode)?;
        }
        Ok(())
    }
}

/// Kanidm's client's settings for this computer's sign-in server.
pub fn config(host: &str) -> String {
    format!("# Written by candle-directory: this computer's sign-in server.\nuri = \"https://{host}\"\n")
}

/// kanidm-unixd's own settings.
///
/// Usernames are people's short names ("alice", not alice@id.acme...), as
/// that's what they type at the login screen; Ember Cloud keeps them clear of
/// the computer's own accounts. Homes are kept by Kanidm's id for each
/// person, which never changes, with their name pointing to it.
pub fn unixd(group: &str, admin_group: &str) -> String {
    format!(
        "\
# Written by candle-directory join; candle-directory leave puts back the default.
version = '2'

default_shell = \"/bin/bash\"
home_attr = \"uuid\"
home_alias = \"name\"
use_etc_skel = true
uid_attr_map = \"name\"
gid_attr_map = \"name\"

[kanidm]
# Only these people can log in here, though everyone on the server can be looked up.
# This computer looks them up with its key, if it has one: see
# /etc/systemd/system/kanidm-unixd.service.d/candle-directory.conf.
pam_allowed_login_groups = [\"{group}\"]

# These people are administrators here, as members of the computer's own
# group. They still have to be able to log in.
[[kanidm.map_group]]
local = \"{LOCAL_ADMIN_GROUP}\"
with = \"{admin_group}\"
"
    )
}

/// What `leave` leaves: kanidm-unixd's default.
pub const UNIXD_DEFAULT: &str = "version = '2'\n";

/// The passwd or group line, split after its colon, if it is one.
fn nss_line(line: &str) -> Option<(&str, &str)> {
    let (database, sources) = line.split_once(':')?;
    matches!(database, "passwd" | "group").then_some((database, sources))
}

/// Kanidm comes first in passwd and group, before files, and systemd (if
/// there) stays last: Kanidm's own advice, as it caches the local accounts.
pub fn nss_add(text: &str) -> String {
    each_line(text, |line| match nss_line(line) {
        Some((database, sources)) if !sources.split_whitespace().any(|s| s == "kanidm") => {
            format!("{database}:{} kanidm {}", padding(database), sources.trim_start()).trim_end().to_owned()
        }
        _ => line.to_owned(),
    })
}

pub fn nss_remove(text: &str) -> String {
    each_line(text, |line| match nss_line(line) {
        Some((database, sources)) if sources.split_whitespace().any(|s| s == "kanidm") => {
            let rest: Vec<&str> = sources.split_whitespace().filter(|&s| s != "kanidm").collect();
            format!("{database}:{} {}", padding(database), rest.join(" ")).trim_end().to_owned()
        }
        _ => line.to_owned(),
    })
}

/// Lined up as Debian's own nsswitch.conf is.
fn padding(database: &str) -> String {
    " ".repeat(15usize.saturating_sub(database.len() + 1))
}

fn each_line(text: &str, change: impl Fn(&str) -> String) -> String {
    let mut out: String = text.lines().map(|l| change(l) + "\n").collect();
    if !text.ends_with('\n') {
        out.pop();
    }
    out
}

/// The files a join changes, as they were, to put back if it doesn't work,
/// rather than leave a computer that half belongs to somebody.
pub struct Backup {
    files: Vec<(&'static str, Option<Kept>)>,
}

/// A file's contents and mode.
type Kept = (Vec<u8>, u32);

pub const CHANGED_BY_JOIN: [&str; 7] = [CONFIG, UNIXD, NSSWITCH, TOKEN, DROPIN, MARKER, EMBER_CLOUD];

impl Backup {
    pub fn take(files: &Files) -> io::Result<Self> {
        let mut kept = Vec::new();
        for path in CHANGED_BY_JOIN {
            let full = files.path(path);
            let was = match fs::read(&full) {
                Ok(bytes) => Some((bytes, fs::metadata(&full)?.permissions().mode() & 0o7777)),
                Err(e) if e.kind() == io::ErrorKind::NotFound => None,
                Err(e) => return Err(e),
            };
            kept.push((path, was));
        }
        Ok(Self { files: kept })
    }

    /// As much as it can: a problem with one file doesn't stop the rest.
    pub fn restore(&self, files: &Files) {
        for (path, was) in &self.files {
            let done = match was {
                Some((bytes, mode)) => match String::from_utf8(bytes.clone()) {
                    Ok(text) => files.write(path, &text, *mode),
                    Err(_) => fs::write(files.path(path), bytes),
                },
                None => files.remove(path),
            };
            if let Err(e) = done {
                eprintln!("candle-directory: couldn't put back /{path}: {e}");
            }
        }
        if !files.exists(DROPIN) {
            let _ = fs::remove_dir(files.path(DROPIN).parent().expect("in a folder"));
        }
    }
}

/// Programs, wherever this system keeps them: pkexec and sudo give a short PATH.
pub fn find_program(name: &str) -> Option<PathBuf> {
    let path = std::env::var("PATH").unwrap_or_default();
    path.split(':')
        .filter(|d| !d.is_empty())
        .chain(["/usr/local/sbin", "/usr/local/bin", "/usr/sbin", "/usr/bin", "/sbin", "/bin"])
        .map(|dir| Path::new(dir).join(name))
        .find(|p| p.is_file())
}

/// Runs it and says what it said if it fails.
pub fn run(program: &str, args: &[&str]) -> Result<(), Failure> {
    let output = Command::new(find_program(program).unwrap_or_else(|| program.into()))
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| Failure::new(format!("couldn't run {program}: {e}")))?;
    if output.status.success() {
        return Ok(());
    }
    let said = String::from_utf8_lossy(&output.stderr);
    let said = said.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
    Err(Failure::new(format!(
        "{program} {} failed{}",
        args.join(" "),
        if said.is_empty() { String::new() } else { format!(": {said}") }
    )))
}

/// For what's worth trying, but doesn't matter if it fails.
pub fn run_quietly(program: &str, args: &[&str]) {
    let _ = Command::new(find_program(program).unwrap_or_else(|| program.into()))
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// What `kanidm-unix status` says, or None if it can't be run.
pub fn unixd_status() -> Option<String> {
    let output = Command::new(find_program("kanidm-unix")?)
        .arg("status")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    output.status.success().then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

pub fn says_online(status: &str) -> bool {
    status.lines().any(|line| {
        let line = line.trim().to_ascii_lowercase();
        line.strip_prefix("kanidm:").is_some_and(|rest| rest.trim_start().starts_with("online"))
    })
}

/// Whether kanidm-unixd can reach the sign-in server, within `limit`.
pub fn wait_until_online(limit: Duration) -> bool {
    let start = Instant::now();
    loop {
        if unixd_status().is_some_and(|s| says_online(&s)) {
            return true;
        }
        if start.elapsed() >= limit {
            return false;
        }
        thread::sleep(Duration::from_secs(2));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEBIAN: &str = "\
# /etc/nsswitch.conf
passwd:         files systemd
group:          files systemd
shadow:         files systemd
hosts:          files dns
";

    #[test]
    fn kanidm_goes_first_for_people_and_groups_and_comes_out_again() {
        let joined = nss_add(DEBIAN);
        assert_eq!(
            joined,
            "\
# /etc/nsswitch.conf
passwd:         kanidm files systemd
group:          kanidm files systemd
shadow:         files systemd
hosts:          files dns
"
        );
        assert_eq!(nss_add(&joined), joined, "only once");
        assert_eq!(nss_remove(&joined), DEBIAN);
        assert_eq!(nss_remove(DEBIAN), DEBIAN);
        assert_eq!(nss_add("passwd: files"), "passwd:         kanidm files");
        assert_eq!(
            nss_remove("passwd: kanidm [NOTFOUND=return] files"),
            "passwd:         [NOTFOUND=return] files"
        );
    }

    #[test]
    fn settings_say_who_can_log_in_and_who_is_an_administrator() {
        let settings = unixd("candle_staff", "candle_admins");
        assert!(settings.contains("pam_allowed_login_groups = [\"candle_staff\"]"));
        assert!(settings.contains("local = \"sudo\"\nwith = \"candle_admins\""));
        assert_eq!(
            config("id.acme.example.com"),
            "# Written by candle-directory: this computer's sign-in server.\nuri = \"https://id.acme.example.com\"\n"
        );
    }

    #[test]
    fn online_is_what_kanidm_unix_status_says() {
        assert!(says_online("system: online\nKanidm: online\n"));
        assert!(!says_online("system: online\nkanidm: offline\n"));
        assert!(!says_online(""));
    }

    fn folder() -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "candle-directory-test-{}-{:?}",
            std::process::id(),
            thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn keys_are_for_root_only_and_go_completely() {
        let dir = folder();
        let files = Files::new(&dir);
        files.write_key(Some("a.key")).unwrap();
        assert_eq!(files.read(TOKEN).unwrap(), "a.key\n");
        assert_eq!(fs::metadata(files.path(TOKEN)).unwrap().permissions().mode() & 0o777, 0o600);
        assert!(files.read(DROPIN).unwrap().contains("LoadCredential=unixd_token:/etc/kanidm/unixd-token"));
        files.write_key(None).unwrap();
        assert!(!files.exists(TOKEN) && !files.path(DROPIN).parent().unwrap().exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_failed_join_puts_everything_back() {
        let dir = folder();
        let files = Files::new(&dir);
        files.write(NSSWITCH, DEBIAN, 0o644).unwrap();
        files.write(UNIXD, UNIXD_DEFAULT, 0o640).unwrap();
        let backup = Backup::take(&files).unwrap();

        files.write(CONFIG, &config("id.acme.example.com"), 0o644).unwrap();
        files.write(UNIXD, &unixd("candle_staff", "candle_admins"), 0o644).unwrap();
        files.write_key(Some("a.key")).unwrap();
        files.change_nsswitch(true).unwrap();
        files.write(MARKER, "id.acme.example.com\n", 0o644).unwrap();

        backup.restore(&files);
        assert_eq!(files.read(NSSWITCH).unwrap(), DEBIAN);
        assert_eq!(files.read(UNIXD).unwrap(), UNIXD_DEFAULT);
        assert_eq!(fs::metadata(files.path(UNIXD)).unwrap().permissions().mode() & 0o777, 0o640);
        for gone in [CONFIG, TOKEN, DROPIN, MARKER, EMBER_CLOUD] {
            assert!(!files.exists(gone), "{gone}");
        }
        assert!(!files.path(DROPIN).parent().unwrap().exists());
        fs::remove_dir_all(dir).unwrap();
    }
}
