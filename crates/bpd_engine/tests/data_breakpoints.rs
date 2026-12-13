//! data breakpoints: a place that is written stops the thread that wrote it
//!
//! every test here runs a real interpreter and asserts on what it really did.
//! the program's own state is the witness: what a write is reported to have
//! changed is checked against the values the program goes on to hold, and
//! where the thread is held is checked against the stack it is held with

use std::ffi::OsString;

use bpd_core::{
    Binding, Change, Content, DataBreakpoint, FrameId, Held, HitCondition, Holder, Hop, Running,
    Scope, SourceBreakpoint, Stop, StopReason, Target, Unbound, Unheld, Unholdable, Unwatchable,
    WatchAccess, Watchable, Write,
};
use bpd_engine::{Debuggee, Launched};
use bpd_test::debuggee::{Fixture, line_of};
use bpd_test::reporting::{Unhelds, Unreported};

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
    // not somewhere anything is stored, a path through one goes by a position
    // that moves, and a dict's value is reached by its key's text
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
                path: vec![Hop::Key(0), Hop::Attribute("real".to_string())],
            },
        ),
        Unwatchable::ThroughAKey { index: 0 }
    );
    assert_eq!(
        refused(
            &mut debuggee,
            stop,
            Target::Variable {
                scope: Scope::Global,
                name: "table".to_string(),
                path: vec![Hop::Value("one".to_string())],
            },
        )
        .to_string(),
        "`[\"one\"]` leads nowhere in the program as it is now: a `dict` of 2 \
         entries has none under \"one\". every thread but the held one keeps \
         running, so what was shown may have changed since"
    );
    let by_path = place(
        &mut debuggee,
        stop,
        Target::Variable {
            scope: Scope::Global,
            name: "table".to_string(),
            path: vec![Hop::Value("name".to_string())],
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

/// what an expression evaluates to in the frame a stop holds, as [`shown`]
/// writes it
fn evaluated(debuggee: &mut Debuggee, stop: u64, text: &str) -> String {
    let read = debuggee
        .evaluate(
            FrameId { stop, depth: 0 },
            text,
            bpd_core::Detail::default(),
        )
        .expect("the evaluation was answered");
    let bpd_core::Evaluated::Value { value } = read else {
        panic!("reading `{text}` raised: {read:?}")
    };
    shown(&Held::Value {
        value: Box::new(value),
    })
}

/// run on to the end, collecting what was told about writes no thread was
/// held for
fn told_until_the_end(debuggee: &mut Debuggee) -> Vec<Unheld> {
    let mut told = Unhelds::default();
    match debuggee.run(&mut told).expect("the debuggee ran") {
        Running::Exited { status, .. } => assert!(status.success(), "{status}"),
        other => panic!("expected the program to finish, got {other:?}"),
    }
    told.writes
}

const NO_FRAME: &str = r#"
import _thread
import atexit
import time

d = {"x": 0}
start = 1  # held here
_thread.start_new_thread(d.__setitem__, ("x", 1))
while d["x"] != 1:
    time.sleep(0.01)
atexit.register(d.__setitem__, "x", 2)
"#;

/// a write made with no python frame running is told, not dropped
///
/// a thread started on a builtin runs no python code, and nor does an
/// `atexit` handler that is one: there is nothing to hold either in, and no
/// frame comes after. the client is told unprompted, because a data breakpoint
/// that said nothing about a write it saw would be one the client believes
/// saw none
#[test]
fn a_write_with_no_python_frame_is_told_rather_than_dropped() {
    let fixture = Fixture::new("noframe", NO_FRAME);
    let mut debuggee = launch(&fixture.path());
    let stop = held_at(&mut debuggee, &fixture, "# held here");
    let main_thread = debuggee.held()[0].thread;
    let place = place(&mut debuggee, stop, expression("d['x']"));
    watch(&mut debuggee, DataBreakpoint::on(1, place.id.clone()));

    let told = told_until_the_end(&mut debuggee);
    assert_eq!(
        told.len(),
        2,
        "the thread's write and the atexit one: {told:?}"
    );
    for unheld in &told {
        assert_eq!(unheld.breakpoints, [1]);
        assert_eq!(unheld.place, place);
        assert_eq!(unheld.change, Some(Change::Modified));
        assert_eq!(unheld.why, Unholdable::NoFrame, "{unheld}");
    }
    assert_ne!(
        told[0].thread, main_thread,
        "the first write is the started thread's"
    );
    assert_eq!(
        told[1].thread, main_thread,
        "the atexit write is the main thread's"
    );
}

const IN_A_HOOK: &str = r#"
import gc
import sys
import weakref


class Thing:
    pass


d = {"x": None}
refs = []


def hook(frame, event, arg):
    if event == "call" and frame.f_code.co_name == "work":
        thing = Thing()
        refs.append(weakref.ref(thing))
        d["x"] = thing  # written inside a profile hook


def work():
    return 1


start = 1  # held here
sys.setprofile(hook)
for _ in range(3):
    work()
sys.setprofile(None)
d["x"] = None  # a plain write
gc.collect()
alive = sum(ref() is not None for ref in refs)
done = 1  # after
"#;

/// a write inside a profile hook is told, and nothing it kept outlives it
///
/// cpython raises no monitoring event on a thread inside a profile or trace
/// hook, so the frame that wrote is never seen again. a landing armed for it
/// would wait for ever, holding what the key held — and the write would be
/// one nobody was told of
#[test]
fn a_write_inside_a_profile_hook_is_told_and_keeps_nothing_alive() {
    let fixture = Fixture::new("hook", IN_A_HOOK);
    let mut debuggee = launch(&fixture.path());
    let stop = held_at(&mut debuggee, &fixture, "# held here");
    let place = place(&mut debuggee, stop, expression("d['x']"));
    watch(&mut debuggee, DataBreakpoint::on(1, place.id.clone()));
    debuggee
        .set_breakpoints(vec![SourceBreakpoint::at(
            2,
            fixture.path(),
            line_of(IN_A_HOOK, "# after"),
        )])
        .expect("the breakpoint was answered");

    let mut told = Unhelds::default();
    let Running::Stopped { stop, .. } = debuggee.run(&mut told).expect("it ran") else {
        panic!("expected the plain write to stop")
    };
    let StopReason::DataBreakpoint { writes, .. } = &stop.reason else {
        panic!("expected the plain write to stop, got {:?}", stop.reason)
    };
    assert_eq!(writes[0].line, line_of(IN_A_HOOK, "# a plain write"));
    assert_eq!(shown(&writes[0].after), "None");

    assert_eq!(
        told.writes.len(),
        3,
        "one for each call the hook saw: {:?}",
        told.writes
    );
    for unheld in &told.writes {
        assert_eq!(unheld.place, place);
        assert_eq!(unheld.change, Some(Change::Modified));
        let Unholdable::InsideAHook {
            file,
            line,
            function,
        } = &unheld.why
        else {
            panic!("expected a write inside a hook, got {unheld}")
        };
        assert_eq!(file, &fixture.path().display().to_string());
        assert_eq!(*line, line_of(IN_A_HOOK, "# written inside a profile hook"));
        assert_eq!(function, "hook");
    }

    let Running::Stopped { stop, .. } = debuggee.run(&mut Unreported).expect("it ran") else {
        panic!("expected the breakpoint after the collection")
    };
    assert!(
        matches!(stop.reason, StopReason::Breakpoint { .. }),
        "{:?}",
        stop.reason
    );
    assert_eq!(
        evaluated(&mut debuggee, stop.stop, "alive"),
        "0",
        "what the hook wrote is not kept alive by bpd once the key holds \
         something else"
    );
    exits(&mut debuggee);
}

const FINALISER: &str = r#"
class Noisy:
    def __del__(self):
        d["x"] = 2  # written by a finaliser


d = {"x": None}
d["x"] = Noisy()
start = 1  # held here
d["x"] = 1  # the last reference goes
after = 1
"#;

/// what a write replaced is let go of after its stop, and a finaliser that
/// runs then is a write of the program's
///
/// the value a key held before a write can be the last reference to it. let
/// go of while the stop is made, its `__del__` would change the place after
/// the stop had said what the place holds — and its own write would be made
/// inside a callback of bpd's, where no event is raised to hold it at
#[test]
fn a_finaliser_a_write_sets_off_runs_after_its_stop_and_is_held_as_a_write() {
    let fixture = Fixture::new("finaliser", FINALISER);
    let mut debuggee = launch(&fixture.path());
    let stop = held_at(&mut debuggee, &fixture, "# held here");
    let place = place(&mut debuggee, stop, expression("d['x']"));
    watch(&mut debuggee, DataBreakpoint::on(1, place.id));

    let (stop, _, writes, _) = written(&mut debuggee);
    assert_eq!(
        writes[0].line,
        line_of(FINALISER, "# the last reference goes")
    );
    assert!(
        shown(&writes[0].before).starts_with('<'),
        "{:?}",
        writes[0].before
    );
    assert_eq!(shown(&writes[0].after), "1");
    assert_eq!(
        evaluated(&mut debuggee, stop.stop, "d['x']"),
        "1",
        "the place holds what the stop says it does"
    );

    let (stop, _, writes, _) = written(&mut debuggee);
    assert_eq!(
        writes[0].line,
        line_of(FINALISER, "# written by a finaliser")
    );
    assert_eq!(writes[0].function, "Noisy.__del__");
    assert_eq!(
        (shown(&writes[0].before), shown(&writes[0].after)),
        ("1".to_string(), "2".to_string())
    );
    assert_eq!(
        function_held_in(&mut debuggee, stop.stop),
        "<module>",
        "held in the frame the finaliser was set off from, which is going on"
    );
    assert_eq!(evaluated(&mut debuggee, stop.stop, "d['x']"), "2");
    exits(&mut debuggee);
}

const COLLECTED: &str = r#"
import gc


def make():
    d = {"x": 1}
    d["self"] = d
    return d


d = make()
start = 1  # held here
del d
gc.collect()
after = 2  # after the collection
"#;

/// the collector clearing a dict nothing reaches is its death, not a write
///
/// cpython clears a dict in an unreachable cycle and then frees it, in one
/// collection, from whatever frame the collection ran in. what happened to the
/// place is that it is gone, and that is what is said
#[test]
fn a_dict_the_collector_clears_is_said_to_be_gone_rather_than_written() {
    let fixture = Fixture::new("collected", COLLECTED);
    let mut debuggee = launch(&fixture.path());
    let stop = held_at(&mut debuggee, &fixture, "# held here");
    let place = place(&mut debuggee, stop, expression("d['x']"));
    watch(&mut debuggee, DataBreakpoint::on(3, place.id));
    debuggee
        .set_breakpoints(vec![SourceBreakpoint::at(
            4,
            fixture.path(),
            line_of(COLLECTED, "# after the collection"),
        )])
        .expect("the breakpoint was answered");

    let Running::Stopped { stop, rebound } = debuggee.run(&mut Unreported).expect("it ran") else {
        panic!("expected the breakpoint after the collection")
    };
    assert!(
        matches!(stop.reason, StopReason::Breakpoint { .. }),
        "the collector's clear is not a write: {:?}",
        stop.reason
    );
    assert!(
        rebound.iter().any(|one| one.id == 3
            && matches!(
                one.binding,
                Binding::Unbound {
                    reason: Unbound::PlaceFreed { .. }
                }
            )),
        "{rebound:?}"
    );
    exits(&mut debuggee);
}

const KEYS: &str = r#"
class Rehashed(str):
    # equal in text to "x", and kept by a dict as another key
    def __hash__(self):
        return 12345

    def __eq__(self, other):
        return type(other) is Rehashed and str.__eq__(self, other)

    __ne__ = object.__ne__


class Plain(str):
    pass


class Claims:
    # a key the program's own `__eq__` says is "x"
    def __hash__(self):
        return hash("x")

    def __eq__(self, other):
        return other == "x"


v = object()
d = {"x": 0}
e = {Rehashed("x"): v, "x": 0}
k = Rehashed("x")
start = 1  # held here
d[k] = 2  # adds another key
d[k] = 3  # changes that key
e["x"] = v  # a write of "x"
d[Plain("x")] = 4  # a str subclass that hashes and compares as str
d[Claims()] = 5  # the program's own __eq__ says this is "x"
done = (d["x"], len(d))
"#;

/// a key is judged the dict's way, and never by running the program's code
///
/// a `str` that hashes and compares as `str` is the watched key exactly when
/// its text is. one whose class hashes it with code of its own names another
/// entry, and a dict that holds such a key alongside `"x"` is still read for
/// `"x"`. a key whose class compares with code of its own may or may not be
/// the place, and that is said rather than guessed
#[test]
fn a_key_is_judged_as_the_dict_judges_it_without_running_the_programs_code() {
    let fixture = Fixture::new("keys", KEYS);
    let mut debuggee = launch(&fixture.path());
    let stop = held_at(&mut debuggee, &fixture, "# held here");

    let Unwatchable::KeyComparedByProgram { kind } =
        refused(&mut debuggee, stop, expression("d[k]"))
    else {
        panic!("a key whose class hashes it is refused")
    };
    assert!(kind.ends_with("Rehashed"), "{kind}");
    let in_d = place(&mut debuggee, stop, expression("d['x']"));
    assert_eq!(
        place(&mut debuggee, stop, expression("d[Plain('x')]")),
        in_d,
        "a str subclass that hashes and compares as str names the same place"
    );
    let in_e = place(&mut debuggee, stop, expression("e['x']"));
    debuggee
        .set_data_breakpoints(vec![
            DataBreakpoint::on(1, in_d.id.clone()),
            DataBreakpoint::on(2, in_e.id),
        ])
        .expect("the set was answered");

    let mut told = Unhelds::default();
    let mut stops = Vec::new();
    loop {
        match debuggee.run(&mut told).expect("the debuggee ran") {
            Running::Stopped { stop, .. } => {
                let StopReason::DataBreakpoint {
                    breakpoints,
                    writes,
                    ..
                } = stop.reason
                else {
                    panic!("expected a data breakpoint, got {:?}", stop.reason)
                };
                stops.push((
                    breakpoints,
                    writes[0].line,
                    shown(&writes[0].before),
                    shown(&writes[0].after).starts_with('<'),
                ));
            }
            Running::Exited { status, .. } => {
                assert!(status.success(), "{status}");
                break;
            }
            other => panic!("expected a stop or the end, got {other:?}"),
        }
    }
    assert_eq!(
        stops,
        [
            (
                vec![2],
                line_of(KEYS, "# a write of \"x\""),
                "0".to_string(),
                true
            ),
            (
                vec![1],
                line_of(KEYS, "# a str subclass that hashes"),
                "0".to_string(),
                false
            ),
        ],
        "the two writes of `\"x\"`, and neither of the writes of the other key"
    );
    assert_eq!(told.writes.len(), 1, "{:?}", told.writes);
    assert_eq!(told.writes[0].place, in_d);
    assert_eq!(told.writes[0].change, None);
    let Unholdable::KeyUnjudged { kind } = &told.writes[0].why else {
        panic!("expected a key bpd could not judge, got {}", told.writes[0])
    };
    assert!(kind.ends_with("Claims"), "{kind}");
}

const LEAVING: &str = r#"
d = {"x": 0}


def gen():
    d["x"] = 1  # in a generator, first
    yield 1
    d["x"] = 2  # in a generator, again
    yield 2


class Ctx:
    def __enter__(self):
        return self

    def __exit__(self, *exc):
        d["x"] = 3  # in an exit
        return False


def raising():
    d["x"] = 4  # then raises at once
    raise ValueError


def returns():
    d["x"] = 5  # as its last statement


async def coro():
    d["x"] = 6  # in a coroutine


start = 1  # held here
list(gen())
with Ctx():
    pass
try:
    raising()
except ValueError:
    pass
returns()
try:
    coro().send(None)
except StopIteration:
    pass
"#;

/// a write is held in the frame that made it, however that frame goes on
///
/// a generator that suspends, a function that returns or raises at once: on a
/// build with the gil the landing is armed before the write's mutation ends,
/// and on a free-threaded one it can be armed after its frame has gone on, so
/// a return or a suspension that comes first is where it is held
#[test]
fn a_write_is_held_in_the_frame_that_made_it_however_that_frame_goes_on() {
    let fixture = Fixture::new("leaving", LEAVING);
    let mut debuggee = launch(&fixture.path());
    let stop = held_at(&mut debuggee, &fixture, "# held here");
    let place = place(&mut debuggee, stop, expression("d['x']"));
    watch(&mut debuggee, DataBreakpoint::on(1, place.id));

    for (function, marker, after) in [
        ("gen", "# in a generator, first", "1"),
        ("gen", "# in a generator, again", "2"),
        ("Ctx.__exit__", "# in an exit", "3"),
        ("raising", "# then raises at once", "4"),
        ("returns", "# as its last statement", "5"),
        ("coro", "# in a coroutine", "6"),
    ] {
        let (stop, _, writes, _) = written(&mut debuggee);
        assert_eq!(writes[0].line, line_of(LEAVING, marker));
        assert_eq!(writes[0].function, function);
        assert_eq!(shown(&writes[0].after), after);
        assert_eq!(function_held_in(&mut debuggee, stop.stop), function);
    }
    exits(&mut debuggee);
}

const RACE: &str = r#"
import faulthandler
import threading

faulthandler.enable()

N = 1500
d = {"k": 0}
d2 = {"k": 0}
done = False


def writer(target, delete):
    for i in range(N):
        value = object()
        target["k"] = value
        assert target["k"] is value, "a write was lost"
        if delete:
            del target["k"]
            assert "k" not in target, "a deletion was lost"


def churn(tag):
    keys = [f"{tag}{i}" for i in range(200)]
    while not done:
        for key in keys:
            d[key] = key
        for key in keys:
            assert d.get(key) is key, f"{key} holds {d.get(key)!r}"
        for key in keys:
            del d[key]


def collect():
    import gc

    while not done:
        gc.collect(0)


start = 1  # held here
writers = [
    threading.Thread(target=writer, args=(d, True)),
    threading.Thread(target=writer, args=(d2, False)),
]
others = [threading.Thread(target=churn, args=(tag,)) for tag in "abc"]
others.append(threading.Thread(target=collect))
for thread in others + writers:
    thread.start()
for thread in writers:
    thread.join()
done = True
for thread in others:
    thread.join()
assert sorted(d) == [], sorted(d)
"#;

/// watched keys written while other threads churn the same dict, and nothing
/// the watcher does lets a mutation go half made
///
/// on a free-threaded build the watcher runs inside the dict's critical
/// section, and anything that detaches the thread there — stopping the world
/// to arm a landing was the measured one — suspends it, so another thread
/// writes the dict mid-mutation. the program checks every write it makes, and
/// a crash, a lost write or a stray key fails it. every write lands, and a
/// condition that is always false lets each go on
#[test]
fn watched_writes_racing_other_threads_on_one_dict_never_let_its_mutation_go() {
    let fixture = Fixture::new("race", RACE);
    let mut debuggee = launch(&fixture.path());
    let stop = held_at(&mut debuggee, &fixture, "# held here");
    let mut set = Vec::new();
    for (id, text) in [(1, "d['k']"), (2, "d2['k']")] {
        let place = place(&mut debuggee, stop, expression(text));
        let mut breakpoint = DataBreakpoint::on(id, place.id);
        breakpoint.condition = Some("False".to_string());
        set.push(breakpoint);
    }
    let resolved = debuggee
        .set_data_breakpoints(set)
        .expect("the set was answered");
    assert!(
        resolved
            .iter()
            .all(|one| matches!(one.binding, Binding::Watching { .. })),
        "{resolved:?}"
    );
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
