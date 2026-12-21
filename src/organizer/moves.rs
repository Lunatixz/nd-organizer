use super::*;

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
pub(super) fn norm_name(s: &str) -> String {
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
pub(super) fn prefix_score(a: &str, b: &str) -> usize {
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
pub(super) fn wipe_no_audio_dir(dir: &Path, skip_hidden: bool) -> bool {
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
pub(super) fn prune_empty_dirs(root: &Path, rel: &str) {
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

