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

### D1 deployed (this session)
- Fix in `_complete_verify_job` (scan.rs): transient failures → refresh mtime from disk (or drop if file gone); hard failures → KV failcount cap (5/10); success clears history.
- Built + installed + re-enabled: new .ndp sha 86f53c8d (was 890c6db17), Navidrome reloaded (auto-disable → re-enabled via API).
- Watcher `watch_d1_fix.ps1` (sh background) waiting for lib1's 45-file list to clear + group to run.

### Open/waiting
- [ ] D1 watcher notification (45-file list → verification complete → group)
- [ ] Essentia cycle watcher (6h, sh background) for first batch submit→apply
- [ ] Phase 2 implementation (G1 album-tag fill, G3 send-gate, G4 placeholder-aware MB fill, G9 null-tag guard)
- [ ] Phase 4 ratings: R1 avg, R4 skip-0, R5 read Navidrome numeric ratings, R6 differ-checks, R7 newest-wins where dates exist, R11 double-scrobble, R13 dashboard counter — plus deferred base-rating config question
