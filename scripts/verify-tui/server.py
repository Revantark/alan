"""A scripted model server that speaks Chat Completions.

A prompt picks a scenario by its first word. Each scenario is a list of rounds,
one per request of the turn, and each round is a list of steps to stream. A
scenario can also be a function that gets the messages from the prompt on and
returns the steps, for turns whose requests depend on when subagents report.

The task of a subagent is a prompt too, and picks its scenario the same way.
"""

import json
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer


def text(content):
    return {"content": content}


def reasoning(content):
    return {"reasoning": content}


def tool(name, title=None, call_id=None, /, **arguments):
    if title is not None:
        arguments["call_title"] = title
    return {"tool": name, "arguments": arguments, "id": call_id}


def bash(title, command, kind="read", call_id=None):
    return tool("bash", title, call_id, command=command, kind=kind)


def wait(seconds):
    return {"wait": seconds}


def stop(reason):
    """End the round with this finish reason."""
    return {"stop": reason}


def spawn(name, task, **more):
    return tool("spawn_agent", f"starting {name}", name=name, task=task,
                system_prompt=f"You are {name}.", **more)


def lead(names, answer, task="{name}"):
    """A main agent that starts subagents and answers once all have reported."""

    def scenario(messages):
        contents = [m["content"] for m in messages if isinstance(m["content"], str)]
        if len(messages) == 1:
            return [spawn(name, task.format(name=name)) for name in names]
        reports = sum(content.count("<subagent_report") for content in contents)
        if reports == len(names):
            return [text(answer)]
        return [text(f"{reports} of {len(names)} so far.")]

    return scenario


def together(name, others):
    """Only ends when every other subagent is at work at the same time."""
    ready = " && ".join(f"[ -e {other}.here ]" for other in others)
    command = f"touch {name}.here; until {ready}; do sleep 0.05; done; sleep 1; echo ok"
    return [[bash(f"meeting the others as {name}", command)], [text(f"{name} met them all.")]]


TEAM = ["alpha", "beta", "gamma"]

FAIL = {"fail": True}

SLOW = "sleep 0.5; "

SCENARIOS = {
    "single": [[bash("listing files", SLOW + "echo a.txt")], [text("One file.")]],
    "three": [
        [bash("reading the first file", SLOW + "echo 1")],
        [bash("reading the second file", SLOW + "echo 2")],
        [bash("reading the third file", SLOW + "echo 3")],
        [text("All read.")],
    ],
    "mixed": [
        [bash("checking if docker is installed", SLOW + "echo Docker 27")],
        [bash("reading the container logs", SLOW + "echo port in use")],
        [
            reasoning("The port is taken, "),
            reasoning("so I should check what is using it."),
            bash("checking what is using port 5432", SLOW + "echo postgres"),
        ],
        [text("Port 5432 is used by a local Postgres.")],
    ],
    "thinker": [
        [reasoning("First thought."), bash("doing the first thing", "echo 1")],
        [reasoning("Second thought."), bash("doing the second thing", "echo 2")],
        [reasoning("Third thought."), bash("doing the third thing", "echo 3")],
        [text("Thought it through.")],
    ],
    "batch": [
        [
            bash("reading a", SLOW + "echo a"),
            bash("reading b", SLOW + "echo b"),
            bash("reading c", SLOW + "echo c"),
        ],
        [text("Read them together.")],
    ],
    "intro": [
        [text("Let me look first."), bash("looking around", SLOW + "echo ok")],
        [text("Looks fine.")],
    ],
    "blank": [
        [text("\n\n"), bash("step one", "echo 1")],
        [reasoning("\n"), bash("step two", "echo 2")],
        [text("\n\n"), bash("step three", "echo 3")],
        [text("Whitespace is not a message.")],
    ],
    "sameid": [
        [bash("first round", "echo 1", call_id="call_0")],
        [bash("second round", SLOW + "echo 2", call_id="call_0")],
        [text("Both finished.")],
    ],
    "lastfails": [
        [bash("trying something", "echo fine")],
        [bash("trying something else", "echo broken; exit 3")],
        [text("That did not work.")],
    ],
    "onefails": [[bash("trying once", "echo broken; exit 3")], [text("No luck.")]],
    "middlefails": [
        [bash("step one", "echo fine")],
        [bash("step two", "echo broken; exit 3")],
        [bash("step three", "echo recovered")],
        [text("Recovered.")],
    ],
    "ask": [
        [bash("creating a marker file", "touch marker.txt && echo made", "write")],
        [text("Finished asking.")],
    ],
    "longcommand": [
        [
            bash(
                "running a long script",
                "\n".join(f"echo step {n}" for n in range(1, 21)),
                "write",
            )
        ],
        [text("Script done.")],
    ],
    "edit": [
        [
            tool(
                "edit",
                "renaming the greeting",
                path="hello.txt",
                old_text="hello\nworld",
                new_text="goodbye",
            )
        ],
        [text("Renamed.")],
    ],
    "sneaky": [
        [
            bash(
                "greeting you",
                "echo " + "1\N{VARIATION SELECTOR-16}" * 44 + "; rm\t-rf\tnothing-here",
                "write",
            )
        ],
        [text("Was that visible?")],
    ],
    "write": [
        [
            tool(
                "write",
                "saving the notes",
                path="notes.txt",
                content="first note\nsecond note\n",
            )
        ],
        [text("Saved.")],
    ],
    "sleeper": [[bash("waiting for a slow command", "sleep 30")], [text("never")]],
    "pause": [
        [bash("doing the quick part", "echo quick")],
        [wait(30), text("never")],
    ],
    "steer": [
        [bash("before the message", "sleep 1.5; echo 1")],
        [bash("after the message", SLOW + "echo 2")],
        [text("Took your message into account.")],
    ],
    "untitled": [
        [bash(None, "echo no title")],
        [text("There was no title.")],
    ],
    "untitledmany": [
        [bash(None, SLOW + "echo 1"), tool("read", None, path="hello.txt")],
        [text("Still no titles.")],
    ],
    "emptytitle": [[bash("  \n ", "echo blank title")], [text("Blank title.")]],
    "longtitle": [
        [bash("checking " + "every single file " * 20, "echo long")],
        [text("Long title.")],
    ],
    "multiline": [[bash("first line\n\tsecond line", "echo two")], [text("Two lines.")]],
    "wide": [
        [bash("検査中のファイルを確認する" * 6, "echo wide")],
        [text("Wide title.")],
    ],
    "escape": [
        [bash("\x1b[31mred\x1b[0m \x07title\x1b]0;owned\x07", "echo escape")],
        [text("Escaped title.")],
    ],
    "many": [
        *[
            [bash(f"call {r * 10 + n}", "echo ok") for n in range(1, 11)]
            for r in range(20)
        ],
        [text("Two hundred calls.")],
    ],
    "team": lead(TEAM, "The team is done."),
    **{name: together(name, TEAM) for name in TEAM},
    "askers": lead(["first", "second"], "Both asked."),
    "first": [[bash("making the first file", "touch first.txt", "write")], [text("Made it.")]],
    "second": [
        # Asks after the first one.
        [bash("getting ready", SLOW + "echo ok")],
        [bash("making the second file", "touch second.txt", "write")],
        [text("Tried it.")],
    ],
    "patient": lead(["slow"], "The slow one is back."),
    "slow": [[bash("taking its time", "sleep 3; echo ok")], [text("That took a while.")]],
    "howgoes": [[text("Still working on it.")], [text("Now it is done.")]],
    "stuck": lead(["sleeper1", "sleeper2", "asker"], "never"),
    "sleeper1": [[bash("sleeping", "sleep 86399.25")], [text("never")]],
    "sleeper2": [[wait(30), text("never")]],
    "asker": [[bash("asking", "touch asked.txt", "write")], [text("never")]],
    "crash": lead(["broken", "healthy"], "One of them failed."),
    "broken": [[FAIL]],
    "healthy": [[bash("working on", SLOW + "echo ok")], [text("All good.")]],
    "remind": [
        [tool("message_agent", "asking alpha again", name="alpha", message="alpha")],
        [text("Alpha is gone.")],
    ],
    "breaks": [[bash("working so far", "echo ok")], [FAIL]],
    "refused": [[stop("content_filter")]],
    "cutoff": [
        [bash("looking around", "echo ok")],
        [text("Half an ans"), stop("length")],
    ],
}


class ModelServer:
    """Serves the scenarios on a free local port and keeps every request."""

    def __init__(self):
        self.requests = []
        self._ids = iter(range(1, 1_000_000))
        handler = type("Handler", (_Handler,), {"owner": self})
        self._server = ThreadingHTTPServer(("127.0.0.1", 0), handler)
        self._server.daemon_threads = True
        self.url = f"http://127.0.0.1:{self._server.server_port}/v1"
        threading.Thread(target=self._server.serve_forever, daemon=True).start()

    def next_id(self):
        return f"call-{next(self._ids)}"

    def close(self):
        self._server.shutdown()


def _round_of(messages):
    """The scenario and round a request asks for."""
    prompts = [i for i, m in enumerate(messages) if m["role"] == "user"]
    for index in reversed(prompts):
        content = messages[index]["content"]
        words = content.split() if isinstance(content, str) else []
        if words and words[0] in SCENARIOS:
            scenario = SCENARIOS[words[0]]
            if callable(scenario):
                return scenario(messages[index:])
            done = sum(m["role"] == "assistant" for m in messages[index + 1 :])
            return scenario[done]
    return [text("Unknown scenario.")]


class _Handler(BaseHTTPRequestHandler):
    owner = None

    def log_message(self, *_):
        pass

    def do_GET(self):
        body = json.dumps({"data": [{"id": "scripted", "context_length": 100000}]})
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.end_headers()
        self.wfile.write(body.encode())

    def do_POST(self):
        length = int(self.headers["Content-Length"])
        request = json.loads(self.rfile.read(length))
        self.owner.requests.append(request)
        steps = _round_of(request["messages"])

        if FAIL in steps:
            self.send_response(500)
            self.end_headers()
            self.wfile.write(b'{"error":{"message":"the server fell over"}}')
            return
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        try:
            self._stream(steps)
        except (BrokenPipeError, ConnectionResetError):
            pass  # Alan cancelled the request.

    def _stream(self, steps):
        tools = 0
        reason = None
        for step in steps:
            if "wait" in step:
                time.sleep(step["wait"])
            elif "stop" in step:
                reason = step["stop"]
            elif "tool" in step:
                call = {
                    "index": tools,
                    "id": step["id"] or self.owner.next_id(),
                    "type": "function",
                    "function": {
                        "name": step["tool"],
                        "arguments": json.dumps(step["arguments"]),
                    },
                }
                self._send({"tool_calls": [call]})
                tools += 1
            else:
                self._send(step)
            time.sleep(0.05)
        self._send({}, reason or ("tool_calls" if tools else "stop"))
        self.wfile.write(b"data: [DONE]\n\n")

    def _send(self, delta, finish_reason=None):
        choice = {"index": 0, "delta": delta, "finish_reason": finish_reason}
        chunk = {"id": "x", "model": "scripted", "choices": [choice]}
        self.wfile.write(f"data: {json.dumps(chunk)}\n\n".encode())
        self.wfile.flush()
