# M0 shared fixture adapter

Directory for the M0 evidence corpus and shared fixtures described in
`../m0-corpus.md`. **Nothing here contains invented production values.** Values
that a TS oracle must produce are marked `unresolvedUntilCapture` with an exact
procedure; spec-only fixture *templates* hold inputs and invariants, never
captured results until the authorized capture run fills them.

Layout:

- `schema/corpus-record.schema.json` — JSON Schema for every corpus record
  (captured or pending). Records live under `docs/rewrite/fixtures/records/`
  unless a spec-only template.
- `*.fixture.json` — spec-only fixture templates: explicit inputs + invariants
  (+ `expected` only where derivable from source/test without a runtime). These
  are not captured results.
- `records/` — captured corpus records produced by the authorized capture run
  (empty until then). Each record references its oracle source `file:line`.

Capture-only rule: never transcribe an "expected" value from memory. Prefer a
capture derived from `sandbox/src/**` or `sandbox/test/**`; where a digest or
V8-serialization byte must come from a run, set `unresolvedUntilCapture` with
the procedure from `../m0-corpus.md` §6 and leave `expected` null.
