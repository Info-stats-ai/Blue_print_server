"""End-to-end check of chats inside a session against a real local server:
a chat is started, named, written in, read back, kept apart from the first
chat, kept across a restart, and closed only by its starter or the owner.

Run it after `cargo build`, with the websockets package (12.x) installed:
    python3 -m venv /tmp/wsenv && /tmp/wsenv/bin/pip install websockets==12.0
    /tmp/wsenv/bin/python demo/e2e/chats.py
"""
import asyncio, os, sqlite3, subprocess, sys, tempfile, time, urllib.request

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from agent_runs import Peer, call, check, failures  # noqa: E402
import agent_runs  # noqa: E402

SERVER = os.path.expanduser("~/blueprint-server/target/debug/blueprint-server")
PORT = 3921
STATE = tempfile.mkdtemp(prefix="chats-")
DB_PATH = f"{STATE}/e2e.db"
agent_runs.PORT = PORT
agent_runs.BASE = f"http://127.0.0.1:{PORT}"

CHAT = "c17f3a9e2b1d-4e5f6a7b8c9d"
BOBS = "c27f3a9e2b1d-0e5f6a7b8c9d"


def start_server():
    env = dict(os.environ, DATABASE_URL=f"sqlite:{DB_PATH}", JWT_SECRET="e2e-local-only", PORT=str(PORT))
    env.pop("ANTHROPIC_API_KEY", None)
    env.pop("VOYAGE_API_KEY", None)
    proc = subprocess.Popen([SERVER], env=env, cwd=STATE, stdout=open(f"{STATE}/server.log", "a"), stderr=subprocess.STDOUT)
    for _ in range(80):
        try:
            urllib.request.urlopen(f"http://127.0.0.1:{PORT}/robots.txt", timeout=1)
            return proc
        except Exception:
            time.sleep(0.25)
    raise SystemExit("server didn't start; see " + STATE)


def chats_with(chat_id, title=None):
    def match(message):
        if message.get("type") != "chats":
            return False
        return any(chat["id"] == chat_id and (title is None or chat["title"] == title) for chat in message["chats"])
    return match


def said(text):
    return lambda m: m.get("type") == "chat" and m.get("text") == text


async def main():
    server = start_server()
    alice = call("POST", "/auth/register", {"email": "alice@example.test", "password": "e2e-only-password"})
    bob = call("POST", "/auth/register", {"email": "bob@example.test", "password": "e2e-only-password"})
    created = call("POST", "/sessions", {"name": "Chats", "goal": "Test chats", "has_leader": True}, alice["token"])
    session, invite = created["session"]["id"], created["invite_token"]
    call("POST", f"/sessions/{session}/join", {"invite": invite}, bob["token"])
    call("PUT", f"/sessions/{session}/join-requests/{bob['user_id']}", {"approve": True}, alice["token"])

    a, b = Peer("alice", alice["token"], session), Peer("bob", bob["token"], session)
    first = await a.connect()
    await b.connect()
    check("A new session has only its first chat", first is not None and first.get("chats") == [], first and first.get("chats"))

    # Bob starts a chat; both see it.
    await b.send({"type": "chat_new", "id": BOBS, "title": "New chat"})
    check("Alice sees the chat Bob started", await a.wait(chats_with(BOBS, "New chat")) is not None)
    check("Bob sees it too", await b.wait(chats_with(BOBS)) is not None)

    # The first message names it.
    await b.send({"type": "chat_rename", "id": BOBS, "title": "  Checkout\n redesign  "})
    check("A chat's name is one clean line", await a.wait(chats_with(BOBS, "Checkout redesign")) is not None)
    await b.wait(chats_with(BOBS, "Checkout redesign"))

    # Messages stay in the chat they were said in.
    await a.send({"type": "chat", "text": "hello in main"})
    main_echo = await b.wait(said("hello in main"))
    check("A message in the first chat carries no chat id", main_echo is not None and "chat_id" not in main_echo, main_echo)
    await b.send({"type": "chat", "text": "about the checkout", "chat_id": BOBS})
    in_chat = await a.wait(said("about the checkout"))
    check("A message in a chat says which chat", in_chat is not None and in_chat.get("chat_id") == BOBS, in_chat)
    await a.send({"type": "ai_reply", "label": "AI (Ask)", "text": "an AI answer here", "chat_id": BOBS})
    reply = await b.wait(said("an AI answer here"))
    check("An AI answer lands in the same chat", reply is not None and reply.get("chat_id") == BOBS, reply)

    await a.send({"type": "chat_history", "before_id": 2**62, "limit": 50, "chat_id": BOBS})
    page = await a.wait(lambda m: m.get("type") == "chat_page")
    texts = [m["text"] for m in (page or {}).get("messages", [])]
    check("The chat's history holds only its own messages", texts == ["about the checkout", "an AI answer here"] and page.get("chat_id") == BOBS, page)
    await a.send({"type": "chat_history", "before_id": 2**62, "limit": 50})
    page = await a.wait(lambda m: m.get("type") == "chat_page")
    texts = [m["text"] for m in (page or {}).get("messages", [])]
    check("The first chat's history holds only its own", texts == ["hello in main"], page)

    # A message for a chat that doesn't exist falls back to the first chat.
    await a.send({"type": "chat", "text": "to nowhere", "chat_id": "c-does-not-exist-000"})
    stray = await b.wait(said("to nowhere"))
    check("A message to an unknown chat goes to the first chat", stray is not None and "chat_id" not in stray, stray)

    # Bad ids are refused, and only the sender hears.
    await a.send({"type": "chat_new", "id": "x'; drop", "title": "Bad"})
    refused = await a.wait(lambda m: m.get("type") == "chat_refused")
    check("A chat with a strange id is refused", refused is not None, refused)

    # At rest, the name and the messages are sealed.
    raw = sqlite3.connect(DB_PATH)
    titles = [row[0] for row in raw.execute("SELECT title FROM session_chats")]
    stored = [row[0] for row in raw.execute("SELECT text FROM chat_messages WHERE chat_id = ?", (BOBS,))]
    raw.close()
    check("The chat's name is stored sealed", titles and all("Checkout" not in title for title in titles), titles)
    check("Its messages are stored sealed", stored and all("checkout" not in text for text in stored), stored)

    # Only the starter or the owner closes a chat.
    await a.send({"type": "chat_new", "id": CHAT, "title": "Alice's chat"})
    await b.wait(chats_with(CHAT))
    await a.wait(chats_with(CHAT))
    await b.send({"type": "chat_close", "id": CHAT})
    refused = await b.wait(lambda m: m.get("type") == "chat_refused")
    check("Bob can't close a chat Alice started", refused is not None and "only the person" in refused.get("reason", ""), refused)
    await a.send({"type": "chat_close", "id": BOBS})
    gone = await b.wait(lambda m: m.get("type") == "chats" and all(chat["id"] != BOBS for chat in m["chats"]))
    check("The owner can close any chat, and everyone sees it go", gone is not None, gone)
    await a.send({"type": "chat", "text": "after closing", "chat_id": BOBS})
    late = await b.wait(said("after closing"))
    check("A message to a closed chat goes to the first chat", late is not None and "chat_id" not in late, late)

    # A closed chat is offered for reopening, and comes back whole.
    check("The closed chat is listed as closed", gone is not None and [chat["id"] for chat in gone.get("closed", [])] == [BOBS], gone)
    await a.send({"type": "chat_reopen", "id": CHAT})
    refused = await a.wait(lambda m: m.get("type") == "chat_refused")
    check("An open chat can't be reopened", refused is not None and "isn't closed" in refused.get("reason", ""), refused)
    await b.send({"type": "chat_reopen", "id": BOBS})
    back = await a.wait(chats_with(BOBS, "Checkout redesign"))
    check("Bob reopens the chat he started, and everyone sees it back", back is not None and back.get("closed") == [], back)
    await b.wait(chats_with(BOBS))
    await a.send({"type": "chat_history", "before_id": 2**62, "limit": 50, "chat_id": BOBS})
    page = await a.wait(lambda m: m.get("type") == "chat_page")
    texts = [m["text"] for m in (page or {}).get("messages", [])]
    check("The reopened chat still has what was said in it", texts == ["about the checkout", "an AI answer here"], page)

    # After a short disconnect, a chat can be topped up from where it stopped.
    last_id = page["messages"][-1]["id"]
    await b.send({"type": "chat", "text": "said while Alice was away", "chat_id": BOBS})
    await a.wait(said("said while Alice was away"))
    await a.send({"type": "chat_since", "chat_id": BOBS, "after_id": last_id})
    since = await a.wait(lambda m: m.get("type") == "chat_since")
    texts = [m["text"] for m in (since or {}).get("messages", [])]
    check("Asking what was said since a message gives just the newer ones", texts == ["said while Alice was away"] and since.get("chat_id") == BOBS, since)
    check("A short answer says nothing more follows", since.get("has_more") is False, since)

    # The list of chats says how far each one has got, so someone who
    # reconnects can tell which ones moved on without them.
    newest = since["messages"][-1]["id"]
    await b.send({"type": "chat_rename", "id": BOBS, "title": "Checkout redesign"})
    listed = await a.wait(chats_with(BOBS))
    known = {chat["id"]: chat.get("last_id") for chat in (listed or {}).get("chats", [])}
    check("The list of chats tells each one's newest message", known.get(BOBS) == newest, known)

    # Missing more than one answer holds: it comes in pages, in order.
    for index in range(205):
        await b.send({"type": "chat", "text": f"line {index}", "chat_id": BOBS})
    await a.wait(said("line 204"), timeout=30)
    await a.send({"type": "chat_since", "chat_id": BOBS, "after_id": newest})
    first_page = await a.wait(lambda m: m.get("type") == "chat_since")
    got = [m["text"] for m in (first_page or {}).get("messages", [])]
    check("A long absence comes back a page at a time", len(got) == 200 and first_page.get("has_more") is True and got[0] == "line 0", (len(got), first_page and first_page.get("has_more")))
    await a.send({"type": "chat_since", "chat_id": BOBS, "after_id": first_page["messages"][-1]["id"]})
    rest = await a.wait(lambda m: m.get("type") == "chat_since")
    got = [m["text"] for m in (rest or {}).get("messages", [])]
    check("The next page finishes it", got == [f"line {index}" for index in range(200, 205)] and rest.get("has_more") is False, got)

    # The team's AI answers in the chat it was asked in (no key here, so it
    # answers with an error line: where that lands is what's checked).
    await b.send({"type": "chat", "text": "@agent what is left to do?", "chat_id": BOBS})
    answer = await a.wait(lambda m: m.get("type") == "chat" and m.get("sender") == "agent", timeout=8)
    check("The team's AI answers in the chat it was asked in", answer is not None and answer.get("chat_id") == BOBS, answer)
    await b.send({"type": "chat_close", "id": BOBS})
    await a.wait(lambda m: m.get("type") == "chats" and all(chat["id"] != BOBS for chat in m["chats"]))

    # Everything is still there after a restart.
    await a.send({"type": "chat", "text": "kept for later", "chat_id": CHAT})
    await b.wait(said("kept for later"))
    await a.close()
    await b.close()
    server.terminate()
    server.wait()
    server = start_server()
    c = Peer("bob", bob["token"], session)
    snapshot = await c.connect()
    chats = (snapshot or {}).get("chats", [])
    check("After a restart the open chat is still listed, by name", [chat["title"] for chat in chats] == ["Alice's chat"], chats)
    history = [m["text"] for m in (snapshot or {}).get("chat_history", [])]
    check("The first chat's history comes with the session", history == ["hello in main", "to nowhere", "after closing"], history)
    closed = [chat["title"] for chat in (snapshot or {}).get("closed_chats", [])]
    check("Closed chats are still offered after a restart", closed == ["Checkout redesign"], closed)
    await c.send({"type": "chat_history", "before_id": 2**62, "limit": 1, "chat_id": chats[0]["id"]})
    page = await c.wait(lambda m: m.get("type") == "chat_page")
    last = [m["id"] for m in (page or {}).get("messages", [])]
    check("A joining person is told each chat's newest message", last and last == [chats[0].get("last_id")], (last, chats))
    await c.close()
    server.terminate()
    server.wait()

    print()
    print("ALL PASSED" if not failures else f"{len(failures)} FAILED: {', '.join(failures)}")
    sys.exit(1 if failures else 0)


asyncio.run(main())
