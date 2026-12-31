//! What the viewer remembers: `vr.toml` next to the client's settings.

use std::{collections::BTreeMap, path::PathBuf};

use anyhow::{Context, Result};
use oriel_client::config::{format_virtual_mode, parse_virtual_mode};
use oriel_net::Paths;
use oriel_proto::{MAX_SURFACES, VirtualMode};
use serde::{Deserialize, Serialize};

use crate::layout::Placement;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Show the room behind the screens.
    pub passthrough: bool,
    /// Keep smaller versions of the pictures for the compositor: calmer
    /// text on screens that look small.
    pub smooth: bool,
    pub pointer_speed: f32,
    /// Connect to the last computer at the start.
    pub reconnect: bool,
    pub last_host: Option<String>,
    /// The screens for each computer, the main one first.
    pub hosts: BTreeMap<String, Vec<Monitor>>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            passthrough: true,
            smooth: true,
            pointer_speed: 1.0,
            reconnect: true,
            last_host: None,
            hosts: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Monitor {
    /// See [`Source`].
    pub source: String,
    #[serde(flatten)]
    pub placement: Placement,
}

/// What a screen shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// The computer's main display.
    Main,
    /// Another display it has, by number.
    Display(u32),
    /// One made for the headset.
    Virtual(VirtualMode),
}

impl Source {
    /// "main", "display:1" or "2560x1440@60".
    pub fn parse(s: &str) -> Option<Self> {
        if s == "main" {
            return Some(Self::Main);
        }
        if let Some(n) = s.strip_prefix("display:") {
            return n.parse().ok().map(Self::Display);
        }
        parse_virtual_mode(s).map(Self::Virtual)
    }

    pub fn key(&self) -> String {
        match self {
            Self::Main => "main".into(),
            Self::Display(n) => format!("display:{n}"),
            Self::Virtual(mode) => format_virtual_mode(mode),
        }
    }
}

/// Sizes offered for virtual screens.
pub const SIZES: [(u32, u32, &str); 6] = [
    (1920, 1080, "1920×1080"),
    (2560, 1440, "2560×1440"),
    (2560, 1600, "2560×1600"),
    (3840, 2160, "3840×2160"),
    (3440, 1440, "3440×1440 (ultrawide)"),
    (1440, 2560, "1440×2560 (upright)"),
];

impl Config {
    fn path(paths: &Paths) -> PathBuf {
        paths.config_dir.join("vr.toml")
    }

    pub fn load(paths: &Paths) -> Self {
        let path = Self::path(paths);
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(_) => return Self::default(),
        };
        toml::from_str(&text).unwrap_or_else(|e| {
            tracing::warn!("ignoring {}: {e}", path.display());
            // Kept for a look; the next save would replace it.
            let _ = std::fs::rename(&path, path.with_extension("toml.bad"));
            Self::default()
        })
    }

    pub fn save(&self, paths: &Paths) -> Result<()> {
        let path = Self::path(paths);
        std::fs::create_dir_all(&paths.config_dir)?;
        let temporary = path.with_extension("toml.new");
        std::fs::write(&temporary, toml::to_string(self)?)?;
        std::fs::rename(&temporary, &path).with_context(|| format!("write {}", path.display()))
    }

    /// The screens for a computer, with at least the main one.
    pub fn monitors(&self, host: &str) -> Vec<(Source, Placement)> {
        let mut out: Vec<_> = self
            .hosts
            .get(host)
            .into_iter()
            .flatten()
            .filter_map(|m| Some((Source::parse(&m.source)?, m.placement.checked())))
            .take(MAX_SURFACES as usize)
            .collect();
        if out.is_empty() {
            out.push((Source::Main, Placement::default()));
        }
        out
    }

    pub fn set_monitors(&mut self, host: &str, monitors: &[(Source, Placement)]) {
        self.hosts.insert(
            host.into(),
            monitors
                .iter()
                .map(|(source, placement)| Monitor {
                    source: source.key(),
                    placement: *placement,
                })
                .collect(),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remembers_the_screens() {
        let dir = std::env::temp_dir().join(format!("oriel-vr-config-{}", std::process::id()));
        let paths = Paths {
            config_dir: dir.clone(),
        };
        let mut config = Config::load(&paths);
        assert_eq!(config, Config::default());
        assert_eq!(
            config.monitors("desk"),
            [(Source::Main, Placement::default())]
        );
        let monitors = [
            (Source::Main, Placement::default()),
            (
                Source::Virtual(VirtualMode {
                    width: 2560,
                    height: 1440,
                    refresh_hz: 60,
                }),
                Placement {
                    yaw: 50.5,
                    ..Default::default()
                },
            ),
            (Source::Display(1), Placement::default()),
        ];
        config.set_monitors("desk", &monitors);
        config.last_host = Some("desk".into());
        config.save(&paths).unwrap();
        let loaded = Config::load(&paths);
        assert_eq!(loaded, config);
        assert_eq!(loaded.monitors("desk"), monitors);
        std::fs::write(dir.join("vr.toml"), "passthrough = 3").unwrap();
        assert_eq!(Config::load(&paths), Config::default());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
