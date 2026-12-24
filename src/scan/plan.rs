use super::*;

/// Plan and apply file moves for a batch of album groups. Local I/O only
/// (file moves, NFO writes, rollback records). In dry-run mode, generates the
/// full report. In apply mode, posts a lightweight status and returns — network
/// enrichment is handled by `plan_enrich_step`.
pub fn plan_move_step(
    cfg: &Config,
    library_id: i32,
    groups: &[Vec<String>],
    batch_index: i32,
    batch_total: i32,
) -> Result<(), String> {
    post_phase_status(cfg, library_id, "enrich");
    let eff = crate::wasm::effective_config(cfg);
    let cfg = &eff;
    crate::wasm::log_info(&format!(
        "plan_move: batch {}/{}, {} album(s), mode={:?}",
        batch_index + 1, batch_total, groups.len(), cfg.mode
    ));
    let root = lib_root(library_id)?;
    let mut report_parts = Vec::new();
    let mut actions: Vec<serde_json::Value> = Vec::new();
    let mut total_moves = 0usize;
    let mut total_dupes = 0usize;
    let mut total_to_move = 0usize;
    let mut unknown_artist = 0usize;
    let mut last_current = String::new();
    let mut plans: Vec<serde_json::Value> = Vec::new();
    let move_start = std::time::SystemTime::now();
    let move_budget = std::time::Duration::from_secs(15);
    let task_budget = std::time::Duration::from_secs(24);

    for (gi, group) in groups.iter().enumerate() {
        if past(move_start, move_budget) {
            // Re-enqueue remaining groups.
            let remaining = &groups[gi..];
            crate::wasm::log_info(&format!(
                "plan_move: time budget hit after {} albums, re-enqueueing {} remaining",
                gi, remaining.len()
            ));
            if let Err(e) = crate::wasm::enqueue_plan_tasks(cfg, library_id, remaining.to_vec()) {
                crate::wasm::log_warn(&format!("plan_move: re-enqueue failed: {e}"));
            }
            break;
        }
        let mut files: Vec<(String, TrackTags)> = Vec::new();
        for rel in group {
            let key = file_key(library_id, rel);
            if let Ok(Some(v)) = crate::store::kv().get(&key) {
                if let Ok(val) = serde_json::from_slice::<Value>(&v) {
                    if let Some(tags) = val.get("tags") {
                        if !tags.is_null() {
                            if let Ok(t) = serde_json::from_value::<TrackTags>(tags.clone()) {
                                files.push((rel.clone(), t));
                            }
                        }
                    }
                }
            }
        }
        if files.is_empty() {
            continue;
        }
        let folder_hint = group
            .first()
            .and_then(|p| p.rsplit_once('/').map(|(d, _)| d.to_string()))
            .unwrap_or_default();
        let mut info = crate::organizer::album_info_from_tags(&files);
        if info.album.is_empty() {
            // Last segment of the source dir only; the full path would break
            // the MB lookup below (empty/wrong album -> no year, no type).
            info.album = folder_hint.rsplit('/').next().unwrap_or("").to_string();
        }
        let mb_release = if cfg.classify_from_mb
            && cfg.primary_source == crate::config::PrimarySource::MusicBrainz
        {
            if remain_ms(move_start, task_budget) >= 9_000 {
                crate::musicbrainz::lookup(&info.album_artist, &info.album, &cfg.musicbrainz_token)
            } else {
                crate::wasm::log_info("plan_move: MB classify skipped (deadline)");
                None
            }
        } else {
            None
        };
        let mb_type = mb_release
            .as_ref()
            .map(|r| {
                if r.primary_type == "Soundtrack" {
                    "Soundtrack".to_string()
                } else if r.secondary_types.iter().any(|t| {
                    t.eq_ignore_ascii_case("compilation") || t.eq_ignore_ascii_case("live")
                }) || r.primary_type == "Compilation"
                {
                    "Compilation".to_string()
                } else if r.primary_type == "Single" || r.primary_type == "EP" {
                    "Single".to_string()
                } else {
                    String::new()
                }
            })
            .unwrap_or_default();
        if cfg.lidarr_force_search_incomplete
            && !cfg.lidarr_url.trim().is_empty()
            && remain_ms(move_start, task_budget) >= 9_000
        {
            if let Some(album_id) = crate::lidarr::host_lidarr::incomplete_monitored(
                cfg,
                info.track_count,
                &info.album,
                &info.album_artist,
            ) {
                crate::wasm::log_info(&format!(
                    "Lidarr: '{}' - '{}' is incomplete and monitored; submitting AlbumSearch (album {})",
                    info.album_artist, info.album, album_id
                ));
                if remain_ms(move_start, task_budget) >= 9_000 {
                    match crate::lidarr::host_lidarr::force_search(cfg, album_id) {
                        Ok(()) => crate::wasm::log_info("Lidarr AlbumSearch submitted"),
                        Err(e) => crate::wasm::log_warn(&format!("Lidarr AlbumSearch failed: {e}")),
                    }
                }
            } else if cfg.mode == Mode::Apply
                && remain_ms(move_start, task_budget) >= 12_000
                && crate::net::throttle("lidarr-monitor-album", 5_000)
            {
                // Case B: Lidarr knows the album but doesn't monitor it —
                // turn monitoring on + AlbumSearch so it downloads. The user's
                // config routes Lidarr imports into /unsorted, where the next
                // pass processes them. Apply-mode only: monitoring is a real
                // mutation, dry-run must not reach Lidarr.
                if let Some(album_id) = crate::lidarr::host_lidarr::unmonitored_incomplete(
                    cfg,
                    info.track_count,
                    &info.album,
                    &info.album_artist,
                ) {
                    crate::wasm::log_info(&format!(
                        "Lidarr: '{}' - '{}' incomplete and unmonitored; monitoring + AlbumSearch (album {album_id})",
                        info.album_artist, info.album
                    ));
                    match crate::lidarr::host_lidarr::monitor_and_search(cfg, album_id) {
                        Ok(()) => {
                            crate::wasm::log_info("Lidarr: album monitored, AlbumSearch submitted")
                        }
                        Err(e) => crate::wasm::log_warn(&format!(
                            "Lidarr monitor+search failed: {e}"
                        )),
                    }
                }
            }
        }
        // Full release tracklist for leftover validation (cached 7d; None when
        // the budget is out or MusicBrainz fails → plain current behavior).
        let mb_tracks = mb_release
            .as_ref()
            .filter(|_| remain_ms(move_start, task_budget) >= 9_000)
            .and_then(|r| {
                crate::musicbrainz::release_tracks(&r.release_mbid, &cfg.musicbrainz_token)
            });
        let mut plan = crate::organizer::build_group_plan(
            &root,
            cfg,
            &files,
            &folder_hint,
            &mb_type,
            mb_release.as_ref().and_then(|r| r.date.as_deref()),
            mb_release.as_ref().map(|r| r.disambiguation.as_str()).unwrap_or(""),
            mb_tracks.as_deref(),
        );
        if crate::wasm::meta_only_library(cfg).is_some_and(|id| id == library_id) {
            // Destination library: singles routing is disabled there
            // (plan_singles never runs for it) and files only move under the
            // force-fingerprint reparse toggles. plan_enrich applies the same
            // rule so its post-move path mapping stays truthful.
            let force_moves = cfg.enable_library_rename
                && (cfg.force_fingerprint || cfg.force_refingerprint_unknown_artist);
            // Singles moves are structural (not fingerprint reparse) so
            // they bypass the force_moves gate; album re-organization
            // still requires it.
            if plan.bucket != crate::organizer::Bucket::Singles && !force_moves {
                plan.moves.clear();
            }
        } else if plan.bucket == crate::organizer::Bucket::Singles
            && remain_ms(move_start, task_budget) >= 9_000
        {
            lidarr_single_relabel(cfg, &info, &files, &mut plan);
        }
        total_moves += plan.moves.len();
        total_dupes += plan.duplicates.len();
        total_to_move += usize::from(!plan.moves.is_empty());
        if plan.target_dir.starts_with("Unknown Artist/") {
            unknown_artist += 1;
        }
        last_current = plan.target_dir.clone();
        report_parts.push(group_report(&plan, cfg.mode != Mode::Apply));
        if cfg.star_tally_enabled {
            let mut star_lines: Vec<String> = Vec::new();
            for (rel, _) in &files {
                let abs = root.join(rel).to_string_lossy().to_string();
                if let Some((stars, plays)) = crate::stats::host_stats::star_summary(&abs) {
                    star_lines.push(format!("    - {rel}: {stars} stars ({plays} playcount)"));
                }
            }
            if !star_lines.is_empty() {
                report_parts.push(format!(
                    "  Star ratings (tally preview):\n{}",
                    star_lines.join("\n")
                ));
            }
        }
        plans.push(serde_json::json!({
            "kind": match plan.bucket {
                crate::organizer::Bucket::Soundtrack => "soundtrack",
                crate::organizer::Bucket::Various => "various",
                crate::organizer::Bucket::Singles => "singles",
                crate::organizer::Bucket::Normal => "normal",
            },
            "album": info.album,
            "albumArtist": info.album_artist,
            "year": info.year,
            "trackCount": info.track_count,
            "target": plan.target_dir,
            "moves": plan.moves.iter().map(|m| serde_json::json!({"from": m.from, "to": m.to})).collect::<Vec<_>>(),
            "duplicates": plan.duplicates.len(),
            "leftovers": plan.leftovers.len(),
            "fillers": plan.fillers.len(),
        }));

        // D4: a perfectly-named group produces no file renames (moves empty
        // — every file already sits at its target) but still lives in the
        // SOURCE library. The cross-library folder move used to hide behind
        // the same `!moves.is_empty()` gate, so correctly-named albums never
        // left /unsorted — a drain blocker. Open the block when the folder
        // actually has somewhere else to go (roots differ); apply_group_plan
        // still only runs when there are renames to perform.
        let cross_lib_pending = !cfg.move_destination_library.trim().is_empty()
            && crate::wasm::resolve_library_id(&cfg.move_destination_library)
                .and_then(|id| lib_root(id).ok())
                .is_some_and(|dest_root| dest_root != root);
        if cfg.mode == Mode::Apply && (!plan.moves.is_empty() || cross_lib_pending) {
            if !plan.moves.is_empty() {
                crate::organizer::apply_group_plan(&root, &plan, cfg)?;
            }
            if !cfg.move_destination_library.is_empty() {
                let dest_id = crate::wasm::resolve_library_id(&cfg.move_destination_library);
                if let Some(dest_id) = dest_id {
                    let source_album_dir = root.join(&plan.target_dir);
                    if let Ok(dest_root) = lib_root(dest_id) {
                        let dest_album_dir = dest_root.join(&plan.target_dir);
                        if source_album_dir != dest_album_dir {
                            match crate::organizer::move_album_folder(&source_album_dir, &dest_album_dir) {
                                Ok(n) => {
                                    crate::wasm::log_info(&format!(
                                        "cross-library move: {} file(s) -> {}",
                                        n, cfg.move_destination_library
                                    ));
                                    actions.push(serde_json::json!({
                                        "ts": crate::state::now_ts(),
                                        "text": format!("cross-library move: {n} file(s) to {}", cfg.move_destination_library),
                                    }));
                                }
                                Err(e) => {
                                    crate::wasm::log_warn(&format!("cross-library move failed: {e}"));
                                }
                            }
                        }
                    } else {
                        crate::wasm::log_warn(&format!(
                            "cross-library move: destination \"{}\" not accessible",
                            cfg.move_destination_library
                        ));
                    }
                } else {
                    crate::wasm::log_warn(&format!(
                        "cross-library move: destination \"{}\" not found",
                        cfg.move_destination_library
                    ));
                }
            }
            for m in &plan.moves {
                actions.push(serde_json::json!({
                    "ts": crate::state::now_ts(),
                    "text": format!("moved {} -> {}", m.from, m.to),
                }));
            }
            if cfg.scan_after_album && remain_ms(move_start, task_budget) >= 6_000 {
                if let Err(e) = crate::wasm::trigger_navidrome_scan(cfg) {
                    crate::wasm::log_warn(&format!("early scan trigger failed: {e}"));
                }
            }
            let run_id = crate::wasm::current_run_id(library_id)?;
            let mut nfo_backup_key: Option<String> = None;
            let nfo_abs = root.join(&plan.target_dir).join("album.nfo");
            if let Ok(orig) = std::fs::read(&nfo_abs) {
                if let Ok(seq) = crate::state::host_state::next_seq(&run_id) {
                    let key = crate::state::backup_key(&run_id, seq);
                    if crate::store::kv().set(&key, orig).is_ok() {
                        nfo_backup_key = Some(key);
                    }
                }
            }
            for (i, m) in plan.moves.iter().enumerate() {
                crate::stats::host_stats::migrate_star_tally(
                    &root.join(&m.from).to_string_lossy(),
                    &root.join(&m.to).to_string_lossy(),
                );
                let from_dir = dirname(&m.from).to_string();
                let to_dir = dirname(&m.to).to_string();
                let mut rec = crate::state::ApplyRecord {
                    seq: 0,
                    ts: crate::state::now_ts(),
                    run_id: run_id.clone(),
                    library_id,
                    from_dir,
                    to_dir,
                    file_renames: vec![crate::state::FileRename {
                        from: basename(&m.from).to_string(),
                        to: basename(&m.to).to_string(),
                    }],
                    dir_sidecars: vec![],
                    nfo_written: if i == 0 {
                        Some(format!("{}/album.nfo", plan.target_dir))
                    } else {
                        None
                    },
                    nfo_backup: if i == 0 { nfo_backup_key.clone() } else { None },
                };
                if let Err(e) = crate::state::host_state::record_apply(&mut rec) {
                    crate::wasm::log_warn(&format!("record apply {}: {e}", m.from));
                }
            }
        } else if cfg.mode != Mode::Apply {
            for m in &plan.moves {
                actions.push(serde_json::json!({
                    "ts": crate::state::now_ts(),
                    "text": format!("would move {} -> {}", m.from, m.to),
                }));
            }
        }
    }

    // Dry-run: generate and post the full report now (no enrichment needed).
    if cfg.mode != Mode::Apply {
        let mut report_text = if report_parts.is_empty() {
            format!(
                "No albums in batch {}/{}\n",
                batch_index + 1,
                batch_total.max(1)
            )
        } else {
            report_parts.join("\n")
        };
        report_text = format!(
            "[DRY RUN] batch {}/{} - simulated, nothing changed.\n\
             Switch mode to 'apply' to execute exactly these actions.\n{}\n",
            batch_index + 1,
            batch_total.max(1),
            report_text
        );
        let run_id = crate::wasm::current_run_id(library_id).unwrap_or_default();
        report_text.push_str(&format!(
            "\n[rollback] Run ID: {run_id}\nTo undo everything in this run, set 'rollbackRunId' = {run_id} in the plugin settings, then run a pass.\n"
        ));
        if unknown_artist > 0 {
            report_text.push_str(&format!(
                "\n[warn] Unknown Artist: {unknown_artist} folder(s) unresolved (no tag/MB/filename artist).\n"
            ));
        }
        crate::wasm::save_report(&report_text, cfg.backup_retention_days as i64);
        crate::wasm::log_info(&report_text);
        let report_envelope = serde_json::json!({
            "ts": crate::state::now_ts(),
            "mode": crate::wasm::mode_label(cfg),
            "kind": "report",
            "dryRun": true,
            "batch": { "index": batch_index, "total": batch_total },
            "runId": run_id,
            "text": report_text,
            "plans": plans,
            "actions": actions,
            "libraries": [{
                "id": library_id,
                "albumsFound": groups.len(),
                "albumsToMove": total_to_move,
                "fileMoves": total_moves,
                "duplicates": total_dupes,
                "kept": 0,
                "skipped": 0
            }],
        })
        .to_string();
        crate::wasm::post_webhook(cfg, &report_envelope);
        return Ok(());
    }

    // Apply mode: post lightweight status. Enrichment is handled by
    // plan_enrich_step which gets enqueued per-album below.
    let status_json = serde_json::json!({
        "ts": crate::state::now_ts(),
        "mode": "apply",
        "inProgress": true,
        "phase": "plan",
        "batch": { "index": batch_index, "total": batch_total },
        "currentFile": last_current,
        "libraries": [{
            "id": library_id,
            "albumsFound": groups.len(),
            "albumsToMove": total_to_move,
            "fileMoves": total_moves,
            "duplicates": total_dupes,
            "kept": 0,
            "skipped": 0
        }],
        "totalAlbumsToMove": total_to_move,
        "totalFileMoves": total_moves,
        "plans": plans,
        "actions": actions,
        "warnings": [],
        "integrations": crate::wasm::integration_health(cfg),
        "tasks": crate::wasm::task_log(),
    })
    .to_string();
    crate::wasm::post_webhook(cfg, &status_json);
    Ok(())
}

/// Network-heavy enrichment for a batch of album groups: auto-tag, ReplayGain,
/// artwork, lyrics, genre, acoustic tags, essentia, Lidarr refresh, AudioMuse
/// re-sync. Runs as a separate WASM task per album to stay under the 30s
/// deadline.
pub fn plan_enrich_step(
    cfg: &Config,
    library_id: i32,
    groups: &[Vec<String>],
    batch_index: i32,
    batch_total: i32,
) -> Result<(), String> {
    post_phase_status(cfg, library_id, "enrich");
    let eff = crate::wasm::effective_config(cfg);
    let cfg = &eff;
    let root = lib_root(library_id)?;
    let meta_only = crate::wasm::meta_only_library(cfg).is_some_and(|id| id == library_id);

    // Log enrichment plan for this album.
    let mut enrichments: Vec<&str> = Vec::new();
    if cfg.auto_tag_from_mb { enrichments.push("auto-tag"); }
    if cfg.write_replaygain { enrichments.push("ReplayGain"); }
    if cfg.embed_artwork || cfg.write_cover_jpg { enrichments.push("artwork"); }
    if !cfg.lyrics_source.is_empty() { enrichments.push("lyrics"); }
    if !cfg.genre_source.is_empty() { enrichments.push("genre"); }
    if cfg.write_acoustic_tags && !cfg.audiomuse_url.trim().is_empty() { enrichments.push("acoustic-tags"); }
    if cfg.genre_source == "essentia" && !cfg.essentia_url.trim().is_empty() { enrichments.push("essentia-genres"); }
    if cfg.genre_source != "essentia" && !cfg.essentia_url.trim().is_empty() { enrichments.push("essentia-moods"); }
    if cfg.lidarr_mode == crate::config::LidarrMode::MetadataPlusRescan && !cfg.lidarr_url.trim().is_empty() { enrichments.push("lidarr-refresh"); }
    if cfg.scan_after_tag_write { enrichments.push("navidrome-rescan"); }
    if cfg.write_nfo { enrichments.push("nfo"); }
    if cfg.verify_instrumental && !cfg.essentia_url.trim().is_empty() { enrichments.push("instrumental-check"); }
    if cfg.verify_acoustic && !cfg.essentia_url.trim().is_empty() { enrichments.push("acoustic-check"); }
    crate::wasm::log_info(&format!(
        "enrich_step: batch {}/{}, {} album(s), plan: [{}]",
        batch_index + 1, batch_total, groups.len(), enrichments.join(", ")
    ));
    let mut report_parts = Vec::new();
    let mut actions: Vec<serde_json::Value> = Vec::new();
    // Collect verdicts the sidecar finished since the last poll before doing
    // new work: applied writes write titles and persist the checked flags.
    for text in essentia_poll_jobs(cfg) {
        crate::wasm::log_info(&text);
        actions.push(json!({"ts": crate::state::now_ts(), "text": text}));
    }
    if crate::store::kv()
        .list("essentia.job.")
        .map(|k| !k.is_empty())
        .unwrap_or(false)
    {
        essentia_arm_poll();
    }
    let mut total_autotags = 0usize;
    let mut total_replaygains = 0usize;
    let enrich_start = std::time::SystemTime::now();
    let enrich_budget = std::time::Duration::from_secs(15);
    let task_budget = std::time::Duration::from_secs(24);

    for group in groups {
        // Check time budget before starting each album.
        // Cached sidecar results make re-processing fast on resume.
        if past(enrich_start, enrich_budget) {
            crate::wasm::log_info("enrich_step: time budget hit, pausing (cached results on resume)");
            break;
        }
        let mut files: Vec<(String, TrackTags)> = Vec::new();
        for rel in group {
            let key = file_key(library_id, rel);
            if let Ok(Some(v)) = crate::store::kv().get(&key) {
                if let Ok(val) = serde_json::from_slice::<Value>(&v) {
                    if let Some(tags) = val.get("tags") {
                        if !tags.is_null() {
                            if let Ok(t) = serde_json::from_value::<TrackTags>(tags.clone()) {
                                files.push((rel.clone(), t));
                            }
                        }
                    }
                }
            }
        }
        if files.is_empty() {
            continue;
        }
        let folder_hint = group
            .first()
            .and_then(|p| p.rsplit_once('/').map(|(d, _)| d.to_string()))
            .unwrap_or_default();
        let mut info = crate::organizer::album_info_from_tags(&files);
        if info.album.is_empty() {
            // Last segment of the source dir only; the full path would break
            // the MB lookup below (empty/wrong album -> no year, no type).
            info.album = folder_hint.rsplit('/').next().unwrap_or("").to_string();
        }
        let mb_release = if cfg.classify_from_mb
            && cfg.primary_source == crate::config::PrimarySource::MusicBrainz
        {
            if remain_ms(enrich_start, task_budget) >= 9_000 {
                crate::musicbrainz::lookup(&info.album_artist, &info.album, &cfg.musicbrainz_token)
            } else {
                None
            }
        } else {
            None
        };
        // Same leftover validation as plan_move (KV-cached → cheap here) so
        // its post-move path mapping sees the same plan plan_move executed.
        let mb_tracks = mb_release
            .as_ref()
            .filter(|_| remain_ms(enrich_start, task_budget) >= 9_000)
            .and_then(|r| {
                crate::musicbrainz::release_tracks(&r.release_mbid, &cfg.musicbrainz_token)
            });
        let mut plan = crate::organizer::build_group_plan(&root, cfg, &files, &folder_hint, &mb_release.as_ref().map(|r| {
            if r.primary_type == "Soundtrack" { "Soundtrack".to_string() }
            else if r.secondary_types.iter().any(|t| t.eq_ignore_ascii_case("compilation") || t.eq_ignore_ascii_case("live")) || r.primary_type == "Compilation" { "Compilation".to_string() }
            else if r.primary_type == "Single" || r.primary_type == "EP" { "Single".to_string() }
            else { String::new() }
        }).unwrap_or_default(), mb_release.as_ref().and_then(|r| r.date.as_deref()), mb_release.as_ref().map(|r| r.disambiguation.as_str()).unwrap_or(""), mb_tracks.as_deref());
        if meta_only {
            // Force-fingerprint reparse + apply: plan_move in this task's
            // enqueue chain already executed the moves (dry runs never reach
            // enrich; a stale enrich enqueued before the toggles went on runs
            // without mode==apply and falls through to the safe branch).
            let keep_moves = cfg.enable_library_rename
                && (cfg.force_fingerprint || cfg.force_refingerprint_unknown_artist)
                && cfg.mode == Mode::Apply;
            if plan.bucket == crate::organizer::Bucket::Singles || !keep_moves {
                // Read-only for this plan: files stay put (singles routing is
                // disabled in the destination library; moves only run under
                // force-fingerprint reparse). Clear planned moves and point
                // the target at the group's actual directory so cover.jpg/album.nfo
                // land in place instead of a would-be folder.
                plan.moves.clear();
                if let Some(dir) = files
                    .first()
                    .and_then(|(r, _)| root.join(r).parent().map(|p| p.to_path_buf()))
                {
                    plan.target_dir = dir
                        .strip_prefix(&root)
                        .unwrap_or(&dir)
                        .to_string_lossy()
                        .replace('\\', "/");
                }
            }
        } else if plan.bucket == crate::organizer::Bucket::Singles
            && remain_ms(enrich_start, task_budget) >= 9_000
        {
            lidarr_single_relabel(cfg, &info, &files, &mut plan);
        }
        report_parts.push(group_report(&plan, false));

        // plan_move_step applied the moves before this task ran (Apply mode):
        // resolve every rel to its post-move location, including the
        // cross-library relocation to moveDestinationLibrary.
        let dest_root = (!cfg.move_destination_library.trim().is_empty())
            .then(|| crate::wasm::resolve_library_id(&cfg.move_destination_library))
            .flatten()
            .and_then(|id| lib_root(id).ok());
        let cross =
            !plan.moves.is_empty() && dest_root.as_deref().is_some_and(|d| d != root.as_path());
        let dst_of = |rel: &str| -> std::path::PathBuf {
            match &dest_root {
                Some(d) if cross => d.join(rel),
                _ => root.join(rel),
            }
        };
        let fin: std::collections::HashMap<String, std::path::PathBuf> = files
            .iter()
            .map(|(r, _)| (r.clone(), root.join(r)))
            .chain(plan.moves.iter().map(|m| (m.from.clone(), dst_of(&m.to))))
            .collect();
        let target_abs = dst_of(&plan.target_dir);
        let abs_of =
            |rel: &str| -> std::path::PathBuf { fin.get(rel).cloned().unwrap_or_else(|| root.join(rel)) };
        // Sidecar output stays with the audio: when plan_move hasn't brought
        // this group's files into the target yet, writing there would stock a
        // sidecar-only twin folder. Fall back to where the files actually are;
        // the move carries the sidecars over together with them.
        let sidecar_abs = if meta_only || crate::organizer::dir_has_audio(&target_abs) {
            target_abs.clone()
        } else {
            files
                .iter()
                .map(|(r, _)| abs_of(r))
                .find(|p| p.exists())
                .or_else(|| files.first().map(|(r, _)| root.join(r)))
                .and_then(|p| p.parent().map(|x| x.to_path_buf()))
                .unwrap_or_else(|| target_abs.clone())
        };

        if !files.is_empty() {
            if cfg.auto_tag_from_mb && remain_ms(enrich_start, task_budget) >= 9_000 {
                if let Some(rel) = &mb_release {
                    if let Some(tagged) = autotag_album(cfg, &files, rel, &info, &fin) {
                        total_autotags += tagged;
                        actions.push(serde_json::json!({
                            "ts": crate::state::now_ts(),
                            "text": format!(
                                "auto-tagged {tagged} track(s) from MusicBrainz ({})",
                                info.album
                            ),
                        }));
                    }
                }
            }
            if cfg.write_replaygain {
                let mut rg_entries: Vec<(std::path::PathBuf, f64, Option<f64>)> = Vec::new();
                for (rel, _) in &files {
                    if past(enrich_start, enrich_budget) { break; }
                    let abs = abs_of(rel);
                    // Per-track meta gate: the ReplayGain analysis ran once —
                    // never re-fetch. Also covers MP4, where the RG keys never
                    // map and the tag-presence gate can never fire.
                    if crate::tags::replaygain_present(&abs)
                        || crate::tags::is_checked(&abs, crate::tags::FLAG_REPLAYGAIN)
                    {
                        continue;
                    }
                    if let Some((gain, peak)) = replaygain_for(cfg, &sidecar_path(library_id, &abs)) {
                        if crate::tags::write_replaygain(&abs, gain, peak, cfg.overwrite_existing_tags)
                            .unwrap_or(false)
                        {
                            rg_entries.push((abs, gain, peak));
                        }
                    }
                }
                if !rg_entries.is_empty() {
                    total_replaygains += rg_entries.len();
                    if cfg.replay_gain_mode == "album" {
                        let n = rg_entries.len() as f64;
                        let album_gain = rg_entries.iter().map(|(_, g, _)| g).sum::<f64>() / n;
                        let album_peak = rg_entries
                            .iter()
                            .filter_map(|(_, _, p)| *p)
                            .fold(f64::NEG_INFINITY, f64::max);
                        for (abs, _, _) in &rg_entries {
                            if past(enrich_start, enrich_budget) { break; }
                            let peak = if album_peak.is_finite() { Some(album_peak) } else { None };
                            if crate::tags::write_replaygain_album(
                                abs,
                                album_gain,
                                peak,
                                cfg.overwrite_existing_tags,
                            )
                            .is_err()
                            {
                                crate::wasm::log_warn(&format!("write album replaygain {}", abs.display()));
                            }
                        }
                    }
                    actions.push(serde_json::json!({
                        "ts": crate::state::now_ts(),
                        "text": format!(
                            "wrote ReplayGain tags for {} track(s) ({}){}",
                            rg_entries.len(),
                            info.album,
                            if cfg.replay_gain_mode == "album" { " + album tags" } else { "" }
                        ),
                    }));
                }
            }
            if (cfg.embed_artwork || cfg.write_cover_jpg)
                && cfg.artwork_front
                && remain_ms(enrich_start, task_budget) >= 16_000
            {
                let mbid = files.iter().find_map(|(_, t)| {
                    if !t.mbid_album.trim().is_empty() {
                        Some(t.mbid_album.clone())
                    } else {
                        None
                    }
                });
                if let Some((bytes, source)) = crate::artwork::fetch_with_fallback(
                    cfg,
                    mbid.as_deref(),
                    &info.album_artist,
                    &info.album,
                ) {
                    let dir = sidecar_abs.clone();
                    let mut embedded = 0usize;
                    let mut sidecar = false;
                    if cfg.embed_artwork {
                        let first = files.first().map(|(r, _)| abs_of(r)).unwrap_or_default();
                        if cfg.overwrite_art || !crate::artwork::has_embedded(&first) {
                            for (rel, _) in files.iter() {
                                if past(enrich_start, enrich_budget) { break; }
                                let path = abs_of(rel);
                                if crate::artwork::embed(&path, bytes.clone(), crate::artwork::ArtKind::Front).is_ok() {
                                    embedded += 1;
                                }
                            }
                        }
                    }
                    if cfg.write_cover_jpg {
                        if cfg.overwrite_art || !dir.join("cover.jpg").exists() {
                            if crate::artwork::write_sidecar(&dir, bytes.clone()).is_ok() {
                                sidecar = true;
                            }
                        }
                    }
                    if embedded > 0 || sidecar {
                        actions.push(serde_json::json!({
                            "ts": crate::state::now_ts(),
                            "text": format!("artwork: {source} → {embedded} image(s){}",
                                if sidecar { " + cover.jpg" } else { "" }),
                        }));
                    }
                }
            }
            // Extra artwork kinds (Cover Art Archive only): back cover, CD
            // medium art, booklet - embedded when their toggles are on.
            if cfg.embed_artwork
                && (cfg.artwork_back || cfg.artwork_cd || cfg.artwork_booklet)
                && remain_ms(enrich_start, task_budget) >= 9_000
            {
                let mbid = files.iter().find_map(|(_, t)| {
                    if !t.mbid_album.trim().is_empty() {
                        Some(t.mbid_album.clone())
                    } else {
                        None
                    }
                });
                if let Some(mbid) = mbid {
                    let first = files.first().map(|(r, _)| abs_of(r)).unwrap_or_default();
                    // Same overwrite policy as front: one embedded picture
                    // (any kind) counts as "already has art".
                    if cfg.overwrite_art || !crate::artwork::has_embedded(&first) {
                        let mut kinds: Vec<&str> = Vec::new();
                        for (on, kind, label) in [
                            (cfg.artwork_back, crate::artwork::ArtKind::Back, "back"),
                            (cfg.artwork_cd, crate::artwork::ArtKind::Cd, "cd"),
                            (cfg.artwork_booklet, crate::artwork::ArtKind::Booklet, "booklet"),
                        ] {
                            if past(enrich_start, task_budget) {
                                break;
                            }
                            if !on {
                                continue;
                            }
                            if let Some(bytes) = crate::artwork::fetch(&mbid, kind) {
                                let mut n = 0usize;
                                for (rel, _) in files.iter() {
                                    if past(enrich_start, task_budget) {
                                        break;
                                    }
                                    if crate::artwork::embed(&abs_of(rel), bytes.clone(), kind)
                                        .is_ok()
                                    {
                                        n += 1;
                                    }
                                }
                                if n > 0 {
                                    kinds.push(label);
                                }
                            }
                        }
                        if !kinds.is_empty() {
                            actions.push(serde_json::json!({
                                "ts": crate::state::now_ts(),
                                "text": format!("artwork: embedded {} ({})", kinds.join(", "), "coverartarchive"),
                            }));
                        }
                    }
                }
            }
            // AcoustID submit: one POST per file, once ever (submit.done.*
            // dedup key in KV). Own circuit so a dead acoustid.org backs off
            // without touching verify. 12s headroom + 9s HTTP timeout keeps
            // the task under the 30s host kill.
            if cfg.acoustid_submit
                && !cfg.acoustid_api_key.trim().is_empty()
                && !cfg.acoustid_url.trim().is_empty()
                && remain_ms(enrich_start, task_budget) >= 12_000
                && !crate::net::circuit_open("acoustid-submit")
            {
                let url = format!("{}/submit", cfg.acoustid_url.trim().trim_end_matches('/'));
                let mut submitted = 0usize;
                let mut dead = false;
                for (rel, t) in &files {
                    if dead || past(enrich_start, task_budget) {
                        break;
                    }
                    if remain_ms(enrich_start, task_budget) < 12_000 {
                        break;
                    }
                    if t.mbid_recording.trim().is_empty() {
                        continue;
                    }
                    let dk = format!("submit.done.{}", abs_of(rel).display());
                    if crate::store::kv().get(&dk).ok().flatten().is_some() {
                        continue;
                    }
                    if !crate::net::throttle("acoustid-submit", 1000) {
                        break;
                    }
                    let body = serde_json::to_vec(&serde_json::json!({
                        "path": sidecar_path(library_id, &abs_of(rel)),
                        "acoustidApiKey": cfg.acoustid_api_key,
                        "recordingId": t.mbid_recording,
                    }))
                    .unwrap_or_default();
                    let req = host::http::HTTPRequest {
                        method: "POST".into(),
                        url: url.clone(),
                        headers: std::collections::HashMap::from([(
                            "Content-Type".into(),
                            "application/json".into(),
                        )]),
                        no_follow_redirects: false,
                        body,
                        timeout_ms: 9_000,
                    };
                    let ok = match host::http::send(req) {
                        Ok(Some(resp)) if resp.status_code == 200 => {
                            serde_json::from_slice::<serde_json::Value>(&resp.body)
                                .ok()
                                .and_then(|v| v.get("ok").and_then(|b| b.as_bool()))
                                .unwrap_or(false)
                        }
                        _ => false,
                    };
                    if ok {
                        let _ = crate::store::kv().set(&dk, b"1".to_vec());
                        crate::net::circuit_clear("acoustid-submit");
                        submitted += 1;
                    } else {
                        crate::net::circuit_mark_failed("acoustid-submit");
                        dead = true;
                    }
                }
                if submitted > 0 {
                    actions.push(serde_json::json!({
                        "ts": crate::state::now_ts(),
                        "text": format!("acoustid: submitted {submitted} fingerprint(s)"),
                    }));
                }
            }
            // Write verified MBIDs from the scan index into the audio files
            // (verify only stores them in KV), so later runs read identities
            // straight from tags. Once-per-path dedup; cleared on DB change.
            if remain_ms(enrich_start, task_budget) >= 9_000 {
                for (rel, t) in &files {
                    if past(enrich_start, task_budget)
                        || remain_ms(enrich_start, task_budget) < 9_000
                    {
                        break;
                    }
                    if t.mbid_album.trim().is_empty() {
                        continue;
                    }
                    let abs = abs_of(rel);
                    let dk = format!(
                        "write.mbid.{:016x}",
                        crate::state::fnv1a64(&abs.to_string_lossy())
                    );
                    if crate::store::kv().get(&dk).ok().flatten().is_some() {
                        continue;
                    }
                    if !abs.exists() {
                        continue;
                    }
                    match crate::tags::write_mbids(
                        &abs,
                        &t.mbid_album,
                        Some(t.mbid_recording.trim()),
                        cfg.overwrite_existing_tags,
                    ) {
                        Ok(()) => {
                            let _ = crate::store::kv().set(&dk, b"1".to_vec());
                        }
                        Err(e) => crate::wasm::log_warn(&format!("write mbids {}: {e}", rel)),
                    }
                }
            }
            if (cfg.lyrics_source == "lrclib" || cfg.lyrics_source == "genius")
                && remain_ms(enrich_start, task_budget) >= 11_000
            {
                let n = download_lyrics_for(
                    &plan,
                    &files,
                    &fin,
                    cfg.lyrics_format.as_str(),
                    &cfg.lyrics_source,
                    cfg,
                    enrich_start,
                    task_budget,
                );
                if n > 0 {
                    actions.push(serde_json::json!({
                        "ts": crate::state::now_ts(),
                        "text": format!("lyrics: fetched {n} sidecar(s)"),
                    }));
                }
            }
            if !cfg.genre_source.is_empty() && remain_ms(enrich_start, task_budget) >= 2_000 {
                let mbid = files.iter().find_map(|(_, t)| {
                    if !t.mbid_album.trim().is_empty() {
                        Some(t.mbid_album.clone())
                    } else {
                        None
                    }
                });
                let nfo_genres = if cfg.read_nfo {
                    crate::nfo::read_album_nfo(&sidecar_abs)
                        .map(|n| n.genres)
                        .unwrap_or_default()
                } else {
                    Vec::new()
                };
                if let Some((genres, source)) = fetch_genre_with_fallback(
                    cfg,
                    mbid.as_deref(),
                    &info.album_artist,
                    &info.album,
                    &nfo_genres,
                    enrich_start,
                    task_budget,
                ) {
                    for (rel, _tags) in files.iter() {
                        if past(enrich_start, enrich_budget) { break; }
                        let path = abs_of(rel);
                        let _ = crate::tags::write_genre(&path, &genres);
                    }
                    actions.push(serde_json::json!({
                        "ts": crate::state::now_ts(),
                        "text": format!("genre: {source} → {} tag(s)", genres.len()),
                    }));
                }
            }
            if cfg.write_acoustic_tags
                && !cfg.audiomuse_url.trim().is_empty()
                && remain_ms(enrich_start, task_budget) >= 9_000
            {
                let n = write_acoustic_tags_for(cfg, &plan, &files, &fin, enrich_start, task_budget);
                if n > 0 {
                    actions.push(serde_json::json!({
                        "ts": crate::state::now_ts(),
                        "text": format!("acoustic tags: BPM/key/mood for {n} track(s)"),
                    }));
                }
            }
            if cfg.genre_source == "essentia" && !cfg.essentia_url.trim().is_empty() {
                let n = crate::stats::host_stats::write_essentia_genres(cfg, library_id, &files, &fin, 20_000);
                if n > 0 {
                    actions.push(serde_json::json!({
                        "ts": crate::state::now_ts(),
                        "text": format!("essentia genres: {n} track(s) tagged"),
                    }));
                }
            }
            // Mood fallback: with genreSource != essentia the block above
            // never runs, and AudioMuse doesn't expose per-track mood —
            // without this the sidecar's mood prediction never reaches any
            // file (HANDOFF gap #3). write_essentia_moods is budget-capped
            // and skips files whose MOOD tag is already present.
            if cfg.genre_source != "essentia"
                && !cfg.essentia_url.trim().is_empty()
                && remain_ms(enrich_start, task_budget) >= 9_000
            {
                let n = crate::stats::host_stats::write_essentia_moods(cfg, library_id, &files, &fin, 20_000);
                if n > 0 {
                    actions.push(serde_json::json!({
                        "ts": crate::state::now_ts(),
                        "text": format!("essentia moods: {n} track(s) tagged"),
                    }));
                }
            }
            // Album tag: the plugin never wrote album at all — fill placeholder
            // forms ("[Unknown Album]", "Unknown", ????) from album_artist or
            // folder truth. Per-file resolve: a group's files may each carry
            // their own comp name (the Various Artists/Singles corpus).
            if cfg.mode == Mode::Apply && !past(enrich_start, task_budget) {
                for (rel, t) in &files {
                    if past(enrich_start, task_budget) {
                        break;
                    }
                    if !crate::tags::is_placeholder_album(&t.album) {
                        continue;
                    }
                    if !crate::wasm::should_write_tags(cfg, t.album_artist.as_str()) {
                        continue;
                    }
                    let abs = abs_of(rel);
                    let folder = abs
                        .parent()
                        .map(|p| p.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    let Some(resolved) = crate::organizer::resolve_placeholder_album(t, &folder)
                    else {
                        continue;
                    };
                    match crate::tags::fill_placeholder_album(&abs, &resolved) {
                        Ok(true) => {
                            crate::wasm::log_info(&format!(
                                "album: filled '{resolved}' -> {rel}"
                            ));
                            actions.push(json!({
                                "ts": crate::state::now_ts(),
                                "text": format!("album: filled '{resolved}'"),
                            }));
                        }
                        Ok(false) => {}
                        Err(e) => {
                            crate::wasm::log_warn(&format!("album fill {rel}: {e}"))
                        }
                    }
                }
            }
            // Music category tags (ND_HOLIDAY / ND_CLASSICAL): classify now,
            // persist in-file + registry for the proxy filter push.
            if cfg.mode == Mode::Apply && !past(enrich_start, task_budget) {
                for (rel, t) in &files {
                    if past(enrich_start, task_budget) {
                        break;
                    }
                    let abs = abs_of(rel);
                    for flag in classify_music_category(&abs, t) {
                        actions.push(json!({
                            "ts": crate::state::now_ts(),
                            "text": format!("{flag}: {}", t.title),
                        }));
                    }
                }
            }
            // Instrumental + acoustic verification via the sidecar's async
            // job API: collect the unchecked files, hand the sidecar one
            // batch, and let essentia_poll_jobs apply the verdicts (this
            // task's next run, the essentia-poll callback, or the next task
            // start). Running the analysis inline burned 25s+ of the task
            // budget per album and always timed out before a verdict came back.
            if (cfg.verify_instrumental || cfg.verify_acoustic)
                && !cfg.essentia_url.trim().is_empty()
                && !past(enrich_start, task_budget)
            {
                let mut pending: Vec<(std::path::PathBuf, String)> = Vec::new();
                for (rel, tags) in &files {
                    if tags.title.trim().is_empty() {
                        continue;
                    }
                    let abs = abs_of(rel);
                    // Custom meta flag: checked once, ever (file-resident,
                    // survives moves) + Lidarr gate — never touch tracked artists.
                    if !crate::wasm::should_write_tags(cfg, tags.album_artist.as_str()) {
                        continue;
                    }
                    let instr_done = !cfg.verify_instrumental
                        || crate::tags::is_checked(&abs, crate::tags::FLAG_INSTRUMENTAL);
                    let acous_done = !cfg.verify_acoustic
                        || crate::tags::is_checked(&abs, crate::tags::FLAG_ACOUSTIC);
                    if instr_done && acous_done {
                        continue;
                    }
                    pending.push((abs, tags.title.clone()));
                }
                for text in essentia_submit_batch(cfg, library_id, pending) {
                    crate::wasm::log_info(&text);
                    actions.push(json!({"ts": crate::state::now_ts(), "text": text}));
                }
            }
            if cfg.scan_after_tag_write && remain_ms(enrich_start, task_budget) >= 6_000 {
                if let Err(e) = crate::wasm::trigger_navidrome_scan(cfg) {
                    crate::wasm::log_warn(&format!("scan trigger failed: {e}"));
                }
            }
            if cfg.notify_audiomuse_after_run
                && !cfg.audiomuse_url.trim().is_empty()
                && remain_ms(enrich_start, task_budget) >= 9_000
            {
                match crate::audiomuse::re_sync(cfg) {
                    Ok(()) => actions.push(serde_json::json!({
                        "ts": crate::state::now_ts(),
                        "text": "audiomuse: requested re-sync".to_string(),
                    })),
                    Err(e) => crate::wasm::log_warn(&format!("AudioMuse-AI re-sync: {e}")),
                }
            }
            if cfg.lidarr_mode == crate::config::LidarrMode::MetadataPlusRescan
                && !cfg.lidarr_url.trim().is_empty()
                && !cfg.lidarr_api_key.trim().is_empty()
                && remain_ms(enrich_start, task_budget) >= 17_000
            {
                if let Some(lidar) =
                    crate::lidarr::host_lidarr::find_album(cfg, &info.album, &info.album_artist)
                {
                    if crate::net::throttle(&format!("lidarr-refresh-{}", lidar.artist_id), 300_000) {
                        match crate::lidarr::host_lidarr::refresh_artist(cfg, lidar.artist_id) {
                            Ok(()) => {
                                crate::wasm::log_info(&format!(
                                    "Lidarr: RefreshArtist submitted for {}",
                                    lidar.artist
                                ));
                                actions.push(serde_json::json!({
                                    "ts": crate::state::now_ts(),
                                    "text": format!("lidarr: RefreshArtist for {}", lidar.artist),
                                }));
                            }
                            Err(e) => crate::wasm::log_warn(&format!("Lidarr RefreshArtist failed: {e}")),
                        }
                    }
                }
                for src_artist in &info.distinct_artists {
                    if src_artist.eq_ignore_ascii_case(&info.album_artist) {
                        continue;
                    }
                    // Each source artist costs find + refresh (≤8s each).
                    if remain_ms(enrich_start, task_budget) < 17_000 {
                        break;
                    }
                    if let Some(src_album) = crate::lidarr::host_lidarr::find_album(
                        cfg,
                        &info.album,
                        src_artist,
                    ) {
                        if crate::net::throttle(
                            &format!("lidarr-refresh-{}", src_album.artist_id),
                            300_000,
                        ) {
                            match crate::lidarr::host_lidarr::refresh_artist(cfg, src_album.artist_id) {
                                Ok(()) => {
                                    crate::wasm::log_info(&format!(
                                        "Lidarr: RefreshArtist submitted for source artist {}",
                                        src_album.artist
                                    ));
                                    actions.push(serde_json::json!({
                                        "ts": crate::state::now_ts(),
                                        "text": format!("lidarr: RefreshArtist for source artist {}", src_album.artist),
                                    }));
                                }
                                Err(e) => crate::wasm::log_warn(&format!(
                                    "Lidarr RefreshArtist (source) failed: {e}"
                                )),
                            }
                        }
                    }
                }
            }
        }
        // Write NFO at the end — after ALL metadata sources have been queried.
        // This ensures the NFO contains the most complete metadata possible.
        if cfg.write_nfo {
            write_group_nfo(cfg, library_id, &plan, &files, &fin, &sidecar_abs);
            actions.push(serde_json::json!({
                "ts": crate::state::now_ts(),
                "text": "wrote album.nfo (unified metadata)".to_string(),
            }));
        }
    }

    let mut report_text = if report_parts.is_empty() {
        format!(
            "No albums in batch {}/{}\n",
            batch_index + 1,
            batch_total.max(1)
        )
    } else {
        report_parts.join("\n")
    };
    if total_autotags > 0 {
        report_text.push_str(&format!(
            "\nauto-tag: {} track(s) tagged from MusicBrainz\n",
            total_autotags,
        ));
    }
    if total_replaygains > 0 {
        report_text.push_str(&format!("\nReplayGain: {total_replaygains} track(s) tagged\n"));
    }
    let run_id = crate::wasm::current_run_id(library_id).unwrap_or_default();
    report_text.push_str(&format!(
        "\n[rollback] Run ID: {run_id}\nTo undo everything in this run, set 'rollbackRunId' = {run_id} in the plugin settings, then run a pass.\n"
    ));
    crate::wasm::save_report(&report_text, cfg.backup_retention_days as i64);
    crate::wasm::log_info(&report_text);
    let report_envelope = serde_json::json!({
        "ts": crate::state::now_ts(),
        "mode": crate::wasm::mode_label(cfg),
        "kind": "report",
        "dryRun": false,
        "batch": { "index": batch_index, "total": batch_total },
        "runId": run_id,
        "text": report_text,
        "plans": [],
        "actions": actions,
        "libraries": [{
            "id": library_id,
            "albumsFound": groups.len(),
            "albumsToMove": 0,
            "fileMoves": 0,
            "duplicates": 0,
            "kept": 0,
            "skipped": 0
        }],
    })
    .to_string();
    crate::wasm::post_webhook(cfg, &report_envelope);
    crate::wasm::log_info(&format!(
        "ENRICH: library={} batch={}/{} autotags={} replaygains={}",
        library_id,
        batch_index + 1,
        batch_total.max(1),
        total_autotags,
        total_replaygains,
    ));
    let status_json = serde_json::json!({
        "ts": crate::state::now_ts(),
        "mode": "apply",
        "inProgress": false,
        "phase": "enrich",
        "batch": { "index": batch_index, "total": batch_total },
        "warnings": [],
        "integrations": crate::wasm::integration_health(cfg),
        "tasks": crate::wasm::task_log(),
    })
    .to_string();
    crate::wasm::post_webhook(cfg, &status_json);
    // Persist a lightweight history entry so this run stays listed in the
    // webhook UI after the apply:/backup: undo data is pruned.
    if batch_index + 1 >= batch_total {
        if let Err(e) = crate::state::host_state::record_run_history(
            &run_id,
            "apply",
            library_id,
            groups.len(),
            total_autotags + total_replaygains,
        ) {
            crate::wasm::log_warn(&format!("history write failed: {e}"));
        }
        // End of the full cycle: sweep again for folders this pass's moves
        // emptied. The group-phase sweep runs BEFORE plan/apply, so anything
        // a move leaves behind would otherwise survive until the next pass.
        match crate::wasm::enqueue_cleanup_task(library_id) {
            Ok(()) => crate::wasm::log_info(
                "enrich: cycle complete, enqueued end-of-cycle cleanup sweep",
            ),
            Err(e) => crate::wasm::log_warn(&format!(
                "end-of-cycle cleanup enqueue failed: {e}"
            )),
        }
    }
    Ok(())
}

