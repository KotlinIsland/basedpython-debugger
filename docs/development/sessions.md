# sessions

a **session** is one control connection, to one agent, in one debugged process.
a debuggee can hold more than one of them, and an ordinary one holds one. this
page is about how they are named and how a request says which it is for

## why an id exists at all

every id that names something inside a debuggee is minted by the **agent** and
counts from one:

- a stop's number, `Stop::stop`
- `FrameId::stop`, which is that number plus a depth
- `SnapshotId::stop`, the same

an agent cannot see another agent, so two of them give the number 1 to two
different stops — and every id built on it inherits the collision. a second
debuggee therefore cannot be added by holding two of anything: it needs a name
for *which* debuggee, and the name has to come from something that can see both

that is the engine. `bpd_core::SessionId` is minted there, once per attached
agent, and it is what makes the pair `(session, stop)` unique

## a stop is named where it arrives, not where it is made

what crosses the control connection is `bpd_core::Reported` — everything about a
stop the **debuggee** can know, which is all of a `Stop` but the session. the
engine turns one into a `Stop` with `Reported::in_session`, on the connection it
arrived on

it is done that way rather than by telling the agent its own id, and the reason
is not tidiness:

- the connection is the only unforgeable evidence of which session a report
    belongs to. an agent that echoed an id back would be a second source of
    truth for it, and a debugger with two sources of truth for "which program is
    this" has a way to report one program's state as another's
- there is no session-shaped hole in the agent. nothing in the debuggee needs to
    know what the engine calls it, and a value carried through a process that
    never reads it is a value that can go stale without anything noticing

so a `Stop` that nothing named cannot be constructed: the field has no default
and `in_session` is the only way to get one

## what a request that names no session means

`bpd_core::Addressed` is a request and the session it is for. naming none is the
ordinary case, and the rule for it is `bpd_core::only_session`, beside
`only_stop` and for the same reason — every front end has to apply it, and two
of them applying their own would make the same call mean two things

| what is open  | what a request naming none does               |
| ------------- | --------------------------------------------- |
| one session   | it is answered by that session                |
| more than one | it is **refused**, and the refusal lists them |

that is `only_stop`'s rule one level up: refuse rather than pick. today only the
first row can happen, and the second is written and tested rather than left to
be decided by whoever adds the second session — a debugger that answered from
whichever session came first would be reporting one program's state as
another's, and it would be doing it silently

an id that names no open session is refused as well, with what was asked for and
what is held. it means a session that has ended or one this engine never minted,
and resolving it to the nearest one would be the same wrong answer by a
different route. this is the rule
`a_frame_id_from_a_stop_that_has_ended_is_refused` already applies to frames

## how a front end addresses one

`Addressed::of` is the rule, in the core, and both adapters address with it —
bar DAP's own wait loop, which names none directly because a wait is about the
program and cannot be about a stop:

- a request that is **about a stop** goes to the session that stop was reported
    from. the stop carries it, which is the whole of why it does
- a request that is about the **program** — the breakpoint set, a run, a pause,
    the thread census — names no session, and the only-session rule answers it
- a stop number the front end has not been told about, or one that two sessions
    both hold, names no session either. the number does not identify one, and
    naming none is what makes the engine refuse rather than the adapter guess

neither protocol has a field for a session id, and the two reach a second
session by opposite routes — which is what `Facet::Session` in the parity table
is about:

- a **DAP** session *is* the connection, so a client never writes one. the
    spec's answer to a second debuggee is the `startDebugging` reverse request:
    the adapter asks the client to start a second session, and the configuration
    it hands over carries the session id in a field of bpd's own. the client
    sends it straight back on its `attach`, and from then on that connection
    *is* that session — a request of its that names none means it, rather than
    "whichever there is". `Reach::OnItsOwn`
- an **MCP** tool takes one as an argument, because MCP has no push. `sessions`
    lists them, and every tool that is about a program **requires** its
    `session` — MCP's 2026-07-28 revision keeps no state a request does not
    name, and a stop number is unique in one session and no further.
    `Reach::Direct`

that is a **push** and a **pull** for the same capability, and it is the shape
the two protocols have rather than a difference in what an agent and a person
can do. `crates/bpd_dap/tests/coverage.rs` and
`crates/bpd_mcp/tests/coverage.rs` each drive their adapter through a whole
conversation and assert that a request really was addressed to the session its
stop came from, and that nothing was ever addressed anywhere else

### what a client is given to name one by

a `SessionId` is a number, unique in the process that minted it. a client that
outlives that process — one that restarts a server that died, or an editor
fronting several — would hold two firsts, so what it is given is a **handle**:
`SessionId::handle`, the number after this process's random instance, like
`3f9a0c12-1`. `SessionId::from_handle` reads one back and refuses, by name, a
handle another process minted; whether the session it names is still open is
`only_session`'s to say. a `SessionId`'s `Display` is its handle, so every
refusal that names a session names it in the form a client passes back

both front ends take it in that form and no other: MCP's `session` argument,
and the `bpdSession` a DAP `startDebugging` configuration carries and its
`attach` sends back. the CLI shows it and takes none, since nothing on a
command line names a session

the instance is drawn once per process from the operating system's randomness,
not taken from the pid, which an operating system hands out again. it is not a
secret and grants nothing — the listener's token is what admits a connection

### a stop says which session it is of

on MCP every rendered stop carries `session`, and it is not decoration: two
agents both count their stops from one, so a number alone stops naming one thing
the moment a program has forked into a debugged child. so a call names its
`session`, and the stop it is about is looked for among that session's own: a
number the named session does not hold is **refused** naming the session, and
never read as another session's stop with the same number. the stop was named by
the connection it arrived on, which is what lets a number be checked against the
session it is of

### one session, two front ends

a session belongs to the engine and not to a connection, so an agent can be on
the one an editor opened: an MCP connection to the port the editor's `bpd dap`
listens on reaches the same `Debuggee`, and `sessions` there lists its sessions
by the same handles. `crates/bpd/src/joined.rs` is where the two meet, and
[the MCP adapter](mcp.md#joined-to-the-session-an-editor-is-running) says how a
connection is made, what each front end is told of the other, and what is refused

the two take turns with the engine, in the order they asked. what a joined agent asks
that can run the program's code — a variable, an expression, a state query — is
asked **aside**: the turn is given up while the answer is outstanding, so an agent's
expression never stands between the editor and the rest of the program. an answer
to something nobody asked is an error of the session it arrived on, and the other
sessions of the debuggee go on. a held
thread takes one such question at a time, and the next is refused saying what it
is still answering. it is not so the other way round: the editor's adapter waits
for the editor's own expression, and a call here waits for its turn meanwhile

a handle names the process that minted it, so a client with several `bpd dap`
processes — an IDE with several programs running — sends each call to the one
whose `sessions` lists its handle. sent to another, it is refused by name

## a second session

the listener a debuggee attached on is **kept open** for the life of that
debuggee. an agent that connects to it and presents that debuggee's session
token becomes a second session of the same `Debuggee`, with its own breakpoint
set, its own stop numbering and its own held threads

what produces one is a **debugged child**, and there are two shapes of that. a
**forked** child inherits the endpoint and the token in memory, gives the
connection it inherited up, and opens one of its own. a child that was
**`exec`'d** is a fresh interpreter, so it reads them out of the environment
instead — the same listener, and a token of its own that is not the session's.
see [child processes](subprocesses.md)

either way it arrives **held**, so a front end that never learned of it would
have a stopped program it cannot reach — which is why the engine reports it as it
happens, through `Reporting::attached`, rather than leaving it to be discovered

the listener therefore accepts **two** tokens: the session's, which only a fork
can be holding because it never stays in the environment, and the child's, which
is in the environment for as long as child debugging is on. what a connection
becomes is the same either way, and neither is a way into a session that already
exists

what a connection arriving there is treated as is decided by the token and by
nothing else. any local process can open a socket to a loopback port; one that
cannot answer the handshake is closed and is not counted, and the session it
interrupted carries on. it is not reported, because a peer that said nothing has
said nothing *about the program* — and the handshake is given a short deadline of
its own so that a peer which connects and stays silent cannot hold up the wait it
arrived in

the wait is what watches the door. a session spends almost all of its time
waiting for its program, so the wait polls the connection **and** the listener
rather than blocking on the connection alone. the other sessions' connections
are deliberately not read during it: a wait is addressed to one session, a stop
that arrived on another has nowhere in the answer to go, and unread bytes stay
in the kernel until a wait addressed to that session reads them

### a program bpd did not start

the second session is over a process bpd is not the parent of, and two things
follow that a front end has to be told rather than left to assume:

- **its exit is not bpd's to read.** bpd cannot reap it and never learns its
    status. the connection closing is the whole of what bpd observes, so the
    outcome is `Running::Ended` — the program is over, and there is no number.
    MCP renders it as `"outcome": "ended"` with no `exit_code` field at all, and
    DAP as `terminated` with **no** `exited`, because DAP's `exited` event
    carries an `exitCode` and there is none. a zero there would be the adapter
    inventing the one field the event is for
- **it cannot be terminated.** ending a debuggee is signalling the child bpd
    holds; there is no child. `terminate` is refused **by name**, because a
    `terminate` that quietly did nothing is one a client reads as a program that
    has been ended

## how a session ends, and how windows says it

a session ends when the control connection ends **between frames**. that is the
one shutdown that is not an error: a frame that stops half way is a peer that
died, and it is reported as a truncation rather than as an end

unix and windows say the same thing differently. a process that exits leaves its
sockets closed on unix, so the reader sees `Ok(0)`; on windows it leaves them
**reset**, so the reader sees `ECONNRESET`. read as an io failure, that turned
every windows session into

```text
error: the control connection to the agent failed
  caused by: the control connection failed
  caused by: An existing connection was forcibly closed by the remote host. (os error 10054)
```

after the program had run to the end and printed everything it was going to
print — measured on every windows job in ci, the first time the agent had ever
been built for that platform

so a reset is the peer being gone, and it is answered where it happened rather
than by its errno: the end of the stream between frames, a truncation part way
through one. `a_peer_that_reset_between_frames_is_the_end_of_the_stream` and
`a_peer_that_reset_inside_a_frame_is_a_truncation` hold both halves, so a
debuggee that really did die mid-frame is not quietly turned into a clean exit

### a reset throws away what was not read

a reset does more than say the peer is gone. windows **discards** whatever the
receiving end has not read yet, so a debuggee that exited while the engine was
behind lost the tail of what it said — measured in ci with a program that
floods the trace stream while its client is idle, as a stream that stopped part
way through a frame, and as one that ended cleanly with 120 of its 40000
records neither forwarded nor counted as dropped. unix closes the socket
instead, and a close leaves everything already sent readable up to the end

so on windows the two sides end the connection in order before the process may
exit. once the interpreter has finalized — from `Py_AtExit`, after every
`atexit` handler and every thread that could still reach a breakpoint — the
agent shuts down its sending half, which puts the end of the stream **after**
everything already written, and waits. the engine shuts down its own sending
half the moment it reads that end, whichever platform it is on, and the agent's
reader seeing it is what lets the process go. by then the engine has read
everything, and the reset the exit sends discards nothing

what waits is the exit, for the engine's next read — the wait the trace stream
already makes for a client that is not reading. the engine hangs up inside
`next_event`, which is the only way any caller reaches the wait for the child's
exit status, so the two can never be waiting on each other, and an engine that
has gone ends the wait with its own end or a reset

## what is not built

- **a debuggee cannot be added by hand.** there is no command that has a process
    of your choosing open a session on another debuggee's listener; what does it
    is the agent inside a debugged child, and `crates/bpd_engine/tests/sessions.rs`
    does it directly against the engine
