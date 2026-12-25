//! The profile file: the nodes and the residential gateway AI Home needs.
//! A stand-in for sign-in, which this prototype does not have. It holds
//! credentials, so nothing here is `Debug` or logged.

use std::fmt;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use tono_core::node::{ValidatedNode, admit_nodes};
use tono_core::{CatalogHomeSocks5, CatalogRouting};

const MAX_BYTES: u64 = 1024 * 1024;

pub struct Profile {
    pub nodes: Vec<ValidatedNode>,
    pub selected: String,
    pub routing: CatalogRouting,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProfileError {
    Missing,
    Unreadable,
    /// Not the expected shape, or `tono-core` refused a node.
    Invalid,
}

impl fmt::Display for ProfileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Missing => "还没有配置文件",
            Self::Unreadable => "配置文件读不出来",
            Self::Invalid => "配置文件内容不对",
        })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    /// Node entries in the catalog's own form.
    nodes: Vec<serde_yaml_ng::Value>,
    selected: String,
    home_socks5: Home,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Home {
    host: String,
    port: u16,
    username: String,
    password: String,
}

impl Profile {
    pub fn load(path: &Path) -> Result<Self, ProfileError> {
        match std::fs::metadata(path) {
            Ok(meta) if meta.len() <= MAX_BYTES => {}
            Ok(_) => return Err(ProfileError::Invalid),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(ProfileError::Missing);
            }
            Err(_) => return Err(ProfileError::Unreadable),
        }
        let text = std::fs::read_to_string(path).map_err(|_| ProfileError::Unreadable)?;
        Self::parse(&text)
    }

    pub fn parse(text: &str) -> Result<Self, ProfileError> {
        let file: File = serde_json::from_str(text).map_err(|_| ProfileError::Invalid)?;
        let nodes = admit_nodes(&file.nodes).map_err(|_| ProfileError::Invalid)?;
        Ok(Self {
            nodes,
            selected: file.selected,
            routing: CatalogRouting {
                home_socks5: Some(CatalogHomeSocks5 {
                    host: file.home_socks5.host,
                    port: file.home_socks5.port,
                    username: file.home_socks5.username,
                    password: file.home_socks5.password,
                }),
                ..CatalogRouting::default()
            },
        })
    }
}

/// `TONO_LITE_PROFILE`, or `profile.json` in the user's application data.
pub fn default_path() -> PathBuf {
    if let Some(path) = std::env::var_os("TONO_LITE_PROFILE") {
        return path.into();
    }
    let base = if cfg!(windows) {
        std::env::var_os("LOCALAPPDATA").map(PathBuf::from)
    } else {
        std::env::var_os("HOME").map(|home| PathBuf::from(home).join("Library/Application Support"))
    };
    base.unwrap_or_default().join("Tono Lite/profile.json")
}
