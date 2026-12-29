//! §3 QEMU child abstraction: the assembly never holds the child directly.
//!
//! The oracle (`vm-instance.ts`) broadcasts one QEMU exit to many waiters
//! (`qemuExitWaiters`: the boot abort, the stop ladder's `awaitQemuExit`,
//! the failure classifier). This module reproduces that with a supervisor
//! task: it owns the [`QemuProcess`], publishes the exit on a watch channel
//! (every holder sees it, in any arrival order), and serializes `force_stop`
//! against the exit wait (the oracle's `killRequested` flag).
//!
//! The trait exists so integration tests inject the `vb-workerd-testkit`
//! fake without a real QEMU, while `vb-bin` injects the real
//! [`vb_qemu_proc::QemuChild`].

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use tokio::sync::{mpsc, watch};

/// One process death: exactly the fields the oracle reads (`code`, `signal`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChildExit {
    /// Exit code (`None` when killed by a signal).
    pub code: Option<i32>,
    /// Terminating signal number (`None` on clean exit).
    pub signal: Option<i32>,
}

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// The QEMU child as the assembly sees it. `Send` so the supervisor can own
/// it on the worker runtime; the real impl is `vb_qemu_proc::QemuChild`.
pub trait QemuProcess: Send {
    /// Whether the process is still running (cheap reap check; `&mut`
    /// because the real child reaps via `try_wait`).
    fn running(&mut self) -> bool;
    /// Wait until the process exits (already-exited children resolve now).
    fn wait_exit(&mut self) -> BoxFuture<'_, ChildExit>;
    /// Force-kill (group-escalating on the real child) and report the exit.
    fn force_stop(&mut self) -> BoxFuture<'_, ChildExit>;
}

/// Adapter making the real `vb-qemu-proc` child a [`QemuProcess`].
pub struct ProcChild(pub vb_qemu_proc::QemuChild);

impl QemuProcess for ProcChild {
    fn running(&mut self) -> bool {
        self.0.running()
    }

    fn wait_exit(&mut self) -> BoxFuture<'_, ChildExit> {
        Box::pin(async move {
            let info = self.0.exited().await;
            ChildExit {
                code: info.code,
                signal: info.signal,
            }
        })
    }

    fn force_stop(&mut self) -> BoxFuture<'_, ChildExit> {
        Box::pin(async move {
            let info = self.0.force_stop().await;
            ChildExit {
                code: info.code,
                signal: info.signal,
            }
        })
    }
}

enum ChildCmd {
    ForceStop(tokio::sync::oneshot::Sender<ChildExit>),
}

/// Death-poll interval of the supervisor. The real child's `running()` is a
/// non-blocking `try_wait`, so this only bounds exit-detection latency
/// (the oracle is event-driven; 25 ms is invisible against a 120 s boot
/// budget and the fake resolves immediately once its flag flips).
const POLL: Duration = Duration::from_millis(25);

/// Cloneable handle to the child supervisor. All reads are lock-free
/// snapshots of the published exit; `force_stop` is idempotent.
#[derive(Clone)]
pub struct ChildHandle {
    cmd_tx: mpsc::UnboundedSender<ChildCmd>,
    exit_rx: watch::Receiver<Option<ChildExit>>,
}

impl ChildHandle {
    /// Spawn the supervisor owning `child` on the current runtime.
    pub fn spawn(child: Box<dyn QemuProcess>) -> ChildHandle {
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
        let (exit_tx, exit_rx) = watch::channel(None);
        let mut task_exit_rx = exit_rx.clone();
        tokio::spawn(async move {
            let mut child = child;
            let mut ticker = tokio::time::interval(POLL);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = ticker.tick(), if task_exit_rx.borrow().is_none() => {
                        if !child.running() {
                            let exit = child.wait_exit().await;
                            exit_tx.send_replace(Some(exit));
                        }
                    }
                    cmd = cmd_rx.recv() => match cmd {
                        Some(ChildCmd::ForceStop(reply)) => {
                            // Copy the snapshot out before awaiting (the
                            // watch guard is `!Send`).
                            let current = *task_exit_rx.borrow_and_update();
                            let exit = match current {
                                Some(e) => e,
                                None => child.force_stop().await,
                            };
                            exit_tx.send_replace(Some(exit));
                            let _ = reply.send(exit);
                        }
                        None => {
                            // Every handle dropped: reap once so the OS
                            // never sees a zombie, then retire.
                            while child.running() {
                                tokio::time::sleep(POLL).await;
                            }
                            let exit = child.wait_exit().await;
                            exit_tx.send_replace(Some(exit));
                            break;
                        }
                    }
                }
            }
        });
        ChildHandle { cmd_tx, exit_rx }
    }

    /// The recorded exit, if the child has died.
    #[must_use]
    pub fn exit(&self) -> Option<ChildExit> {
        *self.exit_rx.borrow()
    }

    /// Whether the child is still alive (no exit recorded yet).
    #[must_use]
    pub fn running(&self) -> bool {
        self.exit_rx.borrow().is_none()
    }

    /// Await the death, up to `timeout`; `None` on timeout.
    pub async fn wait_exit(&self, timeout: Duration) -> Option<ChildExit> {
        if let Some(exit) = self.exit() {
            return Some(exit);
        }
        let mut rx = self.exit_rx.clone();
        // R2-M08: `changed()` (not `wait_for` — the watch `Ref` guard it
        // hands back is not `Send` and needed discarding before any
        // await anyway). Neither version may fast-fail on a closed
        // channel: the supervisor retiring without publishing (all
        // handles dropped, aborted task) used to spin the caller's wait
        // loop at 100% CPU.
        let outcome = tokio::time::timeout(timeout, rx.changed()).await;
        if let Ok(Ok(())) = outcome.as_ref() {
            return self.exit();
        }
        if outcome.is_ok() {
            // The watch closed with no exit published: nothing will ever
            // publish. Gap the closed channel with a full-slice sleep so
            // the call still honors `timeout` (`None` on expiry; the
            // caller re-checks and re-slices) but can never fast-fail.
            tokio::time::sleep(timeout).await;
        }
        None
    }

    /// Force-kill and await the exit (the oracle's `forceStop` + final wait).
    pub async fn force_stop(&self) -> ChildExit {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let _ = self.cmd_tx.send(ChildCmd::ForceStop(tx));
        rx.await.unwrap_or(ChildExit {
            code: None,
            signal: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    /// Scripted child: dies when the shared flag drops (or on force-stop).
    struct Scripted {
        alive: Arc<AtomicBool>,
        exit: ChildExit,
    }

    impl Scripted {
        fn new(exit: ChildExit) -> (Self, Arc<AtomicBool>) {
            let flag = Arc::new(AtomicBool::new(true));
            (
                Scripted {
                    alive: Arc::clone(&flag),
                    exit,
                },
                flag,
            )
        }
    }

    impl QemuProcess for Scripted {
        fn running(&mut self) -> bool {
            self.alive.load(Ordering::SeqCst)
        }

        fn wait_exit(&mut self) -> BoxFuture<'_, ChildExit> {
            let flag = Arc::clone(&self.alive);
            let exit = self.exit;
            Box::pin(async move {
                while flag.load(Ordering::SeqCst) {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                exit
            })
        }

        fn force_stop(&mut self) -> BoxFuture<'_, ChildExit> {
            let flag = Arc::clone(&self.alive);
            let exit = self.exit;
            Box::pin(async move {
                flag.store(false, Ordering::SeqCst);
                exit
            })
        }
    }

    #[tokio::test]
    async fn exit_broadcast_reaches_every_waiter() {
        let (child, flag) = Scripted::new(ChildExit {
            code: Some(3),
            signal: None,
        });
        let handle = ChildHandle::spawn(Box::new(child));
        assert!(handle.running());
        // Two concurrent waiters (boot abort + stop ladder shape).
        let a = tokio::spawn({
            let h = handle.clone();
            async move { h.wait_exit(Duration::from_secs(5)).await }
        });
        let b = handle.wait_exit(Duration::from_secs(5));
        flag.store(false, Ordering::SeqCst);
        assert_eq!(
            a.await.unwrap(),
            Some(ChildExit { code: Some(3), signal: None })
        );
        assert_eq!(b.await, Some(ChildExit { code: Some(3), signal: None }));
        assert!(!handle.running());
    }

    #[tokio::test]
    async fn force_stop_is_idempotent_and_wakes_waiters() {
        let (child, _flag) = Scripted::new(ChildExit {
            code: None,
            signal: Some(9),
        });
        let handle = ChildHandle::spawn(Box::new(child));
        let first = handle.force_stop().await;
        let second = handle.force_stop().await;
        assert_eq!(first, second);
        assert_eq!(second.signal, Some(9));
        assert_eq!(
            handle.wait_exit(Duration::from_millis(50)).await,
            Some(ChildExit { code: None, signal: Some(9) })
        );
    }

    #[tokio::test]
    async fn wait_exit_times_out_while_alive() {
        let (child, _flag) = Scripted::new(ChildExit {
            code: Some(0),
            signal: None,
        });
        let handle = ChildHandle::spawn(Box::new(child));
        assert_eq!(handle.wait_exit(Duration::from_millis(30)).await, None);
        assert!(handle.running());
    }

    /// R2-M08 regression: a supervisor that died without publishing (its
    /// `watch::Sender` dropped — aborted task) must not make `wait_exit`
    /// busy-loop. Pre-fix, a closed watch resolves `wait_for` immediately,
    /// so `wait_exit` returned `None` in microseconds — the caller's wait
    /// loop (`VmAssembly::wait_child_exit`) spun at 100% CPU forever.
    /// Post-fix the closed channel sleeps out the slice before returning
    /// `None` (the contract is preserved: `None` on expiry, bounded CPU).
    ///
    /// Note the explicit `drop(exit_tx)`: a `let` binding lives until the
    /// end of the enclosing scope, so just binding the sender (even as
    /// `_exit_tx`) would keep the channel OPEN for the whole test — the
    /// wait would then be bounded by the outer timeout either way and the
    /// test could not distinguish the fast-fail from the fix.
    #[tokio::test]
    async fn closed_supervisor_watch_sleeps_out_the_slice_instead_of_hot_spinning() {
        // No supervisor: the sender is dropped immediately, the child
        // never dies (nothing will ever publish an exit).
        let (cmd_tx, _cmd_rx) = mpsc::unbounded_channel::<ChildCmd>();
        let (exit_tx, exit_rx) = watch::channel(None::<ChildExit>);
        drop(exit_tx);
        let handle = ChildHandle { cmd_tx, exit_rx };
        let slice = Duration::from_millis(50);
        let started = std::time::Instant::now();
        let exit = handle.wait_exit(slice).await;
        assert_eq!(exit, None, "no exit can ever be published");
        assert!(
            started.elapsed() >= slice / 2,
            "a closed watch must not fast-fail: wait_exit returned after {:?}",
            started.elapsed()
        );
    }
}
