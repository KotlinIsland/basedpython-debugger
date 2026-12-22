# what bpd costs

`README.md` used to say that a line with no breakpoint on it costs nothing,
because the location is `DISABLE`d the first time it is seen. that was an
argument from architecture with no number behind it, which by this project's own
rules is a claim that should not have been made

`crates/bpd/benches/overhead.rs` is the number. this page is what it said, and
not all of it agreed with the pages it was written to check

## what is measured

seven programs, chosen to be the **worst** cases for this design rather than the
best. they live in `crates/bpd/benches/workloads/`:

| workload  | what it is for                                                                                                    |
| --------- | ----------------------------------------------------------------------------------------------------------------- |
| `startup` | a program that does nothing, so what is left is the cost of attaching                                             |
| `lines`   | six lines of a loop body run three million times — eighteen million `LINE` locations                              |
| `calls`   | ten million python calls across three functions — the worst case for the global `PY_START`                        |
| `imports` | fifty-odd stdlib packages — thousands of code objects, each seen once                                             |
| `mixed`   | a log parsed with a regex, grouped, summarised, hashed — ordinary python, most of its time inside C               |
| `writes`  | a dict written a million times — the worst case for a dict watcher, and the `watch` group's alone                 |
| `reads`   | an attribute read a million times — the worst case for an attribute breakpoint, and the `attribute` group's alone |

the first five are each run three ways — bare, under `bpd`, and under debugpy — and `lines` is
run twice more under each debugger, once with a breakpoint that is hit fifty
times and once with a breakpoint on a line the program never reaches. both
debuggers are driven through **DAP**, by the same client, so what is compared
includes each one's own front end rather than only its event path

three groups come out of it:

- **session** — wall clock for the whole thing: spawn, attach, the program, the
    disconnect. what somebody waits for
- **run** — the program's own clock over its own work, printed by the program
    and read back off whichever channel the debugger gives its stdout. the fixed
    cost of starting a session lands outside this, so it is the number the claim
    about a *line* is a claim about
- **attach** — where `bpd`'s fixed cost goes

and one more that is the `session` group's `startup` rows, `bare` and `bpd`,
again:

- **start** — the same two rows where debugpy is not needed, since `session`
    refuses to run without it. it is what a change to the way to a program's
    first line is measured with, on any machine, rather than said

nothing takes a debugger's word for anything. every workload's exit code is the
answer it computed, and the benchmark asserts it is zero; the breakpoint rows
assert the breakpoint bound, bound to the line asked for, and was hit exactly as
often as the program reaches it. a debugger whose breakpoint silently failed to
bind would otherwise post the best number on the page

## the machine

|             |                                                         |
| ----------- | ------------------------------------------------------- |
| cpu         | apple M4 Max — 12 performance cores, 4 efficiency cores |
| memory      | 128 GiB                                                 |
| os          | macOS 26.5.2 (25F84), arm64                             |
| interpreter | cpython 3.14.7                                          |
| debugpy     | 1.8.21                                                  |
| rust        | 1.97.0, `--release`                                     |

every figure is the **median of ten runs**, with the smallest and largest of the
ten in brackets — ten whole processes, not ten iterations inside one, because
what is being measured takes hundreds of milliseconds and the variation that
matters in a process-level measurement is between processes

**two machine states, and the page says which is which.** the first set of these
figures was taken on an otherwise idle machine. the staging change described in
[launching](launching.md) was measured afterwards on the same machine, and it
was **not** idle — other builds ran throughout, at a load average between 20 and
90 on sixteen cores. so rather than read one row off a quiet run against another
off a busy one, the `session` and `attach` tables were **re-measured whole**
under those conditions, and the bare and debugpy columns are the calibration:
`startup` bare is 17 ms in that table against 11 ms on the idle run, and every
row in it pays the same tax

the `run` tables below are the idle machine's and were not re-measured. they are
the program's own clock over its own work, which the fixed cost of starting a
session lands outside of, so where the agent is staged cannot reach them. that
is an argument rather than a measurement, and it is written here as one

**these are one machine's numbers.** nobody has run this on linux or windows,
and the largest single component of the fixed cost below is a macOS behaviour

to reproduce:

```sh
cargo build --release -p bpd_agent
BPD_BENCH_DEBUGPY=/path/to/venv/bin/python cargo bench --bench overhead
```

and the `start` group alone, with no debugpy anywhere, to compare two trees'
way to the first line — each with its own release agent built first, since the
benchmark stages whatever `target/release` holds and does not build it:

```sh
cargo build --release -p bpd_agent
cargo bench --bench overhead -- start
```

the benchmark stops with debugpy's refusal at the `session` group after it,
once the `start` figures are written

## the whole session, in milliseconds

on the busy machine — read a `bpd` figure against the `bare` one beside it:

| workload  | bare          | bpd           | debugpy          |
| --------- | ------------- | ------------- | ---------------- |
| `startup` | 17 (16–19)    | 74 (66–84)    | 1091 (1050–1137) |
| `lines`   | 181 (180–183) | 215 (214–216) | 1025 (1020–1032) |
| `calls`   | 230 (227–232) | 269 (263–279) | 1258 (1246–1272) |
| `imports` | 83 (76–90)    | 101 (100–103) | 1057 (1043–1071) |
| `mixed`   | 278 (276–281) | 326 (312–343) | 1256 (1240–1277) |

and `lines` again, with one breakpoint in the function the loop is in:

|                 | bpd           | debugpy             |
| --------------- | ------------- | ------------------- |
| hit fifty times | 230 (229–232) | 12984 (11646–14850) |
| never hit       | 219 (218–221) | 12033 (11691–12607) |

the `bpd` column was 163, 354, 403, 204 and 429 before the agent was staged into
a cache, on the idle machine where `bare` was 11, 178, 228, 62 and 264. the
attach table below is where that went

## the program's own run, in milliseconds

the idle machine's, and not re-measured — see [the machine](#the-machine):

| workload  | bare          | bpd           | debugpy       |
| --------- | ------------- | ------------- | ------------- |
| `lines`   | 164 (162–165) | 165 (163–168) | 167 (166–168) |
| `calls`   | 216 (213–255) | 214 (213–216) | 215 (213–219) |
| `imports` | 43 (43–44)    | 40 (39–42)    | 18 (18–21)    |
| `mixed`   | 250 (248–257) | 252 (247–254) | 251 (249–258) |

| `lines`, with one breakpoint | bpd           | debugpy             |
| ---------------------------- | ------------- | ------------------- |
| hit fifty times              | 180 (179–185) | 10384 (10203–10529) |
| never hit                    | 165 (164–167) | 10285 (10060–10465) |

and `lines` once more, under `bpd` alone, with the client asking the running
program what its threads are doing back to back for the whole of its run — the
cost of answering a program with nothing held, which [threads](threads.md)
describes. this row was taken with the same client and the same reading of the
program's own clock but **outside criterion**, five rounds interleaved with the
two it is compared against, on the busy machine at a load average of 60 to 90:
no interpreter here had debugpy, and the benchmark will not run without it

|                            | bare                | bpd                 | bpd, asked its threads throughout |
| -------------------------- | ------------------- | ------------------- | --------------------------------- |
| `lines`, program's own run | 175.8 (171.4–217.7) | 176.4 (171.2–199.6) | 179.5 (176.1–239.3)               |

two censuses were answered per run. the difference is inside the bare row's own
spread

### discovery for the whole session

code object discovery — a global `PY_START` that registers each code object the
first time it runs and returns `DISABLE` — used to be taken off whenever no
breakpoint was set. it is armed for the whole session now, because it is also
how the code of a file is found to [replace](hot-code-replacement.md). so the
`bpd` rows above, which set nothing, were measured **without** it, and this is
what it adds, measured before the change was made: the same client, the
program's own clock, rows interleaved per round on the busy machine at a load
average of 40 to 90, outside criterion for the reason the row above is

| workload  | rounds | bare               | bpd, discovery only while set | bpd, discovery all session |
| --------- | ------ | ------------------ | ----------------------------- | -------------------------- |
| `imports` | 20     | 56.4 (51.9–86.9)   | 58.2 (51.4–67.9)              | 63.9 (57.6–88.9)           |
| `lines`   | 7      | 202.9 (171.4–1174) | 216.9 (173.4–1027)            | 212.1 (171.8–1077)         |
| `calls`   | 7      | 289.7 (217.8–1097) | 225.6 (218.3–1746)            | 235.4 (218.3–1584)         |
| `mixed`   | 7      | 562.8 (254.2–1036) | 280.5 (257.4–1186)            | 286.1 (258.8–1631)         |

and the session's wall clock for `startup`, twenty rounds: 43.7 (40.7–86.6)
before, 44.8 (41.1–75.9) after, against 13.3 bare

the load makes the medians of the seven-round rows unreadable, and the smallest
of each is the steadier figure: `lines`, `calls` and `mixed` do not move.
`imports` does, by about 6 ms on its own clock — fifty-odd packages, thousands
of code objects, each registered once — and that is the whole of the cost:
nothing is paid again for a code object after its first run, and it is exactly
what a session with any breakpoint set already paid

## attaching, in milliseconds

three rows measured back to back in one run, so the machine's state cancels out
of the differences between them:

|                                         | busy machine     | idle machine, before the cache |
| --------------------------------------- | ---------------- | ------------------------------ |
| the interpreter alone, `python -c pass` | 15.9 (13.6–18.4) | 9.5 (9.4–9.6)                  |
| the agent imported, staged once         | 15.9 (15.0–16.8) | 10.2 (10.0–10.7)               |
| the agent imported, staged fresh        | 144 (140–150)    | 129 (127–147)                  |

`staged once` is what a launch does now: the agent is staged into a per-user
cache named after the sha-256 of its bytes, so every launch after the first
imports a file the system has already seen. `staged fresh` is the control — a
copy into a directory of its own, which is what every launch used to get

## a data breakpoint, in milliseconds

the `watch` group, on the program's own clock: `writes`, a loop that writes one
key of a dict and one key of another a million times, bare and under `bpd` held
once at a module line. the control is held and released with nothing watched;
the other three are held to watch one key — of a dict the loop never writes, of
the dict it writes that is never written itself, and one it writes fifty times.
there is no debugpy row, because debugpy has no data breakpoints for python, so
this group asks for no debugpy and runs first

it was measured on the busy machine, at a load average near 35, and as
criterion's mean with its 95% interval rather than a median and a range:

| row                                            | ms                  |
| ---------------------------------------------- | ------------------- |
| bare                                           | 62.8 (55.5–71.3)    |
| `bpd`, held and released                       | 66.7 (56.5–83.9)    |
| a data breakpoint on a dict never written      | 59.2 (57.4–61.1)    |
| a data breakpoint on a key of the written dict | 91.6 (83.5–102.4)   |
| a data breakpoint written fifty times          | 155.0 (135.7–175.5) |

a watch on a dict nobody writes is inside the control's interval; a mutation of
a watched dict is about 25 ns; a write of the watched key, stop and resume over
DAP included, is about 1.8 ms. what each of those is made of is
[data breakpoints](data-breakpoints.md#what-it-costs)

## an attribute breakpoint, in milliseconds

the `attribute` group, on the program's own clock: `reads`, a loop that reads one
attribute of one object a million times and another of it fifty times, bare and
with a breakpoint on the reads of one of three declarations. it asks for no
debugpy and runs second, and the benchmark stops for debugpy after it as it does
after `start`:

```sh
cargo build --release -p bpd_agent
cargo bench --bench overhead -- attribute/
```

criterion's mean with its 95% interval, on cpython 3.14.10 on the busy machine at
a load average near 57. it is the steadiest of five runs, and the last column is
where the mean of all five fell, which is what the load does to it:

| row                                            | ms                  | the mean over five runs |
| ---------------------------------------------- | ------------------- | ----------------------- |
| bare                                           | 31.7 (30.8–32.6)    | 32–59                   |
| an attribute the loop never names              | 33.6 (32.5–34.7)    | 34–38                   |
| an attribute read fifty times                  | 54.5 (50.9–58.0)    | 55–239                  |
| an attribute of the same name on another class | 311.4 (302.1–320.7) | 305–836                 |

a breakpoint on a name the loop does not use is inside the spread of the bare row
in every run. a read of the watched **name** on an object of another class is
about 280 ns, because it is looked at every time and cannot be forgotten. a stop
and a resume over DAP is about half a millisecond at best and was four on the
worst run. see [attribute breakpoints](attribute-breakpoints.md#what-it-costs)

## what the numbers say

### the claim holds for the event path, and the never-hit row is the proof

`lines` runs eighteen million line locations. with a breakpoint **held in the
function that runs them**, the program's own run is 165 ms against 164 ms bare —
0.7%, inside the run-to-run spread of the bare row itself. six of those eighteen
million locations were ever reported to the debugger; the rest returned
`DISABLE` on their first pass and were never offered again

that is the strongest form of the claim, and it is the version worth stating: it
is not that an *unattached* line is free, it is that a line in the same code
object as a live breakpoint is free. `calls` says the same thing about the
global `PY_START` — ten million entries into three code objects, and the run is
if anything slightly faster than bare

### but "costs nothing" was never the whole cost, and 119 ms of it was staging

attaching used to cost 140–180 ms before the program's first statement. that is
not on the event path and it is not what `DISABLE` is about, but it is what
somebody waits for, and no page said it

the `attach` rows said where it went. importing the agent costs **0.7 ms**. the
first load of a *freshly written* copy of it costs **119 ms more than the same
file loaded again** — 128 ms more on the busier machine, which is the same
finding measured twice. `bpd` staged a new copy of the agent into a new
temporary directory on every launch, so it paid that on every launch

it does not any more. the agent is staged into a per-user cache named after the
sha-256 of its bytes, so the file a debuggee imports is one the system has
already checked. against the `bare` row beside it, a `startup` session went from
152 ms of `bpd` to **56 ms**, and the same thing timed outside criterion — five
launches of `print("hi")` with the cache deleted each time, then five without —
is 160–190 ms against a steady 40 ms

the cost is **amortised, not gone**. the first launch after a `cargo build -p
bpd_agent` writes a file the system has never seen and pays it in full; every
launch after that does not. and **it is macOS**, where a shared object the
system has not seen is checked before it is mapped — `syspolicyd` and
`XprotectService` are visibly busy while it happens. what linux and windows
charge for the same thing is still unmeasured, so on those the cache is a change
that costs nothing and may buy nothing

what it costs in trust, and what is checked before anything is loaded out of
that directory, is in [launching](launching.md)

### with a breakpoint in a hot function, the architecture is the whole difference

56× end to end: 230 ms against 12 984 ms, same program, same interpreter, same
breakpoint, both hit fifty times. it was narrower before the agent was cached,
and the gap widened for two reasons rather than one: `bpd`'s fixed cost fell, and
the busy machine charges debugpy more than the idle one did

the before-caching pair that used to be quoted here — 361 against 11 319 — is
**withdrawn**, and so is the 15% that was computed from it: neither number
appears on any table on this page or anywhere in the tree, so nothing derives
them and nobody can check them. withdrawing a pair and keeping a percentage
taken from it is the same fault one step along. every other ratio here does
check out against the tables above

the never-hit row says where that comes from. with a breakpoint on a line the
program **never reaches**, debugpy's run is 10 285 ms against 164 ms bare —
**63×**. hitting the breakpoint fifty times adds about 100 ms on top of that,
which is 2 ms a stop; `bpd`'s fifty stops add 15 ms, which is 0.3 ms a stop

so almost none of it is stopping. it is every *other* line of the code object
the breakpoint lives in, reported to the debugger and answered, three million
times over. that is the thing `sys.monitoring.DISABLE` exists for, and it is the
one measurement on this page that is really about architecture rather than about
implementation

that was an inference from the shape of the number until it was read in the
source. `_pydevd_sys_monitoring/_pydevd_sys_monitoring.py:1577`, in the line
event, after nothing matched and no step is armed:

```py
if step_cmd == -1:
    if (
        func_code_info.breakpoint_found
        or func_code_info.plugin_line_breakpoint_found
        or any_thread_stepping()
    ):
        return None

    return monitor.DISABLE
```

`breakpoint_found` is a property of the **code object**, so one breakpoint
anywhere in a function keeps every line of that function live forever. `bpd`
disables per *location*: the line the breakpoint is on stays, the other five in
the loop body go on their first pass. that is the whole 63×, and it is a
granularity difference rather than a faster callback

two consequences read out of the same file. `any_thread_stepping()` is process
wide, so one thread holding a step turns `DISABLE` off for every code object in
the process. and thread liveness returns bare `None` at `:1501`, never
`DISABLE`, with the comment "we can't disable the code tracing because other
threads may still want it" — `sys.monitoring` is per interpreter and pydevd
needs a per-thread answer, so it cannot use the mechanism in the case where it
would help most

`justMyCode` is therefore load bearing for their numbers and not only for their
ui: a filtered-out code object takes an unconditional `DISABLE` at `:1507`. with
`justMyCode: false` — what anyone debugging into a library sets — that escape is
gone

### debugpy is not a `settrace` debugger any more, and this project's docs said it was

debugpy 1.8.21 vendors pydevd with `_pydevd_sys_monitoring`, compiled with
cython, and uses it on cpython 3.12 and newer. `PYDEVD_USE_SYS_MONITORING` is
`IS_PY312_OR_GREATER and hasattr(sys, "monitoring")`

so on every interpreter `bpd` supports, debugpy is *also* a PEP 669 debugger
with a native callback. and it shows: with no breakpoints set its run rows are
within 2% of bare, exactly as `bpd`'s are. what separates the two is what
happens once a breakpoint is set, and the fixed cost of a session — 1.1 s
against 0.07 s

`docs/index.md` used to say debugpy meant "a python callback on every line of
every frame that is being traced". that is true of the interpreters debugpy
still supports and `bpd` does not, and it is not true of any interpreter this
project runs on. it has been rewritten to say what was measured instead

### the `imports` run row does not measure what it was built to

43 ms bare, 40 ms under `bpd`, **18 ms under debugpy**. a program is *faster* at
importing the stdlib under a debugger, because the debugger has already imported
part of it — pydevd pulls in a large slice of what this workload asks for, and
those imports are already in `sys.modules` before the program starts

the row is kept, and this paragraph is why: deleting a measurement that came out
awkwardly is how a benchmark turns into an advertisement. what it is evidence of
is module cache warmth, not the event path. the `session` row for `imports` is
unaffected and is the honest end-to-end number

**the 40 ms was taken while `bpd` had some of that warmth too.** the agent used
to leave `re`, `threading`, `collections`, `functools` and twenty-five more in
`sys.modules`, and this workload imports several of them — so a little of that
3 ms was the same effect, on `bpd`'s side of the table. the delta is now two
modules (see [launching](launching.md)), which takes the warmth away and should
move this row back towards bare. it has not been re-measured, and this says so
rather than leaving a number that quietly means something else

## what is not measured

- **linux and windows.** the benchmark runs there; nobody has recorded what it
    says. the fixed cost above is macOS's
- **free-threaded builds.** the agent releases the GIL for the whole of a stop
    and the registry behind one is native, so a free-threaded build has a
    different profile and no figure here
- **more than one thread.** every workload is single threaded
- **a data breakpoint on a free-threaded build**, where arming a landing stops
    the world. it was measured once, by hand, at 1.4–1.8 ms with three threads
    busy, and has no row here
- **more than one breakpoint**, breakpoints spread across code objects,
    conditions, hit counts, and logpoints. what a condition costs depends on
    what the expression is, and the fast path for a comparison against a local
    has a differential test rather than a number
- **stepping.** a step arms `PY_UNWIND` for the whole program and calls
    `restart_events()`, which re-enables every disabled location in the process.
    that is the most expensive thing `bpd` does, and it has no benchmark
- **attach**, which is not built

## why CI does not gate on any of this

it does not, and it must not start to. wall clock from a shared runner varies by
more than the effects worth catching, and a flaky performance gate teaches
people to ignore performance failures

what CI runs is criterion's `--test` mode, which executes every row once. that
catches a benchmark that stops compiling, panics, or fails one of the assertions
above — including a breakpoint that stopped binding, which is a correctness
regression this benchmark would notice

the gate that *is* deterministic is the allocation count in
`crates/bpd_protocol/tests/allocation.rs`, because an allocation count is the
same number on every machine. see [testing](testing.md)
