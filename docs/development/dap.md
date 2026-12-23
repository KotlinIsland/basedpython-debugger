# the DAP adapter

DAP is how an editor plugs into a debugger. `bpd dap` is the whole of what
`bpd` says to one, with `Content-Length` framing on stdin and stdout, or on a
loopback socket

which editors that reaches is not uniform, and this page used to say "vs code,
pycharm and neovim all speak it" as though it were. **vs code** and **neovim**
do, and both have driven `bpd`. **pycharm's own python debugging is pydevd**,
and DAP arrives there through a plugin rather than natively — which is what
[the intellij plugin](intellij.md) is, and it drives `bpd` too

it is a **translation and nothing else**. a DAP request becomes a
`bpd_core::Request`, the answer is rendered, and no decision about the program
is made on the way. `bpd_dap` depends on `bpd_core` alone; the `bpd` binary is
where `bpd_engine` is put behind it. an adapter that could reach the engine
would be an adapter shaped by how the agent happens to report something, and
how the agent reports something would become what a DAP client sees

## the transports

DAP defines two, and this speaks both — the socket one either way round. they
end at the same `bpd_dap::serve`: a transport is where a client's bytes come
from, and nothing past that point knows which one it was

- **stdin and stdout**, with no flag. the adapter is spawned by its client,
    which is what an editor does
- **a loopback socket**, with `--listen`, for a client that did **not** spawn the
    adapter. a script, a tooling integration, and the second session a
    `startDebugging` reverse request has a client start
- **a socket the client listens on**, with `--connect HOST:PORT`, for a client
    that cannot reach a port bpd binds — see [connecting out](#connecting-out)

and `--listen` has a second way in, for whatever starts bpd with a command line
that is not bpd's — see [as a launcher](#as-a-launcher)

a transport is not a capability of `bpd_core`, so this adds nothing to the parity
table and nothing to MCP. `bpd_core::Request` is unchanged, `surface()` is
unchanged, and `reach_of` answers the same for every capability whichever socket
the bytes arrived on. "an agent can do everything a human can" is about what can
be **asked**; how the asking arrives is below that line — see
[the parity rule](#the-parity-rule-both-sided)

```sh
bpd dap --listen 0
{"listening":{"header":"x-bpd-token","host":"127.0.0.1","port":51241,"protocol_header":"x-bpd-protocol","protocols":["dap","mcp"],"token":"5b1c…"}}
```

one line of json on stdout, before anything is accepted, and then stdout is
never written to again. `--listen` is the one transport where stdout is not the
protocol, which is what makes reporting the port possible at all

**and its exit is the program's.** a listening adapter was not spawned by the
client it serves, and what starts one that way today starts it in the program's
place: `by run --launcher` runs `LAUNCHER <python> <runner> <module>`, the
launcher execs `bpd dap --listen`, and `by run` — and the IDE behind it — waits on
that process for the program to end. so when the session's program exits, `bpd`
exits with what it exited with, a signal as `128 + signal` the way `bpd run` and a
shell report one. a session whose program bpd did not see exit leaves `0`. over
stdio the exit stays the adapter's own: the editor spawned it to talk to, already
had the program's exit in `exited`, and reads a non-zero adapter exit as the
adapter failing

`0` binds a port the operating system chooses and the line says which one it
got. that is the point of it: a client that had to pick a number would be racing
every other program on the machine for it, and a client that had to guess when
the adapter was ready would be racing the adapter

**one listener, one token, any number of sessions.** a session *is* the
connection — that is DAP's own model, and it is why a second debuggee is a
second session rather than a second field on a request. so a second connection
that presents this listener's token is served beside the first, over the same
`Debuggee`

it used to be turned away with an `output` event saying the adapter was busy and
that "a second session is a second `bpd dap --listen`". that was right while one
listener meant one session and is wrong now: `startDebugging` asks a client to
open exactly this connection, and the adapter would have been refusing the thing
it had just asked for. a token per child was the alternative and is not better —
the connection is asked for by *this* adapter, to a client that has already
presented this token, so a second token would be a second lifetime to get wrong
for a boundary that is already drawn

what the refusal was protecting still holds, and it is now what the tests are
about. anything on this machine can open a socket to a loopback port, and one
that connects and then says nothing must not be able to take a slot or hold up
the session a `startDebugging` asked for — so the wait for a token happens on
the connection's **own** thread, never on the one that accepts. a connection
that presents nothing is dropped on its deadline and the listener carries on

every session the first client opened goes when the first client does. a
debuggee whose original client has gone is a program with nothing watching it,
and the adapter does not outlive it

### why a socket needs a token and stdin does not

a pipe has exactly one writer and whoever spawned the adapter chose it. a
listening socket has whoever gets there first, and **a DAP message runs the
debuggee's own code** — a breakpoint condition is an expression evaluated in the
program. reaching this port is code execution as whoever started `bpd`. so:

- **loopback, and only loopback.** `--listen` takes a *port*. there is no
    address to widen, no flag that would offer one, and no default that something
    else could change: a wildcard bind is not expressible rather than merely
    defaulted away from
- **a token, checked before anything on the connection is acted on.** loopback is
    not a trust boundary. every local user reaches it, and so does every container
    sharing the network namespace. the sharper case is a browser tab: a page can
    `fetch` a `text/plain` POST at `127.0.0.1` with no preflight, and this framing
    is HTTP shaped enough that a request line with a colon in its path parses as
    an ordinary header — so the body after it would be a whole DAP message. what
    the page cannot do is obtain the token, because the same origin policy stops
    it reading anything back

a client presents it as one header line on its first message, alongside the
`Content-Length` it was going to send anyway:

```text
Content-Length: 76
X-Bpd-Token: 5b1c…

{"seq":1,"type":"request","command":"initialize","arguments":{}}
```

it authenticates the *connection*, so it goes on the first message and only the
first. the check is constant time across the token's bytes, and a refusal never
quotes back what was presented — something on loopback is guessing, and telling
it how close it got would be absurd

a connection that fails to authenticate is told why and closed, and **the
listener carries on waiting**. that is deliberate: if a bad connection ended the
adapter, or took the one client slot, then anything that could reach the port
could stop the session someone was starting. a connection that presents nothing
at all is dropped after ten seconds for the same reason. every refusal is
printed on the adapter's stderr, naming the peer — a refusal nobody sees is a
session that mysteriously never starts

**the port speaks MCP as well.** a connection whose header block carries
`X-Bpd-Protocol: mcp` is authenticated the same way and is then an agent's, on
the session the first DAP client opened — see
[joined to the session an editor is running](mcp.md#joined-to-the-session-an-editor-is-running).
`protocols` on the announcement is what can be asked for, a connection that says
nothing speaks DAP, and one that names anything else is refused naming both

what this does **not** defend against is a local process that connects, stalls,
and repeats: authentication is serialised, so a client can be kept waiting ten
seconds at a time. that is a denial of service against a session the person is
watching start, with the reason on stderr each time, and it is not code
execution

### is this `bpd_protocol`'s handshake?

it is the same *problem* — a loopback listener whose peer gets to run code — and
a deliberately different answer, because the peer is different

`bpd_protocol` connects `bpd` to `bpd`. both ends are the same build, so the
handshake can be magic bytes, an exact protocol version and 32 raw bytes, and a
peer that is not this session's agent is refused before it sends a frame. here
the peer is a **third party** that speaks DAP and nothing else, so the token
rides in the framing the transport already has and a client adds one header line
rather than learning a second protocol. the sizes match on purpose: 32 bytes of
the operating system's randomness, hex encoded

the two tokens are separate values with separate lifetimes. this one
authenticates a client to the adapter; the agent's authenticates the debuggee to
the engine. one shared between them would make a DAP client that has this token
able to open the debuggee's control plane directly

### connecting out

`--listen` binds loopback, and on a run target that is what cannot be reached:
docker publishes a container's port by connecting to the container's
`0.0.0.0`, so a listener on its `127.0.0.1` answers the editor with a reset —
measured by the plugin, with the wildcard reached. widening the bind is the one
thing `--listen` is built not to be able to do, so the direction turns round:
the **client** listens, where the person is, and hands bpd the address that
reaches it; bpd dials out and serves that connection exactly as a `--listen`
one. bpd still listens on nothing but loopback — here, on nothing at all

```sh
BPD_DAP_TOKEN=5b1c… bpd dap --connect host.docker.internal:51241
```

- **the token is the client's**, chosen by it and handed over in
    `BPD_DAP_TOKEN` — never on the command line, where `ps` shows it to every
    user. at least 64 characters of printable ascii, so that one written the
    same way is no weaker than the 64 hex digits `--listen` mints. neither the
    program bpd starts nor the probe of its interpreter inherits it
- **bpd presents it first.** the first message on the connection is bpd's, a
    `bpd/connected` event carrying the token on the header a `--listen` client
    puts on its first message:

    ```text
    Content-Length: 78
    x-bpd-token: 5b1c…

    {"body":{"version":"0.0.1-a3"},"event":"bpd/connected","seq":1,"type":"event"}
    ```

    a listening client has the problem a listening adapter has — whoever
    reaches the port first is served, and what an adapter sends is not harmless
    to its client: a `runInTerminal` asks it to start a process. so the client
    reads that one message, compares the token in constant time, and only then
    hands the stream to its DAP machinery — beginning with its `initialize`; a
    connection presenting the wrong token, or none, it closes
- **one session.** a debugged fork would need a second connection and bpd
    listens on nothing, so `debugChildren` is refused, saying so. its stdin is
    not the protocol, so `inheritStdin` is honoured as under `--listen` — the
    adapter is told which transport it serves, rather than which it is not
- **the exit is the program's**, as under `--listen`, and everything in
    [ending the program](#ending-the-program) holds — a `SIGTERM` to bpd, a
    `terminate`, a `disconnect` with `terminateDebuggee: false`
- **a client that is not there is a status of its own, never a hang.** the
    connect is bounded by ten seconds per address the name resolves to, and so
    is the wait for the client's first message. nothing accepting, a name that
    resolves to nothing, and a connection closed or silent before a request —
    which is how a client turns a wrong token away — exit **69**
    (`EX_UNAVAILABLE`), naming the address. a token that is absent or too weak
    exits **2** before anything is dialled. anything else that fails is **1**

under `by run --launcher` the launcher is what starts bpd, so it is where the
flag goes: the plugin's wrapper execs `bpd dap --connect "$ADDRESS"` in place
of `bpd dap --listen "$PORT"`, with the address and `BPD_DAP_TOKEN` in the run's
environment. `by run` hands its environment to the launcher unchanged, so it
needs nothing new

### as a launcher

`by run --launcher PATH` starts `PATH <python> <runner> <module> <args>`. it takes
a path and has nowhere to put an argument of the launcher's own, so the thing at
that path has to know by other means that it is to be `bpd dap --listen`

on unix it can be a shell script that says so. **on windows it cannot**: a
process is started there with `CreateProcess`, which runs an executable and never
a script. a batch file is started through `cmd.exe`, which reads `%` and `^` in
the program's own arguments as its syntax. so bpd is the launcher itself, on every
platform, when `BPD_AS_LAUNCHER` says what it is to do:

```text
BPD_AS_LAUNCHER={"record": "C:\\session\\record", "port": 0}
by run --launcher C:\tools\bpd.exe demo
```

rust-analyzer stands in cargo's `RUSTC_WRAPPER` the same way and for the same
reason: that takes a path and nothing else too

| key      | what it is                                                      |
| -------- | --------------------------------------------------------------- |
| `record` | the file bpd writes, emptied first                              |
| `port`   | the port to listen on, as `--listen` takes it                   |
| `bpd`    | the bpd that serves the session, when the client has chosen one |

a key that is none of these is refused, and so is a launcher handed no
interpreter: both exit **2** and say so on stderr. a variable that is empty is
one that is not set

two lines of json go to `record`, in this order: what bpd was handed, and then
the line `--listen` prints

```text
{"handed":{"args":["C:\\…\\_by_runner.py","demo"],"cwd":"C:\\project","python":"C:\\…\\python.exe"}}
{"listening":{"header":"x-bpd-token","host":"127.0.0.1","port":51241,"protocol_header":"x-bpd-protocol","protocols":["dap","mcp"],"token":"5b1c…"}}
```

- **it goes to a file because stdout is not the client's.** whoever started the
    launcher is waiting on it as the program, and a line there would be a line of
    the program's output. the file holds the token, so it belongs in a directory
    only its user can read
- **nothing is launched from the command line.** the client's `launch` says what
    to run, as on every transport, and this client can only learn it from the
    first line: which interpreter and which runner were decided inside `by run`.
    so the client sends back `python`, and the first of `args` as its `program`.
    a value that is not unicode is refused, as json carries it neither way
- **the bpd beside the interpreter serves**, when there is one and `bpd` names
    none: it is the version the program's project installed. it is started as
    `bpd dap --listen`, so it may be one from before this existed. a unix process
    is replaced by it, and a windows one, which cannot be, waits for it and exits
    as it did
- **the program does not inherit it**, and neither does the probe of its
    interpreter. one that did could not run a `bpd` of its own

everything else is `--listen`: the token, the sessions beside the first, and an
exit that is the program's. it adds nothing to the parity table for the reason no
transport does

## setting it up in an editor

`bpd dap` speaks the protocol on stdin and stdout, so it is a
[debug adapter executable][adapter]. what an editor needs beyond that differs,
and the difference is worth being blunt about:

- **neovim, through `nvim-dap`** — works today. the adapter is named in the
    configuration itself, so nothing else has to be installed
- **vs code** — needs an extension, because it resolves a configuration's
    `"type"` through one and offers no way to name an adapter executable from
    `launch.json` alone. `editors/vscode/` is that extension and it contributes
    the type, the launch attributes and the lookup for the binary — and nothing
    else, which is where the MVP's line on editor integration lands. a real vs
    code drives a real session through it in `editors/vscode/test/`, and
    [the vs code extension](vscode.md) says what that covers and what it does
    not

`nvim-dap`, which is the one that works:

```lua
local dap = require("dap")

dap.adapters.bpd = {
  type = "executable",
  command = "bpd",
  args = { "dap" },
}

dap.configurations.python = {
  {
    type = "bpd",
    request = "launch",
    name = "debug this file with bpd",
    program = "${file}",
    python = "python3.14",
    stopOnEntry = false,
  },
}
```

set a breakpoint on a line, start the configuration, and the program stops
there. the frame's locals are in the scopes pane, writing one writes it, and
step over / step in / step out are the ordinary `nvim-dap` commands

the same configuration body is what a vs code `launch.json` entry holds:

```json
{
  "version": "0.2.0",
  "configurations": [
    {
      "type": "bpd",
      "request": "launch",
      "name": "debug this file with bpd",
      "program": "${file}",
      "python": "python3.14",
      "stopOnEntry": false
    }
  ]
}
```

[adapter]: https://microsoft.github.io/debug-adapter-protocol/overview

## what a configuration can say

every field here is read. one that were parsed and ignored would be a setting a
user could see accepted and never get

| field                  | default   | what it does                                            |
| ---------------------- | --------- | ------------------------------------------------------- |
| `program`              | required  | the script to run                                       |
| `args`                 | `[]`      | arguments for the program, exactly as it receives them  |
| `launcher`             | `false`   | `program` starts the program rather than being it       |
| `justMyCode`           | `true`    | stop and step only in the program's own code            |
| `inheritStdin`         | `false`   | the program reads the stdin `--listen` was started with |
| `python`               | `python3` | the interpreter, resolved on `PATH` like any command    |
| `stopOnEntry`          | `false`   | stay stopped before the first statement                 |
| `stopTheWorld`         | `false`   | hold every thread that can be held, for each stop       |
| `debugChildren`        | `false`   | debug a child the program **forks** — see below         |
| `console`              | see below | where the program runs, and what its streams are        |
| `variables`            | see below | how much of a value to read                             |
| `threadSettleMs`       | `50`      | how far apart the two samples a thread census compares  |
| `exceptionClasses`     | none      | a rule per exception class, beside the filters — below  |
| `catchpoints`          | none      | the catchpoints, armed at the program's entry — below   |
| `suspendPolicies`      | none      | what each breakpoint's hit holds, by location — below   |
| `attributeBreakpoints` | none      | which breakpoints are on an attribute's uses — below    |

`bpd` holds **every** program before its first statement — that is how a
breakpoint binds against a real interpreter rather than against a guess about
one. `stopOnEntry` decides whether the client is told about it, not whether it
happens

### `launcher`

`program` is a **launcher**: a script that makes the program being debugged
`__main__` and runs it. `by run` starts every basedpython program that way —
`<python> _by_runner.py <module>` — and a client debugging one hands bpd the
runner as `program` and the module in `args`, because that is what `by run`
hands its `--launcher`

**a client of a basedpython build need not say it.** since `by` f566374c the
build's map names its runner as `LAUNCHER`, and a script the map names is a
launcher whatever the configuration says — compared canonically, because the
map spells the temporary directory as `by` was handed it and the client as the
runner was started. the field stays for a launcher that is not `by`'s: a
wrapper of a team's own that runs a module as `__main__` has no map to name it,
and a map from an older `by` names nothing

the launcher's frames are then how the program was started rather than part of
it, and bpd treats them the way it treats its own bootstrap. no stack reports
them, a step never lands in them — a step over the program's last line lets it
end — and an exception the program does not catch is reported from the
program's outermost frame below them. the launcher's code is known by **the code
object bpd compiled it to**, and a frame is the launcher's when it runs that
code or a function nested in it — never by a file name

a frame of the launcher's in the **middle** of the program's stack — the import
hook `by run`'s runner installs, between the program's `import` and the module
it loads — is reported where it is, because the program's frames are on both
sides of it. a step does not land in it either way

debugpy is told the same thing as a `rules` entry that excludes the runner's
path. that is a file-name match, and it is also the whole of debugpy's
just-my-code filter, so the one argument means two things there. this one says
which frames started the program and nothing about which of the program's own
frames are interesting

### `debugChildren`

off by default, and deliberately not debugpy's default of on. a debugged fork
**stops**, at the line that forked, and a setting that produced stopped
processes without being asked for would be a debugger that hangs programs by
default

it is refused up front — at `launch`, before anything has forked — unless two
things are true, because the alternative is discovering them when a child is
already held:

- the client advertised **`supportsStartDebuggingRequest`** in `initialize`.
    that is a *client* capability, not one bpd advertises, and it is one of the
    two this adapter reads — `supportsRunInTerminalRequest` being the other.
    DAP's only way to hand a second program to a client is to ask it to start a
    second session, so a client that cannot be asked would leave the child held
    with nothing able to reach it
- the adapter is **reachable by a second connection**, which means
    `bpd dap --listen`. on stdio the second session `startDebugging` asks for
    would be another `bpd dap` process, with an engine of its own that this
    debuggee is not in

a client that gets the refusal has the honest outcome rather than a hang: take
`debugChildren` out and the fork is reported on the `console` category and the
child runs undebugged, which is what bpd does without it

**the console says a taken-up child in two lines, one sentence each**: the report
when the program makes it, and the join. measured in the IDE against
`manage.py runserver` before this, each start and each reload put two paragraphs
on the parent's console. what the sentence the CLI prints says besides — what a
fork keeps, and that an `exec`'d child started with `-E`, `-I` or `-S` never
reaches the agent — is on [the subprocesses page](subprocesses.md), and the
console line keeps what a person needs there: which child, that it is being
taken up, and that it joins only if it reaches bpd:

```text
the program started a python child, and bpd was asked to debug this program's children, so it is held at its own startup and joins as a session of its own if it reaches bpd's agent (_posixsubprocess.fork_exec: /usr/bin/python3.14 worker.py)
session `3f9a0c12-2` joined, a child of this program held until it is resumed, and this adapter asked the client to start a debug session for it
```

a child that is **not** taken up keeps the whole sentence, because nothing joins
to say the rest. `Spawn::brief` is the short form, written beside the long one in
`bpd_core` so there is still one wording. pinned by
`a_forked_child_reaches_a_second_client_through_the_start_debugging_request` and
`the_brief_report_is_one_sentence_that_still_says_the_child_is_being_taken_up`

when a child does join, the adapter sends `startDebugging` with `request:
"attach"` and a configuration written out of the one this connection was
launched with — so the child's session carries the same `stopTheWorld`, the same
`variables` bounds and the same `debugChildren`, which is what makes a fork of a
fork debugged too. two fields are bpd's own, because DAP has none for either:

```json
{
  "bpdSession": "3f9a0c12-2",
  "bpdConnect": {
    "host": "127.0.0.1",
    "port": 4711,
    "header": "X-Bpd-Token",
    "token": "…"
  }
}
```

the client connects to that endpoint with that header and sends `attach` with
that `bpdSession`, passed back exactly as it was given. it is the session's
**handle** — the same string the console line names it by and the MCP server
gives out, the engine's number after this process's random instance — so a
child is named one way on every surface that shows it. an `attach` naming it any
other way, a bare number included, is refused naming the field, and one minted
by another bpd process is refused as that, because a number alone would resolve
to whichever session of this process has it — see
[what a client is given to name one by](sessions.md#what-a-client-is-given-to-name-one-by). it is **not** PEP 768 attaching and nothing is injected into
anything: the process is already there and already held, and what the second
connection takes up is a session the engine already holds. an `attach` naming
`processId` is the other one — below — and one naming both, or neither, is
refused naming the two

### `console`

where the program runs, which decides what its standard streams **are**:

| value                          | what the program gets                                                                                                 |
| ------------------------------ | --------------------------------------------------------------------------------------------------------------------- |
| `internalConsole`, the default | pipes, forwarded as `output` events, and `/dev/null` for stdin. `isatty()` is `False` and `input()` raises `EOFError` |
| `integratedTerminal`           | a real terminal, inside the client                                                                                    |
| `externalTerminal`             | a real terminal, opened outside it                                                                                    |

either terminal is the **`runInTerminal`** reverse request: the client is handed
the argument vector and the environment `bpd` would have spawned, and starts it
in a terminal it owns. the agent then connects back from there exactly as it
does from a process `bpd` started, so it is the last step of a launch that
differs and nothing before it

it is the only way a debuggee under this adapter has a terminal, and the only
way one **reads input**. a debug console is not a terminal — it delivers no
keystrokes, has no size, and shows a cursor escape literally — so putting a
pseudo-terminal in front of one would be `isatty()` claiming something that is
not true. that reasoning, and everything that follows from `bpd` not being the
parent of a process the client started, is in
[launching a debuggee](launching.md#runinterminal-the-client-owns-the-terminal-and-starts-the-program).
in short: the program's output goes to the terminal and **not** to the client as
`output` events, there is no exit code to report, and `disconnect` says so
rather than claiming to have ended the program

it is refused at `launch` unless the client advertised
**`supportsRunInTerminalRequest`** in `initialize` — the second and last client
capability this adapter reads. the refusal names it and says what the program
gets without it, for the reason `debugChildren`'s does: a client that cannot be
asked to start the program would leave the launch waiting for an agent nothing
was going to start

### `variables`

DAP has nowhere to carry the bounds on a value read, and they are the difference
between an object graph that opens and one that reports it ran out of budget.
every one of them is a field of `bpd_core::Detail`:

```json
"variables": {
  "depth": 3,
  "children": 100,
  "text": 1024,
  "budget": 8192,
  "attributes": true,
  "repr": false
}
```

- `budget`, `children` and `text` are the ones that bite. when one does, the
    value's own line in the variables pane says which, how much was there, and
    which of these to raise. that message is only useful to someone who has
    somewhere to raise it, which is what this exists for
- `repr` is **off** by default because `__repr__` is arbitrary user code. bpd
    cannot interrupt it once it has started, so a `__repr__` that hangs hangs the
    debuggee. on, an object's line is what its `__repr__` said, labelled
    `(__repr__, n characters)`, and it opens onto its attributes exactly as it
    does with `repr` off
- `depth` applies where a value is read once and kept — an evaluated
    expression, and the value a write left behind — and in the variables *tree*
    it is how far **below** the level being listed each read goes, at least one.
    opening a node re-reads the one name of its scope it is under, so how far
    the tree goes is however far the client has opened it, and every line in it
    can show what its value holds
- **the budget goes on what the tree shows, not on what it could.** a line
    shows a container's items and an object's type or `__repr__` — never what
    an object holds — so a scope is listed with its objects **unopened** and its
    containers read to the depth, and opening a value reads that name alone,
    with objects opened down to the level being listed. both are a
    [`Selection`](state.md#how-much-of-a-scope) on the scope read. measured
    before this at a module level stop: the globals ended in `(left out) = the
    request asked for a depth of 3 and the byte budget fitted 1`, and opening
    `p` gave `a = [… 2 more]` and `b = {… 1 more}` for `[1, 2]` and
    `{"k": 3}` — `__builtins__`, with 159 names, had spent the budget, and was
    read again in full to reach `p`. `pydevd` and `debugpy` reach the same place
    another way: each reads a value's children only when it is opened, and both
    fold `__builtins__` and the dunders into a "special variables" node read
    only when that is opened, `pydevd` the functions, classes and modules as
    well. what an opened value's own read left out — `__builtins__` has more
    names than `children` allows — is said among its children as `(left out)`,
    the way a scope's is

**the layout is PyCharm's own python debugger's**, measured on 263.7607 against
the same frame — a closure, an object whose class holds a value, and names not
bound yet:

|                                           | PyCharm (pydevd)            | bpd before                               | bpd now                                |
| ----------------------------------------- | --------------------------- | ---------------------------------------- | -------------------------------------- |
| the frame's names                         | one flat list               | `local`, `cell`, `free`, `global` groups | `locals` (all three) and `global`      |
| `total`, `s` before they are assigned     | not shown                   | two variables reading "unbound"          | one `(not bound yet)` line naming both |
| an object's class data, `name = "square"` | among its children          | absent                                   | among its children                     |
| functions and modules                     | a "Special Variables" group | listed                                   | listed                                 |

the three scopes are still three underneath: a value opened from `locals` is
re-read from the scope it is in, and `setVariable` writes there — the scope found
by reading the names alone, with no `repr` whatever the configuration asks for,
so a write runs none of the program's code to find where it goes. a class's data
is read off the class dictionaries in method resolution order — not a dunder,
not callable, not a descriptor, not shadowed by the instance — because that is
what `obj.name` reads without running anything. each class is read through
`type`'s own `__mro__` and `__dict__` descriptors rather than by looking them up
on it, which would go through a metaclass the program wrote

**a name gets an `evaluateName` when evaluating it reads what was shown.** that
field is what a client's "add to watches" and "copy as expression" put in front
of the person, so it is given only where the expression and the line agree:

- a name of `locals` has one. an expression is evaluated against the frame's
    `f_locals`, which is where the three scopes were read from
- a name of `global` has one unless the frame binds the same name itself —
    a `shadow` of the module's in a frame that assigned its own `shadow` would
    evaluate to the frame's. the frame's names are read for this with nothing
    opened and no `repr`, as a write's scope is found
- a module key that is not an ascii identifier, or is a keyword, has none: a
    namespace holds any string, python normalises a non-ascii identifier with
    NFKC as it reads it, and `class` does not parse
- a value **inside** one has none. bpd reads an item or an attribute out of the
    object's storage, and `items[0]` or `shape.name` asks the object, which can
    answer with something else — the reason a read runs none of the program's
    code is the reason the expression is not offered as its equal

pinned by `a_name_a_client_can_evaluate_is_given_and_one_it_would_misread_is_not`,
which evaluates every name it was given and compares the answer with the line

a container's line is **what it holds**, written the way the program would
print it — `[1.0, 3.5]`, `{'k': [1.0, 3.5]}`, `(1,)`, `set()`,
`deque([1, 2])` — up to about a hundred characters, with what does not fit or
was not read counted where it would have been: `[0, 1, 2, … 480 more]`. a
container the depth did not reach inside another is `<dict, not read>`, never
an empty one. measured in the IDE before this: every list and dict read
`list[6] — the depth of 0 that was applied ran out here`, which is bpd's notice
where the program's value goes. a budget, a cycle or a type with nothing to
read is still said after the preview, because those are not "there was not
room"

## where DAP's model and bpd's differ

none of these is papered over, because papering over one is how a debugger
reports something that is not true

### when the session has another front end

an agent can be [joined to the session](mcp.md#joined-to-the-session-an-editor-is-running)
this client opened. what it does to a stop the client was told of is sent as it
would be had the client done it, because the client is wrong in the same way
until it hears

- a thread it resumed or stepped is a **`continued`** event, and where it stops
    next is a `stopped`. DAP says a client's own requests are not said back to it
    as `continued`, and they are not. `allThreadsContinued` is true only when
    nothing is held any more
- a frame it moved or restarted is the `stopped` event a `goto` or a
    `restartFrame` ends in, and a world it held is a `stopped` with
    `allThreadsStopped`
- a variable it wrote, or an expression or script it ran at the stop, is an
    **`invalidated`** event for `variables`, to a client that said
    `supportsInvalidatedEvent`. an expression may have written anything, so it is
    sent for a read too. a client that did not say it hears nothing, there being
    no other event for it, and reads the new values when it next asks

which of the two ended a stop is read off the answer to the client's own request:
a thread that answer names as let go is one the client ran, and any other stop
that has gone is somebody else's doing and is said as `continued`

while an agent's expression runs on a held thread, or anything else that can run the
program's code such as a `repr`, a request about that stop is refused saying so.
once the thread is free, a client that was refused is sent an **`invalidated`** event
for `stacks` and `variables`: it may have been the `stackTrace` that was refused, and a
view with no frames in it asks for nothing by itself. a `continue` of it is taken and happens once the expression
ends. `terminate` and `disconnect` do not wait for it, but for the `disconnect` that
[gives an attached program back](attach.md#giving-it-back), which waits
up to 10 s

### a stop holds one thread

DAP defaults to whole-program stops. bpd's default is that a stop holds one
thread and everything else keeps running, so the adapter reports
`supportsSingleThreadExecutionRequests` and sends `allThreadsStopped: false`. a
client that did not know would render a stop that never happened, and label
every read with a mode it was not taken in

with `stopTheWorld` set, every stop asks the agent to hold the rest of the
program, and `allThreadsStopped` is true — **only when it really was**. a
breakpoint's own suspend policy decides for the stops it makes, below, and
`stopTheWorld` for every other stop and every breakpoint no policy names. a thread
parked in a C call has released the GIL and reaches no monitoring event, so
nothing can hold it; when there is one, the client gets an `output` event naming
it and `allThreadsStopped` stays false. see [threads](threads.md)

### the configuration phase happens before there is a program

this one is not a difference in model, it is a difference bpd used to have
wrong, and it cost every breakpoint an IDE set

the handshake is not "launch, then configure". the adapter answers `initialize`,
sends `initialized` — which the spec defines as *"the debug adapter is ready to
accept configuration requests"* — and the client then sends `setBreakpoints`,
`setExceptionBreakpoints` and `configurationDone`. **`launch` is ordered against
none of that.** the spec says only that the client sends it "at any point after
the client receives the capabilities", and the two clients bpd is driven by sit
at the two ends of that range:

| client                | what it sends                                                                             |
| --------------------- | ----------------------------------------------------------------------------------------- |
| vs code               | `initialize`, `launch`, then the configuration when `initialized` arrives                 |
| the intellij platform | `initialize`, the configuration when `initialized` arrives, `configurationDone`, `launch` |

bpd used to answer only the first of those. `initialized` was sent from
`launch`, so that breakpoints bound against a real interpreter rather than
against a guess about one, and every request that needed a session refused with
*"nothing has been launched yet"* until one existed. the intellij platform sent
its breakpoints first, was refused, dropped them, and the program ran to
completion past the line the user was sitting at — measured twice, in the IDE's
own log and against a hand written DAP client. worse, `configurationDone` before
`launch` reached `self.configuration()` with nothing in it and **panicked**, so
the adapter process died mid-handshake; from the client's side that is the
debugger vanishing, which the intellij platform reports as *"the connection to
the debug adapter closed unexpectedly"*

so `initialized` now goes out from `initialize`, where the protocol puts it, and
the adapter can be configured with no program in it:

- a breakpoint set before there is a program is **held**, not refused. it is
    answered with `bpd_core::Resolved::without_a_program` — unbound, `pending`,
    with the reason — and armed for real the moment a session exists, which the
    client hears as a `breakpoint` event with reason `changed`. that is the same
    path a breakpoint waiting for its module already took, one step earlier: the
    file is not loaded because there is no interpreter to load it
- **nothing is claimed to be armed.** a pre-launch answer is `verified: false`,
    because at that moment nothing is watching anything. this is the rule the
    whole debugger is arranged around and it does not bend for a handshake — an
    answer never says more than is known, and a solid red dot on a line the
    interpreter is not watching is exactly the lie it forbids
- the same holds for `setExceptionBreakpoints`: the filters are held and armed
    with the breakpoints, and every one of them answers `verified: false` until
    they are
- and for `bpd/watchRecompositions`, which is asked early so that the first
    frame is seen. it is held and turned on with the breakpoints, before the
    program runs a line, and answers `{ "watching": false, "pending": true }`
    until it is. it used to be refused with *"nothing has been launched yet"*,
    so the basedpython plugin opened every session on a warning and its stream
    began at the first stop.
    `a_recomposition_watch_asked_for_before_the_launch_sees_the_first_record`
    asks for it in the intellij order and reads the program's first record.
    holding works only for a client that can get the request in ahead of the
    `launch`, so the launch can say it too — `watchRecompositions`, and
    `understands` for what `bpd/understands` names — and a launch is the one
    request that cannot arrive after the program has started, because it is
    what starts it. the intellij platform offers no hook ahead of its own
    configuration from 263.5701, and the basedpython plugin sends both this
    way. `a_launch_that_says_what_the_client_reads_needs_nothing_sent_ahead_of_it`
    sends nothing else and reads the first record as data
- a `.by` breakpoint is held like any other, and is the case where holding
    matters most: the map that says the program is a basedpython build is read
    at launch, out of the directory beside the program, so before the launch
    there is no map at all. the answer is `pending`, never `NoSourceMap` — a map
    that has not been read yet is not a map that will never arrive — and it
    waits once more, for `by run`'s runner to compile the module as its `.by`,
    still `pending`.
    `a_by_breakpoint_set_before_the_launch_binds_where_by_run_compiles_the_by_and_hits`
    and `a_by_breakpoint_in_a_module_by_run_imports_is_held_until_the_import_binds_it`
    pin both waits, through the runner captured from `by run`. no client
    publishes a map, and none has to get anything to the adapter ahead of its
    breakpoints
- `configurationDone` before `launch` is **recorded**, and the program is let go
    at whichever of the two arrives second — `Adapter::begin`, reached from both

the word for the state is in the core, not here: `bpd_core::Unbound::NoProgram`,
beside `NotLoaded` and answering `true` to `will_bind_later` for the same
reason. "there is no session on this connection" is a fact about the connection
rather than about the program, which is why the adapter may state it at all —
what a breakpoint in that state is *called* stays the core's, so both front ends
read one story

`crates/bpd/tests/dap.rs` drives the intellij order end to end against a real
interpreter, over both transports: the breakpoint is set before the program
exists, comes back `pending`, binds when the program starts, and fires

### DAP replaces one file's breakpoints, and the core replaces the set

`setBreakpoints` is about a **file**: it carries every breakpoint that file
should now have, and says nothing about the others. `Request::SetBreakpoints`
replaces the whole set at once. so the adapter keeps what each file last asked
for and sends the union

that bookkeeping was an open question for a while — whether it belonged in
`bpd_core`, where both front ends could reach it. reading the MCP server settles
it: **it does not**, and the reason is that MCP needs none of it. its
`set_breakpoints` replaces the whole set in one call, so there is no union to
keep; its ids are **positions** in that set, so there is nothing to mint; and its
`after` names a position too, so there is nothing to resolve

all three pieces of the table are consequences of DAP's own shape:

| what the adapter keeps         | why DAP needs it                                                 | what MCP does          |
| ------------------------------ | ---------------------------------------------------------------- | ---------------------- |
| the set per file               | `setBreakpoints` is per file                                     | replaces the whole set |
| minted ids                     | DAP has no client-supplied id, and they are re-minted every call | the id is the position |
| `after` as `(file, line)` → id | an id a client read from an earlier response is already stale    | the position again     |

so moving it to the core would put a DAP-shaped table in the crate the
architecture says knows nothing about DAP, to be used by one front end. it holds
what the *client* said and nothing about the program — where a breakpoint bound,
and whether it bound at all, stays the core's answer

### `pending` and `failed` are the core's distinction, not the adapter's

an unverified breakpoint carries DAP's `reason`, and it is the only thing that
tells a client whether to keep hoping: `pending` is "not bound yet, may bind
later", `failed` is "this will not bind". a client is entitled to act on the
second one — to stop waiting, or to mark it differently

which refusals are temporary is a fact about the refusal, so it is asked of
`bpd_core::Unbound::will_bind_later` rather than decided here. the adapter used
to match the one variant it knew about, and a `.by` breakpoint whose reason
arrived in a shape it did not know reported `failed` while the identical `.py`
breakpoint in the same session reported `pending`, and both bound on import a
moment later

the message beside it was already right, and said so in words — *"it will bind
if that file is imported later"* — next to a code that said the opposite. that
is the shape of the bug worth remembering: the adapter reproduced a judgement
the core owns instead of asking for it

`Unmappable` stays `failed`: the `.by` is not part of the build that is running,
and nothing arriving later changes that
place the line at all and nothing arriving later changes that

### a refused `launch` ends the session

every exit from this adapter sends `terminated`, and for a while one did not:
a `launch` bpd refused answered the request and then went on serving the
connection. no `terminated`, no `exited`, the socket open — measured twenty
seconds after bpd had decided it would not debug anything

so a client that does not tear a failed launch down itself was left holding a
live debug session over a program that was never started, which is not a message
anybody sees. it presents as an editor that hangs

`launch` and `attach` are the two requests a session's **existence** depends on,
and they are scoped to deliberately. refusing `variables` leaves a session that
still stands; refusing `launch` leaves one that never began. terminating on every
refusal would end a session because one `evaluate` was malformed — and the suite
says so, since four other tests fail if the rule is widened that far

three things about how it is said:

- the **error response goes first**, always. it carries the only account of why,
    and a bare `terminated` would be a session that ended for no stated reason —
    the same failure one layer along
- it is `terminated` and not `exited`. no process was ever started, so there is
    no exit code, and reporting one would be inventing it
- then bpd goes away without being asked to, because under `by run` bpd **is**
    `$PYTHON` — an adapter that lingers is a whole run that lingers, and the
    temporary build tree lingering with it

it waits two seconds first. a client that answers a failed launch by
disconnecting gets its `disconnect` answered, which is one round trip on a
connection already open; a client that says nothing costs that wait rather than
the rest of the run

### a session is the connection

a `bpd_core::Request` may name the session it is for, and a DAP request has no
field for one — because a DAP session *is* the connection. the spec's answer to
a second debuggee is the `startDebugging` reverse request, which has the client
start a whole second session of its own, and a request inside that session needs
no id for the same reason one inside this session does not

so the adapter addresses every request it makes, and the client never writes a
session id: a request that is about a stop goes to the session that stop was
reported from — the `Stop` carries it — and one that is about the program is the
session **this connection** serves. which session that is comes from the launch,
for the first connection, and from the `bpdSession` in the `startDebugging`
configuration for every later one. that is `Facet::Session` in the parity table,
as `Reach::OnItsOwn`, and `crates/bpd_dap/tests/coverage.rs` checks the claim
against what really arrived. see [sessions](sessions.md)

each connection sees **its own** session's stops and no others. another
connection's stops are another program's threads, and a client shown one would
be shown a thread it can neither walk nor resume

#### what a second connection costs

two connections serve two sessions of one `Debuggee`, and the engine is one
object. a wait that blocked in it until the program stopped would hold it for as
long as the program ran, and the other connection could not ask anything —
including the resume a held child is waiting for

so the adapter's wait carries a **deadline** and is sliced. a slice that passes
reports nothing: the client's `continue` was answered before the wait began, so
there is nothing outstanding for a timeout to be the answer to, and the loop
waits again. it changes what is held rather than what is done — the engine
already polls its listener from inside a wait, which is how a session that
arrives while the program runs arrives at all

a slice ending is only worth something if the other connection then gets the
engine, and the next slice asks for it straight away. so the engine is held in
**turns** (`crates/bpd/src/turns.rs`): a lock handed to whoever asked first,
where `std`'s mutex hands it to whoever asks fastest — which is the loop that
just let go of it. behind a mutex, a held child's `attach` waited eight to
twenty three seconds on linux for a parent sitting in `waitpid`, measured, and
up to most of a second a request on macos. in turns, a request from the other
connection waits at most the rest of one slice each time it needs the engine

### a reference is not a frame id

DAP hands a client an opaque number and expects it back later, and that number
looks the same before and after a resume — so a stale one gets answered.
`bpd_core::FrameId` carries the stop it was minted at, and the adapter keeps
that: the entries of a stop are forgotten when its thread is resumed, and asking
again is refused with "ask for the stack again" rather than resolved against
whatever is at that index now

### an exception option is a rule for one class

`supportsExceptionOptions` is advertised, and an `exceptionOptions` entry is a
`bpd_core::ExceptionClass` rule: the class is the last segment of its path,
`always` stops at the raise, `unhandled` where it leaves the program, `never`
at neither, and `userUnhandled` is refused by name. each gets its own entry in
the response, after the filters', verified when the agent holds it and the
program has the class — see below. the whole of it is
[stepping](stepping.md#a-rule-per-class)

### what a hit holds is said by location

a breakpoint's [suspend policy](breakpoints.md#what-a-hit-holds) — `all`,
`thread` or `none` — has no field on DAP's `SourceBreakpoint`, and the intellij
platform owns `setBreakpoints`: it sends a file's set itself, before the launch
and again whenever it changes, re-minting every id. so a policy is said beside
the breakpoints, keyed by what both requests name and what outlives a set sent
again — the file, spelled as `setBreakpoints` spells its `source.path`, and the
line the breakpoint is set at. `suspendPolicies` in the launch, and a request
that replaces the whole set at any time after:

```json
{
  "command": "bpd/setSuspendPolicies",
  "arguments": {
    "policies": [
      { "path": "/srv/app/handlers.py", "line": 41, "suspend": "all" },
      { "path": "/srv/app/handlers.py", "line": 57, "suspend": "none" }
    ]
  }
}
```

answered one entry per policy, in the order asked, with the breakpoint it
applies to now or `waiting` when there is none at that location yet:

```json
{
  "policies": [
    {
      "path": "/srv/app/handlers.py",
      "line": 41,
      "suspend": "all",
      "breakpoint": 3
    },
    {
      "path": "/srv/app/handlers.py",
      "line": 57,
      "suspend": "none",
      "waiting": true
    }
  ]
}
```

- a breakpoint no policy names holds what `stopTheWorld` says: everything when
    it is on, its thread when it is off. a policy decides for its breakpoint
    either way, so `thread` under `stopTheWorld` holds one thread
- a policy for a line with no breakpoint **waits** for one, and a breakpoint
    set there later holds what it says. a breakpoint at a line with no policy
    holds the default, and gains the policy when one arrives
- **a policy follows a breakpoint bpd moves.** a breakpoint asked for at a line
    that does not run is bound at the next one that does, and told so; a client
    then moves its own there and sends the file's set again, naming the new
    line. the policy of the line asked for is carried to the line it moved to —
    unless that line has a policy of its own, which is the client's word about
    it — so the breakpoint holds the same thing before and after the client
    catches up
- the breakpoints are sent to the agent again with what they now hold, which
    changes nothing else: a breakpoint keeps its hit count. a debugged child
    starts with the policies its parent holds when it forks

`a_breakpoints_location_says_what_its_hit_holds_and_the_policy_outlives_the_set`
in `crates/bpd/tests/dap.rs` drives all of it in the intellij order against a
real interpreter, and measures the worker thread off the program's own clock:
under 5 counts while held at `all`, over 50 at `thread`

**finding out whether a bpd has it**: send `bpd/setSuspendPolicies`. a bpd
without it refuses it as `` bpd's DAP adapter does not implement
`bpd/setSuspendPolicies` `` — measured against the build before it — and ignores
`suspendPolicies` in a launch

### an attribute breakpoint can be said by location

DAP has a field for an [attribute breakpoint](attribute-breakpoints.md), a
breakpoint's `mode`, and that is the way to set one. the intellij platform's
`setBreakpoints` never sends it: its breakpoint has a line, a column, a condition
and a log message. so it can be said beside the breakpoints as a policy is, by
`attributeBreakpoints` in the launch and a request that replaces the whole set at
any time after:

```json
{
  "command": "bpd/setAttributeBreakpoints",
  "arguments": {
    "breakpoints": [
      {
        "path": "/srv/app/config.py",
        "line": 12,
        "column": 5,
        "access": "read"
      }
    ]
  }
}
```

- the place is the one `setBreakpoints` names, **column included**: one with no
    `column` here is a breakpoint set with none. that is what lets a breakpoint on
    the line and one on the attribute it declares be on one line. the column says
    nothing else — every name the line declares is watched
- `access` is `read`, `write` or `read_write`. a breakpoint with a `mode` of its
    own is what its `mode` says
- each is answered in the order asked, with the `breakpoint` it is about now or
    `waiting`. a breakpoint it changed is bound again and reported in a
    `breakpoint` event, under the id it had
- a debugged child starts with the set its parent holds when it forks

**finding out whether a bpd has it**: it came with the modes, so a bpd that
advertises `breakpointModes` has it. one that does not would set the breakpoint on
the line

### and a rule per class has a way in of its own

an IDE's DAP layer can own `setExceptionBreakpoints`. the intellij platform's
does: it sends the request itself, before the launch and again on every change,
with `filters` and never `exceptionOptions`, and a plugin can neither add to it
nor send its own without replacing the platform's filters. an option has no
field for a class's library choice either. so the rules have a second way in,
which no platform sends — `exceptionClasses` in the launch configuration, armed
before the program runs a line, and a request that replaces them at any time
after:

```json
{
  "command": "bpd/setExceptionClasses",
  "arguments": {
    "classes": [
      {
        "name": "KeyError",
        "raised": true,
        "uncaught": false,
        "libraries": false
      }
    ]
  }
}
```

each rule is exactly a `bpd_core::ExceptionClass`, all four fields required —
the shape MCP's `classes` takes. the two ways in **replace only their own
half**: `setExceptionBreakpoints` sets the filters and the options and leaves the
rules alone, and `bpd/setExceptionClasses` sets the rules and leaves the filters
and options alone. the agent holds one table, sent as the rules and then each
option no rule names, so where both name a class the rule decides — it is the
one that can say what it does about a library's raise. everything past that is
how one table decides: the nearest class of the exception's method resolution
order wins

the answer is one entry per rule, in the order asked, each a DAP `Breakpoint`'s
three fields with the rule's `name` beside them:

```json
{
  "classes": [
    { "name": "KeyError", "verified": true },
    {
      "name": "email.errors.MessageError",
      "verified": false,
      "reason": "pending",
      "message": "no class the program has now is `email.errors.MessageError`: `email.errors` is not imported; `email` is not imported. the rule is held, …"
    },
    {
      "name": "os.error",
      "verified": false,
      "reason": "failed",
      "message": "`os.error` is a class that gives itself the name `OSError`, … name it `OSError`"
    }
  ]
}
```

`verified` is the agent holding exactly this rule **and** the program having the
class now. a class the program does not have yet is `pending`, the word a
breakpoint in a module not imported yet gets: the rule is held and decides for
the class the moment one is raised. `failed` is a rule that will not decide as
asked — its name is an alias, or something that is not an exception class, or
another rule for the same class comes first. what the program has is read off
`sys.modules` and the namespaces under it without importing anything, so asking
again later — the same set, sent again — is how a `pending` rule is seen to
resolve. before there is a program every rule is `pending` and held until there
is one. nothing answers the launch's own rules, or the ones held from before
it, one by one once they are armed, so each that is `failed` then is said on the
console with why; a client that wants every verdict sends them again

an options entry of `setExceptionBreakpoints` is answered the same way, and one
a rule of the same class decides in place of is `failed` and says so. a debugged
child starts with the rules its parent holds when it forks, not the ones the
parent was launched with

**a stop names the rule that made it.** an exception stop a rule made carries
`bpdExceptionClass` on its `stopped` event, the rule's `name` as it was set — a
`KeyError` stopped by the rule for `LookupError` names `LookupError` — and one a
filter made has no such field. a client that keeps settings per rule, a
condition or a suspend policy of its own, applies that rule's to the stop rather
than the filter's. DAP's `stopped` has nowhere for it: `hitBreakpointIds` names
breakpoints, and a rule is keyed by its class. MCP's stop has the same name as
`rule` in its reason, `null` for a filter's

**finding out whether a bpd has it**: send `bpd/setExceptionClasses`. a bpd
without it refuses it as `` bpd's DAP adapter does not implement
`bpd/setExceptionClasses` ``, and ignores `exceptionClasses` in a launch —
`Configuration` does not deny unknown fields, because a launch carries the
client's own keys

### the console runs statements, and nothing else does

DAP's `evaluate` says where it comes from in `context`. from the console —
`repl` — text that is not an expression runs as statements in the frame: an
assignment, an `import`, a `for`, answered `None`, with an expression still
evaluated as one first, which is pydevd's order. measured in the IDE before
this: `s.radius = 5.0` was `SyntaxError (<bpd evaluation>)`. from a hover, a
watch or anywhere else it stays an expression, because a statement there would
change the program for having been looked at. a write to a local goes through
`f_locals`, which since cpython 3.13 is the frame's own (PEP 667), so the
program sees it when it runs on — `crates/bpd_engine/tests/statements.rs` reads
it back out of the program's own output

### a hit condition is a string with no agreed meaning

DAP carries one as free text, and `>5`, `=5`, `%5` and a bare `5` are read
differently by different debuggers. `bpd_core::HitCondition` is deliberately not
that string. so `supportsHitConditionalBreakpoints` is **not** advertised, and a
client that sends one anyway is refused with the reason — a debugger that
guessed which convention was meant is a debugger that stops on the wrong pass

### writing is a name of a frame's scope

`setVariable` works on a scope. asking to write something *inside* a value is
refused: that means running the program's own `__setattr__` or `__setitem__`,
which is the program rather than the debugger

### a mapping is not a set of names

a dict key is an object. a **whole** string key is a name and is used as one;
anything else — a number, a tuple, a string the read had to cut — gets a
positional name and its key is listed beside it, so nothing about the entry goes
unsaid

## what is advertised, and what is not

only capabilities that are implemented. a capability reported and not
implemented is a placeholder with a wire format: the client offers the feature
and the user gets an error at the moment they need it

advertised: `supportsConfigurationDoneRequest`,
`supportsConditionalBreakpoints`, `supportsLogPoints`, `supportsSetVariable`,
`supportsSingleThreadExecutionRequests`, `supportsExceptionInfoRequest`,
`supportsGotoTargetsRequest`, `supportsRestartFrame`,
`supportsDataBreakpoints`, and the `raised` / `uncaught` exception filters

`dataBreakpointInfo` and `setDataBreakpoints` are
[data breakpoints](data-breakpoints.md). a `dataId` is a place — one `str` key
of one dict, fixed when it is asked about — and is answered from a
`variablesReference` and a `name`, or from a `name` that is an expression and a
`frameId`. only `write` is offered, because a dict watcher is never told of a
read, and `canPersist` is `false`, because a place is an object of one process.
what cannot be watched is answered with a null `dataId` and the reason in
`description`. the stop is reason `data breakpoint`, made after the write in the
frame that made it, and its `description` says what each write changed. a place
whose dict is freed is a `breakpoint` event, `changed`, the moment it happens

`breakpointModes` lists what a source breakpoint's `mode` may be: `line`, and
`attributeRead`, `attributeWrite` and `attributeAccess`, which stop where the
attribute the line declares is used rather than on the line —
[attribute breakpoints](attribute-breakpoints.md). their stop is reason
`breakpoint`, with the use and the value in its `description`. DAP keys bpd's
suspend policies and `after` by a file and a line, so a line breakpoint and an
attribute breakpoint on one line share them

`gotoTargets` and `goto` are [set next statement](jumps.md), and `restartFrame`
is restart frame. a target is minted only for a location in the file a held
thread is **executing**, and the `stopped` event that follows either of them
carries reason `goto` or `restart` — the thread was never resumed, and the client
has to re-read the stack to see where it is

advertising `supportsRestartFrame` makes every frame of a `stackTrace`
restartable unless it says otherwise, so every frame carries `canRestart`, and
it is `false` exactly where `restartFrame` would certainly be refused — see
[which frames are offered a restart](jumps.md#which-frames-are-offered-a-restart)

at an exception stop `restartFrame` is a **retry**: the exception is let go,
the frames it leaves run their own cleanup, and the caller is moved back to the
call at its handler's first line event — see
[restarts at an exception stop](restarts.md). it is answered at once, the
thread is let go, and the `stopped` event with reason `restart` goes out when
the retried call lands, as for a rewind. a retry abandoned on the way is a
`stopped` event that is not reason `restart`, naming why. a restart or a retry
that another stop held the thread before — a breakpoint in a `finally` the
exception runs, a pause — is taken off, and that stop's `stopped` event is
preceded by a console line saying which restart, arranged at which stop, and
what the program does instead; `stopped` has no field for it, and it is sent
first so that a client reading the stack on the event has already been told —
see [a restart something else holds the thread during](jumps.md#a-restart-something-else-holds-the-thread-during).
`canRestart` at an
exception stop says whether that frame can be retried, and at the entry stop
and a step out's landing it is `false` on every frame, because cpython moves no
frame from either

not advertised, and why:

| capability                                                                                           | why not                                                                                                                                                                         |
| ---------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `supportsHitConditionalBreakpoints`                                                                  | the string has no agreed meaning — above                                                                                                                                        |
| `supportsEvaluateForHovers`                                                                          | an evaluation runs the program's own code, and running it because a mouse passed over an identifier is the debugger changing the program by accident                            |
| `supportsDelayedStackTraceLoading`                                                                   | `Request::Stack` bounds a walk from the top and cannot start part way down. a client paging from the middle would be answered from a walk that started at the top anyway        |
| `supportsTerminateRequest`                                                                           | there is no *graceful* end. `disconnect` ends the debuggee, and a second request that did the same thing under a name promising more would be a promise nothing keeps           |
| `supportsSetExpression`, `supportsFunctionBreakpoints`, `supportsStepBack`, `supportsRestartRequest` | no capability behind them exists                                                                                                                                                |
| `supportsDataBreakpointBytes`                                                                        | a data breakpoint watches a key of a dict, never an address or a range of bytes, and a write is the only access it can see. `asAddress`, `bytes` and `mode` are refused by name |

`attach` naming `processId` attaches to a python program that is already
running, through PEP 768 — [attaching to a running program](attach.md). the
session begins with the program running and nothing held, so no entry stop
follows the `configurationDone`. the program runs while the client configures
it, so a breakpoint set then can be hit before the client has finished, and that
stop is announced when it does — a thread held at a breakpoint the editor was
never told of would be a program shown running that is not. every field that says how to **start** a
program is refused rather than ignored: `program`, `args`, `launcher`, `python`,
`console`, `inheritStdin`, `noDebug` and `stopOnEntry`. a `disconnect` gives the
program back running unless it says `terminateDebuggee: true`, which is the
spec's default for a session begun with `attach`; bpd cannot end a program it
did not start, says so on the console, and gives it back all the same. the
program's output is not bpd's to forward — it was not started with bpd's pipes
— so no `output` event carries it. a `launch` that names no `program` is
refused, pointing at `processId`

a client that asks for 0-based lines or columns, or for sources as URIs, is
refused too. bpd reports the line numbers cpython reports, and renumbering them
is not something a debugger may get wrong quietly

## how the session runs

a frame can only be read on the thread it belongs to, while that thread is held.
what is about the **process** — the breakpoints, the exception filters, the
threads, the code of a file, the trail, the ui's ring — is answered whether or
not anything is held. that split shapes the adapter:

- the main thread owns the session. when nothing is held it waits for the
    program in slices of `WAIT_SLICE`, which is where a `stopped` event comes
    from — and **between** slices it answers whatever the client has already
    sent. `threads`, `setBreakpoints`, `setExceptionBreakpoints` and the
    process-wide `bpd/` extensions reach the agent there and are answered on a
    thread of its own while the program runs; `stackTrace`, `variables`,
    `evaluate` and the rest of what is read off a frame are refused at once,
    naming what to do, rather than waiting for a stop that may never come
- a reader thread owns the client's input and an interrupt handle. `pause` and
    `disconnect` are answered there without going through the session at all,
    because each of them has to reach a program the session may be in the
    middle of waiting on. `terminate` *asks* there — the signal goes at once —
    and is answered by the session, which has to let held threads go; see
    [ending the program](#ending-the-program)

the order matters to a real client. intellij sends `threads` before anything
else and sends nothing more until it is answered — including the `pause` a
person has just clicked. an adapter that left `threads` for the next stop left
the editor unable to pause a program that had no reason to stop.
`a_running_program_is_answered_about_itself_without_being_stopped` asks
`threads`, `bpd/trail` and `setBreakpoints` of a program that never stops on its
own, and requires the breakpoint to be hit

asking that early also means the question of a short program crosses its end on
the wire: an empty one is over before `threads` is read. a program that is over
has no threads, so the answer is an empty list and never a refusal — an editor
shows a refusal to a person whose program did nothing wrong. that holds however
far the ending has got, with the interpreter finalizing, the connection closed
or the process gone, which `bpd_engine::Error::program_is_over` reads as one
thing. how it ended is what `exited` and `terminated` say, and MCP's `threads`
still refuses, naming the exit code, because an agent has no such event to read
it from. `a_program_that_is_over_is_answered_as_having_no_threads` asks both
while the interpreter finalizes and after the exit

an answer reaches the client within a slice of arriving — the adapter looks at
the client between waits rather than during one — so what a running program
costs to ask is a slice of latency at most, and what it costs the **program**
is the time the agent's thread holds the interpreter: about a tenth of a
millisecond for a breakpoint set or a trail read on a busy loop, measured.
see [threads](threads.md)

a second thread stopping while a first is held arrives on the connection rather
than as the answer to anything, so the adapter compares what the session is
holding against what it has told the client after every request — and a stop
nobody asked about gets its own `stopped` event. it does not wait for the
request: while a program exists the client's channel is read in slices, and
the session is looked at between them, so a thread that stops while the client
is saying nothing is announced within a slice rather than at the client's next
move. `a_second_thread_stopping_while_the_first_is_held_is_announced_unasked`
holds one thread and sends nothing until the other's `stopped` arrives

### ending the program

three things end a program bpd started, and the spec gives two of them
different meanings:

| what arrives                                         | what the program gets                                   | what the client is told                   |
| ---------------------------------------------------- | ------------------------------------------------------- | ----------------------------------------- |
| `terminate`                                          | a `SIGTERM`, held threads let go, and after 5 s a kill  | `exited` with its code, then `terminated` |
| `SIGTERM` to bpd                                     | the `SIGTERM`, passed on                                | `exited` with its code, then `terminated` |
| `disconnect`, or the client going                    | a kill — unless a `terminate`'s grace is running        | `terminated`                              |
| `disconnect` with `terminateDebuggee: false`         | let go, never stopped again, and left to run to its end | `terminated`                              |
| `disconnect` without the field, during a `terminate` | the rest of the `terminate`'s grace                     | `terminated`                              |

the spec's `disconnect`: *"the debug adapter must terminate the debuggee if it
was started with the `launch` request"*, and *"this implicit behavior … can be
overridden with the `terminateDebuggee` argument (which is only supported by a
debug adapter if the corresponding capability `supportTerminateDebuggee` is
true)"*; unsaid, the adapter *"is free to do whatever it thinks is best"*. bpd
advertises `supportTerminateDebuggee` and honours it:

- **`true` ends the program now**, a `terminate` under way or not — it is
    how a client forces the end it asked for gracefully
- **`false` never ends it.** the breakpoints and exception filters are
    cleared, whatever is held is let go, and the session is over for the
    client. bpd stays the program's parent and waits for it, so it is not left
    with nobody to reap it — the agent does not run a program on without a
    debugger — and under `--listen` exits as it does. a signal sent to bpd
    still reaches it
- **unsaid, during a `terminate`**, the program is being ended already, and a
    graceful end is ending it: the grace runs its course. unsaid otherwise, a
    launched program is ended, as the spec asks
- measured in pycharm 263.7649 before this: Stop sends `terminate`, and the
    moment it is answered `disconnect` with `terminateDebuggee: false`, 3 ms
    later. bpd killed the program on that, and its `SIGTERM` handler had 26 ms.
    debugpy 1.8.20 does not advertise the capability, and ended its program
    with `exitCode` 247 on a `disconnect` saying `false`, measured

- **`terminate` is the graceful one.** the spec: *"typically a debug adapter
    implements terminate by sending a software signal which the debuggee
    intercepts in order to clean things up properly before terminating
    itself"*, and `disconnect` with `terminateDebuggee` is the forced one. so
    `terminate` sends a `SIGTERM` and the session goes on — the program's end
    arrives the way any end does, with the code its handler chose. a thread
    held at a stop runs no python, the handler among it, so whatever is held is
    let go. the spec lets a debuggee veto a `terminate`; bpd gives it five
    seconds and then ends it, because a person who pressed Stop is not asking
    to be vetoed, and the intellij platform ends the process itself after
    asking. debugpy does not ask: measured on 1.8.20 against the same
    program, its `terminate` killed it — `exitCode` 247, the handler never run —
    and with `onTerminate: KeyboardInterrupt` in the launch it raised that in
    the program instead, and the `SIGTERM` handler still never ran
- **a program with no handler of its own is ended by the signal**, held or
    not: `SIGTERM`'s default action is the kernel's and runs no python. so
    the letting go can find nothing left to let go, and that is what was
    asked for — `terminate` is answered, then `exited` with `128 + 15` and
    `terminated`, and so is MCP's graceful `terminate`. measured on
    0.0.1-a4 before this: the `terminate` was refused with *"the agent
    disconnected while the engine was waiting for the threads to be
    resumed"*, which the intellij platform shows as an error on every Stop
    at a stop — see
    `a_terminate_answers_for_a_held_program_the_signal_ends_at_once`
- **a handler that runs inside an expression still ends the program.** python
    runs a signal's handler on the main thread wherever that is, and with it held
    at a stop that can be in the middle of an `evaluate` — whose errors are the
    answer to the question and not the program's. measured before this: the
    handler ran, its `sys.exit(4)` became the expression's result, and the
    program was killed five seconds later with 137. an exit or a
    `KeyboardInterrupt` an expression ends in once the program has been asked to
    end is raised again where the program was held, so it is the program's, with
    the code it chose
- **a stop during the grace is let go.** it holds a thread that runs no python,
    and the handler may be what that thread is in, so bpd lets it go rather
    than ending the program with its cleanup undone
- **a client that goes during the grace leaves it running.** it has said how it
    wants the program ended; bpd waits for that end and exits as it does
- **a `SIGTERM` to bpd is passed on.** `by run` starts `bpd dap --listen` as
    its program, so the signal an editor's Stop or a supervisor sends reaches
    bpd and nothing else. measured before this: bpd ended with 143 and the
    program ran on with no parent, its handler never run. `SIGINT`, `SIGHUP`
    and `SIGQUIT` are passed on too, but only when bpd is outside its
    terminal's foreground process group — inside it, the terminal sent the
    program the same one already. a signal bpd was started ignoring stays
    ignored, by bpd and by the program. this is the contract `by run` keeps for
    its own program; the rule is in `crates/bpd/src/signals.rs`, and
    [launching](launching.md#the-signals-that-end-bpd) has all of it. with no
    program running — before there is one, or after it ended — bpd ends on the
    signal, `128 +` its number; a program held at a stop handles it when it is
    let go
- **once.** the Stop of a `by run` session sends both — the signal to the
    process and `terminate` to the adapter — and a program handling the first
    must not be interrupted by the second. whichever arrives first sends the
    `SIGTERM`, and the other finds it sent
- **and bpd exits as the program did**, under `--listen`, once the client
    disconnects or goes after `terminated` — see
    `the_adapters_own_exit_is_the_programs_when_it_stands_in_for_the_program`
- **a program the client's `disconnect` killed has no exit of its own**, so bpd
    exits 0 and sends no `exited`. measured before this: when the kill landed while
    bpd was looking at the program, about one time in thirty, bpd exited 137 and
    the client was sent an `exited` and a second `terminated`. the kill at the end
    of a `terminate`'s grace is still reported as 137, because there the client
    asked how the program ends and stayed to hear it

windows has no signal one process can send another that it may handle and then
end on its own. Ctrl+C and Ctrl+Break reach every process on the console, the
program among them, so bpd leaves them to it and carries on until it has ended;
`terminate` ends the program the way `disconnect` does, and
`supportsTerminateRequest` is not advertised there. none of the windows half
has been run: it is checked to build, and the rest is the reading of the
platform above

### a disconnect answers what it overtook

the reader answering `disconnect` without going through the session is what
makes it answerable at all while a program runs — and it means the answer
**overtakes** every request already queued for the session. the loop serving the
session stops at its next turn, and what was behind the disconnect was never
taken

those used to go away with the process. that is not a small thing on this
protocol: a DAP client holds a future per request, and a stream that ends with
them outstanding is a client completing them with "the connection closed"
instead of with an answer — which, from where it stands, is indistinguishable
from the debugger having died. so every one of them is refused, with why, before
the connection goes. a refusal is an answer: the client learns its request was
received and not acted on

it is the same rule the deferred queue follows. a client is entitled to send
whatever it likes; what it is not entitled to is having it silently disappear.
`crates/bpd_dap/tests/disconnect.rs` holds one request open inside the session,
sends another behind it, disconnects, and checks that both are answered

#### and bpd still goes away, which is what the spec asks for

the question this came from is whether bpd's ending is too abrupt — whether it
should wait for the client to close, or send `exited` before `terminated`. read
rather than guessed at, the spec says no to all of it:

- *"the `disconnect` request asks the debug adapter to disconnect from the
    debuggee (thus ending the debug session) and then to shut down itself (the
    debug adapter)"*. shutting itself down is the adapter's own job, and under
    `by run` bpd **is** `$PYTHON`, so an adapter that lingered waiting to be
    closed is a whole run that lingers
- *"in all situations where a debug adapter wants to end the debug session, a
    `terminated` event must be fired"*, and `exited` is optional and *"returns
    its exit code"*. an ended debuggee has no exit code bpd read, so sending one
    would be inventing the single field that event exists for — the same rule
    `ended.rs` already holds the adapter to

and the intellij notification is not raised by that ending. reading the
platform's own `DapDebugSessionImpl`: its connection monitor shows *"the
connection to the debug adapter closed unexpectedly"* only when the stream ends
while the session state is **not** `Stopped`, and both routes into stopping —
the stop button, and a `terminated` event — set that state before anything else
happens. so a close after a `disconnect` cannot raise it, and what can is the
adapter dying while the platform still believes the session is live. which is
exactly what the `configurationDone` panic above did

### the program's own output

the adapter's stdout **is** the protocol, so the debuggee cannot share it: one
`print` in the middle of a message and every message after it is unreadable. the
program is launched with pipes and each line becomes an `output` event, `stdout`
and `stderr` categorised separately. that is unconditional rather than a thing
`--listen` relaxes — under it stdout carries the line saying where the adapter
bound, and a `print` landing in the middle of *that* is a client that cannot
find the port

a launch that asked for a terminal is the one thing that changes it, and it
changes it by taking the program's output away from `bpd` altogether: there are
no pipes to read, the client owns the stream, and **no** `output` event carries
a line of the program's. what `bpd` says about the program still does

what `bpd` itself has to say goes on the **`console`** category instead, and the
one thing that currently does is a python child the program started. `console`
and not `stdout`, because the program did not write it and a client that showed
it among the program's own output would be putting words in the debuggee's
mouth. it carries no `source` and no `line` either — see
[child processes](subprocesses.md)

## the parity rule, both sided

no capability may exist in one adapter and not the other, and the test of that
arrived with [the MCP adapter](mcp.md): `crates/bpd/tests/parity.rs`

what bites here is the half about DAP. `bpd_dap::reach_of` matches
`bpd_core::Request` with **no catch-all arm**, so a capability added to the core
does not compile until someone says how DAP gets at it, and
`bpd_dap::reach_of_facet` does the same for the capabilities carried *inside* a
request — a front end can implement every variant and still not offer a hit
condition. `crates/bpd_dap/tests/coverage.rs` then drives the adapter through a
whole DAP conversation and asserts that every capability the table claims is
reachable was really asked for, so an entry that reads well and is not true
fails

**one capability is out of DAP's reach**, and it is the hit condition — for the
reason below, which is DAP's rather than bpd's. it is acceptable only because
MCP does carry it: a capability neither front end can reach fails that test
outright

it is one of the two entries in the parity test's hand written list of justified
exceptions, and the other one goes the other way. **a terminal for the debuggee
is out of MCP's reach**: `runInTerminal` works by asking a client that owns a
terminal to make one, and an MCP client is an agent that reads the program's
output out of a tool's answer — there is no terminal in that picture, and a
pseudo-terminal the server opened and called one would be `isatty()` answering
`True` about a thing that is not. the list is short and is meant to stay short;
what it forbids is the gap nobody wrote down

one capability is reachable only as its parts. `Request::Run` is a resume
followed by a wait, and DAP needs those separately: a `continue` has to be
answered before the program stops again. the adapter resumes, answers, and then
waits

### and about what the debugger says

the rule is about both directions, and the other one used to rest on somebody
remembering. `bpd_core::Reporting` has no default bodies, so an implementation
of it has to exist — and an empty one satisfies that. an adapter could take a
logpoint's record, or a forked child sitting there **held**, and drop it

`bpd_dap::carriage_of` is the table for it, matching `bpd_core::Told` with no
catch-all arm like the others. everything DAP says is `Carried::Pushed`,
because DAP has an event stream and a client is not obliged to ask anything
again — a fact kept back for a request that never comes is a fact nobody is
told:

| what the debugger says                            | how a DAP client is told                                       |
| ------------------------------------------------- | -------------------------------------------------------------- |
| a logpoint's record                               | an `output` event on `stdout`, with the source and line        |
| a pause armed while the program ran               | an `output` event on `console`, naming the threads             |
| a child the program started                       | an `output` event on `console`, with no `source` and no `line` |
| a way of starting a child this interpreter hides  | an `output` event on `important`                               |
| a debugged fork joining                           | the `startDebugging` reverse request                           |
| a trace record the ui runtime wrote while watched | a `bpd/recomposition` event, or a `console` line per run       |
| a thread stopping                                 | a `stopped` event                                              |
| the program exiting                               | an `exited` event with the code, then `terminated`             |
| the program ending with threads still held        | an `output` event naming them, then the `stopped` events       |
| the program being over with no exit bpd can read  | `terminated` and deliberately **no** `exited`                  |
| a deadline passing with the program still running | nothing — see below                                            |

**one of them reaches no DAP client at all.** DAP answers a `continue` *before*
the program stops again, so a deadline that passes has nothing outstanding to
be the answer to, and there is no event for "still running" — the client was
told the program was running when its `continue` was answered and has had no
`stopped` since. the adapter's own wait carries a deadline only so one
connection cannot block the other sessions of the same debuggee. it is the sole
entry in the parity test's hand written list for this direction, and it is
acceptable only because MCP, whose control tools return the stop they produced,
has to carry it and does

**saying it is reached is not the same as reaching it.** so the fake session in
`crates/bpd_dap/tests/coverage.rs` says one of everything, the conversation is
run to each of the two ways a program can end, and the test reads the
transcript for what would prove each one arrived. an adapter that emptied one of
those methods passes every other test in the file and fails that one

### seven capabilities are reached through an extension

`Request::RunScript` — [the debug script](scripts.md) — is a capability of the
core, so the parity rule does not let it be an agent's alone. DAP has no request
of its own for a whole investigation and will not grow one, so it is a **custom
request**, which the protocol provides for and which every DAP client can send:

```json
{ "command": "bpd/runScript",
  "arguments": { "threadId": 1, "steps": [ … ], "budget": { … } } }
```

it takes a `threadId` like every other DAP request that is about one thread, and
the whole transcript comes back in the response body. that is the answer rather
than the final state, for the same reason it is for an agent: a client given only
where a script ended cannot tell why. a script that leaves a thread held at a new
stop produces a `stopped` event for it, by the same reconciliation every other
request goes through

`Request::Query` and `Request::Diff` — [the state query](queries.md) — are the
other two, for the same reason. DAP's own way of reading state is the tree walk
above and it keeps it; these are the whole of a stop in one request, and the
difference between two of those answers:

```json
{ "command": "bpd/state",
  "arguments": { "threadId": 1,
                 "query": { "frames": 2, "scopes": ["local"], "source": 2 } } }
{ "command": "bpd/diff", "arguments": { "before": "2:719f…", "after": "3:bf52…" } }
```

`bpd/diff` names no thread and touches no program: both states were read when
they were read. "what changed between these two stops" is a thing a person wants
as much as an agent, and no editor offers it — which is the parity rule earning
its keep rather than being satisfied

`Request::ReplaceCode` — [hot code replacement](hot-code-replacement.md) — is
the fourth. DAP's own `restart` is the opposite thing: it throws the process away
and starts another, and the whole point of a replacement is that the process
stays. it names no thread either, because it is about the process:

```json
{
  "command": "bpd/replaceCode",
  "arguments": { "file": "/srv/app/handlers.py" }
}
```

the whole answer comes back in the response body — an editor given only "yes"
cannot show what is now different about the process, and one given only "no"
cannot show which of the user's edits to undo — and each refusal is additionally
written to the `output` stream, in the `important` category, because the person
who has to change something is looking at the debug console rather than at a
response body

`Request::Recompositions` and `Request::WatchRecompositions` —
[why the ui recomposed](basedpython-ui.md) — are two more, and the second is
the one that comes with an **event**. DAP has nothing about a ui framework's own
record of itself, and an editor is where a person asks why something on screen
changed:

```json
{ "command": "bpd/recompositions", "arguments": {} }
{ "command": "bpd/watchRecompositions", "arguments": { "on": true } }
```

the first answers with the runtime's ring whole in the body, every location in
it mapped to `.by` lines the way a stack frame is, and says on the `important`
category when the ring's edge bit. the second answers `{ "watching": true }` —
before the program has imported the runtime too, because watching is an
interest in records to come, and `{ "watching": false, "pending": true }` before
there is a program at all, when it is held until there is one — and from then on
every record the runtime writes
arrives as a `bpd/recomposition` event carrying
`{ "record": …, "dropped_before": N }` — for a client that named it in
`bpd/understands`, with `dropped_before` the count of records the agent's queue
dropped ahead of this one while nothing read the stream. one that did not is
shown one `console` line per **run** record instead, nothing for a write or a
frame, and a line on `important` whenever `dropped_before` is above zero, the
way `bpd/restarting` narrates for a client that never heard of it

`Request::SetCatchpoints` — [catchpoints](catchpoints.md) — is the seventh.
DAP's breakpoints are places in source, its function breakpoints a call and its
data breakpoints a variable, and a catchpoint is none of them: it is the program
doing something, named by the audit event cpython raises for it. bending one of
those to carry an event's name would be a breakpoint a client draws in a gutter
that is not in any file

```json
{
  "command": "bpd/setCatchpoints",
  "arguments": {
    "catchpoints": [
      {
        "id": 1,
        "event": "open",
        "condition": "str(args[0]).endswith('.json')"
      }
    ]
  }
}
```

answered one entry per catchpoint, each the core's resolution with a
`verified`, a `message` and — when it is refused — a `reason` of `pending` or
`failed`, the words a DAP `Breakpoint` uses. before there is a program each is
`pending` and the set is held, then sent when the program starts, as exception
filters are; one the program refuses is said on the console. the launch
configuration takes the same set as `catchpoints`, for an IDE that cannot get a
request of its own in before `configurationDone` — see
[catchpoints](catchpoints.md#over-dap-in-the-launch). a catch stops with
`reason: "catchpoint"` and no `hitBreakpointIds`, because a catchpoint's id is
not a breakpoint's — and a catchpoint whose condition raised with `exception`,
which `exceptionInfo` answers. either carries `bpdCatchpoints`, the ids of the
catchpoints that made it: every one that matched the event, or the one whose
expression raised. that is the field a client acts on a catchpoint by — removing
it once hit, say — where it would read `hitBreakpointIds` for a breakpoint, and
MCP gives the same ids in the stop's reason. one whose `suspend` is `all` holds the program as
a breakpoint's does. a catch on a thread with no python frame stops with no
stack at all, and a `next` from it is refused. an event a catchpoint names and
bpd did not stop at — a subinterpreter's, or one bpd failed deciding — is said
on `important`, as a blind spot is

nothing advertises any of the seven. DAP has no capability flag for a custom
request, and a client that does not know about one never sends it

### and two extra fields, on requests DAP does have

`evenUnderALiveFrame` on `bpd/replaceCode` is one — it trades the guarantee that
the process never runs two versions of one function for a report of every frame
that will, so it is asked for by name and a value that is not a boolean is
refused rather than read as truthy

the other is `after` on a `setBreakpoints` breakpoint —
[a breakpoint that waits for another one](breakpoints.md#a-breakpoint-that-waits-for-another-one):

```json
{
  "command": "setBreakpoints",
  "arguments": {
    "source": { "path": "/srv/app/handlers.py" },
    "breakpoints": [
      { "line": 12 },
      { "line": 88, "after": { "path": "/srv/app/handlers.py", "line": 12 } }
    ]
  }
}
```

**it names a file and a line rather than an id**, and that is not a style choice.
this adapter mints breakpoint ids and re-mints them on every `setBreakpoints` for
that file, so an id a client read off an earlier response has already gone stale.
a file and a line are what the client actually knows, and they are resolved to
whatever id the predecessor holds at the moment the request is built

a predecessor nothing matches is left unset rather than invented, so the
breakpoint is armed immediately — which is what it would have been had the client
not asked. and because a waiting breakpoint really is bound, it comes back
`verified` with the waiting said in its `message`: an editor that showed it as an
ordinary breakpoint would leave somebody at a line the interpreter is not
watching, having been told it was set

## a session beside the first one ends when the first does

every connection after the first is a session of the same debuggee, on a thread
of its own, and all of them go when the first client does — a session nothing
can reach is a program nobody can resume

`shutdown` is what ends the read those threads are blocked in, and **on windows
it does not wake one**. the first client would disconnect, `bpd dap` would shut
every extra connection down, and the threads serving them stayed in a read that
never returned: the adapter never exited. measured on every windows job, where
the suite's watchdog killed it and reported the exit code a kill produces —
`1`, with nothing on stderr, which is why it took three runs to find

so a later connection's socket carries a read timeout, and its reader answers a
timeout by looking at whether the session is over: while it is not, the read is
retried and nothing is lost, because a timeout takes nothing off the stream.
once it is, the reader reports the end of the stream, which is what the wire
already treats as a session ending cleanly. it is **not** a deadline on the
session — a connection with something to say is answered the moment it says it

a client that has stopped **reading** is the same trouble the other way round:
the thread writing to it is blocked once the buffers between them are full, and
on windows no `shutdown` wakes that either. so an answer is written only while
there is room for it, and a client that has read nothing for a second after the
session ended is cut

## what is not built

- **an `attach` to a program whose interpreter bpd carries no agent for** —
    see [attaching](attach.md#what-is-not-built)
- **variable paging**. `start`, `count` and `filter` are refused rather than
    ignored: a value is read with a stated bound on how many children come back,
    and the answer says when the bound bit
- **`restart`**, **function breakpoints**, **goto**,
    **step back**, and **`setExpression`**

the vs code extension is **driven in the editor it is for**. its schema is
pinned to `bpd_dap::Configuration` by a test that fails if either side moves,
and `editors/vscode/test/` downloads a real vs code and starts a real session
through it — a breakpoint hit, the stack and a local read, a resume that ends
with the program's own exit. what that still leaves uncovered is on
[that page](vscode.md), and it is a shorter list than it was
