# vb-qemu-img

Adapter for the **staged `qemu-img` binary** — the M1 Rust port of the TS
oracle's `Registry` subprocess surface (`sandbox/src/core/registry.ts`):

| Method | Oracle | Command |
|---|---|---|
| `info(path)` | `Registry.imageInfo` | `qemu-img info --output=json --force-share <file>` |
| `create_overlay(overlay, backing)` | registry create calls | `qemu-img create -f qcow2 -F qcow2 -b <backing> <overlay>` |
| `check(path)` / `check_report(path)` | `Registry.checkOverlay` + `uncleanStartBlock` | `qemu-img check <file>` |

`check` maps exit codes onto `CheckOutcome` for the dirty-overlay gate
(NET-R1): `0` → `Clean`, `1` → `Unclean` (the `vb start` refusal signal),
`2` → `Unfixable`, anything else (leaked clusters `3`, unsupported format
`63`, signal death, exit-0-without-marker) → `Error`. Everything except
`Clean` blocks a start after an unclean shutdown, matching the oracle's
`clean: false`. Two conflations are documented in `src/check.rs` (exit 1
also covers unopenable files; exit 3 leaks) — both fail closed.

## Boundaries

- **Injected binary, never `$PATH`.** `QemuImg::new(binary)` takes the path
  of the staged binary; callers resolve it with
  `vb_paths::Paths::qemuImgPath` (staged-only, typed throw when missing —
  "bundle, don't assume"). This crate never resolves binaries itself.
- **Env hygiene.** Every spawn calls `.env_clear()`: no inherited proxy
  variables reach the child (tested in `tests/env_hygiene.rs`).
- **Deadlines (RS-04).** Per-call timeout (default 30 s, overridable via
  `with_timeout`); on expiry the child is killed (`kill_on_drop`) and
  `QemuImgError::Timeout` is returned.
- **Typed errors** (`QemuImgError`): `MissingBinary`, `Spawn`, `Timeout`,
  `Io`, `Failed` (non-zero exit, `info`/`create`), `Malformed` (JSON).
- **JSON** is parsed with the workspace's hand-rolled `vb_model::json`
  (spike-dependencies.md §4 — no serde_json anywhere).

## Dependencies

Workspace member of `engine-rs` (listed in the root `members` list; no
standalone `[workspace]` table). Third-party surface (RS-11): `tokio =
"=1.55.0"`.
`tokio = "=1.55.0"` pinned exactly (spike §3.1 ADOPT, §8.1 `tokio::process`
ADOPT, §9 advisory pins), features `rt, process, io-util, time, macros`.
`vb-model` (path) for the JSON value parser.

## Tests

`cargo test` runs: real staged-binary tests (fresh-image info, overlay
backing chain, clean/unclean/unfixable/error check outcomes, missing
backing-file failure), fake-script tests (timeout kill, malformed JSON),
missing-binary typed error, and env hygiene. Real-binary tests locate the
staged binary relative to `CARGO_MANIFEST_DIR`
(`sandbox/resources/qemu/linux/qemu-img`); **if it is absent they skip with
a printed reason** (run `./scripts/build-qemu.sh` to build it). Fixtures
are throwaway qcow2 files under unique `/tmp` dirs, removed on drop;
`sandbox/images/` and `~/.local/share/valencebox` are never touched.

## Gaps

- **No repair path.** `qemu-img check -r all` (`vb doctor --repair`) is not
  modelled; the oracle's doctor repair flow lands with the registry/doctor
  work item. (The pinned build exits 0 after a full repair.)
- **No plain `create`.** Only backed overlays exist here; the oracle also
  creates unbacked images (`create -f qcow2 <file> <size>M`, e.g. the
  workspace disk) — add a method when the registry port needs it.
- **win32 child lifetime/reaping** is a required runtime spike
  (spike-dependencies.md §10); tests here are POSIX (fake `/bin/sh`
  scripts for timeout/env/malformed cases).
- **Exit-code table is empirical** against the pinned staged build
  (`qemu-img 11.1.4`, `scripts/qemu.version`); the refcount-table corruption
  test depends on that layout being deterministic for a 64M image.
- **f64 size boundary.** JSON numbers are exact to 2^53-1 bytes (≈9 PB);
  larger values are rejected as malformed rather than truncated.