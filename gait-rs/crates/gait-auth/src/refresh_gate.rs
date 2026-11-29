use std::future::pending;
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

/// The token request timeout, shared with sign-in's HTTP client.
const TOKEN_REQUEST_TIMEOUT_SECONDS: u64 = 15;
pub const TOKEN_REQUEST_TIMEOUT: Duration = Duration::from_secs(TOKEN_REQUEST_TIMEOUT_SECONDS);
/// The revoke timeout, shared with sign-in's revoke request.
const REVOKE_TIMEOUT_SECONDS: u64 = 5;
pub const REVOKE_TIMEOUT: Duration = Duration::from_secs(REVOKE_TIMEOUT_SECONDS);
const SAVE_MARGIN_SECONDS: u64 = 5;
/// How long an exiting host waits for a refresh to finish saving.
pub const EXIT_WAIT: Duration = Duration::from_secs(
    TOKEN_REQUEST_TIMEOUT_SECONDS + REVOKE_TIMEOUT_SECONDS + SAVE_MARGIN_SECONDS,
);

#[derive(Default)]
struct RefreshState {
    closed: bool,
    in_flight: usize,
}

/// Prevents refresh requests while a host is exiting, and tracks active ones.
#[derive(Default)]
pub struct RefreshGate {
    state: Mutex<RefreshState>,
}

impl RefreshGate {
    /// Returns the process-wide gate used by production sign-in.
    pub fn process() -> Arc<Self> {
        static PROCESS: OnceLock<Arc<RefreshGate>> = OnceLock::new();
        PROCESS.get_or_init(|| Arc::new(Self::default())).clone()
    }

    pub(crate) async fn begin(self: &Arc<Self>) -> RefreshPermit {
        {
            let mut state = self.state.lock().expect("refresh gate poisoned");
            if !state.closed {
                state.in_flight += 1;
                return RefreshPermit(self.clone());
            }
        }
        pending().await
    }

    /// Closes the gate and reports whether a refresh was active.
    pub fn close(&self) -> bool {
        let mut state = self.state.lock().expect("refresh gate poisoned");
        state.closed = true;
        state.in_flight != 0
    }

    /// Waits briefly for active refreshes so their rotated tokens can be saved.
    pub async fn drained(&self) {
        let _ = tokio::time::timeout(EXIT_WAIT, async {
            loop {
                if self.is_drained() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
    }

    /// Blocks until active refreshes finish or the exit wait expires.
    pub fn wait_drained(&self) {
        self.wait_drained_within(EXIT_WAIT);
    }

    fn wait_drained_within(&self, limit: Duration) {
        let deadline = Instant::now() + limit;
        while !self.is_drained() {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            thread::sleep((deadline - now).min(Duration::from_millis(20)));
        }
    }

    fn is_drained(&self) -> bool {
        self.state.lock().expect("refresh gate poisoned").in_flight == 0
    }
}

/// Keeps a refresh counted until its request and credential save finish.
pub(crate) struct RefreshPermit(Arc<RefreshGate>);

impl Drop for RefreshPermit {
    fn drop(&mut self) {
        let mut state = self.0.state.lock().expect("refresh gate poisoned");
        state.in_flight -= 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn close_reports_nothing_in_flight_when_idle() {
        assert!(!RefreshGate::default().close());
    }

    #[tokio::test]
    async fn a_permit_is_in_flight_until_dropped() {
        let gate = Arc::new(RefreshGate::default());
        let permit = gate.begin().await;
        assert!(gate.close());
        drop(permit);
        gate.wait_drained();
        assert!(!gate.close());
    }

    #[tokio::test]
    async fn no_permit_is_given_after_close() {
        let gate = Arc::new(RefreshGate::default());
        gate.close();
        assert!(tokio::time::timeout(Duration::from_millis(1), gate.begin())
            .await
            .is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn drained_gives_up_after_the_exit_wait() {
        let gate = Arc::new(RefreshGate::default());
        let _permit = gate.begin().await;
        let started = tokio::time::Instant::now();
        gate.drained().await;
        let elapsed = started.elapsed();
        assert!(elapsed >= EXIT_WAIT);
        assert!(elapsed < EXIT_WAIT + Duration::from_secs(1));
    }

    #[tokio::test]
    async fn wait_drained_returns_once_released() {
        let gate = Arc::new(RefreshGate::default());
        let permit = gate.begin().await;
        let started = Instant::now();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            drop(permit);
        });
        gate.wait_drained();
        let elapsed = started.elapsed();
        assert!(elapsed >= Duration::from_millis(50));
        assert!(elapsed < Duration::from_secs(5));
    }

    #[test]
    fn wait_drained_within_gives_up_at_its_limit() {
        let gate = Arc::new(RefreshGate::default());
        gate.state.lock().unwrap().in_flight = 1;
        let started = Instant::now();
        gate.wait_drained_within(Duration::from_millis(50));
        let elapsed = started.elapsed();
        assert!(elapsed >= Duration::from_millis(50));
    }
}
