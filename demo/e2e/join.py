"""End-to-end check of joining by short code and short link against a real
local server: the code is six characters, the link is a page that opens the
app, the session's name is told only once someone is in, and guessing codes
is cut off.

Run it after `cargo build`, with the websockets package (12.x) installed:
    /tmp/wsenv/bin/python demo/e2e/join.py
"""
import asyncio, os, subprocess, sys, tempfile, time, urllib.error, urllib.request

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from agent_runs import Peer, call, check, failures  # noqa: E402
import agent_runs  # noqa: E402

SERVER = os.path.expanduser("~/blueprint-server/target/debug/blueprint-server")
PORT = 3923
STATE = tempfile.mkdtemp(prefix="join-")
BASE = f"http://127.0.0.1:{PORT}"
agent_runs.PORT = PORT
agent_runs.BASE = BASE


def start_server():
    env = dict(os.environ, DATABASE_URL=f"sqlite:{STATE}/e2e.db", JWT_SECRET="e2e-only", PORT=str(PORT))
    env.pop("ANTHROPIC_API_KEY", None)
    server = subprocess.Popen([SERVER], env=env, cwd=STATE, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    for _ in range(100):
        try:
            urllib.request.urlopen(f"{BASE}/robots.txt", timeout=1)
            return server
        except Exception:
            time.sleep(0.1)
    raise SystemExit("server didn't start")


def status_of(method, path, token=None, body=None):
    """The HTTP status of a call, and its JSON when it went well."""
    try:
        return 200, call(method, path, body, token)
    except urllib.error.HTTPError as error:
        return error.code, None


async def main():
    server = start_server()
    alice = call("POST", "/auth/register", {"email": "alice@example.test", "password": "e2e-only-password"})
    bob = call("POST", "/auth/register", {"email": "bob@example.test", "password": "e2e-only-password"})
    eve = call("POST", "/auth/register", {"email": "eve@example.test", "password": "e2e-only-password"})
    created = call("POST", "/sessions", {"name": "Shop Front", "goal": "Test joining", "has_leader": True}, alice["token"])
    session = created["session"]["id"]

    a = Peer("alice", alice["token"], session)
    snapshot = await a.connect()
    code = (snapshot or {}).get("join_code") or ""
    check("The join code is six clear characters", len(code) == 6 and code.isalnum() and code.upper() == code, code)

    # The short link is a page anyone can open; it only hands the code to the app.
    page = urllib.request.urlopen(f"{BASE}/j/{code.lower()}").read().decode()
    check("The short link opens the app on the session", f"i-ide://i-mode/join/{code}" in page, page[:200])
    wrong_page, _ = status_of("GET", "/j/not-a-code")
    check("A malformed short link leads nowhere", wrong_page == 404, wrong_page)

    # Bob types the code, however he types it.
    _, resolved = status_of("POST", f"/join-codes/{code[:3].lower()}%20{code[3:].lower()}", bob["token"])
    invite = (resolved or {}).get("invite", "")
    check("The code stands for the session's invite", invite.startswith(session + "."), invite)
    secret = invite.split(".", 1)[1] if "." in invite else ""

    asked = call("POST", f"/sessions/{session}/join", {"invite": secret}, bob["token"])
    check("Joining waits for the owner, and the name isn't told yet", asked.get("pending") is True and "name" not in asked, asked)
    call("PUT", f"/sessions/{session}/join-requests/{bob['user_id']}", {"approve": True}, alice["token"])
    joined = call("POST", f"/sessions/{session}/join", {"invite": secret}, bob["token"])
    check("Once in, the session's name comes with the answer", joined.get("pending") is False and joined.get("name") == "Shop Front", joined)

    # Joining again (a second click, a rejoin after leaving) is the same answer, never an error.
    again = call("POST", f"/sessions/{session}/join", {"invite": secret}, bob["token"])
    check("Joining again is fine", again.get("ok") is True and again.get("pending") is False, again)
    b = Peer("bob", bob["token"], session)
    check("Bob gets into the session", (await b.connect()) is not None)
    await b.close()
    b = Peer("bob", bob["token"], session)
    check("He can leave and come straight back", (await b.connect()) is not None)
    await b.close()

    # Guessing codes is cut off, and only for the one who guesses.
    wrong = [status_of("POST", f"/join-codes/ZZZZ{index:02d}".replace("0", "2").replace("1", "3"), eve["token"])[0] for index in range(8)]
    check("A wrong code is just not found", all(status == 404 for status in wrong), wrong)
    blocked, _ = status_of("POST", f"/join-codes/{code}", eve["token"])
    check("After many wrong codes even a right one is refused for a while", blocked == 400, blocked)
    fine, _ = status_of("POST", f"/join-codes/{code}", bob["token"])
    check("Someone else can still use the code", fine == 200, fine)

    await a.close()
    server.terminate()
    server.wait()
    print()
    print("ALL PASSED" if not failures else f"{len(failures)} FAILED: {', '.join(failures)}")
    sys.exit(1 if failures else 0)


asyncio.run(main())
