use super::*;

pub fn verify_step(
    cfg: &Config,
    library_id: i32,
) -> Result<(ScanOutcome, usize, &'static str), String> {
    // Third element labels what `n` means for the task message:
    // "work" = files verified this call, "sent" = files queued this call,
    // "polling" = sidecar job progress, "retry" = sidecar trouble, "empty" =
    // list already complete. Kill the misleading "0 files verified" spam from
    // poll/send ticks (they report n=0 by design, nothing was verified yet).
    let root = lib_root(library_id)?;
    post_phase_status(cfg, library_id, "verify");

    let indexed_key = format!("scan.indexed.{library_id}");
    let unverified_key = format!("scan.unverified.{library_id}");
    let job_id_key = format!("scan.verify_job.{library_id}");

    // Async verify: send batches to AcoustID sidecar, poll for results.
    let acoustid_url = cfg.acoustid_url.trim().trim_end_matches('/');
    let job_id = format!("verify-{}-{}", library_id, crate::wasm::current_run_id(library_id).unwrap_or_default());

    // Check for existing job FIRST — this is the fast path (most verify calls
    // just poll). Loading the 40K-entry unverified list is deferred until we
    // actually need to send batches or process completed results.
    let existing_job_id = crate::store::kv()
        .get(&job_id_key)
        .ok()
        .flatten()
        .and_then(|v| String::from_utf8(v).ok());

    if let Some(ref existing_id) = existing_job_id {
        // Poll job status
        let status_url = format!("{}/job-status?job_id={}", acoustid_url, existing_id);
        let req = host::http::HTTPRequest {
            method: "GET".into(),
            url: status_url,
            headers: std::collections::HashMap::new(),
            no_follow_redirects: false,
            body: vec![],
            timeout_ms: 5_000,
        };
        match host::http::send(req) {
            Ok(Some(resp)) if resp.status_code == 200 => {
                crate::net::circuit_clear("acoustid");
                let status: serde_json::Value = serde_json::from_slice(&resp.body)
                    .map_err(|e| format!("bad status response: {e}"))?;
                let processing = status.get("processing").and_then(|p| p.as_bool()).unwrap_or(false);
                let done = status.get("done").and_then(|d| d.as_u64()).unwrap_or(0) as usize;
                let total = status.get("total").and_then(|t| t.as_u64()).unwrap_or(0) as usize;

                if processing {
                    let poll_key = format!("scan.verify_poll.{library_id}");
                    let now = crate::state::now_ts();
                    let prev = crate::store::kv()
                        .get(&poll_key)
                        .ok()
                        .flatten()
                        .and_then(|v| String::from_utf8(v).ok())
                        .and_then(|s| {
                            let mut parts = s.split(':');
                            let d: usize = parts.next()?.parse().ok()?;
                            let t: i64 = parts.next()?.parse().ok()?;
                            Some((d, t))
                        });
                    let stalled = match prev {
                        Some((prev_done, since)) if prev_done == done => now - since > 300,
                        _ => {
                            let _ = crate::store::kv().set(&poll_key, format!("{done}:{now}").into_bytes());
                            false
                        }
                    };
                    if stalled {
                        crate::wasm::log_warn(&format!(
                            "verify_step: job {existing_id} stalled at {done}/{total} for >300s, resetting"
                        ));
                        let _ = crate::store::kv().delete(&poll_key);
                        let _ = crate::store::kv().delete(&job_id_key);
                        crate::wasm::enqueue_verify_task(library_id)?;
                        return Ok((ScanOutcome::More, done, "stalled-reset"));
                    }
                    crate::wasm::log_info(&format!(
                        "verify_step: job {} still processing ({}/{} done)",
                        existing_id, done, total
                    ));
                    crate::wasm::schedule_verify_poll(library_id)?;
                    post_scan_status(cfg, library_id, done, &format!(
                        "verifying... {}/{} files", done, total
                    ));
                    return Ok((ScanOutcome::More, done, "polling"));
                }
                let _ = crate::store::kv().delete(&format!("scan.verify_poll.{library_id}"));

                // Job completed — load unverified list and process results
                let unverified = load_unverified(cfg, library_id, &indexed_key, &unverified_key)?;
                let results_url = format!("{}/job-results?job_id={}", acoustid_url, existing_id);
                let req = host::http::HTTPRequest {
                    method: "GET".into(),
                    url: results_url,
                    headers: std::collections::HashMap::new(),
                    no_follow_redirects: false,
                    body: vec![],
                    timeout_ms: 20_000,
                };
                match host::http::send(req) {
                    Ok(Some(resp)) if resp.status_code == 200 => {
                        let result: serde_json::Value = serde_json::from_slice(&resp.body)
                            .map_err(|e| format!("bad results response: {e}"))?;
                        crate::net::circuit_clear("acoustid");
                        return _complete_verify_job(cfg, library_id, acoustid_url, existing_id, &result, &unverified, &unverified_key, &job_id_key)
                            .map(|(o, n)| (o, n, "work"));
                    }
                    _ => {
                        crate::wasm::log_warn("verify_step: failed to read job results, retrying");
                        crate::net::circuit_mark_failed("acoustid");
                        let _ = crate::store::kv().delete(&job_id_key);
                        crate::wasm::schedule_verify_poll(library_id)?;
                        return Ok((ScanOutcome::More, 0, "retry"));
                    }
                }
            }
            _ => {
                // Status check failed - job may have expired. Start fresh.
                crate::wasm::log_warn("verify_step: job status check failed, starting new job");
                crate::net::circuit_mark_failed("acoustid");
                let _ = crate::store::kv().delete(&job_id_key);
                // Re-enqueue without loading the 40K unverified list.
                // Next call will find no job and take the send-batches path.
                crate::wasm::schedule_verify_poll(library_id)?;
                return Ok((ScanOutcome::More, 0, "retry"));
            }
        }
    }

    // No active job — load unverified list and send batches.
    // Use cursor to send only the next 500 entries, avoiding loading the full list.
    let mut unverified = load_unverified(cfg, library_id, &indexed_key, &unverified_key)?;

    // Set total for ETA calculation.
    let _ = crate::store::kv().set(&format!("scan.verify_total.{library_id}"), unverified.len().to_string().into_bytes());

    if unverified.is_empty() {
        crate::wasm::log_info("verify_step: all files verified, transitioning to group");
        crate::store::kv().delete(&unverified_key)?;
        let _ = crate::store::kv().set(&format!("scan.donev2.{library_id}"), b"1".to_vec());
        crate::wasm::enqueue_group_task(library_id)?;
        post_scan_status(cfg, library_id, 0, "verification complete");
        return Ok((ScanOutcome::Done, 0, "empty"));
    }

    // Send batches to sidecar. Use cursor to send only the next batch (500 files)
    // instead of loading the full unverified list on every call.
    let batch_size = 100;
    // ponytail: 500 results → 1000 KV ops → WASM 30s deadline exceeded.
    // 50 files × ~2 KV ops = 100 ops, completes in ~5s.
    let max_per_task = 50;
    let verify_cursor_key = format!("verify_cursor.{library_id}");
    let cursor: usize = crate::store::kv()
        .get(&verify_cursor_key)
        .ok()
        .flatten()
        .and_then(|v| String::from_utf8(v).ok())
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let mut safe_cursor = cursor.min(unverified.len());
    // ponytail: stale cursor at/past the end (list was recomputed shorter, or
    // a completion didn't reset it) → skip() yields nothing → we'd "send" a
    // 0-file job that 404s on poll, forever. Reset to the front; the sidecar
    // dedups already-processed files anyway. (unverified is nonempty here —
    // the empty case returns Done above.)
    if safe_cursor >= unverified.len() {
        safe_cursor = 0;
    }
    let mut files_to_send: Vec<(String, i64)> = unverified.iter().skip(safe_cursor).take(max_per_task).cloned().collect();
    // Per-track meta gate: ND_ACOUSTID_CHECKED lives in the FILE, so a moved
    // track (fresh KV entry, no _acoustid_checked) still bypasses the sidecar
    // lookup — the flag travels with the file. forceFingerprint sends
    // everything regardless: the global force must defeat every exemption.
    if !cfg.force_fingerprint && !files_to_send.is_empty() {
        let flagged: Vec<String> = files_to_send
            .iter()
            .filter(|(rel, _)| crate::tags::is_checked(&root.join(rel), crate::tags::FLAG_ACOUSTID))
            .map(|(rel, _)| rel.clone())
            .collect();
        if !flagged.is_empty() {
            let key_to_rel: std::collections::HashMap<String, String> = flagged
                .iter()
                .map(|rel| (file_key(library_id, rel), rel.clone()))
                .collect();
            let keys: Vec<String> = key_to_rel.keys().cloned().collect();
            let mut drop_flagged: Vec<String> = Vec::new();
            if let Ok(entries) = crate::store::kv().get_many(keys) {
                for (k, v) in entries {
                    let rel = key_to_rel.get(&k).cloned().unwrap_or_default();
                    let t = serde_json::from_slice::<Value>(&v)
                        .ok()
                        .and_then(|val| {
                            val.get("tags")
                                .filter(|tags| !tags.is_null())
                                .and_then(|tags| serde_json::from_value::<TrackTags>(tags.clone()).ok())
                        });
                    // forceRefingerprintUnknownArtist beats the flag: a
                    // placeholder artist with no MBID must stay in the list
                    // (the flag may predate the toggle — dropping it would
                    // churn the list every pass without ever fingerprinting).
                    if crate::organizer::force_unknown_artist(cfg, t.as_ref()) {
                        continue;
                    }
                    // Mark the KV entries too, so the next recompute drops
                    // them from the stored list instead of re-adding them.
                    if let Ok(mut val) = serde_json::from_slice::<Value>(&v) {
                        if let Some(t) = val.get_mut("tags").and_then(|t| t.as_object_mut()) {
                            t.insert("_acoustid_checked".into(), Value::Bool(true));
                        }
                        let _ = crate::store::kv().set(&k, val.to_string().into_bytes());
                    }
                    drop_flagged.push(rel);
                }
            }
            if !drop_flagged.is_empty() {
                unverified.retain(|(rel, _)| !drop_flagged.contains(rel));
                if unverified.is_empty() {
                    // Everything left was flag-gated — same completion as an empty
                    // list: the verify phase is done for this library.
                    let _ = crate::store::kv().delete(&unverified_key);
                    let _ = crate::store::kv().delete(&verify_cursor_key);
                    let _ = crate::store::kv().set(&format!("scan.donev2.{library_id}"), b"1".to_vec());
                    crate::wasm::enqueue_group_task(library_id)?;
                    post_scan_status(cfg, library_id, 0, "verification complete");
                    return Ok((ScanOutcome::Done, 0, "empty"));
                }
                // Persist the shrunk list so completion/recompute agree, then
                // refill the window from it (flagged files are gone).
                let _ = crate::store::kv().set(&unverified_key, serde_json::to_vec(&unverified).unwrap_or_default());
                files_to_send = unverified
                    .iter()
                    .skip(safe_cursor.min(unverified.len()))
                    .take(max_per_task)
                    .cloned()
                    .collect();
                crate::wasm::log_info(&format!(
                    "verify_step: {} flagged file(s) dropped from the send window (ND_ACOUSTID_CHECKED)",
                    drop_flagged.len()
                ));
            }
            // Force-refingerprint candidates that carried the flag stay in
            // files_to_send — they go to the sidecar this round.
        }
    }
    let total_batches = files_to_send.len().div_ceil(batch_size);
    crate::wasm::log_info(&format!(
        "verify_step: sending {} files to acoustid sidecar ({} batches of {}, unverified={})",
        files_to_send.len(), total_batches, batch_size, unverified.len()
    ));

    let mut all_sent = true;
    for (batch_idx, chunk) in files_to_send.chunks(batch_size).enumerate() {
        let batch_files: Vec<serde_json::Value> = chunk.iter().map(|(rel, mtime)| {
            let abs = root.join(rel);
            serde_json::json!({"path": sidecar_path(library_id, &abs), "mtime": mtime})
        }).collect();

        let body = serde_json::json!({
            "job_id": &job_id,
            "batch_index": batch_idx,
            "batch_total": total_batches,
            "files": batch_files,
            "acoustidApiKey": &cfg.acoustid_api_key,
        });

        let req = host::http::HTTPRequest {
            method: "POST".into(),
            url: format!("{}/job", acoustid_url),
            headers: std::collections::HashMap::new(),
            no_follow_redirects: false,
            body: body.to_string().into_bytes(),
            timeout_ms: 20_000,
        };

        match host::http::send(req) {
            Ok(Some(resp)) if resp.status_code == 200 => {
                crate::net::circuit_clear("acoustid");
                crate::wasm::log_info(&format!(
                    "verify_step: sent batch {}/{}", batch_idx + 1, total_batches
                ));
            }
            _ => {
                crate::net::circuit_mark_failed("acoustid");
                crate::wasm::log_warn(&format!(
                    "verify_step: failed to send batch {}/{}", batch_idx + 1, total_batches
                ));
                all_sent = false;
                break;
            }
        }
    }

    if all_sent {
        // Store cursor to skip files already sent on next call.
        let new_cursor = safe_cursor + files_to_send.len();
        let _ = crate::store::kv().set(&verify_cursor_key, new_cursor.to_string().into_bytes());
        // Store job ID for polling on next task
        let _ = crate::store::kv().set(&job_id_key, job_id.into_bytes());
        crate::wasm::schedule_verify_poll(library_id)?;
        post_scan_status(cfg, library_id, 0, &format!(
            "verifying... {}/{} files", new_cursor, unverified.len()
        ));
        Ok((ScanOutcome::More, files_to_send.len(), "sent"))
    } else {
        // Some batches failed — retry
        crate::wasm::schedule_verify_poll(library_id)?;
        Ok((ScanOutcome::More, 0, "retry"))
    }
}


/// Persist music-category classification: the in-file ND_HOLIDAY/ND_CLASSICAL
/// tag (travels with the file forever — presence = category) plus the title
/// into the KV registry the filter push consumes. Files that don't match are
/// simply not marked, so a later genre/title fill classifies them on the
/// next pass. Returns the written flag names for logging.
pub(super) fn classify_music_category(abs: &Path, t: &TrackTags) -> Vec<&'static str> {
    let mut wrote = Vec::new();
    let register_title = |registry: &str, title: &str| {
        let title = title.trim();
        if title.is_empty() {
            return;
        }
        let kv = crate::store::kv();
        let mut titles: Vec<String> = kv
            .get(registry)
            .ok()
            .flatten()
            .and_then(|v| serde_json::from_slice(&v).ok())
            .unwrap_or_default();
        if !titles.iter().any(|x| x == title) {
            titles.push(title.to_string());
            if let Ok(v) = serde_json::to_vec(&titles) {
                let _ = kv.set(registry, v);
            }
        }
    };

    if crate::organizer::is_holiday(t) {
        match crate::tags::ensure_holiday_tags(abs) {
            Ok(true) => {
                crate::wasm::log_info(&format!("{}: {}", crate::tags::FLAG_HOLIDAY, t.title.trim()));
                wrote.push(crate::tags::FLAG_HOLIDAY);
            }
            Ok(false) => {}
            Err(e) => crate::wasm::log_warn(&format!("{} tag {}: {e}", crate::tags::FLAG_HOLIDAY, abs.display())),
        }
        // Always ensure title is registered in ndcat.holiday (even if tag was stamped earlier).
        register_title("ndcat.holiday", &t.title);
    }

    if crate::organizer::is_classical(t) {
        if !crate::tags::is_checked(abs, crate::tags::FLAG_CLASSICAL) {
            match crate::tags::mark_checked(abs, crate::tags::FLAG_CLASSICAL) {
                Ok(()) => {
                    crate::wasm::log_info(&format!("{}: {}", crate::tags::FLAG_CLASSICAL, t.title.trim()));
                    wrote.push(crate::tags::FLAG_CLASSICAL);
                }
                Err(e) => crate::wasm::log_warn(&format!("{} mark {}: {e}", crate::tags::FLAG_CLASSICAL, abs.display())),
            }
        }
        register_title("ndcat.classical", &t.title);
    }
    wrote
}

/// Reverse of sidecar_path: strip the library's real path prefix (the path the
/// sidecar returns) back to the relative form the KV index uses.
pub(super) fn sidecar_result_rel(library_id: i32, path: &str) -> String {
    let real = library_real_path(library_id).unwrap_or_default();
    let p = if !real.is_empty() && path.starts_with(&real) {
        &path[real.len()..]
    } else {
        path
    };
    p.trim_start_matches('/').to_string()
}

/// Apply sidecar verify results to KV. Returns (ok count, rel paths processed).
pub(super) fn _process_verify_results(
    cfg: &Config,
    library_id: i32,
    result: &serde_json::Value,
) -> Result<(usize, Vec<String>), String> {
    let results = result.get("results").and_then(|r| r.as_object()).cloned().unwrap_or_default();
    // File-tag writes run in Navidrome's filesystem, so they need the
    // mount_point root (sidecar paths are remapped by sidecar_result_rel).
    let root = lib_root(library_id)?;
    let mode_apply = cfg.mode == Mode::Apply;
    let is_meta_only = crate::wasm::meta_only_library(cfg).is_some_and(|id| id == library_id);
    const FILE_WRITE_BUDGET_MS: u128 = 10_000;
    let mut file_write_ms: u128 = 0;
    let mut processed = 0usize;
    let mut failed = 0usize;
    let mut filled = 0usize;
    let mut written = 0usize;
    let mut done: Vec<String> = Vec::new();

    // Crash-guard against `lofty` panicking (`wasm error: unreachable`) on
    // corrupt audio files: if the previous run died mid-write on a file,
    // move that file to `verify.crash_bad.{library_id}` and skip its tag
    // writes so it can never trap the verify queue in a permanent crash loop.
    let inflight_key = format!("verify.inflight.{library_id}");
    let crash_bad_key = format!("verify.crash_bad.{library_id}");
    let mut crash_bad: std::collections::HashSet<String> = crate::store::kv()
        .get(&crash_bad_key)
        .ok()
        .flatten()
        .and_then(|v| serde_json::from_slice(&v).ok())
        .unwrap_or_default();
    if let Ok(Some(prev)) = crate::store::kv().get(&inflight_key) {
        let bad_rel = String::from_utf8_lossy(&prev).trim().to_string();
        if !bad_rel.is_empty() && crash_bad.insert(bad_rel.clone()) {
            crate::wasm::log_warn(&format!(
                "verify: skipping tag writes for {bad_rel} (crashed parser on previous attempt)"
            ));
            if let Ok(v) = serde_json::to_vec(&crash_bad) {
                let _ = crate::store::kv().set(&crash_bad_key, v);
            }
        }
        let _ = crate::store::kv().delete(&inflight_key);
    }

    for (idx, entry) in &results {
        if entry.get("ok").and_then(|o| o.as_bool()) != Some(true) {
            // Failed / mtime-rejected: leave it in the unverified list so the
            // next round retries it (sidecar idempotency makes retries cheap).
            failed += 1;
            continue;
        }
        // Sidecar keys results by batch index; entries carry their own path.
        let path = entry
            .get("path")
            .and_then(|p| p.as_str())
            .filter(|p| !p.is_empty())
            .unwrap_or(idx);
        let rel = sidecar_result_rel(library_id, path);
        let key = file_key(library_id, &rel);
        let skip_tag_write = crash_bad.contains(&rel);
        if let Ok(Some(v)) = crate::store::kv().get(&key) {
            if let Ok(mut val) = serde_json::from_slice::<Value>(&v) {
                if let Some(tags) = val.get_mut("tags") {
                    if let Some(t) = tags.as_object_mut() {
                        if let Some(matches) = entry.get("matches").and_then(|m| m.as_array()) {
                            if let Some(top) = matches.first() {
                                let album_mbid = top.get("releaseGroups")
                                    .and_then(|rg| rg.as_array())
                                    .and_then(|a| a.first())
                                    .and_then(|g| g.get("id"))
                                    .and_then(|id| id.as_str())
                                    .map(String::from)
                                    .unwrap_or_default();
                                // Sidecar sends `recordingId`; keep `id` as a
                                // fallback for old sidecar builds.
                                let recording_mbid = top.get("recordingId")
                                    .or_else(|| top.get("id"))
                                    .and_then(|id| id.as_str())
                                    .map(String::from)
                                    .unwrap_or_default();
                                t.insert("mbid_album".into(), serde_json::Value::String(album_mbid));
                                t.insert("mbid_recording".into(), serde_json::Value::String(recording_mbid));
                            }
                            let current = t.get("artist").and_then(|a| a.as_str()).unwrap_or("");
                            let candidate = crate::tags::artist_fill_candidate(
                                current,
                                cfg.min_confidence,
                                matches.iter().filter_map(|m| {
                                    Some((m.get("score")?.as_f64()?, m.get("artist")?.as_str()?))
                                }),
                            );
                            if let Some(artist) = candidate {
                                t.insert("artist".into(), serde_json::Value::String(artist.clone()));
                                filled += 1;
                                if mode_apply && !skip_tag_write && file_write_ms < FILE_WRITE_BUDGET_MS {
                                    let _ = crate::store::kv().set(&inflight_key, rel.as_bytes().to_vec());
                                    let wt = std::time::Instant::now();
                                    match crate::tags::fill_placeholder_artist(&root.join(&rel), &artist) {
                                        Ok(true) => written += 1,
                                        Ok(false) => {}
                                        Err(e) => crate::wasm::log_warn(&format!(
                                            "verify: fill artist {rel}: {e}"
                                        )),
                                    }
                                    file_write_ms += wt.elapsed().as_millis();
                                    let _ = crate::store::kv().delete(&inflight_key);
                                }
                            }
                        }
                        t.insert("_acoustid_checked".into(), serde_json::Value::Bool(true));
                    }
                }
                let entry_tags = val
                    .get("tags")
                    .and_then(|tg| serde_json::from_value::<TrackTags>(tg.clone()).ok());
                // Stamp ND_ACOUSTID_CHECKED BEFORE recording mtime in KV so the
                // next index pass sees the post-flag-write mtime instead of a
                // stale value. Skip flagging files on meta_only_library (/music)
                // to avoid unnecessary tag I/O on already-organized tracks.
                if mode_apply
                    && !is_meta_only
                    && !skip_tag_write
                    && file_write_ms < FILE_WRITE_BUDGET_MS
                    && !crate::organizer::force_unknown_artist(cfg, entry_tags.as_ref())
                {
                    let _ = crate::store::kv().set(&inflight_key, rel.as_bytes().to_vec());
                    let wt = std::time::Instant::now();
                    if let Err(e) = crate::tags::mark_checked(&root.join(&rel), crate::tags::FLAG_ACOUSTID) {
                        crate::wasm::log_warn(&format!("verify: acoustid flag {rel}: {e}"));
                    }
                    file_write_ms += wt.elapsed().as_millis();
                    let _ = crate::store::kv().delete(&inflight_key);
                }
                // Sync the entry's mtime to disk truth after all file writes.
                val["mtime"] = serde_json::json!(file_mtime(&root.join(&rel)));
                let _ = crate::store::kv().set(&key, val.to_string().into_bytes());
            }
        }
        processed += 1;
        done.push(rel.to_string());
    }
    let fill_note = if filled > 0 {
        format!(", filled artist on {filled} placeholder track(s) ({written} file tag(s) written)")
    } else {
        String::new()
    };
    crate::wasm::log_info(&format!(
        "verify_step: processed {} results from sidecar ({} failed, kept for retry){}",
        processed, failed, fill_note
    ));
    Ok((processed, done))
}


#[allow(clippy::too_many_arguments)]
pub(super) fn _complete_verify_job(
    cfg: &Config,
    library_id: i32,
    acoustid_url: &str,
    job_id: &str,
    result: &serde_json::Value,
    unverified: &[(String, i64)],
    unverified_key: &str,
    job_id_key: &str,
) -> Result<(ScanOutcome, usize), String> {
    let (processed, done) = _process_verify_results(cfg, library_id, result)?;
    // Cleanup job
    let _ = crate::store::kv().delete(job_id_key);
    let _ = host::http::send(host::http::HTTPRequest {
        method: "DELETE".into(),
        url: format!("{}/job?job_id={}", acoustid_url, job_id),
        headers: std::collections::HashMap::new(),
        no_follow_redirects: false,
        body: vec![],
        timeout_ms: 5_000,
    });

    // Remove files the sidecar actually processed (path-based — results can
    // fail per file, so a positional skip would drop the wrong entries) and
    // REPAIR rejected entries instead of retrying them with the same stale
    // state forever:
    //  - transient failures (mtime mismatch / file not found): a tag write
    //    moves the file's mtime after the list froze it — refresh to disk
    //    truth so the next round fingerprints (audio unchanged; one-time
    //    idempotency-cache miss). A file that vanished was moved/deleted —
    //    drop it, the walk re-indexes it at its new path. (The frozen-mtime
    //    loop hard-stuck library 1 at 45 files for weeks: group defers while
    //    the list is non-empty, so nothing after verify could run.)
    //  - hard failures: bounded retries — an unfingerprintable file must not
    //    pin the list (and with it group/plan/move) forever.
    let root = lib_root(library_id)?;
    let mut failed: std::collections::HashMap<String, bool> = std::collections::HashMap::new();
    if let Some(obj) = result.get("results").and_then(|r| r.as_object()) {
        for entry in obj.values() {
            if entry.get("ok").and_then(|o| o.as_bool()) == Some(true) {
                continue;
            }
            let Some(p) = entry
                .get("path")
                .and_then(|p| p.as_str())
                .filter(|p| !p.is_empty())
            else {
                continue;
            };
            let transient = entry.get("transient").and_then(|t| t.as_bool()).unwrap_or(false);
            failed.insert(sidecar_result_rel(library_id, p), transient);
        }
    }
    let failcount_key = format!("verify.failcount.{library_id}");
    let mut failcounts: std::collections::HashMap<String, u32> = crate::store::kv()
        .get(&failcount_key)
        .ok()
        .flatten()
        .and_then(|v| serde_json::from_slice(&v).ok())
        .unwrap_or_default();
    let mut remaining: Vec<(String, i64)> = Vec::new();
    for (rel, mtime) in unverified {
        if done.iter().any(|d| d == rel) {
            failcounts.remove(rel);
            continue;
        }
        match failed.get(rel) {
            // Transient (mtime mismatch / not found): refresh to disk truth
            // when the file exists, drop it when it's gone. Bounded anyway —
            // a file the sidecar can't see (mount drift) would otherwise
            // refresh-and-retry within the run forever and pin `group`.
            Some(true) => {
                let abs = root.join(rel);
                if std::fs::metadata(&abs).is_ok() {
                    let n = failcounts.entry(rel.clone()).or_insert(0);
                    *n += 1;
                    if *n >= 10 {
                        crate::wasm::log_warn(&format!(
                            "verify: dropping {rel} after {n} transient failures — re-index retries next run"
                        ));
                        failcounts.remove(rel);
                    } else {
                        remaining.push((rel.clone(), file_mtime(&abs)));
                    }
                } else {
                    crate::wasm::log_info(&format!(
                        "verify: dropping {rel} — file gone (moved/deleted), re-index picks it up"
                    ));
                    failcounts.remove(rel);
                }
            }
            Some(false) => {
                let n = failcounts.entry(rel.clone()).or_insert(0);
                *n += 1;
                if *n >= 5 {
                    crate::wasm::log_warn(&format!(
                        "verify: giving up on {rel} after {n} hard failures — leaving it for a later pass"
                    ));
                    failcounts.remove(rel);
                } else {
                    remaining.push((rel.clone(), *mtime));
                }
            }
            // No result for this file (job expired mid-run) — retry as-is.
            None => remaining.push((rel.clone(), *mtime)),
        }
    }
    if failcounts.is_empty() {
        let _ = crate::store::kv().delete(&failcount_key);
    } else if let Ok(v) = serde_json::to_vec(&failcounts) {
        let _ = crate::store::kv().set(&failcount_key, v);
    }
    if remaining.is_empty() {
        let _ = crate::store::kv().delete(unverified_key);
        // Completion ends the verify run — a stale cursor here would poison
        // the next run (skip() past the end of the recomputed list).
        let _ = crate::store::kv().delete(&format!("verify_cursor.{}", library_id));
    } else {
        // Remaining carries the refreshed mtimes built above — the sidecar
        // validates them before fingerprinting, so stale ones would loop.
        let _ = crate::store::kv().set(unverified_key, serde_json::to_vec(&remaining).unwrap_or_default());
        // Reset cursor since the list was truncated — next send starts from the beginning.
        let _ = crate::store::kv().delete(&format!("verify_cursor.{}", library_id));
        // If sidecar returned 0 results but files remain, log it.
        if processed == 0 {
            crate::wasm::log_warn(&format!(
                "verify_step: sidecar returned 0 results for {} files, retrying",
                remaining.len()
            ));
        }
    }

    if remaining.is_empty() {
        let _ = crate::store::kv().set(&format!("scan.donev2.{}", library_id), b"1".to_vec());
        crate::wasm::enqueue_group_task(library_id)?;
        post_scan_status(cfg, library_id, processed, "verification complete");
        Ok((ScanOutcome::Done, processed))
    } else {
        crate::wasm::enqueue_verify_task(library_id)?;
        post_scan_status(cfg, library_id, processed, &format!(
            "verifying... {}/{} files verified", processed, unverified.len()
        ));
        Ok((ScanOutcome::More, processed))
    }
}

/// AcoustID circuit breaker: when the sidecar drops mid-run, pause the batch
/// After the scan completes: load the index, group files into albums by their
/// tags, and enqueue plan tasks for each group (batched).
/// AcoustID sidecar; files that still can't be identified are left in place.
/// Detect whether Navidrome's underlying database changed under us (a fresh
/// install, a restored/blank DB, or a different data folder). When it has, the
/// plugin's cached scan index, star tallies and play/skip stats are keyed to
/// the OLD database's media file IDs and are now meaningless - so we clear
/// them and rebuild fresh.
///
/// Fingerprint = sorted library mount points + the Navidrome media-file count
/// (via getScanStatus). A fresh DB typically has a count near 0 and/or a
/// different mount set, so it won't match the stored fingerprint.
pub fn detect_db_change(cfg: &Config) {
    let Some(fp) = db_fingerprint(cfg) else { return };
    let key = "db.fingerprint";
    let prev = crate::store::kv()
        .get(key)
        .ok()
        .flatten()
        .map(|v| String::from_utf8_lossy(&v).into_owned());
    let _ = crate::store::kv().set(key, fp.as_bytes().to_vec());
    // No stored fingerprint yet = first run on this DB; nothing to clear.
    let Some(prev) = prev else { return };
    if prev == fp {
        return;
    }
    crate::wasm::log_info(&format!(
        "DB fingerprint changed (was '{prev}', now '{fp}') - clearing stale scan index, star tallies and play/skip stats"
    ));
    clear_stale_state();
}

/// Build a fingerprint of the current Navidrome library state.
pub(super) fn db_fingerprint(cfg: &Config) -> Option<String> {
    let mut mounts: Vec<String> = Vec::new();
    for &lib_id in &crate::wasm::target_libraries(cfg) {
        if let Ok(root) = library_real_path(lib_id) {
            mounts.push(root);
        }
    }
    mounts.sort();
    // Media-file count from getScanStatus (0 on a fresh DB).
    let count = get_media_count(cfg);
    Some(format!("{}|{}", mounts.join(","), count))
}

/// Query Navidrome's getScanStatus for the media file count.
pub(super) fn get_media_count(cfg: &Config) -> i64 {
    let user = crate::wasm::scan_user(cfg);
    if user.is_empty() {
        return 0;
    }
    match host::subsonicapi::call(&format!("getScanStatus?u={user}")) {
        Ok(json) => serde_json::from_str::<Value>(&json)
            .ok()
            .and_then(|v| v.pointer("/subsonic-response/scanStatus/count").and_then(|c| c.as_i64()))
            .unwrap_or(0),
        Err(_) => 0,
    }
}

/// Clear keys that are bound to Navidrome media file IDs from the old DB.
pub(super) fn clear_stale_state() {
    let mut cleared = 0usize;
    for prefix in ["scan.filev2.", "scan.stackv2.", "star.tally.", "star.pub.", "stat.play.", "stat.skip.", "submit.done.", "write.mbid."] {
        if let Ok(keys) = crate::store::kv().list(prefix) {
            for k in keys {
                if crate::store::kv().delete(&k).is_ok() {
                    cleared += 1;
                }
            }
        }
    }
    // Reset the per-run album budget so a fresh DB isn't throttled by leftover
    // maxAlbumsPerRun state.
    let _ = crate::store::kv().delete("run.albums.remaining");
    crate::wasm::log_info(&format!(
        "DB change: cleared {cleared} stale key(s) (scan index, stars, stats)"
    ));
}

