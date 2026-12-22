//! an agent joined to the session an editor is running, against a real `bpd dap`
//!
//! two clients of one process: a DAP client that launches a program over the
//! `--listen` socket the way an IDE does, and MCP clients that connect to the
//! same port with the same token. every scenario drives a real interpreter and
//! looks from **both** sides, because what is under test is that the two do not
//! come to disagree

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpStream};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use bpd_test::debuggee::{Fixture, line_of};

const BPD: &str = env!("CARGO_BIN_EXE_bpd");

/// how long anything here is waited for before it is a hang
const PATIENCE: Duration = Duration::from_mins(1);

/// a function called twice, so that a breakpoint in it is hit again
const PROGRAM: &str = r#"def work(n):
    total = n + 1
    doubled = total * 2
    print("worked", doubled, flush=True)
    return doubled


a = work(1)
b = work(2)
print("done", a, b, flush=True)
raise SystemExit(3)
"#;

/// a program that runs until it is told not to
const RUNNING: &str = r#"import os, time

n = 0
while not os.path.exists(os.path.join(os.path.dirname(__file__), "go")):
    n += 1
    time.sleep(0.005)
"#;

/// a program that says so when it is asked to end, and ends the way it chose
const TIDY: &str = r#"import os, signal, sys, time


def tidy(*_):
    print("tidied up", flush=True)
    sys.exit(4)


signal.signal(signal.SIGTERM, tidy)
here = os.path.dirname(__file__)
n = 0
while not os.path.exists(os.path.join(here, "go")):
    n += 1
    time.sleep(0.005)
"#;

/// every tool a joined connection may not use
const EXPECTED_WITHHELD: [&str; 11] = [
    "launch",
    "attach",
    "detach",
    "terminate",
    "set_breakpoints",
    "set_exception_breakpoints",
    "set_catchpoints",
    "set_data_breakpoints",
    "debug_children",
    "just_my_code",
    "watch_recompositions",
];

/// an expression that takes far longer than anybody at an IDE waits
const SLOW: &str = "__import__('threading').Event().wait(45)";

/// what the IDE is answered within while an agent's expression runs
///
/// an answer is tens of milliseconds away on an idle machine. what is being
/// told apart is that and [`SLOW`], on a machine that is doing other things
const PROMPT: Duration = Duration::from_secs(20);

// ---- the two of them on one session ------------------------------------

#[test]
fn an_agent_steps_the_session_an_editor_opened_and_the_editor_is_told() {
    let fixture = Fixture::new("joined", PROGRAM);
    let line = line_of(PROGRAM, "doubled = total * 2");
    let mut ide = Ide::start();
    ide.debug(&fixture, &[line]);
    let stopped = ide.event("stopped");
    let thread = stopped["body"]["threadId"].clone();

    let mut agent = ide.agent();
    let sessions = agent.call("sessions", &serde_json::json!({}));
    let handle = sessions["sessions"][0]["session"]
        .as_str()
        .unwrap_or_else(|| panic!("a session is listed with its handle: {sessions}"))
        .to_string();
    agent.session = Some(handle);

    // the stop the person's breakpoint made is the agent's to be told of
    let found = agent.call("wait", &serde_json::json!({ "deadline_ms": 30_000 }));
    assert_eq!(found["outcome"], "stopped", "{found}");
    assert_eq!(found["frames"][0]["line"], line, "{found}");

    let stepped = agent.call("step_over", &serde_json::json!({ "deadline_ms": 30_000 }));
    assert_eq!(stepped["outcome"], "stopped", "{stepped}");
    assert_eq!(stepped["frames"][0]["line"], line + 1, "{stepped}");

    // the editor hears that the thread it showed as stopped ran, and then where
    // it stopped, without having asked for either
    let continued = ide.event("continued");
    assert_eq!(continued["body"]["threadId"], thread, "{continued}");
    let stopped = ide.event("stopped");
    assert_eq!(stopped["body"]["reason"], "step", "{stopped}");
    assert_eq!(stopped["body"]["threadId"], thread, "{stopped}");
    assert_eq!(ide.line_of(&thread), line + 1);

    // on to the breakpoint the IDE set, and then to the end
    let again = agent.call("continue_", &serde_json::json!({ "deadline_ms": 30_000 }));
    assert_eq!(again["outcome"], "stopped", "{again}");
    assert_eq!(again["frames"][0]["line"], line, "{again}");
    assert!(
        again["output"].to_string().contains("worked 4"),
        "what the program wrote rides the answer: {again}"
    );
    ide.event("continued");
    assert_eq!(ide.event("stopped")["body"]["reason"], "breakpoint");

    let over = agent.call("continue_", &serde_json::json!({ "deadline_ms": 30_000 }));
    assert_eq!(over["outcome"], "exited", "{over}");
    assert_eq!(over["exit_code"], 3, "{over}");
    assert_eq!(ide.event("exited")["body"]["exitCode"], 3);
    ide.event("terminated");
    let printed = ide.printed();
    for said in ["worked 4", "worked 6", "done 4 6"] {
        assert!(printed.contains(said), "the IDE has it too: {printed}");
    }
    // and an end is answered however often it is asked about
    let still = agent.call("wait", &serde_json::json!({ "deadline_ms": 1000 }));
    assert_eq!(still["outcome"], "exited", "{still}");
    ide.disconnect();
}

#[test]
fn a_step_the_editor_makes_answers_an_agents_wait_and_is_not_said_back_to_it() {
    let fixture = Fixture::new("joined", PROGRAM);
    let line = line_of(PROGRAM, "doubled = total * 2");
    let mut ide = Ide::start();
    ide.debug(&fixture, &[line]);
    let thread = ide.event("stopped")["body"]["threadId"].clone();

    let mut agent = ide.agent();
    agent.find_the_session();
    agent.call("wait", &serde_json::json!({ "deadline_ms": 30_000 }));

    // two calls in flight, on two connections: one waiting for the program and
    // one asking about it
    let waiting = agent.send_call("wait", &serde_json::json!({ "deadline_ms": 30_000 }));
    let mut beside = ide.agent();
    beside.session.clone_from(&agent.session);
    let asking = Instant::now();
    let stack = beside.call("stack", &serde_json::json!({}));
    assert_eq!(stack["frames"][0]["line"], line, "{stack}");
    assert!(
        asking.elapsed() < Duration::from_secs(10),
        "a call beside a wait was held up by it: {:?}",
        asking.elapsed()
    );

    ide.request("next", &serde_json::json!({ "threadId": thread }));
    let stopped = ide.event("stopped");
    assert_eq!(stopped["body"]["reason"], "step", "{stopped}");
    assert!(
        !ide.seen
            .iter()
            .any(|message| message["event"] == "continued"),
        "the IDE's own step was said back to it as somebody else's: {:#?}",
        ide.seen
    );

    let answered = Agent::worked("wait", &agent.answer_to(waiting));
    assert_eq!(answered["outcome"], "stopped", "{answered}");
    assert_eq!(answered["frames"][0]["line"], line + 1, "{answered}");
    ide.disconnect();
}

#[test]
fn what_an_agent_does_to_a_held_stop_is_shown_where_the_editor_shows_the_stop() {
    let fixture = Fixture::new("joined", PROGRAM);
    let line = line_of(PROGRAM, "doubled = total * 2");
    let mut ide = Ide::start();
    ide.debug(&fixture, &[line]);
    let thread = ide.event("stopped")["body"]["threadId"].clone();
    let mut agent = ide.agent();
    agent.find_the_session();

    // a write: the values the IDE has read are stale
    agent.call(
        "set_variable",
        &serde_json::json!({ "scope": "local", "name": "total", "value": "10" }),
    );
    let stale = ide.event("invalidated");
    assert_eq!(
        stale["body"]["areas"],
        serde_json::json!(["variables"]),
        "{stale}"
    );
    assert_eq!(stale["body"]["threadId"], thread, "{stale}");

    // a move: the IDE's highlighted line is not where the frame is
    let back = line - 1;
    agent.call("set_next_statement", &serde_json::json!({ "line": back }));
    let moved = ide.event("stopped");
    assert_eq!(moved["body"]["reason"], "goto", "{moved}");
    assert_eq!(ide.line_of(&thread), back);

    // and the rest of the program, held
    agent.call("stop_the_world", &serde_json::json!({}));
    let world = ide.event("stopped");
    assert_eq!(world["body"]["allThreadsStopped"], true, "{world}");
    assert_eq!(world["body"]["threadId"], thread, "{world}");
    ide.disconnect();
}

#[test]
fn what_a_script_of_an_agents_runs_past_is_said_in_the_editor_as_well() {
    let fixture = Fixture::new("joined", PROGRAM);
    let line = line_of(PROGRAM, "doubled = total * 2");
    let mut ide = Ide::start();
    // a client that does not say it reads `invalidated`, which is then not sent
    ide.request("initialize", &serde_json::json!({ "adapterID": "bpd" }));
    ide.launch(&fixture, &[line]);
    let thread = ide.event("stopped")["body"]["threadId"].clone();
    ide.request(
        "setBreakpoints",
        &serde_json::json!({
            "source": { "path": fixture.path() },
            "breakpoints": [{ "line": line, "logMessage": "total is {total}" }],
        }),
    );

    let mut agent = ide.agent();
    agent.find_the_session();
    // the logpoint is hit while this script holds the engine, so the record is
    // read by the agent's call and by no wait of the IDE's
    let last = line_of(PROGRAM, "print(\"done\"");
    let ran = agent.call(
        "run_script",
        &serde_json::json!({
            "steps": [{ "step": "run_to", "file": fixture.path(), "line": last }],
            "budget": { "steps": 5, "wall_ms": 30_000, "bytes": 65_536 },
        }),
    );
    assert_eq!(ran["outcome"]["outcome"], "ran", "{ran}");
    assert!(
        ran["logged"].to_string().contains("total is 3"),
        "the answer carries the record: {ran}"
    );

    ide.event("continued");
    ide.event("stopped");
    assert_eq!(ide.line_of(&thread), last);
    let printed = ide.printed();
    assert_eq!(
        printed.matches("total is 3").count(),
        1,
        "and the IDE's console has it, once: {printed}"
    );

    // the script's stop was the script's answer, so a wait looks past it
    let nothing_new = agent.call("wait", &serde_json::json!({ "deadline_ms": 200 }));
    assert_eq!(nothing_new["outcome"], "timed_out", "{nothing_new}");

    agent.call(
        "set_variable",
        &serde_json::json!({ "scope": "local", "name": "a", "value": "0" }),
    );
    let looked = agent.call("wait", &serde_json::json!({ "deadline_ms": 200 }));
    assert_eq!(looked["outcome"], "timed_out", "{looked}");
    ide.request("threads", &serde_json::json!({}));
    assert!(
        !ide.seen
            .iter()
            .any(|message| message["event"] == "invalidated"),
        "{:#?}",
        ide.seen
    );
    ide.disconnect();
}

#[test]
fn a_breakpoint_an_agents_reload_rebinds_is_said_to_the_editor_that_set_it() {
    const HELPER: &str = "def step(n):\n    n += 1\n    return n\n";
    const CALLS: &str = "import helper\n\nn = helper.step(1)\nm = helper.step(n)\n";
    let fixture = Fixture::new("joined", CALLS);
    let helper = fixture.sibling("helper", HELPER);
    let held = line_of(CALLS, "m = helper.step(n)");
    let mut ide = Ide::start();
    ide.debug(&fixture, &[held]);
    ide.event("stopped");
    let set = ide.request(
        "setBreakpoints",
        &serde_json::json!({
            "source": { "path": helper }, "breakpoints": [{ "line": 3 }],
        }),
    );
    let breakpoint = set["body"]["breakpoints"][0]["id"].clone();
    assert!(breakpoint.is_number(), "{set}");

    std::fs::write(
        &helper,
        HELPER.replace("n += 1\n", "n += 10\n    # moved down\n"),
    )
    .expect("the module is ours");
    let mut agent = ide.agent();
    agent.find_the_session();
    let replaced = agent.call("replace_code", &serde_json::json!({ "file": helper }));
    assert!(
        replaced["rebound"]
            .as_array()
            .is_some_and(|all| !all.is_empty()),
        "the line it was on is a comment now, so it is bound to another: {replaced}"
    );

    let changed = ide.event("breakpoint");
    assert_eq!(changed["body"]["reason"], "changed", "{changed}");
    assert_eq!(changed["body"]["breakpoint"]["id"], breakpoint, "{changed}");
    ide.disconnect();
}

#[test]
fn a_program_an_agent_pauses_is_paused_in_the_editor_too() {
    let fixture = Fixture::new("joined", RUNNING);
    let mut ide = Ide::start();
    ide.debug(&fixture, &[]);
    let mut agent = ide.agent();
    agent.find_the_session();

    // nothing is held, which is said as what it is rather than as a stop
    let running = agent.call("wait", &serde_json::json!({ "deadline_ms": 100 }));
    assert_eq!(running["outcome"], "timed_out", "{running}");

    let paused = agent.call("pause", &serde_json::json!({ "deadline_ms": 30_000 }));
    assert_eq!(paused["outcome"], "stopped", "{paused}");
    assert_eq!(ide.event("stopped")["body"]["reason"], "pause");
    ide.disconnect();
}

#[test]
fn a_wait_nothing_is_reading_the_program_for_says_it_cannot_tell() {
    let fixture = Fixture::new("joined", RUNNING);
    let line = line_of(RUNNING, "time.sleep(0.005)");
    let mut ide = Ide::start();
    ide.debug(&fixture, &[line]);
    let thread = ide.event("stopped")["body"]["threadId"].clone();
    let stack = ide.request("stackTrace", &serde_json::json!({ "threadId": thread }));
    let frame = stack["body"]["stackFrames"][0]["id"].clone();
    let mut agent = ide.agent();
    agent.find_the_session();
    agent.call("wait", &serde_json::json!({ "deadline_ms": 30_000 }));

    // an expression of the person's that outlasts the deadline and the grace
    let waiting = agent.send_call("wait", &serde_json::json!({ "deadline_ms": 1000 }));
    std::thread::sleep(Duration::from_millis(300));
    let asking = std::thread::spawn(move || {
        ide.request(
            "evaluate",
            &serde_json::json!({ "frameId": frame, "expression": "time.sleep(6)" }),
        );
        ide
    });
    let answered = agent.answer_to(waiting);
    assert_eq!(answered["result"]["isError"], true, "{answered}");
    assert!(
        Agent::text(&answered).contains("cannot say what the program is doing"),
        "{answered}"
    );

    // and once the adapter is back, so is the answer
    let ide = asking.join().expect("the expression is evaluated");
    let back = agent.call("wait", &serde_json::json!({ "deadline_ms": 100 }));
    assert_eq!(back["outcome"], "timed_out", "{back}");
    ide.disconnect();
}

#[test]
fn an_agent_that_hangs_up_abandons_its_wait_and_ends_nothing() {
    let fixture = Fixture::new("joined", RUNNING);
    let line = line_of(RUNNING, "n += 1");
    let mut ide = Ide::start();
    ide.debug(&fixture, &[line]);
    ide.event("stopped");

    let mut agent = ide.agent();
    agent.find_the_session();
    agent.call("wait", &serde_json::json!({ "deadline_ms": 30_000 }));
    let session = agent.session.clone();
    // the breakpoint goes, so that the program runs once it is let go
    ide.breakpoints(&fixture, &[]);
    agent.send_call("continue_", &serde_json::json!({ "deadline_ms": 600_000 }));
    ide.event("continued");

    // half closed, so that what it is answered with can still be read
    let hung_up = Instant::now();
    agent
        .socket
        .shutdown(Shutdown::Write)
        .expect("the connection is open");
    let abandoned = agent.next_message();
    assert_eq!(abandoned["result"]["isError"], true, "{abandoned}");
    assert!(
        hung_up.elapsed() < Duration::from_secs(10),
        "a wait went on for {:?} after its client had gone",
        hung_up.elapsed()
    );

    // the program runs on, and the next stop is there for the next connection
    let mut next = ide.agent();
    next.session = session;
    ide.breakpoints(&fixture, &[line]);
    ide.event("stopped");
    let found = next.call("wait", &serde_json::json!({ "deadline_ms": 30_000 }));
    assert_eq!(found["outcome"], "stopped", "{found}");
    ide.disconnect();
}

#[test]
fn the_editor_ending_the_session_answers_the_call_that_was_waiting_on_it() {
    let fixture = Fixture::new("joined", RUNNING);
    let mut ide = Ide::start();
    ide.debug(&fixture, &[]);
    let mut agent = ide.agent();
    agent.find_the_session();
    let waiting = agent.send_call("wait", &serde_json::json!({ "deadline_ms": 600_000 }));

    ide.disconnect();
    // either is true, and which depends on whether the adapter read the exit
    // before it went: that the program ended, or that the session did
    let answered = agent.answer_to(waiting);
    let text = Agent::text(&answered);
    assert!(
        text.contains("exited") || text.contains("the DAP client on"),
        "{answered}"
    );
    let mut rest = Vec::new();
    agent
        .reads
        .read_to_end(&mut rest)
        .expect("the connection closes with the session rather than being held");
}

#[cfg(unix)]
#[test]
fn the_editor_letting_the_program_run_on_ends_what_joined_its_session() {
    let fixture = Fixture::new("joined", RUNNING);
    let mut ide = Ide::start();
    ide.debug(&fixture, &[]);
    let mut agent = ide.agent();
    agent.find_the_session();
    let waiting = agent.send_call("wait", &serde_json::json!({ "deadline_ms": 600_000 }));
    let mut other = ide.agent();
    other.session.clone_from(&agent.session);

    ide.request(
        "disconnect",
        &serde_json::json!({ "terminateDebuggee": false }),
    );
    let answered = agent.answer_to(waiting);
    assert_eq!(answered["result"]["isError"], true, "{answered}");
    assert!(
        Agent::text(&answered).contains("nothing is reading what its program does"),
        "{answered}"
    );
    let refused = other.failure("pause", &serde_json::json!({ "deadline_ms": 600_000 }));
    assert!(refused.contains("has gone"), "{refused}");

    // the program is still running, which is what the answers above are about
    let adapter = ide.adapter.as_mut().expect("the first client's adapter");
    assert!(
        adapter
            .try_wait()
            .expect("the adapter is a real child")
            .is_none(),
        "the program ended, so nothing above was about one that runs on"
    );
    std::fs::write(fixture.directory().join("go"), "").expect("the fixture is writable");
    let mut adapter = ide.adapter.take().expect("the first client's adapter");
    assert!(ended(&mut adapter).success());
}

// ---- an agent that does not get in the person's way ------------------------

#[test]
fn every_stop_an_agent_makes_reaches_an_editor_that_is_asking_about_the_last() {
    const STEPS: usize = 60;
    let program = format!(
        "def f():\n    x = 0\n{}    return x\n\n\nf()\n",
        "    x += 1\n".repeat(STEPS + 10)
    );
    let fixture = Fixture::new("joined", &program);
    let mut ide = Ide::start();
    ide.debug(&fixture, &[2]);
    let thread = ide.event("stopped")["body"]["threadId"].clone();
    let mut agent = ide.agent();
    agent.find_the_session();
    agent.call("wait", &serde_json::json!({ "deadline_ms": 30_000 }));

    let stepping = std::thread::spawn(move || {
        for _ in 0..STEPS {
            let stepped = agent.call("step_over", &serde_json::json!({ "deadline_ms": 30_000 }));
            assert_eq!(stepped["outcome"], "stopped", "{stepped}");
        }
    });
    // what an IDE does at a stop, over and over: the requests and the steps
    // interleave every way there is
    while !stepping.is_finished() {
        ide.request("threads", &serde_json::json!({}));
        ide.request("threads", &serde_json::json!({ "threadId": thread }));
    }
    stepping.join().expect("every step landed");
    ide.request("threads", &serde_json::json!({}));
    let count = |event: &str| {
        ide.seen
            .iter()
            .filter(|message| message["event"] == event)
            .count()
    };
    assert_eq!(
        (count("continued"), count("stopped")),
        (STEPS, STEPS + 1),
        "each step is one run and one stop, and none of them was the IDE's"
    );
    ide.disconnect();
}

#[test]
fn a_client_that_reads_nothing_does_not_keep_the_adapter() {
    let fixture = Fixture::new("joined", RUNNING);
    let mut ide = Ide::start();
    ide.debug(&fixture, &[]);
    let mut agent = ide.agent();
    // answers enough to fill whatever the two sockets hold between them, so
    // that the thread writing them is blocked in the middle of one
    for _ in 0..100 {
        agent.send("tools/list", &serde_json::json!({}));
    }
    let mut first = [0; 1];
    agent
        .socket
        .peek(&mut first)
        .expect("the first answer has started to arrive");
    std::thread::sleep(Duration::from_secs(1));
    ide.disconnect();
    drop(agent);
}

/// a program held at a line of its loop, and what an agent has under way there
fn held_with(tool: &str, arguments: &serde_json::Value) -> (Fixture, Ide, Agent, u64) {
    let fixture = Fixture::new("joined", TIDY);
    let mut ide = Ide::start();
    ide.debug(&fixture, &[line_of(TIDY, "n += 1")]);
    ide.event("stopped");
    ide.breakpoints(&fixture, &[]);
    let mut agent = ide.agent();
    agent.find_the_session();
    let mut arguments = arguments.clone();
    if tool == "run_script" {
        arguments["steps"][0]["file"] = fixture.path().display().to_string().into();
    }
    let sent = agent.send_call(tool, &arguments);
    // long enough for it to be under way, which nothing says from outside
    std::thread::sleep(Duration::from_secs(1));
    (fixture, ide, agent, sent)
}

/// a script that waits for something that never happens
fn never(condition: &str) -> serde_json::Value {
    serde_json::json!({
        "steps": [{ "step": "run_to", "line": line_of(TIDY, "n += 1"), "condition": condition }],
        "budget": { "steps": 5, "wall_ms": 45_000, "bytes": 65536 },
    })
}

/// the person presses Stop, and the program ends the way it means to
#[cfg(unix)]
fn stopped_by_the_person(mut ide: Ide) {
    ide.request("terminate", &serde_json::json!({}));
    assert_eq!(
        ide.event("exited")["body"]["exitCode"],
        4,
        "the program was killed rather than let end: {:#?}",
        ide.seen
    );
    assert!(ide.printed().contains("tidied up"), "{}", ide.printed());
}

#[cfg(unix)]
#[test]
fn stop_ends_the_program_its_own_way_while_an_agents_expression_runs() {
    let (_fixture, ide, _agent, _) =
        held_with("evaluate", &serde_json::json!({ "expression": SLOW }));
    stopped_by_the_person(ide);
}

#[cfg(unix)]
#[test]
fn stop_ends_the_program_its_own_way_while_an_agents_script_runs() {
    let (_fixture, ide, _agent, _) = held_with("run_script", &never("n < 0"));
    stopped_by_the_person(ide);
}

#[cfg(unix)]
#[test]
fn stop_ends_the_program_its_own_way_while_the_editors_expression_runs() {
    let (_fixture, mut ide, _agent, _) = held_with("threads", &serde_json::json!({}));
    let frame = ide.frame();
    ide.send(
        "evaluate",
        &serde_json::json!({ "expression": SLOW, "frameId": frame }),
    );
    std::thread::sleep(Duration::from_secs(1));
    stopped_by_the_person(ide);
}

#[test]
fn an_expression_whose_caller_hung_up_is_let_be_and_the_thread_said_to_be_busy() {
    let (_fixture, mut ide, agent, _) = held_with(
        "evaluate",
        &serde_json::json!({ "expression": "__import__('time').sleep(12) or 'slept'" }),
    );
    let session = agent.session.clone();
    let began = Instant::now();
    ide.request("threads", &serde_json::json!({}));
    drop(agent);

    let mut next = ide.agent();
    next.session = session;
    let busy = next.failure("evaluate", &serde_json::json!({ "expression": "n" }));
    assert!(
        busy.contains("is still answering") && began.elapsed() < Duration::from_secs(10),
        "after {:?}: {busy}",
        began.elapsed()
    );

    // it ends when the program's code does, and what it may have written is
    // said to the IDE, whose variables view is from before it
    let area = ide.event("invalidated");
    assert!(area["body"]["areas"].is_array(), "{area}");
    let after = next.call("evaluate", &serde_json::json!({ "expression": "1 + 1" }));
    assert_eq!(after["result"]["value"]["content"]["text"], "2", "{after}");
    ide.disconnect();
}

#[test]
fn a_script_whose_caller_hung_up_ends_and_leaves_no_breakpoint_behind() {
    let (fixture, mut ide, agent, _) = held_with(
        "run_script",
        &never("os.path.exists(os.path.join(here, 'armed'))"),
    );
    let began = Instant::now();
    ide.request("threads", &serde_json::json!({}));
    assert!(began.elapsed() < PROMPT, "{:?}", began.elapsed());
    drop(agent);
    std::thread::sleep(Duration::from_secs(2));

    // what it was waiting for happens, and nothing is waiting for it
    std::fs::write(fixture.directory().join("armed"), "").expect("the fixture is writable");
    std::thread::sleep(Duration::from_secs(2));
    std::fs::write(fixture.directory().join("go"), "").expect("the fixture is writable");
    ide.event("exited");
    let stops = ide
        .seen
        .iter()
        .filter(|message| message["event"] == "stopped")
        .count();
    assert_eq!(
        stops, 1,
        "the script's breakpoint outlived it: {:#?}",
        ide.seen
    );
    ide.disconnect();
}

#[test]
fn a_script_whose_run_to_the_program_ends_before_answers_both_of_them() {
    let fixture = Fixture::new("joined", PROGRAM);
    let mut ide = Ide::start();
    ide.debug(&fixture, &[line_of(PROGRAM, "a = work(1)")]);
    ide.event("stopped");
    let mut agent = ide.agent();
    agent.find_the_session();
    // the line binds, and is reached with no such `n`
    let ran = agent.call(
        "run_script",
        &serde_json::json!({
            "steps": [{
                "step": "run_to", "file": fixture.path(),
                "line": line_of(PROGRAM, "total = n + 1"), "condition": "n == 9",
            }],
            "budget": { "steps": 5, "wall_ms": 30_000, "bytes": 65_536 },
        }),
    );
    let did = &ran["records"][0]["did"];
    assert_eq!(did["landed"]["landed"], "exited", "{ran}");
    assert_eq!(did["landed"]["exit_code"], 3, "{ran}");
    assert_eq!(did["disarmed"]["disarmed"], "program_ended", "{ran}");
    assert_eq!(ide.event("exited")["body"]["exitCode"], 3);
    ide.disconnect();
}

/// what the IDE is answered with for something it asks of the held thread
fn stack_of(ide: &mut Ide, thread: &serde_json::Value) -> serde_json::Value {
    let sent = ide.send("stackTrace", &serde_json::json!({ "threadId": thread }));
    loop {
        let message = ide.next_message();
        if message["type"] == "response" && message["request_seq"] == sent {
            return message;
        }
    }
}

#[test]
fn an_editor_refused_a_stack_because_an_agent_had_the_thread_is_told_when_to_ask_again() {
    // one that runs the program's code and one that is only read, with a `repr`
    // that takes its time
    const SLOW_TO_SHOW: &str = r"import time


class Slow:
    def __repr__(self):
        time.sleep(3)
        return 'slow'


slow = Slow()
held = 1
";
    let shown = serde_json::json!({ "repr": true });
    for (tool, arguments) in [
        (
            "evaluate",
            serde_json::json!({ "expression": "slow", "detail": shown }),
        ),
        (
            "variables",
            serde_json::json!({ "scope": "local", "detail": shown }),
        ),
    ] {
        let fixture = Fixture::new("joined", SLOW_TO_SHOW);
        let mut ide = Ide::start();
        ide.debug(&fixture, &[line_of(SLOW_TO_SHOW, "held = 1")]);
        let thread = ide.event("stopped")["body"]["threadId"].clone();
        let mut agent = ide.agent();
        agent.find_the_session();
        let sent = agent.send_call(tool, &arguments);
        let mut refused = stack_of(&mut ide, &thread);
        while refused["success"] == true {
            refused = stack_of(&mut ide, &thread);
        }
        assert!(
            refused.to_string().contains("is still answering"),
            "`{tool}`: {refused}"
        );

        let again = ide.event("invalidated");
        assert_eq!(
            again["body"],
            serde_json::json!({ "areas": ["stacks", "variables"], "threadId": thread }),
            "`{tool}`: {again}"
        );
        assert_eq!(stack_of(&mut ide, &thread)["success"], true, "`{tool}`");
        Agent::worked(tool, &agent.answer_to(sent));
        ide.disconnect();
    }
}

#[test]
fn an_editor_asking_about_another_thread_does_not_wait_out_an_agents_turns() {
    const TWO: &str = r"import threading


def work():
    held = 1


threads = [threading.Thread(target=work) for _ in range(2)]
for thread in threads:
    thread.start()
";
    let fixture = Fixture::new("joined", TWO);
    let mut ide = Ide::start();
    ide.debug(&fixture, &[line_of(TWO, "held = 1")]);
    ide.event("stopped");
    let other = ide.event("stopped")["body"]["threadId"].clone();
    let mut agent = ide.agent();
    agent.find_the_session();
    let first = agent.call("wait", &serde_json::json!({ "deadline_ms": 30_000 }));

    // the fastest of several, because that is what bpd takes, and everything
    // over it is what else the machine is doing
    let fastest = |ide: &mut Ide| {
        (0..20)
            .map(|_| {
                let asked = Instant::now();
                assert_eq!(stack_of(ide, &other)["success"], true);
                asked.elapsed()
            })
            .min()
            .expect("it was asked twenty times")
    };
    agent.send_call(
        "evaluate",
        &serde_json::json!({ "stop": first["stop"], "expression": SLOW }),
    );
    std::thread::sleep(Duration::from_secs(1));
    let beside = fastest(&mut ide);
    // one of an agent's turns with the engine used to be 50ms, and a stack is
    // asked for in several
    assert!(
        beside < Duration::from_millis(50),
        "a stack took at least {beside:?} beside an agent's expression"
    );
    ide.disconnect();
}

#[test]
fn an_agent_is_not_told_the_program_waits_for_a_thread_it_let_go() {
    const ENDS_BESIDE: &str = r"import threading

end = threading.Event()


def work():
    first = 1
    second = 2


threading.Thread(target=work).start()
end.wait()
";
    let fixture = Fixture::new("joined", ENDS_BESIDE);
    let mut ide = Ide::start();
    ide.debug(
        &fixture,
        &["first = 1", "second = 2"].map(|text| line_of(ENDS_BESIDE, text)),
    );
    let thread = ide.event("stopped")["body"]["threadId"].clone();
    let stack = ide.request("stackTrace", &serde_json::json!({ "threadId": thread }));
    ide.request(
        "evaluate",
        &serde_json::json!({
            "frameId": stack["body"]["stackFrames"][0]["id"], "expression": "end.set()",
        }),
    );
    ide.message(|message| message.to_string().contains("run to its end with"));
    let mut agent = ide.agent();
    agent.find_the_session();
    ide.request("continue", &serde_json::json!({ "threadId": thread }));
    ide.event("stopped");
    let found = agent.call("wait", &serde_json::json!({ "deadline_ms": 30_000 }));
    assert_eq!(found["outcome"], "stopped", "{found}");
    let over = agent.call("continue_", &serde_json::json!({ "deadline_ms": 30_000 }));
    assert_eq!(over["outcome"], "exited", "{over}");
    ide.disconnect();
}

#[cfg(unix)]
#[test]
fn a_child_forked_by_an_agents_expression_leaves_its_parents_session_whole() {
    let fixture = Fixture::new("joined", PROGRAM);
    let mut ide = Ide::start();
    ide.request(
        "initialize",
        &serde_json::json!({ "adapterID": "bpd", "supportsStartDebuggingRequest": true }),
    );
    ide.request(
        "launch",
        &serde_json::json!({
            "program": fixture.path(), "python": interpreter(), "debugChildren": true,
        }),
    );
    ide.event("initialized");
    ide.breakpoints(&fixture, &[line_of(PROGRAM, "a = work(1)")]);
    ide.request("configurationDone", &serde_json::json!({}));
    ide.event("stopped");
    let mut agent = ide.agent();
    agent.find_the_session();
    let forked = agent.call(
        "evaluate",
        &serde_json::json!({ "expression": "__import__('os').fork()" }),
    );
    assert_ne!(
        forked["result"]["value"]["content"]["text"], "0",
        "{forked}"
    );

    let asked = ide.message(|message| message["command"] == "startDebugging");
    let child = asked["arguments"]["configuration"]["bpdSession"].clone();
    let mut second = ide.beside();
    second.request(
        "attach",
        &serde_json::json!({ "bpdSession": child, "program": fixture.path() }),
    );
    second.request("configurationDone", &serde_json::json!({}));
    let held = second.event("stopped");
    second.request(
        "continue",
        &serde_json::json!({ "threadId": held["body"]["threadId"] }),
    );
    // the child comes out of the expression, runs the program to its end and
    // is over, with nothing said about what its parent was asked
    second.event("terminated");
    assert!(
        !second.printed().contains("stopped waiting"),
        "{}",
        second.printed()
    );

    // and the parent is where it was
    let stack = agent.call("stack", &serde_json::json!({}));
    assert_eq!(stack["frames"][0]["line"], line_of(PROGRAM, "a = work(1)"));
    ide.request("threads", &serde_json::json!({}));
    ide.disconnect();
}

#[cfg(unix)]
#[test]
fn an_agent_reaches_a_debugged_child_once_the_editor_has_taken_it_up() {
    const FORKS: &str = r"import os
import signal

pid = os.fork()
if pid == 0:
    signal.alarm(120)
    x = 1
    os._exit(7)

_, status = os.waitpid(pid, 0)
assert os.waitstatus_to_exitcode(status) == 7, status
";
    let fixture = Fixture::new("joined", FORKS);
    let mut ide = Ide::start();
    ide.request(
        "initialize",
        &serde_json::json!({ "adapterID": "bpd", "supportsStartDebuggingRequest": true }),
    );
    ide.request(
        "launch",
        &serde_json::json!({
            "program": fixture.path(), "python": interpreter(), "debugChildren": true,
        }),
    );
    ide.event("initialized");
    ide.request("configurationDone", &serde_json::json!({}));
    let asked = ide.message(|message| message["command"] == "startDebugging");
    let child = asked["arguments"]["configuration"]["bpdSession"]
        .as_str()
        .unwrap_or_else(|| panic!("the configuration names the session: {asked}"))
        .to_string();

    let mut agent = ide.agent();
    let sessions = agent.call("sessions", &serde_json::json!({}));
    assert_eq!(
        sessions["sessions"].as_array().map(Vec::len),
        Some(2),
        "the program and its child: {sessions}"
    );
    agent.session = Some(child.clone());
    let early = agent.failure("step_over", &serde_json::json!({ "deadline_ms": 1000 }));
    assert!(
        early.contains("no DAP client is on"),
        "a child nobody has taken up is left held: {early}"
    );

    let mut second = ide.beside();
    second.request(
        "attach",
        &serde_json::json!({ "bpdSession": child, "program": fixture.path() }),
    );
    second.request("configurationDone", &serde_json::json!({}));
    second.event("stopped");
    let stepped = agent.call("step_over", &serde_json::json!({ "deadline_ms": 30_000 }));
    assert_eq!(stepped["outcome"], "stopped", "{stepped}");
    second.event("continued");
    second.event("stopped");
    let over = agent.call("continue_", &serde_json::json!({ "deadline_ms": 30_000 }));
    assert_eq!(over["outcome"], "ended", "{over}");
    ide.event("exited");
    ide.disconnect();
}

// ---- what is refused ------------------------------------------------------

#[test]
fn every_withheld_tool_is_refused_by_name_with_the_reason() {
    let fixture = Fixture::new("joined", PROGRAM);
    let line = line_of(PROGRAM, "doubled = total * 2");
    let mut ide = Ide::start();
    ide.debug(&fixture, &[line]);
    ide.event("stopped");
    let mut agent = ide.agent();
    agent.find_the_session();

    // written out, because the list everything else here reads is the one that
    // decides it: a tool that left it by accident would leave every check too
    let withheld: Vec<&str> = bpd_mcp::WITHHELD
        .iter()
        .map(|withheld| withheld.name)
        .collect();
    assert_eq!(withheld, EXPECTED_WITHHELD);

    for withheld in bpd_mcp::WITHHELD {
        let refused = agent.failure(withheld.name, &serde_json::json!({}));
        assert!(
            refused.contains(withheld.name) && refused.contains(withheld.reason),
            "{refused}"
        );
    }
    let listed = agent.ask("tools/list", &serde_json::json!({}));
    assert_eq!(
        listed["result"]["tools"],
        described()["tools"],
        "what is listed with no session is what a session serves"
    );
    ide.disconnect();
}

#[test]
fn a_connection_that_may_not_join_is_told_why_in_the_framing_it_reads() {
    let fixture = Fixture::new("joined", RUNNING);
    let mut ide = Ide::bound();

    // before there is a DAP client, there is nothing to join and the listener
    // goes on waiting for one
    let early = Agent::connect(ide.endpoint, &ide.token).refused();
    assert!(
        early.contains("no DAP client has started a program"),
        "{early}"
    );

    ide.connect();
    ide.request("initialize", &serde_json::json!({ "adapterID": "bpd" }));
    let before = Agent::connect(ide.endpoint, &ide.token).refused();
    assert!(
        before.contains("no DAP client has started a program"),
        "{before}"
    );

    let wrong = Agent::connect(ide.endpoint, &"0".repeat(ide.token.len())).refused();
    assert!(wrong.contains("token"), "{wrong}");

    // a protocol nobody speaks is refused naming the ones that are
    let mut other = TcpStream::connect(ide.endpoint).expect("the adapter is listening");
    write!(
        other,
        "X-Bpd-Token: {}\r\nX-Bpd-Protocol: gopher\r\n\r\n",
        ide.token
    )
    .expect("the adapter is reading");
    let mut told = String::new();
    other
        .read_to_string(&mut told)
        .expect("the refusal is text, and then the connection closes");
    for named in ["gopher", "dap", "mcp"] {
        assert!(told.contains(named), "{told}");
    }

    // launched, and not configured: letting it go now would run it past the
    // breakpoints the IDE is about to set
    ide.request(
        "launch",
        &serde_json::json!({ "program": fixture.path(), "python": interpreter() }),
    );
    ide.event("initialized");
    let mut agent = ide.agent();
    agent.find_the_session();
    let unready = agent.failure("continue_", &serde_json::json!({ "deadline_ms": 1000 }));
    assert!(
        unready.contains("has not finished configuring"),
        "{unready}"
    );

    // the call was held for a while before it was refused, and an IDE that is
    // quiet for that long is not told of a program it has yet to let go
    ide.request("threads", &serde_json::json!({}));
    assert!(
        !ide.seen.iter().any(|message| message["event"] == "stopped"),
        "the entry was announced before `configurationDone`: {:#?}",
        ide.seen
    );

    // a handle another process minted is no session of this one
    agent.session = Some("00000000-1".to_string());
    let foreign = agent.failure("wait", &serde_json::json!({ "deadline_ms": 1000 }));
    assert!(foreign.contains("00000000-1"), "{foreign}");
    // what it is told to do next has to be something it is offered
    assert!(foreign.contains("`sessions`"), "{foreign}");
    assert!(!foreign.contains("`launch`"), "{foreign}");
    ide.disconnect();
}

#[test]
fn the_tools_and_the_skill_are_printed_with_no_session_and_every_schema_stands_alone() {
    let described = described();
    let tools = described["tools"].as_array().expect("the tools are a list");
    assert_eq!(tools.len(), bpd_mcp::joined_tools().len());
    for tool in tools {
        let schema = &tool["inputSchema"];
        assert!(tool["name"].is_string() && tool["description"].is_string());
        for reference in references(schema) {
            let pointer = reference
                .strip_prefix('#')
                .unwrap_or_else(|| panic!("{} refers outside itself: {reference}", tool["name"]));
            assert!(
                schema.pointer(pointer).is_some(),
                "{} refers to {reference}, which its schema does not hold",
                tool["name"]
            );
        }
    }
    let skill = described["skills"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("the skill's text is there: {described}"));
    assert!(skill.starts_with("---"), "with its frontmatter: {skill}");
}

/// every `$ref` in a schema
fn references(schema: &serde_json::Value) -> Vec<String> {
    match schema {
        serde_json::Value::Object(object) => object
            .iter()
            .flat_map(|(key, value)| match value.as_str() {
                Some(reference) if key == "$ref" => vec![reference.to_string()],
                _ => references(value),
            })
            .collect(),
        serde_json::Value::Array(values) => values.iter().flat_map(references).collect(),
        _ => Vec::new(),
    }
}

/// what `bpd mcp describe-joined` prints, with nothing to debug and nowhere to
/// look for an interpreter
fn described() -> serde_json::Value {
    let printed = Command::new(BPD)
        .args(["mcp", "describe-joined"])
        .env("PATH", "")
        .output()
        .expect("the binary was built by the same cargo invocation as this test");
    assert!(printed.status.success(), "{printed:?}");
    serde_json::from_slice(&printed.stdout).expect("it prints one json object")
}

fn interpreter() -> String {
    bpd_test::agent::matching_interpreter()
        .executable
        .display()
        .to_string()
}

// ---- the clients ----------------------------------------------------------

/// a DAP client of a `bpd dap --listen 0` it started, as an IDE is
struct Ide {
    /// `None` on a second connection, whose adapter is the first one's
    adapter: Option<Child>,
    endpoint: SocketAddr,
    token: String,
    /// the connection, once there is one
    socket: Option<(TcpStream, BufReader<TcpStream>)>,
    /// whether the token has been presented
    presented: bool,
    seq: u64,
    seen: Vec<serde_json::Value>,
    /// the events before this one have been looked at
    taken: usize,
}

impl Ide {
    /// an adapter that has bound, with nothing connected to it
    fn bound() -> Self {
        let mut adapter = Command::new(BPD)
            .args(["dap", "--listen", "0"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
            .expect("the binary was built by the same cargo invocation as this test");
        let mut line = String::new();
        BufReader::new(adapter.stdout.take().expect("stdout was asked for"))
            .read_line(&mut line)
            .expect("the adapter says where it bound");
        let said: serde_json::Value = serde_json::from_str(&line).expect("one line of json");
        let said = &said["listening"];
        assert_eq!(
            said["protocols"],
            serde_json::json!(["dap", "mcp"]),
            "the plugin learns that this bpd can be joined from here: {said}"
        );
        assert_eq!(said["protocol_header"], "x-bpd-protocol", "{said}");
        let port = said["port"].as_u64().expect("the port that was bound");
        Self {
            adapter: Some(adapter),
            endpoint: SocketAddr::from((
                Ipv4Addr::LOCALHOST,
                u16::try_from(port).expect("a port is sixteen bits"),
            )),
            token: said["token"].as_str().expect("the token").to_string(),
            socket: None,
            presented: false,
            seq: 0,
            seen: Vec::new(),
            taken: 0,
        }
    }

    fn start() -> Self {
        let mut ide = Self::bound();
        ide.connect();
        ide
    }

    fn connect(&mut self) {
        self.socket = Some(connected(self.endpoint));
    }

    /// a second connection to the same adapter, as `startDebugging` asks for
    #[cfg(unix)]
    fn beside(&self) -> Self {
        Self {
            adapter: None,
            endpoint: self.endpoint,
            token: self.token.clone(),
            socket: Some(connected(self.endpoint)),
            presented: false,
            seq: 0,
            seen: Vec::new(),
            taken: 0,
        }
    }

    fn agent(&self) -> Agent {
        Agent::connect(self.endpoint, &self.token)
    }

    /// launch `fixture` with a breakpoint on each of `lines`, and let it run
    fn debug(&mut self, fixture: &Fixture, lines: &[u32]) {
        self.request(
            "initialize",
            &serde_json::json!({ "adapterID": "bpd", "supportsInvalidatedEvent": true }),
        );
        self.launch(fixture, lines);
    }

    /// the same, as whatever this client said it was
    fn launch(&mut self, fixture: &Fixture, lines: &[u32]) {
        self.request(
            "launch",
            &serde_json::json!({ "program": fixture.path(), "python": interpreter() }),
        );
        self.event("initialized");
        self.breakpoints(fixture, lines);
        self.request("configurationDone", &serde_json::json!({}));
    }

    fn breakpoints(&mut self, fixture: &Fixture, lines: &[u32]) {
        let lines: Vec<_> = lines
            .iter()
            .map(|line| serde_json::json!({ "line": line }))
            .collect();
        self.request(
            "setBreakpoints",
            &serde_json::json!({ "source": { "path": fixture.path() }, "breakpoints": lines }),
        );
    }

    fn line_of(&mut self, thread: &serde_json::Value) -> u32 {
        let stack = self.request("stackTrace", &serde_json::json!({ "threadId": thread }));
        let line = stack["body"]["stackFrames"][0]["line"]
            .as_u64()
            .unwrap_or_else(|| panic!("a stopped thread has a line: {stack}"));
        u32::try_from(line).expect("a line number")
    }

    fn printed(&self) -> String {
        self.seen
            .iter()
            .filter(|message| message["event"] == "output")
            .filter_map(|message| message["body"]["output"].as_str())
            .collect()
    }

    /// the frame the one held thread is at
    #[cfg(unix)]
    fn frame(&mut self) -> serde_json::Value {
        let threads = self.request("threads", &serde_json::json!({}));
        let thread = threads["body"]["threads"][0]["id"].clone();
        let stack = self.request("stackTrace", &serde_json::json!({ "threadId": thread }));
        stack["body"]["stackFrames"][0]["id"].clone()
    }

    /// send a request, and read its answer
    fn request(&mut self, command: &str, arguments: &serde_json::Value) -> serde_json::Value {
        let sent = self.send(command, arguments);
        loop {
            let message = self.next_message();
            if message["type"] == "response" && message["request_seq"] == sent {
                assert_eq!(message["success"], true, "`{command}` failed: {message}");
                return message;
            }
        }
    }

    fn send(&mut self, command: &str, arguments: &serde_json::Value) -> u64 {
        self.seq += 1;
        let sent = self.seq;
        let body = serde_json::json!({
            "seq": sent, "type": "request", "command": command, "arguments": arguments,
        })
        .to_string();
        let presenting = if std::mem::replace(&mut self.presented, true) {
            String::new()
        } else {
            format!("X-Bpd-Token: {}\r\n", self.token)
        };
        write!(
            self.socket.as_mut().expect("this client connected").0,
            "Content-Length: {}\r\n{presenting}\r\n{body}",
            body.len()
        )
        .expect("the adapter is reading its end");
        sent
    }

    /// the next `event` that has not been looked at, whether it has arrived yet
    fn event(&mut self, event: &str) -> serde_json::Value {
        self.message(|message| message["event"] == event)
    }

    fn message(&mut self, wanted: impl Fn(&serde_json::Value) -> bool) -> serde_json::Value {
        loop {
            while self.taken < self.seen.len() {
                self.taken += 1;
                if wanted(&self.seen[self.taken - 1]) {
                    return self.seen[self.taken - 1].clone();
                }
            }
            self.next_message();
        }
    }

    fn next_message(&mut self) -> serde_json::Value {
        let reads = &mut self.socket.as_mut().expect("this client connected").1;
        let mut length = None;
        loop {
            let mut line = String::new();
            let read = reads.read_line(&mut line).unwrap_or_else(|error| {
                panic!(
                    "the adapter said nothing for {PATIENCE:?}: {error}\n{:#?}",
                    self.seen
                )
            });
            assert_ne!(read, 0, "the adapter hung up after {:#?}", self.seen);
            let line = line.trim_end();
            if line.is_empty() {
                break;
            }
            if let Some(value) = line.strip_prefix("Content-Length: ") {
                length = Some(value.parse().expect("a length is a number"));
            }
        }
        let mut body = vec![0; length.expect("every DAP message carries its length")];
        reads
            .read_exact(&mut body)
            .expect("as many bytes as were promised");
        let message: serde_json::Value = serde_json::from_slice(&body).expect("a DAP message");
        self.seen.push(message.clone());
        message
    }

    /// disconnect, and require that the adapter ends with its first client
    fn disconnect(mut self) {
        self.request(
            "disconnect",
            &serde_json::json!({ "terminateDebuggee": true }),
        );
        ended(&mut self.adapter.take().expect("the first client disconnects"));
    }
}

/// how the adapter exited, which it does by itself
fn ended(adapter: &mut Child) -> std::process::ExitStatus {
    let deadline = Instant::now() + PATIENCE;
    loop {
        if let Some(status) = adapter.try_wait().expect("the adapter is a real child") {
            return status;
        }
        if Instant::now() > deadline {
            end(adapter);
            panic!("`bpd dap` did not end after its first client disconnected");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

impl Drop for Ide {
    fn drop(&mut self) {
        // a failed test leaves an adapter holding a debuggee
        if let Some(adapter) = self.adapter.as_mut() {
            end(adapter);
        }
    }
}

fn end(adapter: &mut Child) {
    let killed = adapter.kill();
    drop(killed);
    let reaped = adapter.wait();
    drop(reaped);
}

fn connected(endpoint: SocketAddr) -> (TcpStream, BufReader<TcpStream>) {
    let socket = TcpStream::connect(endpoint).expect("the adapter is listening there");
    socket
        .set_read_timeout(Some(PATIENCE))
        .expect("a connected socket takes a read timeout");
    let reads = BufReader::new(socket.try_clone().expect("a connected socket clones"));
    (socket, reads)
}

/// an MCP client joined to an IDE's adapter, as the IDE's own MCP server is
struct Agent {
    socket: TcpStream,
    reads: BufReader<TcpStream>,
    session: Option<String>,
    seq: u64,
}

impl Agent {
    fn connect(endpoint: SocketAddr, token: &str) -> Self {
        let (mut socket, reads) = connected(endpoint);
        write!(
            socket,
            "X-Bpd-Token: {token}\r\nX-Bpd-Protocol: mcp\r\n\r\n"
        )
        .expect("the adapter is reading its end");
        Self {
            socket,
            reads,
            session: None,
            seq: 0,
        }
    }

    fn find_the_session(&mut self) {
        let sessions = self.call("sessions", &serde_json::json!({}));
        self.session = sessions["sessions"][0]["session"]
            .as_str()
            .map(ToString::to_string);
    }

    /// send a request in 2026-07-28, which needs no handshake first
    fn send(&mut self, method: &str, params: &serde_json::Value) -> u64 {
        self.seq += 1;
        let mut params = params.clone();
        params["_meta"] = serde_json::json!({
            "io.modelcontextprotocol/protocolVersion": bpd_mcp::PROTOCOL_VERSION,
            "io.modelcontextprotocol/clientCapabilities": {},
        });
        let body = serde_json::json!({
            "jsonrpc": "2.0", "id": self.seq, "method": method, "params": params,
        });
        writeln!(self.socket, "{body}").expect("the server is reading its end");
        self.seq
    }

    fn send_call(&mut self, tool: &str, arguments: &serde_json::Value) -> u64 {
        let mut arguments = arguments.clone();
        if let Some(session) = self.session.as_ref().filter(|_| tool != "sessions") {
            arguments["session"] = session.as_str().into();
        }
        self.send(
            "tools/call",
            &serde_json::json!({ "name": tool, "arguments": arguments }),
        )
    }

    fn answer_to(&mut self, sent: u64) -> serde_json::Value {
        let answered = self.next_message();
        assert_eq!(answered["id"], sent, "{answered}");
        answered
    }

    fn ask(&mut self, method: &str, params: &serde_json::Value) -> serde_json::Value {
        let sent = self.send(method, params);
        self.answer_to(sent)
    }

    fn call(&mut self, tool: &str, arguments: &serde_json::Value) -> serde_json::Value {
        let sent = self.send_call(tool, arguments);
        Self::worked(tool, &self.answer_to(sent))
    }

    /// what a tool that worked answered with
    fn worked(tool: &str, answered: &serde_json::Value) -> serde_json::Value {
        assert_eq!(
            answered["result"]["isError"], false,
            "`{tool}` failed: {answered}"
        );
        serde_json::from_str(&Self::text(answered)).expect("a tool answers with json")
    }

    fn failure(&mut self, tool: &str, arguments: &serde_json::Value) -> String {
        let sent = self.send_call(tool, arguments);
        let answered = self.answer_to(sent);
        assert_eq!(
            answered["result"]["isError"], true,
            "`{tool}` was expected to fail: {answered}"
        );
        Self::text(&answered)
    }

    fn text(answered: &serde_json::Value) -> String {
        answered["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("a tool answers with text: {answered}"))
            .to_string()
    }

    fn next_message(&mut self) -> serde_json::Value {
        let mut line = String::new();
        let read = self
            .reads
            .read_line(&mut line)
            .unwrap_or_else(|error| panic!("the server said nothing for {PATIENCE:?}: {error}"));
        assert_ne!(read, 0, "the server hung up without answering");
        serde_json::from_str(&line).expect("one JSON-RPC message per line")
    }

    /// why this connection was refused, which is said once before it closes
    fn refused(mut self) -> String {
        let told = self.next_message();
        assert!(told["id"].is_null(), "it answers no request: {told}");
        let mut rest = Vec::new();
        self.reads
            .read_to_end(&mut rest)
            .expect("a refused connection is closed");
        assert!(rest.is_empty(), "{}", String::from_utf8_lossy(&rest));
        told["error"]["message"]
            .as_str()
            .unwrap_or_else(|| panic!("a refusal says why: {told}"))
            .to_string()
    }
}
