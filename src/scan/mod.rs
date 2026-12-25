// Full-library scan: a chunked, resumable walk that builds a metadata index,
// then groups files into albums by their TAGS (not folders) and plans/applies
// the result. Only available on the wasm target (uses host services).

use std::path::Path;

use nd_pdk::host;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::config::{Config, Mode};
use crate::organizer::is_audio;
use crate::state::{cap_ms, past, remain_ms, since};
use crate::tags::TrackTags;

pub(super) fn lib_root(library_id: i32) -> Result<std::path::PathBuf, String> {
    let lib = host::library::get_library(library_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("library {library_id} not found"))?;
    if lib.mount_point.is_empty() {
        return Err("library has no filesystem mount".into());
    }
    Ok(Path::new(&lib.mount_point).to_path_buf())
}

/// The library's REAL path as Navidrome sees it (e.g. /music, /unsorted). The
/// AcoustID sidecar must mount the library at this same path, so the plugin
/// sends `{path}/{rel}` when asking it to fingerprint a file.
pub(super) fn library_real_path(library_id: i32) -> Result<String, String> {
    let lib = host::library::get_library(library_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("library {library_id} not found"))?;
    if lib.path.is_empty() {
        return Err(format!("library {library_id} has no path configured"));
    }
    Ok(lib.path.trim_end_matches('/').to_string())
}

/// Sidecar-visible absolute path: Navidrome's mount_point (/libraries/N) is NOT
/// what the sidecar mounts — it mounts lib.path (/music, /unsorted). Rewrite the
/// prefix so os.path.exists() inside the sidecar container finds the file.
pub(crate) fn sidecar_path(library_id: i32, abs: &std::path::Path) -> String {
    let mp = lib_root(library_id)
        .ok()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let real = library_real_path(library_id).unwrap_or_default();
    let s = abs.to_string_lossy();
    if !mp.is_empty() && !real.is_empty() && s.starts_with(&mp) {
        format!("{}{}", real, &s[mp.len()..])
    } else {
        s.into_owned()
    }
}

pub(super) fn stack_key(library_id: i32) -> String {
    format!("scan.stackv2.{library_id}")
}
pub(super) fn file_key(library_id: i32, rel: &str) -> String {
    crate::state::file_index_key(library_id, rel)
}

/// Unwrap the index value format `{"tags": {...}}` written by index_step.
/// plan_singles used to parse the wrapper as TrackTags directly — every
/// parse failed and the whole Singles queue was consumed with 0 moves.
pub(super) fn parse_file_tags(v: &[u8]) -> Option<TrackTags> {
    let val: serde_json::Value = serde_json::from_slice(v).ok()?;
    let tags = val.get("tags")?.clone();
    if tags.is_null() {
        return None;
    }
    serde_json::from_value::<TrackTags>(tags).ok()
}

pub(super) fn load_stack(key: &str) -> Vec<String> {
    match crate::store::kv().get(key) {
        Ok(Some(v)) => serde_json::from_slice(&v).unwrap_or_else(|_| vec![String::new()]),
        _ => vec![String::new()],
    }
}

pub(super) fn file_mtime(path: &Path) -> i64 {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Read + index one file's tags (skips unchanged files via mtime cache).
/// Returns `true` if the file was actually (re)indexed, `false` if skipped.
pub(super) fn index_file(cfg: &Config, library_id: i32, rel: &str, abs: &Path) -> Result<bool, String> {
    let mtime = file_mtime(abs);
    let key = file_key(library_id, rel);
    if let Ok(Some(v)) = crate::store::kv().get(&key) {
        if let Ok(val) = serde_json::from_slice::<Value>(&v) {
            if val.get("mtime").and_then(|m| m.as_i64()) == Some(mtime) {
                return Ok(false);
            }
        }
    }
    let mut tags = crate::tags::read_tags(abs);
    // Tagless / empty-tagged files: fall back to parsing the filename so they
    // still participate in organization (gated by parseFilenames).
    let usable = tags
        .as_ref()
        .map(|t| !t.title.trim().is_empty() || !t.artist.trim().is_empty())
        .unwrap_or(false);
    if !usable && cfg.parse_filenames {
        tags = Some(crate::organizer::tags_from_filename(rel));
    }
    let entry = match tags {
        Some(t) => json!({ "rel": rel, "tags": t, "mtime": mtime }),
        None => json!({ "rel": rel, "tags": null, "mtime": mtime }),
    };
    crate::store::kv().set(&key, entry.to_string().into_bytes()).map_err(|e| e.to_string())?;
    Ok(true)
}

/// How a scan chunk ended: `More` = resume next task, `Done` = the walk
/// finished, `Paused` = hit the per-pass `maxScanEntries` cap (resumes next run).
pub enum ScanOutcome {
    More,
    Done,
    Paused,
}

/// Scan the next chunk of the library. Returns `(outcome, files_indexed)`.
pub fn scan_step(cfg: &Config, library_id: i32) -> Result<(ScanOutcome, usize), String> {
    let root = lib_root(library_id)?;
    let key = stack_key(library_id);
    let mut stack = load_stack(&key);
    let files_per_task = cfg.files_per_scan_task.max(1);
    // Cap directories walked per task to avoid the 30s WASM deadline on fresh
    // rescans where the directory tree is large. Tag indexing is already capped
    // by files_per_task; this caps the directory traversal overhead.
    // ponytail: hardcoded limit, add config field if users need to tune it.
    let dirs_per_task: usize = 50;
    let mut dirs_walked: usize = 0;
    // Per-pass cumulative cap (maxScanEntries; 0 = unlimited). run_pass resets
    // this counter, so the cap throttles how much one pass indexes; the saved
    // stack resumes where it stopped on the next run.
    let pass_count = crate::store::kv()
        .get(&format!("scan.pass.{library_id}"))
        .ok()
        .flatten()
        .and_then(|v| String::from_utf8_lossy(&v).parse::<usize>().ok())
        .unwrap_or(0);
    let cap = cfg.max_scan_entries;
    let mut processed = 0usize;
    let mut skipped = 0usize;
    let mut hit_limit = false;
    let mut last_rel: String = String::new();
    let _initial_stack = stack.len();
    // Hard time cap: break out before the WASM deadline regardless of
    // dir/file counters. Check every 200 dirs to avoid syscall overhead.
    let scan_start = std::time::SystemTime::now();
    let time_budget = std::time::Duration::from_secs(15);
    let mut dirs_since_check: usize = 0;

    crate::wasm::log_info(&format!(
        "scan_step: starting chunk, stack={} files, pass_count={}",
        stack.len(), pass_count
    ));

    while let Some(dir_rel) = stack.pop() {
        if crate::organizer::is_excluded(&dir_rel, &cfg.exclude_paths) {
            continue;
        }
        // Time-based break: bail before the 30s WASM deadline.
        dirs_since_check += 1;
        if dirs_since_check >= 200 {
            dirs_since_check = 0;
            if past(scan_start, time_budget) {
                stack.push(dir_rel);
                hit_limit = true;
                break;
            }
        }
        let dir_path = root.join(&dir_rel);
        let Ok(entries) = std::fs::read_dir(&dir_path) else {
            continue;
        };
        let mut subdirs: Vec<String> = Vec::new();
        let dir_start_processed = processed;
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if cfg.skip_hidden_files && name.starts_with('.') {
                continue;
            }
            let Ok(ft) = entry.file_type() else { continue };
            let rel = if dir_rel.is_empty() {
                name.clone()
            } else {
                format!("{dir_rel}/{name}")
            };
            if ft.is_dir() {
                subdirs.push(rel);
            } else if ft.is_file() && is_audio(&name) {
                if cap > 0 && pass_count + processed >= cap {
                    hit_limit = true;
                    break;
                }
                last_rel = rel.clone();
                let did_work = index_file(cfg, library_id, &rel, &entry.path())?;
                if did_work {
                    processed += 1;
                } else {
                    skipped += 1;
                }
                if processed >= files_per_task {
                    hit_limit = true;
                    break;
                }
            }
        }
        for sub in subdirs.into_iter().rev() {
            stack.push(sub);
        }
        // Only count directories that actually indexed new files toward the
        // budget. Fully-indexed dirs are free — the scan walks them once to
        // confirm, then skips them on subsequent chunks via mtime checks.
        if processed > dir_start_processed {
            dirs_walked += 1;
        }
        if dirs_walked >= dirs_per_task {
            // Save remaining stack and re-enqueue to stay under 30s.
            stack.push(dir_rel);
            hit_limit = true;
            break;
        }
        if hit_limit {
            // Resume this dir next time (already-indexed files are skipped).
            stack.push(dir_rel);
            break;
        }
    }

    // Record the per-pass count so the cap is cumulative across chunks.
    let _ = crate::store::kv().set(
        &format!("scan.pass.{library_id}"),
        (pass_count + processed).to_string().into_bytes(),
    );
    let capped = cap > 0 && pass_count + processed >= cap && hit_limit;
    crate::wasm::log_info(&format!(
        "scan_step: chunk done, processed={}, skipped={}, stack_now={}, hit_limit={}",
        processed, skipped, stack.len(), hit_limit
    ));

    if capped {
        crate::store::kv().set(&key, serde_json::to_vec(&stack).unwrap_or_default())
            .map_err(|e| e.to_string())?;
        post_scan_status(cfg, library_id, processed, &last_rel);
        Ok((ScanOutcome::Paused, processed))
    } else if hit_limit {
        crate::store::kv().set(&key, serde_json::to_vec(&stack).unwrap_or_default())
            .map_err(|e| e.to_string())?;
        crate::wasm::enqueue_scan_task(library_id)?;
        post_scan_status(cfg, library_id, processed, &last_rel);
        Ok((ScanOutcome::More, processed))
    } else {
        let _ = crate::store::kv().delete(&key);
        let _ = crate::store::kv().set(&format!("scan.donev2.{library_id}"), b"1".to_vec());
        crate::wasm::enqueue_group_task(library_id)?;
        post_scan_status(cfg, library_id, processed, &last_rel);
        Ok((ScanOutcome::Done, processed))
    }
}

/// Push a scan-progress status to the webhook dashboard after every chunk so
/// the user sees activity during the (slow) library scan, not just at the end.
pub(super) fn post_scan_status(cfg: &Config, library_id: i32, chunk: usize, current_file: &str) {
    let total = {
        let key = format!("scan.count.{library_id}");
        let cur: i64 = crate::store::kv().get(&key)
            .ok()
            .flatten()
            .and_then(|v| String::from_utf8_lossy(&v).parse().ok())
            .unwrap_or(0);
        let new = cur + chunk as i64;
        let _ = crate::store::kv().set(&key, new.to_string().into_bytes());
        new
    };

    // Calculate ETA if we have a known total from phase-specific KV keys.
    let (known_total, phase_name) = if let Some(v) = crate::store::kv()
        .get(&format!("scan.verify_total.{library_id}"))
        .ok()
        .flatten()
        .and_then(|v| String::from_utf8(v).ok())
        .and_then(|s| s.parse::<i64>().ok())
    {
        (Some(v), "verify")
    } else if let Some(v) = crate::store::kv()
        .get(&format!("scan.index_total.{library_id}"))
        .ok()
        .flatten()
        .and_then(|v| String::from_utf8(v).ok())
        .and_then(|s| s.parse::<i64>().ok())
    {
        (Some(v), "index")
    } else {
        (None, "scan")
    };

    let eta = if let Some(tot) = known_total {
        if total > 0 && tot > total {
            let start_key = format!("scan.phase_start.{}", library_id);
            let start_ts: i64 = crate::store::kv()
                .get(&start_key)
                .ok()
                .flatten()
                .and_then(|v| String::from_utf8(v).ok())
                .and_then(|s| s.parse().ok())
                .unwrap_or_else(|| {
                    let now = crate::state::now_ts();
                    let _ = crate::store::kv().set(&start_key, now.to_string().into_bytes());
                    now
                });
            let elapsed = crate::state::now_ts() - start_ts;
            if elapsed > 0 {
                let rate = total as f64 / elapsed as f64;
                Some(((tot - total) as f64 / rate) as u64)
            } else {
                None
            }
        } else {
            None
        }
    } else {
        None
    };

    let status = serde_json::json!({
        "ts": crate::state::now_ts(),
        "mode": crate::wasm::mode_label(cfg),
        "inProgress": true,
        "phase": phase_name,
        "filesScanned": total,
        "chunkSize": chunk,
        "currentFile": current_file,
        "etaSeconds": eta,
        "libraries": [{
            "id": library_id,
            "albumsFound": 0,
            "albumsToMove": 0,
            "fileMoves": 0,
            "kept": 0,
            "skipped": 0,
            "duplicates": 0,
            "filesScanned": total
        }],
        "warnings": [],
        "integrations": crate::wasm::integration_health(cfg),
        "tasks": crate::wasm::task_log(),
    })
    .to_string();
    crate::wasm::post_webhook(cfg, &status);
}

/// Post a lightweight phase-only status so the dashboard pipeline stepper
/// highlights the current phase (group, plan, etc.) during processing.
/// Optionally includes ETA if current/total are provided.
pub(super) fn post_phase_status(cfg: &Config, library_id: i32, phase: &str) {
    let status = serde_json::json!({
        "ts": crate::state::now_ts(),
        "mode": crate::wasm::mode_label(cfg),
        "inProgress": true,
        "phase": phase,
        "phaseDetail": match phase {
            "group" => "Loading indexed files and reading tags from KV store...",
            "plan" => "Moving files to organized folders and recording rollback...",
            "enrich" => "Running metadata enrichment (artwork, lyrics, genre, etc.)...",
            "cleanup" => "Removing empty no-audio folders...",
            _ => "",
        },
        "libraries": [{
            "id": library_id,
            "albumsFound": 0,
            "albumsToMove": 0,
            "fileMoves": 0,
            "kept": 0,
            "skipped": 0,
            "duplicates": 0,
        }],
        "warnings": [],
        "integrations": crate::wasm::integration_health(cfg),
        "tasks": crate::wasm::task_log(),
    })
    .to_string();
    crate::wasm::post_webhook(cfg, &status);
}

/// Post scan status with ETA calculation.
/// `current` = items processed so far, `total` = total items (0 if unknown).
pub(super) fn post_scan_status_with_eta(cfg: &Config, library_id: i32, phase: &str, current: usize, total: usize, current_file: &str) {
    // Calculate ETA based on processing rate.
    let eta_seconds = if current > 0 && total > current {
        // Load start time for this phase from KV.
        let start_key = format!("scan.phase_start.{}.{}", library_id, phase);
        let start_ts: i64 = crate::store::kv()
            .get(&start_key)
            .ok()
            .flatten()
            .and_then(|v| String::from_utf8(v).ok())
            .and_then(|s| s.parse().ok())
            .unwrap_or_else(|| {
                // First call — record start time.
                let now = crate::state::now_ts();
                let _ = crate::store::kv().set(&start_key, now.to_string().into_bytes());
                now
            });
            let elapsed = crate::state::now_ts() - start_ts;
            if elapsed > 0 {
                let rate = current as f64 / elapsed as f64;
                let remaining = (total - current) as f64 / rate;
                Some(remaining as u64)
            } else {
                None
            }
        } else {
            None
        };

        let status = serde_json::json!({
            "ts": crate::state::now_ts(),
            "mode": crate::wasm::mode_label(cfg),
            "inProgress": true,
            "phase": phase,
            "phaseDetail": format!("{}/{} files {}", current, total, current_file),
            "progress": {
                "current": current,
                "total": total,
                "percent": if total > 0 { (current as f64 / total as f64 * 100.0) as u64 } else { 0 },
                "etaSeconds": eta_seconds,
            },
            "libraries": [{
                "id": library_id,
                "filesScanned": current,
            }],
            "warnings": [],
            "integrations": crate::wasm::integration_health(cfg),
            "tasks": crate::wasm::task_log(),
        })
        .to_string();
        crate::wasm::post_webhook(cfg, &status);
    }

// ---------------------------------------------------------------------------
// Snapshot scan: two-phase walk → index
// ---------------------------------------------------------------------------

pub(super) fn walk_stack_key(library_id: i32) -> String {
    format!("scan.walkv2.{library_id}")
}
pub(super) fn walk_files_key(library_id: i32) -> String {
    format!("scan.walkfiles.{library_id}")
}

/// Phase 1: Walk the directory tree and collect audio file paths + mtimes.
/// No tag reading — just filesystem traversal. Each chunk walks until the
/// time budget expires, saves the accumulated list, and re-enqueues.
/// When the tree is fully walked, transitions to Phase 2 (index_step).
pub fn walk_step(
    cfg: &Config,
    library_id: i32,
) -> Result<ScanOutcome, String> {
    let root = lib_root(library_id)?;
    let key = walk_stack_key(library_id);
    let mut stack = load_stack(&key);

    // Delta approach: don't load the full accumulated file list (too expensive
    // for 30K+ entries). Instead, accumulate new files in memory and save to a
    // delta key. When walk completes, merge delta into the main file list.
    let files_key = walk_files_key(library_id);
    let delta_key = format!("scan.walkdelta.{library_id}");
    let mut files: Vec<(String, i64)> = Vec::new();

    // Only clear stale state on first chunk (when delta doesn't exist yet).
    if crate::store::kv().get(&delta_key).ok().flatten().is_none() {
        let _ = crate::store::kv().delete(&files_key);
        let _ = crate::store::kv().delete(&format!("scan.walkcount.{library_id}"));
    }

    // Load the current file count for the log message (avoid full deserialization).
    let file_count: usize = crate::store::kv()
        .get(&format!("scan.walkcount.{library_id}"))
        .ok()
        .flatten()
        .and_then(|v| String::from_utf8(v).ok())
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);

    // Track visited directories to avoid re-walking the same dirs.
    let dirs_key = format!("scan.walkdirs.{library_id}");
    let mut visited_dirs: std::collections::HashSet<String> = crate::store::kv()
        .get(&dirs_key)
        .ok()
        .flatten()
        .and_then(|v| serde_json::from_slice(&v).ok())
        .unwrap_or_default();

    // Dedup stack against visited_dirs — removes dead entries from previous chunks.
    stack.retain(|d| !visited_dirs.contains(d));

    // Track seen files to avoid counting duplicates (symlinks, hardlinks).
    let mut seen_files: std::collections::HashSet<String> = std::collections::HashSet::new();

    let scan_start = std::time::SystemTime::now();
    let time_budget = std::time::Duration::from_secs(15);
    let mut dirs_since_check: usize = 0;
    let mut dirs_walked: usize = 0;
    let mut entries_since_check: usize = 0;
    // Cap entries per chunk to avoid one huge directory consuming the entire
    // 30s budget. Time check runs every 200 entries to avoid syscall overhead.
    let entries_per_chunk: usize = 500;
    let mut hit_limit = false;

    crate::wasm::log_info(&format!(
        "walk_step: starting chunk, stack={}, files_so_far={}",
        stack.len(), file_count + files.len()
    ));

    while let Some(dir_rel) = stack.pop() {
        if crate::organizer::is_excluded(&dir_rel, &cfg.exclude_paths) {
            continue;
        }
        // Skip directories already fully walked in previous chunks.
        if !visited_dirs.insert(dir_rel.clone()) {
            continue;
        }
        dirs_since_check += 1;
        if dirs_since_check >= 10 {
            dirs_since_check = 0;
            if past(scan_start, time_budget) {
                stack.push(dir_rel);
                break;
            }
        }
        let dir_path = root.join(&dir_rel);
        let Ok(entries) = std::fs::read_dir(&dir_path) else {
            continue;
        };
        let mut subdirs: Vec<String> = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if cfg.skip_hidden_files && name.starts_with('.') {
                continue;
            }
            let rel = if dir_rel.is_empty() {
                name.clone()
            } else {
                format!("{dir_rel}/{name}")
            };
            // Check extension first to skip stat calls on non-audio files.
            if is_audio(&name) {
                if let Ok(ft) = entry.file_type() {
                    if ft.is_file() {
                        let mtime = file_mtime(&entry.path());
                        if seen_files.insert(rel.clone()) {
                            files.push((rel, mtime));
                        }
                    }
                }
            } else if let Ok(ft) = entry.file_type() {
                if ft.is_dir() {
                    subdirs.push(rel);
                }
            }
            entries_since_check += 1;
            if entries_since_check >= 200 {
                entries_since_check = 0;
                if past(scan_start, time_budget) || files.len() >= entries_per_chunk {
                    hit_limit = true;
                    break;
                }
            }
        }
        for sub in subdirs.into_iter().rev() {
            // Only push subdirs not already visited or queued.
            // Use visited_dirs for O(1) lookup instead of stack.contains() which is O(n).
            if !visited_dirs.contains(&sub) {
                stack.push(sub);
            }
        }
        dirs_walked += 1;
        if hit_limit {
            break;
        }
    }

    crate::wasm::log_info(&format!(
        "walk_step: chunk done, dirs_walked={}, new_files={}, stack_remaining={}",
        dirs_walked, files.len(), stack.len()
    ));

    let total_files = file_count + files.len();

    if stack.is_empty() {
        // Tree fully walked — merge delta into main file list and transition.
        let _ = crate::store::kv().delete(&key);
        let _ = crate::store::kv().delete(&dirs_key);
        // Load accumulated delta from previous chunks, then clean it up.
        let mut all_files: Vec<(String, i64)> = crate::store::kv()
            .get(&delta_key)
            .ok()
            .flatten()
            .and_then(|v| serde_json::from_slice(&v).ok())
            .unwrap_or_default();
        let _ = crate::store::kv().delete(&delta_key);
        // Append files from this final chunk.
        all_files.extend(files);
        crate::store::kv()
            .set(&files_key, serde_json::to_vec(&all_files).unwrap_or_default())
            .map_err(|e| e.to_string())?;
        // Save file count for next walk's log message.
        let _ = crate::store::kv().set(&format!("scan.walkcount.{library_id}"), all_files.len().to_string().into_bytes());
        crate::wasm::enqueue_index_task(library_id)?;
        post_scan_status(cfg, library_id, 0, &format!("walk complete: {} files found", all_files.len()));
        Ok(ScanOutcome::Done)
    } else {
        // More directories to walk — save delta + state and re-enqueue.
        crate::store::kv()
            .set(&key, serde_json::to_vec(&stack).unwrap_or_default())
            .map_err(|e| e.to_string())?;
        // Save only new files from this chunk (delta), not the full list.
        if !files.is_empty() {
            // Append delta to existing delta key.
            let mut delta: Vec<(String, i64)> = crate::store::kv()
                .get(&delta_key)
                .ok()
                .flatten()
                .and_then(|v| serde_json::from_slice(&v).ok())
                .unwrap_or_default();
            delta.extend(files);
            crate::store::kv()
                .set(&delta_key, serde_json::to_vec(&delta).unwrap_or_default())
                .map_err(|e| e.to_string())?;
            // Update file count for next chunk's log message.
            let _ = crate::store::kv().set(&format!("scan.walkcount.{library_id}"), delta.len().to_string().into_bytes());
        }
        crate::store::kv()
            .set(&dirs_key, serde_json::to_vec(&visited_dirs).unwrap_or_default())
            .map_err(|e| e.to_string())?;
        crate::wasm::enqueue_walk_task(library_id)?;
        post_scan_status(cfg, library_id, 0, &format!(
            "walking... {} files found, {} directories remaining",
            total_files, stack.len()
        ));
        Ok(ScanOutcome::More)
    }
}

/// Phase 2: Index files from the snapshot list collected by walk_step.
/// Reads tags for each file, stores in KV for group_step. Chunked by
/// files_per_task to stay under the 30s WASM deadline.
pub fn index_step(
    cfg: &Config,
    library_id: i32,
) -> Result<(ScanOutcome, usize), String> {
    let root = lib_root(library_id)?;
    let files_key = walk_files_key(library_id);
    let cursor_key = format!("scan.index_cursor.{library_id}");
    let indexed_key = format!("scan.indexed.{library_id}");
    let paths_key = format!("scan.group_paths.{library_id}");
    // ponytail: propagate read errors — during a mysql outage the fallback
    // store misses, and treating that as "no files" silently completed the
    // index phase (twice: deleted cursor + enqueued group with 0 files).
    let files: Vec<(String, i64)> = crate::store::kv()
        .get(&files_key)
        .map_err(|e| format!("index_step: files_key read failed: {e}"))?
        .and_then(|v| serde_json::from_slice(&v).ok())
        .unwrap_or_default();

    if files.is_empty() {
        // Nothing to index — transition to group phase.
        let _ = crate::store::kv().delete(&files_key);
        let _ = crate::store::kv().delete(&cursor_key);
        let _ = crate::store::kv().set(&format!("scan.donev2.{library_id}"), b"1".to_vec());
        crate::wasm::enqueue_group_task(library_id)?;
        post_scan_status(cfg, library_id, 0, "index complete");
        return Ok((ScanOutcome::Done, 0));
    }

    // Resume from cursor — skip files already checked in previous chunks.
    let mut i: usize = crate::store::kv()
        .get(&cursor_key)
        .ok()
        .flatten()
        .and_then(|v| String::from_utf8(v).ok())
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    if i > files.len() {
        i = 0;
    }

    // Both list keys hold walk_files content, which is frozen for the whole
    // index phase (walk completes first; init/force-rescan clear both keys),
    // so after the first chunk of a pass they never change. Re-serializing
    // them every chunk costs ~10s of wasm CPU + two multi-MB KV writes —
    // the tail that was killing tasks at the 30s deadline mid-pass.
    let have_lists = crate::store::kv().get(&indexed_key).ok().flatten().is_some()
        && crate::store::kv().get(&paths_key).ok().flatten().is_some();

    let files_per_task = cfg.files_per_scan_task.max(1);
    let cap = cfg.max_scan_entries;
    let pass_count: usize = crate::store::kv()
        .get(&format!("scan.pass.{library_id}"))
        .ok()
        .flatten()
        .and_then(|v| String::from_utf8_lossy(&v).parse().ok())
        .unwrap_or(0);

    let scan_start = std::time::SystemTime::now();
    // 15s budget — Navidrome's WASM scheduler kills at ~27s.
    // ponytail: the WASM clock accrues while running, not while blocked in
    // host calls (kv HTTP, mount stats) — on IO-heavy chunks the budget
    // starves and the task gets killed at 30s instead. iters_per_task counts
    // ALL iterations (skips included) so every chunk ends predictably.
    let time_budget = std::time::Duration::from_secs(15);
    let start_i = i;
    // ponytail: count break must be SMALL — a cold index_file costs ~360ms
    // (kv get + lofty tag read + kv set, each a WASM→sidecar HTTP hop) and
    // elapsed() does NOT accrue host-call time, so the time budget never
    // fires. 30 iters ≈ 11s typical / ~21s worst, under the 30s kill.
    // filesPerScanTask drives the count; 30 is the deadline-safe ceiling —
    // a cold 200-file chunk would run ~72s and get killed mid-task.
    let iters_per_task: usize = files_per_task.min(30);
    let mut processed = 0usize;
    let mut skipped = 0usize;
    let mut last_rel = String::new();

    crate::wasm::log_info(&format!(
        "index_step: starting chunk, cursor={}, files_total={}, pass_count={}",
        i, files.len(), pass_count
    ));

    // Process files from cursor position.
    // Skip files whose mtime hasn't changed (already indexed).
    while i < files.len() {
        if i - start_i >= iters_per_task {
            break;
        }
        if past(scan_start, time_budget) {
            break;
        }
        if cap > 0 && pass_count + processed >= cap {
            break;
        }
        if processed >= files_per_task {
            break;
        }
        let (rel, _) = &files[i];
        last_rel = rel.clone();
        let abs = root.join(rel);
        // ponytail: no walk-mtime shortcut here — it compared against the
        // walk-snapshot (always equal on a fresh pass) and skipped EVERY file
        // before index_file could write its kv entry, leaving group_step with
        // zero entries. index_file's own kv+mtime check is the real gate.
        let did_work = index_file(cfg, library_id, rel, &abs)?;
        if did_work {
            processed += 1;
        } else {
            skipped += 1;
        }
        i += 1;
        if past(scan_start, time_budget) {
            break;
        }
    }

    let finished = i >= files.len();
    let capped = cap > 0 && pass_count + processed >= cap;
    let pass_key = format!("scan.pass.{library_id}");

    crate::wasm::log_info(&format!(
        "index_step: chunk done, processed={}, skipped={}, cursor={}/{}, pass={}",
        processed, skipped, i, files.len(), pass_count + processed
    ));

    if !finished || capped {
        // Not done yet — save cursor for resume and re-enqueue.
        let _ = crate::store::kv().set(&cursor_key, i.to_string().into_bytes());
        let _ = crate::store::kv().set(
            &pass_key,
            (pass_count + processed).to_string().into_bytes(),
        );
        // Save incremental progress to indexed key so group_step can read it
        // even if the final completion times out (40K serialization can exceed WASM budget).
        // Skipped when both keys already exist this pass — content unchanged.
        if !have_lists {
            let _ = crate::store::kv().set(&indexed_key, serde_json::to_vec(&files).unwrap_or_default());
            // Also save paths-only for group_step.
            let paths: Vec<String> = files.iter().map(|(rel, _)| rel.clone()).collect();
            if let Err(e) = crate::store::kv().set(&paths_key, serde_json::to_vec(&paths).unwrap_or_default()) {
                crate::wasm::log_warn(&format!("index_step: failed to write paths_key (incremental): {e}"));
            }
        }
        post_scan_status(cfg, library_id, processed, &last_rel);
        crate::wasm::enqueue_index_task(library_id)?;
        Ok((ScanOutcome::Paused, processed))
    } else {
        // All files done — save full list to indexed key for group_step.
        // Delete walk_files FIRST to free KV storage before writing indexed+unverified.
        // This prevents temporarily doubling storage (which can hit the 100MB KV limit
        // and cause WAL bloat that blocks plugin reload after crashes).
        let _ = crate::store::kv().delete(&files_key);
        // Rewrite the list keys only if the incremental copy never landed —
        // with files_key gone, have_lists is what group_step falls back on
        // when this completion call dies mid-write.
        if !have_lists {
            let files_bytes = serde_json::to_vec(&files).unwrap_or_default();
            crate::store::kv()
                .set(&indexed_key, files_bytes)
                .map_err(|e| e.to_string())?;
            // Store file paths only (no mtimes) for group_step to read quickly.
            // The full indexed_key (with mtimes) is too slow to deserialize in WASM.
            let paths: Vec<String> = files.iter().map(|(rel, _)| rel.clone()).collect();
            let paths_bytes = serde_json::to_vec(&paths).unwrap_or_default();
            crate::wasm::log_info(&format!(
                "index_step: writing paths_key={}, size={} bytes",
                paths_key, paths_bytes.len()
            ));
            if let Err(e) = crate::store::kv().set(&paths_key, paths_bytes) {
                crate::wasm::log_warn(&format!("index_step: failed to write paths_key: {e}"));
            }
        }
        // Delete cursor AFTER paths_key is written — group checks cursor to defer.
        let _ = crate::store::kv().delete(&cursor_key);
        // ponytail: no unverified pre-cache here — it stored paths WITHOUT
        // mtimes (the sidecar rejects mtime=0 entries) and without the
        // verified-filter, so verify re-swept everything and never landed
        // results. load_unverified's recompute writes pairs + filter instead.
        let _ = crate::store::kv().set(
            &pass_key,
            (pass_count + processed).to_string().into_bytes(),
        );
        post_scan_status(cfg, library_id, processed, &format!(
            "indexing complete: {} files indexed, {} skipped (unchanged)",
            processed, skipped
        ));
        crate::wasm::enqueue_verify_task(library_id)?;
        post_scan_status(cfg, library_id, processed, &last_rel);
        Ok((ScanOutcome::Done, processed))
    }
}

/// Phase 3: Verify file identities via AcoustID sidecar batch processing.
/// Loads unverified files, sends them to the acoustid sidecar in batches,
/// saves verified results to KV, and enqueues group task when complete.
///
/// Load or recompute the unverified file list. Cached in KV after first compute.
/// The entire recompute is budgeted to 20s to stay within the WASM 30s deadline.
pub(super) fn load_unverified(
    cfg: &Config,
    library_id: i32,
    indexed_key: &str,
    unverified_key: &str,
) -> Vec<(String, i64)> {
    // Try to load from unverified key: Vec<(String, i64)> (paths + mtimes).
    // Legacy paths-only entries fail this parse and fall through to the
    // recompute, which recovers mtimes from the index (the sidecar validates
    // mtime before fingerprinting) and applies the verified-filter.
    crate::store::kv()
        .get(unverified_key)
        .ok()
        .flatten()
        .and_then(|v| serde_json::from_slice::<Vec<(String, i64)>>(&v).ok())
        .unwrap_or_else(|| {
            crate::wasm::log_info("verify_step: recomputing unverified list from indexed key");
            let recompute_start = std::time::SystemTime::now();
            let recompute_budget = std::time::Duration::from_secs(20);

            let file_list: Vec<(String, i64)> = match crate::store::kv()
                .get(indexed_key)
                .ok()
                .flatten()
                .and_then(|v| serde_json::from_slice(&v).ok())
            {
                Some(list) => list,
                None => return vec![],
            };

            if past(recompute_start, recompute_budget) {
                crate::wasm::log_warn("verify_step: recompute budget exceeded after loading indexed list");
                return vec![];
            }

            let file_keys: Vec<String> = file_list.iter().map(|(rel, _)| file_key(library_id, rel)).collect();
            let batch_size_kv = 500;
            let mut verified_set: std::collections::HashSet<String> = std::collections::HashSet::new();
            for chunk in file_keys.chunks(batch_size_kv) {
                if past(recompute_start, recompute_budget) {
                    break;
                }
                if let Ok(entries) = crate::store::kv().get_many(chunk.to_vec()) {
                    for (k, v) in entries {
                        if let Ok(val) = serde_json::from_slice::<Value>(&v) {
                            if let Some(tags) = val.get("tags") {
                                if !tags.is_null() {
                                    let t = serde_json::from_value::<TrackTags>(tags.clone()).ok();
                                    // Placeholder artist/album_artist (missing, Unknown...,
                                    // ????-style, VA markers, bracketed forms of any of
                                    // those) → keep re-fingerprinting until MusicBrainz
                                    // identifies the file. Any recording/release/artist
                                    // mbid on it means the match already happened — that
                                    // is the "unless MB says it is" exemption: more
                                    // fingerprints would just return the same cached
                                    // result, and the artist fill that could happen from
                                    // it already ran. Unparseable KV entries count as
                                    // placeholder (same as the old missing-field default).
                                    let force_unknown = crate::organizer::force_unknown_artist(cfg, t.as_ref());

                                    if !force_unknown
                                        && !cfg.force_fingerprint
                                        && t.as_ref().is_some_and(|t| !t.mbid_album.is_empty())
                                    {
                                        verified_set.insert(k);
                                        continue;
                                    }
                                    if !force_unknown && tags.get("_acoustid_checked").and_then(|v| v.as_bool()).unwrap_or(false) {
                                        verified_set.insert(k);
                                    }
                                }
                            }
                        }
                    }
                }
            }

            let list: Vec<(String, i64)> = file_list.iter().filter(|(rel, _)| {
                !verified_set.contains(&file_key(library_id, rel))
            }).cloned().collect();
            crate::wasm::log_info(&format!(
                "verify_step: recompute done in {:?}, {} unverified of {} total (checked {}/{})",
                since(recompute_start), list.len(), file_list.len(),
                verified_set.len(), file_keys.len()
            ));
            let _ = crate::store::kv().set(unverified_key, serde_json::to_vec(&list).unwrap_or_default());
            list
        })
}

mod verify;
mod grouping;
mod cleanup;
mod plan;
mod refresh;

pub use verify::{verify_step, detect_db_change};
pub use grouping::{group_step, plan_singles_step};
pub use cleanup::cleanup_step;
pub use plan::{plan_move_step, plan_enrich_step};
pub use refresh::meta_refresh_step;

#[allow(unused_imports)]
pub(crate) use {cleanup::*, grouping::*, plan::*, refresh::*, verify::*};
