//! breakpoints on the use of an attribute: the line that declares it is where
//! the breakpoint is set, and a read, a write or a delete is where it stops
//!
//! every test here runs a real interpreter. a stop is checked against the line
//! the thread is really on and against what the program goes on to do, because
//! the claim is that the access has **not** happened yet

use std::ffi::OsString;
use std::path::Path;

use bpd_core::{
    AccessKind, Accessed, Binding, Content, DataBreakpoint, Detail, Evaluated, Found, FrameId,
    HitCondition, Owner, Running, SourceBreakpoint, StepKind, Stop, StopReason, Suspend, Target,
    Unbound, Value, WatchAccess, Watchable,
};
use bpd_engine::{Debuggee, Launched};
use bpd_test::basedpython::Build;
use bpd_test::debuggee::{Fixture, line_of};
use bpd_test::reporting::{Logs, Unreported};

fn launch(program: &Path) -> Debuggee {
    launch_with(program, &[])
}

fn launch_with(program: &Path, args: &[OsString]) -> Debuggee {
    match bpd_engine::launch(
        bpd_test::agent::matching_interpreter(),
        &bpd_engine::Program::Script(program.to_path_buf()),
        args,
    ) {
        Ok(Launched::Stopped(debuggee)) => debuggee,
        Ok(Launched::ExitedBeforeStopping(status)) => {
            panic!("the debuggee exited with {status} instead of stopping")
        }
        Err(error) => panic!("the debuggee did not launch: {error}"),
    }
}

/// a breakpoint on the uses of what the line holding `marker` declares
fn using(id: u32, fixture: &Fixture, marker: &str, access: WatchAccess) -> SourceBreakpoint {
    SourceBreakpoint::at(id, fixture.path(), line_of(fixture.source(), marker)).accessing(access)
}

fn set(debuggee: &mut Debuggee, breakpoints: Vec<SourceBreakpoint>) -> Vec<Binding> {
    debuggee
        .set_breakpoints(breakpoints)
        .expect("the breakpoint request was answered")
        .into_iter()
        .map(|resolved| resolved.binding)
        .collect()
}

/// run on, and insist the next stop is a use of a watched attribute
fn next_use(debuggee: &mut Debuggee) -> (Stop, Accessed, u32) {
    match debuggee.run(&mut Unreported).expect("the debuggee ran") {
        Running::Stopped { stop, .. } => {
            let StopReason::AttributeAccess { accessed, line, .. } = stop.reason.clone() else {
                panic!("expected a use of an attribute, got {:?}", stop.reason)
            };
            (stop, *accessed, line)
        }
        other => panic!("expected a use of an attribute, got {other:?}"),
    }
}

fn runs_to_its_end(debuggee: &mut Debuggee) {
    match debuggee.run(&mut Unreported).expect("the debuggee ran") {
        Running::Exited { status, .. } => assert!(status.success(), "{status}"),
        other => panic!("expected the program to end, got {other:?}"),
    }
}

/// every use left in the program, as `(line, kind)`
fn every_use(debuggee: &mut Debuggee) -> Vec<(u32, AccessKind)> {
    let mut all = Vec::new();
    loop {
        match debuggee.run(&mut Unreported).expect("the debuggee ran") {
            Running::Stopped { stop, .. } => {
                let StopReason::AttributeAccess { accessed, line, .. } = stop.reason else {
                    panic!("expected a use of an attribute, got {:?}", stop.reason)
                };
                all.push((line, accessed.kind));
            }
            Running::Exited { status, .. } => {
                assert!(status.success(), "{status}");
                return all;
            }
            other => panic!("expected a stop or the end, got {other:?}"),
        }
    }
}

/// the lines of a program a comment `# read`, `# write` or `# delete` marks, in
/// the order they are written
fn marked(fixture: &Fixture) -> Vec<(u32, AccessKind)> {
    fixture
        .source()
        .lines()
        .zip(1..)
        .filter_map(|(text, line)| {
            let kind = match text.rsplit_once("# ")?.1 {
                "read" => AccessKind::Read,
                "write" => AccessKind::Write,
                "delete" => AccessKind::Delete,
                _ => return None,
            };
            Some((line, kind))
        })
        .collect()
}

/// a value as text a test can compare
fn shown(value: &Value) -> String {
    match &value.content {
        Content::Int { text, .. } => text.clone(),
        Content::Str { text, .. } => format!("{text:?}"),
        Content::None => "None".to_string(),
        other => format!("<{} {other:?}>", value.kind),
    }
}

fn evaluated(debuggee: &mut Debuggee, stop: &Stop, expression: &str) -> String {
    let frame = FrameId {
        stop: stop.stop,
        depth: 0,
    };
    match debuggee
        .evaluate(frame, expression, Detail::default())
        .expect("the expression was answered")
    {
        Evaluated::Value { value } => shown(&value),
        Evaluated::Raised { error } => panic!("`{expression}` raised {error}"),
    }
}

/// run a program with one breakpoint on it from the entry stop, and check that
/// it stops at every marked line and at nothing else
fn stops_at_exactly_what_is_marked(module: &str, source: &str, declared: &str) {
    let fixture = Fixture::new(module, source);
    let mut debuggee = launch(&fixture.path());
    let bindings = set(
        &mut debuggee,
        vec![using(1, &fixture, declared, WatchAccess::ReadWrite)],
    );
    assert!(
        matches!(bindings[0], Binding::WatchingAttribute { .. }),
        "{bindings:?}"
    );
    assert_eq!(every_use(&mut debuggee), marked(&fixture));
}

const CLASS: &str = "\
class A:
    b = 1


a = A()
print(a.b)  # first
";

#[test]
fn a_read_of_an_attribute_stops_before_it_is_read_and_says_where_the_value_is() {
    let fixture = Fixture::new("attribute_read", CLASS);
    let mut debuggee = launch(&fixture.path());
    let bindings = set(
        &mut debuggee,
        vec![using(1, &fixture, "b = 1", WatchAccess::Read)],
    );
    let Binding::WatchingAttribute {
        names,
        class,
        line,
        access,
        ..
    } = &bindings[0]
    else {
        panic!("{bindings:?}")
    };
    assert_eq!(
        (names.as_slice(), class.as_str(), *line, *access),
        (&["b".to_string()][..], "A", 2, WatchAccess::Read)
    );

    let (_, accessed, line) = next_use(&mut debuggee);
    assert_eq!(line, line_of(CLASS, "# first"));
    assert_eq!(accessed.kind, AccessKind::Read);
    assert_eq!(accessed.name, "b");
    assert_eq!(
        accessed.owner,
        Owner::Instance {
            class: "A".to_string()
        }
    );
    let Found::Class { class, value } = &accessed.found else {
        panic!("{:?}", accessed.found)
    };
    assert_eq!((class.as_str(), shown(value).as_str()), ("A", "1"));
    assert_eq!(accessed.storing, None);
    runs_to_its_end(&mut debuggee);
}

#[test]
fn every_way_python_code_uses_an_attribute_of_the_class_is_one() {
    stops_at_exactly_what_is_marked(
        "attribute_uses",
        "\
class A:
    b = 1


class S(A):
    pass


class Other:
    b = 'not this one'


class Hides(A):
    b = 'its own'


a = A()
A.b  # read
S.b  # read
S().b  # read
a.b = 2  # write
a.b  # read
del a.b  # delete
Other().b
Hides().b
Hides.b
Hides().b = 3
b = 4
print(b, {'b': 1}['b'])
",
        "b = 1",
    );
}

#[test]
fn a_use_inside_a_method_is_seen_in_the_order_it_runs() {
    let fixture = Fixture::new(
        "attribute_methods",
        "\
class A:
    b = 1

    def ask(self):
        return self.b  # third


class S(A):
    def ask(self):
        first = super().b  # first
        kept = super()
        second = kept.b  # second
        return super().ask()


S().ask()
",
    );
    let mut debuggee = launch(&fixture.path());
    set(
        &mut debuggee,
        vec![using(1, &fixture, "b = 1", WatchAccess::Read)],
    );
    let lines: Vec<u32> = every_use(&mut debuggee)
        .into_iter()
        .map(|(line, _)| line)
        .collect();
    let at = |marker| line_of(fixture.source(), marker);
    assert_eq!(lines, [at("# first"), at("# second"), at("# third")]);
}

#[test]
fn a_write_is_held_before_it_is_made_with_what_it_is_about_to_store() {
    let source = "\
class A:
    b = 1


a = A()
a.b = 'new'  # stored
a.b += '!'  # both
print(a.b)
";
    let fixture = Fixture::new("attribute_write", source);
    let mut debuggee = launch(&fixture.path());
    set(
        &mut debuggee,
        vec![using(1, &fixture, "b = 1", WatchAccess::Write)],
    );

    let (stop, accessed, line) = next_use(&mut debuggee);
    assert_eq!(line, line_of(source, "# stored"));
    assert_eq!(accessed.kind, AccessKind::Write);
    assert_eq!(
        accessed.storing.as_deref().map(shown).as_deref(),
        Some("\"new\"")
    );
    assert_eq!(accessed.found.value().map(shown).as_deref(), Some("1"));
    // the program agrees that nothing has been stored
    assert_eq!(evaluated(&mut debuggee, &stop, "a.b"), "1");

    let (stop, accessed, line) = next_use(&mut debuggee);
    assert_eq!(line, line_of(source, "# both"));
    assert_eq!(
        accessed.storing.as_deref().map(shown).as_deref(),
        Some("\"new!\"")
    );
    let Found::Instance { value } = &accessed.found else {
        panic!("{:?}", accessed.found)
    };
    assert_eq!(shown(value), "\"new\"");
    assert_eq!(evaluated(&mut debuggee, &stop, "a.b"), "\"new\"");
    runs_to_its_end(&mut debuggee);
}

#[test]
fn what_decides_a_value_is_named_when_reading_it_would_run_the_program() {
    let source = "\
class A:
    @property
    def b(self):
        raise SystemExit('bpd ran the property')

    c = 1


class Own(A):
    def __getattribute__(self, name):
        if name == 'c':
            return 5
        raise SystemExit('bpd ran __getattribute__')


class Slotted:
    __slots__ = ('d',)

    def __init__(self):
        self.d = 1  # slot


try:
    A().b
except SystemExit:
    pass
Own().c
s = Slotted()
s.d
";
    let fixture = Fixture::new("attribute_deciders", source);
    let mut debuggee = launch(&fixture.path());
    let bindings = set(
        &mut debuggee,
        vec![
            using(1, &fixture, "def b", WatchAccess::Read),
            using(2, &fixture, "c = 1", WatchAccess::Read),
            using(3, &fixture, "# slot", WatchAccess::ReadWrite),
        ],
    );
    assert!(
        bindings
            .iter()
            .all(|binding| matches!(binding, Binding::WatchingAttribute { .. })),
        "{bindings:?}"
    );
    let (_, accessed, _) = next_use(&mut debuggee);
    assert_eq!(
        accessed.found,
        Found::Descriptor {
            class: "A".to_string(),
            kind: "property".to_string()
        }
    );
    let (_, accessed, _) = next_use(&mut debuggee);
    assert_eq!(
        accessed.found,
        Found::Overridden {
            class: "Own".to_string()
        }
    );
    let (_, accessed, _) = next_use(&mut debuggee);
    assert_eq!(
        (accessed.kind, accessed.found),
        (AccessKind::Write, Found::Absent)
    );
    let (_, accessed, _) = next_use(&mut debuggee);
    assert_eq!(accessed.kind, AccessKind::Read);
    assert_eq!(accessed.found.value().map(shown).as_deref(), Some("1"));
    runs_to_its_end(&mut debuggee);
}

#[test]
fn a_field_with_no_value_is_declared_and_its_generated_init_is_seen_writing_it() {
    let source = "\
from dataclasses import dataclass


@dataclass
class Point:
    x: int
    y: int = 0


@dataclass(slots=True)
class Slotted:
    z: int = 0


p = Point(3)
p.x  # read
Slotted(4).z  # slot
";
    let fixture = Fixture::new("attribute_fields", source);
    let mut debuggee = launch(&fixture.path());
    let bindings = set(
        &mut debuggee,
        vec![
            using(1, &fixture, "x: int", WatchAccess::ReadWrite),
            using(2, &fixture, "z: int", WatchAccess::Read),
        ],
    );
    assert!(
        matches!(&bindings[0], Binding::WatchingAttribute { names, .. } if names == &["x"]),
        "{bindings:?}"
    );
    let (stop, accessed, _) = next_use(&mut debuggee);
    assert_eq!(accessed.kind, AccessKind::Write);
    assert_eq!(accessed.storing.as_deref().map(shown).as_deref(), Some("3"));
    let StopReason::AttributeAccess { file, .. } = &stop.reason else {
        unreachable!("`next_use` insists on it")
    };
    assert_eq!(file, "<string>", "a dataclass compiles its `__init__`");
    let (_, accessed, line) = next_use(&mut debuggee);
    assert_eq!(
        (accessed.kind, line),
        (AccessKind::Read, line_of(source, "# read"))
    );
    // `slots=True` makes a second class out of the first
    let (stop, _, line) = next_use(&mut debuggee);
    assert_eq!(line, line_of(source, "# slot"));
    assert!(
        matches!(&stop.reason, StopReason::AttributeAccess { breakpoints, .. } if breakpoints == &[2])
    );
    runs_to_its_end(&mut debuggee);
}

#[test]
fn an_attribute_a_method_gives_its_instance_is_declared_where_it_is_stored() {
    let source = "\
class A:
    def __init__(self, e):
        self.e = e  # declared

    def later(self):
        return lambda: self.e  # closure

    @staticmethod
    def elsewhere(other):
        other.e = 1  # static

    def generic[T](self, value: T) -> T:
        self.g = value  # generic
        return value


class S(A):
    e = 'a class value the instance hides'


s = S(1)
s.later()()
print(s.e)  # last
s.generic(2)
";
    let fixture = Fixture::new("attribute_self", source);
    let mut debuggee = launch(&fixture.path());
    let bindings = set(
        &mut debuggee,
        vec![
            using(1, &fixture, "# declared", WatchAccess::ReadWrite),
            using(2, &fixture, "# generic", WatchAccess::Write),
            using(3, &fixture, "# static", WatchAccess::Write),
        ],
    );
    assert!(
        matches!(&bindings[0], Binding::WatchingAttribute { class, .. } if class == "A"),
        "{bindings:?}"
    );
    assert!(
        matches!(&bindings[1], Binding::WatchingAttribute { names, .. } if names == &["g"]),
        "{bindings:?}"
    );
    assert!(
        matches!(
            &bindings[2],
            Binding::Unbound {
                reason: Unbound::DeclaresNoAttribute { .. }
            }
        ),
        "a static method's first parameter is not the instance: {bindings:?}"
    );
    let at = |marker| line_of(source, marker);
    assert_eq!(
        every_use(&mut debuggee),
        [
            (at("# declared"), AccessKind::Write),
            (at("# closure"), AccessKind::Read),
            (at("# last"), AccessKind::Read),
            (at("# generic"), AccessKind::Write),
        ]
    );
}

#[test]
fn a_line_that_declares_no_attribute_is_refused_and_does_not_move() {
    let source = "\
top = 1  # module


class A:  # class
    # a comment
    b = 1

    def f(self):
        local = self.b  # body
        self.b += 1  # augmented
        return local
";
    let fixture = Fixture::new("attribute_nothing", source);
    let mut debuggee = launch(&fixture.path());
    let markers = [
        "# module",
        "# class",
        "# a comment",
        "# body",
        "# augmented",
    ];
    let bindings = set(
        &mut debuggee,
        markers
            .iter()
            .zip(1..)
            .map(|(marker, id)| using(id, &fixture, marker, WatchAccess::Read))
            .collect(),
    );
    for (marker, binding) in markers.iter().zip(&bindings) {
        let Binding::Unbound { reason } = binding else {
            panic!("{marker}: {binding:?}")
        };
        assert_eq!(
            reason,
            &Unbound::DeclaresNoAttribute {
                file: fixture.path(),
                line: line_of(source, marker)
            }
        );
    }
    runs_to_its_end(&mut debuggee);
}

#[test]
fn several_names_on_one_line_and_mangled_names_are_all_watched() {
    let source = "\
class A:
    x = y = 1
    __private = 2

    def ask(self):
        return self.__private  # mangled


a = A()
a.y  # second
a.ask()
a._A__private  # spelled
";
    let fixture = Fixture::new("attribute_names", source);
    let mut debuggee = launch(&fixture.path());
    let bindings = set(
        &mut debuggee,
        vec![
            using(1, &fixture, "x = y", WatchAccess::Read),
            using(2, &fixture, "__private = 2", WatchAccess::Read),
        ],
    );
    assert!(
        matches!(&bindings[0], Binding::WatchingAttribute { names, .. } if names == &["x", "y"]),
        "{bindings:?}"
    );
    assert!(
        matches!(&bindings[1], Binding::WatchingAttribute { names, .. } if names == &["_A__private"]),
        "{bindings:?}"
    );
    let lines: Vec<u32> = every_use(&mut debuggee)
        .into_iter()
        .map(|(line, _)| line)
        .collect();
    let at = |marker| line_of(source, marker);
    assert_eq!(lines, [at("# second"), at("# mangled"), at("# spelled")]);
}

#[test]
fn a_condition_a_count_and_a_log_message_mean_what_they_mean_on_a_line() {
    let source = "\
class A:
    b = 1


a = A()
for i in range(6):
    a.b
";
    let fixture = Fixture::new("attribute_plans", source);
    let mut debuggee = launch(&fixture.path());
    let every = HitCondition::Every {
        count: std::num::NonZeroU32::new(2).expect("two is not zero"),
    };
    set(
        &mut debuggee,
        vec![
            using(1, &fixture, "b = 1", WatchAccess::Read)
                .when("i > 1")
                .counting(every),
            using(2, &fixture, "b = 1", WatchAccess::Read).logging("i is {i}"),
        ],
    );
    let mut logged = Logs::default();
    let mut seen = Vec::new();
    loop {
        match debuggee.run(&mut logged).expect("the debuggee ran") {
            Running::Stopped { stop, .. } => {
                assert!(
                    matches!(&stop.reason, StopReason::AttributeAccess { breakpoints, .. } if breakpoints == &[1]),
                    "{:?}",
                    stop.reason
                );
                seen.push(evaluated(&mut debuggee, &stop, "i"));
            }
            Running::Exited { .. } => break,
            other => panic!("{other:?}"),
        }
    }
    assert_eq!(seen, ["3", "5"]);
    let messages: Vec<&str> = logged
        .records
        .iter()
        .map(|record| record.message.as_str())
        .collect();
    assert_eq!(
        messages,
        ["i is 0", "i is 1", "i is 2", "i is 3", "i is 4", "i is 5"]
    );
}

#[test]
fn a_condition_that_raises_stops_and_one_that_waits_is_armed_by_the_other() {
    let source = "\
class A:
    b = 1
    c = 2


a = A()
a.c  # too early
a.b
a.c  # armed
";
    let fixture = Fixture::new("attribute_sequence", source);
    let mut debuggee = launch(&fixture.path());
    set(
        &mut debuggee,
        vec![
            using(1, &fixture, "b = 1", WatchAccess::Read).suspending(Suspend::None),
            using(2, &fixture, "c = 2", WatchAccess::Read)
                .after(1)
                .when("missing"),
        ],
    );
    match debuggee.run(&mut Unreported).expect("the debuggee ran") {
        Running::Stopped { stop, .. } => {
            let StopReason::EvaluationFailed {
                breakpoint, line, ..
            } = stop.reason
            else {
                panic!("{:?}", stop.reason)
            };
            assert_eq!((breakpoint, line), (2, line_of(source, "# armed")));
        }
        other => panic!("{other:?}"),
    }
    runs_to_its_end(&mut debuggee);
}

const RUNNING: &str = "\
import threading


class A:
    b = 1


def numbers(a):
    yield 0
    yield a.b  # generator


def other(a, go, done):
    go.wait()
    a.b  # thread
    done.set()


def main():
    a = A()
    suspended = numbers(a)
    next(suspended)
    go, done = threading.Event(), threading.Event()
    threading.Thread(target=other, args=(a, go, done)).start()
    for i in range(3):
        a.b if i else None  # loop
    set_here = 1
    next(suspended)
    go.set()
    done.wait()
    a.b  # after


main()
";

#[test]
fn code_already_running_when_the_breakpoint_is_set_is_watched() {
    let fixture = Fixture::new("attribute_running", RUNNING);
    let mut debuggee = launch(&fixture.path());
    set(
        &mut debuggee,
        vec![SourceBreakpoint::at(
            9,
            fixture.path(),
            line_of(RUNNING, "set_here"),
        )],
    );
    debuggee.run(&mut Unreported).expect("the debuggee ran");
    set(
        &mut debuggee,
        vec![using(1, &fixture, "b = 1", WatchAccess::Read)],
    );
    let lines: Vec<u32> = every_use(&mut debuggee)
        .into_iter()
        .map(|(line, _)| line)
        .collect();
    let at = |marker| line_of(RUNNING, marker);
    assert_eq!(lines, [at("# generator"), at("# thread"), at("# after")]);
}

/// lines whose first instruction is the use, which is the instruction cpython
/// keeps beside the line's own while the line is being reported
const BEGINS_WITH_THE_USE: &str = "\
class A:
    b = 1


def ask(a):
    one = 1
    got = (
        a
        .b
        .real
    )
    a.b = got + one
    return (
        a
        .b
    )


a = A()
print(ask(a), ask(a))
";

/// run to the line that begins with a use, `how` it is reached, watch the
/// attribute from there, and check the use on that line is the first one seen
fn watched_from_the_line_it_is_on(module: &str, reach: impl FnOnce(&mut Debuggee, &Fixture)) {
    let fixture = Fixture::new(module, BEGINS_WITH_THE_USE);
    let mut debuggee = launch(&fixture.path());
    reach(&mut debuggee, &fixture);
    let first = line_of(BEGINS_WITH_THE_USE, ".real") - 1;
    set(
        &mut debuggee,
        vec![using(1, &fixture, "b = 1", WatchAccess::ReadWrite)],
    );
    let one_call = [
        (first, AccessKind::Read),
        (first + 3, AccessKind::Write),
        (first + 6, AccessKind::Read),
    ];
    assert_eq!(every_use(&mut debuggee), one_call.repeat(2));
}

#[test]
fn a_use_that_begins_a_line_is_seen_beside_a_breakpoint_on_another_line() {
    // the breakpoint on a line is what has the function's lines reported, and a
    // line nothing is on is one cpython is told to forget
    let fixture = Fixture::new("attribute_begins_beside", BEGINS_WITH_THE_USE);
    let mut debuggee = launch(&fixture.path());
    let first = line_of(BEGINS_WITH_THE_USE, ".real") - 1;
    set(
        &mut debuggee,
        vec![
            using(1, &fixture, "b = 1", WatchAccess::ReadWrite),
            SourceBreakpoint::at(9, fixture.path(), line_of(BEGINS_WITH_THE_USE, "one = 1"))
                .when("False"),
        ],
    );
    let one_call = [
        (first, AccessKind::Read),
        (first + 3, AccessKind::Write),
        (first + 6, AccessKind::Read),
    ];
    assert_eq!(every_use(&mut debuggee), one_call.repeat(2));
}

#[test]
fn a_use_that_begins_the_line_a_breakpoint_holds_is_seen_when_it_is_watched_from_there() {
    watched_from_the_line_it_is_on("attribute_begins_breakpoint", |debuggee, fixture| {
        let line = line_of(BEGINS_WITH_THE_USE, ".real") - 1;
        let bindings = set(
            debuggee,
            vec![SourceBreakpoint::at(9, fixture.path(), line)],
        );
        assert!(
            matches!(bindings[0], Binding::Bound { line: at, .. } if at == line),
            "{bindings:?}"
        );
        match debuggee.run(&mut Unreported).expect("the debuggee ran") {
            Running::Stopped { stop, .. } => assert!(
                matches!(stop.reason, StopReason::Breakpoint { line: at, .. } if at == line),
                "{:?}",
                stop.reason
            ),
            other => panic!("expected the breakpoint, got {other:?}"),
        }
    });
}

#[test]
fn a_use_that_begins_the_line_a_step_landed_on_is_seen_when_it_is_watched_from_there() {
    watched_from_the_line_it_is_on("attribute_begins_step", |debuggee, fixture| {
        set(
            debuggee,
            vec![SourceBreakpoint::at(
                9,
                fixture.path(),
                line_of(BEGINS_WITH_THE_USE, "one = 1"),
            )],
        );
        debuggee.run(&mut Unreported).expect("the debuggee ran");
        let wanted = line_of(BEGINS_WITH_THE_USE, ".real") - 1;
        loop {
            debuggee
                .the_step(StepKind::Over)
                .expect("the step was taken");
            match debuggee.wait(&mut Unreported).expect("the debuggee ran") {
                Running::Stopped { stop, .. } => {
                    let StopReason::Stepped { line, .. } = stop.reason else {
                        panic!("expected the step to land, got {:?}", stop.reason)
                    };
                    assert!(line <= wanted, "the step went past line {wanted}");
                    if line == wanted {
                        break;
                    }
                }
                other => panic!("expected the step to land, got {other:?}"),
            }
        }
    });
}

#[test]
fn a_breakpoint_set_before_its_module_is_imported_binds_when_it_is() {
    let source = "\
import declares

a = declares.A()
a.b  # used
";
    let fixture = Fixture::new("attribute_import", source);
    let module = fixture.sibling("declares", "class A:\n    b = 1\n\n    c = b\n");
    let mut debuggee = launch(&fixture.path());
    let resolved = set(
        &mut debuggee,
        vec![SourceBreakpoint::at(1, &module, 2).accessing(WatchAccess::Read)],
    );
    assert!(
        matches!(
            &resolved[0],
            Binding::Unbound {
                reason: Unbound::NotLoaded { .. }
            }
        ),
        "{resolved:?}"
    );
    match debuggee.run(&mut Unreported).expect("the debuggee ran") {
        Running::Stopped { stop, rebound } => {
            assert!(
                rebound
                    .iter()
                    .any(|one| matches!(one.binding, Binding::WatchingAttribute { .. })),
                "{rebound:?}"
            );
            let StopReason::AttributeAccess { accessed, line, .. } = &stop.reason else {
                panic!("{:?}", stop.reason)
            };
            assert_eq!(*line, line_of(source, "# used"));
            assert_eq!(
                accessed.owner,
                Owner::Instance {
                    class: "declares.A".to_string()
                }
            );
        }
        other => panic!("{other:?}"),
    }
    runs_to_its_end(&mut debuggee);
}

#[test]
fn a_class_of_the_same_name_is_another_class_and_one_that_lies_about_its_module_is_not() {
    let source = "\
import twin


def one():
    class A:
        b = 'local'
    return A


if True:
    class A:
        b = 1  # declared
    first = A

    class A:
        b = 2


class Moved:
    c = 1


Moved.__module__ = 'twin'
first().b  # used
A().b
one()().b
twin.A().b
Moved().c  # moved
";
    let fixture = Fixture::new("attribute_twins", source);
    // a class of the same name at the same line. the module has no `Moved`, which
    // is what says that the one claiming to be in it was written here
    let padding = "\n".repeat(line_of(source, "# declared") as usize - 2);
    fixture.sibling("twin", &format!("{padding}class A:\n    b = 3\n"));
    let mut debuggee = launch(&fixture.path());
    set(
        &mut debuggee,
        vec![
            using(1, &fixture, "# declared", WatchAccess::Read),
            using(2, &fixture, "c = 1", WatchAccess::Read),
        ],
    );
    let lines: Vec<u32> = every_use(&mut debuggee)
        .into_iter()
        .map(|(line, _)| line)
        .collect();
    let at = |marker| line_of(source, marker);
    assert_eq!(lines, [at("# used"), at("# moved")]);
}

#[test]
fn a_step_over_a_use_stops_at_it_and_a_step_after_it_lands_as_any_other() {
    let source = "\
class A:
    b = 1


def ask(a):
    return a.b  # used


a = A()
before = 1  # start
ask(a)  # call
end = 1  # end
";
    let fixture = Fixture::new("attribute_steps", source);
    let mut debuggee = launch(&fixture.path());
    set(
        &mut debuggee,
        vec![
            using(1, &fixture, "b = 1", WatchAccess::Read),
            SourceBreakpoint::at(2, fixture.path(), line_of(source, "# start")),
        ],
    );
    debuggee.run(&mut Unreported).expect("the debuggee ran");
    let mut step = |kind| {
        debuggee.the_step(kind).expect("the step was taken");
        match debuggee.wait(&mut Unreported).expect("the debuggee ran") {
            Running::Stopped { stop, .. } => stop.reason,
            other => panic!("{other:?}"),
        }
    };
    let at = |marker| line_of(source, marker);
    assert!(
        matches!(step(StepKind::Over), StopReason::Stepped { line, .. } if line == at("# call"))
    );
    assert!(
        matches!(step(StepKind::Over), StopReason::AttributeAccess { line, .. } if line == at("# used"))
    );
    assert!(
        matches!(step(StepKind::Out), StopReason::Stepped { line, .. } if line == at("# call"))
    );
    assert!(
        matches!(step(StepKind::Over), StopReason::Stepped { line, .. } if line == at("# end"))
    );
}

#[test]
fn a_data_breakpoint_set_beside_one_still_lands_on_the_write_it_saw() {
    // the attribute breakpoint has cpython forget every instruction of `loop`
    // that uses nothing it watches, and a data breakpoint's landing is one of
    // those instructions
    let source = "\
class A:
    b = 1


box = {'k': 0}


def loop(a):
    for i in range(4):
        a.b  # used
        box['k'] = i  # stored


loop(A())
";
    let fixture = Fixture::new("attribute_and_data", source);
    let mut debuggee = launch(&fixture.path());
    let attribute = using(1, &fixture, "b = 1", WatchAccess::Read);
    set(&mut debuggee, vec![attribute]);
    next_use(&mut debuggee);
    let (stop, ..) = next_use(&mut debuggee);

    let watched = debuggee
        .data_breakpoint_info(
            FrameId {
                stop: stop.stop,
                depth: 0,
            },
            Target::Expression {
                expression: "box['k']".to_string(),
            },
        )
        .expect("the place was answered");
    let Watchable::Place { place } = watched else {
        panic!("{watched:?}")
    };
    debuggee
        .set_data_breakpoints(vec![DataBreakpoint::on(1, place.id)])
        .expect("the data breakpoint was answered");
    match debuggee.run(&mut Unreported).expect("the debuggee ran") {
        Running::Stopped { stop, .. } => {
            let StopReason::DataBreakpoint { writes, .. } = &stop.reason else {
                panic!("{:?}", stop.reason)
            };
            assert_eq!(writes.len(), 1);
            assert_eq!(writes[0].line, line_of(source, "# stored"));
            assert_eq!(evaluated(&mut debuggee, &stop, "i"), "1");
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_use_that_begins_the_line_a_write_landed_on_is_seen_when_it_is_watched_from_there() {
    // the breakpoint in `take` is what has its lines reported, so the write
    // lands in the line event of the line after it, which begins with a use
    let source = "\
class A:
    b = 1


box = {'k': A()}


def take():
    held = box  # held
    return (
        held.pop('k')
        .b
    )


take()
";
    let fixture = Fixture::new("attribute_begins_landing", source);
    let mut debuggee = launch(&fixture.path());
    set(
        &mut debuggee,
        vec![SourceBreakpoint::at(
            9,
            fixture.path(),
            line_of(source, "# held"),
        )],
    );
    let held = match debuggee.run(&mut Unreported).expect("the debuggee ran") {
        Running::Stopped { stop, .. } => stop,
        other => panic!("{other:?}"),
    };
    let watched = debuggee
        .data_breakpoint_info(
            FrameId {
                stop: held.stop,
                depth: 0,
            },
            Target::Expression {
                expression: "box['k']".to_string(),
            },
        )
        .expect("the place was answered");
    let Watchable::Place { place } = watched else {
        panic!("{watched:?}")
    };
    debuggee
        .set_data_breakpoints(vec![DataBreakpoint::on(1, place.id)])
        .expect("the data breakpoint was answered");
    match debuggee.run(&mut Unreported).expect("the debuggee ran") {
        Running::Stopped { stop, .. } => assert!(
            matches!(stop.reason, StopReason::DataBreakpoint { .. }),
            "{:?}",
            stop.reason
        ),
        other => panic!("{other:?}"),
    }
    set(
        &mut debuggee,
        vec![using(1, &fixture, "b = 1", WatchAccess::Read)],
    );
    assert_eq!(
        every_use(&mut debuggee),
        [(line_of(source, "        .b"), AccessKind::Read)]
    );
}

#[test]
fn taking_the_breakpoint_off_lets_the_program_use_the_attribute() {
    let source = "\
class A:
    b = 1


a = A()
for _ in range(3):
    a.b
";
    let fixture = Fixture::new("attribute_cleared", source);
    let mut debuggee = launch(&fixture.path());
    set(
        &mut debuggee,
        vec![using(1, &fixture, "b = 1", WatchAccess::Read)],
    );
    next_use(&mut debuggee);
    set(&mut debuggee, Vec::new());
    runs_to_its_end(&mut debuggee);
}

/// a `.by` whose class is lower down in the python generated from it
const BY: &str = "\
class A:
    b: int = 1  # declared


print(A().b)  # used
";

const BY_GENERATED: &str = "\
import sys


class A:
    b: int = 1


print(A().b)
";

fn by_build() -> Build {
    let table = [
        None,
        None,
        None,
        Some(0),
        Some(1),
        Some(2),
        Some(3),
        Some(4),
    ];
    Build::pair(BY, BY_GENERATED, &table)
}

/// set one on the `.by`'s declaration at entry, and run on to the read
fn stops_at_the_read_in(build: &Build, mut debuggee: Debuggee) {
    set(
        &mut debuggee,
        vec![
            SourceBreakpoint::at(1, &build.source, line_of(BY, "# declared"))
                .accessing(WatchAccess::Read),
        ],
    );
    let (stop, accessed, line) = next_use(&mut debuggee);
    assert_eq!(accessed.name, "b");
    assert_eq!(line, line_of(BY, "# used"));
    let StopReason::AttributeAccess { file, .. } = &stop.reason else {
        unreachable!("`next_use` insists on it")
    };
    assert_eq!(Path::new(file), build.source);
}

#[test]
fn a_by_files_declaration_is_watched_in_a_module_by_run_runs() {
    let build = by_build();
    let debuggee = launch_with(&build.runner(), &build.arguments());
    stops_at_the_read_in(&build, debuggee);
}

#[test]
fn a_by_files_declaration_is_watched_in_the_generated_python_running_as_itself() {
    let build = by_build();
    let debuggee = launch(&build.generated);
    stops_at_the_read_in(&build, debuggee);
}

#[test]
fn a_class_no_class_statement_of_the_line_made_is_another_class() {
    let source = "\
import types


class A:
    b = 1  # declared


first = A
first().b  # used
A = type('A', (), {'b': 2})
A().b
exec('class A:\\n    b = 3')
A().b


class M:
    c = 1

    def m(self):
        pass


other = types.ModuleType('other')
exec('class M:\\n    c = 2\\n', other.__dict__)
M.__module__ = other.M.__module__ = 'nowhere'
M().c  # moved
other.M().c
M().c  # again
";
    let fixture = Fixture::new("attribute_made", source);
    let mut debuggee = launch(&fixture.path());
    set(
        &mut debuggee,
        vec![
            using(1, &fixture, "# declared", WatchAccess::Read),
            using(2, &fixture, "c = 1", WatchAccess::Read),
        ],
    );
    let lines: Vec<u32> = every_use(&mut debuggee)
        .into_iter()
        .map(|(line, _)| line)
        .collect();
    let at = |marker| line_of(source, marker);
    assert_eq!(lines, [at("# used"), at("# moved"), at("# again")]);
}

#[test]
fn what_binding_reads_through_is_taken_while_the_thread_is_held_for_the_request() {
    // binding it later is done from the event that loads the file, and the
    // program may be half way through importing `dis` itself by then
    let fixture = Fixture::new("attribute_prepared", "import sys\n\n\nend = 1  # held\n");
    let mut debuggee = launch(&fixture.path());
    let held = SourceBreakpoint::at(1, fixture.path(), line_of(fixture.source(), "# held"));
    set(&mut debuggee, vec![held.clone()]);
    let stop = match debuggee.run(&mut Unreported).expect("the debuggee ran") {
        Running::Stopped { stop, .. } => stop,
        other => panic!("{other:?}"),
    };
    let taken = |debuggee: &mut Debuggee| {
        let frame = FrameId {
            stop: stop.stop,
            depth: 0,
        };
        let answer = debuggee
            .evaluate(frame, "int('dis' in sys.modules)", Detail::default())
            .expect("the expression was answered");
        match answer {
            Evaluated::Value { value } => shown(&value),
            Evaluated::Raised { error } => panic!("{error}"),
        }
    };
    assert_eq!(taken(&mut debuggee), "0", "or this proves nothing");
    let elsewhere = fixture.sibling("not_loaded", "class A:\n    b = 1\n");
    let bindings = set(
        &mut debuggee,
        vec![
            held,
            SourceBreakpoint::at(2, elsewhere, 2).accessing(WatchAccess::Read),
        ],
    );
    assert!(
        matches!(
            &bindings[1],
            Binding::Unbound {
                reason: Unbound::NotLoaded { .. }
            }
        ),
        "{bindings:?}"
    );
    assert_eq!(taken(&mut debuggee), "1");
}
