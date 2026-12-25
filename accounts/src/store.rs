//! Each person's work account, in a file of its own, encrypted.
//!
//! The files are in the service's own folder, which only it can open: not in
//! people's home folders, where any program they run could read them. Each is
//! encrypted with XChaCha20-Poly1305, with a key systemd gives the service
//! from its credential store, sealed with the computer's TPM where it has one,
//! so a copy of the disk is no use elsewhere. The person's user ID is bound in
//! too, so one person's file can't be passed off as another's.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use serde::{Deserialize, Serialize};

const MAGIC: &[u8] = b"candle-accounts 1\n";
const NONCE: usize = 24;

/// What's kept of a work account.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Stored {
    /// The sign-in server's name, "id.acme.example.com".
    pub sign_in: String,
    /// The organisation's server for calendars, contacts and mail: "https://mail.acme.example.com".
    pub server: String,
    pub username: String,
    pub name: String,
    pub email: String,
    /// What gets new access tokens. None once the sign-in server stopped taking
    /// it: then they have to sign in again.
    pub refresh_token: Option<String>,
}

pub struct Store {
    folder: PathBuf,
    cipher: XChaCha20Poly1305,
}

impl Store {
    pub fn new(folder: PathBuf, key: &[u8]) -> io::Result<Self> {
        let cipher = XChaCha20Poly1305::new_from_slice(key)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "the key isn't 32 bytes"))?;
        Ok(Self { folder, cipher })
    }

    fn path(&self, uid: u32) -> PathBuf {
        self.folder.join(uid.to_string())
    }

    fn context(uid: u32) -> Vec<u8> {
        format!("candle-accounts account of uid {uid}").into_bytes()
    }

    /// Their account, if they have one. One that can't be read (the key's
    /// changed: a new TPM, say) is forgotten, and they sign in again.
    pub fn load(&self, uid: u32) -> io::Result<Option<Stored>> {
        let bytes = match fs::read(self.path(uid)) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        match self.open(uid, &bytes) {
            Some(stored) => Ok(Some(stored)),
            None => {
                eprintln!("The work account of user {uid} couldn't be read, so it's been forgotten");
                self.remove(uid)?;
                Ok(None)
            }
        }
    }

    fn open(&self, uid: u32, bytes: &[u8]) -> Option<Stored> {
        let rest = bytes.strip_prefix(MAGIC)?;
        if rest.len() < NONCE {
            return None;
        }
        let (nonce, sealed) = rest.split_at(NONCE);
        let plain = self
            .cipher
            .decrypt(XNonce::from_slice(nonce), Payload { msg: sealed, aad: &Self::context(uid) })
            .ok()?;
        serde_json::from_slice(&plain).ok()
    }

    /// Written in full, or not at all: a new refresh token is written before
    /// it's used, as the old one may not work again.
    pub fn save(&self, uid: u32, stored: &Stored) -> io::Result<()> {
        let mut nonce = [0u8; NONCE];
        getrandom::fill(&mut nonce).map_err(|e| io::Error::other(e.to_string()))?;
        let plain = serde_json::to_vec(stored)?;
        let sealed = self
            .cipher
            .encrypt(XNonce::from_slice(&nonce), Payload { msg: &plain, aad: &Self::context(uid) })
            .map_err(|_| io::Error::other("couldn't encrypt"))?;
        let mut bytes = Vec::with_capacity(MAGIC.len() + NONCE + sealed.len());
        bytes.extend_from_slice(MAGIC);
        bytes.extend_from_slice(&nonce);
        bytes.extend_from_slice(&sealed);
        write_privately(&self.path(uid), &bytes)
    }

    pub fn remove(&self, uid: u32) -> io::Result<()> {
        match fs::remove_file(self.path(uid)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => sync_folder(&self.folder),
        }
    }
}

/// A new file only the service can read, put in place of the old one at once.
fn write_privately(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let folder = path.parent().unwrap_or(Path::new("."));
    let temporary = path.with_extension("new");
    let _ = fs::remove_file(&temporary);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
        .open(&temporary)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&temporary, path)?;
    sync_folder(folder)
}

fn sync_folder(folder: &Path) -> io::Result<()> {
    File::open(folder)?.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn folder(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("candle-accounts-test-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sam() -> Stored {
        Stored {
            sign_in: "id.acme.example.com".into(),
            server: "https://mail.acme.example.com".into(),
            username: "sam.smith".into(),
            name: "Sam Smith".into(),
            email: "sam.smith@acme.example.com".into(),
            refresh_token: Some("secret-refresh-token".into()),
        }
    }

    #[test]
    fn kept_encrypted_and_only_the_service_can_read_it() {
        let dir = folder("kept");
        let store = Store::new(dir.clone(), &[7; 32]).unwrap();
        assert_eq!(store.load(1000).unwrap(), None);
        store.save(1000, &sam()).unwrap();
        assert_eq!(store.load(1000).unwrap(), Some(sam()));
        let bytes = fs::read(dir.join("1000")).unwrap();
        assert!(!String::from_utf8_lossy(&bytes).contains("secret-refresh-token"));
        assert!(!String::from_utf8_lossy(&bytes).contains("sam.smith"));
        assert_eq!(fs::metadata(dir.join("1000")).unwrap().permissions().mode() & 0o777, 0o600);
        // A new nonce every time
        store.save(1000, &sam()).unwrap();
        assert_ne!(fs::read(dir.join("1000")).unwrap(), bytes);
        store.remove(1000).unwrap();
        assert_eq!(store.load(1000).unwrap(), None);
        store.remove(1000).unwrap();
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn not_with_another_key_or_as_another_person() {
        let dir = folder("others");
        Store::new(dir.clone(), &[7; 32]).unwrap().save(1000, &sam()).unwrap();
        // Copied to be someone else's: forgotten, not believed
        fs::copy(dir.join("1000"), dir.join("1001")).unwrap();
        let store = Store::new(dir.clone(), &[7; 32]).unwrap();
        assert_eq!(store.load(1001).unwrap(), None);
        assert!(!dir.join("1001").exists());
        // A different key, say a new TPM: forgotten
        assert_eq!(Store::new(dir.clone(), &[8; 32]).unwrap().load(1000).unwrap(), None);
        assert!(!dir.join("1000").exists());
        assert!(Store::new(dir.clone(), &[8; 31]).is_err());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_tampered_file_is_forgotten() {
        let dir = folder("tampered");
        let store = Store::new(dir.clone(), &[7; 32]).unwrap();
        store.save(1000, &sam()).unwrap();
        let mut bytes = fs::read(dir.join("1000")).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 1;
        fs::write(dir.join("1000"), bytes).unwrap();
        assert_eq!(store.load(1000).unwrap(), None);
        fs::remove_dir_all(dir).unwrap();
    }
}
