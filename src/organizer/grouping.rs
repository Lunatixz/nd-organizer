use super::*;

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

pub(super) fn file_size(p: PathBuf) -> u64 {
    std::fs::metadata(p).map(|m| m.len()).unwrap_or(0)
}

pub(super) fn norm(s: &str) -> String {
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
pub(super) fn mb_track_fits(t: &TrackTags, tracks: &[MbTrack]) -> bool {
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
pub(super) fn singles_file_target(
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
pub(super) fn strip_year_suffix(name: &str) -> &str {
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
pub(super) fn adopt_year_variant(root: &Path, files: &[(String, TrackTags)], target: &str) -> String {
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
        let Some(track) = t.track else {
            continue;
        };
        if t.title.trim().is_empty() {
            continue;
        }
        let key = format!(
            "t:{}|{}|{}|{}",
            norm(&t.album_artist),
            norm(&t.album),
            norm(&t.title),
            track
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
pub(super) fn move_file_cross_device(from: &Path, to: &Path) -> Result<(), String> {
    // Try rename first (fast, same filesystem)
    if std::fs::rename(from, to).is_ok() {
        return Ok(());
    }
    // Fallback: copy + delete (cross-filesystem)
    std::fs::copy(from, to).map_err(|e| format!("copy {}: {e}", from.display()))?;
    std::fs::remove_file(from).map_err(|e| format!("remove {}: {e}", from.display()))?;
    Ok(())
}
