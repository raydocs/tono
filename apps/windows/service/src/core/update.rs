//! Native coordinator. All calls execute under the Service lifecycle writer;
//! the on-disk lock also serializes the independently running SYSTEM executor.
mod gate;
pub(crate) mod security;
use super::{
    auth::AuthenticatedOwner, desired, dns, manager, windows_kill_switch as wfp, windows_security,
};
use crate::update_contract::{
    Components, Observation, Phase, Protection, Receipt, ReleaseManifest, TargetId,
};
use crate::update_transaction::*;
use crate::update_wire::{UpdateRequest, UpdateStatus};
use anyhow::{Context as _, Result, ensure};
pub use super::windows_kill_switch::strict_kill_switch_intent_on_disk;
pub use gate::{GateReason, GateRefusal, GateReport, reason_of, refusal};
pub use security::{
    NotRegisteredApp, UserLaunch, app_image, image, install_root, parent_image, pin_path,
    process_clock_now, program_files, record_installed_version, resume_successor, tunnel_absent,
    verify_tree,
};
use std::{
    fs::OpenOptions,
    io::Read,
    path::{Path, PathBuf},
};

pub fn open_store() -> Result<Store> {
    let (root, _pins) = store_root()?;
    Store::open(&root)
}

/// The private `updates-v1` root, pinned against rename for as long as the caller holds the pins.
fn store_root() -> Result<(PathBuf, Vec<std::fs::File>)> {
    let paths = crate::service_paths();
    windows_security::ensure_private_installer_directory(paths.persistent_state_dir())?;
    let root = paths.persistent_state_dir().join("updates-v1");
    windows_security::ensure_private_installer_directory(&root)?;
    let pins = pin_path(&root, true)?;
    Ok((root, pins))
}

/// Whether the recorded executor may still run: only no process with that PID, or one created at
/// another time, is conclusive. Any probe error counts as alive (#1293).
#[cfg(windows)]
pub(crate) fn executor_possibly_live(recorded: &Image) -> bool {
    match super::process::process_started_at(recorded.pid) {
        Ok(None) => false,
        Ok(Some(started_at)) => started_at == recorded.started_at,
        Err(_) => true,
    }
}

pub fn pending() -> bool {
    // A locked/unreadable/corrupt store is uncertainty, not absence.
    open_store()
        .map(|mut store| {
            retire_inert(&mut store);
            store.pending()
        })
        .unwrap_or(true)
}

/// Archive an attempt whose receipt expired before anything was consumed (#1293, decision 119).
/// It can grant nothing, yet while recorded it fenced every other user's Connect, release and
/// Disconnect with no exit. A failed archive leaves it pending: uncertainty is not absence.
fn retire_inert(store: &mut Store) {
    let Ok(at) = now() else { return };
    if let Err(error) = store.retire_expired_inert(at) {
        tracing::warn!("expired unconsumed update attempt could not be archived: {error:#}");
    }
}

pub(crate) fn lifecycle_allowed(owner: &AuthenticatedOwner) -> Result<()> {
    let mut store = open_store()?;
    ensure!(
        store.state.manual_installer.is_none(),
        "manual installer owns the machine lifecycle"
    );
    retire_inert(&mut store);
    if !store.pending() {
        return Ok(());
    }
    let a = store.live_attempt(now()?)?;
    ensure!(
        a.execution == Execution::Replaced
            && matches!(
                a.receipt.phase,
                Phase::InstalledIdentityVerified | Phase::RecoveryVerified
            )
            && a.receipt.required_recovery == Protection::Connected
            && a.receipt.owner == owner.key,
        "update pending; normal lifecycle is fenced, Disconnect is not update cancellation"
    );
    store.authenticate_successor(&app_image(owner.peer_pid.context("missing peer PID")?)?)?;
    Ok(())
}

pub(crate) fn release_allowed() -> Result<()> {
    let mut store = open_store()?;
    retire_inert(&mut store);
    ensure!(
        !store.pending() && store.state.manual_installer.is_none(),
        "update pending; release/quit cannot cancel the recorded recovery obligation"
    );
    Ok(())
}

/// The update evidence read without the store's lock and without a write (BRICK-W5 d): no ACL is
/// re-applied, no `transaction.lock` is created and `state.json` is not re-published. An absent
/// root is the empty store [`store_root`] would create. A reparse point or an ACL that is not the
/// private one refuses; nothing re-applies it here.
fn read_store_state() -> Result<State> {
    let root = crate::service_paths()
        .persistent_state_dir()
        .join("updates-v1");
    if matches!(
        std::fs::symlink_metadata(&root),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound
    ) {
        return Ok(State::default());
    }
    let _pins = pin_path(&root, true)?;
    Store::read_state(&root)
}

/// Whether the manual installer that took the lease is gone for certain (Service half of
/// BRICK-W2): no process has its PID or that process has exited, or the PID now names a process
/// created at another time. A PID names one process object at a time. The same creation time
/// under any path, and any read failure, count as alive.
fn holder_conclusively_dead(
    holder: &Image,
    live: Result<Option<super::process::ProcessIdentity>>,
) -> bool {
    match live {
        Ok(None) => true,
        Ok(Some(process)) => process.started_at != holder.started_at,
        Err(_) => false,
    }
}

/// No manual installer lease, or one whose holder is conclusively dead. The lease itself is kept:
/// it still fences Connect, the other update requests, repair and startup Core restore until an
/// installer run replaces it.
fn no_live_lease(
    state: &State,
    live: impl FnOnce(u32) -> Result<Option<super::process::ProcessIdentity>>,
) -> Result<()> {
    match &state.manual_installer {
        None => Ok(()),
        Some(holder) if holder_conclusively_dead(holder, live(holder.pid)) => Ok(()),
        Some(holder) => Err(anyhow::anyhow!(
            "the manual installer lease holder (pid {}) may still be running",
            holder.pid
        )),
    }
}

/// The `ReleaseKillSwitch` admission. It reads the update evidence without writing it
/// (BRICK-W5 d) and refuses what `lifecycle_allowed` and [`release_allowed`] refuse, except a
/// manual installer lease whose holder is conclusively dead (Service half of BRICK-W2).
pub(crate) fn release_admission() -> Result<()> {
    release_admission_at(&read_store_state()?, super::process::process_identity)
}

fn release_admission_at(
    state: &State,
    live: impl FnOnce(u32) -> Result<Option<super::process::ProcessIdentity>>,
) -> Result<()> {
    // Not clock-proof by design: an unreadable clock counts as not expired, so it keeps refusing.
    ensure!(
        !state.blocks_at(now().unwrap_or(0)),
        "update pending; release/quit cannot cancel the recorded recovery obligation"
    );
    no_live_lease(state, live).context("manual installer owns the machine lifecycle")?;
    if let Some(holder) = &state.manual_installer {
        tracing::warn!(
            "releasing protection past a manual installer lease whose holder (pid {}) has exited; \
             the lease stays and still fences Connect",
            holder.pid
        );
    }
    Ok(())
}

/// The read-only update status `/status` publishes (BRICK-W10): whether the retained update
/// state records an attempt that is not committed. No lease, lock or DACL write, so a manual
/// installer lease, a held repair lock or an unprovable App image cannot turn this into a
/// refusal. `None` when the evidence cannot be read: unknown, never absence.
///
/// `/status` is polled every few seconds without the store lock, and a reader's open handle can
/// make the writer's `MoveFileExW` replace of `state.json` fail. So the store is read only when
/// nothing is cached; [`request`] replaces the cache with each answer it returns and clears it
/// after a refusal. Only Prepare, inside [`request`], creates a pending attempt; other writers
/// (executor, recovery, installer) can only end one, which leaves a stale `true`: still
/// incomplete, never a missed attempt.
pub(crate) fn attempt_pending_read_only() -> Option<bool> {
    let mut cached = PENDING_FOR_STATUS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    // A cached "pending" re-reads once its time bound passes, which may free an inert attempt. A
    // cached "not pending" that rests on the receipt having expired is dropped unless the clock
    // still confirms it (a failed or regressed clock must not keep an unproven answer).
    if cached.is_some_and(|entry| status_cache_stale(entry, now().ok())) {
        *cached = None;
    }
    if cached.is_none() {
        *cached = match read_store_state() {
            Ok(state) => {
                let at = now().ok();
                let pending = state.blocks_at(at.unwrap_or(0));
                // Only a never-consumed attempt can be freed by time; a live executor past the
                // expiry is probed again shortly, as it may exit before consuming.
                Some((pending, status_cache_bound(state.expiry_frees_attempt(), pending, at)))
            }
            Err(error) => {
                tracing::warn!("update state unreadable for status; reporting it as unknown: {error:#}");
                None
            }
        };
    }
    cached.map(|(pending, _)| pending)
}

/// Whether a cached answer must be read again at clock reading `at` (`None`: the clock failed).
fn status_cache_stale((pending, bound): (bool, u64), at: Option<u64>) -> bool {
    if pending {
        at.is_some_and(|at| at >= bound)
    } else {
        bound != u64::MAX && !at.is_some_and(|at| at >= bound)
    }
}

/// The time bound stored with a freshly read answer; `expires` is
/// [`State::expiry_frees_attempt`]. Only a never-consumed attempt can be freed by time; a live
/// executor past the expiry is probed again shortly, as it may exit before consuming.
fn status_cache_bound(expires: Option<u64>, pending: bool, at: Option<u64>) -> u64 {
    match expires {
        Some(expires) if pending => match at {
            Some(at) if at >= expires => at.saturating_add(30),
            _ => expires,
        },
        Some(expires) => expires,
        None => u64::MAX,
    }
}

/// `(pending, time bound)`: a pending answer is re-read at the bound; a not-pending answer that
/// rests on an expired receipt is valid only while the clock is at or past it. `u64::MAX` when
/// time cannot change the answer.
static PENDING_FOR_STATUS: std::sync::Mutex<Option<(bool, u64)>> = std::sync::Mutex::new(None);

/// The manual installer lease check for update requests. Only `Status`, the read the App sends
/// before its release, passes a conclusively dead holder (Service half of BRICK-W2); every other
/// request refuses any lease.
fn update_lease_gate(
    request: &UpdateRequest,
    state: &State,
    live: impl FnOnce(u32) -> Result<Option<super::process::ProcessIdentity>>,
) -> Result<()> {
    if state.manual_installer.is_none() {
        return Ok(());
    }
    match request {
        UpdateRequest::Status => no_live_lease(state, live).context("manual installation is pending"),
        _ => Err(anyhow::anyhow!("manual installation is pending")),
    }
}

/// Whether `tono-service-install --start-registered` may start the registered Service
/// (BRICK-W5 e): no manual installer lease whose holder may still run. A pending attempt does not
/// refuse the start; the starting Service fences it itself. Read without a lock or a write.
pub fn start_admission() -> Result<()> {
    no_live_lease(&read_store_state()?, super::process::process_identity)
}

fn verify_manifest(bytes: &[u8], signature: &str) -> Result<ReleaseManifest> {
    let manifest = ReleaseManifest::decode(bytes)?;
    let key = security::decode_base64(
        option_env!("TONO_UPDATER_PUBLIC_KEY")
            .context("Service has no pinned updater public key")?,
    )?;
    verify_signature_text(bytes, &key, &security::decode_base64(signature)?)?;
    Ok(manifest)
}

fn verify_signature_text(bytes: &[u8], pinned_key: &str, signature: &str) -> Result<()> {
    let signature = minisign_verify::Signature::decode(signature)?;
    // Tauri's existing boxes support Ed and ED. This is algorithm compatibility,
    // not a runtime key or test-key exception.
    minisign_verify::PublicKey::decode(pinned_key)?.verify(bytes, &signature, true)?;
    Ok(())
}

pub fn copy_private(
    source: &Path,
    destination: &Path,
    expected_size: u64,
    expected_digest: &str,
) -> Result<()> {
    let held = pin_path(source, false)?;
    let input = held.last().context("no source handle")?;
    ensure!(
        input.metadata()?.is_file() && input.metadata()?.len() == expected_size,
        "package size changed"
    );
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(destination)?;
    let copied = std::io::copy(&mut input.take(expected_size + 1), &mut output)?;
    output.sync_all()?;
    drop(output);
    ensure!(
        copied == expected_size && file_digest(destination)? == expected_digest,
        "private package digest/size mismatch"
    );
    Ok(())
}

pub fn components(root: &Path, service: &Path) -> Result<Components> {
    verify_tree(root, 0)?;
    let _service = pin_path(service, true)?;
    let sing_box = root.join("sing-box.exe");
    let mut images = vec![root.join("Tono.exe"), root.join("tono-core.exe"), service.to_path_buf()];
    if sing_box.is_file() {
        images.push(sing_box.clone());
    }
    for path in images {
        ensure!(
            !matches!(
                tono_authenticode::verify(&path),
                tono_authenticode::AuthenticodeVerdict::Invalid
            ),
            "invalid native image signature"
        );
    }
    Ok(Components {
        app_sha256: file_digest(&root.join("Tono.exe"))?,
        core_sha256: file_digest(&root.join("tono-core.exe"))?,
        privileged_sha256: file_digest(service)?,
        sing_box_sha256: if sing_box.is_file() {
            file_digest(&sing_box)?
        } else {
            String::new()
        },
    })
}

/// The one member a payload may introduce: the first package that carries sing-box has no
/// previous file to restore, and rollback deletes the introduction.
pub fn new_member_is_sing_box(target: &Path) -> bool {
    target.file_name().is_some_and(|name| {
        name.eq_ignore_ascii_case("sing-box.exe")
            || name.eq_ignore_ascii_case("sing-box-sha256.txt")
    })
}

/// The executor publishes only over members the installation already has, plus a first
/// sing-box. It meets any other new file or directory only after the Service is stopped, the
/// App is closed and the release sequence is consumed, so a native retry of that same release
/// is then refused as a replay. Prepare applies the same rule before any of that happens.
pub fn ensure_payload_publishable(source: &Path, target: &Path) -> Result<()> {
    if source.is_dir() {
        ensure!(
            target.is_dir(),
            "new installation directory requires a separate bootstrap install"
        );
        for entry in std::fs::read_dir(source)? {
            let entry = entry?;
            ensure_payload_publishable(&entry.path(), &target.join(entry.file_name()))?;
        }
    } else {
        ensure!(
            target.is_file() || new_member_is_sing_box(target),
            "new installation member requires a separate bootstrap install"
        );
    }
    Ok(())
}

fn installed_components(root: &Path) -> Result<Components> {
    components(
        root,
        &crate::service_paths()
            .install_dir()
            .join("tono-service.exe"),
    )
}

async fn protection(owner: &AuthenticatedOwner) -> Result<Protection> {
    let wfp = wfp::observe_for_update().await?;
    let core = manager::CORE_MANAGER.lock().await.status().await;
    let record = super::runtime::read_core_runtime_record().await?;
    match (core.core_pid, record.as_ref()) {
        (Some(pid), Some(record)) => ensure!(
            pid == record.pid
                && super::process::process_identity(pid)?.as_ref() == Some(&record.identity),
            "Core kernel identity does not match its supervised runtime"
        ),
        (None, None) => tunnel_absent("Tono")?,
        _ => anyhow::bail!("Core bookkeeping and runtime evidence disagree"),
    }
    let dns = dns::observe_for_update().await?;
    ensure!(
        wfp.last_error.is_none() && dns.last_error.is_none(),
        "network protection is uncertain"
    );
    if wfp.wanted {
        wfp::authorize_write_for(&owner.key)?;
        ensure!(wfp.live, "WFP retention was not observed");
        if core.core_pid.is_some()
            && wfp.verified
            && wfp.tunnel_permit_rendered
            && wfp.mode == crate::KillSwitchStatusMode::Locked
            && dns.enabled
            && dns.snapshot_present
        {
            return Ok(Protection::Connected);
        }
        ensure!(
            core.core_pid.is_none()
                && !wfp.tunnel_permit_rendered
                && !dns.enabled
                && !dns.snapshot_present,
            "Core/WFP/DNS transition is not quiescent"
        );
        Ok(Protection::ProtectedOffline)
    } else {
        ensure!(
            core.core_pid.is_none() && !dns.enabled && !wfp::residual_filters_present().await?,
            "unprotected state not proven"
        );
        Ok(Protection::Unprotected)
    }
}

fn owner_proxy_absent(owner: &AuthenticatedOwner) -> Result<()> {
    let crate::OwnerIdentity::Windows { sid } = &owner.identity else {
        anyhow::bail!("not a Windows owner");
    };
    security::no_proxy(sid)
}

fn begin_update_release(
    store: &mut Store,
    owner: &AuthenticatedOwner,
    peer: &Image,
) -> Result<()> {
    // Record the authenticated request before any release.
    // The original recovery obligation is never rewritten as Unprotected.
    store.request_disconnect(&owner.key, peer, now()?)?;
    wfp::authorize_write_for(&owner.key)?;
    Ok(())
}

fn prepare_failure_releases(strict: bool, core_stop_attempted: bool) -> bool {
    core_stop_attempted && !strict
}

async fn release_failed_preparation(
    store: &mut Store,
    owner: &AuthenticatedOwner,
    peer: &Image,
    core_stopped: bool,
) -> Result<()> {
    begin_update_release(store, owner, peer)?;
    let stopped = if core_stopped {
        Ok(())
    } else {
        manager::CORE_MANAGER.lock().await.stop_core().await
    };
    let persisted = desired::persist_owner_core_stopped(owner).await;
    let cleared = desired::clear_active_owner().await;
    // Automatic failure opens general traffic but retains the secondary AI hold.
    // Desired-state failures must not prevent the DNS/WFP release.
    wfp::release_applying_narrow_if_owed().await?;
    stopped?;
    persisted?;
    cleared?;
    Ok(())
}

/// Prepare already stopped Core and narrowed WFP to bootstrap Blocked before Install
/// spawns the executor. A `spawn` error means that process never existed. Non-strict
/// sessions release general traffic and keep the AI hold. Strict stays Blocked.
fn executor_spawn_failure_releases(strict: bool) -> bool {
    !strict
}

fn save_prepared_attempt(store: &mut Store, next: State) -> Result<()> {
    if let Some(a) = &store.state.attempt
        && a.receipt.phase == Phase::Committed
    {
        let plan = store.attempt_dir()?.join("replacement.json");
        let service_dir = crate::service_paths().install_dir();
        let roots = [a.install_root.as_path(), service_dir.as_path()];
        let mut scratch_remains = false;
        for member in read_plan(&plan, &a.receipt.attempt_id, &roots)? {
            for path in [&member.backup, &member.restore, &member.publish_scratch] {
                match std::fs::symlink_metadata(path) {
                    Ok(_) => scratch_remains = true,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error.into()),
                }
            }
        }
        // An already cleaned manual replacement may differ from this old
        // plan. Remaining backups need every-member proof before deletion.
        if scratch_remains {
            release_replaced_backups(&plan, &a.receipt.attempt_id, &roots)?;
        }
    }
    store.save(next)
}

pub(crate) async fn request(
    owner: &AuthenticatedOwner,
    request: UpdateRequest,
) -> Result<UpdateStatus> {
    // The answer reflects the store this request held; a refusal may have written it anyway.
    // A dropped (IPC timeout) or panicking request may have persisted a Prepare, so the guard
    // clears the cache unless the request returned.
    let mut refresh = StatusCacheRefresh(None);
    let result = transact(owner, request).await;
    refresh.0 = result.as_ref().ok().map(|status| {
        let pending = status.receipt.as_ref().is_some_and(|r| r.phase != Phase::Committed);
        let expires = status.receipt.as_ref().filter(|_| pending).map_or(u64::MAX, |r| r.expires_at_unix);
        (pending, expires)
    });
    result
}

struct StatusCacheRefresh(Option<(bool, u64)>);

impl Drop for StatusCacheRefresh {
    fn drop(&mut self) {
        *PENDING_FOR_STATUS.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = self.0;
    }
}

async fn transact(
    owner: &AuthenticatedOwner,
    request: UpdateRequest,
) -> Result<UpdateStatus> {
    let peer = app_image(owner.peer_pid.context("pipe did not identify App")?)?;
    let mut store = open_store()?;
    update_lease_gate(&request, &store.state, super::process::process_identity)?;
    let _repair =
        crate::acquire_service_repair_gate()?.context("repair/uninstall already running")?;
    // The owner's own Disconnect must release first: archiving an expired attempt under it would
    // turn the release into a no-op status that the App takes for done (#1293).
    let own_release = request.is_disconnect()
        && store.state.attempt.as_ref().is_some_and(|a| a.receipt.owner == owner.key);
    if !own_release {
        retire_inert(&mut store);
    }
    if let Some(a) = &store.state.attempt
        && store.pending()
    {
        ensure!(
            a.receipt.owner == owner.key,
            "update belongs to another owner"
        );
    }
    match request {
        UpdateRequest::Status => {}
        UpdateRequest::Check {
            manifest,
            signature,
        } => {
            let manifest = verify_manifest(manifest.as_bytes(), &signature)?;
            let mut result = status(&store)?;
            if store.pending() {
                // The App shows a Check refusal as its discovery error: name the repair (#1307).
                if let Some(attention) = result.needs_attention.take() {
                    anyhow::bail!("{attention}");
                }
                anyhow::bail!("a prior update needs reconciliation");
            }
            if manifest.release_sequence > installed_floor()?.max(store.state.consumed_sequence) {
                result.offer = Some(manifest);
            }
            return Ok(result);
        }
        UpdateRequest::Prepare {
            manifest,
            signature,
            package_path,
        } => {
            let manifest = verify_manifest(manifest.as_bytes(), &signature)?;
            // Admitted: the registered App image, no manual installer or repair, the pending
            // attempt's own owner and a signed manifest. The App invalidated its connecting
            // attempt before sending Prepare, so supersede that attempt's PrepareCoreStart
            // snapshot whatever is decided from here: a late request must not stop a successor
            // Core started after the takeover (H9-F3). A request refused above supersedes
            // nothing, or any local caller could fail another user's connect (TW-anthropic-4).
            wfp::note_attempt_superseded();
            if store.pending() {
                let a = store.attempt()?;
                ensure!(
                    a.initiating_image == peer && a.receipt.manifest_sha256 == manifest.sha256()?,
                    "different pending update"
                );
                return status(&store); // Lost ack is a query, never repeat preparation.
            }
            ensure!(
                manifest.release_sequence > installed_floor()?.max(store.state.consumed_sequence),
                "release replay/downgrade refused"
            );
            let root = install_root()?;
            let required = protection(owner).await?;
            owner_proxy_absent(owner)?;
            if let Some(active) = desired::load_active_owner().await? {
                ensure!(
                    active.owner_key == owner.key,
                    "active session belongs to another owner"
                );
            }
            let time = now()?;
            let generation = store
                .state
                .generation
                .checked_add(1)
                .context("generation overflow")?;
            let attempt_id = security::random_id()?;
            let receipt = Receipt {
                attempt_id,
                blocked_reason: None,
                created_at_unix: time,
                expires_at_unix: time + 172_800,
                initiating_generation: generation,
                installed_location_sha256: location_digest(&root),
                kind: "tonoUpdateReceipt".into(),
                manifest_sha256: manifest.sha256()?,
                owner: owner.key.clone(),
                phase: Phase::Preparing,
                protocol_version: 1,
                required_recovery: required,
                successor_generation: None,
                target_id: TargetId::WindowsX86_64,
                updated_at_unix: time,
            };
            let old_components = installed_components(&root)?;
            let mut next = store.state.clone();
            next.generation = generation;
            next.attempt = Some(Attempt {
                manifest,
                receipt,
                initiating_image: peer.clone(),
                successor_image: None,
                install_root: root.clone(),
                execution: Execution::Reserved,
                executor: None,
                old_components,
                disconnect: None,
                publication_clock: None,
            });
            save_prepared_attempt(&mut store, next)?; // Before staging, quiescence, or ownership changes.
            let dir = store.attempt_dir()?;
            windows_security::ensure_private_installer_directory(&dir)?;
            windows_security::ensure_private_installer_directory(&dir.join("payload"))?;
            let target = target(&store.attempt()?.manifest).clone();
            let source = PathBuf::from(package_path);
            let _source_pins = pin_path(&source, false)?;
            ensure!(
                source.canonicalize()?.starts_with(&owner.app_data_root),
                "download is outside the authenticated App data root"
            );
            copy_private(
                &source,
                &dir.join("package.exe"),
                target.artifact_size_bytes,
                &target.artifact_sha256,
            )?;
            let helper = root.join("resources/tono-service-install.exe");
            copy_private(
                &helper,
                &dir.join("executor.exe"),
                std::fs::metadata(&helper)?.len(),
                &file_digest(&helper)?,
            )?;
            store.execution(Execution::Extracting)?;
            drop(store);
            // Verified package code only unpacks private files. Its NSIS entry
            // authenticates this exact private package before any Section runs.
            let exit = tokio::process::Command::new(dir.join("package.exe"))
                .args(["/S", "/TONO-PRIVATE-UNPACK"])
                .status()
                .await?;
            ensure!(
                exit.success(),
                "private package extraction failed; evidence retained"
            );
            store = open_store()?;
            ensure!(
                components(
                    &dir.join("payload"),
                    &dir.join("payload/resources/tono-service.exe")
                )? == target.components,
                "package components do not match signed target"
            );
            ensure_payload_publishable(&dir.join("payload"), &root)?;
            store.execution(Execution::Staged)?;
            let strict = wfp::strict_kill_switch_enabled();
            let mut core_stop_attempted = false;
            let mut core_stopped = false;
            let prepared = async {
                let prior_core = super::runtime::read_core_runtime_record().await?;
                core_stop_attempted = true;
                manager::CORE_MANAGER.lock().await.stop_core().await?;
                core_stopped = true;
                if let Some(prior) = prior_core {
                    ensure!(
                        super::process::process_identity(prior.pid)?.as_ref() != Some(&prior.identity),
                        "stopped Core incarnation is still running"
                    );
                }
                desired::persist_owner_core_stopped(owner).await?;
                wfp::transition_after_stop(false).await?;
                let restored = dns::restore_protected().await?;
                ensure!(
                    !restored.enabled && restored.last_error.is_none(),
                    "strict DNS cleanup not observed"
                );
                owner_proxy_absent(owner)?;
                ensure!(
                    app_image(peer.pid)? == peer,
                    "initiating image changed during preparation"
                );
                let observed = protection(owner).await?;
                store.observe(
                    &owner.key,
                    &peer,
                    generation,
                    now()?,
                    Observation::PreparationVerified {
                        artifact_sha256: file_digest(&dir.join("package.exe"))?,
                        protection: observed,
                    },
                )?;
                Ok::<_, anyhow::Error>(())
            }
            .await;
            if let Err(error) = prepared {
                if prepare_failure_releases(strict, core_stop_attempted) {
                    // Failed Prepare must not strand a non-strict owner behind bootstrap WFP
                    // and dead DNS. Use Disconnect's recorded release; keep the attempt evidence.
                    let released =
                        release_failed_preparation(&mut store, owner, &peer, core_stopped).await;
                    if let Err(release_error) = released {
                        return Err(error.context(format!(
                            "Prepare failure cleanup also failed: {release_error:#}"
                        )));
                    }
                }
                return Err(error);
            }
        }
        UpdateRequest::Install { attempt_id } => {
            let a = store.live_attempt(now()?)?;
            ensure!(
                a.receipt.attempt_id == attempt_id && a.initiating_image == peer,
                "install peer/attempt mismatch"
            );
            // No second launch after an uncertain spawn/ack. Reconciliation owns it.
            if a.execution != Execution::Staged {
                return status(&store);
            }
            ensure!(
                a.receipt.phase == Phase::InstallationAuthorized,
                "preparation incomplete"
            );
            let dir = store.attempt_dir()?;
            // Do not persist Launching before the process exists. The App treats
            // Launching as "the executor is in flight" and would hide this error
            // while bootstrap WFP kept the machine offline.
            let child = match std::process::Command::new(dir.join("executor.exe"))
                .arg("--update-execute")
                .spawn()
            {
                Ok(child) => child,
                Err(error) => {
                    let error = anyhow::Error::from(error);
                    if executor_spawn_failure_releases(wfp::strict_kill_switch_enabled()) {
                        let released = async {
                            begin_update_release(&mut store, owner, &peer)?;
                            wfp::release_applying_narrow_if_owed().await?;
                            if let Err(clear_error) = desired::clear_active_owner().await {
                                tracing::warn!(
                                    "executor did not start; general traffic was released, \
                                     active owner was not cleared: {clear_error:#}"
                                );
                            }
                            Ok::<_, anyhow::Error>(())
                        }
                        .await;
                        if let Err(release_error) = released {
                            return Err(error.context(format!(
                                "executor did not start; selective release was refused \
                                 and the previous protection remains: {release_error:#}"
                            )));
                        }
                        return Err(error.context(
                            "executor did not start; general traffic was released \
                             and AI-service destinations stay blocked",
                        ));
                    }
                    return Err(error.context(
                        "executor did not start; explicit strict kill switch kept traffic Blocked",
                    ));
                }
            };
            store.execution(Execution::Launching)?;
            let executor = image(child.id())?;
            let mut next = store.state.clone();
            next.attempt.as_mut().unwrap().executor = Some(executor);
            store.save(next)?;
            // Child waits for the persisted identity while this lock is held.
        }
        release @ (UpdateRequest::Disconnect { .. } | UpdateRequest::DisconnectApplyingNarrow { .. }) => {
            if !store.pending() {
                return status(&store);
            }
            // Automatic failed-Prepare cleanup must never override an explicit strict hold.
            ensure!(
                !release.applies_narrow_on_disconnect() || !wfp::strict_kill_switch_enabled(),
                "automatic update cleanup cannot release explicit strict protection"
            );
            begin_update_release(&mut store, owner, &peer)?;
            if let Some(active) = desired::load_active_owner().await? {
                ensure!(
                    active.owner_key == owner.key,
                    "active Core belongs to another owner"
                );
            }
            owner_proxy_absent(owner)?;
            dns::ensure_restored().await?;
            let prior = super::runtime::read_core_runtime_record().await?;
            manager::CORE_MANAGER.lock().await.stop_core().await?;
            if let Some(prior) = prior {
                ensure!(
                    super::process::process_identity(prior.pid)?.as_ref() != Some(&prior.identity),
                    "Core survived explicit Disconnect"
                );
            }
            desired::persist_owner_core_stopped(owner).await?;
            desired::clear_active_owner().await?;
            tunnel_absent("Tono")?;
            wfp::release_for_update_disconnect(release.applies_narrow_on_disconnect()).await?;
            // WFP is gone from here on. Proving the release for the update
            // evidence and archiving the record are update bookkeeping: their
            // failure keeps the record pending but is not a release failure.
            // An Err would read as a refused release, and the App would show
            // a machine that is already open as Protected Offline.
            let proven = async {
                owner_proxy_absent(owner)?;
                let observed = protection(owner).await?;
                ensure!(
                    app_image(peer.pid)? == peer,
                    "Disconnect peer changed before readback"
                );
                Ok::<_, anyhow::Error>(observed)
            }
            .await;
            let settled = proven.and_then(|observed| {
                let at = now()?;
                retire_after_release(&mut store, &owner.key, &peer, at, observed, installed_components)
            });
            return released(&store, settled);
        }
        UpdateRequest::Adopt => {
            if !store.pending() {
                return status(&store);
            }
            let relaunched = store.adopt_successor(&peer)?;
            let a = store.live_attempt(now()?)?;
            ensure!(
                a.execution == Execution::Replaced,
                "replacement not proved by executor"
            );
            ensure!(
                peer != a.initiating_image && peer.path == a.initiating_image.path,
                "not a successor process"
            );
            ensure!(
                installed_components(&a.install_root)? == target(&a.manifest).components,
                "installed target mismatch"
            );
            if store.attempt()?.receipt.phase == Phase::InstallationAuthorized {
                let generation = store
                    .state
                    .generation
                    .checked_add(1)
                    .context("generation overflow")?;
                let actual = installed_components(&store.attempt()?.install_root)?;
                store.observe(
                    &owner.key,
                    &peer,
                    generation,
                    now()?,
                    Observation::InstalledIdentityVerified { components: actual },
                )?;
            }
            let mut adopted = status(&store)?;
            adopted.successor_relaunched = relaunched;
            return Ok(adopted);
        }
        UpdateRequest::Commit => {
            if !store.pending() {
                return status(&store);
            }
            store.authenticate_successor(&peer)?;
            let a = store.live_attempt(now()?)?;
            ensure!(
                a.successor_image.as_ref() == Some(&peer) && a.execution == Execution::Replaced,
                "successor not adopted"
            );
            let generation = a
                .receipt
                .successor_generation
                .context("missing successor generation")?;
            let version = a.manifest.app_version.clone();
            owner_proxy_absent(owner)?;
            let actual = installed_components(&a.install_root)?;
            let observed = protection(owner).await?;
            if a.receipt.phase == Phase::InstalledIdentityVerified {
                store.observe(
                    &owner.key,
                    &peer,
                    generation,
                    now()?,
                    Observation::RecoveryVerified {
                        components: actual,
                        protection: observed,
                    },
                )?;
            }
            // Fresh native observations at commit, not the App's connection flag.
            ensure!(
                app_image(peer.pid)? == peer,
                "successor changed before commit"
            );
            let actual = installed_components(&store.attempt()?.install_root)?;
            let observed = protection(owner).await?;
            store.observe(
                &owner.key,
                &peer,
                generation,
                now()?,
                Observation::CommitVerified {
                    components: actual,
                    protection: observed,
                },
            )?;
            // Executor/recovery task owns deleting backups, only after this write.
            // The committed target is now the installed version. A failed write does not undo
            // the commit: the executor's committed cleanup writes it again before the boot
            // task is retired.
            if let Err(error) = record_installed_version(&version) {
                tracing::warn!("update committed; installed version not recorded yet: {error:#}");
            }
        }
    }
    status(&store)
}

/// Read-only view of the executor's durable replacement plan
/// (`install_service::update_executor::Plan`): only what the Service and
/// recovery verify or remove.
#[derive(serde::Deserialize)]
struct PlanView {
    attempt_id: String,
    members: Vec<PlanMemberView>,
}

#[derive(serde::Deserialize)]
struct PlanMemberView {
    target: PathBuf,
    backup: PathBuf,
    restore: PathBuf,
    publish_scratch: PathBuf,
    old_digest: [u8; 32],
    new_digest: [u8; 32],
    /// First publication of a file that had no previous generation. The old
    /// side is absence, not a digest of bytes that were never installed.
    #[serde(default)]
    introduced: bool,
}

/// Which side of every durable plan member the installation must equal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanSide {
    Old,
    New,
}

fn read_plan(plan_path: &Path, attempt_id: &str, roots: &[&Path]) -> Result<Vec<PlanMemberView>> {
    let plan: PlanView = serde_json::from_slice(&std::fs::read(plan_path)?)?;
    ensure!(
        plan.attempt_id == attempt_id,
        "replacement plan belongs to a different attempt"
    );
    for m in &plan.members {
        ensure!(
            roots.iter().any(|root| m.target.starts_with(root))
                && m.target
                    .components()
                    .all(|c| !matches!(c, std::path::Component::ParentDir)),
            "replacement plan member is outside the installation"
        );
        for (scratch, suffix) in [
            (&m.backup, ".rollback"),
            (&m.restore, ".restore"),
            (&m.publish_scratch, ".publish"),
        ] {
            let mut bound = m.target.clone().into_os_string();
            bound.push(suffix);
            ensure!(
                *scratch == PathBuf::from(bound),
                "replacement scratch path is not bound to its member"
            );
        }
    }
    Ok(plan.members)
}

/// Every member of the durable plan (the whole payload tree plus
/// `core-sha256.txt`, not only the three native binaries) must hash to its
/// recorded old or new digest. Three-component identity alone cannot tell a
/// complete publication/rollback from one interrupted between members.
/// `Ok(false)` only when a member was read and differs; an unreadable plan or
/// member (sharing violation, AV lock) is `Err`, never evidence of either side.
pub fn plan_members_at(
    plan_path: &Path,
    attempt_id: &str,
    roots: &[&Path],
    side: PlanSide,
) -> Result<bool> {
    for m in read_plan(plan_path, attempt_id, roots)? {
        if m.introduced && side == PlanSide::Old {
            match std::fs::symlink_metadata(&m.target) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
                Ok(metadata) => {
                    ensure!(
                        metadata.file_type().is_file(),
                        "introduced plan member is not an ordinary file"
                    );
                    return Ok(false);
                }
            }
        }
        let expected = match side {
            PlanSide::Old => &m.old_digest,
            PlanSide::New => &m.new_digest,
        };
        let expected: String = expected.iter().map(|b| format!("{b:02x}")).collect();
        if file_digest(&m.target)? != expected {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Every plan member must already be the target bytes before any rollback
/// copy is removed. Idempotent: an absent copy is already released.
fn release_replaced_backups(plan_path: &Path, attempt_id: &str, roots: &[&Path]) -> Result<()> {
    ensure!(
        plan_members_at(plan_path, attempt_id, roots, PlanSide::New)?,
        "installed plan member is not the target; evidence cannot be released"
    );
    for m in read_plan(plan_path, attempt_id, roots)? {
        for scratch in [&m.backup, &m.restore, &m.publish_scratch] {
            match std::fs::symlink_metadata(scratch) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
                Ok(meta) => {
                    ensure!(
                        meta.file_type().is_file(),
                        "refusing to remove non-file rollback copy"
                    );
                    std::fs::remove_file(scratch)?;
                }
            }
        }
    }
    Ok(())
}

/// A full install (#1307) ended with the exhausted attempt's installed identity at its original
/// or its signed target: archive the attempt, keeping its evidence and the consumed high-water.
/// Every durable plan member must be on the same side as the three components, and the target
/// side also releases the retained rollback copies. `Ok(false)` when the attempt is not
/// repairable. Anything else, such as another release's bytes, errs and leaves it pending.
fn retire_repaired(
    store: &mut Store,
    installer: &Image,
    installed: impl Fn(&Path) -> Result<Components>,
) -> Result<bool> {
    if !store.repair_eligible()? {
        return Ok(false);
    }
    let (attempt_id, root, side) = {
        let a = store.attempt()?;
        let current = installed(&a.install_root)?;
        let side = if current == a.old_components {
            PlanSide::Old
        } else if current == target(&a.manifest).components {
            PlanSide::New
        } else {
            anyhow::bail!(
                "installed identity is neither the original nor the signed target of the \
                 failed update; evidence cannot be retired"
            )
        };
        (a.receipt.attempt_id.clone(), a.install_root.clone(), side)
    };
    let plan = store.attempt_dir()?.join("replacement.json");
    let service_dir = crate::service_paths().install_dir();
    let roots = [root.as_path(), service_dir.as_path()];
    let planned = plan.try_exists()?;
    if planned {
        ensure!(
            plan_members_at(&plan, &attempt_id, &roots, side)?,
            "installed plan members are not all at the same side as the installed identity; \
             evidence cannot be retired"
        );
    }
    store.retire_repaired(installer, || {
        if planned && side == PlanSide::New {
            release_replaced_backups(&plan, &attempt_id, &roots)
        } else {
            Ok(())
        }
    })?;
    Ok(true)
}

/// Update bookkeeping after an explicit Disconnect already released WFP:
/// record the verified release, then archive a record whose installed
/// identity proves it terminal.
fn retire_after_release(
    store: &mut Store,
    owner: &str,
    peer: &Image,
    now: u64,
    observed: Protection,
    installed: impl Fn(&Path) -> Result<Components>,
) -> Result<()> {
    store.verify_disconnect(owner, peer, now, observed)?;
    let a = store.attempt()?;
    let executor_gone = a
        .executor
        .as_ref()
        .is_none_or(|e| image(e.pid).ok().as_ref() != Some(e));
    if matches!(
        a.execution,
        Execution::Reserved | Execution::Extracting | Execution::Staged | Execution::Launching
    ) && executor_gone
    {
        ensure!(
            installed(&a.install_root)? == a.old_components,
            "original installed identity changed; evidence cannot be retired"
        );
        store.retire_unconsumed(owner, peer)?;
    } else if matches!(a.execution, Execution::RolledBack | Execution::Uncertain) {
        // A proven rollback reaches a terminal archive without
        // lowering the consumed high-water or rewriting the recorded
        // obligation; an unproven one stays pending below.
        ensure!(
            installed(&a.install_root)? == a.old_components,
            "rollback not proven complete; evidence cannot be retired"
        );
        // Without a durable plan no publication started; with one,
        // every member must be back at its original bytes.
        let plan = store.attempt_dir()?.join("replacement.json");
        if plan.try_exists()? {
            ensure!(
                plan_members_at(
                    &plan,
                    &a.receipt.attempt_id,
                    &[a.install_root.as_path(), crate::service_paths().install_dir().as_path()],
                    PlanSide::Old,
                )?,
                "rollback not proven complete for every plan member; evidence cannot be retired"
            );
        }
        store.retire_rolled_back(owner, peer)?;
    } else if a.execution == Execution::Replaced {
        // Installed and released: the publication is complete and the
        // owner explicitly released protection. Archive it without
        // turning release into commit; the Service removes the
        // retained rollback copies because no commit/executor will.
        ensure!(
            installed(&a.install_root)? == target(&a.manifest).components,
            "installed target not proven; evidence cannot be released"
        );
        // No commit will record the target version, and the archive ends the record that
        // carries it. Name it first; a failed write keeps the record pending.
        record_installed_version(&a.manifest.app_version)?;
        let plan = store.attempt_dir()?.join("replacement.json");
        let (attempt_id, root) = (a.receipt.attempt_id.clone(), a.install_root.clone());
        let service_dir = crate::service_paths().install_dir();
        store.retire_released_installation(owner, peer, || {
            release_replaced_backups(&plan, &attempt_id, &[root.as_path(), service_dir.as_path()])
        })?;
    }
    // Records whose replacement is still in flight (Consumed, a live
    // executor, or an unproven rollback) stay pending after release.
    // They cannot install, reconnect or commit by fabricating
    // recovery.
    Ok(())
}

/// The Disconnect response once network protection is released. A
/// bookkeeping failure travels as `needs_attention` beside the still-pending
/// record, never as an Err: an Err means no protection release completed.
fn released(store: &Store, settled: Result<()>) -> Result<UpdateStatus> {
    let mut result = status(store)?;
    if let Err(error) = settled {
        tracing::warn!("update Disconnect released protection; record stays pending: {error:#}");
        result.needs_attention = Some(format!("{error:#}"));
    }
    Ok(result)
}

fn status(store: &Store) -> Result<UpdateStatus> {
    Ok(UpdateStatus {
        receipt: store.state.attempt.as_ref().map(|a| a.receipt.clone()),
        execution: store
            .state
            .attempt
            .as_ref()
            .map(|a| format!("{:?}", a.execution))
            .unwrap_or_else(|| "none".into()),
        offer: None,
        // An exhausted recovery is no longer relaunched (#1292); the App must ask for repair.
        needs_attention: store.recovery_exhausted().unwrap_or(false).then(|| {
            format!(
                "automatic update recovery failed {MAX_RECOVERY_RUNS} times and stopped; \
                 the installation needs manual repair: run the Tono installer again (the same \
                 release as the failed update, or the previous one) to repair it"
            )
        }),
        successor_relaunched: false,
    })
}

/// The scheduled task is a repair resource, so even its first registration is
/// behind durable consumption. Startup uses this same boundary after reopen.
pub fn register_consumed_recovery(store: &Store) -> Result<()> {
    register_recovery_with(store, |dir| {
        let result = recovery_task_registration(&security::system_directory()?, dir).output()?;
        ensure!(
            result.status.success(),
            "could not register independent SYSTEM recovery executor"
        );
        Ok(())
    })
}

/// `schtasks.exe` comes from the OS-reported system directory, not a fixed
/// `C:\Windows`, so a Windows installed on another volume can still register
/// the recovery of a consumed attempt.
fn recovery_task_registration(system_directory: &Path, dir: &Path) -> std::process::Command {
    let command = format!(
        "\"{}\" --update-recover",
        dir.join("executor.exe").display()
    );
    let mut registration = std::process::Command::new(schtasks_path(system_directory));
    registration.args([
        "/Create",
        "/TN",
        "Tono Update Recovery v1",
        "/SC",
        "ONSTART",
        "/RU",
        "SYSTEM",
        "/RL",
        "HIGHEST",
        "/TR",
        &command,
        "/F",
    ]);
    registration
}

fn schtasks_path(system_directory: &Path) -> PathBuf {
    system_directory.join("schtasks.exe")
}

fn register_recovery_with(store: &Store, register: impl FnOnce(&Path) -> Result<()>) -> Result<()> {
    store.consumed_attempt()?;
    register(&store.attempt_dir()?)
}

/// First execution only: after consumption, before any live mutation. The ONSTART task is the
/// safety net for a publication the Service may not survive, so an attempt that cannot register
/// it (Task Scheduler stopped or disabled, task creation refused) must not publish. It must not
/// stay Consumed either, with no process left to finish it (#484). Nothing has been replaced
/// yet, so it ends RolledBack once the installed identity is proven to be the retained original.
/// The consumed high-water is untouched and nothing is re-granted.
pub fn register_recovery_before_publication(
    store: &mut Store,
    installed: impl FnOnce() -> Result<Components>,
) -> Result<()> {
    register_or_roll_back_unpublished(store, installed, register_consumed_recovery)
}

fn register_or_roll_back_unpublished(
    store: &mut Store,
    installed: impl FnOnce() -> Result<Components>,
    register: impl FnOnce(&Store) -> Result<()>,
) -> Result<()> {
    let Err(error) = register(&*store) else {
        return Ok(());
    };
    ensure!(
        store.consumed_attempt()?.execution == Execution::Consumed
            && installed()? == store.attempt()?.old_components,
        "recovery task unavailable and the unpublished attempt is not intact: {error:#}"
    );
    store.execution(Execution::RolledBack)?;
    Err(error.context(
        "independent recovery task unavailable; the consumed update ended RolledBack before any replacement",
    ))
}

/// Called by NSIS before live or repair writes. Only the verified package in
/// this attempt's private directory can use extraction mode; no live permission.
pub fn unpack_gate(package: &Path) -> Result<()> {
    let store = open_store()?;
    let a = store.live_attempt(now()?)?;
    ensure!(
        a.execution == Execution::Extracting && a.receipt.phase == Phase::Preparing,
        "not extracting"
    );
    let package = package.canonicalize()?;
    ensure!(
        package == store.attempt_dir()?.join("package.exe").canonicalize()?,
        "different NSIS package"
    );
    let parent = parent_image()?;
    ensure!(
        parent.path == package && parent.sha256 == target(&a.manifest).artifact_sha256,
        "gate caller is not the private verified NSIS process"
    );
    ensure!(
        file_digest(&package)? == target(&a.manifest).artifact_sha256,
        "NSIS package changed"
    );
    Ok(())
}

/// The ONSTART task [`register_consumed_recovery`] creates.
pub const RECOVERY_TASK_NAME: &str = "Tono Update Recovery v1";

/// `schtasks.exe` from the OS-reported system directory. Registration and
/// retirement share this path: a Windows install on another volume can create
/// the ONSTART task, and the same volume must be able to delete it.
fn recovery_task_command(system_directory: &Path, args: &[&str]) -> std::process::Command {
    let mut command = std::process::Command::new(system_directory.join("schtasks.exe"));
    command.args(args);
    command
}

/// Remove the SYSTEM boot task. The executor retires it once the committed
/// cleanup ran, as macOS retires its launchd job at commit; a final uninstall
/// retires it after WFP removal is proven. A task that is already gone is not
/// an error. Same scheduler binary as [`recovery_task_registration`].
pub fn retire_recovery_task() -> Result<()> {
    let system = security::system_directory()?;
    let deleted = recovery_task_command(
        &system,
        &["/Delete", "/TN", RECOVERY_TASK_NAME, "/F"],
    )
    .output()?;
    if deleted.status.success() {
        return Ok(());
    }
    let present =
        recovery_task_command(&system, &["/Query", "/TN", RECOVERY_TASK_NAME]).output()?;
    ensure!(
        !present.status.success(),
        "could not retire the update recovery task"
    );
    Ok(())
}

/// Manual installation/repair has no protected transaction bridge. A missing,
/// corrupt or armed marker cannot be converted to permission by an installer.
pub fn maintenance_allowed() -> Result<()> {
    let store = open_store()?;
    // Only an exhausted recovery, and only under the lease `begin_manual` granted this
    // installer, may pass (#1307). Without a lease every pending record still refuses.
    ensure!(
        !store.pending()
            || (store.state.manual_installer.is_some() && store.repair_eligible()?),
        "update evidence pending; manual replacement/uninstall refused"
    );
    if let Some(installer) = &store.state.manual_installer {
        ensure!(
            parent_image()? == *installer,
            "a different manual installer owns the machine"
        );
    }
    Ok(())
}

/// Left beside the installed binaries while a repairing full install is unfinished. The installer
/// script keeps the failed update's rollback copies while it exists; [`finish_manual`] removes it.
pub const REPAIR_EVIDENCE_MARKER: &str = ".update-repair-evidence";

fn clear_repair_marker(root: &Path) {
    match std::fs::remove_file(root.join(REPAIR_EVIDENCE_MARKER)) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => tracing::warn!("could not remove the update repair marker: {error:#}"),
    }
}

/// Whether this installer holds the manual lease beside an exhausted update attempt (#1307): the
/// gate grants that lease only for such a record. The full install then keeps its own scratch
/// names, so the failed update's recovery files stay untouched. A lock-free read; a different or
/// absent holder, or no pending Consumed/Uncertain attempt, is `false`.
pub fn repair_lease_held() -> Result<bool> {
    Ok(repair_lease_in(&read_store_state()?, &parent_image()?))
}

fn repair_lease_in(state: &State, installer: &Image) -> bool {
    state.manual_installer.as_ref() == Some(installer)
        && state.pending()
        && state
            .attempt
            .as_ref()
            .is_some_and(|a| matches!(a.execution, Execution::Consumed | Execution::Uncertain))
}

pub async fn manual_gate() -> Result<()> {
    maintenance_allowed()?;
    ensure!(
        !wfp::residual_filters_present().await?,
        "Disconnect before manual installation"
    );
    let paths = crate::service_paths();
    if let Ok(bytes) = std::fs::read(paths.active_owner_path()) {
        let active: crate::ActiveOwnerState = serde_json::from_slice(&bytes)?;
        ensure!(
            !desired::load_owner_desired_state(&active.owner_key)
                .await?
                .core_should_be_running,
            "Disconnect before manual installation"
        );
    } else {
        ensure!(
            !paths.active_owner_path().try_exists()?,
            "active owner is unreadable"
        );
    }
    let restored = dns::restore_protected().await?;
    ensure!(
        !restored.enabled && restored.last_error.is_none(),
        "manual install DNS cleanup is unproven"
    );
    manual_core_absent().await?;
    Ok(())
}

/// `Ok(Some(note))` when the only interfaces named `Tono` are ones Windows reports as not
/// present; the gate ignores those and says so in its log.
async fn manual_core_absent() -> Result<Option<String>> {
    let core = || GateRefusal(GateReason::CoreRunning);
    if let Some(record) = super::runtime::read_core_runtime_record()
        .await
        .context(core())?
    {
        let live = super::process::process_identity(record.pid);
        match recorded_core_state(&record.identity, live, || {
            security::process_image_name(record.pid)
        }) {
            RecordedCore::Gone => {
                // A stale record only misleads a later check once its pid is reused. With no
                // Service left to write a new one it belongs to nobody, so it goes.
                if !barrier_service_present().unwrap_or(true) {
                    super::runtime::remove_core_runtime_record().await;
                }
            }
            RecordedCore::Running => {
                return Err(refusal(
                    GateReason::CoreRunning,
                    format!(
                        "Disconnect before manual installation: Core is still running (pid {})",
                        record.pid
                    ),
                ));
            }
            RecordedCore::Unverifiable(error) => {
                return Err(error
                    .context(format!(
                        "the recorded Tono Core (pid {}) could not be shown stopped",
                        record.pid
                    ))
                    .context(core()));
            }
        }
    }
    // An enumeration failure is not absence; it stays an unexpected refusal with its own text.
    // Only a row Windows reports as present refuses (WIN-GATE-GHOST-TUN).
    let (present, not_present) = security::tunnel_rows("Tono")?;
    let list = |rows: Vec<security::TunnelRow>| {
        rows.iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("; ")
    };
    if !present.is_empty() {
        return Err(refusal(
            GateReason::TonoAdapterPresent,
            format!(
                "a network interface named \"Tono\" is reported as present: {}",
                list(present)
            ),
        ));
    }
    Ok((!not_present.is_empty()).then(|| {
        format!(
            "ignored a network interface named \"Tono\" that Windows reports as not present: {}",
            list(not_present)
        )
    }))
}

/// What a leftover core runtime record says about the Core it names.
enum RecordedCore {
    /// That incarnation is gone: the pid exited or now belongs to another program.
    Gone,
    Running,
    /// The pid is alive but could not be inspected, and nothing shows it is another program.
    Unverifiable(anyhow::Error),
}

/// A record names one Core incarnation, which runs only if its pid still carries that identity.
/// When the pid cannot be inspected (`Registry`, `MemCompression`, a protected process after a
/// reboot reused it), the image name Windows lists for it still tells another program from the
/// Core; the same name, or none, stays unproven.
fn recorded_core_state(
    recorded: &super::process::ProcessIdentity,
    live: Result<Option<super::process::ProcessIdentity>>,
    image_name: impl FnOnce() -> Option<String>,
) -> RecordedCore {
    match live {
        Ok(Some(identity)) if identity == *recorded => RecordedCore::Running,
        Ok(_) => RecordedCore::Gone,
        Err(error) => {
            let recorded_name = Path::new(&recorded.executable)
                .file_name()
                .and_then(|name| name.to_str());
            match (image_name(), recorded_name) {
                (Some(live_name), Some(recorded_name))
                    if !live_name.eq_ignore_ascii_case(recorded_name) =>
                {
                    RecordedCore::Gone
                }
                _ => RecordedCore::Unverifiable(error),
            }
        }
    }
}

/// The manual gate refused only because Tono protection is still active: no
/// update is pending and no other installer holds the lease. NSIS turns this
/// into its own exit code so the customer is told to Disconnect instead of
/// seeing the installer exit silently. It is never permission to proceed.
#[derive(Debug)]
pub struct ProtectionActive;

impl std::fmt::Display for ProtectionActive {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Disconnect before manual installation")
    }
}

impl std::error::Error for ProtectionActive {}

/// Exit code of `--manual-update-gate` for [`ProtectionActive`]; kept in sync with installer.nsi.
pub const MANUAL_GATE_PROTECTION_ACTIVE_EXIT: i32 = 77;

/// The manual gate refused because Tono filters remain but no Tono Service is left to own them
/// (older uninstaller, quarantined or force-removed binaries). Neither Disconnect nor the Restore
/// Network shortcut exists then; only the installer's own proven-removal ladder can clear them.
/// NSIS offers that after the user confirms. It is never permission by itself.
#[derive(Debug)]
pub struct OrphanedProtection;

impl std::fmt::Display for OrphanedProtection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Tono network block remains without a Tono Service to release it")
    }
}

impl std::error::Error for OrphanedProtection {}

/// Exit code of `--manual-update-gate` for [`OrphanedProtection`]; kept in sync with installer.nsi.
pub const MANUAL_GATE_ORPHANED_PROTECTION_EXIT: i32 = 78;

/// Residual Tono filters always refuse the manual gate; who can still own them decides how. A
/// registered Service re-arms them on start, so the user must Disconnect ([`ProtectionActive`]).
/// With none left, the refusal says so ([`OrphanedProtection`]) instead of a dead end.
fn residual_filter_refusal(
    residual_filters: bool,
    service_present: impl FnOnce() -> Result<bool>,
) -> Result<()> {
    if !residual_filters {
        return Ok(());
    }
    // An unreadable SCM keeps the Disconnect answer; only a proven absence is an orphan.
    if service_present().unwrap_or(true) {
        Err(ProtectionActive.into())
    } else {
        Err(OrphanedProtection.into())
    }
}

/// A runnable desired owner state refuses the manual gate; [`begin_manual`] reads it only after
/// [`residual_filter_refusal`] found no Tono filter. A registered Service would restore the Core
/// on start, so the user must Disconnect ([`ProtectionActive`]). With no Service left either, it
/// is a stale owner nobody can Disconnect, such as after a confirmed orphan clear whose
/// [`retire_orphaned_owner`] failed once the filters were removed. The refusal re-offers that
/// confirmed recovery ([`OrphanedProtection`]), which retires the owner only after proving again
/// that no Service and no filter is left.
fn runnable_owner_refusal(
    core_should_be_running: bool,
    service_present: impl FnOnce() -> Result<bool>,
) -> Result<()> {
    if !core_should_be_running {
        return Ok(());
    }
    // As for residual filters, an unreadable SCM keeps the Disconnect answer.
    if service_present().unwrap_or(true) {
        Err(ProtectionActive.into())
    } else {
        Err(OrphanedProtection.into())
    }
}

/// Whether a Tono Service that can re-arm the barrier is installed: an SCM registration whose
/// binary is still on disk. A stopped Service counts. Anything unreadable counts as present.
fn barrier_service_present() -> Result<bool> {
    use platform_lib::{
        service::ServiceAccess,
        service_manager::{ServiceManager, ServiceManagerAccess},
    };
    const ERROR_SERVICE_DOES_NOT_EXIST: i32 = 1060;
    let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)?;
    match manager.open_service(crate::WINDOWS_SERVICE_NAME, ServiceAccess::QUERY_STATUS) {
        Ok(_) => Ok(crate::service_paths()
            .install_dir()
            .join("tono-service.exe")
            .try_exists()
            .unwrap_or(true)),
        Err(platform_lib::Error::Winapi(error))
            if error.raw_os_error() == Some(ERROR_SERVICE_DOES_NOT_EXIST) =>
        {
            Ok(false)
        }
        Err(error) => Err(error.into()),
    }
}

/// The installer (or uninstaller) that started this gate; the lease binds its incarnation.
fn gate_installer() -> Result<Image> {
    parent_image()
        .context("the setup program that started this gate could not be identified or read")
        .context(GateRefusal(GateReason::InstallerUnverifiable))
}

/// The repair lock every lifecycle writer takes: the Service, repair, install and uninstall.
fn gate_repair_lock() -> Result<crate::ServiceRepairGate> {
    crate::acquire_service_repair_gate()
        .context(GateRefusal(GateReason::StateDirUnusable))?
        .context(
            "another lifecycle writer is active: another Tono installer, uninstaller or repair, \
             or the Service, holds ProgramData\\Tono\\bin\\.repair.lock",
        )
        .context(GateRefusal(GateReason::LifecycleWriterActive))
}

/// The update store as a gate reads it: an unusable state directory, a store another Tono
/// process holds, and damaged evidence are three different answers for the customer.
fn gate_store() -> Result<Store> {
    let (root, _pins) = store_root().context(GateRefusal(GateReason::StateDirUnusable))?;
    Store::open(&root).map_err(|error| {
        let reason = if error.is::<StoreBusy>() {
            GateReason::LifecycleWriterActive
        } else {
            GateReason::UpdateEvidenceUnreadable
        };
        error.context(GateRefusal(reason))
    })
}

/// [`refuse_pending`] for the install chain only: an exhausted recovery that no live process owns
/// is repaired by the full install itself (#1307, [`retire_repaired`]). Uninstall keeps
/// [`refuse_pending`].
fn refuse_pending_unless_repairable(store: &Store) -> Result<()> {
    if store.repair_eligible().unwrap_or(false) {
        return Ok(());
    }
    refuse_pending(store)
}

/// The install gate runs the helper from the installer's private plugins directory; the
/// uninstaller runs the installed copy under the install root. Both call `--manual-update-gate`,
/// and only the install may repair an exhausted record (#1307). Anything unknown is treated as
/// the uninstaller, which keeps refusing.
fn gate_is_install_copy() -> bool {
    // `current_exe()` keeps the launch path (`C:\Program Files\...`) while `install_root()` is
    // canonical (`\\?\C:\...`): both are canonicalized here, and a failure keeps the strict side.
    let exe = std::env::current_exe().and_then(|exe| exe.canonicalize());
    match (exe, install_root().and_then(|root| Ok(root.canonicalize()?))) {
        (Ok(exe), Ok(root)) => !runs_from_install_root(&exe, &root),
        _ => false,
    }
}

fn runs_from_install_root(exe: &Path, root: &Path) -> bool {
    let lower = |path: &Path| {
        let text = path.to_string_lossy().replace('/', "\\").to_ascii_lowercase();
        text.strip_prefix(r"\\?\").map(str::to_owned).unwrap_or(text)
    };
    let root = lower(root);
    let root = root.trim_end_matches('\\');
    lower(exe).starts_with(&format!("{root}\\"))
}

fn refuse_pending(store: &Store) -> Result<()> {
    match store.state.attempt.as_ref() {
        Some(a) if store.pending() => Err(refusal(
            GateReason::UpdatePending,
            format!(
                "update evidence pending: attempt {} is at {:?}/{:?} and has not committed",
                a.receipt.attempt_id, a.receipt.phase, a.execution
            ),
        )),
        _ => Ok(()),
    }
}

/// Only a proven exited or PID-replaced holder is stale; an unreadable holder still owns the lease.
fn refuse_live_lease(
    store: &Store,
    installer: &Image,
    live: impl FnOnce(u32) -> Result<Option<u64>>,
) -> Result<()> {
    match &store.state.manual_installer {
        Some(previous) if previous != installer => {
            let observed = live(previous.pid)
                .with_context(|| {
                    format!(
                        "could not verify whether manual installer pid {} still holds its lease; \
                         close the previous installer or restore process access, then retry",
                        previous.pid
                    )
                })
                .context(GateRefusal(GateReason::InstallerLeaseHeld))?;
            if observed != Some(previous.started_at) {
                return Ok(());
            }
            let name = previous.path.file_name().map_or_else(
                || previous.path.display().to_string(),
                |name| name.to_string_lossy().into_owned(),
            );
            Err(refusal(
                GateReason::InstallerLeaseHeld,
                format!(
                    "another manual installer is active: {name} (pid {}) still holds the \
                     installer lease",
                    previous.pid
                ),
            ))
        }
        _ => Ok(()),
    }
}

/// NSIS calls this before *any* live or repair-resource mutation. The durable
/// lease fences Service connect/restart even after the short-lived gate exits.
/// Every refusal names its cause ([`GateRefusal`]) for the installer's dialog. The lease is
/// written only after every check passed; the returned note is for the install-gate log.
pub async fn begin_manual() -> Result<Option<String>> {
    let installer = gate_installer()?;
    let _repair = gate_repair_lock()?;
    let mut store = gate_store()?;
    if gate_is_install_copy() {
        refuse_pending_unless_repairable(&store)?;
    } else {
        refuse_pending(&store)?;
    }
    refuse_live_lease(&store, &installer, super::process::process_started_at)?;
    drop(store);
    // No stale manual lease may turn armed/unknown protection into permission.
    residual_filter_refusal(
        wfp::residual_filters_present()
            .await
            .context(GateRefusal(GateReason::WfpUnreadable))?,
        barrier_service_present,
    )?;
    let paths = crate::service_paths();
    let owner = || GateRefusal(GateReason::OwnerStateUnreadable);
    if paths.active_owner_path().try_exists().context(owner())? {
        let active: crate::ActiveOwnerState = std::fs::read(paths.active_owner_path())
            .map_err(anyhow::Error::from)
            .and_then(|bytes| Ok(serde_json::from_slice::<crate::ActiveOwnerState>(&bytes)?))
            .with_context(|| format!("active owner record {:?}", paths.active_owner_path()))
            .context(owner())?;
        let wanted = desired::load_owner_desired_state(&active.owner_key)
            .await
            .context(owner())?;
        runnable_owner_refusal(wanted.core_should_be_running, barrier_service_present)?;
    }
    let restored = dns::restore_protected()
        .await
        .context(GateRefusal(GateReason::DnsRestoreUnproven))?;
    if restored.enabled || restored.last_error.is_some() {
        return Err(refusal(
            GateReason::DnsRestoreUnproven,
            format!(
                "DNS restoration is unproven: {}",
                restored
                    .last_error
                    .as_deref()
                    .unwrap_or("protected DNS is still enabled")
            ),
        ));
    }
    let note = manual_core_absent().await?;
    store = gate_store()?;
    let mut next = store.state.clone();
    next.manual_installer = Some(installer);
    store
        .save(next)
        .context(GateRefusal(GateReason::StateDirUnusable))?;
    Ok(note)
}

/// Uninstall only, after the user confirmed releasing active protection. The
/// uninstaller's own ladder (`RemoveVergeService`) releases protection and
/// deletes nothing unless WFP removal is proven, so this takes the same
/// update/installer lease as [`begin_manual`] without requiring Disconnect.
pub fn begin_manual_uninstall() -> Result<()> {
    let installer = gate_installer()?;
    let _repair = gate_repair_lock()?;
    let mut store = gate_store()?;
    begin_manual_uninstall_at(&mut store, installer, super::process::process_started_at)
}

fn begin_manual_uninstall_at(
    store: &mut Store,
    installer: Image,
    live: impl FnOnce(u32) -> Result<Option<u64>>,
) -> Result<()> {
    refuse_pending(store)?;
    refuse_live_lease(store, &installer, live)?;
    let mut next = store.state.clone();
    next.manual_installer = Some(installer);
    store
        .save(next)
        .context(GateRefusal(GateReason::StateDirUnusable))
}

/// Install only, after the user confirmed clearing an orphaned barrier ([`OrphanedProtection`]).
/// Re-checks that no Service appeared, then takes the same lease as [`begin_manual_uninstall`].
/// The install's own `RemoveVergeService` ladder then removes the filters, and the install stops
/// there unless that removal is proven.
pub fn begin_manual_orphan() -> Result<()> {
    if barrier_service_present()? {
        // A Service appeared since the user confirmed: Disconnect is the answer again (77).
        return Err(anyhow::Error::new(ProtectionActive)
            .context("a Tono Service still owns the network barrier"));
    }
    begin_manual_uninstall()
}

/// Install only, after a confirmed orphan clear ([`begin_manual_orphan`]) and once the install's
/// own `RemoveVergeService` removed the filters. The owner that was connected when its Service
/// went away still has a desired "core should run" state, and [`manual_gate`] refuses the fresh
/// Service on it with Disconnect advice nobody can follow. It is retired only while this
/// installer holds the lease, no Service exists and no Tono filter is left; never before.
pub async fn retire_orphaned_owner() -> Result<()> {
    let installer = parent_image()?;
    let _repair =
        crate::acquire_service_repair_gate()?.context("another lifecycle writer is active")?;
    let store = open_store()?;
    ensure!(!store.pending(), "update evidence pending");
    ensure!(
        store.state.manual_installer.as_ref() == Some(&installer),
        "this installer does not hold the manual installer lease"
    );
    drop(store);
    ensure!(
        !barrier_service_present()?,
        "a Tono Service still owns the network barrier"
    );
    ensure!(
        !wfp::residual_filters_present().await?,
        "Tono network filters remain; the previous connection state was kept"
    );
    desired::retire_legacy_active_owner().await
}

const RECOVERY_TASK_RETIRE_TRIES: u32 = 4;

/// The archive ends the record the boot task recovers, and nothing retries a failed delete
/// afterwards (the task would then fail at every boot): so a transient Task Scheduler refusal is
/// tried again a few times before giving up (#1307).
fn retire_recovery_task_retrying(
    mut retire: impl FnMut() -> Result<()>,
    pause: impl Fn(std::time::Duration),
) -> Result<()> {
    let mut result = retire();
    for _ in 1..RECOVERY_TASK_RETIRE_TRIES {
        if result.is_ok() {
            break;
        }
        pause(std::time::Duration::from_millis(500));
        result = retire();
    }
    result
}

pub fn finish_manual() -> Result<()> {
    let mut store = open_store()?;
    let installer = parent_image()?;
    ensure!(
        store.state.manual_installer.as_ref() == Some(&installer),
        "manual installer mismatch"
    );
    let marker_root = store.state.attempt.as_ref().map(|a| a.install_root.clone());
    // A full install that left the exhausted attempt's original or target identity ends it
    // (#1307). It is repair, not part of the lease hand-back: an unproven install leaves the
    // record pending and still hands the lease back, or the installer would exit 76.
    match retire_repaired(&mut store, &installer, installed_components) {
        Ok(true) => {
            tracing::warn!("a full install repaired the exhausted update attempt; it is archived");
            if let Err(error) =
                retire_recovery_task_retrying(retire_recovery_task, std::thread::sleep)
            {
                tracing::warn!("update recovery task was not retired after the repair: {error:#}");
            }
        }
        Ok(false) => {}
        Err(error) => {
            tracing::warn!("the exhausted update attempt stays pending after the install: {error:#}");
            // A failed archive poisons this store; reopen it for the hand-back. The old handle
            // must go first: it holds `transaction.lock`, and a second open would be refused as
            // busy (the #1297 deadlock, exit 76).
            drop(store);
            store = open_store()?;
        }
    }
    // The install is over, proven or not: from here the evidence is judged by the record alone.
    if let Some(root) = marker_root {
        clear_repair_marker(&root);
    }
    let mut next = store.state.clone();
    next.manual_installer = None;
    store.save(next)
}

/// Startup must not retire protection or restore desired Core while update
/// evidence exists. ONSTART recovery can repair binaries even if Service will
/// not load. A live Service also wakes that same independent executor.
pub fn reconcile_before_desired() -> Result<bool> {
    // After a Restore internet only an admitted Connect brings a Core back (PROPOSAL §10 v5).
    if super::release::replay_held() {
        tracing::warn!("the network was restored and no Connect admitted since; no Core replay");
        return Ok(true);
    }
    let mut store = open_store()?;
    if store.state.manual_installer.is_some() {
        return Ok(true);
    }
    if !store.pending() {
        return Ok(false);
    }
    // A Launching attempt whose recorded executor incarnation is gone can
    // never be consumed (consumption only accepts that exact incarnation)
    // and the durable high-water proves none was. Return it to Staged: the
    // same initiating App may launch again, and a Disconnect can retire it.
    // This is not a second execution grant — nothing was executed.
    if dead_launching_attempt(&store.state, super::process::process_started_at) {
        let mut next = store.state.clone();
        let attempt = next.attempt.as_mut().context("attempt checked above")?;
        attempt.execution = Execution::Staged;
        attempt.executor = None;
        store.save(next)?;
        return Ok(true);
    }
    let a = store.attempt()?;
    // A Restore internet quarantined the update executor (PROPOSAL §10 v5). It stays down,
    // task and direct launch alike, until a Connect is admitted; the pending attempt still
    // holds desired-state replay, as any pending update does.
    if super::release::executor_quarantined() {
        tracing::warn!("update recovery is quarantined by a network restore until the next Connect");
        return Ok(true);
    }
    if store.independent_recovery_pending()? {
        // Recovery itself does not run through the task; the task only covers a Service that
        // cannot load. A failed registration must not keep the recovery executor from running
        // and leave the attempt Consumed (#484).
        if let Err(error) = register_consumed_recovery(&store) {
            tracing::warn!(
                "update recovery task could not be registered; recovering without it: {error:#}"
            );
        }
        if a.executor
            .as_ref()
            .is_none_or(|e| image(e.pid).ok().as_ref() != Some(e))
        {
            let child = std::process::Command::new(store.attempt_dir()?.join("executor.exe"))
                .arg("--update-recover")
                .spawn()?;
            *SPAWNED_RECOVERY
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(child);
        }
    } else if store.recovery_exhausted()? {
        // Each counted run already left the network released with the AI hold (or strict).
        tracing::warn!(
            "update recovery failed {MAX_RECOVERY_RUNS} times; not relaunching it (manual repair required)"
        );
    }
    Ok(true)
}

/// Decision 031 for the unverified barrier restored at Service start (#1292): pending update
/// evidence makes ordinary startup retirement skip it, so it must be released once no live
/// process still owns the update. Read without the lock or a write: another holder's lock is not
/// evidence of failure, and evidence that cannot be read owes the release.
pub fn startup_barrier_release_owed() -> bool {
    !spawned_recovery_running()
        && startup_barrier_release_owed_by(
            read_store_state(),
            super::process::process_started_at,
            recovery_exhausted_unlocked,
        )
}

/// Cross-process fence for the update-held release (#1292): every update writer takes the
/// store's lock, so the Service holds it from the final re-check until WFP removal commits.
/// Another holder is a live owner, and so is a re-check that no longer owes the release: this
/// attempt aborts and the next watchdog tick asks again. So does any other lock failure: no
/// teardown runs without the fence.
pub fn startup_release_fence() -> Result<Option<std::fs::File>> {
    let root = crate::service_paths()
        .persistent_state_dir()
        .join("updates-v1");
    release_fence_at(&root, startup_barrier_release_owed)
}

fn release_fence_at(root: &Path, owed: impl FnOnce() -> bool) -> Result<Option<std::fs::File>> {
    let lock = Store::lock_only(root).context("update release fence")?;
    ensure!(owed(), "the update-held barrier release is no longer owed");
    Ok(Some(lock))
}

/// Conclusive death of a recorded incarnation: no live process has its PID, or the PID now
/// names a process created at another time. A probe that cannot tell counts as alive.
fn incarnation_dead(recorded: &Image, started_at: Result<Option<u64>>) -> bool {
    match started_at {
        Ok(None) => true,
        Ok(Some(started_at)) => started_at != recorded.started_at,
        Err(_) => false,
    }
}

/// A Launching attempt whose recorded executor incarnation is conclusively gone and whose
/// high-water proves nothing was consumed.
fn dead_launching_attempt(state: &State, probe: impl Fn(u32) -> Result<Option<u64>>) -> bool {
    state.attempt.as_ref().is_some_and(|a| {
        a.execution == Execution::Launching
            && state.consumed_sequence < a.manifest.release_sequence
            && a.executor
                .as_ref()
                .is_none_or(|e| incarnation_dead(e, probe(e.pid)))
    })
}

/// The recovery executor startup spawned last. Until it registers as `attempt.executor` the
/// record still names the previous, dead executor, so while it runs it owns the update (#1292).
static SPAWNED_RECOVERY: std::sync::Mutex<Option<std::process::Child>> =
    std::sync::Mutex::new(None);

fn spawned_recovery_running() -> bool {
    let mut child = SPAWNED_RECOVERY
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    match child.as_mut().map(std::process::Child::try_wait) {
        None => false,
        Some(Ok(Some(_))) => {
            *child = None;
            false
        }
        // Running, or a wait that cannot tell: not proof that the owner is gone.
        Some(Ok(None) | Err(_)) => true,
    }
}

fn startup_barrier_release_owed_by(
    state: Result<State>,
    probe: impl Fn(u32) -> Result<Option<u64>>,
    exhausted: impl Fn(&Attempt) -> bool,
) -> bool {
    let Ok(state) = state else {
        return true;
    };
    let Some(a) = state.attempt.as_ref().filter(|_| state.pending()) else {
        return false;
    };
    // Only conclusive death frees the update; a probe that cannot tell keeps the barrier and
    // the next watchdog tick asks again.
    let gone = |image: Option<&Image>| image.is_none_or(|e| incarnation_dead(e, probe(e.pid)));
    let dead = gone(a.executor.as_ref());
    match a.execution {
        // A settled failure, or a record nothing will run any more once its executor is gone.
        Execution::Uncertain
        | Execution::Reserved
        | Execution::Extracting
        | Execution::Staged
        | Execution::Launching => dead,
        // Startup launches recovery at most once per Service start, and the caller waits while
        // that child runs. Once it could not start or has ended without stopping this Service,
        // nothing settles these before the next start (#1308): a recovery below the bound, or a
        // rollback finalization that did not finish.
        Execution::Consumed | Execution::RolledBack => dead,
        // Startup relaunches recovery for this until the bound; then nothing settles it. The
        // bound never frees a live registered successor: it still adopts. Below the bound this
        // stays held (#1308 case 3, open).
        Execution::Replaced => dead && gone(a.successor_image.as_ref()) && exhausted(a),
    }
}

/// [`Store::recovery_exhausted`] without the lock. Only a count read as at least the bound is
/// exhausted: a count that cannot be read or parsed is inconclusive and frees nothing this tick.
fn recovery_exhausted_unlocked(a: &Attempt) -> bool {
    recovery_exhausted_at(
        &crate::service_paths()
            .persistent_state_dir()
            .join("updates-v1")
            .join(&a.receipt.attempt_id)
            .join("recovery-runs"),
    )
}

fn recovery_exhausted_at(path: &Path) -> bool {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| text.trim().parse::<u32>().ok())
        .is_some_and(|runs| runs >= MAX_RECOVERY_RUNS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn update_manual_uninstall_requires_conclusive_previous_holder_death() {
        let root = std::env::temp_dir().join(format!(
            "tono-manual-lease-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&root).unwrap();
        let mut store = Store::open(&root).unwrap();
        let previous = Image {
            pid: 4242,
            started_at: 133_000_000_000_000_000,
            path: r"C:\Program Files\Tono\uninstall.exe".into(),
            sha256: "a".repeat(64),
        };
        let replacement = Image {
            pid: 4343,
            started_at: previous.started_at + 1,
            path: r"C:\Program Files\Tono\setup.exe".into(),
            sha256: "b".repeat(64),
        };
        store
            .save(State {
                manual_installer: Some(previous.clone()),
                ..State::default()
            })
            .unwrap();

        let refused = begin_manual_uninstall_at(&mut store, replacement.clone(), |pid| {
            assert_eq!(pid, previous.pid);
            Err(anyhow::anyhow!("Access is denied. (os error 5)"))
        })
        .unwrap_err();
        assert_eq!(reason_of(&refused), GateReason::InstallerLeaseHeld);
        assert!(format!("{refused:#}").contains("Access is denied. (os error 5)"));
        assert_eq!(store.state.manual_installer.as_ref(), Some(&previous));
        assert_eq!(Store::read_state(&root).unwrap().manual_installer, Some(previous.clone()));
        assert_ne!(store.state.manual_installer.as_ref(), Some(&replacement));
        begin_manual_uninstall_at(&mut store, replacement.clone(), |pid| {
            assert_eq!(pid, previous.pid);
            Ok(Some(previous.started_at + 1))
        })
        .unwrap();
        assert_eq!(store.state.manual_installer.as_ref(), Some(&replacement));
        assert_eq!(Store::read_state(&root).unwrap().manual_installer, Some(replacement));
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn update_startup_barrier_release_waits_only_for_a_live_executor() {
        let (root, mut store, peer, executor) = crate::update_transaction::tests::reserved();
        crate::update_transaction::tests::authorize(&mut store, &peer);
        // A dead Launching that startup demoted to Staged (#1292): nothing will run it.
        store.execution(Execution::Staged).unwrap();
        let state = || Ok(store.state.clone());
        let gone = |_: u32| -> Result<Option<u64>> { Ok(None) };
        let running = |_: u32| -> Result<Option<u64>> { Ok(Some(executor.started_at)) };
        let inconclusive = |_: u32| -> Result<Option<u64>> { Err(anyhow::anyhow!("denied")) };
        assert!(startup_barrier_release_owed_by(state(), gone, |_| false));
        assert!(
            !startup_barrier_release_owed_by(state(), running, |_| true),
            "a live executor still owns the update; its lock or record is not a failure"
        );
        assert!(
            !startup_barrier_release_owed_by(state(), inconclusive, |_| true),
            "only conclusive death frees the update"
        );
        assert!(startup_barrier_release_owed_by(
            Err(anyhow::anyhow!("unreadable")),
            running,
            |_| false
        ));
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn update_startup_barrier_release_owed_when_consumed_recovery_cannot_start() {
        let (root, store, _, executor) = crate::update_transaction::tests::reserved();
        let mut consumed = store.state.clone();
        consumed.attempt.as_mut().unwrap().execution = Execution::Consumed;
        let state = || Ok(consumed.clone());
        // Below the bound: startup's recovery could not start, or ended without stopping this
        // Service, and nothing relaunches it before the next start (#1308).
        assert!(startup_barrier_release_owed_by(
            state(),
            |_| Ok(None),
            |_| false
        ));
        assert!(
            !startup_barrier_release_owed_by(state(), |_| Ok(Some(executor.started_at)), |_| false),
            "a live recovery still owns the consumed attempt"
        );
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn update_startup_barrier_release_owed_when_rollback_finalization_stalls() {
        let (root, store, _, executor) = crate::update_transaction::tests::reserved();
        let mut rolled_back = store.state.clone();
        rolled_back.attempt.as_mut().unwrap().execution = Execution::RolledBack;
        let state = || Ok(rolled_back.clone());
        assert!(startup_barrier_release_owed_by(
            state(),
            |_| Ok(None),
            |_| false
        ));
        assert!(
            !startup_barrier_release_owed_by(state(), |_| Ok(Some(executor.started_at)), |_| false),
            "a live finalizer settles the barrier itself"
        );
        assert!(
            !startup_barrier_release_owed_by(
                state(),
                |_| Err(anyhow::anyhow!("denied")),
                |_| false
            ),
            "only conclusive death frees the rollback"
        );
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn update_exhausted_recovery_never_frees_a_live_adopter() {
        let (root, store, peer, executor) = crate::update_transaction::tests::reserved();
        let mut replaced = store.state.clone();
        let a = replaced.attempt.as_mut().unwrap();
        a.execution = Execution::Replaced;
        let successor = Image {
            pid: peer.pid + 1,
            started_at: peer.started_at + 1,
            ..peer
        };
        assert_ne!(executor.pid, successor.pid);
        a.successor_image = Some(successor.clone());
        // The executor is gone and the registered successor is live.
        let probe = |pid: u32| -> Result<Option<u64>> {
            Ok((pid == successor.pid).then_some(successor.started_at))
        };
        assert!(
            !startup_barrier_release_owed_by(Ok(replaced.clone()), probe, |_| true),
            "the bound never frees a live registered successor"
        );
        replaced.attempt.as_mut().unwrap().successor_image = None;
        assert!(
            startup_barrier_release_owed_by(Ok(replaced), probe, |_| true),
            "with no live owner left, the bound releases it"
        );
        // A count that cannot be parsed is inconclusive, not exhausted.
        let count = root.join("recovery-runs");
        std::fs::write(&count, b"corrupt").unwrap();
        assert!(!recovery_exhausted_at(&count));
        std::fs::write(&count, MAX_RECOVERY_RUNS.to_string()).unwrap();
        assert!(recovery_exhausted_at(&count));
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn update_inconclusive_probe_does_not_demote_a_launching_executor() {
        let (root, mut store, peer, _) = crate::update_transaction::tests::reserved();
        crate::update_transaction::tests::authorize(&mut store, &peer);
        assert!(!dead_launching_attempt(&store.state, |_| Err(
            anyhow::anyhow!("denied")
        )));
        assert!(dead_launching_attempt(&store.state, |_| Ok(None)));
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn update_release_fence_yields_to_a_store_holder() {
        let (root, store, _, _) = crate::update_transaction::tests::reserved();
        let busy = release_fence_at(&root, || true).unwrap_err();
        assert!(busy.is::<StoreBusy>(), "{busy:#}");
        drop(store);
        let fence = release_fence_at(&root, || true).unwrap();
        assert!(
            Store::open(&root).is_err_and(|e| e.is::<StoreBusy>()),
            "no update writer starts while the release fence is held"
        );
        drop(fence);
        assert!(release_fence_at(&root, || false).is_err());
        assert!(
            release_fence_at(&root.join("missing"), || true).is_err(),
            "a lock that was not taken is no fence"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn prepare_refuses_a_payload_member_the_executor_cannot_publish() {
        let base = std::env::temp_dir().join(format!(
            "tono-publishable-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let (payload, installed) = (base.join("payload"), base.join("installed"));
        for dir in [&payload, &installed] {
            std::fs::create_dir_all(dir.join("resources")).unwrap();
            std::fs::write(dir.join("Tono.exe"), b"app").unwrap();
        }
        std::fs::write(payload.join("sing-box.exe"), b"sing-box").unwrap();
        ensure_payload_publishable(&payload, &installed).unwrap();

        std::fs::write(payload.join("resources/new.dll"), b"new").unwrap();
        let refused = ensure_payload_publishable(&payload, &installed).unwrap_err();
        assert!(refused.to_string().contains("separate bootstrap install"));
        let _ = std::fs::remove_dir_all(&base);
    }

    fn committed_with_backup() -> (PathBuf, Store, State, PathBuf) {
        use sha2::{Digest, Sha256};

        let (root, mut store, _, _) = crate::update_transaction::tests::reserved();
        let mut committed = store.state.clone();
        committed.generation += 1;
        let a = committed.attempt.as_mut().unwrap();
        committed.consumed_sequence = a.manifest.release_sequence;
        a.execution = Execution::Replaced;
        a.receipt.phase = Phase::Committed;
        a.receipt.successor_generation = Some(committed.generation);
        store.save(committed).unwrap();
        let target = root.join("Tono.exe");
        let bound = |suffix: &str| {
            let mut path = target.clone().into_os_string();
            path.push(suffix);
            PathBuf::from(path)
        };
        let backup = bound(".rollback");
        std::fs::write(&target, b"new-app").unwrap();
        std::fs::write(&backup, b"old-app").unwrap();
        let digest = |bytes: &[u8]| -> [u8; 32] { Sha256::digest(bytes).into() };
        let dir = store.attempt_dir().unwrap();
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(
            dir.join("replacement.json"),
            serde_json::to_vec(&serde_json::json!({
                "attempt_id": store.attempt().unwrap().receipt.attempt_id,
                "members": [{
                    "target": target,
                    "backup": backup,
                    "restore": bound(".restore"),
                    "publish_scratch": bound(".publish"),
                    "old_digest": digest(b"old-app"),
                    "new_digest": digest(b"new-app"),
                }],
            }))
            .unwrap(),
        )
        .unwrap();
        let mut next = store.state.clone();
        next.generation += 1;
        let a = next.attempt.as_mut().unwrap();
        a.manifest.release_sequence += 1;
        a.receipt.manifest_sha256 = a.manifest.sha256().unwrap();
        a.receipt.attempt_id = "2".repeat(64);
        a.receipt.phase = Phase::Preparing;
        a.receipt.initiating_generation = next.generation;
        a.receipt.successor_generation = None;
        a.execution = Execution::Reserved;
        a.executor = None;
        (root, store, next, backup)
    }

    #[test]
    fn update_prepare_preserves_committed_retry_until_locked_backups_are_cleaned() {
        use std::os::windows::fs::OpenOptionsExt as _;
        use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;

        let (root, mut store, next, backup) = committed_with_backup();
        let before = std::fs::read(root.join("state.json")).unwrap();
        let held = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(&backup)
            .unwrap();
        let locked = save_prepared_attempt(&mut store, next.clone());
        let durable_while_locked = std::fs::read(root.join("state.json")).unwrap();
        drop(held);
        let retry = save_prepared_attempt(&mut store, next);
        let removed = !backup.exists();
        let replacement = store.attempt().unwrap().receipt.attempt_id.clone();
        drop(store);
        std::fs::remove_dir_all(root).unwrap();

        assert!(locked.is_err(), "committed cleanup must precede supersession");
        assert_eq!(durable_while_locked, before);
        assert!(retry.is_ok() && removed);
        assert_eq!(replacement, "2".repeat(64));
    }

    #[test]
    fn update_prepare_allows_manual_replacement_after_committed_scratch_is_absent() {
        let (root, mut store, next, backup) = committed_with_backup();
        std::fs::remove_file(backup).unwrap();
        std::fs::write(root.join("Tono.exe"), b"manual-install").unwrap();
        let result = save_prepared_attempt(&mut store, next);
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
        assert!(result.is_ok());
    }

    #[test]
    fn update_prepare_keeps_committed_backups_when_installed_members_are_unproven() {
        let (root, mut store, next, backup) = committed_with_backup();
        std::fs::write(root.join("Tono.exe"), b"different-install").unwrap();
        let before = std::fs::read(root.join("state.json")).unwrap();
        let result = save_prepared_attempt(&mut store, next);
        let durable = std::fs::read(root.join("state.json")).unwrap();
        let retained = backup.exists();
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
        assert!(result.is_err());
        assert_eq!(durable, before);
        assert!(retained);
    }

    #[test]
    fn update_prepare_failure_releases_only_after_stop_without_strict_kill_switch() {
        assert!(prepare_failure_releases(false, true));
        assert!(!prepare_failure_releases(true, true));
        assert!(!prepare_failure_releases(false, false));
        assert!(!prepare_failure_releases(true, false));
    }

    #[cfg(feature = "test")]
    #[tokio::test]
    #[serial_test::serial]
    async fn failed_prepare_releases_general_traffic_with_the_secondary_ai_hold() -> Result<()> {
        use crate::update_transaction::tests::reserved;

        wfp::emergency_disarm_windows_kill_switch().await?;
        desired::clear_active_owner().await?;
        let (root, mut store, peer, _) = reserved();
        let owner = AuthenticatedOwner {
            key: "failed-prepare-ai-fixture".to_owned(),
            identity: crate::OwnerIdentity::Windows {
                sid: "S-1-5-21-1-2-3-1001".to_owned(),
            },
            app_data_root: root.clone(),
            peer_pid: None,
            peer_session_id: None,
        };
        let mut next = store.state.clone();
        next.attempt.as_mut().unwrap().receipt.owner = owner.key.clone();
        store.save(next)?;
        let obligation = store.attempt()?.receipt.required_recovery;
        wfp::arm_bootstrap(
            &crate::KillSwitchConfig {
                tunnel_interface: "Tono".to_owned(),
                proxy_endpoints: vec![crate::ProxyEndpoint {
                    ip: "8.8.8.8".to_owned(),
                    port: 443,
                    protocol: crate::ProxyProtocol::Tcp,
                }],
                bootstrap_api_hosts: vec!["1.1.1.1".to_owned()],
                direct_endpoints: Vec::new(),
                ai_home_scoped: false,
            },
            r"C:\Program Files\Tono\tono-core.exe",
            &owner.key,
        )
        .await?;

        release_failed_preparation(&mut store, &owner, &peer, true).await?;
        let released = !wfp::status().await.wanted;
        let ai_held = super::super::selective_layer::test_hold_active();
        let recorded = store.attempt()?.disconnect.is_some()
            && store.attempt()?.receipt.required_recovery == obligation;
        // The explicit Restore path still removes the automatic AI hold.
        wfp::release().await?;
        let restored = !super::super::selective_layer::test_hold_active();
        drop(store);
        std::fs::remove_dir_all(root)?;
        std::fs::remove_file(
            crate::service_paths()
                .for_owner_key(&owner.key)
                .desired_state_path(),
        )?;

        assert!(released, "failed Prepare must release general traffic");
        assert!(ai_held, "automatic failure cleanup must apply the AI hold");
        assert!(recorded, "release must retain the original recovery obligation");
        assert!(restored, "explicit Restore must remove the AI hold");
        Ok(())
    }

    #[cfg(feature = "test")]
    #[tokio::test]
    #[serial_test::serial]
    async fn failed_prepare_does_not_install_an_ai_hold_for_an_unprotected_user() -> Result<()> {
        use crate::update_transaction::tests::reserved;

        // Nothing armed, and the last release was the user's own Restore internet.
        wfp::emergency_disarm_windows_kill_switch().await?;
        desired::clear_active_owner().await?;
        let (root, mut store, peer, _) = reserved();
        let owner = AuthenticatedOwner {
            key: "failed-prepare-unprotected-fixture".to_owned(),
            identity: crate::OwnerIdentity::Windows {
                sid: "S-1-5-21-1-2-3-1001".to_owned(),
            },
            app_data_root: root.clone(),
            peer_pid: None,
            peer_session_id: None,
        };
        let mut next = store.state.clone();
        next.attempt.as_mut().unwrap().receipt.owner = owner.key.clone();
        store.save(next)?;

        release_failed_preparation(&mut store, &owner, &peer, true).await?;
        let ai_held = super::super::selective_layer::test_hold_active();
        super::super::selective_layer::remove().await;
        drop(store);
        std::fs::remove_dir_all(root)?;
        let _ = std::fs::remove_file(
            crate::service_paths()
                .for_owner_key(&owner.key)
                .desired_state_path(),
        );

        assert!(!ai_held, "a failed update must not newly apply the AI hold to an unprotected user");
        Ok(())
    }

    #[test]
    fn an_executor_that_never_starts_releases_unless_the_kill_switch_is_strict() {
        assert!(executor_spawn_failure_releases(false));
        assert!(!executor_spawn_failure_releases(true));
    }

    /// WIN-GATE-OPAQUE: a core runtime record outlives its Core when the Service is removed
    /// without stopping it cleanly. After a reboot its pid can belong to any program, including
    /// one whose image cannot be read (`Registry`, `MemCompression`, a protected process). That
    /// read error refused every install with the catch-all dialog. A pid that now runs a
    /// different image is a stale record; only the same image name, or none, stays unproven.
    #[test]
    fn update_manual_gate_treats_a_reused_core_pid_as_a_stale_record() {
        let recorded = super::super::process::ProcessIdentity {
            executable: r"C:\Program Files\Tono\tono-core.exe".into(),
            started_at: 133_000_000_000_000_000,
        };
        let state = recorded_core_state(
            &recorded,
            Err(anyhow::anyhow!("Access is denied. (os error 5)")),
            || Some("Registry".into()),
        );
        assert!(
            matches!(state, RecordedCore::Gone),
            "a reused pid kept refusing the install"
        );
        let state = recorded_core_state(
            &recorded,
            Err(anyhow::anyhow!("Access is denied. (os error 5)")),
            || Some("TONO-CORE.EXE".into()),
        );
        assert!(matches!(state, RecordedCore::Unverifiable(_)));
        let state =
            recorded_core_state(&recorded, Err(anyhow::anyhow!("snapshot failed")), || None);
        assert!(matches!(state, RecordedCore::Unverifiable(_)));
    }

    /// WIN-GATE-GHOST-TUN: every Core stop is a hard kill, so its WinTUN device is left "Not
    /// present" while Windows keeps its interface row named `Tono`. Matching that name alone
    /// refused every later manual install with 87. Server 2025 reports that row as Down with no
    /// IP interface instead (seen with alpha.12 and beta.6). An adapter that is only down still
    /// refuses, and only an exact name match counts.
    #[test]
    fn update_manual_gate_ignores_a_not_present_tono_interface() {
        use windows_sys::Win32::NetworkManagement::Ndis::{
            IfOperStatusDown, IfOperStatusNotPresent, IfOperStatusUp,
        };
        let row = |alias: &str, oper_status, ip_bound| security::TunnelRow {
            alias: alias.into(),
            oper_status,
            ip_bound,
            ..Default::default()
        };
        for removed in [
            row("Tono", IfOperStatusNotPresent, false),
            row("Tono", IfOperStatusDown, false),
        ] {
            let (present, not_present) = security::split_tunnel_rows(vec![removed], "Tono");
            assert!(
                present.is_empty(),
                "a not-present Tono interface refused the install: {present:?}"
            );
            assert_eq!(not_present.len(), 1);
        }
        let (present, _) = security::split_tunnel_rows(
            vec![
                row("TONO", IfOperStatusDown, true),
                row("Tono", IfOperStatusUp, false),
                row("Tono 1", IfOperStatusUp, true),
            ],
            "Tono",
        );
        assert_eq!(present.len(), 2, "{present:?}");
        assert_eq!(present[0].alias, "TONO");
    }

    #[test]
    fn update_manual_gate_names_an_orphaned_barrier_instead_of_asking_to_disconnect() {
        // No filters: the gate does not even ask who owns them.
        residual_filter_refusal(false, || panic!("no barrier to own")).unwrap();
        // A registered Service re-arms its filters, so Disconnect stays the only answer.
        let refusal = residual_filter_refusal(true, || Ok(true)).unwrap_err();
        assert!(refusal.is::<ProtectionActive>());
        let refusal =
            residual_filter_refusal(true, || anyhow::bail!("SCM unreadable")).unwrap_err();
        assert!(refusal.is::<ProtectionActive>());
        // Filters with no Service left: Disconnect and Restore Network do not exist, so the
        // refusal must be the one NSIS turns into the confirmed proven-removal install.
        let refusal = residual_filter_refusal(true, || Ok(false)).unwrap_err();
        assert!(refusal.is::<OrphanedProtection>());
    }

    /// #602 (#573 residual): a confirmed orphan clear removed the filters and the Service, then
    /// could not persist the owner's stopped state. The re-run finds no filters, only that stale
    /// runnable owner, and must be offered the same confirmed recovery again (78) instead of
    /// Disconnect advice nobody can follow (77). A Service that could restore the Core still wins.
    #[test]
    fn update_manual_gate_reoffers_orphan_recovery_for_a_stale_runnable_owner() {
        runnable_owner_refusal(false, || panic!("no runnable owner to refuse")).unwrap();
        let refusal = runnable_owner_refusal(true, || Ok(true)).unwrap_err();
        assert!(refusal.is::<ProtectionActive>());
        let refusal = runnable_owner_refusal(true, || anyhow::bail!("SCM unreadable")).unwrap_err();
        assert!(refusal.is::<ProtectionActive>());
        let refusal = runnable_owner_refusal(true, || Ok(false)).unwrap_err();
        assert!(
            refusal.is::<OrphanedProtection>(),
            "no Service and no filters left: expected the confirmed orphan recovery, got {refusal:#}"
        );
    }

    #[test]
    fn update_recovery_registration_requires_durable_consumption() {
        use crate::update_transaction::tests::{authorize, reserved};
        let (root, mut store, peer, executor) = reserved();
        let task = root.join("recovery-task");
        assert!(register_recovery_with(&store, |_| panic!("pre-consume repair mutation")).is_err());
        authorize(&mut store, &peer);
        assert!(
            register_recovery_with(&store, |_| panic!("launching is not consumption")).is_err()
        );
        assert!(!task.exists());
        store.consume(&executor, 1_900_000_002).unwrap();
        // Replace only schtasks I/O. The actual production registration gate
        // checks the same durable state before handing control to the writer.
        register_recovery_with(&store, |dir| {
            let durable: State = serde_json::from_slice(&std::fs::read(root.join("state.json"))?)?;
            let a = durable.attempt.unwrap();
            assert_eq!(a.execution, Execution::Consumed);
            assert_eq!(durable.consumed_sequence, 74);
            assert_eq!(dir, root.join(a.receipt.attempt_id));
            atomic_write(&task, b"registered")
        })
        .unwrap();
        drop(store);
        let store = Store::open(&root).unwrap();
        register_recovery_with(&store, |_| atomic_write(&task, b"reconciled")).unwrap();
        assert_eq!(std::fs::read(task).unwrap(), b"reconciled");
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    /// #484: a consumed attempt whose recovery task cannot be registered, before anything was
    /// replaced, ends RolledBack instead of staying Consumed with nobody left to finish it.
    #[test]
    fn unregistrable_recovery_task_rolls_back_the_unpublished_attempt() {
        use crate::update_transaction::tests::{authorize, reserved};
        let (root, mut store, peer, executor) = reserved();
        authorize(&mut store, &peer);
        store.consume(&executor, 1_900_000_002).unwrap();
        let original = store.attempt().unwrap().old_components.clone();

        let result = register_or_roll_back_unpublished(
            &mut store,
            || Ok(original),
            |_| anyhow::bail!("task scheduler unavailable"),
        );

        assert!(result.is_err());
        let durable: State =
            serde_json::from_slice(&std::fs::read(root.join("state.json")).unwrap()).unwrap();
        assert_eq!(durable.attempt.unwrap().execution, Execution::RolledBack);
        assert_eq!(durable.consumed_sequence, 74);
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn update_disconnect_archive_refusal_after_release_is_not_a_release_failure() {
        use crate::update_transaction::tests::{authorize, reserved};
        let (root, mut store, peer, executor) = reserved();
        authorize(&mut store, &peer);
        store.consume(&executor, 1_900_000_002).unwrap();
        // Executor rollback could not restore every file: the tree is mixed.
        store.execution(Execution::Uncertain).unwrap();
        let owner = "windows:fixture-owner";
        store.request_disconnect(owner, &peer, 1_900_000_003).unwrap();
        let mut mixed = store.attempt().unwrap().old_components.clone();
        mixed.app_sha256 = "f".repeat(64);
        // WFP is already released when the archive proof runs. Its refusal
        // keeps the record pending but must not come back as a release Err.
        let settled = retire_after_release(
            &mut store,
            owner,
            &peer,
            1_900_000_004,
            Protection::Unprotected,
            |_| Ok(mixed.clone()),
        );
        let status = released(&store, settled).unwrap();
        assert!(store.pending());
        assert_eq!(status.execution, "Uncertain");
        assert!(status.needs_attention.unwrap().contains("rollback not proven"));
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn update_plan_members_gate_recovery_and_rollback_on_every_member_not_three_binaries() {
        use sha2::{Digest, Sha256};
        let root = std::env::temp_dir().join(format!(
            "tono-plan-members-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(root.join("resources")).unwrap();
        let digest = |bytes: &str| {
            let mut out = [0_u8; 32];
            out.copy_from_slice(&Sha256::digest(bytes.as_bytes()));
            out
        };
        // Same serialized shape the executor writes; core-sha256.txt is last.
        let members = [
            ("Tono.exe", "old-app", "new-app"),
            ("resources/data.bin", "old-data", "new-data"),
            ("core-sha256.txt", "old-pin", "new-pin"),
        ]
        .map(|(name, old, new)| {
            let target = root.join(name);
            let bound = |suffix: &str| {
                let mut path = target.clone().into_os_string();
                path.push(suffix);
                PathBuf::from(path)
            };
            serde_json::json!({
                "staged": root.join("payload").join(name),
                "target": target,
                "backup": bound(".rollback"),
                "restore": bound(".restore"),
                "publish_scratch": bound(".publish"),
                "old_digest": digest(old),
                "new_digest": digest(new),
                "changed": true,
                "published": false,
            })
        });
        let plan = root.join("replacement.json");
        std::fs::write(
            &plan,
            serde_json::to_vec(&serde_json::json!({"attempt_id": "a1", "members": members}))
                .unwrap(),
        )
        .unwrap();
        let roots = [root.as_path()];
        let install = |app: &str, data: &str, pin: &str| {
            std::fs::write(root.join("Tono.exe"), app).unwrap();
            std::fs::write(root.join("resources/data.bin"), data).unwrap();
            std::fs::write(root.join("core-sha256.txt"), pin).unwrap();
        };
        // Publication interrupted before the last member: not TargetVerified.
        install("new-app", "new-data", "old-pin");
        assert!(!plan_members_at(&plan, "a1", &roots, PlanSide::New).unwrap());
        install("new-app", "new-data", "new-pin");
        assert!(plan_members_at(&plan, "a1", &roots, PlanSide::New).unwrap());
        assert!(plan_members_at(&plan, "other", &roots, PlanSide::New).is_err());
        // Rollback restored the binaries but not a resource: not retirable.
        install("old-app", "new-data", "old-pin");
        assert!(!plan_members_at(&plan, "a1", &roots, PlanSide::Old).unwrap());
        install("old-app", "old-data", "old-pin");
        assert!(plan_members_at(&plan, "a1", &roots, PlanSide::Old).unwrap());
        // A member that exists but cannot be read (a directory: open or read
        // fails, like a sharing violation or AV lock) is an error, not a
        // mismatch, so recovery cannot roll back a complete installation.
        install("new-app", "new-data", "new-pin");
        std::fs::remove_file(root.join("resources/data.bin")).unwrap();
        std::fs::create_dir(root.join("resources/data.bin")).unwrap();
        assert!(plan_members_at(&plan, "a1", &roots, PlanSide::New).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn update_recovery_registration_uses_the_os_system_directory() {
        // The OS reports the real directory, and it holds the scheduler CLI.
        let system = security::system_directory().unwrap();
        assert!(system.join("schtasks.exe").is_file());
        // Windows on another volume: the scheduler comes from that directory,
        // never a fixed C:\Windows.
        let registration = recovery_task_registration(
            Path::new(r"D:\Windows\System32"),
            Path::new(r"D:\ProgramData\Tono\updates-v1\attempt"),
        );
        assert_eq!(
            Path::new(registration.get_program()),
            Path::new(r"D:\Windows\System32\schtasks.exe")
        );
    }

    #[test]
    fn update_recovery_retirement_uses_the_os_system_directory() {
        // Delete and the follow-up query both come from the same directory the
        // registration uses. A fixed C:\Windows leaves the ONSTART task in
        // place when Windows itself is on another volume.
        let system = Path::new(r"D:\Windows\System32");
        let delete = recovery_task_command(system, &["/Delete", "/TN", RECOVERY_TASK_NAME, "/F"]);
        let query = recovery_task_command(system, &["/Query", "/TN", RECOVERY_TASK_NAME]);
        assert_eq!(
            Path::new(delete.get_program()),
            Path::new(r"D:\Windows\System32\schtasks.exe")
        );
        assert_eq!(
            Path::new(query.get_program()),
            Path::new(r"D:\Windows\System32\schtasks.exe")
        );
    }

    #[test]
    fn update_signature_binds_exact_bytes_and_trusted_comment() {
        // Existing public minisign verification vector, also used by packaging.
        // No secret key, signing operation, or compiled-key bypass is introduced.
        let key = "untrusted comment: minisign public key E7620F1842B4E81F\nRWQf6LRCGA9i53mlYecO4IzT51TGPpvWucNSCh1CBM0QTaLn73Y7GFO3";
        let signature = "untrusted comment: signature from minisign secret key\nRUQf6LRCGA9i559r3g7V1qNyJDApGip8MfqcadIgT9CuhV3EMhHoN1mGTkUidF/z7SrlQgXdy8ofjb7bNJJylDOocrCo8KLzZwo=\ntrusted comment: timestamp:1556193335\tfile:test\ny/rUw2y8/hOUYjZU71eHp/Wo1KZ40fGy2VJEDl34XMJM+TX48Ss/17u3IvIfbVR1FkZZSNCisQbuQY+bHwhEBg==";
        verify_signature_text(b"test", key, signature).unwrap();
        assert!(verify_signature_text(b"teSt", key, signature).is_err());
        assert!(
            verify_signature_text(b"test", key, &signature.replace("file:test", "file:other"))
                .is_err()
        );
        assert!(verify_signature_text(b"test", "", signature).is_err());
    }

    #[test]
    fn update_private_copy_rejects_changed_size_digest_and_reparse_input() {
        let root = std::env::temp_dir().join(format!(
            "tono-private-copy-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&root).unwrap();
        let input = root.join("download.exe");
        std::fs::write(&input, b"test").unwrap();
        // Independently fixed SHA-256, not the output of the helper under test.
        let expected = "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08";
        copy_private(&input, &root.join("private.exe"), 4, expected).unwrap();
        assert_eq!(std::fs::read(root.join("private.exe")).unwrap(), b"test");
        assert!(copy_private(&input, &root.join("private.exe"), 4, expected).is_err());
        assert!(copy_private(&input, &root.join("wrong-size.exe"), 5, expected).is_err());
        std::fs::write(&input, b"teSt").unwrap();
        assert!(copy_private(&input, &root.join("changed.exe"), 4, expected).is_err());
        assert_eq!(
            std::fs::read(root.join("changed.exe")).unwrap(),
            b"teSt",
            "failed evidence is retained, not promoted"
        );
        std::os::windows::fs::symlink_file(&input, root.join("linked.exe")).unwrap();
        assert!(
            copy_private(
                &root.join("linked.exe"),
                &root.join("linked-copy.exe"),
                4,
                expected
            )
            .is_err()
        );
        assert!(!root.join("linked-copy.exe").exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    /// BRICK-W2 (Service half): an uninstaller cancelled at "Tono is running" leaves its lease
    /// behind, and that lease refused every release for good. The release admission now passes
    /// a lease whose holder is conclusively dead: no process has its PID, or the PID names a
    /// process created at another time. The same creation time under another path, or an
    /// unreadable process, still counts as alive, and a pending attempt still refuses.
    #[test]
    fn update_release_admission_passes_only_a_conclusively_dead_lease_holder() {
        use super::super::process::{ProcessIdentity, process_identity};
        let holder = Image {
            pid: 4242,
            started_at: 133_000_000_000_000_000,
            path: r"C:\Program Files\Tono\uninstall.exe".into(),
            sha256: "a".repeat(64),
        };
        let leased = State {
            manual_installer: Some(holder.clone()),
            ..State::default()
        };
        assert!(
            release_admission_at(&leased, |_| Ok(None)).is_ok(),
            "an exited lease holder kept refusing the release"
        );
        assert!(
            release_admission_at(&leased, |_| Ok(Some(ProcessIdentity {
                executable: r"C:\Windows\System32\notepad.exe".into(),
                started_at: holder.started_at + 1,
            })))
            .is_ok(),
            "a lease PID reused by a later process kept refusing the release"
        );
        let same_start = release_admission_at(&leased, |_| {
            Ok(Some(ProcessIdentity {
                executable: r"C:\Elsewhere\uninstall.exe".into(),
                started_at: holder.started_at,
            }))
        })
        .unwrap_err();
        assert!(
            format!("{same_start:#}").contains("manual installer owns the machine lifecycle"),
            "{same_start:#}"
        );
        assert!(
            release_admission_at(&leased, |_| Err(anyhow::anyhow!(
                "Access is denied. (os error 5)"
            )))
            .is_err(),
            "an unreadable lease holder must count as alive"
        );
        let (root, store, _, _) = crate::update_transaction::tests::reserved();
        let pending = release_admission_at(&store.state, |_| Ok(None)).unwrap_err();
        assert!(format!("{pending:#}").contains("update pending"), "{pending:#}");
        drop(store);
        std::fs::remove_dir_all(root).unwrap();

        // The operating system's answers: this process reads as alive. A killed child whose
        // handle is still held (so its PID cannot be reused) reads as conclusively dead.
        let own = process_identity(std::process::id())
            .unwrap()
            .expect("this process is running");
        let own_holder = Image {
            pid: std::process::id(),
            started_at: own.started_at,
            path: own.executable.into(),
            sha256: String::new(),
        };
        assert!(!holder_conclusively_dead(
            &own_holder,
            process_identity(own_holder.pid)
        ));
        let mut child = std::process::Command::new("ping")
            .args(["-n", "30", "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let running = process_identity(child.id())
            .unwrap()
            .expect("the child is running");
        let child_holder = Image {
            pid: child.id(),
            started_at: running.started_at,
            path: running.executable.into(),
            sha256: String::new(),
        };
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(
            holder_conclusively_dead(&child_holder, process_identity(child_holder.pid)),
            "a killed lease holder still counted as alive"
        );
        drop(child);
    }

    #[test]
    fn update_status_cache_never_keeps_an_unproven_expiry_answer() {
        // Not pending only because the receipt expired: dropped when the clock fails or regresses.
        assert!(status_cache_stale((false, 100), None));
        assert!(status_cache_stale((false, 100), Some(99)));
        assert!(!status_cache_stale((false, 100), Some(100)));
        assert!(!status_cache_stale((false, u64::MAX), None));
        // Pending: read again once the bound passes, never on a failed clock.
        assert!(status_cache_stale((true, 100), Some(100)));
        assert!(!status_cache_stale((true, 100), None));
        // A live executor past the expiry is probed again shortly, not never.
        assert_eq!(status_cache_bound(Some(100), true, Some(150)), 180);
        assert_eq!(status_cache_bound(Some(100), true, Some(50)), 100);
        assert_eq!(status_cache_bound(Some(100), false, Some(150)), 100);
        assert_eq!(status_cache_bound(None, true, Some(150)), u64::MAX);
    }

    /// #1293: an attempt that expired before anything was consumed can never act, yet it fenced
    /// every other user's release, Connect and Disconnect for good. It stops blocking at its
    /// receipt expiry; a consumed attempt keeps its recovery obligation whatever the clock says.
    #[test]
    fn update_release_admission_frees_an_expired_unconsumed_attempt() {
        let (root, store, _, _) = crate::update_transaction::tests::reserved();
        let mut state = store.state.clone();
        state.attempt.as_mut().unwrap().receipt.expires_at_unix = 1;
        release_admission_at(&state, |_| Ok(None))
            .expect("an expired attempt that consumed nothing kept fencing another user");
        state.attempt.as_mut().unwrap().execution = Execution::Consumed;
        state.consumed_sequence = state.attempt.as_ref().unwrap().manifest.release_sequence;
        let consumed = release_admission_at(&state, |_| Ok(None)).unwrap_err();
        assert!(format!("{consumed:#}").contains("update pending"), "{consumed:#}");
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    /// #1307: only the install's helper copy may take the repair lease; the uninstaller runs the
    /// installed copy and keeps refusing.
    #[test]
    fn update_only_the_install_gate_copy_may_repair() {
        let root = Path::new(r"C:\Program Files\Tono");
        assert!(runs_from_install_root(
            Path::new(r"c:\program files\tono\resources\tono-service-install.exe"),
            root
        ));
        assert!(!runs_from_install_root(
            Path::new(r"C:\Users\a\AppData\Local\Temp\nsx1\tono-gate\resources\tono-service-install.exe"),
            root
        ));
        assert!(
            runs_from_install_root(
                Path::new(r"C:\Program Files\Tono\resources\tono-service-install.exe"),
                Path::new(r"\\?\C:\Program Files\Tono")
            ),
            "the canonical root and the launch-path executable are the same directory"
        );
        assert!(
            runs_from_install_root(
                Path::new(r"\\?\C:\Program Files\Tono\resources\tono-service-install.exe"),
                root
            ),
            "the canonical executable under a plain root"
        );
        assert!(
            !runs_from_install_root(Path::new(r"C:\Program Files\TonoEvil\x.exe"), root),
            "a sibling directory is not the install root"
        );
    }

    /// #1307: the install chain passes a pending attempt only once its recovery is exhausted;
    /// uninstall never does.
    #[test]
    fn update_install_chain_passes_only_an_exhausted_pending_attempt() {
        let (root, mut store, peer, executor) = crate::update_transaction::tests::reserved();
        assert!(refuse_pending_unless_repairable(&store).is_err(), "a staged attempt can still be installed");
        crate::update_transaction::tests::authorize(&mut store, &peer);
        store.consume(&executor, 1_900_000_050).unwrap();
        store.execution(Execution::Uncertain).unwrap();
        std::fs::create_dir_all(store.attempt_dir().unwrap()).unwrap();
        assert!(
            refuse_pending_unless_repairable(&store).is_err(),
            "recovery can still run"
        );
        for _ in 0..MAX_RECOVERY_RUNS {
            store.note_recovery_run().unwrap();
        }
        refuse_pending_unless_repairable(&store).unwrap();
        assert!(refuse_pending(&store).is_err(), "uninstall keeps refusing a pending attempt");
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    /// An exhausted attempt beside an installer lease. The fixture's original and target
    /// identities are equal; the original is changed so the two sides can be told apart.
    fn leased_exhausted() -> (PathBuf, Store, Image) {
        let (root, mut store, peer, executor) = crate::update_transaction::tests::reserved();
        crate::update_transaction::tests::authorize(&mut store, &peer);
        store.consume(&executor, 1_900_000_050).unwrap();
        store.execution(Execution::Uncertain).unwrap();
        std::fs::create_dir_all(store.attempt_dir().unwrap()).unwrap();
        for _ in 0..MAX_RECOVERY_RUNS {
            store.note_recovery_run().unwrap();
        }
        let installer = Image {
            pid: 30,
            started_at: 300,
            path: root.join("installer.exe"),
            sha256: "1".repeat(64),
        };
        let mut next = store.state.clone();
        next.manual_installer = Some(installer.clone());
        next.attempt.as_mut().unwrap().old_components.app_sha256 = "e".repeat(64);
        store.save(next).unwrap();
        (root, store, installer)
    }

    #[test]
    fn update_repair_lease_is_held_only_by_the_holder_beside_a_pending_exhausted_attempt() {
        let (root, store, installer) = leased_exhausted();
        assert!(repair_lease_in(&store.state, &installer));
        let other = Image { pid: 31, ..installer.clone() };
        assert!(!repair_lease_in(&store.state, &other), "another process is not the lease holder");
        let mut unleased = store.state.clone();
        unleased.manual_installer = None;
        assert!(!repair_lease_in(&unleased, &installer));
        let mut retired = store.state.clone();
        retired.attempt = None;
        assert!(!repair_lease_in(&retired, &installer), "no attempt, no repair namespace");
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn update_repair_marker_is_cleared_once_and_a_missing_one_is_fine() {
        let root = std::env::temp_dir().join(format!("tono-repair-marker-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join(REPAIR_EVIDENCE_MARKER), b"").unwrap();
        clear_repair_marker(&root);
        assert!(!root.join(REPAIR_EVIDENCE_MARKER).exists());
        clear_repair_marker(&root);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn update_recovery_task_retire_is_retried_after_the_archive() {
        let mut calls = 0;
        retire_recovery_task_retrying(
            || {
                calls += 1;
                anyhow::ensure!(calls >= 3, "scheduler busy");
                Ok(())
            },
            |_| {},
        )
        .expect("a transient scheduler failure must not leave the boot task behind");
        assert_eq!(calls, 3);
        calls = 0;
        retire_recovery_task_retrying(
            || {
                calls += 1;
                anyhow::bail!("scheduler gone")
            },
            |_| {},
        )
        .unwrap_err();
        assert_eq!(calls, RECOVERY_TASK_RETIRE_TRIES, "a permanent failure is bounded");
    }

    #[test]
    fn update_repair_refuses_an_identity_that_is_neither_original_nor_target() {
        let (root, mut store, installer) = leased_exhausted();
        let mut mixed = store.attempt().unwrap().old_components.clone();
        mixed.app_sha256 = "f".repeat(64);
        let error = retire_repaired(&mut store, &installer, |_| Ok(mixed.clone())).unwrap_err();
        assert!(
            format!("{error:#}").contains("neither the original nor the signed target"),
            "{error:#}"
        );
        assert!(store.pending(), "an unproven install must not end the record");
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn update_repair_archives_the_attempt_once_the_installed_target_is_proven() {
        let (root, mut store, installer) = leased_exhausted();
        let target_components = target(&store.attempt().unwrap().manifest).components.clone();
        let attempt_id = store.attempt().unwrap().receipt.attempt_id.clone();
        assert!(retire_repaired(&mut store, &installer, |_| Ok(target_components.clone())).unwrap());
        assert!(!store.pending());
        assert_eq!(store.state.consumed_sequence, 74, "the high-water is kept");
        assert!(root.join(format!("retired-{attempt_id}.json")).is_file());
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    /// BRICK-W2 (Service half): after a restart the App's Disconnect sends `Status` first, and
    /// any lease refused it before the release was ever asked. Only `Status` passes a
    /// conclusively dead holder; an unreadable holder refuses it, and every other request keeps
    /// refusing any lease.
    #[test]
    fn update_status_passes_only_a_conclusively_dead_lease_holder() {
        let leased = State {
            manual_installer: Some(Image {
                pid: 4242,
                started_at: 133_000_000_000_000_000,
                path: r"C:\Program Files\Tono\uninstall.exe".into(),
                sha256: "a".repeat(64),
            }),
            ..State::default()
        };
        assert!(
            update_lease_gate(&UpdateRequest::Status, &leased, |_| Ok(None)).is_ok(),
            "Status kept refusing an exited lease holder"
        );
        let unreadable = update_lease_gate(&UpdateRequest::Status, &leased, |_| {
            Err(anyhow::anyhow!("Access is denied. (os error 5)"))
        })
        .unwrap_err();
        assert!(
            format!("{unreadable:#}").contains("manual installation is pending"),
            "{unreadable:#}"
        );
        assert!(update_lease_gate(&UpdateRequest::Adopt, &leased, |_| Ok(None)).is_err());
        assert!(update_lease_gate(&UpdateRequest::disconnect(false, None), &leased, |_| Ok(None)).is_err());
    }
}
