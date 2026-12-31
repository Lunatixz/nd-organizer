// Playback statistics + weighting.
//
// Tracks how often each song is PLAYED in full and how often it's SKIPPED, both
// observed from getNowPlaying transitions (works on older Navidrome that lacks
// the scrobbleretriever/users host services). A full play forgives a skip.
// Derives a weight and builds/updates a Navidrome playlist of the top picks so
// high-weight songs surface more often and frequently-skipped ones don't.

use crate::config::Config;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct NowPlayingEntry {
    pub id: String,
    pub position_ms: i64,
    pub duration: i64,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub artist: String,
    #[serde(default)]
    pub album: String,
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub play_count: i64,
}

/// A track played for less than `threshold_pct`% of its duration counts as a skip.
pub fn is_skip(duration_sec: i64, position_ms: i64, threshold_pct: i32) -> bool {
    if duration_sec <= 0 {
        return false;
    }
    let played_pct = (position_ms as f64) / ((duration_sec as f64) * 1000.0) * 100.0;
    played_pct < (threshold_pct.max(0) as f64)
}

/// Weight a song by plays vs skips. Skipped plays drag it down twice as hard.
pub fn weight(plays: i64, skips: i64) -> f64 {
    plays as f64 - 2.0 * skips as f64
}

/// True when a song should be hard-removed from playback: skipped strictly more
/// than it was ever played in full (net negative), past the ratio cap, with
/// enough samples. Songs you like but occasionally skip never hit this - they
/// only sink in priority via weight reordering.
pub fn hard_exclude(plays: i64, skips: i64, ratio: f64, min_samples: i64) -> bool {
    let total = plays + skips;
    plays < skips
        && total >= min_samples
        && (skips as f64) / (total as f64) >= ratio.clamp(0.0, 1.0)
}

/// Parse a Subsonic `getNowPlaying` response.
pub fn parse_nowplaying(json: &str) -> Vec<NowPlayingEntry> {
    let Ok(v) = serde_json::from_str::<Value>(json) else {
        return Vec::new();
    };
    let entries = v
        .pointer("/subsonic-response/nowPlaying/entry")
        .and_then(|e| e.as_array())
        .cloned()
        .unwrap_or_default();
    entries
        .into_iter()
        .filter_map(|e| {
            let id = e.get("id")?.as_str()?.to_string();
            Some(NowPlayingEntry {
                id,
                position_ms: e.get("positionMs").and_then(|x| x.as_i64()).unwrap_or(0),
                duration: e.get("duration").and_then(|x| x.as_i64()).unwrap_or(0),
                title: e.get("title").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                artist: e.get("artist").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                album: e.get("album").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                path: e.get("path").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                play_count: e.get("playCount").and_then(|x| x.as_i64()).unwrap_or(0),
            })
        })
        .collect()
}

/// Extract the playlist id from a Subsonic `createPlaylist` response.
pub fn parse_playlist_id(json: &str) -> Option<String> {
    let v: Value = serde_json::from_str(json).ok()?;
    v.pointer("/subsonic-response/playlist/id")
        .and_then(|i| i.as_str())
        .map(|s| s.to_string())
}

/// Extract the id of the playlist named `name` from a Subsonic `getPlaylists`
/// response (array or single-object form). Used to recover from a stale
/// stored playlist id without creating duplicate playlists.
pub fn playlist_id_named(json: &str, name: &str) -> Option<String> {
    let v: Value = serde_json::from_str(json).ok()?;
    let pl = v
        .pointer("/subsonic-response/playlists/playlist")?
        .clone();
    let items = match pl {
        Value::Array(a) => a,
        other => vec![other],
    };
    items.into_iter().find_map(|p| {
        if p.get("name").and_then(|n| n.as_str()) == Some(name) {
            p.get("id").and_then(|i| i.as_str()).map(|s| s.to_string())
        } else {
            None
        }
    })
}

// ---------------------------------------------------------------- star rating

/// Per-file playback tally for the 0-5 star system. `full` is also the
/// playcount (only full listens >= starFullPlayPercent increment it).
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct StarTally {
    /// Absolute library path + filename the tally belongs to.
    pub path: String,
    /// Last-known Navidrome media file id (for setRating / baseline reads).
    #[serde(default)]
    pub id: String,
    /// Title/artist captured at listen time (for display in dashboards).
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub artist: String,
    /// Full listens (>= full%): +1.0 star AND +1 playcount.
    pub full: i64,
    /// Half listens (half%..full%): +0.5 star, no playcount.
    pub half: i64,
    /// Skips (< half%): -0.5 star penalty, no playcount.
    pub skips: i64,
    /// Loved/favorite flag (rating >= 3). Seeded from Last.fm on first sight.
    #[serde(default)]
    pub loved: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StarBand {
    Ignore,
    Skip,
    Half,
    Full,
}

/// Classify a listen that ended at `played_pct` of its duration. Listens below
/// `ignore_pct` are Ignore (a momentary tap that never really played) - they
/// carry NO penalty and no credit, so they can't drag a rating down.
pub fn star_band(played_pct: f64, half_pct: i32, full_pct: i32, ignore_pct: i32) -> StarBand {
    if played_pct >= full_pct.max(half_pct) as f64 {
        StarBand::Full
    } else if played_pct >= half_pct as f64 {
        StarBand::Half
    } else if played_pct < ignore_pct as f64 {
        StarBand::Ignore
    } else {
        StarBand::Skip
    }
}

/// Apply one observed listen to a tally. A full listen also forgives one prior
/// skip (removes a pending -0.5 penalty), so sustained listening can recover a
/// rating. `full` is the playcount and is only ever incremented by Full.
/// `Ignore` returns the tally unchanged.
pub fn apply_band(mut t: StarTally, band: StarBand) -> StarTally {
    match band {
        StarBand::Full => {
            t.full += 1;
            if t.skips > 0 {
                t.skips -= 1;
            }
        }
        StarBand::Half => t.half += 1,
        StarBand::Skip => t.skips += 1,
        StarBand::Ignore => {}
    }
    t
}

/// Star credit in 0.5 steps: full +1.0, half +0.5, skip -0.5. Always clamped
/// to 0.0..5.0 so a rating can never go negative or exceed 5.
pub fn star_credit(t: &StarTally) -> f64 {
    (t.full as f64 + t.half as f64 * 0.5 - t.skips as f64 * 0.5).clamp(0.0, 5.0)
}

/// Seed a first-seen tally's initial rating from listening history:
/// a loved track starts at `lovedBaseStars` (default 3.0); a higher playcount
/// earns more starting stars — one step per `playsPerStarStep` full plays,
/// capped at `baseRatingCeiling`. `full` already holds the playcount
/// baseline. This maps history to a fair starting point before the user's
/// own listening re-rates it.
pub fn seed_initial_rating(
    mut t: StarTally,
    playcount: i64,
    loved: bool,
    cfg: &Config,
) -> StarTally {
    // Loved floor: at least the configured base.
    let mut credit: f64 = if loved { cfg.loved_base_stars } else { 0.0 };
    t.loved = loved;
    let step = cfg.plays_per_star_step.max(1) as f64;
    let play_credit: f64 = (playcount as f64 / step).min(cfg.base_rating_ceiling);
    credit = credit.max(play_credit);
    // Convert initial credit into half/full counts. full carries +1 each (and
    // is the playcount), so fold the whole-star part into `full` would inflate
    // playcount - instead express credit via `half` (0.5 each) only, leaving
    // `full` as the true playcount. We set half = round(credit / 0.5).
    t.half = (credit / 0.5).round() as i64;
    t.skips = 0;
    t
}

/// Seed a first-seen tally directly from an explicit external rating (e.g. a
/// Lidarr track/album rating, 0-5). Loved = rating >= 3.
pub fn seed_from_rating(mut t: StarTally, rating: f64) -> StarTally {
    let r = rating.clamp(0.0, 5.0);
    t.half = (r / 0.5).round() as i64;
    t.skips = 0;
    t.loved = r >= 3.0;
    t
}

/// Mean of the concrete external ratings collected for one track (spec:
/// multiple sources rating the same track -> average score). None when no
/// source rated it — the caller falls back to the playcount/loved seed.
pub fn avg_rating(ratings: &[f64]) -> Option<f64> {
    if ratings.is_empty() {
        return None;
    }
    Some((ratings.iter().sum::<f64>() / ratings.len() as f64).clamp(0.0, 5.0))
}

/// 0-5.0 rating, half-star granularity, capped at 5.0.
pub fn star_rating(t: &StarTally) -> f64 {
    let c = star_credit(t).clamp(0.0, 5.0);
    (c * 2.0).round() / 2.0
}

/// One full stats pass result: per-track events observed this cycle plus
/// cumulative counters so the task log reads as a real, detailed report.
    pub struct StatsReport {
        pub plays: usize,
        pub skips: usize,
        pub events: Vec<String>,
        pub total_plays: i64,
        pub total_skips: i64,
        pub tracked: usize,
        /// What is currently playing (from the getNowPlaying snapshot).
        pub now_playing: Vec<NowPlayingEntry>,
    }

/// Human-readable summary of a stats pass for the task log / dashboard.
pub fn describe(r: &StatsReport, picks: usize, filtered: usize, ratings: usize, meta_writes: usize) -> String {
    let mut lines = vec![format!(
        "stats: {} play(s), {} skip(s) observed",
        r.plays, r.skips
    )];
    if r.events.is_empty() {
        lines.push("  no playback activity observed this cycle".into());
    } else {
        lines.extend(r.events.iter().map(|e| format!("  - {e}")));
    }
    lines.push(format!(
        "  cumulative: {} full plays, {} skips across {} tracked songs",
        r.total_plays, r.total_skips, r.tracked
    ));
    if picks > 0 {
        lines.push(format!("  Top Picks playlist refreshed with {picks} tracks"));
    }
        if filtered > 0 {
            lines.push(format!("  filter proxy: {filtered} skip-heavy track(s) removed"));
        }
        if ratings > 0 {
            lines.push(format!("  star: {ratings} rating(s) published to Navidrome"));
        }
        if meta_writes > 0 {
            lines.push(format!("  meta: wrote playcount/stars/loved to {meta_writes} track(s)"));
        }
        lines.join("\n")
    }

#[cfg(target_arch = "wasm32")]
pub mod host_stats {
    use crate::config::{Config, SkipContentMode};
    use nd_pdk::host;

    use super::*;

    fn play_key(mfid: &str) -> String {
        format!("stat.play.{mfid}")
    }
    fn skip_key(mfid: &str) -> String {
        format!("stat.skip.{mfid}")
    }
    fn now_key(user: &str) -> String {
        format!("stat.now.{user}")
    }

    fn bump(key: &str, delta: i64) {
        let cur: i64 = crate::store::kv().get(key)
            .ok()
            .flatten()
            .and_then(|v| String::from_utf8_lossy(&v).parse().ok())
            .unwrap_or(0);
        let _ = crate::store::kv().set(key, (cur + delta).max(0).to_string().into_bytes());
    }

    /// Observe now-playing transitions to estimate skips AND full plays, without
    /// needing the scrobbleretriever/users host services (missing on older
    /// Navidrome). A track that leaves playback between polls is:
    ///   - a SKIP if it stopped before `threshold_pct`% of its duration;
    ///   - a FULL PLAY otherwise - which also forgives one previous skip.
    ///
    /// getNowPlaying returns every active session, so a single pass covers all
    /// users. Plays from observations are incremental (no historical scrobble
    /// ingestion), so weights build up over time on older hosts.
    /// The same pass also feeds the 0-5 star tally (per filepath+filename).
    fn observe(cfg: &Config, user: &str) -> Result<StatsReport, String> {
        let t0 = std::time::Instant::now();
        let uri = format!("getNowPlaying?u={user}");
        let json = host::subsonicapi::call(&uri).map_err(|e| e.to_string())?;
        crate::wasm::log_info(&format!("observe timing: subsonic {}ms", t0.elapsed().as_millis()));
        let t1 = std::time::Instant::now();
        let current = parse_nowplaying(&json);
        let key = now_key(user);
        let previous: Vec<NowPlayingEntry> = crate::store::kv().get(&key)
            .ok()
            .flatten()
            .and_then(|v| serde_json::from_slice(&v).ok())
            .unwrap_or_default();
        let mut plays = 0usize;
        let mut skips = 0usize;
        let mut events: Vec<String> = Vec::new();
        let t2 = std::time::Instant::now();
        crate::wasm::log_info(&format!(
            "observe timing: prev-kv get {}ms",
            t1.elapsed().as_millis()
        ));
        let current_ids: Vec<String> = current.iter().map(|e| e.id.clone()).collect();
        for prev in &previous {
            // A previously-playing track is no longer playing -> it ended.
            if !current_ids.contains(&prev.id) {
                let label = if prev.artist.is_empty() && prev.title.is_empty() {
                    format!("track {}", prev.id)
                } else {
                    format!("{} - {} [{}]", prev.artist, prev.title, prev.album)
                };
                let pct = if prev.duration > 0 {
                    (prev.position_ms as f64) / (prev.duration as f64 * 1000.0) * 100.0
                } else {
                    0.0
                };
                if is_skip(prev.duration, prev.position_ms, cfg.skip_threshold_percent) {
                    bump(&skip_key(&prev.id), 1);
                    skips += 1;
                    events.push(format!(
                        "skipped: {label} (stopped at {pct:.0}% of {}s)",
                        prev.duration
                    ));
                } else {
                    // Played through the skip threshold: full play + forgiveness.
                    bump(&play_key(&prev.id), 1);
                    bump(&skip_key(&prev.id), -1);
                    plays += 1;
                    events.push(format!("full play: {label}"));
                }
                // Star tally (0-5 rating) - independent of the filter weights.
                if cfg.star_tally_enabled && !prev.path.is_empty() {
                    record_star_listen(cfg, prev, pct);
                }
            }
        }
        let _ = crate::store::kv().set(&key, serde_json::to_vec(&current).unwrap_or_default());
        let (total_plays, total_skips, tracked) = totals();
        crate::wasm::log_info(&format!(
            "observe timing: loop+set+totals {}ms (total {}ms)",
            t2.elapsed().as_millis(),
            t0.elapsed().as_millis()
        ));
        Ok(StatsReport {
            plays,
            skips,
            events,
            total_plays,
            total_skips,
            tracked,
            now_playing: current,
        })
    }

    /// Compute an album's rating. Sources, in priority order:
    ///   1. an external source passed in (Last.fm/MusicBrainz/Navidrome), or
    ///   2. the average of the album's track star ratings (from the tally),
    ///      keyed by the album directory (parent of each track's path).
    ///
    /// Returns None when no tracks in the album are rated and no external rating.
    pub fn album_rating_for(album_dir: &str, external: Option<f64>) -> Option<f64> {
        if let Some(r) = external {
            if r > 0.0 {
                return Some(r.clamp(0.0, 5.0));
            }
        }
        // Average the tracked tracks whose path sits under this album dir.
        let mut sum = 0.0f64;
        let mut n = 0usize;
        if let Ok(keys) = crate::store::kv().list("star.tally.") {
            for k in keys {
                let Ok(Some(v)) = crate::store::kv().get(&k) else { continue };
                let Ok(t) = serde_json::from_slice::<StarTally>(&v) else { continue };
                if t.full + t.half + t.skips <= 0 {
                    continue;
                }
                let dir = std::path::Path::new(&t.path)
                    .parent()
                    .map(|p| p.to_string_lossy().to_string())
                    .unwrap_or_default();
                if dir.eq_ignore_ascii_case(album_dir) {
                    sum += star_rating(&t);
                    n += 1;
                }
            }
        }
        if n == 0 {
            None
        } else {
            Some((sum / n as f64).clamp(0.0, 5.0))
        }
    }

    fn star_tally_key(path: &str) -> String {
        format!("star.tally.{:016x}", crate::state::fnv1a64(path))
    }

    fn load_star(path: &str) -> Option<StarTally> {
        crate::store::kv()
            .get(&star_tally_key(path))
            .ok()
            .flatten()
            .and_then(|v| serde_json::from_slice::<StarTally>(&v).ok())
            .filter(|t| !t.path.is_empty())
    }

    fn save_star(t: &StarTally) {
        let _ = crate::store::kv().set(
            &star_tally_key(&t.path),
            serde_json::to_vec(t).unwrap_or_default(),
        );
    }

    /// Apply one observed listen to the star tally. Seeds the baseline once per
    /// file from Navidrome's playCount (plus Last.fm when opted in), scrobbles
    /// full listens to Last.fm when enabled, and records the star band.
    fn record_star_listen(cfg: &Config, prev: &NowPlayingEntry, played_pct: f64) {
        let mut t = load_star(&prev.path).unwrap_or_else(|| StarTally {
            path: prev.path.clone(),
            id: prev.id.clone(),
            ..Default::default()
        });
        // Keep display info fresh so dashboards can show names without lookups.
        if !prev.title.is_empty() {
            t.title = prev.title.clone();
        }
        if !prev.artist.is_empty() {
            t.artist = prev.artist.clone();
        }
        t.id = if t.id.is_empty() { prev.id.clone() } else { t.id.clone() };
        // First sight of this file: seed the playcount baseline and an initial
        // rating that rewards history (higher playcounts -> higher starting
        // stars; a Last.fm "loved" track starts at 3; a Lidarr track/album
        // rating carries over directly).
        if t.full + t.half + t.skips == 0 {
            t.id = if t.id.is_empty() { prev.id.clone() } else { t.id.clone() };
            let mut baseline = prev.play_count.max(0);
            let mut loved = false;
            // External ratings collected for the AVERAGE seed (spec: when
            // multiple sources rate the same track, average them; no source
            // -> playcount/loved seed below). Lidarr track, Lidarr album and
            // Discogs community all count as sources.
            let mut ext_ratings: Vec<f64> = Vec::new();
            if !prev.artist.is_empty() && !prev.title.is_empty() {
                if cfg.lastfm_import_playcount {
                    baseline = baseline.max(crate::favorites::host_favorites::playcount(
                        cfg,
                        &prev.artist,
                        &prev.title,
                    ));
                }
                if cfg.lastfm_import_playcount || cfg.favorites_sync_lastfm {
                    loved = crate::favorites::host_favorites::is_loved(
                        cfg,
                        &prev.artist,
                        &prev.title,
                    );
                }
                // ListenBrainz loved feedback seeds too, when the Last.fm
                // sources above didn't already love it. The file's MBID is
                // read from disk, but this whole block only runs once per
                // file ever (first sight) and only when an LB love exists.
                if !loved && cfg.listenbrainz_scrobble && !cfg.musicbrainz_token.trim().is_empty()
                {
                    let fb = crate::favorites::host_favorites::lb_feedback_cached(cfg);
                    if fb.iter().any(|f| f.score == 1) {
                        if let Some(file_tags) =
                            crate::tags::read_tags(std::path::Path::new(&prev.path))
                        {
                            let rec = file_tags.mbid_recording.trim();
                            if !rec.is_empty() && fb.iter().any(|f| f.score == 1 && f.mbid == rec)
                            {
                                loved = true;
                                crate::wasm::log_debug(&format!(
                                    "star seed: ListenBrainz loved {}",
                                    prev.path
                                ));
                            }
                        }
                    }
                }
                if !cfg.lidarr_url.trim().is_empty() {
                    if let Some(r) = crate::lidarr::host_lidarr::track_rating(
                        cfg,
                        &prev.album,
                        &prev.artist,
                        &prev.title,
                    ) {
                        ext_ratings.push(r);
                    }
                    if let Some(r) =
                        crate::lidarr::host_lidarr::album_rating(cfg, &prev.album, &prev.artist)
                    {
                        ext_ratings.push(r);
                    }
                }
                // Community ratings from Discogs (when enabled) join the
                // average instead of only filling a gap.
                if cfg.use_community_ratings && !cfg.discogs_token.is_empty() {
                    if let Some(release) = crate::discogs::host_discogs::search_release(
                        cfg,
                        &prev.artist,
                        &prev.album,
                    ) {
                        if let Some(rating) = release.community_rating {
                            ext_ratings.push(rating);
                        }
                    }
                }
            }
            if baseline > t.full {
                t.full = baseline;
            }
            // Average of every concrete source rating wins; otherwise the
            // playcount/loved mapping.
            t = match avg_rating(&ext_ratings) {
                Some(r) => seed_from_rating(t, r),
                None => seed_initial_rating(t, baseline, loved, cfg),
            };
        }
        let band = star_band(
            played_pct,
            cfg.star_half_play_percent,
            cfg.star_full_play_percent,
            cfg.star_ignore_percent,
        );
        // Scrobble to Last.fm/Libre.fm based on scrobbleProvider dropdown
        // or individual toggle overrides. Exactly ONE target per listen: the
        // old `provider == "lastfm" || lastfm_scrobble` also fired the lastfm
        // branch while provider=="librefm", double-posting every full listen
        // to Libre.fm.
        if band == StarBand::Full {
            let use_librefm = cfg.scrobble_provider == "librefm";
            let use_lastfm = !use_librefm
                && (cfg.scrobble_provider == "lastfm" || cfg.lastfm_scrobble);
            if use_lastfm {
                crate::favorites::host_favorites::scrobble(
                    cfg,
                    &prev.artist,
                    &prev.title,
                    &prev.album,
                    crate::state::now_ts(),
                );
            }
            if use_librefm {
                // Libre.fm uses the same API protocol as Last.fm; the base URL
                // is selected by scrobbleProvider in favorites.rs.
                crate::favorites::host_favorites::scrobble(
                    cfg,
                    &prev.artist,
                    &prev.title,
                    &prev.album,
                    crate::state::now_ts(),
                );
            }
        }
        if band == StarBand::Full && cfg.listenbrainz_scrobble {
            crate::favorites::host_favorites::listenbrainz_scrobble(
                cfg,
                &prev.artist,
                &prev.title,
                &prev.album,
                crate::state::now_ts(),
            );
        }
        let before = star_rating(&t);
        t = apply_band(t, band);
        let after = star_rating(&t);
        if before != after {
            crate::wasm::log_info(&format!(
                "star: {} - {} [{:?}] {before} -> {after} stars (full={} half={} skips={})",
                prev.artist, prev.title, prev.album, t.full, t.half, t.skips
            ));
        }
        save_star(&t);
    }

    /// Current rating + playcount for a file (None if untracked).
    pub fn star_summary(abs_path: &str) -> Option<(f64, i64)> {
        let t = load_star(abs_path)?;
        Some((star_rating(&t), t.full))
    }

    /// Re-key a tally when the organizer moves a file (old abs -> new abs),
    /// carrying the published-rating cache along so the rating survives.
    pub fn migrate_star_tally(from_abs: &str, to_abs: &str) {
        if from_abs == to_abs || from_abs.is_empty() || to_abs.is_empty() {
            return;
        }
        let Some(mut t) = load_star(from_abs) else { return };
        t.path = to_abs.to_string();
        save_star(&t);
        let _ = crate::store::kv().delete(&star_tally_key(from_abs));
        let fk = format!("star.pub.{:016x}", crate::state::fnv1a64(from_abs));
        let tk = format!("star.pub.{:016x}", crate::state::fnv1a64(to_abs));
        if let Ok(Some(v)) = crate::store::kv().get(&fk) {
            let _ = crate::store::kv().set(&tk, v);
            let _ = crate::store::kv().delete(&fk);
        }
    }

    /// Drop tallies whose file no longer exists on disk. Returns removed count.
    pub fn prune_star_tallies() -> usize {
        let mut removed = 0;
        let Ok(keys) = crate::store::kv().list("star.tally.") else {
            return 0;
        };
        if keys.is_empty() {
            return 0;
        }
        let Ok(vals) = crate::store::kv().get_many(keys) else {
            return 0;
        };
        for (k, v) in vals {
            let Ok(t) = serde_json::from_slice::<StarTally>(&v) else { continue };
            if t.path.is_empty() || std::path::Path::new(&t.path).exists() {
                continue;
            }
            let _ = crate::store::kv().delete(&k);
            removed += 1;
        }
        removed
    }

    /// Publish computed star ratings to Navidrome's native rating (setRating).
    /// Apply mode only; only tracks with >= starMinSamples listens; only when
    /// the published value would change (cached per file, capped per pass).
    /// Differ-check for push targets we can't reliably read back (or that
    /// carry no dates — the spec's "most recent rating date wins" has no
    /// date to read): remember what WE pushed per key and skip while it
    /// still matches. The value is stored only after a successful push, so
    /// failures retry next pass.
    fn rating_already_pushed(key: &str, value: f64) -> bool {
        crate::store::kv()
            .get(key)
            .ok()
            .flatten()
            .is_some_and(|prev| String::from_utf8_lossy(&prev) == value.to_string())
    }

    fn rating_mark_pushed(key: &str, value: f64) {
        let _ = crate::store::kv().set(key, value.to_string().into_bytes());
    }

    fn load_all_tallies() -> Vec<StarTally> {
        let Ok(keys) = crate::store::kv().list("star.tally.") else {
            return Vec::new();
        };
        if keys.is_empty() {
            return Vec::new();
        }
        let Ok(vals) = crate::store::kv().get_many(keys) else {
            return Vec::new();
        };
        vals.into_values()
            .filter_map(|v| serde_json::from_slice::<StarTally>(&v).ok())
            .collect()
    }

    fn load_prefix_map(prefix: &str) -> std::collections::HashMap<String, String> {
        let Ok(keys) = crate::store::kv().list(prefix) else {
            return std::collections::HashMap::new();
        };
        if keys.is_empty() {
            return std::collections::HashMap::new();
        }
        let Ok(vals) = crate::store::kv().get_many(keys) else {
            return std::collections::HashMap::new();
        };
        vals.into_iter()
            .map(|(k, v)| (k, String::from_utf8_lossy(&v).into_owned()))
            .collect()
    }

    fn album_rating_from_tallies(
        tallies: &[StarTally],
        album_dir: &str,
        external: Option<f64>,
    ) -> Option<f64> {
        if let Some(r) = external {
            if r > 0.0 {
                return Some(r.clamp(0.0, 5.0));
            }
        }
        let mut sum = 0.0f64;
        let mut n = 0usize;
        for t in tallies {
            if t.full + t.half + t.skips <= 0 {
                continue;
            }
            let dir = std::path::Path::new(&t.path)
                .parent()
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_default();
            if dir.eq_ignore_ascii_case(album_dir) {
                sum += star_rating(t);
                n += 1;
            }
        }
        if n == 0 {
            None
        } else {
            Some((sum / n as f64).clamp(0.0, 5.0))
        }
    }

    /// Run both outward star-rating publishing and playback-meta file tag writes
    /// sharing a single batched load of `star.tally.*`.
    pub fn publish_and_write_playback_meta(cfg: &Config) -> (usize, usize) {
        use crate::config::Mode;
        if cfg.mode != Mode::Apply || (!cfg.star_tally_enabled && !cfg.write_playcount) {
            return (0, 0);
        }
        let all_tallies = load_all_tallies();
        let published = match publish_star_ratings_with(cfg, &all_tallies) {
            Ok(n) => n,
            Err(e) => {
                crate::wasm::log_warn(&format!("publish_star_ratings: {e}"));
                0
            }
        };
        let written = match write_playback_meta_tags_with(cfg, &all_tallies) {
            Ok(n) => n,
            Err(e) => {
                crate::wasm::log_warn(&format!("write_playback_meta_tags: {e}"));
                0
            }
        };
        (published, written)
    }

    pub fn publish_star_ratings(cfg: &Config) -> Result<usize, String> {
        let all_tallies = load_all_tallies();
        publish_star_ratings_with(cfg, &all_tallies)
    }

    fn publish_star_ratings_with(cfg: &Config, all_tallies: &[StarTally]) -> Result<usize, String> {
        use crate::config::Mode;
        if !cfg.star_tally_enabled || cfg.mode != Mode::Apply {
            return Ok(0);
        }
        let user = crate::wasm::scan_user(cfg);
        if user.is_empty() {
            return Ok(0);
        }
        let overall_start = std::time::Instant::now();
        let overall_budget = std::time::Duration::from_secs(14);
        let mut published = 0usize;
        let mut loved_ops = 0usize;
        let stats_start = std::time::Instant::now();
        let stats_budget = std::time::Duration::from_secs(5);
        let star_pub_map = load_prefix_map("star.pub.");
        let mut rating_pub_map = load_prefix_map("rating.pub.");
        for mut t in all_tallies.iter().cloned() {
            if published >= 10
                || stats_start.elapsed() >= stats_budget
                || overall_start.elapsed() >= overall_budget
            {
                break; // cap per pass; the rest publish on later passes
            }
                if t.id.is_empty() || t.path.is_empty() {
                    continue;
                }
                if t.full + t.half + t.skips < cfg.star_min_samples as i64 {
                    continue;
                }
                let stars = star_rating(&t);
                let pub_key = format!("star.pub.{:016x}", crate::state::fnv1a64(&t.path));
                // Spec: "if no rating exists we skip" — a net-zero tally
                // (enough samples, all penalty) publishes NOTHING instead of
                // writing 0★, which Navidrome renders as unrated anyway. The
                // loved/unstar step below still runs.
                if stars > 0.0 {
                    let int_rating = stars.round() as u8;
                    let already_pub = star_pub_map
                        .get(&pub_key)
                        .is_some_and(|prev| prev == &int_rating.to_string());
                    if !already_pub {
                        let uri = format!("setRating?id={}&rating={}&u={user}", t.id, int_rating);
                        match host::subsonicapi::call(&uri) {
                            Ok(_) => {
                                crate::wasm::log_debug(&format!(
                                    "star: {} -> {}/5 (full={}, half={}, skips={})",
                                    t.path, int_rating, t.full, t.half, t.skips
                                ));
                                let _ = crate::store::kv()
                                    .set(&pub_key, int_rating.to_string().into_bytes());
                                published += 1;
                            }
                            Err(e) => crate::wasm::log_warn(&format!(
                                "setRating {} ({}): {e}",
                                t.path, t.id
                            )),
                        }
                    }
                }
                // Loved = rating >= threshold (default 3): star (favorite) tracks
                // at/above it, unstar those below, so Navidrome's heart matches.
                let should_love = stars >= cfg.loved_threshold_stars;
                if t.loved != should_love {
                    let op = if should_love { "star" } else { "unstar" };
                    let love_uri = format!("{op}?id={}&u={user}", t.id);
                    match host::subsonicapi::call(&love_uri) {
                        Ok(_) => {
                            t.loved = should_love;
                            save_star(&t);
                            loved_ops += 1;
                        }
                        Err(e) => crate::wasm::log_warn(&format!(
                            "{op} {} ({}): {e}",
                            t.path, t.id
                        )),
                    }
                }
        }
        // Push ratings to Lidarr (album + track) when enabled. Only for
        // Lidarr-tracked artists; best-effort, never fails the run.
        if cfg.rating_sync_write_to_lidarr
            && !cfg.lidarr_url.trim().is_empty()
            && !cfg.lidarr_api_key.trim().is_empty()
        {
            let mut lidarr_album_ops = 0usize;
            let mut lidarr_track_ops = 0usize;
            let lidarr_start = std::time::Instant::now();
            let lidarr_budget = std::time::Duration::from_secs(4);
            for t in all_tallies {
                if lidarr_track_ops >= 50
                    || lidarr_start.elapsed() >= lidarr_budget
                    || overall_start.elapsed() >= overall_budget
                {
                    break;
                }
                    if t.id.is_empty() || t.path.is_empty() {
                        continue;
                    }
                    if t.full + t.half + t.skips < cfg.star_min_samples as i64 {
                        continue;
                    }
                    let stars = star_rating(t);
                    if stars <= 0.0 {
                        continue;
                    }
                    // Push track rating.
                    if !t.artist.is_empty() && !t.title.is_empty() {
                        // Extract album name from the path (parent dir name).
                        let album_name = std::path::Path::new(&t.path)
                            .parent()
                            .and_then(|p| p.file_name())
                            .map(|n| n.to_string_lossy().to_string())
                            .unwrap_or_default();
                        if !album_name.is_empty() {
                            // Differ-check: only push when this track's rating
                            // actually changed (re-pushing identical values
                            // every pass spams Lidarr for nothing).
                            let rk = format!(
                                "rating.pub.lt.{:016x}",
                                crate::state::fnv1a64(&format!("{}|{}", t.artist, t.title))
                            );
                            if rating_pub_map.get(&rk).is_none_or(|p| p != &stars.to_string()) {
                                match crate::lidarr::host_lidarr::set_track_rating(
                                    cfg, &album_name, &t.artist, &t.title, stars,
                                ) {
                                    Ok(Some(_)) => {
                                        lidarr_track_ops += 1;
                                        rating_mark_pushed(&rk, stars);
                                        rating_pub_map.insert(rk, stars.to_string());
                                    }
                                    Ok(None) => {} // track not in Lidarr
                                    Err(e) => crate::wasm::log_warn(&format!(
                                        "Lidarr track setRating {} - {}: {e}",
                                        t.artist, t.title
                                    )),
                                }
                            }
                        }
                    }
                    // Push album rating (average of track ratings in this album).
                    let album_dir = std::path::Path::new(&t.path)
                        .parent()
                        .map(|p| p.to_string_lossy().to_string())
                        .unwrap_or_default();
                    if !album_dir.is_empty() && !t.artist.is_empty() {
                        let album_name = std::path::Path::new(&album_dir)
                            .file_name()
                            .map(|n| n.to_string_lossy().to_string())
                            .unwrap_or_default();
                        if !album_name.is_empty() {
                            // External album rating (from album.nfo) takes priority
                            // over the calculated track average when present.
                            let nfo_rating = if cfg.read_nfo {
                                crate::nfo::read_album_nfo(std::path::Path::new(&album_dir))
                                    .and_then(|n| n.rating)
                            } else {
                                None
                            };
                            if let Some(album_stars) = album_rating_from_tallies(all_tallies, &album_dir, nfo_rating) {
                                let rk = format!(
                                    "rating.pub.la.{:016x}",
                                    crate::state::fnv1a64(&format!("{}|{}", album_dir, t.artist))
                                );
                                if rating_pub_map.get(&rk).is_none_or(|p| p != &album_stars.to_string()) {
                                    if let Some(album) = crate::lidarr::host_lidarr::find_album(
                                        cfg, &album_name, &t.artist,
                                    ) {
                                        match crate::lidarr::host_lidarr::set_album_rating(
                                            cfg, album.id, album_stars,
                                        ) {
                                            Ok(()) => {
                                                lidarr_album_ops += 1;
                                                rating_mark_pushed(&rk, album_stars);
                                                rating_pub_map.insert(rk, album_stars.to_string());
                                            }
                                            Err(e) => crate::wasm::log_warn(&format!(
                                                "Lidarr album setRating {} - {}: {e}",
                                                t.artist, album_name
                                            )),
                                        }
                                    }
                                }
                            }
                        }
                    }
            }
            if lidarr_album_ops > 0 || lidarr_track_ops > 0 {
                crate::wasm::log_info(&format!(
                    "star: pushed {lidarr_track_ops} track(s), {lidarr_album_ops} album(s) to Lidarr"
                ));
            }
        }
        // Push ratings to ListenBrainz (track, album, artist) when enabled.
        // Reads MBIDs from the file's tags to submit accurate rankings.
        // Artist ratings use the average across all tracks by that artist.
        if cfg.listenbrainz_scrobble && !cfg.musicbrainz_token.trim().is_empty() {
            let mut lb_ops = 0usize;
            let mut artist_ratings: std::collections::HashMap<String, Vec<f64>> = std::collections::HashMap::new();
            let lb_start = std::time::Instant::now();
            let lb_budget = std::time::Duration::from_secs(4);
            for t in all_tallies {
                if lb_ops >= 50
                    || lb_start.elapsed() >= lb_budget
                    || overall_start.elapsed() >= overall_budget
                {
                    break;
                }
                    if t.id.is_empty() || t.path.is_empty() {
                        continue;
                    }
                    if t.full + t.half + t.skips < cfg.star_min_samples as i64 {
                        continue;
                    }
                    let stars = star_rating(t);
                    if stars <= 0.0 {
                        continue;
                    }
                    // Read MBIDs from the file's tags.
                    if let Ok(tagged) = lofty::read_from_path(&t.path) {
                        use lofty::prelude::*;
                        if let Some(tag) = tagged.primary_tag() {
                            // Track rating (recording MBID) — differ-check so
                            // an unchanged value isn't re-posted every pass.
                            if let Some(rec_mbid) = tag.get_string(&ItemKey::MusicBrainzRecordingId) {
                                if !rec_mbid.is_empty() {
                                    let rk = format!("rating.pub.lb.t.{rec_mbid}");
                                    if rating_pub_map.get(&rk).is_none_or(|p| p != &stars.to_string())
                                        && crate::favorites::host_favorites::listenbrainz_rate_track(
                                            cfg,
                                            rec_mbid,
                                            stars,
                                        )
                                    {
                                        rating_mark_pushed(&rk, stars);
                                        rating_pub_map.insert(rk, stars.to_string());
                                        lb_ops += 1;
                                    }
                                }
                            }
                            // Album rating: look up release_group_mbid from
                            // MusicBrainz cache, then rate on ListenBrainz.
                            if let Some(rel_mbid) = tag.get_string(&ItemKey::MusicBrainzReleaseId) {
                                if let Some(rg_mbid) = crate::musicbrainz::release_group_for_release(rel_mbid) {
                                    let rk = format!("rating.pub.lb.a.{rg_mbid}");
                                    if rating_pub_map.get(&rk).is_none_or(|p| p != &stars.to_string())
                                        && crate::favorites::host_favorites::listenbrainz_rate_album(
                                            cfg,
                                            &rg_mbid,
                                            stars,
                                        )
                                    {
                                        rating_mark_pushed(&rk, stars);
                                        rating_pub_map.insert(rk, stars.to_string());
                                        lb_ops += 1;
                                    }
                                }
                            }
                            // Collect artist ratings for averaging.
                            if let Some(artist_mbid) = tag.get_string(&ItemKey::MusicBrainzArtistId) {
                                if !artist_mbid.is_empty() {
                                    artist_ratings.entry(artist_mbid.to_string())
                                        .or_default()
                                        .push(stars);
                                }
                            }
                        }
                    }
            }
            // Submit average artist ratings to ListenBrainz (differ-checked
            // against the last pushed average).
            for (mbid, ratings) in &artist_ratings {
                if !ratings.is_empty() {
                    let avg = ratings.iter().sum::<f64>() / ratings.len() as f64;
                    let avg_rounded = (avg * 2.0).round() / 2.0; // half-star steps
                    let rk = format!("rating.pub.lb.r.{mbid}");
                    if rating_pub_map.get(&rk).is_none_or(|p| p != &avg_rounded.to_string())
                        && crate::favorites::host_favorites::listenbrainz_rate_artist(
                            cfg,
                            mbid,
                            avg_rounded,
                        )
                    {
                        rating_mark_pushed(&rk, avg_rounded);
                        rating_pub_map.insert(rk, avg_rounded.to_string());
                        lb_ops += 1;
                    }
                }
            }
            if lb_ops > 0 {
                crate::wasm::log_info(&format!(
                    "star: pushed {lb_ops} rating(s) to ListenBrainz"
                ));
            }
        }
        if published > 0 || loved_ops > 0 {
            crate::wasm::log_info(&format!(
                "star: published {published} rating(s), {loved_ops} loved-status change(s) to Navidrome"
            ));
        }
        // Remember the count for the dashboard heartbeat (R13).
        let _ = crate::store::kv()
            .set("star.lastpub", published.to_string().into_bytes());
        Ok(published)
    }

    /// Pull star ratings from Navidrome (setRating) into the plugin DB.
    /// Reads getStarred2 to find rated/loved tracks, then seeds the plugin's
    /// StarTally with the external rating when no local data exists yet.
    /// Useful when ratings were set manually in Navidrome's UI or another
    /// Subsonic client. Returns how many tracks were seeded.
    pub fn pull_navidrome_ratings(cfg: &Config) -> Result<usize, String> {
        use crate::config::Mode;
        if cfg.mode != Mode::Apply {
            return Ok(0);
        }
        let user = crate::wasm::scan_user(cfg);
        if user.is_empty() {
            return Ok(0);
        }
        // Try to read from webhook cache file first (instant, no HTTP).
        // The webhook background thread populates this file every 5 min.
        let cache_path = std::path::Path::new("/data/plugins/nd-organizer/storage/starred_cache.json");
        if cache_path.exists() {
            if let Ok(data) = std::fs::read_to_string(cache_path) {
                if let Ok(cached) = serde_json::from_str::<serde_json::Value>(&data) {
                    if let Some(songs) = cached.get("songs").and_then(|s| s.as_array()) {
                        let mut seeded = 0usize;
                        for song in songs {
                            let song_id = song.get("id").and_then(|id| id.as_str()).unwrap_or("");
                            let path = song.get("path").and_then(|p| p.as_str()).unwrap_or("");
                            let title = song.get("title").and_then(|t| t.as_str()).unwrap_or("");
                            let artist = song.get("artist").and_then(|a| a.as_str()).unwrap_or("");
                            if path.is_empty() || song_id.is_empty() {
                                continue;
                            }
                            let existing = load_star(path);
                            if existing.is_some() {
                                continue;
                            }
                            let mut t = StarTally {
                                path: path.to_string(),
                                id: song_id.to_string(),
                                title: title.to_string(),
                                artist: artist.to_string(),
                                ..Default::default()
                            };
                            t.loved = true;
                            // Numeric Navidrome rating (set in the UI or by
                            // another Subsonic client) seeds directly when
                            // present; the loved-floor (3.0) applies only to
                            // starred entries that carry no rating — the old
                            // code ignored `rating` entirely (R5).
                            let rating = song
                                .get("rating")
                                .and_then(|r| r.as_f64())
                                .unwrap_or(0.0);
                            t = if rating > 0.0 {
                                seed_from_rating(t, rating)
                            } else {
                                seed_initial_rating(t, 0, true, cfg)
                            };
                            save_star(&t);
                            seeded += 1;
                        }
                        if seeded > 0 {
                            crate::wasm::log_info(&format!(
                                "star: pulled {seeded} rating(s) from cache file"
                            ));
                        }
                        return Ok(seeded);
                    }
                }
            }
        }
        // Fallback: trigger webhook to start pulling, return 0 for now
        let webhook_url = cfg.log_webhook_url.trim();
        if !webhook_url.is_empty() {
            let body = serde_json::json!({
                "songs": [],
                "user": user,
                "baseUrl": cfg.navidrome_url.trim().trim_end_matches('/'),
                "password": cfg.navidrome_admin_password,
            });
            let req = host::http::HTTPRequest {
                method: "POST".into(),
                url: format!("{}/starred/pull", webhook_url),
                headers: std::collections::HashMap::new(),
                no_follow_redirects: false,
                body: body.to_string().into_bytes(),
                timeout_ms: 5_000,
            };
            let _ = host::http::send(req);
        }
        Ok(0)
    }

    fn extract_path_from_song(json: &str) -> Option<String> {
        let v: Value = serde_json::from_str(json).ok()?;
        v.pointer("/subsonic-response/song/path")
            .and_then(|p| p.as_str())
            .map(|s| s.to_string())
    }

    /// Cumulative play/skip counters + how many distinct songs are tracked.
    fn totals() -> (i64, i64, usize) {
        // Batched: the N+1 per-key gets here (~200 round-trips) blew the 30s
        // task deadline whenever the sidecar was under load (walk writing
        // file-index keys at the same time) — stats tasks never completed,
        // so filters never got published.
        let kv = crate::store::kv();
        let play_keys = kv.list("stat.play.").unwrap_or_default();
        let tracked = play_keys.len();
        let plays: i64 = kv
            .get_many(play_keys)
            .unwrap_or_default()
            .values()
            .map(|v| String::from_utf8_lossy(v).parse::<i64>().unwrap_or(0))
            .sum();
        let skip_keys = kv.list("stat.skip.").unwrap_or_default();
        let skips: i64 = kv
            .get_many(skip_keys)
            .unwrap_or_default()
            .values()
            .map(|v| String::from_utf8_lossy(v).parse::<i64>().unwrap_or(0))
            .sum();
        (plays, skips, tracked)
    }

    fn all_weights() -> Vec<(String, f64, i64, i64)> {
        let mut weights = Vec::new();
        if let Ok(keys) = crate::store::kv().list("stat.play.") {
            // Batch the skip lookups: one get_many instead of one get per key
            // (N+1 blows the 30s task deadline under sidecar load).
            let skip_keys: Vec<String> = keys
                .iter()
                .map(|k| skip_key(k.strip_prefix("stat.play.").unwrap_or(k)))
                .collect();
            let kv = crate::store::kv();
            let vals = kv.get_many(keys).unwrap_or_default();
            let skip_map = kv.get_many(skip_keys).unwrap_or_default();
            for (k, v) in vals {
                let mfid = k.strip_prefix("stat.play.").unwrap_or(&k).to_string();
                let plays = String::from_utf8_lossy(&v).parse::<i64>().unwrap_or(0);
                let skips = skip_map
                    .get(&skip_key(&mfid))
                    .and_then(|v| String::from_utf8_lossy(v).parse::<i64>().ok())
                    .unwrap_or(0);
                weights.push((mfid, weight(plays, skips), plays, skips));
            }
        }
        weights.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        weights
    }

    /// Write playback metadata (playcount, star rating, loved status) into each
    /// tracked file's tags. Opt-in via `writePlaycount`, apply mode only. Loved
    /// is derived from the rating (>= 3 stars), per the "loved = 3+ stars" rule.
    pub fn write_playback_meta_tags(cfg: &Config) -> Result<usize, String> {
        let all_tallies = load_all_tallies();
        write_playback_meta_tags_with(cfg, &all_tallies)
    }

    fn write_playback_meta_tags_with(cfg: &Config, all_tallies: &[StarTally]) -> Result<usize, String> {
        use crate::config::Mode;
        if !cfg.write_playcount || cfg.mode != Mode::Apply {
            return Ok(0);
        }
        let mut written = 0usize;
        let start = std::time::Instant::now();
        let budget = std::time::Duration::from_secs(4);
        let max_per_pass = 20;
        for t in all_tallies {
            if written >= max_per_pass || start.elapsed() >= budget {
                break;
            }
            if t.path.is_empty() || !std::path::Path::new(&t.path).exists() {
                continue;
            }
                let total = t.full + t.half + t.skips;
                let stars = if total >= cfg.star_min_samples as i64 {
                    Some(star_rating(t))
                } else {
                    None
                };
                // Loved = rating >= threshold (default 3).
                let loved = stars.map(|s| s >= cfg.loved_threshold_stars);
                let abs = t.path.clone();
                let artist = t.artist.clone();
                if !crate::wasm::should_write_tags(cfg, &artist) {
                    continue; // Lidarr-tracked artist, writeTagsForTracked off
                }
                if cfg.backup_before_write {
                    if let Some(tags) = crate::tags::read_tags(std::path::Path::new(&abs)) {
                        let _ = crate::state::backup_tag_state(
                            &crate::state::host_state::new_run_id(),
                            &abs,
                            &tags,
                        );
                    }
                }
                match crate::tags::write_playback_meta(
                    std::path::Path::new(&abs),
                    stars,
                    t.full,
                    loved,
                    cfg.overwrite_existing_tags,
                ) {
                    Ok(()) => written += 1,
                    Err(e) => crate::wasm::log_warn(&format!("write playback meta {abs}: {e}")),
                }
        }
        Ok(written)
    }

    /// Rebuild the "Top Picks" Navidrome playlist from the weights.
    pub fn refresh_top_picks(cfg: &Config, count: usize) -> Result<usize, String> {
        let user = crate::wasm::scan_user(cfg);
        if user.is_empty() {
            return Err("no Navidrome user available (grant one in User Access) for Top Picks playlist".into());
        }
        let weights = all_weights();
        let top: Vec<(String, f64)> = weights
            .into_iter()
            .take(count)
            .map(|(m, w, _, _)| (m, w))
            .collect();
        if top.is_empty() {
            return Ok(0);
        }
        let build_q = |playlist_id: Option<&str>| {
            let mut q = format!(
                "createPlaylist?name={}&u={user}",
                urlencode("Top Picks")
            );
            for (mfid, _) in &top {
                q.push_str(&format!("&songId={}", urlencode(mfid)));
            }
            if let Some(id) = playlist_id {
                q.push_str(&format!("&playlistId={}", urlencode(id)));
            }
            q
        };
        // Update an existing playlist if we've created one before. If the KV key
        // was lost/reset (fresh DB, storage wipe), look one up by name first so we
        // adopt it instead of silently creating a duplicate "Top Picks".
        let stored = crate::store::kv()
            .get("stat.playlist.id")
            .ok()
            .flatten()
            .and_then(|v| String::from_utf8(v).ok())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                // KV id is missing — resolve an existing "Top Picks" by name.
                let listed = host::subsonicapi::call(&format!("getPlaylists?u={user}")).ok()?;
                let id = playlist_id_named(&listed, "Top Picks")?;
                let _ = crate::store::kv().set("stat.playlist.id", id.clone().into_bytes());
                Some(id)
            });
        // subsonicapi::call returns Ok(body) even for {"status":"failed"}
        // (HTTP 200) — treat that as an error so the stale-id recovery below
        // actually runs instead of silently keeping the dead id forever.
        let attempt = |playlist_id: Option<&str>| -> Result<String, String> {
            let r = host::subsonicapi::call(&build_q(playlist_id)).map_err(|e| e.to_string())?;
            if r.contains("\"status\":\"failed\"") || r.contains("\"error\"") {
                return Err(format!("createPlaylist failed: {r}"));
            }
            Ok(r)
        };
        let resp = match attempt(stored.as_deref()) {
            Ok(r) => r,
            Err(e) => {
                // ponytail: the stored id may point at a deleted playlist —
                // resolve the current one by name (avoids duplicates), else
                // drop the stale id and create fresh.
                crate::wasm::log_warn(&format!(
                    "top picks: createPlaylist failed ({e}), resolving by name"
                ));
                let listed = host::subsonicapi::call(&format!("getPlaylists?u={user}"))
                    .map_err(|err| format!("top picks: update failed ({e}); getPlaylists: {err}"))?;
                match playlist_id_named(&listed, "Top Picks") {
                    Some(id) => attempt(Some(&id))?,
                    None => {
                        let _ = crate::store::kv().delete("stat.playlist.id");
                        attempt(None)?
                    }
                }
            }
        };
        if let Some(pid) = parse_playlist_id(&resp) {
            let _ = crate::store::kv().set("stat.playlist.id", pid.into_bytes());
        }
        Ok(top.len())
    }

    /// Delete the Navidrome playlist named `name` (webhook dashboard file-delete
    /// signal — Navidrome keeps rows whose .nsp file vanished). Idempotent: a
    /// missing playlist is not an error.
    pub fn delete_playlist_by_name(cfg: &Config, name: &str) -> Result<(), String> {
        let user = crate::wasm::scan_user(cfg);
        if user.is_empty() {
            return Err("no Navidrome user available (grant one in User Access) to delete playlist".into());
        }
        let listed = host::subsonicapi::call(&format!("getPlaylists?u={user}"))
            .map_err(|err| format!("getPlaylists: {err}"))?;
        let Some(id) = playlist_id_named(&listed, name) else {
            crate::wasm::log_info(&format!("playlist-delete: '{name}' not found (already gone)"));
            return Ok(());
        };
        let resp = host::subsonicapi::call(&format!(
            "deletePlaylist?u={}&id={}",
            user,
            urlencode(&id)
        ))
        .map_err(|err| format!("deletePlaylist: {err}"))?;
        if resp.contains("\"status\":\"failed\"") || resp.contains("\"error\"") {
            return Err(format!("deletePlaylist failed: {resp}"));
        }
        if name == "Top Picks" {
            let _ = crate::store::kv().delete("stat.playlist.id");
        }
        crate::wasm::log_info(&format!("playlist-delete: removed '{name}' ({id})"));
        Ok(())
    }

    fn urlencode(s: &str) -> String {
        let mut out = String::new();
        for b in s.bytes() {
            match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                    out.push(b as char)
                }
                _ => out.push_str(&format!("%{:02X}", b)),
            }
        }
        out
    }

    /// One stats pass: observe full plays + skips from now-playing transitions.
    /// No scrobbleretriever/users host services needed (older Navidrome).
    pub fn poll(cfg: &Config) -> Result<StatsReport, String> {
        let user = crate::wasm::scan_user(cfg);
        if user.is_empty() {
            return Ok(StatsReport {
                plays: 0,
                skips: 0,
                events: vec![],
                total_plays: 0,
                total_skips: 0,
                tracked: 0,
                now_playing: vec![],
            });
        }
        observe(cfg, &user)
    }

    /// Publish play/skip weights + skip-heavy track IDs + keywords to the
    /// Subsonic filter proxy. The proxy re-sorts returned song lists by weight
    /// (skipped tracks sink) and limits how many skip-heavy tracks can be queued
    /// per the configured mode (exclude/third/lessThanHalf/half). No files moved.
    /// Needs apply mode + filterUrl; runs when keyword filtering or skip-content
    /// limiting is enabled.
    /// Ratings published by the most recent stats_heavy pass — the dashboard
    /// heartbeat renders this (it was hardcoded0 before, so the webhook
    /// always showed "0 rating(s) published").
    pub fn last_published_count() -> i64 {
        crate::store::kv()
            .get("star.lastpub")
            .ok()
            .flatten()
            .and_then(|v| String::from_utf8(v).ok())
            .and_then(|s| s.parse().ok())
            .unwrap_or(0)
    }

    /// Read a title-registry KV key (ndcat.*) as a string vector.
    fn registry_titles(key: &str) -> Vec<String> {
        crate::store::kv()
            .get(key)
            .ok()
            .flatten()
            .and_then(|v| serde_json::from_slice(&v).ok())
            .unwrap_or_default()
    }

    pub fn publish_filters(cfg: &Config) -> Result<usize, String> {
        use std::collections::HashMap;
        // Always push filters — dry-run only affects organizer, not proxy.
        let base = cfg.filter_url.trim().trim_end_matches('/');
        if base.is_empty() {
            return Ok(0);
        }
        let kw_on = cfg.keyword_filter_enabled;
        let mode = cfg.skip_content_mode;
        let mix_on = cfg.holiday_mix_mode != "off";
        if !kw_on && mode == SkipContentMode::None && !cfg.filter_holiday_classical && !mix_on {
            return Ok(0);
        }
        // Holiday/classical title sets from the classification registries —
        // title-keyed so organizer moves never invalidate them. Holiday titles
        // are pushed whenever either HC filter or holiday mix is enabled.
        let hc_on = cfg.filter_holiday_classical;
        let mut holiday_titles: Vec<String> = if hc_on || mix_on {
            registry_titles("ndcat.holiday")
        } else {
            Vec::new()
        };
        let mut classical_titles: Vec<String> = if hc_on {
            registry_titles("ndcat.classical")
        } else {
            Vec::new()
        };
        holiday_titles.sort_unstable();
        holiday_titles.dedup();
        classical_titles.sort_unstable();
        classical_titles.dedup();
        let ratio = cfg.skip_heavy_ratio.clamp(0.0, 1.0);
        const MIN_SAMPLES: i64 = 3;
        let tw = std::time::Instant::now();
        let all = all_weights();
        let all_len = all.len();
        // Skip-heavy = NET NEGATIVE: skipped strictly more often than ever played
        // in full (full plays forgive skips), 3+ interactions, and a skip
        // fraction at/above skipHeavyRatio. Only computed when the user wants
        // skip-content limiting at all.
        let excluded: Vec<String> = if mode == SkipContentMode::None {
            vec![]
        } else {
            all.iter()
                .filter(|(_, _, plays, skips)| hard_exclude(*plays, *skips, ratio, MIN_SAMPLES))
                .map(|(mfid, _, _, _)| mfid.clone())
                .collect()
        };
        let weights: Vec<serde_json::Value> = all
            .into_iter()
            .map(|(mfid, w, plays, skips)| serde_json::json!([mfid, w, plays, skips]))
            .collect();
        // Push the Navidrome fillerKeywords setting so it drives the proxy's
        // queue filtering (single source of truth; FILTER_KEYWORDS env is just
        // the startup default).
        let keywords = if kw_on {
            crate::organizer::filler_keyword_list(cfg)
        } else {
            Vec::new()
        };
        let payload = serde_json::json!({
            "excluded": excluded,
            "weights": weights,
            "keywords": keywords,
            "keywordFilter": kw_on,
            "filterHolidayClassical": hc_on,
            "holidayTitles": holiday_titles,
            "classicalTitles": classical_titles,
            "holidayMixMode": cfg.holiday_mix_mode,
            "holidayMixRatio": cfg.holiday_mix_ratio,
            "holidaySeasonStart": cfg.holiday_season_start,
            "holidaySeasonEnd": cfg.holiday_season_end,
            "coverage": {
                "suggested": cfg.filter_suggested,
                "playlists": cfg.filter_playlists,
                "live": cfg.filter_live,
                "albums": cfg.filter_albums,
                "search": cfg.filter_search,
            },
            "skipMode": mode.as_str(),
        })
        .to_string();
        crate::wasm::log_info(&format!(
            "publish timing: build {}ms ({} weights)",
            tw.elapsed().as_millis(),
            all_len
        ));
        let req = host::http::HTTPRequest {
            method: "POST".into(),
            url: format!("{base}/filters"),
            headers: HashMap::from([("Content-Type".into(), "application/json".into())]),
            no_follow_redirects: false,
            body: payload.into_bytes(),
            timeout_ms: 15_000,
        };
        let th = std::time::Instant::now();
        let send_result = host::http::send(req);
        crate::wasm::log_info(&format!(
            "publish timing: http {}ms",
            th.elapsed().as_millis()
        ));
        match send_result {
            Ok(Some(resp)) if (200..300).contains(&resp.status_code) => {
                crate::wasm::log_info(&format!(
                    "published {} skip-heavy flags + {} weights + {} keywords (mode {}) to filter proxy at {base}",
                    excluded.len(),
                    weights.len(),
                    keywords.len(),
                    mode.as_str()
                ));
                Ok(excluded.len())
            }
            Ok(Some(resp)) => Err(format!(
                "filter proxy {base} responded {}",
                resp.status_code
            )),
            Ok(None) => Err(format!("filter proxy {base} unreachable")),
            Err(e) => Err(e.to_string()),
        }
    }

    /// Fetch genre/mood predictions from the Essentia sidecar and write them
    /// to each track's GENRE and MOOD tags. Called when genreSource == "essentia".
    /// Also writes mood as a fallback when AudioMuse didn't provide it.
    /// Returns the count of files whose tags were actually modified.
    pub fn write_essentia_genres(
        cfg: &crate::config::Config,
        library_id: i32,
        files: &[(String, crate::tags::TrackTags)],
        fin: &std::collections::HashMap<String, std::path::PathBuf>,
        timeout_ms: i32,
    ) -> usize {
        let base = cfg.essentia_url.trim().trim_end_matches('/');
        if base.is_empty() {
            return 0;
        }
        let mut written = 0usize;
        let total = files.len();
        for (rel, _ft) in files {
            let Some(abs) = fin.get(rel) else { continue };
            // Per-track meta: essentia analysis ran on this track — never
            // again. The 7-day KV TTL existed only because the cache was the
            // sole record; the file-resident flag outlives it (and renames).
            if crate::tags::is_checked(abs, crate::tags::FLAG_ESSENTIA) {
                continue;
            }
            let path_str = crate::scan::sidecar_path(library_id, abs);
            let cache_key = format!("essentia:{}", path_str);
            // Check cache first (7-day TTL).
            if let Ok(Some(v)) = crate::store::kv().get(&cache_key) {
                if let Ok(val) = serde_json::from_slice::<serde_json::Value>(&v) {
                    if write_essentia_tags(abs, &val, cfg.overwrite_existing_tags) {
                        written += 1;
                        crate::wasm::log_debug(&format!("essentia: cached genre for {}", abs.file_name().unwrap_or_default().to_string_lossy()));
                    }
                    // Migration: the analysis exists (cache hit) — persist the
                    // flag so the TTL can never trigger a re-analysis.
                    let _ = crate::tags::mark_checked(abs, crate::tags::FLAG_ESSENTIA);
                }
                continue;
            }
            let body = serde_json::json!({
                "path": &path_str,
                "genres": true,
                "moods": true,
                "structure": cfg.essentia_structure,
                "chroma": cfg.essentia_chords,
                "bpm": cfg.essentia_bpm,
            });
            let mut headers = std::collections::HashMap::new();
            headers.insert("Content-Type".into(), "application/json".into());
            let req = host::http::HTTPRequest {
                method: "POST".into(),
                url: format!("{base}/analyze"),
                headers,
                no_follow_redirects: false,
                body: body.to_string().into_bytes(),
                timeout_ms,
            };
            match host::http::send(req) {
                Ok(Some(resp)) if resp.status_code == 200 => {
                    if let Ok(val) = serde_json::from_slice::<serde_json::Value>(&resp.body) {
                        let _ = crate::store::kv().set_with_ttl(
                            &cache_key,
                            serde_json::to_vec(&val).unwrap_or_default(),
                            7 * 24 * 3600,
                        );
                        if write_essentia_tags(abs, &val, cfg.overwrite_existing_tags) {
                            written += 1;
                            crate::wasm::log_debug(&format!("essentia: analyzed {}", abs.file_name().unwrap_or_default().to_string_lossy()));
                        }
                        // Analysis succeeded — record it on the track.
                        let _ = crate::tags::mark_checked(abs, crate::tags::FLAG_ESSENTIA);
                    }
                }
                Ok(Some(resp)) => {
                    crate::wasm::log_warn(&format!("essentia: HTTP {} for {}", resp.status_code, abs.file_name().unwrap_or_default().to_string_lossy()));
                }
                Ok(None) => {
                    crate::wasm::log_warn(&format!("essentia: no response for {}", abs.file_name().unwrap_or_default().to_string_lossy()));
                }
                Err(e) => {
                    crate::wasm::log_warn(&format!("essentia: request failed for {}: {e}", abs.file_name().unwrap_or_default().to_string_lossy()));
                }
            }
        }
        crate::wasm::log_info(&format!("essentia genres: wrote {written}/{total} tracks"));
        written
    }

    /// Fetch ONLY mood predictions for tracks whose MOOD tag is still empty.
    /// With genreSource != "essentia" write_essentia_genres never runs, and
    /// the AudioMuse API doesn't expose per-track mood — without this the
    /// sidecar's mood prediction never reaches any file (HANDOFF gap #3).
    /// Uses its own KV key ("essentia-mood:") so a moods-only response can
    /// never poison the genre cache (and vice versa). `budget_ms` bounds the
    /// WHOLE call; already-tagged files are skipped before any network use.
    /// Returns the count of files whose MOOD tag was written.
    pub fn write_essentia_moods(
        cfg: &crate::config::Config,
        library_id: i32,
        files: &[(String, crate::tags::TrackTags)],
        fin: &std::collections::HashMap<String, std::path::PathBuf>,
        budget_ms: i32,
    ) -> usize {
        let base = cfg.essentia_url.trim().trim_end_matches('/');
        if base.is_empty() {
            return 0;
        }
        let started = std::time::Instant::now();
        let budget = std::time::Duration::from_millis(budget_ms.max(0) as u64);
        let mut written = 0usize;
        for (rel, _ft) in files {
            if started.elapsed() >= budget {
                break;
            }
            let Some(abs) = fin.get(rel) else { continue };
            if crate::tags::mood_present(abs) {
                continue;
            }
            let path_str = crate::scan::sidecar_path(library_id, abs);
            let cache_key = format!("essentia-mood:{}", path_str);
            let mut val: Option<serde_json::Value> = crate::store::kv()
                .get(&cache_key)
                .ok()
                .flatten()
                .and_then(|v| serde_json::from_slice(&v).ok());
            if val.is_none() {
                let remaining = budget.saturating_sub(started.elapsed());
                if remaining < std::time::Duration::from_millis(2_000) {
                    break;
                }
                let body = serde_json::json!({
                    "path": &path_str,
                    "genres": false,
                    "moods": true,
                    "structure": false,
                    "chroma": false,
                    "bpm": false,
                });
                let mut headers = std::collections::HashMap::new();
                headers.insert("Content-Type".into(), "application/json".into());
                let req = host::http::HTTPRequest {
                    method: "POST".into(),
                    url: format!("{base}/analyze"),
                    headers,
                    no_follow_redirects: false,
                    body: body.to_string().into_bytes(),
                    timeout_ms: remaining.as_millis().min(20_000) as i32,
                };
                match host::http::send(req) {
                    Ok(Some(resp)) if resp.status_code == 200 => {
                        if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&resp.body) {
                            let _ = crate::store::kv().set_with_ttl(
                                &cache_key,
                                serde_json::to_vec(&v).unwrap_or_default(),
                                7 * 24 * 3600,
                            );
                            val = Some(v);
                        }
                    }
                    Ok(Some(resp)) => {
                        crate::wasm::log_warn(&format!(
                            "essentia moods: HTTP {} for {}",
                            resp.status_code,
                            abs.file_name().unwrap_or_default().to_string_lossy()
                        ));
                    }
                    Ok(None) => {
                        crate::wasm::log_warn(&format!(
                            "essentia moods: no response for {}",
                            abs.file_name().unwrap_or_default().to_string_lossy()
                        ));
                    }
                    Err(e) => {
                        crate::wasm::log_warn(&format!(
                            "essentia moods: request failed for {}: {e}",
                            abs.file_name().unwrap_or_default().to_string_lossy()
                        ));
                    }
                }
            }
            if let Some(v) = val {
                if write_mood_if_empty(abs, &v) {
                    written += 1;
                }
            }
        }
        if written > 0 {
            crate::wasm::log_info(&format!("essentia moods: wrote {written} track(s)"));
        }
        written
    }
}

/// Join Essentia's top mood predictions into a tag value ("calm; happy"),
/// or None when the response carries no usable mood.
fn mood_str_from(data: &serde_json::Value) -> Option<String> {
    let moods = data.get("moods").and_then(|m| m.as_array())?;
    let s: String = moods
        .iter()
        .filter_map(|m| m.get("name").and_then(|n| n.as_str()))
        .filter(|n| !n.is_empty())
        .collect::<Vec<_>>()
        .join("; ");
    (!s.is_empty()).then_some(s)
}

/// Write a mood value into the file's MOOD tag when the tag is still empty
/// (never overwrites AudioMuse's mood). Returns true when the tag changed.
fn write_mood_if_empty(path: &std::path::Path, data: &serde_json::Value) -> bool {
    use lofty::prelude::*;
    let Some(mood_str) = mood_str_from(data) else { return false };
    let Ok(mut tagged) = lofty::read_from_path(path) else {
        return false;
    };
    let Some(primary) = tagged.primary_tag() else { return false };
    let mut tag = primary.to_owned();
    if !crate::tags::get_str_any(&tag, &[ItemKey::Mood]).is_empty() {
        return false;
    }
    if !crate::tags::insert_text_any(&mut tag, &[ItemKey::Mood], &mood_str) {
        return false;
    }
    let _ = tagged.insert_tag(tag);
    crate::tags::save_tagged_atomic(&tagged, path).is_ok()
}

/// Write Essentia-predicted genres and mood to a file's tags. Returns true
/// when at least one tag was modified.
fn write_essentia_tags(path: &std::path::Path, data: &serde_json::Value, overwrite: bool) -> bool {
    use lofty::prelude::*;
    let Ok(mut tagged) = lofty::read_from_path(path) else {
        return false;
    };
    let mut tag = match tagged.primary_tag() {
        Some(t) => t.to_owned(),
        None => return false,
    };
    let mut changed = false;
    // Genres: semicolon-separated from Essentia's top predictions.
    if let Some(genres) = data.get("genres").and_then(|g| g.as_array()) {
        let genre_str: String = genres
            .iter()
            .filter_map(|g| g.get("name").and_then(|n| n.as_str()))
            .filter(|n| !n.is_empty())
            .collect::<Vec<_>>()
            .join("; ");
        if !genre_str.is_empty() {
            let existing = tag.get_string(&ItemKey::Genre).unwrap_or("");
            if crate::tags::should_write(existing, &genre_str, overwrite) {
                changed |= crate::tags::insert_text_any(&mut tag, &[ItemKey::Genre], &genre_str);
            }
        }
    }
    // Mood: only set when empty (don't overwrite AudioMuse's mood).
    if let Some(mood_str) = mood_str_from(data) {
        // ItemKey::Mood (TMOO/MOOD); Unknown("MOOD") never mapped and the
        // checked insert silently rejected it.
        let existing = crate::tags::get_str_any(&tag, &[ItemKey::Mood]);
        if existing.is_empty() {
            changed |= crate::tags::insert_text_any(&mut tag, &[ItemKey::Mood], &mood_str);
        }
    }
    // BPM: write as "BPM" tag when present.
    if let Some(bpm_val) = data.get("bpm").and_then(|b| b.as_f64()) {
        if bpm_val > 0.0 {
            let bpm_str = format!("{:.1}", bpm_val);
            let existing = crate::tags::get_str_any(&tag, &[ItemKey::Bpm, ItemKey::IntegerBpm]);
            if crate::tags::should_write(existing, &bpm_str, overwrite) {
                changed |=
                    crate::tags::insert_text_any(&mut tag, &[ItemKey::Bpm, ItemKey::IntegerBpm], &bpm_str);
            }
        }
    }
    // Key: write as "KEY" tag (e.g. "C major").
    if let Some(key) = data.get("key").and_then(|k| k.as_str()) {
        if !key.is_empty() {
            let mode = data.get("mode").and_then(|m| m.as_str()).unwrap_or("");
            let key_str = if mode.is_empty() {
                key.to_string()
            } else {
                format!("{} {}", key, mode)
            };
            let existing = crate::tags::get_str_any(&tag, &[ItemKey::InitialKey]);
            if crate::tags::should_write(existing, &key_str, overwrite) {
                changed |= crate::tags::insert_text_any(&mut tag, &[ItemKey::InitialKey], &key_str);
            }
        }
    }
    // Chord: write dominant chord from chroma analysis.
    if let Some(chords) = data.get("chords") {
        if let Some(chord) = chords.get("chord").and_then(|c| c.as_str()) {
            if !chord.is_empty() {
                let existing = crate::tags::get_str_any(&tag, &[ItemKey::Unknown("CHORD".into())]);
                if crate::tags::should_write(existing, chord, overwrite) {
                    changed |=
                        crate::tags::insert_text_any(&mut tag, &[ItemKey::Unknown("CHORD".into())], chord);
                }
            }
        }
    }
    // Structure: write section labels as a comment tag (not standard, but useful for Kodi/NFO).
    if let Some(structure) = data.get("structure").and_then(|s| s.as_array()) {
        if !structure.is_empty() {
            let sections: Vec<String> = structure
                .iter()
                .filter_map(|s| {
                    let label = s.get("label").and_then(|l| l.as_str())?;
                    let start = s.get("start").and_then(|f| f.as_f64())?;
                    Some(format!("{}@{:.0}s", label, start))
                })
                .collect();
            if !sections.is_empty() {
                let structure_str = sections.join(", ");
                let existing =
                    crate::tags::get_str_any(&tag, &[ItemKey::Unknown("STRUCTURE".into())]);
                if crate::tags::should_write(existing, &structure_str, overwrite) {
                    changed |= crate::tags::insert_text_any(
                        &mut tag,
                        &[ItemKey::Unknown("STRUCTURE".into())],
                        &structure_str,
                    );
                }
            }
        }
    }
    if !changed {
        return false;
    }
    let _ = tagged.insert_tag(tag);
    crate::tags::save_tagged_atomic(&tagged, path).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skip_rule() {
        // 3-min song, played 30s -> skipped at 30% threshold.
        assert!(is_skip(180, 30_000, 30));
        // Played 90s of 180 -> not a skip.
        assert!(!is_skip(180, 90_000, 30));
        assert!(!is_skip(0, 10, 30));
    }

    #[test]
    fn weight_and_rating() {
        assert_eq!(weight(10, 0), 10.0);
        assert_eq!(weight(10, 9), -8.0);
    }

    #[test]
    fn hard_exclude_only_when_net_negative() {
        // Skipped more than played, past cap, enough samples -> excluded.
        assert!(hard_exclude(1, 3, 0.6, 3));
        assert!(hard_exclude(2, 3, 0.6, 3));
        // Played as much as skipped: you keep coming back -> never excluded.
        assert!(!hard_exclude(3, 3, 0.6, 3));
        // You like it: more full plays than skips -> never excluded.
        assert!(!hard_exclude(5, 2, 0.6, 3));
        assert!(!hard_exclude(3, 1, 0.6, 3));
        // Not enough samples yet.
        assert!(!hard_exclude(0, 2, 0.6, 3));
        // A full play forgives a skip: 2 plays/3 skips (excluded) -> play in
        // full once more -> 3 plays/2 skips (kept).
        assert!(hard_exclude(2, 3, 0.6, 3));
        assert!(!hard_exclude(3, 2, 0.6, 3));
    }

    #[test]
    fn parses_nowplaying_and_playlist_id() {
        let np = r#"{"subsonic-response":{"nowPlaying":{"entry":[
            {"id":"s1","positionMs":10000,"duration":180,"title":"Alright","artist":"Electric Light Orchestra","album":"All Over the World"},
            {"id":"s2","positionMs":120000,"duration":240}
        ]}}}"#;
        let entries = parse_nowplaying(np);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].position_ms, 10_000);
        assert_eq!(entries[1].duration, 240);
        assert_eq!(entries[0].title, "Alright");
        assert_eq!(entries[0].artist, "Electric Light Orchestra");
        assert_eq!(entries[0].album, "All Over the World");
        assert_eq!(entries[1].title, "", "missing fields default to empty");

        assert_eq!(
            parse_playlist_id(r#"{"subsonic-response":{"playlist":{"id":"pl-9"}}}"#),
            Some("pl-9".into())
        );
    }

    #[test]
    fn finds_playlist_id_by_name() {
        let arr = r#"{"subsonic-response":{"playlists":{"playlist":[
            {"id":"aaa","name":"Other Playlist"},
            {"id":"bbb","name":"Top Picks"}
        ]}}}"#;
        assert_eq!(
            playlist_id_named(arr, "Top Picks").as_deref(),
            Some("bbb")
        );
        assert_eq!(playlist_id_named(arr, "Nope"), None);
        // single-object form (some servers omit the array for one entry)
        let one = r#"{"subsonic-response":{"playlists":{"playlist":
            {"id":"ccc","name":"Top Picks"}}}}"#;
        assert_eq!(
            playlist_id_named(one, "Top Picks").as_deref(),
            Some("ccc")
        );
        assert_eq!(playlist_id_named("not json", "x"), None);
    }

    #[test]
    fn describe_is_detailed_even_when_idle() {
        let r = StatsReport {
            plays: 1,
            skips: 2,
            events: vec![
                "full play: Electric Light Orchestra - Alright [All Over the World]".into(),
                "skipped: Radiohead - Creep [Pablo Honey] (stopped at 12% of 238s)".into(),
            ],
            total_plays: 40,
            total_skips: 9,
            tracked: 27,
            now_playing: vec![],
        };
        let msg = describe(&r, 12, 3, 2, 4);
        assert!(msg.contains("1 play(s), 2 skip(s) observed"), "{}", msg);
        assert!(msg.contains("Electric Light Orchestra - Alright"), "{}", msg);
        assert!(msg.contains("40 full plays, 9 skips across 27 tracked songs"), "{}", msg);
        assert!(msg.contains("Top Picks playlist refreshed with 12 tracks"), "{}", msg);
        assert!(msg.contains("3 skip-heavy track(s) removed"), "{}", msg);
        assert!(msg.contains("2 rating(s) published to Navidrome"), "{}", msg);
        // Idle cycle still reports useful cumulative state.
        let idle = StatsReport { plays: 0, skips: 0, events: vec![], total_plays: 40, total_skips: 9, tracked: 27, now_playing: vec![] };
        let idle_msg = describe(&idle, 0, 0, 0, 0);
        assert!(idle_msg.contains("no playback activity observed"), "{}", idle_msg);
        assert!(idle_msg.contains("40 full plays, 9 skips across 27 tracked songs"), "{}", idle_msg);
    }

    #[test]
    fn avg_rating_averages_sources_and_clamps() {
        assert_eq!(avg_rating(&[]), None);
        assert_eq!(avg_rating(&[4.0]), Some(4.0));
        assert_eq!(avg_rating(&[5.0, 3.0]), Some(4.0));
        assert_eq!(avg_rating(&[4.5, 4.0, 3.5]), Some(4.0));
        // Out-of-range junk from a source clamps into the 0-5 band.
        assert_eq!(avg_rating(&[6.0, 7.0]), Some(5.0));
    }

    #[test]
    fn base_seed_curve_uses_configured_knobs() {
        use crate::config::Config;
        // Defaults: loved base 3.0, step 5 plays, ceiling 4.5.
        let cfg = Config::default();
        // Loved floor (3.0) beats playcount 10/5=2.0 -> half = 6.
        let t = seed_initial_rating(StarTally::default(), 10, true, &cfg);
        assert_eq!(t.half, 6);
        assert!(t.loved);
        // Unloved, heavy playcount: 100/5=20 capped at 4.5 -> half = 9.
        let t = seed_initial_rating(StarTally::default(), 100, false, &cfg);
        assert_eq!(t.half, 9);
        assert!(!t.loved);
        // Custom knobs win: base 4.0, step 10, ceiling 5.0.
        let custom = Config {
            loved_base_stars: 4.0,
            plays_per_star_step: 10,
            base_rating_ceiling: 5.0,
            ..Default::default()
        };
        let t = seed_initial_rating(StarTally::default(), 10, true, &custom);
        assert_eq!(t.half, 8); // 4.0 floor vs 10/10=1.0
        let t = seed_initial_rating(StarTally::default(), 50, false, &custom);
        assert_eq!(t.half, 10); // 50/10=5.0 at the ceiling
        // A zero step can't divide (parse clamps to >=1; guard stays).
        let guarded = Config {
            plays_per_star_step: 0,
            ..Default::default()
        };
        let t = seed_initial_rating(StarTally::default(), 10, false, &guarded);
        assert_eq!(t.half, 9); // step falls back to 1 -> 10.0 capped 4.5
    }

    #[test]
    fn star_band_boundaries() {
        // 55 half / 85 full / 5 ignore.
        assert_eq!(star_band(50.0, 55, 85, 5), StarBand::Skip);
        assert_eq!(star_band(54.9, 55, 85, 5), StarBand::Skip);
        assert_eq!(star_band(55.0, 55, 85, 5), StarBand::Half);
        assert_eq!(star_band(84.0, 55, 85, 5), StarBand::Half);
        assert_eq!(star_band(85.0, 55, 85, 5), StarBand::Full);
        assert_eq!(star_band(100.0, 55, 85, 5), StarBand::Full);
        // Below the ignore threshold: ignored, no penalty.
        assert_eq!(star_band(0.0, 55, 85, 5), StarBand::Ignore);
        assert_eq!(star_band(4.9, 55, 85, 5), StarBand::Ignore);
        assert_eq!(star_band(5.0, 55, 85, 5), StarBand::Skip);
    }

    #[test]
    fn star_ignored_listens_do_not_penalize() {
        let t = StarTally { skips: 0, ..Default::default() };
        let after = apply_band(t, StarBand::Ignore);
        assert_eq!(after.skips, 0);
        assert_eq!(after.full, 0);
        assert_eq!(after.half, 0);
    }

    #[test]
    fn star_accumulates_with_penalty_and_cap() {
        // 3 full listens -> 3.0 stars (a single play can't max the rating).
        let t = apply_band(StarTally { full: 2, ..Default::default() }, StarBand::Full);
        assert_eq!(star_rating(&t), 3.0);
        // 5 full listens -> capped at 5.0 (credit never exceeds 5).
        let t = StarTally { full: 5, half: 2, skips: 1, ..Default::default() };
        assert_eq!(star_credit(&t), 5.0);
        assert_eq!(star_rating(&t), 5.0);
        // Below cap the credit is full + half*0.5 - skips*0.5.
        let t = StarTally { full: 3, half: 1, skips: 1, ..Default::default() };
        assert_eq!(star_credit(&t), 3.0);
        // 2 full + 2 half -> 3.0; skips penalize.
        let t = apply_band(apply_band(StarTally { full: 2, ..Default::default() }, StarBand::Half), StarBand::Half);
        assert_eq!(star_rating(&t), 3.0);
        // All skips -> 0.0 (penalty).
        let mut t = StarTally::default();
        for _ in 0..3 {
            t = apply_band(t, StarBand::Skip);
        }
        assert_eq!(star_rating(&t), 0.0);
    }

    #[test]
    fn star_full_listen_forgives_one_skip() {
        // 1 skip then 1 full: skip penalty is forgiven.
        let t = apply_band(StarTally::default(), StarBand::Skip);
        let t = apply_band(t, StarBand::Full);
        assert_eq!(t.skips, 0);
        assert_eq!(t.full, 1);
        assert_eq!(star_rating(&t), 1.0);
        // Half-step precision: 2 full + 1 skip -> 1.5 (not 1.0).
        let t = apply_band(StarTally { full: 2, ..Default::default() }, StarBand::Skip);
        assert_eq!(star_rating(&t), 1.5);
    }

    #[test]
    fn star_playcount_is_full_listens_only() {
        // Half listens and skips never increment the playcount.
        let t = apply_band(StarTally::default(), StarBand::Half);
        let t = apply_band(t, StarBand::Skip);
        assert_eq!(t.full, 0, "half/skip must not touch playcount");
        assert_eq!(star_credit(&t), 0.0);
    }
}

