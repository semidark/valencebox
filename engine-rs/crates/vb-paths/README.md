# vb-paths — ValenceBox host-location decision layer

Pure port of `sandbox/src/core/paths.ts` (`Paths`, `PathsOptions`,
`defaultStateRoot`, `defaultRuntimeRoot`, `qemuBinaryPath` / `qemuImgPath` /
`firmwareDir` staged-binary resolvers) plus the design "Host Layout" table.
Contract authority: the TS oracle above, the explicit-root construction
pattern in `sandbox/test/qmp.test.ts` / `sandbox/test/ui-smoke.js` /
`runtime-layout.unit.ts`, and `docs/rewrite/ARCHITECTURE.md` §7
("bundle, don't assume").

Boundaries — this crate is a **pure decision layer**:

- `resourceRoot` / `imagesRoot` are **explicit constructor args** (the `vb`
  CLI passes `--resources-root` / `--images-root`, the Electron shell passes
  `app.getAppPath()` / `process.resourcesPath`). Never inferred from `$PATH`,
  `__dirname`, or `process.resourcesPath` at resolution time; empty required
  roots are the fail-closed `MissingResourceRoot` / `MissingImagesRoot` typed
  errors, text-identical to the TS constructor throws.
- **No fs/env access.** Platform default state/runtime roots are derived from
  the injected `EnvContext` (home dir, tmp dir, uid, `XDG_DATA_HOME` /
  `XDG_RUNTIME_DIR` / `LOCALAPPDATA` facts — the TS functions read these from
  `process`. / `os.`), and "does this file exist" is the injected `Exists`
  trait (TS `fs.existsSync` call sites). The crate only computes paths and
  decisions.
- **Staged resources fail closed.** A missing staged QEMU binary, `qemu-img`
  or `pc-bios` returns the typed `PathsError` with the exact TS message shape
  (expected staged path + "ValenceBox does not use a system-installed QEMU" +
  build instructions for all three platforms). Never a system-QEMU `$PATH`
  fallback.

## API

```rust
use vb_paths::{EnvContext, Platform, Paths, PathsOptions};

let ctx = EnvContext { platform: Platform::Linux, /* injected facts */ };
let paths = Paths::new(
    PathsOptions::new("/opt/vb/resources", "/opt/vb/images"), // required, explicit
    &ctx,
    /* &dyn Exists */,
)?;

paths.qemu_binary_path(None)?;                 // -> PathBuf, or QemuBinaryNotFound
paths.qemu_img_path()?;                        // staged qemu-img or qemu-img.exe
paths.firmware_dir()?;                         // <resource>/qemu/<platform>/pc-bios
paths.vm_dir("vm-1");                          // <state>/vms/vm-1
paths.vm_runtime_dir("vm-1");                  // <runtime>/vm-1 (short, 0700)
paths.root_qcow2_path(Some(GuestArch::Aarch64)); // images/root-arm64.qcow2
paths.socket_type();                           // Unix | Tcp (Windows → Tcp)
```

Free defaults are also exposed directly:
`layout::default_state_root(&ctx)` and
`layout::default_runtime_root(&ctx, &exists)`.

## Layout vectors (tested against injected facts)

| platform | state root | runtime root |
|----------|-----------|--------------|
| Linux    | `$XDG_DATA_HOME`\|`~/.local/share` + `/valencebox` | `$XDG_RUNTIME_DIR` → `/run/user/<uid>` (injected existence) → `$TMPDIR/valencebox-<uid>` |
| macOS    | `~/.local/share/valencebox` | `/tmp/valencebox-<uid>` (sun_path budget, spike F-M1), else `$TMPDIR/valencebox` |
| Windows  | `%LOCALAPPDATA%\valencebox` | `%LOCALAPPDATA%\valencebox\run` |

## Dependencies

None. `std` only (OS-native path types, ARCHITECTURE.md §7). Standalone
package: its own (empty) `[workspace]` table means this crate never joins or
touches `engine-rs/Cargo.toml` / its lockfile. RS-07: `unsafe_code` forbidden.

## Residual gaps

- **Real fs adapter.** `Exists` is a trait here; the `std::fs::Path::exists`
  adapter and the `MANIFEST.json` read (TS `qemuManifest`) live in the
  CLI/worker I/O layer.
- **`process.resourcesPath` equivalent.** This crate takes the resource root
  explicitly; the dev-vs-packaged layout decision (TS `runtime-layout.ts`
  `RUNTIME_LAYOUT_MARKER`, dev `resources/`+`images/` vs packaged sibling
  layout) is a separate CLI/packaging concern, not this crate's.
- **Windows path rendering.** Path values are computed with OS-native
  separators of the *build* host; exact `\`-separator rendering for a win32
  target is a runtime/host property. Vectors use absolute `C:\…` inputs on any
  host and compare `PathBuf` values, which is host-independent.
- **Non-UTF-8 paths** remain an explicit compatibility spike (ARCHITECTURE.md
  §7); this crate uses `OsStr`/`PathBuf` throughout, so no assumption is baked
  in.
