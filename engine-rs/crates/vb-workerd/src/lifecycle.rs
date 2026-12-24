//! Boot/stop race (W4-4, review W4-4): the oracle breaks the boot wait the
//! moment a stop request arrives (`vm-instance.ts` — the TS `start()`
//! selects on `stopInProgress` and aborts the boot waits). The worker's
//! main task races `assembly.start()` against the stop latch; a stop wins
//! by running the same §5 stop ladder over the partially-started assembly.
//!
//! [`StopSignal`] is the first-wins latch shared by the RPC surface and the
//! signal forwarder (`notify_one` stores a permit, so a request racing the
//! waits is never lost).

use std::future::Future;

/// First-wins stop latch.
#[derive(Default)]
pub struct StopSignal {
    requested: std::sync::atomic::AtomicBool,
    notify: tokio::sync::Notify,
}

impl StopSignal {
    /// Request the stop (idempotent; the first request wins).
    pub fn request(&self) {
        if !self.requested.swap(true, std::sync::atomic::Ordering::SeqCst) {
            self.notify.notify_one();
        }
    }

    /// Whether a stop was requested.
    pub fn requested(&self) -> bool {
        self.requested.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Resolves once a stop is requested (a pre-requested stop resolves at
    /// once).
    pub async fn wait(&self) {
        if self.requested() {
            return;
        }
        self.notify.notified().await;
    }
}

/// The outcome of racing the boot future against the stop latch.
#[derive(Debug, PartialEq, Eq)]
pub enum StartRace {
    /// The boot future resolved first.
    Finished(Result<(), crate::assembly::BootFailure>),
    /// The stop request broke the boot wait first.
    StopRequested,
}

/// Race `start` against `stop`: the moment a stop arrives, return
/// [`StartRace::StopRequested`] instead of waiting for the boot to finish
/// (previously the worker deferred the stop by up to `BOOT_TIMEOUT`, and the
/// client recorded spurious stop-uncertainty).
pub async fn race_start_with_stop(
    start: impl Future<Output = Result<(), crate::assembly::BootFailure>>,
    stop: &StopSignal,
) -> StartRace {
    tokio::pin!(start);
    loop {
        tokio::select! {
            res = &mut start => return StartRace::Finished(res),
            _ = stop.wait() => return StartRace::StopRequested,
        }
    }
}
