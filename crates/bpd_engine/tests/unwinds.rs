//! running a frame again from under the frames it called, against a real
//! interpreter
//!
//! what is claimed is that a frame can be reached wherever in its body it made
//! the call, and that nothing of the program runs on the way. so what is asserted
//! is what the **program** did, line by line, against what it does when nobody is
//! debugging it: up to where it was held, and then on from where the frame it was
//! sent back to began

use std::ffi::OsString;
use std::path::Path;

use bpd_core::python::Capabilities;
use bpd_core::{
    Abandoned, Again, Binding, Blocked, Catchpoint, Detail, Evaluated, Frame, FrameId, FrameKind,
    HeldIn, Missed, Refusal, Reporting, Request, Reset, Response, Restarted, Running,
    SourceBreakpoint, StepKind, Stop, StopReason, Unresettable, Unwinding, WatchAccess,
};
use bpd_engine::{Debuggee, Launched};
use bpd_test::debuggee::{Fixture, line_of};
use bpd_test::reporting::{Children, Unreported};

/// what every program here begins with
///
/// each line is written as it happens rather than collected, so that a program
/// whose own module is run again has not lost what it said the first time
const LOGGING: &str = "import pathlib, sys
def log(*said):
    with open(pathlib.Path(__file__).parent / 'ran.txt', 'a') as ran: print(*said, file=ran)
";

/// a program, and the frames of it that are asked to run again
struct Shape {
    name: &'static str,
    /// the program after [`LOGGING`], held at the first line that ends `# here`
    program: &'static str,
    /// for each frame above the held one that is asked about, how deep it is and
    /// what it logs as it begins
    frames: &'static [(usize, &'static str)],
}

/// as it was reported: the call is the last thing `f` does
const THE_LAST_STATEMENT: Shape = Shape {
    name: "the_last_statement",
    program: "
def g():
    log('g')
    x = 1  # here
def f():
    log('f')
    g()
log('module')
f()
log('done')
",
    frames: &[(1, "f")],
};

const RETURNED_AS_IT_IS: Shape = Shape {
    name: "returned_as_it_is",
    program: "
def g(n):
    log('g', n)
    x = n  # here
    return x
def f(n):
    log('f', n)
    return g(n + 1)
def e(n):
    log('e', n)
    return f(n + 1) * 2
log('done', e(1))
",
    frames: &[(1, "f 2"), (2, "e 1")],
};

/// a function on one line, whose first line is the line it is on already
const ON_ONE_LINE: Shape = Shape {
    name: "on_one_line",
    program: "
def g(n):
    log('g', n)
    return n  # here
def f(n): return log('f', n) or g(n)
e = lambda n: log('e', n) or f(n)
def d(n): log('d', n); e(n)
log('done', d(1))
",
    frames: &[(1, "f 1"), (2, "e 1"), (3, "d 1")],
};

/// more on the operand stack than cpython's own move can take off
const WITH_OPERANDS: Shape = Shape {
    name: "with_operands",
    program: "
def g(n):
    log('g', n)
    return n  # here
def f(n):
    log('f', n)
    made = [n, 2, *(3, 4), max(5, g(n))]
    return made
def e(n):
    log('e', n)
    a = n
    return [a, a, a, a, a, a, a, a, a, a, a, a, a, a, a, a, a, a, a, a, a, a, a, a, a, a, a, f(a)]
def d(n, **rest):
    log('d', n)
    return f'{n}{e(n)!r:>5}' + '%s' % (rest,)
log('done', d(1, more=2))
",
    frames: &[(1, "f 1"), (2, "e 1"), (3, "d 1")],
};

/// every kind of block, each held from inside it
const IN_A_LOOP: Shape = Shape {
    name: "in_a_loop",
    program: "
def g(n):
    log('g', n)
    if n == 11:
        x = 1  # here
    return n
def f(n):
    log('f', n)
    for a in range(2):
        for b in (10, 11):
            for c in {'k': a}.items():
                g(b)
def e(n):
    log('e', n)
    while n:
        n = f(n)
log('done', e(1))
",
    frames: &[(1, "f 1")],
};

const IN_A_HANDLER: Shape = Shape {
    name: "in_a_handler",
    program: "
def g(n):
    log('g', n, repr(sys.exception()))
    return n  # here
def f(n):
    log('f', n, repr(sys.exception()))
    try:
        raise ValueError(n)
    except ValueError as error:
        g(n)
def e(n):
    log('e', n, repr(sys.exception()))
    try:
        raise KeyError(n)
    except KeyError:
        return f(n)
def d(n):
    log('d', n, repr(sys.exception()))
    try:
        e(n)
    finally:
        log('finally')
def c(n):
    log('c', n, repr(sys.exception()))
    try:
        try:
            raise OSError(n)
        finally:
            d(n)
    except OSError:
        log('caught')
log('done', c(1), sys.exception())
",
    frames: &[
        (1, "f 1 KeyError(1)"),
        (2, "e 1 OSError(1)"),
        (3, "d 1 OSError(1)"),
        (4, "c 1 None"),
    ],
};

const IN_AN_EXCEPT_STAR: Shape = Shape {
    name: "in_an_except_star",
    program: "
def g(n):
    log('g', n, repr(sys.exception()))
    return n  # here
def f(n):
    log('f', n, repr(sys.exception()))
    try:
        raise ExceptionGroup('both', [ValueError(n), KeyError(n)])
    except* ValueError as some:
        g(n)
    except* KeyError:
        log('the rest')
def e(n):
    log('e', n)
    try:
        raise ExceptionGroup('one', [ValueError(n)])
    except* ValueError:
        f(n)
log('done', e(1))
",
    frames: &[
        (1, "f 1 ExceptionGroup('one', [ValueError(1)])"),
        (2, "e 1"),
    ],
};

const RECURSIVE: Shape = Shape {
    name: "recursive",
    program: "
def f(n):
    log('f', n)
    if n == 0:
        return 0  # here
    return n + f(n - 1)
log('done', f(3))
",
    frames: &[(1, "f 1"), (2, "f 2"), (3, "f 3")],
};

/// a comprehension is inlined, and its variable is a slot of the frame
const IN_A_COMPREHENSION: Shape = Shape {
    name: "in_a_comprehension",
    program: "
def g(n):
    log('g', n)
    return n  # here
def f(n):
    log('f', n)
    return [g(a) for a in range(n)]
def e(n):
    log('e', n)
    return {b: f(b + 1) for b in range(n)}
log('done', e(2))
",
    frames: &[(1, "f 1"), (2, "e 2")],
};

/// cells of its own: a local, a parameter, a name a comprehension has as well,
/// and the `__class__` a class body makes
const WITH_CELLS: Shape = Shape {
    name: "with_cells",
    program: "
def g(n):
    log('g', n)
    return n  # here
def f(n, *rest, **more):
    log('f', n, rest, more)
    counted = 0
    def count():
        nonlocal counted
        counted += 1
        return counted + n + len(rest) + len(more)
    count()
    g(count())
    return count()
def e(n):
    log('e', n)
    later = n
    before = lambda: later
    made = [(lambda: later)() + f(later, 1, k=2) for later in range(n)]
    return made, before()
def d(n):
    log('d', n)
    class Made:
        log('Made', n)
        total = sum(e(n)[0])
        def own(self): return __class__.total
    return Made().own()
log('done', d(1))
",
    frames: &[(1, "f 0 (1,) {'k': 2}"), (2, "e 1"), (3, "Made 1")],
};

/// a method, a default, a keyword only, and what a decorator wraps
const CALLED_EVERY_WAY: Shape = Shape {
    name: "called_every_way",
    program: "
import functools
def loud(wrapped):
    @functools.wraps(wrapped)
    def loudly(*args, **kwargs):
        log('loudly', args[1:])
        return wrapped(*args, **kwargs)
    return loudly
class C:
    @loud
    def g(self, n, /, m=2, *, k):
        log('g', n, m, k)
        return n  # here
    def f(self, *rest, **more):
        log('f', rest, more)
        return type(self).g(self, *rest, **more)
    @property
    def e(self):
        log('e')
        return self.f(1, k=3)
log('done', C().e)
",
    frames: &[(1, "loudly (1,)"), (2, "f (1,) {'k': 3}"), (3, "e")],
};

/// a test for each shape, so that they run beside each other
macro_rules! shapes {
    ($($name:ident: $shape:expr;)*) => {
        $(
            #[test]
            fn $name() {
                reached_from_everywhere(&$shape);
            }
        )*
    };
}

shapes! {
    a_frame_is_reached_the_last_statement: THE_LAST_STATEMENT;
    a_frame_is_reached_returned_as_it_is: RETURNED_AS_IT_IS;
    a_frame_is_reached_on_one_line: ON_ONE_LINE;
    a_frame_is_reached_with_operands: WITH_OPERANDS;
    a_frame_is_reached_in_a_loop: IN_A_LOOP;
    a_frame_is_reached_in_a_handler: IN_A_HANDLER;
    a_frame_is_reached_in_an_except_star: IN_AN_EXCEPT_STAR;
    a_frame_is_reached_recursive: RECURSIVE;
    a_frame_is_reached_in_a_comprehension: IN_A_COMPREHENSION;
    a_frame_is_reached_with_cells: WITH_CELLS;
    a_frame_is_reached_called_every_way: CALLED_EVERY_WAY;
}

/// the line a shape is held at
fn here(program: &str) -> u32 {
    let found = program
        .lines()
        .position(|line| line.ends_with("# here"))
        .expect("the program says where it is held");
    u32::try_from(found + 1).expect("a program is short")
}

fn read(fixture: &Fixture) -> Vec<String> {
    std::fs::read_to_string(fixture.directory().join("ran.txt"))
        .expect("the program said what it ran")
        .lines()
        .map(str::to_string)
        .collect()
}

/// what the program should have said by its end, given that the frame that logged
/// `began` was run again when `before` had been said
///
/// everything here is a pure function of what it is called with, so a frame that
/// starts over does exactly what it did the first time
fn run_again(whole: &[String], before: &[String], began: &str) -> Vec<String> {
    let from = before
        .iter()
        .rposition(|said| said == began)
        .unwrap_or_else(|| panic!("`{began}` was not said before the stop: {before:?}"));
    before.iter().chain(&whole[from..]).cloned().collect()
}

/// run each frame a shape names again, on a program of its own each time
fn reached_from_everywhere(shape: &Shape) {
    let program = format!("{LOGGING}{}", shape.program);
    let undebugged = Fixture::new(&format!("{}_undebugged", shape.name), &program);
    let mut debuggee = launch(&undebugged);
    to_exit(&mut debuggee);
    let whole = read(&undebugged);

    for (depth, began) in shape.frames {
        let what = format!("{} at depth {depth}", shape.name);
        let fixture = Fixture::new(&format!("{}_{depth}", shape.name), &program);
        let mut debuggee = launch(&fixture);
        held_at(&mut debuggee, &fixture.path(), here(&program));
        let before = read(&fixture);
        let target = frames(&mut debuggee)[*depth].clone();
        assert!(offered(&target), "{what}: {target:?}");

        let (unwinding, reset) = unwound(&mut debuggee, *depth);
        assert_eq!(unwinding.above.len(), *depth, "{what}");
        assert_eq!(reset.frame.function, target.name(), "{what}");

        // the frame is the one the thread is executing, at the line its `def`
        // is on, with nothing but its parameters
        let now = frames(&mut debuggee);
        assert_eq!(now[0].name(), target.name(), "{what}");
        assert_eq!(now[0].line, reset.frame.line, "{what}");
        assert_eq!(read(&fixture), before, "{what}: nothing ran on the way");

        to_exit(&mut debuggee);
        assert_eq!(read(&fixture), run_again(&whole, &before, began), "{what}");
    }
}

/// a module is a frame like any other, and is run again from its first statement
///
/// its names are its globals, which nothing empties — so what it is sent back to
/// is a pass over a namespace that is already full
#[test]
fn a_module_is_run_again_from_its_first_statement() {
    for (name, first, program) in [
        (
            "module_as_reported",
            1,
            "def f():\n    a = 2\n    print(a)  # here\n\nf()\n",
        ),
        (
            "module_with_an_inlined_comprehension",
            3,
            "\n\nimport warnings\nwarnings.simplefilter('error')\ndef f(n):\n    \
             return n  # here\nmade = [f(n) for n in range(2)]\n",
        ),
    ] {
        let fixture = Fixture::new(name, program);
        let mut debuggee = launch(&fixture);
        held_at(&mut debuggee, &fixture.path(), here(program));
        let (_, reset) = unwound(&mut debuggee, 1);
        assert_eq!(reset.frame.function, "<module>", "{name}");
        assert_eq!(reset.frame.line, first, "{name}");
        assert!(reset.names_still_bound, "{name}");

        // `f` is still bound, which is the thing that is said of it
        let frame = frames(&mut debuggee)[0].id;
        let bound = debuggee
            .evaluate(frame, "f.__name__", Detail::default())
            .expect("the evaluation was answered");
        assert!(
            matches!(bound, Evaluated::Value { .. }),
            "{name}: {bound:?}"
        );

        // and it is called again
        held_at(&mut debuggee, &fixture.path(), here(program));
        to_exit(&mut debuggee);
    }
}

/// a function whose locals say whether it started over
const LOCALS: &str = "
def g():
    return 1  # here
def f(a, *rest, k=2):
    try:
        late
    except UnboundLocalError:
        log('unbound')
    else:
        log('bound', late)
    late = a
    a_cell = [late]
    g()
f(1, 3)
log('done')
";

#[test]
fn a_frame_starts_over_with_nothing_but_its_parameters_bound() {
    let program = format!("{LOGGING}{LOCALS}");
    let fixture = Fixture::new("unwind_locals", &program);
    let mut debuggee = launch(&fixture);
    held_at(&mut debuggee, &fixture.path(), here(&program));
    let (_, reset) = unwound(&mut debuggee, 1);
    assert_eq!(reset.kept, ["a", "k", "rest"]);
    assert_eq!(reset.emptied, ["late", "a_cell"]);
    assert!(!reset.names_still_bound);
    to_exit(&mut debuggee);
    assert_eq!(read(&fixture), ["unbound", "unbound", "done"]);
}

/// frames that are the last holder of something with a finaliser, one that is an
/// exception, and one that is a suspended generator
const FINALISED: &str = "
import contextlib
class Noisy(Exception):
    def __del__(self):
        log('gone', *self.args)  # finalised
@contextlib.contextmanager
def managed():
    try:
        yield
    finally:
        log('managed closed')
class Opened:
    def __enter__(self): log('entered')
    def __exit__(self, *unused): log('exited')
def g():
    mine = Noisy('local of g')
    return 1  # here
def f():
    log('f')
    try:
        raise Noisy('handled by f')
    except Noisy:
        with managed(), Opened():
            return (Noisy('operand of f'), g())
def e():
    log('e')
    held = Noisy('local of e')
    f()
e()
log('done')
";

#[test]
fn what_the_frames_held_is_finalised_before_the_stop_and_not_on_the_way() {
    let program = format!("{LOGGING}{FINALISED}");
    let fixture = Fixture::new("unwind_finalised", &program);
    let mut debuggee = launch(&fixture);
    held_at(&mut debuggee, &fixture.path(), here(&program));
    assert_eq!(read(&fixture), ["e", "f", "entered"]);

    // a breakpoint in a finaliser is not a place an unwind can be held: the
    // frames have been written, and there is nothing to go back to
    let resolved = debuggee
        .set_breakpoints(vec![SourceBreakpoint::at(
            1,
            fixture.path(),
            line_of(&program, "# finalised"),
        )])
        .expect("the breakpoint request was answered");
    assert!(matches!(resolved[0].binding, Binding::Bound { .. }));
    let (unwinding, _) = unwound(&mut debuggee, 2);
    let blocks: Vec<(&str, bool, usize)> = unwinding
        .above
        .iter()
        .map(|one| {
            (
                one.at.function.as_str(),
                one.inside_a_block,
                one.discarding.len(),
            )
        })
        .collect();
    assert_eq!(blocks, [("g", false, 0), ("f", true, 0)]);

    let mut gone = read(&fixture).split_off(3);
    gone.sort();
    assert_eq!(
        gone,
        [
            "gone handled by f",
            "gone local of e",
            "gone local of g",
            "gone operand of f",
            // the generator's own, and `Opened.__exit__` is not here
            "managed closed",
        ]
    );
    debuggee
        .set_breakpoints(Vec::new())
        .expect("the breakpoint set was cleared");
    to_exit(&mut debuggee);
    assert_eq!(
        read(&fixture).last().map(String::as_str),
        Some("done"),
        "the program went on to its end"
    );
}

#[test]
fn the_line_after_the_landing_is_the_first_of_the_body() {
    let program = format!("{LOGGING}{}", RETURNED_AS_IT_IS.program);
    let fixture = Fixture::new("unwind_then_step", &program);
    let mut debuggee = launch(&fixture);
    held_at(&mut debuggee, &fixture.path(), here(&program));
    let (_, reset) = unwound(&mut debuggee, 1);
    assert_eq!(reset.frame.line, line_of(&program, "def f(n):"));

    let stop = debuggee.held()[0].stop;
    debuggee
        .step(stop, StepKind::Over)
        .expect("the step was taken up");
    let stop = landed(&mut debuggee);
    assert_eq!(
        frames(&mut debuggee)[0].line,
        line_of(&program, "    log('f', n)"),
        "{:?}",
        stop.reason
    );
    to_exit(&mut debuggee);
}

#[test]
fn a_breakpoint_on_the_first_line_is_hit_after_the_landing() {
    // both the ordinary shape and the one where every line of the function is the
    // line the landing was made at
    for (name, program, line) in [
        (
            "first_line_hit",
            RETURNED_AS_IT_IS.program,
            "    log('f', n)",
        ),
        ("only_line_hit", ON_ONE_LINE.program, "def f(n): return"),
    ] {
        let program = format!("{LOGGING}{program}");
        let fixture = Fixture::new(name, &program);
        let mut debuggee = launch(&fixture);
        held_at(&mut debuggee, &fixture.path(), here(&program));
        let line = line_of(&program, line);
        debuggee
            .set_breakpoints(vec![SourceBreakpoint::at(1, fixture.path(), line)])
            .expect("the breakpoint request was answered");
        unwound(&mut debuggee, 1);
        let hit = went_on(&mut debuggee);
        assert!(
            matches!(&hit.reason, StopReason::Breakpoint { line: hit, .. } if *hit == line),
            "{name}: {:?}",
            hit.reason
        );
        debuggee
            .set_breakpoints(Vec::new())
            .expect("the breakpoint set was cleared");
        to_exit(&mut debuggee);
    }
}

#[test]
fn a_frame_can_be_run_again_as_often_as_it_is_asked() {
    let program = format!("{LOGGING}{}", RETURNED_AS_IT_IS.program);
    let fixture = Fixture::new("unwind_repeatedly", &program);
    let mut debuggee = launch(&fixture);
    for _ in 0..20 {
        held_at(&mut debuggee, &fixture.path(), here(&program));
        unwound(&mut debuggee, 2);
    }
    to_exit(&mut debuggee);
    let ran = read(&fixture);
    assert_eq!(ran.iter().filter(|said| *said == "e 1").count(), 21);
    assert_eq!(ran.last().map(String::as_str), Some("done 6"));
}

/// a profiler of the program's own, on the id the landing is made on first
///
/// `g` returns a name and not a constant, because 3.13 has an instruction that
/// returns a constant of the function's own, and being sent to that one returns it
const PROFILED: &str = "
mon = sys.monitoring
mon.use_tool_id(4, 'mine')
def returned(code, offset, value):
    if code.co_name in 'fg': log('returned', code.co_name, value)
def g():
    log('g')
    one = 1  # here
    return one
def f():
    log('f')
    return g()
def e():
    log('e')
    return f()
mon.register_callback(4, mon.events.PY_RETURN, returned)
mon.set_events(4, mon.events.PY_RETURN)
e()
log('done', mon.get_tool(4), mon.get_events(4), [mon.get_tool(n) for n in (1, 2, 3, 5)])
";

#[test]
fn another_tool_is_told_of_the_returns_and_is_left_as_it_was() {
    let program = format!("{LOGGING}{PROFILED}");
    let fixture = Fixture::new("unwind_profiled", &program);
    let mut debuggee = launch(&fixture);
    held_at(&mut debuggee, &fixture.path(), here(&program));
    unwound(&mut debuggee, 2);
    to_exit(&mut debuggee);
    let ran = read(&fixture);
    assert_eq!(
        ran[..11],
        [
            "e",
            "f",
            "g",
            "returned g None",
            "returned f None",
            "e",
            "f",
            "g",
            "returned g 1",
            "returned f 1",
            // `PY_RETURN` is 4
            "done mine 4 [None, None, None, None]",
        ]
    );
}

#[test]
fn a_tool_that_raises_on_the_way_is_said_and_the_program_goes_on_with_it() {
    let program = format!(
        "{LOGGING}{}",
        PROFILED
            .replace(
                "    if code.co_name in 'fg': log('returned', code.co_name, value)",
                "    if code.co_name == 'f' and value is None: raise LookupError('not today')",
            )
            .replace(
                "\ne()\n",
                "\ntry: e()\nexcept LookupError as error: log('caught', error)\n",
            )
    );
    let fixture = Fixture::new("unwind_tool_raised", &program);
    let mut debuggee = launch(&fixture);
    held_at(&mut debuggee, &fixture.path(), here(&program));
    let stack = frames(&mut debuggee);
    debuggee
        .restart_frame(stack[2].id, Again::InPlace)
        .expect("the restart was answered");
    let stop = landed(&mut debuggee);
    match &stop.reason {
        StopReason::RestartAbandoned {
            function,
            why:
                why @ Abandoned::AnotherToolRaised {
                    error: Some(error),
                    reached_a_handler: false,
                },
            ..
        } => {
            assert_eq!(function, "e");
            assert_eq!(error.message, "not today");
            assert!(why.to_string().contains("not today"), "{why}");
        }
        other => panic!("expected the tool's exception to be said, got {other:?}"),
    }
    to_exit(&mut debuggee);
    assert_eq!(
        read(&fixture),
        [
            "e",
            "f",
            "g",
            "caught not today",
            "done mine 4 [None, None, None, None]"
        ]
    );
}

/// a tool of the program's own that raises from the events its `EVENTS` names, on
/// an id that is told before the one a landing is made on
const RAISING: &str = "
mon = sys.monitoring
mon.use_tool_id(5, 'mine')
E = mon.events
raising = []
def told(event):
    def callback(code, *rest):
        if event in raising and code.co_filename == __file__ and code.co_name != 'log':
            if ONCE: raising.remove(event)
            raise LookupError('from ' + event)
    return callback
for event in ('PY_RETURN', 'LINE', 'PY_UNWIND', 'EXCEPTION_HANDLED'):
    mon.register_callback(5, getattr(E, event), told(event))
mon.set_events(5, E.PY_RETURN | E.LINE | E.PY_UNWIND | E.EXCEPTION_HANDLED)
def on_the_way(code, offset, value):
    if code.co_name == 'g' and not raised:
        raised.append(1)
        raising.extend(EVENTS)
raised = []
mon.use_tool_id(4, 'arms it')
mon.register_callback(4, E.PY_RETURN, on_the_way)
mon.set_events(4, E.PY_RETURN)
def g():
    log('g')
    one = 1  # here
    return one
def f():
    try: x = g()
    except LookupError as error:
        log('caught in f', error)
    log('went on')
def e():
    log('e')
    f()
def hook(*unused):
    log('hook')  # told again
sys.excepthook = hook
try: e()
except LookupError as error:
    log('caught', error)
log('done', [mon.get_tool(n) for n in range(1, 6)])
";

/// `RAISING` with what it raises from, held in `g` and with the frame at `depth`
/// asked to run again
fn asked_of_a_raising_tool(
    name: &str,
    events: &str,
    once: bool,
    depth: usize,
) -> (Fixture, String, Debuggee) {
    let once = if once { "True" } else { "False" };
    let program = format!(
        "{LOGGING}{}",
        RAISING
            .replace("EVENTS)", &format!("{events})"))
            .replace("ONCE", once)
    );
    let fixture = Fixture::new(name, &program);
    let mut debuggee = launch(&fixture);
    held_at(&mut debuggee, &fixture.path(), here(&program));
    let stack = frames(&mut debuggee);
    debuggee
        .restart_frame(stack[depth].id, Again::InPlace)
        .expect("the restart was answered");
    (fixture, program, debuggee)
}

/// what an abandoned restart was abandoned for, and the function it was of
fn abandoned(stop: &Stop) -> (&str, Option<&str>, bool) {
    match &stop.reason {
        StopReason::RestartAbandoned {
            function,
            why:
                Abandoned::AnotherToolRaised {
                    error,
                    reached_a_handler,
                },
            ..
        } => (
            function,
            error.as_ref().map(|error| error.message.as_str()),
            *reached_a_handler,
        ),
        other => panic!("expected the tool's exception to be said, got {other:?}"),
    }
}

/// the target is not one of the frames that were sent where nothing covers them:
/// it is at its first line, and its first line can be in a `try`
#[test]
fn what_a_tool_raises_at_the_landing_can_reach_a_handler_of_the_target_itself() {
    let (fixture, _, mut debuggee) =
        asked_of_a_raising_tool("unwind_raised_at_landing", "['LINE']", true, 1);
    let stop = landed(&mut debuggee);
    assert_eq!(abandoned(&stop), ("f", Some("from LINE"), true));
    let stack = frames(&mut debuggee);
    assert_eq!(stack[0].name(), "f");

    // held on the way into a handler, where no frame can be sent anywhere
    match debuggee.restart_frame(stack[0].id, Again::InPlace) {
        Err(bpd_engine::Error::Session(bpd_core::Error::Refused {
            reason:
                Refusal::NotRestartable {
                    reason: Blocked::NotAtALine { held_in },
                    ..
                },
        })) => assert_eq!(held_in, HeldIn::Handled),
        other => panic!("expected the restart to be refused, got {other:?}"),
    }
    let held = debuggee.held()[0].stop;
    debuggee
        .step(held, StepKind::Over)
        .expect("the step was taken up");
    landed(&mut debuggee);
    to_exit(&mut debuggee);
    assert_eq!(
        read(&fixture),
        [
            "e",
            "g",
            "caught in f from LINE",
            "went on",
            "done [None, None, None, 'arms it', 'mine']"
        ]
    );
}

/// a handler is where it is going and not where it stops: an `except` can fail to
/// match, and a `finally` never does
#[test]
fn an_exception_on_its_way_into_a_handler_is_not_said_to_have_been_caught() {
    for (name, handler) in [
        ("not_matched", "except ValueError:"),
        ("finally", "finally:"),
    ] {
        let program = format!(
            "{LOGGING}{}",
            RAISING
                .replace("EVENTS)", "['LINE'])")
                .replace("ONCE", "True")
                .replace(
                    "except LookupError as error:\n        log('caught in f', error)",
                    &format!("{handler}\n        log('handled')")
                )
        );
        let fixture = Fixture::new(&format!("unwind_{name}"), &program);
        let mut debuggee = launch(&fixture);
        held_at(&mut debuggee, &fixture.path(), here(&program));
        let stack = frames(&mut debuggee);
        debuggee
            .restart_frame(stack[1].id, Again::InPlace)
            .expect("the restart was answered");
        let stop = landed(&mut debuggee);
        assert_eq!(abandoned(&stop), ("f", Some("from LINE"), true), "{name}");
        if let StopReason::RestartAbandoned { why, .. } = &stop.reason {
            assert!(!why.to_string().contains("caught"), "{name}: {why}");
        }
        to_exit(&mut debuggee);
        assert!(
            read(&fixture).contains(&"caught from LINE".to_string()),
            "{name}: it left `f`: {:?}",
            read(&fixture)
        );
    }
}

/// cpython stops at the first tool that raises, so a tool that raises from being
/// told of the unwinding as well keeps bpd from being told of it, and what bpd is
/// told of next is not what ended the unwind
#[test]
fn a_tool_that_keeps_raising_does_not_leave_the_unwind_behind() {
    let (fixture, _, mut debuggee) =
        asked_of_a_raising_tool("unwind_raised_twice", "['LINE', 'PY_UNWIND']", true, 2);
    let stop = landed(&mut debuggee);
    assert_eq!(abandoned(&stop), ("e", None, false));
    to_exit(&mut debuggee);
    assert_eq!(
        read(&fixture).last().map(String::as_str),
        Some("done [None, None, None, 'arms it', 'mine']"),
        "and the id is given back"
    );
}

/// and one that raises from everything leaves bpd's own events to say it on, at the
/// first one there is, which goes on to decide what it would have
#[test]
fn an_unwind_bpd_was_never_told_the_end_of_is_said_at_the_next_event_it_is_told_of() {
    let program = format!(
        "{LOGGING}{}",
        RAISING
            .replace("EVENTS)", "['LINE', 'PY_UNWIND', 'EXCEPTION_HANDLED'])")
            .replace("ONCE", "False")
            // it is the hook that is told of, once the program has no frame left
            .replace("!= 'log'", "not in ('log', 'hook')")
    );
    let fixture = Fixture::new("unwind_never_told", &program);
    let mut debuggee = launch(&fixture);
    held_at(&mut debuggee, &fixture.path(), here(&program));
    let told = line_of(&program, "# told again");
    debuggee
        .set_breakpoints(vec![SourceBreakpoint::at(1, fixture.path(), told)])
        .expect("the breakpoint request was answered");
    let stack = frames(&mut debuggee);
    debuggee
        .restart_frame(stack[2].id, Again::InPlace)
        .expect("the restart was answered");
    let stop = landed(&mut debuggee);
    assert_eq!(abandoned(&stop), ("e", None, false));
    assert_eq!(frames(&mut debuggee)[0].name(), "hook");
    let hit = went_on(&mut debuggee);
    assert!(
        matches!(&hit.reason, StopReason::Breakpoint { line, .. } if *line == told),
        "{:?}",
        hit.reason
    );
    match debuggee
        .run(&mut Unreported)
        .expect("the debuggee was resumed")
    {
        Running::Exited { status, .. } => assert!(!status.success(), "the program had failed"),
        other => panic!("expected the program to exit, got {other:?}"),
    }
    assert_eq!(read(&fixture), ["e", "g", "hook"]);
}

/// a tool whose exceptions end in a finaliser, which cpython hands to a hook that
/// is not python, so nothing says where they went and the program goes on
const SWALLOWED: &str = "
mon = sys.monitoring
mon.use_tool_id(5, 'mine')
E = mon.events
armed, swallowed = [], []
def told(code, *rest):
    if armed and code.co_name in ('f', 'g', 'e', '__del__'): raise LookupError('mine')
def returned(code, offset, value):
    if code.co_name == 'g' and value is None: armed.append(1)
for event in (E.LINE, E.PY_UNWIND, E.EXCEPTION_HANDLED): mon.register_callback(5, event, told)
mon.register_callback(5, E.PY_RETURN, returned)
mon.set_events(5, E.LINE | E.PY_UNWIND | E.EXCEPTION_HANDLED | E.PY_RETURN)
def g():
    one = 1  # here
    return one
def f():
    return g()
def e():
    return f()
class C:
    def __del__(self): e()
sys.unraisablehook = swallowed.append
C()
";

/// [`SWALLOWED`] and then `rest`, held in `g`
fn swallowed(name: &str, rest: &str) -> (Fixture, String, Debuggee) {
    let program = format!("{LOGGING}{SWALLOWED}{rest}");
    let fixture = Fixture::new(name, &program);
    let mut debuggee = launch(&fixture);
    held_at(&mut debuggee, &fixture.path(), here(&program));
    (fixture, program, debuggee)
}

/// restart `f` from [`SWALLOWED`]'s stop, and wait for the program to be held again
fn lost(debuggee: &mut Debuggee) -> Stop {
    let id = frames(debuggee)[1].id;
    debuggee
        .restart_frame(id, Again::InPlace)
        .expect("the restart was answered");
    landed(debuggee)
}

/// the line it is said at has not run. a step from there goes to the one after, and
/// a breakpoint on it is still hit
#[test]
fn a_line_an_unwind_is_said_to_be_lost_at_is_still_to_be_run() {
    let rest = "one = 1  # after\ntwo = 2  # next\nthree = 3  # third\nlog('done')\n";
    for (name, armed, then) in [
        ("lost_then_step", "# third", "# next"),
        ("lost_then_hit", "# after", "# after"),
    ] {
        let (fixture, program, mut debuggee) = swallowed(name, rest);
        debuggee
            .set_breakpoints(vec![SourceBreakpoint::at(
                1,
                fixture.path(),
                line_of(&program, armed),
            )])
            .expect("the breakpoint request was answered");
        let stop = lost(&mut debuggee);
        assert_eq!(abandoned(&stop), ("f", None, false), "{name}");
        assert_eq!(
            frames(&mut debuggee)[0].line,
            line_of(&program, "# after"),
            "{name}"
        );
        let held = debuggee.held()[0].stop;
        debuggee
            .step(held, StepKind::Over)
            .expect("the step was taken up");
        landed(&mut debuggee);
        assert_eq!(
            frames(&mut debuggee)[0].line,
            line_of(&program, then),
            "{name}"
        );
        debuggee
            .set_breakpoints(Vec::new())
            .expect("the breakpoint set was cleared");
        to_exit(&mut debuggee);
    }
}

/// what the program does afterwards is its own: an exception of its is not the
/// tool's, and a catchpoint it reaches holds it
#[test]
fn a_program_that_has_gone_on_past_a_lost_unwind_is_not_taken_for_one_in_the_middle_of_it() {
    let (fixture, _, mut debuggee) = swallowed(
        "lost_then_raised",
        "try: {}['theirs']\nexcept KeyError: log('handled')\nlog('done')\n",
    );
    let stop = lost(&mut debuggee);
    assert_eq!(abandoned(&stop), ("f", None, false));
    to_exit(&mut debuggee);
    assert_eq!(read(&fixture), ["handled", "done"]);

    let (fixture, _, mut debuggee) = swallowed(
        "lost_then_caught",
        "sys.audit('mine.happened')\nlog('done')\n",
    );
    debuggee
        .set_catchpoints(vec![Catchpoint::on(7, "mine.happened").custom()])
        .expect("the catchpoints were answered");
    let stop = lost(&mut debuggee);
    assert_eq!(abandoned(&stop), ("f", None, false));
    let caught = went_on(&mut debuggee);
    assert!(
        matches!(&caught.reason, StopReason::Caught { .. }),
        "{:?}",
        caught.reason
    );
    to_exit(&mut debuggee);
    assert_eq!(read(&fixture), ["done"]);
}

/// moved from the landing, the frame is not at the line it landed on, and bpd is
/// still about to be told of that line
#[test]
fn a_line_a_frame_is_moved_from_at_the_landing_is_not_reported_as_reached() {
    let body = "a = 1  # first\ng(a)\nb = 2\nc = 3  # to\nd = 4  # then\n";
    let g = "def g(x):\n    return x  # here\n";
    let function = format!(
        "{g}def f():\n    {}\nf()\n",
        body.trim_end().replace('\n', "\n    ")
    );
    let module = "import sys  # first\ndef g(x):\n    return x  # here\ng(1)\nb = 2\nc = 3  # to\nd = 4  # then\n";
    for (name, program) in [
        ("moved_function", function.as_str()),
        ("moved_module", module),
    ] {
        for step in [true, false] {
            let what = format!("{name}, stepping: {step}");
            let fixture = Fixture::new(&format!("{name}_{step}"), program);
            let mut debuggee = launch(&fixture);
            debuggee
                .set_breakpoints(vec![
                    SourceBreakpoint::at(1, fixture.path(), line_of(program, "# first")),
                    SourceBreakpoint::at(2, fixture.path(), here(program)),
                ])
                .expect("the breakpoint request was answered");
            while frames(&mut debuggee)[0].name() != "g" {
                went_on(&mut debuggee);
            }
            unwound(&mut debuggee, 1);
            let frame = frames(&mut debuggee)[0].id;
            debuggee
                .set_next_statement(frame, line_of(program, "# to"))
                .expect("the frame was moved");
            if step {
                let held = debuggee.held()[0].stop;
                debuggee
                    .step(held, StepKind::Over)
                    .expect("the step was taken up");
                landed(&mut debuggee);
                assert_eq!(
                    frames(&mut debuggee)[0].line,
                    line_of(program, "# then"),
                    "{what}"
                );
            }
            to_exit(&mut debuggee);
        }
    }
}

/// the frame of a module that has gone is not what its address says it is
#[test]
fn a_landing_bpds_own_tool_was_not_told_of_is_not_taken_for_a_line_of_something_else() {
    let program = "def h():\n    b = 1  # hit\n    return b\nimport mod\nh()\nh()\n";
    let fixture = Fixture::new("landing_reused", program);
    fixture.sibling("mod", "import other\nvalue = other.g()\n");
    let other = fixture.sibling("other", "def g():\n    return 1\n");
    let mut debuggee = launch(&fixture);
    let hit = SourceBreakpoint::at(1, fixture.path(), line_of(program, "# hit"));
    debuggee
        .set_breakpoints(vec![hit.clone(), SourceBreakpoint::at(2, other, 2)])
        .expect("the breakpoint request was answered");
    went_on(&mut debuggee);
    assert_eq!(frames(&mut debuggee)[0].name(), "g");
    unwound(&mut debuggee, 1);
    debuggee
        .set_breakpoints(vec![hit])
        .expect("the breakpoint request was answered");
    for from in [5, 6] {
        let stop = went_on(&mut debuggee);
        assert!(
            matches!(&stop.reason, StopReason::Breakpoint { line: 2, .. }),
            "{:?}",
            stop.reason
        );
        assert_eq!(frames(&mut debuggee)[1].line, from);
    }
    to_exit(&mut debuggee);
}

/// a landing tells bpd's own tool nothing when nothing was armed there, and then the
/// next line that looks the same is the program's
#[test]
fn a_breakpoint_set_at_the_landing_is_hit_by_the_next_call() {
    // nothing on the one line of it but itself, and every call has the same frame
    let program = "def g(n):
    return n  # here
def f(n):
    return g(n)  # line
f(0)
for i in range(3): f(i)
";
    let fixture = Fixture::new("landing_then_called", program);
    let mut debuggee = launch(&fixture);
    held_at(&mut debuggee, &fixture.path(), here(program));
    let line = line_of(program, "# line");
    unwound(&mut debuggee, 1);
    debuggee
        .set_breakpoints(vec![SourceBreakpoint::at(1, fixture.path(), line)])
        .expect("the breakpoint request was answered");
    // so that this pass goes by without it, as bpd says it does
    let frame = frames(&mut debuggee)[0].id;
    debuggee
        .set_next_statement(frame, line)
        .expect("the frame was moved");
    for n in 0..3 {
        went_on(&mut debuggee);
        let stack = frames(&mut debuggee);
        assert_eq!((stack[0].name(), stack[0].line), ("f", line), "call {n}");
        assert_eq!(evaluated(&mut debuggee, "n"), n.to_string());
    }
    to_exit(&mut debuggee);
}

/// another thread going through the same code has bpd forget the lines of it that
/// hold nothing, so the first this one is told of can be the one it landed on
#[test]
fn a_loop_comes_round_to_the_line_it_landed_on() {
    let program = "import threading
def held():
    return 1  # here
def more(mine, seen):
    if mine:
        other = threading.Thread(target=f, args=(False, []))
        other.start()
        other.join()
    return len(seen) < 3
def f(mine, seen):
    while more(mine, seen):  # line
        seen.append(1)
        if mine and len(seen) == 1: held()
f(True, [])
";
    let fixture = Fixture::new("landing_comes_round", program);
    let mut debuggee = launch(&fixture);
    held_at(&mut debuggee, &fixture.path(), here(program));
    let line = line_of(program, "# line");
    unwound(&mut debuggee, 1);
    debuggee
        .set_breakpoints(vec![
            SourceBreakpoint::at(1, fixture.path(), line).when("mine"),
        ])
        .expect("the breakpoint request was answered");
    let frame = frames(&mut debuggee)[0].id;
    debuggee
        .set_next_statement(frame, line)
        .expect("the frame was moved");
    for seen in ["2", "3"] {
        went_on(&mut debuggee);
        assert_eq!(evaluated(&mut debuggee, "len(seen)"), seen);
    }
    to_exit(&mut debuggee);
}

/// the first instruction of the line can be the last the frame runs. cpython 3.13
/// leaves the event of that one out when `LINE` comes off in the line's own event,
/// which is what giving the landing's tool back does — unless something else wants
/// the line, so the breakpoint is set where the exception is raised, which is no
/// line. and unless the frame is moved, so it is a module, which is put back at the
/// line itself
#[test]
fn a_line_whose_first_instruction_raises_is_over_when_it_has() {
    let program = "import pathlib
inner = pathlib.Path(__file__).parent / 'inner.py'
inner.write_text('h()')
code = compile(inner.read_text(), str(inner), 'exec')
def g():
    globals().pop('h')
    return 1  # here
for i in range(3):
    h = g
    try: exec(code)
    except NameError: pass
";
    let fixture = Fixture::new("landing_raises", program);
    let inner = fixture
        .path()
        .parent()
        .expect("a program is in a directory")
        .join("inner.py");
    let mut debuggee = launch(&fixture);
    held_at(&mut debuggee, &fixture.path(), here(program));
    let (_, reset) = unwound(&mut debuggee, 1);
    assert_eq!(
        (reset.frame.function.as_str(), reset.frame.line),
        ("<module>", 1)
    );
    debuggee
        .set_exception_breakpoints(true, false)
        .expect("the exception breakpoints were set");
    let stop = went_on(&mut debuggee);
    assert!(
        matches!(&stop.reason, StopReason::Raised { error, .. } if error.kind == "NameError"),
        "{:?}",
        stop.reason
    );
    debuggee
        .set_exception_breakpoints(false, false)
        .expect("the exception breakpoints were cleared");
    debuggee
        .set_breakpoints(vec![SourceBreakpoint::at(2, inner, 1)])
        .expect("the breakpoint request was answered");
    for i in 1..3 {
        went_on(&mut debuggee);
        assert_eq!(evaluated(&mut debuggee, "i"), i.to_string());
    }
    to_exit(&mut debuggee);
}

/// what `bpd_agent`'s `unwinds.rs` rests on to know that a line is
/// over: the instruction the line begins with is told of, armed as late as it is and
/// whether or not the tool was told of the line
#[test]
fn the_interpreter_tells_of_an_instruction_armed_as_its_line_is_announced() {
    let seen = bpd_test::eval(
        interpreter(),
        "import sys
M = sys.monitoring
E = M.events
told = []
def f():
    a = 1
    b = 2
def line(code, number):
    told.append('line')
    M.set_local_events(1, code, own | E.INSTRUCTION)
M.use_tool_id(4, 'landing')
M.use_tool_id(1, 'own')
M.register_callback(4, E.LINE, line)
M.register_callback(1, E.LINE, lambda code, number: told.append('own'))
M.register_callback(1, E.INSTRUCTION, lambda code, offset: told.append('instruction'))
for own in (0, E.LINE):
    told.clear()
    M.set_local_events(4, f.__code__, E.LINE)
    M.set_local_events(1, f.__code__, own)
    f()
    M.set_local_events(1, f.__code__, 0)
    print(*told[:3 if own else 2])
",
    );
    assert_eq!(
        seen.lines().collect::<Vec<_>>(),
        ["line instruction", "line own instruction"]
    );
}

/// a program told of its calls, where cpython takes `f(*args)` out to native code
/// and the field a call by it would be known by is not written
#[test]
fn a_frame_is_reached_in_a_program_that_is_told_of_its_calls() {
    for (name, told) in [
        ("profiled", "sys.setprofile(lambda *_: None)"),
        (
            "monitored",
            "sys.monitoring.use_tool_id(5, 'mine')
sys.monitoring.register_callback(5, sys.monitoring.events.CALL, lambda *_: None)
sys.monitoring.set_events(5, sys.monitoring.events.CALL)",
        ),
    ] {
        let program = format!(
            "{LOGGING}
def g(n):
    one = n  # here
    return one
def f(n):
    x = g(n)
    return x
{told}
log(f(5))
"
        );
        let fixture = Fixture::new(name, &program);
        let mut debuggee = launch(&fixture);
        held_at(&mut debuggee, &fixture.path(), here(&program));
        let (_, reset) = unwound(&mut debuggee, 1);
        assert_eq!(reset.frame.line, line_of(&program, "def f(n):"), "{name}");
        to_exit(&mut debuggee);
        assert_eq!(read(&fixture), ["5"], "{name}");
    }
}

/// a trace function can send a frame somewhere else as it is told of the line the
/// frame was to land on. nothing was raised, and what the frame was handed as it was
/// returned into has still to come off its stack
#[test]
fn a_frame_a_tracer_moves_as_it_lands_is_held_where_it_was_moved_to() {
    let program = format!(
        "{LOGGING}
seen = []
def tracer(frame, event, arg):
    if frame.f_code.co_name == 'f' and event == 'line' and frame.f_lineno == FIRST:
        seen.append(1)
        if len(seen) == 2: frame.f_lineno = FIRST + 1
    return tracer
def g(n):
    one = n  # here
    return one
def f(n):
    a = 1
    b = 2  # second
    x = [n, g(n)]
    for i in x: b += i
    return a, b, x
FIRST = f.__code__.co_firstlineno + 1
sys.settrace(tracer)
r = f(5)
sys.settrace(None)
log(r)
"
    );
    let fixture = Fixture::new("moved_as_it_lands", &program);
    let mut debuggee = launch(&fixture);
    held_at(&mut debuggee, &fixture.path(), here(&program));
    let (_, reset) = unwound(&mut debuggee, 1);
    assert_eq!(reset.frame.line, line_of(&program, "# second"));
    // cpython binds a frame's unbound names to `None` as it is moved
    assert_eq!(reset.emptied, Vec::<String>::new());
    to_exit(&mut debuggee);
    assert_eq!(read(&fixture), ["(None, 12, [5, 5])"]);
}

/// a tool of the program's that raises once, as `g` returns what the program did not
/// compute
const RAISES_ONCE: &str = "
mon = sys.monitoring
mon.use_tool_id(5, 'mine')
E = mon.events
def on_return(code, offset, value):
    if code.co_name == 'g' and value is None: raise LookupError('mine')
mon.register_callback(5, E.PY_RETURN, on_return)
mon.set_events(5, E.PY_RETURN)
def g():
    one = 1  # here
    return one
def f():
    return g()
def e():
    x = f()
    return x
def d():
    try:
        e()
    except LookupError as error:  # handler
        log('caught', error)
d()
log('done')
";

/// the stop is made as the exception leaves the frame, and a step from there goes
/// where the exception does, whatever else is armed
#[test]
fn a_step_from_a_frame_the_exception_is_leaving_lands_in_what_handles_it() {
    let program = format!("{LOGGING}{RAISES_ONCE}");
    for kind in [StepKind::Over, StepKind::In, StepKind::Out] {
        let fixture = Fixture::new(&format!("step_as_it_leaves_{kind:?}"), &program);
        let mut debuggee = launch(&fixture);
        held_at(&mut debuggee, &fixture.path(), here(&program));
        let id = frames(&mut debuggee)[2].id;
        debuggee
            .restart_frame(id, Again::InPlace)
            .expect("the restart was answered");
        let stop = landed(&mut debuggee);
        assert_eq!(abandoned(&stop), ("e", Some("mine"), false));
        let held = debuggee.held()[0].stop;
        debuggee.step(held, kind).expect("the step was taken up");
        landed(&mut debuggee);
        let stack = frames(&mut debuggee);
        assert_eq!(
            (stack[0].name(), stack[0].line),
            ("d", line_of(&program, "# handler")),
            "{kind:?}"
        );
        to_exit(&mut debuggee);
        assert_eq!(read(&fixture), ["caught mine", "done"], "{kind:?}");
    }
}

/// the thread has been held for it already, and the frame it goes on into did not
/// raise it
#[test]
fn an_exception_that_ended_an_unwind_is_not_reported_as_raised_where_it_goes_next() {
    let program = format!("{LOGGING}{RAISES_ONCE}");
    let fixture = Fixture::new("raised_filter_after", &program);
    let mut debuggee = launch(&fixture);
    held_at(&mut debuggee, &fixture.path(), here(&program));
    debuggee
        .set_exception_breakpoints(true, false)
        .expect("the exception breakpoints were set");
    let id = frames(&mut debuggee)[2].id;
    debuggee
        .restart_frame(id, Again::InPlace)
        .expect("the restart was answered");
    let stop = landed(&mut debuggee);
    assert_eq!(abandoned(&stop), ("e", Some("mine"), false));
    // what the logging of the program raises and catches inside `pathlib` is its own
    loop {
        match debuggee
            .run(&mut Unreported)
            .expect("the debuggee was resumed")
        {
            Running::Stopped { stop, .. } => assert!(
                matches!(&stop.reason, StopReason::Raised { error, .. } if error.message != "mine"),
                "{:?}",
                stop.reason
            ),
            Running::Exited { status, .. } => break assert!(status.success()),
            other => panic!("expected a stop or the end, got {other:?}"),
        }
    }
    assert_eq!(read(&fixture), ["caught mine", "done"]);
}

/// a frame that is run again had a life before, and an exception it dealt with then
/// has the frame in its traceback for good
#[test]
fn an_exception_a_frame_had_caught_before_is_not_what_the_tool_raised() {
    let program = format!(
        "{LOGGING}{}
def main():
    C()
    try: raise saved[0]
    except KeyError: log('handled')
main()
",
        SWALLOWED
            .replace(
                "    return g()",
                "    try: {}['theirs']
    except KeyError as error: saved.append(error)
    return g()"
            )
            .replace("armed, swallowed", "saved = []\narmed, swallowed")
            .replace("\nC()\n", "\n")
    );
    let fixture = Fixture::new("raised_before", &program);
    let mut debuggee = launch(&fixture);
    held_at(&mut debuggee, &fixture.path(), here(&program));
    let stop = lost(&mut debuggee);
    assert_eq!(abandoned(&stop), ("f", None, false));
    to_exit(&mut debuggee);
    assert_eq!(read(&fixture), ["handled"]);
}

/// a tool that raises from everything it is told of on a thread ends the thread
/// with bpd told of nothing. no stop can be made of that, and the id is the
/// program's to use again
#[test]
fn a_thread_that_ends_in_the_middle_of_an_unwind_gives_its_tool_id_back() {
    let program = format!(
        "{LOGGING}
import _thread, time
mon = sys.monitoring
mon.use_tool_id(5, 'mine')
E = mon.events
ending = []
def told(code, *rest):
    if _thread.get_ident() in ending: raise SystemExit
def returned(code, offset, value):
    if code.co_name == 'g' and value is None: ending.append(_thread.get_ident())
    told(code)
for event in (E.LINE, E.PY_UNWIND, E.EXCEPTION_HANDLED): mon.register_callback(5, event, told)
mon.register_callback(5, E.PY_RETURN, returned)
mon.set_events(5, E.LINE | E.PY_UNWIND | E.EXCEPTION_HANDLED | E.PY_RETURN)
def ids(): return [mon.get_tool(n) for n in range(1, 6)]
def g():
    one = 1  # here
    return one
def f():
    return g()
_thread.start_new_thread(f, ())
while not ending: time.sleep(0.01)
until = time.monotonic() + 30
while any(ids()[:4]) and time.monotonic() < until: time.sleep(0.01)
log(ids())
"
    );
    let fixture = Fixture::new("thread_ended", &program);
    let mut debuggee = launch(&fixture);
    held_at(&mut debuggee, &fixture.path(), here(&program));
    let id = frames(&mut debuggee)[1].id;
    debuggee
        .restart_frame(id, Again::InPlace)
        .expect("the restart was answered");
    match debuggee
        .wait(&mut Unreported)
        .expect("the debuggee was waited on")
    {
        Running::Exited { status, .. } => assert!(status.success(), "it exited with {status}"),
        other => panic!("expected no stop of a thread that has gone, got {other:?}"),
    }
    assert_eq!(read(&fixture), ["[None, None, None, None, 'mine']"]);
}

/// a frame on its way out can be told to go on somewhere else by a trace function, at
/// any line it is told of. so it is told of none
#[test]
fn a_trace_function_is_told_of_no_line_of_a_frame_that_is_on_its_way_out() {
    let program = format!(
        "{LOGGING}{}",
        MOVED_BACK.replace(
            "ARMED",
            "def tracer(frame, event, arg):
    if frame.f_code is middle.__code__ and event == 'line' and frame.f_lineno == LAST: sent(frame)
    return tracer
sys.settrace(tracer)",
        )
    );
    let fixture = Fixture::new("moved_back_by_a_tracer", &program);
    let mut debuggee = launch(&fixture);
    held_at(&mut debuggee, &fixture.path(), here(&program));
    let (_, reset) = unwound(&mut debuggee, 2);
    assert_eq!(reset.frame.function, "outer");
    assert_eq!(read(&fixture), ["outer", "side"]);
    to_exit(&mut debuggee);
}

/// a frame with its `return` on a line of its own, and a tool that sends it back up
/// its body the first time it is told of that line. held in `inner`, that is on its way
/// out
const MOVED_BACK: &str = "
told = []
def sent(frame):
    told.append(1)
    if len(told) == 1:
        log('sent back')
        frame.f_lineno = BACK
def inner():
    y = 5  # here
    return y
def side():
    log('side')  # side
def middle():
    side()  # back
    if told and OWN: {}['own']
    return (  # last
        inner())
def outer():
    log('outer')
    r = middle()
    return r
OWN = False
lines = open(__file__).read().split('\\n')
LAST = next(n + 1 for n, one in enumerate(lines) if one.endswith('# last'))
BACK = next(n + 1 for n, one in enumerate(lines) if one.endswith('# back'))
ARMED
try: outer()
except KeyError as error: log('caught', error)
sys.settrace(None)
log('done')
";

/// a `sys.monitoring` tool that does what [`MOVED_BACK`] says
fn moved_back_by_a_tool(own: &str) -> String {
    format!(
        "{LOGGING}{}",
        MOVED_BACK
            .replace("OWN = False", &format!("OWN = {own}"))
            .replace(
                "ARMED",
                "mon = sys.monitoring
mon.use_tool_id(5, 'mine')
def line(code, number):
    if number == LAST: sent(sys._getframe(1))
mon.register_callback(5, mon.events.LINE, line)
mon.set_local_events(5, middle.__code__, mon.events.LINE)",
            )
    )
}

/// a frame a tool has sent back into its body runs as the program, and is debugged as
/// it is
#[test]
fn a_frame_another_tool_sends_back_on_its_way_out_is_the_program_until_it_returns() {
    let program = moved_back_by_a_tool("False");
    let fixture = Fixture::new("moved_back_by_a_tool", &program);
    let mut debuggee = launch(&fixture);
    held_at(&mut debuggee, &fixture.path(), here(&program));
    let side = line_of(&program, "# side");
    debuggee
        .set_breakpoints(vec![SourceBreakpoint::at(1, fixture.path(), side)])
        .expect("the breakpoint request was answered");
    let id = frames(&mut debuggee)[2].id;
    debuggee
        .restart_frame(id, Again::InPlace)
        .expect("the restart was answered");
    let stop = landed(&mut debuggee);
    assert!(
        matches!(&stop.reason, StopReason::Breakpoint { .. }),
        "{:?}",
        stop.reason
    );
    let names: Vec<String> = frames(&mut debuggee)
        .iter()
        .map(|frame| frame.name().to_string())
        .collect();
    assert_eq!(names, ["side", "middle", "outer", "<module>"]);
    assert_eq!(refused(&mut debuggee, 1), Unresettable::AlreadyUnwinding);

    // a step goes where the program does, and the one out of the frame lands with it
    debuggee
        .step(stop.stop, StepKind::Out)
        .expect("the step was taken up");
    let stop = landed(&mut debuggee);
    assert!(
        matches!(&stop.reason, StopReason::Stepped { .. }),
        "{:?}",
        stop.reason
    );
    assert_eq!(frames(&mut debuggee)[0].name(), "middle");
    debuggee
        .set_breakpoints(Vec::new())
        .expect("the breakpoint set was cleared");
    let stop = went_on(&mut debuggee);
    match &stop.reason {
        StopReason::FrameReset(reset) => assert_eq!(reset.frame.function, "outer"),
        other => panic!("expected the frame to be run again in the end, got {other:?}"),
    }
    to_exit(&mut debuggee);
    assert_eq!(
        read(&fixture),
        [
            "outer",
            "side",
            "sent back",
            "side",
            "outer",
            "side",
            "done"
        ]
    );
}

/// what the program raises from there is the program's, and no tool raised it
#[test]
fn an_exception_of_a_frame_another_tool_sent_back_is_not_said_to_be_the_tools() {
    let program = moved_back_by_a_tool("True");
    let fixture = Fixture::new("moved_back_and_raised", &program);
    let mut debuggee = launch(&fixture);
    held_at(&mut debuggee, &fixture.path(), here(&program));
    // every raise is asked about from here, this one included
    debuggee
        .set_exception_breakpoints(true, false)
        .expect("the filters were set");
    let id = frames(&mut debuggee)[2].id;
    debuggee
        .restart_frame(id, Again::InPlace)
        .expect("the restart was answered");
    let mut stop = landed(&mut debuggee);
    // the library raises and catches its own as it writes the log
    while matches!(&stop.reason, StopReason::Raised { error, .. } if error.message != "'own'") {
        stop = went_on(&mut debuggee);
    }
    assert!(
        matches!(&stop.reason, StopReason::Raised { .. }),
        "{:?}",
        stop.reason
    );
    let stop = went_on(&mut debuggee);
    match &stop.reason {
        StopReason::RestartAbandoned {
            function,
            why: why @ Abandoned::AnotherToolMovedAFrame { error },
            ..
        } => {
            assert_eq!(function, "outer");
            assert_eq!(error.message, "'own'");
            assert!(why.to_string().contains("moved one of them"), "{why}");
        }
        other => panic!("expected the move to be said, got {other:?}"),
    }
    debuggee
        .set_exception_breakpoints(false, false)
        .expect("the filters were taken off");
    to_exit(&mut debuggee);
    assert_eq!(
        read(&fixture),
        ["outer", "side", "sent back", "side", "caught 'own'", "done"]
    );
}

/// it was sent to its return, and it gets there again by itself. the first was bpd's
/// doing and the second is the program's, so a breakpoint on that line is hit once
#[test]
fn a_moved_frame_that_reaches_its_own_return_is_the_programs() {
    let program = moved_back_by_a_tool("False");
    let fixture = Fixture::new("moved_back_to_its_return", &program);
    let mut debuggee = launch(&fixture);
    held_at(&mut debuggee, &fixture.path(), here(&program));
    let last = line_of(&program, "return (  # last");
    debuggee
        .set_breakpoints(vec![SourceBreakpoint::at(1, fixture.path(), last)])
        .expect("the breakpoint request was answered");
    let id = frames(&mut debuggee)[2].id;
    debuggee
        .restart_frame(id, Again::InPlace)
        .expect("the restart was answered");
    let stop = landed(&mut debuggee);
    assert!(
        matches!(&stop.reason, StopReason::Breakpoint { .. }),
        "{:?}",
        stop.reason
    );
    let stack = frames(&mut debuggee);
    assert_eq!((stack[0].name(), stack[0].line), ("middle", last));
    assert_eq!(read(&fixture), ["outer", "side", "sent back", "side"]);
    debuggee
        .set_breakpoints(Vec::new())
        .expect("the breakpoint set was cleared");
    let stop = went_on(&mut debuggee);
    assert!(
        matches!(&stop.reason, StopReason::FrameReset(reset) if reset.frame.function == "outer"),
        "{:?}",
        stop.reason
    );
    to_exit(&mut debuggee);
}

/// a stop can be where the session ends: here in a child, which bpd gives up as it is
/// forked. nothing is to be told of the line after that, and it is not waited for
#[test]
#[cfg(unix)]
fn a_child_forked_from_the_landing_goes_on_with_the_program() {
    let program = format!(
        "{LOGGING}
import os
first = globals().get('first') or os.getpid()
def g():
    return 1  # here
g()
side = 'parent' if os.getpid() == first else 'child'
if side == 'parent': os.waitpid(-1, 0)
log(side, 'done', [sys.monitoring.get_tool(n) for n in range(6)])
"
    );
    let fixture = Fixture::new("forked_at_the_landing", &program);
    let mut debuggee = launch(&fixture);
    held_at(&mut debuggee, &fixture.path(), here(&program));
    unwound(&mut debuggee, 1);
    evaluated(&mut debuggee, "__import__('os').fork()");
    ended(&mut debuggee);
    assert_eq!(
        read(&fixture),
        [
            "child done [None, None, None, None, None, None]",
            "parent done ['bpd', None, None, None, None, None]",
        ]
    );
}

/// a child of the unwinding thread that is not debugged finishes the unwind, or finds
/// that it is lost, with nobody to tell
#[test]
#[cfg(unix)]
fn a_child_nothing_debugs_whose_unwind_is_lost_goes_on_with_the_program() {
    let program = format!(
        "{LOGGING}
import os
mon = sys.monitoring
mon.use_tool_id(5, 'mine')
E = mon.events
side = 'parent'
angry = False
def told(code, *rest):
    if angry and code.co_name in ('f', 'g', '__del__'): raise LookupError('mine')
def returned(code, offset, value):
    global side, angry
    if code.co_name == 'g' and value is None:
        child = os.fork()
        if child: os.waitpid(child, 0)
        else: side, angry = 'child', True
    told(code)
for event in (E.LINE, E.PY_UNWIND, E.EXCEPTION_HANDLED): mon.register_callback(5, event, told)
mon.register_callback(5, E.PY_RETURN, returned)
mon.set_events(5, E.LINE | E.PY_UNWIND | E.EXCEPTION_HANDLED | E.PY_RETURN)
def g():
    one = 1  # here
    return one
def f():
    return g()
class Owner:
    def __del__(self): f()
lost = []
sys.unraisablehook = lambda what: lost.append(repr(what.exc_value))
Owner()
angry = False
log(side, lost, f(), [mon.get_tool(n) for n in range(1, 6)])
"
    );
    let fixture = Fixture::new("lost_in_a_child", &program);
    let mut debuggee = launch(&fixture);
    held_at(&mut debuggee, &fixture.path(), here(&program));
    let id = frames(&mut debuggee)[1].id;
    debuggee
        .restart_frame(id, Again::InPlace)
        .expect("the restart was answered");
    let mut children = Children::default();
    let stop = debuggee
        .wait(&mut children)
        .expect("the debuggee was waited on");
    assert!(
        matches!(&stop, Running::Stopped { stop, .. } if matches!(stop.reason, StopReason::FrameReset(_))),
        "{stop:?}"
    );
    to_exit(&mut debuggee);
    assert_eq!(
        read(&fixture),
        [
            "child [\"LookupError('mine')\"] 1 [None, None, None, None, 'mine']",
            "parent [] 1 [None, None, None, None, 'mine']",
        ]
    );
}

/// a tool that forks once, as `g` returns what the program did not compute
#[cfg(unix)]
const FORKS_ON_THE_WAY: &str = "
import os
mon = sys.monitoring
mon.use_tool_id(5, 'mine')
side = 'parent'
def returned(code, offset, value):
    global side
    if value is None and side == 'parent':
        child = os.fork()  # forks
        if child: os.waitpid(child, 0)
        else: side = 'child'
def g():
    one = 1  # here
    return one
def f():  # first
    a = 1
    b = 2
    return g()
mon.register_callback(5, mon.events.PY_RETURN, returned)
mon.set_local_events(5, g.__code__, mon.events.PY_RETURN)
f()
log(side, 'done')
";

/// a child that is debugged is held before it runs anything, wherever it was forked.
/// its frames are half way out, which the stop says, and it lands as its parent does
#[test]
#[cfg(unix)]
fn a_debugged_child_forked_on_the_way_is_held_where_it_forked_and_then_lands() {
    let program = format!("{LOGGING}{FORKS_ON_THE_WAY}");
    let fixture = Fixture::new("debugged_child_on_the_way", &program);
    let mut debuggee = launch(&fixture);
    held_at(&mut debuggee, &fixture.path(), here(&program));
    assert!(
        debuggee
            .debug_children(true)
            .expect("the debuggee took the setting")
    );
    let parent = debuggee.sessions()[0];
    let id = frames(&mut debuggee)[1].id;
    debuggee
        .restart_frame(id, Again::InPlace)
        .expect("the restart was answered");
    let mut seen = Children::default();
    let mut ask = |debuggee: &mut Debuggee, at, request| match debuggee
        .dispatch(bpd_core::Addressed::to(at, request), &mut seen)
        .unwrap_or_else(|error| panic!("{at} was not answered: {error}"))
    {
        Response::Ran(ran) => ran,
        other => panic!("a run was answered with {other:?}"),
    };
    let moment = Some(std::time::Duration::from_secs(2));
    let patient = Some(std::time::Duration::from_mins(1));
    for _ in 0..15 {
        if debuggee.sessions().len() > 1 {
            break;
        }
        ask(&mut debuggee, parent, Request::Wait { deadline: moment });
    }
    let child = *debuggee
        .sessions()
        .iter()
        .find(|session| **session != parent)
        .expect("the child joined");
    let first = line_of(&program, "# first");
    let Running::Stopped { stop, .. } =
        ask(&mut debuggee, child, Request::Wait { deadline: patient })
    else {
        panic!("the child is held")
    };
    match &stop.reason {
        StopReason::Forked {
            line, restarting, ..
        } => {
            assert_eq!(*line, line_of(&program, "# forks"));
            assert_eq!(restarting.as_deref(), Some("f"));
        }
        other => panic!("expected the child to say it was forked, got {other:?}"),
    }
    let Running::Stopped { stop, .. } =
        ask(&mut debuggee, child, Request::Run { deadline: patient })
    else {
        panic!("the child lands")
    };
    assert!(
        matches!(&stop.reason, StopReason::FrameReset(reset) if reset.frame.line == first),
        "{:?}",
        stop.reason
    );
    let mut held = stop.stop;
    for line in [first + 1, first + 2] {
        debuggee
            .dispatch(
                bpd_core::Addressed::to(
                    child,
                    Request::Step {
                        stop: held,
                        kind: StepKind::Over,
                        target: None,
                    },
                ),
                &mut Unreported,
            )
            .expect("the step was taken up");
        let Running::Stopped { stop, .. } =
            ask(&mut debuggee, child, Request::Wait { deadline: patient })
        else {
            panic!("the step lands")
        };
        assert!(
            matches!(&stop.reason, StopReason::Stepped { line: at, .. } if *at == line),
            "{:?}",
            stop.reason
        );
        held = stop.stop;
    }
    let over = ask(&mut debuggee, child, Request::Run { deadline: patient });
    assert!(matches!(&over, Running::Ended { .. }), "{over:?}");
    let landed = ask(&mut debuggee, parent, Request::Wait { deadline: patient });
    assert!(
        matches!(&landed, Running::Stopped { stop, .. } if matches!(stop.reason, StopReason::FrameReset(_))),
        "{landed:?}"
    );
    let over = ask(&mut debuggee, parent, Request::Run { deadline: patient });
    assert!(
        matches!(&over, Running::Exited { status, .. } if status.success()),
        "{over:?}"
    );
    assert_eq!(read(&fixture), ["child done", "parent done"]);
}

/// told of the line after the landing's tool was, another can raise from it. nothing of
/// the line has run then and nothing of that frame will, and the next time through is
/// not the time it landed
#[test]
fn a_line_another_tool_raised_from_at_the_landing_is_hit_the_next_time() {
    let program = format!(
        "{LOGGING}
mon = sys.monitoring
def h():
    return 1  # here
path = pathlib.Path(__file__).parent / 'unit.py'
path.write_text('value = h()\\n')
code = compile(path.read_text(), str(path), 'exec')
raising = []
def line(code, number):
    if raising:
        raising.clear()
        raise TimeoutError
mon.use_tool_id(1, 'mine')
mon.register_callback(1, mon.events.LINE, line)
mon.set_local_events(1, code, mon.events.LINE)
for i in range(3):
    try:
        exec(code, dict(h=h, i=i))
        log('ran', i)
    except TimeoutError:
        log('raised', i)
"
    );
    let fixture = Fixture::new("raised_from_the_landing", &program);
    let mut debuggee = launch(&fixture);
    held_at(&mut debuggee, &fixture.path(), here(&program));
    unwound(&mut debuggee, 1);
    evaluated(&mut debuggee, "h.__globals__['raising'].append(1) or 1");
    debuggee
        .set_breakpoints(vec![SourceBreakpoint::at(
            1,
            fixture.directory().join("unit.py"),
            1,
        )])
        .expect("the breakpoint request was answered");
    for i in 1..3 {
        went_on(&mut debuggee);
        assert_eq!(evaluated(&mut debuggee, "i"), i.to_string());
    }
    to_exit(&mut debuggee);
    assert_eq!(read(&fixture), ["raised 0", "ran 1", "ran 2"]);
}

/// a function of one line that a tracer moves as it lands is where it starts, and the
/// line is still ahead of it. so a breakpoint on it fires, and is not said not to
#[test]
fn a_frame_a_tracer_moves_to_where_it_starts_is_told_of_the_line() {
    let program = "import sys
def g():
    return 7  # here
def f(): return g()  # line
seen = []
def tracer(frame, event, arg):
    if frame.f_code is f.__code__ and event == 'line':
        seen.append(1)
        if len(seen) == 2: frame.f_lineno = frame.f_lineno
    return tracer
sys.settrace(tracer)
f()
sys.settrace(None)
";
    let fixture = Fixture::new("moved_to_where_it_starts", program);
    let mut debuggee = launch(&fixture);
    held_at(&mut debuggee, &fixture.path(), here(program));
    let line = line_of(program, "# line");
    debuggee
        .set_breakpoints(vec![SourceBreakpoint::at(1, fixture.path(), line)])
        .expect("the breakpoint request was answered");
    let (_, reset) = unwound(&mut debuggee, 1);
    assert_eq!(reset.unannounced, Vec::<u32>::new());
    let stop = went_on(&mut debuggee);
    assert!(
        matches!(&stop.reason, StopReason::Breakpoint { .. }),
        "{:?}",
        stop.reason
    );
    assert_eq!(frames(&mut debuggee)[0].name(), "f");
    to_exit(&mut debuggee);
}

/// the thread that ended would have waited where its finaliser does, with nobody
/// waiting for it. a fork does not wait for it either, and nor does the main thread
#[test]
#[cfg(unix)]
fn a_finaliser_of_a_thread_that_ended_on_the_way_keeps_nobody_waiting() {
    let program = format!(
        "{LOGGING}{ENDS_ITS_THREAD}
mutex = _thread.allocate_lock()
begun = []
class Held:
    def __del__(self):
        begun.append(1)
        with mutex: log('finalised')
def g():
    held = Held()
    one = 1  # here
    return one
def f():
    return g()
mutex.acquire()
_thread.start_new_thread(f, ())
while not begun: time.sleep(0.01)
child = os.fork()
if not child: os._exit(0)
os.waitpid(child, 0)
log('forked')
mutex.release()
until = time.monotonic() + 30
while any(ids()[:4]) and time.monotonic() < until: time.sleep(0.01)
while len(open(pathlib.Path(__file__).parent / 'ran.txt').readlines()) < 2 and time.monotonic() < until: time.sleep(0.01)
log(ids())
"
    );
    let fixture = Fixture::new("ended_with_a_finaliser", &program);
    let mut debuggee = launch(&fixture);
    held_at(&mut debuggee, &fixture.path(), here(&program));
    let id = frames(&mut debuggee)[1].id;
    debuggee
        .restart_frame(id, Again::InPlace)
        .expect("the restart was answered");
    ended_while_going(&mut debuggee);
    assert_eq!(
        read(&fixture),
        ["forked", "finalised", "[None, None, None, None, 'mine']"]
    );
}

/// a tool that ends any thread that is on its way out of `g` for a restart, having
/// had bpd told of nothing
#[cfg(unix)]
const ENDS_ITS_THREAD: &str = "
import _thread, os, time
mon = sys.monitoring
mon.use_tool_id(5, 'mine')
E = mon.events
ending = []
OF_ALL = FORKS = False
def told(code, *rest):
    if _thread.get_ident() in ending and (OF_ALL or code.co_name in 'fg'): raise SystemExit
def returned(code, offset, value):
    if code.co_name == 'g' and value is None:
        child = FORKS and os.fork()
        if child: os.waitpid(child, 0)
        else:
            if FORKS: _thread.start_new_thread(rest, ())
            ending.append(_thread.get_ident())
    told(code)
for event in (E.LINE, E.PY_UNWIND, E.EXCEPTION_HANDLED): mon.register_callback(5, event, told)
mon.register_callback(5, E.PY_RETURN, returned)
mon.set_events(5, E.LINE | E.PY_UNWIND | E.EXCEPTION_HANDLED | E.PY_RETURN)
def ids(): return [mon.get_tool(n) for n in range(1, 6)]
";

/// cpython takes `INSTRUCTION` from a tool that has it on a code object when a second
/// tool joins it there, and the landing's is one that joins
#[test]
fn the_instructions_another_tool_is_told_of_are_not_lost_to_a_second_tool() {
    let program = format!(
        "{LOGGING}
mon = sys.monitoring
mon.use_tool_id(3, 'mine')
seen = set()
mon.register_callback(3, mon.events.INSTRUCTION, lambda code, offset: seen.add(code.co_name))
def g():
    one = 1  # here
    return one
def f():
    return g()
for one in (f, g): mon.set_local_events(3, one.__code__, mon.events.INSTRUCTION)
f()
seen.clear()
f()
log(sorted(seen))
"
    );
    let fixture = Fixture::new("instructions_of_another", &program);
    let mut debuggee = launch(&fixture);
    held_at(&mut debuggee, &fixture.path(), here(&program));
    unwound(&mut debuggee, 1);
    to_exit(&mut debuggee);
    assert_eq!(read(&fixture), ["['f', 'g']"]);
}

/// bpd's own attribute breakpoints are what it is told of by `INSTRUCTION`, in the
/// frame that is run again and in the ones that were above it
#[test]
fn an_attribute_breakpoint_is_hit_in_the_frames_that_were_run_again() {
    let program = "class Box:
    x: int = 0  # declared
box = Box()
def g():
    one = 1  # here
    box.x = one  # first
    return one
def f():
    r = g()
    box.x = r  # second
    return r
f()
";
    let fixture = Fixture::new("attributes_run_again", program);
    let mut debuggee = launch(&fixture);
    let watched = SourceBreakpoint {
        access: Some(WatchAccess::Write),
        ..SourceBreakpoint::at(2, fixture.path(), line_of(program, "# declared"))
    };
    debuggee
        .set_breakpoints(vec![
            SourceBreakpoint::at(1, fixture.path(), here(program)),
            watched,
        ])
        .expect("the breakpoint request was answered");
    went_on(&mut debuggee);
    unwound(&mut debuggee, 1);
    // setting them again would have them all told of again
    let stop = went_on(&mut debuggee);
    assert!(
        matches!(&stop.reason, StopReason::Breakpoint { .. }),
        "{:?}",
        stop.reason
    );
    for marker in ["# first", "# second"] {
        let stop = went_on(&mut debuggee);
        assert!(
            matches!(&stop.reason, StopReason::AttributeAccess { line, .. } if *line == line_of(program, marker)),
            "{marker}: {:?}",
            stop.reason
        );
    }
    to_exit(&mut debuggee);
}

/// two threads on their way out through the same functions each have a tool of their
/// own armed there, and an event of one is told to both
#[test]
fn two_threads_can_be_on_their_way_out_of_the_same_functions() {
    let program = format!(
        "{LOGGING}import threading, time
def inner():
    y = 5  # here
    return y
def middle():
    return (  # last
        inner())
def outer():
    r = middle()
    return r
def returned(code, offset, value):
    if value is None and code.co_name in ('inner', 'middle'): time.sleep(0.3)
mon = sys.monitoring
mon.use_tool_id(5, 'mine')
mon.register_callback(5, mon.events.PY_RETURN, returned)
mon.set_events(5, mon.events.PY_RETURN)
threads = [threading.Thread(target=outer) for _ in 'ab']
for one in threads: one.start()
for one in threads: one.join()
"
    );
    let fixture = Fixture::new("two_on_their_way", &program);
    let mut debuggee = launch(&fixture);
    let at = |line| vec![SourceBreakpoint::at(1, fixture.path(), line)];
    debuggee
        .set_breakpoints(at(here(&program)))
        .expect("the breakpoint request was answered");
    let first = went_on(&mut debuggee);
    let second = landed(&mut debuggee);
    debuggee
        .set_breakpoints(at(line_of(&program, "# last")))
        .expect("the breakpoint request was answered");
    for stop in [first.stop, second.stop] {
        let again = debuggee
            .restart_frame(FrameId { stop, depth: 2 }, Again::InPlace)
            .expect("the restart was answered");
        assert!(matches!(again, Restarted::Unwinding(_)), "{again:?}");
    }
    for _ in 0..2 {
        let stop = landed(&mut debuggee);
        assert!(
            matches!(&stop.reason, StopReason::FrameReset(reset) if reset.frame.function == "outer"),
            "{:?}",
            stop.reason
        );
    }
    debuggee
        .set_breakpoints(Vec::new())
        .expect("the breakpoint set was cleared");
    to_exit(&mut debuggee);
}

/// a program whose tool does something of its own as `g` returns what it did not
/// compute, and what `f` was called with after it
#[cfg(unix)]
fn meddling(before: &str, does: &str) -> String {
    format!(
        "{LOGGING}
import _thread, atexit, os
mon = sys.monitoring
mon.use_tool_id(5, 'mine')
def returned(code, offset, value):
    global side
    if value is None and code.co_name == 'g' and side == 'parent':
        {does}
side = 'parent'
mon.register_callback(5, mon.events.PY_RETURN, returned)
mon.set_events(5, mon.events.PY_RETURN)
{before}
def g():
    one = 1  # here
    return one
def f(p):
    log(side, p)
    r = g()
    s = lambda: r
    log(side, p, s())
f('arg')
"
    )
}

/// a thread's dictionary has what lets go of an unwind if the thread ends in one. a
/// fork clears those of the threads the child does not have, on the thread that forked
#[test]
#[cfg(unix)]
fn a_child_forked_on_the_way_is_not_taken_for_another_thread_that_ended() {
    let program = meddling(
        "def quick():
    two = 2  # there
    return two
def slow():
    quick()
    done.release()
    never.acquire()
done, never = _thread.allocate_lock(), _thread.allocate_lock()
done.acquire(), never.acquire()
_thread.start_new_thread(slow, ())
done.acquire()",
        "child = os.fork()
        if child: os.waitpid(child, 0)
        else:
            side = 'child'
            log('kept', mon.get_tool(4) is not None)",
    );
    let fixture = Fixture::new("beside_a_landed_thread", &program);
    let mut debuggee = launch(&fixture);
    held_at(&mut debuggee, &fixture.path(), line_of(&program, "# there"));
    // `slow` lands, and its thread lives on
    unwound(&mut debuggee, 1);
    held_at(&mut debuggee, &fixture.path(), here(&program));
    let id = frames(&mut debuggee)[1].id;
    debuggee
        .restart_frame(id, Again::InPlace)
        .expect("the restart was answered");
    let stop = debuggee
        .wait(&mut Children::default())
        .expect("the debuggee was waited on");
    assert!(
        matches!(&stop, Running::Stopped { stop, .. } if matches!(stop.reason, StopReason::FrameReset(_))),
        "{stop:?}"
    );
    to_exit(&mut debuggee);
    let said = read(&fixture);
    let of = |side: &str| -> Vec<&String> {
        said.iter().filter(|line| line.starts_with(side)).collect()
    };
    assert_eq!(of("kept"), ["kept True"], "the id the child is to land on");
    assert_eq!(of("child"), ["child arg", "child arg 1"]);
    assert_eq!(of("parent"), ["parent arg", "parent arg", "parent arg 1"]);
}

/// a program can ask for its `atexit` functions while it is running, and what bpd does
/// before an exit is one of them
#[test]
#[cfg(unix)]
fn exit_functions_called_on_the_way_do_not_take_the_frame_from_it() {
    let program = meddling("", "atexit._run_exitfuncs()");
    let fixture = Fixture::new("exit_functions_on_the_way", &program);
    let mut debuggee = launch(&fixture);
    held_at(&mut debuggee, &fixture.path(), here(&program));
    let (_, reset) = unwound(&mut debuggee, 1);
    assert_eq!(reset.frame.function, "f");
    to_exit(&mut debuggee);
    assert_eq!(read(&fixture), ["parent arg", "parent arg", "parent arg 1"]);
}

/// something can write to the target's locals while the frames above it return, and it
/// is run again with none of its own bound all the same
#[test]
#[cfg(unix)]
fn a_local_given_to_the_frame_on_the_way_is_not_bound_when_it_lands() {
    let program = meddling(
        "",
        "sys._getframe(1).f_back.f_locals.update({'r': 'captured', 's': 'plain'})",
    );
    let fixture = Fixture::new("written_on_the_way", &program);
    let mut debuggee = launch(&fixture);
    held_at(&mut debuggee, &fixture.path(), here(&program));
    let (_, reset) = unwound(&mut debuggee, 1);
    assert_eq!(reset.emptied, ["s", "r"]);
    assert_eq!(evaluated(&mut debuggee, "len(locals())"), "1");
    to_exit(&mut debuggee);
    assert_eq!(read(&fixture), ["parent arg", "parent arg", "parent arg 1"]);
}

/// what the frames held is finalised as it would have been: before the program is
/// over, and before whatever joins the thread goes on. a file is, which writes what it
/// was given without running anything the tool could raise from
#[test]
#[cfg(unix)]
fn what_an_unwind_held_is_finalised_when_a_tool_ends_the_program() {
    for (name, begins, says) in [
        ("the_program", "f()\n", vec![]),
        (
            "a_thread",
            "_thread.start_joinable_thread(f).join()\nlog(OUT.read_text())\n",
            vec!["all of it"],
        ),
    ] {
        let program = format!(
            "{LOGGING}{ENDS_ITS_THREAD}
OF_ALL = True
OUT = pathlib.Path(__file__).parent / 'held.txt'
def g():
    held = OUT.open('w')
    held.write('all of it')
    one = 1  # here
    return one
def f():
    return g()
{begins}"
        );
        let fixture = Fixture::new(&format!("held_when_{name}_ended"), &program);
        let mut debuggee = launch(&fixture);
        held_at(&mut debuggee, &fixture.path(), here(&program));
        let id = frames(&mut debuggee)[1].id;
        debuggee
            .restart_frame(id, Again::InPlace)
            .expect("the restart was answered");
        let ran = debuggee
            .wait(&mut Unreported)
            .expect("the debuggee was waited on");
        assert!(matches!(ran, Running::Exited { .. }), "{name}: {ran:?}");
        let held = std::fs::read_to_string(fixture.path().with_file_name("held.txt"))
            .expect("the program made the file");
        assert_eq!(held, "all of it", "{name}");
        let logged: Vec<String> = if says.is_empty() {
            Vec::new()
        } else {
            read(&fixture)
        };
        assert_eq!(logged, says, "{name}");
    }
}

/// the only thread of a forked child is the one that forked, and it can end like any
/// other. bpd has no id of its own there, and asks nothing of it
#[test]
#[cfg(unix)]
fn a_thread_of_a_child_that_ends_on_the_way_gives_its_tool_id_back() {
    let program = format!(
        "{LOGGING}{ENDS_ITS_THREAD}
FORKS = True
sys.unraisablehook = lambda what: log('unraisable', repr(what.exc_value))
def rest():
    until = time.monotonic() + 30
    while any(ids()[:4]) and time.monotonic() < until: time.sleep(0.01)
    log('child', ids())
    os._exit(0)
def g():
    one = 1  # here
    return one
over = []
def f():
    over.append(g())
_thread.start_new_thread(f, ())
while not over: time.sleep(0.01)
log('parent', ids())
"
    );
    let fixture = Fixture::new("ended_in_a_child", &program);
    let mut debuggee = launch(&fixture);
    held_at(&mut debuggee, &fixture.path(), here(&program));
    let id = frames(&mut debuggee)[1].id;
    debuggee
        .restart_frame(id, Again::InPlace)
        .expect("the restart was answered");
    let mut children = Children::default();
    let stop = debuggee
        .wait(&mut children)
        .expect("the debuggee was waited on");
    assert!(
        matches!(&stop, Running::Stopped { stop, .. } if matches!(stop.reason, StopReason::FrameReset(_))),
        "{stop:?}"
    );
    to_exit(&mut debuggee);
    assert_eq!(
        read(&fixture),
        [
            "child [None, None, None, None, 'mine']",
            "parent [None, None, None, None, 'mine']"
        ]
    );
}

/// a jump is not told of the line it goes to, but a function written on one line is
/// sent to where it starts, and that line is still ahead of it. so the breakpoint on
/// it fires, whether or not the frame had just been reset, and is not said not to
#[test]
fn a_jump_to_the_line_a_function_starts_on_is_told_of_the_line() {
    let program = "def g(n):\n    return n  # here\ndef f(n): return g(n)  # one line\nf(1)\n";
    for reset in [false, true] {
        let fixture = Fixture::new(&format!("jump_to_the_start_{reset}"), program);
        let mut debuggee = launch(&fixture);
        let one_line = line_of(program, "# one line");
        debuggee
            .set_breakpoints(vec![
                SourceBreakpoint::at(1, fixture.path(), one_line),
                SourceBreakpoint::at(2, fixture.path(), here(program)),
            ])
            .expect("the breakpoint request was answered");
        while frames(&mut debuggee)[0].name() != "f" {
            went_on(&mut debuggee);
        }
        if reset {
            let id = frames(&mut debuggee)[0].id;
            debuggee
                .restart_frame(id, Again::InPlace)
                .expect("the restart was answered");
        }
        let id = frames(&mut debuggee)[0].id;
        let jumped = debuggee
            .set_next_statement(id, one_line)
            .expect("the frame was asked to move");
        assert!(
            matches!(&jumped.outcome, bpd_core::Jump::Moved { unannounced, .. } if unannounced.is_empty()),
            "{jumped:?}"
        );
        went_on(&mut debuggee);
        assert_eq!(
            frames(&mut debuggee)[0].name(),
            "f",
            "after a reset: {reset}"
        );
        went_on(&mut debuggee);
        assert_eq!(
            frames(&mut debuggee)[0].name(),
            "g",
            "after a reset: {reset}"
        );
        to_exit(&mut debuggee);
    }
}

/// a function on one line begins again on the line it is on, which cpython announces
/// only when it is made to
#[test]
fn a_breakpoint_on_a_function_of_one_line_is_hit_when_it_is_run_again() {
    let program = "def g(n):\n    return n  # here\ndef f(n): return g(n)  # one line\nf(1)\n";
    for depth in [0, 1] {
        let fixture = Fixture::new(&format!("one_line_again_{depth}"), program);
        let mut debuggee = launch(&fixture);
        let one_line = line_of(program, "# one line");
        debuggee
            .set_breakpoints(vec![
                SourceBreakpoint::at(1, fixture.path(), one_line),
                SourceBreakpoint::at(2, fixture.path(), here(program)),
            ])
            .expect("the breakpoint request was answered");
        // the line is the module's too, where the `def` runs
        while frames(&mut debuggee)[0].name() != ["f", "g"][depth] {
            went_on(&mut debuggee);
        }
        if depth == 0 {
            let id = frames(&mut debuggee)[0].id;
            let again = debuggee
                .restart_frame(id, Again::InPlace)
                .expect("the restart was answered");
            assert!(matches!(again, Restarted::Reset(_)), "{again:?}");
        } else {
            unwound(&mut debuggee, depth);
        }
        let hit = went_on(&mut debuggee);
        assert!(
            matches!(&hit.reason, StopReason::Breakpoint { line, .. } if *line == one_line),
            "at depth {depth}: {:?}",
            hit.reason
        );
        debuggee
            .set_breakpoints(Vec::new())
            .expect("the breakpoint set was cleared");
        to_exit(&mut debuggee);
    }
}

/// a function that is run again twice and never makes a line of bpd's afterwards
const LETS_GO: &str = "
class Held:
    def __init__(self, n): self.n = n
    def __del__(self): log('closed', self.n)
def g(n):
    return n  # here
asked = set()
def f(n):
    held = Held(n)
    if n not in asked:
        asked.add(n)
        g(n)
    if n == 99:
        log('never')
    return n
for n in range(4):
    f(n)
    log('returned', n)
";

/// bpd remembers a landing by nothing that would keep the frame, which would keep
/// what its locals hold from being let go of when the program does
#[test]
fn a_frame_that_was_run_again_lets_go_of_its_locals_as_it_returns() {
    let program = format!("{LOGGING}{LETS_GO}");
    let fixture = Fixture::new("unwind_lets_go", &program);
    let mut debuggee = launch(&fixture);
    let armed = vec![
        SourceBreakpoint::at(1, fixture.path(), here(&program)),
        SourceBreakpoint::at(2, fixture.path(), line_of(&program, "log('never')")),
    ];
    debuggee
        .set_breakpoints(armed)
        .expect("the breakpoint request was answered");
    for _ in 0..4 {
        went_on(&mut debuggee);
        unwound(&mut debuggee, 1);
    }
    to_exit(&mut debuggee);
    let expected: Vec<String> = (0..4)
        .flat_map(|n| {
            [
                format!("closed {n}"),
                format!("closed {n}"),
                format!("returned {n}"),
            ]
        })
        .collect();
    assert_eq!(read(&fixture), expected);
}

/// what bpd remembers of a landing it was not told of does not swallow a line
/// that comes later
#[test]
fn a_line_jumped_to_from_the_landing_is_announced_the_next_time_round() {
    let program = format!(
        "{LOGGING}
def g(x):
    log('g', x[0])
    x[0] = 0
    return x  # here
def f(x):
    y = 1
    while x[0] < 4:
        x[0] += 1  # round
        g(x)
    return y
f([0])
"
    );
    let fixture = Fixture::new("unwind_then_jump", &program);
    let mut debuggee = launch(&fixture);
    let round = line_of(&program, "# round");
    debuggee
        .set_breakpoints(vec![
            SourceBreakpoint::at(1, fixture.path(), here(&program)),
            SourceBreakpoint::at(2, fixture.path(), round),
        ])
        .expect("the breakpoint request was answered");
    for _ in 0..2 {
        while frames(&mut debuggee)[0].name() != "g" {
            went_on(&mut debuggee);
        }
        unwound(&mut debuggee, 1);
    }
    let frame = frames(&mut debuggee)[0].id;
    debuggee
        .set_next_statement(frame, round)
        .expect("the frame was moved");
    // the pass it was put at is not announced, and says so. `g` is where the next
    // stop is, and `f`'s line is announced again the time after
    let mut stops = Vec::new();
    for _ in 0..4 {
        went_on(&mut debuggee);
        stops.push(frames(&mut debuggee)[0].line);
    }
    assert_eq!(stops, [here(&program), round, here(&program), round]);
}

/// a profiler that forks as it is told of a return forks the unwind with it, and
/// it lands on both sides
#[test]
#[cfg(unix)]
fn a_child_forked_by_the_thread_that_is_unwinding_lands_as_well() {
    let program = format!(
        "{LOGGING}
import os
mon = sys.monitoring
mon.use_tool_id(3, 'mine')
side = 'parent'
def returned(code, offset, value):
    global side
    if code.co_name == 'g' and value is None:
        child = os.fork()
        if child: os.waitpid(child, 0)
        else: side = 'child'
def g():
    one = 1  # here
    return one
def f():
    log(side, 'f')
    return g()
mon.register_callback(3, mon.events.PY_RETURN, returned)
mon.set_events(3, mon.events.PY_RETURN)
f()
log(side, 'done', [mon.get_tool(n) for n in range(1, 6)])
"
    );
    let fixture = Fixture::new("unwind_forks_itself", &program);
    let mut debuggee = launch(&fixture);
    held_at(&mut debuggee, &fixture.path(), here(&program));
    let stack = frames(&mut debuggee);
    debuggee
        .restart_frame(stack[1].id, Again::InPlace)
        .expect("the restart was answered");
    let mut children = Children::default();
    let landed = debuggee
        .wait(&mut children)
        .expect("the debuggee was waited on");
    assert!(
        matches!(
            &landed,
            Running::Stopped { stop, .. } if matches!(stop.reason, StopReason::FrameReset(_))
        ),
        "{landed:?}"
    );
    to_exit(&mut debuggee);
    assert_eq!(
        read(&fixture),
        [
            "parent f",
            "child f",
            "child done [None, None, 'mine', None, None]",
            "parent f",
            "parent done [None, None, 'mine', None, None]",
        ]
    );
}

/// what is raised while the frames are half way is said, and does not hold them
#[test]
fn a_catchpoint_reached_while_a_frame_is_being_restarted_is_said_to_have_been_missed() {
    // from another tool on the way
    let on_the_way = format!(
        "{LOGGING}{}",
        PROFILED.replace(
            "log('returned', code.co_name, value)",
            "value or sys.audit('mine.happened')"
        )
    );
    // and from a finaliser, of a frame above and of the one frame of a reset that
    // has nothing above it
    let finalised = format!(
        "{LOGGING}
class Held:
    def __del__(self): sys.audit('mine.happened')
def g():
    held = Held()
    return 1  # here
def f():
    return g()
f()
"
    );
    for (name, program, depth, times) in [
        ("missed_on_the_way", &on_the_way, 2, 2),
        ("missed_in_a_finaliser", &finalised, 1, 1),
        ("missed_in_one_frame", &finalised, 0, 1),
    ] {
        let fixture = Fixture::new(name, program);
        let mut debuggee = launch(&fixture);
        held_at(&mut debuggee, &fixture.path(), here(program));
        debuggee
            .set_catchpoints(vec![
                Catchpoint::on(7, "mine.happened").custom(),
                // one bpd's own work raises, which is not the program's to be told of
                Catchpoint::on(8, "sys._getframe"),
            ])
            .expect("the catchpoints were answered");
        let target = frames(&mut debuggee)[depth].id;
        let mut said = Said::default();
        debuggee
            .restart_frame(target, Again::InPlace)
            .expect("the restart was answered");
        if depth > 0 {
            let landed = debuggee
                .wait(&mut said)
                .expect("the debuggee was waited on");
            assert!(
                matches!(
                    &landed,
                    Running::Stopped { stop, .. }
                        if matches!(stop.reason, StopReason::FrameReset(_))
                ),
                "{name}: {landed:?}"
            );
        }
        debuggee
            .set_catchpoints(Vec::new())
            .expect("the catchpoints were cleared");
        let ended = debuggee.run(&mut said).expect("the debuggee was resumed");
        assert!(matches!(ended, Running::Exited { .. }), "{name}: {ended:?}");
        assert_eq!(said.missed.len(), times, "{name}: {:?}", said.missed);
        for missed in &said.missed {
            assert!(
                matches!(
                    missed,
                    Missed::WhileRestarting { catchpoints, event, finalising, .. }
                        if catchpoints == &[7]
                            && event == "mine.happened"
                            && *finalising == (name != "missed_on_the_way")
                ),
                "{name}: {missed:?}"
            );
        }
    }
}

/// a module is put back at its first line and not before it, so a breakpoint there
/// is one this pass goes by without
#[test]
fn a_breakpoint_on_the_line_a_module_is_put_back_at_is_said_not_to_fire() {
    let program = "x = 1
def f():
    return 2  # here
y = f()
z = 3  # after
";
    for (name, held, depth) in [
        ("module_unwound_onto_a_breakpoint", "# here", 1),
        ("module_reset_onto_a_breakpoint", "# after", 0),
    ] {
        let fixture = Fixture::new(name, program);
        let mut debuggee = launch(&fixture);
        let held = line_of(program, held);
        held_at(&mut debuggee, &fixture.path(), held);
        debuggee
            .set_breakpoints(vec![
                SourceBreakpoint::at(4, fixture.path(), 1),
                SourceBreakpoint::at(5, fixture.path(), held),
            ])
            .expect("the breakpoint request was answered");
        let reset = if depth == 0 {
            let id = frames(&mut debuggee)[0].id;
            match debuggee
                .restart_frame(id, Again::InPlace)
                .expect("the restart was answered")
            {
                Restarted::Reset(reset) => reset,
                other => panic!("{name}: expected a reset, got {other:?}"),
            }
        } else {
            unwound(&mut debuggee, depth).1
        };
        assert_eq!(reset.unannounced, [4], "{name}");
        assert!(
            reset
                .changed()
                .iter()
                .any(|said| said.contains("will not fire")),
            "{name}: {:?}",
            reset.changed()
        );
        let hit = went_on(&mut debuggee);
        assert!(
            matches!(&hit.reason, StopReason::Breakpoint { line, .. } if *line == held),
            "{name}: {:?}",
            hit.reason
        );
    }
}

/// a clause of an `except*` that matched has caught what it matched, and what is
/// left of the group is still in flight
#[test]
fn only_what_no_clause_has_caught_is_said_to_be_thrown_away() {
    let program = format!("{LOGGING}{}", IN_AN_EXCEPT_STAR.program);
    for (depth, thrown) in [(1, &["both (1 sub-exception)"][..]), (2, &[])] {
        let fixture = Fixture::new(&format!("unwind_thrown_{depth}"), &program);
        let mut debuggee = launch(&fixture);
        held_at(&mut debuggee, &fixture.path(), here(&program));
        let (_, reset) = unwound(&mut debuggee, depth);
        let said: Vec<&str> = reset
            .discarding
            .iter()
            .map(|error| error.message.as_str())
            .collect();
        assert_eq!(said, thrown, "at depth {depth}");
        to_exit(&mut debuggee);
    }
}

/// and what a clause raised is kept until the last of them has run, and raised then
#[test]
fn what_an_earlier_clause_raised_is_said_to_be_thrown_away() {
    let program = "def g():
    return 1  # here
def f():
    try:
        raise ExceptionGroup('both', [ValueError(1), TypeError(2)])
    except* ValueError:
        raise LookupError('raised in a clause')
    except* TypeError:
        g()
try: f()
except* LookupError: pass
";
    let fixture = Fixture::new("unwind_collected", program);
    let mut debuggee = launch(&fixture);
    held_at(&mut debuggee, &fixture.path(), here(program));
    let (_, reset) = unwound(&mut debuggee, 1);
    let said: Vec<&str> = reset
        .discarding
        .iter()
        .map(|error| error.message.as_str())
        .collect();
    assert_eq!(said, ["raised in a clause"]);
    to_exit(&mut debuggee);
}

/// a comprehension, a generator expression's caller and an `await` have handlers
/// that no `with` and no `try` asked for
#[test]
fn a_frame_is_inside_a_block_only_when_the_program_wrote_one() {
    let program = format!(
        "{LOGGING}
import contextlib
def g(n):
    return n  # here
def plain(n):
    return [g(a) for a in [n]]
def nested(n):
    return {{a: [plain(b) for b in [a]] for a in [n]}}
def within(n):
    with contextlib.nullcontext():
        return [nested(a) for a in [n]]
within(1)
"
    );
    let fixture = Fixture::new("unwind_blocks", &program);
    let mut debuggee = launch(&fixture);
    held_at(&mut debuggee, &fixture.path(), here(&program));
    let (unwinding, reset) = unwound(&mut debuggee, 3);
    let inside: Vec<bool> = unwinding
        .above
        .iter()
        .map(|one| one.inside_a_block)
        .collect();
    assert_eq!(inside, [false, false, false]);
    assert!(
        reset.inside_a_block,
        "the `with` is around the comprehension"
    );
    to_exit(&mut debuggee);
}

#[test]
fn an_unwind_with_no_tool_id_to_land_on_is_refused_and_the_stack_says_so() {
    let program = format!(
        "{LOGGING}
for n in range(1, 6): sys.monitoring.use_tool_id(n, 'mine')
def g():
    log('g')
    return 1  # here
def f():
    log('f')
    return g()
log('done', f())
"
    );
    let fixture = Fixture::new("unwind_no_tool_id", &program);
    let mut debuggee = launch(&fixture);
    held_at(&mut debuggee, &fixture.path(), here(&program));
    let stack = frames(&mut debuggee);
    assert_eq!([offered(&stack[0]), offered(&stack[1])], [true, false]);
    assert_eq!(
        refused(&mut debuggee, 1),
        Unresettable::NoToolIdLeft,
        "refused for the tool ids"
    );
    to_exit(&mut debuggee);
    assert_eq!(read(&fixture), ["f", "g", "done 1"]);
}

/// frames above that cannot be got out of the way by returning
#[test]
fn a_frame_with_no_way_to_return_is_named() {
    let program = format!(
        "{LOGGING}
def g():
    log('g')
    x = 1  # here
    raise ValueError
def f():
    log('f')
    try: g()
    except ValueError: log('caught')
f()
"
    );
    let fixture = Fixture::new("unwind_never_returns", &program);
    let mut debuggee = launch(&fixture);
    held_at(&mut debuggee, &fixture.path(), here(&program));
    assert_eq!(
        refused(&mut debuggee, 1),
        Unresettable::AFrameAboveNeverReturns {
            function: "g".to_string()
        }
    );
    to_exit(&mut debuggee);
    assert_eq!(read(&fixture), ["f", "g", "caught"]);
}

/// a closure from the first pass has the cell it was made with, and the second pass
/// writes one of its own
#[test]
fn a_closure_that_got_out_keeps_the_cell_it_was_made_with() {
    let program = format!(
        "{LOGGING}
out = []
def g():
    return 1  # here
def f(n):
    try: seen
    except NameError: log('unbound')
    seen = len(out)
    out.append(lambda: (seen, n))
    before = seen
    seen = before + 10
    g()
    log('f', seen, n)
f(5)
log('done', [one() for one in out], out[0].__closure__[0] is out[1].__closure__[0])
"
    );
    // from under the frame it called, and where it stands
    for (name, held, depth) in [
        ("escaped_from_under", "# here", 1),
        ("escaped_where_it_stands", "log('f', seen, n)", 0),
    ] {
        let fixture = Fixture::new(name, &program);
        let mut debuggee = launch(&fixture);
        held_at(&mut debuggee, &fixture.path(), line_of(&program, held));
        if depth == 0 {
            let id = frames(&mut debuggee)[0].id;
            let again = debuggee
                .restart_frame(id, Again::InPlace)
                .expect("the restart was answered");
            assert!(matches!(again, Restarted::Reset(_)), "{name}: {again:?}");
        } else {
            unwound(&mut debuggee, depth);
        }
        to_exit(&mut debuggee);
        assert_eq!(
            read(&fixture),
            [
                "unbound",
                "unbound",
                "f 11 5",
                "done [(10, 5), (11, 5)] False"
            ],
            "{name}"
        );
    }
}

/// what the call passed is in the cell and nowhere else, whoever writes it
#[test]
fn a_captured_parameter_that_anything_inside_writes_cannot_be_given_back() {
    for (name, body) in [
        ("written_by_itself", "    n = n + 1\n    k = lambda: n\n"),
        (
            "written_two_functions_in",
            "    def one():\n        def two():\n            nonlocal n\n            \
             n = 7\n        two()\n    one()\n",
        ),
        ("deleted", "    k = lambda: n\n    del n\n"),
        // only when `n` is one, and the frame is refused whichever it is
        (
            "written_past_a_comprehension",
            "    def one():\n        nonlocal n\n        if n > 1: \
             [(lambda: n)() for n in (1, 2)]\n        n = 3\n    one()\n",
        ),
        (
            "written_by_a_comprehension",
            "    ks = [lambda: n for n in (1, 2)]\n",
        ),
        // whose end cpython puts after everything else in the function
        (
            "written_past_an_async_comprehension",
            "    async def some(): yield 1\n    async def one():\n        nonlocal n\n        \
             if n > 1: [(lambda: n)() async for n in some()]\n        n = 3\n    \
             try: one().send(None)\n    except StopIteration: pass\n",
        ),
    ] {
        let program = format!("def f(n):\n{body}    x = 1  # here\nf(1)\n");
        let fixture = Fixture::new(&format!("captured_{name}"), &program);
        let mut debuggee = launch(&fixture);
        held_at(&mut debuggee, &fixture.path(), here(&program));
        assert_eq!(
            refused(&mut debuggee, 0),
            Unresettable::RebindsAParameter {
                name: "n".to_string()
            },
            "{name}"
        );
        to_exit(&mut debuggee);
    }
}

/// a comprehension the compiler wrote into a function has the slot of a name it
/// shares with it for as long as it runs, and what was there is on the stack
#[test]
fn a_frame_is_run_again_while_a_comprehension_has_the_place_of_what_it_captured() {
    let called = "def h(x): return x\n";
    let function = |inside: &str| {
        format!(
            "{LOGGING}passes = []\n{called}def f():\n    passes.append(1)\n    x = 'mine'\n    \
             g = lambda: x\n    ys = [\n        {inside}\n        for x in ('ab', 'cd')\n        \
             if h(x)  # here\n    ]\n    log(len(passes), x, g(), ys)\nf()\n"
        )
    };
    for (name, program, says) in [
        (
            "its_variable_is_captured",
            function("(lambda: x)()"),
            "2 mine mine ['ab', 'cd']",
        ),
        (
            "its_variable_is_not",
            function("x"),
            "2 mine mine ['ab', 'cd']",
        ),
    ] {
        let fixture = Fixture::new(&format!("comprehension_{name}"), &program);
        let mut debuggee = launch(&fixture);
        held_at(&mut debuggee, &fixture.path(), here(&program));
        let id = frames(&mut debuggee)[0].id;
        let again = debuggee
            .restart_frame(id, Again::InPlace)
            .expect("the restart was answered");
        assert!(matches!(again, Restarted::Reset(_)), "{name}: {again:?}");
        to_exit(&mut debuggee);
        assert_eq!(read(&fixture), [says], "{name}");
    }
}

/// a cell can be written from outside the code that has it, where nothing bpd reads
/// would show it. so what a parameter holds is said to be that, and not to be what
/// the call passed
#[test]
fn a_parameter_written_through_its_cell_is_kept_as_it_is_and_said_to_be_that() {
    let program = format!(
        "{LOGGING}def f(p):
    log(p)
    k = lambda: p
    k.__closure__[0].cell_contents = 'changed'
    x = 1  # here
f('arg')
"
    );
    let fixture = Fixture::new("written_through_its_cell", &program);
    let mut debuggee = launch(&fixture);
    held_at(&mut debuggee, &fixture.path(), here(&program));
    let id = frames(&mut debuggee)[0].id;
    let Restarted::Reset(reset) = debuggee
        .restart_frame(id, Again::InPlace)
        .expect("the restart was answered")
    else {
        panic!("it was reset where it stands")
    };
    assert_eq!(reset.kept, ["p"]);
    let said = reset.changed().join(". ");
    assert!(said.contains("`cell_contents`"), "{said}");
    to_exit(&mut debuggee);
    assert_eq!(read(&fixture), ["arg", "changed"]);
}

/// a parameter is bound in every call, and a cell with nothing in it is one that has
/// lost what the call passed
#[test]
fn a_captured_parameter_emptied_through_its_cell_cannot_be_given_back() {
    let program = "def f(p):
    k = lambda: p
    del k.__closure__[0].cell_contents
    x = 1  # here
f('arg')
";
    let fixture = Fixture::new("emptied_through_its_cell", program);
    let mut debuggee = launch(&fixture);
    held_at(&mut debuggee, &fixture.path(), here(program));
    assert!(!offered(&frames(&mut debuggee)[0]));
    assert_eq!(
        refused(&mut debuggee, 0),
        Unresettable::LostAParameter {
            name: "p".to_string()
        }
    );
    to_exit(&mut debuggee);
}

/// the enclosing function's variable is still the frame's parameter, and the
/// comprehension in the function inside writes one of its own
#[test]
fn a_comprehension_of_a_function_inside_does_not_write_the_parameter_it_is_named_for() {
    let program = format!(
        "{LOGGING}def f(p):
    def g(): return p, [(lambda: p)() for p in (1, 2)]
    def nested(): return p, [[(lambda: p)() for p in 'ab'] for p in 'c']
    def inner(): return p, [((lambda: p)(), [p for p in 'ab']) for p in 'c']
    def deep():
        try: len((p, p, p, p, [(lambda: p)() for p in 'ab']))
        except ValueError: pass
        return p, [[(lambda: p)() for p in 'ab'] for p in 'c']
    log(p, g())
    x = 1  # here
f('arg')
"
    );
    let fixture = Fixture::new("named_for_the_parameter", &program);
    let mut debuggee = launch(&fixture);
    held_at(&mut debuggee, &fixture.path(), here(&program));
    let id = frames(&mut debuggee)[0].id;
    let again = debuggee
        .restart_frame(id, Again::InPlace)
        .expect("the restart was answered");
    assert!(matches!(again, Restarted::Reset(_)), "{again:?}");
    to_exit(&mut debuggee);
    assert_eq!(
        read(&fixture),
        ["arg ('arg', [1, 2])", "arg ('arg', [1, 2])"]
    );
}

/// a comprehension's variable that nothing captures has a slot of its own, and the
/// enclosing function's of the same name is where it was
#[test]
fn a_free_variable_a_comprehension_is_named_for_is_not_said_to_be_unbound() {
    let program = "def f():
    x = 'enclosing'
    def g():
        r = [x for x in (1, 2)]
        y = 1  # here
        return x
    return g()
f()
";
    let fixture = Fixture::new("named_for_a_free_variable", program);
    let mut debuggee = launch(&fixture);
    held_at(&mut debuggee, &fixture.path(), here(program));
    let id = frames(&mut debuggee)[0].id;
    let Restarted::Reset(reset) = debuggee
        .restart_frame(id, Again::InPlace)
        .expect("the restart was answered")
    else {
        panic!("it was reset where it stands")
    };
    assert_eq!(reset.emptied, ["r", "y"]);
    assert_eq!(evaluated(&mut debuggee, "len(x)"), "9");
    to_exit(&mut debuggee);
}

/// cpython leaves the comprehension's cell where the enclosing function's was, so a
/// frame run again would print the wrong one from its first line
#[test]
fn a_frame_a_comprehension_takes_a_free_variable_from_is_refused() {
    let program = "def outer():
    x = 'outer'
    def f():
        print(x)
        ys = [(lambda: x)() for x in ('ab', 'cd')]
        y = 1  # here
    return f
outer()()
";
    let fixture = Fixture::new("loses_a_free_variable", program);
    let mut debuggee = launch(&fixture);
    held_at(&mut debuggee, &fixture.path(), here(program));
    assert_eq!(
        refused(&mut debuggee, 0),
        Unresettable::LosesAFreeVariable {
            name: "x".to_string()
        }
    );
    to_exit(&mut debuggee);
}

/// code no compiler made: two ways to one instruction, with a value on the stack
/// by one of them
const REWRITTEN: &str = "
import dis
def g():
    return 1  # here
def f(n):
    if n:
        g()
    return n
ops = []
code = f.__code__
raw = bytearray(code.co_code)
for one in dis.get_instructions(code):
    if one.opname == 'POP_TOP' and ops[-1:] != ['x']:
        raw[one.offset] = dis.opmap['NOP']
        ops.append('x')
f.__code__ = code.replace(co_code=bytes(raw), co_stacksize=code.co_stacksize + 4)
log('done', f(1))
";

#[test]
fn code_whose_stack_cannot_be_worked_out_is_refused_rather_than_written_to() {
    let program = format!("{LOGGING}{REWRITTEN}");
    let fixture = Fixture::new("unwind_rewritten", &program);
    let mut debuggee = launch(&fixture);
    held_at(&mut debuggee, &fixture.path(), here(&program));
    let stack = frames(&mut debuggee);
    assert_eq!(stack[1].name(), "f");
    assert!(!offered(&stack[1]));
    let why = refused(&mut debuggee, 1);
    assert!(
        matches!(&why, Unresettable::CodeDoesNotAddUp { function, .. } if function == "f"),
        "{why:?}"
    );
    to_exit(&mut debuggee);
    assert_eq!(read(&fixture), ["done 1"]);
}

/// a tool that holds the unwind up on its way, which is how another thread gets
/// to do something while one is in flight
#[cfg(unix)]
const HELD_UP: &str = "
import os, threading, time
mon = sys.monitoring
mon.use_tool_id(3, 'mine')
going, over = threading.Event(), threading.Event()
def returned(code, offset, value):
    if code.co_name == 'g' and value is None:
        going.set()
        over.wait()
def other():
    going.wait()
    child = os.fork()
    if not child:
        log('child', [mon.get_tool(n) for n in range(6)])
        os._exit(0)
    os.waitpid(child, 0)
    over.set()
def g():
    log('g')
    one = 1  # here
    return one
def f():
    log('f')
    return g()
mon.register_callback(3, mon.events.PY_RETURN, returned)
mon.set_events(3, mon.events.PY_RETURN)
thread = threading.Thread(target=other)
thread.start()
f()
going.set()
thread.join()
log('done')
";

#[test]
#[cfg(unix)]
fn a_child_forked_while_an_unwind_is_in_flight_has_every_tool_id_back() {
    let program = format!("{LOGGING}{HELD_UP}");
    let fixture = Fixture::new("unwind_forked", &program);
    let mut debuggee = launch(&fixture);
    held_at(&mut debuggee, &fixture.path(), here(&program));
    let stack = frames(&mut debuggee);
    debuggee
        .restart_frame(stack[1].id, Again::InPlace)
        .expect("the restart was answered");
    let mut children = Children::default();
    let landed = debuggee
        .wait(&mut children)
        .expect("the debuggee was waited on");
    assert!(
        matches!(
            &landed,
            Running::Stopped { stop, .. } if matches!(stop.reason, StopReason::FrameReset(_))
        ),
        "{landed:?}"
    );
    assert_eq!(children.started.len(), 1, "{:?}", children.started);
    to_exit(&mut debuggee);
    assert_eq!(
        read(&fixture),
        [
            "f",
            "g",
            "child [None, None, None, 'mine', None, None]",
            "f",
            "g",
            "done"
        ]
    );
}

/// a signal that arrives while the thread is held is handled once it is let go
#[test]
#[cfg(unix)]
fn a_signal_waiting_at_the_landing_is_handled_and_the_frame_still_runs_again() {
    let program = format!(
        "{LOGGING}
import os, signal
signal.signal(signal.SIGUSR1, lambda *unused: log('signal'))
def g():
    log('g')
    return 1  # here
def f():
    log('f')
    return g()
log('done', f())
"
    );
    let fixture = Fixture::new("unwind_signalled", &program);
    let mut debuggee = launch(&fixture);
    held_at(&mut debuggee, &fixture.path(), here(&program));
    let stack = frames(&mut debuggee);
    let pid = debuggee
        .evaluate(stack[0].id, "os.getpid()", Detail::default())
        .expect("the evaluation was answered");
    let pid: String = format!("{pid:?}")
        .split("text: \"")
        .nth(1)
        .expect("a number is written")
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    let sent = std::process::Command::new("kill")
        .args(["-USR1", &pid])
        .status()
        .expect("the signal was sent");
    assert!(sent.success());
    unwound(&mut debuggee, 1);
    to_exit(&mut debuggee);
    let ran = read(&fixture);
    assert_eq!(ran.iter().filter(|said| *said == "signal").count(), 1);
    let rest: Vec<&String> = ran.iter().filter(|said| *said != "signal").collect();
    assert_eq!(rest, ["f", "g", "f", "g", "done 1"]);
}

/// the frames above were made by a program that keeps every task it starts
#[test]
fn a_task_factory_is_unwound_through_and_the_loop_goes_on() {
    let program = format!(
        "{LOGGING}
import asyncio
def factory(loop, coro, **more):
    log('factory', coro.__name__)
    made = asyncio.Task(coro, loop=loop, **more)  # here
    return made
async def work():
    log('work')
    return 1
def spawn():
    log('spawn')
    return asyncio.get_running_loop().create_task(work())
async def main():
    asyncio.get_running_loop().set_task_factory(factory)
    log('done', await spawn())
asyncio.run(main())
"
    );
    let fixture = Fixture::new("unwind_task_factory", &program);
    let mut debuggee = launch(&fixture);
    held_at(&mut debuggee, &fixture.path(), here(&program));
    let depth = frames(&mut debuggee)
        .iter()
        .position(|frame| frame.name() == "spawn")
        .expect("`spawn` is on the stack");
    unwound(&mut debuggee, depth);
    to_exit(&mut debuggee);
    // what follows is the loop's own way of closing down
    assert_eq!(
        read(&fixture)[..6],
        [
            "spawn",
            "factory work",
            "spawn",
            "factory work",
            "work",
            "done 1"
        ]
    );
}

/// restart the frame at `depth`, which has frames above it, and wait for it
fn unwound(debuggee: &mut Debuggee, depth: usize) -> (Unwinding, Reset) {
    let id = frames(debuggee)[depth].id;
    let unwinding = match debuggee
        .restart_frame(id, Again::InPlace)
        .expect("the restart was answered")
    {
        Restarted::Unwinding(unwinding) => unwinding,
        other => panic!("expected an unwind, got {other:?}"),
    };
    let stop = landed(debuggee);
    match stop.reason {
        StopReason::FrameReset(reset) => (unwinding, reset),
        other => panic!("expected the reset to land, got {other:?}"),
    }
}

/// what a reset of the frame at `depth` is refused for
fn refused(debuggee: &mut Debuggee, depth: usize) -> Unresettable {
    let id = frames(debuggee)[depth].id;
    match debuggee.restart_frame(id, Again::InPlace) {
        Err(bpd_engine::Error::Session(bpd_core::Error::Refused {
            reason:
                Refusal::NotRestartable {
                    reason: Blocked::InPlace(why),
                    ..
                },
        })) => why,
        other => panic!("expected the reset to be refused, got {other:?}"),
    }
}

/// what the debuggee said it had missed
#[derive(Default)]
struct Said {
    missed: Vec<Missed>,
}

impl Reporting for Said {
    fn logged(&mut self, record: bpd_core::LogRecord) {
        Unreported.logged(record);
    }

    fn pausing(&mut self, running: Vec<u64>) {
        Unreported.pausing(running);
    }

    fn spawned(&mut self, child: bpd_core::Spawn) {
        Unreported.spawned(child);
    }

    fn blind_to(&mut self, blindspot: bpd_core::Blindspot) {
        Unreported.blind_to(blindspot);
    }

    fn attached(&mut self, session: bpd_core::SessionId) {
        Unreported.attached(session);
    }

    fn recomposed(&mut self, recomposed: bpd_core::Recomposed) {
        Unreported.recomposed(recomposed);
    }

    fn missed(&mut self, missed: Missed) {
        self.missed.push(missed);
    }

    fn unheld(&mut self, unheld: bpd_core::Unheld) {
        Unreported.unheld(unheld);
    }
}

/// whether the stack says a frame can be restarted
fn offered(frame: &Frame) -> bool {
    matches!(
        frame.kind,
        FrameKind::Python {
            restartable: true,
            ..
        }
    )
}

fn frames(debuggee: &mut Debuggee) -> Vec<Frame> {
    debuggee
        .the_stack(None)
        .expect("the stack was answered")
        .frames
}

fn evaluated(debuggee: &mut Debuggee, expression: &str) -> String {
    let frame = frames(debuggee)[0].id;
    match debuggee
        .evaluate(frame, expression, Detail::default())
        .expect("the evaluation was answered")
    {
        Evaluated::Value {
            value:
                bpd_core::Value {
                    content: bpd_core::Content::Int { text, .. },
                    ..
                },
        } => text,
        other => panic!("expected `{expression}` to be a number, got {other:?}"),
    }
}

fn landed(debuggee: &mut Debuggee) -> Stop {
    match debuggee
        .wait(&mut Unreported)
        .expect("the debuggee was waited on")
    {
        Running::Stopped { stop, .. } => stop,
        other => panic!("expected a stop, got {other:?}"),
    }
}

fn went_on(debuggee: &mut Debuggee) -> Stop {
    match debuggee
        .run(&mut Unreported)
        .expect("the debuggee was resumed")
    {
        Running::Stopped { stop, .. } => stop,
        other => panic!("expected a stop, got {other:?}"),
    }
}

/// let the program go, which forks and ends
#[cfg(unix)]
fn ended(debuggee: &mut Debuggee) {
    match debuggee
        .run(&mut Children::default())
        .expect("the debuggee was resumed")
    {
        Running::Exited { status, .. } => assert!(status.success(), "it exited with {status}"),
        other => panic!("expected the program to exit, got {other:?}"),
    }
}

/// the same, of one that has been let go
#[cfg(unix)]
fn ended_while_going(debuggee: &mut Debuggee) {
    match debuggee
        .wait(&mut Children::default())
        .expect("the debuggee was waited on")
    {
        Running::Exited { status, .. } => assert!(status.success(), "it exited with {status}"),
        other => panic!("expected no stop of a thread that has gone, got {other:?}"),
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
    let resolved = debuggee
        .set_breakpoints(vec![SourceBreakpoint::at(1, file, line)])
        .expect("the breakpoint request was answered");
    match &resolved[0].binding {
        Binding::Bound { line: bound, .. } => assert_eq!(*bound, line),
        other => panic!("the breakpoint did not bind: {other:?}"),
    }
    let stop = went_on(debuggee);
    debuggee
        .set_breakpoints(Vec::new())
        .expect("the breakpoint set was cleared");
    stop
}

fn to_exit(debuggee: &mut Debuggee) {
    match debuggee
        .run(&mut Unreported)
        .expect("the debuggee was resumed")
    {
        Running::Exited { status, .. } => {
            assert!(status.success(), "the program exited with {status}");
        }
        other => panic!("expected the program to exit, got {other:?}"),
    }
}
