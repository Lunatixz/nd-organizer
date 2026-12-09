# Findings — Three Truths Audit

## Workflow model (user-confirmed, 2026-12-09)
- **`/unsorted` is the inbox/feeder**: new incoming music lands there. nd-organizer drains it into `/music` (the collection). "Processed by nd-organizer" == it made it into `/music`.
- When idle, nd-organizer keeps checking the inbox for anything missed — so **in-file processing-history tags are the safety mechanism**: they persist through moves/renames, make re-checks idempotent (never re-process), and survive outside the DB.
- Consequence for design: every new check/classification (instrumental, acoustic, holiday, classical) must be an in-file tag, written only after successful processing, and read BEFORE any work is proposed.

## Live DB audit (navidrome.db, readonly in-container, 2026-12-09)

### Libraries
| id | name | path | files |
|----|------|------|-------|
| 1 | Music Library | /music | 39,562 |
| 2 | Unsorted Music | /unsorted | **30,818** |
| | | **total** | **70,380** |

media_file has `library_id`, `genre` columns; genres ALSO live in `tag(tag_name, tag_value)` + `media_file_tags`.

### Truth 2 scale
`/unsorted` holds **30,818 files** — that is the drain target. Pipeline is actively verifying (log: verify tasks on lib1 + lib2).

### Truth 1 — Unknown counts
- First pass (`LIKE 'Unknown%'`): 43 any-field (28 lib1, 15 lib2) — includes FALSE POSITIVES (legit titles: "Unknown Pleasures", "Unknown Legend", "Unknown Caller").
- **Refined pass (exact placeholder values incl. `[Unknown Album]`): lib1=55, lib2=227 → 282 real unknowns.**
- Dominant pattern (lib2, `Various Artists/Singles/` + `inbox/(200x)/`): `album="[Unknown Album]"`, **artist holds an album/compilation name** (e.g. artist="Silver Bells", title="Johnny Mathis"), album_artist= same compilation name → these are mis-tagged compilation files, **mostly holiday/Christmas music** (ties Truth 1 corpus to ND_HOLIDAY corpus).
- Secondary patterns: artist="Unknown Artist" while album_artist known (never backfilled); inbox files fully unknown (`artist=Unknown`, `album=[Unknown Album]`); one **mislabeled** album ("Best Of Creedence… / Best Of Beatles" on Beatles tracks).

### Config facts (from plugin config JSON in navidrome.db)
- mode=apply, libraries="/unsorted", moveDestinationLibrary="/music"
- verifyIdentity=true, skipUnverified=true, forceRefingerprintUnknownArtist=true, minConfidence=0.6
- verifyInstrumental=true, verifyAcoustic=true (both on)
- metaRefreshEnabled=true, cron */30, cooldown 30d
- lidarrMode=metadataPlusRescan (should_write_tags gate applies to Lidarr-tracked artists!)
- filterUrl=http://nd-organizer-proxy:4534, keywordFilterEnabled=true, fillerKeywords includes `christmas` already
- persist backend mysql, sidecars all on shared network names

### Truth 3 — classification data (genre audit via tag table)
- **Classical family ≈ 1,888 tracks**: Classical 1094, Classical Music 284, Cinematic Classical 189, Modern Classical 142, Contemporary Classical 72+44, Classical Crossover 29, Western Classical 16, 20th-Century 14, Classical Period 3, Romantic Classical 1 → match rule: genre contains "classical" (+ baroque/romantic period terms as needed).
- **Holiday family (genre only) ≈ 376**: Christmas Music 301, Christmas 71, Holiday 3, Country Christmas 1 → **genre alone is NOT enough**: the big holiday corpus (Various Artists/Singles, inbox/200x) has `[Unknown Album]` and little/no genre → ND_HOLIDAY derivation must combine genre match **+ title/artist keyword matching** (last christmas, silent night, jingle bells, santa, noel, rudolph, winter wonderland, feliz navidad…).
- Top genres overall: Rock 42938, Pop 31113, Pop Rock 16180 — long-tail genres are where holiday/classical hide.

### Workflow model note
Holiday classification ALSO helps Truth 1: the `[Unknown Album]` holiday corpus needs album/artist recovery (album often recoverable from album_artist or folder name; VA → album_artist "Various Artists").

### Proxy filter + settings push (subagent A report, condensed)
- **Proxy** `proxy/server.py`: recursive `filter_json` (220-291) drops songs from JSON responses; matches **`title` + `genre` ONLY** (249, 277); `genre:`-prefixed keywords substring-match genre, plain keywords substring-match title (`is_filler` 122-136; default KEYWORDS at 73 already contain `christmas` + `classical`).
- **Coverage groups** (198-217): albums/search/playlists/live/suggested — mapped from config checkboxes filterAlbums/Search/Playlists/Live/Suggested; master switch `keywordFilterEnabled` (487-488); independent skip-heavy limiter (SKIP_MODE).
- **Settings push**: plugin `src/stats.rs:1227-1320 publish_filters()` POSTs `{excluded, weights, keywords, keywordFilter, coverage, skipMode}` to `{filterUrl}/filters`; runs inside stats task (`src/lib.rs:727`) every stats pass; **early-return gate at stats.rs:1234-1238 (keywordFilter off + skipMode none → no push — a new toggle MUST be added here)**. Proxy receiver `_publish_filters` 463-520.
- **ID matching already works**: proxy matches item `id` against pushed `excluded`/`weights` lists (146, 152) → pushing holiday/classical ID lists fits the existing pattern. Responses also carry `path` (is_song 141; plugin stats.rs:963-968 already extracts `/subsonic-response/song/path`).
- **ND_* tags invisible to proxy** (Subsonic Child has no custom fields) → filter must ride the push payload (ids/paths) or genre/title. **Design lean: push id/path lists from plugin (source of truth = in-file tags), drop under existing coverage rules — zero/false-positive-free vs keyword re-derivation.**
- **Config plumbing checklist for a new checkbox**: `src/config.rs` decl (~167), default (~473), `CONFIG_KEYS` (~620 — guard test `every_manifest_setting_is_loaded` 1429-1440 FAILS if manifest key missing), parse (~817), tests (1179/1290); `manifest.json` property after filterSearch (~316) + uiSchema control in group 2003-2110 (SHOW-rule pattern 2058-2070).
- **Tag writing**: constants `src/tags.rs:681-685` (ND_ACOUSTID/INSTRUMENTAL/ACOSTIC/ESSENTIA/REPLAYGAIN), generic read/write `is_checked` 689 / `mark_checked` 706 (value "1", TXXX/Vorbis-unknown/MP4-freeform via lofty), **no allowlist anywhere** — new flags need: constant + call sites + README:444-448 table + roundtrip test (tags.rs:826-842).
- **No holiday/classical classifier exists yet** — patterns to copy: `is_filler` whole-word (organizer.rs:1053-1072), soundtrack genre heuristic (organizer.rs:503-522), `detect_recording` genre/keyword scan (tags.rs:111-163).

### Pipeline / verify / Unknown chain / drain (subagent B report — actionable gaps)

**Pipeline order** (lib.rs:584-840 dispatch): walk → index → verify → group → cleanup → plan_move → plan_enrich (per batch) → cleanup sweep. Moves happen ONLY in `plan_move_step` (scan.rs:2404 → organizer.rs:1575+); **plan_enrich does zero moves** and runs AFTER moves (lib.rs:649-655). Filename rendered ONLY at plan time (organizer.rs:1362 `render_file_name`).

**TRUTH 1 gaps (Unknown survives because):**
- G1. **`album` tag is NEVER written by the plugin** (no `set_album` anywhere; folder gets folder_hint, tag doesn't) → `[Unknown Album]` persists (the 227-file corpus).
- G2. `artist` fill runs ONLY inside verify for still-unverified files (scan.rs:1308-1328); files exempt via mbid_album/ND_ACOUSTID_CHECKED never re-checked.
- G3. forceRefingerprintUnknownArtist short-circuit: send-gate scan.rs:1119 checks only `force_fingerprint` — files already carrying ND_ACOUSTID_CHECKED are dropped (scan.rs:1139-1148) → verify "completes" without re-fingerprinting.
- G4. `fill_missing_from_mb` fills only EMPTY fields (tags.rs:386,390) — "Unknown Artist"/"Unknown" non-empty → MB never corrects them.
- G5. `parse_filenames` yields track/artist/title only, never album/album_artist (organizer.rs:219-241); skipped if title OR artist non-empty (scan.rs:106-110).
- G6. Plan-time fallbacks fix PATHS not tags (folder_hint album, filename artist).
- G7. `collapse_album_artist` only unifies-artist albums; compilations return None (organizer.rs:469-476).
- G8. `Unknown Artist/` targets only COUNTED (scan.rs:2562), still created; singles artist fallback is literal "Unknown Artist" (organizer.rs:576).
- G9. Null-tag files dropped from grouping entirely (scan.rs:1644-1647) → never moved/enriched.

**TRUTH 2 gaps (drain blockers):**
- D1. **verify has NO give-up path**: `_process_verify_results` keeps any ok!=true file (scan.rs:1263-1267), `_complete_verify_job` re-enqueues forever (scan.rs:1396-1431), and `load_unverified` RECOMPUTES from flags/mbids (scan.rs:913-924) → permanently-failing files (ok:false: not-found/mtime/fingerprint) re-add every cycle → `group` defers (scan.rs:1529-1535) → **entire library stuck**. ← THE LIVE 45-FILE LOOP ON LIB1 (same 45 at 13:42Z and 14:32Z; "sidecar returned 0 results for 45 files, retrying").
- D2. Identity gate at group: no MBID/ISRC = 0.2 < minConfidence 0.6 → "failed" → skipUnverified routes to singles queue → plan_singles MOVES them (dest lib) — so unverified files DO leave /unsorted **only if group runs** (blocked by D1).
- D3. plan.skipped (target exists/dup name, organizer.rs:1506-1517) retried identically forever.
- D4. all-`kept` group → plan.moves empty → cross-library move skipped (scan.rs:2600 gates `!plan.moves.is_empty()`).
- D5. `cleanupNoAudioFolders` default off — **live config has it ON** ✓; pruneEmptyDirs ON ✓; excludePaths empty ✓; maxAlbumsPerRun=40000 ✓.
- D6. Library ROOT (/unsorted) never deleted by design (organizer.rs:1729/2073, scan.rs:2211) — sub-dirs are cleaned; root must stay (Navidrome library mount).

**D1 ROOT-CAUSE CONFIRMED LIVE (2026-12-09)** — the unverified list freezes `(path, mtime)` at build; any later TAG WRITE moves the file's mtime; sidecar validates mtime → `mtime mismatch, transient:true` → ok:false → `_complete_verify_job` (scan.rs:1396-1408) rebuilds `remaining` **keeping the stale mtime** ("Keep mtimes — the sidecar validates them") → mismatch on every retry → `processed 0 results (45 failed)` forever → group deferred → lib1 stuck. Evidence: stored vs disk mtimes — Blade Runner 1507161600→1796232022, Oasis 1795304432→1796405615, Whitney 1794012901→1796752948. lib2 unaffected only because its list is fresh.
- **Fix D1 design**: in `_complete_verify_job` remaining-build, use the job's `results` map: (a) `transient`/mtime-mismatch failures → replace stored mtime with `file_mtime(root.join(rel))` (tag writes don't change audio; fresh mtime = cache miss = re-fingerprint = correct); (b) file-not-found → drop entry (moved/gone; walk re-indexes at new path); (c) other hard failures → bounded attempts (KV counter, drop + warn after ~5). Then delete stale `scan.unverified.1` once (recompute rebuilds with fresh mtimes) to unblock lib1 immediately.
- Secondary note: `job_id = verify-{lib}-{run_id}` is stable per run; sidecar dedups (job_id, batch_index); plugin DELETEs job after each completion → next retry POSTs fresh ✓ (retries DO re-run; they just always mtime-mismatch).
- F1. **No rename-after-tag-write exists anywhere.** Title writers: `essentia_apply_verdicts` (scan.rs:4355/4366/4390/4400) and `fill_missing_from_mb` (tags.rs:387) — neither renames. Filename only re-renders on NEXT pass plan_move, and can be blocked (target exists/dup) or skipped (moves empty). → Need rename-on-write in apply (reuse `render_file_name` + sidecar rename + move_file_cross_device).

**Rating system:** (PENDING subagent ses_da4c4ae4fffeJ7bwOe5ikRuU5K)

### Rating system (subagent C report — gaps vs user spec)
**Works as designed (tested):** star math (bands 85/55/5, ignore, −0.5 skip, full-listen forgiveness, 0.5 rounding, cap), starMinSamples gating, loved-threshold star/unstar, album NFO-priority averaging, move re-key/prune, push plumbing (Navidrome setRating / Lidarr PUT / LB POST), stats→stats_heavy cadence.
**Gaps (numbered = report G-list):**
- R1. **No cross-source AVERAGE** — seeding is highest-wins priority (Lidarr→Discogs→seed, stats.rs:458-537); user spec says avg of multiple sources → CHANGE to avg.
- R2. **No base-rating config exists** — seed curve hard-coded: loved→3.0, +1★/5 plays, cap 4.5 (seed_initial_rating stats.rs:191-206).
- R3. **Half listen earns +0.5 in code** (stats.rs:173→183; manifest:2135, README:170 document it) — user spec never mentioned half-listen credit (verified against original message) → **keep +0.5, no conflict** (earlier "user says 0" attribution was an error).
- R4. **"No rating → skip" not enforced** — publish writes setRating even for 0.0 (stats.rs:662-673); Lidarr/LB pushes DO skip 0★ (732/822) → make Navidrome consistent.
- R5. **Navidrome pull reads stars/loved only, never numeric rating** — webhook getSong drops the `rating` field (webhook:4249-4262); pull forces 3.0★ (stats.rs:927); already-tally'd tracks skipped entirely (915-917) → manual ratings never imported/updated.
- R6. **Differ-check missing on Lidarr + LB pushes** (re-push 50/pass every time); Navidrome differ is vs own last-written, not server truth.
- R7. **Most-recent-rating-date source-of-truth: ABSENT** — StarTally has no timestamps (stats.rs:116-136), no dates read from any API → manual changes get overwritten → ASK scope.
- R8. Artist/album playcounts pulled by webhook (server.py:1733-1763) but dashboard-only; only track userplaycount seeds.
- R9. LB numeric ratings never read back (feedback = loved/hated only, favorites.rs:647-718).
- R10. Dead config: librefmUser/librefmPassword parsed but never read.
- R11. **Double-scrobble bug**: scrobbleProvider=librefm + lastfmScrobble both true → scrobble() twice (stats.rs:547-570).
- R12. Doc contradictions: config.rs:183 (rating "never written to file" — writePlaycount writes RATING), config.rs:199 (pull "on startup" — actually every stats task), config.rs:427 (MusicBrainz ratings — none exist), scan.rs:3548 (meta_refresh "updates ratings" — never calls publish).
- R13. Dashboard "ratings published" always 0 (heartbeat lacks key, lib.rs:768-780 vs webhook:2991).
- R14. Latent: Discogs as_f64 may miss string numbers; Lidarr 0-5 vs 0-10 scale suspicion; hard-coded starred cache path.
**Assumed fixes (no question needed):** R1 avg replaces highest-wins (user explicit), R4 skip-0 like other pushes, R11 double-scrobble, R13 dashboard key, R12 doc fixes.

## Code map

## Incident log

### 2026-12-09 ~15:30-17:24Z — navidrome.db SQLITE_CORRUPT_INDEX (transient, healed)
- **Symptoms**: 16× `database disk image is malformed` (sqliteCode=11, extended=267=SQLITE_CORRUPT_INDEX) on `UPDATE album`/scanner phase-3 refresh + one `UPDATE user` context-deadline; scanner `Finished with error` at17:24. First error15:30:44 (≈ right after D1 deploy → tag-write/rescan storm).
- **State at assessment (17:40)**: full `PRAGMA integrity_check` = **ok**; errors STOPPED when scanner gave up (17:24); WAL was287MB (dead frames, already checkpointed but never truncated).
- **Actions**: hot backup `/data/db-backups/navidrome-20261209-1745.db` (562MB, quick_check ok); `wal_checkpoint(TRUNCATE)` → WAL0 (main db unchanged — reclaim only); recurrence watcher `watch_db_corruption.ps1` (60min).
- **Working theory**: intermittent I/O-layer fault under scanner write-storm (NOT the morning SMB cause — nothing touched the file over SMB since recovery; plugin writes files+mysql-sidecar KV only, never navidrome.db). If it recurs → full rebuild via the morning playbook (healthy-table copy + FTS backfill + triggers + swap).
- **Sidecar note**: essentia status polls sometimes lose to GIL-hogs during heavy analysis (5s timeout → "unreachable ×20" give-ups; files self-heal by re-queue). Candidate fix: poll timeout 5s→15s (round stays <30s callback deadline due to transport-break).

### Incident #2 — 2026-12-09 ~23:41Z: SQLITE_CORRUPT_INDEX recurred ONCE — **diagnosed transient, not persistent**
- Same album (`6xWF7x1Mb8rjxi1w2WFrv5`) as incident #1; occurred mid-rescan (scanner session + deploy-triggered rescans + "already scanning" contention).
- **Evidence it is NOT a corrupt index**: full `integrity_check` ok, FTS5 `integrity-check` ok, simple column no-op updates on the failing row pass, AND the exact full-column UPDATE the scanner runs passes ×2 — a real corrupt index fails deterministically.
- Assessment: transient garbage page-read under heavy concurrent write load (storage/WAL pressure), non-fatal — the row's metadata refresh is skipped and retried next scan. Incident #1 (morning, SMB-opened file) WAS real corruption and was fully recovered.
- Actions: hot backup `/data/db-backups/navidrome-20261209-1745.db` intact, WAL kept truncated, recurrence watcher re-armed for 3h (`watch_db_corruption.ps1`).

## Sidecar deployment facts (this session)
- Portainer REST: http://192.168.0.21:9000/api, X-Api-Key (endpoint 13). No MCP configured in session.
- Container exec start route: `POST /api/endpoints/13/docker/exec/{execId}/start` (NOT /api/exec/{id}/start).
- File read from container: `GET /endpoints/13/docker/containers/{cid}/archive?path=...` (tar; exec streams are hijacked, unreadable by urllib).
- Helper: `C:\Users\kgrae\AppData\Local\Temp\opencode\push_sidecar.py` (--check | sidecar-name | all) — newline-normalized compare.
- Navidrome admin creds live in navidrome.db plugin.config JSON (read in-container only, NEVER over SMB).
