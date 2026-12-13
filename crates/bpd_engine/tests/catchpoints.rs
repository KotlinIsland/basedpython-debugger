//! a catchpoint holds the program when it does something, before it is done
//!
//! nothing here takes the agent's word for "before". every fixture writes the
//! thing the event is about — a file, a child's marker, a module's side effect
//! — and the assertion is that it is not there while the program is held and is
//! there once it has been let go

use std::num::NonZeroU32;
use std::path::Path;
use std::time::{Duration, Instant};

use bpd_core::python::Capabilities;
use bpd_core::{
    Arming, CatchResolved, Catchpoint, Detail, Evaluated, HitCondition, Holding, Jump, Part,
    Running, Stop, StopReason, Suspend, Uncatchable,
};
use bpd_engine::{Debuggee, Launched};
use bpd_test::debuggee::{Fixture, line_of};
use bpd_test::reporting::{Children, Logs, Unreported};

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

/// set the catchpoints and require that every one of them was armed
fn armed(debuggee: &mut Debuggee, catchpoints: Vec<Catchpoint>) -> Vec<CatchResolved> {
    let resolved = debuggee
        .set_catchpoints(catchpoints)
        .expect("the catchpoints were answered");
    for catchpoint in &resolved {
        assert!(
            matches!(
                catchpoint.arming,
                Arming::Armed { .. } | Arming::Unchecked { .. }
            ),
            "catchpoint {} was not armed: {}",
            catchpoint.id,
            catchpoint.arming
        );
    }
    resolved
}

/// resume everything and require the program to stop
fn stops(debuggee: &mut Debuggee, reporting: &mut dyn bpd_core::Reporting) -> Stop {
    debuggee.resume_all().expect("the debuggee was resumed");
    match debuggee
        .wait(reporting)
        .expect("the debuggee was waited on")
    {
        Running::Stopped { stop, .. } => stop,
        other => panic!("expected a stop, got {other:?}"),
    }
}

/// resume everything and require the program to finish, successfully
fn finishes(debuggee: &mut Debuggee, reporting: &mut dyn bpd_core::Reporting) {
    debuggee.resume_all().expect("the debuggee was resumed");
    match debuggee
        .wait(reporting)
        .expect("the debuggee was waited on")
    {
        Running::Exited { status, .. } => {
            assert!(status.success(), "the debuggee exited with {status}");
        }
        other => panic!("expected the program to finish, got {other:?}"),
    }
}

/// what a catch stop says, or a failure naming what it was instead
fn caught(stop: &Stop) -> (&[u32], &str, &[bpd_core::Value], &str, u32) {
    match &stop.reason {
        StopReason::Caught {
            catchpoints,
            event,
            arguments,
            file,
            line,
        } => (catchpoints, event, arguments, file, *line),
        other => panic!("expected a catch stop, got {other:?}"),
    }
}

/// a program that writes one file on a line of its own
const WRITES: &str = r#"import pathlib

HERE = pathlib.Path(__file__).parent
target = str(HERE / "made")
handle = open(target, "w")
handle.write("written")
handle.close()
(HERE / "done").write_text("done")
"#;

#[test]
fn a_catchpoint_on_open_holds_the_program_before_the_file_exists() {
    let fixture = Fixture::new("writes", WRITES);
    let made = fixture.directory().join("made");
    let mut debuggee = launch(&fixture);
    armed(
        &mut debuggee,
        vec![Catchpoint::on(1, "open").when("str(args[0]).endswith('made')")],
    );

    let stop = stops(&mut debuggee, &mut Unreported);
    let (catchpoints, event, arguments, file, line) = caught(&stop);
    assert_eq!(catchpoints, [1]);
    assert_eq!(event, "open");
    assert_eq!(Path::new(file), fixture.path());
    assert_eq!(line, line_of(WRITES, "handle = open(target"));
    assert!(
        format!("{:?}", arguments.first()).contains("made"),
        "the first argument of `open` is the path, and was {arguments:?}"
    );
    assert!(
        !made.exists(),
        "the file existed while the program was held at the event that opens it"
    );

    // the stack is the program's: the frame that opened it on top, read the way
    // any stop's is
    let stack = debuggee.the_stack(None).expect("the stack was answered");
    assert_eq!(stack.frames[0].line, line);

    finishes(&mut debuggee, &mut Unreported);
    assert!(
        made.exists(),
        "the program did not open the file once let go"
    );
}

#[test]
fn a_false_condition_never_stops_and_a_raising_one_holds_the_program_to_say_so() {
    let fixture = Fixture::new("writes", WRITES);
    let mut debuggee = launch(&fixture);
    armed(&mut debuggee, vec![Catchpoint::on(1, "open").when("False")]);
    finishes(&mut debuggee, &mut Unreported);

    let fixture = Fixture::new("writes", WRITES);
    let mut debuggee = launch(&fixture);
    armed(
        &mut debuggee,
        vec![Catchpoint::on(4, "open").when("str(args[0]).endswith('made') and args[99]")],
    );
    let stop = stops(&mut debuggee, &mut Unreported);
    let StopReason::CatchFailed {
        catchpoint,
        part,
        expression,
        event,
        line,
        error,
        ..
    } = &stop.reason
    else {
        panic!("a condition that raised has to hold the program, and got {stop:?}");
    };
    assert_eq!(*catchpoint, 4);
    assert_eq!(*part, Part::Condition);
    assert!(expression.contains("args[99]"));
    assert_eq!(event, "open");
    assert_eq!(*line, line_of(WRITES, "handle = open(target"));
    assert_eq!(error.kind, "IndexError", "{error}");
    finishes(&mut debuggee, &mut Unreported);
}

/// a program that opens five files of its own, one per pass
const LOOPS: &str = r#"import pathlib

HERE = pathlib.Path(__file__).parent
for index in range(1, 6):
    (HERE / "pass").write_text(str(index))
    open(str(HERE / f"loop{index}"), "w").close()
"#;

#[test]
fn a_hit_count_counts_the_events_its_condition_lets_through() {
    let fixture = Fixture::new("loops", LOOPS);
    let mut debuggee = launch(&fixture);
    armed(
        &mut debuggee,
        vec![
            Catchpoint::on(1, "open")
                .when("'loop' in str(args[0])")
                .counting(HitCondition::Exactly {
                    count: NonZeroU32::new(3).expect("3 is not zero"),
                }),
        ],
    );
    let stop = stops(&mut debuggee, &mut Unreported);
    caught(&stop);
    let pass = std::fs::read_to_string(fixture.directory().join("pass"))
        .expect("the program wrote its pass before opening");
    assert_eq!(
        pass, "3",
        "the third qualifying event is the one that stops"
    );
    assert!(!fixture.directory().join("loop3").exists());
    finishes(&mut debuggee, &mut Unreported);
}

#[test]
fn a_logging_catchpoint_says_the_event_and_lets_the_program_run() {
    let fixture = Fixture::new("loops", LOOPS);
    let mut debuggee = launch(&fixture);
    armed(
        &mut debuggee,
        vec![
            Catchpoint::on(7, "open")
                .when("'loop' in str(args[0])")
                .logging("{event} {args[1]}"),
        ],
    );
    let mut logs = Logs::default();
    finishes(&mut debuggee, &mut logs);
    assert_eq!(logs.records.len(), 5, "{:?}", logs.records);
    for record in &logs.records {
        assert_eq!(record.breakpoint, 7);
        assert_eq!(record.caught.as_deref(), Some("open"));
        assert_eq!(record.message, "open w");
        assert_eq!(record.line, line_of(LOOPS, "open(str(HERE"));
    }
    assert_eq!(
        logs.records
            .iter()
            .map(|record| record.hit)
            .collect::<Vec<_>>(),
        [1, 2, 3, 4, 5]
    );
}

#[test]
fn a_catchpoint_that_suspends_nothing_counts_and_runs_on() {
    let fixture = Fixture::new("loops", LOOPS);
    let mut debuggee = launch(&fixture);
    armed(
        &mut debuggee,
        vec![
            Catchpoint::on(1, "open")
                .when("'loop' in str(args[0])")
                .suspending(Suspend::None),
        ],
    );
    finishes(&mut debuggee, &mut Unreported);
    assert!(fixture.directory().join("loop5").exists());
}

#[test]
fn a_name_cpython_does_not_raise_is_refused_and_a_custom_one_is_armed_unchecked() {
    let fixture = Fixture::new(
        "custom",
        "import sys\nsys.audit('myapp.charged', 42, 'gbp')\nprint('done')\n",
    );
    let mut debuggee = launch(&fixture);
    let resolved = debuggee
        .set_catchpoints(vec![
            Catchpoint::on(1, "socket.conect"),
            Catchpoint::on(2, "cpython.run_file"),
            Catchpoint::on(3, "myapp.charged").custom(),
            Catchpoint::on(3, "open"),
            Catchpoint::on(5, "socket.*"),
            Catchpoint::on(6, "open").when("args["),
        ])
        .expect("the catchpoints were answered");
    let arming: Vec<&Arming> = resolved.iter().map(|resolved| &resolved.arming).collect();

    let Arming::Refused {
        reason: Uncatchable::NoSuchEvent { nearest, .. },
    } = arming[0]
    else {
        panic!(
            "a misspelled event has to be refused, and was {}",
            arming[0]
        );
    };
    assert_eq!(nearest.first().map(String::as_str), Some("socket.connect"));
    assert!(matches!(
        arming[1],
        Arming::Refused {
            reason: Uncatchable::NeverWhileTheProgramRuns { .. }
        }
    ));
    assert!(
        matches!(arming[2], Arming::Unchecked { .. }),
        "{}",
        arming[2]
    );
    assert!(matches!(
        arming[3],
        Arming::Refused {
            reason: Uncatchable::SameId
        }
    ));
    let Arming::Armed { covers, .. } = arming[4] else {
        panic!(
            "a family cpython raises has to be armed, and was {}",
            arming[4]
        );
    };
    assert!(covers.contains(&"socket.connect".to_string()));
    assert!(matches!(
        arming[5],
        Arming::Refused {
            reason: Uncatchable::ConditionInvalid { .. }
        }
    ));

    let stop = stops(&mut debuggee, &mut Unreported);
    let (catchpoints, event, arguments, _, line) = caught(&stop);
    assert_eq!((catchpoints, event), (&[3][..], "myapp.charged"));
    assert_eq!(line, 2);
    assert_eq!(arguments.len(), 2);
    finishes(&mut debuggee, &mut Unreported);
}

/// a module whose body is a side effect
const LATE: &str = r#"import pathlib
pathlib.Path(__file__).with_name("late_ran").write_text("ran")
"#;

/// a module imported on another thread while the first is held
const OTHER: &str = "VALUE = 1\n";

/// a program that imports one module while another thread imports another
const IMPORTS: &str = r#"import pathlib
import threading

HERE = pathlib.Path(__file__).parent


def elsewhere():
    (HERE / "other_started").write_text("started")
    import other
    (HERE / "other_finished").write_text(str(other.VALUE))


thread = threading.Thread(target=elsewhere)
import late
thread.start()
thread.join()
"#;

/// wait until a file the program writes appears
fn appears(path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !path.exists() {
        assert!(
            Instant::now() < deadline,
            "{} never appeared while the other thread was meant to be running",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn a_catch_inside_an_import_says_the_module_lock_it_holds() {
    let fixture = Fixture::new("imports", IMPORTS);
    fixture.sibling("late", LATE);
    fixture.sibling("other", OTHER);
    let mut debuggee = launch(&fixture);
    armed(
        &mut debuggee,
        vec![Catchpoint::on(1, "open").when("str(args[0]).endswith('late.py')")],
    );

    // the import system opening the module's source, which it does holding
    // the module's lock
    let stop = stops(&mut debuggee, &mut Unreported);
    let (_, event, _, file, _) = caught(&stop);
    assert_eq!(event, "open");
    assert!(
        file.contains("importlib"),
        "the frame that opens a module's source is the import system's, and was {file}"
    );
    assert_eq!(
        stop.holding,
        vec![Holding::ImportSystem {
            module: Some("late".to_string())
        }]
    );
    assert!(!fixture.directory().join("late_ran").exists());
    finishes(&mut debuggee, &mut Unreported);
    assert!(fixture.directory().join("late_ran").exists());
}

#[test]
fn a_catch_on_import_says_whether_it_holds_the_module_lock_and_another_thread_imports_meanwhile() {
    // the thread is started before the import here, so the other import runs
    // while this one is held
    let source = IMPORTS.replace("import late\nthread.start()", "thread.start()\nimport late");
    let fixture = Fixture::new("imports", &source);
    fixture.sibling("late", LATE);
    fixture.sibling("other", OTHER);
    let mut debuggee = launch(&fixture);
    armed(
        &mut debuggee,
        vec![Catchpoint::on(1, "import").when("args[0] == 'late'")],
    );

    let stop = stops(&mut debuggee, &mut Unreported);
    let (_, event, arguments, file, line) = caught(&stop);
    assert_eq!(event, "import");
    assert!(format!("{:?}", arguments.first()).contains("late"));

    // where cpython raises `import` moved in 3.15. through 3.14 it is
    // `import_find_and_load` in `Python/import.c`, before the import system
    // takes the module's lock, so the innermost frame is the importing line and
    // the stop holds nothing. from 3.15 it is `sys.audit` in
    // `_find_and_load_unlocked`, in `Lib/importlib/_bootstrap.py`, which runs
    // under the lock — so the frame is the import system's and the stop holds
    // `late`. this fails when either release moves it again
    if interpreter().version.minor < 15 {
        assert_eq!(Path::new(file), fixture.path());
        assert_eq!(line, line_of(&source, "import late"));
        assert_eq!(stop.holding, Vec::new());
    } else {
        assert_eq!(file, "<frozen importlib._bootstrap>");
        assert_eq!(
            stop.holding,
            vec![Holding::ImportSystem {
                module: Some("late".to_string())
            }]
        );
    }
    // and either way the lock is one module's: an import of another goes on
    appears(&fixture.directory().join("other_finished"));
    assert!(!fixture.directory().join("late_ran").exists());
    finishes(&mut debuggee, &mut Unreported);
}

/// a program with a function to stop in and nothing that reads frames itself
const STOPS_IN: &str = "def work(value):
    doubled = value * 2
    return doubled


work(1)
";

#[test]
fn bpd_reading_the_program_at_a_stop_is_not_the_program_raising_events() {
    let fixture = Fixture::new("stops_in", STOPS_IN);
    let mut debuggee = launch(&fixture);
    debuggee
        .set_breakpoints(vec![bpd_core::SourceBreakpoint::at(
            1,
            fixture.path(),
            line_of(STOPS_IN, "return doubled"),
        )])
        .expect("the breakpoint was answered");
    // every one of these is raised by bpd describing a stop: `sys._getframe`
    // and `object.__getattr__` reading frames, `compile` and `exec` evaluating
    armed(
        &mut debuggee,
        vec![
            Catchpoint::on(1, "sys._getframe"),
            Catchpoint::on(2, "object.__getattr__"),
            Catchpoint::on(3, "compile"),
            Catchpoint::on(4, "exec"),
            Catchpoint::on(5, "sys._current_frames"),
        ],
    );

    let stop = stops(&mut debuggee, &mut Unreported);
    assert!(
        matches!(stop.reason, StopReason::Breakpoint { .. }),
        "{stop:?}"
    );
    let stack = debuggee.the_stack(None).expect("the stack was answered");
    let top = stack.frames[0].id;
    let evaluated = debuggee
        .evaluate(
            top,
            "__import__('sys')._getframe().f_code.co_name",
            Detail::default(),
        )
        .expect("the evaluation was answered");
    assert!(
        matches!(evaluated, Evaluated::Value { .. }),
        "{evaluated:?}"
    );
    debuggee
        .threads(Duration::from_millis(10))
        .expect("the threads were answered");
    finishes(&mut debuggee, &mut Unreported);
}

#[test]
fn catching_the_start_of_a_child_still_reports_it_and_the_child_runs() {
    let source = r#"import pathlib
import subprocess
import sys

marker = pathlib.Path(__file__).with_name("child_ran")
subprocess.run([sys.executable, "-c", f"open({str(marker)!r}, 'w').close()"], check=True)
"#;
    let fixture = Fixture::new("starts", source);
    let marker = fixture.directory().join("child_ran");
    let mut debuggee = launch(&fixture);
    armed(&mut debuggee, vec![Catchpoint::on(1, "subprocess.Popen")]);

    let mut children = Children::default();
    let stop = stops(&mut debuggee, &mut children);
    let (_, event, arguments, file, _) = caught(&stop);
    assert_eq!(event, "subprocess.Popen");
    assert!(file.ends_with("subprocess.py"), "{file}");
    assert!(
        format!("{arguments:?}").contains("-c"),
        "the arguments are the command line, and were {arguments:?}"
    );
    assert!(
        !marker.exists(),
        "the child ran while its parent was held before starting it"
    );

    finishes(&mut debuggee, &mut children);
    assert!(marker.exists(), "the child never ran");
    assert_eq!(
        children.started.len(),
        1,
        "the child is reported once whatever catches its start: {:?}",
        children.started
    );
}

#[test]
fn a_step_over_from_a_catch_lands_on_the_next_line_of_the_frame() {
    let fixture = Fixture::new("writes", WRITES);
    let mut debuggee = launch(&fixture);
    armed(
        &mut debuggee,
        vec![Catchpoint::on(1, "open").when("str(args[0]).endswith('made')")],
    );
    let stop = stops(&mut debuggee, &mut Unreported);
    caught(&stop);

    debuggee
        .the_step(bpd_core::StepKind::Over)
        .expect("the step was taken");
    let stepped = match debuggee.wait(&mut Unreported).expect("the step ran") {
        Running::Stopped { stop, .. } => stop,
        other => panic!("the step never landed: {other:?}"),
    };
    let StopReason::Stepped { file, line, .. } = &stepped.reason else {
        panic!("expected the step to land, got {stepped:?}");
    };
    assert_eq!(Path::new(file), fixture.path());
    assert_eq!(*line, line_of(WRITES, "handle.write"));
    assert!(fixture.directory().join("made").exists());
    finishes(&mut debuggee, &mut Unreported);
}

#[test]
fn a_jump_at_a_catch_is_refused_by_cpython_and_the_frame_stays() {
    let fixture = Fixture::new("writes", WRITES);
    let mut debuggee = launch(&fixture);
    armed(
        &mut debuggee,
        vec![Catchpoint::on(1, "open").when("str(args[0]).endswith('made')")],
    );
    let stop = stops(&mut debuggee, &mut Unreported);
    let (_, _, _, _, line) = caught(&stop);

    let top = debuggee
        .the_stack(Some(1))
        .expect("the stack was answered")
        .frames[0]
        .id;
    let jumped = debuggee
        .set_next_statement(top, line_of(WRITES, "handle.close"))
        .expect("the jump was answered");
    let Jump::Refused { error, .. } = &jumped.outcome else {
        panic!(
            "cpython assigns `f_lineno` only from a trace event, and an audit \
             hook is not one, yet the jump was {jumped:?}"
        );
    };
    assert_eq!(error.kind, "ValueError", "{error}");
    assert_eq!(jumped.at.line, line);
    finishes(&mut debuggee, &mut Unreported);
}

#[test]
fn every_event_a_program_raises_is_one_the_table_holds_for_its_release() {
    // a little of everything the standard library audits, so a release that
    // renames or adds an event this program reaches fails here rather than
    // being refused to a user who typed it correctly
    let source = r#"import json
import os
import pathlib
import socket
import subprocess
import sys
import tempfile

here = pathlib.Path(__file__).parent
(here / "data.json").write_text(json.dumps({"a": 1}))
json.loads((here / "data.json").read_text())
os.listdir(here)
os.rename(here / "data.json", here / "moved.json")
os.remove(here / "moved.json")
with tempfile.TemporaryDirectory() as scratch:
    os.mkdir(os.path.join(scratch, "made"))
try:
    socket.getaddrinfo("localhost", 80)
except OSError:
    pass
exec(compile("x = 1", "<made>", "exec"))
subprocess.run([sys.executable, "-c", "pass"], check=True)
sys.audit("myapp.own")
"#;
    let fixture = Fixture::new("everything", source);
    let mut debuggee = launch(&fixture);
    armed(
        &mut debuggee,
        vec![
            Catchpoint::on(1, "*")
                .logging("{event}")
                .suspending(Suspend::None),
        ],
    );
    let mut children = Children::default();
    let mut logs = LogsAndChildren {
        logs: Logs::default(),
        children: &mut children,
    };
    finishes(&mut debuggee, &mut logs);

    let minor = interpreter().version.minor;
    let table =
        bpd_core::catch::raised_on(minor).expect("this release is one the table was read from");
    let raised: std::collections::BTreeSet<&str> = logs
        .logs
        .records
        .iter()
        .map(|record| record.message.as_str())
        .collect();
    assert!(
        raised.contains("open") && raised.contains("subprocess.Popen"),
        "{raised:?}"
    );
    let unknown: Vec<&&str> = raised
        .iter()
        .filter(|event| !table.contains(event) && **event != "myapp.own")
        .collect();
    assert!(
        unknown.is_empty(),
        "cpython 3.{minor} raised events the table does not hold: {unknown:?}. \
         regenerate `crates/bpd_core/src/catch/events.rs` with \
         `scripts/audit_events.py`"
    );
}

/// a sink for a program that both logs and starts a child
struct LogsAndChildren<'a> {
    logs: Logs,
    children: &'a mut Children,
}

impl bpd_core::Reporting for LogsAndChildren<'_> {
    fn logged(&mut self, record: bpd_core::LogRecord) {
        self.logs.logged(record);
    }

    fn pausing(&mut self, running: Vec<u64>) {
        self.logs.pausing(running);
    }

    fn spawned(&mut self, child: bpd_core::Spawn) {
        self.children.spawned(child);
    }

    fn blind_to(&mut self, blindspot: bpd_core::Blindspot) {
        self.children.blind_to(blindspot);
    }

    fn attached(&mut self, session: bpd_core::SessionId) {
        self.children.attached(session);
    }

    fn recomposed(&mut self, recomposed: bpd_core::Recomposed) {
        self.logs.recomposed(recomposed);
    }

    fn unheld(&mut self, unheld: bpd_core::Unheld) {
        self.logs.unheld(unheld);
    }
}
