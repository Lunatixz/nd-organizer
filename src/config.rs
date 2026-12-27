// Typed configuration for the plugin.
//
// Navidrome stores plugin config as a flat map of key -> string (the keys are
// the manifest schema property names). We parse that map into a typed struct.
// `Config::load()` reads from the host; `Config::from_map()` is pure so unit
// tests can construct configs without a running host.

use std::collections::HashMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    DryRun,
    Apply,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AcoustIdMode {
    Disabled,
    Lookup,
    Fingerprint,
}

/// How much skip-heavy (low-star) content may appear in queued song lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SkipContentMode {
    /// Keep every track (no limiting beyond weight re-sorting).
    None,
    /// Drop skip-heavy tracks from queues entirely.
    Exclude,
    /// Allow up to a third of the queue to be skip-heavy.
    Third,
    /// Allow a bit less than half (default).
    #[default]
    LessThanHalf,
    /// Allow up to half of the queue to be skip-heavy.
    Half,
}

impl SkipContentMode {
    pub fn as_str(self) -> &'static str {
        match self {
            SkipContentMode::None => "none",
            SkipContentMode::Exclude => "exclude",
            SkipContentMode::Third => "third",
            SkipContentMode::LessThanHalf => "lessThanHalf",
            SkipContentMode::Half => "half",
        }
    }

    pub fn parse(s: &str) -> SkipContentMode {
        match s.trim().to_ascii_lowercase().as_str() {
            "none" | "off" | "disabled" | "" => SkipContentMode::None,
            "exclude" | "excluded" | "drop" => SkipContentMode::Exclude,
            "third" | "1/3" => SkipContentMode::Third,
            "lessthanhalf" | "less-than-half" | "40" => SkipContentMode::LessThanHalf,
            "half" | "1/2" => SkipContentMode::Half,
            _ => SkipContentMode::LessThanHalf,
        }
    }

    /// Maximum fraction of a queued list that may be skip-heavy.
    pub fn fraction(self) -> Option<f64> {
        match self {
            SkipContentMode::None => None,
            SkipContentMode::Exclude => Some(0.0),
            SkipContentMode::Third => Some(1.0 / 3.0),
            SkipContentMode::LessThanHalf => Some(0.4),
            SkipContentMode::Half => Some(0.5),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrimarySource {
    Lidarr,
    MusicBrainz,
    AppleMusic,
    Nfo,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LidarrMode {
    Disabled,
    MetadataOnly,
    MetadataPlusRescan,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    // General
    pub mode: Mode,
    /// All libraries to organize. Empty = organize every library the plugin is
    /// granted access to (the Navidrome "Library Access" permission is the
    /// authority); non-empty = only these paths/names (a subset override).
    pub libraries: Vec<String>,
    /// Run once on plugin start. If schedule_cron is set it then also runs on
    /// that schedule; an empty cron makes this startup run the only automatic run.
    pub run_on_startup: bool,
    pub schedule_cron: String,
    /// Minimum hours between automatic pass starts (startup run + cron).
    /// Restarts/redeploys inside the window skip their run so passes never
    /// stack or wipe a pass that just started. 0 = no gate.
    pub min_hours_between_passes: i32,
    /// Automatic backup settings - executed by the webhook sidecar (the plugin
    /// can't stream its KV inside the task budget), loaded here so the
    /// manifest toggles are real config keys.
    pub backup_enabled: bool,
    pub backup_path: String,
    pub backup_every_days: i32,
    /// UI restore trigger: set to a backup zip path to run a restore (the
    /// webhook clears the field after the attempt). Empty = no restore.
    pub restore_from_zip: String,
    /// Max albums to process per scheduled run (0 = unlimited).
    pub max_albums_per_run: usize,
    /// Max directory entries a single pass scans before giving up (0 = unlimited).
    pub max_scan_entries: usize,
    /// Albums processed per background task (small batches keep the plugin lean).
    pub albums_per_task: usize,
    /// Files scanned (tags read) per scan task chunk.
    pub files_per_scan_task: usize,
    /// Only run when nothing is playing (player resources come first).
    pub run_only_when_idle: bool,

    // Background metadata refresh (enrich files without organizing)
    /// Enable background metadata refresh when organize pipeline is idle.
    /// Updates tags, NFOs, ratings for files in all libraries without moving/renaming.
    pub meta_refresh_enabled: bool,
    /// Cron schedule for metadata refresh checks (default: every 30 minutes).
    pub meta_refresh_cron: String,
    /// Skip the recurring meta_refresh sweep until this many days after the
    /// last COMPLETE pass (0 = no cooldown, every cron tick walks the library).
    /// New files and fresh gaps from organize passes are still enriched
    /// immediately by plan_enrich — this only throttles the full-library sweep.
    pub meta_refresh_cooldown_days: i64,

    // Favorites sync (Navidrome hub <-> Last.fm loved tracks)
    /// Enable favorites sync with Last.fm/Libre.fm.
    pub favorites_sync_lastfm: bool,
    /// Max favorites to process per sync pass (safety cap).
    pub favorites_sync_max: usize,
    /// Favorites sync interval in minutes (independent of main pass).
    pub favorites_sync_minutes: i32,
    /// When true, unstar in Navidrome propagates to unlove on Last.fm (and
    /// vice versa). When false, sync is additive-only (never removes).
    pub favorites_sync_bidirectional: bool,

    // Playback stats (plays/skips weighting + Top Picks playlist)
    /// Enable playback stats observation (plays/skips/Top Picks).
    pub playback_stats_enabled: bool,
    /// How often to poll getNowPlaying for play/skip detection (minutes).
    pub stats_poll_minutes: i32,
    /// Number of tracks in the "Top Picks" Navidrome playlist.
    pub top_picks_count: usize,
    /// Skip percentage threshold for skip-heavy detection.
    pub skip_threshold_percent: i32,
    /// Drop filler-keyword tracks (fillerKeywords) from the request groups the
    /// user ticked in the coverage checkboxes below (master switch).
    pub keyword_filter_enabled: bool,
    /// Coverage checkboxes for the keyword filter: which request groups the
    /// proxy drops filler-keyword tracks from. Defaults match the manifest:
    /// suggested/playlists/live on, albums/search off (opening an album or
    /// searching is a deliberate choice and keeps every track).
    pub filter_suggested: bool,
    pub filter_playlists: bool,
    pub filter_live: bool,
    pub filter_albums: bool,
    pub filter_search: bool,
    /// Drop holiday & classical tracks (classified into the ND_HOLIDAY /
    /// ND_CLASSICAL file tags) from the proxy returns — follows the same
    /// per-list coverage checkboxes as the keyword filter, but is its own
    /// master toggle.
    pub filter_holiday_classical: bool,
    /// Insert holiday music into auto-queues: "off" | "seasonal" | "always".
    pub holiday_mix_mode: String,
    /// Target fraction of auto-queue tracks to be holiday music (0.05..=0.5).
    pub holiday_mix_ratio: f64,
    /// Seasonal start date (MM-DD, e.g. "11-25").
    pub holiday_season_start: String,
    /// Seasonal end date (MM-DD, e.g. "12-31"; wrap-around like "01-06" supported).
    pub holiday_season_end: String,
    /// How much skip-heavy (low-star) content may appear in queued lists:
    /// none / exclude / third / lessThanHalf / half. The proxy enforces it.
    pub skip_content_mode: SkipContentMode,
    /// A track is 'skip-heavy' (the type limited in queues) when after at least
    /// 3 interactions, skips make up this fraction or more of them AND the track
    /// is a net negative (skipped more times than ever fully played). Full plays
    /// forgive skips, so liking a song again brings it back automatically.
    pub skip_heavy_ratio: f64,
    /// Base URL of the Subsonic proxy (e.g. http://nd-organizer-proxy:4534).
    pub filter_url: String,

    // Playback star rating + playcount (0-5.0 star system, half-star steps).
    /// Master switch for observing per-listen percentages and deriving a
    /// 0-5 star rating. The rating is kept in the plugin KVStore (MySQL-capable
    /// via persistenceBackend) and published to Navidrome's native rating
    /// (setRating); the FMPS/RATING file tag is written only when
    /// writePlaycount is on.
    pub star_tally_enabled: bool,
    /// Listen ended at/above this % of the track counts as a half star (0.5).
    pub star_half_play_percent: i32,
    /// Listen ended at/above this % counts as a full star (1.0) AND +1 playcount.
    pub star_full_play_percent: i32,
    /// Listen ended below this % is ignored entirely (no skip penalty) - a
    /// momentary tap that never really played shouldn't drag a rating down.
    pub star_ignore_percent: i32,
    /// Minimum total listens before a rating is published to Navidrome.
    pub star_min_samples: i32,
    /// Tracks rated at or above this star value are marked loved/favorite.
    pub loved_threshold_stars: f64,
    /// Base rating for a loved track when NO external rating exists — the
    /// seed curve: loved starts here, every playsPerStarStep full plays add
    /// +1★ up to baseRatingCeiling (defaults: 3.0 / 5 / 4.5).
    pub loved_base_stars: f64,
    /// Full plays per +1★ step in the base seed curve.
    pub plays_per_star_step: i64,
    /// Ceiling for the playcount-driven part of the base seed curve.
    pub base_rating_ceiling: f64,
    /// Push plugin star ratings to Lidarr when publishing to Navidrome.
    /// Requires lidarrUrl + lidarrApiKey. Only works for tracked artists.
    pub rating_sync_write_to_lidarr: bool,
    /// Pull star ratings from Navidrome (setRating) into the plugin DB on
    /// every stats pass. Useful when ratings were set manually in Navidrome's
    /// UI or another Subsonic client.
    pub rating_sync_pull_from_navidrome: bool,
    /// Scrobble full listens (>= starFullPlayPercent) to Last.fm so its
    /// playcount grows too. Keep OFF if Navidrome already scrobbles to
    /// Last.fm (double counting). Needs Last.fm auth (session key).
    pub lastfm_scrobble: bool,
    /// Scrobble full listens to ListenBrainz (MusicBrainz ecosystem). Keep
    /// OFF if Navidrome already scrobbles via ListenBrainz. Uses the same
    /// token as musicbrainzToken (MusicBrainz ecosystem, same account).
    pub listenbrainz_scrobble: bool,
    /// Which scrobble provider to use: "none", "lastfm", or "librefm".
    /// When "lastfm", uses lastfmApiKey/lastfmUser. When "librefm", uses
    /// librefmApiKey/librefmUser (and librefmSessionKey when set — the
    /// OAuth-approved session). Both use the same protocol.
    pub scrobble_provider: String,
    /// Seed a track's playcount baseline from Last.fm on first observation.
    pub lastfm_import_playcount: bool,
    /// When set, the next run pass rolls back that run's changes instead of
    /// organizing. Empty disables rollback.
    pub rollback_run_id: String,
    /// Optional URL to POST each run's report to (a hosted log: ntfy, Gotify,
    /// Discord webhook, Loki push endpoint, ...).
    pub log_webhook_url: String,
    /// Optional token sent as X-Token (and Authorization: Bearer) header.
    pub log_webhook_token: String,

    // Persistence backend. "host" = Navidrome-managed SQLite KVStore (default).
    // "mysql" = the plugin's KVStore state lives in your MySQL/MariaDB via
    // the mysql sidecar (persistenceUrl). Only the sidecar URL is needed here;
    // the sidecar connects to your DB using the credentials below.
    pub persistence_backend: String,
    pub persistence_url: String,
    pub mysql_host: String,
    pub mysql_port: u16,
    pub mysql_name: String,
    pub mysql_user: String,
    pub mysql_password: String,

    // Classification
    pub soundtrack_folder: String,
    pub various_folder: String,
    pub singles_folder: String,
    /// Nest soundtracks under the various-artist folder. Singles are governed by
    /// `singles_under_artist` (they go under the single's artist).
    pub nest_buckets_under_various: bool,
    pub incomplete_album_min_tracks: usize,
    pub classify_from_mb: bool,

    // Sidecar metadata (Kodi-style NFO)
    pub read_nfo: bool,
    pub write_nfo: bool,

    // Schemas
    pub folder_schema: String,
    pub file_schema: String,
    pub rename_sidecars: bool,
    pub illegal_char_replacement: String,
    pub max_name_length: usize,
    pub prune_empty_dirs: bool,
    /// Delete folders that contain no audio files at all (only images/nfo/lyrics
    /// or other misc files remain). Runs after organizing, apply mode only.
    pub cleanup_no_audio_folders: bool,
    /// Skip a run when a required external metadata source (AcoustID /
    /// MusicBrainz / Lidarr) is unreachable, retrying later instead of
    /// organizing on degraded metadata. Off = run best-effort anyway.
    pub meta_gate_enabled: bool,
    /// Fall back to parsing the filename ("01 - Artist - Title.flac") when a
    /// file has no usable embedded tags, so tagless files still get organized.
    pub parse_filenames: bool,
    /// Fetch the MusicBrainz release tracklist and fill a track's MISSING tag
    /// fields (title/artist/track/year/MBIDs) during a run. Apply mode only.
    pub auto_tag_from_mb: bool,
    /// Report files across the library that share an audio fingerprint
    /// (possible duplicates). Report-only - nothing is moved.
    pub detect_duplicates: bool,
    /// Write ReplayGain track gain/peak tags (REPLAYGAIN_TRACK_GAIN/PEAK) via
    /// the acoustid sidecar's ffmpeg loudness analysis. Apply mode only.
    pub write_replaygain: bool,
    /// ReplayGain scope: "track" writes only per-track tags; "album" also
    /// writes album-level tags (mean gain / max peak across the album).
    pub replay_gain_mode: String,
    /// ReplayGain reference loudness in LUFS (ReplayGain standard is -18).
    pub replay_gain_reference: f64,
    /// Periodically purge Navidrome's "missing files" list (entries whose audio
    /// file is gone) via the native `DELETE /missing` API. 0 = disabled.
    pub trim_missing_days: i64,
    /// Admin username for the native Navidrome API (needed to delete missing
    /// files, which is admin-only). Falls back to scanUser.
    pub navidrome_admin_user: String,
    /// Admin password for the native Navidrome API (basic auth).
    pub navidrome_admin_password: String,
    /// Navidrome's Subsonic base URL as reachable from the webhook container
    /// (the webhook uses it for the background starred-ratings pull).
    pub navidrome_url: String,
    pub skip_hidden_files: bool,
    pub preserve_recording_type: bool,
    pub singles_under_artist: bool,
    /// Route single-track and incomplete albums to the Singles folder. Off =
    /// they stay as normal albums in their own folder.
    pub singles_enabled: bool,
    /// Comma-separated keywords that mark a track as filler (intro/outro/...).
    /// Used to report filler tracks; the filter proxy drops them by title.
    pub filler_keywords: String,
    /// Path prefixes/globs under the library root that must never be touched.
    pub exclude_paths: Vec<String>,
    /// Destination library path/name for cross-library moves. Empty = disabled
    /// (keep in place). When set, processed albums are moved to this library
    /// after processing. Supports cross-filesystem moves via copy+delete.
    pub move_destination_library: String,
    /// Allow rename/move within the destination library (meta-only). Default off.
    pub enable_library_rename: bool,
    /// Snapshot previous tags (and original .nfo) to plugin storage before any
    /// tag/nfo write. Metadata-only, never copies audio bytes.
    pub backup_before_write: bool,
    /// Days to keep metadata backups before pruning. 0 = keep forever.
    pub backup_retention_days: i32,
    /// Days to keep rollback data (apply records + file/nfo backups) before
    /// pruning. 0 = keep forever. Old runs are removed so the DB doesn't grow
    /// without bound; recent runs stay restorable.
    pub rollback_retention_days: i32,

    // Identity verification
    pub verify_identity: bool,
    pub force_fingerprint: bool,
    pub force_refingerprint_unknown_artist: bool,
    pub min_confidence: f64,
    pub skip_unverified: bool,
    pub acoustid_mode: AcoustIdMode,
    pub acoustid_api_key: String,
    /// URL of the AcoustID fingerprint sidecar (Docker), e.g. http://nd-organizer-acoustid:8097
    pub acoustid_url: String,

    // Metadata sources
    pub primary_source: PrimarySource,
    pub musicbrainz_token: String,
    pub lastfm_api_key: String,
    pub lastfm_user: String,
    /// Last.fm API secret (write methods need an api_sig).
    pub lastfm_api_secret: String,
    /// Last.fm account password (used once to obtain a session key).
    pub lastfm_password: String,
    /// Libre.fm account (falls back to the last.fm user/password when empty).
    /// Libre.fm speaks the same Audioscrobbler API on its own base URL.
    pub librefm_user: String,
    pub librefm_password: String,
    /// Libre.fm issues its OWN API keys (32 chars, libre.fm/api-keys.php) —
    /// last.fm keys are rejected there with "Invalid authentication token".
    /// Falls back to the last.fm key/secret when empty (reads only).
    pub librefm_api_key: String,
    pub librefm_api_secret: String,
    /// OAuth-approved Libre.fm session key (auth.getToken -> browser approve
    /// -> auth.getSession). When set, favorites/scrobble auth uses it directly
    /// and skips getMobileSession — Libre.fm's getMobileSession is broken
    /// server-side (pylast issue #168, dead since <=2016).
    pub librefm_session_key: String,
    /// Listen-history hub (webhook sidecar thread): pull every play from these
    /// sources into the sidecar's listen_history table and mirror plays the
    /// push targets lack. Consumed by the webhook, loaded here so the manifest
    /// toggles are real config keys.
    pub history_sync_enabled: bool,
    pub history_sync_sources: String,
    pub history_sync_push: String,
    pub history_sync_minutes: i32,
    pub genre_source: String,
    pub overwrite_existing_tags: bool,
    pub write_playcount: bool,

    // Artwork
    pub embed_artwork: bool,
    pub write_cover_jpg: bool,
    pub overwrite_art: bool,
    pub artwork_source: String,
    pub artwork_front: bool,
    pub artwork_back: bool,
    pub artwork_cd: bool,
    pub artwork_booklet: bool,

    // Lyrics
    pub lyrics_source: String,
    pub lyrics_format: String,

    // Lidarr
    pub lidarr_url: String,
    pub lidarr_api_key: String,
    pub lidarr_mode: LidarrMode,
    pub write_tags_for_tracked: bool,
    pub lidarr_force_search_incomplete: bool,
    /// Use Lidarr's naming schema (from /config/naming) for folders/files
    /// instead of the plugin's folderSchema/fileSchema.
    pub use_lidarr_naming_schema: bool,

    // AudioMuse-AI
    pub audiomuse_url: String,
    pub audiomuse_token: String,
    /// URL of the Essentia genre/mood analysis sidecar (fallback when AudioMuse is unreachable).
    pub essentia_url: String,
    /// Fetch song structure (intro/verse/chorus/outro) from Essentia.
    pub essentia_structure: bool,
    /// Fetch chord progression from Essentia.
    pub essentia_chords: bool,
    /// Fetch BPM and key from Essentia.
    pub essentia_bpm: bool,
    /// Detect duplicates/covers via audio fingerprinting (Essentia).
    pub essentia_fingerprint: bool,
    pub notify_audiomuse_after_run: bool,
    pub write_acoustic_tags: bool,
    /// Verify instrumental tracks — strip "(Instrumental)" from title if not truly instrumental.
    pub verify_instrumental: bool,
    /// Verify acoustic performance — append "(Acoustic)" to title if track is acoustic but not labeled.
    pub verify_acoustic: bool,
    /// Submit fingerprints to AcoustID for tracks that have MusicBrainz IDs.
    pub acoustid_submit: bool,

    // Discogs (credits, release info, community ratings)
    pub discogs_token: String,
    pub discogs_credits: bool,

    // TheAudioDB (fanart, artist bios, album descriptions)
    pub theaudiodb_key: String,
    pub theaudiodb_fanart: bool,

    // Genius (lyrics, annotations, artist backgrounds)
    pub genius_token: String,

    // Apple Music (iTunes APIs + Apple Music web scraping)
    pub apple_music_countries: String,
    pub apple_music_cache_ttl: i32,
    pub apple_music_artist_images: bool,
    pub apple_music_artist_bios: bool,
    pub apple_music_similar_artists: bool,
    pub apple_music_album_art: bool,
    pub apple_music_album_info: bool,

    // ListenBrainz username (defaults to lastfmUser if empty)
    pub listenbrainz_user: String,

    // Community ratings (opt-in)
    /// When enabled, community ratings from Discogs are used
    /// to seed initial star ratings. When disabled (default), only personal
    /// ratings from Lidarr and the plugin's own play/skip behavior are used.
    pub use_community_ratings: bool,

    // Scanning
    pub scan_user: String,
    pub trigger_scan_after_run: bool,
    pub scan_after_album: bool,
    pub scan_after_tag_write: bool,
    pub scan_debounce_seconds: i32,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            mode: Mode::DryRun,
            libraries: Vec::new(),
            run_on_startup: false,
            schedule_cron: String::new(),
            min_hours_between_passes: 12,
            backup_enabled: false,
            backup_path: String::new(),
            backup_every_days: 7,
            restore_from_zip: String::new(),
            max_albums_per_run: 100,
            max_scan_entries: 0, // 0 = unlimited (opt-in per-pass cap)
            albums_per_task: 5,
            files_per_scan_task: 30,
            run_only_when_idle: true,
            meta_refresh_enabled: false,
            meta_refresh_cron: "*/30 * * * *".to_string(),
            meta_refresh_cooldown_days: 30,
            favorites_sync_lastfm: false,
            favorites_sync_max: 500,
            favorites_sync_minutes: 30,
            favorites_sync_bidirectional: false,
            playback_stats_enabled: false,
            stats_poll_minutes: 30,
            top_picks_count: 50,
            skip_threshold_percent: 30,
            keyword_filter_enabled: true,
            filter_suggested: true,
            filter_playlists: true,
            filter_live: true,
            filter_albums: false,
            filter_search: false,
            filter_holiday_classical: false,
            holiday_mix_mode: "off".into(),
            holiday_mix_ratio: 0.2,
            holiday_season_start: "11-25".into(),
            holiday_season_end: "12-31".into(),
            skip_content_mode: SkipContentMode::LessThanHalf,
            skip_heavy_ratio: 0.6,
            filter_url: "http://nd-organizer-proxy:4534".into(),
            star_tally_enabled: true,
            star_half_play_percent: 55,
            star_full_play_percent: 85,
            star_ignore_percent: 5,
            star_min_samples: 3,
            loved_threshold_stars: 3.0,
            loved_base_stars: 3.0,
            plays_per_star_step: 5,
            base_rating_ceiling: 4.5,
            rating_sync_write_to_lidarr: false,
            rating_sync_pull_from_navidrome: false,
            lastfm_scrobble: false,
            listenbrainz_scrobble: false,
            scrobble_provider: "none".into(),
            lastfm_import_playcount: false,
    rollback_run_id: String::new(),
            log_webhook_url: "http://nd-organizer-webhook:8099".into(),
            log_webhook_token: String::new(),
            persistence_backend: "host".into(),
            persistence_url: "http://nd-organizer-mysql:8098".into(),
            mysql_host: "nd-organizer-mariadb".into(),
            mysql_port: 3306,
            mysql_name: "navidrome".into(),
            mysql_user: "navidrome".into(),
            mysql_password: "navidrome".into(),
            soundtrack_folder: "Sound Tracks".into(),
            various_folder: "Various Artists".into(),
            singles_folder: "Singles".into(),
            nest_buckets_under_various: true,
            incomplete_album_min_tracks: 3,
            classify_from_mb: true,
            read_nfo: true,
            write_nfo: false,
            folder_schema: "{albumArtist}/{album} ({year}) ({disambiguation})".into(),
            file_schema: "{albumArtist} {album} {track:02} - {title}".into(),
            rename_sidecars: true,
            illegal_char_replacement: "_".into(),
            max_name_length: 180,
            prune_empty_dirs: true,
            cleanup_no_audio_folders: false,
            meta_gate_enabled: true,
            parse_filenames: true,
            auto_tag_from_mb: true,
            detect_duplicates: true,
            write_replaygain: true,
            replay_gain_mode: "track".into(),
            replay_gain_reference: -18.0,
            trim_missing_days: 0, // 0 = disabled (opt-in)
            navidrome_admin_user: String::new(),
            navidrome_admin_password: String::new(),
            navidrome_url: "http://navidrome:4533".to_string(),
            skip_hidden_files: true,
            preserve_recording_type: true,
            singles_under_artist: true,
            singles_enabled: true,
            filler_keywords: "intro,outro,interlude,transition,prelude,postlude,christmas,commercial,skit,instrumental,interview,classical,karaoke,comedy,introduction".into(),
            exclude_paths: Vec::new(),
            move_destination_library: String::new(), // empty = disabled
            enable_library_rename: false,
            backup_before_write: true,
            backup_retention_days: 30,
            rollback_retention_days: 30,
            verify_identity: true,
            force_fingerprint: false,
            force_refingerprint_unknown_artist: false,
            min_confidence: 0.6,
            skip_unverified: true,
            acoustid_mode: AcoustIdMode::Fingerprint,
            acoustid_api_key: String::new(),
            acoustid_url: "http://nd-organizer-acoustid:8097".into(),
            primary_source: PrimarySource::MusicBrainz,
            musicbrainz_token: String::new(),
            lastfm_api_key: String::new(),
            lastfm_user: String::new(),
            lastfm_api_secret: String::new(),
            lastfm_password: String::new(),
            librefm_user: String::new(),
            librefm_password: String::new(),
            librefm_api_key: String::new(),
            librefm_api_secret: String::new(),
            librefm_session_key: String::new(),
            history_sync_enabled: false,
            history_sync_sources: "lastfm,librefm,listenbrainz".into(),
            history_sync_push: String::new(),
            history_sync_minutes: 60,
            genre_source: "musicbrainz".into(),
            overwrite_existing_tags: false,
            write_playcount: false,
            embed_artwork: true,
            write_cover_jpg: false,
            overwrite_art: false,
            artwork_source: "coverartarchive".into(),
            artwork_front: true,
            artwork_back: false,
            artwork_cd: false,
            artwork_booklet: false,
            lyrics_source: "lrclib".into(),
            lyrics_format: "lrc".into(),
            lidarr_url: "http://lidarr:8686".into(),
            lidarr_api_key: String::new(),
            lidarr_mode: LidarrMode::Disabled,
            write_tags_for_tracked: false,
            lidarr_force_search_incomplete: false,
            use_lidarr_naming_schema: false,
            audiomuse_url: "http://audiomuse-ai-flask-app:8000".into(),
            essentia_url: "http://nd-organizer-essentia:8101".into(),
            essentia_structure: false,
            essentia_chords: false,
            essentia_bpm: false,
            essentia_fingerprint: false,
            audiomuse_token: String::new(),
            notify_audiomuse_after_run: true,
            write_acoustic_tags: false,
            verify_instrumental: false,
            verify_acoustic: false,
            acoustid_submit: false,
            discogs_token: String::new(),
            discogs_credits: false,
            theaudiodb_key: String::new(),
            theaudiodb_fanart: false,
            genius_token: String::new(),
            apple_music_countries: String::new(),
            apple_music_cache_ttl: 7,
            apple_music_artist_images: true,
            apple_music_artist_bios: true,
            apple_music_similar_artists: true,
            apple_music_album_art: true,
            apple_music_album_info: true,
            listenbrainz_user: String::new(),
            use_community_ratings: false,
            scan_user: String::new(),
            trigger_scan_after_run: true,
            scan_after_album: true,
            scan_after_tag_write: false,
            scan_debounce_seconds: 0,
        }
    }
}

/// All config key names, used by `Config::load()` for batch KV reads.
const CONFIG_KEYS: &[&str] = &[
    "mode", "libraryId", "libraries", "runOnStartup", "scheduleCron",
    "minHoursBetweenPasses",
    "backupEnabled", "backupPath", "backupEveryDays", "restoreFromZip",
    "maxAlbumsPerRun", "maxScanEntries", "albumsPerTask", "filesPerScanTask",
    "runOnlyWhenIdle", "favoritesSyncLastfm", "favoritesSyncMax",
    "playbackStatsEnabled", "statsPollMinutes", "topPicksCount",
    "skipThresholdPercent", "keywordFilterEnabled", "skipContentMode",
        "skipHeavyRatio", "filterUrl", "filterSuggested", "filterPlaylists",
        "filterLive", "filterAlbums", "filterSearch", "filterHolidayClassical",
        "holidayMixMode", "holidayMixRatio", "holidaySeasonStart", "holidaySeasonEnd",
        "starTallyEnabled", "starHalfPlayPercent",
    "starFullPlayPercent", "starIgnorePercent", "starMinSamples",
    "lovedThresholdStars", "lovedBaseStars", "playsPerStarStep",
    "baseRatingCeiling", "lastfmScrobble", "listenbrainzScrobble",
    "scrobbleProvider", "lastfmImportPlaycount", "rollbackRunId",
    "logWebhookUrl", "logWebhookToken", "persistenceBackend", "persistenceUrl",
    "mysqlHost", "mysqlPort", "mysqlName", "mysqlUser", "mysqlPassword",
    "soundtrackFolder", "variousFolder", "singlesFolder",
    "nestBucketsUnderVarious", "incompleteAlbumMinTracks", "classifyFromMB",
    "readNfo", "writeNfo", "folderSchema", "fileSchema", "renameSidecars",
    "illegalCharReplacement", "maxNameLength", "pruneEmptyDirs",
    "cleanupNoAudioFolders", "metaGateEnabled", "parseFilenames",
    "autoTagFromMB", "detectDuplicates", "writeReplayGain", "replayGainMode",
    "replayGainReference", "trimMissingDays", "navidromeAdminUser",
    "navidromeAdminPassword", "navidromeUrl", "skipHiddenFiles", "preserveRecordingType",
    "singlesUnderArtist", "singlesEnabled", "fillerKeywords", "excludePaths",
    "moveDestinationLibrary", "enableLibraryRename", "backupBeforeWrite", "backupRetentionDays",
    "rollbackRetentionDays",     "verifyIdentity", "forceFingerprint", "forceRefingerprintUnknownArtist", "minConfidence",
    "skipUnverified", "acoustidMode", "acoustidApiKey", "acoustidUrl",
    "primarySource", "musicbrainzToken", "lastfmApiKey", "lastfmUser",
    "lastfmApiSecret", "lastfmPassword", "genreSource",
    "overwriteExistingTags", "writePlaycount", "embedArtwork", "writeCoverJpg",
    "overwriteArt", "artworkSource", "artworkFront", "artworkBack",
    "artworkCd", "artworkBooklet", "lyricsSource", "lyricsFormat",
    "lidarrUrl", "lidarrApiKey", "lidarrMode", "writeTagsForTracked",
    "lidarrForceSearchIncomplete", "useLidarrNamingSchema", "audiomuseUrl",
    "essentiaUrl", "essentiaStructure", "essentiaChords", "essentiaBpm",
    "essentiaFingerprint", "audiomuseToken", "notifyAudiomuseAfterRun",
    "writeAcousticTags", "scanUser", "triggerScanAfterRun", "scanAfterAlbum",
    "scanAfterTagWrite", "scanDebounceSeconds",
     "verifyInstrumental", "verifyAcoustic", "acoustidSubmit",
    "discogsToken", "discogsCredits", "theAudioDbKey", "theAudioDbFanart",
    "geniusToken",
    "appleMusicCountries", "appleMusicCacheTtl", "appleMusicArtistImages",
    "appleMusicArtistBios", "appleMusicSimilarArtists", "appleMusicAlbumArt",
     "appleMusicAlbumInfo",
     "metaRefreshEnabled", "metaRefreshCron", "metaRefreshCooldownDays",
     "favoritesSyncBidirectional", "favoritesSyncMinutes",
    "librefmUser", "librefmPassword", "librefmApiKey", "librefmApiSecret",
    "librefmSessionKey",
    "historySyncEnabled", "historySyncSources", "historySyncPush", "historySyncMinutes",
     "ratingSyncWriteToLidarr", "ratingSyncPullFromNavidrome",
     "useCommunityRatings", "listenbrainzUser",
];

impl Config {
    /// Read config from the Navidrome host. Only available on the wasm target
    /// (host-service imports don't exist in host test builds).
    #[cfg(target_arch = "wasm32")]
    pub fn load() -> Result<Config, String> {
        let mut map = HashMap::new();
        // Pull every declared key from the host config service. Keys that are
        // absent are simply not inserted; from_map applies defaults.
        // Note: Config keys live in the host config service (nd_pdk::host::config),
        // NOT in the regular KV store — so get_many from kv() won't work here.
        for key in CONFIG_KEYS {
            if let Ok(Some(v)) = nd_pdk::host::config::get(key) {
                map.insert(key.to_string(), v);
            }
        }
        Ok(Config::from_map(&map))
    }

    /// CRITICAL: NEVER write the full Config back to the Navidrome DB via
    /// `UPDATE plugin SET config = ...`. The user's API keys, passwords, and
    /// custom settings live in that JSONB column. Overwriting it with defaults
    /// (even if most fields match) permanently destroys secrets that cannot be
    /// recovered. If you need to change a single field, use targeted SQL like
    /// `UPDATE plugin SET config = json_set(config, '$.mode', 'Apply')` or
    /// patch only the specific key. This mistake was made on 2026-09-06 and
    /// wiped all of the user's API keys (AcoustID, Last.fm, Lidarr, etc.).
    pub fn from_map(map: &HashMap<String, String>) -> Config {
        let mut c = Config::default();
        if let Some(v) = map.get("mode") {
            c.mode = if v.eq_ignore_ascii_case("apply") {
                Mode::Apply
            } else {
                Mode::DryRun
            };
        }
        // Multi-library: `libraries` wins if present; `libraryId` is the single
        // library fallback. Accepts paths or names as comma-separated list.
        let libs = map.get("libraries").or_else(|| map.get("libraryId"));
        if let Some(v) = libs {
            let parsed = parse_string_list(v);
            if !parsed.is_empty() {
                c.libraries = parsed;
            }
        }
        c.run_on_startup = bool(map, "runOnStartup", c.run_on_startup);
        if let Some(v) = map.get("scheduleCron") {
            c.schedule_cron = v.clone();
        }
        c.min_hours_between_passes = map
            .get("minHoursBetweenPasses")
            .map(|v| v.trim().parse().unwrap_or(c.min_hours_between_passes))
            .unwrap_or(c.min_hours_between_passes);
        c.backup_enabled = bool(map, "backupEnabled", c.backup_enabled);
        if let Some(v) = map.get("backupPath") {
            c.backup_path = v.trim().to_string();
        }
        c.backup_every_days = map
            .get("backupEveryDays")
            .map(|v| v.trim().parse().unwrap_or(c.backup_every_days))
            .unwrap_or(c.backup_every_days);
        if let Some(v) = map.get("restoreFromZip") {
            c.restore_from_zip = v.trim().to_string();
        }
        if let Some(v) = map.get("rollbackRunId") {
            c.rollback_run_id = v.clone();
        }
        if let Some(v) = map.get("logWebhookUrl") {
            c.log_webhook_url = v.clone();
        }
        if let Some(v) = map.get("logWebhookToken") {
            c.log_webhook_token = v.clone();
        }
        if let Some(v) = map.get("persistenceBackend") {
            c.persistence_backend = v.trim().to_string();
        }
        if let Some(v) = map.get("persistenceUrl") {
            c.persistence_url = v.trim().to_string();
        }
        if let Some(v) = map.get("mysqlHost") {
            c.mysql_host = v.trim().to_string();
        }
        if let Some(v) = map.get("mysqlPort") {
            c.mysql_port = v.trim().parse().unwrap_or(c.mysql_port);
        }
        if let Some(v) = map.get("mysqlName") {
            c.mysql_name = v.trim().to_string();
        }
        if let Some(v) = map.get("mysqlUser") {
            c.mysql_user = v.trim().to_string();
        }
        if let Some(v) = map.get("mysqlPassword") {
            c.mysql_password = v.to_string();
        }
        if let Some(v) = map.get("maxAlbumsPerRun") {
            c.max_albums_per_run = v.trim().parse().unwrap_or(c.max_albums_per_run);
        }
        if let Some(v) = map.get("maxScanEntries") {
            c.max_scan_entries = v.trim().parse().unwrap_or(c.max_scan_entries);
        }
        if let Some(v) = map.get("albumsPerTask") {
            c.albums_per_task = v.trim().parse().unwrap_or(c.albums_per_task);
        }
        if let Some(v) = map.get("filesPerScanTask") {
            c.files_per_scan_task = v.trim().parse().unwrap_or(c.files_per_scan_task);
        }
        c.run_only_when_idle = bool(map, "runOnlyWhenIdle", c.run_only_when_idle);
        c.meta_refresh_enabled = bool(map, "metaRefreshEnabled", c.meta_refresh_enabled);
        if let Some(v) = map.get("metaRefreshCron") {
            c.meta_refresh_cron = v.clone();
        }
        if let Some(v) = map.get("metaRefreshCooldownDays") {
            c.meta_refresh_cooldown_days = v.trim().parse().unwrap_or(c.meta_refresh_cooldown_days);
        }
        c.favorites_sync_lastfm = bool(map, "favoritesSyncLastfm", c.favorites_sync_lastfm);
        if let Some(v) = map.get("favoritesSyncMax") {
            c.favorites_sync_max = v.trim().parse().unwrap_or(c.favorites_sync_max);
        }
        if let Some(v) = map.get("favoritesSyncMinutes") {
            c.favorites_sync_minutes = v.trim().parse().unwrap_or(c.favorites_sync_minutes);
        }
        c.favorites_sync_bidirectional = bool(map, "favoritesSyncBidirectional", c.favorites_sync_bidirectional);
        if let Some(v) = map.get("librefmUser") {
            c.librefm_user = v.trim().to_string();
        }
        if let Some(v) = map.get("librefmPassword") {
            c.librefm_password = v.to_string();
        }
        if let Some(v) = map.get("librefmApiKey") {
            c.librefm_api_key = v.trim().to_string();
        }
        if let Some(v) = map.get("librefmApiSecret") {
            c.librefm_api_secret = v.trim().to_string();
        }
        if let Some(v) = map.get("librefmSessionKey") {
            c.librefm_session_key = v.trim().to_string();
        }
        c.history_sync_enabled = bool(map, "historySyncEnabled", c.history_sync_enabled);
        if let Some(v) = map.get("historySyncSources") {
            c.history_sync_sources = v.trim().to_string();
        }
        if let Some(v) = map.get("historySyncPush") {
            c.history_sync_push = v.trim().to_string();
        }
        c.history_sync_minutes = map
            .get("historySyncMinutes")
            .map(|v| v.trim().parse().unwrap_or(c.history_sync_minutes))
            .unwrap_or(c.history_sync_minutes);
        c.playback_stats_enabled = bool(map, "playbackStatsEnabled", c.playback_stats_enabled);
        if let Some(v) = map.get("statsPollMinutes") {
            c.stats_poll_minutes = v.trim().parse().unwrap_or(c.stats_poll_minutes);
        }
        if let Some(v) = map.get("topPicksCount") {
            c.top_picks_count = v.trim().parse().unwrap_or(c.top_picks_count);
        }
        if let Some(v) = map.get("skipThresholdPercent") {
            c.skip_threshold_percent = v.trim().parse().unwrap_or(c.skip_threshold_percent);
        }
        c.keyword_filter_enabled = bool(map, "keywordFilterEnabled", c.keyword_filter_enabled);
        c.filter_suggested = bool(map, "filterSuggested", c.filter_suggested);
        c.filter_playlists = bool(map, "filterPlaylists", c.filter_playlists);
        c.filter_live = bool(map, "filterLive", c.filter_live);
        c.filter_albums = bool(map, "filterAlbums", c.filter_albums);
        c.filter_search = bool(map, "filterSearch", c.filter_search);
        c.filter_holiday_classical = bool(map, "filterHolidayClassical", c.filter_holiday_classical);
        if let Some(v) = map.get("holidayMixMode") {
            let s = v.trim().to_ascii_lowercase();
            c.holiday_mix_mode = match s.as_str() {
                "seasonal" | "always" => s,
                _ => "off".into(),
            };
        }
        if let Some(v) = map.get("holidayMixRatio") {
            if let Ok(r) = v.trim().parse::<f64>() {
                c.holiday_mix_ratio = r.clamp(0.05, 0.5);
            }
        }
        if let Some(v) = map.get("holidaySeasonStart") {
            let s = v.trim();
            if !s.is_empty() {
                c.holiday_season_start = s.to_string();
            }
        }
        if let Some(v) = map.get("holidaySeasonEnd") {
            let s = v.trim();
            if !s.is_empty() {
                c.holiday_season_end = s.to_string();
            }
        }
        if let Some(v) = map.get("skipContentMode") {
            c.skip_content_mode = SkipContentMode::parse(v);
        }
        if let Some(v) = map.get("skipHeavyRatio") {
            c.skip_heavy_ratio = v.trim().parse().unwrap_or(c.skip_heavy_ratio);
        }
        if let Some(v) = map.get("filterUrl") {
            c.filter_url = v.trim().to_string();
        }
        c.star_tally_enabled = bool(map, "starTallyEnabled", c.star_tally_enabled);
        if let Some(v) = map.get("starHalfPlayPercent") {
            c.star_half_play_percent = v.trim().parse().unwrap_or(c.star_half_play_percent);
        }
        if let Some(v) = map.get("starFullPlayPercent") {
            c.star_full_play_percent = v.trim().parse().unwrap_or(c.star_full_play_percent);
        }
        if let Some(v) = map.get("starIgnorePercent") {
            c.star_ignore_percent = v.trim().parse().unwrap_or(c.star_ignore_percent);
        }
        if let Some(v) = map.get("starMinSamples") {
            c.star_min_samples = v.trim().parse().unwrap_or(c.star_min_samples);
        }
        if let Some(v) = map.get("lovedThresholdStars") {
            if let Ok(x) = v.trim().parse::<f64>() {
                if (1.0..=5.0).contains(&x) {
                    c.loved_threshold_stars = x;
                }
            }
        }
        if let Some(v) = map.get("lovedBaseStars") {
            if let Ok(x) = v.trim().parse::<f64>() {
                c.loved_base_stars = x.clamp(0.0, 5.0);
            }
        }
        if let Some(v) = map.get("playsPerStarStep") {
            c.plays_per_star_step = v.trim().parse().unwrap_or(c.plays_per_star_step).max(1);
        }
        if let Some(v) = map.get("baseRatingCeiling") {
            if let Ok(x) = v.trim().parse::<f64>() {
                c.base_rating_ceiling = x.clamp(0.0, 5.0);
            }
        }
        c.lastfm_scrobble = bool(map, "lastfmScrobble", c.lastfm_scrobble);
        c.rating_sync_write_to_lidarr = bool(map, "ratingSyncWriteToLidarr", c.rating_sync_write_to_lidarr);
        c.rating_sync_pull_from_navidrome = bool(map, "ratingSyncPullFromNavidrome", c.rating_sync_pull_from_navidrome);
        c.listenbrainz_scrobble = bool(map, "listenbrainzScrobble", c.listenbrainz_scrobble);
        if let Some(v) = map.get("scrobbleProvider") {
            c.scrobble_provider = v.trim().to_string();
        }
        c.lastfm_import_playcount = bool(map, "lastfmImportPlaycount", c.lastfm_import_playcount);
        if let Some(v) = map.get("soundtrackFolder") {
            c.soundtrack_folder = v.clone();
        }
        if let Some(v) = map.get("variousFolder") {
            c.various_folder = v.clone();
        }
        if let Some(v) = map.get("singlesFolder") {
            c.singles_folder = v.clone();
        }
        c.nest_buckets_under_various =
            bool(map, "nestBucketsUnderVarious", c.nest_buckets_under_various);
        c.read_nfo = bool(map, "readNfo", c.read_nfo);
        c.write_nfo = bool(map, "writeNfo", c.write_nfo);
        if let Some(v) = map.get("incompleteAlbumMinTracks") {
            c.incomplete_album_min_tracks =
                v.trim().parse().unwrap_or(c.incomplete_album_min_tracks);
        }
        c.classify_from_mb = bool(map, "classifyFromMB", c.classify_from_mb);
        if let Some(v) = map.get("folderSchema") {
            c.folder_schema = v.clone();
        }
        if let Some(v) = map.get("fileSchema") {
            c.file_schema = v.clone();
        }
        c.rename_sidecars = bool(map, "renameSidecars", c.rename_sidecars);
        if let Some(v) = map.get("illegalCharReplacement") {
            c.illegal_char_replacement = v.clone();
        }
        if let Some(v) = map.get("maxNameLength") {
            c.max_name_length = v.trim().parse().unwrap_or(c.max_name_length);
        }
        c.prune_empty_dirs = bool(map, "pruneEmptyDirs", c.prune_empty_dirs);
        c.cleanup_no_audio_folders = bool(map, "cleanupNoAudioFolders", c.cleanup_no_audio_folders);
        c.meta_gate_enabled = bool(map, "metaGateEnabled", c.meta_gate_enabled);
        c.parse_filenames = bool(map, "parseFilenames", c.parse_filenames);
        c.auto_tag_from_mb = bool(map, "autoTagFromMB", c.auto_tag_from_mb);
        c.detect_duplicates = bool(map, "detectDuplicates", c.detect_duplicates);
        c.write_replaygain = bool(map, "writeReplayGain", c.write_replaygain);
        if let Some(v) = map.get("replayGainMode") {
            let m = v.trim().to_lowercase();
            if m == "album" || m == "track" {
                c.replay_gain_mode = m;
            }
        }
        if let Some(v) = map.get("replayGainReference") {
            if let Ok(r) = v.trim().parse::<f64>() {
                if (-40.0..=0.0).contains(&r) {
                    c.replay_gain_reference = r;
                }
            }
        }
        if let Some(v) = map.get("trimMissingDays") {
            if let Ok(d) = v.trim().parse::<i64>() {
                c.trim_missing_days = d.max(0);
            }
        }
        if let Some(v) = map.get("navidromeAdminUser") {
            c.navidrome_admin_user = v.trim().to_string();
        }
        if let Some(v) = map.get("navidromeAdminPassword") {
            c.navidrome_admin_password = v.to_string();
        }
        if let Some(v) = map.get("navidromeUrl") {
            let v = v.trim().trim_end_matches('/').to_string();
            if !v.is_empty() {
                c.navidrome_url = v;
            }
        }
        c.skip_hidden_files = bool(map, "skipHiddenFiles", c.skip_hidden_files);
        c.preserve_recording_type = bool(map, "preserveRecordingType", c.preserve_recording_type);
        c.singles_enabled = bool(map, "singlesEnabled", c.singles_enabled);
        c.singles_under_artist = bool(map, "singlesUnderArtist", c.singles_under_artist);
        if let Some(v) = map.get("fillerKeywords") {
            c.filler_keywords = v.clone();
        }
        if let Some(v) = map.get("excludePaths") {
            let parsed = parse_string_list(v);
            if !parsed.is_empty() {
                c.exclude_paths = parsed;
            }
        }
        if let Some(v) = map.get("moveDestinationLibrary") {
            let trimmed = v.trim().to_string();
            // Accept string path/name, or legacy integer ("0" = disabled)
            if trimmed.is_empty() || trimmed == "0" || trimmed == "\"\"" {
                // disabled
            } else {
                // Strip surrounding quotes if present (JSON string encoding)
                let inner = trimmed.trim_start_matches('"').trim_end_matches('"');
                if !inner.is_empty() && inner != "0" {
                    c.move_destination_library = inner.to_string();
                }
            }
        }
        c.enable_library_rename = bool(map, "enableLibraryRename", c.enable_library_rename);
        c.backup_before_write = bool(map, "backupBeforeWrite", c.backup_before_write);
        if let Some(v) = map.get("backupRetentionDays") {
            c.backup_retention_days = v.trim().parse().unwrap_or(c.backup_retention_days);
        }
        if let Some(v) = map.get("rollbackRetentionDays") {
            c.rollback_retention_days = v.trim().parse().unwrap_or(c.rollback_retention_days);
        }
        c.verify_identity = bool(map, "verifyIdentity", c.verify_identity);
        c.force_fingerprint = bool(map, "forceFingerprint", c.force_fingerprint);
        c.force_refingerprint_unknown_artist = bool(map, "forceRefingerprintUnknownArtist", c.force_refingerprint_unknown_artist);
        if let Some(v) = map.get("minConfidence") {
            c.min_confidence = v.trim().parse().unwrap_or(c.min_confidence);
        }
        c.skip_unverified = bool(map, "skipUnverified", c.skip_unverified);
        if let Some(v) = map.get("acoustidMode") {
            c.acoustid_mode = match v.as_str() {
                "disabled" => AcoustIdMode::Disabled,
                "lookup" => AcoustIdMode::Lookup,
                _ => AcoustIdMode::Fingerprint,
            };
        }
        if let Some(v) = map.get("acoustidApiKey") {
            c.acoustid_api_key = v.clone();
        }
        if let Some(v) = map.get("acoustidUrl") {
            c.acoustid_url = v.clone();
        }
        if let Some(v) = map.get("primarySource") {
            c.primary_source = match v.as_str() {
                "lidarr" => PrimarySource::Lidarr,
                "applemusic" | "itunes" => PrimarySource::AppleMusic,
                "nfo" => PrimarySource::Nfo,
                _ => PrimarySource::MusicBrainz,
            };
        }
        if let Some(v) = map.get("musicbrainzToken") {
            c.musicbrainz_token = v.clone();
        }
        if let Some(v) = map.get("lastfmApiKey") {
            c.lastfm_api_key = v.clone();
        }
        if let Some(v) = map.get("lastfmUser") {
            c.lastfm_user = v.clone();
        }
        if let Some(v) = map.get("lastfmApiSecret") {
            c.lastfm_api_secret = v.clone();
        }
        if let Some(v) = map.get("lastfmPassword") {
            c.lastfm_password = v.clone();
        }
        if let Some(v) = map.get("genreSource") {
            c.genre_source = v.clone();
        }
        c.overwrite_existing_tags = bool(map, "overwriteExistingTags", c.overwrite_existing_tags);
        c.write_playcount = bool(map, "writePlaycount", c.write_playcount);
        c.embed_artwork = bool(map, "embedArtwork", c.embed_artwork);
        c.write_cover_jpg = bool(map, "writeCoverJpg", c.write_cover_jpg);
        c.overwrite_art = bool(map, "overwriteArt", c.overwrite_art);
        if let Some(v) = map.get("artworkSource") {
            c.artwork_source = v.clone();
        }
        c.artwork_front = bool(map, "artworkFront", c.artwork_front);
        c.artwork_back = bool(map, "artworkBack", c.artwork_back);
        c.artwork_cd = bool(map, "artworkCd", c.artwork_cd);
        c.artwork_booklet = bool(map, "artworkBooklet", c.artwork_booklet);
        if let Some(v) = map.get("lyricsSource") {
            c.lyrics_source = v.clone();
        }
        if let Some(v) = map.get("lyricsFormat") {
            c.lyrics_format = v.clone();
        }
        if let Some(v) = map.get("lidarrUrl") {
            c.lidarr_url = v.clone();
        }
        if let Some(v) = map.get("lidarrApiKey") {
            c.lidarr_api_key = v.clone();
        }
        if let Some(v) = map.get("lidarrMode") {
            c.lidarr_mode = match v.as_str() {
                "metadataOnly" => LidarrMode::MetadataOnly,
                "metadataPlusRescan" => LidarrMode::MetadataPlusRescan,
                _ => LidarrMode::Disabled,
            };
        }
        c.write_tags_for_tracked = bool(map, "writeTagsForTracked", c.write_tags_for_tracked);
        c.lidarr_force_search_incomplete = bool(
            map,
            "lidarrForceSearchIncomplete",
            c.lidarr_force_search_incomplete,
        );
        c.use_lidarr_naming_schema = bool(map, "useLidarrNamingSchema", c.use_lidarr_naming_schema);
        if let Some(v) = map.get("audiomuseUrl") {
            c.audiomuse_url = v.clone();
        }
        if let Some(v) = map.get("essentiaUrl") {
            c.essentia_url = v.trim().to_string();
        }
        c.essentia_structure = bool(map, "essentiaStructure", c.essentia_structure);
        c.essentia_chords = bool(map, "essentiaChords", c.essentia_chords);
        c.essentia_bpm = bool(map, "essentiaBpm", c.essentia_bpm);
        c.essentia_fingerprint = bool(map, "essentiaFingerprint", c.essentia_fingerprint);
        c.verify_instrumental = bool(map, "verifyInstrumental", c.verify_instrumental);
        c.verify_acoustic = bool(map, "verifyAcoustic", c.verify_acoustic);
        c.acoustid_submit = bool(map, "acoustidSubmit", c.acoustid_submit);
        if let Some(v) = map.get("audiomuseToken") {
            c.audiomuse_token = v.clone();
        }
        c.notify_audiomuse_after_run =
            bool(map, "notifyAudiomuseAfterRun", c.notify_audiomuse_after_run);
        c.write_acoustic_tags = bool(map, "writeAcousticTags", c.write_acoustic_tags);
        if let Some(v) = map.get("discogsToken") {
            c.discogs_token = v.clone();
        }
        c.discogs_credits = bool(map, "discogsCredits", c.discogs_credits);
        if let Some(v) = map.get("theAudioDbKey") {
            c.theaudiodb_key = v.clone();
        }
        c.theaudiodb_fanart = bool(map, "theAudioDbFanart", c.theaudiodb_fanart);
        if let Some(v) = map.get("geniusToken") {
            c.genius_token = v.clone();
        }
        if let Some(v) = map.get("appleMusicCountries") {
            c.apple_music_countries = v.clone();
        }
        if let Some(v) = map.get("appleMusicCacheTtl") {
            c.apple_music_cache_ttl = v.trim().parse().unwrap_or(c.apple_music_cache_ttl);
        }
        c.apple_music_artist_images = bool(map, "appleMusicArtistImages", c.apple_music_artist_images);
        c.apple_music_artist_bios = bool(map, "appleMusicArtistBios", c.apple_music_artist_bios);
        c.apple_music_similar_artists = bool(map, "appleMusicSimilarArtists", c.apple_music_similar_artists);
        c.apple_music_album_art = bool(map, "appleMusicAlbumArt", c.apple_music_album_art);
        c.apple_music_album_info = bool(map, "appleMusicAlbumInfo", c.apple_music_album_info);
        if let Some(v) = map.get("listenbrainzUser") {
            c.listenbrainz_user = v.clone();
        }
        c.use_community_ratings = bool(map, "useCommunityRatings", c.use_community_ratings);
        if let Some(v) = map.get("scanUser") {
            c.scan_user = v.clone();
        }
        c.trigger_scan_after_run = bool(map, "triggerScanAfterRun", c.trigger_scan_after_run);
        c.scan_after_album = bool(map, "scanAfterAlbum", c.scan_after_album);
        c.scan_after_tag_write = bool(map, "scanAfterTagWrite", c.scan_after_tag_write);
        if let Some(v) = map.get("scanDebounceSeconds") {
            c.scan_debounce_seconds = v.trim().parse().unwrap_or(c.scan_debounce_seconds);
        }
        c
    }
}

fn bool(map: &HashMap<String, String>, key: &str, default: bool) -> bool {
    match map.get(key).map(|s| s.trim().to_ascii_lowercase()) {
        Some(v) if v == "true" || v == "1" || v == "yes" => true,
        Some(v) if v == "false" || v == "0" || v == "no" => false,
        _ => default,
    }
}

/// Parse a string-list value that may be a JSON array ("[\"a\",\"b\"]") or a
/// comma-separated list ("a, b").
fn parse_string_list(v: &str) -> Vec<String> {
    let trimmed = v.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    if let Ok(json) = serde_json::from_str::<Vec<String>>(trimmed) {
        return json
            .iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
    }
    trimmed
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

/// Parse a library-id value that may be a JSON array ("[1,2]"), a comma list
/// ("1, 2") or a single integer ("1").
fn parse_library_list(v: &str) -> Vec<i32> {
    let trimmed = v.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    if let Ok(json) = serde_json::from_str::<Vec<serde_json::Value>>(trimmed) {
        return json
            .iter()
            .filter_map(|x| {
                x.as_i64()
                    .or_else(|| x.as_str().and_then(|s| s.trim().parse().ok()))
            })
            .filter(|&n| n > 0)
            .map(|n| n as i32)
            .collect();
    }
    trimmed
        .split(',')
        .filter_map(|s| s.trim().parse::<i32>().ok())
        .filter(|&n| n > 0)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn defaults_apply_when_empty() {
        let c = Config::from_map(&HashMap::new());
        assert_eq!(c.mode, Mode::DryRun);
        assert_eq!(c.folder_schema, "{albumArtist}/{album} ({year}) ({disambiguation})");
        assert_eq!(c.file_schema, "{albumArtist} {album} {track:02} - {title}");
        assert_eq!(c.soundtrack_folder, "Sound Tracks");
        assert_eq!(c.incomplete_album_min_tracks, 3);
        assert_eq!(c.meta_refresh_cooldown_days, 30);
        assert!(c.scan_after_album);
        // Star rating defaults
        assert!(c.star_tally_enabled);
        assert_eq!(c.star_half_play_percent, 55);
        assert_eq!(c.star_full_play_percent, 85);
        assert_eq!(c.star_min_samples, 3);
        // Proxy defaults
        assert!(c.keyword_filter_enabled);
        assert!(c.filter_suggested && c.filter_playlists && c.filter_live);
        assert!(!c.filter_albums && !c.filter_search);
        assert_eq!(c.skip_content_mode, SkipContentMode::LessThanHalf);
        assert!((c.skip_heavy_ratio - 0.6).abs() < f64::EPSILON);
    }

    #[test]
    fn meta_refresh_cooldown_days_parse() {
        let c = Config::from_map(&map(&[("metaRefreshCooldownDays", "0")]));
        assert_eq!(c.meta_refresh_cooldown_days, 0, "0 disables the cooldown");
        let c = Config::from_map(&map(&[("metaRefreshCooldownDays", "7")]));
        assert_eq!(c.meta_refresh_cooldown_days, 7);
        let c = Config::from_map(&map(&[("metaRefreshCooldownDays", "later")]));
        assert_eq!(c.meta_refresh_cooldown_days, 30, "invalid keeps the default");
    }

    #[test]
    fn min_hours_between_passes_parse() {
        let c = Config::from_map(&map(&[("minHoursBetweenPasses", "6")]));
        assert_eq!(c.min_hours_between_passes, 6);
        let c = Config::from_map(&map(&[("minHoursBetweenPasses", "0")]));
        assert_eq!(c.min_hours_between_passes, 0, "0 disables the gate");
        let c = Config::from_map(&map(&[("minHoursBetweenPasses", "later")]));
        assert_eq!(c.min_hours_between_passes, 12, "invalid keeps the default");
        let c = Config::from_map(&HashMap::new());
        assert_eq!(c.min_hours_between_passes, 12, "absent key uses the default");
    }

    #[test]
    fn backup_settings_parse() {
        let c = Config::from_map(&map(&[
            ("backupEnabled", "true"),
            ("backupPath", "/music/backups"),
            ("backupEveryDays", "3"),
            ("restoreFromZip", "/music/backups/nd-organizer-backup-x.zip"),
        ]));
        assert!(c.backup_enabled, "string true parses");
        assert_eq!(c.backup_path, "/music/backups");
        assert_eq!(c.backup_every_days, 3);
        assert_eq!(c.restore_from_zip, "/music/backups/nd-organizer-backup-x.zip");
        let c = Config::from_map(&map(&[("backupEveryDays", "soon")]));
        assert_eq!(c.backup_every_days, 7, "invalid keeps the default");
        let c = Config::from_map(&HashMap::new());
        assert!(!c.backup_enabled, "absent key defaults to off");
        assert_eq!(c.backup_path, "");
        assert_eq!(c.backup_every_days, 7, "absent key uses the default");
        assert_eq!(c.restore_from_zip, "", "absent key means no restore");
    }

    #[test]
    fn history_sync_settings_parse() {
        let c = Config::from_map(&map(&[
            ("historySyncEnabled", "true"),
            ("historySyncSources", "lastfm, librefm"),
            ("historySyncPush", "librefm"),
            ("historySyncMinutes", "30"),
            ("librefmUser", "me"),
            ("librefmSessionKey", "sk-abc123"),
        ]));
        assert!(c.history_sync_enabled);
        assert_eq!(c.history_sync_sources, "lastfm, librefm");
        assert_eq!(c.history_sync_push, "librefm");
        assert_eq!(c.history_sync_minutes, 30);
        assert_eq!(c.librefm_user, "me");
        assert_eq!(c.librefm_session_key, "sk-abc123");
        let d = Config::from_map(&HashMap::new());
        assert!(!d.history_sync_enabled, "opt-in");
        assert_eq!(d.history_sync_sources, "lastfm,librefm,listenbrainz");
        assert_eq!(d.history_sync_minutes, 60);
        assert_eq!(d.librefm_password, "");
    }

    #[test]
    fn skip_content_mode_parse_and_fractions() {
        assert_eq!(SkipContentMode::parse("none"), SkipContentMode::None);
        assert_eq!(SkipContentMode::parse("exclude"), SkipContentMode::Exclude);
        assert_eq!(SkipContentMode::parse("third"), SkipContentMode::Third);
        assert_eq!(SkipContentMode::parse("lessThanHalf"), SkipContentMode::LessThanHalf);
        assert_eq!(SkipContentMode::parse("half"), SkipContentMode::Half);
        assert_eq!(SkipContentMode::parse("garbage"), SkipContentMode::LessThanHalf);
        assert_eq!(SkipContentMode::None.fraction(), None);
        assert_eq!(SkipContentMode::Exclude.fraction(), Some(0.0));
        assert!((SkipContentMode::Third.fraction().unwrap() - 1.0 / 3.0).abs() < 1e-9);
        assert_eq!(SkipContentMode::LessThanHalf.fraction(), Some(0.4));
        assert_eq!(SkipContentMode::Half.fraction(), Some(0.5));
    }

    #[test]
    fn parses_explicit_values() {
        let c = Config::from_map(&map(&[
            ("mode", "apply"),
            ("libraryId", "2"),
            ("runOnStartup", "true"),
            ("folderSchema", "{albumArtist}/{album}"),
            ("incompleteAlbumMinTracks", "5"),
            ("acoustidMode", "lookup"),
            ("primarySource", "lidarr"),
            ("lidarrMode", "metadataOnly"),
            ("minConfidence", "0.8"),
            ("scanDebounceSeconds", "5"),
            ("nestBucketsUnderVarious", "false"),
            ("readNfo", "true"),
            ("writeNfo", "true"),
            ("artworkBack", "true"),
            ("artworkFront", "false"),
            ("lyricsSource", "lrclib"),
            ("lyricsFormat", "lrc"),
            ("starTallyEnabled", "false"),
            ("starHalfPlayPercent", "60"),
            ("starFullPlayPercent", "90"),
            ("starMinSamples", "5"),
            ("keywordFilterEnabled", "false"),
            ("filterSuggested", "false"),
            ("filterAlbums", "true"),
            ("filterSearch", "true"),
            ("skipContentMode", "half"),
            ("skipHeavyRatio", "0.75"),
        ]));
        assert_eq!(c.mode, Mode::Apply);
        assert_eq!(c.libraries, vec!["2".to_string()]);
        assert_eq!(c.libraries, vec!["2".to_string()]);
        assert!(c.run_on_startup);
        assert_eq!(c.folder_schema, "{albumArtist}/{album}");
        assert_eq!(c.incomplete_album_min_tracks, 5);
        assert_eq!(c.acoustid_mode, AcoustIdMode::Lookup);
        assert_eq!(c.primary_source, PrimarySource::Lidarr);
        assert_eq!(c.lidarr_mode, LidarrMode::MetadataOnly);
        assert!((c.min_confidence - 0.8).abs() < f64::EPSILON);
        assert_eq!(c.scan_debounce_seconds, 5);
        assert!(!c.nest_buckets_under_various);
        assert!(c.read_nfo && c.write_nfo);
        assert!(c.artwork_back && !c.artwork_front);
        assert!(c.lyrics_source == "lrclib");
        assert_eq!(c.lyrics_format, "lrc");
        assert!(!c.star_tally_enabled);
        assert_eq!(c.star_half_play_percent, 60);
        assert_eq!(c.star_full_play_percent, 90);
        assert_eq!(c.star_min_samples, 5);
        assert!(!c.keyword_filter_enabled);
        assert!(!c.filter_suggested);
        assert!(c.filter_albums && c.filter_search);
        assert!(c.filter_playlists && c.filter_live); // untouched = default true
        assert_eq!(c.skip_content_mode, SkipContentMode::Half);
        assert!((c.skip_heavy_ratio - 0.75).abs() < f64::EPSILON);
        assert!(!c.cleanup_no_audio_folders); // opt-in
    }

    #[test]
    fn parses_cleanup_no_audio_folders() {
        let c = Config::from_map(&map(&[("cleanupNoAudioFolders", "true")]));
        assert!(c.cleanup_no_audio_folders);
        let d = Config::from_map(&HashMap::new());
        assert!(!d.cleanup_no_audio_folders);
    }

    #[test]
    fn multi_library_parsing() {
        assert_eq!(parse_string_list("[\"/music\",\"/compilations\"]"), vec!["/music", "/compilations"]);
        assert_eq!(parse_string_list("/music, /compilations"), vec!["/music", "/compilations"]);
        assert_eq!(parse_string_list("Music"), vec!["Music"]);
        assert_eq!(parse_string_list(""), Vec::<String>::new());

        // `libraries` wins over `libraryId`.
        let c = Config::from_map(&map(&[("libraries", "/music,/compilations"), ("libraryId", "/other")]));
        assert_eq!(c.libraries, vec!["/music", "/compilations"]);

        // Single `libraryId` fallback.
        let c = Config::from_map(&map(&[("libraryId", "/music")]));
        assert_eq!(c.libraries, vec!["/music"]);
    }

    #[test]
    fn parses_extra_user_options() {
        let c = Config::from_map(&map(&[
            ("pruneEmptyDirs", "false"),
            ("skipHiddenFiles", "false"),
            ("illegalCharReplacement", "-"),
            ("maxNameLength", "120"),
            ("lidarrForceSearchIncomplete", "true"),
            ("preserveRecordingType", "false"),
            ("singlesUnderArtist", "false"),
            ("singlesEnabled", "false"),
            ("backupBeforeWrite", "false"),
            ("useLidarrNamingSchema", "true"),
            ("excludePaths", "[\"inbox\", \"Downloads/*\"]"),
        ]));
        assert!(!c.prune_empty_dirs);
        assert!(!c.skip_hidden_files);
        assert_eq!(c.illegal_char_replacement, "-");
        assert_eq!(c.max_name_length, 120);
        assert!(c.lidarr_force_search_incomplete);
        assert!(!c.preserve_recording_type);
        assert!(!c.singles_under_artist);
        assert!(!c.singles_enabled);
        assert!(!c.backup_before_write);
        assert!(c.use_lidarr_naming_schema);
        assert_eq!(c.exclude_paths, vec!["inbox", "Downloads/*"]);
    }

    #[test]
    fn parses_comma_string_list() {
        assert_eq!(parse_string_list("a, b , c"), vec!["a", "b", "c"]);
        assert_eq!(parse_string_list("[\"x\",\"y\"]"), vec!["x", "y"]);
        assert_eq!(parse_string_list(""), Vec::<String>::new());
    }

    #[test]
    fn parses_filler_and_playback_stats() {
        let c = Config::from_map(&map(&[
            ("fillerKeywords", "intro,outro,cold open"),
            ("playbackStatsEnabled", "true"),
            ("statsPollMinutes", "10"),
            ("skipThresholdPercent", "25"),
            ("topPicksCount", "80"),
        ]));
        assert_eq!(c.filler_keywords, "intro,outro,cold open");
        assert!(c.playback_stats_enabled);
        assert_eq!(c.stats_poll_minutes, 10);
        assert_eq!(c.skip_threshold_percent, 25);
        assert_eq!(c.top_picks_count, 80);
        // Defaults are opt-in (off).
        let d = Config::from_map(&HashMap::new());
        assert!(!d.playback_stats_enabled); // defaults to false (opt-in)
        assert_eq!(d.skip_threshold_percent, 30);
    }

    #[test]
    fn parses_persistence_mysql_fields() {
        let c = Config::from_map(&map(&[
            ("persistenceBackend", "mysql"),
            ("persistenceUrl", "http://nd-organizer-mysql:8098"),
            ("mysqlHost", "db.example.com"),
            ("mysqlPort", "3307"),
            ("mysqlName", "navidrome_plugins"),
            ("mysqlUser", "plugin"),
            ("mysqlPassword", "s3cret"),
        ]));
        assert_eq!(c.persistence_backend, "mysql");
        assert_eq!(c.persistence_url, "http://nd-organizer-mysql:8098");
        assert_eq!(c.mysql_host, "db.example.com");
        assert_eq!(c.mysql_port, 3307);
        assert_eq!(c.mysql_name, "navidrome_plugins");
        assert_eq!(c.mysql_user, "plugin");
        assert_eq!(c.mysql_password, "s3cret");
        // Default backend is the Navidrome host KVStore.
        let d = Config::from_map(&HashMap::new());
        assert_eq!(d.persistence_backend, "host");
        assert_eq!(d.rollback_retention_days, 30);
    }

    #[test]
    fn every_manifest_setting_is_loaded() {
        // A key in the UI schema but not in CONFIG_KEYS is never fetched from
        // the host config service - the toggle silently does nothing.
        let m: serde_json::Value = serde_json::from_str(include_str!("../manifest.json")).unwrap();
        for key in m["config"]["schema"]["properties"].as_object().unwrap().keys() {
            assert!(
                CONFIG_KEYS.contains(&key.as_str()),
                "manifest setting `{key}` missing from CONFIG_KEYS - the UI toggle would do nothing"
            );
        }
    }

    #[test]
    fn holiday_mix_config_defaults_and_parsing() {
        let d = Config::default();
        assert_eq!(d.holiday_mix_mode, "off");
        assert!((d.holiday_mix_ratio - 0.2).abs() < 1e-9);
        assert_eq!(d.holiday_season_start, "11-25");
        assert_eq!(d.holiday_season_end, "12-31");

        let c = Config::from_map(&map(&[
            ("holidayMixMode", "seasonal"),
            ("holidayMixRatio", "0.9"),
            ("holidaySeasonStart", "12-01"),
            ("holidaySeasonEnd", "01-06"),
        ]));
        assert_eq!(c.holiday_mix_mode, "seasonal");
        assert!((c.holiday_mix_ratio - 0.5).abs() < 1e-9);
        assert_eq!(c.holiday_season_start, "12-01");
        assert_eq!(c.holiday_season_end, "01-06");
    }
}

