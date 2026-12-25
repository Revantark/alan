#!/usr/bin/env python3
"""Drive the real Alan in a detached tmux session and check what it shows.

    cargo build -p alan
    python3 scripts/verify-tui/verify.py              # every case
    python3 scripts/verify-tui/verify.py mixed resize # some of them
    python3 scripts/verify-tui/verify.py --out shots  # keep the screens

Needs tmux. Alan talks to a scripted local server (server.py), stores its data
in a temporary directory and runs on its own tmux socket, so no account, saved
session or open terminal is touched.
"""

import argparse
import os
import pathlib
import re
import shlex
import subprocess
import sys
import tempfile
import time

from server import ModelServer

ROOT = pathlib.Path(__file__).resolve().parents[2]
SPINNER = "⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏"
MARKS = SPINNER + "✓✗"
RED = "38;2;240;180;184"
GREEN = "38;2;184;224;194"
CASES = {}


class Failed(Exception):
    pass


def case(function):
    CASES[function.__name__] = function
    return function


def check(condition, message):
    if not condition:
        raise Failed(message)


class App:
    """One Alan in one tmux session."""

    def __init__(self, options, server, home, name):
        self.binary = options.bin
        self.socket = str(home / "tmux.sock")
        self.server = server
        self.home = home
        self.project = home / "project"
        self.name = name
        self.shots = []
        (home / ".alan").mkdir(parents=True)
        self.project.mkdir()
        (self.project / ".git").mkdir()
        (self.project / "hello.txt").write_text("hello\nworld\n")
        providers = f'{{"name":"mock","url":"{server.url}","api":"ChatCompletions"}}'
        (home / ".alan/providers.json").write_text(f'{{"providers":[{providers}]}}')

    def environment(self):
        return {
            "PATH": os.environ["PATH"],
            "HOME": str(self.home),
            "ALAN_HOME": str(self.home),
            "ALAN_PROVIDER": "mock",
            "ALAN_MODEL": "scripted",
            "LANG": "en_US.UTF-8",
            # The update check must not reach the network, nor change the chat.
            "HTTPS_PROXY": "http://127.0.0.1:9",
            "NO_PROXY": "127.0.0.1",
        }

    def tmux(self, *arguments):
        command = ["tmux", "-S", self.socket, "-f", "/dev/null", *arguments]
        done = subprocess.run(command, capture_output=True, text=True)
        if done.returncode != 0:
            raise Failed(f"tmux {arguments[0]}: {done.stderr.strip()}")
        return done.stdout

    def start(self, *arguments, width=100, height=60):
        environment = [f"{key}={value}" for key, value in self.environment().items()]
        command = shlex.join(["env", "-i", "TERM=xterm-256color", "COLORTERM=truecolor",
                              *environment, self.binary, *arguments])
        self.tmux("new-session", "-d", "-s", "alan", "-x", str(width), "-y", str(height),
                  "-c", str(self.project), command)
        self.tmux("set", "-g", "remain-on-exit", "on")
        self.until(lambda s: "idle" in s, "Alan to start")
        return self

    def stop(self):
        subprocess.run(["tmux", "-S", self.socket, "kill-server"], capture_output=True)

    def screen(self, colors=False):
        flags = ["-e"] if colors else []
        return self.tmux("capture-pane", "-p", *flags, "-t", "alan")

    def keep(self, label):
        self.shots.append((label, self.screen()))

    def chat(self):
        """The lines of the conversation, without padding and empty ones."""
        lines = [line.rstrip("▌ ").strip() for line in self.screen().splitlines()[1:]]
        for index, line in enumerate(lines):
            status = re.match(r"\S (idle|thinking|waiting for \d+ subagent)", line)
            if status or line.startswith("Permission req"):
                lines = lines[:index]
                break
        return [line for line in lines if line]

    def key(self, name):
        self.tmux("send-keys", "-t", "alan", name)

    def type(self, text):
        self.tmux("send-keys", "-t", "alan", "-l", text)
        time.sleep(0.1)

    def send(self, text):
        self.type(text)
        self.key("Enter")

    def wheel_up(self):
        # An SGR mouse report: the wheel turned up over the chat.
        self.tmux("send-keys", "-t", "alan", "-l", "\x1b[<64;10;5M")

    def resize(self, width, height):
        self.tmux("resize-window", "-t", "alan", "-x", str(width), "-y", str(height))
        time.sleep(0.2)

    def until(self, condition, what, timeout=10.0):
        """Poll the screen; returns every different screen seen on the way."""
        seen = []
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            screen = self.screen()
            if not seen or seen[-1] != screen:
                seen.append(screen)
            if condition(screen):
                return seen
            time.sleep(0.02)
        raise Failed(f"timed out waiting for {what}")

    def until_text(self, text, timeout=10.0):
        return self.until(lambda s: text in s, repr(text), timeout)

    def finish(self, last_text, timeout=15.0):
        """Wait for the turn to end; returns the screens seen on the way."""
        return self.until(
            lambda s: last_text in s and re.search(r"\S idle", s),
            f"the turn to end with {last_text!r}",
            timeout,
        )

    def run(self, scenario, last_text):
        self.send(scenario)
        frames = self.finish(last_text)
        self.keep("after")
        return frames


def marked(screen):
    """Every line with a spinner, tick or cross, as (mark, text)."""
    pattern = rf"^\s*([{MARKS}]) (.*?)[▌ ]*$"
    return re.findall(pattern, screen, re.MULTILINE)


def titles_over_time(frames):
    """The titles shown, in order, without repeats."""
    titles = []
    for frame in frames:
        for _, title in marked(frame):
            if not titles or titles[-1] != title:
                titles.append(title)
    return titles


def mark_color(app, text):
    """The color in force at the mark of the line showing `text`."""
    for line in app.screen(colors=True).splitlines():
        if text in line:
            found = re.search(rf"\x1b\[([\d;]+)m[{MARKS}]", line)
            return found.group(1) if found else ""
    raise Failed(f"{text!r} is not on the screen")


@case
def single(app):
    """1. One tool, then text: spinner, then a tick and the same sentence."""
    app.start()
    frames = app.run("single", "One file.")
    spinning = {mark for f in frames for mark, _ in marked(f) if mark in SPINNER}
    check(len(spinning) > 2, f"the spinner did not turn: {spinning}")
    check(app.chat() == ["single", "✓ listing files", "One file."], app.chat())
    check(GREEN in mark_color(app, "listing files"), "the tick is not green")
    check("echo a.txt" not in "".join(frames), "the command was listed")


@case
def three(app):
    """2. Three tools: one line, replaced twice, then a count."""
    app.start()
    frames = app.run("three", "All read.")
    check(all(len(marked(f)) <= 1 for f in frames), "more than one line at a time")
    check(
        titles_over_time(frames)
        == [
            "reading the first file",
            "reading the second file",
            "reading the third file",
            "Ran 3 tools",
        ],
        titles_over_time(frames),
    )
    rows = {
        row
        for frame in frames
        for row, line in enumerate(frame.splitlines())
        if re.match(rf"\s*[{MARKS}] ", line)
    }
    check(len(rows) == 1, f"the line moved between rows {rows}")
    check(app.chat() == ["three", "✓ Ran 3 tools", "All read."], app.chat())


@case
def mixed(app):
    """3. tool, tool, reasoning, tool, text."""
    app.start()
    app.run("mixed", "Port 5432 is used")
    expected = [
        "mixed",
        "✓ Ran 2 tools",
        "The port is taken, so I should check what is using it.",
        "✓ checking what is using port 5432",
        "Port 5432 is used by a local Postgres.",
    ]
    check(app.chat() == expected, app.chat())


@case
def thinker(app):
    """4. Reasoning before every tool: each keeps its sentence."""
    app.start()
    app.run("thinker", "Thought it through.")
    expected = [
        "thinker",
        "First thought.",
        "✓ doing the first thing",
        "Second thought.",
        "✓ doing the second thing",
        "Third thought.",
        "✓ doing the third thing",
        "Thought it through.",
    ]
    check(app.chat() == expected, app.chat())


@case
def batch(app):
    """5. Several tools in one message look like separate messages."""
    app.start()
    frames = app.run("batch", "Read them together.")
    check(
        titles_over_time(frames)
        == ["reading a", "reading b", "reading c", "Ran 3 tools"],
        titles_over_time(frames),
    )
    check(app.chat() == ["batch", "✓ Ran 3 tools", "Read them together."], app.chat())


@case
def intro(app):
    """6. Text and a tool in one message: the text comes first."""
    app.start()
    app.run("intro", "Looks fine.")
    expected = ["intro", "Let me look first.", "✓ looking around", "Looks fine."]
    check(app.chat() == expected, app.chat())


@case
def blank(app):
    """Bare newlines between tools do not split the group."""
    app.start()
    app.run("blank", "Whitespace is not a message.")
    expected = ["blank", "✓ Ran 3 tools", "Whitespace is not a message."]
    check(app.chat() == expected, app.chat())


@case
def sameid(app):
    """A server that reuses call ids does not leave a spinner behind."""
    app.start()
    app.run("sameid", "Both finished.")
    check(app.chat() == ["sameid", "✓ Ran 2 tools", "Both finished."], app.chat())


@case
def failures(app):
    """7 and 8. A cross only when the last tool failed."""
    app.start()
    app.run("onefails", "No luck.")
    check("✗ trying once" in app.chat(), app.chat())
    check(RED in mark_color(app, "trying once"), "the cross is not red")
    app.run("lastfails", "That did not work.")
    check("✗ Ran 2 tools" in app.chat(), app.chat())
    app.run("middlefails", "Recovered.")
    check("✓ Ran 3 tools" in app.chat(), app.chat())
    check("broken" not in app.screen(), "error output is shown while closed")

    app.key("C-o")
    app.until_text("✗ step two")
    app.keep("opened")
    chat = app.chat()
    start = chat.index("✓ Ran 3 tools")
    check(
        chat[start + 1 : start + 4] == ["✓ step one", "$ echo fine", "fine"],
        chat[start:],
    )
    check(any("exit" in line and "broken" in line for line in chat[start:]), chat[start:])


@case
def permission(app):
    """9. The prompt shows title and command; allow, deny and stop settle."""
    app.start()
    marker = app.project / "marker.txt"
    prompt = "Permission required: creating a marker file"

    app.send("ask")
    app.until_text(prompt)
    app.keep("asking")
    screen = app.screen()
    check("$ touch marker.txt && echo made" in screen, "the command is missing")
    check(marked(screen)[0][0] in SPINNER, "the line is not live while asking")
    check(not marker.exists(), "the tool ran before it was allowed")
    app.key("8")
    app.finish("Finished asking.")
    app.keep("denied")
    check("✗ creating a marker file" in app.chat(), app.chat())
    check(not marker.exists(), "a denied tool ran")

    app.send("/new")
    time.sleep(0.5)
    app.send("ask")
    app.until_text(prompt)
    app.key("1")
    app.finish("Finished asking.")
    app.keep("allowed")
    check("✓ creating a marker file" in app.chat(), app.chat())
    check(marker.exists(), "an allowed tool did not run")

    app.send("/new")
    time.sleep(0.5)
    app.send("ask")
    app.until_text(prompt)
    app.key("0")
    app.until(lambda s: re.search(r"\S idle", s), "the turn to stop")
    app.keep("stopped")
    check("✗ creating a marker file" in app.chat(), app.chat())


@case
def longcommand(app):
    """10. A long command says there is more, and Ctrl+O shows all of it."""
    app.start(height=50)
    app.send("longcommand")
    app.until_text("Permission required: running a long script")
    app.keep("asking")
    screen = app.screen()
    check("… 14 more lines, Ctrl+O shows all" in screen, "no hint that there is more")
    check("echo step 20" not in screen, "the whole command is shown at once")
    check("Stop[0]" in screen, "the options are missing")
    app.key("C-o")
    app.until_text("echo step 20")
    app.keep("opened")
    check("Stop[0]" in app.screen(), "opening closed the prompt")
    app.key("8")
    app.finish("Script done.")


@case
def edit(app):
    """10. An edit names its file and shows the change before it is allowed."""
    app.start()
    app.send("edit")
    app.until_text("Permission required: renaming the greeting")
    app.keep("asking")
    for line in ["edit: hello.txt", "- hello", "- world", "+ goodbye"]:
        check(line in app.screen(), f"{line!r} is missing")
    app.key("1")
    app.finish("Renamed.")
    changed = (app.project / "hello.txt").read_text()
    check(changed == "goodbye\n", changed)


@case
def hidden(app):
    """21. Nothing in a command or a written file is hidden from the prompt."""
    app.start(width=100)
    app.send("sneaky")
    app.until_text("Permission required: greeting you")
    app.keep("sneaky command")
    check("rm    -rf    nothing-here" in app.screen(), "part of the command is hidden")
    app.key("8")
    app.finish("Was that visible?")

    app.send("write")
    app.until_text("Permission required: saving the notes")
    app.keep("write")
    for line in ["write: notes.txt", "+ first note", "+ second note"]:
        check(line in app.screen(), f"{line!r} is missing")
    app.key("1")
    app.finish("Saved.")
    check((app.project / "notes.txt").exists(), "the file was not written")


@case
def cancel(app):
    """11. Ctrl+C during a tool, and while waiting for the model."""
    app.start()
    app.send("sleeper")
    app.until_text("waiting for a slow command")
    time.sleep(0.3)
    app.key("C-c")
    app.until(lambda s: re.search(r"\S idle", s), "the turn to stop")
    app.keep("during a tool")
    check("✗ waiting for a slow command" in app.chat(), app.chat())

    app.send("pause")
    app.until_text("✓ doing the quick part")
    time.sleep(0.3)
    app.key("C-c")
    app.until(lambda s: re.search(r"\S idle", s), "the turn to stop")
    app.keep("between tools")
    check("✓ doing the quick part" in app.chat(), app.chat())
    before = app.screen()
    time.sleep(0.5)
    check(app.screen() == before, "something still moves after stopping")


@case
def steer(app):
    """12. A message sent during a run ends it, and a new run starts."""
    app.start()
    app.send("steer")
    app.until_text("before the message")
    app.send("please be careful")
    app.finish("Took your message into account.")
    app.keep("after")
    expected = [
        "steer",
        "✓ before the message",
        "please be careful",
        "✓ after the message",
        "Took your message into account.",
    ]
    check(app.chat() == expected, app.chat())


@case
def titles(app):
    """13. Missing, blank, long, multi-line, wide and hostile titles."""
    app.start(width=70, height=90)
    app.run("untitled", "There was no title.")
    check("✓ $ echo no title" in app.chat(), app.chat())
    app.run("emptytitle", "Blank title.")
    check("✓ $ echo blank title" in app.chat(), app.chat())
    app.run("multiline", "Two lines.")
    check("✓ first line second line" in app.chat(), app.chat())

    app.run("untitledmany", "Still no titles.")
    app.key("C-o")
    app.until_text("✓ read: hello.txt")
    app.key("C-o")
    app.until(lambda s: "read: hello.txt" not in s, "the details to close")

    app.run("longtitle", "Long title.")
    app.run("wide", "Wide title.")
    for start in ["✓ checking every", "✓ 検査中"]:
        lines = [line for line in app.chat() if line.startswith(start)]
        check(len(lines) == 1 and lines[0].endswith("…"), lines)

    app.run("escape", "Escaped title.")
    check("✓ [31mred[0m title]0;owned" in app.chat(), app.chat())
    title = app.tmux("display", "-p", "-t", "alan", "#{pane_title}").strip()
    check(title != "owned", "an escape code reached the terminal")


@case
def details(app):
    """14. Ctrl+O while live and after, at the bottom and scrolled up."""
    app.start(height=30)
    app.send("mixed")
    app.until_text("reading the container logs")
    app.key("C-o")
    app.until_text("$ sleep 0.5; echo Docker 27")
    app.keep("opened while live")
    app.finish("Port 5432 is used")
    app.keep("opened")
    opened = app.chat()
    check("Docker 27" in opened and "postgres" in opened, opened)
    app.key("C-o")
    app.until(lambda s: "Docker 27" not in s, "the details to close")
    check("✓ Ran 2 tools" in app.chat(), app.chat())

    for _ in range(3):
        app.run("mixed", "Port 5432 is used")
    for _ in range(12):
        app.wheel_up()
    time.sleep(0.6)
    first = app.chat()[0]
    app.keep("scrolled up")
    app.key("C-o")
    time.sleep(0.3)
    app.keep("scrolled up and opened")
    check(app.chat()[0] == first, f"{first!r} moved, now {app.chat()[0]!r}")
    app.key("C-o")
    time.sleep(0.3)
    check(app.chat()[0] == first, f"{first!r} moved, now {app.chat()[0]!r}")


@case
def resume(app):
    """15. A resumed session reads like the live one, with or without titles."""
    app.start()
    app.run("mixed", "Port 5432 is used")
    app.run("intro", "Looks fine.")
    app.run("untitled", "There was no title.")
    live = app.chat()
    app.key("C-c")
    app.until(lambda s: "Session saved" in s, "Alan to quit")
    app.stop()
    app.start("-c")
    app.keep("resumed")
    check(app.chat() == live, f"live: {live}\nresumed: {app.chat()}")
    app.run("single", "One file.")
    check(app.chat() == [*live, "single", "✓ listing files", "One file."], app.chat())


@case
def widths(app):
    """16. Narrow to wide terminals, for the chat and the prompt."""
    for width in [40, 60, 90, 160]:
        app.start(width=width, height=40)
        app.run("mixed", "Postgres.")
        check("✓ Ran 2 tools" in app.chat(), app.chat())
        app.send("ask")
        app.until_text("Permission required")
        app.keep(f"{width} columns")
        screen = app.screen()
        for option in ["once[1]", "session[2]", "always[3]", "Deny[8]", "session[9]", "Stop[0]"]:
            check(option in screen, f"{option} is missing at {width} columns")
        check("touch marker.txt" in screen, f"no command at {width} columns")
        app.stop()

    for width, height in [(60, 16), (80, 12), (80, 11), (80, 10)]:
        app.start(width=width, height=height)
        app.send("longcommand")
        app.until_text("more lines, Ctrl+O shows all")
        app.keep(f"{width}x{height}")
        for option in ["once[1]", "Deny[8]", "session[9]", "Stop[0]"]:
            check(option in app.screen(), f"{option} is missing at {width}x{height}")
        app.stop()


@case
def resize(app):
    """16. Resizing during a run."""
    app.start()
    app.send("three")
    app.until_text("reading the first file")
    for width, height in [(50, 20), (140, 45), (80, 30)]:
        app.resize(width, height)
        check(len(marked(app.screen())) == 1, app.screen())
    app.finish("All read.")
    app.keep("after")
    check(app.chat() == ["three", "✓ Ran 3 tools", "All read."], app.chat())


@case
def many(app):
    """17. Two hundred calls in one turn, typing all the while."""
    app.start()
    app.send("many")
    app.until_text("call 20")
    slowest = 0.0
    for index in range(20):
        word = f"w{index}w"
        started = time.monotonic()
        app.tmux("send-keys", "-t", "alan", "-l", word)
        app.until_text(word, timeout=3)
        slowest = max(slowest, time.monotonic() - started)
    app.finish("Two hundred calls.", timeout=60)
    app.keep("after")
    check("✓ Ran 200 tools" in app.chat(), app.chat())
    check(slowest < 0.3, f"typing took up to {slowest:.2f}s to show")
    started = time.monotonic()
    app.key("C-o")
    app.until_text("call 200")
    took = time.monotonic() - started
    check(took < 0.5, f"opening 200 calls took {took:.2f}s")


@case
def breaks(app):
    """18. The server fails in the middle of a run."""
    app.start()
    app.send("breaks")
    app.until(lambda s: "fell over" in s and re.search(r"\S idle", s), "the error")
    app.keep("after")
    chat = app.chat()
    check(chat[1] == "✓ working so far", chat)
    check("fell over" in " ".join(chat[2:]), chat)


@case
def stopped(app):
    """A refused or cut off answer says so, also after resuming."""
    app.start()
    app.run("refused", "a content filter stopped it.")
    app.run("cutoff", "Ask it to continue.")
    expected = [
        "refused",
        "The model declined to answer, or a content filter stopped it.",
        "cutoff",
        "✓ looking around",
        "Half an ans",
        "The answer was cut off because the model reached a limit. Ask it to continue.",
    ]
    check(app.chat() == expected, app.chat())

    app.key("C-c")
    app.until(lambda s: "Session saved" in s, "Alan to quit")
    app.stop()
    app.start("-c")
    app.keep("resumed")
    check(app.chat() == expected, app.chat())


@case
def headless(app):
    """19. alan -p prints only the answer."""
    done = subprocess.run(
        [app.binary, "-p", "mixed"],
        cwd=app.project,
        env=app.environment(),
        capture_output=True,
        text=True,
        timeout=30,
    )
    app.shots.append(("stdout", done.stdout))
    answer = done.stdout.split("\nSession saved.")[0].strip()
    check(answer == "Port 5432 is used by a local Postgres.", done.stdout + done.stderr)


@case
def requests(app):
    """The model is asked for titles, and gets its own history back unchanged."""
    app.start()
    app.run("three", "All read.")
    sent = app.server.requests
    check(len(sent) == 4, f"{len(sent)} requests")
    for request in sent:
        check(request["tools"] == sent[0]["tools"], "the tool list changed")
        for tool in request["tools"]:
            schema = tool["function"]["parameters"]
            check("call_title" in schema["required"], tool["function"]["name"])
    messages = sent[-1]["messages"]
    titles_sent = [
        '"call_title": "reading the' in call["function"]["arguments"]
        for message in messages
        for call in message.get("tool_calls") or []
    ]
    check(titles_sent == [True] * 3, "history lost the titles")
    for earlier, later in zip(sent, sent[1:]):
        start = later["messages"][: len(earlier["messages"])]
        check(start == earlier["messages"], "history was rewritten")


def band(screen):
    """The lines of the subagents at work, by name."""
    pattern = rf"^\s*[{SPINNER}] (\w+) · (\d+s · .*?)\s*$"
    return dict(re.findall(pattern, screen, re.MULTILINE))


def processes(command):
    """The ids of the processes that run exactly this command."""
    listed = subprocess.run(["ps", "-axo", "pid=,command="], capture_output=True, text=True)
    lines = [line.split(maxsplit=1) for line in listed.stdout.splitlines()]
    return {line[0] for line in lines if line[1:] == [command]}


@case
def team(app):
    """Three subagents work at once, each on its own line, and report."""
    app.start()
    app.send("team")
    app.until(
        lambda s: len(band(s)) == 3 and "waiting for 3 subagents" in s
        and s.count("meeting the others") == 3,
        "three working subagents",
    )
    app.keep("working")
    for name, line in band(app.screen()).items():
        check(f"scripted · meeting the others as {name}" in line, line)
    # Each one waits for the other two, so they only end when they overlap.
    app.finish("The team is done.")
    app.keep("after")
    chat = app.chat()
    check(chat[:2] == ["team", "✓ Ran 3 tools"], chat)
    for name in ["alpha", "beta", "gamma"]:
        check(f"✓ {name} finished" in chat, chat)
    check(not band(app.screen()), "a finished subagent keeps its line")
    check("met them all" not in app.screen(), "a report is shown while closed")

    app.key("C-o")
    app.until_text("alpha met them all.")
    app.keep("opened")
    app.key("C-o")
    app.until(lambda s: "met them all" not in s, "the details to close")

    first = next(r for r in app.server.requests if r["messages"][0]["content"] == "You are alpha.")
    names = [tool["function"]["name"] for tool in first["tools"]]
    check("bash" in names and "spawn_agent" not in names, names)
    check(first["messages"][1]["content"].startswith("alpha"), first["messages"])


@case
def askers(app):
    """Requests of two subagents wait in line, and each gets its own answer."""
    app.start()
    app.send("askers")
    app.until_text("Permission required for first: making the first file")
    app.until_text("Permission required for first (+1 waiting): making the first file")
    app.keep("two requests")
    check("$ touch first.txt" in app.screen(), "the command is missing")
    time.sleep(0.5)
    # A double tap: the second key must not allow a request nobody has read.
    app.tmux("send-keys", "-t", "alan", "1", "1")
    app.until_text("Permission required for second: making the second file")
    app.keep("the second request")
    check("$ touch second.txt" in app.screen(), "the first command is still shown")
    time.sleep(0.5)
    app.key("8")
    app.finish("Both asked.")
    app.keep("after")
    check((app.project / "first.txt").exists(), "an allowed tool did not run")
    check(not (app.project / "second.txt").exists(), "a denied tool ran")


@case
def typing(app):
    """The user can talk to the main agent while a subagent works."""
    app.start()
    app.send("patient")
    app.until_text("waiting for 1 subagent ")
    app.send("howgoes it?")
    app.until_text("Still working on it.")
    app.keep("answered while waiting")
    check("slow" in band(app.screen()), "the subagent did not keep working")
    app.finish("Now it is done.")
    app.keep("after")
    expected = [
        "patient",
        "✓ starting slow",
        "0 of 1 so far.",
        "howgoes it?",
        "Still working on it.",
        "✓ slow finished",
        "Now it is done.",
    ]
    check(app.chat() == expected, app.chat())


@case
def stopping(app):
    """Ctrl+C stops every subagent, also while one asks for permission."""
    command = "sleep 86399.25"
    others = processes(command)
    app.start()
    app.send("stuck")
    app.until_text("Permission required for asker: asking")
    app.until(lambda s: len(band(s)) == 3, "three subagents")
    app.keep("working")
    check(processes(command) - others, "the command of a subagent does not run")
    app.key("C-c")
    app.until(lambda s: re.search(r"\S idle", s) and not band(s), "everything to stop")
    app.keep("stopped")
    check("Permission required" not in app.screen(), "the prompt stays open")
    time.sleep(0.3)
    check(not processes(command) - others, "a command is still running")
    check(not (app.project / "asked.txt").exists(), "a tool ran without an answer")

    sent = len(app.server.requests)
    time.sleep(0.5)
    check(len(app.server.requests) == sent, "a stopped subagent still talks to the model")
    app.run("single", "One file.")
    chat = app.chat()
    for name in ["sleeper1", "sleeper2", "asker"]:
        check(f"✗ {name} was stopped" in chat, chat)


@case
def crash(app):
    """One subagent fails; the other and the main agent carry on."""
    app.start()
    app.run("crash", "One of them failed.")
    chat = app.chat()
    check(any(re.match("✗ broken failed: .*fell over", line) for line in chat), chat)
    check("✓ healthy finished" in chat, chat)


@case
def headlessteam(app):
    """alan -p waits for every subagent and prints only the last answer."""
    done = subprocess.run(
        [app.binary, "-p", "team"],
        cwd=app.project,
        env=app.environment(),
        capture_output=True,
        text=True,
        timeout=30,
    )
    app.shots.append(("stdout", done.stdout))
    answer = done.stdout.split("\nSession saved.")[0].strip()
    check(answer == "The team is done.", done.stdout + done.stderr)


@case
def restart(app):
    """After a restart the chat is the same, and the subagents are gone."""
    app.start()
    app.run("team", "The team is done.")
    live = app.chat()
    app.key("C-c")
    app.until(lambda s: "Session saved" in s, "Alan to quit")
    app.stop()
    saved = list((app.home / ".alan/subagents").rglob("*.jsonl"))
    check(len(saved) == 3, f"{len(saved)} saved subagents")

    app.start("-c")
    app.keep("resumed")
    check(app.chat() == live, f"live: {live}\nresumed: {app.chat()}")
    app.run("remind", "Alpha is gone.")
    app.key("C-o")
    app.until_text('there is no subagent "alpha"')


@case
def smallscreens(app):
    """Subagents, a prompt and the chat share small terminals."""
    for width, height in [(40, 40), (60, 16), (80, 12), (80, 10), (160, 40)]:
        app.start(width=width, height=height)
        app.send("stuck")
        app.until_text("$ touch asked.txt")
        app.until_text("waiting for 3 subagents")
        app.keep(f"{width}x{height}")
        # Below that only the command and the options fit.
        check(height < 12 or "required for asker" in app.screen(), "nobody seems to ask")
        check(height < 16 or len(band(app.screen())) == 3, "a subagent is missing")
        for option in ["once[1]", "Deny[8]", "session[9]", "Stop[0]"]:
            check(option in app.screen(), f"{option} is missing at {width}x{height}")
        time.sleep(0.5)
        app.key("0")
        app.until(lambda s: re.search(r"\S idle", s) and not band(s), "everything to stop")
        app.stop()


@case
def models(app):
    """/subagents lists, adds and removes the models subagents may use."""
    app.start()

    def offered():
        app.run("single", "One file.")
        tools = {t["function"]["name"]: t["function"] for t in app.server.requests[-1]["tools"]}
        model = tools["spawn_agent"]["parameters"]["properties"].get("model")
        app.send("/new")
        app.until_text("Started a new session.")
        return model and model["enum"]

    check(offered() is None, "a model is offered before one was added")
    app.send("/subagents ")
    app.until_text("Subagent models for mock")
    app.keep("listed")
    app.send("/subagents add")
    app.until_text("Add Subagent Model")
    app.keep("adding")
    app.key("Enter")
    app.until_text("Subagents can use scripted from your next prompt on.")
    check(offered() == ["scripted"], "the added model is not offered")
    app.send("/subagents remove")
    app.until_text("Remove Subagent Model")
    app.key("Enter")
    app.until_text("Subagents can no longer use scripted")
    app.keep("removed")
    check(offered() is None, "the removed model is still offered")


def run_case(name, options):
    with tempfile.TemporaryDirectory(prefix="alan-verify-") as home:
        server = ModelServer()
        app = App(options, server, pathlib.Path(home).resolve(), name)
        error = None
        try:
            CASES[name](app)
        except Failed as failure:
            error = str(failure)
            try:
                app.keep("when it failed")
            except Failed:
                pass
        finally:
            app.stop()
            server.close()
    if options.out:
        parts = [f"--- {label} ---\n{screen.rstrip()}\n" for label, screen in app.shots]
        (options.out / f"{name}.txt").write_text("\n".join(parts))
    return error, app


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("cases", nargs="*", metavar="case", help=", ".join(CASES))
    parser.add_argument("--bin", default=str(ROOT / "target/debug/alan"))
    parser.add_argument("--out", type=pathlib.Path, help="write the screens here")
    options = parser.parse_args()
    unknown = set(options.cases) - set(CASES)
    if unknown:
        parser.error(f"unknown case: {', '.join(sorted(unknown))}")
    if options.out:
        options.out.mkdir(parents=True, exist_ok=True)

    failed = 0
    for name in options.cases or CASES:
        started = time.monotonic()
        error, app = run_case(name, options)
        took = time.monotonic() - started
        title = CASES[name].__doc__
        print(f"{'FAIL' if error else 'ok  '} {name:12} {took:5.1f}s  {title}", flush=True)
        if error:
            failed += 1
            print(f"     {error}")
            last_screen = app.shots[-1][1] if app.shots else ""
            for line in filter(str.strip, last_screen.splitlines()):
                print(f"     | {line}")
    print(f"\n{len(options.cases or CASES) - failed} passed, {failed} failed")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
