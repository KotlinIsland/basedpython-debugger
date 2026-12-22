//! the debuggee is genuinely held before it has run anything
//!
//! "stopped at entry" is easy to claim and easy to get wrong — a debugger that
//! reported the stop a moment too late would look identical from the outside.
//! so the proof here is not the message: it is that a side effect on the
//! program's **first** line has not happened yet while the engine is holding it,
//! and has happened once it lets go

use std::ffi::OsString;

use std::process::ExitStatus;

use bpd_core::python::Capabilities;
use bpd_core::{Running, StopReason};
use bpd_test::debuggee::{Fixture, line_of};

/// the interpreter the built agent matches, or a failure saying how to get one
fn interpreter() -> &'static Capabilities {
    bpd_test::agent::matching_interpreter()
}

/// launch a fixture and require that it actually stopped
fn stopped(fixture: &Fixture, args: &[OsString]) -> bpd_engine::Debuggee {
    match bpd_engine::launch(
        interpreter(),
        &bpd_engine::Program::Script(fixture.path()),
        args,
    ) {
        Ok(bpd_engine::Launched::Stopped(debuggee)) => debuggee,
        Ok(bpd_engine::Launched::ExitedBeforeStopping(status)) => {
            panic!("the debuggee exited with {status} instead of stopping")
        }
        Err(error) => panic!("the debuggee did not launch: {error}"),
    }
}

/// resume a debuggee with no breakpoints set, which cannot stop again
fn to_exit(mut debuggee: bpd_engine::Debuggee) -> ExitStatus {
    match debuggee
        .run(&mut bpd_test::reporting::Unreported)
        .expect("the debuggee ran to completion")
    {
        Running::Exited {
            status, rebound, ..
        } => {
            assert!(rebound.is_empty(), "nothing was set, and got {rebound:?}");
            status
        }
        Running::Stopped { stop, .. } => {
            panic!("no breakpoints were set, and it stopped for {stop:?}")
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

/// a program whose very first statement is observable from outside the process
fn touches(marker: &std::path::Path) -> String {
    format!(
        "import pathlib\npathlib.Path({:?}).write_text('ran')\nprint('finished')\n",
        marker.display().to_string()
    )
}

#[test]
fn the_program_has_run_nothing_while_it_is_stopped() {
    let directory = tempfile::tempdir().expect("a temporary directory is available");
    let marker = directory.path().join("ran");
    let fixture = Fixture::new("first_line", &touches(&marker));

    let debuggee = stopped(&fixture, &[]);

    let held_now = debuggee.held();
    let [held] = held_now.as_slice() else {
        panic!("one thread is held at entry, and got {:?}", debuggee.held())
    };
    assert_eq!(held.reason, StopReason::Entry);
    assert_eq!(held.stop, 1, "the entry stop is the first stop there is");
    assert!(
        !marker.exists(),
        "the program's first statement had already run when the engine was told \
         it was stopped"
    );

    let status = to_exit(debuggee);
    assert!(status.success());
    assert!(
        marker.exists(),
        "the program did not run after being resumed"
    );
}

#[test]
fn the_exit_code_is_the_programs_own() {
    for code in [0, 3, 42] {
        let fixture = Fixture::new("exits", &format!("raise SystemExit({code})\n"));
        let debuggee = stopped(&fixture, &[]);

        let status = to_exit(debuggee);
        assert_eq!(status.code(), Some(code), "for a program exiting {code}");
    }
}

#[test]
fn the_programs_arguments_reach_it_untouched() {
    let fixture = Fixture::new("echo", "import sys; print(' '.join(sys.argv[1:]))\n");
    let arguments: Vec<OsString> = ["--flag", "-x", "a b", "--"]
        .iter()
        .map(Into::into)
        .collect();

    let debuggee = stopped(&fixture, &arguments);
    let status = to_exit(debuggee);

    // the arguments went to the debuggee's own stdout, which is inherited, so
    // the assertion here is that it ran at all — `bpd`'s own launch parity test
    // is what compares the text
    assert!(status.success());
}

/// a program whose main thread ends when it is told to, while the one it
/// started is held
const ENDS_BESIDE: &str = r"import threading

end = threading.Event()


def work():
    first = 1
    second = 2


threading.Thread(target=work).start()
end.wait()
";

#[test]
fn a_program_found_finishing_is_not_said_to_be_held_by_a_thread_let_go_since() {
    let fixture = Fixture::new("ends", ENDS_BESIDE);
    let mut debuggee = stopped(&fixture, &[]);
    let mut unheard = bpd_test::reporting::Unreported;
    let lines = ["first = 1", "second = 2"].map(|text| line_of(ENDS_BESIDE, text));
    debuggee
        .set_breakpoints(
            lines
                .iter()
                .zip(1..)
                .map(|(line, id)| bpd_core::SourceBreakpoint::at(id, fixture.path(), *line))
                .collect(),
        )
        .expect("the breakpoints were set");
    let held = match debuggee.run(&mut unheard).expect("it was run") {
        Running::Stopped { stop, .. } => stop,
        other => panic!("the thread stops at its first line: {other:?}"),
    };

    // the program is found finishing while this is answered, and nothing is
    // waiting to be told
    debuggee
        .dispatch(
            bpd_core::Addressed::unnamed(bpd_core::Request::Evaluate {
                frame: bpd_core::FrameId {
                    stop: held.stop,
                    depth: 0,
                },
                expression: "end.set() or __import__('time').sleep(1)".to_string(),
                detail: bpd_core::Detail::default(),
                statements: false,
            }),
            &mut unheard,
        )
        .expect("the thread is held, and answers");

    match debuggee.run(&mut unheard).expect("it was run") {
        Running::Stopped { stop, .. } => assert_eq!(stop.thread, held.thread),
        other => panic!(
            "the thread was let go and runs to its second breakpoint, and what \
             was said of it is {other:?}"
        ),
    }
    let ended = debuggee.run(&mut unheard).expect("it was run");
    assert!(matches!(ended, Running::Exited { .. }), "{ended:?}");
}

#[test]
fn a_program_is_over_when_it_ends_whatever_it_left_running() {
    // `close_fds=False` hands the child everything of this process's that can be
    // inherited, which is what `os.system` does too. a control connection among
    // it is open for as long as the child runs, and `os._exit` is an end that
    // says nothing on the connection first
    const LEAVES_ONE: &str = r#"import os, subprocess, sys

subprocess.Popen(
    [sys.executable, "-c", "import time; time.sleep(30)"],
    stdin=subprocess.DEVNULL,
    stdout=subprocess.DEVNULL,
    stderr=subprocess.DEVNULL,
    close_fds=False,
)
os._exit(3)
"#;
    let fixture = Fixture::new("leaves", LEAVES_ONE);
    let mut debuggee = stopped(&fixture, &[]);
    let began = std::time::Instant::now();
    // bpd says it is not debugging the child, which is not what is asked here
    match debuggee
        .run(&mut bpd_test::reporting::Children::default())
        .expect("the debuggee was resumed")
    {
        Running::Exited { status, .. } => assert_eq!(status.code(), Some(3)),
        other => panic!("the program ended, and was answered with {other:?}"),
    }
    assert!(
        began.elapsed() < std::time::Duration::from_secs(20),
        "the end of the program was found after {:?}, which is when what it left ended",
        began.elapsed()
    );
}
