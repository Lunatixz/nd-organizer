# Progress — Three Truths + Docs

## Session 2026-12-09 (async API deploy + three truths kickoff)

### Deployed earlier this session
- Async essentia job API: sidecar endpoints live-tested (batch→job→done, real analysis vocalRatio=0.1701, 404 semantics), plugin installed+enabled (sha verified), committed `d7832b3`.
- All 5 sidecars hash-checked vs repo (essentia pushed; others in sync modulo CRLF).
- Background watcher `watch_essentia_cycle.ps1` (shell sh_25b0cbe5400115GBZWjKoRhv44) tailing logs for first submit→apply cycle — pending notification.

### Three truths kickoff
- Loaded planning-with-files skill; created task_plan.md / findings.md / progress.md.
- DB audit run (results in findings.md): unsorted=30,818 files; raw unknown=43 (with false positives like "Unknown Pleasures"); real unknowns clustered in `inbox/` paths in lib2 + a few artist-field gaps in lib1.
- User decision: ND_HOLIDAY and ND_CLASSICAL are **separate** tags (not combined).
- User addition: docs/markdowns must stay current (feature list, settings reference, setup guide, pipeline explanation) → Phase 6.
- Two explore subagents launched (proxy+settings-push map; pipeline+unknown+drain map).

### Test results
- Gates for d7832b3: 117 tests, clippy -D warnings, wasm build, py_compile — all green.
- Gates for D1 fix (verify mtime-repair): forced clean → clippy -D warnings green, 117 tests, wasm build green.

### Phase 1 complete — all three explore reports received (findings.md has full gap lists)
- Proxy map → push-based ID filter design for ND_HOLIDAY/ND_CLASSICAL.
- Pipeline map → D1 root-caused + fixed; G1-G9 (Unknown), D2-D6 (drain), F1 (rename-on-write) queued as Phase 2/3/3a.
- Ratings map → R1-R14; works-vs-gap split recorded; base-rating config question DEFERRED to Phase 4 (non-blocking).

### Deployed this session (2 commits)
1. `d7832b3` — async essentia job API (sidecar batch/job endpoints + plugin submit/poll/apply).
2. `1556dff` — **D1** verify mtime-repair (LIVE-CONFIRMED: lib1 `kind=group` ran after weeks stuck) + **G1** first album-tag writer + **G3** force-refingerprint send-gate fix + **G4** placeholder-aware MB fill. Gates: 118 tests, clippy forced-clean, wasm. Deployed as .ndp `c4afb490…`, re-enabled.
- Earlier deploy: .ndp `86f53c8d…` (D1 only).

### Live watchers
- [ ] Essentia cycle watcher (6h) — first batch submit→apply after lib2 verify drains
- [ ] D1 watcher DONE (group confirmed15:13:38Z)
