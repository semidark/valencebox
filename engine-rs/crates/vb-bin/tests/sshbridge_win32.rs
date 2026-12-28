//! Cross-crate pin for the win32 `__sshbridge` forward consumer:
//! `vb_bin::transport::forward_scope_hex16` must stay byte-identical to the
//! worker's private `forward_scope_hex16` (`vb-workerd/src/assembly.rs`)
//! and its lock twin (`vb-workerd/src/lock.rs::pipe_scope_hex16`). Both
//! worker copies are private (and the worker crate is not a lib-importable
//! surface for this), so the worker's unit-test vectors are pinned here to
//! keep the crates in lockstep (ADDR-01; one vector re-derived with a
//! neutral path — see the test). The pipe-name composition
//! mirrors `vb_forwards::name::forward_named_pipe_name` (not a vb-bin
//! dependency) and is pinned against its documented shape.
//!
//! These run on every host platform: the derivation is pure string math and
//! `Path::display` on a backslash-containing string is byte-identical on
//! unix, so the win32 vectors verify here without a Windows host.

use std::path::Path;

use vb_bin::transport::{forward_pipe_address, forward_scope_hex16};

#[test]
fn addr01_scope_digest_matches_worker_vectors() {
    // Vectors 1-2 copied verbatim from `vb-workerd/src/lock.rs::tests`
    // (pinned there against
    // `python3 -c 'import hashlib;
    //  print(hashlib.sha256(s.lower().encode()).hexdigest()[:16])'`).
    assert_eq!(
        forward_scope_hex16(Path::new(r"c:\state\runtime\vm-1")),
        "81a601f9fea1bd72"
    );
    // Lowercasing happens BEFORE the hash (win32 dirs are case-insensitive;
    // the oracle lowercases the whole runtime dir).
    assert_eq!(
        forward_scope_hex16(Path::new(r"C:\State\Runtime\Vm-1")),
        "81a601f9fea1bd72"
    );
    // Vector 3: same derivation, neutral path (the worker twin at
    // `vb-workerd/src/lock.rs` still carries the original personal-path
    // vector — flagged for P21 to neutralize there in lockstep).
    assert_eq!(
        forward_scope_hex16(Path::new(
            r"c:\users\dev\appdata\roaming\valencebox\runtime\vm-42"
        )),
        "abb371b931da395f"
    );
}

#[test]
fn forward_pipe_address_composition_matches_worker() {
    // `\\.\pipe\valencebox-<scope16>-<name>` — the worker's
    // `forward_named_pipe_name(&scope, fwd)` composition with the forward
    // name (`ssh` for the default SSH forward, `fwd-<port>` otherwise).
    assert_eq!(
        forward_pipe_address(Path::new(r"c:\state\runtime\vm-1"), "ssh"),
        r"\\.\pipe\valencebox-81a601f9fea1bd72-ssh"
    );
    assert_eq!(
        forward_pipe_address(Path::new(r"C:\State\Runtime\Vm-1"), "fwd-8080"),
        r"\\.\pipe\valencebox-81a601f9fea1bd72-fwd-8080"
    );
}
