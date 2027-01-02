//! Where the hub is and how to reach it: environment first, then `~/.gossip/config.json`.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub const DEFAULT_URL: &str = "http://127.0.0.1:7717";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Config {
    pub url: Option<String>,
    /// Agent opt-in is specific to this hub, even when GOSSIP_URL changes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
}

pub fn home() -> Result<PathBuf> {
    std::env::home_dir().context("cannot find your home folder")
}

/// `~/.gossip`, or `GOSSIP_HOME`.
pub fn dir() -> Result<PathBuf> {
    match std::env::var_os("GOSSIP_HOME") {
        Some(dir) => Ok(dir.into()),
        None => Ok(home()?.join(".gossip")),
    }
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

impl Config {
    /// The settings in the file, whatever the environment says.
    pub fn saved() -> Result<Self> {
        let path = dir()?.join("config.json");
        match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .with_context(|| format!("{} is not valid", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| format!("cannot read {}", path.display())),
        }
    }

    pub fn load() -> Result<Self> {
        let mut config = Self::saved()?;
        config.url = env("GOSSIP_URL").or(config.url);
        config.token = env("GOSSIP_TOKEN").or(config.token);
        Ok(config)
    }

    pub fn url(&self) -> &str {
        self.url
            .as_deref()
            .unwrap_or(DEFAULT_URL)
            .trim_end_matches('/')
    }

    /// Saves the settings, readable only by the user because of the token.
    pub fn save(&self) -> Result<()> {
        let dir = dir()?;
        create_private_dir(&dir)?;
        write_private(&dir.join("config.json"), &serde_json::to_vec_pretty(self)?)
    }
}

pub fn create_private_dir(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
        .open(path)
        .and_then(|mut f| f.write_all(bytes))
        .with_context(|| format!("cannot write {}", path.display()))
}

/// The key that proves a message comes from the user, made on first use. It is kept apart from
/// the token, which every machine and agent gets.
pub fn user_key() -> Result<String> {
    let dir = dir()?;
    let path = dir.join("user-key");
    match std::fs::read_to_string(&path) {
        Ok(key) if !key.trim().is_empty() => return Ok(key.trim().into()),
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            return Err(e).with_context(|| format!("cannot read {}", path.display()));
        }
        _ => {}
    }
    let key = crate::service::new_token()?;
    create_private_dir(&dir)?;
    write_private(&path, key.as_bytes())?;
    Ok(key)
}

/// This computer's short name.
pub fn machine() -> String {
    env("GOSSIP_MACHINE").unwrap_or_else(|| {
        let name = gethostname::gethostname().to_string_lossy().to_lowercase();
        name.split('.').next().unwrap_or("machine").to_string()
    })
}
