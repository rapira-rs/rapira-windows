use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex};

/// Process-wide coordinator ensuring one worker resets OPcache per reload generation while peers wait.
#[derive(Default)]
pub(crate) struct OpcacheCoordinator {
    sent: AtomicU64,
    reset: AtomicU64,
    resetting: Mutex<bool>,
    reset_done: Condvar,
}

impl OpcacheCoordinator {
    pub(crate) fn request_reset(&self) {
        self.sent.fetch_add(1, Ordering::Release);
    }

    fn reset_due(&self) -> Option<u64> {
        let sent = self.sent.load(Ordering::Acquire);
        (sent > self.reset.load(Ordering::Acquire)).then_some(sent)
    }

    /// Claims the next pending OPcache reset generation while serializing concurrent resets.
    pub(crate) fn claim_reset(&self) -> Option<u64> {
        self.reset_due()?;
        let mut active = self
            .reset_done
            .wait_while(self.resetting.lock().unwrap(), |active| *active)
            .unwrap();
        let sent = self.reset_due()?;
        *active = true;
        Some(sent)
    }

    /// Completes an OPcache reset; a failed request keeps the generation pending.
    pub(crate) fn finish_reset(&self, sent: u64, started: bool) {
        let mut active = self.resetting.lock().unwrap();
        if started {
            self.reset.store(sent, Ordering::Release);
        }
        *active = false;
        self.reset_done.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opcache_coordinator_serializes_resets_and_retries_failures() {
        struct Case {
            name: &'static str,
            first_started: bool,
            want_second_claim: bool,
        }
        let cases = [
            Case {
                name: "successful reset satisfies pending generation for later callers",
                first_started: true,
                want_second_claim: false,
            },
            Case {
                name: "failed reset leaves generation pending for next worker",
                first_started: false,
                want_second_claim: true,
            },
        ];
        for case in cases {
            let coord = OpcacheCoordinator::default();
            assert_eq!(coord.claim_reset(), None, "{}", case.name);
            coord.request_reset();
            let sent = coord.claim_reset().expect("first claim");
            assert_eq!(sent, 1, "{}", case.name);
            coord.finish_reset(sent, case.first_started);
            assert_eq!(
                coord.claim_reset().is_some(),
                case.want_second_claim,
                "{}",
                case.name
            );
            if case.want_second_claim {
                coord.finish_reset(sent, true);
            }
        }
    }
}
