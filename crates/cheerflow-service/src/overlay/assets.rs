//! Uploaded assets (`browser-source.md` §4.5): images, sounds and fonts
//! stored by content in `<datadir>/overlay/assets/<sha256>`. Settings refer
//! to them as `"asset:<sha256>"`, and custom CSS may name them by URL
//! (`/a/<sha256>`), so the ones in use are found by scanning both, without
//! understanding either. The rest are deleted once older than a grace
//! period, which covers a file uploaded by a settings page not yet saved.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use super::instances::Instances;

/// How long an unreferenced asset is kept.
pub const GRACE: Duration = Duration::from_secs(24 * 60 * 60);

/// Where assets live.
pub fn dir(datadir: &Path) -> PathBuf {
    datadir.join("overlay").join("assets")
}

/// The hashes `text` refers to, as `asset:<sha256>` or `/a/<sha256>`.
fn references(text: &str, found: &mut HashSet<String>) {
    for prefix in ["asset:", "/a/"] {
        for (at, _) in text.match_indices(prefix) {
            let rest = &text[at + prefix.len()..];
            let hash: String = rest
                .chars()
                .take_while(|c| matches!(c, '0'..='9' | 'a'..='f'))
                .collect();
            if hash.len() == 64 {
                found.insert(hash);
            }
        }
    }
}

/// Deletes assets that no instance's settings or custom CSS refers to and
/// that are older than `grace`, and leftover partial uploads as old.
/// Returns how many it deleted. Deletes nothing if any instance can't be
/// read, since its references would be missed.
pub fn collect(datadir: &Path, grace: Duration, now: SystemTime) -> anyhow::Result<usize> {
    let mut used = HashSet::new();
    for instance in Instances::new(datadir).list()? {
        references(&instance.settings.to_string(), &mut used);
        references(&instance.custom_css, &mut used);
    }
    let entries = match std::fs::read_dir(dir(datadir)) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error.into()),
    };
    let mut deleted = 0;
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let hash = name.strip_suffix(".tmp").unwrap_or(name);
        let partial = hash.len() != name.len();
        if hash.len() != 64 || !hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            // Not ours: leave it.
            continue;
        }
        if !partial && used.contains(hash) {
            continue;
        }
        let modified = entry.metadata()?.modified()?;
        if now.duration_since(modified).unwrap_or_default() < grace {
            continue;
        }
        std::fs::remove_file(entry.path())?;
        deleted += 1;
    }
    Ok(deleted)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn deletes_old_unreferenced_assets_only() {
        let datadir = std::env::temp_dir().join(format!("cheerflow-assets-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&datadir);
        let assets = dir(&datadir);
        std::fs::create_dir_all(&assets).unwrap();
        let hash = |n: u8| format!("{n:x}").repeat(64);
        for name in [
            hash(1),
            hash(2),
            hash(3),
            hash(4),
            format!("{}.tmp", hash(5)),
            "notes.txt".to_owned(),
        ] {
            std::fs::write(assets.join(name), b"x").unwrap();
        }
        let instances = Instances::new(&datadir);
        let a = instances
            .create(
                "cheerflow.alert",
                "A",
                json!({ "image": format!("asset:{}", hash(1)) }),
            )
            .unwrap();
        instances
            .set_custom_css(
                &a.id,
                &format!("body {{ background: url(/a/{}) }}", hash(2)),
            )
            .unwrap();

        // Everything is new: nothing goes.
        let now = SystemTime::now();
        assert_eq!(collect(&datadir, GRACE, now).unwrap(), 0);
        // A day later: the unreferenced asset and the partial upload go.
        let later = now + GRACE + Duration::from_secs(60);
        assert_eq!(collect(&datadir, GRACE, later).unwrap(), 3);
        let mut left: Vec<String> = std::fs::read_dir(&assets)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(left, vec![hash(1), hash(2), "notes.txt".to_owned()]);

        // An instance that can't be read stops it.
        std::fs::write(datadir.join("overlay/instances/broken.json"), b"{").unwrap();
        assert!(collect(&datadir, GRACE, later).is_err());
        std::fs::remove_dir_all(&datadir).unwrap();
    }
}
