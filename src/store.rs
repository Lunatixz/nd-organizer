// Persistence for reports, logs and backups, plus the KVStore backend
// abstraction.
//
// The Navidrome host KVStore (per-plugin SQLite) is the default backend. When
// `persistenceBackend = mysql` + `persistenceUrl` are configured, the plugin's
// kvstore operations are routed to the mysql sidecar, which executes them
// against the user's MySQL/MariaDB database. The keys/values are identical, so
// the rest of the code is backend-agnostic.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::OnceLock;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use nd_pdk::host;
use serde_json::json;

/// The plugin storage mount guest path, if the host provides it and it is
/// writable. Never calls the `storage` host service.
fn storage_dir() -> Option<PathBuf> {
    let p = PathBuf::from("/storage");
    if std::fs::create_dir_all(&p).is_err() {
        return None;
    }
    let probe = p.join(".nd-organizer-probe");
    match std::fs::write(&probe, b"1") {
        Ok(()) => {
            let _ = std::fs::remove_file(&probe);
            Some(p)
        }
        Err(_) => None,
    }
}

/// Persistence backend.
#[derive(Clone)]
pub enum Kv {
    /// Navidrome-managed SQLite KVStore (default).
    Host,
    /// User's MySQL/MariaDB via the mysql sidecar.
    Mysql { url: String, db: MysqlDb },
}

/// Session-side circuit for the mysql sidecar: after an error or a slow
/// response, fail every kv op for `state::SIDECAR_COOLDOWN_SECS` instead of
/// letting every op burn seconds against a dead/hung sidecar. One slow call
/// used to blow the 30s task deadline and Navidrome's init deadline, killing
/// the whole organize queue. ponytail: session-scoped, no probe; re-arm = let
/// the window expire and try one op again. Decision logic is the pure
/// `state::sidecar_cooldown_until`.
static SIDE_COOLDOWN_UNTIL: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);
static SIDE_TRIPPED_LOG: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
const SIDE_COOLDOWN: &str = "sidecar cooldown";

#[derive(Clone)]
pub struct MysqlDb {
    pub host: String,
    pub port: u16,
    pub name: String,
    pub user: String,
    pub password: String,
}

/// Normalize KV keys to <= 250 bytes so long paths/titles never violate MariaDB's
/// VARCHAR(256) key limit or trip the MySQL sidecar circuit breaker.
fn safe_mysql_key(key: &str) -> String {
    if key.len() <= 200 {
        return key.to_string();
    }
    let h = crate::state::fnv1a64(key);
    let mut end = 180.min(key.len());
    while end > 0 && !key.is_char_boundary(end) {
        end -= 1;
    }
    format!("h:{h:016x}:{}", &key[..end])
}

/// The active backend, chosen from the plugin config. Cached once so kvstore
/// operations never pay a per-op config load (a scan chunk does hundreds of
/// them). The backend only changes when the plugin is reloaded (Navidrome
/// re-instantiates the wasm module on a config save/rescan).
pub fn kv() -> &'static Kv {
    static BACKEND: OnceLock<Kv> = OnceLock::new();
    BACKEND.get_or_init(|| build_backend(&crate::config::Config::load().unwrap_or_default()))
}

/// Backend selected from the config (host SQLite or the mysql sidecar).
fn build_backend(cfg: &crate::config::Config) -> Kv {
    if cfg.persistence_backend == "mysql" && !cfg.persistence_url.trim().is_empty() {
        Kv::Mysql {
            url: cfg.persistence_url.trim_end_matches('/').to_string(),
            db: MysqlDb {
                host: cfg.mysql_host.clone(),
                port: cfg.mysql_port,
                name: cfg.mysql_name.clone(),
                user: cfg.mysql_user.clone(),
                password: cfg.mysql_password.clone(),
            },
        }
    } else {
        Kv::Host
    }
}

/// A `Kv::Mysql` instance built from config, or None when not on the mysql backend.
fn mysql_backend(cfg: &crate::config::Config) -> Option<Kv> {
    match build_backend(cfg) {
        Kv::Mysql { .. } => Some(build_backend(cfg)),
        Kv::Host => None,
    }
}

impl Kv {
    /// Bypassed-sidecar gate: Err while the sidecar is in cooldown. Callers
    /// that log every failure suppress this marker (see get/set/delete).
    fn sidecar_gate(now: i64) -> Result<(), String> {
        if now < SIDE_COOLDOWN_UNTIL.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(SIDE_COOLDOWN.into());
        }
        Ok(())
    }

    /// Open the cooldown. Logs once per outage episode, not per op.
    fn trip_sidecar(why: &str) {
        SIDE_COOLDOWN_UNTIL.store(
            crate::state::now_ts() + crate::state::SIDECAR_COOLDOWN_SECS,
            std::sync::atomic::Ordering::Relaxed,
        );
        if !SIDE_TRIPPED_LOG.swap(true, std::sync::atomic::Ordering::Relaxed) {
            crate::wasm::log_warn(&format!(
                "mysql sidecar degraded ({why}); kv ops fail for {}s (tasks retry)",
                crate::state::SIDECAR_COOLDOWN_SECS
            ));
        }
    }

    fn clear_sidecar() {
        SIDE_COOLDOWN_UNTIL.store(0, std::sync::atomic::Ordering::Relaxed);
        if SIDE_TRIPPED_LOG.swap(false, std::sync::atomic::Ordering::Relaxed) {
            crate::wasm::log_info("mysql sidecar healthy again; resuming sidecar backend");
        }
    }

    /// POST an op to the mysql sidecar and return its `result` object. Failures
    /// and slow responses arm the session cooldown so the remaining ops in this
    /// task fail instantly (retry next pass) instead of burning the 30s budget.
    fn mysql_op(&self, op: &str, payload: serde_json::Value) -> Result<serde_json::Value, String> {
        Self::sidecar_gate(crate::state::now_ts())?;
        let t0 = std::time::Instant::now();
        let res = self.mysql_op_once(op, payload);
        let until = crate::state::sidecar_cooldown_until(
            res.is_err(),
            t0.elapsed().as_millis(),
            crate::state::now_ts(),
        );
        if until.is_some() {
            match &res {
                Err(e) => Self::trip_sidecar(e),
                Ok(_) => Self::trip_sidecar("slow response"),
            }
        } else {
            Self::clear_sidecar();
        }
        res
    }

    fn mysql_op_once(&self, op: &str, mut payload: serde_json::Value) -> Result<serde_json::Value, String> {
        let (url, db) = match self {
            Kv::Host => return Err("host backend has no mysql op".into()),
            Kv::Mysql { url, db } => (url.clone(), db),
        };
        payload["op"] = json!(op);
        payload["db"] = json!({
            "host": db.host,
            "port": db.port,
            "name": db.name,
            "user": db.user,
            "password": db.password,
        });
        let mut headers = HashMap::new();
        headers.insert("Content-Type".into(), "application/json".into());
        let req = host::http::HTTPRequest {
            method: "POST".into(),
            url: format!("{url}/kv"),
            headers,
            no_follow_redirects: false,
            body: payload.to_string().into_bytes(),
            // ponytail: 5s, not 15s — one hung sidecar call inside a walk chunk
            // (30s task budget) used to be a death sentence; local sidecar ops
            // are ms when healthy.
            timeout_ms: 10_000,
        };
        let resp = host::http::send(req).map_err(|e| e.to_string())?;
        let resp = resp.ok_or_else(|| "mysql sidecar: no response".to_string())?;
        if resp.status_code != 200 {
            return Err(format!("mysql sidecar HTTP {}", resp.status_code));
        }
        let v: serde_json::Value = serde_json::from_slice(&resp.body).map_err(|e| e.to_string())?;
        let result = v.get("result").cloned().unwrap_or_default();
        if let Some(err) = result.get("error").and_then(|e| e.as_str()) {
            return Err(err.to_string());
        }
        Ok(result)
    }

    pub fn get(&self, key: &str) -> Result<Option<Vec<u8>>, String> {
        let key = safe_mysql_key(key);
        let key = key.as_str();
        match self {
            Kv::Host => host::kvstore::get(key).map_err(|e| e.to_string()),
            Kv::Mysql { .. } => {
                // ponytail: NO host-KV fallback on the mysql backend — writes
                // during a sidecar cooldown landed in host KV while reads came
                // from mysql, forking verify state across two stores (the
                // frozen 15k-unverified-list incident: every shrunk list went
                // to host, mysql kept serving the stale one forever). One
                // store only: fail the op, the task retries after cooldown.
                // Chunk reads above 6 MB raw (~8 MB base64) so large artwork
                // entries never hit Navidrome's 10 MB HTTP response cap and
                // trip the MySQL sidecar circuit breaker.
                const CHUNK_BYTES: usize = 6_000_000;
                match self.mysql_op("get", json!({ "key": key, "maxBytes": CHUNK_BYTES })) {
                    Ok(r) => {
                        let v = r.get("value").cloned().unwrap_or_default();
                        if let Some(b64) = v.as_str() {
                            let mut buf = BASE64.decode(b64).map_err(|e| e.to_string())?;
                            let total = r.get("total").and_then(|t| t.as_u64()).unwrap_or(0) as usize;
                            while total > buf.len() {
                                let cr = self.mysql_op(
                                    "get_chunk",
                                    json!({ "key": key, "offset": buf.len(), "limit": CHUNK_BYTES }),
                                )?;
                                let Some(cb64) = cr.get("value").and_then(|v| v.as_str()) else {
                                    break;
                                };
                                let part = BASE64.decode(cb64).map_err(|e| e.to_string())?;
                                if part.is_empty() {
                                    break;
                                }
                                buf.extend_from_slice(&part);
                            }
                            Ok(Some(buf))
                        } else {
                            Ok(None)
                        }
                    }
                    Err(e) => {
                        if e != SIDE_COOLDOWN {
                            crate::wasm::log_warn(&format!("mysql get failed ({e})"));
                        }
                        Err(e)
                    }
                }
            }
        }
    }

    pub fn has(&self, key: &str) -> Result<bool, String> {
        let key = safe_mysql_key(key);
        let key = key.as_str();
        match self {
            Kv::Host => host::kvstore::has(key).map_err(|e| e.to_string()),
            Kv::Mysql { .. } => match self.mysql_op("has", json!({ "key": key })) {
                Ok(r) => Ok(r.get("exists").and_then(|e| e.as_bool()).unwrap_or(false)),
                Err(e) => {
                    if e != SIDE_COOLDOWN {
                        crate::wasm::log_warn(&format!("mysql has failed ({e})"));
                    }
                    Err(e)
                }
            },
        }
    }

    pub fn set(&self, key: &str, value: Vec<u8>) -> Result<(), String> {
        let key = safe_mysql_key(key);
        let key = key.as_str();
        match self {
            Kv::Host => host::kvstore::set(key, value).map_err(|e| e.to_string()),
            Kv::Mysql { .. } => {
                // ponytail: no host fallback — a cooldown-window write to host
                // while reads come from mysql forks state across two stores.
                self.mysql_op("set", json!({ "key": key, "value": BASE64.encode(&value), "ttlSeconds": 0 }))
                    .map(|_| ())
            }
        }
    }

    pub fn set_with_ttl(&self, key: &str, value: Vec<u8>, ttl_seconds: i64) -> Result<(), String> {
        let key = safe_mysql_key(key);
        let key = key.as_str();
        match self {
            Kv::Host => host::kvstore::set_with_ttl(key, value, ttl_seconds).map_err(|e| e.to_string()),
            Kv::Mysql { .. } => self
                .mysql_op(
                    "set",
                    json!({ "key": key, "value": BASE64.encode(&value), "ttlSeconds": ttl_seconds }),
                )
                .map(|_| ()),
        }
    }

    pub fn delete(&self, key: &str) -> Result<(), String> {
        let key = safe_mysql_key(key);
        let key = key.as_str();
        match self {
            Kv::Host => host::kvstore::delete(key).map_err(|e| e.to_string()),
            Kv::Mysql { .. } => self
                .mysql_op("delete", json!({ "key": key }))
                .map(|_| ()),
        }
    }

    pub fn list(&self, prefix: &str) -> Result<Vec<String>, String> {
        match self {
            Kv::Host => host::kvstore::list(prefix).map_err(|e| e.to_string()),
            Kv::Mysql { .. } => {
                match self.mysql_op("list", json!({ "prefix": prefix })) {
                    Ok(r) => Ok(r
                        .get("keys")
                        .and_then(|k| k.as_array())
                        .map(|a| {
                            a.iter()
                                .filter_map(|k| k.as_str().map(|s| s.to_string()))
                                .collect()
                        })
                        .unwrap_or_default()),
                    Err(e) => {
                        if e != SIDE_COOLDOWN {
                            crate::wasm::log_warn(&format!("mysql list failed ({e})"));
                        }
                        Err(e)
                    }
                }
            }
        }
    }

    pub fn get_many(&self, keys: Vec<String>) -> Result<HashMap<String, Vec<u8>>, String> {
        match self {
            Kv::Host => host::kvstore::get_many(keys).map_err(|e| e.to_string()),
            Kv::Mysql { .. } => {
                // ponytail: no host fallback (see get) — fail during cooldown,
                // the task retries; a stale host read corrupts group state.
                // Map original keys -> safe_mysql_key so >200B keys match set/get.
                // Chunk large key lists (e.g. 36k stats keys) so no single
                // HTTP call exceeds request/timeout limits.
                let mut safe_to_orig: HashMap<String, Vec<String>> = HashMap::new();
                let mut safe_keys = Vec::with_capacity(keys.len());
                for k in keys {
                    let sk = safe_mysql_key(&k);
                    let entry = safe_to_orig.entry(sk.clone()).or_default();
                    if entry.is_empty() {
                        safe_keys.push(sk);
                    }
                    entry.push(k);
                }
                let mut out = HashMap::new();
                for chunk in safe_keys.chunks(2000) {
                    let r = match self.mysql_op("get_many", json!({ "keys": chunk })) {
                        Ok(r) => r,
                        Err(e) => {
                            if e != SIDE_COOLDOWN {
                                crate::wasm::log_warn(&format!("mysql get_many failed ({e})"));
                            }
                            return Err(e);
                        }
                    };
                    if let Some(map) = r.get("values").and_then(|m| m.as_object()) {
                        for (sk, v) in map {
                            if let Some(b64) = v.as_str() {
                                if let Ok(bytes) = BASE64.decode(b64) {
                                    if let Some(origs) = safe_to_orig.get(sk) {
                                        for orig in origs {
                                            out.insert(orig.clone(), bytes.clone());
                                        }
                                    } else {
                                        out.insert(sk.clone(), bytes);
                                    }
                                }
                            }
                        }
                    }
                }
                Ok(out)
            }
        }
    }
}

/// Persist a run report: to the KVStore (durable, always) and to the storage
/// dir as a readable file (when available). Prunes old report entries beyond
/// the retention window. The latest report is always available under
/// `report:latest`.
pub fn write_report(report: &str, retention_days: i64) {
    let ts = crate::state::now_ts();
    let key = format!("report:{ts}");
    let _ = kv().set(&key, report.as_bytes().to_vec());
    let _ = kv().set("report:latest", report.as_bytes().to_vec());
    if let Some(dir) = storage_dir() {
        let _ = std::fs::write(dir.join(format!("report-{ts}.txt")), report);
    }
    if retention_days > 0 {
        prune_reports(retention_days);
    }
}

/// Persist the latest run status snapshot (JSON) under `status:latest` and, when
/// available, as a readable `status.json` in the plugin storage dir.
pub fn write_status(json: &str) {
    let _ = kv().set("status:latest", json.as_bytes().to_vec());
    if let Some(dir) = storage_dir() {
        let _ = std::fs::write(dir.join("status.json"), json);
    }
}

fn prune_reports(retention_days: i64) {
    let cutoff = crate::state::now_ts() - retention_days * 86_400;
    if let Ok(keys) = kv().list("report:") {
        for key in keys {
            let Some(ts) = key
                .strip_prefix("report:")
                .and_then(|s| s.parse::<i64>().ok())
            else {
                continue;
            };
            if ts < cutoff {
                let _ = kv().delete(&key);
            }
        }
    }
    if let Some(dir) = storage_dir() {
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for e in entries.flatten() {
                let name = e.file_name().to_string_lossy().to_string();
                if let Some(ts) = name
                    .strip_prefix("report-")
                    .and_then(|s| s.strip_suffix(".txt"))
                    .and_then(|s| s.parse::<i64>().ok())
                {
                    if ts < cutoff {
                        let _ = std::fs::remove_file(e.path());
                    }
                }
            }
        }
    }
}

const LOG_ROTATE_BYTES: u64 = 25 * 1024 * 1024;
static LOG_WRITE_COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Append a log line to the storage-dir log file (best-effort). The caller also
/// emits the line to the Navidrome server log via extism. Rotates to `.log.1`
/// when the log exceeds 25 MB (checked periodically to avoid per-line stat calls).
pub fn append_log(level: &str, msg: &str) {
    if let Some(dir) = storage_dir() {
        use std::io::Write;
        let path = dir.join("nd-organizer.log");
        let count = LOG_WRITE_COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if count.is_multiple_of(1000) {
            if let Ok(meta) = std::fs::metadata(&path) {
                if meta.len() >= LOG_ROTATE_BYTES {
                    let _ = std::fs::rename(&path, dir.join("nd-organizer.log.1"));
                }
            }
        }
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        {
            let _ = writeln!(f, "[{}] [{}] {}", crate::state::now_ts(), level, msg);
        }
    }
}

/// Store a backup snapshot (original nfo/tag content) in the KVStore.
pub fn save_backup(key: &str, bytes: Vec<u8>) -> Result<(), String> {
    kv().set(key, bytes)
}

// ------------------------------------------------------------- host -> mysql migration

const MIGRATED_MARKER: &str = "db.migrated";
const MIGRATE_CURSOR: &str = "dbmigrate.cursor";

/// Result of one migration chunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MigrateStatus {
    /// Backend is not mysql - nothing to do.
    NoMysql,
    /// Already migrated, or there was no local data to copy.
    Done,
    /// Copied `usize` keys this chunk; more remain (call again).
    Copied(usize),
}

/// True when the plugin is on the mysql backend and the local data has not
/// been copied over yet (no `db.migrated` marker in the target database).
pub fn mysql_migration_needed(cfg: &crate::config::Config) -> bool {
    let Some(kv) = mysql_backend(cfg) else {
        return false;
    };
    match kv.mysql_op("has", json!({ "key": MIGRATED_MARKER })) {
        Ok(r) => !r.get("exists").and_then(|e| e.as_bool()).unwrap_or(false),
        Err(_) => false, // sidecar unreachable - don't loop forever
    }
}

/// Copy one chunk of the local (host SQLite) KVStore into the mysql backend.
/// Resumable: the last copied key is stored as a cursor in mysql, and a
/// `db.migrated` marker is written when every key has been copied. The host
/// data is never deleted, so switching back to 'host' keeps the original.
/// Safe to call repeatedly (each pass copies `chunk` keys).
pub fn migrate_mysql_chunk(cfg: &crate::config::Config, chunk: usize) -> Result<MigrateStatus, String> {
    let Some(kv) = mysql_backend(cfg) else {
        return Ok(MigrateStatus::NoMysql);
    };
    // Already migrated?
    let done = kv
        .mysql_op("has", json!({ "key": MIGRATED_MARKER }))
        .map(|r| r.get("exists").and_then(|e| e.as_bool()).unwrap_or(false))
        .unwrap_or(false);
    if done {
        crate::wasm::log_info("db migration: already completed, skipping");
        return Ok(MigrateStatus::Done);
    }
    // Everything currently in the local store.
    let keys = host::kvstore::list("").map_err(|e| e.to_string())?;
    if keys.is_empty() {
        crate::wasm::log_info("db migration: no local keys found, marking complete");
        let _ = kv.mysql_op(
            "set",
            json!({ "key": MIGRATED_MARKER, "value": BASE64.encode(b"1"), "ttlSeconds": 0 }),
        );
        return Ok(MigrateStatus::Done);
    }
    let mut sorted = keys;
    sorted.sort();
    // Where we left off (if the previous chunk was interrupted mid-way).
    let cursor: Option<String> = kv
        .mysql_op("get", json!({ "key": MIGRATE_CURSOR }))
        .ok()
        .and_then(|r| r.get("value").and_then(|v| v.as_str()).map(|s| s.to_string()))
        .and_then(|b64| BASE64.decode(b64).ok())
        .and_then(|b| String::from_utf8(b).ok())
        .filter(|s| !s.is_empty());
    let start = cursor
        .as_ref()
        .map(|c| sorted.partition_point(|k| k <= c))
        .unwrap_or(0);
    if start > 0 {
        crate::wasm::log_info(&format!(
            "db migration: resuming from key {}/{}, {} total keys remaining",
            start, sorted.len(), sorted.len() - start
        ));
    } else {
        crate::wasm::log_info(&format!(
            "db migration: starting with {} local keys to copy (chunk size {})",
            sorted.len(), chunk
        ));
    }

    let mut copied = 0usize;
    for k in sorted.iter().skip(start).take(chunk) {
        if let Ok(Some(v)) = host::kvstore::get(k) {
            let _ = kv.mysql_op(
                "set",
                json!({ "key": k, "value": BASE64.encode(v), "ttlSeconds": 0 }),
            );
            copied += 1;
        }
    }
    let next = start + copied;
    if next >= sorted.len() {
        let _ = kv.mysql_op(
            "set",
            json!({ "key": MIGRATED_MARKER, "value": BASE64.encode(b"1"), "ttlSeconds": 0 }),
        );
        let _ = kv.mysql_op("delete", json!({ "key": MIGRATE_CURSOR }));
        crate::wasm::log_info(&format!(
            "db: migrated {} keys from the local store to MySQL",
            sorted.len()
        ));
        Ok(MigrateStatus::Done)
    } else {
        let next_key = &sorted[next];
        let _ = kv.mysql_op(
            "set",
            json!({ "key": MIGRATE_CURSOR, "value": BASE64.encode(next_key.as_bytes()), "ttlSeconds": 0 }),
        );
        crate::wasm::log_info(&format!(
            "db: migrated {} keys to MySQL ({} remaining)",
            copied,
            sorted.len() - next
        ));
        Ok(MigrateStatus::Copied(copied))
    }
}
