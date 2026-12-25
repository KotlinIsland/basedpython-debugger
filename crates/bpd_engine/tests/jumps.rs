//! moving a frame, against a real interpreter
//!
//! the trap this file is written around is the one that makes the feature
//! subtly wrong rather than obviously broken: **no `LINE` event is delivered for
//! the line a jump moves to**. everything about where the program is afterwards
//! is derived from the jump itself, and a debugger that waited to be told would
//! report the line after the one it moved to — or wait forever
//!
//! so nothing here takes the interpreter's word for where the program got to
//! either. the fixtures write a marker file from the lines a jump is supposed to
//! run again and from the ones it is supposed to skip, and the program's own
//! return value is checked against what re-running really does

use std::ffi::OsString;
use std::path::Path;

use bpd_core::python::Capabilities;
use bpd_core::{
    Binding, Blocked, Detail, Evaluated, FrameId, Jump, Jumped, Refusal, Running, SourceBreakpoint,
    StepKind, Stop, StopReason, Suspendable, Unrestartable,
};
use bpd_engine::{Debuggee, Launched};
use bpd_test::debuggee::{Fixture, line_of};

/// three statements in a row, a loop, and a call — the shapes a jump is made in
///
/// every line that matters appends to `RAN`, which the program prints at the
/// end: what really executed is read off the program rather than off the
/// debugger
const PROGRAM: &str = r#"import pathlib

HERE = pathlib.Path(__file__).parent
RAN = []


def note(name):
    (HERE / name).write_text("x")


def straight():
    first = 1
    RAN.append("second")
    third = 3
    return first + third


def looping():
    total = 0
    for item in (1, 2):
        total += item
    return total


def deeper():
    inner = 1
    note("deeper_ran")
    return inner


def calling():
    got = deeper()
    after = got + 1
    return after


def twice(n):
    entered = n
    middle = entered + 1
    tail = middle + 1
    return tail


def growing(value):
    RAN.append(("growing", value))
    value = value + 100
    total = value + 1
    return total


def counter(tag):
    step_one = tag
    RAN.append("yielded")
    yield step_one


def unbound_after():
    early = 1
    later = 2
    last = 3
    return (early, later, last)


straight()
looping()
calling()
twice(1)
twice(2)
grown = growing(1)
list(counter("t"))
unbound_after()
(HERE / "ran.txt").write_text(repr(RAN) + " grown " + repr(grown))
note("finished")
"#;

fn interpreter() -> &'static Capabilities {
    bpd_test::agent::matching_interpreter()
}

fn launch(fixture: &Fixture) -> Debuggee {
    match bpd_engine::launch(
        interpreter(),
        &bpd_engine::Program::Script(fixture.path()),
        &[] as &[OsString],
    ) {
        Ok(Launched::Stopped(debuggee)) => debuggee,
        Ok(Launched::ExitedBeforeStopping(status)) => {
            panic!("the debuggee exited with {status} instead of stopping")
        }
        Err(error) => panic!("the debuggee did not launch: {error}"),
    }
}

/// stop the program on `line`, and take the breakpoint back off again
fn held_at(debuggee: &mut Debuggee, file: &Path, line: u32) -> Stop {
    let stop = stopped_by(debuggee, &[SourceBreakpoint::at(1, file, line)]);
    debuggee
        .set_breakpoints(Vec::new())
        .expect("the breakpoint set was cleared");
    stop
}

/// arm a whole breakpoint set and run to the first of them that fires
fn stopped_by(debuggee: &mut Debuggee, breakpoints: &[SourceBreakpoint]) -> Stop {
    let resolved = debuggee
        .set_breakpoints(breakpoints.to_vec())
        .expect("the breakpoint request was answered");
    for (requested, resolved) in breakpoints.iter().zip(&resolved) {
        match &resolved.binding {
            Binding::Bound { line, .. } | Binding::BoundInTemplate { line, .. } => assert_eq!(
                *line, requested.line,
                "the fixture line has to be executable, or the test is about a \
                 different line than it says"
            ),
            Binding::Unbound { reason } => panic!("the breakpoint did not bind: {reason}"),
            Binding::Watching { .. } | Binding::WatchingAttribute { .. } => {
                unreachable!("breakpoint {} is on a source line", resolved.id)
            }
        }
    }

    match debuggee
        .run(&mut bpd_test::reporting::Unreported)
        .expect("the debuggee was resumed")
    {
        Running::Stopped { stop, .. } => stop,
        other => panic!("expected a breakpoint stop, got {other:?}"),
    }
}

/// the frame the held thread is executing
fn top(debuggee: &mut Debuggee) -> FrameId {
    debuggee
        .the_stack(Some(1))
        .expect("the stack was answered")
        .frames[0]
        .id
}

/// what a jump did, or the refusal that says it did not happen
fn moved(jumped: &Jumped) -> (u32, &Vec<String>, &Vec<u32>) {
    match &jumped.outcome {
        Jump::Moved {
            from,
            bound_to_none,
            unannounced,
            ..
        } => (*from, bound_to_none, unannounced),
        Jump::Refused { wanted, error } => {
            panic!("the move to line {wanted} was refused: {error}")
        }
    }
}

/// what an expression is worth in the frame that is held
fn value_of(debuggee: &mut Debuggee, expression: &str) -> String {
    let frame = top(debuggee);
    match debuggee
        .evaluate(frame, expression, Detail::default())
        .expect("the expression was evaluated")
    {
        Evaluated::Value { value } => format!("{:?}", value.content),
        Evaluated::Raised { error } => panic!("`{expression}` raised {error}"),
    }
}

/// resume everything and require that the program finishes successfully
fn to_exit(debuggee: &mut Debuggee) {
    match debuggee
        .run(&mut bpd_test::reporting::Unreported)
        .expect("the debuggee was resumed")
    {
        Running::Exited { status, .. } => {
            assert!(status.success(), "the program exited with {status}");
        }
        other => panic!("expected the program to finish, got {other:?}"),
    }
}

fn ran(fixture: &Fixture, name: &str) -> bool {
    fixture.directory().join(name).exists()
}

/// what the program itself recorded about the lines it ran
///
/// read off the program rather than off the debugger, which is the whole point
/// of it: what a jump claims and what really executed are two different
/// statements, and only one of them is evidence
fn recorded(fixture: &Fixture) -> String {
    let path = fixture.directory().join("ran.txt");
    std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("the program never wrote {}: {error}", path.display()))
}

#[test]
fn a_backward_jump_re_executes_the_lines_between_and_says_where_the_frame_is() {
    let fixture = Fixture::new("jumping", PROGRAM);
    let mut debuggee = launch(&fixture);
    let first = line_of(PROGRAM, "first = 1");
    let third = line_of(PROGRAM, "third = 3");

    held_at(&mut debuggee, &fixture.path(), third);
    let frame = top(&mut debuggee);
    let jumped = debuggee
        .set_next_statement(frame, first)
        .expect("the frame was asked to move");

    // where it is now is the frame's own answer, taken after the move. no line
    // event is delivered for the destination, so a debugger that waited to be
    // told would either report `third` or never answer at all
    assert_eq!(jumped.at.line, first, "the answer said {}", jumped.at);
    assert_eq!(jumped.at.function, "straight");
    let (from, _, _) = moved(&jumped);
    assert_eq!(from, third);

    // and the stack agrees, which is the other place a client reads it from
    let stack = debuggee.the_stack(Some(1)).expect("the stack was answered");
    assert_eq!(stack.frames[0].line, first);

    to_exit(&mut debuggee);
    // `second` twice: the block really re-executed rather than the frame merely
    // reporting a different number
    let said = recorded(&fixture);
    assert!(
        said.contains("'second', 'second'"),
        "the lines between the destination and where it was did not run again: \
         {said}"
    );
}

#[test]
fn a_breakpoint_on_the_line_a_jump_moves_to_is_named_as_one_that_will_not_fire() {
    // the whole of finding 4, as a test: the destination executes and no line
    // event is delivered for it, so a breakpoint bound there is passed over
    // exactly once — and a client that was not told would watch its own
    // breakpoint be ignored
    let fixture = Fixture::new("unannounced", PROGRAM);
    let mut debuggee = launch(&fixture);
    let entered = line_of(PROGRAM, "entered = n");
    let middle = line_of(PROGRAM, "middle = entered + 1");

    let file = fixture.path();
    let on_entered = SourceBreakpoint::at(1, &file, entered);
    let on_middle = SourceBreakpoint::at(2, &file, middle);

    // the first call reaches `entered` first, which is breakpoint 1
    let stop = stopped_by(&mut debuggee, &[on_entered.clone(), on_middle]);
    assert!(
        matches!(&stop.reason, StopReason::Breakpoint { breakpoints, .. } if breakpoints == &[1]),
        "expected breakpoint 1 to fire first, got {:?}",
        stop.reason
    );

    // let it reach `middle`, and move back onto the line breakpoint 1 is on
    debuggee.resume_all().expect("the thread was resumed");
    let stop = match debuggee
        .wait(&mut bpd_test::reporting::Unreported)
        .expect("the debuggee was waited on")
    {
        Running::Stopped { stop, .. } => stop,
        other => panic!("expected breakpoint 2, got {other:?}"),
    };
    assert!(
        matches!(&stop.reason, StopReason::Breakpoint { breakpoints, .. } if breakpoints == &[2]),
        "got {:?}",
        stop.reason
    );

    let frame = top(&mut debuggee);
    let jumped = debuggee
        .set_next_statement(frame, entered)
        .expect("the frame was asked to move");
    let (_, _, unannounced) = moved(&jumped);
    assert_eq!(
        unannounced,
        &vec![1],
        "breakpoint 1 is on the line the frame moved to and will not fire for \
         this pass, and the answer said {jumped:?}"
    );

    // only breakpoint 1 from here, so what stops next says whether the
    // destination was announced
    debuggee
        .set_breakpoints(vec![on_entered])
        .expect("the breakpoint set was replaced");
    debuggee.resume_all().expect("the thread was resumed");
    match debuggee
        .wait(&mut bpd_test::reporting::Unreported)
        .expect("the debuggee was waited on")
    {
        Running::Stopped { .. } => {}
        other => panic!("expected the second call to stop, got {other:?}"),
    }

    // the pass the jump landed in ran `entered` without being offered it. the
    // breakpoint is still set, and this is `twice(2)` reaching it
    let value = value_of(&mut debuggee, "n");
    assert!(
        value.contains('2'),
        "the breakpoint fired for the pass the jump moved into rather than for \
         the next call, and `n` was {value}"
    );

    debuggee
        .set_breakpoints(Vec::new())
        .expect("the breakpoint set was cleared");
    to_exit(&mut debuggee);
}

#[test]
fn a_line_cpython_will_not_move_to_is_refused_in_cpythons_own_words() {
    let fixture = Fixture::new("refused", PROGRAM);
    let mut debuggee = launch(&fixture);
    let total = line_of(PROGRAM, "total = 0");
    let inside = line_of(PROGRAM, "total += item");

    held_at(&mut debuggee, &fixture.path(), total);
    let frame = top(&mut debuggee);
    let jumped = debuggee
        .set_next_statement(frame, inside)
        .expect("the request was answered");

    let Jump::Refused { wanted, error } = &jumped.outcome else {
        panic!("jumping into the body of a for loop is not something cpython takes: {jumped:?}")
    };
    assert_eq!(*wanted, inside);
    assert_eq!(error.kind, "ValueError");
    // cpython's reason, intact. rewriting it into something of bpd's would lose
    // the one part a caller can act on
    assert!(
        error
            .message
            .contains("can't jump into the body of a for loop"),
        "the refusal said {error}"
    );
    // and the frame did not move, read back the same way a move is
    assert_eq!(jumped.at.line, total, "the frame moved anyway: {jumped:?}");

    to_exit(&mut debuggee);
}

#[test]
fn a_frame_that_is_not_the_one_the_thread_is_executing_is_refused_with_the_reason() {
    // cpython does **not** refuse this, which is why bpd does. it accepts a
    // move in a frame suspended in a call and the frame then returns something
    // it never computed — and worse, measured on 3.13, 3.14 and 3.15, writing
    // `f_lineno` on a frame that is not the one executing segfaults
    let fixture = Fixture::new("deeper", PROGRAM);
    let mut debuggee = launch(&fixture);
    let inner = line_of(PROGRAM, "note(\"deeper_ran\")");
    let after = line_of(PROGRAM, "after = got + 1");

    held_at(&mut debuggee, &fixture.path(), inner);
    let stack = debuggee.the_stack(None).expect("the stack was answered");
    assert_eq!(stack.frames[0].name(), "deeper");
    assert_eq!(stack.frames[1].name(), "calling");
    let caller = stack.frames[1].id;

    for refused in [
        debuggee
            .set_next_statement(caller, after)
            .expect_err("a frame suspended in a call cannot be moved"),
        // **the rewinding mechanism**, named rather than left to the default.
        // resetting a frame in place reaches one suspended in a call, by forcing
        // out everything above it first; rewinding cannot, because it forces
        // *this* frame out and rewinds its caller, and neither half says
        // anything about the frames still live above it
        debuggee
            .restart_frame(caller, bpd_core::Again::ThroughTheCaller)
            .expect_err("a frame suspended in a call cannot be rewound"),
    ] {
        let said = refused.to_string();
        assert!(
            said.contains("frame 1 of stop") && said.contains("frame 0 of stop"),
            "the refusal has to name what was asked about and what can move, \
             and said {said}"
        );
        assert!(
            said.contains("never computed"),
            "the refusal has to say why bpd refuses what cpython accepts, and \
             said {said}"
        );
        assert!(
            said.contains("cannot clear an executing frame"),
            "the refusal has to say why the frames above cannot be discarded \
             instead, and said {said}"
        );
        assert!(matches!(
            refused,
            bpd_engine::Error::Session(bpd_core::Error::Refused {
                reason: Refusal::NotTheExecutingFrame { .. }
            })
        ));
    }

    // and the program is untouched by having been asked
    to_exit(&mut debuggee);
    assert!(ran(&fixture, "deeper_ran"), "the program did not run on");
}

#[test]
fn a_step_after_a_jump_runs_the_destination_and_lands_on_the_line_after_it() {
    let fixture = Fixture::new("stepping_over", PROGRAM);
    let mut debuggee = launch(&fixture);
    let first = line_of(PROGRAM, "first = 1");
    let second = line_of(PROGRAM, "RAN.append(\"second\")");
    let third = line_of(PROGRAM, "third = 3");

    held_at(&mut debuggee, &fixture.path(), third);
    let frame = top(&mut debuggee);
    debuggee
        .set_next_statement(frame, first)
        .expect("the frame was asked to move");

    // a step is armed on the resume, which is after the move — so it steps from
    // where the frame is now. the destination is what it executes
    debuggee
        .the_step(StepKind::Over)
        .expect("the thread stepped");
    let stop = match debuggee
        .wait(&mut bpd_test::reporting::Unreported)
        .expect("the debuggee was waited on")
    {
        Running::Stopped { stop, .. } => stop,
        other => panic!("expected the step to land, got {other:?}"),
    };
    let StopReason::Stepped { line, .. } = &stop.reason else {
        panic!("expected a step to have landed, got {:?}", stop.reason)
    };
    assert_eq!(
        *line, second,
        "a step after a jump executes the destination and lands on the line \
         after it"
    );

    to_exit(&mut debuggee);
}

#[test]
fn a_jump_binds_the_frames_unbound_locals_to_none_and_says_which() {
    // cpython's doing rather than bpd's, and a change to the program that
    // nothing else in the session would ever mention
    let fixture = Fixture::new("unbinding", PROGRAM);
    let mut debuggee = launch(&fixture);
    let early = line_of(PROGRAM, "early = 1");
    let last = line_of(PROGRAM, "last = 3");

    held_at(&mut debuggee, &fixture.path(), last);
    let frame = top(&mut debuggee);
    let jumped = debuggee
        .set_next_statement(frame, early)
        .expect("the frame was asked to move");

    let (_, bound_to_none, _) = moved(&jumped);
    assert_eq!(
        bound_to_none,
        &vec!["last".to_string()],
        "`last` held nothing when the frame moved, and the answer said \
         {jumped:?}"
    );
    // and the claim is checked against the frame rather than against the
    // warning cpython raised
    assert_eq!(value_of(&mut debuggee, "last"), "None");

    to_exit(&mut debuggee);
}

#[test]
fn a_generator_body_line_is_an_ordinary_destination_for_a_jump() {
    // the refusal a generator gets from **restart frame** names this as the
    // operation that works there, and a refusal naming something that does not
    // work is worse than no refusal. the restart half is in `restarts.rs`
    let fixture = Fixture::new("generating", PROGRAM);
    let mut debuggee = launch(&fixture);
    let yielded = line_of(PROGRAM, "RAN.append(\"yielded\")");
    let yielding = line_of(PROGRAM, "yield step_one");

    // held on the `yield` itself, so the line the jump goes back to is one that
    // has already run — otherwise re-running it and never having run it look
    // exactly the same in what the program recorded
    held_at(&mut debuggee, &fixture.path(), yielding);
    let frame = top(&mut debuggee);

    let jumped = debuggee
        .set_next_statement(frame, yielded)
        .expect("a body line is a place a generator frame can be moved to");
    assert_eq!(jumped.at.line, yielded, "{jumped:?}");

    to_exit(&mut debuggee);
    let said = recorded(&fixture);
    assert!(
        said.contains("'yielded', 'yielded'"),
        "the generator did not run the line again: {said}"
    );
}

#[test]
fn the_entry_stop_cannot_be_moved_and_cpython_says_why() {
    // bpd reports the entry stop from `PY_START`, where cpython refuses a move
    // outright — a frame that has not begun has no line to move from. the
    // refusal is cpython's and it is passed through rather than pre-emptied
    let fixture = Fixture::new("at_entry", PROGRAM);
    let mut debuggee = launch(&fixture);
    let stop = debuggee
        .held()
        .first()
        .expect("the entry stop is held")
        .stop;
    assert!(matches!(stop, 1));

    let frame = top(&mut debuggee);
    let jumped = debuggee
        .set_next_statement(frame, line_of(PROGRAM, "grown = growing(1)"))
        .expect("the request was answered");
    let Jump::Refused { error, .. } = &jumped.outcome else {
        panic!("a frame that has not begun has no line to move from: {jumped:?}")
    };
    assert_eq!(error.kind, "ValueError");
    assert!(
        error.message.contains("new frame") || error.message.contains("'line' trace event"),
        "the refusal said {error}"
    );

    to_exit(&mut debuggee);
    assert!(ran(&fixture, "finished"), "the program did not finish");
}

/// three handlers a frame can be held inside, each recording what
/// `sys.exception()` says once the frame is past it
///
/// in the order a run reaches them, so each test sets one breakpoint and the
/// others run through
const HANDLED: &str = r#"import pathlib
import sys

HERE = pathlib.Path(__file__).parent
RAN = []


class Opened:
    def __enter__(self):
        return self

    def __exit__(self, *unused):
        RAN.append("exit")
        return False


def raises():
    raise ValueError("in flight")


def from_a_with():
    with Opened():
        raises()
    RAN.append(("after the with", repr(sys.exception())))


def from_a_finally():
    try:
        raises()
    finally:
        RAN.append("finally ran")
    RAN.append(("after the finally", repr(sys.exception())))


def from_an_except():
    try:
        raises()
    except ValueError:
        RAN.append("except ran")
    RAN.append(("after the except", repr(sys.exception())))


for case in (from_a_with, from_a_finally, from_an_except):
    try:
        case()
    except ValueError:
        RAN.append((case.__name__, "raised"))
(HERE / "ran.txt").write_text(repr(RAN))
"#;

/// stop at the `hit`th time `line` runs, and take the breakpoint back off
fn held_at_hit(debuggee: &mut Debuggee, file: &Path, line: u32, hit: usize) {
    let resolved = debuggee
        .set_breakpoints(vec![SourceBreakpoint::at(1, file, line)])
        .expect("the breakpoint request was answered");
    assert!(
        matches!(resolved[0].binding, Binding::Bound { line: bound, .. } if bound == line),
        "the fixture line has to be executable: {resolved:?}"
    );
    for _ in 0..hit {
        match debuggee
            .run(&mut bpd_test::reporting::Unreported)
            .expect("the debuggee was resumed")
        {
            Running::Stopped { .. } => {}
            other => panic!("expected a breakpoint stop, got {other:?}"),
        }
    }
    debuggee
        .set_breakpoints(Vec::new())
        .expect("the breakpoint set was cleared");
}

/// the exceptions a jump said it threw away, as their type and message
fn discarding(jumped: &Jumped) -> Vec<(String, String)> {
    match &jumped.outcome {
        Jump::Moved { discarding, .. } => discarding
            .iter()
            .map(|error| (error.kind.clone(), error.message.clone()))
            .collect(),
        Jump::Refused { wanted, error } => {
            panic!("the move to line {wanted} was refused: {error}")
        }
    }
}

/// `ValueError("in flight")`, the one exception `HANDLED` raises
fn in_flight() -> Vec<(String, String)> {
    vec![("ValueError".to_string(), "in flight".to_string())]
}

#[test]
fn a_jump_out_of_a_with_its_exception_entered_leaves_nothing_handled_and_says_what_it_dropped() {
    // the `with` line runs twice when its body raises: once to enter, and once
    // more as the handler the exception lands in — cpython gives the handler
    // the `with` line, and delivers its line event **before** the handler's
    // `PUSH_EXC_INFO`. the exception is on the stack there and nothing has
    // caught it, and cpython's move pops it as though it were the exception an
    // `except` had saved: it was `sys.exception()` for the rest of the frame,
    // outside every handler. measured on 3.13, 3.14, 3.14t and 3.15
    let fixture = Fixture::new("jump_from_with", HANDLED);
    let mut debuggee = launch(&fixture);
    held_at_hit(
        &mut debuggee,
        &fixture.path(),
        line_of(HANDLED, "    with Opened():"),
        2,
    );
    let frame = top(&mut debuggee);
    let jumped = debuggee
        .set_next_statement(
            frame,
            line_of(
                HANDLED,
                "    RAN.append((\"after the with\", repr(sys.exception())))",
            ),
        )
        .expect("the frame was asked to move");
    assert_eq!(
        discarding(&jumped),
        in_flight(),
        "the move threw away an exception nothing had caught, and the answer \
         has to say so: {jumped:?}"
    );

    to_exit(&mut debuggee);
    let said = recorded(&fixture);
    assert!(
        said.contains("('after the with', 'None')"),
        "the frame was moved out of the handler and is handling nothing, so \
         `sys.exception()` is `None`: {said}"
    );
}

#[test]
fn a_jump_out_of_a_finally_an_exception_runs_says_the_exception_will_not_be_raised() {
    // here cpython's own restore is right — the `finally` is past its
    // `PUSH_EXC_INFO`, so the slot it pops last is the saved one — and what is
    // left is that the exception the `finally` would have re-raised at its end
    // is gone. the program goes on as though nothing had been raised, and only
    // the answer can say otherwise
    let fixture = Fixture::new("jump_from_finally", HANDLED);
    let mut debuggee = launch(&fixture);
    held_at_hit(
        &mut debuggee,
        &fixture.path(),
        line_of(HANDLED, "        RAN.append(\"finally ran\")"),
        1,
    );
    let frame = top(&mut debuggee);
    let jumped = debuggee
        .set_next_statement(
            frame,
            line_of(
                HANDLED,
                "    RAN.append((\"after the finally\", repr(sys.exception())))",
            ),
        )
        .expect("the frame was asked to move");
    assert_eq!(discarding(&jumped), in_flight(), "{jumped:?}");
    let Jump::Moved {
        discarding: thrown, ..
    } = &jumped.outcome
    else {
        unreachable!("the move was taken, above")
    };
    assert!(
        bpd_core::discarding_told(thrown).is_some_and(|told| told.contains("ValueError")),
        "the sentence both front ends say names the exception"
    );

    to_exit(&mut debuggee);
    let said = recorded(&fixture);
    assert!(
        !said.contains("'finally ran'")
            && said.contains("('after the finally', 'None')")
            && !said.contains("('from_a_finally', 'raised')"),
        "the `finally` was jumped out of before it ran, and nothing re-raised: \
         {said}"
    );
}

#[test]
fn a_jump_out_of_an_except_that_caught_its_exception_throws_nothing_away() {
    // the `except` matched, so the exception is caught and is only what
    // `sys.exception()` says — moving out of the body ends the handling, as
    // falling off its end would, and there is nothing to report
    let fixture = Fixture::new("jump_from_except", HANDLED);
    let mut debuggee = launch(&fixture);
    held_at_hit(
        &mut debuggee,
        &fixture.path(),
        line_of(HANDLED, "        RAN.append(\"except ran\")"),
        1,
    );
    let frame = top(&mut debuggee);
    let jumped = debuggee
        .set_next_statement(
            frame,
            line_of(
                HANDLED,
                "    RAN.append((\"after the except\", repr(sys.exception())))",
            ),
        )
        .expect("the frame was asked to move");
    assert_eq!(discarding(&jumped), [], "{jumped:?}");

    to_exit(&mut debuggee);
    let said = recorded(&fixture);
    assert!(
        !said.contains("'except ran'") && said.contains("('after the except', 'None')"),
        "{said}"
    );
}

/// a statement split over source lines, whose `CALL` is on the line it begins on
const SPLIT: &str = r"def split(n):
    got = max(  # begins here
        n,
        1)
    after = got  # after it
    return after


split(5)
";

#[test]
fn a_breakpoint_on_a_split_statement_a_jump_goes_to_fires_when_the_program_comes_back_to_it() {
    // the answer is about the instruction the frame lands on. the line is announced
    // again within the statement, and the answer must not have denied that
    let fixture = Fixture::new("split_statement", SPLIT);
    let mut debuggee = launch(&fixture);
    let begins = line_of(SPLIT, "# begins here");
    let after = SourceBreakpoint::at(2, fixture.path(), line_of(SPLIT, "# after it"));
    stopped_by(&mut debuggee, std::slice::from_ref(&after));
    debuggee
        .set_breakpoints(vec![SourceBreakpoint::at(1, fixture.path(), begins), after])
        .expect("the breakpoint request was answered");

    let frame = top(&mut debuggee);
    let jumped = debuggee
        .set_next_statement(frame, begins)
        .expect("the frame was asked to move");
    let (_, _, unannounced) = moved(&jumped);
    assert_eq!(unannounced, &vec![1], "it is not announced as it begins");

    debuggee.resume_all().expect("the thread was resumed");
    let Running::Stopped { stop, .. } = debuggee
        .wait(&mut bpd_test::reporting::Unreported)
        .expect("the debuggee was waited on")
    else {
        panic!("expected the program to come back to the line")
    };
    assert!(
        matches!(&stop.reason, StopReason::Breakpoint { breakpoints, .. } if breakpoints == &[1]),
        "got {:?}",
        stop.reason
    );

    debuggee
        .set_breakpoints(Vec::new())
        .expect("the breakpoint set was cleared");
    debuggee.resume_all().expect("the thread was resumed");
}

/// what is held in a body that a call only made, one of each kind
///
/// each is a program that fails unless the values come out as the program makes them.
/// it is held on the line marked `held`, and asked to go to the one marked `made`,
/// which is where the call made what the frame is the body of
const MADE_BY_A_CALL: [(&str, &str, &str, Suspendable); 6] = [
    (
        "generator",
        "it",
        "def it(): yield 10; yield 20  # held, made
assert list(it()) == [10, 20]
",
        Suspendable::Generator,
    ),
    (
        "generator_with_a_cell",
        "it",
        "def it(n):  # made
    yield (lambda: n)()
    yield 20  # held
assert list(it(10)) == [10, 20]
",
        Suspendable::Generator,
    ),
    (
        "coroutine",
        "it",
        "import asyncio
async def it(): return 5  # held, made
assert asyncio.run(it()) == 5
",
        Suspendable::Coroutine,
    ),
    (
        "async_generator",
        "it",
        "import asyncio
async def it():  # made
    yield 10
    yield 20  # held
async def every():
    return [value async for value in it()]
assert asyncio.run(every()) == [10, 20]
",
        Suspendable::AsyncGenerator,
    ),
    (
        "generator_expression",
        "<genexpr>",
        "it = (  # made
    value * 2  # held
    for value in (1, 2)
)
assert list(it) == [2, 4]
",
        Suspendable::Generator,
    ),
    // the line is come back to with the tuple half built, and is refused from there too
    (
        "a_line_the_body_is_on_as_well",
        "it",
        "def it(a): yield (a,  # made
    a + 1)  # held
assert list(it(1)) == [(1, 2)]
",
        Suspendable::Generator,
    ),
];

/// run on to the next stop in a frame of `function`
///
/// a breakpoint on a line with a `def` on it stops the module there as well
fn held_in(debuggee: &mut Debuggee, function: &str) -> FrameId {
    loop {
        match debuggee
            .run(&mut bpd_test::reporting::Unreported)
            .expect("the debuggee was resumed")
        {
            Running::Stopped { .. } => {}
            other => panic!("expected a stop in `{function}`, got {other:?}"),
        }
        let stack = debuggee.the_stack(Some(1)).expect("the stack was answered");
        if stack.frames[0].name() == function {
            return stack.frames[0].id;
        }
    }
}

#[test]
fn a_jump_to_where_the_call_made_a_generator_is_refused_and_the_generator_goes_on() {
    // cpython takes every one of these moves. the frame then makes a second generator
    // out of itself, and the program gets that for a result, or nothing, or a crash
    for (name, function, program, made) in MADE_BY_A_CALL {
        let fixture = Fixture::new(&format!("made_by_a_call_{name}"), program);
        let mut debuggee = launch(&fixture);
        let to = line_of(program, "made");
        debuggee
            .set_breakpoints(vec![SourceBreakpoint::at(
                1,
                fixture.path(),
                line_of(program, "# held"),
            )])
            .expect("the breakpoint request was answered");
        let frame = held_in(&mut debuggee, function);
        debuggee
            .set_breakpoints(Vec::new())
            .expect("the breakpoint set was cleared");

        let refused = match debuggee.set_next_statement(frame, to) {
            Err(refused) => refused,
            Ok(jumped) => panic!("{name}: the frame was moved: {jumped:?}"),
        };
        assert!(
            matches!(
                &refused,
                bpd_engine::Error::Session(bpd_core::Error::Refused {
                    reason: Refusal::MakesItAgain { line, kind, .. }
                }) if *line == to && *kind == made
            ),
            "{name}: {refused:?}"
        );

        // and it goes on from where it was: the program checks its own values
        to_exit(&mut debuggee);
    }
}

#[test]
fn a_caller_whose_line_makes_a_generator_is_not_rewound_to_it() {
    // the rewind and the retry move a caller by the same assignment, to where its line
    // begins. this one's begins where the generator is made, and what runs again is
    // read off the bytecode, so the instruction that makes it is what refuses it
    let program = "def leaf(n):
    x = n
    return x  # held
def it(): got = leaf(2); yield (
    got)
assert list(it()) == [2]
";
    let fixture = Fixture::new("made_by_the_callers_line", program);
    let mut debuggee = launch(&fixture);
    held_at(&mut debuggee, &fixture.path(), line_of(program, "# held"));
    let frame = top(&mut debuggee);
    let refused = debuggee
        .restart_frame(frame, bpd_core::Again::ThroughTheCaller)
        .expect_err("the caller cannot be moved to where its generator is made");
    assert!(
        matches!(
            &refused,
            bpd_engine::Error::Session(bpd_core::Error::Refused {
                reason: Refusal::NotRestartable {
                    reason: Blocked::ThroughTheCaller(
                        Unrestartable::SomethingElseOnTheLine { opcode, .. }
                    ),
                    ..
                }
            }) if opcode == "RETURN_GENERATOR"
        ),
        "{refused:?}"
    );
    to_exit(&mut debuggee);
}

#[test]
fn a_generator_held_at_an_exception_is_refused_a_move_in_cpythons_own_words() {
    // cpython refuses every move from there, so what bpd would say of the line would
    // be a reason that is not the one that stands in the way
    let program = "def it():  # made
    raise ValueError(1)
    yield 1
try: list(it())
except ValueError: pass
";
    let fixture = Fixture::new("made_and_raising", program);
    let mut debuggee = launch(&fixture);
    debuggee
        .set_exception_breakpoints(true, false)
        .expect("the exception breakpoints were set");
    let frame = held_in(&mut debuggee, "it");
    let jumped = debuggee
        .set_next_statement(frame, line_of(program, "# made"))
        .expect("the request was answered");
    assert!(
        matches!(&jumped.outcome, Jump::Refused { error, .. }
            if error.message.contains("can only jump from a 'line' trace event")),
        "{jumped:?}"
    );
    debuggee
        .set_exception_breakpoints(false, false)
        .expect("the exception breakpoints were cleared");
    to_exit(&mut debuggee);
}

#[test]
fn a_jump_to_the_first_for_of_a_generator_expression_goes_to_the_body() {
    // on 3.15 that line also begins before the instruction that makes the generator
    let program = "it = (
    (v, w)
    for v in (1, 2, 3)  # to
    for w in (7, 8)  # held
)
assert list(it) == [(2, 7), (2, 8), (3, 7), (3, 8)]
";
    let fixture = Fixture::new("the_first_for", program);
    let mut debuggee = launch(&fixture);
    debuggee
        .set_breakpoints(vec![SourceBreakpoint::at(
            1,
            fixture.path(),
            line_of(program, "# held"),
        )])
        .expect("the breakpoint request was answered");
    let frame = held_in(&mut debuggee, "<genexpr>");
    debuggee
        .set_breakpoints(Vec::new())
        .expect("the breakpoint set was cleared");
    let jumped = debuggee
        .set_next_statement(frame, line_of(program, "# to"))
        .expect("the request was answered");
    assert!(matches!(&jumped.outcome, Jump::Moved { .. }), "{jumped:?}");
    to_exit(&mut debuggee);
}

#[test]
fn a_goto_bpd_cannot_work_out_is_refused_as_one_it_did_not() {
    // more arguments than cpython's own walk of the stack has room for, and it has lost
    // count. from the first of these it goes to where the generator was made. from the
    // second it does on 3.15, and goes to the body on 3.13 and 3.14
    let names = ["n"; 22].join(", ");
    for (name, program) in [
        (
            "before_the_body",
            format!(
                "def big(*every): return True
it = (n  # to
    if big({names})  # held
    else 0
    for n in (1, 2))
assert list(it) == [1, 2]
"
            ),
        ),
        (
            "in_the_body",
            format!(
                "def big(*every): return True
it = ((n, m)  # to
    if big({names})
    else 0
    for n in (1, 2)  # held
    for m in (3, 4))
assert list(it) == [(1, 3), (1, 4), (2, 3), (2, 4)]
"
            ),
        ),
    ] {
        let fixture = Fixture::new(&format!("too_deep_to_say_{name}"), &program);
        let mut debuggee = launch(&fixture);
        debuggee
            .set_breakpoints(vec![SourceBreakpoint::at(
                1,
                fixture.path(),
                line_of(&program, "# held"),
            )])
            .expect("the breakpoint request was answered");
        let frame = held_in(&mut debuggee, "<genexpr>");
        debuggee
            .set_breakpoints(Vec::new())
            .expect("the breakpoint set was cleared");
        let to = line_of(&program, "# to");
        let refused = match debuggee.set_next_statement(frame, to) {
            Err(refused) => refused,
            Ok(jumped) => panic!("{name}: the frame was moved: {jumped:?}"),
        };
        assert!(
            matches!(
                &refused,
                bpd_engine::Error::Session(bpd_core::Error::Refused {
                    reason: Refusal::MayMakeItAgain { line, .. }
                }) if *line == to
            ),
            "{name}: {refused:?}"
        );
        to_exit(&mut debuggee);
    }
}
