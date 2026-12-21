use super::*;

/// Delete folders under the library root whose entire subtree contains NO audio
/// files (only images/nfo/lyrics/misc remain). Handles both empty folders and
/// folders left behind after moves. Apply mode only - dry-run reports what would
/// be deleted. Never deletes the library root or anything inside an excluded
/// path. Returns how many folders were removed (or would be, in dry-run).
pub fn cleanup_step(cfg: &Config, library_id: i32) -> Result<usize, String> {
    let root = lib_root(library_id)?;
    post_phase_status(cfg, library_id, "cleanup");
    let dry = cfg.mode != crate::config::Mode::Apply;
    let stack_key = format!("cleanup.stack.{library_id}");
    let deleted_key = format!("cleanup.deleted.{library_id}");
    let merged_key = format!("cleanup.merged.{library_id}");

    // Resumable walk cursor (see organizer::cleanup_walk). Starts at the
    // root; persists between chunks so a slow library is fully covered —
    // the old up-front 12s collect silently truncated mid-alphabet and
    // reported the partial walk as a complete pass.
    let had_stack = crate::store::kv()
        .get(&stack_key)
        .ok()
        .flatten()
        .is_some();
    let mut stack: Vec<(String, bool)> = crate::store::kv()
        .get(&stack_key)
        .ok()
        .flatten()
        .and_then(|v| serde_json::from_slice(&v).ok())
        .unwrap_or_else(|| vec![(String::new(), false)]);

    // Re-arm BEFORE the walk when resuming a persisted mid-walk stack:
    // cleanup tasks have been dying to the 30s host deadline (KV/webhook
    // contention under a busy verify/stats queue), and a death before the
    // tail enqueue silently killed the whole chain — the stash never got
    // released and plan_move never ran for the rest of the run. With the
    // successor already queued, a mid-walk death self-heals on the next
    // attempt. Fresh walks (no persisted stack) don't pre-arm: only the
    // done branch releases, and a done cycle's stray successor does one
    // harmless extra sweep before ending the chain.
    if had_stack {
        if let Err(e) = crate::wasm::enqueue_cleanup_task(library_id) {
            crate::wasm::log_warn(&format!("cleanup: successor re-arm failed: {e}"));
        }
    }

    let mut deleted: usize = crate::store::kv()
        .get(&deleted_key)
        .ok()
        .flatten()
        .and_then(|v| String::from_utf8(v).ok())
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let mut merged: usize = crate::store::kv()
        .get(&merged_key)
        .ok()
        .flatten()
        .and_then(|v| String::from_utf8(v).ok())
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);

    let mut excludes = cfg.exclude_paths.clone();
    let backup = cfg.backup_path.trim();
    if !backup.is_empty() {
        let root_norm = root.to_string_lossy().replace('\\', "/");
        let root_trimmed = root_norm.trim_end_matches('/');
        let b_norm = backup.replace('\\', "/");
        let b_trimmed = b_norm.trim_end_matches('/');
        if let Some(rel) = b_trimmed
            .strip_prefix(root_trimmed)
            .and_then(|s| s.strip_prefix('/'))
        {
            if !rel.is_empty() && !excludes.iter().any(|e| e == rel) {
                excludes.push(rel.to_string());
            }
        }
    }

    let budget = std::time::Duration::from_secs(15);
    let (lines, m, d, done) = crate::organizer::cleanup_walk(
        &root,
        &mut stack,
        dry,
        cfg.cleanup_no_audio_folders,
        cfg.skip_hidden_files,
        &excludes,
        budget,
    );
    merged += m;
    deleted += d;
    for l in lines {
        crate::wasm::log_info(&l);
    }

    if done {
        let _ = crate::store::kv().delete(&stack_key);
        let _ = crate::store::kv().delete(&deleted_key);
        let _ = crate::store::kv().delete(&merged_key);
        crate::wasm::log_info(&format!(
            "cleanup: {} sidecar folder(s) merged, {} no-audio folder(s) {}",
            merged,
            deleted,
            if dry { "would be deleted (dry-run)" } else { "deleted" }
        ));
        // Sweep complete: release the per-album stash group_step stashed.
        // Enqueued here (not at group time) so the burst cannot fill the queue
        // ahead of cleanup's chunked continuation.
        // Force-fingerprint reparse: the destination library's moves are part
        // of the correction (folders re-filed under the resolved artist), so
        // release as plan tasks in BOTH modes — dry produces the would-move
        // report, apply moves then enriches. Otherwise the old enrich-only
        // release (apply mode only; the stash survives a dry pass for later).
        let plan_stash_key = format!("plan.stash.{library_id}");
        if let Ok(Some(raw)) = crate::store::kv().get(&plan_stash_key) {
            if let Ok(groups) = serde_json::from_slice::<Vec<Vec<String>>>(&raw) {
                let n = crate::wasm::enqueue_plan_tasks(cfg, library_id, groups)?;
                crate::wasm::log_info(&format!(
                    "cleanup: released {n} stashed plan task(s)"
                ));
                let _ = crate::store::kv().delete(&plan_stash_key);
            } else {
                // Never fail silently here: an unparseable stash used to be
                // skipped without a trace, leaving plan_move unscheduled.
                crate::wasm::log_warn(&format!(
                    "cleanup: plan stash for library {library_id} is unparseable ({} bytes) — dropping",
                    raw.len()
                ));
                let _ = crate::store::kv().delete(&plan_stash_key);
            }
        }
        let stash_key = format!("enrich.stash.{library_id}");
        if let Ok(Some(raw)) = crate::store::kv().get(&stash_key) {
            if let Ok(groups) = serde_json::from_slice::<Vec<Vec<String>>>(&raw) {
                let force_moves =
                    cfg.force_fingerprint || cfg.force_refingerprint_unknown_artist;
                if force_moves {
                    let n = crate::wasm::enqueue_plan_tasks(cfg, library_id, groups)?;
                    crate::wasm::log_info(&format!(
                        "cleanup: released {n} stashed plan task(s) (force-fingerprint reparse)"
                    ));
                    let _ = crate::store::kv().delete(&stash_key);
                } else if !dry {
                    let n = crate::wasm::enqueue_enrich_tasks(library_id, &groups, 0, 1)?;
                    crate::wasm::log_info(&format!(
                        "cleanup: released {n} stashed enrich task(s)"
                    ));
                    let _ = crate::store::kv().delete(&stash_key);
                }
            }
        }
    } else {
        let _ =
            crate::store::kv().set(&stack_key, serde_json::to_vec(&stack).unwrap_or_default());
        let _ = crate::store::kv().set(&deleted_key, deleted.to_string().into_bytes());
        let _ = crate::store::kv().set(&merged_key, merged.to_string().into_bytes());
        if !had_stack {
            // Fresh-walk chunk: this tail enqueue is the only re-arm.
            // Resumes already armed their successor before the walk — a
            // second enqueue here would multiply cleanup tasks every chunk.
            // (Also replaces the old `?`, which swallowed the progress log
            // below whenever the enqueue failed.)
            if let Err(e) = crate::wasm::enqueue_cleanup_task(library_id) {
                crate::wasm::log_warn(&format!("cleanup: successor enqueue failed: {e}"));
            }
        }
        crate::wasm::log_info(&format!(
            "cleanup: {} merged, {} deleted so far, {} dirs remaining",
            merged,
            deleted,
            stack.len()
        ));
    }
    Ok(deleted)
}

/// Cap how many albums a single scheduled pass plans (`maxAlbumsPerRun`).
/// The budget is reset by run_pass; leftover albums are planned on later passes,
/// keeping big reorganizations incremental and playback-friendly. 0 = unlimited.
pub(super) fn apply_album_budget(cfg: &Config, groups: Vec<Vec<String>>) -> Vec<Vec<String>> {
    if cfg.max_albums_per_run == 0 {
        return groups;
    }
    let key = "run.albums.remaining";
    let remaining: i64 = crate::store::kv()
        .get(key)
        .ok()
        .flatten()
        .and_then(|v| String::from_utf8_lossy(&v).parse().ok())
        .unwrap_or(cfg.max_albums_per_run as i64);
    if remaining <= 0 {
        crate::wasm::log_info(&format!(
            "maxAlbumsPerRun ({}) reached this pass - {} album(s) deferred to a later pass",
            cfg.max_albums_per_run,
            groups.len()
        ));
        return Vec::new();
    }
    let take = (remaining as usize).min(groups.len());
    let _ = crate::store::kv().set(key, (remaining - take as i64).to_string().into_bytes());
    groups.into_iter().take(take).collect()
}

/// When Lidarr knows the artist AND has a single/EP matching the group's first
/// track, re-label a Singles plan from Lidarr's entry (canonical artist +
/// single title) instead of the parent album's tag meta.
pub(super) fn lidarr_single_relabel(
    cfg: &Config,
    info: &crate::organizer::AlbumInfo,
    files: &[(String, TrackTags)],
    plan: &mut crate::organizer::GroupPlan,
) {
    if cfg.lidarr_url.trim().is_empty() || cfg.lidarr_api_key.trim().is_empty() {
        return;
    }
    let artist = if info.album_artist.trim().is_empty() {
        match info.distinct_artists.first() {
            Some(a) => a.trim().to_string(),
            None => return,
        }
    } else {
        info.album_artist.trim().to_string()
    };
    let title = files
        .first()
        .map(|(_, t)| t.title.trim().to_string())
        .unwrap_or_default();
    if title.is_empty() {
        return;
    }
    let Some(s) = crate::lidarr::host_lidarr::find_single(cfg, &artist, &title) else {
        return;
    };
    let mut patched = info.clone();
    patched.album = s.title;
    patched.album_artist = s.artist;
    let new_dir = crate::organizer::target_album_dir(plan.bucket, &patched, cfg, &title);
    if new_dir != plan.target_dir {
        crate::wasm::log_info(&format!(
            "Lidarr single: relabelling '{}' -> '{}'",
            plan.target_dir, new_dir
        ));
        crate::organizer::relabel_plan(plan, &new_dir);
    }
}

