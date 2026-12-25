//! a forked child is a copy of a debuggee that nothing can debug
//!
//! `fork` copies the process and keeps **only the calling thread**. everything
//! the agent set up survives it — the `sys.monitoring` tool id, the breakpoint
//! table, the local events on every armed code object, the file descriptors of
//! the control connection — and the one thing that does not is the thread that
//! reads that connection
//!
//! so without something standing in the way, a forked child is an armed
//! debuggee that can write to the session socket and can never be answered. two
//! processes writing length-prefixed frames into one stream desynchronise it,
//! and a child that stopped would wait for a resume no process can send. that
//! is not a state to report better, it is a state that must not exist
//!
//! what happens instead is that the child stops being a debuggee, and these
//! tests are what says so. everything here drives a real interpreter, because
//! what is under test is what cpython does across `fork`, and no amount of rust
//! proves that

// **the whole file is unix.** every fixture here calls `os.fork()`, which does
// not exist on windows — so without this the windows leg of the matrix compiles
// this, runs it, and fails on an `AttributeError` that has nothing to do with
// the debugger. `execs.rs` and `breakpoints.rs` already gate their fork cases
// this way; this file was the one that did not, and the matrix has never run,
// so nobody had found out
#![cfg(unix)]

//! ## `#![cfg(unix)]`
//!
//! there is no `fork` on windows, so there is nothing here for a test to be
//! about: every fixture in this file calls `os.fork`, and bpd refuses child
//! debugging there by name for the same reason
#![cfg(unix)]

use std::time::{Duration, Instant};

use bpd_core::python::Capabilities;
use bpd_core::{
    Binding, Content, Detail, Evaluated, Progress, Request, Resolved, Response, Running, SessionId,
    SourceBreakpoint, StopReason, Verdict,
};
use bpd_engine::{Debuggee, Launched};
use bpd_test::debuggee::{Fixture, Form, line_of};
use bpd_test::reporting::Children;

/// the interpreter the built agent matches, or a failure saying how to get one
fn interpreter() -> &'static Capabilities {
    bpd_test::agent::matching_interpreter()
}

fn launch(fixture: &Fixture) -> Debuggee {
    match bpd_engine::launch(
        interpreter(),
        &bpd_engine::Program::Script(fixture.path()),
        &[],
    ) {
        Ok(Launched::Stopped(debuggee)) => debuggee,
        Ok(Launched::ExitedBeforeStopping(status)) => {
            panic!("the debuggee exited with {status} instead of stopping")
        }
        Err(error) => panic!("the debuggee did not launch: {error}"),
    }
}

/// the one session a freshly launched debuggee holds
fn the_only_session(debuggee: &Debuggee) -> SessionId {
    match debuggee.sessions().as_slice() {
        [only] => *only,
        open => panic!("this debuggee holds {open:?} and the test launched one program"),
    }
}

/// how long a wait on a program that should already be over is given
///
/// it bounds a failure rather than measuring anything. every test here expects
/// the program to have ended, and a deadline is what turns "it never will" into
/// a named failure instead of a test run that hangs
const LONG_ENOUGH: Duration = Duration::from_secs(20);

/// the watchdog every fixture whose child could be left armed sets
///
/// a child that still holds the agent stops on its breakpoint and waits for a
/// resume that no process can send, and it holds the test binary's own output
/// pipe open while it does. so the fixtures arm `SIGALRM` in the child: with
/// the fix it is never reached, and without it a failure is a failure rather
/// than a hang
const WATCHDOG: &str = "signal.alarm(120)";

/// require that a breakpoint really armed a code object
///
/// every test here inherits the parent's instrumentation into a child, so one
/// that ran against an unbound breakpoint would prove nothing at all
fn armed(resolved: &[Resolved]) {
    match &resolved[0].binding {
        Binding::Bound { .. } => {}
        other => panic!(
            "the breakpoint has to be armed in the parent before the fork, or \
             this test proves nothing about what a child inherits: {other:?}"
        ),
    }
}

/// resume everything and wait for what the program does next, within the
/// deadline
fn run(debuggee: &mut Debuggee, seen: &mut Children) -> Running {
    match debuggee.dispatch(
        bpd_core::Addressed::unnamed(Request::Run {
            deadline: Some(LONG_ENOUGH),
        }),
        seen,
    ) {
        Ok(Response::Ran(ran)) => ran,
        Ok(other) => panic!("a run was answered with {other:?}"),
        Err(error) => panic!("the debuggee was not resumed: {error}"),
    }
}

/// a program that forks and runs a line holding a breakpoint in the child
///
/// the breakpoint goes on `child_only`, which the parent never calls. so every
/// stop this program can produce belongs to the forked child, and a session
/// that is told about one has been told about a process it cannot answer
const BREAKPOINT_IN_THE_CHILD: &str = r#"import os
import pathlib
import signal

HERE = pathlib.Path(__file__).parent


def child_only():
    (HERE / "child").write_text("only the child gets here")


pid = os.fork()
if pid == 0:
    signal.alarm(120)
    child_only()
    os._exit(7)

_, status = os.waitpid(pid, 0)
assert os.waitstatus_to_exitcode(status) == 7, status
assert (HERE / "child").read_text() == "only the child gets here"
"#;

#[test]
fn a_forked_child_never_reports_a_stop_on_the_session_its_parent_owns() {
    assert!(BREAKPOINT_IN_THE_CHILD.contains(WATCHDOG));
    let fixture = Fixture::new("forker", BREAKPOINT_IN_THE_CHILD);
    let mut debuggee = launch(&fixture);

    let line = line_of(BREAKPOINT_IN_THE_CHILD, r#"write_text("only the child"#);
    armed(
        &debuggee
            .set_breakpoints(vec![SourceBreakpoint::at(1, fixture.path(), line)])
            .expect("the breakpoint set was answered"),
    );

    let mut seen = Children::default();
    match run(&mut debuggee, &mut seen) {
        Running::Exited { status, .. } => assert!(
            status.success(),
            "the program exited with {status}. the child reached an armed \
             breakpoint and had to run straight through it"
        ),
        Running::Stopped { stop, .. } => panic!(
            "the engine was told about {:?}. no thread of the process bpd \
             launched can have reached that line — the parent never calls it — \
             so the report came from the forked child, down a socket the child \
             does not own and can never be answered on",
            stop.reason
        ),
        other => panic!("the program did not end: {other:?}"),
    }

    // the fork is still reported. that report is what makes this true rather
    // than merely quiet: a child sharing this session's connection is exactly
    // what one no longer does
    assert_eq!(
        seen.started.len(),
        1,
        "one fork, and bpd said {:?}",
        seen.started
    );
    assert_eq!(seen.started[0].verdict, Verdict::ThisProcess);

    // and nothing joined the debuggee, because nothing asked for one to. this
    // is the default and it is what every test above this line is about: a
    // child that opened a session of its own without being asked would be a
    // process **held** by a debugger nobody pointed at it
    assert!(
        seen.joined.is_empty(),
        "debugging a forked child is off unless it is asked for, and {:?} joined",
        seen.joined
    );
}

/// what a forked child can see of the debugger that was in it a moment ago
///
/// written to a file rather than printed, so the same program can be run bare
/// and under `bpd` and the two records compared byte for byte. the parent's
/// answers are deliberately **not** in it: the parent is being debugged, and it
/// is supposed to be able to tell
const WHAT_THE_CHILD_SEES: &str = r#"import json
import os
import pathlib
import signal
import sys

HERE = pathlib.Path(__file__).parent
DEBUGGER_ID = 0


def child_only():
    return "only the child gets here"


pid = os.fork()
if pid == 0:
    signal.alarm(120)
    monitoring = sys.monitoring
    (HERE / "seen").write_text(
        json.dumps(
            {
                "ran": child_only(),
                "tool": monitoring.get_tool(DEBUGGER_ID),
                "global_events": monitoring.get_events(DEBUGGER_ID),
                "local_events": monitoring.get_local_events(
                    DEBUGGER_ID, child_only.__code__
                ),
                "argv": sys.argv,
                "path0": sys.path[0],
                "name": __name__,
                "file": __file__,
            },
            indent=1,
        )
    )
    os._exit(7)

_, status = os.waitpid(pid, 0)
assert os.waitstatus_to_exitcode(status) == 7, status
"#;

#[test]
fn a_forked_child_sees_exactly_what_it_would_have_seen_without_the_debugger() {
    assert!(WHAT_THE_CHILD_SEES.contains(WATCHDOG));

    // the baseline, from a bare interpreter. the child of a bare run is not a
    // debuggee, and the child of a debugged run has to be indistinguishable
    // from it — same monitoring state, same launch, same exit code
    let bare = Fixture::new("forker", WHAT_THE_CHILD_SEES);
    let ran_bare = bare.run(interpreter(), Form::Script, &[]);
    assert!(
        ran_bare.success,
        "the baseline program failed on its own: {}",
        ran_bare.stderr
    );

    let fixture = Fixture::new("forker", WHAT_THE_CHILD_SEES);
    let mut debuggee = launch(&fixture);

    // a breakpoint on the line the child runs, so what the child inherits is an
    // armed code object rather than an idle tool
    let line = line_of(WHAT_THE_CHILD_SEES, r#"return "only the child"#);
    armed(
        &debuggee
            .set_breakpoints(vec![SourceBreakpoint::at(1, fixture.path(), line)])
            .expect("the breakpoint set was answered"),
    );

    let mut seen = Children::default();
    match run(&mut debuggee, &mut seen) {
        Running::Exited { status, .. } => assert!(status.success(), "{status}"),
        other => panic!("the program did not end: {other:?}"),
    }

    let under_bpd = std::fs::read_to_string(fixture.directory().join("seen"))
        .expect("the child of the debugged run wrote what it saw");
    let bare_seen = std::fs::read_to_string(bare.directory().join("seen"))
        .expect("the child of the bare run wrote what it saw");

    // the fixture's own directory is in two of these, and it is a different
    // temporary directory for each run
    let under_bpd = under_bpd.replace(&fixture.directory().display().to_string(), "<here>");
    let bare_seen = bare_seen.replace(&bare.directory().display().to_string(), "<here>");
    assert_eq!(
        under_bpd, bare_seen,
        "a forked child of a debuggee has to be indistinguishable from a forked \
         child of a bare run. it is not being debugged, and anything it can see \
         of the debugger is the debugger having changed a program it is not \
         debugging"
    );
}

/// a program whose parent goes on to reach a breakpoint of its own
const THE_PARENT_STOPS_AFTER_FORKING: &str = r#"import os
import pathlib

HERE = pathlib.Path(__file__).parent


def parent_only():
    return "only the parent gets here"


pid = os.fork()
if pid == 0:
    (HERE / "child").write_text("ran")
    os._exit(0)

_, status = os.waitpid(pid, 0)
assert os.waitstatus_to_exitcode(status) == 0, status
parent_only()
"#;

#[test]
fn a_fork_leaves_the_parents_session_exactly_as_it_was() {
    let fixture = Fixture::new("forker", THE_PARENT_STOPS_AFTER_FORKING);
    let mut debuggee = launch(&fixture);

    let line = line_of(THE_PARENT_STOPS_AFTER_FORKING, r#"return "only the parent"#);
    armed(
        &debuggee
            .set_breakpoints(vec![SourceBreakpoint::at(1, fixture.path(), line)])
            .expect("the breakpoint set was answered"),
    );

    let mut seen = Children::default();
    let stop = match run(&mut debuggee, &mut seen) {
        Running::Stopped { stop, .. } => stop,
        other => panic!(
            "the parent has a breakpoint on a line it reaches after the fork, \
             and the session answered {other:?}"
        ),
    };
    match &stop.reason {
        StopReason::Breakpoint {
            breakpoints,
            line: at,
            ..
        } => {
            assert_eq!(breakpoints, &[1]);
            assert_eq!(*at, line);
        }
        other => panic!("the parent stopped for {other:?}"),
    }

    // the parent is still the tool. whatever the child gave up it gave up in
    // the child: the two stopped sharing anything the moment they stopped
    // sharing an address space
    let stack = debuggee
        .stack(stop.stop, Some(1))
        .expect("the stack was walked");
    let holder = debuggee
        .evaluate(
            stack.frames[0].id,
            "__import__('sys').monitoring.get_tool(0)",
            Detail::default(),
        )
        .expect("the expression was evaluated");
    match holder {
        Evaluated::Value { value } => assert_eq!(
            value.content,
            Content::Str {
                text: "bpd".to_string(),
                characters: 3,
                omitted: None,
            },
            "the parent still holds the debugger tool id after its child gave \
             one up"
        ),
        Evaluated::Raised { error } => panic!("reading the tool id raised {error}"),
    }

    match run(&mut debuggee, &mut seen) {
        Running::Exited { status, .. } => assert!(status.success(), "{status}"),
        other => panic!("the program did not end: {other:?}"),
    }
    assert_eq!(seen.started.len(), 1, "{:?}", seen.started);
}

/// a program that forks on one thread while another is held at a breakpoint
///
/// the reader of the control connection is taken off the process for a fork,
/// except while a thread is held, which it is what lets go. this is that
/// exception, over and over: the worker is held for the whole of it, and every
/// request the session makes of it is made of a process that is forking
///
/// the loop is released by the test rather than counted out, so the forking and
/// the asking really do overlap. the count is a backstop — a program that
/// forked for ever would hold the test binary's own output pipe open
///
/// every fork it finishes adds a byte to `forks`, which is how the test knows
/// that forks landed while it was asking
const A_FORK_WHILE_A_THREAD_IS_HELD: &str = r#"import os
import pathlib
import signal
import threading

HERE = pathlib.Path(__file__).parent
FORKS = os.open(HERE / "forks", os.O_WRONLY | os.O_CREAT | os.O_APPEND)


def held_here():
    return "the worker is held"


started = threading.Event()


def worker():
    started.wait()
    held_here()


thread = threading.Thread(target=worker)
thread.start()
started.set()

for _ in range(2000):
    if (HERE / "release").exists():
        break
    pid = os.fork()
    if pid == 0:
        signal.alarm(120)
        os._exit(0)
    os.waitpid(pid, 0)
    os.write(FORKS, b".")

thread.join()
"#;

#[test]
fn a_thread_held_at_a_breakpoint_is_still_answered_while_another_thread_forks() {
    assert!(A_FORK_WHILE_A_THREAD_IS_HELD.contains(WATCHDOG));
    let fixture = Fixture::new("forker", A_FORK_WHILE_A_THREAD_IS_HELD);
    let mut debuggee = launch(&fixture);

    let line = line_of(
        A_FORK_WHILE_A_THREAD_IS_HELD,
        r#"return "the worker is held"#,
    );
    armed(
        &debuggee
            .set_breakpoints(vec![SourceBreakpoint::at(1, fixture.path(), line)])
            .expect("the breakpoint set was answered"),
    );

    let mut seen = Children::default();
    let stop = match run(&mut debuggee, &mut seen) {
        Running::Stopped { stop, .. } => stop,
        other => panic!("the worker has a breakpoint and the session answered {other:?}"),
    };

    // asked while the other thread is forking. a request that arrived in a
    // window and was dropped would hang here, and one that desynchronised the
    // stream would come back as a frame this build cannot decode
    //
    // asked until forks have landed during the asking, as well as twenty times.
    // the forking thread can be slower to reach its first fork than twenty
    // answers are to come back, and then nothing was interfering with them
    let forks = fixture.directory().join("forks");
    let forked = || std::fs::metadata(&forks).map_or(0, |forks| forks.len());
    let held_from = forked();
    let deadline = Instant::now() + LONG_ENOUGH;
    let mut round = 0;
    while round < 20 || forked() == held_from {
        assert!(
            Instant::now() < deadline,
            "the program never forked while the worker was held"
        );
        let stack = debuggee
            .stack(stop.stop, Some(1))
            .expect("the held thread walked its own stack");
        assert_eq!(stack.frames[0].line, line, "round {round}");

        let answer = debuggee
            .evaluate(stack.frames[0].id, "1 + 1", Detail::default())
            .expect("the held thread evaluated an expression");
        match answer {
            Evaluated::Value { value } => assert_eq!(
                value.content,
                Content::Int {
                    text: "2".to_string(),
                    omitted: None,
                },
                "round {round}"
            ),
            Evaluated::Raised { error } => panic!("`1 + 1` raised {error} in round {round}"),
        }
        round += 1;
    }

    std::fs::write(fixture.directory().join("release"), "go")
        .expect("the forking thread was let go of");

    // the resume is the last thing to cross a window, and a lost one would show
    // as a program that never ended
    match run(&mut debuggee, &mut seen) {
        Running::Exited { status, .. } => assert!(status.success(), "{status}"),
        Running::StillRunning { .. } => panic!(
            "the worker was resumed and the program did not end. the resume was \
             sent while another thread was forking, and nothing delivered it"
        ),
        other => panic!("the program did not end: {other:?}"),
    }

    assert_eq!(
        seen.started.len() as u64,
        forked(),
        "every fork the program made is reported, once, including those made \
         while the worker was held: {:?}",
        seen.started
    );
}

/// a program whose forked child outlives it
///
/// the shape of every worker pool and every reloader: the parent's job is over
/// and the children go on. a socket is closed when the **last** descriptor
/// referring to it is, so a child that keeps its inherited copies keeps the
/// session open long after the process bpd launched has gone
const THE_CHILD_OUTLIVES_THE_PARENT: &str = r#"import os
import pathlib
import time

HERE = pathlib.Path(__file__).parent

pid = os.fork()
if pid == 0:
    # released by the test the moment it knows what the session did. the count
    # is a backstop and nothing else — a child left waiting for ever would hold
    # the test binary's own output pipe open
    for _ in range(1200):
        if (HERE / "release").exists():
            break
        time.sleep(0.1)
    os._exit(0)
"#;

#[test]
fn a_child_that_outlives_its_parent_does_not_hold_the_session_open() {
    let fixture = Fixture::new("forker", THE_CHILD_OUTLIVES_THE_PARENT);
    let mut debuggee = launch(&fixture);

    let mut seen = Children::default();
    let ran = run(&mut debuggee, &mut seen);
    std::fs::write(fixture.directory().join("release"), "go").expect("the child was let go of");

    match ran {
        Running::Exited { status, .. } => assert!(status.success(), "{status}"),
        Running::StillRunning { .. } => panic!(
            "the process bpd launched has exited and the session did not end. \
             its forked child is holding an inherited copy of the control \
             connection, and a socket closes when the last descriptor on it \
             does — so the engine is waiting on a connection whose only \
             remaining owner is a process it is not debugging"
        ),
        other => panic!("the program did not end: {other:?}"),
    }
}

/// a program that forks on its main thread while other threads are stopping
///
/// what this puts in the way of every fork is a **program thread inside the
/// agent's own state**: three workers going round a breakpoint as fast as the
/// session resumes them, each of them taking the stop registry to register
/// itself. on a gil build `os.fork()` holds the GIL and so do they, so they
/// cannot overlap; on a free-threaded build there is no GIL and they do, which
/// is the build this is written for
///
/// the fork is on the **main** thread on purpose. `fork` keeps only the calling
/// thread, so a child forked from a worker would have no frame of the agent's
/// entry point left to return through — this way the child leaves the loop,
/// runs off the end of the program and goes out through `session::finishing`,
/// which reads the stop registry it inherited. a child that inherited a locked
/// one instead of a replaced one waits there for ever, and its parent waits in
/// `waitpid` for it
const FORKING_WHILE_THREADS_STOP: &str = r#"import os
import pathlib
import signal
import threading
import time
import warnings

HERE = pathlib.Path(__file__).parent
PARENT = os.getpid()

# `os.fork()` with more than one thread on the process is a DeprecationWarning
# since 3.12, and this forks hundreds of times on purpose
warnings.simplefilter("ignore", DeprecationWarning)

release = threading.Event()


def stops_here(round):
    return round


def stopper():
    round = 0
    while not release.is_set():
        stops_here(round)
        round += 1


workers = [threading.Thread(target=stopper) for _ in range(3)]
for worker in workers:
    worker.start()

# the loop forks until the **session** lets it go, rather than a fixed number of
# times. a bound raced the debugger: on a runner where a fork costs less than a
# stop round trip, two hundred forks finished before the session had driven two
# hundred stops, the program ended, and the guard below refused a run in which
# nothing was wrong. the bound that is left is a watchdog — reaching it stops
# forking and waits, so a test that never releases is a slow failure and not a
# fork bomb
# a floor **and** a release, because either alone depends on which of the two
# machines is faster: two hundred forks finished before the session had driven
# two hundred stops on one runner, and on another the release arrived after a
# single fork. so it forks at least this many, and then until it is let go
forks = 0
while forks < 50 or not (HERE / "release").exists():
    if forks >= 2000:
        time.sleep(0.01)
        continue
    pid = os.fork()
    if pid == 0:
        signal.alarm(120)
        break
    forks += 1
    _, status = os.waitpid(pid, 0)
    assert os.waitstatus_to_exitcode(status) == 0, (
        "a forked child did not run to the end of the program: %r" % (status,)
    )

if os.getpid() == PARENT:
    (HERE / "forks").write_text(str(forks))
    release.set()
    for worker in workers:
        worker.join()
"#;

/// how many stops the session drives before it lets the forking loop go
///
/// enough that the forking and the registering really do overlap, and a bound
/// rather than a measurement: the loop is released by the test, so what this
/// number decides is how long the two are in each other's way, not how long the
/// test takes
///
/// the program forks until it is released rather than a fixed number of times,
/// which is what makes that true on a machine other than this one. it used to
/// fork two hundred times and stop, and on a runner where a fork costs less
/// than a stop round trip it finished first — the program ended after 42 stops
/// and the guard below refused a run in which nothing had gone wrong
const ROUNDS: usize = 200;

#[test]
fn a_child_forked_while_threads_are_registering_stops_runs_to_the_end() {
    assert!(FORKING_WHILE_THREADS_STOP.contains(WATCHDOG));
    let fixture = Fixture::new("forker", FORKING_WHILE_THREADS_STOP);
    let mut debuggee = launch(&fixture);

    let line = line_of(FORKING_WHILE_THREADS_STOP, "    return round");
    armed(
        &debuggee
            .set_breakpoints(vec![SourceBreakpoint::at(1, fixture.path(), line)])
            .expect("the breakpoint set was answered"),
    );

    let mut seen = Children::default();
    let mut rounds = 0;
    let status = loop {
        match run(&mut debuggee, &mut seen) {
            Running::Stopped { .. } => {
                rounds += 1;
                if rounds == ROUNDS {
                    std::fs::write(fixture.directory().join("release"), "go")
                        .expect("the forking loop was let go of");
                }
            }
            Running::Exited { status, .. } => break status,
            Running::StillRunning { .. } => panic!(
                "the program did not end within {LONG_ENOUGH:?}, after {rounds} \
                 stops. a forked child that inherited a locked stop registry \
                 waits for ever in the agent's exit path, and its parent waits \
                 for it in `waitpid`"
            ),
            // bpd launched this program and holds its child, so it is bpd that
            // reads the exit
            Running::Ended { .. } => unreachable!(
                "the program bpd launched ended without an exit status, and bpd \
                 holds its child"
            ),
            finishing @ Running::Finishing { .. } => {
                panic!("the program did not end: {finishing:?}")
            }
        }
    };
    assert!(
        status.success(),
        "the program exited with {status}. every child it forked has to have \
         run to the end of the program and exited zero"
    );
    assert!(
        rounds >= ROUNDS,
        "the session drove {rounds} stops, and the forking loop is only \
         released after {ROUNDS} — so the forking and the registering did not \
         overlap and this proved nothing"
    );

    let forked: usize = std::fs::read_to_string(fixture.directory().join("forks"))
        .expect("the program wrote how many times it forked")
        .trim()
        .parse()
        .expect("the program wrote a count");
    assert!(
        forked > 1,
        "the program forked {forked} time(s), which is not a fork under load"
    );
    assert_eq!(
        seen.started.len(),
        forked,
        "bpd has to have reported every one of the {forked} forks: {:?}",
        seen.started.len()
    );
}

/// a fork inside a fork
///
/// the handler is inherited by the child along with everything else, so it runs
/// again in the grandchild — against a process that has already given the
/// session up and closed the descriptors. giving them up twice has to mean the
/// same as giving them up once
const A_FORK_OF_A_FORK: &str = r#"import json
import os
import pathlib
import signal
import sys

HERE = pathlib.Path(__file__).parent
DEBUGGER_ID = 0


def anywhere_below():
    return "a line every generation runs"


pid = os.fork()
if pid == 0:
    signal.alarm(120)
    grandchild = os.fork()
    if grandchild == 0:
        monitoring = sys.monitoring
        (HERE / "seen").write_text(
            json.dumps(
                {
                    "ran": anywhere_below(),
                    "tool": monitoring.get_tool(DEBUGGER_ID),
                    "global_events": monitoring.get_events(DEBUGGER_ID),
                    "local_events": monitoring.get_local_events(
                        DEBUGGER_ID, anywhere_below.__code__
                    ),
                },
                indent=1,
            )
        )
        os._exit(3)
    _, below = os.waitpid(grandchild, 0)
    os._exit(os.waitstatus_to_exitcode(below))

_, status = os.waitpid(pid, 0)
assert os.waitstatus_to_exitcode(status) == 3, status
"#;

#[test]
fn a_fork_of_a_fork_gives_up_a_session_that_was_already_given_up() {
    assert!(A_FORK_OF_A_FORK.contains(WATCHDOG));
    let fixture = Fixture::new("forker", A_FORK_OF_A_FORK);
    let mut debuggee = launch(&fixture);

    let line = line_of(A_FORK_OF_A_FORK, r#"return "a line every generation"#);
    armed(
        &debuggee
            .set_breakpoints(vec![SourceBreakpoint::at(1, fixture.path(), line)])
            .expect("the breakpoint set was answered"),
    );

    let mut seen = Children::default();
    match run(&mut debuggee, &mut seen) {
        Running::Exited { status, .. } => assert!(status.success(), "{status}"),
        Running::Stopped { stop, .. } => panic!(
            "the engine was told about {:?}, from a generation of the program \
             that gave the debugger up before it existed",
            stop.reason
        ),
        other => panic!("the program did not end: {other:?}"),
    }

    let seen_below: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(fixture.directory().join("seen"))
            .expect("the grandchild wrote what it saw"),
    )
    .expect("the grandchild wrote json");
    assert_eq!(
        seen_below["tool"],
        serde_json::Value::Null,
        "the grandchild of a debuggee holds no tool id: {seen_below}"
    );
    assert_eq!(seen_below["global_events"], 0, "{seen_below}");
    assert_eq!(seen_below["local_events"], 0, "{seen_below}");

    // the second fork is the child's, and only the process that attached
    // reports — so one report for two forks, which is the stated limit rather
    // than a report gone missing
    assert_eq!(
        seen.started.len(),
        1,
        "the process bpd attached to forked once, and bpd said {:?}",
        seen.started
    );
    assert_eq!(seen.started[0].verdict, Verdict::ThisProcess);
}

// ---- a fork that **is** debugged -------------------------------------------
//
// everything above is what a fork does when nothing asked for one to be
// debugged, which is the default and is what a program gets unless a front end
// says otherwise. what follows is the other half: with `debug_children` on, the
// child gives the inherited connection up and opens one of its own, and is held
// at the line that forked
//
// nothing goes through the environment and nothing is written to disk. a fork
// inherits memory, so the endpoint and the token the child presents are the
// ones its parent was given — which is why `crates/bpd/tests/launch_parity.rs`
// is untouched by any of this

/// how long a wait that is only looking for a session to arrive is given
///
/// short, because it is polled: the listener is looked at from inside a wait,
/// so this is how long one turn of that spends on a program that is not talking
const A_MOMENT: Duration = Duration::from_secs(2);

/// ask one session for something, and require it to be answered
fn ask(debuggee: &mut Debuggee, at: SessionId, request: Request, seen: &mut Children) -> Response {
    match debuggee.dispatch(bpd_core::Addressed::to(at, request), seen) {
        Ok(answer) => answer,
        Err(error) => panic!("{at} was not answered: {error}"),
    }
}

/// resume one session and wait for what its program does next
fn run_in(debuggee: &mut Debuggee, at: SessionId, seen: &mut Children) -> Running {
    match ask(
        debuggee,
        at,
        Request::Run {
            deadline: Some(LONG_ENOUGH),
        },
        seen,
    ) {
        Response::Ran(ran) => ran,
        other => panic!("a run was answered with {other:?}"),
    }
}

/// wait on one session until the debuggee holds `wanted` sessions
///
/// the listener is looked at from inside a wait, which is what makes a session
/// that arrives while the program runs arrive at all. so this drives a wait on
/// a session that has nothing to say and reads the count back
fn until_sessions(debuggee: &mut Debuggee, at: SessionId, wanted: usize, seen: &mut Children) {
    for _ in 0..15 {
        if debuggee.sessions().len() >= wanted {
            return;
        }
        match ask(
            debuggee,
            at,
            Request::Wait {
                deadline: Some(A_MOMENT),
            },
            seen,
        ) {
            Response::Ran(Running::StillRunning { .. }) => {}
            Response::Ran(other) => panic!(
                "the session being waited on was supposed to be busy with its \
                 child, and answered {other:?}"
            ),
            other => panic!("a wait was answered with {other:?}"),
        }
    }
    panic!(
        "the debuggee holds {:?} and a forked child was supposed to have joined \
         it",
        debuggee.sessions()
    );
}

/// the one session a debuggee holds that is not one of `known`
fn the_new_one(debuggee: &Debuggee, known: &[SessionId]) -> SessionId {
    let open = debuggee.sessions();
    let mut fresh = open.iter().filter(|id| !known.contains(id));
    match (fresh.next(), fresh.next()) {
        (Some(only), None) => *only,
        _ => panic!(
            "one session was supposed to have joined {known:?}, and the debuggee holds {open:?}"
        ),
    }
}

/// a program that forks once, and whose child does something the test can see
///
/// the parent writes its own pid **before** the fork, so that the child — which
/// is held before it runs anything of its own — already has it on disk. that is
/// what `StopReason::Forked`'s `parent` is checked against, rather than against
/// a number bpd could have invented
const A_FORK_TO_DEBUG: &str = r#"import os
import pathlib
import signal

HERE = pathlib.Path(__file__).parent
(HERE / "parent").write_text(str(os.getpid()))

pid = os.fork()
if pid == 0:
    signal.alarm(120)
    (HERE / "child").write_text(str(os.getpid()))
    os._exit(7)

_, status = os.waitpid(pid, 0)
assert os.waitstatus_to_exitcode(status) == 7, status
"#;

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "it is one program's whole life with a debugged child in it — the \
              setting, the fork, the session that joins, where the child is \
              held, and both processes ending. splitting it would launch the \
              same program several times and assert on a different half of one \
              sequence each time"
)]
fn a_forked_child_opens_a_session_of_its_own_and_is_held_where_it_forked() {
    assert!(A_FORK_TO_DEBUG.contains(WATCHDOG));
    let fixture = Fixture::new("forker", A_FORK_TO_DEBUG);
    let mut debuggee = launch(&fixture);
    let parent = the_only_session(&debuggee);

    // read back off the agent rather than assumed from the request: a setting
    // the fork handler never received would leave this test waiting for a
    // session that is never going to arrive
    assert!(
        debuggee
            .debug_children(true)
            .expect("the debuggee took the setting"),
        "the agent has to say the setting took"
    );

    let mut seen = Children::default();
    match ask(
        &mut debuggee,
        parent,
        Request::Run {
            deadline: Some(A_MOMENT),
        },
        &mut seen,
    ) {
        Response::Ran(Running::StillRunning { .. }) => {}
        other => panic!(
            "the parent forks and then waits on its child, so it does not end \
             until the child is resumed: {other:?}"
        ),
    }
    until_sessions(&mut debuggee, parent, 2, &mut seen);
    let child = the_new_one(&debuggee, &[parent]);

    // it was **reported** as it arrived. a session that joined is a held
    // process, so a front end that is never told has a stopped program it
    // cannot reach — which is the whole reason this is opt-in
    assert_eq!(
        seen.joined,
        vec![child],
        "the child's session was not reported as it joined"
    );

    // and the fork itself is still reported, exactly as it is with this off.
    // the two are different claims: one says a child exists, and the other says
    // bpd is now debugging it
    assert_eq!(seen.started.len(), 1, "{:?}", seen.started);
    assert_eq!(seen.started[0].verdict, Verdict::ThisProcess);

    // and the first has to agree with the second. the child's session joined
    // during the same run, so a report that said bpd was not taking the child
    // up would be the debugger contradicting itself one line later — which is
    // the one thing a person has no way to resolve
    assert!(
        seen.started[0].taking_up,
        "a session joined for this fork and the report of it said: {}",
        seen.started[0]
    );

    // now the thing this feature is: the child is **held**, at the line that
    // forked, before it has run anything of its own
    let stop = match ask(
        &mut debuggee,
        child,
        Request::Wait {
            deadline: Some(LONG_ENOUGH),
        },
        &mut seen,
    ) {
        Response::Ran(Running::Stopped { stop, .. }) => stop,
        other => panic!("the child was supposed to be held at the fork: {other:?}"),
    };
    assert_eq!(stop.session, child, "a stop is named where it arrives");

    let StopReason::Forked {
        parent: above,
        file,
        line,
        restarting: None,
    } = stop.reason.clone()
    else {
        panic!(
            "the child's first stop is its fork, and was {:?}",
            stop.reason
        )
    };
    assert_eq!(
        file,
        fixture.path().display().to_string(),
        "the child is held in the program's own file"
    );
    assert_eq!(
        line,
        line_of(A_FORK_TO_DEBUG, "pid = os.fork()"),
        "the child is held at the line that forked"
    );
    let recorded: u32 = std::fs::read_to_string(fixture.directory().join("parent"))
        .expect("the parent wrote its pid before it forked")
        .trim()
        .parse()
        .expect("a pid is a number");
    assert_eq!(
        above, recorded,
        "the stop has to name the process this one was forked from"
    );

    // the child's own stack is there to walk, which is what makes the stop
    // worth having: `after_in_child` runs with the frame chain of the
    // `os.fork()` caller intact
    let walked = match ask(
        &mut debuggee,
        child,
        Request::Stack {
            stop: stop.stop,
            top: None,
        },
        &mut seen,
    ) {
        Response::Stack(walked) => walked,
        other => panic!("the child's stack was answered with {other:?}"),
    };
    assert_eq!(walked.frames[0].line, line, "{walked:?}");

    // the stop counter is **inherited**, so the child's first stop is not 1.
    // that is the point of it living outside the table it numbers: a child that
    // started again at one would reissue, immediately, numbers its parent has
    // already reported — and the parent's entry stop is 1
    assert!(
        stop.stop > 1,
        "the child carried on the parent's stop numbering, and its first stop \
         was {}",
        stop.stop
    );

    // and it runs on when it is let go. bpd is not its parent, so what it
    // exited with is not bpd's to read — it ends, and says nothing about how
    match run_in(&mut debuggee, child, &mut seen) {
        Running::Ended { .. } => {}
        Running::Exited { status, .. } => {
            panic!("bpd did not start that process and cannot have read {status} off it")
        }
        other => panic!("the child did not end: {other:?}"),
    }
    let below: u32 = std::fs::read_to_string(fixture.directory().join("child"))
        .expect("the child ran on after it was resumed")
        .trim()
        .parse()
        .expect("a pid is a number");
    assert_ne!(
        below, recorded,
        "the process that ran on is the child rather than the parent"
    );

    // and the parent, which was let go before the child joined and has been in
    // `waitpid` ever since, finishes. it is waited for rather than resumed:
    // nothing of it is held, and a resume of a running program is refused
    match ask(
        &mut debuggee,
        parent,
        Request::Wait {
            deadline: Some(LONG_ENOUGH),
        },
        &mut seen,
    ) {
        Response::Ran(Running::Exited { status, .. }) => assert!(status.success(), "{status}"),
        other => panic!("the parent did not end: {other:?}"),
    }
}

/// a program whose child forks again
///
/// the handler is inherited by every generation, and a child that opened a
/// session of its own is a debuggee like any other — so its own fork is a third
/// session rather than a process that quietly stopped being debugged
const A_DEBUGGED_FORK_OF_A_FORK: &str = r#"import os
import pathlib
import signal

HERE = pathlib.Path(__file__).parent

pid = os.fork()
if pid == 0:
    signal.alarm(120)
    inner = os.fork()
    if inner == 0:
        signal.alarm(120)
        (HERE / "grandchild").write_text("here")
        os._exit(9)
    _, below = os.waitpid(inner, 0)
    os._exit(os.waitstatus_to_exitcode(below))

_, status = os.waitpid(pid, 0)
assert os.waitstatus_to_exitcode(status) == 9, status
"#;

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "three generations of one program, in the order they happen. what \
              is under test is the sequence itself, and it cannot be cut in \
              half without launching it twice"
)]
fn a_fork_of_a_fork_is_a_third_session_rather_than_a_process_that_slipped_out() {
    assert!(A_DEBUGGED_FORK_OF_A_FORK.contains(WATCHDOG));
    let fixture = Fixture::new("forker", A_DEBUGGED_FORK_OF_A_FORK);
    let mut debuggee = launch(&fixture);
    let parent = the_only_session(&debuggee);
    assert!(
        debuggee
            .debug_children(true)
            .expect("the debuggee took the setting")
    );

    let mut seen = Children::default();
    match ask(
        &mut debuggee,
        parent,
        Request::Run {
            deadline: Some(A_MOMENT),
        },
        &mut seen,
    ) {
        Response::Ran(Running::StillRunning { .. }) => {}
        other => panic!("the parent waits on its child: {other:?}"),
    }
    until_sessions(&mut debuggee, parent, 2, &mut seen);
    let child = the_new_one(&debuggee, &[parent]);

    // the child is held at its own fork line, and the setting reached it
    // through inherited memory rather than through anything it was told
    match ask(
        &mut debuggee,
        child,
        Request::Wait {
            deadline: Some(LONG_ENOUGH),
        },
        &mut seen,
    ) {
        Response::Ran(Running::Stopped { stop, .. }) => {
            assert!(
                matches!(stop.reason, StopReason::Forked { .. }),
                "{:?}",
                stop.reason
            );
        }
        other => panic!("the child was supposed to be held at the fork: {other:?}"),
    }

    // letting it go makes it fork in its turn, and the grandchild joins
    match ask(
        &mut debuggee,
        child,
        Request::Run {
            deadline: Some(A_MOMENT),
        },
        &mut seen,
    ) {
        Response::Ran(Running::StillRunning { .. }) => {}
        other => panic!("the child waits on its own child: {other:?}"),
    }
    until_sessions(&mut debuggee, child, 3, &mut seen);
    let grandchild = the_new_one(&debuggee, &[parent, child]);
    assert_eq!(
        seen.joined,
        vec![child, grandchild],
        "every generation that joined has to be reported as it arrives"
    );

    match ask(
        &mut debuggee,
        grandchild,
        Request::Wait {
            deadline: Some(LONG_ENOUGH),
        },
        &mut seen,
    ) {
        Response::Ran(Running::Stopped { stop, .. }) => {
            let StopReason::Forked { line, .. } = stop.reason.clone() else {
                panic!(
                    "the grandchild's first stop is its fork, and was {:?}",
                    stop.reason
                )
            };
            assert_eq!(
                line,
                line_of(A_DEBUGGED_FORK_OF_A_FORK, "inner = os.fork()"),
                "the grandchild is held at the line **its** parent forked on"
            );
        }
        other => panic!("the grandchild was supposed to be held at the fork: {other:?}"),
    }

    // and the three of them end from the bottom up, which is the order the
    // program itself waits in. the child is **not** resumed again: it was let
    // go above and has been sitting in `waitpid` ever since, so what it needs
    // is to be waited for rather than resumed
    match run_in(&mut debuggee, grandchild, &mut seen) {
        Running::Ended { .. } => {}
        other => panic!("the grandchild did not end: {other:?}"),
    }
    match ask(
        &mut debuggee,
        child,
        Request::Wait {
            deadline: Some(LONG_ENOUGH),
        },
        &mut seen,
    ) {
        Response::Ran(Running::Ended { .. }) => {}
        other => panic!("the child did not end: {other:?}"),
    }
    assert_eq!(
        std::fs::read_to_string(fixture.directory().join("grandchild"))
            .expect("the grandchild ran on after it was resumed")
            .trim(),
        "here"
    );
    match ask(
        &mut debuggee,
        parent,
        Request::Wait {
            deadline: Some(LONG_ENOUGH),
        },
        &mut seen,
    ) {
        Response::Ran(Running::Exited { status, .. }) => assert!(status.success(), "{status}"),
        other => panic!("the parent did not end: {other:?}"),
    }
}

/// a program that forks from a thread that is not its main one
///
/// nothing in the child returns from `main`, so it ends when its last thread
/// does. `how` says what else it does first. it holds a file python has
/// buffered and one C has, and an `atexit` function, because which of those are
/// carried out is what one kind of ending has and another has not
const FORKS_FROM_A_THREAD: &str = r#"import _thread
import atexit
import ctypes
import json
import os
import pathlib
import signal
import sys
import threading
import time
import warnings

HERE = pathlib.Path(__file__).parent
HOW = (HERE / "how").read_text()
LONGER = 0.3
warnings.simplefilter("ignore", DeprecationWarning)

libc = ctypes.CDLL(None)
libc.fopen.restype = ctypes.c_void_p
libc.fputs.argtypes = [ctypes.c_char_p, ctypes.c_void_p]
done = threading.Event()


def longer():
    time.sleep(LONGER)
    (HERE / "longer").write_text("a thread of the child's own ran to its end")


def the_child():
    signal.alarm(120)
    atexit.register((HERE / "atexit").write_text, "finalized")
    # kept open and never flushed: what becomes of each is the ending's to say
    global python, c
    python = open(HERE / "python", "w")
    python.write("buffered")
    c = libc.fopen(str(HERE / "c").encode(), b"w")
    libc.fputs(b"buffered", c)
    # before the thread that outlives this one is made, so that one that slept
    # for so long ended at least so long after this
    (HERE / "left").write_text(repr(time.monotonic()))
    if HOW == "thread":
        _thread.start_new_thread(longer, ())
    if HOW == "daemon":
        threading.Thread(target=longer, daemon=True).start()
    if HOW == "native":
        # a thread that never touches the interpreter
        libc.pthread_create.argtypes = [ctypes.c_void_p] * 4
        made = ctypes.c_void_p()
        asleep = ctypes.cast(libc.usleep, ctypes.c_void_p)
        assert not libc.pthread_create(
            ctypes.byref(made), None, asleep, int(LONGER * 1_000_000)
        )
    if HOW == "timer":
        # shorter than the agent's wait between looks. it takes the alarm's place, so
        # the parent is the watchdog of this one
        signal.signal(signal.SIGALRM, lambda *_: None)
        signal.setitimer(signal.ITIMER_REAL, 0.005, 0.005)
    if HOW == "raises":
        sys.exit(3)


def forks():
    pid = os.fork()
    if pid == 0:
        the_child()
        return
    if HOW == "timer":

        def watchdog():
            time.sleep(60)
            os.kill(pid, signal.SIGKILL)

        _thread.start_new_thread(watchdog, ())
    _, status = os.waitpid(pid, 0)
    over = time.monotonic()
    record = {
        name: (HERE / name).read_text() if (HERE / name).exists() else None
        for name in ("atexit", "python", "c", "longer")
    }
    record["status"] = status
    if HOW in ("thread", "daemon", "native"):
        left = float((HERE / "left").read_text())
        record["outlived"] = over - left >= LONGER
    (HERE / "record").write_text(json.dumps(record, sort_keys=True))
    done.set()


_thread.start_new_thread(forks, ())
assert done.wait(90), "the child never ended"
"#;

/// what a run of [`FORKS_FROM_A_THREAD`] recorded of its child's ending
fn how_it_ended(fixture: &Fixture) -> serde_json::Value {
    serde_json::from_str(
        &std::fs::read_to_string(fixture.directory().join("record"))
            .expect("the parent wrote how its child ended"),
    )
    .expect("the parent wrote json")
}

/// run the parent until its forked child has joined, and the child is held
fn a_child_held_where_it_forked(
    debuggee: &mut Debuggee,
    parent: SessionId,
    seen: &mut Children,
) -> SessionId {
    match ask(
        debuggee,
        parent,
        Request::Run {
            deadline: Some(Duration::from_millis(200)),
        },
        seen,
    ) {
        Response::Ran(Running::StillRunning { .. }) => {}
        other => panic!("the parent waits on its child: {other:?}"),
    }
    until_sessions(debuggee, parent, 2, seen);
    let child = the_new_one(debuggee, &[parent]);
    is_held_where_it_forked(debuggee, child, seen);
    child
}

fn is_held_where_it_forked(debuggee: &mut Debuggee, at: SessionId, seen: &mut Children) {
    match ask(
        debuggee,
        at,
        Request::Wait {
            deadline: Some(LONG_ENOUGH),
        },
        seen,
    ) {
        Response::Ran(Running::Stopped { stop, .. })
            if matches!(stop.reason, StopReason::Forked { .. }) => {}
        other => panic!("a debugged child is held where it forked: {other:?}"),
    }
}

/// wait for a session that is running to end, without resuming it
fn ends(debuggee: &mut Debuggee, at: SessionId, seen: &mut Children) -> Running {
    match ask(
        debuggee,
        at,
        Request::Wait {
            deadline: Some(LONG_ENOUGH),
        },
        seen,
    ) {
        Response::Ran(ran) => ran,
        other => panic!("a wait was answered with {other:?}"),
    }
}

#[test]
fn the_child_of_a_thread_ends_as_it_would_have() {
    assert!(FORKS_FROM_A_THREAD.contains(WATCHDOG));
    for how in ["returns", "raises", "thread", "daemon", "native", "timer"] {
        let bare = Fixture::new("forker", FORKS_FROM_A_THREAD);
        std::fs::write(bare.directory().join("how"), how).expect("the bare run was told how");
        let ran_bare = bare.run(interpreter(), Form::Script, &[]);
        assert!(
            ran_bare.success,
            "{how}: the baseline failed on its own: {}",
            ran_bare.stderr
        );
        let without = how_it_ended(&bare);
        // the ending this is about: nothing finalized the interpreter, and
        // whatever the thread ended in is not the process's status
        assert_eq!(without["status"], 0, "{how}: {without}");
        assert_eq!(
            without["atexit"],
            serde_json::Value::Null,
            "{how}: {without}"
        );
        assert_eq!(without["python"], "", "{how}: {without}");
        if ["thread", "daemon", "native"].contains(&how) {
            assert_eq!(without["outlived"], true, "{how}: {without}");
        }

        let fixture = Fixture::new("forker", FORKS_FROM_A_THREAD);
        std::fs::write(fixture.directory().join("how"), how).expect("the run was told how");
        let mut debuggee = launch(&fixture);
        let parent = the_only_session(&debuggee);
        assert!(
            debuggee
                .debug_children(true)
                .expect("the debuggee took the setting")
        );
        let mut seen = Children::default();
        let child = a_child_held_where_it_forked(&mut debuggee, parent, &mut seen);

        match run_in(&mut debuggee, child, &mut seen) {
            Running::Ended { .. } => {}
            other => panic!(
                "{how}: the child's last thread has ended, and only the agent's \
                 can be keeping its process: {other:?}"
            ),
        }
        match ends(&mut debuggee, parent, &mut seen) {
            Running::Exited { status, .. } => assert!(status.success(), "{how}: {status}"),
            other => panic!("{how}: the parent did not end: {other:?}"),
        }
        assert_eq!(
            how_it_ended(&fixture),
            without,
            "{how}: the child ended otherwise than it does without bpd"
        );
    }
}

/// a child of a thread whose first thread ends while another goes on
///
/// the thread that goes on then forks in its turn, and its child ends the same
/// way, so both are processes the agent has to leave
const GOES_ON_WITHOUT_ITS_FIRST_THREAD: &str = r#"import _thread
import os
import pathlib
import signal
import threading
import time
import warnings

HERE = pathlib.Path(__file__).parent
warnings.simplefilter("ignore", DeprecationWarning)
done = threading.Event()


def rest():
    while not (HERE / "go").exists():
        time.sleep(0.002)
    below = os.fork()
    if below == 0:
        signal.alarm(120)
        return
    _, status = os.waitpid(below, 0)
    (HERE / "grandchild").write_text(str(status))


def forks():
    pid = os.fork()
    if pid == 0:
        signal.alarm(120)
        _thread.start_new_thread(rest, ())
        return
    _, status = os.waitpid(pid, 0)
    (HERE / "child").write_text(str(status))
    done.set()


_thread.start_new_thread(forks, ())
assert done.wait(90), "the child never ended"
"#;

#[test]
fn a_child_whose_first_thread_has_ended_is_still_debugged_until_its_last_one_has() {
    assert!(GOES_ON_WITHOUT_ITS_FIRST_THREAD.contains(WATCHDOG));
    let fixture = Fixture::new("forker", GOES_ON_WITHOUT_ITS_FIRST_THREAD);
    let mut debuggee = launch(&fixture);
    let parent = the_only_session(&debuggee);
    assert!(
        debuggee
            .debug_children(true)
            .expect("the debuggee took the setting")
    );
    let mut seen = Children::default();
    let child = a_child_held_where_it_forked(&mut debuggee, parent, &mut seen);
    match ask(
        &mut debuggee,
        child,
        Request::Run {
            deadline: Some(Duration::from_millis(200)),
        },
        &mut seen,
    ) {
        Response::Ran(Running::StillRunning { .. }) => {}
        other => panic!("a thread of the child's waits for the test: {other:?}"),
    }

    // asked until the first thread has gone
    let until = Instant::now() + LONG_ENOUGH;
    loop {
        let census = match ask(
            &mut debuggee,
            child,
            Request::Threads {
                settle: Duration::ZERO,
            },
            &mut seen,
        ) {
            Response::Threads(census) => census,
            other => panic!("a census was answered with {other:?}"),
        };
        if census.threads.len() == 1 {
            break;
        }
        assert!(
            Instant::now() < until,
            "the thread that forked never ended: {census:?}"
        );
        std::thread::sleep(Duration::from_millis(5));
    }

    std::fs::write(fixture.directory().join("go"), "x").expect("the child was told to go");
    until_sessions(&mut debuggee, child, 3, &mut seen);
    let grandchild = the_new_one(&debuggee, &[parent, child]);
    is_held_where_it_forked(&mut debuggee, grandchild, &mut seen);
    // nothing of the child is held, so this is answered on a second thread of the
    // agent's. the fork took the one before it off, and this one is still there when the
    // child's last thread ends, so it has to leave the process as well
    match ask(
        &mut debuggee,
        child,
        Request::Threads {
            settle: Duration::ZERO,
        },
        &mut seen,
    ) {
        Response::Threads(_) => {}
        other => panic!("a census was answered with {other:?}"),
    }

    let over = run_in(&mut debuggee, grandchild, &mut seen);
    assert!(matches!(over, Running::Ended { .. }), "{over:?}");
    let over = ends(&mut debuggee, child, &mut seen);
    assert!(matches!(over, Running::Ended { .. }), "{over:?}");
    let over = ends(&mut debuggee, parent, &mut seen);
    assert!(
        matches!(&over, Running::Exited { status, .. } if status.success()),
        "{over:?}"
    );
    for generation in ["child", "grandchild"] {
        assert_eq!(
            std::fs::read_to_string(fixture.directory().join(generation))
                .expect("each generation is waited for by the one above it"),
            "0",
            "{generation}"
        );
    }
}

/// a launched program whose main thread ends by itself
///
/// macos only, because of how the program does it. on linux `pthread_exit`
/// unwinds the thread's stack, and under bpd that stack holds the agent's own
/// entry point, which is rust
#[cfg(target_os = "macos")]
const ENDS_ITS_MAIN_THREAD: &str = r#"import _thread
import ctypes
import pathlib
import signal
import time

HERE = pathlib.Path(__file__).parent
signal.alarm(120)


def later():
    time.sleep(0.3)
    (HERE / "later").write_text("ran to its end")


_thread.start_new_thread(later, ())
ctypes.CDLL(None).pthread_exit(None)
"#;

#[cfg(target_os = "macos")]
#[test]
fn a_program_that_ends_its_main_thread_ends_with_its_last_one() {
    let fixture = Fixture::new("ender", ENDS_ITS_MAIN_THREAD);
    let mut debuggee = launch(&fixture);
    let mut seen = Children::default();
    match run(&mut debuggee, &mut seen) {
        Running::Exited { status, .. } => assert!(status.success(), "{status}"),
        other => panic!("the program's last thread has ended: {other:?}"),
    }
    assert!(fixture.directory().join("later").exists());
}

/// a single-threaded program that forks when the test says so, and records the
/// warnings its own fork raised
///
/// single-threaded is the point: it is the program cpython does **not** warn
/// about, so a debugger thread left on the process is the one difference it
/// could see
const FORKS_WHEN_TOLD: &str = r#"import os
import pathlib
import signal
import time
import warnings

HERE = pathlib.Path(__file__).parent
signal.alarm(120)

while not (HERE / "go").exists():
    time.sleep(0.002)

with warnings.catch_warnings(record=True) as caught:
    warnings.simplefilter("always")
    pid = os.fork()
    if pid == 0:
        os._exit(0)
    os.waitpid(pid, 0)

(HERE / "warnings").write_text(repr([warning.category.__name__ for warning in caught]))
"#;

#[test]
fn a_program_asked_about_while_it_ran_forks_as_it_would_have() {
    assert!(FORKS_WHEN_TOLD.contains(WATCHDOG));

    let bare = Fixture::new("forker", FORKS_WHEN_TOLD);
    std::fs::write(bare.directory().join("go"), "x").expect("the bare run was told to go");
    let ran_bare = bare.run(interpreter(), Form::Script, &[]);
    assert!(
        ran_bare.success,
        "the baseline failed on its own: {}",
        ran_bare.stderr
    );
    let bare_warnings = std::fs::read_to_string(bare.directory().join("warnings"))
        .expect("the bare run wrote what its fork raised");
    assert_eq!(
        bare_warnings, "[]",
        "a single-threaded fork raises nothing on this interpreter, or the \
         comparison below would be about something else"
    );

    let fixture = Fixture::new("forker", FORKS_WHEN_TOLD);
    let mut debuggee = launch(&fixture);
    let mut seen = Children::default();
    match debuggee.dispatch(
        bpd_core::Addressed::unnamed(Request::Run {
            deadline: Some(Duration::from_millis(50)),
        }),
        &mut seen,
    ) {
        Ok(Response::Ran(Running::StillRunning { .. })) => {}
        other => panic!("the program waits for the test, and the run answered {other:?}"),
    }

    // asked with nothing held, so the agent answers on a thread of its own —
    // which is then a thread of the process, and has to be off it for the fork
    debuggee
        .threads(Duration::ZERO)
        .expect("a running program can be asked what its threads are doing");

    std::fs::write(fixture.directory().join("go"), "x").expect("the debuggee was told to go");
    match debuggee.dispatch(
        bpd_core::Addressed::unnamed(Request::Wait {
            deadline: Some(LONG_ENOUGH),
        }),
        &mut seen,
    ) {
        Ok(Response::Ran(Running::Exited { status, .. })) => {
            assert!(status.success(), "{status}");
        }
        other => panic!("the program did not end: {other:?}"),
    }

    let under_bpd = std::fs::read_to_string(fixture.directory().join("warnings"))
        .expect("the debugged run wrote what its fork raised");
    assert_eq!(
        under_bpd, bare_warnings,
        "the program recorded a different set of warnings for its own fork \
         under bpd than without it. the thread the agent answered a running \
         program on was still on the process when it forked"
    );
}

#[test]
fn a_fork_that_lands_while_a_running_program_is_being_answered_waits_for_the_answer() {
    // the census sleeps between its two samples with the interpreter let go,
    // so for the whole of its settle an answer is **in flight** on the agent's
    // own thread. the program forks in the middle of it. the fork has to wait
    // for that answer — the thread cannot be joined until it has one — and the
    // forking thread holds the GIL the answer needs for its second sample. a
    // stand-down that kept the GIL here would deadlock the program
    assert!(FORKS_WHEN_TOLD.contains(WATCHDOG));
    let settle = Duration::from_millis(1500);

    let fixture = Fixture::new("forker", FORKS_WHEN_TOLD);
    let mut debuggee = launch(&fixture);
    let mut seen = Children::default();
    match debuggee.dispatch(
        bpd_core::Addressed::unnamed(Request::Run {
            deadline: Some(Duration::from_millis(50)),
        }),
        &mut seen,
    ) {
        Ok(Response::Ran(Running::StillRunning { .. })) => {}
        other => panic!("the program waits for the test, and the run answered {other:?}"),
    }

    // told to fork a fifth of the way into the settle, from a thread of the
    // test's own, because the census holds this one until it is answered
    let go = fixture.directory().join("go");
    let teller = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        std::fs::write(go, "x").expect("the debuggee was told to go");
    });
    let census = debuggee
        .threads(settle)
        .expect("the census was answered across the fork rather than deadlocking it");
    teller
        .join()
        .expect("the test's own thread told the program to go");
    assert_eq!(census.settle, settle);

    match debuggee.dispatch(
        bpd_core::Addressed::unnamed(Request::Wait {
            deadline: Some(LONG_ENOUGH),
        }),
        &mut seen,
    ) {
        Ok(Response::Ran(Running::Exited { status, .. })) => {
            assert!(status.success(), "{status}");
        }
        other => panic!("the program did not end: {other:?}"),
    }

    // and the fork it waited for is still one the program cannot tell from a
    // bare one: the answering thread was joined before it, not counted by it
    let under_bpd = std::fs::read_to_string(fixture.directory().join("warnings"))
        .expect("the debugged run wrote what its fork raised");
    assert_eq!(
        under_bpd, "[]",
        "the program is single-threaded, and its fork raised warnings under bpd. \
         the thread the agent answers a running program on was on the process \
         when it forked"
    );
}

/// a program whose rest is run by whichever processes come through it
///
/// it makes no fork of its own: the one there is comes out of something bpd
/// evaluates. a child that is left waiting for the engine never writes its file,
/// and its watchdog ends it. the file is moved into place, so one that is there
/// has what the child wrote in it
const RUN_BY_EACH: &str = r#"import os
import pathlib
import signal
import time

HERE = pathlib.Path(__file__).parent
first = os.getpid()
held = 1
if os.getpid() != first:
    signal.alarm(120)
    (HERE / "writing").write_text(str(os.getppid() == first))
    (HERE / "writing").replace(HERE / "child")
    os._exit(0)
until = time.monotonic() + 20
while not (HERE / "child").exists() and time.monotonic() < until:
    time.sleep(0.01)
"#;

/// run a program to the line whose stop forks
fn held_at_the_line(debuggee: &mut Debuggee, at: SessionId, seen: &mut Children) -> bpd_core::Stop {
    match run_in(debuggee, at, seen) {
        Running::Stopped { stop, .. } => stop,
        other => panic!("the program stops at its breakpoint: {other:?}"),
    }
}

/// the breakpoint those stops are made by
fn at_the_line(fixture: &Fixture) -> SourceBreakpoint {
    SourceBreakpoint::at(1, fixture.path(), line_of(RUN_BY_EACH, "held = 1"))
}

const FORKS: &str = "__import__('os').fork()";

fn fork_at(debuggee: &mut Debuggee, at: SessionId, stop: u64, seen: &mut Children) {
    let answered = ask(
        debuggee,
        at,
        Request::Evaluate {
            frame: bpd_core::FrameId { stop, depth: 0 },
            expression: FORKS.to_string(),
            detail: Detail::default(),
            statements: false,
        },
        seen,
    );
    match answered {
        Response::Evaluated(Evaluated::Value { value }) => match value.content {
            Content::Int { text, .. } => assert_ne!(text, "0", "the child answered"),
            other => panic!("the parent is answered with the child's pid: {other:?}"),
        },
        other => panic!("the expression was answered with {other:?}"),
    }
}

#[test]
fn the_child_of_a_fork_an_expression_made_goes_on_with_the_program() {
    let fixture = Fixture::new("forked", RUN_BY_EACH);
    let mut debuggee = launch(&fixture);
    let mut seen = Children::default();
    let session = the_only_session(&debuggee);
    armed(
        &debuggee
            .set_breakpoints(vec![at_the_line(&fixture)])
            .expect("the breakpoint was set"),
    );
    let held = held_at_the_line(&mut debuggee, session, &mut seen);
    fork_at(&mut debuggee, session, held.stop, &mut seen);

    let child = fixture.directory().join("child");
    let until = Instant::now() + LONG_ENOUGH;
    while !child.exists() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        std::fs::read_to_string(&child).ok().as_deref(),
        Some("True"),
        "the child came out of the expression and ran the rest of the program, \
         rather than waiting to be asked something else"
    );
    let ended = run_in(&mut debuggee, session, &mut seen);
    assert!(
        matches!(&ended, Running::Exited { status, .. } if status.success()),
        "{ended:?}"
    );
}

#[test]
fn a_child_forked_by_the_condition_of_a_breakpoint_is_not_held_by_it() {
    let fixture = Fixture::new("forked", RUN_BY_EACH);
    let mut debuggee = launch(&fixture);
    let mut seen = Children::default();
    let session = the_only_session(&debuggee);
    let mut breakpoint = at_the_line(&fixture);
    // true in both processes, and nothing could let the child go
    breakpoint.condition = Some(format!("{FORKS} >= 0"));
    armed(
        &debuggee
            .set_breakpoints(vec![breakpoint])
            .expect("the breakpoint was set"),
    );
    held_at_the_line(&mut debuggee, session, &mut seen);
    let ended = run_in(&mut debuggee, session, &mut seen);
    assert!(
        matches!(&ended, Running::Exited { status, .. } if status.success()),
        "{ended:?}"
    );
    assert!(
        fixture.directory().join("child").exists(),
        "the child is held at a stop nobody was told of"
    );
}

#[test]
fn a_debugged_child_does_not_answer_the_expression_its_parent_was_asked() {
    let fixture = Fixture::new("forked", RUN_BY_EACH);
    let mut debuggee = launch(&fixture);
    let mut seen = Children::default();
    let parent = the_only_session(&debuggee);
    debuggee
        .debug_children(true)
        .expect("forked children are debugged");
    armed(
        &debuggee
            .set_breakpoints(vec![at_the_line(&fixture)])
            .expect("the breakpoint was set"),
    );
    let held = held_at_the_line(&mut debuggee, parent, &mut seen);
    fork_at(&mut debuggee, parent, held.stop, &mut seen);
    until_sessions(&mut debuggee, parent, 2, &mut seen);
    let child = the_new_one(&debuggee, &[parent]);

    // held inside the expression it was forked by
    let first = ask(
        &mut debuggee,
        child,
        Request::Wait {
            deadline: Some(LONG_ENOUGH),
        },
        &mut seen,
    );
    assert!(
        matches!(
            &first,
            Response::Ran(Running::Stopped { stop, .. })
                if matches!(stop.reason, StopReason::Forked { .. })
        ),
        "{first:?}"
    );
    // the child's session is told how the child ends and nothing before it
    let ended = run_in(&mut debuggee, child, &mut seen);
    assert!(matches!(ended, Running::Ended { .. }), "{ended:?}");
    assert!(fixture.directory().join("child").exists());
    let ended = run_in(&mut debuggee, parent, &mut seen);
    assert!(
        matches!(&ended, Running::Exited { status, .. } if status.success()),
        "{ended:?}"
    );
}

/// a fork whose child has no descriptor left to open a session with, and a
/// stderr whose reader has gone
const A_CHILD_THAT_CANNOT_SAY_SO: &str = r#"import os, resource, signal, sys
signal.alarm(120)
said = open(os.path.join(os.path.dirname(os.path.abspath(__file__)), "child"), "w")
reads, writes = os.pipe()
os.close(reads)
stderr = os.dup(2)
os.dup2(writes, 2)
soft, hard = resource.getrlimit(resource.RLIMIT_NOFILE)
resource.setrlimit(resource.RLIMIT_NOFILE, (3, hard))
pid = os.fork()
if pid == 0:
    print(sys.monitoring.get_tool(sys.monitoring.DEBUGGER_ID), file=said, flush=True)
    os._exit(0)
resource.setrlimit(resource.RLIMIT_NOFILE, (soft, hard))
os.dup2(stderr, 2)
os.waitpid(pid, 0)
"#;

#[test]
fn a_child_that_can_neither_be_debugged_nor_say_so_is_not_left_instrumented() {
    assert!(A_CHILD_THAT_CANNOT_SAY_SO.contains(WATCHDOG));
    let fixture = Fixture::new("cannot_say_so", A_CHILD_THAT_CANNOT_SAY_SO);
    let mut debuggee = launch(&fixture);
    let parent = the_only_session(&debuggee);
    debuggee
        .debug_children(true)
        .expect("forked children are debugged");
    let mut seen = Children::default();
    let ended = run_in(&mut debuggee, parent, &mut seen);
    assert!(
        matches!(&ended, Running::Exited { status, .. } if status.success()),
        "{ended:?}"
    );
    assert_eq!(
        std::fs::read_to_string(fixture.directory().join("child")).expect("the child ran"),
        "None\n",
        "the tool the child was left with"
    );
}

/// a child forked by a thread that outlived the main one, whose end is this connection's
const FORKS_ONCE_ITS_MAIN_THREAD_HAS_ENDED: &str = r#"import os, signal, socket, sys, threading, time
signal.alarm(120)

def forks():
    # `threading` says the main thread has ended once it waits for this one
    while threading.main_thread().is_alive():
        time.sleep(0.005)
    if os.fork() == 0:
        signal.alarm(120)
        alive = socket.create_connection(("127.0.0.1", int(sys.argv[1])))
        time.sleep(300)
    os.wait()

threading.Thread(target=forks).start()
"#;

#[test]
fn a_child_forked_once_the_main_thread_has_ended_ends_with_its_debugger() {
    assert!(FORKS_ONCE_ITS_MAIN_THREAD_HAS_ENDED.contains(WATCHDOG));
    let fixture = Fixture::new("forks_at_the_end", FORKS_ONCE_ITS_MAIN_THREAD_HAS_ENDED);
    let listener =
        std::net::TcpListener::bind(("127.0.0.1", 0)).expect("a loopback port can be listened on");
    let port = listener
        .local_addr()
        .expect("a listener has an address")
        .port();
    let mut debuggee = match bpd_engine::launch(
        interpreter(),
        &bpd_engine::Program::Script(fixture.path()),
        &[port.to_string().into()],
    ) {
        Ok(Launched::Stopped(debuggee)) => debuggee,
        other => panic!("the debuggee did not stop at its start: {other:?}"),
    };
    let parent = the_only_session(&debuggee);
    debuggee
        .debug_children(true)
        .expect("forked children are debugged");
    let mut seen = Children::default();
    let child = a_child_held_where_it_forked(&mut debuggee, parent, &mut seen);
    match ask(
        &mut debuggee,
        child,
        Request::Run {
            deadline: Some(Duration::from_millis(200)),
        },
        &mut seen,
    ) {
        Response::Ran(Running::StillRunning { .. }) => {}
        other => panic!("the child waits for the test: {other:?}"),
    }
    let (mut alive, _) = listener.accept().expect("the child connected");

    // the engine ends the program it launched with itself, and nothing but the child's own
    // agent ends the child
    drop(debuggee);
    alive
        .set_read_timeout(Some(LONG_ENOUGH))
        .expect("a connected socket takes a read timeout");
    let read = std::io::Read::read(&mut alive, &mut [0]);
    assert!(
        matches!(read, Ok(0)),
        "the child outlived its debugger: {read:?}"
    );
}

/// a fork that waits for the import lock, which a held thread has
///
/// this fork handler is not the last thing the fork does before it waits: the
/// agent's own runs after it, and cpython takes the lock after that
const FORKS_WHILE_THE_IMPORT_LOCK_IS_HELD: &str = r#"import _imp, os, pathlib, signal, threading
signal.alarm(30)
HERE = pathlib.Path(__file__).parent
os.register_at_fork(before=lambda: (HERE / "forking").write_text(""))
held = threading.Event()


def imports():
    _imp.acquire_lock()
    held.set()
    inside = "an import"  # held
    _imp.release_lock()


thread = threading.Thread(target=imports)
thread.start()
held.wait()
pid = os.fork()
if pid == 0:
    os._exit(0)
os.waitpid(pid, 0)
thread.join()
"#;

#[test]
fn a_thread_held_with_the_import_lock_is_still_answered_while_a_fork_waits_for_it() {
    let source = FORKS_WHILE_THE_IMPORT_LOCK_IS_HELD;
    let fixture = Fixture::new("forker", source);
    let mut debuggee = launch(&fixture);
    armed(
        &debuggee
            .set_breakpoints(vec![SourceBreakpoint::at(
                1,
                fixture.path(),
                line_of(source, "# held"),
            )])
            .expect("the breakpoint set was answered"),
    );
    let mut seen = Children::default();
    let stop = match run(&mut debuggee, &mut seen) {
        Running::Stopped { stop, .. } => stop,
        other => panic!("the thread has a breakpoint and the session answered {other:?}"),
    };

    let deadline = Instant::now() + LONG_ENOUGH;
    while !fixture.directory().join("forking").exists() {
        assert!(Instant::now() < deadline, "the program never forked");
        std::thread::sleep(Duration::from_millis(5));
    }
    // long enough for the fork to be waiting for the lock. nothing says when it is
    std::thread::sleep(A_MOMENT);

    let stack = debuggee
        .stack(stop.stop, Some(1))
        .expect("the held thread is asked while the fork waits for it");
    assert_eq!(stack.frames[0].line, line_of(source, "# held"));
    match run(&mut debuggee, &mut seen) {
        Running::Exited { status, .. } => assert!(status.success(), "{status}"),
        other => panic!("the thread was let go and the program did not end: {other:?}"),
    }
}

/// a program that forks out of a native call, which is the one place a thread can be
/// when the world is stopped and go on to fork
///
/// `{fork}` is how. the call is an `open` of a fifo, which waits for the test to open
/// the other end
const FORKS_OUT_OF_A_CALL: &str = r#"import ctypes, os, pathlib, signal, threading
signal.alarm(60)
HERE = pathlib.Path(__file__).parent
# looked up here, because `ctypes` looks one up in python, where a stopped world holds it
copy = ctypes.PyDLL(None).fork
os.mkfifo(HERE / "go")


def works():
    inside = "a thread"  # held


thread = threading.Thread(target=works)
thread.start()
pid = (os.open(HERE / "go", os.O_RDONLY), {fork})[1]
if pid == 0:
    signal.alarm(60)
    (HERE / "child").write_text("")
    os._exit(0)
os.waitpid(pid, 0)
thread.join()
"#;

#[test]
fn a_child_forked_while_the_world_is_stopped_is_not_stopped_with_it() {
    a_child_of_a_stopped_world_runs("os.fork()", false);
}

#[test]
fn a_debugged_child_forked_while_the_world_is_stopped_is_let_go_on_its_own() {
    a_child_of_a_stopped_world_runs("os.fork()", true);
}

#[test]
fn a_copy_python_was_not_told_of_is_not_stopped_with_the_world_either() {
    a_child_of_a_stopped_world_runs("copy()", false);
}

/// fork while the world is stopped, and require the child to run to its end while the
/// parent's world still is
fn a_child_of_a_stopped_world_runs(fork: &str, debugged: bool) {
    let source = FORKS_OUT_OF_A_CALL.replace("{fork}", fork);
    let fixture = Fixture::new("forker", &source);
    let mut debuggee = launch(&fixture);
    let parent = the_only_session(&debuggee);
    assert_eq!(
        debuggee
            .debug_children(debugged)
            .expect("the debuggee took the setting"),
        debugged
    );
    armed(
        &debuggee
            .set_breakpoints(vec![SourceBreakpoint::at(
                1,
                fixture.path(),
                line_of(&source, "# held"),
            )])
            .expect("the breakpoint set was answered"),
    );
    let mut seen = Children::default();
    let stop = match run(&mut debuggee, &mut seen) {
        Running::Stopped { stop, .. } => stop,
        other => panic!("the thread has a breakpoint and the session answered {other:?}"),
    };
    waits_in_its_call(&mut debuggee, stop.thread, line_of(&source, "os.open("));
    let stopped = debuggee
        .stop_the_world(stop.stop, A_MOMENT)
        .expect("the held thread stopped the world");
    assert_eq!(
        stopped.native.len(),
        1,
        "the main thread is in its call, or this is about nothing: {stopped:?}"
    );

    std::fs::write(fixture.directory().join("go"), "").expect("the main thread is let on");
    if debugged {
        // the held thread is asked something for as long as it takes, because a session
        // that joins is looked for from inside a wait
        let deadline = Instant::now() + LONG_ENOUGH;
        while debuggee.sessions().len() < 2 {
            assert!(Instant::now() < deadline, "the child never joined");
            until_joined(&mut debuggee, parent, &mut seen);
        }
        let child = the_new_one(&debuggee, &[parent]);
        match ask(
            &mut debuggee,
            child,
            Request::Wait {
                deadline: Some(LONG_ENOUGH),
            },
            &mut seen,
        ) {
            Response::Ran(Running::Stopped { .. }) => {}
            other => panic!("the child is held where it forked: {other:?}"),
        }
        match run_in(&mut debuggee, child, &mut seen) {
            Running::Ended { .. } => {}
            other => panic!("the child was let go and did not end: {other:?}"),
        }
    }
    let deadline = Instant::now() + LONG_ENOUGH;
    while !fixture.directory().join("child").exists() {
        assert!(
            Instant::now() < deadline,
            "the child is stopped with its parent's world, and nothing in it can let it go"
        );
        std::thread::sleep(Duration::from_millis(5));
    }

    match run_in(&mut debuggee, parent, &mut seen) {
        Running::Exited { status, .. } => assert!(status.success(), "{status}"),
        other => panic!("the world was let go and the program did not end: {other:?}"),
    }
}

/// wait for the thread that is not `held` to be inside the call on `line`
///
/// it is let go by the start of the held one, and until it gets there it is still running
/// python, which a stopped world rightly holds
fn waits_in_its_call(debuggee: &mut Debuggee, held: u64, line: u32) {
    let mut last = None;
    for _ in 0..100 {
        let census = debuggee
            .threads(Duration::from_millis(50))
            .expect("the threads were reported on");
        let waits = census.threads.iter().any(|state| {
            state.thread != held
                && state.progress == Progress::Still
                && state.at.as_ref().is_some_and(|at| at.line == line)
        });
        if waits {
            return;
        }
        last = Some(census);
    }
    panic!("the main thread never waited on line {line}: {last:?}");
}

/// look once at whether another session has joined
fn until_joined(debuggee: &mut Debuggee, at: SessionId, seen: &mut Children) {
    match ask(
        debuggee,
        at,
        Request::Wait {
            deadline: Some(Duration::from_millis(100)),
        },
        seen,
    ) {
        Response::Ran(Running::StillRunning { .. } | Running::Stopped { .. }) => {}
        other => panic!("a wait on the stopped parent was answered with {other:?}"),
    }
}

/// a stop at which something evaluated makes a copy of the process that python is not
/// told of. the copy is the held thread, and goes on from the held line
const COPIED_AT_A_STOP: &str = r#"import ctypes, os, signal
signal.alarm(30)
LIBC = ctypes.PyDLL(None)
PARENT = os.getpid()
made = []
here = "at the stop"  # held
if os.getpid() != PARENT:
    os._exit(7)
_, status = os.waitpid(made[0], 0)
os._exit(os.waitstatus_to_exitcode(status))
"#;

#[test]
fn a_copy_made_by_what_a_held_thread_evaluates_goes_on_with_the_program() {
    let source = COPIED_AT_A_STOP;
    let fixture = Fixture::new("forker", source);
    let mut debuggee = launch(&fixture);
    armed(
        &debuggee
            .set_breakpoints(vec![SourceBreakpoint::at(
                1,
                fixture.path(),
                line_of(source, "# held"),
            )])
            .expect("the breakpoint set was answered"),
    );
    let mut seen = Children::default();
    let stop = match run(&mut debuggee, &mut seen) {
        Running::Stopped { stop, .. } => stop,
        other => panic!("the line has a breakpoint and the session answered {other:?}"),
    };
    let frame = debuggee
        .stack(stop.stop, Some(1))
        .expect("the held thread walked its own stack")
        .frames[0]
        .id;
    debuggee
        .evaluate(frame, "made.append(LIBC.fork())", Detail::default())
        .expect("the held thread evaluated it");
    match run(&mut debuggee, &mut seen) {
        Running::Exited { status, .. } => assert_eq!(status.code(), Some(7), "{status}"),
        other => panic!("the copy waited at its parent's stop, and its parent for it: {other:?}"),
    }
}
