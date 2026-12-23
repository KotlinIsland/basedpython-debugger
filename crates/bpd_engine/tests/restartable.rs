//! which frames of a stack restart frame would take up, said on the stack
//!
//! `restartable` is what a client offers a restart from — DAP's `canRestart` —
//! and the whole of its worth is agreeing with the restart. a frame said to be
//! restartable that the restart then refuses is the defect this exists to
//! remove, and a frame said **not** to be that the restart would have taken up
//! is a restart hidden from somebody who wanted it, which is worse
//!
//! so the claim is checked against the restart itself and never against a list
//! of what ought to be true: every frame of a real stack is asked both ways, on
//! a program of its own each time, because a restart that is taken up changes
//! the program and the next frame has to be asked of one it has not touched

use std::ffi::OsString;
use std::path::Path;

use bpd_core::python::Capabilities;
use bpd_core::{
    Again, Binding, FrameKind, Refusal, Restarted, Running, SourceBreakpoint, Stack, Stop,
};
use bpd_engine::{Debuggee, Launched};
use bpd_test::debuggee::{Fixture, line_of};

/// the program the restart was offered on everywhere, as it was reported
///
/// stopped on the first `print(a)`, `f` is reset where it stands, and
/// `<module>` is refused: nothing follows its call to `f`, so once `f` has been
/// forced out of the way the module frame returns as well and is never
/// executing again
const REPORTED: &str = "def f():
    a = 2
    print(a)
    print(a)

f()
";

#[test]
fn the_frame_a_restart_would_refuse_says_so_and_the_one_it_would_take_up_does_not() {
    let fixture = Fixture::new("reported", REPORTED);
    let mut debuggee = launch(&fixture);
    held_at(&mut debuggee, &fixture.path(), 3);

    let stack = debuggee.the_stack(None).expect("the stack was answered");
    assert_eq!(said(&stack), [("f", true), ("<module>", false)]);

    // and the restart agrees, both ways round
    let error = debuggee
        .restart_frame(stack.frames[1].id, Again::Either)
        .expect_err("the module frame was said not to be restartable");
    assert!(
        error.to_string().contains("nothing follows the call"),
        "the refusal is the one that made the stack say so: {error}"
    );
    match debuggee
        .restart_frame(stack.frames[0].id, Again::Either)
        .expect("`f` was said to be restartable")
    {
        Restarted::Reset(_) => {}
        other => panic!("expected `f` to be reset where it stands, got {other:?}"),
    }
    to_exit(&mut debuggee);
}

/// a frame only the rewind can restart, a generator, and a coroutine
///
/// `grows` writes over its own parameter, so a reset would start it over with
/// the value it wrote rather than the one it was called with — that is the
/// reset's refusal, and the rewind's caller line is clean, so it is the rewind
/// that takes it up
const SHAPES: &str = r#"import asyncio
import pathlib

HERE = pathlib.Path(__file__).parent
RAN = []


def grows(n):
    n = n + 1
    here = n
    return here


def counting():
    step = 1
    yield step


async def waiting():
    awaited = 1
    return awaited


def main():
    got = grows(1)
    RAN.append(("grows", got))
    for step in counting():
        RAN.append(("counted", step))
    RAN.append(("waited", asyncio.run(waiting())))
    (HERE / "ran.txt").write_text(repr(RAN))


main()
"#;

#[test]
fn a_frame_only_the_caller_can_run_again_is_restartable() {
    let fixture = Fixture::new("rewound", SHAPES);
    let mut debuggee = launch(&fixture);
    held_at(
        &mut debuggee,
        &fixture.path(),
        line_of(SHAPES, "    here = n"),
    );

    let stack = debuggee.the_stack(None).expect("the stack was answered");
    assert_eq!(said(&stack)[0], ("grows", true));

    // **through the caller**, which is what makes this the case it is: the
    // reset refuses `grows`, so a predicate that only asked the reset would
    // have hidden a restart that works
    let error = debuggee
        .restart_frame(stack.frames[0].id, Again::InPlace)
        .expect_err("the reset refuses a frame that writes over its parameter");
    assert!(error.to_string().contains("`n`"), "{error}");
    match debuggee
        .restart_frame(stack.frames[0].id, Again::Either)
        .expect("`grows` was said to be restartable")
    {
        Restarted::Arranged(_) => {}
        other => panic!("expected the caller to be rewound, got {other:?}"),
    }
    let stop = landed(&mut debuggee);
    assert!(
        matches!(stop.reason, bpd_core::StopReason::Restarted { .. }),
        "the rewind landed: {:?}",
        stop.reason
    );
    to_exit(&mut debuggee);
    assert!(
        recorded(&fixture).contains("('grows', 2)"),
        "the program ran on: {}",
        recorded(&fixture)
    );
}

#[test]
fn a_generator_and_a_coroutine_are_not_restartable() {
    // a frame its driver sends into is refused by both ways, for one reason:
    // `f_back` is whoever resumed it. so it is the frame the thread is executing
    // and still not restartable, which the frames above a refusing one never
    // test
    for (line, function) in [("step = 1", "counting"), ("awaited = 1", "waiting")] {
        let fixture = Fixture::new(&format!("suspendable_{function}"), SHAPES);
        let mut debuggee = launch(&fixture);
        held_at(&mut debuggee, &fixture.path(), line_of(SHAPES, line));

        let stack = debuggee.the_stack(None).expect("the stack was answered");
        assert_eq!(said(&stack)[0], (function, false));
        let error = debuggee
            .restart_frame(stack.frames[0].id, Again::Either)
            .expect_err("a frame its driver sends into is refused");
        assert!(
            matches!(
                &error,
                bpd_engine::Error::Session(bpd_core::Error::Refused {
                    reason: Refusal::NotRestartable { .. }
                })
            ),
            "refused for what it is, the way the stack said: {error}"
        );
        to_exit(&mut debuggee);
    }
}

/// a stack with every way a frame can be told it cannot be restarted in it
///
/// held in `leaf`, these are, from the top: a frame the reset takes up; one
/// whose frames above can be forced out; one whose call is the last thing its
/// line does, so it returns as soon as they do; one whose line stores the
/// result through an attribute, which is the program's code running after the
/// forced return; one that makes a cell; a generator; a coroutine; asyncio's
/// own frames; and the module
const EVERY_SHAPE: &str = r#"import asyncio
import pathlib

HERE = pathlib.Path(__file__).parent
RAN = []
STORE = type("Store", (), {})()


def leaf(n):
    RAN.append(("leaf", n))
    here = n
    return here


def resets(n):
    got = leaf(n)
    after = got
    return after


def returns_with_it(n):
    return resets(n)


def stores_through_an_attribute(n):
    STORE.value = returns_with_it(n)
    return STORE.value


def makes_a_cell(n):
    captured = n

    def inner():
        return captured

    got = stores_through_an_attribute(inner())
    after = got
    return after


def generating(n):
    yield makes_a_cell(n)


async def driving(n):
    got = next(generating(n))
    return got


def main():
    RAN.append(("main", asyncio.run(driving(1))))
    (HERE / "ran.txt").write_text(repr(RAN))


main()
"#;

/// a stack where a frame that cannot be restarted itself is no obstacle to the
/// frames below it
///
/// `rebinds` writes over its parameter, so it cannot be reset — and its line
/// only stores into a local of its own after the call, so it can be forced out
/// of `outer`'s way. a sweep that carried a frame's own refusal down to the
/// frames under it would hide `outer`'s restart
const A_REFUSAL_IN_THE_MIDDLE: &str = r#"import pathlib

HERE = pathlib.Path(__file__).parent
RAN = []


def leaf(n):
    RAN.append(("leaf", n))
    here = n
    return here


def middle(n):
    got = leaf(n)
    after = got
    return after


def rebinds(n):
    n = middle(n)
    after = n
    return after


def outer(n):
    got = rebinds(n)
    after = got
    return after


def main():
    got = outer(1)
    RAN.append(("main", got))
    (HERE / "ran.txt").write_text(repr(RAN))


main()
"#;

/// a stack with native code between two of its frames
///
/// `by_sorted`'s line only stores into a local of its own after the call, and a
/// line follows it, so nothing but the `sorted` between it and `leaf` stands in
/// its way — and in the way of `outer` below it
const THROUGH_NATIVE: &str = r#"import pathlib

HERE = pathlib.Path(__file__).parent
RAN = []


def leaf(n):
    RAN.append(("leaf", n))
    here = n
    return here


def by_sorted(n):
    got = sorted([n], key=leaf)
    after = got
    return after


def outer(n):
    got = by_sorted(n)
    after = got
    return after


def main():
    got = outer(1)
    RAN.append(("main", got))
    (HERE / "ran.txt").write_text(repr(RAN))


main()
"#;

#[test]
fn every_frame_of_a_stack_is_restartable_exactly_when_the_restart_takes_it_up() {
    // the shapes each fixture was written to have, so a sweep that agreed with
    // the restart by saying `false` of everything would not pass
    agrees_on_every_frame(
        "every_shape",
        EVERY_SHAPE,
        &[
            ("leaf", true),
            ("resets", true),
            ("returns_with_it", false),
            ("stores_through_an_attribute", false),
            ("makes_a_cell", false),
            ("generating", false),
            ("driving", false),
            ("<module>", false),
        ],
    );
    agrees_on_every_frame(
        "a_refusal_in_the_middle",
        A_REFUSAL_IN_THE_MIDDLE,
        &[
            ("leaf", true),
            ("middle", true),
            ("rebinds", false),
            ("outer", true),
        ],
    );
    agrees_on_every_frame(
        "through_native",
        THROUGH_NATIVE,
        &[
            ("leaf", true),
            ("by_sorted", false),
            ("outer", false),
            ("main", false),
        ],
    );
}

/// hold `program` at `here = n`, read what the stack says of every frame, and
/// ask the restart of each one on a run of its own
fn agrees_on_every_frame(name: &str, program: &str, expected: &[(&str, bool)]) {
    let here = line_of(program, "    here = n");
    let reading = Fixture::new(name, program);
    let mut debuggee = launch(&reading);
    held_at(&mut debuggee, &reading.path(), here);
    let stack = debuggee.the_stack(None).expect("the stack was answered");
    let claimed = said(&stack);
    to_exit(&mut debuggee);

    for shape in expected {
        assert!(
            claimed.contains(shape),
            "`{}` should be said to be {}: {claimed:?}",
            shape.0,
            shape.1
        );
    }

    for (depth, (function, restartable)) in claimed.iter().enumerate() {
        let fixture = Fixture::new(&format!("{name}_{depth}"), program);
        let mut debuggee = launch(&fixture);
        held_at(&mut debuggee, &fixture.path(), here);
        let stack = debuggee.the_stack(None).expect("the stack was answered");
        assert_eq!(
            said(&stack)[depth],
            (*function, *restartable),
            "a second run of the same program says the same of the same frame"
        );

        let restarted = debuggee.restart_frame(stack.frames[depth].id, Again::Either);
        let refused = match &restarted {
            Err(bpd_engine::Error::Session(bpd_core::Error::Refused {
                reason: Refusal::NotRestartable { .. },
            })) => true,
            Err(other) => panic!("`{function}` was neither restarted nor refused: {other}"),
            // cpython refusing the move to an exit is only known by trying,
            // and a frame where that is what happens is one the stack has to
            // offer: it was taken up, and the answer is cpython's
            Ok(_) => false,
        };
        assert_eq!(
            refused, !restartable,
            "`{function}` at depth {depth} was said to be restartable: \
             {restartable}, and the restart answered {restarted:?}"
        );
        // whichever it did, the program is let run to its end so that it does
        // not outlive the test
        if matches!(
            restarted,
            Ok(Restarted::Arranged(_) | Restarted::Unwinding(_))
        ) {
            landed(&mut debuggee);
        }
        to_exit(&mut debuggee);
    }
}

/// each python frame's name, and whether it was said to be restartable
fn said(stack: &Stack) -> Vec<(&str, bool)> {
    stack
        .frames
        .iter()
        .filter_map(|frame| match &frame.kind {
            FrameKind::Python {
                function,
                restartable,
                ..
            } => Some((function.as_str(), *restartable)),
            FrameKind::Template { .. } => None,
        })
        .collect()
}

/// wait for the next stop, which is where a restart that let the thread go
/// put it
fn landed(debuggee: &mut Debuggee) -> Stop {
    match debuggee
        .wait(&mut bpd_test::reporting::Unreported)
        .expect("the debuggee was waited on")
    {
        Running::Stopped { stop, .. } => stop,
        other => panic!("expected the restart to land, got {other:?}"),
    }
}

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
    let breakpoints = vec![SourceBreakpoint::at(1, file, line)];
    let resolved = debuggee
        .set_breakpoints(breakpoints)
        .expect("the breakpoint request was answered");
    match &resolved[0].binding {
        Binding::Bound { line: bound, .. } => assert_eq!(*bound, line),
        other => panic!("the breakpoint did not bind: {other:?}"),
    }
    let stop = match debuggee
        .run(&mut bpd_test::reporting::Unreported)
        .expect("the debuggee was resumed")
    {
        Running::Stopped { stop, .. } => stop,
        other => panic!("expected a breakpoint stop, got {other:?}"),
    };
    debuggee
        .set_breakpoints(Vec::new())
        .expect("the breakpoint set was cleared");
    stop
}

/// let the program run to its end, through whatever it stops at on the way
fn to_exit(debuggee: &mut Debuggee) {
    loop {
        match debuggee
            .run(&mut bpd_test::reporting::Unreported)
            .expect("the debuggee was resumed")
        {
            Running::Exited { status, .. } => {
                assert!(status.success(), "the program exited with {status}");
                return;
            }
            Running::Stopped { .. } => {}
            other => panic!("expected the program to exit, got {other:?}"),
        }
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
