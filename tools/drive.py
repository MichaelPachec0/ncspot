#!/usr/bin/env python3
"""Drive an isolated ncspot over IPC and check what its views show.

Each scenario starts ncspot (built with --features harness) in a private tmux server, with
its own base path (-b, which holds the cache and the config) and runtime directory (the IPC
socket), using a copy of the cached login. The user's own instance, cache and config are never
touched. Credentials, tokens, the username, Spotify IDs and library contents are never printed.

Usage: python3 tools/drive.py [--play] [--keep] [--no-build] [--settle-timeout S] [scenario ...]
Exit codes: 0 all PASS, 1 any FAIL, 2 setup error, 3 only BLOCKED (rate limited, retry later).
"""

import argparse
import glob
import json
import os
import re
import shlex
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time

REPO = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
REAL_CACHE = os.path.join(
    os.environ.get("XDG_CACHE_HOME", os.path.expanduser("~/.cache")), "ncspot"
)
TEST_PLAYLISTS_FILE = os.path.join(REAL_CACHE, "test-playlists.txt")
REAL_CONFIG = os.path.join(
    os.environ.get("XDG_CONFIG_HOME", os.path.expanduser("~/.config")), "ncspot"
)
SECRET_WORDS = ("token", "bearer", "auth")
URI_RE = re.compile(r"(spotify[:/])([a-z]+)[:/][A-Za-z0-9]{22}")
BARE_ID_RE = re.compile(r"(?<![A-Za-z0-9])[A-Za-z0-9]{22}(?![A-Za-z0-9])")
# ncspot's IPC debug line prints the whole player status: track, artists, ids, cover URL.
IPC_STATUS = "IPC Status update"
STATUS_RE = re.compile(r"\[[^\]\n]*\]")
SOCKET_WAIT = 15.0
DUMP_WAIT = 15.0
# How long a wait goes on while ncspot keeps answering. A slow sync or write is waiting on
# Spotify, so the settle timeout alone never fails it: an unanswered dump does.
ANSWERING_CEILING = 1800.0
IPC_LINE = re.compile(r"ncspot::ipc|Executing command from IPC")
THREAD_RE = re.compile(r'Thread (\d+) \(.*?"([^"]*)"')
FRAME_RE = re.compile(r"#\d+\s+(?:0x[0-9a-f]+ in )?(\S+)")
QUIET_MS = 500
CACHE_FILES = {
    "Tracks": "tracks.db",
    "Albums": "albums.db",
    "Artists": "artists.db",
    "Podcasts": "shows.db",
    "Your Episodes": "episodes.db",
}
LIBRARY_TABS = list(CACHE_FILES)

TRACK = "4uLU6hMCjMI75M1A2tKUQC"
ARTIST = "0OdUWJ0sBjDrqHygGUXeCF"
SHOW = "4rOoJ6Egrf8K2IrywzwOMk"
REMOVED_EPISODE = "2rKMiQw2A58GL5ZHH8jfHo"


class Fail(Exception):
    """A scenario check failed."""


class Blocked(Exception):
    """A client the scenario needs is rate limited."""


class SetupError(Exception):
    """The harness itself could not start."""


# --- pure helpers (unit tested) ---


def should_write_back(copied, temp, real_now):
    """Whether a token refreshed in the temp instance should replace the cached one.

    True only when the temp copy changed, still holds a non-empty access_token, and
    the real file is still exactly what was copied (nobody else wrote it meanwhile)."""
    if temp is None or real_now is None or temp == copied or real_now != copied:
        return False
    try:
        return bool(json.loads(temp).get("access_token"))
    except (ValueError, AttributeError):
        return False


def write_private(path, data):
    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    with os.fdopen(fd, "wb") as f:
        f.write(data)
        f.flush()
        os.fsync(f.fileno())
    os.chmod(path, 0o600)


def copy_token(src, dst):
    """Copy a token file and return the bytes copied: one read, so the write-back
    compares against exactly what the temp instance started with."""
    with open(src, "rb") as f:
        data = f.read()
    write_private(dst, data)
    return data


def write_atomic(path, data):
    """Replace path with data via a private part file, removed if anything fails."""
    part = path + ".tmp"
    try:
        write_private(part, data)
        os.replace(part, path)
    except BaseException:
        try:
            os.unlink(part)
        except OSError:
            pass
        raise


def settled(d):
    """Every tab idle, no call in flight, no playlist write pending, and quiet for at least QUIET_MS."""
    quiet = d.get("quiet_ms")
    return (
        all(not t["busy"] for t in d["tabs"])
        and d["in_flight"] == 0
        and d.get("pending_writes", 0) == 0
        and d.get("item_write") != "running"
        and quiet is not None
        and quiet >= QUIET_MS
    )


def stack_lines(gdb_output):
    """Thread headers and function names from a gdb backtrace; no arguments, paths or data."""
    out = []
    for line in gdb_output.splitlines():
        thread = THREAD_RE.match(line)
        frame = FRAME_RE.match(line)
        if thread:
            out.append(f"  thread {thread.group(1)} {thread.group(2)}")
        elif frame:
            out.append(f"    {frame.group(1)}")
    return out


def with_item_error(d):
    """A failed `harness save` runs off the UI thread: report its error as the command's."""
    if d.get("item_write") not in (None, "running", "ok"):
        d["error"] = d["item_write"]
    return d


def redact(lines, username):
    out = []
    for line in lines:
        low = line.lower()
        secret = any(w in low for w in SECRET_WORDS)
        if secret or (username and username in line):
            out.append("[redacted]")
        elif IPC_STATUS in line:
            out.append("[ipc status update]")
        else:
            out.append(BARE_ID_RE.sub("[id]", URI_RE.sub(r"\1\2:[id]", line)))
    return out


def status_segments(lines):
    """Only the bracketed status bar segments of a screen capture, such as
    `[rate limited: shared 24s]`. Rows, titles and the playing track show library contents."""
    segments = [seg for line in lines for seg in STATUS_RE.findall(line)]
    return [" ".join(segments)] if segments else []


def scrub_dump(d):
    """A dump without its view title, which can name the user."""
    return {k: v for k, v in d.items() if k != "title"}


def library_client(env):
    """The Web API client the library's Web calls go through: the personal one when a
    personal client ID is set in the environment, otherwise the shared one."""
    return "personal" if env.get("NCSPOT_CLIENT_ID", "").strip() else "shared"


def _toml_value(v):
    if isinstance(v, bool):
        return "true" if v else "false"
    if isinstance(v, (int, float)):
        return str(v)
    return json.dumps(str(v))


def render_config(values):
    top = [f"{k} = {_toml_value(v)}\n" for k, v in values.items() if not isinstance(v, dict)]
    tables = []
    for k, v in values.items():
        if isinstance(v, dict):
            body = "".join(f"{kk} = {_toml_value(vv)}\n" for kk, vv in v.items())
            tables.append(f"[{k}]\n{body}")
    return "".join(top) + "".join(tables)


def order_problem(q):
    """Why the queue section of a dump is not a valid shuffled state, or None when it is: the
    order holds every queue index once and starts at the current song."""
    order = q.get("order")
    if not q.get("shuffle") or order is None:
        return "shuffle is off or there is no play order"
    if sorted(order) != list(range(q["len"])):
        return "the play order is not every queue index once"
    if q["current"] is not None and order[0] != q["current"]:
        return "the play order does not start at the current song"
    return None


def radio_left_loading(d):
    """Whether a dump shows the radio view past its loading state (ready or empty)."""
    return d.get("view") == "radio" and d.get("state") not in (None, "loading")


def lazy_state(d, tab_name=None):
    """The state of a view or tab that loads on first show: the dump's own `state`, or the
    `state` of the tab named `tab_name` (None when the tab is absent or was never shown)."""
    if tab_name is None:
        return d.get("state")
    for t in d.get("tabs", []):
        if t.get("name") == tab_name:
            return t.get("state")
    return None


def left_loading(state):
    """Whether a lazy state is past `loading`: the fetch ended with a list, nothing or a failure."""
    return state in ("list", "empty", "failed")


def exit_code(results):
    if "FAIL" in results:
        return 1
    if "BLOCKED" in results:
        return 3
    return 0


# --- the running instance ---


class Instance:
    def __init__(self, binary, config, keep):
        self.binary = binary
        self.config = config
        self.keep = keep
        self.closed = False
        self.last = None
        self.base_dump = None
        self.tmp = tempfile.mkdtemp(prefix="ncspot-drive-")
        self.base = os.path.join(self.tmp, "base")
        self.run = os.path.join(self.tmp, "run")
        self.log = os.path.join(self.tmp, "ncspot.log")
        self.dump_path = os.path.join(self.tmp, "dump.json")
        self.sock = os.path.join(self.run, "ncspot", "ncspot.sock")
        self.server = f"ncspot-drive-{os.getpid()}"
        self.username = None
        self.tokens = []  # (real path, temp path, bytes copied)
        self.pid = None
        self.seq = 0
        self.cache_counts = {}
        self.skip_caches = ()  # library caches not to copy, for a cold start

    def start(self):
        """Set up files and launch ncspot. Separate from __init__ so the caller
        holds the instance (and can close it) even when this raises."""
        self._setup_files(self.config)
        self._start(self.binary)

    def _setup_files(self, config):
        creds = os.path.join(REAL_CACHE, "librespot", "credentials.json")
        if not os.path.exists(creds):
            raise SetupError("no cached login: run ncspot once and log in")
        cache = os.path.join(self.base, ".cache")
        os.makedirs(os.path.join(cache, "librespot"))
        shutil.copy2(creds, os.path.join(cache, "librespot", "credentials.json"))
        with open(creds) as f:
            self.username = json.load(f).get("username")
        for token in glob.glob(os.path.join(REAL_CACHE, "rspotify_token*.json")):
            temp = os.path.join(cache, os.path.basename(token))
            self.tokens.append((token, temp, copy_token(token, temp)))
        # Library caches and user state keep the startup sync incremental instead of
        # a full sync per scenario against the account. Contents are never printed.
        for name in (
            "albums.db",
            "artists.db",
            "playlists.db",
            "tracks.db",
            "shows.db",
            "episodes.db",
        ):
            src = os.path.join(REAL_CACHE, name)
            if os.path.exists(src) and name not in self.skip_caches:
                shutil.copy2(src, cache)
        # Row counts of the copied caches, for the library scenarios. Counts only.
        for tab_name, name in CACHE_FILES.items():
            path = os.path.join(cache, name)
            if os.path.exists(path):
                try:
                    with open(path) as f:
                        self.cache_counts[tab_name] = len(json.load(f))
                except (OSError, ValueError, TypeError):
                    pass
        os.makedirs(os.path.join(self.base, ".config"))
        state = os.path.join(REAL_CONFIG, "userstate.cbor")
        if os.path.exists(state):
            shutil.copy2(state, os.path.join(self.base, ".config"))
        with open(os.path.join(self.base, ".config", "config.toml"), "w") as f:
            f.write(render_config(config))
        os.makedirs(self.run, mode=0o700)

    def tmux(self, *args, check=True):
        tmux = shutil.which("tmux")
        cmd = [tmux] if tmux else ["nix", "shell", "nixpkgs#tmux", "-c", "tmux"]
        try:
            return subprocess.run(
                cmd + ["-L", self.server, *args], check=check, capture_output=True, text=True
            )
        except (subprocess.CalledProcessError, FileNotFoundError, OSError) as e:
            raise SetupError(f"tmux failed: {type(e).__name__}") from e

    def _start(self, binary):
        env = f"XDG_RUNTIME_DIR={shlex.quote(self.run)}"
        # The cache is isolated, but playlists a run creates are recorded in the real list.
        env += f" NCSPOT_TEST_PLAYLISTS_FILE={shlex.quote(TEST_PLAYLISTS_FILE)}"
        env += " NCSPOT_HARNESS_TRACEABLE=1"
        pulse = os.path.join(os.environ.get("XDG_RUNTIME_DIR", ""), "pulse", "native")
        if os.environ.get("XDG_RUNTIME_DIR") and os.path.exists(pulse):
            env += f" PULSE_SERVER={shlex.quote('unix:' + pulse)}"
        env_cmd = (
            f"{env} exec {shlex.quote(binary)} -b {shlex.quote(self.base)} "
            f"-d {shlex.quote(self.log)}"
        )
        self.tmux("new-session", "-d", "-s", "ncspot", "-x", "200", "-y", "50", env_cmd)
        self.tmux("set-option", "-t", "ncspot", "remain-on-exit", "on", check=False)
        pid = self.tmux("display-message", "-p", "-t", "ncspot", "#{pane_pid}", check=False)
        self.pid = int(pid.stdout.strip()) if pid.stdout.strip().isdigit() else None
        deadline = time.monotonic() + SOCKET_WAIT
        while not os.path.exists(self.sock):
            if time.monotonic() > deadline:
                raise Fail("ncspot never came up (no socket after 15 s)")
            self.check_alive()
            time.sleep(0.2)

    def check_alive(self):
        out = self.tmux("list-panes", "-t", "ncspot", "-F", "#{pane_dead}", check=False)
        if out.returncode != 0 or out.stdout.strip() == "1":
            raise Fail("ncspot exited")

    def send(self, line):
        self.check_alive()
        s = socket.socket(socket.AF_UNIX)
        try:
            s.settimeout(5)
            s.connect(self.sock)
            # ncspot writes a status line on connect; if we close before it is
            # written, the server drops the connection before reading our line.
            data = b""
            while not data.endswith(b"\n"):
                chunk = s.recv(65536)
                if not chunk:
                    break
                data += chunk
            s.sendall((line + "\n").encode())
        except OSError as e:
            raise Fail(f"socket gone: {e}") from e
        finally:
            s.close()

    def status(self):
        """The current IPC status line (sent on connect)."""
        s = socket.socket(socket.AF_UNIX)
        s.settimeout(5)
        try:
            try:
                s.connect(self.sock)
                data = b""
                while not data.endswith(b"\n"):
                    chunk = s.recv(65536)
                    if not chunk:
                        break
                    data += chunk
            except OSError as e:
                raise Fail(f"socket gone: {e}") from e
            return json.loads(data.decode() or "null")
        finally:
            s.close()

    def dump(self):
        """The next dump. Half the wait unanswered captures the threads and sends the request
        again, which tells a lost request from a stuck UI thread."""
        self.send(f"harness dump {self.dump_path}")
        d = self._await_dump(DUMP_WAIT / 2)
        if d:
            return d
        self.capture_stacks()
        self.send(f"harness dump {self.dump_path}")
        d = self._await_dump(DUMP_WAIT / 2)
        if d:
            print("  STALE: the dump answered only after a resend")
            return d
        raise Fail("dump stale: UI thread stuck or dump broken")

    def _await_dump(self, wait):
        deadline = time.monotonic() + wait
        while time.monotonic() < deadline:
            try:
                with open(self.dump_path) as f:
                    d = json.load(f)
                if d["seq"] > self.seq:
                    self.seq = d["seq"]
                    self.last = d
                    return with_item_error(d)
            except (OSError, ValueError):
                pass
            time.sleep(0.1)
        return None

    def capture_stacks(self):
        """Print each thread's call stack, function names only, and the last IPC lines."""
        print("  STALE: no dump answer, capturing the threads")
        try:
            with open(self.log) as f:
                ipc = [line.rstrip() for line in f if IPC_LINE.search(line)]
            print("\n".join(redact(ipc[-6:], self.username)))
        except OSError:
            pass
        if not self.pid:
            return
        r = subprocess.run(
            [
                "nix", "shell", "nixpkgs#gdb", "-c", "gdb", "-p", str(self.pid), "-batch",
                "-ex", "set print frame-arguments none",
                "-ex", "thread apply all bt 40",
            ],
            capture_output=True,
            text=True,
            timeout=120,
        )
        print("\n".join(redact(stack_lines(r.stdout), self.username)) or r.stderr[-300:])

    def wait_settled(self, timeout):
        deadline = time.monotonic() + timeout
        ceiling = time.monotonic() + ANSWERING_CEILING
        told = False
        while True:
            d = self.dump()
            if settled(d):
                return d
            now = time.monotonic()
            if now > ceiling:
                raise Fail(f"never settled within {ANSWERING_CEILING:.0f} s")
            if now > deadline and not told:
                print(f"  still answering after {timeout} s, waiting on Spotify")
                told = True
            time.sleep(0.25)

    def wait_idle(self, timeout):
        """Bounded wait for the startup sync to finish and go idle and its rate limit to lapse;
        never fails. The dump it ends on is the baseline scenarios take counter deltas from."""
        deadline = time.monotonic() + timeout
        while True:
            d = self.dump()
            if (
                d.get("library_done")
                and d["in_flight"] == 0
                and (d.get("quiet_ms") or 0) >= QUIET_MS
                and not any(d["throttled"].values())
            ) or (
                time.monotonic() > deadline
            ):
                self.base_dump = d
                return d
            time.sleep(1.0)

    def wait_library(self, timeout, blocked_on=()):
        """Poll dumps until the library sync is done and the views are settled. A timeout while
        a client in `blocked_on` is rate limited is BLOCKED, not FAIL."""
        deadline = time.monotonic() + timeout
        ceiling = time.monotonic() + ANSWERING_CEILING
        told = False
        while True:
            d = self.dump()
            if d.get("library_done") and settled(d):
                return d
            now = time.monotonic()
            if now > ceiling:
                raise Fail(f"library sync not done within {ANSWERING_CEILING:.0f} s")
            if now > deadline:
                blocked_if_throttled(d, blocked_on)
                if not told:
                    print(f"  still answering after {timeout} s, waiting on Spotify")
                    told = True
            time.sleep(0.5)

    def wait_radio(self, timeout, blocked_on=()):
        """Poll dumps until the radio view has left `loading` and everything is settled.
        Bounded by `timeout` alone: past it, a rate limited client in `blocked_on` is BLOCKED
        and anything else FAIL, naming the view and its state."""
        deadline = time.monotonic() + timeout
        while True:
            d = self.dump()
            if radio_left_loading(d) and settled(d):
                return d
            if time.monotonic() > deadline:
                blocked_if_throttled(d, blocked_on)
                raise Fail(
                    f"radio not ready within {timeout:.0f} s (view {d.get('view')}, "
                    f"state {d.get('state')})"
                )
            time.sleep(0.25)

    def wait_lazy(self, timeout, tab_name=None, blocked_on=()):
        """Poll dumps until the lazy view (or the tab `tab_name`) has left `loading` and
        everything is settled. Bounded by `timeout` alone: past it, a rate limited client in
        `blocked_on` is BLOCKED and anything else FAIL, naming the view and its state."""
        deadline = time.monotonic() + timeout
        while True:
            d = self.dump()
            if left_loading(lazy_state(d, tab_name)) and settled(d):
                return d
            if time.monotonic() > deadline:
                blocked_if_throttled(d, blocked_on)
                raise Fail(
                    f"{tab_name or 'view'} not loaded within {timeout:.0f} s (view "
                    f"{d.get('view')}, state {lazy_state(d, tab_name)})"
                )
            time.sleep(0.25)

    def load_fully(self, timeout, tab=0):
        d = self.wait_settled(timeout)
        stalls = 0
        while d["tabs"][tab]["max"] is not None and d["tabs"][tab]["rows"] < d["tabs"][tab]["max"]:
            before = d["tabs"][tab]["rows"]
            self.send("move bottom")
            d = self.wait_settled(timeout)
            stalls = stalls + 1 if d["tabs"][tab]["rows"] == before else 0
            if stalls >= 2:
                break
        return d

    def evidence(self):
        lines = []
        try:
            with open(self.log, errors="replace") as f:
                lines = f.read().splitlines()[-40:]
        except OSError:
            pass
        pane = self.tmux("capture-pane", "-p", "-t", "ncspot", check=False).stdout
        out = ["--- log tail ---", *redact(lines, self.username)]
        out += ["--- status bar ---", *redact(status_segments(pane.splitlines()), self.username)]
        bt = os.path.join(self.base, ".cache", "backtrace.log")
        if os.path.exists(bt):
            with open(bt, errors="replace") as f:
                out += ["--- backtrace.log ---", *redact(f.read().splitlines(), self.username)]
        if self.last:
            out += ["--- last dump ---", *redact([json.dumps(scrub_dump(self.last))], self.username)]
        return out

    def _write_back_tokens(self):
        for real, temp, copied in self.tokens:
            try:
                with open(temp, "rb") as f:
                    new = f.read()
            except OSError:
                new = None
            try:
                with open(real, "rb") as f:
                    now = f.read()
            except OSError:
                now = None
            if not should_write_back(copied, new, now):
                continue
            try:
                write_atomic(real, new)
                print("  updated a cached Web API token")
            except OSError:
                pass

    def close(self):
        if self.closed:
            return
        self.closed = True
        try:
            self.tmux("kill-server", check=False)
        except SetupError:
            pass
        # kill-server only sends SIGHUP; make sure a wedged ncspot is really gone.
        if self.pid:
            try:
                os.kill(self.pid, signal.SIGKILL)
            except OSError:
                pass
        # The temp dir holds credential copies: remove it even if the write-back
        # is interrupted.
        try:
            self._write_back_tokens()
        finally:
            if self.keep:
                print(f"  kept {self.tmp}")
            else:
                shutil.rmtree(self.tmp, ignore_errors=True)


# --- checks ---


def expect(cond, what, actual):
    if not cond:
        raise Fail(f"expected {what}, got {actual}")


def blocked_if_throttled(d, clients):
    hit = [c for c in clients if d["throttled"].get(c)]
    if hit:
        raise Blocked(f"rate limited: {', '.join(hit)}")


def area_delta(inst, d, area):
    """An area's and the Web API counters since the post-startup baseline."""
    b = inst.base_dump
    bm, m = b["areas"][area], d["areas"][area]
    return {
        "internal_ok": m["internal_ok"] - bm["internal_ok"],
        "fallback": m["fallback"] - bm["fallback"],
        "web": (d["web"]["shared"] + d["web"]["personal"])
        - (b["web"]["shared"] + b["web"]["personal"]),
    }


def delta(inst, d):
    """Metadata and Web API counters since the post-startup baseline."""
    return area_delta(inst, d, "metadata")


def tab(d, name):
    for t in d["tabs"]:
        if t["name"] == name:
            return t
    raise Fail(f"no tab {name!r} in {[t['name'] for t in d['tabs']]}")


# --- scenarios: (config, function(instance, args)) ---


def sc_album(inst, args):
    inst.send(f"harness open spotify:track:{TRACK}")
    d = inst.wait_settled(args.settle_timeout)
    blocked_if_throttled(d, ["internal"])
    expect(d["view"] == "album", "an album view", d["view"])
    t = tab(d, "Tracks")
    expect(t["rows"] >= 1 and t["rows"] == t["max"], "all tracks loaded", t)
    m = delta(inst, d)
    expect(m["internal_ok"] >= 1 and m["fallback"] == 0, "metadata on the internal API", m)


def sc_artist(inst, args):
    inst.send(f"harness open spotify:artist:{ARTIST}")
    d = inst.wait_settled(args.settle_timeout)
    blocked_if_throttled(d, ["internal", "shared", "personal"])
    expect(d["view"] == "artist", "an artist view", d["view"])
    top = tab(d, "Top 10")
    expect(top["rows"] >= 1, "top tracks loaded", top)
    albums = tab(d, "Albums")
    expect(albums["rows"] >= 1, "albums loaded", albums)


def sc_show(inst, args):
    inst.send(f"harness open spotify:show:{SHOW}")
    d = inst.load_fully(args.settle_timeout)
    blocked_if_throttled(d, ["internal"])
    expect(d["view"] == "show", "a show view", d["view"])
    t = d["tabs"][0]
    expect(t["max"] is not None, "a known episode total", t)
    expect(
        t["rows"] > 50 and t["rows"] <= t["max"] and t["rows"] * 100 >= t["max"] * 99,
        "every episode page loaded",
        t,
    )


def sc_removed(inst, args):
    inst.send(f"harness open spotify:episode:{REMOVED_EPISODE}")
    d = inst.wait_settled(args.settle_timeout)
    blocked_if_throttled(d, ["internal", "shared", "personal"])
    m = delta(inst, d)
    expect(m["fallback"] >= 1, "a Web API fallback", m)
    expect(not d["areas"]["metadata"]["latched"], "the area not latched", d["areas"]["metadata"])


def _web_only(inst, args):
    inst.send(f"harness open spotify:track:{TRACK}")
    d = inst.wait_settled(args.settle_timeout)
    blocked_if_throttled(d, ["shared", "personal"])
    expect(d["view"] == "album", "an album view", d["view"])
    m = delta(inst, d)
    expect(m["internal_ok"] == 0 and m["fallback"] == 0, "zero internal calls", m)
    expect(m["web"] >= 1, "Web API calls", m)


def sc_play_start(inst, args):
    """Open the track, play it and wait until it is playing; returns the status."""
    inst.send(f"harness open spotify:track:{TRACK}")
    inst.wait_settled(args.settle_timeout)
    inst.send("play")
    deadline = time.monotonic() + args.settle_timeout
    while True:
        st = inst.status()
        if st and st.get("playable") and "Playing" in json.dumps(st.get("mode")):
            break
        if time.monotonic() > deadline:
            raise Fail(f"playback never started: {st and st.get('mode')}")
        time.sleep(0.5)
    expect(bool(st["playable"]), "metadata of the playing track", st["playable"])
    return st


def sc_play(inst, args):
    sc_play_start(inst, args)
    inst.send("stop")


def sc_library(inst, args):
    inst.send("update")
    d = inst.wait_library(args.settle_timeout)
    inst.send("harness open library")
    d = inst.wait_settled(args.settle_timeout)
    blocked_if_throttled(d, ["internal"])
    for name in LIBRARY_TABS:
        t = tab(d, name)
        want = inst.cache_counts.get(name)
        if want:
            expect(t["rows"] * 100 >= want * 99, f"{name} at 99% of its cache ({want})", t)
        else:
            expect(t["rows"] > 0, f"{name} non-empty", t)
    m = area_delta(inst, d, "library")
    expect(m["internal_ok"] >= 1 and m["fallback"] == 0, "library on the internal API", m)


def sc_library_delta(inst, args):
    inst.send("update")
    d = inst.wait_library(args.settle_timeout)
    blocked_if_throttled(d, ["internal"])
    m = area_delta(inst, d, "library")
    expect(
        1 <= m["internal_ok"] <= 6 and m["fallback"] == 0,
        "a delta sync of 1 to 6 internal requests, no fallback",
        m,
    )


def sc_library_area_off(inst, args):
    # Only the client the library's Web calls use: other startup calls always go through the
    # shared one, and its rate limit says nothing about the library.
    client = library_client(os.environ)
    inst.send("update")
    d = inst.wait_library(args.settle_timeout, blocked_on=[client])
    blocked_if_throttled(d, [client])
    inst.send("harness open library")
    d = inst.wait_settled(args.settle_timeout)
    m = area_delta(inst, d, "library")
    expect(m["internal_ok"] == 0, "no library calls on the internal API", m)
    expect(m["web"] >= 1, "Web API library calls", m)
    expect(all(t["name"] != "Your Episodes" for t in d["tabs"]), "no Your Episodes tab", d["tabs"])


WRITE_TARGETS = [
    ("track", f"spotify:track:{TRACK}"),
    ("artist", f"spotify:artist:{ARTIST}"),
    ("show", f"spotify:show:{SHOW}"),
]


def sc_library_write(inst, args):
    """Save then remove items not already in the library, through the internal API. `harness
    save/unsave` check that the library changed, so a clean error field is the per-item check;
    the counters show each write was one internal call with no fallback. Row counts are not
    used: the Artists tab also lists unfollowed artists of saved tracks."""
    inst.send("update")
    d = inst.wait_library(args.settle_timeout, blocked_on=["internal"])
    blocked_if_throttled(d, ["internal"])
    # Measure the writes only: the delta sync above also counts as internal calls.
    inst.base_dump = d
    wrote = 0
    for kind, uri in WRITE_TARGETS:
        inst.send(f"harness save {uri}")
        d = inst.wait_settled(args.settle_timeout)
        if d.get("error") and "already in the library" in d["error"]:
            print(f"  skip {kind}: test item already in the library")
            continue
        expect(d.get("error") is None, f"{kind}: save without error", d.get("error"))
        inst.send(f"harness unsave {uri}")
        d = inst.wait_settled(args.settle_timeout)
        expect(d.get("error") is None, f"{kind}: remove without error", d.get("error"))
        wrote += 2
    if wrote == 0:
        raise Blocked("every test item is already in the library")
    blocked_if_throttled(d, ["internal"])
    m = area_delta(inst, d, "library")
    expect(m["fallback"] == 0, "no library fallback", m)
    expect(not d["areas"]["library"]["latched"], "library area not latched", d["areas"]["library"])
    expect(m["internal_ok"] >= wrote, "one internal call per write", m)


def sc_sync_time(inst, args):
    """How long the startup sync took, as ncspot measured it. Reads only."""
    d = inst.wait_library(args.settle_timeout, blocked_on=["internal"])
    p = d["playlists"]
    seconds = lambda ms: "unknown" if ms is None else f"{ms / 1000:.1f} s"
    print(f"  {p['stored']} playlists in {seconds(p.get('sync_ms'))}", end="")
    print(f", whole library in {seconds(p.get('library_sync_ms'))}")
    calls = d["areas"]["playlists"]
    print(f"  playlist calls: {calls['internal_ok']} ok, {calls['fallback']} fallback")
    expect(p.get("sync_ms") is not None, "a measured playlist sync", p.get("sync_ms"))


def sc_library_write_during_sync(inst, args):
    """A save made while a sync runs goes out at once and survives the sync: `harness unsave`
    fails with "not in the library" if the swap erased it."""
    inst.send("update")
    for kind, uri in WRITE_TARGETS:
        inst.send(f"harness save {uri}")
        d = inst.wait_settled(args.settle_timeout)
        if d.get("error") and "already in the library" in d["error"]:
            print(f"  skip {kind}: test item already in the library")
            continue
        expect(d.get("error") is None, f"{kind}: save without error", d.get("error"))
        d = inst.wait_library(args.settle_timeout, blocked_on=["internal"])
        blocked_if_throttled(d, ["internal"])
        inst.send(f"harness unsave {uri}")
        d = inst.wait_settled(args.settle_timeout)
        expect(d.get("error") is None, f"{kind}: kept through the sync", d.get("error"))
        return
    raise Blocked("every test item is already in the library")


def sc_playlists(inst, args):
    """Every rootlist playlist is stored, over the internal API, with no fallback."""
    d = inst.wait_library(args.settle_timeout * 4, blocked_on=["internal"])
    blocked_if_throttled(d, ["internal"])
    m = area_delta(inst, d, "playlists")
    expect(m["fallback"] == 0, "no playlists fallback", m)
    expect(d["playlists"]["layout"] > 0, "a layout", d["playlists"])
    expect(d["playlists"]["stored"] >= d["playlists"]["layout"], "every layout playlist stored", d["playlists"])
    expect(not d["areas"]["playlists"]["latched"], "area not latched", d["areas"]["playlists"])


def sc_playlists_area_off(inst, args):
    """The fixed Web path lists every playlist and saves the cache."""
    client = library_client(os.environ)
    d = inst.wait_library(args.settle_timeout * 4, blocked_on=[client])
    blocked_if_throttled(d, [client])
    expect(d["playlists"]["stored"] > 4, "more than the 4 stale cached playlists", d["playlists"])
    inst.send("harness open library playlists")
    d = inst.wait_settled(args.settle_timeout)
    rows = next((t["rows"] for t in d["tabs"] if t["name"] == "Playlists"), None)
    expect(rows is not None, "Playlists tab present", [t["name"] for t in d["tabs"]])
    expect(rows == d["playlists"]["stored"], "flat list: one row per stored playlist", (rows, d["playlists"]))


def sc_playlist_write(inst, args):
    """Create a test playlist, add, remove, overwrite, move and rename over the internal
    API, no fallback. The playlist is recorded for the user to remove; nothing is deleted here."""
    d = inst.wait_library(args.settle_timeout * 4, blocked_on=["internal"])
    blocked_if_throttled(d, ["internal"])
    inst.base_dump = d
    inst.send("harness newplaylist-test")
    d = inst.wait_settled(args.settle_timeout)
    blocked_if_throttled(d, ["internal"])
    expect(d.get("error") is None, "create without error", d.get("error"))
    # Each command with the test playlist's length after it.
    steps = (
        ("harness playlist-add-test 2", 2),
        ("harness playlist-remove-test 0", 1),
        ("harness playlist-overwrite-test 3", 3),
    )
    for cmd, want in steps:
        inst.send(cmd)
        d = inst.wait_settled(args.settle_timeout)
        blocked_if_throttled(d, ["internal"])
        expect(d.get("error") is None, f"{cmd}: no error", d.get("error"))
        expect(d["playlists"]["last_test_len"] == want, f"{cmd}: test playlist holds {want}", d["playlists"])
    # The overwrite left the public test tracks A, B, C; each move with the order after it.
    moves = (
        ("harness playlist-move-test 0 1", "BAC"),
        ("harness playlist-move-test 2 -1", "BCA"),
        ("harness playlist-move-test 0 10", "CAB"),
    )
    for cmd, want in moves:
        inst.send(cmd)
        d = inst.wait_settled(args.settle_timeout)
        blocked_if_throttled(d, ["internal"])
        expect(d.get("error") is None, f"{cmd}: no error", d.get("error"))
        expect(d["playlists"]["last_test_order"] == want, f"{cmd}: order {want}", d["playlists"])
    # Held key: two moves sent back to back, so the worker sees both queued and folds them
    # into one move. C goes down twice: ACB, then ABC.
    inst.send("harness playlist-move-test 0 1")
    inst.send("harness playlist-move-test 1 1")
    d = inst.wait_settled(args.settle_timeout)
    blocked_if_throttled(d, ["internal"])
    expect(d.get("error") is None, "held-key moves: no error", d.get("error"))
    expect(d["playlists"]["last_test_order"] == "ABC", "held-key moves: order ABC", d["playlists"])
    inst.send("harness playlist-rename-test")
    d = inst.wait_settled(args.settle_timeout)
    blocked_if_throttled(d, ["internal"])
    expect(d.get("error") is None, "rename: no error", d.get("error"))
    expect(d["playlists"]["last_test_renamed"] is True, "rename: name ends in -renamed", d["playlists"])
    m = area_delta(inst, d, "playlists")
    expect(m["fallback"] == 0, "no playlists fallback", m)
    expect(not d["areas"]["playlists"]["latched"], "area not latched", d["areas"]["playlists"])


def sc_reconnect(inst, args):
    sc_play_start(inst, args)
    before = inst.dump()["player"]["position_ms"]
    inst.send("harness drop-session")
    deadline = time.monotonic() + 45
    while True:
        d = inst.dump()
        if (
            d["session"]["reconnects"] >= 1
            and d["player"]["status"] == "playing"
            and d["player"]["position_ms"] > before
        ):
            break
        if time.monotonic() > deadline:
            raise Fail(f"no reconnect within 45s: {d['session']} {d['player']}")
        time.sleep(1)
    inst.send("stop")


SHUFFLE_SONGS = 30
SHUFFLE_START = 4
SHUFFLE_STEPS = 5


def wait_queue(inst, timeout, what, cond):
    """Poll dumps until the queue section passes `cond`. The section holds counts and indices
    only, so it is safe to print."""
    deadline = time.monotonic() + timeout
    while True:
        d = inst.dump()
        if d.get("error") and d["error"].startswith("harness queue"):
            raise Fail(d["error"])
        q = d["queue"]
        if cond(q):
            return q
        if time.monotonic() > deadline:
            raise Fail(f"expected {what}, got {q}")
        time.sleep(0.25)


def shuffled(inst, timeout, what):
    """Wait for a valid shuffled state and return its queue section."""
    return wait_queue(inst, timeout, what, lambda q: order_problem(q) is None)


def sc_shuffle(inst, args):
    """Shuffle over random liked songs: the order, next and previous, edits, and off again."""
    n, t = SHUFFLE_SONGS, args.settle_timeout
    inst.wait_library(t)
    inst.send("shuffle off")
    inst.send("repeat off")
    inst.send(f"harness queue-liked {n}")
    wait_queue(
        inst, t, f"{n} different liked songs, not shuffled, nothing current",
        lambda q: q["len"] == n and q["distinct"] == n and q["order"] is None
        and not q["shuffle"] and q["current"] is None,
    )

    inst.send(f"harness queue-play {SHUFFLE_START}")
    wait_queue(inst, t, f"song {SHUFFLE_START} current", lambda q: q["current"] == SHUFFLE_START)
    deadline = time.monotonic() + t
    while inst.dump()["player"]["status"] != "playing":
        if time.monotonic() > deadline:
            raise Fail("playback never started")
        time.sleep(0.5)

    # On: a full order that starts at the playing song and is not the list order.
    inst.send("shuffle on")
    q = shuffled(inst, t, "a play order starting at the current song")
    order = q["order"]
    expect(order[1:] != sorted(order[1:]), "a mixed play order", order)

    # Next walks the order without changing it; previous walks it back.
    for step in range(1, SHUFFLE_STEPS + 1):
        inst.send("next")
        q = wait_queue(
            inst, t, f"song {order[step]} current after {step} next",
            lambda q, want=order[step]: q["current"] == want,
        )
        expect(q["order"] == order, "the same play order while stepping", q["order"])
    inst.send("previous")
    back = order[SHUFFLE_STEPS - 1]
    wait_queue(inst, t, f"song {back} current after previous", lambda q: q["current"] == back)

    # Remove the playing song: the song that moved into its place plays, with a new valid order.
    # The last row has no successor, so there playback stops.
    after = back if back < n - 1 else None
    inst.send(f"harness queue-remove {back}")
    q = wait_queue(
        inst, t, f"{n - 1} songs with {after} current and a valid order",
        lambda q: q["len"] == n - 1 and q["current"] == after and order_problem(q) is None,
    )
    if q["current"] is None:
        inst.send("harness queue-play 0")
        q = shuffled(inst, t, "a play order after playing the first song")
        q = wait_queue(inst, t, "song 0 current", lambda q: q["current"] == 0)

    # Move the playing row: it stays current at its new index and keeps its place in the order.
    src = q["current"]
    dst = 0 if src != 0 else 1
    place = q["order"].index(src)
    inst.send(f"harness queue-move {src} {dst}")
    q = wait_queue(
        inst, t, f"song {dst} current at order place {place} after the move",
        lambda q: q["current"] == dst and sorted(q["order"] or []) == list(range(n - 1))
        and q["order"].index(dst) == place,
    )

    # Off: no order, the same song, and next goes down the list.
    inst.send("shuffle off")
    wait_queue(
        inst, t, f"no play order and song {dst} current",
        lambda q: q["order"] is None and not q["shuffle"] and q["current"] == dst,
    )
    inst.send("next")
    wait_queue(inst, t, f"song {dst + 1} current", lambda q: q["current"] == dst + 1)

    # Two shuffles of the same queue differ.
    inst.send("shuffle on")
    first = shuffled(inst, t, "a play order after shuffle on")["order"]
    inst.send("shuffle off")
    wait_queue(inst, t, "no play order", lambda q: q["order"] is None)
    inst.send("shuffle on")
    second = shuffled(inst, t, "a play order after the second shuffle on")["order"]
    expect(first != second, "a different order from a second shuffle", "the same order")
    inst.send("stop")


# Scenarios that start with no playlist cache, so the sync downloads every playlist.
COLD_PLAYLISTS = {"sync_time_cold"}

SEARCH_TERM = "bonobo"
SEARCH_TABS = ["Tracks", "Albums", "Artists", "Playlists", "Shows", "Episodes"]


def _search(inst, args, answered_by=("internal",), *, top):
    """Run the fixed search from a settled baseline; returns the settled dump. Counts only.
    `answered_by` names the clients the search itself goes through: when one of them is rate
    limited after the search, the run is BLOCKED, not FAIL. With `top` the first tab is a
    filled Top tab and selected; without it there is no Top tab and Tracks is selected."""
    d = inst.wait_library(args.settle_timeout * 4, blocked_on=["internal"])
    blocked_if_throttled(d, ["internal"])
    inst.base_dump = d
    inst.send(f"search {SEARCH_TERM}")
    d = inst.wait_settled(args.settle_timeout)
    blocked_if_throttled(d, list(answered_by))
    expect(d["view"] == "search", "a search view", d["view"])
    expect(d["title"] == "Search", "the title without the term", d["title"])
    names = [t["name"] for t in d["tabs"]]
    if top:
        expect(names[:1] == ["Top"], "the Top tab first", names)
        expect(d.get("tab") == "Top", "the Top tab selected", d.get("tab"))
        rows = tab(d, "Top")["rows"]
        expect(rows > 0, "rows in the Top tab", rows)
    else:
        expect("Top" not in names, "no Top tab", names)
        expect(d.get("tab") == "Tracks", "the Tracks tab selected", d.get("tab"))
    for name in SEARCH_TABS:
        rows = tab(d, name)["rows"]
        expect(rows > 0, f"rows in the {name} tab", rows)
    return d


def sc_search(inst, args):
    """A text search fills the six tabs from the internal API, with no fallback and no Web call."""
    d = _search(inst, args, top=True)
    m = area_delta(inst, d, "search")
    expect(m["internal_ok"] >= 1, "internal search calls", m)
    expect(m["fallback"] == 0 and m["web"] == 0, "no fallback and no Web API call", m)
    expect(not d["areas"]["search"]["latched"], "the search area not latched", d["areas"]["search"])
    expect(not d["areas"]["metadata"]["latched"], "the metadata area not latched", d["areas"]["metadata"])
    inst.send("move right")
    d = inst.wait_settled(args.settle_timeout)
    expect(d.get("tab") == "Tracks", "the Tracks tab selected after move right", d.get("tab"))
    before = tab(d, "Tracks")["rows"]
    inst.send("move bottom")
    d = inst.wait_settled(args.settle_timeout)
    after = tab(d, "Tracks")["rows"]
    expect(after > before, "more Tracks rows after paging", (before, after))
    m = area_delta(inst, d, "search")
    expect(m["fallback"] == 0 and m["web"] == 0, "still no fallback and no Web API call", m)
    # Episodes page through searchDesktop, a path the Tracks tab never takes. A page can be
    # all dropped rows, so the tab may stay the same size.
    before = tab(d, "Episodes")["rows"]
    inst.send("move rightmost")
    d = inst.wait_settled(args.settle_timeout)
    expect(d.get("tab") == "Episodes", "the Episodes tab selected", d.get("tab"))
    inst.send("move bottom")
    d = inst.wait_settled(args.settle_timeout)
    after = tab(d, "Episodes")["rows"]
    expect(after >= before, "no Episodes rows lost after paging", (before, after))
    m = area_delta(inst, d, "search")
    expect(m["fallback"] == 0 and m["web"] == 0, "no fallback and no Web API call after Episodes", m)
    expect(not d["areas"]["search"]["latched"], "the search area still not latched", d["areas"]["search"])


def sc_search_area_off(inst, args):
    """With the search area off, the six tabs fill from the Web API only."""
    d = _search(inst, args, answered_by=("internal", "shared", "personal"), top=False)
    m = area_delta(inst, d, "search")
    expect(m["internal_ok"] == 0, "no search calls on the internal API", m)
    expect(m["web"] >= 6, "at least 6 Web API calls", m)


# Seconds between the two radio actions of the `radio` scenario, so the second call is not
# sent on the heels of the first (the probes spaced theirs 8 s apart).
RADIO_PAUSE = 8.0


def pause(seconds):
    time.sleep(seconds)


def _select_tab(inst, args, name):
    """Move right until the search view shows tab `name` (at most once per tab); returns the
    settled dump. The selected row of a fresh tab is its first."""
    d = inst.wait_settled(args.settle_timeout)
    for _ in range(len(d["tabs"])):
        if d.get("tab") == name:
            return d
        inst.send("move right")
        d = inst.wait_settled(args.settle_timeout)
    expect(d.get("tab") == name, f"the {name} tab selected", d.get("tab"))
    return d


def _similar(inst, args, blocked_on):
    """Run `similar selected` from a settled dump and return the dump once the radio view has
    left loading. Counts are taken from just before the action."""
    inst.base_dump = inst.wait_settled(args.settle_timeout)
    inst.send("similar selected")
    return inst.wait_radio(args.settle_timeout * 2, blocked_on=blocked_on)


def _radio_state(d, want, who):
    """The radio view's state must be `want`; `empty` or `loading` is reported as such."""
    expect(d["view"] == "radio", f"{who}: the radio view", d["view"])
    expect(d.get("state") == want, f"{who}: radio state {want!r}", d.get("state"))


def sc_radio(inst, args):
    """Both radio actions in one launch, as two named checks. `radio`: similar on a track from
    a search opens a radio playlist over the internal API (one recommendations call, playlist
    reads, no Web call). `radio_playlist`: after RADIO_PAUSE, similar on a search-result
    playlist lists the station's tracks (one recommendations call, no Web call). Opens views
    and reads dumps only: no playback, no save, no write to the account."""
    _search(inst, args, top=True)
    _select_tab(inst, args, "Tracks")
    d = _similar(inst, args, ["internal"])
    blocked_if_throttled(d, ["internal"])
    _radio_state(d, "playlist", "radio")
    # A playlist view has no tab bar: the dump carries `tab: null` and one unnamed tab.
    rows = sum(t["rows"] for t in d["tabs"])
    expect(rows > 0, "radio: rows present", rows)
    expect(not d["title"].startswith("Similar to"), "radio: a title that is not 'Similar to'", "a 'Similar to' title")
    m = area_delta(inst, d, "recommendations")
    expect(m["internal_ok"] == 1, "radio: one recommendations call", m)
    expect(m["fallback"] == 0 and m["web"] == 0, "radio: no fallback and no Web API call", m)
    p = area_delta(inst, d, "playlists")
    expect(p["internal_ok"] >= 1, "radio: playlist reads on the internal API", p)
    expect(not d["areas"]["recommendations"]["latched"], "radio: the area not latched", d["areas"]["recommendations"])
    print("  ok       radio (track)")
    pause(RADIO_PAUSE)
    inst.send("back")
    d = inst.wait_settled(args.settle_timeout)
    expect(d["view"] == "search", "radio_playlist: back at the search view", d["view"])
    _select_tab(inst, args, "Playlists")
    d = _similar(inst, args, ["internal"])
    blocked_if_throttled(d, ["internal"])
    _radio_state(d, "tracks", "radio_playlist")
    expect(d["title"].startswith("Similar to"), "radio_playlist: a 'Similar to' title", "another title")
    m = area_delta(inst, d, "recommendations")
    expect(m["internal_ok"] == 1, "radio_playlist: one recommendations call", m)
    expect(m["fallback"] == 0 and m["web"] == 0, "radio_playlist: no fallback and no Web API call", m)
    print("  ok       radio_playlist (playlist)")


def sc_radio_area_off(inst, args):
    """With the recommendations area off, similar on a track goes to the Web API. BLOCKED when a
    Web client is rate limited or the view ends `empty`: the dump cannot tell a refused Web
    endpoint (Development Mode apps lose it) from an empty answer."""
    web = ["shared", "personal"]
    _search(inst, args, top=True)
    _select_tab(inst, args, "Tracks")
    d = _similar(inst, args, web)
    blocked_if_throttled(d, web)
    if d.get("view") == "radio" and d.get("state") == "empty":
        raise Blocked("the Web radio ended empty: a refused endpoint or no answer")
    _radio_state(d, "tracks", "radio_area_off")
    expect(d["title"].startswith("Similar to"), "a 'Similar to' title", "another title")
    m = area_delta(inst, d, "recommendations")
    expect(m["internal_ok"] == 0, "no recommendations call on the internal API", m)
    expect(m["web"] >= 1, "at least one Web API call", m)


def _browse_list(inst, args, blocked_on):
    """After the library settles, show the Browse tab and wait for its list. Counts are taken
    from just before the tab is shown."""
    d = inst.wait_library(args.settle_timeout * 2, blocked_on=blocked_on)
    blocked_if_throttled(d, blocked_on)
    inst.base_dump = d
    inst.send("harness open library browse")
    d = inst.wait_lazy(args.settle_timeout * 2, "Browse", blocked_on=blocked_on)
    blocked_if_throttled(d, blocked_on)
    return d


def _open_first_category(inst, args, blocked_on):
    """Open the first Browse row and wait for the category view to leave loading. Counts are
    taken from just before the action."""
    inst.base_dump = inst.wait_settled(args.settle_timeout)
    inst.send("open selected")
    return inst.wait_lazy(args.settle_timeout * 2, None, blocked_on=blocked_on)


def sc_browse(inst, args):
    """The Browse tab lists its categories over the internal API, and the first one (Made For
    You) lists its playlists: no fallback and no Web call. Opens views only; no playback."""
    d = _browse_list(inst, args, ["internal"])
    expect(lazy_state(d, "Browse") == "list", "Browse state list", lazy_state(d, "Browse"))
    rows = tab(d, "Browse")["rows"]
    expect(rows >= 60, "at least 60 Browse rows", rows)
    m = area_delta(inst, d, "browse")
    expect(m["internal_ok"] == 1, "one Browse call", m)
    expect(m["fallback"] == 0 and m["web"] == 0, "no fallback and no Web API call", m)
    print("  ok       browse (list)")
    d = _open_first_category(inst, args, ["internal"])
    blocked_if_throttled(d, ["internal"])
    expect(d["view"] == "category", "the category view", d["view"])
    expect(d["title"] == "Made For You", "the Made For You title", d["title"])
    expect(d.get("state") == "list", "category state list", d.get("state"))
    rows = sum(t["rows"] for t in d["tabs"])
    expect(rows > 0, "category rows present", rows)
    m = area_delta(inst, d, "browse")
    expect(m["internal_ok"] == 1, "one category call", m)
    expect(m["web"] == 0, "no Web API call", m)
    print("  ok       browse (category)")


def sc_browse_area_off(inst, args):
    """With the browse area off, Browse lists from the Web API only. The category result is a
    note: whether the Web API serves it for this app is not verified (Development Mode apps
    lose some endpoints)."""
    web = ["shared", "personal"]
    d = _browse_list(inst, args, web)
    expect(lazy_state(d, "Browse") == "list", "Browse state list", lazy_state(d, "Browse"))
    m = area_delta(inst, d, "browse")
    expect(m["internal_ok"] == 0, "no Browse call on the internal API", m)
    expect(m["web"] > 0, "Web API calls", m)
    print("  ok       browse_area_off (list)")
    d = _open_first_category(inst, args, web)
    blocked_if_throttled(d, web)
    expect(d["view"] == "category", "the category view", d["view"])
    expect(d.get("state") in ("list", "failed"), "category state list or failed", d.get("state"))
    print(f"  note     category state over the Web API: {d.get('state')}")


def sc_related(inst, args):
    """An artist's Related Artists tab lists artists over the internal API: one metadata call,
    no Web call. Opens views only."""
    inst.send(f"harness open spotify:artist:{ARTIST}")
    d = inst.wait_settled(args.settle_timeout)
    blocked_if_throttled(d, ["internal"])
    expect(d["view"] == "artist", "an artist view", d["view"])
    inst.base_dump = d
    inst.send("move rightmost")
    d = inst.wait_lazy(args.settle_timeout * 2, "Related Artists", blocked_on=["internal"])
    blocked_if_throttled(d, ["internal"])
    expect(d.get("tab") == "Related Artists", "the Related Artists tab selected", d.get("tab"))
    expect(
        lazy_state(d, "Related Artists") == "list",
        "Related Artists state list",
        lazy_state(d, "Related Artists"),
    )
    rows = tab(d, "Related Artists")["rows"]
    expect(rows > 0, "rows in the Related Artists tab", rows)
    m = area_delta(inst, d, "metadata")
    # Other metadata calls of the artist view may land in the same window: at least one.
    expect(m["internal_ok"] >= 1, "a metadata call", m)
    expect(m["fallback"] == 0 and m["web"] == 0, "no fallback and no Web API call", m)


def sc_pitch(inst, args):
    """The Pitch screen, with the jukebox off, ends in a ready state once the pitch
    analysis lookup has answered. The state is a note: ready_no_info means no tempo or key."""
    sc_play_start(inst, args)
    inst.send("focus pitch")
    deadline = time.monotonic() + 30
    state = None
    while True:
        d = inst.dump()
        state = d.get("state") if d.get("view") == "pitch" else None
        if state in ("ready", "ready_no_info"):
            break
        if time.monotonic() > deadline:
            raise Fail(f"the pitch view never became ready: view {d.get('view')}, state {state}")
        time.sleep(0.5)
    print(f"  note     pitch info line: {'tempo' if state == 'ready' else 'none'}")
    inst.send("stop")


def sc_spectrum(inst, args):
    """The Pitch screen in Spectrum mode shows moving bars once audio plays: the state
    is spectrum_live when any bar is above zero, spectrum_silent otherwise."""
    sc_play_start(inst, args)
    inst.send("focus pitch")
    inst.send("pitchview spectrum")
    deadline = time.monotonic() + 15
    view = state = None
    while True:
        d = inst.dump()
        view, state = d.get("view"), d.get("state")
        if view == "pitch" and state == "spectrum_live":
            break
        if time.monotonic() > deadline:
            raise Fail(f"the spectrum never moved: view {view}, state {state}")
        time.sleep(0.5)
    inst.send("stop")


# Scenarios that run only when named: each launches one login that asks Spotify for radio,
# Browse, related artists or the pitch analysis, so a bare run (with or without --play)
# leaves them out.
EXPLICIT_ONLY = {"radio", "radio_area_off", "browse", "browse_area_off", "related", "pitch", "spectrum"}


def default_names(play):
    """Scenarios a run with no names starts: not explicit-only, and playback ones only with --play."""
    return [
        n
        for n, (_, _, is_play) in SCENARIOS.items()
        if n not in EXPLICIT_ONLY and (play or not is_play)
    ]


SCENARIOS = {
    "album": ({}, sc_album, False),
    "artist": ({}, sc_artist, False),
    "show": ({}, sc_show, False),
    "removed": ({}, sc_removed, False),
    "internal_off": ({"internal_api": False}, _web_only, False),
    "area_off": ({"internal_api_areas": {"metadata": False}}, _web_only, False),
    "play": ({}, sc_play, True),
    "library": ({}, sc_library, False),
    "library_delta": ({}, sc_library_delta, False),
    "library_area_off": ({"internal_api_areas": {"library": False}}, sc_library_area_off, False),
    "library_write": ({}, sc_library_write, False),
    "library_write_during_sync": ({}, sc_library_write_during_sync, False),
    "playlists": ({}, sc_playlists, False),
    "playlists_area_off": ({"internal_api_areas": {"playlists": False}}, sc_playlists_area_off, False),
    "playlist_write": ({}, sc_playlist_write, False),
    "sync_time": ({}, sc_sync_time, False),
    "sync_time_cold": ({}, sc_sync_time, False),
    "reconnect": ({}, sc_reconnect, True),
    "shuffle": ({}, sc_shuffle, True),
    "search": ({}, sc_search, False),
    "search_area_off": ({"internal_api_areas": {"search": False}}, sc_search_area_off, False),
    "radio": ({}, sc_radio, False),
    "radio_area_off": (
        {"internal_api_areas": {"recommendations": False}},
        sc_radio_area_off,
        False,
    ),
    "browse": ({}, sc_browse, False),
    "browse_area_off": ({"internal_api_areas": {"browse": False}}, sc_browse_area_off, False),
    "related": ({}, sc_related, False),
    "pitch": ({}, sc_pitch, True),
    "spectrum": ({}, sc_spectrum, True),
}


CLEANUP_COMMANDS = ("test-playlists", "unfollow")


def positive_int(text):
    n = int(text)
    if n < 1:
        raise argparse.ArgumentTypeError("the playlist number starts at 1")
    return n


def parse_cleanup(argv):
    """Parse a cleanup subcommand line (`test-playlists` or `unfollow <n>`). These are not
    scenarios: main() hands them over only when the first argument names one."""
    p = argparse.ArgumentParser(prog="drive.py", description="Test playlist cleanup")
    sub = p.add_subparsers(dest="command", required=True)
    sub.add_parser("test-playlists", help="list the recorded test playlists as '<n> <name>'")
    unf = sub.add_parser("unfollow", help="unfollow the n-th recorded test playlist")
    unf.add_argument("n", type=positive_int, help="1-based number from test-playlists")
    for q in sub.choices.values():
        q.add_argument("--keep", action="store_true", help="keep the temp dirs")
        q.add_argument("--no-build", action="store_true", help="skip cargo build")
        q.add_argument("--settle-timeout", type=float, default=30.0)
    return p.parse_args(argv)


def format_test_playlists(names):
    """`<n> <name>` lines, 1-based, in file order; no ids."""
    return [f"{i} {name}" for i, name in enumerate(names, 1)]


def run_cleanup(args):
    """Start a headless instance with the user's login and run one cleanup command. Prints only
    the result lines. Never part of a scenario run."""
    if not args.no_build:
        r = subprocess.run(["cargo", "build", "--features", "harness"], cwd=REPO)
        if r.returncode != 0:
            return 2
    binary = os.path.join(REPO, "target", "debug", "ncspot")
    inst = None
    try:
        inst = Instance(binary, {}, args.keep)
        inst.start()
        inst.wait_library(args.settle_timeout * 4)
        if args.command == "test-playlists":
            inst.send("harness test-playlists")
            d = inst.dump()
            if d.get("error"):
                print(d["error"])
                return 1
            print("\n".join(format_test_playlists(d.get("test_playlists", []))))
            return 0
        inst.send(f"harness unfollow-recorded {args.n}")
        d = inst.wait_settled(args.settle_timeout)
        if d.get("error"):
            print(d["error"])
            return 1
        print("removed")
        return 0
    except SetupError as e:
        print(f"SETUP: {e}")
        return 2
    except Fail as e:
        print(f"FAIL: {e}")
        return 1
    finally:
        if inst:
            inst.close()


def main(argv=None):
    raw = sys.argv[1:] if argv is None else argv
    if raw and raw[0] in CLEANUP_COMMANDS:
        return run_cleanup(parse_cleanup(raw))
    p = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    p.add_argument("scenarios", nargs="*")
    p.add_argument("--play", action="store_true", help="also run playback scenarios")
    p.add_argument("--keep", action="store_true", help="keep the temp dirs")
    p.add_argument("--no-build", action="store_true", help="skip cargo build")
    p.add_argument("--settle-timeout", type=float, default=30.0)
    args = p.parse_args(argv)

    names = args.scenarios or default_names(args.play)
    unknown = [n for n in names if n not in SCENARIOS]
    if unknown:
        print(f"unknown scenario(s): {', '.join(unknown)}; known: {', '.join(SCENARIOS)}")
        return 2
    if not args.no_build:
        r = subprocess.run(["cargo", "build", "--features", "harness"], cwd=REPO)
        if r.returncode != 0:
            return 2
    binary = os.path.join(REPO, "target", "debug", "ncspot")

    results = []
    current = {"inst": None}

    def on_signal(signum, _frame):
        if current["inst"]:
            current["inst"].close()
        sys.exit(128 + signum)

    signal.signal(signal.SIGINT, on_signal)
    signal.signal(signal.SIGTERM, on_signal)

    for name in names:
        config, func, _ = SCENARIOS[name]
        inst = None
        try:
            inst = Instance(binary, config, args.keep)
            current["inst"] = inst
            if name in COLD_PLAYLISTS:
                inst.skip_caches = ("playlists.db",)
            inst.start()
            inst.wait_idle(args.settle_timeout * 2)
            func(inst, args)
            results.append("PASS")
            print(f"PASS     {name}")
        except SetupError as e:
            print(f"SETUP    {name}: {e}")
            return 2
        except Blocked as e:
            results.append("BLOCKED")
            print(f"BLOCKED  {name}: {e}")
        except Fail as e:
            results.append("FAIL")
            print(f"FAIL     {name}: {e}")
            if inst:
                print("\n".join("  " + line for line in inst.evidence()))
        except Exception as e:
            results.append("FAIL")
            print(f"FAIL     {name}: unexpected {type(e).__name__}: {e}")
            if inst:
                print("\n".join("  " + line for line in inst.evidence()))
        finally:
            if inst:
                inst.close()
            current["inst"] = None
    return exit_code(results)


if __name__ == "__main__":
    sys.exit(main())
