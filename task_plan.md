# Task Plan — Three Truths + Docs

## Goal
Make three realities hold in the live nd-organizer deployment, and keep user-facing docs current:

1. **No "Unknown" media** — artist/album/album_artist/title never ship as Unknown/empty; resolved by fingerprint, folder name, tags — by any means.
2. **`/unsorted` fully drained** — every file matched, enriched, moved to `/music`, then the unsorted folder cleaned.
3. **Full instrumental/acoustic coverage** — all files checked, filename+tag labels added/removed as needed, processed-state tracked persistently in file tags. PLUS new persistent in-file tags **`ND_HOLIDAY`** and **`ND_CLASSICAL`** (separate categories, user-confirmed) feeding a new settings checkbox that filters holiday & classical from proxy returns under the existing filter rules.
4. **Docs** — README/markdowns kept updated: feature list, what settings do, how to set up, how the pipeline works — all user-facing info current.

## Key Decisions
| # | Decision | Source |
|---|----------|--------|
| D0 | **Placement freedom + reuse-first**: work does NOT have to run in the essentia sidecar — choose the right home (plugin Rust modules, acoustid/webhook/proxy sidecars) and ALWAYS check for existing code/functions before writing new ones | user, explicit |
| D1 | Two separate tags `ND_HOLIDAY` + `ND_CLASSICAL` (not one combined tag) | user, explicit |
| D2 | Tags persistent in-file (same mechanism as ND_INSTRUMENTAL_CHECKED) | user, explicit |
| D3 | Filtering happens in the existing proxy, gated by a new settings checkbox, following existing filter rules (per-list toggles) | user, explicit |
| D4 | Async essentia job API (batch submit + poll chain) for instrumental/acoustic — already built/deployed (commit d7832b3) | prior session |
| D5 | Sidecar code pushed via Portainer REST API (no MCP exists in session) | this session |

## Phases

### Phase 1 — Audit & code mapping — **complete** ✅
- [x] DB audit: libraries, Unknown counts, per-library totals
- [x] Refined Unknown audit (282 real: lib1=55, lib2=227; holiday corpus = `[Unknown Album]` corpus)
- [x] Genre distribution (classical ≈1,888 genre-tagged; holiday ≈376 genre-tagged → title-keyword derivation required)
- [x] Explore: proxy filter + settings push (findings.md — push-based ID filter design confirmed)
- [x] Explore: pipeline order, verify/skipUnverified, Unknown chain, drain mechanics (findings.md — D1 root-caused LIVE)
- [x] Explore: rating system (findings.md R1-R14)
- [x] D1 root cause proven with disk mtimes (stale frozen list mtimes vs tag-write-moved mtimes)

### Phase 2 — Truth 1: Unknown → 0 — **batch 1 deployed** ✅ (commit 1556dff)
- [x] G1: first-ever album-tag writer — precise `is_placeholder_album`/`is_placeholder_title` (never eat "Unknown Pleasures"), `resolve_placeholder_album` chain (album_artist comp-name → folder segment minus buckets), `fill_placeholder_album` in plan_enrich + meta_refresh, `album_info_from_tags` placeholder-aware (folder fallbacks now fire; VA album_artist preserved)
- [x] G3: send-gate force-keeps `forceRefingerprintUnknownArtist` candidates (flag no longer churns them every pass without fingerprinting)
- [x] G4: `fill_missing_from_mb` placeholder-aware (title/artist) + fills album from `MbRelease.title`; autotag outer gate accepts placeholder titles
- [x] Tests: placeholder matrix (118 total)
- [ ] G2 residual (exempt files with placeholder artist — covered in practice by live force toggle)
- [ ] G7 compilations: album_artist collapse still unifying-only
- [ ] G8 deep-unknowns still route to "Unknown Artist/" folder until fingerprint resolves (verify now runs for them)
- [ ] G9 null-tag drop: add visibility log (dormant with parseFilenames=on)
- [ ] Audit query → unknowns trending to 0 (watch meta_refresh/enrich logs for `album: filled`)

### Phase 3 — Truth 2: drain /unsorted
- [x] D1 verify give-up/mtime-repair — **deployed + confirmed live (group ran for lib1 after weeks)**
- [ ] D3 plan.skipped (target collision) — **re-scoped**: same-library collision = naming nuisance only; the DRAIN-relevant all-skipped case is covered by D4 (folder moves wholesale); optional `-2` suffix disambiguation remains
- [x] D4 all-kept group cross-library move — **deployed (c958204)**: block opens when source/dest roots differ; apply_group_plan only runs when renames exist; also covers the all-skipped collision case
- [x] **Chain-death trilogy fixed this session** (all deployed): (1) acoustid bundled-RG removal → verify ~0.3s/file; (2) cleanup self-arming before the walk + no more silent enqueue/parse failures (fa39063); (3) `resume_pipeline` covers `post_group` — restarts re-arm cleanup+singles instead of stranding them (c505d9e, verified live: `init: resuming pass at post_group for library 2`)
- [ ] **Cleanup walk in progress**: stack982 dirs remaining (~6-13/min under KV contention; ETA ~1.5h) → releases the1,389-group stash → plan_move
- [ ] **Known follow-up (not blocking milestones)**: plan_singles tasks die to the 30s deadline on cross-device copies (`/unsorted`→`/music`); needs chunking or start-arm like cleanup — singles files wait in queue meanwhile
- [x] D5 config audit (cleanup+prune ON, no excludes, maxAlbums 40000) — nothing to change
- [x] D6 root never deleted by design — sub-dirs cleaned; root stays (library mount)
- [x] Deploy-hygiene lesson: **plugin reload clears the task queue** — a mid-cycle deploy dropped the15:55 stashed plan tasks (1260 groups); pipeline self-heals by re-grouping (fresh walk started17:53 post-deploy). Future deploys: prefer between cycles or expect re-group.
- [ ] Post-drain verification: /unsorted = 0 audio files + empty dirs swept (watcher `watch_drain.ps1` running: plan_move + cross-library move + album fill milestones)

### Phase 4 — Truth 3a: instrumental/acoustic full coverage
- [ ] Verify every file gets checked (watch gates: Lidarr should_write_tags, empty titles)
- [ ] Filename sync: title tag changes reach filenames (verify plan/move ordering; add rename if needed)

### Phase 5 — Truth 3b: ND_HOLIDAY + ND_CLASSICAL + proxy filter — **deployed** ✅ (commit 39bd020)
- [x] Tag constants FLAG_HOLIDAY/FLAG_CLASSICAL (presence = category; absence re-evaluated per pass)
- [x] Classifier: `is_holiday` (genre tokens + curated title/album phrases; bare "holiday"/"noel" excluded; word-bounded "santa") + `is_classical` (genre-only — titles collide with rock) + test matrix (119 tests)
- [x] `classify_music_category`: in-file tag + `ndcat.*` title registry (title-keyed → moves never invalidate) — wired in plan_enrich + meta_refresh
- [x] Config checkbox `filterHolidayClassical` (config.rs ×4 + manifest schema/uiSchema; guard test green) — **enabled live via config API** (string-shaped config; keys 161→162)
- [x] Push: publish_filters holidayTitles/classicalTitles + flag (early-return gate extended)
- [x] Proxy: hc_on drops under the SAME per-list COVERAGE groups; publish receiver + /status fields
- [x] Deployed: proxy pushed (health via /status — no /health endpoint on proxy), plugin `b66cb8ed…` re-enabled
- [ ] Watcher `watch_hc.ps1`: proxy hcFilter=True (live config pickup) + hcTitles>0 (classification flowing)

### Phase 5b — Lidarr request cycle — **deployed** ✅ (commit b5a4f58)
- [x] Audit: no AddAlbum needed as such — Lidarr's model = album records exist per tracked artist with `monitored` flags; the gap was **unmonitored-but-known incomplete albums** (17 unmonitored matches in a single Rita Ora lookup)
- [x] `should_monitor_incomplete` pure decision fn + test matrix (120 tests): artist monitored, album not, Lidarr count > local → one-time activation; monitored path takes over after
- [x] `unmonitored_incomplete` (reuses cached find_album) + `monitor_and_search`: GET→PUT **full** album resource (never partial — no clobber risk), cascades releases, flips unmonitored tracks (proven partial track-PUT pattern from rating sync), then AlbumSearch
- [x] plan_move else-branch behind existing `lidarrForceSearchIncomplete` toggle, **Apply-mode only** (dry-run never mutates Lidarr), throttle 5s + budget gates
- [x] Live-probed Lidarr v4.0.0.5260 (swagger serves a stub — designed from lookup resource shapes + existing parsers); Lidarr was mid-boot during first probe (watchtower recreated container09:13) — recovered on its own
- [x] Deployed `d1becd04…` re-enabled
- [ ] End-to-end observation: `Lidarr: … monitoring + AlbumSearch` log line → download → /unsorted → processed

### Phase 5c — rating system repairs — **committed (112464b), deploy held for drain validation** ✅
- [x] R1 avg: `avg_rating` (tested) — first-sight seed averages Lidarr track + Lidarr album + Discogs (was highest-wins priority)
- [x] R4 skip-0: Navidrome setRating skipped for net-0 tallies (loved/unstar still runs) — "if no rating exists we skip"
- [x] R5: webhook getSong carries the numeric `rating` + pull seeds `seed_from_rating(rating)` (was forced 3.0★ loved-floor)
- [x] R6 differ-checks: `rating_already_pushed`/`rating_mark_pushed` (marked only after success) on Lidarr track/album + LB track/album/artist; LB rate fns return success through `listenbrainz_post` (was fire-and-forget re-pushing every stats pass)
- [x] R7: no source exposes rating dates → newest-wins degrades to differ-checks (documented; spec said "if available")
- [x] R11 double-scrobble fixed (scrobbleProvider=librefm suppresses the lastfm branch)
- [x] R13 dashboard: `star.lastpub` + `last_published_count()` feed the heartbeat `ratings` key + describe() (webhook hardcoded 0)
- [x] R12: four doc contradictions corrected
- [x] R2 (user answer: expose as settings): `lovedBaseStars` (3.0) / `playsPerStarStep` (5) / `baseRatingCeiling` (4.5) — full config+manifest+UI plumbing, `seed_initial_rating(&Config)`, knob test (122 tests)
- [x] Gates: 122 tests, clippy -D warnings, wasm, webhook py_compile
- [ ] Deploy (plugin + webhook sidecar) after drain milestones land
- [ ] R10 dead config (librefmUser/librefmPassword parsed, never read) — note in docs

### Phase 6 — Docs & markdowns
- [x] README feature list: async job API, ND_HOLIDAY/ND_CLASSICAL, new checkbox — **done (7952d0b)**
- [x] Settings reference: every new/changed setting explained — **done**
- [x] Setup guide: end-to-end (sidecars, plugin, verification, drain, filtering) — **done** (new features need no new setup; toggles in tables)
- [x] "What is happening" section: pipeline stages explained for users — **done** (pipeline + Feeder-flow paragraph)
- [x] Flag table (ND_* tags) extended — **done** (five → seven tags)

### Phase 7 — Gates, deploy, live verify, commit
- [x] cargo test / clippy -D warnings / wasm build / py_compile — **gated per commit (122 tests)**
- [x] 9 commits this session (d7832b3 → 7952d0b),5 deployed
- [ ] **Combined deploy pending**: plugin (112464b + 9f63442) + webhook sidecar (R5 rating field) — held until drain watcher sees plan_move / cross-library move / album fill
- [ ] Push sidecars + build.ps1 -Install + enable — **after milestones**
- [ ] Live-verify: ratings publish count on dashboard, holiday titles flowing, Lidarr activation log line

## Next Step
Collect both explore-subagent reports → write gap list into findings.md → start Phase 2.

## Errors Encountered
| Error | Attempt | Resolution |
|-------|---------|------------|
| sqlite `no such column: t.value` | 1 | tag table uses tag_name/tag_value — requery |
| Portainer `POST /api/exec/{id}/start` 404 | 1 | real route is `/api/endpoints/{id}/docker/exec/{execId}/start` |
| push_sidecar.py 404 on container inspect | 1 | used repo key instead of container name (nd-organizer-*) |
| push_sidecar.py false STALE for 4 sidecars | 1 | CRLF vs LF — compare newline-normalized content |
