//! win32 lock glue: bind the control pipe's FIRST instance (the per-VM
//! lock) through `vb-rpc-io`'s dedicated pipe thread, driving the oracle's
//! 10-round stale-rebind loop (`worker-main.ts:250-281`) over the pure
//! [`crate::lock::PipeLockOps`] seam.
//!
//! H-18 equivalence: the POSIX path needs an extra `worker.lock` flock because
//! a stale Unix socket is a filesystem entry that a racing worker can `unlink`
//! after a rival has rebound it. There is no such stale file here — a named
//! pipe vanishes with its server process — and `CreateNamedPipeW` with
//! `FILE_FLAG_FIRST_PIPE_INSTANCE` is itself an atomic, process-lifetime
//! exclusive claim on the pipe name (the handle closes on crash → the name is
//! released). So the "exactly one binder, loser never steals the winner"
//! guarantee H-18 adds on POSIX is already intrinsic to the win32 bind, and no
//! lock file is required. See the "Windows" note in `crate::lock`.
//!
//! Everything that touches a Windows API lives in tokio's safe
//! `named_pipe` wrapper on the pipe thread; this module only forwards
//! commands and interprets outcomes.

use vb_rpc_io::PipeServerThread;

use crate::lock::{bind_loop, LockError, PipeLockOps};

/// Bind `pipe_name` (e.g. `\\.\pipe\valencebox-<scope16>-worker`), i.e.
/// win the FIRST-instance race (`FILE_FLAG_FIRST_PIPE_INSTANCE`): a name
/// already held by a rival worker fails the create, the loop re-probes
/// liveness and retries up to 10 × 200 ms; a live probe refuses
/// immediately and an exhausted budget refuses too (never steal an
/// uncertain lock — OWN-02).
///
/// Returns the thread handle owning the bound instance. The caller keeps
/// it as the win32 lock handle (`LockedWorker::pipe`); the accept phase
/// starts later via [`PipeServerThread::serve`] (the oracle's
/// bind-first, then serve).
pub(crate) async fn acquire_pipe_lock(pipe_name: &str) -> Result<PipeServerThread, LockError> {
    let thread = PipeServerThread::spawn(pipe_name.to_string())?;
    let ops = ThreadOps { thread: &thread };
    bind_loop(&ops).await?;
    Ok(thread)
}

/// The real pipe effects, forwarded to the dedicated pipe thread (the only
/// place a named-pipe handle may be created and polled — IOCP driver
/// binding, see `vb-rpc-io/src/pipe.rs`).
struct ThreadOps<'a> {
    thread: &'a PipeServerThread,
}

impl PipeLockOps for ThreadOps<'_> {
    async fn try_create_first_instance(&self) -> std::io::Result<()> {
        self.thread.create_first_instance().await
    }
    async fn probe(&self) -> bool {
        // The pipe thread's probe keeps its client-open well under the
        // oracle's 250 ms window (the synchronous `CreateFileW` block is
        // bounded by the pipe's default ~50 ms timeout).
        self.thread.probe().await
    }
}
