//! `bpd attach` driven as a real process, against real programs bpd did not
//! start
//!
//! every target here is started by the test, not by bpd, and runs before bpd
//! arrives: what is under test is PEP 768 against a process that was already
//! there. on macos the `bpd` that attaches is a copy signed with the debugger
//! entitlement — see `bpd_test::attach` — and the one cargo built is the one
//! macos refuses, which is tested too
//!
//! attaching is built on linux and macos. on windows the one thing to test is
//! that it says so

use std::path::Path;
use std::process::{Command, Output, Stdio};
#[cfg(unix)]
use std::time::Duration;

#[cfg(unix)]
use bpd_core::python::{Capabilities, MINIMUM_ATTACH, RemoteDebug};
#[cfg(unix)]
use bpd_test::attach::{Target, attachable, bpd_that_can_attach};

/// the binary this test run built, not whatever `bpd` is on PATH
const BPD: &str = env!("CARGO_BIN_EXE_bpd");

/// a main thread looping in its module, and a second thread looping in a
/// function it will never call again
///
/// each loop calls only C — `os.access` and `time.sleep` — so the frame on top
/// of either thread, whenever it is sampled, is the loop's own.
/// `os.path.exists` is python, in `genericpath`, and a sample that caught the
/// worker inside it said so, correctly, and failed the test
#[cfg(unix)]
const LOOPING: &str = r#"import os, threading, time

def worker():
    while not os.access("go", os.F_OK):
        time.sleep(0.005)

threading.Thread(target=worker, name="worker").start()
print("ready", flush=True)
n = 0
while not os.access("go", os.F_OK):
    n += 1
    time.sleep(0.005)
print("done", flush=True)
"#;

fn attach(bpd: &Path, pid: u32) -> Output {
    Command::new(bpd)
        .args(["attach", &pid.to_string()])
        .stdin(Stdio::null())
        .output()
        .expect("the binary was built by the same cargo invocation as this test")
}

fn said(output: &Output) -> (String, String) {
    (
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

/// attach and require a refusal, returning what it said
#[cfg(unix)]
fn refused(bpd: &Path, pid: u32) -> String {
    let output = attach(bpd, pid);
    let (stdout, stderr) = said(&output);
    assert!(
        !output.status.success(),
        "attaching to pid {pid} was expected to be refused, and it said\n{stdout}{stderr}"
    );
    assert!(
        !stdout.contains("attached to pid"),
        "a refusal said it attached:\n{stdout}"
    );
    stderr
}

/// one way of starting a program with remote debugging off
#[cfg(unix)]
type Switch = fn(&mut Command);

#[cfg(unix)]
fn go(directory: &Path) {
    std::fs::write(directory.join("go"), "").expect("the marker can be written");
}

#[cfg(unix)]
fn interpreter() -> &'static Capabilities {
    bpd_test::agent::matching_interpreter()
}

#[cfg(unix)]
#[test]
fn bpd_attach_says_where_every_thread_is_and_gives_the_program_back_twice() {
    let bpd = bpd_that_can_attach(BPD.as_ref());
    let Some(interpreter) = attachable(&bpd) else {
        return;
    };
    let directory = tempfile::tempdir().expect("a temporary directory can be made");
    let mut target = Target::start(
        &interpreter.executable,
        directory.path(),
        LOOPING,
        &[],
        |_| {},
    );

    for attempt in 1..=2 {
        let output = attach(&bpd, target.pid());
        let (stdout, stderr) = said(&output);
        assert!(
            output.status.success(),
            "attach {attempt} failed:\n{stdout}{stderr}"
        );
        assert!(
            stdout.contains(&format!("attached to pid {}", target.pid())),
            "attach {attempt}:\n{stdout}"
        );
        // both threads, each where it really is: the main thread's loop in the
        // module and the worker's in its function
        assert!(
            stdout
                .lines()
                .any(|line| line.contains("target.py") && line.contains("in <module>")),
            "attach {attempt} did not find the main thread in its loop:\n{stdout}"
        );
        assert!(
            stdout
                .lines()
                .any(|line| line.contains("target.py") && line.contains("in worker")),
            "attach {attempt} did not find the worker thread:\n{stdout}"
        );
        assert!(
            stdout.contains(&format!("detached, and pid {} is running", target.pid())),
            "attach {attempt}:\n{stdout}"
        );
        assert!(target.running(), "attach {attempt} ended the program");
    }

    // the program carried on as it was, and ends on its own terms
    go(directory.path());
    target.until("done", Duration::from_mins(1));
    let status = target.ended();
    assert!(status.success(), "the program exited with {status}");
}

#[cfg(unix)]
#[test]
fn an_interpreter_older_than_3_14_is_refused_naming_its_version_and_the_minimum() {
    let bpd = bpd_that_can_attach(BPD.as_ref());
    for capabilities in bpd_test::discovered().all() {
        if capabilities.version >= MINIMUM_ATTACH {
            continue;
        }
        let directory = tempfile::tempdir().expect("a temporary directory can be made");
        let target = Target::start(
            &capabilities.executable,
            directory.path(),
            LOOPING,
            &[],
            |_| {},
        );
        let stderr = refused(&bpd, target.pid());
        let version = capabilities.version.to_string();
        // 3.13 carries the debug offsets and says which version it is; an
        // older one has none, and is not recognisable as an interpreter bpd
        // could attach to at all
        let minimum = format!("{}.{}", MINIMUM_ATTACH.major, MINIMUM_ATTACH.minor);
        let named = stderr.contains(&format!("runs python {version}"))
            && stderr.contains(&format!("needs {minimum} or newer"));
        let unrecognised = stderr.contains("is not a python process")
            && stderr.contains(&format!("needs python {minimum} or newer"));
        assert!(
            named || unrecognised,
            "python {version} was refused without its version and the minimum:\n{stderr}"
        );
        go(directory.path());
    }
}

#[cfg(unix)]
#[test]
fn remote_debugging_switched_off_is_refused_naming_both_switches() {
    let bpd = bpd_that_can_attach(BPD.as_ref());
    let Some(interpreter) = attachable(&bpd) else {
        return;
    };
    let switches: [(&str, Switch); 2] = [
        ("PYTHON_DISABLE_REMOTE_DEBUG", |command| {
            command.env("PYTHON_DISABLE_REMOTE_DEBUG", "1");
        }),
        ("-X disable-remote-debug", |command| {
            command.args(["-X", "disable-remote-debug"]);
        }),
    ];
    for (switch, configure) in switches {
        let directory = tempfile::tempdir().expect("a temporary directory can be made");
        let target = Target::start(
            &interpreter.executable,
            directory.path(),
            LOOPING,
            &[],
            configure,
        );
        let stderr = refused(&bpd, target.pid());
        assert!(
            stderr.contains("has remote debugging switched off")
                && stderr.contains("`PYTHON_DISABLE_REMOTE_DEBUG`")
                && stderr.contains("disable-remote-debug"),
            "{switch}:\n{stderr}"
        );
        go(directory.path());
    }

    // the refusal says the underscore spelling does nothing, and it does not:
    // cpython reads the option with hyphens only
    let directory = tempfile::tempdir().expect("a temporary directory can be made");
    let target = Target::start(
        &interpreter.executable,
        directory.path(),
        LOOPING,
        &[],
        |command| {
            command.args(["-X", "disable_remote_debug"]);
        },
    );
    let output = attach(&bpd, target.pid());
    let (stdout, stderr) = said(&output);
    assert!(
        output.status.success(),
        "`-X disable_remote_debug` switched remote debugging off after all:\n{stdout}{stderr}"
    );
    go(directory.path());
}

#[cfg(unix)]
#[test]
fn a_process_that_is_not_python_is_refused_naming_what_was_looked_in() {
    // bpd itself: a process that is certainly not python, built here, and so
    // not one macos protects the way it does its own binaries
    let mut waiting = Command::new(BPD)
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .expect("the binary was built by the same cargo invocation as this test");
    let stderr = refused(&bpd_that_can_attach(BPD.as_ref()), waiting.id());
    drop(waiting.stdin.take());
    drop(waiting.wait());
    assert!(
        stderr.contains(&format!("pid {} is not a python process", waiting.id()))
            && stderr.contains("and none holds a `PyRuntime` section"),
        "{stderr}"
    );
}

#[cfg(unix)]
#[test]
fn a_pid_with_no_process_is_refused() {
    let mut ended = Command::new(&interpreter().executable)
        .args(["-c", "pass"])
        .spawn()
        .expect("the interpreter starts");
    let pid = ended.id();
    let status = ended
        .wait()
        .expect("the interpreter is a child of this test");
    assert!(status.success());
    let stderr = refused(&bpd_that_can_attach(BPD.as_ref()), pid);
    assert!(
        stderr.contains(&format!("there is no process with pid {pid}")),
        "{stderr}"
    );
}

#[cfg(unix)]
#[test]
fn a_program_whose_debugger_tool_id_is_held_is_refused_naming_the_holder_and_left_running() {
    let bpd = bpd_that_can_attach(BPD.as_ref());
    let Some(interpreter) = attachable(&bpd) else {
        return;
    };
    let directory = tempfile::tempdir().expect("a temporary directory can be made");
    let script =
        format!("import sys\nsys.monitoring.use_tool_id(0, \"another debugger\")\n{LOOPING}");
    let mut target = Target::start(
        &interpreter.executable,
        directory.path(),
        &script,
        &[],
        |_| {},
    );
    let stderr = refused(&bpd, target.pid());
    assert!(
        stderr.contains("bpd's agent could not start in pid")
            && stderr.contains("tool id 0 is already held by `another debugger`"),
        "{stderr}"
    );
    assert!(target.running(), "the refusal ended the program");
    go(directory.path());
    assert!(target.ended().success());
}

#[cfg(unix)]
#[test]
fn every_interpreter_bpd_carries_no_agent_for_is_refused_naming_the_build_it_needs() {
    let bpd = bpd_that_can_attach(BPD.as_ref());
    let carried = interpreter().tag();
    for capabilities in bpd_test::discovered().supported() {
        if capabilities.version < MINIMUM_ATTACH
            || capabilities.remote_debug != RemoteDebug::Available
        {
            continue;
        }
        let directory = tempfile::tempdir().expect("a temporary directory can be made");
        let target = Target::start(
            &capabilities.executable,
            directory.path(),
            LOOPING,
            &[],
            |_| {},
        );
        let output = attach(&bpd, target.pid());
        let (stdout, stderr) = said(&output);
        // the one build a test run carries is the development one, built for
        // the interpreter `matching_interpreter` found. a launch hands that
        // build to any interpreter and lets its import refuse a mismatch; an
        // attach loads only a build stamped with the target's own tag
        if capabilities.tag() == carried {
            assert!(
                output.status.success(),
                "python {} has an agent and was refused:\n{stdout}{stderr}",
                capabilities.tag()
            );
        } else {
            assert!(
                !output.status.success()
                    && stderr.contains("bpd carries no agent for python")
                    && stderr.contains(&format!("tagged `{}`", capabilities.tag()))
                    && stderr.contains("cargo build -p bpd_agent"),
                "python {} (this bpd carries {carried}):\n{stdout}{stderr}",
                capabilities.tag()
            );
        }
        go(directory.path());
    }
}

#[cfg(target_os = "macos")]
#[test]
fn on_macos_a_bpd_without_the_debugger_entitlement_is_refused_naming_it_and_the_remedy() {
    let directory = tempfile::tempdir().expect("a temporary directory can be made");
    let mut target = Target::start(
        &interpreter().executable,
        directory.path(),
        LOOPING,
        &[],
        |_| {},
    );
    // the binary cargo linked, which is signed ad hoc with nothing
    let stderr = refused(BPD.as_ref(), target.pid());
    assert!(
        stderr.contains(&format!(
            "macos refused bpd a task port for pid {}",
            target.pid()
        )) && stderr.contains("is not signed with `com.apple.security.cs.debugger`")
            && stderr.contains(&format!(
                "codesign --force --sign - --entitlements crates/bpd/debugger.entitlements {BPD}"
            )),
        "{stderr}"
    );
    assert!(target.running());
    go(directory.path());
    assert!(target.ended().success());
}

/// a copy of the interpreter signed with the hardened runtime and without
/// `get-task-allow`, which is how the python.org installer's is signed
///
/// `disable-library-validation` as well, because the hardened runtime
/// otherwise refuses to load an extension signed by anyone but the
/// interpreter's own team — and nothing here gets far enough to load one
#[cfg(target_os = "macos")]
fn hardened_copy(original: &Path, directory: &Path) -> std::path::PathBuf {
    let copy = directory.join("python-hardened");
    std::fs::copy(original, &copy).expect("the interpreter can be copied");
    let entitlements = directory.join("library-validation.plist");
    std::fs::write(
        &entitlements,
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \
         \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\"><dict><key>com.apple.security.cs.disable-library-validation\
         </key><true/></dict></plist>\n",
    )
    .expect("the entitlements can be written");
    let signed = Command::new("codesign")
        .args([
            "--force",
            "--sign",
            "-",
            "--options",
            "runtime",
            "--entitlements",
        ])
        .arg(&entitlements)
        .arg(&copy)
        .output()
        .expect("`codesign` runs");
    assert!(
        signed.status.success(),
        "`codesign` could not sign the copy: {}",
        String::from_utf8_lossy(&signed.stderr)
    );
    copy
}

#[cfg(target_os = "macos")]
#[test]
fn on_macos_a_hardened_interpreter_without_get_task_allow_is_refused_naming_the_signature() {
    let directory = tempfile::tempdir().expect("a temporary directory can be made");
    let capabilities = interpreter();
    let copy = hardened_copy(&capabilities.executable, directory.path());
    let prefix = bpd_test::eval(capabilities, "import sys; print(sys.prefix)");
    let mut target = Target::start(&copy, directory.path(), LOOPING, &[], |command| {
        // the copy is not where its standard library is
        command.env("PYTHONHOME", &prefix);
    });
    let stderr = refused(&bpd_that_can_attach(BPD.as_ref()), target.pid());
    assert!(
        stderr.contains(
            "signed with the hardened runtime and without \
                         `com.apple.security.get-task-allow`"
        ) && stderr.contains("launching it under bpd"),
        "{stderr}"
    );
    assert!(target.running());
    go(directory.path());
    assert!(target.ended().success());
}

#[cfg(target_os = "linux")]
#[test]
fn on_linux_a_program_yama_keeps_bpd_out_of_is_refused_naming_the_scope_and_the_remedy() {
    let scope = std::fs::read_to_string("/proc/sys/kernel/yama/ptrace_scope")
        .ok()
        .and_then(|text| text.trim().parse::<u8>().ok());
    let bpd = bpd_that_can_attach(BPD.as_ref());
    let Some(interpreter) = attachable(&bpd) else {
        return;
    };
    let directory = tempfile::tempdir().expect("a temporary directory can be made");
    // started without the opt in every other target here makes, so that what
    // decides is the kernel's rule and nothing the program said
    let target =
        Target::start_without_opting_in(&interpreter.executable, directory.path(), LOOPING, &[]);
    let output = attach(&bpd, target.pid());
    let (stdout, stderr) = said(&output);
    let privileged = bpd_test::eval(interpreter, "import os; print(os.geteuid() == 0)") == "True";
    match scope {
        // a process that is not bpd's descendant is kept out by scope 1 unless
        // bpd may ptrace anything, which root may
        Some(1) if !privileged => assert!(
            !output.status.success()
                && stderr.contains("linux refused bpd access to pid")
                && stderr.contains("yama's `ptrace_scope` is 1 here")
                && stderr.contains("PR_SET_PTRACER")
                && stderr.contains("CAP_SYS_PTRACE"),
            "{stdout}{stderr}"
        ),
        Some(0 | 1) | None => assert!(
            output.status.success(),
            "yama's scope {scope:?} lets a process of the same user in:\n{stdout}{stderr}"
        ),
        Some(scope) => assert!(
            !output.status.success() && stderr.contains(&format!("`ptrace_scope` is {scope}")),
            "{stdout}{stderr}"
        ),
    }
    go(directory.path());
}

#[cfg(windows)]
#[test]
fn on_windows_attaching_is_refused_as_not_built_naming_the_platforms_it_is() {
    let output = attach(BPD.as_ref(), std::process::id());
    let (stdout, stderr) = said(&output);
    assert!(
        !output.status.success()
            && stderr.contains("built and verified on linux and macos only")
            && stderr.contains("this is windows"),
        "{stdout}{stderr}"
    );
}

/// attach, and fail the test rather than hang it when bpd does not answer
#[cfg(unix)]
fn attach_within(bpd: &Path, pid: u32, patience: Duration) -> Output {
    let mut child = Command::new(bpd)
        .args(["attach", &pid.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the binary was built by the same cargo invocation as this test");
    let deadline = std::time::Instant::now() + patience;
    while child
        .try_wait()
        .expect("the attach is a child of this test")
        .is_none()
    {
        if std::time::Instant::now() >= deadline {
            drop(child.kill());
            let output = child.wait_with_output().expect("the attach was killed");
            let (stdout, stderr) = said(&output);
            panic!(
                "`bpd attach` did not answer within {patience:?}, having said\n{stdout}{stderr}"
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    child.wait_with_output().expect("the attach has ended")
}

/// a program that refuses new audit hooks while `refuse` exists, as a
/// hardened one does, with the exception the file names, and its own stderr in
/// a file the test can read
///
/// two exceptions because cpython treats them differently: one derived from
/// `RuntimeError` is cleared and the hook silently not added, and any other is
/// raised to whoever added it
#[cfg(unix)]
const REFUSES_HOOKS: &str = r#"import os, sys
errors = open("stderr.txt", "w")
os.dup2(errors.fileno(), 2)

def guard(event, args):
    if event == "sys.addaudithook" and os.path.exists("refuse"):
        kind = {"value": ValueError, "runtime": RuntimeError}[open("refuse").read()]
        raise kind("this program takes no new audit hooks")

sys.addaudithook(guard)
"#;

#[cfg(unix)]
#[test]
fn a_failure_after_the_agent_connected_is_answered_with_its_cause_and_leaves_nothing_behind() {
    let bpd = bpd_that_can_attach(BPD.as_ref());
    let Some(interpreter) = attachable(&bpd) else {
        return;
    };
    let directory = tempfile::tempdir().expect("a temporary directory can be made");
    let mut target = Target::start(
        &interpreter.executable,
        directory.path(),
        &format!("{REFUSES_HOOKS}{LOOPING}"),
        &[],
        |_| {},
    );

    // the agent connects and arms before it adds the audit hook that watches
    // for children, so this is a failure the engine hears of after the
    // connection is made, where it used to wait for ever. and the hook cpython
    // drops without a word is found missing rather than believed added
    for (kind, says) in [
        ("value", "this program takes no new audit hooks"),
        ("runtime", "an audit hook of the program's refused it"),
    ] {
        std::fs::write(directory.path().join("refuse"), kind).expect("the marker can be written");
        let output = attach_within(&bpd, target.pid(), Duration::from_mins(1));
        let (stdout, stderr) = said(&output);
        assert!(!output.status.success(), "{kind}: {stdout}{stderr}");
        assert!(
            stderr.contains("bpd's agent could not start in pid") && stderr.contains(says),
            "{kind}: the attach says what stopped it: {stderr}"
        );
        assert!(target.running(), "{kind}: the refusal ended the program");
    }

    // everything taken back, the tool id included: nothing is held by a
    // session that never began
    std::fs::remove_file(directory.path().join("refuse")).expect("the marker is there");
    let again = attach_within(&bpd, target.pid(), Duration::from_mins(1));
    let (stdout, stderr) = said(&again);
    assert!(
        again.status.success() && stdout.contains("detached, and pid"),
        "the attach after it is not refused: {stdout}{stderr}"
    );

    go(directory.path());
    target.until("done", Duration::from_mins(1));
    assert!(target.ended().success());
    let printed = std::fs::read_to_string(directory.path().join("stderr.txt"))
        .expect("the program wrote its stderr there");
    assert!(
        printed.is_empty(),
        "bpd said nothing on the program's stderr, and it said {printed:?}"
    );
}

/// a basedpython program, looping in its module until it is told to stop
#[cfg(unix)]
const LOOPING_BY: &str = r#"import os
import time

print("ready", flush=True)
n: int = 0
while not os.path.exists("go"):
    n += 1
    time.sleep(0.005)
print("done", flush=True)
"#;

/// what `by` transpiled [`LOOPING_BY`] to, one line for each of its lines
#[cfg(unix)]
const LOOPING_BY_GENERATED: &str = r#"import os
import time

print("ready", flush=True)
n = 0
while not os.path.exists("go"):
    n += 1
    time.sleep(0.005)
print("done", flush=True)
"#;

/// the map an attached program runs with is checked as a launch's is, and one
/// that no longer describes the files beside it refuses the attach rather than
/// debugging a `.by` program with no map
#[cfg(unix)]
#[test]
fn a_by_program_whose_map_no_longer_matches_its_files_is_refused_and_given_back() {
    let bpd = bpd_that_can_attach(BPD.as_ref());
    let Some(interpreter) = attachable(&bpd) else {
        return;
    };
    let lines: Vec<Option<u32>> = (0..u32::try_from(LOOPING_BY_GENERATED.lines().count())
        .expect("the fixture is a few lines"))
        .map(Some)
        .collect();
    let build = bpd_test::basedpython::Build::pair(LOOPING_BY, LOOPING_BY_GENERATED, &lines);
    let mut target = Target::start_program(
        &interpreter.executable,
        &build.root(),
        &build.runner(),
        &build.arguments(),
    );

    // the program is running what it ran; the file on disk is no longer it,
    // so the digest the map holds for it is no longer true
    std::fs::write(
        &build.generated,
        format!("{LOOPING_BY_GENERATED}# edited\n"),
    )
    .expect("the generated python can be written");
    let stderr = refused(&bpd, target.pid());
    assert!(
        stderr.contains("runs a basedpython build, and bpd cannot use its source map")
            && stderr.contains(&build.generated.display().to_string())
            && stderr.contains("the program was given back as it was"),
        "the refusal names the map's fault and says the program was given back: {stderr}"
    );
    assert!(target.running(), "the refusal ended the program");

    // given back means the tool id too: the same program attaches once its
    // map is true again
    std::fs::write(&build.generated, LOOPING_BY_GENERATED)
        .expect("the generated python can be written");
    let output = attach(&bpd, target.pid());
    let (stdout, stderr) = said(&output);
    assert!(
        output.status.success() && stdout.contains("detached, and pid"),
        "the attach after it is not refused: {stdout}{stderr}"
    );

    go(&build.root());
    target.until("done", Duration::from_mins(1));
    assert!(target.ended().success());
}

/// a program whose main thread is inside a C call until [`wake`] is called, so a
/// request written meanwhile waits, and which says afterwards what bpd left in it
///
/// opening a fifo blocks until its other end is opened. a sleep of any length
/// would be a race against how fast `bpd` gets to its request
#[cfg(unix)]
const ASLEEP: &str = r#"import os, sys, time
errors = open("stderr.txt", "w")
os.dup2(errors.fileno(), 2)
os.mkfifo("wake")
print("ready", flush=True)
os.close(os.open("wake", os.O_RDONLY))
print("tool", sys.monitoring.get_tool(0), "agent" if "bpd_agent" in sys.modules else "no agent", flush=True)
"#;

/// let the main thread of an [`ASLEEP`] program go on, for as long as what this
/// returns is held
///
/// opened for both ends, which never blocks, so a program that has ended fails
/// the test where it is next asked something rather than hanging it here
#[cfg(unix)]
#[must_use]
fn wake(directory: &Path) -> std::fs::File {
    std::fs::File::options()
        .read(true)
        .write(true)
        .open(directory.join("wake"))
        .expect("the program made its fifo before it said it was ready")
}

/// start an attach that stages into `cache`, and return once its request is
/// waiting in the program
#[cfg(unix)]
fn attach_and_wait_for_the_request(bpd: &Path, pid: u32, cache: &Path) -> std::process::Child {
    let mut waiting = Command::new(bpd)
        .args(["attach", &pid.to_string()])
        .env("XDG_CACHE_HOME", cache)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the binary was built by the same cargo invocation as this test");
    let requests = cache.join("bpd").join("attach");
    let patience = Duration::from_mins(1);
    let deadline = std::time::Instant::now() + patience;
    while std::fs::read_dir(&requests).map_or(true, |mut entries| entries.next().is_none()) {
        if let Some(status) = waiting
            .try_wait()
            .expect("the attach is a child of this test")
        {
            let output = waiting.wait_with_output().expect("the attach has ended");
            let (stdout, stderr) = said(&output);
            panic!("the attach ended with {status} before its request: {stdout}{stderr}");
        }
        if std::time::Instant::now() >= deadline {
            drop(waiting.kill());
            panic!("bpd wrote no request within {patience:?}");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    // the directory is made a moment before the request is written into the
    // program, and nothing outside either process says when it has been
    std::thread::sleep(Duration::from_secs(1));
    waiting
}

#[cfg(unix)]
#[test]
fn an_interrupted_attach_takes_its_request_back_and_leaves_nothing_in_the_program() {
    let bpd = bpd_that_can_attach(BPD.as_ref());
    let Some(interpreter) = attachable(&bpd) else {
        return;
    };
    let directory = tempfile::tempdir().expect("a temporary directory can be made");
    let cache = tempfile::tempdir().expect("a temporary directory can be made");
    let mut target = Target::start(
        &interpreter.executable,
        directory.path(),
        &format!("{ASLEEP}{LOOPING}"),
        &[],
        |_| {},
    );

    let mut waiting = attach_and_wait_for_the_request(&bpd, target.pid(), cache.path());
    let requests = cache.path().join("bpd").join("attach");
    let interrupted = Command::new("kill")
        .args(["-INT", &waiting.id().to_string()])
        .status()
        .expect("`kill` can be run");
    assert!(interrupted.success());
    let status = waiting.wait().expect("the attach was interrupted");
    assert!(
        !status.success(),
        "an interrupted attach does not say it attached"
    );
    assert_eq!(
        std::fs::read_dir(&requests)
            .expect("the directory is there")
            .count(),
        0,
        "the request's files outlived the attach"
    );

    // when the main thread wakes there is no request for it to take
    let _awake = wake(directory.path());
    target.until("tool None no agent", Duration::from_mins(1));
    let again = attach_within(&bpd, target.pid(), Duration::from_mins(1));
    let (stdout, stderr) = said(&again);
    assert!(
        again.status.success() && stdout.contains("detached, and pid"),
        "the attach after it is not refused: {stdout}{stderr}"
    );
    go(directory.path());
    target.until("done", Duration::from_mins(1));
    assert!(target.ended().success());
    let printed = std::fs::read_to_string(directory.path().join("stderr.txt"))
        .expect("the program wrote its stderr there");
    assert!(
        printed.is_empty(),
        "bpd said nothing on the program's stderr, and it said {printed:?}"
    );
}

/// a program whose `SIGINT` arrives while bpd's attach script runs, made
/// certain rather than raced for: an audit hook of its own raises the
/// `KeyboardInterrupt` a `SIGINT` handler would, inside the script
#[cfg(unix)]
const INTERRUPTED_DURING_THE_ATTACH: &str = r#"import os, sys, time
fired = []

def hook(event, args):
    if event == "import" and args[0] == "bpd_agent" and not fired:
        fired.append(event)
        raise KeyboardInterrupt

sys.addaudithook(hook)
print("ready", flush=True)
try:
    while not os.path.exists("go"):
        time.sleep(0.005)
    print("never interrupted", flush=True)
except KeyboardInterrupt:
    print("interrupted", flush=True)
"#;

#[cfg(unix)]
#[test]
fn a_keyboard_interrupt_that_arrives_during_the_attach_is_named_by_the_refusal() {
    let bpd = bpd_that_can_attach(BPD.as_ref());
    let Some(interpreter) = attachable(&bpd) else {
        return;
    };
    let directory = tempfile::tempdir().expect("a temporary directory can be made");
    let mut target = Target::start(
        &interpreter.executable,
        directory.path(),
        INTERRUPTED_DURING_THE_ATTACH,
        &[],
        |_| {},
    );
    let output = attach_within(&bpd, target.pid(), Duration::from_mins(1));
    let (stdout, stderr) = said(&output);
    assert!(
        !output.status.success() && stderr.contains("KeyboardInterrupt"),
        "the attach says it was interrupted: {stdout}{stderr}"
    );
    // cpython drops what leaves a debugger's script and handles a signal
    // raised again inside it there too, so the interrupt is not the program's
    // any more. the refusal is where it is said, and the program goes on
    assert!(target.running(), "the interrupt ended the program");
    go(directory.path());
    target.until("never interrupted", Duration::from_mins(1));
    assert!(target.ended().success());
}

/// a program with subinterpreters made after its main one, so the runtime's
/// list of interpreters starts with one that is not the main: one idle and one
/// running on a thread of its own. the loops call only C, for the reason
/// [`LOOPING`]'s do
#[cfg(unix)]
const SUBINTERPRETERS: &str = r#"import os, threading, time
from concurrent import interpreters
idle = interpreters.create()
busy = interpreters.create()
code = """
import os, time
while not os.access("go", os.F_OK):
    time.sleep(0.005)
"""
worker = threading.Thread(target=busy.exec, args=(code,))
worker.start()
print("ready", flush=True)
n = 0
while not os.access("go", os.F_OK):
    n += 1
    time.sleep(0.005)
worker.join()
busy.close()
idle.close()
print("done", flush=True)
"#;

#[cfg(unix)]
#[test]
fn a_program_with_subinterpreters_is_attached_to_in_its_main_interpreter() {
    let bpd = bpd_that_can_attach(BPD.as_ref());
    let Some(interpreter) = attachable(&bpd) else {
        return;
    };
    let directory = tempfile::tempdir().expect("a temporary directory can be made");
    let mut target = Target::start(
        &interpreter.executable,
        directory.path(),
        SUBINTERPRETERS,
        &[],
        |_| {},
    );
    let output = attach_within(&bpd, target.pid(), Duration::from_mins(1));
    let (stdout, stderr) = said(&output);
    assert!(
        output.status.success(),
        "the newest interpreter is not the program's main one: {stdout}{stderr}"
    );
    // whichever line of the loop it was sampled on
    assert!(
        (14..=16).any(|line| stdout.contains(&format!("target.py:{line} in <module>"))),
        "the main thread is the main interpreter's, in its loop: {stdout}"
    );
    go(directory.path());
    target.until("done", Duration::from_mins(1));
    assert!(target.ended().success());
}

/// a program that forbids debugger scripts the way PEP 768 says one can, with
/// an audit hook refusing `cpython.remote_debugger_script`
#[cfg(unix)]
const FORBIDS_DEBUGGERS: &str = r#"import sys

def forbid(event, args):
    if event == "cpython.remote_debugger_script":
        raise RuntimeError("remote debugger scripts are not allowed here")

sys.addaudithook(forbid)
"#;

#[cfg(unix)]
#[test]
fn a_program_whose_audit_hook_forbids_debugger_scripts_is_refused_for_that() {
    let bpd = bpd_that_can_attach(BPD.as_ref());
    let Some(interpreter) = attachable(&bpd) else {
        return;
    };
    let directory = tempfile::tempdir().expect("a temporary directory can be made");
    let mut target = Target::start(
        &interpreter.executable,
        directory.path(),
        &format!("{FORBIDS_DEBUGGERS}{LOOPING}"),
        &[],
        |_| {},
    );
    // well inside the wait for a script that started and went quiet, which is
    // not what this is: the script never ran
    let output = attach_within(&bpd, target.pid(), Duration::from_secs(20));
    let (stdout, stderr) = said(&output);
    assert!(!output.status.success(), "{stdout}{stderr}");
    assert!(
        stderr.contains("did not run bpd's script")
            && stderr.contains("cpython.remote_debugger_script"),
        "the refusal says the script never ran, and the likeliest why: {stderr}"
    );
    assert!(target.running(), "the refusal ended the program");
    go(directory.path());
    target.until("done", Duration::from_mins(1));
    assert!(target.ended().success());
}

#[cfg(unix)]
#[test]
fn a_second_attach_while_a_request_waits_is_refused_and_the_first_attaches() {
    let bpd = bpd_that_can_attach(BPD.as_ref());
    let Some(interpreter) = attachable(&bpd) else {
        return;
    };
    let directory = tempfile::tempdir().expect("a temporary directory can be made");
    let mut target = Target::start(
        &interpreter.executable,
        directory.path(),
        &format!("{ASLEEP}{LOOPING}"),
        &[],
        |_| {},
    );
    let cache = tempfile::tempdir().expect("a temporary directory can be made");
    let first = attach_and_wait_for_the_request(&bpd, target.pid(), cache.path());
    let second = attach_within(&bpd, target.pid(), Duration::from_secs(20));
    let (stdout, stderr) = said(&second);
    assert!(!second.status.success(), "{stdout}{stderr}");
    assert!(
        stderr.contains("already waiting"),
        "the second attach says another request is waiting: {stderr}"
    );
    let _awake = wake(directory.path());
    let first = first.wait_with_output().expect("the first attach ends");
    let (stdout, stderr) = said(&first);
    assert!(
        first.status.success() && stdout.contains("detached, and pid"),
        "the first attach is not disturbed by the second: {stdout}{stderr}"
    );
    go(directory.path());
    target.until("done", Duration::from_mins(1));
    assert!(target.ended().success());
}

#[cfg(unix)]
#[test]
fn an_interpreter_under_a_name_that_is_not_pythons_is_attached_to() {
    let bpd = bpd_that_can_attach(BPD.as_ref());
    let Some(interpreter) = attachable(&bpd) else {
        return;
    };
    let directory = tempfile::tempdir().expect("a temporary directory can be made");
    // what an embedding or a renamed static build looks like from outside: a
    // build whose runtime is in a `libpython` passes through the old filter
    // as well, and one whose runtime is in the executable did not
    let renamed = directory.path().join("myserver");
    std::fs::copy(&interpreter.executable, &renamed).expect("the interpreter can be copied");
    let prefix = bpd_test::eval(interpreter, "import sys; print(sys.prefix)");
    let mut target = Target::start(&renamed, directory.path(), LOOPING, &[], |command| {
        // the copy is not where its standard library is
        command.env("PYTHONHOME", &prefix);
    });
    let output = attach_within(&bpd, target.pid(), Duration::from_mins(1));
    let (stdout, stderr) = said(&output);
    assert!(
        output.status.success() && stdout.contains("detached, and pid"),
        "an interpreter is found by what it holds, not by what it is called: \
         {stdout}{stderr}"
    );
    go(directory.path());
    assert!(target.ended().success());
}

/// an interpreter whose executable was deleted once it started, which is what
/// an upgrade in place does to a program left running: linux names the
/// mapping with ` (deleted)`, and the file at the path is gone
///
/// the copy sits in a `bin` beside a `lib` that is the interpreter's own, so
/// a build that finds its `libpython` through `$ORIGIN/../lib` still finds it
#[cfg(target_os = "linux")]
#[test]
fn on_linux_an_interpreter_whose_executable_was_deleted_is_attached_to() {
    let bpd = bpd_that_can_attach(BPD.as_ref());
    let Some(interpreter) = attachable(&bpd) else {
        return;
    };
    let directory = tempfile::tempdir().expect("a temporary directory can be made");
    let prefix = bpd_test::eval(interpreter, "import sys; print(sys.prefix)");
    let bin = directory.path().join("bin");
    std::fs::create_dir(&bin).expect("a directory can be made");
    std::os::unix::fs::symlink(
        Path::new(prefix.trim()).join("lib"),
        directory.path().join("lib"),
    )
    .expect("the interpreter's lib can be linked to");
    let copy = bin.join("python-upgraded-away");
    std::fs::copy(&interpreter.executable, &copy).expect("the interpreter can be copied");
    let mut target = Target::start(&copy, directory.path(), LOOPING, &[], |command| {
        command.env("PYTHONHOME", prefix.trim());
    });
    std::fs::remove_file(&copy).expect("the copy can be deleted");
    let output = attach_within(&bpd, target.pid(), Duration::from_mins(1));
    let (stdout, stderr) = said(&output);
    assert!(
        output.status.success() && stdout.contains("detached, and pid"),
        "a deleted executable is read through `/proc/<pid>/exe`: {stdout}{stderr}"
    );
    go(directory.path());
    assert!(target.ended().success());
}

/// a program whose main thread ends itself, and whose process then ends with
/// its other thread
#[cfg(unix)]
const ENDS_WITH_ITS_LAST_THREAD: &str = r#"import _thread, ctypes, os, time

def later():
    while not os.access("go", os.F_OK):
        time.sleep(0.005)
    time.sleep(0.3)
    print("done", flush=True)

_thread.start_new_thread(later, ())
print("ready", flush=True)
while not os.access("go", os.F_OK):
    time.sleep(0.005)
ctypes.CDLL(None).pthread_exit(None)
"#;

#[cfg(unix)]
#[test]
fn a_program_given_back_still_ends_with_its_last_thread() {
    let bpd = bpd_that_can_attach(BPD.as_ref());
    let Some(interpreter) = attachable(&bpd) else {
        return;
    };
    let directory = tempfile::tempdir().expect("a temporary directory can be made");
    let mut target = Target::start(
        &interpreter.executable,
        directory.path(),
        ENDS_WITH_ITS_LAST_THREAD,
        &[],
        |_| {},
    );
    // `bpd attach` asks for the threads of a running program, so the agent has
    // answered on a thread of its own by the time it detaches
    let output = attach(&bpd, target.pid());
    let (stdout, stderr) = said(&output);
    assert!(
        output.status.success(),
        "the attach failed:\n{stdout}{stderr}"
    );

    go(directory.path());
    target.until("done", Duration::from_mins(1));
    // a thread of the agent's left behind keeps the process, and this gives up
    // after a minute
    let status = target.ended();
    assert!(status.success(), "the program exited with {status}");
}
