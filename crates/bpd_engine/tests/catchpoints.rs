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
    Arming, CatchResolved, Catchpoint, Content, Detail, Evaluated, HitCondition, Holding, Jump,
    Missed, Part, Refusal, Running, Stop, StopReason, Suspend, Uncatchable,
};
use bpd_engine::{Debuggee, Launched};
use bpd_test::debuggee::{Fixture, line_of};
use bpd_test::reporting::{Catches, Children, Logs, Unreported};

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

/// what a catch stop at a line says, or a failure naming what it was instead
fn caught(stop: &Stop) -> (&[u32], &str, &[bpd_core::Value], &str, u32) {
    match &stop.reason {
        StopReason::Caught {
            catchpoints,
            event,
            arguments,
            file: Some(file),
            line: Some(line),
        } => (catchpoints, event, arguments, file, *line),
        other => panic!("expected a catch stop at a line, got {other:?}"),
    }
}

/// what a catch stop on a thread with no python frame says, or a failure
/// naming what it was instead
fn caught_at_no_line(stop: &Stop) -> (&[u32], &str, &[bpd_core::Value]) {
    match &stop.reason {
        StopReason::Caught {
            catchpoints,
            event,
            arguments,
            file: None,
            line: None,
        } => (catchpoints, event, arguments),
        other => panic!("expected a catch stop with no frame, got {other:?}"),
    }
}

/// resume everything and require the program to exit with `code`
fn exits_with(debuggee: &mut Debuggee, reporting: &mut dyn bpd_core::Reporting, code: i32) {
    debuggee.resume_all().expect("the debuggee was resumed");
    match debuggee
        .wait(reporting)
        .expect("the debuggee was waited on")
    {
        Running::Exited { status, .. } => assert_eq!(status.code(), Some(code), "{status}"),
        other => panic!("expected the program to exit, got {other:?}"),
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
    assert_eq!(*line, Some(line_of(WRITES, "handle = open(target")));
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
        assert_eq!(record.line, Some(line_of(LOOPS, "open(str(HERE")));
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
    // a child is reported by the agent's `children`, which is built on unix only:
    // windows has no `fork` and the `exec` half was never built there, so a
    // child is not reported at all and only that it ran is asserted
    #[cfg(unix)]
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
    let platform = bpd_core::catch::Release {
        major: 3,
        minor,
        platform: std::env::consts::OS,
        compiled_without: &[],
    };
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
    // and every one is an event the table says this platform raises: one it
    // read as another platform's would be refused to a user who typed it
    let elsewhere: Vec<&&str> = raised
        .iter()
        .filter(|event| **event != "myapp.own")
        .filter(|event| bpd_core::catch::covered(&Catchpoint::on(1, **event), platform).is_err())
        .collect();
    assert!(
        elsewhere.is_empty(),
        "cpython 3.{minor} on {} raised events the table refuses here: {elsewhere:?}",
        std::env::consts::OS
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

    fn missed(&mut self, missed: Missed) {
        self.logs.missed(missed);
    }

    fn unheld(&mut self, unheld: bpd_core::Unheld) {
        self.logs.unheld(unheld);
    }
}

/// a program that raises an event of its own, handing its catchpoint a
/// function of the program's to call
const AUDITS_A_CALLBACK: &str = "import sys


def callback(value):
    seen = value
    return False


sys.audit('myapp.ask', 1, callback)
after = callback(2)
print('done')
";

#[test]
fn a_step_in_over_an_event_lands_where_it_would_without_its_catchpoints_condition() {
    // the condition calls a function of the program's, and that call is bpd's:
    // its lines are not where a step in from the event's line lands. it landed
    // in `callback`, reached from the condition, and a dev build of the agent
    // aborted there on `!evaluating()`
    let fixture = Fixture::new("audits_a_callback", AUDITS_A_CALLBACK);
    let mut debuggee = launch(&fixture);
    debuggee
        .set_breakpoints(vec![bpd_core::SourceBreakpoint::at(
            1,
            fixture.path(),
            line_of(AUDITS_A_CALLBACK, "sys.audit('myapp.ask'"),
        )])
        .expect("the breakpoint was answered");
    armed(
        &mut debuggee,
        vec![
            Catchpoint::on(1, "myapp.ask")
                .custom()
                .when("args[1](args[0])")
                .logging("{args[1](args[0])}"),
        ],
    );
    let stop = stops(&mut debuggee, &mut Unreported);
    assert!(
        matches!(stop.reason, StopReason::Breakpoint { .. }),
        "{stop:?}"
    );

    debuggee
        .the_step(bpd_core::StepKind::In)
        .expect("the step was taken");
    let landed = match debuggee.wait(&mut Unreported).expect("the step ran") {
        Running::Stopped { stop, .. } => stop,
        other => panic!("the step never landed: {other:?}"),
    };
    let StopReason::Stepped { file, line, .. } = &landed.reason else {
        panic!("expected the step to land, got {landed:?}");
    };
    assert_eq!(Path::new(file), fixture.path());
    assert_eq!(
        *line,
        line_of(AUDITS_A_CALLBACK, "after = callback(2)"),
        "a step in from a line that calls only a builtin lands on the next line"
    );
    finishes(&mut debuggee, &mut Unreported);
}

#[test]
fn a_breakpoint_in_a_function_a_catchpoints_condition_calls_is_hit_only_by_the_program() {
    let fixture = Fixture::new("audits_a_callback", AUDITS_A_CALLBACK);
    let mut debuggee = launch(&fixture);
    debuggee
        .set_breakpoints(vec![bpd_core::SourceBreakpoint::at(
            1,
            fixture.path(),
            line_of(AUDITS_A_CALLBACK, "seen = value"),
        )])
        .expect("the breakpoint was answered");
    armed(
        &mut debuggee,
        vec![
            Catchpoint::on(1, "myapp.ask")
                .custom()
                .when("args[1](args[0])"),
        ],
    );

    let stop = stops(&mut debuggee, &mut Unreported);
    assert!(
        matches!(stop.reason, StopReason::Breakpoint { .. }),
        "{stop:?}"
    );
    let top = debuggee
        .the_stack(Some(1))
        .expect("the stack was answered")
        .frames[0]
        .id;
    let Evaluated::Value { value } = debuggee
        .evaluate(top, "value", Detail::default())
        .expect("the evaluation was answered")
    else {
        panic!("`value` is a local of the frame the breakpoint is in");
    };
    assert!(
        matches!(&value.content, Content::Int { text, .. } if text == "2"),
        "the first hit is the program's own call, not the condition's: {value:?}"
    );
    finishes(&mut debuggee, &mut Unreported);
}

/// a program that opens a file from code whose `co_filename` is not utf-8
const SURROGATE: &str = r#"import os
import sys

code = compile("open(os.devnull).close()", "caf\udce9.py", "exec")
try:
    exec(code, {"os": os})
except BaseException as error:
    print("the program saw", type(error).__name__, error, file=sys.stderr)
    sys.exit(7)
"#;

#[test]
fn a_file_name_utf8_cannot_hold_is_written_as_cpython_writes_it_and_never_fails_the_program() {
    // the condition reads nothing but the event, so what is under test is
    // bpd reading where the event was raised from
    let fixture = Fixture::new("surrogate", SURROGATE);
    let mut debuggee = launch(&fixture);
    armed(
        &mut debuggee,
        vec![Catchpoint::on(1, "open").when("args[0] == __import__('os').devnull")],
    );
    let stop = stops(&mut debuggee, &mut Unreported);
    let (_, event, _, file, line) = caught(&stop);
    assert_eq!(event, "open");
    // `backslashreplace`, as cpython's own traceback writes it
    assert_eq!(file, "caf\\udce9.py");
    assert_eq!(line, 1);
    let stack = debuggee.the_stack(None).expect("the stack was answered");
    assert_eq!(stack.frames[0].file, "caf\\udce9.py");
    finishes(&mut debuggee, &mut Unreported);

    // and a catchpoint that does not stop is not a failure of the program's
    // `open` either. it was `UnicodeEncodeError`, raised into the call
    let fixture = Fixture::new("surrogate", SURROGATE);
    let mut debuggee = launch(&fixture);
    armed(&mut debuggee, vec![Catchpoint::on(1, "open").when("False")]);
    finishes(&mut debuggee, &mut Unreported);
}

/// a program that removes a file from a thread started on a builtin, which has
/// no python frame
const FRAMELESS_THREAD: &str = r#"import _thread
import os
import time

path = os.path.join(os.path.dirname(__file__), "victim")
_thread.start_new_thread(os.remove, (path,))
while os.path.exists(path):
    time.sleep(0.01)
"#;

/// a program whose `atexit` callback is a builtin, which runs with no frame
const FRAMELESS_ATEXIT: &str = r#"import atexit
import os

path = os.path.join(os.path.dirname(__file__), "victim")
atexit.register(os.remove, path)
"#;

#[test]
fn an_event_on_a_thread_with_no_python_frame_is_held_at_no_line() {
    for (name, source) in [
        ("frameless_thread", FRAMELESS_THREAD),
        ("frameless_atexit", FRAMELESS_ATEXIT),
    ] {
        let fixture = Fixture::new(name, source);
        let victim = fixture.directory().join("victim");
        std::fs::write(&victim, "x").expect("the scratch directory is writable");
        let mut debuggee = launch(&fixture);
        armed(
            &mut debuggee,
            vec![Catchpoint::on(1, "os.remove").when("'victim' in str(args[0])")],
        );

        let stop = stops(&mut debuggee, &mut Unreported);
        let (catchpoints, event, arguments) = caught_at_no_line(&stop);
        assert_eq!((catchpoints, event), (&[1][..], "os.remove"), "{name}");
        assert!(format!("{arguments:?}").contains("victim"), "{arguments:?}");
        assert!(
            victim.exists(),
            "{name}: the file was gone while the program was held before removing it"
        );
        let stack = debuggee.the_stack(None).expect("the stack was answered");
        assert!(stack.frames.is_empty(), "{name}: {:?}", stack.frames);

        // a step has no line to start from, and the thread stays held
        let refused = debuggee.the_step(bpd_core::StepKind::Over);
        assert!(
            matches!(
                refused,
                Err(bpd_engine::Error::Session(bpd_core::Error::Refused {
                    reason: Refusal::NoFrameToStepFrom { .. }
                }))
            ),
            "{name}: {refused:?}"
        );
        assert!(
            victim.exists(),
            "{name}: the refused step let the thread go"
        );

        finishes(&mut debuggee, &mut Unreported);
        assert!(
            !victim.exists(),
            "{name}: the program never removed the file"
        );
    }
}

#[test]
fn the_print_of_an_uncaught_exception_is_caught_at_sys_excepthook() {
    let fixture = Fixture::new("raises", "value = 1\nraise ValueError('boom')\n");
    let mut debuggee = launch(&fixture);
    armed(&mut debuggee, vec![Catchpoint::on(1, "sys.excepthook")]);

    let stop = stops(&mut debuggee, &mut Unreported);
    // no frame of the program's is left when cpython prints what it did not
    // catch, under bpd or without it
    let (_, event, arguments) = caught_at_no_line(&stop);
    assert_eq!(event, "sys.excepthook");
    assert_eq!(
        arguments.get(2).map(|value| value.kind.as_str()),
        Some("ValueError"),
        "`sys.excepthook` is raised with the hook, the type, the exception and \
         its traceback: {arguments:?}"
    );
    exits_with(&mut debuggee, &mut Unreported, 1);
}

#[test]
fn an_event_a_subinterpreter_raises_is_said_once_rather_than_skipped() {
    let source = r#"import _interpreters
import os

marker = os.path.join(os.path.dirname(__file__), "made_by_the_subinterpreter")
interpreter = _interpreters.create()
for _ in range(3):
    _interpreters.run_string(interpreter, f"open({marker!r}, 'w').close()")
_interpreters.destroy(interpreter)
open(marker).close()
"#;
    let fixture = Fixture::new("subinterpreter", source);
    let mut debuggee = launch(&fixture);
    armed(
        &mut debuggee,
        vec![Catchpoint::on(1, "open").when("'made_by' in str(args[0])")],
    );

    let mut said = Catches::default();
    // the main interpreter's own `open` of it, at the end, is the one held
    let stop = stops(&mut debuggee, &mut said);
    let (_, _, _, _, line) = caught(&stop);
    assert_eq!(line, line_of(source, "open(marker).close()"));
    finishes(&mut debuggee, &mut said);

    let [
        Missed::InASubinterpreter {
            catchpoints,
            event,
            interpreter,
        },
    ] = said.missed.as_slice()
    else {
        panic!(
            "three opens in one subinterpreter are said once, and were {:?}",
            said.missed
        );
    };
    assert_eq!((catchpoints.as_slice(), event.as_str()), (&[1][..], "open"));
    assert_ne!(*interpreter, 0, "0 is the main interpreter");
}

#[test]
fn the_interpreter_state_events_never_reach_the_main_interpreters_hook() {
    // the cpython behaviour `NOT_WHERE_BPD_HOLDS` is written from, measured
    // without bpd: a hook added in the main interpreter sees neither, because
    // cpython raises both with no thread state or with the new interpreter's
    let source = r#"import _interpreters
import sys

seen = []
sys.addaudithook(lambda event, args: seen.append(event))
interpreter = _interpreters.create()
_interpreters.run_string(interpreter, "pass")
_interpreters.destroy(interpreter)
print(sorted({event for event in seen if event.startswith("cpython.PyInterpreterState")}))
"#;
    let fixture = Fixture::new("interpreter_state", source);
    let ran = std::process::Command::new(&interpreter().executable)
        .arg(fixture.path())
        .output()
        .expect("the interpreter ran");
    assert!(ran.status.success(), "{ran:?}");
    assert_eq!(
        String::from_utf8_lossy(&ran.stdout).trim(),
        "[]",
        "cpython now raises an interpreter state event where the main \
         interpreter's hook sees it, and bpd refuses a catchpoint on it"
    );

    let mut debuggee = launch(&fixture);
    let resolved = debuggee
        .set_catchpoints(vec![
            Catchpoint::on(1, "cpython.PyInterpreterState_New"),
            Catchpoint::on(2, "cpython.PyInterpreterState_Clear"),
        ])
        .expect("the catchpoints were answered");
    for one in &resolved {
        assert!(
            matches!(
                one.arming,
                Arming::Refused {
                    reason: Uncatchable::NotWhereBpdHolds { .. }
                }
            ),
            "{}",
            one.arming
        );
    }
    finishes(&mut debuggee, &mut Unreported);
}

#[test]
fn an_event_only_another_platform_raises_is_refused_and_a_family_covers_this_ones() {
    let fixture = Fixture::new("plain", "print('ran')\n");
    let mut debuggee = launch(&fixture);
    let resolved = debuggee
        .set_catchpoints(vec![
            Catchpoint::on(1, "winreg.OpenKey"),
            Catchpoint::on(2, "fcntl.flock"),
            Catchpoint::on(3, "os.*"),
        ])
        .expect("the catchpoints were answered");
    let (here, elsewhere) = if cfg!(windows) {
        (&resolved[0], &resolved[1])
    } else {
        (&resolved[1], &resolved[0])
    };
    assert!(
        matches!(here.arming, Arming::Armed { .. }),
        "{}",
        here.arming
    );
    assert!(
        matches!(
            elsewhere.arming,
            Arming::Refused {
                reason: Uncatchable::NotOnThisPlatform { .. }
            }
        ),
        "{}",
        elsewhere.arming
    );
    let Arming::Armed { covers, .. } = &resolved[2].arming else {
        panic!(
            "`os.*` is a family this platform raises: {}",
            resolved[2].arming
        );
    };
    assert!(covers.contains(&"os.remove".to_string()));
    assert_eq!(
        covers.contains(&"os.startfile".to_string()),
        cfg!(windows),
        "`os.startfile` is raised on windows alone"
    );
    finishes(&mut debuggee, &mut Unreported);
}

#[test]
fn each_catchpoints_condition_has_a_namespace_of_its_own() {
    // the first condition binds `args`. in a namespace the second shares, the
    // second reads that `args` and raises, rather than reading the event's
    let fixture = Fixture::new("namespaces", "import sys\nsys.audit('myapp.both', 'a')\n");
    let mut debuggee = launch(&fixture);
    armed(
        &mut debuggee,
        vec![
            Catchpoint::on(1, "myapp.both")
                .custom()
                .when("(args := 5) and False"),
            Catchpoint::on(2, "myapp.both")
                .custom()
                .when("args[0] == 'a'"),
        ],
    );
    let stop = stops(&mut debuggee, &mut Unreported);
    let (catchpoints, ..) = caught(&stop);
    assert_eq!(catchpoints, [2]);
    finishes(&mut debuggee, &mut Unreported);
}

/// a program that imports `dis` for itself and is held part way through it,
/// as `importlib` leaves a module while its body runs: in `sys.modules`, under
/// `__spec__._initializing`, holding what the body has got to — here, nothing
const IMPORTS_DIS: &str = r#"import importlib.util
import sys

sys.modules.pop("dis", None)
spec = importlib.util.find_spec("dis")
module = importlib.util.module_from_spec(spec)
sys.modules["dis"] = module
spec._initializing = True
sys.audit("myapp.loading", spec.name)
spec.loader.exec_module(module)
spec._initializing = False
print(hasattr(module, "get_instructions"))
"#;

/// the refusal an answer was, or a failure naming what it was instead
fn could_not_answer<T: std::fmt::Debug>(answer: bpd_engine::Result<T>) -> String {
    match answer {
        Err(bpd_engine::Error::Session(bpd_core::Error::Refused {
            reason: Refusal::CouldNotAnswer { error, .. },
        })) => error.message,
        other => panic!("expected the request refused with its cause, got {other:?}"),
    }
}

#[test]
fn step_in_targets_never_read_the_programs_half_run_dis_and_say_why_they_cannot() {
    // a `dis` bpd imported at the stop was the program's half-run one, and the
    // targets were refused with its `AttributeError`
    let fixture = Fixture::new("imports_dis", IMPORTS_DIS);
    let mut debuggee = launch(&fixture);
    armed(
        &mut debuggee,
        vec![Catchpoint::on(1, "myapp.loading").custom()],
    );
    let stop = stops(&mut debuggee, &mut Unreported);
    caught(&stop);
    let top = debuggee
        .the_stack(Some(1))
        .expect("the stack was answered")
        .frames[0]
        .id;
    let why = could_not_answer(debuggee.step_in_targets(top));
    assert!(why.contains("part way through importing `dis`"), "{why}");
    finishes(&mut debuggee, &mut Unreported);

    // and a `dis` bpd took before the program began its own is the one it
    // reads, whatever the program does to `sys.modules` after
    let fixture = Fixture::new("imports_dis", IMPORTS_DIS);
    let mut debuggee = launch(&fixture);
    debuggee
        .set_breakpoints(vec![bpd_core::SourceBreakpoint::at(
            1,
            fixture.path(),
            line_of(IMPORTS_DIS, "spec = importlib.util.find_spec"),
        )])
        .expect("the breakpoint was answered");
    let before = stops(&mut debuggee, &mut Unreported);
    assert!(
        matches!(before.reason, StopReason::Breakpoint { .. }),
        "{before:?}"
    );
    let top = debuggee
        .the_stack(Some(1))
        .expect("the stack was answered")
        .frames[0]
        .id;
    debuggee
        .step_in_targets(top)
        .expect("the targets before the program's import were answered");
    debuggee
        .set_breakpoints(Vec::new())
        .expect("the breakpoint was cleared");
    armed(
        &mut debuggee,
        vec![Catchpoint::on(1, "myapp.loading").custom()],
    );
    let stop = stops(&mut debuggee, &mut Unreported);
    let (_, _, _, _, line) = caught(&stop);
    assert_eq!(line, line_of(IMPORTS_DIS, "sys.audit(\"myapp.loading\""));
    let top = debuggee
        .the_stack(Some(1))
        .expect("the stack was answered")
        .frames[0]
        .id;
    let targets = debuggee
        .step_in_targets(top)
        .expect("the targets were answered");
    assert_eq!(
        targets
            .iter()
            .map(|target| target.label.as_str())
            .collect::<Vec<_>>(),
        ["sys.audit"]
    );
    finishes(&mut debuggee, &mut Unreported);
}

#[test]
fn step_in_targets_at_the_programs_import_of_dis_never_import_it_for_the_program() {
    // through 3.14 `import` is raised from `Python/import.c` before the module
    // exists, with the importing line innermost: `dis` imported then would be
    // the program's import run by bpd. from 3.15 it is raised in
    // `Lib/importlib/_bootstrap.py`, and the innermost frame is the import
    // system's, which has no calls to read
    if interpreter().version.minor >= 15 {
        return;
    }
    let source = "import sys\nimport dis\nprint('dis' in sys.modules)\n";
    let fixture = Fixture::new("imports_dis", source);
    let mut debuggee = launch(&fixture);
    armed(
        &mut debuggee,
        vec![Catchpoint::on(1, "import").when("args[0] == 'dis'")],
    );
    let stop = stops(&mut debuggee, &mut Unreported);
    let (_, _, _, _, line) = caught(&stop);
    assert_eq!(line, line_of(source, "import dis"));
    let top = debuggee
        .the_stack(Some(1))
        .expect("the stack was answered")
        .frames[0]
        .id;
    let why = could_not_answer(debuggee.step_in_targets(top));
    assert!(why.contains("held at the program's `import dis`"), "{why}");
    finishes(&mut debuggee, &mut Unreported);
}

#[test]
fn an_event_this_build_was_compiled_without_is_refused_and_one_it_has_is_armed() {
    // ground truth from outside bpd: whether the interpreter has the function
    // whose C implementation raises the event, which cpython compiles under
    // the same preprocessor test as the call. `os.getxattr` is under
    // `USE_XATTRS`, which `Modules/posixmodule.c` defines only on linux
    let has = std::process::Command::new(&interpreter().executable)
        .args(["-I", "-c", "import os; print(hasattr(os, 'getxattr'))"])
        .output()
        .expect("the interpreter ran");
    let has = match String::from_utf8_lossy(&has.stdout).trim() {
        "True" => true,
        "False" => false,
        other => panic!("the interpreter answered {other:?}"),
    };

    let fixture = Fixture::new("plain", "print('ran')\n");
    let mut debuggee = launch(&fixture);
    let resolved = debuggee
        .set_catchpoints(vec![
            Catchpoint::on(1, "os.getxattr"),
            Catchpoint::on(2, "os.*"),
            Catchpoint::on(3, "os.getxattr").custom(),
        ])
        .expect("the catchpoints were answered");
    if has || cfg!(windows) {
        assert!(
            matches!(resolved[0].arming, Arming::Armed { .. }),
            "{}",
            resolved[0].arming
        );
    } else {
        assert!(
            matches!(
                resolved[0].arming,
                Arming::Refused {
                    reason: Uncatchable::NotInThisBuild { .. }
                }
            ),
            "{}",
            resolved[0].arming
        );
    }
    let Arming::Armed { covers, .. } = &resolved[1].arming else {
        panic!(
            "`os.*` is a family every build raises: {}",
            resolved[1].arming
        );
    };
    assert_eq!(
        covers.contains(&"os.getxattr".to_string()),
        has || cfg!(windows),
        "{covers:?}"
    );
    assert!(covers.contains(&"os.remove".to_string()));
    // the program's own, through `sys.audit`, is the program's to raise
    assert!(
        matches!(resolved[2].arming, Arming::Unchecked { .. }),
        "{}",
        resolved[2].arming
    );
    finishes(&mut debuggee, &mut Unreported);
}

/// a program run by an interpreter whose `sys.base_exec_prefix` names a
/// directory that is not there, as an interpreter whose base was moved away
/// after it started has. a `sitecustomize` of the program's, found on the end
/// of its `PYTHONPATH`, says so before bpd's agent arms
const MOVED_AWAY: &str = "import sys\nprint(sys.base_exec_prefix)\nreached = True\n";

#[cfg(unix)]
#[test]
fn a_prefix_that_cannot_be_resolved_refuses_only_a_catchpoint_that_needs_the_build() {
    use std::os::unix::fs::PermissionsExt as _;

    let fixture = Fixture::new("moved_away", MOVED_AWAY);
    let site = fixture.directory().join("site");
    std::fs::create_dir(&site).expect("the fixture's directory is writable");
    let gone = fixture.directory().join("a prefix moved away");
    std::fs::write(
        site.join("sitecustomize.py"),
        format!(
            "import sys\nsys.base_exec_prefix = {:?}\n",
            gone.display().to_string()
        ),
    )
    .expect("the `sitecustomize` is written");
    let wrapper = fixture.directory().join("python");
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nPYTHONPATH=\"$PYTHONPATH:{}\" exec {:?} \"$@\"\n",
            site.display(),
            interpreter().to_start().display().to_string(),
        ),
    )
    .expect("the wrapper is written");
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755))
        .expect("the wrapper is made executable");
    let wrapped = Capabilities::probe(&wrapper).expect("the wrapper is an interpreter");

    // the program is debugged: it launches, stops at the entry, and stops at
    // a breakpoint
    let mut debuggee =
        match bpd_engine::launch(&wrapped, &bpd_engine::Program::Script(fixture.path()), &[]) {
            Ok(Launched::Stopped(debuggee)) => debuggee,
            Ok(Launched::ExitedBeforeStopping(status)) => {
                panic!("the debuggee exited with {status} instead of stopping")
            }
            Err(error) => panic!("the debuggee did not launch: {error}"),
        };
    debuggee
        .set_breakpoints(vec![bpd_core::SourceBreakpoint::at(
            1,
            fixture.path(),
            line_of(MOVED_AWAY, "reached = True"),
        )])
        .expect("the breakpoint was answered");

    // and a catchpoint on an event only C raises, which needs the build read,
    // is refused naming what could not be read. one the program raises itself
    // needs nothing of the build and is armed
    let resolved = debuggee
        .set_catchpoints(vec![
            Catchpoint::on(1, "fcntl.flock"),
            Catchpoint::on(2, "myapp.loading").custom(),
        ])
        .expect("the catchpoints were answered");
    match &resolved[0].arming {
        Arming::Refused {
            reason: Uncatchable::BuildUnread { reason },
        } => assert!(
            reason.contains(&gone.display().to_string()) && reason.contains("base_exec_prefix"),
            "{reason}"
        ),
        other => panic!("expected the build check refused with its cause, got {other}"),
    }
    assert!(
        matches!(resolved[1].arming, Arming::Unchecked { .. }),
        "{}",
        resolved[1].arming
    );

    let stop = stops(&mut debuggee, &mut Unreported);
    assert!(
        matches!(stop.reason, StopReason::Breakpoint { .. }),
        "{stop:?}"
    );
    finishes(&mut debuggee, &mut Unreported);
}
