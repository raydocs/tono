//! The last route list on disk, so the window and a connect need not wait for
//! the account server. It holds credentials: the file is sealed with a key in
//! the system's vault and bound to the account's email. A file that does not
//! open counts as absent.

use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::{Engine, engine::general_purpose::STANDARD};
use chacha20poly1305::aead::{Aead, Payload};
use chacha20poly1305::{KeyInit, XChaCha20Poly1305, XNonce};
use serde::{Deserialize, Serialize};
use tono_core::ExitCatalogResponse;

use crate::vault::Vault;

pub const FILE: &str = "routes.sealed";
/// An older list is not used: the account may have changed since.
const KEEP: Duration = Duration::from_secs(7 * 24 * 3600);
const MAX_BYTES: u64 = 3 * 1024 * 1024;
const NONCE: usize = 24;

#[derive(Serialize, Deserialize)]
struct Saved {
    at: u64,
    catalog: ExitCatalogResponse,
}

fn cipher(key: &str) -> Option<XChaCha20Poly1305> {
    XChaCha20Poly1305::new_from_slice(&STANDARD.decode(key).ok()?).ok()
}

/// The list and how long ago the server sent it.
pub fn load(
    file: &Path,
    vault: &dyn Vault,
    email: &str,
) -> Option<(ExitCatalogResponse, Duration)> {
    if std::fs::metadata(file).ok()?.len() > MAX_BYTES {
        return None;
    }
    let sealed = std::fs::read(file).ok()?;
    let (nonce, text) = sealed.split_at_checked(NONCE)?;
    let opened = cipher(&vault.cache_key().ok()??)?
        .decrypt(
            &XNonce::try_from(nonce).ok()?,
            Payload {
                msg: text,
                aad: email.as_bytes(),
            },
        )
        .ok()?;
    let saved: Saved = serde_json::from_slice(&opened).ok()?;
    // A clock set back leaves a list from the future; ask again.
    let age = SystemTime::now()
        .duration_since(UNIX_EPOCH + Duration::from_secs(saved.at))
        .ok()?;
    (age < KEEP).then_some((saved.catalog, age))
}

/// Best effort: without it the next start asks the server first.
pub fn store(file: &Path, vault: &dyn Vault, email: &str, catalog: &ExitCatalogResponse) {
    let _ = seal(vault, email, catalog).and_then(|sealed| write(file, &sealed).ok());
}

fn seal(vault: &dyn Vault, email: &str, catalog: &ExitCatalogResponse) -> Option<Vec<u8>> {
    let known = vault.cache_key().ok()?;
    let cipher = match known.as_deref().and_then(cipher) {
        Some(cipher) => cipher,
        None => {
            let mut key = [0; 32];
            getrandom::fill(&mut key).ok()?;
            let key = STANDARD.encode(key);
            vault.set_cache_key(&key).ok()?;
            cipher(&key)?
        }
    };
    let at = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
    let text = serde_json::to_vec(&Saved {
        at,
        catalog: catalog.clone(),
    })
    .ok()?;
    let mut nonce = [0; NONCE];
    getrandom::fill(&mut nonce).ok()?;
    let sealed = cipher
        .encrypt(
            &XNonce::from(nonce),
            Payload {
                msg: &text,
                aad: email.as_bytes(),
            },
        )
        .ok()?;
    Some([&nonce[..], &sealed].concat())
}

/// Replaces `file` in one step, so a crash leaves the old one or the new one.
pub fn write(file: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let staged = file.with_extension("new");
    if let Some(folder) = file.parent() {
        std::fs::create_dir_all(folder)?;
    }
    std::fs::write(&staged, bytes)?;
    std::fs::rename(&staged, file)
}

/// Without its key, a copy of the file somewhere is of no use either.
pub fn forget(file: &Path, vault: &dyn Vault) {
    let _ = vault.delete_cache_key();
    let _ = std::fs::remove_file(file);
}
