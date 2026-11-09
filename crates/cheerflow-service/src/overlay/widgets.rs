//! The widget types the overlay serves (`browser-source.md` §3.1, §3.3):
//! the built-ins (alert box, recent cheers, leaderboard, goal), compiled
//! into the binary; widgets the streamer installed from a folder (§3.4), in
//! `<datadir>/overlay/widgets/<id>/`; and the shared library files.

use std::borrow::Cow;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, bail};
use serde_json::Value;

/// A file served as-is.
#[derive(Debug, Clone, Copy)]
pub struct File {
    pub path: &'static str,
    pub bytes: &'static [u8],
}

macro_rules! files {
    ($base:literal: $($path:literal),* $(,)?) => {
        &[$(File {
            path: $path,
            bytes: include_bytes!(concat!("web/", $base, "/", $path)),
        }),*]
    };
}

/// The library files every page may load, under `/lib/`.
pub const LIBRARY: &[File] = files!("lib": "shell.js", "cheerflow-widget.js", "cheerflow-form.js");

/// A built-in widget type: its id and files, `widget.json` among them.
pub struct Builtin {
    pub id: &'static str,
    pub files: &'static [File],
}

pub const BUILTINS: &[Builtin] = &[
    Builtin {
        id: "cheerflow.alert",
        files: files!("widgets/cheerflow.alert":
            "widget.json", "overlay.html", "overlay.css", "overlay.js",
            "settings.html", "settings.css", "settings.js",
        ),
    },
    Builtin {
        id: "cheerflow.recent",
        files: files!("widgets/cheerflow.recent":
            "widget.json", "overlay.html", "overlay.css", "overlay.js",
            "settings.html", "settings.css", "settings.js",
        ),
    },
    Builtin {
        id: "cheerflow.leaderboard",
        files: files!("widgets/cheerflow.leaderboard":
            "widget.json", "overlay.html", "overlay.css", "overlay.js",
            "settings.html", "settings.css", "settings.js",
        ),
    },
    Builtin {
        id: "cheerflow.goal",
        files: files!("widgets/cheerflow.goal":
            "widget.json", "overlay.html", "overlay.css", "overlay.js",
            "settings.html", "settings.css", "settings.js",
        ),
    },
];

/// A widget type's manifest, as far as the server reads it.
#[derive(Debug, Clone, PartialEq)]
pub struct Manifest {
    pub id: String,
    pub name: String,
    pub version: String,
    pub overlay: String,
    pub settings_page: Option<String>,
    pub feeds: Vec<String>,
    pub size: Option<(u32, u32)>,
    /// Seconds before the server stops waiting for an alert to end.
    pub alert_timeout: u64,
    /// The settings a new instance starts with.
    pub defaults: Value,
    /// Origins the widget may load images, sounds and fonts from
    /// (`browser-source.md` §8.3), e.g. `https://media.example.com`.
    pub remote_origins: Vec<String>,
}

impl Manifest {
    pub fn parse(text: &[u8]) -> anyhow::Result<Manifest> {
        let value: Value = serde_json::from_slice(text).context("a widget.json")?;
        let string = |name: &str| -> anyhow::Result<String> {
            Ok(value[name]
                .as_str()
                .with_context(|| format!("widget.json: no {name}"))?
                .to_owned())
        };
        let size = value["size"].as_array().and_then(|size| {
            Some((
                size.first()?.as_u64()? as u32,
                size.get(1)?.as_u64()? as u32,
            ))
        });
        Ok(Manifest {
            id: string("id")?,
            name: string("name")?,
            version: string("version")?,
            overlay: string("overlay")?,
            settings_page: value["settings_page"].as_str().map(str::to_owned),
            feeds: value["feeds"]
                .as_array()
                .map(|feeds| {
                    feeds
                        .iter()
                        .filter_map(|feed| feed.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default(),
            size,
            alert_timeout: value["alert_timeout"].as_u64().unwrap_or(60).clamp(1, 600),
            defaults: match &value["defaults"] {
                Value::Object(_) => value["defaults"].clone(),
                _ => Value::Object(Default::default()),
            },
            remote_origins: value["remote_origins"]
                .as_array()
                .map(|origins| {
                    origins
                        .iter()
                        .filter_map(|origin| origin.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default(),
        })
    }

    /// Checks what an installed widget may not get wrong: its id, its pages'
    /// paths, and its remote origins, which go into a CSP.
    fn check(&self) -> anyhow::Result<()> {
        let valid_id = !self.id.is_empty()
            && self.id.len() <= 64
            && self
                .id
                .bytes()
                .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'.' | b'-' | b'_'))
            && !self.id.starts_with('.');
        if !valid_id {
            bail!("widget id {:?}: use a-z, 0-9, '.', '-' and '_'", self.id);
        }
        if self.id.starts_with("cheerflow.") {
            bail!("widget ids starting with \"cheerflow.\" are reserved for the built-ins");
        }
        for page in std::iter::once(&self.overlay).chain(&self.settings_page) {
            relative(page).with_context(|| format!("page {page:?}"))?;
        }
        for origin in &self.remote_origins {
            valid_origin(origin)?;
        }
        Ok(())
    }

    /// Whether the widget gets `feed` (`alerts`, `cheers`, `status`).
    pub fn has_feed(&self, feed: &str) -> bool {
        self.feeds.iter().any(|f| f == feed)
    }
}

/// The widget type `id`, if built in.
pub fn builtin(id: &str) -> Option<&'static Builtin> {
    BUILTINS.iter().find(|widget| widget.id == id)
}

/// The manifest of the widget type `id`.
pub fn manifest(id: &str) -> anyhow::Result<Option<Manifest>> {
    let Some(widget) = builtin(id) else {
        return Ok(None);
    };
    let file = widget
        .files
        .iter()
        .find(|file| file.path == "widget.json")
        .context("a widget without widget.json")?;
    Manifest::parse(file.bytes).map(Some)
}

/// The file at `path` of widget type `id`.
pub fn file(id: &str, path: &str) -> Option<&'static File> {
    builtin(id)?.files.iter().find(|file| file.path == path)
}

/// A widget file to serve, with the remote origins its CSP allows.
pub struct Served {
    pub path: String,
    pub bytes: Cow<'static, [u8]>,
    pub remote_origins: Vec<String>,
}

/// Every widget type: the built-ins, then those installed under a data
/// directory.
#[derive(Debug, Clone)]
pub struct Registry {
    dir: PathBuf,
}

impl Registry {
    pub fn new(datadir: &Path) -> Registry {
        Registry {
            dir: datadir.join("overlay").join("widgets"),
        }
    }

    /// The manifest of widget type `id`.
    pub fn manifest(&self, id: &str) -> anyhow::Result<Option<Manifest>> {
        if let Some(manifest) = manifest(id)? {
            return Ok(Some(manifest));
        }
        let Some(dir) = self.installed_dir(id) else {
            return Ok(None);
        };
        let path = dir.join("widget.json");
        if !path.exists() {
            return Ok(None);
        }
        let manifest = Manifest::parse(&std::fs::read(&path)?)
            .with_context(|| format!("{}", path.display()))?;
        anyhow::ensure!(
            manifest.id == id,
            "{}: the id doesn't match its folder",
            path.display()
        );
        Ok(Some(manifest))
    }

    /// Every widget type's manifest, built-ins first.
    pub fn list(&self) -> anyhow::Result<Vec<Manifest>> {
        let mut manifests = Vec::new();
        for widget in BUILTINS {
            manifests.extend(manifest(widget.id)?);
        }
        if let Ok(entries) = std::fs::read_dir(&self.dir) {
            let mut installed = Vec::new();
            for entry in entries {
                let name = entry?.file_name();
                if let Some(manifest) = name
                    .to_str()
                    .and_then(|id| self.manifest(id).ok().flatten())
                {
                    installed.push(manifest);
                }
            }
            installed.sort_by(|a, b| a.id.cmp(&b.id));
            manifests.extend(installed);
        }
        Ok(manifests)
    }

    /// The file at `path` of widget type `id`.
    pub fn file(&self, id: &str, path: &str) -> Option<Served> {
        if let Some(file) = file(id, path) {
            return Some(Served {
                path: file.path.to_owned(),
                bytes: Cow::Borrowed(file.bytes),
                remote_origins: Vec::new(),
            });
        }
        let manifest = self.manifest(id).ok()??;
        let relative = relative(path).ok()?;
        let bytes = std::fs::read(self.installed_dir(id)?.join(relative)).ok()?;
        Some(Served {
            path: path.to_owned(),
            bytes: Cow::Owned(bytes),
            remote_origins: manifest.remote_origins,
        })
    }

    /// Checks the widget in folder `from` and copies it in, replacing an
    /// earlier version. Returns its manifest.
    pub fn install(&self, from: &Path) -> anyhow::Result<Manifest> {
        let manifest = Manifest::parse(
            &std::fs::read(from.join("widget.json"))
                .with_context(|| format!("no widget.json in {}", from.display()))?,
        )?;
        manifest.check()?;
        for page in std::iter::once(&manifest.overlay).chain(&manifest.settings_page) {
            anyhow::ensure!(from.join(page).is_file(), "the widget has no {page}");
        }
        std::fs::create_dir_all(&self.dir)?;
        let staging = self.dir.join(format!(".{}.new", manifest.id));
        let _ = std::fs::remove_dir_all(&staging);
        copy_tree(from, &staging)?;
        let target = self.dir.join(&manifest.id);
        let old = self.dir.join(format!(".{}.old", manifest.id));
        let _ = std::fs::remove_dir_all(&old);
        if target.exists() {
            std::fs::rename(&target, &old)?;
        }
        std::fs::rename(&staging, &target)?;
        let _ = std::fs::remove_dir_all(&old);
        Ok(manifest)
    }

    pub fn uninstall(&self, id: &str) -> anyhow::Result<()> {
        anyhow::ensure!(builtin(id).is_none(), "{id} is built in");
        let dir = self
            .installed_dir(id)
            .with_context(|| format!("no widget {id}"))?;
        anyhow::ensure!(dir.exists(), "no widget {id}");
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    fn installed_dir(&self, id: &str) -> Option<PathBuf> {
        let ok = !id.is_empty()
            && !id.starts_with('.')
            && id
                .bytes()
                .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'.' | b'-' | b'_'));
        ok.then(|| self.dir.join(id))
    }
}

/// `path` as a relative path inside a widget's folder: no `..`, no root.
fn relative(path: &str) -> anyhow::Result<PathBuf> {
    let path = Path::new(path);
    let mut clean = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => clean.push(part),
            Component::CurDir => {}
            _ => bail!("not a path inside the widget"),
        }
    }
    anyhow::ensure!(!clean.as_os_str().is_empty(), "an empty path");
    Ok(clean)
}

/// `https://host` or `https://host:port`, nothing else: it goes into a CSP.
fn valid_origin(origin: &str) -> anyhow::Result<()> {
    let rest = origin
        .strip_prefix("https://")
        .with_context(|| format!("remote origin {origin:?}: must be https://"))?;
    let (host, port) = rest.split_once(':').unwrap_or((rest, ""));
    let host_ok = !host.is_empty()
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-');
    let port_ok = port.is_empty() || (port.len() <= 5 && port.bytes().all(|b| b.is_ascii_digit()));
    anyhow::ensure!(
        host_ok && port_ok,
        "remote origin {origin:?}: not an origin"
    );
    Ok(())
}

/// Copies a folder, skipping links and anything that isn't a file or a
/// folder.
fn copy_tree(from: &Path, to: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let target = to.join(entry.file_name());
        if kind.is_dir() {
            copy_tree(&entry.path(), &target)?;
        } else if kind.is_file() {
            std::fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

/// The library file at `path`.
pub fn library(path: &str) -> Option<&'static File> {
    LIBRARY.iter().find(|file| file.path == path)
}

/// The content type to serve `path` with, from its extension.
pub fn content_type(path: &str) -> &'static str {
    match path.rsplit('.').next().unwrap_or("") {
        "html" => "text/html; charset=utf-8",
        "js" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" => "application/json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "jpg" | "jpeg" => "image/jpeg",
        "mp3" => "audio/mpeg",
        "ogg" => "audio/ogg",
        "wav" => "audio/wav",
        "woff2" => "font/woff2",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn installs_a_widget_from_a_folder_and_serves_its_files() {
        let base = std::env::temp_dir().join(format!("cheerflow-widgets-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let source = base.join("source");
        std::fs::create_dir_all(source.join("img")).unwrap();
        let manifest = |id: &str, origins: &str| {
            format!(
                r#"{{"id": "{id}", "name": "Mine", "version": "1.0.0", "overlay": "overlay.html",
                    "feeds": ["alerts"], "remote_origins": [{origins}]}}"#
            )
        };
        std::fs::write(
            source.join("widget.json"),
            manifest("example.mine", "\"https://media.example.com\""),
        )
        .unwrap();
        std::fs::write(source.join("overlay.html"), "<p>hi</p>").unwrap();
        std::fs::write(source.join("img/a.png"), b"\x89PNG").unwrap();
        let registry = Registry::new(&base.join("data"));
        let installed = registry.install(&source).unwrap();
        assert_eq!(installed.remote_origins, ["https://media.example.com"]);
        assert_eq!(
            registry.manifest("example.mine").unwrap().unwrap(),
            installed
        );
        let served = registry.file("example.mine", "img/a.png").unwrap();
        assert_eq!(&*served.bytes, b"\x89PNG");
        assert!(registry.file("example.mine", "../widget.json").is_none());
        assert!(registry.file("example.mine", "/etc/passwd").is_none());
        assert_eq!(registry.list().unwrap().last().unwrap().id, "example.mine");

        // Reserved ids, and origins that would break the CSP, are refused.
        std::fs::write(source.join("widget.json"), manifest("cheerflow.fake", "")).unwrap();
        assert!(registry.install(&source).is_err());
        std::fs::write(
            source.join("widget.json"),
            manifest("example.bad", "\"https://x.com; script-src *\""),
        )
        .unwrap();
        assert!(registry.install(&source).is_err());
        std::fs::write(
            source.join("widget.json"),
            manifest("example.bad", "\"http://x.com\""),
        )
        .unwrap();
        assert!(registry.install(&source).is_err());

        registry.uninstall("example.mine").unwrap();
        assert!(registry.manifest("example.mine").unwrap().is_none());
        assert!(registry.uninstall("cheerflow.alert").is_err());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn every_builtin_has_a_valid_manifest_and_its_pages() {
        for widget in BUILTINS {
            let manifest = manifest(widget.id).unwrap().unwrap();
            assert_eq!(manifest.id, widget.id);
            assert!(file(widget.id, &manifest.overlay).is_some());
            if let Some(page) = &manifest.settings_page {
                assert!(file(widget.id, page).is_some());
            }
            assert!(manifest.defaults.is_object());
        }
    }
}
