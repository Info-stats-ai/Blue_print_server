"""End-to-end check that a removed file reaches the team, against a real
local server: the others hear it, a late joiner doesn't get the file, and a
file somebody changed since is never removed.

Run it after `cargo build`, with the websockets package (12.x) installed:
    /tmp/wsenv/bin/python demo/e2e/delete.py
"""
import asyncio, hashlib, os, subprocess, sys, tempfile, time, urllib.request

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from agent_runs import Peer, call, check, failures  # noqa: E402
import agent_runs  # noqa: E402

SERVER = os.path.expanduser("~/blueprint-server/target/debug/blueprint-server")
PORT = 3924
STATE = tempfile.mkdtemp(prefix="delete-")
agent_runs.PORT = PORT
agent_runs.BASE = f"http://127.0.0.1:{PORT}"


def start_server():
    env = dict(os.environ, DATABASE_URL=f"sqlite:{STATE}/e2e.db", JWT_SECRET="e2e-only", PORT=str(PORT))
    env.pop("ANTHROPIC_API_KEY", None)
    server = subprocess.Popen([SERVER], env=env, cwd=STATE, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    for _ in range(100):
        try:
            urllib.request.urlopen(f"http://127.0.0.1:{PORT}/robots.txt", timeout=1)
            return server
        except Exception:
            time.sleep(0.1)
    raise SystemExit("server didn't start")


def digest(text):
    return hashlib.sha256(text.encode()).hexdigest()


def of(kind, path):
    return lambda m: m.get("type") == kind and m.get("path") == path


async def files_of(peer):
    peer.inbox.clear()
    await peer.send({"type": "files_request"})
    reply = await peer.wait(lambda m: m.get("type") == "session_files")
    return {file["path"]: file["content"] for file in (reply or {}).get("files", [])}


async def main():
    server = start_server()
    people = {}
    for name in ("alice", "bob", "carol"):
        people[name] = call("POST", "/auth/register", {"email": f"{name}@example.test", "password": "e2e-only-password"})
    alice, bob, carol = people["alice"], people["bob"], people["carol"]
    created = call("POST", "/sessions", {"name": "Delete", "goal": "Remove a file for everyone", "has_leader": True}, alice["token"])
    session, invite = created["session"]["id"], created["invite_token"]
    for person in (bob, carol):
        call("POST", f"/sessions/{session}/join", {"invite": invite}, person["token"])
        call("PUT", f"/sessions/{session}/join-requests/{person['user_id']}", {"approve": True}, alice["token"])

    a = Peer("alice", alice["token"], session)
    b = Peer("bob", bob["token"], session)
    snapshot = await a.connect()
    await b.connect()
    check("The server says it takes removed files", "file_delete" in (snapshot or {}).get("features", []), (snapshot or {}).get("features"))

    keep, gone = "shop/cart.py", "shop/giftwrap.py"
    v1 = "def gift_wrap_cents(count):\n    return 250 * count\n"
    await a.send({"type": "file_save", "path": keep, "content": "def total():\n    return 0\n"})
    await a.send({"type": "file_save", "path": gone, "content": v1})
    check("Bob gets the new file", await b.wait(of("file_saved", gone)) is not None)

    # Removing a version the team no longer has is refused: Bob changed it.
    v2 = v1 + "\n# Bob was here\n"
    await b.send({"type": "file_save", "path": gone, "content": v2})
    await a.wait(of("file_saved", gone))
    a.inbox.clear(); b.inbox.clear()
    await a.send({"type": "file_delete", "path": gone, "base_hash": digest(v1)})
    check("A file somebody changed since is not removed", await a.wait(of("file_delete_refused", gone)) is not None)
    check("... and it is still the team's", (await files_of(b)).get(gone) == v2)

    # Removing the version everyone has reaches everyone.
    a.inbox.clear(); b.inbox.clear()
    await a.send({"type": "file_delete", "path": gone, "base_hash": digest(v2)})
    heard = await b.wait(of("file_deleted", gone))
    check("Bob hears the file was removed, and by whom", heard is not None and heard.get("user_id") == alice["user_id"], heard)
    check("Alice hears it too", await a.wait(of("file_deleted", gone)) is not None)
    left = await files_of(b)
    check("The team no longer has it; other files stay", gone not in left and keep in left, sorted(left))

    # Someone joining later never gets it.
    c = Peer("carol", carol["token"], session)
    joined = await c.connect()
    late = await files_of(c)
    check("A late joiner doesn't get the removed file", gone not in late and keep in late, sorted(late))
    listed = [change.get("path") for change in (joined or {}).get("changes", [])]
    check("... and the session's list of changes no longer names it", gone not in listed and keep in listed, listed)

    # A tab someone left open on the removed file doesn't bring it back.
    b.inbox.clear()
    await b.send({"type": "buffer_join", "path": gone})
    await b.send({"type": "buffer_join", "path": keep})
    joined_keep = await b.wait(of("buffer_joined", keep))
    check("Live editing still starts on a file the team has", joined_keep is not None)
    check("... but not on the removed one", not any(m.get("type") == "buffer_joined" and m.get("path") == gone for m in b.inbox))
    check("... so it stays removed", gone not in await files_of(c))

    # Nothing by that name, or a path outside the project: nothing happens.
    a.inbox.clear(); b.inbox.clear()
    await a.send({"type": "file_delete", "path": gone, "base_hash": digest(v2)})
    await a.send({"type": "file_delete", "path": "../outside.py", "base_hash": digest(v2)})
    await a.send({"type": "chat", "text": "still here"})
    await b.wait(lambda m: m.get("type") == "chat" and m.get("text") == "still here")
    check("Removing what isn't there tells nobody", not any(m.get("type") == "file_deleted" for m in b.inbox), [m.get("type") for m in b.inbox])

    for peer in (a, b, c):
        await peer.close()
    server.terminate()
    if failures:
        raise SystemExit(f"{len(failures)} check(s) failed")
    print("All checks passed.")


asyncio.run(main())
