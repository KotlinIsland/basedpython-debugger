//! a step lands where it says it landed, on the thread it was asked about
//!
//! "it stepped" is as easy to claim wrongly as "it stopped", and the ways of
//! getting it wrong all look right in a single-call test: a step that followed
//! a *code object* rather than a frame steps into a recursive call and into the
//! second generator built from the same function, and a step that treated a
//! `yield` as a return lands in the event loop
//!
//! so nothing here takes the agent's word for where the program got to. the
//! fixtures write a marker file from inside the calls that a step is or is not
//! supposed to enter, and every landing is checked against which of them exist

use std::ffi::OsString;
use std::path::Path;
use std::time::{Duration, Instant};

use bpd_core::python::Capabilities;
use bpd_core::{
    Again, Binding, Detail, Evaluated, Jump, Resolved, Restarted, Running, SourceBreakpoint,
    StepKind, Stop, StopReason,
};
use bpd_engine::{Debuggee, Launched};
use bpd_test::debuggee::{Fixture, line_of};
use bpd_test::trace::Trace;

/// how long a test waits for a side effect it expects to happen
const PATIENCE: Duration = Duration::from_secs(30);

/// one function calling another, a recursion, two generators of the same
/// function, a coroutine awaited twice, a raise caught by the caller, and an
/// inlined comprehension
///
/// every call a step might enter writes a marker as it goes, so a test can say
/// whether the program really went in there rather than asking the debugger
const PROGRAM: &str = r#"import asyncio
import pathlib

HERE = str(pathlib.Path(__file__).parent)


def note(name):
    with open(HERE + "/" + name, "w") as handle:
        handle.write("x")


def helper(value):
    inside = value * 2
    note("helper_ran")
    return inside


def recurse(n):
    if n == 0:
        return 0
    deeper = recurse(n - 1)
    return deeper + n


def counter(tag):
    step_one = tag
    yield step_one
    step_two = tag
    yield step_two


def two_generators():
    left = counter("left")
    right = counter("right")
    started = next(left)
    other = next(right)
    resumed = next(left)
    return started, other, resumed


def raiser():
    note("raiser_ran")
    raise ValueError("from raiser")


def catching():
    try:
        raiser()
    except ValueError:
        caught = 1
    return caught


async def leaf(tag):
    marker = tag
    await asyncio.sleep(0)
    return marker


async def both():
    first = await leaf("first")
    second = await leaf("second")
    return first, second


def squares(items):
    squared = [
        item * item
        for item in items
    ]
    return squared


def main():
    stop_here = 1
    doubled = helper(4)
    after_helper = doubled + 1
    recursed = recurse(2)
    generated = two_generators()
    caught = catching()
    awaited = asyncio.run(both())
    computed = squares([1, 2])
    note("main_finished")
    return after_helper, recursed, generated, caught, awaited, computed


started = 1
main()
"#;

/// a function reached twice, so the second visit finds its own lines disabled
///
/// the first pass over it returns `DISABLE` for every line that is not the
/// breakpoint, and PEP 669 has no per-location undo. a step that did not
/// restart the process's events would never be offered `middle` again
const TWICE: &str = r"def twice(n):
    entered = n
    middle = entered + 1
    tail = middle + 1
    return tail


twice(1)
twice(2)
";

/// a call in tail position, three frames deep
///
/// cpython covers the call, the pop of its result and the implicit return with
/// **one** line table entry, so a frame returning into one of these produces no
/// further line event in the caller. a step that waited for a line rather than
/// for the return followed every caller out in turn and let the program finish
/// a call chain whose innermost frame ends in a builtin
///
/// the builtin is `len` rather than `print`, and that is not arbitrary:
/// **`print` enters python on windows.** writing to a console there goes
/// through `encodings/cp1252.py`, so a step in on it lands in the codec — which
/// is bpd stepping into the code that really was called, and a fixture claiming
/// "a step in has nothing to enter" that is only true on unix. measured: the
/// step landed in `Lib\encodings\cp1252.py` line 19
///
/// `len` calls no python at all on any platform, which is what this needs
const TAIL: &str = r#"import pathlib

HERE = pathlib.Path(__file__).parent


def note(name):
    (HERE / name).write_text("x")


def deepest():
    reached = 1
    note("deepest_ran")
    len("deepest")  # a builtin, so a step in has nothing to enter


def middle():
    deepest()  # the only statement of middle


def outer():
    middle()  # the only statement of outer


outer()  # the last call of the module
note("program_finished")
"#;

/// two threads inside the **same** function, so a step armed on one of them is
/// offered lines the other is running
const SHARED: &str = r#"import pathlib, threading, time

HERE = pathlib.Path(__file__).parent


def touch(name):
    (HERE / name).write_text("x")


def announce(name):
    (HERE / ("ident_" + name)).write_text(str(threading.get_ident()))


def wait_for(name):
    path = HERE / name
    deadline = time.monotonic() + 120
    while not path.exists():
        if time.monotonic() > deadline:
            raise SystemExit("the test never created " + name)
        time.sleep(0.002)


def gate(tag):
    if tag == "main":
        touch("gating")
        wait_for("go")
    return tag


def shared(tag):
    a = tag
    b = gate(tag)
    c = b
    return c


def spin():
    announce("spin")
    touch("spin_started")
    while not (HERE / "stop").exists():
        shared("worker")
        if (HERE / "gating").exists():
            touch("spun_while_gated")
    touch("spin_done")


announce("main")
thread = threading.Thread(target=spin)
thread.start()
wait_for("spin_started")
result = shared("main")
touch("finished")
thread.join()
"#;

/// a program that does nothing but go round a loop until a file appears
const SPINNING: &str = r#"import pathlib, threading

HERE = pathlib.Path(__file__).parent
(HERE / "ident_main").write_text(str(threading.get_ident()))
(HERE / "running").write_text("x")
while not (HERE / "stop").exists():
    spun = 1
(HERE / "finished").write_text("x")
"#;

fn interpreter() -> &'static Capabilities {
    bpd_test::agent::matching_interpreter()
}

/// a debuggee and the record of everything asked of it
///
/// the two travel together because a stepping failure is diagnosed from the
/// pair. a step that lands in the wrong place says nothing on its own — it is
/// wrong only relative to where the thread started and what was asked for — so
/// every helper here writes to the trace, and every check prints it
struct Driven {
    debuggee: Debuggee,
    trace: Trace,
}

impl Driven {
    /// the stack, straight through — reading one is not a step
    fn the_stack(&mut self, top: Option<u32>) -> bpd_engine::Result<bpd_core::Stack> {
        self.debuggee.the_stack(top)
    }

    /// what is held right now
    fn held(&self) -> Vec<Stop> {
        self.debuggee.held()
    }

    /// arm a pause, recorded because it changes what a later stop means
    fn pause(&mut self) -> bpd_engine::Result<Vec<u64>> {
        self.trace.asked("pause");
        self.debuggee.pause()
    }

    /// let every held thread go
    fn resume_all(&mut self) -> bpd_engine::Result<Vec<u64>> {
        self.trace.asked("resume all");
        self.debuggee.resume_all()
    }

    /// replace the breakpoint set, recorded because a stop later is only
    /// explicable against what was armed when it happened
    fn set_breakpoints(
        &mut self,
        breakpoints: Vec<SourceBreakpoint>,
    ) -> bpd_engine::Result<Vec<Resolved>> {
        self.trace
            .asked(format!("set {} breakpoint(s)", breakpoints.len()));
        self.debuggee.set_breakpoints(breakpoints)
    }

    /// resume everything and wait, recording the outcome
    ///
    /// # errors
    ///
    /// whatever the debuggee answers with, unchanged
    fn run(&mut self) -> bpd_engine::Result<Running> {
        self.trace.run(&mut self.debuggee)
    }

    /// wait for what is already in motion, recording the outcome
    ///
    /// # errors
    ///
    /// whatever the debuggee answers with, unchanged
    fn wait(&mut self) -> bpd_engine::Result<Running> {
        self.trace.wait(&mut self.debuggee)
    }

    /// ask for a step without waiting for it
    ///
    /// what a test uses when the interesting part is what happens *instead* of
    /// the step landing — a breakpoint inside the call it steps over
    ///
    /// # errors
    ///
    /// whatever the debuggee answers with, unchanged
    fn the_step(&mut self, kind: StepKind) -> bpd_engine::Result<Vec<u64>> {
        self.trace.asked(kind);
        self.debuggee.the_step(kind)
    }
}

fn launch(fixture: &Fixture) -> Driven {
    match bpd_engine::launch(
        interpreter(),
        &bpd_engine::Program::Script(fixture.path()),
        &[] as &[OsString],
    ) {
        Ok(Launched::Stopped(debuggee)) => Driven {
            debuggee,
            trace: Trace::default(),
        },
        Ok(Launched::ExitedBeforeStopping(status)) => {
            panic!("the debuggee exited with {status} instead of stopping")
        }
        Err(error) => panic!("the debuggee did not launch: {error}"),
    }
}

/// stop the program on `line`, and take the breakpoint back off again
///
/// every step test starts from a stop and then wants nothing else to interfere:
/// a breakpoint left set would fire again inside the call a step runs, and the
/// test would be measuring the breakpoint rather than the step
fn held_at(driven: &mut Driven, file: &Path, line: u32) -> Stop {
    let resolved = driven
        .set_breakpoints(vec![SourceBreakpoint::at(1, file, line)])
        .expect("the breakpoint request was answered");
    match &resolved[0].binding {
        Binding::Bound { line: bound, .. } | Binding::BoundInTemplate { line: bound, .. } => {
            assert_eq!(
                *bound, line,
                "the fixture line has to be executable, or the test is about a \
             different line than it says"
            );
        }
        Binding::Unbound { reason } => panic!("the breakpoint did not bind: {reason}"),
        Binding::Watching { .. } | Binding::WatchingAttribute { .. } => {
            unreachable!("breakpoint 1 is a source breakpoint")
        }
    }

    let stop = match driven.run() {
        Ok(Running::Stopped { stop, .. }) => stop,
        Ok(other) => panic!(
            "expected a breakpoint stop, got {other:?}\n{}",
            driven.trace
        ),
        Err(error) => panic!("the debuggee was not resumed: {error}\n{}", driven.trace),
    };
    driven
        .set_breakpoints(Vec::new())
        .expect("the breakpoint set was cleared");
    stop
}

/// step the only held thread and require that it landed
fn stepped(driven: &mut Driven, kind: StepKind) -> Stop {
    let Driven { debuggee, trace } = driven;
    trace.stepped(debuggee, kind)
}

/// where a step landed, or what the stop turned out to be instead
fn landing<'a>(driven: &Driven, stop: &'a Stop) -> (StepKind, &'a str, u32) {
    match &stop.reason {
        StopReason::Stepped { kind, file, line } => (*kind, file.as_str(), *line),
        other => panic!(
            "expected a step to have landed, got {other:?}\n{}",
            driven.trace
        ),
    }
}

/// require that a step landed on `line`
///
/// a function rather than an `assert_eq!` in each test, and that is the whole
/// point of the trace: a comparison written in the test body prints the two
/// numbers and nothing else, and the two numbers are never what says why. going
/// through here means every landing check in this file carries the sequence
/// that produced it, including the ones nobody has written yet
fn landed_on(driven: &Driven, stop: &Stop, line: u32) {
    let (_, _, landed) = landing(driven, stop);
    assert_eq!(
        landed, line,
        "the step landed on line {landed} and should have landed on {line}\n{}",
        driven.trace
    );
}

/// require the kind a step landed as
fn landed_as(driven: &Driven, stop: &Stop, kind: StepKind) {
    let (landed, _, _) = landing(driven, stop);
    assert_eq!(
        landed, kind,
        "the stop is a {landed} and should have been a {kind}\n{}",
        driven.trace
    );
}

/// `co_qualname` of the frame the held thread is in
fn function(driven: &mut Driven) -> String {
    let stack = driven.the_stack(Some(1)).expect("the stack was answered");
    stack.frames[0].name().to_string()
}

/// what an expression is worth in the frame that is held
fn value_of(driven: &mut Driven, expression: &str) -> String {
    let frame = driven
        .the_stack(Some(1))
        .expect("the stack was answered")
        .frames[0]
        .id;
    match driven
        .debuggee
        .evaluate(frame, expression, Detail::default())
        .expect("the expression was evaluated")
    {
        Evaluated::Value { value } => format!("{:?}", value.content),
        Evaluated::Raised { error } => panic!("`{expression}` raised {error}"),
    }
}

/// resume everything and require that the program finishes successfully
fn to_exit(driven: &mut Driven) {
    match driven.run() {
        Ok(Running::Exited { status, .. }) => assert!(
            status.success(),
            "the program exited with {status}\n{}",
            driven.trace
        ),
        Ok(other) => panic!(
            "expected the program to finish, got {other:?}\n{}",
            driven.trace
        ),
        Err(error) => panic!("the debuggee was not resumed: {error}\n{}", driven.trace),
    }
}

fn tell(fixture: &Fixture, name: &str) {
    std::fs::write(fixture.directory().join(name), "x")
        .unwrap_or_else(|error| panic!("could not write {name}: {error}"));
}

fn ran(fixture: &Fixture, name: &str) -> bool {
    fixture.directory().join(name).exists()
}

/// wait until the program produces a side effect, or say what never happened
fn expect(fixture: &Fixture, name: &str) {
    let deadline = Instant::now() + PATIENCE;
    while !ran(fixture, name) {
        assert!(
            Instant::now() < deadline,
            "the program never wrote `{name}`, so whatever was supposed to \
             produce it was not running"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// the identity a thread of the program announced for itself
fn ident(fixture: &Fixture, name: &str) -> u64 {
    let path = fixture.directory().join(format!("ident_{name}"));
    std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("`{}` was never written: {error}", path.display()))
        .trim()
        .parse()
        .expect("a thread identity is a number")
}

#[test]
fn a_step_over_a_call_runs_it_and_lands_on_the_next_line() {
    let fixture = Fixture::new("program", PROGRAM);
    let calling = line_of(PROGRAM, "doubled = helper(4)");
    let next = line_of(PROGRAM, "after_helper = doubled + 1");

    let mut driven = launch(&fixture);
    held_at(&mut driven, &fixture.path(), calling);
    assert!(
        !ran(&fixture, "helper_ran"),
        "the program is held before the call, so the call has not happened"
    );

    let stop = stepped(&mut driven, StepKind::Over);
    landed_as(&driven, &stop, StepKind::Over);
    landed_on(&driven, &stop, next);
    assert_eq!(
        Path::new(landing(&driven, &stop).1),
        fixture.path(),
        "the step left the file it started in\n{}",
        driven.trace
    );
    assert_eq!(function(&mut driven), "main");

    // the whole difference between over and in: the call was run, and the
    // program is not inside it
    assert!(
        ran(&fixture, "helper_ran"),
        "a step over runs the call it steps over"
    );

    to_exit(&mut driven);
}

#[test]
fn a_step_in_stops_on_the_first_line_of_the_call() {
    let fixture = Fixture::new("program", PROGRAM);
    let calling = line_of(PROGRAM, "doubled = helper(4)");
    let first = line_of(PROGRAM, "inside = value * 2");

    let mut driven = launch(&fixture);
    held_at(&mut driven, &fixture.path(), calling);

    let stop = stepped(&mut driven, StepKind::In);
    landed_as(&driven, &stop, StepKind::In);
    landed_on(&driven, &stop, first);
    assert_eq!(function(&mut driven), "helper");

    // the proof that it stopped at the *first* line of the callee rather than
    // somewhere inside it: the marker on the line below has not been written
    assert!(
        !ran(&fixture, "helper_ran"),
        "a step in stops before the callee has run anything"
    );

    to_exit(&mut driven);
}

#[test]
fn a_step_in_lands_in_a_function_on_one_line_on_every_call() {
    // it returns a value rather than a constant, because a step out of
    // `return 1` is a different question: 3.13 has an instruction of its own for
    // that, and this is about how the frame is entered
    const ONE_LINE: &str = "def one(value=1): return value  # the callee
for turn in range(3):
    one()  # the call
    after = turn
";
    let fixture = Fixture::new("one_line", ONE_LINE);
    let calling = line_of(ONE_LINE, "one()  # the call");
    let callee = line_of(ONE_LINE, "# the callee");

    let mut driven = launch(&fixture);
    held_at(&mut driven, &fixture.path(), calling);
    for turn in 0..3 {
        let stop = stepped(&mut driven, StepKind::In);
        landed_on(&driven, &stop, callee);
        assert_eq!(function(&mut driven), "one");
        if turn == 2 {
            break;
        }
        let stop = stepped(&mut driven, StepKind::Out);
        landed_on(&driven, &stop, calling);
        for line in [calling + 1, calling - 1, calling] {
            let stop = stepped(&mut driven, StepKind::Over);
            landed_on(&driven, &stop, line);
        }
    }
    to_exit(&mut driven);
}

#[test]
fn a_step_out_from_the_line_the_frame_returns_on_lands_whatever_it_returns() {
    // the thread is held at the instruction that returns, which is what each of
    // these is written for: the step that put it there has let go of the line,
    // and the step out asks for the return from inside the same line's event
    const RETURNS: &str = "def one_line(): return 1

def constant():
    kept = 1
    return 2

def nothing():
    kept = 1
    pass

def spread(value=1):
    kept = 1
    return (
        value
    )

def value(kept=1):
    return kept

for turn in range(2):
    one_line()  # call one_line
    constant()  # call constant
    nothing()  # call nothing
    spread()  # call spread
    value()  # call value
    after = turn
";
    let fixture = Fixture::new("returns", RETURNS);
    let mut driven = launch(&fixture);
    // the function, how many steps over reach its return, and the line that is on
    for (name, over, returning) in [
        ("one_line", 0, "def one_line(): return 1"),
        ("constant", 1, "return 2"),
        ("nothing", 1, "pass"),
        ("spread", 2, "return ("),
        ("value", 0, "return kept"),
    ] {
        let calling = line_of(RETURNS, &format!("# call {name}"));
        held_at(&mut driven, &fixture.path(), calling);
        let mut stop = stepped(&mut driven, StepKind::In);
        for _ in 0..over {
            stop = stepped(&mut driven, StepKind::Over);
        }
        landed_on(&driven, &stop, line_of(RETURNS, returning));
        assert_eq!(function(&mut driven), name);

        let stop = stepped(&mut driven, StepKind::Out);
        landed_as(&driven, &stop, StepKind::Out);
        landed_on(&driven, &stop, calling);
        assert_eq!(function(&mut driven), "<module>", "out of `{name}`");
    }
    to_exit(&mut driven);
}

#[test]
fn a_step_in_on_a_line_that_calls_nothing_is_a_step_over() {
    let fixture = Fixture::new("program", PROGRAM);
    let plain = line_of(PROGRAM, "stop_here = 1");
    let next = line_of(PROGRAM, "doubled = helper(4)");

    let mut driven = launch(&fixture);
    held_at(&mut driven, &fixture.path(), plain);

    let stop = stepped(&mut driven, StepKind::In);
    landed_on(&driven, &stop, next);
    assert_eq!(function(&mut driven), "main");

    to_exit(&mut driven);
}

#[test]
fn a_step_out_finishes_the_frame_and_lands_where_the_call_was_made() {
    let fixture = Fixture::new("program", PROGRAM);
    let inside = line_of(PROGRAM, "inside = value * 2");
    let calling = line_of(PROGRAM, "doubled = helper(4)");

    let mut driven = launch(&fixture);
    held_at(&mut driven, &fixture.path(), inside);
    assert!(!ran(&fixture, "helper_ran"));

    let stop = stepped(&mut driven, StepKind::Out);
    landed_as(&driven, &stop, StepKind::Out);
    landed_on(&driven, &stop, calling);
    assert_eq!(function(&mut driven), "main");

    // out means the frame was finished, not abandoned: the rest of it ran
    assert!(
        ran(&fixture, "helper_ran"),
        "a step out runs the frame it steps out of to its end"
    );

    // and it stops at the call rather than after it. the caller is holding a
    // value it has not stored yet, and this is the only moment that value can
    // be looked at — a step out that ran on to the next line has spent it
    assert_eq!(
        value_of(&mut driven, "'doubled' in locals()"),
        value_of(&mut driven, "False"),
        "the landing is the call site, before what the call returned was stored"
    );

    to_exit(&mut driven);
}

#[test]
fn a_step_out_lands_in_the_caller_when_the_call_was_its_last_statement() {
    let fixture = Fixture::new("tail", TAIL);
    let inside = line_of(TAIL, "reached = 1");
    let in_middle = line_of(TAIL, "the only statement of middle");
    let in_outer = line_of(TAIL, "the only statement of outer");
    let in_module = line_of(TAIL, "the last call of the module");

    let mut driven = launch(&fixture);
    held_at(&mut driven, &fixture.path(), inside);

    // three frames, each of which returns without reaching another line of the
    // one below it. a step out per frame, and each one lands
    for (caller, line) in [
        ("middle", in_middle),
        ("outer", in_outer),
        ("<module>", in_module),
    ] {
        let stop = stepped(&mut driven, StepKind::Out);
        landed_as(&driven, &stop, StepKind::Out);
        landed_on(&driven, &stop, line);
        assert_eq!(function(&mut driven), caller);
        assert!(
            !ran(&fixture, "program_finished"),
            "the step out ran the program to its end instead of landing in \
             `{caller}`\n{}",
            driven.trace
        );
    }

    assert!(
        ran(&fixture, "deepest_ran"),
        "out means the frame was finished, not abandoned"
    );

    to_exit(&mut driven);
}

#[test]
fn a_step_over_the_last_line_of_a_frame_lands_where_the_call_was_made() {
    let fixture = Fixture::new("tail", TAIL);
    let last = line_of(TAIL, "a builtin");
    let in_middle = line_of(TAIL, "the only statement of middle");

    let mut driven = launch(&fixture);
    held_at(&mut driven, &fixture.path(), last);

    // the frame runs out from under the step rather than reaching another line
    // of its own, which is the same landing a step out makes and has to be
    let stop = stepped(&mut driven, StepKind::Over);
    landed_as(&driven, &stop, StepKind::Over);
    landed_on(&driven, &stop, in_middle);
    assert_eq!(function(&mut driven), "middle");
    assert!(
        !ran(&fixture, "program_finished"),
        "the step ran the program to its end instead of landing in `middle`\n{}",
        driven.trace
    );

    to_exit(&mut driven);
}

#[test]
fn a_step_in_on_a_builtin_at_the_end_of_a_frame_lands_where_the_call_was_made() {
    let fixture = Fixture::new("tail", TAIL);
    let last = line_of(TAIL, "a builtin");
    let in_middle = line_of(TAIL, "the only statement of middle");

    let mut driven = launch(&fixture);
    held_at(&mut driven, &fixture.path(), last);

    // `print` has no python frame to enter, so the step in is a step over —
    // and the frame then ends, which is the same landing as every other way of
    // finishing one. the two together are the shape a user meets first
    let stop = stepped(&mut driven, StepKind::In);
    landed_as(&driven, &stop, StepKind::In);
    landed_on(&driven, &stop, in_middle);
    assert_eq!(function(&mut driven), "middle");
    assert!(
        !ran(&fixture, "program_finished"),
        "the step ran the program to its end instead of landing in `middle`\n{}",
        driven.trace
    );

    to_exit(&mut driven);
}

#[test]
fn a_step_over_a_recursive_call_stays_in_the_frame_it_was_made_in() {
    let fixture = Fixture::new("program", PROGRAM);
    let call = line_of(PROGRAM, "deeper = recurse(n - 1)");
    let next = line_of(PROGRAM, "return deeper + n");

    let mut driven = launch(&fixture);
    held_at(&mut driven, &fixture.path(), call);
    assert_eq!(
        value_of(&mut driven, "n"),
        value_of(&mut driven, "2"),
        "the first hit is the outermost call"
    );

    // the recursion re-enters the same code object, so every line of it is a
    // line the step is watching. a step that followed the code object rather
    // than the frame lands on `if n == 0` one level down
    let stop = stepped(&mut driven, StepKind::Over);
    landed_on(&driven, &stop, next);
    assert_eq!(
        value_of(&mut driven, "n"),
        value_of(&mut driven, "2"),
        "it landed in the frame the step was made in, not in a deeper one"
    );

    to_exit(&mut driven);
}

#[test]
fn a_step_over_a_yield_lands_on_the_next_line_of_the_same_generator() {
    let fixture = Fixture::new("program", PROGRAM);
    let first = line_of(PROGRAM, "step_one = tag");
    let yielding = line_of(PROGRAM, "yield step_one");
    let second = line_of(PROGRAM, "step_two = tag");

    let mut driven = launch(&fixture);
    held_at(&mut driven, &fixture.path(), first);
    assert_eq!(
        value_of(&mut driven, "tag"),
        value_of(&mut driven, "'left'"),
        "the first generator to run is the one built first"
    );

    let stop = stepped(&mut driven, StepKind::Over);
    landed_on(&driven, &stop, yielding);

    // the generator is suspended here, the consumer runs on, and a **second**
    // generator of the same function runs both of its first two lines before
    // this one is resumed. a yield is a suspension rather than a return, so the
    // step follows this frame across it
    let stop = stepped(&mut driven, StepKind::Over);
    landed_on(&driven, &stop, second);
    assert_eq!(
        value_of(&mut driven, "tag"),
        value_of(&mut driven, "'left'"),
        "it landed in the generator it was stepping in, not in the other one"
    );

    to_exit(&mut driven);
}

#[test]
fn a_coroutine_awaited_from_two_places_steps_into_the_right_one() {
    let fixture = Fixture::new("program", PROGRAM);
    let awaiting = line_of(PROGRAM, "second = await leaf(\"second\")");
    let first = line_of(PROGRAM, "marker = tag");

    let mut driven = launch(&fixture);
    held_at(&mut driven, &fixture.path(), awaiting);

    // the first `leaf` frame has been freed by now, and cpython hands its
    // address straight back to this one — which is why the step holds the frame
    // rather than its address
    let stop = stepped(&mut driven, StepKind::In);
    landed_on(&driven, &stop, first);
    assert_eq!(function(&mut driven), "leaf");
    assert_eq!(
        value_of(&mut driven, "tag"),
        value_of(&mut driven, "'second'"),
        "the step went into the coroutine the line it was on awaited"
    );

    to_exit(&mut driven);
}

#[test]
fn a_step_over_a_call_that_raises_lands_where_the_caller_catches_it() {
    let fixture = Fixture::new("program", PROGRAM);
    let calling = line_of(PROGRAM, "        raiser()");
    // the `except` line, not the body of it: matching the handler is executable
    // and has a line of its own, so it is the first line this frame reaches
    // after the call it made raised
    let handler = line_of(PROGRAM, "    except ValueError:");

    let mut driven = launch(&fixture);
    held_at(&mut driven, &fixture.path(), calling);
    assert!(!ran(&fixture, "raiser_ran"));

    // the callee is left by an exception rather than by a return, and this
    // frame is not left at all — it catches it. the step lands on the first
    // line the frame reaches afterwards, which is the handler
    let stop = stepped(&mut driven, StepKind::Over);
    landed_on(&driven, &stop, handler);
    assert_eq!(function(&mut driven), "catching");
    assert!(ran(&fixture, "raiser_ran"), "the call really was made");

    to_exit(&mut driven);
}

#[test]
fn stepping_through_an_inlined_comprehension_stays_in_the_enclosing_function() {
    let fixture = Fixture::new("program", PROGRAM);
    let opening = line_of(PROGRAM, "squared = [");

    let mut driven = launch(&fixture);
    held_at(&mut driven, &fixture.path(), opening);

    // list, dict and set comprehensions have been inlined into the function
    // that contains them since cpython 3.12 and PEP 709, so there is no code
    // object of the comprehension's to step into and no `<listcomp>` frame to
    // land in. stepping through one walks the enclosing function's own lines
    let mut walked = Vec::new();
    loop {
        let stop = stepped(&mut driven, StepKind::Over);
        let held = function(&mut driven);
        if held != "squares" {
            assert_eq!(held, "main", "it left `squares` by returning to `main`");
            break;
        }
        walked.push(landing(&driven, &stop).2);
        assert!(
            walked.len() < 20,
            "a comprehension over two items does not take twenty steps: {walked:?}"
        );
    }

    assert!(
        walked.len() > 1,
        "the comprehension has lines of its own to step through, and got {walked:?}"
    );
    to_exit(&mut driven);
}

#[test]
fn a_step_is_offered_a_line_an_earlier_pass_disabled() {
    let fixture = Fixture::new("twice", TWICE);
    let entry = line_of(TWICE, "entered = n");
    let middle = line_of(TWICE, "middle = entered + 1");

    let mut driven = launch(&fixture);
    let resolved = driven
        .set_breakpoints(vec![SourceBreakpoint::at(1, fixture.path(), entry)])
        .expect("the breakpoint request was answered");
    assert!(matches!(resolved[0].binding, Binding::Bound { .. }));

    // the first call runs `middle`, `tail` and `return` with a breakpoint armed
    // in this code object, so each of them tells the interpreter never to offer
    // it again. the second call is where a step has to be offered `middle`
    // anyway, which needs the process-wide restart because PEP 669 has no
    // per-location undo
    for expected in [1, 2] {
        match driven.run().expect("the debuggee was resumed") {
            Running::Stopped { stop, .. } => match &stop.reason {
                StopReason::Breakpoint { line, .. } => assert_eq!(*line, entry),
                other => panic!("expected a breakpoint stop, got {other:?}"),
            },
            other => panic!("expected call {expected} to stop, got {other:?}"),
        }
        if expected == 1 {
            continue;
        }

        // the breakpoint set is deliberately left alone. changing it restarts
        // the process's events on its own, which would undo the disables this
        // test is about and leave it proving nothing
        let stop = stepped(&mut driven, StepKind::Over);
        assert_eq!(
            landing(&driven, &stop).2,
            middle,
            "the line after the breakpoint was disabled by the first call, and \
             a step that was never offered it lands in the caller instead"
        );
        assert_eq!(function(&mut driven), "twice");
    }

    to_exit(&mut driven);
}

#[test]
fn a_breakpoint_reached_while_stepping_is_reported_as_a_breakpoint() {
    let fixture = Fixture::new("program", PROGRAM);
    let calling = line_of(PROGRAM, "doubled = helper(4)");
    let inside = line_of(PROGRAM, "inside = value * 2");

    let mut driven = launch(&fixture);
    held_at(&mut driven, &fixture.path(), calling);

    // a breakpoint inside the call a step is stepping over. it is a stop the
    // client asked for, and reporting it as the step landing would be a
    // breakpoint the client never saw fire
    driven
        .set_breakpoints(vec![SourceBreakpoint::at(7, fixture.path(), inside)])
        .expect("the breakpoint request was answered");

    driven
        .the_step(StepKind::Over)
        .expect("the thread was stepped");
    let stop = match driven.wait().expect("the debuggee was waited on") {
        Running::Stopped { stop, .. } => stop,
        other => panic!("expected the breakpoint to stop it, got {other:?}"),
    };
    match &stop.reason {
        StopReason::Breakpoint {
            breakpoints, line, ..
        } => {
            assert_eq!(breakpoints, &[7]);
            assert_eq!(*line, inside);
        }
        other => panic!("expected a breakpoint stop, got {other:?}"),
    }

    driven
        .set_breakpoints(Vec::new())
        .expect("the breakpoint set was cleared");
    to_exit(&mut driven);
}

#[test]
fn a_step_out_of_the_outermost_frame_lets_the_program_finish() {
    let fixture = Fixture::new("program", PROGRAM);
    let before = line_of(PROGRAM, "started = 1");

    let mut driven = launch(&fixture);
    held_at(&mut driven, &fixture.path(), before);
    // the last statement of the module, reached by a step of its own so that
    // the next one has nowhere left to go
    assert_eq!(function(&mut driven), "<module>");
    stepped(&mut driven, StepKind::Over);

    // there is no frame above the program's own module that bpd would report —
    // the one above it is the `-c` the interpreter was entered through — so the
    // step has nowhere to land. it is given up, and what the program did is
    // what the client is told
    driven
        .the_step(StepKind::Over)
        .expect("the thread was stepped");
    match driven.wait().expect("the debuggee was waited on") {
        Running::Exited { status, .. } => assert!(status.success()),
        other => panic!("expected the program to finish, got {other:?}"),
    }
    assert!(ran(&fixture, "main_finished"));
}

#[test]
fn stepping_one_thread_does_not_step_or_stop_another() {
    let fixture = Fixture::new("shared", SHARED);
    let first = line_of(SHARED, "a = tag");
    let second = line_of(SHARED, "b = gate(tag)");

    let mut driven = launch(&fixture);
    // both threads run this function. the condition is what makes the stop the
    // main thread's, and the spinner goes on calling it throughout
    let resolved = driven
        .set_breakpoints(vec![
            SourceBreakpoint::at(1, fixture.path(), first).when("tag == 'main'"),
        ])
        .expect("the breakpoint request was answered");
    assert!(matches!(resolved[0].binding, Binding::Bound { .. }));

    let stop = match driven.run().expect("the debuggee was resumed") {
        Running::Stopped { stop, .. } => stop,
        other => panic!("expected the main thread to stop, got {other:?}"),
    };
    assert_eq!(stop.thread, ident(&fixture, "main"));
    driven
        .set_breakpoints(Vec::new())
        .expect("the breakpoint set was cleared");

    // the spinner is running the very lines this step is watching. a step that
    // did not belong to a thread would land on whichever thread got there first
    let landed = stepped(&mut driven, StepKind::Over);
    assert_eq!(landed.thread, stop.thread, "the step is the main thread's");
    landed_on(&driven, &landed, second);
    assert_eq!(
        value_of(&mut driven, "tag"),
        value_of(&mut driven, "'main'")
    );
    assert_eq!(
        driven.held().len(),
        1,
        "the spinner was never held, and got {:?}",
        driven.held()
    );

    // and it really was running the whole time, which is a file it wrote rather
    // than anything the agent said
    tell(&fixture, "go");
    tell(&fixture, "stop");
    expect(&fixture, "spin_done");
    assert!(
        !ran(&fixture, "finished"),
        "the main thread is held one line past its breakpoint"
    );

    to_exit(&mut driven);
}

#[test]
fn a_step_is_offered_a_line_another_thread_would_have_disabled() {
    let fixture = Fixture::new("shared", SHARED);
    let first = line_of(SHARED, "a = tag");
    let calling = line_of(SHARED, "b = gate(tag)");
    let after = line_of(SHARED, "c = b");

    let mut driven = launch(&fixture);
    let resolved = driven
        .set_breakpoints(vec![
            SourceBreakpoint::at(1, fixture.path(), first).when("tag == 'main'"),
        ])
        .expect("the breakpoint request was answered");
    assert!(matches!(resolved[0].binding, Binding::Bound { .. }));
    match driven.run().expect("the debuggee was resumed") {
        Running::Stopped { .. } => {}
        other => panic!("expected the main thread to stop, got {other:?}"),
    }
    driven
        .set_breakpoints(Vec::new())
        .expect("the breakpoint set was cleared");

    let stop = stepped(&mut driven, StepKind::Over);
    landed_on(&driven, &stop, calling);

    // this step is held open for as long as the test likes: the call it steps
    // over waits for a file. `DISABLE` is process wide, so the other thread
    // running the very same function through the whole of it would tell the
    // interpreter never to offer the line this step is waiting for
    driven
        .the_step(StepKind::Over)
        .expect("the thread was stepped");
    expect(&fixture, "gating");
    expect(&fixture, "spun_while_gated");
    tell(&fixture, "go");

    let stop = match driven.wait().expect("the debuggee was waited on") {
        Running::Stopped { stop, .. } => stop,
        other => panic!("expected the step to land, got {other:?}"),
    };
    landed_on(&driven, &stop, after);
    assert_eq!(function(&mut driven), "shared");

    tell(&fixture, "stop");
    to_exit(&mut driven);
}

#[test]
fn the_interpreter_hands_a_freed_frames_address_to_the_next_one() {
    // why a step holds the frame it is following rather than its address.
    // measured in a **bare** interpreter, because it is a statement about
    // cpython: two coroutines awaited one after another from the same function
    // get the same frame object address, so a step comparing addresses would
    // read the second as the first and land in the wrong instance of it
    //
    // asserted on a gil build only, and not because free-threading is safer.
    // measured there, whether the address comes back depends on unrelated
    // allocation history — this snippet reuses it 12 times out of 12, and the
    // same snippet without its `import json` never does. an address is
    // therefore a *sometimes* correct identity on a free-threaded build, which
    // is worse than a wrong one and is the stronger reason the step holds a
    // reference. it is not asserted because a nondeterministic expectation is a
    // flaky test; it is recorded in `testing.md` instead
    let seen = bpd_test::eval(
        interpreter(),
        "import asyncio, json, sys\n\
         seen = []\n\
         async def leaf(tag):\n\
         \x20   seen.append(id(sys._getframe()))\n\
         \x20   await asyncio.sleep(0)\n\
         \x20   return tag\n\
         async def both():\n\
         \x20   a = await leaf('first')\n\
         \x20   b = await leaf('second')\n\
         \x20   return a, b\n\
         asyncio.run(both())\n\
         print(json.dumps(seen[0] == seen[1]))\n",
    );

    let reused: bool = serde_json::from_str(&seen).expect("the snippet prints a json boolean");

    // asserted on a gil build only, and not because free-threading is safer.
    // measured on 3.14t, whether the address comes back depends on unrelated
    // allocation history: this snippet reuses it 12 runs out of 12, and the
    // same snippet without its `import json` never does. so an address is a
    // *sometimes* correct frame identity there, which is worse than a reliably
    // wrong one and is the stronger reason a step holds a reference. an
    // expectation either way would be flaky, so the free-threaded case is
    // recorded in `testing.md` rather than asserted here
    if interpreter().free_threaded {
        return;
    }
    assert!(
        reused,
        "the first coroutine's frame was freed and the second was given its \
         address, which is what a step holding only an address would not see"
    );
}

#[test]
fn a_pause_holds_the_first_thread_that_reaches_a_line() {
    let fixture = Fixture::new("spinning", SPINNING);

    let mut driven = launch(&fixture);
    driven.resume_all().expect("the entry stop was resumed");
    expect(&fixture, "running");

    // the one request made to a program with nothing held. it says which
    // threads were running python, because a program whose every thread is
    // parked in a C call reaches no line and nothing can hold one
    let running = driven.pause().expect("the pause was armed");
    assert_eq!(
        running,
        vec![ident(&fixture, "main")],
        "the only thread of this program was going round a python loop"
    );

    let stop = match driven.wait().expect("the debuggee was waited on") {
        Running::Stopped { stop, .. } => stop,
        other => panic!("expected the pause to hold a thread, got {other:?}"),
    };
    assert_eq!(stop.thread, ident(&fixture, "main"));
    assert!(
        matches!(stop.reason, StopReason::Paused { .. }),
        "expected a paused stop, got {:?}",
        stop.reason
    );

    // where inside the loop it was caught belongs to the operating system —
    // the loop asks the filesystem whether a file exists, and every line of
    // `genericpath` is a line a pause can hold. what is not in doubt is whose
    // thread it is and what it is doing, and the outermost frame says both
    let stack = driven.the_stack(None).expect("the stack was answered");
    let outermost = stack.frames.last().expect("a held thread has a stack");
    assert_eq!(Path::new(&outermost.file), fixture.path());
    assert_eq!(outermost.name(), "<module>");
    assert!(
        !ran(&fixture, "finished"),
        "the thread is held inside the loop"
    );

    tell(&fixture, "stop");
    to_exit(&mut driven);
}

/// another thread calls the function a step is about to go into the line of
///
/// what runs between a step being armed and the frame reaching its first line is one
/// instruction, the `RESUME` it stands at. a tool with a higher id than bpd's is told
/// of that start first, so its callback is where the other thread's calls are put,
/// and the step has to survive them. two calls: the first is the one bpd could answer
/// with `DISABLE`, and the second is the one the interpreter then specialises
const CALLED_ELSEWHERE: &str = r#"import sys
import threading

MON = sys.monitoring
TOOL = 4
asked = threading.Event()
answered = threading.Event()
starts = []


def f(n): return n + 1  # one line


def elsewhere():
    asked.wait()
    f(10)
    f(20)
    answered.set()


def started(code, offset):
    if threading.current_thread() is other:
        return MON.DISABLE
    starts.append(offset)
    if len(starts) == 2:
        asked.set()
        answered.wait()


other = threading.Thread(target=elsewhere)
MON.use_tool_id(TOOL, "another tool")
MON.register_callback(TOOL, MON.events.PY_START, started)
MON.set_local_events(TOOL, f.__code__, MON.events.PY_START)
other.start()
got = f(1)  # the call
asked.set()
other.join()
assert (got, len(starts)) == (2, 2), (got, starts)
"#;

#[test]
fn a_step_lands_on_the_line_a_function_starts_on_whatever_another_thread_calls() {
    // a free-threaded build does not lose the line this way, so there this holds the
    // answer without being able to fail for the reason it was written
    for reset in [true, false] {
        let fixture = Fixture::new(&format!("called_elsewhere_{reset}"), CALLED_ELSEWHERE);
        let one_line = line_of(CALLED_ELSEWHERE, "# one line");
        let mut driven = launch(&fixture);
        held_at(
            &mut driven,
            &fixture.path(),
            line_of(CALLED_ELSEWHERE, "# the call"),
        );
        let stop = stepped(&mut driven, StepKind::In);
        landed_on(&driven, &stop, one_line);

        let frame = driven
            .the_stack(Some(1))
            .expect("the stack was answered")
            .frames[0]
            .id;
        if reset {
            let restarted = driven
                .debuggee
                .restart_frame(frame, Again::InPlace)
                .expect("the restart was answered");
            assert!(matches!(restarted, Restarted::Reset(_)), "{restarted:?}");
        } else {
            let jumped = driven
                .debuggee
                .set_next_statement(frame, one_line)
                .expect("the frame was asked to move");
            assert!(matches!(jumped.outcome, Jump::Moved { .. }), "{jumped:?}");
        }

        // the frame stands at its start with the line still ahead of it
        let stop = stepped(&mut driven, StepKind::Over);
        landed_on(&driven, &stop, one_line);
        assert_eq!(function(&mut driven), "f", "after a reset: {reset}");
        to_exit(&mut driven);
    }
}

/// another thread calls the function a step in is on its way into, before it gets there
///
/// the locks are native, so nothing between the step being armed and the call is a
/// frame the step could go into instead. `f` has not been called before, so the other
/// thread's call is the one a debugger with no use for it would have forgotten
const CALLED_FIRST_ELSEWHERE: &str = r"import _thread

asked, answered = _thread.allocate_lock(), _thread.allocate_lock()
asked.acquire()
answered.acquire()


def f(n):
    got = n + 1  # the body
    return got


def elsewhere():
    asked.acquire()
    f(10)
    f(20)
    answered.release()


_thread.start_new_thread(elsewhere, ())
got = f(asked.release() or answered.acquire())  # the call
assert got == 2, got
";

#[test]
fn a_step_in_enters_a_function_another_thread_called_while_it_was_on_its_way() {
    let fixture = Fixture::new("called_first_elsewhere", CALLED_FIRST_ELSEWHERE);
    let mut driven = launch(&fixture);
    held_at(
        &mut driven,
        &fixture.path(),
        line_of(CALLED_FIRST_ELSEWHERE, "# the call"),
    );
    let stop = stepped(&mut driven, StepKind::In);
    landed_on(
        &driven,
        &stop,
        line_of(CALLED_FIRST_ELSEWHERE, "# the body"),
    );
    assert_eq!(function(&mut driven), "f");
    to_exit(&mut driven);
}
