# HOWTO — test the Rust rewrite on a fresh shell (Linux)

- **Created:** 2026-12-25 (after Workstream B decoupling merged; the oracle
  build lives in `sandbox/` and is frozen — **never build or run it**).
- **Target audience:** anyone starting a fresh fish shell and wanting the
  `demo` VM built purely from the future-path assets (`stage/`), with a fresh
  SSH debug key.

Everything below is bash/fish, cargo and Docker only — **no Node, no npm**.
`~/.local/share/valencebox` and `sandbox/images/` are never touched by this
flow; all scratch is disposable.

---

## 0. One-time: prerequisites

```fish
# fish, from the repo root
cd ~/Projects/valencebox-plan-rust-rewrite
docker info >/dev/null && echo "docker OK"   # need Docker for both builds
```

## 1. Build the staged assets (future home: `stage/`)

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
cd ~/Projects/valencebox-plan-rust-rewrite/engine-rs
cargo build --release     # vb + vb-workerd in target/release/
```

(For faster iteration `cargo build` (debug) works too — slower VM boots.)

## 3. Define the `vb` alias (fish)

The CLI is `engine-rs/target/release/vb`. Store state in a scratch dir so the
demo never touches the real registry:

```fish
alias vb "~/Projects/valencebox-plan-rust-rewrite/engine-rs/target/release/vb \
  --state-dir /tmp/opencode/mytest/state \
  --runtime-dir /tmp/opencode/mytest/runtime \
  --resources-root ~/Projects/valencebox-plan-rust-rewrite/stage/resources \
  --images-root ~/Projects/valencebox-plan-rust-rewrite/stage/images"
```

> If you already run a `demo` in `/tmp/opencode/mytest/state`, decide once:
> keep it and **rebuild** (below) to rebase it onto the new image, or
> `rm -rf /tmp/opencode/mytest` for a truly clean slate.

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
grep -c "stats unavailable" /tmp/opencode/mytest/runtime/demo/worker.log  # expect 0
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

Backup: `/tmp/opencode/backup-old-build/` (old `sandbox/images` +
`sandbox/resources/qemu/linux`). Delete the live copies whenever:

```fish
rm -rf sandbox/images sandbox/resources/qemu/linux
```
