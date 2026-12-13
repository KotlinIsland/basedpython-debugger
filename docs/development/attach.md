# attaching to a running program

**bpd debugs a python program it did not start, through PEP 768, and gives it
back running.** nothing else gets in: no ptrace, no `gdb`, no signal handler,
and no fallback to any of them. an interpreter that cannot be reached that way
is refused, with what stood in the way

```sh
bpd attach 4242
```

says where every thread of pid 4242 is and lets it go. the same attach is
`attach` with `processId` in DAP and the `attach` tool in MCP, and there it is a
session like a launched one: breakpoints, stops, stacks, values, steps

## what it needs

- **cpython 3.14 or newer in the target.** PEP 768 does not exist before it. a
    3.13 program is refused naming its version and the minimum. an older one has
    no debug offsets for bpd to read a version from, so it is refused as not a
    python process bpd can attach to, naming what was looked in — which is what
    the code says, and was not run against one
- **remote debugging left on in the target.** a program started with
    `PYTHON_DISABLE_REMOTE_DEBUG` set, or with `-X disable-remote-debug`, or an
    interpreter built `--without-remote-debug`, refuses every debugger. the option
    is spelt with hyphens: `-X disable_remote_debug` does nothing, measured, and
    the refusal says so
- **the same user.** the agent bpd loads into the program and the file that
    hands it the session's token are readable by their owner and nobody else, so a
    program of another user is refused naming both uids
- **an agent built for the program's interpreter.** the agent is a cpython
    extension and is not abi3, so one build loads into one release and build
    configuration. a launch hands any build to the interpreter it starts and lets
    the import refuse a mismatch; an attach cannot, because an extension built for
    another abi can crash somebody's running program in its init function before
    any check of its own runs. so every agent is **stamped** with the tag it was
    built for, and bpd loads only one whose stamp is the target's tag
- **on macos, a bpd signed with `com.apple.security.cs.debugger`.** see
    [below](#macos)
- **on linux, permission to read and write the program's memory.** see
    [below](#linux)

`bpd doctor <python>` says whether an interpreter has the api and whether this
bpd can attach here at all, and says "attaching to an already running process is
available" only when both are true

## how it gets in

PEP 768 is a protocol between two processes, and bpd speaks it in rust rather
than calling `sys.remote_exec`. the python api needs the **calling** interpreter
to match the target's minor version, which would mean finding a matching python
to start a debug session with; the protocol has no such requirement, so bpd
needs no python of its own

1. the target's `PyRuntime` section is found in its memory — on linux every
    file it maps whose name says `python`, its ELF section `.PyRuntime`; on macos
    every image whose name says `python` or `Python`, its `__DATA,PyRuntime`
2. the table cpython writes at the start of it, `_Py_DebugOffsets`, is read: its
    cookie, the version and whether the build is free-threaded, and where the
    fields bpd writes are. those fields move between minor versions — 3.15
    inserted fields that put them elsewhere — so bpd carries the layout of each
    final release it knows, 3.14 and 3.15, refuses a minor it does not know and a
    pre-release, and checks every offset it reads against the size of the
    structure it is an offset into before writing anything. a table that fails
    that is a bug in bpd, said as one, with nothing written
3. the main thread's state is found, and remote debugging is checked to be on in
    the interpreter's config
4. the agent is staged, a listener is bound, and two files are written, `0600`
    in a `0700` directory of the user's cache: the **handoff**, naming the
    endpoint and the token, and the **script**. neither is on a command line or in
    an environment
5. the script's path goes into the main thread's state, the pending flag after
    it, and the bit in its eval breaker that makes the interpreter look — the same
    three writes `sys.remote_exec` makes, in the same order, and nothing else

the interpreter runs the script on the **main thread**, at the next point it
checks its eval breaker, and only there. a main thread inside a long C call
reaches that point when the call returns: measured, 5.5 s behind a
`time.sleep(6)` and 0.14 s for a busy loop. bpd waits 30 s and then takes the
request back — pending set to 0 again — and says the main thread did not run
python, rather than leaving a request that would fire whenever it next does

the script is a few lines, generated like the `-c` bootstrap a launch enters
through. it loads the staged agent by its path, checks that a `bpd_agent` the
program already holds is that same file, and calls it with the handoff's path. an
exception is written to a third file bpd reads, rather than printed on the
program's stderr. the agent reads and deletes the handoff before anything else,
claims `sys.monitoring`'s debugger tool id, connects, arms, takes the census
below, and says it has arrived. bpd deletes what is left once it has

## it arrives running

the program is **not stopped**. it was running before bpd arrived and goes on
running: a session begins with nothing held, and a stop is a breakpoint, an
exception breakpoint or a pause, exactly as in a launched program that is
running. holding it on arrival would stop a program somebody is using at a
place nobody chose — wherever the main thread happened to check its eval
breaker, which is not a place a person can read anything from. a DAP `attach`
with `stopOnEntry` is refused for that reason

running while it is configured means a breakpoint can be hit **before** the
client has said it is done configuring — the program calls the function the
moment the breakpoint is on it, and the stop can arrive on the way to the answer
that set it. a DAP session announces it when the client sends
`configurationDone`, and an MCP answer lists it under `held`. measured: before
the DAP adapter did that, the real attach test failed about one run in seven,
the breakpoint verified and the thread held at it and the editor never told.
`crates/bpd_dap/tests/attached.rs` makes that interleaving the only one

## breakpoints in code that loaded before bpd

a launched program is watched from its first statement, so every code object it
ever runs is seen as it starts, and binding a breakpoint walks the file's code
from its module downwards. a program bpd attached to ran its imports before bpd
was there: the modules' code objects are gone, and what is left of each file is
the functions, classes and frames the program still holds

so at arrival the agent takes a **census** of the code the program holds: every
function, generator, coroutine and async generator the collector tracks, and
every frame of every thread. not code objects themselves, because a gil build's
collector tracks none of them and a free-threaded one tracks many — measured, 0
of 6163 objects against 773 of 6725 — and the two builds must not answer
differently. it took under a millisecond for 724 code objects

for a file the census found, a breakpoint is bound against the file **compiled
the way the import system compiles it** — the bytes on disk,
`compile(source, filename, "exec", dont_inherit=True, optimize=-1)` — and that
structure is believed only where it **is** the program's: every live code object
of the file has to equal one the compile produced. measured, on 3.14, 3.14t and
3.15, a function that had been imported, called and instrumented equals its
freshly compiled twin. then

- a line in a function the program holds binds, and fires — including a function
    a thread is **already inside** and will never call again, because PEP 669's
    local events take effect in frames already executing, measured on both builds
- a line held only by code that ran before bpd attached — a module body, a class
    body — is refused as `RanBeforeAttach`: nothing holds that code, and no thread
    will run the line unless the module is imported again. the breakpoint stays,
    and binds if it is. a module body a thread is still running, the main script's
    loop, is held by its frame and binds
- a file whose live code is not what it compiles to now — edited since the
    program loaded it — is refused as `ChangedSinceLoaded`, naming the function
    that disagrees. which code a line of it is in cannot be known, and a
    breakpoint bound by guesswork is the one thing bpd does not ship
- a file that cannot be read or compiled is refused as `NotReadable`, with why

a file the census did not find is one the program had not imported, and is
treated as in a launch: the breakpoint waits, and binds when it is

## threads, and free-threaded builds

every thread the program has is a thread of the session from the start: the
census reads every thread's frames, the thread list is the program's, and a
breakpoint fires on whichever thread reaches it. the engine and the agent are
the same as a launch's, so a free-threaded program is attached to the way a gil
one is — the layout is the same table, read the same way, and the CI matrix
runs every test here on 3.14t and 3.15t

## giving it back

`bpd attach` gives the program back once it has said where its threads are. a
DAP `disconnect` of a session that began with `attach` gives it back unless it
says `terminateDebuggee: true`, which is answered with why bpd did not end it —
it did not start the program and is not its parent — and the program is given
back all the same. the MCP `detach` tool does it by name, and `terminate` is
refused for the same reason. a
program bpd attached to whose bpd goes away — killed, or a client that hung up —
is given back too: it was not bpd's to end, and the agent will not end it
because bpd went away

giving back, in this order:

1. every setting is put back to a fresh session's: no breakpoint, no exception
    breakpoint, no catchpoint, no data breakpoint, no recording, no watch, no
    pause, no child debugging. nothing new can stop, and a thread on its way into
    a stop goes on as though nothing had stopped it. a catchpoint left armed was
    measured killing the program it was given back with: the next `open` raised
    `ValueError: tool 0 is not in use` out of the audit hook
2. every held thread is let go
3. bpd waits for every thread that is inside one of its callbacks to leave it.
    a thread let go from a stop puts the instrumentation back on its way out, and
    one that did that after the tool id was freed would have cpython raise
    `ValueError: tool 0 is not in use` **into the program**, at the line it was
    on — measured, the first time an editor disconnected with a thread held.
    the audit hook's catches and the dict watcher are counted as callbacks too,
    since a catch is a stop and a write arms its landing through
    `sys.monitoring`. a callback that begins once the give back has is told so
    on entry and returns at once. a thread still inside one after 10 s is said, and the tool id is
    left held rather than freed under it
4. every code object's events come off, the callbacks are unregistered, and the
    tool id is freed

what stays is what cpython cannot take back: `bpd_agent` in `sys.modules`,
because an extension cannot be unloaded, and the audit hook and fork handlers
that watch for children, which return at once with no session. a second attach
reuses all three, and works: the tests attach to one program twice, and once
more after a client hung up

one bpd at a time. an attach to a program a bpd session already holds is
refused by the agent, as is one to a program whose tool id something else holds,
naming it

## macos

macos gives a task port for another process — which reading and writing its
memory needs — only to a caller entitled to one. `sys.remote_exec` on 3.14 says
it needs root or `com.apple.system-task-ports`; it does not. measured on macos
26.5.2 with SIP on and developer mode off, as a normal user: a caller ad-hoc
signed with `com.apple.security.cs.debugger` gets the port of a process that is
not its child, with no prompt, on 3.14, 3.14t and 3.15, and one without it gets
`KERN_FAILURE`

so the `bpd` that attaches carries that entitlement, from
`crates/bpd/debugger.entitlements`.
the release signs the binary with it before the wheel is assembled, and then
attaches to a program through the installed wheel — `scripts/build_release.sh`
— so a release whose binary lost it does not ship. the test suite signs a copy
of the binary cargo built beside it, `bpd-entitled`, and attaches with that —
`bpd_test::attach` — so nothing depends on somebody running `codesign` by hand.
a bpd built from source and not signed is refused, naming the entitlement and
the command that signs it:

```text
codesign --force --sign - --entitlements crates/bpd/debugger.entitlements target/debug/bpd
```

**a program signed with the hardened runtime and without
`com.apple.security.get-task-allow` refuses every debugger, entitled or not.**
measured on a copy of uv's 3.14 re-signed that way: refused, and the same copy
re-signed with `get-task-allow` as well was attached to. bpd reads the target's
code signing flags and says which it is, pointing at an interpreter that is not
hardened or at launching the program under bpd. the python.org installer's
interpreter is signed that way; it was not installed here, so it is the
synthetic copy that was measured, not python.org's own

**not measured: a user outside the `_developer` group.** every measurement here
was as a user in it, which is the default for the first account on a mac. the
entitlement is what the kernel checks, and whether a user outside that group is
asked to authorise it is not known — creating an account to find out was not
possible here. a refusal there is the task port refusal, with the
`task_for_pid` result in it

## linux

reading and writing another process's memory is allowed when bpd could ptrace
it: the same user, a target that has not made itself non-dumpable — or
`CAP_SYS_PTRACE` — and whatever yama allows. measured in docker on linux 7.0,
with the `python:3.14` image and `sys.remote_exec`, which makes the calls bpd
makes: same uid and a dumpable target attached with no capability; another uid, or `prctl(PR_SET_DUMPABLE, 0)`, needed
`CAP_SYS_PTRACE`; docker's default seccomp profile changed nothing. that image
keeps `PyRuntime` in `libpython3.14.so.1.0` rather than the executable, so the
search goes on past an executable with no such section

yama was not in that kernel, and is on the CI runners, with `ptrace_scope` 1:
only a descendant of bpd, or a program that has named bpd — or anyone — with
`prctl(PR_SET_PTRACER, …)`, unless bpd has `CAP_SYS_PTRACE`. bpd is never the
ancestor of a program it attaches to, so on such a machine a program meant to
be attached to opts in, or bpd runs with the capability. the refusal names the
scope, both remedies and the capability; scope 2 needs the capability, and
scope 3 allows nobody until a reboot, which `bpd doctor` says before any
process is named. the tests opt their targets in, and one does not, so the
refusal is what CI exercises. bpd's own linux half has run in CI and not on
the machine it was written on, which had no linux toolchain

## windows

not built. `bpd attach` on windows is refused naming the platforms it is built
for, and `bpd doctor` says so. nothing about PEP 768 is different there, but
nothing of it has been measured, and a debugger does not ship what it has not
measured

## every refusal

each is decided before the first write, or — for the ones after it — the
request is taken back where it can be and said where it cannot

| refused because                                     | it says                                                                                          |
| --------------------------------------------------- | ------------------------------------------------------------------------------------------------ |
| the platform is not linux or macos                  | attaching is built and verified on linux and macos only, and this is …                           |
| there is no such process                            | there is no process with pid …                                                                   |
| macos, this bpd lacks the entitlement               | macos refused bpd a task port … is not signed with `com.apple.security.cs.debugger` … `codesign` |
| macos, the target is hardened                       | … signed with the hardened runtime and without `com.apple.security.get-task-allow` …             |
| macos, any other task port refusal                  | macos refused bpd a task port for pid …: `task_for_pid` returned …                               |
| linux, no permission                                | linux refused bpd access to pid …, naming the call, the error, yama's scope and the remedy       |
| another user's program                              | pid … runs as uid … and bpd as uid …                                                             |
| nothing in it is python                             | pid … is not a python process: … what was looked in                                              |
| older than 3.14                                     | pid … runs python 3.13.…, and attaching to a running process needs 3.14 or newer                 |
| a pre-release                                       | … a pre-release … bpd knows the final layouts only                                               |
| a minor bpd has no layout for                       | … knows where PEP 768's fields are for python 3.14 and 3.15 only                                 |
| the layout bpd has is wrong for it                  | … `_Py_DebugOffsets.…` reads …, which cannot be right … this is a bug in bpd                     |
| remote debugging is off                             | pid … has remote debugging switched off … both switches, and the hyphen                          |
| it is starting or ending                            | pid … has no main thread state                                                                   |
| no agent stamped for its tag                        | bpd carries no agent for python …, which needs the build tagged `…` … `cargo build -p bpd_agent` |
| the cache path is too long for cpython's buffer     | the attach script would be `…`, which is … bytes … set `XDG_CACHE_HOME` to a shorter directory   |
| a write or a read failed                            | bpd could not write the … into pid …: …                                                          |
| the main thread ran no python for 30 s              | the main thread of pid … did not run python for 30s … the request was taken back                 |
| the main thread took it the moment bpd took it back | … the script it will run has been deleted …                                                      |
| the agent refused, in the program                   | bpd's agent could not start in pid …: … — a tool id held, a session already open                 |
| the script started and said nothing                 | pid … started bpd's attach script and neither connected nor said why within 30s                  |
| it ended while bpd was attaching                    | pid … ended while bpd was attaching to it                                                        |

## the tests

`crates/bpd/tests/attach.rs` drives `bpd attach` against programs the test
started: where every thread is and a give back, twice; every interpreter older
than 3.14; both switches that turn remote debugging off, and the spelling that
does not; a process that is not python; a pid with no process; a tool id
something else holds; an interpreter bpd carries no agent for; on macos the
unsigned bpd and the hardened interpreter; on linux the program that did not opt
in. `crates/bpd/tests/mcp.rs` attaches over MCP: a breakpoint in a function
imported before bpd arrived binds and fires, a module body's line is refused, a
value is read and evaluated, the program runs on, is detached and attached to
again; a catchpoint and a data breakpoint left set by one session, which the
program survives being given back with and the next session is not held by;
and a function a thread is already inside, the main script's running
loop, an edited file, a second attach while one holds it, a `terminate` refused
and a client that hangs up. `crates/bpd/tests/dap.rs` attaches with
`processId`, stops, reads a stack with no frame of bpd's in it, and disconnects
with the thread held — the test that found the tool id freed under a callback.
on a run whose agent is for 3.13 each of them proves the refusal instead

## what is not built

- **holding the program on arrival**, above
- **attaching to a program whose interpreter bpd carries no agent for**. there
    is no way to load an extension built for another abi without risking the
    program, so this is refused rather than tried
- **the program's output.** it goes where it went before bpd arrived: bpd is
    not its parent and holds none of its streams. DAP sends no `output` events for
    it and the MCP answers carry none
- **an attach configuration in the vscode and intellij plugins.** both speak to
    `bpd dap`, which takes `processId`; neither offers a picker for one yet
