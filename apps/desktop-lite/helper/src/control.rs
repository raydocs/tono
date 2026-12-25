//! sing-box as the service's supervised core. sing-box has no notion of
//! "connected", so a request through the residential gateway decides it.
//!
//! A quiet route is checked every [`RECHECK`]. One in use is watched: when the
//! user's own traffic to the gateway gets no answer, it is checked at once, and
//! while answers still arrive a lost check proves nothing.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{SyncSender, channel, sync_channel};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use segue_helper::KernelState;
use segue_service::kernel::{
    HttpControl, KernelChild, KernelControl, KernelLauncher, KernelStatus, LaunchRequest,
};
use segue_service::paths::Paths;
use serde::Deserialize;
use serde_json::json;
use tono_core::config::HOME_SOCKS5_OUTBOUND_NAME;

/// Any answer proves the node and the gateway behind it. sing-box ignores a
/// plain `http:` address here and asks this one instead.
const PROBE_URL: &str = "https%3A%2F%2Fwww.gstatic.com%2Fgenerate_204";
const PROBE_TIMEOUT: Duration = Duration::from_secs(4);
/// One lost probe is not a lost route: a second starts this much later and
/// either answer will do.
const SECOND_PROBE: Duration = Duration::from_millis(1500);
/// How often a quiet connected route is checked.
const RECHECK: Duration = Duration::from_secs(15);
/// How long the user's traffic may go unanswered before a check, and how
/// often that may ask for one.
const UNANSWERED: Duration = Duration::from_secs(2);
const RECHECK_UNANSWERED: Duration = Duration::from_secs(5);

/// The part of sing-box's `/connections` this reads.
#[derive(Deserialize)]
struct Connections {
    #[serde(default)]
    connections: Option<Vec<Connection>>,
}

#[derive(Deserialize)]
struct Connection {
    id: String,
    upload: u64,
    download: u64,
    chains: Vec<String>,
}

/// The user's traffic through the gateway, from one reading to the next.
#[derive(Default)]
struct Traffic {
    seen: HashMap<String, (u64, u64)>,
    answered: Option<Instant>,
    /// Something was sent then, and nothing has come back since.
    waiting: Option<Instant>,
}

impl Traffic {
    fn read(&mut self, now: Instant, connections: Vec<Connection>) {
        let (mut sent, mut received) = (false, false);
        let mut seen = HashMap::new();
        for c in connections {
            if !c
                .chains
                .iter()
                .any(|name| name == HOME_SOCKS5_OUTBOUND_NAME)
            {
                continue;
            }
            let before = self.seen.get(&c.id);
            // A new connection has asked for something even before its first
            // byte is counted.
            sent |= before.is_none_or(|(up, _)| c.upload > *up);
            received |= c.download > before.map_or(0, |(_, down)| *down);
            seen.insert(c.id, (c.upload, c.download));
        }
        self.seen = seen;
        if received {
            self.answered = Some(now);
            self.waiting = None;
        } else if self.seen.is_empty() {
            // Whoever was waiting has given up; the next request starts over.
            self.waiting = None;
        } else if sent {
            self.waiting.get_or_insert(now);
        }
    }

    fn unanswered(&self, now: Instant) -> bool {
        self.waiting
            .is_some_and(|since| now.duration_since(since) >= UNANSWERED)
    }
}

#[derive(Default)]
pub struct Health {
    last: Mutex<Last>,
    /// Which launch of the core a check belongs to.
    launch: AtomicU64,
}

#[derive(Default)]
struct Last {
    connected: bool,
    checked: Option<Instant>,
    traffic: Traffic,
}

impl Last {
    fn check_due(&self, now: Instant) -> bool {
        let since = |wait| self.checked.is_none_or(|at| now.duration_since(at) >= wait);
        since(RECHECK) || (self.traffic.unanswered(now) && since(RECHECK_UNANSWERED))
    }
}

impl Health {
    fn last(&self) -> MutexGuard<'_, Last> {
        self.last.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn reset(&self) {
        self.launch.fetch_add(1, Ordering::SeqCst);
        *self.last() = Last::default();
    }

    /// The end of a check that began at `began`.
    fn note(&self, launch: u64, began: Instant, ok: bool) {
        let mut last = self.last();
        if self.launch.load(Ordering::SeqCst) != launch {
            return;
        }
        let carried = last.traffic.answered.is_some_and(|at| at >= began);
        last.connected = ok || (last.connected && carried);
        last.checked = Some(Instant::now());
    }
}

/// Two overlapping probes; the first answer decides.
fn check(probe: impl Fn() -> bool + Clone + Send + 'static) -> bool {
    let (tell, told) = channel();
    let mut lost = 0;
    for wait in [SECOND_PROBE, PROBE_TIMEOUT * 2] {
        let (probe, tell) = (probe.clone(), tell.clone());
        std::thread::spawn(move || {
            let _ = tell.send(probe());
        });
        let until = Instant::now() + wait;
        while lost < 2 {
            match told.recv_timeout(until.saturating_duration_since(Instant::now())) {
                Ok(true) => return true,
                Ok(false) => lost += 1,
                Err(_) => break,
            }
        }
    }
    false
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
        let http = Arc::new(HttpControl::new(paths.control_token()));
        let shared = Arc::clone(&health);
        std::thread::spawn(move || {
            let path = format!(
                "/proxies/{HOME_SOCKS5_OUTBOUND_NAME}/delay?timeout={}&url={PROBE_URL}",
                PROBE_TIMEOUT.as_millis()
            );
            while asked.recv().is_ok() {
                let launch = shared.launch.load(Ordering::SeqCst);
                let (http, path) = (http.clone(), path.clone());
                let began = Instant::now();
                let ok = check(move || {
                    http.get(&path, PROBE_TIMEOUT + Duration::from_millis(500))
                        .is_some()
                });
                shared.note(launch, began, ok);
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
        let reply = self.http.get("/connections", Duration::from_secs(1))?;
        let now = Instant::now();
        let mut last = self.health.last();
        if let Ok(Connections { connections }) = serde_json::from_str(&reply) {
            last.traffic.read(now, connections.unwrap_or_default());
        }
        if last.connected && last.check_due(now) {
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

    /// The app changes the route by installing another document.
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

    fn home(id: &str, upload: u64, download: u64) -> Connection {
        Connection {
            id: id.to_owned(),
            upload,
            download,
            chains: vec![HOME_SOCKS5_OUTBOUND_NAME.to_owned()],
        }
    }

    #[test]
    fn a_new_core_starts_unproved() {
        let health = Health::default();
        let began = Instant::now();
        health.note(0, began, true);
        assert!(health.last().connected);
        health.reset();
        health.note(0, began, true);
        assert!(
            !health.last().connected,
            "a check of the old core says nothing"
        );
    }

    #[test]
    fn a_lost_check_ends_the_route_unless_answers_still_arrive() {
        let health = Health::default();
        let began = Instant::now();
        health.note(0, began, true);
        health
            .last()
            .traffic
            .read(Instant::now(), vec![home("a", 9, 9)]);
        health.note(0, began, false);
        assert!(health.last().connected);
        health.note(0, Instant::now(), false);
        assert!(!health.last().connected);
        health.note(0, began, false);
        assert!(!health.last().connected, "only an answered check connects");
    }

    #[test]
    fn traffic_without_an_answer_asks_for_a_check_early() {
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        let mut last = Last {
            connected: true,
            checked: Some(start),
            ..Last::default()
        };
        last.traffic.read(at(1), vec![home("a", 10, 10)]);
        // Idle: nothing sent, nothing owed.
        last.traffic.read(at(6), vec![home("a", 10, 10)]);
        assert!(!last.check_due(at(9)));
        last.traffic.read(at(9), vec![home("a", 20, 10)]);
        assert!(!last.check_due(at(10)));
        assert!(last.check_due(at(11)));
        // The user's retries do not start the wait over.
        last.traffic
            .read(at(10), vec![home("a", 20, 10), home("b", 0, 0)]);
        assert!(last.check_due(at(11)));
        // An answer settles it.
        last.traffic
            .read(at(12), vec![home("a", 20, 11), home("b", 0, 0)]);
        assert!(!last.check_due(at(14)));
        assert!(last.check_due(at(15)), "a quiet route is still checked");
    }

    #[test]
    fn direct_traffic_says_nothing_about_the_gateway() {
        let mut traffic = Traffic::default();
        let start = Instant::now();
        let mut direct = home("a", 1, 0);
        direct.chains = vec!["direct".to_owned()];
        traffic.read(start, vec![direct]);
        assert!(!traffic.unanswered(start + Duration::from_secs(60)));
    }

    #[test]
    fn either_probe_may_answer() {
        let asked = Arc::new(AtomicU64::new(0));
        let count = Arc::clone(&asked);
        assert!(check(move || count.fetch_add(1, Ordering::SeqCst) == 1));
        assert_eq!(asked.load(Ordering::SeqCst), 2);
        assert!(!check(|| false));
    }
}
