# Tool activity line

Status: approved. Date: 2026-12-24.

## Why

Every tool call is drawn as a coloured block with its command and up to five
lines of output, so the blocks bury the conversation. The chat should say what
the agent is doing without listing tool calls.

## What you see

```text
⠹ checking if docker is installed     a tool is running
✓ checking if docker is installed     it finished, the agent has not moved on yet
⠙ reading the container logs          the next call replaces the line
✓ Ran 2 tools                         something else came next, or the turn ended
```

Reasoning stays visible and splits the groups. A group of one keeps its sentence.
For tool 1, tool 2, reasoning, tool 3, text:

```text
✓ Ran 2 tools

The port is taken, so I should check what is using it.

✓ checking what is using port 5432

Port 5432 is used by a local Postgres...
```

Ctrl+O opens and closes the steps of every run in the chat:

```text
✓ Ran 2 tools
    checking if docker is installed
      $ docker --version
      Docker version 27.3.1
    reading the container logs
      $ docker logs pg
      port 5432 is already in use
```

The permission prompt shows the title and the command:

```text
Permission required: starting the postgres container
$ docker run -d -p 5432:5432 postgres
Allow once[1]  Allow session[2]  ...
```

## Rules

- A **run** is one or more tool calls with nothing between them. Any other entry
  ends it: reasoning, a response, a user prompt, an info message or an error.
- Reasoning is displayed exactly as it is today. Reasoning or text that is only
  whitespace does not split a run, because there is nothing to read. Several
  models send a bare newline before each tool call.
- A finished run of one tool keeps its sentence. A finished run of two or more
  becomes "Ran X tools".
- A run is live only while the agent is busy and nothing has ended the run.
- The mark is a red ✗ when the last tool failed, was denied or was cancelled. A
  failure in the middle is visible in the opened steps.
- Every call counts towards X, including failed ones.
- With no title, the sentence falls back to the command or path, such as
  `$ docker --version` or `read: src/main.rs`. This covers old sessions and models that skip the field.
- Titles are cut to one line at the display width. Whitespace is collapsed and
  control characters are removed, because the text comes from the model.
- The permission prompt shows up to six wrapped lines of the command and says
  when there are more. Ctrl+O works while the prompt is open, so the full command
  can always be read before approving. A write shows its content and an edit its
  change. Characters a terminal would drop are spelled out, so what is shown is
  what runs. On a very short terminal the heading goes before the options do.

## Approaches considered

| | Approach | Outcome |
|---|---|---|
| A | Every tool definition declares the field, like `kind` on `bash` | Rejected: repeated in every tool, and a new tool can forget it |
| B | The `agent` crate adds the field to every function tool | **Chosen**: one place, and new tools get it without changes |
| C | The agent writes the sentence as normal text before the call | Rejected: text ends a run, and it cannot be told apart from a real answer |

## Design

Each part has one job, and the dependency direction in AGENTS.md is unchanged.

**`agent`: new `tool_title` module.** It is the only code that knows the field,
`call_title`, exists. It has two pure functions:

- one adds the required field to a function tool's schema. Server tools have no
  schema and are left alone. `stream_round` calls it when it builds the tool list.
- one splits a call's arguments into the title and the original arguments. If the
  arguments are not valid JSON or have no title, they come back untouched.

**`agent`: tool loop.** It splits each call once. The executor and the permission
manager receive the call without the title, so tools stay unaware of it and saved
"Allow always" grants keep matching. `ToolCallStarted` gains `title: Option<String>`,
and `authorize` receives the title as a separate argument. The saved history keeps
the call exactly as the model wrote it, so titles survive a resume.

**`alan/core`.** `Entry::ToolCall` gains `title`. The flat entry list stays the
single source of truth; a pure function groups it into runs. The function that
turns arguments into a readable command moves here from the transcript view,
because the permission prompt needs it too. None of this uses ratatui, so another
frontend can reuse it.

**`alan/views`.** The transcript draws runs and holds the open/closed flag. A new
`AlanAction` carries Ctrl+O. The permission prompt draws the title and the command.

## Existing problems this has to fix

The first three were seen in the running app.

1. **The permission prompt shows only the tool name** (`command: bash`). The
   command is visible only in the block this change hides.
2. **Resumed sessions put tool calls before the text that came first.** Live, the
   order is text, then tools. `apply_restored` reverses it, which would put
   "Ran X tools" in the wrong place.
3. **The permission options are cut off below 91 columns.** At 60 columns
   the deny and stop keys are not visible. The options line has to wrap.

A fourth was found while building: a call could stay marked as running when its
run ended in an error, or when a server reused call ids. It would have shown a
spinner that never stops.

## Efficiency

- The spinner uses the repaint timer that already runs while the agent is busy.
  Its glyph is drawn outside the layout cache, so a tick re-wraps nothing.
- A change inside a run re-wraps that run only, not the whole transcript.
- Token cost is one short field per tool in each request, and one short sentence
  per call. The tool list stays constant, so prompt caching still works. A session
  started before the upgrade misses its cache once.

## Not included

- Marking failed tools as failed after a resume. The session file does not record
  failure, so resumed runs show ✓, as they do today.
- Opening one run at a time, or a setting to bring the old blocks back.
- Counting web searches that the provider runs itself. Alan never sees those calls.

## Verification

This is the most important part of the work. The feature is done only when every
layer below passes, and each result is reported with its real output.

**1. Automated tests, written before the code they cover**

- The schema, the split (missing, blank, non-string and multi-line titles,
  invalid JSON) and the grouping rules.
- Executors and permission grants never contain the title; saved history keeps it.
- An existing web tool grant still matches when the title changes.
- A regression test for each existing problem listed above.
- A spinner tick re-wraps nothing, and a change re-wraps only its own run.
- `cargo fmt`, `clippy -D warnings` and the full suite, as in CI. Before this
  work the suite has 567 passing tests.

**2. The real app in a detached tmux session**

A scripted local model server sends exact sequences, so every case is repeatable
and free. `ALAN_HOME` points at a throwaway folder and tmux runs on its own
socket, so real settings, sessions and terminals are never touched. The screen is
captured while tools run and after they finish, with colours, so the marks can be
checked too. This was tried on Alan as it is today, and it works.

| # | Case | Expected |
|---|---|---|
| 1 | One tool, then text | sentence with spinner, then ✓ and the same sentence |
| 2 | Three tools, then text | one line replaced twice, then "Ran 3 tools" |
| 3 | tool, tool, reasoning, tool, text | "Ran 2 tools", reasoning, sentence, text |
| 4 | Reasoning before every tool | one sentence per tool, reasoning between them |
| 5 | Several tools in one model message | same result as separate messages |
| 6 | Text and a tool in one message | text above the tool line |
| 7 | Last tool fails | red ✗ |
| 8 | Middle tool fails, last succeeds | ✓, failure visible in the opened steps |
| 9 | Permission: allow, deny, stop | title and command shown; ✗ when denied or stopped |
| 10 | Long and multi-line commands in the prompt | wrapped, says when there is more, Ctrl+O shows all |
| 11 | Ctrl+C while a tool runs, and between tools | line settles, no spinner left running |
| 12 | A steering message sent during a run | the prompt ends the run, a new one starts |
| 13 | Title missing, blank, very long, multi-line, wide characters, escape codes | clean single line or the command |
| 14 | Ctrl+O open and close, while live and after | details appear and go; scroll position is sensible |
| 15 | Resume a session with titles, and one saved before this change | same order as live; old one falls back to commands |
| 16 | 40, 60, 90 and 160 columns, and a resize during a run | nothing cut off or overlapping |
| 17 | 200 tool calls in one turn | stays responsive |
| 18 | Server error in the middle of a run | line settles, error shown below |
| 19 | `alan -p` | prints only the final answer, as today |
| 20 | Bare newlines between tools, reused call ids | one run, no spinner left behind |
| 21 | Commands with wide emoji, tabs or file content in the prompt | all of it can be read |

The server also records every request, to confirm that the model receives
`call_title` on each function tool and that history is sent back unchanged.

**3. A real model**

A short session with a model the user normally uses, to see how good the sentences
are. This needs their go-ahead, because it uses their account.

The server and the tmux script are kept in `scripts/verify-tui/` so the checks can
be repeated after later changes. They are not part of CI.

## Documentation

CHANGELOG, README and AGENTS.md are updated with the change.
