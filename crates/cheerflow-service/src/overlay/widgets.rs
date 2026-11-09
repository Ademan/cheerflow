//! The widget types the overlay serves (`browser-source.md` §3.1, §3.3):
//! the built-ins (alert box, recent cheers, leaderboard, goal), compiled
//! into the binary, and the shared library files.
//! Installed widgets come later (§3.4).

use anyhow::Context;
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
        })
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
