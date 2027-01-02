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
pub(super) const SIDECAR_EXTS: &[&str] = &["lrc", "jpg", "jpeg", "png", "nfo", "cue", "sfv", "log"];

/// Album-level files that always move with the folder (not tied to a track stem).
pub(super) const DIR_SIDECARS: &[&str] = &[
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

pub(super) fn sanitize_opts(cfg: &Config) -> SanitizeOptions {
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
pub(super) fn has_year_group(s: &str) -> bool {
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
    "chanukah",
    "kwanzaa",
    "navidad",
    "seasonal",
    "winter holiday",
    "christmas music",
    "christmas/holiday",
    "noel",
    "noël",
    "carol",
    "weihnachten",
    "jul",
];

/// Title/album phrases for untagged holiday music. Curated: bare "holiday"
/// excluded (Green Day/Madonna), bare "noel" excluded (Noel Gallagher) — the
/// specific phrases below carry the meaning safely.
const HOLIDAY_TEXT: &[&str] = &[
    "christmas",
    "xmas",
    "x-mas",
    "x'mas",
    "silent night",
    "holy night",
    "o holy night",
    "jingle",
    "sleigh",
    "rudolph",
    "run rudolph",
    "frosty",
    "mistletoe",
    "winter wonderland",
    "feliz navidad",
    "auld lang syne",
    "happy new year",
    "deck the halls",
    "drummer boy",
    "o come",
    "adeste fideles",
    "let it snow",
    "white christmas",
    "blue christmas",
    "last christmas",
    "merry christmas",
    "happy christmas",
    "christmas tree",
    "christmas eve",
    "christmas time",
    "christmas song",
    "all i want for christmas",
    "driving home for christmas",
    "step into christmas",
    "do they know it's christmas",
    "fairytale of new york",
    "silver bells",
    "rockin around",
    "happy xmas",
    "happy holiday",
    "baby it's cold",
    "here comes santa",
    "santa claus",
    "santa tell me",
    "santa baby",
    "underneath the tree",
    "marshmallow world",
    "mele kalikimaka",
    "noche de paz",
    "stille nacht",
    "o tannenbaum",
    "petit papa",
    "vive le vent",
    "minuit chrétien",
    "joyeux noël",
    "joyeux noel",
    "little town of bethlehem",
    "joy to the world",
    "hark the herald",
    "hark! the herald",
    "angels we have heard",
    "we three kings",
    "what child is this",
    "god rest ye",
    "away in a manger",
    "we wish you a merry",
    "it came upon a midnight",
    "good king wenceslas",
    "carol of the bells",
    "12 days of christmas",
    "twelve days of christmas",
    "have yourself a merry",
    "most wonderful time of the year",
    "beginning to look a lot like",
    "holly jolly",
    "chestnuts roasting",
    "roasting on an open fire",
    "yuletide",
    "kwanzaa",
    "hanukkah",
    "hannukah",
    "chanukah",
    "dreidel",
    "nutcracker",
    "sugar plum",
    "north pole",
    "grandma got run over",
    "first noel",
    "go tell it",
    "wonderful christmas time",
];

/// Normalize curly apostrophes to ASCII `'` for reliable phrase matching.
fn normalize_apostrophes(s: &str) -> String {
    s.replace(['\u{2019}', '\u{2018}'], "'")
}

/// Whole-word match (e.g. "santa" must not match "Santana").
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

/// Holiday music? Genre tokens first, then title/album/artist phrases, then
/// whole-word markers ("santa", "yule", "noël", "reindeer", "krampus").
pub fn is_holiday(t: &crate::tags::TrackTags) -> bool {
    let g = normalize_apostrophes(&t.genre.to_lowercase());
    if HOLIDAY_GENRES.iter().any(|k| g.contains(k)) {
        return true;
    }
    let text = normalize_apostrophes(&format!(
        "{} {} {} {}",
        t.title.to_lowercase(),
        t.album.to_lowercase(),
        t.album_artist.to_lowercase(),
        t.artist.to_lowercase()
    ));
    HOLIDAY_TEXT.iter().any(|k| text.contains(k))
        || ["santa", "yule", "noël", "reindeer", "krampus"]
            .iter()
            .any(|w| has_word(&text, w))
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
    // Normalize each path component: drop empty " ()", orphaned leading/trailing
    // "- " separators, repeated spaces, and exact doubled phrases ("X X").
    let rendered = rendered
        .split('/')
        .map(crate::template::normalize_rendered_name)
        .filter(|c| !c.is_empty())
        .collect::<Vec<_>>()
        .join("/");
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

pub(super) fn join_rel(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_string()
    } else {
        format!("{dir}/{name}")
    }
}


mod grouping;
mod moves;
#[cfg(test)]
mod tests;

pub use grouping::*;
#[allow(unused_imports)]
pub use moves::*;
