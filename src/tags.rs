// Reading embedded tags with lofty. Phase 1 is read-only; writing is added in
// Phase 2 once identity verification gates every write.

use std::path::Path;

use lofty::prelude::*;
use lofty::tag::{ItemValue, Tag, TagItem};
use serde::{Deserialize, Serialize};

/// Crash-safe file replace: write to a temp sibling, fsync, then rename over
/// the target. The target is always the previous or the new file - never a torn
/// write, even if the process crashes mid-save.
pub fn atomic_write(path: &Path, data: &[u8]) -> Result<(), String> {
    use std::io::Write;
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "file".into());
    let tmp = parent.join(format!(".{name}.ndtmp"));
    {
        let mut f = std::fs::File::create(&tmp).map_err(|e| e.to_string())?;
        f.write_all(data).map_err(|e| e.to_string())?;
        f.sync_all().map_err(|e| e.to_string())?;
    }
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        e.to_string()
    })?;
    Ok(())
}

/// Save a TaggedFile to `path` atomically: render to a temp sibling, fsync,
/// then rename over the target. Never writes in place.
pub fn save_tagged_atomic<T: lofty::prelude::AudioFile>(
    tagged: &T,
    path: &Path,
) -> Result<(), String> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "file".into());
    let tmp = parent.join(format!(".{name}.ndtmp"));
    // lofty's save_to_path opens the target read-write and patches it in place,
    // so the temp sibling must start as a copy of the original audio file.
    std::fs::copy(path, &tmp).map_err(|e| e.to_string())?;
    tagged
        .save_to_path(&tmp, lofty::config::WriteOptions::default())
        .map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            e.to_string()
        })?;
    if let Ok(f) = std::fs::File::open(&tmp) {
        let _ = f.sync_all();
    }
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        e.to_string()
    })?;
    Ok(())
}

/// Recording source of a track. A live or bootleg recording is a distinct
/// entity from the studio release and must never be merged/overwritten by it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Recording {
    #[default]
    Studio,
    Live,
    Bootleg,
    /// Album-level: tracks disagree on recording source.
    Mixed,
}

impl Recording {
    pub fn as_str(&self) -> &'static str {
        match self {
            Recording::Studio => "",
            Recording::Live => "Live",
            Recording::Bootleg => "Bootleg",
            Recording::Mixed => "Mixed",
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
// Some fields are only consumed in Phase 2 (verification/tag-writing).
#[allow(dead_code)]
pub struct TrackTags {
    pub title: String,
    pub artist: String,
    pub album_artist: String,
    pub album: String,
    pub year: Option<u32>,
    pub track: Option<u32>,
    pub disc: Option<u32>,
    pub genre: String,
    pub recording: Recording,
    pub isrc: String,
    pub mbid_recording: String,
    pub mbid_album: String,
    pub mbid_artist: String,
    /// Picard's compilation flag (TCMP/cpil/COMPILATION=1) — indicates VA album.
    pub compilation: bool,
    /// MusicBrainz release type from embedded tags (RELEASETYPE / TXXX:MusicBrainz Album Type).
    /// Values: "album", "single", "ep", "compilation", "soundtrack", "live", etc.
    pub mb_release_type: String,
}

/// Detect the recording source from embedded metadata. Bootleg wins over Live.
/// Markers: genre containing "live"/"bootleg", title/album containing
/// "(Live ...)", "[Live", "Live at", etc., and custom LIVE/BOOTLEG tags.
fn detect_recording(tag: &Tag, title: &str, album: &str, genre: &str) -> Recording {
    let g = genre.to_ascii_lowercase();
    let t = title.to_ascii_lowercase();
    let a = album.to_ascii_lowercase();
    let boot = |s: &str| s.contains("bootleg");
    if boot(&g) || boot(&t) || boot(&a) {
        return Recording::Bootleg;
    }
    let live = |s: &str| {
        s.contains("(live") || s.contains("[live") || s.contains("live at") || s.contains(" live ")
    };
    if live(&t) || live(&a) {
        return Recording::Live;
    }

    // Custom LIVE / BOOTLEG tags (ID3 TXXX, Vorbis, MP4 iTunes).
    let mut live_tag = false;
    let mut bootleg_tag = false;
    for item in tag.items() {
        let key = match item.key() {
            ItemKey::Unknown(s) => s.to_ascii_lowercase(),
            _ => String::new(),
        };
        if !key.contains("live") && !key.contains("bootleg") {
            continue;
        }
        let val = item
            .value()
            .text()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let truthy = val.is_empty()
            || matches!(
                val.as_str(),
                "1" | "true" | "yes" | "y" | "live" | "bootleg"
            );
        if truthy {
            if key.contains("bootleg") {
                bootleg_tag = true;
            } else {
                live_tag = true;
            }
        }
    }
    if bootleg_tag {
        Recording::Bootleg
    } else if live_tag {
        Recording::Live
    } else {
        Recording::Studio
    }
}

/// Read tags from an audio file. Returns None when the file has no readable
/// tag block (the file itself may still be fine).
pub fn read_tags(path: &Path) -> Option<TrackTags> {
    let tagged_file = lofty::read_from_path(path).ok()?;
    let tag = tagged_file.primary_tag()?;

    let mbid = |key: ItemKey| tag.get_string(&key).unwrap_or("").to_string();
    let text = |v: Option<std::borrow::Cow<'_, str>>| v.map(|c| c.into_owned()).unwrap_or_default();

    let title = text(tag.title());
    let album = text(tag.album());
    let genre = text(tag.genre());
    let recording = detect_recording(tag, &title, &album, &genre);

    // Picard compilation flag (TCMP/cpil/COMPILATION=1) — indicates Various Artists album.
    let compilation = tag.get_string(&ItemKey::FlagCompilation).unwrap_or("0") == "1";
    // MusicBrainz release type from embedded tags.
    // Lofty 0.22 doesn't have MusicBrainzReleaseType; read from raw tag items.
    // ID3v2: "TXXX:MusicBrainz Album Type"
    // Vorbis: "RELEASETYPE"
    // MP4: "----:com.apple.iTunes:MusicBrainz Album Type"
    let mut mb_release_type = String::new();
    for item in tag.items() {
        let key = match item.key() {
            ItemKey::Unknown(s) => s.to_ascii_lowercase(),
            _ => String::new(),
        };
        if key == "releasetype"
            || key == "musicbrainz album type"
            || key == "musicbrainz_albumtype"
        {
            if let Some(val) = item.value().text() {
                let v = val.trim().to_ascii_lowercase();
                // Picard may write multiple values separated by "/".
                if v.contains("compilation") { mb_release_type = "compilation".into(); break; }
                if v.contains("soundtrack") || v.contains("score") { mb_release_type = "soundtrack".into(); break; }
                if v.contains("single") { mb_release_type = "single".into(); break; }
                if v.contains("ep") { mb_release_type = "ep".into(); break; }
                if v.contains("live") { mb_release_type = "live".into(); break; }
                if v.contains("mixtape") { mb_release_type = "mixtape".into(); break; }
            }
        }
    }

    Some(TrackTags {
        title,
        artist: text(tag.artist()),
        album_artist: tag
            .get_string(&ItemKey::AlbumArtist)
            .unwrap_or("")
            .to_string(),
        album,
        year: tag.year(),
        track: tag.track(),
        disc: tag.disk(),
        genre,
        recording,
        isrc: mbid(ItemKey::Isrc),
        mbid_recording: mbid(ItemKey::MusicBrainzRecordingId),
        mbid_album: mbid(ItemKey::MusicBrainzReleaseId),
        mbid_artist: mbid(ItemKey::MusicBrainzArtistId),
        compilation,
        mb_release_type,
    })
}

/// Should a tag item be (re)written? With `overwrite=false` only missing fields
/// are filled (existing values are preserved); `overwrite=true` replaces them.
/// Always skips when the value is unchanged (no rewrite churn).
pub fn should_write(existing: &str, new: &str, overwrite: bool) -> bool {
    if existing == new {
        return false;
    }
    if !overwrite && !existing.is_empty() {
        return false;
    }
    true
}

/// Read the first non-empty string among candidate keys. The same concept
/// lives under different keys per format (BPM: Vorbis "BPM" vs ID3 TBPM /
/// `IntegerBpm`), so readers must check all of them.
pub fn get_str_any<'a>(tag: &'a Tag, keys: &[ItemKey]) -> &'a str {
    for k in keys {
        if let Some(v) = tag.get_string(k) {
            if !v.trim().is_empty() {
                return v;
            }
        }
    }
    ""
}

/// Insert a text item, trying each candidate key (formats map the same
/// concept differently: `Bpm` vs `IntegerBpm`). `ItemKey::Unknown` has no
/// mapping and the checked `insert_text` silently rejects it — fall back to
/// `insert_unchecked`, which the writers render as TXXX / freeform fields.
/// Known keys no tag type maps (e.g. ReplayGain on MP4) are skipped honestly
/// instead of failing the whole save. Returns true when the item was added.
pub fn insert_text_any(tag: &mut Tag, keys: &[ItemKey], value: &str) -> bool {
    for k in keys {
        if tag.insert_text(k.clone(), value.to_string()) {
            return true;
        }
    }
    if let Some(unk) = keys.iter().find(|k| matches!(k, ItemKey::Unknown(_))) {
        // Remove existing entries for this unknown key first so overwrites
        // replace instead of accumulating duplicate items.
        tag.remove_key(unk);
        tag.insert_unchecked(TagItem::new(
            unk.clone(),
            ItemValue::Text(value.to_string()),
        ));
        return true;
    }
    false
}

/// Persist a resolved identity into the file's own tags. Once the file carries
/// an MBID, every later run reads it straight out of the tags (confidence ->
/// Verified), so AcoustID is never re-queried for it - even after the ident
/// cache expires or the file is moved/renamed by the organizer. Idempotent:
/// files that already have the album MBID are left untouched (no rewrite churn).
pub fn write_mbids(
    path: &Path,
    album_mbid: &str,
    recording_mbid: Option<&str>,
    overwrite: bool,
) -> Result<(), String> {
    if album_mbid.is_empty() {
        return Ok(());
    }
    let mut tagged = lofty::read_from_path(path).map_err(|e| e.to_string())?;
    let mut tag = tagged.primary_tag().ok_or("no tag block")?.to_owned();
    let existing_album = tag.get_string(&ItemKey::MusicBrainzReleaseId).unwrap_or("");
    if !should_write(existing_album, album_mbid, overwrite) {
        return Ok(());
    }
    tag.insert_text(ItemKey::MusicBrainzReleaseId, album_mbid.to_string());
    if let Some(rec) = recording_mbid.filter(|r| !r.is_empty()) {
        if should_write(
            tag.get_string(&ItemKey::MusicBrainzRecordingId).unwrap_or(""),
            rec,
            overwrite,
        ) {
            tag.insert_text(ItemKey::MusicBrainzRecordingId, rec.to_string());
        }
    }
    let _ = tagged.insert_tag(tag);
save_tagged_atomic(&tagged, path)
}

/// Apply playback metadata (`FMPS_PLAYCOUNT`, `RATING`, `LOVED`) to an
/// in-memory `Tag`. Returns `true` when at least one field was updated.
pub fn apply_playback_meta_to_tag(
    tag: &mut Tag,
    stars: Option<f64>,
    playcount: i64,
    loved: Option<bool>,
    overwrite: bool,
) -> bool {
    let mut changed = false;
    if playcount > 0 {
        let pc = playcount.to_string();
        let key = [ItemKey::Unknown("FMPS_PLAYCOUNT".into())];
        let existing = get_str_any(tag, &key);
        if should_write(existing, &pc, overwrite) {
            changed |= insert_text_any(tag, &key, &pc);
        }
    }
    if let Some(s) = stars {
        let val = format!("{s}");
        let key = [ItemKey::Unknown("RATING".into())];
        let existing = get_str_any(tag, &key);
        if should_write(existing, &val, overwrite) {
            changed |= insert_text_any(tag, &key, &val);
        }
    }
    if let Some(l) = loved {
        let val = if l { "1" } else { "0" };
        let key = [ItemKey::Unknown("LOVED".into())];
        let existing = get_str_any(tag, &key);
        if should_write(existing, val, overwrite) {
            changed |= insert_text_any(tag, &key, val);
        }
    }
    changed
}

/// Write playback metadata into a track's tags (opt-in, `writePlaycount`):
/// `FMPS_PLAYCOUNT` (playcount), `RATING` (0.0-5.0 star value), and `LOVED`
/// (1/0 favorite status). Idempotent + respects the fill-only/overwrite policy.
pub fn write_playback_meta(
    path: &Path,
    stars: Option<f64>,
    playcount: i64,
    loved: Option<bool>,
    overwrite: bool,
) -> Result<(), String> {
    let mut tagged = lofty::read_from_path(path).map_err(|e| e.to_string())?;
    let mut tag = tagged.primary_tag().ok_or("no tag block")?.to_owned();
    if !apply_playback_meta_to_tag(&mut tag, stars, playcount, loved, overwrite) {
        return Ok(());
    }
    let _ = tagged.insert_tag(tag);
    save_tagged_atomic(&tagged, path)
}

/// Fill a track's genuinely-MISSING tag fields from a MusicBrainz tracklist
/// entry (title, artist, recording MBID, release MBID). Never overwrites an
/// existing value - auto-tagging only fills gaps. Returns true when written.
pub fn fill_missing_from_mb(
    path: &Path,
    title: &str,
    artist: &str,
    album: &str,
    rec_mbid: &str,
    release_mbid: &str,
) -> Result<bool, String> {
    let mut tagged = lofty::read_from_path(path).map_err(|e| e.to_string())?;
    let mut tag = tagged.primary_tag().ok_or("no tag block")?.to_owned();
    let mut changed = false;
    // Placeholder-aware: "Unknown Artist" / "Unknown (9)" / "[Unknown Album]"
    // count as missing — MusicBrainz is the authority once it matched. Real
    // values are never clobbered (precise checks; `contains("unknown")` would
    // eat "Unknown Pleasures").
    let title_clean = crate::template::normalize_rendered_name(title);
    let artist_clean = crate::template::normalize_rendered_name(artist);
    let album_clean = crate::template::normalize_rendered_name(album);
    if tag.title().map(|c| is_placeholder_title(&c)).unwrap_or(true)
        && !title_clean.is_empty()
        && !is_placeholder_title(&title_clean)
    {
        tag.set_title(title_clean);
        changed = true;
    }
    if tag.artist().map(|c| is_unknown_artist(&c)).unwrap_or(true)
        && !artist_clean.is_empty()
        && !is_unknown_artist(&artist_clean)
    {
        tag.set_artist(artist_clean);
        changed = true;
    }
    let cur_album = tag
        .get_string(&ItemKey::AlbumTitle)
        .unwrap_or("")
        .to_string();
    if is_placeholder_album(&cur_album) && !album_clean.is_empty() && !is_placeholder_album(&album_clean) {
        let _ = tag.insert_text(ItemKey::AlbumTitle, album_clean);
        changed = true;
    }
    let rec = tag.get_string(&ItemKey::MusicBrainzRecordingId).unwrap_or("");
    if rec.is_empty() && !rec_mbid.is_empty() {
        tag.insert_text(ItemKey::MusicBrainzRecordingId, rec_mbid.to_string());
        changed = true;
    }
    let alb = tag.get_string(&ItemKey::MusicBrainzReleaseId).unwrap_or("");
    if alb.is_empty() && !release_mbid.is_empty() {
        tag.insert_text(ItemKey::MusicBrainzReleaseId, release_mbid.to_string());
        changed = true;
    }
    if !changed {
        return Ok(false);
    }
    let _ = tagged.insert_tag(tag);
    save_tagged_atomic(&tagged, path)?;
    Ok(true)
}

/// Write ReplayGain track gain/peak tags (REPLAYGAIN_TRACK_GAIN / _PEAK).
/// Fills missing values; existing values are kept unless `overwrite`.
pub fn write_replaygain(path: &Path, gain: f64, peak: Option<f64>, overwrite: bool) -> Result<bool, String> {
    let mut tagged = lofty::read_from_path(path).map_err(|e| e.to_string())?;
    let mut tag = tagged.primary_tag().ok_or("no tag block")?.to_owned();
    let mut changed = false;
    let gain_str = format!("{gain:+.2} dB");
    // ponytail: ItemKey::ReplayGain* — Unknown(...) has no mapping and the
    // checked insert silently rejected it (writes were no-ops until now).
    // MP4 does not map ReplayGain: skipped honestly (no false "changed").
    let existing = get_str_any(&tag, &[ItemKey::ReplayGainTrackGain]);
    if should_write(existing, &gain_str, overwrite) {
        changed |= insert_text_any(&mut tag, &[ItemKey::ReplayGainTrackGain], &gain_str);
    }
    if let Some(peak) = peak {
        let peak_str = format!("{peak:.6}");
        let existing = get_str_any(&tag, &[ItemKey::ReplayGainTrackPeak]);
        if should_write(existing, &peak_str, overwrite) {
            changed |= insert_text_any(&mut tag, &[ItemKey::ReplayGainTrackPeak], &peak_str);
        }
    }
    // Per-track meta: the ReplayGain analysis ran — recorded in the same save
    // as the tags (no extra IO). Later enrich passes gate their sidecar
    // lookup on this even when the RG keys are unmapped (MP4) or stripped.
    if !checked_in_tag(&tag, FLAG_REPLAYGAIN)
        && insert_text_any(&mut tag, &[ItemKey::Unknown(FLAG_REPLAYGAIN.into())], "1")
    {
        changed = true;
    }
    if !changed {
        return Ok(false);
    }
    let _ = tagged.insert_tag(tag);
    save_tagged_atomic(&tagged, path)?;
    Ok(true)
}

/// Write ReplayGain album gain/peak tags (REPLAYGAIN_ALBUM_GAIN / _PEAK) to a
/// track, used in album mode. Fills missing; keeps existing unless `overwrite`.
pub fn write_replaygain_album(path: &Path, gain: f64, peak: Option<f64>, overwrite: bool) -> Result<bool, String> {
    let mut tagged = lofty::read_from_path(path).map_err(|e| e.to_string())?;
    let mut tag = tagged.primary_tag().ok_or("no tag block")?.to_owned();
    let mut changed = false;
    let gain_str = format!("{gain:+.2} dB");
    let existing = get_str_any(&tag, &[ItemKey::ReplayGainAlbumGain]);
    if should_write(existing, &gain_str, overwrite) {
        changed |= insert_text_any(&mut tag, &[ItemKey::ReplayGainAlbumGain], &gain_str);
    }
    if let Some(peak) = peak {
        let peak_str = format!("{peak:.6}");
        let existing = get_str_any(&tag, &[ItemKey::ReplayGainAlbumPeak]);
        if should_write(existing, &peak_str, overwrite) {
            changed |= insert_text_any(&mut tag, &[ItemKey::ReplayGainAlbumPeak], &peak_str);
        }
    }
    if !changed {
        return Ok(false);
    }
    let _ = tagged.insert_tag(tag);
    save_tagged_atomic(&tagged, path)?;
    Ok(true)
}

/// Verify-first gate: true when the file already carries a ReplayGain track
/// gain tag. Refresh cycles call this before requesting analysis so already
/// tagged files are never re-fetched. ponytail: track gain only; album-mode
/// tags are written by organize-pass enrichment.
pub fn replaygain_present(path: &Path) -> bool {
    let Ok(tagged) = lofty::read_from_path(path) else {
        return false;
    };
    tagged
        .primary_tag()
        .map(replaygain_in_tag)
        .unwrap_or(false)
}

fn replaygain_in_tag(tag: &Tag) -> bool {
    !get_str_any(tag, &[ItemKey::ReplayGainTrackGain]).is_empty()
}

/// True when the file already carries a non-empty MOOD tag — the fetch gate
/// for the mood-fill path (skip the sidecar call entirely when present).
pub fn mood_present(path: &Path) -> bool {
    let Ok(tagged) = lofty::read_from_path(path) else {
        return false;
    };
    tagged
        .primary_tag()
        .map(|t| !get_str_any(t, &[ItemKey::Mood]).is_empty())
        .unwrap_or(false)
}

/// Verify-first gate: true when any AudioMuse acoustic marker (BPM / key /
/// mood / energy) is missing from the file. Refresh cycles only ask the
/// network for files that actually have gaps; the AudioMuse 7d KV cache
/// bounds retries for values the service never returns.
pub fn acoustic_missing(path: &Path) -> bool {
    let Ok(tagged) = lofty::read_from_path(path) else {
        return true;
    };
    match tagged.primary_tag() {
        None => true,
        Some(t) => acoustic_missing_in_tag(t),
    }
}

fn acoustic_missing_in_tag(tag: &Tag) -> bool {
    // BPM: Bpm (Vorbis/MP4) or IntegerBpm (ID3 TBPM); mood: Mood (TMOO/MOOD);
    // energy has no lofty variant and lives as Unknown("ENERGY").
    let has = |keys: &[ItemKey]| !get_str_any(tag, keys).is_empty();
    !(has(&[ItemKey::Bpm, ItemKey::IntegerBpm])
        && has(&[ItemKey::InitialKey])
        && has(&[ItemKey::Mood])
        && has(&[ItemKey::Unknown("ENERGY".into())]))
}

/// Write genre tags to a file. Genres are semicolon-separated.
pub fn write_genre(path: &Path, genres: &[String]) -> Result<(), String> {
    if genres.is_empty() {
        return Ok(());
    }
    let genre_str = genres.join("; ");
    let mut tagged = lofty::read_from_path(path).map_err(|e| e.to_string())?;
    let mut tag = writable_primary_tag(&tagged);
    tag.insert_text(ItemKey::Genre, genre_str);
    let _ = tagged.insert_tag(tag);
    save_tagged_atomic(&tagged, path)
}

/// Strip "(Instrumental)", "[Instrumental]", or "Instrumental" from a title string.
pub fn strip_instrumental(title: &str) -> String {
    let mut result = title.to_string();
    // Remove patterns like "(Instrumental)", "[Instrumental]", "(Instrumental Version)"
    result = result
        .replace("(Instrumental Version)", "")
        .replace("[Instrumental Version]", "")
        .replace("(Instrumental)", "")
        .replace("[Instrumental]", "")
        .replace("(instrumental)", "")
        .replace("[instrumental]", "");
    // Remove trailing "Instrumental" (case-insensitive)
    let lower = result.to_lowercase();
    if let Some(pos) = lower.rfind("instrumental") {
        let before = result[..pos].trim_end();
        let after = result[pos + "instrumental".len()..].trim_start();
        result = format!("{} {}", before, after).trim().to_string();
    }
    // Clean up double spaces
    while result.contains("  ") {
        result = result.replace("  ", " ");
    }
    result.trim().to_string()
}

pub fn strip_acoustic(title: &str) -> String {
    let mut result = title.to_string();
    // Remove patterns like "(Acoustic)", "[Acoustic]", "(Acoustic Version)"
    result = result
        .replace("(Acoustic Version)", "")
        .replace("[Acoustic Version]", "")
        .replace("(Acoustic)", "")
        .replace("[Acoustic]", "")
        .replace("(acoustic)", "")
        .replace("[acoustic]", "");
    // Remove trailing "Acoustic" (case-insensitive)
    let lower = result.to_lowercase();
    if let Some(pos) = lower.rfind("acoustic") {
        let before = result[..pos].trim_end();
        let after = result[pos + "acoustic".len()..].trim_start();
        result = format!("{} {}", before, after).trim().to_string();
    }
    // Clean up double spaces
    while result.contains("  ") {
        result = result.replace("  ", " ");
    }
    result.trim().to_string()
}

/// Strip enclosing tagger wrappers — "[Unknown Artist]", "(????)", "{VA}" —
/// so bracketed placeholders hit the same checks as bare ones. Live data has
/// artist="[????]"; without this the bracket forms slip past every check.
pub fn trim_tag_wrappers(s: &str) -> &str {
    s.trim()
        .trim_matches(|c| matches!(c, '[' | ']' | '(' | ')' | '{' | '}'))
        .trim()
}

/// Check if an artist tag is a placeholder: no meta at all, or the string
/// contains "Unknown" (case-insensitive). "Various Artists"/"Various" also
/// count. Used by forceRefingerprintUnknownArtist to identify tracks that
/// need AcoustID lookup.
pub fn is_unknown_artist(artist: &str) -> bool {
    let a = trim_tag_wrappers(artist).to_ascii_lowercase();
    a.is_empty()
        // "????" / "?" placeholders from taggers with no metadata — never a
        // real artist name, so they flow through the same resolve/refingerprint
        // path as "Unknown Artist".
        || a.chars().all(|c| c == '?' || c.is_whitespace())
        || a.contains("unknown")
        || a == "various artists"
        || a == "various"
}

/// True when a lowercased, wrapper-stripped value is the placeholder word
/// "unknown" alone or as a label — "unknown", "unknown album", "unknown (9)".
/// Real names that merely START with the word ("Unknown Pleasures", "Unknown
/// Legend", "Unknown Song (take 1)") return false: `is_unknown_artist`'s
/// `contains("unknown")` would eat them, so albums/titles need this precise
/// check instead.
fn placeholder_after_unknown(a: &str) -> bool {
    let Some(rest) = a.strip_prefix("unknown") else {
        return false;
    };
    let rest = rest.trim_start();
    rest.is_empty()
        || rest.starts_with('(')
        || rest.starts_with(|c: char| c.is_ascii_digit())
        || rest == "album"
        || rest.starts_with("album ")
        || rest.starts_with("album(")
}

/// Album titles that are placeholder junk rather than real names: empty,
/// "????", bare "Unknown", "[Unknown Album]", "Unknown (9)"-style labels.
/// Never matches a real album that happens to contain the word.
pub fn is_placeholder_album(album: &str) -> bool {
    let a = trim_tag_wrappers(album).to_ascii_lowercase();
    a.is_empty()
        || a.chars().all(|c| c == '?' || c.is_whitespace())
        || placeholder_after_unknown(&a)
}

/// Track titles that are placeholder junk: empty, "????", bare "Unknown",
/// counter forms like "Unknown (9)". Real titles that start with the word
/// ("Unknown Pleasures", "Unknown Caller") are NOT placeholders.
pub fn is_placeholder_title(title: &str) -> bool {
    let a = trim_tag_wrappers(title).to_ascii_lowercase();
    a.is_empty()
        || a.chars().all(|c| c == '?' || c.is_whitespace())
        || placeholder_after_unknown(&a)
}

/// Decide which sidecar match may replace a placeholder artist tag.
/// Returns the winning artist when `current` is a placeholder and some match
/// is confident (>= min_confidence) and itself a real artist name.
pub fn artist_fill_candidate<'a, I>(current: &str, min_confidence: f64, matches: I) -> Option<String>
where
    I: Iterator<Item = (f64, &'a str)>,
{
    if !is_unknown_artist(current) {
        return None;
    }
    matches
        .filter(|(score, a)| *score >= min_confidence && !a.trim().is_empty() && !is_unknown_artist(a))
        .max_by(|a, b| a.0.total_cmp(&b.0))
        .map(|(_, a)| a.trim().to_string())
}

/// Write a confirmed artist into a file whose artist tag is still a
/// placeholder. Never clobbers a real artist (re-reads; tag may differ from
/// the KV copy the decision was made against).
pub fn fill_placeholder_artist(path: &Path, artist: &str) -> Result<bool, String> {
    if artist.trim().is_empty() || is_unknown_artist(artist) {
        return Ok(false);
    }
    let mut tagged = lofty::read_from_path(path).map_err(|e| e.to_string())?;
    let mut tag = tagged.primary_tag().ok_or("no tag block")?.to_owned();
    let cur = tag.artist().map(|s| s.to_string()).unwrap_or_default();
    if !is_unknown_artist(&cur) {
        return Ok(false);
    }
    let new_artist = crate::template::normalize_rendered_name(artist);
    if new_artist.is_empty() || is_unknown_artist(&new_artist) {
        return Ok(false);
    }
    tag.set_artist(new_artist);
    let _ = tagged.insert_tag(tag);
    save_tagged_atomic(&tagged, path)?;
    Ok(true)
}

/// Replace a placeholder/VA album artist with the resolved one. A real album
/// artist is never clobbered.
pub fn fill_placeholder_album_artist(path: &Path, album_artist: &str) -> Result<bool, String> {
    let new = crate::template::normalize_rendered_name(album_artist);
    if new.is_empty() || is_unknown_artist(&new) {
        return Ok(false);
    }
    let mut tagged = lofty::read_from_path(path).map_err(|e| e.to_string())?;
    let mut tag = tagged.primary_tag().ok_or("no tag block")?.to_owned();
    let cur = tag
        .get_string(&ItemKey::AlbumArtist)
        .unwrap_or("")
        .to_string();
    if !crate::organizer::is_placeholder_album_artist(&cur) {
        return Ok(false);
    }
    let _ = tag.insert_text(ItemKey::AlbumArtist, new);
    let _ = tagged.insert_tag(tag);
    save_tagged_atomic(&tagged, path)?;
    Ok(true)
}

/// Replace a placeholder album tag ("[Unknown Album]", "Unknown", "????")
/// with the resolved name. A real album name is never clobbered. This is the
/// ONLY album-tag writer in the plugin — the gap that let `[Unknown Album]`
/// survive every pipeline pass.
pub fn fill_placeholder_album(path: &Path, album: &str) -> Result<bool, String> {
    let new = crate::template::normalize_rendered_name(album);
    if new.is_empty() || is_placeholder_album(&new) {
        return Ok(false);
    }
    let mut tagged = lofty::read_from_path(path).map_err(|e| e.to_string())?;
    let mut tag = tagged.primary_tag().ok_or("no tag block")?.to_owned();
    let cur = tag
        .get_string(&ItemKey::AlbumTitle)
        .unwrap_or("")
        .to_string();
    if !is_placeholder_album(&cur) {
        return Ok(false);
    }
    let _ = tag.insert_text(ItemKey::AlbumTitle, new);
    let _ = tagged.insert_tag(tag);
    save_tagged_atomic(&tagged, path)?;
    Ok(true)
}

/// Write title tag to a file, stripping instrumental patterns if configured.
pub fn write_title(path: &Path, new_title: &str) -> Result<bool, String> {
    let clean = crate::template::normalize_rendered_name(new_title);
    if clean.is_empty() {
        return Ok(false);
    }
    let mut tagged = lofty::read_from_path(path).map_err(|e| e.to_string())?;
    let mut tag = tagged.primary_tag().ok_or("no tag block")?.to_owned();
    let current = tag.title().map(|s| s.to_string()).unwrap_or_default();
    if current == clean {
        return Ok(false);
    }
    tag.set_title(clean);
    let _ = tagged.insert_tag(tag);
    save_tagged_atomic(&tagged, path)?;
    Ok(true)
}

// Per-track analysis flags (freeform custom tags): the FILE records which
// pipelines have run on it, so later passes bypass those lookups. File-
// resident on purpose — the KV index is re-keyed on rename, so a moved track
// used to lose every gate and re-run the lookup. Forces still win: the
// verify-side gates honor forceFingerprint / forceRefingerprintUnknownArtist
// (see scan.rs), and a flag is only written when the analysis really ran.
pub const FLAG_ACOUSTID: &str = "ND_ACOUSTID_CHECKED";
pub const FLAG_INSTRUMENTAL: &str = "ND_INSTRUMENTAL_CHECKED";
pub const FLAG_ACOUSTIC: &str = "ND_ACOUSTIC_CHECKED";
pub const FLAG_ESSENTIA: &str = "ND_ESSENTIA_CHECKED";
pub const FLAG_REPLAYGAIN: &str = "ND_REPLAYGAIN_CHECKED";
// Category tags (presence = the file IS that category; absence = not (yet)
// classified — re-evaluated every pass so a later genre fill still lands).
pub const FLAG_HOLIDAY: &str = "ND_HOLIDAY";
pub const FLAG_CLASSICAL: &str = "ND_CLASSICAL";

/// True when the file already carries a check flag (freeform custom field,
/// e.g. ND_INSTRUMENTAL_CHECKED) written after a successful evaluation.
pub fn is_checked(path: &Path, flag: &str) -> bool {
    lofty::read_from_path(path)
        .ok()
        .and_then(|t| t.primary_tag().map(|tg| checked_in_tag(tg, flag)))
        .unwrap_or(false)
}

/// True when the tag carries a non-empty check flag.
pub fn checked_in_tag(tag: &Tag, flag: &str) -> bool {
    tag.get_string(&ItemKey::Unknown(flag.into()))
        .is_some_and(|v| !v.trim().is_empty())
}

/// Return a writable primary tag (never ID3v1 — creates an ID3v2 / Vorbis /
/// MP4 tag when a file is untagged or ID3v1-only, preserving basic ID3v1 fields).
fn writable_primary_tag(tagged: &lofty::file::TaggedFile) -> Tag {
    use lofty::tag::TagType;
    if let Some(tg) = tagged.primary_tag().or_else(|| tagged.first_tag()) {
        if tg.tag_type() != TagType::Id3v1 {
            return tg.to_owned();
        }
        let mut out = Tag::new(TagType::Id3v2);
        if let Some(v) = tg.title() {
            out.set_title(v.to_string());
        }
        if let Some(v) = tg.artist() {
            out.set_artist(v.to_string());
        }
        if let Some(v) = tg.album() {
            out.set_album(v.to_string());
        }
        if let Some(v) = tg.genre() {
            out.set_genre(v.to_string());
        }
        if let Some(v) = tg.track() {
            out.set_track(v);
        }
        let yr = get_str_any(tg, &[ItemKey::RecordingDate, ItemKey::Year]);
        if !yr.is_empty() {
            let _ = insert_text_any(&mut out, &[ItemKey::RecordingDate, ItemKey::Year], yr);
        }
        return out;
    }
    Tag::new(tagged.primary_tag_type())
}

/// Persist a check flag after a successful evaluation. The flag lives in the
/// FILE, so organizer renames/moves can't lose it — unlike the KV cache which
/// is keyed by absolute path and missed after every move, forcing a re-eval
/// of the same track on every pass.
pub fn mark_checked(path: &Path, flag: &str) -> Result<(), String> {
    let mut tagged = lofty::read_from_path(path).map_err(|e| e.to_string())?;
    let mut tag = writable_primary_tag(&tagged);
    if checked_in_tag(&tag, flag) {
        return Ok(());
    }
    if !insert_text_any(&mut tag, &[ItemKey::Unknown(flag.into())], "1") {
        return Err(format!("cannot write {flag}"));
    }
    let _ = tagged.insert_tag(tag);
    save_tagged_atomic(&tagged, path)
}

/// Ensure a holiday track carries `ND_HOLIDAY=1`, a holiday token in `Genre`,
/// and `Holiday` in `Mood` (single atomic write; no-op if already present).
/// Returns `Ok(true)` if any tag was added/updated.
pub fn ensure_holiday_tags(path: &Path) -> Result<bool, String> {
    const HOLIDAY_GENRE_TOKENS: &[&str] = &[
        "christmas", "xmas", "holiday", "festive", "yuletide",
        "hanukkah", "hannukah", "chanukah", "kwanzaa", "navidad", "seasonal",
    ];
    let mut tagged = lofty::read_from_path(path).map_err(|e| e.to_string())?;
    let mut tag = writable_primary_tag(&tagged);
    let mut changed = false;

    if !checked_in_tag(&tag, FLAG_HOLIDAY)
        && insert_text_any(&mut tag, &[ItemKey::Unknown(FLAG_HOLIDAY.into())], "1")
    {
        changed = true;
    }

    let cur_genre = tag.genre().map(|s| s.to_string()).unwrap_or_default();
    let cur_genre_low = cur_genre.to_lowercase();
    if !HOLIDAY_GENRE_TOKENS.iter().any(|tok| cur_genre_low.contains(tok)) {
        let new_genre = if cur_genre.trim().is_empty() {
            "Holiday".to_string()
        } else {
            format!("{}; Holiday", cur_genre.trim())
        };
        tag.set_genre(new_genre);
        changed = true;
    }

    let cur_mood = get_str_any(&tag, &[ItemKey::Mood]);
    if !cur_mood.to_lowercase().contains("holiday") {
        let new_mood = if cur_mood.trim().is_empty() {
            "Holiday".to_string()
        } else {
            format!("{}; Holiday", cur_mood.trim())
        };
        if insert_text_any(&mut tag, &[ItemKey::Mood], &new_mood) {
            changed = true;
        }
    }

    if !changed {
        return Ok(false);
    }
    let _ = tagged.insert_tag(tag);
    save_tagged_atomic(&tagged, path)?;
    Ok(true)
}

#[cfg(test)]
mod unknown_artist_tests {
    use super::is_unknown_artist;

    #[test]
    fn placeholder_and_substring_matching() {
        assert!(is_unknown_artist(""));
        assert!(is_unknown_artist("   "));
        assert!(is_unknown_artist("Unknown"));
        assert!(is_unknown_artist("Unknown Artist"));
        assert!(is_unknown_artist("unknown artist (live)"));
        assert!(is_unknown_artist("The Unknown Dubs"));
        assert!(is_unknown_artist("Various Artists"));
        assert!(is_unknown_artist("Various"));
        assert!(is_unknown_artist("????"));
        assert!(is_unknown_artist("  ? ? ?  "));
        assert!(is_unknown_artist("?"));
        assert!(is_unknown_artist("[????]"));
        assert!(is_unknown_artist("[Unknown Artist]"));
        assert!(is_unknown_artist("[Various Artists]"));
        assert!(is_unknown_artist("(unknown)"));
        assert!(!is_unknown_artist("Radiohead"));
        assert!(!is_unknown_artist("[Radiohead]"));
        assert!(!is_unknown_artist("KISS (remastered)"));
        assert!(!is_unknown_artist("?dios"));
        assert!(!is_unknown_artist("Unknowingly"));
    }

    #[test]
    fn placeholder_album_and_title_are_precise() {
        use super::{is_placeholder_album, is_placeholder_title};
        // Placeholder forms — all must match (album AND title).
        for s in [
            "",
            "   ",
            "????",
            "[Unknown Album]",
            "Unknown",
            "unknown album",
            "Unknown (9)",
            "Unknown (8)",
            "Unknown Album (Deluxe)",
        ] {
            assert!(is_placeholder_album(s), "album {s:?}");
            assert!(is_placeholder_title(s), "title {s:?}");
        }
        // Real names that merely contain/start with "unknown" must SURVIVE —
        // the artist heuristic (`contains`) would eat these.
        for s in [
            "Unknown Pleasures",
            "Unknown Legend",
            "Unknown Caller",
            "Unknown Song (take 1) (Zabriskie Point)",
            "Unknown Dreams",
        ] {
            assert!(!is_placeholder_album(s), "album {s:?}");
            assert!(!is_placeholder_title(s), "title {s:?}");
        }
        for s in ["Brandy", "1989", "The Wall"] {
            assert!(!is_placeholder_album(s), "album {s:?}");
        }
    }

    #[test]
    fn artist_fill_candidate_gates() {
        use super::artist_fill_candidate;
        // Placeholder + confident match -> filled.
        assert_eq!(
            artist_fill_candidate(
                "Various Artists",
                0.6,
                [(0.9, "Real Artist")].into_iter()
            ),
            Some("Real Artist".into())
        );
        // Real artist never touched.
        assert_eq!(
            artist_fill_candidate("Radiohead", 0.6, [(0.9, "Other")].into_iter()),
            None
        );
        // Below confidence threshold -> none.
        assert_eq!(
            artist_fill_candidate(
                "Unknown Artist",
                0.6,
                [(0.4, "Real Artist")].into_iter()
            ),
            None
        );
        // Placeholder match is not a resolution.
        assert_eq!(
            artist_fill_candidate(
                "",
                0.6,
                [(0.9, "Various Artists")].into_iter()
            ),
            None
        );
        // Empty match artist skipped; lower confident match wins.
        assert_eq!(
            artist_fill_candidate("Unknown", 0.6, [(0.99, ""), (0.7, "Real")].into_iter()),
            Some("Real".into())
        );
        assert_eq!(
            artist_fill_candidate("Unknown", 0.6, [].into_iter()),
            None
        );
    }
}

#[cfg(test)]
mod verify_gate_tests {
    use super::{acoustic_missing_in_tag, insert_text_any, replaygain_in_tag};
    use lofty::tag::{ItemKey, Tag, TagType};

    #[test]
    fn replaygain_gate_only_when_track_gain_present() {
        let mut t = Tag::new(TagType::Id3v2);
        assert!(!replaygain_in_tag(&t));
        assert!(insert_text_any(&mut t, &[ItemKey::ReplayGainTrackGain], "-6.00 dB"));
        assert!(replaygain_in_tag(&t));
        assert!(insert_text_any(&mut t, &[ItemKey::ReplayGainTrackGain], "  "));
        assert!(!replaygain_in_tag(&t));
    }

    #[test]
    fn acoustic_gate_missing_when_any_of_four_absent() {
        let mut t = Tag::new(TagType::Id3v2);
        assert!(acoustic_missing_in_tag(&t));
        // Production write keys: Bpm+IntegerBpm covers Vorbis and ID3.
        assert!(insert_text_any(&mut t, &[ItemKey::Bpm, ItemKey::IntegerBpm], "120"));
        assert!(acoustic_missing_in_tag(&t));
        assert!(insert_text_any(&mut t, &[ItemKey::InitialKey], "Am"));
        assert!(acoustic_missing_in_tag(&t));
        assert!(insert_text_any(&mut t, &[ItemKey::Mood], "happy"));
        assert!(acoustic_missing_in_tag(&t));
        // Unknown keys go through insert_unchecked (checked insert rejects them).
        assert!(insert_text_any(&mut t, &[ItemKey::Unknown("ENERGY".into())], "0.7"));
        assert!(!acoustic_missing_in_tag(&t));
    }

    #[test]
    fn check_flag_roundtrips_and_ignores_empty() {
        let mut t = Tag::new(TagType::Id3v2);
        // Not checked yet.
        assert!(!super::checked_in_tag(&t, "ND_INSTRUMENTAL_CHECKED"));
        // Written as a freeform custom field -> checked.
        assert!(insert_text_any(
            &mut t,
            &[ItemKey::Unknown("ND_INSTRUMENTAL_CHECKED".into())],
            "1"
        ));
        assert!(super::checked_in_tag(&t, "ND_INSTRUMENTAL_CHECKED"));
        // Independent flags don't cross-contaminate.
        assert!(!super::checked_in_tag(&t, "ND_ACOUSTIC_CHECKED"));
        // An empty value is not a check.
        assert!(insert_text_any(&mut t, &[ItemKey::Unknown("EMPTY_FLAG".into())], ""));
        assert!(!super::checked_in_tag(&t, "EMPTY_FLAG"));
    }

    #[test]
    fn playback_meta_writes_and_overwrites_unknown_keys() {
        use super::{apply_playback_meta_to_tag, get_str_any};
        let mut t = Tag::new(TagType::Id3v2);
        // Initial fill writes FMPS_PLAYCOUNT, RATING, LOVED.
        assert!(apply_playback_meta_to_tag(&mut t, Some(4.5), 12, Some(true), false));
        assert_eq!(get_str_any(&t, &[ItemKey::Unknown("FMPS_PLAYCOUNT".into())]), "12");
        assert_eq!(get_str_any(&t, &[ItemKey::Unknown("RATING".into())]), "4.5");
        assert_eq!(get_str_any(&t, &[ItemKey::Unknown("LOVED".into())]), "1");
        // Without overwrite, existing values are preserved.
        assert!(!apply_playback_meta_to_tag(&mut t, Some(2.0), 20, Some(false), false));
        assert_eq!(get_str_any(&t, &[ItemKey::Unknown("RATING".into())]), "4.5");
        // With overwrite, values update cleanly without duplicating items.
        assert!(apply_playback_meta_to_tag(&mut t, Some(2.0), 20, Some(false), true));
        assert_eq!(get_str_any(&t, &[ItemKey::Unknown("FMPS_PLAYCOUNT".into())]), "20");
        assert_eq!(get_str_any(&t, &[ItemKey::Unknown("RATING".into())]), "2");
        assert_eq!(get_str_any(&t, &[ItemKey::Unknown("LOVED".into())]), "0");
    }

    #[test]
    fn save_tagged_atomic_copies_and_updates_mp3() {
        use lofty::prelude::*;
        let dir = std::env::temp_dir().join(format!(
            "nd-org-save-atomic-{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("sample.mp3");
        // Minimal valid MPEG1 Layer3 128kbps 44.1kHz stereo frame (417 bytes) * 2
        let mut mp3 = Vec::new();
        for _ in 0..2 {
            let mut frame = vec![0u8; 417];
            frame[0] = 0xFF;
            frame[1] = 0xFB;
            frame[2] = 0x90;
            frame[3] = 0x00;
            mp3.extend_from_slice(&frame);
        }
        std::fs::write(&path, &mp3).unwrap();

        let mut tagged = lofty::read_from_path(&path).unwrap();
        let mut tag = Tag::new(TagType::Id3v2);
        tag.set_title("Atomic Title".to_string());
        tagged.insert_tag(tag);

        super::save_tagged_atomic(&tagged, &path).expect("save_tagged_atomic should succeed");
        let tmp = dir.join(".sample.mp3.ndtmp");
        assert!(!tmp.exists(), "temp sibling should be removed after rename");

        let reloaded = lofty::read_from_path(&path).unwrap();
        assert_eq!(
            reloaded.primary_tag().and_then(|t| t.title()).as_deref(),
            Some("Atomic Title")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ensure_holiday_tags_writes_and_is_idempotent() {
        use lofty::prelude::*;
        let dir = std::env::temp_dir().join(format!(
            "nd-org-holiday-tags-{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("song.mp3");
        let mut mp3 = Vec::new();
        for _ in 0..2 {
            let mut frame = vec![0u8; 417];
            frame[0] = 0xFF;
            frame[1] = 0xFB;
            frame[2] = 0x90;
            frame[3] = 0x00;
            mp3.extend_from_slice(&frame);
        }
        std::fs::write(&path, &mp3).unwrap();

        let mut tagged = lofty::read_from_path(&path).unwrap();
        let mut tag = Tag::new(TagType::Id3v2);
        tag.set_genre("Pop".to_string());
        tagged.insert_tag(tag);
        super::save_tagged_atomic(&tagged, &path).unwrap();

        assert!(super::ensure_holiday_tags(&path).unwrap());
        let reloaded = lofty::read_from_path(&path).unwrap();
        let tg = reloaded.primary_tag().unwrap();
        assert!(super::checked_in_tag(tg, super::FLAG_HOLIDAY));
        assert_eq!(tg.genre().as_deref(), Some("Pop; Holiday"));
        assert_eq!(super::get_str_any(tg, &[ItemKey::Mood]), "Holiday");

        // Second call is a no-op (no duplicate Holiday tokens).
        assert!(!super::ensure_holiday_tags(&path).unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mark_checked_upgrades_id3v1_only_mp3() {
        use lofty::prelude::*;
        let dir = std::env::temp_dir().join(format!(
            "nd-org-id3v1-upgrade-{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("v1only.mp3");
        let mut mp3 = Vec::new();
        for _ in 0..2 {
            let mut frame = vec![0u8; 417];
            frame[0] = 0xFF;
            frame[1] = 0xFB;
            frame[2] = 0x90;
            frame[3] = 0x00;
            mp3.extend_from_slice(&frame);
        }
        std::fs::write(&path, &mp3).unwrap();

        let mut tagged = lofty::read_from_path(&path).unwrap();
        let mut v1 = Tag::new(TagType::Id3v1);
        v1.set_title("Legacy Title".to_string());
        v1.set_artist("Legacy Artist".to_string());
        tagged.insert_tag(v1);
        super::save_tagged_atomic(&tagged, &path).unwrap();

        super::mark_checked(&path, super::FLAG_ACOUSTID).expect("should upgrade ID3v1 -> ID3v2");
        assert!(super::is_checked(&path, super::FLAG_ACOUSTID));

        let reloaded = lofty::read_from_path(&path).unwrap();
        let tg = reloaded.primary_tag().unwrap();
        assert_eq!(tg.tag_type(), TagType::Id3v2);
        assert_eq!(tg.title().as_deref(), Some("Legacy Title"));
        assert_eq!(tg.artist().as_deref(), Some("Legacy Artist"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
