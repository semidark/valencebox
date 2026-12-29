# ValenceBox — Rust self-contained bundle

This is the self-contained ValenceBox release: the native `vb` CLI, the
`vb-workerd` VM worker, the staged QEMU build, and the guest images for both
guest architectures — zero flags, zero install, zero network policy setup.

## What's inside

| Entry | What it is |
|---|---|
| `vb` (or `vb.exe`) | The `vb` CLI (the Rust `vb-bin` binary). Everything is resolved relative to this executable — extract the bundle anywhere. |
| `vb-workerd` (or `vb-workerd.exe`) | The per-VM worker binary (owns each VM's QEMU child, tunnel, egress proxy). |
| `resources/qemu/<platform>/` | The staged QEMU build: `MANIFEST.json`, `pc-bios/` firmware, `qemu-img`, `qemu-system-*`. |
| `images/` | Guest images for **both** architectures (`root.qcow2` amd64 + `root-arm64.qcow2` aarch64, kernels, initramfs, `base-manifest*.json`) plus the **`vm-debug` SSH keypair**. |

## Quick start

```sh
./vb create demo                 # creates the VM (base import + workspace)
./vb start demo                  # boots the VM (KVM/HVF/WHPX when available, TCG fallback)
./vb ls                          # running / stopped / failed
./vb ssh demo                    # root shell over the mux tunnel (no network!)
./vb attach demo                 # serial console
./vb stop demo                   # clean stop; host workspace stays untouched
```

Windows: run `.\vb.exe create demo`, `.\vb.exe start demo`, etc.

## Notes

- **The guest has no NIC.** Strict network containment is the only mode: the
  VM boots with no network device, and the only host↔guest path is the
  virtio-serial mux tunnel. `vb ssh` and the egress proxy ride that tunnel.
- **`vm-debug` keypair:** `vb ssh` authenticates with the `images/vm-debug`
  key (its public half is baked into the guest's `authorized_keys`). Shipping
  it in the package is deliberate — with a NIC-less guest there is no other
  way in. It is a per-build debug/test credential.
- The host directory is canonical for your workspace: guest edits land back
  via the share sync. `vb rm` removes the VM state but **never** touches the
  host workspace.
- First boot on a fresh host may need firewall/OS allowance for QEMU, and
  macOS Gatekeeper quarantine removal:
  `xattr -dr com.apple.quarantine /path/to/ValenceBox`.
- Windows host: Smart App Control (when On) may block the unsigned staged
  QEMU — test hosts need SAC off. macOS builds are ad-hoc signed, not notarized.
- Windows `vb ssh` key permissions: if ssh.exe refuses `images/vm-debug`
  ("Permissions … are too open"), lock the key's ACL once after extraction:

  ```bat
  icacls images\vm-debug /inheritance:r /grant:r "%USERNAME%":R
  ```

  (Zip extraction grants inherited read ACLs; OpenSSH on Windows wants a
  private key private. macOS/Linux tarballs keep the key at 0600 from the
  archive — no step needed there.)
