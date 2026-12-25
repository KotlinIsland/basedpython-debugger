//! retrying a frame from an exception stop, against a real interpreter
//!
//! nothing here takes bpd's word for what happened, for the reason
//! `restarts.rs` does not: every fixture appends to `RAN`, the program writes
//! it out at the end, and the assertions are on **what the program did** — how
//! many times each `finally` and `__exit__` ran, what the caller received, and
//! what `sys.exception()` said afterwards
//!
//! every case is one run of the same program with the case named on its
//! command line, because a retry changes the program and the next case has to
//! be asked of one it has not touched

use std::ffi::OsString;

use bpd_core::python::Capabilities;
use bpd_core::{
    Abandoned, Again, Arming, Binding, Blocked, Catchpoint, DataBreakpoint, Detail, Evaluated,
    ExceptionClass, FrameId, HeldIn, Holds, Midway, Refusal, Restarted, Retrying, Running,
    SourceBreakpoint, Stack, StepKind, Stop, StopReason, TakenOff, Target, Unrestartable,
    Watchable,
};
use bpd_engine::{Debuggee, Launched};
use bpd_test::debuggee::{Fixture, line_of};

/// one function per shape, and `flaky`, which raises the first time only
///
/// `flaky` cleans up after itself twice over — a `with` and a `finally` — so
/// "the frames the exception left ran their own cleanup, once" and "bpd
/// skipped it" or "bpd ran it twice" are different entries in `RAN`
const PROGRAM: &str = r#"import pathlib
import sys

HERE = pathlib.Path(__file__).parent
RAN = []
FAILS = [1]


class Opened:
    def __init__(self, name):
        self.name = name

    def __enter__(self):
        RAN.append(("enter", self.name))
        return self

    def __exit__(self, *unused):
        RAN.append(("exit", self.name))
        return False


def flaky(value):
    RAN.append(("flaky", value))
    with Opened("callee"):
        try:
            if FAILS[0]:
                FAILS[0] -= 1
                raise ValueError("first time")
        finally:
            RAN.append("callee finally")
    return value * 10


def in_finally():
    try:
        got = flaky(1)
    finally:
        RAN.append("in_finally finally")
    RAN.append(("in_finally", got))


def in_with():
    with Opened("caller"):
        got = flaky(2)
    RAN.append(("in_with", got, repr(sys.exception())))


def in_except():
    try:
        got = flaky(3)
    except ValueError:
        got = "caught"
    RAN.append(("in_except", got))


def deeper():
    got = flaky(4)
    return got


def through_a_frame():
    try:
        got = deeper()
    finally:
        RAN.append("through_a_frame finally")
    RAN.append(("through_a_frame", got))


def one_line_with():
    with Opened("one line"): got = flaky(6)
    RAN.append(("one_line_with", got))


def through_c():
    try:
        got = sorted([7], key=flaky)
    finally:
        RAN.append("through_c finally")
    RAN.append(("through_c", got))


def self_catching(value):
    RAN.append(("self_catching", value))
    try:
        raise ValueError("caught inside")
    except ValueError:
        RAN.append("caught inside")
    kept = value
    return kept


def catches_inside():
    try:
        got = self_catching(9)
    finally:
        RAN.append("catches_inside finally")
    RAN.append(("catches_inside", got))


def replaced(value):
    RAN.append(("replaced", value))
    try:
        raise ValueError("first")
    finally:
        raise KeyError("second")


def replaces():
    try:
        got = replaced(10)
    except KeyError:
        got = "second caught"
    RAN.append(("replaces", got))


def looped():
    try:
        for value in (11,):
            got = flaky(value)
    except Exception:
        got = "caught"
    RAN.append(("looped", got))


def in_except_body():
    try:
        raise KeyError("handled first")
    except KeyError:
        got = flaky(12)
    RAN.append(("in_except_body", got))


def stepped_out_of():
    inner = 1
    return inner


def steps_out():
    total = stepped_out_of() + 1
    RAN.append(("steps_out", total))


CASES = {
    case.__name__: case
    for case in (
        in_finally,
        in_with,
        in_except,
        through_a_frame,
        one_line_with,
        through_c,
        catches_inside,
        replaces,
        looped,
        in_except_body,
        steps_out,
    )
}

ready = 1
CASES[sys.argv[1]]()
(HERE / "ran.txt").write_text(repr(RAN))
"#;

fn interpreter() -> &'static Capabilities {
    bpd_test::agent::matching_interpreter()
}

/// launch the program on one case, held at its entry stop
fn launch(fixture: &Fixture, case: &str) -> Debuggee {
    match bpd_engine::launch(
        interpreter(),
        &bpd_engine::Program::Script(fixture.path()),
        &[OsString::from(case)],
    ) {
        Ok(Launched::Stopped(debuggee)) => debuggee,
        Ok(Launched::ExitedBeforeStopping(status)) => {
            panic!("the debuggee exited with {status} instead of stopping")
        }
        Err(error) => panic!("the debuggee did not launch: {error}"),
    }
}

/// run `case` to its first raise of a `ValueError`, and hold it there
///
/// armed at `ready = 1` rather than at the entry stop, so that the raises the
/// import system makes at itself are not stops. `KeyError` is left out, which
/// is what lets a retry meet an exception nobody was stopped for
fn raised_in(fixture: &Fixture, case: &str) -> (Debuggee, Stop) {
    let mut debuggee = launch(fixture, case);
    let ready = line_of(fixture.source(), "ready = 1");
    let resolved = debuggee
        .set_breakpoints(vec![SourceBreakpoint::at(1, fixture.path(), ready)])
        .expect("the breakpoint request was answered");
    assert!(matches!(resolved[0].binding, Binding::Bound { .. }));
    next(&mut debuggee);
    debuggee
        .set_breakpoints(Vec::new())
        .expect("the breakpoint set was cleared");
    debuggee
        .set_exception_rules(
            true,
            false,
            vec![ExceptionClass {
                name: "KeyError".to_string(),
                raised: false,
                uncaught: false,
                libraries: false,
            }],
        )
        .expect("the exception breakpoints were set");

    let stop = next(&mut debuggee);
    let StopReason::Raised { error, .. } = &stop.reason else {
        panic!(
            "expected the program to stop at a raise, got {:?}",
            stop.reason
        )
    };
    assert_eq!(error.kind, "ValueError", "the case raised something else");
    (debuggee, stop)
}

/// resume, and the stop that came next
fn next(debuggee: &mut Debuggee) -> Stop {
    match debuggee
        .run(&mut bpd_test::reporting::Unreported)
        .expect("the debuggee was resumed")
    {
        Running::Stopped { stop, .. } => stop,
        other => panic!("expected a stop, got {other:?}"),
    }
}

/// wait for the stop a retry ends in, with the thread already let go
fn landed(debuggee: &mut Debuggee) -> Stop {
    match debuggee
        .wait(&mut bpd_test::reporting::Unreported)
        .expect("the debuggee was waited on")
    {
        Running::Stopped { stop, .. } => stop,
        other => panic!("expected the retry to end in a stop, got {other:?}"),
    }
}

/// take the exception breakpoints off and run the program to its end
fn to_exit(debuggee: &mut Debuggee) {
    debuggee
        .set_exception_breakpoints(false, false)
        .expect("the exception breakpoints were cleared");
    match debuggee
        .run(&mut bpd_test::reporting::Unreported)
        .expect("the debuggee was resumed")
    {
        Running::Exited { status, .. } => {
            assert!(status.success(), "the program exited with {status}");
        }
        other => panic!("expected the program to exit, got {other:?}"),
    }
}

fn recorded(fixture: &Fixture) -> String {
    std::fs::read_to_string(
        fixture
            .path()
            .parent()
            .expect("a fixture is in a directory")
            .join("ran.txt"),
    )
    .expect("the program wrote what it ran")
}

/// what the stack says of each frame, by name
fn said(stack: &Stack) -> Vec<(String, bool)> {
    stack
        .frames
        .iter()
        .map(|frame| match &frame.kind {
            bpd_core::FrameKind::Python {
                function,
                restartable,
                ..
            } => (function.clone(), *restartable),
            bpd_core::FrameKind::Template { node, .. } => (node.clone(), false),
        })
        .collect()
}

/// what a retry arranged, or the outcome that was not one
fn retrying(restarted: Restarted) -> Retrying {
    match restarted {
        Restarted::Retrying(retrying) => retrying,
        other => panic!("expected a retry, got {other:?}"),
    }
}

/// the reason a restart was refused, with what it said
fn refused(result: bpd_engine::Result<Restarted>) -> (String, Blocked) {
    let error = result.expect_err("the restart had to be refused");
    let said = error.to_string();
    match error {
        bpd_engine::Error::Session(bpd_core::Error::Refused {
            reason: Refusal::NotRestartable { reason, .. },
        }) => (said, reason),
        other => panic!("expected a restart refusal, got {other:?}"),
    }
}

/// what an abandoned retry said, and where it held the thread
fn abandoned(stop: &Stop) -> (&Abandoned, u32) {
    let StopReason::RestartAbandoned { why, line, .. } = &stop.reason else {
        panic!("expected the retry to be abandoned, got {:?}", stop.reason)
    };
    (why, *line)
}

/// hold the program at a raise and retry the frame at `depth`
fn retry_at(fixture: &Fixture, case: &str, depth: usize) -> (Debuggee, Retrying) {
    let (mut debuggee, _) = raised_in(fixture, case);
    let stack = debuggee.the_stack(None).expect("the stack was answered");
    let restarted = debuggee
        .restart_frame(stack.frames[depth].id, Again::Either)
        .expect("the retry was arranged");
    (debuggee, retrying(restarted))
}

#[test]
fn a_frame_held_at_a_raise_is_retried_and_its_cleanup_runs_once_for_the_call_that_raised() {
    let fixture = Fixture::new("retry_finally", PROGRAM);
    let (mut debuggee, retrying) = retry_at(&fixture, "in_finally", 0);

    assert_eq!(retrying.frame.function, "flaky");
    assert_eq!(retrying.caller.function, "in_finally");
    assert_eq!(
        retrying.caller.line,
        line_of(PROGRAM, "        got = flaky(1)")
    );
    assert_eq!(
        retrying.handler_line,
        line_of(PROGRAM, "        RAN.append(\"in_finally finally\")"),
        "the rewind is made at the line event of the caller's `finally`"
    );
    assert_eq!(
        retrying
            .unwound
            .iter()
            .map(|frame| frame.function.as_str())
            .collect::<Vec<_>>(),
        ["flaky"]
    );
    assert_eq!(retrying.discarding.kind, "ValueError");

    let stop = landed(&mut debuggee);
    let StopReason::Restarted { function, line, .. } = &stop.reason else {
        panic!("expected the retry to land, got {:?}", stop.reason)
    };
    assert_eq!(function, "flaky");
    assert_eq!(
        *line,
        line_of(PROGRAM, "    RAN.append((\"flaky\", value))"),
        "the fresh frame is held before its first statement"
    );

    to_exit(&mut debuggee);
    assert_eq!(
        recorded(&fixture),
        "[('flaky', 1), ('enter', 'callee'), 'callee finally', ('exit', 'callee'), \
         ('flaky', 1), ('enter', 'callee'), 'callee finally', ('exit', 'callee'), \
         'in_finally finally', ('in_finally', 10)]",
        "the callee's cleanup ran once for each call, the caller's `finally` ran \
         once at the end, and the caller received the retried call's answer"
    );
}

#[test]
fn a_retry_from_inside_a_with_leaves_the_handled_exception_as_it_was() {
    // the `with`'s exit handler delivers its line event before `PUSH_EXC_INFO`
    // runs, and the move pops the raw exception as though it were a saved one
    // — so without the put back, `sys.exception()` is the discarded
    // `ValueError` for the rest of the run. see the bare-interpreter test below
    let fixture = Fixture::new("retry_with", PROGRAM);
    let (mut debuggee, retrying) = retry_at(&fixture, "in_with", 0);
    assert_eq!(
        retrying.handler_line,
        line_of(PROGRAM, "    with Opened(\"caller\"):"),
        "a `with`'s handler line is the `with` line, before `__exit__`"
    );
    let stop = landed(&mut debuggee);
    assert!(
        matches!(stop.reason, StopReason::Restarted { .. }),
        "{stop:?}"
    );

    to_exit(&mut debuggee);
    assert_eq!(
        recorded(&fixture),
        "[('enter', 'caller'), ('flaky', 2), ('enter', 'callee'), 'callee finally', \
         ('exit', 'callee'), ('flaky', 2), ('enter', 'callee'), 'callee finally', \
         ('exit', 'callee'), ('exit', 'caller'), ('in_with', 20, 'None')]",
        "the caller's `with` stayed open across the retry and was exited once, \
         and nothing was left handled"
    );
}

#[test]
fn a_retry_discards_the_exception_before_the_callers_except_sees_it() {
    let fixture = Fixture::new("retry_except", PROGRAM);
    let (mut debuggee, _) = retry_at(&fixture, "in_except", 0);
    let stop = landed(&mut debuggee);
    assert!(
        matches!(stop.reason, StopReason::Restarted { .. }),
        "{stop:?}"
    );
    to_exit(&mut debuggee);
    let said = recorded(&fixture);
    assert!(said.ends_with("('in_except', 30)]"), "{said}");
    assert!(!said.contains("caught"), "the `except` body ran: {said}");
}

#[test]
fn a_frame_further_down_is_retried_through_the_frames_the_exception_leaves() {
    let fixture = Fixture::new("retry_deeper", PROGRAM);
    let (mut debuggee, _) = raised_in(&fixture, "through_a_frame");

    // `flaky`'s caller has nothing around its call, so the exception passes
    // through `deeper` without a line event: that frame cannot be retried, and
    // the one under it can
    let stack = debuggee.the_stack(None).expect("the stack was answered");
    assert_eq!(
        said(&stack)[..2],
        [("flaky".to_string(), false), ("deeper".to_string(), true)]
    );
    let (message, reason) = refused(debuggee.restart_frame(stack.frames[0].id, Again::Either));
    assert_eq!(
        reason,
        Blocked::ThroughTheCaller(Unrestartable::NoHandlerAroundTheCall {
            line: line_of(PROGRAM, "    got = flaky(4)"),
        }),
        "{message}"
    );
    assert!(
        message.contains("can only jump from a 'line' trace event"),
        "{message}"
    );

    let retrying = retrying(
        debuggee
            .restart_frame(stack.frames[1].id, Again::Either)
            .expect("the retry was arranged"),
    );
    assert_eq!(
        retrying
            .unwound
            .iter()
            .map(|frame| frame.function.as_str())
            .collect::<Vec<_>>(),
        ["flaky", "deeper"],
        "the exception leaves both, innermost first"
    );
    let stop = landed(&mut debuggee);
    let StopReason::Restarted { function, .. } = &stop.reason else {
        panic!("expected the retry to land, got {:?}", stop.reason)
    };
    assert_eq!(function, "deeper");

    to_exit(&mut debuggee);
    assert_eq!(
        recorded(&fixture),
        "[('flaky', 4), ('enter', 'callee'), 'callee finally', ('exit', 'callee'), \
         ('flaky', 4), ('enter', 'callee'), 'callee finally', ('exit', 'callee'), \
         'through_a_frame finally', ('through_a_frame', 40)]"
    );
}

#[test]
fn a_call_inside_an_except_body_is_refused_because_its_handler_runs_before_any_line() {
    // the handler around a call in an `except` body is the cleanup that ends
    // the `except`. it runs `POP_EXCEPT` on no line and re-raises, so the
    // exception leaves the caller with nothing to rewind from
    let fixture = Fixture::new("retry_except_body", PROGRAM);
    let (mut debuggee, _) = raised_in(&fixture, "in_except_body");
    let stack = debuggee.the_stack(None).expect("the stack was answered");
    assert!(!said(&stack)[0].1, "the stack offered a retry it refuses");
    let (message, reason) = refused(debuggee.restart_frame(stack.frames[0].id, Again::Either));
    assert_eq!(
        reason,
        Blocked::ThroughTheCaller(Unrestartable::HandlerRunsBeforeItsLine {
            line: line_of(PROGRAM, "        got = flaky(12)"),
            opcode: "POP_EXCEPT".to_string(),
        }),
        "{message}"
    );
    to_exit_failing(&mut debuggee);
}

#[test]
fn a_with_written_on_the_calls_own_line_is_refused_for_the_enter_it_runs_again() {
    // the `with` line runs `__enter__` before the call, and a retry runs the
    // line from its start. 3.13 says so as `BEFORE_WITH`, and 3.14 calls
    // `__enter__` with a `CALL` of its own — so the reason differs and the
    // refusal does not
    let fixture = Fixture::new("retry_one_line_with", PROGRAM);
    let (mut debuggee, _) = raised_in(&fixture, "one_line_with");
    let stack = debuggee.the_stack(None).expect("the stack was answered");
    assert!(!said(&stack)[0].1, "the stack offered a retry it refuses");
    let (message, reason) = refused(debuggee.restart_frame(stack.frames[0].id, Again::Either));
    let line = line_of(PROGRAM, "    with Opened(\"one line\"): got = flaky(6)");
    match &reason {
        Blocked::ThroughTheCaller(Unrestartable::FinishedCallsBeforeIt { line: on, .. }) => {
            assert_eq!(*on, line, "{message}");
        }
        Blocked::ThroughTheCaller(Unrestartable::SomethingElseOnTheLine { line: on, opcode }) => {
            assert_eq!(*on, line, "{message}");
            assert_eq!(opcode, "BEFORE_WITH", "{message}");
        }
        other => panic!("expected the `with` line to be refused, got {other:?}: {message}"),
    }
    to_exit_failing(&mut debuggee);
}

#[test]
fn a_frame_called_through_native_code_is_refused_rather_than_retried_as_another_call() {
    // `sorted` calls its key from C, so `f_back` of the key's frame is the
    // caller — and running the caller's line again would run the whole sort
    // again, whose first key call is a different call from this one
    let fixture = Fixture::new("retry_through_c", PROGRAM);
    let (mut debuggee, _) = raised_in(&fixture, "through_c");
    let stack = debuggee.the_stack(None).expect("the stack was answered");
    assert_eq!(said(&stack)[0], ("flaky".to_string(), false));
    let (message, reason) = refused(debuggee.restart_frame(stack.frames[0].id, Again::Either));
    assert_eq!(
        reason,
        Blocked::ThroughTheCaller(Unrestartable::NotCalledDirectly {
            line: line_of(PROGRAM, "        got = sorted([7], key=flaky)"),
        }),
        "{message}"
    );
    to_exit_failing(&mut debuggee);
}

#[test]
fn a_retry_whose_exception_is_caught_on_the_way_says_so_where_the_frame_returns() {
    let fixture = Fixture::new("retry_caught", PROGRAM);
    let (mut debuggee, _) = retry_at(&fixture, "catches_inside", 0);
    let stop = landed(&mut debuggee);
    let (why, line) = abandoned(&stop);
    assert_eq!(*why, Abandoned::Caught);
    assert_eq!(line, line_of(PROGRAM, "    return kept"));
    to_exit(&mut debuggee);
    assert_eq!(
        recorded(&fixture),
        "[('self_catching', 9), 'caught inside', 'catches_inside finally', \
         ('catches_inside', 9)]",
        "the program went on exactly as it would have"
    );
}

#[test]
fn a_retry_that_meets_a_different_exception_holds_it_rather_than_discarding_it() {
    let fixture = Fixture::new("retry_replaced", PROGRAM);
    let (mut debuggee, _) = retry_at(&fixture, "replaces", 0);
    let stop = landed(&mut debuggee);
    let (why, _) = abandoned(&stop);
    let Abandoned::AnotherException { error } = why else {
        panic!("expected the other exception to be named, got {why:?}")
    };
    assert_eq!(error.kind, "KeyError");
    to_exit(&mut debuggee);
    assert_eq!(
        recorded(&fixture),
        "[('replaced', 10), ('replaces', 'second caught')]"
    );
}

#[test]
fn a_rewind_cpython_refuses_from_the_handler_is_abandoned_with_its_words() {
    // the call is inside a `for` and the handler outside it, and cpython will
    // not move a frame into a loop body from outside it. nothing decides that
    // ahead of time here, so it is cpython's answer at the time, and the
    // handler then runs as the program wrote it
    let fixture = Fixture::new("retry_looped", PROGRAM);
    let (mut debuggee, _) = retry_at(&fixture, "looped", 0);
    let stop = landed(&mut debuggee);
    let (why, line) = abandoned(&stop);
    let Abandoned::Refused { error } = why else {
        panic!("expected cpython's refusal, got {why:?}")
    };
    assert!(
        error
            .message
            .contains("can't jump into the body of a for loop"),
        "{error}"
    );
    assert_eq!(line, line_of(PROGRAM, "    except Exception:"));
    to_exit(&mut debuggee);
    let said = recorded(&fixture);
    assert!(said.ends_with("('looped', 'caught')]"), "{said}");
}

#[test]
fn running_a_frame_again_where_it_stands_is_refused_at_a_raise_with_cpythons_words() {
    let fixture = Fixture::new("retry_in_place", PROGRAM);
    let (mut debuggee, _) = raised_in(&fixture, "in_finally");
    let top = debuggee
        .the_stack(Some(1))
        .expect("the stack was answered")
        .frames[0]
        .id;
    let (message, reason) = refused(debuggee.restart_frame(top, Again::InPlace));
    assert_eq!(
        reason,
        Blocked::NotAtALine {
            held_in: HeldIn::Raise
        }
    );
    assert!(
        message.contains("can only jump from a 'line' trace event"),
        "{message}"
    );
    to_exit_failing(&mut debuggee);
}

#[test]
fn a_stop_no_frame_can_be_moved_from_offers_no_restart_and_refuses_every_one() {
    // a step out lands in an `INSTRUCTION`, and cpython refuses a move from one
    // about the thread rather than the frame. `steps_out` is a frame a reset
    // would take up from any of its lines, and the stack used to offer it here
    let fixture = Fixture::new("retry_nowhere", PROGRAM);
    let mut debuggee = launch(&fixture, "steps_out");

    // the entry stop is a `PY_START`. the module frame would be reset where it
    // stands from any of its lines, so the event is the only reason here
    let stack = debuggee.the_stack(None).expect("the stack was answered");
    assert!(
        said(&stack).iter().all(|(_, can)| !can),
        "{:?}",
        said(&stack)
    );
    let (message, reason) = refused(debuggee.restart_frame(stack.frames[0].id, Again::Either));
    assert_eq!(
        reason,
        Blocked::NotAtALine {
            held_in: HeldIn::Start
        }
    );
    assert!(
        message.contains("can't jump from the 'call' trace event of a new frame"),
        "{message}"
    );

    let inside = line_of(PROGRAM, "    return inner");
    debuggee
        .set_breakpoints(vec![SourceBreakpoint::at(1, fixture.path(), inside)])
        .expect("the breakpoint request was answered");
    let stop = next(&mut debuggee);
    debuggee
        .set_breakpoints(Vec::new())
        .expect("the breakpoint set was cleared");
    debuggee
        .step(stop.stop, StepKind::Out)
        .expect("the step was taken");
    let stepped = landed(&mut debuggee);
    assert!(
        matches!(stepped.reason, StopReason::Stepped { .. }),
        "{stepped:?}"
    );
    let stack = debuggee.the_stack(None).expect("the stack was answered");
    assert_eq!(stack.frames[0].name(), "steps_out");
    assert!(
        said(&stack).iter().all(|(_, can)| !can),
        "{:?}",
        said(&stack)
    );
    let (message, reason) = refused(debuggee.restart_frame(stack.frames[0].id, Again::Either));
    assert_eq!(
        reason,
        Blocked::NotAtALine {
            held_in: HeldIn::Instruction
        }
    );
    assert!(
        message.contains("can only jump from a 'line' trace event"),
        "{message}"
    );
    assert!(
        !message.contains("decided off the bytecode"),
        "nothing was read to refuse it: {message}"
    );
    to_exit(&mut debuggee);
}

/// run a case whose exception nobody retried to its end, which it does not
/// survive
fn to_exit_failing(debuggee: &mut Debuggee) {
    debuggee
        .set_exception_breakpoints(false, false)
        .expect("the exception breakpoints were cleared");
    match debuggee
        .run(&mut bpd_test::reporting::Unreported)
        .expect("the debuggee was resumed")
    {
        Running::Exited { status, .. } => {
            assert!(!status.success(), "the exception was supposed to escape");
        }
        other => panic!("expected the program to exit, got {other:?}"),
    }
}

#[test]
fn the_interpreter_leaves_the_discarded_exception_handled_after_a_jump_out_of_a_with() {
    // why the retry puts the handled exception back. measured in a **bare**
    // interpreter, because it is a statement about cpython rather than about
    // bpd: a `with`'s exit handler delivers its line event before its
    // `PUSH_EXC_INFO`, and a jump made there pops the raw exception into
    // `exc_info`. if cpython ever stops doing it, the put back becomes a no-op
    // rather than the thing holding the line, and this says so
    let seen = bpd_test::eval(
        interpreter(),
        "import sys\n\
         mon = sys.monitoring\n\
         mon.use_tool_id(0, 'probe')\n\
         class CM:\n\
         \x20   def __enter__(self): return self\n\
         \x20   def __exit__(self, *a): return False\n\
         FAILS = [1]\n\
         def boom():\n\
         \x20   if FAILS[0]:\n\
         \x20       FAILS[0] = 0\n\
         \x20       raise ValueError('discarded')\n\
         \x20   return 1\n\
         def caller():\n\
         \x20   with CM():\n\
         \x20       got = boom()\n\
         \x20   return got\n\
         code = caller.__code__\n\
         state = {'arrived': False, 'done': False}\n\
         def on_raise(c, offset, exc):\n\
         \x20   if c is code:\n\
         \x20       state['arrived'] = True\n\
         def on_line(c, line):\n\
         \x20   if c is code and state['arrived'] and not state['done']:\n\
         \x20       state['done'] = True\n\
         \x20       sys._getframe(1).f_lineno = code.co_firstlineno + 2\n\
         mon.register_callback(0, mon.events.RAISE, on_raise)\n\
         mon.register_callback(0, mon.events.LINE, on_line)\n\
         mon.set_events(0, mon.events.RAISE | mon.events.LINE)\n\
         caller()\n\
         mon.set_events(0, 0)\n\
         print(repr(sys.exception()))\n",
    );
    assert_eq!(
        seen.trim(),
        "ValueError('discarded')",
        "the exception the jump discarded is still the handled one at the top \
         level, outside every handler"
    );
}

#[test]
fn a_retry_a_breakpoint_holds_on_the_way_is_taken_off_and_the_stop_says_so() {
    // the frames an exception leaves run their own cleanup, which is program
    // code, and a breakpoint in a `finally` is an ordinary thing to have. the
    // client was told the retry was arranged; the breakpoint holds the thread
    // before the exception has reached the caller, the retry cannot outlive
    // that, and the stop is the one place left to say so. it used to say
    // nothing, and the client waited for a `restarted` stop that never came
    let fixture = Fixture::new("retry_taken_off", PROGRAM);
    let (mut debuggee, raised) = raised_in(&fixture, "in_except");
    let cleanup = line_of(PROGRAM, "            RAN.append(\"callee finally\")");
    debuggee
        .set_breakpoints(vec![SourceBreakpoint::at(1, fixture.path(), cleanup)])
        .expect("the breakpoint request was answered");
    let stack = debuggee.the_stack(None).expect("the stack was answered");
    retrying(
        debuggee
            .restart_frame(stack.frames[0].id, Again::Either)
            .expect("the retry was arranged"),
    );

    let stop = landed(&mut debuggee);
    let StopReason::Breakpoint { line, .. } = &stop.reason else {
        panic!("expected the `finally`'s breakpoint, got {:?}", stop.reason)
    };
    assert_eq!(*line, cleanup);
    let taken_off = stop
        .taken_off
        .as_deref()
        .expect("the stop that took the retry off says so");
    assert_eq!(
        *taken_off,
        TakenOff {
            arranged_at: raised.stop,
            function: "flaky".to_string(),
            midway: Midway::Propagating,
        }
    );
    let said = taken_off.to_string();
    assert!(said.contains(&format!("stop {}", raised.stop)), "{said}");
    assert!(said.contains("is not run again"), "{said}");

    debuggee
        .set_breakpoints(Vec::new())
        .expect("the breakpoint set was cleared");
    to_exit(&mut debuggee);
    assert_eq!(
        recorded(&fixture),
        "[('flaky', 3), ('enter', 'callee'), 'callee finally', ('exit', 'callee'), \
         ('in_except', 'caught')]",
        "nothing was retried: the exception went on to the caller's `except`, \
         which is what the stop said would happen"
    );
}

/// a retry whose exception runs a `finally` that writes a global and opens a
/// file — a data breakpoint's write and a catchpoint's event, each of them a
/// hold made on the way to the caller
const CLEANS_UP: &str = r#"import pathlib

HERE = pathlib.Path(__file__).parent
# spelled out before anything is stopped for: `str` of a path raises and
# catches an `AttributeError` of its own the first time, which is a raise
CLEANED_TO = str(HERE / "cleaned.txt")
RAN = []
FAILS = [1]
CLEANED = 0


def flaky(value):
    global CLEANED
    RAN.append(("flaky", value))
    try:
        if FAILS[0]:
            FAILS[0] -= 1
            raise ValueError("first time")
    finally:
        CLEANED += 1
        open(CLEANED_TO, "w").close()
        RAN.append("callee finally")
    return value * 10


def caller():
    try:
        got = flaky(3)
    except ValueError:
        got = "caught"
    RAN.append(("caller", got))


ready = 1
caller()
(HERE / "ran.txt").write_text(repr(RAN))
"#;

/// a retry of `flaky` arranged at its raise, with `hold` set first, and the
/// stop that hold made on the way
fn retried_into(fixture: &Fixture, hold: impl FnOnce(&mut Debuggee, u64)) -> (Debuggee, u64, Stop) {
    let (mut debuggee, raised) = raised_in(fixture, "unused");
    hold(&mut debuggee, raised.stop);
    let stack = debuggee.the_stack(None).expect("the stack was answered");
    retrying(
        debuggee
            .restart_frame(stack.frames[0].id, Again::Either)
            .expect("the retry was arranged"),
    );
    let stop = landed(&mut debuggee);
    (debuggee, raised.stop, stop)
}

/// that `stop` says it took off the retry arranged at `arranged_at`
fn says_the_retry_was_taken_off(stop: &Stop, arranged_at: u64) {
    let taken_off = stop
        .taken_off
        .as_deref()
        .unwrap_or_else(|| panic!("the stop that took the retry off says nothing of it: {stop:?}"));
    assert_eq!(
        *taken_off,
        TakenOff {
            arranged_at,
            function: "flaky".to_string(),
            midway: Midway::Propagating,
        }
    );
}

/// the program ran on as the stop said it would: nothing retried, and the
/// exception reached the caller's `except`
fn ran_without_the_retry(debuggee: &mut Debuggee, fixture: &Fixture) {
    to_exit(debuggee);
    assert_eq!(
        recorded(fixture),
        "[('flaky', 3), 'callee finally', ('caller', 'caught')]",
        "nothing was retried: the exception went on to the caller's `except`"
    );
}

#[test]
fn a_retry_a_data_breakpoint_holds_on_the_way_is_taken_off_and_the_stop_says_so() {
    // a data breakpoint's stop is a hold like a breakpoint's, made on the
    // writing frame's next instruction, and a write in a `finally` the retry's
    // exception runs is as ordinary as a breakpoint there
    let fixture = Fixture::new("retry_taken_off_by_a_write", CLEANS_UP);
    let (mut debuggee, arranged_at, stop) = retried_into(&fixture, |debuggee, stop| {
        let Watchable::Place { place } = debuggee
            .data_breakpoint_info(
                FrameId { stop, depth: 0 },
                Target::Expression {
                    expression: "CLEANED".to_string(),
                },
            )
            .expect("the question was answered")
        else {
            panic!("the global `CLEANED` could not be watched")
        };
        let resolved = debuggee
            .set_data_breakpoints(vec![DataBreakpoint::on(1, place.id)])
            .expect("the data breakpoints were answered");
        assert!(
            matches!(resolved[0].binding, Binding::Watching { .. }),
            "{resolved:?}"
        );
    });
    assert!(
        matches!(stop.reason, StopReason::DataBreakpoint { .. }),
        "expected the write in the `finally`, got {:?}",
        stop.reason
    );
    says_the_retry_was_taken_off(&stop, arranged_at);

    debuggee
        .set_data_breakpoints(Vec::new())
        .expect("the data breakpoints were cleared");
    ran_without_the_retry(&mut debuggee, &fixture);
}

#[test]
fn a_retry_a_catchpoint_holds_on_the_way_is_taken_off_and_the_stop_says_so() {
    // a catch is made inside the audit hook rather than in a monitoring
    // callback, and it holds the thread all the same
    let fixture = Fixture::new("retry_taken_off_by_a_catch", CLEANS_UP);
    let (mut debuggee, arranged_at, stop) = retried_into(&fixture, |debuggee, _| {
        let resolved = debuggee
            .set_catchpoints(vec![
                Catchpoint::on(1, "open").when("str(args[0]).endswith('cleaned.txt')"),
            ])
            .expect("the catchpoints were answered");
        assert!(
            matches!(resolved[0].arming, Arming::Armed { .. }),
            "{resolved:?}"
        );
    });
    assert!(
        matches!(stop.reason, StopReason::Caught { .. }),
        "expected the `open` in the `finally`, got {:?}",
        stop.reason
    );
    says_the_retry_was_taken_off(&stop, arranged_at);

    debuggee
        .set_catchpoints(Vec::new())
        .expect("the catchpoints were cleared");
    ran_without_the_retry(&mut debuggee, &fixture);
}

/// a retry whose exception runs a `finally` that waits for the main thread
///
/// the wait is a loop of python lines rather than a sleep, so that a thread
/// stopping the world parks it there rather than finding it in a C call
const PARKED: &str = r#"import pathlib
import threading

HERE = pathlib.Path(__file__).parent
RAN = []
FAILS = [1]
IN_CLEANUP = threading.Event()
GO = threading.Event()


def waits(value):
    RAN.append(("waits", value))
    try:
        if FAILS[0]:
            FAILS[0] -= 1
            raise ValueError("first time")
    finally:
        if not GO.is_set():
            IN_CLEANUP.set()
            spins = 0
            while not GO.is_set():
                spins += 1
    return value * 10


def worker():
    try:
        got = waits(1)
    except ValueError:
        got = "caught"
    RAN.append(("worker", got))


ready = 1
thread = threading.Thread(target=worker)
thread.start()
IN_CLEANUP.wait()
held = 1
GO.set()
thread.join()
(HERE / "ran.txt").write_text(repr(RAN))
"#;

#[test]
fn a_retry_on_a_thread_a_stopped_world_parks_is_carried_out_when_the_world_goes() {
    // parking is not a stop of the parked thread's: nothing is asked of it, and
    // it goes on from the same line when the world is let go. so a retry it was
    // carrying out is still true of it — and it used to be taken off there,
    // with no stop of that thread's to say so on
    let fixture = Fixture::new("retry_parked", PARKED);
    let mut debuggee = launch(&fixture, "parked");
    let ready = line_of(PARKED, "ready = 1");
    debuggee
        .set_breakpoints(vec![SourceBreakpoint::at(1, fixture.path(), ready)])
        .expect("the breakpoint request was answered");
    next(&mut debuggee);
    debuggee
        .set_exception_rules(true, false, Vec::new())
        .expect("the exception breakpoints were set");
    let raised = next(&mut debuggee);
    assert!(
        matches!(raised.reason, StopReason::Raised { .. }),
        "{raised:?}"
    );
    let worker = raised.thread;

    let held = line_of(PARKED, "held = 1");
    debuggee
        .set_breakpoints(vec![SourceBreakpoint::at(1, fixture.path(), held)])
        .expect("the breakpoint request was answered");
    let stack = debuggee.the_stack(None).expect("the stack was answered");
    retrying(
        debuggee
            .restart_frame(stack.frames[0].id, Again::Either)
            .expect("the retry was arranged"),
    );

    // the worker is in its `finally`'s loop by the time the main thread gets
    // past `IN_CLEANUP.wait()`
    let main = landed(&mut debuggee);
    assert_ne!(main.thread, worker);
    assert_eq!(main.taken_off, None, "{main:?}");
    let stopped = debuggee
        .stop_the_world(main.stop, std::time::Duration::from_secs(10))
        .expect("the world was stopped");
    assert!(
        stopped.held.contains(&worker),
        "the worker was running python lines and had to be parked: {stopped:?}"
    );

    // nothing else may stop it: the next stop has to be the retry's, and the
    // program's own last line raises inside `pathlib` on its way to a string
    debuggee
        .set_breakpoints(Vec::new())
        .expect("the breakpoint set was cleared");
    debuggee
        .set_exception_breakpoints(false, false)
        .expect("the exception breakpoints were cleared");
    let restarted = next(&mut debuggee);
    assert_eq!(restarted.thread, worker, "{restarted:?}");
    let StopReason::Restarted { function, .. } = &restarted.reason else {
        panic!("expected the retry to land, got {:?}", restarted.reason)
    };
    assert_eq!(function, "waits");

    to_exit(&mut debuggee);
    assert_eq!(
        recorded(&fixture),
        "[('waits', 1), ('waits', 1), ('worker', 10)]"
    );
}

/// callers whose line calls through a name the program rebinds, unbinds, or
/// takes the defaults off — before the retry is asked for, on the way to the
/// caller, or while the line runs again
///
/// `pending_target` is the one a finaliser plays with: the line that calls it
/// stores into `SLOT` first, and the retry's second pass over the line drops
/// the `Pending` the first pass left there, which runs its `__del__` **on the
/// line, before the call**. which `__del__` it is, is the case on the command
/// line
const CALLEES: &str = r#"import pathlib
import sys

HERE = pathlib.Path(__file__).parent
RAN = []
FAILS = [1]


def fallback(value):
    RAN.append(("fallback", value))
    return "fallback"


def swapping(value):
    global swapping
    RAN.append(("swapping", value))
    if FAILS[0]:
        FAILS[0] -= 1
        swapping = fallback
        raise ValueError("first time")
    return value


def swaps():
    try:
        got = swapping(1)
    except ValueError:
        got = "caught"
    RAN.append(("swaps", got))


def swapping_late(value):
    global swapping_late
    RAN.append(("swapping_late", value))
    failing = FAILS[0]
    try:
        if failing:
            FAILS[0] -= 1
            raise ValueError("first time")
    finally:
        if failing:
            swapping_late = fallback
    return value


def swaps_late():
    try:
        got = swapping_late(2)
    except ValueError:
        got = "caught"
    RAN.append(("swaps_late", got))


def deleting_late(value):
    RAN.append(("deleting_late", value))
    try:
        raise ValueError("first time")
    finally:
        del globals()["deleting_late"]


def deletes_late():
    try:
        got = deleting_late(3)
    except Exception as error:
        got = ("caught", type(error).__name__)
    RAN.append(("deletes_late", got))


def defaulted(value=4):
    RAN.append(("defaulted", value))
    failing = FAILS[0]
    try:
        if failing:
            FAILS[0] -= 1
            raise ValueError("first time")
    finally:
        if failing:
            defaulted.__defaults__ = None
    return value


def loses_its_default():
    try:
        got = defaulted()
    except Exception as error:
        got = ("caught", type(error).__name__)
    RAN.append(("loses_its_default", got))


class Pending:
    pass


def pending_target(value):
    global SLOT
    RAN.append(("pending_target", type(value).__name__))
    if FAILS[0]:
        FAILS[0] -= 1
        SLOT = Pending()
        raise ValueError("first time")
    return value


def rebind_to_fallback(self):
    global pending_target
    pending_target = fallback


def rebind_to_str(self):
    global pending_target
    pending_target = str


SLOT = None
TOKEN = "token"


def stores_first():
    global SLOT
    try:
        SLOT = TOKEN; got = pending_target(5)
    except ValueError:
        got = "caught"
    RAN.append(("stores_first", got))


FINALISERS = {
    "finalised_by_the_function": lambda: pending_target,
    "finalised_into_fallback": lambda: rebind_to_fallback,
    "finalised_into_str": lambda: rebind_to_str,
}
if sys.argv[1] in FINALISERS:
    Pending.__del__ = FINALISERS[sys.argv[1]]()

CASES = {
    "swaps": swaps,
    "swaps_late": swaps_late,
    "deletes_late": deletes_late,
    "loses_its_default": loses_its_default,
    "finalised_by_the_function": stores_first,
    "finalised_into_fallback": stores_first,
    "finalised_into_str": stores_first,
}

ready = 1
CASES[sys.argv[1]]()
(HERE / "ran.txt").write_text(repr(RAN))
"#;

/// retry the frame a `CALLEES` case raised in, and require that it was arranged
fn retried(fixture: &Fixture, case: &str) -> (Debuggee, Stop) {
    let (mut debuggee, raised) = raised_in(fixture, case);
    let stack = debuggee.the_stack(None).expect("the stack was answered");
    retrying(
        debuggee
            .restart_frame(stack.frames[0].id, Again::Either)
            .expect("the retry was arranged"),
    );
    (debuggee, raised)
}

/// the reason a retry was abandoned at the move, which has to be the line
/// calling something else now
fn no_longer_calls(stop: &Stop) -> (&str, &Holds) {
    match abandoned(stop).0 {
        Abandoned::NoLongerRestartable {
            reason: Unrestartable::CallsSomethingElse { name, holds, .. },
        } => (name, holds),
        other => panic!("expected the line to call something else now, got {other:?}"),
    }
}

#[test]
fn a_callee_that_rebound_its_own_name_before_it_raised_is_refused_a_retry() {
    // the line calls whatever `swapping` holds, and `swapping` rebound it to
    // `fallback` before raising. a second pass over the line calls
    // `fallback`. measured before this was refused: the answer was a retry, the
    // program ran `fallback`, and no stop ever came
    let fixture = Fixture::new("retry_swapped", CALLEES);
    let (mut debuggee, _) = raised_in(&fixture, "swaps");
    let stack = debuggee.the_stack(None).expect("the stack was answered");
    assert_eq!(
        said(&stack)[0],
        ("swapping".to_string(), false),
        "the stack does not offer what the restart would refuse"
    );

    let (said, reason) = refused(debuggee.restart_frame(stack.frames[0].id, Again::Either));
    let Blocked::ThroughTheCaller(Unrestartable::CallsSomethingElse { name, holds, .. }) = &reason
    else {
        panic!("expected the line to be refused for what it calls, got {reason:?}")
    };
    assert_eq!(&**name, "swapping");
    assert_eq!(
        **holds,
        Holds::Function {
            qualname: "fallback".to_string(),
            line: line_of(CALLEES, "def fallback(value):"),
        }
    );
    assert!(said.contains("`swapping` holds `fallback`"), "{said}");

    to_exit(&mut debuggee);
    assert_eq!(
        recorded(&fixture),
        "[('swapping', 1), ('swaps', 'caught')]",
        "nothing was retried, and nothing called `fallback`"
    );
}

#[test]
fn a_callee_that_rebinds_its_name_on_the_way_out_abandons_the_retry_before_the_move() {
    // checked when the retry was asked for, and true then: the `finally` the
    // exception runs on its way to the caller is what rebinds the name. so it
    // is asked again at the move, and the caller is **not moved** — the line is
    // not run again, and its `except` runs as the program would have
    let fixture = Fixture::new("retry_swapped_late", CALLEES);
    let (mut debuggee, _) = retried(&fixture, "swaps_late");

    let stop = landed(&mut debuggee);
    let (name, holds) = no_longer_calls(&stop);
    assert_eq!(name, "swapping_late");
    assert!(
        matches!(holds, Holds::Function { qualname, .. } if qualname == "fallback"),
        "{holds:?}"
    );
    let said = abandoned(&stop).0.to_string();
    assert!(said.contains("**not** moved"), "{said}");

    to_exit(&mut debuggee);
    assert_eq!(
        recorded(&fixture),
        "[('swapping_late', 2), ('swaps_late', 'caught')]"
    );
}

#[test]
fn a_callee_that_deletes_its_name_on_the_way_out_abandons_the_retry_rather_than_raising() {
    // with exception breakpoints on, which is how this was found: the second
    // pass raised `NameError`, and the stop for it said the retry had been
    // taken off **midway through calling again** — of a call that could never
    // be made
    let fixture = Fixture::new("retry_deleted_late", CALLEES);
    let (mut debuggee, _) = retried(&fixture, "deletes_late");

    let stop = landed(&mut debuggee);
    let (name, holds) = no_longer_calls(&stop);
    assert_eq!(name, "deleting_late");
    assert_eq!(*holds, Holds::Nothing);
    assert!(stop.taken_off.is_none(), "{:?}", stop.taken_off);

    to_exit(&mut debuggee);
    assert_eq!(
        recorded(&fixture),
        "[('deleting_late', 3), ('deletes_late', ('caught', 'ValueError'))]",
        "the caller's `except` saw the exception the program raised, and no \
         `NameError` bpd made"
    );
}

#[test]
fn a_call_that_no_longer_binds_when_it_runs_again_is_said_to_have_raised() {
    // the same object, running the same code, so the move is made — and the
    // `finally` took its defaults away, so the call no longer binds and raises
    // `TypeError` in the caller with no frame begun. held there, as that, and
    // before the exception breakpoint would have called it an ordinary raise
    let fixture = Fixture::new("retry_lost_default", CALLEES);
    let (mut debuggee, _) = retried(&fixture, "loses_its_default");

    let stop = landed(&mut debuggee);
    let (why, line) = abandoned(&stop);
    let Abandoned::CallRaised { error } = why else {
        panic!("expected the line to have raised, got {why:?}")
    };
    assert_eq!(error.kind, "TypeError", "{error}");
    assert_eq!(line, line_of(CALLEES, "        got = defaulted()"));

    to_exit(&mut debuggee);
    assert_eq!(
        recorded(&fixture),
        "[('defaulted', 4), ('loses_its_default', ('caught', 'TypeError'))]"
    );
}

#[test]
fn a_finaliser_running_the_retried_function_on_the_line_is_not_taken_for_the_call() {
    // the store before the call drops the `Pending`, and its `__del__` **is**
    // `pending_target`: a frame of the retried code, begun by the caller, on
    // the caller's line. it is not the call — the caller is at the store, not
    // the call instruction — and the retry lands in the call that comes after
    // it. it used to land in the finaliser
    let fixture = Fixture::new("retry_finalised_same", CALLEES);
    let (mut debuggee, _) = retried(&fixture, "finalised_by_the_function");

    let stop = landed(&mut debuggee);
    assert!(
        matches!(&stop.reason, StopReason::Restarted { function, .. } if function == "pending_target"),
        "{:?}",
        stop.reason
    );
    let frame = debuggee
        .the_stack(Some(1))
        .expect("the stack was answered")
        .frames[0]
        .id;
    match debuggee
        .evaluate(frame, "type(value).__name__", Detail::default())
        .expect("the expression was evaluated")
    {
        Evaluated::Value { value } => assert!(
            format!("{:?}", value.content).contains("int"),
            "the frame it landed in was called with {:?}",
            value.content
        ),
        Evaluated::Raised { error } => panic!("{error}"),
    }

    to_exit(&mut debuggee);
    assert_eq!(
        recorded(&fixture),
        "[('pending_target', 'int'), ('pending_target', 'Pending'), \
         ('pending_target', 'int'), ('stores_first', 5)]"
    );
}

#[test]
fn a_finaliser_that_rebinds_the_name_on_the_line_ends_the_retry_where_the_other_call_begins() {
    // after the move was checked, and on the line itself: nothing could have
    // said so in advance. the call begins `fallback` at the call instruction,
    // and the retry ends there saying what began
    let fixture = Fixture::new("retry_finalised_fallback", CALLEES);
    let (mut debuggee, _) = retried(&fixture, "finalised_into_fallback");

    let stop = landed(&mut debuggee);
    let (why, _) = abandoned(&stop);
    assert_eq!(
        *why,
        Abandoned::CalledSomethingElse {
            function: "fallback".to_string(),
            directly: true,
        }
    );

    to_exit(&mut debuggee);
    assert_eq!(
        recorded(&fixture),
        "[('pending_target', 'int'), ('fallback', 5), ('stores_first', 'fallback')]"
    );
}

#[test]
fn a_finaliser_that_rebinds_the_name_to_native_code_ends_the_retry_when_the_caller_goes_on() {
    // `str(5)` begins no python frame, so there is no `PY_START` to see it by:
    // what is seen is the caller reaching its next line with the call made and
    // no frame built. the retry used to stay armed through it, and report a
    // later call of the function as the restart
    let fixture = Fixture::new("retry_finalised_str", CALLEES);
    let (mut debuggee, _) = retried(&fixture, "finalised_into_str");

    let stop = landed(&mut debuggee);
    let (why, line) = abandoned(&stop);
    assert_eq!(*why, Abandoned::NotCalledAgain);
    assert_eq!(
        line,
        line_of(CALLEES, "    RAN.append((\"stores_first\", got))")
    );

    to_exit(&mut debuggee);
    assert_eq!(
        recorded(&fixture),
        "[('pending_target', 'int'), ('stores_first', '5')]"
    );
}

/// a call split over source lines, whose `CALL` is on the line it begins on
///
/// a program of its own, because the shape needs a line of the call's to go back to
const SPLIT: &str = r#"import pathlib

RAN = []


def flaky(value):
    RAN.append(value)
    if len(RAN) == 1:
        raise ValueError("first time")
    return value


def split():
    try:
        got = flaky(  # the call
            1)
    except ValueError:
        got = None
    return got


ready = 1
RAN.append(split())
(pathlib.Path(__file__).parent / "ran.txt").write_text(repr(RAN))
"#;

#[test]
fn a_breakpoint_on_the_line_a_retry_goes_back_to_is_passed_over_when_the_call_is_split() {
    let fixture = Fixture::new("retry_split", SPLIT);
    let (mut debuggee, _) = raised_in(&fixture, "split");
    debuggee
        .set_breakpoints(vec![SourceBreakpoint::at(
            1,
            fixture.path(),
            line_of(SPLIT, "# the call"),
        )])
        .expect("the breakpoint request was answered");
    let stack = debuggee.the_stack(None).expect("the stack was answered");
    let restarted = debuggee
        .restart_frame(stack.frames[0].id, Again::Either)
        .expect("the retry was arranged");
    assert_eq!(retrying(restarted).unannounced, [1]);

    let stop = landed(&mut debuggee);
    assert!(
        matches!(&stop.reason, StopReason::Restarted { function, .. } if function == "flaky"),
        "expected the retry to land, got {:?}",
        stop.reason
    );
    assert_eq!(stop.taken_off, None);

    debuggee
        .set_breakpoints(Vec::new())
        .expect("the breakpoint set was cleared");
    to_exit(&mut debuggee);
    assert_eq!(recorded(&fixture), "[1, 1, 1]");
}

/// the same split call, with a cleanup on the way out that waits to be told to go on
const SPLIT_AND_SLOW: &str = r#"import os
import time

HERE = os.path.dirname(os.path.abspath(__file__))
RAN = []


def flaky(value):
    try:
        if not RAN:
            raise ValueError("first time")
    finally:
        RAN.append(value)
        # nothing in this raises, because a raise is a stop here
        while "go" not in os.listdir(HERE):
            time.sleep(0.002)
    return value


def split():
    try:
        got = flaky(  # the call
            1)
    except ValueError:
        got = None
    return got


ready = 1
RAN.append(split())
with open(os.path.join(HERE, "ran.txt"), "w") as ran:
    ran.write(repr(RAN))
"#;

#[test]
fn a_breakpoint_set_while_a_retry_is_on_its_way_is_not_passed_over() {
    // the answer named the ones that will not fire, and this one was not there to be
    // named. the client was told it is bound, so it fires, and says what it took off
    let fixture = Fixture::new("retry_split_and_slow", SPLIT_AND_SLOW);
    let (mut debuggee, _) = raised_in(&fixture, "split");
    let stack = debuggee.the_stack(None).expect("the stack was answered");
    let restarted = debuggee
        .restart_frame(stack.frames[0].id, Again::Either)
        .expect("the retry was arranged");
    assert!(retrying(restarted).unannounced.is_empty());

    let call = line_of(SPLIT_AND_SLOW, "# the call");
    let resolved = debuggee
        .set_breakpoints(vec![SourceBreakpoint::at(1, fixture.path(), call)])
        .expect("the breakpoint request was answered while the program runs");
    assert!(matches!(resolved[0].binding, Binding::Bound { .. }));
    std::fs::write(
        fixture
            .path()
            .parent()
            .expect("a fixture is in a directory")
            .join("go"),
        "",
    )
    .expect("the program was told to go on");

    let stop = landed(&mut debuggee);
    assert!(
        matches!(&stop.reason, StopReason::Breakpoint { breakpoints, line, .. }
            if breakpoints == &[1] && *line == call),
        "expected the breakpoint set on the way, got {:?}",
        stop.reason
    );
    assert!(stop.taken_off.is_some(), "{stop:?}");

    debuggee
        .set_breakpoints(Vec::new())
        .expect("the breakpoint set was cleared");
    to_exit(&mut debuggee);
    assert_eq!(recorded(&fixture), "[1, 1, 1]");
}

#[test]
fn a_breakpoint_passed_over_by_a_retry_is_still_passed_over_when_it_is_sent_again() {
    // a client sends its whole set when any of it changes, and numbers it anew. the answer
    // named this breakpoint, whatever its number is by the time the program comes to it
    let fixture = Fixture::new("retry_sent_again", SPLIT_AND_SLOW);
    let (mut debuggee, _) = raised_in(&fixture, "split");
    let call = line_of(SPLIT_AND_SLOW, "# the call");
    debuggee
        .set_breakpoints(vec![SourceBreakpoint::at(1, fixture.path(), call)])
        .expect("the breakpoint request was answered");
    let stack = debuggee.the_stack(None).expect("the stack was answered");
    let restarted = debuggee
        .restart_frame(stack.frames[0].id, Again::Either)
        .expect("the retry was arranged");
    assert_eq!(retrying(restarted).unannounced, [1]);

    debuggee
        .set_breakpoints(vec![
            SourceBreakpoint::at(2, fixture.path(), line_of(SPLIT_AND_SLOW, "ran.write")),
            SourceBreakpoint::at(3, fixture.path(), call),
        ])
        .expect("the breakpoint request was answered while the program runs");
    std::fs::write(fixture.directory().join("go"), "").expect("the program was told to go on");

    let stop = landed(&mut debuggee);
    assert!(
        matches!(&stop.reason, StopReason::Restarted { .. }),
        "expected the retry to land, got {:?}",
        stop.reason
    );

    debuggee
        .set_breakpoints(Vec::new())
        .expect("the breakpoint set was cleared");
    to_exit(&mut debuggee);
    assert_eq!(recorded(&fixture), "[1, 1, 1]");
}

#[test]
fn a_different_breakpoint_given_the_number_of_one_passed_over_fires() {
    let fixture = Fixture::new("retry_number_again", SPLIT_AND_SLOW);
    let (mut debuggee, _) = raised_in(&fixture, "split");
    let call = line_of(SPLIT_AND_SLOW, "# the call");
    debuggee
        .set_breakpoints(vec![SourceBreakpoint::at(1, fixture.path(), call)])
        .expect("the breakpoint request was answered");
    let stack = debuggee.the_stack(None).expect("the stack was answered");
    let restarted = debuggee
        .restart_frame(stack.frames[0].id, Again::Either)
        .expect("the retry was arranged");
    assert_eq!(retrying(restarted).unannounced, [1]);

    debuggee
        .set_breakpoints(vec![SourceBreakpoint {
            condition: Some("len(RAN) == 1".to_string()),
            ..SourceBreakpoint::at(1, fixture.path(), call)
        }])
        .expect("the breakpoint request was answered while the program runs");
    std::fs::write(fixture.directory().join("go"), "").expect("the program was told to go on");

    let stop = landed(&mut debuggee);
    assert!(
        matches!(&stop.reason, StopReason::Breakpoint { breakpoints, .. } if breakpoints == &[1]),
        "expected the breakpoint set on the way, got {:?}",
        stop.reason
    );
    assert!(stop.taken_off.is_some(), "{stop:?}");

    debuggee
        .set_breakpoints(Vec::new())
        .expect("the breakpoint set was cleared");
    to_exit(&mut debuggee);
}
