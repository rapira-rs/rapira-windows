use std::cell::RefCell;
use std::io;
use std::marker::PhantomData;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use tokio::sync::watch;
use tracing::{error, warn};

use crate::pool::{Pool, now_millis};

const TICK: Duration = Duration::from_secs(1);
const GRACE: Duration = Duration::from_secs(5);

unsafe extern "C" {
    fn rapira_watchdog_register(slot: usize);
    fn rapira_watchdog_unregister(slot: usize);
    fn rapira_watchdog_interrupt(slot: usize);
    fn rapira_watchdog_clear(slot: usize);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Escalation {
    None,
    Interrupt,
    Blocked { all_blocked: bool },
}

enum Unit {
    Idle,
    Active(u64),
    Interrupted(Instant),
    Blocked,
}

impl Unit {
    fn interrupted(&self) -> bool {
        matches!(self, Self::Interrupted(_) | Self::Blocked)
    }

    /// Transitions the unit state, updates `blocked`, and returns true when an active interrupt clears.
    fn replace(&mut self, next: Self, blocked: &AtomicUsize) -> bool {
        if matches!(self, Self::Blocked) {
            blocked.fetch_sub(1, Relaxed);
        }
        let clear_interrupt = self.interrupted();
        *self = next;
        clear_interrupt
    }

    /// Updates `since` only when currently active; never clears interrupted or blocked state.
    fn refresh(&mut self, last_activity_ms: u64) {
        if let Self::Active(since) = self {
            *since = last_activity_ms;
        }
    }

    /// Evaluates deadline escalation at `(now_ms, now)` cleanly without side effects.
    fn check_deadline(
        &mut self,
        now_ms: u64,
        now: Instant,
        timeout: Duration,
        blocked: &AtomicUsize,
        total_workers: usize,
    ) -> Escalation {
        match *self {
            Self::Active(since)
                if Duration::from_millis(now_ms.saturating_sub(since)) >= timeout =>
            {
                *self = Self::Interrupted(now);
                Escalation::Interrupt
            }
            Self::Interrupted(at) if now.saturating_duration_since(at) >= GRACE => {
                *self = Self::Blocked;
                let all_blocked = blocked.fetch_add(1, Relaxed) + 1 == total_workers;
                Escalation::Blocked { all_blocked }
            }
            _ => Escalation::None,
        }
    }
}

struct Worker {
    pool: Arc<Pool>,
    index: usize,
    slot_id: usize,
    timeout: Duration,
    thread: thread::Thread,
    wake: watch::Sender<bool>,
    unit: Unit,
}

type Slot = Arc<Mutex<Worker>>;
static NEXT_SLOT: AtomicUsize = AtomicUsize::new(0);
static WORKERS: Mutex<Vec<Slot>> = Mutex::new(Vec::new());
thread_local! {
    static LOCAL: RefCell<Option<Slot>> = const { RefCell::new(None) };
}

/// Guard pinning registration to the PHP worker thread until teardown.
#[must_use]
pub(crate) struct Guard {
    slot_id: Option<usize>,
    thread: PhantomData<Rc<()>>,
}

/// Registers this PHP worker thread with the watchdog when `timeout` is nonzero.
/// # Safety
/// Call once after `rapira_thread_start` and drop the guard before `rapira_thread_end`.
pub(crate) unsafe fn enter(pool: Arc<Pool>, index: usize, timeout: Duration) -> Guard {
    let slot_id = if !timeout.is_zero() {
        let slot_id = NEXT_SLOT.fetch_add(1, Relaxed);
        // SAFETY: Called on an initialized PHP worker thread after `rapira_thread_start`.
        unsafe { rapira_watchdog_register(slot_id) };
        let slot = Arc::new(Mutex::new(Worker {
            pool,
            index,
            slot_id,
            timeout,
            thread: thread::current(),
            wake: watch::Sender::new(false),
            unit: Unit::Idle,
        }));
        WORKERS.lock().unwrap().push(slot.clone());
        LOCAL.set(Some(slot));
        Some(slot_id)
    } else {
        None
    };
    Guard {
        slot_id,
        thread: PhantomData,
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        clear();
        if let Some(slot) = LOCAL.take() {
            // Wait for any active watchdog tick to release `WORKERS` before unregistering globals.
            WORKERS.lock().unwrap().retain(|s| !Arc::ptr_eq(s, &slot));
        }
        if let Some(slot_id) = self.slot_id {
            // SAFETY: `slot_id` is removed from `WORKERS` and still runs before `rapira_thread_end`.
            unsafe { rapira_watchdog_unregister(slot_id) };
        }
    }
}

pub(crate) fn arm(last_activity_ms: u64) {
    set_unit(Unit::Active(last_activity_ms));
}

/// Extends an active watchdog deadline on multi-unit progress without clearing pending interrupts.
pub(crate) fn refresh(last_activity_ms: u64) {
    LOCAL.with_borrow(|slot| {
        if let Some(slot) = slot {
            slot.lock().unwrap().unit.refresh(last_activity_ms);
        }
    });
}

pub(crate) fn clear() {
    set_unit(Unit::Idle);
}

pub(crate) fn wake() -> Option<watch::Receiver<bool>> {
    LOCAL.with_borrow(|slot| Some(slot.as_ref()?.lock().unwrap().wake.subscribe()))
}

fn set_unit(unit: Unit) {
    LOCAL.with_borrow(|slot| {
        if let Some(slot) = slot {
            let mut guard = slot.lock().unwrap();
            let worker = &mut *guard;
            if worker.unit.replace(unit, &worker.pool.blocked) {
                // SAFETY: `worker.slot_id` belongs to this live PHP thread.
                unsafe { rapira_watchdog_clear(worker.slot_id) };
                worker.wake.send_replace(false);
            }
        }
    });
}

impl Worker {
    fn tick(&mut self) {
        let (pool, index, timeout) = (self.pool.name, self.index, self.timeout);
        match self.unit.check_deadline(
            now_millis(),
            Instant::now(),
            timeout,
            &self.pool.blocked,
            self.pool.workers.len(),
        ) {
            Escalation::None => {}
            Escalation::Interrupt => {
                // SAFETY: `WORKERS` holds `self` live while this tick invokes the interrupt.
                unsafe { rapira_watchdog_interrupt(self.slot_id) };
                self.wake.send_replace(true);
                self.thread.unpark();
                warn!(target: "rapira", "{pool}.pool.request_terminate_timeout_secs exceeded on worker {index} ({timeout:?}); interrupting the request");
            }
            Escalation::Blocked { all_blocked } => {
                error!(target: "rapira", "{pool} worker {index} is blocked {GRACE:?} after its interrupt; the unit will end when its native call returns");
                if all_blocked {
                    error!(target: "rapira", "every worker of pool {pool} is blocked; exiting with code 124");
                    crate::exit::exit(124);
                }
            }
        }
    }
}

pub(crate) struct Watchdog {
    state: Arc<(Mutex<bool>, Condvar)>,
    thread: Option<JoinHandle<()>>,
}

/// Starts the background watchdog thread when at least one pool sets a request timeout.
pub(crate) fn start() -> io::Result<Watchdog> {
    let state = Arc::new((Mutex::new(false), Condvar::new()));
    let worker_state = Arc::clone(&state);
    let thread = thread::Builder::new()
        .name("rapira-watchdog".into())
        .spawn(move || {
            let (lock, cvar) = &*worker_state;
            loop {
                {
                    let guard = lock.lock().unwrap();
                    let (guard, _) = cvar
                        .wait_timeout_while(guard, TICK, |stopped| !*stopped)
                        .unwrap();
                    if *guard {
                        return;
                    }
                }
                for slot in &*WORKERS.lock().unwrap() {
                    if *lock.lock().unwrap() {
                        return;
                    }
                    slot.lock().unwrap().tick();
                }
            }
        })?;
    Ok(Watchdog {
        state,
        thread: Some(thread),
    })
}

impl Drop for Watchdog {
    fn drop(&mut self) {
        {
            let mut stopped = self.state.0.lock().unwrap();
            *stopped = true;
        }
        self.state.1.notify_all();
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            error!(target: "rapira", "watchdog thread panicked");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watchdog_unit_escalation_and_recovery() {
        enum Start {
            Idle,
            Active(u64),
            InterruptedAgo(Duration),
            Blocked,
        }
        struct Case {
            name: &'static str,
            start: Start,
            now_ms: u64,
            timeout: Duration,
            initial_blocked: usize,
            total_workers: usize,
            want_escalation: Escalation,
            want_blocked_after_tick: usize,
            want_clear_on_idle: bool,
            want_blocked_after_idle: usize,
        }
        let cases = [
            Case {
                name: "idle worker never escalates",
                start: Start::Idle,
                now_ms: 10_000,
                timeout: Duration::from_secs(2),
                initial_blocked: 0,
                total_workers: 2,
                want_escalation: Escalation::None,
                want_blocked_after_tick: 0,
                want_clear_on_idle: false,
                want_blocked_after_idle: 0,
            },
            Case {
                name: "active worker below timeout stays active",
                start: Start::Active(1_000),
                now_ms: 2_999,
                timeout: Duration::from_secs(2),
                initial_blocked: 0,
                total_workers: 2,
                want_escalation: Escalation::None,
                want_blocked_after_tick: 0,
                want_clear_on_idle: false,
                want_blocked_after_idle: 0,
            },
            Case {
                name: "active worker at timeout interrupts and requires clear on recovery",
                start: Start::Active(1_000),
                now_ms: 3_000,
                timeout: Duration::from_secs(2),
                initial_blocked: 0,
                total_workers: 2,
                want_escalation: Escalation::Interrupt,
                want_blocked_after_tick: 0,
                want_clear_on_idle: true,
                want_blocked_after_idle: 0,
            },
            Case {
                name: "interrupted worker before grace period stays interrupted",
                start: Start::InterruptedAgo(GRACE - Duration::from_millis(1)),
                now_ms: 10_000,
                timeout: Duration::from_secs(2),
                initial_blocked: 0,
                total_workers: 2,
                want_escalation: Escalation::None,
                want_blocked_after_tick: 0,
                want_clear_on_idle: true,
                want_blocked_after_idle: 0,
            },
            Case {
                name: "interrupted worker past grace marks blocked without all_blocked when peers remain",
                start: Start::InterruptedAgo(GRACE),
                now_ms: 10_000,
                timeout: Duration::from_secs(2),
                initial_blocked: 0,
                total_workers: 2,
                want_escalation: Escalation::Blocked { all_blocked: false },
                want_blocked_after_tick: 1,
                want_clear_on_idle: true,
                want_blocked_after_idle: 0,
            },
            Case {
                name: "last interrupted worker past grace triggers all_blocked",
                start: Start::InterruptedAgo(GRACE),
                now_ms: 10_000,
                timeout: Duration::from_secs(2),
                initial_blocked: 1,
                total_workers: 2,
                want_escalation: Escalation::Blocked { all_blocked: true },
                want_blocked_after_tick: 2,
                want_clear_on_idle: true,
                want_blocked_after_idle: 1,
            },
            Case {
                name: "already blocked worker does not increment blocked count again",
                start: Start::Blocked,
                now_ms: 10_000,
                timeout: Duration::from_secs(2),
                initial_blocked: 1,
                total_workers: 2,
                want_escalation: Escalation::None,
                want_blocked_after_tick: 1,
                want_clear_on_idle: true,
                want_blocked_after_idle: 0,
            },
        ];

        let t0 = Instant::now();
        for case in cases {
            let blocked = AtomicUsize::new(case.initial_blocked);
            let (mut unit, tick_now) = match case.start {
                Start::Idle => (Unit::Idle, t0),
                Start::Active(since) => (Unit::Active(since), t0),
                Start::InterruptedAgo(elapsed) => (Unit::Interrupted(t0), t0 + elapsed),
                Start::Blocked => (Unit::Blocked, t0),
            };
            let got = unit.check_deadline(
                case.now_ms,
                tick_now,
                case.timeout,
                &blocked,
                case.total_workers,
            );
            assert_eq!(got, case.want_escalation, "{}", case.name);
            assert_eq!(
                blocked.load(Relaxed),
                case.want_blocked_after_tick,
                "{}",
                case.name
            );
            let cleared = unit.replace(Unit::Idle, &blocked);
            assert_eq!(cleared, case.want_clear_on_idle, "{}", case.name);
            assert_eq!(
                blocked.load(Relaxed),
                case.want_blocked_after_idle,
                "{}",
                case.name
            );
        }
    }

    #[test]
    fn refresh_extends_only_active_units_and_keeps_interrupts() {
        let t0 = Instant::now();
        let blocked = AtomicUsize::new(0);

        let mut active = Unit::Active(1_000);
        active.refresh(2_500);
        assert_eq!(
            active.check_deadline(4_000, t0, Duration::from_secs(2), &blocked, 1),
            Escalation::None,
            "refreshed active unit should not time out before new deadline"
        );
        assert_eq!(
            active.check_deadline(4_500, t0, Duration::from_secs(2), &blocked, 1),
            Escalation::Interrupt,
            "refreshed active unit should time out at new deadline"
        );

        let mut interrupted = Unit::Interrupted(t0);
        interrupted.refresh(9_999);
        assert!(interrupted.interrupted());
        assert_eq!(
            interrupted.check_deadline(9_999, t0 + GRACE, Duration::from_secs(2), &blocked, 2),
            Escalation::Blocked { all_blocked: false },
            "refresh must not clear an interrupted unit"
        );

        let mut stuck = Unit::Blocked;
        stuck.refresh(9_999);
        assert!(stuck.interrupted());

        let mut idle = Unit::Idle;
        idle.refresh(9_999);
        assert_eq!(
            idle.check_deadline(99_999, t0, Duration::from_secs(1), &blocked, 1),
            Escalation::None
        );
    }
}
