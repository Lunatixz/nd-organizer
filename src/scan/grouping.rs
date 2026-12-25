use super::*;

/// Returns `(plan_tasks_enqueued, files_grouped)`.
pub fn group_step(cfg: &Config, library_id: i32) -> Result<(usize, usize), String> {
    let real_root = library_real_path(library_id)?;

    // Post group phase so the dashboard shows "Grouping files..."
    post_phase_status(cfg, library_id, "group");
    // ponytail: 24s of 30 — the dup reports below must never cost us the
    // enqueue_plan_tasks call at the end of this step.
    let task_start = std::time::SystemTime::now();
    let task_budget = std::time::Duration::from_secs(24);

    // Skip if verify is still active — a non-empty unverified list means verify
    // hasn't finished. If an empty `[]` marker was left behind after verify
    // completed, clear it and continue instead of stalling the organize chain.
    let unverified_key = format!("scan.unverified.{library_id}");
    if let Some(raw) = crate::store::kv().get(&unverified_key).ok().flatten() {
        let non_empty = serde_json::from_slice::<Vec<(String, i64)>>(&raw)
            .map(|list| !list.is_empty())
            .unwrap_or(!raw.is_empty() && raw != b"[]");
        if non_empty {
            crate::wasm::log_info("group_step: deferred — verify still active");
            return Ok((0, 0));
        }
        let _ = crate::store::kv().delete(&unverified_key);
    }

    // Skip if walk or index is still running — paths_key won't exist yet.
    let has_walk = crate::store::kv()
        .get(&format!("scan.walkv2.{library_id}"))
        .ok().flatten().is_some();
    let has_index_cursor = crate::store::kv()
        .get(&format!("scan.index_cursor.{library_id}"))
        .ok().flatten().is_some();
    if has_walk || has_index_cursor {
        crate::wasm::log_info("group_step: deferred — walk/index still active");
        return Ok((0, 0));
    }

    // AcoustID verification is now handled by verify_step (sidecar batch).
    // The group_step just loads verified files from KV.
    // Uses a cursor to resume across multiple task invocations.

    let indexed_key = format!("scan.indexed.{library_id}");
    let cursor_key = format!("scan.group_cursor.{library_id}");
    let entries_key = format!("scan.group_entries.{library_id}");
    let remaining_key = format!("scan.group_remaining.{library_id}");

    // Load the working list. The remaining list itself IS the cursor: each
    // task consumes the list it loads, and only a mid-list budget hit saves a
    // tail. (The old first-chunk truncation only worked when the 15s budget
    // actually hit — with fast KV reads it fell through to the completion
    // path with 500 files, deleted the 42k tail and grouped a sliver.)
    let has_remaining = crate::store::kv().get(&remaining_key).ok().flatten().is_some();

    let mut file_list: Vec<(String, i64)> = if has_remaining {
        // Resuming — load the tail left by the previous task.
        // ponytail: propagate read errors — an outage-miss must fail the task
        // (retry after reconnect), not look like an empty list ending the pass.
        let remaining: Vec<(String, i64)> = crate::store::kv()
            .get(&remaining_key)
            .map_err(|e| format!("group_step: remaining_key read failed: {e}"))?
            .and_then(|v| serde_json::from_slice(&v).ok())
            .unwrap_or_default();
        remaining
    } else {
        Vec::new()
    };
    if file_list.is_empty() {
        let paths_key = format!("scan.group_paths.{library_id}");
        let paths: Vec<String> = crate::store::kv()
            .get(&paths_key)
            .map_err(|e| format!("group_step: paths_key read failed: {e}"))?
            .and_then(|v| serde_json::from_slice(&v).ok())
            .unwrap_or_default();
        if paths.is_empty() {
            crate::wasm::log_info("group_step: indexed key empty, skipping (walk not complete yet)");
            return Ok((0, 0));
        }
        crate::wasm::log_info(&format!(
            "group_step: loaded {} files from paths key, processing...",
            paths.len()
        ));
        file_list = paths.into_iter().map(|p| (p, 0i64)).collect();
    } else {
        crate::wasm::log_info(&format!(
            "group_step: resuming from remaining list, {} files",
            file_list.len()
        ));
    }
    // Mark grouping active so is_pipeline_active holds stats/meta off the
    // queue while group tasks chain (rewritten on each budget hit, deleted
    // when the pass really completes).
    let _ = crate::store::kv().set(&cursor_key, b"0".to_vec());
    // ponytail: per-task local offset only — the saved tail carries position.
    let mut cursor: usize = 0;

    crate::wasm::log_info(&format!(
        "group_step: reading tags from cursor {}/{}...",
        cursor, file_list.len()
    ));

    // Read tags from individual KV entries in time-budgeted batches.
    let scan_start = std::time::SystemTime::now();
    // 10s, not 15: the completion path (merge + reports + plan enqueue) needs
    // the rest of the 24s budget before the 30s host deadline.
    let time_budget = std::time::Duration::from_secs(10);
    let mut entries: Vec<(String, TrackTags)> = Vec::new();
    let mut null_tags = 0usize;
    // ponytail: 500 KV reads per chunk → slow in WASM. 50 keeps each chunk under budget.
    let batch_size = 50;
    let mut hit_budget = false;

    for chunk in file_list[cursor..].chunks(batch_size) {
        if past(scan_start, time_budget) {
            hit_budget = true;
            break;
        }
        let keys: Vec<String> = chunk
            .iter()
            .map(|(rel, _)| file_key(library_id, rel))
            .collect();
        if cursor == 0 && entries.is_empty() {
            crate::wasm::log_info(&format!(
                "group_step: get_many debug: {} keys, first_key={}, first_rel={}",
                keys.len(),
                keys.first().unwrap_or(&String::new()),
                chunk.first().map(|(r, _)| r.as_str()).unwrap_or("")
            ));
        }
        match crate::store::kv().get_many(keys) {
            Ok(values) => {
                for (rel, _mtime) in chunk {
                    let key = file_key(library_id, rel);
                    if let Some(v) = values.get(&key) {
                        if let Some(t) = parse_file_tags(v) {
                            entries.push((rel.clone(), t));
                        } else {
                            null_tags += 1;
                        }
                    }
                }
            }
            Err(e) => {
                // ponytail: fail the task on kv errors — swallowing them made the
                // group phase "complete" with 0 files whenever mysql was down.
                crate::wasm::log_warn(&format!("group_step: get_many failed: {e}"));
                return Err(format!("group_step: get_many: {e}"));
            }
        }
        cursor += chunk.len();
        if cursor == batch_size || cursor.is_multiple_of(1000) {
            crate::wasm::log_info(&format!(
                "group_step: {}/{} tags read in {:?}",
                cursor, file_list.len(), since(scan_start)
            ));
        }
    }

    // Visibility for the null-tag corpus (G9): these files are skipped by
    // grouping until a re-index fills their tags (parseFilenames on keeps
    // this near-zero; without the log the drop was invisible).
    if null_tags > 0 {
        crate::wasm::log_info(&format!(
            "group_step: {null_tags} index entr(ies) with null tags skipped (re-index will fill)"
        ));
    }

    // If we hit the time budget, save remaining list and re-enqueue.
    if hit_budget {
        crate::wasm::log_info(&format!(
            "group_step: budget reached after {:?} at cursor {}, saving tail",
            since(scan_start),
            cursor
        ));
        // Save only the unprocessed remaining files — much smaller than full list.
        let remaining: Vec<(String, i64)> = file_list[cursor..].to_vec();
        let _ = crate::store::kv().set(&remaining_key, serde_json::to_vec(&remaining).unwrap_or_default());
        let _ = crate::store::kv().set(&cursor_key, cursor.to_string().into_bytes());
        // Save this chunk's entries to a numbered key to avoid O(n²)
        // reload-extend-save on every chunk. Merge at the end. Index from the
        // existing key count — entries.len() collides across tasks.
        let idx = crate::store::kv()
            .list(&format!("scan.group_entries.{library_id}."))
            .map_err(|e| format!("group_step: list group entries: {e}"))?
            .len();
        let chunk_entries_key = format!("scan.group_entries.{library_id}.{idx}");
        let _ = crate::store::kv().set(&chunk_entries_key, serde_json::to_vec(&entries).unwrap_or_default());
        crate::wasm::log_info(&format!(
            "group_step: time budget hit, {} remaining files, {} entries this chunk, re-enqueueing",
            remaining.len(), entries.len()
        ));
        crate::wasm::enqueue_group_task(library_id)?;
        return Ok((0, 0));
    }

    // All files processed — load accumulated entries from previous chunks.
    // Previous chunks saved their entries under scan.group_entries.{id}.{count}.
    let mut all_entries: Vec<(String, TrackTags)> = entries;
    // Scan for any chunk entry keys from previous invocations.
    // ponytail: propagate kv errors here — swallowing them merged partial
    // entries during an outage and planned an incomplete pass.
    let chunk_keys = crate::store::kv()
        .list(&format!("scan.group_entries.{library_id}."))
        .map_err(|e| format!("group_step: list group entries: {e}"))?;
    for k in chunk_keys {
        if let Some(v) = crate::store::kv()
            .get(&k)
            .map_err(|e| format!("group_step: read {k}: {e}"))?
        {
            if let Ok(mut prev) = serde_json::from_slice::<Vec<(String, TrackTags)>>(&v) {
                all_entries.append(&mut prev);
            }
        }
        let _ = crate::store::kv().delete(&k);
    }
    let _ = crate::store::kv().delete(&cursor_key);
    let _ = crate::store::kv().delete(&entries_key);
    let _ = crate::store::kv().delete(&remaining_key);
    let _ = crate::store::kv().delete(&format!("scan.group_entries.{library_id}"));
    // Don't delete indexed_key yet — if WASM kills us during plan enqueue,
    // group_step needs it to resume. Delete after plan tasks are enqueued.

    let total_files = all_entries.len();
    // Identity gate: files below minConfidence are split off. With
    // skipUnverified on they go to the artist's Singles folder via the
    // plan_singles task; with it off they're grouped by tags like the rest.
    type TagEntries = Vec<(String, TrackTags)>;
    let (mut verified, mut failed): (TagEntries, TagEntries) =
        all_entries
            .into_iter()
            .partition(|(_, t)| crate::identity::is_verified(t, cfg.min_confidence, None));
    if !cfg.skip_unverified {
        verified.append(&mut failed);
    }

    crate::wasm::log_info(&format!(
        "group_step: {total_files} files loaded for grouping"
    ));

    if cfg.verify_identity {
        let unverified = total_files - verified.len();
        crate::wasm::log_info(&format!(
            "group_step: verified {}/{total_files} files (unverified: {unverified})",
            verified.len()
        ));
    } else {
        crate::wasm::log_info(&format!(
            "group_step: {total_files} files loaded (verify_identity off, all accepted)"
        ));
    }

    // Report-only, nothing moves; both truncate to a partial report rather
    // than cost us the plan enqueue at the end of this step. Essentia first —
    // HTTP compares need the bigger window, cross-dup below is cheap local
    // stats per file.
    if cfg.essentia_fingerprint && !cfg.essentia_url.trim().is_empty() {
        report_essentia_duplicates(cfg, library_id, &real_root, &verified, task_start, task_budget);
        crate::wasm::log_info("group_step: essentia-dup report done");
    }
    if cfg.detect_duplicates {
        report_cross_duplicates(cfg, &real_root, &verified, task_start, task_budget);
        crate::wasm::log_info("group_step: cross-dup report done");
    }

    let meta_only = crate::wasm::meta_only_library(cfg).is_some_and(|id| id == library_id);
    let groups = crate::organizer::group_entries(&verified);
    let groups = if meta_only {
        // Read-only enrichment library: every group gets enriched, the
        // maxAlbumsPerRun move budget does not apply.
        groups
    } else {
        apply_album_budget(cfg, groups)
    };
    // Force-fingerprint folder fixup: when the album artist is a placeholder
    // (missing / Unknown / Various Artists) but every track in the group
    // resolves to one real artist, correct the album artist — file tags first,
    // then KV so every downstream reader (plan, NFO, meta_refresh, next pass)
    // sees it. plan_move then re-files folder + file names. Real album artists
    // and true (mixed) compilations are untouched.
    if cfg.force_fingerprint || cfg.force_refingerprint_unknown_artist {
        let by_rel: std::collections::HashMap<&str, &TrackTags> =
            verified.iter().map(|(r, t)| (r.as_str(), t)).collect();
        let apply_writes = cfg.mode == Mode::Apply;
        let fixup_start = std::time::SystemTime::now();
        // ponytail: ≤8s of the 24s group-task budget — file tag rewrites
        // (lofty) dominate. Checked BETWEEN groups only: file tags are written
        // before the KV patch, so a mid-group kill re-runs the whole group
        // next pass and the placeholder gate makes every write idempotent.
        let fixup_budget = std::time::Duration::from_secs(8);
        let mut collapsed = 0usize;
        let mut truncated = 0usize;
        for (gi, g) in groups.iter().enumerate() {
            if past(fixup_start, fixup_budget) {
                truncated = groups.len() - gi;
                break;
            }
            let Some(cur_aa) = g
                .iter()
                .find_map(|r| by_rel.get(r.as_str()).map(|t| t.album_artist.clone()))
            else {
                continue;
            };
            let tracks: Vec<String> = g
                .iter()
                .filter_map(|r| by_rel.get(r.as_str()).map(|t| t.artist.clone()))
                .collect();
            let new_aa = crate::organizer::collapse_album_artist(&cur_aa, &tracks).or_else(
                || {
                    // AcoustID mixed/no-match: last resort is the file name
                    // ("Rihanna Feat. Drake ..."). VA markers never qualify -
                    // a genuine compilation keeps Various Artists.
                    if !cur_aa.trim().is_empty() && !crate::tags::is_unknown_artist(&cur_aa) {
                        return None;
                    }
                    let rel0 = g.first()?;
                    let name = rel0.rsplit('/').next().unwrap_or(rel0);
                    let hint = rel0
                        .rsplit_once('/')
                        .map(|(d, _)| d.rsplit('/').next().unwrap_or(d))
                        .unwrap_or("");
                    // Repair re-parsed render pollution before this name is
                    // written into the file's album_artist tag.
                    Some(crate::organizer::repair_artist(
                        &crate::organizer::parse_file_artist(name)?,
                        "",
                        hint,
                    ))
                },
            );
            let Some(new_aa) = new_aa else {
                continue;
            };
            if apply_writes {
                let rr = std::path::Path::new(&real_root);
                for r in g {
                    if let Err(e) =
                        crate::tags::fill_placeholder_album_artist(&rr.join(r), &new_aa)
                    {
                        crate::wasm::log_warn(&format!("group: album_artist {r}: {e}"));
                    }
                }
            }
            for r in g {
                let k = file_key(library_id, r);
                if let Ok(Some(v)) = crate::store::kv().get(&k) {
                    if let Ok(mut val) = serde_json::from_slice::<Value>(&v) {
                        if let Some(obj) = val.get_mut("tags").and_then(|t| t.as_object_mut()) {
                            let same = obj
                                .get("album_artist")
                                .and_then(|a| a.as_str())
                                .map(|a| a == new_aa)
                                .unwrap_or(false);
                            if !same {
                                obj.insert(
                                    "album_artist".into(),
                                    serde_json::Value::String(new_aa.clone()),
                                );
                                let _ = crate::store::kv().set(&k, val.to_string().into_bytes());
                            }
                        }
                    }
                }
            }
            collapsed += 1;
            crate::wasm::log_info(&format!(
                "group_step: force-fingerprint fixup: '{cur_aa}' -> '{new_aa}' ({g:?})"
            ));
        }
        if collapsed > 0 {
            crate::wasm::log_info(&format!(
                "group_step: force-fingerprint fixup re-filed {collapsed} album(s) to their resolved artist"
            ));
        }
        if truncated > 0 {
            crate::wasm::log_info(&format!(
                "group_step: force-fingerprint fixup budget hit — {truncated} group(s) re-checked next pass"
            ));
        }
    }
    crate::wasm::log_info(&format!(
        "group_step: {} album groups{}, enqueueing...",
        groups.len(),
        if meta_only { " (meta-only, unbudgeted)" } else { " after budget" }
    ));
    if cfg.star_tally_enabled {
        let pruned = crate::stats::host_stats::prune_star_tallies();
        if pruned > 0 {
            crate::wasm::log_info(&format!("star: pruned {pruned} orphaned tallie(s)"));
        }
    }
    // meta_refresh reads the indexed list after plan tasks delete
    // scan.indexed — keep an owned copy for it.
    if let Ok(Some(v)) = crate::store::kv().get(&indexed_key) {
        let _ = crate::store::kv().set(&format!("scan.meta_files.{library_id}"), v);
    }
    // Sweep for folders left with no audio: sidecar leftovers merge into the
    // matching album folder (always on); deleting audio-less folders stays
    // behind cleanupNoAudioFolders. Applies to every library the pass
    // processed, meta-only included. Enqueued BEFORE the enrich/plan queue
    // so merges happen ahead of the per-album work, not hours behind it.
    crate::wasm::enqueue_cleanup_task(library_id)?;
    let enqueued = if meta_only {
        // No plan/apply for the destination library. Enrichment is STASHED
        // rather than queued: cleanup (enqueued above) chunks over a 15s
        // budget and its continuation would land behind a ~1-task-per-album
        // burst and starve for hours. cleanup's done branch releases the
        // stash, so the burst can never outrun the sweep that feeds it.
        let _ = crate::store::kv().set(
            &format!("enrich.stash.{library_id}"),
            serde_json::to_vec(&groups).unwrap_or_default(),
        );
        crate::wasm::log_info(&format!(
            "group_step: meta-only library, {} group(s) stashed for enrichment after cleanup",
            groups.len()
        ));
        0
    } else if !groups.is_empty() {
        // Stash plan groups until cleanup finishes so cleanup's 15s-budgeted
        // continuation never starves behind a per-album plan/enrich burst.
        let n_groups = groups.len();
        let _ = crate::store::kv().set(
            &format!("plan.stash.{library_id}"),
            serde_json::to_vec(&groups).unwrap_or_default(),
        );
        crate::wasm::log_info(&format!(
            "group_step: grouped {total_files} files into {n_groups} group(s) (stashed for planning after cleanup)"
        ));
        0
    } else {
        0
    };
    // Safe to delete indexed_key now — plan/enrich tasks are enqueued and group won't need it again.
    let _ = crate::store::kv().delete(&indexed_key);
    // group_paths goes too: it marks "group pending" for enable-time resume,
    // and a late/duplicate group task must no-op instead of re-grouping.
    let _ = crate::store::kv().delete(&format!("scan.group_paths.{library_id}"));
    // Identity gate queue: files below minConfidence for Singles routing.
    // Singles are a structural move (not a fingerprint reparse) so they
    // route in every library including meta-only.
    if !failed.is_empty() {
        let rels: Vec<&String> = failed.iter().map(|(r, _)| r).collect();
        crate::store::kv()
            .set(
                &format!("scan.singles.{library_id}"),
                serde_json::to_vec(&rels).unwrap_or_default(),
            )
            .map_err(|e| format!("group_step: singles queue: {e}"))?;
        crate::wasm::enqueue_singles_task(library_id)?;
        crate::wasm::log_info(&format!(
            "group_step: {} file(s) below minConfidence -> Singles queue",
            failed.len()
        ));
    }
    Ok((enqueued, total_files))
}

/// Route files below the identity threshold (minConfidence) to the artist's
/// Singles folder - the skipUnverified toggle. Drains the queue written by
/// group_step in budgeted chunks; consumed entries never stick even when
/// skipped, so the queue always converges.
pub fn plan_singles_step(cfg: &Config, library_id: i32) -> Result<(usize, usize), String> {
    let root = lib_root(library_id)?;
    // moveDestinationLibrary: singles land in the destination library, same
    // contract as plan_move_step's cross-library relocation.
    let dest_root = (!cfg.move_destination_library.trim().is_empty())
        .then(|| crate::wasm::resolve_library_id(&cfg.move_destination_library))
        .flatten()
        .and_then(|id| lib_root(id).ok())
        .unwrap_or_else(|| root.clone());
    let key = format!("scan.singles.{library_id}");
    let Some(raw) = crate::store::kv().get(&key).ok().flatten() else {
        return Ok((0, 0));
    };
    let rels: Vec<String> =
        serde_json::from_slice(&raw).map_err(|e| format!("plan_singles queue: {e}"))?;
    let start = std::time::SystemTime::now();
    // 18s, not 24: tag reads above must leave room for the apply below.
    let budget = std::time::Duration::from_secs(18);
    let mut plan = crate::organizer::GroupPlan {
        bucket: crate::organizer::Bucket::Singles,
        target_dir: cfg.singles_folder.clone(),
        ..Default::default()
    };
    let mut i = 0usize;
    while i < rels.len() {
        if past(start, budget) {
            break;
        }
        let rel = &rels[i];
        i += 1;
        // Gone (already moved by a killed predecessor, or deleted) - consume.
        if !root.join(rel).exists() {
            continue;
        }
        let Some(t) = crate::store::kv()
            .get(&file_key(library_id, rel))
            .ok()
            .flatten()
            .and_then(|v| parse_file_tags(&v))
        else {
            continue;
        };
        // Already sitting in the right artist's Singles folder - consume
        // without moving (same-library only; cross-library still owes the
        // move to dest). Files under Various Artists/Singles do NOT count:
        // singles are re-filed under an artist, never left in VA.
        let hint = rel
            .rsplit_once('/')
            .map(|(d, _)| d.rsplit('/').next().unwrap_or(d))
            .unwrap_or("");
        let aa = crate::organizer::repair_artist(&t.album_artist, &t.album, hint);
        let ta = crate::organizer::repair_artist(&t.artist, &t.album, hint);
        let artist = crate::organizer::singles_artist(&[&aa, &ta]);
        if dest_root == root && rel.starts_with(&format!("{artist}/{}/", cfg.singles_folder)) {
            continue;
        }
        let to = crate::organizer::singles_target(
            &dest_root,
            cfg,
            &t.album_artist,
            &t.artist,
            &t.album,
            rel,
        );
        if dest_root == root && to.eq_ignore_ascii_case(rel) {
            continue;
        }
        let sidecars = if cfg.rename_sidecars {
            crate::organizer::collect_sidecars(&root, rel)
        } else {
            Vec::new()
        };
        plan.moves.push(crate::organizer::FileMove {
            from: rel.clone(),
            to,
            sidecars,
        });
    }
    // Arm the successor BEFORE the apply: cross-device copies (/unsorted ->
    // /music) can blow the 30s host deadline, and a death mid-apply must not
    // strand the queue (same pattern as the cleanup pre-arm). The queue is
    // left intact here — already-moved files are consumed via !exists on the
    // next run — and trimmed only after the apply returns.
    crate::wasm::enqueue_singles_task(library_id)?;
    let moved = if cfg.mode == crate::config::Mode::Apply {
        if let Err(e) = crate::organizer::apply_group_plan_to(&root, &dest_root, &plan, cfg) {
            crate::wasm::log_warn(&format!("plan_singles: {e}"));
        }
        plan.moves.len()
    } else {
        crate::wasm::log_info(&format!(
            "plan_singles: would move {} file(s) to Singles (dry-run)",
            plan.moves.len()
        ));
        0
    };
    let remaining = rels[i..].to_vec();
    if remaining.is_empty() {
        let _ = crate::store::kv().delete(&key);
    } else {
        crate::store::kv()
            .set(&key, serde_json::to_vec(&remaining).unwrap_or_default())
            .map_err(|e| format!("plan_singles queue save: {e}"))?;
    }
    crate::wasm::log_info(&format!(
        "plan_singles: {moved} file(s) routed to Singles, {} queued",
        remaining.len()
    ));
    Ok((moved, remaining.len()))
}

/// Report files that share an audio fingerprint across the whole library
/// (possible duplicates). Only samples files whose SIZE collides, so exact
/// copies are found without reading every file fully. Report-only.
pub(super) fn report_cross_duplicates(
    cfg: &Config,
    root: &str,
    verified: &[(String, crate::tags::TrackTags)],
    start: std::time::SystemTime,
    budget: std::time::Duration,
) {
    use std::collections::HashMap;
    let mut truncated = false;
    let mut by_size: HashMap<u64, Vec<String>> = HashMap::new();
    for (rel, _) in verified {
        if remain_ms(start, budget) < 6_000 {
            truncated = true;
            break;
        }
        if let Ok(md) = std::fs::metadata(std::path::Path::new(root).join(rel)) {
            by_size.entry(md.len()).or_default().push(rel.clone());
        }
    }
    let mut fp_map: HashMap<u64, Vec<String>> = HashMap::new();
    'files: for (_, rels) in by_size.iter().filter(|(_, v)| v.len() > 1) {
        for rel in rels {
            if remain_ms(start, budget) < 6_000 {
                truncated = true;
                break 'files;
            }
            if let Some(fp) = content_fingerprint(&std::path::Path::new(root).join(rel)) {
                fp_map.entry(fp).or_default().push(rel.clone());
            }
        }
    }
    if truncated {
        crate::wasm::log_warn(&format!(
            "cross-dup: deadline hit — partial duplicate scan ({} size bucket(s) of {} file(s))",
            by_size.len(),
            verified.len()
        ));
    }
    let dupes: Vec<&Vec<String>> = fp_map.values().filter(|v| v.len() > 1).collect();
    if dupes.is_empty() {
        return;
    }
    let mut summary = String::from("nd-organizer: possible duplicate audio files:\n");
    if truncated {
        summary.push_str("  (partial: scan deadline hit, more pairs next run)\n");
    }
    for d in dupes {
        let joined = d.join(" <=> ");
        crate::wasm::log_warn(&format!("duplicate audio fingerprint: {joined}"));
        summary.push_str(&format!("  {joined}\n"));
    }
    crate::wasm::post_webhook(cfg, &summary);
}

/// Essentia audio-fingerprint duplicate/cover detection. Compares files within
/// each album group using the Essentia sidecar's spectral fingerprint endpoint.
/// Reports covers (50-95% similarity) and duplicates (>95% similarity).
pub(super) fn report_essentia_duplicates(
    cfg: &Config,
    library_id: i32,
    root: &str,
    verified: &[(String, crate::tags::TrackTags)],
    start: std::time::SystemTime,
    budget: std::time::Duration,
) {
    let base = cfg.essentia_url.trim().trim_end_matches('/');
    if base.is_empty() {
        return;
    }
    let groups = crate::organizer::group_entries(verified);
    let mut covers = Vec::new();
    let mut dupes = Vec::new();
    let mut truncated = false;
    for group in &groups {
        // Compare each pair within the group (cap at 20 files to avoid O(n^2) explosion).
        let limit = group.len().min(20);
        for i in 0..limit {
            for j in (i + 1)..limit {
                // Gate with room for one full capped compare — the 30s task
                // deadline kills everything past it.
                if remain_ms(start, budget) < 9_000 {
                    truncated = true;
                    break;
                }
                let abs_a = std::path::Path::new(root).join(&group[i]);
                let abs_b = std::path::Path::new(root).join(&group[j]);
                let body = serde_json::json!({
                    "path_a": sidecar_path(library_id, &abs_a),
                    "path_b": sidecar_path(library_id, &abs_b),
                });
                let mut headers = std::collections::HashMap::new();
                headers.insert("Content-Type".into(), "application/json".into());
                let req = host::http::HTTPRequest {
                    method: "POST".into(),
                    url: format!("{}/compare", base),
                    headers,
                    no_follow_redirects: false,
                    body: body.to_string().into_bytes(),
                    timeout_ms: cap_ms(start, budget, 8_000),
                };
                if let Ok(Some(resp)) = host::http::send(req) {
                    if resp.status_code == 200 {
                        if let Ok(val) = serde_json::from_slice::<serde_json::Value>(&resp.body) {
                            let sim = val.get("similarity").and_then(|s| s.as_f64()).unwrap_or(0.0);
                            if sim >= 0.95 {
                                dupes.push(format!("{} <=> {} ({:.0}%)", group[i], group[j], sim * 100.0));
                            } else if sim >= 0.5 {
                                covers.push(format!("{} <=> {} ({:.0}%)", group[i], group[j], sim * 100.0));
                            }
                        }
                    }
                }
            }
            if truncated {
                break;
            }
        }
        if truncated {
            break;
        }
    }
    if truncated {
        crate::wasm::log_warn(&format!(
            "essentia-dup: deadline hit — {} pair(s) compared, partial duplicate pass this run",
            dupes.len() + covers.len()
        ));
    }
    if !dupes.is_empty() {
        let summary = format!("nd-organizer: Essentia duplicate audio:\n  {}", dupes.join("\n  "));
        for d in &dupes {
            crate::wasm::log_warn(&format!("essentia duplicate: {d}"));
        }
        crate::wasm::post_webhook(cfg, &summary);
    }
    if !covers.is_empty() {
        let summary = format!("nd-organizer: Essentia possible covers:\n  {}", covers.join("\n  "));
        for c in &covers {
            crate::wasm::log_info(&format!("essentia cover: {c}"));
        }
        crate::wasm::post_webhook(cfg, &summary);
    }
}

/// Cheap content fingerprint: file size + first/last 8 KiB (only read for
/// size-colliding files, so it stays cheap even on large libraries).
pub(super) fn content_fingerprint(path: &std::path::Path) -> Option<u64> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(path).ok()?;
    let size = f.metadata().ok()?.len();
    let mut head = [0u8; 8192];
    let hlen = f.read(&mut head).ok()?;
    let mut tail = [0u8; 8192];
    let tlen = if size > 16384 {
        f.seek(SeekFrom::End(-8192)).ok()?;
        f.read(&mut tail).ok()?
    } else {
        0
    };
    Some(crate::state::fnv1a64(&format!("{size}|{hlen}|{tlen}")))
}

