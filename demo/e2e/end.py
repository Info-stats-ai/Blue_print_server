"""End-to-end check of ending a session, against a real local server: only
the owner can, everyone hears it and is disconnected, and nobody connects to
it or joins it again, by link or by code.

Run it after `cargo build`, with the websockets package (12.x) installed:
    /tmp/wsenv/bin/python demo/e2e/end.py
"""
import asyncio, os, subprocess, sys, tempfile, time, urllib.error, urllib.request

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from agent_runs import Peer, call, check, failures  # noqa: E402
import agent_runs  # noqa: E402

SERVER = os.path.expanduser("~/blueprint-server/target/debug/blueprint-server")
PORT = 3925
STATE = tempfile.mkdtemp(prefix="end-")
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


def refused(method, path, body=None, token=None):
    """The error text the server answers with, or None if it let the call through."""
    try:
        call(method, path, body, token)
        return None
    except urllib.error.HTTPError as error:
        return f"{error.code} {error.read().decode()}"


async def cant_connect(peer):
    try:
        await asyncio.wait_for(peer.connect(), timeout=3)
        return False
    except Exception:
        return True


async def main():
    server = start_server()
    people = {}
    for name in ("alice", "bob", "carol"):
        people[name] = call("POST", "/auth/register", {"email": f"{name}@example.test", "password": "e2e-only-password"})
    alice, bob, carol = people["alice"], people["bob"], people["carol"]
    created = call("POST", "/sessions", {"name": "Ends", "goal": "End a session for everyone", "has_leader": True}, alice["token"])
    session, invite = created["session"]["id"], created["invite_token"]
    call("POST", f"/sessions/{session}/join", {"invite": invite}, bob["token"])
    call("PUT", f"/sessions/{session}/join-requests/{bob['user_id']}", {"approve": True}, alice["token"])

    a = Peer("alice", alice["token"], session)
    b = Peer("bob", bob["token"], session)
    snapshot = await a.connect()
    await b.connect()
    code = (snapshot or {}).get("join_code") or ""
    check("The session has a join code", len(code) == 6, code)
    check("The server says it can end a session", "end_session" in (snapshot or {}).get("features", []), (snapshot or {}).get("features"))
    check("Before, the session is in Bob's list", any(s["id"] == session for s in call("GET", "/sessions", token=bob["token"])))

    # Someone who doesn't own it can't end it.
    await b.send({"type": "end_session"})
    told = await b.wait(lambda m: m.get("type") == "notice")
    check("A member can't end the session", told is not None and "owner" in told.get("message", ""), told)
    await a.send({"type": "chat", "text": "still going"})
    check("... and it carries on", await b.wait(lambda m: m.get("type") == "chat" and m.get("text") == "still going") is not None)

    # The owner ends it: everyone hears, and by whom.
    await a.send({"type": "end_session"})
    heard = await b.wait(lambda m: m.get("type") == "session_ended")
    check("Bob hears the session ended, and who ended it", heard is not None and heard.get("user_id") == alice["user_id"], heard)
    check("Alice hears it too", await a.wait(lambda m: m.get("type") == "session_ended") is not None)
    await asyncio.sleep(0.5)
    check("Bob's connection is closed", b.ws.closed)

    # Nobody gets back in: not a member reconnecting, not someone new with the link or the code.
    check("A member can't reconnect", await cant_connect(Peer("bob", bob["token"], session)))
    check("The owner can't reconnect either", await cant_connect(Peer("alice", alice["token"], session)))
    by_link = refused("POST", f"/sessions/{session}/join", {"invite": invite}, carol["token"])
    check("The invite link no longer lets anyone ask to join", by_link is not None and "ended" in by_link, by_link)
    by_code = refused("POST", f"/join-codes/{code}", None, carol["token"])
    check("The join code says the session has ended", by_code is not None and "ended" in by_code, by_code)
    check("It is gone from Bob's list of sessions", not any(s["id"] == session for s in call("GET", "/sessions", token=bob["token"])))

    # A new session works as before.
    again = call("POST", "/sessions", {"name": "Next", "goal": "", "has_leader": False}, alice["token"])
    n = Peer("alice", alice["token"], again["session"]["id"])
    check("The owner can start a new session straight away", await n.connect() is not None)

    for peer in (a, b, n):
        try:
            await peer.close()
        except Exception:
            pass
    server.terminate()
    if failures:
        raise SystemExit(f"{len(failures)} check(s) failed")
    print("All checks passed.")


asyncio.run(main())
