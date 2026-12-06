"""End-to-end check of Track's comparison with main against a real local
server: each person tells how their copy compares (files not in main yet,
files in main not taken yet), everyone else hears it, and a late joiner gets
it with the session.

Run it after `cargo build`, with the websockets package (12.x) installed:
    /tmp/wsenv/bin/python demo/e2e/track.py
"""
import asyncio, os, subprocess, sys, tempfile, time, urllib.request

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from agent_runs import Peer, call, check, failures  # noqa: E402
import agent_runs  # noqa: E402

SERVER = os.path.expanduser("~/blueprint-server/target/debug/blueprint-server")
PORT = 3922
STATE = tempfile.mkdtemp(prefix="track-")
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


def track_of(user_id, ahead, behind):
    return lambda m: m.get("type") == "track" and m.get("user_id") == user_id and (m.get("ahead"), m.get("behind")) == (ahead, behind)


async def main():
    server = start_server()
    alice = call("POST", "/auth/register", {"email": "alice@example.test", "password": "e2e-only-password"})
    bob = call("POST", "/auth/register", {"email": "bob@example.test", "password": "e2e-only-password"})
    created = call("POST", "/sessions", {"name": "Track", "goal": "Test track", "has_leader": True}, alice["token"])
    session, invite = created["session"]["id"], created["invite_token"]
    call("POST", f"/sessions/{session}/join", {"invite": invite}, bob["token"])
    call("PUT", f"/sessions/{session}/join-requests/{bob['user_id']}", {"approve": True}, alice["token"])

    a = Peer("alice", alice["token"], session)
    first = await a.connect()
    check("A new session knows of no comparison yet", (first or {}).get("track") == {}, first and first.get("track"))

    await a.send({"type": "track", "ahead": 2, "behind": 1})
    check("The sender hears it too, like everyone", await a.wait(track_of(alice["user_id"], 2, 1)) is not None)

    b = Peer("bob", bob["token"], session)
    joined = await b.connect()
    check("A late joiner gets it with the session", (joined or {}).get("track") == {alice["user_id"]: [2, 1]}, joined and joined.get("track"))

    await b.send({"type": "track", "ahead": 0, "behind": 3})
    check("Alice hears how Bob's copy compares", await a.wait(track_of(bob["user_id"], 0, 3)) is not None)

    # Saying the same again is not news.
    await b.send({"type": "track", "ahead": 0, "behind": 3})
    await b.send({"type": "track", "ahead": 1, "behind": 0})
    heard = await a.wait(lambda m: m.get("type") == "track" and m.get("user_id") == bob["user_id"])
    check("The same numbers again aren't sent on", heard is not None and (heard["ahead"], heard["behind"]) == (1, 0), heard)

    await b.send({"type": "track", "ahead": 5_000_000, "behind": 0})
    capped = await a.wait(lambda m: m.get("type") == "track" and m.get("user_id") == bob["user_id"])
    check("Absurd numbers are capped", capped is not None and capped["ahead"] == 9999, capped)

    # On a git branch of their own, the same in commits: ahead of main, behind it.
    await b.send({"type": "track", "ahead": 1, "behind": 0, "commits": [3, 2]})
    with_commits = await a.wait(lambda m: m.get("type") == "track" and m.get("user_id") == bob["user_id"] and m.get("commits"))
    check("Commits ahead of and behind main are told too", with_commits is not None and with_commits["commits"] == [3, 2], with_commits)
    await b.send({"type": "track", "ahead": 1, "behind": 0})
    back = await a.wait(lambda m: m.get("type") == "track" and m.get("user_id") == bob["user_id"])
    check("Back on main, the commit numbers go away", back is not None and back.get("commits") is None, back)

    # What the branch holds, as that person's own computer reads it from git:
    # each file by how far along it is, and the newest commits. No GitHub.
    work = {
        "committed": ["shop/shipping.py"],
        "staged": ["shop/returns.py"],
        "changed": ["shop/cart.py", ".env", "node_modules/left-pad/index.js"],
        "log": ["Express delivery fee\nA longer explanation nobody asked for"],
    }
    await b.send({"type": "track", "ahead": 1, "behind": 0, "commits": [1, 0], "work": work})
    told = await a.wait(lambda m: m.get("type") == "track" and m.get("user_id") == bob["user_id"] and m.get("work"))
    held = (told or {}).get("work") or {}
    check("A branch's files are told by how far along each is", held.get("committed") == ["shop/shipping.py"] and held.get("staged") == ["shop/returns.py"], told)
    check("Secret-looking files and build leftovers are never named", held.get("changed") == ["shop/cart.py"], told)
    check("A commit is told by its first line", held.get("log") == ["Express delivery fee"], told)
    await a.close()
    a = Peer("alice", alice["token"], session)
    late = await a.connect()
    check("A late joiner gets what each branch holds", ((late or {}).get("track_work") or {}).get(bob["user_id"], {}).get("staged") == ["shop/returns.py"], late and late.get("track_work"))
    await b.send({"type": "track", "ahead": 1, "behind": 0, "commits": [1, 0]})
    cleared = await a.wait(lambda m: m.get("type") == "track" and m.get("user_id") == bob["user_id"])
    check("Someone who stops showing their changes is no longer listed", cleared is not None and cleared.get("work") is None, cleared)

    # Someone who leaves takes their comparison with them.
    await b.close()
    await asyncio.sleep(0.5)
    await a.close()
    c = Peer("alice", alice["token"], session)
    again = await c.connect()
    check("Someone who left is no longer compared", bob["user_id"] not in (again or {}).get("track", {}), again and again.get("track"))
    await c.close()
    server.terminate()
    server.wait()

    print()
    print("ALL PASSED" if not failures else f"{len(failures)} FAILED: {', '.join(failures)}")
    sys.exit(1 if failures else 0)


asyncio.run(main())
