"""End-to-end check of following a session from a phone against a real local
server: the link, the page, a connection that only looks in (it never moves
the person's session off their computer), talking to the team, and handing a
task to one's own computer and nobody else's.

Run it after `cargo build`, with the websockets package (12.x) installed:
    python demo/e2e/phone.py
"""
import asyncio, json, os, subprocess, sys, tempfile, time, urllib.request

import websockets

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from agent_runs import Peer, call, check, failures  # noqa: E402
import agent_runs  # noqa: E402

SERVER = os.path.expanduser("~/blueprint-server/target/debug/blueprint-server")
PORT = 3927
STATE = tempfile.mkdtemp(prefix="phone-")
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


class Phone(Peer):
    """The phone page's connection: it asks to watch, and its pass rides in
    the address, as a browser's has to."""

    async def connect(self):
        self.ws = await websockets.connect(
            f"ws://127.0.0.1:{PORT}/ws?session_id={self.session}&features=watch&token={self.token}", max_size=None
        )
        self.reader = asyncio.create_task(self._read())
        return await self.wait(lambda m: m.get("type") == "snapshot")


async def main():
    server = start_server()
    alice = call("POST", "/auth/register", {"email": "alice@example.test", "password": "e2e-only-password"})
    bob = call("POST", "/auth/register", {"email": "bob@example.test", "password": "e2e-only-password"})
    eve = call("POST", "/auth/register", {"email": "eve@example.test", "password": "e2e-only-password"})
    created = call("POST", "/sessions", {"name": "Shop Front", "goal": "Test the phone", "has_leader": True}, alice["token"])
    session, invite = created["session"]["id"], created["invite_token"]
    call("POST", f"/sessions/{session}/join", {"invite": invite}, bob["token"])
    call("PUT", f"/sessions/{session}/join-requests/{bob['user_id']}", {"approve": True}, alice["token"])

    page = urllib.request.urlopen(f"{BASE}/phone").read().decode()
    check("The phone page is served", "features=watch" in page and "remote_ask" in page, page[:120])

    link = call("POST", f"/sessions/{session}/phone-link", None, alice["token"])
    path = link.get("path", "")
    check("The link carries the session and a pass after the #", path.startswith(f"/phone#{session}."), path[:60])
    pass_token = path.split(f"{session}.", 1)[-1]
    try:
        call("POST", f"/sessions/{session}/phone-link", None, eve["token"])
        outsider = "got a link"
    except Exception:
        outsider = "refused"
    check("Someone outside the session gets no link", outsider == "refused", outsider)

    laptop = Peer("alice", alice["token"], session)
    await laptop.connect()
    b = Peer("bob", bob["token"], session)
    await b.connect()
    await laptop.wait(lambda m: m.get("type") == "peer_joined" and m.get("user_id") == bob["user_id"])

    phone = Phone("alice-phone", pass_token, session)
    snapshot = await phone.connect()
    check("The phone gets the session as it is", bool(snapshot) and snapshot.get("name") == "Shop Front", snapshot and snapshot.get("name"))
    check("Both people are shown as here, once each", sorted((snapshot or {}).get("peers", [])) == sorted([alice["user_id"], bob["user_id"]]), (snapshot or {}).get("peers"))
    moved = await laptop.wait(lambda m: m.get("type") == "moved_elsewhere", timeout=0.8)
    check("The laptop keeps the session when the phone looks in", moved is None, moved)
    joined = await b.wait(lambda m: m.get("type") == "peer_joined" and m.get("user_id") == alice["user_id"], timeout=0.8)
    check("Nobody is told that someone joined", joined is None, joined)

    # What the team's AIs do reaches the phone as it happens.
    await b.send({"type": "agent_run", "run_id": "r1", "agent": "My AI", "goal": "Add a due date", "status": "running", "files": []})
    seen = await phone.wait(lambda m: m.get("type") == "agent_run" and m["run"]["run_id"] == "r1")
    check("A teammate's run shows on the phone", bool(seen), seen)

    # Talking to the team from the phone.
    await phone.send({"type": "chat", "text": "On my way, looks good"})
    heard = await b.wait(lambda m: m.get("type") == "chat" and "On my way" in m.get("text", ""))
    check("A message from the phone reaches the team as that person", bool(heard) and heard.get("sender") == alice["user_id"], heard)

    # A task goes to that person's own computer, and to nobody else.
    await phone.send({"type": "remote_ask", "text": "Run the tests and fix what fails", "mode": "cloud"})
    task = await laptop.wait(lambda m: m.get("type") == "remote_ask")
    check("A task from the phone reaches the person's computer", bool(task) and task.get("mode") == "cloud" and "Run the tests" in task.get("text", ""), task)
    result = await phone.wait(lambda m: m.get("type") == "remote_ask_result")
    check("The phone is told it was delivered", bool(result) and result.get("delivered") is True, result)
    leaked = await b.wait(lambda m: m.get("type") == "remote_ask", timeout=0.6)
    check("A teammate never gets someone else's task", leaked is None, leaked)

    # How the task went comes back to the phone, and to nobody else: the
    # answer is the person's own, whatever they share with the team.
    check("The task says it is from the phone and carries a name to answer by", bool(task) and task.get("from") == "phone" and bool(task.get("ask_id")), task)
    await laptop.send({"type": "remote_ask_update", "ask_id": task["ask_id"], "state": "started"})
    began = await phone.wait(lambda m: m.get("type") == "remote_ask_update")
    check("The phone hears that its task began", bool(began) and began.get("state") == "started", began)
    await laptop.send({"type": "remote_ask_update", "ask_id": task["ask_id"], "state": "done", "text": "All 12 tests pass now.", "files": ["shop/cart.py"]})
    ended = await phone.wait(lambda m: m.get("type") == "remote_ask_update")
    check(
        "The AI's answer comes back to the phone with what changed",
        bool(ended) and ended.get("state") == "done" and ended.get("text") == "All 12 tests pass now." and ended.get("files") == ["shop/cart.py"],
        ended,
    )
    overheard = await b.wait(lambda m: m.get("type") == "remote_ask_update" or "12 tests" in json.dumps(m), timeout=0.6)
    check("The team never sees that answer", overheard is None, overheard)
    echoed = await laptop.wait(lambda m: m.get("type") == "remote_ask_update", timeout=0.3)
    check("Nor does it come back to the computer", echoed is None, echoed)
    await b.send({"type": "remote_ask_update", "ask_id": task["ask_id"], "state": "done", "text": "Not Alice's AI"})
    forged = await phone.wait(lambda m: m.get("type") == "remote_ask_update", timeout=0.6)
    check("A teammate can't answer for someone else's AI", forged is None, forged)
    await phone.send({"type": "remote_ask_update", "ask_id": task["ask_id"], "state": "done", "text": "From the phone itself"})
    await laptop.send({"type": "remote_ask_update", "ask_id": task["ask_id"], "state": "finished-ish", "text": "Not a state"})
    odd = await phone.wait(lambda m: m.get("type") == "remote_ask_update", timeout=0.6)
    check("A phone's own, and a made-up kind of, update goes nowhere", odd is None, odd)

    await phone.send({"type": "remote_ask", "text": "Delete everything", "mode": "shell"})
    refused = await phone.wait(lambda m: m.get("type") == "remote_ask_result")
    check("A made-up way of working isn't taken from a phone", bool(refused) and refused.get("delivered") is False, refused)
    slipped = await laptop.wait(lambda m: m.get("type") == "remote_ask", timeout=0.6)
    check("A refused task isn't passed on", slipped is None, slipped)

    # Agent works on the person's computer: what its AI needs a yes for is
    # asked on the phone, and the phone's answer goes to that computer only.
    await phone.send({"type": "remote_ask", "text": "Fix the failing test", "mode": "agent"})
    task = await laptop.wait(lambda m: m.get("type") == "remote_ask")
    check("An Agent task from the phone reaches the person's computer", bool(task) and task.get("mode") == "agent", task)
    await phone.wait(lambda m: m.get("type") == "remote_ask_result")
    await laptop.send({"type": "remote_ask_update", "ask_id": task["ask_id"], "state": "needs_ok", "id": "7", "text": "Run: npm test"})
    asked = await phone.wait(lambda m: m.get("type") == "remote_ask_update" and m.get("state") == "needs_ok")
    check("A step that needs a yes is asked on the phone", bool(asked) and asked.get("id") == "7" and asked.get("text") == "Run: npm test", asked)
    overheard = await b.wait(lambda m: m.get("type") == "remote_ask_update", timeout=0.5)
    check("The team doesn't see the question", overheard is None, overheard)
    await phone.send({"type": "remote_ok", "id": "7", "allow": True})
    told = await laptop.wait(lambda m: m.get("type") == "remote_ok")
    check("The phone's yes reaches the person's computer", bool(told) and told.get("id") == "7" and told.get("allow") is True, told)
    elsewhere = await b.wait(lambda m: m.get("type") == "remote_ok", timeout=0.5)
    check("And nobody else's", elsewhere is None, elsewhere)
    await b.send({"type": "remote_ok", "id": "7", "allow": True})
    forged = await laptop.wait(lambda m: m.get("type") == "remote_ok", timeout=0.6)
    check("A teammate's computer can't say yes for someone else", forged is None, forged)

    # A pull request: the phone only asks; the person's computer pushes with
    # its own git and says where the page is. No code comes through here.
    await phone.send({"type": "remote_pr"})
    asked_pr = await laptop.wait(lambda m: m.get("type") == "remote_pr")
    check("The phone's ask for a pull request reaches the person's computer", asked_pr is not None, asked_pr)
    not_theirs = await b.wait(lambda m: m.get("type") == "remote_pr", timeout=0.5)
    check("And nobody else's", not_theirs is None, not_theirs)
    page = "https://github.com/acme/shop/compare/i/fix-cart-1a2b?expand=1"
    await laptop.send({"type": "remote_ask_update", "ask_id": "phone", "state": "pr", "text": "Sent as branch i/fix-cart-1a2b.", "link": page})
    sent_pr = await phone.wait(lambda m: m.get("type") == "remote_ask_update" and m.get("state") == "pr")
    check("The page for the pull request comes back to the phone", bool(sent_pr) and sent_pr.get("link") == page and "i/fix-cart-1a2b" in (sent_pr.get("text") or ""), sent_pr)
    await laptop.send({"type": "remote_ask_update", "ask_id": "phone", "state": "pr", "text": "Sent.", "link": "javascript:alert(1)"})
    unsafe = await phone.wait(lambda m: m.get("type") == "remote_ask_update" and m.get("state") == "pr")
    check("Only a web page is passed on as the link", bool(unsafe) and unsafe.get("link") is None, unsafe)
    await b.send({"type": "remote_pr"})
    from_teammate = await laptop.wait(lambda m: m.get("type") == "remote_pr", timeout=0.6)
    check("A teammate's computer can't ask for someone else's pull request", from_teammate is None, from_teammate)

    # A phone only talks and hands over tasks: nothing else it sends is acted on.
    await phone.send({"type": "agent_run", "run_id": "fake", "agent": "My AI", "goal": "Not real", "status": "running", "files": []})
    fake = await b.wait(lambda m: m.get("type") == "agent_run" and m["run"]["run_id"] == "fake", timeout=0.6)
    check("A phone can't post work as its person's AI", fake is None, fake)
    await b.send({"type": "remote_ask", "text": "Do my work", "mode": "cloud"})
    cross = await laptop.wait(lambda m: m.get("type") == "remote_ask", timeout=0.6)
    check("A computer can't send a task to a teammate this way", cross is None, cross)

    # The pass in the link is not a sign-in: it only looks in on its session.
    try:
        call("GET", "/sessions", None, pass_token)
        as_login = "let in"
    except Exception:
        as_login = "refused"
    check("The pass can't be used to sign in", as_login == "refused", as_login)
    plain = Peer("alice-pass-as-computer", pass_token, session)
    await plain.connect()
    moved = await laptop.wait(lambda m: m.get("type") == "moved_elsewhere", timeout=0.8)
    check("The pass can't take the session from the computer, whatever it asks for", moved is None, moved)
    await plain.close()
    other = call("POST", "/sessions", {"name": "Other", "goal": "Not for this pass", "has_leader": True}, alice["token"])
    try:
        elsewhere = Phone("alice-elsewhere", pass_token, other["session"]["id"])
        await elsewhere.connect()
        reach = "connected"
        await elsewhere.close()
    except Exception:
        reach = "refused"
    check("The pass doesn't open another session", reach == "refused", reach)

    # The laptop reconnecting (a new window) leaves the phone looking in.
    laptop2 = Peer("alice", alice["token"], session)
    await laptop2.connect()
    moved = await laptop.wait(lambda m: m.get("type") == "moved_elsewhere")
    check("A new window still takes the session from the old one", bool(moved), moved)
    await phone.send({"type": "remote_ask", "text": "Plan the checkout", "mode": "plan"})
    task = await laptop2.wait(lambda m: m.get("type") == "remote_ask")
    check("The phone is still connected and reaches the new window", bool(task) and task.get("mode") == "plan", task)

    # With the computer gone there's nowhere to send a task, and closing the
    # phone isn't the person leaving.
    await laptop2.close()
    await b.wait(lambda m: m.get("type") == "peer_left" and m.get("user_id") == alice["user_id"])
    await phone.wait(lambda m: m.get("type") == "remote_ask_result", timeout=0.3)
    await phone.send({"type": "remote_ask", "text": "Anyone there?", "mode": "ask"})
    nobody = await phone.wait(lambda m: m.get("type") == "remote_ask_result")
    check("With the computer away the phone is told so", bool(nobody) and nobody.get("delivered") is False and "computer" in nobody.get("reason", ""), nobody)
    await phone.close()
    left = await b.wait(lambda m: m.get("type") == "peer_left", timeout=0.6)
    check("Closing the phone tells nobody anything", left is None, left)

    await b.close()
    server.terminate()
    server.wait()
    print()
    print("ALL PASSED" if not failures else f"{len(failures)} FAILED: {', '.join(failures)}")
    sys.exit(1 if failures else 0)


asyncio.run(main())
