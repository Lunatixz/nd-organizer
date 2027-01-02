# nd-organizer log webhook + dashboard.
#
# The Navidrome plugin cannot host a web page, so this small HTTP server is the
# receiver: the plugin POSTs its reports/status here and this server renders a
# clean, auto-refreshing dashboard. The integrations health panel is driven
# entirely by the plugin's status JSON (which contains the plugin's own checks
# of AcoustID/Lidarr/AudioMuse/MusicBrainz/Last.fm) - this server stores no
# API keys or URLs.
#
# Run standalone:
#   python server.py [port] [logfile]
# Or as a Docker service (see Dockerfile / docker-compose.yml).

import base64
import http.server
import hashlib
import hmac
import io
import json
import logging
import os
import socket
import sqlite3
import sys
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
import zipfile
from datetime import datetime, timezone

logging.basicConfig(
    level=logging.INFO,
    format="%(asctime)s %(levelname)s [webhook] %(message)s",
    datefmt="%Y-%m-%d %H:%M:%S",
)
log = logging.getLogger("webhook")

PORT = int(sys.argv[1]) if len(sys.argv) > 1 and sys.argv[1].isdigit() else 8099
LOGFILE = sys.argv[2] if len(sys.argv) > 2 else "webhook.log"
STARTED = time.time()

# Cap how many status events we keep in memory (oldest dropped). Older events
# stay in webhook.log; the dashboard shows the most recent MAX_ENTRIES.
MAX_ENTRIES = 2000
MAX_BODY_BYTES = 16 * 1024 * 1024
WEBHOOK_TOKEN = os.environ.get("WEBHOOK_TOKEN", "").strip()
PLAYLIST_DIR = os.environ.get("PLAYLIST_DIR", "/data/playlists")
RADIO_DB_PATH = os.environ.get("NAVIDROME_DB", "/data/navidrome.db")
RADIO_BROWSER_API = os.environ.get("RADIO_BROWSER_API", "https://de1.api.radio-browser.info/json")
# Content-addressed cover art lives under Navidrome's data dir (same mount).
ARTWORK_ROOT = os.environ.get("ARTWORK_ROOT", "/data/nd/artwork")

entries = []  # list of (ts, path, body)
services = {}  # sidecar name -> last heartbeat unix ts
last_any_request = time.time()  # webhook's own liveness

# Known sidecars and their HTTP ports, so the dashboard can pull each one's
# /logs by container name (they must share a Docker network with this webhook).
SIDECAR_LOG_PORTS = {
    "nd-organizer-acoustid": 8097,
    "nd-organizer-mysql": 8098,
    "nd-organizer-essentia": 8101,
    "nd-organizer-proxy": 4534,
    "nd-organizer-webhook": 0,  # port 0 = read own log file directly
}
_sidecar_logs = {}  # name -> (fetched_ts, text|None); refreshed every 30s
_sidecar_status = {}  # name -> (fetched_ts, dict|None)


# Per-render budget: the dashboard does synchronous sidecar probes, so we cap
# how long a single page render waits on them. Once the deadline passes, fetch
# helpers return cached/None so the page renders fast even with unreachable
# sidecars (they show as unavailable; the 5s auto-refresh catches them later).
_render_deadline = 0.0


def _within_budget():
    return _render_deadline == 0.0 or time.time() < _render_deadline


def _fetch_json(name, port, path, cache, ttl=30, timeout=3.0):
    now = time.time()
    # Use name+path as cache key so /health and /list don't collide.
    key = "%s%s" % (name, path)
    c = cache.get(key)
    if c and now - c[0] < ttl:
        return c[1]
    if not _within_budget():
        return c[1] if c else None
    try:
        req = urllib.request.Request(
            "http://%s:%d%s" % (name, port, path),
            headers={"Accept": "application/json"},
        )
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            val = json.loads(resp.read().decode("utf-8", "replace"))
        if c and c[1] is None:
            log.info("%s%s reachable again", name, path)
        cache[key] = (time.time(), val)
        return val
    except Exception as e:
        # Warn only on the transition into failure (first probe or recovery ->
        # down) so an unreachable sidecar doesn't spam a warning every ttl.
        if not c or c[1] is not None:
            log.warning("%s%s unreachable: %s", name, path, e)
        cache[key] = (time.time(), None)
        return None


def _fetch_logs(name, port, timeout=1.0):
    now = time.time()
    c = _sidecar_logs.get(name)
    if c and now - c[0] < 30:
        return c[1]
    if not _within_budget():
        return c[1] if c else None
    # port 0 = read own log file directly (webhook can't HTTP-request itself)
    if port == 0:
        try:
            with open(LOGFILE, "r", encoding="utf-8", errors="replace") as f:
                lines = f.readlines()
            text = "".join(lines[-200:]).rstrip("\n")
            _sidecar_logs[name] = (time.time(), text)
            return text
        except Exception:
            _sidecar_logs[name] = (time.time(), None)
            return None
    try:
        req = urllib.request.Request(
            "http://%s:%d/logs" % (name, port),
            headers={"Accept": "text/plain"},
        )
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            text = resp.read().decode("utf-8", "replace").rstrip("\n")
        if c and c[1] is None:
            log.info("%s logs reachable again", name)
        _sidecar_logs[name] = (time.time(), text)
        return text
    except Exception as e:
        if not c or c[1] is not None:
            log.warning("%s logs unreachable: %s", name, e)
        _sidecar_logs[name] = (time.time(), None)
        return None


def _fmt_ts(ts):
    if not ts:
        return "never"
    try:
        return datetime.fromtimestamp(int(ts), tz=timezone.utc).strftime("%H:%M:%S")
    except Exception:
        return "?"


def _fhist_html(st):
    """Render a sidecar's recent filtered-track history as a list."""
    items = st.get("filtered") or []
    if not items:
        return "<div class='note'>Nothing filtered yet.</div>"
    rows = ""
    for it in items:
        if not isinstance(it, dict):
            continue
        reason = it.get("reason", "")
        chip = "<span class='chip k'>%s</span>" % esc(reason) if reason in ("keyword", "excluded") else ""
        rows += ("<div class='fh'><span class='ts'>%s</span><b>%s</b> "
                 "<span class='dim'>%s</span>%s</div>") % (
            _fmt_ts(it.get("ts")), esc(it.get("song", "") or it.get("id", "?")),
            esc(it.get("artist", "")), chip)
    return rows


def _sidecar_card(name, status, logs):
    """One rich card per sidecar. Unreachable sidecars show as 'OFFLINE' instead
    of being hidden, so the user sees all services at a glance."""
    short = name.replace("nd-organizer-", "")
    port = SIDECAR_LOG_PORTS.get(name, 0)
    if port == 0:
        url = "%s:%d" % (name, PORT)
    else:
        url = "http://%s:%d" % (name, port)
    state, state_cls = "OK", "ok"
    if status is None and logs is None:
        state, state_cls = "OFFLINE", "bad"
    elif status:
        if status.get("inUse"):
            state, state_cls = "IN USE", "run"
        elif status.get("service") != name:
            state, state_cls = "unknown", "dim"
    stats = ""
    if status:
        s = status.get("stats") or {}
        if "stats" in status:  # acoustid
            stats = ("<div class='sc-stats'><span>lookups <b>%s</b></span>"
                     "<span>matches <b>%s</b></span><span>errors <b>%s</b></span>"
                     "<span>last match <b>%s</b></span><span>uptime <b>%s</b></span></div>") % (
                s.get("lookups", 0), s.get("matches", 0), s.get("errors", 0),
                _fmt_ts(s.get("lastMatch")), _uptime(status.get("uptime")))
        elif "requests" in status:  # proxy
            hm_mode = status.get("holidayMixMode", "off")
            hm_label = "active" if status.get("holidayMixActive") else hm_mode
            stats = ("<div class='sc-stats'><span>requests <b>%s</b></span>"
                     "<span>last <b>%s</b></span><span>skip-heavy <b>%s</b></span>"
                     "<span>weights <b>%s</b></span><span>keywords <b>%s</b></span>"
                     "<span>kw filter <b>%s</b></span><span>limit <b>%s</b></span>"
                     "<span>holiday mix <b>%s</b></span><span>holiday pool <b>%s</b></span>"
                     "<span>injected <b>%s</b></span></div>") % (
                status.get("requests", 0), _fmt_ts(status.get("lastRequest")),
                status.get("excluded", 0), status.get("weights", 0),
                len(status.get("keywords") or []),
                "on" if status.get("keywordFilter") else "off",
                esc(status.get("skipMode", "none")),
                esc(hm_label),
                status.get("holidayPoolSize", 0),
                status.get("holidayInjected", 0))
            recent_hol = status.get("holidayRecent") or []
            if recent_hol:
                items = ", ".join(esc(r.get("title") or "?") for r in recent_hol[-4:])
                stats += "<div class='note'>Recent holiday mix: %s</div>" % items
        elif "analyses" in status:  # essentia
            st = status.get("stats") or {}
            stats = ("<div class='sc-stats'><span>analyses <b>%s</b></span>"
                     "<span>fingerprints <b>%s</b></span><span>errors <b>%s</b></span>"
                     "<span>cache <b>%s</b></span><span>uptime <b>%s</b></span></div>") % (
                status.get("analyses", st.get("analyses", 0)),
                status.get("fingerprints", st.get("fingerprints", 0)),
                status.get("errors", st.get("errors", 0)),
                status.get("cache", status.get("cacheSize", 0)),
                _uptime(status.get("uptime")))
        elif "ops" in status:  # mysql
            db = status.get("db")
            if db:
                stats = ("<div class='sc-stats'><span>ops <b>%s</b></span>"
                         "<span>last op <b>%s</b></span><span>rows <b>%s</b></span>"
                         "<span>size <b>%s</b></span><span>last update <b>%s</b></span></div>") % (
                    status.get("ops", 0), esc(status.get("lastOp", "")),
                    db.get("rows", "?"), _fmt_bytes(db.get("bytes", 0)),
                    esc(db.get("lastUpdate") or "never"))
            else:
                stats = ("<div class='sc-stats'><span>ops <b>%s</b></span>"
                         "<span>last op <b>%s</b></span>"
                         "<span class='dim'>db not used yet</span></div>") % (
                    status.get("ops", 0), esc(status.get("lastOp", "")))
    extra = ""
    if status and "filtered" in status:
        extra = ("<details><summary>recently filtered (%d)</summary><div class='fhist'>%s</div></details>"
                 % (len(status.get("filtered") or []), _fhist_html(status)))
    logs_html = ""
    if logs:
        lines = logs.splitlines()
        logs_html = ("<details><summary>logs <span class='dim'>%d lines</span></summary><pre>%s</pre></details>"
                     % (len(lines), esc(logs)))
    ver = ""
    if status and status.get("version"):
        ver = " <span class='dim'>v%s</span>" % esc(status["version"])
    return ("<div class='sc'><div class='sc-top'><b>%s</b> <span class='dim'>%s</span>%s"
            "<span class='tag %s'>%s</span></div>%s%s%s</div>") % (
        esc(name), esc(url), ver, state_cls, state, stats, extra, logs_html)


def _uptime(secs):
    try:
        secs = int(secs or 0)
    except (TypeError, ValueError):
        return "?"
    return "%dh %dm" % (secs // 3600, (secs % 3600) // 60)


def _fmt_bytes(n):
    try:
        n = int(n or 0)
    except (TypeError, ValueError):
        return "?"
    for unit in ("B", "KB", "MB", "GB"):
        if n < 1024 or unit == "GB":
            return "%d %s" % (n, unit)
        n //= 1024
    return "?"


def audiomuse_card():
    """AudioMuse-AI lives on its own compose stack (Flask, JWT-gated). Only
    /api/health answers without a token, so the card shows service meta +
    live reachability instead of request counters."""
    host, port, path = "audiomuse-ai-flask-app", 8000, "/api/health"
    h = _fetch_json(host, port, path, _sidecar_status)
    up = isinstance(h, dict) and str(h.get("status", "")).lower() == "ok"
    state, cls = ("OK", "ok") if up else ("OFFLINE", "bad")
    return ("<div class='sc'><div class='sc-top'><b>AudioMuse-AI</b> "
            "<span class='dim'>http://%s:%d</span>"
            "<span class='tag %s'>%s</span></div>"
            "<div class='sc-stats'><span>status <b>%s</b></span>"
            "<span>role <b>acoustic analysis</b></span>"
            "<span>api <b>JWT &middot; /apidocs/</b></span>"
            "<span>auth <b>token</b></span></div>"
            "<div class='dim'>genre/fingerprint/metadata enrichment &middot; notified after runs</div>"
            "</div>") % (host, port, cls, state,
                         esc(str((h or {}).get("status", "unknown"))))


def sidecar_logs_html():
    """Fetch each sidecar's /health + /logs (cached 30s) and render rich cards
    so this dashboard is the single UI for the whole project. Unreachable
    sidecars show as OFFLINE. MySQL card is hidden when persistenceBackend != mysql."""
    # Check if MySQL is actually in use from plugin config first, then latest status
    mysql_in_use = str((plugin_config() or {}).get("persistenceBackend", "")).lower() == "mysql"
    if not mysql_in_use:
        for _, _, body in reversed(entries):
            try:
                j = json.loads(body)
                if isinstance(j, dict) and j.get("persistenceBackend") == "mysql":
                    mysql_in_use = True
                    break
            except Exception:
                continue
    out = []
    for name, port in sorted(SIDECAR_LOG_PORTS.items()):
        # Hide MySQL card entirely when not configured
        if name == "nd-organizer-mysql" and not mysql_in_use:
            continue
        # Webhook: use own health data, not an HTTP fetch
        if name == "nd-organizer-webhook":
            ver = ""
            try:
                ver = open(os.path.join(os.path.dirname(__file__), "VERSION")).read().strip()
            except Exception:
                pass
            status = {"service": "nd-organizer-webhook", "version": ver,
                      "uptime": int(time.time() - STARTED), "events": len(entries)}
            card = _sidecar_card(name, status, _fetch_logs(name, port))
        else:
            st = _fetch_json(name, port, "/status", _sidecar_status)
            if st is None:
                st = _fetch_json(name, port, "/health", _sidecar_status)
            card = _sidecar_card(name, st, _fetch_logs(name, port))
        if card:
            out.append(card)
    out.append(audiomuse_card())
    if not out:
        return "<div class='note'>No sidecar is running.</div>"
    return "".join(out)


def sidecar_strip_html():
    """Always-visible live sidecar action strip showing status, role, and live
    counters for AcoustID, Essentia, Proxy, MySQL, and AudioMuse-AI."""
    now = time.time()
    specs = [
        ("nd-organizer-acoustid", 8097, "acoustid", "AcoustID", "Fingerprints & ReplayGain"),
        ("nd-organizer-essentia", 8101, "essentia", "Essentia", "ML Moods & Acoustic Tags"),
        ("nd-organizer-proxy", 4534, "proxy", "Proxy", "Filter & Weight Reorder"),
        ("nd-organizer-mysql", 8098, "mysql", "MySQL", "Durable KV & History DB"),
        ("audiomuse-ai-flask-app", 8000, "audiomuse", "AudioMuse-AI", "Sonic Similarity & Mixes"),
    ]
    cards = []
    for cname, port, short, label, role in specs:
        if short == "audiomuse":
            h = _fetch_json(cname, port, "/api/health", _sidecar_status)
            up = isinstance(h, dict) and str(h.get("status", "")).lower() == "ok"
            state, cls = ("READY", "ok") if up else ("OFFLINE", "bad")
            metrics = [
                ("Status", str((h or {}).get("status", "down"))),
                ("API", "JWT"),
            ]
        else:
            st = _fetch_json(cname, port, "/status", _sidecar_status)
            if st is None:
                st = _fetch_json(cname, port, "/health", _sidecar_status)
            hb_ts = services.get(short)
            hb_age = max(0, int(now - hb_ts)) if hb_ts else None
            up = isinstance(st, dict) or (hb_age is not None and hb_age < 120)
            active = False
            metrics = []
            if isinstance(st, dict):
                s = st.get("stats") or {}
                if short == "acoustid":
                    jobs = int(s.get("jobs", st.get("jobs", 0)) or 0)
                    active = jobs > 0 or bool(st.get("inUse"))
                    metrics = [
                        ("Lookups", str(s.get("lookups", 0))),
                        ("Matches", str(s.get("matches", 0))),
                        ("RG", str(s.get("replaygains", 0))),
                        ("Jobs", str(jobs)),
                    ]
                elif short == "essentia":
                    active = bool(st.get("inUse")) or int(st.get("jobs", 0) or 0) > 0
                    metrics = [
                        ("Analyses", str(st.get("analyses", s.get("analyses", 0)))),
                        ("FPs", str(st.get("fingerprints", s.get("fingerprints", 0)))),
                        ("Cache", str(st.get("cache", st.get("cacheSize", 0)))),
                        ("Errors", str(st.get("errors", s.get("errors", 0)))),
                    ]
                elif short == "proxy":
                    active = bool(st.get("inUse"))
                    hm_inj = int(st.get("holidayInjected") or 0)
                    hm_str = ("on (%d)" % hm_inj) if st.get("holidayMixActive") else str(st.get("holidayMixMode", "off"))
                    metrics = [
                        ("Reqs", str(st.get("requests", 0))),
                        ("Drops", str(st.get("drops", 0))),
                        ("Weights", str(st.get("weights", 0))),
                        ("Mode", str(st.get("skipMode", "none"))),
                        ("Holiday", hm_str),
                    ]
                elif short == "mysql":
                    db = st.get("db") or {}
                    last_op = str(st.get("lastOp") or "-")
                    active = int(st.get("lastOpTs") or 0) > 0 and (now - int(st.get("lastOpTs") or 0)) < 60
                    metrics = [
                        ("Ops", str(st.get("ops", 0))),
                        ("Rows", str(db.get("rows", "?")) if db else "-"),
                        ("Size", _fmt_bytes(db.get("bytes", 0)) if db else "-"),
                        ("Last", last_op[:14]),
                    ]
            elif hb_age is not None:
                metrics = [("Signal", "%ds ago" % hb_age)]
            if not up:
                state, cls = "OFFLINE", "bad"
            elif active:
                state, cls = "ACTIVE", "run"
            else:
                state, cls = "READY", "ok"
        m_html = "".join(
            "<div class='sc-m'><span>%s</span><b>%s</b></div>" % (esc(k), esc(v))
            for k, v in metrics
        )
        dot_cls = "dot-run" if cls == "run" else ("dot-ok" if cls == "ok" else "dot-bad")
        cards.append(
            "<button type='button' class='sc-tile %s' onclick='openSidecars()'>"
            "<div class='sc-tile-top'><span class='sc-tile-name'><span class='sdot %s'></span>%s</span>"
            "<span class='ig-state %s'>%s</span></div>"
            "<div class='sc-tile-role'>%s</div>"
            "<div class='sc-tile-metrics'>%s</div>"
            "</button>" % (cls, dot_cls, esc(label), cls, state, esc(role), m_html)
        )
    return (
        "<div class='sc-strip-wrap'><div class='sc-strip-head'>"
        "<span>Live Sidecar Action</span>"
        "<span class='dim'>Click any card for logs</span></div>"
        "<div class='sidecar-strip'>%s</div></div>" % "".join(cards)
    )


from radios_playlists import *  # noqa: F401,F403


DOCKER_SOCK = os.environ.get("DOCKER_SOCK", "/var/run/docker.sock")


def _docker_logs(container, tail=300):
    """Read a container's recent stdout/stderr via the Docker Engine API over
    the unix socket. Returns None when the socket isn't mounted/usable. Capped
    at ~2 MiB so a chatty container can't stall the dashboard render."""
    if not os.path.exists(DOCKER_SOCK):
        return None
    if not _within_budget():
        return None
    try:
        sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        sock.settimeout(4)
        sock.connect(DOCKER_SOCK)
        path = "/containers/%s/logs?stdout=1&stderr=1&tail=%d&timestamps=0" % (container, tail)
        sock.sendall(("GET %s HTTP/1.1\r\nHost: docker\r\nConnection: close\r\n\r\n" % path).encode())
        data = b""
        while len(data) < 2 * 1024 * 1024:
            chunk = sock.recv(65536)
            if not chunk:
                break
            data += chunk
        sock.close()
        if not data:
            return None
        _, _, body = data.partition(b"\r\n\r\n")
        # Docker log stream: 8-byte frame header (stream byte + 4-byte length).
        out, i, n = [], 0, len(body)
        while i + 8 <= n:
            size = int.from_bytes(body[i + 4:i + 8], "big")
            out.append(body[i + 8:i + 8 + size].decode("utf-8", "replace"))
            i += 8 + size
        return "".join(out).rstrip("\n")
    except Exception:
        return None


def _dechunk(b):
    out, i = b"", 0
    while i < len(b):
        j = b.find(b"\r\n", i)
        if j < 0:
            break
        try:
            n = int(b[i:j].split(b";")[0], 16)
        except ValueError:
            return b
        if n == 0:
            break
        out += b[j + 2:j + 2 + n]
        i = j + 2 + n + 2
    return out


def _docker_http(method, path, body=None, timeout=10):
    """Minimal HTTP over the Docker unix socket. Returns body bytes or None."""
    if not os.path.exists(DOCKER_SOCK):
        return None
    try:
        sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        sock.settimeout(timeout)
        sock.connect(DOCKER_SOCK)
        hdr = "%s %s HTTP/1.1\r\nHost: docker\r\nConnection: close\r\n" % (method, path)
        if body is not None:
            hdr += "Content-Type: application/json\r\nContent-Length: %d\r\n" % len(body)
        sock.sendall(hdr.encode() + b"\r\n" + (body or b""))
        raw = b""
        while True:
            chunk = sock.recv(65536)
            if not chunk:
                break
            raw += chunk
        sock.close()
        head, _, payload = raw.partition(b"\r\n\r\n")
        if not head.startswith(b"HTTP/1.") or b" 200 " not in head.split(b"\r\n", 1)[0] \
                and b" 201 " not in head.split(b"\r\n", 1)[0]:
            return None
        if b"Transfer-Encoding: chunked" in head:
            payload = _dechunk(payload)
        return payload
    except Exception:
        return None


_nd_container = [None]


def _navidrome_container():
    """Container that can read both library roots (/music + /unsorted),
    preferring the one named navidrome. NAVIDROME_CONTAINER overrides."""
    if _nd_container[0]:
        return _nd_container[0]
    env = os.environ.get("NAVIDROME_CONTAINER", "")
    first = pref = ""
    try:
        for c in json.loads(_docker_http("GET", "/containers/json?all=0") or b"[]"):
            dests = {m.get("Destination") for m in (c.get("Mounts") or [])}
            if "/music" not in dests or "/unsorted" not in dests:
                continue
            cname = (c.get("Names") or [""])[0].lstrip("/")
            if not first:
                first = cname
            if "navidrome" in cname:
                pref = cname
                break
    except Exception:
        pass
    _nd_container[0] = env or pref or first or None
    return _nd_container[0]


def _docker_cat(container, path):
    """cat one file out of another container via docker exec (unix socket)."""
    ex = _docker_http("POST", "/containers/%s/exec" % container,
                      json.dumps({"AttachStdout": True, "AttachStderr": False,
                                  "Cmd": ["cat", path]}).encode())
    if not ex:
        return None
    try:
        exec_id = json.loads(ex).get("Id")
    except Exception:
        return None
    if not exec_id:
        return None
    start = _docker_http("POST", "/exec/%s/start" % exec_id,
                         json.dumps({"Detach": False, "Tty": False}).encode())
    if not start:
        return None
    out, i, n = b"", 0, len(start)
    while i + 8 <= n:
        size = int.from_bytes(start[i + 4:i + 8], "big")
        if start[i] == 1:
            out += start[i + 8:i + 8 + size]
        i += 8 + size
    return out or None


def load_log():
    """Load only the most recent events from the log file, then self-clean it.

    Reading the whole file (500k+ lines) every startup is what stalled the
    dashboard. We read only the TAIL (newest MAX_ENTRIES lines) so startup is
    instant no matter how large the log has grown, then truncate the file so it
    never balloons out of control again.
    """
    try:
        tail = read_tail(LOGFILE, MAX_ENTRIES)
        for line in tail:
            line = line.rstrip("\n")
            if line.startswith("[") and "] " in line:
                ts, rest = line[1:].split("] ", 1)
                if " - " not in rest:
                    continue
                path, body = rest.split(" - ", 1)
                entries.append((ts, path, body))
        if len(entries) > MAX_ENTRIES:
            del entries[: len(entries) - MAX_ENTRIES]
        _self_clean_log(LOGFILE)
    except FileNotFoundError:
        pass


def read_tail(path, n):
    """Return the last `n` non-empty lines of a file without loading it all.
    Reads backwards in chunks so a huge file is O(file tail), not O(whole file)."""
    lines = []
    try:
        with open(path, "rb") as f:
            f.seek(0, os.SEEK_END)
            size = f.tell()
            block = 8192
            buf = b""
            pos = size
            while pos > 0 and len(lines) < n:
                read_len = min(block, pos)
                pos -= read_len
                f.seek(pos)
                chunk = f.read(read_len)
                buf = chunk + buf
                # Split on newlines; keep the newest complete lines.
                parts = buf.split(b"\n")
                buf = parts[0]  # partial line at the front (older)
                for p in reversed(parts[1:]):
                    if p.strip():
                        lines.append(p.decode("utf-8", "replace"))
                        if len(lines) >= n:
                            break
                if len(lines) >= n:
                    break
            # If we consumed the whole file and buf still has a partial line.
            if buf.strip() and len(lines) < n:
                lines.append(buf.decode("utf-8", "replace"))
        lines.reverse()
        return lines
    except FileNotFoundError:
        return []
    except OSError:
        return []


def _self_clean_log(path):
    """Keep the log file bounded: if it's grown large, rewrite it to only the
    newest MAX_ENTRIES lines so a stale backlog never returns. Best-effort."""
    try:
        size = os.path.getsize(path)
        # Small files are left alone; only trim once the file is well over the
        # in-memory cap (rough heuristic, avoids rewriting constantly).
        if size < MAX_ENTRIES * 256:
            return
        keep = read_tail(path, MAX_ENTRIES)
        with open(path, "w", encoding="utf-8") as f:
            f.write("\n".join(keep) + ("\n" if keep else ""))
        log.info("self-clean: trimmed webhook.log to %d lines", len(keep))
    except Exception:
        pass


def esc(s):
    return (str(s).replace("&", "&amp;").replace("<", "&lt;").replace(">", "&gt;"))


# ---------------------------------------------------------------- library DB (read-only)
#
# KPI tiles, cover rails and now-playing art come from Navidrome's own SQLite
# DB: opened read-only with short TTL caches, and every failure degrades to the
# last good result (or an empty panel) so the dashboard never 500s on a DB.

_DB_CACHE = {}  # (sql, params) -> (ts, rows)


def db_query(sql, params=(), ttl=60):
    key = (sql, params)
    now = time.time()
    c = _DB_CACHE.get(key)
    if c and now - c[0] < ttl:
        return c[1]
    rows = c[1] if c else []
    try:
        conn = sqlite3.connect("file:%s?mode=ro" % RADIO_DB_PATH, uri=True, timeout=3)
        conn.row_factory = sqlite3.Row
        try:
            rows = [dict(r) for r in conn.execute(sql, params).fetchall()]
        finally:
            conn.close()
    except Exception as e:
        # Warn only on the transition into failure, not every render.
        if not c or c[1]:
            log.info("db_query failed: %s", e)
    _DB_CACHE[key] = (now, rows)
    return rows


# ---------------------------------------------------------------- plugin KV (read-only)
#
# Rollback runs, play/skip weights and phase totals live in the plugin's KV
# store (mysql sidecar). Creds come from the plugin's own config row in
# navidrome.db - the dashboard stores no secrets, and every failure degrades
# to a note instead of an error.

_KV_CACHE = {}
_PLUGIN_CFG = [0, None]
_VERIFY_TOTAL = [0]  # high-water of scan.verify_total for the active verify phase


def plugin_config():
    now = time.time()
    if _PLUGIN_CFG[1] is not None and now - _PLUGIN_CFG[0] < 300:
        return _PLUGIN_CFG[1]
    cfg = None
    rows = db_query("SELECT config FROM plugin WHERE id='nd-organizer'", ttl=300)
    if rows and rows[0].get("config"):
        try:
            cfg = json.loads(rows[0]["config"])
            if isinstance(cfg, str):
                cfg = json.loads(cfg)
        except Exception:
            cfg = None
    _PLUGIN_CFG[0], _PLUGIN_CFG[1] = now, cfg
    return cfg


def _mysql_cfg(cfg):
    """(sidecar_base_url, db_dict) for the mysql KV sidecar, or (None, None)
    when persistenceBackend isn't mysql (backups need the real table)."""
    if not cfg or str(cfg.get("persistenceBackend", "")).lower() != "mysql":
        return None, None
    url = (cfg.get("persistenceUrl") or "http://nd-organizer-mysql:8098").rstrip("/")
    db = {
        "host": cfg.get("mysqlHost", ""),
        "port": int(cfg.get("mysqlPort") or 3306),
        "name": cfg.get("mysqlName", ""),
        "user": cfg.get("mysqlUser", ""),
        "password": cfg.get("mysqlPassword", ""),
    }
    return url, db


_KV_READ_OPS = frozenset({"get", "has", "list", "get_many", "history_counts", "history_state_get"})
_KV_CACHE_MAX = 512


def kv_op(op, **kw):
    """One call against the mysql KV sidecar; returns the response dict or
    None (plugin not on mysql / sidecar down / no config). Read-only ops are
    cached 15s (bounded at _KV_CACHE_MAX entries); mutations never cache."""
    cacheable = op in _KV_READ_OPS
    ck = op + "|" + json.dumps(kw, sort_keys=True, default=str) if cacheable else None
    if cacheable:
        c = _KV_CACHE.get(ck)
        if c and time.time() - c[0] < 15:
            return c[1]
    out = None
    cfg = plugin_config()
    url_base, db = _mysql_cfg(cfg)
    if url_base:
        body = {"op": op}
        body.update(kw)
        body["db"] = db
        url = url_base + "/kv"
        try:
            req = urllib.request.Request(url, data=json.dumps(body).encode(),
                                         headers={"Content-Type": "application/json"})
            timeout = 20 if op.startswith("history_") else 5
            with urllib.request.urlopen(req, timeout=timeout) as r:
                out = json.load(r)
            if isinstance(out, dict) and "result" in out:
                out = out["result"]  # sidecar wraps every response: {"result": ...}
        except urllib.error.HTTPError as e:
            # The sidecar puts the real error in the body ("mysql: ..."); the
            # status line alone hid the actual failure for a whole cycle.
            try:
                detail = e.read().decode("utf-8", "replace")[:300]
            except Exception:
                detail = ""
            log.info("kv %s unavailable: HTTP %s %s", op, e.code, detail)
            out = None
        except Exception as e:
            log.info("kv %s unavailable: %s", op, e)
            out = None
    if op == "history_state_set" and kw.get("source"):
        inv_key = "history_state_get|" + json.dumps({"source": kw["source"]}, sort_keys=True, default=str)
        _KV_CACHE.pop(inv_key, None)
    if cacheable:
        if len(_KV_CACHE) >= _KV_CACHE_MAX:
            oldest = min(_KV_CACHE, key=lambda k: _KV_CACHE[k][0])
            _KV_CACHE.pop(oldest, None)
        _KV_CACHE[ck] = (time.time(), out)
    return out


def kv_get_int(key):
    r = kv_op("get", key=key)
    if not r or not r.get("exists") or not r.get("value"):
        return None
    try:
        return int(base64.b64decode(r["value"]).decode())
    except Exception:
        return None


def kv_get_json(key):
    r = kv_op("get", key=key)
    if not r or not r.get("exists") or not r.get("value"):
        return None
    try:
        return json.loads(base64.b64decode(r["value"]))
    except Exception:
        return None


import backup_restore as _backup_mod
from backup_restore import *  # noqa: F401,F403

import history_sync as _history_mod
from history_sync import *  # noqa: F401,F403

_backup_mod.bind(sys.modules[__name__])
_history_mod.bind(sys.modules[__name__])


def _fmt_secs(s):
    s = int(s or 0)
    if s >= 86400:
        return "%dd %dh" % (s // 86400, (s % 86400) // 3600)
    if s >= 3600:
        return "%dh %dm" % (s // 3600, (s % 3600) // 60)
    return "%dm %ds" % (s // 60, s % 60)


def _age(ts):
    """'3m ago' / 'never' for a unix ts (used for lastPublish freshness)."""
    try:
        d = int(time.time()) - int(ts)
    except (TypeError, ValueError):
        return "never"
    if d < 60:
        return "%ds ago" % d
    if d < 3600:
        return "%dm ago" % (d // 60)
    if d < 86400:
        return "%dh ago" % (d // 3600)
    return "%dd ago" % (d // 86400)


def kpi_html():
    """Five library KPI tiles: albums, artists, songs, playtime, libraries."""
    rows = db_query(
        "SELECT (SELECT COUNT(*) FROM album) AS albums,"
        " (SELECT COUNT(*) FROM artist) AS artists,"
        " (SELECT COUNT(*) FROM media_file) AS songs,"
        " (SELECT COALESCE(SUM(duration),0) FROM media_file) AS secs,"
        " (SELECT COUNT(*) FROM library) AS libs",
        ttl=300,
    )
    if not rows:
        return ""
    r = rows[0]
    tiles = [
        ("{:,}".format(int(r.get("albums") or 0)), "Albums"),
        ("{:,}".format(int(r.get("artists") or 0)), "Artists"),
        ("{:,}".format(int(r.get("songs") or 0)), "Songs"),
        (_fmt_secs(r.get("secs")), "Playtime"),
        ("{:,}".format(int(r.get("libs") or 0)), "Libraries"),
    ]
    return "<div class='kpis'>" + "".join(
        "<div class='kpi'><b>%s</b><span>%s</span></div>" % (v, lbl) for v, lbl in tiles
    ) + "</div>"


def _fmt_bytes(b):
    b = float(b or 0)
    for unit in ("B", "KB", "MB", "GB", "TB"):
        if b < 1024.0 or unit == "TB":
            return ("%.1f %s" % (b, unit)) if unit not in ("B", "KB") else ("%d %s" % (int(b), unit))
        b /= 1024.0
    return "0 B"


def library_insights_html():
    """Pure-CSS music-organizer analytics: formats, curation stats, and decades."""
    fmt_rows = db_query(
        "SELECT UPPER(COALESCE(NULLIF(suffix,''),'other')) AS fmt, "
        "COUNT(*) AS n, COALESCE(SUM(size),0) AS bytes "
        "FROM media_file GROUP BY fmt ORDER BY n DESC LIMIT 7",
        ttl=300,
    )
    stat_rows = db_query(
        "SELECT COUNT(*) AS total, "
        "COALESCE(SUM(size),0) AS total_bytes, "
        "COALESCE(AVG(NULLIF(bit_rate,0)),0) AS avg_br, "
        "COALESCE(AVG(NULLIF(duration,0)),0) AS avg_dur "
        "FROM media_file",
        ttl=300,
    )
    cur_rows = db_query(
        "SELECT "
        "SUM(CASE WHEN rating>0 THEN 1 ELSE 0 END) AS rated, "
        "SUM(CASE WHEN starred=1 THEN 1 ELSE 0 END) AS starred, "
        "SUM(CASE WHEN play_count>0 THEN 1 ELSE 0 END) AS played "
        "FROM annotation WHERE item_type='media_file'",
        ttl=300,
    )
    dec_rows = db_query(
        "SELECT CAST(year/10 AS INTEGER)*10 AS dec, COUNT(*) AS n "
        "FROM media_file WHERE year >= 1920 AND year <= 2030 "
        "GROUP BY dec ORDER BY dec DESC LIMIT 8",
        ttl=300,
    )
    if not fmt_rows and not stat_rows and not dec_rows:
        return ""
    cards = []
    if fmt_rows:
        max_n = max(int(r.get("n") or 0) for r in fmt_rows) or 1
        bars = []
        for r in fmt_rows:
            n = int(r.get("n") or 0)
            pct = max(3, int(n * 100 / max_n))
            lbl = esc(r.get("fmt") or "OTHER")
            sz = _fmt_bytes(r.get("bytes"))
            bars.append(
                "<div class='bar-row'>"
                "<span class='bar-lbl'>%s</span>"
                "<span class='bar-track'><i style='width:%d%%'></i></span>"
                "<span class='bar-val'>%s <small>(%s)</small></span>"
                "</div>" % (lbl, pct, "{:,}".format(n), sz)
            )
        cards.append("<div class='ins-card'><h3>Audio Formats</h3>%s</div>" % "".join(bars))
    if stat_rows:
        s = stat_rows[0]
        c = cur_rows[0] if cur_rows else {}
        tot = int(s.get("total") or 0) or 1
        rated = int(c.get("rated") or 0)
        starred = int(c.get("starred") or 0)
        played = int(c.get("played") or 0)
        avg_br = int(float(s.get("avg_br") or 0))
        items = [
            ("Storage", _fmt_bytes(s.get("total_bytes"))),
            ("Avg Bitrate", ("%d kbps" % avg_br) if avg_br else "—"),
            ("Avg Track", _fmt_secs(s.get("avg_dur"))),
            ("Played", "%s <small>(%d%%)</small>" % ("{:,}".format(played), int(played * 100 / tot))),
            ("Rated", "{:,}".format(rated)),
            ("Loved", "{:,}".format(starred)),
        ]
        grid = "".join("<div class='ins-stat'><span>%s</span><b>%s</b></div>" % (k, v) for k, v in items)
        cards.append("<div class='ins-card'><h3>Library Quality &amp; Curation</h3><div class='ins-grid'>%s</div></div>" % grid)
    if dec_rows:
        max_d = max(int(r.get("n") or 0) for r in dec_rows) or 1
        bars = []
        for r in dec_rows:
            n = int(r.get("n") or 0)
            pct = max(3, int(n * 100 / max_d))
            dec = int(r.get("dec") or 0)
            bars.append(
                "<div class='bar-row'>"
                "<span class='bar-lbl'>%ds</span>"
                "<span class='bar-track dec'><i style='width:%d%%'></i></span>"
                "<span class='bar-val'>%s</span>"
                "</div>" % (dec, pct, "{:,}".format(n))
            )
        cards.append("<div class='ins-card'><h3>Decades</h3>%s</div>" % "".join(bars))
    return "<div class='ins-row'>" + "".join(cards) + "</div>"


def now_card_html(status_j):
    """Hero left: what is playing right now, with album art + progress bar."""
    out = "<div class='card npcard'><h2>Now playing</h2>"
    np = [e for e in (latest_np() or []) if isinstance(e, dict)]
    if not np:
        return out + "<div class='note'>Nothing is playing right now.</div></div>"
    primary = np[0]
    art, dc = "", ""
    rating, starred = 0, 0
    q = db_query(
        "SELECT ia.hash, aw.dominant_color, an.rating, an.starred FROM media_file mf "
        "LEFT JOIN item_artwork ia ON ia.item_id=mf.album_id AND ia.item_kind='al' "
        "AND ia.image_type='primary' LEFT JOIN artwork aw ON aw.hash=ia.hash "
        "LEFT JOIN annotation an ON an.item_id=mf.id AND an.item_type='media_file' "
        "AND an.user_id=(SELECT id FROM user WHERE is_admin=1 LIMIT 1) "
        "WHERE mf.id=? LIMIT 1",
        (str(primary.get("id", "")),), ttl=60,
    )
    if q:
        art = q[0].get("hash") or ""
        dc = q[0].get("dominant_color") or ""
        try:
            rating = max(0, min(5, int(q[0].get("rating") or 0)))
        except (TypeError, ValueError):
            rating = 0
        starred = 1 if q[0].get("starred") else 0
    pos = int(primary.get("positionMs") or primary.get("position_ms") or 0)
    dur = int(primary.get("duration") or 0)
    pct = int(pos / (dur * 1000.0) * 100.0) if dur > 0 else 0
    cover = ("<img class='np-cover' src='/art/%s' alt='' onerror='this.remove()'>" % art
             if art else "<div class='np-cover' style='background:linear-gradient(135deg,%s,#0a0e1a)'></div>"
             % esc(dc or "#3b82f6"))
    stars = "<span class='np-stars'>%s%s</span>" % (
        "<span class='np-star-on'>★</span>" * rating,
        "<span class='np-star-off'>☆</span>" * (5 - rating))
    love = "♥ Loved" if starred else "♡ Not loved"
    album_line = ("<div class='np-album'>%s</div>" % esc(primary.get("album", ""))
                  if primary.get("album") else "")
    out += ("<div class='np-hero'>%s<div class='np-meta'>"
            "<div class='np-title'>%s</div>"
            "<div class='np-artist'>%s</div>"
            "%s"
            "<div class='np-badges'>%s<span class='np-love%s'>%s</span></div>"
            "<div class='bar np-bar'><i style='width:%d%%'></i></div>"
            "<div class='dim'>%s / %s (%d%%)</div></div></div>") % (
        cover, esc(primary.get("title", "") or "?"), esc(primary.get("artist", "")),
        album_line, stars, "" if starred else " off", love,
        pct, _fmt_ms(pos), _fmt_ms(dur * 1000), pct)
    for e in np[1:6]:
        out += ("<div class='np'><span class='np-dot'></span>"
                "<span class='np-a'>%s</span> <b>%s</b>"
                "<span class='dim np-pos'>%s</span></div>") % (
            esc(e.get("artist", "")), esc(e.get("title", "") or "?"),
            _fmt_ms(int(e.get("duration") or 0) * 1000))
    return out + "</div>"


def added_html():
    """Recently added: horizontal cover rail (18, scroll-snap)."""
    rows = db_query(
        "SELECT a.name, a.album_artist, a.song_count, a.created_at, ia.hash, aw.dominant_color "
        "FROM album a "
        "LEFT JOIN item_artwork ia ON ia.item_id=a.id AND ia.item_kind='al' "
        "AND ia.image_type='primary' LEFT JOIN artwork aw ON aw.hash=ia.hash "
        "WHERE a.missing=0 ORDER BY a.created_at DESC LIMIT 18",
        ttl=120,
    )
    if not rows:
        return "<div class='note'>No albums found - is the library mounted?</div>"
    cards = ""
    for r in rows:
        h = r.get("hash") or ""
        img = ("<img src='/art/%s' alt='' loading='lazy' onerror='this.remove()'>" % h) if h else ""
        dc = esc(r.get("dominant_color") or "#3b82f6")
        created = str(r.get("created_at") or "")[:10]
        cards += ("<div class='acard'><div class='acov' style='background:linear-gradient(135deg,%s,#0a0e1a)'>%s</div>"
                  "<div class='aname'>%s</div><div class='adate'>%s &middot; %s tracks</div></div>") % (
            dc, img, esc(r.get("name", "")), created, r.get("song_count") or 0)
    return "<div class='rail'>" + cards + "</div>"


def _play_age(pd):
    try:
        ts = datetime.strptime(str(pd)[:19], "%Y-%m-%d %H:%M:%S").replace(tzinfo=timezone.utc).timestamp()
        return _age(ts)
    except Exception:
        return str(pd)[:16] if pd else ""


def played_html():
    """Recently played: 12 rows with thumb, title/artist and time ago."""
    rows = db_query(
        "SELECT mf.title, mf.artist, mf.album, an.play_date, ia.hash, aw.dominant_color "
        "FROM annotation an JOIN media_file mf ON mf.id=an.item_id "
        "LEFT JOIN item_artwork ia ON ia.item_id=mf.album_id AND ia.item_kind='al' "
        "AND ia.image_type='primary' LEFT JOIN artwork aw ON aw.hash=ia.hash "
        "WHERE an.item_type='media_file' AND an.play_date>0 "
        "ORDER BY an.play_date DESC LIMIT 12",
        ttl=60,
    )
    if not rows:
        return "<div class='note'>Nothing played yet.</div>"
    out = ""
    for r in rows:
        h = r.get("hash") or ""
        dc = esc(r.get("dominant_color") or "#3b82f6")
        thumb = ("<img src='/art/%s' alt='' loading='lazy' onerror='this.remove()' "
                 "style='background:linear-gradient(135deg,%s,#0a0e1a)'>" % (h, dc)) if h else \
                "<div class='pl-ph' style='background:linear-gradient(135deg,%s,#0a0e1a)'></div>" % dc
        out += ("<div class='pl'>%s<div class='t'>%s<div class='a'>%s%s</div></div>"
                "<span class='dim'>%s</span></div>") % (
            thumb, esc(r.get("title", "")), esc(r.get("artist", "")),
            " &middot; " + esc(r.get("album", "")) if r.get("album") else "",
            _play_age(r.get("play_date")))
    return out


def filters_html():
    """Recently dropped tracks: same thumb+text rows as Recently played."""
    st = _fetch_json("nd-organizer-proxy", 4534, "/status", _sidecar_status)
    if not st:
        return ("<div class='note'>Filter proxy is offline - the last published "
                "filter state is unavailable. (Filter lists are edited in the "
                "plugin settings; this panel is display-only.)</div>")
    filtered = [it for it in (st.get("filtered") or []) if isinstance(it, dict)][:12]
    drop_rows = ""
    if filtered:
        ids = [str(it.get("id")) for it in filtered if it.get("id")]
        art = {}
        if ids:
            for r in db_query(
                "SELECT mf.id, ia.hash, aw.dominant_color FROM media_file mf "
                "LEFT JOIN item_artwork ia ON ia.item_id=mf.album_id AND ia.item_kind='al' "
                "AND ia.image_type='primary' LEFT JOIN artwork aw ON aw.hash=ia.hash "
                "WHERE mf.id IN (%s)" % ",".join("?" * len(ids)),
                tuple(ids), ttl=60,
            ):
                art[str(r.get("id"))] = (r.get("hash") or "", r.get("dominant_color") or "#3b82f6")
        for it in filtered:
            h, dc = art.get(str(it.get("id")), ("", ""))
            dc = esc(dc)
            thumb = ("<img src='/art/%s' alt='' loading='lazy' onerror='this.remove()' "
                     "style='background:linear-gradient(135deg,%s,#0a0e1a)'>" % (h, dc)) if h else \
                    "<div class='pl-ph' style='background:linear-gradient(135deg,%s,#0a0e1a)'></div>" % dc
            reason = it.get("reason", "")
            chip = "<span class='chip k'>%s</span>" % esc(reason) if reason else ""
            drop_rows += ("<div class='pl'>%s<div class='t'>%s<div class='a'>%s%s</div></div>"
                          "<span class='dim'>%s</span></div>") % (
                thumb, esc(it.get("song", "") or it.get("id", "?")),
                esc(it.get("artist", "")), chip, _age(int(it.get("ts") or 0)))
    return drop_rows or "<div class='note'>Nothing dropped recently.</div>"


# ---------------------------------------------------------------- integrations

def integrations_html():
    """Render the integrations panel. Combines plugin-reported status with
    webhook-probed external API health (MusicBrainz, ListenBrainz)."""
    found = None
    ts = None
    for _, _, body in reversed(entries):
        try:
            j = json.loads(body)
        except Exception:
            continue
        if isinstance(j, dict) and isinstance(j.get("integrations"), list):
            found = j["integrations"]
            ts = j.get("ts")
            break
    if found is None:
        return ("<div class='note'>Waiting for the plugin to report integration status "
                "(enable favorites/status checks in Navidrome plugin settings).</div>")

    state_cls = {"ok": "ok", "reachable": "warn", "unreachable": "bad",
                 "authFailed": "authfail", "notConfigured": "dim"}
    state_label = {"ok": "OK", "reachable": "PARTIAL", "unreachable": "UNREACHABLE",
                   "authFailed": "AUTH FAILED", "notConfigured": "NOT CONFIGURED"}

    healthy = warn = bad = notc = 0
    issues = []
    cards = ""
    plugin_names = set()
    for it in found:
        if not isinstance(it, dict):
            continue
        name = it.get("name", "?")
        plugin_names.add(name.lower())
        state = it.get("state", "unknown")
        detail = it.get("detail", "")
        cls = state_cls.get(state, "dim")
        label = state_label.get(state, state.upper())
        if state == "ok":
            healthy += 1
        elif state == "reachable":
            warn += 1
        elif state in ("unreachable", "authFailed"):
            bad += 1
            issues.append("%s - %s" % (name, label))
        else:
            notc += 1
        # Show "last signal" from heartbeat if available, else detail
        now = time.time()
        signal_text = ""
        for svc_name, svc_ts in services.items():
            if name.lower() in svc_name.lower() or svc_name.lower().replace("nd-organizer-", "") in name.lower():
                age = max(0, int(now - svc_ts))
                signal_text = "last signal %ds ago" % age
                break
        display_detail = signal_text if signal_text else detail
        cards += ("<div class='ig'><div class='ig-top'><span class='ig-name'>%s</span>"
                  "<span class='ig-state %s'>%s</span></div>%s</div>") % (
            esc(name), cls, label,
            "<span class='dim'>%s</span>" % esc(display_detail) if display_detail else "")

    total = healthy + warn + bad + notc
    checked = ""
    if ts:
        try:
            dt = datetime.fromtimestamp(int(ts), tz=timezone.utc)
            age_min = max(0, int((datetime.now(tz=timezone.utc) - dt).total_seconds() // 60))
            checked = "checked %s UTC" % dt.strftime("%H:%M:%S")
            if age_min > 15:
                checked += " | STALE (%dm ago)" % age_min
            else:
                checked += " | %dm ago" % age_min
        except Exception:
            pass

    if bad:
        banner = ("<div class='alert bad'><b>%d service%s need attention:</b> %s</div>"
                  % (bad, "" if bad == 1 else "s", esc(" | ".join(issues))))
    elif warn:
        banner = ("<div class='alert warn'><b>%d service%s at reduced capacity.</b></div>"
                  % (warn, "" if warn == 1 else "s"))
    else:
        banner = ""

    if total:
        summary = ("<div class='ig-sum'><b>%d/%d</b> healthy"
                   % (healthy + warn, total))
        if bad or warn:
            summary += " &middot; <span class='%s'>%d need attention</span>" % (
                "ig-state bad" if bad else "ig-state warn", bad + warn)
        summary += (" %s</div>" % esc(checked) if checked else "</div>")
    else:
        summary = ""

    # External APIs (MusicBrainz, ListenBrainz) are probed only when the
    # Docker network has outbound internet access. Skip if not reachable.
    # The plugin handles their actual functionality; health cards are optional.

    cards += service_cards(skip=plugin_names)

    return banner + summary + "<div class='integrations'>%s</div>" % cards

def service_cards(skip=None):
    """Sidecar health cards for all non-UI sidecars (AcoustID, Essentia, Proxy,
    MySQL). Webhook is omitted since viewing the dashboard already proves it is
    up. Uses the shared 30s /health cache plus heartbeat age when available."""
    skip = {s.lower() for s in (skip or set())}
    now = time.time()
    cards = ""
    for short, label_name in (
        ("acoustid", "AcoustID"),
        ("essentia", "Essentia"),
        ("proxy", "Proxy"),
        ("mysql", "MySQL"),
    ):
        if short in skip:
            continue
        cname = "nd-organizer-" + short
        port = SIDECAR_LOG_PORTS.get(cname, 0)
        h = _fetch_json(cname, port, "/health", _sidecar_status) if port else None
        hb_ts = services.get(short)
        age = max(0, int(now - hb_ts)) if hb_ts else None
        up = (isinstance(h, dict) and (h.get("ok") is True or h.get("service") == cname)) or (
            age is not None and age < 120
        )
        cls, label = ("ok", "UP") if up else ("bad", "OFFLINE")
        detail = ("last signal %ds ago" % age) if age is not None else ("http://%s:%d" % (cname, port))
        cards += ("<div class='ig'><div class='ig-top'><span class='ig-name'>%s</span>"
                  "<span class='ig-state %s'>%s</span></div>"
                  "<span class='dim'>%s</span></div>") % (
            esc(label_name), cls, label, esc(detail))
    return cards


def tasks_html():
    """Render the plugin's recent task queue (scan chunks, plan batches,
    favsync, stats) from the latest status JSON so the user sees what is
    processing and what happened."""
    found = None
    for _, _, body in reversed(entries):
        try:
            j = json.loads(body)
        except Exception:
            continue
        if isinstance(j, dict) and isinstance(j.get("tasks"), list) and j["tasks"]:
            found = j["tasks"]
            break
    if not found:
        return "<div class='note'>No task activity yet - task progress appears here as it runs.</div>"
    state_cls = {"running": "run", "done": "ok", "failed": "bad"}
    rows = ""
    n_run = n_done = n_fail = 0
    for t in found:
        if not isinstance(t, dict):
            continue
        st = t.get("state", "?")
        if st == "running":
            n_run += 1
        elif st == "done":
            n_done += 1
        elif st == "failed":
            n_fail += 1
        cls = state_cls.get(st, "dim")
        ts = ""
        if t.get("ts"):
            try:
                ts = datetime.fromtimestamp(int(t["ts"]), tz=timezone.utc).strftime("%H:%M:%S")
            except Exception:
                pass
        lib = t.get("libraryId")
        rows += ("<div class='tk'><span class='tk-ts'>%s</span>"
                 "<span class='tag %s'>%s</span>"
                 "<span class='tk-kind'>%s</span>%s"
                 "<span class='tk-msg'>%s</span></div>") % (
            esc(ts), cls, esc(st.upper()),
            esc(t.get("kind", "?")),
            "<span class='dim'>&middot; lib %s</span>" % esc(str(lib)) if lib else "",
            esc(t.get("message", "")))
    total = n_run + n_done + n_fail
    pct = int((n_done * 100.0 / total)) if total else 0
    bar = ("<div class='kv'><span class='tag ok'>done %d</span>"
           "<span class='tag run'>running %d</span>"
           "<span class='tag bad'>failed %d</span></div>"
           "<div class='bar f'><i style='width:%d%%;background:linear-gradient(90deg,#0f3d24,#8ff0b5)'></i></div>"
           % (n_done, n_run, n_fail, pct))
    return bar + rows


def _entry_ts(ts):
    """Parse a docker-log timestamp (nanoseconds + Z) to epoch seconds."""
    try:
        return datetime.fromisoformat(ts).timestamp()
    except Exception:
        pass
    for fmt in (ts[:26] + "+00:00", ts[:19] + "+00:00"):
        try:
            return datetime.fromisoformat(fmt).timestamp()
        except Exception:
            pass
    return None


def _phase_eta(kind, cur, total):
    """Rate-based ETA from the oldest status entry of this phase. The payload
    omits totals during index, so the plugin cannot compute one itself."""
    if not cur or not total or cur >= total:
        return None
    needle = '"phase":"%s"' % kind
    for ts, _, body in entries:
        if needle not in body:
            continue
        t0 = _entry_ts(ts)
        if t0 is None:
            return None
        elapsed = time.time() - t0
        if elapsed < 5:
            return None
        return int((total - cur) / (cur / elapsed))
    return None


def _seed_verify_total():
    """First render of a verify phase: recover the pass's initial total from
    the newest run of verify entries. The walk stops at the index-phase
    boundary so older passes' entries can't pollute the high-water mark.
    (scan.verify_total itself is rewritten to the shrinking remainder on every
    batch send, and a webhook restart mid-verify only sees the shrunk value.)"""
    best = 0
    for _, _, body in reversed(entries):
        if '"phase":"index"' in body:
            break
        if '"phase":"verify"' not in body or '"currentFile"' not in body:
            continue
        try:
            cf = json.loads(body).get("currentFile") or ""
            for tok in cf.replace("verified", "").split():
                if "/" in tok:
                    m = int(tok.split("/")[1])
                    if m > 1000:  # job-mode strings ("50/100") are not totals
                        best = max(best, m)
        except Exception:
            continue
    return best


def _group_stats(lib):
    """(total files to group, still remaining) from KV, or None."""
    paths = kv_get_json("scan.group_paths.%s" % lib)
    remaining = kv_get_json("scan.group_remaining.%s" % lib)
    if isinstance(paths, list) and isinstance(remaining, list):
        return len(paths), len(remaining)
    return None


def _trail_from_log():
    """Last-resort processing trail: parse currentFile lines out of the tail
    of webhook.log (the in-memory `entries` buffer is empty after a restart).
    Log lines look like "[YYYY-MM-DD HH:MM:SS] POST / - {json}"."""
    rows, seen = [], set()
    try:
        size = os.path.getsize(LOGFILE)
        with open(LOGFILE, "rb") as f:
            f.seek(max(0, size - 262144))
            data = f.read().decode("utf-8", "replace")
    except OSError:
        return rows
    for line in reversed(data.splitlines()):
        if len(rows) >= 15:
            break
        idx = line.find("{")
        if idx < 0 or '"currentFile"' not in line:
            continue
        try:
            j = json.loads(line[idx:])
        except Exception:
            continue
        if not isinstance(j, dict):
            continue
        cf = (j.get("currentFile") or "").strip()
        if not cf or "complete" in cf or cf in seen:
            continue
        seen.add(cf)
        ts = line[1:20] if line.startswith("[") else ""
        rows.append((ts, j.get("phase") or "scan", cf))
    return rows


def processing_html():
    """What is flowing through the pipeline right now: the newest distinct
    files the plugin reported it is reading/verifying, newest first. Falls
    back to webhook.log when the in-memory buffer is empty (post-restart)."""
    rows, seen = [], set()
    for ts, _, body in reversed(entries):
        if len(rows) >= 15:
            break
        if '"currentFile"' not in body:
            continue
        try:
            j = json.loads(body)
        except Exception:
            continue
        if not isinstance(j, dict):
            continue
        cf = (j.get("currentFile") or "").strip()
        if not cf or "complete" in cf or cf in seen:
            continue
        seen.add(cf)
        rows.append((ts, j.get("phase") or "scan", cf))
    if not rows:
        rows = _trail_from_log()
    if not rows:
        return "<div class='note'>No files in flight - this fills in while the plugin scans or verifies.</div>"
    out = ""
    for ts, phase, cf in rows:
        out += ("<div class='tk'><span class='tk-ts'>%s</span>"
                "<span class='tag run'>%s</span>"
                "<span class='tk-msg'>%s</span></div>") % (
            esc(ts[11:19] if len(ts) >= 19 else ts), esc(phase), esc(cf))
    return out


def artists_html():
    """Top artists by the plugin's own play/skip weights (plays - 2*skips),
    with names resolved from Navidrome's library table."""
    lst = kv_op("list", prefix="stat.play.") or {}
    keys = lst.get("keys") or []
    if not keys:
        note = ("No playback stats collected yet - the artist table fills in "
                "once the stats task has run against your library.")
        return "<div class='note'>%s</div>" % note
    keys = keys[:20000]  # safety cap; thousands of played tracks is plenty

    def b64ints(vals):
        out = {}
        for k, v in (vals or {}).items():
            try:
                out[k] = int(base64.b64decode(v).decode())
            except Exception:
                pass
        return out

    plays = {k[len("stat.play."):]: v for k, v in
             b64ints((kv_op("get_many", keys=keys) or {}).get("values")).items()}
    sk_keys = ["stat.skip." + k[len("stat.play."):] for k in keys]
    skips = {k[len("stat.skip."):]: v for k, v in
             b64ints((kv_op("get_many", keys=sk_keys) or {}).get("values")).items()}
    if not plays:
        return ("<div class='note'>Playback weights unavailable (plugin KV offline) - "
                "retry in a moment.</div>")

    mfids = [k[len("stat.play."):] for k in keys]
    names = {}
    for i in range(0, len(mfids), 400):
        chunk = mfids[i:i + 400]
        q = ("SELECT id, artist FROM media_file WHERE id IN (%s)"
             % ",".join("?" * len(chunk)))
        for r in db_query(q, tuple(chunk), ttl=600):
            names[r["id"]] = r.get("artist")

    agg = {}
    for mfid, pl in plays.items():
        artist = names.get(mfid) or "Unknown artist"
        a = agg.setdefault(artist, [0, 0, 0])
        a[0] += 1
        a[1] += pl
        a[2] += skips.get(mfid, 0)
    top = sorted(agg.items(), key=lambda kv: kv[1][1] - 2 * kv[1][2], reverse=True)[:15]
    rows = ""
    for artist, (tracks, pl, sk) in top:
        rows += ("<tr><td>%s</td><td>%s</td><td>%s</td><td>%s</td><td><b>%s</b></td></tr>") % (
            esc(artist), tracks, "{:,}".format(pl), "{:,}".format(sk),
            "{:,}".format(pl - 2 * sk))
    return ("<div class='dim'>Score = plays &minus; 2 &times; skips "
            "(the plugin's shuffle weight). Top 15 of %d artists.</div>"
            "<table><tr><th>Artist</th><th>Tracks</th><th>Plays</th><th>Skips</th><th>Score</th></tr>%s"
            "</table>") % (len(agg), rows)


def _rollback_detail_html(recs, rolled_back, hist=None):
    """Details body for one run: what the run changed (folder moves, file
    renames, album.nfo writes) and exactly what a rollback restores from it.
    Pure (decoded records in, html out) so --self-check can exercise it."""
    dirs = []
    nfo = {}
    renames = []
    for r in recs:
        d = "%s &rarr; %s" % (esc(str(r.get("from_dir", ""))), esc(str(r.get("to_dir", ""))))
        if d not in dirs:
            dirs.append(d)
        for fr in (r.get("file_renames") or []):
            renames.append("%s &rarr; %s" % (
                esc(str(fr.get("from", ""))), esc(str(fr.get("to", "")))))
        w = r.get("nfo_written")
        if w:
            nfo[str(w)] = bool(r.get("nfo_backup"))

    # What changed: folder moves, nfo writes, file renames.
    parts = []
    shown_dirs = dirs[:6]
    if shown_dirs:
        parts.append("<div><b>Changed &mdash; folders</b></div>"
                     + "".join("<div class='dim'>%s</div>" % d for d in shown_dirs))
        if len(dirs) > len(shown_dirs):
            parts.append("<div class='dim'>&hellip; and %d more folder move(s)</div>"
                         % (len(dirs) - len(shown_dirs)))
    nfo_backed = nfo_unbacked = 0
    for w, backed in nfo.items():
        if backed:
            nfo_backed += 1
            parts.append("<div class='dim'>%s rewritten &mdash; original content backed up</div>"
                         % esc(w))
        else:
            nfo_unbacked += 1
            parts.append("<div class='dim'>%s touched without a backup</div>" % esc(w))
    shown_ren = renames[:40]
    if shown_ren:
        parts.append("<div><b>Changed &mdash; file names</b></div>"
                     + "".join("<div class='dim'>%s</div>" % r for r in shown_ren))
    if len(renames) > len(shown_ren):
        parts.append("<div class='dim'>&hellip; and %d more rename(s)</div>"
                     % (len(renames) - len(shown_ren)))

    # What rollback restores: explicit, honest list of the undo actions.
    restore = []
    if renames:
        restore.append("%d file rename(s) reverted to their original names" % len(renames))
    n_moves = len({
        (str(r.get("from_dir", "")).lower(), str(r.get("to_dir", "")).lower())
        for r in recs
        if str(r.get("from_dir", "")).lower() != str(r.get("to_dir", "")).lower()
    })
    if n_moves:
        restore.append("%d folder move(s) reversed (files return to their original folders)"
                       % n_moves)
    if nfo_backed:
        restore.append("%d album.nfo file(s) restored from their backups" % nfo_backed)
    if nfo_unbacked:
        restore.append("%d album.nfo file(s) left as-is (no backup was taken)" % nfo_unbacked)
    restore.append("audio tag contents are not reverted")
    if recs:
        lead = "Rollback restored:" if rolled_back else "Rollback will restore:"
        parts.insert(0, "<div class='rollback'><b>%s</b> %s.</div>"
                     % (lead, "; ".join(restore)))

    if not recs and hist:
        parts.insert(0, "<div class='dim'>library %s &middot; mode %s</div>"
                     % (esc(str(hist.get("libraryId", "?"))), esc(str(hist.get("mode", "?")))))
        parts.append("<div class='dim'>Undo data expired &mdash; this run can no longer "
                     "be rolled back.</div>")
    return "".join(parts)


_ROLLBACK_CACHE = [0.0, None]


def rollback_runs_html():
    """Recent apply runs (capped at 25, cached 60s): run ID, when, what it
    changed, whether it was rolled back, and whether its undo data is still
    present."""
    now = time.time()
    if _ROLLBACK_CACHE[1] is not None and now - _ROLLBACK_CACHE[0] < 60:
        return _ROLLBACK_CACHE[1]
    # List keys cheaply (no values) and select only the 25 newest runs BEFORE
    # fetching apply:* payloads — fetching all apply:* values was 8.5s / 824KB.
    la = kv_op("list", prefix="apply:") or {}
    all_apply_keys = la.get("keys") or []
    by_run_keys = {}
    for k in all_apply_keys:
        run = k[len("apply:"):].rsplit(":", 1)[0]
        by_run_keys.setdefault(run, []).append(k)
    hist = {}
    hkeys = (kv_op("list", prefix="history:") or {}).get("keys") or []
    if hkeys:
        hvals = (kv_op("get_many", keys=hkeys[-50:]) or {}).get("values") or {}
        for k in hkeys[-50:]:
            run = k[len("history:"):]
            try:
                hist[run] = json.loads(base64.b64decode(hvals[k]))
            except Exception:
                continue
    all_runs = sorted(
        set(by_run_keys) | set(hist),
        key=lambda r: (int((hist.get(r) or {}).get("ts") or 0), r),
        reverse=True,
    )[:15]
    # Cap apply:* detail fetches to at most 200 keys across the newest runs so
    # large reorganizations never stall the dashboard render (>15s / ~1MB).
    fetch_keys = []
    for r in all_runs:
        rk = by_run_keys.get(r, ())
        if rk and len(fetch_keys) + len(rk) <= 200:
            fetch_keys.extend(rk)
    vals = (kv_op("get_many", keys=fetch_keys) or {}).get("values") or {} if fetch_keys else {}
    runs = {}
    for k in fetch_keys:
        run = k[len("apply:"):].rsplit(":", 1)[0]
        try:
            rec = json.loads(base64.b64decode(vals[k]))
        except Exception:
            continue
        runs.setdefault(run, []).append(rec)
    done = set()
    for k in (kv_op("list", prefix="rollback:done:") or {}).get("keys") or []:
        done.add(k[len("rollback:done:"):])
    cfg = plugin_config() or {}
    try:
        ret_days = int(cfg.get("rollbackRetentionDays") or 30)
    except Exception:
        ret_days = 30

    out = ""
    for run in all_runs:
        recs = runs.get(run) or []
        recs.sort(key=lambda r: r.get("seq", 0))
        h = hist.get(run) or {}
        ts = (
            max((r.get("ts", 0) for r in recs), default=0)
            or int(h.get("ts") or 0)
        )
        n_files = sum(len(r.get("file_renames") or []) for r in recs) or int(h.get("files") or 0)
        n_albums = len(recs) or int(h.get("albums") or 0)
        try:
            when = datetime.fromtimestamp(ts, tz=timezone.utc).astimezone().strftime("%Y-%m-%d %H:%M")
        except Exception:
            when = "?"
        has_undo = bool(by_run_keys.get(run))
        tags = ""
        if run in done:
            tags += "<span class='tag ok'>rolled back</span>"
        elif recs:
            tags += "<span class='tag run'>undoable</span>"
        elif has_undo:
            tags += "<span class='tag run'>undoable (summary)</span>"
        else:
            tags += "<span class='tag bad'>expired &mdash; undo data pruned</span>"
        expires = ""
        if ts and recs:
            left = int((ts + ret_days * 86400 - time.time()) / 86400)
            if left > 0:
                expires = "<span class='tag %s'>expires in %dd</span>" % (
                    "warn" if left <= 3 else "dim", left)
            else:
                expires = "<span class='tag bad'>expired</span>"
        out += ("<details class='collapse'><summary><code>%s</code> "
                "<span class='dim'>%s</span> &middot; %d album(s) &middot; %d file(s) &middot; "
                "%s %s</summary><div class='collapse-body'>%s</div></details>") % (
            esc(run), when, n_albums, n_files, tags, expires,
            _rollback_detail_html(recs, run in done, h))
    if not out:
        res = ("<div class='note'>No apply runs yet - rollback data appears here "
               "as soon as a run moves files.</div>")
    else:
        res = ("<div class='dim'>Set <b>rollbackRunId</b> to a run ID in the plugin settings, "
               "then run a pass to restore that run. Showing latest %d runs; run IDs are kept forever, "
               "undo data expires after %d days.</div>") % (len(all_runs), ret_days) + out
    _ROLLBACK_CACHE[0], _ROLLBACK_CACHE[1] = now, res
    return res


def backup_html():
    """Backup & Restore status card + trigger/restore controls."""
    cfg = plugin_config() or {}
    enabled = cfg.get("backupEnabled") in (True, "true", "1", "on")
    path = str(cfg.get("backupPath") or "").strip() or "/music/nd-organizer-backups"
    try:
        days = int(cfg.get("backupEveryDays") or 7)
    except (TypeError, ValueError):
        days = 7
    last_ts = kv_get_int("backup.last_ts") or 0
    last_str = _age(last_ts) if last_ts else "never"
    badge = "<span class='tag ok'>ENABLED</span>" if enabled else "<span class='tag dim'>DISABLED</span>"
    if _backup_mod._BACKUP_STATE.get("running"):
        badge = "<span class='tag run'>RUNNING</span>"
    zips = []
    if path and os.path.isdir(path):
        for fn in sorted(os.listdir(path), reverse=True):
            if fn.endswith(".zip") and not fn.endswith(".part"):
                fp = os.path.join(path, fn)
                try:
                    st = os.stat(fp)
                    zips.append((fn, fp, st.st_size, int(st.st_mtime)))
                except OSError:
                    continue
    rows = ""
    for fn, fp, sz, mt in zips[:15]:
        when = datetime.fromtimestamp(mt, tz=timezone.utc).astimezone().strftime("%Y-%m-%d %H:%M")
        fp_js = json.dumps(fp).replace("&", "&amp;").replace('"', "&quot;")
        rows += ("<tr><td><code>%s</code></td><td class='dim'>%s</td><td>%s</td>"
                 "<td><button class='btn-sm' onclick='restoreBackup(%s)'>Restore</button></td></tr>") % (
            esc(fn), esc(when), _fmt_bytes(sz), fp_js)
    tbl = ("<table><tr><th>Archive</th><th>Created</th><th>Size</th><th></th></tr>%s</table>" % rows) if rows else (
        "<div class='note'>No backup archives found in <code>%s</code> yet. Click <b>Backup Now</b> to create one.</div>" % esc(path)
    )
    return ("<div class='sc'><div class='sc-top'><b>KV &amp; Config Backups</b> %s "
            "<span class='dim'>every %dd &middot; last: %s &middot; <code>%s</code></span>"
            "<button class='btn-grad' style='margin-left:auto;padding:5px 12px;font-size:12px' onclick='backupNow()'>Backup Now</button></div>%s</div>"
            % (badge, days, esc(last_str), esc(path), tbl))


# ---------------------------------------------------------------- dashboard bits

def latest_status():
    """The most recent status/report dict the plugin posted."""
    for _, _, body in reversed(entries):
        try:
            j = json.loads(body)
            if isinstance(j, dict) and j.get("mode"):
                return j
        except Exception:
            continue
    return None


def latest_np():
    """Newest entry carrying a nowPlaying list (stats heartbeats). Scan/run
    posts include mode but not nowPlaying, so latest_status() alone went blank
    during passes - that's why the hero card never showed playback."""
    for _, _, body in reversed(entries):
        try:
            j = json.loads(body)
        except Exception:
            continue
        if isinstance(j, dict) and isinstance(j.get("nowPlaying"), list):
            try:
                if time.time() - int(j.get("ts") or 0) > 1800:
                    return None  # stats stopped >30min: don't show a frozen track
            except (TypeError, ValueError):
                pass
            return j["nowPlaying"]
    return None


def latest_plans():
    """The most recent album plans across any status/report entry."""
    for _, _, body in reversed(entries):
        try:
            j = json.loads(body)
            if isinstance(j, dict) and j.get("plans"):
                return j["plans"]
        except Exception:
            continue
    return None


def latest_actions():
    """The most recent `actions` list across any status/report entry."""
    for _, _, body in reversed(entries):
        try:
            j = json.loads(body)
            if isinstance(j, dict) and j.get("actions"):
                return j["actions"]
        except Exception:
            continue
    return None


def last_action_html():
    """One-line 'last action' ticker for the Now-doing hero."""
    actions = latest_actions()
    if not actions:
        return ""
    last = actions[-1] if isinstance(actions[-1], dict) else None
    if not last or not last.get("text"):
        return ""
    text = last["text"]
    age = ""
    ts = last.get("ts")
    if ts:
        try:
            age = " · %ds ago" % max(0, int(time.time()) - int(ts))
        except (TypeError, ValueError):
            pass
    return ("<div class='last-action'><b>last action</b>%s · %s</div>" % (age, esc(text)))


def _action_chips(actions):
    """Small stage chips derived from an album's actions (moves / nfo / art /
    lyrics / acoustic / lidarr / audiomuse)."""
    if not actions:
        return ""
    text = " ".join(
        (a.get("text", "") for a in actions if isinstance(a, dict) and a.get("text"))
    ).lower()
    chips = []
    if "moved" in text or "would move" in text:
        chips.append("<span class='chip'>moves</span>")
    if "album.nfo" in text:
        chips.append("<span class='chip'>nfo</span>")
    if "artwork" in text or "cover.jpg" in text:
        chips.append("<span class='chip'>art</span>")
    if "lyrics" in text:
        chips.append("<span class='chip'>lyrics</span>")
    if "acoustic" in text:
        chips.append("<span class='chip'>acoustic</span>")
    if "lidarr" in text:
        chips.append("<span class='chip'>lidarr</span>")
    if "audiomuse" in text:
        chips.append("<span class='chip'>audiomuse</span>")
    return ("<span class='e-chips'>%s</span>" % "".join(chips)) if chips else ""


def actions_html(limit=200):
    """THE transparency view: every distinct album plan ever reported, newest
    first, with each file move's full before -> after path. Scrollable, complete,
    so a dry run shows exactly what an apply run would do to the collection."""
    seen = set()
    items = []
    # Bound the scan to the most recent entries; the plugin appends oldest ->
    # newest and we want newest plans first, so scanning the newest slice is
    # both correct and fast no matter how many events have accumulated.
    for _, _, body in reversed(entries[-5000:]):
        try:
            j = json.loads(body)
            if not isinstance(j, dict) or not j.get("plans"):
                continue
        except Exception:
            continue
        dry = j.get("mode", "") != "apply"
        entry_actions = j.get("actions") or []
        for p in j.get("plans"):
            if not isinstance(p, dict):
                continue
            target = p.get("target", "")
            if not target or target in seen:
                continue
            seen.add(target)
            items.append((p, dry, entry_actions))
            if len(items) >= limit:
                break
        if len(items) >= limit:
            break
    if not items:
        return ("<div class='note'>No plans reported yet - as soon as a run plans "
                "its albums, every file move (before &rarr; after) appears here, "
                "scrollable and complete.</div>")
    kind_label = {"soundtrack": "Soundtrack", "various": "Various", "singles": "Single/Incomplete", "normal": "Album"}
    total_moves = 0
    out = "<div class='actlist'>"
    for p, dry, entry_actions in items:
        kind = kind_label.get(p.get("kind", ""), p.get("kind", "?"))
        album = p.get("album", "") or ""
        artist = p.get("albumArtist", "") or ""
        target = p.get("target", "")
        year = p.get("year")
        moves = p.get("moves") or []
        total_moves += len(moves)
        tag = "<span class='tag wait'>DRY RUN</span>" if dry else "<span class='tag ok'>APPLIED</span>"
        out += "<div class='act'><div class='act-top'>%s <span class='plan-k'>%s</span>" % (tag, esc(kind))
        if artist:
            out += "<span class='plan-a'>%s</span>" % esc(artist)
        out += "<span class='plan-t'>%s</span>" % esc(album or target)
        if year:
            out += " <span class='dim'>%s</span>" % esc(str(year))
        out += "</div>"
        out += _action_chips(entry_actions)
        if target:
            out += "<div class='dim act-target'>target &rarr; /%s</div>" % esc(target)
        if moves:
            out += "<div class='moves'>"
            for m in moves:
                if isinstance(m, dict):
                    out += ("<div class='move'><span class='mv-f'>%s</span>"
                            " &rarr; <span class='mv-t'>%s</span></div>"
                            % (esc(m.get("from", "")), esc(m.get("to", ""))))
            out += "</div>"
        d = p.get("duplicates", 0)
        fl = p.get("fillers", 0)
        if d or fl:
            out += "<div class='dim'>duplicates: %d, fillers: %d</div>" % (d, fl)
        out += "</div>"
    out += "</div>"
    header = ("<div class='ig-sum'><b>%d</b> album plan(s), <b>%d</b> file move(s) - "
              "newest first. Every move shows its full before &rarr; after path."
              % (len(items), total_moves))
    return header + out


def pipeline_html(phase, dry):
    """Horizontal 8-step pipeline stepper reflecting every real organizer phase:
    Walk -> Index -> Verify -> Group -> Move -> Enrich -> Cleanup -> Stats."""
    steps = [
        ("Walk", "walk"),
        ("Index", "index"),
        ("Verify", "verify"),
        ("Group", "group"),
        ("Preview" if dry else "Move", "move"),
        ("Enrich", "enrich"),
        ("Cleanup", "cleanup"),
        ("Stats", "stats"),
    ]
    idx = {
        "walk": 0, "scan": 0,
        "index": 1,
        "verify": 2,
        "group": 3,
        "plan": 4, "plan_move": 4, "apply": 4,
        "enrich": 5, "plan_enrich": 5, "meta_refresh": 5,
        "cleanup": 6,
        "stats": 7,
    }.get(phase)
    if idx is None:
        return ""
    out = "<div class='pipe'>"
    for i, (label, _key) in enumerate(steps):
        cls = "done" if i < idx else ("cur" if i == idx else "")
        out += "<div class='step %s'><span class='dot'></span>%s</div>" % (cls, label)
    out += "</div>"
    return out


def _fmt_ms(ms):
    try:
        s = int(ms) // 1000
        return "%d:%02d" % (s // 60, s % 60)
    except (TypeError, ValueError):
        return "0:00"


def now_panel(j):
    """The 'Current activity' hero: a plain-English line about the current action, a
    pipeline stepper, run/batch chips, rollback info, warnings and the per-library
    counts. This is the at-a-glance answer to 'what is it doing to my files?'."""
    if not j:
        return ("<div class='card now'><h2>Live status</h2>"
                "<div class='note'>Waiting for the plugin to report&hellip;</div></div>")
    mode = j.get("mode", "")
    dry = mode != "apply"
    phase = j.get("phase", "")
    # scan.verify_total is rewritten to the shrinking remainder on every batch
    # send - keep the high-water mark (the pass's real total) instead. Reset
    # whenever verify isn't the active phase so the next pass re-seeds.
    if phase != "verify":
        _VERIFY_TOTAL[0] = 0

    # Big state pill.
    if j.get("rollbackOfRun"):
        state, sc = "Rolling back", "run"
    elif j.get("inProgress"):
        state, sc = "Working", "run"
    elif j.get("deferredUntilIdle"):
        state, sc = "Waiting for idle", "wait"
    elif j.get("metaSkipped"):
        state, sc = "Skipped", "warn"
    else:
        state, sc = "Idle", "ok"

    # Plain-English current action + real per-phase numbers. The payload never
    # carries a total, so phase totals/counts come from the plugin's KV store.
    now = "Idle - waiting for the next scheduled run."
    prog = None  # (current, total, percent) -> determinate progress bar
    if j.get("metaSkipped"):
        now = ("Run skipped - <b>%s</b> is offline, so required metadata is unavailable. "
               "Retrying later instead of organizing on missing data.") % esc(j["metaSkipped"])
    elif phase == "scan":
        now = "Scanning the library - <b>%s</b> files indexed so far (this chunk: <b>%s</b>)." % (
            int(j.get("filesScanned", 0)), int(j.get("chunkSize", 0)))
        cf = j.get("currentFile")
        if cf:
            now += "<br>Currently reading: <span class='now-file'>%s</span>" % esc(cf)
    elif phase == "index":
        lib = ((j.get("libraries") or [{}])[0]).get("id", 2)
        cur = kv_get_int("scan.index_cursor.%s" % lib)
        total = kv_get_int("scan.index_total.%s" % lib)
        now = "Indexing files into the search/matching index&hellip;"
        if cur is not None and total:
            pct = min(100, int(cur * 100 / total))
            prog = (cur, total, pct)
            now = "Indexing files for search and matching - <b>%s</b> / <b>%s</b> files (%d%%)." % (
                "{:,}".format(cur), "{:,}".format(total), pct)
            eta = _phase_eta("index", cur, total)
            if eta:
                now += " ETA about <b>%s</b>." % _fmt_secs(eta)
        cf = j.get("currentFile")
        if cf and "complete" not in cf:
            now += "<br>Last file: <span class='now-file'>%s</span>" % esc(cf)
    elif phase == "verify":
        now = "Verifying track identities (MusicBrainz / ISRC / AcoustID)&hellip;"
        lib = ((j.get("libraries") or [{}])[0]).get("id", 2)
        if _VERIFY_TOTAL[0] == 0:
            _VERIFY_TOTAL[0] = _seed_verify_total()
        read = kv_get_int("scan.verify_total.%s" % lib)
        if read:
            _VERIFY_TOTAL[0] = max(_VERIFY_TOTAL[0], read)
        total = _VERIFY_TOTAL[0] or None
        rem = kv_get_json("scan.unverified.%s" % lib)
        if total and isinstance(rem, list):
            done = max(0, total - len(rem))
            pct = min(100, int(done * 100 / total))
            prog = (done, total, pct)
            now = "Verifying track identities - <b>%s</b> / <b>%s</b> files (%d%%), <b>%s</b> left." % (
                "{:,}".format(done), "{:,}".format(total), pct, "{:,}".format(len(rem)))
            eta = _phase_eta("verify", done, total)
            if eta:
                now += " ETA about <b>%s</b>." % _fmt_secs(eta)
        cf = j.get("currentFile")
        if cf and "complete" not in cf:
            now += "<br>Currently: <span class='now-file'>%s</span>" % esc(cf)
    elif phase == "group":
        now = "Grouping files into albums by their metadata&hellip;"
        gs = _group_stats(((j.get("libraries") or [{}])[0]).get("id", 2))
        if gs:
            total, remaining = gs
            done = max(0, total - remaining)
            pct = min(100, int(done * 100 / total)) if total else 0
            prog = (done, total, pct)
            now = "Grouping files into albums - <b>%s</b> of <b>%s</b> files grouped (%d%%)." % (
                "{:,}".format(done), "{:,}".format(total), pct)
    elif phase == "plan" or j.get("plans"):
        libs = j.get("libraries") or []
        am = sum(int(l.get("albumsToMove", 0)) for l in libs)
        fm = sum(int(l.get("fileMoves", 0)) for l in libs)
        if dry:
            now = "Dry-run preview - <b>%s</b> album(s) would change with <b>%s</b> file move(s). Nothing is written." % (am, fm)
        else:
            now = "Applying changes - <b>%s</b> album(s), <b>%s</b> file move(s)." % (am, fm)
    elif phase == "enrich":
        now = "Enriching metadata - artwork, lyrics, genre, NFO sidecars, ratings&hellip;"
    elif phase == "cleanup":
        now = "Removing empty folders left behind by moves&hellip;"
    elif phase == "stats":
        now = ("Playback stats - <b>%s</b> plays, <b>%s</b> skips, <b>%s</b> top picks, "
               "<b>%s</b> skip-heavy limited, <b>%s</b> rating(s) published.") % (
            int(j.get("plays", 0)), int(j.get("skips", 0)), int(j.get("topPicks", 0)),
            int(j.get("filtered", 0)), int(j.get("ratings", 0)))
    if prog is None and isinstance(j.get("batch"), dict) and j["batch"].get("total"):
        cur = int(j["batch"].get("index", 0)) + 1
        total = int(j["batch"]["total"])
        prog = (cur, total, min(100, int(cur * 100 / total)))
    if j.get("deferredUntilIdle"):
        now = "Run deferred because playback is active - retrying automatically."
    if j.get("rollbackOfRun"):
        now = "Rolling back run <b>%s</b> - restoring files, folders and album.nfo from backup." % esc(j.get("rollbackOfRun"))

    batch = ""
    b = j.get("batch")
    if isinstance(b, dict) and b.get("total"):
        batch = "<span class='tag'>batch %d/%d</span>" % (int(b.get("index", 0)) + 1, int(b["total"]))
    run = ""
    if j.get("runId"):
        run = "<span class='tag mode'>run %s</span>" % esc(j["runId"])
    if j.get("rollbackOfRun"):
        run += "<span class='tag'>rollback</span>"

    html = "<div class='card now'><h2>Current activity <span class='meta'>%s</span></h2>" % (
        esc(datetime.now().strftime("%H:%M:%S")))
    html += "<div class='now-top'><span class='pill %s'>%s</span><span class='now-line'>%s</span> %s %s</div>" % (
        sc, state, now, batch, run)
    html += last_action_html()
    phase_desc = {
        "walk": "Discovering audio files across library folders.",
        "scan": "Discovering audio files across library folders.",
        "index": "Reading tags and building the matching index.",
        "verify": "Fingerprinting tracks via AcoustID to confirm MusicBrainz identity before moving.",
        "group": "Grouping verified tracks into complete albums, soundtracks, VA, and singles.",
        "plan": "Planning folder/file renames and routing duplicates.",
        "plan_move": "Moving albums into target schemas and updating sidecars.",
        "apply": "Moving albums into target schemas and updating sidecars.",
        "enrich": "Writing MBIDs, ReplayGain, artwork, lyrics, genres, moods, and NFOs.",
        "plan_enrich": "Writing MBIDs, ReplayGain, artwork, lyrics, genres, moods, and NFOs.",
        "meta_refresh": "Refreshing metadata, artwork, lyrics, and NFO sidecars.",
        "cleanup": "Merging sidecar twins and removing empty no-audio folders.",
        "stats": "Observing playback stats, syncing ratings, and updating proxy filter weights.",
    }.get(phase, "")
    if phase_desc:
        html += "<div class='phase-desc'>%s</div>" % esc(phase_desc)
    html += pipeline_html(phase, dry)
    if prog:
        html += "<div class='bar f'><i style='width:%d%%;background:linear-gradient(90deg,#22d3ee,#22c55e)'></i></div>" % prog[2]
    tasks = j.get("tasks")
    if isinstance(tasks, list) and tasks:
        mini = []
        for t in tasks:
            if not isinstance(t, dict):
                continue
            msg = str(t.get("message") or "").strip()
            st = str(t.get("state") or "")
            if not msg and st != "running":
                continue
            first_line = msg.splitlines()[0][:110] if msg else "running..."
            ts_s = _fmt_ts(t.get("ts"))
            kind_s = str(t.get("kind") or "?")
            lib_id = t.get("libraryId")
            lib_badge = ("<span class='lib-b'>L%s</span>" % esc(lib_id)) if lib_id else ""
            scls = "run" if st == "running" else ("ok" if st == "done" else "bad")
            mini.append(
                "<div class='mt-row'><span class='mt-ts'>%s</span>"
                "<span class='tag %s'>%s</span>%s"
                "<span class='mt-msg'>%s</span></div>"
                % (esc(ts_s), scls, esc(kind_s), lib_badge, esc(first_line))
            )
            if len(mini) >= 5:
                break
        if mini:
            html += "<div class='mini-tl'><div class='mini-tl-h'>Recent background tasks</div>%s</div>" % "".join(mini)
    if j.get("runId") and not j.get("rollbackOfRun"):
        html += ("<div class='rollback'>Undo this run? Set <b>rollbackRunId</b> = "
                 "<code>%s</code> in the plugin settings, then run a pass. Files, folders and "
                 "album.nfo are restored from backup. Every run and its contents is listed "
                 "under <a href='#rollback'>Rollback history</a> below.</div>") % esc(j["runId"])
    warns = j.get("warnings")
    if isinstance(warns, list) and warns:
        html += ("<div class='warn'><b>Configuration &amp; connectivity warnings:</b><ul>%s</ul></div>"
                 % "".join("<li>%s</li>" % esc(str(w)) for w in warns))
    if j.get("feedback"):
        html += "<div class='feedback'>%s</div>" % esc(j["feedback"])
    libs = j.get("libraries")
    if isinstance(libs, list) and libs:
        html += ("<table><tr><th>Library</th><th>Albums found</th><th>To move</th>"
                 "<th>File moves</th><th>Kept</th><th>Skipped</th><th>Dupes</th></tr>")
        for lib in libs:
            html += ("<tr><td>%s <span class='dim'>(id %s)</span></td><td>%s</td><td><b>%s</b></td>"
                     "<td>%s</td><td>%s</td><td>%s</td><td>%s</td></tr>") % (
                esc(lib.get("name", "")), lib.get("id", ""), lib.get("albumsFound", 0),
                lib.get("albumsToMove", 0), lib.get("fileMoves", 0), lib.get("kept", 0),
                lib.get("skipped", 0), lib.get("duplicates", 0))
        html += "</table>"
        html += "<div class='totals'>Total to move: <b>%s</b> &middot; file moves: <b>%s</b></div>" % (
            j.get("totalAlbumsToMove", 0), j.get("totalFileMoves", 0))
    html += "</div>"
    return html


def entry_summary(body):
    try:
        j = json.loads(body)
        if not isinstance(j, dict) or "mode" not in j:
            return None
    except Exception:
        return None
    parts = [j.get("mode", "")]
    b = j.get("batch")
    if isinstance(b, dict) and b.get("total"):
        parts.append("batch %d/%d" % (int(b.get("index", 0)) + 1, int(b["total"])))
    if j.get("deferredUntilIdle"):
        parts.append("deferred (idle)")
    libs = j.get("libraries")
    if isinstance(libs, list) and libs:
        parts.append("%s to move" % libs[0].get("albumsToMove", 0))
        parts.append("%s file moves" % libs[0].get("fileMoves", 0))
    return " | ".join(parts)


def current_mode():
    """Latest mode the plugin reported (dryRun / apply), so text-only entries
    can be labelled correctly."""
    for _, _, body in reversed(entries):
        try:
            j = json.loads(body)
            if isinstance(j, dict) and j.get("mode"):
                return j["mode"]
        except Exception:
            continue
    return None


def mode_chip(mode):
    return "<span class='tag ok'>APPLY</span>" if mode == "apply" else "<span class='tag wait'>DRY RUN</span>"


def plans_html(plans):
    """Structured album plans: kind, artist/album, target folder, every move."""
    if not plans:
        return ""
    kind_label = {"soundtrack": "Soundtrack", "various": "Various", "singles": "Single/Incomplete", "normal": "Album"}
    out = "<div class='plans'><b>Albums in this batch:</b>"
    for p in plans:
        if not isinstance(p, dict):
            continue
        kind = kind_label.get(p.get("kind", ""), p.get("kind", "?"))
        target = p.get("target", "") or ""
        album = p.get("album", "") or ""
        artist = p.get("albumArtist", "") or ""
        year = p.get("year")
        title = album or artist or target or "?"
        out += "<div class='plan'><span class='plan-k'>%s</span>" % esc(kind)
        if artist:
            out += "<span class='plan-a'>%s</span>" % esc(artist)
        out += "<span class='plan-t'>%s</span>" % esc(title)
        if year:
            out += " <span class='dim'>%s</span>" % esc(str(year))
        if target:
            out += " <span class='dim'>target /%s</span>" % esc(target)
        mv = p.get("moves") or []
        if mv:
            out += "<div class='moves'>"
            for m in mv:
                if not isinstance(m, dict):
                    continue
                out += ("<div class='move'><span class='mv-f'>%s</span>"
                        " &rarr; <span class='mv-t'>/%s</span></div>"
                        % (esc(m.get("from", "")), esc(m.get("to", ""))))
            out += "</div>"
        if not mv:
            out += "<div class='dim'>no file moves</div>"
        d = p.get("duplicates", 0)
        fl = p.get("fillers", 0)
        if d or fl:
            out += "<div class='dim'>%s</div>" % esc("duplicates: %d, fillers: %d" % (d, fl))
        out += "</div>"
    out += "</div>"
    return out


def recent_actions_html(limit=25):
    """Compact feed of the most recent discrete actions across all runs,
    newest first (memory + webhook.log only - no extra persistence)."""
    items = []
    for _, _, body in reversed(entries[-5000:]):
        try:
            j = json.loads(body)
        except Exception:
            continue
        if not isinstance(j, dict) or not j.get("actions"):
            continue
        dry = j.get("mode", "") != "apply"
        for a in reversed(j.get("actions")):
            if isinstance(a, dict) and a.get("text"):
                items.append((a.get("ts"), a["text"], dry))
        if len(items) >= limit:
            break
    items = items[:limit]
    if not items:
        return "<div class='note'>No actions recorded yet - moves, nfo, art, lyrics and acoustic writes appear here as they happen.</div>"
    rows = ""
    for ts, text, dry in items:
        chip = "<span class='chip wait'>DRY RUN</span>" if dry else "<span class='chip ok'>APPLY</span>"
        rows += ("<div class='ra'><span class='ts'>%s</span>%s <span class='ra-text'>%s</span></div>"
                 % (_fmt_ts(ts), chip, esc(text)))
    return "<div class='ralist'>%s</div>" % rows


def activity_entry(ts, path, body, fallback_mode):
    """One Activity row, rendered richly: mode chip (DRY RUN/APPLY on every
    entry), phase/batch/run chips, structured album plans with old->new paths,
    warnings, and the raw payload behind a fold."""
    issue = None
    chips = []
    detail = ""
    summary = None
    try:
        j = json.loads(body)
        if not isinstance(j, dict):
            j = None
    except Exception:
        j = None

    if j and "mode" in j:
        mode = j.get("mode", "")
        chips.append(mode_chip(mode))
        b = j.get("batch")
        if isinstance(b, dict) and b.get("total"):
            chips.append("<span class='chip'>batch %d/%d</span>" % (int(b.get("index", 0)) + 1, int(b["total"])))
        if j.get("deferredUntilIdle"):
            chips.append("<span class='chip wait'>deferred - waiting for idle</span>")
        if j.get("metaSkipped"):
            chips.append("<span class='chip wait'>skipped - %s offline</span>" % esc(j["metaSkipped"]))
        if j.get("phase"):
            chips.append("<span class='chip'>%s</span>" % esc(str(j["phase"]).upper()))
        if j.get("runId"):
            chips.append("<span class='chip'>run %s</span>" % esc(j["runId"]))
        if j.get("rollbackOfRun"):
            chips.append("<span class='chip'>rollback of %s</span>" % esc(j["rollbackOfRun"]))
        bad = [i.get("name", "?") for i in (j.get("integrations") or [])
               if i.get("state") in ("unreachable", "authFailed")]
        warns = j.get("warnings") or []
        if bad:
            issue = "ISSUES: " + ", ".join(map(str, bad))
        elif warns:
            issue = "WARNINGS: %d" % len(warns)
        libs = j.get("libraries")
        if isinstance(libs, list) and libs and isinstance(libs[0], dict):
            l = libs[0]
            summary = "%s album(s) found, %s to move, %s file moves, %s duplicate(s)" % (
                l.get("albumsFound", 0), l.get("albumsToMove", 0),
                l.get("fileMoves", 0), l.get("duplicates", 0))
        plans = j.get("plans")
        if isinstance(plans, list) and plans:
            detail += plans_html(plans)
        if j.get("kind") == "report" and j.get("text"):
            txt = j["text"]
            if len(txt) > 8000:
                txt = txt[:8000] + "\n... (truncated for dashboard speed)"
            detail += "<details open><summary>report text</summary><pre>%s</pre></details>" % esc(txt)
        elif j.get("feedback"):
            detail += "<div class='feedback'>%s</div>" % esc(j["feedback"])
        if warns:
            detail += ("<div class='warn'><b>Warnings:</b><ul>%s</ul></div>"
                       % "".join("<li>%s</li>" % esc(str(w)) for w in warns))
        # Journal-style summary instead of raw JSON dump
        journal = []
        if j.get("runId"):
            journal.append("run %s" % esc(j["runId"]))
        if j.get("phase"):
            journal.append("phase: %s" % esc(j["phase"]))
        if j.get("batch"):
            b = j["batch"]
            if isinstance(b, dict) and b.get("total"):
                journal.append("batch %d/%d" % (int(b.get("index", 0)) + 1, int(b["total"])))
        if j.get("totalAlbumsToMove"):
            journal.append("%s album(s) to move" % j["totalAlbumsToMove"])
        if j.get("totalFileMoves"):
            journal.append("%s file move(s)" % j["totalFileMoves"])
        if j.get("plans"):
            journal.append("%s plan(s)" % len(j["plans"]))
        if j.get("actions"):
            journal.append("%s action(s)" % len(j["actions"]))
        if journal:
            detail += "<div class='dim journal'>%s</div>" % " &middot; ".join(journal)
        raw_body = body if len(body) <= 4000 else body[:4000] + "\n... (truncated)"
        detail += "<details><summary>raw</summary><pre>%s</pre></details>" % esc(raw_body)
    else:
        # Plain text / legacy report: label it with the latest known mode.
        if fallback_mode == "dryRun":
            chips.append("<span class='chip wait'>DRY RUN</span>")
        summary = entry_summary(body) or "report/log"
        raw_body = body if len(body) <= 4000 else body[:4000] + "\n... (truncated)"
        detail = "<details open><summary>report / log</summary><pre>%s</pre></details>" % esc(raw_body)

    kind_tag = "issue" if issue else ("plan" if (j and (j.get("plans") or j.get("phase") in ("plan", "plan_move", "apply"))) else ("stats" if (j and j.get("phase") == "stats") else "other"))
    cls = " class='e issue'" if issue else " class='e'"
    chips_html = ("<span class='e-chips'>%s</span>" % "".join(chips)) if chips else ""
    html = ("<div%s data-kind='%s'><span class='ts'>%s</span> <span class='m'>POST</span> "
            "<span class='p'>%s</span>%s") % (cls, kind_tag, ts, esc(path), chips_html)
    if issue:
        html += "<span class='chip issue'>%s</span>" % esc(issue)
    if summary:
        html += "<div class='sum'>%s</div>" % esc(summary)
    html += detail + "</div>"
    return html


class Handler(http.server.BaseHTTPRequestHandler):
    def _send_sec_headers(self):
        self.send_header("X-Content-Type-Options", "nosniff")
        self.send_header("X-Frame-Options", "DENY")
        self.send_header("Referrer-Policy", "no-referrer")

    def _authorized(self):
        if not WEBHOOK_TOKEN:
            return True
        tok = self.headers.get("X-Token", "").strip()
        if not tok:
            auth = self.headers.get("Authorization", "").strip()
            if auth.lower().startswith("bearer "):
                tok = auth[7:].strip()
        return bool(tok) and hmac.compare_digest(tok, WEBHOOK_TOKEN)

    def _send(self, code, data):
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self._send_sec_headers()
        body = json.dumps(data).encode()
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self._wfile_write(body)

    def _read_body(self):
        try:
            n = int(self.headers.get("Content-Length", 0))
        except ValueError:
            n = 0
        if n < 0 or n > MAX_BODY_BYTES:
            return None
        return self.rfile.read(n).decode("utf-8", "replace") if n > 0 else ""

    def do_POST(self):
        self._t0 = time.time()
        if not self._authorized():
            self._send(401, {"ok": False, "error": "unauthorized"})
            return
        body = self._read_body()
        if body is None:
            self._send(413, {"ok": False, "error": "request too large"})
            return
        ts = datetime.now().strftime("%Y-%m-%d %H:%M:%S")
        # Automatic backups ride along on plugin status posts (cheap checks;
        # the backup itself runs in a background thread). The UI restore
        # trigger rides the same posts + sidecar heartbeats (fires even while
        # the plugin is disabled).
        maybe_backup()
        maybe_restore()
        # Internet radio: add a station directly to Navidrome radio table.
        if self.path.rstrip("/").endswith("/radio-add"):
            log.info("radio-add: handler entered, body=%d bytes", len(body))
            try:
                data = json.loads(body) if body else {}
                stations = data.get("stations") or []
                if not stations:
                    log.warning("radio-add: no stations in request body")
                    self.send_response(400); self.send_header("Content-Length", "0"); self.end_headers()
                    return
                s = stations[0]
                name = s.get("name", "")
                url = s.get("url", "")
                homepage = s.get("homepage", "")
                if not name or not url:
                    log.warning("radio-add: missing name or url")
                    self.send_response(400); self.send_header("Content-Length", "0"); self.end_headers()
                    return
                log.info("radio-add: adding %s", name)
                added, skipped, errors = radio_add_stations([{"name": name, "url": url, "homepage": homepage}])
                log.info("radio-add: added=%d skipped=%d errors=%s", added, skipped, errors)
            except Exception as e:
                log.exception("radio-add failed")
                self._send(502, {"ok": False, "error": str(e)})
                return
            # Return ok:false when errors occurred so JS can show them
            ok = added > 0 and not errors
            self._send(200, {"ok": ok, "added": added, "skipped": skipped, "errors": errors})
            return
        if self.path.rstrip("/").endswith("/radio-remove"):
            try:
                req = json.loads(body) if body else {}
                name = req.get("name", "")
                url = req.get("url", "")
                if not name and not url:
                    self._send(400, {"ok": False, "error": "name or url required"})
                    return
                conn = radio_db_connect()
                cur = conn.cursor()
                cur.execute("DELETE FROM radio WHERE name = ? OR stream_url = ?", (name, url))
                deleted = cur.rowcount
                conn.commit()
                conn.close()
                log.info("radio-remove: deleted %d station(s) name='%s'", deleted, name)
                self._send(200, {"ok": True, "deleted": deleted})
            except Exception as e:
                log.exception("radio-remove failed")
                self._send(502, {"ok": False, "error": str(e)})
            return
        if self.path.rstrip("/").endswith("/radio-rename"):
            try:
                req = json.loads(body) if body else {}
                old_name = req.get("old_name", "")
                new_name = req.get("new_name", "")
                url = req.get("url", "")
                if not old_name or not new_name:
                    self._send(400, {"ok": False, "error": "old_name and new_name required"})
                    return
                conn = radio_db_connect()
                cur = conn.cursor()
                ts = datetime.now(timezone.utc).strftime("%Y-%m-%d %H:%M:%S.%f")
                if url:
                    cur.execute("UPDATE radio SET name = ?, updated_at = ? WHERE name = ? OR stream_url = ?",
                                (new_name, ts, old_name, url))
                else:
                    cur.execute("UPDATE radio SET name = ?, updated_at = ? WHERE name = ?",
                                (new_name, ts, old_name))
                updated = cur.rowcount
                conn.commit()
                conn.close()
                log.info("radio-rename: %d station(s) '%s' -> '%s'", updated, old_name, new_name)
                self._send(200, {"ok": True, "updated": updated})
            except Exception as e:
                log.exception("radio-rename failed")
                self._send(502, {"ok": False, "error": str(e)})
            return
        # Force rescan: record a signal entry; the plugin's next
        # /force-rescan-check poll returns and clears it. (Posting locally
        # instead of forwarding - WEBHOOK_URL is typically unset here, which
        # made this branch a silent no-op.)
        if self.path.rstrip("/").endswith("/force-rescan"):
            try:
                entries.append((ts, "/force-rescan", json.dumps({
                    "ts": int(time.time()),
                    "forceRescan": True,
                })))
                log.info("force-rescan signal posted")
                self._send(200, {"ok": True, "message": "rescan signal posted"})
            except Exception as e:
                log.exception("force-rescan failed")
                self._send(500, {"ok": False, "error": str(e)})
            return
        if self.path.rstrip("/").endswith("/backup-now"):
            with _backup_mod._BACKUP_LOCK:
                if _backup_mod._BACKUP_STATE["running"] or _backup_mod._RESTORE_STATE["running"]:
                    self._send(409, {"ok": False, "error": "backup or restore already running"})
                    return
                _backup_mod._BACKUP_STATE["running"] = True
            def _bg_backup():
                try:
                    run_backup()
                except Exception as e:
                    log.error("manual backup failed: %s", e)
                finally:
                    with _backup_mod._BACKUP_LOCK:
                        _backup_mod._BACKUP_STATE["running"] = False
            threading.Thread(target=_bg_backup, daemon=True).start()
            self._send(200, {"ok": True, "message": "backup started"})
            return
        if self.path.rstrip("/").endswith("/restore-now"):
            try:
                req = json.loads(body) if body else {}
                zpath = str(req.get("path") or "").strip()
                if not valid_restore_path(zpath) or not os.path.isfile(zpath):
                    self._send(400, {"ok": False, "error": "invalid backup zip path"})
                    return
                with _backup_mod._BACKUP_LOCK:
                    if _backup_mod._BACKUP_STATE["running"] or _backup_mod._RESTORE_STATE["running"]:
                        self._send(409, {"ok": False, "error": "backup or restore already running"})
                        return
                    _backup_mod._RESTORE_STATE["running"] = True
                def _bg_restore():
                    try:
                        info = run_restore(zpath)
                        entries.append((datetime.now(tz=timezone.utc).strftime("%Y-%m-%d %H:%M:%S"),
                                        "/restore", json.dumps({"restored": info})))
                    except Exception as e:
                        log.error("manual restore failed: %s", e)
                    finally:
                        with _backup_mod._BACKUP_LOCK:
                            _backup_mod._RESTORE_STATE["running"] = False
                threading.Thread(target=_bg_restore, daemon=True).start()
                self._send(200, {"ok": True, "message": "restore started"})
            except Exception as e:
                self._send(500, {"ok": False, "error": str(e)})
            return
        # Starred pull: the plugin POSTs a Subsonic getStarred2 JSON response
        # and the webhook resolves each song's path via getSong, then returns
        # the mapped list. This avoids the WASM module making hundreds of
        # sequential HTTP calls (which blow the 30s WASM deadline).
        if self.path.rstrip("/").endswith("/starred/pull"):
            try:
                req = json.loads(body) if body else {}
                songs = req.get("songs", [])
                user = req.get("user", "")
                base_url = req.get("baseUrl", "")
                password = req.get("password", "")
                # Store credentials for background thread
                if user and base_url and password:
                    _starred_credentials.update({
                        "user": user,
                        "baseUrl": base_url,
                        "password": password,
                    })
                    # Trigger immediate pull in background
                    threading.Thread(target=_do_starred_pull, daemon=True).start()
                # Return cached data if available
                if os.path.exists(STARRED_CACHE_PATH):
                    with open(STARRED_CACHE_PATH, "r", encoding="utf-8") as f:
                        cached = json.load(f)
                    self._send(200, {"ok": True, "resolved": cached.get("songs", []),
                                     "count": cached.get("count", 0), "cached": True})
                else:
                    self._send(200, {"ok": True, "resolved": [], "count": 0, "cached": False,
                                     "note": "cache not ready yet, will be available on next call"})
            except Exception as e:
                self._send(502, {"ok": False, "error": str(e)})
            return
        # Playlist: save / delete / list / deploy preset
        if self.path.rstrip("/").endswith("/playlist-save"):
            try:
                # ponytail: body was already consumed by _read_body() above;
                # reading self.rfile again blocks until the socket times out.
                req = json.loads(body) if body else {}
                ok, filename, err = save_playlist(
                    req.get("name", ""),
                    req.get("comment", ""),
                    req.get("nsp", {}))
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                body = json.dumps({"ok": ok, "filename": filename, "error": err}).encode()
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self._wfile_write(body)
            except Exception as e:
                log.exception("playlist-save failed")
                self._send(500, {"error": str(e)})
            return
        if self.path.rstrip("/").endswith("/playlist-delete"):
            try:
                req = json.loads(body) if body else {}
                ok, err, name = delete_playlist(req.get("file", ""))
                if ok and name:
                    # Signal the plugin to drop the Navidrome playlist row too
                    # (Navidrome never deletes rows for missing .nsp files).
                    entries.append((ts, "/playlist-delete",
                                    json.dumps({"name": name}).encode()))
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                body = json.dumps({"ok": ok, "error": err}).encode()
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self._wfile_write(body)
            except Exception as e:
                log.exception("playlist-delete failed")
                self._send(500, {"error": str(e)})
            return
        # Backup restore: replace config + mysql KV from a zip the user points
        # at. Destructive, so it demands an explicit confirm token.
        if self.path.rstrip("/").endswith("/restore"):
            try:
                req = json.loads(body) if body else {}
            except Exception:
                req = {}
            if req.get("confirm") != "RESTORE":
                self._send(400, {"ok": False, "error":
                                 'confirm must be exactly "RESTORE" (this replaces all KV data)'})
                return
            zip_path = str(req.get("path") or "").strip()
            if not zip_path or not valid_restore_path(zip_path):
                self._send(400, {"ok": False, "error": "invalid backup zip path (need an absolute .zip path without ..)"})
                return
            try:
                info = run_restore(zip_path)
                entries.append((ts, "/restore", json.dumps({"restored": info})))
                self._send(200, {"ok": True, **info, "note":
                                 "disable/enable the plugin to apply config changes; "
                                 "keep the plugin disabled while restoring"})
            except Exception as e:
                log.exception("restore failed: %s", zip_path)
                self._send(502, {"ok": False, "error": str(e)})
            return
        # Sidecar heartbeat? Body is {"service": "...", "ts": ...} with no "mode".
        try:
            j = json.loads(body) if body else {}
        except Exception:
            j = {}
        if isinstance(j, dict) and j.get("service") and "mode" not in j:
            services[j["service"]] = time.time()
            log.info("heartbeat from %s", j["service"])
            self.send_response(200)
            self.send_header("Content-Length", "2")
            self.end_headers()
            self._wfile_write(b"ok")
            return
        summary = entry_summary(body) or "report/log"
        log.info("received POST %s from %s (%d bytes) - %s", self.path, self.client_address[0], len(body), summary)
        entries.append((ts, self.path, body))
        if len(entries) > MAX_ENTRIES:
            del entries[: len(entries) - MAX_ENTRIES]
        # Never crash the request on a log-file problem: create the directory if
        # needed and fall back to memory-only if it still can't be written.
        try:
            logdir = os.path.dirname(LOGFILE)
            if logdir:
                os.makedirs(logdir, exist_ok=True)
            with open(LOGFILE, "a", encoding="utf-8") as f:
                f.write("[%s] POST %s - %s\n" % (ts, self.path, body))
        except Exception as e:
            log.warning("could not write log file %s: %s", LOGFILE, e)
        self.send_response(200)
        self.send_header("Content-Length", "3")
        self.end_headers()
        self._wfile_write(b"ok\n")

    def do_GET(self):
        global last_any_request, _render_deadline
        self._t0 = time.time()
        last_any_request = time.time()
        # Bound the whole render (~3.5s): sidecar probes that run past this are
        # skipped (cached/None) so the page never blocks on unreachable services.
        _render_deadline = time.time() + 20.0
        try:
            self._render()
        finally:
            _render_deadline = 0.0

    def _render(self):
        if self.path.startswith("/health"):
            ver = ""
            try:
                ver = open(os.path.join(os.path.dirname(__file__), "VERSION")).read().strip()
            except Exception:
                pass
            data = json.dumps({
                "ok": True, "service": "nd-organizer-webhook", "port": PORT,
                "events": len(entries), "log": LOGFILE, "version": ver,
            }).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self._wfile_write(data)
            return
        # Cover art for the dashboard: content-addressed hashed files, no
        # credentials anywhere. 16-hex hash only; anything else is a 404 and the
        # card's gradient (artwork.dominant_color) shows through instead.
        if self.path.startswith("/art/"):
            h = self.path[5:].split("?")[0].lower()
            data = None
            ctype = ""
            if len(h) == 16 and all(c in "0123456789abcdef" for c in h):
                for ext, mt in (("jpg", "image/jpeg"), ("png", "image/png")):
                    p = os.path.join(ARTWORK_ROOT, "hashed", h[:2], h[2:4], h + "." + ext)
                    if os.path.isfile(p):
                        try:
                            with open(p, "rb") as f:
                                data = f.read()
                            ctype = mt
                        except Exception:
                            data = None
                        break
            if data is None and len(h) == 16 and all(c in "0123456789abcdef" for c in h):
                # Navidrome only materializes hashed files for embedded/lastfm
                # art; folder covers live only in the library. Cat them out of
                # the Navidrome container once and keep them in the hashed store
                # so every later request is a plain file read. source_path can be
                # stale (the plugin moves files after recording it), so also try
                # the album's current folder from a track path.
                try:
                    rows = db_query(
                        "SELECT ia.source_path, mf.path FROM item_artwork ia "
                        "LEFT JOIN media_file mf ON mf.album_id = ia.item_id "
                        "WHERE ia.hash=? AND ia.item_kind='al' "
                        "AND ia.image_type='primary' LIMIT 1", (h,), ttl=3600)
                except Exception:
                    rows = []
                sp = (rows[0].get("source_path") or "") if rows else ""
                fp = (rows[0].get("path") or "") if rows else ""
                cands = []
                if sp:
                    cands.append(sp)
                # media_file.path is relative to the library root; source_path
                # carries the root (/music or /unsorted) so rebuild from there.
                if fp:
                    root = ("/" + sp.split("/")[1]) if sp.startswith("/") else ""
                    fpdir = fp.rsplit("/", 1)[0] if "/" in fp else ""
                    if fp.startswith("/"):
                        dirs = [fpdir]
                    elif root and fpdir:
                        dirs = [root + "/" + fpdir]
                    else:
                        dirs = []
                    base = sp.rsplit("/", 1)[-1] if sp else "folder.jpg"
                    for d in dirs:
                        cands += [d + "/" + base, d + "/folder.jpg", d + "/cover.jpg"]
                cont = _navidrome_container()
                blob, served = None, None
                for cand in cands:
                    if not cand.startswith(("/music/", "/unsorted/")) \
                            or not cand.lower().endswith((".jpg", ".jpeg", ".png")):
                        continue
                    blob = _docker_cat(cont, cand) if cont else None
                    if blob:
                        served = cand
                        break
                if blob:
                    ext = ".png" if served.lower().endswith(".png") else ".jpg"
                    try:
                        d = os.path.join(ARTWORK_ROOT, "hashed", h[:2], h[2:4])
                        os.makedirs(d, exist_ok=True)
                        with open(os.path.join(d, h + ext), "wb") as f:
                            f.write(blob)
                    except Exception:
                        pass  # still serve this response even if we can't keep it
                    data = blob
                    ctype = "image/png" if ext == ".png" else "image/jpeg"
                    log.info("art: materialized %s from %s", h, served)
            if data is None:
                self.send_response(404)
                self.send_header("Content-Length", "0")
                self.end_headers()
                return
            self.send_response(200)
            self.send_header("Content-Type", ctype)
            self.send_header("Content-Length", str(len(data)))
            self.send_header("Cache-Control", "public, max-age=31536000, immutable")
            self.end_headers()
            self._wfile_write(data)
            return
        # Plugin polls this to check for force-rescan signal. Returns and clears
        # the signal so the plugin does a clean scan on its next pass.
        if self.path.startswith("/force-rescan-check"):
            signal = False
            for i, (ts, path, body) in enumerate(reversed(entries)):
                if path == "/force-rescan":
                    try:
                        sig = json.loads(body)
                        if sig.get("forceRescan"):
                            signal = True
                            # Remove the signal entry
                            idx = len(entries) - 1 - i
                            entries.pop(idx)
                            break
                    except Exception:
                        pass
            # Drain one pending playlist-row delete as well.
            pl_name = None
            for i, (ts, path, body) in enumerate(reversed(entries)):
                if path == "/playlist-delete":
                    try:
                        pl_name = json.loads(body).get("name")
                        entries.pop(len(entries) - 1 - i)
                        break
                    except Exception:
                        pass
            data = json.dumps({"forceRescan": signal, "playlistDelete": pl_name}).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self._wfile_write(data)
            return
        if self.path.startswith("/status"):
            data = json.dumps({
                "service": "nd-organizer-webhook",
                "ok": True,
                "uptime": int(time.time() - STARTED),
                "events": len(entries),
                "log": LOGFILE,
                "stats": {
                    "entries": len(entries),
                    "services": len(services),
                    "sidecars_known": len(SIDECAR_LOG_PORTS),
                },
            }).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self._wfile_write(data)
            return
        if self.path.startswith("/history"):
            enabled, sources, pushes, minutes = history_settings()
            counts = kv_op("history_counts") or {}
            states = {}
            for src in HISTORY_SOURCES:
                st = history_state_get(src)
                states[src] = {
                    "enabled": src in sources,
                    "backfill_done": st.get("backfill_done"),
                    "total": st.get("total"),
                    "newest": st.get("newest"),
                    "oldest": st.get("oldest"),
                    "last_pull": st.get("last_pull"),
                    "last_error": st.get("last_error"),
                    "metrics_at": st.get("metrics_at"),
                    "metrics": st.get("metrics"),
                }
            data = json.dumps({
                "ok": True,
                "enabled": enabled,
                "sources": sources,
                "push": pushes,
                "minutes": minutes,
                "counts": counts.get("counts", counts),
                "states": states,
            }).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self._wfile_write(data)
            return
        if self.path.startswith("/radio-list"):
            try:
                stations = radio_list_stations()
                data = json.dumps({"ok": True, "stations": stations}).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self._wfile_write(data)
            except Exception as e:
                log.warning("radio-list failed: %s", e)
                err = json.dumps({"ok": False, "error": str(e), "stations": []}).encode()
                self.send_response(502)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(err)))
                self.end_headers()
                self._wfile_write(err)
            return
        if self.path.startswith("/radio-lookup"):
            # AJAX: search Radio-Browser API locally and return JSON directly.
            qs = urllib.parse.parse_qs(urllib.parse.urlparse(self.path).query)
            q = (qs.get("q") or [""])[0]
            stype = (qs.get("type") or ["byname"])[0]
            limit = int((qs.get("limit") or ["20"])[0])
            try:
                results = radio_search(q, stype, limit)
                data = json.dumps({"ok": True, "results": results}).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self._wfile_write(data)
            except Exception as e:
                log.warning("radio-search failed: %s", e)
                err = json.dumps({"ok": False, "error": str(e)}).encode()
                self.send_response(502)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(err)))
                self.end_headers()
                self._wfile_write(err)
            return
        # Playlist: list all .nsp files (AJAX).
        if self.path.startswith("/playlist-list"):
            try:
                pl = list_playlists()
                data = json.dumps({"ok": True, "playlists": pl}).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self._wfile_write(data)
            except Exception as e:
                self._send(500, {"error": str(e)})
            return
        # Playlist: deploy a preset (AJAX).
        if self.path.startswith("/playlist-presets"):
            try:
                qs = urllib.parse.parse_qs(urllib.parse.urlparse(self.path).query)
                action = (qs.get("action") or [""])[0]
                name = (qs.get("name") or [""])[0]
                if action == "deploy" and name:
                    preset = next((p for p in SMART_PRESETS if p["name"] == name), None)
                    if preset:
                        ok, filename, err = save_playlist(preset["name"], preset.get("comment", ""), preset)
                        data = json.dumps({"ok": ok, "filename": filename, "error": err}).encode()
                    else:
                        data = json.dumps({"ok": False, "error": "preset not found"}).encode()
                else:
                    data = json.dumps({"ok": True, "presets": [{"name": p["name"], "comment": p["comment"]} for p in SMART_PRESETS]}).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self._wfile_write(data)
            except Exception as e:
                self._send(500, {"error": str(e)})
            return

        status_j = latest_status()
        now_html = now_panel(status_j)
        mode = current_mode()
        banner = ""
        if mode == "dryRun":
            banner = ("<div class='banner dry'><b>DRY RUN</b> - the plugin is NOT "
                      "modifying any files. Everything below shows exactly what an "
                      "apply run WOULD do. Switch the plugin mode to <b>apply</b> "
                      "to execute it (rollback data is kept for every run).</div>")
        elif mode == "apply":
            banner = ("<div class='banner on'><b>APPLY mode</b> - the plugin may "
                      "move files. Rollback data is kept for every run.</div>")
        # Sidecar checks FIRST — they're the only network calls, do them
        # before the budget is consumed by rendering other panels.
        sidecars_html = sidecar_logs_html()
        strip_html = sidecar_strip_html()
        albums_html = actions_html()
        rows = ""
        # Render only the most recent 150 entries (with raw capped at 4KB) so
        # the dashboard stays fast and lightweight on mobile devices.
        for ts, path, body in reversed(entries[-150:]):
            rows += activity_entry(ts, path, body, mode)
        if not rows:
            rows = "<div class='note'>Waiting for the plugin to POST its status/reports &hellip;</div>"

        plugin_state = "connected" if entries else "no activity yet"
        updated = datetime.now().strftime("%H:%M:%S")

        page = (PAGE
                .replace("__COUNT__", str(len(entries)))
                .replace("__PLUGIN__", plugin_state)
                .replace("__UPDATED__", updated)
                .replace("__LOG__", esc(LOGFILE))
                .replace("__MODE__", esc(mode or "unknown"))
                .replace("__BANNER__", banner)
                .replace("__KPI__", kpi_html())
                .replace("__INSIGHTS__", library_insights_html())
                .replace("__NOWCARD__", now_card_html(status_j))
                .replace("__SIDECAR_STRIP__", strip_html)
                .replace("__ADDED__", added_html())
                .replace("__PLAYED__", played_html())
                .replace("__FILTERS__", filters_html())
                .replace("__INTEGRATIONS__", integrations_html())
                .replace("__NOW__", now_html)
                .replace("__RADIO__", radio_html())
                .replace("__PLAYLISTS__", playlist_html())
                .replace("__ALBUMS__", albums_html)
                .replace("__TASKS__", tasks_html())
                .replace("__ARTISTS__", artists_html())
                .replace("__BACKUPS__", backup_html())
                .replace("__ROLLBACK__", rollback_runs_html())
                .replace("__TRAILOPEN__", "open" if (status_j or {}).get("inProgress") else "")
                .replace("__TRAIL__", processing_html())
                .replace("__SIDECARS__", sidecars_html)
                .replace("__RECENT__", recent_actions_html())
                .replace("__ROWS__", rows))
        data = page.encode("utf-8")
        self.send_response(200)
        self.send_header("Content-Type", "text/html; charset=utf-8")
        self._send_sec_headers()
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self._wfile_write(data)

    def _wfile_write(self, data):
        """Write a response body, swallowing broken-pipe/reset errors - a client
        (browser tab, heartbeat sender) that disconnects mid-response is normal
        and shouldn't dump a traceback into the logs."""
        try:
            self.wfile.write(data)
        except (BrokenPipeError, ConnectionResetError, OSError):
            pass

    def log_message(self, fmt, *args):
        # Access log with duration (was silenced): "GET / 200 (184ms)".
        msg = fmt % args
        t0 = getattr(self, "_t0", None)
        if t0:
            msg += " (%dms)" % int((time.time() - t0) * 1000)
        log.info("http %s", msg)


PAGE = """<!DOCTYPE html><html lang="en"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1, viewport-fit=cover">
<meta name="theme-color" content="#060911">
<meta name="apple-mobile-web-app-capable" content="yes">
<meta name="apple-mobile-web-app-status-bar-style" content="black-translucent">
<title>nd-organizer &middot; Music Library Studio</title>
<link rel="icon" href="https://raw.githubusercontent.com/Lunatixz/nd-organizer/main/images/icon.png">
<style>
:root{
  color-scheme:dark;
  --bg:#060911;
  --sidebar:#0b101d;
  --surface:#0f172a;
  --surface2:#162036;
  --surface3:#1c2944;
  --border:#1d2a42;
  --border2:#2a3c5c;
  --text:#f1f5f9;
  --text2:#8ea0b8;
  --text3:#5e7088;
  --accent:#22d3ee;
  --accent2:#a855f7;
  --grad:linear-gradient(135deg,#2dd4bf 0%,#22d3ee 35%,#3b82f6 68%,#a855f7 100%);
  --green:#22c55e;--green-bg:rgba(34,197,94,.12);
  --red:#f43f5e;--red-bg:rgba(244,63,94,.12);
  --yellow:#f59e0b;--yellow-bg:rgba(245,158,11,.13);
  --blue:#38bdf8;--blue-bg:rgba(56,189,248,.12);
  --purple:#a855f7;--purple-bg:rgba(168,85,247,.12);
  --radius:10px;--radius-lg:14px;--radius-xl:18px;
  --shadow:0 10px 30px rgba(0,0,0,.35);
  --side-w:236px;
}
*{box-sizing:border-box}
html,body{margin:0;padding:0;min-height:100vh}
body{
  background:
    radial-gradient(900px 420px at 8% -5%, rgba(34,211,238,.09), transparent 60%),
    radial-gradient(760px 380px at 95% 0%, rgba(168,85,247,.08), transparent 58%),
    var(--bg);
  color:var(--text);
  font:14px/1.55 -apple-system,BlinkMacSystemFont,"Segoe UI",Inter,Roboto,Helvetica,Arial,sans-serif;
  -webkit-font-smoothing:antialiased;
  overflow-x:hidden;
}
::-webkit-scrollbar{width:8px;height:8px}
::-webkit-scrollbar-track{background:transparent}
::-webkit-scrollbar-thumb{background:#23324d;border-radius:99px}
::-webkit-scrollbar-thumb:hover{background:#334a70}
a{color:var(--accent);text-decoration:none}
a:hover{text-decoration:underline}

/* App Shell */
.app{display:flex;min-height:100vh;width:100%}
.sidebar{
  position:fixed;top:0;left:0;bottom:0;width:var(--side-w);z-index:40;
  background:var(--sidebar);border-right:1px solid var(--border);
  display:flex;flex-direction:column;padding:18px 14px 14px;
}
.brand{display:flex;align-items:center;gap:10px;padding:4px 8px 16px;border-bottom:1px solid var(--border);margin-bottom:14px}
.brand img{width:30px;height:30px;border-radius:8px;box-shadow:0 4px 14px rgba(34,211,238,.25)}
.brand-txt{display:flex;flex-direction:column;min-width:0}
.brand-name{font-size:15px;font-weight:800;letter-spacing:-.2px;line-height:1.15}
.brand-sub{font-size:10px;color:var(--text3);text-transform:uppercase;letter-spacing:.7px;margin-top:2px}
.grad-text{background:var(--grad);-webkit-background-clip:text;background-clip:text;color:transparent}
.nav-grp{font-size:10px;font-weight:700;text-transform:uppercase;letter-spacing:.8px;color:var(--text3);padding:10px 10px 6px}
.snav{display:flex;flex-direction:column;gap:3px}
.snav button{
  display:flex;align-items:center;gap:10px;width:100%;border:0;background:transparent;
  color:var(--text2);padding:9px 11px;border-radius:var(--radius);font:600 13px/1.2 inherit;
  cursor:pointer;text-align:left;transition:background .15s,color .15s;
}
.snav button svg{width:17px;height:17px;stroke:currentColor;fill:none;stroke-width:1.9;stroke-linecap:round;stroke-linejoin:round;flex-shrink:0;opacity:.85}
.snav button:hover{background:rgba(255,255,255,.04);color:var(--text)}
.snav button.active{
  background:linear-gradient(90deg,rgba(34,211,238,.16),rgba(168,85,247,.08));
  color:#e0f7ff;box-shadow:inset 2px 0 0 var(--accent);
}
.snav button.active svg{color:var(--accent);opacity:1}
.side-foot{
  margin-top:auto;padding-top:12px;border-top:1px solid var(--border);
  font-size:11px;color:var(--text2);display:flex;flex-direction:column;gap:8px;
}
.side-status{
  display:flex;align-items:center;gap:8px;background:var(--surface);
  border:1px solid var(--border);border-radius:var(--radius);padding:8px 10px;
}
.side-dot{width:8px;height:8px;border-radius:50%;background:var(--green);box-shadow:0 0 0 3px rgba(34,197,94,.18);flex-shrink:0}
.side-meta{min-width:0;line-height:1.3}
.side-meta b{display:block;color:var(--text);font-size:11px;overflow:hidden;text-overflow:ellipsis;white-space:nowrap}
.side-meta span{color:var(--text3);font-size:10px}
.all-toggle{
  width:100%;background:transparent;border:1px solid var(--border);border-radius:var(--radius);
  color:var(--text2);padding:6px 10px;font:600 11px inherit;cursor:pointer;transition:all .15s;
}
.all-toggle:hover,.all-toggle.active{border-color:var(--accent);color:var(--accent);background:var(--blue-bg)}

/* Main Workspace */
.main{margin-left:var(--side-w);flex:1;min-width:0;display:flex;flex-direction:column}
header.topbar{
  position:sticky;top:0;z-index:30;
  display:flex;align-items:center;justify-content:space-between;gap:12px;flex-wrap:wrap;
  padding:12px 26px;background:rgba(6,9,17,.82);
  backdrop-filter:blur(14px);-webkit-backdrop-filter:blur(14px);
  border-bottom:1px solid var(--border);
}
.tb-left{display:flex;align-items:center;gap:12px;min-width:0}
.mob-brand{display:none;align-items:center;gap:8px}
.mob-brand img{width:24px;height:24px;border-radius:6px}
.tb-title{display:flex;flex-direction:column;min-width:0}
.tb-title h1{font-size:18px;font-weight:700;margin:0;color:var(--text);letter-spacing:-.2px;display:flex;align-items:center;gap:8px}
.tb-sub{font-size:11px;color:var(--text3);white-space:nowrap;overflow:hidden;text-overflow:ellipsis}
.hdr-ctrl{display:flex;align-items:center;gap:8px;flex-wrap:wrap}
.btn-grad{
  background:var(--grad);border:0;border-radius:99px;padding:7px 16px;
  color:#041019;cursor:pointer;font:700 12px inherit;letter-spacing:.2px;
  box-shadow:0 4px 16px rgba(34,211,238,.22);transition:filter .15s,transform .12s;
}
.btn-grad:hover{filter:brightness(1.1);transform:translateY(-1px)}
.btn-grad:disabled{opacity:.6;cursor:default;transform:none}
.btn-ghost{
  background:var(--surface);border:1px solid var(--border2);border-radius:99px;
  padding:6px 13px;color:var(--text);cursor:pointer;font:600 12px inherit;
  display:inline-flex;align-items:center;gap:6px;transition:all .15s;
}
.btn-ghost:hover{background:var(--surface2);border-color:var(--accent)}
.btn-ghost .rdot{width:7px;height:7px;border-radius:50%;background:var(--green)}
.btn-ghost.paused .rdot{background:var(--yellow)}

.wrap{max-width:1280px;width:100%;margin:0 auto;padding:22px 26px 48px}
[data-view]{animation:fadeIn .18s ease}
@keyframes fadeIn{from{opacity:.5;transform:translateY(4px)}to{opacity:1;transform:none}}
body.view-overview [data-view]:not([data-view="overview"]),
body.view-library [data-view]:not([data-view="library"]),
body.view-organizer [data-view]:not([data-view="organizer"]),
body.view-sidecars [data-view]:not([data-view="sidecars"]),
body.view-tools [data-view]:not([data-view="tools"]),
body.view-logs [data-view]:not([data-view="logs"]){display:none}
body.view-all [data-view]{display:block;margin-bottom:18px}

/* KPI Ribbon */
.kpis{display:grid;grid-template-columns:repeat(5,minmax(0,1fr));gap:12px;margin-bottom:18px}
@media (max-width:1180px){.kpis{grid-template-columns:repeat(auto-fit,minmax(145px,1fr))}}
.kpi{
  background:linear-gradient(180deg,var(--surface),#0b1120);
  border:1px solid var(--border);border-radius:var(--radius-lg);
  padding:16px 18px;position:relative;overflow:hidden;
  box-shadow:0 4px 18px rgba(0,0,0,.2);transition:border-color .15s,transform .15s;
}
.kpi:hover{border-color:var(--border2);transform:translateY(-1px)}
.kpi::before{content:"";position:absolute;top:0;left:0;right:0;height:2px;background:var(--grad);opacity:.85}
.kpi b{display:block;font-size:25px;font-weight:800;color:#fff;letter-spacing:-.6px;font-variant-numeric:tabular-nums;line-height:1.15}
.kpi span{display:block;margin-top:4px;font-size:11px;font-weight:600;color:var(--text3);text-transform:uppercase;letter-spacing:.7px}

/* Insights Analytics Row */
.ins-row{display:grid;grid-template-columns:repeat(3,minmax(0,1fr));gap:14px;margin-bottom:16px}
@media (max-width:1120px){.ins-row{grid-template-columns:1fr}}
.ins-card{
  background:var(--surface);border:1px solid var(--border);border-radius:var(--radius-lg);
  padding:16px 18px;box-shadow:0 4px 16px rgba(0,0,0,.18);
}
.ins-card h3{margin:0 0 12px;font-size:12px;font-weight:700;text-transform:uppercase;letter-spacing:.7px;color:var(--text2)}
.bar-row{display:grid;grid-template-columns:46px 1fr auto;align-items:center;gap:10px;margin-bottom:8px;font-size:12px}
.bar-row:last-child{margin-bottom:0}
.bar-lbl{color:var(--text);font-weight:700;font-size:11px}
.bar-track{height:7px;border-radius:99px;background:var(--surface2);overflow:hidden;display:block}
.bar-track i{display:block;height:100%;border-radius:99px;background:linear-gradient(90deg,#22d3ee,#3b82f6)}
.bar-track.dec i{background:linear-gradient(90deg,#3b82f6,#a855f7)}
.bar-val{color:var(--text2);font-variant-numeric:tabular-nums;font-size:11px;white-space:nowrap}
.bar-val small{color:var(--text3)}
.ins-grid{display:grid;grid-template-columns:repeat(2,minmax(0,1fr));gap:10px}
.ins-stat{background:var(--surface2);border:1px solid var(--border);border-radius:var(--radius);padding:10px 12px}
.ins-stat span{display:block;font-size:10px;text-transform:uppercase;letter-spacing:.6px;color:var(--text3);font-weight:600}
.ins-stat b{display:block;font-size:15px;color:#fff;margin-top:2px;font-variant-numeric:tabular-nums}
.ins-stat small{color:var(--text2);font-size:11px;font-weight:500}

/* Hero Split */
.hero{display:grid;grid-template-columns:1fr;gap:16px;align-items:stretch;margin-bottom:16px}
@media (min-width:1020px){.hero{grid-template-columns:1.55fr 1fr}}
.hero .card{margin-bottom:0;height:100%}
.card{
  background:var(--surface);border:1px solid var(--border);
  border-radius:var(--radius-xl);padding:20px 22px;margin-bottom:16px;
  box-shadow:0 6px 24px rgba(0,0,0,.22);
}
.npcard{background:linear-gradient(155deg,#131d34 0%,#0f172a 65%,#14152d 100%);border-color:#263759}
details.collapse{
  background:var(--surface);border:1px solid var(--border);
  border-radius:var(--radius-xl);margin-bottom:14px;padding:15px 20px;
  box-shadow:0 4px 18px rgba(0,0,0,.18);
}
details.collapse summary{list-style:none;cursor:pointer;font-size:14px;color:var(--text);font-weight:700;margin:0;padding:2px 0;user-select:none;display:flex;align-items:center;gap:8px}
details.collapse summary::before{content:"\\25B8";color:var(--accent);font-size:12px;transition:transform .16s;display:inline-block;width:12px}
details.collapse[open] summary::before{transform:rotate(90deg)}
details.collapse summary .meta{margin-left:auto;color:var(--text3);font-size:11px;font-weight:500}
.collapse-body{margin-top:14px}
h2{font-size:13px;text-transform:uppercase;letter-spacing:.7px;margin:0 0 12px;color:var(--text2);font-weight:700}
h2 .meta{color:var(--text3);font-size:11px;font-weight:500;float:right;text-transform:none;letter-spacing:0}

/* Now Playing */
.np-hero{display:flex;gap:16px;align-items:center}
.np-cover{width:112px;height:112px;border-radius:14px;object-fit:cover;background:var(--surface2);flex-shrink:0;box-shadow:0 10px 26px rgba(0,0,0,.45);border:1px solid rgba(255,255,255,.08)}
.np-meta{flex:1;min-width:0}
.np-title{font-size:18px;font-weight:700;color:#fff;word-break:break-word;line-height:1.25}
.np-artist{font-size:14px;color:var(--accent);font-weight:500;margin:2px 0 4px;word-break:break-word}
.np-album{font-size:12px;color:var(--text2);margin-bottom:8px;word-break:break-word}
.np-badges{display:flex;gap:10px;align-items:center;font-size:12px;margin-bottom:8px;flex-wrap:wrap}
.np-stars{letter-spacing:1.5px;font-size:13px}
.np-star-on{color:#fbbf24}
.np-star-off{color:#334155}
.np-love{color:#fb7185;font-weight:600;background:rgba(244,63,94,.12);padding:2px 8px;border-radius:99px;font-size:11px}
.np-love.off{color:var(--text3);background:var(--surface2);font-weight:500}
.np-bar i{background:var(--grad);animation:none;background-size:100% 100%}

/* Album Art Rail */
.rail{display:flex;gap:14px;overflow-x:auto;padding:4px 2px 12px;scroll-snap-type:x mandatory}
.acard{flex:0 0 152px;scroll-snap-align:start;transition:transform .16s}
.acard:hover{transform:translateY(-3px)}
.acov{width:152px;height:152px;border-radius:12px;overflow:hidden;border:1px solid var(--border2);background:var(--surface2);display:flex;align-items:center;justify-content:center;box-shadow:0 8px 20px rgba(0,0,0,.35)}
.acov img{width:100%;height:100%;object-fit:cover;display:block}
.aname{font-size:12px;font-weight:600;color:#fff;margin-top:8px;line-height:1.35;display:-webkit-box;-webkit-line-clamp:2;-webkit-box-orient:vertical;overflow:hidden;word-break:break-word}
.adate{font-size:10px;color:var(--text3);margin-top:2px}
.pl{display:flex;align-items:center;gap:10px;padding:7px 4px;border-bottom:1px solid var(--border);font-size:13px;border-radius:6px;transition:background .12s}
.pl:hover{background:rgba(255,255,255,.03)}
.pl img,.pl-ph{width:42px;height:42px;border-radius:8px;object-fit:cover;flex-shrink:0;background:var(--surface2);border:1px solid var(--border)}
.pl .t{flex:1;min-width:0;color:#fff;font-weight:500;word-break:break-word}
.pl .a{color:var(--text2);font-size:12px}
.played-filters{display:grid;grid-template-columns:1fr 1fr;gap:14px;align-items:stretch}
.played-filters>details{height:100%;margin-bottom:14px}
.played-filters .collapse-body{max-height:520px;overflow:auto}
@media (max-width:980px){.played-filters{grid-template-columns:1fr}}

/* Sidecars */
.sc-strip-wrap{margin-bottom:16px}
.sc-strip-head{display:flex;justify-content:space-between;align-items:center;font-size:11px;font-weight:700;text-transform:uppercase;letter-spacing:.7px;color:var(--text3);margin:0 2px 10px}
.sidecar-strip{display:grid;grid-template-columns:repeat(auto-fit,minmax(210px,1fr));gap:12px}
.sc-tile{text-align:left;background:var(--surface);border:1px solid var(--border);border-radius:var(--radius-lg);padding:14px 16px;color:var(--text);cursor:pointer;transition:border-color .15s,transform .12s,box-shadow .15s;font:inherit;width:100%}
.sc-tile:hover{border-color:var(--accent);transform:translateY(-2px);box-shadow:0 8px 22px rgba(0,0,0,.28)}
.sc-tile.run{border-color:rgba(34,211,238,.45);box-shadow:0 0 0 1px rgba(34,211,238,.18) inset}
.sc-tile.bad{border-color:rgba(244,63,94,.45)}
.sc-tile-top{display:flex;justify-content:space-between;align-items:center;gap:6px;margin-bottom:2px}
.sc-tile-name{font-weight:700;font-size:13px;color:#fff;display:flex;align-items:center;gap:8px}
.sc-tile-role{font-size:11px;color:var(--text3);margin-bottom:10px}
.sc-tile-metrics{display:grid;grid-template-columns:repeat(2,minmax(0,1fr));gap:5px 10px;font-variant-numeric:tabular-nums}
.sc-m{display:flex;justify-content:space-between;font-size:11px;color:var(--text2)}
.sc-m b{color:#e2e8f0;font-weight:600;overflow:hidden;text-overflow:ellipsis;white-space:nowrap;max-width:82px}
.sdot{width:8px;height:8px;border-radius:50%;flex-shrink:0}
.sdot.dot-ok{background:var(--green)}
.sdot.dot-run{background:var(--accent);box-shadow:0 0 0 3px rgba(34,211,238,.22);animation:pulse 1.4s infinite}
.sdot.dot-bad{background:var(--red)}

/* Status / Pipeline / Tags */
@keyframes pulse{0%,100%{opacity:1}50%{opacity:.35}}
.spin{width:12px;height:12px;border:2px solid var(--border);border-top-color:var(--accent);border-radius:50%;display:inline-block;animation:spin .7s linear infinite;vertical-align:middle;margin-right:6px}
@keyframes spin{to{transform:rotate(360deg)}}
.phase-desc{font-size:12px;color:var(--text2);margin:2px 0 10px}
.mini-tl{margin-top:12px;border-top:1px solid var(--border);padding-top:10px}
.mini-tl-h{font-size:10px;font-weight:700;text-transform:uppercase;letter-spacing:.7px;color:var(--text3);margin-bottom:6px}
.mt-row{display:flex;align-items:center;gap:8px;font-size:12px;padding:3px 0;min-width:0}
.mt-ts{color:var(--text3);font-size:11px;font-variant-numeric:tabular-nums;width:54px;flex-shrink:0}
.mt-msg{color:var(--text);flex:1;overflow:hidden;text-overflow:ellipsis;white-space:nowrap}
.lib-b{background:var(--surface2);border:1px solid var(--border2);border-radius:6px;padding:1px 6px;font-size:10px;color:var(--text2);flex-shrink:0}
.act-filter{display:flex;gap:6px;flex-wrap:wrap;align-items:center;margin-bottom:12px}
.act-filter button{background:var(--surface2);border:1px solid var(--border2);border-radius:99px;padding:5px 14px;font-size:12px;font-weight:600;color:var(--text2);cursor:pointer;transition:all .15s}
.act-filter button:hover{color:var(--text);border-color:var(--accent)}
.act-filter button.active{background:var(--blue-bg);border-color:var(--accent);color:var(--accent)}
.act-filter input{flex:1;min-width:160px;background:var(--bg);border:1px solid var(--border2);border-radius:99px;padding:6px 14px;font-size:12px;color:var(--text);outline:none}
.act-filter input:focus{border-color:var(--accent)}
.kv{display:flex;gap:8px;flex-wrap:wrap;align-items:center;margin-bottom:10px}
.tag{background:var(--surface2);border:1px solid var(--border2);border-radius:99px;padding:3px 10px;font-size:11px;color:var(--text);font-weight:600}
.tag.run,.tag.wait{background:var(--yellow-bg);color:var(--yellow);border-color:rgba(245,158,11,.28)}
.tag.ok{background:var(--green-bg);color:var(--green);border-color:rgba(34,197,94,.28)}
.tag.bad{background:var(--red-bg);color:var(--red);border-color:rgba(244,63,94,.28)}
.tag.mode{background:var(--blue-bg);color:var(--blue);border-color:rgba(56,189,248,.28)}
.kw{display:inline-block;background:var(--surface2);border:1px solid var(--border2);border-radius:99px;padding:3px 10px;font-size:11px;color:#cbd5e1;margin:0 4px 4px 0}
.fgrid{display:grid;grid-template-columns:minmax(320px,1fr) 2fr;gap:16px;align-items:start}
.fgrid .fi{display:grid;gap:16px}
@media (max-width:1100px){.fgrid{grid-template-columns:1fr}}
.rollback{margin-top:10px;background:var(--blue-bg);border:1px solid rgba(56,189,248,.22);border-radius:var(--radius);padding:10px 14px;color:var(--blue);font-size:13px}
.rollback code{background:var(--bg);border:1px solid var(--border);border-radius:5px;padding:2px 8px;color:#e6f0ff;font-size:12px}
.plans{margin-top:10px;font-size:13px}
.plan{background:var(--surface2);border:1px solid var(--border);border-radius:var(--radius);padding:11px 14px;margin-top:8px}
.plan-k{display:inline-block;background:var(--blue-bg);color:var(--blue);border:1px solid rgba(56,189,248,.22);border-radius:5px;padding:2px 8px;font-size:11px;font-weight:700;margin-right:8px}
.plan-t{font-weight:600;color:#fff;margin-right:10px}
.moves{margin-top:6px;font-size:12px}
.move{padding:2px 0;color:var(--text)}
.mv-f{color:#fb7185}.mv-t{color:var(--green)}
.tk{display:flex;align-items:center;gap:8px;padding:7px 0;border-bottom:1px solid var(--border);font-size:13px}
.tk-ts{color:var(--text3);font-size:12px;width:64px;flex-shrink:0;font-variant-numeric:tabular-nums}
.tk-kind{font-weight:600;color:#fff;min-width:70px}
.tk-msg{color:var(--green);flex:1;word-break:break-word}
table{width:100%;border-collapse:collapse;font-size:13px;margin:6px 0}
th{text-align:left;color:var(--text3);font-weight:700;padding:8px 10px;border-bottom:1px solid var(--border);font-size:11px;text-transform:uppercase;letter-spacing:.5px}
td{padding:8px 10px;border-bottom:1px solid var(--border)}
tr:hover td{background:rgba(255,255,255,.02)}
.dim{color:var(--text2);font-size:12px}.totals{margin-top:8px;color:var(--text)}
.note{color:var(--text2);font-size:13px;font-style:italic}
.warn{background:var(--yellow-bg);border:1px solid rgba(245,158,11,.25);border-radius:var(--radius);padding:10px 14px;margin-top:10px;color:var(--yellow);font-size:13px}
.warn ul{margin:6px 0 0;padding-left:18px}
.integrations{display:grid;grid-template-columns:repeat(auto-fill,minmax(195px,1fr));gap:10px}
.ig{background:var(--surface2);border:1px solid var(--border);border-radius:var(--radius);padding:10px 12px}
.ig-top{display:flex;justify-content:space-between;align-items:center;gap:4px;margin-bottom:3px}
.ig-name{font-weight:700;color:#fff;font-size:12px}
.ig-state{font-size:10px;font-weight:700;padding:2px 8px;border-radius:99px}
.ig-state.ok{background:var(--green-bg);color:var(--green)}
.ig-state.warn{background:var(--yellow-bg);color:var(--yellow)}
.ig-state.bad,.ig-state.authfail{background:var(--red-bg);color:var(--red)}
.ig-state.dim{background:var(--surface);color:var(--text3);border:1px solid var(--border)}
.ig .dim{font-size:10px;word-break:break-all}
.ig-sum{margin:0 0 8px;color:var(--text2);font-size:12px}
.sc{background:var(--surface2);border:1px solid var(--border);border-radius:var(--radius);padding:12px 14px;margin-bottom:10px}
.sc.off{opacity:.55}
.sc-top{display:flex;justify-content:space-between;align-items:center;gap:6px;margin-bottom:4px;font-size:13px}
.sc-top b{color:#fff}
.sc-stats{display:flex;flex-wrap:wrap;gap:4px 14px;font-size:11px;color:var(--text2);margin-bottom:6px;font-variant-numeric:tabular-nums}
.sc-stats b{color:#fff}
.fhist{max-height:240px;overflow:auto}
.fh{display:flex;align-items:center;gap:8px;padding:5px 0;border-bottom:1px solid var(--border);font-size:13px;color:var(--text)}
.fh b{color:#fff;font-weight:500}
.chip.k{background:var(--blue-bg);color:var(--blue);border:0}
.bar{height:6px;border-radius:99px;background:var(--surface2);overflow:hidden;margin:8px 0}
.bar i{display:block;height:100%;width:100%;background:linear-gradient(90deg,var(--accent),var(--green),var(--accent));background-size:200% 100%;animation:slide 1.4s linear infinite}
.bar.f i{animation:none}
@keyframes slide{0%{background-position:0 0}100%{background-position:200% 0}}
.feedback{background:var(--blue-bg);border:1px solid rgba(56,189,248,.22);border-radius:var(--radius);padding:10px 14px;margin-top:10px;color:var(--blue);font-size:13px}
.alert{border-radius:var(--radius);padding:10px 14px;margin:0 0 14px;font-size:13px;line-height:1.5}
.alert.bad{background:var(--red-bg);border:1px solid rgba(244,63,94,.28);color:var(--red)}
.alert.warn{background:var(--yellow-bg);border:1px solid rgba(245,158,11,.28);color:var(--yellow)}
.banner{border-radius:var(--radius-lg);padding:12px 16px;margin:0 0 16px;font-size:13px;line-height:1.5}
.banner.dry{background:var(--yellow-bg);border:1px solid rgba(245,158,11,.28);color:var(--yellow)}
.banner.on{background:var(--green-bg);border:1px solid rgba(34,197,94,.28);color:var(--green)}
.e-chips{display:inline-flex;gap:6px;margin-left:8px;flex-wrap:wrap;vertical-align:middle}
.chip.wait{background:var(--yellow-bg);color:var(--yellow);border:1px solid rgba(245,158,11,.2)}
.plan-a{color:var(--blue);font-size:12px;margin-right:8px}
.now{position:relative}
.now-top{display:flex;align-items:center;gap:12px;flex-wrap:wrap;margin-bottom:12px}
.pill{font-size:11px;font-weight:700;letter-spacing:.4px;padding:5px 13px;border-radius:99px;flex-shrink:0;text-transform:uppercase}
.pill.run,.pill.wait,.pill.warn{background:var(--yellow-bg);color:var(--yellow);border:1px solid rgba(245,158,11,.28)}
.pill.ok{background:var(--green-bg);color:var(--green);border:1px solid rgba(34,197,94,.28)}
.pill.roll{background:var(--blue-bg);color:var(--blue);border:1px solid rgba(56,189,248,.28)}
.pill.bad{background:var(--red-bg);color:var(--red);border:1px solid rgba(244,63,94,.28)}
.now-line{font-size:14px;color:#fff;flex:1;min-width:220px}
.pipe{display:flex;align-items:center;gap:0;margin:8px 0 14px;flex-wrap:wrap}
.step{display:flex;align-items:center;gap:6px;color:var(--text3);font-size:10px;font-weight:700;text-transform:uppercase;letter-spacing:.5px;padding:4px 6px}
.step .dot{width:8px;height:8px;border-radius:50%;background:var(--surface2);border:2px solid var(--border2)}
.step.done{color:var(--green)}.step.done .dot{background:var(--green);border-color:var(--green)}
.step.cur{color:var(--yellow)}.step.cur .dot{background:var(--yellow);border-color:var(--yellow);box-shadow:0 0 0 3px rgba(245,158,11,.18);animation:pulse 1.6s infinite}
.step:not(:last-child)::after{content:"";width:18px;height:1px;background:var(--border2);margin:0 6px}
.step.done:not(:last-child)::after{background:var(--green)}
.np-head{font-size:11px;font-weight:700;color:var(--accent);text-transform:uppercase;letter-spacing:.6px;margin:16px 0 8px;padding-top:12px;border-top:1px solid var(--border)}
.np-head:first-child{border-top:0;padding-top:0;margin-top:0}
.radio-search{display:flex;gap:8px;margin:10px 0;flex-wrap:wrap}
.radio-search input[type=text]{flex:1;min-width:160px;background:var(--bg);border:1px solid var(--border2);border-radius:var(--radius);padding:8px 12px;color:#fff;font-size:13px;outline:none}
.radio-search input[type=text]:focus{border-color:var(--accent)}
.radio-search select,.radio-search button{background:var(--surface2);border:1px solid var(--border2);border-radius:var(--radius);padding:8px 12px;color:var(--text);font-size:13px;cursor:pointer}
.radio-search button:hover,.radio-add button:hover{border-color:var(--accent);color:var(--accent)}
.radio-add button{background:var(--green-bg);border:1px solid rgba(34,197,94,.28);border-radius:var(--radius);padding:5px 12px;color:var(--green);font-size:12px;cursor:pointer;font-weight:600}
.radio-actions{margin-top:10px;font-size:12px;color:var(--text2)}
.np{display:flex;align-items:center;gap:8px;padding:6px 0;font-size:13px;color:var(--text)}
.np-dot{width:6px;height:6px;border-radius:50%;background:var(--green);animation:pulse 1.2s infinite;flex-shrink:0}
.np-a{color:var(--accent);font-weight:600}
.np-pos{margin-left:auto;flex-shrink:0;color:var(--text2)}
.tr{display:flex;align-items:center;gap:10px;padding:6px 0;font-size:13px;color:var(--text)}
.tr-stars{color:#fbbf24;font-size:12px;min-width:120px;flex-shrink:0}
.tr-name{color:#fff;flex:1;word-break:break-word}
.actlist{max-height:520px;overflow:auto;padding-right:6px}
.act{background:var(--surface2);border:1px solid var(--border);border-radius:var(--radius);padding:10px 14px;margin-top:8px}
.act-top{display:flex;align-items:center;gap:8px;flex-wrap:wrap;font-size:13px}
.act-top .tag{font-size:11px}
.act-target{font-size:12px;margin-top:4px;color:var(--text2)}
.now-file{color:var(--accent);font-family:"SFMono-Regular",Consolas,monospace;font-size:12px;word-break:break-all}
.last-action{margin:4px 0 12px;padding:8px 12px;background:var(--blue-bg);border:1px solid rgba(56,189,248,.22);border-radius:var(--radius);color:var(--blue);font-size:12px;word-break:break-word}
.last-action b{color:#fff}
.ralist{max-height:260px;overflow:auto}
.ra{display:flex;align-items:center;gap:8px;padding:5px 0;border-bottom:1px solid var(--border);font-size:13px;color:var(--text)}
.ra-text{flex:1;word-break:break-word}
.ra .chip.ok{background:var(--green-bg);color:var(--green);border:1px solid rgba(34,197,94,.28)}
.e{background:var(--surface2);border:1px solid var(--border);border-radius:var(--radius);padding:12px 16px;margin-bottom:10px}
.e.issue{border-left:3px solid var(--red)}
.chip{display:inline-block;margin-left:8px;background:var(--red-bg);border:1px solid rgba(244,63,94,.28);color:var(--red);border-radius:99px;padding:2px 8px;font-size:11px;font-weight:600}
.e .ts{color:var(--text3);font-size:12px}.e .m{background:var(--blue-bg);color:var(--blue);border:1px solid rgba(56,189,248,.22);border-radius:4px;padding:2px 6px;font-size:11px}
.e .p{color:var(--text);font-size:12px;margin-left:6px}.e .sum{color:var(--green);font-size:13px;margin:6px 0 4px}
details summary{cursor:pointer;color:var(--text2);font-size:12px}
pre{white-space:pre-wrap;word-break:break-word;background:var(--bg);border:1px solid var(--border);border-radius:var(--radius);padding:10px;font:12px/1.5 "SFMono-Regular",Consolas,monospace;color:var(--text);max-height:360px;overflow:auto;margin:8px 0 0}
.journal{font-size:12px;color:var(--text2);padding:6px 0;border-top:1px solid var(--border);margin-top:8px}
footer.appfoot{color:var(--text3);font-size:11px;text-align:center;margin:20px 0 6px;letter-spacing:.3px}

/* Toast Notification */
.toast{
  position:fixed;bottom:24px;right:24px;z-index:100;
  background:rgba(15,23,42,.95);border:1px solid var(--border2);
  border-left:3px solid var(--accent);border-radius:var(--radius);
  padding:12px 16px;color:#fff;font-size:13px;max-width:360px;
  box-shadow:var(--shadow);backdrop-filter:blur(10px);
  opacity:0;transform:translateY(12px);pointer-events:none;transition:all .2s;
}
.toast.show{opacity:1;transform:none;pointer-events:auto}
.toast.err{border-left-color:var(--red)}
.toast.ok{border-left-color:var(--green)}

/* Mobile Bottom Nav & More Sheet */
.mob-nav,.mob-sheet,.mob-backdrop{display:none}
@media (max-width: 860px){
  .sidebar{display:none}
  .main{margin-left:0}
  .mob-brand{display:flex}
  header.topbar{padding:10px 14px;gap:8px}
  .tb-title h1{font-size:16px}
  .tb-sub{font-size:10px}
  .btn-grad,.btn-ghost{padding:6px 11px;font-size:11px;min-height:36px}
  .wrap{padding:14px 12px 96px}
  .kpis{grid-template-columns:repeat(2,minmax(0,1fr));gap:8px}
  .kpi{padding:12px 14px}
  .kpi b{font-size:21px}
  .hero{grid-template-columns:1fr;gap:12px}
  .card{padding:15px}
  details.collapse{padding:13px 14px}
  .np-cover{width:80px;height:80px}
  .acard{flex:0 0 130px}
  .acov{width:130px;height:130px}
  .sidecar-strip,.integrations{grid-template-columns:1fr}
  table{display:block;overflow-x:auto;white-space:nowrap;-webkit-overflow-scrolling:touch}
  .radio-search{flex-direction:column}
  .radio-search input,.radio-search select,.radio-search button{width:100%;min-height:44px}
  .now-top{flex-direction:column;align-items:flex-start;gap:8px}
  .now-line{min-width:0;font-size:13px}
  .pipe{gap:2px}
  .step{font-size:10px;padding:2px 4px}
  .step:not(:last-child)::after{width:10px;margin:0 3px}
  .actlist,.ralist{max-height:none}
  .toast{left:12px;right:12px;bottom:84px;max-width:none}
  .mob-nav{
    display:grid;grid-template-columns:repeat(5,1fr);
    position:fixed;left:8px;right:8px;bottom:calc(8px + env(safe-area-inset-bottom));z-index:60;
    background:rgba(11,16,29,.92);backdrop-filter:blur(16px);-webkit-backdrop-filter:blur(16px);
    border:1px solid var(--border2);border-radius:18px;padding:5px 4px;
    box-shadow:0 12px 32px rgba(0,0,0,.55);
  }
  .mob-nav button{
    background:none;border:0;color:var(--text3);font:600 10px/1.1 inherit;
    display:flex;flex-direction:column;align-items:center;justify-content:center;gap:4px;
    min-height:48px;padding:4px 2px;cursor:pointer;border-radius:12px;transition:all .15s;
  }
  .mob-nav button svg{width:19px;height:19px;stroke:currentColor;fill:none;stroke-width:1.9;stroke-linecap:round;stroke-linejoin:round}
  .mob-nav button.active{color:var(--accent);background:var(--blue-bg)}
  .mob-backdrop.open{display:block;position:fixed;inset:0;background:rgba(0,0,0,.55);z-index:70;backdrop-filter:blur(2px)}
  .mob-sheet{
    display:block;position:fixed;left:12px;right:12px;bottom:calc(74px + env(safe-area-inset-bottom));z-index:80;
    background:var(--surface);border:1px solid var(--border2);border-radius:18px;padding:10px;
    box-shadow:0 16px 40px rgba(0,0,0,.6);
    transform:translateY(24px);opacity:0;pointer-events:none;transition:all .18s;
  }
  .mob-sheet.open{transform:none;opacity:1;pointer-events:auto}
  .mob-sheet button{
    display:flex;align-items:center;gap:12px;width:100%;border:0;background:transparent;
    color:var(--text);padding:12px 14px;border-radius:12px;font:600 14px inherit;text-align:left;cursor:pointer;
  }
  .mob-sheet button:hover,.mob-sheet button.active{background:var(--blue-bg);color:var(--accent)}
  .mob-sheet svg{width:18px;height:18px;stroke:currentColor;fill:none;stroke-width:1.9}
}
</style></head><body class="view-overview">
<div class="app">
<aside class="sidebar" aria-label="Primary navigation">
  <div class="brand">
    <img src="https://raw.githubusercontent.com/Lunatixz/nd-organizer/main/images/icon.png" alt="nd-organizer">
    <div class="brand-txt">
      <span class="brand-name grad-text">nd-organizer</span>
      <span class="brand-sub">Music Studio &middot; __MODE__</span>
    </div>
  </div>
  <div class="nav-grp">Workspace</div>
  <nav class="snav">
    <button type="button" data-nav="overview" class="active" onclick="setView('overview')"><svg viewBox="0 0 24 24"><rect x="3" y="3" width="7" height="7" rx="1.5"/><rect x="14" y="3" width="7" height="7" rx="1.5"/><rect x="3" y="14" width="7" height="7" rx="1.5"/><rect x="14" y="14" width="7" height="7" rx="1.5"/></svg>Overview</button>
    <button type="button" data-nav="library" onclick="setView('library')"><svg viewBox="0 0 24 24"><path d="M9 18V5l12-2v13"/><circle cx="6" cy="18" r="3"/><circle cx="18" cy="16" r="3"/></svg>Library &amp; Stats</button>
    <button type="button" data-nav="organizer" onclick="setView('organizer')"><svg viewBox="0 0 24 24"><path d="M4 7h16M4 12h10M4 17h13"/><path d="m17 14 3 3-3 3"/></svg>Organizer</button>
  </nav>
  <div class="nav-grp">Ecosystem</div>
  <nav class="snav">
    <button type="button" data-nav="sidecars" onclick="setView('sidecars')"><svg viewBox="0 0 24 24"><rect x="3" y="4" width="18" height="6" rx="2"/><rect x="3" y="14" width="18" height="6" rx="2"/><circle cx="7" cy="7" r="1"/><circle cx="7" cy="17" r="1"/></svg>Sidecars &amp; Health</button>
  </nav>
  <div class="nav-grp">Tools</div>
  <nav class="snav">
    <button type="button" data-nav="tools" onclick="setView('tools')"><svg viewBox="0 0 24 24"><circle cx="12" cy="12" r="3"/><path d="M12 2v3m0 14v3M2 12h3m14 0h3m-2.9-7.1-2.1 2.1M7 17l-2.1 2.1m0-14.2L7 7m10 10 2.1 2.1"/></svg>Radio, Playlists &amp; Backup</button>
    <button type="button" data-nav="logs" onclick="setView('logs')"><svg viewBox="0 0 24 24"><path d="M4 6h16M4 12h16M4 18h10"/></svg>Activity &amp; Logs</button>
  </nav>
  <div class="side-foot">
    <div class="side-status">
      <span class="side-dot"></span>
      <div class="side-meta">
        <b>Plugin: __PLUGIN__</b>
        <span>__COUNT__ events &middot; __UPDATED__</span>
      </div>
    </div>
    <button type="button" class="all-toggle" id="allToggle" onclick="setView(document.body.classList.contains('view-all')?'overview':'all')">Show All Sections</button>
  </div>
</aside>

<div class="main">
  <header class="topbar">
    <div class="tb-left">
      <div class="mob-brand"><img src="https://raw.githubusercontent.com/Lunatixz/nd-organizer/main/images/icon.png" alt="nd-organizer"></div>
      <div class="tb-title">
        <h1><span id="viewTitle">Overview</span><span class="tag ok" style="font-size:10px;text-transform:uppercase">__MODE__</span></h1>
        <div class="tb-sub">__COUNT__ events &middot; plugin: __PLUGIN__ &middot; checked __UPDATED__ &middot; __LOG__</div>
      </div>
    </div>
    <div class="hdr-ctrl">
      <button class="btn-grad" type="button" onclick="forceRescan()">Force Rescan</button>
      <button class="btn-ghost" type="button" onclick="manualRefresh()">Refresh</button>
      <button class="btn-ghost" type="button" id="autoToggle" onclick="toggleAutoRefresh()"><span class="rdot"></span><span>Live 30s</span></button>
    </div>
  </header>

  <main class="wrap">
    <section data-view="overview" id="v-overview">
      __BANNER__
      __KPI__
      <div class="hero">
        <div id="activity">__NOW__</div>
        <div>__NOWCARD__</div>
      </div>
      <div class="sc-strip-wrap" id="live-sidecars">__SIDECAR_STRIP__</div>
    </section>

    <section data-view="library" id="v-library">
      __INSIGHTS__
      <details class="collapse" open id="added"><summary>Recently added</summary><div class="collapse-body">__ADDED__</div></details>
      <div class="played-filters">
        <details class="collapse" open id="played"><summary>Recently played</summary><div class="collapse-body">__PLAYED__</div></details>
        <details class="collapse" open id="filters"><summary>Filtered out <span class="meta">by the proxy</span></summary><div class="collapse-body">__FILTERS__</div></details>
      </div>
      <details class="collapse" open id="artists"><summary>Top artists <span class="meta">plays vs skips</span></summary><div class="collapse-body">__ARTISTS__</div></details>
    </section>

    <section data-view="organizer" id="v-organizer">
      <details class="collapse" open id="actions"><summary>Planned actions</summary><div class="collapse-body">__ALBUMS__</div></details>
      <details class="collapse" __TRAILOPEN__ id="trail"><summary>Processing trail</summary><div class="collapse-body">__TRAIL__</div></details>
      <details class="collapse" open id="recent"><summary>Recently processed</summary><div class="collapse-body">__RECENT__</div></details>
      <details class="collapse" open id="tasks"><summary>Task queue</summary><div class="collapse-body">__TASKS__</div></details>
    </section>

    <section data-view="sidecars" id="v-sidecars">
      <details class="collapse" open id="health"><summary>Health &amp; integrations</summary><div class="collapse-body">__INTEGRATIONS__</div></details>
      <details class="collapse" open id="sidecars"><summary>Sidecars <span class="meta">details &amp; logs</span></summary><div class="collapse-body">__SIDECARS__</div></details>
    </section>

    <section data-view="tools" id="v-tools">
      <details class="collapse" open id="backups"><summary>Backups &amp; restore</summary><div class="collapse-body">__BACKUPS__</div></details>
      <details class="collapse" open id="rollback"><summary>Rollback history &amp; run IDs</summary><div class="collapse-body">__ROLLBACK__</div></details>
      <details class="collapse" open id="radio"><summary>Internet radio</summary><div class="collapse-body">__RADIO__</div></details>
      <details class="collapse" open id="playlists"><summary>Smart playlists</summary><div class="collapse-body">__PLAYLISTS__</div></details>
    </section>

    <section data-view="logs" id="v-logs">
      <details class="collapse" open id="reports"><summary>Activity &amp; reports</summary><div class="collapse-body">
        <div class="act-filter">
          <button type="button" class="active" data-af="all" onclick="setActFilter('all',this)">All</button>
          <button type="button" data-af="issue" onclick="setActFilter('issue',this)">Issues</button>
          <button type="button" data-af="plan" onclick="setActFilter('plan',this)">Plans/Moves</button>
          <button type="button" data-af="stats" onclick="setActFilter('stats',this)">Stats</button>
          <input type="search" id="actSearch" placeholder="Search activity, artists, paths..." oninput="applyActFilter()">
        </div>
        <div id="actRows">__ROWS__</div>
      </div></details>
    </section>

    <footer class="appfoot">nd-organizer music studio &middot; live dashboard</footer>
  </main>
</div>
</div>

<div class="mob-backdrop" id="mobBackdrop" onclick="toggleMobSheet(false)"></div>
<div class="mob-sheet" id="mobSheet" aria-label="More sections">
  <button type="button" data-nav="tools" onclick="setView('tools');toggleMobSheet(false)"><svg viewBox="0 0 24 24"><circle cx="12" cy="12" r="3"/><path d="M12 2v3m0 14v3M2 12h3m14 0h3"/></svg>Radio, Playlists &amp; Backups</button>
  <button type="button" data-nav="logs" onclick="setView('logs');toggleMobSheet(false)"><svg viewBox="0 0 24 24"><path d="M4 6h16M4 12h16M4 18h10"/></svg>Activity &amp; Logs</button>
  <button type="button" onclick="setView('all');toggleMobSheet(false)"><svg viewBox="0 0 24 24"><rect x="3" y="4" width="18" height="4" rx="1"/><rect x="3" y="10" width="18" height="4" rx="1"/><rect x="3" y="16" width="18" height="4" rx="1"/></svg>Show All Sections</button>
</div>
<nav class="mob-nav" id="mobNav" aria-label="Mobile navigation">
  <button type="button" data-nav="overview" class="active" onclick="setView('overview')"><svg viewBox="0 0 24 24"><rect x="3" y="3" width="7" height="7" rx="1.5"/><rect x="14" y="3" width="7" height="7" rx="1.5"/><rect x="3" y="14" width="7" height="7" rx="1.5"/><rect x="14" y="14" width="7" height="7" rx="1.5"/></svg><span>Overview</span></button>
  <button type="button" data-nav="library" onclick="setView('library')"><svg viewBox="0 0 24 24"><path d="M9 18V5l12-2v13"/><circle cx="6" cy="18" r="3"/><circle cx="18" cy="16" r="3"/></svg><span>Library</span></button>
  <button type="button" data-nav="organizer" onclick="setView('organizer')"><svg viewBox="0 0 24 24"><path d="M4 7h16M4 12h10M4 17h13"/><path d="m17 14 3 3-3 3"/></svg><span>Organize</span></button>
  <button type="button" data-nav="sidecars" onclick="setView('sidecars')"><svg viewBox="0 0 24 24"><rect x="3" y="4" width="18" height="6" rx="2"/><rect x="3" y="14" width="18" height="6" rx="2"/><circle cx="7" cy="7" r="1"/><circle cx="7" cy="17" r="1"/></svg><span>Sidecars</span></button>
  <button type="button" id="mobMoreBtn" onclick="toggleMobSheet()"><svg viewBox="0 0 24 24"><circle cx="5" cy="12" r="1.6"/><circle cx="12" cy="12" r="1.6"/><circle cx="19" cy="12" r="1.6"/></svg><span>More</span></button>
</nav>

<div class="toast" id="toast" role="status" aria-live="polite"></div>

<script>
var _toastTimer = null;
function showToast(msg, kind){
  var el = document.getElementById('toast');
  if(!el){ return; }
  el.textContent = msg;
  el.className = 'toast show ' + (kind || '');
  clearTimeout(_toastTimer);
  _toastTimer = setTimeout(function(){ el.className = 'toast'; }, 4200);
}
function forceRescan(){
  var btn=document.querySelector('[onclick="forceRescan()"]');
  if(btn){btn.disabled=true;btn.textContent='Rescanning...';}
  fetch('/force-rescan',{method:'POST'}).then(function(r){return r.json()}).then(function(d){
    if(btn){btn.disabled=false;btn.textContent='Force Rescan';}
    if(d.ok){showToast('Rescan signal posted — next run will re-scan from scratch','ok');}
    else{showToast('Rescan error: '+(d.error||'unknown'),'err');}
  }).catch(function(){if(btn){btn.disabled=false;btn.textContent='Force Rescan';}showToast('Rescan request failed','err');});
}
function backupNow(){
  fetch('/backup-now',{method:'POST'}).then(function(r){return r.json()}).then(function(d){
    if(d.ok){showToast('Backup started in background — refresh in a moment','ok');}
    else{showToast('Backup error: '+(d.error||'unknown'),'err');}
  }).catch(function(){showToast('Backup request failed','err');});
}
function restoreBackup(path){
  if(!confirm('Restore KV store & plugin config from:\\n'+path+'\\n\\nThis overwrites current KV state and config. Continue?')) return;
  fetch('/restore-now',{method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify({path:path})})
    .then(function(r){return r.json()}).then(function(d){
      if(d.ok){showToast('Restore started — watch Activity for completion','ok');}
      else{showToast('Restore error: '+(d.error||'unknown'),'err');}
    }).catch(function(){showToast('Restore request failed','err');});
}

var _VIEW_TITLES = {
  overview: 'Overview',
  library: 'Library & Stats',
  organizer: 'Organizer Pipeline',
  sidecars: 'Sidecars & Health',
  tools: 'Radio, Playlists & Backup',
  logs: 'Activity & Logs',
  all: 'All Sections'
};
var _curView = 'overview';
function setView(v){
  _curView = _VIEW_TITLES[v] ? v : 'overview';
  document.body.className = 'view-' + _curView;
  var t = document.getElementById('viewTitle');
  if (t) t.textContent = _VIEW_TITLES[_curView];
  document.querySelectorAll('[data-nav]').forEach(function(b){
    b.classList.toggle('active', b.getAttribute('data-nav') === _curView);
  });
  var mb = document.getElementById('mobMoreBtn');
  if (mb) mb.classList.toggle('active', _curView === 'tools' || _curView === 'logs' || _curView === 'all');
  var at = document.getElementById('allToggle');
  if (at) {
    at.classList.toggle('active', _curView === 'all');
    at.textContent = _curView === 'all' ? 'Back to Tabs' : 'Show All Sections';
  }
  try { sessionStorage.setItem('ndorg.view', _curView); } catch (e) {}
  window.scrollTo({top: 0, behavior: 'auto'});
}
function toggleMobSheet(force){
  var s = document.getElementById('mobSheet');
  var bd = document.getElementById('mobBackdrop');
  if (!s || !bd) return;
  var open = (typeof force === 'boolean') ? force : !s.classList.contains('open');
  s.classList.toggle('open', open);
  bd.classList.toggle('open', open);
}
function openSidecars(){
  setView('sidecars');
  var d = document.getElementById('sidecars');
  if (d) { d.open = true; d.scrollIntoView({behavior: 'smooth', block: 'start'}); }
}

// Persist collapsible-section open state across reloads.
(function () {
  var KEY = "ndorg.collapse.";
  document.querySelectorAll("details.collapse").forEach(function (d) {
    var s = d.querySelector("summary");
    if (!s) return;
    d.addEventListener("toggle", function () {
      try { localStorage.setItem(KEY + s.textContent.trim(), d.open ? "1" : "0"); } catch (e) {}
    });
    var v = null;
    try { v = localStorage.getItem(KEY + s.textContent.trim()); } catch (e) {}
    if (v === "1") d.open = true;
    if (v === "0") d.open = false;
  });
  try {
    var saved = sessionStorage.getItem('ndorg.view');
    if (saved) setView(saved);
  } catch (e) {}
})();

// Activity feed filter
var _actFilter = 'all';
function setActFilter(kind, btn){
  _actFilter = kind;
  document.querySelectorAll('.act-filter button').forEach(function(b){
    b.classList.toggle('active', b.getAttribute('data-af') === kind);
  });
  applyActFilter();
}
function applyActFilter(){
  var qEl = document.getElementById('actSearch');
  var q = qEl ? qEl.value.trim().toLowerCase() : '';
  document.querySelectorAll('#actRows > .e').forEach(function(el){
    var k = el.getAttribute('data-kind') || 'other';
    var okK = (_actFilter === 'all' || k === _actFilter);
    var okQ = (!q || el.textContent.toLowerCase().indexOf(q) >= 0);
    el.style.display = (okK && okQ) ? '' : 'none';
  });
}

// Silent live refresh: swaps <main class="wrap"> and status chips without losing state.
var _userPaused = false;
function _updateAutoBtn(){
  var btn = document.getElementById('autoToggle');
  if (!btn) return;
  btn.classList.toggle('paused', _userPaused);
  var sp = btn.querySelectorAll('span')[1];
  if (sp) sp.textContent = _userPaused ? 'Paused' : 'Live 30s';
}
function toggleAutoRefresh(){
  _userPaused = !_userPaused;
  _updateAutoBtn();
}
function manualRefresh(){
  doRefresh(true);
}
function doRefresh(isManual){
  var a = document.activeElement;
  if (!isManual && a && (a.tagName === "INPUT" || a.tagName === "TEXTAREA" || a.tagName === "SELECT")) return;
  fetch(location.href, { headers: { Accept: "text/html" } })
    .then(function (r) { return r.text(); })
    .then(function (html) {
      var doc = new DOMParser().parseFromString(html, "text/html");
      var open = {};
      document.querySelectorAll("details.collapse").forEach(function (d) {
        var s = d.querySelector("summary");
        if (s) open[s.textContent.trim()] = d.open;
      });
      var qEl = document.getElementById('actSearch');
      var qVal = qEl ? qEl.value : '';
      var fresh = doc.querySelector("main.wrap");
      var cur = document.querySelector("main.wrap");
      if (fresh && cur) cur.innerHTML = fresh.innerHTML;
      var fs = doc.querySelector(".tb-sub"), cs = document.querySelector(".tb-sub");
      if (fs && cs) cs.innerHTML = fs.innerHTML;
      var fside = doc.querySelector(".side-meta"), cside = document.querySelector(".side-meta");
      if (fside && cside) cside.innerHTML = fside.innerHTML;
      document.querySelectorAll("details.collapse").forEach(function (d) {
        var s = d.querySelector("summary");
        if (s && s.textContent.trim() in open) d.open = open[s.textContent.trim()];
      });
      _updateAutoBtn();
      document.querySelectorAll('.act-filter button').forEach(function(b){
        b.classList.toggle('active', b.getAttribute('data-af') === _actFilter);
      });
      var nq = document.getElementById('actSearch');
      if (nq && qVal) nq.value = qVal;
      applyActFilter();
      if (isManual) showToast('Dashboard refreshed','ok');
    })
    .catch(function () { if (isManual) showToast('Refresh failed','err'); });
}
(function () {
  var paused = false, pauseTimer = null, scrollTimer = null;
  function pauseRefresh() {
    paused = true;
    clearTimeout(pauseTimer);
    pauseTimer = setTimeout(function () { paused = false; }, 60000);
  }
  function throttledScroll() {
    if (scrollTimer) return;
    scrollTimer = setTimeout(function () { scrollTimer = null; pauseRefresh(); }, 200);
  }
  document.addEventListener("click", pauseRefresh);
  document.addEventListener("keydown", pauseRefresh);
  document.addEventListener("scroll", throttledScroll, {passive: true});
  document.addEventListener("focusin", pauseRefresh);
  setInterval(function () {
    if (_userPaused || paused) return;
    doRefresh(false);
  }, 30000);
})();
</script>
</body></html>"""


class Server(http.server.ThreadingHTTPServer):
    daemon_threads = True


# ---------------------------------------------------------------- background starred pull
#
# The WASM plugin can't make HTTP calls (30s deadline with ~25s startup).
# This background thread pulls the starred list from the Subsonic API on a
# timer and caches results in a JSON file. The WASM plugin reads the file.

STARRED_CACHE_PATH = os.environ.get(
    "STARRED_CACHE", "/data/nd/plugins/nd-organizer/storage/starred_cache.json"
)
_starred_cache = {}  # song_id -> {id, title, artist, path, mbid}
_starred_credentials = {}  # user, baseUrl, password — set by POST /starred/pull


def _starred_pull_thread():
    """Background thread: pull starred list from Subsonic API every 5 min."""
    import threading
    while True:
        time.sleep(300)  # 5 minutes
        _do_starred_pull()


def _do_starred_pull():
    """Pull starred list from Subsonic API and cache to JSON file."""
    creds = _starred_credentials
    if not creds:
        return
    user = creds.get("user", "")
    base_url = creds.get("baseUrl", "")
    password = creds.get("password", "")
    if not user or not base_url or not password:
        return
    try:
        # Step 1: get starred list
        starred_url = "%s/rest/getStarred2?u=%s&v=1.16.1&c=nd-organizer-webhook&f=json&p=%s" % (
            base_url.rstrip("/"), user, password)
        with urllib.request.urlopen(starred_url, timeout=30) as r:
            data = json.loads(r.read().decode("utf-8", "replace"))
        songs = data.get("subsonic-response", {}).get("starred2", {}).get("song", [])
        if not songs:
            log.info("starred pull: no starred songs found")
            return
        # Step 2: resolve paths for each song
        resolved = []
        for song in songs:
            song_id = song.get("id", "")
            if not song_id:
                continue
            try:
                song_url = "%s/rest/getSong?id=%s&u=%s&v=1.16.1&c=nd-organizer-webhook&f=json&p=%s" % (
                    base_url.rstrip("/"), song_id, user, password)
                with urllib.request.urlopen(song_url, timeout=10) as r:
                    song_json = json.loads(r.read().decode("utf-8", "replace"))
                song_data = song_json.get("subsonic-response", {}).get("song", {})
                path = song_data.get("path", "")
                if path:
                    resolved.append({
                        "id": song_id,
                        "title": song.get("title", ""),
                        "artist": song.get("artist", ""),
                        "path": path,
                        "mbid": song.get("mbid", ""),
                        # Numeric Navidrome rating (0-5) — the plugin seeds
                        # from it instead of the fixed loved-floor when set.
                        "rating": song_data.get("rating", 0),
                    })
            except Exception:
                continue
        # Step 3: cache to file
        os.makedirs(os.path.dirname(STARRED_CACHE_PATH), exist_ok=True)
        with open(STARRED_CACHE_PATH, "w", encoding="utf-8") as f:
            json.dump({"songs": resolved, "count": len(resolved), "ts": time.time()}, f)
        log.info("starred pull: cached %d songs to %s", len(resolved), STARRED_CACHE_PATH)
    except Exception as e:
        log.warning("starred pull failed: %s", e)


if __name__ == "__main__":
    _backup_mod.bind(sys.modules[__name__])
    _history_mod.bind(sys.modules[__name__])
    if "--self-check" in sys.argv:
        rec = {"seq": 1, "from_dir": "Album", "to_dir": "Artist/Album (2020)",
               "file_renames": [{"from": "01 - Old.flac", "to": "01 - New.flac"}],
               "nfo_written": "Artist/Album (2020)/album.nfo",
               "nfo_backup": "backup:run-1:1"}
        html = _rollback_detail_html([rec], False)
        assert "Rollback will restore:" in html
        assert "1 file rename(s) reverted" in html
        assert "1 folder move(s) reversed" in html
        assert "1 album.nfo file(s) restored from their backups" in html
        assert "audio tag contents are not reverted" in html
        assert "01 - Old.flac" in html and "01 - New.flac" in html
        assert "Original content backed up" in html or "original content backed up" in html
        done_html = _rollback_detail_html([rec], True)
        assert "Rollback restored:" in done_html and "will restore" not in done_html
        nb = dict(rec, nfo_backup=None)
        nb_html = _rollback_detail_html([nb], False)
        assert "touched without a backup" in nb_html
        assert "left as-is (no backup was taken)" in nb_html
        exp = _rollback_detail_html([], False, {"libraryId": 2, "mode": "apply"})
        assert "library 2" in exp and "can no longer" in exp
        # backup format roundtrip: build a zip, read it back through the same
        # helpers the restore path uses
        buf = io.BytesIO()
        with zipfile.ZipFile(buf, "w") as zf:
            zf.writestr("manifest.json", json.dumps({"version": BACKUP_VERSION}))
            zf.writestr("config.json", json.dumps(
                {"mode": "Apply", "overwriteArt": False, "backupEveryDays": 7}))
            # same call shape as run_backup (force_zip64 streaming write)
            with zf.open("kv.jsonl", "w", force_zip64=True) as out:
                out.write((json.dumps({"k": "scan.unverified.1", "v": "YQ==", "t": 60}) + "\n").encode())
                out.write((json.dumps({"k": "tasklog", "v": "", "t": 0}) + "\n").encode())
        buf.seek(0)
        with zipfile.ZipFile(buf) as zf:
            m = json.loads(zf.read("manifest.json"))
            assert m["version"] == BACKUP_VERSION
            cfg = json.loads(zf.read("config.json"))
            assert cfg["overwriteArt"] is False and cfg["backupEveryDays"] == 7
            rows = list(_iter_kv_lines(zf.open("kv.jsonl")))
            assert rows == [{"k": "scan.unverified.1", "v": "YQ==", "t": 60},
                            {"k": "tasklog", "v": "", "t": 0}], rows
        # config restore plan: json() params keep real JSON types (the string
        # '"false"' failed Navidrome schema validation once already)
        stmts = _config_restore_plan('{"mode": "DryRun"}',
                                     {"mode": "Apply", "overwriteArt": False})
        assert len(stmts) == 1 and "json_set(json(config)" in stmts[0][0]
        assert stmts[0][0].count("json(?)") == 2
        assert stmts[0][1] == ['"Apply"', "false"], stmts[0][1]
        assert _config_restore_plan(None, {"mode": "Apply"}) == [
            ("UPDATE plugin SET config = ? WHERE id = 'nd-organizer'",
             ['{"mode": "Apply"}'])]
        assert _config_restore_plan('{"a":1}', {}) == []
        # UI restore trigger sanity: absolute .zip path only
        assert valid_restore_path("/music/backups/nd-organizer-backup-x.zip")
        assert not valid_restore_path("backups/x.zip")
        assert not valid_restore_path("/music/x.txt")
        assert not valid_restore_path("/music/../etc/x.zip")
        # >60 keys must split: sqlite caps json_set at 127 function args, and
        # every statement must stay scoped to our plugin row
        big = {("key%03d" % i): i for i in range(156)}
        stmts3 = _config_restore_plan('{"x":1}', big)
        assert len(stmts3) == 3, len(stmts3)
        assert all(s.count("json(?)") <= 60 and s.endswith("WHERE id = 'nd-organizer'")
                   for s, _ in stmts3)
        # history sync: audioscrobbler sig, row shaping, push params
        sig = as_api_sig("secret", {"method": "x", "b": "2", "a": "1"})
        assert sig == hashlib.md5(b"a1b2methodxsecret").hexdigest(), sig
        hrows = _as_recent_rows({"recenttracks": {"track": [
            {"name": "T", "artist": {"#text": "A", "mbid": "m1"},
             "album": {"#text": "Al", "mbid": "m2"}, "mbid": "m3",
             "date": {"uts": "1700000000"}},
            {"name": "T2", "artist": {"name": "A2"},
             "album": {"#text": "Al2"}, "mbid": "",
             "date": {"#text": "11 Nov 2026 16:53 GMT"}},
            {"name": "Now Playing", "artist": {"#text": "A"}},
        ]}})
        assert len(hrows) == 2, hrows
        assert hrows[0]["listened_at"] == 1700000000
        assert hrows[0]["recording_mbid"] == "m3" and hrows[0]["album"] == "Al"
        assert hrows[1]["artist"] == "A2" and hrows[1]["listened_at"] > 1700000000
        assert hrows[1]["recording_mbid"] is None
        lbrows = _lb_rows([{"listened_at": 1700000001, "track_metadata": {
            "artist_name": "A", "track_name": "T", "release_name": "R",
            "additional_info": {"recording_mbid": "x", "spotify_id": "s"}}}])
        assert lbrows[0]["album"] == "R" and lbrows[0]["recording_mbid"] == "x"
        assert lbrows[0]["extra"] == {"spotify_id": "s"}
        sp = _as_scrobble_params([{"artist": "A", "track": "T", "listened_at": 5,
                                   "album": "Al", "recording_mbid": None}])
        assert sp["artist[0]"] == "A" and sp["timestamp[0]"] == "5"
        assert sp["album[0]"] == "Al" and "mbid[0]" not in sp
        assert _as_api_error({"error": 4, "message": "Invalid authentication token supplied"}) == \
            ("Invalid authentication token supplied", 4)
        assert _as_api_error({"recenttracks": {}}) is None
        assert _as_api_error({"error": {"code": 9, "message": "x"}}) == ("x", 9)
        assert callable(_backup_mod.radio_db_connect) and _backup_mod.MAX_ENTRIES == MAX_ENTRIES
        print("ok")
        sys.exit(0)
    load_log()
    log.info("=" * 60)
    log.info("nd-organizer-webhook starting")
    log.info("listening on 0.0.0.0:%d", PORT)
    log.info("log file: %s", LOGFILE)
    log.info("reloaded %d prior events from log", len(entries))
    log.info("waiting for the Navidrome plugin to POST reports/status to this URL")
    log.info("integrations panel is driven by the plugin's status JSON (no keys stored here)")
    log.info("=" * 60)
    # Start background starred pull thread
    threading.Thread(target=_starred_pull_thread, daemon=True).start()
    # Listen-history hub: pull Last.fm/Libre.fm/ListenBrainz + mirror pushes
    threading.Thread(target=_history_sync_thread, daemon=True).start()
    Server(("0.0.0.0", PORT), Handler).serve_forever()
