//! data breakpoints: a place that is written stops the thread that wrote it
//!
//! every test here runs a real interpreter and asserts on what it really did.
//! the program's own state is the witness: what a write is reported to have
//! changed is checked against the values the program goes on to hold, and
//! where the thread is held is checked against the stack it is held with

use std::ffi::OsString;

use bpd_core::{
    Binding, Change, Content, DataBreakpoint, FrameId, Held, HitCondition, Holder, Hop, Running,
    Scope, SourceBreakpoint, Stop, StopReason, Target, Unbound, Unwatchable, WatchAccess,
    Watchable, Write,
};
use bpd_engine::{Debuggee, Launched};
use bpd_test::debuggee::{Fixture, line_of};
use bpd_test::reporting::Unreported;

fn launch(program: &std::path::Path) -> Debuggee {
    let args: &[OsString] = &[];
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

/// run to the line holding `marker`, take the breakpoint off, and say which
/// stop holds the thread there
fn held_at(debuggee: &mut Debuggee, fixture: &Fixture, marker: &str) -> u64 {
    let line = line_of(fixture.source(), marker);
    let resolved = debuggee
        .set_breakpoints(vec![SourceBreakpoint::at(900, fixture.path(), line)])
        .expect("the breakpoint request was answered");
    assert!(
        matches!(resolved[0].binding, Binding::Bound { .. }),
        "{resolved:?}"
    );
    let stop = match debuggee.run(&mut Unreported).expect("the debuggee ran") {
        Running::Stopped { stop, .. } => stop.stop,
        other => panic!("expected the breakpoint on line {line}, got {other:?}"),
    };
    debuggee
        .set_breakpoints(Vec::new())
        .expect("the breakpoint set was cleared");
    stop
}

/// the place a target names, or a panic saying what was refused
fn place(debuggee: &mut Debuggee, stop: u64, target: Target) -> bpd_core::watch::Place {
    let asked = format!("{target:?}");
    match debuggee
        .data_breakpoint_info(FrameId { stop, depth: 0 }, target)
        .expect("the question was answered")
    {
        Watchable::Place { place } => place,
        Watchable::Refused { reason } => panic!("{asked} was refused: {reason}"),
    }
}

/// why a target is refused, or a panic saying what it named instead
fn refused(debuggee: &mut Debuggee, stop: u64, target: Target) -> Unwatchable {
    let asked = format!("{target:?}");
    match debuggee
        .data_breakpoint_info(FrameId { stop, depth: 0 }, target)
        .expect("the question was answered")
    {
        Watchable::Refused { reason } => reason,
        Watchable::Place { place } => panic!("{asked} was watchable, as {place}"),
    }
}

fn expression(text: &str) -> Target {
    Target::Expression {
        expression: text.to_string(),
    }
}

/// set one data breakpoint and insist it is watching
fn watch(debuggee: &mut Debuggee, breakpoint: DataBreakpoint) {
    let resolved = debuggee
        .set_data_breakpoints(vec![breakpoint])
        .expect("the data breakpoints were answered");
    assert!(
        matches!(resolved[0].binding, Binding::Watching { .. }),
        "{resolved:?}"
    );
}

/// run on to the next stop, which has to be a data breakpoint's
fn written(debuggee: &mut Debuggee) -> (Stop, Vec<u32>, Vec<Write>, u32) {
    match debuggee.run(&mut Unreported).expect("the debuggee ran") {
        Running::Stopped { stop, .. } => {
            let StopReason::DataBreakpoint {
                breakpoints,
                writes,
                line,
                ..
            } = stop.reason.clone()
            else {
                panic!("expected a data breakpoint, got {:?}", stop.reason)
            };
            (stop, breakpoints, writes, line)
        }
        other => panic!("expected a data breakpoint, got {other:?}"),
    }
}

/// what a key held, as text a test can compare
fn shown(held: &Held) -> String {
    match held {
        Held::Absent => "<absent>".to_string(),
        Held::Value { value } => match &value.content {
            Content::Int { text, .. } => text.clone(),
            Content::Str { text, .. } => format!("{text:?}"),
            Content::None => "None".to_string(),
            other => format!("<{} {other:?}>", value.kind),
        },
    }
}

/// the function the held thread is in, from its stack
fn function_held_in(debuggee: &mut Debuggee, stop: u64) -> String {
    debuggee
        .stack(stop, Some(1))
        .expect("the stack was answered")
        .frames[0]
        .name()
        .to_string()
}

fn exits(debuggee: &mut Debuggee) {
    match debuggee.run(&mut Unreported).expect("the debuggee ran") {
        Running::Exited { status, .. } => assert!(status.success(), "{status}"),
        other => panic!("expected the program to finish, got {other:?}"),
    }
}

const GLOBALS: &str = r"
counter = 0


def bump():
    global counter
    counter = counter + 1  # writes counter
    return counter  # the next instruction


start = 1  # held here
bump()
bump()
";

#[test]
fn a_global_written_holds_the_thread_that_wrote_it_after_the_write() {
    let fixture = Fixture::new("globals", GLOBALS);
    let mut debuggee = launch(&fixture.path());
    let stop = held_at(&mut debuggee, &fixture, "# held here");

    let place = place(
        &mut debuggee,
        stop,
        Target::Variable {
            scope: Scope::Global,
            name: "counter".to_string(),
            path: Vec::new(),
        },
    );
    assert_eq!(place.key, "counter");
    assert_eq!(
        place.holder,
        Holder::Module {
            name: "__main__".to_string()
        }
    );
    watch(&mut debuggee, DataBreakpoint::on(1, place.id.clone()));

    let wrote = line_of(GLOBALS, "# writes counter");
    for (before, after) in [("0", "1"), ("1", "2")] {
        let (stop, breakpoints, writes, line) = written(&mut debuggee);
        assert_eq!(breakpoints, [1]);
        assert_eq!(writes.len(), 1, "{writes:?}");
        let write = &writes[0];
        assert_eq!(write.change, Change::Modified);
        assert_eq!(
            (shown(&write.before), shown(&write.after)),
            (before.to_string(), after.to_string())
        );
        assert_eq!((write.line, write.function.as_str()), (wrote, "bump"));
        assert_eq!(write.place, place);
        // held in the frame that wrote, at the instruction after the store —
        // the store is the last of its line, so that is the next line's first
        assert_eq!(line, line_of(GLOBALS, "# the next instruction"));
        assert_eq!(function_held_in(&mut debuggee, stop.stop), "bump");

        // and the program holds what the write said it did
        let read = debuggee
            .evaluate(
                FrameId {
                    stop: stop.stop,
                    depth: 0,
                },
                "counter",
                bpd_core::Detail::default(),
            )
            .expect("the evaluation was answered");
        let bpd_core::Evaluated::Value { value } = read else {
            panic!("reading `counter` raised: {read:?}")
        };
        assert_eq!(
            shown(&Held::Value {
                value: Box::new(value)
            }),
            after
        );
    }
    exits(&mut debuggee);
}

const ATTRIBUTES: &str = r#"
import pathlib


class Point:
    def __init__(self):
        self.x = -1
        self.y = 0


def run(point):
    seen = 0
    for i in range(300):
        point.x = i  # stores x
        seen += point.x
    return seen


point = Point()
start = 1  # held here
total = run(point)
pathlib.Path(__file__).with_name("total").write_text(
    f"{total} {sorted(vars(point).items())}"
)
"#;

#[test]
fn every_store_through_a_specialised_store_attr_is_seen_and_the_program_reads_what_it_wrote() {
    let fixture = Fixture::new("attributes", ATTRIBUTES);
    let mut debuggee = launch(&fixture.path());
    let stop = held_at(&mut debuggee, &fixture, "# held here");

    // the object keeps its attributes inline until something asks for its
    // dict, and asking for the place is what does
    let place = place(&mut debuggee, stop, expression("point.x"));
    assert!(
        matches!(place.holder, Holder::Instance { ref class, .. } if class == "Point"),
        "{place:?}"
    );
    // the 200th store is long after `STORE_ATTR` has specialised for this
    // object, so seeing it at all is seeing the specialised path
    watch(
        &mut debuggee,
        DataBreakpoint::on(7, place.id).hitting(HitCondition::Exactly {
            count: std::num::NonZeroU32::new(200).expect("not zero"),
        }),
    );

    let (_, breakpoints, writes, _) = written(&mut debuggee);
    assert_eq!(breakpoints, [7]);
    assert_eq!(
        (shown(&writes[0].before), shown(&writes[0].after)),
        ("198".to_string(), "199".to_string()),
        "the 200th write stores 199 over 198: {writes:?}"
    );
    exits(&mut debuggee);

    // what the program read is what it would have read without bpd, and its
    // dict holds what it would have held
    let expected: i64 = (0..300).sum();
    assert_eq!(
        std::fs::read_to_string(fixture.directory().join("total")).expect("the program wrote it"),
        format!("{expected} [('x', 299), ('y', 0)]")
    );
}

const MAPPINGS: &str = r#"
settings = {"other": 1}


class Config:
    level = 0


def change():
    settings["mode"] = "a"  # adds first
    settings["mode"] = "b"  # modifies
    same = settings["mode"]
    settings["mode"] = same  # the same object again
    del settings["mode"]  # deletes
    settings["mode"] = "c"  # adds again
    settings.clear()  # clears
    settings.update({"mode": "d"})  # copied into an empty dict
    Config.level = 3  # a class attribute


start = 1  # held here
change()
"#;

#[test]
fn each_kind_of_write_to_one_key_is_reported_as_what_it_did() {
    let fixture = Fixture::new("mappings", MAPPINGS);
    let mut debuggee = launch(&fixture.path());
    let stop = held_at(&mut debuggee, &fixture, "# held here");

    let entry = place(&mut debuggee, stop, expression(r#"settings["mode"]"#));
    assert!(matches!(entry.holder, Holder::Dict { ref kind, .. } if kind == "dict"));
    let class = place(&mut debuggee, stop, expression("Config.level"));
    assert_eq!(
        class.holder,
        Holder::Class {
            class: "Config".to_string()
        }
    );
    // asking twice is one place
    assert_eq!(
        place(&mut debuggee, stop, expression("settings['mode']")).id,
        entry.id
    );
    let resolved = debuggee
        .set_data_breakpoints(vec![
            DataBreakpoint::on(1, entry.id),
            DataBreakpoint::on(2, class.id),
        ])
        .expect("the data breakpoints were answered");
    assert!(
        resolved
            .iter()
            .all(|one| matches!(one.binding, Binding::Watching { .. })),
        "{resolved:?}"
    );

    let mut seen = Vec::new();
    for _ in 0..7 {
        let (_, breakpoints, writes, _) = written(&mut debuggee);
        assert_eq!(writes.len(), 1, "{writes:?}");
        let write = &writes[0];
        seen.push((
            breakpoints[0],
            write.change,
            shown(&write.before),
            shown(&write.after),
            write.line,
        ));
    }
    let line = |marker| line_of(MAPPINGS, marker);
    assert_eq!(
        seen,
        [
            (
                1,
                Change::Added,
                "<absent>".into(),
                "\"a\"".into(),
                line("# adds first")
            ),
            (
                1,
                Change::Modified,
                "\"a\"".into(),
                "\"b\"".into(),
                line("# modifies")
            ),
            (
                1,
                Change::Deleted,
                "\"b\"".into(),
                "<absent>".into(),
                line("# deletes")
            ),
            (
                1,
                Change::Added,
                "<absent>".into(),
                "\"c\"".into(),
                line("# adds again")
            ),
            (
                1,
                Change::Cleared,
                "\"c\"".into(),
                "<absent>".into(),
                line("# clears")
            ),
            (
                1,
                Change::Cloned,
                "<absent>".into(),
                "\"d\"".into(),
                line("# copied into an empty dict")
            ),
            (
                2,
                Change::Modified,
                "0".into(),
                "3".into(),
                line("# a class attribute")
            ),
        ],
        "storing the object the key already holds is not a write"
    );
    exits(&mut debuggee);
}

const DEATH: &str = r"
import gc


class Holder:
    pass


def make():
    holder = Holder()
    holder.value = 1
    return holder


holder = make()
start = 1  # held here
del holder
gc.collect()
after = 2  # after the death
";

#[test]
fn a_watched_dict_that_is_freed_is_said_to_be_gone_without_being_asked() {
    let fixture = Fixture::new("death", DEATH);
    let mut debuggee = launch(&fixture.path());
    let stop = held_at(&mut debuggee, &fixture, "# held here");

    let place = place(&mut debuggee, stop, expression("holder.value"));
    watch(&mut debuggee, DataBreakpoint::on(4, place.id.clone()));
    debuggee
        .set_breakpoints(vec![SourceBreakpoint::at(
            5,
            fixture.path(),
            line_of(DEATH, "# after the death"),
        )])
        .expect("the breakpoint was answered");

    let Running::Stopped { stop, rebound } = debuggee.run(&mut Unreported).expect("it ran") else {
        panic!("expected the breakpoint after the death")
    };
    assert!(
        matches!(stop.reason, StopReason::Breakpoint { .. }),
        "{:?}",
        stop.reason
    );
    let freed: Vec<_> = rebound.iter().filter(|one| one.id == 4).collect();
    assert_eq!(freed.len(), 1, "{rebound:?}");
    assert!(freed[0].is_of_a_watch());
    let Binding::Unbound {
        reason: Unbound::PlaceFreed { place: gone },
    } = &freed[0].binding
    else {
        panic!("expected the place to be freed: {:?}", freed[0])
    };
    assert_eq!(gone, &place);

    // and a set that names it again is told the same, rather than that the
    // place never existed
    let resolved = debuggee
        .set_data_breakpoints(vec![DataBreakpoint::on(4, place.id)])
        .expect("the set was answered");
    assert!(
        matches!(
            resolved[0].binding,
            Binding::Unbound {
                reason: Unbound::PlaceFreed { .. }
            }
        ),
        "{resolved:?}"
    );
    exits(&mut debuggee);
}

const REFUSALS: &str = r#"
class Slotted:
    __slots__ = ("x",)

    def __init__(self):
        self.x = 1


class WithProperty:
    @property
    def size(self):
        return 1


class Config:
    level = 0


items = [1, 2]
table = {1: "one", "name": "two"}
slotted = Slotted()
shaped = WithProperty()


def function(argument):
    local = argument
    start = 1  # held in a function
    return local


function(5)
"#;

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "it is every refusal against one held frame, each with its exact \
              text. split up, each part would launch the program again"
)]
fn what_cannot_be_watched_is_refused_with_what_stands_in_the_way() {
    let fixture = Fixture::new("refusals", REFUSALS);
    let mut debuggee = launch(&fixture.path());
    let stop = held_at(&mut debuggee, &fixture, "# held in a function");

    let local = refused(
        &mut debuggee,
        stop,
        Target::Variable {
            scope: Scope::Local,
            name: "local".to_string(),
            path: Vec::new(),
        },
    );
    assert_eq!(
        local.to_string(),
        "`local` is a local variable of a function, and since PEP 667 a function's \
         locals are slots of its frame rather than keys of a dict — cpython can \
         watch a dict and nothing else. watch a global, an attribute or a dict \
         entry instead"
    );
    // the same answer for the name written bare
    assert_eq!(refused(&mut debuggee, stop, expression("local")), local);

    assert_eq!(
        refused(&mut debuggee, stop, expression("slotted.x")),
        Unwatchable::Descriptor {
            class: "Slotted".to_string(),
            name: "x".to_string(),
            kind: "member_descriptor".to_string(),
        }
    );
    assert_eq!(
        refused(&mut debuggee, stop, expression("slotted.other")),
        Unwatchable::NoInstanceDict {
            class: "Slotted".to_string(),
            name: "other".to_string(),
        }
    );
    let property = refused(&mut debuggee, stop, expression("shaped.size"));
    assert_eq!(
        property.to_string(),
        "`size` is a `property` of class `WithProperty`, and a write to it \
         calls that descriptor rather than storing under the name, so the key a \
         watch would be on is never written. watch what the descriptor stores \
         instead"
    );
    assert_eq!(
        refused(&mut debuggee, stop, expression("int.real")),
        Unwatchable::ImmutableType {
            class: "int".to_string()
        }
    );
    assert_eq!(
        refused(&mut debuggee, stop, expression("items[0]")),
        Unwatchable::Element {
            kind: "list".to_string()
        }
    );
    assert_eq!(
        refused(&mut debuggee, stop, expression("table[1]")),
        Unwatchable::KeyNotStr {
            kind: "int".to_string()
        }
    );
    assert_eq!(
        refused(&mut debuggee, stop, expression("Config.__dict__['level']")),
        Unwatchable::NotADict {
            kind: "mappingproxy".to_string()
        }
    );
    let call = refused(&mut debuggee, stop, expression("len(items)"));
    assert_eq!(
        call.to_string(),
        "`len(items)` ends in a `Call`, which names a value rather than somewhere it \
         is stored. a data breakpoint watches a name, `value.attribute` or \
         `mapping[key]`"
    );
    let Unwatchable::Raised {
        expression: part,
        error,
    } = refused(&mut debuggee, stop, expression("missing.attribute"))
    else {
        panic!("expected the evaluation to raise")
    };
    assert_eq!(
        (part.as_str(), error.kind.as_str()),
        ("missing", "NameError")
    );

    // down a path the way a variables view opens one: a key of a mapping is
    // not somewhere anything is stored, and an entry whose key is not a `str`
    // is not watched
    assert_eq!(
        refused(
            &mut debuggee,
            stop,
            Target::Variable {
                scope: Scope::Global,
                name: "table".to_string(),
                path: vec![Hop::Key(1)],
            },
        ),
        Unwatchable::MappingKey
    );
    assert_eq!(
        refused(
            &mut debuggee,
            stop,
            Target::Variable {
                scope: Scope::Global,
                name: "table".to_string(),
                path: vec![Hop::Value(0)],
            },
        ),
        Unwatchable::KeyNotStr {
            kind: "int".to_string()
        }
    );
    let by_path = place(
        &mut debuggee,
        stop,
        Target::Variable {
            scope: Scope::Global,
            name: "table".to_string(),
            path: vec![Hop::Value(1)],
        },
    );
    assert_eq!(by_path.key, "name");
    assert_eq!(
        refused(
            &mut debuggee,
            stop,
            Target::Variable {
                scope: Scope::Global,
                name: "items".to_string(),
                path: vec![Hop::Item(9), Hop::Attribute("x".to_string())],
            },
        )
        .to_string(),
        "`[9]` leads nowhere in the program as it is now: a `list` of 2 items has \
         none at 9. every thread but the held one keeps running, so what was shown \
         may have changed since"
    );
    assert_eq!(
        refused(
            &mut debuggee,
            stop,
            Target::Variable {
                scope: Scope::Global,
                name: "nowhere".to_string(),
                path: Vec::new(),
            },
        ),
        Unwatchable::NoSuchName {
            scope: Scope::Global,
            name: "nowhere".to_string()
        }
    );

    // a read is never seen, and a place nobody minted does not exist
    let resolved = debuggee
        .set_data_breakpoints(vec![
            DataBreakpoint::on(1, by_path.id.clone()).accessing(WatchAccess::Read),
            DataBreakpoint::on(2, by_path.id.clone()).accessing(WatchAccess::ReadWrite),
            DataBreakpoint::on(3, "place-999"),
            DataBreakpoint::on(4, by_path.id).when("1 +"),
        ])
        .expect("the set was answered");
    let reasons: Vec<String> = resolved
        .iter()
        .map(|one| match &one.binding {
            Binding::Unbound { reason } => reason.to_string(),
            other => panic!("expected every one to be refused, got {other:?}"),
        })
        .collect();
    assert_eq!(
        reasons[0],
        "it asks to stop on a read, and only a write can be watched: cpython's \
         dict watchers are told about mutations and never about reads. set it to \
         stop on a write"
    );
    assert!(
        reasons[1].starts_with("it asks to stop on a read and write,"),
        "{reasons:?}"
    );
    assert!(
        reasons[2].starts_with("this program has no place named `place-999`"),
        "{reasons:?}"
    );
    assert!(
        reasons[3].starts_with("the condition `1 +` does not compile"),
        "{reasons:?}"
    );
    exits(&mut debuggee);
}

const REDIRECTED: &str = r#"
import types


class Prefixing:
    def __setattr__(self, name, value):
        object.__setattr__(self, "_" + name, value)


class Lower(dict):
    def __setitem__(self, key, value):
        super().__setitem__(key.lower(), value)


class Recording(type):
    def __setattr__(cls, name, value):
        type.__setattr__(cls, "_" + name, value)


class Prepared(type):
    @classmethod
    def __prepare__(mcs, name, bases):
        return Lower()


class Configured(metaclass=Recording):
    level = 0


class Plugin(types.ModuleType):
    def __setattr__(self, name, value):
        types.ModuleType.__setattr__(self, "_" + name, value)


class Plain:
    pass


p = Prefixing()
object.__setattr__(p, "x", 1)
m = Lower()
dict.__setitem__(m, "Key", 1)
plugin = Plugin("plugin")
types.ModuleType.__setattr__(plugin, "x", 1)
plain = Plain()
plain.x = 1


class Body(metaclass=Prepared):
    Name = 1
    inside = 1  # held in the body


start = 1  # held here
"#;

/// a store that goes through the program's own `__setattr__` or `__setitem__`
/// lands wherever that code decides, so a watch on the key it was asked under
/// is refused rather than set on a key nothing writes
#[test]
fn a_write_the_class_stores_elsewhere_is_refused_with_the_method_that_stores_it() {
    let fixture = Fixture::new("redirected", REDIRECTED);
    let mut debuggee = launch(&fixture.path());
    let overridden = |class: &str, method: &str| Unwatchable::StoreOverridden {
        class: class.to_string(),
        method: method.to_string(),
    };

    // a class body whose `__prepare__` gave it a dict subclass stores each name
    // through that subclass's `__setitem__`
    let body = held_at(&mut debuggee, &fixture, "# held in the body");
    assert_eq!(
        refused(&mut debuggee, body, expression("Name")),
        overridden("Lower", "__setitem__")
    );

    let stop = held_at(&mut debuggee, &fixture, "# held here");
    let instance = refused(&mut debuggee, stop, expression("p.x"));
    assert_eq!(instance, overridden("Prefixing", "__setattr__"));
    assert_eq!(
        instance.to_string(),
        "a write to it calls `Prefixing.__setattr__`, which is the program's own \
         code and stores wherever it decides, so no key of a dict is known to be \
         the one written. watch what that method stores instead"
    );
    assert_eq!(
        refused(&mut debuggee, stop, expression(r#"m["Key"]"#)),
        overridden("Lower", "__setitem__")
    );
    assert_eq!(
        refused(&mut debuggee, stop, expression("Configured.level")),
        overridden("Recording", "__setattr__")
    );
    assert_eq!(
        refused(&mut debuggee, stop, expression("plugin.x")),
        overridden("Plugin", "__setattr__")
    );
    // the same shapes with nothing of the program's in the way are places
    assert_eq!(place(&mut debuggee, stop, expression("plain.x")).key, "x");
    assert_eq!(place(&mut debuggee, stop, expression("Plain.x")).key, "x");
    exits(&mut debuggee);
}

const EXHAUSTED: &str = r"
import ctypes

CALLBACK = ctypes.PYFUNCTYPE(
    ctypes.c_int, ctypes.c_int, ctypes.c_void_p, ctypes.c_void_p, ctypes.c_void_p
)
ctypes.pythonapi.PyDict_AddWatcher.argtypes = [CALLBACK]
kept = []
while True:
    callback = CALLBACK(lambda *_: 0)
    try:
        ctypes.pythonapi.PyDict_AddWatcher(callback)
    except RuntimeError:
        break
    kept.append(callback)

value = 1
start = 1  # held here
";

#[test]
fn a_program_that_took_every_dict_watcher_is_told_why_nothing_can_be_watched() {
    let fixture = Fixture::new("exhausted", EXHAUSTED);
    let mut debuggee = launch(&fixture.path());
    let stop = held_at(&mut debuggee, &fixture, "# held here");

    let Unwatchable::NoWatcher { error } = refused(&mut debuggee, stop, expression("value")) else {
        panic!("expected cpython to have no watcher to give")
    };
    assert_eq!(
        (error.kind.as_str(), error.message.as_str()),
        ("RuntimeError", "no more dict watcher IDs available")
    );
    exits(&mut debuggee);
}

const CONDITIONS: &str = r"
class State:
    def __init__(self):
        self.count = 0


def run(state):
    for i in range(10):
        state.count = i * 10  # counts
    return state


state = State()
start = 1  # held here
run(state)
";

#[test]
fn a_condition_is_answered_in_the_frame_that_wrote_and_hits_are_counted() {
    let fixture = Fixture::new("conditions", CONDITIONS);
    let mut debuggee = launch(&fixture.path());
    let stop = held_at(&mut debuggee, &fixture, "# held here");

    let place = place(&mut debuggee, stop, expression("state.count"));
    // `i` is a local of the writing frame, so the condition can only be
    // answered there
    let resolved = debuggee
        .set_data_breakpoints(vec![
            DataBreakpoint::on(1, place.id.clone()).when("i >= 7"),
            DataBreakpoint::on(2, place.id).hitting(HitCondition::Every {
                count: std::num::NonZeroU32::new(4).expect("not zero"),
            }),
        ])
        .expect("the set was answered");
    assert!(
        matches!(
            resolved[0].binding,
            Binding::Watching {
                evaluation: bpd_core::Evaluation::Comparison | bpd_core::Evaluation::Expression,
                ..
            }
        ),
        "{resolved:?}"
    );

    let mut stops = Vec::new();
    for _ in 0..4 {
        let (_, breakpoints, writes, _) = written(&mut debuggee);
        stops.push((breakpoints, shown(&writes[0].after)));
    }
    // the first store puts back the `0` the attribute already holds — the same
    // object, so not a write, and not a hit. the nine that are: the fourth and
    // the eighth for the hit count, and the three from `i == 7` on for the
    // condition, the eighth being both
    let stop = |breakpoints: &[u32], after: &str| (breakpoints.to_vec(), after.to_string());
    assert_eq!(
        stops,
        [
            stop(&[2], "40"),
            stop(&[1], "70"),
            stop(&[1, 2], "80"),
            stop(&[1], "90"),
        ]
    );
    exits(&mut debuggee);
}

const UNWOUND: &str = r#"
shared = {}


def writes_then_raises():
    shared.update([("key", 1), "not a pair"])  # writes, then raises


def caller():
    try:
        writes_then_raises()
    except ValueError:
        return "caught"


start = 1  # held here
caller()
"#;

#[test]
fn a_frame_left_by_an_exception_after_it_wrote_is_held_as_it_is_left() {
    let fixture = Fixture::new("unwound", UNWOUND);
    let mut debuggee = launch(&fixture.path());
    let stop = held_at(&mut debuggee, &fixture, "# held here");

    let place = place(&mut debuggee, stop, expression("shared['key']"));
    watch(&mut debuggee, DataBreakpoint::on(1, place.id));

    let (stop, _, writes, line) = written(&mut debuggee);
    assert_eq!(writes[0].change, Change::Added);
    assert_eq!(shown(&writes[0].after), "1");
    // the frame that wrote is still there, being left
    let wrote = line_of(UNWOUND, "# writes, then raises");
    assert_eq!((line, writes[0].line), (wrote, wrote));
    assert_eq!(
        function_held_in(&mut debuggee, stop.stop),
        "writes_then_raises"
    );
    exits(&mut debuggee);
}

const OURS: &str = r#"
import pathlib

value = 0


def write():
    global value
    value = value + 1  # the program writes


start = 1  # held here
write()
pathlib.Path(__file__).with_name("value").write_text(str(value))
"#;

#[test]
fn what_bpd_writes_for_a_client_is_not_a_write_of_the_programs() {
    let fixture = Fixture::new("ours", OURS);
    let mut debuggee = launch(&fixture.path());
    let stop = held_at(&mut debuggee, &fixture, "# held here");

    let place = place(&mut debuggee, stop, expression("value"));
    watch(&mut debuggee, DataBreakpoint::on(1, place.id));
    // a write the client asked for, made by the held thread. it does not stop
    // anything, and the program's next write starts from it
    debuggee
        .set_variable(
            FrameId { stop, depth: 0 },
            Scope::Global,
            "value",
            "41",
            bpd_core::Detail::default(),
        )
        .expect("the write was answered");

    let (_, _, writes, _) = written(&mut debuggee);
    assert_eq!(
        (shown(&writes[0].before), shown(&writes[0].after)),
        ("41".to_string(), "42".to_string())
    );
    assert_eq!(writes[0].line, line_of(OURS, "# the program writes"));
    exits(&mut debuggee);
    assert_eq!(
        std::fs::read_to_string(fixture.directory().join("value")).expect("written"),
        "42"
    );
}

/// two dicts, each holding a key of the program's own type that shares its hash
/// with `"x"` and counts the calls of its `__eq__`, written the same way
///
/// cpython's lookup of `"x"` in such a dict compares against the colliding key,
/// and that comparison is the program's `__eq__`. so a debugger that looked the
/// key up from inside a mutation would run the program's code there — code
/// that can let the interpreter go, or write the very dict whose own mutation
/// is half made — and the count it leaves is the witness
///
/// the unwatched twin is the control, in the same process, because how often
/// cpython itself compares depends on the probe sequence, and that depends on
/// the hash of `"x"`, which is randomised per process: measured at 5, 6 and 10
/// calls for the same writes under different `PYTHONHASHSEED`s, on every build
const COLLIDING: &str = r#"
import pathlib


class Collider:
    def __init__(self, calls):
        self.calls = calls

    def __hash__(self):
        return hash("x")

    def __eq__(self, other):
        self.calls.append(other)
        return False


def writes(mapping):
    mapping["x"] = 1
    mapping["x"] = 2
    del mapping["x"]
    mapping["x"] = 3
    mapping.clear()


unwatched, watched = [], []
control = {Collider(unwatched): "theirs"}
shared = {Collider(watched): "theirs"}
control["x"] = 0
shared["x"] = 0
start = 1  # held here
writes(control)
writes(shared)
pathlib.Path(__file__).with_name("calls").write_text(f"{len(unwatched)} {len(watched)}")
"#;

#[test]
fn a_write_is_read_without_running_any_of_the_programs_code() {
    let fixture = Fixture::new("colliding", COLLIDING);
    let mut debuggee = launch(&fixture.path());
    let stop = held_at(&mut debuggee, &fixture, "# held here");
    let place = place(&mut debuggee, stop, expression("shared['x']"));
    watch(&mut debuggee, DataBreakpoint::on(1, place.id));

    let mut seen = Vec::new();
    for _ in 0..5 {
        let (_, _, writes, _) = written(&mut debuggee);
        seen.push((
            writes[0].change,
            shown(&writes[0].before),
            shown(&writes[0].after),
        ));
    }
    assert_eq!(
        seen,
        [
            (Change::Modified, "0".into(), "1".into()),
            (Change::Modified, "1".into(), "2".into()),
            (Change::Deleted, "2".into(), "<absent>".into()),
            (Change::Added, "<absent>".into(), "3".into()),
            (Change::Cleared, "3".into(), "<absent>".into()),
        ],
        "each write, with what the key held before it, read past the colliding \
         key rather than by asking it"
    );
    exits(&mut debuggee);

    let counted = std::fs::read_to_string(fixture.directory().join("calls")).expect("written");
    let (unwatched, watched) = counted
        .split_once(' ')
        .expect("the program writes both counts");
    let unwatched: u32 = unwatched.parse().expect("a count");
    assert!(
        unwatched >= 4,
        "every write but the clear looks `\"x\"` up past the colliding key, so \
         the control has to have compared at least four times, or this test \
         watches a dict whose key never collided: {counted}"
    );
    assert_eq!(
        watched.parse::<u32>().expect("a count"),
        unwatched,
        "the program's `__eq__` was called more often on the watched dict than \
         on its unwatched twin, so bpd ran the program's own code inside a \
         mutation of the watched dict"
    );
}

const THREADS: &str = r#"
import threading

shared = {"key": 0, "other": 0}


def hammer():
    for i in range(20000):
        shared["other"] = i


def main():
    workers = [threading.Thread(target=hammer) for _ in range(3)]
    for worker in workers:
        worker.start()
    for i in range(1, 6):
        shared["key"] = i  # the watched write
    for worker in workers:
        worker.join()


start = 1  # held here
main()
"#;

#[test]
fn threads_writing_other_keys_of_a_watched_dict_are_not_stopped_and_do_not_hang_it() {
    let fixture = Fixture::new("threads", THREADS);
    let mut debuggee = launch(&fixture.path());
    let stop = held_at(&mut debuggee, &fixture, "# held here");
    let main_thread = debuggee.held()[0].thread;

    let place = place(&mut debuggee, stop, expression("shared['key']"));
    watch(&mut debuggee, DataBreakpoint::on(1, place.id));

    for expected in 1..=5 {
        let (stop, _, writes, _) = written(&mut debuggee);
        assert_eq!(stop.thread, main_thread, "only the writing thread is held");
        assert_eq!(shown(&writes[0].after), expected.to_string());
    }
    exits(&mut debuggee);
}

const FINALISING: &str = r"
watched = {'key': 1}
start = 1
end = 2  # held here
";

#[test]
fn the_interpreter_clearing_modules_as_it_finalizes_is_not_a_write() {
    let fixture = Fixture::new("finalising", FINALISING);
    let mut debuggee = launch(&fixture.path());
    let stop = held_at(&mut debuggee, &fixture, "# held here");

    // the module's globals, and a dict in them, both cleared by the
    // interpreter with no python frame running
    let global = place(&mut debuggee, stop, expression("start"));
    let entry = place(&mut debuggee, stop, expression("watched['key']"));
    debuggee
        .set_data_breakpoints(vec![
            DataBreakpoint::on(1, global.id),
            DataBreakpoint::on(2, entry.id),
        ])
        .expect("the set was answered");
    exits(&mut debuggee);
}

/// a watched key written by a forked child and then by its parent
///
/// the child writes what it read back to a file, so the test sees that it ran
/// through its write rather than only that it ended. the alarm is the watchdog
/// `forks.rs` arms: a child left watching would stop and wait for a resume no
/// process can send, and this makes that a failure rather than a hang
#[cfg(unix)]
const FORKED: &str = r#"import os
import pathlib
import signal

HERE = pathlib.Path(__file__).parent
shared = {"key": 0}
start = 1  # held here
pid = os.fork()
if pid == 0:
    signal.alarm(120)
    shared["key"] = 1  # the child writes
    (HERE / "child").write_text(str(shared["key"]))
    os._exit(7)
_, status = os.waitpid(pid, 0)
assert os.waitstatus_to_exitcode(status) == 7, status
shared["key"] = 2  # the parent writes
"#;

#[cfg(unix)]
mod forks {
    use std::time::Duration;

    use bpd_core::{Addressed, DataBreakpoint, Request, Response, Running, SessionId, StopReason};
    use bpd_engine::Debuggee;
    use bpd_test::debuggee::{Fixture, line_of};
    use bpd_test::reporting::Children;

    use super::{FORKED, expression, held_at, launch, place, shown, watch};

    const LONG_ENOUGH: Duration = Duration::from_secs(20);
    const A_MOMENT: Duration = Duration::from_secs(2);

    fn ask(
        debuggee: &mut Debuggee,
        at: SessionId,
        request: Request,
        seen: &mut Children,
    ) -> Response {
        match debuggee.dispatch(Addressed::to(at, request), seen) {
            Ok(answer) => answer,
            Err(error) => panic!("{at} was not answered: {error}"),
        }
    }

    /// the session a forked child opens, waited for on its parent's
    fn joined(debuggee: &mut Debuggee, parent: SessionId, seen: &mut Children) -> SessionId {
        (0..15)
            .find_map(|_| {
                if let Some(child) = debuggee.sessions().into_iter().find(|id| *id != parent) {
                    return Some(child);
                }
                match ask(
                    debuggee,
                    parent,
                    Request::Wait {
                        deadline: Some(A_MOMENT),
                    },
                    seen,
                ) {
                    Response::Ran(Running::StillRunning { .. }) => None,
                    other => panic!("the parent waits on its held child: {other:?}"),
                }
            })
            .expect("the forked child joined the debuggee")
    }

    #[test]
    fn a_forked_child_runs_through_a_write_its_parent_is_watching() {
        let fixture = Fixture::new("forked", FORKED);
        let mut debuggee = launch(&fixture.path());
        let stop = held_at(&mut debuggee, &fixture, "# held here");
        let place = place(&mut debuggee, stop, expression("shared['key']"));
        watch(&mut debuggee, DataBreakpoint::on(1, place.id));
        let [parent] = debuggee.sessions()[..] else {
            panic!("one program was launched: {:?}", debuggee.sessions())
        };

        let mut seen = Children::default();
        match ask(
            &mut debuggee,
            parent,
            Request::Run {
                deadline: Some(LONG_ENOUGH),
            },
            &mut seen,
        ) {
            Response::Ran(Running::Stopped { stop, .. }) => {
                let StopReason::DataBreakpoint { writes, .. } = &stop.reason else {
                    panic!(
                        "the program's only stop is the parent's write: {:?}",
                        stop.reason
                    )
                };
                assert_eq!(
                    (shown(&writes[0].before), shown(&writes[0].after)),
                    ("0".to_string(), "2".to_string()),
                    "the child's write is the child's, and the parent's key \
                     held 0 until the parent wrote it"
                );
                assert_eq!(writes[0].line, line_of(FORKED, "# the parent writes"));
            }
            other => panic!("the parent writes the key after its child exits: {other:?}"),
        }
        assert_eq!(
            std::fs::read_to_string(fixture.directory().join("child"))
                .expect("the child ran through its write"),
            "1"
        );
        assert_eq!(seen.started.len(), 1, "one fork: {:?}", seen.started);
        match ask(
            &mut debuggee,
            parent,
            Request::Run {
                deadline: Some(LONG_ENOUGH),
            },
            &mut seen,
        ) {
            Response::Ran(Running::Exited { status, .. }) => assert!(status.success(), "{status}"),
            other => panic!("the parent runs to its end: {other:?}"),
        }
    }

    #[test]
    fn a_debugged_forked_child_is_given_none_of_its_parents_data_breakpoints() {
        let fixture = Fixture::new("forked", FORKED);
        let mut debuggee = launch(&fixture.path());
        let stop = held_at(&mut debuggee, &fixture, "# held here");
        let place = place(&mut debuggee, stop, expression("shared['key']"));
        watch(&mut debuggee, DataBreakpoint::on(1, place.id));
        assert!(
            debuggee
                .debug_children(true)
                .expect("the debuggee took the setting"),
            "the agent has to say the setting took"
        );
        let [parent] = debuggee.sessions()[..] else {
            panic!("one program was launched: {:?}", debuggee.sessions())
        };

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
            other => panic!("the parent waits on its held child: {other:?}"),
        }
        let child = joined(&mut debuggee, parent, &mut seen);

        match ask(
            &mut debuggee,
            child,
            Request::Wait {
                deadline: Some(LONG_ENOUGH),
            },
            &mut seen,
        ) {
            Response::Ran(Running::Stopped { stop, .. }) => assert!(
                matches!(stop.reason, StopReason::Forked { .. }),
                "{:?}",
                stop.reason
            ),
            other => panic!("the child is held where it forked: {other:?}"),
        }
        // the child writes the key the parent watches, and is not stopped for
        // it: the place was named by the parent's session, in the parent
        match ask(
            &mut debuggee,
            child,
            Request::Run {
                deadline: Some(LONG_ENOUGH),
            },
            &mut seen,
        ) {
            Response::Ran(Running::Ended { .. } | Running::Exited { .. }) => {}
            other => panic!(
                "the child has no data breakpoint of its own and runs to its \
                 end: {other:?}"
            ),
        }

        assert_eq!(
            std::fs::read_to_string(fixture.directory().join("child"))
                .expect("the child ran through its write"),
            "1"
        );

        // and the parent's own write still stops the parent, over the `0` its
        // copy of the dict held: the child's write is in the child's memory
        match ask(
            &mut debuggee,
            parent,
            Request::Wait {
                deadline: Some(LONG_ENOUGH),
            },
            &mut seen,
        ) {
            Response::Ran(Running::Stopped { stop, .. }) => {
                let StopReason::DataBreakpoint { writes, .. } = &stop.reason else {
                    panic!("the parent's next stop is its write: {:?}", stop.reason)
                };
                assert_eq!(
                    (shown(&writes[0].before), shown(&writes[0].after)),
                    ("0".to_string(), "2".to_string())
                );
                assert_eq!(writes[0].line, line_of(FORKED, "# the parent writes"));
            }
            other => panic!("the parent writes the key after its child exits: {other:?}"),
        }
        match ask(
            &mut debuggee,
            parent,
            Request::Run {
                deadline: Some(LONG_ENOUGH),
            },
            &mut seen,
        ) {
            Response::Ran(Running::Exited { status, .. }) => assert!(status.success(), "{status}"),
            other => panic!("the parent runs to its end: {other:?}"),
        }
    }
}
