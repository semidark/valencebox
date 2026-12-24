# H2 re-run — davfs2 mounts the native Rust share WITHOUT the OPTIONS shim

**Date:** 2026-12-24 · **Engine commit:** `c76f6c9` + uncommitted OPTIONS fix (`vb-share-http` `response.rs` + `tests/e2e.rs`, applied as `/tmp/opencode/options.patch`)
**Host:** Ubuntu 24.04, KVM · **Closes:** the shim caveat of `EVIDENCE-2026-12-24-h2.md` §2/§6.1.

**Result in one line:** with the OPTIONS fix, davfs2 1.7.0 mounts `/host-workspace`
natively on the **first attempt** (no shim, no retry loop), workspace-sync/unison run
green, and host→guest propagation of a new file in an existing dir and a file in a
new dir landed in **≈ 2.0 s** each. All four checks PASS.

## 1. Setup

| Item | Value |
|---|---|
| Worktree | `/tmp/opencode/wt-h2b` @ `c76f6c9` (detached; left in place) |
| Patch | `git -C <main> diff -- engine-rs/crates/vb-share-http` applied cleanly (only `response.rs` + `tests/e2e.rs` modified; no untracked files in the crate) |
| Built artifacts | symlinks: `sandbox/resources/qemu/linux` → main tree, `sandbox/images` → main tree (read-only; base import copies into scratch) |
| Build | `cargo build -p vb-bin -p vb-workerd` (debug, `Finished in 9.88s`) |
| Scratch | state `/tmp/opencode/h2b-scratch/state`, runtime `…/runtime`, host workspace `…/workspace` — disposable, removed after |
| Config | `<state>/sandbox.config.json` = `{"accel":"kvm"}`; paths via `VALENCEBOX_STATE_DIR/RUNTIME_DIR/RESOURCES_ROOT/IMAGES_ROOT` env (`vb-bin` resolves images next to the exe by default) |
| VM | `vb create h2bobs --workspace … --yes` (base `4ca4c155f1f2`, same as H2) 17:39:09; `vb start` 17:39:15+01:00 |
| Boot (worker.log, UTC) | worker up 16:39:15 → spawn 16:39:15.6 → qmp 16:39:15.9 → muxHello/login 16:39:23.8 (**≈ 8.1 s**) |
| Guest access | plain `ssh` with `ProxyCommand='<wt>/vb-bin __sshbridge h2bobs ssh'` + env (per H2 §1) |
| Clock skew host↔guest | ≈ 79 ms (guest ahead; `date +%s.%N` both sides) |

`vb ls` listed the pre-existing `mytestvm` QEMU as `foreign qemu (no vm dir)`
(different state dir) — never touched. Live registry untouched.

## 2. (a) davfs2 native mount — PASS

`workspace-sync.service` uses `PrivateMounts=yes`, so the mount lives in the
service mount namespace (invisible in the login namespace — check via
`nsenter -t $(systemctl show -p MainPID --value workspace-sync) -m`):

```
http://127.0.0.1:8081/ /host-workspace fuse rw,nosuid,nodev,relatime,user_id=0,group_id=0,allow_other,max_read=16384 0 0
```

`/host-workspace` listing: `existingdir  lost+found  rootfile.txt` (seed content
visible; `lost+found` is the davfs2 cache artifact per H2 §6.4).
Journal shows exactly **one** `mount.davfs` invocation (16:39:22, first attempt
after boot) — no retry loop, no StartLimitBurst (the H2 §2 failure signature).
No shim of any kind was started in the guest.

## 3. (b) services — PASS

`workspace-sync.service` active/running (cgroup: `workspace-sync.sh` pid 403,
resident `mount.davfs` pid 440, `unison … -repeat 2` pid 446);
`valencebox-mux.service` active; `mount-share.service` exited cleanly.
unison initial pass propagated the seed; 48 idle passes logged
"Nothing to do" — no §7.5 freeze signature.
(`pty-daemon.service` failed at boot → `is-system-running: degraded`; unrelated
to the sync path, not exercised here.)

## 4. (c) host→guest propagation — PASS (one round)

Writes on host at 1798130469.20–.21 (17:41:09+01:00); guest-side watcher (0.2 s
poll) recorded guest epoch when content matched; latency = detection − write − skew.

| # | Change (host) | Guest detection (epoch) | Latency | Verdict |
|---|---|---|---|---|
| a | `existingdir/h2ba.txt` created (file in EXISTING dir) | 1798130471.310 | **2.03 s** | **PASS** |
| b | `h2bnewdir/h2bb.txt` created (file in NEW dir) | 1798130471.314 | **2.03 s** | **PASS** |

unison log: `Synchronization complete at 16:41:11 (2 items transferred)`; both
files byte-verified in guest `/workspace`. Both inside the §7.5 design bound
(~2 s heartbeat + ~2 s unison repeat + 0.2 s poll granularity).

## 5. (d) OPTIONS response — PASS

Same server instance the guest reaches via the mux relay (worker pid 2706622,
share listener `127.0.0.1:42415`; the other listener `:34331` is the egress
proxy, 407 on OPTIONS). **Host-side probe:**

```
HTTP/1.1 200 OK
Connection: keep-alive
Cache-Control: max-age=604800
Date: Thu, 24 Dec 2026 16:40:46 GMT
Allow: OPTIONS, GET, HEAD, POST, PUT, DELETE, COPY, MOVE, MKCOL, PROPFIND, PROPPATCH
DAV: 1, 3
Content-Length: 0
```

**Guest-side probe** (`curl -X OPTIONS http://127.0.0.1:8081/` inside the guest,
i.e. through the mux relay — the exact davfs2 path): byte-identical header set
(Date 16:40:54). The successful davfs2 mount is itself end-to-end proof the guest
received `DAV: 1, 3` (neon `dav_get_class` gate).

## 6. Verdict

The OPTIONS fix (oracle parity: `DAV: 1, 3`, `Allow` without LOCK/UNLOCK,
`Cache-Control: max-age=604800`, `Date`, auth-exempt) removes the H2 §2 blocker:
**the native Rust share server now supports the full guest sync path with no shim.**

## 7. Caveats & cleanup

1. Single boot, Linux/KVM x86-64, same guest image as H2 (davfs2 conf
   `dir_refresh 1`/`file_refresh 1`); one propagation round (H2 ran two).
2. Latencies include 0.2 s poll granularity and ≈ 79 ms skew.
3. `vb ls`/registry isolation as in H2 §1; `~/.local/share/valencebox` untouched.
4. Worktree left at `/tmp/opencode/wt-h2b` (patch applied, built binaries,
   read-only symlinks). VM `h2bobs` stopped (`vb stop`) + `vb rm --yes`;
   `/tmp/opencode/h2b-scratch` removed; no QEMU/workerd processes left for `h2bobs`.
