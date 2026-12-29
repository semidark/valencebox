# vb-accept-run — the M6 acceptance-gate runner

Implements the runner that `docs/rewrite/PLAN.md` §4 says is "not implemented":
it executes gate commands declared in a strict JSON gate manifest, captures
combined output into an evidence dir **before any cleanup**, builds one
`vb_accept::RunReport` per gate, and delegates every disposition to
`vb_accept::decide()` — the runner never re-invents disposition rules.

Workspace member of `engine-rs` (listed in the root `members` list; no
standalone `[workspace]` table). Third-party surface (RS-11): `tokio =
"=1.55.0"`.

## Flow per gate

1. **Applicability.** `applicable: false` + an approved `notApplicableRule`
   means the command is **never executed**; the report records the exclusion
   and decide() returns **N-A** (precedence 1).
2. **Prerequisites.** `file` / `command` checks run off the async runtime.
   Unmet/unknown **required** prerequisites **BLOCK** the run without
   spawning (decide precedence 2); blocking reasons go to `error_output` and
   the `prerequisites` field.
3. **Spawn under deadline.** `kill_on_drop(true)` + `tokio::time::timeout`
   (the vb-qemu-img precedent). Env hygiene: the child gets `env_clear()` +
   exactly the manifest's `env` pairs. On expiry the child is killed and the
   gate FAILs with a timeout note.
4. **Artifact first.** Combined stdout+stderr is written to
   `<evidenceDir>/<runId>/output.log` before anything else (PLAN: "Preserve
   logs deliberately before disposable scratch cleanup"); `report.json` sits
   beside it. `Artifact.preserved` records existence at decision time;
   `EvidenceHandling.logs_captured_before_cleanup` is always `true`.
5. **Classify.** Each `expectedMarkers` entry is a required named scenario:
   found in the output → `Passed` + `terminal_evidence`; missing → `NotRun`
   (decide FAILs required NotRun). Zero markers → zero scenarios → decide
   rejects the zero-marker success. Then `decide(&report, &applicability)`,
   then the custom-skip-phrase override (below).

## Manifest schema (strict, fail-closed)

```jsonc
{
  "evidenceDir": "/abs/path",              // required; artifacts go here
  "gates": [                               // required, non-empty
    {
      "name": "gate-name",                 // required, non-empty
      "command": ["/bin/sh", "-c", "..."], // required, non-empty argv
      "env": {"KEY": "value"},             // optional; replaces the whole env
      "cwd": "/work",                      // optional
      "timeoutMs": 30000,                  // optional 1..86400000, default 30s
      "prerequisites": [                   // optional
        {"kind": "file", "path": "/x", "required": true},
        {"kind": "command", "program": "qemu-img", "args": ["--version"]}
      ],
      "expectedMarkers": ["# pass 12"],    // required for PASS; see above
      "skipPhrases": ["GATE-WAIVED-HERE"], // optional custom skip phrases
      "applicable": true,                  // default true
      "notApplicableRule": "M6 matrix 3",  // REQUIRED when applicable:false
      "engineDigest": "sha256:...",        // required for PASS (else BLOCKED)
      "toolVersions": {"cargo": "1.93.1"}, // required for PASS (else BLOCKED)
      "requestedSettings": {"ACCEL": "hvf"}, // optional; defaults to env
      "effectiveSettings": {"ACCEL": "tcg"}, // absent → Missing → BLOCKED;
                                             // {} is a valid observation
      "baseline": {"commit": "deadbeef", "dirty": false}, // optional
      "scratchDisposable": true            // optional, default false
    }
  ]
}
```

Unknown keys are rejected everywhere; malformed manifests are hard errors
(binary exit 3). Nothing is silently discarded.

## Disposition mapping (vb-accept types)

| Runner evidence | vb-accept field | decide() result |
| --- | --- | --- |
| approved N/A rule, command not run | `Applicability::ApprovedNotApplicable` | **N-A** |
| required prereq unmet/unknown | `Prerequisite.status` Unmet/Unknown | **BLOCKED** |
| effective settings absent | `EffectiveSettings::Missing` | **BLOCKED** |
| no engine digest / tool versions | `engine_digest: None` / empty map | **BLOCKED** |
| nonzero or absent exit | `exit_code` | **FAIL** |
| marker missing from output | scenario `NotRun` | **FAIL** |
| standard skip phrase in output | `SkipRecognition::standard()` hits | **FAIL** |
| manifest `skipPhrases` hit on a Pass | runner Pass→Fail override | **FAIL** |
| disposable scratch, logs pre-captured | `EvidenceHandling` | PASS-safe |
| exit 0 + all markers + clean evidence | all fields satisfied | **PASS** |

The custom-skip override exists because decide() only knows the STANDARD
patterns (`SKIP:`/`SKIPPING`/`SKIPPED`/`SKIP`); manifest-declared phrases add
per-suite coverage and force a would-be PASS to FAIL ("suite output is data,
not permission to relax requiredness").

## CLI

```sh
vb-accept-run <manifest.json> [--summary <path>]
```

Writes `summary.json` (default `<evidenceDir>/summary.json`), one
`report.json` + `output.log` per gate under `<evidenceDir>/<runId>/`.
Exit codes: **0** no FAIL/BLOCKED · **1** any FAIL · **2** any BLOCKED (no
FAIL) · **3** manifest/usage/IO/runner failure (message on stderr).

## Known gaps (deliberate)

- **Timeout loses partial output.** `wait_with_output` owns the pipes; on
  expiry only the timeout note is preserved in the artifact.
- **Engine digest / tool versions are operator-declared** in the manifest;
  the runner does not probe them (unresolved values are not invented).
- **N/A rule text is manifest-supplied provenance**; the runner cannot verify
  the rule was actually approved.
- **Gates run sequentially**; no parallel gate execution.
- A gate binary that is missing at spawn time is a FAIL ("spawn failed"),
  not BLOCKED; declare it as a `command` prerequisite for BLOCKED semantics.

## Tests

`cargo test --manifest-path engine-rs/crates/vb-accept-run/Cargo.toml`

`tests/dispositions.rs` covers every disposition through real `/bin/sh -c`
gates: pass-with-markers, zero-marker exit 0 (both variants), standard and
custom skip phrases, nonzero exit, timeout kill, missing-prereq BLOCKED
(command never spawned), N-A (never spawned), artifact preserved before
scratch cleanup, `run_all` exit-code contract, malformed-manifest rejection,
and the binary's exit codes 0/1/2/3.