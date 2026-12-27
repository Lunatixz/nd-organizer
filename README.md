![nd-organizer](https://raw.githubusercontent.com/Lunatixz/nd-organizer/main/images/landscape.png)

# nd-organizer

[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/Rust-1.75+-orange.svg)](https://www.rust-lang.org/)
[![Navidrome](https://img.shields.io/badge/Navidrome-Plugin-green.svg)](https://www.navidrome.org/)
[![Docker](https://img.shields.io/badge/Docker-Sidecars-blue.svg)](docker-compose.yml)
[![GitHub release](https://img.shields.io/github/v/release/lunatixz/nd-organizer)](https://github.com/lunatixz/nd-organizer/releases)

> **Note:** Code was developed with the help of an AI assistant under the supervision of a human developer.

> **Optimized for [Navidrome](https://www.navidrome.org/) +
> [AudioMuse-AI](https://github.com/NeptuneHub/AudioMuse-AI) +
> [Symfonium](https://symfonium.app/).**
> The proxy filter, similar-songs routing, and playlist handling are tuned for
> this stack. Other Subsonic servers work, but this trio is the primary target.

A [Navidrome](https://www.navidrome.org/) plugin (Rust → WebAssembly, packaged as
`.ndp`) that organizes your music library — slowly and accurately:

- **Full-library scan** reads every file's tags into a persistent index, then
  groups files into albums by their **metadata** (MusicBrainz IDs / ISRC), not
  by their folders — so scattered songs that belong to one album are recognized
  as one album instead of a pile of "singles".
- **Identity verification before anything moves**: files with no reliable ID
  (MBID/ISRC) are fingerprinted via an **AcoustID sidecar** (Docker) so a song
  is only paired to an album when it's actually identified. Unverified files
  are routed to the artist's Singles folder.
- **Classifies albums** (Soundtrack > Various Artists > Singles > Normal) and
  renames folders/files to your schemas:
  - Soundtracks → `Various Artists/Sound Tracks/{album} ({year})`
  - Compilations → `Various Artists/{album} ({year})`
  - Singles / incomplete albums → `{albumArtist}/Singles/` (flat - album info lives in filename + tags)
  - Everything else → `{albumArtist}/{album} ({year})`
- **Preserves recording source**: live/bootleg tracks get `(Live)`/`(Bootleg)`
  suffixes so they never collide with the studio release.
- **Duplicates**: two files that are the same album, artist, title, track **and
  identical size** are confirmed duplicates; the loser is moved to the artist's
  `Singles` folder (filename disambiguated, e.g. `Title (from Album).flac`, so it
  never overwrites existing singles).
- **Filler tracks**: intro/outro/interlude tracks (keyword-configurable) are
  filtered out of **every media response** by the **Navidrome filter proxy** (except explicit user searches)
  (an explicit search still returns them). **Albums stay whole and files are
  never moved.**
- **Skip-content limiter**: skip-heavy (low-star) tracks never dominate your
  queues — choose `exclude` / `third` / `lessThanHalf` (default) / `half` /
  `none` for how much may appear. No files moved.
- **Holiday & classical filter**: every file is classified into persistent
  in-file tags (**`ND_HOLIDAY`** / **`ND_CLASSICAL`** — genre + title analysis)
  and one checkbox (`filterHolidayClassical`) drops those titles from returns
  through the proxy, following the same per-list coverage checkboxes as the
  keyword filter. Off by default; no files are moved.
- **Favorites sync**: Navidrome (the hub, Subsonic stars) <-> Last.fm loved
  tracks; any Subsonic-compatible client participates automatically through
  server-side stars.
- **Playback stats**: tracks plays vs skips and builds an
  **"Top Picks"** Navidrome playlist of the highest-weight songs.
  Weights + skip-heavy flags are published to the **filter proxy**, which
  re-sorts returned song lists so skipped tracks sink. A full play forgives a
  skip, and only net-negative tracks (skipped more than ever played fully, past
  a user-set cap) are removed — songs you occasionally skip stay hearable, and
  **no files are moved**.
- **Star rating + playcount (0–5.0)**: every listen is classified by its playback
  percentage into a **full star** (≥ `starFullPlayPercent`, default 85%), a
  **half star** (≥ `starHalfPlayPercent`, default 55%), or a **skip penalty**
  (below it). Full listens earn **+1.0★ and +1 playcount**; half listens **+0.5★**;
  skips are a **−0.5★ penalty** that a later full listen **forgives**. The rating
  is stored in the plugin's own storage (durable via `persistenceBackend = mysql`)
  and **published to Navidrome's native rating** (`setRating`) once a track has
  ≥ `starMinSamples` listens — the 0.5 precision lives in the plugin DB. Full
   plays can optionally be **scrobbled to Last.fm** (`lastfmScrobble`) and/or
   **ListenBrainz** (`listenbrainzScrobble`); the baseline can be
   **imported from Last.fm** (`lastfmImportPlaycount`).
   **The playcount itself never reaches file tags unless `writePlaycount` is on.**
- **Refreshes metadata + artwork** from MusicBrainz, Cover Art Archive, Apple
  Music (artwork, artist bios/images, album notes), Last.fm, Discogs
  (credits/styles), TheAudioDB (artwork/genre fallback), and Genius (lyrics);
  reads/writes Kodi-style `album.nfo`/`artist.nfo` sidecars.
- **Integrates with Lidarr** (metadata/classification source, optional Lidarr
  naming schema, force-search for incomplete **monitored** albums, and
  **activation of incomplete albums Lidarr knows but doesn't monitor** —
  monitor + `AlbumSearch` so the download lands back in your inbox for the
  next pass) and
  **AudioMuse-AI** (acoustic BPM/key/mood tags, re-sync after renames).
- **Player-friendly**: runs only when nothing is playing (`runOnlyWhenIdle`), in
  small background batches, and **triggers a Navidrome rescan after every album
  it moves** so no song ever goes offline.
- **Safety**: dry-run default, full change history with **rollback**
  (`rollbackRunId`, auto-pruned after `rollbackRetentionDays`), metadata-only
  backups, per-run reports + a live status feed with album plans and a rollback
  callout.
- **Bidirectional sync**: ratings, loved/hearts, and playcounts sync across
  Navidrome, Last.fm, ListenBrainz, and Lidarr. Album, artist, and track level
  where supported. See [Rating & Favorites Sync](#rating--favorites-sync) below.
- **Favorites sync (independent)**: Navidrome ↔ Last.fm/Libre.fm loved tracks
  sync on its own schedule (default: every 30 minutes), independent of the main
  organize pass. Bidirectional when `favoritesSyncBidirectional` is enabled.
- **Force fingerprint**: Re-fingerprint ALL files via AcoustID even if they
  already have a MusicBrainz ID (`forceFingerprint`). Useful for refreshing
  identity verification across the entire library.
- **Verify instrumental**: Trust-but-verify — tracks labeled "(Instrumental)"
  are verified via Essentia and stripped if not truly instrumental. Tracks that
  ARE instrumental but not labeled get "(Instrumental)" appended.
- **Verify acoustic**: Same trust-but-verify pattern for acoustic performance
  via the sidecar's voice/instrumental classifier + vocal-energy ratio (librosa
  HPSS fallback). Strips false labels, appends when missing.
- **Background metadata refresh**: When the organize pipeline is idle,
  periodically fills MISSING metadata for files across ALL libraries without
  organizing — verify-first: each file's current tags are read from disk, and
  only gaps are processed (ReplayGain, genre, acoustic tags, MBIDs, album.nfo,
  artwork). Never assumes a file was enriched by an organize pass before.
  User-gated (`metaRefreshEnabled`), respects existing enrichment settings.
- **Unified metadata writing**: Metadata sources are queried in priority order
  and fill gaps as they resolve; the `album.nfo`/`artist.nfo` sidecars are
  written once at the end, after all sources have been queried.

## Prerequisites

Before enabling features, configure the required API keys and sidecar URLs:

| Feature | Required | Config Keys |
|---------|----------|-------------|
| **Identity verification** | AcoustID sidecar | `acoustidUrl` + `acoustidApiKey` |
| **Favorites sync** | Last.fm/Libre.fm account | `lastfmApiKey` + `lastfmUser` + `lastfmApiSecret` + `lastfmPassword` |
| **Scrobbling** | Last.fm/Libre.fm OR ListenBrainz | `scrobbleProvider` + provider credentials |
| **Lidarr integration** | Lidarr instance | `lidarrUrl` + `lidarrApiKey` |
| **Filter proxy** | nd-organizer-proxy sidecar | `filterUrl` |
| **Webhook dashboard** | nd-organizer-webhook sidecar | `logWebhookUrl` |
| **ML analysis** | nd-organizer-essentia sidecar | `essentiaUrl` |
| **Acoustic tags** | AudioMuse-AI sidecar | `audiomuseUrl` (+ `audiomuseToken` if required) |
| **Credits** | Discogs account | `discogsToken` |
| **Artwork/genre fallback** | TheAudioDB account | `theAudioDbKey` |
| **Lyrics** | Genius account | `geniusToken` |
| **MySQL persistence** | MariaDB + MySQL sidecar | `persistenceBackend=mysql` + MySQL credentials |

## How it works (pipeline)

1. **Scan** — a chunked, resumable walk reads tags (`filesPerScanTask` per task)
   into the plugin's KVStore. Re-scans are incremental (mtime-cached), so it's
   slow-and-accurate, not repeated.
2. **Verify** — files with a MusicBrainz ID or ISRC are verified. Files without
   one are fingerprinted via the AcoustID sidecar to obtain an album MBID.
   Files that still can't be identified are routed to Singles (reported).
3. **Group** — verified files are grouped into albums by album MBID, or by
   album artist + album + year. Files with no usable tags fall back to
   **filename parsing** (`parseFilenames`), and files sharing an audio
   fingerprint across the library are reported as **possible duplicates**
   (`detectDuplicates`).
4. **Plan** — each album group is planned in batches (`albumsPerTask`): target
   folder/file names from your schemas, duplicate detection, plus
   **auto-tagging** missing fields from the MusicBrainz release tracklist
   (`autoTagFromMB`).
5. **Apply** (only in `mode: apply`) — moves files + sidecars, handles
   duplicates, records every change for rollback, and triggers a Navidrome
   rescan per album. Tag/enrichment passes also run here: **ReplayGain** loudness
   tags via the acoustid sidecar (`writeReplayGain` + `replayGainMode` /
   `replayGainReference`), artwork, lyrics, acoustic tags, `album.nfo` /
   `artist.nfo`, and the optional no-audio-folder cleanup
   (`cleanupNoAudioFolders`).
   **Instrumental/acoustic verification** runs as background jobs (batched to
   the Essentia sidecar, polled later — it never blocks the run) and
   reconciles the `(Instrumental)` / `(Acoustic)` title labels + file flags.
   Every file is classified into the **`ND_HOLIDAY` / `ND_CLASSICAL`** category
   tags here and in the metadata refresh. Incomplete albums Lidarr knows but
   doesn't monitor are **activated** (monitor + `AlbumSearch`) so their
   downloads re-enter the inbox.

**Feeder flow:** new music lands in the inbox library (`/unsorted` by
convention) and is processed into the destination collection (`/music`), then
the inbox is swept empty (dirs pruned, `cleanupNoAudioFolders`). Processing
history lives **in the files themselves** (`ND_*` tags), so idle re-checks
never redo work — even after moves or restarts.

**Safety model:** `mode: dryRun` is the default — it plans and reports but writes
nothing. Review the report/status, then switch to `apply`. If a required
metadata source (AcoustID / Lidarr) is unreachable, the run skips
and retries later instead of acting on degraded data (`metaGateEnabled`).
MusicBrainz enrichment is best-effort and never blocks a run.

![nd-organizer showcase](https://raw.githubusercontent.com/Lunatixz/nd-organizer/main/images/fanart1.png)

## Star rating & playcount (0–5.0)

A universal 5-star rating derived from how you actually listen, at half-star
granularity:

| Listen ends at | Playcount | Star credit |
|---|---|---|
| ≥ `starFullPlayPercent` (85%) | **+1** | **+1.0 ★** |
| `starHalfPlayPercent`–`starFullPlayPercent` (55–84%) | — | **+0.5 ★** |
| `starIgnorePercent`–`starHalfPlayPercent` (5–54%) | — | **−0.5 ★** (penalty) |
| < `starIgnorePercent` (5%) | — | **Ignored** (no penalty) |

- **Playcount is full listens only.** A skip never increments it, so it acts as a
  pure penalty against the rating.
- **A full listen forgives one prior skip** — sustain full listening and a
  rating recovers.
- Rating is **capped at 0–5.0** and rounded to the nearest **0.5**.
- **Loved** = rating ≥ `lovedThresholdStars` (default 3). Loved tracks are
  starred in Navidrome and, with `writePlaycount` on, tagged with `LOVED` status; beloved tracks ≥ 3 stars
  start at that baseline when first observed.
- **Album ratings** average the album's track star ratings. A rating in the
  album's `album.nfo` (`<rating>` / `<userrating>`) takes priority over the
  calculated average when present. (Lidarr is a push target, not an input;
  MusicBrainz exposes no ratings, so NFO is the external input source.)
- **Initial rating** (first sight only): every concrete external rating —
  **Lidarr track + Lidarr album + Discogs community** (`useCommunityRatings`)
  and **Navidrome's own numeric rating** (via `ratingSyncPullFromNavidrome`) —
  is **averaged**. With no source, the configurable base curve applies: a loved
  track floors at `lovedBaseStars` (3.0), playcount earns +1★ per
  `playsPerStarStep` (5) plays, capped at `baseRatingCeiling` (4.5).
- **Published to Navidrome** (`setRating` + `star`/`unstar`) once a track has ≥
  `starMinSamples` observed listens. Star/unstar mirrors the loved threshold.
  **Net-0 tallies publish nothing** (0★ reads as "unrated" in Navidrome
  anyway); only changed values are pushed (differ-checked).
- Stored in the plugin's KVStore, keyed by **file path + filename** — so it
  survives restarts, and if you enable `persistenceBackend = mysql` it lives in
  your own durable database.
- **Follows file renames**: when the organizer moves a file the tally is migrated
  to the new path, and orphaned tallies are pruned automatically.
- **Scrobble** (both opt-in): `lastfmScrobble` scrobbles full listens to
  **Last.fm** (`track.scrobble`); `listenbrainzScrobble` scrobbles to
  **ListenBrainz** (`submit-listens`). Keep each OFF if Navidrome's own
  scrobbler already covers that service (double-counts otherwise).
- **Writes only when asked**: ratings/playcount live in the plugin DB and
  Navidrome; `writePlaycount` additionally writes `FMPS_PLAYCOUNT`/`RATING`/
  `LOVED` into the audio file's tags, and `starTallyEnabled` publishes stars to
  Navidrome (`setRating`). Lidarr push additionally needs `ratingSyncWriteToLidarr`
  plus credentials; ListenBrainz push additionally needs `listenbrainzScrobble`.
- The **dry-run report** previews each tracked file's current stars + playcount,
  so you see exactly what an apply run would publish.

## Rating & Favorites Sync

Bidirectional sync across Navidrome, Last.fm/Libre.fm, ListenBrainz, and Lidarr. The
Plugin DB is the single source of truth — it accumulates from all sources and
publishes outward.

### Full sync matrix

| Source | Track Ratings | Album Ratings | Artist Ratings | Loved/Heart | Playcount | Scrobble | Direction |
|--------|---------------|---------------|----------------|-------------|-----------|----------|-----------|
| **Navidrome** | setRating (1-5) | — | — | star/unstar | observed | — | In + Out |
| **Last.fm** | — | — | — | love/unlove | userplaycount | track.scrobble | In + Out |
| **Libre.fm** | — | — | — | love/unlove | userplaycount | scrobble | In + Out |
| **ListenBrainz** | feedback (0-100) | release_group_mbid | artist_mbid | feedback | scrobble | submit-listens | In + Out |
| **Lidarr** | track rating (0-5) | album rating (0-5) | — | — | — | — | In + Out |
| **MusicBrainz** | — | — | — | — | — | — | In only (metadata) |
| **Discogs** | community rating | credits | — | — | — | — | In only (metadata) |

### Scrobble providers

The `scrobbleProvider` dropdown selects which service receives your listen
data. Both Last.fm and Libre.fm share the **same credentials** (lastfmUser,
lastfmApiKey, lastfmApiSecret) — selecting Libre.fm just changes the API
backend URL. Favorites sync (love/unlove, playcount import) works with both.

| Provider | API Base | Features | Cost |
|----------|----------|----------|------|
| **Last.fm** | `ws.audioscrobbler.com` | Scrobble, loved tracks, playcount, artist info | Free (API key required) |
| **Libre.fm** | `libre.fm` | Scrobble, loved tracks, playcount (same API as Last.fm) | Free (open-source) |

**When to use Libre.fm**: If you want to scrobble to an open-source alternative
to Last.fm, or if you want to dual-scrobble to both services. Libre.fm uses the
same Last.fm-compatible API — scrobble, love/unlove, and playcount all work.

**Note**: Libre.fm is community-run and may have occasional downtime. Favorites
sync and scrobble will retry automatically via the circuit breaker.

### Inbound (pull into plugin DB)

- **Navidrome** starred tracks → seed as 3-star loved (requires `ratingSyncPullFromNavidrome` + apply mode; only if no local data yet)
- **Last.fm / Libre.fm** playcount + loved → seed baseline on first sight
- **Lidarr** track/album rating → seed initial rating (**averaged** with the other sources)
- **Discogs** community ratings → seed initial rating (if `useCommunityRatings` enabled)
- **MusicBrainz** release type + tracklist → classification + auto-tagging

### Outbound (push from plugin DB)

- **Navidrome** `setRating` + `star`/`unstar` (every stats pass)
- **Lidarr** track + album ratings (if `ratingSyncWriteToLidarr`)
- **ListenBrainz** track/album/artist ratings (if `listenbrainzScrobble`)
- **Last.fm** love/unlove (if `favoritesSyncLastfm`) + scrobble (if `scrobbleProvider = lastfm` or `lastfmScrobble`)
- **Libre.fm** love/unlove (if `favoritesSyncLastfm`) + scrobble (if `scrobbleProvider = librefm`)

### Favorites sync (Navidrome ↔ Last.fm/Libre.fm)

- **Independent schedule**: Runs every `favoritesSyncMinutes` (default: 30 min),
  separate from the main organize pass. No need to wait for a full scan.
- **Bidirectional**: Navidrome stars ↔ Last.fm/Libre.fm loved tracks
- **Provider selection**: uses `scrobbleProvider` — same credentials for both
- **Unstar/unlove propagation**: when `favoritesSyncBidirectional` is enabled
- **Additive only** when bidirectional is off (never removes)

### Config options

| Setting | Default | Purpose |
|---------|---------|---------|
| `starTallyEnabled` | true | Master switch for the rating system |
| `lovedBaseStars` | 3.0 | Base stars for a loved track when no external rating exists (seed curve) |
| `playsPerStarStep` | 5 | Full plays per +1★ on the base seed curve |
| `baseRatingCeiling` | 4.5 | Cap for the playcount-driven part of the base seed curve |
| `scrobbleProvider` | none | Scrobble backend: none/lastfm/librefm |
| `ratingSyncWriteToLidarr` | false | Push ratings to Lidarr (track + album) |
| `ratingSyncPullFromNavidrome` | false | Import manual ratings from Navidrome UI |
| `favoritesSyncLastfm` | false | Bidirectional loved sync with Last.fm/Libre.fm (uses scrobbleProvider) |
| `favoritesSyncMinutes` | 30 | Favorites sync interval (independent of main pass) |
| `favoritesSyncBidirectional` | false | Propagate unstar/unlove (not just add) |
| `favoritesSyncMax` | 500 | Max favorites per sync pass |
| `lastfmImportPlaycount` | false | Seed playcount from Last.fm on first sight |
| `useCommunityRatings` | false | Seed ratings from Discogs community |
| `listenbrainzScrobble` | false | Scrobble + push ratings to ListenBrainz |
| `listenbrainzUser` | (empty) | ListenBrainz username (defaults to lastfmUser) |
| `forceFingerprint` | false | Re-fingerprint ALL files via AcoustID (ignores existing MBIDs) |
| `forceRefingerprintUnknownArtist` | false | Re-fingerprint files whose artist/album artist is missing or a placeholder (companion to `forceFingerprint`) |
| `verifyInstrumental` | false | Verify instrumental tracks via Essentia + librosa |
| `verifyAcoustic` | false | Verify acoustic performance via the sidecar's voice/instrumental classifier + vocal-energy ratio |
| `filterHolidayClassical` | false | Drop holiday & classical titles from returns (classified into `ND_HOLIDAY`/`ND_CLASSICAL` tags; follows the keyword filter's per-list coverage checkboxes) |
| `lidarrForceSearchIncomplete` | false | Incomplete-album handling: `AlbumSearch` for monitored albums, and monitor + search for albums Lidarr knows but doesn't monitor (downloads re-enter the inbox) |
| `metaRefreshEnabled` | false | Enable background metadata refresh when pipeline is idle |
| `metaRefreshCron` | `*/30 * * * *` | Cron schedule for metadata refresh checks |
| `metaRefreshCooldownDays` | 30 | Skip the full-library refresh sweep until N days after the last complete pass (0 = off) |

### Conflict resolution

- **First sight**: all concrete sources are **averaged** (Lidarr track +
  Lidarr album + Discogs community + Navidrome's numeric rating); the
  playcount/loved mapping only applies when no source rated the track.
  Base curve knobs: `lovedBaseStars` / `playsPerStarStep` / `baseRatingCeiling`.
- **Ongoing**: plugin DB is authoritative — computed rating propagates outward
- **Pushes differ-check**: Lidarr and ListenBrainz only receive a rating when
  ours actually changed (the last pushed value is remembered per target)
- **Loved = OR**: if any source says loved, mark as loved
- **ListenBrainz**: uses recording MBID from file tags (must be tagged for track-level sync)
- **Album ratings**: release_group_mbid fetched from MusicBrainz cache
- No source exposes a *rating date*, so "most recent rating wins" degrades to
  the differ-checks above. Full audit: [docs/RATINGS.md](docs/RATINGS.md).

### MusicBrainz note

MusicBrainz has no favorites/ratings API. ListenBrainz is its companion service
for ratings (same account, same token). Ratings pushed to ListenBrainz appear on
your MusicBrainz profile. ListenBrainz feedback is also pulled back in
(gated by `listenbrainzScrobble`): loved tracks seed a first-sight rating
and sync as Navidrome stars.

## Listen-history hub (Last.fm / Libre.fm / ListenBrainz)

A central, source-tagged record of everything you have listened to, kept by the
webhook sidecar in the same MySQL database as the KV store (`listen_history`
table). It is the sync point for every scrobble client:

- **Pull** (`historySyncSources`, default `lastfm,librefm,listenbrainz`): each
  source's *full* history is backfilled once (paged across cycles, resumable
  cursors), then kept current every `historySyncMinutes`. Rows are idempotent
  (source + time + track), so re-pulls are free.
- **Metrics**: per-service snapshots - profile playcounts, loved totals, top
  tracks/artists/albums for all periods, ListenBrainz listen-count, feedback
  totals and top lists - refresh at most once a day into the same state record.
- **Mirror** (`historySyncPush`, e.g. `librefm,listenbrainz`): finds the plays a
  target lacks (SQL anti-join against the target's rows), submits them
  (`track.scrobble` batches / `submit-listens`) and records them as target rows
  so nothing is ever sent twice.

Libre.fm reuses the Last.fm client - same Audioscrobbler 2.0 protocol on its own
base URL: `librefmUser`/`librefmPassword` fall back to the Last.fm credentials
when empty (set the password only if your Libre.fm password differs).
ListenBrainz uses `musicbrainzToken`.

Status: `GET http://<host>:8099/history` returns per-source counts, watermarks,
last errors and the metrics snapshots. Requires `persistenceBackend = mysql`;
the sync runs in a background thread of the webhook sidecar, so multi-year
backfills never block the dashboard or the plugin.

## Metadata sources

The plugin pulls metadata from multiple sources to enrich your library:

| Source | What it provides | API Key | Config |
|--------|------------------|---------|--------|
| **MusicBrainz** | Release IDs, tracklists, classification, genre tags | No (User-Agent only) | `musicbrainzToken` (optional, raises rate limit) |
| **Cover Art Archive** | Front/back covers, liner notes, booklets | No | `artworkSource = coverartarchive` |
| **Apple Music / iTunes** | Album artwork, artist images, biographies | No | `appleMusicCountries`, `appleMusicAlbumArt`, etc. |
| **Last.fm / Libre.fm** | Loved tracks, playcount, scrobble | Yes | `lastfmApiKey` + `lastfmUser` + `scrobbleProvider` |
| **ListenBrainz** | Listening metrics, scrobbles, ratings | Yes (MusicBrainz token) | `listenbrainzScrobble` |
| **Lidarr** | Track/album ratings, monitored status | Yes | `lidarrUrl` + `lidarrApiKey` |
| **Discogs** | Release credits, community ratings, genre/style tags | Yes (personal token) | `discogsToken` + `discogsCredits` |
| **TheAudioDB** | Artwork, genre tags (genre fallback) | Yes (public key) | `theAudioDbKey` + `theAudioDbFanart` |
| **Genius** | Lyrics (plain) | Yes (client token) | `geniusToken` + `lyricsSource = genius` |
| **AcoustID** | Fingerprinting, identity verification | Yes | `acoustidUrl` + `acoustidApiKey` |
| **AudioMuse-AI** | BPM/key/mood acoustic tags | No | `audiomuseUrl` |
| **Essentia / librosa** | Genre, mood, voice/instrumental ML analysis; structure, chords, BPM/key; duplicate fingerprints (librosa fallback for BPM/key/structure/chords when Essentia unavailable) | No | `essentiaUrl` + `essentiaStructure` + `essentiaChords` + `essentiaBpm` + `essentiaFingerprint` |
| **LRCLIB** | Synchronized + plain lyrics | No | `lyricsSource = lrclib` |

### Metadata Source Matrix

| Type | MusicBrainz | CAA | Apple Music | TheAudioDB | Discogs | Genius | LRCLIB | Essentia | **librosa** | AudioMuse | AcoustID |
|------|:-----------:|:---:|:-----------:|:----------:|:-------:|:------:|:------:|:--------:|:-----------:|:---------:|:--------:|
| Track Title | X | | | | | | | | | | |
| Artist | X | | | | | | | | | | |
| Release Type | X | | | | | | | | | | |
| **Genre** | **X** | | | **X** | **X** | | | **X** | | | |
| **Styles** | | | | | **X** | | | | | | |
| **Mood** | | | | | | | | **X** | | **X** | |
| **BPM** | | | | | | | | **X** | **X** | **X** | |
| **Key** | | | | | | | | **X** | **X** | **X** | |
| **Energy** | | | | | | | | | | **X** | |
| **Chords** | | | | | | | | **X** | **X** | | |
| **Structure** | | | | | | | | **X** | **X** | | |
| **Album Art** | | **X** | **X** | **X** | | | | | | | |
| Artist Bio | | | **X** | | | | | | | | |
| Artist Image | | | **X** | | | | | | | | |
| **Lyrics (plain)** | | | | | | **X** | **X** | | | | |
| **Lyrics (synced)** | | | | | | | **X** | | | | |
| **Credits** | | | | | **X** | | | | | | |
| **Community Rating** | | | | | **X** | | | | | | |
| **ReplayGain** | | | | | | | | | | | **X** |
| Recording MBID | X | | | | | | | | | | X |
| Release MBID | X | | | | | | | | | | |

Notes: album/track titles, artist and year come from file tags (auto-tag fills
missing track titles/artists/MBIDs from MusicBrainz only). The **librosa**
column is the Essentia sidecar's internal fallback for BPM/key/structure/chords
— those features work even when Essentia's models are unavailable. The plugin
consumes the sidecar's **genre, mood, and voice/instrumental** classifiers; the
remaining classifiers are computed but not yet consumed.

### Filling missing tags on AcoustID match

When a file is identified via AcoustID, the plugin automatically fills in missing
metadata from the available sources with automatic fallback chains:
- **Artwork**: tries `artworkSource` first, then other configured sources (CoverArtArchive → Apple Music → TheAudioDB → embedded)
- **Genre**: `genreSource` leads, then the other configured sources (MusicBrainz → Discogs → TheAudioDB → NFO); the Essentia genre/mood/BPM/key step runs separately when `genreSource = essentia`
- **Lyrics**: LRCLIB first; Genius is also tried when `lyricsSource = genius`
- **BPM/Key/Mood**: AudioMuse-AI per-track analysis (primary, `writeAcousticTags`), Essentia tag writes when `genreSource = essentia`, librosa BPM/key fallback inside the Essentia sidecar
- **Chords**: Essentia (primary, `essentiaChords`), librosa (sidecar fallback)
- **Structure**: Essentia (primary, `essentiaStructure`), librosa (sidecar fallback)

### Pipeline phases

The plugin processes your library in sequential phases. Each phase is visible on the webhook dashboard.

| Phase | What it does | Duration |
|-------|-------------|----------|
| **Walk** | Discovers all audio files in the library tree. Collects file paths + mtimes. Deduplicates across chunks. | ~15-60 min (library size dependent) |
| **Index** | Reads tags (MP3/FLAC metadata) for new/changed files. Skips unchanged files via mtime. Saves complete file list for group phase. | ~15-30 min |
| **Verify** | Fingerprints unverified files through the AcoustID sidecar in batches; writes album/recording MBID identity results (and placeholder-artist fills) back to the scan index. ISRC comes from file tags only. | ~15-30 min (AcoustID calls) |
| **Group** | Loads indexed files, reads tags from KV, groups files into albums by MBID/artist/album/year, reports duplicates, enqueues plan tasks. | ~5-15 min |
| **Plan Move** | For each album batch: moves files to organized folders, writes NFO, records rollback. Dry-run generates report; apply executes moves. | Per batch |
| **Plan Enrich** | Per-album metadata enrichment: auto-tag, ReplayGain, artwork, lyrics, genre, acoustic tags, Lidarr refresh. Network-heavy. | Per album |
| **Cleanup** | Removes empty-of-audio folders (optional). | Fast |

### Metadata caching

All external metadata providers cache results in the plugin's KV store:

| Provider | Cache TTL | What's cached |
|----------|-----------|---------------|
| MusicBrainz | 7 days | Release lookup, tracklist, genres |
| Cover Art Archive | 7 days | Album artwork bytes |
| Apple Music | Configurable (7d) | Artist ID, artwork, bios, similar artists |
| TheAudioDB | 7 days | Artist/album search, artwork |
| Discogs | 7 days | Release search, credits |
| Genius | — | Song search, lyrics |
| LRCLIB | 7 days | Lyrics |
| AcoustID | Until re-verified | File identity (`_acoustid_checked` tag; redo with `forceFingerprint`, or `forceRefingerprintUnknownArtist` for placeholder-artist files) |
| Essentia | 7 days | Fingerprint |
| AudioMuse | 7 days | Acoustic tags |
| ReplayGain | 7 days | Loudness analysis |

Circuit breakers protect all providers: Retry (5min) → Cooldown (30min) → Degraded (proceed without). Auto-recovery via throttled health probes.

#### Per-track analysis flags (file-resident gates)

Seven freeform tags written **into the track itself** record which analyses have
run and what the file is. The gate travels with the file, so organizer
renames/moves can't lose it — the KV index is re-keyed on rename and used to
forget everything:

| Flag | Set when | Bypasses | Force re-run |
|------|----------|----------|--------------|
| `ND_ACOUSTID_CHECKED` | AcoustID verify processed the track | sidecar fingerprint lookup for moved tracks (fresh KV entry) | `forceFingerprint` for all; `forceRefingerprintUnknownArtist` tracks are never flagged |
| `ND_INSTRUMENTAL_CHECKED` | Essentia voice-classifier verdict reconciled with the title label | instrumental-check lookup | — |
| `ND_ACOUSTIC_CHECKED` | Librosa HPSS vocal ratio computed + label reconciled | acoustic-check lookup | — |
| `ND_ESSENTIA_CHECKED` | Essentia genre/mood analysis written | `/analyze` (previously re-ran every 7 days) | — |
| `ND_REPLAYGAIN_CHECKED` | ReplayGain analysis written (same save as the RG tags) | sidecar `/replaygain` fetch — also covers MP4, where RG keys never map and the tag gate can never fire | — |
| `ND_HOLIDAY` | File classified holiday (genre tokens + title/album keywords) | re-classification (absence is re-checked each pass, so a later genre fill still lands) | — |
| `ND_CLASSICAL` | File classified classical (genre: classical/baroque/opera/orchestral/symphonic/chamber) | same as above | — |

The two category tags feed the **holiday & classical filter** (see
*Playback filtering*): their titles are pushed to the proxy while
`filterHolidayClassical` is on.

A flag is written only when the analysis actually succeeded; failed checks
retry next pass. The KV-side `_acoustid_checked` flag + MBID exemptions remain
the fast path for tracks that never move.

### Community vs personal ratings

By default, ratings are **personal** — based on your own play/skip behavior and
explicit ratings from Lidarr. Community ratings from Discogs are only used to
seed initial star ratings when you enable `useCommunityRatings`. This ensures
your ratings reflect your actual listening habits, not aggregate opinions.

## Docker setup (docker-compose)

The plugin itself is a `.ndp` file in Navidrome's plugins folder. Optional
**sidecar images** run as containers:

| Image | Purpose |
|---|---|
| `ghcr.io/lunatixz/nd-organizer/acoustid:latest` | Fingerprints songs (AcoustID) so unverified files can be paired to their album, and computes ReplayGain loudness tags (ffmpeg). |
| `ghcr.io/lunatixz/nd-organizer/webhook:latest` | A web dashboard showing status + reports (auto-refreshing). |
| `ghcr.io/lunatixz/nd-organizer/proxy:latest` | Subsonic filtering proxy — sits in front of Navidrome; drops filler-keyword tracks from every media response (except explicit user searches), limits skip-heavy content in queued lists, and re-sorts by weight — without touching files. |
| `ghcr.io/lunatixz/nd-organizer/mysql:latest` | Optional MySQL bridge — executes the plugin's kvstore operations against your MySQL/MariaDB when `persistenceBackend = mysql`. |
| `docker.io/library/mariadb:11.8` | MySQL server for persistent plugin state (ratings, playcounts, scan cache). Included in the compose. |
| `ghcr.io/lunatixz/nd-organizer/essentia:latest` | ML analysis with 9 classifiers: genre (Discogs400, 400 classes), mood (Moods MIREX, 5 clusters), voice/instrumental, danceability, voice gender, arousal/valence, approachability, engagement, timbre — the plugin consumes genre, mood, and voice/instrumental; the rest are computed for future use. Plus song structure, chords, BPM/key, audio fingerprinting. Falls back to librosa when Essentia unavailable. **Requires library volumes to match Navidrome's mounts.** |
| `ghcr.io/neptunehub/audiomuse-ai:latest` | Optional sonic-analysis server (third-party, AGPL-3.0) — powers acoustic BPM/key/mood tags and re-sync after renames. Runs as postgres + flask (`audiomuse-ai-flask-app`, `:8000`) + worker. **Commented out** in the compose. |

### MySQL setup (optional)

The plugin stores its state (ratings, playcounts, scan cache) in a KVStore.
By default this is Navidrome's SQLite database. For durable storage across
plugin resets, you can use MySQL instead.

**Quick start:**
1. MySQL services are included in the compose (MariaDB + mysql sidecar)
2. Set MySQL credentials in `.env` (optional, defaults work):
   ```
   MYSQL_ROOT_PASSWORD=your_root_password
   MYSQL_PASSWORD=your_app_password
   ```
3. In the plugin settings (Navidrome UI):
   - Set `persistenceBackend` = `mysql`
   - Set `persistenceUrl` = `http://nd-organizer-mysql:8098`
   - Set `mysqlHost` = `nd-organizer-mariadb`
   - Set `mysqlPort` = `3306`
   - Set `mysqlName` = `navidrome`
   - Set `mysqlUser` = `navidrome`
   - Set `mysqlPassword` = `navidrome` (or your custom password)
4. On first run, the plugin automatically migrates existing data from SQLite to MySQL

The mysql sidecar creates the `kvstore` table automatically. The MySQL
container creates the database and user on first start via environment variables.

The compose files reference the published GHCR images — `docker compose up`
pulls them (no local build, no build context needed). Tags: `:latest`, `:main`,
and `vX.Y.Z` semver tags per release.

See **[`docker-compose.yml`](docker-compose.yml)** in the repo root for the
full stack compose (Navidrome + acoustid + webhook + proxy + mysql + essentia).
Copy it to your NAS, fill in the paths, then run `docker compose up -d`.

```bash
docker network create stack_network                 # once
docker network connect stack_network navidrome      # Navidrome must be on it
docker compose up -d                                # deploy everything
```

To deploy just one service, `docker compose up -d <name>` (the per-service files
in `acoustid/`, `webhook/`, `proxy/`, `mysql/`, `essentia/` still work independently).
The `.env` file next to this compose supplies the `${VAR}` values — start from
the bundled **`.env.example`** (`copy .env.example .env`), which documents every
option and pre-fills `FOLDER_TEMPLATE` (it must live in `.env`, not
inline in the compose — braces inside `${VAR:-default}` break interpolation).

### Navidrome

- Mount **each library** read-write (`:rw`) — the plugin renames/tags files. The
  guest path (`/music`, `/unsorted`, ...) becomes the library's path in Navidrome.
- `ND_MUSICFOLDER=/music` sets the **default** library. Add more libraries in the
  Navidrome UI (**Settings → Libraries**) pointing at the other mounted guest
  paths — multi-library is UI-configured, not env-driven.
- `ND_PLAYLISTSPATH=playlists` imports `.m3u` playlists from `/music/playlists`
  (relative to `ND_MUSICFOLDER`; colon-separated for several folders/globs).
  Leave empty to import from anywhere in the library.
- Copy `nd-organizer.ndp` into `./navidrome-data/plugins/`.
- Set Navidrome's **BaseUrl** to your NAS address (e.g. `http://<your-nas>:4533`).
  The plugin uses it to reach host-published sidecar ports (e.g. AudioMuse-AI's
  `8000`) when a configured container IP isn't routable from inside Navidrome.

### Octo-Fiesta (missing-track playback)

[Octo-Fiesta](https://github.com/V1ck3s/octo-fiesta) (GPL-3.0) is a third-party
Subsonic proxy that serves **songs your library doesn't have** from a streaming
provider. It supports **SquidWTF (free, no credentials)**, Qobuz and
Yandex:

- **Streaming chain** (all on `stack_network`):
  `Subsonic client → octo-fiesta (4535) → nd-organizer-proxy (4534) → navidrome (4533)`.
  Songs Navidrome already has pass through transparently; only missing tracks
  are fetched on demand.
- **Provider** = `MUSIC_SERVICE` (default `SquidWTF` — zero credentials). For
  Qobuz/Yandex, put the tokens in `.env` (copy the bundled
  `.env.example`) and set `MUSIC_SERVICE`:
  - `QOBUZ_USER_AUTH_TOKEN` + `QOBUZ_USER_ID` — paid Qobuz account
  - `YANDEX_OAUTH_TOKEN` — [Yandex OAuth](https://oauth.yandex.ru/authorize?response_type=token&client_id=23cabbbdc6cd418abb4b39c32c41195d)
  - SquidWTF extras: `SQUIDWTF_SOURCE` (Qobuz/Tidal/AmazonMusic/Deemix),
    `SQUIDWTF_QUALITY` (default `6` = FLAC 16-bit)
- **Cache mode (default)**: fetched tracks are streamed and auto-cleaned after
  1h — **nothing is written to the library**. Set `STORAGE_MODE=Permanent` and
  uncomment the `/app/downloads` mount to keep downloaded albums (the organizer
  then tags/organizes them like any other album).
- **Client setup**: server type `Subsonic/OpenSubsonic`, URL
  `http://<your-nas>:4535/rest/` (or keep `:4534` for filtered-only, no missing
  tracks).
- **Dashboard**: the webhook dashboard shows octo-fiesta health and Docker logs
  (via the read-only socket mount) when the container is running on the same
  Docker network.
- **Optional admin creds** (`SUBSONIC_ADMIN_USERNAME/PASSWORD`) are only needed
  for Permanent-mode library registration; Cache mode works without them.
- Note: SquidWTF is a free third-party service and can be slow or intermittently
  down — octo-fiesta handles that with instance timeouts, but missing-track
  playback is best-effort.

### Acoustid (identity verification + ReplayGain)

Fingerprints audio files so songs without an MBID/ISRC can be accurately paired
to their album, and computes **ReplayGain** track gain/peak (ffmpeg EBU R128) for
the `writeReplayGain` tag setting. The image bundles `fpcalc` (chromaprint) and
`ffmpeg`.

> **Critical rule:** the sidecar's guest paths must **exactly match** the library
> paths Navidrome reports. The plugin sends `{library.path}/{relative}` (e.g.
> `/unsorted/Artist/Album/song.flac`). If a library is mounted at `/music` in
> Navidrome but the sidecar mounts it somewhere else, fingerprinting fails for
> that library. Mirror every `- host:guest` line.

Then in the plugin settings: `acoustidUrl = http://nd-organizer-acoustid:8097`
and `acoustidApiKey = <your AcoustID client key>` (free at
<https://acoustid.org/new-application>).

### Essentia (ML analysis, fingerprinting)

ML-powered analysis sidecar using [Essentia](https://essentia.upf.edu/) (Music
Technology Group) with **9 classifiers**:

| Classifier | Model | Use Case |
|------------|-------|----------|
| **Genre** | Discogs400 (400 classes) | Detailed genre classification |
| **Mood** | Moods MIREX (5 clusters) | Mood clusters |
| **Voice/Instrumental** | Voice classifier | Vocal detection |
| **Danceability** | Binary classifier | Danceable/not_danceable |
| **Voice Gender** | Binary classifier | Male/female voice |
| **Arousal/Valence** | Regression (1-9) | Emotional dimensions |
| **Approachability** | Binary classifier | Mainstream vs niche |
| **Engagement** | Binary classifier | Active vs passive listening |
| **Timbre** | Binary classifier | Bright/dark classification |

Plus song structure segmentation, chord detection, BPM/key detection, and
audio fingerprinting for cover/duplicate detection. Falls back to **librosa**
when Essentia is unavailable — BPM/key/structure/chords still work; classifiers
require Essentia's pre-trained models (auto-downloaded on first start, ~20MB total).
The plugin currently consumes the **genre, mood, and voice/instrumental**
outputs (genre/mood tags via `genreSource = essentia`; `verifyInstrumental` /
`verifyAcoustic`); the remaining classifiers are computed but not yet consumed.

> **Critical rule:** like the Acoustid sidecar, the Essentia sidecar reads
> audio files directly from the library volumes. **Mirror every library mount
> at the same guest path Navidrome uses.** If Navidrome mounts `/music` but
> Essentia mounts `/data`, analysis fails for that library. The plugin sends
> the full path (e.g. `/music/Artist/Album/song.flac`) and the sidecar must
> read it at that exact path.

Then in the plugin settings: `essentiaUrl = http://nd-organizer-essentia:8101`.
Enable individual features with `essentiaStructure`, `essentiaChords`,
`essentiaBpm`, and `essentiaFingerprint`.

### Log dashboard (webhook)

A tiny web UI showing the plugin's status + reports (auto-refreshing). Open
`http://<your-nas>:8099/`. Plugin setting: `logWebhookUrl = http://<your-nas>:8099/`.

### Navidrome filter proxy

Drops filler-keyword tracks from every media response and limits skip-heavy content in
queued lists (exclude/third/lessThanHalf/half), re-sorts song lists by weight —
all **without touching files**. Point your Subsonic-compatible client at
`http://<your-nas>:4534/rest/` (or let octo-fiesta sit in front of it).

- **It's a faithful mirror**: every request is forwarded to Navidrome unchanged
  (same method, path, query, body, safe headers) — nothing is rewritten or
  dropped, including POST bodies (scrobble/star/setRating). The response is
  touched **only** when it's a JSON song list; XML responses, audio streams,
  cover art and errors pass back byte-for-byte, so non-JSON clients see an exact
  Navidrome. Only clients that request JSON (`f=json`) get filtering.
- Credentials pass through — use your normal Navidrome user/password in the client.
- Plugin flagging: set `filterUrl = http://nd-organizer-proxy:4534`; the plugin
  pushes the keyword list + coverage checkboxes (`keywordFilterEnabled`,
  `filterSuggested`/`filterPlaylists`/`filterLive`/`filterAlbums`/`filterSearch`),
  the skip-heavy ID set + limit mode (`skipContentMode`) and every track's
  weight via `POST /filters`.
- Optional env on the proxy: `FILTER_KEYWORDS` — startup default only. The
  plugin pushes Navidrome's `fillerKeywords` setting on every stats pass, so the
  Navidrome UI is the single source of truth for keyword filtering.
- Streaming (`stream`, `getCoverArt`, HLS) passes through byte-for-byte.

### Player setup (Subsonic clients)

All three entry points serve the **same Navidrome library** with your **normal
Navidrome user/password** (credentials pass through unchanged). In every player
set the server type to **`Subsonic/OpenSubsonic`** (Symfonium, DSub, Feishin,
Substreamer, Navidrome's own apps, ...).

| Port | What you get | Chain |
|---|---|---|
| **`4535`** — recommended | Full stack: queue filtering **and** missing-track fallback | player → octo-fiesta → filter proxy → navidrome |
| `4534` | Filtering only (filler-keyword drop + skip-content limits + weight re-sort), no missing-track fallback | player → filter proxy → navidrome |
| `4533` | Raw Navidrome, no proxy | player → navidrome |

URL format: `http://<your-nas>:<port>/rest/`.

- **`4535`** needs octo-fiesta deployed. Songs Navidrome already has stream straight
  through; only tracks missing from the library are fetched on demand. This is
  the one to give your player.
- **`4534`** is a faithful mirror — responses are touched only when they are
  JSON song lists (keyword/skip filtering, reordering). Files are never moved.
- One URL per player — pick `4535` for the full experience; `4534` is the
  fallback if octo-fiesta is ever down (keep it as a second profile if you like).

### Building / publishing the images yourself

Images are published to GHCR automatically by the `.github/workflows/docker.yml`
workflow on every push to `main` (tag `:main`) and on `v*` git tags
(`:latest` + `X.Y.Z`). To build locally:

```bash
docker build -t nd-organizer-acoustid acoustid/
docker build -t nd-organizer-webhook webhook/
docker build -t nd-organizer-proxy proxy/
docker build -t nd-organizer-mysql mysql/
```

### Internet radio (built into webhook)

Radio management is built directly into the webhook dashboard. Search the
**Radio-Browser** community database and add stations into Navidrome's `radio`
table — the same way the web UI does — so they appear without a restart.

- **Prerequisite**: mount Navidrome's data dir (the one with `navidrome.db`) at
  `/data/nd/navidrome.db` in the webhook container.
- **Webhook environment**: `NAVIDROME_DB=/data/nd/navidrome.db`
- **Dashboard**: the **Radio panel** shows existing stations with search, add,
  remove, and rename — all via AJAX (no page reload).
- **Endpoints**: `GET /radio-list`, `GET /radio-lookup?q=...&type=byname|bytag|bycountry`,
  `POST /radio-add`, `POST /radio-remove`, `POST /radio-rename`.
- **Dashboard**: the webhook shows a **Radio panel** (existing stations) and a
  **Smart Playlists** panel for managing Navidrome playlists.

### Smart playlists

The webhook dashboard includes a **Smart Playlists** panel for managing
Navidrome playlists (`.nsp` files stored in `PLAYLIST_DIR`):

- **15 preset templates** — Recently Played, Most Played, Loved Tracks, Top
  Rated, Never Played, Recently Added, FLAC Only, High Energy, Chill, Favourite
  Albums, Short and Sweet, Epic Tracks, Classics, Recent Favourites, Deep Cuts.
- **Rule builder** — create custom playlists by combining field/operator/value
  rules (e.g. rating >= 4, playcount > 10, artist contains "Pink Floyd").
- **CRUD** — save, delete, and list playlists via AJAX (no page reload).
- **Deploy presets** — one-click deploy of any preset into the playlist folder.
- All operations use the webhook's `/playlist-save`, `/playlist-delete`,
  `/playlist-list`, and `/playlist-presets` endpoints.

### Persistence: external MySQL / MariaDB

By default the plugin's cache/state (scan index, task log, stats, caches) lives in
the Navidrome-managed per-plugin SQLite file. To keep that state in **your own
database** instead, deploy the mysql sidecar and set the connection in the plugin
settings:

```bash
cd mysql && docker compose up -d
```

Then in **Plugins → nd-organizer → Settings → Persistence (MySQL)**:
`persistenceBackend = mysql`, `persistenceUrl = http://nd-organizer-mysql:8098`,
and your `mysqlHost/Port/Name/User/Password` (the `kvstore` table is created
automatically). The sidecar mirrors the host KVStore semantics exactly (256-byte
keys, blob values, TTLs), so switching backends is transparent — the same keys
are stored either way. Credentials are sent only to the sidecar over the internal
Docker network and live in Navidrome's config store, never in Docker env vars.

### Networking notes (containers reaching each other)

- Containers reach each other by **container name** only when they share a
  **user-defined network** (the `stack_network` network above). The host's LAN IP
  usually is **not** reachable from inside a container.
- If **Lidarr** or **AudioMuse-AI** also run as containers, attach them to the
  same `stack_network` network and set their URLs to container names:
  `lidarrUrl = http://lidarr:8686`, `audiomuseUrl = http://audiomuse-ai-flask-app:8000`.
- To attach an already-running container to the network without recreating it:
  ```bash
  docker network connect stack_network <container-name>
  ```
  Verify name resolution:
  ```bash
  docker exec navidrome getent hosts nd-organizer-acoustid
  docker exec navidrome getent hosts nd-organizer-webhook
  ```

## Install & configure

1. Copy `nd-organizer.ndp` into Navidrome's plugins folder
   (`<DataFolder>/plugins`, e.g. `./navidrome-data/plugins/`).
2. In the Navidrome UI: **Settings → Plugins → Rescan**, enable **Music
   Organizer**, and grant **Library Access** to the libraries you want organized.
3. **Grant write access** (no UI toggle) — from the Navidrome host:
   ```bash
   navidrome plugin edit nd-organizer --write-access --all-libraries
   ```
4. Configure in the UI:
   - **General**: leave `mode: dryRun` for now; set `runOnlyWhenIdle` (default on)
     and `scheduleCron` (e.g. `0 3 * * *`) or `runOnStartup`.
   - **Scanning**: set `scanUser` to a Navidrome admin username (used for
     `getNowPlaying` idle checks and the per-album `startScan`).
   - **Identity verification**: set `acoustidUrl` + `acoustidApiKey` (see Step 3).
   - **Metadata sources / Lidarr / AudioMuse**: enter your URLs and API keys.
     AudioMuse-AI is optional — a commented-out deploy block is included in the
     compose above (uncomment it, then set `audiomuseUrl =
     http://audiomuse-ai-flask-app:8000`); it needs ~8 GB RAM + a 4-core CPU.
5. Run a dry-run pass, review `report-*` / the webhook dashboard, then switch
   `mode: apply`.

On startup and after each run the log prints a **library inventory** (id, name,
path, `READ-WRITE`/`READ-ONLY`/`NO ACCESS`) so you can confirm which paths the
plugin can reach and write to.

## Rolling back a run

Every applied run records its changes under a **run ID**. To undo one:

1. Find the run ID — it's shown in the report/status (`runId`) and highlighted on
   the webhook dashboard ("Set `rollbackRunId` = …"), and every report ends with
   a `[rollback] Run ID:` line.
2. Set the plugin's **`rollbackRunId`** to that value.
3. Run a pass — the plugin reverses the moves (restores filenames/folders and
   the original `album.nfo` from backup), then clears the marker.

**What rollback restores:** file renames, folder moves, sidecar moves, and the
pre-write `album.nfo` content (captured before each rewrite). The full history
(`apply:` records + `backup:` snapshots) lives in the plugin KVStore.

**Retention:** rollback data is kept for **`rollbackRetentionDays`** (default
**30**; `0` = keep forever). Every pass prunes records older than that — so the
database stays lean without ever losing a run you can still roll back.
`backupRetentionDays` (default 30) similarly prunes reports/backups.

## Webhook dashboard

The `webhook` sidecar renders a self-refreshing dashboard at
`http://<host>:8099/` with a responsive desktop layout, a fixed 5-tab mobile
bottom navigation bar, header Refresh/Pause controls, and collapsible sections:

- **Integrations** — the plugin's own health checks (AcoustID, Lidarr,
  AudioMuse-AI, MusicBrainz, Last.fm) with an alert banner when any need
  attention; the plugin re-checks at most once per minute (rate-limited).
- **Sidecar health strip** — always-visible live liveness and `/status`
  telemetry for every Docker sidecar (`acoustid`, `essentia`, `proxy`, `mysql`)
  via **heartbeats**. Each sidecar POSTs to the webhook every 60s when
  `WEBHOOK_URL` is set:
  ```yaml
  environment:
    - WEBHOOK_URL=http://nd-organizer-webhook:8099
  ```
  Green `UP` < 2 min; older signals are hidden until they refresh. Integration cards show red `STALE` after 15 min.
- **8-step pipeline stepper & Status** — live `Walk -> Index -> Verify -> Group -> Move -> Enrich -> Cleanup -> Stats` progress with phase description, a 5-task mini-timeline, per-library counts, **album plans** (kind badge, target folder, every `old → new` file move, dupes/fillers), and the **rollback callout** with the run ID.
- **Task queue** — recent task executions (scan chunks, plan batches, favsync,
  stats) with RUNNING/DONE/FAILED states.
- **Activity** — filterable status/report posts (`All` / `Issues` / `Plans` /
  `Stats`) plus live text search; rows with failing integrations or warnings
  get an ISSUES/WARNINGS chip.

The plugin also posts a **stats heartbeat** every stats poll (30 min) so the
dashboard stays fresh between runs.

## Backups & restore

The webhook sidecar can periodically zip up the whole project state — plugin
config plus every mysql KV row (scan progress, cursors, task log, rollback
records, analysis flags, stats weights) — as disaster-recovery insurance.
Requires `persistenceBackend = mysql`.

Settings (plugin config):

| Key | Default | Meaning |
| --- | --- | --- |
| `backupEnabled` | `false` | Turn automatic backups on. |
| `backupPath` | `""` | Folder **as seen by the webhook sidecar**, e.g. `/music/nd-organizer-backups` (your share) or `/data/nd/plugins/nd-organizer/backups`. Created automatically. |
| `backupEveryDays` | `7` | Minimum days between backups. The first backup runs as soon as enabled + path set; later runs happen on the next status report after the interval elapses (checked at most once an hour). |

Each run writes one timestamped `nd-organizer-backup-<ts>.zip` containing:

- `manifest.json` — format version, creation time, config key count.
- `config.json` — the plugin config exactly as stored in `navidrome.db`.
- `kv.jsonl` — newline-delimited `{k, v, t}` rows (base64 value, TTL seconds)
  streamed from the mysql sidecar's `/export`, so a multi-GB dump never sits
  in memory.

Backups are written to a `.part` file first and renamed on success — a failed
backup never leaves a half zip. To restore, point the endpoint at a zip:

```bash
curl -X POST http://<host>:8099/restore \
  -H 'Content-Type: application/json' \
  -d '{"path": "/music/nd-organizer-backups/nd-organizer-backup-20261109-120000.zip",
       "confirm": "RESTORE"}'
```

Restore semantics:

- **KV** is replaced wholesale (the table is wiped on the first batch, then the
  zip's rows are imported in ~6 MB batches). **Disable the plugin first** —
  live writes would race the import; an interrupted restore leaves a partial
  table, just rerun it.
- **Config** is applied as typed `json_set`/`json()` patches per key: keys
  present in the zip are overwritten with their backup values (real booleans/
  numbers, never strings), keys added since the backup are kept. Config
  changes take effect after a plugin reload (disable → enable).

Restore **from the plugin UI**: set *Restore from backup zip*
(`restoreFromZip`) in the plugin settings to the zip's path while the plugin
is **disabled**, then save. The webhook picks the field up within ~a minute
(sidecar heartbeats keep it checking even while the plugin is off), refuses
to run while the plugin is enabled, performs the restore, then clears the
field so it can't re-fire. The outcome lands in the webhook dashboard's
**Activity** section (and KV key `restore.last_result`); re-enable the plugin
afterwards to load the restored config.

## Playback filtering (no file moves)

Nothing is ever moved into `_filler/` or `_skipped/` folders — albums stay
whole. Instead, a **Navidrome filter proxy** sits in front of Navidrome and
**deprioritizes and limits** flagged tracks in the song lists it returns. Point
your Subsonic-compatible client at the proxy instead of Navidrome;
credentials pass through unchanged.

```
client ──▶ filter proxy (:4534) ──▶ Navidrome (:4533)
                 │  keyword filter: drop filler titles from every media
                 │      response (album playlists, random, genre, starred,
                 │      similar, etc.) — explicit user searches keep them.
                 │  skip-content limiter (queues): keep at most
                 │     exclude / third / lessThanHalf / half skip-heavy tracks
                 │  re-sorts: search / random / starred / playlist song lists
                 │            by weight (plays − 2×skips), so skipped tracks
                 │            sink and liked tracks rise
```

The more a song is skipped, the less it is assumed to be liked: it sinks in
priority everywhere, and the **skip-content limiter** caps how much skip-heavy
content can populate a queued list (`skipContentMode`: `exclude` removes them,
`third`/`lessThanHalf`/`half` cap the fraction, `none` keeps everything). Albums
stay whole — `getAlbum` keeps full track order — and live/active views
(`getNowPlaying`, `getPlayQueue`) are never touched.

### Keyword filter (opt-in, `keywordFilterEnabled`)
Edit **Filler keywords** (`fillerKeywords`) in the Navidrome plugin settings,
then tick which lists it applies to — five coverage checkboxes (published to the
proxy as `coverage` on every stats pass):

| Checkbox | Applies to | Default |
|---|---|---|
| Suggested & shuffled lists | shuffle/random, radio mixes, similar songs, genre mixes, top charts, sonic matches | on |
| Playlists & favorites | playlist contents, starred/favorites | on |
| Now playing & queue | now-playing view, active play queue | on |
| Albums & folders you open | album track lists, folder listings | **off** |
| Search results | `searchResult*` | **off** |

Albums and searches stay whole unless you turn them on — opening an album or
searching is a deliberate choice. The master switch (`keywordFilterEnabled`)
turns the whole feature off regardless of the checkboxes. Files are never
touched. (`FILTER_KEYWORDS` on the proxy container is only a startup fallback.)

### Holiday & classical filter (`filterHolidayClassical`)

Independent master toggle with the **same five coverage checkboxes** as the
keyword filter. The plugin classifies every file during enrich/metadata
refresh — genre tokens first (Christmas/Holiday/Festive/Yuletide/Hanukkah/
Kwanzaa…; Classical/Baroque/Opera/Orchestral/Symphonic/Chamber), then curated
title/album keywords for untagged corpora (word-bounded so *Santana* never
matches "santa"; bare "holiday"/"noel" excluded) — and persists the result in
the **`ND_HOLIDAY` / `ND_CLASSICAL`** file tags. Classified titles are pushed
to the proxy with the filters on every stats pass; the proxy drops matching
titles from the ticked lists. Absence is re-checked each pass, so files whose
genre arrives later still get classified.

### Skip-content limiter (`skipContentMode`)
Every `statsPollMinutes` the plugin publishes each track's **weight** plus the
**skip-heavy ID set** to the proxy via `POST /filters` (always pushed, even in dry-run). A track is
**skip-heavy** when it's a **net negative** — skipped strictly more times than
ever played in full (`plays < skips`, full plays forgive skips), 3+ interactions,
skip fraction at/above `skipHeavyRatio` (default 0.6). The proxy then limits how
many of these tracks can populate a queued list:

| Mode | Skip-heavy allowed in a queue |
|---|---|
| `exclude` | none (removed entirely) |
| `third` | up to a third of the list |
| `lessThanHalf` (default) | a bit less than half |
| `half` | up to half |
| `none` | everything (weight re-sort only) |

Songs you like but occasionally skip keep `plays ≥ skips`, so they're never
flagged — they just sink in priority and resurface when you play them again.

### Playback stats (opt-in)
Enable **Playback stats** (`playbackStatsEnabled`). Every `statsPollMinutes`
(minutes, default 30) the plugin:

1. **Watches `getNowPlaying`** between polls (no scrobbleretriever host needed —
   works on older Navidrome). A track that leaves playback having played less
   than **skipThresholdPercent** (default 30) of its duration is counted as a
   **skip**; leaving after the threshold is a **full play** (which also forgives
   one previous skip).
2. Computes a **weight** = plays − 2×skips and builds/updates the
   **"Top Picks"** playlist (top `topPicksCount` songs by weight).
3. If a **Navidrome filter proxy URL** (`filterUrl`) is set, publishes every
   track's weight + the skip-heavy ID set (`skipContentMode`) + the filler
   keyword list and coverage checkboxes (`keywordFilterEnabled`) to the proxy
   via `POST /filters`.

### Smart skip accounting

The skip signal self-corrects so it never permanently labels a song:

- **A full play forgives a skip.** Every observed full play (a track leaving
  playback after the skip threshold) decrements that track's skip count (never
  below 0). Skip it twice then play it in full — the next poll treats it as
  skipped once, not twice.
- **Skip-heavy only for net negatives.** A track is flagged skip-heavy only when
  it's skipped *strictly more times than it was ever played in full*
  (`plays < skips`) **and** its skip fraction reaches `skipHeavyRatio`
  (default 0.6, 3+ interactions). A song you like that you occasionally skip
  keeps `plays ≥ skips`, so it's never flagged — it just sinks in priority and
  resurfaces if you play it again.
- **Weight = plays − 2×skips** drives the Top Picks playlist ordering and the
  proxy's list re-sorting.

Use the Top Picks playlist as your "what to play next" source. All stats are
stored in the plugin KVStore.

> Note: skip detection is best-effort — it catches transitions observed between
> polls. A song started and finished entirely between polls isn't counted as a
> skip (its play is still counted).


## Build

Requirements: Rust stable + `wasm32-wasip1` target.

```powershell
rustup target add wasm32-wasip1
pwsh ./scripts/build.ps1          # -> dist/nd-organizer.ndp
pwsh ./scripts/build.ps1 -Install # build + copy to the Navidrome plugins share
```

Tests (host-side, no wasm needed):

```powershell
cargo test
```

The Navidrome Rust PDK (`nd-pdk` crates) is vendored under `pdk/` so the plugin
builds offline against a pinned API.

## Releasing a new version

Every release is **version-based**: bump the version in `manifest.json`, tag it,
and the `release.yml` workflow builds + attaches the `.ndp` to a GitHub Release
for download (it verifies `manifest.version` matches the tag, so a mismatch
fails the build instead of publishing an inconsistent artifact).

```bash
# 1. bump "version" in manifest.json (e.g. 0.1.0 -> 0.2.0)
git add manifest.json && git commit -m "release 0.2.0"
git tag v0.2.0 && git push origin v0.2.0
# 2. grab dist/nd-organizer-0.2.0.ndp from the release page
```

Pushing the tag also re-publishes the sidecar Docker images
(`ghcr.io/lunatixz/nd-organizer/*:latest` + `X.Y.Z`) via `docker.yml`.

## Security notes

- Library mounts are **read-only unless you grant write access** via
  `navidrome plugin edit nd-organizer --write-access`. Only grant it to plugins
  you trust.
- `http.requiredHosts` is `["*"]` because Lidarr/AudioMuse/AcoustID URLs are
  user-configured per install (same precedent as `nd-lyrics`). The plugin only
  makes outbound requests to hosts you put in its config.
- Plugin config (API keys) is stored in Navidrome's config store.

## Known limitations

- AudioMuse-AI acoustic features only exist for tracks it has already analyzed.
- AcoustID requires the **Docker sidecar** to be reachable; without it, files
  lacking an MBID/ISRC are routed to Singles (unverified) rather than guessed.
- First full scan of a large library takes a while by design (accuracy over
  speed); subsequent passes are incremental.
- After renames, Navidrome favorites/playcounts survive only if **Persistent
  IDs** are enabled in Navidrome config.
- No rating source exposes a *rating date*, so cross-source conflicts resolve
  by differ-checks rather than "most recent wins"; ListenBrainz numeric
  ratings are pushed but not read back (its feedback API is loved/hated only).
  See [docs/RATINGS.md](docs/RATINGS.md).

## Sponsor

If this plugin saves you time, consider buying me a coffee. Development and
maintenance happens in my spare time — your support keeps it going.

[![Sponsor](https://img.shields.io/badge/Sponsor-GitHub%20Sponsor-ea4aaa.svg)](https://github.com/sponsors/lunatixz)


