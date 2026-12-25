use super::*;

/// Background metadata refresh: enrich files in all libraries without organizing.
/// When the organize pipeline is idle, this updates tags, NFOs, artwork,
/// lyrics, genre, and other metadata for files across all Navidrome libraries.
/// No file moves or renaming — just gather and save.
pub fn meta_refresh_step(cfg: &Config, library_id: i32) -> Result<String, String> {
    let eff = crate::wasm::effective_config(cfg);
    let cfg = &eff;
    let root = lib_root(library_id)?;

    // Collect finished instrumental/acoustic verdicts first — even when this
    // sweep defers or cools down, applied checks must not wait for a full pass.
    for text in essentia_poll_jobs(cfg) {
        crate::wasm::log_info(&text);
    }
    if crate::store::kv()
        .list("essentia.job.")
        .map(|k| !k.is_empty())
        .unwrap_or(false)
    {
        essentia_arm_poll();
    }

    // Skip if the organize pipeline is active (walk/index/verify/group in progress).
    // meta_refresh and organize share the same queue — running meta_refresh
    // during any organize phase blocks the pipeline and stalls the run.
    let has_walk_files = crate::store::kv()
        .get(&format!("scan.walkfiles.{library_id}"))
        .ok().flatten().is_some();
    let has_walk_stack = crate::store::kv()
        .get(&format!("scan.walkv2.{library_id}"))
        .ok().flatten().is_some();
    let has_index_cursor = crate::store::kv()
        .get(&format!("scan.index_cursor.{library_id}"))
        .ok().flatten().is_some();
    let has_unverified = crate::store::kv()
        .get(&format!("scan.unverified.{library_id}"))
        .ok().flatten().is_some();
    let has_group_cursor = crate::store::kv()
        .get(&format!("scan.group_cursor.{library_id}"))
        .ok().flatten().is_some();
    if has_walk_files || has_walk_stack || has_index_cursor || has_unverified || has_group_cursor {
        return Ok("meta_refresh: deferred — organize pipeline active".into());
    }

    // Cooldown: skip the full-library sweep until N days after the last
    // COMPLETE pass (0 = disabled). New files/gaps from organize passes are
    // enriched by plan_enrich regardless — this only throttles the recurring
    // cron-driven sweep over unchanged files.
    let cooldown_days = cfg.meta_refresh_cooldown_days;
    if cooldown_days > 0 {
        let last_done = crate::store::kv()
            .get(&format!("meta_refresh.last_done.{library_id}"))
            .ok()
            .flatten()
            .and_then(|v| String::from_utf8(v).ok())
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(0);
        // last_done == 0 → never completed a pass → no cooldown (first run).
        let elapsed = crate::state::now_ts().saturating_sub(last_done);
        if last_done > 0 && elapsed < cooldown_days * 86_400 {
            return Ok(format!(
                "meta_refresh: cooling down — last complete pass {} day(s) ago, cooldown {cooldown_days} day(s)",
                (elapsed + 86_399) / 86_400
            ));
        }
    }

    // Load the file list for this library. group_step copies scan.indexed.*
    // to scan.meta_files.* and deletes the original, so prefer the meta copy
    // and fall back to indexed (mid-pipeline resume, pre-group state).
    let cursor_key = format!("scan.meta_cursor.{library_id}");
    let load_list = |key: &str| -> Vec<(String, i64)> {
        crate::store::kv()
            .get(key)
            .ok()
            .flatten()
            .and_then(|v| serde_json::from_slice(&v).ok())
            .unwrap_or_default()
    };
    let mut file_list = load_list(&format!("scan.meta_files.{library_id}"));
    if file_list.is_empty() {
        file_list = load_list(&format!("scan.indexed.{library_id}"));
    }

    if file_list.is_empty() {
        return Ok("meta_refresh: no indexed files for this library".into());
    }

    // Resume from cursor.
    let mut cursor: usize = crate::store::kv()
        .get(&cursor_key)
        .ok()
        .flatten()
        .and_then(|v| String::from_utf8(v).ok())
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    if cursor > file_list.len() {
        cursor = 0;
    }

    let budget = std::time::Duration::from_secs(15);
    let start = std::time::SystemTime::now();
    let mut processed = 0usize;
    let mut refreshed = 0usize;
    let mut art_written = 0usize;
    let mut nfo_written = 0usize;
    let mut seen_dirs: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut dir_files_cache: std::collections::HashMap<String, Vec<(String, TrackTags)>> =
        std::collections::HashMap::new();
    // Files whose instrumental/acoustic verdict is still pending — submitted
    // as one sidecar batch after the chunk (verdicts land via the poll chain).
    let mut pending_checks: Vec<(std::path::PathBuf, String)> = Vec::new();

    crate::wasm::log_info(&format!(
        "meta_refresh: library={} starting at {}/{}, {} files total",
        library_id, cursor, file_list.len(), file_list.len()
    ));

    // Process files with time budget.
    while cursor < file_list.len() {
        if past(start, budget) {
            break;
        }

        let (rel, _mtime) = &file_list[cursor];
        let abs = root.join(rel);

        // Check if file exists and is readable.
        if !abs.exists() {
            cursor += 1;
            continue;
        }

        // Album-level ops (once per dir per chunk, on the dir's first file),
        // BEFORE the per-file network ops: a failing endpoint in the per-file
        // block can burn the whole budget, and if the dir-op ran after it the
        // 12s entry gate would break forever on the same file (cursor stall).
        // Here the gate always sees a fresh budget on the first file of a
        // chunk, so at least one dir-op is attempted per chunk and the cursor
        // keeps moving even when sidecars are down. The 12s gate still defers
        // a mid-chunk dir (cursor not advanced → next chunk resumes there
        // with a full budget); per-file gates below are idempotent and cheap
        // to redo. The dir-op runs before the genre fetch too, so a freshly
        // written genre-less album.nfo feeds nfo_genres the same iteration.
        let dir_rel = dirname(rel).to_string();
        if !seen_dirs.contains(&dir_rel) {
            let dir_abs = root.join(&dir_rel);
            // Representative file: the dir's first file in the list (same
            // policy as plan_enrich).
            let rep_rel = file_list
                .iter()
                .map(|(r, _)| r.as_str())
                .find(|r| dirname(r) == dir_rel);
            let rep_abs = rep_rel.map(|r| root.join(r));
            let had_art = rep_abs.as_deref().map(crate::artwork::has_embedded).unwrap_or(false);
            let side_exists = dir_abs.join("cover.jpg").exists();
            let front_on = cfg.artwork_front && (cfg.embed_artwork || cfg.write_cover_jpg);
            let extras_on =
                cfg.embed_artwork && (cfg.artwork_back || cfg.artwork_cd || cfg.artwork_booklet);
            let need_embed = front_on && cfg.embed_artwork && !had_art;
            let need_side = front_on && cfg.write_cover_jpg && !side_exists;
            // Missing NFO, or one with empty genres (heals partial data from
            // an interrupted pass).
            let nfo_state = cfg.write_nfo
                && match crate::nfo::read_album_nfo(&dir_abs) {
                    None => true,
                    Some(n) => n.genres.is_empty(),
                };
            let any = nfo_state || need_embed || need_side || (extras_on && !had_art);
            if any && remain_ms(start, budget) < 12_000 {
                break;
            }
            if any {
                let dir_files = dir_files_cache.entry(dir_rel.clone()).or_insert_with(|| {
                    file_list
                        .iter()
                        .filter(|(r, _)| dirname(r) == dir_rel)
                        .filter_map(|(r, _)| {
                            crate::tags::read_tags(&root.join(r)).map(|t| (r.clone(), t))
                        })
                        .collect()
                });
                if !dir_files.is_empty() {
                    let info = crate::organizer::album_info_from_tags(dir_files);
                    let album = if info.album.is_empty() {
                        basename(&dir_rel).to_string()
                    } else {
                        info.album.clone()
                    };
                    let mbid = dir_files.iter().find_map(|(_, t)| {
                        if !t.mbid_album.trim().is_empty() {
                            Some(t.mbid_album.clone())
                        } else {
                            None
                        }
                    });

                    // Front artwork + cover.jpg sidecar — only when missing.
                    if need_embed || need_side {
                        if let Some((bytes, source)) = crate::artwork::fetch_with_fallback(
                            cfg,
                            mbid.as_deref(),
                            &info.album_artist,
                            &album,
                        ) {
                            let mut embedded = 0usize;
                            let mut sidecar = false;
                            if need_embed {
                                for (r, _) in dir_files.iter() {
                                    if past(start, budget) {
                                        break;
                                    }
                                    if crate::artwork::embed(
                                        &root.join(r),
                                        bytes.clone(),
                                        crate::artwork::ArtKind::Front,
                                    )
                                    .is_ok()
                                    {
                                        embedded += 1;
                                    }
                                }
                            }
                            if need_side
                                && crate::artwork::write_sidecar(&dir_abs, bytes.clone()).is_ok()
                            {
                                sidecar = true;
                            }
                            if embedded > 0 || sidecar {
                                crate::wasm::log_info(&format!(
                                    "meta_refresh: artwork {source} → {embedded} image(s){} — {dir_rel}",
                                    if sidecar { " + cover.jpg" } else { "" }
                                ));
                                art_written += 1;
                                refreshed += 1;
                            }
                        }
                    }
                    // Extra kinds: gated on the rep's CURRENT embedded state —
                    // after a successful front embed this must skip, because
                    // embedding Back replaces picture 0 (the front cover).
                    if let (Some(mbid), Some(rep)) = (mbid.as_deref(), rep_abs.as_deref()) {
                        if extras_on && !crate::artwork::has_embedded(rep) {
                            let mut kinds: Vec<&str> = Vec::new();
                            for (on, kind, label) in [
                                (cfg.artwork_back, crate::artwork::ArtKind::Back, "back"),
                                (cfg.artwork_cd, crate::artwork::ArtKind::Cd, "cd"),
                                (cfg.artwork_booklet, crate::artwork::ArtKind::Booklet, "booklet"),
                            ] {
                                if past(start, budget) {
                                    break;
                                }
                                if !on {
                                    continue;
                                }
                                if let Some(bytes) = crate::artwork::fetch(mbid, kind) {
                                    let mut n = 0usize;
                                    for (r, _) in dir_files.iter() {
                                        if past(start, budget) {
                                            break;
                                        }
                                        if crate::artwork::embed(&root.join(r), bytes.clone(), kind)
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
                                crate::wasm::log_info(&format!(
                                    "meta_refresh: artwork embedded {} (coverartarchive) — {dir_rel}",
                                    kinds.join(", ")
                                ));
                                art_written += 1;
                                refreshed += 1;
                            }
                        }
                    }
                    // album.nfo — only when missing or genre-less; a complete
                    // NFO is never rewritten (cheap local write otherwise).
                    if nfo_state {
                        let plan = crate::organizer::GroupPlan {
                            target_dir: dir_rel.clone(),
                            ..Default::default()
                        };
                        let mut fin = std::collections::HashMap::new();
                        for (r, _) in dir_files.iter() {
                            fin.insert(r.clone(), root.join(r));
                        }
                        write_group_nfo(cfg, library_id, &plan, dir_files, &fin, &dir_abs);
                        crate::wasm::log_info(&format!(
                            "meta_refresh: wrote album.nfo — {dir_rel}"
                        ));
                        nfo_written += 1;
                        refreshed += 1;
                    }
                }
            }
            seen_dirs.insert(dir_rel);
        }

        // Verify-first: read what is actually on the file (the index KV may
        // predate tag writes) and process only the missing pieces. Refresh
        // never assumes an organize pass ran on this file before, and never
        // re-processes values already present — overwrite refresh lives in
        // organize passes, not here.
        let file_tags = crate::store::kv()
            .get(&file_key(library_id, rel))
            .ok()
            .flatten()
            .and_then(|v| parse_file_tags(&v));
        let cur = crate::tags::read_tags(&abs);

        if let Some(cur) = cur.as_ref() {
            let mut changed = false;
            let cur_title = cur.title.clone();

            // ReplayGain: only when the track gain tag is missing AND the
            // per-track meta flag says the analysis never ran.
            if cfg.write_replaygain
                && !past(start, budget)
                && !crate::tags::replaygain_present(&abs)
                && !crate::tags::is_checked(&abs, crate::tags::FLAG_REPLAYGAIN)
            {
                if let Some((gain, peak)) = replaygain_for(cfg, &sidecar_path(library_id, &abs)) {
                    if crate::tags::write_replaygain(&abs, gain, peak, cfg.overwrite_existing_tags)
                        .unwrap_or(false)
                    {
                        changed = true;
                    }
                }
            }

            // Genre: only when the file has no genre tag. Same fallback chain
            // as plan_enrich (musicbrainz → discogs → theaudiodb → nfo).
            let mut genre_filled = !cur.genre.trim().is_empty();
            if !genre_filled && !cfg.genre_source.is_empty() && !past(start, budget) {
                let g_artist = if !cur.album_artist.trim().is_empty() {
                    cur.album_artist.clone()
                } else {
                    cur.artist.clone()
                };
                let g_mbid = if !cur.mbid_album.trim().is_empty() {
                    Some(cur.mbid_album.clone())
                } else {
                    None
                };
                let nfo_genres = if cfg.read_nfo {
                    crate::nfo::read_album_nfo(&root.join(dirname(rel)))
                        .map(|n| n.genres)
                        .unwrap_or_default()
                } else {
                    Vec::new()
                };
                if let Some((genres, _source)) = fetch_genre_with_fallback(
                    cfg,
                    g_mbid.as_deref(),
                    &g_artist,
                    &cur.album,
                    &nfo_genres,
                    start,
                    budget,
                ) {
                    if crate::tags::write_genre(&abs, &genres).is_ok() {
                        genre_filled = true;
                        changed = true;
                    }
                }
            }

            // Acoustic tags (AudioMuse): only when BPM/key/mood/energy has a
            // gap. The AudioMuse 7d KV cache bounds repeat requests for values
            // the service never returns.
            if cfg.write_acoustic_tags
                && !cfg.audiomuse_url.trim().is_empty()
                && !past(start, budget)
                && remain_ms(start, budget) >= 9_000
                && crate::wasm::should_write_tags(cfg, &cur.album_artist)
                && crate::tags::acoustic_missing(&abs)
            {
                if let Some(ac) = crate::audiomuse::fetch(cfg, &cur.artist, &cur.title) {
                    match crate::audiomuse::write_tags(&abs, &ac, cfg.overwrite_existing_tags) {
                        Ok(()) => changed = true,
                        Err(e) => crate::wasm::log_warn(&format!("acoustic tags for {rel}: {e}")),
                    }
                }
            }

            // Essentia genres: only when the genre is still missing after the
            // fallback chain, with a bounded timeout so a dead sidecar cannot
            // blow the 15s chunk budget. ponytail: fills genre/mood (+BPM/key
            // when the toggles are on); mood-only gaps wait for passes.
            if cfg.genre_source == "essentia"
                && !cfg.essentia_url.trim().is_empty()
                && !genre_filled
                && !past(start, budget)
                && remain_ms(start, budget) >= 9_000
            {
                let files1 = vec![(rel.clone(), cur.clone())];
                let mut fin1 = std::collections::HashMap::new();
                fin1.insert(rel.clone(), abs.clone());
                if crate::stats::host_stats::write_essentia_genres(
                    cfg,
                    library_id,
                    &files1,
                    &fin1,
                    cap_ms(start, budget, 8_000),
                ) > 0
                {
                    changed = true;
                }
            }

            // Mood fallback (genreSource != essentia): AudioMuse doesn't
            // expose per-track mood, so this is the only writer. Budget-capped
            // + skips files whose MOOD tag is already present.
            if cfg.genre_source != "essentia"
                && !cfg.essentia_url.trim().is_empty()
                && !past(start, budget)
                && remain_ms(start, budget) >= 9_000
            {
                let files1 = vec![(rel.clone(), cur.clone())];
                let mut fin1 = std::collections::HashMap::new();
                fin1.insert(rel.clone(), abs.clone());
                if crate::stats::host_stats::write_essentia_moods(
                    cfg,
                    library_id,
                    &files1,
                    &fin1,
                    cap_ms(start, budget, 8_000),
                ) > 0
                {
                    changed = true;
                }
            }

            // MBIDs verified at scan time live in the index — write them into
            // the file when the tags still lack them.
            if let Some(idx) = file_tags.as_ref() {
                if !idx.mbid_album.trim().is_empty()
                    && (cur.mbid_album.trim().is_empty() || cur.mbid_recording.trim().is_empty())
                    && !past(start, budget)
                    && abs.exists()
                {
                    match crate::tags::write_mbids(
                        &abs,
                        &idx.mbid_album,
                        Some(idx.mbid_recording.trim()),
                        cfg.overwrite_existing_tags,
                    ) {
                        Ok(()) => changed = true,
                        Err(e) => crate::wasm::log_warn(&format!("write mbids {rel}: {e}")),
                    }
                }
            }

            // Album tag: fill placeholder forms from album_artist/folder truth
            // (the plugin had no album writer at all — "[Unknown Album]"
            // survived every pass, on every library).
            if !past(start, budget)
                && crate::tags::is_placeholder_album(&cur.album)
                && crate::wasm::should_write_tags(cfg, &cur.album_artist)
            {
                let folder = abs
                    .parent()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_default();
                if let Some(resolved) = crate::organizer::resolve_placeholder_album(cur, &folder)
                {
                    match crate::tags::fill_placeholder_album(&abs, &resolved) {
                        Ok(true) => {
                            crate::wasm::log_info(&format!(
                                "album: filled '{resolved}' -> {rel}"
                            ));
                            changed = true;
                        }
                        Ok(false) => {}
                        Err(e) => {
                            crate::wasm::log_warn(&format!("album fill {rel}: {e}"))
                        }
                    }
                }
            }

            // Music category tags (ND_HOLIDAY / ND_CLASSICAL) for the proxy
            // filter push — presence-only, re-evaluated every pass.
            if !past(start, budget) {
                let _ = classify_music_category(&abs, cur);
            }

            // Instrumental + acoustic verification: collect instead of
            // checking inline — multi-second analysis burned the chunk's
            // budget here and timed out before any verdict came back. The
            // batch is submitted after the loop; verdicts arrive via the
            // poll chain (essentia-poll callback / next run's poll-at-start).
            // cur_title only tracks title writes — genre/RG/mbid writes never
            // touch it, so the value here is still the file's title.
            if (cfg.verify_instrumental || cfg.verify_acoustic)
                && !cfg.essentia_url.trim().is_empty()
                && !cur_title.trim().is_empty()
                && !past(start, budget)
                // Custom meta flag: checked once, ever (file-resident, survives
                // moves) + Lidarr gate — never touch tracked artists.
                && crate::wasm::should_write_tags(cfg, &cur.album_artist)
            {
                let instr_done = !cfg.verify_instrumental
                    || crate::tags::is_checked(&abs, crate::tags::FLAG_INSTRUMENTAL);
                let acous_done = !cfg.verify_acoustic
                    || crate::tags::is_checked(&abs, crate::tags::FLAG_ACOUSTIC);
                if !(instr_done && acous_done) {
                    pending_checks.push((abs.clone(), cur_title.clone()));
                }
            }

            if changed {
                refreshed += 1;
            }
        }

        cursor += 1;
        processed += 1;
    }

    // Hand the collected files to the sidecar's async job API; verdicts are
    // applied by the poll chain, not here.
    for text in essentia_submit_batch(cfg, library_id, pending_checks) {
        crate::wasm::log_info(&text);
    }

    // One rescan for the whole chunk (not per file) — same gate plan_enrich
    // uses, only when this chunk actually wrote something.
    if cfg.scan_after_tag_write && refreshed > 0 && remain_ms(start, budget) >= 6_000 {
        if let Err(e) = crate::wasm::trigger_navidrome_scan(cfg) {
            crate::wasm::log_warn(&format!("trigger_navidrome_scan: {e}"));
        }
    }

    // Save cursor for resume.
    if cursor < file_list.len() {
        let _ = crate::store::kv().set(&cursor_key, cursor.to_string().into_bytes());
        crate::wasm::enqueue_meta_refresh(library_id)?;
        crate::wasm::log_info(&format!(
            "meta_refresh: library={} processed={}, refreshed={}, art={}, nfo={}, cursor={}/{}, re-enqueueing",
            library_id, processed, refreshed, art_written, nfo_written, cursor, file_list.len()
        ));
        Ok(format!("meta_refresh: {processed} files processed, {refreshed} refreshed ({art_written} artwork, {nfo_written} nfo), {}/{}/{} remaining", cursor, file_list.len(), file_list.len()))
    } else {
        let _ = crate::store::kv().delete(&cursor_key);
        // Stamp the cooldown clock — only a COMPLETE pass starts it.
        let _ = crate::store::kv().set(
            &format!("meta_refresh.last_done.{library_id}"),
            crate::state::now_ts().to_string().into_bytes(),
        );
        crate::wasm::log_info(&format!(
            "meta_refresh: library={} complete, processed={}, refreshed={}, art={}, nfo={}",
            library_id, processed, refreshed, art_written, nfo_written
        ));
        Ok(format!("meta_refresh: complete, {processed} files processed, {refreshed} refreshed ({art_written} artwork, {nfo_written} nfo)"))
    }
}

/// Auto-tag a group's tracks from the MusicBrainz release tracklist, filling
/// only genuinely-missing fields (title/artist/recording MBID/release MBID).
/// Apply mode writes (atomically); dry-run only counts what would change.
/// Returns Some(count) when any track was/would be tagged.
pub(super) fn autotag_album(
    cfg: &Config,
    files: &[(String, crate::tags::TrackTags)],
    rel: &crate::musicbrainz::MbRelease,
    info: &crate::organizer::AlbumInfo,
    fin: &std::collections::HashMap<String, std::path::PathBuf>,
) -> Option<usize> {
    let tracks = crate::musicbrainz::release_tracks(&rel.release_mbid, &cfg.musicbrainz_token)?;
    if tracks.is_empty() {
        return None;
    }
    let dry = cfg.mode != Mode::Apply;
    let mut tagged = 0usize;
    for (relpath, ft) in files {
        // Match the MB track by embedded track number, else global position.
        let mbt = ft
            .track
            .and_then(|n| tracks.iter().find(|t| t.number == Some(n) || t.position == Some(n)))
            .or_else(|| tracks.first());
        let Some(mbt) = mbt else { continue };
        // Placeholder titles ("Unknown (9)") count as missing too — MB is the
        // authority once it matched (the old empty-only gate skipped every
        // non-empty placeholder forever).
        if crate::tags::is_placeholder_title(&ft.title) || ft.mbid_recording.trim().is_empty() {
            if dry {
                tagged += 1;
            } else {
                let Some(abs) = fin.get(relpath) else { continue };
                match crate::tags::fill_missing_from_mb(
                    abs,
                    &mbt.title,
                    &mbt.artist,
                    &rel.title,
                    &mbt.recording_mbid,
                    &rel.release_mbid,
                ) {
                    Ok(true) => tagged += 1,
                    Ok(false) => {}
                    Err(e) => crate::wasm::log_warn(&format!("auto-tag {}: {e}", relpath)),
                }
            }
        }
    }
    if tagged > 0 {
        crate::wasm::log_info(&format!(
            "auto-tag: {tagged} track(s) {} from MusicBrainz ({})",
            if dry { "would be tagged" } else { "tagged" },
            info.album
        ));
        Some(tagged)
    } else {
        None
    }
}

/// Ask the acoustid sidecar's `/replaygain` endpoint for a file's loudness
/// (ffmpeg EBU R128). Returns (gain dB, peak) where gain is derived from the
/// configured reference. Cached per path for 7 days.
pub(super) fn replaygain_for(cfg: &Config, abs_path: &str) -> Option<(f64, Option<f64>)> {
    if cfg.acoustid_url.trim().is_empty() {
        return None;
    }
    let cache_key = format!("rg:{:016x}", crate::state::fnv1a64(abs_path));
    if let Ok(Some(v)) = crate::store::kv().get(&cache_key) {
        if let Ok(val) = serde_json::from_slice::<Value>(&v) {
            if let Some(integrated) = val.get("integrated").and_then(|g| g.as_f64()) {
                let peak = val.get("peak").and_then(|p| p.as_f64());
                return Some((cfg.replay_gain_reference - integrated, peak));
            }
        }
    }
    let base = cfg.acoustid_url.trim_end_matches('/');
    let body = serde_json::json!({ "path": abs_path }).to_string();
    let req = host::http::HTTPRequest {
        method: "POST".into(),
        url: format!("{base}/replaygain"),
        headers: std::collections::HashMap::new(),
        no_follow_redirects: false,
        body: body.into_bytes(),
        // 30s hard extism deadline — keep well inside it.
        timeout_ms: 8_000,
    };
    match host::http::send(req) {
        Ok(Some(resp)) if resp.status_code == 200 => {
            let Ok(v) = serde_json::from_slice::<Value>(&resp.body) else {
                return None;
            };
            if v.get("ok").and_then(|o| o.as_bool()) != Some(true) {
                return None;
            }
            let rg = v.get("replaygain")?;
            let integrated = rg.get("integrated").and_then(|g| g.as_f64())?;
            let peak = rg.get("peak").and_then(|p| p.as_f64());
            let _ = crate::store::kv().set_with_ttl(
                &cache_key,
                serde_json::to_vec(&rg).unwrap_or_default(),
                7 * 24 * 3600,
            );
            Some((cfg.replay_gain_reference - integrated, peak))
        }
        Ok(Some(_)) | Ok(None) | Err(_) => None,
    }
}

/// A plain-language report block for one album group. In dry-run mode every
/// action is phrased as a simulation ("would move ...") so the report reads as
/// exactly what a real run WOULD do - the user trusts the tool by seeing the
/// work before it happens.
pub(super) fn group_report(plan: &crate::organizer::GroupPlan, dry: bool) -> String {
    let mut s = String::new();
    let kind = match plan.bucket {
        crate::organizer::Bucket::Soundtrack => "Soundtrack",
        crate::organizer::Bucket::Various => "Various artists (multi-artist)",
        crate::organizer::Bucket::Singles => "Single / incomplete",
        crate::organizer::Bucket::Normal => "Normal album",
    };
    let verb = if dry { "would move" } else { "moved" };
    let dup_verb = if dry { "would move" } else { "moved" };
    let flag_verb = if dry { "would flag" } else { "flagged" };
    let write_verb = if dry { "would write" } else { "wrote" };
    s.push_str(&format!(
        "--- Album ({kind}){} ---\n",
        if dry { "  [DRY RUN - no changes made]" } else { "" }
    ));
    s.push_str(&format!("  Target folder: /{}\n", plan.target_dir));
    if !plan.moves.is_empty() {
        s.push_str(&format!("  Files to {} ({}):\n", verb, plan.moves.len()));
        for m in &plan.moves {
            s.push_str(&format!("    - {}  ->  /{}\n", m.from, m.to));
        }
    } else {
        s.push_str("  No files to move.\n");
    }
    if !plan.duplicates.is_empty() {
        s.push_str(&format!(
            "  Duplicates found ({}):\n",
            plan.duplicates.len()
        ));
        for dup in &plan.duplicates {
            s.push_str(&format!(
                "    - {loser}  is a duplicate of  {winner}  -> {dup_verb} to /{target}\n",
                loser = dup.loser,
                winner = dup.winner,
                dup_verb = dup_verb,
                target = dup.target
            ));
        }
    }
    if !plan.leftovers.is_empty() {
        s.push_str(&format!(
            "  Leftovers — not on the release tracklist, {} to the artist's Singles folder ({}):\n",
            verb,
            plan.leftovers.len()
        ));
        for f in &plan.leftovers {
            s.push_str(&format!("    - {f}\n"));
        }
    }
    if !plan.fillers.is_empty() {
        s.push_str(&format!(
            "  Filler tracks {flag_verb} (dropped by the filter proxy, files kept) ({}):\n",
            plan.fillers.len(),
            flag_verb = flag_verb
        ));
        for f in &plan.fillers {
            s.push_str(&format!("    - {f}\n"));
        }
    }
    for (path, reason) in &plan.skipped {
        s.push_str(&format!("    - {path}  --  {reason}\n"));
    }
    if dry && !plan.target_dir.is_empty() {
        s.push_str(&format!("  {write_verb} /{}/album.nfo\n", plan.target_dir));
    }
    s
}

pub(super) fn dirname(rel: &str) -> &str {
    match rel.rfind('/') {
        Some(i) => &rel[..i],
        None => "",
    }
}
pub(super) fn basename(rel: &str) -> &str {
    match rel.rfind('/') {
        Some(i) => &rel[i + 1..],
        None => rel,
    }
}

// ---- Async essentia instrumental/acoustic job API ---------------------------
// The sidecar exposes a job API (POST /instrumental-check/batch +
// GET /instrumental-check/job): we hand it a batch of paths and collect
// verdicts from a poll chain instead of burning the task budget on
// multi-second audio analysis (which always timed out and never produced a
// verdict). Mirrors the AcoustID verify flow; one analysis serves BOTH the
// instrumental and acoustic flag because the sidecar always computes
// vocalRatio.

pub(super) fn essentia_job_key(library_id: i32) -> String {
    format!("essentia.job.{library_id}")
}

/// Consecutive polls without progress before a job is abandoned (15s polls
/// → 15 min of a "running" job producing nothing = wedged worker).
pub(super) const ESENTIA_STALLED_POLLS: u32 = 60;
/// Poll attempts for transport failures (dead sidecar etc.).
pub(super) const ESENTIA_MAX_ATTEMPTS: u32 = 20;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct EssentiaJobFile {
    /// Plugin-side absolute path — where the verdict gets written.
    abs: String,
    /// Title at submit time; fallback when the file's tags can't be re-read.
    title: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct EssentiaJob {
    /// Sidecar job id (in-memory there: a restart turns every poll into 404).
    id: String,
    files: Vec<EssentiaJobFile>,
    /// Polls without progress (Running/transport failure) — bounds wedged jobs.
    attempts: u32,
    /// `done` of the last poll, to detect progress on long batches.
    last_done: u32,
    ts: i64,
}

pub(super) enum EssentiaJobPoll {
    Done(Vec<Value>),
    /// Sidecar no longer knows the id (restart or TTL prune) — the files
    /// were never marked checked, so they re-check on the next pass.
    Lost,
    /// `done` = files finished so far (progress detection for stall-out).
    Running(u32),
    Unreachable,
}

pub(super) fn essentia_fetch_job(base: &str, id: &str) -> EssentiaJobPoll {
    let req = nd_pdk::host::http::HTTPRequest {
        method: "GET".into(),
        url: format!("{base}/instrumental-check/job?id={id}"),
        headers: std::collections::HashMap::new(),
        no_follow_redirects: false,
        body: vec![],
        // Status GETs answer in ms; a hung or GIL-starved sidecar (heavy
        // analysis holds the interpreter) must fail the round fast — the
        // caller breaks on the first transport failure, so this bounds a
        // whole poll round well inside the scheduler's 30s deadline. 15s:
        // the old5s lost races to multi-second analyses and gave up on
        // healthy jobs ("unreachable x20").
        timeout_ms: 15_000,
    };
    match nd_pdk::host::http::send(req) {
        Ok(Some(resp)) if resp.status_code == 200 => {
            match serde_json::from_slice::<Value>(&resp.body)
                .ok()
                .and_then(|v| {
                    let state = v.get("state").and_then(|s| s.as_str()).unwrap_or("");
                    let done = v.get("done").and_then(|d| d.as_u64()).unwrap_or(0) as u32;
                    match state {
                        "done" => Some(EssentiaJobPoll::Done(
                            v.get("results")
                                .and_then(|r| r.as_array())
                                .cloned()
                                .unwrap_or_default(),
                        )),
                        "queued" | "running" => Some(EssentiaJobPoll::Running(done)),
                        _ => None,
                    }
                }) {
                Some(p) => p,
                None => EssentiaJobPoll::Unreachable,
            }
        }
        Ok(Some(resp)) if resp.status_code == 404 => EssentiaJobPoll::Lost,
        _ => EssentiaJobPoll::Unreachable,
    }
}

/// Reconcile one path's verdicts into its tags: strip/append the
/// `(Instrumental)` / `(Acoustic)` label per enabled check, then persist the
/// file-resident checked flag so the track never re-evaluates. A missing
/// verdict (sidecar recorded an error for this path) marks nothing — the
/// file retries on the next pass. Returns action texts for writes.
pub(super) fn essentia_apply_verdicts(cfg: &Config, file: &EssentiaJobFile, val: &Value) -> Vec<String> {
    let mut out = Vec::new();
    let abs = std::path::Path::new(&file.abs);
    // Re-read the live title: another pass may have rewritten it since
    // submit; the stored title is only a fallback.
    let mut title = crate::tags::read_tags(abs)
        .map(|t| t.title)
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| file.title.clone());
    let mut wrote = false;

    if cfg.verify_instrumental && !crate::tags::is_checked(abs, crate::tags::FLAG_INSTRUMENTAL) {
        if let Some(is_instr) = val.get("isInstrumental").and_then(|b| b.as_bool()) {
            if !title.trim().is_empty() {
                let has_label = title.to_lowercase().contains("instrumental");
                if has_label && !is_instr {
                    let stripped = crate::tags::strip_instrumental(&title);
                    if stripped != title
                        && crate::tags::write_title(abs, &stripped).unwrap_or(false)
                    {
                        out.push(format!(
                            "instrumental: stripped from '{}' (not truly instrumental)",
                            title
                        ));
                        title = stripped;
                        wrote = true;
                    }
                } else if is_instr && !has_label {
                    let new_title = format!("{} (Instrumental)", title);
                    if crate::tags::write_title(abs, &new_title).unwrap_or(false) {
                        out.push(format!("instrumental: appended to '{}'", title));
                        title = new_title;
                        wrote = true;
                    }
                }
            }
            // Verdict known and label reconciled — persist the flag.
            if let Err(e) = crate::tags::mark_checked(abs, crate::tags::FLAG_INSTRUMENTAL) {
                crate::wasm::log_warn(&format!(
                    "instrumental: mark checked {}: {e}",
                    file.abs
                ));
            }
        }
    }

    if cfg.verify_acoustic && !crate::tags::is_checked(abs, crate::tags::FLAG_ACOUSTIC) {
        if let Some(is_acoustic) = is_acoustic_from_val(val) {
            if !title.trim().is_empty() {
                let has_label = title.to_lowercase().contains("acoustic");
                if has_label && !is_acoustic {
                    let stripped = crate::tags::strip_acoustic(&title);
                    if stripped != title
                        && crate::tags::write_title(abs, &stripped).unwrap_or(false)
                    {
                        out.push(format!(
                            "acoustic: stripped from '{}' (not truly acoustic)",
                            title
                        ));
                        wrote = true;
                    }
                } else if is_acoustic && !has_label {
                    let new_title = format!("{} (Acoustic)", title);
                    if crate::tags::write_title(abs, &new_title).unwrap_or(false) {
                        out.push(format!("acoustic: appended to '{}'", title));
                        wrote = true;
                    }
                }
            }
            if let Err(e) = crate::tags::mark_checked(abs, crate::tags::FLAG_ACOUSTIC) {
                crate::wasm::log_warn(&format!("acoustic: mark checked {}: {e}", file.abs));
            }
        }
    }

    // One scan trigger per apply round instead of one per write.
    if wrote && cfg.scan_after_tag_write {
        if let Err(e) = crate::wasm::trigger_navidrome_scan(cfg) {
            crate::wasm::log_warn(&format!("trigger_navidrome_scan: {e}"));
        }
    }
    out
}

/// Poll every library's pending job batches: apply finished verdicts, drop
/// jobs the sidecar no longer knows (404) or that stalled out, keep the rest.
/// Deletes the `essentia.polling` flag when nothing is left. Returns action
/// texts; scheduling the next poll round is the caller's job.
pub(crate) fn essentia_poll_jobs(cfg: &Config) -> Vec<String> {
    let mut out = Vec::new();
    if cfg.essentia_url.trim().is_empty() {
        return out;
    }
    let keys = match crate::store::kv().list("essentia.job.") {
        Ok(k) => k,
        Err(_) => return out,
    };
    if keys.is_empty() {
        let _ = crate::store::kv().delete("essentia.polling");
        return out;
    }
    let base = cfg.essentia_url.trim().trim_end_matches('/');
    let mut any_left = false;
    for key in keys {
        let Ok(Some(raw)) = crate::store::kv().get(&key) else {
            continue;
        };
        let jobs: Vec<EssentiaJob> = match serde_json::from_slice(&raw) {
            Ok(j) => j,
            Err(_) => {
                let _ = crate::store::kv().delete(&key);
                continue;
            }
        };
        let total = jobs.len();
        let mut idx = 0usize;
        let mut kept: Vec<EssentiaJob> = Vec::new();
        let mut transport_failed = false;
        while idx < total {
            // Transport failure earlier in this round: every not-yet-visited
            // job would fail the same way — bump them all (bounds how long a
            // dead sidecar pins the record) instead of burning a timeout each.
            if transport_failed {
                let mut job = jobs[idx].clone();
                job.attempts += 1;
                if job.attempts < ESENTIA_MAX_ATTEMPTS {
                    job.ts = crate::state::now_ts();
                    kept.push(job);
                } else {
                    out.push(format!(
                        "essentia: job {} unreachable {} time(s) — {} file(s) re-check next pass",
                        job.id,
                        job.attempts,
                        job.files.len()
                    ));
                }
                idx += 1;
                continue;
            }
            let job = &jobs[idx];
            match essentia_fetch_job(base, &job.id) {
                EssentiaJobPoll::Done(results) => {
                    crate::wasm::log_info(&format!(
                        "essentia: job {} done — applying {} verdict(s)",
                        job.id,
                        results.len()
                    ));
                    for (i, file) in job.files.iter().enumerate() {
                        // The sidecar answers in submission order; a short
                        // results array means the tail never finished.
                        let Some(val) = results.get(i) else { break };
                        out.extend(essentia_apply_verdicts(cfg, file, val));
                    }
                }
                EssentiaJobPoll::Lost => {
                    out.push(format!(
                        "essentia: job {} lost (sidecar restarted?) — {} file(s) re-check next pass",
                        job.id,
                        job.files.len()
                    ));
                }
                EssentiaJobPoll::Running(done) => {
                    let mut job = job.clone();
                    if done > job.last_done {
                        // New files finished — a long batch legitimately takes
                        // minutes, so reset the stall counter on any progress.
                        job.last_done = done;
                        job.attempts = 0;
                        job.ts = crate::state::now_ts();
                        kept.push(job);
                    } else {
                        job.attempts += 1;
                        if job.attempts < ESENTIA_STALLED_POLLS {
                            job.ts = crate::state::now_ts();
                            kept.push(job);
                        } else {
                            out.push(format!(
                                "essentia: job {} stalled at {}/{} — {} file(s) re-check next pass",
                                job.id,
                                job.last_done,
                                job.files.len(),
                                job.files.len()
                            ));
                        }
                    }
                }
                EssentiaJobPoll::Unreachable => {
                    // Don't advance: the transport branch handles this job
                    // (and the rest) on the next pass through the loop.
                    transport_failed = true;
                    continue;
                }
            }
            idx += 1;
        }
        if kept.is_empty() {
            let _ = crate::store::kv().delete(&key);
        } else {
            if let Ok(v) = serde_json::to_vec(&kept) {
                let _ = crate::store::kv().set(&key, v);
            }
            any_left = true;
        }
    }
    if !any_left {
        let _ = crate::store::kv().delete("essentia.polling");
    }
    out
}

/// Ensure one poll chain is running. The `essentia.polling` flag carries the
/// last arm time: one-time schedules don't survive a Navidrome restart, so a
/// flag older than 10 minutes means the chain died and must be re-armed.
pub(super) fn essentia_arm_poll() {
    let now = crate::state::now_ts();
    if let Ok(Some(v)) = crate::store::kv().get("essentia.polling") {
        let armed_at = String::from_utf8_lossy(&v).parse::<i64>().unwrap_or(0);
        if now - armed_at < 600 {
            return; // chain alive
        }
        crate::wasm::log_info("essentia: stale poll flag — re-arming after restart");
    }
    let _ = crate::store::kv()
        .set("essentia.polling", now.to_string().into_bytes());
    // Random schedule id: the host deletes the entry only AFTER the callback
    // returns, so a fixed id re-scheduled from inside the callback collides.
    let _ = host::scheduler::schedule_one_time(15, "essentia-poll", "");
}

/// Queue a batch of files for background instrumental/acoustic verification:
/// POST the paths to the sidecar's `/instrumental-check/batch`, remember the
/// batch in KV so `essentia_poll_jobs` can collect verdicts, and arm the poll
/// chain. Files already waiting on a verdict are skipped. Returns action texts.
pub(super) fn essentia_submit_batch(
    cfg: &Config,
    library_id: i32,
    files: Vec<(std::path::PathBuf, String)>,
) -> Vec<String> {
    let mut out = Vec::new();
    if files.is_empty() || cfg.essentia_url.trim().is_empty() {
        return out;
    }
    let base = cfg.essentia_url.trim().trim_end_matches('/');
    // Fail fast while the sidecar is down; circuit_probe answers with a
    // throttled (1/min) live health check that clears the circuit when the
    // service comes back — nothing else would ever clear it.
    let headers = std::collections::HashMap::new();
    if !crate::net::circuit_probe("essentia", &format!("{base}/health"), &headers, 5_000) {
        return out;
    }
    let key = essentia_job_key(library_id);
    let mut jobs: Vec<EssentiaJob> = crate::store::kv()
        .get(&key)
        .ok()
        .flatten()
        .and_then(|v| serde_json::from_slice(&v).ok())
        .unwrap_or_default();
    let pending: std::collections::HashSet<String> = jobs
        .iter()
        .flat_map(|j| j.files.iter().map(|f| f.abs.clone()))
        .collect();
    let fresh: Vec<EssentiaJobFile> = files
        .into_iter()
        .filter(|(abs, _)| !pending.contains(&abs.to_string_lossy().into_owned()))
        .map(|(abs, title)| EssentiaJobFile {
            abs: abs.to_string_lossy().into_owned(),
            title,
        })
        .collect();
    if fresh.is_empty() {
        return out;
    }

    let now = crate::state::now_ts();
    let mut submitted = 0usize;
    for chunk in fresh.chunks(100) {
        let paths: Vec<String> = chunk
            .iter()
            .map(|f| sidecar_path(library_id, std::path::Path::new(&f.abs)))
            .collect();
        let mut headers = std::collections::HashMap::new();
        headers.insert("Content-Type".into(), "application/json".into());
        let req = nd_pdk::host::http::HTTPRequest {
            method: "POST".into(),
            url: format!("{base}/instrumental-check/batch"),
            headers,
            no_follow_redirects: false,
            body: json!({"paths": paths}).to_string().into_bytes(),
            timeout_ms: 20_000,
        };
        match nd_pdk::host::http::send(req) {
            Ok(Some(resp)) if resp.status_code == 200 => {
                let id = serde_json::from_slice::<Value>(&resp.body)
                    .ok()
                    .and_then(|v| v.get("jobId").and_then(|x| x.as_str()).map(String::from))
                    .unwrap_or_default();
                if id.is_empty() {
                    crate::net::circuit_mark_failed("essentia");
                    break;
                }
                crate::net::circuit_clear("essentia");
                jobs.push(EssentiaJob {
                    id,
                    files: chunk.to_vec(),
                    attempts: 0,
                    last_done: 0,
                    ts: now,
                });
                submitted += chunk.len();
            }
            _ => {
                crate::net::circuit_mark_failed("essentia");
                crate::wasm::log_warn(
                    "essentia: batch submit failed — verdicts deferred to next pass",
                );
                break;
            }
        }
    }
    if submitted > 0 {
        if let Ok(v) = serde_json::to_vec(&jobs) {
            let _ = crate::store::kv().set(&key, v);
        }
        out.push(format!(
            "essentia: queued {submitted} file(s) for instrumental/acoustic verification"
        ));
        essentia_arm_poll();
    }
    out
}

/// Derive acoustic status from an `/instrumental-check` payload: accepts an
/// explicit `isAcoustic` boolean if present, otherwise `!isInstrumental` with
/// low vocal energy (`0.05 < vocalRatio < 0.3`).
pub(super) fn is_acoustic_from_val(val: &serde_json::Value) -> Option<bool> {
    if let Some(b) = val.get("isAcoustic").and_then(|v| v.as_bool()) {
        return Some(b);
    }
    val.get("isInstrumental")
        .and_then(|v| v.as_bool())
        .map(|is_instr| {
            let vocal_ratio = val.get("vocalRatio").and_then(|v| v.as_f64()).unwrap_or(0.0);
            !is_instr && vocal_ratio > 0.05 && vocal_ratio < 0.3
        })
}

/// Write album.nfo at the group's target dir from the group's metadata.
pub(super) fn write_group_nfo(
    cfg: &Config,
    library_id: i32,
    plan: &crate::organizer::GroupPlan,
    files: &[(String, TrackTags)],
    fin: &std::collections::HashMap<String, std::path::PathBuf>,
    target_abs: &std::path::Path,
) {
    // Rerouted leftovers aren't part of this album: their tags must not leak
    // into the album's artist/genre aggregation.
    let had_files = !files.is_empty();
    let kept: Vec<(String, TrackTags)> = files
        .iter()
        .filter(|(r, _)| !plan.leftovers.contains(r))
        .cloned()
        .collect();
    let files: &[(String, TrackTags)] = &kept;
    if files.is_empty() && had_files {
        // Every file was rerouted — there is no album left to describe.
        return;
    }
    let info = crate::organizer::album_info_from_tags(files);
    let genre = if info.genre.is_empty() {
        vec![]
    } else {
        vec![info.genre.clone()]
    };
    // Fetch Apple Music album editorial notes (gated by appleMusicAlbumInfo).
    let countries = crate::apple_music::host_apple_music::parse_countries(&cfg.apple_music_countries);
    let am_description = if !cfg.apple_music_album_info {
        None
    } else {
        crate::apple_music::host_apple_music::fetch_album_info(
            cfg,
            &info.album_artist,
            &info.album,
            &countries,
        )
    };
    let description = am_description.unwrap_or_default();
    // Fetch Essentia data (structure, chords, BPM/key) for NFO from cache or sidecar.
    let essentia_data = if cfg.essentia_structure || cfg.essentia_chords || cfg.essentia_bpm {
        files
            .first()
            .and_then(|(rel, _)| fin.get(rel).cloned())
            .and_then(|abs| {
            let path_str = sidecar_path(library_id, &abs);
            let cache_key = format!("essentia:{}", path_str);
            // Try cache first.
            if let Ok(Some(v)) = crate::store::kv().get(&cache_key) {
                serde_json::from_slice::<serde_json::Value>(&v).ok()
            } else {
                // Fetch from sidecar.
                let base = cfg.essentia_url.trim().trim_end_matches('/');
                if base.is_empty() {
                    return None;
                }
                let body = serde_json::json!({
                    "path": &path_str,
                    // Request the same shape write_essentia_genres() requests:
                    // this cache entry is shared, and a genres/moods:false
                    // entry would poison the genre writer for 7 days when NFO
                    // runs before it.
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
                    url: format!("{}/analyze", base),
                    headers,
                    no_follow_redirects: false,
                    body: body.to_string().into_bytes(),
                    timeout_ms: 20_000,
                };
                if let Ok(Some(resp)) = host::http::send(req) {
                    if resp.status_code == 200 {
                        let val = serde_json::from_slice::<serde_json::Value>(&resp.body).ok()?;
                        let _ = crate::store::kv().set_with_ttl(
                            &cache_key,
                            serde_json::to_vec(&val).unwrap_or_default(),
                            7 * 24 * 3600,
                        );
                        Some(val)
                    } else {
                        None
                    }
                } else {
                    None
                }
            }
        })
    } else {
        None
    };
    // Extract NFO fields from Essentia data.
    let (bpm, key, chords, structure) = if let Some(ref data) = essentia_data {
        let bpm = data.get("bpm").and_then(|b| b.as_f64());
        let key = data.get("key").and_then(|k| k.as_str()).unwrap_or("").to_string();
        let mode = data.get("mode").and_then(|m| m.as_str()).unwrap_or("");
        let key = if key.is_empty() || mode.is_empty() {
            key
        } else {
            format!("{} {}", key, mode)
        };
        let chords: Vec<String> = data.get("chords")
            .and_then(|c| c.get("changes"))
            .and_then(|c| c.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|c| c.get("chord").and_then(|ch| ch.as_str()))
                    .map(|s| s.to_string())
                    .collect()
            })
            .unwrap_or_default();
        let structure: Vec<String> = data.get("structure")
            .and_then(|s| s.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|s| {
                        let label = s.get("label").and_then(|l| l.as_str())?;
                        let start = s.get("start").and_then(|f| f.as_f64())?;
                        Some(format!("{}@{:.0}s", label, start))
                    })
                    .collect()
            })
            .unwrap_or_default();
        (bpm, key, chords, structure)
    } else {
        (None, String::new(), vec![], vec![])
    };
    // Fetch Discogs credits (gated by discogsCredits + discogsToken).
    let credits = if cfg.discogs_credits && !cfg.discogs_token.trim().is_empty() {
        crate::discogs::host_discogs::search_release(cfg, &info.album_artist, &info.album)
            .map(|rel| {
                crate::discogs::host_discogs::get_credits(cfg, rel.id)
                    .into_iter()
                    .map(|c| crate::nfo::NfoCredit { name: c.name, role: c.role })
                    .collect()
            })
            .unwrap_or_default()
    } else {
        vec![]
    };
    // Strip "(Instrumental)" from album title if verifyInstrumental is enabled.
    let album_title = if cfg.verify_instrumental {
        crate::tags::strip_instrumental(&info.album)
    } else {
        info.album.clone()
    };
    let nfo_album = crate::nfo::NfoAlbum {
        title: album_title,
        artists: info.distinct_artists.clone(),
        album_artists: if info.album_artist.is_empty() {
            vec![]
        } else {
            vec![info.album_artist.clone()]
        },
        year: info.year,
        genres: genre.clone(),
        description,
        bpm,
        key,
        chords,
        structure,
        credits,
        ..Default::default()
    };
    let path = target_abs.join("album.nfo");
    if let Some(p) = path.parent() {
        let _ = std::fs::create_dir_all(p);
    }
    if let Err(e) = crate::tags::atomic_write(&path, crate::nfo::serialize_album(&nfo_album).as_bytes()) {
        crate::wasm::log_warn(&format!("write album.nfo: {e}"));
    }
    // Also write artist.nfo into the artist folder (parent of the album dir)
    // with the artist name + genres + similar artists. Kodi reads it there.
    if let Some(artist_dir) = target_abs.parent().filter(|_| !plan.target_dir.is_empty()) {
        if !info.album_artist.trim().is_empty() {
            // Fetch Apple Music similar artists (gated by appleMusicSimilarArtists).
            let similar_artists = if cfg.apple_music_similar_artists {
                crate::apple_music::host_apple_music::fetch_similar_artists(
                    cfg,
                    &info.album_artist,
                    &countries,
                )
            } else {
                None
            }
            .unwrap_or_default();
            // Fetch Apple Music artist bio (gated by appleMusicArtistBios).
            let artist_bio = if cfg.apple_music_artist_bios {
                crate::apple_music::host_apple_music::fetch_artist_bio(
                    cfg,
                    &info.album_artist,
                    &countries,
                )
            } else {
                None
            }
            .unwrap_or_default();
            // Fetch Apple Music artist image (gated by appleMusicArtistImages).
            let artist_image = if cfg.apple_music_artist_images {
                crate::apple_music::host_apple_music::fetch_artist_image(
                    cfg,
                    &info.album_artist,
                    &countries,
                )
            } else {
                None
            }
            .unwrap_or_default();
            // Read existing artist.nfo if present to preserve other fields.
            let a_path = artist_dir.join("artist.nfo");
            let existing_nfo = if let Ok(xml) = std::fs::read_to_string(&a_path) {
                crate::nfo::parse_artist_nfo(&xml)
            } else {
                None
            };
            let nfo_artist = crate::nfo::NfoArtist {
                name: info.album_artist.clone(),
                genres: genre.clone(),
                similar_artists,
                biography: artist_bio,
                thumb: artist_image,
                ..existing_nfo.unwrap_or_default()
            };
            if let Some(p) = a_path.parent() {
                let _ = std::fs::create_dir_all(p);
            }
            if let Err(e) = crate::tags::atomic_write(&a_path, crate::nfo::serialize_artist(&nfo_artist).as_bytes()) {
                crate::wasm::log_warn(&format!("write artist.nfo: {e}"));
            }
        }
    }
}

/// Write acoustic tags (BPM/key/mood/energy) for each moved file from the
/// AudioMuse-AI instance. Best-effort - never fails the run. Returns how many
/// tracks got tags.
pub(super) fn write_acoustic_tags_for(
    cfg: &Config,
    plan: &crate::organizer::GroupPlan,
    files: &[(String, TrackTags)],
    fin: &std::collections::HashMap<String, std::path::PathBuf>,
    start: std::time::SystemTime,
    budget: std::time::Duration,
) -> usize {
    let mut written = 0usize;
    for (rel, t) in files {
        // Each audiomuse fetch costs up to ~8s against the task's 30s cap.
        if remain_ms(start, budget) < 9_000 {
            break;
        }
        if !crate::wasm::should_write_tags(cfg, &t.album_artist) {
            continue;
        }
        let Some(final_path) = fin.get(rel) else { continue };
        let Some(ac) = crate::audiomuse::fetch(cfg, &t.artist, &t.title) else {
            continue;
        };
        match crate::audiomuse::write_tags(final_path, &ac, cfg.overwrite_existing_tags) {
            Ok(()) => written += 1,
            Err(e) => crate::wasm::log_warn(&format!("acoustic tags for {}: {e}", rel)),
        }
    }
    if written > 0 {
        crate::wasm::log_info(&format!(
            "audiomuse: wrote acoustic tags for {written} track(s) in {}",
            plan.target_dir
        ));
    }
    written
}

/// Fetch lyrics (LRCLIB) for each moved file and write an .lrc / .txt sidecar at
/// its final location. Best-effort - never fails the run. Returns how many
/// sidecars were written.
#[allow(clippy::too_many_arguments)]
pub(super) fn download_lyrics_for(
    plan: &crate::organizer::GroupPlan,
    files: &[(String, TrackTags)],
    fin: &std::collections::HashMap<String, std::path::PathBuf>,
    format: &str,
    lyrics_source: &str,
    cfg: &crate::config::Config,
    start: std::time::SystemTime,
    budget: std::time::Duration,
) -> usize {
    let mut written = 0usize;
    for (rel, t) in files {
        // Each LRCLIB/Genius fetch costs up to ~8s against the task's 30s cap.
        if remain_ms(start, budget) < 9_000 {
            break;
        }
        let Some(final_path) = fin.get(rel) else { continue };
        // Try LRCLIB first (always), then Genius as fallback.
        let lyr = crate::lyrics::fetch(&t.artist, &t.title, &t.album, 0)
            .or_else(|| {
                if lyrics_source == "genius" && !cfg.genius_token.is_empty() {
                    crate::genius::host_genius::search_song(cfg, &t.artist, &t.title)
                        .and_then(|song| crate::genius::host_genius::get_lyrics(cfg, song.id))
                        .map(|text| crate::lyrics::Lyrics { synced: None, plain: Some(text) })
                } else {
                    None
                }
            });
        let Some(lyr) = lyr else { continue };
        match crate::lyrics::write_sidecar(final_path, &lyr, format) {
            Ok(()) => written += 1,
            Err(e) => crate::wasm::log_warn(&format!("lyrics for {}: {e}", rel)),
        }
    }
    if written > 0 {
        crate::wasm::log_info(&format!(
            "lyrics: wrote {written} sidecar(s) for {}",
            plan.target_dir
        ));
    }
    written
}

/// Genre fallback chain: try selected source, then others in order.
/// Returns (genres, source_name) on success. Network results are cached in
/// KV for 7 days keyed by lowercase artist|album.
pub(super) fn fetch_genre_with_fallback(
    cfg: &crate::config::Config,
    mbid: Option<&str>,
    artist: &str,
    album: &str,
    nfo_genres: &[String],
    start: std::time::SystemTime,
    budget: std::time::Duration,
) -> Option<(Vec<String>, String)> {
    let cache_key = format!(
        "genres:{}|{}",
        artist.trim().to_lowercase(),
        album.trim().to_lowercase()
    );
    if let Ok(Some(v)) = crate::store::kv().get(&cache_key) {
        if let Ok(val) = serde_json::from_slice::<(Vec<String>, String)>(&v) {
            return Some(val);
        }
    }
    let sources = match cfg.genre_source.as_str() {
        "musicbrainz" => vec!["musicbrainz", "discogs", "theaudiodb", "essentia", "nfo"],
        "discogs" => vec!["discogs", "musicbrainz", "theaudiodb", "essentia", "nfo"],
        "theaudiodb" => vec!["theaudiodb", "musicbrainz", "discogs", "essentia", "nfo"],
        "essentia" => vec!["essentia", "musicbrainz", "discogs", "theaudiodb", "nfo"],
        "nfo" => vec!["nfo", "musicbrainz", "discogs", "theaudiodb", "essentia"],
        _ => vec!["musicbrainz", "discogs", "theaudiodb", "essentia", "nfo"],
    };
    for source in sources {
        // Network sources cost up to 8s each (module timeout) — never start
        // one with less than 9s of the task's 30s deadline left. nfo/essentia
        // are local/skipped here.
        if matches!(source, "musicbrainz" | "discogs" | "theaudiodb")
            && remain_ms(start, budget) < 9_000
        {
            break;
        }
        let hit = match source {
            "musicbrainz" => mbid
                .and_then(|m| crate::musicbrainz::fetch_genres(m, &cfg.musicbrainz_token))
                .map(|g| (g, "musicbrainz".to_string())),
            "discogs" if !cfg.discogs_token.is_empty() => crate::discogs::host_discogs::fetch_genres(cfg, artist, album)
                .map(|g| (g, "discogs".to_string())),
            "theaudiodb" if !cfg.theaudiodb_key.is_empty() => crate::theaudiodb::host_theaudiodb::fetch_genres(cfg, artist, album)
                .map(|g| (g, "theaudiodb".to_string())),
            // Essentia genres are written by write_essentia_genres() separately.
            "essentia" => None,
            "nfo" if !nfo_genres.is_empty() => Some((nfo_genres.to_vec(), "nfo".to_string())),
            _ => None,
        };
        if let Some((genres, src)) = hit {
            if src != "nfo" {
                if let Ok(bytes) = serde_json::to_vec(&(genres.clone(), src.clone())) {
                    let _ = crate::store::kv().set_with_ttl(&cache_key, bytes, 7 * 24 * 3600);
                }
            }
            return Some((genres, src));
        }
    }
    None
}





