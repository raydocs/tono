//! sing-box as the service's supervised core. sing-box has no notion of
//! "connected", so a request through the residential gateway decides it.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{SyncSender, sync_channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use segue_helper::KernelState;
use segue_service::kernel::{
    HttpControl, KernelChild, KernelControl, KernelLauncher, KernelStatus, LaunchRequest,
};
use segue_service::paths::Paths;
use serde_json::json;
use tono_core::config::HOME_SOCKS5_OUTBOUND_NAME;

/// Any answer proves the node and the gateway behind it. sing-box ignores a
/// plain `http:` address here and asks this one instead.
const PROBE_URL: &str = "https%3A%2F%2Fwww.gstatic.com%2Fgenerate_204";
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
/// How often a connected route is checked again.
const RECHECK: Duration = Duration::from_secs(15);
/// One lost probe is not a lost route.
const FAILURES: u32 = 2;

#[derive(Default)]
pub struct Health {
    last: Mutex<Last>,
    /// Which launch of the core a probe belongs to.
    launch: AtomicU64,
}

#[derive(Default, Clone, Copy)]
struct Last {
    connected: bool,
    failures: u32,
    at: Option<Instant>,
}

impl Health {
    fn get(&self) -> Last {
        *self.last.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn reset(&self) {
        self.launch.fetch_add(1, Ordering::SeqCst);
        *self.last.lock().unwrap_or_else(|p| p.into_inner()) = Last::default();
    }

    fn note(&self, launch: u64, ok: bool) {
        let mut last = self.last.lock().unwrap_or_else(|p| p.into_inner());
        if self.launch.load(Ordering::SeqCst) != launch {
            return;
        }
        last.failures = if ok { 0 } else { last.failures + 1 };
        last.connected = ok || (last.connected && last.failures < FAILURES);
        last.at = Some(Instant::now());
    }
}

/// Forgets the old core's health whenever a new one starts.
pub struct FreshStart<L> {
    launcher: L,
    health: Arc<Health>,
}

impl<L> FreshStart<L> {
    pub fn new(launcher: L, health: &Arc<Health>) -> Self {
        Self {
            launcher,
            health: Arc::clone(health),
        }
    }
}

impl<L: KernelLauncher> KernelLauncher for FreshStart<L> {
    fn launch(&mut self, request: &LaunchRequest) -> std::io::Result<Box<dyn KernelChild>> {
        self.health.reset();
        self.launcher.launch(request)
    }
}

pub struct SingBox {
    http: HttpControl,
    health: Arc<Health>,
    /// Wakes the probe thread; full means one is already asked for.
    ask: SyncSender<()>,
    tunnel: fn() -> Option<u64>,
}

impl SingBox {
    pub fn new(paths: &Paths, health: Arc<Health>, tunnel: fn() -> Option<u64>) -> Self {
        let (ask, asked) = sync_channel(1);
        let http = HttpControl::new(paths.control_token());
        let shared = Arc::clone(&health);
        std::thread::spawn(move || {
            let path = format!(
                "/proxies/{HOME_SOCKS5_OUTBOUND_NAME}/delay?timeout={}&url={PROBE_URL}",
                PROBE_TIMEOUT.as_millis()
            );
            while asked.recv().is_ok() {
                let launch = shared.launch.load(Ordering::SeqCst);
                let reply = http.get(&path, PROBE_TIMEOUT + Duration::from_secs(1));
                shared.note(launch, reply.is_some());
            }
        });
        Self {
            http: HttpControl::new(paths.control_token()),
            health,
            ask,
            tunnel,
        }
    }
}

impl KernelControl for SingBox {
    fn status(&self) -> Option<KernelStatus> {
        self.http.get("/version", Duration::from_secs(1))?;
        let last = self.health.get();
        let due = last.at.is_none_or(|at| at.elapsed() >= RECHECK);
        if last.connected && (due || last.failures > 0) {
            let _ = self.ask.try_send(());
        }
        let (state, name, posture) = if last.connected {
            (KernelState::Connected, "connected", "connected")
        } else {
            (KernelState::Reconnecting, "reconnecting", "connecting")
        };
        Some(KernelStatus {
            state,
            luid: (self.tunnel)(),
            raw: json!({"state": name, "posture": posture, "exits": []}).to_string(),
        })
    }

    /// One node per profile; there is nothing to switch.
    fn select_exit(&self, _: &str) -> Option<String> {
        None
    }

    fn connect(&self) {
        let _ = self.ask.try_send(());
    }

    fn wake(&self) {
        let _ = self.ask.try_send(());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_lost_probe_keeps_the_route_and_a_new_core_starts_unproved() {
        let health = Health::default();
        health.note(0, true);
        health.note(0, false);
        assert!(health.get().connected);
        health.note(0, false);
        assert!(!health.get().connected);
        health.note(0, true);
        health.reset();
        health.note(0, true);
        assert!(
            !health.get().connected,
            "a probe of the old core says nothing"
        );
    }
}
