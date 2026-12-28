# HOWTO — test the Rust rewrite on a fresh shell

- **Created:** 2026-12-25 (after Workstream B decoupling merged; the oracle
  build lives in `sandbox/` and is frozen — **never build or run it**).
- **Target audience:** two groups:
  - *Early adopters* — "somebody who just wants to use it": follow §0 + §1a
    and you get a working `vb` with minimal interaction.
  - *Developers* — anyone starting a fresh shell and wanting the `demo` VM
    built purely from the future-path assets (`stage/`), with a fresh SSH
    debug key: follow the full flow.

Everything below is bash/fish, cargo and Docker only — **no Node, no npm**.
`~/.local/share/valencebox` and `sandbox/images/` are never touched by this
flow; all scratch is disposable.

---

## §0. Prerequisites

```fish
# fish, from the repo root
cd ~/Projects/valencebox        # your checkout of the repo
docker info >/dev/null && echo "docker OK"   # need Docker for both builds
```

## §1a. Early adopter — the one-liner

```fish
bash scripts/setup.sh --install     # builds/refreshes everything, asks before
                                    # long artifact builds (--yes to auto-accept)
vb create demo && vb start demo
vb ssh demo
```

That is the entire setup: binaries built, staged assets built (fresh SSH
debug key generated), launcher installed and symlinked to `~/.local/bin/vb`.
Rerun `setup.sh` after pulling to update. Details in §3.

## §1. Build the staged assets (future home: `stage/`)

Both builds verify pins (`scripts/qemu.version` / `.sha256`) and refuse to
fall back to a system QEMU. ~8 GB disk per QEMU build; the guest build needs
network (Ubuntu base + apt).

```fish
# kernel + rootfs + workspace images → stage/images/  (generates a FRESH
# stage/images/vm-debug keypair; the pub key is baked into the guest)
bash scripts/build-guest.sh

# QEMU for THIS host → stage/resources/qemu/linux/  (Linux: Docker build)
bash scripts/build-qemu.sh linux
```

Repeat `build-guest.sh --arch arm64` if you also want the aarch64 guest
(needs binfmt registered; the script handles it).

## 2. Build the Rust engine

```fish
cd ~/Projects/valencebox/engine-rs
cargo build --release     # vb + vb-workerd in target/release/
```

(For faster iteration `cargo build` (debug) works too — slower VM boots.)

## 3. Set up the shell (the easy way)

One command builds/refreshes everything and installs a self-locating `vb`
launcher — no manual alias, no cwd-fragile relative paths:

```fish
bash scripts/setup.sh            # asks before long artifact builds (add --yes to skip)
```

That writes `stage/bin/vb` (release binary, debug fallback; baked-in staged
roots) and prints how to get `vb` on PATH. Two ways:

- **Permanent (recommended for regular testing):**
  ```fish
  bash scripts/setup.sh --install     # also symlinks ~/.local/bin/vb
  ```
- **Session-only (dev convenience):**
  ```fish
  source scripts/setup-shell.fish       # fish; bash/zsh: source scripts/setup.sh
  ```

`setup.sh` is idempotent — rerun it after pulling to refresh binaries and
staged artifacts ("update"). `--fast` skips builds when everything is current.
PowerShell (Windows): `pwsh scripts\setup.ps1` for the full native flow
(NOT Git Bash/WSL); `. scripts\setup-shell.ps1` for session-only wiring.

The old manual alias approach is obsolete — the launcher resolves its own
paths and respects `VALENCEBOX_*` env overrides if you set them.

## 4. Create / rebuild the demo VM

```fish
vb ls                      # confirm one `demo`, or create it:
vb create demo             # only if no demo exists yet

# Rebase an existing demo onto the new image (drops guest-side state;
# host /workspace is canonical and survives):
vb rebuild demo --yes --force

vb start demo
vb ls                      # wait until `running`
```

## 5. Retest the critical paths

```fish
# SSH in with the FRESH debug key (first connect: host key is new — the
# documented recipe already disables host-key checking):
vb ssh demo -- 'grep -h http_proxy /etc/profile.d/valencebox-proxy.sh | head -2'

# apt must be fast: all-Hit updates in seconds, big downloads at MB/s
vb ssh demo -- 'time apt-get update 2>&1 | tail -1'
vb ssh demo -- 'cd /tmp && rm -f *.deb && time apt-get download libreoffice-core && ls -l libreoffice-core*.deb'

# per-connection latency (transparent path — apt's path): all samples < ~1 s
vb ssh demo -- 'for i in 1 2 3 4 5 6; do curl -s --noproxy "*" \
  -o /dev/null -w "%{time_total}s %{http_code}\n" --max-time 30 \
  http://archive.ubuntu.com/ubuntu/dists/noble/InRelease; done'

# balloon controller silent-green (fresh guest stats, no error spam):
grep -c "stats unavailable" ~/.local/share/valencebox/runtime/demo/worker.log  # expect 0
# (adjust the path if you set VALENCEBOX_STATE_DIR / a custom --state-dir)
```

## 6. Known expectations (not bugs)

- **Windows:** Smart App Control may block unsigned self-built QEMU
  (documented release blocker); the balloon controller **Holds** there (no
  host-pressure source — by design, follow-up banked).
- **macOS:** no darwin QEMU is committed — build natively via
  `bash scripts/build-qemu.sh` (brew deps). The Rust engine has not yet been
  boot-verified on macOS; that is the point of this test round.
- Balloon stats only appear once the guest polls (QEMU 11.1.4
  `guest-stats-polling-interval`); the controller holds silently otherwise.

## 7. Old-asset cleanup (already done on 2026-12-25, for reference)

Backup: a disposable scratch copy of the old `sandbox/images` +
`sandbox/resources/qemu/linux` trees (kept outside the repo on the author's
machine at the time; since deleted). Delete the live copies whenever:

```fish
rm -rf sandbox/images sandbox/resources/qemu/linux
```
