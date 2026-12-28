//! The refresh token, this installation's id and the key of the saved routes,
//! in Windows Credential Manager or the macOS keychain. The names differ from the released app's:
//! two apps rotating one refresh token would sign each other out.

use tono_core::credentials::{CredentialError, CredentialStore};

/// `tono-core`'s store, with one more entry: the key the routes on disk are
/// sealed with.
pub trait Vault: CredentialStore {
    fn cache_key(&self) -> Result<Option<String>, CredentialError>;
    fn set_cache_key(&self, value: &str) -> Result<(), CredentialError>;
    fn delete_cache_key(&self) -> Result<(), CredentialError>;
}

#[cfg(any(windows, target_os = "macos"))]
use tono_core::credentials::CredentialKey;

#[cfg(any(windows, target_os = "macos"))]
struct System;

#[cfg(any(windows, target_os = "macos"))]
fn name(key: CredentialKey) -> &'static str {
    match key {
        CredentialKey::RefreshToken => "refresh-token",
        CredentialKey::InstallationId => "installation-id",
    }
}

#[cfg(any(windows, target_os = "macos"))]
const CACHE_KEY: &str = "routes-key";

#[cfg(any(windows, target_os = "macos"))]
impl System {
    fn entry(name: &str) -> Result<keyring::Entry, CredentialError> {
        keyring::Entry::new("Tono Lite", name).map_err(failed)
    }

    fn read(name: &str) -> Result<Option<String>, CredentialError> {
        match Self::entry(name)?.get_password() {
            Ok(value) => Ok(Some(value)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(error) => Err(failed(error)),
        }
    }

    fn write(name: &str, value: &str) -> Result<(), CredentialError> {
        Self::entry(name)?.set_password(value).map_err(failed)
    }

    fn remove(name: &str) -> Result<(), CredentialError> {
        match Self::entry(name)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(error) => Err(failed(error)),
        }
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
impl CredentialStore for System {
    fn get(&self, key: CredentialKey) -> Result<Option<String>, CredentialError> {
        Self::read(name(key))
    }

    fn set(&self, key: CredentialKey, value: &str) -> Result<(), CredentialError> {
        Self::write(name(key), value)
    }

    fn delete(&self, key: CredentialKey) -> Result<(), CredentialError> {
        Self::remove(name(key))
    }
}

#[cfg(any(windows, target_os = "macos"))]
impl Vault for System {
    fn cache_key(&self) -> Result<Option<String>, CredentialError> {
        Self::read(CACHE_KEY)
    }

    fn set_cache_key(&self, value: &str) -> Result<(), CredentialError> {
        Self::write(CACHE_KEY, value)
    }

    fn delete_cache_key(&self) -> Result<(), CredentialError> {
        Self::remove(CACHE_KEY)
    }
}

pub fn open() -> Box<dyn Vault> {
    #[cfg(any(windows, target_os = "macos"))]
    return Box::new(System);
    // Neither product runs here; this keeps the crate testable.
    #[cfg(not(any(windows, target_os = "macos")))]
    return Box::new(memory::Memory::default());
}

#[cfg(any(test, not(any(windows, target_os = "macos"))))]
pub mod memory {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tono_core::credentials::{CredentialKey, MemoryCredentialStore};

    /// A clone is the same vault, as after a restart.
    #[derive(Clone)]
    pub struct Memory(Arc<MemoryCredentialStore>, Arc<Mutex<Option<String>>>);

    impl Default for Memory {
        fn default() -> Self {
            Self(Arc::new(MemoryCredentialStore::new()), Arc::default())
        }
    }

    impl CredentialStore for Memory {
        fn get(&self, key: CredentialKey) -> Result<Option<String>, CredentialError> {
            self.0.get(key)
        }
        fn set(&self, key: CredentialKey, value: &str) -> Result<(), CredentialError> {
            self.0.set(key, value)
        }
        fn delete(&self, key: CredentialKey) -> Result<(), CredentialError> {
            self.0.delete(key)
        }
    }

    impl Vault for Memory {
        fn cache_key(&self) -> Result<Option<String>, CredentialError> {
            Ok(self.1.lock().unwrap().clone())
        }
        fn set_cache_key(&self, value: &str) -> Result<(), CredentialError> {
            *self.1.lock().unwrap() = Some(value.to_owned());
            Ok(())
        }
        fn delete_cache_key(&self) -> Result<(), CredentialError> {
            *self.1.lock().unwrap() = None;
            Ok(())
        }
    }
}
