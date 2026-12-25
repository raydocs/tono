//! The refresh token and this installation's id, in Windows Credential
//! Manager or the macOS keychain. The names differ from the released app's:
//! two apps rotating one refresh token would sign each other out.

use tono_core::credentials::CredentialStore;
#[cfg(any(windows, target_os = "macos"))]
use tono_core::credentials::{CredentialError, CredentialKey};

#[cfg(any(windows, target_os = "macos"))]
struct Vault;

#[cfg(any(windows, target_os = "macos"))]
impl Vault {
    fn entry(key: CredentialKey) -> Result<keyring::Entry, CredentialError> {
        let name = match key {
            CredentialKey::RefreshToken => "refresh-token",
            CredentialKey::InstallationId => "installation-id",
        };
        keyring::Entry::new("Tono Lite", name).map_err(failed)
    }
}

/// The error's kind only: keyring's own text can quote what it stored.
#[cfg(any(windows, target_os = "macos"))]
fn failed(error: keyring::Error) -> CredentialError {
    let kind = match error {
        keyring::Error::NoStorageAccess(_) => "no access",
        keyring::Error::TooLong(..) => "too long",
        _ => "unavailable",
    };
    CredentialError::Store(kind.to_owned())
}

#[cfg(any(windows, target_os = "macos"))]
impl CredentialStore for Vault {
    fn get(&self, key: CredentialKey) -> Result<Option<String>, CredentialError> {
        match Self::entry(key)?.get_password() {
            Ok(value) => Ok(Some(value)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(error) => Err(failed(error)),
        }
    }

    fn set(&self, key: CredentialKey, value: &str) -> Result<(), CredentialError> {
        Self::entry(key)?.set_password(value).map_err(failed)
    }

    fn delete(&self, key: CredentialKey) -> Result<(), CredentialError> {
        match Self::entry(key)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(error) => Err(failed(error)),
        }
    }
}

pub fn open() -> Box<dyn CredentialStore> {
    #[cfg(any(windows, target_os = "macos"))]
    return Box::new(Vault);
    // Neither product runs here; this keeps the crate testable.
    #[cfg(not(any(windows, target_os = "macos")))]
    return Box::new(tono_core::credentials::MemoryCredentialStore::new());
}
