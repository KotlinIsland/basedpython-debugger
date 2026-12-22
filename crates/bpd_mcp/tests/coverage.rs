//! every capability of the core is reachable through a tool, a control tool
//! really does return the stop it produced, and everything the debugger says
//! reaches the agent
//!
//! the session here is a fake, deliberately. what is under test is the server's
//! own translation: which tool becomes which `Request`, what the answer looks
//! like, and whether the table beside it is honest. that a tool really stops a
//! real interpreter is `crates/bpd/tests/mcp.rs`, against a real one
//!
//! the fake is also how the **timeout** shape is exercised without waiting for
//! one: it answers a wait with `Running::StillRunning`, which is what an engine
//! whose deadline passed returns. that a real deadline really passes is the
//! other test's job
//!
//! what the debugger *says* is checked the same way, and it is the half a trait
//! could not hold: `bpd_core::Reporting` has no default bodies, so an
//! implementation has to exist and an empty one satisfies that. MCP has no push,
//! so every one of these is **kept and handed over on the next answer** — which
//! is a legitimate route and the one that has to be watched, because a server
//! that kept a fact and never handed it over looks exactly the same from
//! outside. so the fake says one of everything and `shown` goes and reads the
//! answers
//!
//! this is the one-sided half of both directions. `crates/bpd/tests/parity.rs`
//! is where what this server claims is compared against what DAP claims

use std::collections::BTreeSet;
use std::io::{BufRead as _, BufReader, Write};
use std::sync::{Arc, Mutex};

use bpd_core::parity::mark;
use bpd_core::{
    Addressed, At, Binding, Carried, Content, Detail, Did, Entry, Evaluated, Evaluation, Exit,
    Facet, Frame, FrameId, HitCondition, Mode, Outcome, Reach, Record, Reported, Reporting,
    Request, Resolved, Response, Running, SessionId, Site, SourceBreakpoint, Stack, Stop,
    StopReason, Threads, Told, Value, Variables, WorldStopped, ran_as, say,
};
use bpd_mcp::{
    Configuration, Failed, Launcher, ProgramOutput, Session, Started, carriage_of, reach_of,
    reach_of_facet, surface, tools,
};

/// the interpreter's identity for the one thread this fake ever holds
const THREAD: u64 = 4242;

/// the `.by` the fake's mapped frame is reported in
const MAPPED_TO: &str = "/src/demo.by";

/// the generated python that mapped frame is really running
///
/// the location a front end has to be able to show. an agent given only
/// `demo.by:11` has no way to check the debugger against the interpreter, and
/// no file it can set a python breakpoint in
const GENERATED_FROM: &str = "/tmp/.by-build/demo.py";

/// the session this fake's stops are reported from
///
/// the engine mints one per debuggee and a fake has no engine, so this stands
/// in for one. deliberately not 1: what is under test is that the server
/// addresses a request to the session the **stop** came from, and a number that
/// could be a default would not show it
fn session() -> SessionId {
    SessionId::new(std::num::NonZeroU64::new(7).expect("7 is not zero"))
}

/// what the session was asked, and what the requests carried
///
/// the names alone answer "was this capability reached at all". a capability
/// carried *inside* a request needs the payload: a hit condition is a field of a
/// breakpoint, and the bounds on a value read are a field of three requests
#[derive(Debug, Default)]
struct Recorder {
    requests: Vec<&'static str>,
    breakpoints: Vec<SourceBreakpoint>,
    details: Vec<Detail>,
    /// whether each launch said its program was a launcher
    launchers: Vec<bool>,
    /// the pid each attach named
    attached: Vec<u32>,
    /// whether each evaluation asked for statements
    statements: Vec<bool>,
    /// the call each step named, if it named one
    targets: Vec<Option<u32>>,
    /// how much of its scope each scope read asked for
    selections: Vec<bpd_core::Selection>,
    /// whether the program was asked to end rather than ended
    asked_to_end: bool,
    /// the exception rules the last `set_exception_breakpoints` carried
    classes: Vec<bpd_core::ExceptionClass>,
    /// what each data breakpoint question asked about
    watched: Vec<bpd_core::watch::Target>,
    /// the data breakpoint set as it really arrived
    data: Vec<bpd_core::watch::DataBreakpoint>,
    /// what every request was addressed to, beside what it asked for
    ///
    /// naming the session is a capability like any other, and one the server
    /// makes on its own — so the only way to check the table is honest is to
    /// look at what really arrived
    addressed: Vec<(&'static str, Option<SessionId>)>,
}

type Asked = Arc<Mutex<Recorder>>;

#[test]
fn every_capability_of_the_core_is_reachable_through_a_tool() {
    let asked = Asked::default();
    let transcript = drive(&asked);

    let failed = transcript.failures();
    assert!(failed.is_empty(), "the server refused: {failed:?}");

    let asked: BTreeSet<&str> = asked
        .lock()
        .expect("the recorder is not poisoned")
        .requests
        .iter()
        .copied()
        .collect();

    for request in surface() {
        let name = request.name();
        match reach_of(&request) {
            Reach::Direct(tool) => assert!(
                asked.contains(name),
                "`{name}` is said to be reachable through `{tool}`, and driving \
                 the server never asked for it. what was asked: {asked:?}"
            ),
            Reach::OnItsOwn(when) => assert!(
                asked.contains(name),
                "`{name}` is said to be made by the server {when}, and driving \
                 it never asked for it. what was asked: {asked:?}"
            ),
            Reach::Composed { of, .. } => {
                for part in of {
                    assert!(
                        asked.contains(part),
                        "`{name}` is said to be a composition of `{part}`, and \
                         driving the server never asked for that either"
                    );
                }
            }
            Reach::Unreachable { why } => assert!(
                !asked.contains(name),
                "`{name}` is said to be out of an agent's reach — {why} — and \
                 driving the server asked for it anyway"
            ),
        }
    }
}

#[test]
fn the_launcher_and_statements_reach_the_session_as_they_were_asked() {
    let asked = Asked::default();
    drive(&asked);
    let recorded = asked.lock().expect("the recorder is not poisoned");

    // the class rules, with the library choice each carries
    assert_eq!(
        recorded.classes,
        [bpd_core::ExceptionClass {
            name: "KeyError".to_string(),
            raised: true,
            uncaught: false,
            libraries: false,
        }],
        "`{}` and `{}` never reached the session",
        Facet::ExceptionClasses.name(),
        Facet::ExceptionClassLibraries.name()
    );

    // the call `step_in` named
    assert!(
        recorded.targets.contains(&Some(42)),
        "`{}` never reached the session: {:?}",
        Facet::StepTarget.name(),
        recorded.targets
    );

    // what to watch, both ways the tool names it, and the set as it was asked
    assert_eq!(
        recorded.watched,
        [
            bpd_core::watch::Target::Expression {
                expression: "config.timeout".to_string(),
            },
            bpd_core::watch::Target::Variable {
                scope: bpd_core::Scope::Global,
                name: "config".to_string(),
                path: vec![bpd_core::watch::Hop::Attribute("timeout".to_string())],
            },
        ],
        "`{}` did not reach the session as it was asked",
        Facet::WatchExpression.name()
    );
    assert_eq!(
        recorded.data,
        [bpd_core::watch::DataBreakpoint::on(1, "place-1")
            .when("total > 1")
            .hitting(HitCondition::Every {
                count: std::num::NonZeroU32::new(2).expect("not zero"),
            })],
        "the data breakpoint set did not reach the session as it was asked"
    );

    // the names and the levels of a scope read, read off what really arrived
    assert!(
        recorded.selections.contains(&bpd_core::Selection {
            names: Some(vec!["total".to_string()]),
            objects: Some(1),
        }),
        "`{}` never reached the session: {:?}",
        Facet::ScopeSelection.name(),
        recorded.selections
    );

    assert!(
        recorded.asked_to_end,
        "`{}` never reached the session",
        Facet::GracefulEnd.name()
    );

    assert_eq!(
        recorded.attached,
        [ATTACHED_PID],
        "`{}` never reached the launcher",
        Facet::AttachToRunning.name()
    );

    // statements, read off what the evaluation really asked
    assert_eq!(
        recorded.statements,
        [true],
        "`{}` never reached the session",
        Facet::Statements.name()
    );

    // the launcher, read off what the launch really handed whatever starts the
    // program rather than off the table that claims it
    assert_eq!(
        recorded.launchers,
        [true],
        "`{}` was asked for in the launch and never reached what starts the program",
        Facet::Launcher.name()
    );
}

#[test]
fn a_suspend_policy_reaches_the_session_on_its_breakpoint() {
    let asked = Asked::default();
    drive(&asked);
    let recorded = asked.lock().expect("the recorder is not poisoned");
    // what a hit holds, read off what really arrived
    let suspends: Vec<bpd_core::Suspend> = recorded
        .breakpoints
        .iter()
        .map(|breakpoint| breakpoint.suspend)
        .collect();
    assert!(
        suspends.contains(&bpd_core::Suspend::None),
        "`{}` never reached the session: {suspends:?}",
        Facet::Suspend.name()
    );
}

#[test]
fn the_access_a_breakpoint_stops_on_reaches_the_session() {
    let asked = Asked::default();
    drive(&asked);
    let recorded = asked.lock().expect("the recorder is not poisoned");
    let accesses: Vec<(u32, Option<bpd_core::WatchAccess>)> = recorded
        .breakpoints
        .iter()
        .map(|breakpoint| (breakpoint.line, breakpoint.access))
        .collect();
    assert!(
        accesses.contains(&(3, Some(bpd_core::WatchAccess::Write)))
            && accesses.contains(&(9, None)),
        "`{}` never reached the session: {accesses:?}",
        Facet::AttributeAccess.name()
    );
}

#[test]
fn every_capability_carried_inside_a_request_reaches_the_session() {
    let asked = Asked::default();
    let client = drive(&asked);
    let recorded = asked.lock().expect("the recorder is not poisoned");

    // every facet that is a **payload** reaches, because an MCP tool takes JSON
    // Schema input and there is no shape it cannot carry. the one exception is
    // the one that is not a payload: a terminal is a thing the client has to
    // have, and an agent has none — so it is named here rather than being
    // covered by a rule that would let the next gap through with it
    for facet in Facet::ALL {
        // the other thing that is not a payload is a stdin of this server's
        // own that is not the protocol, which it does not have: its stdin is MCP
        if matches!(facet, Facet::Terminal | Facet::InheritedStdin) {
            assert!(
                !reach_of_facet(facet).reaches(),
                "`{}` is said to reach an agent, and this server has no terminal \
                 to give a debuggee — one it opened itself would be a \
                 pseudo-terminal called a terminal — and no stdin that is not MCP",
                facet.name()
            );
            continue;
        }
        assert!(
            reach_of_facet(facet).reaches(),
            "`{}` is said to be out of an agent's reach, and an MCP tool takes \
             JSON Schema input — there is nothing it cannot carry",
            facet.name()
        );
    }

    // the trade, read off what really came back rather than off the table that
    // claims it. an agent that asked for a replacement under a live frame and
    // was handed a bare `applied` would have been told the process is on one
    // version of the code when it is on two — and a `reaches()` that is only a
    // claim would not notice
    assert!(
        client.answered(&["\"still_running\"", "finishes on the old code"]),
        "`{}` is said to reach an agent and the answer never carried it",
        Facet::LiveReplacement.name()
    );

    // the window's edge, read off the answer. a trail whose `dropped` a server
    // left out reads as the whole run, and its oldest entry as where the
    // recording began — which is the one mistake this answer exists to prevent
    assert!(
        client.answered(&["\"dropped\":12", "not where the recording began"]),
        "the trail dropped entries and the answer never said so"
    );

    // where the task was created, read off the answer. a server that walked the
    // frames and dropped this would show a stack that is true and says nothing
    // about who scheduled it — which is the whole of what a severed chain costs
    assert!(
        client.answered(&["\"scheduled_by\"", "\"schedule\""]),
        "`{}` is said to reach an agent and the stack answer never carried it",
        Facet::Scheduling.name()
    );

    // which frames a restart would take up, read off the answer: the fake's
    // stack has one python frame that would and one that would not, and both
    // answers have to arrive. a server that left the field off would make an
    // agent try every frame to find out
    assert!(
        client.answered(&["\"restartable\":true", "\"restartable\":false"]),
        "`{}` is said to reach an agent and the stack answer never carried it",
        Facet::Restartable.name()
    );

    // the sequence, read off what really arrived. a server that parsed `after`
    // and dropped it would set an ordinary breakpoint and look identical here
    // without this
    let sequenced: Vec<Option<u32>> = recorded
        .breakpoints
        .iter()
        .map(|breakpoint| breakpoint.after)
        .collect();
    assert!(
        sequenced.contains(&Some(1)),
        "`{}` never reached the session: {sequenced:?}",
        Facet::Sequenced.name()
    );

    // the capability DAP has no route for at all. the conversation asked for
    // every third qualifying hit, and a session that was handed `None` would
    // mean the tool parsed it and dropped it
    let hits: Vec<Option<HitCondition>> = recorded
        .breakpoints
        .iter()
        .map(|breakpoint| breakpoint.hits)
        .collect();
    assert!(
        hits.iter().any(|hits| matches!(
            hits,
            Some(HitCondition::Every { count }) if count.get() == 3
        )),
        "the hit condition never reached the session: {hits:?}"
    );

    // and the bounds on a value read, which reach DAP only through the launch
    // configuration and reach an agent per call
    assert!(
        !recorded.details.is_empty(),
        "nothing read a value, so the bounds reached nothing"
    );
    for detail in &recorded.details {
        assert_eq!(
            detail.children, 7,
            "the tool call asked for 7 children per container and the session \
             was asked for {detail:?}"
        );
    }

    // and where the interpreter really is, for the frame reported as `.by`
    // source. an agent shown only `demo.by:11` cannot check the debugger
    // against the interpreter and has no file it could set a python breakpoint
    // in — so both the sentence and the pair itself ride on the frame
    assert!(
        client.answered(&[MAPPED_TO, GENERATED_FROM, "\"line\":14"]),
        "the stack reported `{MAPPED_TO}` and no answer said where the \
         interpreter really is: {:?}",
        client.result_of("stack")
    );

    // and the session: every tool that is about a program names one, so every
    // request the server makes is addressed — to the session its handle named,
    // which is the session the fake's stops came from. a request naming none
    // would be one answered from whatever the server holds, and one naming
    // another would be the server inventing a session
    assert!(
        !recorded.addressed.is_empty(),
        "the conversation asked the session nothing"
    );
    for (name, addressed) in &recorded.addressed {
        assert_eq!(
            *addressed,
            Some(session()),
            "`{name}` was addressed to {addressed:?}, and the session every call \
             named is {}",
            session()
        );
    }
}

#[test]
fn a_control_tool_returns_the_stop_it_produced_and_nothing_arrives_as_an_event() {
    let transcript = drive(&Asked::default());

    // the headline claim: a step is one call and one answer. every message the
    // server wrote answers something the client asked, so there is no event
    // stream to correlate and nothing to poll
    for message in &transcript.messages {
        assert!(
            message.get("id").is_some(),
            "this server writes nothing but answers, and wrote {message}"
        );
    }

    let stepped = transcript.result_of("step_over");
    assert_eq!(stepped["outcome"], "stopped", "step_over gave {stepped}");
    assert_eq!(stepped["stop"], 2);
    // the frames come with it. an agent that had to ask again for where it
    // stopped would be paying the round trip this interface exists to remove
    // and every frame says which kind it is. frame 0 of this stack is a django
    // template frame, which the interpreter has no frame for at all — an agent
    // that read it as python would go looking for a `.html` file's locals
    assert_eq!(stepped["frames"][0]["kind"], "template");
    assert_eq!(stepped["frames"][0]["node"], "VariableNode");
    assert_eq!(stepped["frames"][0]["python_frame"], 1);
    assert_eq!(stepped["frames"][0]["frame"], 0);
    assert_eq!(stepped["frames"][1]["kind"], "python");
    assert_eq!(stepped["frames"][1]["function"], "main");
}

#[test]
fn a_deadline_that_passes_is_a_timeout_and_is_never_dressed_as_a_stop() {
    let transcript = drive(&Asked::default());
    let timed_out = transcript.result_of("wait");

    assert_eq!(
        timed_out["outcome"], "timed_out",
        "the wait gave {timed_out}"
    );
    assert!(
        timed_out.get("frames").is_none() && timed_out.get("thread").is_none(),
        "a timeout carries no location at all, and carried {timed_out}"
    );
    let note = timed_out["note"]
        .as_str()
        .expect("a timeout says what it is");
    assert!(note.contains("still running"), "said {note}");
    assert!(
        note.contains("pause"),
        "a timeout has to say what can be done instead, and said {note}"
    );
}

#[test]
fn an_argument_a_tool_does_not_take_is_refused_with_the_name_of_it() {
    let asked = Asked::default();
    let transcript = drive_with(
        &asked,
        &[("wait", serde_json::json!({ "deadlineMs": 5 }))],
        Told::Exited,
    );

    let refused = transcript
        .failures()
        .into_iter()
        .next()
        .expect("`deadlineMs` is not an argument of `wait`");
    assert!(refused.contains("deadlineMs"), "said {refused}");
    assert!(
        refused.contains("tools/list"),
        "a refusal has to say where the truth is, and said {refused}"
    );
}

#[test]
fn a_method_this_server_does_not_implement_is_refused_by_name() {
    let transcript = drive(&Asked::default());
    let refused = transcript
        .error_of(&serde_json::json!(9_001))
        .expect("`completion/complete` is not implemented");
    assert_eq!(refused["code"], -32601);
    let message = refused["message"].as_str().expect("an error says why");
    assert!(
        message.contains("tools/call"),
        "a refusal has to name what does exist, and said {message}"
    );
}

#[test]
fn what_the_program_printed_comes_back_on_the_answer_that_let_it_run() {
    let transcript = drive(&Asked::default());

    // the server's stdout is the protocol, so the debuggee's cannot be. a
    // program whose output vanished would be a debugger that swallowed the
    // evidence
    let ran = transcript.result_of("continue_");
    let said = ran["output"]["text"]
        .as_str()
        .expect("the program printed something and the answer carries it");
    assert!(said.contains("the program said this"), "carried {ran}");
    assert!(said.contains("[stdout]"), "which stream it was on: {ran}");
}

// ---- the conversation ----------------------------------------------------

/// run one whole MCP session against the fake, plus any extra calls
///
/// one conversation rather than one per test: the point of it is coverage of
/// the whole surface, and several tests reading different parts of the same
/// transcript is what that looks like
fn drive(asked: &Asked) -> Transcript {
    drive_with(asked, &[], Told::Exited)
}

/// the same conversation, run to one of the two ways a program can end
///
/// a program bpd started exits and bpd reads the status; one that connected to
/// bpd's listener is over and bpd is not its parent, so there is no status to
/// read. they are different answers, and a program can only do one of them
#[expect(
    clippy::too_many_lines,
    reason = "it is one conversation covering the whole tool surface, and \
              splitting it would put the calls and the order they are answered \
              in in two places"
)]
fn drive_with(asked: &Asked, extra: &[(&str, serde_json::Value)], ending: Told) -> Transcript {
    let (to_server, client_writes) = std::io::pipe().expect("a pipe is available");
    let (client_reads, from_server) = std::io::pipe().expect("a pipe is available");

    let served = std::thread::spawn({
        let asked = Arc::clone(asked);
        move || {
            bpd_mcp::serve(
                &mut Fake {
                    asked,
                    ending,
                    output: None,
                },
                Box::new(to_server),
                Box::new(from_server),
            )
        }
    });

    let mut client = Client {
        writes: client_writes,
        reads: Messages::new(client_reads),
        seq: 0,
    };

    // in 2026-07-28, which has no handshake: the discovery a client probes
    // with, and then every request carrying its own revision. the handshake
    // revisions are driven through the same server by `ended.rs`
    client.ask("server/discover", &serde_json::json!({}));
    client.ask("tools/list", &serde_json::json!({}));

    client.call(
        "launch",
        &serde_json::json!({ "program": "/tmp/fake.py", "python": "python3", "launcher": true }),
    );
    client.call(
        "set_breakpoints",
        &serde_json::json!({
            "breakpoints": [ {
                "file": "/tmp/fake.py",
                "line": 3,
                "condition": "total > 1",
                // the capability DAP has no route for
                "hits": { "hits": "every", "count": 3 },
                "access": "write",
            }, {
                // and one that waits for the first, by its **position** in this
                // list: the server numbers breakpoints by where they appear, so
                // that is the only thing an agent can name
                "file": "/tmp/fake.py",
                "line": 9,
                "after": 1,
                // and what its hit holds
                "suspend": "none",
            } ],
        }),
    );
    client.call(
        "set_exception_breakpoints",
        &serde_json::json!({
            "uncaught": true,
            "classes": [{ "name": "KeyError", "raised": true, "uncaught": false, "libraries": false }],
        }),
    );
    // with every half a front end could drop while still setting it. the fake
    // checks what arrives against the surface's catchpoint
    let catchpoints = client.call(
        "set_catchpoints",
        &serde_json::json!({ "catchpoints": [{
            "id": 1,
            "event": "open",
            "condition": "args[0].endswith('.json')",
            "hits": { "hits": "at_least", "count": 2 },
            "log": "opened {args[0]}",
        }] }),
    );
    assert!(
        catchpoints.to_string().contains("armed on `open`"),
        "the session armed the catchpoint and the agent was not told: {catchpoints}"
    );

    // what a forked child of the program does, and the tool that makes a second
    // session learnable. both name the session explicitly, which is what puts
    // the `session` argument's route through this conversation rather than
    // leaving it to a test that needs a real fork
    client.call(
        "debug_children",
        &serde_json::json!({ "on": true, "session": session().handle() }),
    );
    client.call("sessions", &serde_json::json!({}));
    client.call("threads", &serde_json::json!({ "settle_ms": 10 }));
    client.call("stop_the_world", &serde_json::json!({}));
    client.call("stack", &serde_json::json!({}));
    // the one mode that turns off what makes bpd fast, and the window it fills
    client.call("record", &serde_json::json!({ "on": true }));
    client.call("trail", &serde_json::json!({}));
    // why the ui recomposed, and the switch that streams it
    client.call("recompositions", &serde_json::json!({}));
    client.call("watch_recompositions", &serde_json::json!({ "on": true }));
    client.call("just_my_code", &serde_json::json!({ "on": true }));
    // why an object is still alive, which is the question asked upwards from an
    // object rather than downwards from a frame
    client.call(
        "retainers",
        &serde_json::json!({ "frame": 0, "expression": "total" }),
    );
    client.call(
        "variables",
        &serde_json::json!({
            "scope": "local",
            "detail": { "children": 7 },
            "names": ["total"],
            "objects": 1,
        }),
    );
    client.call(
        "facts",
        &serde_json::json!({ "names": ["total", "self.limit"], "limit": { "depth": 3 } }),
    );
    client.call(
        "template_context",
        &serde_json::json!({ "frame": 0, "detail": { "children": 7 } }),
    );
    client.call(
        "evaluate",
        &serde_json::json!({
            "expression": "total + 1",
            "detail": { "children": 7 },
            "statements": true,
        }),
    );
    client.call(
        "set_variable",
        &serde_json::json!({
            "scope": "local", "name": "total", "value": "9",
            "detail": { "children": 7 },
        }),
    );

    // a data breakpoint, named both ways the tool takes: an expression, and a
    // scope and a name with the steps beneath it
    client.call(
        "data_breakpoint_info",
        &serde_json::json!({ "expression": "config.timeout" }),
    );
    client.call(
        "data_breakpoint_info",
        &serde_json::json!({
            "scope": "global", "name": "config",
            "path": [ { "hop": "attribute", "at": "timeout" } ],
        }),
    );
    client.call(
        "set_data_breakpoints",
        &serde_json::json!({ "breakpoints": [
            { "place": "place-1", "condition": "total > 1",
              "hits": { "hits": "every", "count": 2 } },
        ] }),
    );

    // moving where the program will carry on from. it resumes nothing: the
    // thread is still held after it, which is why the conversation goes on
    // asking about the same stop
    client.call(
        "set_next_statement",
        &serde_json::json!({ "frame": 1, "line": 2 }),
    );

    // a restart is the one that **does** resume the thread, and what it says
    // about that is the whole answer. read back rather than discarded: nothing
    // in this crate asserted on `render::restarted`, so every sentence it builds
    // could have been inverted and no MCP test would have gone red
    let restarted = client.call("restart_frame", &serde_json::json!({ "frame": 1 }));
    let said = restarted.to_string();
    for wanted in [
        // it resumed, which is what makes a restart unlike every other control
        "thread has been let go",
        // the two facts a client acts on
        "disturbed",
        "exit_line",
        // and the cleanup sentence, which four earlier versions got wrong
        "no block cleanup",
        "finalised",
        // the scope clause. it said "the caller's own slots" while `STORE_GLOBAL`
        // was still permitted, then named the globals and a cell after the
        // commit that made those unreachable. every disturbed name resolves in
        // the caller's own locals, and nothing pinned the sentence until now
        "binds in its **own** locals",
    ] {
        assert!(
            said.contains(wanted),
            "the restart answer has to carry {wanted:?}, and said {said}"
        );
    }
    assert!(
        !said.contains("runs no cleanup."),
        "the flat claim is false of a `@contextlib.contextmanager`: {said}"
    );
    assert!(
        !said.contains("caller's own slots") && !said.contains("the module's globals"),
        "a disturbed name is always a local of the caller, and never a global: {said}"
    );

    // making the process run the file that is on disk. it is about the process
    // rather than about a held thread, so it names neither a stop nor a frame
    client.call(
        "replace_code",
        &serde_json::json!({ "file": "/tmp/fake.py" }),
    );

    // the whole of a stop in one call, and the difference between two of them.
    // the id comes back on the answer and is what a `diff` is written against
    let described = client.call(
        "state",
        &serde_json::json!({
            "frames": 1,
            "scopes": ["local"],
            "expressions": [ { "expression": "total + 1" } ],
            "source": 2,
            "detail": { "children": 7 },
        }),
    );
    let described: serde_json::Value = serde_json::from_str(
        described["result"]["content"][0]["text"]
            .as_str()
            .expect("`state` answered with text"),
    )
    .expect("`state` answered with json");
    let id = described["snapshot"]
        .as_str()
        .expect("a state carries the id it is kept under")
        .to_string();
    client.call("diff", &serde_json::json!({ "before": id, "after": id }));

    // a whole investigation in one call: a tree of steps, and a budget on all
    // three axes because there is no default for one
    client.call(
        "run_script",
        &serde_json::json!({
            "steps": [
                { "step": "log", "note": "starting" },
                {
                    "step": "if",
                    "predicate": { "expression": "total > 1" },
                    "then": [ { "step": "step_over" } ],
                    "otherwise": [],
                },
            ],
            "budget": { "steps": 8, "wall_ms": 500, "bytes": 4096 },
        }),
    );
    client.call("step_over", &serde_json::json!({ "deadline_ms": 500 }));
    client.call("step_in_targets", &serde_json::json!({}));
    client.call(
        "step_in",
        &serde_json::json!({ "deadline_ms": 500, "target": 42 }),
    );
    client.call("step_out", &serde_json::json!({ "deadline_ms": 500 }));
    client.call("continue_", &serde_json::json!({ "deadline_ms": 500 }));
    client.call("pause", &serde_json::json!({ "deadline_ms": 500 }));
    client.call("resume", &serde_json::json!({}));
    // the fake has no stops left, so these are the three shapes a wait has when
    // it produced no stop: the deadline passed, the program ran out with a
    // thread still held, and the program is over. only the last of them ends it
    client.call("wait", &serde_json::json!({ "deadline_ms": 500 }));
    client.call("wait", &serde_json::json!({ "deadline_ms": 500 }));
    client.call("wait", &serde_json::json!({ "deadline_ms": 500 }));

    // last, and `tool_order` says so too. answers are found by their position
    // among the calls, so one added in the middle moves every answer after it —
    // this is the same tool as above with the guarantee traded away, which is
    // the only route to a live frame being applied rather than refused
    client.call(
        "replace_code",
        &serde_json::json!({ "file": "/tmp/fake.py", "even_under_a_live_frame": true }),
    );

    for (tool, arguments) in extra {
        client.call(tool, arguments);
    }

    // a method this server does not implement, under an id the test can find
    client.under(&serde_json::json!(9_001), "completion/complete");
    client.call("terminate", &serde_json::json!({ "graceful": true }));
    client.call("terminate", &serde_json::json!({}));
    // with the launched program gone, one already running, and given back
    client.call("attach", &serde_json::json!({ "pid": ATTACHED_PID }));
    client.call("detach", &serde_json::json!({}));

    let Client { writes, reads, .. } = client;
    drop(writes);
    served
        .join()
        .expect("the server did not panic")
        .expect("the server served the whole conversation");

    Transcript {
        messages: reads.seen,
    }
}

/// `params`, as a 2026-07-28 request carries them
fn stateless(params: &serde_json::Value) -> serde_json::Value {
    let mut params = params.clone();
    params["_meta"] = serde_json::json!({
        "io.modelcontextprotocol/protocolVersion": bpd_mcp::PROTOCOL_VERSION,
        "io.modelcontextprotocol/clientCapabilities": {},
        "io.modelcontextprotocol/clientInfo": { "name": "coverage", "version": "0" },
    });
    params
}

/// an MCP client, talking to the server over a pipe
struct Client {
    writes: std::io::PipeWriter,
    reads: Messages,
    seq: i64,
}

impl Client {
    /// send a request and read until its answer arrives
    fn ask(&mut self, method: &str, params: &serde_json::Value) -> serde_json::Value {
        self.seq += 1;
        let id = serde_json::json!(self.seq);
        self.write(&serde_json::json!({
            "jsonrpc": "2.0", "id": id, "method": method, "params": stateless(params),
        }));
        self.reads.answer_to(&id)
    }

    /// call one tool, naming the session the way an agent copies it
    ///
    /// every tool but the ones that make or list a session requires the handle,
    /// and the fake's one session is the handle `launch` answered with
    fn call(&mut self, tool: &str, arguments: &serde_json::Value) -> serde_json::Value {
        let mut arguments = arguments.clone();
        if !["launch", "attach", "sessions"].contains(&tool)
            && let Some(given) = arguments.as_object_mut()
        {
            given
                .entry("session")
                .or_insert_with(|| session().handle().into());
        }
        self.ask(
            "tools/call",
            &serde_json::json!({ "name": tool, "arguments": arguments }),
        )
    }

    /// send a request under an id of the caller's choosing
    fn under(&mut self, id: &serde_json::Value, method: &str) -> serde_json::Value {
        self.write(&serde_json::json!({
            "jsonrpc": "2.0", "id": id, "method": method, "params": stateless(&serde_json::json!({})),
        }));
        self.reads.answer_to(id)
    }

    fn write(&mut self, message: &serde_json::Value) {
        writeln!(self.writes, "{message}").expect("the server is reading");
        self.writes.flush().expect("the server is reading");
    }
}

/// everything the server said
struct Transcript {
    messages: Vec<serde_json::Value>,
}

impl Transcript {
    /// the parsed result of the first successful call of one tool
    fn result_of(&self, tool: &str) -> serde_json::Value {
        let index = self.call_index(tool);
        let message = self
            .messages
            .get(index)
            .unwrap_or_else(|| panic!("nothing answered `{tool}`"));
        assert_eq!(
            message["result"]["isError"], false,
            "`{tool}` failed: {message}"
        );
        let text = message["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("`{tool}` answered with no text: {message}"));
        serde_json::from_str(text)
            .unwrap_or_else(|error| panic!("`{tool}` answered with {text}: {error}"))
    }

    /// which message answered the first call of one tool
    ///
    /// the calls go out in order and the answers come back in order, so the nth
    /// `tools/call` answer is the nth tool. the transcript does not carry the
    /// request, so this counts the tool results rather than searching them
    fn call_index(&self, tool: &str) -> usize {
        let order = tool_order();
        let wanted = order
            .iter()
            .position(|name| *name == tool)
            .unwrap_or_else(|| panic!("`{tool}` is not in the conversation"));
        self.messages
            .iter()
            .enumerate()
            .filter(|(_, message)| message["result"]["content"].is_array())
            .map(|(index, _)| index)
            .nth(wanted)
            .unwrap_or_else(|| panic!("only {} tools were answered", self.messages.len()))
    }

    /// whether one answer to a tool call carried all of these
    ///
    /// the answers are read back as json and written out compactly, so a needle
    /// is about what an answer **holds** rather than about how it was indented.
    /// all of them have to be in the same answer: a fact is carried by the call
    /// it rode on, and two halves in two answers is not one report arriving
    fn answered(&self, needles: &[&str]) -> bool {
        self.messages
            .iter()
            .filter_map(|message| message["result"]["content"][0]["text"].as_str())
            .filter_map(|text| serde_json::from_str::<serde_json::Value>(text).ok())
            .any(|answer| {
                let compact = answer.to_string();
                needles.iter().all(|needle| compact.contains(needle))
            })
    }

    /// every tool call that reported a failure, with what it said
    fn failures(&self) -> Vec<String> {
        self.messages
            .iter()
            .filter(|message| message["result"]["isError"] == true)
            .map(|message| {
                message["result"]["content"][0]["text"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string()
            })
            .collect()
    }

    /// the JSON-RPC error answered under one id
    fn error_of(&self, id: &serde_json::Value) -> Option<serde_json::Value> {
        self.messages
            .iter()
            .find(|message| &message["id"] == id && message.get("error").is_some())
            .map(|message| message["error"].clone())
    }
}

/// the one place this fake can watch
fn watched_place() -> bpd_core::watch::Place {
    bpd_core::watch::Place {
        id: "place-1".to_string(),
        key: "total".to_string(),
        holder: bpd_core::watch::Holder::Module {
            name: "fake".to_string(),
        },
    }
}

/// the tools the conversation calls, in order
fn tool_order() -> Vec<&'static str> {
    vec![
        "launch",
        "set_breakpoints",
        "set_exception_breakpoints",
        "set_catchpoints",
        "debug_children",
        "sessions",
        "threads",
        "stop_the_world",
        "stack",
        "record",
        "trail",
        "recompositions",
        "watch_recompositions",
        "just_my_code",
        "retainers",
        "variables",
        "facts",
        "template_context",
        "evaluate",
        "set_variable",
        "data_breakpoint_info",
        "data_breakpoint_info",
        "set_data_breakpoints",
        "set_next_statement",
        "restart_frame",
        "replace_code",
        "state",
        "diff",
        "run_script",
        "step_over",
        "step_in_targets",
        "step_in",
        "step_out",
        "continue_",
        "pause",
        "resume",
        "wait",
        "wait",
        "wait",
        // the replacement asked for under a live frame, last so that it moves
        // nothing above it
        "replace_code",
    ]
}

#[test]
fn a_blind_spot_is_carried_beside_the_children_rather_than_instead_of_them() {
    // parity with DAP, where the same fact arrives as an `important` output
    // event. an agent that read `started` without this would conclude from an
    // empty list that the program has no children — which is exactly what this
    // message exists to stop
    let stepped = drive(&Asked::default()).result_of("step_over");
    let unseen = &stepped["spawned"]["cannot_see"][0];

    assert_eq!(
        unseen["silence_is_not_evidence"], true,
        "the one field an agent has to act on was not there: {stepped}"
    );
    assert!(
        unseen["says"]
            .as_str()
            .is_some_and(|says| says.contains("3.14")),
        "the message has to name the release where this is visible: {unseen}"
    );
    assert!(
        stepped["spawned"]["started"].is_array(),
        "the blind spot goes beside the children, not instead of them: {stepped}"
    );
}

#[test]
fn a_child_the_program_started_is_carried_on_the_answer_that_saw_it() {
    // parity with DAP, where the same fact arrives as an `output` event. MCP
    // has no event stream — the server writes nothing that is not an answer —
    // so it rides on the answer of the call the program was running during
    let stepped = drive(&Asked::default()).result_of("step_over");
    let spawned = &stepped["spawned"];
    assert!(
        spawned.is_object(),
        "the program started a child during this call and the answer was {stepped}"
    );

    let started = &spawned["started"][0];
    assert_eq!(started["arguments"][1], mark::CHILD);
    assert_eq!(started["event"], "_posixsubprocess.fork_exec");

    // its own key rather than under `logged`. an agent that found it there
    // would reasonably read it as a logpoint having fired, and the same answer
    // really does carry logpoint records — so what is checked is that the child
    // is not among them rather than that there are none
    assert!(
        !stepped["logged"].to_string().contains(mark::CHILD),
        "a child was reported among the log records: {stepped}"
    );

    // the two fields an agent decides on. `certain` is why the verdict is not a
    // boolean — bpd reads an argument vector, so it can be sure a child runs
    // this interpreter and cannot be sure what a launcher will do
    assert_eq!(started["certain"], true);

    // and whether a session is going to be opened on it. this child is one bpd
    // was told to take up, so an agent told otherwise would decline to set the
    // breakpoints that are the only reason the child is held — and would then
    // be handed the child under `attached` anyway
    assert_eq!(
        started["taking_up"], true,
        "the child is being taken up as a session of its own: {started}"
    );
    assert!(
        started["debugged"].is_null(),
        "`debugged` was a constant `false` and is gone. a key that kept the \
         name and changed its meaning would be read by every agent written \
         against the old one: {started}"
    );

    let says = started["says"]
        .as_str()
        .unwrap_or_else(|| panic!("the sentence a person is shown is missing: {started}"));
    assert!(
        says.contains(mark::TAKING_UP),
        "the sentence a person is shown has to be here too, and has to agree \
         with the field beside it, or an agent and a human reading the same \
         session read different things: {says}"
    );
    assert!(
        !says.contains("not debugging"),
        "the session that joins is in the same answer: {says}"
    );
}

#[test]
fn everything_the_debugger_says_really_reaches_the_agent() {
    // the half of the parity rule a trait could not hold. `bpd_core::Reporting`
    // has no default bodies, so an implementation of it has to exist — and an
    // empty one satisfies that. what fails an empty one is this: the fake says
    // one of everything, and the claim in `bpd_mcp::carriage_of` is read against
    // what the agent was really answered
    let told = everything_said();

    for said in Told::ALL {
        match carriage_of(said) {
            // never this server's answer, and `crates/bpd/tests/parity.rs` is
            // where that is stated: it writes nothing that is not an answer to
            // something the client asked
            Carried::Pushed(where_it_goes) => panic!(
                "MCP claims to push `{}` as {where_it_goes}, and this server has \
                 no event stream to push it on",
                said.name()
            ),
            Carried::Pulled(where_it_goes) => assert!(
                shown(said, &told),
                "`{}` is said to be handed over on {where_it_goes}, and driving \
                 the server never carried it. a fact that is kept and never \
                 handed over is one an agent is never told, and it looks exactly \
                 like this from outside — which is why it is read here rather \
                 than believed",
                said.name()
            ),
            Carried::Nowhere { why } => assert!(
                !shown(said, &told),
                "`{}` is said to reach no agent — {why} — and driving the server \
                 carried it anyway",
                said.name()
            ),
        }
    }
}

/// what the agent is answered across both ways the program can end
///
/// two conversations rather than one, because the two outcomes that end a
/// program cannot both happen to it. the answers are read together, and each
/// check below names something distinctive enough that the two cannot be
/// confused
fn everything_said() -> Transcript {
    let mut messages = drive(&Asked::default()).messages;
    messages.extend(drive_with(&Asked::default(), &[], Told::Ended).messages);
    Transcript { messages }
}

/// what would show one thing the debugger says reached an agent
///
/// exhaustive and with no catch-all arm, so a fact added to the core does not
/// compile here until someone says what its arrival looks like. it is
/// deliberately not the table in `bpd_mcp::coverage`: that one says where the
/// server *would* put it, and this is read against what it really answered —
/// saying it is reached is not the same as reaching it
///
/// every one of them is looked for in an **answer**, which is the whole of what
/// "reached by a pull" has to mean here. that no message is anything but an
/// answer is `a_control_tool_returns_the_stop_it_produced_and_nothing_arrives_as_an_event`
fn shown(said: Told, told: &Transcript) -> bool {
    match said {
        Told::Logged => told.answered(&["\"logged\"", mark::LOGGED]),
        Told::Pausing => {
            told.answered(&["\"pause_armed_while_running\"", &mark::RUNNING.to_string()])
        }
        Told::Spawned => told.answered(&["\"spawned\"", "\"started\"", mark::CHILD]),
        // `silence_is_not_evidence` is the field an agent acts on, and it goes
        // beside the children rather than instead of them
        Told::BlindSpot => told.answered(&["\"cannot_see\"", "\"silence_is_not_evidence\":true"]),
        Told::Attached => told.answered(&["\"attached\"", &mark::JOINED.to_string()]),
        Told::Missed => told.answered(&["\"missed\"", mark::MISSED]),
        // its own key, with the records whole under it. the fake's own ring
        // names its scope differently, so the mark can only be the pulled one
        Told::Recomposed => told.answered(&["\"recompositions\"", "\"records\"", mark::RECOMPOSED]),
        // its own key, with the sentence and the write as data under it
        Told::Unheld => told.answered(&["\"unheld_writes\"", "\"says\"", mark::UNHELD]),
        Told::Stopped => told.answered(&["\"outcome\":\"stopped\""]),
        // the code, the field, **and** the reason. the exit `ran` makes is one
        // whose output is still being written, and an agent handed the code
        // alone would read every later line as part of a run that had ended
        Told::Exited => told.answered(&[
            "\"outcome\":\"exited\"",
            &format!("\"exit_code\":{}", mark::EXIT_CODE),
            "\"output_complete\":false",
            mark::STILL_WRITING,
        ]),
        Told::Finishing => told.answered(&[
            "\"outcome\":\"finishing\"",
            &mark::HELD_AT_THE_END.to_string(),
        ]),
        // deliberately with no `exit_code` field at all, which is checked by
        // `crates/bpd_mcp/tests/ended.rs` — here it only has to have arrived
        Told::Ended => told.answered(&["\"outcome\":\"ended\""]),
        Told::StillRunning => told.answered(&[
            "\"outcome\":\"timed_out\"",
            &format!("\"waited_ms\":{}", mark::WAITED_MS),
        ]),
    }
}

/// a run record of the fake's ring, mapped
fn recomposition() -> bpd_core::TraceRecord {
    let at = |line: u32| bpd_core::Location {
        file: "/src/app.by".to_string(),
        line,
        generated: Some(bpd_core::Located {
            file: std::path::PathBuf::from("/tmp/build/app.py"),
            line: line + 32,
        }),
        reason: None,
    };
    bpd_core::TraceRecord::Run {
        runtime: 0,
        frame: 3,
        scope: 5,
        parent: Some(0),
        name: "Counter".to_string(),
        defined: at(9),
        called: Some(at(24)),
        key: None,
        origin: bpd_core::Origin::Itself,
        causes: vec![bpd_core::Cause::Args {
            parameter: "step".to_string(),
            old: "1".to_string(),
            new: "2".to_string(),
            compared: true,
        }],
        skipped: Vec::new(),
        disposed: Vec::new(),
        elapsed_ns: 12_345,
    }
}

#[test]
fn the_ring_and_its_edge_reach_an_agent_and_a_watched_record_rides_the_next_answer() {
    // the answer is the ring whole with the count beside it, and the pulled
    // record is the whole record under its own key with the bound said — an
    // agent reading either without the count would take what it holds for
    // everything there was
    let told = drive(&Asked::default());
    let ring = told.result_of("recompositions");
    assert_eq!(ring["records"]["dropped"], 12, "{ring}");
    assert_eq!(ring["records"]["kept"][0]["record"], "run", "{ring}");
    assert_eq!(
        ring["records"]["kept"][0]["defined"]["generated"]["line"], 41,
        "the generated location is beside the `.by` one: {ring}"
    );
    assert_eq!(ring["format"], 1, "{ring}");
    assert!(
        ring["says"]
            .as_str()
            .is_some_and(|said| said.contains("not where the trace began")),
        "an agent cannot see an elision a person would: {ring}"
    );

    let watching = told.result_of("watch_recompositions");
    assert_eq!(watching["watching"], true, "{watching}");

    assert!(
        told.answered(&[
            "\"recompositions\"",
            "\"dropped\":3",
            "dropped in the program",
            "\"declared_name\":\"count\"",
            mark::RECOMPOSED,
        ]),
        "the record `say` makes rides the answer to the call it arrived during, \
         whole, with the gap the agent's queue left ahead of it counted and said"
    );
}

#[test]
fn the_conversation_calls_every_tool_this_server_offers() {
    // a tool nobody calls is a tool nothing checks. `terminate` is called last,
    // with `attach` and `detach` after it, and none of them is in the ordered
    // list, because the extra calls come before them
    let called: BTreeSet<&str> = tool_order()
        .into_iter()
        .chain(["terminate", "attach", "detach"])
        .collect();
    let offered: BTreeSet<&str> = tools().iter().map(|tool| tool.name).collect();
    assert_eq!(
        offered.difference(&called).collect::<Vec<_>>(),
        Vec::<&&str>::new(),
        "a tool is offered and the coverage conversation never calls it"
    );
}

/// the messages the server writes, read one line at a time
struct Messages {
    input: BufReader<std::io::PipeReader>,
    seen: Vec<serde_json::Value>,
}

impl Messages {
    fn new(input: std::io::PipeReader) -> Self {
        Self {
            input: BufReader::new(input),
            seen: Vec::new(),
        }
    }

    fn answer_to(&mut self, id: &serde_json::Value) -> serde_json::Value {
        loop {
            let mut line = String::new();
            let read = self
                .input
                .read_line(&mut line)
                .expect("the server is writing");
            assert_ne!(
                read, 0,
                "the server hung up mid-conversation: {:#?}",
                self.seen
            );
            let message: serde_json::Value = serde_json::from_str(line.trim())
                .unwrap_or_else(|error| panic!("the server wrote {line:?}: {error}"));
            self.seen.push(message.clone());
            if &message["id"] == id {
                return message;
            }
        }
    }
}

// ---- the fake session -----------------------------------------------------

/// a session that answers everything and records what it was asked
struct Fake {
    asked: Asked,
    /// which of the two ways a program can end this one ends
    ending: Told,
    /// where the launched program's output went, which a program attached to
    /// afterwards is given too
    output: Option<Arc<dyn ProgramOutput>>,
}

struct FakeSession {
    asked: Asked,
    held: Vec<Stop>,
    /// stops still to come, innermost first
    remaining: Vec<Stop>,
    /// what a wait is answered with once there are no stops left, in order
    ///
    /// the last one repeats, so a conversation that goes on asking gets the
    /// same answer rather than a program that comes back to life
    over: Vec<Told>,
    /// whether the reports have been made, which happens once
    said: bool,
    output: Arc<dyn ProgramOutput>,
}

impl Launcher for Fake {
    /// the same session, as a program attached to rather than launched
    ///
    /// what is under test is the route: that the tool reaches the launcher
    /// with the pid it was given, and a detach the session. that a real
    /// interpreter is attached to and given back is `crates/bpd/tests/mcp.rs`
    fn attach(&mut self, pid: u32) -> Result<Box<dyn Session>, Failed> {
        self.asked
            .lock()
            .expect("the recorder is not poisoned")
            .attached
            .push(pid);
        let output = self
            .output
            .clone()
            .expect("the conversation attaches after it has launched");
        Ok(self.session(output))
    }

    fn launch(
        &mut self,
        configuration: &Configuration,
        output: Arc<dyn ProgramOutput>,
    ) -> Result<Started, Failed> {
        self.asked
            .lock()
            .expect("the recorder is not poisoned")
            .launchers
            .push(configuration.launcher);
        self.output = Some(Arc::clone(&output));
        Ok(Started::Stopped(self.session(output)))
    }
}

impl Fake {
    fn session(&self, output: Arc<dyn ProgramOutput>) -> Box<dyn Session> {
        Box::new(FakeSession {
            asked: Arc::clone(&self.asked),
            held: vec![stop_at(1, StopReason::Entry)],
            // a deadline that passes and a program that runs out with threads
            // still held are both things a real one does before it ends, and
            // neither ends it — so both come before whichever ending this
            // conversation is driving
            over: vec![Told::StillRunning, Told::Finishing, self.ending],
            said: false,
            // innermost first, so `pop` hands them out in order
            remaining: vec![
                stop_at(
                    6,
                    StopReason::Paused {
                        file: "/tmp/fake.py".to_string(),
                        line: 8,
                    },
                ),
                stop_at(
                    5,
                    StopReason::Breakpoint {
                        breakpoints: vec![1],
                        file: "/tmp/fake.py".to_string(),
                        line: 3,
                    },
                ),
                stepped(4, bpd_core::StepKind::Out, 7),
                stepped(3, bpd_core::StepKind::In, 6),
                stepped(2, bpd_core::StepKind::Over, 4),
            ],
            output,
        })
    }
}

/// the pid the conversation attaches to
const ATTACHED_PID: u32 = 4243;

fn stop_at(number: u64, reason: StopReason) -> Stop {
    Reported {
        stop: number,
        thread: THREAD,
        reason,
        holding: Vec::new(),
        taken_off: None,
    }
    .in_session(session())
}

fn stepped(number: u64, kind: bpd_core::StepKind, line: u32) -> Stop {
    stop_at(
        number,
        StopReason::Stepped {
            kind,
            file: "/tmp/fake.py".to_string(),
            line,
        },
    )
}

/// what a fake session answers a debug script with
///
/// the shape rather than the substance: that a script really drives a real
/// interpreter is `crates/bpd_engine/tests/scripts.rs`. what is under test here
/// is that the tool reaches the session with the tree the client wrote, and
/// that the whole transcript comes back
fn transcript(stop: u64, script: &bpd_core::Script) -> bpd_core::Transcript {
    bpd_core::Transcript {
        at_most: script.at_most(),
        bytes: 120,
        records: vec![Record {
            step: "1".to_string(),
            at: At::of(&stop_at(stop, StopReason::Entry)),
            did: Did::Logged {
                note: "the fake ran it".to_string(),
            },
        }],
        rebound: Vec::new(),
        outcome: Outcome::Ran,
    }
}

/// what a fake session answers a state query with
///
/// the shape rather than the substance: that a query really reads a real
/// interpreter, and that it agrees with the tree walk, is
/// `crates/bpd_engine/tests/queries.rs`. what is under test here is that the
/// tool reaches the session with the query the client wrote, and that the whole
/// answer including its id comes back
fn snapshot(stop: u64, query: &bpd_core::StateQuery) -> bpd_core::Snapshot {
    bpd_core::Snapshot {
        id: bpd_core::SnapshotId {
            stop,
            digest: format!("{stop}{stop}ff"),
        },
        state: bpd_core::State {
            stop,
            thread: THREAD,
            reason: StopReason::Entry,
            frames: vec![bpd_core::FrameState {
                frame: Frame {
                    id: FrameId { stop, depth: 0 },
                    file: "/tmp/fake.py".to_string(),
                    line: 3,
                    mapping: None,
                    kind: bpd_core::FrameKind::Python {
                        function: "main".to_string(),
                        first_line: 1,
                        restartable: true,
                    },
                },
                source: None,
                scopes: query
                    .scopes
                    .iter()
                    .map(|scope| bpd_core::ScopeState {
                        scope: *scope,
                        entries: vec![Entry {
                            name: "total".to_string(),
                            value: integer("1"),
                        }],
                        unbound: Vec::new(),
                        unreadable: Vec::new(),
                        omitted: Vec::new(),
                    })
                    .collect(),
            }],
            depth: 1,
            values: query
                .expressions
                .iter()
                .map(|wanted| bpd_core::Answer {
                    expression: wanted.expression.clone(),
                    frame: wanted.frame,
                    result: Evaluated::Value {
                        value: integer("9"),
                    },
                })
                .collect(),
            left_out: Vec::new(),
            mode: Mode::NonStop,
            bytes: 120,
        },
    }
}

fn integer(text: &str) -> Value {
    Value {
        kind: "int".to_string(),
        content: Content::Int {
            text: text.to_string(),
            omitted: None,
        },
    }
}

impl Session for FakeSession {
    fn held(&self) -> Vec<Stop> {
        self.held.clone()
    }

    /// one session, over a program bpd started
    fn sessions(&self) -> Vec<bpd_core::Joined> {
        vec![bpd_core::Joined {
            session: session(),
            ours: true,
            held: self.held.clone(),
            exit: None,
        }]
    }

    /// this fake's program never ends: the whole conversation it drives happens
    /// against one that is there, and a fake that claimed an exit would answer
    /// every refusal with the wrong one of the two reasons
    fn reachable(&self, _: SessionId) -> Result<(), Failed> {
        // it has one front end, so nobody else is setting a session up
        Ok(())
    }

    fn ended(&self, _session: Option<SessionId>) -> Option<Exit> {
        None
    }

    fn terminate(&mut self, _session: Option<SessionId>) -> Result<(), Failed> {
        self.held.clear();
        Ok(())
    }

    fn ask_to_end(&mut self, _session: Option<SessionId>) -> Result<(), Failed> {
        self.asked
            .lock()
            .expect("the recorder is not poisoned")
            .asked_to_end = true;
        Ok(())
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one arm per capability of the core, which is what makes a \
                  capability the fake does not answer a compile error here too"
    )]
    fn dispatch(
        &mut self,
        asked: Addressed,
        reporting: &mut dyn Reporting,
    ) -> Result<Response, Failed> {
        let Addressed { session, request } = asked;
        self.record(&request);
        self.asked
            .lock()
            .expect("the recorder is not poisoned")
            .addressed
            .push((request.name(), session));

        // everything a running program says arrives while it is running, so a
        // wait is where all of it is reported. the fake says one of each, once,
        // which puts the server's route for every one of them in this
        // conversation rather than leaving it to a test that needs a real
        // interpreter to fork
        if matches!(request, Request::Wait { .. }) && !self.said {
            self.said = true;
            say(reporting);
        }

        Ok(match request {
            Request::SetBreakpoints { breakpoints } => Response::BreakpointsResolved {
                resolved: breakpoints
                    .iter()
                    .map(|breakpoint| Resolved {
                        waiting_for: None,
                        id: breakpoint.id,
                        binding: Binding::Bound {
                            line: breakpoint.line,
                            sites: vec![Site {
                                qualname: "main".to_string(),
                                first_line: 1,
                                offset: 0,
                            }],
                            evaluation: Evaluation::Expression,
                        },
                    })
                    .collect(),
            },
            // armed, on the one event it names. that a real interpreter
            // checks the name and holds the program is
            // `crates/bpd_engine/tests/catchpoints.rs`
            Request::SetCatchpoints { catchpoints } => {
                assert_eq!(
                    Some(&catchpoints),
                    surface().iter().find_map(|request| match request {
                        Request::SetCatchpoints { catchpoints } => Some(catchpoints),
                        _ => None,
                    }),
                    "the catchpoint reached the session with less than the agent sent"
                );
                Response::CatchpointsSet {
                    resolved: catchpoints
                        .iter()
                        .map(|catchpoint| bpd_core::CatchResolved {
                            id: catchpoint.id,
                            arming: bpd_core::Arming::Armed {
                                covers: vec![catchpoint.event.clone()],
                                interpreter: "3.14".to_string(),
                                evaluation: Evaluation::Expression,
                            },
                        })
                        .collect(),
                }
            }
            Request::SetExceptionBreakpoints {
                raised,
                uncaught,
                classes,
            } => {
                self.asked
                    .lock()
                    .expect("the recorder is not poisoned")
                    .classes
                    .clone_from(&classes);
                Response::ExceptionBreakpoints(bpd_core::ExceptionBreakpoints {
                    raised,
                    uncaught,
                    classes: classes
                        .into_iter()
                        .map(|rule| bpd_core::ArmedClass {
                            rule,
                            found: bpd_core::ClassFound::Class,
                        })
                        .collect(),
                })
            }
            Request::DebugChildren { on } => Response::DebuggingChildren { on },
            Request::Run { .. } => {
                self.output
                    .wrote(bpd_mcp::Stream::Stdout, "the program said this\n");
                self.held.clear();
                Response::Ran(self.next_stop())
            }
            Request::Wait { .. } => Response::Ran(self.next_stop()),
            Request::Resume { .. } | Request::Step { .. } => {
                self.held.clear();
                Response::Resumed {
                    threads: vec![THREAD],
                }
            }
            Request::Pause => Response::Pausing {
                running: vec![THREAD],
            },
            Request::Detach => Response::Detached,
            Request::Threads { settle } => Response::Threads(Threads {
                threads: vec![bpd_core::ThreadState {
                    thread: THREAD,
                    held: self.held.first().map(|stop| stop.stop),
                    at: None,
                    progress: bpd_core::Progress::Held,
                }],
                settle,
                mode: Mode::NonStop,
            }),
            Request::StopTheWorld { .. } => Response::WorldStopped(WorldStopped {
                held: vec![THREAD],
                native: Vec::new(),
            }),
            Request::Stack { stop, .. } => Response::Stack(stack(stop)),
            Request::TemplateContext { .. } => Response::TemplateContext(template_context()),
            Request::Variables { .. } => Response::Variables(Variables {
                entries: vec![Entry {
                    name: "total".to_string(),
                    value: integer("1"),
                }],
                unbound: Vec::new(),
                unreadable: Vec::new(),
                omitted: Vec::new(),
                mode: Mode::NonStop,
            }),
            Request::Facts { names, .. } => Response::Facts(bpd_core::Facts {
                proved: names
                    .iter()
                    .map(|name| bpd_core::Fact {
                        name: name.clone(),
                        scope: bpd_core::Scope::Local,
                        observed: bpd_core::Observed::IsInt {
                            text: "1".to_string(),
                        },
                        stability: bpd_core::Stability::Permanent,
                    })
                    .collect(),
                silent: Vec::new(),
                mode: Mode::NonStop,
            }),
            Request::Evaluate { .. } | Request::SetVariable { .. } => {
                Response::Evaluated(Evaluated::Value {
                    value: integer("9"),
                })
            }
            // both jumps answer the same shape, and the fake answers the
            // interesting one: a breakpoint on the destination that will not
            // fire for this pass, and a local the move bound to `None`. that a
            // real interpreter really moves is
            // `crates/bpd_engine/tests/jumps.rs`
            Request::SetNextStatement { line, .. } => Response::Jumped(bpd_core::Jumped {
                at: bpd_core::Where {
                    file: "/tmp/fake.py".to_string(),
                    line,
                    function: "main".to_string(),
                },
                outcome: bpd_core::Jump::Moved {
                    from: 3,
                    bound_to_none: vec!["total".to_string()],
                    unannounced: vec![1],
                    // an exception the move threw away, because that note is
                    // conditional too
                    discarding: vec![bpd_core::PythonError {
                        kind: "ValueError".to_string(),
                        message: "in flight".to_string(),
                        traceback: Vec::new(),
                    }],
                },
                mode: Mode::NonStop,
            }),
            // arranged rather than refused, because that is the branch whose
            // notes an agent acts on: it says the thread was **let go**, which
            // is the one thing about this tool an agent cannot see and would
            // otherwise assume the opposite of
            Request::RestartFrame { .. } => {
                Response::Restarted(bpd_core::Restarted::Arranged(bpd_core::Restarting {
                    frame: bpd_core::Where {
                        file: "/tmp/fake.py".to_string(),
                        line: 3,
                        function: "work".to_string(),
                    },
                    exit_line: 5,
                    caller: bpd_core::Where {
                        file: "/tmp/fake.py".to_string(),
                        line: 1,
                        function: "main".to_string(),
                    },
                    // a frame that really was inside a block and really does
                    // hold a finaliser, because both notes are conditional now
                    // and a fixture that was neither would assert nothing
                    inside_a_block: true,
                    finalising: vec!["conn".to_string()],
                    disturbed: vec!["got".to_string()],
                    bound_to_none: vec!["later".to_string()],
                    discarding: vec![bpd_core::PythonError {
                        kind: "ValueError".to_string(),
                        message: "in flight".to_string(),
                        traceback: Vec::new(),
                    }],
                    unannounced: vec![1],
                    mode: Mode::NonStop,
                }))
            }
            // the fake applies, so that what the renderer says about a
            // replacement that really happened is under test: which functions
            // moved, how many objects held each, and which breakpoints had to be
            // bound again. the refused shape is what the DAP coverage drives, and
            // that a real interpreter really replaces code is
            // `crates/bpd_engine/tests/replacement.rs`
            Request::Record { on, .. } => Response::Recording {
                on,
                held: 3,
                // a window that has dropped entries, because that is the half a
                // front end can leave out with nothing failing — a trail whose
                // start is not where the recording began reads as the whole run
                dropped: 12,
            },
            Request::Trail => Response::Trail(bpd_core::Trail {
                went: vec![bpd_core::Visited {
                    file: "/src/app.py".to_string(),
                    line: 12,
                    function: "handle".to_string(),
                    thread: THREAD,
                    held: Some(bpd_core::Kept::whole(Vec::new())),
                }],
                dropped: 12,
                recording: true,
                window: 100_000,
            }),
            // a ring that dropped records, for the reason the trail has: an
            // answer whose oldest entry is not where the trace began reads as
            // the whole history without the count. the record is named
            // differently from the one `say` makes, so that the mark can only
            // turn up on the pulled key
            Request::Recompositions => Response::Recompositions(bpd_core::Recompositions {
                format: 1,
                runtimes: 1,
                tracing: true,
                records: bpd_core::Kept::counted(vec![recomposition()], 12),
                mode: Mode::NonStop,
            }),
            Request::WatchRecompositions { on } => Response::WatchingRecompositions { on },
            Request::DataBreakpointInfo { .. } => {
                Response::DataBreakpointInfo(bpd_core::watch::Watchable::Place {
                    place: watched_place(),
                })
            }
            Request::SetDataBreakpoints { breakpoints } => Response::DataBreakpointsResolved {
                resolved: breakpoints
                    .iter()
                    .map(|breakpoint| Resolved {
                        id: breakpoint.id,
                        binding: Binding::Watching {
                            place: watched_place(),
                            evaluation: Evaluation::Expression,
                        },
                        waiting_for: None,
                    })
                    .collect(),
            },
            Request::StepInTargets { .. } => {
                Response::StepInTargets(vec![bpd_core::StepInTarget {
                    offset: 42,
                    label: "add".to_string(),
                    line: 4,
                    columns: Some((5, 14)),
                }])
            }
            Request::JustMyCode { on } => Response::JustMyCode(bpd_core::JustMyCode {
                on,
                libraries: vec!["/usr/lib/python3.14".to_string()],
            }),
            Request::Retainers { .. } => Response::Retainers(bpd_core::Retainers {
                of: "a list holding 1".to_string(),
                found: vec![bpd_core::Retainer {
                    kind: "dict".to_string(),
                    described: "a dict holding 3".to_string(),
                    through: Some("the value under `session`".to_string()),
                }],
                // always carried, because a front end that dropped it would
                // turn this into a narrower question's answer without failing
                coverage: bpd_core::Coverage {
                    untracked: "objects the collector does not track never appear here".to_string(),
                    not_python: "a reference held by C or rust cannot be found, bpd's own included"
                        .to_string(),
                    mode: Mode::NonStop,
                },
            }),
            Request::ReplaceCode {
                files,
                remap,
                retranspiled,
                even_under_a_live_frame,
            } if even_under_a_live_frame =>
            // the trade, taken. a front end that carried the flag and dropped
            // the report would make it for its user in silence, so the fake
            // answers with the one thing that says it was made
            {
                Response::Replaced(bpd_core::Replacements {
                    files: files
                        .into_iter()
                        .map(|file| bpd_core::Replaced {
                            file,
                            outcome: bpd_core::Replacement::Applied {
                                changed: Vec::new(),
                                unchanged: Vec::new(),
                                still_running: vec![bpd_core::StillRunning {
                                    function: "main".to_string(),
                                    frame: bpd_core::LiveFrame::Thread {
                                        thread: THREAD,
                                        line: 3,
                                        held: Some(1),
                                    },
                                }],
                            },
                        })
                        .collect(),
                    rebound: Vec::new(),
                    remapped: (remap || !retranspiled.is_empty()).then(|| bpd_core::Remapped {
                        directory: std::path::PathBuf::from("/tmp/build"),
                        files: 2,
                        breakpoints: 1,
                    }),
                    mode: Some(Mode::NonStop),
                })
            }
            Request::ReplaceCode { files, remap, .. } => {
                Response::Replaced(bpd_core::Replacements {
                    files: files
                        .into_iter()
                        .map(|file| bpd_core::Replaced {
                            file,
                            outcome: bpd_core::Replacement::Applied {
                                // nothing was live: this is the ordinary
                                // replacement, and its guarantee is that the
                                // process is on one version of the code. the arm
                                // above is the one that traded it away
                                still_running: Vec::new(),
                                changed: vec![bpd_core::Rebound {
                                    function: "main".to_string(),
                                    was_at: 2,
                                    now_at: 5,
                                    objects: 2,
                                }],
                                unchanged: vec!["<module>".to_string()],
                            },
                        })
                        .collect(),
                    // beside the files rather than in one of them: binding walks
                    // down from each file's root code object, so a replacement
                    // that swapped several resolved the whole set again
                    rebound: vec![Resolved {
                        waiting_for: None,
                        id: 1,
                        binding: Binding::Bound {
                            line: 6,
                            sites: vec![Site {
                                qualname: "main".to_string(),
                                first_line: 5,
                                offset: 4,
                            }],
                            evaluation: Evaluation::Always,
                        },
                    }],
                    remapped: remap.then(|| bpd_core::Remapped {
                        directory: std::path::PathBuf::from("/tmp/build"),
                        files: 2,
                        breakpoints: 1,
                    }),
                    mode: Some(Mode::NonStop),
                })
            }
            Request::RunScript { stop, script } => Response::Transcript(transcript(stop, &script)),
            Request::Query { stop, query } => Response::State(snapshot(stop, &query)),
            Request::Diff { before, after } => Response::Difference(bpd_core::difference(
                &snapshot(before.stop, &bpd_core::StateQuery::default()),
                &snapshot(after.stop, &bpd_core::StateQuery::default()),
                &self.held.iter().map(|stop| stop.stop).collect::<Vec<u64>>(),
            )),
        })
    }
}

/// one frame of each kind
///
/// an agent has to be able to tell a frame the interpreter really has from one
/// bpd synthesised over a django template node, and only a stack with both in
/// it shows that it can
fn stack(stop: u64) -> Stack {
    Stack {
        // inside a task, because an empty `scheduled_by` is the half a server
        // can drop with nothing failing — every ordinary stack has one
        in_a_task: true,
        scheduling_cut: false,
        // inside a task, because an empty `scheduled_by` is the half a server
        // can drop with nothing failing — every ordinary stack has one
        scheduled_by: vec![bpd_core::Scheduling {
            file: "/src/app.py".to_string(),
            line: 42,
            function: "schedule".to_string(),
        }],
        frames: vec![
            Frame {
                id: FrameId { stop, depth: 0 },
                file: "/tmp/page.html".to_string(),
                line: 2,
                mapping: None,
                kind: bpd_core::FrameKind::Template {
                    node: "VariableNode".to_string(),
                    python: FrameId { stop, depth: 1 },
                },
            },
            Frame {
                id: FrameId { stop, depth: 1 },
                file: "/tmp/fake.py".to_string(),
                line: 3,
                mapping: None,
                kind: bpd_core::FrameKind::Python {
                    function: "main".to_string(),
                    first_line: 1,
                    restartable: false,
                },
            },
            // a frame of a basedpython build, reported at the `.by` line it
            // came from. what an agent has to be able to reach is where the
            // interpreter really is — see `GENERATED_FROM`
            Frame {
                id: FrameId { stop, depth: 2 },
                file: MAPPED_TO.to_string(),
                line: 11,
                mapping: Some(bpd_core::Mapping::FromSource {
                    generated: bpd_core::Located {
                        file: std::path::PathBuf::from(GENERATED_FROM),
                        line: 14,
                    },
                }),
                kind: bpd_core::FrameKind::Python {
                    function: "main".to_string(),
                    first_line: 1,
                    restartable: true,
                },
            },
        ],
        depth: 3,
        mode: Mode::NonStop,
    }
}

/// two layers holding the same name, which is what a rendering has to show
fn template_context() -> bpd_core::TemplateContext {
    bpd_core::TemplateContext {
        layers: vec![
            bpd_core::ContextLayer {
                index: 0,
                entries: vec![Entry {
                    name: "greeting".to_string(),
                    value: integer("1"),
                }],
                omitted: Vec::new(),
            },
            bpd_core::ContextLayer {
                index: 1,
                entries: vec![Entry {
                    name: "greeting".to_string(),
                    value: integer("2"),
                }],
                omitted: Vec::new(),
            },
        ],
        mode: Mode::NonStop,
    }
}

impl FakeSession {
    /// note what was asked, for the assertions that are about the asking
    fn record(&self, request: &Request) {
        let mut recorder = self.asked.lock().expect("the recorder is not poisoned");
        recorder.requests.push(request.name());
        match request {
            Request::SetBreakpoints { breakpoints } => {
                recorder.breakpoints.extend(breakpoints.iter().cloned());
            }
            Request::Step { target, .. } => recorder.targets.push(*target),
            Request::DataBreakpointInfo { target, .. } => recorder.watched.push(target.clone()),
            Request::SetDataBreakpoints { breakpoints } => recorder.data.clone_from(breakpoints),
            Request::Evaluate {
                detail, statements, ..
            } => {
                recorder.details.push(*detail);
                recorder.statements.push(*statements);
            }
            Request::Variables {
                detail, selection, ..
            } => {
                recorder.details.push(*detail);
                recorder.selections.push(selection.clone());
            }
            Request::SetVariable { detail, .. } => recorder.details.push(*detail),
            Request::Query { query, .. } => recorder.details.push(query.detail),
            _ => {}
        }
    }

    /// the next stop, or the next of the outcomes that are not one
    fn next_stop(&mut self) -> Running {
        match self.remaining.pop() {
            Some(next) => {
                self.held.push(next.clone());
                Running::Stopped {
                    stop: next,
                    rebound: Vec::new(),
                }
            }
            None => {
                let told = if self.over.len() > 1 {
                    self.over.remove(0)
                } else {
                    self.over[0]
                };
                ran_as(told)
            }
        }
    }
}

#[test]
fn the_record_tool_offers_every_depth_and_defaults_to_the_cheap_one() {
    // the facet says an agent can reach this, and a facet is a claim about the
    // tool rather than about the core. the depths differ by a large multiple of
    // a bare run, so a server that hard-coded one would be choosing what its
    // user pays without saying so
    let tool = tools()
        .into_iter()
        .find(|tool| tool.name == "record")
        .expect("the record tool is offered");

    let depth = &tool.schema["properties"]["depth"];
    let offered: Vec<&str> = depth["enum"]
        .as_array()
        .expect("the depths are offered as an enum, so an agent need not know them")
        .iter()
        .map(|one| one.as_str().expect("each is a string"))
        .collect();
    assert_eq!(offered, vec!["where", "frame", "locals", "values"]);

    // and it is **not** required: absent is the cheap depth, because an agent
    // that said nothing has not asked to pay for the expensive one
    let required: Vec<&str> = tool.schema["required"]
        .as_array()
        .expect("the tool has required arguments")
        .iter()
        .map(|one| one.as_str().expect("each is a string"))
        .collect();
    assert!(
        !required.contains(&"depth"),
        "a depth nobody named is the cheap one: {required:?}"
    );
}
