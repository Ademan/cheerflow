//! What the app remembers about its own setup (`cheerflow-wallet.md`
//! §3.1.1), in `app.json` in the data directory: whether the streamer said
//! they saved their recovery words, and whether the alert box was created,
//! so one they removed isn't created again.

use std::path::Path;

use anyhow::Context;
use serde_json::{Map, Value};

pub const FILE: &str = "app.json";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Marks {
    pub backed_up: bool,
    pub alert_created: bool,
}

impl Marks {
    /// The marks in `datadir`; none if there's no file yet.
    pub fn load(datadir: &Path) -> anyhow::Result<Marks> {
        let path = datadir.join(FILE);
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Marks::default());
            }
            Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
        };
        let value: Value =
            serde_json::from_str(&text).with_context(|| format!("reading {}", path.display()))?;
        let flag = |name: &str| value[name].as_bool().unwrap_or(false);
        Ok(Marks {
            backed_up: flag("backed_up"),
            alert_created: flag("alert_created"),
        })
    }

    /// Writes the marks to `datadir`, replacing the file whole.
    pub fn save(&self, datadir: &Path) -> anyhow::Result<()> {
        let mut fields = Map::new();
        fields.insert("backed_up".to_owned(), Value::from(self.backed_up));
        fields.insert("alert_created".to_owned(), Value::from(self.alert_created));
        let text = serde_json::to_string_pretty(&Value::Object(fields))?;
        let path = datadir.join(FILE);
        let partial = datadir.join(format!("{FILE}.partial"));
        std::fs::write(&partial, text).with_context(|| format!("writing {}", partial.display()))?;
        std::fs::rename(&partial, &path).with_context(|| format!("writing {}", path.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saves_and_loads() {
        let dir = std::env::temp_dir().join(format!("cheerflow-marks-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(Marks::load(&dir).unwrap(), Marks::default());
        let marks = Marks {
            backed_up: true,
            alert_created: true,
        };
        marks.save(&dir).unwrap();
        assert_eq!(Marks::load(&dir).unwrap(), marks);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
