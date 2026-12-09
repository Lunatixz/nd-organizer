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

### Deployed this session (4 commits)
1. `d7832b3` — async essentia job API (sidecar batch/job endpoints + plugin submit/poll/apply). **LIVE-PROVEN**: jobs j7-j16 queue→process→apply cycles in logs.
2. `1556dff` — **D1** verify mtime-repair (LIVE-CONFIRMED: lib1 `kind=group` after weeks stuck) + **G1** first album-tag writer + **G3** force-refingerprint send-gate + **G4** placeholder-aware MB fill.
3. `c958204` — **D4** cross-library move unhidden from moves-empty gate (perfectly-named albums now leave /unsorted) + essentia poll timeout5s→15s (GIL-starve fix for "unreachable x20").
- Deploy shas: 86f53c8d (D1) → c4afb490 (batch1) → 4907d9a7 (D4). Each reload auto-disables → re-enabled via API; **each reload also clears the task queue** (dropped the15:55 plan stash once — pipeline re-groups itself).

### DB incident (findings.md has full log)
- navidrome.db SQLITE_CORRUPT_INDEX ×16 during scanner write storm15:30-17:24 → integrity_check ok, hot backup `/data/db-backups/navidrome-20261209-1745.db`, WAL287MB→0, recurrence watcher running.

### Live watchers
- `watch_drain.ps1` — fresh cycle (walk started17:53 post-deploy) reaching plan_move + cross-library move + album fill
- `watch_db_corruption.ps1` — malformed-error recurrence (60min)
- D1 watcher DONE ✓, essentia cycle watcher DONE ✓ (apply events proven)
