"""How fast the server is at the things people feel: a chat message reaching a
teammate, a saved file reaching a teammate, a team memory search, and joining
a session that already has history. Run against the release build:

    cargo build --release
    /tmp/wsenv/bin/python demo/e2e/bench.py

Prints the middle and the slow end (95th percentile) of each, in milliseconds.
"""
import asyncio, json, os, statistics, subprocess, sys, tempfile, time, urllib.parse, urllib.request
import websockets

SERVER = os.path.expanduser(os.environ.get("BENCH_SERVER", "~/blueprint-server/target/release/blueprint-server"))
PORT = 3924
BASE = f"http://127.0.0.1:{PORT}"
STATE = tempfile.mkdtemp(prefix="bench-")


def call(method, path, body=None, token=None):
    request = urllib.request.Request(BASE + path, method=method, data=json.dumps(body).encode() if body is not None else None)
    request.add_header("content-type", "application/json")
    if token:
        request.add_header("authorization", f"Bearer {token}")
    with urllib.request.urlopen(request) as response:
        text = response.read().decode()
        return json.loads(text) if text else None


def start_server():
    env = dict(os.environ, DATABASE_URL=f"sqlite:{STATE}/bench.db", JWT_SECRET="bench-only", PORT=str(PORT))
    env.pop("ANTHROPIC_API_KEY", None)
    server = subprocess.Popen([SERVER], env=env, cwd=STATE, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    for _ in range(100):
        try:
            urllib.request.urlopen(f"{BASE}/robots.txt", timeout=1)
            return server
        except Exception:
            time.sleep(0.1)
    raise SystemExit("server didn't start")


async def connect(token, session):
    started = time.perf_counter()
    ws = await websockets.connect(f"ws://127.0.0.1:{PORT}/ws?session_id={session}", extra_headers={"authorization": f"Bearer {token}"}, max_size=None)
    while json.loads(await ws.recv()).get("type") != "snapshot":
        pass
    return ws, (time.perf_counter() - started) * 1000


async def until(ws, match, timeout=5.0):
    deadline = time.perf_counter() + timeout
    while True:
        message = json.loads(await asyncio.wait_for(ws.recv(), timeout=max(0.01, deadline - time.perf_counter())))
        if match(message):
            return message


def report(name, samples):
    samples = sorted(samples)
    p95 = samples[int(len(samples) * 0.95) - 1]
    print(f"{name:<44} middle {statistics.median(samples):7.2f} ms   slow end {p95:7.2f} ms   worst {samples[-1]:7.2f} ms   ({len(samples)} runs)")
    return statistics.median(samples), p95


async def main():
    server = start_server()
    alice = call("POST", "/auth/register", {"email": "alice@example.test", "password": "bench-only-password"})
    bob = call("POST", "/auth/register", {"email": "bob@example.test", "password": "bench-only-password"})
    created = call("POST", "/sessions", {"name": "Bench", "goal": "Speed", "has_leader": False}, alice["token"])
    session, invite = created["session"]["id"], created["invite_token"]
    call("POST", f"/sessions/{session}/join", {"invite": invite}, bob["token"])
    call("PUT", f"/sessions/{session}/join-requests/{bob['user_id']}", {"approve": True}, alice["token"])
    a, _ = await connect(alice["token"], session)
    b, _ = await connect(bob["token"], session)

    # A chat message, from one person's send to the other person's screen.
    chat = []
    for index in range(300):
        text = f"Message {index}: we decided the cart total rounds to two decimals and coupons apply before shipping"
        started = time.perf_counter()
        await a.send(json.dumps({"type": "chat", "text": text}))
        await until(b, lambda m: m.get("type") == "chat" and m.get("text") == text)
        chat.append((time.perf_counter() - started) * 1000)
    report("Chat message to a teammate", chat)

    # A saved file, from one person's save to the other person's copy.
    saves = []
    body = "def total(cart):\n    return sum(item.price for item in cart)\n" * 40
    for index in range(150):
        path = f"shop/module_{index % 6}.py"
        content = f"# version {index}\n{body}"
        started = time.perf_counter()
        await a.send(json.dumps({"type": "file_save", "path": path, "content": content}))
        await until(b, lambda m: m.get("path") == path and m.get("type", "").startswith("file"))
        saves.append((time.perf_counter() - started) * 1000)
    report("Saved file (about 2 KB) to a teammate", saves)

    # Team memory, over what was said above plus a few pinned decisions.
    for text in ("Decision: prices are stored in cents", "Decision: coupons never stack", "Decision: shipping is free over 50 euros"):
        await a.send(json.dumps({"type": "pin_decision", "text": text}))
    await asyncio.sleep(0.5)
    searches = []
    for index in range(40):
        query = urllib.parse.quote(["how do coupons work", "rounding of the cart total", "shipping cost rule", "price storage"][index % 4])
        started = time.perf_counter()
        hits = call("GET", f"/sessions/{session}/memory?q={query}&limit=5", None, alice["token"])
        searches.append((time.perf_counter() - started) * 1000)
    report(f"Team memory search ({len(hits)} hits, 300 messages kept)", searches)

    # Joining a session that already has all of that.
    joins = []
    for _ in range(12):
        ws, took = await connect(bob["token"], session)
        joins.append(took)
        await ws.close()
    report("Joining the session (to the first full picture)", joins)

    await a.close()
    server.terminate()
    server.wait()


asyncio.run(main())
