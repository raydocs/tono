//! What to do after the connection stopped: when to try again, and whether
//! the same node's Hysteria 2 route is worth a try. The rules for the latter
//! are `tono-core`'s; this keeps track of the attempts.

use std::time::{Duration, Instant};

/// The pause before each further try. The last one repeats.
const PAUSES: [u64; 7] = [2, 5, 15, 30, 60, 120, 300];
/// While `tono-core` counts failures of one node's TCP route, to reach a
/// verdict soon.
const COUNTING: Duration = Duration::from_secs(1);

/// One dial, until it connected or stopped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Attempt {
    /// The route the user chose.
    pub chosen: String,
    /// The one dialed: the same, or that node's Hysteria 2 route.
    pub dialed: String,
}

#[derive(Default)]
pub struct Redial {
    /// Dialed, and not yet connected.
    pub pending: Option<Attempt>,
    /// When to try again.
    pub due: Option<Instant>,
    misses: usize,
    /// A request is on its way; what the helper says is about the last one.
    pub dialing: bool,
    /// Changes with every press of the user, so a try that began before it
    /// goes no further.
    pub turn: u64,
}

impl Redial {
    /// The user pressed connect or disconnect.
    pub fn pressed(&mut self) -> u64 {
        *self = Self {
            turn: self.turn + 1,
            ..Self::default()
        };
        self.turn
    }

    /// It is connected. Returns the attempt that did it.
    pub fn connected(&mut self) -> Option<Attempt> {
        self.misses = 0;
        self.due = None;
        self.pending.take()
    }

    /// It stopped. Returns the attempt that failed, the first time only.
    pub fn stopped(&mut self) -> Option<Attempt> {
        if self.due.is_some() {
            return None;
        }
        self.pending.take()
    }

    /// Plans the next try, unless one is planned.
    pub fn plan(&mut self, now: Instant, counting: bool) {
        if self.due.is_some() {
            return;
        }
        let pause = Duration::from_secs(PAUSES[self.misses.min(PAUSES.len() - 1)]);
        self.misses += 1;
        self.due = Some(now + if counting { pause.min(COUNTING) } else { pause });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn attempt() -> Attempt {
        Attempt {
            chosen: "A".to_owned(),
            dialed: "A".to_owned(),
        }
    }

    #[test]
    fn a_failure_counts_once_and_the_pauses_grow_until_it_connects() {
        let mut redial = Redial::default();
        let now = Instant::now();
        let mut pauses = Vec::new();
        for _ in 0..9 {
            redial.pending = Some(attempt());
            assert_eq!(redial.stopped(), Some(attempt()));
            redial.plan(now, false);
            assert_eq!(redial.stopped(), None, "seen again before the next try");
            pauses.push((redial.due.take().unwrap() - now).as_secs());
        }
        assert_eq!(pauses, [2, 5, 15, 30, 60, 120, 300, 300, 300]);
        redial.pending = Some(attempt());
        assert_eq!(redial.connected(), Some(attempt()));
        redial.plan(now, false);
        assert_eq!(redial.due, Some(now + Duration::from_secs(2)));
        redial.due = None;
        redial.plan(now, true);
        assert_eq!(redial.due, Some(now + COUNTING));
    }

    #[test]
    fn a_press_ends_what_was_planned() {
        let mut redial = Redial::default();
        redial.plan(Instant::now(), false);
        let before = redial.turn;
        assert_ne!(redial.pressed(), before);
        assert_eq!((redial.due, redial.misses), (None, 0));
    }
}
