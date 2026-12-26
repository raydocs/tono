//! Set when a build is made, and the same for the app and the helper:
//!
//! - `TONO_LITE_BUILD`: this build's number. Only a higher one installs.
//! - `TONO_LITE_UPDATE_KEY`: the Ed25519 public key releases are signed with,
//!   base64.
//! - `TONO_LITE_UPDATE_FEED`: the https folder with `windows.json` and
//!   `macos.json`, each a signed release in Segue's envelope.
//!
//! Without a key or a feed the app never looks for updates, and without a key
//! the helper runs no installer at all. No published feed or key exists yet.

#![forbid(unsafe_code)]

use base64::{Engine, engine::general_purpose::STANDARD};
use segue_client::TrustedKey;

pub const KEY_ID: u32 = 1;

pub fn build() -> u64 {
    option_env!("TONO_LITE_BUILD")
        .and_then(|text| text.parse().ok())
        .unwrap_or(0)
}

pub fn keys() -> Vec<TrustedKey> {
    option_env!("TONO_LITE_UPDATE_KEY")
        .and_then(|text| STANDARD.decode(text).ok()?.try_into().ok())
        .map(|public_key| TrustedKey {
            key_id: KEY_ID,
            public_key,
        })
        .into_iter()
        .collect()
}

pub fn feed() -> Option<&'static str> {
    option_env!("TONO_LITE_UPDATE_FEED").filter(|url| url.starts_with("https://"))
}

/// Beside the helper: the build whose installation finished last. The app
/// that asked for an update is gone by then; what starts it again reads this.
pub const INSTALLED: &str = "installed-build";
