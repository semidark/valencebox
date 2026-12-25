# P0: local directory packaging

P0 adds a native, relocatable **directory package**, not an installer or a
public release. Signing services, notarization, auto-updates, release CI and
bundling Node are outside this change. Windows SAC (F9), clean distribution
guest credentials and the live platform gates below remain release blockers.

## Prerequisites and build

Run from `sandbox/` under **system Node 24 LTS**. The Electron application and
CLI launch detached workers under that same external runtime, never under
`ELECTRON_RUN_AS_NODE`. For an application started from the desktop, set
`VALENCEBOX_NODE` to an absolute Node 24 path if the desktop PATH does not find
it. No system QEMU fallback is allowed.

Stage QEMU and the guest images first, from the repo root — the build scripts
write to `stage/` and npm is not part of that flow:

```sh
bash scripts/build-qemu.sh   # Windows: pwsh scripts/build-qemu.ps1
bash scripts/build-guest.sh --arch amd64 && bash scripts/build-guest.sh --arch arm64
```

The electron-builder config and the frozen packaging validators still read
staged inputs from `sandbox/resources/qemu/<platform>/` and `sandbox/images/`,
so copy the staged trees there (`stage/resources/qemu/<platform>/` →
`sandbox/resources/qemu/`, `stage/images/` → `sandbox/images/`) before
packaging. Then, from `sandbox/`:

```sh
npm ci
npm run build
npm run package:check
npm run package:dir
```

Image builds require Docker; images may be built on another host and transferred together
with their matching manifests. This workflow expects already staged inputs:
packaging itself neither builds QEMU/images nor fetches runtime assets.

Supported native combinations: Linux x64, Windows x64, macOS arm64. The macOS
package includes both aarch64 and x86-64 **guest** image sets and both QEMU
system targets, all QEMU host executables built for arm64. Windows/Linux
include x86-64 guests only. Intel macOS, universal and cross-host builds are
not P0 targets. Retaining the x86 guest assets does not prove macOS fallback
boot works; the existing bare-TCG mapping gap remains.

## Ordinary-file layout

The platform resources directory contains:

```text
resources/
  app/
    package.json                 # valenceboxRuntimeLayout: 1
    dist/                        # main, renderer, core worker, CLI
    node_modules/                # production dependencies
  qemu/<platform>/               # binaries, libraries, pc-bios, MANIFEST.json
  images/                        # guest roots, kernels, initramfs, manifests
  licenses/                      # project license and third-party notices
```

ASAR is disabled so system Node can read worker JavaScript and dependencies.
The application and workers share one dependency tree; native dependency
rebuilding for Electron is disabled. This is not a guarantee that an arbitrary
native dependency works in both runtimes: test actual imported modules in both
before accepting a platform package.

Guest files are individually allowlisted. Debug SSH keys, workspace disks,
rootfs exports, build intermediates and developer configuration must not be
copied. Mutable VM state remains in the existing external state directory;
packaged base images must never be booted writable.

`sandbox/release/` is ignored packaging output, separate from compiler output
in `sandbox/dist/`. Directory output locations depend on the platform:
macOS resources are inside `ValenceBox.app/Contents/Resources`; Linux/Windows
resources are under the unpacked application directory.

## Verify and invoke the CLI

Pass the actual resources directory, quoting paths with spaces:

```sh
npm run package:verify -- "/absolute/path/to/Resources"
npm run test:package:smoke -- "/absolute/path/to/Resources"
node "/absolute/path/to/Resources/app/dist/cli/vb.js" help
```

The packaged CLI uses the explicit metadata marker to find sibling QEMU and
images directories. Development defaults and explicit flags/environment
overrides keep their existing precedence. P0 does not install `vb` on PATH.

`npm run test:package` builds the compiled tree and runs fixture-based
layout/allowlist, host-architecture, signing-pattern, async smoke-gate and
SSH-refusal tests without QEMU or guest assets. The smoke fixtures copy the
compiled tree and link checkout dependencies; they are not real packages.
`npm run test:package:smoke:unit` and `npm run test:ssh:refusal` run the new
regression suites individually.

The separate `test:package:smoke` command awaits validation of the supplied
package, then executes packaged CLI help/list, the real worker's argument
refusal, and compiled CLI resource/image path-precedence probes under Node 24,
using its own temporary state directory. It checks dependency imports and
ordinary-file entry paths, **not** a live worker/VM lifecycle or UI launch.

Input/output validators check the expected files and manifest hashes. Manifest
hashes establish consistency, not trustworthy provenance or an audit of guest
contents. In particular, a hash-valid image can still contain debug credentials.

## Explicit acceptance and release gates

On each native OS, relocate the complete directory package outside the checkout
to a path containing spaces. Use a disposable, isolated state directory and
an unrelated test workspace, then verify:

- Launch the real packaged application: preload and vendored renderer assets
  load with the existing production security settings.
- Create/start a VM via the packaged CLI or UI. The worker runs under Node 24
  and QEMU comes only from this package; serial attach and host/guest workspace
  synchronization work using a unique test file in each direction.
- Quit Electron: VM and worker survive. Reopen and reconnect, then stop cleanly.
- Package roots/manifests remain unchanged and VM writable state is external.
- Missing Node/QEMU/images produce actionable failures rather than fallbacks.
- Test runtime imports under Electron as well as system Node. Do not rebuild a
  shared native addon for one ABI and assume the other runtime still works.

The existing portable boot suite tests source/development assets and debug SSH;
it is **not** a replacement for these packaged lifecycle gates.

Platform gate status: Linux/x64 and macOS/arm64 green. win32/x64 went green on
2026-12-20 (packaged CLI lifecycle, packaged UI run, WHPX strict boot; SAC
disabled locally for the test run only) — full evidence in
`docs/win32-results.md`. Windows signing/SAC (F9) remains a release blocker.

### SSH credentials

The current guest builder bakes the `vm-debug` public key into images, while
development `vb ssh` uses the matching private key. P0 never bundles that key.
Packaged SSH cannot rely on it and must refuse with an actionable message.
Per-VM release credential provisioning and credential-clean distribution images
are still required; do not copy the shared private key into an installation to
make a release pass. Local directory previews are not credential-clean releases.

### OS signing and dependency risk

macOS directory previews are ad-hoc signed, not notarized or approved for
Gatekeeper distribution. Confirm that the staged aarch64 QEMU retains its
hypervisor entitlement and actually boots under HVF. Windows unsigned testing
requires an explicitly suitable test host and does not close the SAC blocker.

The builder is pinned; dependency audit findings (including the pre-existing
Electron/runtime tree) remain a separate release review. Do not run broad
`npm audit fix --force` as part of packaging or describe P0 as security-audited.
