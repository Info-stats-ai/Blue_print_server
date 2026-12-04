"""End-to-end check that documents and pictures reach the team whole,
against a real local server: the others get the file, the sender doesn't get
it back, a late joiner can list and fetch it, and what isn't a document or a
picture (or is too big, or holds keys) is refused.

Run it after `cargo build`, with the websockets package (12.x) installed:
    /tmp/wsenv/bin/python demo/e2e/blobs.py
"""
import asyncio, base64, hashlib, os, subprocess, sys, tempfile, time, urllib.request

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from agent_runs import Peer, call, check, failures  # noqa: E402
import agent_runs  # noqa: E402

SERVER = os.path.expanduser("~/blueprint-server/target/debug/blueprint-server")
PORT = 3926
STATE = tempfile.mkdtemp(prefix="blobs-")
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


def b64(data):
    return base64.b64encode(data).decode()


def digest(text):
    return hashlib.sha256(text.encode()).hexdigest()


def of(kind, path):
    return lambda m: m.get("type") == kind and m.get("path") == path


def notice(word):
    return lambda m: m.get("type") == "notice" and word in m.get("message", "")


async def main():
    server = start_server()
    people = {}
    for name in ("alice", "bob", "carol"):
        people[name] = call("POST", "/auth/register", {"email": f"{name}@example.test", "password": "e2e-only-password"})
    alice, bob, carol = people["alice"], people["bob"], people["carol"]
    created = call("POST", "/sessions", {"name": "Blobs", "goal": "Share documents and pictures", "has_leader": True}, alice["token"])
    session, invite = created["session"]["id"], created["invite_token"]
    for person in (bob, carol):
        call("POST", f"/sessions/{session}/join", {"invite": invite}, person["token"])
        call("PUT", f"/sessions/{session}/join-requests/{person['user_id']}", {"approve": True}, alice["token"])

    a = Peer("alice", alice["token"], session)
    b = Peer("bob", bob["token"], session)
    snapshot = await a.connect()
    await b.connect()
    check("The server says it takes documents and pictures", "file_blob" in (snapshot or {}).get("features", []), (snapshot or {}).get("features"))

    path = "docs/budget.xlsx"
    v1 = b64(bytes(range(256)) * 40)
    await a.send({"type": "file_blob", "path": path, "data": v1})
    taken = await a.wait(of("file_blob_accepted", path))
    check("The sender hears it was taken, with its version", taken is not None and taken.get("hash") == digest(v1), taken)
    got = await b.wait(of("file_blob", path))
    check("Bob gets the file whole, and from whom", got is not None and got.get("data") == v1 and got.get("user_id") == alice["user_id"], got and got.get("user_id"))
    await a.send({"type": "chat", "text": "ping"})
    await a.wait(lambda m: m.get("type") == "chat" and m.get("text") == "ping")
    check("The sender doesn't get its own file back", not any(m.get("type") == "file_blob" for m in a.inbox))

    # The same file again is no news.
    b.inbox.clear()
    await a.send({"type": "file_blob", "path": path, "data": v1})
    await a.wait(of("file_blob_accepted", path))
    await a.send({"type": "chat", "text": "pong"})
    await b.wait(lambda m: m.get("type") == "chat" and m.get("text") == "pong")
    check("Sending the same file again tells nobody", not any(m.get("type") == "file_blob" for m in b.inbox))

    # A newer version from Bob replaces it for everyone.
    v2 = b64(b"a newer spreadsheet" * 100)
    await b.send({"type": "file_blob", "path": path, "data": v2})
    newer = await a.wait(of("file_blob", path))
    check("Alice gets Bob's newer version", newer is not None and newer.get("data") == v2 and newer.get("user_id") == bob["user_id"])

    # Someone joining later sees what the team has and fetches it.
    c = Peer("carol", carol["token"], session)
    await c.connect()
    await c.send({"type": "blobs_request"})
    listed = await c.wait(lambda m: m.get("type") == "session_blobs")
    files = {f["path"]: f["hash"] for f in (listed or {}).get("files", [])}
    check("A late joiner sees the team's documents, newest version", files == {path: digest(v2)}, files)
    await c.send({"type": "blob_get", "path": path})
    fetched = await c.wait(of("file_blob", path))
    check("... and gets one whole on asking", fetched is not None and fetched.get("data") == v2 and fetched.get("hash") == digest(v2))
    c.inbox.clear()
    await c.send({"type": "blob_get", "path": "docs/nothing.pdf"})
    await c.send({"type": "chat", "text": "done"})
    await c.wait(lambda m: m.get("type") == "chat" and m.get("text") == "done")
    check("Asking for a file the team doesn't have gets nothing", not any(m.get("type") == "file_blob" for m in c.inbox))

    # What isn't shared, and why.
    small = b64(b"x")
    for label, message, word in [
        ("Code isn't sent this way", {"type": "file_blob", "path": "shop/cart.py", "data": small}, "isn't a document or a picture"),
        ("A path outside the project is refused", {"type": "file_blob", "path": "../outside.pdf", "data": small}, "isn't a path inside the project"),
        ("A file that holds keys is refused", {"type": "file_blob", "path": ".ssh/id_rsa.png", "data": small}, "keys or passwords"),
        ("A file over 4 MB is refused", {"type": "file_blob", "path": "docs/huge.pdf", "data": "A" * (4 * 1024 * 1024 * 4 // 3 + 100)}, "larger than 4 MB"),
        ("Data that isn't whole is refused", {"type": "file_blob", "path": "docs/broken.pdf", "data": "not base64 !!"}, "didn't arrive whole"),
    ]:
        a.inbox.clear(); b.inbox.clear()
        await a.send(message)
        told = await a.wait(notice(word))
        check(label, told is not None, [m.get("message") for m in a.inbox if m.get("type") == "notice"])
    check("... and none of those reached Bob", not any(m.get("type") == "file_blob" for m in b.inbox))

    # A file too big for one message goes in parts, and reaches the others in parts.
    check("The server says it takes files in parts", "file_blob_parts" in (snapshot or {}).get("features", []))
    part_size = 2 * 1024 * 1024
    big_path = "docs/deck.pdf"
    big = b64(os.urandom(5 * 1024 * 1024))
    pieces = [big[i:i + part_size] for i in range(0, len(big), part_size)]

    def part(path, index):
        return lambda m: m.get("type") == "file_blob_part" and m.get("path") == path and m.get("index") == index

    async def gather(peer, path, count):
        got = [await peer.wait(part(path, index), timeout=10.0) for index in range(count)]
        return got if all(got) else None

    a.inbox.clear(); b.inbox.clear(); c.inbox.clear()
    for index, piece in enumerate(pieces):
        await a.send({"type": "file_blob_part", "path": big_path, "hash": digest(big), "index": index, "total": len(pieces), "data": piece})
    taken = await a.wait(of("file_blob_accepted", big_path), timeout=10.0)
    check("A 5 MB file sent in parts is taken", taken is not None and taken.get("hash") == digest(big), taken)
    got = await gather(b, big_path, len(pieces))
    check(
        "Bob gets it in parts, in order, and they make the file",
        got is not None and "".join(p["data"] for p in got) == big and got[0].get("hash") == digest(big)
        and got[0].get("total") == len(pieces) and got[0].get("user_id") == alice["user_id"],
    )
    check("... never as one message too big to carry", not any(m.get("type") == "file_blob" for m in b.inbox))
    await c.send({"type": "blobs_request"})
    listed = await c.wait(lambda m: m.get("type") == "session_blobs")
    files = {f["path"]: f["hash"] for f in (listed or {}).get("files", [])}
    check("It is one of the team's documents", files.get(big_path) == digest(big), list(files))
    c.inbox.clear()
    await c.send({"type": "blob_get", "path": big_path})
    got = await gather(c, big_path, len(pieces))
    check("Someone asking for it gets it in parts too", got is not None and "".join(p["data"] for p in got) == big)

    # Parts that don't make the file named are dropped, and said once.
    a.inbox.clear(); b.inbox.clear()
    await a.send({"type": "file_blob_part", "path": "docs/skip.pdf", "hash": "x", "index": 0, "total": 3, "data": small})
    await a.send({"type": "file_blob_part", "path": "docs/skip.pdf", "hash": "x", "index": 2, "total": 3, "data": small})
    check("A part out of order drops the file", await a.wait(notice("didn't arrive whole")) is not None)
    await a.send({"type": "file_blob_part", "path": "docs/wrong.pdf", "hash": "not-its-version", "index": 0, "total": 2, "data": small})
    await a.send({"type": "file_blob_part", "path": "docs/wrong.pdf", "hash": "not-its-version", "index": 1, "total": 2, "data": small})
    check("Parts that don't add up to the version named are refused", await a.wait(notice("didn't arrive whole")) is not None)
    await a.send({"type": "file_blob_part", "path": "shop/cart.py", "hash": "x", "index": 0, "total": 2, "data": small})
    await a.send({"type": "file_blob_part", "path": "shop/cart.py", "hash": "x", "index": 1, "total": 2, "data": small})
    check("Code isn't sent in parts either, said at the first part", await a.wait(notice("isn't a document or a picture")) is not None)
    await a.send({"type": "chat", "text": "after parts"})
    await b.wait(lambda m: m.get("type") == "chat" and m.get("text") == "after parts")
    check("... said once, not once per part", not any(m.get("type") == "notice" for m in a.inbox), [m.get("message") for m in a.inbox if m.get("type") == "notice"])
    check("... and none of those reached Bob", not any(m.get("type") in ("file_blob", "file_blob_part") for m in b.inbox))

    for peer in (a, b, c):
        await peer.close()
    server.terminate()
    if failures:
        raise SystemExit(f"{len(failures)} check(s) failed")
    print("All checks passed.")


asyncio.run(main())
