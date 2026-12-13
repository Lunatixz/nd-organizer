# Progress — Three Truths + Docs

> **2026-12-13: session handoff written — read `HANDOFF.md` first** (git/live state, libre.fm auth flow, open queue).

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

### Deployed this session (6 commits)
1. `d7832b3` — async essentia job API. **LIVE-PROVEN**: jobs j7-j16 queue→process→apply cycles.
2. `1556dff` — D1 verify mtime-repair (**lib1 group ran after weeks**) + G1 album-tag writer + G3 + G4.
3. `c958204` — D4 cross-library move unhidden + essentia poll timeout 5s→15s.
4. `39bd020` — **Phase 4**: ND_HOLIDAY/ND_CLASSICAL + classifier + checkbox + push + proxy drops. Config reached proxy LIVE (hcFilter=True, no reload). Enabled via config API (string shape;161→162 keys).
5. `b5a4f58` — **Phase 5b**: Lidarr Case B (unmonitored incomplete → monitor + AlbumSearch → downloads → /unsorted → processed). 120 tests.
6. `112464b` — **Phase 5c**: ratings repairs (R1 avg, R4 skip-0, R5 numeric pull, R6 differ-checks, R11 double-scrobble, R13 dashboard, R12 docs). 121 tests — **COMMITTED, deploy held** until drain milestones validate D4+G1 (avoid another queue-clear restart).
- Deploy shas so far: 86f53c8d → c4afb490 → 4907d9a7 → b66cb8ed → d1becd04. Each reload auto-disables → re-enabled; each clears the task queue (pipeline re-walks; index resumes at saved cursor).
- **Deploy strategy**: batch changes; deploy between cycles when possible (index sweeps take hours).

### DB incident — RESOLVED QUIET
- corruption15:30-17:24 → backup + WAL truncate → **watcher:60min clean** ✓

### Live watchers
- `watch_drain.ps1` (75min, relaunched ~20:30Z) — plan_move + cross-library move + album fill milestones
- DONE ✓: D1 watcher, essentia cycle watcher, DB watcher (60min clean), hc watcher (hcFilter=True) (apply events proven)
