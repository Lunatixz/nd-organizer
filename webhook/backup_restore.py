import base64
import hashlib
import io
import json
import logging
import os
import sqlite3
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
import zipfile
from datetime import datetime, timezone

log = logging.getLogger("webhook")

_srv = None
def bind(srv_mod):
    global _srv
    _srv = srv_mod
    for k in ("plugin_config", "_mysql_cfg", "kv_op", "kv_get_int", "kv_get_json",
              "_navidrome_container", "db_query", "radio_db_connect", "entries",
              "MAX_ENTRIES", "_KV_CACHE", "_PLUGIN_CFG", "DB_PATH", "RADIO_DB_PATH"):
        if hasattr(srv_mod, k):
            globals()[k] = getattr(srv_mod, k)

# ---------------------------------------------------------------- backups & restore
#
# Project state (scan progress, task log, rollback records, analysis flags...)
# and every mysql KV row live in the sidecar's kvstore table; the plugin can't
# stream them (30s task budget), so the webhook drives backup/restore: config
# JSON from navidrome.db + NDJSON rows from the sidecar's /export, zipped to
# the user's backupPath. Restore posts back through /kv op=import.

BACKUP_VERSION = 1
_BACKUP_LOCK = threading.Lock()
_BACKUP_STATE = {"running": False, "last_check": 0.0}
_RESTORE_STATE = {"running": False, "done": "", "warned": ""}


def valid_restore_path(p):
    """UI trigger sanity: absolute path to a .zip, no traversal. run_restore
    still validates the zip is actually an nd-organizer backup."""
    return (isinstance(p, str) and p.startswith("/") and p.endswith(".zip")
            and ".." not in p and "\x00" not in p)


def _config_json():
    """(config.json text, key count) - the plugin config exactly as stored in
    navidrome.db. Refuses to back up an unreadable/empty config rather than
    silently writing a config.json a restore would wipe keys with."""
    rows = db_query("SELECT config FROM plugin WHERE id='nd-organizer'", ttl=300)
    text = rows[0].get("config") if rows and rows[0].get("config") else None
    if not text:
        raise RuntimeError("plugin config unreadable - not backing up")
    try:
        obj = json.loads(text)
        if isinstance(obj, str):
            obj = json.loads(obj)
        if not isinstance(obj, dict) or not obj:
            raise ValueError("config is not a non-empty object")
        return json.dumps(obj, indent=1, ensure_ascii=False, sort_keys=True), len(obj)
    except Exception as e:
        raise RuntimeError("plugin config unreadable (%s) - not backing up" % e)


def run_backup():
    """Write backupPath/nd-organizer-backup-<ts>.zip = manifest.json +
    config.json + kv.jsonl (every mysql row, streamed). Atomic: writes .part
    then renames, so a failed backup never leaves a half zip behind."""
    cfg = plugin_config() or {}
    url_base, db = _mysql_cfg(cfg)
    if not url_base:
        raise RuntimeError("persistenceBackend is not mysql - nothing to back up")
    path = str(cfg.get("backupPath") or "").strip()
    if not path:
        raise RuntimeError("backupPath is not set")
    os.makedirs(path, exist_ok=True)
    final = os.path.join(path, "nd-organizer-backup-%s.zip" % time.strftime("%Y%m%d-%H%M%S"))
    part = final + ".part"
    t0 = time.time()
    rows = 0
    try:
        cfg_text, cfg_keys = _config_json()
        with zipfile.ZipFile(part, "w", zipfile.ZIP_DEFLATED, compresslevel=1, allowZip64=True) as zf:
            zf.writestr("manifest.json", json.dumps({
                "version": BACKUP_VERSION,
                "service": "nd-organizer-backup",
                "created": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
                "config_keys": cfg_keys,
            }, indent=1))
            zf.writestr("config.json", cfg_text)
            req = urllib.request.Request(
                url_base + "/export",
                data=json.dumps({"op": "export", "db": db}).encode(),
                headers={"Content-Type": "application/json"})
            with urllib.request.urlopen(req, timeout=1800) as r:
                # kv.jsonl streams past the 4GB ZIP32 entry limit (364k rows
                # of b64 JSON), and an open-for-write entry can't grow into
                # zip64 on its own - force it upfront.
                with zf.open("kv.jsonl", "w", force_zip64=True) as out:
                    while True:
                        chunk = r.read(1 << 20)
                        if not chunk:
                            break
                        out.write(chunk)
                        rows += chunk.count(b"\n")
        os.replace(part, final)
    except Exception:
        try:
            os.remove(part)
        except OSError:
            pass
        raise
    size = os.path.getsize(final)
    now_s = str(int(time.time()))
    kv_op("set", key="backup.last_ts",
          value=base64.b64encode(now_s.encode()).decode())
    kv_op("set", key="backup.last_file",
          value=base64.b64encode(final.encode()).decode())
    info = {"file": final, "bytes": size, "kv_rows": rows, "config_keys": cfg_keys,
            "seconds": round(time.time() - t0, 1)}
    log.info("backup wrote %s (%d bytes, %d kv rows, %ss)",
             final, size, rows, info["seconds"])
    return info


def maybe_backup():
    """Cheap cadence check on every plugin status POST (dict lookups only,
    KV read at most once an hour); the backup itself runs in a daemon thread
    so the dashboard and status ingestion never block."""
    cfg = plugin_config() or {}
    if cfg.get("backupEnabled") not in (True, "true", "1", "on"):
        return
    try:
        days = int(cfg.get("backupEveryDays") or 0)
    except (TypeError, ValueError):
        days = 0
    if days <= 0 or not str(cfg.get("backupPath") or "").strip():
        return
    now = time.time()
    with _BACKUP_LOCK:
        if (_BACKUP_STATE["running"] or _RESTORE_STATE["running"]
                or now - _BACKUP_STATE["last_check"] < 3600):
            return
        _BACKUP_STATE["last_check"] = now
    last = kv_get_int("backup.last_ts") or 0
    if now - last < days * 86400:
        return
    with _BACKUP_LOCK:
        if _BACKUP_STATE["running"] or _RESTORE_STATE["running"]:
            return
        _BACKUP_STATE["running"] = True

    def _run():
        try:
            run_backup()
        except Exception as e:
            log.error("automatic backup failed: %s", e)
        finally:
            with _BACKUP_LOCK:
                _BACKUP_STATE["running"] = False

    threading.Thread(target=_run, daemon=True).start()


def _finish_restore_request(path, info, error):
    """Clear the restoreFromZip trigger (so it can't re-fire) and leave a
    visible trail: KV result + a dashboard Activity entry + a log line."""
    try:
        conn = radio_db_connect()
        try:
            cur = conn.cursor()
            # json.dumps("") -> '""': json() needs valid JSON text, a raw
            # empty string raises "malformed JSON"
            cur.execute(
                "UPDATE plugin SET config = json_set(json(config),"
                " '$.restoreFromZip', json(?)) WHERE id = 'nd-organizer'",
                (json.dumps(""),))
            conn.commit()
        finally:
            conn.close()
    except Exception as e:
        log.error("could not clear restoreFromZip: %s", e)
    result = {"path": path, "ts": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
              "ok": error is None}
    if info:
        result.update(info)
    if error:
        result["error"] = error
    kv_op("set", key="restore.last_result",
          value=base64.b64encode(json.dumps(result).encode()).decode())
    ts = datetime.now().strftime("%Y-%m-%d %H:%M:%S")
    entries.append((ts, "/restore", json.dumps(result)))
    if len(entries) > MAX_ENTRIES:
        del entries[: len(entries) - MAX_ENTRIES]
    log.info("ui restore %s: %s", "ok" if error is None else "failed",
             json.dumps(result)[:400])


def maybe_restore():
    """UI-triggered restore: the Navidrome plugin settings page has no
    buttons, so the restoreFromZip config field IS the trigger - the user
    disables the plugin, sets the path, saves; sidecar heartbeats keep
    hitting this check (~60s) even while the plugin is off. Runs only while
    the plugin is disabled (live writes would race the KV replace), clears
    the field after every attempt, and records the result for the dashboard."""
    with _BACKUP_LOCK:
        if _RESTORE_STATE["running"] or _BACKUP_STATE["running"]:
            return
    # fresh-ish read: the user just saved this field, a 300s cache would feel
    # like nothing happened
    rows = db_query("SELECT config FROM plugin WHERE id='nd-organizer'", ttl=15)
    path = ""
    try:
        cfg = json.loads(rows[0]["config"]) if rows and rows[0].get("config") else {}
        if isinstance(cfg, str):
            cfg = json.loads(cfg)
        path = str(cfg.get("restoreFromZip") or "").strip()
    except Exception:
        return
    if not path:
        _RESTORE_STATE["warned"] = ""
        return
    if not valid_restore_path(path):
        _finish_restore_request(path, None,
                                "not a backup zip path (need an absolute path ending in .zip)")
        return
    if path == _RESTORE_STATE.get("done"):
        return
    en = db_query("SELECT enabled FROM plugin WHERE id='nd-organizer'", ttl=15)
    if en and en[0].get("enabled"):
        with _BACKUP_LOCK:
            first = _RESTORE_STATE["warned"] != path
            _RESTORE_STATE["warned"] = path
        if first:
            log.warning("restore requested for %s but the plugin is enabled - "
                        "disable it first; waiting", path)
        return
    with _BACKUP_LOCK:
        if _RESTORE_STATE["running"] or _BACKUP_STATE["running"]:
            return
        _RESTORE_STATE["running"] = True
        _RESTORE_STATE["done"] = path

    def _run():
        try:
            info = run_restore(path)
            _finish_restore_request(path, info, None)
        except Exception as e:
            log.exception("ui restore failed: %s", path)
            _finish_restore_request(path, None, str(e))
        finally:
            with _BACKUP_LOCK:
                _RESTORE_STATE["running"] = False

    threading.Thread(target=_run, daemon=True).start()


def _config_restore_plan(current_text, backup_cfg, chunk=60):
    """[(sql, params), ...] applying every backup key on top of the live config
    with json_set + json(): typed JSON values (json.dumps(False) -> 'false',
    never the string '"false"' that failed Navidrome's schema) and never a
    wholesale config write - AGENTS forbids clobbering the column. Keys added
    since the backup are kept; keys with unsafe names are skipped. Empty
    current config -> the backup config is written outright. Chunked because
    sqlite caps function args at SQLITE_MAX_FUNCTION_ARG=127 and json_set
    needs 1 + 2*n (156 keys = 313 args)."""
    keys = [str(k) for k in backup_cfg
            if str(k).replace("_", "").isalnum() and not str(k)[0].isdigit()]
    if not keys:
        return []
    # WHERE matters: the plugin table holds other plugins too, and json_set on
    # a non-JSON config column fails (or would clobber it without the filter).
    if not current_text or not str(current_text).strip():
        return [("UPDATE plugin SET config = ? WHERE id = 'nd-organizer'",
                 [json.dumps(backup_cfg)])]
    stmts = []
    for i in range(0, len(keys), chunk):
        part = keys[i:i + chunk]
        # json(config) instead of config: Navidrome can transiently store the
        # column as a JSON *string*; json() normalizes either form.
        stmts.append((
            "UPDATE plugin SET config = json_set(json(config), %s)"
            " WHERE id = 'nd-organizer'" % ", ".join(
                "'$.%s', json(?)" % k for k in part),
            [json.dumps(backup_cfg[k]) for k in part]))
    return stmts


def _iter_kv_lines(fh):
    """Yield {k, v, t} dicts from a kv.jsonl stream (backup format)."""
    buf = b""
    while True:
        chunk = fh.read(1 << 20)
        if not chunk:
            break
        buf += chunk
        parts = buf.split(b"\n")
        buf = parts.pop()
        for ln in parts:
            if ln.strip():
                yield json.loads(ln)
    if buf.strip():
        yield json.loads(buf)


def run_restore(path):
    """Restore config (typed json_set patches) + replace every mysql KV row
    from a backup zip. Disable the plugin first: kvstore is replaced
    wholesale and live plugin writes would race the import."""
    if not os.path.isfile(path):
        raise RuntimeError("backup zip not found: %s" % path)
    t0 = time.time()
    with zipfile.ZipFile(path, "r") as zf:
        names = set(zf.namelist())
        for needed in ("manifest.json", "config.json", "kv.jsonl"):
            if needed not in names:
                raise RuntimeError("not an nd-organizer backup (missing %s)" % needed)
        manifest = json.loads(zf.read("manifest.json"))
        if manifest.get("version") != BACKUP_VERSION:
            raise RuntimeError("unsupported backup version %r" % manifest.get("version"))
        try:
            backup_cfg = json.loads(zf.read("config.json").decode("utf-8", "replace"))
            if isinstance(backup_cfg, str):
                backup_cfg = json.loads(backup_cfg)
        except Exception as e:
            raise RuntimeError("config.json unreadable: %s" % e)
        if not isinstance(backup_cfg, dict) or not backup_cfg:
            raise RuntimeError("config.json is not a non-empty object")
        # --- config: typed json_set patches on the live column
        conn = radio_db_connect()
        try:
            cur = conn.cursor()
            # Navidrome can be mid-save on the config row (it briefly stores
            # config as a JSON string) -> json_set sees a non-object and raises
            # "malformed JSON". Settle-and-retry; the plugin is disabled during
            # restore, so after the window it stays quiet.
            stmts, current = [], None
            for attempt in range(3):
                cur.execute("SELECT config FROM plugin WHERE id='nd-organizer'")
                row = cur.fetchone()
                current = row["config"] if row else None
                stmts = _config_restore_plan(current, backup_cfg)
                try:
                    for sql, params in stmts:
                        cur.execute(sql, params)
                    if stmts:
                        conn.commit()
                    break
                except sqlite3.OperationalError as e:
                    if attempt == 2 or "malformed JSON" not in str(e):
                        raise
                    conn.rollback()
                    time.sleep(2)
        finally:
            conn.close()
        # --- KV: stream kv.jsonl back through the sidecar in ~6MB batches
        url_base, db = _mysql_cfg(plugin_config() or {})
        if not url_base:
            raise RuntimeError("persistenceBackend is not mysql")
        state = {"n": 0, "replace": True}

        def flush(rows_):
            body = json.dumps({"op": "import", "db": db, "rows": rows_,
                               "replace": state["replace"]}).encode()
            req = urllib.request.Request(url_base + "/kv", data=body,
                                         headers={"Content-Type": "application/json"})
            with urllib.request.urlopen(req, timeout=120) as r:
                res = json.load(r)
            res = res.get("result", res) if isinstance(res, dict) else res
            if isinstance(res, dict) and res.get("error"):
                raise RuntimeError("kv import: %s" % res["error"])
            state["replace"] = False
            state["n"] += len(rows_)

        batch, batch_bytes = [], 0
        with zf.open("kv.jsonl") as fh:
            for row in _iter_kv_lines(fh):
                batch.append({"k": row["k"], "v": row["v"],
                              "t": int(row.get("t") or 0)})
                batch_bytes += len(row.get("v") or "")
                if batch_bytes >= 6 * 1024 * 1024:
                    flush(batch)
                    batch, batch_bytes = [], 0
            if batch:
                flush(batch)
    info = {"config_keys": len(backup_cfg), "kv_rows": state["n"], "path": path,
            "seconds": round(time.time() - t0, 1),
            "backup_created": manifest.get("created")}
    log.info("restore %s -> %d config keys, %d kv rows (%ss)",
             path, len(backup_cfg), state["n"], info["seconds"])
    return info


__all__ = ['BACKUP_VERSION', '_BACKUP_LOCK', '_BACKUP_STATE', '_RESTORE_STATE', 'valid_restore_path', '_config_json', 'run_backup', 'maybe_backup', '_finish_restore_request', 'maybe_restore', '_config_restore_plan', '_iter_kv_lines', 'run_restore']
