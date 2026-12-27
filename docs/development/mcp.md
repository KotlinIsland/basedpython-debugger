# the MCP adapter

MCP is how an ai agent plugs into a debugger, and `bpd mcp` is the whole of what
`bpd` says to one — JSON-RPC 2.0, one message per line, on stdin and stdout

it is a **translation and nothing else**, the same as
[the DAP adapter](dap.md): a tool call becomes a `bpd_core::Request`, the answer
is rendered, and no decision about the program is made on the way. `bpd_mcp`
depends on `bpd_core` alone; `crates/bpd/src/mcp.rs` is where `bpd_engine` is
put behind it

why MCP rather than DAP or LSP, and what an agent-shaped interface owes an
agent, is [the interface for ai agents](agent-interface.md). this page is what
was built

## setting it up

`bpd mcp` is a stdio MCP server, so a host configures it the way it configures
any other:

```json
{
  "mcpServers": {
    "bpd": { "command": "bpd", "args": ["mcp"] }
  }
}
```

there are no flags. everything a session needs arrives in the `launch` tool
call, and a flag here would be a second place to configure the same thing

an agent asked about the program a person is debugging in their editor wants
that session rather than one of its own. the same server reaches it on the port
the editor's `bpd dap` listens on — see
[joined to the session an editor is running](#joined-to-the-session-an-editor-is-running)

`tools`, `resources` and `prompts` are declared, and each of the three is
declared because it is implemented. what is *load bearing* is only in the tools
and the errors, because those are the only surfaces an agent is certain to see —
[what a resource may say](#resources-carry-the-model-a-schema-cannot-hold) is
the rule that keeps it that way

## two eras of the protocol, both spoken

the revision bpd implements is **`2026-07-28`**, and it is a different shape
from the ones before it: there is no handshake. every request names its
revision and declares the client's capabilities in `_meta`, under
`io.modelcontextprotocol/protocolVersion` and
`io.modelcontextprotocol/clientCapabilities`, and is accepted or refused on its
own. most clients in use have not moved, so bpd also speaks `2025-06-18`,
`2025-03-26` and `2024-11-05`, the revisions that open with an `initialize` —
each answered in its own, because nothing this server says differs between
them. an `initialize` asking for anything else is answered with `2025-06-18`,
which is the client's cue to decide whether it can go on

a request that names its revision is in 2026-07-28 and is taken entirely on
its own, which is that revision's rule for its own requests. one that names
none is in a handshake revision only once an `initialize` has been answered —
the one thing bpd remembers between requests, and it is the client's own
declaration of which era it speaks. before that, such a request is a 2026-07-28
one missing its `_meta`, and it is refused `-32602` naming the keys rather than
served under a handshake its client never made. `ping` is the exception the
handshake revisions make themselves, the one request they allow before an
`initialize` is answered. `crates/bpd_mcp/src/revision.rs` is the whole of it

| what                            | 2026-07-28                                                                      | the handshake revisions                          |
| ------------------------------- | ------------------------------------------------------------------------------- | ------------------------------------------------ |
| opening                         | none. `server/discover` answers what an `initialize` would, for every revision  | `initialize`, then `notifications/initialized`   |
| what each request carries       | `_meta` with the revision and the capabilities, refused `-32602` by key without | nothing, once `initialize` is answered           |
| a revision bpd does not speak   | `-32022`, with `data.supported` and `data.requested`                            | answered with `2025-06-18`                       |
| every result                    | `resultType: "complete"`, and the server's identity in `_meta`                  | as it was                                        |
| lists, pages, `server/discover` | `ttlMs` and `cacheScope`                                                        | as it was                                        |
| a uri nothing is served at      | `-32602`, which the revision moved it to                                        | MCP's own `-32002`                               |
| `ping`                          | gone, refused `-32601` naming the revision it is in                             | answered                                         |
| the skills extension            | declared, with `skills/list` and `skills/get`                                   | absent — those capabilities have no field for it |

`server/discover` is the probe a client of both eras sends first on stdio, so
its answer is what tells such a client this server is modern, and
`supportedVersions` holds only `2026-07-28` — as does a `-32022`'s
`data.supported`. a client holding either answer picks from that list and must
not fall back to an `initialize`, so a handshake revision listed there would be
one it is told it may speak and cannot reach. those revisions are reached the
way they always were, by a client that opens with `initialize`

`clientInfo` and `logLevel` are checked for shape and then not acted on, and
that is the revision's own rule rather than an argument ignored: a client's
identity is self reported and must not change what a server does, and this
server emits no log messages at any level. a `clientInfo` that is not an
`Implementation` — a string `name` and a string `version` — refuses the request
naming the key, rather than being dropped: the field is optional, so a client
that sends none is served the same as any, and one that sends a malformed one
has broken its own request's schema and is told so where dropping it would let
it go on not knowing. no well-formed identity is answered differently from
another, so the refusal is about shape and not about who asks. the
capabilities are checked and not consulted for a kind of the same reason as the
rest — this server makes no request of a client, so it relies on no capability
of one

every list and every page is compiled into the binary, the same for everyone,
so each is `cacheScope: "public"` with an hour of `ttlMs`: it cannot change
while the process lives, and an hour bounds how long a client keeps it after a
rebuilt bpd offers something else. a tool call and a filled in prompt are not
among the results the revision makes cacheable, and carry neither. bpd never
pages a list, so a `cursor` is one it did not mint and is refused rather than
answered with the first page again

a JSON-RPC **batch** is refused with the reason, in either era — MCP removed
batching in `2025-06-18`

## every control tool returns the stop it produced

this is the whole difference from DAP, and it is one thing: in DAP the answer
arrives as an **event**. `next` returns an acknowledgement, and where it stopped
arrives later on a stream the client has to correlate — so every step is a state
machine

here `continue_`, `step_over`, `step_in`, `step_out`, `wait` and `pause` each
block until the program stops again and **return that stop**: why it stopped,
which thread, and the top of its stack. one call, one answer. the server writes
nothing that is not the answer to something the client asked, which
`crates/bpd_mcp/tests/coverage.rs` asserts message by message

stepping five times therefore costs five tool calls and nothing else, and
`crates/bpd/tests/mcp.rs` counts them against a real interpreter

## deadlines, and what a timeout may say

every control tool **requires** a `deadline_ms`. there is no default, because a
default would be bpd deciding how long an agent waits, and a control tool
without one is a call that never returns on a program that never stops

when the deadline passes the answer is `outcome: "timed_out"`, with how long was
really waited. it is not a stop, and it carries no location at all — no thread,
no frames, no reason

### a timeout carries no sample, and the census is where one is

the [agent interface](agent-interface.md) design says a timeout may carry a
**sample**: a stack read off a running thread, labelled as already stale. a
timeout does not, because a stack is read off frames and frames belong to a
thread that has to be standing still — so `stack`, `variables`, `evaluate` and
everything else about a frame are refused until a thread is held

what **is** answered while the program runs is what is about the process rather
than about one thread of it: `threads`, `set_breakpoints`,
`set_exception_breakpoints`, `debug_children`, `record`, `trail`,
`recompositions`, `watch_recompositions` and `replace_code`. the agent answers
them on a thread of its own and the program goes on running — see
[threads](threads.md). so where each thread is, labelled as the sample it is, is
one `threads` call away from a timeout, and that is the sample the design asked
for, in the one place it can be honest

what a timeout says itself is what is true — the program is still running, and
here is what to do about it:

- **`wait`** carries on waiting and touches nothing. it is the only tool that
    perturbs the program in no way at all
- **`pause`** arms a line event for the whole program and holds the first thread
    that reaches one. that is a real stop, and everything is askable again

a sampled stack presented as a stopped one is the debugger reporting a state the
program was not in. a timeout that says nothing about a location is the honest
shape of what bpd can see from here

## the tools

| tool                               | what it is                                                               |
| ---------------------------------- | ------------------------------------------------------------------------ |
| `launch`                           | start a program and hold it before its first statement                   |
| `attach`                           | debug a program that is already running, through PEP 768 — running       |
| `detach`                           | give a program bpd attached to back, running                             |
| `set_breakpoints`                  | replace the whole breakpoint set                                         |
| `set_exception_breakpoints`        | stop where an exception is raised, or leaves the program                 |
| `set_catchpoints`                  | stop when the program does something — see [catchpoints](catchpoints.md) |
| `data_breakpoint_info`             | name the place a write to a variable would be stored                     |
| `set_data_breakpoints`             | replace the whole data breakpoint set                                    |
| `continue_`                        | let every held thread go, and return the next stop                       |
| `step_over`, `step_in`, `step_out` | step one thread, and return where it landed                              |
| `wait`                             | wait without touching the program                                        |
| `pause`                            | hold the next thread that reaches a line                                 |
| `resume`                           | let held threads go without waiting                                      |
| `stack`                            | one held thread's frame chain                                            |
| `variables`                        | one scope of one frame                                                   |
| `evaluate`                         | a python expression, in a frame                                          |
| `set_variable`                     | write a name of a frame's scope                                          |
| `set_next_statement`               | move the held frame to another line of the code it is running            |
| `restart_frame`                    | re-enter the held frame from the top                                     |
| `replace_code`                     | make the running process run the code a file holds on disk               |
| `recompositions`                   | why the ui recomposed — the basedpython-ui runtime's own trace ring      |
| `watch_recompositions`             | forward every trace record the ui runtime writes, on the next answer     |
| `just_my_code`                     | stop and step only in the program's own code, naming what is library     |
| `threads`                          | what every thread is doing, as a sample                                  |
| `stop_the_world`                   | hold every thread that can be held                                       |
| `state`                            | describe a whole stop in one call, and keep the answer                   |
| `diff`                             | what changed between two of those answers                                |
| `run_script`                       | run a whole investigation, and return what happened at every step        |
| `terminate`                        | end the debuggee, or with `graceful` ask it to                           |

### the schema of a script is its documentation

`run_script` is the one tool whose input is a **tree**, and it is why the steps
are data rather than text. an MCP tool takes JSON Schema input already, so the
step definition goes across as a `$ref` to itself and the agent needs no parser,
no grammar and no syntax errors — and what it reads before writing one is the
schema. the step vocabulary, the transcript and the budget are
[the debug script](scripts.md)

### `state` and `diff` are the same capability at two scopes

`stack`, `variables` and `evaluate` are still here and still answer one question
each — an editor's shape, and sometimes the right one. `state` asks all of them
at once and keeps the answer under an id; `diff` says what changed between two of
those ids, rather than handing back both. what an id claims, what a diff refuses
to claim, and why source is only ever shown when it can be proved is
[the state query](queries.md)

### the one handle is the session's

DAP hands a client an opaque `variablesReference` that looks the same before and
after a resume, so a stale one gets answered. there is nothing like it here: a
tool names a **stop number** and a **frame depth**, both of which are in the
answer that produced them, and `bpd_core::FrameId` carries the stop it belongs
to — so a frame from a stop that has ended is refused by name rather than
resolved against whatever is at that depth now

the one handle is the **session's**, and it is the thing those numbers are
unique within — see
[every tool about a program names its session](#every-tool-about-a-program-names-its-session)

a snapshot id is the one thing here that outlives a stop, and it is not a handle
either: it names a reading that has already been taken rather than a promise to
take one, so nothing the program does can change what it resolves to — see
[a snapshot is a value](queries.md#a-snapshot-is-a-value-and-does-not-go-stale)

a tool that is about one held thread may leave `stop` out when exactly one is
held. when several are, it is refused and the refusal lists them. that rule is
`bpd_core::only_stop`, in the core, because every front end has to apply it and
two of them applying their own would make the same call mean two things

### every tool about a program names its session

every tool but `launch`, `attach` and `sessions` **requires** `session`: the
handle the `launch` or `attach` answer carried, and that every stop carries
too. it looks like `3f9a0c12-1` — the engine's `bpd_core::SessionId`, after this
process's own random **instance** — and it is passed back exactly as it was
given

it is required, not defaulted to the only session open, for two reasons that
are one reason:

- **2026-07-28 keeps no state a request does not name.** state that lasts
    across calls is carried by a handle the server minted and the client passes
    as an ordinary argument, and a stdio process is explicitly not a session. a
    call answered from "whatever this server holds" is the continuity the
    revision removed
- **a stop number is unique in one session and no further.** a debugged fork
    is a second session that counts its stops from one, and so is the next
    program launched after a `terminate`. a call naming only `stop: 1` after a
    relaunch would have been answered about the new program's stop 1 — the
    stale `variablesReference` again, one level up. `(session, stop)` is the
    identity, and the call now says both

and the instance is there because a client keeps handles across more than one
process. 2026-07-28 has a client restart a stdio server that died and retry what
was in flight, and the restarted server mints a first session again; an editor
fronting several debuggers holds a first session from each. so a handle is
refused when another process minted it, by name. one whose program has ended is
still answered, with how it ended — `sessions` lists it as exited, and `stack`
says what it exited with — for as long as the server holds the session; once
`terminate` or `detach` lets it go, the handle is refused as an id nothing
holds. neither refusal resolves it to whatever has that number now. `SessionId::handle` and `SessionId::from_handle` are the whole
rule, in the core, because the DAP adapter is the other front end that spells
one: its `startDebugging` configuration carries the handle as `bpdSession`, and
its `attach` takes it back in that form and no other

what the server does with the handle is address the request, and it is the
whole of the address. a stop number counts within one session, so the stop a
call is about is looked for among **the named session's own** stops — never
resolved across every session first. a number the named session does not hold
is refused as `session … holds no stop N`, with the stops it does hold, even when
another session holds a stop with that number: that one is another program's,
and the refusal says whose. the handshake revisions take the same argument,
because the reason for it is the stop numbers and not the revision. see
[sessions](sessions.md)

### a breakpoint id is its position in the set

`set_breakpoints` replaces **every** breakpoint, so an id can be the position in
the list the client sent, counting from one. there is no table behind it

that is the one place this adapter is simpler than DAP rather than the same.
DAP replaces one *file's* breakpoints at a time, so `bpd_dap` has to keep what
each file last asked for and send the union — bookkeeping that exists only
because of DAP's shape. `Request::SetBreakpoints` is already the whole set, so
nothing here reassembles anything, and there is nothing to move into the core

### a data breakpoint names a place, and its id is its position too

`data_breakpoint_info` answers a **place** — one `str` key of one dict, fixed
when it is asked — named by `expression`, or by `scope`, `name` and the `path`
of steps a `variables` answer was opened down. what cpython's dict watchers
cannot see is answered `watchable: false`, with the reason, rather than watched
hollowly. `set_data_breakpoints` takes places by their id and replaces the whole
set, so its ids are positions the way `set_breakpoints`' are, and apart from
them. the stop is the answer of the call that ran the program, as every stop is,
and a place whose dict is freed rides the next answer as
`rebound_data_breakpoints`. what is watchable, what is refused, and why the stop
is made after the write are [data breakpoints](data-breakpoints.md)

### a breakpoint can be on an attribute's uses

`access` on a breakpoint of `set_breakpoints` — `read`, `write` or `read_write` —
makes it stop where the attribute its line declares is used rather than on the
line. what it bound to comes back as `watching_attribute`, with no `bound` beside
it, and the stop's reason is `attribute_access`. what a line declares and which
uses count are [attribute breakpoints](attribute-breakpoints.md)

### a hit condition goes across typed

`bpd_core::HitCondition` says which of a breakpoint's qualifying hits to act on,
and it is deliberately not DAP's `hitCondition` **string** — whose meaning is a
per-client convention that different debuggers read differently. an MCP tool
takes JSON Schema input, so it goes across as itself:

```json
{ "file": "app.py", "line": 40, "hits": { "hits": "every", "count": 3 } }
```

this is the one capability of the core that DAP has no route to at all, and one
of the two entries in the parity test's list of justified exceptions. the other
is the one that goes the other way — a terminal for the debuggee, which
[an agent has none of](#the-programs-own-output-comes-back-on-the-answer)

### no argument is accepted that is not named

every schema sets `additionalProperties: false`, and every struct the server
parses into sets `deny_unknown_fields` to match. a misspelled `deadlineMs` is
refused by name rather than taking a default that does not exist, and a
misspelled `dept` inside `detail` is refused rather than leaving the answer cut
in the same place with the same advice

**and no argument is parsed that the schema does not name**, which is the other
half and the half that had drifted: `launch` read a `frames` its schema never
declared, so the number of frames the entry stop comes back with was a setting
no agent could find and a strict client would have had rejected. a schema and a
struct are two descriptions of one thing and nothing makes them agree, so
`every_tools_schema_names_exactly_the_arguments_it_parses` compares them for
every tool — with the field list **asked of serde** rather than written down,
the way `crates/bpd_dap/tests/intellij.rs` does it for the intellij plugin

### an answer is json, and it says what it left out

each tool result is one text block holding pretty-printed json. the machine
readable part is the core type's own serde, so nothing is dropped on the way;
the sentences beside it are the core type's own wording, so there is one
phrasing rather than one per front end

a value is carried as `{"kind": ..., "content": {...}}`, and an `int` is carried
as **text** inside it, because a python `int` has no width and a json number
that silently became a float would be a different value

every bound that bit is named where it bit — `left_out` on a scope read,
`frames_omitted` on a bounded stack walk — each saying how much there was and
which field to raise

### the program's own output comes back on the answer

the server's stdout **is** the protocol, so the debuggee's cannot be. the
program is launched with pipes and what it wrote is carried on the next tool
answer, under `output`, tagged with the stream each line came from

pipes and not a pseudo-terminal, deliberately. what reads the program's output
here is an agent rather than a terminal, so `python program.py | agent` is the
bare run this is the same as — and a program told `isatty()` is `True` would
write colour escapes and progress redraws into text an agent then has to read
around. the reasoning, and what it costs in buffering, is in
[launching a debuggee](launching.md#the-debuggees-own-standard-streams)

the debuggee's **stdin** is `/dev/null`, and that is the other half of the same
decision. this server speaks on stdio and has no second transport, so its stdin
*is* the protocol — a debuggee reading it took the agent's next message out of
the stream, which corrupted the session rather than merely hanging the program.
so a program that calls `input()` gets `EOFError` at the line that asked for it,
and an agent that needs a program to consume input gives it a file, an argument
or the environment. there is no tool that writes to a debuggee's stdin, and
there is not going to be one

**this is where the two front ends differ, and it is written down rather than
left to be noticed.** DAP's answer for a program that needs a terminal is the
`runInTerminal` reverse request, and the adapter implements it: the client is
handed the command line and starts the program in a terminal **it owns**, so the
program has a real one. that works because the client already has a terminal.
here there is none on either side — an agent reads the program's output out of a
tool's answer, has no keystrokes to deliver and nothing that would render an
escape sequence — so the equivalent would be this server opening a
pseudo-terminal and calling it the agent's, which is `isatty()` answering `True`
about a thing that is not a terminal. that is the one thing this debugger will
not do

so it is a **named exception** to the parity rule rather than a gap: the entry is
in `crates/bpd/tests/parity.rs`'s `JUSTIFIED` list against MCP, the reason is in
`bpd_mcp::reach_of_facet`, and the rule the two of them satisfy is
[the parity rule](dap.md#the-parity-rule-both-sided) — supported wherever the
protocol can carry it, with a written reason where it cannot

it is bounded: the most recent 64 KiB, because what a program printed just
before it stopped is what the stop is about, and whatever fell off the front is
counted and reported. logpoint records are bounded the same way — the first 200,
with the number that were dropped — because there is no bound on how many a
logpoint on a hot line produces

a python **child** the program started rides on the same answer, under
`spawned`, and is bounded at fifty for the same reason a logpoint is. it is its
own key rather than part of `logged`, because an agent that found it there would
reasonably read it as a logpoint having fired

every entry carries `taking_up`: whether `bpd` was asked to take that child up as
a session of its own. an agent that read it wrongly either sets breakpoints in a
child nothing will ever stop, or declines to set them in one that is **held**
waiting for exactly that. it is a claim about an **attempt** — the report is made
in the parent at the instant the child is asked for — and `attached.sessions` is
what says a child really arrived. see
[child processes](subprocesses.md#what-a-report-claims-about-a-child-being-debugged)

it **replaced a `debugged` key**, which was a constant `false`. that was true
only while nothing could debug a child, and `debug_children` made it a wrong
answer rather than a stale one. the key is gone rather than reused: an agent
written against `debugged` would read a `true` there as "this child is already
being debugged", which is the thing no report at that moment can know

## what a failure looks like

two shapes, and they are different on purpose:

- a **tool** that could not do what was asked is a successful call whose content
    is the reason, with `isError: true`. that is what an agent reads, and a
    refusal here names a cause and an action in the same words `bpd` uses
    everywhere
- a **protocol** failure — a method that does not exist, a `tools/call` with no
    `name`, a tool nobody offers, a resource uri nobody serves — is a JSON-RPC
    error. a client is entitled to hide one of those from the model, which is
    exactly why nothing about the program goes down that channel

**arguments that are not the shape the schema says are the first of those, not
the second.** they read like a protocol failure and they are not one: a
misspelled `deadline_ms` is the *model's* mistake and the model is the one that
has to correct it, so it comes back as a tool failure the model is certain to
see. the refusal names the tool as well as the argument, since an agent that
made several calls in a turn is otherwise told which argument was wrong without
being told which call it belonged to

an expression that raises is **neither**. it is a result carrying the exception,
because the interpreter is the authority on what an expression is

### two errors that used to be one

nothing held has two causes and they need opposite things done about them, so
they are two refusals rather than one:

- the program is **running**, and has to be held before anything about a frame
    can be asked. the refusal says so, names the two ways — run it to a
    breakpoint, or pause it — and says what is answered without either
- the program has **exited**, and there is nothing left to hold. the refusal
    names the exit code

`bpd_core::only_stop` cannot tell them apart from the held stops alone, so it
takes the exit as an argument and every caller supplies it — the engine from the
child process, this adapter through `Session::ended`. a client told only
"nothing is held" about a program that has ended goes on pausing a process that
is not there

## resources carry the model a schema cannot hold

only tools are model-controlled. a resource is read at the **host application's**
discretion, so the rule for one is a rule about what may go in it: **nothing
here may be the only place something is said.** an agent that never receives a
resource still has to be able to use `bpd` correctly from the tool schemas and
the errors, and if the answer to "the agent got this wrong" is a paragraph in a
resource, the tool or the error was the thing that needed fixing

what is left after that is real, and it is the part neither can carry: not what
a call takes, but what its answer **claims**, and where the claim stops

| uri                  | what it is                                                                                                                                                                                                                               |
| -------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `bpd://model/stops`  | a stop holds one thread and not the program; the frame chain is a snapshot and every value through it is a sample; a timeout carries no location at all and why; what a stop number, a frame depth and a snapshot id each stay valid for |
| `bpd://model/values` | why the four scopes are never merged; why an `int` arrives as text; what every bound that bit is called where it bit; why source is proved in the debuggee rather than read from disk; what a diff refuses to call unchanged             |

two, and no more, because a third would be padding. a uri nobody serves is a
JSON-RPC error rather than a page saying so — `-32602` in 2026-07-28, which moved
it there, and MCP's own `-32002` in the revisions before — because a page of
prose in place of the page that was asked for is a thing an agent could read as
true. the skill is a resource too, at `skill://bpd/SKILL.md`, in every revision

## prompts are canonical investigations

a prompt is invoked by the **user**, usually as a slash command. so the bar for
one is narrower than "a thing you can do with `bpd`": it has to be an
investigation a competent agent would otherwise get **wrong** or do the long
way. a prompt that restates a tool name is a slash command that costs a
keystroke and teaches nothing

| prompt             | what it would otherwise cost                                                                                                      |
| ------------------ | --------------------------------------------------------------------------------------------------------------------------------- |
| `nth_call`         | a counter written into the program, or n resumes counted by hand, rather than a typed hit condition the debuggee evaluates itself |
| `step_until`       | a step and an evaluate per line of the program, rather than one submitted script whose transcript is the answer                   |
| `what_changed`     | both states shipped to the agent and compared in its head, which spends the context twice and calls a truncated value unchanged   |
| `why_wont_it_stop` | resuming again with a larger deadline, having read a timeout as a location                                                        |

each carries the whole investigation with its arguments substituted. a required
argument that was not given is refused naming it, because an investigation with
a hole in it is a workflow that says to set a breakpoint and does not say where

## the skill, on disk and over MCP

`skills/bpd/SKILL.md` is in the repository, and it reaches a client two ways

**over MCP's skills extension**, `io.modelcontextprotocol/skills`, for a host
that speaks it. the extension is defined on 2026-07-28 — the only capabilities
with an `extensions` field — so it is declared in `server/discover` and not in
an `initialize`, with `resources` beside it as the extension requires and
without `directoryRead`, because the skill is one file and its manifest already
lists every file it has:

- `skills/list` answers the one skill, and `skills/get` answers it by the uri of
    its SKILL.md. a uri that is not one is `-32602`, the same as a
    `resources/read` of nothing
- the skill is at `skill://bpd/SKILL.md`. the path's last segment is the
    frontmatter's `name`, so the uri is **built from** the name rather than
    written beside it
- its manifest lists the file with its `sha256:` digest and its size in bytes,
    and the frontmatter field by field — which a host compares with the file it
    reads and refuses the skill on any difference
- the file itself is read with `resources/read`, which does not activate it

the bytes served are the bytes on disk: `crates/bpd_mcp/src/skills.rs` compiles
the file in, so there is no second copy that could come to say something else.
the frontmatter is read in the one shape of YAML whose value is the text as
written — `key: value` on a line, a plain scalar with nothing YAML would read as
syntax — and anything else is refused by line, rather than read approximately
into a manifest a host would reject

**off disk**, for a client that reads skills from a directory, which is most of
them: client support for the extension is still close to none. it is at the top
level rather than under `.claude/`, because `.claude/` is not committed. a client
that reads skills from a project directory wants it copied or symlinked into
place — for claude code that is `.claude/skills/bpd/` in a project, or
`~/.claude/skills/bpd/` for every project

either way it is **not load bearing**, for the reason a resource is not. what it
carries that the tools do not: when a debugger is the right tool at all, how the
server is configured, the order of a session, and the handful of things an agent
gets wrong. `crates/bpd/tests/skill.rs` checks it against the tool table, the
resource uris and the prompt names, and that the copy served is the file on disk

## nothing a resource, a prompt or the skill names has gone away

prose loses to renames. a page that names `run_to` after `run_to` stopped being
a tool reads exactly as well as one that is true, and an agent will act on it —
which is worse than having no page

so every tool a resource, a prompt or the served skill names is **declared
beside it**, and `crates/bpd_mcp/tests/teaching.rs` checks the declaration in
both directions: a
declared name has to be a tool this server offers, and a tool named in the text
has to be declared. every argument a prompt declares has to really reach its
text, and filling one in with everything given has to leave no placeholder
behind — a parameter accepted and ignored is the placeholder ban applied to a
workflow. the served skill's manifest is checked against its own bytes as well:
the frontmatter read again from the text, the size, the form of the digest, and
the uri's last segment against the name

what none of that catches is a name that never existed anywhere, which is a typo
rather than a drift. the same limit is written beside the parity test's hand kept
list, for the same reason

## the parity rule, now both sided

no capability exists in one adapter and not the other, and the test of it is
`crates/bpd/tests/parity.rs` — the item the `Request`/`Response` refactor
existed to make writable

it bites in two places:

- **at compile time.** `bpd_dap::reach_of` and `bpd_mcp::reach_of` match
    `bpd_core::Request` with no catch-all arm, so a capability added to the core
    does not compile in either adapter until someone says how that front end gets
    at it
- **at test time.** `bpd_core::parity` also enumerates the capabilities carried
    *inside* a request — a `Facet` — because a front end can implement every
    variant and still not offer a hit condition. the test compares what the two
    adapters claim, requires that everything is reachable from at least one of
    them, and requires that any "cannot" is in a hand written list with the reason
    beside it

the list has two entries, one against each front end. **DAP and the hit
condition**, because DAP carries one as a string with no agreed meaning; and
**MCP and a terminal for the debuggee**, because `runInTerminal` asks a client
that owns a terminal to make one and an agent owns none. adding a third means
editing the test, which is the point — a gap that appears quietly is how two
front ends drift apart

the second one is also what the rule is *for*, read the right way round: it is
not "MCP is missing something", it is "the capability is supported wherever the
protocol can carry it, and here is why one cannot". a facet is what caught it at
all — a terminal is not a request, so a rule that only enumerated variants would
never have asked the question

### and about what the debugger says

a `Request` and a `Facet` are what an agent **asks for**. what the debugger
**says** is the other half of the same rule, and it was held by
`bpd_core::Reporting` — a trait whose methods have no default bodies, which
forces an implementation to exist and is satisfied by an **empty one**. nothing
failed if this server took a report and dropped it

`bpd_mcp::carriage_of` is the table for it, matching `bpd_core::Told` with no
catch-all arm. every entry is `Carried::Pulled`, and that is the whole
asymmetry between the two front ends: this server writes nothing that is not an
answer, so a fact that arrives while the program is running is **kept and handed
over on the next answer**:

| what the debugger says                             | where an agent finds it                                                                                       |
| -------------------------------------------------- | ------------------------------------------------------------------------------------------------------------- |
| a logpoint's record                                | the `logged` key of the next answer                                                                           |
| a pause armed while the program ran                | `pause_armed_while_running` under `logged`                                                                    |
| a child the program started                        | `spawned.started`                                                                                             |
| a way of starting a child this interpreter hides   | `spawned.cannot_see`, beside the children rather than instead of them                                         |
| a debugged fork joining                            | `attached.sessions`, and the `sessions` tool afterwards                                                       |
| a catch a catchpoint named and bpd did not stop at | `missed.catches`, with `silence_is_not_evidence`; at most fifty, and `dropped` counts the rest                |
| a trace record the ui runtime wrote while watched  | `recompositions.records`, at most two hundred; `dropped` counts the rest and what the program's queue dropped |
| a thread stopping                                  | `outcome: stopped`, with the frames                                                                           |
| the program exiting                                | `outcome: exited`, with `exit_code` and `output_complete`                                                     |
| the program ending with threads still held         | `outcome: finishing`, with `held`                                                                             |
| the program being over with no exit bpd can read   | `outcome: ended`, deliberately with no `exit_code` field at all                                               |
| a deadline passing with the program still running  | `outcome: timed_out`, with `waited_ms`                                                                        |

`output_complete` is on **every** exit rather than only the one where something
is wrong, and that is the point of it: a field that appeared only on failure
could not be told from a server that does not report it, so an agent reading its
absence would be guessing. `false` means the program is gone and something that
outlived it — a child it started — still holds the stream it was writing to, and
a `note` says so; output after that answer was written by the child, not by the
program that ended. what
[launching a debuggee](launching.md#a-program-is-not-reported-over-until-what-it-wrote-has-been-carried)
describes is where the wait itself lives

**a pull is a legitimate route and it is the one that has to be watched.** a
server that kept a fact and never handed it over looks exactly like one that
carries it properly, right up until somebody reads what an answer really held.
so the fake session in `crates/bpd_mcp/tests/coverage.rs` says one of
everything, the conversation is run to each of the two ways a program can end,
and the test reads the answers for what would prove each one arrived. a server
that emptied one of those methods passes every other test in the file and fails
that one

DAP's side of this table is the mirror image — everything is pushed as an event
— and the one thing it has nowhere to put is the deadline that passes, because
it answered the `continue` long before. that is this direction's single
justified exception, in a hand written list of its own kept beside the one for
capabilities

## more than one session

MCP has no push. every tool returns the answer to what was asked and the server
writes nothing else — so a second session, which appears while the program is
**running**, has to be learnable rather than announced

- **`sessions`** lists them: the id, whether bpd started that process, what each
    is holding, and how it ended. one bpd did not start — a debugged fork — has
    no exit code to read and cannot be terminated, and both are refused by name
    rather than invented
- every tool that is about a program requires its **`session`** handle — see
    [every tool about a program names its session](#every-tool-about-a-program-names-its-session).
    one nothing open holds is refused with the list — `bpd_core::only_session`,
    which is `only_stop`'s rule one level up
- a tool that is about a **stop** has it looked for among the named session's
    own stops. one that session does not hold is **refused** naming the session
    and what it holds, and the session whose stop has that number when another
    has one, rather than answered about another program's stop

so an agent is never left to infer a session from a stop number. every rendered
stop carries `session`, which matters the moment there are two: both agents
count their stops from one

a session that joins while a call is in flight is reported on that call's answer,
under `attached`, with the sentence that says what to do about it. that is not
the same key as `spawned`: `spawned` says a child exists and is running,
`attached` says one is **held** and nothing else will move it

what produces one is `debug_children` — off by default, and see
[child processes](subprocesses.md)

## joined to the session an editor is running

`bpd dap --listen` serves MCP on the same port as DAP, to the same session. an
IDE that forwards bpd's tools through its own MCP server gives an agent the
program the person is looking at, and forwards rather than translates: the
tools, schemas, answers and skill are this server's

### how a connection is made

a connection opens with a header block — the token
[the DAP client presents](dap.md#why-a-socket-needs-a-token-and-stdin-does-not),
and the protocol — and carries no body, so it has no `Content-Length`:

```http
X-Bpd-Token: 5b1c…
X-Bpd-Protocol: mcp
```

lines end in `\r\n`, and a blank one ends the block. after it both ways are what
`bpd mcp` speaks on its pipes: one JSON-RPC message per line, in either
[era](#two-eras-of-the-protocol-both-spoken). a `2026-07-28` client needs no
handshake, so its first line can be the `tools/call`

nothing is remembered on a connection. one per call and one kept open are the
same to bpd, calls on one connection are answered in order, and a call on another
does not wait for them — which is how one waits for the program while another
reads it. what the program printed between two calls rides the next answer, whichever
connection that is on

**hanging up abandons the call.** a client that closes its end, or only its
writing half, is one that has stopped waiting: a `wait` in flight is answered as
abandoned, and nothing about the program changes. a thread the call had let go
stays let go, and the stop it comes to is there for the next `wait`

two calls run the program's own code for as long as it takes, and the engine is let
go of while either waits for it. measured with one agent's expression running and
with two: a `stackTrace` of another thread took 1 ms, as it does with none. waiting
with the engine held, 50 ms at a time, had made that 261 ms and 568 ms

- **`run_script`** keeps the engine only while it has a step to make, and for at
    most 50 ms at a time, which is what one thing the IDE asks can wait. when its
    caller hangs up it goes no further: the step it was in is the last, and
    the breakpoint a `run_to` had armed is taken off. one runs at a time against a
    session, and a second is refused, since each would read the other's stops as
    its own
- **`evaluate`** runs its expression on the held thread, and **python code cannot
    be stopped from outside**. hanging up abandons the answer and not the
    expression. until it ends, whatever else is about that stop — the IDE's own
    `variables` and `stackTrace` included — is refused saying the thread is still
    answering, and [the IDE is told](dap.md#when-the-session-has-another-front-end)
    when it can ask again. a resume is taken at once and happens when it ends. everything
    about the rest of the program is answered as usual

**the editor's end comes first.** a `terminate` or a `disconnect` reaches a program
that is part way through either, and a program with a handler for `SIGTERM` ends
through it. an expression that never lets a signal be handled — a long call into C
that does not check for one — is ended by the kill at the end of
[the grace](dap.md#ending-the-program), as the same code would be outside bpd

when the editor goes and the program runs on, every call here is answered as over
rather than left to its deadline

### what an IDE lists before there is a session

```sh
bpd mcp describe-joined
```

one json object on stdout, with no program started and no interpreter looked for:

| key                 | what it is                                                                           |
| ------------------- | ------------------------------------------------------------------------------------ |
| `tools`             | what `tools/list` answers on a joined connection, every `$ref` inside its own schema |
| `withheld`          | `name` and `reason` of each tool a joined connection refuses                         |
| `skills`            | each skill as `skills/list` lists it, and its `text`                                 |
| `instructions`      | what an agent is told first                                                          |
| `supportedVersions` | the revisions a request may name                                                     |
| `serverInfo`        | which bpd this is                                                                    |

### two front ends that do not disagree

the person and the agent act on one program, and each is shown what the other did

- **a stop is the editor's first.** a control tool returns one once the DAP
    client has been told of it, so a person sees where the program is before an
    agent moves it on, and a breakpoint whose policy is `all` has already held
    the rest
- **a step or a `continue_` from here is in the editor.** its thread is reported
    running, with DAP's `continued`, and then stopped. a frame moved or restarted,
    a world held, and a variable written are each said there too —
    [what the adapter sends](dap.md#when-the-session-has-another-front-end)
- **a stop the person makes is `wait`'s.** at once when it is held already and
    no answer has returned it, whether it was a breakpoint, a step or a pause
- **a stop somebody ends is still said.** the person can let a thread go between a
    control tool finding its stop and reading its stack. the answer is the stop
    all the same, with `frames_unread` in the place of `frames` saying why there
    are none — or `world_unread` in the place of `world`, when the rest of the
    program was to be held for it
- **a report reaches both.** a logpoint's record, a child started, an event a
    catchpoint missed and what the program printed are the editor's and the next
    answer's, whichever of the two read them
- **a breakpoint that rebinds is the editor's to be told of**, since it holds the
    set: one that a `replace_code` or a `run_script` from here rebound is said
    there as well as in that tool's own answer. a control tool's answer carries
    no `rebound`

the DAP adapter is the only one that waits on the program, and a tool here
watches what it finds. so when the deadline of one passes and the adapter does
not look again within two seconds — an expression the person is evaluating holds
it up — the answer is a failure saying bpd cannot tell, never `timed_out`, which is
a claim that the program is running

### what is refused here, and why

| tool                                                                                      | why                                                                                                               |
| ----------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------- |
| `launch`, `attach`                                                                        | the program is the editor's, and a joined connection starts none                                                  |
| `terminate`, `detach`                                                                     | the session ends when the client that opened it ends it, with the grace it gives the program                      |
| `set_breakpoints`, `set_exception_breakpoints`, `set_catchpoints`, `set_data_breakpoints` | each replaces a whole set, and the editor keeps its own copy: it would go on showing the old one, and put it back |
| `just_my_code`, `debug_children`, `watch_recompositions`                                  | part of the configuration the editor launched with                                                                |

each is refused as a tool failure carrying that reason, since the model that
called it read its name somewhere and has to be told what to do instead. an agent
that wants a breakpoint sets it through the editor, whose set is the one that
is armed

two states are refused by name as well, once a call has been held two seconds for
them to pass: a session whose client has not sent `configurationDone`, which is
held before its first statement with its breakpoints still arriving, and a
debugged child the editor has not taken up

### why a connection of its own, and not a DAP request

a `bpd/mcp` request on the DAP connection was the other candidate, and would
have needed no second socket:

- **a control tool blocks until the program stops**, and the loop that answers
    DAP requests is the loop that reads the program. a request that waited there
    would hold up the reader of the stop it waits for
- **several calls at once** is several connections here. there it is one queue,
    shared with every request the IDE makes
- **the lifetime is the caller's.** a call is abandoned by closing its
    connection. on the DAP connection its timeout and cancellation belong to the
    IDE's DAP client, which knows nothing of MCP
- **authentication is the same either way**: the token the IDE already holds, on
    the port it already connects to

over stdio and under `--connect` there is no port, so there is nothing to join

## what is not built

- **2026-07-28's `subscriptions/listen`**, and with it any `listChanged`: every
    list here is fixed for the life of the process, so there is nothing to
    notify of
- **cancelling a call that is running.** the server answers one request at a
    time, so a `notifications/cancelled` is read after the call it names has
    been answered, and there is nothing left to stop. every control tool's
    deadline is what bounds a call instead. a joined connection's client can
    also [hang up](#how-a-connection-is-made)
- **`resources/templates/list`**, in either era. bpd serves no template, and a
    client asking is answered that the method is not implemented
- **the `2025-11-25` handshake revision.** an `initialize` naming it is answered
    with `2025-06-18`, which a client of it can speak

- **`run_to` as a *tool***, which is the shape it cannot take. it is either a
    composition the adapter performs — arming a breakpoint of its own and taking
    it off again, which is a decision about the program made in a front end — or a
    capability of the core that DAP has **no** request for, since a DAP client
    performs run-to-cursor itself by setting a temporary breakpoint. it also has
    an unsound failure mode under a deadline: a one-shot breakpoint cannot be
    taken off while the program is running, so a timed-out `run_to` would leave
    the program armed with a breakpoint the agent did not ask for. it is built as
    a **step of `run_script`**, where the engine owns the whole composition
    including the removal — that reasoning, and what became of the failure mode,
    is [the debug script](scripts.md#run_to-lives-here-and-nowhere-else)
- **the output of a program bpd attached to.** `attach` and `detach` debug and
    give back a program that is already running — see
    [attaching to a running program](attach.md) — and that program's streams
    are where they were before bpd arrived, so no answer carries what it printed
- **a subscription for a program that stops on its own.** `wait` touches the
    program in no way and returns whatever it did, so an agent that wants to hear
    about a background stop asks for one. what is not answered is the agent that is
    not asking
