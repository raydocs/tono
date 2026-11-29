use super::*;
use crate::core::structure::{KillSwitchConfig, ProxyEndpoint, ProxyProtocol};
use serial_test::serial;

#[test]
fn a_lost_committed_direct_lease_releases_unless_the_kill_switch_is_strict() {
    let expired = "committed DIRECT heartbeat lease expired after App/session liveness was lost";
    assert!(committed_direct_lease_failure_releases(expired, false));
    assert!(!committed_direct_lease_failure_releases(expired, true));
    assert!(!committed_direct_lease_failure_releases(
        "pending DIRECT endpoints expired before App finalization",
        false,
    ));
}

/// Stop is accepted while startup can still be inside DNS restore, and an
/// unverified retirement can run that restore again. The posted hint is
/// shorter than those two budgets, so the checkpoint has to be refreshed
/// inside a single budget.
#[test]
fn scm_stop_hint_refreshes_before_a_dns_restore_can_outlive_it() {
    assert!(
        SCM_STOP_WAIT_HINT < DNS_RESTORE_TIMEOUT.saturating_mul(2),
        "one wait hint cannot cover startup restore plus unverified retirement"
    );
    assert!(SCM_STOP_HINT_REFRESH < DNS_RESTORE_TIMEOUT);
    assert!(SCM_STOP_HINT_REFRESH < SCM_STOP_WAIT_HINT);
    assert!(stop_pending_refresh_due(SCM_STOP_HINT_REFRESH));
    assert!(!stop_pending_refresh_due(
        SCM_STOP_HINT_REFRESH - std::time::Duration::from_secs(1)
    ));
}

/// Scoped failure seams: reset even when an assertion panics so the serial suite cannot be
/// poisoned for every later WFP/persistence test.
struct SimulatedStateFailures;

impl SimulatedStateFailures {
    fn arm_strict_clear() -> Self {
        intent::TEST_STRICT_CLEAR_FAILURE.store(true, Ordering::Relaxed);
        Self
    }

    fn arm_removal() -> Self {
        TEST_REMOVE_FAILURE.store(true, Ordering::Relaxed);
        Self
    }

    fn arm(persist: bool, install: bool) -> Self {
        TEST_PERSIST_ATTEMPTS.store(0, Ordering::Relaxed);
        TEST_INSTALL_ATTEMPTS.store(0, Ordering::Relaxed);
        TEST_PERSIST_FAILURE.store(persist, Ordering::Relaxed);
        TEST_INSTALL_FAILURE.store(install, Ordering::Relaxed);
        TEST_AMBIGUOUS_INSTALL_FAILURE.store(false, Ordering::Relaxed);
        Self
    }

    fn arm_ambiguous_install() -> Self {
        TEST_PERSIST_ATTEMPTS.store(0, Ordering::Relaxed);
        TEST_INSTALL_ATTEMPTS.store(0, Ordering::Relaxed);
        TEST_PERSIST_FAILURE.store(false, Ordering::Relaxed);
        TEST_INSTALL_FAILURE.store(false, Ordering::Relaxed);
        TEST_AMBIGUOUS_INSTALL_FAILURE.store(true, Ordering::Relaxed);
        Self
    }
}

impl Drop for SimulatedStateFailures {
    fn drop(&mut self) {
        intent::TEST_STRICT_CLEAR_FAILURE.store(false, Ordering::Relaxed);
        TEST_REMOVE_FAILURE.store(false, Ordering::Relaxed);
        TEST_PERSIST_FAILURE.store(false, Ordering::Relaxed);
        TEST_INSTALL_FAILURE.store(false, Ordering::Relaxed);
        TEST_AMBIGUOUS_INSTALL_FAILURE.store(false, Ordering::Relaxed);
    }
}

fn test_config() -> KillSwitchConfig {
    KillSwitchConfig {
        tunnel_interface: "Tono".to_owned(),
        proxy_endpoints: vec![ProxyEndpoint {
            ip: "8.8.8.8".to_owned(),
            port: 443,
            protocol: ProxyProtocol::Tcp,
        }],
        bootstrap_api_hosts: vec!["1.1.1.1".to_owned()],
        direct_endpoints: Vec::new(),
        ai_home_scoped: false,
    }
}

fn test_config_with_direct() -> KillSwitchConfig {
    KillSwitchConfig {
        direct_endpoints: vec![
            ProxyEndpoint {
                ip: "9.0.0.9".to_owned(),
                port: 443,
                protocol: ProxyProtocol::Tcp,
            },
            ProxyEndpoint {
                ip: "9.0.0.10".to_owned(),
                port: 8000,
                protocol: ProxyProtocol::Udp,
            },
        ],
        ..test_config()
    }
}

/// What a watchdog tick renders for this session right now.
async fn render(armed: &Armed) -> RuleConfig {
    rule_config_rendering(armed, current_core_instance().await)
}

fn dns_snapshot_path() -> PathBuf {
    crate::service_paths()
        .persistent_state_dir()
        .join("protected-dns.json")
}

fn valid_intent(mode: KillSwitchStatusMode, wanted: bool) -> IntentRecord {
    IntentRecord {
        wanted,
        mode,
        // Existing tests use this as an established-session fixture; migration behavior is
        // covered separately with JSON that omits the field.
        verified: Some(true),
        tunnel_interface: "Tono".to_owned(),
        app_path: "/opt/tono/mihomo".to_owned(),
        endpoints: test_config().proxy_endpoints,
        api_host_ips: vec!["1.1.1.1".to_owned()],
        updated_at: 1,
        owner_key: None,
        strict_kill_switch: false,
        strict_contract: None,
        reconnect_after_release: false,
        reconnect_owner_key: None,
        apply_narrow_after_release: None,
        ai_home_scoped: false,
    }
}

#[test]
fn legacy_verification_migration_depends_on_mode() {
    for (mode, expected) in [
        (KillSwitchStatusMode::Locked, true),
        (KillSwitchStatusMode::Blocked, false),
        (KillSwitchStatusMode::Bootstrap, false),
    ] {
        let mut value = serde_json::to_value(valid_intent(mode, true)).unwrap();
        value.as_object_mut().unwrap().remove("verified");
        let intent: IntentRecord = serde_json::from_value(value).unwrap();
        assert_eq!(intent.verified, None);
        assert_eq!(intent.is_verified(), expected, "{mode:?}");
    }
}

#[tokio::test]
#[serial]
async fn a_failed_arm_keeps_the_existing_secondary_ai_hold() -> Result<()> {
    cleanup().await;
    crate::core::selective_layer::finish_release(true).await;
    let failures = SimulatedStateFailures::arm(false, true);

    arm_bootstrap(&test_config(), "/opt/tono/mihomo", "owner-alice")
        .await
        .expect_err("the live WFP installation fails");
    assert!(
        crate::core::selective_layer::test_hold_active(),
        "a failed replacement barrier must not remove the existing AI hold"
    );

    drop(failures);
    arm_bootstrap(&test_config(), "/opt/tono/mihomo", "owner-alice").await?;
    assert!(status().await.wanted);
    assert!(
        !crate::core::selective_layer::test_hold_active(),
        "a successful replacement removes the sinkhole so tunnel DNS can work"
    );
    cleanup().await;
    Ok(())
}

#[tokio::test]
#[serial]
async fn fresh_arm_releases_after_app_verification_never_arrives() -> Result<()> {
    cleanup().await;
    arm_bootstrap(&test_config(), "/opt/tono/mihomo", "owner-alice").await?;
    assert_eq!(
        reconcile_wanted_core_window_unlocked().await?,
        WantedCoreWindow::Keep,
        "StartClash must have time to publish Core after arming"
    );
    let deadline = *WANTED_CORE_DEADLINE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let deadline = deadline.expect("a fresh arm must bound an interrupted Connect");
    assert!(
        deadline > std::time::Instant::now() + std::time::Duration::from_secs(310),
        "the service must allow the App's complete cold-connect budget"
    );
    // StartClash completed, but the App died before the separate Lock/MarkVerified IPCs.
    let owner = crate::core::auth::AuthenticatedOwner {
        key: "owner-alice".to_owned(),
        identity: crate::OwnerIdentity::Unix { uid: 97005, gid: 20 },
        app_data_root: std::env::temp_dir(),
        peer_pid: None,
        peer_session_id: None,
    };
    crate::core::desired::persist_owner_core_started(&owner, &crate::ClashConfig::default())
        .await?;
    crate::core::desired::persist_active_owner(&owner).await?;
    crate::core::manager::set_running_core_identity_for_kill_switch_tests(Some((4242, 1)))
        .await;
    assert_eq!(
        reconcile_wanted_core_window_unlocked().await?,
        WantedCoreWindow::Keep
    );
    *WANTED_CORE_DEADLINE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(std::time::Instant::now());
    spawn_windows_kill_switch_watchdog();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let intent = tokio::fs::read(intent_path()).await.ok()
                .and_then(|bytes| serde_json::from_slice::<IntentRecord>(&bytes).ok());
            if !status().await.wanted
                && crate::core::selective_layer::test_hold_active()
                && intent.is_some_and(|intent| !intent.wanted && intent.reconnect_after_release)
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the watchdog must retire an abandoned Connect");
    assert!(current_core_instance().await.is_none(), "Core must stop before WFP opens");
    assert!(!crate::core::desired::load_owner_desired_state(&owner.key).await?.core_should_be_running);
    assert!(crate::core::desired::load_active_owner().await?.is_none());
    assert!(crate::core::selective_layer::test_hold_active());
    let intent: IntentRecord = serde_json::from_slice(&tokio::fs::read(intent_path()).await?)?;
    assert!(!intent.wanted);
    assert!(intent.reconnect_after_release);
    assert!(lock(None).await.is_err(), "a late Lock cannot revive the expired arm");
    tokio::fs::remove_file(crate::service_paths().for_owner_key(&owner.key).desired_state_path()).await?;
    cleanup().await;
    Ok(())
}

#[tokio::test]
#[serial]
async fn automatic_pending_update_disconnect_retains_the_ai_hold() -> Result<()> {
    cleanup().await;
    locked_direct_test_session().await?;
    let request = crate::update_wire::UpdateRequest::disconnect(true, None);
    let wire = serde_json::to_vec(&request)?;
    let received: crate::update_wire::UpdateRequest = serde_json::from_slice(&wire)?;
    let released = release_for_update_disconnect(received.applies_narrow_on_disconnect()).await?;
    let ai_held = crate::core::selective_layer::test_hold_active();
    cleanup().await;
    assert!(!released.wanted, "automatic failed-update cleanup must release general traffic");
    assert!(ai_held, "pending-update dispatch must not lose automatic cleanup's AI hold");
    Ok(())
}

#[tokio::test]
#[serial]
async fn automatic_pending_update_disconnect_preserves_strict_protection() -> Result<()> {
    cleanup().await;
    locked_direct_test_session().await?;
    armed_guard().as_mut().unwrap().intent.strict_kill_switch = true;
    let result = release_for_update_disconnect(true).await;
    let wanted = status().await.wanted;
    cleanup().await;
    assert!(result.is_err(), "automatic cleanup cannot release strict protection");
    assert!(wanted);
    Ok(())
}

#[tokio::test]
#[serial]
async fn fresh_arm_verification_retires_the_connect_deadline() -> Result<()> {
    cleanup().await;
    arm_bootstrap(&test_config(), "/opt/tono/mihomo", "owner-alice").await?;
    crate::core::manager::set_running_core_identity_for_kill_switch_tests(Some((4242, 1)))
        .await;
    lock(None).await?;
    assert!(WANTED_CORE_DEADLINE.lock().unwrap_or_else(std::sync::PoisonError::into_inner).is_some());
    mark_verified("owner-alice").await?;
    assert!(WANTED_CORE_DEADLINE.lock().unwrap_or_else(std::sync::PoisonError::into_inner).is_none());
    // A reconnect inherits verified=true, but still needs its own App proof.
    arm_bootstrap(&test_config(), "/opt/tono/mihomo", "owner-alice").await?;
    lock(None).await?;
    assert!(WANTED_CORE_DEADLINE.lock().unwrap_or_else(std::sync::PoisonError::into_inner).is_some());
    mark_verified("owner-alice").await?;
    assert!(WANTED_CORE_DEADLINE.lock().unwrap_or_else(std::sync::PoisonError::into_inner).is_none());
    assert!(status().await.wanted);
    cleanup().await;
    Ok(())
}

#[tokio::test]
#[serial]
async fn inherited_verification_cannot_acknowledge_a_fresh_arm() -> Result<()> {
    cleanup().await;
    arm_bootstrap(&test_config(), "/opt/tono/mihomo", "owner-alice").await?;
    crate::core::manager::set_running_core_identity_for_kill_switch_tests(Some((4242, 1)))
        .await;
    lock(None).await?;
    mark_verified("owner-alice").await?;
    assert!(status().await.verified);

    // The new arm retains durable reconnect evidence, but no new MarkVerified arrived.
    arm_bootstrap(&test_config(), "/opt/tono/mihomo", "owner-alice").await?;
    lock(None).await?;
    assert!(armed_guard().as_ref().unwrap().intent.is_verified());
    let readback = status().await;
    assert!(readback.wanted && readback.tunnel_permit_rendered);
    assert_eq!(readback.mode, KillSwitchStatusMode::Locked);
    assert!(!readback.verified, "a lost request cannot be acknowledged by its predecessor's proof");
    assert!(FRESH_ARM_PROOF_PENDING.load(Ordering::Acquire));

    mark_verified("owner-alice").await?;
    assert!(status().await.verified, "a lost reply can still be acknowledged by fresh proof");
    assert!(!FRESH_ARM_PROOF_PENDING.load(Ordering::Acquire));
    cleanup().await;
    Ok(())
}

#[tokio::test]
#[serial]
async fn fresh_arm_expiry_cannot_retire_a_successor_connect() -> Result<()> {
    cleanup().await;
    arm_bootstrap(&test_config(), "/opt/tono/mihomo", "owner-alice").await?;
    let expired_epoch = FRESH_ARM_EPOCH.load(Ordering::Acquire);
    *WANTED_CORE_DEADLINE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(std::time::Instant::now());
    assert!(expired_fresh_arm_owner(expired_epoch).is_some());
    // The old expiry queued for lifecycle while a successor Connect acquired it first.
    arm_bootstrap(&test_config(), "/opt/tono/mihomo", "owner-alice").await?;
    crate::core::manager::set_running_core_identity_for_kill_switch_tests(Some((4243, 2)))
        .await;
    crate::core::server::retire_expired_fresh_arm(expired_epoch).await?;
    assert!(status().await.wanted);
    assert_eq!(current_core_instance().await, Some(CoreInstance { pid: 4243, generation: 2 }));
    assert!(!crate::core::selective_layer::test_hold_active());
    cleanup().await;
    Ok(())
}

#[tokio::test]
#[serial]
async fn update_held_startup_barrier_releases_with_the_ai_hold() -> Result<()> {
    cleanup().await;
    arm_bootstrap(&test_config(), "/opt/tono/mihomo", "owner-alice").await?;
    // As restored at Service start: unverified, no core window, held by a pending update
    // whose executor is gone (#1292).
    clear_wanted_core_window();
    STARTUP_UNVERIFIED_BARRIER.store(true, Ordering::Release);
    STARTUP_SETTLED.store(true, Ordering::Release);
    let (withdrawn, fenced, released) = {
        let _operation = WFP_OPERATION.lock().await;
        owe_update_held_startup_release_unlocked(|| true);
        // A recovery owner registered before the removal attempt: the expiry is withdrawn.
        owe_update_held_startup_release_unlocked(|| false);
        let withdrawn = reconcile_wanted_core_window_unlocked().await;
        let kept = status().await.wanted;
        // The re-check under the store fence no longer owes it: this attempt aborts.
        owe_update_held_startup_release_unlocked(|| true);
        *TEST_UPDATE_FENCE_OWED.lock().unwrap() = Some(false);
        let fenced =
            reconcile_wanted_core_window_unlocked().await.is_err() && status().await.wanted;
        *TEST_UPDATE_FENCE_OWED.lock().unwrap() = Some(true);
        (
            withdrawn.map(|_| kept),
            fenced,
            reconcile_wanted_core_window_unlocked().await,
        )
    };
    *TEST_UPDATE_FENCE_OWED.lock().unwrap() = None;
    let wanted = status().await.wanted;
    let held = crate::core::selective_layer::test_hold_active();
    STARTUP_UNVERIFIED_BARRIER.store(false, Ordering::Release);
    cleanup().await;

    assert!(withdrawn?, "a release no longer owed must not remove WFP");
    assert!(fenced, "a fence that no longer owes the release keeps WFP");
    released?;
    assert!(
        !wanted,
        "an update-held barrier must not leave a non-strict machine Blocked"
    );
    assert!(held, "the release keeps AI blocked");
    Ok(())
}

#[tokio::test]
#[serial]
async fn fresh_arm_expiry_releases_when_another_owner_holds_the_core_record() -> Result<()> {
    cleanup().await;
    arm_bootstrap(&test_config(), "/opt/tono/mihomo", "owner-alice").await?;
    let bob = crate::core::auth::AuthenticatedOwner {
        key: "owner-bob".to_owned(),
        identity: crate::OwnerIdentity::Unix { uid: 97_011, gid: 20 },
        app_data_root: std::env::temp_dir(),
        peer_pid: None,
        peer_session_id: None,
    };
    crate::core::desired::persist_active_owner(&bob).await?;
    crate::core::manager::set_running_core_identity_for_kill_switch_tests(Some((4251, 1)))
        .await;
    *WANTED_CORE_DEADLINE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(std::time::Instant::now());

    let retired = crate::core::server::retire_expired_fresh_arm(FRESH_ARM_EPOCH.load(Ordering::Acquire)).await;
    let wanted = status().await.wanted;
    let held = crate::core::selective_layer::test_hold_active();
    let core = current_core_instance().await;
    let active = crate::core::desired::load_active_owner().await?;
    crate::core::desired::clear_active_owner().await?;
    cleanup().await;

    retired?;
    assert!(!wanted, "an expired arm must not stay Blocked over a foreign owner record");
    assert!(held, "the release keeps AI blocked");
    assert_eq!(core, Some(CoreInstance { pid: 4251, generation: 1 }), "another owner's Core is not stopped");
    assert_eq!(active.map(|owner| owner.owner_key).as_deref(), Some("owner-bob"));
    Ok(())
}

#[tokio::test]
#[serial]
async fn fresh_arm_expiry_releases_when_the_run_intent_cannot_be_retired() -> Result<()> {
    cleanup().await;
    arm_bootstrap(&test_config(), "/opt/tono/mihomo", "owner-alice").await?;
    // A directory where the desired-state file belongs: every read and write of it fails,
    // like a persistent ProgramData ACL or AV-handle failure.
    let desired = crate::core::paths::service_paths()
        .for_owner_key("owner-alice")
        .desired_state_path();
    tokio::fs::create_dir_all(&desired).await?;
    let alice = crate::core::auth::AuthenticatedOwner {
        key: "owner-alice".to_owned(),
        identity: crate::OwnerIdentity::Unix {
            uid: 97_013,
            gid: 20,
        },
        app_data_root: std::env::temp_dir(),
        peer_pid: None,
        peer_session_id: None,
    };
    crate::core::desired::persist_active_owner(&alice).await?;
    *WANTED_CORE_DEADLINE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(std::time::Instant::now());

    // The intent store fails too, so the release cannot write its tombstone.
    let failures = SimulatedStateFailures::arm(true, false);
    let retired =
        crate::core::server::retire_expired_fresh_arm(FRESH_ARM_EPOCH.load(Ordering::Acquire))
            .await;
    let wanted = status().await.wanted;
    let held = crate::core::selective_layer::test_hold_active();
    drop(failures);
    // The fault clears and the Service restarts in the same boot.
    let restarted = restore_on_service_start().await;
    let wanted_after_restart = status().await.wanted;
    let active = crate::core::desired::load_active_owner().await;
    let _ = crate::core::desired::clear_active_owner().await;
    tokio::fs::remove_dir_all(&desired).await?;
    cleanup().await;

    assert!(
        retired.is_err(),
        "the unwritten tombstone is still reported: {retired:?}"
    );
    assert!(
        !wanted,
        "a stopped abandoned Connect must not stay Blocked on a run-intent write failure"
    );
    assert!(held, "the release keeps AI blocked");
    restarted?;
    assert!(
        !wanted_after_restart,
        "a same-boot restart must not restore the retired session's barrier"
    );
    assert!(
        active?.is_none(),
        "the active owner is cleared even though the run intent could not be written"
    );
    Ok(())
}

#[tokio::test]
#[serial]
async fn fresh_arm_deadline_preserves_explicit_strict_protection() -> Result<()> {
    cleanup().await;
    arm_bootstrap(&test_config(), "/opt/tono/mihomo", "owner-alice").await?;
    armed_guard().as_mut().unwrap().intent.strict_kill_switch = true;
    *WANTED_CORE_DEADLINE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(std::time::Instant::now());
    assert_eq!(
        reconcile_wanted_core_window_unlocked().await?,
        WantedCoreWindow::Keep
    );
    assert!(status().await.wanted);
    cleanup().await;
    Ok(())
}

#[tokio::test]
#[serial]
async fn exhausted_core_notification_cannot_expire_a_successor_arm() -> Result<()> {
    cleanup().await;
    arm_bootstrap(&test_config(), "/opt/tono/mihomo", "owner-alice").await?;
    let exhausted_epoch = core_arm_epoch();
    arm_bootstrap(&test_config(), "/opt/tono/mihomo", "owner-alice").await?;
    let successor_deadline = *WANTED_CORE_DEADLINE.lock().unwrap();
    note_core_recovery_exhausted(exhausted_epoch).await;
    assert_eq!(*WANTED_CORE_DEADLINE.lock().unwrap(), successor_deadline);
    assert!(expired_fresh_arm_owner(core_arm_epoch()).is_none());
    assert!(status().await.wanted);
    cleanup().await;
    Ok(())
}

#[tokio::test]
#[serial]
async fn exhausted_core_notification_preserves_explicit_strict_protection() -> Result<()> {
    cleanup().await;
    arm_bootstrap(&test_config(), "/opt/tono/mihomo", "owner-alice").await?;
    armed_guard().as_mut().unwrap().intent.strict_kill_switch = true;
    clear_wanted_core_window();
    note_core_recovery_exhausted(core_arm_epoch()).await;
    assert!(WANTED_CORE_DEADLINE.lock().unwrap().is_none());
    assert!(status().await.wanted);
    cleanup().await;
    Ok(())
}

#[tokio::test]
#[serial]
async fn arm_inherits_verification_only_for_same_owner() -> Result<()> {
    cleanup().await;
    locked_direct_test_session().await?;
    mark_verified("owner-alice").await?;
    arm_bootstrap(&test_config(), "/opt/tono/mihomo", "owner-alice").await?;
    assert!(ARMED.lock().unwrap().as_ref().unwrap().intent.is_verified());
    TEST_OWNER_SIGNED_OUT.store(true, Ordering::Relaxed);
    arm_bootstrap(&test_config(), "/opt/tono/mihomo", "owner-bob").await?;
    assert!(!ARMED.lock().unwrap().as_ref().unwrap().intent.is_verified());
    cleanup().await;
    Ok(())
}

#[tokio::test]
#[serial]
async fn mark_verified_requires_locked_matching_owner_and_is_idempotent() -> Result<()> {
    cleanup().await;
    arm_bootstrap(&test_config(), "/opt/tono/mihomo", "owner-alice").await?;
    assert!(mark_verified("owner-alice").await.is_err());
    crate::core::manager::set_running_core_identity_for_kill_switch_tests(Some((4242, 1)))
        .await;
    lock(None).await?;
    assert!(mark_verified("owner-bob").await.is_err());
    mark_verified("owner-alice").await?;
    mark_verified("owner-alice").await?;
    assert!(ARMED.lock().unwrap().as_ref().unwrap().intent.is_verified());
    cleanup().await;
    Ok(())
}

#[tokio::test]
#[serial]
async fn mark_verified_recovers_a_poisoned_armed_lock() -> Result<()> {
    cleanup().await;
    arm_bootstrap(&test_config(), "/opt/tono/mihomo", "owner-alice").await?;
    crate::core::manager::set_running_core_identity_for_kill_switch_tests(Some((4242, 1)))
        .await;
    lock(None).await?;

    struct ClearPoison;
    impl Drop for ClearPoison {
        fn drop(&mut self) {
            ARMED.clear_poison();
        }
    }
    let poison = ClearPoison;
    assert!(
        std::thread::spawn(|| {
            let _armed = ARMED.lock().unwrap();
            panic!("simulate a panic while holding ARMED");
        })
        .join()
        .is_err()
    );
    assert!(ARMED.is_poisoned());

    mark_verified("owner-alice").await?;

    assert!(armed_guard().as_ref().unwrap().intent.is_verified());
    let persisted: IntentRecord =
        serde_json::from_slice(&tokio::fs::read(intent_path()).await?)?;
    assert_eq!(persisted.verified, Some(true));
    assert_eq!(persisted.owner_key.as_deref(), Some("owner-alice"));
    drop(poison);
    cleanup().await;
    Ok(())
}

/// A corrupt snapshot only refuses a restore while the machine is still resolving through
/// the loopback core; off Windows that answer comes from a test hook, so tests that mean
/// "restore is unprovable" must say so explicitly.
fn simulate_machine_still_on_loopback_dns() {
    crate::core::dns::test_hooks::set_live_dns_on_loopback(true);
}

async fn assert_disarmed_tombstone_present() -> Result<()> {
    let intent: IntentRecord = serde_json::from_slice(&tokio::fs::read(intent_path()).await?)?;
    assert!(
        !intent.wanted,
        "explicit release must leave wanted=false evidence"
    );
    assert!(intent.owner_key.is_none());
    assert!(intent.endpoints.is_empty());
    Ok(())
}

async fn cleanup() {
    crate::core::selective_layer::remove().await;
    TEST_INTERRUPT_RELEASE_FOLLOW_UP.store(false, Ordering::SeqCst);
    AI_HOLD_UNCONFIRMED_BEFORE_RELEASE.store(false, Ordering::SeqCst);
    *RELEASE_DEADLINE.lock().unwrap() = None;
    *RELEASE_AI_HOLD_NOTE.lock().unwrap() = None;
    TEST_REMOVE_FAILURE.store(false, Ordering::Relaxed);
    TEST_REMOVE_ATTEMPTS.store(0, Ordering::Relaxed);
    TEST_RESIDUAL_FILTER_KEYS.lock().unwrap().clear();
    TEST_PERSIST_FAILURE.store(false, Ordering::Relaxed);
    TEST_INSTALL_FAILURE.store(false, Ordering::Relaxed);
    TEST_AMBIGUOUS_INSTALL_FAILURE.store(false, Ordering::Relaxed);
    TEST_INTENT_VERIFY_CORRUPT.store(false, Ordering::Relaxed);
    TEST_PERSIST_ATTEMPTS.store(0, Ordering::Relaxed);
    TEST_INSTALL_ATTEMPTS.store(0, Ordering::Relaxed);
    TEST_OWNER_SIGNED_OUT.store(false, Ordering::Relaxed);
    crate::core::dns::test_hooks::set_live_dns_on_loopback(false);
    crate::core::dns::test_hooks::release_parked_claim();
    crate::core::dns::test_hooks::clear_fault_hooks();
    crate::core::dns::test_hooks::set_protection_wanted(false);
    DNS_FALLBACK_IN_PROGRESS.store(false, Ordering::Release);
    STARTUP_RETIREMENT_OWES_DNS_FALLBACK.store(false, Ordering::Release);
    STARTUP_DNS_FALLBACK_WANTED.store(false, Ordering::Release);
    STARTUP_DNS_FALLBACK_OPEN.store(false, Ordering::Release);
    *TEST_RESIDUAL_PROBE.lock().unwrap() = None;
    crate::core::manager::set_running_core_identity_for_kill_switch_tests(None).await;
    *ARMED.lock().unwrap() = None;
    *LAST_ERROR.lock().unwrap() = None;
    *LAST_VERIFY.lock().unwrap() = None;
    RESTORE_WAS_LOCKED.store(false, Ordering::Release);
    RESTORED_BARRIER_UNPROVEN.store(false, Ordering::Release);
    clear_wanted_core_window();
    publish_reconnect(false, None);
    CRASH_TOMBSTONE_PENDING.store(false, Ordering::Release);
    CORE_REPLAY_EXPECTED.store(false, Ordering::Release);
    #[cfg(test)]
    TEST_CORE_STARTING.store(false, Ordering::Release);
    for path in [
        intent_path(),
        strict_recovery_path(),
        dns_snapshot_path(),
        crate::service_paths().active_owner_path(),
    ] {
        match tokio::fs::remove_file(path).await {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => panic!("test cleanup failed: {error}"),
        }
    }
}

#[tokio::test]
#[serial]
async fn restore_with_valid_wanted_intent_rearms_and_downgrades_locked() -> Result<()> {
    cleanup().await;
    TEST_CORE_STARTING.store(true, Ordering::Relaxed);
    let intent = valid_intent(KillSwitchStatusMode::Locked, true);
    atomic_write(&intent_path(), &serde_json::to_vec_pretty(&intent)?).await?;

    restore_on_service_start().await?;

    let armed = ARMED.lock().unwrap().clone().expect("must be re-armed");
    assert_eq!(
        armed.intent.mode,
        KillSwitchStatusMode::Blocked,
        "a persisted Locked mode downgrades to Blocked until lock runs again"
    );
    assert!(armed.tun_luid.is_none());
    // The downgrade is persisted too.
    let on_disk: IntentRecord = serde_json::from_slice(&tokio::fs::read(intent_path()).await?)?;
    assert_eq!(on_disk.mode, KillSwitchStatusMode::Blocked);
    assert_eq!(on_disk.verified, Some(true));
    assert!(status().await.wanted);
    cleanup().await;
    Ok(())
}

/// A restored verified wanted block is released at once when Core is neither
/// running nor starting. While Core is starting, it stays up only until
/// [`WANTED_CORE_PROOF_WINDOW`]. Needs real-hardware calibration of that cap.
#[tokio::test]
#[serial]
async fn wanted_session_releases_when_core_is_not_proven_in_time() -> Result<()> {
    assert_eq!(WANTED_CORE_PROOF_WINDOW, std::time::Duration::from_secs(30));
    assert_eq!(
        wanted_core_window_action(true, false, true, false),
        WantedCoreWindow::Keep,
        "an explicit strict kill switch keeps the restored block"
    );
    assert_eq!(
        wanted_core_window_action(false, false, false, false),
        WantedCoreWindow::Release,
        "a Core that is neither running nor starting is released immediately"
    );
    assert_eq!(
        wanted_core_window_action(false, true, false, false),
        WantedCoreWindow::Keep,
        "a starting Core keeps the block until the cap"
    );
    assert_eq!(
        wanted_core_window_action(false, true, true, false),
        WantedCoreWindow::Release
    );
    assert_eq!(
        wanted_core_window_action(false, true, true, true),
        WantedCoreWindow::Proven
    );
    assert!(!restored_connection_proven(
        false,
        true,
        KillSwitchStatusMode::Locked,
        true
    ));
    assert!(restored_connection_proven(
        true,
        true,
        KillSwitchStatusMode::Locked,
        true
    ));

    cleanup().await;
    let intent = valid_intent(KillSwitchStatusMode::Locked, true);
    atomic_write(&intent_path(), &serde_json::to_vec_pretty(&intent)?).await?;
    restore_on_service_start().await?;
    let released = status().await;
    assert!(
        !released.wanted,
        "no Core process and no replay releases before the cap"
    );
    assert!(released.reconnect_after_release);
    assert!(
        crate::core::selective_layer::test_hold_active(),
        "an unproven Core must leave AI destinations blocked after general traffic is released"
    );
    let on_disk: IntentRecord =
        serde_json::from_slice(&tokio::fs::read(intent_path()).await?)?;
    assert!(!on_disk.wanted);
    assert!(on_disk.reconnect_after_release);

    *ARMED.lock().unwrap() = None;
    RECONNECT_AFTER_RELEASE.store(false, Ordering::Release);
    restore_on_service_start().await?;
    assert!(!status().await.wanted);
    assert!(status().await.reconnect_after_release);
    assert!(
        tokio::fs::metadata(intent_path()).await.is_ok(),
        "the crash tombstone survives the next Service start"
    );

    cleanup().await;
    TEST_CORE_STARTING.store(true, Ordering::Relaxed);
    atomic_write(&intent_path(), &serde_json::to_vec_pretty(&intent)?).await?;
    restore_on_service_start().await?;
    assert!(status().await.wanted, "a starting Core keeps the block");
    let deadline = WANTED_CORE_DEADLINE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .expect("a starting restore arms the core-proof window");
    assert!(deadline > std::time::Instant::now());
    assert_eq!(
        reconcile_wanted_core_window_unlocked().await?,
        WantedCoreWindow::Keep
    );
    TEST_CORE_STARTING.store(false, Ordering::Relaxed);
    note_core_replay_finished().await?;
    assert!(
        !status().await.wanted,
        "replay that settled with no process releases before the cap"
    );
    assert!(status().await.reconnect_after_release);

    cleanup().await;
    TEST_CORE_STARTING.store(true, Ordering::Relaxed);
    atomic_write(&intent_path(), &serde_json::to_vec_pretty(&intent)?).await?;
    restore_on_service_start().await?;
    *WANTED_CORE_DEADLINE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) =
        Some(std::time::Instant::now() - std::time::Duration::from_secs(1));
    assert_eq!(
        reconcile_wanted_core_window_unlocked().await?,
        WantedCoreWindow::Release
    );
    assert!(!status().await.wanted);

    cleanup().await;
    let mut strict = valid_intent(KillSwitchStatusMode::Locked, true);
    strict.strict_kill_switch = true;
    atomic_write(&intent_path(), &serde_json::to_vec_pretty(&strict)?).await?;
    restore_on_service_start().await?;
    assert!(
        WANTED_CORE_DEADLINE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_none()
    );
    assert_eq!(
        reconcile_wanted_core_window_unlocked().await?,
        WantedCoreWindow::Keep
    );
    assert!(status().await.wanted, "strict keeps the block with no window");
    cleanup().await;
    Ok(())
}

#[tokio::test]
#[serial]
async fn startup_persist_failure_still_installs_and_publishes_blocked() -> Result<()> {
    cleanup().await;
    TEST_CORE_STARTING.store(true, Ordering::Relaxed);
    let intent = valid_intent(KillSwitchStatusMode::Locked, true);
    atomic_write(&intent_path(), &serde_json::to_vec_pretty(&intent)?).await?;

    let failures = SimulatedStateFailures::arm(true, false);
    let error = restore_on_service_start()
        .await
        .expect_err("the caller must still learn that durable reconciliation failed");
    assert!(
        format!("{error:#}").contains("persistent-state write failure"),
        "{error:#}"
    );
    assert_eq!(TEST_PERSIST_ATTEMPTS.load(Ordering::Relaxed), 1);
    assert_eq!(
        TEST_INSTALL_ATTEMPTS.load(Ordering::Relaxed),
        1,
        "a persistence failure must not skip the live Blocked install"
    );
    let blocked = armed_guard()
        .clone()
        .expect("watchdog must retain conservative startup state");
    assert_eq!(blocked.intent.mode, KillSwitchStatusMode::Blocked);
    assert!(blocked.direct_endpoints.is_empty());
    assert!(blocked.direct_reload.is_none());

    drop(failures);
    // The same published snapshot is sufficient for the watchdog's next healthy repair.
    install_unlocked(&blocked).await?;
    cleanup().await;
    Ok(())
}

#[tokio::test]
#[serial]
async fn startup_install_failure_still_persists_and_arms_watchdog_state() -> Result<()> {
    cleanup().await;
    TEST_CORE_STARTING.store(true, Ordering::Relaxed);
    let intent = valid_intent(KillSwitchStatusMode::Locked, true);
    atomic_write(&intent_path(), &serde_json::to_vec_pretty(&intent)?).await?;

    let failures = SimulatedStateFailures::arm(false, true);
    let error = restore_on_service_start()
        .await
        .expect_err("an unproved live Blocked set must be reported");
    assert!(
        format!("{error:#}").contains("WFP install failure"),
        "{error:#}"
    );
    assert_eq!(TEST_INSTALL_ATTEMPTS.load(Ordering::Relaxed), 1);
    assert_eq!(
        TEST_PERSIST_ATTEMPTS.load(Ordering::Relaxed),
        1,
        "a live install failure must not skip durable Blocked persistence"
    );
    let blocked = armed_guard()
        .clone()
        .expect("failed startup install must leave watchdog state armed");
    assert_eq!(blocked.intent.mode, KillSwitchStatusMode::Blocked);
    let on_disk: IntentRecord = serde_json::from_slice(&tokio::fs::read(intent_path()).await?)?;
    assert_eq!(on_disk.mode, KillSwitchStatusMode::Blocked);

    crate::core::manager::set_running_core_identity_for_kill_switch_tests(Some((4242, 99)))
        .await;
    retract_direct_before_core_replacement()
        .await
        .expect_err("replacement spawn must remain refused until exact Blocked succeeds");
    assert_eq!(
        TEST_INSTALL_ATTEMPTS.load(Ordering::Relaxed),
        2,
        "the pre-spawn barrier must retry despite an empty restored DIRECT receipt"
    );
    assert!(
        crate::core::manager::security_core_instance_snapshot().is_none(),
        "failed narrowing still freezes Core identity before returning"
    );

    drop(failures);
    install_unlocked(&blocked).await?;
    cleanup().await;
    Ok(())
}

#[tokio::test]
#[serial]
async fn startup_double_failure_reports_both_and_keeps_conservative_state() -> Result<()> {
    cleanup().await;
    TEST_CORE_STARTING.store(true, Ordering::Relaxed);
    let intent = valid_intent(KillSwitchStatusMode::Locked, true);
    atomic_write(&intent_path(), &serde_json::to_vec_pretty(&intent)?).await?;

    let failures = SimulatedStateFailures::arm(true, true);
    let error = restore_on_service_start()
        .await
        .expect_err("neither failed proof may be hidden");
    let message = format!("{error:#}");
    assert!(
        message.contains("persistent-state write failure"),
        "{message}"
    );
    assert!(message.contains("WFP install failure"), "{message}");
    assert_eq!(TEST_PERSIST_ATTEMPTS.load(Ordering::Relaxed), 1);
    assert_eq!(TEST_INSTALL_ATTEMPTS.load(Ordering::Relaxed), 1);
    let blocked = armed_guard()
        .clone()
        .expect("even a double failure must arm watchdog reconciliation");
    assert_eq!(blocked.intent.mode, KillSwitchStatusMode::Blocked);
    assert!(blocked.direct_endpoints.is_empty());

    drop(failures);
    install_unlocked(&blocked).await?;
    cleanup().await;
    Ok(())
}

#[tokio::test]
#[serial]
async fn legacy_locked_migration_stays_verified_across_a_second_restart() -> Result<()> {
    cleanup().await;
    // The migration is about a session Core may still return to, not the idle release.
    TEST_CORE_STARTING.store(true, Ordering::Relaxed);
    let mut value = serde_json::to_value(valid_intent(KillSwitchStatusMode::Locked, true))?;
    value.as_object_mut().unwrap().remove("verified");
    atomic_write(&intent_path(), &serde_json::to_vec_pretty(&value)?).await?;

    restore_on_service_start().await?;
    *ARMED.lock().unwrap() = None;
    restore_on_service_start().await?;

    let armed = ARMED
        .lock()
        .unwrap()
        .clone()
        .expect("must remain fail-closed");
    assert!(armed.intent.is_verified());
    assert_eq!(armed.intent.mode, KillSwitchStatusMode::Blocked);
    cleanup().await;
    Ok(())
}

#[tokio::test]
#[serial]
async fn intent_write_isolated_tmps_and_verified_commit() -> Result<()> {
    cleanup().await;
    let dir = crate::service_paths()
        .persistent_state_dir()
        .join("intent-write-test");
    tokio::fs::create_dir_all(&dir).await?;
    let path = dir.join("probe.json");

    // Sequential writes commit exactly what was asked, with no shared
    // temporary left behind for a later writer to delete or reuse.
    atomic_write(&path, b"{\"wanted\":true}").await?;
    atomic_write(&path, b"{\"wanted\":false}").await?;
    assert_eq!(tokio::fs::read(&path).await?, b"{\"wanted\":false}");
    let mut entries = tokio::fs::read_dir(&dir).await?;
    let mut names = Vec::new();
    while let Some(entry) = entries.next_entry().await? {
        names.push(entry.file_name().to_string_lossy().into_owned());
    }
    assert_eq!(
        names,
        vec!["probe.json".to_owned()],
        "unique tmps must be renamed away; a shared tmp must never exist"
    );

    // Concurrent writers never tear: the destination always holds one
    // complete write, and at least the last writer verifies its own
    // commit (a stale commit landing first is reported, not kept).
    let (first, second) = tokio::join!(
        atomic_write(&path, b"first-writer"),
        atomic_write(&path, b"second-writer")
    );
    assert!(
        first.is_ok() || second.is_ok(),
        "at least the last writer verifies its own commit"
    );
    let committed = tokio::fs::read(&path).await?;
    assert!(
        committed.as_slice() == b"first-writer"
            || committed.as_slice() == b"second-writer",
        "concurrent intent writes must never tear"
    );

    // A stale rename landing between replace and read-back is a loud
    // error, never a quiet older intent.
    TEST_INTENT_VERIFY_CORRUPT.store(true, Ordering::Relaxed);
    let error = atomic_write(&path, b"third-writer")
        .await
        .expect_err("a stale destination after replace must fail verification");
    assert!(format!("{error:#}").contains("did not commit"));

    tokio::fs::remove_dir_all(&dir).await?;
    cleanup().await;
    Ok(())
}

#[tokio::test]
#[serial]
async fn interrupted_automatic_release_replays_the_ai_hold_on_service_start() -> Result<()> {
    cleanup().await;
    arm_bootstrap(&test_config(), "/opt/tono/mihomo", "owner-alice").await?;
    TEST_INTERRUPT_RELEASE_FOLLOW_UP.store(true, Ordering::SeqCst);
    release_after_service_stop().await?;
    assert!(!status().await.wanted);
    crate::core::selective_layer::remove().await; // The pre-release hold died with the process.

    // A fresh Service has only the persisted disposition; no native hold was installed.
    RECONNECT_AFTER_RELEASE.store(false, Ordering::Release);
    restore_on_service_start().await?;
    let held = crate::core::selective_layer::test_hold_active();
    let wanted = status().await.wanted;
    cleanup().await;
    assert!(held, "automatic AI-hold intent must survive interruption before native installation");
    assert!(!wanted, "replaying a narrow hold must not restore a general block");
    Ok(())
}

#[tokio::test]
#[serial]
async fn idle_stop_preserves_automatic_ai_recovery_across_service_death() -> Result<()> {
    cleanup().await;
    release_applying_narrow().await?;
    release_after_service_stop().await?;
    crate::core::selective_layer::remove().await; // Native hold was lost during replacement.
    restore_on_service_start().await?;
    let held = crate::core::selective_layer::test_hold_active();
    cleanup().await;
    assert!(held, "idle Stop must keep the durable automatic AI disposition");
    Ok(())
}

#[tokio::test]
#[serial]
async fn replacement_preserves_automatic_ai_recovery_disposition() -> Result<()> {
    cleanup().await;
    release_applying_narrow().await?;
    assert!(prepare_for_service_replacement().await?);
    crate::core::selective_layer::remove().await;
    restore_on_service_start().await?;
    let held = crate::core::selective_layer::test_hold_active();
    cleanup().await;
    assert!(held, "Service replacement must retain automatic AI intent");
    Ok(())
}

#[tokio::test]
#[serial]
async fn interrupted_update_emergency_release_replays_the_ai_hold() -> Result<()> {
    cleanup().await;
    // A protected session: an update failure owes it the hold.
    arm_bootstrap(&test_config(), "/opt/tono/mihomo", "owner-alice").await?;
    TEST_INTERRUPT_RELEASE_FOLLOW_UP.store(true, Ordering::SeqCst);
    emergency_disarm_windows_kill_switch_applying_narrow().await?;
    crate::core::selective_layer::remove().await; // The pre-release hold died with the process.
    restore_on_service_start().await?;
    let held = crate::core::selective_layer::test_hold_active();
    let wanted = status().await.wanted;
    cleanup().await;
    assert!(held, "automatic emergency release must retain the replay record");
    assert!(!wanted, "replay cannot re-arm broad WFP");
    Ok(())
}

#[tokio::test]
#[serial]
async fn interrupted_explicit_restore_cancels_the_durable_ai_hold() -> Result<()> {
    cleanup().await;
    release_applying_narrow().await?;
    TEST_INTERRUPT_RELEASE_FOLLOW_UP.store(true, Ordering::SeqCst);
    release().await?;
    assert!(crate::core::selective_layer::test_hold_active());
    restore_on_service_start().await?;
    let held = crate::core::selective_layer::test_hold_active();
    cleanup().await;
    assert!(!held, "explicit Restore must supersede persisted automatic AI intent");
    Ok(())
}

#[tokio::test]
#[serial]
async fn idle_stop_keeps_corrupt_automatic_recovery_evidence() -> Result<()> {
    cleanup().await;
    atomic_write(&intent_path(), b"corrupt-auto-recovery").await?;
    restore_on_service_start().await?;
    release_after_service_stop().await?;
    let evidence = tokio::fs::read(intent_path()).await?;
    crate::core::selective_layer::remove().await;
    restore_on_service_start().await?;
    let held = crate::core::selective_layer::test_hold_active();
    cleanup().await;
    assert_eq!(evidence, b"corrupt-auto-recovery");
    assert!(held, "corrupt evidence must still request automatic recovery on restart");
    Ok(())
}

#[tokio::test]
#[serial]
async fn legacy_crash_reconnect_tombstone_replays_the_ai_hold() -> Result<()> {
    cleanup().await;
    let mut legacy = serde_json::to_value(crash_recovery_tombstone(None))?;
    legacy.as_object_mut().unwrap().remove("apply_narrow_after_release");
    atomic_write(&intent_path(), &serde_json::to_vec_pretty(&legacy)?).await?;
    restore_on_service_start().await?;
    let held = crate::core::selective_layer::test_hold_active();
    let reconnect = status().await.reconnect_after_release;
    cleanup().await;
    assert!(held, "legacy crash reconnect intent still requests the automatic AI hold");
    assert!(reconnect);
    Ok(())
}

#[tokio::test]
#[serial]
async fn crash_window_reconnect_is_reported_only_to_the_released_owner() -> Result<()> {
    cleanup().await;
    let mut intent = valid_intent(KillSwitchStatusMode::Locked, true);
    intent.owner_key = Some("owner-alice".to_owned());
    atomic_write(&intent_path(), &serde_json::to_vec_pretty(&intent)?).await?;
    restore_on_service_start().await?;
    assert!(
        !status().await.wanted,
        "no Core and no replay releases Alice's session"
    );

    // Bob's App gets no reconnect, so it never connects on Bob's account and takes over;
    // his read neither consumes nor clears the flag Alice's App is owed.
    let bob = status_for("owner-bob").await.reconnect_after_release;
    let alice = status_for("owner-alice").await.reconnect_after_release;
    let on_disk: IntentRecord = serde_json::from_slice(&tokio::fs::read(intent_path()).await?)?;
    cleanup().await;
    assert!(
        !bob,
        "another signed-in user's App must not be told to reconnect"
    );
    assert!(
        alice,
        "the released owner is still told to reconnect after Bob's read"
    );
    assert_eq!(on_disk.reconnect_owner_key.as_deref(), Some("owner-alice"));
    assert_eq!(
        on_disk.owner_key, None,
        "the tombstone itself stays ownerless"
    );
    Ok(())
}

#[tokio::test]
#[serial]
async fn automatic_release_installs_the_ai_hold_before_removing_wfp() -> Result<()> {
    cleanup().await;
    arm_bootstrap(&test_config(), "/opt/tono/mihomo", "owner-alice").await?;
    TEST_HOLD_AT_LAST_REMOVAL.store(false, Ordering::SeqCst);

    release_unhealthy_session_unlocked("test watchdog release").await?;
    let held_at_removal = TEST_HOLD_AT_LAST_REMOVAL.load(Ordering::SeqCst);
    let released = armed_guard().is_none();
    cleanup().await;

    assert!(
        released,
        "a non-strict automatic release must open general traffic"
    );
    assert!(
        held_at_removal,
        "AI must already be held when WFP is removed (#1271)"
    );
    Ok(())
}

#[tokio::test]
#[serial]
async fn near_release_deadline_skips_the_ai_hold_wait_before_removing_wfp() -> Result<()> {
    cleanup().await;
    arm_bootstrap(&test_config(), "/opt/tono/mihomo", "owner-alice").await?;
    TEST_HOLD_AT_LAST_REMOVAL.store(true, Ordering::SeqCst);

    // A StartClash rollback in another task: no Stop scope, only the process-wide deadline.
    note_release_deadline(std::time::Instant::now() + std::time::Duration::from_secs(1));
    release_applying_narrow().await?;
    let held_at_removal = TEST_HOLD_AT_LAST_REMOVAL.load(Ordering::SeqCst);
    let released = armed_guard().is_none();
    let held_after = crate::core::selective_layer::test_hold_active();
    let reported = status().await.last_error;
    cleanup().await;

    assert!(released, "a release racing SCM Stop must still remove WFP");
    assert!(
        !held_at_removal,
        "no AI hold wait may spend the time WFP removal needs"
    );
    assert!(
        held_after,
        "the post-removal follow-up still applies the AI hold"
    );
    assert!(
        reported.is_some_and(|error| error.contains("before releasing general traffic")),
        "the skipped hold must stay visible after the release succeeds"
    );
    Ok(())
}

#[tokio::test]
#[serial]
async fn service_stop_release_keeps_the_ai_hold_for_an_armed_session() -> Result<()> {
    cleanup().await;
    arm_bootstrap(&test_config(), "/opt/tono/mihomo", "owner-alice").await?;

    release_after_service_stop().await?;
    let released = !status().await.wanted && armed_guard().is_none();
    let ai_held = crate::core::selective_layer::test_hold_active();
    cleanup().await;

    assert!(released, "ordinary Service stop must release general traffic");
    assert!(ai_held, "automatic Service stop must apply the AI hold");
    Ok(())
}

#[tokio::test]
#[serial]
async fn service_stop_release_does_not_reapply_ai_hold_after_explicit_restore() -> Result<()> {
    cleanup().await;
    crate::core::selective_layer::finish_release(true).await;
    release().await?;

    release_after_service_stop().await?;
    let ai_held = crate::core::selective_layer::test_hold_active();
    cleanup().await;

    assert!(
        !ai_held,
        "idle Stop after explicit Restore must stay unprotected"
    );
    Ok(())
}

#[tokio::test]
#[serial]
async fn service_stop_release_preserves_an_existing_idle_ai_hold() -> Result<()> {
    cleanup().await;
    crate::core::selective_layer::finish_release(true).await;

    release_after_service_stop().await?;
    let ai_held = crate::core::selective_layer::test_hold_active();
    cleanup().await;

    assert!(
        ai_held,
        "idle Stop cannot remove a previous crash recovery hold"
    );
    Ok(())
}

#[tokio::test]
#[serial]
async fn service_stop_release_preserves_an_explicit_strict_intent() -> Result<()> {
    cleanup().await;
    let mut intent = valid_intent(KillSwitchStatusMode::Blocked, true);
    intent.strict_kill_switch = true;
    atomic_write(&intent_path(), &serde_json::to_vec_pretty(&intent)?).await?;
    restore_on_service_start().await?;

    release_after_service_stop().await?;
    let wanted = status().await.wanted;
    cleanup().await;

    assert!(
        wanted,
        "automatic Stop cannot retire explicit strict protection"
    );
    Ok(())
}

#[tokio::test]
#[serial]
async fn unverified_startup_intent_releases_with_ai_hold_when_dns_cannot_be_proven()
-> Result<()> {
    cleanup().await;
    let mut intent = valid_intent(KillSwitchStatusMode::Blocked, true);
    intent.verified = Some(false);
    atomic_write(&intent_path(), &serde_json::to_vec_pretty(&intent)?).await?;
    simulate_machine_still_on_loopback_dns();
    atomic_write(&dns_snapshot_path(), b"{ corrupt").await?;

    restore_on_service_start().await?;

    assert!(ARMED.lock().unwrap().is_some());
    assert!(status().await.wanted);

    // Decision 031 (#1259): a non-strict machine must not stay Blocked because retirement
    // could not prove DNS. The error still reaches the caller so no desired Core is restored.
    let error = retire_unverified_on_service_start()
        .await
        .expect_err("an unclean retirement is still reported to the caller");
    let released = ARMED.lock().unwrap().is_none() && !status().await.wanted;
    let ai_held = crate::core::selective_layer::test_hold_active();
    let dns_evidence_kept = tokio::fs::metadata(dns_snapshot_path()).await.is_ok();
    let tombstone = assert_disarmed_tombstone_present().await;
    cleanup().await;

    assert!(format!("{error:#}").contains("corrupt"), "{error:#}");
    assert!(
        released,
        "non-strict startup recovery must release general traffic"
    );
    assert!(ai_held, "the release must keep the secondary AI hold");
    assert!(
        dns_evidence_kept,
        "failed DNS evidence must remain available for recovery"
    );
    tombstone
}

#[tokio::test]
#[serial]
async fn unverified_startup_recovery_keeps_ai_hold_after_releasing_general_traffic() -> Result<()> {
    cleanup().await;
    crate::core::desired::clear_active_owner().await?;
    let mut intent = valid_intent(KillSwitchStatusMode::Bootstrap, true);
    intent.verified = Some(false);
    atomic_write(&intent_path(), &serde_json::to_vec_pretty(&intent)?).await?;

    restore_on_service_start().await?;
    assert!(retire_unverified_on_service_start().await?);
    let released = !status().await.wanted && armed_guard().is_none();
    let ai_held = crate::core::selective_layer::test_hold_active();
    cleanup().await;

    assert!(
        released,
        "interrupted initial connection must release general traffic"
    );
    assert!(
        ai_held,
        "automatic startup recovery must keep the secondary AI hold"
    );
    Ok(())
}

#[tokio::test]
#[serial]
async fn unverified_startup_recovery_preserves_an_explicit_strict_intent() -> Result<()> {
    cleanup().await;
    let mut intent = valid_intent(KillSwitchStatusMode::Bootstrap, true);
    intent.verified = Some(false);
    intent.strict_kill_switch = true;
    atomic_write(&intent_path(), &serde_json::to_vec_pretty(&intent)?).await?;

    restore_on_service_start().await?;
    let retired = retire_unverified_on_service_start().await?;
    let wanted = status().await.wanted;
    cleanup().await;

    assert!(
        !retired,
        "automatic recovery cannot retire an explicit strict intent"
    );
    assert!(wanted, "the strict barrier must remain armed");
    Ok(())
}

#[tokio::test]
#[serial]
async fn verified_startup_intent_is_never_retired_by_initial_attempt_cleanup() -> Result<()> {
    cleanup().await;
    TEST_CORE_STARTING.store(true, Ordering::Relaxed);
    let intent = valid_intent(KillSwitchStatusMode::Locked, true);
    atomic_write(&intent_path(), &serde_json::to_vec_pretty(&intent)?).await?;

    restore_on_service_start().await?;

    assert!(!retire_unverified_on_service_start().await?);
    assert!(ARMED.lock().unwrap().is_some());
    assert!(tokio::fs::metadata(intent_path()).await.is_ok());
    cleanup().await;
    Ok(())
}

#[tokio::test]
#[serial]
async fn legacy_unowned_unverified_cleanup_cannot_resurrect_desired_core() -> Result<()> {
    use crate::core::auth::AuthenticatedOwner;
    use crate::{ClashConfig, CoreConfig, OwnerIdentity};

    cleanup().await;
    crate::core::desired::clear_active_owner().await?;
    let owner = AuthenticatedOwner {
        key: "legacy-unowned-wfp-owner".to_owned(),
        identity: OwnerIdentity::Unix {
            uid: 91_001,
            gid: 20,
        },
        app_data_root: std::env::temp_dir(),
        peer_pid: None,
        peer_session_id: None,
    };
    let config = ClashConfig {
        core_config: CoreConfig {
            core_path: "/tmp/legacy-unowned-core".to_owned(),
            ..Default::default()
        },
        log_config: Default::default(),
    };
    crate::core::desired::persist_owner_core_started(&owner, &config).await?;
    crate::core::desired::persist_active_owner(&owner).await?;

    let mut intent = valid_intent(KillSwitchStatusMode::Blocked, true);
    intent.verified = Some(false);
    intent.owner_key = None;
    atomic_write(&intent_path(), &serde_json::to_vec_pretty(&intent)?).await?;
    restore_on_service_start().await?;

    assert!(retire_unverified_on_service_start().await?);
    assert!(crate::core::desired::load_active_owner().await?.is_none());
    assert!(
        !crate::core::desired::load_owner_desired_state(&owner.key)
            .await?
            .core_should_be_running
    );
    cleanup().await;
    Ok(())
}

#[tokio::test]
#[serial]
async fn restore_with_unwanted_intent_cleans_residual_state() -> Result<()> {
    cleanup().await;
    let intent = valid_intent(KillSwitchStatusMode::Blocked, false);
    atomic_write(&intent_path(), &serde_json::to_vec_pretty(&intent)?).await?;

    restore_on_service_start().await?;

    assert!(ARMED.lock().unwrap().is_none());
    assert!(
        tokio::fs::metadata(intent_path()).await.is_err(),
        "an unwanted intent record must be removed"
    );
    assert!(!status().await.wanted);
    cleanup().await;
    Ok(())
}

#[tokio::test]
#[serial]
async fn unwanted_startup_removal_failure_retries_until_residual_filters_are_gone() -> Result<()>
{
    cleanup().await;
    let mut intent = valid_intent(KillSwitchStatusMode::Blocked, false);
    intent.endpoints.clear();
    atomic_write(&intent_path(), &serde_json::to_vec_pretty(&intent)?).await?;
    let residual = wfp_model::intent_floor()
        .iter()
        .map(|filter| filter.key)
        .collect::<Vec<_>>();
    *TEST_RESIDUAL_FILTER_KEYS.lock().unwrap() = residual.clone();
    let failures = SimulatedStateFailures::arm_removal();

    let error = restore_on_service_start()
        .await
        .expect_err("the initial WFP removal fails");

    assert!(format!("{error:#}").contains("simulated WFP removal failure"));
    assert!(armed_guard().is_none());
    assert!(STARTUP_RELEASE_RETRY_RUNNING.load(Ordering::Acquire));
    assert!(
        status()
            .await
            .last_error
            .unwrap()
            .contains("release pending")
    );
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while TEST_REMOVE_ATTEMPTS.load(Ordering::Relaxed) < 2 {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await?;
    assert_eq!(*TEST_RESIDUAL_FILTER_KEYS.lock().unwrap(), residual);
    assert_disarmed_tombstone_present().await?;
    drop(failures);

    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while STARTUP_RELEASE_RETRY_RUNNING.load(Ordering::Acquire) {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await?;

    assert!(TEST_RESIDUAL_FILTER_KEYS.lock().unwrap().is_empty());
    assert_eq!(
        tokio::fs::metadata(intent_path()).await.unwrap_err().kind(),
        std::io::ErrorKind::NotFound
    );
    assert!(armed_guard().is_none());
    assert!(!TUNNEL_PERMIT_RENDERED.load(Ordering::Relaxed));
    assert!(status().await.last_error.is_none());
    cleanup().await;
    Ok(())
}

#[tokio::test]
#[serial]
async fn startup_release_retry_preserves_the_crash_reconnect_marker() -> Result<()> {
    cleanup().await;
    let intent = crash_recovery_tombstone(None);
    atomic_write(&intent_path(), &serde_json::to_vec_pretty(&intent)?).await?;
    let failures = SimulatedStateFailures::arm_removal();

    restore_on_service_start()
        .await
        .expect_err("the initial WFP removal fails");
    drop(failures);
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while STARTUP_RELEASE_RETRY_RUNNING.load(Ordering::Acquire) {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await?;

    assert!(
        status().await.reconnect_after_release,
        "successful retry must still tell the app to reconnect"
    );
    let persisted: IntentRecord = serde_json::from_slice(&tokio::fs::read(intent_path()).await?)?;
    assert!(crate::core::selective_layer::test_hold_active(), "startup retry must replay the durable AI hold");
    assert!(persisted.reconnect_after_release);
    assert!(!persisted.wanted);
    cleanup().await;
    Ok(())
}

#[tokio::test]
#[serial]
async fn explicit_release_tombstone_survives_until_replacement_start_consumes_it() -> Result<()>
{
    cleanup().await;
    arm_bootstrap(&test_config(), "/opt/tono/mihomo", "owner-alice").await?;

    release().await?;
    assert_disarmed_tombstone_present().await?;

    // The in-place replacement is a fresh process; only the on-disk tombstone crosses it.
    *ARMED.lock().unwrap() = None;
    restore_on_service_start().await?;

    assert!(ARMED.lock().unwrap().is_none());
    assert!(
        tokio::fs::metadata(intent_path()).await.is_err(),
        "startup consumes the tombstone only after the residual-filter cleanup"
    );
    cleanup().await;
    Ok(())
}

#[tokio::test]
#[serial]
async fn replacement_marks_a_pre_fix_disconnected_install_but_preserves_wanted_intent()
-> Result<()> {
    cleanup().await;

    assert!(prepare_for_service_replacement().await?);
    assert_disarmed_tombstone_present().await?;

    let wanted = valid_intent(KillSwitchStatusMode::Locked, true);
    atomic_write(&intent_path(), &serde_json::to_vec_pretty(&wanted)?).await?;
    assert!(
        !prepare_for_service_replacement().await?,
        "a valid wanted session must stay fail-closed across replacement"
    );
    let preserved: IntentRecord =
        serde_json::from_slice(&tokio::fs::read(intent_path()).await?)?;
    assert!(preserved.wanted);
    cleanup().await;
    Ok(())
}

#[tokio::test]
#[serial]
async fn replacement_never_synthesizes_an_open_marker_for_an_active_owner() -> Result<()> {
    cleanup().await;
    let active = crate::core::desired::ActiveOwnerState {
        owner_key: "owner-active".to_owned(),
        identity: crate::OwnerIdentity::Windows {
            sid: "S-1-5-21-test-owner".to_owned(),
        },
        app_data_root: std::env::temp_dir().to_string_lossy().into_owned(),
        generation: 7,
        session_token_hash: "session-hash".to_owned(),
    };
    atomic_write(
        &crate::service_paths().active_owner_path(),
        &serde_json::to_vec_pretty(&active)?,
    )
    .await?;

    assert!(!prepare_for_service_replacement().await?);
    assert!(
        tokio::fs::metadata(intent_path()).await.is_err(),
        "an active owner with missing WFP evidence is ambiguous and must not be opened"
    );
    cleanup().await;
    Ok(())
}

#[tokio::test]
#[serial]
async fn replacement_preserves_corrupt_active_owner_evidence_fail_closed() -> Result<()> {
    cleanup().await;
    atomic_write(
        &crate::service_paths().active_owner_path(),
        b"{ corrupt active owner evidence",
    )
    .await?;

    assert!(!prepare_for_service_replacement().await?);
    assert!(
        tokio::fs::metadata(intent_path()).await.is_err(),
        "damaged owner evidence is ambiguity, never permission to synthesize wanted=false"
    );
    assert_eq!(
        tokio::fs::read(crate::service_paths().active_owner_path()).await?,
        b"{ corrupt active owner evidence",
        "replacement preparation must retain evidence for diagnosis"
    );
    cleanup().await;
    Ok(())
}

#[tokio::test]
#[serial]
async fn replacement_preserves_corrupt_intent_fail_closed() -> Result<()> {
    cleanup().await;
    atomic_write(&intent_path(), b"{ corrupt wanted evidence").await?;

    assert!(!prepare_for_service_replacement().await?);
    assert_eq!(
        tokio::fs::read(intent_path()).await?,
        b"{ corrupt wanted evidence"
    );
    cleanup().await;
    Ok(())
}

/// An unusable wanted record is not an explicit strict opt-in. Startup releases and
/// leaves the file in place.
#[tokio::test]
#[serial]
async fn an_unusable_wanted_intent_releases_unless_strict() -> Result<()> {
    cleanup().await;
    let mut intent = valid_intent(KillSwitchStatusMode::Locked, true);
    intent.endpoints = vec![ProxyEndpoint {
        ip: "not-an-ip".to_owned(),
        port: 443,
        protocol: ProxyProtocol::Tcp,
    }];
    let bytes = serde_json::to_vec_pretty(&intent)?;
    atomic_write(&intent_path(), &bytes).await?;

    restore_on_service_start().await?;

    assert!(armed_guard().is_none());
    assert!(!status().await.wanted);
    assert_eq!(tokio::fs::read(intent_path()).await?, bytes);
    cleanup().await;
    Ok(())
}

#[tokio::test]
#[serial]
async fn an_unusable_strict_intent_keeps_the_emergency_block() -> Result<()> {
    cleanup().await;
    let mut intent = valid_intent(KillSwitchStatusMode::Locked, true);
    intent.strict_kill_switch = true;
    intent.endpoints = vec![ProxyEndpoint {
        ip: "not-an-ip".to_owned(),
        port: 443,
        protocol: ProxyProtocol::Tcp,
    }];
    atomic_write(&intent_path(), &serde_json::to_vec_pretty(&intent)?).await?;

    restore_on_service_start().await?;

    let armed = armed_guard().clone().expect("strict opt-in keeps a block");
    assert!(armed.intent.strict_kill_switch);
    assert!(armed.intent.wanted);
    assert!(armed.intent.endpoints.is_empty());
    assert!(status().await.wanted);
    assert!(tokio::fs::metadata(intent_path()).await.is_ok());
    cleanup().await;
    Ok(())
}

/// S2 in miniature: a DNS restore that never returns must not hold `WFP_OPERATION` — and
/// the refusal must keep the disarm on the fail-closed side, never skip the proof.
#[tokio::test]
#[serial]
async fn a_stalled_dns_restore_is_bounded_and_refuses_the_operation() -> Result<()> {
    let error = bounded_dns_call_within(
        std::time::Duration::from_millis(50),
        "disarm",
        std::future::pending::<Result<()>>(),
    )
    .await
    .expect_err("a DNS restore that never returns must not be awaited forever");
    let message = format!("{error:#}");
    assert!(message.contains(DNS_RESTORE_STALLED_PREFIX), "{message}");
    assert!(message.contains("disarm"), "{message}");

    // A healthy call is transparent in both directions: the bound adds no behavior of its
    // own, so every caller keeps treating a DNS failure exactly as it did before.
    let value = bounded_dns_call_within(std::time::Duration::from_secs(5), "disarm", async {
        Result::<u8>::Ok(7)
    })
    .await?;
    assert_eq!(value, 7);
    let error = bounded_dns_call_within(std::time::Duration::from_secs(5), "disarm", async {
        Result::<()>::Err(anyhow::anyhow!("snapshot is corrupt"))
    })
    .await
    .expect_err("DNS errors still propagate");
    assert!(format!("{error:#}").contains("corrupt"));
    Ok(())
}

#[tokio::test]
#[serial]
async fn explicit_release_supersedes_a_pending_crash_tombstone() -> Result<()> {
    cleanup().await;
    arm_bootstrap(&test_config(), "/opt/tono/mihomo", "owner-alice").await?;
    let failures = SimulatedStateFailures::arm(true, false);
    release_unproven_wanted_session_unlocked().await
        .expect_err("the crash tombstone write fails after WFP is released");
    assert!(CRASH_TOMBSTONE_PENDING.load(Ordering::Acquire));
    drop(failures);

    release().await?;
    assert!(!status().await.reconnect_after_release);
    // The watchdog retries its old failed write after the successful Disconnect.
    retry_crash_tombstone_unlocked().await;
    // A later Service restart must recover the user's Disconnect, not the older crash.
    restore_on_service_start().await?;
    assert!(
        !status().await.reconnect_after_release,
        "a pending crash write must not resurrect reconnect intent after Disconnect"
    );
    assert!(!status().await.wanted);
    assert!(!crate::core::selective_layer::test_hold_active());
    cleanup().await;
    Ok(())
}

#[tokio::test]
#[serial]
async fn restore_with_corrupt_intent_releases_and_keeps_evidence() -> Result<()> {
    cleanup().await;
    atomic_write(&intent_path(), b"{ not json").await?;

    restore_on_service_start().await?;

    assert!(
        armed_guard().is_none(),
        "corrupt bytes are not an explicit strict opt-in"
    );
    assert!(!status().await.wanted);
    assert_eq!(tokio::fs::read(intent_path()).await?, b"{ not json");
    assert!(
        crate::core::selective_layer::test_hold_active(),
        "crash recovery must retain the narrow AI hold after opening general traffic"
    );
    release().await?;
    assert!(!crate::core::selective_layer::test_hold_active());
    cleanup().await;
    Ok(())
}

#[tokio::test]
#[serial]
async fn corrupt_startup_removal_failure_retries_and_keeps_evidence_and_ai_hold() -> Result<()>
{
    cleanup().await;
    let evidence = b"{ incomplete intent";
    atomic_write(&intent_path(), evidence).await?;
    let residual = wfp_model::intent_floor()
        .iter()
        .map(|filter| filter.key)
        .collect::<Vec<_>>();
    *TEST_RESIDUAL_FILTER_KEYS.lock().unwrap() = residual.clone();
    let failures = SimulatedStateFailures::arm_removal();

    let error = restore_on_service_start()
        .await
        .expect_err("the initial native removal fails");
    assert!(format!("{error:#}").contains("simulated WFP removal failure"));
    assert!(armed_guard().is_none());
    assert_eq!(*TEST_RESIDUAL_FILTER_KEYS.lock().unwrap(), residual);
    drop(failures);

    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while !TEST_RESIDUAL_FILTER_KEYS.lock().unwrap().is_empty()
            || STARTUP_RELEASE_RETRY_RUNNING.load(Ordering::Acquire)
        {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("recovery must retry after the transient removal error clears");

    assert!(TEST_REMOVE_ATTEMPTS.load(Ordering::Relaxed) >= 2);
    assert_eq!(tokio::fs::read(intent_path()).await?, evidence);
    assert!(crate::core::selective_layer::test_hold_active());
    assert!(!status().await.wanted);
    cleanup().await;
    Ok(())
}

#[tokio::test]
#[serial]
async fn corrupt_startup_release_retry_preserves_a_new_unusable_strict_record() -> Result<()> {
    cleanup().await;
    atomic_write(&intent_path(), b"{ incomplete intent").await?;
    let residual = wfp_model::intent_floor()
        .iter()
        .map(|filter| filter.key)
        .collect::<Vec<_>>();
    *TEST_RESIDUAL_FILTER_KEYS.lock().unwrap() = residual.clone();
    let failures = SimulatedStateFailures::arm_removal();
    restore_on_service_start()
        .await
        .expect_err("the initial removal fails");

    let operation = WFP_OPERATION.lock().await;
    let mut strict = valid_intent(KillSwitchStatusMode::Blocked, true);
    strict.strict_kill_switch = true;
    strict.endpoints.clear();
    assert!(!intent_is_valid(&strict));
    let strict_bytes = serde_json::to_vec_pretty(&strict)?;
    atomic_write(&intent_path(), &strict_bytes).await?;
    let attempts = TEST_REMOVE_ATTEMPTS.load(Ordering::Relaxed);
    drop(failures);
    drop(operation);

    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while STARTUP_RELEASE_RETRY_RUNNING.load(Ordering::Acquire) {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await?;

    assert_eq!(TEST_REMOVE_ATTEMPTS.load(Ordering::Relaxed), attempts);
    assert_eq!(*TEST_RESIDUAL_FILTER_KEYS.lock().unwrap(), residual);
    assert_eq!(tokio::fs::read(intent_path()).await?, strict_bytes);
    cleanup().await;
    Ok(())
}

#[tokio::test]
#[serial]
async fn restore_with_unreadable_intent_releases() -> Result<()> {
    cleanup().await;
    // A directory at the intent path makes the read fail with a non-NotFound error on
    // every platform — the stand-in for ACL damage or transient I/O on a real service.
    tokio::fs::create_dir_all(intent_path()).await?;

    restore_on_service_start().await?;

    assert!(armed_guard().is_none());
    assert!(!status().await.wanted);

    tokio::fs::remove_dir(intent_path()).await?;
    cleanup().await;
    Ok(())
}

#[test]
fn service_stop_releases_only_without_strict_or_lifecycle_ownership() {
    assert!(release_on_service_stop(false, false));
    assert!(!release_on_service_stop(true, false));
    assert!(!release_on_service_stop(false, true));
    assert!(!release_on_service_stop(true, true));
}

#[test]
fn unhealthy_watchdog_releases_without_a_strict_opt_in() {
    assert!(crash_recovery_releases_network(false));
    assert_eq!(
        unhealthy_watchdog_action(false, UNHEALTHY_RELEASE_TICKS - 1),
        UnhealthyWatchdogAction::Wait
    );
    assert_eq!(
        unhealthy_watchdog_action(false, UNHEALTHY_RELEASE_TICKS),
        UnhealthyWatchdogAction::Release
    );
}

#[test]
fn strict_kill_switch_repairs_indefinitely() {
    assert!(!crash_recovery_releases_network(true));
    assert_eq!(
        unhealthy_watchdog_action(true, 1),
        UnhealthyWatchdogAction::Reinstall
    );
    assert_eq!(
        unhealthy_watchdog_action(true, u32::MAX),
        UnhealthyWatchdogAction::Reinstall
    );
}

#[tokio::test]
#[serial]
async fn durable_strict_recovery_survives_lost_session_records_until_explicit_release() -> Result<()> {
    cleanup().await;
    let contract = StrictContract {
        runtime_sha256: strict_runtime_digest("admitted graph"),
        config_path: None,
        session_token_hash: "token-hash".into(),
        generation: None,
        release_generation: 0,
        physical_interface: "Ethernet 7".into(),
        exit_endpoints: test_config().proxy_endpoints,
    };
    arm_bootstrap_bound(&test_config(), "/opt/tono/sing-box", "owner-alice", Some(contract)).await?;
    assert!(strict_recovery_required());
    // An established session can have persisted Bootstrap during reconnect. It must not
    // recover the old cloud grants merely because verification had already succeeded.
    let mut intent: IntentRecord = serde_json::from_slice(&tokio::fs::read(intent_path()).await?)?;
    intent.verified = Some(true);
    atomic_write(&intent_path(), &serde_json::to_vec_pretty(&intent)?).await?;
    *armed_guard() = None;
    restore_on_service_start().await?;
    let recovered = armed_guard().clone().expect("strict restart floor");
    assert_eq!(recovered.intent.mode, KillSwitchStatusMode::Blocked);
    assert!(rule_config_for(&recovered, None).endpoints.is_empty());

    tokio::fs::remove_file(intent_path()).await?;
    *armed_guard() = None;
    restore_on_service_start().await?;
    assert!(status().await.wanted, "lost record must not release strict intent");
    tokio::fs::write(intent_path(), b"corrupt record").await?;
    *armed_guard() = None;
    restore_on_service_start().await?;
    assert_eq!(status().await.mode, KillSwitchStatusMode::Blocked);
    assert_eq!(tokio::fs::read(intent_path()).await?, b"corrupt record");
    tokio::fs::remove_file(intent_path()).await?;
    // A directory deterministically models unreadable record I/O on Windows and Unix.
    tokio::fs::create_dir(intent_path()).await?;
    *armed_guard() = None;
    restore_on_service_start().await?;
    assert!(status().await.wanted);
    assert!(!status().await.tunnel_permit_rendered);
    assert!(release_applying_narrow().await.is_err(), "unwritable session record is reported while narrowing stays fail-closed");
    release_after_service_stop().await?;
    assert!(emergency_disarm_windows_kill_switch_applying_narrow().await.is_err());
    assert!(strict_recovery_required(), "automatic recovery cannot clear the hold");
    tokio::fs::remove_dir(intent_path()).await?;
    let failure = SimulatedStateFailures::arm_removal();
    assert!(release().await.is_err());
    assert!(strict_recovery_required(), "failed explicit release retains recovery proof");
    drop(failure);
    *armed_guard() = None;
    restore_on_service_start().await?;
    assert!(status().await.wanted, "failed release must survive another restart");
    release().await?;
    assert!(!strict_recovery_required());
    *armed_guard() = None;
    restore_on_service_start().await?;
    assert!(!status().await.wanted, "successful explicit release stays released");
    cleanup().await;
    Ok(())
}

#[tokio::test]
#[serial]
async fn strict_marker_clear_failure_retires_live_proof_but_keeps_restart_hold() -> Result<()> {
    cleanup().await;
    let contract = StrictContract {
        runtime_sha256: strict_runtime_digest("admitted graph"),
        config_path: None,
        session_token_hash: "token-hash".into(),
        generation: None,
        release_generation: 0,
        physical_interface: "Ethernet 7".into(),
        exit_endpoints: test_config().proxy_endpoints,
    };
    arm_bootstrap_bound(&test_config(), "/opt/tono/sing-box", "owner-alice", Some(contract.clone())).await?;
    // Seed the last installed tunnel/verification proof. The test engine has no native
    // WFP; inspect its liveness cache too, since status.live is always false in that build.
    TUNNEL_PERMIT_RENDERED.store(true, Ordering::Relaxed);
    note_verify(true);
    assert!(status().await.tunnel_permit_rendered);
    assert!(verify_reads_live(*last_verify_guard()));
    let failure = SimulatedStateFailures::arm_strict_clear();
    let error = release().await.expect_err("WFP removal succeeds but clearing the hold fails");
    assert!(format!("{error:#}").contains("simulated strict recovery clear failure"));
    let released = status().await;
    assert!(!released.live && !released.tunnel_permit_rendered);
    assert!(!verify_reads_live(*last_verify_guard()), "removed WFP cannot retain live proof");
    let tombstone: IntentRecord = serde_json::from_slice(&tokio::fs::read(intent_path()).await?)?;
    assert!(!tombstone.wanted, "the fault must not prevent session tombstone persistence");
    assert_eq!(tokio::fs::read(strict_recovery_path()).await?, b"strict\n");
    drop(failure);
    *armed_guard() = None;
    restore_on_service_start().await?;
    let recovered = status().await;
    assert!(recovered.wanted);
    assert_eq!(recovered.mode, KillSwitchStatusMode::Blocked);
    assert!(!recovered.tunnel_permit_rendered);
    release().await?;
    assert!(!strict_kill_switch_intent_on_disk());
    assert!(!status().await.wanted);

    // The explicit emergency escape hatch owes the same reporting and durable retry contract.
    arm_bootstrap_bound(&test_config(), "/opt/tono/sing-box", "owner-alice", Some(contract)).await?;
    TUNNEL_PERMIT_RENDERED.store(true, Ordering::Relaxed);
    note_verify(true);
    assert!(status().await.tunnel_permit_rendered);
    assert!(verify_reads_live(*last_verify_guard()));
    let failure = SimulatedStateFailures::arm_strict_clear();
    let error = emergency_disarm_windows_kill_switch().await
        .expect_err("emergency removal must report the failed strict clear");
    assert!(format!("{error:#}").contains("simulated strict recovery clear failure"));
    let released = status().await;
    assert!(!released.live && !released.tunnel_permit_rendered);
    assert!(!verify_reads_live(*last_verify_guard()));
    assert_eq!(tokio::fs::read(strict_recovery_path()).await?, b"strict\n");
    drop(failure);
    *armed_guard() = None;
    restore_on_service_start().await?;
    let recovered = status().await;
    assert!(recovered.wanted);
    assert_eq!(recovered.mode, KillSwitchStatusMode::Blocked);
    assert!(!recovered.tunnel_permit_rendered);
    emergency_disarm_windows_kill_switch().await?;
    assert!(!strict_kill_switch_intent_on_disk());
    *armed_guard() = None;
    restore_on_service_start().await?;
    assert!(!status().await.wanted, "explicit retry stays released across restart");
    cleanup().await;
    Ok(())
}

#[tokio::test]
#[serial]
async fn strict_start_binds_the_session_and_only_explicit_release_opens_it() -> Result<()> {
    cleanup().await;
    let contract = StrictContract {
        runtime_sha256: strict_runtime_digest("admitted graph"),
        config_path: None,
        session_token_hash: "token-hash".into(),
        generation: None,
        release_generation: 0,
        physical_interface: "Ethernet 7".into(),
        exit_endpoints: vec![ProxyEndpoint { ip: "9.9.9.9".into(), port: 8443, protocol: ProxyProtocol::Tcp }],
    };
    arm_bootstrap_bound(&test_config(), "/opt/tono/sing-box", "owner-alice", Some(contract.clone())).await?;
    let mut active = crate::core::desired::ActiveOwnerState {
        owner_key: "owner-alice".into(),
        identity: crate::OwnerIdentity::Windows { sid: "S-1-5-21-test".into() },
        app_data_root: String::new(), generation: 17, session_token_hash: "wrong-token".into(),
    };
    assert!(bind_strict_session(&active).await.is_err(), "another session cannot adopt the graph");
    active.session_token_hash = contract.session_token_hash;
    bind_strict_session(&active).await?;
    let disk: IntentRecord = serde_json::from_slice(&tokio::fs::read(intent_path()).await?)?;
    assert!(disk.strict_kill_switch);
    assert_eq!(disk.endpoints, contract.exit_endpoints, "physical permits derive from the admitted graph, not the caller");
    assert!(disk.api_host_ips.is_empty(), "no stable recovery relay can bypass the strict graph");
    assert_eq!(disk.strict_contract.unwrap().generation, Some(17));
    let mut locked = armed_guard().clone().expect("admitted strict session");
    let core = CoreInstance { pid: 4242, generation: 17 };
    locked.intent.mode = KillSwitchStatusMode::Locked;
    locked.tun_luid = Some(7);
    locked.core_instance = Some(core);
    let config = rule_config_for(&locked, Some(core));
    assert_eq!(config.tun_luid, Some(7));
    // Owner decision 2026-11-04: Three-tier always reaches the LAN.
    assert!(config.always_allow_lan, "a live strict tunnel reaches the LAN");
    assert!(wfp_model::expected_filters(&config).iter()
        .any(|filter| filter.weight == wfp_model::WEIGHT_LAN_PERMIT));
    locked.tun_luid = None;
    locked.core_instance = None;
    let core_gone = rule_config_for(&locked, None);
    assert_eq!(core_gone.tun_luid, None);
    assert!(wfp_model::expected_filters(&core_gone).iter()
        .any(|filter| filter.weight == wfp_model::WEIGHT_LAN_PERMIT), "the LAN stays reachable after Core dies");
    assert!(arm_bootstrap(&test_config(), "/opt/tono/mihomo", "owner-alice").await.is_err());
    assert!(begin_direct_runtime_reload(17).await.is_err());
    release_applying_narrow().await?;
    assert!(status().await.wanted, "automatic failure must not release strict intent");
    restore_on_service_start().await?;
    assert!(status().await.wanted, "restart must retain the floor");
    assert!(!status().await.tunnel_permit_rendered);
    assert!(armed_guard().as_ref().unwrap().intent.strict_contract.as_ref().unwrap().generation.is_none());
    {
        let _operation = WFP_OPERATION.lock().await;
        release_unproven_wanted_session_unlocked().await?;
    }
    assert!(status().await.wanted, "the old proof-window escape must not open strict protection");
    release().await?;
    assert!(!status().await.wanted, "authenticated explicit disconnect remains available");
    cleanup().await;
    Ok(())
}

#[tokio::test]
#[serial]
async fn restore_with_missing_intent_is_a_noop() -> Result<()> {
    cleanup().await;

    restore_on_service_start().await?;

    assert!(ARMED.lock().unwrap().is_none());
    assert!(!status().await.wanted);
    cleanup().await;
    Ok(())
}

#[test]
fn a_release_supersedes_a_startclash_that_began_before_it() {
    let captured = release_epoch();
    assert!(!release_superseded(captured));
    note_explicit_release();
    assert!(release_superseded(captured));
    let later = release_epoch();
    assert!(!release_superseded(later));
}

#[test]
fn restore_unions_learned_public_pins_after_existing_hosts() {
    let merged = union_api_hosts(
        &["104.20.26.170".to_owned(), "10.0.0.1".to_owned()],
        &[
            "9.9.9.9".to_owned(),
            "198.18.0.2".to_owned(),
            "104.20.26.170".to_owned(),
        ],
    );
    assert_eq!(merged[0], "104.20.26.170");
    assert!(merged.contains(&"9.9.9.9".to_owned()));
    assert!(!merged.iter().any(|ip| ip == "10.0.0.1"));
    assert!(!merged.iter().any(|ip| ip == "198.18.0.2"));
    assert!(merged.len() <= wfp_model::MAX_API_HOST_IPS);
}

#[test]
#[serial]
fn apply_learned_bootstrap_pins_reads_the_programdata_file() {
    let dir = crate::service_paths().install_dir();
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("control-plane-pins.json");
    std::fs::write(
        &path,
        r#"{"host":"api.afk.ccwu.cc","addresses":["9.9.9.9","198.18.0.1"]}"#,
    )
    .expect("write learned pins");
    let mut intent = IntentRecord {
        wanted: true,
        mode: KillSwitchStatusMode::Locked,
        verified: Some(true),
        tunnel_interface: "Tono".to_owned(),
        app_path: r"C:\Program Files\Tono\verge-mihomo.exe".to_owned(),
        endpoints: Vec::new(),
        api_host_ips: vec!["104.20.26.170".to_owned()],
        updated_at: 0,
        owner_key: None,
        strict_kill_switch: false,
        strict_contract: None,
        reconnect_after_release: false,
        reconnect_owner_key: None,
        apply_narrow_after_release: None,
        ai_home_scoped: false,
    };
    apply_learned_bootstrap_pins(&mut intent);
    let _ = std::fs::remove_file(&path);
    assert_eq!(intent.api_host_ips[0], "104.20.26.170");
    assert!(intent.api_host_ips.contains(&"9.9.9.9".to_owned()));
    assert!(!intent.api_host_ips.iter().any(|ip| ip == "198.18.0.1"));
}

/// The bootstrap channel's destinations are whatever the *client* pinned, never whatever a
/// resolver answered: a hostname is dropped, not looked up, so no DHCP resolver, captive
/// portal or on-path spoofer can nominate a destination this service permits through its
/// own block. Order, dedup, the public-only table and the cap are unchanged.
#[test]
fn api_hosts_admit_public_literals_only_and_never_resolve_a_name() {
    let ips = admit_api_host_ips(&[
        " 1.1.1.1 ".to_owned(),
        "api.example.invalid".to_owned(),
        "localhost".to_owned(),
        String::new(),
        "8.8.8.8".to_owned(),
        "1.1.1.1".to_owned(),
        "10.0.0.1".to_owned(),
        "127.0.0.1".to_owned(),
    ]);
    assert_eq!(
        ips,
        vec![
            "1.1.1.1".parse::<IpAddr>().unwrap(),
            "8.8.8.8".parse::<IpAddr>().unwrap(),
        ]
    );

    // The count cap still bounds what a client can ask for, hostnames or not.
    let many = (0..32)
        .map(|index| format!("8.8.{}.{}", index / 256, index % 256 + 1))
        .collect::<Vec<_>>();
    assert!(admit_api_host_ips(&many).len() <= wfp_model::MAX_API_HOST_IPS);
    assert!(
        admit_api_host_ips(&["api.example.invalid".to_owned()]).is_empty(),
        "a hostname must yield no permit at all"
    );
}

#[tokio::test]
#[serial]
async fn transition_after_stop_without_release_restricts_to_bootstrap() -> Result<()> {
    cleanup().await;
    arm_bootstrap(&test_config(), "/opt/tono/mihomo", "owner-alice").await?;

    transition_after_stop(false).await?;

    let armed = ARMED.lock().unwrap().clone().expect("must stay armed");
    assert_eq!(armed.intent.mode, KillSwitchStatusMode::Blocked);
    assert!(armed.tun_luid.is_none());
    let on_disk: IntentRecord = serde_json::from_slice(&tokio::fs::read(intent_path()).await?)?;
    assert_eq!(on_disk.mode, KillSwitchStatusMode::Blocked);
    cleanup().await;
    Ok(())
}

#[tokio::test]
#[serial]
async fn disarm_is_refused_until_dns_restore_is_proven() -> Result<()> {
    cleanup().await;
    arm_bootstrap(&test_config(), "/opt/tono/mihomo", "owner-alice").await?;
    // A corrupt DNS snapshot makes the restore unprovable: the disarm must be refused and
    // the block must stay armed (the macOS DNS-before-disarm invariant).
    simulate_machine_still_on_loopback_dns();
    atomic_write(&dns_snapshot_path(), b"{ corrupt").await?;

    let error = transition_after_stop(true)
        .await
        .expect_err("disarm must be refused while DNS restore is unproven");
    assert!(format!("{error:#}").contains("corrupt"));
    assert!(
        ARMED.lock().unwrap().is_some(),
        "a refused disarm keeps the block armed"
    );
    assert!(tokio::fs::metadata(intent_path()).await.is_ok());

    // With the snapshot gone there is nothing left to restore, so the same release
    // succeeds and tears everything down.
    tokio::fs::remove_file(dns_snapshot_path()).await?;
    transition_after_stop(true).await?;
    assert!(ARMED.lock().unwrap().is_none());
    assert_disarmed_tombstone_present().await?;
    assert!(!status().await.wanted);
    cleanup().await;
    Ok(())
}

#[tokio::test]
#[serial]
async fn disarm_succeeds_after_a_proven_dns_restore() -> Result<()> {
    cleanup().await;
    arm_bootstrap(&test_config(), "/opt/tono/mihomo", "owner-alice").await?;
    // A valid, empty snapshot restores trivially (the stubbed engine is a no-op).
    let snapshot = crate::core::dns::DnsSnapshot {
        version: 1,
        taken_at: 1,
        adapters: Vec::new(),
    };
    atomic_write(&dns_snapshot_path(), &serde_json::to_vec_pretty(&snapshot)?).await?;

    transition_after_stop(true).await?;

    assert!(ARMED.lock().unwrap().is_none());
    assert!(tokio::fs::metadata(dns_snapshot_path()).await.is_err());
    assert_disarmed_tombstone_present().await?;
    cleanup().await;
    Ok(())
}

#[tokio::test]
#[serial]
async fn failed_update_emergency_release_keeps_the_secondary_ai_hold() -> Result<()> {
    cleanup().await;
    arm_bootstrap(&test_config(), "/opt/tono/mihomo", "owner-alice").await?;
    simulate_machine_still_on_loopback_dns();
    atomic_write(&dns_snapshot_path(), b"{ corrupt").await?;

    let error = emergency_disarm_windows_kill_switch_applying_narrow()
        .await
        .expect_err("DNS restore failure must still be reported after WFP removal");
    assert!(
        format!("{error:#}").contains(crate::core::dns::WFP_REMOVED_CONTINUE_PREFIX)
    );
    assert!(!status().await.wanted);
    assert!(
        crate::core::selective_layer::test_hold_active(),
        "automatic update failure must retain the narrow AI hold after opening general traffic"
    );

    emergency_disarm_windows_kill_switch().await.unwrap_err();
    assert!(!crate::core::selective_layer::test_hold_active());
    cleanup().await;
    Ok(())
}

#[tokio::test]
#[serial]
async fn failed_update_recovery_does_not_install_an_ai_hold_for_an_unprotected_user() -> Result<()> {
    cleanup().await;
    // Nothing armed, and the last release was the user's own Restore internet.
    emergency_disarm_windows_kill_switch().await?;
    emergency_disarm_windows_kill_switch_applying_narrow().await?;
    let held = crate::core::selective_layer::test_hold_active();
    cleanup().await;
    assert!(!held, "an unprotected user or an explicit Restore owes no AI hold after a failed update");
    Ok(())
}

#[tokio::test]
#[serial]
async fn failed_update_recovery_keeps_the_hold_an_earlier_automatic_release_left() -> Result<()> {
    cleanup().await;
    release_applying_narrow().await?; // a crash-style release: durable AI disposition, nothing armed
    emergency_disarm_windows_kill_switch_applying_narrow().await?;
    let held = crate::core::selective_layer::test_hold_active();
    cleanup().await;
    assert!(held, "a retained automatic AI hold must survive a failed update's release");
    Ok(())
}

#[tokio::test]
#[serial]
async fn a_second_failed_update_release_keeps_the_hold_the_first_installed() -> Result<()> {
    cleanup().await;
    arm_bootstrap(&test_config(), "/opt/tono/mihomo", "owner-alice").await?;
    emergency_disarm_windows_kill_switch_applying_narrow().await?;
    let removals_before = crate::core::selective_layer::test_active_hold_removals();
    emergency_disarm_windows_kill_switch_applying_narrow().await?;
    let held = crate::core::selective_layer::test_hold_active();
    let removals_after = crate::core::selective_layer::test_active_hold_removals();
    cleanup().await;
    assert!(held, "the rollback's AI hold must survive a second emergency release");
    assert_eq!(removals_after, removals_before, "a second release must never delete the hold first");
    Ok(())
}

/// Codex review of #1642: a narrow release whose tombstone could not be written leaves the AI hold
/// installed and no evidence on disk. A later failed-update recovery that finds nothing owed must
/// not "clean up" that hold; only an explicit Restore removes it.
#[tokio::test]
#[serial]
async fn failed_update_recovery_keeps_a_hold_whose_tombstone_could_not_be_written() -> Result<()> {
    cleanup().await;
    arm_bootstrap(&test_config(), "/opt/tono/mihomo", "owner-alice").await?;
    let failures = SimulatedStateFailures::arm(true, false);
    release_applying_narrow().await?;
    drop(failures);
    let hold_after_release = crate::core::selective_layer::test_hold_active();
    let evidence_left = tokio::fs::metadata(intent_path()).await.is_ok();

    emergency_disarm_windows_kill_switch_applying_narrow().await?;
    let held_after_emergency = crate::core::selective_layer::test_hold_active();
    release_applying_narrow_if_owed().await?;
    let held_after_release = crate::core::selective_layer::test_hold_active();
    emergency_disarm_windows_kill_switch().await?;
    let held_after_restore = crate::core::selective_layer::test_hold_active();
    cleanup().await;

    assert!(hold_after_release, "the narrow release installed the hold");
    assert!(!evidence_left, "the failed tombstone write left no evidence on disk");
    assert!(held_after_emergency, "a failed update's emergency release must keep the hold");
    assert!(held_after_release, "a failed update's Service release must keep the hold");
    assert!(!held_after_restore, "an explicit Restore still removes the hold");
    Ok(())
}

/// Codex review of #1642: a record with `reconnect_after_release` and no explicit disposition is
/// a narrow recovery owed to the user, exactly as Service start reads it.
#[tokio::test]
#[serial]
async fn failed_update_recovery_honors_a_legacy_crash_tombstone() -> Result<()> {
    cleanup().await;
    let mut legacy = serde_json::to_value(crash_recovery_tombstone(None))?;
    legacy.as_object_mut().unwrap().remove("apply_narrow_after_release");
    atomic_write(&intent_path(), &serde_json::to_vec_pretty(&legacy)?).await?;
    emergency_disarm_windows_kill_switch_applying_narrow().await?;
    let held_after_emergency = crate::core::selective_layer::test_hold_active();
    cleanup().await;

    atomic_write(&intent_path(), &serde_json::to_vec_pretty(&legacy)?).await?;
    release_applying_narrow_if_owed().await?;
    let held_after_release = crate::core::selective_layer::test_hold_active();
    cleanup().await;

    assert!(held_after_emergency, "a legacy crash tombstone owes the AI hold to the emergency release");
    assert!(held_after_release, "a legacy crash tombstone owes the AI hold to the Service release");
    Ok(())
}

/// Decision 125: the Service reports the hold a narrow release leaves behind, and only a full
/// release or a re-arm retires it.
#[tokio::test]
#[serial]
async fn the_service_reports_the_hold_a_narrow_release_left() -> Result<()> {
    cleanup().await;
    let before = crate::core::selective_layer::ai_hold_retained();
    arm_bootstrap(&test_config(), "/opt/tono/mihomo", "owner-alice").await?;
    release_applying_narrow().await?;
    let after_narrow = crate::core::selective_layer::ai_hold_retained();
    release().await?;
    let after_full = crate::core::selective_layer::ai_hold_retained();
    cleanup().await;
    assert!(!before, "a fresh machine reports no hold");
    assert!(after_narrow, "a narrow release leaves a hold the App must be able to learn about");
    assert!(!after_full, "a full release retires it");
    Ok(())
}

#[tokio::test]
#[serial]
async fn emergency_disarm_removes_wfp_intent_but_reports_unrestored_dns() -> Result<()> {
    cleanup().await;
    arm_bootstrap(&test_config(), "/opt/tono/mihomo", "owner-alice").await?;
    simulate_machine_still_on_loopback_dns();
    atomic_write(&dns_snapshot_path(), b"{ corrupt").await?;

    let error = emergency_disarm_windows_kill_switch()
        .await
        .expect_err("unproven DNS restore must fail the uninstall contract");

    let message = format!("{error:#}");
    assert!(message.contains("WFP was removed"), "{message}");
    assert!(message.contains("protected-dns.json"), "{message}");
    assert!(
        message.contains(crate::core::dns::WFP_REMOVED_CONTINUE_PREFIX),
        "post-WFP DNS failure must be tagged so uninstall cannot brick as result 3: {message}"
    );
    assert!(ARMED.lock().unwrap().is_none());
    assert!(
        tokio::fs::metadata(intent_path()).await.is_err(),
        "removed WFP must not be re-armed from a stale intent on reboot"
    );
    assert!(
        tokio::fs::metadata(dns_snapshot_path()).await.is_ok(),
        "failed DNS proof must remain available for retry"
    );
    assert!(
        !message.contains(crate::core::dns::DNS_RESTORED_AUTOMATIC_PREFIX),
        "without the uninstaller's opt-in the DNS ladder must not run — the Start-Menu \
             \"Restore Network\" entry exists to put the user's own servers back on a machine \
             that is staying installed, and must not silently flatten them to DHCP: {message}"
    );
    cleanup().await;
    Ok(())
}

// --- The adapter fallback after a failed exact DNS restore ---

/// A machine whose exact restore cannot be proven (the stub reports the live resolver still on
/// loopback) and whose Ethernet adapter still points at Tono's target, with a saved snapshot.
/// WFP is not armed: the startup tests need a released machine.
async fn unprovable_redirected_machine_without_wfp() -> Result<()> {
    cleanup().await;
    remove_superseded_snapshots().await;
    atomic_write(
        &dns_snapshot_path(),
        &serde_json::to_vec_pretty(&redirected_snapshot())?,
    )
    .await?;
    crate::core::dns::test_hooks::reset_fallback_hooks();
    crate::core::dns::test_hooks::set_collected_adapters(vec![crate::core::dns::AdapterDnsSnapshot {
        interface_guid: "{ETHERNET}".to_owned(),
        ipv4_name_server: Some("198.18.0.2".to_owned()),
        ..Default::default()
    }]);
    simulate_machine_still_on_loopback_dns();
    Ok(())
}

/// The same machine with the release service's protection armed.
async fn arm_an_unprovable_redirected_machine() -> Result<()> {
    unprovable_redirected_machine_without_wfp().await?;
    arm_bootstrap(&test_config(), "/opt/tono/mihomo", "owner-alice").await?;
    Ok(())
}

/// Poll until `done` holds, at most five seconds.
async fn eventually(mut done: impl FnMut() -> bool) -> bool {
    for _ in 0..500 {
        if done() {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    done()
}

/// Owner rule: a released machine resolves through the home broadband's DNS, never through a dead
/// Tono resolver. The exact restore could not be proven (an adapter still reads as Tono's target),
/// and the old code then removed WFP and left that adapter on 198.18.0.2: every lookup went to a
/// resolver nothing answered. With the engine free, the one attempt after WFP removal puts the
/// adapter back on automatic (DHCP), removes the resolver policy, keeps the saved servers, and the
/// original DNS error is still what the caller gets, with a note, never a "restored".
#[tokio::test]
#[serial]
async fn emergency_disarm_with_unproven_dns_resets_the_redirected_adapter_once_wfp_is_gone() -> Result<()> {
    arm_an_unprovable_redirected_machine().await?;

    let result = emergency_disarm_windows_kill_switch().await;
    let resets = crate::core::dns::test_hooks::take_automatic_resets();
    let reset_adapters = crate::core::dns::test_hooks::take_last_automatic_reset();
    let policy_restores = crate::core::dns::test_hooks::take_encrypted_restores();
    let sweeps = crate::core::dns::test_hooks::take_nrpt_sweeps();
    crate::core::dns::test_hooks::reset_fallback_hooks();
    let message = format!(
        "{:#}",
        result.expect_err("the original DNS error is still returned after the cleanup")
    );

    assert!(ARMED.lock().unwrap().is_none(), "WFP is removed as before");
    assert!(message.contains(crate::core::dns::WFP_REMOVED_CONTINUE_PREFIX), "{message}");
    assert!(
        message.contains(DNS_FALLBACK_NOTE_PREFIX),
        "the fallback is reported as a note on the original error: {message}"
    );
    assert_eq!(resets, 1, "the adapter still on Tono's target is reset to automatic (DHCP) once");
    assert_eq!(
        reset_adapters,
        vec!["{ETHERNET}".to_owned()],
        "an adapter that is not on a Tono target must never be reset"
    );
    assert!(policy_restores >= 1, "the NRPT catch-all and the Encrypted DNS pin are removed");
    assert_eq!(sweeps, 1, "the resolver-rule sweep still runs");
    assert!(
        tokio::fs::metadata(dns_snapshot_path()).await.is_ok(),
        "the saved servers stay on disk so a later exact restore can still replay them"
    );
    assert!(!superseded_snapshot_exists().await, "the snapshot is kept under its own name");

    cleanup().await;
    Ok(())
}

/// The release worker's entry point passes a deadline; it reaches the same single attempt.
#[tokio::test]
#[serial]
async fn the_release_workers_deadline_entry_point_also_resets_the_redirected_adapter() -> Result<()> {
    arm_an_unprovable_redirected_machine().await?;

    let result = emergency_disarm_windows_kill_switch_until(
        std::time::Instant::now() + std::time::Duration::from_secs(45),
    )
    .await;
    let resets = crate::core::dns::test_hooks::take_automatic_resets();
    crate::core::dns::test_hooks::reset_fallback_hooks();

    assert!(result.is_err(), "the original DNS error is still returned");
    assert!(ARMED.lock().unwrap().is_none(), "WFP is removed");
    assert_eq!(resets, 1);

    cleanup().await;
    Ok(())
}

/// The exact restore timed out, so its engine call still runs on a blocking thread with the
/// engine's single-writer claim, for as long as it takes. The single attempt after WFP removal is
/// refused at once and does not wait or retry: WFP is removed, the sweep still runs, the original
/// error comes back with a note that the reset is deferred to the restarted Service, and nothing
/// is reset or claimed as restored.
#[tokio::test]
#[serial]
async fn emergency_disarm_does_not_wait_for_a_busy_dns_engine_and_defers_the_reset() -> Result<()> {
    arm_an_unprovable_redirected_machine().await?;
    let claim = crate::core::dns::test_hooks::park_engine_call().await;

    let started = std::time::Instant::now();
    let result = emergency_disarm_windows_kill_switch().await;
    let elapsed = started.elapsed();
    let resets = crate::core::dns::test_hooks::take_automatic_resets();
    let sweeps = crate::core::dns::test_hooks::take_nrpt_sweeps();
    drop(claim);
    crate::core::dns::test_hooks::reset_fallback_hooks();
    let message = format!("{:#}", result.expect_err("the original DNS error is still returned"));

    assert!(ARMED.lock().unwrap().is_none(), "WFP is removed");
    assert!(message.contains(crate::core::dns::WFP_REMOVED_CONTINUE_PREFIX), "{message}");
    assert!(
        message.contains(DNS_FALLBACK_NOTE_PREFIX) && message.contains("deferred"),
        "the note says the reset was deferred: {message}"
    );
    assert_eq!(resets, 0, "nothing was reset while the claim was held");
    assert_eq!(sweeps, 1, "the resolver-rule sweep still ran");
    assert!(elapsed < std::time::Duration::from_secs(1), "the refusal must not wait: {elapsed:?}");

    cleanup().await;
    Ok(())
}

/// Under a caller deadline (the release worker's 45 s cleanup) the exact restore gets 10 s, so
/// the rest of the disarm keeps its time; with no deadline it keeps the full 40 s.
#[test]
fn the_exact_restore_gets_ten_seconds_under_a_callers_deadline_and_forty_without() {
    let secs = std::time::Duration::from_secs;
    assert_eq!(emergency_restore_budget(None), DNS_RESTORE_TIMEOUT);
    assert_eq!(emergency_restore_budget(Some(secs(45))), secs(10));
    assert_eq!(emergency_restore_budget(Some(secs(7))), secs(7), "never more than what is left");
    assert_eq!(emergency_restore_budget(Some(std::time::Duration::ZERO)), secs(5));
}

/// Service start with no intent record and a snapshot the exact restore cannot prove. Startup
/// returns without waiting for the adapter reset (the release worker waits only 20 s for the pipe
/// that opens after it); a detached task then puts the adapter back on automatic (DHCP).
#[tokio::test]
#[serial]
async fn startup_without_intent_resets_the_adapters_in_a_detached_task_after_it_returned() -> Result<()> {
    unprovable_redirected_machine_without_wfp().await?;

    restore_on_service_start().await?;
    let wanted = startup_dns_fallback_wanted();
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let before_spawn_point = crate::core::dns::test_hooks::take_automatic_resets();
    let resets = resets_after_the_spawn_point().await;
    let reset_adapters = crate::core::dns::test_hooks::take_last_automatic_reset();
    crate::core::dns::test_hooks::reset_fallback_hooks();

    assert!(wanted, "startup only requests the fallback");
    assert_eq!(before_spawn_point, 0, "startup restore itself starts no fallback");
    assert_eq!(resets, 1, "the spawn point starts the detached task, once");
    assert_eq!(reset_adapters, vec!["{ETHERNET}".to_owned()]);
    assert!(tokio::fs::metadata(dns_snapshot_path()).await.is_ok(), "the saved servers are kept");

    cleanup().await;
    Ok(())
}

/// An unwanted intent: startup removes WFP first (`remove_all_filters_unlocked`), then tries the
/// exact restore, and the same detached fallback follows when that fails.
#[tokio::test]
#[serial]
async fn startup_with_an_unwanted_intent_resets_the_adapters_after_the_failed_restore() -> Result<()> {
    unprovable_redirected_machine_without_wfp().await?;
    let intent = valid_intent(KillSwitchStatusMode::Blocked, false);
    atomic_write(&intent_path(), &serde_json::to_vec_pretty(&intent)?).await?;

    restore_on_service_start().await?;
    let wanted = startup_dns_fallback_wanted();
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let before_spawn_point = crate::core::dns::test_hooks::take_automatic_resets();
    let resets = resets_after_the_spawn_point().await;
    crate::core::dns::test_hooks::reset_fallback_hooks();

    assert!(wanted, "startup only requests the fallback");
    assert_eq!(before_spawn_point, 0, "startup restore itself starts no fallback");
    assert_eq!(resets, 1);

    cleanup().await;
    Ok(())
}

/// A wanted intent re-arms protection: the DNS redirect is on purpose, so no fallback is spawned
/// (and no exact restore is tried either).
#[tokio::test]
#[serial]
async fn startup_with_a_wanted_intent_spawns_no_dns_fallback() -> Result<()> {
    unprovable_redirected_machine_without_wfp().await?;
    TEST_CORE_STARTING.store(true, Ordering::Relaxed);
    let intent = valid_intent(KillSwitchStatusMode::Locked, true);
    atomic_write(&intent_path(), &serde_json::to_vec_pretty(&intent)?).await?;

    restore_on_service_start().await?;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let resets = crate::core::dns::test_hooks::take_automatic_resets();
    let policy_restores = crate::core::dns::test_hooks::take_encrypted_restores();
    crate::core::dns::test_hooks::reset_fallback_hooks();

    let wanted = startup_dns_fallback_wanted();
    spawn_startup_dns_fallback_if_wanted();
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    let after_spawn_point = crate::core::dns::test_hooks::take_automatic_resets();

    assert!(ARMED.lock().unwrap().is_some(), "the wanted session is re-armed");
    assert!(!wanted, "a re-armed session requests no fallback");
    assert_eq!(resets, 0, "no adapter may be reset under a re-armed session");
    assert_eq!(after_spawn_point, 0, "and the spawn point has nothing to start");
    assert_eq!(policy_restores, 0);

    cleanup().await;
    Ok(())
}

/// The fresh Service's fallback meets an engine still busy with an abandoned call: it retries
/// instead of giving up, and resets the adapter once the claim is returned.
#[tokio::test]
#[serial]
async fn the_startup_fallback_retries_while_the_engine_is_busy_and_resets_after_it_is_released() -> Result<()> {
    unprovable_redirected_machine_without_wfp().await?;
    let claim = crate::core::dns::test_hooks::park_engine_call().await;

    let task = spawn_dns_fallback_within(
        std::time::Duration::from_secs(10),
        std::time::Duration::from_millis(20),
    );
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let while_busy = crate::core::dns::test_hooks::take_automatic_resets();
    assert!(!task.is_finished(), "a busy engine is retried, not an answer");
    drop(claim);
    tokio::time::timeout(std::time::Duration::from_secs(5), task)
        .await
        .expect("the task finishes once the engine is free")
        .unwrap();
    let resets = crate::core::dns::test_hooks::take_automatic_resets();
    let reset_adapters = crate::core::dns::test_hooks::take_last_automatic_reset();
    crate::core::dns::test_hooks::reset_fallback_hooks();

    assert_eq!(while_busy, 0);
    assert_eq!(resets, 1, "the reset ran after the claim was returned");
    assert_eq!(reset_adapters, vec!["{ETHERNET}".to_owned()]);

    cleanup().await;
    Ok(())
}

/// An engine that stays busy for ever ends the fallback at its bound, with nothing reset and the
/// saved servers kept for the next start.
#[tokio::test]
#[serial]
async fn the_startup_fallback_stops_at_its_bound_when_the_engine_never_frees() -> Result<()> {
    unprovable_redirected_machine_without_wfp().await?;
    let claim = crate::core::dns::test_hooks::park_engine_call().await;

    let started = std::time::Instant::now();
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        spawn_dns_fallback_within(
            std::time::Duration::from_millis(300),
            std::time::Duration::from_millis(20),
        ),
    )
    .await
    .expect("the fallback must end at its bound")
    .unwrap();
    let elapsed = started.elapsed();
    let resets = crate::core::dns::test_hooks::take_automatic_resets();
    drop(claim);
    crate::core::dns::test_hooks::reset_fallback_hooks();

    assert_eq!(resets, 0);
    assert!(elapsed >= std::time::Duration::from_millis(280), "gave up after only {elapsed:?}");
    assert!(
        tokio::fs::metadata(dns_snapshot_path()).await.is_ok(),
        "the saved servers are kept for the next start"
    );

    cleanup().await;
    Ok(())
}

/// A connect that re-armed protection while the fallback was waiting owns the DNS redirect from
/// then on; the fallback must not reset it.
#[tokio::test]
#[serial]
async fn the_startup_fallback_leaves_a_redirect_alone_once_protection_is_armed_again() -> Result<()> {
    arm_an_unprovable_redirected_machine().await?;

    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        spawn_dns_fallback_within(
            std::time::Duration::from_secs(5),
            std::time::Duration::from_millis(20),
        ),
    )
    .await
    .expect("the fallback stops at once")
    .unwrap();
    let resets = crate::core::dns::test_hooks::take_automatic_resets();
    crate::core::dns::test_hooks::reset_fallback_hooks();

    assert_eq!(resets, 0);

    cleanup().await;
    Ok(())
}

/// Losing the session record must not turn a durable strict hold into permission to reset DNS.
#[tokio::test]
#[serial]
async fn the_startup_fallback_preserves_dns_when_only_the_durable_strict_hold_survives() -> Result<()> {
    let _fixture = FallbackFixture::new();
    unprovable_redirected_machine_without_wfp().await?;
    persist_strict_recovery().await?;
    assert!(armed_guard().is_none());
    assert!(!crate::core::dns::protection_wanted());

    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        spawn_dns_fallback_within(
            std::time::Duration::from_secs(5),
            std::time::Duration::from_millis(20),
        ),
    )
    .await
    .expect("strict recovery stops the fallback without waiting for its retry bound")
    .unwrap();

    assert_eq!(crate::core::dns::test_hooks::take_automatic_resets(), 0);
    assert_eq!(crate::core::dns::test_hooks::take_encrypted_restores(), 0);
    assert!(strict_recovery_required());
    assert!(tokio::fs::metadata(dns_snapshot_path()).await.is_ok());
    cleanup().await;
    Ok(())
}

// --- Round 1 review of the startup fallback: fence, release paths, busy reads, spawn point ---

/// Poll for the detached fallback's single adapter reset after the spawn point started it,
/// then confirm a second call to the spawn point starts nothing more. Returns the resets seen.
async fn resets_after_the_spawn_point() -> usize {
    spawn_startup_dns_fallback_if_wanted();
    spawn_startup_dns_fallback_if_wanted();
    let mut resets = 0;
    eventually(|| {
        resets += crate::core::dns::test_hooks::take_automatic_resets();
        resets >= 1
    })
    .await;
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    resets + crate::core::dns::test_hooks::take_automatic_resets()
}

/// Service start with no intent record while the residual-filter probe (a real-Windows call that
/// the stub engine does not make) says `probe`. Whatever it says, the exact restore fails on this
/// machine, so the release path that handles it must ask for the adapter fallback; startup itself
/// starts nothing, and the spawn point (reached after the DNS cache and the watchdogs are up)
/// starts it once.
async fn no_intent_startup_with_residual_probe(probe: std::result::Result<bool, ()>) -> Result<()> {
    unprovable_redirected_machine_without_wfp().await?;
    *TEST_RESIDUAL_PROBE.lock().unwrap() = Some(probe);

    let outcome = restore_on_service_start().await;
    let wanted = startup_dns_fallback_wanted();
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let before_spawn_point = crate::core::dns::test_hooks::take_automatic_resets();
    let resets = resets_after_the_spawn_point().await;
    let reset_adapters = crate::core::dns::test_hooks::take_last_automatic_reset();
    *TEST_RESIDUAL_PROBE.lock().unwrap() = None;
    crate::core::dns::test_hooks::reset_fallback_hooks();

    outcome?;
    assert!(wanted, "the general-release path must request the DNS fallback after its WFP removal");
    assert_eq!(before_spawn_point, 0, "startup restore itself starts no fallback");
    assert_eq!(resets, 1, "the spawn point starts it exactly once");
    assert_eq!(reset_adapters, vec!["{ETHERNET}".to_owned()]);
    assert!(ARMED.lock().unwrap().is_none());

    cleanup().await;
    Ok(())
}

/// Residual WFP filters without any intent record: released through the general-release path,
/// which used to log a failed DNS restore and move on.
#[tokio::test]
#[serial]
async fn startup_with_residual_filters_and_no_intent_requests_the_dns_fallback() -> Result<()> {
    no_intent_startup_with_residual_probe(Ok(true)).await
}

/// The residual probe itself failing counts as "residual" (it cannot prove a clean machine), so it
/// takes the same general-release path and needs the same fallback.
#[tokio::test]
#[serial]
async fn startup_whose_residual_probe_fails_requests_the_dns_fallback() -> Result<()> {
    no_intent_startup_with_residual_probe(Err(())).await
}

/// Corrupt intent bytes cannot prove a strict opt-in and are released; same fallback.
#[tokio::test]
#[serial]
async fn startup_with_a_corrupt_intent_requests_the_dns_fallback() -> Result<()> {
    unprovable_redirected_machine_without_wfp().await?;
    atomic_write(&intent_path(), b"{ this is not an intent").await?;

    let outcome = restore_on_service_start().await;
    let wanted = startup_dns_fallback_wanted();
    let resets = resets_after_the_spawn_point().await;
    crate::core::dns::test_hooks::reset_fallback_hooks();

    outcome?;
    assert!(wanted, "the corrupt-intent release must request the DNS fallback");
    assert_eq!(resets, 1);

    cleanup().await;
    Ok(())
}

/// The detached startup release retry (the stale-filter retry loop) releases through the same
/// general-release path when the intent is missing or wanted but unusable.
#[tokio::test]
#[serial]
async fn the_startup_release_retry_requests_the_dns_fallback_when_it_releases_generally() -> Result<()> {
    unprovable_redirected_machine_without_wfp().await?;

    spawn_startup_release_retry();
    let finished = eventually(|| !STARTUP_RELEASE_RETRY_RUNNING.load(Ordering::Acquire)).await;
    let wanted = startup_dns_fallback_wanted();
    let resets = resets_after_the_spawn_point().await;
    crate::core::dns::test_hooks::reset_fallback_hooks();

    assert!(finished, "the retry loop ends after its release");
    assert!(wanted, "the retry loop's general release must request the DNS fallback");
    assert_eq!(resets, 1);

    cleanup().await;
    Ok(())
}

/// A Connect arms through `WFP_OPERATION`, but an attempt does not hold it (it is held only for the
/// check that starts the attempt), so the fence is the in-progress marker: while an attempt waits
/// for the DNS lock a Connect that cannot get through the fence in its wait is refused, instead of
/// arming in the middle of the attempt and having its freshly redirected DNS reset, or queueing
/// behind it for as long as the attempt takes.
#[tokio::test]
#[serial]
async fn a_connect_is_refused_while_a_startup_fallback_attempt_waits_for_the_dns_lock() -> Result<()> {
    let _fixture = FallbackFixture::new();
    unprovable_redirected_machine_without_wfp().await?;
    let dns_lock = crate::core::dns::test_hooks::hold_dns_operation().await;

    let task = spawn_dns_fallback_within(
        std::time::Duration::from_secs(10),
        std::time::Duration::from_millis(20),
    );
    let marked = eventually(|| DNS_FALLBACK_IN_PROGRESS.load(Ordering::Acquire)).await;
    let wfp_free_while_waiting = WFP_OPERATION.try_lock().is_ok();
    // Bounded by the test: a Connect that queued behind an attempt waiting for the DNS lock this
    // test holds would otherwise never return.
    let refused = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        connect_waiting(std::time::Duration::from_millis(300)),
    )
    .await;
    let armed_while_waiting = ARMED.lock().unwrap().is_some();
    let resets_while_waiting = crate::core::dns::test_hooks::take_automatic_resets();
    drop(dns_lock);
    tokio::time::timeout(std::time::Duration::from_secs(5), task)
        .await
        .expect("the attempt finishes once the DNS lock is free")
        .unwrap();
    let resets = crate::core::dns::test_hooks::take_automatic_resets();
    let marker_after = DNS_FALLBACK_IN_PROGRESS.load(Ordering::Acquire);
    let connect_after = connect_waiting(std::time::Duration::from_millis(300)).await;
    let armed_after = ARMED.lock().unwrap().is_some();
    crate::core::dns::test_hooks::reset_fallback_hooks();

    assert!(marked, "an attempt waiting for the DNS lock must have set the in-progress marker");
    assert!(
        wfp_free_while_waiting,
        "the attempt must not hold the WFP lock while it waits: the fence is the marker"
    );
    assert_refused_while_dns_is_still_being_written(
        refused.expect("a Connect must be refused by the marker, not queue behind the attempt"),
    );
    assert!(!armed_while_waiting, "the Connect armed in the middle of the attempt");
    assert_eq!(resets_while_waiting, 0);
    assert_eq!(resets, 1, "the attempt ran in full");
    assert!(!marker_after, "the marker is cleared when the attempt returns");
    connect_after?;
    assert!(armed_after, "once the attempt is over the Connect arms");

    cleanup().await;
    Ok(())
}

/// Protection enabled again (without a WFP arm in the way) while the attempt waited for the DNS
/// lock is caught by the re-check under the lock: nothing is reset, the policy stays, and the
/// task stops at once instead of retrying.
#[tokio::test]
#[serial]
async fn the_startup_fallback_stops_when_protection_is_wanted_again_while_it_waits_for_the_dns_lock() -> Result<()> {
    unprovable_redirected_machine_without_wfp().await?;
    crate::core::dns::test_hooks::take_encrypted_restores();
    let dns_lock = crate::core::dns::test_hooks::hold_dns_operation().await;

    let task = spawn_dns_fallback_within(
        std::time::Duration::from_secs(5),
        std::time::Duration::from_millis(20),
    );
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    crate::core::dns::test_hooks::set_protection_wanted(true);
    drop(dns_lock);
    tokio::time::timeout(std::time::Duration::from_secs(3), task)
        .await
        .expect("a superseded attempt ends the task")
        .unwrap();
    let resets = crate::core::dns::test_hooks::take_automatic_resets();
    let policy_restores = crate::core::dns::test_hooks::take_encrypted_restores();
    crate::core::dns::test_hooks::reset_fallback_hooks();

    assert_eq!(resets, 0, "the new session's redirect is not reset");
    assert_eq!(policy_restores, 0);

    cleanup().await;
    Ok(())
}

/// The engine answers the collect and is claimed right after, so the effective read is refused
/// while the registry already shows the user's servers. That is "busy" and must be retried, not
/// an answer that ends the task; the adapter is reset after the claim is returned.
#[tokio::test]
#[serial]
async fn the_startup_fallback_retries_when_the_effective_read_is_refused_after_the_collect() -> Result<()> {
    cleanup().await;
    remove_superseded_snapshots().await;
    atomic_write(
        &dns_snapshot_path(),
        &serde_json::to_vec_pretty(&redirected_snapshot())?,
    )
    .await?;
    crate::core::dns::test_hooks::reset_fallback_hooks();
    crate::core::dns::test_hooks::set_collected_adapters(redirected_snapshot().adapters);
    crate::core::dns::test_hooks::set_effective_dns(vec![
        ("{ETHERNET}".to_owned(), vec!["198.18.0.2".parse().unwrap()]),
        ("{WIFI}".to_owned(), vec!["8.8.8.8".parse().unwrap()]),
    ]);
    simulate_machine_still_on_loopback_dns();
    crate::core::dns::test_hooks::park_claim_after("collect", 1);

    let task = spawn_dns_fallback_within(
        std::time::Duration::from_secs(10),
        std::time::Duration::from_millis(20),
    );
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let finished_while_busy = task.is_finished();
    let while_busy = crate::core::dns::test_hooks::take_automatic_resets();
    crate::core::dns::test_hooks::release_parked_claim();
    tokio::time::timeout(std::time::Duration::from_secs(5), task)
        .await
        .expect("the task finishes once the claim is returned")
        .unwrap();
    let resets = crate::core::dns::test_hooks::take_automatic_resets();
    let reset_adapters = crate::core::dns::test_hooks::take_last_automatic_reset();
    crate::core::dns::test_hooks::reset_fallback_hooks();

    assert!(!finished_while_busy, "a refused read is busy, which is retried, not an answer");
    assert_eq!(while_busy, 0);
    assert_eq!(resets, 1);
    assert_eq!(reset_adapters, vec!["{ETHERNET}".to_owned()]);

    cleanup().await;
    Ok(())
}

/// The Service binary starts the startup fallback only after the DNS status cache is initialised
/// and the watchdogs and the startup reconcile are done, right before the IPC supervisor serves,
/// in both the SCM path and the standalone path. A task started earlier takes the DNS lock ahead of
/// `initialize_protected_dns_status` and delays the pipe the release worker waits for.
#[test]
fn the_service_binary_starts_the_startup_fallback_after_the_cache_and_watchdogs_in_both_paths() {
    let source = include_str!("../../bin/service.rs");
    let mut from = 0;
    let mut paths = 0;
    while let Some(start) = source[from..].find("restore_windows_kill_switch().await") {
        let start = from + start;
        let tail = &source[start..];
        let at = |needle: &str| {
            tail.find(needle)
                .unwrap_or_else(|| panic!("`{needle}` must follow the startup restore"))
        };
        let order = [
            at("initialize_protected_dns_status().await"),
            at("spawn_protected_dns_watchdog()"),
            at("spawn_windows_kill_switch_watchdog()"),
            at("reconcile_startup_and_restore().await"),
            at("spawn_startup_dns_fallback_if_wanted()"),
            at("run_ipc_supervisor_until_shutdown("),
        ];
        assert!(
            order.windows(2).all(|pair| pair[0] < pair[1]),
            "the fallback must start after the cache, the watchdogs and the reconcile, and before \
             the IPC supervisor serves: {order:?}"
        );
        paths += 1;
        from = start + 1;
    }
    assert_eq!(paths, 2, "the SCM path and the standalone path both restore and must both spawn");
}

// --- Round 2 review of the startup fallback: marker fence, liveness, retirement exit ---

/// Panic-safe state for a fallback test: dropping it clears the in-progress marker, the startup
/// request flags, the removal-failure seam, every stub engine hook (claims, faults, adapters,
/// effective DNS) and the armed state, so an assertion that fails midway cannot leave a stub
/// adapter on 198.18.0.2 or a parked claim for the tests that run after it. (The on-disk files
/// are cleared by the next test's `cleanup()`.)
struct FallbackFixture;

impl FallbackFixture {
    fn new() -> Self {
        Self
    }
}

impl Drop for FallbackFixture {
    fn drop(&mut self) {
        DNS_FALLBACK_IN_PROGRESS.store(false, Ordering::Release);
        STARTUP_RETIREMENT_OWES_DNS_FALLBACK.store(false, Ordering::Release);
        STARTUP_DNS_FALLBACK_WANTED.store(false, Ordering::Release);
        STARTUP_DNS_FALLBACK_OPEN.store(false, Ordering::Release);
        TEST_REMOVE_FAILURE.store(false, Ordering::Relaxed);
        *TEST_RESIDUAL_PROBE.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        *ARMED.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        crate::core::dns::test_hooks::reset_fallback_hooks();
    }
}

/// A Connect's arm with the time it waits for a network restore injected.
async fn connect_waiting(wait: std::time::Duration) -> Result<()> {
    arm_bootstrap_waiting(&test_config(), "/opt/tono/mihomo", "owner-alice", None, wait).await
}

/// The arm was refused because a network restore is still writing DNS, with the stable prefix the
/// App keeps in its connect failure, and armed nothing.
fn assert_restore_in_progress(refused: Result<()>) {
    assert_refused_while_dns_is_still_being_written(refused);
    assert!(ARMED.lock().unwrap().is_none(), "a refused Connect must arm nothing");
}

/// The DNS fence (in-progress marker or an abandoned engine writer) is the only refusal that
/// says a restore is still writing DNS. A wait that only ran out of time on the WFP lock is a
/// different sentence.
fn assert_refused_while_dns_is_still_being_written(refused: Result<()>) {
    let message = format!("{:#}", refused.expect_err("the Connect must be refused"));
    assert!(message.contains(NETWORK_RESTORE_IN_PROGRESS_PREFIX), "{message}");
    assert!(message.contains("still writing DNS"), "{message}");
    assert!(message.contains("retry in a few seconds"), "{message}");
}

/// A Connect is refused while the in-progress marker is set, after waiting for it, and arms as
/// soon as the marker is cleared.
#[tokio::test]
#[serial]
async fn a_connect_is_refused_with_the_restore_in_progress_prefix_while_the_marker_is_set() -> Result<()> {
    let _fixture = FallbackFixture::new();
    unprovable_redirected_machine_without_wfp().await?;
    DNS_FALLBACK_IN_PROGRESS.store(true, Ordering::Release);

    let started = std::time::Instant::now();
    let refused = connect_waiting(std::time::Duration::from_millis(300)).await;
    let waited = started.elapsed();
    let wfp_free = WFP_OPERATION.try_lock().is_ok();
    assert_restore_in_progress(refused);
    DNS_FALLBACK_IN_PROGRESS.store(false, Ordering::Release);
    connect_waiting(std::time::Duration::from_millis(300)).await?;
    let armed = ARMED.lock().unwrap().is_some();
    crate::core::dns::test_hooks::reset_fallback_hooks();

    assert!(waited >= std::time::Duration::from_millis(250), "refused after only {waited:?}");
    assert!(wfp_free, "a refused Connect must not keep the WFP lock");
    assert!(armed);

    cleanup().await;
    Ok(())
}

/// Exercise the production strict-bound entry, not just the ordinary test-budget entry. A strict
/// contract must not bypass the DNS writer fence, and after it clears only cloud grants survive.
#[tokio::test]
#[serial]
async fn a_strict_start_waits_for_the_dns_fence_before_persisting_its_cloud_only_contract() -> Result<()> {
    let _fixture = FallbackFixture::new();
    unprovable_redirected_machine_without_wfp().await?;
    let contract = StrictContract {
        runtime_sha256: strict_runtime_digest("admitted graph"),
        config_path: None,
        session_token_hash: "token-hash".into(),
        generation: None,
        release_generation: 0,
        physical_interface: "Ethernet 7".into(),
        exit_endpoints: test_config().proxy_endpoints,
    };
    let mut config = test_config_with_direct();
    config.proxy_endpoints[0].ip = "9.9.9.9".into();
    DNS_FALLBACK_IN_PROGRESS.store(true, Ordering::Release);

    let refused = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        arm_bootstrap_bound(&config, "/opt/tono/sing-box", "owner-alice", Some(contract.clone())),
    )
    .await
    .expect("production arm refuses within its five-second fence budget");
    assert_restore_in_progress(refused);
    assert!(!strict_recovery_required(), "a refused arm must persist no strict hold");
    assert!(tokio::fs::metadata(intent_path()).await.is_err());

    DNS_FALLBACK_IN_PROGRESS.store(false, Ordering::Release);
    arm_bootstrap_bound(&config, "/opt/tono/sing-box", "owner-alice", Some(contract)).await?;
    let armed = armed_guard().clone().expect("strict arm after the fence cleared");
    assert!(armed.intent.strict_kill_switch);
    assert!(strict_recovery_required());
    assert_eq!(armed.intent.endpoints[0].ip, "8.8.8.8");
    assert!(armed.intent.api_host_ips.is_empty());
    assert!(armed.direct_endpoints.is_empty());
    cleanup().await;
    Ok(())
}

/// An abandoned engine call holds the DNS engine's claim for an unbounded time and its thread may
/// still be writing: a Connect waits for it, and arms if it returns inside the wait.
#[tokio::test]
#[serial]
async fn a_connect_waits_for_an_abandoned_engine_call_and_arms_once_it_returns() -> Result<()> {
    let _fixture = FallbackFixture::new();
    unprovable_redirected_machine_without_wfp().await?;
    let claim = crate::core::dns::test_hooks::park_engine_call().await;
    let claim_held = crate::core::dns::engine_claim_is_held();

    let connect = tokio::spawn(connect_waiting(std::time::Duration::from_secs(5)));
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let finished_while_claimed = connect.is_finished();
    let armed_while_claimed = ARMED.lock().unwrap().is_some();
    drop(claim);
    let outcome = tokio::time::timeout(std::time::Duration::from_secs(3), connect)
        .await
        .expect("the Connect arms within its wait once the claim is returned")
        .unwrap();
    let armed = ARMED.lock().unwrap().is_some();
    crate::core::dns::test_hooks::reset_fallback_hooks();

    assert!(claim_held);
    assert!(!finished_while_claimed, "the Connect did not wait for the abandoned writer");
    assert!(!armed_while_claimed);
    outcome?;
    assert!(armed);

    cleanup().await;
    Ok(())
}

/// The claim never comes back inside the wait: the Connect is refused, not queued.
#[tokio::test]
#[serial]
async fn a_connect_is_refused_while_an_abandoned_engine_call_still_holds_the_claim() -> Result<()> {
    let _fixture = FallbackFixture::new();
    unprovable_redirected_machine_without_wfp().await?;
    let claim = crate::core::dns::test_hooks::park_engine_call().await;

    let started = std::time::Instant::now();
    let refused = connect_waiting(std::time::Duration::from_millis(300)).await;
    let waited = started.elapsed();
    assert_restore_in_progress(refused);
    drop(claim);
    crate::core::dns::test_hooks::reset_fallback_hooks();

    assert!(waited >= std::time::Duration::from_millis(250), "refused after only {waited:?}");

    cleanup().await;
    Ok(())
}

/// The adapter reset itself overruns its engine deadline: the blocking writer is abandoned and
/// still holds the claim. The attempt returns and clears the marker, a Connect is still fenced (by
/// the claim), nothing was applied, and once the writer returns the next attempt starts afresh.
#[tokio::test]
#[serial]
async fn an_attempt_whose_engine_call_times_out_returns_clears_the_marker_and_leaves_the_claim_as_the_fence()
-> Result<()> {
    let _fixture = FallbackFixture::new();
    unprovable_redirected_machine_without_wfp().await?;
    crate::core::dns::test_hooks::set_engine_call_times_out("reset families");

    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        spawn_dns_fallback_with(
            std::time::Duration::ZERO,
            std::time::Duration::from_millis(20),
            crate::core::dns::DNS_FALLBACK_ATTEMPT_BUDGET,
            crate::core::dns::DNS_FALLBACK_FILE_READ_TIMEOUT,
        ),
    )
    .await
    .expect("an attempt returns even when its engine call timed out")
    .unwrap();
    let marker = DNS_FALLBACK_IN_PROGRESS.load(Ordering::Acquire);
    let claim_held = crate::core::dns::engine_claim_is_held();
    let wfp_free = WFP_OPERATION.try_lock().is_ok();
    let resets_after_timeout = crate::core::dns::test_hooks::take_automatic_resets();
    let refused = connect_waiting(std::time::Duration::from_millis(300)).await;
    assert_restore_in_progress(refused);

    crate::core::dns::test_hooks::release_parked_claim();
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        spawn_dns_fallback_with(
            std::time::Duration::ZERO,
            std::time::Duration::from_millis(20),
            crate::core::dns::DNS_FALLBACK_ATTEMPT_BUDGET,
            crate::core::dns::DNS_FALLBACK_FILE_READ_TIMEOUT,
        ),
    )
    .await
    .expect("the next attempt finishes")
    .unwrap();
    let resets = crate::core::dns::test_hooks::take_automatic_resets();
    let reset_adapters = crate::core::dns::test_hooks::take_last_automatic_reset();
    let claim_after = crate::core::dns::engine_claim_is_held();
    crate::core::dns::test_hooks::reset_fallback_hooks();

    assert!(!marker, "the marker is cleared when the attempt returns");
    assert!(claim_held, "the abandoned writer's claim is the fence that remains");
    assert!(wfp_free, "an attempt that returned holds no WFP lock");
    assert_eq!(resets_after_timeout, 0, "a timed-out reset applied nothing");
    assert!(!claim_after);
    assert_eq!(resets, 1, "the next attempt, after the writer returned, reset the adapter");
    assert_eq!(reset_adapters, vec!["{ETHERNET}".to_owned()]);

    cleanup().await;
    Ok(())
}

/// One of the attempt's two file reads never finishes. The attempt ends at the injected file
/// timeout (5 s in production) with an ordinary error, so the loop stops instead of retrying, and
/// it holds nothing: no marker, no WFP lock, no engine claim, no reset.
async fn a_hung_file_read_ends_the_attempt_at_the_file_timeout(read: &'static str) -> Result<()> {
    let _fixture = FallbackFixture::new();
    unprovable_redirected_machine_without_wfp().await?;
    crate::core::dns::test_hooks::set_file_read_hangs(Some(read));

    let started = std::time::Instant::now();
    let finished = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        spawn_dns_fallback_with(
            std::time::Duration::from_secs(10),
            std::time::Duration::from_millis(20),
            crate::core::dns::DNS_FALLBACK_ATTEMPT_BUDGET,
            std::time::Duration::from_millis(300),
        ),
    )
    .await;
    let elapsed = started.elapsed();
    crate::core::dns::test_hooks::set_file_read_hangs(None);
    let marker = DNS_FALLBACK_IN_PROGRESS.load(Ordering::Acquire);
    let wfp_free = WFP_OPERATION.try_lock().is_ok();
    let claim = crate::core::dns::engine_claim_is_held();
    let resets = crate::core::dns::test_hooks::take_automatic_resets();
    crate::core::dns::test_hooks::reset_fallback_hooks();

    finished
        .expect("a hung file read must end the attempt, and the loop must stop, at the file timeout")
        .unwrap();
    assert!(elapsed >= std::time::Duration::from_millis(250), "ended after only {elapsed:?}");
    assert!(elapsed < std::time::Duration::from_secs(2), "took {elapsed:?}");
    assert!(!marker && wfp_free && !claim);
    assert_eq!(resets, 0);

    cleanup().await;
    Ok(())
}

#[tokio::test]
#[serial]
async fn a_hung_snapshot_read_ends_the_attempt_at_the_file_timeout() -> Result<()> {
    a_hung_file_read_ends_the_attempt_at_the_file_timeout("snapshot").await
}

#[tokio::test]
#[serial]
async fn a_hung_retirement_marker_read_ends_the_attempt_at_the_file_timeout() -> Result<()> {
    a_hung_file_read_ends_the_attempt_at_the_file_timeout("retirement").await
}

/// Every engine call of one attempt is given what is left of the attempt's budget, not its own
/// full budget: slow-but-successful calls cannot add up past it. The stub makes each call take
/// 150 ms against a 400 ms attempt; the budgets handed out shrink, the attempt ends when one call
/// no longer fits, and it holds nothing afterwards.
#[tokio::test]
#[serial]
async fn the_engine_calls_of_one_attempt_share_one_cumulative_deadline() -> Result<()> {
    let _fixture = FallbackFixture::new();
    unprovable_redirected_machine_without_wfp().await?;
    crate::core::dns::test_hooks::set_engine_call_delay(None, std::time::Duration::from_millis(150));

    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        spawn_dns_fallback_with(
            std::time::Duration::ZERO,
            std::time::Duration::from_millis(20),
            std::time::Duration::from_millis(400),
            crate::core::dns::DNS_FALLBACK_FILE_READ_TIMEOUT,
        ),
    )
    .await
    .expect("the attempt ends")
    .unwrap();
    let budgets = crate::core::dns::test_hooks::take_engine_call_budgets();
    let marker = DNS_FALLBACK_IN_PROGRESS.load(Ordering::Acquire);
    let wfp_free = WFP_OPERATION.try_lock().is_ok();
    let resets = crate::core::dns::test_hooks::take_automatic_resets();
    crate::core::dns::test_hooks::reset_fallback_hooks();

    assert!(budgets.len() >= 2, "{budgets:?}");
    assert!(
        budgets[0].1 <= std::time::Duration::from_millis(400),
        "the first call got its own budget, not what the attempt had left: {budgets:?}"
    );
    assert!(
        budgets.windows(2).all(|pair| pair[1].1 < pair[0].1),
        "the budgets must shrink as the attempt's deadline nears: {budgets:?}"
    );
    assert!(!marker && wfp_free, "an attempt that ended holds nothing");
    assert_eq!(resets, 0, "the reset call did not fit in the attempt's budget");

    cleanup().await;
    Ok(())
}

/// An attempt that is already out of time starts no engine call at all; its timeout is retried
/// like a busy engine until the loop's own bound, and it leaves nothing held.
#[tokio::test]
#[serial]
async fn an_attempt_that_is_out_of_time_starts_no_engine_call_and_is_retried_until_the_bound() -> Result<()> {
    let _fixture = FallbackFixture::new();
    unprovable_redirected_machine_without_wfp().await?;

    let started = std::time::Instant::now();
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        spawn_dns_fallback_with(
            std::time::Duration::from_millis(300),
            std::time::Duration::from_millis(20),
            std::time::Duration::ZERO,
            crate::core::dns::DNS_FALLBACK_FILE_READ_TIMEOUT,
        ),
    )
    .await
    .expect("the loop ends at its bound")
    .unwrap();
    let elapsed = started.elapsed();
    let budgets = crate::core::dns::test_hooks::take_engine_call_budgets();
    let marker = DNS_FALLBACK_IN_PROGRESS.load(Ordering::Acquire);
    let wfp_free = WFP_OPERATION.try_lock().is_ok();
    let resets = crate::core::dns::test_hooks::take_automatic_resets();
    crate::core::dns::test_hooks::reset_fallback_hooks();

    assert!(budgets.is_empty(), "no engine call may start past the deadline: {budgets:?}");
    assert_eq!(resets, 0);
    assert!(elapsed >= std::time::Duration::from_millis(280), "gave up after only {elapsed:?}");
    assert!(!marker && wfp_free);

    cleanup().await;
    Ok(())
}

/// The emergency disarm's single attempt runs under the `WFP_OPERATION` the disarm already holds;
/// it still sets the in-progress marker for its duration and clears it when it returns.
#[tokio::test]
#[serial]
async fn the_emergency_attempt_sets_the_marker_and_clears_it() -> Result<()> {
    let _fixture = FallbackFixture::new();
    arm_an_unprovable_redirected_machine().await?;
    crate::core::dns::test_hooks::set_engine_call_delay(Some("reset families"), std::time::Duration::from_millis(400));

    let emergency = tokio::spawn(emergency_disarm_windows_kill_switch());
    let marked = eventually(|| DNS_FALLBACK_IN_PROGRESS.load(Ordering::Acquire)).await;
    let holds_wfp = WFP_OPERATION.try_lock().is_err();
    let result = tokio::time::timeout(std::time::Duration::from_secs(5), emergency)
        .await
        .expect("the emergency disarm finishes")
        .unwrap();
    let marker_after = DNS_FALLBACK_IN_PROGRESS.load(Ordering::Acquire);
    let resets = crate::core::dns::test_hooks::take_automatic_resets();
    crate::core::dns::test_hooks::reset_fallback_hooks();

    assert!(result.is_err(), "the original DNS error is still returned");
    assert!(marked, "the attempt must set the marker while it runs");
    assert!(holds_wfp, "the emergency disarm keeps its WFP lock for the whole disarm");
    assert!(!marker_after, "the marker is cleared when the attempt returns");
    assert_eq!(resets, 1);

    cleanup().await;
    Ok(())
}

/// The startup retirement of an unverified barrier releases general traffic even though the DNS
/// restore failed, and that is a startup release path like the others: it asks for the adapter
/// fallback, and the Service binary's spawn point starts it. (The runtime unhealthy-session
/// release does not.) Without it the machine is released and left on the dead Tono resolver, since
/// the desired-Core restore is skipped and nothing else would reset the adapters.
#[tokio::test]
#[serial]
async fn startup_retirement_of_an_unverified_barrier_requests_the_dns_fallback_when_it_releases() -> Result<()> {
    let _fixture = FallbackFixture::new();
    unprovable_redirected_machine_without_wfp().await?;
    let mut intent = valid_intent(KillSwitchStatusMode::Blocked, true);
    intent.verified = Some(false);
    atomic_write(&intent_path(), &serde_json::to_vec_pretty(&intent)?).await?;

    restore_on_service_start().await?;
    let requested_before = startup_dns_fallback_wanted();
    let armed_before = ARMED.lock().unwrap().is_some();
    let outcome = retire_unverified_on_service_start().await;
    let released = ARMED.lock().unwrap().is_none() && !status().await.wanted;
    let wanted = startup_dns_fallback_wanted();
    let resets = resets_after_the_spawn_point().await;
    let reset_adapters = crate::core::dns::test_hooks::take_last_automatic_reset();
    crate::core::dns::test_hooks::reset_fallback_hooks();

    assert!(armed_before && !requested_before, "the restore itself requests nothing for a wanted intent");
    assert!(outcome.is_err(), "an unclean retirement is still reported to the caller");
    assert!(released, "non-strict startup recovery releases general traffic");
    assert!(wanted, "the retirement's release must request the adapter fallback");
    assert_eq!(resets, 1, "the spawn point starts the fallback, which resets the adapter once");
    assert_eq!(reset_adapters, vec!["{ETHERNET}".to_owned()]);

    cleanup().await;
    Ok(())
}

// --- Round 3 review of the startup fallback: retirement retry, deadline error, arm bound ---

/// The startup retirement of an unverified barrier could not restore DNS exactly and its own WFP
/// removal failed, so it returned before registering the request and left the core-window retry
/// pending. The retry (`release_unproven_wanted_session_unlocked`, from the core-window reconcile)
/// then removes WFP after another failed restore: the machine is released, so it owes the
/// request, and the spawn point starts the fallback.
#[tokio::test]
#[serial]
async fn the_core_window_retry_of_a_failed_startup_retirement_requests_the_dns_fallback() -> Result<()> {
    let _fixture = FallbackFixture::new();
    unprovable_redirected_machine_without_wfp().await?;
    let mut intent = valid_intent(KillSwitchStatusMode::Blocked, true);
    intent.verified = Some(false);
    atomic_write(&intent_path(), &serde_json::to_vec_pretty(&intent)?).await?;
    restore_on_service_start().await?;

    let failures = SimulatedStateFailures::arm_removal();
    let first = retire_unverified_on_service_start().await;
    let requested_after_first = startup_dns_fallback_wanted();
    let armed_after_first = ARMED.lock().unwrap().is_some();
    drop(failures);

    let retry = {
        let _operation = WFP_OPERATION.lock().await;
        reconcile_wanted_core_window_unlocked().await
    };
    let released = ARMED.lock().unwrap().is_none();
    let wanted = startup_dns_fallback_wanted();
    let resets = resets_after_the_spawn_point().await;
    let reset_adapters = crate::core::dns::test_hooks::take_last_automatic_reset();

    assert!(first.is_err(), "the first removal failed, so the retirement reports it");
    assert!(armed_after_first && !requested_after_first, "nothing was released or requested yet");
    retry?;
    assert!(released, "the retry removed WFP");
    assert!(wanted, "the retry released the machine after a failed restore and must request the fallback");
    assert_eq!(resets, 1, "the spawn point starts the fallback, which resets the adapter once");
    assert_eq!(reset_adapters, vec!["{ETHERNET}".to_owned()]);

    cleanup().await;
    Ok(())
}

/// The runtime release of an unhealthy session (a session that never went through a startup
/// retirement) still does not request the fallback.
#[tokio::test]
#[serial]
async fn the_core_window_release_of_an_ordinary_wanted_session_requests_no_dns_fallback() -> Result<()> {
    let _fixture = FallbackFixture::new();
    arm_an_unprovable_redirected_machine().await?;
    // Not a fresh Connect any more: its window ran out with no Core and nothing proven.
    FRESH_ARM_PROOF_PENDING.store(false, Ordering::Release);
    *WANTED_CORE_DEADLINE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(std::time::Instant::now());

    let outcome = {
        let _operation = WFP_OPERATION.lock().await;
        reconcile_wanted_core_window_unlocked().await
    };
    let released = ARMED.lock().unwrap().is_none();
    let wanted = startup_dns_fallback_wanted();

    outcome?;
    assert!(released);
    assert!(!wanted, "only a startup retirement that still owes the fallback may request it");

    cleanup().await;
    Ok(())
}

// --- Round 4 review: the retirement debt outlives a Connect that never commits ---

/// The startup retirement's first WFP removal failed, so the debt is set and the core window is
/// waiting to retry. A Connect then passes the fence and fails while persisting the new intent
/// (the persistent-state fault hook). The old session and the expired window stay. The debt must
/// stay too: the retry that finally removes WFP still registers the fallback. Clearing the debt
/// before that write commits releases the machine onto a dead resolver.
#[tokio::test]
#[serial]
async fn a_failed_connect_persist_keeps_the_retirement_debt_for_the_release_retry() -> Result<()> {
    let _fixture = FallbackFixture::new();
    unprovable_redirected_machine_without_wfp().await?;
    let mut intent = valid_intent(KillSwitchStatusMode::Blocked, true);
    intent.verified = Some(false);
    atomic_write(&intent_path(), &serde_json::to_vec_pretty(&intent)?).await?;
    restore_on_service_start().await?;

    let removal = SimulatedStateFailures::arm_removal();
    let first = retire_unverified_on_service_start().await;
    let owes_after_first = STARTUP_RETIREMENT_OWES_DNS_FALLBACK.load(Ordering::Acquire);
    let armed_after_first = ARMED.lock().unwrap().is_some();
    drop(removal);

    let persist = SimulatedStateFailures::arm(true, false);
    let connect = connect_waiting(std::time::Duration::from_millis(300)).await;
    drop(persist);
    let owes_after_connect = STARTUP_RETIREMENT_OWES_DNS_FALLBACK.load(Ordering::Acquire);
    let still_old_session = ARMED.lock().unwrap().is_some();

    let retry = {
        let _operation = WFP_OPERATION.lock().await;
        reconcile_wanted_core_window_unlocked().await
    };
    let released = ARMED.lock().unwrap().is_none();
    let wanted = startup_dns_fallback_wanted();

    assert!(first.is_err(), "the first removal failed, so the retirement reports it");
    assert!(
        armed_after_first && owes_after_first,
        "the failed retirement leaves the old session and the DNS debt"
    );
    let connect_message = format!("{:#}", connect.expect_err("the Connect's intent write failed"));
    assert!(
        connect_message.contains("simulated persistent-state write failure"),
        "{connect_message}"
    );
    assert!(still_old_session, "a failed persist leaves the old session armed");
    assert!(
        owes_after_connect,
        "the debt stays until the new intent is committed and ARMED is the new session"
    );
    retry?;
    assert!(released, "the retry removed WFP");
    assert!(
        wanted,
        "the retry released the machine after a failed restore and must still request the fallback"
    );

    cleanup().await;
    Ok(())
}

/// The attempt's deadline runs out before the effective read, while the registry is already on the
/// user's servers and the DNS Client still resolves through 198.18.0.2. The attempt is the timeout
/// error, so the loop retries it (a fresh budget), and the next attempt resets the adapter.
#[tokio::test]
#[serial]
async fn an_attempt_whose_deadline_is_spent_before_the_effective_read_is_retried_and_resets_next() -> Result<()> {
    let _fixture = FallbackFixture::new();
    cleanup().await;
    remove_superseded_snapshots().await;
    atomic_write(
        &dns_snapshot_path(),
        &serde_json::to_vec_pretty(&redirected_snapshot())?,
    )
    .await?;
    crate::core::dns::test_hooks::reset_fallback_hooks();
    crate::core::dns::test_hooks::set_collected_adapters(redirected_snapshot().adapters);
    crate::core::dns::test_hooks::set_effective_dns(vec![
        ("{ETHERNET}".to_owned(), vec!["198.18.0.2".parse().unwrap()]),
        ("{WIFI}".to_owned(), vec!["8.8.8.8".parse().unwrap()]),
    ]);
    simulate_machine_still_on_loopback_dns();
    crate::core::dns::test_hooks::set_spend_after("collect", 1, std::time::Duration::from_millis(400));

    tokio::time::timeout(
        std::time::Duration::from_secs(8),
        spawn_dns_fallback_with(
            std::time::Duration::from_secs(10),
            std::time::Duration::from_millis(20),
            std::time::Duration::from_millis(300),
            crate::core::dns::DNS_FALLBACK_FILE_READ_TIMEOUT,
        ),
    )
    .await
    .expect("the retried attempt finishes")
    .unwrap();
    let resets = crate::core::dns::test_hooks::take_automatic_resets();
    let reset_adapters = crate::core::dns::test_hooks::take_last_automatic_reset();

    assert_eq!(resets, 1, "the first attempt's timeout must be retried, and the second resets");
    assert_eq!(reset_adapters, vec!["{ETHERNET}".to_owned()]);

    cleanup().await;
    Ok(())
}

/// The WFP lock is held by someone else for longer than the Connect's wait (a release in
/// progress): the Connect is refused at the wait, keeping the prefix but saying another network
/// operation is still in progress, instead of queueing for as long as the holder takes or claiming
/// a DNS writer is still going. Once the lock is free it arms.
#[tokio::test]
#[serial]
async fn a_connect_is_refused_at_its_wait_when_the_wfp_lock_stays_held() -> Result<()> {
    let _fixture = FallbackFixture::new();
    unprovable_redirected_machine_without_wfp().await?;
    let held = WFP_OPERATION.lock().await;

    let started = std::time::Instant::now();
    // Bounded by the test, so that the unbounded acquisition fails the assertion instead of hanging.
    let refused = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        connect_waiting(std::time::Duration::from_millis(300)),
    )
    .await;
    let waited = started.elapsed();
    drop(held);
    let armed_after = connect_waiting(std::time::Duration::from_millis(300)).await;

    let message = format!(
        "{:#}",
        refused
            .expect("a Connect must be refused at its wait, not queue behind the WFP lock holder")
            .expect_err("the Connect must be refused")
    );
    assert!(message.contains(NETWORK_RESTORE_IN_PROGRESS_PREFIX), "{message}");
    assert!(
        message.contains("another network operation is still in progress"),
        "{message}"
    );
    assert!(
        !message.contains("still writing DNS"),
        "a WFP lock wait is not a DNS writer: {message}"
    );
    assert!(message.contains("retry in a few seconds"), "{message}");
    assert!(waited >= std::time::Duration::from_millis(250), "refused after only {waited:?}");
    assert!(waited < std::time::Duration::from_secs(2), "waited {waited:?}");
    armed_after?;
    assert!(ARMED.lock().unwrap().is_some());

    cleanup().await;
    Ok(())
}

// --- The uninstall-only escalation ladder ---

/// Opts the *process* into `dns::restore_for_uninstall`, exactly as `uninstall_service.rs`
/// does, and takes it back out again so no other test inherits it.
struct UninstallLadderOptIn;

impl UninstallLadderOptIn {
    fn enter() -> Self {
        // SAFETY: every test that uses this is `#[serial]`, so no other thread in this
        // binary is reading or writing the environment while it is set.
        unsafe { std::env::set_var(UNINSTALL_LADDER_ENV, "1") };
        Self
    }
}

impl Drop for UninstallLadderOptIn {
    fn drop(&mut self) {
        // SAFETY: as above.
        unsafe { std::env::remove_var(UNINSTALL_LADDER_ENV) };
    }
}

/// A snapshot whose originals are ordinary public resolvers, so every adapter in it is one
/// Tono redirected and is therefore a legitimate target for the DHCP reset.
fn redirected_snapshot() -> crate::core::dns::DnsSnapshot {
    crate::core::dns::DnsSnapshot {
        version: 1,
        taken_at: 1,
        adapters: vec![
            crate::core::dns::AdapterDnsSnapshot {
                interface_guid: "{ETHERNET}".to_owned(),
                ipv4_name_server: Some("1.1.1.1".to_owned()),
                ..Default::default()
            },
            crate::core::dns::AdapterDnsSnapshot {
                interface_guid: "{WIFI}".to_owned(),
                ipv4_name_server: Some("8.8.8.8".to_owned()),
                ..Default::default()
            },
        ],
    }
}

/// Whether the ladder set the live snapshot aside under its `superseded` name instead of
/// deleting the user's only record of their original resolvers.
async fn superseded_snapshot_exists() -> bool {
    let paths = crate::service_paths();
    let directory = paths.persistent_state_dir();
    let Ok(mut entries) = tokio::fs::read_dir(&directory).await else {
        return false;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with("protected-dns.superseded-") {
            return true;
        }
    }
    false
}

async fn remove_superseded_snapshots() {
    let paths = crate::service_paths();
    let directory = paths.persistent_state_dir();
    let Ok(mut entries) = tokio::fs::read_dir(&directory).await else {
        return;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with("protected-dns.superseded-") {
            let _ = tokio::fs::remove_file(entry.path()).await;
        }
    }
}

/// Rung 1: nothing changes for a machine whose exact restore is provable. The ladder is an
/// escalation, not a shortcut — it must never reach for DHCP while the saved servers can be
/// put back.
#[tokio::test]
#[serial]
async fn uninstall_ladder_prefers_the_exact_restore() -> Result<()> {
    cleanup().await;
    remove_superseded_snapshots().await;
    let _opt_in = UninstallLadderOptIn::enter();
    arm_bootstrap(&test_config(), "/opt/tono/mihomo", "owner-alice").await?;
    atomic_write(
        &dns_snapshot_path(),
        &serde_json::to_vec_pretty(&crate::core::dns::DnsSnapshot {
            version: 1,
            taken_at: 1,
            adapters: Vec::new(),
        })?,
    )
    .await?;

    emergency_disarm_windows_kill_switch()
        .await
        .expect("a provable restore reports plain success");

    assert!(ARMED.lock().unwrap().is_none());
    assert!(tokio::fs::metadata(dns_snapshot_path()).await.is_err());
    assert!(
        !superseded_snapshot_exists().await,
        "rung 1 must not leave a superseded snapshot behind"
    );
    cleanup().await;
    Ok(())
}

/// Rung 2 — the regression this ladder exists for. The machine is still resolving through
/// the loopback core when the exact restore is attempted, so the old code returned an
/// unqualified failure, `uninstall_service.rs` exited 3 and `installer.nsi` aborted: the
/// application could not be uninstalled at all. Now the adapters are reset to automatic
/// (DHCP), verified off the loopback resolver, and the failure carries the marker that lets
/// the uninstall continue.
#[tokio::test]
#[serial]
async fn uninstall_ladder_falls_back_to_automatic_dns_instead_of_becoming_unremovable()
-> Result<()> {
    cleanup().await;
    remove_superseded_snapshots().await;
    let _opt_in = UninstallLadderOptIn::enter();
    arm_bootstrap(&test_config(), "/opt/tono/mihomo", "owner-alice").await?;
    atomic_write(
        &dns_snapshot_path(),
        &serde_json::to_vec_pretty(&redirected_snapshot())?,
    )
    .await?;
    // The reported machine: the exact restore cannot be proven because adapters still read
    // as the loopback redirect. The DHCP reset is what clears that.
    simulate_machine_still_on_loopback_dns();

    let error = emergency_disarm_windows_kill_switch()
        .await
        .expect_err("an inexact restore is still reported, but as a continuable one");
    let message = format!("{error:#}");

    assert!(
        message.contains(crate::core::dns::DNS_RESTORED_AUTOMATIC_PREFIX),
        "the fallback must be reported with the marker the uninstaller keys its \
             continue-with-warning exit code off: {message}"
    );
    assert!(
        !message.contains(crate::core::dns::DNS_UNINSTALL_STILL_ON_LOOPBACK_PREFIX),
        "{message}"
    );
    // The invariant: the marker may only ever be produced once the barrier is gone.
    assert!(
        ARMED.lock().unwrap().is_none(),
        "the continuing outcome must never be reported while the kill switch is armed"
    );
    assert!(
        tokio::fs::metadata(intent_path()).await.is_err(),
        "a continuing uninstall must not leave an intent record that re-arms on reboot"
    );
    assert!(
        tokio::fs::metadata(dns_snapshot_path()).await.is_err(),
        "the redirect is gone, so the live snapshot must not survive to be replayed"
    );
    assert!(
        superseded_snapshot_exists().await,
        "the user's original servers must be retained under the superseded name, not deleted"
    );

    remove_superseded_snapshots().await;
    cleanup().await;
    Ok(())
}

/// Rung 3: DNS may still be stuck on Tono's resolver, but WFP is already gone. The error is
/// still reported (so the detail log can tell the user to flip DNS to Automatic), and it is
/// tagged with the continue marker so install/uninstall never dead-end as result 3.
#[tokio::test]
#[serial]
async fn uninstall_ladder_reports_stuck_dns_but_lets_uninstall_continue_after_wfp_is_gone()
-> Result<()> {
    cleanup().await;
    remove_superseded_snapshots().await;
    let _opt_in = UninstallLadderOptIn::enter();
    arm_bootstrap(&test_config(), "/opt/tono/mihomo", "owner-alice").await?;
    atomic_write(
        &dns_snapshot_path(),
        &serde_json::to_vec_pretty(&redirected_snapshot())?,
    )
    .await?;
    simulate_machine_still_on_loopback_dns();
    // Neither the exact restore nor the DHCP reset lands, so nothing takes the machine off
    // the loopback resolver.
    crate::core::dns::test_hooks::set_live_apply_fails(true);

    let error = emergency_disarm_windows_kill_switch()
        .await
        .expect_err("stuck DNS is still reported, but as a continuable outcome");
    let message = format!("{error:#}");

    assert!(
        message.contains(crate::core::dns::DNS_UNINSTALL_STILL_ON_LOOPBACK_PREFIX),
        "{message}"
    );
    assert!(
        message.contains(crate::core::dns::WFP_REMOVED_CONTINUE_PREFIX),
        "post-WFP DNS failure must carry the continue marker so result 3 cannot fire: \
             {message}"
    );
    assert!(
        message.contains("Automatic (DHCP)"),
        "the report has to tell the user what to do about DNS: {message}"
    );
    // The barrier is removed: being unable to remove the app *and* being blocked offline is
    // the worse end state, and the barrier is the half that makes them offline.
    assert!(ARMED.lock().unwrap().is_none());
    assert!(tokio::fs::metadata(intent_path()).await.is_err());
    assert!(
        tokio::fs::metadata(dns_snapshot_path()).await.is_ok(),
        "imperfect DNS restore preserves the snapshot so the user can recover originals"
    );
    assert!(!superseded_snapshot_exists().await);

    crate::core::dns::test_hooks::set_live_apply_fails(false);
    remove_superseded_snapshots().await;
    cleanup().await;
    Ok(())
}

/// BRICK-W4: once WFP was gone every DNS outcome carried `TONO_WFP_REMOVED`, so the
/// uninstall finished while Tono's NRPT catch-all still sent every lookup to 198.18.0.2. A
/// rule that cannot be removed has its own marker now, and that marker blocks.
#[tokio::test]
#[serial]
async fn emergency_disarm_blocks_uninstall_while_the_nrpt_rule_remains() -> Result<()> {
    cleanup().await;
    remove_superseded_snapshots().await;
    let _opt_in = UninstallLadderOptIn::enter();
    arm_bootstrap(&test_config(), "/opt/tono/mihomo", "owner-alice").await?;
    atomic_write(
        &dns_snapshot_path(),
        &serde_json::to_vec_pretty(&redirected_snapshot())?,
    )
    .await?;
    crate::core::dns::test_hooks::set_encrypted_restore_fails(true);

    let result = emergency_disarm_windows_kill_switch().await;
    crate::core::dns::test_hooks::set_encrypted_restore_fails(false);
    let message = format!(
        "{:#}",
        result.expect_err("a remaining NRPT rule must not read as a finished disarm")
    );

    assert!(message.starts_with("TONO_DNS_POLICY_REMAINS"), "{message}");
    assert!(
        message.contains(crate::core::dns::WFP_REMOVED_CONTINUE_PREFIX),
        "the DNS outcome follows the blocking marker, for the helper's final call: {message}"
    );
    assert!(ARMED.lock().unwrap().is_none(), "the barrier is removed");
    remove_superseded_snapshots().await;
    cleanup().await;
    Ok(())
}

/// The opt-in is the whole boundary between the two behaviours: an unset or unrecognised
/// value must leave the strict path in force, because everything that is not an uninstall
/// still wants the user's exact servers back.
#[test]
#[serial]
fn only_an_explicit_opt_in_enables_the_uninstall_ladder() {
    // SAFETY: `#[serial]` peers; this test touches the variable alone.
    unsafe { std::env::remove_var(UNINSTALL_LADDER_ENV) };
    assert!(!uninstall_ladder_requested());
    for value in ["", "0", "true", "yes", "2"] {
        unsafe { std::env::set_var(UNINSTALL_LADDER_ENV, value) };
        assert!(
            !uninstall_ladder_requested(),
            "{value:?} must not be read as an opt-in"
        );
    }
    unsafe { std::env::set_var(UNINSTALL_LADDER_ENV, "1") };
    assert!(uninstall_ladder_requested());
    unsafe { std::env::remove_var(UNINSTALL_LADDER_ENV) };
}

#[tokio::test]
#[serial]
async fn release_when_armed_disarms_and_reports_status() -> Result<()> {
    cleanup().await;
    arm_bootstrap(&test_config(), "/opt/tono/mihomo", "owner-alice").await?;
    assert!(status().await.wanted);

    let status = release().await?;

    assert!(!status.wanted, "released status reports wanted=false");
    assert!(ARMED.lock().unwrap().is_none());
    assert_disarmed_tombstone_present().await?;
    cleanup().await;
    Ok(())
}

/// WIN-TOMBSTONE-REBLOCK: the tombstone write failing after the filters are proven gone
/// must not walk the release back. Reinstalling the previous policy re-blocked the machine
/// on every Disconnect for as long as the write kept failing (ACL damage, an AV lock); the
/// release now stands, no wanted intent survives, and the residual is surfaced through
/// `last_error` instead.
#[tokio::test]
#[serial]
async fn a_failed_tombstone_write_after_removal_stays_released() -> Result<()> {
    cleanup().await;
    arm_bootstrap(&test_config(), "/opt/tono/mihomo", "owner-alice").await?;
    // Every persistent write fails from here on (the arm above already committed).
    let failures = SimulatedStateFailures::arm(true, false);

    let status = release().await?;

    assert!(!status.wanted, "the release is final once the filters are gone");
    assert!(ARMED.lock().unwrap().is_none());
    assert_eq!(
        TEST_INSTALL_ATTEMPTS.load(Ordering::Relaxed),
        0,
        "the previous policy must not be reinstalled over a failed tombstone write"
    );
    assert!(
        tokio::fs::metadata(intent_path()).await.is_err(),
        "no wanted intent may survive a failed tombstone write"
    );
    let last_error = status
        .last_error
        .expect("the failed release recording must be reported");
    assert!(
        last_error.contains("recording the release failed"),
        "unexpected last_error: {last_error}"
    );

    drop(failures);
    cleanup().await;
    Ok(())
}

#[tokio::test]
#[serial]
async fn release_when_not_armed_is_an_idempotent_success() -> Result<()> {
    cleanup().await;

    // The whole point of the route: after a stop the session is gone and possibly the
    // switch was never armed — the explicit release must still succeed.
    let status = release().await?;
    assert!(!status.wanted);
    assert_disarmed_tombstone_present().await?;
    let again = release().await?;
    assert!(!again.wanted);
    assert_disarmed_tombstone_present().await?;
    cleanup().await;
    Ok(())
}

#[tokio::test]
#[serial]
async fn release_when_not_armed_still_attempts_dns_restore_best_effort() -> Result<()> {
    cleanup().await;
    // Nothing armed, but a previous emergency left a corrupt DNS snapshot behind: the
    // release succeeds (the filters are already gone, refusing buys nothing) and the
    // failed restore is surfaced through last_error.
    simulate_machine_still_on_loopback_dns();
    atomic_write(&dns_snapshot_path(), b"{ corrupt").await?;

    let status = release().await?;

    assert!(!status.wanted);
    let last_error = status
        .last_error
        .expect("an unrestorable snapshot must be reported");
    assert!(
        last_error.contains("could not be restored"),
        "unexpected last_error: {last_error}"
    );
    cleanup().await;
    Ok(())
}

/// H2-F2: a start by a different local user must not rewrite the recorded owner of armed
/// protection while that user is still signed in; otherwise the takeover makes the refused
/// release pass.
#[tokio::test]
#[serial]
async fn another_signed_in_user_cannot_take_over_armed_protection() -> Result<()> {
    cleanup().await;
    arm_bootstrap(&test_config(), "/opt/tono/mihomo", "owner-alice").await?;

    let error = arm_bootstrap(&test_config(), "/opt/tono/mihomo", "owner-bob")
        .await
        .expect_err("a second signed-in user must not take over armed protection");

    assert_eq!(
        error
            .downcast_ref::<crate::core::auth::ServiceError>()
            .map(|refusal| refusal.code),
        Some(crate::ServiceErrorCode::ProtectionHeldByAnotherUser)
    );
    let on_disk: IntentRecord = serde_json::from_slice(&tokio::fs::read(intent_path()).await?)?;
    assert_eq!(on_disk.owner_key.as_deref(), Some("owner-alice"));
    cleanup().await;
    Ok(())
}

/// #1290: the Service tells a second user's App that the armed barrier is another user's, with
/// the rule a release applies. An intent whose owner record was lost (WIN-OWNER-RELEASE-NONE)
/// is releasable by anyone, so it is never reported as foreign: its real owner must still fold it.
#[tokio::test]
#[serial]
async fn only_a_recorded_other_owner_makes_the_barrier_foreign_to_the_caller() -> Result<()> {
    cleanup().await;
    arm_bootstrap(&test_config(), "/opt/tono/mihomo", "owner-alice").await?;

    let held_for = |caller: &str| status_for_with_holder_from(armed_guard().clone(), caller).1;
    let seen_by_bob = held_for("owner-bob");
    let seen_by_alice = held_for("owner-alice");
    assert_eq!(
        seen_by_bob,
        authorize_write_for("owner-bob").is_err(),
        "the flag must apply the rule a release applies"
    );
    armed_guard().as_mut().unwrap().intent.owner_key = None;
    let seen_by_bob_after_owner_loss = held_for("owner-bob");
    cleanup().await;

    assert!(seen_by_bob, "Bob's App must not fold Alice's barrier as its own");
    assert!(!seen_by_alice, "the owner folds its own barrier");
    assert!(
        !seen_by_bob_after_owner_loss,
        "an ownerless barrier is anyone's to see and release"
    );
    Ok(())
}

/// Codex re-review of #1623: the status and the "another user's barrier" flag come from one copy
/// of `ARMED`. Reading `ARMED` a second time for the flag let a release and a re-arm land between
/// the reads. The flag must be a function of the very state the status reports.
#[test]
#[serial]
fn the_foreign_flag_is_taken_from_the_state_the_status_was_built_from() {
    let armed_by = |owner: &str, wanted: bool| Armed {
        intent: IntentRecord {
            owner_key: Some(owner.to_owned()),
            ..valid_intent(KillSwitchStatusMode::Locked, wanted)
        },
        tun_luid: None,
        core_instance: None,
        direct_endpoints: Vec::new(),
        direct_tcp_addresses: Vec::new(),
        reviewed_direct_ports: Vec::new(),
        direct_reload: None,
    };
    // The shared ARMED is empty (as after a release): only the copy passed in counts.
    *ARMED.lock().unwrap() = None;
    let (status, held) = status_for_with_holder_from(Some(armed_by("owner-alice", true)), "owner-bob");
    assert!(status.wanted && held, "a wanted barrier recorded to Alice is foreign to Bob");
    let (_, held_by_owner) =
        status_for_with_holder_from(Some(armed_by("owner-alice", true)), "owner-alice");
    assert!(!held_by_owner);
    let (status, held) = status_for_with_holder_from(Some(armed_by("owner-alice", false)), "owner-bob");
    assert!(!status.wanted && !held, "an unwanted record is no barrier, so it is not foreign");
    let (status, held) = status_for_with_holder_from(None, "owner-bob");
    assert!(!status.wanted && !held);
}

/// TW-anthropic-1: a first connect from a Remote Desktop (or unreadable) session would arm a
/// block that cuts that session and cannot be released remotely, so it is refused. The
/// console may connect, and only the caller's own *verified* protection keeps its reconnect
/// path: an intent left by a failed first install proves no barrier was ever committed.
#[test]
fn a_remote_session_cannot_be_the_first_to_arm_protection() {
    use CallerSession::{Console, Remote, Unknown};
    fn refused(session: CallerSession, armed: Option<&IntentRecord>) -> bool {
        remote_session_connect_refused(session, armed, "owner-alice")
    }
    let owned = |verified: bool, owner: &str| IntentRecord {
        verified: Some(verified),
        owner_key: Some(owner.to_owned()),
        ..valid_intent(KillSwitchStatusMode::Bootstrap, true)
    };
    let verified = owned(true, "owner-alice");
    let intent_only = owned(false, "owner-alice");
    let other_users = owned(true, "owner-bob");

    assert!(!refused(Console, None));
    assert!(refused(Remote, None));
    assert!(refused(Unknown, None));

    assert!(!refused(Console, Some(&verified)));
    assert!(!refused(Remote, Some(&verified)));
    assert!(!refused(Unknown, Some(&verified)));

    assert!(!refused(Console, Some(&intent_only)));
    assert!(refused(Remote, Some(&intent_only)));
    assert!(refused(Unknown, Some(&intent_only)));

    assert!(refused(Remote, Some(&other_users)));
}

/// TW-R-boot: startup restore keeps a verified intent published (fail-closed, the watchdog
/// retries) even when this start could not install its filters. That carried-over flag then
/// proves no live barrier, so the owner's Remote Desktop exception waits for an install that
/// succeeds.
#[tokio::test]
#[serial]
async fn a_failed_startup_install_withholds_the_remote_reconnect_exception() -> Result<()> {
    cleanup().await;
    TEST_CORE_STARTING.store(true, Ordering::Relaxed);
    let intent = IntentRecord {
        owner_key: Some("owner-alice".to_owned()),
        ..valid_intent(KillSwitchStatusMode::Locked, true)
    };
    atomic_write(&intent_path(), &serde_json::to_vec_pretty(&intent)?).await?;

    let failures = SimulatedStateFailures::arm(false, true);
    restore_on_service_start()
        .await
        .expect_err("the failed startup install must be reported");
    let restored = armed_guard().clone().expect("startup stays fail-closed");
    assert!(restored.intent.is_verified());
    assert!(
        connect_session_refused(CallerSession::Remote, "owner-alice"),
        "a verified intent whose filters this start never installed must not admit a remote connect"
    );

    drop(failures);
    // The watchdog's repair installs the same published snapshot.
    install_unlocked(&restored).await?;
    assert!(!connect_session_refused(
        CallerSession::Remote,
        "owner-alice"
    ));
    cleanup().await;
    Ok(())
}

#[tokio::test]
#[serial]
async fn write_authorization_follows_the_recorded_owner() -> Result<()> {
    cleanup().await;
    // Nothing armed: any authenticated owner may release (it is a no-op).
    authorize_write_for("owner-alice")?;

    arm_bootstrap(&test_config(), "/opt/tono/mihomo", "owner-alice").await?;
    authorize_write_for("owner-alice")?;
    let error = authorize_write_for("owner-bob")
        .expect_err("another local user must not release somebody else's protection");
    assert_eq!(error.code, crate::ServiceErrorCode::NotActive);
    // The intent file itself carries the owner key.
    let on_disk: IntentRecord = serde_json::from_slice(&tokio::fs::read(intent_path()).await?)?;
    assert_eq!(on_disk.owner_key.as_deref(), Some("owner-alice"));

    // A legacy/emergency intent without owner_key releases for any authenticated owner.
    *ARMED.lock().unwrap() = Some(Armed {
        intent: valid_intent(KillSwitchStatusMode::Blocked, true),
        tun_luid: None,
        core_instance: None,
        direct_endpoints: Vec::new(),
        direct_tcp_addresses: Vec::new(),
        reviewed_direct_ports: Vec::new(),
        direct_reload: None,
    });
    authorize_write_for("owner-bob")?;
    cleanup().await;
    Ok(())
}

#[tokio::test]
#[serial]
async fn lock_rejects_an_interface_that_was_not_recorded_at_arm_time() -> Result<()> {
    cleanup().await;
    arm_bootstrap(&test_config(), "/opt/tono/mihomo", "owner-alice").await?;

    let error = lock(Some("Ethernet"))
        .await
        .expect_err("locking a physical adapter must be refused");
    assert!(format!("{error:#}").contains("does not match"));
    // Zero side effects: still bootstrap, no LUID recorded.
    let armed = ARMED.lock().unwrap().clone().expect("still armed");
    assert_eq!(armed.intent.mode, KillSwitchStatusMode::Bootstrap);
    assert!(armed.tun_luid.is_none());

    crate::core::manager::set_running_core_identity_for_kill_switch_tests(Some((4242, 1)))
        .await;
    lock(Some("Tono")).await?;
    let armed = ARMED.lock().unwrap().clone().expect("still armed");
    assert_eq!(armed.intent.mode, KillSwitchStatusMode::Locked);
    assert_eq!(armed.tun_luid, Some(0));
    cleanup().await;
    Ok(())
}

/// A panic while `ARMED` is held poisons the mutex. The next tunnel lock must recover the
/// guard and still install the permit; `ARMED.lock().unwrap()` would panic the IPC task
/// and leave the session unable to lock until the Service process restarts.
#[tokio::test]
#[serial]
async fn lock_recovers_a_poisoned_armed_lock() -> Result<()> {
    cleanup().await;
    arm_bootstrap(&test_config(), "/opt/tono/mihomo", "owner-alice").await?;
    crate::core::manager::set_running_core_identity_for_kill_switch_tests(Some((4242, 1)))
        .await;

    struct ClearPoison;
    impl Drop for ClearPoison {
        fn drop(&mut self) {
            ARMED.clear_poison();
        }
    }
    let poison = ClearPoison;
    assert!(
        std::thread::spawn(|| {
            let _armed = ARMED.lock().unwrap();
            panic!("simulate a panic while holding ARMED");
        })
        .join()
        .is_err()
    );
    assert!(ARMED.is_poisoned());

    lock(Some("Tono")).await?;

    let armed = armed_guard()
        .clone()
        .expect("lock must proceed on a poisoned ARMED mutex");
    assert_eq!(armed.intent.mode, KillSwitchStatusMode::Locked);
    assert_eq!(armed.tun_luid, Some(0));
    assert_eq!(
        armed.core_instance,
        Some(CoreInstance {
            pid: 4242,
            generation: 1,
        })
    );
    drop(poison);
    cleanup().await;
    Ok(())
}

/// The tunnel permit is the widest rule this service installs: weight 8, `LocalInterface`
/// only — no protocol, port, or app condition. WFP does not notice when the adapter behind
/// that LUID dies, and `NetLuidIndex` is reused, so a permit that outlives the core it was
/// granted for can end up naming whatever device receives that index next. It therefore
/// expires with that core instance, and expiring must fail closed.
#[test]
fn a_tunnel_permit_expires_with_the_core_instance_it_was_granted_for() {
    let granted = CoreInstance {
        pid: 4242,
        generation: 0,
    };
    let mut armed = Armed {
        intent: valid_intent(KillSwitchStatusMode::Locked, true),
        tun_luid: Some(0x1234_5678),
        core_instance: Some(granted),
        direct_endpoints: vec![ProxyEndpoint {
            ip: "203.0.113.9".to_owned(),
            port: 443,
            protocol: ProxyProtocol::Tcp,
        }],
        direct_tcp_addresses: Vec::new(),
        reviewed_direct_ports: Vec::new(),
        direct_reload: None,
    };

    assert_eq!(
        rule_config_for(&armed, Some(granted)).tun_luid,
        Some(0x1234_5678),
        "the core that locked is still running"
    );

    for (label, current) in [
        (
            "watchdog respawn onto a recycled pid",
            Some(CoreInstance {
                pid: 4242,
                generation: 1,
            }),
        ),
        (
            "watchdog respawn onto a new pid",
            Some(CoreInstance {
                pid: 5150,
                generation: 1,
            }),
        ),
        (
            "the core was replaced without the watchdog",
            Some(CoreInstance {
                pid: 5150,
                generation: 0,
            }),
        ),
        ("no core at all", None),
    ] {
        let config = rule_config_for(&armed, current);
        assert_eq!(config.tun_luid, None, "{label}");
        assert!(
            config.direct_endpoints.is_empty(),
            "{label}: DIRECT must expire with tunnel ownership"
        );
        // Closed, not open: the fallback is exactly the pre-lock policy. The mode, the
        // app-scoped endpoint permit and the DNS block are untouched — only the tunnel
        // permit is gone — so losing the grant widens nothing.
        assert_eq!(config.mode, KillSwitchStatusMode::Locked, "{label}");
        let filters = wfp_model::expected_filters(&config);
        assert!(
            !filters
                .iter()
                .flat_map(|filter| filter.conditions.iter())
                .any(|condition| matches!(condition, wfp_model::Condition::LocalInterface(_))),
            "{label}: a stale LUID must not stay installed"
        );
        assert!(
            filters
                .iter()
                .any(|filter| filter.conditions.contains(&wfp_model::Condition::AleAppId)),
            "{label}: the rest of the locked policy still stands"
        );
    }

    // An unidentified grant is never revived by a tick that also cannot identify a core.
    armed.core_instance = None;
    let config = rule_config_for(&armed, None);
    assert_eq!(config.tun_luid, None);
    assert!(config.direct_endpoints.is_empty());
}

#[test]
fn direct_endpoint_canonicalization_deduplicates_and_has_order_independent_digest() {
    let armed = Armed {
        intent: valid_intent(KillSwitchStatusMode::Locked, true),
        tun_luid: Some(7),
        core_instance: Some(CoreInstance {
            pid: 1,
            generation: 0,
        }),
        direct_endpoints: Vec::new(),
        direct_tcp_addresses: Vec::new(),
        reviewed_direct_ports: Vec::new(),
        direct_reload: None,
    };
    let a = ProxyEndpoint {
        ip: "9.0.0.9".into(),
        port: 443,
        protocol: ProxyProtocol::Tcp,
    };
    let b = ProxyEndpoint {
        ip: "9.0.0.10".into(),
        port: 8000,
        protocol: ProxyProtocol::Udp,
    };
    let first = canonical_direct_endpoints(&armed, &[a.clone(), b.clone(), a.clone()]).unwrap();
    let second = canonical_direct_endpoints(&armed, &[b, a]).unwrap();
    assert_eq!(first, second);
    assert_eq!(first.len(), 2);
    assert_eq!(
        crate::direct_endpoint_digest(&first).unwrap(),
        crate::direct_endpoint_digest(&second).unwrap()
    );
    assert_eq!(crate::direct_endpoint_digest(&first).unwrap().len(), 64);
}

#[test]
fn direct_public_gate_rejects_special_use_and_accepts_public_unicast() {
    for blocked in [
        Ipv4Addr::new(0, 0, 0, 0),
        Ipv4Addr::new(10, 1, 2, 3),
        Ipv4Addr::new(100, 64, 0, 1),
        Ipv4Addr::LOCALHOST,
        Ipv4Addr::new(169, 254, 1, 1),
        Ipv4Addr::new(172, 31, 1, 1),
        Ipv4Addr::new(192, 168, 1, 1),
        Ipv4Addr::new(198, 18, 0, 1),
        Ipv4Addr::new(203, 0, 113, 9),
        Ipv4Addr::new(224, 0, 0, 1),
        Ipv4Addr::BROADCAST,
    ] {
        assert!(!is_public_direct_ipv4(blocked), "accepted {blocked}");
    }
    for public in [Ipv4Addr::new(9, 0, 0, 9), Ipv4Addr::new(101, 32, 0, 1)] {
        assert!(is_public_direct_ipv4(public), "rejected {public}");
    }
}

async fn locked_direct_test_session() -> Result<CoreInstance> {
    let core = CoreInstance {
        pid: 4242,
        generation: 7,
    };
    crate::core::manager::set_running_core_identity_for_kill_switch_tests(Some((
        core.pid,
        core.generation,
    )))
    .await;
    arm_bootstrap(&test_config(), "/opt/tono/mihomo", "owner-alice").await?;
    lock(None).await?;
    Ok(core)
}

async fn committed_direct_test_session(
    owner_generation: u64,
) -> Result<(CoreInstance, String)> {
    let core = locked_direct_test_session().await?;
    let begin = begin_direct_runtime_reload(owner_generation).await?;
    lock(None).await?;
    let endpoints = test_config_with_direct().direct_endpoints;
    let digest = crate::direct_endpoint_digest(&endpoints).map_err(anyhow::Error::msg)?;
    replace_direct_endpoints(&endpoints, &crate::REVIEWED_DIRECT_PORTS, owner_generation, begin.reload_id).await?;
    finalize_direct_runtime_reload(&digest, owner_generation, begin.reload_id).await?;
    Ok((core, digest))
}

#[tokio::test]
#[serial]
async fn a_proven_same_core_relock_retains_committed_direct() -> Result<()> {
    cleanup().await;
    let (_, digest) = committed_direct_test_session(70).await?;

    lock(None).await?;

    let armed = armed_guard().clone().expect("still locked");
    assert_eq!(armed.intent.mode, KillSwitchStatusMode::Locked);
    assert_eq!(
        crate::direct_endpoint_digest(&armed.direct_endpoints).map_err(anyhow::Error::msg)?,
        digest
    );
    assert_eq!(
        armed.direct_reload.as_ref().map(|lease| lease.phase),
        Some(DirectReloadPhase::Committed)
    );
    cleanup().await;
    Ok(())
}

#[tokio::test]
#[serial]
async fn lock_validation_failure_retracts_committed_direct() -> Result<()> {
    cleanup().await;
    committed_direct_test_session(71).await?;

    let error = lock(Some("Ethernet"))
        .await
        .expect_err("a physical interface name must never be accepted as the tunnel");
    assert!(format!("{error:#}").contains("does not match"), "{error:#}");
    let blocked = armed_guard()
        .clone()
        .expect("fail-closed state remains armed");
    assert_eq!(blocked.intent.mode, KillSwitchStatusMode::Blocked);
    assert!(blocked.direct_endpoints.is_empty());
    assert!(blocked.direct_reload.is_none());
    cleanup().await;
    Ok(())
}

#[tokio::test]
#[serial]
async fn lock_without_current_core_retracts_committed_direct() -> Result<()> {
    cleanup().await;
    committed_direct_test_session(72).await?;
    crate::core::manager::set_running_core_identity_for_kill_switch_tests(None).await;

    let error = lock(None)
        .await
        .expect_err("a vanished Core cannot retain or receive DIRECT permits");
    assert!(format!("{error:#}").contains("running core"), "{error:#}");
    let blocked = armed_guard()
        .clone()
        .expect("fail-closed state remains armed");
    assert_eq!(blocked.intent.mode, KillSwitchStatusMode::Blocked);
    assert!(blocked.direct_endpoints.is_empty());
    assert!(blocked.direct_reload.is_none());
    cleanup().await;
    Ok(())
}

#[tokio::test]
#[serial]
async fn lock_persist_failure_narrows_live_direct_before_returning() -> Result<()> {
    cleanup().await;
    committed_direct_test_session(73).await?;

    let failures = SimulatedStateFailures::arm(true, false);
    let error = lock(None)
        .await
        .expect_err("a failed locked-intent write must still remove physical permits");
    let message = format!("{error:#}");
    assert!(message.contains("could not be persisted"), "{message}");
    assert!(message.contains("live WFP was narrowed"), "{message}");
    assert_eq!(
        TEST_INSTALL_ATTEMPTS.load(Ordering::Relaxed),
        2,
        "the candidate install must be followed by an exact Blocked install"
    );
    let blocked = armed_guard()
        .clone()
        .expect("live Blocked state is published");
    assert_eq!(blocked.intent.mode, KillSwitchStatusMode::Blocked);
    assert!(blocked.direct_endpoints.is_empty());
    assert!(blocked.direct_reload.is_none());

    drop(failures);
    cleanup().await;
    Ok(())
}

#[tokio::test]
#[serial]
async fn lock_install_failure_keeps_possible_direct_published_and_poisoned() -> Result<()> {
    cleanup().await;
    let (core, digest) = committed_direct_test_session(74).await?;

    let failures = SimulatedStateFailures::arm(false, true);
    let error = lock(None)
        .await
        .expect_err("an unavailable WFP engine cannot prove a narrowing");
    assert!(
        format!("{error:#}").contains("WFP install failure"),
        "{error:#}"
    );
    let retry = armed_guard()
        .clone()
        .expect("the possibly-live set must remain visible for retry");
    assert_eq!(retry.intent.mode, KillSwitchStatusMode::Locked);
    assert_eq!(
        crate::direct_endpoint_digest(&retry.direct_endpoints).map_err(anyhow::Error::msg)?,
        digest
    );
    assert!(
        retry
            .direct_reload
            .as_ref()
            .and_then(|lease| lease.expires_at)
            .is_some_and(|deadline| deadline <= std::time::Instant::now()),
        "a retained endpoint receipt must force watchdog retraction, never renewal"
    );

    drop(failures);
    transition_direct_to_blocked_unlocked(retry, Some(core), None).await?;
    assert!(armed_guard().as_ref().unwrap().direct_endpoints.is_empty());
    cleanup().await;
    Ok(())
}

#[tokio::test]
#[serial]
async fn core_replacement_barrier_revokes_identity_and_always_revalidates_armed_wfp()
-> Result<()> {
    cleanup().await;
    committed_direct_test_session(75).await?;
    TEST_INSTALL_ATTEMPTS.store(0, Ordering::Relaxed);

    retract_direct_before_core_replacement().await?;

    assert_eq!(TEST_INSTALL_ATTEMPTS.load(Ordering::Relaxed), 1);
    let blocked = armed_guard()
        .clone()
        .expect("replacement remains protected");
    assert_eq!(blocked.intent.mode, KillSwitchStatusMode::Blocked);
    assert!(blocked.direct_endpoints.is_empty());
    assert!(blocked.direct_reload.is_none());
    assert!(
        crate::core::manager::security_core_instance_snapshot().is_none(),
        "packed Core identity must be revoked inside the WFP writer barrier"
    );

    TEST_INSTALL_ATTEMPTS.store(0, Ordering::Relaxed);
    retract_direct_before_core_replacement().await?;
    assert_eq!(
        TEST_INSTALL_ATTEMPTS.load(Ordering::Relaxed),
        1,
        "empty memory is not proof after a Service restart; ARMED must overwrite live WFP"
    );
    cleanup().await;
    Ok(())
}

#[tokio::test]
#[serial]
async fn core_replacement_barrier_accepts_only_persist_failure_after_live_blocked() -> Result<()>
{
    cleanup().await;
    committed_direct_test_session(78).await?;
    let failures = SimulatedStateFailures::arm(true, false);

    retract_direct_before_core_replacement().await?;

    assert_eq!(TEST_INSTALL_ATTEMPTS.load(Ordering::Relaxed), 1);
    assert_eq!(TEST_PERSIST_ATTEMPTS.load(Ordering::Relaxed), 1);
    let blocked = armed_guard().clone().expect("live Blocked remains published");
    assert_eq!(blocked.intent.mode, KillSwitchStatusMode::Blocked);
    assert!(blocked.direct_endpoints.is_empty());
    assert!(blocked.direct_reload.is_none());
    assert!(blocked.tun_luid.is_none());
    assert!(blocked.core_instance.is_none());
    assert!(crate::core::manager::security_core_instance_snapshot().is_none());
    assert!(
        status()
            .await
            .last_error
            .expect("persistence error remains visible")
            .contains("simulated persistent-state write failure")
    );
    drop(failures);

    // A previously Blocked record is not proof that a new live installation succeeded.
    let failures = SimulatedStateFailures::arm(false, true);
    let error = retract_direct_before_core_replacement()
        .await
        .expect_err("live WFP failure must still refuse Core replacement");
    assert!(format!("{error:#}").contains("simulated WFP install failure"));
    drop(failures);
    cleanup().await;
    Ok(())
}

#[tokio::test]
#[serial]
async fn ambiguous_first_direct_install_publishes_candidate_for_retry() -> Result<()> {
    cleanup().await;
    let core = locked_direct_test_session().await?;
    let begin = begin_direct_runtime_reload(76).await?;
    lock(None).await?;
    let endpoints = test_config_with_direct().direct_endpoints;
    let digest = crate::direct_endpoint_digest(&endpoints).map_err(anyhow::Error::msg)?;

    let failures = SimulatedStateFailures::arm_ambiguous_install();
    let error = replace_direct_endpoints(&endpoints, &crate::REVIEWED_DIRECT_PORTS, 76, begin.reload_id)
        .await
        .expect_err("commit-before-verify must be treated as a possibly-live candidate");
    assert!(
        format!("{error:#}").contains("ambiguous WFP install failure"),
        "{error:#}"
    );
    let retry = armed_guard()
        .clone()
        .expect("candidate must remain published after ambiguous install");
    assert_eq!(retry.intent.mode, KillSwitchStatusMode::Locked);
    assert_eq!(
        crate::direct_endpoint_digest(&retry.direct_endpoints).map_err(anyhow::Error::msg)?,
        digest
    );
    assert_eq!(
        retry.direct_reload.as_ref().map(|lease| lease.phase),
        Some(DirectReloadPhase::Pending)
    );
    assert!(
        retry
            .direct_reload
            .as_ref()
            .and_then(|lease| lease.expires_at)
            .is_some_and(|deadline| deadline <= std::time::Instant::now()),
        "the ambiguous candidate must be poisoned for watchdog retraction"
    );

    drop(failures);
    transition_direct_to_blocked_unlocked(retry, Some(core), None).await?;
    assert!(armed_guard().as_ref().unwrap().direct_endpoints.is_empty());
    cleanup().await;
    Ok(())
}

#[tokio::test]
#[serial]
async fn every_direct_begin_invalidates_the_previous_reload_identity() -> Result<()> {
    cleanup().await;
    locked_direct_test_session().await?;
    let first = begin_direct_runtime_reload(77).await?;
    let second = begin_direct_runtime_reload(77).await?;
    assert_ne!(first.reload_id, second.reload_id);
    assert_ne!(first.reload_id, 0);
    assert_ne!(second.reload_id, 0);

    let error = replace_direct_endpoints(
        &test_config_with_direct().direct_endpoints,
        &crate::REVIEWED_DIRECT_PORTS,
        77,
        first.reload_id,
    )
    .await
    .expect_err("a delayed request from the old bracket must be rejected");
    assert!(format!("{error:#}").contains("stale"));
    let armed = armed_guard().clone().expect("still armed");
    assert_eq!(armed.intent.mode, KillSwitchStatusMode::Blocked);
    assert!(armed.direct_reload.is_none());
    assert!(armed.direct_endpoints.is_empty());

    // Selected proxy endpoints are deliberately non-empty. The status proof must hash the
    // volatile DIRECT set instead, or an empty DIRECT bracket is reported as non-empty.
    let status = status().await;
    assert!(!status.endpoints.is_empty());
    assert_eq!(
        status.direct_endpoint_digest,
        crate::direct_endpoint_digest(&[]).unwrap()
    );
    cleanup().await;
    Ok(())
}

#[tokio::test]
#[serial]
async fn direct_replace_is_pending_replayable_and_finalize_is_idempotent() -> Result<()> {
    cleanup().await;
    let core = locked_direct_test_session().await?;
    let begin = begin_direct_runtime_reload(91).await?;
    lock(None).await?;
    let endpoints = test_config_with_direct().direct_endpoints;
    let expected_digest = crate::direct_endpoint_digest(&endpoints).unwrap();
    let replaced = replace_direct_endpoints(&endpoints, &crate::REVIEWED_DIRECT_PORTS, 91, begin.reload_id).await?;
    assert_eq!(replaced.reload_id, begin.reload_id);
    assert_eq!(replaced.endpoint_digest, expected_digest);

    let first_deadline = armed_guard()
        .as_ref()
        .and_then(|armed| armed.direct_reload.as_ref())
        .and_then(|lease| lease.expires_at)
        .expect("pending lease has a deadline");
    let replay = replace_direct_endpoints(&endpoints, &crate::REVIEWED_DIRECT_PORTS, 91, begin.reload_id).await?;
    assert_eq!(replay, replaced);
    let replayed_lease = armed_guard()
        .as_ref()
        .and_then(|armed| armed.direct_reload.clone())
        .expect("pending lease remains present");
    assert_eq!(replayed_lease.phase, DirectReloadPhase::Pending);
    assert_eq!(replayed_lease.expires_at, Some(first_deadline));

    let finalized =
        finalize_direct_runtime_reload(&expected_digest, 91, begin.reload_id).await?;
    assert_eq!(finalized, replaced);
    let finalized_replay =
        finalize_direct_runtime_reload(&expected_digest, 91, begin.reload_id).await?;
    assert_eq!(finalized_replay, finalized);
    let armed = armed_guard().clone().expect("still armed");
    let lease = armed
        .direct_reload
        .as_ref()
        .expect("committed lease retained");
    assert_eq!(lease.phase, DirectReloadPhase::Committed);
    let committed_deadline = lease
        .expires_at
        .expect("committed lease must expire without heartbeats");
    assert!(
        direct_reload_invalidation_reason(
            &armed,
            Some(core),
            armed.tun_luid,
            std::time::Instant::now(),
        )
        .is_none()
    );
    assert!(
        direct_reload_invalidation_reason(
            &armed,
            Some(core),
            armed.tun_luid,
            committed_deadline + WATCHDOG_PERIOD,
        )
        .is_some_and(|reason| reason.contains("heartbeat lease expired"))
    );
    assert_eq!(status().await.direct_endpoint_digest, expected_digest);

    restrict_bootstrap().await?;
    let blocked = armed_guard().clone().expect("still armed and blocked");
    assert_eq!(blocked.intent.mode, KillSwitchStatusMode::Blocked);
    assert!(blocked.direct_endpoints.is_empty());
    assert!(blocked.direct_reload.is_none());
    cleanup().await;
    Ok(())
}

#[tokio::test]
#[serial]
async fn committed_direct_expiry_retires_core_before_selective_fallback() -> Result<()> {
    cleanup().await;
    committed_direct_test_session(126).await?;
    mark_verified("owner-alice").await?;
    let owner = crate::core::auth::AuthenticatedOwner {
        key: "owner-alice".to_owned(),
        identity: crate::OwnerIdentity::Unix { uid: 97006, gid: 20 },
        app_data_root: std::env::temp_dir(),
        peer_pid: None,
        peer_session_id: None,
    };
    crate::core::desired::persist_owner_core_started(&owner, &crate::ClashConfig::default())
        .await?;
    crate::core::desired::persist_active_owner(&owner).await?;
    armed_guard().as_mut().unwrap().direct_reload.as_mut().unwrap().expires_at =
        Some(std::time::Instant::now());

    spawn_windows_kill_switch_watchdog();
    let retired = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if !status().await.wanted && current_core_instance().await.is_none()
                && crate::core::selective_layer::test_hold_active()
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }).await.is_ok();
    let wanted_core = crate::core::desired::load_owner_desired_state(&owner.key)
        .await?.core_should_be_running;
    let active = crate::core::desired::load_active_owner().await?;
    tokio::fs::remove_file(crate::service_paths().for_owner_key(&owner.key).desired_state_path())
        .await?;
    cleanup().await;

    assert!(retired, "fallback must retire Core and its TUN before applying the AI hold");
    assert!(!wanted_core, "fallback must not replay the retired Core");
    assert!(active.is_none(), "the retired session must no longer own Core");
    Ok(())
}

#[tokio::test]
#[serial]
async fn committed_direct_expiry_does_not_interrupt_its_new_ai_hold() -> Result<()> {
    cleanup().await;
    let (core, _) = committed_direct_test_session(125).await?;
    let removals_before = crate::core::selective_layer::test_active_hold_removals();
    let mut armed = armed_guard().clone().expect("committed session");
    let now = std::time::Instant::now();
    armed.direct_reload.as_mut().unwrap().expires_at = Some(now);
    let reason = direct_reload_invalidation_reason(&armed, Some(core), armed.tun_luid, now)
        .expect("committed heartbeat expiry must invalidate DIRECT");

    reconcile_direct_watchdog_invalidation_unlocked(armed, Some(core), now, reason).await?;
    crate::core::server::retire_expired_fresh_arm(core_arm_epoch()).await?;
    let wanted = status().await.wanted;
    let held = crate::core::selective_layer::test_hold_active();
    let removals_after = crate::core::selective_layer::test_active_hold_removals();
    cleanup().await;

    assert!(!wanted, "ordinary internet must be released on App death");
    assert!(held, "AI services must remain blocked after release");
    assert_eq!(
        removals_after, removals_before,
        "expiry must not delete the AI hold it has just installed"
    );
    Ok(())
}

#[tokio::test]
#[serial]
async fn committed_direct_lease_expiry_releases_only_non_strict_sessions() -> Result<()> {
    cleanup().await;
    let (core, _) = committed_direct_test_session(122).await?;
    let mut armed = armed_guard().clone().expect("committed session");
    let now = std::time::Instant::now();
    armed.direct_reload.as_mut().unwrap().expires_at = Some(now);
    let reason = direct_reload_invalidation_reason(&armed, Some(core), armed.tun_luid, now)
        .expect("committed heartbeat expiry must invalidate DIRECT");
    assert!(reason.contains("heartbeat lease expired"));

    let failures = SimulatedStateFailures::arm(false, true);
    reconcile_direct_watchdog_invalidation_unlocked(armed, Some(core), now, reason)
        .await
        .expect_err("failed live retraction must retry before releasing");
    let retry = armed_guard().clone().expect("failed retraction stays armed");
    assert_eq!(retry.intent.mode, KillSwitchStatusMode::Locked);
    assert!(!retry.direct_endpoints.is_empty());
    assert!(retry.direct_reload.is_some());
    drop(failures);

    let now = std::time::Instant::now();
    let reason = direct_reload_invalidation_reason(&retry, Some(core), retry.tun_luid, now)
        .expect("expired committed receipt must retry release on the next tick");
    reconcile_direct_watchdog_invalidation_unlocked(retry, Some(core), now, reason).await?;
    assert!(lock(None).await.is_err(), "the expired session cannot cancel retirement");
    assert!(mark_verified("owner-alice").await.is_err());
    crate::core::server::retire_expired_fresh_arm(core_arm_epoch()).await?;
    assert!(
        armed_guard().is_none(),
        "non-strict expiry must release the session"
    );
    assert!(!status().await.wanted);
    assert!(!TUNNEL_PERMIT_RENDERED.load(Ordering::Relaxed));
    assert!(
        crate::core::selective_layer::test_hold_active(),
        "non-strict expiry opens general traffic and puts the AI hold back"
    );
    assert_disarmed_tombstone_present().await?;

    committed_direct_test_session(123).await?;
    let armed = armed_guard().clone().expect("committed session before Core loss");
    let now = std::time::Instant::now();
    let reason = direct_reload_invalidation_reason(&armed, None, armed.tun_luid, now)
        .expect("Core ownership loss must retract DIRECT");
    assert!(reason.contains("ownership changed"));
    let failures = SimulatedStateFailures::arm(false, true);
    reconcile_direct_watchdog_invalidation_unlocked(armed, None, now, reason)
        .await
        .expect_err("ownership retraction failure must retry Blocked");
    let retry = armed_guard().clone().expect("ownership retraction retry");
    let now = std::time::Instant::now();
    let reason = direct_reload_invalidation_reason(&retry, None, retry.tun_luid, now)
        .expect("poisoned ownership receipt must still retract");
    drop(failures);
    reconcile_direct_watchdog_invalidation_unlocked(retry, None, now, reason).await?;
    assert_eq!(
        armed_guard().as_ref().unwrap().intent.mode,
        KillSwitchStatusMode::Blocked
    );

    let (core, _) = committed_direct_test_session(124).await?;
    let mut strict = armed_guard().clone().expect("strict committed session");
    strict.intent.strict_kill_switch = true;
    let now = std::time::Instant::now();
    strict.direct_reload.as_mut().unwrap().expires_at = Some(now);
    let reason = direct_reload_invalidation_reason(&strict, Some(core), strict.tun_luid, now)
        .expect("strict heartbeat expiry must still retract DIRECT");
    reconcile_direct_watchdog_invalidation_unlocked(strict, Some(core), now, reason).await?;
    let blocked = armed_guard().clone().expect("strict session stays armed");
    assert_eq!(blocked.intent.mode, KillSwitchStatusMode::Blocked);
    assert!(blocked.direct_endpoints.is_empty());
    assert!(blocked.direct_reload.is_none());
    assert!(blocked.tun_luid.is_none());
    assert!(blocked.core_instance.is_none());
    crate::core::selective_layer::remove().await;
    cleanup().await;
    Ok(())
}

#[tokio::test]
#[serial]
async fn pending_direct_lease_expiry_reconciles_to_exact_blocked() -> Result<()> {
    cleanup().await;
    let core = locked_direct_test_session().await?;
    let begin = begin_direct_runtime_reload(123).await?;
    lock(None).await?;
    let endpoints = test_config_with_direct().direct_endpoints;
    replace_direct_endpoints(&endpoints, &crate::REVIEWED_DIRECT_PORTS, 123, begin.reload_id).await?;

    {
        let mut guard = armed_guard();
        let lease = guard
            .as_mut()
            .and_then(|armed| armed.direct_reload.as_mut())
            .expect("pending lease");
        lease.expires_at = Some(std::time::Instant::now());
    }
    let pending = armed_guard().clone().expect("pending state");
    let reason = direct_reload_invalidation_reason(
        &pending,
        Some(core),
        pending.tun_luid,
        std::time::Instant::now(),
    )
    .expect("watchdog must recognize the expired pending set");
    assert!(reason.contains("expired"));
    transition_direct_to_blocked_unlocked(pending, Some(core), None).await?;

    let blocked = armed_guard().clone().expect("blocked state");
    assert_eq!(blocked.intent.mode, KillSwitchStatusMode::Blocked);
    assert!(blocked.direct_endpoints.is_empty());
    assert!(blocked.direct_reload.is_none());
    let rendered = rule_config_for(&blocked, Some(core));
    assert!(rendered.direct_endpoints.is_empty());
    assert!(rendered.tun_luid.is_none());
    assert_eq!(
        status().await.direct_endpoint_digest,
        crate::direct_endpoint_digest(&[]).unwrap()
    );
    cleanup().await;
    Ok(())
}

/// An armed, verified, non-strict session whose Pending DIRECT lease has just expired.
async fn expired_pending_direct_session() -> Result<(CoreInstance, Armed, std::time::Instant, String)> {
    cleanup().await;
    let core = locked_direct_test_session().await?;
    mark_verified("owner-alice").await?;
    let begin = begin_direct_runtime_reload(124).await?;
    lock(None).await?;
    let endpoints = test_config_with_direct().direct_endpoints;
    replace_direct_endpoints(&endpoints, &crate::REVIEWED_DIRECT_PORTS, 124, begin.reload_id).await?;
    armed_guard()
        .as_mut()
        .and_then(|armed| armed.direct_reload.as_mut())
        .expect("pending lease")
        .expires_at = Some(std::time::Instant::now());
    let pending = armed_guard().clone().expect("pending state");
    let now = std::time::Instant::now();
    let reason = direct_reload_invalidation_reason(&pending, Some(core), pending.tun_luid, now)
        .expect("the expired pending set must invalidate DIRECT")
        .to_owned();
    Ok((core, pending, now, reason))
}

fn queued_wanted_core_deadline() -> Option<std::time::Instant> {
    *WANTED_CORE_DEADLINE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// #1056 R3KS1-PENDING-EXPIRY (decision 116): an App that died mid-reload must not leave a
/// healthy machine at Blocked forever. The expiry still narrows to exact Blocked at once, then
/// the bounded recovery release retires the Core and opens general traffic with the AI hold.
#[tokio::test]
#[serial]
async fn expired_pending_direct_reload_releases_a_non_strict_session_after_the_grace() -> Result<()> {
    let (core, pending, now, reason) = expired_pending_direct_session().await?;

    reconcile_direct_watchdog_invalidation_unlocked(pending, Some(core), now, &reason).await?;

    assert_eq!(
        armed_guard().as_ref().expect("still armed").intent.mode,
        KillSwitchStatusMode::Blocked,
        "the expiry itself stays fail-closed"
    );
    let queued = queued_wanted_core_deadline()
        .expect("a non-strict session left at Blocked must be queued for the bounded recovery release");
    assert!(
        queued > now + INCOMPLETE_DIRECT_RECOVERY_GRACE - std::time::Duration::from_secs(5)
            && queued <= std::time::Instant::now() + INCOMPLETE_DIRECT_RECOVERY_GRACE,
        "the release waits the grace, not less and not more"
    );
    assert!(
        expired_fresh_arm_owner(core_arm_epoch()).is_none(),
        "nothing retires the session before the grace is over"
    );
    // The App does not come back within the grace.
    *WANTED_CORE_DEADLINE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) =
        Some(std::time::Instant::now() - std::time::Duration::from_secs(1));
    assert!(expired_fresh_arm_owner(core_arm_epoch()).is_some());
    crate::core::server::retire_expired_fresh_arm(core_arm_epoch()).await?;
    assert!(armed_guard().is_none(), "the abandoned reload must release");
    assert!(crate::core::selective_layer::test_hold_active());
    cleanup().await;
    Ok(())
}

/// Decision 116: an App that finishes a new reload within the grace keeps its session; the old
/// deadline must neither retire it nor leave the status unverified.
#[tokio::test]
#[serial]
async fn a_live_replacement_lease_withdraws_the_incomplete_reload_release() -> Result<()> {
    let (core, pending, now, reason) = expired_pending_direct_session().await?;
    reconcile_direct_watchdog_invalidation_unlocked(pending, Some(core), now, &reason).await?;
    assert!(queued_wanted_core_deadline().is_some());

    let blocked = armed_guard().clone().expect("blocked state");
    let recovered = DirectReloadLease {
        owner_generation: 124,
        reload_id: 9_124,
        phase: DirectReloadPhase::Committed,
        endpoint_digest: crate::direct_endpoint_digest(&blocked.direct_endpoints).unwrap(),
        core_instance: Some(core),
        tunnel_luid: blocked.tun_luid,
        expires_at: Some(std::time::Instant::now() + std::time::Duration::from_secs(60)),
    };
    armed_guard().as_mut().expect("armed").direct_reload = Some(recovered);
    *WANTED_CORE_DEADLINE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) =
        Some(std::time::Instant::now() - std::time::Duration::from_secs(1));

    assert!(
        expired_fresh_arm_owner(core_arm_epoch()).is_none(),
        "a live lease must not be retired by the old deadline"
    );
    assert_eq!(
        reconcile_wanted_core_window_unlocked().await?,
        WantedCoreWindow::Keep
    );
    assert!(queued_wanted_core_deadline().is_none());
    assert!(!FRESH_ARM_PROOF_PENDING.load(Ordering::Acquire));
    assert!(armed_guard().is_some(), "the recovered session stays armed");
    cleanup().await;
    Ok(())
}

/// Decision 116: the incomplete-reload window may displace a longer fresh-Connect verification
/// window; when the App recovers, that window comes back instead of being cleared.
#[tokio::test]
#[serial]
async fn withdrawing_the_incomplete_reload_window_restores_the_one_it_displaced() -> Result<()> {
    let (core, pending, now, reason) = expired_pending_direct_session().await?;
    let longer = std::time::Instant::now() + std::time::Duration::from_secs(600);
    *WANTED_CORE_DEADLINE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(longer);
    FRESH_ARM_PROOF_PENDING.store(true, Ordering::Release);

    reconcile_direct_watchdog_invalidation_unlocked(pending, Some(core), now, &reason).await?;
    assert!(queued_wanted_core_deadline().is_some_and(|deadline| deadline < longer));

    let blocked = armed_guard().clone().expect("blocked state");
    armed_guard().as_mut().expect("armed").direct_reload = Some(DirectReloadLease {
        owner_generation: 124,
        reload_id: 9_124,
        phase: DirectReloadPhase::Committed,
        endpoint_digest: crate::direct_endpoint_digest(&blocked.direct_endpoints).unwrap(),
        core_instance: Some(core),
        tunnel_luid: blocked.tun_luid,
        expires_at: Some(std::time::Instant::now() + std::time::Duration::from_secs(60)),
    });
    assert_eq!(reconcile_wanted_core_window_unlocked().await?, WantedCoreWindow::Keep);

    assert_eq!(
        queued_wanted_core_deadline(),
        Some(longer),
        "the fresh-Connect window the incomplete reload displaced must come back"
    );
    assert!(
        FRESH_ARM_PROOF_PENDING.load(Ordering::Acquire),
        "inherited verification must still wait for this arm's own proof"
    );
    cleanup().await;
    Ok(())
}

/// Decision 116: the exact Blocked WFP was proved and only the intent write failed; the release
/// is still queued (a failed narrowing never is).
#[tokio::test]
#[serial]
async fn incomplete_expiry_queues_the_release_when_only_intent_persistence_fails() -> Result<()> {
    let (core, pending, now, reason) = expired_pending_direct_session().await?;

    let failures = SimulatedStateFailures::arm(true, false);
    reconcile_direct_watchdog_invalidation_unlocked(pending, Some(core), now, &reason).await?;
    drop(failures);

    assert_eq!(
        armed_guard().as_ref().expect("still armed").intent.mode,
        KillSwitchStatusMode::Blocked
    );
    assert!(
        queued_wanted_core_deadline().is_some(),
        "a persistence failure after proved Blocked WFP must not strand the session"
    );
    cleanup().await;
    Ok(())
}

#[tokio::test]
#[serial]
async fn finalize_mismatch_revokes_the_pending_direct_set() -> Result<()> {
    cleanup().await;
    locked_direct_test_session().await?;
    let begin = begin_direct_runtime_reload(144).await?;
    lock(None).await?;
    let endpoints = test_config_with_direct().direct_endpoints;
    replace_direct_endpoints(&endpoints, &crate::REVIEWED_DIRECT_PORTS, 144, begin.reload_id).await?;

    let error = finalize_direct_runtime_reload(&"0".repeat(64), 144, begin.reload_id)
        .await
        .expect_err("a digest mismatch cannot commit physical permits");
    assert!(format!("{error:#}").contains("digest"));
    let blocked = armed_guard().clone().expect("blocked state");
    assert_eq!(blocked.intent.mode, KillSwitchStatusMode::Blocked);
    assert!(blocked.direct_endpoints.is_empty());
    assert!(blocked.direct_reload.is_none());
    cleanup().await;
    Ok(())
}

#[tokio::test]
#[serial]
async fn authenticated_renewal_extends_only_the_exact_committed_lease() -> Result<()> {
    cleanup().await;
    locked_direct_test_session().await?;
    let begin = begin_direct_runtime_reload(145).await?;
    lock(None).await?;
    let endpoints = test_config_with_direct().direct_endpoints;
    let digest = crate::direct_endpoint_digest(&endpoints).unwrap();
    replace_direct_endpoints(&endpoints, &crate::REVIEWED_DIRECT_PORTS, 145, begin.reload_id).await?;
    finalize_direct_runtime_reload(&digest, 145, begin.reload_id).await?;
    let first_deadline = armed_guard()
        .as_ref()
        .and_then(|armed| armed.direct_reload.as_ref())
        .and_then(|lease| lease.expires_at)
        .expect("committed deadline");

    let renewed = renew_direct_runtime_reload(&digest, 145, begin.reload_id).await?;
    assert_eq!(renewed.endpoint_digest, digest);
    let second_deadline = armed_guard()
        .as_ref()
        .and_then(|armed| armed.direct_reload.as_ref())
        .and_then(|lease| lease.expires_at)
        .expect("renewed deadline");
    assert!(second_deadline > first_deadline);
    assert_eq!(
        armed_guard()
            .as_ref()
            .and_then(|armed| armed.direct_reload.as_ref())
            .map(|lease| lease.phase),
        Some(DirectReloadPhase::Committed)
    );
    cleanup().await;
    Ok(())
}

#[tokio::test]
#[serial]
async fn mismatched_renewal_does_not_block_the_network() -> Result<()> {
    cleanup().await;
    locked_direct_test_session().await?;
    let begin = begin_direct_runtime_reload(146).await?;
    lock(None).await?;
    let endpoints = test_config_with_direct().direct_endpoints;
    let digest = crate::direct_endpoint_digest(&endpoints).unwrap();
    replace_direct_endpoints(&endpoints, &crate::REVIEWED_DIRECT_PORTS, 146, begin.reload_id).await?;
    finalize_direct_runtime_reload(&digest, 146, begin.reload_id).await?;

    let error = renew_direct_runtime_reload(&"0".repeat(64), 146, begin.reload_id)
        .await
        .expect_err("a heartbeat for another endpoint set must not renew");
    let message = format!("{error:#}");
    assert!(
        message.contains(DIRECT_RENEW_FAILED_PREFIX),
        "{message}"
    );
    assert!(!message.contains("traffic is Blocked"), "{message}");
    let still = armed_guard().clone().expect("renewal failure must not disarm by itself");
    assert_eq!(still.intent.mode, KillSwitchStatusMode::Locked);
    assert!(!still.direct_endpoints.is_empty());
    cleanup().await;
    Ok(())
}

#[tokio::test]
#[serial]
async fn failed_blocked_render_never_publishes_an_empty_direct_set() -> Result<()> {
    cleanup().await;
    let core = locked_direct_test_session().await?;
    let begin = begin_direct_runtime_reload(147).await?;
    lock(None).await?;
    let endpoints = test_config_with_direct().direct_endpoints;
    let digest = crate::direct_endpoint_digest(&endpoints).unwrap();
    replace_direct_endpoints(&endpoints, &crate::REVIEWED_DIRECT_PORTS, 147, begin.reload_id).await?;
    finalize_direct_runtime_reload(&digest, 147, begin.reload_id).await?;

    let committed = armed_guard().clone().expect("committed state");
    let failures = SimulatedStateFailures::arm(false, true);
    let result = transition_direct_to_blocked_unlocked(committed, Some(core), None).await;
    result.expect_err("the simulated WFP narrowing must fail");

    let retry = armed_guard()
        .clone()
        .expect("prior live state remains published");
    assert_eq!(retry.intent.mode, KillSwitchStatusMode::Locked);
    assert_eq!(
        crate::direct_endpoint_digest(&retry.direct_endpoints).unwrap(),
        digest
    );
    assert!(
        retry
            .direct_reload
            .as_ref()
            .and_then(|lease| lease.expires_at)
            .is_some_and(|deadline| deadline <= std::time::Instant::now()),
        "the retained receipt must be poisoned so the watchdog retries Blocked"
    );
    assert_eq!(status().await.direct_endpoint_digest, digest);

    drop(failures);
    transition_direct_to_blocked_unlocked(retry, Some(core), None).await?;
    let blocked = armed_guard().clone().expect("retry committed Blocked");
    assert_eq!(blocked.intent.mode, KillSwitchStatusMode::Blocked);
    assert!(blocked.direct_endpoints.is_empty());
    cleanup().await;
    Ok(())
}

#[tokio::test]
#[serial]
async fn core_replacement_during_pending_direct_commit_fails_closed() -> Result<()> {
    cleanup().await;
    locked_direct_test_session().await?;
    let begin = begin_direct_runtime_reload(155).await?;
    lock(None).await?;
    let endpoints = test_config_with_direct().direct_endpoints;
    replace_direct_endpoints(&endpoints, &crate::REVIEWED_DIRECT_PORTS, 155, begin.reload_id).await?;
    crate::core::manager::set_running_core_identity_for_kill_switch_tests(Some((4242, 8)))
        .await;

    let error = replace_direct_endpoints(&endpoints, &crate::REVIEWED_DIRECT_PORTS, 155, begin.reload_id)
        .await
        .expect_err("a recycled PID with a new restart count is a different Core");
    assert!(format!("{error:#}").contains("locked tunnel grant"));
    let blocked = armed_guard().clone().expect("blocked state");
    assert_eq!(blocked.intent.mode, KillSwitchStatusMode::Blocked);
    assert!(blocked.direct_endpoints.is_empty());
    assert!(blocked.direct_reload.is_none());
    cleanup().await;
    Ok(())
}

#[tokio::test]
#[serial]
async fn same_pid_tunnel_luid_recreation_revokes_the_pending_direct_set() -> Result<()> {
    cleanup().await;
    locked_direct_test_session().await?;
    let begin = begin_direct_runtime_reload(166).await?;
    lock(None).await?;
    let endpoints = test_config_with_direct().direct_endpoints;
    let digest = crate::direct_endpoint_digest(&endpoints).unwrap();
    replace_direct_endpoints(&endpoints, &crate::REVIEWED_DIRECT_PORTS, 166, begin.reload_id).await?;

    // The test engine resolves the live alias to LUID 0. Changing only the recorded LUID
    // models same-PID Mihomo recreating WinTUN between replacement and finalize.
    armed_guard().as_mut().expect("pending state").tun_luid = Some(77);
    let error = finalize_direct_runtime_reload(&digest, 166, begin.reload_id)
        .await
        .expect_err("a same-PID tunnel replacement must invalidate physical permits");
    assert!(format!("{error:#}").contains("TUN"));
    let blocked = armed_guard().clone().expect("blocked state");
    assert_eq!(blocked.intent.mode, KillSwitchStatusMode::Blocked);
    assert!(blocked.direct_endpoints.is_empty());
    assert!(blocked.direct_reload.is_none());
    cleanup().await;
    Ok(())
}

#[tokio::test]
#[serial]
async fn direct_security_identity_stays_coherent_during_harmless_manager_contention() {
    cleanup().await;
    crate::core::manager::set_running_core_identity_for_kill_switch_tests(Some((5151, 4)))
        .await;
    assert_eq!(
        current_core_instance_for_direct_security(),
        Some(CoreInstance {
            pid: 5151,
            generation: 4,
        })
    );

    let manager = crate::core::manager::CORE_MANAGER.lock().await;
    assert_eq!(
        current_core_instance_for_direct_security(),
        Some(CoreInstance {
            pid: 5151,
            generation: 4,
        }),
        "one packed atomic read must not convert harmless lock contention into owner loss"
    );
    drop(manager);
    cleanup().await;
}

#[tokio::test]
#[serial]
async fn initial_arm_refuses_direct_endpoints_outside_a_reload_lease() {
    cleanup().await;
    let error = arm_bootstrap(
        &test_config_with_direct(),
        "/opt/tono/mihomo",
        "owner-alice",
    )
    .await
    .expect_err("StartClash must not bypass the lease-backed DIRECT transaction");
    assert!(format!("{error:#}").contains("runtime-reload transaction"));
    assert!(armed_guard().is_none());
    cleanup().await;
}

/// P2: `lock` records the core instance and renders the permit from it. Reading the core
/// twice let the two disagree — `status_snapshot_nonblocking` serves a cache whenever the
/// core manager is busy — and a disagreement is permanent, because `tunnel_permit_luid`
/// refuses to revive an unidentified grant. One read, threaded through, cannot disagree.
#[test]
fn locking_renders_the_permit_from_the_very_instance_it_recorded() {
    let running = CoreInstance {
        pid: 4242,
        generation: 3,
    };
    for recorded in [
        None,
        Some(running),
        Some(CoreInstance {
            pid: 1,
            generation: 0,
        }),
    ] {
        let armed = Armed {
            intent: valid_intent(KillSwitchStatusMode::Locked, true),
            tun_luid: Some(0x7777),
            core_instance: recorded,
            direct_endpoints: Vec::new(),
            direct_tcp_addresses: Vec::new(),
            reviewed_direct_ports: Vec::new(),
            direct_reload: None,
        };
        // This is exactly what `lock` now does: `armed.core_instance` and the render's
        // `current_core` are the same value.
        assert_eq!(
            rule_config_for(&armed, armed.core_instance).tun_luid,
            recorded.map(|_| 0x7777),
            "a render from the recorded instance agrees with it by construction"
        );
    }

    // The defect this replaces: read #1 missed the core, read #2 saw it. The permit is
    // retracted at the instant it is granted — and `None` can never match again, so the
    // machine stays Locked, verified and live with every application's traffic dropped
    // leaving the TUN.
    let stale = Armed {
        intent: valid_intent(KillSwitchStatusMode::Locked, true),
        tun_luid: Some(0x7777),
        core_instance: None,
        direct_endpoints: Vec::new(),
        direct_tcp_addresses: Vec::new(),
        reviewed_direct_ports: Vec::new(),
        direct_reload: None,
    };
    assert_eq!(rule_config_for(&stale, Some(running)).tun_luid, None);
    assert_eq!(
        rule_config_for(&stale, None).tun_luid,
        None,
        "and no later tick can revive it"
    );
}

/// The observability half: `mode` alone cannot tell "Locked and carrying traffic" from
/// "Locked with the permit retracted". `tunnel_permit_rendered` changes only after the exact
/// install/verify operation succeeds, never while merely constructing an expected model.
#[tokio::test]
#[serial]
async fn the_status_flag_tracks_what_the_last_exact_install_proved() {
    let running = CoreInstance {
        pid: 90,
        generation: 0,
    };
    let armed = Armed {
        intent: valid_intent(KillSwitchStatusMode::Locked, true),
        tun_luid: Some(0x99),
        core_instance: Some(running),
        direct_endpoints: Vec::new(),
        direct_tcp_addresses: Vec::new(),
        reviewed_direct_ports: Vec::new(),
        direct_reload: None,
    };

    install_unlocked_for(&armed, Some(running)).await.unwrap();
    assert!(TUNNEL_PERMIT_RENDERED.load(Ordering::Relaxed));

    // Same mode, same `wanted`/`verified`/`live` — only this flag changes.
    install_unlocked_for(&armed, None).await.unwrap();
    assert!(!TUNNEL_PERMIT_RENDERED.load(Ordering::Relaxed));
}

/// P1: `live` is a staleness cache, and its budget has to cover a **successful** but slow
/// watchdog tick. At 1.5 s it did not: one sleep (1 s) plus a verify that this module
/// itself calls merely "pathological but reportable" at `WFP_SLOW_CALL` (2 s) already
/// exceeds it, so a healthy machine reported `live: false` and the app read it as unhealthy.
#[test]
fn the_verify_cache_survives_a_slow_but_successful_watchdog_tick() {
    assert!(
        VERIFY_CACHE_TTL > WATCHDOG_PERIOD + WFP_SLOW_CALL,
        "the budget must cover a whole slow-but-successful refresh interval"
    );
    assert!(
        VERIFY_CACHE_TTL <= std::time::Duration::from_secs(10),
        "and stay far below the 25 s call timeout, so a wedged engine still reads dead"
    );

    let slow_tick = std::time::Instant::now()
        .checked_sub(WATCHDOG_PERIOD + WFP_SLOW_CALL)
        .expect("the test host has been up for more than three seconds");
    assert!(
        verify_reads_live(Some((slow_tick, true))),
        "a successful verify that merely took a long time is still alive"
    );

    // What the TTL must never soften.
    assert!(
        !verify_reads_live(Some((std::time::Instant::now(), false))),
        "a verify that actually failed is dead immediately, TTL or no TTL"
    );
    assert!(!verify_reads_live(None), "no verify has ever run");
    let expired = std::time::Instant::now()
        .checked_sub(VERIFY_CACHE_TTL + std::time::Duration::from_millis(1))
        .expect("the test host has been up for more than the TTL");
    assert!(
        !verify_reads_live(Some((expired, true))),
        "an answer older than the budget is stale, not live"
    );
}

#[tokio::test]
#[serial]
async fn lock_grants_the_tunnel_permit_against_the_running_core_and_restrict_revokes_it()
-> Result<()> {
    cleanup().await;
    crate::core::manager::set_running_core_identity_for_kill_switch_tests(Some((4242, 1)))
        .await;
    arm_bootstrap(&test_config(), "/opt/tono/mihomo", "owner-alice").await?;
    assert!(armed_guard().as_ref().unwrap().core_instance.is_none());

    lock(None).await?;
    let armed = armed_guard().clone().expect("armed");
    assert_eq!(armed.tun_luid, Some(0));
    assert_eq!(
        armed.core_instance,
        current_core_instance().await,
        "the grant names the core that was running when lock ran"
    );
    assert!(armed.core_instance.is_some());
    assert_eq!(render(&armed).await.tun_luid, Some(0));

    restrict_bootstrap().await?;
    let armed = armed_guard().clone().expect("still armed");
    assert!(armed.tun_luid.is_none());
    assert!(
        armed.core_instance.is_none(),
        "the grant is given back with the LUID"
    );
    cleanup().await;
    Ok(())
}

#[tokio::test]
#[serial]
async fn release_is_refused_until_dns_restore_is_proven() -> Result<()> {
    cleanup().await;
    arm_bootstrap(&test_config(), "/opt/tono/mihomo", "owner-alice").await?;
    simulate_machine_still_on_loopback_dns();
    atomic_write(&dns_snapshot_path(), b"{ corrupt").await?;

    let error = release()
        .await
        .expect_err("release must be refused while DNS restore is unproven");
    assert!(format!("{error:#}").contains("corrupt"));
    assert!(
        ARMED.lock().unwrap().is_some(),
        "a refused release keeps the block armed"
    );
    assert!(tokio::fs::metadata(intent_path()).await.is_ok());

    tokio::fs::remove_file(dns_snapshot_path()).await?;
    let status = release().await?;
    assert!(!status.wanted);
    cleanup().await;
    Ok(())
}

#[tokio::test]
#[serial]
async fn restored_locked_intent_relocks_after_core_restore() -> Result<()> {
    cleanup().await;
    TEST_CORE_STARTING.store(true, Ordering::Relaxed);
    let intent = valid_intent(KillSwitchStatusMode::Locked, true);
    atomic_write(&intent_path(), &serde_json::to_vec_pretty(&intent)?).await?;

    restore_on_service_start().await?;
    // Downgraded for safety — and marked for re-lock once the core is back.
    assert_eq!(
        ARMED.lock().unwrap().as_ref().unwrap().intent.mode,
        KillSwitchStatusMode::Blocked
    );

    crate::core::manager::set_running_core_identity_for_kill_switch_tests(Some((4242, 1)))
        .await;
    relock_restored_tunnel().await?;
    let armed = ARMED.lock().unwrap().clone().expect("still armed");
    assert_eq!(armed.intent.mode, KillSwitchStatusMode::Locked);
    assert_eq!(armed.tun_luid, Some(0));

    // The marker is consumed: a second call is a no-op and cannot re-lock a
    // restrict-bootstrap that happened in between.
    restrict_bootstrap().await?;
    relock_restored_tunnel().await?;
    assert_eq!(
        ARMED.lock().unwrap().as_ref().unwrap().intent.mode,
        KillSwitchStatusMode::Blocked
    );
    cleanup().await;
    Ok(())
}

#[tokio::test]
#[serial]
async fn direct_endpoints_are_validated_against_the_wechat_contract() -> Result<()> {
    cleanup().await;
    let base = test_config();

    // Port contract: tcp only 80/443, udp only 443/8000.
    for (port, protocol) in [(22_u16, ProxyProtocol::Tcp), (53, ProxyProtocol::Udp)] {
        let mut config = base.clone();
        config.direct_endpoints = vec![ProxyEndpoint {
            ip: "203.0.113.9".to_owned(),
            port,
            protocol,
        }];
        assert!(
            validate_direct_endpoints(&config).is_err(),
            "accepted port {port}/{protocol:?}"
        );
    }
    // Permanently protected resolvers, private space, and the selected node address
    // itself must never go DIRECT.
    for ip in [
        "1.1.1.1",
        "8.8.8.8",
        "10.0.0.9",
        "127.0.0.1",
        "169.254.1.1",
        "100.64.0.1",
        "198.18.0.1",
        "203.0.113.9",
        "224.0.0.1",
        "2001:4860:4860::8888",
    ] {
        let mut config = base.clone();
        config.direct_endpoints = vec![ProxyEndpoint {
            ip: ip.to_owned(),
            port: 443,
            protocol: ProxyProtocol::Tcp,
        }];
        assert!(validate_direct_endpoints(&config).is_err(), "accepted {ip}");
    }
    let mut config = base.clone();
    config.proxy_endpoints = vec![ProxyEndpoint {
        ip: "9.9.9.9".to_owned(),
        port: 443,
        protocol: ProxyProtocol::Tcp,
    }];
    config.direct_endpoints = vec![ProxyEndpoint {
        ip: "9.9.9.9".to_owned(),
        port: 443,
        protocol: ProxyProtocol::Tcp,
    }];
    assert!(
        validate_direct_endpoints(&config).is_err(),
        "accepted the selected node address as DIRECT"
    );

    let mut config = base.clone();
    config.direct_endpoints = vec![ProxyEndpoint {
        ip: "9.0.0.9".to_owned(),
        port: 443,
        protocol: ProxyProtocol::Tcp,
    }];
    validate_direct_endpoints(&config)
        .expect("a public exact WeChat endpoint should be accepted");

    // The 256-entry bound.
    let mut config = base.clone();
    config.direct_endpoints = (0..257_u32)
        .map(|index| ProxyEndpoint {
            ip: format!("203.0.{}.{}", 113 + index / 256, index % 256),
            port: 443,
            protocol: ProxyProtocol::Tcp,
        })
        .collect();
    assert!(
        validate_direct_endpoints(&config).is_err(),
        "accepted more than 256 direct endpoints"
    );
    cleanup().await;
    Ok(())
}

/// `proxy_endpoints` is the list every ALE session filter is emitted from, and the
/// intent carrying it is persisted with `wanted: true` *before* the WFP transaction
/// runs. An unbounded list therefore arms the machine fail-closed with an install too
/// large to finish, replayed at every service start. Every sibling list is bounded;
/// this one must be too.
#[tokio::test]
async fn replace_proxy_endpoints_rejects_empty() {
    assert!(replace_proxy_endpoints(&[]).await.is_err());
}

#[test]
fn proxy_endpoints_are_bounded_like_every_sibling_list() {
    let mut config = test_config();
    config.proxy_endpoints = (0..MAX_PROXY_ENDPOINTS as u32)
        .map(|index| ProxyEndpoint {
            ip: format!("198.51.{}.{}", index / 256, index % 256),
            port: 443,
            protocol: ProxyProtocol::Tcp,
        })
        .collect();
    validate_config(&config).expect("the bound itself must still be accepted");

    config.proxy_endpoints.push(ProxyEndpoint {
        ip: "198.51.101.1".to_owned(),
        port: 443,
        protocol: ProxyProtocol::Tcp,
    });
    let err = validate_config(&config)
        .expect_err("accepted an unbounded proxy_endpoints list")
        .to_string();
    assert!(
        err.contains("proxy_endpoints"),
        "the refusal must name the list that was too long, got {err}"
    );

    // A real session carries the selected node plus at most the home route.
    assert!(validate_config(&test_config()).is_ok());
}

/// The S1 residual risk in miniature: a WFP call that never returns must produce a
/// mappable error, and the abandoned blocking thread must keep the single-writer claim
/// until the kernel call really comes back. The FFI is mock-gated off Windows, so the
/// closure stands in for a wedged `Fwpm*` call — the ownership rules under test are the
/// engine-independent part.
#[tokio::test]
#[serial]
async fn a_wedged_engine_call_times_out_and_blocks_a_second_wfp_writer() -> Result<()> {
    let (release, blocked) = std::sync::mpsc::channel::<()>();
    let wedged = move || -> Result<()> {
        // Returns only when the test says so — the stand-in for a BFE that never answers.
        let _ = blocked.recv_timeout(std::time::Duration::from_secs(30));
        Ok(())
    };

    let timed_out =
        bounded_engine_call(std::time::Duration::from_millis(50), "install", wedged)
            .await
            .expect_err("a call that never returns must not be awaited forever");
    let message = format!("{timed_out:#}");
    assert!(message.contains(WFP_ENGINE_WEDGED_PREFIX), "{message}");
    assert!(message.contains("install"), "{message}");

    // The claim is still held by the running thread, so nothing may start a second WFP
    // transaction — the refusal names the operation that is stuck.
    let refused = bounded_engine_call(std::time::Duration::from_secs(5), "verify", || Ok(()))
        .await
        .expect_err("a second writer must be refused while the first is inside the kernel");
    let message = format!("{refused:#}");
    assert!(message.contains(WFP_ENGINE_WEDGED_PREFIX), "{message}");
    assert!(message.contains("install"), "{message}");

    // Only the abandoned call itself releases the claim, and it does so on its own thread.
    release.send(()).expect("the wedged call is still running");
    for _ in 0..300 {
        if engine_call_in_flight().is_none() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(
        engine_call_in_flight().is_none(),
        "the blocking thread must release the claim when the call finally returns"
    );
    bounded_engine_call(std::time::Duration::from_secs(5), "install", || Ok(())).await?;
    Ok(())
}

#[tokio::test]
#[serial]
async fn a_healthy_engine_call_leaves_no_claim_behind() -> Result<()> {
    bounded_engine_call(std::time::Duration::from_secs(5), "install", || Ok(())).await?;
    assert!(
        engine_call_in_flight().is_none(),
        "a completed call must not keep the next operation out"
    );
    let error = bounded_engine_call(
        std::time::Duration::from_secs(5),
        "verify",
        || -> Result<()> { bail!("engine said no") },
    )
    .await
    .expect_err("engine errors still propagate");
    assert!(format!("{error:#}").contains("engine said no"));
    assert!(engine_call_in_flight().is_none());
    Ok(())
}

/// #1284: SCM Stop must not drop the runtime while a release in another task is still inside
/// its WFP removal; the kernel call is a stand-in closure that returns after the Stop timeout.
#[tokio::test]
#[serial]
async fn stop_waits_for_an_in_flight_wfp_removal_before_the_runtime_is_dropped() -> Result<()> {
    let (release, blocked) = std::sync::mpsc::channel::<()>();
    let removal = move || -> Result<()> {
        let _ = blocked.recv_timeout(std::time::Duration::from_secs(30));
        Ok(())
    };
    // The release's own caller already gave up on the answer; the kernel call keeps running.
    bounded_engine_call(std::time::Duration::from_millis(50), "remove all filters", removal)
        .await
        .expect_err("the removal outlasts its caller's deadline");
    assert!(engine_call_in_flight().is_some());

    // The removal stays blocked until the test releases it, so no scheduling delay can let a
    // Stop that does not wait look correct: it would have returned before the timeout.
    let settle = settle_in_flight_wfp_removal(std::time::Duration::from_secs(10));
    tokio::pin!(settle);
    let early = tokio::time::timeout(std::time::Duration::from_millis(300), &mut settle).await;
    assert!(
        early.is_err(),
        "Stop must not go on to drop the runtime while the removal is inside the engine"
    );
    release.send(()).expect("the removal thread is still waiting");

    let settled = settle.await;

    assert!(engine_call_in_flight().is_none());
    assert!(settled);
    Ok(())
}

#[tokio::test]
#[serial]
async fn direct_endpoints_live_only_in_the_armed_session_memory() -> Result<()> {
    cleanup().await;
    locked_direct_test_session().await?;
    let begin = begin_direct_runtime_reload(199).await?;
    lock(None).await?;
    let endpoints = test_config_with_direct().direct_endpoints;
    let digest = crate::direct_endpoint_digest(&endpoints).unwrap();
    replace_direct_endpoints(&endpoints, &crate::REVIEWED_DIRECT_PORTS, 199, begin.reload_id).await?;
    finalize_direct_runtime_reload(&digest, 199, begin.reload_id).await?;
    assert_eq!(
        ARMED
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .direct_endpoints
            .len(),
        2
    );

    let armed = armed_guard().clone().expect("still armed");
    // Two exact-tuple permits (rule G), plus the reviewed-port class (rule H): one filter
    // per port per protocol per address family. Derived from the constant rather than
    // written as a literal, so adding a reviewed port cannot quietly change the count.
    // One filter per declared port, TCP only — the UDP half was withdrawn because nothing
    // routes unpinned UDP to the physical interface for it to cover.
    let reviewed = crate::REVIEWED_DIRECT_PORTS.len();
    assert_eq!(
        wfp_model::expected_filters(&render(&armed).await)
            .iter()
            .filter(|filter| filter.name.contains("DIRECT"))
            .count(),
        2 + reviewed,
        "each approved tuple must be one ALE permit carrying both Mihomo identity and the exact tuple"
    );
    let persisted = tokio::fs::read_to_string(intent_path()).await?;
    assert!(
        !persisted.contains("direct_endpoints") && !persisted.contains("reload_id"),
        "volatile DIRECT endpoints and leases must never enter startup intent"
    );

    restrict_bootstrap().await?;
    let armed = armed_guard().clone().expect("still armed");
    assert!(armed.direct_endpoints.is_empty());
    assert!(armed.direct_reload.is_none());
    assert!(
        !wfp_model::expected_filters(&render(&armed).await)
            .iter()
            .any(|filter| filter.name.contains("DIRECT")),
        "Protected Offline must not keep DIRECT permits installed"
    );

    // Startup recovery also rebuilds with an empty set (fail-closed until the App's next
    // authenticated lease transaction). Core is treated as starting so this observes the
    // rebuilt session rather than the idle release.
    TEST_CORE_STARTING.store(true, Ordering::Relaxed);
    restore_on_service_start().await?;
    assert!(
        ARMED
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .direct_endpoints
            .is_empty()
    );

    // And a later arm that omits them inherits nothing from the previous session.
    release().await?;
    arm_bootstrap(&test_config(), "/opt/tono/mihomo", "owner-alice").await?;
    assert!(
        ARMED
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .direct_endpoints
            .is_empty()
    );
    cleanup().await;
    Ok(())
}

#[tokio::test]
#[serial]
async fn ai_home_start_requires_matching_contract_and_guards_session_mutations() -> Result<()> {
    cleanup().await;
    let mut base: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../../../tooling/scripts/sing-box/runtime-template.json"
    ))?;
    base["inbounds"][0]["interface_name"] = serde_json::json!("Tono");
    base["inbounds"][0]["route_exclude_address"] = serde_json::json!(["93.184.216.34/32"]);
    base["experimental"]["clash_api"]["external_controller"] = serde_json::json!("127.0.0.1:9097");
    base["experimental"]["clash_api"]["secret"] = serde_json::json!("11".repeat(32));
    base["outbounds"] = serde_json::json!([
        {"type":"vless","tag":"Fixture Alpha","server":"93.184.216.34","server_port":443,
         "uuid":"00000000-0000-4000-8000-000000000000",
         "tls":{"enabled":true,"server_name":"example.com","utls":{"enabled":true,"fingerprint":"chrome"},
                "reality":{"enabled":true,"public_key":"3p7bfXt9wbTTW2HC7OQ1Nz-DQ8hbeGdNrfx-FG-IK08","short_id":"0123456789abcdef"}}},
        {"type":"selector","tag":"Tono-Exit","outbounds":["Fixture Alpha"],"default":"Fixture Alpha"}
    ]);
    let stable_bundle = crate::RuntimeBundle {
        yaml: base.to_string(),
        assets: Vec::new(),
        core_path: "/opt/tono/sing-box".to_owned(),
        remote_providers: Vec::new(),
    };

    let graph = crate::three_tier::ai_home_graph(
        "Tono-Home-Residential",
        "Ethernet 7",
        "198.18.176.0/20",
    )
    .map_err(anyhow::Error::msg)?;
    let mut ai_home_json = base.clone();
    ai_home_json["route"] = graph["route"].clone();
    ai_home_json["dns"] = graph["dns"].clone();
    ai_home_json["outbounds"]
        .as_array_mut()
        .unwrap()
        .extend([
            serde_json::json!({
                "type":"socks","tag":"Tono-Home-Residential","server":"isp.decodo.com","server_port":10001,
                "version":"5","username":"fixture-user","password":"fixture-password","network":"tcp","detour":"Tono-Exit"
            }),
            graph["direct_outbound"].clone(),
        ]);
    let ai_home_bundle = crate::RuntimeBundle {
        yaml: ai_home_json.to_string(),
        assets: Vec::new(),
        core_path: "/opt/tono/sing-box".to_owned(),
        remote_providers: Vec::new(),
    };

    let whole_host_ks = test_config();
    let mut ai_home_ks = test_config();
    ai_home_ks.ai_home_scoped = true;

    assert!(!admit_ai_home_start(&stable_bundle, Some(&whole_host_ks)).await?);
    assert!(admit_ai_home_start(&ai_home_bundle, Some(&whole_host_ks)).await.is_err());
    assert!(admit_ai_home_start(&stable_bundle, Some(&ai_home_ks)).await.is_err());
    assert!(admit_ai_home_start(&ai_home_bundle, None).await.is_err());
    assert!(admit_ai_home_start(&ai_home_bundle, Some(&ai_home_ks)).await?);

    // Tightening commit ordering: if a whole-host barrier is live and installing AI Home fails,
    // the persisted intent on disk must stay whole-host (`ai_home_scoped == false`).
    arm_bootstrap(&whole_host_ks, "/opt/tono/sing-box", "owner-alice").await?;
    let fail_install = SimulatedStateFailures::arm(false, true);
    assert!(arm_bootstrap(&ai_home_ks, "/opt/tono/sing-box", "owner-alice").await.is_err());
    let on_disk: IntentRecord = serde_json::from_slice(&tokio::fs::read(intent_path()).await?)?;
    assert!(!on_disk.ai_home_scoped);
    drop(fail_install);

    // Committed AI Home arm persists `ai_home_scoped: true`, reports it on status, refuses
    // in-place runtime/endpoint mutations, and still releases normally without strict lockout.
    arm_bootstrap(&ai_home_ks, "/opt/tono/sing-box", "owner-alice").await?;
    let committed: IntentRecord = serde_json::from_slice(&tokio::fs::read(intent_path()).await?)?;
    assert!(committed.ai_home_scoped);
    assert!(status().await.ai_home_scoped);
    assert!(sing_box_full_tunnel_is_locked().is_err());
    assert!(replace_proxy_endpoints(&whole_host_ks.proxy_endpoints).await.is_err());

    release().await?;
    let disarmed = status().await;
    assert!(!disarmed.wanted);
    assert!(!disarmed.ai_home_scoped);
    cleanup().await;
    Ok(())
}

#[tokio::test]
#[serial]
async fn sing_box_direct_tcp_addresses_and_custom_ports_require_signed_policy_and_stay_volatile()
-> Result<()> {
    cleanup().await;
    locked_direct_test_session().await?;
    let mut cfg = test_config();
    cfg.direct_endpoints = vec![ProxyEndpoint {
        ip: "139.224.114.71".to_owned(),
        port: 55300,
        protocol: ProxyProtocol::Tcp,
    }];
    let tcp_addrs = vec!["103.253.207.41".to_owned()];

    // Without a signed policy, both custom-port TCP endpoints and direct_tcp_addresses are refused.
    assert!(
        commit_sing_box_direct_while_locked(&cfg.direct_endpoints, &[], &[], None, 199)
            .await
            .is_err()
    );
    assert!(
        commit_sing_box_direct_while_locked(&[], &[], &tcp_addrs, None, 199)
            .await
            .is_err()
    );

    // Sign a v5 policy covering 139.224.114.71:55300 and 103.253.207.41 using the direct_policy test helper.
    use base64::Engine as _;
    use ed25519_dalek::{Signer, SigningKey};
    let signing = SigningKey::from_bytes(&[9_u8; 32]);
    let json = r#"{"version":5,"revision":11,"domains":[],"mediaEndpoints":[],"webDomains":[],"directSuffixes":[],"tcpEndpoints":[{"address":"139.224.114.71","ports":[55300]}],"tcpDirectAddresses":["103.253.207.41"]}"#;
    let mut message = crate::policy_signature::TRAFFIC_POLICY_SIGNATURE_CONTEXT
        .as_bytes()
        .to_vec();
    message.extend_from_slice(json.as_bytes());
    let wrong_key_signed = crate::SignedTrafficPolicy {
        revision: 11,
        json: json.to_owned(),
        signature: base64::engine::general_purpose::STANDARD
            .encode(signing.sign(&message).to_bytes()),
    };
    // Production `DirectPolicy::verify` rejects a policy not signed by the compiled production key.
    assert!(
        commit_sing_box_direct_while_locked(
            &cfg.direct_endpoints,
            &[],
            &tcp_addrs,
            Some(&wrong_key_signed),
            199,
        )
        .await
        .is_err()
    );

    // Direct `validate_sing_box_direct_grants` against a verified DirectPolicy admits exact
    // signed entries and refuses unlisted/DNS/protected targets.
    let public = base64::engine::general_purpose::STANDARD
        .encode(signing.verifying_key().to_bytes());
    let policy =
        crate::core::direct_policy::DirectPolicy::verify_with_key(&wrong_key_signed, &public)
            .unwrap();
    let admitted = validate::validate_sing_box_direct_grants(&cfg, &tcp_addrs, Some(&policy))?;
    assert_eq!(admitted, vec!["103.253.207.41".parse::<Ipv4Addr>()?]);

    let mut bad_port = cfg.clone();
    bad_port.direct_endpoints[0].port = 53;
    assert!(validate::validate_sing_box_direct_grants(&bad_port, &[], Some(&policy)).is_err());

    let mut bad_unlisted = cfg.clone();
    bad_unlisted.direct_endpoints[0].port = 55301;
    assert!(validate::validate_sing_box_direct_grants(&bad_unlisted, &[], Some(&policy)).is_err());

    assert!(
        validate::validate_sing_box_direct_grants(
            &test_config(),
            &["103.253.207.42".to_owned()],
            Some(&policy),
        )
        .is_err()
    );

    cleanup().await;
    Ok(())
}

#[tokio::test]
#[serial]
async fn strict_start_admits_paired_home_tunnel_and_deduplicates_vless_endpoints() -> Result<()> {
    cleanup().await;
    let mut strict_doc: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../../../tooling/scripts/sing-box/runtime-template.json"
    ))?;
    let graph = crate::three_tier::graph(
        "Tono-Home-Residential",
        "Ethernet 7",
        "198.18.176.0/20",
    )
    .map_err(anyhow::Error::msg)?;
    strict_doc["route"] = graph["route"].clone();
    strict_doc["dns"] = graph["dns"].clone();
    strict_doc["inbounds"][0]["interface_name"] = serde_json::json!("Tono");
    strict_doc["inbounds"][0]["route_exclude_address"] = serde_json::json!(["93.184.216.34/32"]);
    strict_doc["experimental"]["clash_api"]["external_controller"] = serde_json::json!("127.0.0.1:9097");
    strict_doc["experimental"]["clash_api"]["secret"] = serde_json::json!("11".repeat(32));
    strict_doc["outbounds"] = serde_json::json!([
        {
            "type": "vless",
            "tag": "Fixture Alpha",
            "server": "93.184.216.34",
            "server_port": 443,
            "uuid": "00000000-0000-4000-8000-000000000000",
            "tls": {"enabled":true,"server_name":"example.com","utls":{"enabled":true,"fingerprint":"chrome"},
                    "reality":{"enabled":true,"public_key":"3p7bfXt9wbTTW2HC7OQ1Nz-DQ8hbeGdNrfx-FG-IK08","short_id":"0123456789abcdef"}}
        },
        {"type":"selector","tag":"Tono-Exit","outbounds":["Fixture Alpha"],"default":"Fixture Alpha"},
        {
            "type": "vless",
            "tag": "Tono-Home-Fixture Alpha",
            "server": "93.184.216.34",
            "server_port": 443,
            "uuid": "11111111-1111-4111-8111-111111111111",
            "network": "tcp",
            "tls": {"enabled":true,"server_name":"example.com","utls":{"enabled":true,"fingerprint":"chrome"},
                    "reality":{"enabled":true,"public_key":"3p7bfXt9wbTTW2HC7OQ1Nz-DQ8hbeGdNrfx-FG-IK08","short_id":"0123456789abcdef"}}
        },
        {
            "type": "selector",
            "tag": "Tono-Home-Residential",
            "outbounds": ["Tono-Home-Fixture Alpha"],
            "default": "Tono-Home-Fixture Alpha",
            "interrupt_exist_connections": true
        },
        graph["direct_outbound"].clone()
    ]);
    let bundle = crate::RuntimeBundle {
        yaml: strict_doc.to_string(),
        assets: Vec::new(),
        core_path: "/opt/tono/sing-box".to_owned(),
        remote_providers: Vec::new(),
    };
    let token = "aa".repeat(32);
    let contract = admit_strict_start(&bundle, &token, true)
        .await?
        .expect("strict runtime returns contract");
    assert_eq!(
        contract.exit_endpoints,
        vec![ProxyEndpoint {
            ip: "93.184.216.34".into(),
            port: 443,
            protocol: crate::ProxyProtocol::Tcp,
        }]
    );
    cleanup().await;
    Ok(())
}
