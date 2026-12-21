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
            stats = ("<div class='sc-stats'><span>requests <b>%s</b></span>"
                     "<span>last <b>%s</b></span><span>skip-heavy <b>%s</b></span>"
                     "<span>weights <b>%s</b></span><span>keywords <b>%s</b></span>"
                     "<span>kw filter <b>%s</b></span><span>limit <b>%s</b></span></div>") % (
                status.get("requests", 0), _fmt_ts(status.get("lastRequest")),
                status.get("excluded", 0), status.get("weights", 0),
                len(status.get("keywords") or []),
                "on" if status.get("keywordFilter") else "off",
                esc(status.get("skipMode", "none")))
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
    # Check if MySQL is actually in use by looking at the latest status
    mysql_in_use = False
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
            card = _sidecar_card(name, _fetch_json(name, port, "/health", _sidecar_status), _fetch_logs(name, port))
        if card:
            out.append(card)
    out.append(audiomuse_card())
    if not out:
        return "<div class='note'>No sidecar is running.</div>"
    return "".join(out)


# ---------------------------------------------------------------- internet radio
#
# Radio panel driven by the radio management (built into webhook) (WB2024/Add-Navidrome-
# Radios): search/add internet radio stations straight into Navidrome's `radio`
# table. Hidden when the sidecar is unreachable.

def radio_html():
    """Internet radio panel: existing stations + AJAX search/add/remove/rename.
    All operations use local functions (radio sidecar merged into webhook)."""
    if not radio_table_exists():
        return ("<div class='card now'><h2>Internet radio</h2>"
                "<div class='note'>Navidrome radio table not found — mount navidrome.db at %s.</div></div>") % RADIO_DB_PATH
    out = "<div class='card now'><h2>Internet radio</h2>"
    # --- Station list with Remove + Rename ---
    stations = radio_list_stations()
    rows = ""
    for s in stations[:50]:
        n = esc(s.get("name", "?"))
        u = esc(s.get("url", ""))
        name_json = json.dumps(s.get("name", "")).replace('&', '&amp;').replace('"', '&quot;')
        url_json = json.dumps(s.get("url", "")).replace('&', '&amp;').replace('"', '&quot;')
        rows += ("<div class='fh'><b>%s</b> <span class='dim'>%s</span>"
                 " <button class='radio-rm' onclick='radioRemove(%s,%s)'>Remove</button>"
                 "</div>") % (n, u, name_json, url_json)
    out += "<div class='sc-stats'><span>stations <b>%d</b></span></div>" % len(stations)
    out += "<div class='np-head'>Stations</div><div id='radio-stations'>"
    if rows:
        out += rows
    else:
        out += "<div class='note'>None yet — search below.</div>"
    out += "</div>"
    # --- Search form (AJAX) ---
    out += ("<form class='radio-search' onsubmit='return radioSearch(event)'>"
            "<input type='text' id='radioQ' placeholder='Search name / genre / country' autocomplete='off'>"
            "<select id='radioType'><option value='byname'>Name</option>"
            "<option value='bytag'>Genre</option>"
            "<option value='bycountry'>Country</option></select>"
            "<button type='submit'>Search</button></form>"
            "<div id='radioResults'></div>")
    # --- Inline JavaScript ---
    out += ("<script>"
            "function esc(s){return s.replace(/&/g,'&amp;').replace(/</g,'&lt;').replace(/>/g,'&gt;').replace(/\"/g,'&quot;')}"
            "function jq(s){return JSON.stringify(s).replace(/&/g,'&amp;').replace(/\"/g,'&quot;')}"
            "function radioSearch(e){"
            "  e.preventDefault();"
            "  var q=document.getElementById('radioQ').value.trim();"
            "  var t=document.getElementById('radioType').value;"
            "  if(!q){return false}"
            "  var el=document.getElementById('radioResults');"
            "  el.innerHTML='<div class=\"note\">Searching...</div>';"
            "  fetch('/radio-lookup?q='+encodeURIComponent(q)+'&type='+encodeURIComponent(t))"
            "    .then(function(r){return r.json()})"
            "    .then(function(d){"
            "      var results=d.results||[];"
            "      if(!results.length){el.innerHTML='<div class=\"note\">No results for \"'+esc(q)+'\"</div>';return}"
            "      var h='<div class=\"np-head\">Results</div>';"
            "      results.slice(0,20).forEach(function(s){"
            "        var nn=jq(s.name);var u=jq(s.url);var hp=jq(s.homepage||'');"
            "        h+='<div class=\"fh\"><b>'+esc(s.name||'')+'</b> <span class=\"dim\">'+esc((s.tags||'').substring(0,35))+'</span>'"
            "          +'<button class=\"radio-add\" onclick=\"radioAdd(this,'+nn+','+u+','+hp+')\">Add</button></div>';"
            "      });"
            "      el.innerHTML=h;"
            "    }).catch(function(){el.innerHTML='<div class=\"note\">Search failed.</div>'});"
            "  return false;"
            "}"
            "function radioAdd(btn,name,url,hp){"
            "  var orig=btn.textContent;btn.disabled=true;btn.innerHTML='<span class=\"spin\"></span> Adding...';"
            "  fetch('/radio-add',{method:'POST',headers:{'Content-Type':'application/json'},"
            "    body:JSON.stringify({stations:[{name:name,url:url,homepage:hp||''}]})"
            "  }).then(function(r){return r.json()}).then(function(d){"
            "    if(d.errors&&d.errors.length) alert('Error: '+d.errors.join('; '));"
            "    else if(!d.ok&&d.error) alert(d.error);"
            "    radioRefreshList();"
            "  }).catch(function(e){alert('Add failed: '+e);})"
            "  .finally(function(){btn.disabled=false;btn.textContent=orig;});"
            "}"
            "function radioRemove(name,url){"
            "  if(!confirm('Remove '+name+'?'))return;"
            "  fetch('/radio-remove',{method:'POST',headers:{'Content-Type':'application/json'},"
            "    body:JSON.stringify({name:name,url:url})"
            "  }).then(function(){radioRefreshList()});"
            "}"
            "function radioRefreshList(){"
            "  fetch('/radio-list',{headers:{'Accept':'application/json'}})"
            "  .then(function(r){return r.json()}).then(function(d){"
            "    var el=document.getElementById('radio-stations');"
            "    if(!el)return;"
            "    var st=d.stations||[];"
            "    if(!st.length){el.innerHTML='<div class=\"note\">No stations configured.</div>';return;}"
            "    var h='';"
            "    st.forEach(function(s){"
            "    var nj=jq(s.name);var uj=jq(s.url);"
            "      h+='<div class=\"fh\"><b>'+esc(s.name)+'</b> <span class=\"dim\">'+esc(s.url)+'</span>'"
            "        +'<button class=\"radio-rm\" onclick=\"radioRemove('+nj+','+uj+')\">x</button>'"
            "        +'</div>';"
            "    });"
            "    el.innerHTML=h;"
            "  }).catch(function(){});"
            "}"
            "</script>")
    out += "</div>"
    return out


# ---------------------------------------------------------------- smart playlists
#
# Build and manage Navidrome .nsp smart playlists directly from the dashboard.
# No third-party tools required — the JSON rule format is generated server-side
# and saved to the configured playlist directory.

SMART_PRESETS = [
    {"name": "Recently Played", "comment": "Tracks played in the last 30 days",
     "all": [{"inTheLast": {"lastplayed": 30}}], "sort": "-lastplayed"},
    {"name": "Most Played", "comment": "Top 100 most-played tracks",
     "all": [{"gt": {"playcount": 0}}], "sort": "-playcount", "limit": 100},
    {"name": "Loved Tracks", "comment": "All favourited tracks",
     "all": [{"is": {"loved": True}}], "sort": "-dateadded"},
    {"name": "Top Rated", "comment": "Tracks rated 4+ stars",
     "all": [{"gt": {"rating": 3}}], "sort": "-rating"},
    {"name": "Never Played", "comment": "Tracks you haven't heard yet",
     "all": [{"or": [{"is": {"playcount": 0}}, {"is": {"lastplayed": 0}}]}], "sort": "random"},
    {"name": "Recently Added", "comment": "Newest additions to your library",
     "all": [{"inTheLast": {"dateadded": 30}}], "sort": "-dateadded"},
    {"name": "FLAC Only", "comment": "Lossless files only",
     "all": [{"is": {"filetype": "flac"}}], "sort": "random"},
    {"name": "High Energy", "comment": "BPM above 140",
     "all": [{"gt": {"bpm": 140}}], "sort": "-bpm"},
    {"name": "Chill", "comment": "BPM under 100",
     "all": [{"lt": {"bpm": 100}}], "sort": "bpm", "limit": 50},
    {"name": "Favourite Albums", "comment": "Loved tracks from albums with 3+ loved tracks",
     "all": [{"is": {"loved": True}}, {"gt": {"rating": 3}}], "sort": "-rating"},
    {"name": "Short and Sweet", "comment": "Tracks under 3 minutes",
     "all": [{"lt": {"duration": 180}}], "sort": "random"},
    {"name": "Epic Tracks", "comment": "Tracks over 6 minutes",
     "all": [{"gt": {"duration": 360}}], "sort": "-duration"},
    {"name": "Classics", "comment": "Released before 1990, still loved",
     "all": [{"lt": {"year": 1990}}, {"is": {"loved": True}}], "sort": "-year"},
    {"name": "Recent Favourites", "comment": "Loved tracks added in the last 90 days",
     "all": [{"is": {"loved": True}}, {"inTheLast": {"dateadded": 90}}], "sort": "-dateadded"},
    {"name": "Deep Cuts", "comment": "Unplayed album tracks (track 5+)",
     "all": [{"gt": {"track": 4}}, {"is": {"playcount": 0}}], "sort": "+year,-track"},
]


def playlist_dir():
    """Ensure the playlist directory exists and return it."""
    d = PLAYLIST_DIR
    os.makedirs(d, exist_ok=True)
    return d


def list_playlists():
    """List all .nsp files in the playlist directory."""
    d = playlist_dir()
    if not os.path.isdir(d):
        return []
    out = []
    for f in sorted(os.listdir(d)):
        if f.endswith(".nsp"):
            try:
                with open(os.path.join(d, f), "r", encoding="utf-8") as fh:
                    data = json.load(fh)
                out.append({"file": f, "name": data.get("name", f), "comment": data.get("comment", "")})
            except Exception:
                out.append({"file": f, "name": f, "comment": "(invalid)"})
    return out


def save_playlist(name, comment, nsp_body):
    """Save a smart playlist as a .nsp JSON file. Returns (ok, filename, error)."""
    d = playlist_dir()
    safe_name = "".join(c if c.isalnum() or c in "-_ " else "_" for c in name).strip()[:60]
    if not safe_name:
        return False, "", "invalid playlist name"
    filename = f"{safe_name}.nsp"
    path = os.path.join(d, filename)
    body = {"name": name, "comment": comment}
    body.update(nsp_body)
    try:
        with open(path, "w", encoding="utf-8") as fh:
            json.dump(body, fh, indent=2, ensure_ascii=False)
        log.info("playlist saved: %s (%d rules)", filename, len(nsp_body.get("all", nsp_body.get("any", []))))
        return True, filename, ""
    except Exception as e:
        return False, "", str(e)


def delete_playlist(filename):
    """Delete a .nsp file. Returns (ok, error, playlist_name)."""
    if not filename.endswith(".nsp"):
        return False, "must be a .nsp file", ""
    path = os.path.join(playlist_dir(), filename)
    name = filename[:-4]
    try:
        with open(path, "r", encoding="utf-8") as fh:
            name = json.load(fh).get("name") or name
    except Exception:
        pass  # ponytail: fall back to the file stem if content is unreadable
    try:
        os.remove(path)
        log.info("playlist deleted: %s", filename)
        return True, "", name
    except Exception as e:
        return False, str(e), ""


def playlist_html():
    """Smart Playlist panel: list existing + create new / deploy presets."""
    out = "<div class='card now'><h2>Smart Playlists</h2>"
    pl = list_playlists()
    rows = ""
    for p in pl[:30]:
        nm = esc(p.get("name", "?"))
        cm = esc(p.get("comment", "")[:40])
        fn = esc(p.get("file", ""))
        rows += ("<div class='fh'><b>%s</b> <span class='dim'>%s</span>"
                 "<button class='radio-rm' onclick=\"playlistDelete('%s')\">Remove</button></div>") % (nm, cm, fn)
    out += "<div class='sc-stats'><span>playlists <b>%d</b></span></div>" % len(pl)
    out += "<div class='np-head'>Saved Playlists</div><div id='playlist-list'>"
    if rows:
        out += rows
    else:
        out += "<div class='note'>None yet — create one or deploy a preset.</div>"
    out += "</div>"
    # Preset deploy
    out += ("<div class='np-head'>Presets</div>"
            "<select id='presetSelect' class='radio-search'>"
            "<option value=''>Choose a preset...</option>")
    for p in SMART_PRESETS:
        out += "<option value='%s'>%s — %s</option>" % (esc(p['name']), esc(p['name']), esc(p['comment']))
    out += "</select><button class='radio-rm' onclick='deployPreset()'>Deploy</button>"
    # Create new (simple rule builder)
    out += ("<div class='np-head'>Create New</div>"
            "<form class='radio-search' onsubmit='return createPlaylist(event)'>"
            "<input id='plName' placeholder='Playlist name' style='width:180px'>"
            "<input id='plComment' placeholder='Description (optional)' style='width:180px'>"
            "<select id='plField'><option value='loved'>Loved</option>"
            "<option value='rating'>Rating</option><option value='playcount'>Play Count</option>"
            "<option value='year'>Year</option><option value='genre'>Genre</option>"
            "<option value='bpm'>BPM</option><option value='duration'>Duration (s)</option>"
            "<option value='albumartist'>Artist</option><option value='album'>Album</option>"
            "<option value='filetype'>File Type</option></select>"
            "<select id='plOp'><option value='gt'>&gt;</option>"
            "<option value='lt'>&lt;</option><option value='is'>equals</option>"
            "<option value='contains'>contains</option></select>"
            "<input id='plVal' placeholder='value' style='width:120px'>"
            "<button type='submit'>Save</button></form>")
    out += ("<script>"
            "function playlistSave(name,comment,body){"
            "  fetch('/playlist-save',{method:'POST',headers:{'Content-Type':'application/json'},"
            "    body:JSON.stringify({name:name,comment:comment,nsp:body})"
            "  }).then(function(r){return r.json()})"
            "  .then(function(d){if(!d.ok)alert(d.error||'Save failed');playlistRefreshList();})"
            "  .catch(function(){alert('Save failed');});"
            "}"
            "function playlistDelete(file){"
            "  if(!confirm('Delete '+file+'?'))return;"
            "  fetch('/playlist-delete',{method:'POST',headers:{'Content-Type':'application/json'},"
            "    body:JSON.stringify({file:file})"
            "  }).then(function(r){return r.json()})"
            "  .then(function(d){if(!d.ok)alert(d.error||'Delete failed');playlistRefreshList();})"
            "  .catch(function(){alert('Delete failed');});"
            "}"
            "function playlistRefreshList(){"
            "  fetch('/playlist-list').then(function(r){return r.json()})"
            "  .then(function(d){"
            "    var el=document.getElementById('playlist-list');"
            "    if(!el)return;"
            "    var pls=d.playlists||[];"
            "    if(!pls.length){el.innerHTML='<div class=\"note\">None yet - create one or deploy a preset.</div>';return;}"
            "    var h='';"
            "    pls.forEach(function(p){"
            "      h+='<div class=\"fh\"><b>'+esc(p.name||'')+'</b> <span class=\"dim\">'+esc((p.comment||'').substring(0,40))+'</span>"
            "      <button class=\"radio-rm\" onclick=\"playlistDelete(\\''+esc(p.file||'')+'\\')\">Remove</button></div>';"
            "    });"
            "    el.innerHTML=h;"
            "  }).catch(function(){});"
            "}"
            "function deployPreset(){"
            "  var s=document.getElementById('presetSelect').value;"
            "  if(!s)return;"
            "  fetch('/playlist-presets?action=deploy&name='+encodeURIComponent(s))"
            "    .then(function(r){return r.json()})"
            "    .then(function(d){alert(d.ok?'Deployed: '+d.filename:d.error);playlistRefreshList()})"
            "    .catch(function(){alert('Deploy failed')});"
            "}"
            "function createPlaylist(e){"
            "  e.preventDefault();"
            "  var n=document.getElementById('plName').value.trim();"
            "  var c=document.getElementById('plComment').value.trim();"
            "  var field=document.getElementById('plField').value;"
            "  var op=document.getElementById('plOp').value;"
            "  var val=document.getElementById('plVal').value.trim();"
            "  if(!n||!field||!op||!val){alert('Fill all fields');return}"
            "  var NUM={rating:1,playcount:1,year:1,bpm:1,duration:1,track:1};"
            "  var num=Number(val);"
            "  if(NUM[field]&&isNaN(num)){alert('This field needs a number');return}"
            # Navidrome criteria is operator-first: {"gt":{"playcount":10}}.
            "  var rule={}; rule[op]={};"
            "  rule[op][field]=NUM[field]?num:(field==='loved'?(val==='true'||val==='1'||val==='yes'):val);"
            "  var nsp={name:n,comment:c,all:[rule]};"
            "  playlistSave(n,c,nsp);"
            "}"
            "</script>")
    out += "</div>"
    return out


# ---------------------------------------------------------------- internet radio
#
# Internet radio management built into the webhook (no separate sidecar needed).
# Uses Navidrome's SQLite radio table directly. Search via Radio-Browser API.

def radio_db_connect():
    import sqlite3
    conn = sqlite3.connect(RADIO_DB_PATH, timeout=10)
    conn.row_factory = sqlite3.Row
    # Enable WAL mode and set busy timeout to handle concurrent access
    conn.execute("PRAGMA journal_mode=WAL")
    conn.execute("PRAGMA busy_timeout=5000")
    return conn

def radio_table_exists():
    try:
        conn = radio_db_connect()
        cur = conn.cursor()
        cur.execute("SELECT name FROM sqlite_master WHERE type='table' AND name='radio'")
        ok = cur.fetchone() is not None
        conn.close()
        return ok
    except Exception:
        return False

def radio_rb_get(path):
    import urllib.request as _ur
    url = RADIO_BROWSER_API.rstrip("/") + path
    req = _ur.Request(url, headers={"User-Agent": "nd-organizer-webhook/1.0", "Accept": "application/json"})
    with _ur.urlopen(req, timeout=15) as r:
        return json.loads(r.read().decode("utf-8", "replace"))

def radio_search(query, search_type="byname", limit=30):
    if search_type == "top":
        return radio_rb_get(f"/stations/topvote/{max(1, limit)}")
    q = urllib.parse.quote(query)
    return radio_rb_get(f"/stations/{search_type}/{q}?limit={max(1, limit)}&hidebroken=true")

def radio_station_exists(cur, name, url):
    cur.execute("SELECT id FROM radio WHERE name = ? OR stream_url = ?", (name, url))
    return cur.fetchone() is not None

def radio_add_stations(stations):
    import base64, hashlib
    added = 0
    skipped = 0
    errors = []
    try:
        if not os.path.exists(RADIO_DB_PATH):
            errors.append(f"database not found: {RADIO_DB_PATH}")
            return added, skipped, errors
        conn = radio_db_connect()
        cur = conn.cursor()
        # Verify radio table exists
        cur.execute("SELECT name FROM sqlite_master WHERE type='table' AND name='radio'")
        if cur.fetchone() is None:
            errors.append("radio table does not exist in navidrome.db")
            conn.close()
            return added, skipped, errors
        for st in stations:
            name = (st.get("name") or "").strip()
            url = (st.get("url") or st.get("stream_url") or "").strip()
            if not name or not url:
                continue
            if radio_station_exists(cur, name, url):
                skipped += 1
                continue
            unique = f"{name}{datetime.now(timezone.utc).isoformat()}"
            station_id = base64.b64encode(hashlib.md5(unique.encode()).digest()).decode().rstrip("=").replace("+", "-").replace("/", "_")[:22]
            ts = datetime.now(timezone.utc).strftime("%Y-%m-%d %H:%M:%S.%f")
            homepage = (st.get("homepage") or "").strip()
            cur.execute(
                "INSERT INTO radio (id, name, stream_url, home_page_url, created_at, updated_at) "
                "VALUES (?, ?, ?, ?, ?, ?)",
                (station_id, name, url, homepage, ts, ts),
            )
            added += 1
        conn.commit()
        conn.close()
    except Exception as e:
        errors.append(str(e))
    return added, skipped, errors

def radio_list_stations():
    try:
        conn = radio_db_connect()
        cur = conn.cursor()
        cur.execute("SELECT name, stream_url FROM radio ORDER BY name")
        rows = [{"name": r["name"], "url": r["stream_url"]} for r in cur.fetchall()]
        conn.close()
        return rows
    except Exception:
        return []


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


def kv_op(op, **kw):
    """One read against the mysql KV sidecar; returns the response dict or
    None (plugin not on mysql / sidecar down / no config). 15s cache."""
    ck = op + "|" + json.dumps(kw, sort_keys=True, default=str)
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
    return p.startswith("/") and p.endswith(".zip") and ".." not in p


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
        with zipfile.ZipFile(part, "w", zipfile.ZIP_DEFLATED, allowZip64=True) as zf:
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


# ---------------------------------------------------------------- listen history sync
#
# The hub: pull every play the configured services know about (Last.fm,
# Libre.fm, ListenBrainz) into the sidecar's listen_history table, refresh
# per-service metrics snapshots, and mirror plays the push targets lack.
# Runs in a dedicated daemon thread - full backfills paginate across cycles
# (page cursors live in listen_source_state), never blocking the dashboard.

HISTORY_SOURCES = ("lastfm", "librefm", "listenbrainz")
HISTORY_METRICS_AGE = 86400     # refresh metrics at most once a day
_HISTORY_PULL_BUDGET = 45       # seconds of pagination per source per cycle
_HISTORY_PUSH_BATCH = 50        # plays per push request
_HISTORY_PUSH_CYCLE_CAP = 500   # plays per target per cycle
_as_sessions = {}               # provider -> scrobble session key (process-local)


def history_settings():
    cfg = plugin_config() or {}
    enabled = cfg.get("historySyncEnabled") in (True, "true", "1", "on")

    def _csv(key):
        return [s.strip().lower() for s in str(cfg.get(key) or "").split(",") if s.strip()]

    try:
        minutes = max(15, int(cfg.get("historySyncMinutes") or 60))
    except (TypeError, ValueError):
        minutes = 60
    return enabled, _csv("historySyncSources"), _csv("historySyncPush"), minutes


def history_state_get(source):
    r = kv_op("history_state_get", source=source)
    return (r or {}).get("state") or {}


def history_state_set(source, state):
    kv_op("history_state_set", source=source, state=state)


# ---- Audioscrobbler 2.0 (Last.fm and Libre.fm share every line of code) ----

def _as_base(provider):
    return "https://libre.fm" if provider == "librefm" else "https://ws.audioscrobbler.com"


def as_api_sig(secret, params):
    items = sorted((k, str(v)) for k, v in params.items() if k not in ("api_sig", "format"))
    return hashlib.md5(("".join(k + v for k, v in items) + secret).encode("utf-8")).hexdigest()


def _as_api_error(data):
    """Audioscrobbler error payloads: {"error": <int>, "message": str} (Libre.fm
    and Last.fm both use the int form; tolerate a nested dict too). Returns
    (message, code) or None when data is not an error."""
    if not isinstance(data, dict) or not data.get("error"):
        return None
    err = data["error"]
    if isinstance(err, dict):
        return err.get("message"), err.get("code")
    return data.get("message"), err


def _as_call(provider, method, params, sk=None, timeout=30):
    cfg = plugin_config() or {}
    api_key = str(cfg.get("lastfmApiKey") or "")
    secret = str(cfg.get("lastfmApiSecret") or "")
    if provider == "librefm":
        # Libre.fm issues its own API keys; last.fm keys are rejected there
        # with "Invalid authentication token supplied (4)".
        api_key = str(cfg.get("librefmApiKey") or "") or api_key
        secret = str(cfg.get("librefmApiSecret") or "") or secret
    try:
        # Read methods go unsigned; auth.* always needs an api_sig — sent as
        # a signed POST (auth.getMobileSession via unsigned GET = error 6).
        if sk is None and not method.startswith("auth."):
            q = {"method": method, "api_key": api_key, "format": "json"}
            q.update({k: str(v) for k, v in params.items()})
            url = _as_base(provider) + "/2.0/?" + urllib.parse.urlencode(q)
            with urllib.request.urlopen(url, timeout=timeout) as r:
                data = json.load(r)
        else:
            body = {"method": method, "api_key": api_key, "format": "json"}
            if sk is not None:
                body["sk"] = sk
            body.update({k: str(v) for k, v in params.items()})
            body["api_sig"] = as_api_sig(secret, body)
            req = urllib.request.Request(
                _as_base(provider) + "/2.0/",
                data=urllib.parse.urlencode(body).encode(),
                headers={"Content-Type": "application/x-www-form-urlencoded"})
            with urllib.request.urlopen(req, timeout=timeout) as r:
                data = json.load(r)
    except urllib.error.HTTPError as e:
        # Both services put the API error JSON in the body of a 4xx response;
        # without this we only ever see "HTTP Error 400: Bad Request".
        try:
            msg, code = _as_api_error(json.loads(e.read().decode("utf-8", "replace")))
        except Exception:
            msg, code = None, None
        raise RuntimeError("%s %s: %s (%s)" % (
            provider, method, msg or e.reason, code or e.code)) from None
    if _as_api_error(data) is not None:
        msg, code = _as_api_error(data)
        raise RuntimeError("%s %s: %s (%s)" % (provider, method, msg, code))
    return data


def as_session(provider):
    """auth.getMobileSession per provider. Libre.fm falls back to the last.fm
    password when no dedicated one is set (same-account users)."""
    if provider in _as_sessions:
        return _as_sessions[provider]
    cfg = plugin_config() or {}
    # OAuth-approved Libre.fm key (librefmSessionKey): getMobileSession is
    # broken server-side on Libre.fm (pylast #168) — use the key directly.
    if provider == "librefm":
        sk = str(cfg.get("librefmSessionKey") or "").strip()
        if sk:
            _as_sessions[provider] = sk
            return sk
    user = str(cfg.get("librefmUser" if provider == "librefm" else "lastfmUser") or "") \
        or str(cfg.get("lastfmUser") or "")
    password = str(cfg.get("librefmPassword") or "") if provider == "librefm" else ""
    if not password:
        password = str(cfg.get("lastfmPassword") or "")
    if not user or not password:
        raise RuntimeError("%s session needs a username and password" % provider)
    auth_token = hashlib.md5(
        (user + hashlib.md5(password.encode("utf-8")).hexdigest()).encode("utf-8")
    ).hexdigest()
    data = _as_call(provider, "auth.getMobileSession",
                    {"username": user, "authToken": auth_token})
    sk = ((data.get("session") or {}).get("key")) or ""
    if not sk:
        raise RuntimeError("%s getMobileSession returned no key" % provider)
    _as_sessions[provider] = sk
    return sk


def _as_recent_rows(data):
    """getRecentTracks response -> history rows; now-playing rows (no date)
    are skipped. Both Last.fm and Libre.fm return artist/album as
    {"#text": ...} (extended mode adds `name` on some shapes - accept both)."""
    rt = data.get("recenttracks") or {}
    tracks = rt.get("track") or []
    if isinstance(tracks, dict):
        tracks = [tracks]
    rows = []
    for t in tracks:
        if not isinstance(t, dict):
            continue
        date = t.get("date") or {}
        uts = date.get("uts")
        if not uts:
            # Libre.fm-style date: {"#text": "11 Nov 2026 16:53 GMT"}
            txt = date.get("#text")
            if txt:
                try:
                    uts = str(int(time.mktime(time.strptime(str(txt), "%d %b %Y %H:%M %Z"))))
                except Exception:
                    uts = None
        if not uts:
            continue
        artist = t.get("artist")
        if isinstance(artist, dict):
            artist_name = artist.get("name") or artist.get("#text") or ""
            artist_mbid = artist.get("mbid") or None
        else:
            artist_name, artist_mbid = str(artist or ""), None
        album = t.get("album")
        if isinstance(album, dict):
            album_name = album.get("name") or album.get("#text") or None
            release_mbid = album.get("mbid") or None
        else:
            album_name, release_mbid = (str(album) if album else None), None
        name = str(t.get("name") or "")
        if not artist_name or not name:
            continue
        rows.append({
            "listened_at": int(uts),
            "artist": str(artist_name),
            "track": name,
            "album": str(album_name) if album_name else None,
            "recording_mbid": t.get("mbid") or None,
            "release_mbid": release_mbid,
            "artist_mbid": artist_mbid,
            "extra": None,
        })
    return rows


def _lb_rows(listens):
    rows = []
    for ln in listens:
        if not isinstance(ln, dict):
            continue
        ts = int(ln.get("listened_at") or 0)
        meta = ln.get("track_metadata") or {}
        artist = str(meta.get("artist_name") or "")
        track = str(meta.get("track_name") or "")
        if not ts or not artist or not track:
            continue
        info = meta.get("additional_info") or {}
        extra = {k: v for k, v in info.items()
                 if k not in ("recording_mbid", "release_mbid", "artist_mbid") and v is not None}
        rows.append({
            "listened_at": ts,
            "artist": artist,
            "track": track,
            "album": str(meta.get("release_name") or "") or None,
            "recording_mbid": info.get("recording_mbid") or None,
            "release_mbid": info.get("release_mbid") or None,
            "artist_mbid": info.get("artist_mbid") or None,
            "extra": extra or None,
        })
    return rows


def _history_note_state(state, rows):
    if not rows:
        return
    ts = [r["listened_at"] for r in rows]
    state["newest"] = max(int(state.get("newest") or 0), max(ts))
    oldest = min(ts)
    prev = int(state.get("oldest") or 0)
    state["oldest"] = oldest if not prev else min(prev, oldest)


def _history_pull_as(provider, cfg, state, budget_end):
    user = str(cfg.get("librefmUser" if provider == "librefm" else "lastfmUser") or "") \
        or str(cfg.get("lastfmUser") or "")
    if not user:
        state["last_error"] = "no username configured"
        return state, 0
    inserted = 0
    while time.time() < budget_end:
        page = int(state.get("page") or 1)
        resp = _as_call(provider, "user.getRecentTracks",
                        {"user": user, "limit": 200, "page": page, "extended": 1})
        if provider == "librefm":
            # Libre.fm rate-limits reads hard; page gently or every cycle 429s.
            time.sleep(0.5)
        rows = _as_recent_rows(resp)
        for r in rows:
            r["source"] = provider
        if rows:
            r = kv_op("history_upsert", rows=rows)
            inserted += int((r or {}).get("inserted") or 0)
            _history_note_state(state, rows)
        if state.get("backfill_done"):
            break  # incremental cadence: newest page only, IGNORE dedupes
        attr = (resp.get("recenttracks") or {}).get("@attr") or {}
        try:
            total_pages = int(attr.get("totalPages") or 0)
        except (TypeError, ValueError):
            total_pages = 0
        if not rows or (total_pages and page >= total_pages):
            if not state.get("first_pass_done"):
                # One clean full sweep from page 1: earlier passes may have
                # lost pages (interrupted budgets, failed upserts). IGNORE
                # makes the re-sweep free of duplicates.
                state["first_pass_done"] = True
                state["page"] = 1
                continue
            state["backfill_done"] = True
            state["page"] = 1
            break
        state["page"] = page + 1  # resume here next cycle if the budget hits
    return state, inserted


def _history_pull_lb(cfg, state, budget_end):
    user = str(cfg.get("listenbrainzUser") or "") or str(cfg.get("lastfmUser") or "")
    if not user:
        state["last_error"] = "no username configured"
        return state, 0
    inserted = 0
    base = "https://api.listenbrainz.org/1/user/%s/listens?count=1000" % urllib.parse.quote(user)
    while time.time() < budget_end:
        if state.get("backfill_done"):
            url = base
        elif state.get("max_ts"):
            url = base + "&max_ts=%d" % int(state["max_ts"])
        else:
            url = base
        with urllib.request.urlopen(url, timeout=30) as r:
            data = json.load(r)
        listens = (data.get("payload") or {}).get("listens") or []
        rows = _lb_rows(listens)
        for r in rows:
            r["source"] = "listenbrainz"
        if rows:
            res = kv_op("history_upsert", rows=rows)
            inserted += int((res or {}).get("inserted") or 0)
            _history_note_state(state, rows)
        if state.get("backfill_done"):
            break
        if not rows:
            if not state.get("first_pass_done"):
                state["first_pass_done"] = True
                state.pop("max_ts", None)  # sweep again from the newest listen
                continue
            state["backfill_done"] = True
            break
        state["max_ts"] = min(r["listened_at"] for r in rows)
        if len(listens) < 1000:
            if not state.get("first_pass_done"):
                state["first_pass_done"] = True
                state.pop("max_ts", None)
                continue
            state["backfill_done"] = True
            break
    return state, inserted


# ---- per-service metrics (every number the APIs expose, best-effort) ----

def _history_metrics_as(provider, state):
    cfg = plugin_config() or {}
    user = str(cfg.get("librefmUser" if provider == "librefm" else "lastfmUser") or "") \
        or str(cfg.get("lastfmUser") or "")
    if not user:
        return
    m = {"refreshed_at": int(time.time())}
    try:
        m["profile"] = (_as_call(provider, "user.getInfo", {"user": user}).get("user") or {})
    except Exception as e:
        m["profile_error"] = str(e)[:200]
    try:
        loved = _as_call(provider, "user.getLovedTracks", {"user": user, "limit": 1})
        m["loved_total"] = int(((loved.get("lovedtracks") or {}).get("@attr") or {}).get("total") or 0)
    except Exception as e:
        m["loved_error"] = str(e)[:200]
    top = {}
    for method in ("user.getTopTracks", "user.getTopArtists", "user.getTopAlbums"):
        for period in ("overall", "12month", "6month", "3month", "1month"):
            key = "%s.%s" % (method.replace("user.get", "").lower(), period)
            try:
                # Pace the burst: Libre.fm 429s and times out under rapid fire.
                time.sleep(0.4)
                resp = _as_call(provider, method,
                                {"user": user, "period": period, "limit": 50}, timeout=15)
                top[key] = resp
            except Exception as e:
                top[key] = {"error": str(e)[:200]}
    m["top"] = top
    state["metrics"] = m
    state["metrics_at"] = int(time.time())


def _history_metrics_lb(cfg, state):
    user = str(cfg.get("listenbrainzUser") or "") or str(cfg.get("lastfmUser") or "")
    if not user:
        return
    q = urllib.parse.quote(user)
    m = {"refreshed_at": int(time.time())}

    def get(path, timeout=30):
        with urllib.request.urlopen("https://api.listenbrainz.org" + path, timeout=timeout) as r:
            return json.load(r)

    try:
        m["listen_count"] = (get("/1/user/%s/listen-count" % q).get("payload") or {}).get("count")
    except Exception as e:
        m["listen_count_error"] = str(e)[:200]
    for score, key in ((1, "loved_total"), (-1, "hated_total")):
        try:
            fb = get("/1/feedback/user/%s/get-feedback?score=%d&count=1000" % (q, score))
            m[key] = len(fb.get("feedback") or [])
        except Exception as e:
            m[key + "_error"] = str(e)[:200]
    # Per-period listen counts. LB removed the user top-* stats API (410 Gone),
    # so listening-activity is the richest metric they still expose.
    try:
        m["listening_activity"] = get("/1/stats/user/%s/listening-activity" % q)
    except Exception as e:
        m["listening_activity_error"] = str(e)[:200]
    state["metrics"] = m
    state["metrics_at"] = int(time.time())


# ---- mirror pushes: plays our DB has that the target lacks ----

def _as_scrobble_params(rows):
    params = {}
    for i, row in enumerate(rows):
        params["artist[%d]" % i] = row["artist"]
        params["track[%d]" % i] = row["track"]
        params["timestamp[%d]" % i] = str(row["listened_at"])
        if row.get("album"):
            params["album[%d]" % i] = row["album"]
        if row.get("recording_mbid"):
            params["mbid[%d]" % i] = row["recording_mbid"]
    return params


def _history_mark_pushed(target, rows):
    out = []
    for row in rows:
        extra = dict(row.get("extra") or {})
        extra["pushed_from"] = row.get("source")
        out.append({**row, "source": target, "extra": extra})
    kv_op("history_upsert", rows=out)


def _history_missing(target, limit):
    r = kv_op("history_missing", target=target, limit=limit)
    return (r or {}).get("rows") or []


def _history_push_as(target, cfg):
    sk = as_session(target)
    # Libre.fm rate-limits scrobble WRITES hard: reads and track.love are fine,
    # but anything bursty (50-scrobble batches, back-to-back requests, or a
    # scrobble landing seconds after the pull) trips 429/503 - even a batch of
    # 10 fails while a lone scrobble after a quiet spell succeeds. Pace it like
    # the strict API it is: one scrobble per request, long gaps, few per cycle.
    # Last.fm keeps the fast path.
    librefm = target == "librefm"
    batch = 1 if librefm else _HISTORY_PUSH_BATCH
    cap = 20 if librefm else _HISTORY_PUSH_CYCLE_CAP
    gap = 15.0 if librefm else 0.5
    if librefm:
        time.sleep(15)
    pushed = 0
    for _ in range(max(1, cap // batch)):
        rows = _history_missing(target, batch)
        if not rows:
            break
        _as_call(target, "track.scrobble", _as_scrobble_params(rows), sk=sk)
        _history_mark_pushed(target, rows)
        pushed += len(rows)
        time.sleep(gap)
    return pushed


def _history_push_lb(cfg):
    token = str(cfg.get("musicbrainzToken") or "")
    if not token:
        return 0
    pushed = 0
    for _ in range(2):  # 2 x 500 per cycle
        rows = _history_missing("listenbrainz", 500)
        if not rows:
            break
        payload = []
        for row in rows:
            meta = {"artist_name": row["artist"], "track_name": row["track"]}
            if row.get("album"):
                meta["release_name"] = row["album"]
            info = {}
            for k in ("recording_mbid", "release_mbid", "artist_mbid"):
                if row.get(k):
                    info[k] = row[k]
            if info:
                meta["additional_info"] = info
            payload.append({"listened_at": row["listened_at"], "track_metadata": meta})
        body = json.dumps({"listen_type": "import", "payload": payload}).encode()
        req = urllib.request.Request(
            "https://api.listenbrainz.org/1/submit-listens", data=body,
            headers={"Content-Type": "application/json", "Authorization": "Token " + token})
        with urllib.request.urlopen(req, timeout=30) as r:
            resp = json.load(r)
        if resp.get("status") not in (None, "ok"):
            raise RuntimeError("listenbrainz submit: %s" % resp)
        _history_mark_pushed("listenbrainz", rows)
        pushed += len(rows)
        time.sleep(1)
    return pushed


def _history_sync_cycle():
    """One round: pull each source (time-boxed), refresh stale metrics, push
    to each target. Returns (enabled, minutes, pending_backfill) - pending
    tells the thread to come back soon and keep paginating instead of idling
    for the full cadence."""
    enabled, sources, pushes, minutes = history_settings()
    if not enabled:
        return False, minutes, False
    if not _mysql_cfg(plugin_config() or {})[0]:
        log.warning("history sync: persistenceBackend is not mysql - skipping")
        return False, minutes, False
    cfg = plugin_config() or {}
    now = int(time.time())
    pending = False
    for src in sources:
        if src not in HISTORY_SOURCES:
            continue
        state = history_state_get(src)
        budget_end = time.time() + _HISTORY_PULL_BUDGET
        pulled = 0
        try:
            if src in ("lastfm", "librefm"):
                state, pulled = _history_pull_as(src, cfg, state, budget_end)
            else:
                state, pulled = _history_pull_lb(cfg, state, budget_end)
            state["last_error"] = None
        except Exception as e:
            state["last_error"] = str(e)[:300]
            log.warning("history pull %s failed: %s", src, e)
        try:
            if now - int(state.get("metrics_at") or 0) >= HISTORY_METRICS_AGE:
                if src in ("lastfm", "librefm"):
                    _history_metrics_as(src, state)
                else:
                    _history_metrics_lb(cfg, state)
        except Exception as e:
            log.warning("history metrics %s failed: %s", src, e)
        state["last_pull"] = int(time.time())
        state["total"] = int(state.get("total") or 0) + pulled
        history_state_set(src, state)
        if not state.get("backfill_done"):
            pending = True
        log.info("history pull %s: +%d plays (total %s, backfill=%s)",
                 src, pulled, state.get("total"), bool(state.get("backfill_done")))
    for tgt in pushes:
        if tgt not in ("librefm", "listenbrainz", "lastfm"):
            continue
        try:
            n = _history_push_lb(cfg) if tgt == "listenbrainz" else _history_push_as(tgt, cfg)
            if n:
                log.info("history push %s: %d plays", tgt, n)
        except Exception as e:
            log.warning("history push %s failed: %s", tgt, e)
    return True, minutes, pending


def _history_sync_thread():
    while True:
        try:
            enabled, minutes, pending = _history_sync_cycle()
        except Exception as e:
            log.error("history sync cycle failed: %s", e)
            enabled, minutes, pending = True, 5, True
        if not enabled:
            time.sleep(60)  # re-check soon so enabling in the UI takes effect fast
        elif pending:
            time.sleep(300)  # backfill in flight: keep paginating every 5 min
        else:
            time.sleep(max(15, minutes) * 60)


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
    """Sidecar liveness cards (from heartbeats + the webhook's own last
    request). Green = seen recently, red = stale/no signal. Services already
    reported by the plugin's integration checks (same endpoint) are skipped so
    they aren't shown twice, and sidecars that haven't signalled in a while are
    hidden entirely (they're not running)."""
    skip = skip or set()
    now = time.time()
    skip.update({"webhook"})  # webhook reads own log, shown separately
    cards = ""
    for name in sorted(services):
        if name.lower() in skip:
            continue
        if name.lower() == "mysql":
            continue  # MySQL is handled separately in sidecar_logs_html
        age = max(0, int(now - services[name]))
        if age > 120:
            continue  # no signal in 2 min -> not running, hide it
        label_name = name.title()
        if age < 120:
            cls, label = "ok", "UP"
        else:
            cls, label = "warn", "WEAK"
        cards += ("<div class='ig'><div class='ig-top'><span class='ig-name'>%s</span>"
                  "<span class='ig-state %s'>%s</span></div>"
                  "<span class='dim'>last signal %ds ago</span></div>") % (
            esc(label_name), cls, label, age)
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


def rollback_runs_html():
    """Every apply run ever recorded: run ID, when, what it changed, whether it
    was rolled back, and whether its undo data is still present. Run listings
    come from the never-pruned `history:` keys unioned with live `apply:`
    records, so IDs stay visible forever even after retention prunes the undo
    data."""
    # Live undo data (apply records) - the source of detail when present.
    la = kv_op("list", prefix="apply:") or {}
    keys = la.get("keys") or []
    vals = (kv_op("get_many", keys=keys) or {}).get("values") or {}
    runs = {}
    for k in keys:
        run = k[len("apply:"):].rsplit(":", 1)[0]
        try:
            rec = json.loads(base64.b64decode(vals[k]))
        except Exception:
            continue
        runs.setdefault(run, []).append(rec)
    # Persistent history summaries (never pruned with the undo data).
    hist = {}
    hkeys = (kv_op("list", prefix="history:") or {}).get("keys") or []
    if hkeys:
        hvals = (kv_op("get_many", keys=hkeys) or {}).get("values") or {}
        for k in hkeys:
            run = k[len("history:"):]
            try:
                hist[run] = json.loads(base64.b64decode(hvals[k]))
            except Exception:
                continue
    all_runs = sorted(
        set(runs) | set(hist),
        key=lambda r: max(
            [rec.get("ts", 0) for rec in runs.get(r, [])]
            + [int((hist.get(r) or {}).get("ts") or 0)]
            + [0]
        ),
        reverse=True,
    )[:100]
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
        tags = ""
        if run in done:
            tags += "<span class='tag ok'>rolled back</span>"
        elif recs:
            tags += "<span class='tag run'>undoable</span>"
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
        return ("<div class='note'>No apply runs yet - rollback data appears here "
                "as soon as a run moves files.</div>")
    return ("<div class='dim'>Set <b>rollbackRunId</b> to a run ID in the plugin settings, "
            "then run a pass to restore that run. Newest first; run IDs are kept forever, "
            "undo data expires after rollbackRetentionDays.</div>") + out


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
    """Horizontal pipeline stepper: Scan -> Verify -> Group -> Plan ->
    Preview/Apply -> Stats, highlighting where the organizer is right now."""
    steps = [("Scan", "scan"), ("Verify", "verify"), ("Group", "group"),
             ("Plan", "plan"), ("Preview" if dry else "Apply", "apply"), ("Stats", "stats")]
    idx = {"scan": 0, "verify": 1, "group": 2, "plan": 3, "apply": 4, "stats": 5}.get(phase)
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
    html += pipeline_html(phase, dry)
    if prog:
        html += "<div class='bar f'><i style='width:%d%%;background:linear-gradient(90deg,#0f3d24,#8ff0b5)'></i></div>" % prog[2]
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
            detail += "<details open><summary>report text</summary><pre>%s</pre></details>" % esc(j["text"])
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
        detail += "<details><summary>raw</summary><pre>%s</pre></details>" % esc(body)
    else:
        # Plain text / legacy report: label it with the latest known mode.
        if fallback_mode == "dryRun":
            chips.append("<span class='chip wait'>DRY RUN</span>")
        summary = entry_summary(body) or "report/log"
        detail = "<details open><summary>report / log</summary><pre>%s</pre></details>" % esc(body)

    cls = " class='e issue'" if issue else " class='e'"
    chips_html = ("<span class='e-chips'>%s</span>" % "".join(chips)) if chips else ""
    html = ("<div%s><span class='ts'>%s</span> <span class='m'>POST</span> "
            "<span class='p'>%s</span>%s") % (cls, ts, esc(path), chips_html)
    if issue:
        html += "<span class='chip issue'>%s</span>" % esc(issue)
    if summary:
        html += "<div class='sum'>%s</div>" % esc(summary)
    html += detail + "</div>"
    return html


class Handler(http.server.BaseHTTPRequestHandler):
    def _send(self, code, data):
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        body = json.dumps(data).encode()
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self._wfile_write(body)

    def _read_body(self):
        try:
            n = int(self.headers.get("Content-Length", 0))
        except ValueError:
            n = 0
        return self.rfile.read(n).decode("utf-8", "replace") if n > 0 else ""

    def do_POST(self):
        self._t0 = time.time()
        body = self._read_body()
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
            if not zip_path:
                self._send(400, {"ok": False, "error": "path to a backup zip is required"})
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
        albums_html = actions_html()
        rows = ""
        # Render only the most recent entries - iterating all 100k+ events on
        # every refresh is what was stalling the dashboard. 500 is plenty for
        # the activity feed; older events stay in the log file. entries is
        # oldest->newest (load_log appends the tail in file order), so the
        # newest live at the END - slicing [:500] pinned the feed to the
        # oldest events (days stale) instead of what is happening now.
        for ts, path, body in reversed(entries[-500:]):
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
                .replace("__NOWCARD__", now_card_html(status_j))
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
                .replace("__ROLLBACK__", rollback_runs_html())
                .replace("__TRAILOPEN__", "open" if (status_j or {}).get("inProgress") else "")
                .replace("__TRAIL__", processing_html())
                .replace("__SIDECARS__", sidecars_html)
                .replace("__RECENT__", recent_actions_html())
                .replace("__ROWS__", rows))
        data = page.encode("utf-8")
        self.send_response(200)
        self.send_header("Content-Type", "text/html; charset=utf-8")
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


PAGE = """<!DOCTYPE html><html><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>nd-organizer</title>
<link rel="icon" href="https://raw.githubusercontent.com/Lunatixz/nd-organizer/main/images/icon.png">
<style>
:root{color-scheme:dark;--bg:#0a0e1a;--surface:#111827;--surface2:#1a2332;--border:#1e2d3d;--border2:#2a3a4d;--text:#e2e8f0;--text2:#64748b;--accent:#00d4ff;--grad:linear-gradient(90deg,#2dd4bf,#22d3ee,#3b82f6,#a855f7);--green:#22c55e;--green-bg:rgba(34,197,94,.12);--red:#ef4444;--red-bg:rgba(239,68,68,.1);--yellow:#eab308;--yellow-bg:rgba(234,179,8,.1);--blue:#00d4ff;--blue-bg:rgba(0,212,255,.1);--purple:#a855f7;--purple-bg:rgba(168,85,247,.1);--radius:8px;--radius-lg:12px}
*{box-sizing:border-box}
body{background:var(--bg);color:var(--text);font:14px/1.6 -apple-system,"Segoe UI",Roboto,Helvetica,Arial,sans-serif;margin:0;min-height:100vh;-webkit-font-smoothing:antialiased}
.wrap{max-width:1080px;margin:0 auto;padding:28px 24px 60px}
header{position:sticky;top:0;z-index:30;background:rgba(10,14,26,.94);backdrop-filter:blur(8px);-webkit-backdrop-filter:blur(8px);border-bottom:1px solid var(--border);padding:10px 0 8px;margin-bottom:14px}
.hrow{display:flex;align-items:center;gap:12px;flex-wrap:wrap}
.hnav{display:flex;gap:14px;margin-left:auto;font-size:12px;flex-wrap:wrap}
.hnav a{color:var(--text2)}
.hnav a:hover{color:var(--accent);text-decoration:none}
.grad-text{background:var(--grad);-webkit-background-clip:text;background-clip:text;color:transparent}
.bannerimg{margin-bottom:16px}
.btn-grad{background:var(--grad);border:0;border-radius:var(--radius);padding:7px 16px;color:#071018;cursor:pointer;font-size:12px;font-weight:700;letter-spacing:.2px}
.btn-grad:hover{filter:brightness(1.12)}
.btn-grad:disabled{opacity:.6;cursor:default}
.kpis{display:grid;grid-template-columns:repeat(auto-fit,minmax(150px,1fr));gap:10px;margin-bottom:16px}
.kpi{background:var(--surface);border:1px solid var(--border);border-radius:var(--radius-lg);padding:14px 16px;position:relative;overflow:hidden}
.kpi::before{content:"";position:absolute;top:0;left:0;right:0;height:2px;background:var(--grad)}
.kpi b{display:block;font-size:22px;font-weight:700;color:#e6eaf1;letter-spacing:-.5px}
.kpi span{display:block;margin-top:2px;font-size:11px;color:var(--text2);text-transform:uppercase;letter-spacing:.6px}
.hero{display:grid;grid-template-columns:1fr;gap:16px;align-items:stretch;margin-bottom:16px}
.hero .card{margin-bottom:0}
.np-hero{display:flex;gap:14px;align-items:center}
.np-cover{width:104px;height:104px;border-radius:10px;object-fit:cover;background:var(--surface2);flex-shrink:0}
.np-meta{flex:1;min-width:0}
.np-title{font-size:16px;font-weight:600;color:#e6eaf1;word-break:break-word}
.np-artist{font-size:13px;color:var(--text2);margin-bottom:6px;word-break:break-word}
.np-album{font-size:12px;color:var(--text2);opacity:.75;margin-bottom:6px;word-break:break-word}
.np-badges{display:flex;gap:10px;align-items:center;font-size:12px;margin-bottom:6px}
.np-stars{letter-spacing:1px}
.np-star-on{color:#eab308}
.np-star-off{color:#39415a}
.np-love{color:#f43f5e;font-weight:600}
.np-love.off{color:var(--text2);font-weight:400}
.np-bar i{background:var(--grad);animation:none;background-size:100% 100%}
.rail{display:flex;gap:10px;overflow-x:auto;padding-bottom:8px;scroll-snap-type:x mandatory}
.acard{flex:0 0 140px;scroll-snap-align:start}
.acov{width:140px;height:140px;border-radius:10px;overflow:hidden;border:1px solid var(--border);display:flex;align-items:center;justify-content:center}
.acov img{width:100%;height:100%;object-fit:cover;display:block}
.aname{font-size:12px;color:#e6eaf1;margin-top:6px;line-height:1.35;display:-webkit-box;-webkit-line-clamp:2;-webkit-box-orient:vertical;overflow:hidden;word-break:break-word}
.adate{font-size:10px;color:var(--text2);margin-top:2px}
.pl{display:flex;align-items:center;gap:10px;padding:6px 0;border-bottom:1px solid var(--border);font-size:13px}
.pl img,.pl-ph{width:40px;height:40px;border-radius:6px;object-fit:cover;flex-shrink:0;background:var(--surface2)}
.pl .t{flex:1;min-width:0;color:#e6eaf1;word-break:break-word}
.pl .a{color:var(--text2);font-size:12px}
.fgrid{display:grid;grid-template-columns:minmax(340px,1fr) 2fr;gap:16px;align-items:start}
.fgrid .fi{display:grid;gap:16px}
@media (max-width:1100px){.fgrid{grid-template-columns:1fr}}
.played-filters{display:grid;grid-template-columns:1fr 1fr;gap:16px;align-items:stretch}
.played-filters>details{height:100%}
.played-filters .collapse-body{max-height:520px;overflow:auto}
@media (max-width:900px){.played-filters{grid-template-columns:1fr}}
.kw{display:inline-block;background:var(--surface2);border:1px solid var(--border2);border-radius:12px;padding:3px 9px;font-size:11px;color:#cbd5e1;margin:0 4px 4px 0}
h1{font-size:20px;margin:0;color:var(--accent);display:flex;align-items:center;gap:10px;font-weight:600}
h1 .dot{width:8px;height:8px;border-radius:50%;background:var(--green);display:inline-block;animation:pulse 2s infinite}
@keyframes pulse{0%,100%{opacity:1}50%{opacity:.3}}
.spin{width:12px;height:12px;border:2px solid var(--border);border-top-color:var(--accent);border-radius:50%;display:inline-block;animation:spin .7s linear infinite;vertical-align:middle;margin-right:6px}
@keyframes spin{to{transform:rotate(360deg)}}
.sub{color:var(--text2);font-size:12px;margin-top:6px;letter-spacing:.2px}
.badges{display:flex;gap:8px;margin-top:10px;flex-wrap:wrap}
.badge{background:var(--surface);border:1px solid var(--border);border-radius:16px;padding:4px 12px;font-size:12px;color:var(--text)}
.badge b{color:#e6eaf1}
.card{background:var(--surface);border:1px solid var(--border);border-radius:var(--radius-lg);padding:18px 20px;margin-bottom:16px}
details.collapse{background:var(--surface);border:1px solid var(--border);border-radius:var(--radius-lg);margin-bottom:12px;padding:14px 18px}
details.collapse summary{list-style:none;cursor:pointer;font-size:14px;color:#e6eaf1;font-weight:600;margin:0;padding:2px 0;user-select:none}
details.collapse summary::before{content:"\\25B6 ";color:var(--text2);font-size:10px;font-weight:bold;transition:transform .15s;display:inline-block;width:12px}
details.collapse[open] summary::before{transform:rotate(90deg)}
.collapse-body{margin-top:14px}
h2{font-size:14px;margin:0 0 12px;color:#e6eaf1;font-weight:600}
h2 .meta{color:var(--text2);font-size:12px;font-weight:normal;float:right}
.kv{display:flex;gap:8px;flex-wrap:wrap;align-items:center;margin-bottom:10px}
.tag{background:var(--surface2);border:1px solid var(--border);border-radius:14px;padding:3px 10px;font-size:11px;color:var(--text);font-weight:500}
.tag.run{background:var(--yellow-bg);color:var(--yellow);border-color:rgba(210,153,34,.25)}
.tag.wait{background:var(--yellow-bg);color:var(--yellow);border-color:rgba(210,153,34,.25)}
.tag.ok{background:var(--green-bg);color:var(--green);border-color:rgba(63,185,80,.25)}
.tag.bad{background:var(--red-bg);color:var(--red);border-color:rgba(248,81,73,.25)}
.tag.mode{background:var(--blue-bg);color:var(--blue);border-color:rgba(88,166,255,.25)}
.rollback{margin-top:10px;background:var(--blue-bg);border:1px solid rgba(88,166,255,.2);border-radius:var(--radius);padding:10px 14px;color:var(--blue);font-size:13px}
.rollback code{background:var(--bg);border:1px solid var(--border);border-radius:4px;padding:2px 8px;color:#e6f0ff;font-size:12px}
.plans{margin-top:10px;font-size:13px}
.plan{background:var(--surface2);border:1px solid var(--border);border-radius:var(--radius);padding:10px 14px;margin-top:8px}
.plan-k{display:inline-block;background:var(--blue-bg);color:var(--blue);border:1px solid rgba(88,166,255,.2);border-radius:4px;padding:2px 8px;font-size:11px;font-weight:600;margin-right:8px}
.plan-t{font-weight:600;color:#e6eaf1;margin-right:10px}
.moves{margin-top:6px;font-size:12px}
.move{padding:2px 0;color:var(--text)}
.mv-f{color:#f8857a}
.mv-t{color:var(--green)}
.tk{display:flex;align-items:center;gap:8px;padding:7px 0;border-bottom:1px solid var(--border);font-size:13px}
.tk-ts{color:var(--text2);font-size:12px;width:64px;flex-shrink:0}
.tk-kind{font-weight:600;color:#e6eaf1;min-width:70px}
.tk-msg{color:var(--green);flex:1;word-break:break-word}
table{width:100%;border-collapse:collapse;font-size:13px;margin:8px 0}
th{text-align:left;color:var(--text2);font-weight:500;padding:6px 10px;border-bottom:1px solid var(--border);font-size:12px;text-transform:uppercase;letter-spacing:.3px}
td{padding:6px 10px;border-bottom:1px solid var(--border)}
.dim{color:var(--text2);font-size:12px}.totals{margin-top:8px;color:var(--text)}
.note{color:var(--text2);font-size:13px;font-style:italic}
.warn{background:var(--yellow-bg);border:1px solid rgba(210,153,34,.25);border-radius:var(--radius);padding:10px 14px;margin-top:10px;color:var(--yellow);font-size:13px}
.warn ul{margin:6px 0 0;padding-left:18px}
.integrations{display:grid;grid-template-columns:repeat(auto-fill,minmax(180px,1fr));gap:6px}
.ig{background:var(--surface2);border:1px solid var(--border);border-radius:var(--radius);padding:8px 10px}
.ig-top{display:flex;justify-content:space-between;align-items:center;gap:4px;margin-bottom:2px}
.ig-name{font-weight:600;color:#e6eaf1;font-size:12px}
.ig-state{font-size:10px;font-weight:600;padding:2px 8px;border-radius:10px}
.ig-state.ok{background:var(--green-bg);color:var(--green)}
.ig-state.warn{background:var(--yellow-bg);color:var(--yellow)}
.ig-state.bad{background:var(--red-bg);color:var(--red)}
.ig-state.authfail{background:var(--red-bg);color:var(--red)}
.ig-state.dim{background:var(--surface2);color:var(--text2);border:1px solid var(--border)}
.ig .dim{font-size:10px;word-break:break-all}
.ig-sum{margin:0 0 6px;color:var(--text);font-size:12px}
.sc{background:var(--surface2);border:1px solid var(--border);border-radius:var(--radius);padding:10px 12px;margin-bottom:8px}
.sc.off{opacity:.5}
.sc-top{display:flex;justify-content:space-between;align-items:center;gap:6px;margin-bottom:4px;font-size:13px}
.sc-top b{color:#e6eaf1}
.sc-stats{display:flex;flex-wrap:wrap;gap:4px 14px;font-size:11px;color:var(--text2);margin-bottom:4px}
.sc-stats b{color:#e6eaf1}
.fhist{max-height:220px;overflow:auto}
.fh{display:flex;align-items:center;gap:8px;padding:4px 0;border-bottom:1px solid var(--border);font-size:13px;color:var(--text)}
.fh b{color:#e6eaf1;font-weight:500}
.chip.k{background:var(--blue-bg);color:var(--blue);border:0}
.bar{height:6px;border-radius:4px;background:var(--surface2);overflow:hidden;margin:8px 0}
.bar i{display:block;height:100%;width:100%;background:linear-gradient(90deg,var(--blue),var(--green),var(--blue));background-size:200% 100%;animation:slide 1.4s linear infinite}
.bar.f i{animation:none}
@keyframes slide{0%{background-position:0 0}100%{background-position:200% 0}}
.feedback{background:var(--blue-bg);border:1px solid rgba(88,166,255,.2);border-radius:var(--radius);padding:10px 14px;margin-top:10px;color:var(--blue);font-size:13px}
.alert{border-radius:var(--radius);padding:10px 14px;margin:0 0 14px;font-size:13px;line-height:1.5}
.alert.bad{background:var(--red-bg);border:1px solid rgba(248,81,73,.25);color:var(--red)}
.alert.warn{background:var(--yellow-bg);border:1px solid rgba(210,153,34,.25);color:var(--yellow)}
.banner{border-radius:var(--radius);padding:12px 16px;margin:0 0 14px;font-size:13px;line-height:1.5}
.banner.dry{background:var(--yellow-bg);border:1px solid rgba(210,153,34,.25);color:var(--yellow)}
.banner.on{background:var(--green-bg);border:1px solid rgba(63,185,80,.25);color:var(--green)}
.e-chips{display:inline-flex;gap:6px;margin-left:8px;flex-wrap:wrap;vertical-align:middle}
.chip.wait{background:var(--yellow-bg);color:var(--yellow);border:1px solid rgba(210,153,34,.2)}
.plan-a{color:var(--blue);font-size:12px;margin-right:8px}
.now{position:relative}
.now-top{display:flex;align-items:center;gap:12px;flex-wrap:wrap;margin-bottom:12px}
.pill{font-size:12px;font-weight:600;letter-spacing:.3px;padding:6px 14px;border-radius:16px;flex-shrink:0}
.pill.run{background:var(--yellow-bg);color:var(--yellow);border:1px solid rgba(210,153,34,.25)}
.pill.wait{background:var(--yellow-bg);color:var(--yellow);border:1px solid rgba(210,153,34,.25)}
.pill.ok{background:var(--green-bg);color:var(--green);border:1px solid rgba(63,185,80,.25)}
.pill.roll{background:var(--blue-bg);color:var(--blue);border:1px solid rgba(88,166,255,.25)}
.pill.bad{background:var(--red-bg);color:var(--red);border:1px solid rgba(248,81,73,.25)}
.pill.warn{background:var(--yellow-bg);color:var(--yellow);border:1px solid rgba(210,153,34,.25)}
.now-line{font-size:14px;color:#e6eaf1;flex:1;min-width:280px}
.pipe{display:flex;align-items:center;gap:0;margin:6px 0 14px;flex-wrap:wrap}
.step{display:flex;align-items:center;gap:6px;color:var(--text2);font-size:11px;font-weight:600;text-transform:uppercase;letter-spacing:.5px;padding:4px 6px}
.step .dot{width:8px;height:8px;border-radius:50%;background:var(--surface2);border:2px solid var(--border2)}
.step.done{color:var(--green)}.step.done .dot{background:var(--green);border-color:var(--green)}
.step.cur{color:var(--yellow)}.step.cur .dot{background:var(--yellow);border-color:var(--yellow);box-shadow:0 0 0 3px rgba(210,153,34,.15);animation:pulse 1.6s infinite}
.step:not(:last-child)::after{content:"";width:20px;height:1px;background:var(--border);margin:0 6px}
.step.done:not(:last-child)::after{background:var(--green)}
.np-head{font-size:12px;font-weight:600;color:var(--blue);text-transform:uppercase;letter-spacing:.5px;margin:16px 0 8px;padding-top:12px;border-top:1px solid var(--border)}
.np-head:first-child{border-top:0;padding-top:0;margin-top:0}
.radio-search{display:flex;gap:8px;margin:10px 0;flex-wrap:wrap}
.radio-search input[type=text]{flex:1;min-width:160px;background:var(--bg);border:1px solid var(--border);border-radius:var(--radius);padding:8px 12px;color:#e6eaf1;font-size:13px}
.radio-search select,.radio-search button{background:var(--bg);border:1px solid var(--border);border-radius:var(--radius);padding:8px 12px;color:var(--text);font-size:13px;cursor:pointer}
.radio-search button:hover,.radio-add button:hover{background:var(--surface2)}
.radio-add button{background:var(--green-bg);border:1px solid rgba(63,185,80,.25);border-radius:var(--radius);padding:4px 12px;color:var(--green);font-size:12px;cursor:pointer;font-weight:500}
.radio-actions{margin-top:10px;font-size:12px;color:var(--text2)}
.np{display:flex;align-items:center;gap:8px;padding:6px 0;font-size:13px;color:var(--text)}
.np-dot{width:6px;height:6px;border-radius:50%;background:var(--green);animation:pulse 1.2s infinite;flex-shrink:0}
.np-a{color:var(--blue);font-weight:600}
.np-pos{margin-left:auto;flex-shrink:0;color:var(--text2)}
.tr{display:flex;align-items:center;gap:10px;padding:5px 0;font-size:13px;color:var(--text)}
.tr-stars{color:var(--yellow);font-size:12px;min-width:120px;flex-shrink:0}
.tr-name{color:#e6eaf1;flex:1;word-break:break-word}
.actlist{max-height:520px;overflow:auto;padding-right:6px}
.act{background:var(--surface2);border:1px solid var(--border);border-radius:var(--radius);padding:10px 14px;margin-top:8px}
.act-top{display:flex;align-items:center;gap:8px;flex-wrap:wrap;font-size:13px}
.act-top .tag{font-size:11px}
.act-target{font-size:12px;margin-top:4px;color:var(--text2)}
.now-file{color:var(--blue);font-family:"SFMono-Regular",Consolas,monospace;font-size:12px;word-break:break-all}
.last-action{margin:4px 0 12px;padding:8px 12px;background:var(--blue-bg);border:1px solid rgba(88,166,255,.2);border-radius:var(--radius);color:var(--blue);font-size:12px;word-break:break-word}
.last-action b{color:#e6eaf1}
.ralist{max-height:260px;overflow:auto}
.ra{display:flex;align-items:center;gap:8px;padding:5px 0;border-bottom:1px solid var(--border);font-size:13px;color:var(--text)}
.ra-text{flex:1;word-break:break-word}
.ra .chip.ok{background:var(--green-bg);color:var(--green);border:1px solid rgba(63,185,80,.25)}
.e{background:var(--surface);border:1px solid var(--border);border-radius:var(--radius);padding:12px 16px;margin-bottom:10px}
.e.issue{border-left:3px solid var(--red)}
.chip{display:inline-block;margin-left:8px;background:var(--red-bg);border:1px solid rgba(248,81,73,.25);color:var(--red);border-radius:12px;padding:2px 8px;font-size:11px;font-weight:600}
.e .ts{color:var(--text2);font-size:12px}.e .m{background:var(--blue-bg);color:var(--blue);border:1px solid rgba(88,166,255,.2);border-radius:4px;padding:2px 6px;font-size:11px}
.e .p{color:var(--text);font-size:12px;margin-left:6px}.e .sum{color:var(--green);font-size:13px;margin:6px 0 4px}
details summary{cursor:pointer;color:var(--text2);font-size:12px}
pre{white-space:pre-wrap;word-break:break-word;background:var(--bg);border:1px solid var(--border);border-radius:var(--radius);padding:10px;font:12px/1.5 "SFMono-Regular",Consolas,monospace;color:var(--text);max-height:340px;overflow:auto;margin:8px 0 0}
a{color:var(--accent);text-decoration:none}
a:hover{text-decoration:underline}
.journal{font-size:12px;color:var(--text2);padding:6px 0;border-top:1px solid var(--border);margin-top:8px}
.footer-art{text-align:center;margin-top:24px}
.footer-art img{width:100%;max-width:700px;height:auto;border-radius:8px}
footer{color:var(--text2);font-size:11px;text-align:center;margin-top:12px;letter-spacing:.3px}
/* Mobile: single column, larger tap targets, stacked layout */
.mobile-bar{display:none}
@media (max-width: 640px){
  .wrap{padding:16px 12px 40px}
  h1{font-size:18px}
  .sub{font-size:11px}
  .card{padding:14px 14px}
  .hnav{display:none}
  .hero{grid-template-columns:1fr}
  .np-cover{width:80px;height:80px}
  details.collapse{padding:10px 12px}
  .integrations{grid-template-columns:1fr}
  .sc-stats{gap:4px 10px}
  table{display:block;overflow-x:auto;white-space:nowrap;-webkit-overflow-scrolling:touch}
  .radio-search{flex-direction:column}
  .radio-search input,.radio-search select,.radio-search button{width:100%}
  .now-top{flex-direction:column;align-items:flex-start;gap:8px}
  .now-line{min-width:0;font-size:13px}
  .pipe{gap:2px}
  .step{font-size:10px;padding:2px 4px}
  .step:not(:last-child)::after{width:12px;margin:0 4px}
  .actlist,.ralist{max-height:300px}
  button{padding:8px 14px;min-height:36px}
  .footer-art img{max-width:100%}
  .mobile-bar{display:flex;position:sticky;top:0;z-index:10;background:var(--bg);border-bottom:1px solid var(--border);gap:6px;padding:8px 0 10px;margin:0 -12px 12px;overflow-x:auto;white-space:nowrap;-webkit-overflow-scrolling:touch}
  .mobile-bar a{flex-shrink:0;background:var(--surface);border:1px solid var(--border);border-radius:16px;padding:6px 12px;font-size:12px;color:var(--text);text-decoration:none}
  .mobile-bar a:active{background:var(--surface2)}
}
</style></head><body><div class="wrap">
<header>
<div class="hrow">
<h1><img src="https://raw.githubusercontent.com/Lunatixz/nd-organizer/main/images/icon.png" alt="nd-organizer" style="height:24px;width:24px;border-radius:4px"><span class="grad-text">nd-organizer</span></h1>
<button class="btn-grad" onclick="forceRescan()" style="padding:5px 14px;font-size:.85rem">Force Rescan</button>
<nav class="hnav"><a href="#added">Added</a><a href="#played">Played</a><a href="#filters">Filters</a><a href="#artists">Artists</a><a href="#activity">Activity</a><a href="#health">Health</a><a href="#actions">Actions</a><a href="#rollback">Rollback</a><a href="#sidecars">Sidecars</a></nav>
</div>
<div class="sub">__COUNT__ events &middot; plugin: __PLUGIN__ &middot; checked __UPDATED__ &middot; auto-refresh 30s &middot; log: __LOG__</div>
</header>
<div class="bannerimg"><img src="https://raw.githubusercontent.com/Lunatixz/nd-organizer/main/images/banner.png" alt="nd-organizer" style="max-width:100%;height:auto;border-radius:8px;opacity:.9"></div>
<nav class="mobile-bar" id="mobileBar"><a href="#added">Added</a><a href="#played">Played</a><a href="#filters">Filters</a><a href="#activity">Activity</a><a href="#health">Health</a><a href="#actions">Actions</a><a href="#sidecars">Sidecars</a><a href="#radio">Radio</a><a href="#playlists">Playlists</a></nav>
__BANNER__
__KPI__
<div class="hero">
<div id="activity">__NOW__</div>
<div>__NOWCARD__</div>
</div>
<details class="collapse" open id="added"><summary>Recently added</summary><div class="collapse-body">__ADDED__</div></details>
<div class="played-filters">
<details class="collapse" open id="played"><summary>Recently played</summary><div class="collapse-body">__PLAYED__</div></details>
<details class="collapse" open id="filters"><summary>Filtered out <span class="meta">by the proxy</span></summary><div class="collapse-body">__FILTERS__</div></details>
</div>
<details class="collapse" open id="artists"><summary>Top artists (plays vs skips)</summary><div class="collapse-body">__ARTISTS__</div></details>
<details class="collapse" open id="health"><summary>Health &amp; integrations</summary><div class="collapse-body">__INTEGRATIONS__</div></details>
<details class="collapse" open id="actions"><summary>Planned actions</summary><div class="collapse-body">__ALBUMS__</div></details>
<details class="collapse" open id="rollback"><summary>Rollback history &amp; run IDs</summary><div class="collapse-body">__ROLLBACK__</div></details>
<details class="collapse" __TRAILOPEN__ id="trail"><summary>Processing trail</summary><div class="collapse-body">__TRAIL__</div></details>
<details class="collapse" id="recent"><summary>Recently processed</summary><div class="collapse-body">__RECENT__</div></details>
<details class="collapse" id="tasks"><summary>Task queue</summary><div class="collapse-body">__TASKS__</div></details>
<details class="collapse" id="sidecars"><summary>Sidecars</summary><div class="collapse-body">__SIDECARS__</div></details>
<details class="collapse" id="radio"><summary>Internet radio</summary><div class="collapse-body">__RADIO__</div></details>
<details class="collapse" id="playlists"><summary>Smart playlists</summary><div class="collapse-body">__PLAYLISTS__</div></details>
<details class="collapse" id="reports"><summary>Activity &amp; reports</summary><div class="collapse-body">__ROWS__</div></details>
<div class="footer-art"><img src="https://raw.githubusercontent.com/Lunatixz/nd-organizer/main/images/footer.png" alt="" style="width:100%;max-width:700px;height:auto;border-radius:8px"></div>
<footer>nd-organizer webhook dashboard</footer>
</div>
<script>
function forceRescan(){
  var btn=document.querySelector('[onclick="forceRescan()"]');
  if(btn){btn.disabled=true;btn.textContent='Rescanning...';}
  fetch('/force-rescan',{method:'POST'}).then(function(r){return r.json()}).then(function(d){
    if(btn){btn.disabled=false;btn.textContent='Force Rescan';}
    if(d.ok){alert('Rescan signal posted — next scheduled run will re-scan from scratch');}
    else{alert('Error: '+(d.error||'unknown'));}
  }).catch(function(){if(btn){btn.disabled=false;btn.textContent='Force Rescan';}alert('Request failed');});
}
// Persist collapsible-section open state across reloads.
(function () {
    var KEY = "ndorg.collapse.";
    document.querySelectorAll("details.collapse").forEach(function (d) {
        d.addEventListener("toggle", function () {
            var k = KEY + d.querySelector("summary").textContent.trim();
            try { localStorage.setItem(k, d.open ? "1" : "0"); } catch (e) {}
        });
    });
    // Sidecars + Activity & reports stay collapsed by default: ignore any
    // stored "open" for them (user can still open them for the session).
    var DEF_CLOSED = ["Sidecars", "Activity & reports"];
    document.querySelectorAll("details.collapse").forEach(function (d) {
        var name = d.querySelector("summary").textContent.trim();
        if (DEF_CLOSED.indexOf(name) >= 0) return;
        var k = KEY + name;
        var v = null;
        try { v = localStorage.getItem(k); } catch (e) {}
        if (v === "1") d.open = true;
        if (v === "0") d.open = false;
    });
})();
// Silent refresh: every 30s swap in the new content WITHOUT reloading the page,
// so open/closed sections stay open and the page never flashes or jumps.
// Pauses for 60s after any user interaction (click, scroll, type).
(function () {
    var paused = false;
    var pauseTimer = null;
    var scrollTimer = null;
    function pauseRefresh() {
        paused = true;
        clearTimeout(pauseTimer);
        pauseTimer = setTimeout(function () { paused = false; }, 60000);
    }
    function throttledScroll() {
        if (scrollTimer) return;
        scrollTimer = setTimeout(function () { scrollTimer = null; pauseRefresh(); }, 200);
    }
    // Pause on meaningful user interaction
    document.addEventListener("click", pauseRefresh);
    document.addEventListener("keydown", pauseRefresh);
    document.addEventListener("scroll", throttledScroll, {passive: true});
    document.addEventListener("focusin", pauseRefresh);
    function refresh() {
        if (paused) return;
        var a = document.activeElement;
        if (a && (a.tagName === "INPUT" || a.tagName === "TEXTAREA" || a.tagName === "SELECT")) return;
        fetch(location.href, { headers: { Accept: "text/html" } })
            .then(function (r) { return r.text(); })
            .then(function (html) {
                var doc = new DOMParser().parseFromString(html, "text/html");
                var open = {};
                document.querySelectorAll("details.collapse").forEach(function (d) {
                    open[d.querySelector("summary").textContent.trim()] = d.open;
                });
                var fresh = doc.querySelector(".wrap");
                if (!fresh) return;
                var cur = document.querySelector(".wrap");
                cur.innerHTML = fresh.innerHTML;
                document.querySelectorAll("details.collapse").forEach(function (d) {
                    var k = d.querySelector("summary").textContent.trim();
                    if (k in open) d.open = open[k];
                });
            })
            .catch(function () {});
    }
    setInterval(refresh, 30000);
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
