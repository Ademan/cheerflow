//! Backup files: the ledger and the overlay's widget and asset files, in an
//! encrypted archive (`restore-proposal.md` §1, `backups-proposal.md` §2.4).
//!
//! A backup is a tar file of two entries:
//! - `cheerflow-backup.json`, the manifest, in the clear: the format
//!   version, the network, the key id, the time, the salt and the app's
//!   version. `tar -xOf <file> cheerflow-backup.json` reads it.
//! - `payload`, an inner tar of the files, encrypted with ChaCha20-Poly1305
//!   (RFC 8439) and followed by its 16-byte tag. The manifest's exact bytes
//!   are the additional data, so it can't be changed without the payload
//!   failing to authenticate.
//!
//! The key is the seed's backup key ([`crate::keys::Derived::backup`]).
//! Each file has a key of its own, `HMAC-SHA256(backup key,
//! "cheerflow-backup-v1" ‖ salt)` with a random 32-byte salt, so the nonce
//! can be fixed at zero: no key ever encrypts twice. The key id is a tagged
//! hash of the backup key, the same for every backup of one wallet, so a
//! backup for another wallet is known before anything is decrypted.
//!
//! Bark's database isn't in a backup: Bark's funds come back from the words
//! (`restore-proposal.md`).

use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::str::FromStr;

use anyhow::Context;
use bitcoin::Network;
use bitcoin::hashes::hex::{DisplayHex, FromHex};
use bitcoin::hashes::{Hash, HashEngine, Hmac, HmacEngine, sha256};
use chacha20_poly1305::{ChaCha20Poly1305, Key, Nonce};
use serde_json::json;

use crate::startup::LEDGER_FILE;

/// The manifest's name in the archive.
pub const MANIFEST: &str = "cheerflow-backup.json";
/// The encrypted inner archive's name.
pub const PAYLOAD: &str = "payload";
/// The manifest's `format`.
const FORMAT: &str = "cheerflow-backup";
/// The format version this code writes and reads.
pub const VERSION: u64 = 1;
const FILE_KEY_TAG: &[u8] = b"cheerflow-backup-v1";
const KEY_ID_TAG: &[u8] = b"cheerflow-backup-key-id";
/// A manifest is a few hundred bytes; anything much bigger isn't one.
const MAX_MANIFEST: u64 = 64 * 1024;
/// The payload is read into memory; a ledger is a few MB at most.
const MAX_PAYLOAD: u64 = 1 << 30;
const TAG_LEN: usize = 16;
/// The overlay's folders a backup holds, under `<datadir>/overlay/`.
const OVERLAY: &str = "overlay";
const OVERLAY_DIRS: [&str; 2] = ["widgets", "assets"];

/// The seed's backup key.
#[derive(Clone)]
pub struct BackupKey([u8; 32]);

impl BackupKey {
    pub fn new(key: [u8; 32]) -> BackupKey {
        BackupKey(key)
    }

    /// The key's id, in hex: `SHA-256(t ‖ t ‖ key)` with `t =
    /// SHA-256("cheerflow-backup-key-id")`, as BIP-340 tags its hashes.
    pub fn id(&self) -> String {
        let tag = sha256::Hash::hash(KEY_ID_TAG).to_byte_array();
        let mut engine = sha256::Hash::engine();
        engine.input(&tag);
        engine.input(&tag);
        engine.input(&self.0);
        sha256::Hash::from_engine(engine)
            .to_byte_array()
            .to_lower_hex_string()
    }

    /// The key for one file, from its salt.
    fn file_key(&self, salt: &[u8; 32]) -> [u8; 32] {
        let mut engine = HmacEngine::<sha256::Hash>::new(&self.0);
        engine.input(FILE_KEY_TAG);
        engine.input(salt);
        Hmac::<sha256::Hash>::from_engine(engine).to_byte_array()
    }

    fn cipher(&self, salt: &[u8; 32]) -> ChaCha20Poly1305 {
        ChaCha20Poly1305::new(Key::new(self.file_key(salt)), Nonce::new([0; 12]))
    }
}

/// What a backup says about itself, readable without the key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Manifest {
    pub version: u64,
    pub network: Network,
    /// [`BackupKey::id`] of the key it was made with.
    pub key_id: String,
    /// When it was made, in seconds since 1970.
    pub created_at: u64,
    pub salt: [u8; 32],
    /// The version of Cheerflow that made it.
    pub app_version: String,
}

impl Manifest {
    fn to_bytes(&self) -> Vec<u8> {
        json!({
            "format": FORMAT,
            "version": self.version,
            "network": self.network.to_string(),
            "key_id": self.key_id,
            "created_at": self.created_at,
            "salt": self.salt.to_lower_hex_string(),
            "cipher": "chacha20-poly1305",
            "app_version": self.app_version,
        })
        .to_string()
        .into_bytes()
    }

    fn parse(bytes: &[u8]) -> Result<Manifest, Refused> {
        let not = |why: &str| Refused::NotABackup(why.to_owned());
        let value: serde_json::Value =
            serde_json::from_slice(bytes).map_err(|_| not("its manifest isn't JSON"))?;
        if value["format"] != FORMAT {
            return Err(not("its manifest isn't Cheerflow's"));
        }
        let version = value["version"]
            .as_u64()
            .ok_or_else(|| not("its manifest has no version"))?;
        if version != VERSION {
            return Err(Refused::UnknownVersion(version));
        }
        let text = |field: &str| {
            value[field]
                .as_str()
                .ok_or_else(|| not(&format!("its manifest has no {field}")))
        };
        let network = Network::from_str(text("network")?)
            .map_err(|_| not("its manifest names no known network"))?;
        let salt =
            <[u8; 32]>::from_hex(text("salt")?).map_err(|_| not("its salt isn't 32 bytes"))?;
        if text("cipher")? != "chacha20-poly1305" {
            return Err(not("its manifest names another cipher"));
        }
        Ok(Manifest {
            version,
            network,
            key_id: text("key_id")?.to_owned(),
            created_at: value["created_at"]
                .as_u64()
                .ok_or_else(|| not("its manifest has no time"))?,
            salt,
            app_version: text("app_version")?.to_owned(),
        })
    }
}

/// Why a backup can't be used, in words for the streamer.
#[derive(Debug, PartialEq, Eq)]
pub enum Refused {
    /// Not a Cheerflow backup at all, or not one this code can read.
    NotABackup(String),
    /// A format version this code doesn't know.
    UnknownVersion(u64),
    OtherNetwork {
        backup: Network,
        ours: Network,
    },
    /// Made with another wallet's words.
    OtherWallet,
    /// Its payload fails to authenticate: changed, cut short or corrupt.
    Damaged,
    /// The file couldn't be read.
    Unreadable(String),
}

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Refused::NotABackup(why) => write!(f, "This isn't a Cheerflow backup: {why}."),
            Refused::UnknownVersion(version) => write!(
                f,
                "This backup is in a newer format (version {version}). Update Cheerflow to restore it."
            ),
            Refused::OtherNetwork { backup, ours } => {
                write!(f, "This backup is for {backup}, not {ours}.")
            }
            Refused::OtherWallet => {
                write!(
                    f,
                    "This backup is for another wallet: it wasn't made with these recovery words."
                )
            }
            Refused::Damaged => write!(
                f,
                "This backup is damaged: it has been changed or cut short."
            ),
            Refused::Unreadable(why) => write!(f, "This backup couldn't be read: {why}."),
        }
    }
}

impl std::error::Error for Refused {}

/// Writes a backup of `ledger` (a snapshot of the ledger, not the live
/// file) and the widget and asset folders under `overlay` to `out`.
///
/// It's written to `<out>.partial` and renamed into place, so a crash never
/// leaves a backup that is cut short under its real name.
pub fn write(
    out: &Path,
    key: &BackupKey,
    network: Network,
    created_at: u64,
    ledger: &Path,
    overlay: &Path,
) -> anyhow::Result<Manifest> {
    let inner = inner_archive(created_at, ledger, overlay)?;
    let manifest = Manifest {
        version: VERSION,
        network,
        key_id: key.id(),
        created_at,
        salt: cheerflow_proto::wrap::random_bytes(),
        app_version: env!("CARGO_PKG_VERSION").to_owned(),
    };
    let bytes = seal(key, &manifest, inner)?;

    let mut partial = out.as_os_str().to_owned();
    partial.push(".partial");
    let partial = PathBuf::from(partial);
    let mut file =
        File::create(&partial).with_context(|| format!("couldn't create {}", partial.display()))?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&partial, out)
        .with_context(|| format!("couldn't rename {} into place", partial.display()))?;
    Ok(manifest)
}

/// The outer archive: the manifest, then the payload, encrypted.
fn seal(key: &BackupKey, manifest: &Manifest, mut inner: Vec<u8>) -> io::Result<Vec<u8>> {
    let manifest_bytes = manifest.to_bytes();
    let tag = key
        .cipher(&manifest.salt)
        .encrypt(&mut inner, Some(&manifest_bytes));
    inner.extend_from_slice(&tag);

    let mut outer = tar::Builder::new(Vec::new());
    for (name, data) in [(MANIFEST, &manifest_bytes), (PAYLOAD, &inner)] {
        outer.append_data(
            &mut header(manifest.created_at, data.len()),
            name,
            &data[..],
        )?;
    }
    outer.into_inner()
}

/// The files a backup holds, as a tar: the ledger as `cheerflow.sqlite3`,
/// then every regular file under the overlay's folders, in sorted order.
/// Symbolic links and other special files are left out.
fn inner_archive(created_at: u64, ledger: &Path, overlay: &Path) -> anyhow::Result<Vec<u8>> {
    let mut inner = tar::Builder::new(Vec::new());
    let mut append = |name: &Path, path: &Path| -> anyhow::Result<()> {
        let data = fs::read(path).with_context(|| format!("couldn't read {}", path.display()))?;
        inner.append_data(&mut header(created_at, data.len()), name, &data[..])?;
        Ok(())
    };
    append(Path::new(LEDGER_FILE), ledger)?;
    for dir in OVERLAY_DIRS {
        let mut files = Vec::new();
        regular_files(&overlay.join(dir), &mut files)?;
        files.sort();
        for file in files {
            let relative = file.strip_prefix(overlay)?;
            append(&Path::new(OVERLAY).join(relative), &file)?;
        }
    }
    Ok(inner.into_inner()?)
}

/// Every regular file under `dir`, not following symbolic links. A missing
/// `dir` holds none.
fn regular_files(dir: &Path, into: &mut Vec<PathBuf>) -> anyhow::Result<()> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("couldn't list {}", dir.display())),
    };
    for entry in entries {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_dir() {
            regular_files(&entry.path(), into)?;
        } else if kind.is_file() {
            into.push(entry.path());
        }
    }
    Ok(())
}

fn header(mtime: u64, size: usize) -> tar::Header {
    let mut header = tar::Header::new_gnu();
    header.set_entry_type(tar::EntryType::Regular);
    header.set_size(size as u64);
    header.set_mode(0o600);
    header.set_mtime(mtime);
    header.set_uid(0);
    header.set_gid(0);
    header
}

/// Reads a backup's manifest, without the key.
pub fn read_manifest(path: &Path) -> Result<Manifest, Refused> {
    Ok(read_outer(path)?.0)
}

/// A backup that has passed every check, decrypted.
pub struct Opened {
    pub manifest: Manifest,
    inner: Vec<u8>,
}

/// Opens a backup for `network` with `key`, checking, in order, that it's a
/// backup this code can read, that it's for `network`, that `key` made it,
/// and that it authenticates. Nothing is written.
pub fn open(path: &Path, key: &BackupKey, network: Network) -> Result<Opened, Refused> {
    let (manifest, manifest_bytes, mut payload) = read_outer(path)?;
    if manifest.network != network {
        return Err(Refused::OtherNetwork {
            backup: manifest.network,
            ours: network,
        });
    }
    if manifest.key_id != key.id() {
        return Err(Refused::OtherWallet);
    }
    if payload.len() < TAG_LEN {
        return Err(Refused::Damaged);
    }
    let tag: [u8; TAG_LEN] = payload
        .split_off(payload.len() - TAG_LEN)
        .try_into()
        .map_err(|_| Refused::Damaged)?;
    key.cipher(&manifest.salt)
        .decrypt(&mut payload, tag, Some(&manifest_bytes))
        .map_err(|_| Refused::Damaged)?;
    Ok(Opened {
        manifest,
        inner: payload,
    })
}

/// The manifest, its exact bytes and the payload.
fn read_outer(path: &Path) -> Result<(Manifest, Vec<u8>, Vec<u8>), Refused> {
    let file = File::open(path).map_err(|e| Refused::Unreadable(e.to_string()))?;
    let not = |why: &str| Refused::NotABackup(why.to_owned());
    let mut archive = tar::Archive::new(file);
    let mut entries = archive.entries().map_err(|_| not("it isn't a tar file"))?;
    let mut next = |name: &str, max: u64| -> Result<Vec<u8>, Refused> {
        let mut entry = entries
            .next()
            .ok_or_else(|| not(&format!("it has no {name}")))?
            .map_err(|_| not("it isn't a tar file"))?;
        let path = entry.path().map_err(|_| not("it isn't a tar file"))?;
        if path != Path::new(name) || entry.header().entry_type() != tar::EntryType::Regular {
            return Err(not(&format!("it has no {name} where one belongs")));
        }
        let size = entry
            .header()
            .size()
            .map_err(|_| not("it isn't a tar file"))?;
        if size > max {
            return Err(not(&format!("its {name} is too big")));
        }
        let mut data = Vec::with_capacity(size as usize);
        entry
            .read_to_end(&mut data)
            .map_err(|e| Refused::Unreadable(e.to_string()))?;
        if data.len() as u64 != size {
            return Err(Refused::Damaged);
        }
        Ok(data)
    };
    let manifest_bytes = next(MANIFEST, MAX_MANIFEST)?;
    let manifest = Manifest::parse(&manifest_bytes)?;
    let payload = next(PAYLOAD, MAX_PAYLOAD)?;
    Ok((manifest, manifest_bytes, payload))
}

impl Opened {
    /// Unpacks the backup's files into `dir`: the ledger as
    /// `cheerflow.sqlite3`, the widget and asset files under `overlay/`.
    ///
    /// Only those paths are accepted, as regular files, and none may exist
    /// already. The payload is authenticated, so these checks guard against
    /// our own mistakes, not an attacker.
    pub fn unpack(&self, dir: &Path) -> anyhow::Result<()> {
        let mut archive = tar::Archive::new(&self.inner[..]);
        for entry in archive.entries()? {
            let mut entry = entry?;
            let path = entry.path()?.into_owned();
            if entry.header().entry_type() != tar::EntryType::Regular || !allowed(&path) {
                anyhow::bail!("a backup can't hold {}", path.display());
            }
            let to = dir.join(&path);
            if let Some(parent) = to.parent() {
                fs::create_dir_all(parent)?;
            }
            let mut file = File::create_new(&to)
                .with_context(|| format!("couldn't create {}", to.display()))?;
            io::copy(&mut entry, &mut file)?;
            file.sync_all()?;
        }
        Ok(())
    }
}

/// The ledger, or a file inside one of the overlay's folders, by plain
/// names only: no `..`, no root, no prefix.
fn allowed(path: &Path) -> bool {
    let mut names = Vec::new();
    for component in path.components() {
        match component {
            Component::Normal(name) => match name.to_str() {
                Some(name) => names.push(name),
                None => return false,
            },
            _ => return false,
        }
    }
    match names.as_slice() {
        [name] => *name == LEDGER_FILE,
        [overlay, dir, _, ..] => *overlay == OVERLAY && OVERLAY_DIRS.contains(dir),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> TempDir {
            let dir = std::env::temp_dir()
                .join(format!("cheerflow-backup-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            TempDir(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    const AT: u64 = 1_764_400_000;

    fn key() -> BackupKey {
        BackupKey::new([7; 32])
    }

    /// A data directory with a ledger, a widget, an asset, and a symbolic
    /// link that must be left out.
    fn datadir(temp: &TempDir) -> PathBuf {
        let data = temp.0.join("data");
        let widget = data.join("overlay/widgets/alert-box");
        fs::create_dir_all(&widget).unwrap();
        fs::write(data.join(LEDGER_FILE), b"the ledger").unwrap();
        fs::write(widget.join("index.html"), b"<p>cheer</p>").unwrap();
        fs::create_dir_all(widget.join("sounds")).unwrap();
        fs::write(widget.join("sounds/ding.ogg"), [0u8, 1, 2, 255]).unwrap();
        fs::create_dir_all(data.join("overlay/assets")).unwrap();
        fs::write(data.join("overlay/assets/logo.png"), b"png").unwrap();
        // Making one on Windows needs a privilege, so the check is Unix's.
        #[cfg(unix)]
        std::os::unix::fs::symlink("/etc/passwd", data.join("overlay/assets/link")).unwrap();
        // Not a backed-up folder.
        fs::create_dir_all(data.join("overlay/other")).unwrap();
        fs::write(data.join("overlay/other/x"), b"x").unwrap();
        data
    }

    fn backup(temp: &TempDir) -> PathBuf {
        let data = datadir(temp);
        let out = temp.0.join("backup.tar");
        write(
            &out,
            &key(),
            Network::Signet,
            AT,
            &data.join(LEDGER_FILE),
            &data.join(OVERLAY),
        )
        .unwrap();
        out
    }

    /// A backup's outer archive with `manifest` and `inner`, sealed with
    /// `key`.
    fn sealed(temp: &TempDir, key: &BackupKey, manifest: &Manifest, inner: Vec<u8>) -> PathBuf {
        let out = temp.0.join("sealed.tar");
        fs::write(&out, seal(key, manifest, inner).unwrap()).unwrap();
        out
    }

    fn files(dir: &Path) -> Vec<(String, Vec<u8>)> {
        let mut found = Vec::new();
        regular_files(dir, &mut found).unwrap();
        found.sort();
        found
            .into_iter()
            .map(|path| {
                // With `/` between names, as in the archive, on any platform.
                let names: Vec<_> = path
                    .strip_prefix(dir)
                    .unwrap()
                    .components()
                    .map(|name| name.as_os_str().to_str().unwrap())
                    .collect();
                let name = names.join("/");
                (name, fs::read(&path).unwrap())
            })
            .collect()
    }

    #[test]
    fn a_backup_restores_the_ledger_and_the_overlay_files() {
        let temp = TempDir::new("round-trip");
        let out = backup(&temp);
        assert!(!temp.0.join("backup.tar.partial").exists());

        let opened = open(&out, &key(), Network::Signet).unwrap();
        assert_eq!(opened.manifest.created_at, AT);
        assert_eq!(opened.manifest.key_id, key().id());
        let restored = temp.0.join("restored");
        fs::create_dir_all(&restored).unwrap();
        opened.unpack(&restored).unwrap();
        assert_eq!(
            files(&restored),
            [
                ("cheerflow.sqlite3".to_owned(), b"the ledger".to_vec()),
                ("overlay/assets/logo.png".to_owned(), b"png".to_vec()),
                (
                    "overlay/widgets/alert-box/index.html".to_owned(),
                    b"<p>cheer</p>".to_vec()
                ),
                (
                    "overlay/widgets/alert-box/sounds/ding.ogg".to_owned(),
                    vec![0, 1, 2, 255]
                ),
            ]
        );
    }

    #[test]
    fn the_manifest_reads_without_the_key_and_the_payload_does_not() {
        let temp = TempDir::new("manifest");
        let out = backup(&temp);
        let manifest = read_manifest(&out).unwrap();
        assert_eq!(manifest.network, Network::Signet);
        assert_eq!(manifest.version, VERSION);
        assert_eq!(manifest.app_version, env!("CARGO_PKG_VERSION"));
        // The files aren't in the clear.
        let bytes = fs::read(&out).unwrap();
        for secret in [&b"the ledger"[..], b"<p>cheer</p>"] {
            assert!(!bytes.windows(secret.len()).any(|w| w == secret));
        }
    }

    #[test]
    fn each_backup_has_its_own_salt() {
        let temp = TempDir::new("salt");
        let data = datadir(&temp);
        let make = |name: &str| {
            write(
                &temp.0.join(name),
                &key(),
                Network::Signet,
                AT,
                &data.join(LEDGER_FILE),
                &data.join(OVERLAY),
            )
            .unwrap()
        };
        let (a, b) = (make("a.tar"), make("b.tar"));
        assert_ne!(a.salt, b.salt);
        assert_eq!(a.key_id, b.key_id);
    }

    #[test]
    fn another_network_or_wallet_is_refused() {
        let temp = TempDir::new("refused");
        let out = backup(&temp);
        assert_eq!(
            open(&out, &key(), Network::Bitcoin).err(),
            Some(Refused::OtherNetwork {
                backup: Network::Signet,
                ours: Network::Bitcoin
            })
        );
        assert_eq!(
            open(&out, &BackupKey::new([8; 32]), Network::Signet).err(),
            Some(Refused::OtherWallet)
        );
    }

    #[test]
    fn a_changed_or_cut_backup_is_damaged() {
        let temp = TempDir::new("damaged");
        let out = backup(&temp);
        let good = fs::read(&out).unwrap();
        let manifest = read_manifest(&out).unwrap();

        // A byte of the payload flipped: the payload follows the manifest's
        // 512-byte data block and the payload's own header.
        let mut flipped = good.clone();
        flipped[512 + 512 + 512 + 10] ^= 1;
        fs::write(&out, &flipped).unwrap();
        assert_eq!(
            open(&out, &key(), Network::Signet).err(),
            Some(Refused::Damaged)
        );

        // The manifest changed (a later time), the payload as it was.
        fs::write(&out, &good).unwrap();
        let mut payload = open(&out, &key(), Network::Signet).unwrap().inner;
        let tag = key()
            .cipher(&manifest.salt)
            .encrypt(&mut payload, Some(&manifest.to_bytes()));
        payload.extend_from_slice(&tag);
        let later = Manifest {
            created_at: AT + 1,
            ..manifest.clone()
        };
        let mut outer = tar::Builder::new(Vec::new());
        let later_bytes = later.to_bytes();
        outer
            .append_data(
                &mut header(AT, later_bytes.len()),
                MANIFEST,
                &later_bytes[..],
            )
            .unwrap();
        outer
            .append_data(&mut header(AT, payload.len()), PAYLOAD, &payload[..])
            .unwrap();
        fs::write(&out, outer.into_inner().unwrap()).unwrap();
        assert_eq!(
            open(&out, &key(), Network::Signet).err(),
            Some(Refused::Damaged)
        );

        // Cut short.
        fs::write(&out, &good[..good.len() / 2]).unwrap();
        assert!(open(&out, &key(), Network::Signet).is_err());
    }

    #[test]
    fn not_a_backup_or_a_newer_one_is_refused() {
        let temp = TempDir::new("not");
        let out = temp.0.join("x.tar");
        fs::write(&out, b"hello").unwrap();
        assert!(matches!(read_manifest(&out), Err(Refused::NotABackup(_))));

        let mut outer = tar::Builder::new(Vec::new());
        let newer = br#"{"format":"cheerflow-backup","version":2}"#;
        outer
            .append_data(&mut header(AT, newer.len()), MANIFEST, &newer[..])
            .unwrap();
        fs::write(&out, outer.into_inner().unwrap()).unwrap();
        assert_eq!(read_manifest(&out), Err(Refused::UnknownVersion(2)));
        assert_eq!(
            Refused::UnknownVersion(2).to_string(),
            "This backup is in a newer format (version 2). Update Cheerflow to restore it."
        );
    }

    #[test]
    fn unpacking_takes_only_known_paths_and_never_overwrites() {
        let temp = TempDir::new("unpack");
        let manifest = Manifest {
            version: VERSION,
            network: Network::Signet,
            key_id: key().id(),
            created_at: AT,
            salt: [1; 32],
            app_version: "test".to_owned(),
        };
        let inner_with = |name: &str| {
            let mut inner = tar::Builder::new(Vec::new());
            let mut h = header(AT, 1);
            h.set_path(name).unwrap_or_else(|_| {
                // `set_path` refuses `..`; write the name bytes directly.
                let gnu = h.as_gnu_mut().unwrap();
                gnu.name[..name.len()].copy_from_slice(name.as_bytes());
            });
            h.set_cksum();
            inner.append(&h, &b"x"[..]).unwrap();
            inner.into_inner().unwrap()
        };
        for bad in [
            "../escape",
            "/abs",
            "notes.txt",
            "overlay/other/x",
            "overlay/widgets",
        ] {
            let out = sealed(&temp, &key(), &manifest, inner_with(bad));
            let into = temp.0.join(format!("into-{}", bad.replace('/', "_")));
            fs::create_dir_all(&into).unwrap();
            let opened = open(&out, &key(), Network::Signet).unwrap();
            assert!(opened.unpack(&into).is_err(), "{bad} refused");
        }
        assert!(!temp.0.join("escape").exists());

        let out = sealed(&temp, &key(), &manifest, inner_with(LEDGER_FILE));
        let into = temp.0.join("existing");
        fs::create_dir_all(&into).unwrap();
        fs::write(into.join(LEDGER_FILE), b"live").unwrap();
        let opened = open(&out, &key(), Network::Signet).unwrap();
        assert!(opened.unpack(&into).is_err());
        assert_eq!(fs::read(into.join(LEDGER_FILE)).unwrap(), b"live");
    }

    /// The derivations are part of the format: pinned, so a change shows.
    #[test]
    fn the_key_id_and_file_key_are_stable() {
        assert_eq!(key().id(), KEY_ID);
        assert_eq!(key().file_key(&[1; 32]).to_lower_hex_string(), FILE_KEY);
    }

    /// From Python's `hashlib` and `hmac`, not from this code.
    const KEY_ID: &str = "8ea07093d3248a3b71eb23b93af369201b219d29c9f523e2eb336cb1a0429793";
    const FILE_KEY: &str = "a97bc7ffcdeaec1c93f288216afa9bcedea69ea95500ae8c40b953d0142951ce";
}
