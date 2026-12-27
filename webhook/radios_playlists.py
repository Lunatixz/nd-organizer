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

PLAYLIST_DIR = os.environ.get("PLAYLIST_DIR", "/data/playlists")
RADIO_DB_PATH = os.environ.get("NAVIDROME_DB", "/data/navidrome.db")
RADIO_BROWSER_API = os.environ.get("RADIO_BROWSER_API", "https://de1.api.radio-browser.info/json")

def esc(s):
    return (str(s)
            .replace("&", "&amp;")
            .replace("<", "&lt;")
            .replace(">", "&gt;")
            .replace("\"", "&quot;")
            .replace("'", "&#39;"))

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
            "function esc(s){return s.replace(/&/g,'&amp;').replace(/</g,'&lt;').replace(/>/g,'&gt;').replace(/\"/g,'&quot;').replace(/'/g,'&#39;')}"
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
    if (not isinstance(filename, str) or not filename or not filename.endswith(".nsp")
            or "/" in filename or "\\" in filename or "\x00" in filename or ".." in filename
            or os.path.basename(filename) != filename):
        return False, "must be a valid .nsp filename", ""
    d = playlist_dir()
    base = os.path.realpath(d)
    path = os.path.realpath(os.path.join(d, filename))
    if not path.startswith(base + os.sep):
        return False, "invalid playlist path", ""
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
        fn_json = json.dumps(p.get("file", "")).replace("&", "&amp;").replace('"', "&quot;")
        rows += ("<div class='fh'><b>%s</b> <span class='dim'>%s</span>"
                 "<button class='radio-rm' onclick=\"playlistDelete(%s)\">Remove</button></div>") % (nm, cm, fn_json)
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
            "      <button class=\"radio-rm\" onclick=\"playlistDelete('+jq(p.file||'')+')\">Remove</button></div>';"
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


__all__ = ['PLAYLIST_DIR', 'RADIO_DB_PATH', 'RADIO_BROWSER_API', 'esc', 'radio_html', 'SMART_PRESETS', 'playlist_dir', 'list_playlists', 'save_playlist', 'delete_playlist', 'playlist_html', 'radio_db_connect', 'radio_table_exists', 'radio_rb_get', 'radio_search', 'radio_station_exists', 'radio_add_stations', 'radio_list_stations']
