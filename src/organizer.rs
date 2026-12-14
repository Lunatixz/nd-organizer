// Album discovery, classification and rename-plan construction.
//
// All functions operate on a `root` path so unit tests can run against temp
// directories on the host. In the plugin the root is the library mount point
// (e.g. `/libraries/1`).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::config::Config;
use crate::nfo::{self, NfoAlbum, NfoArtist};
use crate::tags::{read_tags, Recording, TrackTags};
use crate::template::{
    render_file_name, render_folder_path, sanitize_with, SanitizeOptions, TemplateFields,
};

pub const AUDIO_EXTS: &[&str] = &[
    "mp3", "flac", "m4a", "aac", "ogg", "oga", "opus", "wav", "wv", "aiff", "aif", "ape", "mpc",
];
const SIDECAR_EXTS: &[&str] = &["lrc", "jpg", "jpeg", "png", "nfo", "cue", "sfv", "log"];

/// Album-level files that always move with the folder (not tied to a track stem).
const DIR_SIDECARS: &[&str] = &[
    "album.nfo",
    "artist.nfo",
    "cover.jpg",
    "cover.png",
    "cover.jpeg",
    "folder.jpg",
    "folder.png",
    "front.jpg",
    "front.png",
    "back.jpg",
    "back.png",
    "cd.jpg",
    "cd.png",
    "cdart.png",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Bucket {
    Soundtrack,
    Various,
    Singles,
    #[default]
    Normal,
}

#[derive(Debug, Clone)]
pub struct TrackEntry {
    pub name: String,
    pub tags: Option<TrackTags>,
}

/// An album is a directory that contains at least one audio file.
#[derive(Debug, Clone)]
pub struct AlbumDir {
    /// Path relative to the library root ("" for root-level files).
    pub dir: String,
    pub tracks: Vec<TrackEntry>,
}

/// Aggregate album-level fields used by the classifier and templates.
#[derive(Debug, Clone)]
pub struct AlbumInfo {
    pub album: String,
    pub album_artist: String,
    pub year: Option<u32>,
    pub genre: String,
    pub track_count: usize,
    pub distinct_artists: Vec<String>,
    /// Uniform recording source (Live/Bootleg) or Mixed when tracks disagree.
    pub recording: Recording,
    /// MusicBrainz release type ("Soundtrack"/"Compilation"/"Single") when
    /// classifyFromMB found one; empty otherwise.
    pub release_type: String,
    pub description: String,
    /// True when any track has the Picard compilation flag (TCMP/cpil/COMPILATION=1).
    pub compilation: bool,
    /// MusicBrainz release type read from embedded tags (RELEASETYPE / TXXX:MusicBrainz Album Type).
    pub release_type_from_tag: String,
    /// MusicBrainz release disambiguation comment (e.g. "deluxe edition").
    pub disambiguation: String,
}

#[derive(Debug, Clone)]
pub struct FileMove {
    /// Root-relative source path.
    pub from: String,
    /// Root-relative target path.
    pub to: String,
    /// Sidecar file names (within the album dir) to move alongside.
    pub sidecars: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct AlbumPlan {
    pub bucket: Bucket,
    pub current_dir: String,
    pub target_dir: String,
    pub moves: Vec<FileMove>,
    /// Album-level files (album.nfo, cover.jpg, ...) to move with the folder.
    pub dir_sidecars: Vec<String>,
    pub keeps: usize,
    /// (path, reason) entries skipped because a target already exists or the
    /// target is unbuildable.
    pub skipped: Vec<(String, String)>,
}

/// Walk the library root and return every directory containing audio files.
/// `skip_hidden` controls whether dot-directories are skipped.
#[cfg(test)]
pub fn discover_albums(root: &Path) -> Vec<AlbumDir> {
    discover_albums_skip(root, true, &[], 0, 0)
}

/// Like `discover_albums`, honoring the user's hidden-files preference and
/// exclusion patterns. `limit` bounds how many albums are collected (0 =
/// unlimited); `max_entries` bounds total directory entries examined before the
/// walk stops (0 = unlimited), keeping passes fast on huge libraries. Tag
/// reading is deliberately NOT done here: it is deferred to per-album planning.
pub fn discover_albums_skip(
    root: &Path,
    skip_hidden: bool,
    excludes: &[String],
    limit: usize,
    max_entries: usize,
) -> Vec<AlbumDir> {
    let mut albums = Vec::new();
    let mut scanned = 0usize;
    let mut stack = vec![(root.to_path_buf(), String::new())];
    while let Some((dir, rel)) = stack.pop() {
        if (limit > 0 && albums.len() >= limit) || (max_entries > 0 && scanned >= max_entries) {
            break;
        }
        if is_excluded(&rel, excludes) {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut subdirs = Vec::new();
        let mut tracks: Vec<TrackEntry> = Vec::new();
        for entry in entries.flatten() {
            scanned += 1;
            let name = entry.file_name().to_string_lossy().to_string();
            if skip_hidden && name.starts_with('.') {
                continue;
            }
            // Audio files are recognized by extension (no stat needed).
            if is_audio(&name) {
                tracks.push(TrackEntry { name, tags: None });
                continue;
            }
            let Ok(ft) = entry.file_type() else { continue };
            if ft.is_dir() {
                subdirs.push(entry.path());
            }
        }
        if !tracks.is_empty() {
            albums.push(AlbumDir {
                dir: rel.clone(),
                tracks,
            });
        }
        for sub in subdirs {
            let sub_rel = if rel.is_empty() {
                sub.file_name().unwrap().to_string_lossy().to_string()
            } else {
                format!("{}/{}", rel, sub.file_name().unwrap().to_string_lossy())
            };
            stack.push((sub, sub_rel));
        }
    }
    albums.sort_by(|a, b| a.dir.cmp(&b.dir));
    albums
}

/// True when a relative directory path is covered by an exclusion pattern.
/// A pattern is either a directory prefix ("inbox", "Downloads") or a glob of
/// the form "prefix/*"; both exclude the dir and everything beneath it.
pub fn is_excluded(rel: &str, excludes: &[String]) -> bool {
    excludes.iter().any(|p| {
        let p = p.trim_end_matches('/');
        if let Some(prefix) = p.strip_suffix("/*") {
            rel == prefix || rel.starts_with(&format!("{prefix}/"))
        } else {
            rel == p || rel.starts_with(&format!("{p}/"))
        }
    })
}

fn sanitize_opts(cfg: &Config) -> SanitizeOptions {
    SanitizeOptions {
        illegal_char_replacement: cfg.illegal_char_replacement.chars().next(),
        max_name_length: cfg.max_name_length.max(1),
    }
}

pub fn is_audio(name: &str) -> bool {
    name.rsplit_once('.')
        .map(|(_, ext)| AUDIO_EXTS.contains(&ext.to_ascii_lowercase().as_str()))
        .unwrap_or(false)
}

/// True when `s` contains a parenthesised year group like " (1994)".
fn has_year_group(s: &str) -> bool {
    let b = s.as_bytes();
    (0..b.len().saturating_sub(6)).any(|i| {
        b[i] == b' '
            && b[i + 1] == b'('
            && (b[i + 2] == b'1' || b[i + 2] == b'2')
            && b[i + 3..i + 6].iter().all(|c| c.is_ascii_digit())
            && b[i + 6] == b')'
    })
}

/// Strip artifacts the Lidarr file/folder formats embed when one of our own
/// rendered names ("Olivia Rodrigo Singles (1994) 03 - Good 4 U") is later
/// re-parsed as an artist: a leading track marker ("02. Tina Turner") and —
/// only when the string carries a " (YYYY)" year group — trailing track
/// numbers ("03") and the year groups themselves. The year gate keeps real
/// names ("Sum 41", "Maroon 5", "The 1975", "blink-182") untouched.
pub(crate) fn strip_render_artifacts(s: &str) -> String {
    let orig = s.trim();
    if orig.is_empty() {
        return String::new();
    }
    let mut out = orig.to_string();
    // Leading track marker: digits followed by '.' or '_' ("02. Tina").
    // Space-separated ("2 Chainz", "3 Doors Down") and glued ("2Pac") forms
    // are real artist names and stay.
    let lead = out.chars().take_while(|c| c.is_ascii_digit()).count();
    if (1..=3).contains(&lead) {
        let rest = &out[lead..];
        if let Some(tail) = rest.strip_prefix(['.', '_']) {
            let candidate = tail.trim_start();
            if !candidate.is_empty() && !candidate.starts_with(|c: char| c.is_ascii_digit()) {
                out = candidate.to_string();
            }
        }
    }
    if !has_year_group(&out) {
        return out;
    }
    loop {
        let before = out.clone();
        // Trailing " (YYYY)" year group.
        if out.ends_with(')') {
            if let Some(idx) = out.rfind(" (") {
                let inner = &out[idx + 2..out.len() - 1];
                if inner.len() == 4 && inner.bytes().all(|c| c.is_ascii_digit()) {
                    out.truncate(idx);
                    out = out.trim_end().to_string();
                }
            }
        }
        // Trailing track number " 03" (space-separated so the digits can't
        // belong to the artist's own name).
        let t = out.trim_end();
        let digits = t.chars().rev().take_while(|c| c.is_ascii_digit()).count();
        if (1..=3).contains(&digits) {
            let cut = &t[..t.len() - digits];
            if cut.ends_with(' ') {
                out = cut.trim_end().to_string();
            }
        }
        if out == before {
            break;
        }
    }
    out
}

/// Repair an artist candidate polluted by a re-parsed render: strips the
/// Lidarr-format artifacts (year groups / trailing track numbers / leading
/// track markers) and any trailing " {album}" or folder-segment suffix the
/// render embedded — "Olivia Rodrigo Singles (1994) 03" with album "Singles"
/// (or folder ".../Singles") becomes "Olivia Rodrigo". Never empties the
/// string, never strips a candidate that equals the album/hint outright, and
/// leaves placeholder/VA markers alone.
pub(crate) fn repair_artist(s: &str, album: &str, folder_hint: &str) -> String {
    let mut out = strip_render_artifacts(s);
    if out.is_empty() || is_placeholder_album_artist(&out) {
        return out;
    }
    let mut suffixes: Vec<String> = Vec::new();
    for c in [album, folder_hint] {
        let c = c.trim();
        if c.is_empty() {
            continue;
        }
        suffixes.push(c.to_string());
        let stripped = strip_render_artifacts(c);
        if stripped != c && !stripped.is_empty() {
            suffixes.push(stripped);
        }
    }
    for _ in 0..4 {
        let before = out.clone();
        for suf in &suffixes {
            // Needle includes the separating space; the remainder must keep
            // at least one character ("Singles" never eats "Singles").
            if out.len() > suf.len() + 1
                && out
                    .to_ascii_lowercase()
                    .ends_with(&format!(" {}", suf.to_ascii_lowercase()))
            {
                out = out[..out.len() - suf.len() - 1].trim_end().to_string();
                break;
            }
        }
        let cleaned = strip_render_artifacts(&out);
        if cleaned != out {
            out = cleaned;
        }
        if out == before || is_placeholder_album_artist(&out) {
            break;
        }
    }
    if out.is_empty() {
        strip_render_artifacts(s)
    } else {
        out
    }
}

/// Best-effort tags derived from a file's filename when embedded tags are
/// missing/empty. Handles "01 - Artist - Title.flac", "01 - Title.flac",
/// "Artist - Title.flac" and plain "Title.flac".
pub fn tags_from_filename(rel: &str) -> crate::tags::TrackTags {
    use crate::tags::{Recording, TrackTags};
    let name = rel.rsplit('/').next().unwrap_or(rel);
    let stem = name
        .rsplit_once('.')
        .map(|(s, _)| s.trim())
        .unwrap_or_else(|| name.trim())
        .trim();
    let parts: Vec<&str> = stem.split(" - ").map(|p| p.trim()).filter(|p| !p.is_empty()).collect();
    let num = |s: &str| s.trim_start_matches('0').parse::<u32>().ok();
    // Folder segment: a rendered artist ("... Singles (1994) 03") can be
    // stripped against it during repair (file sitting in .../Singles/).
    let hint = rel
        .rsplit_once('/')
        .map(|(d, _)| d.rsplit('/').next().unwrap_or(d))
        .unwrap_or("");
    let mut t = TrackTags { recording: Recording::Studio, ..Default::default() };
    match parts.len() {
        3 => {
            t.track = num(parts[0]);
            t.artist = repair_artist(parts[1], "", hint);
            t.title = parts[2].to_string();
        }
        2 => {
            if parts[0].chars().all(|c| c.is_ascii_digit()) {
                t.track = num(parts[0]);
                t.title = parts[1].to_string();
            } else {
                t.artist = repair_artist(parts[0], "", hint);
                t.title = parts[1].to_string();
            }
        }
        _ => t.title = stem.to_string(),
    }
    if t.title.trim().is_empty() {
        t.title = stem.to_string();
    }
    t
}

fn is_sidecar(name: &str) -> bool {
    name.rsplit_once('.')
        .map(|(_, ext)| SIDECAR_EXTS.contains(&ext.to_ascii_lowercase().as_str()))
        .unwrap_or(false)
}

/// Sidecar files (nfo/lrc/txt/...) in the same directory as `from` that share
/// its file stem - moved alongside the file they belong to.
pub(crate) fn collect_sidecars(root: &Path, from: &str) -> Vec<String> {
    let mut sidecars = Vec::new();
    if let Some(dir) = root.join(from).parent() {
        if let Ok(entries) = std::fs::read_dir(dir) {
            let stem = from
                .rsplit('/')
                .next()
                .unwrap_or(from)
                .rsplit_once('.')
                .map(|(s, _)| s)
                .unwrap_or(from);
            for e in entries.flatten() {
                let n = e.file_name().to_string_lossy().to_string();
                if is_sidecar(&n) && n.starts_with(stem) {
                    sidecars.push(n);
                }
            }
        }
    }
    sidecars
}

/// Aggregate album-level fields from embedded tags only (no fallbacks).
fn album_info_raw(album: &AlbumDir) -> AlbumInfo {
    let mut title = String::new();
    let mut artist = String::new();
    let mut year = None;
    let mut genre = String::new();
    let mut distinct_artists: Vec<String> = Vec::new();
    let mut recordings: Vec<Recording> = Vec::new();
    let mut compilation = false;
    let mut release_type_from_tag = String::new();
    for t in &album.tracks {
        if let Some(tags) = &t.tags {
            if title.is_empty() {
                title = tags.album.clone();
            }
            if artist.is_empty() {
                artist = tags.album_artist.clone();
            }
            if year.is_none() {
                year = tags.year;
            }
            if genre.is_empty() {
                genre = tags.genre.clone();
            }
            let ta = tags.artist.trim();
            if !ta.is_empty() && !distinct_artists.iter().any(|a| a.eq_ignore_ascii_case(ta)) {
                distinct_artists.push(ta.to_string());
            }
            if !recordings.contains(&tags.recording) {
                recordings.push(tags.recording);
            }
            if tags.compilation {
                compilation = true;
            }
            if release_type_from_tag.is_empty() && !tags.mb_release_type.is_empty() {
                release_type_from_tag = tags.mb_release_type.clone();
            }
        }
    }
    let recording = match recordings.len() {
        0 => Recording::Studio,
        1 => recordings[0],
        _ => Recording::Mixed,
    };
    AlbumInfo {
        album: title,
        album_artist: artist,
        year,
        genre,
        track_count: album.tracks.len(),
        distinct_artists,
        recording,
        release_type: String::new(),
        description: String::new(),
        compilation,
        release_type_from_tag,
        disambiguation: String::new(),
    }
}

/// Apply the weakest fallbacks (folder/file names) only for still-empty fields.
fn apply_folder_fallbacks(info: &mut AlbumInfo, album: &AlbumDir) {
    if info.album.is_empty() {
        info.album = folder_name(&album.dir).to_string();
    }
    if info.album_artist.is_empty() && info.distinct_artists.len() == 1 {
        info.album_artist = info.distinct_artists[0].clone();
    }
}

/// Aggregate album-level fields from its tracks.
#[cfg(test)]
pub fn album_info(album: &AlbumDir) -> AlbumInfo {
    let mut info = album_info_raw(album);
    apply_folder_fallbacks(&mut info, album);
    info
}

impl AlbumInfo {
    /// Fill empty fields from an album.nfo. Tags take priority; NFO only fills
    /// gaps (including values APIs can't provide, like styles/moods).
    pub fn merge_album_nfo(&mut self, nfo: &NfoAlbum) {
        if self.album.is_empty() {
            self.album = nfo.title.clone();
        }
        if self.album_artist.is_empty() {
            self.album_artist = nfo.album_artists.first().cloned().unwrap_or_default();
        }
        if self.year.is_none() {
            self.year = nfo.effective_year();
        }
        if self.genre.is_empty() {
            self.genre = first_of(&nfo.genres, &nfo.styles, &nfo.moods);
        }
        if self.description.is_empty() {
            self.description = nfo.description.clone();
        }
    }

    /// Fill empty fields from an artist.nfo.
    pub fn merge_artist_nfo(&mut self, artist: &NfoArtist) {
        if self.album_artist.is_empty() {
            self.album_artist = artist.name.clone();
        }
        if self.genre.is_empty() {
            self.genre = first_of(&artist.genres, &artist.styles, &artist.moods);
        }
    }
}

fn first_of(a: &[String], b: &[String], c: &[String]) -> String {
    a.first()
        .or_else(|| b.first())
        .or_else(|| c.first())
        .cloned()
        .unwrap_or_default()
}

/// Build an AlbumInfo merging embedded tags with NFO sidecars (when enabled).
/// Priority: embedded tags > NFO > folder/file names.
pub fn album_info_with_nfo(album: &AlbumDir, cfg: &Config, root: &Path) -> AlbumInfo {
    let mut info = album_info_raw(album);
    if cfg.read_nfo {
        let dir = root.join(&album.dir);
        if let Some(nfo) = nfo::read_album_nfo(&dir) {
            info.merge_album_nfo(&nfo);
        }
        if let Some(artist) = nfo::read_artist_nfo(&dir) {
            info.merge_artist_nfo(&artist);
        }
    }
    apply_folder_fallbacks(&mut info, album);
    info
}

fn folder_name(rel: &str) -> String {
    rel.rsplit('/').next().unwrap_or(rel).to_string()
}

/// The Various-Artists markers classify() recognizes (lowercase compare).
pub fn is_various_marker(s: &str) -> bool {
    let aa = crate::tags::trim_tag_wrappers(s).to_ascii_lowercase();
    aa == "various"
        || aa == "various artists"
        || aa == "va"
        || aa == "v/a"
        || aa == "diverse"
        || aa == "multiple artists"
        || aa.starts_with("various ")
        || aa == "verschiedene interpreten"
        || aa == "divers artistes"
        || aa == "artisti vari"
        || aa == "varios artistas"
}

/// Album artist values that may be replaced when force-fingerprinting
/// resolves the album's real artist: missing/unknown tags and VA markers.
/// A real album artist is never a placeholder.
pub fn is_placeholder_album_artist(s: &str) -> bool {
    crate::tags::is_unknown_artist(s) || is_various_marker(s)
}

/// Recover an album name for a file whose album tag is a placeholder.
/// Order: album_artist when it carries the compilation name (live inbox
/// corpus: artist==album_artist=="Silver Bells" with album="[Unknown Album]"),
/// else the folder segment minus known bucket names. None when nothing
/// sensible survives — callers keep the placeholder for the fingerprint path.
pub fn resolve_placeholder_album(t: &crate::tags::TrackTags, folder: &str) -> Option<String> {
    let aa = t.album_artist.trim();
    if !aa.is_empty()
        && !crate::tags::is_unknown_artist(aa)
        && !is_various_marker(aa)
        && (t.artist.trim().eq_ignore_ascii_case(aa)
            || crate::tags::is_unknown_artist(&t.artist))
    {
        return Some(aa.to_string());
    }
    let seg = folder.rsplit('/').next().unwrap_or("").trim();
    // "(2003)" → "2003"; a real "Name (Year)" folder keeps its parens.
    let seg = if seg.starts_with('(') && seg.ends_with(')') && seg.len() > 2 {
        seg[1..seg.len() - 1].trim()
    } else {
        seg
    };
    if seg.is_empty() {
        return None;
    }
    let low = seg.to_ascii_lowercase();
    if matches!(
        low.as_str(),
        "singles"
            | "single"
            | "inbox"
            | "unsorted"
            | "music"
            | "unknown artist"
            | "various artists"
            | "cd1"
            | "cd2"
            | "extras"
            | "misc"
    ) {
        return None;
    }
    Some(seg.to_string())
}

// ---- Music category classification (ND_HOLIDAY / ND_CLASSICAL) -------------
// Genre tokens are authoritative; title/album keywords cover the untagged
// inbox corpus (the Various Artists/Singles holiday collection has almost no
// genre tags). Substring match on lowercased text — except "santa", which
// needs word boundaries or every Santana track becomes "holiday".

const HOLIDAY_GENRES: &[&str] = &[
    "christmas",
    "xmas",
    "holiday",
    "festive",
    "yuletide",
    "hanukkah",
    "hannukah",
    "kwanzaa",
    "navidad",
];

/// Title/album phrases for untagged holiday music. Curated: bare "holiday"
/// excluded (Green Day/Madonna), "noel" excluded (Noel Gallagher) — the
/// specific phrases below carry the meaning safely.
const HOLIDAY_TEXT: &[&str] = &[
    "christmas",
    "xmas",
    "silent night",
    "holy night",
    "jingle",
    "sleigh",
    "rudolph",
    "frosty",
    "mistletoe",
    "winter wonderland",
    "feliz navidad",
    "auld lang syne",
    "deck the halls",
    "drummer boy",
    "o come",
    "adeste fideles",
    "let it snow",
    "white christmas",
    "silver bells",
    "rockin around",
    "happy xmas",
    "happy holiday",
    "baby it's cold",
    "here comes santa",
    "santa claus",
    "krampus",
    "yuletide",
    "kwanzaa",
    "hanukkah",
    "hannukah",
    "first noel",
    "go tell it",
    "wonderful christmas time",
    "santa baby",
];

/// Whole-word "santa" (Santana must not match).
fn has_word(text: &str, word: &str) -> bool {
    let mut from = 0;
    while let Some(pos) = text[from..].find(word) {
        let start = from + pos;
        let end = start + word.len();
        let before_ok = start == 0
            || !text[..start]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_alphanumeric());
        let after_ok =
            end == text.len() || !text[end..].chars().next().is_some_and(|c| c.is_alphanumeric());
        if before_ok && after_ok {
            return true;
        }
        from = start + 1;
    }
    false
}

/// Holiday music? Genre tokens first, then title/album keywords, then the
/// word-bounded "santa".
pub fn is_holiday(t: &crate::tags::TrackTags) -> bool {
    let g = t.genre.to_ascii_lowercase();
    if HOLIDAY_GENRES.iter().any(|k| g.contains(k)) {
        return true;
    }
    let text = format!(
        "{} {} {}",
        t.title.to_ascii_lowercase(),
        t.album.to_ascii_lowercase(),
        t.album_artist.to_ascii_lowercase()
    );
    HOLIDAY_TEXT.iter().any(|k| text.contains(k)) || has_word(&text, "santa")
}

const CLASSICAL_GENRES: &[&str] = &[
    "classical",
    "baroque",
    "opera",
    "orchestral",
    "symphonic",
    "chamber",
];

/// Classical music? Genre-only on purpose: title patterns ("Prelude",
/// "Requiem", "Sonata") collide with rock repertoire — genre is the safe
/// carrier (≈1,888 genre-tagged classical tracks in the live audit).
pub fn is_classical(t: &crate::tags::TrackTags) -> bool {
    let g = t.genre.to_ascii_lowercase();
    CLASSICAL_GENRES.iter().any(|k| g.contains(k))
}

/// The force-refingerprint gate (used by verify recompute and the verify
/// result writer): keep a track in the verify list despite the mbid /
/// `_acoustid_checked` exemptions while its artist is a placeholder and no
/// mbid identifies it — re-fingerprint until MusicBrainz answers. Unparseable
/// entries count as placeholder. The global `forceFingerprint` defeats the
/// exemptions separately at each gate.
pub fn force_unknown_artist(cfg: &crate::config::Config, t: Option<&crate::tags::TrackTags>) -> bool {
    if !cfg.force_refingerprint_unknown_artist {
        return false;
    }
    let Some(t) = t else {
        return true;
    };
    let placeholder = is_placeholder_album_artist(&t.artist)
        || is_placeholder_album_artist(&t.album_artist);
    let mbid_seen = !t.mbid_recording.trim().is_empty()
        || !t.mbid_album.trim().is_empty()
        || !t.mbid_artist.trim().is_empty();
    placeholder && !mbid_seen
}

/// Force-fingerprint fixup: when the album artist is a placeholder (missing,
/// Unknown..., or a VA marker) but every track resolves to one and the same
/// real artist, return that artist so the folder/file names can be corrected.
/// Mixed artists keep the Various Artists folder; a real album artist is kept.
pub fn collapse_album_artist(album_artist: &str, track_artists: &[String]) -> Option<String> {
    if !is_placeholder_album_artist(album_artist) {
        return None;
    }
    let mut it = track_artists.iter().map(|a| a.trim());
    let first = it.next()?;
    if first.is_empty() || crate::tags::is_unknown_artist(first) || is_various_marker(first) {
        return None;
    }
    if it.all(|a| {
        !a.is_empty() && !crate::tags::is_unknown_artist(a) && !is_various_marker(a)
            && a.eq_ignore_ascii_case(first)
    }) {
        Some(first.to_string())
    } else {
        None
    }
}

/// Classify an album into a bucket. Local-tag heuristics only; MusicBrainz /
/// Lidarr release-type signals slot in ahead of this in Phase 2.
pub fn classify(info: &AlbumInfo, cfg: &Config) -> Bucket {
    // 1. Below the album track threshold -> singles. A folder with fewer files
    //    than incompleteAlbumMinTracks is never an album (complete soundtracks
    //    included); singlesEnabled off keeps such groups as normal albums.
    if cfg.singles_enabled && info.track_count < cfg.incomplete_album_min_tracks {
        return Bucket::Singles;
    }
    // 2. MusicBrainz release type from embedded tags (RELEASETYPE / TXXX:MusicBrainz Album Type).
    //    Picard writes this for compilations, soundtracks, singles, etc.
    match info.release_type_from_tag.to_ascii_lowercase().as_str() {
        "single" | "ep" | "mixtape" if cfg.singles_enabled => return Bucket::Singles,
        "soundtrack" | "score" => return Bucket::Soundtrack,
        _ => {}
    }
    // 3. MusicBrainz API release type (when classifyFromMB is on).
    if cfg.classify_from_mb {
        match info.release_type.to_ascii_lowercase().as_str() {
            "single" | "ep" | "mixtape" if cfg.singles_enabled => return Bucket::Singles,
            "soundtrack" | "score" => return Bucket::Soundtrack,
            _ => {}
        }
    }
    // 4. Genre/album name → soundtrack heuristic.
    let genre = info.genre.to_ascii_lowercase();
    let album = info.album.to_ascii_lowercase();
    // ponytail: "ost" must match a whole genre token — plain contains() hits
    // "Post-Rock"/"Post-Punk"/"Post-Grunge" and files whole albums as soundtracks.
    let genre_is_ost = genre
        .split([';', ',', '/', '|'])
        .any(|g| g.trim() == "ost");
    let is_soundtrack = genre.contains("soundtrack")
        || genre_is_ost
        || album.contains("soundtrack")
        || album.contains("original soundtrack")
        || album.contains("(ost)")
        || album.contains("- ost ")
        || album.contains("original motion picture")
        || album.contains("music from")
        || album.contains("music inspired by");
    if is_soundtrack {
        return Bucket::Soundtrack;
    }

    // 5. Various artists only for genuine multi-artist albums: a VA marker, or
    //    no album artist at all with several distinct track artists.
    //    Comps/greatest-hits/live with a real album artist stay with that
    //    artist (they get classified Normal below).
    let aa = info.album_artist.trim();
    if is_various_marker(aa) || (aa.is_empty() && info.distinct_artists.len() > 1) {
        return Bucket::Various;
    }

    // 6. No artist → singles (incomplete metadata).
    if aa.is_empty() {
        return Bucket::Singles;
    }

    // 7. Default → Normal (has artist, has album, not VA/soundtrack).
    Bucket::Normal
}

fn album_fields(info: &AlbumInfo, first_title: &str) -> TemplateFields {
    let title = if info.album.is_empty() {
        first_title.to_string()
    } else {
        info.album.clone()
    };
    TemplateFields {
        track: None,
        disc: None,
        title,
        artist: info.album_artist.clone(),
        album_artist: info.album_artist.clone(),
        album: info.album.clone(),
        year: info.year,
        disambiguation: info.disambiguation.clone(),
        genre: info.genre.clone(),
        recording: if matches!(info.recording, Recording::Mixed) {
            String::new()
        } else {
            info.recording.as_str().to_string()
        },
        mbid: String::new(),
    }
}

/// The artist a singles folder files under: the first real candidate (album
/// artist, then track artists), else "Unknown Artist". Markers, unknown
/// placeholders and empty strings never qualify — singles are never filed
/// under Various Artists.
pub(crate) fn singles_artist(candidates: &[&str]) -> String {
    candidates
        .iter()
        .map(|s| s.trim())
        .find(|s| !is_placeholder_album_artist(s))
        .unwrap_or("Unknown Artist")
        .to_string()
}

/// Compute the target album directory (root-relative) for a bucket.
///
/// Layout:
///   Soundtracks -> Various Artists/Sound Tracks/{album} ({year})
///   Various     -> Various Artists/{album} ({year})
///   Singles     -> {artist}/{singlesFolder}/{title}  (artist resolved via
///                  `singles_artist`; when `singlesUnderArtist` is off:
///                  Various Artists/Singles/{artist} - {title})
///   Normal      -> {folderSchema}
///
/// Live/bootleg albums get a " (Live)"/" (Bootleg)" suffix so they never
/// collide with the studio release.
pub fn target_album_dir(
    bucket: Bucket,
    info: &AlbumInfo,
    cfg: &Config,
    first_title: &str,
) -> String {
    let mut fields = album_fields(info, first_title);
    let opts = sanitize_opts(cfg);
    let rendered = match bucket {
        Bucket::Soundtrack => {
            let sub = render_folder_path(
                &format!("{}/{{album}} ({{year}})", cfg.soundtrack_folder),
                &fields,
                &opts,
            );
            if cfg.nest_buckets_under_various {
                format!("{}/{}", cfg.various_folder, sub)
            } else {
                sub
            }
        }
        Bucket::Singles => {
            // Singles are never filed under Various Artists: resolve the real
            // album artist, else a track artist, else "Unknown Artist".
            // Flat folder — album/track info lives in the filename and tags,
            // never as a per-track subfolder (matches plan_singles path).
            let mut cands = vec![info.album_artist.as_str()];
            cands.extend(info.distinct_artists.iter().map(String::as_str));
            fields.album_artist = singles_artist(&cands);
            if cfg.singles_under_artist {
                render_folder_path(
                    &format!("{{albumArtist}}/{}", cfg.singles_folder),
                    &fields,
                    &opts,
                )
            } else {
                let sub = render_folder_path(
                    &format!("{}/{{albumArtist}}", cfg.singles_folder),
                    &fields,
                    &opts,
                );
                format!("{}/{}", cfg.various_folder, sub)
            }
        }
        Bucket::Various => render_folder_path(
            &format!("{}/{{album}} ({{year}})", cfg.various_folder),
            &fields,
            &opts,
        ),
        Bucket::Normal => render_folder_path(&cfg.folder_schema, &fields, &opts),
    };
    // Keep live/bootleg albums distinct from the studio release.
    // Singles stay flat — no suffix, it would rename the whole Singles dir.
    let suffix = match (bucket, info.recording) {
        (Bucket::Singles, _) => String::new(),
        (_, Recording::Live) => " (Live)".to_string(),
        (_, Recording::Bootleg) => " (Bootleg)".to_string(),
        _ => String::new(),
    };
    let rendered = format!("{rendered}{suffix}");
    // Year unknown -> the " ({year})" schema leaves an empty " ()"; drop it.
    let rendered = rendered.replace(" ()", "");
    if rendered.is_empty() {
        folder_name(&fields.album_artist).to_string()
    } else {
        rendered
    }
}

/// Best-effort track number/title from the file name (e.g. "01 - Dream On.flac")
/// used as a fallback when embedded tags are missing.
fn parse_file_name(name: &str) -> (Option<u32>, String) {
    let stem = name.rsplit_once('.').map(|(s, _)| s).unwrap_or(name);
    let trimmed = stem.trim();
    let digits: String = trimmed.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        (None, trimmed.to_string())
    } else if let Some(rest) = trimmed.strip_prefix(&digits) {
        let rest = rest.trim_start_matches(['-', ' ', '_', '.', ')', '(', '[']);
        (digits.parse().ok(), rest.to_string())
    } else {
        (digits.parse().ok(), trimmed.to_string())
    }
}

/// Best-effort artist from a file name, last resort when tags, AcoustID and
/// MusicBrainz all failed. Patterns, in order:
///   "Artist - Title"        -> "Artist"
///   "Artist Feat. X - ..."  -> "Artist Feat. X"
///   "Rihanna Feat. Drake .." (no dash) -> "Rihanna Feat. Drake"
///   "Artist Album 01 - ..." -> "Artist" (first word only)
/// Never returns placeholder-ish tokens or a leading track number.
pub(crate) fn parse_file_artist(name: &str) -> Option<String> {
    let stem = name.rsplit_once('.').map(|(s, _)| s).unwrap_or(name);
    let trimmed = stem.trim();
    if trimmed.is_empty() {
        return None;
    }
    // "NN - Title" (or "NN Title") is a track, not an artist.
    let digits = trimmed.chars().take_while(|c| c.is_ascii_digit()).count();
    if digits > 0 {
        let rest = &trimmed[digits..];
        if rest.is_empty()
            || rest.starts_with(['-', ' ', '_', '.', ')', '('])
        {
            return None;
        }
    }
    let cut_raw = trimmed
        .find(" - ")
        .map(|i| &trimmed[..i])
        .unwrap_or(trimmed);
    // Re-parsed renders embed album/year/track ("... Singles (1994) 03") —
    // strip those artifacts before deciding what the artist is.
    let cut = strip_render_artifacts(cut_raw);
    let words: Vec<&str> = cut.split_whitespace().collect();
    if words.is_empty() {
        return None;
    }
    // Clean "Artist - Title" shape (cut doesn't end in a track number):
    // everything before the dash is the artist, multi-word acts included.
    // "Artist Album NN - Title" and no-dash names end in digits or run the
    // album on - fall back to "Artist" / "Artist Feat. X".
    let ends_in_trackno = words
        .last()
        .is_some_and(|w| w.chars().all(|c| c.is_ascii_digit()));
    let artist = if !ends_in_trackno && trimmed.contains(" - ") {
        cut.to_string()
    } else {
        let stop = words
            .iter()
            .position(|w| {
                let w = w.trim_matches(|c: char| !c.is_ascii_alphanumeric())
                    .to_ascii_lowercase();
                matches!(w.as_str(), "feat" | "featuring" | "ft" | "feats")
            })
            .map(|i| (i + 2).min(words.len()))
            .unwrap_or(1);
        words[..stop].join(" ")
    };
    let lower = artist.to_ascii_lowercase();
    if artist.is_empty()
        || lower.contains("unknown")
        || is_various_marker(&artist)
        || crate::tags::is_unknown_artist(&artist)
    {
        return None;
    }
    Some(artist)
}

/// Populate embedded tags for an album's tracks (no-op when already loaded).
/// Discovery keeps tags deferred; call this before anything that needs them.
pub fn load_tags(album: &mut AlbumDir, root: &Path) {
    for t in &mut album.tracks {
        if t.tags.is_none() {
            t.tags = read_tags(&root.join(&album.dir).join(&t.name));
        }
    }
}

/// Build the full change plan for one album. Reads embedded tags on demand
/// (discovery keeps them deferred so a full-library scan stays fast).
pub fn build_plan(album: &AlbumDir, cfg: &Config, root: &Path) -> AlbumPlan {
    let mut album = album.clone();
    load_tags(&mut album, root);
    let mut info = album_info_with_nfo(&album, cfg, root);
    let hint_last = album.dir.rsplit('/').next().unwrap_or("");
    info.album_artist = repair_artist(&info.album_artist, &info.album, hint_last);
    for a in &mut info.distinct_artists {
        *a = repair_artist(a, &info.album, hint_last);
    }
    let bucket = classify(&info, cfg);
    let first_title = album
        .tracks
        .first()
        .and_then(|t| t.tags.as_ref())
        .map(|t| t.title.clone())
        .unwrap_or_else(|| parse_file_name(&album.tracks[0].name).1);

    let target_dir = target_album_dir(bucket, &info, cfg, &first_title);
    let mut plan = AlbumPlan {
        bucket,
        current_dir: album.dir.clone(),
        target_dir: target_dir.clone(),
        ..Default::default()
    };

    // Album-level sidecars move with the folder whenever the folder itself moves.
    if !album.dir.eq_ignore_ascii_case(&target_dir) {
        if let Ok(entries) = std::fs::read_dir(root.join(&album.dir)) {
            for e in entries.flatten() {
                let name = e.file_name().to_string_lossy().to_string();
                if name.starts_with('.') {
                    continue;
                }
                if DIR_SIDECARS.iter().any(|s| s.eq_ignore_ascii_case(&name)) {
                    plan.dir_sidecars.push(name);
                }
            }
        }
    }

    let mut seen_targets: HashSet<String> = HashSet::new();
    for track in &album.tracks {
        let (tag_track, tag_disc, tag_title) = match &track.tags {
            Some(t) => (t.track, t.disc, t.title.clone()),
            None => {
                let (n, title) = parse_file_name(&track.name);
                (n, None, title)
            }
        };
        let (name_track, _) = parse_file_name(&track.name);
        let title = if tag_title.is_empty() {
            parse_file_name(&track.name).1
        } else {
            tag_title.clone()
        };
        let artist = track
            .tags
            .as_ref()
            .map(|t| t.artist.clone())
            .unwrap_or_else(|| info.album_artist.clone());
        let track_recording = track
            .tags
            .as_ref()
            .map(|t| t.recording)
            .unwrap_or(Recording::Studio);

        let fields = TemplateFields {
            track: tag_track.or(name_track),
            disc: tag_disc,
            title,
            artist,
            album_artist: info.album_artist.clone(),
            album: info.album.clone(),
            year: info.year,
            disambiguation: info.disambiguation.clone(),
            genre: info.genre.clone(),
            recording: track_recording.as_str().to_string(),
            mbid: track
                .tags
                .as_ref()
                .map(|t| t.mbid_recording.clone())
                .unwrap_or_default(),
        };
        let mut new_name = render_file_name(&cfg.file_schema, &fields, &sanitize_opts(cfg));
        // A live/bootleg track is a distinct recording: append "(Live)"/"(Bootleg)"
        // so it can never collide with (or be confused with) the studio version.
        if cfg.preserve_recording_type
            && matches!(track_recording, Recording::Live | Recording::Bootleg)
            && !new_name
                .to_ascii_lowercase()
                .contains(&track_recording.as_str().to_ascii_lowercase())
        {
            new_name = format!("{new_name} ({})", track_recording.as_str());
        }
        let ext = track
            .name
            .rsplit_once('.')
            .map(|(_, e)| e.to_ascii_lowercase())
            .unwrap_or_default();
        let new_file = format!("{new_name}.{ext}");

        let from = join_rel(&album.dir, &track.name);
        let to = join_rel(&target_dir, &new_file);

        // Same path (case-insensitive: filesystems here are effectively
        // case-insensitive or the name is identical) -> keep.
        if from.eq_ignore_ascii_case(&to) {
            plan.keeps += 1;
            continue;
        }

        // Collision detection: the target exists and is a different file.
        let target_exists = !target_dir.is_empty() && root.join(&to).exists();
        let dup = !seen_targets.insert(to.clone().to_ascii_lowercase());
        if target_exists || dup {
            plan.skipped.push((
                from.clone(),
                if dup {
                    "duplicate target name".into()
                } else {
                    "target file already exists".into()
                },
            ));
            continue;
        }

        // Sidecar files that share the source stem.
        let src_stem = track
            .name
            .rsplit_once('.')
            .map(|(s, _)| s)
            .unwrap_or(&track.name);
        let mut sidecars = Vec::new();
        if cfg.rename_sidecars {
            for e in std::fs::read_dir(root.join(&album.dir))
                .into_iter()
                .flatten()
                .flatten()
            {
                let n = e.file_name().to_string_lossy().to_string();
                if is_sidecar(&n) && n.starts_with(src_stem) {
                    sidecars.push(n);
                }
            }
        }

        plan.moves.push(FileMove { from, to, sidecars });
    }
    plan
}

fn join_rel(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_string()
    } else {
        format!("{dir}/{name}")
    }
}

// ---------------------------------------------------------------------------
// Grouped (virtual album) planning.
//
// A full-library scan reads every file's tags first; files are then grouped
// into albums by their METADATA (MBID, or album_artist+album+year), not by
// their folders. This lets scattered songs that share an album be recognized
// as one album instead of a pile of "singles", and surfaces duplicates.
// ---------------------------------------------------------------------------

/// The metadata key that determines whether files belong to the same album.
pub fn group_key(t: &TrackTags) -> String {
    if !t.mbid_album.trim().is_empty() {
        return format!("mb:{}", t.mbid_album.trim().to_ascii_lowercase());
    }
    let artist = t.album_artist.trim().to_ascii_lowercase();
    let album = t.album.trim().to_ascii_lowercase();
    if !artist.is_empty() && !album.is_empty() {
        format!(
            "a:{}|{}|{}",
            artist,
            album,
            t.year.map(|y| y.to_string()).unwrap_or_default()
        )
    } else {
        String::new()
    }
}

/// Group file paths into albums by their tags. Files with no album metadata
/// fall back to their folder (so unrelated loose files stay separate).
pub fn group_entries(entries: &[(String, TrackTags)]) -> Vec<Vec<String>> {
    let mut by_key: HashMap<String, Vec<String>> = HashMap::new();
    for (path, t) in entries {
        let key = match group_key(t) {
            k if !k.is_empty() => k,
            _ => {
                let folder = path
                    .rsplit_once('/')
                    .map(|(d, _)| d.to_string())
                    .unwrap_or_default();
                format!("f:{folder}")
            }
        };
        by_key.entry(key).or_default().push(path.clone());
    }
    let mut groups: Vec<Vec<String>> = by_key.into_values().collect();
    groups.sort_by(|a, b| a.len().cmp(&b.len()).then_with(|| a[0].cmp(&b[0])));
    groups
}

/// Aggregate album-level info from pre-read tags of a group of files.
pub fn album_info_from_tags(files: &[(String, TrackTags)]) -> AlbumInfo {
    let mut title = String::new();
    let mut artist = String::new();
    let mut year = None;
    let mut genre = String::new();
    let mut distinct_artists: Vec<String> = Vec::new();
    let mut recordings: Vec<Recording> = Vec::new();
    let mut compilation = false;
    let mut release_type_from_tag = String::new();
    for (rel, t) in files {
        if title.is_empty() && !crate::tags::is_placeholder_album(&t.album) {
            title = t.album.clone();
        }
        if title.is_empty() {
            // Placeholder album ("[Unknown Album]", "Unknown", ????): recover
            // per-file from album_artist or the folder — the plugin had no
            // album writer at all, so these survived every pipeline pass.
            let folder = rel.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
            if let Some(v) = resolve_placeholder_album(t, folder) {
                title = v;
            }
        }
        if artist.is_empty()
            && !(crate::tags::is_unknown_artist(&t.album_artist)
                && !is_various_marker(&t.album_artist))
        {
            artist = t.album_artist.clone();
        }
        if year.is_none() {
            year = t.year;
        }
        if genre.is_empty() {
            genre = t.genre.clone();
        }
        let ta = t.artist.trim();
        if !ta.is_empty() && !distinct_artists.iter().any(|a| a.eq_ignore_ascii_case(ta)) {
            distinct_artists.push(ta.to_string());
        }
        if !recordings.contains(&t.recording) {
            recordings.push(t.recording);
        }
        if t.compilation {
            compilation = true;
        }
        if release_type_from_tag.is_empty() && !t.mb_release_type.is_empty() {
            release_type_from_tag = t.mb_release_type.clone();
        }
    }
    let recording = match recordings.len() {
        0 => Recording::Studio,
        1 => recordings[0],
        _ => Recording::Mixed,
    };
    AlbumInfo {
        album: title,
        album_artist: artist,
        year,
        genre,
        track_count: files.len(),
        distinct_artists,
        recording,
        release_type: String::new(),
        description: String::new(),
        compilation,
        release_type_from_tag,
        disambiguation: String::new(),
    }
}

/// A confirmed duplicate: same album, artist, title, track and file size.
#[derive(Debug, Clone)]
pub struct Duplicate {
    pub winner: String,
    pub loser: String,
    /// Where the loser is moved (the artist's Singles folder, disambiguated).
    pub target: String,
}

/// A plan for a group of files that belong to one album (possibly scattered
/// across folders).
#[derive(Debug, Clone, Default)]
pub struct GroupPlan {
    pub bucket: Bucket,
    pub target_dir: String,
    pub moves: Vec<FileMove>,
    /// Confirmed duplicates within the album.
    pub duplicates: Vec<Duplicate>,
    /// Files absent from the MusicBrainz release tracklist, rerouted to the
    /// artist's Singles folder (rel paths). Reported and excluded from the
    /// album NFO aggregation.
    pub leftovers: Vec<String>,
    /// Filler tracks (intro/outro/...) detected within the album. Reported only,
    /// never moved - the Subsonic filter proxy drops them from playback.
    pub fillers: Vec<String>,
    pub kept: usize,
    pub skipped: Vec<(String, String)>,
}

fn file_size(p: PathBuf) -> u64 {
    std::fs::metadata(p).map(|m| m.len()).unwrap_or(0)
}

fn norm(s: &str) -> String {
    s.trim().to_ascii_lowercase()
}

/// True when a track title is "filler" (intro/outro/interlude/...). Whole-word
/// match so "Interlude (Live)" or "The Intro" count, but "Introspection" does not.
pub fn is_filler(title: &str, keywords: &[String]) -> bool {
    let t = title.trim().to_ascii_lowercase();
    if t.is_empty() {
        return false;
    }
    keywords.iter().any(|k| {
        let k = k.trim().to_ascii_lowercase();
        if k.is_empty() {
            return false;
        }
        t == k
            || t.starts_with(&format!("{k} "))
            || t.ends_with(&format!(" {k}"))
            || t.contains(&format!(" {k} "))
            || t.starts_with(&format!("{k}-"))
            || t.starts_with(&format!("{k}:"))
            || t.contains(&format!("({k})"))
            || t.contains(&format!("[{k}]"))
    })
}

/// Parse the comma-separated filler-keyword config.
pub fn filler_keyword_list(cfg: &Config) -> Vec<String> {
    cfg.filler_keywords
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

/// Re-point an already-built plan at a better album folder (e.g. Lidarr's
/// canonical single entry): same files, new target folder.
pub fn relabel_plan(plan: &mut GroupPlan, new_dir: &str) {
    if new_dir == plan.target_dir {
        return;
    }
    for m in plan.moves.iter_mut() {
        let name = m.to.rsplit('/').next().unwrap_or(&m.to).to_string();
        m.to = format!("{new_dir}/{name}");
    }
    plan.target_dir = new_dir.to_string();
}

/// Where a confirmed duplicate is moved: the artist's Singles folder, with the
/// filename disambiguated (source album appended, then a counter) so it never
/// overwrites existing singles. Falls back to the track artist, then
/// "Unknown Artist" — never the Various Artists folder.
pub(crate) fn singles_target(
    root: &Path,
    cfg: &Config,
    album_artist: &str,
    track_artist: &str,
    album: &str,
    loser_rel: &str,
) -> String {
    let hint = loser_rel
        .rsplit_once('/')
        .map(|(d, _)| d.rsplit('/').next().unwrap_or(d))
        .unwrap_or("");
    let artist_folder = singles_artist(&[
        &repair_artist(album_artist, album, hint),
        &repair_artist(track_artist, album, hint),
    ]);
    let ext = loser_rel
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    let stem = loser_rel.rsplit('/').next().unwrap_or(loser_rel);
    let stem = stem.rsplit_once('.').map(|(s, _)| s).unwrap_or(stem);
    let singles_dir = format!("{}/{}", artist_folder, cfg.singles_folder);
    let opts = sanitize_opts(cfg);
    let mut name = sanitize_with(stem, &opts);
    let mut target = format!("{singles_dir}/{name}.{ext}");
    if root.join(&target).exists() {
        let info = if album.trim().is_empty() {
            "another album".to_string()
        } else {
            album.trim().to_string()
        };
        name = sanitize_with(&format!("{name} (from {info})"), &opts);
        target = format!("{singles_dir}/{name}.{ext}");
    }
    let mut n = 2;
    while root.join(&target).exists() {
        target = format!("{singles_dir}/{name}-{n}.{ext}");
        n += 1;
    }
    target
}

/// One track from a MusicBrainz release tracklist (auto-tag input and
/// leftover validation). Lives here (host-compiled) so plan building can use
/// it under `cargo test`; `musicbrainz` re-exports it.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct MbTrack {
    pub title: String,
    pub position: Option<u32>,
    pub number: Option<u32>,
    pub length: Option<u32>,
    pub recording_mbid: String,
    pub artist: String,
}

/// Does this file's tag data match ANY track on the release tracklist?
/// Lenient: recording MBID, track number/position, or normalized title.
fn mb_track_fits(t: &TrackTags, tracks: &[MbTrack]) -> bool {
    let rec = t.mbid_recording.trim();
    if !rec.is_empty() && tracks.iter().any(|m| m.recording_mbid.eq_ignore_ascii_case(rec)) {
        return true;
    }
    if let Some(n) = t.track {
        if tracks.iter().any(|m| m.number == Some(n) || m.position == Some(n)) {
            return true;
        }
    }
    let title = norm(&t.title);
    !title.is_empty() && tracks.iter().any(|m| norm(&m.title) == title)
}

/// Drop a rendered filename into the artist's Singles folder, disambiguating
/// collisions: base → " (from {album})" → "-2", "-3". `seen` holds names
/// claimed earlier in the same plan — new files don't exist on disk yet, so
/// existence checks alone can't dedupe them.
fn singles_file_target(
    root: &Path,
    cfg: &Config,
    singles_dir: &str,
    full_name: &str,
    album: &str,
    seen: &mut HashSet<String>,
) -> String {
    let (name, ext) = match full_name.rsplit_once('.') {
        Some((n, e)) => (n.to_string(), e.to_string()),
        None => (full_name.to_string(), String::new()),
    };
    let taken = |to: &str, seen: &HashSet<String>| {
        root.join(to).exists() || seen.contains(&to.to_ascii_lowercase())
    };
    let mut to = format!("{singles_dir}/{name}.{ext}");
    if taken(&to, seen) {
        let opts = sanitize_opts(cfg);
        let from = if album.trim().is_empty() {
            "another album".to_string()
        } else {
            album.trim().to_string()
        };
        let alt = sanitize_with(&format!("{name} (from {from})"), &opts);
        to = format!("{singles_dir}/{alt}.{ext}");
        if taken(&to, seen) {
            let mut n = 2;
            while taken(&format!("{singles_dir}/{alt}-{n}.{ext}"), seen) {
                n += 1;
            }
            to = format!("{singles_dir}/{alt}-{n}.{ext}");
        }
    }
    seen.insert(to.to_ascii_lowercase());
    to
}

/// Strip a trailing " (YYYY)" year suffix: "Album (2000)" -> "Album".
fn strip_year_suffix(name: &str) -> &str {
    let cut = name.len().wrapping_sub(7);
    if name.len() > 7 && name.ends_with(')') && name.is_char_boundary(cut) {
        let tail = &name[cut..];
        if tail.starts_with(" (") && tail[2..6].bytes().all(|c| c.is_ascii_digit()) {
            return &name[..cut];
        }
    }
    name
}

/// The schema renders a yearless folder while a "(YYYY)" variant of the same
/// album already sits beside it (or vice versa): adopt the existing year'd
/// sibling as the target so twin folders merge instead of coexisting.
/// Cross-artist targets and ambiguous multi-year siblings are left alone.
fn adopt_year_variant(root: &Path, files: &[(String, TrackTags)], target: &str) -> String {
    let Some((rel, _)) = files.first() else {
        return target.to_string();
    };
    // Siblings live beside the album dir, in its parent.
    let album_dir = match rel.rsplit_once('/') {
        Some((d, _)) => d,
        None => "",
    };
    let album_parent = match album_dir.rsplit_once('/') {
        Some((d, _)) => d,
        None => "",
    };
    let Some((t_parent, t_base)) = target.rsplit_once('/') else {
        return target.to_string();
    };
    if !t_parent.eq_ignore_ascii_case(album_parent) {
        return target.to_string();
    }
    if strip_year_suffix(t_base).len() != t_base.len() {
        return target.to_string();
    }
    let Ok(rd) = std::fs::read_dir(root.join(album_parent)) else {
        return target.to_string();
    };
    let yeared: Vec<String> = rd
        .flatten()
        .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|n| {
            strip_year_suffix(n).eq_ignore_ascii_case(t_base) && !n.eq_ignore_ascii_case(t_base)
        })
        .collect();
    if yeared.len() == 1 {
        format!("{t_parent}/{}", yeared[0])
    } else {
        target.to_string()
    }
}

/// Build a change plan for a whole album group. `folder_hint` names the album
/// when it has no metadata at all.
#[allow(clippy::too_many_arguments)]
pub fn build_group_plan(
    root: &Path,
    cfg: &Config,
    files: &[(String, TrackTags)],
    folder_hint: &str,
    mb_release_type: &str,
    mb_date: Option<&str>,
    mb_disamb: &str,
    mb_tracks: Option<&[MbTrack]>,
) -> GroupPlan {
    let mut info = album_info_from_tags(files);
    if !mb_release_type.trim().is_empty() {
        info.release_type = mb_release_type.to_string();
    }
    if !mb_disamb.trim().is_empty() {
        info.disambiguation = mb_disamb.trim().to_string();
    }
    if info.album.is_empty() {
        // Last path segment only: the full hint would embed the source tree
        // ("inbox/2/...") into the target folder.
        info.album = folder_hint.rsplit('/').next().unwrap_or("").to_string();
    }
    if info.album_artist.is_empty() && info.distinct_artists.len() == 1 {
        info.album_artist = info.distinct_artists[0].clone();
    }
    // No artist from tags: last resort is the file name ("Rihanna Feat. Drake ...").
    // VA markers don't qualify - a genuine compilation keeps Various Artists.
    if info.album_artist.trim().is_empty() || crate::tags::is_unknown_artist(&info.album_artist) {
        if let Some((rel, _)) = files.first() {
            let name = rel.rsplit('/').next().unwrap_or(rel);
            if let Some(a) = parse_file_artist(name) {
                info.album_artist = a;
            }
        }
    }
    // Year 0 / missing tag: fall back to the MB release date so the album
    // folder keeps its "(Year)" instead of rendering " ()".
    if !info.year.is_some_and(|y| y >= 1000) {
        info.year = mb_date
            .and_then(|d| d.get(..4))
            .and_then(|y| y.parse::<u32>().ok())
            .filter(|y| (1000..=2999).contains(y));
    }
    // Still no year: the existing album.nfo may carry one (written by an
    // earlier enrich pass) - without this the folder never gains its
    // "(Year)" and a year-suffixed twin folder appears instead.
    if !info.year.is_some_and(|y| y >= 1000) && cfg.read_nfo {
        if let Some((rel, _)) = files.first() {
            let dir = root.join(rel.rsplit_once('/').map(|(d, _)| d).unwrap_or(""));
            if let Some(nfo) = crate::nfo::read_album_nfo(&dir) {
                info.year = nfo.effective_year();
            }
        }
    }
    // Repair artist names polluted by re-parsed renders: the Lidarr file
    // format "{albumArtist} {album} ({year}) {track} - {title}" gets
    // re-ingested as an artist when tags are missing/empty, which then names
    // the artist folder ("Olivia Rodrigo Singles (1994) 03/Singles").
    let hint_last = folder_hint.rsplit('/').next().unwrap_or("");
    info.album_artist = repair_artist(&info.album_artist, &info.album, hint_last);
    for a in &mut info.distinct_artists {
        *a = repair_artist(a, &info.album, hint_last);
    }
    let bucket = classify(&info, cfg);
    let first_title = files
        .first()
        .map(|(_, t)| t.title.clone())
        .unwrap_or_default();
    let target_dir = adopt_year_variant(
        root,
        files,
        &target_album_dir(bucket, &info, cfg, &first_title),
    );
    let opts = sanitize_opts(cfg);
    let mut plan = GroupPlan {
        bucket,
        target_dir: target_dir.clone(),
        ..Default::default()
    };

    // Target file names.
    let filler_kws = filler_keyword_list(cfg);
    let mut targets: Vec<String> = Vec::with_capacity(files.len());
    let mut fillers: Vec<bool> = Vec::with_capacity(files.len());
    for (relpath, t) in files {
        let fields = TemplateFields {
            track: t.track,
            disc: t.disc,
            title: if t.title.is_empty() {
                parse_file_name(relpath).1
            } else {
                t.title.clone()
            },
            artist: if t.artist.is_empty() {
                t.album_artist.clone()
            } else {
                t.artist.clone()
            },
            album_artist: info.album_artist.clone(),
            album: info.album.clone(),
            year: info.year,
            disambiguation: info.disambiguation.clone(),
            genre: info.genre.clone(),
            recording: t.recording.as_str().to_string(),
            mbid: t.mbid_recording.clone(),
        };
        let mut name = render_file_name(&cfg.file_schema, &fields, &opts);
        if cfg.preserve_recording_type
            && matches!(t.recording, Recording::Live | Recording::Bootleg)
            && !name
                .to_ascii_lowercase()
                .contains(&t.recording.as_str().to_ascii_lowercase())
        {
            name = format!("{name} ({})", t.recording.as_str());
        }
        let ext = relpath
            .rsplit_once('.')
            .map(|(_, e)| e.to_ascii_lowercase())
            .unwrap_or_default();
        targets.push(format!("{name}.{ext}"));
        let title_for_filler = if t.title.trim().is_empty() {
            parse_file_name(relpath).1
        } else {
            t.title.clone()
        };
        fillers.push(is_filler(&title_for_filler, &filler_kws));
    }

    // Duplicate detection: only files that match on album, album artist, title
    // AND track number are candidates (the "same version of the song"). They
    // must also be identical in size (the "100% same file") to be confirmed.
    // Confirmed duplicates are temp-moved to the artist's Singles folder.
    // Names claimed by earlier Singles routing in this same plan (files don't
    // exist on disk yet, so existence checks alone can't dedupe them).
    let mut seen_singles: HashSet<String> = HashSet::new();
    let mut dup_groups: HashMap<String, Vec<usize>> = HashMap::new();
    for (i, (_, t)) in files.iter().enumerate() {
        if t.track.is_none() || t.title.trim().is_empty() {
            continue;
        }
        let key = format!(
            "t:{}|{}|{}|{}",
            norm(&t.album_artist),
            norm(&t.album),
            norm(&t.title),
            t.track.unwrap()
        );
        dup_groups.entry(key).or_default().push(i);
    }
    let mut skip: HashSet<usize> = HashSet::new();
    for (_, idxs) in dup_groups {
        if idxs.len() < 2 {
            continue;
        }
        // Same song/album/track: keep the BEST copy in the album and route
        // every other copy to Singles — including different-quality copies
        // (different sizes), which used to stay behind and collide on the
        // target filename (spec: extras go to singles either way). Winner =
        // largest file (best quality); equal sizes keep the first.
        let mut sized: Vec<(u64, usize)> = idxs
            .iter()
            .map(|&i| (file_size(root.join(&files[i].0)), i))
            .collect();
        sized.sort_by_key(|&(size, _)| std::cmp::Reverse(size));
        let winner = sized[0].1;
        for &(_, i) in &sized[1..] {
            skip.insert(i);
            let loser_rel = files[i].0.clone();
            let loser = &files[i].1;
            let singles_dir = format!(
                "{}/{}",
                singles_artist(&[&loser.album_artist, &loser.artist]),
                cfg.singles_folder
            );
            // FileSchema name (not the raw stem): the loser reads like any
            // other single, disambiguated on collision.
            let target =
                singles_file_target(root, cfg, &singles_dir, &targets[i], &loser.album, &mut seen_singles);
            plan.duplicates.push(Duplicate {
                winner: files[winner].0.clone(),
                loser: loser_rel,
                target,
            });
        }
    }

    // MusicBrainz tracklist validation: a file WITH a track number and a
    // title that matches no release track (recording MBID / track position /
    // normalized title) isn't part of this album → the artist's Singles
    // folder. ponytail: lenient on purpose — files missing either signal are
    // never routed out, and the majority guard below falls back to plain
    // behavior when the fetched tracklist doesn't look like this album's
    // (wrong lookup() result). Upgrade path: duration comparison if false
    // positives show up.
    let mut leftover: HashSet<usize> = HashSet::new();
    if bucket != Bucket::Singles {
        if let Some(tracks) = mb_tracks.filter(|t| !t.is_empty()) {
            let mut judgeable = 0usize;
            let mut matched = 0usize;
            for (i, (_, t)) in files.iter().enumerate() {
                if skip.contains(&i)
                    || (t.track.is_none() && t.title.trim().is_empty() && t.mbid_recording.trim().is_empty())
                {
                    continue;
                }
                judgeable += 1;
                if mb_track_fits(t, tracks) {
                    matched += 1;
                }
            }
            if judgeable > 0 && matched * 2 >= judgeable {
                for (i, (_, t)) in files.iter().enumerate() {
                    if skip.contains(&i) || t.track.is_none() || t.title.trim().is_empty() {
                        continue;
                    }
                    if !mb_track_fits(t, tracks) {
                        leftover.insert(i);
                    }
                }
            } else if judgeable > 0 {
                crate::log::info(&format!(
                    "group plan: tracklist majority check failed ({matched}/{judgeable} match) — skipping leftover routing"
                ));
            }
        }
    }

    // Build moves for the winners.
    let mut seen_targets: HashSet<String> = HashSet::new();
    for (i, (relpath, t)) in files.iter().enumerate() {
        if skip.contains(&i) {
            continue;
        }
        let from = relpath.clone();
        if fillers[i] {
            plan.fillers.push(from.clone());
        }
        let to = if leftover.contains(&i) {
            let singles_dir = format!(
                "{}/{}",
                singles_artist(&[info.album_artist.as_str(), t.artist.as_str()]),
                cfg.singles_folder
            );
            singles_file_target(root, cfg, &singles_dir, &targets[i], &info.album, &mut seen_singles)
        } else {
            format!("{target_dir}/{}", targets[i])
        };
        if from.eq_ignore_ascii_case(&to) {
            plan.kept += 1;
            continue;
        }
        let exists = root.join(&to).exists();
        let dup = !seen_targets.insert(to.to_ascii_lowercase());
        if exists || dup {
            plan.skipped.push((
                from,
                if dup {
                    "duplicate target name".into()
                } else {
                    "target file already exists".into()
                },
            ));
            continue;
        }
        let sidecars = if cfg.rename_sidecars {
            collect_sidecars(root, &from)
        } else {
            Vec::new()
        };
        if leftover.contains(&i) {
            plan.leftovers.push(from.clone());
        }
        plan.moves.push(FileMove { from, to, sidecars });
    }
    plan
}

/// Move a file, falling back to copy+delete for cross-filesystem moves.
fn move_file_cross_device(from: &Path, to: &Path) -> Result<(), String> {
    // Try rename first (fast, same filesystem)
    if std::fs::rename(from, to).is_ok() {
        return Ok(());
    }
    // Fallback: copy + delete (cross-filesystem)
    std::fs::copy(from, to).map_err(|e| format!("copy {}: {e}", from.display()))?;
    std::fs::remove_file(from).map_err(|e| format!("remove {}: {e}", from.display()))?;
    Ok(())
}

/// Move an entire album folder to a destination library. Moves ALL files
/// in the directory (music, NFO, lyrics, artwork, playlists, etc.).
/// Returns the number of files moved.
pub fn move_album_folder(
    source_dir: &Path,
    dest_dir: &Path,
) -> Result<usize, String> {
    if let Err(e) = std::fs::create_dir_all(dest_dir) {
        return Err(format!("mkdir {}: {e}", dest_dir.display()));
    }
    let mut moved = 0usize;
    let entries = std::fs::read_dir(source_dir)
        .map_err(|e| format!("read_dir {}: {e}", source_dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("read_dir entry: {e}"))?;
        let from = entry.path();
        if from.is_file() {
            let to = dest_dir.join(entry.file_name());
            move_file_cross_device(&from, &to)?;
            moved += 1;
        }
    }
    // Remove empty source directory
    if source_dir.read_dir().map(|mut r| r.next().is_none()).unwrap_or(false) {
        let _ = std::fs::remove_dir(source_dir);
    }
    Ok(moved)
}

/// Apply a group plan: move files + sidecars into the album target dir,
/// handle duplicates per policy, prune now-empty source dirs.
pub fn apply_group_plan(root: &Path, plan: &GroupPlan, cfg: &Config) -> Result<(), String> {
    apply_group_plan_to(root, root, plan, cfg)
}

/// Cross-library variant: sources resolve against `root`, targets against
/// `dest` (moveDestinationLibrary). `dest == root` is the plain case.
pub fn apply_group_plan_to(
    root: &Path,
    dest: &Path,
    plan: &GroupPlan,
    cfg: &Config,
) -> Result<(), String> {
    let prune = cfg.prune_empty_dirs;
    let mut errors = Vec::new();
    for m in &plan.moves {
        let to_path = dest.join(&m.to);
        if let Some(parent) = to_path.parent() {
            if let Err(e) = std::fs::create_dir_all(parent) {
                let msg = format!("mkdir {}: {e}", parent.display());
                crate::log::warn(&msg);
                errors.push(msg);
                continue;
            }
        }
        let from_path = root.join(&m.from);
        if let Err(e) = move_file_cross_device(&from_path, &to_path) {
            let msg = format!("move {} -> {}: {e}", m.from, m.to);
            crate::log::warn(&msg);
            errors.push(msg);
            continue;
        }
        crate::log::debug(&format!("moved {} -> {}", m.from, m.to));
        // Move sidecars into the target dir alongside the new file.
        if let Some(src_dir) = from_path.parent() {
            if let Some(dst_dir) = to_path.parent() {
                for sc in &m.sidecars {
                    if let Err(e) = move_file_cross_device(&src_dir.join(sc), &dst_dir.join(sc)) {
                        crate::log::debug(&format!("sidecar {} move failed: {e}", sc));
                    } else {
                        crate::log::debug(&format!("sidecar {} moved with track", sc));
                    }
                }
            }
        }
    }
    // Leftover album sidecars (folder.jpg, cdart, release-named cue/sfv/nfo)
    // follow the album once its audio has moved out - otherwise the old dir
    // survives pruning as a sidecar-only twin of the new folder.
    let mut swept: HashSet<(PathBuf, PathBuf)> = HashSet::new();
    for m in &plan.moves {
        let from_path = root.join(&m.from);
        let to_path = dest.join(&m.to);
        let (Some(src_dir), Some(dst_dir)) = (from_path.parent(), to_path.parent()) else {
            continue;
        };
        if src_dir == dst_dir
            || !swept.insert((src_dir.to_path_buf(), dst_dir.to_path_buf()))
        {
            continue;
        }
        if dir_has_audio(src_dir) {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(src_dir) else {
            continue;
        };
        for e in entries.flatten() {
            if !e.file_type().map(|t| t.is_file()).unwrap_or(false) {
                continue;
            }
            let name = e.file_name().to_string_lossy().to_string();
            if name.starts_with('.') || !is_sidecar(&name) {
                continue;
            }
            let src = e.path();
            let target = dst_dir.join(&name);
            if target.exists() {
                // Same sidecar already sits with the audio: duplicate copy.
                match std::fs::remove_file(&src) {
                    Ok(()) => crate::log::debug(&format!("sidecar duplicate removed: {name}")),
                    Err(e) => crate::log::debug(&format!("sidecar duplicate {name} removal failed: {e}")),
                }
            } else {
                match move_file_cross_device(&src, &target) {
                    Ok(()) => crate::log::debug(&format!("sidecar {name} followed the album")),
                    Err(e) => crate::log::debug(&format!("sidecar {name} move failed: {e}")),
                }
            }
        }
    }
    // Duplicates: move the loser to the artist's Singles folder (filename is
    // disambiguated so it never overwrites existing singles).
    for dup in &plan.duplicates {
        let loser_path = root.join(&dup.loser);
        if !loser_path.exists() {
            continue;
        }
        let target_path = dest.join(&dup.target);
        if let Some(parent) = target_path.parent() {
            if let Err(e) = std::fs::create_dir_all(parent) {
                let msg = format!("mkdir {}: {e}", parent.display());
                crate::log::warn(&msg);
                errors.push(msg);
                continue;
            }
        }
        if let Err(e) = std::fs::rename(&loser_path, &target_path) {
            let msg = format!("move duplicate {} -> {}: {e}", dup.loser, dup.target);
            crate::log::warn(&msg);
            errors.push(msg);
        } else {
            crate::log::debug(&format!("duplicate {} -> {}", dup.loser, dup.target));
        }
    }
    if prune {
        let mut seen: HashSet<PathBuf> = HashSet::new();
        for m in &plan.moves {
            if let Some(dir) = root.join(&m.from).parent() {
                if seen.insert(dir.to_path_buf()) {
                    wipe_empty_chain(root, dir, cfg.skip_hidden_files, &cfg.exclude_paths);
                }
            }
        }
        for dup in &plan.duplicates {
            if let Some(dir) = root.join(&dup.loser).parent() {
                if seen.insert(dir.to_path_buf()) {
                    wipe_empty_chain(root, dir, cfg.skip_hidden_files, &cfg.exclude_paths);
                }
            }
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

/// After a move empties a folder: wipe it - leftover junk (cover.jpg,
/// artist.nfo) goes with it - then keep walking up while ancestors become
/// removable no-audio leaves, so an artist dir emptied by its last album
/// move disappears in the same pass instead of waiting for the next
/// group-phase sweep. Stops at the library root, excluded paths, anything
/// still holding a subdirectory or audio, and (under skip_hidden) dirs with
/// hidden files. Returns how many dirs were removed.
pub fn wipe_empty_chain(
    root: &Path,
    dir: &Path,
    skip_hidden: bool,
    excludes: &[String],
) -> usize {
    let mut removed = 0usize;
    let mut cur = dir.to_path_buf();
    loop {
        if cur.as_path() == root || !cur.starts_with(root) {
            break;
        }
        let Ok(rel) = cur.strip_prefix(root) else {
            break;
        };
        let rel = rel.to_string_lossy().replace('\\', "/");
        if rel.is_empty() || is_excluded(&rel, excludes) {
            break;
        }
        // Audio or a subdirectory means the folder is not emptied: stop.
        if dir_has_audio(&cur) || !wipe_no_audio_dir(&cur, skip_hidden) {
            break;
        }
        crate::log::debug(&format!("removed emptied folder {rel}"));
        removed += 1;
        match cur.parent() {
            Some(p) => cur = p.to_path_buf(),
            None => break,
        }
    }
    removed
}

/// True when the directory directly contains at least one audio file.
pub(crate) fn dir_has_audio(dir: &Path) -> bool {
    std::fs::read_dir(dir)
        .map(|rd| {
            rd.flatten().any(|e| {
                e.file_type().map(|t| t.is_file()).unwrap_or(false)
                    && is_audio(&e.file_name().to_string_lossy())
            })
        })
        .unwrap_or(false)
}

/// Normalize a folder name for twin matching: lowercase, unify quotes, drop
/// punctuation and parenthesised groups ("(2011)", "(Deluxe)").
fn norm_name(s: &str) -> String {
    let s = s.to_lowercase().replace(['’', '‘'], "'");
    let mut out = String::new();
    let mut depth = 0usize;
    for c in s.chars() {
        match c {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            c if depth == 0 => {
                if c.is_alphanumeric() {
                    out.push(c);
                } else if !out.ends_with(' ') {
                    out.push(' ');
                }
            }
            _ => {}
        }
    }
    out.trim().to_string()
}

/// Shared-prefix score between two folder names (0 = unrelated). A shorter
/// name only matches when it shares a decent run with the other one.
fn prefix_score(a: &str, b: &str) -> usize {
    let (a, b) = (norm_name(a), norm_name(b));
    if a.is_empty() || b.is_empty() {
        return 0;
    }
    if a.starts_with(&b) || b.starts_with(&a) {
        a.len().min(b.len())
    } else {
        0
    }
}

/// Consolidate an audio-less sidecar folder (nfo/images/cue left behind by a
/// rename or written ahead of the move) into the sibling album folder that
/// holds the audio and matches its name best. Moves sidecar files, drops
/// exact-name duplicates already present next to the audio, and removes the
/// folder when it ends up empty. Returns (files consolidated, dest dir).
pub fn merge_sidecar_twin(orphan: &Path, dry: bool) -> Option<(usize, PathBuf)> {
    if dir_has_audio(orphan) {
        return None;
    }
    let mut files = Vec::new();
    for e in std::fs::read_dir(orphan).ok()?.flatten() {
        let ft = e.file_type().ok()?;
        if ft.is_dir() {
            // Album trees are not plain twins; leave them alone.
            return None;
        }
        if ft.is_file() && !e.file_name().to_string_lossy().starts_with('.') {
            files.push(e.path());
        }
    }
    if files.is_empty() {
        return None;
    }
    let name = orphan.file_name()?.to_string_lossy().to_string();
    let parent = orphan.parent()?;
    let mut best: Option<(usize, PathBuf)> = None;
    for e in std::fs::read_dir(parent).ok()?.flatten() {
        let p = e.path();
        if p == orphan || !p.is_dir() || !dir_has_audio(&p) {
            continue;
        }
        let s = prefix_score(&name, &e.file_name().to_string_lossy());
        if s >= 4 && best.as_ref().is_none_or(|(b, _)| s > *b) {
            best = Some((s, p));
        }
    }
    let (_, target) = best?;
    let mut moved = 0usize;
    for f in &files {
        let fname = f.file_name()?;
        let dst = target.join(fname);
        if dry {
            moved += 1;
        } else if dst.exists() {
            // Duplicate sidecar already next to the audio: drop the copy.
            if std::fs::remove_file(f).is_ok() {
                moved += 1;
            }
        } else if move_file_cross_device(f, &dst).is_ok() {
            moved += 1;
        }
    }
    if moved == 0 {
        return None;
    }
    if !dry {
        let _ = std::fs::remove_dir(orphan);
    }
    Some((moved, target))
}

/// Stream a cleanup walk over `root`, resumable across calls via `stack`
/// (LIFO of (rel, entered)). An unentered dir pushes itself under its
/// children, so children always process before the parent — the same order
/// as the old up-front collect + reverse, but because the cursor persists
/// between calls a slow library can never be silently truncated: the old
/// 12s collect stopped mid-alphabet and reported the partial walk as a
/// complete pass. Returns (action log lines, merged, deleted, done).
pub fn cleanup_walk(
    root: &Path,
    stack: &mut Vec<(String, bool)>,
    dry: bool,
    delete_no_audio: bool,
    skip_hidden: bool,
    excludes: &[String],
    budget: std::time::Duration,
) -> (Vec<String>, usize, usize, bool) {
    let mut lines = Vec::new();
    let mut merged = 0usize;
    let mut deleted = 0usize;
    let start = std::time::SystemTime::now();
    let mut steps = 0usize;
    loop {
        if stack.is_empty() {
            break;
        }
        // Always make at least one step per call so the cursor can never
        // stall, then respect the budget for the rest.
        if steps > 0 && start.elapsed().is_ok_and(|e| e > budget) {
            break;
        }
        steps += 1;
        let Some((rel, entered)) = stack.pop() else {
            break;
        };
        let dir_path = root.join(&rel);
        if !entered {
            if is_excluded(&rel, excludes) {
                continue;
            }
            let mut children = Vec::new();
            if let Ok(entries) = std::fs::read_dir(&dir_path) {
                for e in entries.flatten() {
                    let name = e.file_name().to_string_lossy().to_string();
                    if skip_hidden && name.starts_with('.') {
                        continue;
                    }
                    if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                        children.push(if rel.is_empty() {
                            name
                        } else {
                            format!("{rel}/{name}")
                        });
                    }
                }
            }
            stack.push((rel, true));
            stack.extend(children.into_iter().map(|c| (c, false)));
            continue;
        }
        if rel.is_empty() || !dir_path.exists() {
            continue;
        }
        let has_audio = std::fs::read_dir(&dir_path)
            .map(|rd| {
                rd.flatten().any(|e| {
                    e.file_type().map(|t| t.is_file()).unwrap_or(false)
                        && is_audio(&e.file_name().to_string_lossy())
                })
            })
            .unwrap_or(false);
        if has_audio {
            continue;
        }
        // Sidecar-only leftovers (from renames or enrich running ahead of
        // a pending move) consolidate into the matching album folder
        // instead of surviving as a duplicate folder.
        match merge_sidecar_twin(&dir_path, dry) {
            Some((n, dest)) => {
                let dest_rel = dest
                    .strip_prefix(root)
                    .unwrap_or(&dest)
                    .to_string_lossy()
                    .replace('\\', "/");
                lines.push(format!(
                    "cleanup: {} {} -> {} ({n} file(s))",
                    if dry { "would merge" } else { "merged" },
                    rel,
                    dest_rel
                ));
                merged += 1;
            }
            None if delete_no_audio => {
                if dry {
                    lines.push(format!("cleanup: would delete {rel} (no audio)"));
                    deleted += 1;
                } else if wipe_no_audio_dir(&dir_path, skip_hidden) {
                    lines.push(format!("cleanup: deleted {rel} (no audio)"));
                    deleted += 1;
                }
            }
            None => {}
        }
    }
    (lines, merged, deleted, stack.is_empty())
}

/// Delete a leaf folder whose files are all non-audio (stale sidecar
/// leftovers — cover.jpg/artist.nfo/... — after the audio moved away).
/// ponytail: remove_dir alone only deletes EMPTY folders, so no-audio
/// folders with leftover sidecars failed silently every pass and survived
/// forever (4.8k of them). Bails when a subdirectory exists (it either
/// holds audio or was already swept bottom-up — never touch it) and when
/// hidden files remain under skip_hidden.
fn wipe_no_audio_dir(dir: &Path, skip_hidden: bool) -> bool {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return false;
    };
    // Scan everything BEFORE deleting anything: bailing mid-delete after
    // removing files would leave the folder half-wiped.
    let mut files = Vec::new();
    for e in rd.flatten() {
        if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            return false;
        }
        let name = e.file_name().to_string_lossy().to_string();
        if skip_hidden && name.starts_with('.') {
            return false;
        }
        files.push(e.path());
    }
    for p in files {
        if std::fs::remove_file(p).is_err() {
            return false;
        }
    }
    std::fs::remove_dir(dir).is_ok()
}

/// Apply a plan: create target dirs, move files and sidecars, optionally prune
/// empty source dirs. Only for `mode: apply`; dry-run never calls this.
pub fn apply_plan(root: &Path, plan: &AlbumPlan, prune: bool) -> Result<(), String> {
    let mut errors = Vec::new();
    for m in &plan.moves {
        let to_path = root.join(&m.to);
        if let Some(parent) = to_path.parent() {
            if let Err(e) = std::fs::create_dir_all(parent) {
                errors.push(format!("mkdir {}: {e}", parent.display()));
                continue;
            }
        }
        let from_path = root.join(&m.from);
        if let Err(e) = std::fs::rename(&from_path, &to_path) {
            errors.push(format!("move {} -> {}: {e}", m.from, m.to));
            continue;
        }
        // Move sidecars from the same source directory into the target dir.
        if let Some(src_dir) = from_path.parent() {
            if let Some(dst_dir) = to_path.parent() {
                for sc in &m.sidecars {
                    let _ = std::fs::rename(src_dir.join(sc), dst_dir.join(sc));
                }
            }
        }
    }
    // Move album-level sidecars (album.nfo, cover.jpg, ...) into the target dir.
    if !plan.current_dir.eq_ignore_ascii_case(&plan.target_dir) && !plan.dir_sidecars.is_empty() {
        let src_dir = root.join(&plan.current_dir);
        let dst_dir = root.join(&plan.target_dir);
        if let Err(e) = std::fs::create_dir_all(&dst_dir) {
            errors.push(format!("mkdir {}: {e}", dst_dir.display()));
        } else {
            for name in &plan.dir_sidecars {
                let from = src_dir.join(name);
                if from.exists() {
                    if let Err(e) = std::fs::rename(&from, dst_dir.join(name)) {
                        errors.push(format!("move sidecar {name}: {e}"));
                    }
                }
            }
        }
    }
    if prune {
        prune_empty_dirs(root, &plan.current_dir);
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

/// Remove the album's source directory (and empty ancestors) after moves.
fn prune_empty_dirs(root: &Path, rel: &str) {
    let mut cur = root.join(rel);
    loop {
        if !cur.is_dir() {
            break;
        }
        let Ok(mut rd) = std::fs::read_dir(&cur) else {
            break;
        };
        if rd.next().is_some() {
            break; // not empty
        }
        let _ = std::fs::remove_dir(&cur);
        let Some(parent) = cur.parent() else { break };
        if parent == root {
            break;
        }
        cur = parent.to_path_buf();
    }
}

/// Keep the compiler happy about unused import in wasm builds where tests run
/// on the host only.
#[allow(dead_code)]
fn _pathbuf_unused(_: PathBuf) {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use std::fs;

    fn tags(genre: &str, title: &str, album: &str) -> crate::tags::TrackTags {
        crate::tags::TrackTags {
            genre: genre.into(),
            title: title.into(),
            album: album.into(),
            ..Default::default()
        }
    }

    #[test]
    fn holiday_and_classical_classification() {
        // Genre-driven (authoritative).
        assert!(is_holiday(&tags("Christmas Music", "Rudolph", "")));
        assert!(is_holiday(&tags("Holiday", "Sleigh Ride", "")));
        assert!(is_classical(&tags("Classical", "Symphony No. 5", "")));
        assert!(is_classical(&tags("Opera", "Nessun Dorma", "")));
        assert!(is_classical(&tags("Baroque", "Brandenburg Concerto", "")));
        // Title/album-driven — the untagged inbox holiday corpus.
        assert!(is_holiday(&tags("", "Last Christmas", "")));
        assert!(is_holiday(&tags("", "Feliz Navidad", "")));
        assert!(is_holiday(&tags("", "Insight", "Happy Holiday")));
        assert!(is_holiday(&tags("", "O Come All Ye Faithful", "")));
        assert!(is_holiday(&tags("", "Auld Lang Syne", "New Year's Eve")));
        // Precision: bare "holiday" in a title is NOT enough (Green Day,
        // Madonna); Santana must not match "santa"; rock never reads as
        // classical from its title alone.
        assert!(!is_holiday(&tags("Rock", "Holiday", "Road")));
        assert!(!is_holiday(&tags("Latin", "Smooth", "Santana")));
        // ...but "christmas" in the title is enough even without genre.
        assert!(is_holiday(&tags("Rock", "Christmas Eve", "")));
        assert!(!is_classical(&tags("Rock", "Bohemian Rhapsody", "")));
        assert!(!is_classical(&tags("", "Symphony of Destruction", "")));
        assert!(!is_classical(&tags("", "Prelude in C", "")));
    }

    #[test]
    fn relabel_plan_repoints_moves_and_target() {
        let mut plan = GroupPlan {
            bucket: Bucket::Singles,
            target_dir: "Old Artist/Singles/Old".into(),
            moves: vec![
                FileMove {
                    from: "a/1.mp3".into(),
                    to: "Old Artist/Singles/Old/01 - One.mp3".into(),
                    sidecars: vec!["cover.jpg".into()],
                },
                FileMove {
                    from: "a/2.mp3".into(),
                    to: "Old Artist/Singles/Old/02 - Two.mp3".into(),
                    sidecars: vec![],
                },
            ],
            ..Default::default()
        };
        relabel_plan(&mut plan, "New Artist/Singles/New");
        assert_eq!(plan.target_dir, "New Artist/Singles/New");
        assert_eq!(plan.moves[0].to, "New Artist/Singles/New/01 - One.mp3");
        assert_eq!(plan.moves[1].to, "New Artist/Singles/New/02 - Two.mp3");
        assert_eq!(plan.moves[0].from, "a/1.mp3");
        assert_eq!(plan.moves[0].sidecars, vec!["cover.jpg".to_string()]);
        // Same dir: no-op, no panic.
        relabel_plan(&mut plan, "New Artist/Singles/New");
        assert_eq!(plan.moves[0].to, "New Artist/Singles/New/01 - One.mp3");
    }

    #[test]
    fn collapse_album_artist_rules() {
        let t = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        // VA marker + all tracks one real artist -> collapse.
        assert_eq!(
            collapse_album_artist("Various Artists", &t(&["Same Artist", "same artist"])),
            Some("Same Artist".into())
        );
        // Unknown + single resolved artist -> collapse.
        assert_eq!(
            collapse_album_artist("Unknown Artist", &t(&["Real"])),
            Some("Real".into())
        );
        // Missing album artist + one artist -> collapse.
        assert_eq!(
            collapse_album_artist("", &t(&["Real"])),
            Some("Real".into())
        );
        // True compilation (mixed artists) keeps the VA folder.
        assert_eq!(
            collapse_album_artist("Various Artists", &t(&["A", "B"])),
            None
        );
        // A still-placeholder track blocks the collapse.
        assert_eq!(
            collapse_album_artist("Various Artists", &t(&["Real", "Unknown Artist"])),
            None
        );
        // A real album artist is never touched.
        assert_eq!(collapse_album_artist("Real Artist", &t(&["Real Artist"])), None);
        // No track artists at all -> no guess.
        assert_eq!(collapse_album_artist("Various Artists", &t(&[])), None);
        // Other VA markers count too.
        assert_eq!(collapse_album_artist("Verschiedene Interpreten", &t(&["Real"])), Some("Real".into()));
    }

    /// Create a small library fixture on disk (tagless files, so classification
    /// uses folder/file-name fallbacks). Unique temp dir per call so parallel
    /// tests don't race.
    fn fixture(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("nd-organizer-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        for (album, files) in [
            (
                "Artist A/Album One",
                &["01 - Dream On.flac", "02 - Walk This Way.mp3"] as &[&str],
            ),
            ("Various Artists/Greatest Hits", &["01 - Hit One.flac"]),
            (
                "OST Sample/Original Soundtrack",
                &[
                    "01 - Theme.flac",
                    "02 - Credits.flac",
                    "03 - End.flac",
                ],
            ),
            ("Lone Singer/Single Song", &["01 - Only One.flac"]),
        ] {
            for f in files {
                let p = dir.join(album).join(f);
                fs::create_dir_all(p.parent().unwrap()).unwrap();
                fs::write(&p, b"not really audio").unwrap();
            }
        }
        dir
    }

    fn cfg() -> Config {
        Config::default()
    }

    #[test]
    fn discovers_all_albums() {
        let root = fixture("discover");
        let albums = discover_albums(&root);
        assert_eq!(albums.len(), 4, "expected 4 album dirs: {albums:?}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn classify_pure_rules() {
        let c = cfg();
        let info = |album: &str, artist: &str, genre: &str, tracks: usize, multi: bool| AlbumInfo {
            album: album.into(),
            album_artist: artist.into(),
            year: None,
            genre: genre.into(),
            track_count: tracks,
            distinct_artists: if multi {
                vec!["A".into(), "B".into()]
            } else {
                vec![]
            },
            recording: Recording::Studio,
            release_type: String::new(),
            description: String::new(),
            compilation: false,
            release_type_from_tag: String::new(),
            disambiguation: String::new(),
        };

        assert_eq!(
            classify(&info("OST", "X", "Soundtrack", 12, false), &c),
            Bucket::Soundtrack
        );
        assert_eq!(
            classify(&info("Album", "X", "OST", 12, false), &c),
            Bucket::Soundtrack
        );
        // "ost" matches whole genre tokens only — Post-* genres are not soundtracks.
        assert_eq!(
            classify(&info("Astronaut", "Duran Duran", "Pop; Rock; Post-Rock", 12, false), &c),
            Bucket::Normal
        );
        assert_eq!(
            classify(&info("Unknown Pleasures", "Joy Division", "Post-Punk", 10, false), &c),
            Bucket::Normal
        );
        assert_eq!(
            classify(&info("Greatest", "Various Artists", "", 20, false), &c),
            Bucket::Various
        );
        assert_eq!(
            classify(&info("Comp", "Various", "Rock", 14, false), &c),
            Bucket::Various
        );
        assert_eq!(
            classify(&info("Multi", "", "Rock", 10, true), &c),
            Bucket::Various
        );
        // Below the track threshold -> singles, even with a real artist.
        assert_eq!(
            classify(&info("Solo", "X", "Rock", 1, false), &c),
            Bucket::Singles
        );
        // A compilation flag alone never overrides a real album artist.
        let mut comp = info("Hits", "X", "Rock", 10, false);
        comp.compilation = true;
        assert_eq!(classify(&comp, &c), Bucket::Normal);
        // Genuine multi-artist soundtracks still nest under VA.
        assert_eq!(
            classify(&info("OST", "Various Artists", "Soundtrack", 10, false), &c),
            Bucket::Soundtrack
        );
        // MusicBrainz release type drives classification when classifyFromMB is on.
        let mut c2 = cfg();
        c2.classify_from_mb = true;
        let mb_info = |t: &str| AlbumInfo {
            album: "Whatever".into(),
            album_artist: "X".into(),
            year: None,
            genre: String::new(),
            track_count: 14,
            distinct_artists: vec![],
            recording: Recording::Studio,
            release_type: t.to_string(),
            description: String::new(),
            compilation: false,
            release_type_from_tag: String::new(),
            disambiguation: String::new(),
        };
        assert_eq!(classify(&mb_info("Soundtrack"), &c2), Bucket::Soundtrack);
        // MB types greatest-hits releases "Compilation" but credits the
        // primary artist - that artist keeps the album.
        assert_eq!(classify(&mb_info("Compilation"), &c2), Bucket::Normal);
        assert_eq!(classify(&mb_info("Single"), &c2), Bucket::Singles);
        assert_eq!(classify(&mb_info("Album"), &c2), Bucket::Normal);
        assert_eq!(
            classify(&info("Partial", "X", "Rock", 2, false), &c),
            Bucket::Singles
        );
        assert_eq!(
            classify(&info("Real", "X", "Rock", 12, false), &c),
            Bucket::Normal
        );
        // Incomplete-album threshold is configurable.
        let mut c2 = cfg();
        c2.incomplete_album_min_tracks = 5;
        assert_eq!(
            classify(&info("Partial", "X", "Rock", 4, false), &c2),
            Bucket::Singles
        );
        // Singles routing can be turned off entirely: singles/incomplete albums
        // stay as normal albums in their own folder.
        let mut c3 = cfg();
        c3.singles_enabled = false;
        assert_eq!(
            classify(&info("Solo", "X", "Rock", 1, false), &c3),
            Bucket::Normal
        );
        assert_eq!(
            classify(&info("Partial", "X", "Rock", 2, false), &c3),
            Bucket::Normal
        );
    }

    #[test]
    fn album_info_falls_back_to_folder_names() {
        let root = fixture("info");
        let albums = discover_albums(&root);
        let one = albums
            .iter()
            .find(|a| a.dir.ends_with("Album One"))
            .unwrap();
        let info = album_info(one);
        assert_eq!(info.album, "Album One"); // folder name fallback
        assert_eq!(info.track_count, 2);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn plan_builds_for_tagless_fixture() {
        let root = fixture("plan");
        let albums = discover_albums(&root);
        let c = cfg();
        for a in &albums {
            let p = build_plan(a, &c, &root);
            assert!(!p.target_dir.is_empty(), "target empty for {:?}", a.dir);
            if p.bucket == Bucket::Soundtrack {
                // Soundtracks nest under the various-artist root by default.
                let expect = format!("{}/{}", c.various_folder, c.soundtrack_folder);
                assert!(p.target_dir.starts_with(&expect), "{:?}", p.target_dir);
            } else {
                // Tagless albums have no artist, so singles fall back to
                // Unknown Artist - never the various-artist folder.
                assert_eq!(p.bucket, Bucket::Singles);
                assert!(
                    p.target_dir.starts_with("Unknown Artist/Singles"),
                    "{:?}",
                    p.target_dir
                );
            }
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn singles_land_under_artist_when_known() {
        let mut c = cfg();
        let info = AlbumInfo {
            album: "Crazy".into(),
            album_artist: "Beyonce".into(),
            year: None,
            genre: String::new(),
            track_count: 1,
            distinct_artists: vec![],
            recording: Recording::Studio,
            release_type: String::new(),
            description: String::new(),
            compilation: false,
            release_type_from_tag: String::new(),
            disambiguation: String::new(),
        };
        assert_eq!(
            target_album_dir(Bucket::Singles, &info, &c, "Crazy"),
            "Beyonce/Singles"
        );
        // Unknown artist: singles are never filed under Various Artists.
        let mut anon = info.clone();
        anon.album_artist = String::new();
        assert_eq!(
            target_album_dir(Bucket::Singles, &anon, &c, "Crazy"),
            "Unknown Artist/Singles"
        );
        // Live single: flat Singles dir, no per-recording folder.
        let mut live = info.clone();
        live.recording = Recording::Live;
        assert_eq!(
            target_album_dir(Bucket::Singles, &live, &c, "Crazy"),
            "Beyonce/Singles"
        );
        // Opting out restores the flat various-artist layout.
        c.singles_under_artist = false;
        assert_eq!(
            target_album_dir(Bucket::Singles, &info, &c, "Crazy"),
            "Various Artists/Singles/Beyonce"
        );
    }

    #[test]
    fn soundtrack_nesting_respects_config() {
        let root = fixture("nested");
        let albums = discover_albums(&root);
        let soundtrack = albums
            .iter()
            .find(|a| a.dir.contains("Soundtrack"))
            .unwrap();
        let mut c = cfg();
        assert!(target_album_dir(
            Bucket::Soundtrack,
            &album_info_with_nfo(soundtrack, &c, &root),
            &c,
            "Theme"
        )
        .starts_with(&format!("{}/{}", c.various_folder, c.soundtrack_folder)));
        c.nest_buckets_under_various = false;
        assert!(target_album_dir(
            Bucket::Soundtrack,
            &album_info_with_nfo(soundtrack, &c, &root),
            &c,
            "Theme"
        )
        .starts_with(&c.soundtrack_folder));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn discovery_respects_excludes() {
        let root = fixture("excl");
        let albums = discover_albums_skip(
            &root,
            true,
            &["Artist A".to_string(), "OST Sample/*".to_string()],
            0,
            0,
        );
        assert_eq!(albums.len(), 2, "expected 2 remaining albums: {albums:?}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn nfo_fills_missing_fields() {
        let root = std::env::temp_dir().join(format!("nd-organizer-nfo-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("Artist Folder")).unwrap();
        fs::write(root.join("Artist Folder/01 - Track.flac"), b"x").unwrap();
        fs::write(
            root.join("Artist Folder/album.nfo"),
            r#"<album><title>Great Album</title><albumartist>Real Artist</albumartist><year>1987</year><genre>Synthpop</genre></album>"#,
        )
        .unwrap();

        let albums = discover_albums(&root);
        assert_eq!(albums.len(), 1);
        let nfo = nfo::read_album_nfo(&root.join("Artist Folder"));
        assert!(nfo.is_some(), "read_album_nfo returned None");
        let info = album_info_with_nfo(&albums[0], &Config::default(), &root);
        assert_eq!(info.album, "Great Album");
        assert_eq!(info.album_artist, "Real Artist");
        assert_eq!(info.year, Some(1987));
        assert_eq!(info.genre, "Synthpop");

        // With no tags/nfo the folder name is the only fallback.
        let info_no_nfo = album_info(&albums[0]);
        assert_eq!(info_no_nfo.album, "Artist Folder");
        assert!(info_no_nfo.album_artist.is_empty());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn apply_moves_files_and_cleans_source() {
        let root = fixture("apply");
        let albums = discover_albums(&root);
        let c = cfg();
        let mut any_move = false;
        for a in &albums {
            let plan = build_plan(a, &c, &root);
            if !plan.moves.is_empty() {
                any_move = true;
                apply_plan(&root, &plan, true).unwrap();
            }
        }
        assert!(any_move, "fixture should produce at least one move");
        // Old album dirs must be pruned after their content moved out.
        assert!(!root.join("Artist A/Album One").exists());
        assert!(!root.join("Various Artists/Greatest Hits").exists());
        assert!(!root.join("Lone Singer/Single Song").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn render_sidecar_moves_only_matching_stem() {
        let root =
            std::env::temp_dir().join(format!("nd-organizer-sidecar-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("Album")).unwrap();
        fs::write(root.join("Album/01 - Song.flac"), b"x").unwrap();
        fs::write(root.join("Album/01 - Song.lrc"), b"x").unwrap();
        fs::write(root.join("Album/album.nfo"), b"<album/>").unwrap();
        fs::write(root.join("Album/cover.jpg"), b"x").unwrap();
        let albums = discover_albums(&root);
        assert_eq!(albums.len(), 1);
        let plan = build_plan(&albums[0], &Config::default(), &root);
        assert_eq!(plan.moves.len(), 1);
        // Track-scoped sidecar follows its stem.
        assert_eq!(plan.moves[0].sidecars, vec!["01 - Song.lrc"]);
        // Album-level sidecars move with the folder.
        assert!(plan.dir_sidecars.contains(&"album.nfo".to_string()));
        assert!(plan.dir_sidecars.contains(&"cover.jpg".to_string()));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn apply_moves_dir_sidecars() {
        let root = std::env::temp_dir().join(format!("nd-organizer-dirsc-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("Some Artist/Some Album")).unwrap();
        fs::write(root.join("Some Artist/Some Album/01 - Song.flac"), b"x").unwrap();
        fs::write(root.join("Some Artist/Some Album/album.nfo"), b"<album/>").unwrap();
        let albums = discover_albums(&root);
        let plan = build_plan(&albums[0], &Config::default(), &root);
        assert!(plan.dir_sidecars.contains(&"album.nfo".to_string()));
        apply_plan(&root, &plan, true).unwrap();
        // The nfo moved with the album and the source dir is gone.
        let target = root.join(&plan.target_dir);
        assert!(target.join("album.nfo").exists());
        assert!(!root.join("Some Artist/Some Album/album.nfo").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn apply_carries_leftover_sidecars_to_new_folder() {
        let root =
            std::env::temp_dir().join(format!("nd-organizer-lostsc-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("Old Dir")).unwrap();
        fs::write(root.join("Old Dir/01 - Song.flac"), b"x").unwrap();
        fs::write(root.join("Old Dir/folder.jpg"), b"j").unwrap();
        fs::write(root.join("Old Dir/album.sfv"), b"h").unwrap();
        fs::write(root.join("Old Dir/cd.png"), b"p").unwrap();
        let tags = TrackTags {
            album: "New Album".into(),
            album_artist: "Artist".into(),
            title: "Song".into(),
            track: Some(1),
            ..Default::default()
        };
        let files: Vec<(String, TrackTags)> =
            vec![("Old Dir/01 - Song.flac".into(), tags)];
        let plan = build_group_plan(&root, &Config::default(), &files, "Old Dir", "", None, "", None);
        assert_ne!(plan.target_dir, "Old Dir");
        apply_group_plan(&root, &plan, &Config::default()).unwrap();
        let target = root.join(&plan.target_dir);
        // Default file schema is "{albumArtist} {album} {track:02} - {title}".
        assert!(target.join("Artist New Album 01 - Song.flac").exists());
        assert!(target.join("folder.jpg").exists());
        assert!(target.join("album.sfv").exists());
        assert!(target.join("cd.png").exists());
        assert!(!root.join("Old Dir").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn merge_sidecar_twin_moves_into_audio_sibling() {
        let root = std::env::temp_dir().join(format!(
            "nd-organizer-merge-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("Artist/Good Album (2011)")).unwrap();
        fs::write(root.join("Artist/Good Album (2011)/01.flac"), b"x").unwrap();
        fs::write(root.join("Artist/Good Album (2011)/folder.jpg"), b"j").unwrap();
        fs::create_dir_all(root.join("Artist/Good Album (2011) Deluxe")).unwrap();
        fs::write(root.join("Artist/Good Album (2011) Deluxe/cd.png"), b"p").unwrap();
        fs::write(root.join("Artist/Good Album (2011) Deluxe/album.nfo"), b"<a/>").unwrap();
        fs::write(root.join("Artist/Good Album (2011) Deluxe/folder.jpg"), b"j2").unwrap();

        let orphan = root.join("Artist/Good Album (2011) Deluxe");
        let (n, dest) = merge_sidecar_twin(&orphan, false).expect("should merge");
        assert_eq!(n, 3);
        assert_eq!(dest, root.join("Artist/Good Album (2011)"));
        let album = root.join("Artist/Good Album (2011)");
        assert!(album.join("cd.png").exists());
        assert!(album.join("album.nfo").exists());
        assert!(album.join("folder.jpg").exists());
        assert!(!orphan.exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn merge_sidecar_twin_unrelated_names_left_alone() {
        let root = std::env::temp_dir().join(format!(
            "nd-organizer-merge2-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("Artist/Alpha (2000)")).unwrap();
        fs::write(root.join("Artist/Alpha (2000)/a.flac"), b"x").unwrap();
        fs::create_dir_all(root.join("Artist/Totally Different")).unwrap();
        fs::write(root.join("Artist/Totally Different/cover.jpg"), b"c").unwrap();

        assert!(merge_sidecar_twin(&root.join("Artist/Totally Different"), false).is_none());
        assert!(root.join("Artist/Totally Different/cover.jpg").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn cleanup_walk_merges_twins_across_the_whole_tree() {
        let root = std::env::temp_dir().join(format!(
            "nd-organizer-walk-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        for (artist, album) in [
            ("A Artist", "Album (2000)"),
            ("M Artist", "Plain (1999)"),
            ("Z Artist", "Album (2011)"),
        ] {
            fs::create_dir_all(root.join(format!("{artist}/{album}"))).unwrap();
            fs::write(root.join(format!("{artist}/{album}/01.flac")), b"x").unwrap();
        }
        for twin in [
            "A Artist/Album (2000) Deluxe",
            "Z Artist/Album (2011) Deluxe",
        ] {
            fs::create_dir_all(root.join(twin)).unwrap();
            fs::write(root.join(twin).join("album.nfo"), b"<a/>").unwrap();
        }

        let mut stack = vec![(String::new(), false)];
        let (lines, merged, deleted, done) =
            cleanup_walk(&root, &mut stack, false, false, false, &[], std::time::Duration::from_secs(60));
        assert!(done);
        assert_eq!(merged, 2, "both twins merged: {lines:?}");
        assert_eq!(deleted, 0);
        assert!(root.join("A Artist/Album (2000)/album.nfo").exists());
        assert!(root.join("Z Artist/Album (2011)/album.nfo").exists());
        assert!(root.join("A Artist/Album (2000)/01.flac").exists());
        assert!(!root.join("A Artist/Album (2000) Deluxe").exists());
        assert!(!root.join("Z Artist/Album (2011) Deluxe").exists());
        assert!(root.join("M Artist/Plain (1999)/01.flac").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn cleanup_walk_wipes_leaf_junk_folders_but_never_touches_audio_trees() {
        let root = std::env::temp_dir().join(format!(
            "nd-organizer-wipe-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        // Leaf junk: audio moved away, stale sidecar left behind.
        fs::create_dir_all(root.join("Artist/Old Album (1990)")).unwrap();
        fs::write(root.join("Artist/Old Album (1990)/cover.jpg"), b"c").unwrap();
        // Truly empty folder.
        fs::create_dir_all(root.join("Artist/Empty Band")).unwrap();
        // Live album: must survive.
        fs::create_dir_all(root.join("Artist/Kept (2000)")).unwrap();
        fs::write(root.join("Artist/Kept (2000)/01.flac"), b"x").unwrap();
        // No direct audio but an audio-bearing subdir: the wipe must bail —
        // wiping here would destroy the subtree (this is the inbox/2 case).
        fs::create_dir_all(root.join("Artist/Parent Junk/Kid (1995)")).unwrap();
        fs::write(root.join("Artist/Parent Junk/artist.nfo"), b"<a/>").unwrap();
        fs::write(root.join("Artist/Parent Junk/Kid (1995)/02.flac"), b"x").unwrap();
        // Hidden file + skip_hidden: folder stays.
        fs::create_dir_all(root.join("Artist/Hidden Junk")).unwrap();
        fs::write(root.join("Artist/Hidden Junk/.keep"), b"k").unwrap();

        let mut stack = vec![(String::new(), false)];
        let (lines, merged, deleted, done) = cleanup_walk(
            &root,
            &mut stack,
            false,
            true,
            true,
            &[],
            std::time::Duration::from_secs(60),
        );
        assert!(done, "{lines:?}");
        assert_eq!(merged, 0, "{lines:?}");
        assert_eq!(deleted, 2, "leaf junk + empty folder: {lines:?}");
        assert!(!root.join("Artist/Old Album (1990)").exists(), "leaf junk wiped");
        assert!(!root.join("Artist/Empty Band").exists(), "empty wiped");
        assert!(root.join("Artist/Kept (2000)/01.flac").exists());
        assert!(
            root.join("Artist/Parent Junk/artist.nfo").exists()
                && root.join("Artist/Parent Junk/Kid (1995)/02.flac").exists(),
            "dirs with subdirs are never wiped: {lines:?}"
        );
        assert!(root.join("Artist/Hidden Junk/.keep").exists(), "skip_hidden keeps it");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn force_unknown_artist_gate() {
        use crate::config::Config;
        use crate::tags::TrackTags;
        let mut cfg = Config {
            force_refingerprint_unknown_artist: true,
            ..Default::default()
        };
        // Unparseable entry counts as placeholder (same as recompute).
        assert!(force_unknown_artist(&cfg, None));
        // Placeholder artist + no mbid -> kept in the verify list.
        let ph = TrackTags {
            artist: "Unknown Artist".into(),
            ..Default::default()
        };
        assert!(force_unknown_artist(&cfg, Some(&ph)));
        // "Unless MB says it is": any mbid exempts the track.
        let mut with_mbid = ph.clone();
        with_mbid.mbid_recording = "rec-id".into();
        assert!(!force_unknown_artist(&cfg, Some(&with_mbid)));
        // Resolved artist on both fields -> never forced (an empty album_artist
        // counts as placeholder — production OR semantics, unchanged here).
        let real = TrackTags {
            artist: "Massive Attack".into(),
            album_artist: "Massive Attack".into(),
            ..Default::default()
        };
        assert!(!force_unknown_artist(&cfg, Some(&real)));
        // Gate off -> never forced.
        cfg.force_refingerprint_unknown_artist = false;
        assert!(!force_unknown_artist(&cfg, None));
    }

    #[test]
    fn cleanup_walk_resumes_across_slices_without_truncating() {
        let root = std::env::temp_dir().join(format!(
            "nd-organizer-walkr-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        for twin in ["Artist/Album (2001) Deluxe", "Later Artist/Album (2002) Deluxe"] {
            let dir = root.join(twin);
            fs::create_dir_all(dir.parent().unwrap()).unwrap();
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("cover.jpg"), b"c").unwrap();
            let album = twin.replace(" Deluxe", "");
            fs::create_dir_all(root.join(&album)).unwrap();
            fs::write(root.join(&album).join("01.flac"), b"x").unwrap();
        }

        // Budget zero: exactly one stack step per call — the walk only
        // finishes if the cursor genuinely resumes (the old up-front
        // collect had no cursor and silently dropped everything past
        // its time budget).
        let mut stack = vec![(String::new(), false)];
        let mut merged = 0usize;
        let mut calls = 0usize;
        loop {
            calls += 1;
            assert!(calls < 200, "walk must terminate");
            let (_, m, _, done) = cleanup_walk(
                &root,
                &mut stack,
                false,
                false,
                false,
                &[],
                std::time::Duration::ZERO,
            );
            merged += m;
            if done {
                break;
            }
        }
        assert!(calls > 4, "zero budget must slice the walk: {calls} calls");
        assert_eq!(merged, 2, "every slice's merges count, none lost");
        assert!(!root.join("Artist/Album (2001) Deluxe").exists());
        assert!(!root.join("Later Artist/Album (2002) Deluxe").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn norm_name_unifies_quotes_and_strips_groups() {
        assert_eq!(
            norm_name("Don’t Forget Your Roots (2011)"),
            norm_name("Don't Forget Your Roots")
        );
        assert_eq!(
            norm_name("The Secret of Us (Deluxe) (2024)"),
            norm_name("The Secret of Us")
        );
        assert!(prefix_score("Rumours (1977)", "Rumours") >= 4);
        assert_eq!(prefix_score("Alpha", "Totally Different"), 0);
    }

    #[test]
    fn prune_can_be_disabled() {
        let root =
            std::env::temp_dir().join(format!("nd-organizer-noprune-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("Some Artist/Some Album")).unwrap();
        fs::write(root.join("Some Artist/Some Album/01 - Song.flac"), b"x").unwrap();
        let albums = discover_albums(&root);
        let plan = build_plan(&albums[0], &Config::default(), &root);
        assert!(!plan.moves.is_empty());
        apply_plan(&root, &plan, false).unwrap();
        // Files moved but the now-empty source folder is left in place.
        assert!(root
            .join(&plan.target_dir)
            .join(plan.moves[0].to.rsplit('/').next().unwrap())
            .exists());
        assert!(root.join("Some Artist/Some Album").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn filename_tags_parse_common_patterns() {
        let a = tags_from_filename("01 - Pink Floyd - Breathe.flac");
        assert_eq!(a.track, Some(1));
        assert_eq!(a.artist, "Pink Floyd");
        assert_eq!(a.title, "Breathe");
        let b = tags_from_filename("03 - Song Title.mp3");
        assert_eq!(b.track, Some(3));
        assert_eq!(b.title, "Song Title");
        assert!(b.artist.is_empty());
        let c = tags_from_filename("Artist - Track.flac");
        assert!(c.track.is_none());
        assert_eq!(c.artist, "Artist");
        assert_eq!(c.title, "Track");
        let d = tags_from_filename("JustATitle.ogg");
        assert_eq!(d.title, "JustATitle");
    }

    #[test]
    fn group_plan_year_falls_back_to_mb_date_and_strips_empty_parens() {
        use crate::tags::TrackTags;
        let root = std::env::temp_dir().join(format!("nd-organizer-year-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("Album")).unwrap();
        for n in ["01 - Song.flac", "02 - Song.flac", "03 - Song.flac"] {
            fs::write(root.join("Album").join(n), b"x").unwrap();
        }
        let t = |year: Option<u32>, track: u32| TrackTags {
            album_artist: "Artist".into(),
            album: "Album".into(),
            title: "Song".into(),
            track: Some(track),
            year,
            ..Default::default()
        };
        // 3 files with distinct track numbers (so they are not duplicates):
        // a full album, so the (year) folder rendering under test is
        // exercised (smaller groups would classify as Singles).
        let files: Vec<(String, TrackTags)> = ["01", "02", "03"]
            .iter()
            .enumerate()
            .map(|(i, n)| (format!("Album/{n} - Song.flac"), t(None, i as u32 + 1)))
            .collect();
        // Missing tag year -> MB release date fills it: "(1991)".
        let plan = build_group_plan(
            &root,
            &Config::default(),
            &files,
            "Album",
            "",
            Some("1991-09-12"),
            "",
            None,
        );
        assert!(plan.target_dir.ends_with("Album (1991)"), "{}", plan.target_dir);
        // No tag year and no MB date -> empty parens are stripped.
        let plan = build_group_plan(&root, &Config::default(), &files, "Album", "", None, "", None);
        assert!(plan.target_dir.ends_with("Album"), "{}", plan.target_dir);
        assert!(!plan.target_dir.contains("()"), "{}", plan.target_dir);
        // Year 0 in tags is invalid -> MB date wins.
        let files0: Vec<(String, TrackTags)> = ["01", "02", "03"]
            .iter()
            .enumerate()
            .map(|(i, n)| (format!("Album/{n} - Song.flac"), t(Some(0), i as u32 + 1)))
            .collect();
        let plan = build_group_plan(
            &root,
            &Config::default(),
            &files0,
            "Album",
            "",
            Some("2003"),
            "",
            None,
        );
        assert!(plan.target_dir.ends_with("Album (2003)"), "{}", plan.target_dir);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn group_plan_year_falls_back_to_existing_nfo() {
        let root =
            std::env::temp_dir().join(format!("nd-organizer-nfoyear-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("Renegades")).unwrap();
        // The NFO an earlier enrich pass wrote carries the year the tags lack.
        fs::write(
            root.join("Renegades/album.nfo"),
            "<?xml version=\"1.0\"?><album><title>Renegades</title><year>2000</year></album>",
        )
        .unwrap();
        let t = |n: u32| TrackTags {
            album_artist: "Rage Against the Machine".into(),
            album: "Renegades".into(),
            title: "Song".into(),
            track: Some(n),
            year: None,
            ..Default::default()
        };
        let files: Vec<(String, TrackTags)> = ["01", "02", "03"]
            .iter()
            .enumerate()
            .map(|(i, n)| (format!("Renegades/{n} - Song.mp3"), t(i as u32 + 1)))
            .collect();
        let plan = build_group_plan(&root, &Config::default(), &files, "Renegades", "", None, "", None);
        assert!(plan.target_dir.contains("(2000)"), "{}", plan.target_dir);
        // read_nfo off -> NFO ignored, no year.
        let cfg = Config {
            read_nfo: false,
            ..Default::default()
        };
        let plan = build_group_plan(&root, &cfg, &files, "Renegades", "", None, "", None);
        assert!(!plan.target_dir.contains("(2000)"), "{}", plan.target_dir);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn group_plan_year_falls_back_to_nfo_releasedate() {
        let root =
            std::env::temp_dir().join(format!("nd-organizer-ndreleasedate-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("Renegades")).unwrap();
        // Real-world NFOs often only carry <releasedate>, never <year>.
        fs::write(
            root.join("Renegades/album.nfo"),
            "<?xml version=\"1.0\"?><album><title>Renegades</title><releasedate>11/28/2000</releasedate></album>",
        )
        .unwrap();
        let t = |n: u32| TrackTags {
            album_artist: "Rage Against the Machine".into(),
            album: "Renegades".into(),
            title: "Song".into(),
            track: Some(n),
            year: None,
            ..Default::default()
        };
        let files: Vec<(String, TrackTags)> = ["01", "02", "03"]
            .iter()
            .enumerate()
            .map(|(i, n)| (format!("Renegades/{n} - Song.mp3"), t(i as u32 + 1)))
            .collect();
        let plan = build_group_plan(&root, &Config::default(), &files, "Renegades", "", None, "", None);
        assert!(plan.target_dir.contains("(2000)"), "{}", plan.target_dir);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn group_plan_adopts_existing_year_sibling() {
        let root =
            std::env::temp_dir().join(format!("nd-organizer-adoptyear-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        // Yearless twin + year'd twin beside it, no year source anywhere:
        // the yearless group must plan into the year'd folder, not stay put.
        fs::create_dir_all(root.join("Artist/Renegades")).unwrap();
        fs::create_dir_all(root.join("Artist/Renegades (2000)")).unwrap();
        let t = |n: u32| TrackTags {
            album_artist: "Artist".into(),
            album: "Renegades".into(),
            title: "Song".into(),
            track: Some(n),
            year: None,
            ..Default::default()
        };
        let files: Vec<(String, TrackTags)> = ["01", "02", "03"]
            .iter()
            .enumerate()
            .map(|(i, n)| (format!("Artist/Renegades/{n} - Song.mp3"), t(i as u32 + 1)))
            .collect();
        let plan = build_group_plan(&root, &Config::default(), &files, "Renegades", "", None, "", None);
        assert_eq!(plan.target_dir, "Artist/Renegades (2000)");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn group_plan_yeared_group_not_drained_to_yearless_sibling() {
        let root =
            std::env::temp_dir().join(format!("nd-organizer-nodrain-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        // Year'd current dir + no year source: rendered target is yearless and
        // exists - the plan must stay in the year'd folder, not drain into it.
        fs::create_dir_all(root.join("Artist/Renegades")).unwrap();
        fs::create_dir_all(root.join("Artist/Renegades (2000)")).unwrap();
        let t = |n: u32| TrackTags {
            album_artist: "Artist".into(),
            album: "Renegades".into(),
            title: "Song".into(),
            track: Some(n),
            year: None,
            ..Default::default()
        };
        let files: Vec<(String, TrackTags)> = ["01", "02", "03"]
            .iter()
            .enumerate()
            .map(|(i, n)| {
                (
                    format!("Artist/Renegades (2000)/{n} - Song.flac"),
                    t(i as u32 + 1),
                )
            })
            .collect();
        let plan = build_group_plan(&root, &Config::default(), &files, "Renegades", "", None, "", None);
        assert_eq!(plan.target_dir, "Artist/Renegades (2000)");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn group_plan_ambiguous_year_siblings_not_adopted() {
        let root =
            std::env::temp_dir().join(format!("nd-organizer-ambigyear-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        // Two year'd variants: ambiguous, leave the rendered target alone.
        fs::create_dir_all(root.join("Artist/Renegades")).unwrap();
        fs::create_dir_all(root.join("Artist/Renegades (1999)")).unwrap();
        fs::create_dir_all(root.join("Artist/Renegades (2000)")).unwrap();
        let t = |n: u32| TrackTags {
            album_artist: "Artist".into(),
            album: "Renegades".into(),
            title: "Song".into(),
            track: Some(n),
            year: None,
            ..Default::default()
        };
        let files: Vec<(String, TrackTags)> = ["01", "02", "03"]
            .iter()
            .enumerate()
            .map(|(i, n)| (format!("Artist/Renegades/{n} - Song.mp3"), t(i as u32 + 1)))
            .collect();
        let plan = build_group_plan(&root, &Config::default(), &files, "Renegades", "", None, "", None);
        assert_eq!(plan.target_dir, "Artist/Renegades");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn group_plan_disambiguation_renders_and_strips_empty() {
        let root =
            std::env::temp_dir().join(format!("nd-organizer-disamb-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("Album")).unwrap();
        let t = |n: u32| TrackTags {
            album_artist: "Artist".into(),
            album: "Album".into(),
            title: "Song".into(),
            track: Some(n),
            year: Some(2026),
            ..Default::default()
        };
        let files: Vec<(String, TrackTags)> = ["01", "02", "03"]
            .iter()
            .enumerate()
            .map(|(i, n)| (format!("Album/{n} - Song.flac"), t(i as u32 + 1)))
            .collect();
        let plan = build_group_plan(
            &root, &Config::default(), &files, "Album", "", None, "deluxe edition",
            None,
        );
        assert!(plan.target_dir.contains("(deluxe edition)"), "{}", plan.target_dir);
        // No disambiguation -> the " ()" group is stripped.
        let plan = build_group_plan(&root, &Config::default(), &files, "Album", "", None, "", None);
        assert!(!plan.target_dir.contains("()"), "{}", plan.target_dir);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn parse_file_artist_patterns() {
        // Plain "Artist - Title".
        assert_eq!(parse_file_artist("Rihanna - Umbrella.flac").as_deref(), Some("Rihanna"));
        // Feat act kept (the real-world Now-compilation name).
        assert_eq!(
            parse_file_artist(
                "Rihanna Feat. Drake Now That's What I Call Music, Vol. 78 Disc 2 04 - Rihann.flac"
            )
            .as_deref(),
            Some("Rihanna Feat. Drake")
        );
        // Dash form with feat.
        assert_eq!(
            parse_file_artist("Jay-Z feat. Alicia Keys - Empire State of Mind.mp3").as_deref(),
            Some("Jay-Z feat. Alicia Keys")
        );
        // Leading track number is a track, not an artist.
        assert_eq!(parse_file_artist("01 - Dream On.flac"), None);
        assert_eq!(parse_file_artist("01 Dream On.flac"), None);
        // Placeholders rejected.
        assert_eq!(parse_file_artist("Unknown Artist - Song.flac"), None);
        assert_eq!(parse_file_artist("Various Artists - Song.flac"), None);
        // No dash: first word only.
        assert_eq!(
            parse_file_artist("Metallica ...And Justice for All 01 - Blackened.flac").as_deref(),
            Some("Metallica")
        );
    }

    #[test]
    fn strip_render_artifacts_spares_real_names() {
        // Rendered-name pollution is stripped...
        assert_eq!(
            strip_render_artifacts("Olivia Rodrigo Singles (1994) 03"),
            "Olivia Rodrigo Singles"
        );
        assert_eq!(
            strip_render_artifacts("02. Tina Turner Singles (1994)"),
            "Tina Turner Singles"
        );
        assert_eq!(
            strip_render_artifacts("Queen Singles (1992) 07 Singles (1994)"),
            "Queen Singles (1992) 07 Singles"
        );
        // ...but real artist names are never touched.
        assert_eq!(strip_render_artifacts("Sum 41"), "Sum 41");
        assert_eq!(strip_render_artifacts("Maroon 5"), "Maroon 5");
        assert_eq!(strip_render_artifacts("The 1975"), "The 1975");
        assert_eq!(strip_render_artifacts("blink-182"), "blink-182");
        assert_eq!(strip_render_artifacts("2 Chainz"), "2 Chainz");
        assert_eq!(strip_render_artifacts("2Pac"), "2Pac");
        assert_eq!(strip_render_artifacts("UB40"), "UB40");
    }

    #[test]
    fn repair_artist_strips_render_suffixes() {
        // Album + folder-hint suffixes fall away after artifact stripping.
        assert_eq!(
            repair_artist("Olivia Rodrigo Singles (1994) 03", "Singles (1994)", ""),
            "Olivia Rodrigo"
        );
        assert_eq!(
            repair_artist("Olivia Rodrigo Singles (1994) 03", "", "Singles"),
            "Olivia Rodrigo"
        );
        assert_eq!(
            repair_artist(
                "Queen Singles (1992) 07 Singles (1994)",
                "Singles (1994)",
                "Singles"
            ),
            "Queen"
        );
        // Clean artists, equals and placeholders are left alone.
        assert_eq!(repair_artist("Olivia Rodrigo", "SOUR", "Singles"), "Olivia Rodrigo");
        assert_eq!(repair_artist("Singles", "Singles", ""), "Singles");
        assert_eq!(repair_artist("Sum 41", "", ""), "Sum 41");
        assert_eq!(repair_artist("Various Artists", "Compilation", ""), "Various Artists");
        assert_eq!(repair_artist("Unknown Artist", "", "Singles"), "Unknown Artist");
        assert_eq!(repair_artist("", "Singles", "Singles"), "");
    }

    #[test]
    fn tags_from_filename_repairs_rendered_artist() {
        // The live pollution shape: the Lidarr-format file name re-ingested
        // as artist when tags are missing.
        let t = tags_from_filename("inbox/Olivia Rodrigo Singles (1994) 03 - Good 4 U.mp3");
        assert_eq!(t.artist, "Olivia Rodrigo Singles");
        assert_eq!(t.title, "Good 4 U");
        // Folder hint strips the album word in the index pass itself.
        let t = tags_from_filename(
            "Olivia Rodrigo Singles (1994) 03/Singles/Olivia Rodrigo Singles (1994) 03 - Good 4 U.mp3",
        );
        assert_eq!(t.artist, "Olivia Rodrigo");
        // Ordinary names are untouched.
        let t = tags_from_filename("01 - Pink Floyd - Breathe.flac");
        assert_eq!(t.artist, "Pink Floyd");
        assert_eq!(t.track, Some(1));
    }

    #[test]
    fn group_plan_repairs_polluted_artist_to_artist_singles() {
        let root =
            std::env::temp_dir().join(format!("nd-organizer-repair-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        // The shape seen live: artist rendered as "Olivia Rodrigo Singles
        // (1994) 03", file inside .../Singles/ — the plan must route to
        // Olivia Rodrigo/Singles, not keep the polluted artist folder.
        fs::create_dir_all(root.join("Olivia Rodrigo Singles (1994) 03/Singles")).unwrap();
        let files: Vec<(String, TrackTags)> = vec![(
            "Olivia Rodrigo Singles (1994) 03/Singles/Good 4 U.mp3".to_string(),
            TrackTags {
                artist: "Olivia Rodrigo Singles (1994) 03".into(),
                title: "Good 4 U".into(),
                ..Default::default()
            },
        )];
        let plan = build_group_plan(
            &root,
            &Config::default(),
            &files,
            "Olivia Rodrigo Singles (1994) 03/Singles",
            "",
            None,
            "",
            None,
        );
        assert_eq!(
            plan.target_dir, "Olivia Rodrigo/Singles",
            "{:?}",
            plan.target_dir
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn filler_detection_whole_words_only() {
        let kws = vec![
            "intro".to_string(),
            "outro".to_string(),
            "interlude".to_string(),
        ];
        assert!(is_filler("Intro", &kws));
        assert!(is_filler("Interlude (Live)", &kws));
        assert!(is_filler("The Outro", &kws));
        assert!(is_filler("1. Interlude", &kws));
        assert!(!is_filler("Introspection", &kws));
        assert!(!is_filler("Main Song", &kws));
        assert!(!is_filler("", &kws));
    }

    #[test]
    fn filler_tracks_are_reported_but_not_moved() {
        use crate::tags::TrackTags;
        let root = std::env::temp_dir().join(format!("nd-organizer-filler-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("Album")).unwrap();
        fs::write(root.join("Album/01 - Intro.flac"), b"x").unwrap();
        fs::write(root.join("Album/02 - Real Song.flac"), b"x").unwrap();
        let t1 = TrackTags {
            album_artist: "Artist".into(),
            album: "Album".into(),
            title: "Intro".into(),
            track: Some(1),
            ..Default::default()
        };
        let mut t2 = t1.clone();
        t2.title = "Real Song".into();
        t2.track = Some(2);
        let files = vec![
            ("Album/01 - Intro.flac".to_string(), t1),
            ("Album/02 - Real Song.flac".to_string(), t2),
        ];
        let plan = build_group_plan(&root, &Config::default(), &files, "Album", "", None, "", None);
        assert_eq!(plan.fillers.len(), 1);
        assert!(plan.fillers[0].contains("01 - Intro.flac"));
        // Albums stay whole: no subfolder routing, every file moves to album root.
        assert!(plan.moves.iter().all(|m| !m.to.contains("_filler")));
        assert!(plan
            .moves
            .iter()
            .any(|m| m.to.ends_with("02 - Real Song.flac")));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn groups_scattered_files_by_album_metadata() {
        use crate::tags::TrackTags;
        let t = |artist: &str, album: &str, track: u32| TrackTags {
            album_artist: artist.into(),
            album: album.into(),
            artist: artist.into(),
            track: Some(track),
            ..Default::default()
        };
        let entries = vec![
            (
                "Scattered/A/01 - Song.flac".to_string(),
                t("Artist X", "Great Album", 1),
            ),
            (
                "Elsewhere/B/02 - Song.flac".to_string(),
                t("Artist X", "Great Album", 2),
            ),
            (
                "Scattered/A/01 - Solo.flac".to_string(),
                t("Artist Y", "Solo EP", 1),
            ),
            ("NOMETA/song.flac".to_string(), TrackTags::default()),
        ];
        let groups = group_entries(&entries);
        // The two scattered files with identical album metadata group together.
        assert!(groups.iter().any(|g| g.len() == 2
            && g.contains(&"Scattered/A/01 - Song.flac".to_string())
            && g.contains(&"Elsewhere/B/02 - Song.flac".to_string())));
        // No-metadata file falls back to its folder group.
        assert!(groups
            .iter()
            .any(|g| g.len() == 1 && g[0] == "NOMETA/song.flac"));
    }

    #[test]
    fn group_plan_detects_duplicates_by_track_number() {
        use crate::tags::TrackTags;
        let root = std::env::temp_dir().join(format!("nd-organizer-dupe-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("A")).unwrap();
        fs::create_dir_all(root.join("B")).unwrap();
        // Same track 3, same album, two IDENTICAL-size files (100% same content).
        fs::write(root.join("A/03 - Song.flac"), b"same-bytes-here").unwrap();
        fs::write(root.join("B/03 - Song.flac"), b"same-bytes-here").unwrap();
        let t1 = TrackTags {
            album_artist: "X".into(),
            album: "Album".into(),
            title: "Song".into(),
            track: Some(3),
            ..Default::default()
        };
        let files = vec![
            ("A/03 - Song.flac".to_string(), t1.clone()),
            ("B/03 - Song.flac".to_string(), t1),
        ];
        let plan = build_group_plan(&root, &Config::default(), &files, "Album", "", None, "", None);
        assert_eq!(plan.duplicates.len(), 1, "one duplicate pair");
        // Winner is the first file; the loser routes to the artist's Singles folder.
        assert_eq!(plan.duplicates[0].winner, "A/03 - Song.flac");
        assert_eq!(plan.duplicates[0].loser, "B/03 - Song.flac");
        assert!(
            plan.duplicates[0].target.starts_with("X/Singles/"),
            "target: {}",
            plan.duplicates[0].target
        );
        // FileSchema naming (not the raw stem): the loser reads like a single.
        assert_eq!(plan.duplicates[0].target, "X/Singles/X Album 03 - Song.flac");
        // Only the winner is moved into the album.
        assert_eq!(plan.moves.len(), 1);
        assert_eq!(plan.moves[0].from, "A/03 - Song.flac");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn different_sizes_route_extra_copies_to_singles() {
        use crate::tags::TrackTags;
        let root = std::env::temp_dir().join(format!("nd-organizer-ndupe-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("A")).unwrap();
        fs::create_dir_all(root.join("B")).unwrap();
        // Same track, same album, but DIFFERENT sizes (e.g. different quality):
        // the larger copy stays in the album, the smaller one goes to Singles.
        fs::write(root.join("A/03 - Song.flac"), b"small").unwrap();
        fs::write(root.join("B/03 - Song.flac"), b"large-bytes-here").unwrap();
        let t1 = TrackTags {
            album_artist: "X".into(),
            album: "Album".into(),
            title: "Song".into(),
            track: Some(3),
            ..Default::default()
        };
        let files = vec![
            ("A/03 - Song.flac".to_string(), t1.clone()),
            ("B/03 - Song.flac".to_string(), t1),
        ];
        let plan = build_group_plan(&root, &Config::default(), &files, "Album", "", None, "", None);
        // Spec: extra copies of the same song route to Singles even when the
        // sizes differ (they used to stay behind and collide on the target
        // filename instead).
        assert_eq!(plan.duplicates.len(), 1, "extra copy routes to singles");
        assert_eq!(plan.duplicates[0].loser, "A/03 - Song.flac");
        assert!(plan.duplicates[0].winner.ends_with("B/03 - Song.flac"));
        // Winner moves to the album target; loser gets its own singles name —
        // no target collision remains.
        assert_eq!(plan.moves.len(), 1);
        assert_eq!(plan.moves[0].from, "B/03 - Song.flac");
        assert!(plan.skipped.is_empty(), "{:?}", plan.skipped);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn various_marker_accepts_wrapped_forms() {
        assert!(is_various_marker("Various Artists"));
        assert!(is_various_marker("[Various Artists]"));
        assert!(is_various_marker("(VA)"));
        assert!(is_various_marker("{v/a}"));
        assert!(!is_various_marker("Radiohead"));
        assert!(!is_various_marker("[Radiohead]"));
    }

    #[test]
    fn group_plan_leftovers_from_mb_tracklist() {
        use crate::tags::TrackTags;
        let root =
            std::env::temp_dir().join(format!("nd-organizer-lootrack-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("inbox")).unwrap();
        for n in ["01 - Alpha", "02 - Beta", "03 - Gamma", "10 - Delta"] {
            fs::write(root.join(format!("inbox/{n}.flac")), n).unwrap();
        }
        let mk = |track: Option<u32>, title: &str| TrackTags {
            album_artist: "Artist".into(),
            album: "Album".into(),
            title: title.into(),
            track,
            ..Default::default()
        };
        let files = vec![
            ("inbox/01 - Alpha.flac".into(), mk(Some(1), "Alpha")),
            ("inbox/02 - Beta.flac".into(), mk(Some(2), "Beta")),
            ("inbox/03 - Gamma.flac".into(), mk(Some(3), "Gamma")),
            ("inbox/10 - Delta.flac".into(), mk(None, "Delta")),
        ];
        let tracks = vec![
            MbTrack { title: "Alpha".into(), number: Some(1), ..Default::default() },
            MbTrack { title: "Beta".into(), number: Some(2), ..Default::default() },
        ];
        // Majority (2/4 match) → Gamma (track#+title, matches nothing) is a
        // leftover; Delta has no track number so it is never routed out.
        let plan = build_group_plan(&root, &Config::default(), &files, "inbox", "", None, "", Some(&tracks));
        assert_eq!(plan.leftovers, vec!["inbox/03 - Gamma.flac".to_string()]);
        assert_eq!(plan.moves.len(), 4);
        let lo = plan
            .moves
            .iter()
            .find(|m| m.from.contains("Gamma"))
            .expect("leftover is moved");
        assert_eq!(lo.to, "Artist/Singles/Artist Album 03 - Gamma.flac");
        assert!(plan
            .moves
            .iter()
            .any(|m| m.from.contains("Delta") && !m.to.contains("/Singles/")));

        // No tracklist → plain current behavior.
        let plan2 = build_group_plan(&root, &Config::default(), &files, "inbox", "", None, "", None);
        assert!(plan2.leftovers.is_empty());
        assert_eq!(plan2.moves.len(), 4);

        // Minority match (1/4) → majority guard falls back: a tracklist that
        // doesn't look like this album routes nobody.
        let few = vec![MbTrack { title: "Alpha".into(), number: Some(1), ..Default::default() }];
        let plan3 = build_group_plan(&root, &Config::default(), &files, "inbox", "", None, "", Some(&few));
        assert!(plan3.leftovers.is_empty(), "minority → fallback");
        assert_eq!(plan3.moves.len(), 4);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn leftover_match_by_recording_mbid_or_title_spares_file() {
        use crate::tags::TrackTags;
        let root =
            std::env::temp_dir().join(format!("nd-organizer-lomatch-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("inbox")).unwrap();
        fs::write(root.join("inbox/09 - Renamed.flac"), b"aaaaaaaaaa").unwrap();
        fs::write(root.join("inbox/misc.flac"), b"bbbbbbbbbb").unwrap();
        fs::write(root.join("inbox/05 - Alpha.flac"), b"cccccccccc").unwrap();
        let files = vec![
            (
                "inbox/09 - Renamed.flac".to_string(),
                TrackTags {
                    album_artist: "Artist".into(),
                    album: "Album".into(),
                    title: "Totally Wrong".into(),
                    track: Some(9),
                    mbid_recording: "REC-1".into(),
                    ..Default::default()
                },
            ),
            (
                "inbox/misc.flac".to_string(),
                TrackTags {
                    album_artist: "Artist".into(),
                    album: "Album".into(),
                    title: "Beta".into(),
                    track: None,
                    ..Default::default()
                },
            ),
            (
                "inbox/05 - Alpha.flac".to_string(),
                TrackTags {
                    album_artist: "Artist".into(),
                    album: "Album".into(),
                    title: "Alpha".into(),
                    track: Some(5),
                    ..Default::default()
                },
            ),
        ];
        let tracks = vec![
            MbTrack { title: "Alpha".into(), number: Some(1), recording_mbid: "REC-1".into(), ..Default::default() },
            MbTrack { title: "Beta".into(), number: Some(2), ..Default::default() },
        ];
        // File 1 fits via recording MBID (title and track number both wrong);
        // files 2 and 3 fit via title (one has no track number, one a wrong
        // one). Nobody is routed out — and the group is a Normal bucket
        // (3 files), so its target is the album folder, not Singles.
        let plan = build_group_plan(&root, &Config::default(), &files, "inbox", "", None, "", Some(&tracks));
        assert_eq!(plan.bucket, Bucket::Normal);
        assert!(plan.leftovers.is_empty());
        assert_eq!(plan.moves.len(), 3);
        assert!(!plan.moves.iter().any(|m| m.to.contains("/Singles/")));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn leftover_same_name_collision_disambiguates() {
        use crate::tags::TrackTags;
        let root =
            std::env::temp_dir().join(format!("nd-organizer-loocol-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("A")).unwrap();
        fs::create_dir_all(root.join("B")).unwrap();
        // Same rendered name, different sizes: the duplicate rule now routes
        // the smaller copy to Singles first, and the larger copy is a leftover
        // (not on the tracklist) that also lands in Singles — both end up
        // there without ever colliding on one target name.
        fs::write(root.join("A/01 - Alpha.flac"), b"a").unwrap();
        fs::write(root.join("B/02 - Beta.flac"), b"bb").unwrap();
        fs::write(root.join("A/03 - Gamma.flac"), b"xx").unwrap();
        fs::write(root.join("B/03 - Gamma.flac"), b"yyy").unwrap();
        let mk = |track: u32, title: &str| TrackTags {
            album_artist: "Artist".into(),
            album: "Album".into(),
            title: title.into(),
            track: Some(track),
            ..Default::default()
        };
        let files = vec![
            ("A/01 - Alpha.flac".into(), mk(1, "Alpha")),
            ("B/02 - Beta.flac".into(), mk(2, "Beta")),
            ("A/03 - Gamma.flac".into(), mk(3, "Gamma")),
            ("B/03 - Gamma.flac".into(), mk(3, "Gamma")),
        ];
        let tracks = vec![
            MbTrack { title: "Alpha".into(), number: Some(1), ..Default::default() },
            MbTrack { title: "Beta".into(), number: Some(2), ..Default::default() },
        ];
        let plan = build_group_plan(&root, &Config::default(), &files, "A", "", None, "", Some(&tracks));
        // Duplicate rule fires first (same album/title/track, different
        // sizes): smaller copy A is the duplicate loser, larger copy B is the
        // only leftover (not on the MB tracklist).
        assert_eq!(plan.duplicates.len(), 1, "{:?}", plan.duplicates);
        assert_eq!(plan.duplicates[0].loser, "A/03 - Gamma.flac");
        assert_eq!(plan.leftovers.len(), 1, "{:?}", plan.leftovers);
        assert_eq!(plan.leftovers[0], "B/03 - Gamma.flac");
        // Both end in Singles: the duplicate claims the clean name first, the
        // leftover gets the disambiguated one — no collision either way.
        assert_eq!(
            plan.duplicates[0].target,
            "Artist/Singles/Artist Album 03 - Gamma.flac"
        );
        let tos: Vec<&str> = plan
            .moves
            .iter()
            .filter(|m| m.to.contains("/Singles/"))
            .map(|m| m.to.as_str())
            .collect();
        assert_eq!(tos, vec!["Artist/Singles/Artist Album 03 - Gamma (from Album).flac"]);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn tracklist_split_skipped_for_singles_bucket() {
        use crate::tags::TrackTags;
        let root =
            std::env::temp_dir().join(format!("nd-organizer-lobucket-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("inbox")).unwrap();
        fs::write(root.join("inbox/01 - Alpha.flac"), b"a").unwrap();
        fs::write(root.join("inbox/02 - Beta.flac"), b"bb").unwrap();
        let mk = |track: u32, title: &str| TrackTags {
            album_artist: "Artist".into(),
            album: "Album".into(),
            title: title.into(),
            track: Some(track),
            ..Default::default()
        };
        let files = vec![
            ("inbox/01 - Alpha.flac".into(), mk(1, "Alpha")),
            ("inbox/02 - Beta.flac".into(), mk(2, "Beta")),
        ];
        // 2 files < incompleteAlbumMinTracks (3) → Singles bucket: the whole
        // group already lives in Singles, so there is nothing to split.
        let tracks = vec![MbTrack { title: "Alpha".into(), number: Some(1), ..Default::default() }];
        let plan = build_group_plan(&root, &Config::default(), &files, "inbox", "", None, "", Some(&tracks));
        assert_eq!(plan.bucket, Bucket::Singles);
        assert!(plan.leftovers.is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn group_plan_moves_all_files_to_one_target() {
        use crate::tags::TrackTags;
        let root = std::env::temp_dir().join(format!("nd-organizer-gmove-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("One")).unwrap();
        fs::create_dir_all(root.join("Two")).unwrap();
        fs::write(root.join("One/1.flac"), b"x").unwrap();
        fs::write(root.join("Two/2.flac"), b"x").unwrap();
        let tags = TrackTags {
            album_artist: "Artist".into(),
            album: "Album".into(),
            track: Some(1),
            ..Default::default()
        };
        let mut tags2 = tags.clone();
        tags2.track = Some(2);
        let files = vec![
            ("One/1.flac".to_string(), tags),
            ("Two/2.flac".to_string(), tags2),
        ];
        let plan = build_group_plan(&root, &Config::default(), &files, "Album", "", None, "", None);
        assert_eq!(plan.moves.len(), 2);
        // Both land in the same target album dir.
        assert!(plan
            .moves
            .iter()
            .all(|m| m.to.starts_with(&plan.target_dir)));
        apply_group_plan(&root, &plan, &Config::default()).unwrap();
        let target = root.join(&plan.target_dir);
        let files_after = std::fs::read_dir(&target)
            .unwrap()
            .flatten()
            .filter(|e| e.file_type().map(|t| t.is_file()).unwrap_or(false))
            .count();
        assert_eq!(files_after, 2, "both files moved into the target dir");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn apply_group_plan_to_lands_files_in_dest_library() {
        let base = std::env::temp_dir().join(format!("nd-organizer-xlib-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let root = base.join("src");
        let dest = base.join("dest");
        fs::create_dir_all(root.join("inbox")).unwrap();
        fs::create_dir_all(&dest).unwrap();
        fs::write(root.join("inbox/track.mp3"), b"x").unwrap();
        let plan = GroupPlan {
            bucket: Bucket::Singles,
            target_dir: "Artist/Singles".into(),
            moves: vec![FileMove {
                from: "inbox/track.mp3".to_string(),
                to: "Artist/Singles/track.mp3".to_string(),
                sidecars: Vec::new(),
            }],
            ..Default::default()
        };
        apply_group_plan_to(&root, &dest, &plan, &Config::default()).unwrap();
        assert!(
            dest.join("Artist/Singles/track.mp3").exists(),
            "file must land in the destination library"
        );
        assert!(!root.join("Artist/Singles/track.mp3").exists());
        assert!(!root.join("inbox/track.mp3").exists(), "source gone");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn emptied_artist_folder_with_leftovers_is_wiped_after_the_move() {
        // The "2 Chainz" case: the last album moves out, junk (cover.jpg)
        // keeps the folder non-empty, and plain remove_dir never fires - the
        // post-move chain must wipe the junk AND the emptied artist dir,
        // while never touching the root or a sibling that still has audio.
        let root =
            std::env::temp_dir().join(format!("nd-organizer-chainwipe-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("Artist A/Album (2000)")).unwrap();
        fs::write(root.join("Artist A/Album (2000)/01 - Song.flac"), b"x").unwrap();
        fs::write(root.join("Artist A/cover.jpg"), b"j").unwrap();
        fs::create_dir_all(root.join("Artist B")).unwrap();
        fs::write(root.join("Artist B/keep.flac"), b"x").unwrap();
        let tags = TrackTags {
            album: "New Album".into(),
            album_artist: "Other Artist".into(),
            title: "Song".into(),
            track: Some(1),
            ..Default::default()
        };
        let files: Vec<(String, TrackTags)> =
            vec![("Artist A/Album (2000)/01 - Song.flac".into(), tags)];
        let plan = build_group_plan(
            &root,
            &Config::default(),
            &files,
            "Artist A/Album (2000)",
            "",
            None,
            "",
            None,
        );
        apply_group_plan(&root, &plan, &Config::default()).unwrap();
        assert!(
            !root.join("Artist A").exists(),
            "emptied artist dir (junk included) must be wiped with the move"
        );
        assert!(root.exists(), "library root must never be wiped");
        assert!(
            root.join("Artist B/keep.flac").exists(),
            "sibling with audio must survive"
        );
        let _ = fs::remove_dir_all(&root);
    }
}
