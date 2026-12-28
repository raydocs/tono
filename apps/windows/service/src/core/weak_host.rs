//! Puts back the weak host send setting that sing-box turns off on other adapters.
//!
//! With `auto_route` on Windows, sing-tun disables weak host send on every interface that has it,
//! because Windows ignores `IP_UNICAST_IF` on such an interface. From sing-box 1.15.0-beta.5 it
//! never restores the value; 1.15.0-alpha.13 restored it only on a clean close, which the Service
//! never gives it (the Core dies with its Job Object). So the Service owns the way back:
//!
//! - before every Core spawn it adds the interfaces that have the setting on to a record on disk;
//! - once no Core is left (stop, failed start, exhausted recovery, Service startup) it turns the
//!   setting back on for each recorded interface and forgets those that succeeded or are gone.
//!
//! The record only grows while a Core is owed a restart: a respawn sees values the previous Core
//! already turned off, so replacing the record there would lose the original. It lives on disk so
//! a Service crash does not lose it either.
//!
//! This is housekeeping, never a gate: a failure is logged and neither blocks a connection nor a
//! stop. An interface whose setting is first enabled while the Core runs (Teredo can do that) is
//! turned off by sing-tun without the Service seeing it, and is not restored.

use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::sync::Mutex;
use tracing::{info, warn};

/// One bound for the whole step; every caller holds the Core lifecycle.
const STEP_TIMEOUT: Duration = Duration::from_secs(5);

/// Serializes read-modify-write of the record.
static RECORD_LOCK: Mutex<()> = Mutex::const_new(());

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
struct Interface {
    luid: u64,
    /// `AF_INET` or `AF_INET6`: the setting is per family.
    family: u16,
}

#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Record {
    interfaces: BTreeSet<Interface>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Restored {
    Done,
    /// The interface no longer exists, so nothing is left to restore.
    #[cfg_attr(any(not(windows), feature = "test"), allow(dead_code))]
    Gone,
}

/// Call right before a Core is spawned.
pub(super) async fn remember_before_core_spawn() {
    let step = async {
        let enabled = tokio::task::spawn_blocking(platform::enabled)
            .await
            .context("weak host send read task failed")??;
        remember(&record_path(), enabled).await
    };
    report("record", tokio::time::timeout(STEP_TIMEOUT, step).await);
}

/// Call once no Core is running and none is about to be respawned.
pub(super) async fn restore_after_core_exit() {
    let path = record_path();
    let step = restore(&path, platform::enable);
    report("restore", tokio::time::timeout(STEP_TIMEOUT, step).await);
}

fn report(what: &str, outcome: Result<Result<()>, tokio::time::error::Elapsed>) {
    match outcome {
        Ok(Ok(())) => {}
        Ok(Err(error)) => warn!("Could not {what} weak host send: {error:#}"),
        Err(_) => warn!("Could not {what} weak host send within {STEP_TIMEOUT:?}"),
    }
}

fn record_path() -> PathBuf {
    crate::core::service_paths()
        .persistent_state_dir()
        .join("weak-host-send.json")
}

async fn remember(path: &Path, enabled: BTreeSet<Interface>) -> Result<()> {
    let _guard = RECORD_LOCK.lock().await;
    let mut record: Record = super::desired::read_json_or_default(path).await?;
    let known = record.interfaces.len();
    record.interfaces.extend(enabled);
    if record.interfaces.len() == known {
        return Ok(());
    }
    super::desired::write_json_atomic(path, &record).await
}

async fn restore(path: &Path, enable: fn(Interface) -> Result<Restored>) -> Result<()> {
    let _guard = RECORD_LOCK.lock().await;
    let record: Record = super::desired::read_json_or_default(path).await?;
    if record.interfaces.is_empty() {
        return Ok(());
    }
    let left = tokio::task::spawn_blocking(move || {
        let mut left = Record::default();
        for interface in record.interfaces {
            match enable(interface) {
                Ok(Restored::Done) => info!("Restored weak host send on {interface:?}"),
                Ok(Restored::Gone) => info!("{interface:?} is gone; nothing to restore"),
                Err(error) => {
                    warn!("Weak host send stays recorded for {interface:?}: {error:#}");
                    left.interfaces.insert(interface);
                }
            }
        }
        left
    })
    .await
    .context("weak host send restore task failed")?;
    if left.interfaces.is_empty() {
        return tokio::fs::remove_file(path)
            .await
            .context("failed to remove the weak host send record");
    }
    super::desired::write_json_atomic(path, &left).await
}

/// Service tests start fake Cores and must not change the host's adapters.
#[cfg(any(not(windows), feature = "test"))]
mod platform {
    use super::{BTreeSet, Interface, Restored, Result};

    pub(super) fn enabled() -> Result<BTreeSet<Interface>> {
        Ok(BTreeSet::new())
    }

    pub(super) fn enable(_interface: Interface) -> Result<Restored> {
        Ok(Restored::Done)
    }
}

#[cfg(all(windows, not(feature = "test")))]
use native as platform;

#[cfg(windows)]
#[cfg_attr(feature = "test", allow(dead_code))]
mod native {
    use super::{BTreeSet, Interface, Restored, Result};
    use anyhow::bail;
    use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_NOT_FOUND};
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        FreeMibTable, GetIpInterfaceTable, InitializeIpInterfaceEntry, MIB_IPINTERFACE_ROW,
        MIB_IPINTERFACE_TABLE, SetIpInterfaceEntry,
    };
    use windows_sys::Win32::Networking::WinSock::AF_UNSPEC;

    pub(super) fn enabled() -> Result<BTreeSet<Interface>> {
        let mut table: *mut MIB_IPINTERFACE_TABLE = std::ptr::null_mut();
        // SAFETY: initialized out pointer; a successful allocation is freed below.
        let status = unsafe { GetIpInterfaceTable(AF_UNSPEC, &mut table) };
        if status != 0 || table.is_null() {
            bail!("GetIpInterfaceTable failed: {status}");
        }
        // SAFETY: the SDK-defined trailing array has `NumEntries` rows, and the allocation stays
        // alive until it is freed after the rows were copied out.
        let interfaces = unsafe {
            let rows = std::slice::from_raw_parts(
                (*table).Table.as_ptr(),
                (*table).NumEntries as usize,
            );
            let interfaces = rows
                .iter()
                .filter(|row| row.WeakHostSend)
                .map(|row| Interface {
                    luid: row.InterfaceLuid.Value,
                    family: row.Family,
                })
                .collect();
            FreeMibTable(table.cast());
            interfaces
        };
        Ok(interfaces)
    }

    pub(super) fn enable(interface: Interface) -> Result<Restored> {
        set(interface, true)
    }

    pub(super) fn set(interface: Interface, enabled: bool) -> Result<Restored> {
        let mut row = MIB_IPINTERFACE_ROW::default();
        // SAFETY: `row` is a valid row. Initialize fills in the values that Set leaves unchanged,
        // so only weak host send is written, the same way sing-tun writes it.
        let status = unsafe {
            InitializeIpInterfaceEntry(&mut row);
            row.Family = interface.family;
            row.InterfaceLuid.Value = interface.luid;
            row.WeakHostSend = enabled;
            SetIpInterfaceEntry(&mut row)
        };
        match status {
            0 => Ok(Restored::Done),
            ERROR_FILE_NOT_FOUND | ERROR_NOT_FOUND => Ok(Restored::Gone),
            status => bail!("SetIpInterfaceEntry failed: {status}"),
        }
    }
}

#[cfg(all(test, windows, not(feature = "test")))]
mod real_core_tests;

#[cfg(test)]
mod tests {
    use super::*;

    const LAN: Interface = Interface { luid: 1, family: 2 };
    const WIFI: Interface = Interface { luid: 2, family: 23 };

    fn path(name: &str) -> PathBuf {
        // A directory of its own: writing the record makes the parent directory private.
        let root = std::env::temp_dir().join(format!("tono-weak-host-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root.join("weak-host-send.json")
    }

    async fn recorded(path: &Path) -> BTreeSet<Interface> {
        let record: Record = crate::core::desired::read_json_or_default(path).await.unwrap();
        record.interfaces
    }

    #[tokio::test]
    async fn a_respawn_does_not_lose_what_the_previous_core_turned_off() -> Result<()> {
        let path = path("respawn");
        remember(&path, BTreeSet::from([LAN])).await?;
        // The first Core turned LAN off, so the respawn no longer sees it.
        remember(&path, BTreeSet::from([WIFI])).await?;
        assert_eq!(recorded(&path).await, BTreeSet::from([LAN, WIFI]));
        restore(&path, |_| Ok(Restored::Done)).await?;
        assert!(!path.exists());
        Ok(())
    }

    #[tokio::test]
    async fn only_an_interface_that_failed_to_restore_stays_recorded() -> Result<()> {
        let path = path("partial");
        let gone = Interface { luid: 3, family: 2 };
        remember(&path, BTreeSet::from([LAN, WIFI, gone])).await?;
        restore(&path, |interface| match interface.luid {
            1 => Ok(Restored::Done),
            3 => Ok(Restored::Gone),
            _ => anyhow::bail!("refused"),
        })
        .await?;
        assert_eq!(recorded(&path).await, BTreeSet::from([WIFI]));
        restore(&path, |_| Ok(Restored::Done)).await?;
        assert!(!path.exists());
        Ok(())
    }

    #[tokio::test]
    async fn nothing_enabled_writes_nothing() -> Result<()> {
        let path = path("empty");
        remember(&path, BTreeSet::new()).await?;
        assert!(!path.exists());
        restore(&path, |_| anyhow::bail!("nothing may be restored")).await
    }

    /// The real API on the loopback interface, left as it was found. Needs an administrator, as
    /// the hosted Windows runner is.
    #[cfg(windows)]
    #[test]
    fn windows_turns_weak_host_send_off_and_back_on() -> Result<()> {
        use windows_sys::Win32::NetworkManagement::IpHelper::ConvertInterfaceIndexToLuid;
        use windows_sys::Win32::NetworkManagement::Ndis::NET_LUID_LH;
        use windows_sys::Win32::Networking::WinSock::{AF_INET, AF_INET6};

        let mut luid = NET_LUID_LH::default();
        // Interface index 1 is the software loopback.
        // SAFETY: valid out pointer.
        assert_eq!(unsafe { ConvertInterfaceIndexToLuid(1, &mut luid) }, 0);
        for family in [AF_INET, AF_INET6] {
            let loopback = Interface { luid: unsafe { luid.Value }, family };
            let original = native::enabled()?.contains(&loopback);
            native::set(loopback, false)?;
            let off = !native::enabled()?.contains(&loopback);
            native::enable(loopback)?;
            let on = native::enabled()?.contains(&loopback);
            native::set(loopback, original)?;
            assert!(off && on, "family {family}: off={off} on={on}");
        }
        Ok(())
    }
}
