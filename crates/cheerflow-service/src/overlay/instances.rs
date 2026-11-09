//! Widget instances (`browser-source.md` §3.2, §4.4): a widget type, a
//! name, a token for its OBS URL, and its settings, one JSON file each in
//! `<datadir>/overlay/instances/`. Configuration, not ledger state: read
//! afresh when needed, so instances added while the service runs work at
//! once.

use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use bitcoin::hashes::hex::DisplayHex;
use serde_json::{Value, json};

/// The most a settings object may take, serialized.
pub const MAX_SETTINGS: usize = 256 * 1024;

/// An instance as stored.
#[derive(Debug, Clone, PartialEq)]
pub struct Instance {
    /// Short, random and URL-safe.
    pub id: String,
    pub name: String,
    /// The widget type's id, e.g. `cheerflow.alert`.
    pub widget: String,
    /// The secret in its OBS URL.
    pub token: String,
    /// The widget's settings, opaque to the server.
    pub settings: Value,
    /// Bumped on every save.
    pub revision: u64,
    /// CSS the shell passes to the widget, for streamers' own tweaks
    /// (`browser-source.md` §8.3).
    pub custom_css: String,
}

/// Why saving settings failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SaveError {
    /// Another window saved since `revision` was read.
    Conflict {
        revision: u64,
    },
    Invalid(String),
}

/// The instances under one data directory.
#[derive(Debug, Clone)]
pub struct Instances {
    dir: PathBuf,
}

impl Instances {
    pub fn new(datadir: &Path) -> Instances {
        Instances {
            dir: datadir.join("overlay").join("instances"),
        }
    }

    pub fn list(&self) -> anyhow::Result<Vec<Instance>> {
        let entries = match std::fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error.into()),
        };
        let mut instances = Vec::new();
        for entry in entries {
            let path = entry?.path();
            if path.extension().is_some_and(|ext| ext == "json") {
                instances.push(read(&path)?);
            }
        }
        instances.sort_by(|a, b| a.name.cmp(&b.name).then(a.id.cmp(&b.id)));
        Ok(instances)
    }

    /// The instance `id`, if there is one.
    pub fn get(&self, id: &str) -> anyhow::Result<Option<Instance>> {
        if !valid_id(id) {
            return Ok(None);
        }
        let path = self.path(id);
        if !path.exists() {
            return Ok(None);
        }
        read(&path).map(Some)
    }

    /// Creates an instance of `widget` named `name`, with `settings` to
    /// start from.
    pub fn create(&self, widget: &str, name: &str, settings: Value) -> anyhow::Result<Instance> {
        let instance = Instance {
            id: random(6),
            name: name.to_owned(),
            widget: widget.to_owned(),
            token: random(16),
            settings,
            revision: 0,
            custom_css: String::new(),
        };
        self.write(&instance)?;
        Ok(instance)
    }

    /// Replaces `id`'s settings, if `revision` is still current.
    pub fn save_settings(
        &self,
        id: &str,
        settings: Value,
        revision: u64,
    ) -> anyhow::Result<Result<Instance, SaveError>> {
        let Some(mut instance) = self.get(id)? else {
            bail!("no instance {id}");
        };
        if instance.revision != revision {
            return Ok(Err(SaveError::Conflict {
                revision: instance.revision,
            }));
        }
        if !settings.is_object() {
            return Ok(Err(SaveError::Invalid(
                "settings must be a JSON object".into(),
            )));
        }
        if settings.to_string().len() > MAX_SETTINGS {
            return Ok(Err(SaveError::Invalid("settings are too large".into())));
        }
        instance.settings = settings;
        instance.revision += 1;
        self.write(&instance)?;
        Ok(Ok(instance))
    }

    /// Gives `id` a new token: its old URL stops working.
    pub fn rotate(&self, id: &str) -> anyhow::Result<Instance> {
        let mut instance = self.get(id)?.with_context(|| format!("no instance {id}"))?;
        instance.token = random(16);
        self.write(&instance)?;
        Ok(instance)
    }

    pub fn set_custom_css(&self, id: &str, css: &str) -> anyhow::Result<Instance> {
        let mut instance = self.get(id)?.with_context(|| format!("no instance {id}"))?;
        instance.custom_css = css.to_owned();
        self.write(&instance)?;
        Ok(instance)
    }

    pub fn remove(&self, id: &str) -> anyhow::Result<()> {
        anyhow::ensure!(valid_id(id), "no instance {id}");
        std::fs::remove_file(self.path(id)).with_context(|| format!("no instance {id}"))
    }

    fn path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.json"))
    }

    /// Writes atomically: to a temporary file, then renamed over.
    fn write(&self, instance: &Instance) -> anyhow::Result<()> {
        std::fs::create_dir_all(&self.dir)?;
        let path = self.path(&instance.id);
        let temporary = path.with_extension("json.tmp");
        let text = json!({
            "id": instance.id,
            "name": instance.name,
            "widget": instance.widget,
            "token": instance.token,
            "settings": instance.settings,
            "revision": instance.revision,
            "custom_css": instance.custom_css,
        });
        std::fs::write(&temporary, serde_json::to_vec_pretty(&text)?)?;
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o600))?;
        }
        std::fs::rename(&temporary, &path)?;
        Ok(())
    }
}

fn read(path: &Path) -> anyhow::Result<Instance> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("reading the instance {}", path.display()))?;
    let value: Value =
        serde_json::from_str(&text).with_context(|| format!("the instance {}", path.display()))?;
    let string = |name: &str| -> anyhow::Result<String> {
        Ok(value[name]
            .as_str()
            .with_context(|| format!("{}: no {name}", path.display()))?
            .to_owned())
    };
    let instance = Instance {
        id: string("id")?,
        name: string("name")?,
        widget: string("widget")?,
        token: string("token")?,
        settings: value["settings"].clone(),
        revision: value["revision"].as_u64().unwrap_or(0),
        custom_css: value["custom_css"].as_str().unwrap_or("").to_owned(),
    };
    anyhow::ensure!(valid_id(&instance.id), "{}: a bad id", path.display());
    Ok(instance)
}

/// Ids are what [`random`] makes: lower-case hex.
fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

/// `bytes` (at most 32) random bytes, in hex, from the OS's generator
/// (through a fresh secret key).
pub fn random(bytes: usize) -> String {
    let secret = nostr::key::Keys::generate().secret_key().to_secret_bytes();
    secret[..bytes.min(32)].to_lower_hex_string()
}

/// Compares secrets without leaking, through timing, how much matched.
pub fn same_secret(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0u8, |acc, (x, y)| acc | (x ^ y))
            == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("cheerflow-instances-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn creates_lists_saves_and_removes() {
        let dir = temp("crud");
        let instances = Instances::new(&dir);
        assert!(instances.list().unwrap().is_empty());
        let made = instances
            .create("cheerflow.alert", "Big alerts", json!({ "duration": 8 }))
            .unwrap();
        assert_eq!(made.token.len(), 32);
        assert_eq!(instances.get(&made.id).unwrap().unwrap(), made);
        assert_eq!(instances.list().unwrap(), std::slice::from_ref(&made));

        let saved = instances
            .save_settings(&made.id, json!({ "duration": 5 }), 0)
            .unwrap()
            .unwrap();
        assert_eq!(saved.revision, 1);
        assert_eq!(
            instances
                .save_settings(&made.id, json!({ "duration": 6 }), 0)
                .unwrap(),
            Err(SaveError::Conflict { revision: 1 })
        );
        assert!(matches!(
            instances.save_settings(&made.id, json!([1]), 1).unwrap(),
            Err(SaveError::Invalid(_))
        ));

        let rotated = instances.rotate(&made.id).unwrap();
        assert_ne!(rotated.token, made.token);
        instances.remove(&made.id).unwrap();
        assert_eq!(instances.get(&made.id).unwrap(), None);
        // Not a path.
        assert_eq!(instances.get("../x").unwrap(), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn secrets_compare_exactly() {
        assert!(same_secret("abc", "abc"));
        assert!(!same_secret("abc", "abd"));
        assert!(!same_secret("abc", "ab"));
    }
}
