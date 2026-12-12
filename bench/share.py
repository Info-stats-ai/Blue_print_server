"""Stress test for sharing a project into a session and catching newcomers up,
against a local blueprint-server that this script starts (and, in some
scenarios, kills and starts again). Standard library only.

    python3 bench/share.py --server target/release/blueprint-server \
        --source ~/some/repository --files 10000 --scenario all

Scenarios (each on a fresh session; `all` runs them in this order):

  baseline   one person shares the files; one newcomer fetches and checks all
  crowd      ten newcomers fetch everything at the same time
  rush       ten newcomers ask for every batch at once, as the app does, and
             read the answers slowly: what the server holds in memory for them
  cuts       a newcomer whose connection is cut again and again
  restart    the server is killed after the share; a newcomer still gets all
  midshare   the server is killed in the middle of the share; the sender comes
             back, asks what arrived and sends the rest
  full       a session takes only so much: the rest is refused, once
  slow       the share and the fetch through a slow, distant link

Every file a newcomer receives is checked against the SHA-256 of what was
shared. Prints one JSON object per scenario.
"""

import argparse
import hashlib
import json
import os
import random
import secrets
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time
import urllib.request

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from bench import Client, Fixture  # noqa: E402

MAX_FILE_BYTES = 2 * 1024 * 1024       # the server refuses bigger text files
FETCH_FILES = 400                      # what the app asks for at a time
FETCH_BYTES = 4 * 1024 * 1024
WINDOW_FILES = 64                      # shared files in flight at a time
WINDOW_BYTES = 8 * 1024 * 1024


def sha256(text: str) -> str:
    return hashlib.sha256(text.encode()).hexdigest()


# ---------------------------------------------------------------- files ----

def collect(source: str, limit: int):
    """Up to `limit` text files of a git repository, as {path: content}."""
    listed = subprocess.run(["git", "-C", source, "ls-files"], capture_output=True, text=True, check=True).stdout.splitlines()
    random.Random(7).shuffle(listed)
    files = {}
    for path in listed:
        if len(files) >= limit:
            break
        full = os.path.join(source, path)
        try:
            if os.path.islink(full) or os.path.getsize(full) > MAX_FILE_BYTES or os.path.getsize(full) == 0:
                continue
            with open(full, "rb") as handle:
                data = handle.read()
            text = data.decode("utf-8")
        except (OSError, UnicodeDecodeError):
            continue
        if "\x00" in text:
            continue
        files[path] = text
    return files


# --------------------------------------------------------------- server ----

class Server:
    def __init__(self, binary: str, port: int, env=None):
        self.binary, self.port = binary, port
        self.dir = tempfile.mkdtemp(prefix="share-bench-")
        self.db = os.path.join(self.dir, "bench.db")
        self.secret = secrets.token_hex(24)
        self.extra_env = env or {}
        self.process = None
        self.log = open(os.path.join(self.dir, "server.log"), "ab")
        self.peak_rss_mb = 0
        self._watch = True
        threading.Thread(target=self._watch_memory, daemon=True).start()

    @property
    def base(self):
        return f"http://127.0.0.1:{self.port}"

    def start(self):
        env = dict(os.environ)
        for name in list(env):
            # Nothing of the owner's own setup reaches the test server: no
            # keys, no tokens, no live settings.
            if name.startswith("RAILWAY_") or any(mark in name for mark in ("KEY", "TOKEN", "SECRET", "PASSWORD", "DATABASE_URL")):
                del env[name]
        env.update({"DATABASE_URL": f"sqlite://{self.db}", "JWT_SECRET": self.secret, "PORT": str(self.port)})
        env.update(self.extra_env)
        self.process = subprocess.Popen([self.binary], cwd=self.dir, env=env, stdout=self.log, stderr=self.log)
        deadline = time.time() + 60
        while time.time() < deadline:
            try:
                socket.create_connection(("127.0.0.1", self.port), timeout=0.5).close()
                return
            except OSError:
                if self.process.poll() is not None:
                    raise RuntimeError(f"the server stopped at once; see {self.dir}/server.log")
                time.sleep(0.2)
        raise RuntimeError("the server didn't start listening")

    def kill(self):
        """As a crash or a deploy would: no warning, nothing flushed by hand."""
        self.process.send_signal(signal.SIGKILL)
        self.process.wait()

    def stop(self):
        self._watch = False
        if self.process and self.process.poll() is None:
            self.process.terminate()
            try:
                self.process.wait(timeout=10)
            except subprocess.TimeoutExpired:
                self.process.kill()

    def _watch_memory(self):
        while self._watch:
            if self.process and self.process.poll() is None:
                try:
                    out = subprocess.run(["ps", "-o", "rss=", "-p", str(self.process.pid)], capture_output=True, text=True).stdout.strip()
                    if out:
                        self.peak_rss_mb = max(self.peak_rss_mb, int(out) // 1024)
                except (OSError, ValueError):
                    pass
            time.sleep(0.5)

    def db_mb(self):
        total = 0
        for suffix in ("", "-wal"):
            try:
                total += os.path.getsize(self.db + suffix)
            except OSError:
                pass
        return round(total / 1e6, 1)


# --------------------------------------------------------------- client ----

class Peer(Client):
    """bench.Client, with fast sending of big messages and a message queue."""

    def __init__(self, base, session_id, token, user_id):
        self.inbox = []
        self.arrived = threading.Condition()
        super().__init__(base, session_id, token, user_id, self._take)

    def _take(self, _client, message, _at):
        with self.arrived:
            self.inbox.append(message)
            self.arrived.notify_all()

    def send(self, value):
        payload = json.dumps(value).encode()
        length = len(payload)
        if length < 126:
            header = bytes([0x81, 0x80 | length])
        elif length < 65536:
            header = bytes([0x81, 0x80 | 126]) + struct.pack(">H", length)
        else:
            header = bytes([0x81, 0x80 | 127]) + struct.pack(">Q", length)
        # A zero mask is a valid mask, and leaves the payload as it is.
        with self.lock:
            self.sock.sendall(header + b"\x00\x00\x00\x00" + payload)

    def wait_for(self, kind, timeout=120):
        """The next message of `kind`, or None when the line dies or time runs out."""
        deadline = time.time() + timeout
        with self.arrived:
            while True:
                for index, message in enumerate(self.inbox):
                    if message.get("type") == kind:
                        return self.inbox.pop(index)
                left = deadline - time.time()
                if left <= 0 or not self.thread.is_alive():
                    return None
                self.arrived.wait(min(left, 0.5))

    def drain(self, kind):
        with self.arrived:
            found = [message for message in self.inbox if message.get("type") == kind]
            self.inbox = [message for message in self.inbox if message.get("type") != kind]
        return found


def connect(base, session_id, user, features="file_patch,catch_up"):
    user_id, _, token = user
    for _ in range(300):
        try:
            peer = Peer(f"{base}", f"{session_id}&features={features}", token, user_id)
            if not peer.snapshot.wait(30):
                raise RuntimeError("no snapshot")
            return peer
        except RuntimeError as error:
            if b"429" in (error.args[0] if isinstance(error.args[0], bytes) else b""):
                time.sleep(0.65)
                continue
            raise
        except OSError:
            time.sleep(0.3)
    raise RuntimeError("couldn't connect")


def manifest(peer, timeout=120):
    peer.send({"type": "catch_up_request", "root": None})
    reply = peer.wait_for("catch_up_manifest", timeout)
    if reply is None:
        return None
    return {entry["path"]: entry["hash"] for entry in reply["files"]}


# ---------------------------------------------------------------- share ----

def share(peer, files, stop_after=None, quiet=3):
    """Sends `files`, a window at a time, waiting for the server's word on
    each. Returns (accepted paths, notices heard, whether the line died)."""
    waiting = list(files.items())
    in_flight, in_flight_bytes = {}, 0
    accepted, notices = set(), []
    sent = 0
    quiet_since = time.time()
    while waiting or in_flight:
        while waiting and len(in_flight) < WINDOW_FILES and in_flight_bytes < WINDOW_BYTES:
            path, content = waiting.pop()
            try:
                peer.send({"type": "file_save", "path": path, "content": content, "origin": "share"})
            except OSError:
                return accepted, notices, True
            in_flight[path] = len(content)
            in_flight_bytes += len(content)
            sent += 1
            if stop_after is not None and sent >= stop_after:
                return accepted, notices, False
        with peer.arrived:
            if not peer.inbox:
                peer.arrived.wait(0.5)
            taken, peer.inbox = peer.inbox, []
        if not taken:
            if not peer.thread.is_alive():
                return accepted, notices, True
            # Files the server answers nothing for (it has them already, or
            # it refused them with a notice that names no path): once the
            # line has gone quiet, they are no longer waited for.
            if time.time() - quiet_since > quiet:
                in_flight, in_flight_bytes = {}, 0
            continue
        quiet_since = time.time()
        for message in taken:
            kind = message.get("type")
            if kind == "file_accepted" and message["path"] in in_flight:
                in_flight_bytes -= in_flight.pop(message["path"])
                accepted.add(message["path"])
            elif kind in ("notice", "error", "guard_notice", "system"):
                notices.append(message.get("message") or message.get("text") or json.dumps(message)[:160])
    return accepted, notices, False


# ---------------------------------------------------------------- fetch ----

def fetch(peer, expected, have=None, cut=None):
    """Fetches what `have` (path -> content) lacks of the session's files and
    checks every file. `cut()` may close the line at any moment. Returns
    (have, damaged paths, whether it finished)."""
    have = dict(have or {})
    damaged = []
    listed = manifest(peer)
    if listed is None:
        return have, damaged, False
    wanted = [path for path, digest in listed.items() if sha256(have.get(path, "")) != digest or path not in have]
    sizes_unknown = FETCH_BYTES  # sizes aren't needed: batches are by count here
    del sizes_unknown
    for start in range(0, len(wanted), FETCH_FILES):
        batch = wanted[start:start + FETCH_FILES]
        try:
            peer.send({"type": "catch_up_fetch", "files": [{"path": path, "have": []} for path in batch]})
        except OSError:
            return have, damaged, False
        if cut:
            cut()
        reply = peer.wait_for("catch_up_files", 180)
        if reply is None:
            return have, damaged, False
        for entry in reply["files"]:
            content = "".join(part["t"] for part in entry["parts"] if "t" in part)
            if sha256(content) != entry["hash"] or listed.get(entry["path"]) != entry["hash"]:
                damaged.append(entry["path"])
                continue
            have[entry["path"]] = content
    finished = all(path in have and sha256(have[path]) == digest for path, digest in listed.items())
    return have, damaged, finished


def fetch_all_at_once(peer, read_delay=0.0):
    """As the app does it: every batch is asked for at once, and the answers
    are read as they come (slowly, with `read_delay` between them, like a
    newcomer on a slow line). Returns (files received, damaged, finished)."""
    listed = manifest(peer)
    if listed is None:
        return 0, 0, False
    wanted = list(listed)
    batches = [wanted[start:start + FETCH_FILES] for start in range(0, len(wanted), FETCH_FILES)]
    for batch in batches:
        peer.send({"type": "catch_up_fetch", "files": [{"path": path, "have": []} for path in batch]})
    got, damaged = 0, 0
    for _ in batches:
        reply = peer.wait_for("catch_up_files", 300)
        if reply is None:
            return got, damaged, False
        for entry in reply["files"]:
            content = "".join(part["t"] for part in entry["parts"] if "t" in part)
            if sha256(content) == entry["hash"] == listed.get(entry["path"]):
                got += 1
            else:
                damaged += 1
        if read_delay:
            time.sleep(read_delay)
    return got, damaged, got == len(listed)


def check(received, shared_files, refused=()):
    """How what a newcomer holds compares with what was shared."""
    missing = [path for path in shared_files if path not in received and path not in refused]
    wrong = [path for path in received if path in shared_files and received[path] != shared_files[path]]
    extra = [path for path in received if path not in shared_files]
    return {"received": len(received), "missing": len(missing), "wrong": len(wrong), "extra": len(extra), "missing_sample": missing[:3]}


# ------------------------------------------------------------- slow link ----

class SlowLink:
    """A local relay that delays and paces bytes each way, like a distant
    server over an ordinary connection."""

    def __init__(self, to_port, delay_ms, kbit_per_s):
        self.to_port, self.delay, self.rate = to_port, delay_ms / 1000, kbit_per_s * 1000 / 8
        self.listener = socket.socket()
        self.listener.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self.listener.bind(("127.0.0.1", 0))
        self.listener.listen(64)
        self.port = self.listener.getsockname()[1]
        threading.Thread(target=self._accept, daemon=True).start()

    def _accept(self):
        while True:
            try:
                near, _ = self.listener.accept()
            except OSError:
                return
            try:
                far = socket.create_connection(("127.0.0.1", self.to_port))
            except OSError:
                near.close()
                continue
            for source, sink in ((near, far), (far, near)):
                threading.Thread(target=self._pump, args=(source, sink), daemon=True).start()

    def _pump(self, source, sink):
        """Bytes leave no faster than the link's rate, and arrive `delay`
        after they left: a line of its own for each direction."""
        import collections
        line = collections.deque()
        ready = threading.Condition()
        done = {"reading": True}

        def deliver():
            while True:
                with ready:
                    while not line and done["reading"]:
                        ready.wait(0.5)
                    if not line:
                        break
                    due, data = line.popleft()
                wait = due - time.time()
                if wait > 0:
                    time.sleep(wait)
                try:
                    sink.sendall(data)
                except OSError:
                    break
            for end in (source, sink):
                try:
                    end.shutdown(socket.SHUT_RDWR)
                except OSError:
                    pass

        threading.Thread(target=deliver, daemon=True).start()
        try:
            while True:
                data = source.recv(16384)
                if not data:
                    break
                time.sleep(len(data) / self.rate)
                with ready:
                    line.append((time.time() + self.delay / 2, data))
                    ready.notify()
        except OSError:
            pass
        with ready:
            done["reading"] = False
            ready.notify()

    def close(self):
        self.listener.close()


# ------------------------------------------------------------ scenarios ----

def new_session(server, people, name):
    return Fixture(server.db, server.secret).session(people, name)


def megabytes(files):
    return round(sum(len(content.encode()) for content in files.values()) / 1e6, 1)


def scenario_baseline(server, files):
    session_id, users = new_session(server, 2, "baseline")
    sender = connect(server.base, session_id, users[0])
    started = time.time()
    accepted, notices, died = share(sender, files)
    share_seconds = round(time.time() - started, 1)
    newcomer = connect(server.base, session_id, users[1])
    started = time.time()
    received, damaged, finished = fetch(newcomer, files)
    fetch_seconds = round(time.time() - started, 1)
    refused = set(files) - set(received) if not died else set()
    result = {
        "scenario": "baseline", "files": len(files), "mb": megabytes(files), "share_seconds": share_seconds,
        "accepted": len(accepted), "notices": sorted(set(notices))[:4], "fetch_seconds": fetch_seconds,
        "fetch_finished": finished, "damaged": len(damaged), "refused_by_server": len(refused),
        **check(received, files, refused), "server_peak_mb": server.peak_rss_mb, "database_mb": server.db_mb(),
    }
    sender.close(); newcomer.close()
    return result, session_id, users, set(received)


def scenario_crowd(server, files, people=10):
    session_id, users = new_session(server, people + 1, "crowd")
    sender = connect(server.base, session_id, users[0])
    share(sender, files)
    present = manifest(sender)
    results = [None] * people

    def one(index):
        peer = connect(server.base, session_id, users[index + 1])
        started = time.time()
        received, damaged, finished = fetch(peer, files)
        results[index] = (len(received), len(damaged), finished, round(time.time() - started, 1), received.keys() == present.keys())
        peer.close()

    threads = [threading.Thread(target=one, args=(index,)) for index in range(people)]
    started = time.time()
    for thread in threads:
        thread.start()
    for thread in threads:
        thread.join()
    sender.close()
    done = [result for result in results if result]
    return {
        "scenario": "crowd", "newcomers": people, "in_session": len(present), "all_finished": all(result[2] for result in done) and len(done) == people,
        "all_complete": all(result[4] for result in done), "damaged": sum(result[1] for result in done),
        "seconds_each": sorted(result[3] for result in done), "seconds_total": round(time.time() - started, 1),
        "server_peak_mb": server.peak_rss_mb,
    }


def scenario_rush(server, files, people=10, read_delay=1.0):
    """Ten newcomers ask for every file at once and read the answers slowly."""
    session_id, users = new_session(server, people + 1, "rush")
    sender = connect(server.base, session_id, users[0])
    share(sender, files)
    before_mb = server.peak_rss_mb
    server.peak_rss_mb = 0
    results = [None] * people

    def one(index):
        peer = connect(server.base, session_id, users[index + 1])
        started = time.time()
        got, damaged, finished = fetch_all_at_once(peer, read_delay)
        results[index] = (got, damaged, finished, round(time.time() - started, 1))
        peer.close()

    threads = [threading.Thread(target=one, args=(index,)) for index in range(people)]
    for thread in threads:
        thread.start()
    for thread in threads:
        thread.join()
    sender.close()
    done = [result for result in results if result]
    return {
        "scenario": "rush", "newcomers": people, "files": len(files), "mb": megabytes(files),
        "all_finished": len(done) == people and all(result[2] for result in done), "damaged": sum(result[1] for result in done),
        "seconds_each": sorted(result[3] for result in done), "server_mb_after_share": before_mb, "server_peak_mb_during_fetch": server.peak_rss_mb,
    }


def scenario_cuts(server, files):
    session_id, users = new_session(server, 2, "cuts")
    sender = connect(server.base, session_id, users[0])
    share(sender, files)
    present = manifest(sender)
    sender.close()
    have, cuts, damaged_total = {}, 0, 0
    started = time.time()
    for _ in range(400):
        peer = connect(server.base, session_id, users[1])
        calls = {"n": 0}
        cut_at = random.randint(1, 4)

        def cut():
            calls["n"] += 1
            if calls["n"] == cut_at:
                peer.close()

        have, damaged, finished = fetch(peer, files, have, cut)
        damaged_total += len(damaged)
        peer.close()
        if finished:
            break
        cuts += 1
    return {
        "scenario": "cuts", "in_session": len(present), "cuts": cuts, "finished": have.keys() == present.keys(),
        "damaged": damaged_total, **check(have, {path: files[path] for path in present}), "seconds": round(time.time() - started, 1),
    }


def scenario_restart(server, files):
    session_id, users = new_session(server, 2, "restart")
    sender = connect(server.base, session_id, users[0])
    share(sender, files)
    before = manifest(sender)
    sender.close()
    server.kill()
    server.start()
    started = time.time()
    newcomer = connect(server.base, session_id, users[1])
    rejoin_seconds = round(time.time() - started, 1)
    started = time.time()
    received, damaged, finished = fetch(newcomer, files)
    newcomer.close()
    return {
        "scenario": "restart", "before_kill": len(before), "after_restart": len(received), "rejoin_seconds": rejoin_seconds, "finished": finished,
        "damaged": len(damaged), **check(received, {path: files[path] for path in before}), "fetch_seconds": round(time.time() - started, 1),
    }


def scenario_midshare(server, files):
    session_id, users = new_session(server, 2, "midshare")
    sender = connect(server.base, session_id, users[0])
    accepted_before, _, _ = share(sender, files, stop_after=len(files) * 2 // 5)
    server.kill()
    sender.close()
    server.start()
    # The sender comes back, asks what the session holds, sends the rest.
    sender = connect(server.base, session_id, users[0])
    held = manifest(sender)
    kept = sum(1 for path in accepted_before if held.get(path) == sha256(files[path]))
    rest = {path: content for path, content in files.items() if held.get(path) != sha256(content)}
    started = time.time()
    share(sender, rest)
    resend_seconds = round(time.time() - started, 1)
    present = manifest(sender)
    sender.close()
    newcomer = connect(server.base, session_id, users[1])
    received, damaged, finished = fetch(newcomer, files)
    newcomer.close()
    return {
        "scenario": "midshare", "confirmed_before_kill": len(accepted_before), "of_those_kept": kept, "held_after_restart": len(held),
        "sent_again": len(rest), "resend_seconds": resend_seconds, "in_session_at_end": len(present), "finished": finished,
        "damaged": len(damaged), **check(received, {path: files[path] for path in present}),
    }


def scenario_full(binary, port, files):
    ceiling = max(50, len(files) // 3)
    server = Server(binary, port, {"MAX_SESSION_FILES": str(ceiling)})
    server.start()
    try:
        session_id, users = new_session(server, 2, "full")
        sender = connect(server.base, session_id, users[0])
        accepted, notices, _ = share(sender, files)
        present = manifest(sender)
        sender.close()
        newcomer = connect(server.base, session_id, users[1])
        received, damaged, finished = fetch(newcomer, files)
        newcomer.close()
        full_notices = [notice for notice in notices if "full" in notice]
        return {
            "scenario": "full", "ceiling": ceiling, "tried": len(files), "accepted": len(accepted), "in_session": len(present),
            "told_full_times": len(full_notices), "newcomer_got": len(received), "finished": finished, "damaged": len(damaged),
            "wrong": check(received, files)["wrong"],
        }
    finally:
        server.stop()


def scenario_slow(server, files, delay_ms=80, kbit=20000):
    link = SlowLink(server.port, delay_ms, kbit)
    base = f"http://127.0.0.1:{link.port}"
    session_id, users = new_session(server, 2, "slow")
    sender = connect(base, session_id, users[0])
    started = time.time()
    accepted, _, died = share(sender, files, quiet=20)
    share_seconds = round(time.time() - started, 1)
    newcomer = connect(base, session_id, users[1])
    started = time.time()
    received, damaged, finished = fetch(newcomer, files)
    fetch_seconds = round(time.time() - started, 1)
    present = manifest(sender) or {}
    sender.close(); newcomer.close(); link.close()
    return {
        "scenario": "slow", "link": f"{delay_ms} ms, {kbit // 1000} Mbit/s", "files": len(files), "mb": megabytes(files),
        "share_seconds": share_seconds, "line_died": died, "accepted": len(accepted), "fetch_seconds": fetch_seconds,
        "finished": finished, "damaged": len(damaged), **check(received, {path: files[path] for path in present}),
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--server", required=True, help="path to the blueprint-server binary")
    parser.add_argument("--source", required=True, help="a git repository to share files from")
    parser.add_argument("--files", type=int, default=2000)
    parser.add_argument("--port", type=int, default=3997)
    parser.add_argument("--scenario", default="all")
    parser.add_argument("--slow-files", type=int, default=1000)
    args = parser.parse_args()

    files = collect(os.path.expanduser(args.source), args.files)
    print(json.dumps({"collected": len(files), "mb": megabytes(files)}), flush=True)
    wanted = args.scenario.split(",")
    run = lambda name: "all" in wanted or name in wanted

    server = Server(os.path.abspath(args.server), args.port)
    server.start()
    try:
        if run("baseline"):
            result, *_ = scenario_baseline(server, files)
            print(json.dumps(result), flush=True)
        if run("crowd"):
            print(json.dumps(scenario_crowd(server, files)), flush=True)
        if run("rush"):
            print(json.dumps(scenario_rush(server, files)), flush=True)
        if run("cuts"):
            print(json.dumps(scenario_cuts(server, files)), flush=True)
        if run("restart"):
            print(json.dumps(scenario_restart(server, files)), flush=True)
        if run("midshare"):
            print(json.dumps(scenario_midshare(server, files)), flush=True)
        if run("slow"):
            few = dict(list(files.items())[: args.slow_files])
            print(json.dumps(scenario_slow(server, few)), flush=True)
    finally:
        server.stop()
    if run("full"):
        print(json.dumps(scenario_full(os.path.abspath(args.server), args.port + 1, dict(list(files.items())[:1500]))), flush=True)
    print(json.dumps({"server_log": os.path.join(server.dir, "server.log")}), flush=True)


if __name__ == "__main__":
    main()
