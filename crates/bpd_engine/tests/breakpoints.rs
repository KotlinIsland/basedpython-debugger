//! a breakpoint binds to a real code object, and the program really stops there
//!
//! "the breakpoint is set" is the easiest thing in a debugger to claim and get
//! wrong, so nothing here takes the agent's word for it. every stop is proved
//! the way the entry stop is: by a side effect the program performs on a
//! **later** line, which has not happened while the engine is told it is
//! stopped
//!
//! the line tables are not written down either. they come from `co_lines()` in
//! a separate interpreter process, so the expected answer is whatever cpython
//! says on the machine the test is running on rather than what was true on the
//! machine the test was written on

use std::path::Path;

use bpd_core::python::Capabilities;
use bpd_core::{Binding, Resolved, Running, Site, SourceBreakpoint, Stop, StopReason, Unbound};
use bpd_engine::{Debuggee, Launched};
use bpd_test::debuggee::{Fixture, line_of};

/// a class, a method, an inlined comprehension and a generator expression
///
/// the nesting is the point: `Widget.render` is two levels down the module's
/// `co_consts` tree and the generator expression is three, so a binder that
/// does not recurse binds none of them
const WIDGET: &str = r#"import pathlib

MARKS = pathlib.Path(__file__).with_name("marks")


class Widget:
    def render(self, items):
        # a comment, which is not executable
        return [
            item * 2
            for item in items
        ]

    def lazily(self, items):
        return (item + 1 for item in items)


def main():
    widget = Widget()
    MARKS.write_text("before")
    rendered = widget.render([1, 2, 3])
    lazy = list(widget.lazily([1, 2, 3]))
    MARKS.write_text("after")
    return rendered, lazy


main()

# a trailing comment with nothing executable after it
"#;

/// the interpreter the built agent matches, or a failure saying how to get one
fn interpreter() -> &'static Capabilities {
    bpd_test::agent::matching_interpreter()
}

/// launch a fixture and require that it stopped before running anything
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

/// ask for one breakpoint per `(id, line)` on the same file
fn at(file: &Path, lines: &[(u32, u32)]) -> Vec<SourceBreakpoint> {
    lines
        .iter()
        .map(|&(id, line)| SourceBreakpoint::at(id, file, line))
        .collect()
}

/// the line and the code objects a breakpoint bound to, or the reason it did not
fn bound(resolved: &Resolved) -> (u32, &[Site]) {
    match &resolved.binding {
        Binding::Bound { line, sites, .. } => (*line, sites),
        Binding::BoundInTemplate { line, nodes, .. } => panic!(
            "breakpoint {} bound to line {line} of a django template, in \
             {nodes:?}, and this asked about a python binding",
            resolved.id
        ),
        Binding::Unbound { reason } => {
            panic!("breakpoint {} did not bind: {reason}", resolved.id)
        }
        Binding::Watching { .. } | Binding::WatchingAttribute { .. } => {
            unreachable!("breakpoint {} is on a source line", resolved.id)
        }
    }
}

/// why a breakpoint did not bind, or where it did
fn unbound(resolved: &Resolved) -> &Unbound {
    match &resolved.binding {
        Binding::Unbound { reason } => reason,
        Binding::Bound { line, sites, .. } => panic!(
            "breakpoint {} bound to line {line} in {sites:?}, and was not supposed to",
            resolved.id
        ),
        Binding::BoundInTemplate { line, nodes, .. } => panic!(
            "breakpoint {} bound to line {line} of a django template, in \
             {nodes:?}, and was not supposed to bind at all",
            resolved.id
        ),
        Binding::Watching { .. } | Binding::WatchingAttribute { .. } => {
            unreachable!("breakpoint {} is on a source line", resolved.id)
        }
    }
}

/// resume every held thread and require that the debuggee stops again
fn to_stop(debuggee: &mut Debuggee) -> (Stop, Vec<Resolved>) {
    match debuggee
        .run(&mut bpd_test::reporting::Unreported)
        .expect("the debuggee was resumed")
    {
        Running::Stopped { stop, rebound } => (stop, rebound),
        Running::Exited { status, .. } => {
            panic!("the debuggee exited with {status} instead of stopping")
        }
        Running::StillRunning { waited, .. } => unreachable!(
            "this wait carries no deadline and was answered after {waited:?} \
             with the program still running"
        ),
        // bpd launched this program and holds its child, so it is bpd that
        // reads the exit
        Running::Ended { .. } => unreachable!(
            "the program bpd launched ended without an exit status, and bpd \
             holds its child"
        ),
        Running::Finishing { threads, .. } => {
            panic!("the debuggee ended holding {threads:?} instead of stopping")
        }
    }
}

/// take every breakpoint back off and let the program finish
fn finish(mut debuggee: Debuggee) {
    debuggee
        .set_breakpoints(Vec::new())
        .expect("the breakpoint set was cleared");

    match debuggee
        .run(&mut bpd_test::reporting::Unreported)
        .expect("the debuggee was resumed")
    {
        Running::Exited {
            status, rebound, ..
        } => {
            assert!(status.success(), "the program exited with {status}");
            assert!(rebound.is_empty(), "nothing is set, and got {rebound:?}");
        }
        Running::Stopped { stop, .. } => {
            panic!("every breakpoint was cleared, and it still stopped for {stop:?}")
        }
        Running::StillRunning { waited, .. } => unreachable!(
            "this wait carries no deadline and was answered after {waited:?} \
             with the program still running"
        ),
        // bpd launched this program and holds its child, so it is bpd that
        // reads the exit
        Running::Ended { .. } => unreachable!(
            "the program bpd launched ended without an exit status, and bpd \
             holds its child"
        ),
        Running::Finishing { threads, .. } => {
            panic!("nothing was held, and the debuggee ended holding {threads:?}")
        }
    }
}

/// what the file's code objects say their executable lines are
///
/// ground truth from `co_lines()`, walked in python in a separate process, so
/// the expected answer never comes from the rust that is under test
fn executable_lines(path: &Path) -> Vec<u32> {
    let listing = bpd_test::eval(
        interpreter(),
        &format!(
            "import json, types\n\
             path = {path:?}\n\
             with open(path, 'rb') as handle:\n\
             \x20   code = compile(handle.read(), path, 'exec')\n\
             def walk(unit):\n\
             \x20   yield unit\n\
             \x20   for constant in unit.co_consts:\n\
             \x20       if isinstance(constant, types.CodeType):\n\
             \x20           yield from walk(constant)\n\
             lines = set()\n\
             for unit in walk(code):\n\
             \x20   lines.update(line for _, _, line in unit.co_lines() if line)\n\
             print(json.dumps(sorted(lines)))\n",
            path = path.display().to_string()
        ),
    );

    serde_json::from_str(&listing).expect("the ground truth snippet prints a json list")
}

/// the first instrumentable offset for `line`, per `co_lines()`
fn first_offset(path: &Path, qualname: &str, line: u32) -> u32 {
    let offset = bpd_test::eval(
        interpreter(),
        &format!(
            "import types\n\
             path = {path:?}\n\
             with open(path, 'rb') as handle:\n\
             \x20   code = compile(handle.read(), path, 'exec')\n\
             def walk(unit):\n\
             \x20   yield unit\n\
             \x20   for constant in unit.co_consts:\n\
             \x20       if isinstance(constant, types.CodeType):\n\
             \x20           yield from walk(constant)\n\
             starts = [\n\
             \x20   start\n\
             \x20   for unit in walk(code)\n\
             \x20   if unit.co_qualname == {qualname:?}\n\
             \x20   for start, _, line in unit.co_lines()\n\
             \x20   if line == {line}\n\
             ]\n\
             print(min(starts))\n",
            path = path.display().to_string()
        ),
    );

    offset
        .parse()
        .expect("the ground truth snippet prints one integer")
}

#[test]
fn a_breakpoint_inside_a_comprehension_inside_a_method_binds_and_stops() {
    let fixture = Fixture::new("widget", WIDGET);
    let marks = fixture.directory().join("marks");
    // the comprehension is inlined into its method on 3.12 and later, so the
    // code object that holds this line is the method's — which is still two
    // levels down the module's `co_consts`, and unreachable without recursing
    let inside = line_of(WIDGET, "item * 2");

    let mut debuggee = launch(&fixture);
    let resolved = debuggee
        .set_breakpoints(at(&fixture.path(), &[(1, inside)]))
        .expect("the breakpoint request was answered");

    let (line, sites) = bound(&resolved[0]);
    assert_eq!(
        line, inside,
        "the line is executable and must not have moved"
    );
    assert_eq!(
        sites
            .iter()
            .map(|site| site.qualname.as_str())
            .collect::<Vec<_>>(),
        ["Widget.render"]
    );

    let (stop, _) = to_stop(&mut debuggee);
    let StopReason::Breakpoint {
        breakpoints,
        file,
        line,
        ..
    } = &stop.reason
    else {
        panic!("expected a breakpoint stop, got {stop:?}")
    };
    assert_eq!(breakpoints, &[1]);
    assert_eq!(*line, inside);
    assert_eq!(Path::new(file), fixture.path());

    // the proof that the stop is real: the program writes "before" on a line
    // above this one and "after" on a line below it
    assert_eq!(
        std::fs::read_to_string(&marks).expect("the program reached the line above"),
        "before",
        "the program had already run past the breakpoint when the engine was \
         told it was stopped"
    );

    finish(debuggee);
    assert_eq!(
        std::fs::read_to_string(&marks).expect("the program ran to the end"),
        "after"
    );
}

#[test]
fn a_breakpoint_fires_on_every_pass_over_the_line() {
    let fixture = Fixture::new("widget", WIDGET);
    let inside = line_of(WIDGET, "item * 2");

    let mut debuggee = launch(&fixture);
    bound(
        &debuggee
            .set_breakpoints(at(&fixture.path(), &[(1, inside)]))
            .expect("the breakpoint request was answered")[0],
    );

    // the comprehension runs over three items, so a breakpoint on its body is
    // reached three times. one stop would mean the first pass disabled the line
    let mut stops = 0;
    loop {
        match debuggee
            .run(&mut bpd_test::reporting::Unreported)
            .expect("the debuggee was resumed")
        {
            Running::Stopped { .. } => stops += 1,
            Running::Exited { status, .. } => {
                assert!(status.success(), "the program exited with {status}");
                break;
            }
            Running::StillRunning { waited, .. } => unreachable!(
                "this wait carries no deadline and was answered after {waited:?} \
                 with the program still running"
            ),
            // bpd launched this program and holds its child, so it is bpd that
            // reads the exit
            Running::Ended { .. } => unreachable!(
                "the program bpd launched ended without an exit status, and bpd \
                 holds its child"
            ),
            Running::Finishing { threads, .. } => {
                panic!("nothing was held, and the debuggee ended holding {threads:?}")
            }
        }
    }
    assert_eq!(stops, 3);
}

/// every shape of code object whose first line is the line its frame starts on
///
/// cpython reports a line only when it differs from the line of the instruction
/// before it, and the instruction before a frame's first line is its `RESUME`.
/// each marked line here is one where the two are on the same line
const ONE_LINERS: &str = r"def used(): pass
def one(): return used()  # function
named = lambda: used()  # lambda
def passes(): yield used()  # generator
def lazily(): return list(used() for _ in (1,))  # expression
def inlined(): return [used() for _ in (1,)]  # comprehension
def closes(over): return lambda: over  # closure
async def waits(): return used()  # coroutine


def makes():
    class Made: value = used()  # class
    return Made


def runs(coroutine):
    try:
        coroutine.send(None)
    except StopIteration:
        pass


def two():
    first = used()  # two lines
    return first


for turn in range(3):
    one()
    named()
    list(passes())
    lazily()
    inlined()
    closes(turn)()
    runs(waits())
    makes()
    two()
";

#[test]
fn a_breakpoint_on_the_line_a_frame_starts_on_fires_on_every_call() {
    // the marked line, and how often a frame reaches it: once for each of the
    // three calls of every code object on it, and once for a `def` or an
    // assignment the module runs there
    let expected = [
        ("# function", 1 + 3),
        ("# lambda", 1 + 3),
        ("# generator", 1 + 3),
        ("# expression", 1 + 3 + 3),
        ("# comprehension", 1 + 3),
        ("# closure", 1 + 3 + 3),
        ("# coroutine", 1 + 3),
        ("# class", 3 + 3),
        ("# two lines", 3),
    ];

    let fixture = Fixture::new("one_liners", ONE_LINERS);
    let mut debuggee = launch(&fixture);
    let resolved = debuggee
        .set_breakpoints(
            expected
                .iter()
                .zip(1..)
                .map(|((marked, _), id)| {
                    SourceBreakpoint::at(id, fixture.path(), line_of(ONE_LINERS, marked))
                })
                .collect(),
        )
        .expect("the breakpoint request was answered");
    for ((marked, _), resolved) in expected.iter().zip(&resolved) {
        assert_eq!(bound(resolved).0, line_of(ONE_LINERS, marked));
    }

    let mut stops = vec![0; expected.len()];
    loop {
        match debuggee
            .run(&mut bpd_test::reporting::Unreported)
            .expect("the debuggee was resumed")
        {
            Running::Stopped { stop, .. } => {
                let StopReason::Breakpoint { breakpoints, .. } = &stop.reason else {
                    panic!("expected a breakpoint stop, got {stop:?}")
                };
                let [id] = breakpoints[..] else {
                    panic!("each line holds one breakpoint, and got {breakpoints:?}")
                };
                stops[id as usize - 1] += 1;
            }
            Running::Exited { status, .. } => {
                assert!(status.success(), "the program exited with {status}");
                break;
            }
            other => panic!("expected a stop or the end of the program, got {other:?}"),
        }
    }

    let stopped: Vec<(&str, i32)> = expected
        .iter()
        .zip(stops)
        .map(|((marked, _), stops)| (*marked, stops))
        .collect();
    assert_eq!(stopped, expected);
}

#[test]
fn only_code_with_a_breakpoint_on_the_line_it_starts_on_goes_on_reporting_its_calls() {
    // what a program pays for the rule above. a `PY_START` on every call is
    // wanted by the one code object that needs it, and neither by one whose
    // breakpoint is on another line nor by one that holds none
    const OBSERVES: &str = r#"import pathlib, sys

HERE = pathlib.Path(__file__).parent


def one(): return 1  # starts here


def two():
    return 2  # starts above


def bare(): return 3


for call in (one, two, bare):
    call()
    call()
(HERE / "events").write_text(
    " ".join(
        str(sys.monitoring.get_local_events(sys.monitoring.DEBUGGER_ID, call.__code__))
        for call in (one, two, bare)
    )
)
"#;

    let expected = bpd_test::eval(
        interpreter(),
        "import sys; e = sys.monitoring.events; print(e.LINE | e.PY_START, e.LINE, 0)",
    );

    let fixture = Fixture::new("observes", OBSERVES);
    let mut debuggee = launch(&fixture);
    let set = ["# starts here", "# starts above"]
        .iter()
        .zip(1..)
        .map(|(marked, id)| {
            SourceBreakpoint::at(id, fixture.path(), line_of(OBSERVES, marked)).when("False")
        })
        .collect();
    for resolved in debuggee
        .set_breakpoints(set)
        .expect("the breakpoint request was answered")
    {
        bound(&resolved);
    }
    match debuggee
        .run(&mut bpd_test::reporting::Unreported)
        .expect("the debuggee was resumed")
    {
        Running::Exited { status, .. } => assert!(status.success(), "exited with {status}"),
        other => panic!("no condition here is ever true, and got {other:?}"),
    }
    assert_eq!(
        std::fs::read_to_string(fixture.directory().join("events"))
            .expect("the program reported what its functions were instrumented with"),
        expected,
    );
}

#[test]
fn a_line_the_frame_starts_on_is_reported_only_while_its_start_is() {
    // the cpython behaviour the rule above answers, in a **bare** interpreter.
    // `_Py_call_instrumentation_line` says nothing about a line the previous
    // instruction was already on, unless that instruction is a `RESUME` or an
    // `INSTRUMENTED_RESUME` — and one that has run is specialised to a
    // `RESUME_CHECK`, which is neither. 3.13 free-threaded does not specialise,
    // so what is asserted of every build is what bpd relies on: with `PY_START`
    // armed beside it the line is reported on every call
    let seen = bpd_test::eval(
        interpreter(),
        "import sys, sysconfig\n\
         mon = sys.monitoring\n\
         mon.use_tool_id(0, 'probe')\n\
         seen = []\n\
         mon.register_callback(0, mon.events.LINE, lambda code, line: seen.append(line))\n\
         mon.register_callback(0, mon.events.PY_START, lambda code, offset: None)\n\
         def one(): pass\n\
         def calls(events):\n\
         \x20   mon.set_local_events(0, one.__code__, events)\n\
         \x20   seen.clear()\n\
         \x20   for _ in range(50): one()\n\
         \x20   return len(seen)\n\
         for _ in range(50): one()\n\
         alone = calls(mon.events.LINE)\n\
         both = calls(mon.events.LINE | mon.events.PY_START)\n\
         specialises = sys.version_info >= (3, 14) or not sysconfig.get_config_var('Py_GIL_DISABLED')\n\
         print(both, alone < 50 if specialises else alone == 50)\n",
    );
    assert_eq!(
        seen, "50 True",
        "cpython reports the line a frame starts on differently now. if `LINE` \
         alone reports it on every call, `PY_START` need not stay armed for it"
    );
}

#[test]
fn the_first_line_a_line_table_gives_is_the_one_the_frame_starts_on() {
    // how the agent knows which line a frame starts on without disassembling
    // it: whatever cpython puts before the `RESUME` is on its line or on none.
    // a `RESUME` on no line at all, which 3.15 gives a generator expression,
    // hides no line, so for one of those the answer costs a call and no stop
    let wrong = bpd_test::eval(
        interpreter(),
        "import dis, pathlib, sysconfig, warnings\n\
         warnings.simplefilter('ignore')\n\
         def walk(code):\n\
         \x20   yield code\n\
         \x20   for held in code.co_consts:\n\
         \x20       if hasattr(held, 'co_code'): yield from walk(held)\n\
         seen, wrong = 0, []\n\
         for path in sorted(pathlib.Path(sysconfig.get_path('stdlib')).glob('*.py')):\n\
         \x20   for code in walk(compile(path.read_bytes(), str(path), 'exec')):\n\
         \x20       lines = {start: line for start, end, line in code.co_lines()}\n\
         \x20       first = next(line for start, line in sorted(lines.items()) if line is not None)\n\
         \x20       at = next(i.offset for i in dis.get_instructions(code) if i.opname == 'RESUME')\n\
         \x20       resume = next(line for start, end, line in code.co_lines() if start <= at < end)\n\
         \x20       seen += 1\n\
         \x20       if resume not in (None, first): wrong.append((path.name, code.co_qualname, first, resume))\n\
         print(seen > 1000, wrong[:5])\n",
    );
    assert_eq!(wrong, "True []");
}

#[test]
fn a_generator_expression_is_its_own_code_object_and_binds_there() {
    let fixture = Fixture::new("widget", WIDGET);
    let genexp = line_of(WIDGET, "item + 1 for item in items");

    let mut debuggee = launch(&fixture);
    let resolved = debuggee
        .set_breakpoints(at(&fixture.path(), &[(1, genexp)]))
        .expect("the breakpoint request was answered");

    // that line belongs to two code objects at once: the method builds the
    // generator, and the generator's own body runs it. both are armed, because
    // binding to only the one that is easy to find is how a breakpoint in a
    // comprehension silently never fires
    let (line, sites) = bound(&resolved[0]);
    assert_eq!(line, genexp);
    assert_eq!(
        sites
            .iter()
            .map(|site| site.qualname.as_str())
            .collect::<Vec<_>>(),
        ["Widget.lazily", "Widget.lazily.<locals>.<genexpr>"]
    );

    for site in sites {
        assert_eq!(
            site.offset,
            first_offset(&fixture.path(), &site.qualname, genexp),
            "the offset reported for {} must be the first one the line covers",
            site.qualname
        );
    }

    finish(debuggee);
}

#[test]
fn a_breakpoint_on_a_comment_says_which_line_it_moved_to() {
    let fixture = Fixture::new("widget", WIDGET);
    let comment = line_of(WIDGET, "# a comment, which is not executable");
    let statement = line_of(WIDGET, "return [");

    let mut debuggee = launch(&fixture);
    let resolved = debuggee
        .set_breakpoints(at(&fixture.path(), &[(1, comment)]))
        .expect("the breakpoint request was answered");

    let (line, sites) = bound(&resolved[0]);
    assert_eq!(
        line, statement,
        "a breakpoint on a comment moves to the next executable line, and the \
         answer has to say so"
    );
    assert_eq!(
        sites
            .iter()
            .map(|site| site.qualname.as_str())
            .collect::<Vec<_>>(),
        ["Widget.render"]
    );

    let (stop, _) = to_stop(&mut debuggee);
    let StopReason::Breakpoint { line, .. } = &stop.reason else {
        panic!("expected a breakpoint stop, got {stop:?}")
    };
    assert_eq!(*line, statement, "it stopped where it said it would");

    finish(debuggee);
}

#[test]
fn a_breakpoint_never_moves_into_a_definition_its_line_is_not_inside() {
    // measured in the IDE before this: a breakpoint on the blank line after one
    // function's body moved to the `def` of the next — a line of the module,
    // which runs once, at import — and stopped there, in `<module>`, before
    // either function had run. it said it had moved, and what it moved to was a
    // different place in time as well as on the page
    const TWO: &str = r"def first():
    return 1
# after first


def second():
    total = 2

    return total


first()
second()
";
    let fixture = Fixture::new("two", TWO);
    let after_first = line_of(TWO, "# after first");
    let inside_second = line_of(TWO, "total = 2") + 1;
    let returned = line_of(TWO, "return total");

    let mut debuggee = launch(&fixture);
    let resolved = debuggee
        .set_breakpoints(at(
            &fixture.path(),
            &[(1, after_first), (2, after_first + 1), (3, inside_second)],
        ))
        .expect("the breakpoint request was answered");

    // the comment and the blank line after it are inside no function, and the
    // next executable line is where `second` begins
    for refused in &resolved[..2] {
        let Unbound::CrossesADefinition {
            requested,
            next,
            definition,
            ..
        } = unbound(refused)
        else {
            panic!("expected the move to be refused, got {refused:?}")
        };
        assert_eq!(*next, line_of(TWO, "def second():"));
        assert_eq!(definition, "second");
        assert!(*requested == after_first || *requested == after_first + 1);
        assert!(
            !unbound(refused).will_bind_later(),
            "the program running on does not change where a line is"
        );
    }

    // a blank line between two statements of one function still moves to the
    // next of them: both are inside `second` and nothing else
    let (line, sites) = bound(&resolved[2]);
    assert_eq!(line, returned);
    assert_eq!(
        sites
            .iter()
            .map(|site| site.qualname.as_str())
            .collect::<Vec<_>>(),
        ["second"]
    );

    finish(debuggee);
}

/// a definition of each kind with a comment after its last statement,
/// indented under it, and comments no deeper than the `def` beside them
///
/// `plain` begins on line 1, which is the module's first line too
const INDENTED: &str = r"def plain():
    x = 1
    # plain's, after its last statement
after_plain = 1
import functools


@functools.cache
def decorated():
    y = 2

    # decorated's, after a blank line
# the module's
after_decorated = 2


class Holder:
    def method(self):
        z = 3
    # the class's
after_holder = 3


def outer():
    def inner():
        w = 4
        # inner's
    # outer's
    v = 5
    return inner


plain()
decorated()
Holder().method()
outer()()
";

#[test]
fn a_breakpoint_never_moves_out_of_a_definition_its_indentation_holds_it_in() {
    // measured over DAP before this: a comment indented under a function after
    // its last statement moved to the module's next statement — "line 9 is not
    // executable, so this moved to line 10" — and stopped there, in `<module>`,
    // at import. the comment is past the last line the function's code runs on,
    // and it is still the function's to whoever wrote it there
    let fixture = Fixture::new("indented", INDENTED);
    let plains = line_of(INDENTED, "# plain's");
    let decorateds = line_of(INDENTED, "# decorated's");
    let modules = line_of(INDENTED, "# the module's");
    let classes = line_of(INDENTED, "# the class's");
    let inners = line_of(INDENTED, "# inner's");
    let outers = line_of(INDENTED, "# outer's");

    let mut debuggee = launch(&fixture);
    let resolved = debuggee
        .set_breakpoints(at(
            &fixture.path(),
            &[
                (1, plains),
                (2, decorateds),
                // the blank line between `decorated`'s statement and its comment
                (3, decorateds - 1),
                (4, classes),
                (5, inners),
                (6, modules),
                (7, outers),
            ],
        ))
        .expect("the breakpoint request was answered");

    // the class is named rather than its method: the widest edge, which is the
    // definition a person means
    for (refused, definition, next) in [
        (&resolved[0], "plain", line_of(INDENTED, "after_plain = 1")),
        (
            &resolved[1],
            "decorated",
            line_of(INDENTED, "after_decorated = 2"),
        ),
        (
            &resolved[2],
            "decorated",
            line_of(INDENTED, "after_decorated = 2"),
        ),
        (
            &resolved[3],
            "Holder",
            line_of(INDENTED, "after_holder = 3"),
        ),
        (
            &resolved[4],
            "outer.<locals>.inner",
            line_of(INDENTED, "v = 5"),
        ),
    ] {
        let Unbound::CrossesADefinition {
            next: refused_next,
            definition: refused_definition,
            into,
            ..
        } = unbound(refused)
        else {
            panic!("expected the move to be refused, got {refused:?}")
        };
        assert_eq!(
            (refused_definition.as_str(), *refused_next, *into),
            (definition, next, false),
            "{refused:?}"
        );
    }

    // a comment no deeper than the `def` is not the function's, and still
    // moves: to the module's next statement, and to `outer`'s
    for (moved, next, inside) in [
        (
            &resolved[5],
            line_of(INDENTED, "after_decorated = 2"),
            "<module>",
        ),
        (&resolved[6], line_of(INDENTED, "v = 5"), "outer"),
    ] {
        let (line, sites) = bound(moved);
        assert_eq!(line, next, "{moved:?}");
        assert_eq!(
            sites
                .iter()
                .map(|site| site.qualname.as_str())
                .collect::<Vec<_>>(),
            [inside],
            "{moved:?}"
        );
    }

    finish(debuggee);
}

#[test]
fn a_definition_on_the_first_line_of_a_file_with_a_byte_order_mark_holds_its_indentation() {
    // cpython's tokenizer skips the mark, so the `def` really is what the line
    // starts with. this fails if it stops doing that, because the file would no
    // longer compile
    let text = "\u{feff}def plain():\n    x = 1\n    # plain's\nafter_plain = 1\nplain()\n";
    let fixture = Fixture::new("marked", text);
    let comment = line_of(text, "# plain's");
    let mut debuggee = launch(&fixture);
    let resolved = debuggee
        .set_breakpoints(at(&fixture.path(), &[(1, comment)]))
        .expect("the breakpoint request was answered");
    let Unbound::CrossesADefinition { definition, .. } = unbound(&resolved[0]) else {
        panic!("expected the move to be refused, got {:?}", resolved[0])
    };
    assert_eq!(definition, "plain");
    finish(debuggee);
}

#[test]
fn a_breakpoint_moves_onto_a_line_whose_lambda_or_generator_runs_in_the_same_definition() {
    // a lambda and a generator expression are code objects of their own, each
    // spanning only the line it is written on — which is a line the function
    // around it runs too. moving onto that line moves nowhere in time, and was
    // refused as a move into `<genexpr>` before this
    const INLINE: &str = r"def total(xs):
    # the sum
    whole = sum(x for x in xs)

    key = sorted(xs, key=lambda x: -x)
    return whole, key


total([1, 2])
";
    let fixture = Fixture::new("inline", INLINE);
    let comment = line_of(INLINE, "# the sum");
    let blank = line_of(INLINE, "whole = sum") + 1;

    let mut debuggee = launch(&fixture);
    let resolved = debuggee
        .set_breakpoints(at(&fixture.path(), &[(1, comment), (2, blank)]))
        .expect("the breakpoint request was answered");

    for (resolution, next, inside) in [
        (&resolved[0], line_of(INLINE, "whole = sum"), "total"),
        (&resolved[1], line_of(INLINE, "key = sorted"), "total"),
    ] {
        let (line, sites) = bound(resolution);
        assert_eq!(line, next, "{resolution:?}");
        assert!(
            sites.iter().any(|site| site.qualname == inside),
            "the move binds in the function the line runs in: {sites:?}"
        );
    }

    finish(debuggee);
}

#[test]
fn two_breakpoints_that_land_on_one_line_are_both_reported() {
    let fixture = Fixture::new("widget", WIDGET);
    let comment = line_of(WIDGET, "# a comment, which is not executable");
    let statement = line_of(WIDGET, "return [");

    let mut debuggee = launch(&fixture);
    let resolved = debuggee
        .set_breakpoints(at(&fixture.path(), &[(1, comment), (2, statement)]))
        .expect("the breakpoint request was answered");
    assert_eq!(bound(&resolved[0]).0, statement);
    assert_eq!(bound(&resolved[1]).0, statement);

    let (stop, _) = to_stop(&mut debuggee);
    let StopReason::Breakpoint { breakpoints, .. } = &stop.reason else {
        panic!("expected a breakpoint stop, got {stop:?}")
    };
    assert_eq!(
        breakpoints,
        &[1, 2],
        "one line held both breakpoints, and reporting one of them would leave \
         the client believing the other never fired"
    );

    finish(debuggee);
}

#[test]
fn the_lines_that_can_hold_a_breakpoint_are_exactly_the_ones_co_lines_yields() {
    let fixture = Fixture::new("widget", WIDGET);
    let executable = executable_lines(&fixture.path());
    let total = u32::try_from(WIDGET.lines().count()).expect("the fixture is short");

    // from zero, because cpython attributes a module's leading `RESUME` to line
    // 0 and that line never fires. binding to it would be a breakpoint reported
    // as set that could not possibly be reached
    let requested: Vec<(u32, u32)> = (0..=total + 2).map(|line| (line, line)).collect();
    let mut debuggee = launch(&fixture);
    let resolved = debuggee
        .set_breakpoints(at(&fixture.path(), &requested))
        .expect("the breakpoint request was answered");

    let last = *executable.last().expect("the fixture has executable lines");
    for resolution in &resolved {
        let asked = resolution.id;
        let expected = executable.iter().copied().find(|line| *line >= asked);

        match expected {
            // an executable line binds to itself, always
            Some(expected) if expected == asked => assert_eq!(
                bound(resolution).0,
                expected,
                "a breakpoint asked for on line {asked}"
            ),
            // every other line at or below the last executable one binds to the
            // first executable line at or after it — or is refused for the one
            // reason a move is, which is a definition's edge between the two,
            // and the refusal names that same next line. see
            // `a_breakpoint_never_moves_into_a_definition_its_line_is_not_inside`
            Some(expected) => match &resolution.binding {
                Binding::Unbound {
                    reason: Unbound::CrossesADefinition { next, .. },
                } => assert_eq!(*next, expected, "a breakpoint asked for on line {asked}"),
                _ => assert_eq!(
                    bound(resolution).0,
                    expected,
                    "a breakpoint asked for on line {asked}"
                ),
            },
            None => {
                let reason = unbound(resolution);
                assert!(
                    matches!(
                        reason,
                        Unbound::NoExecutableLine {
                            requested,
                            last_executable: Some(reported),
                            ..
                        } if *requested == asked && *reported == last
                    ),
                    "line {asked} is past the end of the code and got {reason}"
                );
            }
        }
    }

    finish(debuggee);
}

#[test]
fn a_breakpoint_in_a_module_that_is_not_imported_yet_is_unbound_and_then_binds() {
    const LATE: &str = "def helped(value):\n    return value + 1\n";
    const IMPORTS_LATE: &str = r#"import pathlib

MARKS = pathlib.Path(__file__).with_name("marks")
MARKS.write_text("before")
import late
MARKS.write_text("imported")
late.helped(1)
MARKS.write_text("after")
"#;

    let fixture = Fixture::new("imports_late", IMPORTS_LATE);
    let late = fixture.sibling("late", LATE);
    let marks = fixture.directory().join("marks");
    let inside = line_of(LATE, "return value + 1");

    let mut debuggee = launch(&fixture);
    let resolved = debuggee
        .set_breakpoints(at(&late, &[(1, inside)]))
        .expect("the breakpoint request was answered");

    // it is a real file that will really be imported, and it is still reported
    // unbound, because nothing has compiled it yet
    let reason = unbound(&resolved[0]);
    assert!(
        matches!(reason, Unbound::NotLoaded { file, .. } if file == &late),
        "expected the module to be reported as not loaded, got {reason}"
    );

    let (stop, rebound) = to_stop(&mut debuggee);
    assert_eq!(
        rebound.len(),
        1,
        "the client has to be told, unprompted, that importing the module bound \
         it — got {rebound:?}"
    );
    assert_eq!(rebound[0].id, 1);
    assert_eq!(bound(&rebound[0]).0, inside);

    let StopReason::Breakpoint { file, line, .. } = &stop.reason else {
        panic!("expected a breakpoint stop, got {stop:?}")
    };
    assert_eq!(Path::new(file), late);
    assert_eq!(*line, inside);
    assert_eq!(
        std::fs::read_to_string(&marks).expect("the program reached the import"),
        "imported"
    );

    finish(debuggee);
}

#[test]
fn a_breakpoint_binds_in_a_function_exec_built_after_the_program_started() {
    const GENERATED: &str = "def produced(value):\n    return value * 3\n";
    const EXECS: &str = r#"import pathlib

HERE = pathlib.Path(__file__).parent
MARKS = HERE / "marks"
MARKS.write_text("before")
SOURCE = HERE / "generated.py"
namespace = {}
exec(compile(SOURCE.read_text(), str(SOURCE), "exec"), namespace)
MARKS.write_text("compiled")
namespace["produced"](2)
MARKS.write_text("after")
"#;

    let fixture = Fixture::new("execs", EXECS);
    let generated = fixture.sibling("generated", GENERATED);
    let marks = fixture.directory().join("marks");
    let inside = line_of(GENERATED, "return value * 3");

    let mut debuggee = launch(&fixture);
    let resolved = debuggee
        .set_breakpoints(at(&generated, &[(1, inside)]))
        .expect("the breakpoint request was answered");
    assert!(matches!(unbound(&resolved[0]), Unbound::NotLoaded { .. }));

    // that file is never imported. the only way its code object is ever seen is
    // the global `PY_START` that registers every code object on its first call,
    // which is the only notification PEP 669 offers for code that did not exist
    // when the program started
    let (stop, rebound) = to_stop(&mut debuggee);
    assert_eq!(rebound.len(), 1, "got {rebound:?}");
    assert_eq!(bound(&rebound[0]).0, inside);

    let StopReason::Breakpoint { file, line, .. } = &stop.reason else {
        panic!("expected a breakpoint stop, got {stop:?}")
    };
    assert_eq!(Path::new(file), generated);
    assert_eq!(*line, inside);
    assert_eq!(
        std::fs::read_to_string(&marks).expect("the program reached the exec"),
        "compiled"
    );

    finish(debuggee);
}

#[test]
fn a_file_the_interpreter_never_loads_binds_nothing_and_says_which() {
    let fixture = Fixture::new("widget", WIDGET);
    let never = fixture.sibling("never_imported", "value = 1\n");
    let missing = fixture.directory().join("no_such_file.py");

    let mut debuggee = launch(&fixture);
    let resolved = debuggee
        .set_breakpoints(vec![
            SourceBreakpoint::at(1, never.clone(), 1),
            SourceBreakpoint::at(2, missing.clone(), 1),
            SourceBreakpoint::at(3, fixture.directory(), 1),
        ])
        .expect("the breakpoint request was answered");

    let reason = unbound(&resolved[0]);
    assert!(
        matches!(reason, Unbound::NotLoaded { file, .. } if file == &never),
        "a real file nothing imports is not loaded, and got {reason}"
    );

    let reason = unbound(&resolved[1]);
    assert!(
        matches!(
            reason,
            Unbound::Unresolvable { file, loaded_under_that_name: false, .. } if file == &missing
        ),
        "a path that is not there at all is unresolvable, and got {reason}"
    );

    let reason = unbound(&resolved[2]);
    assert!(
        matches!(reason, Unbound::Unresolvable { reason, .. } if reason.contains("regular file")),
        "a directory is not somewhere a breakpoint can live, and got {reason}"
    );

    finish(debuggee);
}

#[test]
fn a_breakpoint_in_a_zipimported_module_is_refused_with_the_reason() {
    const PACKS: &str = r#"import pathlib, sys, zipfile

HERE = pathlib.Path(__file__).parent
ARCHIVE = HERE / "packed.zip"
with zipfile.ZipFile(ARCHIVE, "w") as archive:
    archive.writestr("packed_mod.py", "def f():\n    return 1\n")
sys.path.insert(0, str(ARCHIVE))
import packed_mod
(HERE / "zipname").write_text(packed_mod.f.__code__.co_filename)
packed_mod.f()
(HERE / "marks").write_text("after")
"#;

    let fixture = Fixture::new("packs", PACKS);
    let called = line_of(PACKS, "packed_mod.f()");

    let mut debuggee = launch(&fixture);
    debuggee
        .set_breakpoints(at(&fixture.path(), &[(1, called)]))
        .expect("the breakpoint request was answered");
    to_stop(&mut debuggee);

    // the program reports the spelling the interpreter gave the module, so the
    // test asks about exactly the location that exists rather than one it made
    // up. it is not a file on disk, and no amount of resemblance makes it one
    let inside_the_zip = std::fs::read_to_string(fixture.directory().join("zipname"))
        .expect("the program imported the zipped module");

    let resolved = debuggee
        .set_breakpoints(vec![SourceBreakpoint::at(2, inside_the_zip, 2)])
        .expect("the breakpoint request was answered");

    let reason = unbound(&resolved[0]);
    assert!(
        matches!(
            reason,
            Unbound::Unresolvable {
                loaded_under_that_name: true,
                ..
            }
        ),
        "the refusal has to say that the code is real and the file is not, and \
         it said {reason}"
    );
    assert!(
        reason.to_string().contains("zip archive"),
        "the reason has to name what to do about it, and it said {reason}"
    );

    finish(debuggee);
}

#[test]
fn a_file_with_no_executable_lines_holds_no_breakpoint() {
    const IMPORTS_BLANK: &str = r#"import pathlib
import blank

(pathlib.Path(__file__).parent / "marks").write_text("after")
"#;
    const BLANK: &str = "# nothing here\n# and nothing here either\n";

    let fixture = Fixture::new("imports_blank", IMPORTS_BLANK);
    let blank = fixture.sibling("blank", BLANK);
    let after_the_import = line_of(IMPORTS_BLANK, "write_text");

    let mut debuggee = launch(&fixture);
    debuggee
        .set_breakpoints(at(&fixture.path(), &[(1, after_the_import)]))
        .expect("the breakpoint request was answered");
    to_stop(&mut debuggee);

    // the module is loaded by now, and it still cannot hold a breakpoint. that
    // is a different answer from "not loaded", and saying so is the difference
    // between a user waiting for a stop and a user editing the right file
    let resolved = debuggee
        .set_breakpoints(vec![SourceBreakpoint::at(2, blank.clone(), 1)])
        .expect("the breakpoint request was answered");

    let reason = unbound(&resolved[0]);
    assert!(
        matches!(
            reason,
            Unbound::NoExecutableLine {
                file,
                last_executable: None,
                ..
            } if file == &blank
        ),
        "a file of nothing but comments has no executable line at all, and got {reason}"
    );

    finish(debuggee);
}

#[test]
fn a_path_that_differs_only_in_case_is_never_bound_to_a_different_file() {
    let fixture = Fixture::new("widget", WIDGET);
    let inside = line_of(WIDGET, "item * 2");
    let shouted = fixture.directory().join("WIDGET.py");

    let mut debuggee = launch(&fixture);
    let resolved = debuggee
        .set_breakpoints(vec![
            SourceBreakpoint::at(1, fixture.path(), inside),
            SourceBreakpoint::at(2, shouted, inside),
        ])
        .expect("the breakpoint request was answered");

    // whether those two spellings are one file is the filesystem's decision, not
    // the debugger's, and it differs between a mac and a linux box. both answers
    // are asserted, because the wrong one — binding to some *other* file, or
    // binding a path that cannot be opened — is neither
    match &resolved[1].binding {
        Binding::Bound { .. } => assert_eq!(
            bound(&resolved[1]),
            bound(&resolved[0]),
            "the filesystem says those are one file, so they are one breakpoint"
        ),
        Binding::Unbound { reason } => assert!(
            matches!(reason, Unbound::Unresolvable { .. }),
            "the filesystem says that path is not there, and got {reason}"
        ),
        Binding::Watching { .. } | Binding::WatchingAttribute { .. } => {
            unreachable!("breakpoint 2 is on a source line")
        }
        Binding::BoundInTemplate { nodes, .. } => {
            panic!("a python file bound as a django template, in {nodes:?}")
        }
    }

    finish(debuggee);
}

#[test]
fn discovery_stays_armed_for_the_whole_session_with_nothing_set() {
    const OBSERVES: &str = r#"import pathlib, sys

HERE = pathlib.Path(__file__).parent


def observe():
    (HERE / "events").write_text(
        "%d" % sys.monitoring.get_events(sys.monitoring.DEBUGGER_ID)
    )


observe()
"#;

    let py_start = bpd_test::eval(
        interpreter(),
        "import sys; print(sys.monitoring.events.PY_START)",
    );

    // nothing is set and nothing can stop, and discovery stays on anyway: it
    // is also how the code of a file is found to replace, and a person who
    // runs a program, pauses it, edits a module and reloads it has set nothing
    // at any point. it used to be taken off here, and the module was then
    // refused as one the interpreter had compiled nothing from while its
    // functions ran. `a_module_imported_with_nothing_set_is_replaced_after_a_pause`
    // in `replacement.rs` is that whole path
    let fixture = Fixture::new("observes", OBSERVES);
    let debuggee = launch(&fixture);
    finish(debuggee);
    assert_eq!(
        std::fs::read_to_string(fixture.directory().join("events"))
            .expect("the program reported what it was instrumented with"),
        py_start,
        "with nothing set, the program runs with discovery and nothing else"
    );
}

#[cfg(unix)]
#[test]
fn a_breakpoint_set_through_a_symlink_binds_the_same_code_object() {
    // creating a symlink on windows needs an elevated process or developer
    // mode, so this is a unix test rather than a test that quietly does nothing
    let fixture = Fixture::new("widget", WIDGET);
    let elsewhere = tempfile::tempdir().expect("a temporary directory is available");
    let link = elsewhere.path().join("Linked.py");
    std::os::unix::fs::symlink(fixture.path(), &link).expect("the symlink was created");

    let inside = line_of(WIDGET, "item * 2");
    let mut debuggee = launch(&fixture);
    let resolved = debuggee
        .set_breakpoints(vec![
            SourceBreakpoint::at(1, fixture.path(), inside),
            SourceBreakpoint::at(2, link, inside),
        ])
        .expect("the breakpoint request was answered");

    assert_eq!(
        bound(&resolved[0]),
        bound(&resolved[1]),
        "a path through a symlink and the real path are one file, and a \
         breakpoint set through either is one breakpoint"
    );

    let (stop, _) = to_stop(&mut debuggee);
    let StopReason::Breakpoint { breakpoints, .. } = &stop.reason else {
        panic!("expected a breakpoint stop, got {stop:?}")
    };
    assert_eq!(breakpoints, &[1, 2]);

    finish(debuggee);
}

#[test]
fn a_stop_names_the_thread_that_hit_the_breakpoint() {
    const THREADED: &str = r#"import pathlib, threading

HERE = pathlib.Path(__file__).parent


def work():
    (HERE / "ident").write_text(str(threading.get_ident()))
    (HERE / "marks").write_text("in the thread")


worker = threading.Thread(target=work)
worker.start()
worker.join()
"#;

    let fixture = Fixture::new("threaded", THREADED);
    let inside = line_of(THREADED, r#"(HERE / "marks").write_text("in the thread")"#);

    let mut debuggee = launch(&fixture);
    debuggee
        .set_breakpoints(at(&fixture.path(), &[(1, inside)]))
        .expect("the breakpoint request was answered");

    let (stop, _) = to_stop(&mut debuggee);
    assert!(
        matches!(stop.reason, StopReason::Breakpoint { .. }),
        "expected a breakpoint stop, got {stop:?}"
    );

    // the program said which thread it was, on the line above the breakpoint.
    // the stop names the one thread it holds, and every other thread in the
    // process is still running — which is the model, not a shortfall of it
    let reported = std::fs::read_to_string(fixture.directory().join("ident"))
        .expect("the worker thread reached the line above");
    assert_eq!(reported, stop.thread.to_string());

    finish(debuggee);
}

#[test]
fn a_breakpoint_moved_onto_a_line_that_already_ran_still_fires() {
    const TWICE: &str = r#"import pathlib

HERE = pathlib.Path(__file__).parent


def twice(value):
    first = value + 1
    second = first + 1
    return second


twice(1)
(HERE / "between").write_text("between")
twice(2)
(HERE / "marks").write_text("after")
"#;

    let fixture = Fixture::new("twice", TWICE);
    let first = line_of(TWICE, "first = value + 1");
    let second = line_of(TWICE, "second = first + 1");

    let mut debuggee = launch(&fixture);
    debuggee
        .set_breakpoints(at(&fixture.path(), &[(1, second)]))
        .expect("the breakpoint request was answered");

    let (stop, _) = to_stop(&mut debuggee);
    let StopReason::Breakpoint { line, .. } = &stop.reason else {
        panic!("expected a breakpoint stop, got {stop:?}")
    };
    assert_eq!(*line, second);

    // the line above has already run once and, not being a breakpoint, told the
    // interpreter never to report it again. moving the breakpoint onto it has to
    // undo that — PEP 669 has no per-location undo, so the whole process has its
    // disabled locations restarted
    debuggee
        .set_breakpoints(at(&fixture.path(), &[(1, first)]))
        .expect("the breakpoint request was answered");

    let (stop, _) = to_stop(&mut debuggee);
    let StopReason::Breakpoint { line, .. } = &stop.reason else {
        panic!("expected a breakpoint stop, got {stop:?}")
    };
    assert_eq!(
        *line, first,
        "a line that had already reported once was never offered again"
    );
    assert!(
        fixture.directory().join("between").exists(),
        "the stop must be the second call, not a leftover from the first"
    );

    finish(debuggee);
}

#[test]
fn clearing_a_breakpoint_stops_it_firing() {
    let fixture = Fixture::new("widget", WIDGET);
    let marks = fixture.directory().join("marks");
    let inside = line_of(WIDGET, "item * 2");

    let mut debuggee = launch(&fixture);
    debuggee
        .set_breakpoints(at(&fixture.path(), &[(1, inside)]))
        .expect("the breakpoint request was answered");

    // `finish` clears the set before resuming. the comprehension would
    // otherwise stop three times, so reaching the end at all is the assertion
    finish(debuggee);
    assert_eq!(
        std::fs::read_to_string(&marks).expect("the program ran to the end"),
        "after"
    );
}

#[test]
fn two_breakpoints_cannot_share_one_id() {
    let fixture = Fixture::new("widget", WIDGET);
    let inside = line_of(WIDGET, "item * 2");

    let mut debuggee = launch(&fixture);
    let error = debuggee
        .set_breakpoints(at(&fixture.path(), &[(7, inside), (7, inside + 1)]))
        .expect_err("an id names one breakpoint");
    assert!(
        error.to_string().contains("id 7"),
        "the refusal must name the id, and it said {error}"
    );

    finish(debuggee);
}

#[test]
fn a_debuggee_that_has_exited_says_so_rather_than_that_nothing_is_held() {
    // "nothing is held" invites holding something, and there is nothing left to
    // hold. a client told the weaker of the two would go on pausing a process
    // that is not there
    let fixture = Fixture::new("widget", WIDGET);
    let mut debuggee = launch(&fixture);

    match debuggee
        .run(&mut bpd_test::reporting::Unreported)
        .expect("the debuggee was resumed")
    {
        Running::Exited { .. } => {}
        Running::Stopped { stop, .. } => panic!("nothing was set, got {stop:?}"),
        Running::StillRunning { waited, .. } => unreachable!(
            "this wait carries no deadline and was answered after {waited:?} \
             with the program still running"
        ),
        // bpd launched this program and holds its child, so it is bpd that
        // reads the exit
        Running::Ended { .. } => unreachable!(
            "the program bpd launched ended without an exit status, and bpd \
             holds its child"
        ),
        Running::Finishing { threads, .. } => {
            panic!("nothing was held, and the debuggee ended holding {threads:?}")
        }
    }

    let error = debuggee
        .set_breakpoints(at(&fixture.path(), &[(1, 1)]))
        .expect_err("a finished debuggee cannot bind anything");
    let said = error.to_string();
    assert!(
        said.contains("the program has exited with 0"),
        "the refusal must name what became of the program, and it said {said}"
    );
    assert!(
        said.contains("the breakpoints to resolve"),
        "the refusal must name what was asked for, and it said {said}"
    );
}

#[test]
fn a_running_debuggee_binds_a_breakpoint_without_being_stopped_first() {
    // the breakpoint table is the **process's** and not one thread's, so the
    // agent answers this on a thread of its own while the program goes on
    // running. it used to be refused, and what that cost was the whole session:
    // an editor sends `threads` before it sends anything else, so nothing could
    // be asked of a running program and nothing could pause one either
    let fixture = Fixture::new("sleeper", SLEEPER);
    let mut debuggee = launch(&fixture);

    let running = debuggee
        .dispatch(
            bpd_core::Addressed::unnamed(bpd_core::Request::Run {
                deadline: Some(std::time::Duration::from_millis(100)),
            }),
            &mut bpd_test::reporting::Unreported,
        )
        .expect("the debuggee was resumed");
    match running {
        bpd_core::Response::Ran(Running::StillRunning { .. }) => {}
        other => panic!("this program sleeps for a second, and the run answered {other:?}"),
    }

    let resolved = debuggee
        .set_breakpoints(at(&fixture.path(), &[(1, 4)]))
        .expect("the breakpoint table is the process's, and the process is there");
    assert!(
        matches!(
            resolved.as_slice(),
            [Resolved {
                binding: Binding::Bound { line: 4, .. },
                ..
            }]
        ),
        "a breakpoint set while the program runs binds where it would have, and \
         this one resolved to {resolved:?}"
    );

    // and it is a breakpoint rather than a report of one: the program is still
    // inside its sleep, so it is waited for rather than resumed — nothing is
    // held, and there is nothing to let go
    let waited = debuggee
        .dispatch(
            bpd_core::Addressed::unnamed(bpd_core::Request::Wait { deadline: None }),
            &mut bpd_test::reporting::Unreported,
        )
        .expect("the program was waited for");
    match waited {
        bpd_core::Response::Ran(Running::Stopped { stop, .. }) => assert!(
            matches!(
                &stop.reason,
                StopReason::Breakpoint { breakpoints, line, .. }
                    if breakpoints == &[1] && *line == 4
            ),
            "the breakpoint set while the program ran is what stopped it, and \
             it stopped for {:?}",
            stop.reason
        ),
        other => panic!("the breakpoint was bound on line 4 and the run answered {other:?}"),
    }
}

/// a program that is still running a moment after it is let go, with a line
/// after the sleep for a breakpoint set meanwhile to catch
const SLEEPER: &str = "import time\n\ntime.sleep(1)\nprint('awake')\n";

/// a module that reloads the one beside it between two calls of its function
const RELOADS: &str = r#"import importlib
import pathlib

import twice

MARKS = pathlib.Path(__file__).with_name("marks")

twice.f()
MARKS.write_text("reloaded")
importlib.reload(twice)
twice.f()
MARKS.write_text("done")
"#;

/// the module [`RELOADS`] reloads
const TWICE: &str = "def f():\n    n = 1\n    return n\n";

/// **a module imported again is new code under a file that is loaded.**
/// `importlib.reload` compiles the file afresh and runs the new module, whose
/// functions are code objects no binding has seen. the breakpoint was bound
/// before, so it is reported set — and a binding that never reached the new
/// tree is a breakpoint that is set, visible, and never fires in the code the
/// program now calls
#[test]
fn a_breakpoint_binds_in_a_module_compiled_again_by_a_reload() {
    let fixture = Fixture::new("reloads", RELOADS);
    let marks = fixture.directory().join("marks");
    let twice = fixture.sibling("twice", TWICE);
    let line = line_of(TWICE, "n = 1");

    let mut debuggee = launch(&fixture);
    debuggee
        .set_breakpoints(at(&twice, &[(1, line)]))
        .expect("the breakpoint request was answered");

    let (stop, _) = to_stop(&mut debuggee);
    assert!(
        matches!(&stop.reason, StopReason::Breakpoint { line: at, .. } if *at == line),
        "the first call stops: {stop:?}"
    );
    assert!(
        !marks.exists(),
        "the program had already reloaded when it was said to stop in the first call"
    );

    let (stop, rebound) = to_stop(&mut debuggee);
    assert!(
        matches!(&stop.reason, StopReason::Breakpoint { line: at, .. } if *at == line),
        "the call into the reloaded module stops too: {stop:?}"
    );
    assert_eq!(
        std::fs::read_to_string(&marks).expect("the program reloaded the module"),
        "reloaded",
        "the second stop is the call made after the reload"
    );
    let [moved] = rebound.as_slice() else {
        panic!("the reload re-bound the breakpoint, and said so once: {rebound:?}")
    };
    let (bound_line, sites) = bound(moved);
    assert_eq!(bound_line, line);
    assert_eq!(
        sites
            .iter()
            .map(|site| site.qualname.as_str())
            .collect::<Vec<_>>(),
        ["f", "f"],
        "both modules' `f` hold the line: the one the program first imported, \
         which anything still holding it can call, and the one the reload made"
    );

    finish(debuggee);
    assert_eq!(
        std::fs::read_to_string(&marks).expect("the program ran to the end"),
        "done"
    );
}

#[test]
fn code_whose_file_name_utf8_cannot_hold_runs_under_bpd_as_it_runs_without() {
    // `compile` takes any `str` as a file name, and one decoded from a path
    // that is not utf-8 holds a lone surrogate. bpd read it as utf-8 when the
    // code started, and the failure was raised into the program's `exec`. a
    // breakpoint on the program is what has bpd reading every code object
    let source = r#"import sys

code = compile("value = 1\nvalue += 1\n", "caf\udce9.py", "exec")
try:
    exec(code, {})
except BaseException as error:
    print("the program saw", type(error).__name__, error, file=sys.stderr)
    sys.exit(7)
"#;
    let fixture = Fixture::new("surrogate", source);
    let mut debuggee = launch(&fixture);
    debuggee
        .set_breakpoints(at(
            &fixture.path(),
            &[(1, line_of(source, "code = compile"))],
        ))
        .expect("the breakpoint was answered");
    to_stop(&mut debuggee);
    finish(debuggee);
}
