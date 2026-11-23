//! `cheerflow overlay …`: the overlay's widget instances
//! (`browser-source.md` §3.2), and the commands `serve` takes for them.

use std::path::Path;

use anyhow::Context;
use cheerflow_service::overlay::instances::{Instance, Instances};
use cheerflow_service::overlay::server::{DEFAULT_PORT, Overlay};
use cheerflow_service::overlay::widgets::{Manifest, Registry};

#[derive(clap::Subcommand)]
pub enum Command {
    /// List the widget types there are
    Widgets,
    /// List the instances, with their OBS URLs
    List {
        /// The overlay's port, for the URLs
        #[arg(long, default_value_t = DEFAULT_PORT)]
        port: u16,
    },
    /// Add an instance of a widget type (e.g. cheerflow.alert)
    Add {
        widget: String,
        /// A name to tell it apart [default: the widget's name]
        #[arg(long)]
        name: Option<String>,
        #[arg(long, default_value_t = DEFAULT_PORT)]
        port: u16,
    },
    /// Remove an instance; its OBS URL stops working
    Remove { instance: String },
    /// Give an instance a new OBS URL; the old one stops working
    Rotate {
        instance: String,
        #[arg(long, default_value_t = DEFAULT_PORT)]
        port: u16,
    },
    /// Set an instance's custom CSS from a file (empty file: none)
    Css {
        instance: String,
        file: std::path::PathBuf,
    },
    /// Install a widget type from a folder holding its widget.json
    Install {
        folder: std::path::PathBuf,
        /// Don't ask before installing
        #[arg(long)]
        yes: bool,
    },
    /// Uninstall a widget type you installed
    Uninstall {
        widget: String,
        /// Even if instances use it (they stop working)
        #[arg(long)]
        force: bool,
    },
}

pub fn run(datadir: &Path, command: Command) -> anyhow::Result<()> {
    let instances = Instances::new(datadir);
    let registry = Registry::new(datadir);
    match command {
        Command::Widgets => {
            for manifest in registry.list()? {
                println!(
                    "{}  {} {} ({})",
                    manifest.id,
                    manifest.name,
                    manifest.version,
                    manifest.feeds.join(", ")
                );
            }
        }
        Command::Install { folder, yes } => {
            let path = folder.join("widget.json");
            let manifest = Manifest::parse(
                &std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?,
            )?;
            println!("{} {} ({})", manifest.name, manifest.version, manifest.id);
            println!("  Gets: {}", manifest.feeds.join(", "));
            if manifest.remote_origins.is_empty() {
                println!("  Loads nothing from the internet.");
            } else {
                println!(
                    "  Loads images, sounds and fonts from: {}\n  (those sites can learn \
                     what the widget puts in their URLs, e.g. names and messages)",
                    manifest.remote_origins.join(", ")
                );
            }
            if !yes {
                println!("Install it? [y/N]");
                let mut answer = String::new();
                std::io::stdin().read_line(&mut answer)?;
                if !answer.trim().eq_ignore_ascii_case("y") {
                    println!("Not installed.");
                    return Ok(());
                }
            }
            let manifest = registry.install(&folder)?;
            println!(
                "Installed {}; add an instance with `overlay add {}`.",
                manifest.name, manifest.id
            );
        }
        Command::Uninstall { widget, force } => {
            let users = instances
                .list()?
                .into_iter()
                .filter(|instance| instance.widget == widget)
                .count();
            if users > 0 && !force {
                anyhow::bail!("{users} instances use {widget}; remove them first, or pass --force");
            }
            registry.uninstall(&widget)?;
            println!("Uninstalled {widget}.");
        }
        Command::List { port } => {
            let list = instances.list()?;
            if list.is_empty() {
                println!("No instances yet: add one with `overlay add cheerflow.alert`.");
            }
            for instance in list {
                print_instance(&instance, port);
            }
        }
        Command::Add { widget, name, port } => {
            let manifest = registry
                .manifest(&widget)?
                .with_context(|| format!("no widget {widget}; see `overlay widgets`"))?;
            let name = name.unwrap_or_else(|| manifest.name.clone());
            // Its alert queue starts now, so cheers before OBS opens it
            // still alert.
            let instance = instances.create(&manifest.id, &name, manifest.defaults.clone())?;
            println!("Added:");
            print_instance(&instance, port);
            if let Some((width, height)) = manifest.size {
                println!("  Add it to OBS as a browser source, {width}×{height}.");
            }
        }
        Command::Remove { instance } => {
            let instance = find(&instances, &instance)?;
            instances.remove(&instance.id)?;
            println!("Removed {} ({})", instance.name, instance.id);
        }
        Command::Rotate { instance, port } => {
            let instance = find(&instances, &instance)?;
            let instance = instances.rotate(&instance.id)?;
            println!("New URL; update the browser source in OBS:");
            print_instance(&instance, port);
        }
        Command::Css { instance, file } => {
            let instance = find(&instances, &instance)?;
            let css = std::fs::read_to_string(&file)
                .with_context(|| format!("reading {}", file.display()))?;
            instances.set_custom_css(&instance.id, &css)?;
            println!("Custom CSS set; reload the browser source to apply it.");
        }
    }
    Ok(())
}

fn print_instance(instance: &Instance, port: u16) {
    println!(
        "{}  {} ({})\n  http://127.0.0.1:{port}/i/{}/{}/",
        instance.id, instance.name, instance.widget, instance.id, instance.token
    );
}

/// An instance by id, or by name if only one has it.
pub fn find(instances: &Instances, wanted: &str) -> anyhow::Result<Instance> {
    if let Some(instance) = instances.get(wanted)? {
        return Ok(instance);
    }
    let mut named: Vec<Instance> = instances
        .list()?
        .into_iter()
        .filter(|instance| instance.name.eq_ignore_ascii_case(wanted))
        .collect();
    match named.len() {
        1 => Ok(named.remove(0)),
        0 => anyhow::bail!("no overlay instance {wanted}; see `overlay list`"),
        _ => anyhow::bail!("several instances are called {wanted}; use the id"),
    }
}

/// The overlay commands `serve` takes on stdin; `None` if `line` isn't one.
pub async fn command(overlay: &Overlay, datadir: &Path, line: &str) -> Option<anyhow::Result<()>> {
    let words: Vec<&str> = line.split_whitespace().collect();
    let instances = Instances::new(datadir);
    let result = match words.as_slice() {
        ["overlay"] => summary(overlay).await,
        ["test", wanted] => {
            async {
                let instance = find(&instances, wanted)?;
                overlay
                    .test_alert(&instance.id, serde_json::json!({}))
                    .await?;
                println!("Test alert sent to {}", instance.name);
                Ok(())
            }
            .await
        }
        ["settings", wanted] => (|| {
            let instance = find(&instances, wanted)?;
            println!(
                "Open this in your browser (works for an hour):\n  {}",
                overlay.settings_url(&instance.id)?
            );
            Ok(())
        })(),
        // browser-source.md §5.4.3: shown like any alert, whatever the
        // rules made of the cheer.
        ["show", cheer] => {
            async {
                let asked = overlay.show_everywhere(cheer).await?;
                println!("Showing {cheer} on {asked} alert overlays");
                Ok(())
            }
            .await
        }
        ["show", wanted, cheer] => {
            async {
                let instance = find(&instances, wanted)?;
                overlay.show(&instance.id, cheer).await?;
                println!("Showing {cheer} on {}", instance.name);
                Ok(())
            }
            .await
        }
        ["skip", wanted] => {
            async {
                let instance = find(&instances, wanted)?;
                overlay.skip(&instance.id).await?;
                println!("Skipped the alert showing on {}", instance.name);
                Ok(())
            }
            .await
        }
        ["clear", wanted] => {
            async {
                let instance = find(&instances, wanted)?;
                overlay.clear(&instance.id).await?;
                println!("Cleared the alerts waiting on {}", instance.name);
                Ok(())
            }
            .await
        }
        [verb @ ("hold" | "release"), wanted] => {
            async {
                let instance = find(&instances, wanted)?;
                overlay.pause_alerts(&instance.id, *verb == "hold").await?;
                println!(
                    "Alerts on {} {}",
                    instance.name,
                    if *verb == "hold" { "held" } else { "released" }
                );
                Ok(())
            }
            .await
        }
        _ => return None,
    };
    Some(result)
}

async fn summary(overlay: &Overlay) -> anyhow::Result<()> {
    let summaries = overlay.summary().await?;
    if summaries.is_empty() {
        println!("No overlay instances: add one with `cheerflow overlay add cheerflow.alert`.");
    }
    for s in summaries {
        let open = match s.pages {
            0 => "not open in OBS".to_owned(),
            1 => "open in OBS".to_owned(),
            n => format!("open in {n} places"),
        };
        let held = if s.alerts && s.paused {
            ", alerts held"
        } else {
            ""
        };
        println!(
            "{}  {} ({}): {open}{held}\n  {}",
            s.instance.id, s.instance.name, s.instance.widget, s.url
        );
    }
    Ok(())
}

/// The help line for the overlay's commands.
pub const HELP: &str = "overlay | test <instance> | settings <instance> | show [<instance>] <cheer> | \
                        skip <instance> | clear <instance> | hold <instance> | release <instance>";
