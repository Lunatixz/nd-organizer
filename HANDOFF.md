# Session Handoff — 2026-12-14 (read first when picking up)

Read `AGENTS.md` first (repo rules: scope = this repo + 5 sidecar dirs only — `acoustid/ webhook/ proxy/ mysql/ essentia/`; Navidrome = logs + plugin config edits only, NEVER Navidrome's own code), then **this file** → `task_plan.md` (phase detail) → `findings.md` (audit detail) → `progress.md` (session log).

## 2026-12-14 session (v3.1.10 → v3.1.12, all pushed)
- **v3.1.10 (`bee2be1`)**: artist-name render pollution fix — `strip_render_artifacts` + `repair_artist` (year-gated so Sum 41/Maroon 5/The 1975/blink-182/2 Chainz safe) applied in `tags_from_filename`, `parse_file_artist`, `build_group_plan`, `build_plan`, `singles_target`, `plan_singles_step`, force-fingerprint writeback. Fixes `Olivia Rodrigo Singles (1994) 03/Singles` artist folders (Lidarr file format `{artist} {album} ({year}) {track} - {title}` re-ingested as artist when tags empty). 126 tests.
- **v3.1.11**: (1) plan_singles pre-arm — successor task enqueued BEFORE the cross-device apply, queue trimmed only after (no more stranded singles on 30s deadline deaths); (2) duplicate rule per spec — same song/album/track now routes EXTRA copies (incl. different sizes) to Singles, winner = largest file (was: different-size pairs stayed and collided on the target name); (3) mood write path (queue #3) — new `write_essentia_moods` (budget-capped, own `essentia-mood:` KV key so it can't poison the genre cache, `mood_present` fetch gate) wired into plan_enrich + meta_refresh when genreSource != essentia; AudioMuse doesn't expose per-track mood so this is the only writer; (4) G9 visibility log for null-tag index entries; (5) removed dead `_check_order.py`/`_trace_scan.py`.
- Live checks: `librefm_user/password` ARE read now (favorites.rs:243-253) → old R10 stale; `enrich.stash.1/2` gone (old #7 resolved); genreSource=musicbrainz (mood gap was real).
- **v3.1.12**: (1) **librefmSessionKey wiring** — config field (decl/default/CONFIG_KEYS/parse/test + manifest schema+uiSchema), `favorites.rs session()` and webhook `as_session()` use it directly (skips Libre.fm's broken getMobileSession); stale scrobble_provider doc fixed. Fresh `auth.getToken` obtained (16:18Z) — **awaiting user browser approval** (URL in session); after approval run auth.getSession and PUT `librefmSessionKey`. (2) **Lidarr setRating 405/409** → full-resource PUT: album = GET→inject `ratings.value`→PUT; track = PUT the full list resource (partial `{"ratings"}` bodies rejected; also can't wipe sibling fields). Live verify BLOCKED: Lidarr itself 500s on `GET /api/v1/album` ("Sequence contains more than one matching element" at `AlbumResourceMapper.ToResource` line51 — duplicate-data bug in THEIR db) and is importing 30,483 files.
- **Portainer MCP (global, lean)**: stdio server `~/.gemini/config/mcp/portainer.py` (tools: ps/inspect/logs/exec, all output ≤4000 chars) registered in `~/.gemini/config/mcp_config.json` with key `ptr_5cXp…` — replaces the dead `uv --with portainer-mcp` entry (that package never loaded). Smoke-tested: ps=52 containers, exec works. **Tools appear next session** (MCP loads at session start).
- **Deployed**: .ndp built + copied to `\\192.168.0.21\opt\navidrome\data\plugins\` (rescan + re-enable pending user).

> Prior HANDOFF.md (2026-12-13) superseded — recover with `git show c795bde:HANDOFF.md`.

> Prior HANDOFF.md (2026-10-20, v3.1.7) superseded — recover with `git show 058f2fa:HANDOFF.md`.

## Standing rules (user directives — do not violate)
- **Commit and push when finished.** Gates before every deploy: `cargo clean -p nd-organizer` + `clippy --all-targets -D warnings` + `cargo test` (122) + `wasm32-wasip1` build + `py_compile` changed .py.
- **Rate discipline** (stored memory `api-rate-discipline`): never hammer external APIs — one request stream at a time, ≥12s spacing for rate-limited hosts (libre.fm Cloudflare 429/1015 after ~3 rapid calls), ≥10min backoff after any 429, stop testing endpoints proven broken/Pro-walled (last.fm reads = error 33). Local services (Navidrome, Portainer, KV, sidecars) are unthrottled; Lidarr keeps its in-plugin 5s throttle.
- **NEVER open navidrome.db over SMB** — sqlite3 inside the container only (this caused the Dec-7 corruption).
- Write `.ps1`/`.py` files to disk before running (inline pwsh strips `$`).
- Releases: `pwsh -NoProfile -File D:\nd-organizer-src\scripts\build.ps1` (no `-Install` = build only).

## Git state — clean and pushed
- Working repo: **`D:\nd-organizer-src`** (branch `main`). Origin = `https://github.com/Lunatixz/nd-organizer.git`.
- **`main` = `0f7cb3e`, pushed 2026-12-12** (`7bebc3a..0f7cb3e`, 14 commits, 18 files, +2621/−510). GitHub API `pushed_at` confirms. Top commits: `0f7cb3e` FM sync keys+push+auth, `c505d9e` post_group resume, `fa39063` cleanup pre-arm, `30e2fbb` replaygain removal, `dd8a3ea` incident docs, `7952d0b` docs.
- **Second clone `D:\GitHub\nd-organizer`** = stale duplicate (that caused the "last push 12 days ago" confusion — it sat at `7bebc3a` = Dec 1). Fast-forwarded to `0f7cb3e` on 12-13. **Do not commit there** — mirror only; all work happens in `D:\nd-organizer-src`.
- Release build green: `dist\nd-organizer.ndp` (737,922 B), `nd_organizer.wasm` (2,128,439 B).
- Docs-only commits need no gates; code changes need the full gate suite.

## Live system state — verified 2026-12-13
- **Navidrome DB corruption is FIXED (declare it).** FTS rebuild done 12-12 in one transaction (backup: `/data/db-backups/navidrome-pre-fts-rebuild-20261212.db`; integrity ×3 ok). Verified today via Subsonic `getScanStatus` (`scan_check.ps1` in Temp): `scanning=false`, **`lastScan=2026-12-13T14:37:56Z`** (fresh — was stuck at 2026-12-10), `count=68003`, `folderCount=11098`, **`error` field absent** (the stale "database disk image is malformed" for album `0YHhmuIZ…` is gone). A clean full scan completed after the rebuild → **missing-files root cause resolved** (user-facing confirmation still owed).
- taskqueue unblocked 12-10: 480 blocking pending cleanup tasks deleted (backup `taskqueue-backup-20261210-1217.db`); `plan_move` completed 12-12 10:16 (drain milestone).
- Plugin + webhook **deployed at `0f7cb3e`** (12-12, after plan_move milestone — this superseded the Phase-7 held deploy of `112464b`+`9f63442`; verify live sha matches when convenient).
- FM sync: lastfm push works (500 plays/cycle), lastfm pull Pro-walled (error 33), ListenBrainz pull 52,733 ok, **libre.fm auth is the open item** (below). Live config: `scrobbleProvider=librefm`, `librefmApiKey` c55d14… / `librefmApiSecret` afc32f… (32ch) saved, `librefmUser=Kgraer`.

## Libre.fm auth — root cause proven, exact wiring steps (TOP PRIORITY)
Probe rounds + today's run (`fm_oauth_test.py` in Temp) establish:
- **`auth.getMobileSession` is broken server-side** for every token shape (error 4/6; pylast issue #168 since ≤2016). Dead — never retry it.
- **`auth.getToken` works** — but libre.fm ignores `f=json` and returns XML: parse `<token>(.*?)</token>` from the raw body.
- **`auth.getSession {token}` is the correct exchange method** (today: fresh token → **error 14 "This token has not yet been authorised"** — not error 6/4, so the method exists). The token must first be **approved in a browser** (OAuth web flow — exactly what Multi-Scrobbler does; source: `LastfmApiClient.ts` `getAuthUrl()`/`authenticate()`).
- **Flow to implement:**
  1. `auth.getToken` → fresh token (space ≥12s from any prior libre.fm call).
  2. Hand the user authorize URL: `https://libre.fm/api/auth?api_key={librefmApiKey}&cb={urlencoded}` — MS default cb shape is `{base}/librefm/callback`; for a manual flow `cb=https://libre.fm/` works (authorized token lands in the URL bar for copy).
  3. User approves while logged in as Kgraer → pastes the authorized token back.
  4. `auth.getSession {token}` → `session.key`.
  5. Wire the key: new config field **`librefmSessionKey`** (manifest.json + config.rs + CONFIG_KEYS + parse) used **directly** by webhook `as_session` (server.py ~:1550) and plugin `favorites.rs session()` (:378) when set — skip `getMobileSession` entirely. Fix stale doc comment config.rs:225-227 (mentions removed `librefmUrl`/`librefmSessionKey` fields).
  6. Gates → deploy → verify: webhook `/history` push to librefm + plugin favorites sync.
- Probe script: `C:\Users\kgrae\AppData\Local\Temp\opencode\fm_oauth_test.py` (pulls config live, signed POST, 12s spacing).

## Open work queue (code fixes — gates → commit → push each)
1. **Libre session-key**: CODE DONE (v3.1.12) — remaining: user approves the browser URL (token `929671ee70dc87ad2fad7cfc7b929dcd`, key `c55d14bb…`, approve at `https://libre.fm/api/auth?api_key=c55d14bb5a92a23c5909718b5bcd3079&cb=https://libre.fm/`), then `auth.getSession {token}` → PUT `librefmSessionKey` → verify favorites sync + webhook /history push.
2. **Star ratings re-push**: Dec-7 rebuild wiped Navidrome-side ratings while `star.pub` KV markers persist → differ-check blocks re-push. Need a re-push policy (clear markers on rebuild-detect or force once). min-samples=3 also gates new plays.
3. ~~Mood write path~~ **DONE v3.1.11** (`write_essentia_moods` in plan_enrich + meta_refresh).
4. ~~Matching rule 4 inverted~~ **DONE v3.1.11** (different-size extras → singles, winner = largest).
5. **Cleanup infinite re-walk loop**: watch — cleanup.stack.1/2 both mid-walk live (8KB/6KB); post_group resume + pre-arm landed, verify stacks drain instead of re-growing.
6. ~~plan_singles 30s deadline deaths~~ **DONE v3.1.11** (pre-arm before apply, queue trimmed after).
7. ~~lib1 enrich.stash.1 stuck~~ **RESOLVED** (stash keys gone live 12-14).
8. **Lidarr setRating**: CODE DONE (v3.1.12 full-resource PUT) — live verify blocked by Lidarr's own `/album` 500 (duplicate data in AlbumResourceMapper) + 30k-file import; re-probe after import settles.
9. ~~User decisions pending: last.fm Pro key or drop lastfm from historySyncSources~~ **RESOLVED 12-14: user will not pay for Last.fm Pro** — multi-scrobbler's Last.fm SOURCE disabled (`enable:false`, backup `config.json.bak-prelfmsourcedisabled`); Last.fm CLIENT kept (free scrobbling works). Note: nd-organizer's own `lastfm` historySync pull is Pro-gated too — keep `lastfm` out of `historySyncSources` (default already includes it — consider trimming to `librefm,listenbrainz`). **listenbrainzScrobble offer** still open.
10. Residuals in task_plan: G2/G7/G8/G9 (G9 now has visibility log), Phase 4 acoustic-coverage verify, F1 rename-on-title-write (self-heals at next plan_move while enableLibraryRename+force are on), Phase 7 live-verify (ratings dashboard count, holiday titles flowing, Lidarr activation log line).

## Key environment cheat-sheet
- Navidrome `http://192.168.0.21:4533` — login Kgraer / `Kmpfni58511G!` → `x-nd-authorization: Bearer`; plugin `GET/PUT /api/plugin/nd-organizer` (config is a JSON string).
- Subsonic: `u=Kgraer&t=md5(pw+salt)&s=salt&v=1.16.1&c=probe&f=json`; `/rest/startScan`, `/rest/getScanStatus` (one-shot helper: `scan_check.ps1` in Temp).
- Portainer `http://192.168.0.21:9000/api`, header `X-Api-Key: ptr_myMlvL+coFnGCxfEj7tqAa6C/E9i+mVVxsWVZp8w6k0=`; container `audiomuse-navidrome-navidrome-1`; sidecars `nd-organizer-{webhook,essentia,acoustid,mysql,mariadb,proxy}`; exec pattern: `POST /endpoints/13/docker/containers/{cid}/exec {Tty:true,Cmd:["/bin/sh","-c","echo <b64>|base64 -d|sh"]}` → `POST .../exec/{id}/start` (strip ANSI; char-code output = decode per-line ints).
- KV: `POST http://192.168.0.21:8098/kv {op:"get"|"list",…}` → `$r.result.value` / `.keys` (base64).
- Helper scripts: `C:\Users\kgrae\AppData\Local\Temp\opencode\` — `db_fts_rebuild.ps1`, `kv_get.ps1`, `scan_check.ps1`, `fm_oauth_test.py`, `push_sidecar.py`, `verify_libre_keys.ps1`.
- Deploy hygiene: plugin reload **auto-disables** (re-enable after) and **clears the task queue** — deploy between cycles; pipeline self-heals by re-grouping.
