use crate::core::process::{
    process_identity, sweep_orphan_core_processes, terminate_process_if_identity_matches,
};
use crate::core::runtime::{
    cleanup_core_socket, is_core_socket_reachable, read_core_runtime_record,
    remove_core_runtime_record,
};
use anyhow::{Context as _, Result};
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::Mutex;
use tracing::{info, warn};

static STARTUP_RECONCILED: AtomicBool = AtomicBool::new(cfg!(feature = "test"));
/// Serializes reconciliation runs so a retry from a start attempt can never overlap another pass.
static RECONCILE_RUNNING: Mutex<()> = Mutex::const_new(());

pub(super) async fn ensure_startup_reconciled() -> Result<()> {
    if STARTUP_RECONCILED.load(Ordering::Acquire) {
        return Ok(());
    }
    // A transient reconciliation failure at service startup must not block every core start
    // until the service restarts; retry it here before this start is allowed to proceed.
    reconcile_service_startup()
        .await
        .context("core startup reconciliation has not completed")
}

pub async fn reconcile_service_startup() -> Result<()> {
    let _running = RECONCILE_RUNNING.lock().await;
    STARTUP_RECONCILED.store(false, Ordering::Release);
    info!("Running service startup reconciliation");

    let record = read_core_runtime_record().await?;
    if let Some(record) = record.as_ref() {
        let current_identity = process_identity(record.pid)?;
        let terminated = if current_identity.as_ref() == Some(&record.identity) {
            warn!(
                "Found verified previous core process {} during startup; stopping it before supervision resumes",
                record.pid
            );
            terminate_process_if_identity_matches(record.pid, &record.identity).await?
        } else {
            false
        };
        if terminated {
            cleanup_core_socket(&record.ipc_path).await;
            remove_core_runtime_record().await;
        } else {
            if let Some(current_identity) = current_identity {
                warn!(
                    "Runtime PID {} is no longer verified as the previous core ({:?}); leaving it untouched",
                    record.pid, current_identity
                );
            }
            if !is_core_socket_reachable(&record.ipc_path).await {
                info!(
                    "Cleaning stale core socket from dead process: {}",
                    record.ipc_path
                );
                cleanup_core_socket(&record.ipc_path).await;
            } else {
                warn!(
                    "Core runtime PID {} is dead but socket {} is reachable; leaving socket untouched",
                    record.pid, record.ipc_path
                );
            }

            remove_core_runtime_record().await;
        }
    }

    // The record-based cleanup above only ever reaches the one PID the record names, and only
    // while its identity still matches. Anything else running Tono's installed core image — a
    // core whose record was deleted after an identity mismatch on an earlier boot, or one spawned
    // by a previous service instance or channel — is an orphan only this path sweep can see, and
    // it would go on holding the fixed DNS listener and TUN device against every restored core.
    // The recorded PID stays vouched for: whatever now holds it was deliberately left alone above.
    let exempt: &[u32] = match record.as_ref() {
        Some(record) => std::slice::from_ref(&record.pid),
        None => &[],
    };
    // `exempt` already contains the startup record PID. Do not re-read a record that was removed
    // above: on later prepare passes an inactive record must not become a permanent exemption.
    sweep_orphan_core_processes(exempt, false).await?;
    // A previous Service instance may have died before it could do this.
    crate::core::weak_host::restore_after_core_exit().await;

    STARTUP_RECONCILED.store(true, Ordering::Release);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{STARTUP_RECONCILED, ensure_startup_reconciled};
    use serial_test::serial;
    use std::sync::atomic::Ordering;

    #[tokio::test]
    #[serial]
    async fn failed_startup_reconciliation_is_retried_by_the_start_gate() -> anyhow::Result<()> {
        crate::core::runtime::remove_core_runtime_record().await;
        STARTUP_RECONCILED.store(false, Ordering::Release);

        ensure_startup_reconciled().await?;

        assert!(STARTUP_RECONCILED.load(Ordering::Acquire));
        Ok(())
    }
}
