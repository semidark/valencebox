#!/usr/bin/env python3
"""Generate cloud-init-mytestvm.yaml from ./payload + provisioning files.

Cloud-init's write_files `encoding: base64` requires a single-line base64
scalar (wrapped plain scalars fold with spaces and corrupt the payload), so
this emitter writes one line per file — no pyyaml dependency, no folding.
"""
import base64
import pathlib

ROOT = pathlib.Path(__file__).resolve().parent
PAYLOAD = ROOT / "payload"

SEARX_FILES = [
    "package.json", "package-lock.json", "tsconfig.json", ".gitignore",
    "README.md",
]
SEARX_SRC = ["config.ts", "index.ts", "searx.ts", "types.ts"]

# (guest target, payload-relative source, mode)
PAYLOADS = [
    ("/root/.config/opencode/opencode.json", "opencode.json", "0644"),
    ("/root/.config/opencode/cli.json", "cli.json", "0600"),
    ("/root/.opencode/bin/opencode2", "opencode2", "0755"),
    ("/root/.local/bin/searxng-mcp", "searxng-mcp-wrapper", "0755"),
    ("/root/.local/bin/playwright-mcp", "playwright-mcp", "0755"),
    ("/etc/systemd/system/valencebox-provision.service",
     str(ROOT / "valencebox-provision.service"), "0644"),
    ("/root/valencebox-provision.sh", str(ROOT / "provision-opencode.sh"), "0755"),
]
for f in SEARX_FILES:
    PAYLOADS.append((f"/root/searxng-mcp/{f}", f"searxng-mcp/{f}", "0644"))
for f in SEARX_SRC:
    PAYLOADS.append((f"/root/searxng-mcp/src/{f}", f"searxng-mcp/src/{f}", "0644"))
PAYLOADS.append(("/root/searxng-mcp/scripts/smoke.mjs",
                 "searxng-mcp/scripts/smoke.mjs", "0644"))


def emit(target, source, perms):
    src = pathlib.Path(source)
    if not src.is_absolute():
        src = PAYLOAD / src
    b64 = base64.b64encode(src.read_bytes()).decode()
    return (
        f"  - path: {target}\n"
        f"    owner: root:root\n"
        f'    permissions: "{perms}"\n'
        f"    encoding: base64\n"
        f"    content: {b64}\n"
    )


lines = ["#cloud-config", "", "write_files:"]
for target, source, perms in PAYLOADS:
    lines.append(emit(target, source, perms))
lines += [
    "runcmd:",
    "  - systemctl daemon-reload",
    "  - systemctl enable --now valencebox-provision.service",
    "",
]

out = "\n".join(lines)
(ROOT / "cloud-init-mytestvm.yaml").write_text(out)
print(f"wrote {ROOT / 'cloud-init-mytestvm.yaml'} "
      f"({len(out.splitlines())} lines, {len(out) / 1024:.0f} KiB)")
