# Love / Favorites & Star Rating System — Code Audit

*As of commit `9f63442` (deploy pending). Source: full code map + live-config audit, 2026-12-09.*

## Data model
- **`StarTally`** in the plugin KV (`star.tally.{fnv1a64(abs_path)}`): `full`, `half`, `skips` counters, `loved` flag, path/id/title/artist display fields. Re-keyed on organizer moves (`migrate_star_tally`), pruned when files vanish (`prune_star_tallies`), previewed in dry-run reports (`star_summary`).
- **Derived rating** = `clamp(full + 0.5·half − 0.5·skips, 0, 5)`, rounded to half stars (`star_credit`/`star_rating`). A full listen also **forgives one prior skip**.

## Observation (input)
- The `stats` task runs every `statsPollMinutes` (live: **5 min**) and diffs `getNowPlaying` transitions. Per ended listen, a band is classified (`star_band`, live: **≥85% Full, ≥55% Half, <5% Ignore**, else Skip):
  - **Full** → `full+1` (= playcount), forgives one skip
  - **Half** → `half+1` (0.5★)
  - **Skip** → `skips+1` (−0.5★)
  - **Ignore** → nothing (a momentary tap neither helps nor hurts)
- Gates: `playbackStatsEnabled` + `starTallyEnabled`.

## Seeding (first sight of a file only — `full+half+skips == 0`)
1. Baseline = Navidrome `playCount`; upgraded by **Last.fm/Libre.fm** `userplaycount` when `lastfmImportPlaycount` is on.
2. `loved` from **Last.fm** `userloved` (when import-playcount or favorites-sync is on), else from **ListenBrainz** feedback (`score=1` matched by recording MBID, file tags read once).
3. **External ratings collected → AVERAGED** (`avg_rating`): Lidarr track rating + Lidarr album rating + Discogs community rating (`useCommunityRatings` + token).
4. If an average exists → seed straight from it (`seed_from_rating`, loved = avg ≥ 3). Otherwise the **base curve** (`seed_initial_rating`, now configurable): loved → `lovedBaseStars` (3.0), playcount → +1★ per `playsPerStarStep` (5) plays, capped at `baseRatingCeiling` (4.5).
5. **Navidrome's own numeric rating** (pulled via the webhook's `getStarred2`+`getSong` cache) seeds directly when present; starred-without-rating gets the loved floor.

## Publishing → Navidrome
- The `stats_heavy` task (self-re-enqueues while it makes progress) publishes tallies with ≥ `starMinSamples` (3) listens:
  - **`setRating`** with the rounded integer — differ-checked against `star.pub.*` (last value *we* published); **net-0 tallies publish nothing** (0★ reads as "unrated" in Navidrome anyway).
  - **Loved/favorite**: `star`/`unstar` at `lovedThresholdStars` (3.0), independent of the rating write.
  - Budget: 10 publishes / 6 s per pass; the count is stored (`star.lastpub`) and shown on the dashboard heartbeat.
- When `writePlaycount` is on, the same values also land in the file's **FMPS/RATING + LOVED** tags.

## Third-party OUT (pushes, all inside `publish_star_ratings`)
| Target | Gate | What | Differ-check |
|---|---|---|---|
| **Lidarr** | `ratingSyncWriteToLidarr` + url/key | track rating (artist/title lookup) + album rating (NFO `<rating>` priority, else mean of the album's tallies) | `rating.pub.la/lt.*` (last pushed value) |
| **ListenBrainz** | `listenbrainzScrobble` + MB token | track (recording MBID), album (release → release-group via MB cache), artist (mean of that artist's tracks) — 0–5 → 0–100 | `rating.pub.lb.t/a/r.*`, and the push only counts when the HTTP call **succeeded** |
| **Last.fm / Libre.fm scrobbles** | full listens only | exactly **one** target: provider `librefm` → Libre.fm only; provider `lastfm` or the `lastfmScrobble` toggle → Last.fm (the double-post bug is fixed) | n/a (scrobbles, not ratings) |
- All pushes are budgeted (Lidarr 50 ops/5 s, LB 50 ops/5 s) and skip 0★.

## Third-party IN (pulls)
- **Last.fm / Libre.fm**: track playcount (`track.getInfo`), loved flag, full loved list (`getLovedTracks`, paged) — favorites sync + seed inputs. *No numeric ratings exist on these services (by API design).*
- **ListenBrainz**: loved/hated feedback (`get-feedback`) → seed `loved`. *Numeric LB ratings are not read back (push-only).*
- **Lidarr**: album/track ratings (`GET`) → seed inputs.
- **Discogs**: community rating (search) → seed input.
- **Navidrome**: `getStarred2` + `getSong` (via webhook cache file, refreshed ~5 min) → seed inputs — starred flag **and** numeric rating.

## Favorites sync (the love side)
- The `favsync` task runs every `favoritesSyncMinutes` (30), skipped while the organize pipeline is active, capped at `favoritesSyncMax` (500):
  - **Last.fm ↔ Navidrome stars**, additive-only by default; `favoritesSyncBidirectional` makes unstar propagate too (Last.fm "unlove").
  - **ListenBrainz loved → Navidrome star** (additive), matching by MBID from file tags.
- A separate `historySync*` flow (webhook-side, hourly) mirrors *listen history* to/from Last.fm/Libre.fm/ListenBrainz for the dashboard — it does **not** touch ratings.

## Sync/mirror semantics ("when they differ")
- **Navidrome**: our publish compares against the last value *we* wrote (`star.pub.*`), not Navidrome's current DB value — a manual UI rating on a tracked track is overwritten the next time our tally changes. The pull only seeds files with **no tally yet**, so it never fights an existing tally.
- **Lidarr / ListenBrainz**: compare against the last value *we* pushed (`rating.pub.*`).
- **"Most recent rating date wins"**: no source exposes a rating date (Lidarr ratings, Discogs community, LB rating API, Navidrome setRating — none return timestamps), so conflict resolution degrades to the differ-checks above. If a source later exposes dates, the `rating.pub.*` values are the natural place to attach them.

## Known limits / quirks
- Half-star precision is lost at the Navidrome boundary (`setRating` takes an integer round).
- ListenBrainz numeric ratings aren't read back; Last.fm has none; artist/album playcounts pulled by the webhook are dashboard-only (only track playcount seeds).
- `librefmUser`/`librefmPassword` are parsed but unused (Libre.fm reuses the Last.fm credentials).
- Test coverage: band math, skip forgiveness, min-samples, `avg_rating`, seed curve — all host-tested; the publish/pull/push paths live under the wasm-only `host_stats` module (no host tests).
