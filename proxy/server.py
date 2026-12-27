# nd-organizer Subsonic filtering proxy.
#
# A faithful pass-through mirror of Navidrome's Subsonic/OpenSubsonic API.
# Point any Subsonic-compatible client at THIS service instead of Navidrome:
#   - every request is forwarded UNCHANGED to Navidrome (same method, path,
#     query, body and safe headers) - nothing is added, rewritten or dropped,
#     so the proxy is transparent to Navidrome;
#   - the response is only touched when it is JSON with a song list; then it is
#     filtered/reordered and returned. Everything else (XML, audio streams,
#     cover art, errors) is passed back byte-for-byte, so non-JSON clients see
#     an exact mirror of Navidrome.
#
# Filtering applied to JSON song lists:
#   - hard-excluded track IDs (published by the organizer via POST /filters) are
#     removed from queue containers: these are net-negative skips past your cap
#     (skipped more than ever played in full);
#   - filler-keyword tracks (pushed by the organizer from Navidrome's
#     fillerKeywords setting) are dropped from the request groups the user
#     enabled in the plugin's coverage checkboxes (see COVERAGE): suggested/
#     shuffled lists, playlists/favorites, now-playing/queue filter by default;
#     albums/folders and search results keep their tracks unless turned on;
#   - song lists in queue containers are re-sorted by published weight
#     (plays - 2*skips) so skipped tracks sink and liked tracks rise.
# Album track order (getAlbum) and live/active views (getNowPlaying, getPlayQueue)
# are never reordered. A single-track lookup (getSong) is always passed whole -
# tapping one track is a deliberate play.
#
# Credentials are passed through unchanged (clients use their normal
# Navidrome user/password).
#
# Run standalone:
#   python server.py [port]
# Env vars:
#   NAVIDROME_URL   http://navidrome:4533   (must be reachable from this container)
#   FILTER_KEYWORDS intro,outro,instrumental (startup default only; the organizer
#                     pushes Navidrome's fillerKeywords setting via /filters)

import json
import logging
import os
import sys
import time
import urllib.error
import urllib.parse
import urllib.request

import collections

logging.basicConfig(level=logging.INFO, format="%(asctime)s %(levelname)s [filter] %(message)s", datefmt="%Y-%m-%d %H:%M:%S")
log = logging.getLogger("filter")

# Ring buffer of recent log lines so the webhook dashboard can read this
# sidecar's logs (GET /logs) without Docker socket access.
LOG_BUFFER = collections.deque(maxlen=500)


class MemHandler(logging.Handler):
    def emit(self, record):
        try:
            LOG_BUFFER.append(self.format(record))
        except Exception:
            pass


_mem = MemHandler()
try:
    _mem.setFormatter(logging.getLogger().handlers[0].formatter)
except Exception:
    pass
logging.getLogger().addHandler(_mem)

NAVIDROME_URL = os.environ.get("NAVIDROME_URL", "http://navidrome:4533").rstrip("/")
PORT = int(sys.argv[1]) if len(sys.argv) > 1 else 4534
KEYWORDS = [k.strip().lower() for k in os.environ.get("FILTER_KEYWORDS", "intro,outro,interlude,transition,prelude,postlude,christmas,commercial,skit,instrumental,interview,classical,karaoke").split(",") if k.strip()]
EXCLUDED = set()      # skip-heavy track IDs published by the organizer plugin
WEIGHTS = {}          # track ID -> weight (plays - 2*skips); used to reorder returned song lists
KEYWORD_FILTER_ENABLED = True   # pushed by the plugin; startup default
SKIP_MODE = "none"              # none|exclude|third|lessThanHalf|half - pushed by the plugin
# Which request groups the keyword filter covers (pushed by the plugin's
# coverage checkboxes; these are the startup defaults). Albums/folders and
# search stay whole unless the user opts in - opening an album or searching
# is a deliberate choice. See coverage_group() for the path mapping.
COVERAGE = {
    "suggested": True,   # random/similar/genre/top/sonic matches (+ unmapped)
    "playlists": True,   # playlist contents, starred/favorites
    "live": True,        # now playing, play queue
    "albums": False,     # album track lists, folder listings
    "search": False,     # search results
}
# Holiday & classical drop set (pushed by the plugin while the
# filterHolidayClassical checkbox is on): lowercased titles of files carrying
# the ND_HOLIDAY / ND_CLASSICAL tags. One checkbox drives both lists; drops
# follow the same per-list COVERAGE groups as the keyword filter.
HC_FILTER_ENABLED = False
HC_TITLES = set()

STARTED = time.time()
REQUESTS = 0
ERRORS = 0        # forward/filter failures (surfaced in heartbeat + /status)
DROPS = 0         # tracks dropped by keyword/skip-heavy filtering
LAST_REQUEST_TS = 0.0
LAST_PUBLISH_TS = 0.0
STREAMS = collections.deque(maxlen=20)  # recent stream requests: {ts, id}
FILTERED = collections.deque(maxlen=50)  # recent dropped tracks: {ts, id, song, artist}
# Response containers whose song/entry lists are QUEUE sources: lists are
# re-sorted by weight (skipped tracks sink) so auto-queues push better songs.
# Covers every documented Subsonic/OpenSubsonic song-list endpoint except
# getAlbum (track order) and getNowPlaying / getPlayQueue (live/active queues).
REORDER_CONTAINERS = {
    "randomSongs", "searchResult3", "starred2", "playlist",
    "similarSongs", "similarSongs2", "songsByGenre", "topSongs",
}

# sonicMatch containers (findSonicPath / getSonicSimilarTracks): each item is
# {"entry": <song dict>, "similarity": <float>}.  Keyword filtering applies to
# the entry dict inside each match, same as song/entry lists.
SONIC_MATCH_KEYS = ("sonicMatch",)

# Filler-keyword tracks are dropped from the request groups enabled in COVERAGE
# (suggested/shuffled, playlists/favorites, now-playing/queue by default;
# albums/folders and search opt-in) - see coverage_group() and filter_json.
# Skip-heavy limits + weight reorder keep their own controls (skipMode) and
# still apply inside REORDER_CONTAINERS regardless of coverage, so album track
# order is preserved.

from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer


def is_filler(title, genre=""):
    """Check if a track is filler by title substring or genre keyword.
    Keywords starting with 'genre:' match against the genre field instead of title.
    """
    t = (title or "").strip().lower()
    g = (genre or "").strip().lower()
    for k in KEYWORDS:
        if not k:
            continue
        if k.startswith("genre:"):
            if g and k[6:] in g:
                return True
        elif t and k in t:
            return True
    return False


def is_song(item):
    """Subsonic songs have NO isDir key; folders/albums set isDir: true."""
    return isinstance(item, dict) and not item.get("isDir", False) and ("path" in item or "title" in item)


def is_skip_heavy(item):
    """A skip-heavy (low-star) track, per the organizer's published ID set."""
    return isinstance(item, dict) and str(item.get("id", "")) in EXCLUDED


def weight_of(item):
    """Weight of a song dict; unweighted tracks sort as 0 (below played, above skipped)."""
    try:
        return float(WEIGHTS.get(str(item.get("id")), 0.0))
    except (TypeError, ValueError):
        return 0.0


def _record_drop(item, reason):
    global DROPS
    DROPS += 1
    log.info(
        'drop "%s" by %s (%s)',
        item.get("title", "") or item.get("path", ""),
        item.get("artist", ""),
        reason,
    )
    try:
        FILTERED.appendleft({
            "ts": int(time.time()),
            "reason": reason,
            "id": str(item.get("id", "")),
            "song": item.get("title", "") or item.get("path", ""),
            "artist": item.get("artist", ""),
        })
    except Exception:
        pass


def _limit_skip_heavy(lst):
    """Cap how many skip-heavy tracks may remain in a queued list (per SKIP_MODE:
    exclude=0, third=1/3, lessThanHalf=0.4, half=1/2, none=no limit). Keeps the
    highest-weight skip-heavy tracks and drops the rest."""
    if SKIP_MODE in ("none", "exclude"):
        return lst
    sh = [it for it in lst if is_song(it) and is_skip_heavy(it)]
    if not sh:
        return lst
    frac = {"third": 1.0 / 3.0, "lessThanHalf": 0.4, "half": 0.5}.get(SKIP_MODE, 0.0)
    allowed = int(len(lst) * frac)
    if len(sh) <= allowed:
        return lst
    drop = sorted(sh, key=weight_of)[: len(sh) - allowed]
    drop_ids = {id(x) for x in drop}
    for it in drop:
        _record_drop(it, "excluded")
    return [it for it in lst if id(it) not in drop_ids]


def coverage_group(path):
    """Map a request path to its coverage group (the plugin UI checkbox).

    /rest/getAlbum.view -> "albums", /rest/search3.view -> "search", ...
    Unknown endpoints map to "suggested" so anything unmapped keeps filtering
    (today's behavior) rather than silently passing filler through.
    """
    name = path.rsplit("/", 1)[-1]
    if name.endswith(".view"):
        name = name[: -len(".view")]
    name = name.lower()
    if name in ("getalbum", "getmusicdirectory"):
        return "albums"
    if name in ("search", "search2", "search3"):
        return "search"
    if name in ("getplaylist", "getplaylists", "getstarred", "getstarred2"):
        return "playlists"
    if name in ("getnowplaying", "getplayqueue"):
        return "live"
    return "suggested"


def filter_json(obj, own_key=None, kw_on=True, hc_on=False):
    """Drop filler-keyword + skip-heavy + holiday/classical song entries from
    media responses and reorder song lists inside auto-queue containers.

    kw_on is the effective keyword decision for THIS request: the master
    switch AND the coverage group the path belongs to (see coverage_group).
    hc_on is the same effective decision for the holiday/classical category
    filter (independent master toggle, same per-list coverage). With kw_on
    the song/entry/child lists are filtered wherever they appear; with it off
    the list is returned whole (albums/folders, search - unless the user
    enabled those checkboxes). Reordering by weight stays limited to
    auto-queue containers so album track order is preserved.
    """
    if isinstance(obj, dict):
        new = {k: filter_json(v, k, kw_on, hc_on) for k, v in obj.items()}
        drop_keyword = kw_on and KEYWORD_FILTER_ENABLED
        drop_category = hc_on and HC_FILTER_ENABLED
        # --- song/entry/child list containers (standard Subsonic) ---
        for ck in ("song", "entry", "child"):
            lst = new.get(ck)
            if not isinstance(lst, list):
                continue
            reorder = own_key in REORDER_CONTAINERS
            kept = []
            for it in lst:
                if not is_song(it):
                    kept.append(it)
                    continue
                if is_skip_heavy(it):
                    if reorder and SKIP_MODE == "exclude":
                        _record_drop(it, "excluded")
                        continue
                elif drop_keyword and is_filler(it.get("title", ""), it.get("genre", "")):
                    _record_drop(it, "keyword")
                    continue
                elif drop_category and it.get("title", "").strip().lower() in HC_TITLES:
                    # "keyword" reason reused — same drop accounting, no new
                    # counter shape for the dashboard to learn.
                    _record_drop(it, "keyword")
                    continue
                kept.append(it)
            if reorder:
                kept = _limit_skip_heavy(kept)
                kept = sorted(kept, key=weight_of, reverse=True)
            new[ck] = kept
        # --- sonicMatch containers (findSonicPath / getSonicSimilarTracks) ---
        # Each item is {"entry": <song dict>, "similarity": <float>}.
        # Filter keyword/skip-heavy on the inner entry; reorder by
        # weight * similarity so liked tracks rise and filler sinks.
        for mk in SONIC_MATCH_KEYS:
            matches = new.get(mk)
            if not isinstance(matches, list):
                continue
            kept = []
            for item in matches:
                if not isinstance(item, dict):
                    kept.append(item)
                    continue
                entry = item.get("entry")
                if not isinstance(entry, dict) or not is_song(entry):
                    kept.append(item)
                    continue
                if is_skip_heavy(entry) and SKIP_MODE == "exclude":
                    _record_drop(entry, "excluded")
                    continue
                if drop_keyword and is_filler(entry.get("title", ""), entry.get("genre", "")):
                    _record_drop(entry, "keyword")
                    continue
                if drop_category and entry.get("title", "").strip().lower() in HC_TITLES:
                    _record_drop(entry, "keyword")
                    continue
                kept.append(item)
            # Reorder by weight * similarity so best tracks surface first.
            def _match_sort(m):
                e = m.get("entry") if isinstance(m, dict) else None
                sim = m.get("similarity", 1.0) if isinstance(m, dict) else 1.0
                return weight_of(e) * sim if isinstance(e, dict) else 0.0
            kept.sort(key=_match_sort, reverse=True)
            new[mk] = kept
        return new
    if isinstance(obj, list):
        return [filter_json(it, None, kw_on, hc_on) for it in obj]
    return obj


def forward(method, path, query, headers, body):
    """Faithfully mirror the request to Navidrome: exact path, query, method,
    body and (safe) headers. Nothing is added or rewritten - if the client asked
    for XML or no format, Navidrome's answer comes back verbatim."""
    url = NAVIDROME_URL + path + ("?" + query if query else "")
    req = urllib.request.Request(url, data=body or None, headers=headers, method=method)
    with urllib.request.urlopen(req, timeout=30) as resp:
        raw = resp.read()
        ctype = resp.headers.get("Content-Type", "")
        return raw, ctype, resp.status


def _safe_headers(h):
    """Forward only hop-by-hop-safe headers (never Host/Connection/Length)."""
    out = {}
    for name in (
        "Content-Type", "Accept", "User-Agent", "X-Forwarded-For",
        "Range", "If-None-Match", "If-Modified-Since",
        "Authorization", "X-ND-Authorization",
    ):
        val = h.get(name)
        if val:
            out[name] = val
    return out


FILTER_CACHE_PATH = os.environ.get("FILTER_CACHE_PATH", "/tmp/nd-proxy-filters.json")


def _apply_filter_payload(body):
    global EXCLUDED, WEIGHTS, KEYWORDS, KEYWORD_FILTER_ENABLED, SKIP_MODE, LAST_PUBLISH_TS, HC_FILTER_ENABLED, HC_TITLES
    ids = body.get("excluded") or []
    EXCLUDED = {str(i) for i in ids if isinstance(i, (str, int))}
    weights = {}
    for w in body.get("weights") or []:
        if isinstance(w, (list, tuple)) and len(w) >= 2 and isinstance(w[0], (str, int)):
            try:
                weights[str(w[0])] = float(w[1])
            except (TypeError, ValueError):
                continue
    WEIGHTS = weights
    # Navidrome's fillerKeywords setting is the source of truth when
    # provided; the FILTER_KEYWORDS env value only seeds the default.
    kw = body.get("keywords")
    if isinstance(kw, list):
        KEYWORDS = [str(k).strip().lower() for k in kw if str(k).strip()]
    if "keywordFilter" in body:
        KEYWORD_FILTER_ENABLED = bool(body["keywordFilter"])
    if "filterHolidayClassical" in body:
        HC_FILTER_ENABLED = bool(body["filterHolidayClassical"])
    titles = set()
    for key in ("holidayTitles", "classicalTitles"):
        arr = body.get(key)
        if isinstance(arr, list):
            titles.update(str(t).strip().lower() for t in arr if str(t).strip())
    HC_TITLES = titles
    cov = body.get("coverage")
    if isinstance(cov, dict):
        for k, v in cov.items():
            if k in COVERAGE:
                COVERAGE[k] = bool(v)
    mode = body.get("skipMode")
    if isinstance(mode, str) and mode in ("none", "exclude", "third", "lessThanHalf", "half"):
        SKIP_MODE = mode
    LAST_PUBLISH_TS = time.time()


def _load_cached_filters():
    try:
        with open(FILTER_CACHE_PATH, "r", encoding="utf-8") as f:
            body = json.load(f)
        if isinstance(body, dict):
            _apply_filter_payload(body)
            log.info("reloaded cached filters from %s (%d keywords, %d weights)",
                     FILTER_CACHE_PATH, len(KEYWORDS), len(WEIGHTS))
    except FileNotFoundError:
        pass
    except Exception as e:
        log.warning("could not reload cached filters: %s", e)


MAX_BODY_BYTES = 16 * 1024 * 1024


class Handler(BaseHTTPRequestHandler):
    def _wfile_write(self, data):
        """Write a response body, swallowing broken-pipe/reset errors - a client
        that disconnects mid-response is normal and shouldn't dump a traceback."""
        try:
            self.wfile.write(data)
        except (BrokenPipeError, ConnectionResetError, OSError):
            pass

    def log_message(self, fmt, *args):
        msg = fmt % args
        extra = ""
        t0 = getattr(self, "_t0", None)
        if t0:
            extra = " (%dms)" % int((time.time() - t0) * 1000)
        log.info("http %s%s", msg, extra)

    def _handle(self, method):
        global REQUESTS, LAST_REQUEST_TS, ERRORS
        self._t0 = time.time()
        parsed = urllib.parse.urlparse(self.path)
        path = parsed.path
        query = parsed.query
        # Health endpoint for the webhook dashboard (never forwarded).
        if method == "GET" and path.rstrip("/").endswith("/health"):
            ver = ""
            try:
                ver = open(os.path.join(os.path.dirname(__file__), "VERSION")).read().strip()
            except Exception:
                pass
            body = json.dumps({
                "ok": True,
                "service": "nd-organizer-proxy",
                "port": PORT,
                "version": ver,
            }).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self._wfile_write(body)
            return
        # Sidecar log reader for the webhook dashboard (never forwarded).
        if method == "GET" and path.rstrip("/").endswith("/logs"):
            body = "\n".join(LOG_BUFFER).encode()
            self.send_response(200)
            self.send_header("Content-Type", "text/plain; charset=utf-8")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self._wfile_write(body)
            return
        # Rich status for the webhook dashboard (never forwarded).
        if method == "GET" and path.rstrip("/").endswith("/status"):
            ver = ""
            try:
                ver = open(os.path.join(os.path.dirname(__file__), "VERSION")).read().strip()
            except Exception:
                pass
            info = {
                "service": "nd-organizer-proxy",
                "version": ver,
                "uptime": int(time.time() - STARTED),
                "requests": REQUESTS,
                "errors": ERRORS,
                "drops": DROPS,
                "lastRequest": int(LAST_REQUEST_TS) if LAST_REQUEST_TS else 0,
                "lastPublish": int(LAST_PUBLISH_TS) if LAST_PUBLISH_TS else 0,
                "inUse": bool(LAST_REQUEST_TS and time.time() - LAST_REQUEST_TS < 300),
                "keywords": list(KEYWORDS),
                "excluded": len(EXCLUDED),
                "weights": len(WEIGHTS),
                "keywordFilter": KEYWORD_FILTER_ENABLED,
                "holidayClassicalFilter": HC_FILTER_ENABLED,
                "holidayClassicalTitles": len(HC_TITLES),
                "coverage": dict(COVERAGE),
                "skipMode": SKIP_MODE,
                "streams": list(STREAMS),
                "filtered": list(FILTERED),
            }
            body = json.dumps(info).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self._wfile_write(body)
            return
        REQUESTS += 1
        LAST_REQUEST_TS = time.time()
        if method == "GET" and path.rstrip("/").endswith("/stream"):
            ids = urllib.parse.parse_qs(query).get("id")
            if ids:
                try:
                    STREAMS.appendleft({"ts": int(time.time()), "id": ids[0]})
                except Exception:
                    pass
        if method == "POST" and path.rstrip("/").endswith("/filters"):
            self._publish_filters()
            return
        # Read the request body so POSTs (scrobble, star, setRating, ...) reach
        # Navidrome intact instead of being silently dropped.
        body = b""
        if method in ("POST", "PUT", "PATCH"):
            try:
                length = int(self.headers.get("Content-Length", 0))
                if length < 0 or length > MAX_BODY_BYTES:
                    self.send_response(413)
                    self.send_header("Content-Length", "0")
                    self.end_headers()
                    return
                body = self.rfile.read(length) if length > 0 else b""
            except Exception:
                body = b""
        url = NAVIDROME_URL + path + ("?" + query if query else "")
        req = urllib.request.Request(url, data=body or None, headers=_safe_headers(self.headers), method=method)
        try:
            resp = urllib.request.urlopen(req, timeout=30)
        except urllib.error.HTTPError as e:
            err_body = e.read()
            self.send_response(e.code)
            self.send_header("Content-Type", e.headers.get("Content-Type", "application/octet-stream"))
            self.send_header("Content-Length", str(len(err_body)))
            self.end_headers()
            self._wfile_write(err_body)
            return
        except Exception as e:
            ERRORS += 1
            log.warning("forward %s %s failed: %s", method, path, e)
            self.send_response(502)
            out_err = json.dumps({"subsonic-response": {"status": "failed", "error": {"code": 0, "message": str(e)}}}).encode()
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(out_err)))
            self.end_headers()
            self._wfile_write(out_err)
            return

        with resp:
            ctype = resp.headers.get("Content-Type", "")
            status = resp.status
            if "json" in ctype:
                raw = resp.read()
                # The client asked for JSON (e.g. f=json) - parse, filter, reorder.
                try:
                    obj = json.loads(raw.decode("utf-8", "replace"))
                    before = _count_songs(obj)
                    group = coverage_group(path)
                    kw_on = KEYWORD_FILTER_ENABLED and COVERAGE.get(group, True)
                    hc_on = HC_FILTER_ENABLED and COVERAGE.get(group, True)
                    obj = filter_json(obj, None, kw_on, hc_on)
                    after = _count_songs(obj)
                    if before != after:
                        log.info("filtered %s %s: removed %d of %d songs", method, path, before - after, before)
                    out_body = json.dumps(obj).encode()
                    self.send_response(status)
                    self.send_header("Content-Type", "application/json; charset=utf-8")
                    self.send_header("Content-Length", str(len(out_body)))
                    self.end_headers()
                    self._wfile_write(out_body)
                except Exception as e:
                    ERRORS += 1
                    log.warning("filter failed for %s: %s (passing through)", path, e)
                    self.send_response(status)
                    self.send_header("Content-Type", ctype)
                    self.send_header("Content-Length", str(len(raw)))
                    self.end_headers()
                    self._wfile_write(raw)
            else:
                # Stream binary (audio / cover art / range requests) directly.
                self.send_response(status)
                for hname in (
                    "Content-Type", "Content-Length", "Content-Range",
                    "Accept-Ranges", "ETag", "Cache-Control", "Content-Disposition",
                ):
                    hval = resp.headers.get(hname)
                    if hval:
                        self.send_header(hname, hval)
                self.end_headers()
                while True:
                    chunk = resp.read(65536)
                    if not chunk:
                        break
                    self._wfile_write(chunk)

    def do_GET(self):
        self._handle("GET")

    def do_POST(self):
        self._handle("POST")

    def do_PUT(self):
        self._handle("PUT")

    def do_PATCH(self):
        self._handle("PATCH")

    def do_DELETE(self):
        self._handle("DELETE")

    def _publish_filters(self):
        try:
            length = int(self.headers.get("Content-Length", 0))
            if length < 0 or length > MAX_BODY_BYTES:
                self.send_response(413)
                self.send_header("Content-Length", "0")
                self.end_headers()
                return
            raw = self.rfile.read(length) if length else b"{}"
            body = json.loads(raw.decode("utf-8", "replace"))
            _apply_filter_payload(body)
            try:
                with open(FILTER_CACHE_PATH, "w", encoding="utf-8") as f:
                    json.dump(body, f)
            except Exception as e:
                log.warning("could not persist filters to %s: %s", FILTER_CACHE_PATH, e)
            log.info(
                "filter set updated: %d skip-heavy IDs, %d weights, %d keywords, %d holiday/classical titles (hc=%s), keywordFilter=%s, coverage=%s, skipMode=%s",
                len(EXCLUDED),
                len(WEIGHTS),
                len(KEYWORDS),
                len(HC_TITLES),
                HC_FILTER_ENABLED,
                KEYWORD_FILTER_ENABLED,
                COVERAGE,
                SKIP_MODE,
            )
            out = json.dumps(
                {"ok": True, "excluded": len(EXCLUDED), "weights": len(WEIGHTS), "keywords": len(KEYWORDS), "holidayClassical": len(HC_TITLES), "hcFilter": HC_FILTER_ENABLED, "coverage": COVERAGE, "skipMode": SKIP_MODE}
            ).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(out)))
            self.end_headers()
            self._wfile_write(out)
        except Exception as e:
            log.warning("publish_filters failed: %s", e)
            self.send_response(400)
            self.end_headers()


def _count_songs(obj):
    n = 0
    if isinstance(obj, dict):
        # sonicMatch items have "entry" dicts, not top-level song dicts
        if "entry" in obj and isinstance(obj["entry"], dict) and is_song(obj["entry"]):
            n += 1
        for v in obj.values():
            n += _count_songs(v)
    elif isinstance(obj, list):
        for it in obj:
            if isinstance(it, dict) and not it.get("isDir", False) and ("path" in it or "title" in it):
                n += 1
            else:
                n += _count_songs(it)
    return n


def start_heartbeat():
    """Local log heartbeat every 60s + optional liveness post to the webhook
    dashboard (WEBHOOK_URL)."""
    import threading

    url = os.environ.get("WEBHOOK_URL", "").rstrip("/")

    def _log_loop():
        while True:
            time.sleep(60)
            age = int(time.time() - LAST_PUBLISH_TS) if LAST_PUBLISH_TS else -1
            log.info(
                "heartbeat: uptime=%ds requests=%d drops=%d errors=%d filters_age=%ss",
                int(time.time() - STARTED), REQUESTS, DROPS, ERRORS, age,
            )

    def _post_loop():
        while True:
            time.sleep(60)
            try:
                req = urllib.request.Request(
                    url,
                    data=json.dumps({"service": "proxy", "ts": time.time()}).encode(),
                    headers={"Content-Type": "application/json"},
                )
                urllib.request.urlopen(req, timeout=5).read()
            except Exception:
                pass

    threading.Thread(target=_log_loop, daemon=True).start()
    if url:
        threading.Thread(target=_post_loop, daemon=True).start()


if __name__ == "__main__":
    _load_cached_filters()
    start_heartbeat()
    log.info("=" * 60)
    log.info("nd-organizer Subsonic filtering proxy starting")
    log.info("listening on 0.0.0.0:%d", PORT)
    log.info("forwarding to %s", NAVIDROME_URL)
    log.info("filter keywords: %s", KEYWORDS or "(none)")
    log.info("POST /filters {'excluded':[ids], 'weights':[[id,w,plays,skips],...], 'coverage':{...}, 'skipMode':..., 'keywordFilter':...} to flag/reorder")
    log.info("queue containers (weight re-sort): %s", ", ".join(sorted(REORDER_CONTAINERS)))
    log.info("sonicMatch containers (findSonicPath): keyword filter + weight*similarity sort")
    on = ", ".join(k for k, v in COVERAGE.items() if v)
    off = ", ".join(k for k, v in COVERAGE.items() if not v)
    log.info("keyword coverage ON: %s", on or "(none)")
    log.info("keyword coverage OFF (kept whole): %s", off or "(none)")
    log.info("skip-heavy limit mode: %s (exclude/third/lessThanHalf/half/none)", SKIP_MODE)
    log.info("filler tracks dropped only from covered groups; albums/search stay whole unless enabled")
    log.info("point a Subsonic-compatible client at http://<host>:%d/rest/ using Navidrome credentials", PORT)
    log.info("=" * 60)
    ThreadingHTTPServer(("0.0.0.0", PORT), Handler).serve_forever()
