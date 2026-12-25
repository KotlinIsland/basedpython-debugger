//! `bpd dap` driven as a real process, against a real interpreter
//!
//! this is the acceptance for M4: set a breakpoint, hit it, inspect a variable,
//! change it, step, and let the program finish. nothing here takes the
//! adapter's word for anything it can check another way — the write to a local
//! is proved by the **program's own output**, which is what a `f_locals` write
//! the compiled code never reads would not change
//!
//! the transport is the real one too: a child process and `Content-Length`
//! framing. that matters more than it looks, because the debuggee's own stdout
//! is on the same file descriptor the protocol would be on if it were inherited
//! — a single `print` would make every message after it unreadable, and a test
//! that spoke to the adapter in-process would never notice. the same is true of
//! the descriptor going the other way, and it is a sharper edge: a debuggee
//! reading stdin over this transport does not lose its own output, it **takes
//! the client's request**
//!
//! ## both transports, one set of assertions
//!
//! DAP defines two, and `bpd dap` speaks both: stdin and stdout, and a loopback
//! socket a client connects to. every scenario below is a function that takes
//! the [`Transport`], and [`over_each_transport`] gives each one two `#[test]`s
//! — so the assertions that prove a session works exist **once** and are run
//! over both. a transport that quietly did something different from the other
//! would be a second debugger nobody is testing, and there is no way to add one
//! here without both entries appearing
//!
//! what is loopback's alone is at the bottom: what it prints when it binds, and
//! the connections it refuses

use std::io::{BufRead, BufReader, Read as _, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::path::Path;
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bpd_core::socket::Socket;
use bpd_test::basedpython::{Build, SOURCE, THROUGH};
use bpd_test::debuggee::{Fixture, line_of};

/// the binary this test run built, not whatever `bpd` is on PATH
const BPD: &str = env!("CARGO_BIN_EXE_bpd");

/// how a client reaches the adapter
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Transport {
    /// the adapter is spawned and speaks on the pipes it was given
    Stdio,
    /// the adapter listens on a loopback port and the client connects to it
    Loopback,
    /// the client listens and the adapter connects to it — `--connect`
    Connect,
}

/// give a scenario a `#[test]` on each transport
///
/// the scenario takes a [`Transport`] rather than a started client, so that one
/// which starts more than one client starts all of them the same way
macro_rules! over_each_transport {
    ($($scenario:ident),* $(,)?) => {
        $(
            mod $scenario {
                #[test]
                fn over_stdio() {
                    super::$scenario(super::Transport::Stdio);
                }

                #[test]
                fn over_loopback_tcp() {
                    super::$scenario(super::Transport::Loopback);
                }
            }
        )*
    };
}

over_each_transport!(
    a_second_thread_stopping_while_the_first_is_held_is_announced_unasked,
    a_second_thread_stopping_is_announced_to_a_client_that_never_stops_asking,
    a_breakpoint_is_hit_a_local_is_written_and_the_program_sees_the_write,
    a_running_program_can_be_paused_while_the_adapter_is_waiting_for_it,
    a_running_program_is_answered_about_itself_without_being_stopped,
    a_client_that_never_stops_asking_is_still_told_the_program_ended,
    a_program_that_is_over_is_answered_as_having_no_threads,
    a_program_that_ended_before_it_could_be_stopped_is_answered_as_having_no_threads,
    a_breakpoint_in_a_module_that_is_not_imported_yet_is_pending_and_says_so,
    a_client_that_configures_before_it_launches_keeps_every_breakpoint_it_set,
    a_by_breakpoint_set_before_the_launch_binds_where_by_run_compiles_the_by_and_hits,
    a_by_breakpoint_in_a_module_by_run_imports_is_held_until_the_import_binds_it,
    a_by_program_started_through_its_runner_as_a_launcher_is_only_its_own_frames,
    a_frame_at_no_line_says_so_rather_than_naming_line_zero_of_a_file,
    an_editor_can_run_a_whole_investigation_the_way_an_agent_can,
    an_editor_can_ask_what_changed_between_two_stops,
    an_editor_can_ask_why_the_ui_recomposed_and_be_handed_the_next_record_as_data,
    a_recomposition_watch_asked_for_before_the_launch_sees_the_first_record,
    a_catchpoint_set_before_the_launch_is_checked_when_the_program_starts_and_holds_it,
    a_launch_that_says_what_the_client_reads_needs_nothing_sent_ahead_of_it,
    an_editor_can_move_where_the_program_carries_on_from,
    a_frame_a_thread_is_executing_is_restarted_where_it_stands,
    a_frame_below_the_top_is_restarted_by_forcing_the_frames_above_it_out,
    a_frame_the_restart_would_refuse_is_sent_as_one_that_cannot_be_restarted,
    a_capability_that_is_not_advertised_is_refused_rather_than_guessed_at,
    a_client_is_refused_the_same_interpreter_the_command_line_is,
    a_program_that_reads_its_stdin_gets_an_empty_one_rather_than_bpds,
    a_program_reads_the_adapters_stdin_when_the_client_says_it_is_the_programs,
    a_container_shows_what_it_holds_and_never_a_notice_in_its_place,
    a_frames_names_are_one_list_and_an_object_shows_what_its_class_gives_it,
    writing_a_name_of_the_locals_list_runs_no_repr_to_find_its_scope,
    everything_a_program_printed_is_on_the_wire_before_it_is_reported_over,
    just_my_code_on_by_default_leaves_the_console_to_the_program,
    a_refused_launch_ends_the_session_instead_of_leaving_it_open,
    the_adapters_own_exit_is_the_programs_when_it_stands_in_for_the_program,
    a_rule_per_class_comes_in_beside_the_filters_and_neither_replaces_the_other,
    a_breakpoints_location_says_what_its_hit_holds_and_the_policy_outlives_the_set,
    a_comment_indented_under_a_def_is_refused_rather_than_moved_out_of_it,
    an_object_read_with_its_repr_still_opens_onto_its_attributes,
    a_module_namespace_spends_nothing_on_what_was_not_opened,
    a_breakpoint_with_an_attribute_mode_stops_where_the_attribute_is_used,
    a_data_breakpoint_holds_the_thread_that_wrote_and_says_what_it_wrote,
    a_data_breakpoint_through_a_dicts_entry_watches_the_entry_the_view_showed,
    a_write_that_adds_or_removes_a_key_has_no_value_on_that_side,
    a_catchpoint_the_launch_carries_is_armed_before_the_program_runs_a_line,
    a_catchpoint_whose_condition_raised_is_named_on_the_stop_it_made,
    a_name_a_client_can_evaluate_is_given_and_one_it_would_misread_is_not,
);

/// the scenarios about a signal: a `SIGTERM` is a unix thing, and so is the
/// graceful `terminate` that asks with one
#[cfg(unix)]
mod ending {
    use super::*;

    over_each_transport!(
        a_sigterm_to_bpd_is_passed_on_once_and_bpd_exits_as_the_program_did,
        a_terminate_asks_the_program_to_end_the_way_it_can_handle,
        a_sigterm_and_a_terminate_together_ask_the_program_once,
        a_terminate_lets_a_held_program_go_so_that_it_can_handle_the_signal,
        a_disconnect_keeping_the_debuggee_lets_a_terminates_grace_run,
        a_disconnect_keeping_the_debuggee_leaves_it_running,
        a_stop_during_a_terminates_grace_is_let_go,
        a_terminate_answers_for_a_held_program_the_signal_ends_at_once,
    );
}

/// a program bpd did not start, calling a function of a module it imported
/// before anything attached
#[cfg(unix)]
const RUNNING: &str = r#"import os, time
import work
print("ready", flush=True)
n = 0
while not os.path.exists("go"):
    n = work.step(n)
    time.sleep(0.005)
print("done", flush=True)
"#;

/// the module, whose body ran at import
#[cfg(unix)]
const WORK: &str = "def step(n):\n    doubled = n * 2\n    return doubled // 2 + 1\n";

/// over stdio only: what is under test is the attach and the give back, and
/// the transports are the launch's tests' business
#[cfg(unix)]
#[test]
fn an_editor_attaches_to_a_running_program_stops_in_it_and_disconnecting_gives_it_back() {
    let bpd = bpd_test::attach::bpd_that_can_attach(BPD.as_ref());
    let Some(interpreter) = bpd_test::attach::attachable(&bpd) else {
        return;
    };
    let directory = tempfile::tempdir().expect("a temporary directory can be made");
    let mut target = bpd_test::attach::Target::start(
        &interpreter.executable,
        directory.path(),
        RUNNING,
        &[("work.py", WORK)],
        |_| {},
    );
    let work = directory
        .path()
        .canonicalize()
        .expect("the directory exists")
        .join("work.py");

    for attempt in 1..=2 {
        let mut client = Client::spawned_from(&bpd);
        client.request("initialize", &serde_json::json!({ "adapterID": "bpd" }));
        let attached = client.request("attach", &serde_json::json!({ "processId": target.pid() }));
        assert_eq!(attached["success"], true, "attach {attempt}: {attached}");
        client.event("initialized");

        let line = line_of(WORK, "doubled = n * 2");
        let set = client.request(
            "setBreakpoints",
            &serde_json::json!({
                "source": { "path": work },
                "breakpoints": [ { "line": line } ],
            }),
        );
        assert_eq!(
            set["body"]["breakpoints"][0]["verified"], true,
            "attach {attempt}: {set}"
        );
        // the program calls `step` every 5ms and nothing holds it, so the
        // breakpoint is hit long before the client says it has finished
        // configuring. a stop made then is a thread held all the same, and an
        // editor never told of it would show a program running that is not
        std::thread::sleep(Duration::from_millis(500));
        client.request("configurationDone", &serde_json::json!({}));

        let stopped = client.event("stopped");
        assert_eq!(stopped["body"]["reason"], "breakpoint", "{stopped}");
        let thread = stopped["body"]["threadId"].clone();
        let stack = client.request("stackTrace", &serde_json::json!({ "threadId": thread }));
        let frames = stack["body"]["stackFrames"]
            .as_array()
            .expect("a stack is an array");
        assert_eq!(
            frames
                .iter()
                .map(|frame| &frame["name"])
                .collect::<Vec<_>>(),
            vec!["step", "<module>"],
            "attach {attempt}: no frame of bpd's own, the attach script's \
             included: {stack}"
        );
        assert_eq!(frames[0]["line"], line);

        // the default for a session that began with `attach`: given back,
        // with the thread held at the breakpoint let go
        let disconnected = client.request("disconnect", &serde_json::json!({}));
        assert_eq!(
            disconnected["success"], true,
            "attach {attempt}: {disconnected}"
        );
        client.event("terminated");
        client.finish();
        assert!(
            target.running(),
            "attach {attempt}: the disconnect ended the program"
        );
    }

    std::fs::write(directory.path().join("go"), "").expect("the marker can be written");
    target.until("done", PATIENCE);
    let status = target.ended();
    assert!(
        status.success(),
        "the program bpd gave back exited with {status}"
    );
}

/// a program that runs one code object again and again, whose only line calls
/// `inner`. which files are there is what lets it on
#[cfg(unix)]
const AGAIN: &str = r#"import os, time
def until(name):
    while not os.path.exists(name):
        time.sleep(0.005)
def inner():
    return 1
code = compile("value = inner()\n", os.path.abspath("unit.py"), "exec")
print("ready", flush=True)
until("first")
for i in range(3):
    if i == 1: until("second")
    exec(code, {"inner": inner, "i": i})
print("done", flush=True)
"#;

/// the line a frame was put back at is not to be taken for the program getting there
/// a second time, by the session that put it there. the next session was told nothing
/// of it, and the first pass it sees is one to stop at
#[cfg(unix)]
#[test]
fn a_disconnect_at_a_landing_leaves_nothing_the_next_session_misses_a_line_for() {
    let bpd = bpd_test::attach::bpd_that_can_attach(BPD.as_ref());
    let Some(interpreter) = bpd_test::attach::attachable(&bpd) else {
        return;
    };
    let directory = tempfile::tempdir().expect("a temporary directory can be made");
    let mut target = bpd_test::attach::Target::start(
        &interpreter.executable,
        directory.path(),
        AGAIN,
        &[("unit.py", "value = inner()\n")],
        |_| {},
    );
    let held_at = |client: &mut Client, file: &str, line: u32, lets_it_on: &str| {
        let path = directory
            .path()
            .canonicalize()
            .expect("the directory exists")
            .join(file);
        client.request("initialize", &serde_json::json!({ "adapterID": "bpd" }));
        let attached = client.request("attach", &serde_json::json!({ "processId": target.pid() }));
        assert_eq!(attached["success"], true, "{attached}");
        client.event("initialized");
        client.request(
            "setBreakpoints",
            &serde_json::json!({
                "source": { "path": path },
                "breakpoints": [ { "line": line } ],
            }),
        );
        client.request("configurationDone", &serde_json::json!({}));
        std::fs::write(directory.path().join(lets_it_on), "").expect("the marker can be written");
        let stopped = client.event("stopped");
        assert_eq!(stopped["body"]["reason"], "breakpoint", "{stopped}");
        client.request(
            "stackTrace",
            &serde_json::json!({ "threadId": stopped["body"]["threadId"] }),
        )
    };

    let mut first = Client::spawned_from(&bpd);
    let stack = held_at(
        &mut first,
        "target.py",
        line_of(AGAIN, "    return 1"),
        "first",
    );
    let caller = &stack["body"]["stackFrames"][1];
    assert_eq!(caller["name"], "<module>", "{stack}");
    let restarted = first.request(
        "restartFrame",
        &serde_json::json!({ "frameId": caller["id"] }),
    );
    assert_eq!(restarted["success"], true, "{restarted}");
    assert_eq!(first.event("stopped")["body"]["reason"], "restart");
    first.request("disconnect", &serde_json::json!({}));
    first.event("terminated");
    first.finish();

    let mut second = Client::spawned_from(&bpd);
    let stack = held_at(&mut second, "unit.py", 1, "second");
    let pass = second.request(
        "evaluate",
        &serde_json::json!({
            "expression": "i",
            "frameId": stack["body"]["stackFrames"][0]["id"],
            "context": "repl",
        }),
    );
    assert_eq!(pass["body"]["result"], "1", "{pass}");
    second.request("disconnect", &serde_json::json!({}));
    second.event("terminated");
    second.finish();
    target.until("done", PATIENCE);
    assert!(target.ended().success());
}

/// a program that is held up on the way through an unwind until bpd has gone
///
/// the callback is a tool of the program's own, told that `g` is returning the
/// `None` it was made to return
#[cfg(unix)]
const HELD_UP: &str = r#"import os, sys, time
mon = sys.monitoring
mon.use_tool_id(3, "mine")
said = []
def returned(code, offset, value):
    if value is None:
        said.append("on the way")
        while mon.get_tool(0) is not None:
            time.sleep(0.005)
def g():
    said.append("g")
    return 1
def f():
    said.append("f")
    return g()
mon.register_callback(3, mon.events.PY_RETURN, returned)
mon.set_local_events(3, g.__code__, mon.events.PY_RETURN)
print("ready", flush=True)
while "on the way" not in said:
    said.clear()
    f()
    time.sleep(0.005)
print("done", said, [mon.get_tool(n) for n in range(6)], flush=True)
"#;

/// the frames of an unwind are written before the thread is let go, so a session
/// that ends before it lands has to leave something that still lands it
#[cfg(unix)]
#[test]
fn a_disconnect_while_an_unwind_is_in_flight_still_runs_the_frame_again() {
    let bpd = bpd_test::attach::bpd_that_can_attach(BPD.as_ref());
    let Some(interpreter) = bpd_test::attach::attachable(&bpd) else {
        return;
    };
    let directory = tempfile::tempdir().expect("a temporary directory can be made");
    let mut target = bpd_test::attach::Target::start(
        &interpreter.executable,
        directory.path(),
        HELD_UP,
        &[],
        |_| {},
    );
    let program = directory
        .path()
        .canonicalize()
        .expect("the directory exists")
        .join("target.py");
    let mut client = Client::spawned_from(&bpd);
    client.request("initialize", &serde_json::json!({ "adapterID": "bpd" }));
    let attached = client.request("attach", &serde_json::json!({ "processId": target.pid() }));
    assert_eq!(attached["success"], true, "{attached}");
    client.event("initialized");
    let set = client.request(
        "setBreakpoints",
        &serde_json::json!({
            "source": { "path": program },
            "breakpoints": [ { "line": line_of(HELD_UP, "    return 1") } ],
        }),
    );
    assert_eq!(set["body"]["breakpoints"][0]["verified"], true, "{set}");
    client.request("configurationDone", &serde_json::json!({}));
    let stopped = client.event("stopped");
    let stack = client.request(
        "stackTrace",
        &serde_json::json!({ "threadId": stopped["body"]["threadId"] }),
    );
    let caller = &stack["body"]["stackFrames"][1];
    assert_eq!(caller["name"], "f", "{stack}");
    let restarted = client.request(
        "restartFrame",
        &serde_json::json!({ "frameId": caller["id"] }),
    );
    assert_eq!(restarted["success"], true, "{restarted}");

    let disconnected = client.request("disconnect", &serde_json::json!({}));
    assert_eq!(disconnected["success"], true, "{disconnected}");
    client.event("terminated");
    client.finish();
    target.until(
        "done ['f', 'g', 'on the way', 'f', 'g'] [None, None, None, 'mine', None, None]",
        PATIENCE,
    );
    let status = target.ended();
    assert!(status.success(), "the program exited with {status}");
}

/// a basedpython program `by run` started, running before anything attached
#[cfg(unix)]
const RUNNING_BY: &str = r#"import os
import time


def step(n: int) -> int:
    doubled = n * 2
    return doubled // 2 + 1


print("ready", flush=True)
n = 0
while not os.path.exists("go"):
    n = step(n)
    time.sleep(0.005)
print("done", flush=True)
"#;

/// what `by` transpiled [`RUNNING_BY`] to, one line for each of its lines
#[cfg(unix)]
const RUNNING_BY_GENERATED: &str = r#"import os
import time


def step(n):
    doubled = n * 2
    return doubled // 2 + 1


print("ready", flush=True)
n = 0
while not os.path.exists("go"):
    n = step(n)
    time.sleep(0.005)
print("done", flush=True)
"#;

/// a launch finds the map in the build the program runs out of. a program bpd
/// attached to was started by somebody else, and the map it runs with is the
/// one its runner loaded: without it, every `.by` breakpoint was refused as
/// having no map
#[cfg(unix)]
#[test]
fn an_editor_attached_to_a_by_program_sets_a_by_breakpoint_and_stops_on_its_line() {
    let bpd = bpd_test::attach::bpd_that_can_attach(BPD.as_ref());
    let Some(interpreter) = bpd_test::attach::attachable(&bpd) else {
        return;
    };
    let lines: Vec<Option<u32>> = (0..u32::try_from(RUNNING_BY_GENERATED.lines().count())
        .expect("the fixture is a few lines"))
        .map(Some)
        .collect();
    let build = Build::pair(RUNNING_BY, RUNNING_BY_GENERATED, &lines);
    let mut target = bpd_test::attach::Target::start_program(
        &interpreter.executable,
        &build.root(),
        &build.runner(),
        &build.arguments(),
    );

    let mut client = Client::spawned_from(&bpd);
    client.request("initialize", &serde_json::json!({ "adapterID": "bpd" }));
    let attached = client.request("attach", &serde_json::json!({ "processId": target.pid() }));
    assert_eq!(attached["success"], true, "{attached}");
    client.event("initialized");

    let line = line_of(RUNNING_BY, "doubled = n * 2");
    let set = client.request(
        "setBreakpoints",
        &serde_json::json!({
            "source": { "path": build.source },
            "breakpoints": [ { "line": line } ],
        }),
    );
    assert_eq!(
        set["body"]["breakpoints"][0]["verified"], true,
        "the `.by` breakpoint did not bind in a program that runs its build: {set}"
    );
    client.request("configurationDone", &serde_json::json!({}));

    let stopped = client.event("stopped");
    assert_eq!(stopped["body"]["reason"], "breakpoint", "{stopped}");
    let thread = stopped["body"]["threadId"].clone();
    let stack = client.request("stackTrace", &serde_json::json!({ "threadId": thread }));
    let top = &stack["body"]["stackFrames"][0];
    assert_eq!(top["name"], "step", "{stack}");
    assert_eq!(top["line"], line, "{stack}");
    assert_eq!(
        top["source"]["path"],
        build.source.display().to_string(),
        "a stop in the build is reported in the file the person wrote: {stack}"
    );

    let disconnected = client.request("disconnect", &serde_json::json!({}));
    assert_eq!(disconnected["success"], true, "{disconnected}");
    client.event("terminated");
    client.finish();
    assert!(target.running(), "the disconnect ended the program");

    std::fs::write(build.root().join("go"), "").expect("the marker can be written");
    target.until("done", PATIENCE);
    let status = target.ended();
    assert!(
        status.success(),
        "the program bpd gave back exited with {status}"
    );
}

/// a program with a local worth writing to, and a marker after the breakpoint
///
/// `total` is printed *after* the line the breakpoint is on, so a write the
/// compiled code never reads shows up as the old number
const PROGRAM: &str = r#"import sys


def work(seed):
    total = seed + 1
    doubled = total * 2
    return total, doubled


def main():
    total, doubled = work(1)
    print("total", total, flush=True)
    print("doubled", doubled, flush=True)
    sys.exit(3)


main()
"#;

/// how long a test waits for the adapter to say something
const PATIENCE: Duration = Duration::from_mins(1);

#[expect(
    clippy::too_many_lines,
    reason = "it is one session end to end, and that is the acceptance. \
              splitting it into helpers hides the order the messages go in"
)]
fn a_breakpoint_is_hit_a_local_is_written_and_the_program_sees_the_write(transport: Transport) {
    let fixture = Fixture::new("dapped", PROGRAM);
    let mut client = Client::start(transport);

    client.request("initialize", &serde_json::json!({ "adapterID": "bpd" }));
    client.request(
        "launch",
        &serde_json::json!({
            "program": fixture.path(),
            "python": interpreter(),
        }),
    );
    client.event("initialized");

    // the breakpoint goes on the line *after* `total` is bound, so the frame
    // really holds it when the stop happens
    let line = line_of(PROGRAM, "doubled = total * 2");
    let set = client.request(
        "setBreakpoints",
        &serde_json::json!({
            "source": { "path": fixture.path() },
            "breakpoints": [ { "line": line } ],
        }),
    );
    let bound = &set["body"]["breakpoints"][0];
    assert_eq!(
        bound["verified"], true,
        "the breakpoint did not bind: {set}"
    );
    assert_eq!(bound["line"], line);

    client.request("configurationDone", &serde_json::json!({}));

    let stopped = client.event("stopped");
    assert_eq!(stopped["body"]["reason"], "breakpoint");
    // a stop holds one thread and the rest of the program keeps running. a
    // client told otherwise would render a whole-program stop that never
    // happened
    assert_eq!(stopped["body"]["allThreadsStopped"], false);
    let thread = stopped["body"]["threadId"].clone();

    let threads = client.request("threads", &serde_json::json!({}));
    assert!(
        !threads["body"]["threads"]
            .as_array()
            .expect("a thread list")
            .is_empty(),
        "the census reported no threads at all: {threads}"
    );

    let stack = client.request("stackTrace", &serde_json::json!({ "threadId": thread }));
    let frames = stack["body"]["stackFrames"]
        .as_array()
        .expect("a stack is an array");
    assert_eq!(frames[0]["name"], "work", "the stack was {stack}");
    assert_eq!(frames[0]["line"], line);
    assert_eq!(
        frames[0]["source"]["path"].as_str(),
        fixture.path().to_str()
    );
    // `main`, `<module>`, and no frame of bpd's own: the `-c` the interpreter
    // was entered through is the parent of the program's module frame
    assert_eq!(
        frames
            .iter()
            .map(|frame| &frame["name"])
            .collect::<Vec<_>>(),
        vec!["work", "main", "<module>"],
        "the stack was {stack}"
    );
    let frame = frames[0]["id"].clone();

    let scopes = client.request("scopes", &serde_json::json!({ "frameId": frame }));
    let named: Vec<&str> = scopes["body"]["scopes"]
        .as_array()
        .expect("scopes are an array")
        .iter()
        .map(|scope| scope["name"].as_str().expect("a scope has a name"))
        .collect();
    assert_eq!(
        named,
        vec!["locals", "global"],
        "the frame's own names as one list, as pycharm's python debugger shows \
         them, and the module's apart"
    );
    let local = scopes["body"]["scopes"][0]["variablesReference"].clone();

    let variables = client.request(
        "variables",
        &serde_json::json!({ "variablesReference": local }),
    );
    let total = variable(&variables, "total");
    assert_eq!(total["value"], "2", "the locals were {variables}");
    assert_eq!(total["type"], "int");

    let evaluated = client.request(
        "evaluate",
        &serde_json::json!({ "expression": "total * 10", "frameId": frame }),
    );
    assert_eq!(evaluated["body"]["result"], "20");

    // the write, and the whole point of the test: the program's own output is
    // what proves the compiled code received it
    let written = client.request(
        "setVariable",
        &serde_json::json!({ "variablesReference": local, "name": "total", "value": "41" }),
    );
    assert_eq!(written["body"]["value"], "41");

    client.request("next", &serde_json::json!({ "threadId": thread }));
    let stepped = client.event("stopped");
    assert_eq!(stepped["body"]["reason"], "step");

    client.request("continue", &serde_json::json!({ "threadId": thread }));

    let exited = client.event("exited");
    assert_eq!(
        exited["body"]["exitCode"], 3,
        "the program calls sys.exit(3)"
    );
    client.event("terminated");

    // the program's own stdout came through as `output` events rather than into
    // the protocol stream, and it says the write landed
    let said = client.output();
    assert!(
        said.contains("total 41"),
        "the program printed {said:?}, so the write never reached the frame the \
         compiled code reads"
    );
    // and the line the stop was on had not run yet, so the program computed
    // `doubled` from the written value rather than from the one it had
    assert!(
        said.contains("doubled 82"),
        "the program printed {said:?}, so the line it was held on ran against \
         the old value"
    );

    client.request("disconnect", &serde_json::json!({}));
    client.finish_after_the_program_exited(3);
}

/// a program with two threads that each reach a breakpoint, the main one first
///
/// the worker sleeps before its line so that the main thread is held first and
/// is still held when the worker arrives. the second stop then happens while
/// the client is saying nothing at all, which is the shape under test
const TWO_THREADS: &str = r"import threading
import time


def worker():
    time.sleep(0.5)
    inner = 1
    later = inner + 1
    return later


def main():
    thread = threading.Thread(target=worker)
    thread.start()
    total = 1
    doubled = total * 2
    thread.join()
    return doubled


main()
";

fn a_second_thread_stopping_while_the_first_is_held_is_announced_unasked(transport: Transport) {
    let fixture = Fixture::new("two_threads", TWO_THREADS);
    let mut client = Client::start(transport);

    client.request("initialize", &serde_json::json!({ "adapterID": "bpd" }));
    client.request(
        "launch",
        &serde_json::json!({
            "program": fixture.path(),
            "python": interpreter(),
        }),
    );
    client.event("initialized");
    let in_main = line_of(TWO_THREADS, "doubled = total * 2");
    let in_worker = line_of(TWO_THREADS, "later = inner + 1");
    let set = client.request(
        "setBreakpoints",
        &serde_json::json!({
            "source": { "path": fixture.path() },
            "breakpoints": [ { "line": in_main }, { "line": in_worker } ],
        }),
    );
    assert_eq!(set["body"]["breakpoints"][0]["verified"], true, "{set}");
    assert_eq!(set["body"]["breakpoints"][1]["verified"], true, "{set}");
    client.request("configurationDone", &serde_json::json!({}));

    // the main thread stops first, and is held. nothing is asked after this:
    // the worker's stop has to arrive on its own, because a client that is
    // shown it only at its next request is one rendering a thread as running
    // for as long as the person looks at the first
    let first = client.event("stopped");
    assert_eq!(first["body"]["reason"], "breakpoint");
    let requests_before = client.seq;
    let second = client.event("stopped");
    assert_eq!(second["body"]["reason"], "breakpoint");
    assert_ne!(
        second["body"]["threadId"], first["body"]["threadId"],
        "the second stop is the other thread's: {second}"
    );
    assert_eq!(
        client.seq, requests_before,
        "the second stop was only announced after the client asked something"
    );

    // both are held, and both can be let go
    client.request(
        "continue",
        &serde_json::json!({ "threadId": second["body"]["threadId"] }),
    );
    client.request(
        "continue",
        &serde_json::json!({ "threadId": first["body"]["threadId"] }),
    );
    client.event("exited");
    client.event("terminated");
    client.request("disconnect", &serde_json::json!({}));
    client.finish();
}

/// a program with two threads, the second of which reaches its breakpoint only
/// once the client has said it is busy
///
/// the worker waits for a file rather than for a length of time, so that its
/// stop cannot land in a moment the client was quiet: what is under test is a
/// stop that happens while the client is talking. it writes down when it got
/// there, on the wall clock, so that how long the announcement took is measured
/// from the stop and not from how soon a busy machine scheduled the worker
const WHILE_ASKED: &str = r#"import pathlib
import threading
import time

HERE = pathlib.Path(__file__).parent
GO = HERE / "go"
ARRIVED = HERE / "arrived"


def worker():
    while not GO.exists():
        time.sleep(0.01)
    ARRIVED.write_text(repr(time.time()))
    later = 2
    return later


def main():
    thread = threading.Thread(target=worker)
    thread.start()
    total = 1
    doubled = total * 2
    thread.join()
    return doubled


main()
"#;

/// how many requests the client keeps unanswered at once
///
/// deep enough that the adapter always has the next one waiting: a client that
/// ran dry for a whole slice would give the adapter the quiet moment this test
/// exists to take away, and it would pass for the wrong reason
const ASKING_AHEAD: usize = 256;

/// how soon a stop has to be announced to a client that is talking
///
/// measured, on one machine: 6 to 15 ms with the program looked at before every
/// message, and 3 to 38 seconds over loopback — never, over stdio, inside the
/// watchdog's minute — with it looked at only when the client went quiet. a
/// second is far enough from both that neither a slow machine nor a lucky pause
/// decides the result
const ANNOUNCED_WITHIN: Duration = Duration::from_secs(1);

fn a_second_thread_stopping_is_announced_to_a_client_that_never_stops_asking(transport: Transport) {
    // an editor filling in a variables view asks one thing after another, and
    // the next is sent before the last is answered. the adapter looked at the
    // program only when a client went quiet for a whole slice, so a stop that
    // happened while one was talking sat unread on the connection for as long
    // as it kept talking. `scopes` because it is answered from what the adapter
    // already holds and never reaches the program: a request that does reads
    // past the stop on its way, and would hide it
    let fixture = Fixture::new("while_asked", WHILE_ASKED);
    let mut client = Client::start(transport);

    client.request("initialize", &serde_json::json!({ "adapterID": "bpd" }));
    client.request(
        "launch",
        &serde_json::json!({ "program": fixture.path(), "python": interpreter() }),
    );
    client.event("initialized");
    let set = client.request(
        "setBreakpoints",
        &serde_json::json!({
            "source": { "path": fixture.path() },
            "breakpoints": [
                { "line": line_of(WHILE_ASKED, "doubled = total * 2") },
                { "line": line_of(WHILE_ASKED, "later = 2") },
            ],
        }),
    );
    assert_eq!(set["body"]["breakpoints"][0]["verified"], true, "{set}");
    assert_eq!(set["body"]["breakpoints"][1]["verified"], true, "{set}");
    client.request("configurationDone", &serde_json::json!({}));

    let first = client.event("stopped");
    let held = first["body"]["threadId"].clone();
    let stack = client.request("stackTrace", &serde_json::json!({ "threadId": held }));
    let frame = stack["body"]["stackFrames"][0]["id"].clone();
    let asking = serde_json::json!({ "frameId": frame });

    // busy first, and only then is the worker let go
    let mut outstanding = 0;
    for _ in 0..ASKING_AHEAD {
        client.send("scopes", &asking);
        outstanding += 1;
    }
    std::fs::write(fixture.directory().join("go"), "")
        .expect("the fixture's directory is writable");

    // bounded well inside the watchdog's minute, so that a stop that is never
    // announced fails here, with the count, rather than as an adapter that
    // stopped talking
    let deadline = Instant::now() + PATIENCE / 3;
    let mut answered = 0;
    let second = loop {
        let message = client.next_message();
        if message["type"] == "event" && message["event"] == "stopped" {
            break message;
        }
        if message["type"] == "response" {
            assert_eq!(message["success"], true, "{message}");
            answered += 1;
            outstanding -= 1;
        }
        assert!(
            Instant::now() < deadline,
            "the worker's stop was not announced to a client that never stopped asking — \
             {answered} requests were answered while it sat unread"
        );
        client.send("scopes", &asking);
        outstanding += 1;
    };
    let announced = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("the clock is after 1970")
        .as_secs_f64();
    let arrived: f64 = std::fs::read_to_string(fixture.directory().join("arrived"))
        .expect("the worker wrote down when it arrived, before the line it stopped on")
        .trim()
        .parse()
        .expect("the worker wrote a number");
    let took = Duration::from_secs_f64((announced - arrived).max(0.0));
    assert!(
        took < ANNOUNCED_WITHIN,
        "the worker's stop was announced {took:?} after it happened, {answered} requests \
         later — a client that is talking is told about a stop as late as one that is not"
    );
    assert_eq!(second["body"]["reason"], "breakpoint", "{second}");
    assert_ne!(
        second["body"]["threadId"], held,
        "the second stop is the worker's: {second}"
    );

    // everything asked is still answered
    while outstanding > 0 {
        if client.next_message()["type"] == "response" {
            outstanding -= 1;
        }
    }
    client.request(
        "continue",
        &serde_json::json!({ "threadId": second["body"]["threadId"] }),
    );
    client.request("continue", &serde_json::json!({ "threadId": held }));
    client.event("exited");
    client.event("terminated");
    client.request("disconnect", &serde_json::json!({}));
    client.finish();
}

/// a program whose only thread goes round a python loop until a file appears
const SPINNING: &str = r#"import pathlib
import sys

HERE = pathlib.Path(__file__).parent
STOP = HERE / "stop"

print("running", flush=True)
going = True
while going:
    going = not STOP.exists()
print("finished", flush=True)
sys.exit(0)
"#;

fn a_running_program_can_be_paused_while_the_adapter_is_waiting_for_it(transport: Transport) {
    // the request that cannot go the way every other one goes: it has to reach
    // a program the session is in the middle of waiting on. so it is delivered
    // on an interrupt while the session is blocked reading its connection, and
    // this is what proves that path is real
    let fixture = Fixture::new("spinner", SPINNING);
    let mut client = Client::start(transport);

    client.request("initialize", &serde_json::json!({}));
    client.request(
        "launch",
        &serde_json::json!({ "program": fixture.path(), "python": interpreter() }),
    );
    client.event("initialized");
    client.request("configurationDone", &serde_json::json!({}));

    // wait until the program is really going round the loop, so the pause is
    // delivered to a program that is running rather than to one still starting
    let deadline = Instant::now() + PATIENCE;
    while !client.output().contains("running") {
        assert!(Instant::now() < deadline, "the program never started");
        client.drain();
    }

    client.request("pause", &serde_json::json!({}));
    let stopped = client.event("stopped");
    assert_eq!(stopped["body"]["reason"], "pause");

    // the acknowledgement says which threads were running python when the pause
    // went on, which is what tells a client whether a stop is coming at all
    assert!(
        client.output().contains("a pause is armed"),
        "the pause acknowledgement never reached the client: {:?}",
        client.output()
    );

    let thread = stopped["body"]["threadId"].clone();
    let stack = client.request("stackTrace", &serde_json::json!({ "threadId": thread }));
    assert!(
        !stack["body"]["stackFrames"]
            .as_array()
            .expect("a stack is an array")
            .is_empty(),
        "a paused thread is held and has a stack: {stack}"
    );

    std::fs::write(fixture.directory().join("stop"), "x").expect("the fixture directory is there");
    client.request("continue", &serde_json::json!({ "threadId": thread }));

    let exited = client.event("exited");
    assert_eq!(exited["body"]["exitCode"], 0);
    client.request("disconnect", &serde_json::json!({}));
    client.finish();
}

fn a_running_program_is_answered_about_itself_without_being_stopped(transport: Transport) {
    // the order an editor asks in. intellij sends `threads` before anything
    // else and sends nothing more until it is answered — so an adapter that
    // left it for the next stop left the editor unable to ask anything, and
    // unable to pause a program that had no reason to stop. the program here
    // never stops on its own, and every question is asked while it runs
    let fixture = Fixture::new("spinner", SPINNING);
    let mut client = Client::start(transport);

    client.request("initialize", &serde_json::json!({}));
    client.request(
        "launch",
        &serde_json::json!({ "program": fixture.path(), "python": interpreter() }),
    );
    client.event("initialized");
    client.request("configurationDone", &serde_json::json!({}));

    let deadline = Instant::now() + PATIENCE;
    while !client.output().contains("running") {
        assert!(Instant::now() < deadline, "the program never started");
        client.drain();
    }

    let threads = client.request("threads", &serde_json::json!({}));
    assert_eq!(threads["success"], true, "{threads}");
    assert!(
        !threads["body"]["threads"]
            .as_array()
            .expect("the threads are an array")
            .is_empty(),
        "a running program has a thread, and the answer named none: {threads}"
    );

    // an extension, which goes the same way as `threads` because it is about
    // the process too — and which is what the parity rule says an editor can
    // reach whenever an agent can
    let trail = client.request("bpd/trail", &serde_json::json!({}));
    assert_eq!(trail["success"], true, "{trail}");

    // a breakpoint set on a line the loop is going round, while it is going
    // round it: bound now, and hit next time round
    let line = line_of(SPINNING, "going = not STOP.exists()");
    let set = client.request(
        "setBreakpoints",
        &serde_json::json!({
            "source": { "path": fixture.path() },
            "breakpoints": [{ "line": line }],
        }),
    );
    assert_eq!(
        set["body"]["breakpoints"][0]["verified"], true,
        "a breakpoint set while the program runs binds at once: {set}"
    );
    let stopped = client.event("stopped");
    assert_eq!(stopped["body"]["reason"], "breakpoint", "{stopped}");

    let thread = stopped["body"]["threadId"].clone();
    client.request(
        "setBreakpoints",
        &serde_json::json!({ "source": { "path": fixture.path() }, "breakpoints": [] }),
    );
    std::fs::write(fixture.directory().join("stop"), "x").expect("the fixture directory is there");
    client.request("continue", &serde_json::json!({ "threadId": thread }));

    let exited = client.event("exited");
    assert_eq!(exited["body"]["exitCode"], 0);
    client.request("disconnect", &serde_json::json!({}));
    client.finish();
}

fn a_client_that_never_stops_asking_is_still_told_the_program_ended(transport: Transport) {
    // the adapter answers a running program's client between waits for the
    // program. a client with a question always pending must not be able to
    // keep it from waiting at all: measured before this test existed, a client
    // asking `threads` back to back was never told the program had ended, and
    // went on asking a program that had long exited
    //
    // the program ends when it is told to, and it is told only once a question
    // has been answered. ending on its own clock instead left the test racing
    // the runner: a loaded one answered nothing inside the window, which says
    // nothing about the adapter
    let fixture = Fixture::new("spinner", SPINNING);
    let mut client = Client::start(transport);

    client.request("initialize", &serde_json::json!({}));
    client.request(
        "launch",
        &serde_json::json!({ "program": fixture.path(), "python": interpreter() }),
    );
    client.event("initialized");
    client.request("configurationDone", &serde_json::json!({}));

    let deadline = Instant::now() + PATIENCE;
    let mut told_to_end = false;
    while !client
        .seen
        .iter()
        .any(|message| message["type"] == "event" && message["event"] == "exited")
    {
        // the last one can cross the program's end on the wire, and that is an
        // answer too: a program that is over has no threads
        let threads = client.request("threads", &serde_json::json!({}));
        assert_eq!(
            threads["success"], true,
            "`threads` was refused as the program ended: {threads}"
        );
        if !told_to_end {
            assert!(
                Instant::now() < deadline,
                "a running program was asked its threads for {PATIENCE:?} and \
                 no question was answered: {threads}"
            );
            if threads["success"] == true {
                std::fs::write(fixture.directory().join("stop"), "x")
                    .expect("the fixture directory is there");
                told_to_end = true;
            }
        }
    }

    let exited = client.event("exited");
    assert_eq!(exited["body"]["exitCode"], 0);
    client.request("disconnect", &serde_json::json!({}));
    client.finish();
}

fn a_program_that_is_over_is_answered_as_having_no_threads(transport: Transport) {
    // intellij asks `threads` right after `configurationDone`, before it has
    // heard anything of the program. an empty program is over by then, and the
    // refusal was an error in front of a person whose program did nothing wrong
    //
    // asked at two of the places an ending can have got to, each held still:
    // the interpreter finalizing, where a module's teardown is what is running
    // and no thread can attach again, and the process gone
    //
    // it spins rather than sleeping: a `time.sleep` on windows' main thread waits
    // on the interrupt's event as well, which cpython closes before it tears the
    // modules down, so there it raises and the program ends without being told to
    let fixture = Fixture::new(
        "ending",
        "import os\n\n\
         STOP = os.path.join(os.path.dirname(__file__), 'stop')\n\n\n\
         class Last:\n    \
             def __del__(self, write=os.write, exists=os.path.exists, stop=STOP):\n        \
                 write(1, b'finalizing\\n')\n        \
                 while not exists(stop):\n            \
                     pass\n\n\n\
         last = Last()\n",
    );
    let mut client = Client::start(transport);

    client.request("initialize", &serde_json::json!({}));
    client.request(
        "launch",
        &serde_json::json!({ "program": fixture.path(), "python": interpreter() }),
    );
    client.event("initialized");
    client.request("configurationDone", &serde_json::json!({}));
    while !client.output().contains("finalizing") {
        client.drain();
    }

    let finalizing = client.request("threads", &serde_json::json!({}));
    assert_eq!(finalizing["success"], true, "{finalizing}");
    assert_eq!(finalizing["body"], serde_json::json!({ "threads": [] }));
    assert!(
        !client.seen_event("exited"),
        "the program was still finalizing when it was asked: {:#?}",
        client.seen
    );

    std::fs::write(fixture.directory().join("stop"), "x").expect("the fixture directory is there");
    let exited = client.event("exited");
    assert_eq!(exited["body"]["exitCode"], 0);
    client.event("terminated");

    let over = client.request("threads", &serde_json::json!({}));
    assert_eq!(over["success"], true, "{over}");
    assert_eq!(over["body"], serde_json::json!({ "threads": [] }));

    client.request("disconnect", &serde_json::json!({}));
    client.finish();
}

fn a_program_that_ended_before_it_could_be_stopped_is_answered_as_having_no_threads(
    transport: Transport,
) {
    // a file that does not compile never reaches its first line, so there is
    // no session at all — and "nothing has been launched yet" was not true
    let fixture = Fixture::new("unparsable", "def\n");
    let mut client = Client::start(transport);

    client.request("initialize", &serde_json::json!({}));
    client.request(
        "launch",
        &serde_json::json!({ "program": fixture.path(), "python": interpreter() }),
    );
    client.event("terminated");

    let threads = client.request("threads", &serde_json::json!({}));
    assert_eq!(threads["success"], true, "{threads}");
    assert_eq!(threads["body"], serde_json::json!({ "threads": [] }));

    client.request("disconnect", &serde_json::json!({}));
    client.finish_after_the_program_exited(1);
}

fn a_breakpoint_in_a_module_that_is_not_imported_yet_is_pending_and_says_so(transport: Transport) {
    // "the breakpoint is set" is the easiest thing in a debugger to claim
    // wrongly. a module the program has not imported has no code object behind
    // it, and DAP has a word for exactly that state
    let fixture = Fixture::new(
        "importer",
        "import later\n\nprint(later.value(), flush=True)\n",
    );
    let sibling = fixture.sibling("later", "def value():\n    return 7\n");

    let mut client = Client::start(transport);
    client.request("initialize", &serde_json::json!({}));
    client.request(
        "launch",
        &serde_json::json!({ "program": fixture.path(), "python": interpreter() }),
    );
    client.event("initialized");

    let set = client.request(
        "setBreakpoints",
        &serde_json::json!({
            "source": { "path": sibling },
            "breakpoints": [ { "line": 2 } ],
        }),
    );
    let breakpoint = &set["body"]["breakpoints"][0];
    assert_eq!(
        breakpoint["verified"], false,
        "nothing has been imported yet: {set}"
    );
    assert_eq!(breakpoint["reason"], "pending");
    assert!(
        breakpoint["message"]
            .as_str()
            .expect("an unbound breakpoint says why")
            .contains("imported later"),
        "the reason was {breakpoint}"
    );

    client.request("configurationDone", &serde_json::json!({}));

    // importing it is what binds it, and the client is told rather than left
    // holding a breakpoint it believes is unset
    let changed = client.event("breakpoint");
    assert_eq!(changed["body"]["breakpoint"]["verified"], true);
    assert_eq!(changed["body"]["breakpoint"]["line"], 2);

    let stopped = client.event("stopped");
    assert_eq!(stopped["body"]["reason"], "breakpoint");

    client.request(
        "continue",
        &serde_json::json!({ "threadId": stopped["body"]["threadId"] }),
    );
    client.event("exited");
    client.request("disconnect", &serde_json::json!({}));
    client.finish();
}

fn a_client_that_configures_before_it_launches_keeps_every_breakpoint_it_set(transport: Transport) {
    // the other half of DAP's handshake, and the one bpd used to have no answer
    // for. the spec orders `launch` against nothing — a client sends it "at any
    // point after the client receives the capabilities" — so the two real
    // clients sit at the two ends of that: vs code launches first and
    // configures afterwards, which every other scenario in this file drives,
    // and the **intellij platform configures first and launches last**, which
    // is this one
    //
    // what it used to get was `setBreakpoints` refused with "nothing has been
    // launched yet". the client dropped the breakpoint, the program ran to the
    // end past the line the user was sitting at, and nothing anywhere said a
    // breakpoint had been thrown away
    let fixture = Fixture::new("configured_first", PROGRAM);
    let mut client = Client::start(transport);

    client.request("initialize", &serde_json::json!({ "adapterID": "bpd" }));

    // the invitation arrives **before** there is a program, because that is
    // what the event means: "the debug adapter is ready to accept configuration
    // requests". an adapter that held it back until a `launch` would leave a
    // client that waits for it, and launches last, waiting for ever
    client.event("initialized");

    let line = line_of(PROGRAM, "doubled = total * 2");
    let set = client.request(
        "setBreakpoints",
        &serde_json::json!({
            "source": { "path": fixture.path() },
            "breakpoints": [ { "line": line } ],
        }),
    );
    assert_eq!(set["success"], true, "the breakpoint was refused: {set}");
    let held = &set["body"]["breakpoints"][0];

    // held, and **not** claimed to be armed. there is no interpreter yet, so
    // there is nothing watching that line, and a solid red dot here is the
    // debugger telling a person it will stop somewhere it cannot
    assert_eq!(
        held["verified"], false,
        "there is no program to bind it in yet: {set}"
    );
    assert_eq!(
        held["reason"], "pending",
        "it binds when the program starts, so an editor has no reason to stop \
         hoping about it: {set}"
    );
    assert!(
        held["message"]
            .as_str()
            .expect("a breakpoint that did not bind says why")
            .contains("no program has been started yet"),
        "the reason was {held}"
    );

    client.request("configurationDone", &serde_json::json!({}));
    client.request(
        "launch",
        &serde_json::json!({ "program": fixture.path(), "python": interpreter() }),
    );

    // and now it is bound for real, against the interpreter rather than a guess
    // about one — reported the way any breakpoint that binds later is
    let changed = client.event("breakpoint");
    assert_eq!(changed["body"]["reason"], "changed", "{changed}");
    assert_eq!(
        changed["body"]["breakpoint"]["verified"], true,
        "the held breakpoint never bound: {changed}"
    );
    assert_eq!(changed["body"]["breakpoint"]["line"], line);

    // the part no answer can stand in for: it fires
    let stopped = client.event("stopped");
    assert_eq!(stopped["body"]["reason"], "breakpoint", "{stopped}");
    let thread = stopped["body"]["threadId"].clone();
    let stack = client.request("stackTrace", &serde_json::json!({ "threadId": thread }));
    assert_eq!(stack["body"]["stackFrames"][0]["line"], line, "{stack}");

    client.request("continue", &serde_json::json!({ "threadId": thread }));
    client.event("exited");
    client.event("terminated");
    client.request("disconnect", &serde_json::json!({}));
    client.finish_after_the_program_exited(3);
}

fn a_by_breakpoint_set_before_the_launch_binds_where_by_run_compiles_the_by_and_hits(
    transport: Transport,
) {
    // the same handshake as the scenario above, in the one file where holding a
    // breakpoint is not merely polite: a `.by` is only compiled once `by run`'s
    // runner runs it, and the map that says the program is a basedpython build
    // is **read at launch**, out of the build directory beside the program. so a
    // client that configures first is asking about a `.by` line at the one moment
    // bpd has no map at all
    //
    // the answer to that is `pending`, not a refusal. `NoSourceMap` is for a
    // program that has no map — a fact that never changes — and spending it on
    // a map that has not been read yet would be the debugger refusing a
    // breakpoint for something it was about to do itself
    //
    // this is also the contract the intellij plugin stands on. it is why the
    // plugin can send what it has to send when the platform tells it to,
    // without having to reach the adapter ahead of the platform's own
    // `setBreakpoints`. and it is what broke when `by run` began compiling each
    // module as its `.by`: a breakpoint sent on as a line of the generated python
    // waited for code nothing named, and stayed `pending` for the whole run
    let build = Build::demo();
    let mut client = Client::start(transport);

    client.request("initialize", &serde_json::json!({ "adapterID": "bpd" }));
    client.event("initialized");

    let line = line_of(SOURCE, "print(answer)");
    let set = client.request(
        "setBreakpoints",
        &serde_json::json!({
            "source": { "path": build.source },
            "breakpoints": [ { "line": line } ],
        }),
    );
    assert_eq!(
        set["success"], true,
        "the `.by` breakpoint was refused: {set}"
    );
    let held = &set["body"]["breakpoints"][0];
    assert_eq!(
        held["verified"], false,
        "there is no interpreter watching that line yet: {set}"
    );
    assert_eq!(
        held["reason"], "pending",
        "a map that has not been read yet is not a map that will never arrive: {set}"
    );
    assert!(
        held["message"]
            .as_str()
            .expect("a breakpoint that did not bind says why")
            .contains("no program has been started yet"),
        "the reason was {held}"
    );

    client.request("configurationDone", &serde_json::json!({}));
    client.request(
        "launch",
        &serde_json::json!({
            "program": build.runner(),
            "python": interpreter(),
            "args": words(&build.arguments()),
        }),
    );

    // the map is read, and the runner compiles the module as its `.by`. the
    // corrections go out as the `breakpoint` event DAP has for exactly this, and
    // every one before the binding says it is still waiting
    let bound = loop {
        let changed = client.event("breakpoint");
        assert_eq!(changed["body"]["reason"], "changed", "{changed}");
        let breakpoint = changed["body"]["breakpoint"].clone();
        if breakpoint["verified"] == true {
            break breakpoint;
        }
        assert_eq!(
            breakpoint["reason"], "pending",
            "the runner has not compiled the `.by` yet, and it will: {changed}"
        );
    };
    // in `.by` terms, which is the only spelling the client ever used
    assert_eq!(bound["line"], line, "{bound}");
    assert_eq!(
        bound["source"]["path"],
        build.source.display().to_string(),
        "{bound}"
    );

    // and it fires, reported as the `.by` line it is
    let stopped = client.event("stopped");
    assert_eq!(stopped["body"]["reason"], "breakpoint", "{stopped}");
    let thread = stopped["body"]["threadId"].clone();
    let stack = client.request("stackTrace", &serde_json::json!({ "threadId": thread }));
    let top = &stack["body"]["stackFrames"][0];
    assert_eq!(top["line"], line, "{stack}");
    assert_eq!(
        top["source"]["path"],
        build.source.display().to_string(),
        "a stop in the build is reported in the file the person wrote: {stack}"
    );
    // the half no answer can stand in for: the program really was held before
    // the line ran, which the file it writes at that line is the witness to
    assert_eq!(
        build.answer(),
        "",
        "the program ran past the line it was supposed to be held on"
    );

    client.request("continue", &serde_json::json!({ "threadId": thread }));
    client.event("exited");
    client.event("terminated");
    assert_eq!(
        build.answer().trim(),
        "5",
        "the program did not run to the end after the stop"
    );
    client.request("disconnect", &serde_json::json!({}));
    client.finish();
}

fn a_by_program_started_through_its_runner_as_a_launcher_is_only_its_own_frames(
    transport: Transport,
) {
    // `by run` starts `<python> _by_runner.py <module>`, and that is what a
    // client hands bpd as the program. measured against a real build before
    // `launcher` existed: three runner frames under every stack, a step over the
    // program's last line that went on through all three of them, and an
    // exception the program did not catch reported at the runner's own module
    let build = Build::demo();
    let mut client = Client::start(transport);

    client.request("initialize", &serde_json::json!({ "adapterID": "bpd" }));
    client.request(
        "launch",
        &serde_json::json!({
            "program": build.runner(),
            "python": interpreter(),
            "args": words(&build.arguments()),
            "launcher": true,
        }),
    );
    client.event("initialized");
    let inside = line_of(SOURCE, "total = a + b");
    let last = line_of(SOURCE, "main()  # entry");
    client.request(
        "setBreakpoints",
        &serde_json::json!({
            "source": { "path": build.source },
            "breakpoints": [ { "line": inside } ],
        }),
    );
    client.request("configurationDone", &serde_json::json!({}));

    // every frame is the program's, in the file the person wrote
    let stopped = client.event("stopped");
    let thread = stopped["body"]["threadId"].clone();
    let stack = client.request("stackTrace", &serde_json::json!({ "threadId": thread }));
    let frames: Vec<(String, String)> = stack["body"]["stackFrames"]
        .as_array()
        .expect("a stack is a list of frames")
        .iter()
        .map(|frame| {
            (
                frame["name"].as_str().unwrap_or_default().to_string(),
                frame["source"]["path"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
            )
        })
        .collect();
    let source = build.source.display().to_string();
    assert_eq!(
        frames,
        [
            ("add".to_string(), source.clone()),
            ("main".to_string(), source.clone()),
            ("<module>".to_string(), source),
        ],
        "{stack}"
    );

    // out to the module's last statement, and a step over it lets the program
    // end, where the runner's frames used to be three more places to stop
    client.request(
        "setBreakpoints",
        &serde_json::json!({ "source": { "path": build.source }, "breakpoints": [] }),
    );
    for _ in 0..2 {
        client.request("stepOut", &serde_json::json!({ "threadId": thread }));
        client.event("stopped");
    }
    let stack = client.request("stackTrace", &serde_json::json!({ "threadId": thread }));
    assert_eq!(stack["body"]["stackFrames"][0]["line"], last, "{stack}");
    let steps_before = client
        .seen
        .iter()
        .filter(|message| message["type"] == "event" && message["event"] == "stopped")
        .count();
    client.request("next", &serde_json::json!({ "threadId": thread }));
    let exited = client.event("exited");
    assert_eq!(
        exited["body"]["exitCode"], 0,
        "the step over the last line ran the program to its end"
    );
    assert_eq!(
        client
            .seen
            .iter()
            .filter(|message| message["type"] == "event" && message["event"] == "stopped")
            .count(),
        steps_before,
        "the step stopped somewhere on the way out: {:#?}",
        client.seen
    );
    client.event("terminated");
    client.request("disconnect", &serde_json::json!({}));
    client.finish();
}

fn a_frame_at_no_line_says_so_rather_than_naming_line_zero_of_a_file(transport: Transport) {
    // `by run` compiles a line the transpiler wrote on its own onto line 0 of
    // the `.by`, because no line of it is behind it. measured in the IDE before
    // this: `_LazyFrom.__getattr__ main.by:0` and `_soundness_iter main.by:0`,
    // a place an editor opens at the top of the file. DAP's own rule is that a
    // frame's line is 0 only when it has no source to be a line of
    let build = Build::through();
    let mut client = Client::start(transport);

    client.request("initialize", &serde_json::json!({ "adapterID": "bpd" }));
    client.request(
        "launch",
        &serde_json::json!({
            "program": build.runner(),
            "python": interpreter(),
            "args": words(&build.arguments()),
            "launcher": true,
        }),
    );
    client.event("initialized");
    client.request(
        "setBreakpoints",
        &serde_json::json!({
            "source": { "path": build.source },
            "breakpoints": [ { "line": line_of(THROUGH, "return x * 2") } ],
        }),
    );
    client.request("configurationDone", &serde_json::json!({}));

    let stopped = client.event("stopped");
    let thread = stopped["body"]["threadId"].clone();
    let stack = client.request("stackTrace", &serde_json::json!({ "threadId": thread }));
    let helper = &stack["body"]["stackFrames"][1];
    assert_eq!(helper["name"], "apply", "{stack}");
    assert_eq!(helper["line"], 0, "{stack}");
    assert!(
        helper["source"]["path"].is_null(),
        "a frame at no line names no file to open at line 0: {helper}"
    );
    assert_eq!(
        helper["source"]["name"], "demo.by",
        "and still says which file the code is in: {helper}"
    );
    let origin = helper["source"]["origin"].as_str().unwrap_or_default();
    assert!(
        origin.contains("no line"),
        "the source says why there is no line: {helper}"
    );

    client.request("continue", &serde_json::json!({ "threadId": thread }));
    client.event("exited");
    client.event("terminated");
    client.request("disconnect", &serde_json::json!({}));
    client.finish();
}

fn a_by_breakpoint_in_a_module_by_run_imports_is_held_until_the_import_binds_it(
    transport: Transport,
) {
    // the other shape `by run` has: the module it runs imports the `.by` a person
    // set a breakpoint in. so a breakpoint the intellij platform sends before the
    // launch waits twice — for the map, which is read at launch out of the
    // directory beside the runner, and then for the import, which is the first
    // moment the runner compiles the `.by` and there is code for it to be on
    //
    // neither wait may be answered as a refusal. between the two the answer is
    // still `pending`, and the import is what binds it, told to the client as a
    // `breakpoint` event in `.by` terms
    let build = Build::demo();
    std::fs::write(build.root().join("entry.py"), "import demo\n")
        .expect("the entry module is written");
    let mut client = Client::start(transport);

    client.request("initialize", &serde_json::json!({ "adapterID": "bpd" }));
    client.event("initialized");

    let line = line_of(SOURCE, "print(answer)");
    let set = client.request(
        "setBreakpoints",
        &serde_json::json!({
            "source": { "path": build.source },
            "breakpoints": [ { "line": line } ],
        }),
    );
    assert_eq!(
        set["success"], true,
        "the `.by` breakpoint was refused: {set}"
    );
    assert_eq!(set["body"]["breakpoints"][0]["reason"], "pending", "{set}");

    client.request("configurationDone", &serde_json::json!({}));
    client.request(
        "launch",
        &serde_json::json!({
            "program": build.runner(),
            "python": interpreter(),
            "args": words(&build.arguments_running("entry")),
        }),
    );

    // every correction up to the one the import makes says it is still
    // waiting, and none of them gives up on it
    let bound = loop {
        let changed = client.event("breakpoint");
        let breakpoint = changed["body"]["breakpoint"].clone();
        if breakpoint["verified"] == true {
            break breakpoint;
        }
        assert_eq!(
            breakpoint["reason"], "pending",
            "a `.by` line in a module that is not imported yet will still bind: {changed}"
        );
    };
    assert_eq!(bound["line"], line, "{bound}");
    assert_eq!(
        bound["source"]["path"],
        build.source.display().to_string(),
        "{bound}"
    );

    let stopped = client.event("stopped");
    assert_eq!(stopped["body"]["reason"], "breakpoint", "{stopped}");
    let thread = stopped["body"]["threadId"].clone();
    let stack = client.request("stackTrace", &serde_json::json!({ "threadId": thread }));
    let top = &stack["body"]["stackFrames"][0];
    assert_eq!(top["line"], line, "{stack}");
    assert_eq!(
        top["source"]["path"],
        build.source.display().to_string(),
        "{stack}"
    );
    assert_eq!(
        build.answer(),
        "",
        "the program ran past the line it was supposed to be held on"
    );

    client.request("continue", &serde_json::json!({ "threadId": thread }));
    client.event("exited");
    client.event("terminated");
    assert_eq!(build.answer().trim(), "5", "the program did not finish");
    client.request("disconnect", &serde_json::json!({}));
    client.finish();
}

/// program arguments as the strings a `launch` request carries them as
fn words(arguments: &[std::ffi::OsString]) -> Vec<String> {
    arguments
        .iter()
        .map(|argument| argument.to_string_lossy().into_owned())
        .collect()
}

fn an_editor_can_run_a_whole_investigation_the_way_an_agent_can(transport: Transport) {
    // the parity rule, at the far end: a debug script is a capability of the
    // core, so it is not an agent's alone. DAP has no request of its own for one
    // and never will, so it is an extension — and a client sends it with the
    // `customRequest` every DAP client has
    let fixture = Fixture::new("scripted", PROGRAM);
    let mut client = Client::start(transport);

    client.request("initialize", &serde_json::json!({ "adapterID": "bpd" }));
    client.request(
        "launch",
        &serde_json::json!({ "program": fixture.path(), "python": interpreter() }),
    );
    client.event("initialized");
    client.request(
        "setBreakpoints",
        &serde_json::json!({
            "source": { "path": fixture.path() },
            "breakpoints": [ { "line": line_of(PROGRAM, "total = seed + 1") } ],
        }),
    );
    client.request("configurationDone", &serde_json::json!({}));

    let stopped = client.event("stopped");
    let thread = stopped["body"]["threadId"].clone();

    let ran = client.request(
        "bpd/runScript",
        &serde_json::json!({
            "threadId": thread,
            "steps": [
                { "step": "step_over" },
                {
                    "step": "if",
                    "predicate": { "expression": "total == 2" },
                    "then": [ { "step": "eval", "expression": "total * 10" } ],
                    "otherwise": [ { "step": "log", "note": "the seed was not 1" } ],
                },
            ],
            "budget": { "steps": 10, "wall_ms": 30000, "bytes": 65536 },
        }),
    );

    assert_eq!(ran["success"], true, "the script was refused: {ran}");
    let records = ran["body"]["records"]
        .as_array()
        .expect("a transcript has records");
    assert_eq!(records.len(), 3, "{ran}");
    assert_eq!(
        records[0]["did"]["landed"]["to"]["place"]["line"],
        line_of(PROGRAM, "doubled = total * 2"),
        "the step landed on the next line and the transcript says where: {ran}"
    );
    assert_eq!(records[1]["did"]["answered"]["value"], true);
    assert_eq!(
        records[2]["did"]["result"]["value"]["content"]["text"],
        "20"
    );
    assert_eq!(ran["body"]["outcome"]["outcome"], "ran");

    // a script ends leaving a thread held at a stop the client was never told
    // about by an event, so the adapter announces it — the same rule as any
    // other stop that arrives while a request is being answered
    let announced = client.event("stopped");
    assert_eq!(announced["body"]["reason"], "step", "{announced}");

    client.request("continue", &serde_json::json!({ "threadId": thread }));
    client.event("exited");
    client.event("terminated");
    client.request("disconnect", &serde_json::json!({}));
    client.finish_after_the_program_exited(3);
}

fn an_editor_can_ask_what_changed_between_two_stops(transport: Transport) {
    // the parity rule again: the declarative query and the difference between
    // two of its answers are capabilities of the core, so they are not an
    // agent's alone. "what changed between here and there" is a thing a person
    // wants, and no editor offers it
    let fixture = Fixture::new("compared", PROGRAM);
    let mut client = Client::start(transport);

    client.request("initialize", &serde_json::json!({ "adapterID": "bpd" }));
    client.request(
        "launch",
        &serde_json::json!({ "program": fixture.path(), "python": interpreter() }),
    );
    client.event("initialized");
    client.request(
        "setBreakpoints",
        &serde_json::json!({
            "source": { "path": fixture.path() },
            "breakpoints": [ { "line": line_of(PROGRAM, "doubled = total * 2") } ],
        }),
    );
    client.request("configurationDone", &serde_json::json!({}));

    let stopped = client.event("stopped");
    let thread = stopped["body"]["threadId"].clone();

    let before = client.request(
        "bpd/state",
        &serde_json::json!({
            "threadId": thread,
            "query": { "frames": 1, "scopes": ["local"], "source": 1 },
        }),
    );
    assert_eq!(before["success"], true, "the query was refused: {before}");
    assert_eq!(
        before["body"]["state"]["frames"][0]["frame"]["function"],
        "work"
    );
    assert_eq!(
        before["body"]["state"]["frames"][0]["frame"]["kind"], "python",
        "a frame says what it is, so nothing reads a synthesised one as real"
    );

    // one step, and the line the program is on has run: `doubled` was unbound
    // and now holds a number
    client.request("next", &serde_json::json!({ "threadId": thread }));
    client.event("stopped");
    let after = client.request(
        "bpd/state",
        &serde_json::json!({
            "threadId": thread,
            "query": { "frames": 1, "scopes": ["local"] },
        }),
    );

    let difference = client.request(
        "bpd/diff",
        &serde_json::json!({
            "before": before["body"]["id"],
            "after": after["body"]["id"],
        }),
    );
    assert_eq!(
        difference["success"], true,
        "the difference was refused: {difference}"
    );

    let changed = difference["body"]["changed"]
        .as_array()
        .expect("changed is an array");
    assert!(
        changed.iter().any(|change| {
            change["subject"]["name"] == "doubled"
                && change["before"]["seen"] == "unbound"
                && change["after"]["value"]["content"]["text"] == "4"
        }),
        "the line assigned `doubled`, and it was unbound before it ran: \
         {difference}"
    );

    client.request("continue", &serde_json::json!({ "threadId": thread }));
    client.event("exited");
    // the program's own words, which is what says the numbers above were real
    assert!(
        client.output().contains("doubled 4"),
        "the program printed what the diff said it computed"
    );
    client.event("terminated");
    client.request("disconnect", &serde_json::json!({}));
    client.finish_after_the_program_exited(3);
}

fn an_editor_can_ask_why_the_ui_recomposed_and_be_handed_the_next_record_as_data(
    transport: Transport,
) {
    // the parity rule once more: the trace ring of basedpython-ui is a
    // capability of the core, so an editor reaches it — as a custom request
    // for the ring, and as a custom event for the records written while the
    // program runs. the program is the stand-in runtime the engine's own tests
    // read, and what it wrote is what comes back
    let fixture = Fixture::new("recomposing", bpd_test::basedpython_ui::RECOMPOSING);
    bpd_test::basedpython_ui::stand_in(&fixture);
    let mut client = Client::start(transport);

    client.request("initialize", &serde_json::json!({ "adapterID": "bpd" }));
    client.request(
        "launch",
        &serde_json::json!({ "program": fixture.path(), "python": interpreter() }),
    );
    client.event("initialized");
    client.request(
        "setBreakpoints",
        &serde_json::json!({
            "source": { "path": fixture.path() },
            "breakpoints": [ { "line": line_of(bpd_test::basedpython_ui::RECOMPOSING, "done = 1") } ],
        }),
    );
    client.request("configurationDone", &serde_json::json!({}));
    client.event("stopped");

    let ring = client.request("bpd/recompositions", &serde_json::json!({}));
    assert_eq!(ring["success"], true, "the ring was refused: {ring}");
    assert_eq!(ring["body"]["format"], 1, "{ring}");
    assert_eq!(ring["body"]["tracing"], true, "{ring}");
    assert_eq!(ring["body"]["records"]["dropped"], 0, "{ring}");
    let records = ring["body"]["records"]["kept"]
        .as_array()
        .expect("the records are an array");
    assert_eq!(records.len(), 3, "{ring}");
    assert_eq!(records[0]["record"], "write", "{ring}");
    assert_eq!(records[1]["record"], "run", "{ring}");
    assert_eq!(records[1]["name"], "Counter", "{ring}");
    assert_eq!(records[1]["origin"], "self", "{ring}");
    assert_eq!(records[1]["causes"][0]["cause"], "state", "{ring}");
    assert_eq!(records[1]["causes"][0]["declared_name"], "count", "{ring}");
    assert_eq!(records[1]["causes"][0]["old"], "0", "{ring}");
    assert_eq!(records[1]["causes"][0]["new"], "2", "{ring}");
    assert_eq!(
        records[1]["defined"]["file"],
        fixture.path().display().to_string(),
        "{ring}"
    );
    assert_eq!(
        records[1]["defined"]["line"],
        line_of(bpd_test::basedpython_ui::RECOMPOSING, "def Counter"),
        "{ring}"
    );
    assert_eq!(
        records[1]["defined"]["generated"],
        serde_json::Value::Null,
        "nothing mapped a plain python program: {ring}"
    );
    assert_eq!(records[2]["record"], "frame", "{ring}");

    // opting into the record as data, and turning the stream on. the program
    // writes one more record after the breakpoint, and it arrives as an event
    // before the program is reported over
    client.request(
        "bpd/understands",
        &serde_json::json!({ "events": ["bpd/recomposition"] }),
    );
    let watching = client.request(
        "bpd/watchRecompositions",
        &serde_json::json!({ "on": true }),
    );
    assert_eq!(watching["success"], true, "{watching}");
    assert_eq!(watching["body"]["watching"], true, "{watching}");

    let stopped_thread = client
        .seen
        .iter()
        .rev()
        .find(|message| message["type"] == "event" && message["event"] == "stopped")
        .map(|message| message["body"]["threadId"].clone())
        .expect("a stop was announced");
    client.request(
        "continue",
        &serde_json::json!({ "threadId": stopped_thread }),
    );
    let recomposed = client.event("bpd/recomposition");
    assert_eq!(
        recomposed["body"]["record"]["record"], "run",
        "{recomposed}"
    );
    assert_eq!(
        recomposed["body"]["dropped_before"], 0,
        "the count of what the agent dropped ahead of the record rides the \
         event, and nothing was: {recomposed}"
    );
    assert_eq!(
        recomposed["body"]["record"]["name"], "Later",
        "{recomposed}"
    );
    assert_eq!(
        recomposed["body"]["record"]["causes"][0]["cause"], "invalidated",
        "{recomposed}"
    );
    client.event("exited");
    client.event("terminated");
    // and a client that read the record as data was not narrated at as well
    assert!(
        !client.output().contains("`Later`"),
        "the record went out as data and was narrated too: {}",
        client.output()
    );
    client.request("disconnect", &serde_json::json!({}));
    client.finish();
}

fn a_recomposition_watch_asked_for_before_the_launch_sees_the_first_record(transport: Transport) {
    // the watch is asked for so that the first frame is seen, and the client
    // that asks for it — the basedpython plugin, on the intellij platform —
    // configures first and launches last. it used to be refused there with
    // "nothing has been launched yet", so every session opened on a warning and
    // the stream began at the first stop, after the records it was asked for
    //
    // there is no breakpoint in this session. the program runs start to end
    // without a stop, and every record it writes has to arrive anyway
    let fixture = Fixture::new("watched_first", bpd_test::basedpython_ui::RECOMPOSING);
    bpd_test::basedpython_ui::stand_in(&fixture);
    let mut client = Client::start(transport);

    client.request("initialize", &serde_json::json!({ "adapterID": "bpd" }));
    client.event("initialized");
    client.request(
        "bpd/understands",
        &serde_json::json!({ "events": ["bpd/recomposition"] }),
    );

    // held, and not claimed. nothing is forwarding anything before there is a
    // program, and `pending` is how a client tells that from a watch refused
    let watching = client.request(
        "bpd/watchRecompositions",
        &serde_json::json!({ "on": true }),
    );
    assert_eq!(watching["success"], true, "{watching}");
    assert_eq!(watching["body"]["watching"], false, "{watching}");
    assert_eq!(watching["body"]["pending"], true, "{watching}");

    client.request("configurationDone", &serde_json::json!({}));
    client.request(
        "launch",
        &serde_json::json!({ "program": fixture.path(), "python": interpreter() }),
    );

    // the first record the program writes, which is before any stop could
    // have re-sent the watch — so the one held is the one that saw it
    let first = client.event("bpd/recomposition");
    assert_eq!(first["body"]["record"]["record"], "write", "{first}");
    let run = client.event("bpd/recomposition");
    assert_eq!(run["body"]["record"]["record"], "run", "{run}");
    assert_eq!(run["body"]["record"]["name"], "Counter", "{run}");
    client.event("exited");
    client.event("terminated");
    assert!(
        client
            .output()
            .contains("bpd is forwarding every trace record"),
        "the watch going on is said where it always is: {}",
        client.output()
    );
    client.request("disconnect", &serde_json::json!({}));
    client.finish();
}

fn a_catchpoint_set_before_the_launch_is_checked_when_the_program_starts_and_holds_it(
    transport: Transport,
) {
    // a client configures before it launches, so the set arrives before there
    // is an interpreter to check a name against. it is answered `pending`,
    // held, and sent when the program starts — and the one the program then
    // refuses is said, because its `pending` is no longer true
    let source = "import pathlib\n\
                  target = pathlib.Path(__file__).with_name('made')\n\
                  handle = open(target, 'w')\n\
                  handle.close()\n";
    let fixture = Fixture::new("opens", source);
    let mut client = Client::start(transport);
    client.request("initialize", &serde_json::json!({ "adapterID": "bpd" }));
    client.event("initialized");

    let set = client.request(
        "bpd/setCatchpoints",
        &serde_json::json!({ "catchpoints": [
            { "id": 1, "event": "open", "condition": "str(args[0]).endswith('made')" },
            { "id": 2, "event": "socket.conect" },
            { "id": 3, "event": "open", "condition": "str(args[0]).endswith('made')" },
        ] }),
    );
    assert_eq!(set["success"], true, "{set}");
    for answer in set["body"]["catchpoints"]
        .as_array()
        .expect("one per catchpoint")
    {
        assert_eq!(answer["verified"], false, "{set}");
        assert_eq!(answer["reason"], "pending", "{set}");
    }

    client.request("configurationDone", &serde_json::json!({}));
    client.request(
        "launch",
        &serde_json::json!({ "program": fixture.path(), "python": interpreter() }),
    );

    let stopped = client.event("stopped");
    assert_eq!(stopped["body"]["reason"], "catchpoint", "{stopped}");
    let said = stopped["body"]["description"]
        .as_str()
        .expect("a stop is described");
    assert!(said.contains("`open(") && said.contains("made"), "{said}");
    // which catchpoints made the stop, as data: a client acts on the one that
    // fired — removing it once hit, counting it — and its ids are numbered apart
    // from the breakpoints', so `hitBreakpointIds` cannot carry them. both of
    // the two that matched, and not the one that was refused
    assert_eq!(
        stopped["body"]["bpdCatchpoints"],
        serde_json::json!([1, 3]),
        "{stopped}"
    );
    assert!(
        !fixture.directory().join("made").exists(),
        "the file existed while the program was held at the event that opens it"
    );
    assert!(
        client
            .output()
            .contains("catchpoint 2 was set before the program started")
            && client.output().contains("socket.connect"),
        "the refusal of a catchpoint answered `pending` has to be said: {}",
        client.output()
    );

    let thread = stopped["body"]["threadId"].clone();
    client.request("continue", &serde_json::json!({ "threadId": thread }));
    client.event("exited");
    client.event("terminated");
    assert!(fixture.directory().join("made").exists());
    client.request("disconnect", &serde_json::json!({}));
    client.finish();
}

fn a_catchpoint_whose_condition_raised_is_named_on_the_stop_it_made(transport: Transport) {
    // the program is held because the condition could not say `false`, and the
    // client is shown the catchpoint whose condition it was: the one to edit
    let source = "import pathlib\n\
                  target = pathlib.Path(__file__).with_name('made')\n\
                  handle = open(target, 'w')\n\
                  handle.close()\n";
    let fixture = Fixture::new("opens", source);
    let mut client = Client::start(transport);
    client.request("initialize", &serde_json::json!({ "adapterID": "bpd" }));
    let launched = client.request(
        "launch",
        &serde_json::json!({
            "program": fixture.path(),
            "python": interpreter(),
            "catchpoints": [
                { "id": 4, "event": "open", "condition": "str(args[0]).endswith('made') and 1 / 0" },
            ],
        }),
    );
    assert_eq!(launched["success"], true, "{launched}");
    client.event("initialized");
    client.request("configurationDone", &serde_json::json!({}));

    let stopped = client.event("stopped");
    assert_eq!(stopped["body"]["reason"], "exception", "{stopped}");
    assert_eq!(
        stopped["body"]["bpdCatchpoints"],
        serde_json::json!([4]),
        "{stopped}"
    );
    client.request("disconnect", &serde_json::json!({}));
    client.finish();
}

fn a_catchpoint_the_launch_carries_is_armed_before_the_program_runs_a_line(transport: Transport) {
    // an IDE's DAP layer owns the configuration sequence and sends
    // `configurationDone` without waiting for a request of the plugin's own,
    // so a `bpd/setCatchpoints` sent after the launch can arrive after the
    // program's first lines ran. the launch carries the set for that reason,
    // as it carries `exceptionClasses`: armed at the program's entry, with a
    // refusal said on the console because nothing else reaches the person
    let source = "import pathlib\n\
                  target = pathlib.Path(__file__).with_name('made')\n\
                  handle = open(target, 'w')\n\
                  handle.close()\n";
    let fixture = Fixture::new("opens", source);
    let mut client = Client::start(transport);
    client.request("initialize", &serde_json::json!({ "adapterID": "bpd" }));
    let launched = client.request(
        "launch",
        &serde_json::json!({
            "program": fixture.path(),
            "python": interpreter(),
            "catchpoints": [
                { "id": 1, "event": "open", "condition": "str(args[0]).endswith('made')" },
                { "id": 2, "event": "socket.conect" },
            ],
        }),
    );
    assert_eq!(launched["success"], true, "{launched}");
    client.event("initialized");
    client.request("configurationDone", &serde_json::json!({}));

    let stopped = client.event("stopped");
    assert_eq!(stopped["body"]["reason"], "catchpoint", "{stopped}");
    let said = stopped["body"]["description"]
        .as_str()
        .expect("a stop is described");
    assert!(said.contains("`open(") && said.contains("made"), "{said}");
    assert!(
        !fixture.directory().join("made").exists(),
        "the file existed while the program was held at the event that opens it"
    );
    assert!(
        client
            .output()
            .contains("catchpoint 2 was set before the program started")
            && client.output().contains("socket.connect"),
        "a catchpoint the launch carried and the program refused has to be said: {}",
        client.output()
    );

    let thread = stopped["body"]["threadId"].clone();
    client.request("continue", &serde_json::json!({ "threadId": thread }));
    client.event("exited");
    client.event("terminated");
    assert!(fixture.directory().join("made").exists());
    client.request("disconnect", &serde_json::json!({}));
    client.finish();
}

fn a_launch_that_says_what_the_client_reads_needs_nothing_sent_ahead_of_it(transport: Transport) {
    // the scenario above works only because the client got two requests of its
    // own in ahead of the `launch`. a client whose platform decides when its
    // requests go out cannot promise that — the intellij platform's hook for
    // "ahead of the configuration" is gone from 263.5701 — and one that misses
    // loses the first frame, or has it narrated on the console as prose while
    // it waits for data
    //
    // so both can be said in the launch itself, which cannot arrive after the
    // program has started because it is what starts it. nothing else is sent:
    // no `bpd/understands`, no `bpd/watchRecompositions`
    let fixture = Fixture::new("said_at_launch", bpd_test::basedpython_ui::RECOMPOSING);
    bpd_test::basedpython_ui::stand_in(&fixture);
    let mut client = Client::start(transport);

    client.request("initialize", &serde_json::json!({ "adapterID": "bpd" }));
    client.event("initialized");
    client.request("configurationDone", &serde_json::json!({}));
    let launched = client.request(
        "launch",
        &serde_json::json!({
            "program": fixture.path(),
            "python": interpreter(),
            "understands": ["bpd/recomposition"],
            "watchRecompositions": true,
        }),
    );
    assert_eq!(launched["success"], true, "{launched}");

    // the first record the program writes arrives, as data
    let first = client.event("bpd/recomposition");
    assert_eq!(first["body"]["record"]["record"], "write", "{first}");
    let run = client.event("bpd/recomposition");
    assert_eq!(run["body"]["record"]["record"], "run", "{run}");
    assert_eq!(run["body"]["record"]["name"], "Counter", "{run}");
    client.event("exited");
    client.event("terminated");
    // and only as data. a record narrated as well would be the console
    // repeating what the client already has
    assert!(
        !client.output().contains("`Counter`"),
        "the record went out as data and was narrated too: {}",
        client.output()
    );
    client.request("disconnect", &serde_json::json!({}));
    client.finish();
}

/// a program where running a line twice is visible in what it prints
const REPEATING: &str = r#"import sys


def work(seed):
    total = seed + 1
    total = total + 10
    doubled = total * 2
    print("total", total, flush=True)
    print("doubled", doubled, flush=True)
    return total, doubled


work(1)
sys.exit(0)
"#;

fn an_editor_can_move_where_the_program_carries_on_from(transport: Transport) {
    // set next statement, as an editor really reaches it: `gotoTargets` for the
    // line the user picked, then `goto` with the target it minted. what proves
    // the move happened is the **program's own output** — a line that ran twice
    // prints a different number
    let fixture = Fixture::new("moving", REPEATING);
    let elsewhere = fixture.sibling("elsewhere", "value = 1\n");
    let mut client = Client::start(transport);

    client.request("initialize", &serde_json::json!({ "adapterID": "bpd" }));
    client.request(
        "launch",
        &serde_json::json!({ "program": fixture.path(), "python": interpreter() }),
    );
    client.event("initialized");

    let again = line_of(REPEATING, "total = total + 10");
    let held = line_of(REPEATING, "doubled = total * 2");
    client.request(
        "setBreakpoints",
        &serde_json::json!({
            "source": { "path": fixture.path() },
            "breakpoints": [ { "line": held } ],
        }),
    );
    client.request("configurationDone", &serde_json::json!({}));

    let stopped = client.event("stopped");
    assert_eq!(stopped["body"]["reason"], "breakpoint");
    let thread = stopped["body"]["threadId"].clone();

    // a line in a file no held thread is executing has no target. a line number
    // means nothing without its file, and cpython would take the same number
    // against whatever file the frame happens to be running
    let none = client.request(
        "gotoTargets",
        &serde_json::json!({ "source": { "path": elsewhere }, "line": again }),
    );
    assert_eq!(
        none["body"]["targets"],
        serde_json::json!([]),
        "a file nothing is executing was offered a place to move to: {none}"
    );

    let targets = client.request(
        "gotoTargets",
        &serde_json::json!({ "source": { "path": fixture.path() }, "line": again }),
    );
    let target = targets["body"]["targets"][0].clone();
    assert_eq!(
        target["line"], again,
        "the target has to be the line the client asked about: {targets}"
    );
    assert!(
        target["label"]
            .as_str()
            .expect("a target has a label")
            .contains("work"),
        "the label has to say which frame it is about: {targets}"
    );

    client.request(
        "goto",
        &serde_json::json!({ "threadId": thread, "targetId": target["id"] }),
    );

    // the thread was never resumed, so DAP's answer to a move is a `stopped`
    // event of its own — and this is where a client learns where the frame is
    let moved = client.event("stopped");
    assert_eq!(moved["body"]["reason"], "goto", "the event was {moved}");
    assert_eq!(moved["body"]["threadId"], thread);

    // and the stack agrees. no line event is delivered for the line a jump
    // moves to, so this is derived from the move rather than waited for
    let stack = client.request("stackTrace", &serde_json::json!({ "threadId": thread }));
    assert_eq!(
        stack["body"]["stackFrames"][0]["line"], again,
        "the stack was {stack}"
    );

    // the breakpoint is on a line the move went back **over**, so it fires
    // again when that line runs again. only the destination's own line is
    // passed over, and only for the pass the jump landed in
    client.request("continue", &serde_json::json!({ "threadId": thread }));
    let again_at = client.event("stopped");
    assert_eq!(
        again_at["body"]["reason"], "breakpoint",
        "a breakpoint on a line the jump went back over has to fire when the \
         line runs again: {again_at}"
    );

    client.request(
        "setBreakpoints",
        &serde_json::json!({
            "source": { "path": fixture.path() },
            "breakpoints": [],
        }),
    );
    client.request("continue", &serde_json::json!({ "threadId": thread }));
    let exited = client.event("exited");
    assert_eq!(exited["body"]["exitCode"], 0);
    client.event("terminated");

    let said = client.output();
    assert!(
        said.contains("total 22"),
        "the line the frame moved to did not run again: {said:?}"
    );
    assert!(
        said.contains("doubled 44"),
        "the lines after the destination ran against the old value: {said:?}"
    );

    client.request("disconnect", &serde_json::json!({}));
    client.finish();
}

/// three frames, each saying when it ran
///
/// the prints are the measurement, not bpd's answer: a frame that really ran
/// again prints again, and a frame forced out of the way to reach the one below
/// it prints when the restarted call builds it a second time
const NESTED: &str = r#"import sys


def deepest(v):
    print("deepest", v, flush=True)
    bottom = v * 2
    return bottom


def middle(v):
    print("middle", v, flush=True)
    inner = deepest(v)
    settled = inner
    return settled


def outer(v):
    passed = middle(v)
    print("outer", passed, flush=True)
    return passed


outer(1)
print("done", flush=True)
sys.exit(0)
"#;

/// stop three frames down, with the breakpoint still set
///
/// shared by the two restart scenarios because it is the same session up to the
/// point they differ: which frame of the three is asked to run again
fn held_three_deep(transport: Transport, fixture: &Fixture) -> (Client, serde_json::Value) {
    let mut client = Client::start(transport);

    client.request("initialize", &serde_json::json!({ "adapterID": "bpd" }));
    client.request(
        "launch",
        &serde_json::json!({ "program": fixture.path(), "python": interpreter() }),
    );
    client.event("initialized");

    client.request(
        "setBreakpoints",
        &serde_json::json!({
            "source": { "path": fixture.path() },
            "breakpoints": [ { "line": line_of(NESTED, "bottom = v * 2") } ],
        }),
    );
    client.request("configurationDone", &serde_json::json!({}));

    let stopped = client.event("stopped");
    assert_eq!(stopped["body"]["reason"], "breakpoint");
    let thread = stopped["body"]["threadId"].clone();

    let stack = client.request("stackTrace", &serde_json::json!({ "threadId": thread }));
    assert_eq!(
        named(&stack),
        ["deepest", "middle", "outer", "<module>"],
        "the stack was {stack}"
    );
    (client, thread)
}

/// the functions on a `stackTrace` response, top first
fn named(stack: &serde_json::Value) -> Vec<&str> {
    stack["body"]["stackFrames"]
        .as_array()
        .expect("a stack is frames")
        .iter()
        .map(|frame| frame["name"].as_str().expect("a frame is named"))
        .collect()
}

/// let the program finish, and give back everything it printed
fn ran_to_the_end(client: &mut Client, fixture: &Fixture, thread: &serde_json::Value) -> String {
    client.request(
        "setBreakpoints",
        &serde_json::json!({
            "source": { "path": fixture.path() },
            "breakpoints": [],
        }),
    );
    client.request("continue", &serde_json::json!({ "threadId": thread }));
    let exited = client.event("exited");
    assert_eq!(exited["body"]["exitCode"], 0);
    client.event("terminated");
    client.output()
}

fn a_frame_a_thread_is_executing_is_restarted_where_it_stands(transport: Transport) {
    // the frame the thread is executing is run again where it stands. nothing is
    // let go, so **the event that follows is this same stop announced again**,
    // with the frame somewhere else — and without it a client goes on pointing at
    // the line the frame has just left, which is the whole of "reset frame did
    // nothing" as a person sees it
    let fixture = Fixture::new("restarting_top", NESTED);
    let (mut client, thread) = held_three_deep(transport, &fixture);

    let stack = client.request("stackTrace", &serde_json::json!({ "threadId": thread }));
    client.request(
        "restartFrame",
        &serde_json::json!({ "frameId": stack["body"]["stackFrames"][0]["id"] }),
    );

    let reset = client.event("stopped");
    assert_eq!(
        reset["body"]["reason"], "restart",
        "DAP's own reason for a `restartFrame` landing: {reset}"
    );
    assert_eq!(reset["body"]["threadId"], thread);

    let back = client.request("stackTrace", &serde_json::json!({ "threadId": thread }));
    assert_eq!(
        back["body"]["stackFrames"][0]["line"],
        line_of(NESTED, "def deepest(v):"),
        "the frame is at its first line, and the client has to be able to read \
         that: {back}"
    );
    assert_eq!(named(&back), ["deepest", "middle", "outer", "<module>"]);

    // and it really is going to run again, which is the program's to say
    client.request("continue", &serde_json::json!({ "threadId": thread }));
    let second = client.event("stopped");
    assert_eq!(
        second["body"]["reason"], "breakpoint",
        "the event was {second}"
    );

    let said = ran_to_the_end(&mut client, &fixture, &thread);
    assert_eq!(
        said.matches("deepest 1").count(),
        2,
        "`deepest` ran twice, the second time because it was restarted: {said:?}"
    );
    assert_eq!(
        said.matches("middle 1").count(),
        1,
        "the caller was never touched: {said:?}"
    );

    client.request("disconnect", &serde_json::json!({}));
    client.finish();
}

fn a_frame_below_the_top_is_restarted_by_forcing_the_frames_above_it_out(transport: Transport) {
    // a frame two deep. this one **does** let the thread go — the frames above it
    // have to return before it can be reset — so the stop arrives on the
    // connection, with nothing asked for in between. an adapter that went on
    // believing the old stop was held would never wait for the program, and this
    // event would arrive only when something unrelated woke it
    let fixture = Fixture::new("restarting_deep", NESTED);
    let (mut client, thread) = held_three_deep(transport, &fixture);

    let stack = client.request("stackTrace", &serde_json::json!({ "threadId": thread }));
    let target = stack["body"]["stackFrames"][2].clone();
    assert_eq!(target["name"], "outer", "the stack was {stack}");
    client.request(
        "restartFrame",
        &serde_json::json!({ "frameId": target["id"] }),
    );

    let landed = client.event("stopped");
    assert_eq!(
        landed["body"]["reason"], "restart",
        "the reset of a frame below the top is a `restartFrame` landing like \
         any other: {landed}"
    );
    let description = landed["body"]["description"]
        .as_str()
        .expect("a stop says what it is")
        .to_string();
    let enters_outer = line_of(NESTED, "def outer(v):");
    assert!(
        description.contains("`outer`") && description.contains(&format!(":{enters_outer}")),
        "the description has to name the frame and where it is, in a sentence \
         rather than a debug dump: {description:?}"
    );

    let unwound = client.request("stackTrace", &serde_json::json!({ "threadId": thread }));
    assert_eq!(
        named(&unwound),
        ["outer", "<module>"],
        "the frames above the one reset are gone rather than suspended: \
         {unwound}"
    );
    assert_eq!(
        unwound["body"]["stackFrames"][0]["line"], enters_outer,
        "the stack was {unwound}"
    );

    let said = ran_to_the_end(&mut client, &fixture, &thread);
    assert_eq!(
        said.matches("middle 1").count(),
        2,
        "`middle` was forced out and then called again by the restarted \
         `outer`: {said:?}"
    );
    assert!(
        said.contains("outer 2") && said.contains("done"),
        "the program carried on to its end: {said:?}"
    );

    client.request("disconnect", &serde_json::json!({}));
    client.finish();
}

/// a stack with a frame that can be restarted and one that cannot
///
/// stopped in `leaf`, it can be reset where it stands. `sorts` cannot: `sorted`
/// called `leaf`, and a return bpd made of it would be `sorted`'s to go on with
const OFFERED: &str = "def leaf(n):
    a = n
    print(a)
    return a

def sorts():
    sorted([1], key=leaf)

sorts()
";

fn a_frame_the_restart_would_refuse_is_sent_as_one_that_cannot_be_restarted(transport: Transport) {
    // DAP reads a frame with no `canRestart` as one that **can** be restarted,
    // and intellij greys its reset frame action out only on an explicit
    // `false` — so a stack that said nothing offered a restart on every frame,
    // and taking one up on `sorts` was a refusal
    let fixture = Fixture::new("offered", OFFERED);
    let mut client = Client::start(transport);

    client.request("initialize", &serde_json::json!({ "adapterID": "bpd" }));
    client.request(
        "launch",
        &serde_json::json!({ "program": fixture.path(), "python": interpreter() }),
    );
    client.event("initialized");
    client.request(
        "setBreakpoints",
        &serde_json::json!({
            "source": { "path": fixture.path() },
            "breakpoints": [ { "line": 3 } ],
        }),
    );
    client.request("configurationDone", &serde_json::json!({}));
    let stopped = client.event("stopped");
    assert_eq!(stopped["body"]["reason"], "breakpoint");
    let thread = stopped["body"]["threadId"].clone();

    let stack = client.request("stackTrace", &serde_json::json!({ "threadId": thread }));
    let frames = stack["body"]["stackFrames"]
        .as_array()
        .expect("a stack is frames");
    let offered: Vec<(&str, &serde_json::Value)> = frames
        .iter()
        .map(|frame| {
            (
                frame["name"].as_str().expect("a frame is named"),
                &frame["canRestart"],
            )
        })
        .collect();
    assert_eq!(
        offered,
        [
            ("leaf", &serde_json::json!(true)),
            ("sorts", &serde_json::json!(false)),
            ("<module>", &serde_json::json!(false))
        ],
        "the stack was {stack}"
    );

    // and the restart says the same of the first two
    let refused = client.request(
        "restartFrame",
        &serde_json::json!({ "frameId": frames[1]["id"] }),
    );
    assert_eq!(refused["success"], false, "it was answered: {refused}");
    let restarted = client.request(
        "restartFrame",
        &serde_json::json!({ "frameId": frames[0]["id"] }),
    );
    assert_eq!(restarted["success"], true, "it was refused: {restarted}");
    assert_eq!(client.event("stopped")["body"]["reason"], "restart");

    // held before the first `print` ran, so the reset leaves the program
    // printing exactly what it would have
    let said = ran_to_the_end(&mut client, &fixture, &thread);
    assert_eq!(
        said.lines().filter(|line| *line == "1").count(),
        1,
        "the program printed {said:?}"
    );

    client.request("disconnect", &serde_json::json!({}));
    client.finish();
}

fn a_capability_that_is_not_advertised_is_refused_rather_than_guessed_at(transport: Transport) {
    let fixture = Fixture::new("hit", "x = 1\ny = 2\n");
    let mut client = Client::start(transport);

    client.request("initialize", &serde_json::json!({}));
    client.request(
        "launch",
        &serde_json::json!({ "program": fixture.path(), "python": interpreter() }),
    );
    client.event("initialized");

    let capabilities = client.seen_response("initialize");
    assert_eq!(
        capabilities["body"]["supportsHitConditionalBreakpoints"],
        serde_json::Value::Null,
        "the capability is not advertised, so a client has no reason to send one"
    );

    // and a client that sends one anyway is told why rather than answered with
    // whichever of the four conventions bpd happened to pick
    let refused = client.request(
        "setBreakpoints",
        &serde_json::json!({
            "source": { "path": fixture.path() },
            "breakpoints": [ { "line": 2, "hitCondition": ">5" } ],
        }),
    );
    assert_eq!(refused["success"], false, "it was answered: {refused}");
    assert!(
        refused["message"]
            .as_str()
            .expect("a refusal says why")
            .contains("per-client convention"),
        "the refusal was {refused}"
    );

    client.request("disconnect", &serde_json::json!({}));
    client.finish();
}

/// a line put in a **listening** adapter's own stdin, which no debuggee may read
///
/// under `--listen` the protocol is on the socket, so this is not the protocol —
/// it is the stream of whatever spawned the adapter, and a debuggee that took a
/// byte of it would be taking it from a reader that is already waiting on it.
/// over stdio there is no need for a marker: the protocol *is* the stream, and
/// a program that says far more than a pipe holds, and then stops saying it
///
/// the size is the whole point rather than decoration. a pipe holds about 64 KiB,
/// so a program writing this much **cannot** have written it all by the time it
/// exits — the last of it is still in the pipe, and whatever is reading it has
/// more reads to do after the process is already gone. that is the window this
/// test is about, made a certainty instead of something to wait for
///
/// the last line is distinct so that "the tail arrived" is one assertion rather
/// than a count, and the flush is what puts each line in the pipe as it is
/// written rather than in one block at exit
const A_LOT_TO_SAY: &str = r#"for line in range(4000):
    print(f"line {line} of a program with plenty to say", flush=True)
print("the last thing this program said", flush=True)
"#;

/// the last line `A_LOT_TO_SAY` prints
const THE_LAST_THING: &str = "the last thing this program said";

/// three ways a program ends, chosen by its first argument
///
/// an exit code of its own, an exception it did not catch, and a signal. the
/// last is the one an exit code cannot hold, and it is sent by the program to
/// itself so that nothing in the test races it
const ENDINGS: &str = r#"import os
import signal
import sys

how = sys.argv[1]
if how == "code":
    sys.exit(3)
if how == "raise":
    raise ValueError("left uncaught")
os.kill(os.getpid(), signal.SIGTERM)
"#;

fn the_adapters_own_exit_is_the_programs_when_it_stands_in_for_the_program(transport: Transport) {
    // under `--listen` bpd is started **as the program**: `by run --launcher`
    // starts `LAUNCHER <python> <runner> <module>` and the launcher execs
    // `bpd dap --listen`, so the process the run waits on is bpd. measured
    // before this: `sys.exit(3)` gave an `exited` event saying 3 and a run that
    // ended 0, which is a failing program reported as a passing one
    //
    // over stdio the adapter is the editor's own child and its exit is its own
    let endings: &[(&str, i32)] = if cfg!(unix) {
        // a signalled child is `128 + signal`, the number a shell, java's
        // `Process` and `bpd run` all report for one
        &[("code", 3), ("raise", 1), ("signal", 128 + 15)]
    } else {
        &[("code", 3), ("raise", 1)]
    };
    for (how, code) in endings {
        let fixture = Fixture::new("ending", ENDINGS);
        let mut client = Client::start(transport);

        client.request("initialize", &serde_json::json!({}));
        client.request(
            "launch",
            &serde_json::json!({
                "program": fixture.path(),
                "python": interpreter(),
                "args": [how],
            }),
        );
        client.event("initialized");
        client.request("configurationDone", &serde_json::json!({}));

        let exited = client.event("exited");
        assert_eq!(
            exited["body"]["exitCode"], *code,
            "the `exited` event for `{how}` carries what the program exited with"
        );
        client.event("terminated");
        client.request("disconnect", &serde_json::json!({}));
        client.finish_after_the_program_exited(*code);
    }
}

/// a program that handles `SIGTERM` by writing that it did and exiting 7 — or,
/// given `ignore`, by writing that it did and carrying on, and given `slow`, by
/// taking a second to clean up first
#[cfg(unix)]
const ENDS_ON_SIGTERM: &str = r#"import os, pathlib, signal, sys, time

HERE = pathlib.Path(__file__).parent
IGNORE = sys.argv[1:] == ["ignore"]
SLOW = sys.argv[1:] == ["slow"]


def on_term(signum, frame):
    with (HERE / "handled").open("a") as handled:
        handled.write(f"{signum}\n")
    if SLOW:
        time.sleep(1)
        with (HERE / "handled").open("a") as handled:
            handled.write("cleaned up\n")
    if not IGNORE:
        sys.exit(7)


signal.signal(signal.SIGTERM, on_term)
(HERE / "ready").write_text(str(os.getpid()))
while True:
    time.sleep(0.01)  # running
"#;

/// how a test asks the program to end
#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Asking {
    /// `SIGTERM` to bpd, which is what `by run` and a supervisor send
    Signal,
    /// DAP's `terminate`
    Terminate,
    /// both, the way the intellij platform's Stop does under `by run`
    Both,
}

/// launch [`ENDS_ON_SIGTERM`], let it run and wait until it has said it is
/// ready, holding it at a breakpoint first when `held`, and handing it `args`
#[cfg(unix)]
fn running_until_asked(
    transport: Transport,
    fixture: &Fixture,
    held: bool,
    args: &[&str],
) -> Client {
    let mut client = Client::start(transport);
    client.request("initialize", &serde_json::json!({}));
    client.request(
        "launch",
        &serde_json::json!({
            "program": fixture.path(),
            "python": interpreter(),
            "args": args,
        }),
    );
    client.event("initialized");
    if held {
        client.request(
            "setBreakpoints",
            &serde_json::json!({
                "source": { "path": fixture.path() },
                "breakpoints": [ { "line": line_of(ENDS_ON_SIGTERM, "# running") } ],
            }),
        );
    }
    client.request("configurationDone", &serde_json::json!({}));
    if held {
        client.event("stopped");
    }
    let deadline = Instant::now() + PATIENCE;
    while !fixture.directory().join("ready").exists() {
        assert!(
            Instant::now() < deadline,
            "the program never said it was ready"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    client
}

/// ask a running program to end the way `asking` says, and require that its
/// handler ran **once**, the client was told it exited `code`, and `bpd`
/// exited as it did
#[cfg(unix)]
fn ends_once(transport: Transport, asking: Asking, held: bool) {
    let fixture = Fixture::new("ends_on_sigterm", ENDS_ON_SIGTERM);
    let mut client = running_until_asked(transport, &fixture, held, &[]);

    if matches!(asking, Asking::Signal | Asking::Both) {
        let adapter = client
            .adapter
            .lock()
            .expect("nothing panics holding the adapter")
            .id();
        let sent = Command::new("kill")
            .args(["-TERM", &adapter.to_string()])
            .status()
            .expect("`kill` runs");
        assert!(sent.success(), "the adapter could be signalled");
    }
    if matches!(asking, Asking::Terminate | Asking::Both) {
        let answered = client.request("terminate", &serde_json::json!({}));
        assert_eq!(answered["success"], true, "{answered}");
    }

    let exited = client.event("exited");
    assert_eq!(
        exited["body"]["exitCode"], 7,
        "the handler's own exit: {exited}"
    );
    client.event("terminated");
    let handled = std::fs::read_to_string(fixture.directory().join("handled"))
        .expect("the program's handler ran");
    assert_eq!(
        handled, "15\n",
        "asked once, by {asking:?}, and handled once"
    );
    client.request("disconnect", &serde_json::json!({}));
    client.finish_after_the_program_exited(7);
}

#[cfg(unix)]
fn a_sigterm_to_bpd_is_passed_on_once_and_bpd_exits_as_the_program_did(transport: Transport) {
    // measured through `bpd dap --listen` before this: a `SIGTERM` ended bpd
    // with 143 and left the program running with no parent, its handler never
    // run — which is what an editor's Stop of a `by run` session sends
    ends_once(transport, Asking::Signal, false);
}

#[cfg(unix)]
fn a_terminate_asks_the_program_to_end_the_way_it_can_handle(transport: Transport) {
    // measured before this: `terminate` killed the program — its handler never
    // ran, no `exited`, and bpd ended with 137. the spec's `terminate` is the
    // graceful one: *"typically a debug adapter implements terminate by sending
    // a software signal which the debuggee intercepts"*
    ends_once(transport, Asking::Terminate, false);
}

#[cfg(unix)]
fn a_sigterm_and_a_terminate_together_ask_the_program_once(transport: Transport) {
    // what the intellij platform's Stop sends to a `by run` session: the
    // signal to the process it started, and the request to the adapter
    ends_once(transport, Asking::Both, false);
}

#[cfg(unix)]
fn a_terminate_lets_a_held_program_go_so_that_it_can_handle_the_signal(transport: Transport) {
    // a thread held at a stop runs no python, the signal handler among it
    ends_once(transport, Asking::Terminate, true);
}

#[cfg(unix)]
fn a_disconnect_keeping_the_debuggee_lets_a_terminates_grace_run(transport: Transport) {
    // measured in pycharm 263.7649: Stop sends `terminate`, and the moment it
    // is answered `disconnect` with `terminateDebuggee: false`. bpd killed the
    // program on that, and its handler had 26 ms of the grace it was promised
    let fixture = Fixture::new("ends_on_sigterm", ENDS_ON_SIGTERM);
    let mut client = running_until_asked(transport, &fixture, false, &["slow"]);
    let answered = client.request("terminate", &serde_json::json!({}));
    assert_eq!(answered["success"], true, "{answered}");
    let left = client.request(
        "disconnect",
        &serde_json::json!({ "terminateDebuggee": false }),
    );
    assert_eq!(left["success"], true, "{left}");

    client.finish_after_the_program_exited(7);
    assert_eq!(
        std::fs::read_to_string(fixture.directory().join("handled"))
            .expect("the program's handler ran"),
        "15\ncleaned up\n",
        "the handler had its time, and was asked once"
    );
}

#[cfg(unix)]
fn a_disconnect_keeping_the_debuggee_leaves_it_running(transport: Transport) {
    // the spec ends a launched debuggee on `disconnect` *unless*
    // `terminateDebuggee` says otherwise, and bpd advertises honouring it. the
    // program runs on, undebugged, with bpd still its parent — so what is sent
    // to bpd still reaches it, and bpd exits as it does
    let fixture = Fixture::new("ends_on_sigterm", ENDS_ON_SIGTERM);
    let mut client = running_until_asked(transport, &fixture, true, &[]);
    let left = client.request(
        "disconnect",
        &serde_json::json!({ "terminateDebuggee": false }),
    );
    assert_eq!(left["success"], true, "{left}");

    // let go of the breakpoint it was held at, and stopped by it no more
    let program = std::fs::read_to_string(fixture.directory().join("ready"))
        .expect("the program wrote its pid");
    std::thread::sleep(Duration::from_secs(1));
    let alive = Command::new("kill")
        .args(["-0", &program])
        .status()
        .expect("`kill` runs");
    assert!(
        alive.success(),
        "the program was ended on a disconnect that kept it"
    );
    assert!(
        !fixture.directory().join("handled").exists(),
        "nothing asked it to end"
    );

    let adapter = client
        .adapter
        .lock()
        .expect("nothing panics holding the adapter")
        .id();
    let sent = Command::new("kill")
        .args(["-TERM", &adapter.to_string()])
        .status()
        .expect("`kill` runs");
    assert!(sent.success());
    client.finish_after_the_program_exited(7);
}

#[cfg(unix)]
fn a_stop_during_a_terminates_grace_is_let_go(transport: Transport) {
    // a stop that arrives after the `terminate` was answered is held like any
    // other: its thread runs no python, so the handler it is in never finished
    // and the program was killed when the grace ran out, its cleanup undone
    const STOPS_WHILE_ENDING: &str = r#"import pathlib, signal, sys, time

HERE = pathlib.Path(__file__).parent


def clean_up():
    (HERE / "cleaned").write_text("up")  # cleaning


def on_term(signum, frame):
    while not (HERE / "answered").exists():
        time.sleep(0.01)
    clean_up()
    sys.exit(7)


signal.signal(signal.SIGTERM, on_term)
(HERE / "ready").write_text("")
while True:
    time.sleep(0.01)
"#;
    let fixture = Fixture::new("stops_while_ending", STOPS_WHILE_ENDING);
    let mut client = Client::start(transport);
    client.request("initialize", &serde_json::json!({}));
    client.request(
        "launch",
        &serde_json::json!({ "program": fixture.path(), "python": interpreter() }),
    );
    client.event("initialized");
    client.request(
        "setBreakpoints",
        &serde_json::json!({
            "source": { "path": fixture.path() },
            "breakpoints": [ { "line": line_of(STOPS_WHILE_ENDING, "# cleaning") } ],
        }),
    );
    client.request("configurationDone", &serde_json::json!({}));
    let deadline = Instant::now() + PATIENCE;
    while !fixture.directory().join("ready").exists() {
        assert!(
            Instant::now() < deadline,
            "the program never said it was ready"
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    let answered = client.request("terminate", &serde_json::json!({}));
    assert_eq!(answered["success"], true, "{answered}");
    // the handler holds off until now, so the stop cannot come before the
    // `terminate` was dealt with, where letting go of it was never in doubt
    std::fs::write(fixture.directory().join("answered"), "").expect("the fixture is writable");
    let exited = client.event("exited");
    assert!(
        client.seen_event("stopped"),
        "the breakpoint in the handler was reached, or this proves nothing"
    );
    assert_eq!(
        exited["body"]["exitCode"], 7,
        "the handler's own exit, rather than a kill: {exited}"
    );
    assert!(fixture.directory().join("cleaned").exists());
    client.event("terminated");
    client.request("disconnect", &serde_json::json!({}));
    client.finish_after_the_program_exited(7);
}

#[cfg(unix)]
fn a_terminate_answers_for_a_held_program_the_signal_ends_at_once(transport: Transport) {
    // a program with no handler of its own is ended by the `SIGTERM` itself,
    // held or not, and the resume that follows found no agent to take it.
    // measured on 0.0.1-a4, 3 of 3: the `terminate` was refused with `the agent
    // disconnected while the engine was waiting for the threads to be resumed`,
    // which the intellij platform shows as an error on every Stop at a stop
    const HAS_NO_HANDLER: &str = r#"import pathlib, time

(pathlib.Path(__file__).parent / "ready").write_text("")
while True:
    time.sleep(0.01)  # running
"#;
    let fixture = Fixture::new("has_no_handler", HAS_NO_HANDLER);
    let mut client = Client::start(transport);
    client.request("initialize", &serde_json::json!({}));
    client.request(
        "launch",
        &serde_json::json!({ "program": fixture.path(), "python": interpreter() }),
    );
    client.event("initialized");
    client.request(
        "setBreakpoints",
        &serde_json::json!({
            "source": { "path": fixture.path() },
            "breakpoints": [ { "line": line_of(HAS_NO_HANDLER, "# running") } ],
        }),
    );
    client.request("configurationDone", &serde_json::json!({}));
    client.event("stopped");

    let answered = client.request("terminate", &serde_json::json!({}));
    assert_eq!(answered["success"], true, "{answered}");
    let exited = client.event("exited");
    assert_eq!(
        exited["body"]["exitCode"],
        128 + 15,
        "ended by the signal it was asked with: {exited}"
    );
    client.event("terminated");
    client.request("disconnect", &serde_json::json!({}));
    client.finish_after_the_program_exited(128 + 15);
}

#[cfg(unix)]
#[test]
fn a_program_killed_after_its_client_let_go_of_it_still_exits_as_it_did() {
    // the kill comes while the session is waiting the program out, with nobody
    // left to tell, and how it ended is all that is left of the session
    let fixture = Fixture::new("ends_on_sigterm", ENDS_ON_SIGTERM);
    let mut client = running_until_asked(Transport::Loopback, &fixture, false, &["ignore"]);
    client.request("terminate", &serde_json::json!({}));
    let left = client.request(
        "disconnect",
        &serde_json::json!({ "terminateDebuggee": false }),
    );
    assert_eq!(left["success"], true, "{left}");
    client.finish_after_the_program_exited(128 + 9);
}

#[cfg(unix)]
#[test]
fn a_client_that_hangs_up_after_a_terminate_leaves_the_program_its_grace() {
    // the client going is an end the program does not get to handle, unless it
    // was already asked to end: then it is the same `terminate` it was, and
    // cutting it short is what a `disconnect` with the field unsaid no longer does
    let fixture = Fixture::new("ends_on_sigterm", ENDS_ON_SIGTERM);
    let mut client = running_until_asked(Transport::Stdio, &fixture, false, &["slow"]);
    let answered = client.request("terminate", &serde_json::json!({}));
    assert_eq!(answered["success"], true, "{answered}");
    client.writes = Box::new(std::io::sink());

    client.ended();
    assert_eq!(
        std::fs::read_to_string(fixture.directory().join("handled"))
            .expect("the program's handler ran"),
        "15\ncleaned up\n",
        "the handler had its time"
    );
}

#[cfg(unix)]
#[test]
fn a_sigterm_after_the_program_ended_ends_bpd_rather_than_being_swallowed() {
    // the program is gone, the client has been told and has not left, and there
    // is nothing left for the signal to reach. saying nothing about it left a
    // supervisor with no way to end bpd short of a kill
    let fixture = Fixture::new("ending", ENDINGS);
    let mut client = Client::start(Transport::Loopback);
    client.request("initialize", &serde_json::json!({}));
    client.request(
        "launch",
        &serde_json::json!({
            "program": fixture.path(),
            "python": interpreter(),
            "args": ["code"],
        }),
    );
    client.event("initialized");
    client.request("configurationDone", &serde_json::json!({}));
    client.event("exited");
    client.event("terminated");

    let adapter = client
        .adapter
        .lock()
        .expect("nothing panics holding the adapter")
        .id();
    let sent = Command::new("kill")
        .args(["-TERM", &adapter.to_string()])
        .status()
        .expect("`kill` runs");
    assert!(sent.success());
    assert_eq!(client.ended().code(), Some(128 + 15));
}

#[cfg(unix)]
#[test]
fn a_disconnect_keeping_the_debuggee_holds_nothing_up_for_another_session() {
    // the engine is one object behind one lock, which is why the adapter's wait
    // is sliced. the wait for a released program was not: it held the lock until
    // the program ended, and here the program is waiting for its child, whose
    // session could not ask for anything to let it go
    let fixture = Fixture::new("forker", A_FORK);
    let mut client = Client::start(Transport::Loopback);
    client.request(
        "initialize",
        &serde_json::json!({ "adapterID": "bpd", "supportsStartDebuggingRequest": true }),
    );
    client.request(
        "launch",
        &serde_json::json!({
            "program": fixture.path(),
            "python": interpreter(),
            "debugChildren": true,
        }),
    );
    client.event("initialized");
    client.request("configurationDone", &serde_json::json!({}));

    let asked = client.reverse_request("startDebugging");
    let session = asked["arguments"]["configuration"]["bpdSession"]
        .as_str()
        .unwrap_or_else(|| panic!("the configuration names the session: {asked}"));
    let (endpoint, token) = client.listening_at();

    let left = client.request(
        "disconnect",
        &serde_json::json!({ "terminateDebuggee": false }),
    );
    assert_eq!(left["success"], true, "{left}");

    let mut second = Bystander::connect(endpoint);
    second.send(
        &format!("X-Bpd-Token: {token}\r\n"),
        &format!(
            r#"{{"seq":1,"type":"request","command":"attach","arguments":{{"bpdSession":"{session}","program":"{}"}}}}"#,
            fixture.path().display()
        ),
    );
    let answered = second.next_message();
    assert_eq!(answered["success"], true, "{answered}");
    second.send(
        "",
        r#"{"seq":2,"type":"request","command":"configurationDone","arguments":{}}"#,
    );
    loop {
        let message = second.next_message();
        if message["type"] == "event" && message["event"] == "stopped" {
            break;
        }
    }
    second.send(
        "",
        r#"{"seq":3,"type":"request","command":"continue","arguments":{"threadId":1}}"#,
    );
    client.finish_after_the_program_exited(0);
}

#[cfg(unix)]
#[test]
fn a_program_that_will_not_end_on_terminate_is_ended_after_a_grace() {
    let fixture = Fixture::new("ends_on_sigterm", ENDS_ON_SIGTERM);
    let mut client = running_until_asked(Transport::Loopback, &fixture, false, &["ignore"]);
    let asked = Instant::now();
    client.request("terminate", &serde_json::json!({}));

    let exited = client.event("exited");
    assert_eq!(exited["body"]["exitCode"], 128 + 9, "killed: {exited}");
    let took = asked.elapsed();
    assert!(
        took >= Duration::from_secs(4) && took < PATIENCE,
        "a grace of seconds, and then the end: {took:?}"
    );
    let handled = std::fs::read_to_string(fixture.directory().join("handled"))
        .expect("the program's handler ran");
    assert_eq!(handled, "15\n", "asked once before it was ended");
    client.event("terminated");
    client.request("disconnect", &serde_json::json!({}));
    client.finish_after_the_program_exited(128 + 9);
}

#[cfg(unix)]
#[test]
fn a_sigterm_before_there_is_a_program_ends_bpd_as_it_would_have() {
    let listener = Listener::start();
    let adapter = listener
        .process
        .lock()
        .expect("nothing panics holding the adapter")
        .id();
    let sent = Command::new("kill")
        .args(["-TERM", &adapter.to_string()])
        .status()
        .expect("`kill` runs");
    assert!(sent.success());
    let deadline = Instant::now() + PATIENCE;
    let status = loop {
        if let Some(status) = listener
            .process
            .lock()
            .expect("nothing panics holding the adapter")
            .try_wait()
            .expect("the adapter is a real child")
        {
            break status;
        }
        assert!(Instant::now() < deadline, "`bpd dap` outlived the signal");
        std::thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(status.code(), Some(128 + 15), "{status}");
}

/// the program's own output, and the moment the client is told it is over
///
/// these are two different descriptors: what the program writes goes down a
/// **pipe** the front end reads on threads of its own, and the program being
/// over arrives on the **control connection**. nothing orders one against the
/// other, so without the engine waiting for the first before reporting the
/// second, a client is told the program finished and then handed another line of
/// its output
///
/// that is not a cosmetic ordering. an `exited` event is what a client uses to
/// decide the run is done — to stop tailing the console, to render a result, to
/// tear the session down — and a line arriving after it is a line that reaches
/// nobody. `bpd` claims a run under it is indistinguishable from a bare one, and
/// a bare run does not lose its last line
fn everything_a_program_printed_is_on_the_wire_before_it_is_reported_over(transport: Transport) {
    let fixture = Fixture::new("talker", A_LOT_TO_SAY);
    let mut client = Client::start(transport);

    client.request("initialize", &serde_json::json!({}));
    client.request(
        "launch",
        &serde_json::json!({ "program": fixture.path(), "python": interpreter() }),
    );
    client.event("initialized");
    client.request("configurationDone", &serde_json::json!({}));

    // read no further than `exited`, which is what makes this an assertion about
    // **order** rather than about arrival. the client's cursor stops there, so
    // what it has is exactly the wire up to that event
    let exited = client.event("exited");
    assert_eq!(exited["body"]["exitCode"], 0, "the program runs to its end");

    let said = client.output();
    assert!(
        said.contains(THE_LAST_THING),
        "the program was reported over while the last thing it printed was \
         still in a pipe. the client had {} bytes of its output at that point, \
         ending {:?}",
        said.len(),
        said.chars().rev().take(80).collect::<String>(),
    );
    // and not just the tail: a line dropped out of the middle is the same defect
    // with a luckier ending
    for line in [0, 1_000, 2_500, 3_999] {
        let expected = format!("line {line} of a program with plenty to say");
        assert!(
            said.contains(&expected),
            "the client never got {expected:?}, so what the program wrote and \
             what reached the client are not the same thing"
        );
    }

    client.event("terminated");
    client.request("disconnect", &serde_json::json!({}));
    client.finish();
}

/// a program whose one line follows a library's code that raises and catches
///
/// `json.loads` of a number is not what makes it a library call worth having:
/// the import of `json` is. the import system raises `KeyError`s at itself and
/// catches them, which is exactly what just-my-code keeps from being a stop
const ITS_OWN_LINE: &str = r#"import json

print("the program's own line", json.loads("1"), flush=True)
"#;

fn just_my_code_on_by_default_leaves_the_console_to_the_program(transport: Transport) {
    // `justMyCode` is on unless the configuration turns it off, so anything bpd
    // says about it taking is said on every session — and a client puts bpd's
    // `console` lines in the same console as the program's output. measured on
    // c7d5cb3: the only `console` line of a plain session was the notice that
    // the filter was on, naming three directories, above the program's first
    // line. the filter taking is the client's own setting, and is not said
    let fixture = Fixture::new("own_line", ITS_OWN_LINE);
    let mut client = Client::start(transport);

    client.request("initialize", &serde_json::json!({}));
    client.request(
        "launch",
        &serde_json::json!({ "program": fixture.path(), "python": interpreter() }),
    );
    client.event("initialized");
    client.request("configurationDone", &serde_json::json!({}));
    let exited = client.event("exited");
    assert_eq!(exited["body"]["exitCode"], 0, "the program runs to its end");

    let by_category = |category: &str| -> Vec<&str> {
        client
            .seen
            .iter()
            .filter(|message| message["type"] == "event" && message["event"] == "output")
            .filter(|message| message["body"]["category"] == category)
            .filter_map(|message| message["body"]["output"].as_str())
            .collect()
    };
    // exactly nothing: a filter the debuggee did **not** take is said here, as
    // a refusal, so an empty console is also the filter having taken
    assert_eq!(
        by_category("console"),
        Vec::<&str>::new(),
        "bpd said something on the program's console of a session that asked for \
         nothing but the defaults"
    );
    // `print()` writes `\r\n` on windows, and bpd passes on what the program
    // wrote as it wrote it
    assert_eq!(
        by_category("stdout").concat().replace("\r\n", "\n"),
        "the program's own line 1\n",
        "the program's output is what it printed and nothing else"
    );

    client.event("terminated");
    client.request("disconnect", &serde_json::json!({}));
    client.finish();
}

/// what a debuggee reads there is a DAP message
const NOT_THE_DEBUGGEES: &str = "this line belongs to whatever spawned bpd";

/// a program that reads its own stdin and says exactly what it got
///
/// `read()` rather than one `input()`, because it reads to **end of stream**: it
/// returns the empty string on a stream that is already over, and on a stream
/// somebody else is writing it does not return at all. so a debuggee handed
/// bpd's stdin either prints what it stole or never reaches the next line
const STDIN_PROBE: &str = r#"import sys

print("isatty", sys.stdin.isatty(), flush=True)
print("read", repr(sys.stdin.read()), flush=True)
try:
    input()
    print("input returned", flush=True)
except EOFError as error:
    print("EOFError", error, flush=True)
"#;

fn a_program_that_reads_its_stdin_gets_an_empty_one_rather_than_bpds(transport: Transport) {
    // the debuggee's output is captured on both transports, and its stdin used
    // to be inherited on both. over stdio that made the program a **second
    // reader of the protocol**: `input()` returned `Content-Length: 68` and the
    // request those bytes belonged to was never answered — the session
    // corrupted rather than merely hung. under `--listen` it was the stream of
    // whatever spawned the adapter, taken from it just as silently
    //
    // what it gets instead is `/dev/null`, which is what
    // `python program.py < /dev/null` gives, and `EOFError` is what a program
    // that asks for a line gets — an outcome with a name, at the line that
    // asked for it
    let fixture = Fixture::new("reader", STDIN_PROBE);
    let mut client = Client::start(transport);

    client.request("initialize", &serde_json::json!({}));
    client.request(
        "launch",
        &serde_json::json!({ "program": fixture.path(), "python": interpreter() }),
    );
    client.event("initialized");
    client.request("configurationDone", &serde_json::json!({}));

    let exited = client.event("exited");
    assert_eq!(exited["body"]["exitCode"], 0, "the probe runs to the end");
    client.event("terminated");

    let said = client.output();
    assert!(
        said.contains("read ''"),
        "the debuggee read something from its stdin, and everything there is \
         bpd's: {said:?}"
    );
    assert!(
        !said.contains("Content-Length"),
        "the debuggee read a DAP message the client sent, which is the protocol \
         stream with a second reader on it: {said:?}"
    );
    assert!(
        !said.contains(NOT_THE_DEBUGGEES),
        "the debuggee read the stdin of whatever spawned the adapter: {said:?}"
    );
    assert!(
        said.contains("EOFError"),
        "asking a stream that is over for a line raises `EOFError`, which is \
         what a program can catch. the probe said: {said:?}"
    );
    // and the guard: an empty stdin is still a stdin. `sys.stdin` being `None`
    // — which is what closing the descriptor gives — would make `input()` raise
    // `RuntimeError` instead, and every assertion above would still pass
    //
    // **`isatty` is not the guard on windows.** `Stdio::null()` there is the
    // `NUL` device, which is a character device, and windows reports every
    // character device as a terminal — so a debuggee with exactly the right
    // stdin says `isatty True`. the `EOFError` above is what carries the
    // guarantee on both: a `None` stdin cannot raise it
    let terminal = if cfg!(windows) {
        "isatty True"
    } else {
        "isatty False"
    };
    assert!(
        said.contains(terminal),
        "the debuggee has a real stdin object, and this platform reports `NUL` \
         or `/dev/null` as `{terminal}`: {said:?}"
    );

    client.request("disconnect", &serde_json::json!({}));
    client.finish();
}

fn a_program_reads_the_adapters_stdin_when_the_client_says_it_is_the_programs(
    transport: Transport,
) {
    // `by run --launcher` starts `bpd dap --listen` with the stdin of the run,
    // which in an IDE is the run's console — measured before this: `input()`
    // raised `EOFError` under bpd where it read the console under debugpy. the
    // client is what knows that stream is the program's, so it says so
    let fixture = Fixture::new("reader", STDIN_PROBE);
    let mut client = Client::start(transport);

    client.request("initialize", &serde_json::json!({}));
    let launched = client.request(
        "launch",
        &serde_json::json!({
            "program": fixture.path(),
            "python": interpreter(),
            "inheritStdin": true,
        }),
    );

    if transport == Transport::Stdio {
        // over stdio this process's stdin is the protocol, and the program would
        // read the client's next message
        assert_eq!(launched["success"], false, "{launched}");
        assert!(
            launched["message"]
                .as_str()
                .is_some_and(|said| said.contains("--listen")),
            "the refusal says what would make it possible: {launched}"
        );
        client.event("terminated");
        client.request("disconnect", &serde_json::json!({}));
        client.finish();
        return;
    }

    client.event("initialized");
    client.request("configurationDone", &serde_json::json!({}));
    let exited = client.event("exited");
    assert_eq!(exited["body"]["exitCode"], 0, "the probe runs to the end");
    client.event("terminated");

    let said = client.output();
    assert!(
        said.contains(NOT_THE_DEBUGGEES),
        "the program read the stdin the adapter was started with: {said:?}"
    );
    assert!(
        !said.contains("Content-Length"),
        "and nothing of the protocol: {said:?}"
    );
    client.request("disconnect", &serde_json::json!({}));
    client.finish();
}

/// containers of every builtin shape, nested, one too long for a line
const CONTAINERS: &str = r#"def show():
    floats = [1.0, 3.5]
    named = {"k": floats}
    single = (1,)
    nothing = set()
    long = list(range(500))
    return floats, named, single, nothing, long  # held here


show()
"#;

fn a_container_shows_what_it_holds_and_never_a_notice_in_its_place(transport: Transport) {
    // measured in the IDE before this: every list and dict in the variables
    // view read `list[6] — the depth of 0 that was applied ran out here. ask
    // again with a larger 'depth'`, which is bpd's notice where the program's
    // value goes, and opening one was the only way to see anything in it
    let fixture = Fixture::new("containers", CONTAINERS);
    let mut client = Client::start(transport);

    client.request("initialize", &serde_json::json!({}));
    client.request(
        "launch",
        &serde_json::json!({ "program": fixture.path(), "python": interpreter() }),
    );
    client.event("initialized");
    client.request(
        "setBreakpoints",
        &serde_json::json!({
            "source": { "path": fixture.path() },
            "breakpoints": [ { "line": line_of(CONTAINERS, "# held here") } ],
        }),
    );
    client.request("configurationDone", &serde_json::json!({}));

    let stopped = client.event("stopped");
    let thread = stopped["body"]["threadId"].clone();
    let stack = client.request("stackTrace", &serde_json::json!({ "threadId": thread }));
    let frame = stack["body"]["stackFrames"][0]["id"].clone();
    let scopes = client.request("scopes", &serde_json::json!({ "frameId": frame }));
    let local = scopes["body"]["scopes"][0]["variablesReference"].clone();
    let read = client.request(
        "variables",
        &serde_json::json!({ "variablesReference": local }),
    );

    assert_eq!(variable(&read, "floats")["value"], "[1.0, 3.5]", "{read}");
    assert_eq!(
        variable(&read, "named")["value"],
        "{'k': [1.0, 3.5]}",
        "{read}"
    );
    assert_eq!(variable(&read, "single")["value"], "(1,)", "{read}");
    assert_eq!(variable(&read, "nothing")["value"], "set()", "{read}");
    let long = variable(&read, "long")["value"]
        .as_str()
        .expect("a value is a string")
        .to_string();
    assert!(
        long.starts_with("[0, 1, 2, ") && long.ends_with(" more]"),
        "what does not fit on the line is counted rather than dropped: {long}"
    );
    assert!(
        !read.to_string().contains("ran out here"),
        "no notice stands where a value goes: {read}"
    );

    // and opening one shows its items, which are what it holds
    let opened = client.request(
        "variables",
        &serde_json::json!({ "variablesReference": variable(&read, "named")["variablesReference"] }),
    );
    assert_eq!(variable(&opened, "k")["value"], "[1.0, 3.5]", "{opened}");

    client.request("continue", &serde_json::json!({ "threadId": thread }));
    client.event("exited");
    client.event("terminated");
    client.request("disconnect", &serde_json::json!({}));
    client.finish();
}

/// a frame with a closure, an object whose class holds a value, and names not
/// bound yet — the program `PyCharm`'s own debugger was measured against
const LAYOUT: &str = r#"class Shape:
    name = "shape"

    def area(self):
        return 0.0


class Square(Shape):
    name = "square"

    def __init__(self, side):
        self.side = side


def total_area(shapes):
    def area_of(s):
        return s.area() + len(shapes)

    first = shapes[0]
    total = 0.0  # held here
    for s in shapes:
        total += area_of(s)
    return total, first


total_area([Square(2.0), Square(3.0)])
"#;

/// a frame whose names a client could evaluate, and module keys it could not
const NAMED: &str = r#"TOTAL = 3
shadow = "the module's"
globals()["not-a-name"] = 1
globals()["class"] = 2


def work(items):
    shadow = "the frame's"

    def inner():
        return items

    count = len(items)  # held here
    return count, shadow, inner


work([1, 2])
"#;

fn a_name_a_client_can_evaluate_is_given_and_one_it_would_misread_is_not(transport: Transport) {
    // an `evaluateName` is what "add to watches" and "copy as expression" put
    // in front of the person, and the value it evaluates to has to be the one
    // the view showed. so a frame's own names have one — evaluated against the
    // frame's `f_locals`, where they live — and a module name the frame shadows
    // has none, because evaluating it would read the frame's. a key of the
    // module's namespace that is not a name has none either
    let fixture = Fixture::new("named", NAMED);
    let mut client = Client::start(transport);
    client.request("initialize", &serde_json::json!({}));
    client.request(
        "launch",
        &serde_json::json!({ "program": fixture.path(), "python": interpreter() }),
    );
    client.event("initialized");
    client.request(
        "setBreakpoints",
        &serde_json::json!({
            "source": { "path": fixture.path() },
            "breakpoints": [ { "line": line_of(NAMED, "# held here") } ],
        }),
    );
    client.request("configurationDone", &serde_json::json!({}));

    let stopped = client.event("stopped");
    let thread = stopped["body"]["threadId"].clone();
    let stack = client.request("stackTrace", &serde_json::json!({ "threadId": thread }));
    let frame = stack["body"]["stackFrames"][0]["id"].clone();
    let scopes = client.request("scopes", &serde_json::json!({ "frameId": frame }));
    let locals = client.request(
        "variables",
        &serde_json::json!({ "variablesReference": scopes["body"]["scopes"][0]["variablesReference"] }),
    );
    let module = client.request(
        "variables",
        &serde_json::json!({ "variablesReference": scopes["body"]["scopes"][1]["variablesReference"] }),
    );

    // every name given one evaluates, in the frame, to the value shown
    let mut given = Vec::new();
    for read in [&locals, &module] {
        for shown in read["body"]["variables"]
            .as_array()
            .expect("variables are a list")
        {
            let Some(expression) = shown["evaluateName"].as_str() else {
                continue;
            };
            let evaluated = client.request(
                "evaluate",
                &serde_json::json!({ "expression": expression, "frameId": frame, "context": "watch" }),
            );
            // the text for a plain value, and the type for one that opens: a
            // container's line is rendered against the read's byte budget,
            // which an evaluation spends differently
            let (said, showed) = if shown["variablesReference"] == 0 {
                (&evaluated["body"]["result"], &shown["value"])
            } else {
                (&evaluated["body"]["type"], &shown["type"])
            };
            assert_eq!(
                said, showed,
                "`{expression}` evaluates to something other than the value shown: \
                 {evaluated} against {shown}"
            );
            given.push(expression.to_string());
        }
    }
    for name in ["items", "shadow", "inner", "TOTAL"] {
        assert!(
            given.contains(&name.to_string()),
            "`{name}` has an evaluateName: {given:?}"
        );
    }
    assert_eq!(
        variable(&locals, "shadow")["evaluateName"],
        "shadow",
        "the frame's own `shadow` is the one the name reads: {locals}"
    );
    for name in ["shadow", "not-a-name", "class"] {
        assert!(
            variable(&module, name)["evaluateName"].is_null(),
            "the module's `{name}` cannot be evaluated by that name in this frame: {module}"
        );
    }

    // and a value inside one has none: bpd read it out of the object's storage,
    // and `items[0]` would ask the object for it
    let items = client.request(
        "variables",
        &serde_json::json!({ "variablesReference": variable(&locals, "items")["variablesReference"] }),
    );
    for inside in items["body"]["variables"]
        .as_array()
        .expect("variables are a list")
    {
        assert!(inside["evaluateName"].is_null(), "{items}");
    }

    client.request("continue", &serde_json::json!({ "threadId": thread }));
    client.event("exited");
    client.event("terminated");
    client.request("disconnect", &serde_json::json!({}));
    client.finish();
}

fn a_frames_names_are_one_list_and_an_object_shows_what_its_class_gives_it(transport: Transport) {
    // measured on PyCharm 263.7607's own python debugger with the same frame:
    // one flat list of the frame's names — `shapes`, a cell, among them — no
    // `total` or `s` before they are bound, and an object's children holding
    // `name` from its class beside `side` from itself. bpd showed three scope
    // groups, two unbound names as variables, and no `name`
    let fixture = Fixture::new("layout", LAYOUT);
    let mut client = Client::start(transport);

    client.request("initialize", &serde_json::json!({}));
    client.request(
        "launch",
        &serde_json::json!({ "program": fixture.path(), "python": interpreter() }),
    );
    client.event("initialized");
    client.request(
        "setBreakpoints",
        &serde_json::json!({
            "source": { "path": fixture.path() },
            "breakpoints": [ { "line": line_of(LAYOUT, "# held here") } ],
        }),
    );
    client.request("configurationDone", &serde_json::json!({}));

    let stopped = client.event("stopped");
    let thread = stopped["body"]["threadId"].clone();
    let stack = client.request("stackTrace", &serde_json::json!({ "threadId": thread }));
    let frame = stack["body"]["stackFrames"][0]["id"].clone();
    let scopes = client.request("scopes", &serde_json::json!({ "frameId": frame }));
    let locals = scopes["body"]["scopes"][0]["variablesReference"].clone();
    let read = client.request(
        "variables",
        &serde_json::json!({ "variablesReference": locals }),
    );
    let names: Vec<&str> = read["body"]["variables"]
        .as_array()
        .expect("variables are a list")
        .iter()
        .filter_map(|variable| variable["name"].as_str())
        .collect();
    for name in ["shapes", "area_of", "first"] {
        assert!(
            names.contains(&name),
            "`{name}` is one of the frame's names: {read}"
        );
    }
    assert!(
        !names.contains(&"total") && !names.contains(&"s"),
        "a name that holds nothing yet is not a variable: {read}"
    );
    let unbound = variable(&read, "(not bound yet)")["value"]
        .as_str()
        .expect("a value is a string")
        .to_string();
    assert!(
        unbound.contains("total") && unbound.contains('s'),
        "and it is still said, on one line: {unbound}"
    );

    let first = client.request(
        "variables",
        &serde_json::json!({ "variablesReference": variable(&read, "first")["variablesReference"] }),
    );
    assert_eq!(variable(&first, "side")["value"], "2.0", "{first}");
    assert_eq!(
        variable(&first, "name")["value"],
        "\"square\" (6 characters)",
        "the nearest class's value, which is what `first.name` reads: {first}"
    );

    // a write to the cell goes to the cell: the closure reads it
    let written = client.request(
        "setVariable",
        &serde_json::json!({ "variablesReference": locals, "name": "shapes", "value": "shapes[:1]" }),
    );
    assert_eq!(written["success"], true, "{written}");

    client.request("continue", &serde_json::json!({ "threadId": thread }));
    client.event("exited");
    client.event("terminated");
    client.request("disconnect", &serde_json::json!({}));
    client.finish();
}

/// a global written in a function, and a name the client cannot watch
const WATCHED: &str = r#"counter = 0
names = ["a", "b"]


def bump():
    global counter
    counter = counter + 1  # writes counter
    return counter


start = 1  # held here
bump()
print("counter", counter, flush=True)
"#;

#[expect(
    clippy::too_many_lines,
    reason = "it is one session end to end, and that is the acceptance. \
              splitting it into helpers hides the order the messages go in"
)]
fn a_data_breakpoint_holds_the_thread_that_wrote_and_says_what_it_wrote(transport: Transport) {
    let fixture = Fixture::new("watched", WATCHED);
    let mut client = Client::start(transport);

    let initialized = client.request("initialize", &serde_json::json!({}));
    assert_eq!(
        initialized["body"]["supportsDataBreakpoints"], true,
        "{initialized}"
    );
    client.request(
        "launch",
        &serde_json::json!({ "program": fixture.path(), "python": interpreter() }),
    );
    client.event("initialized");
    client.request(
        "setBreakpoints",
        &serde_json::json!({
            "source": { "path": fixture.path() },
            "breakpoints": [ { "line": line_of(WATCHED, "# held here") } ],
        }),
    );
    client.request("configurationDone", &serde_json::json!({}));

    let stopped = client.event("stopped");
    let thread = stopped["body"]["threadId"].clone();
    let stack = client.request("stackTrace", &serde_json::json!({ "threadId": thread }));
    let frame = stack["body"]["stackFrames"][0]["id"].clone();
    let scopes = client.request("scopes", &serde_json::json!({ "frameId": frame }));
    let names: Vec<&str> = scopes["body"]["scopes"]
        .as_array()
        .expect("scopes are a list")
        .iter()
        .filter_map(|scope| scope["name"].as_str())
        .collect();
    let global = scopes["body"]["scopes"][names
        .iter()
        .position(|name| *name == "global")
        .unwrap_or_else(|| panic!("a module frame has its globals: {scopes}"))]
    ["variablesReference"]
        .clone();

    // a child of the global scope the client was handed, the way an editor's
    // variables view offers "break on value change"
    let info = client.request(
        "dataBreakpointInfo",
        &serde_json::json!({ "variablesReference": global, "name": "counter" }),
    );
    assert_eq!(info["success"], true, "{info}");
    assert_eq!(info["body"]["accessTypes"], serde_json::json!(["write"]));
    assert_eq!(info["body"]["canPersist"], false);
    let data_id = info["body"]["dataId"].clone();
    assert!(data_id.is_string(), "{info}");
    assert_eq!(info["body"]["bpdName"], "counter", "{info}");
    assert_eq!(
        info["body"]["description"], "`counter` in the globals of module `__main__`",
        "{info}"
    );

    // and what cannot be watched is a `dataId` of null with the reason, the
    // spec's own shape for it
    let refused = client.request(
        "dataBreakpointInfo",
        &serde_json::json!({ "name": "names[0]", "frameId": frame }),
    );
    assert_eq!(refused["success"], true, "{refused}");
    assert!(refused["body"]["dataId"].is_null(), "{refused}");
    assert!(
        refused["body"]["description"]
            .as_str()
            .is_some_and(|said| said.contains("`list`")),
        "{refused}"
    );

    client.request(
        "setBreakpoints",
        &serde_json::json!({ "source": { "path": fixture.path() }, "breakpoints": [] }),
    );
    let set = client.request(
        "setDataBreakpoints",
        &serde_json::json!({ "breakpoints": [ { "dataId": data_id } ] }),
    );
    let watching = &set["body"]["breakpoints"][0];
    assert_eq!(watching["verified"], true, "{set}");
    let read = client.request(
        "setDataBreakpoints",
        &serde_json::json!({ "breakpoints": [
            { "dataId": data_id },
            { "dataId": data_id, "accessType": "read" },
        ] }),
    );
    assert_eq!(
        read["body"]["breakpoints"][0]["id"], watching["id"],
        "the breakpoint sent again unchanged is the same breakpoint: {read}"
    );
    assert_eq!(read["body"]["breakpoints"][1]["verified"], false, "{read}");
    assert!(
        read["body"]["breakpoints"][1]["message"]
            .as_str()
            .is_some_and(|said| said.contains("only a write can be watched")),
        "{read}"
    );

    client.request("continue", &serde_json::json!({ "threadId": thread }));
    let written = client.event("stopped");
    assert_eq!(written["body"]["reason"], "data breakpoint", "{written}");
    assert_eq!(
        written["body"]["hitBreakpointIds"],
        serde_json::json!([watching["id"]]),
        "{written}"
    );
    let said = written["body"]["description"]
        .as_str()
        .expect("a stop is described");
    assert!(
        said.contains("`counter` in the globals of module `__main__` changed by `bump`")
            && said.contains("0 before, 1 after"),
        "{said}"
    );
    // and the same write as data, for a client that draws it rather than quoting
    // the sentence. `dataId` is the one the breakpoint was set with
    assert_eq!(
        written["body"]["bpdWrites"],
        serde_json::json!([{
            "dataId": data_id,
            "change": "modified",
            "before": { "value": "0", "type": "int" },
            "after": { "value": "1", "type": "int" },
            "source": {
                "name": fixture.path().file_name().and_then(|name| name.to_str()),
                "path": fixture.path(),
            },
            "line": line_of(WATCHED, "# writes counter"),
            "function": "bump",
        }]),
        "{written}"
    );
    let thread = written["body"]["threadId"].clone();
    let stack = client.request("stackTrace", &serde_json::json!({ "threadId": thread }));
    assert_eq!(
        stack["body"]["stackFrames"][0]["name"], "bump",
        "held in the frame that wrote: {stack}"
    );

    client.request("continue", &serde_json::json!({ "threadId": thread }));
    client.event("exited");
    client.event("terminated");
    assert!(
        client.output().contains("counter 1"),
        "the program read what it wrote: {}",
        client.output()
    );
    client.request("disconnect", &serde_json::json!({}));
    client.finish();
}

/// a key added, and then removed
const COMES_AND_GOES: &str = r#"box = {}
start = 1  # held here
box["key"] = "a"  # adds it
del box["key"]  # removes it
"#;

fn a_write_that_adds_or_removes_a_key_has_no_value_on_that_side(transport: Transport) {
    let fixture = Fixture::new("comes_and_goes", COMES_AND_GOES);
    let mut client = Client::start(transport);

    client.request("initialize", &serde_json::json!({}));
    client.request(
        "launch",
        &serde_json::json!({ "program": fixture.path(), "python": interpreter() }),
    );
    client.event("initialized");
    client.request(
        "setBreakpoints",
        &serde_json::json!({
            "source": { "path": fixture.path() },
            "breakpoints": [ { "line": line_of(COMES_AND_GOES, "# held here") } ],
        }),
    );
    client.request("configurationDone", &serde_json::json!({}));

    let stopped = client.event("stopped");
    assert!(
        stopped["body"]["bpdWrites"].is_null(),
        "no write made a line breakpoint's stop: {stopped}"
    );
    let thread = stopped["body"]["threadId"].clone();
    let stack = client.request("stackTrace", &serde_json::json!({ "threadId": thread }));
    let frame = stack["body"]["stackFrames"][0]["id"].clone();
    let info = client.request(
        "dataBreakpointInfo",
        &serde_json::json!({ "name": "box['key']", "frameId": frame }),
    );
    assert_eq!(info["success"], true, "{info}");
    assert_eq!(
        info["body"]["bpdName"], "box['key']",
        "an expression is named as the client wrote it: {info}"
    );
    client.request(
        "setBreakpoints",
        &serde_json::json!({ "source": { "path": fixture.path() }, "breakpoints": [] }),
    );
    let set = client.request(
        "setDataBreakpoints",
        &serde_json::json!({ "breakpoints": [ { "dataId": info["body"]["dataId"] } ] }),
    );
    assert_eq!(set["body"]["breakpoints"][0]["verified"], true, "{set}");

    for (change, marker, absent, held) in [
        ("added", "# adds it", "before", "after"),
        ("deleted", "# removes it", "after", "before"),
    ] {
        client.request("continue", &serde_json::json!({ "threadId": thread }));
        let written = client.event("stopped");
        let write = &written["body"]["bpdWrites"][0];
        assert_eq!(write["change"], change, "{written}");
        assert_eq!(write["line"], line_of(COMES_AND_GOES, marker), "{written}");
        assert!(
            write
                .as_object()
                .is_some_and(|write| write.contains_key(absent))
                && write[absent].is_null(),
            "said, and said to be nothing: {written}"
        );
        assert_eq!(write[held]["type"], "str", "{written}");
    }

    client.request("continue", &serde_json::json!({ "threadId": thread }));
    client.event("exited");
    client.event("terminated");
    client.request("disconnect", &serde_json::json!({}));
    client.finish();
}

/// an attribute declared, then used in two ways
const USED: &str = r#"class Config:
    timeout = 30  # declares


def shorten(config):
    config.timeout = 5  # writes it


config = Config()
shorten(config)
print("timeout", config.timeout, flush=True)  # reads it
"#;

fn a_breakpoint_with_an_attribute_mode_stops_where_the_attribute_is_used(transport: Transport) {
    let fixture = Fixture::new("used", USED);
    let mut client = Client::start(transport);
    let initialized = client.request("initialize", &serde_json::json!({}));
    let modes: Vec<&str> = initialized["body"]["breakpointModes"]
        .as_array()
        .expect("the modes are advertised")
        .iter()
        .filter_map(|mode| mode["mode"].as_str())
        .collect();
    assert_eq!(
        modes,
        ["line", "attributeAccess", "attributeRead", "attributeWrite"]
    );
    client.request(
        "launch",
        &serde_json::json!({
            "program": fixture.path(), "python": interpreter(), "stopOnEntry": true,
        }),
    );
    client.event("initialized");
    client.request("configurationDone", &serde_json::json!({}));
    let thread = client.event("stopped")["body"]["threadId"].clone();

    let mut set = |line: u32, mode: &str| {
        client.request(
            "setBreakpoints",
            &serde_json::json!({
                "source": { "path": fixture.path() },
                "breakpoints": [ { "line": line, "mode": mode } ],
            }),
        )
    };
    let declares = line_of(USED, "# declares");
    let unknown = set(declares, "hardware");
    assert_eq!(unknown["success"], false, "{unknown}");
    assert!(
        unknown["message"]
            .as_str()
            .is_some_and(|said| said.contains("`attributeRead`")),
        "{unknown}"
    );
    let nothing = set(line_of(USED, "# reads it"), "attributeRead");
    let refused = &nothing["body"]["breakpoints"][0];
    assert_eq!(refused["verified"], false, "{nothing}");
    assert!(
        refused["message"]
            .as_str()
            .is_some_and(|said| said.contains("declares no attribute")),
        "{nothing}"
    );
    let answer = set(declares, "attributeAccess");
    let watching = answer["body"]["breakpoints"][0].clone();
    assert_eq!(watching["verified"], true, "{answer}");
    assert_eq!(watching["line"], declares, "{answer}");
    assert!(
        watching["message"]
            .as_str()
            .is_some_and(|said| said.contains("`Config.timeout`")),
        "{answer}"
    );

    for (marker, frame, says) in [
        ("# writes it", "shorten", ["30", "being assigned is 5"]),
        ("# reads it", "<module>", ["read", ": 5"]),
    ] {
        client.request("continue", &serde_json::json!({ "threadId": thread }));
        let stopped = client.event("stopped");
        assert_eq!(stopped["body"]["reason"], "breakpoint", "{stopped}");
        assert_eq!(
            stopped["body"]["hitBreakpointIds"],
            serde_json::json!([watching["id"]]),
            "{stopped}"
        );
        let said = stopped["body"]["description"]
            .as_str()
            .expect("a stop is described");
        assert!(says.iter().all(|part| said.contains(part)), "{said}");
        let stack = client.request("stackTrace", &serde_json::json!({ "threadId": thread }));
        let top = &stack["body"]["stackFrames"][0];
        assert_eq!(top["name"], frame, "{stack}");
        assert_eq!(top["line"], line_of(USED, marker), "{stack}");
    }

    client.request("continue", &serde_json::json!({ "threadId": thread }));
    client.event("exited");
    client.event("terminated");
    assert!(client.output().contains("timeout 5"), "{}", client.output());
    client.request("disconnect", &serde_json::json!({}));
    client.finish();
}

#[test]
fn an_attribute_breakpoint_said_by_location_is_one_where_no_mode_can_be_sent() {
    // the intellij order: the platform sends `setBreakpoints` with a line, a
    // column and no `mode`, and what the breakpoint is on is said beside it. a
    // breakpoint on the line itself is on the same line and stays one
    let fixture = Fixture::new("located", USED);
    let file = fixture.path().display().to_string();
    let declares = line_of(USED, "# declares");
    let mut client = Client::start(Transport::Loopback);
    client.request("initialize", &serde_json::json!({ "adapterID": "bpd" }));
    client.event("initialized");
    client.request(
        "setBreakpoints",
        &serde_json::json!({
            "source": { "path": file },
            "breakpoints": [ { "line": declares }, { "line": declares, "column": 5 } ],
        }),
    );
    client.request("configurationDone", &serde_json::json!({}));
    let on = |access: &str| {
        serde_json::json!([
            { "path": file, "line": declares, "column": 5, "access": access },
        ])
    };
    client.request(
        "launch",
        &serde_json::json!({
            "program": fixture.path(),
            "python": interpreter(),
            "attributeBreakpoints": on("read_write"),
        }),
    );

    let line = client.event("stopped");
    let thread = line["body"]["threadId"].clone();
    let stack = client.request("stackTrace", &serde_json::json!({ "threadId": thread }));
    assert_eq!(stack["body"]["stackFrames"][0]["line"], declares, "{stack}");
    let on_the_line = line["body"]["hitBreakpointIds"].clone();

    let goes_on_to = |client: &mut Client, marker: &str| {
        client.request("continue", &serde_json::json!({ "threadId": thread }));
        let stopped = client.event("stopped");
        let stack = client.request("stackTrace", &serde_json::json!({ "threadId": thread }));
        assert_eq!(
            stack["body"]["stackFrames"][0]["line"],
            line_of(USED, marker),
            "{stack}"
        );
        stopped["body"]["hitBreakpointIds"].clone()
    };
    let used = goes_on_to(&mut client, "# writes it");
    assert_ne!(used, on_the_line, "each stop is its own breakpoint's");

    // replacing the set changes what the breakpoint is on, says so, and keeps
    // its id. one that names a place with no breakpoint waits for it
    let mut asked = on("write");
    asked
        .as_array_mut()
        .expect("it is a list")
        .push(serde_json::json!({ "path": file, "line": declares, "column": 9, "access": "read" }));
    let set = client.request(
        "bpd/setAttributeBreakpoints",
        &serde_json::json!({ "breakpoints": asked }),
    );
    assert_eq!(
        set["body"]["breakpoints"][0]["breakpoint"], used[0],
        "{set}"
    );
    assert_eq!(set["body"]["breakpoints"][1]["waiting"], true, "{set}");
    let changed = client.event("breakpoint");
    assert!(
        changed["body"]["breakpoint"]["message"]
            .as_str()
            .is_some_and(|said| said.contains("before a write")),
        "{changed}"
    );
    assert_eq!(changed["body"]["breakpoint"]["id"], used[0], "{changed}");

    let refused = client.request(
        "bpd/setAttributeBreakpoints",
        &serde_json::json!({ "breakpoints": [ { "path": file, "line": declares } ] }),
    );
    assert_eq!(refused["success"], false, "{refused}");

    // the read left is not one it stops on now
    client.request("continue", &serde_json::json!({ "threadId": thread }));
    client.event("terminated");
    assert!(client.output().contains("timeout 5"), "{}", client.output());
    client.request("disconnect", &serde_json::json!({}));
    client.finish();
}

/// a dict of two objects, the first of which is written after the stop
const ENTRIES: &str = r#"class Box:
    def __init__(self):
        self.x = 0


boxes = {"first": Box(), "second": Box()}
start = 1  # held here
boxes["second"].x = 2  # writes the second
boxes["first"].x = 1  # writes the first
"#;

fn a_data_breakpoint_through_a_dicts_entry_watches_the_entry_the_view_showed(transport: Transport) {
    // measured before this: a view's path into a dict named its entries by
    // position, so the reference the client opened on `first` reached
    // `second` once `first` moved to the end — the breakpoint was set on an
    // object the client never asked about, and held at the write it did not
    // want
    let fixture = Fixture::new("entries", ENTRIES);
    let mut client = Client::start(transport);

    client.request("initialize", &serde_json::json!({}));
    client.request(
        "launch",
        &serde_json::json!({ "program": fixture.path(), "python": interpreter() }),
    );
    client.event("initialized");
    client.request(
        "setBreakpoints",
        &serde_json::json!({
            "source": { "path": fixture.path() },
            "breakpoints": [ { "line": line_of(ENTRIES, "# held here") } ],
        }),
    );
    client.request("configurationDone", &serde_json::json!({}));

    let stopped = client.event("stopped");
    let thread = stopped["body"]["threadId"].clone();
    let stack = client.request("stackTrace", &serde_json::json!({ "threadId": thread }));
    let frame = stack["body"]["stackFrames"][0]["id"].clone();
    let scopes = client.request("scopes", &serde_json::json!({ "frameId": frame }));
    let local = scopes["body"]["scopes"][0]["variablesReference"].clone();
    let read = client.request(
        "variables",
        &serde_json::json!({ "variablesReference": local }),
    );
    let boxes = client.request(
        "variables",
        &serde_json::json!({ "variablesReference": variable(&read, "boxes")["variablesReference"] }),
    );
    let first = variable(&boxes, "first")["variablesReference"].clone();

    // the entry the client opened moves to the end, and the dict's first
    // entry is now `second`
    let moved = client.request(
        "evaluate",
        &serde_json::json!({
            "expression": "boxes.__setitem__('first', boxes.pop('first'))",
            "frameId": frame,
            "context": "repl",
        }),
    );
    assert_eq!(moved["success"], true, "{moved}");

    let info = client.request(
        "dataBreakpointInfo",
        &serde_json::json!({ "variablesReference": first, "name": "x" }),
    );
    assert_eq!(info["success"], true, "{info}");
    assert_eq!(
        info["body"]["bpdName"], r#"boxes["first"].x"#,
        "named the way python writes it: {info}"
    );
    let address = client.request(
        "evaluate",
        &serde_json::json!({ "expression": "hex(id(boxes['first']))", "frameId": frame }),
    );
    // a `str` is shown quoted, with its length after it
    let address = address["body"]["result"]
        .as_str()
        .and_then(|shown| shown.split('"').nth(1))
        .unwrap_or_else(|| panic!("a `str` is shown in quotes: {address}"))
        .to_string();
    let described = info["body"]["description"]
        .as_str()
        .expect("a place is described");
    assert!(
        described.contains(&address),
        "the place is `x` of the object the client opened, at {address}: {info}"
    );

    client.request(
        "setBreakpoints",
        &serde_json::json!({ "source": { "path": fixture.path() }, "breakpoints": [] }),
    );
    let set = client.request(
        "setDataBreakpoints",
        &serde_json::json!({ "breakpoints": [ { "dataId": info["body"]["dataId"] } ] }),
    );
    assert_eq!(set["body"]["breakpoints"][0]["verified"], true, "{set}");

    client.request("continue", &serde_json::json!({ "threadId": thread }));
    let written = client.event("stopped");
    assert_eq!(written["body"]["reason"], "data breakpoint", "{written}");
    let said = written["body"]["description"]
        .as_str()
        .expect("a stop is described");
    assert!(
        said.contains("0 before, 1 after"),
        "held for the write to the entry the client opened, which stores 1: {said}"
    );

    client.request("continue", &serde_json::json!({ "threadId": thread }));
    client.event("exited");
    client.event("terminated");
    client.request("disconnect", &serde_json::json!({}));
    client.finish();
}

/// a function whose body ends in a comment, and a module statement after it
const TRAILING_COMMENT: &str = r#"def f():
    x = 1
    # the end of f
print("ran", flush=True)
f()
"#;

fn a_comment_indented_under_a_def_is_refused_rather_than_moved_out_of_it(transport: Transport) {
    // measured before this: `verified: true, line: 4`, "line 3 is not
    // executable, so this moved to line 4", and a stop in `<module>` at import —
    // outside `f`, before it had run
    let fixture = Fixture::new("trailing_comment", TRAILING_COMMENT);
    let mut client = Client::start(transport);

    client.request("initialize", &serde_json::json!({}));
    client.request(
        "launch",
        &serde_json::json!({ "program": fixture.path(), "python": interpreter() }),
    );
    client.event("initialized");
    let set = client.request(
        "setBreakpoints",
        &serde_json::json!({
            "source": { "path": fixture.path() },
            "breakpoints": [ { "line": line_of(TRAILING_COMMENT, "# the end of f") } ],
        }),
    );
    let breakpoint = &set["body"]["breakpoints"][0];
    assert_eq!(breakpoint["verified"], false, "{set}");
    assert_eq!(breakpoint["reason"], "failed", "{set}");
    let message = breakpoint["message"]
        .as_str()
        .expect("an unbound breakpoint says why");
    assert!(
        message.contains("is outside `f`"),
        "it names the definition the move would have left: {message}"
    );

    client.request("configurationDone", &serde_json::json!({}));
    client.event("exited");
    client.event("terminated");
    client.request("disconnect", &serde_json::json!({}));
    client.finish();
}

/// a program that says what its streams are and then reads a line of input
///
/// both halves matter and they are the two things a debuggee under this adapter
/// has never had. `isatty()` is what `rich`, `click` and `pytest` check, and
/// `input()` on the debug console raises `EOFError` at the line that asked —
/// which is honest and is not a program that reads its input
const A_TERMINAL_PROBE: &str = r#"import sys

print("streams", sys.stdin.isatty(), sys.stdout.isatty(), flush=True)
answer = input("who? ")
print("answered", answer, flush=True)
sys.exit(0)
"#;

/// the two transports, for the scenario below
///
/// `#[cfg(unix)]` rather than skipped, exactly as the terminal comparison in
/// `launch_parity.rs` is: windows has no pseudo-terminal of this shape, so
/// there is nothing there for this test to be about
#[cfg(unix)]
mod a_program_the_client_starts_in_a_terminal_really_has_one {
    #[test]
    fn over_stdio() {
        super::a_program_the_client_starts_in_a_terminal_really_has_one(super::Transport::Stdio);
    }

    #[test]
    fn over_loopback_tcp() {
        super::a_program_the_client_starts_in_a_terminal_really_has_one(super::Transport::Loopback);
    }
}

#[cfg(unix)]
fn a_program_the_client_starts_in_a_terminal_really_has_one(transport: Transport) {
    // the whole of `runInTerminal` in one session. bpd prepares a launch and
    // hands the command line to the client instead of spawning it; the client
    // starts it on a terminal **it** owns; the agent connects back from there
    // exactly as it does from a process bpd started
    //
    // what that buys is the two things a debug console cannot give a program,
    // and both are asserted from the program's own output rather than from
    // anything the adapter claims: `isatty()` is true on a real terminal, and
    // `input()` returns the line somebody typed
    let fixture = Fixture::new("terminal", A_TERMINAL_PROBE);
    let terminal = bpd_test::terminal::Terminal::open();
    let mut client = Client::start(transport);

    client.request(
        "initialize",
        // the client capability that makes any of this possible. without it the
        // launch below is refused by name, which is its own test
        &serde_json::json!({ "adapterID": "bpd", "supportsRunInTerminalRequest": true }),
    );
    let launched = client.launch_in_terminal(
        &serde_json::json!({
            "program": fixture.path(),
            "python": interpreter(),
            "console": "integratedTerminal",
        }),
        &terminal,
    );
    assert_eq!(
        launched["success"], true,
        "the client started the program and the launch was refused: {launched}"
    );
    client.event("initialized");
    client.request("configurationDone", &serde_json::json!({}));

    // the program is running on the terminal and its output is **there** rather
    // than in the protocol. `True True` is the claim only a real terminal makes
    let started = terminal.wait_for("streams", PATIENCE);
    assert!(
        started.contains("streams True True"),
        "the program was started in a terminal and does not think it is on one. \
         it wrote:\n{started}"
    );

    // and it reads what is typed at it, which is the thing `/dev/null` cannot
    // do. `input()` on the debug console raises `EOFError` at this line
    terminal.type_line("morgan");
    let answered = terminal.wait_for("answered", PATIENCE);
    assert!(
        answered.contains("answered morgan"),
        "the program did not read the line typed at its terminal. it wrote:\n{answered}"
    );

    // the program ends, and what the client is told about that is exactly what
    // is true: `terminated`, and **no** `exited`, because bpd is not that
    // process's parent and never learns what it exited with
    client.event("terminated");
    assert!(
        !client
            .seen
            .iter()
            .any(|message| message["type"] == "event" && message["event"] == "exited"),
        "`exited` carries an `exitCode` and bpd has none to carry: {:#?}",
        client.seen
    );
    let said = client.output();
    assert!(
        said.contains("did not start that process"),
        "the client is told why there is no exit code, and got {said:?}"
    );

    // and none of the program's own output came back as `output` events. the
    // client owns the terminal, so bpd never sees a byte of it — an adapter
    // that reported some would be reporting output it does not have
    assert!(
        !said.contains("streams") && !said.contains("answered"),
        "the program's output went to the client's terminal and the adapter \
         reported it anyway: {said:?}"
    );

    // and ending it is refused **by name** rather than quietly doing nothing,
    // which is the shape a client reads as a program that has been stopped
    client.request("disconnect", &serde_json::json!({}));
    client.event("terminated");
    let ended = client.output();
    assert!(
        ended.contains("bpd did not end the program"),
        "a program bpd did not start cannot be ended by bpd, and the client was \
         left to read the `terminated` as one that had been: {ended:?}"
    );

    client.finish();
}

#[test]
fn a_terminal_is_refused_when_the_client_never_said_it_had_one() {
    // `supportsRunInTerminalRequest` is a **client** capability. a client that
    // cannot be asked to start the program would leave this launch waiting for
    // an agent nothing was ever going to start, so it is refused at `launch` —
    // before an interpreter is probed, an agent is staged or a port is bound,
    // which is the only moment at which refusing costs nothing
    let fixture = Fixture::new("terminal", A_TERMINAL_PROBE);
    let mut client = Client::start(Transport::Stdio);

    client.request("initialize", &serde_json::json!({ "adapterID": "bpd" }));
    let refused = client.request(
        "launch",
        &serde_json::json!({
            "program": fixture.path(),
            "python": interpreter(),
            "console": "externalTerminal",
        }),
    );
    assert_eq!(refused["success"], false, "{refused}");
    let said = refused["message"]
        .as_str()
        .unwrap_or_else(|| panic!("a refusal says why: {refused}"));
    assert!(
        said.contains("runInTerminal"),
        "the refusal has to name what the client is missing, and said {said:?}"
    );
    assert!(
        said.contains("take `console` out"),
        "and what to do instead, and said {said:?}"
    );
    assert!(
        said.contains("isatty"),
        "and what the program gets without it, and said {said:?}"
    );

    client.request("disconnect", &serde_json::json!({}));
    client.finish();
}

/// a program that raises and catches a `KeyError` of its own and a
/// `JSONDecodeError` of `json`'s, twice over, and then lets one go
const CLASSES: &str = r#"import json


def lookup(table):
    try:
        return table["missing"]  # a KeyError
    except KeyError:
        return None


def parse():
    try:
        json.loads("{")
    except ValueError:
        pass


lookup({})
parse()
lookup({})
parse()
raise RuntimeError("the end")  # uncaught
"#;

/// an exception stop's place, and the class rule that made it — `None` for
/// one a filter made
fn stopped_by(client: &mut Client) -> ((String, u64), Option<String>) {
    let (place, rule, thread) = held_by(client);
    client.request("continue", &serde_json::json!({ "threadId": thread }));
    (place, rule)
}

/// [`stopped_by`], with the program still held and the thread it is held on
fn held_by(client: &mut Client) -> ((String, u64), Option<String>, serde_json::Value) {
    let stopped = client.event("stopped");
    assert_eq!(stopped["body"]["reason"], "exception", "{stopped}");
    let rule = match &stopped["body"]["bpdExceptionClass"] {
        serde_json::Value::Null => None,
        serde_json::Value::String(name) => Some(name.clone()),
        other => panic!("a rule is named by its class's name, and this is {other}: {stopped}"),
    };
    let thread = stopped["body"]["threadId"].clone();
    let stack = client.request("stackTrace", &serde_json::json!({ "threadId": thread }));
    let top = &stack["body"]["stackFrames"][0];
    let file = top["source"]["path"]
        .as_str()
        .unwrap_or_else(|| panic!("the top frame names its file: {stack}"))
        .to_string();
    let line = top["line"].as_u64().expect("the top frame has a line");
    ((file, line), rule, thread)
}

#[expect(
    clippy::too_many_lines,
    reason = "it is one set of rules' whole life — launched with, stopped by \
              and named, replaced while held and answered rule by rule, and \
              outlived by the filters — and splitting it would split the \
              program it drives"
)]
fn a_rule_per_class_comes_in_beside_the_filters_and_neither_replaces_the_other(
    transport: Transport,
) {
    // the intellij platform owns `setExceptionBreakpoints`: it sends it before
    // the launch and on every change, with filters and nothing else. a plugin
    // can add to the launch and send requests of its own, and those are the
    // two ways a rule per class comes in — with the library choice
    // `exceptionOptions` has no field for
    let fixture = Fixture::new("classes", CLASSES);
    let program = fixture.path().display().to_string();
    let mut client = Client::start(transport);
    client.request("initialize", &serde_json::json!({ "adapterID": "bpd" }));
    client.event("initialized");
    let filters = serde_json::json!({ "filters": ["uncaught"] });
    client.request("setExceptionBreakpoints", &filters);
    client.request("configurationDone", &serde_json::json!({}));
    let launched = client.request(
        "launch",
        &serde_json::json!({
            "program": fixture.path(),
            "python": interpreter(),
            "exceptionClasses": [
                { "name": "LookupError", "raised": true, "uncaught": false, "libraries": false },
                {
                    "name": "json.decoder.JSONDecodeError",
                    "raised": true,
                    "uncaught": false,
                    "libraries": true,
                },
                { "name": "os.error", "raised": true, "uncaught": false, "libraries": false },
            ],
        }),
    );
    assert_eq!(launched["success"], true, "{launched}");

    // the `KeyError` by the rule for `LookupError`, and the `JSONDecodeError`
    // **inside json** although just-my-code is on: that rule said a library's
    // raise is a stop, which is the half DAP's own options cannot say
    let ((file, line), rule) = stopped_by(&mut client);
    assert_eq!(
        (file.as_str(), line),
        (
            program.as_str(),
            u64::from(line_of(CLASSES, "# a KeyError"))
        )
    );
    // and named by the rule that decided, which is the nearest class of the
    // exception's that has one: a client applies that rule's settings to the
    // stop rather than the filter's
    assert_eq!(rule.as_deref(), Some("LookupError"));
    // nothing answers a launch's rules one by one, so a rule that will never
    // decide is said on the console, by the time the program has stopped
    let said = client.output();
    assert!(
        said.contains("the exception class rule for `os.error`")
            && said.contains("name it `OSError`"),
        "a launch's alias is said, with the name that works: {said:?}"
    );
    // by path component, since windows names the same file `json\decoder.py`
    // held here while the rules are replaced: a program let go first raises
    // its next `KeyError` before the replacement arrives, and the rule that
    // decides it is still the old one
    let ((file, _), rule, held) = held_by(&mut client);
    assert_eq!(rule.as_deref(), Some("json.decoder.JSONDecodeError"));
    assert!(
        Path::new(&file).ends_with("json/decoder.py"),
        "the rule that takes library files stops where json raised, and stopped in {file}"
    );

    // replaced, and answered rule by rule: a class the program has, one it
    // does not have yet, and an alias whose class calls itself something else
    let replaced = client.request(
        "bpd/setExceptionClasses",
        &serde_json::json!({ "classes": [
            { "name": "KeyError", "raised": true, "uncaught": false, "libraries": false },
            { "name": "email.errors.MessageError", "raised": true, "uncaught": false, "libraries": false },
            { "name": "os.error", "raised": true, "uncaught": false, "libraries": false },
        ] }),
    );
    assert_eq!(replaced["success"], true, "{replaced}");
    let answers = replaced["body"]["classes"]
        .as_array()
        .unwrap_or_else(|| panic!("one answer per rule: {replaced}"));
    let read: Vec<(&str, bool, &str)> = answers
        .iter()
        .map(|answer| {
            (
                answer["name"].as_str().expect("each answer names its rule"),
                answer["verified"] == true,
                answer["reason"].as_str().unwrap_or(""),
            )
        })
        .collect();
    assert_eq!(
        read,
        [
            ("KeyError", true, ""),
            ("email.errors.MessageError", false, "pending"),
            ("os.error", false, "failed"),
        ],
        "{replaced}"
    );
    let renamed = answers[2]["message"].as_str().unwrap_or_default();
    assert!(
        renamed.contains("name it `OSError`"),
        "an alias says the name that works: {renamed}"
    );

    // and the platform sends its filters again, as it does on any change. that
    // replaces its own half and not the rules
    client.request("setExceptionBreakpoints", &filters);
    client.request("continue", &serde_json::json!({ "threadId": held }));

    // the `KeyError` by the rule that replaced the first two, nothing for the
    // `JSONDecodeError` the rules no longer name, and the uncaught one by the
    // platform's filter, which no rule touched
    let ((file, line), rule) = stopped_by(&mut client);
    assert_eq!(
        (file.as_str(), line),
        (
            program.as_str(),
            u64::from(line_of(CLASSES, "# a KeyError"))
        )
    );
    assert_eq!(rule.as_deref(), Some("KeyError"));
    let ((file, line), rule) = stopped_by(&mut client);
    assert_eq!(
        (file.as_str(), line),
        (program.as_str(), u64::from(line_of(CLASSES, "# uncaught")))
    );
    assert_eq!(rule, None, "the filter made this stop, and no rule did");
    client.event("exited");
    client.event("terminated");
    client.request("disconnect", &serde_json::json!({}));
    client.finish_after_the_program_exited(1);
}

/// a worker that counts while the main thread reaches three breakpoints, and
/// says after each how far the worker got while it was there — and first how
/// far it gets with nothing held, which is what those are judged against
const SUSPENDING: &str = r#"import threading
import time

progress = [0]
running = threading.Event()
done = threading.Event()


def work():
    running.set()
    while not done.is_set():
        progress[0] += 1
        time.sleep(0.001)


def reach(policy):
    before = progress[0]
    started = time.monotonic()
    yield
    held = time.monotonic() - started
    print(policy, progress[0] - before, f"{held:.2f}", flush=True)


worker = threading.Thread(target=work)
worker.start()
running.wait()
for _ in reach("free"):
    time.sleep(0.3)
for _ in reach("all"):
    pass  # all
for _ in reach("thread"):
    pass  # thread
for _ in reach("none"):
    # none, asked for here
    pass  # none
done.set()
worker.join()
"#;

/// what the program printed for one of its three breakpoints: how far the
/// worker got while the main thread was there, and for how long it was
fn reached(output: &str, policy: &str) -> (u64, f64) {
    let line = output
        .lines()
        .find(|line| line.starts_with(&format!("{policy} ")))
        .unwrap_or_else(|| panic!("the program never reached `{policy}`: {output}"));
    let words: Vec<&str> = line.split(' ').collect();
    (
        words[1].parse().expect("a count"),
        words[2].parse().expect("a duration"),
    )
}

#[expect(
    clippy::too_many_lines,
    reason = "it is one session end to end, in the order the intellij platform \
              and a plugin beside it send their halves, and the order is what \
              is under test"
)]
fn a_breakpoints_location_says_what_its_hit_holds_and_the_policy_outlives_the_set(
    transport: Transport,
) {
    // pycharm's suspend policy, in the order the intellij platform and a plugin
    // beside it send their halves: the platform sends `setBreakpoints` with no
    // field for a policy, before the launch and again whenever a file's set
    // changes, and the plugin names each location's policy in the launch and
    // with a request of its own
    let fixture = Fixture::new("suspending", SUSPENDING);
    let file = fixture.path().display().to_string();
    let all = line_of(SUSPENDING, "pass  # all");
    let thread = line_of(SUSPENDING, "pass  # thread");
    let asked = line_of(SUSPENDING, "# none, asked for here");
    let none = line_of(SUSPENDING, "pass  # none");
    let policies = serde_json::json!([
        { "path": file, "line": all, "suspend": "all" },
        { "path": file, "line": thread, "suspend": "thread" },
        { "path": file, "line": asked, "suspend": "none" },
    ]);
    let breakpoints = |lines: &[u32]| {
        serde_json::json!({
            "source": { "path": file },
            "breakpoints": lines.iter().map(|line| serde_json::json!({ "line": line }))
                .collect::<Vec<_>>(),
        })
    };

    let mut client = Client::start(transport);
    client.request("initialize", &serde_json::json!({ "adapterID": "bpd" }));
    client.event("initialized");
    client.request("setBreakpoints", &breakpoints(&[all, thread]));
    client.request("configurationDone", &serde_json::json!({}));
    client.request(
        "launch",
        &serde_json::json!({
            "program": fixture.path(),
            "python": interpreter(),
            "stopOnEntry": true,
            "suspendPolicies": policies,
        }),
    );
    let entry = client.event("stopped");
    assert_eq!(entry["body"]["reason"], "entry", "{entry}");

    // the same set again, answered location by location: the two with a
    // breakpoint name it, and the one with none yet waits for one
    let set = client.request(
        "bpd/setSuspendPolicies",
        &serde_json::json!({ "policies": policies }),
    );
    assert_eq!(set["success"], true, "{set}");
    let answered: Vec<(u64, bool, bool)> = set["body"]["policies"]
        .as_array()
        .unwrap_or_else(|| panic!("one answer per policy: {set}"))
        .iter()
        .map(|answer| {
            (
                answer["line"].as_u64().expect("each answer names its line"),
                answer["breakpoint"].is_u64(),
                answer["waiting"] == true,
            )
        })
        .collect();
    assert_eq!(
        answered,
        [
            (u64::from(all), true, false),
            (u64::from(thread), true, false),
            (u64::from(asked), false, true),
        ],
        "{set}"
    );

    // a breakpoint arrives on the line the third policy waited for, and moves
    // off the comment to the line that runs. the client moves its own there
    // and sends the file again, naming the new line and no policy for it
    let moved = client.request("setBreakpoints", &breakpoints(&[all, thread, asked]));
    assert_eq!(
        moved["body"]["breakpoints"][2]["line"], none,
        "a comment is not executable: {moved}"
    );
    client.request("setBreakpoints", &breakpoints(&[all, thread, none]));
    let thread_id = entry["body"]["threadId"].clone();
    client.request("continue", &serde_json::json!({ "threadId": thread_id }));

    // `all` holds the world, and says so; `thread` holds the main thread and
    // the worker runs on; `none` holds nothing at all
    for (policy, line, everything) in [("all", all, true), ("thread", thread, false)] {
        let stopped = client.event("stopped");
        assert_eq!(stopped["body"]["reason"], "breakpoint", "{stopped}");
        assert_eq!(
            stopped["body"]["allThreadsStopped"], everything,
            "`{policy}`: {stopped}"
        );
        let held = stopped["body"]["threadId"].clone();
        let stack = client.request("stackTrace", &serde_json::json!({ "threadId": held }));
        assert_eq!(stack["body"]["stackFrames"][0]["line"], line, "{stack}");
        // and the thread list says the same: the main thread held at its stop,
        // and the worker held with the world or running, never a held thread
        // labelled as a running one that did not move
        let threads = client.request("threads", &serde_json::json!({}));
        let names: Vec<&str> = threads["body"]["threads"]
            .as_array()
            .unwrap_or_else(|| panic!("a thread list: {threads}"))
            .iter()
            .map(|thread| thread["name"].as_str().expect("a thread has a name"))
            .collect();
        let worker = if everything {
            "— held while the world is stopped"
        } else {
            "— running"
        };
        assert_eq!(names.len(), 2, "{threads}");
        assert!(
            names.iter().any(|name| name.contains("— held at stop"))
                && names.iter().any(|name| name.contains(worker)),
            "`{policy}`: {names:?}"
        );
        std::thread::sleep(Duration::from_millis(300));
        client.request("continue", &serde_json::json!({ "threadId": held }));
    }
    client.event("exited");
    assert!(
        client
            .seen
            .iter()
            .filter(|message| message["event"] == "stopped")
            .count()
            == 3,
        "the entry and two breakpoints, and nothing at the breakpoint whose \
         policy is none: {:?}",
        client.seen
    );

    // measured off the program's own clock: while the main thread was held at
    // `all` the worker hardly moved, and while it was held at `thread` it went
    // on counting. how fast it counts is the machine's — its loop came round
    // every 1.3ms on an m-series mac and every 9ms on ci's macos 3.14t runner,
    // where a fixed 50 failed with 43 counted — so the worker's pace with
    // nothing held is what a hold is judged against
    let output = client.output();
    let (moved_free, held_free) = reached(&output, "free");
    let (moved_all, held_all) = reached(&output, "all");
    let (moved_thread, held_thread) = reached(&output, "thread");
    assert!(
        held_free >= 0.3 && held_all >= 0.3 && held_thread >= 0.3,
        "{output}"
    );
    let pace = f64::from(u32::try_from(moved_free).expect("a count")) / held_free;
    assert!(
        pace * held_all >= 20.0,
        "the worker counts too slowly here for a stopped world to show: {output}"
    );
    assert!(
        moved_all < 5,
        "the worker counted {moved_all} while the world was stopped: {output}"
    );
    assert!(
        f64::from(u32::try_from(moved_thread).expect("a count")) >= pace * held_thread / 2.0,
        "the worker counted {moved_thread} while only the main thread was held, under half \
         its pace with nothing held: {output}"
    );
    reached(&output, "none");

    client.event("terminated");
    client.request("disconnect", &serde_json::json!({}));
    client.finish_after_the_program_exited(0);
}

/// a `bpd dap --connect` that has been started, before or after it connected
struct Dialling {
    process: Arc<Mutex<Child>>,
    /// everything it wrote to its stderr — see [`captured`]
    said: Arc<Mutex<String>>,
}

/// listen on loopback, start `bpd dap --connect` at it with `token` in its
/// environment, accept the connection and read the adapter's first message
///
/// what comes back is the adapter, the connection, and the token that first
/// message presented with its event name — or `None` when the adapter hung up
/// without sending one
fn dialled_by_bpd(token: Option<&str>) -> (Dialling, TcpStream, Option<(Option<String>, String)>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("loopback binds");
    let endpoint = listener.local_addr().expect("the listener is bound");
    let mut command = Command::new(BPD);
    command
        .args(["dap", "--connect", &endpoint.to_string()])
        .env_remove("BPD_DAP_TOKEN")
        // the protocol is on the socket, so this holds the marker a listening
        // adapter's stdin does — see [`NOT_THE_DEBUGGEES`]
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    if let Some(token) = token {
        command.env("BPD_DAP_TOKEN", token);
    }
    let mut process = command
        .spawn()
        .expect("the binary was built by the same cargo invocation as this test");
    let mut feeding = process.stdin.take().expect("stdin was asked for");
    writeln!(feeding, "{NOT_THE_DEBUGGEES}").expect("nothing has read the adapter's stdin");
    drop(feeding);
    let said = captured(process.stderr.take().expect("stderr was asked for"));
    let process = Arc::new(Mutex::new(process));

    let (socket, _) = listener.accept().expect("the adapter connects");
    socket
        .set_read_timeout(Some(PATIENCE))
        .expect("the connection takes a read timeout");
    let hello = first_message(&socket);
    socket
        .set_read_timeout(None)
        .expect("the connection's read timeout clears");
    (Dialling { process, said }, socket, hello)
}

/// read one DAP message off `socket`: the token its headers presented, if
/// any, and its event name. `None` when the connection closed first
fn first_message(socket: &TcpStream) -> Option<(Option<String>, String)> {
    let mut reading = BufReader::new(socket);
    let mut length = None;
    let mut token = None;
    loop {
        let mut line = String::new();
        if reading
            .read_line(&mut line)
            .expect("the adapter's headers read")
            == 0
        {
            return None;
        }
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        let (name, value) = line.split_once(':').expect("a header is `name: value`");
        if name.eq_ignore_ascii_case("content-length") {
            length = Some(value.trim().parse::<usize>().expect("a length is a number"));
        } else if name.eq_ignore_ascii_case("x-bpd-token") {
            token = Some(value.trim().to_string());
        }
    }
    let mut body = vec![0; length.expect("a message has a length")];
    reading.read_exact(&mut body).expect("the body follows");
    assert!(
        reading.buffer().is_empty(),
        "the adapter said nothing more before it was answered"
    );
    let message: serde_json::Value = serde_json::from_slice(&body).expect("the body is json");
    Some((
        token,
        message["event"].as_str().unwrap_or_default().to_string(),
    ))
}

/// wait for a `bpd dap --connect` to end, and say how
fn exit_of(dialling: &Dialling) -> std::process::ExitStatus {
    let deadline = Instant::now() + PATIENCE;
    loop {
        if let Some(status) = dialling
            .process
            .lock()
            .expect("nothing panics holding the adapter")
            .try_wait()
            .expect("the adapter is a real child")
        {
            return status;
        }
        assert!(Instant::now() < deadline, "`bpd dap --connect` did not end");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn an_adapter_that_connects_out_runs_a_session_the_way_a_listening_one_does() {
    // docker publishes a container's port by connecting to its `0.0.0.0`, and
    // `--listen` binds loopback and nothing else — measured by the plugin: a
    // listener on the container's 127.0.0.1 answered with a reset. so the
    // client listens, and bpd dials it
    a_breakpoint_is_hit_a_local_is_written_and_the_program_sees_the_write(Transport::Connect);
}

#[cfg(unix)]
#[test]
fn an_adapter_that_connects_out_passes_a_stop_on_the_way_a_listening_one_does() {
    // what the intellij platform's Stop sends: the signal to the process it
    // started, and `terminate` to the adapter — once to the program, and bpd
    // exits as it did
    ends_once(Transport::Connect, Asking::Both, false);
}

#[test]
fn an_adapter_that_connects_out_hands_the_program_its_stdin_when_asked() {
    // measured by the plugin against 95641f8: `inheritStdin` was refused under
    // `--connect` as if stdin were the protocol, which it is only over stdio —
    // the adapter was serving a dialled socket in the state stdio is in
    a_program_reads_the_adapters_stdin_when_the_client_says_it_is_the_programs(Transport::Connect);
}

#[test]
fn debugging_a_forked_child_is_refused_on_a_connection_bpd_dialled_and_says_why() {
    // the same refusal as stdio's, for a reason of its own: an adapter that
    // dialled its client listens on nothing, so the session `startDebugging`
    // asks for has nowhere to connect
    let fixture = Fixture::new("forker", A_FORK);
    let mut client = Client::start(Transport::Connect);

    client.request(
        "initialize",
        &serde_json::json!({ "adapterID": "bpd", "supportsStartDebuggingRequest": true }),
    );
    let refused = client.request(
        "launch",
        &serde_json::json!({
            "program": fixture.path(),
            "python": interpreter(),
            "debugChildren": true,
        }),
    );
    assert_eq!(refused["success"], false, "{refused}");
    let said = refused["message"]
        .as_str()
        .unwrap_or_else(|| panic!("a refusal says why: {refused}"));
    assert!(
        said.contains("--connect") && said.contains("listens on nothing"),
        "the reason is this transport's, and said {said:?}"
    );
    assert!(
        !said.contains("pipes"),
        "and not stdio's, which this is not: {said:?}"
    );

    client.request("disconnect", &serde_json::json!({}));
    client.finish();
}

#[test]
fn an_adapter_that_connects_out_hands_the_program_none_of_its_token() {
    const READS_THE_TOKEN: &str = "import os, pathlib\n\
        pathlib.Path(__file__).with_name('seen').write_text(\
        repr(os.environ.get('BPD_DAP_TOKEN')))\n";
    let fixture = Fixture::new("reads_the_token", READS_THE_TOKEN);
    let mut client = Client::start(Transport::Connect);
    client.request("initialize", &serde_json::json!({}));
    client.request(
        "launch",
        &serde_json::json!({ "program": fixture.path(), "python": interpreter() }),
    );
    client.event("initialized");
    client.request("configurationDone", &serde_json::json!({}));
    client.event("exited");
    client.request("disconnect", &serde_json::json!({}));
    client.finish_after_the_program_exited(0);
    assert_eq!(
        std::fs::read_to_string(fixture.directory().join("seen")).expect("the program ran"),
        "None",
        "a token in the program's environment is one it could show to anything"
    );
}

#[cfg(unix)]
#[test]
fn an_adapter_that_connects_out_hands_its_token_to_no_interpreter_it_runs() {
    // the program does not inherit it, and neither does anything else bpd starts:
    // the interpreter is the launch's to choose, and it is run to ask what it is
    // before any program exists
    use std::os::unix::fs::PermissionsExt as _;

    let fixture = Fixture::new("runs_under_a_wrapper", "");
    let wrapper = fixture.directory().join("python-wrapper");
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\necho \"${{BPD_DAP_TOKEN:-none}}\" >> \"{}\"\nexec \"{}\" \"$@\"\n",
            fixture.directory().join("seen").display(),
            interpreter()
        ),
    )
    .expect("the fixture's directory is there");
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755))
        .expect("the wrapper was just written");

    let mut client = Client::start(Transport::Connect);
    client.request("initialize", &serde_json::json!({}));
    client.request(
        "launch",
        &serde_json::json!({ "program": fixture.path(), "python": wrapper }),
    );
    client.event("initialized");
    client.request("configurationDone", &serde_json::json!({}));
    client.event("exited");
    client.request("disconnect", &serde_json::json!({}));
    client.finish_after_the_program_exited(0);

    let seen = std::fs::read_to_string(fixture.directory().join("seen"))
        .expect("the wrapper was run at least to ask what it is");
    assert!(
        seen.lines().all(|line| line == "none"),
        "an interpreter saw the token: {seen}"
    );
}

#[cfg(unix)]
#[test]
fn a_token_that_is_not_unicode_is_not_reported_as_not_being_set() {
    use std::os::unix::ffi::OsStrExt as _;

    let ran = Command::new(BPD)
        .args(["dap", "--connect", "127.0.0.1:1"])
        .env("BPD_DAP_TOKEN", std::ffi::OsStr::from_bytes(&[0xff; 80]))
        .stdin(Stdio::null())
        .output()
        .expect("the binary runs");
    let said = String::from_utf8_lossy(&ran.stderr);
    assert_eq!(ran.status.code(), Some(2), "{said}");
    assert!(said.contains("printable ascii"), "{said}");
    assert!(!said.contains("is not set"), "{said}");
}

/// says what it was started with, and exits 3
const STARTED_WITH: &str = r#"import json
import os
import sys

print(json.dumps({
    "args": sys.argv[1:],
    "cwd": os.getcwd(),
    "launcher": os.environ.get("BPD_AS_LAUNCHER"),
}), flush=True)
sys.exit(3)
"#;

#[test]
fn a_launcher_records_what_it_was_handed_and_serves_a_session_of_it() {
    // what a batch file in a launcher's place would have changed on windows,
    // where this is the only kind of launcher there is, and the two a shell
    // script's one-line-each record could not carry
    let args = [
        "two words",
        "100%PATH%",
        "a^b&c|d",
        "\"quoted\"",
        "back\\",
        "",
        "new\nline",
    ];
    let fixture = Fixture::new("launched", STARTED_WITH);
    let program = fixture.path().display().to_string();
    let record = fixture.directory().join("record");
    let python = interpreter();
    let mut handed = vec![python.as_str(), &program];
    handed.extend(args);

    let (listener, line) = Listener::launching(
        &handed,
        fixture.directory(),
        &serde_json::json!({ "record": record, "port": 0 }),
    );
    let line: serde_json::Value = serde_json::from_str(&line).expect("what was handed is json");
    let told = &line["handed"];
    assert_eq!(told["python"], python);
    assert_eq!(told["args"][0], program);
    let directory = std::fs::canonicalize(fixture.directory()).expect("the fixture is there");
    let canonical = |path: &serde_json::Value| {
        std::fs::canonicalize(path.as_str().expect("a directory is text")).expect("it is there")
    };
    assert_eq!(canonical(&told["cwd"]), directory);

    // launched out of the record and nothing else, which is all a client has
    let mut client = listener.client();
    client.request("initialize", &serde_json::json!({}));
    let rest = told["args"].as_array().expect("arguments are a list");
    client.request(
        "launch",
        &serde_json::json!({
            "python": told["python"],
            "program": rest[0],
            "args": rest[1..],
        }),
    );
    client.event("initialized");
    client.request("configurationDone", &serde_json::json!({}));
    client.event("exited");
    client.event("terminated");

    let printed: String = client
        .seen
        .iter()
        .filter(|message| message["event"] == "output" && message["body"]["category"] == "stdout")
        .filter_map(|message| message["body"]["output"].as_str())
        .collect();
    let printed: serde_json::Value =
        serde_json::from_str(&printed).unwrap_or_else(|error| panic!("{error}: {printed}"));
    assert_eq!(printed["args"], serde_json::json!(args));
    assert_eq!(canonical(&printed["cwd"]), directory);
    assert_eq!(
        printed["launcher"],
        serde_json::Value::Null,
        "a `bpd` the program started would have been a launcher too"
    );

    client.request("disconnect", &serde_json::json!({}));
    client.finish_after_the_program_exited(3);
}

#[test]
fn a_launcher_hands_the_session_to_the_bpd_it_was_told_to_and_exits_as_it_does() {
    // the interpreter stands in for the other bpd: started as `dap --listen 0`
    // it runs the file called `dap` in the working directory, on every platform
    let fixture = Fixture::new("handed_over", "");
    std::fs::write(
        fixture.directory().join("dap"),
        "import json, os, sys\n\
         print(json.dumps([sys.argv[1:], os.environ.get('BPD_AS_LAUNCHER')]))\n\
         sys.exit(5)\n",
    )
    .expect("the fixture's directory is there");
    let record = fixture.directory().join("record");
    std::fs::write(&record, "from a run before this one\n").expect("the directory is there");
    let python = interpreter();
    let ran = Command::new(BPD)
        .args([python.as_str(), "program.py"])
        .current_dir(fixture.directory())
        .env(
            "BPD_AS_LAUNCHER",
            serde_json::json!({ "record": record, "port": 0, "bpd": python }).to_string(),
        )
        .stdin(Stdio::null())
        .output()
        .expect("the binary runs");
    assert_eq!(ran.status.code(), Some(5), "{ran:?}");
    assert!(ran.stdout.is_empty(), "stdout is the program's: {ran:?}");

    let written = std::fs::read_to_string(&record).expect("it was recorded");
    let lines: Vec<serde_json::Value> = written
        .lines()
        .map(|line| serde_json::from_str(line).unwrap_or_else(|error| panic!("{error}: {line}")))
        .collect();
    assert_eq!(lines.len(), 2, "{written}");
    assert_eq!(
        lines[0]["handed"]["args"],
        serde_json::json!(["program.py"])
    );
    assert_eq!(lines[1], serde_json::json!([["--listen", "0"], null]));
}

#[test]
fn a_launcher_that_cannot_serve_says_why_and_starts_nothing() {
    let fixture = Fixture::new("refused", "");
    let record = fixture.directory().join("record");
    let nowhere = fixture.directory().join("missing").join("record");
    let usable = serde_json::json!({ "record": record, "port": 0 }).to_string();
    let program: &[&str] = &["python", "program.py"];
    for (setup, handed, code, why) in [
        ("{".to_string(), program, 2, "not usable"),
        (
            serde_json::json!({ "record": record, "prot": 0 }).to_string(),
            program,
            2,
            "unknown field `prot`",
        ),
        (usable, &[], 2, "by run --launcher"),
        (
            serde_json::json!({ "record": nowhere, "port": 0 }).to_string(),
            program,
            1,
            "could not be written",
        ),
        (
            serde_json::json!({ "record": record, "port": 0, "bpd": nowhere }).to_string(),
            program,
            1,
            "could not be started",
        ),
    ] {
        let ran = Command::new(BPD)
            .args(handed)
            .env("BPD_AS_LAUNCHER", &setup)
            .stdin(Stdio::null())
            .output()
            .expect("the binary runs");
        let said = String::from_utf8_lossy(&ran.stderr);
        assert_eq!(ran.status.code(), Some(code), "{setup}: {said}");
        assert!(said.contains(why), "{setup}: {said}");
    }
}

#[test]
fn an_empty_launcher_variable_leaves_bpds_own_commands() {
    let ran = Command::new(BPD)
        .arg("--version")
        .env("BPD_AS_LAUNCHER", "")
        .output()
        .expect("the binary runs");
    assert!(ran.status.success(), "{ran:?}");
}

#[test]
fn an_adapter_with_nothing_listening_where_it_was_sent_says_so_and_exits_69() {
    let free = std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|listener| listener.local_addr())
        .expect("loopback binds an arbitrary port");
    let ran = Command::new(BPD)
        .args(["dap", "--connect", &free.to_string()])
        .env("BPD_DAP_TOKEN", "0123456789abcdef".repeat(4))
        .stdin(Stdio::null())
        .output()
        .expect("the binary runs");
    let said = String::from_utf8_lossy(&ran.stderr);
    assert_eq!(ran.status.code(), Some(69), "{said}");
    assert!(
        said.contains(&free.to_string()) && said.contains("accepted"),
        "{said}"
    );
}

#[test]
fn an_adapter_with_no_token_to_present_dials_nothing_and_exits_2() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("loopback binds");
    listener
        .set_nonblocking(true)
        .expect("the listener goes non-blocking");
    let endpoint = listener.local_addr().expect("the listener is bound");
    for token in [None, Some("short")] {
        let mut command = Command::new(BPD);
        command
            .args(["dap", "--connect", &endpoint.to_string()])
            .env_remove("BPD_DAP_TOKEN")
            .stdin(Stdio::null());
        if let Some(token) = token {
            command.env("BPD_DAP_TOKEN", token);
        }
        let ran = command.output().expect("the binary runs");
        let said = String::from_utf8_lossy(&ran.stderr);
        assert_eq!(ran.status.code(), Some(2), "{token:?}: {said}");
        assert!(said.contains("BPD_DAP_TOKEN"), "{said}");
        assert!(
            listener.accept().is_err(),
            "nothing is dialled without a token to present"
        );
    }
}

#[test]
fn an_adapter_its_client_turns_away_for_the_token_says_so_and_exits_69() {
    // the client compares the token on the adapter's first message and closes
    // a connection that presents the wrong one — which is all bpd can see of it
    let (dialling, socket, hello) = dialled_by_bpd(Some(&"f".repeat(64)));
    let (presented, event) = hello.expect("the adapter introduced itself");
    assert_eq!(event, "bpd/connected");
    assert_ne!(
        presented.as_deref(),
        Some("0123456789abcdef".repeat(4).as_str())
    );
    drop(socket);

    let status = exit_of(&dialling);
    let said = dialling
        .said
        .lock()
        .expect("nothing panics holding it")
        .clone();
    assert_eq!(status.code(), Some(69), "{said}");
    assert!(said.contains("sent no request"), "{said}");
}

/// the interpreter the built agent matches
fn interpreter() -> String {
    bpd_test::agent::matching_interpreter()
        .executable
        .display()
        .to_string()
}

/// one variable of a `variables` response, by name
/// a local whose `__repr__` leaves a mark, beside one to write
const LOUD_REPR: &str = r#"import pathlib

HERE = pathlib.Path(__file__).parent


class Loud:
    def __repr__(self):
        (HERE / "repr_ran").write_text("x")
        return "Loud()"


def work():
    loud = Loud()
    count = 1  # held here
    return loud, count


work()
"#;

fn writing_a_name_of_the_locals_list_runs_no_repr_to_find_its_scope(transport: Transport) {
    // the flat `locals` list has to find which of local, cell and free holds a
    // name before it writes it. that was three reads of every value in the
    // frame, with the configuration's `repr` — so a write of `count` ran
    // `Loud.__repr__`, which nothing asked to see
    let fixture = Fixture::new("loud_repr", LOUD_REPR);
    let mut client = Client::start(transport);

    client.request("initialize", &serde_json::json!({}));
    client.request(
        "launch",
        &serde_json::json!({
            "program": fixture.path(),
            "python": interpreter(),
            "variables": { "repr": true },
        }),
    );
    client.event("initialized");
    client.request(
        "setBreakpoints",
        &serde_json::json!({
            "source": { "path": fixture.path() },
            "breakpoints": [ { "line": line_of(LOUD_REPR, "# held here") } ],
        }),
    );
    client.request("configurationDone", &serde_json::json!({}));

    let stopped = client.event("stopped");
    let thread = stopped["body"]["threadId"].clone();
    let stack = client.request("stackTrace", &serde_json::json!({ "threadId": thread }));
    let frame = stack["body"]["stackFrames"][0]["id"].clone();
    let scopes = client.request("scopes", &serde_json::json!({ "frameId": frame }));
    let locals = scopes["body"]["scopes"][0]["variablesReference"].clone();

    let written = client.request(
        "setVariable",
        &serde_json::json!({ "variablesReference": locals, "name": "loud", "value": "None" }),
    );
    assert_eq!(written["success"], true, "{written}");
    assert!(
        !fixture.directory().join("repr_ran").exists(),
        "finding the scope of `loud` ran `__repr__` on the frame's values"
    );

    client.request("continue", &serde_json::json!({ "threadId": thread }));
    client.event("exited");
    client.event("terminated");
    client.request("disconnect", &serde_json::json!({}));
    client.finish();
}

/// an object with two attributes, held in a function
const POINT: &str = r#"class P:
    def __init__(self):
        self.a = [1, 2]
        self.b = {"k": 3}


def g():
    p = P()
    return p  # held here


g()
"#;

fn an_object_read_with_its_repr_still_opens_onto_its_attributes(transport: Transport) {
    // measured before this: with `repr` on, `p = <__main__.P object at …>
    // (__repr__, 34 characters)` and `variablesReference: 0`, where with it off
    // `p` opened onto `a` and `b`
    let fixture = Fixture::new("point", POINT);
    let mut client = Client::start(transport);

    client.request("initialize", &serde_json::json!({}));
    client.request(
        "launch",
        &serde_json::json!({
            "program": fixture.path(),
            "python": interpreter(),
            "variables": { "repr": true },
        }),
    );
    client.event("initialized");
    client.request(
        "setBreakpoints",
        &serde_json::json!({
            "source": { "path": fixture.path() },
            "breakpoints": [ { "line": line_of(POINT, "# held here") } ],
        }),
    );
    client.request("configurationDone", &serde_json::json!({}));

    let stopped = client.event("stopped");
    let thread = stopped["body"]["threadId"].clone();
    let stack = client.request("stackTrace", &serde_json::json!({ "threadId": thread }));
    let frame = stack["body"]["stackFrames"][0]["id"].clone();
    let scopes = client.request("scopes", &serde_json::json!({ "frameId": frame }));
    let locals = scopes["body"]["scopes"][0]["variablesReference"].clone();
    let read = client.request(
        "variables",
        &serde_json::json!({ "variablesReference": locals }),
    );

    let point = variable(&read, "p");
    let shown = point["value"].as_str().expect("a value is a string");
    assert!(
        shown.starts_with("<__main__.P object at ") && shown.contains("(__repr__, "),
        "the line is what `__repr__` said, labelled: {shown}"
    );
    assert_ne!(point["variablesReference"], 0, "{read}");
    let opened = client.request(
        "variables",
        &serde_json::json!({ "variablesReference": point["variablesReference"] }),
    );
    assert_eq!(variable(&opened, "a")["value"], "[1, 2]", "{opened}");
    assert_eq!(variable(&opened, "b")["value"], "{'k': 3}", "{opened}");

    client.request("continue", &serde_json::json!({ "threadId": thread }));
    client.event("exited");
    client.event("terminated");
    client.request("disconnect", &serde_json::json!({}));
    client.finish();
}

/// the same object as [`POINT`], held at module level beside a module
const MODULE_POINT: &str = r#"import os


class P:
    def __init__(self):
        self.a = [1, 2]
        self.b = {"k": 3}


p = P()
print("held", flush=True)  # held here
"#;

fn a_module_namespace_spends_nothing_on_what_was_not_opened(transport: Transport) {
    // measured before this: at a module level stop the globals ended in
    // `(left out) = the request asked for a depth of 3 and the byte budget
    // fitted 1`, and opening `p` there gave `a = [… 2 more]` and
    // `b = {… 1 more}` — `__builtins__` and `os` had spent the budget, read
    // again in full to reach `p`. a function frame showed `[1, 2]`
    let fixture = Fixture::new("module_point", MODULE_POINT);
    let mut client = Client::start(transport);

    client.request("initialize", &serde_json::json!({}));
    client.request(
        "launch",
        &serde_json::json!({ "program": fixture.path(), "python": interpreter() }),
    );
    client.event("initialized");
    client.request(
        "setBreakpoints",
        &serde_json::json!({
            "source": { "path": fixture.path() },
            "breakpoints": [ { "line": line_of(MODULE_POINT, "# held here") } ],
        }),
    );
    client.request("configurationDone", &serde_json::json!({}));

    let stopped = client.event("stopped");
    let thread = stopped["body"]["threadId"].clone();
    let stack = client.request("stackTrace", &serde_json::json!({ "threadId": thread }));
    let frame = stack["body"]["stackFrames"][0]["id"].clone();
    let scopes = client.request("scopes", &serde_json::json!({ "frameId": frame }));
    let globals = scopes["body"]["scopes"][1]["variablesReference"].clone();
    let read = client.request(
        "variables",
        &serde_json::json!({ "variablesReference": globals }),
    );
    assert!(
        !read.to_string().contains("(left out)"),
        "nothing of the namespace was left out: {read}"
    );
    for module in ["__builtins__", "os"] {
        assert_eq!(variable(&read, module)["value"], "module", "{read}");
        assert_ne!(variable(&read, module)["variablesReference"], 0, "{read}");
    }

    let opened = client.request(
        "variables",
        &serde_json::json!({ "variablesReference": variable(&read, "p")["variablesReference"] }),
    );
    assert_eq!(variable(&opened, "a")["value"], "[1, 2]", "{opened}");
    assert_eq!(variable(&opened, "b")["value"], "{'k': 3}", "{opened}");

    // and a module opened is its names, with what was cut said among them
    let builtins = client.request(
        "variables",
        &serde_json::json!({ "variablesReference": variable(&read, "__builtins__")["variablesReference"] }),
    );
    let left_out = variable(&builtins, "(left out)")["value"]
        .as_str()
        .expect("a value is a string")
        .to_string();
    assert!(left_out.contains("`children`"), "{left_out}");

    client.request("continue", &serde_json::json!({ "threadId": thread }));
    client.event("exited");
    client.event("terminated");
    client.request("disconnect", &serde_json::json!({}));
    client.finish();
}

fn variable<'a>(response: &'a serde_json::Value, name: &str) -> &'a serde_json::Value {
    response["body"]["variables"]
        .as_array()
        .expect("variables are an array")
        .iter()
        .find(|variable| variable["name"] == name)
        .unwrap_or_else(|| panic!("no variable named `{name}` in {response}"))
}

/// read a stream on a thread of its own, into a string anything can look at
///
/// a piped stream nothing reads fills its buffer and blocks the writer, so this
/// is not optional once `stderr` is piped: an adapter blocked writing a message
/// nobody wanted is a hang with no cause in it
fn captured(mut stream: impl std::io::Read + Send + 'static) -> Arc<Mutex<String>> {
    let said = Arc::new(Mutex::new(String::new()));
    let filling = Arc::clone(&said);
    std::thread::spawn(move || {
        let mut buffer = [0u8; 4096];
        while let Ok(read) = stream.read(&mut buffer) {
            if read == 0 {
                break;
            }
            filling
                .lock()
                .expect("nothing panics holding what the adapter said")
                .push_str(&String::from_utf8_lossy(&buffer[..read]));
        }
    });
    said
}

/// a DAP client, talking to a real `bpd dap`
///
/// there is a **watchdog**, and it is not decoration. an adapter that stops
/// answering leaves this reading a pipe that will never say anything, and a
/// suite that hangs is a suite nobody can tell apart from a slow one. the
/// watchdog ends the adapter, the read returns nothing, and the failure prints
/// the whole conversation up to the point it stopped
struct Client {
    adapter: Arc<Mutex<Child>>,
    finished: Arc<AtomicBool>,
    /// everything the adapter wrote to its stderr
    ///
    /// **captured rather than inherited**, so that a failure can say what the
    /// adapter said. `bpd dap` exiting non-zero told nobody anything for three
    /// rounds of ci: the exit code was in the panic and the reason was in a
    /// stream nothing was reading
    said: Arc<Mutex<String>>,
    writes: Box<dyn Write + Send>,
    reads: Box<dyn BufRead + Send>,
    /// the port this adapter bound, when it is listening on one
    listening: Option<Listener>,
    /// whether the adapter connected to this client, rather than the other way
    ///
    /// it then stands where the program would have, as a listening one does
    connected: bool,
    /// the program **this client** started, when it was asked to start one
    ///
    /// only a `runInTerminal` produces one, and it is held for the reason the
    /// adapter is: it belongs to the client, so nothing else is going to reap
    /// it — bpd is not its parent and says so
    started: Option<Child>,
    /// the token to put on the next message, until it has been presented
    ///
    /// only the loopback transport has one. a pipe has exactly one writer and
    /// whoever spawned the adapter chose it, so there is nothing for a token to
    /// separate
    token: Option<String>,
    seen: Vec<serde_json::Value>,
    /// how much of `seen` the test has already looked at for an event
    taken: usize,
    seq: i64,
}

/// a `bpd dap --listen 0` that has bound, before anything has connected to it
///
/// separate from [`Client`] because the interesting refusals happen to a
/// connection that never becomes a client, and one of them has to be the
/// **first** connection to prove the listener carries on waiting afterwards
struct Listener {
    process: Arc<Mutex<Child>>,
    finished: Arc<AtomicBool>,
    /// everything this adapter wrote to its stderr — see [`captured`]
    said: Arc<Mutex<String>>,
    endpoint: SocketAddr,
    token: String,
    /// the adapter's own stdout, held open
    ///
    /// the announcement is the only thing it ever writes there, and a closed
    /// read end would turn a stray write into a signal instead of a failure
    _stdout: BufReader<ChildStdout>,
}

/// where an adapter says it bound, and the token it says to present
fn announced(line: &str) -> (SocketAddr, String) {
    let said: serde_json::Value = serde_json::from_str(line)
        .unwrap_or_else(|error| panic!("the announcement is one line of json: {error}\n{line}"));
    assert_eq!(
        said["listening"]["host"], "127.0.0.1",
        "a DAP message runs the debuggee's own code, so this binds loopback \
         and nothing else: {said}"
    );

    // what an IDE reads to learn that an agent can join this port, and how
    assert_eq!(
        said["listening"]["protocol_header"], "x-bpd-protocol",
        "{said}"
    );
    assert_eq!(
        said["listening"]["protocols"],
        serde_json::json!(["dap", "mcp"]),
        "{said}"
    );

    let port = said["listening"]["port"]
        .as_u64()
        .unwrap_or_else(|| panic!("the announcement names a port: {said}"));
    let port = u16::try_from(port).expect("a port is sixteen bits");
    assert_ne!(port, 0, "nothing can connect to the port that means any");

    let token = said["listening"]["token"]
        .as_str()
        .unwrap_or_else(|| panic!("the announcement names the token to present: {said}"))
        .to_string();
    (SocketAddr::from((Ipv4Addr::LOCALHOST, port)), token)
}

impl Listener {
    /// spawn a listening adapter and read the line it prints when it binds
    ///
    /// this is the whole reason the port is reported: the adapter binds `0`, the
    /// operating system picks, and the number comes back here. a test that had
    /// to choose a port would be racing every other test and every other
    /// program on the machine for it
    fn start() -> Self {
        let mut adapter = Command::new(BPD)
            .args(["dap", "--listen", "0"])
            // a listening adapter never reads its stdin — the protocol is on
            // the socket — so this holds a marker instead of nothing, and the
            // marker is what says whether anything the adapter *starts* read
            // it. see [`NOT_THE_DEBUGGEES`]
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("the binary was built by the same cargo invocation as this test");
        let mut stdout = BufReader::new(adapter.stdout.take().expect("stdout was asked for"));
        let stderr = captured(adapter.stderr.take().expect("stderr was asked for"));

        // written and then closed. a debuggee that inherited this reads the
        // line and carries on, so the theft is a failed assertion naming what
        // was taken rather than a suite that hangs until the watchdog
        let mut feeding = adapter.stdin.take().expect("stdin was asked for");
        writeln!(feeding, "{NOT_THE_DEBUGGEES}").expect("nothing has read the adapter's stdin");
        drop(feeding);

        let process = Arc::new(Mutex::new(adapter));
        let finished = Arc::new(AtomicBool::new(false));
        watch(&process, &finished);

        let mut line = String::new();
        let read = stdout
            .read_line(&mut line)
            .expect("a listening adapter says where it bound before it accepts anything");
        assert_ne!(
            read, 0,
            "`bpd dap --listen 0` ended without saying where it had bound"
        );

        let (endpoint, token) = announced(&line);
        Self {
            process,
            finished,
            said: stderr,
            endpoint,
            token,
            _stdout: stdout,
        }
    }

    /// start bpd as a launcher, the way `by run --launcher` starts one, and
    /// read what it records
    ///
    /// answers with the line saying what it was handed. nothing here is an
    /// argument of bpd's: `handed` is the whole of its command line, which is
    /// all that something taking only a launcher's path can give it
    fn launching(handed: &[&str], directory: &Path, setup: &serde_json::Value) -> (Self, String) {
        let record = setup["record"]
            .as_str()
            .expect("a launcher is told where to record");
        let mut launcher = Command::new(BPD)
            .args(handed)
            .current_dir(directory)
            .env("BPD_AS_LAUNCHER", setup.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("the binary was built by the same cargo invocation as this test");
        let stdout = BufReader::new(launcher.stdout.take().expect("stdout was asked for"));
        let said = captured(launcher.stderr.take().expect("stderr was asked for"));
        let process = Arc::new(Mutex::new(launcher));
        let finished = Arc::new(AtomicBool::new(false));
        watch(&process, &finished);

        let deadline = Instant::now() + PATIENCE;
        let written = loop {
            let written = std::fs::read_to_string(record).unwrap_or_default();
            // both lines and the end of the second: a line without one is a
            // line still being written
            if written.matches('\n').count() == 2 {
                break written;
            }
            assert!(
                Instant::now() < deadline,
                "the launcher recorded `{written}`, and said:\n{}",
                said.lock()
                    .expect("nothing panics holding what the launcher said")
            );
            std::thread::sleep(Duration::from_millis(5));
        };
        let (handed, endpoint) = written.split_once('\n').expect("there are two lines");
        let (endpoint, token) = announced(endpoint);
        let listener = Self {
            process,
            finished,
            said,
            endpoint,
            token,
            _stdout: stdout,
        };
        (listener, handed.to_string())
    }

    /// become this adapter's client, presenting the token it asked for
    fn client(self) -> Client {
        let socket = Socket::from(
            TcpStream::connect(self.endpoint).expect("the adapter said it had bound that endpoint"),
        );
        Client {
            adapter: Arc::clone(&self.process),
            finished: Arc::clone(&self.finished),
            said: Arc::clone(&self.said),
            writes: Box::new(socket.clone()),
            reads: Box::new(BufReader::new(socket)),
            token: Some(self.token.clone()),
            listening: Some(self),
            connected: false,
            started: None,
            seen: Vec::new(),
            taken: 0,
            seq: 0,
        }
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        // the same reason [`Client`] has one: an adapter holding a debuggee
        // with a held thread never exits on its own
        self.finished.store(true, Ordering::Relaxed);
        end(&self.process);
    }
}

impl Client {
    fn start(transport: Transport) -> Self {
        match transport {
            Transport::Stdio => Self::spawned(),
            Transport::Loopback => Listener::start().client(),
            Transport::Connect => Self::connected(),
        }
    }

    /// the adapter connecting out to this client, which listens and checks the
    /// token the adapter presents on its first message
    fn connected() -> Self {
        let token = "0123456789abcdef".repeat(4);
        let (adapter, socket, hello) = dialled_by_bpd(Some(&token));
        let socket = Socket::from(socket);
        let presented = hello
            .expect("the adapter's first message is its introduction")
            .0;
        assert_eq!(
            presented.as_deref(),
            Some(token.as_str()),
            "the token it was handed"
        );

        let finished = Arc::new(AtomicBool::new(false));
        watch(&adapter.process, &finished);
        Self {
            adapter: adapter.process,
            finished,
            said: adapter.said,
            writes: Box::new(socket.clone()),
            reads: Box::new(BufReader::new(socket)),
            listening: None,
            connected: true,
            started: None,
            token: None,
            seen: Vec::new(),
            taken: 0,
            seq: 0,
        }
    }

    /// the adapter as an editor starts one: spawned, speaking on its pipes
    fn spawned() -> Self {
        Self::spawned_from(BPD.as_ref())
    }

    /// the same, from a `bpd` other than the one cargo built — the signed copy
    /// an attach needs on macos
    fn spawned_from(bpd: &Path) -> Self {
        let mut adapter = Command::new(bpd)
            .arg("dap")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("the binary was built by the same cargo invocation as this test");

        let writes = adapter.stdin.take().expect("stdin was asked for");
        let reads = BufReader::new(adapter.stdout.take().expect("stdout was asked for"));
        let stderr = captured(adapter.stderr.take().expect("stderr was asked for"));

        let adapter = Arc::new(Mutex::new(adapter));
        let finished = Arc::new(AtomicBool::new(false));
        watch(&adapter, &finished);

        Self {
            adapter,
            finished,
            said: stderr,
            writes: Box::new(writes),
            reads: Box::new(reads),
            listening: None,
            connected: false,
            started: None,
            token: None,
            seen: Vec::new(),
            taken: 0,
            seq: 0,
        }
    }

    /// send a request and read until its answer arrives
    fn request(&mut self, command: &str, arguments: &serde_json::Value) -> serde_json::Value {
        let sent = self.send(command, arguments);
        loop {
            let message = self.next_message();
            if message["type"] == "response" && message["request_seq"] == sent {
                return message;
            }
        }
    }

    /// send a request without waiting for its answer
    fn send(&mut self, command: &str, arguments: &serde_json::Value) -> i64 {
        self.seq += 1;
        let sent = self.seq;
        let body = serde_json::json!({
            "seq": sent, "type": "request", "command": command, "arguments": arguments,
        })
        .to_string();

        // the token goes on the first message and only the first: it
        // authenticates the connection, and the connection is the session
        let presenting = match self.token.take() {
            Some(token) => format!("X-Bpd-Token: {token}\r\n"),
            None => String::new(),
        };
        write!(
            self.writes,
            "Content-Length: {}\r\n{presenting}\r\n{body}",
            body.len()
        )
        .expect("the adapter is reading its end of the connection");
        self.writes
            .flush()
            .expect("the adapter is reading its end of the connection");
        sent
    }

    /// launch, and start the program in `terminal` when the adapter asks
    ///
    /// the exchange this is written for cannot be driven by [`Self::request`]:
    /// the adapter does not answer the `launch` until the client has said it
    /// started the program, so a client that waited for its own answer first
    /// would deadlock against an adapter waiting for it
    ///
    /// what it does with the request is what a real client does with one — it
    /// runs **exactly** the argument vector and the environment it was handed,
    /// on a terminal of its own. a test that improved on either would be
    /// testing a command line bpd never sent
    #[cfg(unix)]
    fn launch_in_terminal(
        &mut self,
        arguments: &serde_json::Value,
        terminal: &bpd_test::terminal::Terminal,
    ) -> serde_json::Value {
        let sent = self.send("launch", arguments);
        loop {
            let message = self.next_message();
            if message["type"] == "request" && message["command"] == "runInTerminal" {
                let asked = &message["arguments"];
                let words = asked["args"].as_array().unwrap_or_else(|| {
                    panic!("the client is handed an argument vector: {message}")
                });
                let mut command = Command::new(
                    words[0]
                        .as_str()
                        .unwrap_or_else(|| panic!("the interpreter comes first: {message}")),
                );
                for word in &words[1..] {
                    command.arg(
                        word.as_str()
                            .unwrap_or_else(|| panic!("a command line is words: {message}")),
                    );
                }
                for (name, value) in asked["env"]
                    .as_object()
                    .unwrap_or_else(|| panic!("the environment is an object: {message}"))
                {
                    command.env(
                        name,
                        value
                            .as_str()
                            .unwrap_or_else(|| panic!("an environment value is text: {message}")),
                    );
                }
                command.current_dir(
                    asked["cwd"]
                        .as_str()
                        .unwrap_or_else(|| panic!("the request names a directory: {message}")),
                );
                self.started = Some(terminal.run(command));

                let seq = message["seq"]
                    .as_i64()
                    .unwrap_or_else(|| panic!("every message carries a seq: {message}"));
                let body = serde_json::json!({
                    "seq": 0, "type": "response", "request_seq": seq,
                    "success": true, "command": "runInTerminal", "body": {},
                })
                .to_string();
                write!(self.writes, "Content-Length: {}\r\n\r\n{body}", body.len())
                    .expect("the adapter is reading its end of the connection");
                self.writes
                    .flush()
                    .expect("the adapter is reading its end of the connection");
                continue;
            }
            if message["type"] == "response" && message["request_seq"] == sent {
                return message;
            }
        }
    }

    /// the next event of this name that has not been taken yet
    ///
    /// a cursor rather than a search from the start, because a session has more
    /// than one `stopped` event in it and the second one is a different stop
    fn event(&mut self, event: &str) -> serde_json::Value {
        loop {
            while self.taken < self.seen.len() {
                let message = self.seen[self.taken].clone();
                self.taken += 1;
                if message["type"] == "event" && message["event"] == event {
                    return message;
                }
            }
            self.next_message();
        }
    }

    /// whether an event of this name has already arrived
    ///
    /// asked of what has been read rather than by waiting, because the question
    /// is whether something was sent — and waiting for an event that must not
    /// come would only ever be answered by a timeout
    fn seen_event(&self, event: &str) -> bool {
        self.seen
            .iter()
            .any(|message| message["type"] == "event" && message["event"] == event)
    }

    /// whether the adapter ends without being told to
    ///
    /// no `disconnect` is sent. what is under test is an adapter that has
    /// nothing left to do and knows it — the client in the failure this comes
    /// from never says anything again, and bpd waiting for one to speak is the
    /// hang itself
    fn exits_on_its_own(&mut self) -> bool {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            let ended = self
                .adapter
                .lock()
                .expect("nothing panics holding the adapter")
                .try_wait()
                .expect("the adapter is a child of this process");
            if ended.is_some() {
                self.finished.store(true, Ordering::Relaxed);
                return true;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        false
    }

    /// the next reverse request of this name the adapter has sent
    ///
    /// DAP is not one-directional, and `startDebugging` is the one this adapter
    /// sends: it asks the client to start a second debug session, because a DAP
    /// session **is** a connection and there is nowhere on one to put a second
    /// program. the same cursor as an event, and for the same reason
    fn reverse_request(&mut self, command: &str) -> serde_json::Value {
        loop {
            while self.taken < self.seen.len() {
                let message = self.seen[self.taken].clone();
                self.taken += 1;
                if message["type"] == "request" && message["command"] == command {
                    return message;
                }
            }
            self.next_message();
        }
    }

    /// where this adapter is listening, and what a connection to it presents
    ///
    /// what a **second** connection needs, which is what a `startDebugging`
    /// reverse request asks a client to open: one listener, one token, and as
    /// many sessions of the debuggee as it has
    fn listening_at(&self) -> (SocketAddr, String) {
        let listening = self
            .listening
            .as_ref()
            .expect("this client was started on the loopback transport");
        (listening.endpoint, listening.token.clone())
    }

    /// everything the program and bpd have said so far, as one string
    fn output(&self) -> String {
        self.seen
            .iter()
            .filter(|message| message["type"] == "event" && message["event"] == "output")
            .filter_map(|message| message["body"]["output"].as_str())
            .collect()
    }

    /// read one message, so that waiting on the program makes progress
    fn drain(&mut self) {
        self.next_message();
    }

    fn seen_response(&self, command: &str) -> serde_json::Value {
        self.seen
            .iter()
            .find(|message| message["type"] == "response" && message["command"] == command)
            .cloned()
            .unwrap_or_else(|| panic!("nothing answered `{command}`"))
    }

    fn next_message(&mut self) -> serde_json::Value {
        let mut length = None;
        loop {
            let mut line = String::new();
            let read = self
                .reads
                .read_line(&mut line)
                .expect("the adapter is writing its stdout");
            assert_ne!(
                read, 0,
                "the adapter said nothing more. either it hung up, or the \
                 watchdog ended it after {PATIENCE:?}. what it had said:\n{:#?}",
                self.seen
            );
            let line = line.trim_end_matches(['\r', '\n']).to_string();
            if line.is_empty() {
                break;
            }
            if let Some(value) = line.strip_prefix("Content-Length: ") {
                length = Some(value.parse().expect("a length is a number"));
            }
        }

        let mut body = vec![0; length.expect("every DAP message carries its length")];
        self.reads
            .read_exact(&mut body)
            .expect("the adapter wrote as many bytes as it promised");

        let message: serde_json::Value = serde_json::from_slice(&body).unwrap_or_else(|error| {
            panic!(
                "the adapter wrote something that is not a DAP message: {error}\n{}",
                String::from_utf8_lossy(&body)
            )
        });
        self.seen.push(message.clone());
        message
    }

    /// wait for the adapter to end, and require that it ended cleanly
    fn finish(self) {
        let status = self.ended();
        assert!(
            status.success(),
            "`bpd dap` exited with {status}. it said:\n{}",
            self.said
                .lock()
                .expect("nothing panics holding what the adapter said")
        );
    }

    /// wait for the adapter to end, and require that it ended the way it does
    /// after a program that exited with `code`
    ///
    /// over stdio the adapter is the editor's child and its exit is its own, so
    /// it is `0` whatever the program did. under `--listen` it stands where the
    /// program would have — `by run --launcher` starts it as the program — so
    /// its exit is the program's
    fn finish_after_the_program_exited(self, code: i32) {
        let expected = if self.listening.is_some() || self.connected {
            code
        } else {
            0
        };
        let status = self.ended();
        assert_eq!(
            status.code(),
            Some(expected),
            "`bpd dap` exited with {status} after a program that exited with {code}. it \
             said:\n{}",
            self.said
                .lock()
                .expect("nothing panics holding what the adapter said")
        );
    }

    /// wait for the adapter to end, and say how it did
    fn ended(&self) -> std::process::ExitStatus {
        let deadline = Instant::now() + PATIENCE;
        loop {
            let ended = self
                .adapter
                .lock()
                .expect("nothing panics holding the adapter")
                .try_wait()
                .expect("the adapter is a real child");
            match ended {
                Some(status) => {
                    self.finished.store(true, Ordering::Relaxed);
                    return status;
                }
                None => assert!(
                    Instant::now() < deadline,
                    "`bpd dap` did not end after a disconnect"
                ),
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

/// end the adapter if the test is still waiting on it after [`PATIENCE`]
///
/// without it an adapter that stops answering leaves the test reading a pipe
/// that will never say anything, and a suite that hangs is one nobody can tell
/// apart from a slow one. this way the read returns nothing and the failure
/// prints the whole conversation up to where it stopped
fn watch(adapter: &Arc<Mutex<Child>>, finished: &Arc<AtomicBool>) {
    let adapter = Arc::clone(adapter);
    let finished = Arc::clone(finished);
    std::thread::Builder::new()
        .name("dap-watchdog".to_string())
        .spawn(move || {
            let deadline = Instant::now() + PATIENCE;
            while Instant::now() < deadline {
                if finished.load(Ordering::Relaxed) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            end(&adapter);
        })
        .expect("a watchdog thread can be started");
}

/// end the adapter, and the debuggee it is holding with it
fn end(adapter: &Arc<Mutex<Child>>) {
    let mut adapter = adapter
        .lock()
        .expect("nothing panics holding the adapter: every path is a kill or a wait");
    if adapter
        .try_wait()
        .expect("the adapter is a real child")
        .is_none()
    {
        let killed = adapter.kill();
        drop(killed);
        let reaped = adapter.wait();
        drop(reaped);
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        // a test that failed part way through leaves an adapter holding a
        // debuggee, and neither of them exits while it does. left alone it
        // keeps the harness's own stdio open, and the suite looks hung rather
        // than failed
        self.finished.store(true, Ordering::Relaxed);
        end(&self.adapter);

        // and the program this client was asked to start in a terminal, which
        // nothing else would reap: bpd is not its parent, which is the whole
        // point of the request that produced it
        if let Some(started) = self.started.as_mut() {
            let killed = started.kill();
            drop(killed);
            let reaped = started.wait();
            drop(reaped);
        }
    }
}

/// the refusal a `launch` request gets is the one the command line gets
///
/// the check is in `bpd_engine::launch::start`, which every front end goes
/// through, so this is not a second implementation to keep in step — it is the
/// assertion that there is only one. an adapter that swallowed the reason and
/// answered "launch failed" would leave a client with no way to tell an
/// unsupported interpreter from a missing file, and the parity rule is that an
/// agent can do everything a human can, including *know why*
fn a_client_is_refused_the_same_interpreter_the_command_line_is(transport: Transport) {
    for capabilities in bpd_test::discovered().unsupported() {
        // a program that would announce itself, so "it did not run" is
        // something the test observes rather than infers
        let fixture = Fixture::new("never_reached", "print('the-program-ran')\n");
        let mut client = Client::start(transport);

        client.request("initialize", &serde_json::json!({ "adapterID": "bpd" }));
        let refused = client.request(
            "launch",
            &serde_json::json!({
                "program": fixture.path(),
                "python": capabilities.executable,
            }),
        );

        assert_eq!(
            refused["success"], false,
            "the adapter accepted a launch on python {}, which cannot be \
             debugged: {refused}",
            capabilities.version
        );

        let message = refused["message"]
            .as_str()
            .unwrap_or_else(|| panic!("a failed response carries a message: {refused}"));
        assert!(
            message.contains(&capabilities.version.to_string()),
            "the client must be told which version it got, so it can say so \
             without probing the interpreter itself, got:\n{message}"
        );
        assert!(
            message.contains(&bpd_core::python::MINIMUM_SUPPORTED.to_string()),
            "the client must be told the minimum, got:\n{message}"
        );
        assert!(
            !client.output().contains("the-program-ran"),
            "the program ran before the adapter refused the interpreter"
        );
    }
}

/// a connection that is not the adapter's client
///
/// a raw socket rather than a [`Client`], because what these tests are about is
/// what a connection is told *before* it becomes a session — and one of them
/// never sends anything at all
struct Bystander {
    socket: Socket,
    /// the reading end, kept
    ///
    /// one buffer for the whole connection rather than one per message: a
    /// `BufReader` made and dropped around each read throws away whatever it
    /// read past the message, which is most of the next one
    reads: BufReader<Socket>,
}

impl Bystander {
    fn connect(endpoint: SocketAddr) -> Self {
        let socket =
            Socket::from(TcpStream::connect(endpoint).expect("the adapter is listening there"));
        // a refusal that never arrives is the hang this whole shape exists to
        // rule out, so a read that waits is a failure rather than a wait
        socket
            .set_read_timeout(Some(PATIENCE))
            .expect("a connected socket takes a read timeout");
        let reads = BufReader::new(socket.clone());
        Self { socket, reads }
    }

    /// send one framed message, with whatever headers were asked for
    fn send(&mut self, headers: &str, body: &str) {
        self.send_raw(&format!(
            "Content-Length: {}\r\n{headers}\r\n{body}",
            body.len()
        ));
    }

    /// send bytes that are not necessarily a DAP message at all
    fn send_raw(&mut self, text: &str) {
        self.socket
            .write_all(text.as_bytes())
            .expect("the adapter is reading the connection");
        self.socket.flush().expect("the adapter is reading it");
    }

    /// the next message of any kind
    fn next_message(&mut self) -> serde_json::Value {
        let reader = &mut self.reads;
        let mut length = None;
        loop {
            let mut line = String::new();
            let read = reader
                .read_line(&mut line)
                .unwrap_or_else(|error| panic!("the adapter said nothing back: {error}"));
            assert_ne!(
                read, 0,
                "the connection was closed without being told why it was refused"
            );
            let line = line.trim_end_matches(['\r', '\n']).to_string();
            if line.is_empty() {
                break;
            }
            if let Some(value) = line.strip_prefix("Content-Length: ") {
                length = Some(value.parse().expect("a length is a number"));
            }
        }

        let mut body = vec![0; length.expect("every DAP message carries its length")];
        reader
            .read_exact(&mut body)
            .expect("the adapter wrote as many bytes as it promised");
        serde_json::from_slice(&body).expect("what the adapter wrote is a DAP message")
    }

    /// the text of the next `output` event, whatever else arrives first
    fn told(&mut self) -> String {
        let message = self.next_message();
        assert_eq!(
            message["event"], "output",
            "an unsolicited message is an event, since a refused connection sent \
             nothing this adapter would answer: {message}"
        );
        message["body"]["output"]
            .as_str()
            .unwrap_or_else(|| panic!("an output event carries text: {message}"))
            .to_string()
    }

    /// require that the adapter hung up rather than holding the connection
    ///
    /// what is left to read does not matter; that the read **ends** does. a
    /// refused connection left open is a client that has been told no and is
    /// still waiting to be told something else
    fn hung_up(&mut self) {
        let mut rest = Vec::new();
        if let Err(error) = self.socket.read_to_end(&mut rest) {
            panic!("a refused connection is closed, not held open: {error}");
        }
    }
}

/// a program that runs long enough to be interrupted by a second connection
const WAITING: &str = "import sys\nx = 1\nsys.exit(0)\n";

/// a program that forks, so that there is a second session to be handed over
///
/// the parent waits on the child, so it does not end until the child has been
/// resumed — which is what makes the handover observable rather than a race
/// a program that forks, for the three tests about what a fork reaches
///
/// not itself `#[cfg(unix)]`, because two of the three **refuse at `launch`**
/// and never run it — a client that could not take a second session is turned
/// down before anything forks, which is exactly what those two are about. only
/// the one that waits for the child to arrive needs a platform that has one
const A_FORK: &str = r"import os
import signal

pid = os.fork()
if pid == 0:
    signal.alarm(120)
    os._exit(7)

_, status = os.waitpid(pid, 0)
assert os.waitstatus_to_exitcode(status) == 7, status
";

#[test]
fn debugging_a_forked_child_is_refused_when_the_client_could_not_take_one_up() {
    // a debugged fork **stops**, and DAP's only way to hand a second program to
    // a client is to ask it to start a second session. a client that cannot be
    // asked would leave the child held with nothing able to reach it — so this
    // is refused at `launch`, before anything has forked, which is the only
    // moment at which refusing costs nothing
    let fixture = Fixture::new("forker", A_FORK);
    let mut client = Client::start(Transport::Loopback);

    // deliberately without `supportsStartDebuggingRequest`, which is a *client*
    // capability and one of the two this adapter reads
    client.request("initialize", &serde_json::json!({ "adapterID": "bpd" }));
    let refused = client.request(
        "launch",
        &serde_json::json!({
            "program": fixture.path(),
            "python": interpreter(),
            "debugChildren": true,
        }),
    );
    assert_eq!(refused["success"], false, "{refused}");
    let said = refused["message"]
        .as_str()
        .unwrap_or_else(|| panic!("a refusal says why: {refused}"));
    assert!(
        said.contains("startDebugging"),
        "the refusal has to name what the client is missing, and said {said:?}"
    );
    assert!(
        said.contains("held"),
        "and what would happen to the child, and said {said:?}"
    );
    assert!(
        said.contains("take `debugChildren` out"),
        "and what to do instead, and said {said:?}"
    );

    client.request("disconnect", &serde_json::json!({}));
    client.finish();
}

#[test]
fn debugging_a_forked_child_is_refused_on_a_transport_a_second_session_cannot_reach() {
    // the same refusal for the other half of the same question. on stdio the
    // session `startDebugging` asks for would be another `bpd dap` process,
    // with an engine of its own that this debuggee is not in
    let fixture = Fixture::new("forker", A_FORK);
    let mut client = Client::start(Transport::Stdio);

    client.request(
        "initialize",
        &serde_json::json!({ "adapterID": "bpd", "supportsStartDebuggingRequest": true }),
    );
    let refused = client.request(
        "launch",
        &serde_json::json!({
            "program": fixture.path(),
            "python": interpreter(),
            "debugChildren": true,
        }),
    );
    assert_eq!(refused["success"], false, "{refused}");
    let said = refused["message"]
        .as_str()
        .unwrap_or_else(|| panic!("a refusal says why: {refused}"));
    assert!(
        said.contains("--listen"),
        "the refusal has to say what to run instead, and said {said:?}"
    );
    assert!(
        said.contains("engine of its own"),
        "and why this transport cannot carry it, and said {said:?}"
    );

    client.request("disconnect", &serde_json::json!({}));
    client.finish();
}

/// set what a child should take from its parent as it is now rather than as
/// it was launched: a breakpoint on the blank line `blank`, which bpd moves to
/// the next line and the policy follows it there, a rule per class, and a
/// catchpoint. the rules are what this answers with
#[cfg(unix)]
fn changed_since_the_launch(client: &mut Client, program: &str, blank: u32) -> serde_json::Value {
    client.request(
        "setBreakpoints",
        &serde_json::json!({
            "source": { "path": program },
            "breakpoints": [{ "line": blank }],
        }),
    );
    let rules = serde_json::json!([
        { "name": "KeyError", "raised": true, "uncaught": false, "libraries": false },
    ]);
    client.request(
        "bpd/setExceptionClasses",
        &serde_json::json!({ "classes": rules }),
    );
    client.request(
        "bpd/setCatchpoints",
        &serde_json::json!({ "catchpoints": [ { "id": 7, "event": "socket.connect" } ] }),
    );
    client.request(
        "bpd/setAttributeBreakpoints",
        &serde_json::json!({
            "breakpoints": [{ "path": program, "line": 1, "column": 5, "access": "write" }],
        }),
    );
    rules
}

/// the exception rules, catchpoints, attribute breakpoints and suspend
/// policies a child's configuration carries are the ones the parent holds now
/// rather than the ones it was launched with: those a request set since,
/// and the policy carried to the line its breakpoint moved to, which no
/// request named
#[cfg(unix)]
fn holds_what_its_parent_holds_now(
    configuration: &serde_json::Value,
    program: &str,
    blank: u32,
    rules: &serde_json::Value,
) {
    assert_eq!(configuration["exceptionClasses"], *rules, "{configuration}");
    let catchpoints: Vec<bpd_core::Catchpoint> =
        serde_json::from_value(configuration["catchpoints"].clone()).unwrap_or_else(|error| {
            panic!("the catchpoints are carried: {error}: {configuration}")
        });
    assert_eq!(
        catchpoints,
        [bpd_core::Catchpoint::on(7, "socket.connect")],
        "the set the parent holds now, which a request set after the launch: {configuration}"
    );
    assert_eq!(
        configuration["attributeBreakpoints"],
        serde_json::json!([{ "path": program, "line": 1, "column": 5, "access": "write" }]),
        "the set a request replaced since the launch: {configuration}"
    );
    let policies: Vec<(String, u64, String)> = configuration["suspendPolicies"]
        .as_array()
        .unwrap_or_else(|| panic!("the configuration carries the policies: {configuration}"))
        .iter()
        .map(|policy| {
            (
                policy["path"].as_str().unwrap_or_default().to_string(),
                policy["line"].as_u64().unwrap_or_default(),
                policy["suspend"].as_str().unwrap_or_default().to_string(),
            )
        })
        .collect();
    for line in [blank, blank + 1] {
        assert!(
            policies.contains(&(program.to_string(), u64::from(line), "none".to_string())),
            "line {line}'s policy reaches the child: {policies:?}"
        );
    }
}

#[cfg(unix)]
#[test]
fn a_forked_child_reaches_a_second_client_through_the_start_debugging_request() {
    // the whole of slice five in one conversation: the program forks, the child
    // opens a session of its own on the engine this adapter already holds, and
    // the adapter asks the client to start a second debug session for it. the
    // client obeys by opening a second connection to **this** adapter — which
    // is why the listener serves more than one
    let fixture = Fixture::new("forker", A_FORK);
    let mut client = Client::start(Transport::Loopback);

    client.request(
        "initialize",
        &serde_json::json!({ "adapterID": "bpd", "supportsStartDebuggingRequest": true }),
    );
    // a policy for the blank line above the fork, which holds nothing so the
    // parent runs on to the fork
    let program = fixture.path().display().to_string();
    let blank = line_of(A_FORK, "pid = os.fork()") - 1;
    client.request(
        "launch",
        &serde_json::json!({
            "program": fixture.path(),
            "python": interpreter(),
            "debugChildren": true,
            "suspendPolicies": [{ "path": program, "line": blank, "suspend": "none" }],
            "attributeBreakpoints": [
                { "path": program, "line": 1, "column": 5, "access": "read" },
            ],
        }),
    );
    client.event("initialized");
    let rules = changed_since_the_launch(&mut client, &program, blank);
    client.request("configurationDone", &serde_json::json!({}));

    let asked = client.reverse_request("startDebugging");
    assert_eq!(
        asked["arguments"]["request"], "attach",
        "the child is already running, so what the client is asked to start is \
         an attach: {asked}"
    );
    let configuration = asked["arguments"]["configuration"].clone();
    let session = configuration["bpdSession"]
        .as_str()
        .unwrap_or_else(|| panic!("the configuration names the session: {configuration}"));

    // the settings the parent's session was launched with come with it, which
    // is what makes a fork of a fork debugged too
    assert_eq!(configuration["debugChildren"], true, "{configuration}");
    holds_what_its_parent_holds_now(&configuration, &program, blank, &rules);

    // and it says how to reach **this** adapter. a client that started a fresh
    // one would start a fresh engine, which does not hold the child
    let connect = configuration["bpdConnect"].clone();
    let port = u16::try_from(
        connect["port"]
            .as_u64()
            .unwrap_or_else(|| panic!("the configuration names the port: {connect}")),
    )
    .expect("a port is sixteen bits");
    let token = connect["token"]
        .as_str()
        .unwrap_or_else(|| panic!("the configuration names the token: {connect}"))
        .to_string();
    let (endpoint, expected) = client.listening_at();
    assert_eq!(port, endpoint.port(), "{connect}");
    assert_eq!(token, expected, "one listener, one token: {connect}");

    // the client obeys, and what it gets is the child, held at the line that
    // forked with a session of its own
    let mut second = Bystander::connect(endpoint);
    second.send(
        &format!("X-Bpd-Token: {token}\r\n"),
        &format!(
            r#"{{"seq":1,"type":"request","command":"attach","arguments":{{"bpdSession":"{session}","program":"{}"}}}}"#,
            fixture.path().display()
        ),
    );
    let answered = second.next_message();
    assert_eq!(answered["command"], "attach", "{answered}");
    assert_eq!(
        answered["success"], true,
        "the session is already held and taking it up starts nothing: {answered}"
    );

    second.send(
        "",
        r#"{"seq":2,"type":"request","command":"configurationDone","arguments":{}}"#,
    );
    let stopped = loop {
        let message = second.next_message();
        if message["type"] == "event" && message["event"] == "stopped" {
            break message;
        }
    };
    let described = stopped["body"]["description"]
        .as_str()
        .unwrap_or_else(|| panic!("a stop says what it is: {stopped}"));
    assert!(
        described.contains("forked from"),
        "the child's first stop is its fork, and said {described:?}"
    );
    assert!(
        described.contains("run nothing of its own"),
        "and that nothing of it has run, and said {described:?}"
    );

    // letting the child go lets the parent finish, which is the proof that the
    // two connections really were driving one debuggee
    second.send(
        "",
        r#"{"seq":3,"type":"request","command":"continue","arguments":{"threadId":1}}"#,
    );
    let exited = client.event("exited");
    assert_eq!(exited["body"]["exitCode"], 0, "{exited}");
    a_child_the_client_took_up_is_one_line_each_way(&client.output(), session);

    client.request("disconnect", &serde_json::json!({}));
    client.finish();
}

/// what the parent's console says about a child a client was asked to take up:
/// one sentence that it is being taken up, and one that it joined
///
/// measured in the IDE before this, against `manage.py runserver`: two
/// paragraphs on every start and every reload of the server. the detail they
/// held is the docs' and a refusal's, and what the console needs is which child
/// and what is being done with it
fn a_child_the_client_took_up_is_one_line_each_way(console: &str, session: &str) {
    let about: Vec<&str> = console
        .lines()
        .filter(|line| line.contains("child"))
        .collect();
    let [reported, joined] = about[..] else {
        panic!("two lines about the child, the report and the join: {console}")
    };
    for line in [reported, joined] {
        // the report ends in its command, in parentheses, whose own text is
        // the program's
        let words = line.split(" (").next().expect("split yields at least one");
        assert!(
            !words.contains(". ") && !words.contains(": "),
            "one sentence, not a paragraph: {line}"
        );
    }
    assert!(
        reported.contains(bpd_core::parity::mark::TAKING_UP) && !reported.contains("not debugging"),
        "it still says the child is being taken up: {reported}"
    );
    assert!(
        // the console names a session by the handle the configuration carries,
        // which is the spelling the `attach` takes back
        joined.contains(&format!("session `{session}` joined")) && joined.contains("held"),
        "the join names the session and that it is held: {joined}"
    );
}

/// how long a second connection's request may wait on a first connection that
/// is waiting on a running program
///
/// one wait slice and the request's own work, with room for a loaded machine.
/// a second connection that waited for the first's wait to be done instead
/// waited seconds for each request, and longer than the client's patience on
/// linux
const SERVED_BESIDE_A_WAIT: Duration = Duration::from_secs(1);

#[cfg(unix)]
#[test]
fn a_held_child_is_answered_at_once_while_its_parent_waits_for_it() {
    // the parent sits in `waitpid` for the child it forked, so its connection
    // is waiting on a running program for as long as the child is held. that
    // wait is sliced so the engine is free between slices, and free has to
    // mean the other connection gets it: one that only ever found the engine
    // taken back by the next slice answered the child's `attach` in eight to
    // twenty three seconds on linux, measured, and the plugin's own client gave
    // up on it
    let fixture = Fixture::new("forker", A_FORK);
    let mut client = Client::start(Transport::Loopback);

    client.request(
        "initialize",
        &serde_json::json!({ "adapterID": "bpd", "supportsStartDebuggingRequest": true }),
    );
    client.request(
        "launch",
        &serde_json::json!({
            "program": fixture.path(),
            "python": interpreter(),
            "debugChildren": true,
        }),
    );
    client.event("initialized");
    client.request("configurationDone", &serde_json::json!({}));

    let asked = client.reverse_request("startDebugging");
    let configuration = asked["arguments"]["configuration"].clone();
    let session = configuration["bpdSession"]
        .as_str()
        .unwrap_or_else(|| panic!("the configuration names the session: {configuration}"));
    let (endpoint, token) = client.listening_at();

    let mut took = Vec::new();
    let mut second = Bystander::connect(endpoint);
    let asking = Instant::now();
    second.send(
        &format!("X-Bpd-Token: {token}\r\n"),
        &format!(
            r#"{{"seq":1,"type":"request","command":"attach","arguments":{{"bpdSession":"{session}","program":"{}"}}}}"#,
            fixture.path().display()
        ),
    );
    let answered = second.next_message();
    took.push(("attach".to_string(), asking.elapsed()));
    assert_eq!(answered["success"], true, "{answered}");

    let asking = Instant::now();
    second.send(
        "",
        r#"{"seq":2,"type":"request","command":"configurationDone","arguments":{}}"#,
    );
    loop {
        let message = second.next_message();
        if message["type"] == "event" && message["event"] == "stopped" {
            break;
        }
    }
    took.push(("the child's stop".to_string(), asking.elapsed()));

    // one after another, each sent once the last was answered, so every one of
    // them meets the parent's wait afresh
    for seq in 3..23 {
        let asking = Instant::now();
        second.send(
            "",
            &format!(r#"{{"seq":{seq},"type":"request","command":"threads","arguments":{{}}}}"#),
        );
        let answered = loop {
            let message = second.next_message();
            if message["type"] == "response" && message["request_seq"] == seq {
                break message;
            }
        };
        took.push((format!("threads {seq}"), asking.elapsed()));
        assert_eq!(answered["success"], true, "{answered}");
    }

    second.send(
        "",
        r#"{"seq":23,"type":"request","command":"continue","arguments":{"threadId":1}}"#,
    );
    let exited = client.event("exited");
    assert_eq!(exited["body"]["exitCode"], 0, "{exited}");
    client.request("disconnect", &serde_json::json!({}));
    client.finish();

    let slow: Vec<_> = took
        .iter()
        .filter(|(_, took)| *took > SERVED_BESIDE_A_WAIT)
        .collect();
    assert!(
        slow.is_empty(),
        "the child's connection waited on its parent's wait, past {SERVED_BESIDE_A_WAIT:?}: \
         {slow:?}, of {took:?}"
    );
}

/// one raw connection that presents this listener's token, and its `initialize`
///
/// enough to establish that a connection was **served** rather than turned away,
/// which is the whole of what a second one used to be denied
fn admitted(endpoint: SocketAddr, token: &str, seq: i64) -> (Bystander, serde_json::Value) {
    let mut connection = Bystander::connect(endpoint);
    connection.send(
        &format!("X-Bpd-Token: {token}\r\n"),
        &format!(
            r#"{{"seq":{seq},"type":"request","command":"initialize","arguments":{{"adapterID":"bpd"}}}}"#
        ),
    );
    let answered = connection.next_message();

    // and the invitation behind it, which every connection gets as soon as it
    // has been told the capabilities — this one has no program and is not going
    // to be given one, and it is still entitled to be asked for its
    // configuration. taken off the stream here so what a caller reads next is
    // the answer to what it sends next
    let invited = connection.next_message();
    assert_eq!(
        invited["event"], "initialized",
        "a served connection is asked for its configuration straight after \
         `initialize`, and got {invited}"
    );

    (connection, answered)
}

#[test]
fn a_second_client_that_presents_the_token_is_served_beside_the_first() {
    // this used to be refused: one listener meant one session, and a second
    // connection was told the adapter was busy. that was right then and is
    // wrong now — a debugged fork is a second session of the **same** debuggee,
    // and the `startDebugging` reverse request asks the client to open exactly
    // this connection. an adapter that refused it would be turning away the
    // thing it had just asked for
    let fixture = Fixture::new("shared", WAITING);
    let mut client = Client::start(Transport::Loopback);
    let (endpoint, token) = client.listening_at();

    client.request("initialize", &serde_json::json!({ "adapterID": "bpd" }));
    client.request(
        "launch",
        &serde_json::json!({ "program": fixture.path(), "python": interpreter() }),
    );
    client.event("initialized");

    let (mut second, answered) = admitted(endpoint, &token, 1);
    assert_eq!(
        answered["type"], "response",
        "a second connection is served, so what it gets is the answer to what it \
         sent: {answered}"
    );
    assert_eq!(answered["command"], "initialize", "{answered}");
    assert_eq!(answered["success"], true, "{answered}");

    // and it reached the **same** launcher, which is the point of it being a
    // second connection rather than a second adapter: this debuggee is already
    // launched, and a second program on it is refused by name
    // built with `serde_json` rather than written out, because a path goes in
    // it: on windows that is `\\?\C:\Users\…`, and every one of those
    // backslashes has to be escaped to be a json string at all. hand-written,
    // it reached the adapter as `invalid escape at line 1 column 74` and the
    // session failed for a reason that had nothing to do with what is under
    // test
    second.send(
        "",
        &serde_json::json!({
            "seq": 2,
            "type": "request",
            "command": "launch",
            "arguments": { "program": fixture.path() },
        })
        .to_string(),
    );
    let refused = second.next_message();
    assert_eq!(refused["success"], false, "{refused}");
    let said = refused["message"]
        .as_str()
        .unwrap_or_else(|| panic!("a refusal says why: {refused}"));
    assert!(
        said.contains("already has a program"),
        "the refusal has to say what stood in the way, and said {said:?}"
    );
    assert!(
        said.contains("startDebugging"),
        "and what a second connection is for, and said {said:?}"
    );

    // and the session that was already running is untouched by any of it
    client.request("configurationDone", &serde_json::json!({}));
    let exited = client.event("exited");
    assert_eq!(exited["body"]["exitCode"], 0);
    client.request("disconnect", &serde_json::json!({}));
    client.finish();
}

#[test]
fn a_connection_that_says_nothing_takes_no_slot_and_holds_nothing_up() {
    // the half of the old refusal that still matters. anything on this machine
    // can open a socket to a loopback port, and one that connects and then says
    // nothing must not be able to stop the session a `startDebugging` asked a
    // client to start — which it could if the wait for a token happened on the
    // thread that accepts
    let fixture = Fixture::new("silent", WAITING);
    let mut client = Client::start(Transport::Loopback);
    let (endpoint, token) = client.listening_at();

    client.request("initialize", &serde_json::json!({ "adapterID": "bpd" }));
    client.request(
        "launch",
        &serde_json::json!({ "program": fixture.path(), "python": interpreter() }),
    );
    client.event("initialized");

    // it says nothing at all, and is deliberately still connected below: this
    // is not about it eventually being dropped on its deadline, it is about it
    // not being in the way while it sits there
    let _silent = Bystander::connect(endpoint);

    let (_admitted, answered) = admitted(endpoint, &token, 1);
    assert_eq!(
        answered["command"], "initialize",
        "a connection that presented the token was answered while a silent one \
         was still open: {answered}"
    );
    assert_eq!(answered["success"], true, "{answered}");

    // and the session that was already running is untouched by both of them
    client.request("configurationDone", &serde_json::json!({}));
    let exited = client.event("exited");
    assert_eq!(exited["body"]["exitCode"], 0);
    client.request("disconnect", &serde_json::json!({}));
    client.finish();
}

#[test]
fn a_connection_with_no_token_or_the_wrong_one_is_refused_and_the_listener_waits_on() {
    // the token is the whole of what separates this adapter's client from any
    // other process that can reach loopback, and a DAP message runs the
    // debuggee's own code. so: refused, told why — and the listener carries on,
    // because a bad connection that could end the adapter or take its one slot
    // would let anything that reaches the port stop the session being started
    let listener = Listener::start();
    let endpoint = listener.endpoint;
    let initialize = r#"{"seq":1,"type":"request","command":"initialize"}"#;

    let mut nothing = Bystander::connect(endpoint);
    nothing.send("", initialize);
    let told = nothing.told();
    assert!(
        told.contains("x-bpd-token"),
        "the refusal has to name the header, and said {told:?}"
    );
    assert!(
        told.contains("--listen"),
        "and where the token comes from, and said {told:?}"
    );
    nothing.hung_up();

    let mut guessing = Bystander::connect(endpoint);
    guessing.send(
        &format!("X-Bpd-Token: {}\r\n", "f".repeat(listener.token.len())),
        initialize,
    );
    let told = guessing.told();
    assert!(
        told.contains("not this session's token"),
        "a wrong token is named as one, and said {told:?}"
    );
    assert!(
        !told.contains(&listener.token[..8]),
        "a refusal must not quote the token back at whoever is guessing: {told:?}"
    );
    guessing.hung_up();

    // and after both, the client that does present the token gets a session
    let fixture = Fixture::new("admitted", WAITING);
    let mut client = listener.client();
    client.request("initialize", &serde_json::json!({ "adapterID": "bpd" }));
    client.request(
        "launch",
        &serde_json::json!({ "program": fixture.path(), "python": interpreter() }),
    );
    client.event("initialized");
    client.request("configurationDone", &serde_json::json!({}));
    let exited = client.event("exited");
    assert_eq!(
        exited["body"]["exitCode"], 0,
        "two refused connections left the listener able to serve a real one"
    );
    client.request("disconnect", &serde_json::json!({}));
    client.finish();
}

#[test]
fn a_port_that_cannot_be_bound_names_the_port_and_what_to_do_instead() {
    // the flag's value is really used, and a listener that could not start says
    // so rather than exiting with nothing on either stream
    let taken = std::net::TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
        .expect("loopback binds an arbitrary port");
    let port = taken
        .local_addr()
        .expect("a bound listener has an address")
        .port();

    let refused = Command::new(BPD)
        .args(["dap", "--listen", &port.to_string()])
        .stdin(Stdio::null())
        .output()
        .expect("the binary was built by the same cargo invocation as this test");

    assert!(
        !refused.status.success(),
        "the adapter reported success on a port it never bound"
    );
    assert!(
        refused.stdout.is_empty(),
        "nothing announces an endpoint that does not exist, and it said {:?}",
        String::from_utf8_lossy(&refused.stdout)
    );

    let said = String::from_utf8_lossy(&refused.stderr);
    assert!(said.contains(&port.to_string()), "said {said}");
    assert!(
        said.contains("--listen 0"),
        "the refusal has to say what to do instead, and said {said}"
    );
}

#[test]
fn there_is_no_way_to_ask_this_adapter_to_listen_anywhere_but_loopback() {
    // the security decision, as the command line: `--listen` takes a **port**,
    // so a wildcard bind is not expressible rather than merely defaulted away
    // from. reaching this port is running code as whoever started bpd, and an
    // address that could be widened is one that eventually is
    for address in ["0.0.0.0:5678", "0.0.0.0", "::", "127.0.0.1:5678"] {
        let refused = Command::new(BPD)
            .args(["dap", "--listen", address])
            .stdin(Stdio::null())
            .output()
            .expect("the binary was built by the same cargo invocation as this test");

        assert!(
            !refused.status.success(),
            "`--listen {address}` was accepted, so there is an address to widen"
        );
        assert!(
            refused.stdout.is_empty(),
            "`--listen {address}` announced an endpoint: {:?}",
            String::from_utf8_lossy(&refused.stdout)
        );
    }

    // and no flag alongside it offers one either
    let help = Command::new(BPD)
        .args(["dap", "--help"])
        .output()
        .expect("the binary was built by the same cargo invocation as this test");
    let said = String::from_utf8_lossy(&help.stdout);
    assert!(
        said.contains("127.0.0.1"),
        "`bpd dap --help` has to say where it listens, and said {said}"
    );
    for widening in ["--host", "--address", "--bind"] {
        assert!(
            !said.contains(widening),
            "`{widening}` would be a way to widen the address, and it is offered: {said}"
        );
    }
}

#[test]
fn a_request_shaped_like_a_browser_fetch_is_refused_before_anything_in_it_is_read() {
    // this is the sharp edge the token is for, and it is why loopback is not a
    // trust boundary. a page can POST to 127.0.0.1 with `text/plain` and no
    // preflight, and this framing is HTTP shaped enough that a request line
    // with a colon in its path parses as an ordinary header — so the body that
    // follows would be a whole DAP message. a DAP message runs the debuggee's
    // own code. what a page cannot do is obtain this session's token, because
    // the same origin policy stops it reading anything back
    let listener = Listener::start();
    let mut page = Bystander::connect(listener.endpoint);

    let body = r#"{"seq":1,"type":"request","command":"evaluate","arguments":{"expression":"1"}}"#;
    page.send_raw(&format!(
        "POST /a:b HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: https://example.invalid\r\n\
         Content-Type: text/plain;charset=UTF-8\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    ));

    let told = page.told();
    assert!(
        told.contains("x-bpd-token"),
        "the request was answered rather than refused, and said {told:?}"
    );
    page.hung_up();
}

#[test]
fn a_connection_that_presents_nothing_is_dropped_rather_than_holding_the_listener() {
    // the one thing a token cannot stop on its own: a process that connects and
    // then says nothing. left alone it would hold the slot for as long as it
    // liked, and the client the person is waiting for would never be reached.
    // so there is a deadline on presenting one, and when it passes the listener
    // goes back to waiting rather than staying stuck on it
    let listener = Listener::start();
    let silent = TcpStream::connect(listener.endpoint).expect("the adapter is listening there");

    // this one connects after, so it cannot be admitted until the silent one is
    // let go of
    let fixture = Fixture::new("after_a_silence", WAITING);
    let mut client = listener.client();
    client.request("initialize", &serde_json::json!({ "adapterID": "bpd" }));
    client.request(
        "launch",
        &serde_json::json!({ "program": fixture.path(), "python": interpreter() }),
    );
    client.event("initialized");
    client.request("configurationDone", &serde_json::json!({}));
    let exited = client.event("exited");
    assert_eq!(
        exited["body"]["exitCode"], 0,
        "a connection that never presented a token stopped the session that did"
    );

    client.request("disconnect", &serde_json::json!({}));
    client.finish();
    drop(silent);
}

fn a_refused_launch_ends_the_session_instead_of_leaving_it_open(transport: Transport) {
    // the failure this is written against, measured before it was fixed: bpd
    // answered the refusal and then sat on the connection. no `terminated`, no
    // `exited`, the socket open twenty seconds later — so a client that does
    // not tear a failed launch down itself has a live debug session over a
    // program that was never started, which presents as an IDE hanging with no
    // message at all
    //
    // every other exit from this adapter sends `terminated`. the refused launch
    // was the one that did not, and it is the one where the client has least
    // else to go on
    let mut client = Client::start(transport);

    client.request("initialize", &serde_json::json!({ "adapterID": "bpd" }));
    let refused = client.request(
        "launch",
        &serde_json::json!({
            "program": "/tmp/a-program-that-is-never-reached.py",
            "python": "/nonexistent/python",
        }),
    );

    // the error response still goes out, and goes out first. it carries the
    // only account of why, and a bare `terminated` would be a session that
    // ended for no stated reason — the same failure one layer along
    assert_eq!(
        refused["success"], false,
        "an interpreter that is not there cannot be launched: {refused}"
    );
    let said = refused["message"]
        .as_str()
        .or_else(|| refused["body"]["error"]["format"].as_str())
        .unwrap_or_default();
    assert!(
        said.contains("/nonexistent/python"),
        "the refusal names what it could not run: {refused}"
    );

    // and then the session is over, said in the word DAP has for it
    let ended = client.event("terminated");
    assert_eq!(ended["event"], "terminated");

    // `terminated` and not `exited`: no process was ever started, so there is
    // no exit code to report and reporting one would be inventing it
    assert!(
        !client.seen_event("exited"),
        "nothing ran, so there is no exit status to give: {:#?}",
        client.seen
    );

    // and bpd goes away without being asked to. under `by run` bpd *is*
    // `$PYTHON`, so an adapter that lingers is a whole run that lingers — the
    // client is never sent `disconnect` here, which is the point
    assert!(
        client.exits_on_its_own(),
        "a session that never began has nothing left to wait for, and this one \
         was still running"
    );
}

/// a program that is held, and whose end is this connection's
///
/// one bpd leaves held would never end by itself, so it ends itself long after
/// the test has given up on it
const HELD_WHEN_BPD_DIES: &str = r#"import os, socket, sys, threading, time

def give_up():
    time.sleep(180)
    os._exit(9)

threading.Thread(target=give_up, daemon=True).start()
alive = socket.create_connection(("127.0.0.1", int(sys.argv[1])))
if sys.argv[2].startswith("a stderr nobody reads"):
    reads, writes = os.pipe()
    os.set_blocking(writes, False)
    try:
        while True:
            os.write(writes, b"x" * 512)
    except BlockingIOError:
        pass
    os.set_blocking(writes, True)
    os.dup2(writes, 2)
if sys.argv[2] == "a lock of the c library's":
    import ctypes
    c = ctypes.CDLL(None)
    c.fopen.restype = ctypes.c_void_p
    c.flockfile.argtypes = [ctypes.c_void_p]
    c.flockfile(c.fopen(os.fsencode(os.devnull), b"w"))
if sys.argv[2] == "a stderr nobody reads and no thread to be had":
    import resource
    resource.setrlimit(resource.RLIMIT_NPROC, (1, 1))

def hold():
    # `threading` says the main thread has ended once it waits for this one
    while sys.argv[2] == "its main thread ended" and threading.main_thread().is_alive():
        time.sleep(0.005)
    held = True  # held

if sys.argv[2] == "its main thread ended":
    threading.Thread(target=hold).start()
else:
    hold()
"#;

/// a bpd that is killed has no chance to say anything, so it is the program's
/// own agent that ends it. what it was launched with goes with bpd: the other
/// end of its stderr is bpd's
fn a_program_held_when_bpd_is_killed_ends(with: &str) {
    let fixture = Fixture::new("held_when_bpd_dies", HELD_WHEN_BPD_DIES);
    let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .expect("a loopback port can be listened on");
    let port = listener
        .local_addr()
        .expect("a listener has an address")
        .port();

    let mut client = Client::start(Transport::Stdio);
    client.request("initialize", &serde_json::json!({}));
    client.request(
        "launch",
        &serde_json::json!({
            "program": fixture.path(),
            "python": interpreter(),
            "args": [port.to_string(), with],
        }),
    );
    client.event("initialized");
    client.request(
        "setBreakpoints",
        &serde_json::json!({
            "source": { "path": fixture.path() },
            "breakpoints": [{ "line": line_of(HELD_WHEN_BPD_DIES, "# held") }],
        }),
    );
    client.request("configurationDone", &serde_json::json!({}));
    client.event("stopped");
    let (mut alive, _) = listener
        .accept()
        .expect("the program connected before it was held");

    client.finished.store(true, Ordering::Relaxed);
    end(&client.adapter);

    alive
        .set_read_timeout(Some(PATIENCE))
        .expect("a connected socket takes a read timeout");
    match alive.read(&mut [0]) {
        Ok(0) => {}
        // a process that is ended rather than closing its sockets resets them on
        // windows
        Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => {}
        other => panic!(
            "with {with}, the program is still there {PATIENCE:?} after bpd was killed: {other:?}"
        ),
    }
}

#[test]
fn a_program_held_when_bpd_is_killed_ends_though_it_cannot_say_why() {
    a_program_held_when_bpd_is_killed_ends("the stderr bpd gave it");
}

#[cfg(unix)]
#[test]
fn a_program_held_when_bpd_is_killed_ends_though_nobody_reads_its_stderr() {
    a_program_held_when_bpd_is_killed_ends("a stderr nobody reads");
}

/// a thread the agent cannot start is one it cannot leave a write on
///
/// linux only, because the limit is on processes on macos, and it says nothing to root
#[cfg(target_os = "linux")]
#[test]
fn a_program_held_when_bpd_is_killed_ends_though_it_can_start_no_thread_to_say_why() {
    a_program_held_when_bpd_is_killed_ends("a stderr nobody reads and no thread to be had");
}

/// `exit` flushes the streams of the c library, and glibc's waits for one that is locked
///
/// linux only, because macos's does not wait and this would pass there with `exit`
#[cfg(target_os = "linux")]
#[test]
fn a_program_held_when_bpd_is_killed_ends_though_it_has_a_stream_of_cs_locked() {
    a_program_held_when_bpd_is_killed_ends("a lock of the c library's");
}

/// the interpreter waits for the program's other threads, and one of them is held
#[test]
fn a_program_held_when_bpd_is_killed_ends_though_its_main_thread_has_ended() {
    a_program_held_when_bpd_is_killed_ends("its main thread ended");
}
