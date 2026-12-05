"""End-to-end check of tasks that come in from Slack and Jira, against a real
local server and a pretend Slack and Jira that only record what they're sent:
the request has to be Slack's (or carry Jira's secret), the writer is matched
to their I account by email, the task reaches their own computer and nobody
else's, and what their AI answers is written back where they asked.

Run it after `cargo build`, with the websockets package (12.x) installed:
    python demo/e2e/outside.py
"""
import asyncio, base64, hashlib, hmac, json, os, subprocess, sys, tempfile, threading, time, urllib.error, urllib.parse, urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from agent_runs import Peer, call, check, failures  # noqa: E402
import agent_runs  # noqa: E402

SERVER = os.path.expanduser("~/blueprint-server/target/debug/blueprint-server")
PORT, PRETEND_PORT = 3937, 3938
STATE = tempfile.mkdtemp(prefix="outside-")
BASE = f"http://127.0.0.1:{PORT}"
agent_runs.PORT = PORT
agent_runs.BASE = BASE

# Made up for this check only.
BOT_TOKEN = "e2e-only-bot-token"
SIGNING = "e2e-only-signing-secret"
# The key the server writes to Jira with is Bob's own, as on a small team.
JIRA_EMAIL, JIRA_TOKEN = "bob@example.test", "e2e-only-jira-token"

SLACK_PEOPLE = {
    "UALICE": {"is_bot": False, "profile": {"email": "Alice@Example.test"}},
    "UCAROL": {"is_bot": False, "profile": {"email": "carol@example.test"}},
    "UEVE": {"is_bot": False, "profile": {"email": "eve-has-no-account@example.test"}},
    "UHIDDEN": {"is_bot": False, "profile": {}},
}
slack_posts, jira_comments, wrong_auth = [], [], []
# The comments the pretend Jira really holds, by (issue, comment number).
jira_holds = {}


class Pretend(BaseHTTPRequestHandler):
    """Slack's and Jira's APIs, as far as the server calls them."""

    def log_message(self, *args):
        pass

    def answer(self, value, status=200):
        body = json.dumps(value).encode()
        self.send_response(status)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def authorized(self):
        got = self.headers.get("authorization", "")
        basic = "Basic " + base64.b64encode(f"{JIRA_EMAIL}:{JIRA_TOKEN}".encode()).decode()
        ok = got == (f"Bearer {BOT_TOKEN}" if self.path.startswith("/slack/") else basic)
        if not ok:
            wrong_auth.append(self.path)
        return ok

    def do_GET(self):
        if not self.authorized():
            return self.answer({"ok": False, "error": "not_authed"}, 401)
        url = urllib.parse.urlparse(self.path)
        query = urllib.parse.parse_qs(url.query)
        if url.path == "/slack/users.info":
            person = SLACK_PEOPLE.get(query.get("user", [""])[0])
            return self.answer({"ok": True, "user": person} if person else {"ok": False, "error": "user_not_found"})
        if url.path == "/jira/rest/api/2/myself":
            return self.answer({"accountId": "acct-bob-own"})
        parts = url.path.split("/")
        if url.path.startswith("/jira/rest/api/2/issue/") and len(parts) == 9 and parts[7] == "comment":
            held = jira_holds.get((parts[6], parts[8]))
            return self.answer(held) if held else self.answer({}, 404)
        if url.path == "/jira/rest/api/2/user":
            # Bob lets his email be seen; nobody else does.
            return self.answer({"accountId": "acct-bob", "emailAddress": "bob@example.test"} if query.get("accountId") == ["acct-bob"] else {"accountId": "x"})
        if url.path == "/jira/rest/api/2/issue/SHOP-12":
            return self.answer({"fields": {"summary": "Checkout is slow", "description": "It takes 9 seconds."}})
        self.answer({}, 404)

    def do_POST(self):
        if not self.authorized():
            return self.answer({"ok": False, "error": "not_authed"}, 401)
        body = json.loads(self.rfile.read(int(self.headers.get("content-length", "0"))) or b"{}")
        if self.path == "/slack/auth.test":
            return self.answer({"ok": True, "team_id": "T1", "user_id": "UBOT"})
        if self.path == "/slack/chat.postMessage":
            slack_posts.append(body)
            return self.answer({"ok": True})
        if self.path.startswith("/jira/rest/api/2/issue/") and self.path.endswith("/comment"):
            jira_comments.append({"issue": self.path.split("/")[-2], "body": body.get("body", "")})
            return self.answer({"id": "1"}, 201)
        self.answer({}, 404)


def start_server():
    env = dict(
        os.environ,
        DATABASE_URL=f"sqlite:{STATE}/e2e.db",
        JWT_SECRET="e2e-only",
        PORT=str(PORT),
        SLACK_BOT_TOKEN=BOT_TOKEN,
        SLACK_SIGNING_SECRET=SIGNING,
        SLACK_API_URL=f"http://127.0.0.1:{PRETEND_PORT}/slack",
        JIRA_SITE=f"http://127.0.0.1:{PRETEND_PORT}/jira",
        JIRA_EMAIL=JIRA_EMAIL,
        JIRA_API_TOKEN=JIRA_TOKEN,
        OUTSIDE_NOT_STARTED_SECONDS="2",
    )
    env.pop("ANTHROPIC_API_KEY", None)
    server = subprocess.Popen([SERVER], env=env, cwd=STATE, stdout=open(f"{STATE}/server.log", "a"), stderr=subprocess.STDOUT)
    for _ in range(100):
        try:
            urllib.request.urlopen(f"{BASE}/robots.txt", timeout=1)
            return server
        except Exception:
            time.sleep(0.1)
    raise SystemExit("server didn't start; see " + STATE)


def post(path, body, headers=None):
    request = urllib.request.Request(BASE + path, data=body, method="POST", headers={"content-type": "application/json", **(headers or {})})
    try:
        with urllib.request.urlopen(request) as response:
            return response.status, response.read().decode()
    except urllib.error.HTTPError as error:
        return error.code, error.read().decode()


def from_slack(payload, secret=SIGNING, at=None, signed=True):
    body = json.dumps(payload).encode()
    at = str(int(time.time()) if at is None else at)
    signature = "v0=" + hmac.new(secret.encode(), f"v0:{at}:".encode() + body, hashlib.sha256).hexdigest()
    headers = {"x-slack-request-timestamp": at}
    if signed:
        headers["x-slack-signature"] = signature
    return post("/hooks/slack", body, headers)


def mention(event_id, user, text, team="T1", ts="111.1", thread=None, bot=False):
    event = {"type": "app_mention", "user": user, "text": text, "channel": "C1", "ts": ts}
    if thread:
        event["thread_ts"] = thread
    if bot:
        event["bot_id"] = "B1"
    return {"type": "event_callback", "team_id": team, "event_id": event_id, "event": event}


def jira_comment(comment_id, body, account="acct-bob", issue="SHOP-12", email=None, held=True, sent_body=None, path="/hooks/jira"):
    """Someone comments on the pretend Jira, and Jira tells the server. With
    `held` false nothing was really commented: the call is made up."""
    author = {"accountId": account, "displayName": "Someone"}
    if email:
        author["emailAddress"] = email
    if held:
        jira_holds[(issue, comment_id)] = {"id": comment_id, "body": body, "author": author}
    sent = {"id": comment_id, "body": body if sent_body is None else sent_body, "author": author}
    payload = {"webhookEvent": "comment_created", "comment": sent, "issue": {"key": issue, "fields": {"summary": "Checkout is slow"}}}
    return post(path, json.dumps(payload).encode())


async def written(to, match, timeout=3.0):
    deadline = time.time() + timeout
    while time.time() < deadline:
        for index, message in enumerate(to):
            if match(message):
                return to.pop(index)
        await asyncio.sleep(0.05)
    return None


def is_ask(message):
    return message.get("type") == "remote_ask"


async def main():
    pretend = ThreadingHTTPServer(("127.0.0.1", PRETEND_PORT), Pretend)
    threading.Thread(target=pretend.serve_forever, daemon=True).start()
    server = start_server()
    alice = call("POST", "/auth/register", {"email": "alice@example.test", "password": "e2e-only-password"})
    bob = call("POST", "/auth/register", {"email": "bob@example.test", "password": "e2e-only-password"})
    call("POST", "/auth/register", {"email": "carol@example.test", "password": "e2e-only-password"})
    created = call("POST", "/sessions", {"name": "Shop Front", "goal": "Test Slack and Jira", "has_leader": True}, alice["token"])
    session, invite = created["session"]["id"], created["invite_token"]
    call("POST", f"/sessions/{session}/join", {"invite": invite}, bob["token"])
    call("PUT", f"/sessions/{session}/join-requests/{bob['user_id']}", {"approve": True}, alice["token"])
    a, b = Peer("alice", alice["token"], session), Peer("bob", bob["token"], session)
    await a.connect()
    await b.connect()

    # --- Slack: only Slack's own requests count.
    status, text = from_slack({"type": "url_verification", "challenge": "abc123"})
    check("Slack's address check is answered", status == 200 and text == "abc123", (status, text))
    status, _ = from_slack(mention("Ev0", "UALICE", "<@UBOT> delete everything"), secret="somebody-else")
    check("A request signed by somebody else is refused", status == 401, status)
    status, _ = from_slack(mention("Ev0", "UALICE", "<@UBOT> delete everything"), signed=False)
    check("An unsigned request is refused", status == 401, status)
    status, _ = from_slack(mention("Ev0", "UALICE", "<@UBOT> delete everything"), at=int(time.time()) - 1000)
    check("An old request sent again is refused", status == 401, status)
    check("None of those reached a computer", await a.wait(is_ask, timeout=0.6) is None)

    # --- Slack: a task goes to the writer's own computer, and its answer comes back.
    status, _ = from_slack(mention("Ev1", "UALICE", "<@UBOT> fix the failing test"))
    task = await a.wait(is_ask)
    check("A mention is taken", status == 200, status)
    check(
        "The task reaches the writer's computer, for a cloud machine",
        bool(task) and task.get("text") == "fix the failing test" and task.get("mode") == "cloud" and task.get("from") == "slack",
        task,
    )
    check("A teammate's computer never gets it", await b.wait(is_ask, timeout=0.6) is None)
    await a.send({"type": "agent_run", "run_id": "r1", "agent": "My AI", "goal": "Cloud: fix the failing test", "status": "running", "files": []})
    started = await written(slack_posts, lambda p: "Working on it" in p.get("text", ""))
    check(
        "Slack is told it started, in the thread of the ask",
        bool(started) and started["text"] == "Working on it in Shop Front (Cloud)." and started["channel"] == "C1" and started["thread_ts"] == "111.1",
        started,
    )
    await a.send({"type": "agent_run", "run_id": "r1", "agent": "My AI", "goal": "Cloud: fix the failing test", "status": "running", "files": ["shop/cart.py"]})
    await a.send(
        {"type": "agent_run", "run_id": "r1", "agent": "My AI", "goal": "Cloud: fix the failing test", "status": "done", "files": ["shop/cart.py"], "summary": "Fixed **it** <!channel>"}
    )
    done = await written(slack_posts, lambda p: "Fixed" in p.get("text", ""))
    check("The AI's answer is written back with what changed", bool(done) and "Changed: shop/cart.py" in done["text"] and done["thread_ts"] == "111.1", done)
    check("An answer can't call the whole channel", bool(done) and "&lt;!channel&gt;" in done["text"] and "<!channel>" not in done["text"] and "*it*" in done["text"], done)
    check("Nothing else was said about it", await written(slack_posts, lambda p: True, timeout=0.6) is None, slack_posts)

    from_slack(mention("Ev1", "UALICE", "<@UBOT> fix the failing test"))
    check("The same event sent again isn't taken twice", await a.wait(is_ask, timeout=0.8) is None)

    # --- Slack: the computer says itself how the task went. That works whatever
    # its person shares with the team, and the team never sees it.
    from_slack(mention("Ev1b", "UALICE", "<@UBOT> ask: where is tax added?", ts="150.5"))
    task = await a.wait(is_ask)
    check("The task carries a name to answer by", bool(task) and str(task.get("ask_id", "")).startswith("o"), task)
    ask_id = (task or {}).get("ask_id", "")
    await b.send({"type": "remote_ask_update", "ask_id": ask_id, "state": "done", "text": "Not Alice's AI"})
    forged = await written(slack_posts, lambda p: p.get("thread_ts") == "150.5", timeout=0.6)
    check("A teammate can't answer for someone else's AI", forged is None, forged)
    await a.send({"type": "remote_ask_update", "ask_id": ask_id, "state": "started"})
    began = await written(slack_posts, lambda p: p.get("thread_ts") == "150.5")
    check("Its start is said in Slack", bool(began) and began["text"] == "Working on it in Shop Front (Ask).", began)
    await a.send({"type": "remote_ask_update", "ask_id": ask_id, "state": "started"})
    await a.send({"type": "agent_run", "run_id": "q1", "agent": "My AI", "goal": "Ask: where is tax added?", "status": "running", "files": []})
    again = await written(slack_posts, lambda p: p.get("thread_ts") == "150.5", timeout=0.6)
    check("And said once", again is None, again)
    await a.send({"type": "remote_ask_update", "ask_id": ask_id, "state": "done", "text": "In `shop/pricing.py`, after discounts.", "files": []})
    answered = await written(slack_posts, lambda p: p.get("thread_ts") == "150.5")
    check("The AI's own answer is written back", bool(answered) and answered["text"] == "In `shop/pricing.py`, after discounts.", answered)
    await a.send({"type": "agent_run", "run_id": "q1", "agent": "My AI", "goal": "Ask: where is tax added?", "status": "done", "files": []})
    twice = await written(slack_posts, lambda p: p.get("thread_ts") == "150.5", timeout=0.6)
    check("And written once", twice is None, twice)
    overheard = await b.wait(lambda m: m.get("type") == "remote_ask_update" or "after discounts" in json.dumps(m), timeout=0.4)
    check("The team never sees that answer", overheard is None, overheard)

    from_slack(mention("Ev1c", "UALICE", "<@UBOT> plan: the returns page", ts="160.6"))
    task = await a.wait(is_ask)
    await a.send({"type": "remote_ask_update", "ask_id": (task or {}).get("ask_id", ""), "state": "refused"})
    refused = await written(slack_posts, lambda p: p.get("thread_ts") == "160.6", timeout=1.5)
    check("A computer that won't take it says so at once", bool(refused) and "didn't start" in refused["text"], refused)

    # --- Slack: a question, asked in a thread, that the computer never starts.
    from_slack(mention("Ev2", "UALICE", "<@UBOT> ask: how is tax worked out?", ts="222.2", thread="100.0"))
    task = await a.wait(is_ask)
    check("\"ask:\" makes it a question about the code", bool(task) and task.get("mode") == "ask" and task.get("text") == "how is tax worked out?", task)
    waited = await written(slack_posts, lambda p: "didn't start" in p.get("text", ""), timeout=5)
    check("A task the computer doesn't start is said so, in its thread", bool(waited) and waited["thread_ts"] == "100.0" and "Open on phone" in waited["text"], waited)

    # --- Slack: who can't hand over a task.
    from_slack(mention("Ev3", "UEVE", "<@UBOT> fix the failing test", ts="333.3"))
    told = await written(slack_posts, lambda p: p.get("thread_ts") == "333.3")
    check("Someone with no I account is told so", bool(told) and "No I account" in told["text"], told)
    from_slack(mention("Ev4", "UHIDDEN", "<@UBOT> fix the failing test", ts="444.4"))
    told = await written(slack_posts, lambda p: p.get("thread_ts") == "444.4")
    check("Someone whose email can't be seen is told so", bool(told) and "can't see your email" in told["text"], told)
    from_slack(mention("Ev5", "UCAROL", "<@UBOT> fix the failing test", ts="555.5"))
    told = await written(slack_posts, lambda p: p.get("thread_ts") == "555.5")
    check("Someone whose computer is away is told so", bool(told) and "isn't in a session" in told["text"], told)
    from_slack(mention("Ev6", "UALICE", "<@UBOT>", ts="666.6"))
    told = await written(slack_posts, lambda p: p.get("thread_ts") == "666.6")
    check("A mention with nothing to do gets a line on how to ask", bool(told) and "ask:" in told["text"], told)
    from_slack(mention("Ev7", "UALICE", "<@UBOT> fix the failing test", team="T2", ts="777.7"))
    from_slack(mention("Ev8", "UALICE", "<@UBOT> fix the failing test", ts="888.8", bot=True))
    quiet = await written(slack_posts, lambda p: p.get("thread_ts") in ("777.7", "888.8"), timeout=0.8)
    check("Another workspace, and a bot's own words, get no answer", quiet is None, quiet)
    check("None of those reached a computer", await a.wait(is_ask, timeout=0.3) is None and await b.wait(is_ask, timeout=0.3) is None)

    # --- Jira: nothing a call says is believed. The comment is read from Jira.
    status, _ = jira_comment("900", "/i delete everything", held=False)
    check("A made-up call is taken without a word", status == 200, status)
    check("And reaches no computer: Jira holds no such comment", await b.wait(is_ask, timeout=0.8) is None and await a.wait(is_ask, timeout=0.2) is None)
    jira_comment("901", "Looks fine to me", sent_body="/i delete everything")
    check("A call that lies about what a real comment says changes nothing", await b.wait(is_ask, timeout=0.8) is None)

    # --- Jira: a comment written for I is a task for its writer's computer.
    status, _ = jira_comment("101", "/i plan: split the checkout")
    task = await b.wait(is_ask)
    check("A comment written for I is taken", status == 200, status)
    check(
        "It reaches its writer's computer as a plan, with what the issue is about",
        bool(task)
        and task.get("mode") == "plan"
        and task.get("from") == "jira"
        and task.get("text", "").startswith("split the checkout")
        and "SHOP-12: Checkout is slow" in task.get("text", "")
        and "It takes 9 seconds." in task.get("text", ""),
        task,
    )
    check("Nobody else's computer gets it", await a.wait(is_ask, timeout=0.6) is None)
    goal = "Plan: " + (task or {}).get("text", "")
    await b.send({"type": "agent_run", "run_id": "p1", "agent": "My AI", "goal": goal, "status": "running", "files": []})
    started = await written(jira_comments, lambda c: "Working on it" in c["body"])
    check("The issue is told it started, marked as I's words", bool(started) and started["issue"] == "SHOP-12" and started["body"] == "[I] Working on it in Shop Front (Plan).", started)
    await b.send({"type": "agent_run", "run_id": "p1", "agent": "My AI", "goal": goal, "status": "done", "files": [], "summary": "Split it in two: `cart` and `pay`."})
    done = await written(jira_comments, lambda c: "Split it" in c["body"])
    check("The plan is written back as a comment", bool(done) and done["issue"] == "SHOP-12" and "{{cart}}" in done["body"], done)

    jira_comment("101", "/i plan: split the checkout")
    jira_comment("102", "Looks good to me")
    jira_comment("103", "[I] /i fix it")
    jira_comment("104", "/i fix it", issue="SHOP-12/../../x")
    jira_comment("10x", "/i fix it")
    check("A repeat, a plain comment, I's own words and odd names do nothing", await b.wait(is_ask, timeout=1.0) is None and not jira_comments, jira_comments)
    # On a small team the key the server writes with is the asker's own, and
    # Jira doesn't show their email: the key's owner is known all the same.
    jira_comment("105", "I: ask: is it done?", account="acct-bob-own", path="/hooks/jira/an-address-from-the-first-setup")
    task = await b.wait(is_ask)
    check("The person whose key the server writes with can ask too, with \"I:\"", bool(task) and task.get("mode") == "ask" and task.get("text", "").startswith("is it done?"), task)
    await b.send({"type": "remote_ask_update", "ask_id": (task or {}).get("ask_id", ""), "state": "done", "text": "Not yet."})
    answered = await written(jira_comments, lambda c: "Not yet." in c["body"])
    check("And is answered", bool(answered) and answered["body"] == "[I] Not yet.", answered)
    jira_comment("106", "/i fix it", account="acct-stranger")
    told = await written(jira_comments, lambda c: True)
    check("Someone whose email Jira doesn't show is told so", bool(told) and "can't see your email" in told["body"], told)
    jira_comment("107", "@I ask: why is it slow?", account="acct-alice", email="alice@example.test")
    task = await a.wait(is_ask)
    check("\"@I\" works too, with the email Jira shows", bool(task) and task.get("mode") == "ask" and task.get("text", "").startswith("why is it slow?"), task)

    check("Slack and Jira were called with this server's own keys", not wrong_auth, wrong_auth)

    await a.close()
    await b.close()
    server.terminate()
    server.wait()
    pretend.shutdown()
    print()
    print("ALL PASSED" if not failures else f"{len(failures)} FAILED: {', '.join(failures)}")
    sys.exit(1 if failures else 0)


asyncio.run(main())
