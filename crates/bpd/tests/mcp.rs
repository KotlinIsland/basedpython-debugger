//! `bpd mcp` driven as a real process, against a real interpreter
//!
//! the acceptance for M5. a breakpoint is set, hit, a local read, written and
//! seen by the program, five steps are taken in five tool calls, and a program
//! that never stops is answered with a timeout rather than a hang
//!
//! nothing here takes the server's word for anything it can check another way —
//! the write to a local is proved by the **program's own output**, which is what
//! a `f_locals` write the compiled code never reads would not change
//!
//! the transport is the real one: a child process, newline delimited JSON-RPC on
//! stdin and stdout. that matters more than it looks, because the debuggee's own
//! stdout is on the file descriptor the protocol would be on if it were
//! inherited — a single `print` would make a line of the protocol unreadable,
//! and a test that spoke to the server in-process would never notice

use std::io::{BufRead as _, BufReader, Write as _};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bpd_test::debuggee::{Fixture, line_of};

/// the binary this test run built, not whatever `bpd` is on PATH
const BPD: &str = env!("CARGO_BIN_EXE_bpd");

/// how long a test waits for the server to say something
const PATIENCE: Duration = Duration::from_mins(1);

/// how long a control tool is given when the program really is going to stop
const GENEROUS: u64 = 30_000;

/// a program with a local worth writing to, a marker after the breakpoint, and
/// enough plain statements after it to step over
const PROGRAM: &str = r#"import sys


def work(seed):
    total = seed + 1
    doubled = total * 2
    return total, doubled


def main():
    total, doubled = work(1)
    first = 1
    second = first + 1
    third = second + 1
    print("total", total, flush=True)
    print("doubled", doubled, flush=True)
    sys.exit(3)


main()
"#;

#[test]
fn a_breakpoint_is_hit_a_local_is_written_and_five_steps_cost_five_calls() {
    let fixture = Fixture::new("mcpped", PROGRAM);
    let mut client = Client::start();

    let ready = client.ask(
        "initialize",
        &serde_json::json!({ "protocolVersion": bpd_mcp::LEGACY_VERSION }),
    );
    assert_eq!(ready["result"]["serverInfo"]["name"], "bpd");
    assert!(
        ready["result"]["instructions"]
            .as_str()
            .expect("a server says what it is")
            .contains("deadline_ms"),
        "the instructions are one of the two surfaces an agent always sees: {ready}"
    );

    let launched = client.call(
        "launch",
        &serde_json::json!({ "program": fixture.path(), "python": interpreter() }),
    );
    // every program is held before its first statement, which is how a
    // breakpoint binds against a real interpreter rather than against a guess
    assert_eq!(launched["outcome"], "stopped", "launch gave {launched}");
    assert_eq!(launched["reason"], serde_json::json!("entry"));

    let line = line_of(PROGRAM, "doubled = total * 2");
    let set = client.call(
        "set_breakpoints",
        &serde_json::json!({
            "breakpoints": [ { "file": fixture.path(), "line": line } ],
        }),
    );
    let bound = &set["breakpoints"][0];
    assert_eq!(bound["bound"], true, "the breakpoint did not bind: {set}");
    assert_eq!(bound["line"], line);
    assert_eq!(bound["id"], 1, "ids are the position in the set: {set}");

    let hit = client.call("continue_", &serde_json::json!({ "deadline_ms": GENEROUS }));
    // the whole claim of this front end: the stop **is** the return value, and
    // it arrives with where the program is
    assert_eq!(hit["outcome"], "stopped", "continue_ gave {hit}");
    assert_eq!(
        hit["reason"]["breakpoint"]["breakpoints"],
        serde_json::json!([1])
    );
    assert_eq!(hit["frames"][0]["function"], "work");
    assert_eq!(hit["frames"][0]["line"], line);
    assert_eq!(
        hit["frames"]
            .as_array()
            .expect("frames are an array")
            .iter()
            .map(|frame| frame["function"].clone())
            .collect::<Vec<_>>(),
        vec!["work", "main", "<module>"],
        "no frame of bpd's own is in the stack: {hit}"
    );

    let read = client.call("variables", &serde_json::json!({ "scope": "local" }));
    let total = entry(&read, "total");
    assert_eq!(total["value"]["kind"], "int");
    // an int is carried as **text**, because a python int has no width and a
    // json number that silently became a float would be a different value
    assert_eq!(
        total["value"]["content"]["text"], "2",
        "the locals were {read}"
    );

    let evaluated = client.call(
        "evaluate",
        &serde_json::json!({ "expression": "total * 10" }),
    );
    assert_eq!(evaluated["result"]["value"]["content"]["text"], "20");

    // the write, and the whole point of the test: the program's own output is
    // what proves the compiled code received it
    let written = client.call(
        "set_variable",
        &serde_json::json!({ "scope": "local", "name": "total", "value": "41" }),
    );
    assert_eq!(written["result"]["value"]["content"]["text"], "41");

    // five steps, five tool calls, and nothing else on the wire. an event driven
    // protocol would have cost a request and an event for each of them, and an
    // agent would have had to correlate the two
    let before = client.said();
    for step in 0..5 {
        let stepped = client.call("step_over", &serde_json::json!({ "deadline_ms": GENEROUS }));
        assert_eq!(stepped["outcome"], "stopped", "step {step} gave {stepped}");
    }
    assert_eq!(
        client.said() - before,
        5,
        "five steps cost five answers and nothing else"
    );

    let finished = client.call("continue_", &serde_json::json!({ "deadline_ms": GENEROUS }));
    assert_eq!(finished["outcome"], "exited", "continue_ gave {finished}");
    assert_eq!(finished["exit_code"], 3, "the program calls sys.exit(3)");

    // the program's own stdout came back on the answer rather than into the
    // protocol stream, and it says the write landed
    let said = finished["output"]["text"]
        .as_str()
        .expect("the program printed something");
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

/// a client of the revisions that open with `initialize` is answered in its own
///
/// most clients in use have not moved to 2026-07-28, and the debugging they do is
/// the rest of this file. this is what is different about the wrapping
#[test]
fn a_handshake_client_is_answered_in_its_own_revision() {
    let fixture = Fixture::new("handshake", PROGRAM);
    let mut client = Client::start();

    // before any `initialize`, a request naming no revision is a 2026-07-28
    // one missing its `_meta` rather than a handshake one, since no client has
    // said it speaks a handshake revision. a `ping` is the one request those
    // revisions allow before the answer to `initialize`
    let early = client.ask("tools/list", &serde_json::json!({}));
    assert_eq!(early["error"]["code"], -32602, "{early}");
    let reason = early["error"]["message"].as_str().unwrap_or_default();
    assert!(
        reason.contains("io.modelcontextprotocol/protocolVersion")
            && reason.contains("`initialize`"),
        "the refusal names both ways in: {early}"
    );
    let early_ping = client.ask("ping", &serde_json::json!({}));
    assert_eq!(early_ping["result"], serde_json::json!({}), "{early_ping}");

    let ready = client.ask(
        "initialize",
        &serde_json::json!({ "protocolVersion": bpd_mcp::LEGACY_VERSION }),
    );
    assert_eq!(ready["result"]["protocolVersion"], bpd_mcp::LEGACY_VERSION);
    // a handshake revision is answered in its own: none of 2026-07-28's
    // wrapping, and no extension its capabilities have no field for
    assert!(
        ready["result"]["capabilities"].get("extensions").is_none(),
        "{ready}"
    );
    let listed = client.ask("resources/list", &serde_json::json!({}));
    assert!(listed["result"].get("resultType").is_none(), "{listed}");
    assert!(
        listed["result"]["resources"]
            .as_array()
            .is_some_and(|all| all.iter().any(|one| one["uri"] == "skill://bpd/SKILL.md")),
        "the skill is a resource in every revision: {listed}"
    );
    let skills = client.ask("skills/list", &serde_json::json!({}));
    assert_eq!(
        skills["error"]["code"], -32602,
        "the extension is 2026-07-28's, and a request for it that names no \
         revision is missing what that revision requires: {skills}"
    );
    let ping = client.ask("ping", &serde_json::json!({}));
    assert_eq!(ping["result"], serde_json::json!({}), "{ping}");
    let missing = client.ask(
        "resources/read",
        &serde_json::json!({ "uri": "bpd://model/nothing" }),
    );
    assert_eq!(
        missing["error"]["code"], -32002,
        "a handshake client expects MCP's own code for a uri nothing is at: {missing}"
    );

    // a program tool names its session in this era too. the call is made raw,
    // since `Client::call` fills in the session it was given
    let launched = client.call(
        "launch",
        &serde_json::json!({ "program": fixture.path(), "python": interpreter() }),
    );
    assert_eq!(launched["outcome"], "stopped", "launch gave {launched}");
    let bare = client.ask(
        "tools/call",
        &serde_json::json!({ "name": "stack", "arguments": {} }),
    );
    assert_eq!(bare["result"]["isError"], true, "{bare}");
    let text = Client::text_of("stack", &bare);
    assert!(
        text.contains("missing field `session`"),
        "a call about a program that names none is refused in every era: {text}"
    );
    assert!(bare["result"].get("resultType").is_none(), "{bare}");
    let named = client.call("stack", &serde_json::json!({}));
    assert!(
        named["frames"].is_array(),
        "the same call naming it: {named}"
    );

    client.finish();
}

/// the stdio exchange of a 2026-07-28 client, start to finish, against a real
/// interpreter: the probe a client of both eras sends first, the skill read
/// over the extension, a program debugged with no handshake, and the handles
/// that name its session refused once they name nothing here
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "it is one conversation, and what it proves is the order of it"
)]
fn a_2026_07_28_client_reads_the_skill_and_debugs_with_no_handshake() {
    use sha2::Digest as _;

    let fixture = Fixture::new("stateless", PROGRAM);
    let mut client = Client::start_stateless();

    // the probe: on stdio a client that speaks both eras sends this before
    // anything else, and an answer to it is what says the server is modern
    let discovered = client.ask("server/discover", &serde_json::json!({}));
    let found = &discovered["result"];
    assert_eq!(found["resultType"], "complete", "{discovered}");
    assert_eq!(
        found["supportedVersions"],
        serde_json::json!(["2026-07-28"]),
    );
    assert_eq!(
        found["_meta"]["io.modelcontextprotocol/serverInfo"]["name"],
        "bpd"
    );
    assert_eq!(found["cacheScope"], "public");
    assert!(found["ttlMs"].is_u64(), "{discovered}");
    assert!(
        found["capabilities"]["extensions"]["io.modelcontextprotocol/skills"].is_object()
            && found["capabilities"]["resources"].is_object(),
        "the skills extension is declared, beside the resources it is served as: {discovered}"
    );

    // the skill, as the extension serves it, is the file on disk byte for byte
    let on_disk = std::fs::read(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../skills/bpd/SKILL.md"),
    )
    .expect("the shipped skill is in the checkout");
    let digest = sha2::Sha256::digest(&on_disk)
        .iter()
        .fold(String::new(), |mut hex, byte| {
            use std::fmt::Write as _;
            write!(hex, "{byte:02x}").expect("writing to a string cannot fail");
            hex
        });

    let listed = client.ask("skills/list", &serde_json::json!({}));
    let skills = listed["result"]["skills"]
        .as_array()
        .unwrap_or_else(|| panic!("skills/list answered {listed}"));
    assert_eq!(skills.len(), 1, "{listed}");
    let skill = &skills[0];
    assert_eq!(skill["uri"], "skill://bpd/SKILL.md");
    assert_eq!(skill["frontmatter"]["name"], "bpd");
    assert_eq!(
        skill["resources"],
        serde_json::json!([{
            "uri": "skill://bpd/SKILL.md",
            "digest": format!("sha256:{digest}"),
            "size": on_disk.len(),
        }]),
    );
    assert_eq!(listed["result"]["ttlMs"], found["ttlMs"]);

    let got = client.ask(
        "skills/get",
        &serde_json::json!({ "uri": "skill://bpd/SKILL.md" }),
    );
    assert_eq!(&got["result"]["skill"], skill, "{got}");
    let read = client.ask(
        "resources/read",
        &serde_json::json!({ "uri": "skill://bpd/SKILL.md" }),
    );
    assert_eq!(
        read["result"]["contents"][0]["text"]
            .as_str()
            .map(str::as_bytes),
        Some(on_disk.as_slice()),
        "resources/read is how a host reads a skill's files: {read}"
    );
    assert_eq!(read["result"]["resultType"], "complete");

    let nowhere = client.ask(
        "skills/get",
        &serde_json::json!({ "uri": "skill://bpd/OTHER.md" }),
    );
    assert_eq!(nowhere["error"]["code"], -32602, "{nowhere}");
    let missing = client.ask(
        "resources/read",
        &serde_json::json!({ "uri": "bpd://model/nothing" }),
    );
    assert_eq!(
        missing["error"]["code"], -32602,
        "2026-07-28 moved resource-not-found to invalid params: {missing}"
    );

    // what the revision removed, and a revision it does not speak
    let ping = client.ask("ping", &serde_json::json!({}));
    assert_eq!(ping["error"]["code"], -32601, "{ping}");
    let future = client.ask(
        "tools/list",
        &serde_json::json!({ "_meta": {
            "io.modelcontextprotocol/protocolVersion": "2099-01-01",
            "io.modelcontextprotocol/clientCapabilities": {},
        }}),
    );
    assert_eq!(future["error"]["code"], -32022, "{future}");
    assert_eq!(future["error"]["data"]["requested"], "2099-01-01");
    assert_eq!(
        future["error"]["data"]["supported"],
        found["supportedVersions"]
    );

    // and the program, with no `initialize` ever sent
    let launched = client.call(
        "launch",
        &serde_json::json!({ "program": fixture.path(), "python": interpreter() }),
    );
    assert_eq!(launched["outcome"], "stopped", "launch gave {launched}");
    let handle = launched["session"]
        .as_str()
        .unwrap_or_else(|| panic!("launch names the session's handle: {launched}"))
        .to_string();

    let bare = client.ask(
        "tools/call",
        &serde_json::json!({ "name": "continue_", "arguments": { "deadline_ms": GENEROUS } }),
    );
    let text = Client::text_of("continue_", &bare);
    assert_eq!(bare["result"]["isError"], true, "{bare}");
    assert!(
        text.contains("missing field `session`"),
        "a call about a program that names none is refused rather than answered \
         from whatever the server holds: {text}"
    );
    assert_eq!(bare["result"]["resultType"], "complete");

    let line = line_of(PROGRAM, "doubled = total * 2");
    let set = client.call(
        "set_breakpoints",
        &serde_json::json!({ "breakpoints": [ { "file": fixture.path(), "line": line } ] }),
    );
    assert_eq!(set["breakpoints"][0]["bound"], true, "{set}");
    let hit = client.call("continue_", &serde_json::json!({ "deadline_ms": GENEROUS }));
    assert_eq!(hit["outcome"], "stopped", "continue_ gave {hit}");
    assert_eq!(
        hit["session"],
        handle.as_str(),
        "a stop carries its handle: {hit}"
    );
    let read = client.call("variables", &serde_json::json!({ "scope": "local" }));
    assert_eq!(entry(&read, "total")["value"]["content"]["text"], "2");

    // a second bpd process, as a restarted server or another debugger in the
    // same editor is. its handle has the same number and names nothing here
    let mut other = Client::start_stateless();
    let elsewhere = other.call(
        "launch",
        &serde_json::json!({ "program": fixture.path(), "python": interpreter() }),
    );
    let foreign = elsewhere["session"]
        .as_str()
        .unwrap_or_else(|| panic!("launch names the session's handle: {elsewhere}"))
        .to_string();
    assert_ne!(foreign, handle, "two processes minted one handle");
    assert_eq!(
        foreign.rsplit_once('-').map(|(_, number)| number),
        handle.rsplit_once('-').map(|(_, number)| number),
        "both count their sessions from one, which is what the instance is for"
    );
    let refused = client.failure(
        "variables",
        &serde_json::json!({ "session": foreign, "scope": "local" }),
    );
    assert!(
        refused.contains("another bpd process"),
        "a handle from another process is refused rather than resolved to the \
         session with its number: {refused}"
    );
    other.finish();

    // and one of a session that has ended names nothing once another is open
    client.call("terminate", &serde_json::json!({}));
    let relaunched = client.call(
        "launch",
        &serde_json::json!({ "program": fixture.path(), "python": interpreter() }),
    );
    assert_ne!(relaunched["session"], handle.as_str(), "{relaunched}");
    let stale = client.failure(
        "stack",
        &serde_json::json!({ "session": handle, "stop": 1 }),
    );
    assert!(
        stale.contains("no session of this debugger is"),
        "the old program's stop 1 is not the new program's: {stale}"
    );

    client.finish();
}

#[test]
fn a_program_that_never_stops_answers_the_deadline_rather_than_hanging() {
    let fixture = Fixture::new("spinner", SPINNING);
    let mut client = Client::start();

    client.ask("initialize", &serde_json::json!({}));
    client.call(
        "launch",
        &serde_json::json!({ "program": fixture.path(), "python": interpreter() }),
    );

    // nothing can stop this program, so the deadline is the only thing that ends
    // the call. a front end whose answer is the stop and which had no deadline
    // would be a debugger that hung on the first `continue`
    let started = Instant::now();
    let timed_out = client.call("continue_", &serde_json::json!({ "deadline_ms": 400 }));
    let took = started.elapsed();

    assert_eq!(
        timed_out["outcome"], "timed_out",
        "the program never stops and this said {timed_out}"
    );
    assert!(
        took < Duration::from_secs(20),
        "the deadline was 400ms and the call took {took:?}"
    );
    assert!(
        timed_out["waited_ms"].as_u64().expect("it says how long") >= 400,
        "it answered before its own deadline: {timed_out}"
    );
    // it is not a stop, and nothing about a location is claimed. a sampled stack
    // presented as a stopped one is the debugger reporting a state the program
    // was not in
    assert!(
        timed_out.get("frames").is_none()
            && timed_out.get("thread").is_none()
            && timed_out.get("reason").is_none(),
        "a timeout carries no location at all, and carried {timed_out}"
    );
    assert_eq!(
        timed_out["held"],
        serde_json::json!([]),
        "the run resumed everything, so nothing is held: {timed_out}"
    );

    // and asking about a frame of the running program is refused with the
    // reason, rather than answered from a sample
    let refused = client.failure("stack", &serde_json::json!({}));
    assert!(
        refused.contains("no thread of the debuggee is held"),
        "a running program cannot be asked for a stack, and said {refused}"
    );

    // while what is about the process is answered as it runs — the reach an
    // editor has, which the parity rule requires of this front end too
    let threads = client.call("threads", &serde_json::json!({}));
    assert!(
        threads["threads"]
            .as_array()
            .is_some_and(|threads| !threads.is_empty()),
        "a running program can be asked what its threads are doing: {threads}"
    );
    let line = line_of(SPINNING, "going = not STOP.exists()");
    let set = client.call(
        "set_breakpoints",
        &serde_json::json!({ "breakpoints": [{ "file": fixture.path(), "line": line }] }),
    );
    assert_eq!(
        set["breakpoints"][0]["bound"], true,
        "a running program binds a breakpoint without being stopped: {set}"
    );
    // and it is a breakpoint, not a report of one: the loop runs into it
    let hit = client.call("wait", &serde_json::json!({ "deadline_ms": GENEROUS }));
    assert_eq!(hit["outcome"], "stopped", "the wait gave {hit}");
    assert!(
        hit["reason"]["breakpoint"].is_object(),
        "the breakpoint set while the program ran is what stopped it: {hit}"
    );
    client.call("set_breakpoints", &serde_json::json!({ "breakpoints": [] }));
    let running_again = client.call("continue_", &serde_json::json!({ "deadline_ms": 400 }));
    assert_eq!(running_again["outcome"], "timed_out", "{running_again}");

    // a timeout is recoverable: `pause` holds the next thread that reaches a
    // line, and that really is a stop
    let paused = client.call("pause", &serde_json::json!({ "deadline_ms": GENEROUS }));
    assert_eq!(paused["outcome"], "stopped", "the pause gave {paused}");
    // which thread a pause gets, and where it is, belongs to the operating
    // system: this loop calls into `pathlib`, so the line it is held at is as
    // likely to be inside the standard library as in the program
    assert!(
        paused["reason"]["paused"]["line"].is_number(),
        "a pause is held at a line and reported {paused}"
    );
    assert!(
        paused["running"].is_array(),
        "the acknowledgement says which threads were running python: {paused}"
    );

    std::fs::write(fixture.directory().join("stop"), "x").expect("the fixture directory is there");
    let ended = client.call("continue_", &serde_json::json!({ "deadline_ms": GENEROUS }));
    assert_eq!(ended["outcome"], "exited", "continue_ gave {ended}");
    assert_eq!(ended["exit_code"], 0);

    client.finish();
}

#[test]
fn a_refusal_names_what_became_of_the_program_rather_than_only_that_nothing_is_held() {
    // the two states a program with nothing held can be in are "running" and
    // "over", and they need opposite things done about them. an agent told only
    // "nothing is held" about a program that has ended goes on pausing a process
    // that is not there
    let fixture = Fixture::new("ender", PROGRAM);
    let mut client = Client::start();

    client.ask("initialize", &serde_json::json!({}));
    client.call(
        "launch",
        &serde_json::json!({ "program": fixture.path(), "python": interpreter() }),
    );

    let ended = client.call("continue_", &serde_json::json!({ "deadline_ms": GENEROUS }));
    assert_eq!(ended["outcome"], "exited", "continue_ gave {ended}");

    let refused = client.failure("stack", &serde_json::json!({}));
    assert!(
        refused.contains("the program has exited with 3"),
        "the program exited with 3 and the refusal said {refused}"
    );
    assert!(
        refused.contains("`launch` another program"),
        "a refusal names what to do about it, and said {refused}"
    );

    client.finish();
}

#[test]
fn a_pause_that_catches_nothing_says_which_of_the_two_reasons_it_was() {
    // `running` leaves out the threads bpd is itself holding, so an empty one
    // has two causes: every other thread is parked in a C call, or the thread
    // that would reach a line is the one already held. naming the first when it
    // is the second tells an agent its program is stuck in native code when bpd
    // is what is holding it still
    let fixture = Fixture::new("paused", PROGRAM);
    let mut client = Client::start();

    client.ask("initialize", &serde_json::json!({}));
    client.call(
        "launch",
        &serde_json::json!({ "program": fixture.path(), "python": interpreter() }),
    );

    // the entry stop is still held, and it is the only thread this program has
    let armed = client.call("pause", &serde_json::json!({ "deadline_ms": 300 }));
    assert_eq!(
        armed["outcome"], "timed_out",
        "the one thread is held, so nothing can reach the armed line: {armed}"
    );
    assert_eq!(
        armed["running"],
        serde_json::json!([]),
        "a held thread is not running python: {armed}"
    );

    let note = armed["note"].as_str().expect("an empty `running` says why");
    assert!(
        note.contains("already holding"),
        "bpd is holding the only thread, and the note said {note}"
    );
    assert!(
        !note.contains("every thread of the program is parked in a C call"),
        "nothing here is in a C call, and the note said {note}"
    );

    client.finish();
}

/// a program that reaches one line several times
const COUNTING: &str = r#"import sys

total = 0
for step in range(1, 7):
    total = total + step
print("total", total, flush=True)
sys.exit(0)
"#;

#[test]
fn a_hit_condition_the_dap_adapter_cannot_carry_reaches_the_agent_typed() {
    // DAP carries a hit condition as free text whose meaning is a per-client
    // convention, so bpd refuses one there rather than guessing. an MCP tool
    // takes JSON Schema input, so the typed form goes across as itself — this is
    // the one capability the parity test records as unreachable from DAP, and it
    // is only an honest exception if it really is reachable from here
    let fixture = Fixture::new("counter", COUNTING);
    let mut client = Client::start();

    client.ask("initialize", &serde_json::json!({}));
    client.call(
        "launch",
        &serde_json::json!({ "program": fixture.path(), "python": interpreter() }),
    );

    let line = line_of(COUNTING, "total = total + step");
    let set = client.call(
        "set_breakpoints",
        &serde_json::json!({
            "breakpoints": [ {
                "file": fixture.path(),
                "line": line,
                "hits": { "hits": "every", "count": 3 },
            } ],
        }),
    );
    assert_eq!(
        set["breakpoints"][0]["bound"], true,
        "it did not bind: {set}"
    );

    // every third qualifying hit: the third pass, where `total` is 1 + 2 = 3
    // before the line runs, and the sixth, where it is 1..5 = 15
    let mut totals = Vec::new();
    for _ in 0..2 {
        let hit = client.call("continue_", &serde_json::json!({ "deadline_ms": GENEROUS }));
        assert_eq!(hit["outcome"], "stopped", "continue_ gave {hit}");
        // evaluated rather than read out of the module namespace: a module
        // namespace begins with `__builtins__`, and reading one at the default
        // depth spends the whole byte budget on it
        let read = client.call("evaluate", &serde_json::json!({ "expression": "total" }));
        totals.push(
            read["result"]["value"]["content"]["text"]
                .as_str()
                .unwrap_or_else(|| panic!("total is an int and read as {read}"))
                .to_string(),
        );
    }
    assert_eq!(
        totals,
        vec!["3".to_string(), "15".to_string()],
        "the breakpoint stopped on the wrong passes"
    );

    let ended = client.call("continue_", &serde_json::json!({ "deadline_ms": GENEROUS }));
    assert_eq!(ended["outcome"], "exited", "continue_ gave {ended}");
    client.finish();
}

/// a worker that counts while the main thread passes two breakpoints
const TWO_THREADS: &str = r#"import threading
import time

progress = [0]
running = threading.Event()
done = threading.Event()


def work():
    running.set()
    while not done.is_set():
        progress[0] += 1
        time.sleep(0.001)


worker = threading.Thread(target=work)
worker.start()
running.wait()
passed = "none"  # holds nothing
held = "all"  # holds everything
done.set()
worker.join()
"#;

#[test]
fn a_breakpoint_that_holds_everything_answers_with_the_world_it_held() {
    // the suspend policy carried on the breakpoint itself, which is where an
    // MCP tool's JSON Schema input can put it. `none` never stops, and `all`
    // holds the rest of the program before the stop is answered
    let fixture = Fixture::new("two_threads", TWO_THREADS);
    let mut client = Client::start();
    client.ask("initialize", &serde_json::json!({}));
    client.call(
        "launch",
        &serde_json::json!({ "program": fixture.path(), "python": interpreter() }),
    );
    client.call(
        "set_breakpoints",
        &serde_json::json!({
            "breakpoints": [ {
                "file": fixture.path(),
                "line": line_of(TWO_THREADS, "# holds nothing"),
                "suspend": "none",
            }, {
                "file": fixture.path(),
                "line": line_of(TWO_THREADS, "# holds everything"),
                "suspend": "all",
            } ],
        }),
    );

    let hit = client.call("continue_", &serde_json::json!({ "deadline_ms": GENEROUS }));
    assert_eq!(hit["outcome"], "stopped", "continue_ gave {hit}");
    assert_eq!(
        hit["reason"]["breakpoint"]["breakpoints"],
        serde_json::json!([2]),
        "the first breakpoint holds nothing, so the second is the first stop: {hit}"
    );
    assert_eq!(hit["world"]["whole_program"], true, "{hit}");

    // and held it is: the worker does not count while the world is stopped
    let read = |client: &mut Client| {
        let read = client.call(
            "evaluate",
            &serde_json::json!({ "expression": "progress[0]" }),
        );
        read["result"]["value"]["content"]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("progress is an int and read as {read}"))
            .to_string()
    };
    let before = read(&mut client);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(
        read(&mut client),
        before,
        "the worker ran while the world was held"
    );

    let ended = client.call("continue_", &serde_json::json!({ "deadline_ms": GENEROUS }));
    assert_eq!(ended["outcome"], "exited", "continue_ gave {ended}");
    client.finish();
}

/// a program that makes two files, the second of them the one a catchpoint is
/// about
const OPENS: &str = r#"import pathlib

HERE = pathlib.Path(__file__).parent
(HERE / "first").write_text("x")
(HERE / "second").write_text("x")
"#;

#[test]
fn a_catchpoint_holds_the_program_before_the_file_it_opens_exists() {
    // the agent's side of `bpd/setCatchpoints`: the set is armed against the
    // running release, a misspelt name is refused with the one it meant, and a
    // logging catchpoint's record says which catchpoint and which event
    let fixture = Fixture::new("opens", OPENS);
    let mut client = Client::start();
    client.ask("initialize", &serde_json::json!({}));
    client.call(
        "launch",
        &serde_json::json!({ "program": fixture.path(), "python": interpreter() }),
    );
    let set = client.call(
        "set_catchpoints",
        &serde_json::json!({ "catchpoints": [
            { "id": 1, "event": "open", "condition": "str(args[0]).endswith('second')" },
            { "id": 2, "event": "open", "condition": "str(args[0]).endswith('first')",
              "log": "made {args[0]}" },
            { "id": 3, "event": "socket.conect" },
        ] }),
    );
    let said = set.to_string();
    assert!(said.contains("armed on `open`"), "{set}");
    assert!(
        said.contains("raises no audit event `socket.conect`") && said.contains("socket.connect"),
        "{set}"
    );

    let hit = client.call("continue_", &serde_json::json!({ "deadline_ms": GENEROUS }));
    assert_eq!(hit["outcome"], "stopped", "continue_ gave {hit}");
    assert_eq!(hit["reason"]["caught"]["event"], "open", "{hit}");
    assert_eq!(
        hit["reason"]["caught"]["catchpoints"],
        serde_json::json!([1]),
        "{hit}"
    );
    assert!(fixture.directory().join("first").exists());
    assert!(
        !fixture.directory().join("second").exists(),
        "the file existed while the program was held at the event that opens it"
    );
    let logged = &hit["logged"];
    assert!(
        logged.to_string().contains("\"catchpoint\":2")
            && logged.to_string().contains("\"caught\":\"open\""),
        "the logpoint's record names its catchpoint and the event: {hit}"
    );

    let ended = client.call("continue_", &serde_json::json!({ "deadline_ms": GENEROUS }));
    assert_eq!(ended["outcome"], "exited", "continue_ gave {ended}");
    assert!(fixture.directory().join("second").exists());
    client.finish();
}

/// a program that charges five amounts, three of them negative, writing a
/// marker from inside each call
const CHARGES: &str = r#"import pathlib

HERE = pathlib.Path(__file__).parent


def charge(amount):
    seen = amount
    (HERE / ("charged_" + str(amount))).write_text("x")
    return seen


def main():
    total = 0
    for amount in (5, -1, 7, -2, -3):
        total += charge(amount)
    return total


main()
"#;

#[test]
fn a_script_whose_run_to_the_program_ends_before_still_answers_with_its_transcript() {
    const NEVER_THERE: &str = "x = 1\nif x == 5:\n    never = 1\nraise SystemExit(6)\n";
    let fixture = Fixture::new("ends", NEVER_THERE);
    let mut client = Client::start();
    client.ask("initialize", &serde_json::json!({}));
    client.call(
        "launch",
        &serde_json::json!({ "program": fixture.path(), "python": interpreter() }),
    );

    let ran = client.call(
        "run_script",
        &serde_json::json!({
            "steps": [
                { "step": "log", "note": "before it" },
                {
                    "step": "run_to",
                    "file": fixture.path(),
                    "line": line_of(NEVER_THERE, "never = 1"),
                },
            ],
            "budget": { "steps": 20, "wall_ms": 30_000, "bytes": 65_536 },
        }),
    );
    let did = &ran["records"][1]["did"];
    assert_eq!(did["landed"]["landed"], "exited", "{ran}");
    assert_eq!(did["landed"]["exit_code"], 6, "{ran}");
    assert_eq!(did["disarmed"]["disarmed"], "program_ended", "{ran}");
    assert_eq!(ran["outcome"]["why"]["halted"], "exited", "{ran}");
}

#[test]
fn a_whole_investigation_is_one_tool_call_and_the_transcript_is_the_answer() {
    // the acceptance for the debug script: *run to the third call with a
    // negative amount and show me the stack* is one call, and what comes back is
    // what happened at every step rather than where it ended up
    let fixture = Fixture::new("investigated", CHARGES);
    let mut client = Client::start();

    client.ask("initialize", &serde_json::json!({}));
    client.call(
        "launch",
        &serde_json::json!({ "program": fixture.path(), "python": interpreter() }),
    );

    let before = client.said();
    let ran = client.call(
        "run_script",
        &serde_json::json!({
            "steps": [
                {
                    "step": "run_to",
                    "file": fixture.path(),
                    "line": line_of(CHARGES, "seen = amount"),
                    "condition": "amount < 0",
                    "hits": { "hits": "exactly", "count": 3 },
                },
                { "step": "eval", "expression": "amount" },
                {
                    "step": "if",
                    "predicate": { "expression": "amount < 0" },
                    "then": [ { "step": "stack", "top": 2 } ],
                    "otherwise": [ { "step": "log", "note": "not negative" } ],
                },
            ],
            "budget": { "steps": 20, "wall_ms": 30000, "bytes": 65536 },
        }),
    );

    // one call. the whole point of a script is that an investigation costs one
    // round trip rather than one per operation
    assert_eq!(
        client.said() - before,
        1,
        "the investigation took more than one answer: {ran}"
    );

    assert_eq!(ran["outcome"]["outcome"], "ran", "the script gave {ran}");
    assert_eq!(ran["partial"], false);
    assert!(
        ran["at_most"].as_u64().expect("a script says its bound") >= 3,
        "a submitted tree can be answered with how many steps it can run: {ran}"
    );

    let records = ran["records"].as_array().expect("records are an array");
    assert_eq!(records.len(), 4, "{ran}");
    assert_eq!(records[0]["did"]["did"], "ran_to");
    assert_eq!(
        records[0]["did"]["disarmed"]["disarmed"], "removed",
        "a run_to takes its own breakpoint back off: {ran}"
    );
    assert_eq!(
        records[1]["did"]["result"]["value"]["content"]["text"], "-3",
        "the third negative amount is -3: {ran}"
    );
    assert_eq!(records[2]["step"], "3");
    assert_eq!(records[2]["did"]["answered"]["value"], true);
    assert_eq!(
        records[3]["step"], "3.then.1",
        "a record says which branch it was in: {ran}"
    );
    assert_eq!(records[3]["did"]["frames"][0]["function"], "charge");

    // the program's own markers, not the transcript's word for it: it charged
    // the fourth amount and is held before the fifth writes its marker
    assert!(fixture.directory().join("charged_-2").exists());
    assert!(
        !fixture.directory().join("charged_-3").exists(),
        "the program ran past the line the transcript says it is at"
    );

    // and the script left the session where the transcript says it did, so the
    // ordinary tools carry on from there
    let stack = client.call("stack", &serde_json::json!({ "top": 1 }));
    assert_eq!(stack["frames"][0]["function"], "charge", "{stack}");

    client.finish();
}

#[test]
fn one_call_describes_a_stop_and_one_more_says_what_changed_since() {
    // the acceptance for M5.4 and M5.5: the tree walk is `stack`, `variables`
    // per scope and `variables` again per nested object, and this is one call
    // for all of it — then one more for the difference against an earlier stop
    let fixture = Fixture::new("described", CHARGES);
    let mut client = Client::start();

    client.ask("initialize", &serde_json::json!({}));
    client.call(
        "launch",
        &serde_json::json!({ "program": fixture.path(), "python": interpreter() }),
    );
    client.call(
        "set_breakpoints",
        &serde_json::json!({
            "breakpoints": [ {
                "file": fixture.path(),
                "line": line_of(CHARGES, "seen = amount"),
                "condition": "amount < 0",
            } ],
        }),
    );
    client.call("continue_", &serde_json::json!({ "deadline_ms": 30000 }));

    let before = client.said();
    let first = client.call(
        "state",
        &serde_json::json!({
            "frames": 2,
            "scopes": ["local"],
            "expressions": [ { "expression": "amount * 2" } ],
            "source": 1,
        }),
    );
    assert_eq!(
        client.said() - before,
        1,
        "the whole of a stop took more than one answer: {first}"
    );

    assert_eq!(first["frames"][0]["function"], "charge", "{first}");
    assert_eq!(first["frames"][1]["function"], "main", "{first}");
    assert_eq!(
        first["values"][0]["result"]["value"]["content"]["text"], "-2",
        "the first negative amount is -1, so twice it is -2: {first}"
    );
    assert!(
        first["frames"][0]["source"]["lines"]
            .as_array()
            .expect("the query asked for source")
            .iter()
            .any(|line| line
                .as_str()
                .is_some_and(|text| text.contains("seen = amount"))),
        "the source of the line it is on: {first}"
    );

    // on to the next negative amount, and then the difference — which is the
    // answer, rather than two states for the caller to compare
    client.call("continue_", &serde_json::json!({ "deadline_ms": 30000 }));
    let second = client.call("state", &serde_json::json!({ "scopes": ["local"] }));
    let difference = client.call(
        "diff",
        &serde_json::json!({
            "before": first["snapshot"],
            "after": second["snapshot"],
        }),
    );

    let changed = difference["changed"]
        .as_array()
        .expect("changed is an array");
    assert!(
        changed.iter().any(|change| {
            change["subject"]["name"] == "amount"
                && change["before"]["value"]["content"]["text"] == "-1"
                && change["after"]["value"]["content"]["text"] == "-2"
        }),
        "the program charged -1 and then -2: {difference}"
    );
    assert_eq!(
        difference["before"]["stop_has_ended"], true,
        "the first stop was resumed and the state read at it is still an \
         answer: {difference}"
    );

    // the program's own markers rather than the diff's word for it
    assert!(fixture.directory().join("charged_-1").exists());
    assert!(!fixture.directory().join("charged_-2").exists());

    client.finish();
}

#[test]
fn an_agent_can_ask_why_the_ui_recomposed_and_reads_the_next_record_off_the_answer_it_rode() {
    // the same ring the editor reads, as a tool, and the same stream as a key
    // on the next answer — the pull an agent has instead of an event
    let fixture = Fixture::new("recomposing", bpd_test::basedpython_ui::RECOMPOSING);
    bpd_test::basedpython_ui::stand_in(&fixture);
    let mut client = Client::start();

    client.ask("initialize", &serde_json::json!({}));
    client.call(
        "launch",
        &serde_json::json!({ "program": fixture.path(), "python": interpreter() }),
    );
    client.call(
        "set_breakpoints",
        &serde_json::json!({
            "breakpoints": [ {
                "file": fixture.path(),
                "line": line_of(bpd_test::basedpython_ui::RECOMPOSING, "done = 1"),
            } ],
        }),
    );
    let hit = client.call("continue_", &serde_json::json!({ "deadline_ms": GENEROUS }));
    assert_eq!(hit["outcome"], "stopped", "{hit}");

    let ring = client.call("recompositions", &serde_json::json!({}));
    assert_eq!(ring["format"], 1, "{ring}");
    assert_eq!(ring["runtimes"], 1, "{ring}");
    assert_eq!(ring["records"]["dropped"], 0, "{ring}");
    let records = ring["records"]["kept"]
        .as_array()
        .expect("the records are an array");
    assert_eq!(records.len(), 3, "{ring}");
    assert_eq!(records[1]["record"], "run", "{ring}");
    assert_eq!(records[1]["name"], "Counter", "{ring}");
    assert_eq!(records[1]["causes"][0]["cause"], "state", "{ring}");
    assert_eq!(records[1]["causes"][0]["declared_name"], "count", "{ring}");
    assert_eq!(
        records[1]["causes"][0]["written"]["line"], 14,
        "the write site the program recorded: {ring}"
    );
    assert!(
        ring["says"]
            .as_str()
            .is_some_and(|said| said.contains("every record the ring holds")),
        "{ring}"
    );
    assert!(
        ring["mode"]
            .as_str()
            .is_some_and(|mode| mode.starts_with("non-stop")),
        "every read says which mode it was taken in: {ring}"
    );

    let watching = client.call("watch_recompositions", &serde_json::json!({ "on": true }));
    assert_eq!(watching["watching"], true, "{watching}");

    // the program writes one more record after the breakpoint and exits. the
    // record rides the answer to the call it was written during, under its
    // own key, with the bound said
    let over = client.call("continue_", &serde_json::json!({ "deadline_ms": GENEROUS }));
    assert_eq!(over["outcome"], "exited", "{over}");
    assert_eq!(over["recompositions"]["dropped"], 0, "{over}");
    assert_eq!(
        over["recompositions"]["records"][0]["record"], "run",
        "{over}"
    );
    assert_eq!(
        over["recompositions"]["records"][0]["name"], "Later",
        "{over}"
    );
    assert!(
        over["recompositions"]["says"]
            .as_str()
            .is_some_and(|said| said.contains("1 trace record(s)")),
        "{over}"
    );

    client.finish();
}

/// a program that reads its own stdin and says exactly what it got
///
/// `read()` rather than one `input()`, because it reads to **end of stream**: it
/// returns the empty string on a stream that is already over, and on a stream
/// somebody else is writing it does not return at all. so a debuggee handed the
/// server's stdin either prints what it stole or never reaches the next line
const STDIN_PROBE: &str = r#"import sys

print("isatty", sys.stdin.isatty(), flush=True)
print("read", repr(sys.stdin.read()), flush=True)
try:
    input()
    print("input returned", flush=True)
except EOFError as error:
    print("EOFError", error, flush=True)
"#;

#[test]
fn a_program_that_reads_its_stdin_gets_an_empty_one_rather_than_the_servers() {
    // this server's stdin **is** the protocol — it is stdio and nothing else —
    // so a debuggee that inherited it was a second reader of the client's own
    // messages, taking bytes out of requests nothing then answered. the same
    // defect `bpd dap` had over stdio, and the same answer: a captured launch
    // gives the debuggee `/dev/null`, which is what
    // `python program.py < /dev/null` gives
    let fixture = Fixture::new("reader", STDIN_PROBE);
    let mut client = Client::start();

    client.ask(
        "initialize",
        &serde_json::json!({ "protocolVersion": bpd_mcp::LEGACY_VERSION }),
    );
    let launched = client.call(
        "launch",
        &serde_json::json!({ "program": fixture.path(), "python": interpreter() }),
    );
    assert_eq!(launched["outcome"], "stopped", "launch gave {launched}");

    let finished = client.call("continue_", &serde_json::json!({ "deadline_ms": GENEROUS }));
    assert_eq!(
        finished["outcome"], "exited",
        "the probe reads its stdin to the end and finishes. a program still \
         running here is one blocked on a stream the client is writing: \
         {finished}"
    );

    let said = finished["output"]["text"]
        .as_str()
        .expect("the program printed something");
    assert!(
        said.contains("read ''"),
        "the debuggee read something from its stdin, and everything there is \
         the server's: {said:?}"
    );
    assert!(
        !said.contains("jsonrpc"),
        "the debuggee read a message the client sent, which is the protocol \
         stream with a second reader on it: {said:?}"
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

    client.finish();
}

/// a program that writes that it handled `SIGTERM` and exits 7
#[cfg(unix)]
const ENDS_ON_SIGTERM: &str = r#"import pathlib, signal, sys, time

HERE = pathlib.Path(__file__).parent


def on_term(signum, frame):
    with (HERE / "handled").open("a") as handled:
        handled.write(f"{signum}\n")
    sys.exit(7)


signal.signal(signal.SIGTERM, on_term)
(HERE / "ready").write_text("")
while True:
    time.sleep(0.01)  # running
"#;

#[cfg(unix)]
#[test]
fn a_graceful_terminate_lets_the_program_handle_it_and_be_waited_for() {
    // what DAP's `terminate` does, and an agent can do what a person can. the
    // agent is the one that waits, and a plain `terminate` is its way to stop
    // waiting
    let fixture = Fixture::new("ends_on_sigterm", ENDS_ON_SIGTERM);
    let mut client = Client::start();
    client.ask(
        "initialize",
        &serde_json::json!({ "protocolVersion": bpd_mcp::LEGACY_VERSION }),
    );
    client.call(
        "launch",
        &serde_json::json!({ "program": fixture.path(), "python": interpreter() }),
    );
    let line = line_of(ENDS_ON_SIGTERM, "# running");
    client.call(
        "set_breakpoints",
        &serde_json::json!({ "breakpoints": [ { "file": fixture.path(), "line": line } ] }),
    );
    let hit = client.call("continue_", &serde_json::json!({ "deadline_ms": GENEROUS }));
    assert_eq!(hit["outcome"], "stopped", "{hit}");

    let asked = client.call("terminate", &serde_json::json!({ "graceful": true }));
    assert_eq!(asked["asked"], true, "{asked}");
    let ended = client.call("wait", &serde_json::json!({ "deadline_ms": GENEROUS }));
    assert_eq!(ended["outcome"], "exited", "{ended}");
    assert_eq!(ended["exit_code"], 7, "the handler's own exit: {ended}");
    assert_eq!(
        std::fs::read_to_string(fixture.directory().join("handled"))
            .expect("the program's handler ran"),
        "15\n"
    );
    client.finish();
}

#[cfg(unix)]
#[test]
fn a_graceful_terminate_answers_for_a_held_program_the_signal_ends_at_once() {
    // a program with no handler of its own is ended by the `SIGTERM` itself,
    // held or not, and the resume that lets go of what is held finds no agent
    // to take it. that is what was asked for, and `wait` says how it ended
    const HAS_NO_HANDLER: &str = r"import time

while True:
    time.sleep(0.01)  # running
";
    let fixture = Fixture::new("has_no_handler", HAS_NO_HANDLER);
    let mut client = Client::start();
    client.ask(
        "initialize",
        &serde_json::json!({ "protocolVersion": bpd_mcp::LEGACY_VERSION }),
    );
    client.call(
        "launch",
        &serde_json::json!({ "program": fixture.path(), "python": interpreter() }),
    );
    let line = line_of(HAS_NO_HANDLER, "# running");
    client.call(
        "set_breakpoints",
        &serde_json::json!({ "breakpoints": [ { "file": fixture.path(), "line": line } ] }),
    );
    let hit = client.call("continue_", &serde_json::json!({ "deadline_ms": GENEROUS }));
    assert_eq!(hit["outcome"], "stopped", "{hit}");

    let asked = client.call("terminate", &serde_json::json!({ "graceful": true }));
    assert_eq!(asked["asked"], true, "{asked}");
    let ended = client.call("wait", &serde_json::json!({ "deadline_ms": GENEROUS }));
    assert_eq!(ended["outcome"], "exited", "{ended}");
    assert_eq!(
        ended["exit_code"],
        128 + 15,
        "ended by the signal it was asked with: {ended}"
    );
    client.finish();
}

#[cfg(unix)]
#[test]
fn a_sigterm_to_bpd_mcp_is_passed_on_to_its_program() {
    // `bpd mcp` starts programs as `bpd launch` and `bpd dap` do, and a host ends
    // a server it started with this signal
    let fixture = Fixture::new("ends_on_sigterm", ENDS_ON_SIGTERM);
    let mut client = Client::start();
    client.ask(
        "initialize",
        &serde_json::json!({ "protocolVersion": bpd_mcp::LEGACY_VERSION }),
    );
    client.call(
        "launch",
        &serde_json::json!({ "program": fixture.path(), "python": interpreter() }),
    );
    let ran = client.call("continue_", &serde_json::json!({ "deadline_ms": 100 }));
    assert_eq!(ran["outcome"], "timed_out", "{ran}");
    let deadline = Instant::now() + PATIENCE;
    while !fixture.directory().join("ready").exists() {
        assert!(
            Instant::now() < deadline,
            "the program never said it was ready"
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    let server = client
        .server
        .lock()
        .expect("nothing panics holding the server")
        .id();
    let sent = Command::new("kill")
        .args(["-TERM", &server.to_string()])
        .status()
        .expect("`kill` runs");
    assert!(sent.success());

    let ended = client.call("wait", &serde_json::json!({ "deadline_ms": GENEROUS }));
    assert_eq!(ended["outcome"], "exited", "{ended}");
    assert_eq!(ended["exit_code"], 7, "the handler's own exit: {ended}");
    assert_eq!(
        std::fs::read_to_string(fixture.directory().join("handled"))
            .expect("the program's handler ran"),
        "15\n"
    );
    client.finish();
}

/// a global written by a function, and an object freed while it is watched
const WATCHED: &str = r"import gc

counter = 0


class Holder:
    pass


def make():
    holder = Holder()
    holder.value = 1
    return holder


def bump():
    global counter
    counter = counter + 1  # writes counter


holder = make()
start = 1  # held here
bump()
del holder
gc.collect()
end = 2  # after the death
";

#[test]
fn a_data_breakpoint_stop_is_the_answer_and_a_freed_place_rides_the_next_one() {
    let fixture = Fixture::new("watched", WATCHED);
    let mut client = Client::start();
    client.ask(
        "initialize",
        &serde_json::json!({ "protocolVersion": bpd_mcp::LEGACY_VERSION }),
    );
    client.call(
        "launch",
        &serde_json::json!({ "program": fixture.path(), "python": interpreter() }),
    );
    client.call(
        "set_breakpoints",
        &serde_json::json!({
            "breakpoints": [ { "file": fixture.path(), "line": line_of(WATCHED, "# held here") } ],
        }),
    );
    let held = client.call("continue_", &serde_json::json!({ "deadline_ms": GENEROUS }));
    assert_eq!(held["outcome"], "stopped", "{held}");

    // both ways the tool names what to watch
    let global = client.call(
        "data_breakpoint_info",
        &serde_json::json!({ "scope": "global", "name": "counter" }),
    );
    assert_eq!(global["watchable"], true, "{global}");
    assert_eq!(global["place"]["key"], "counter", "{global}");
    let attribute = client.call(
        "data_breakpoint_info",
        &serde_json::json!({ "expression": "holder.value" }),
    );
    assert_eq!(attribute["watchable"], true, "{attribute}");
    assert_eq!(
        attribute["place"]["holder"]["holder"], "instance",
        "{attribute}"
    );

    // and a refusal is an answer, with the reason in the core's words
    let refused = client.call(
        "data_breakpoint_info",
        &serde_json::json!({ "expression": "len(vars(holder))" }),
    );
    assert_eq!(refused["watchable"], false, "{refused}");
    assert_eq!(
        refused["refused"]["unwatchable"], "not_a_place",
        "{refused}"
    );

    client.call(
        "set_breakpoints",
        &serde_json::json!({
            "breakpoints": [ { "file": fixture.path(), "line": line_of(WATCHED, "# after the death") } ],
        }),
    );
    let set = client.call(
        "set_data_breakpoints",
        &serde_json::json!({ "breakpoints": [
            { "place": global["place"]["id"] },
            { "place": attribute["place"]["id"] },
        ] }),
    );
    for (index, answered) in set["data_breakpoints"]
        .as_array()
        .expect("a set answers every breakpoint")
        .iter()
        .enumerate()
    {
        assert_eq!(answered["id"], index + 1, "{set}");
        assert_eq!(answered["watching"], true, "{set}");
    }

    // the stop **is** the answer, with what the write did in it
    let written = client.call("continue_", &serde_json::json!({ "deadline_ms": GENEROUS }));
    assert_eq!(written["outcome"], "stopped", "{written}");
    let reason = &written["reason"]["data_breakpoint"];
    assert_eq!(reason["breakpoints"], serde_json::json!([1]), "{written}");
    let write = &reason["writes"][0];
    assert_eq!(write["change"], "modified", "{written}");
    assert_eq!(
        write["before"]["value"]["content"]["text"], "0",
        "{written}"
    );
    assert_eq!(write["after"]["value"]["content"]["text"], "1", "{written}");
    assert_eq!(
        write["line"],
        line_of(WATCHED, "# writes counter"),
        "{written}"
    );
    assert_eq!(
        written["frames"][0]["function"], "bump",
        "held in the frame that wrote: {written}"
    );

    // the object is freed on the way to the next stop, and the answer says so
    // without being asked
    let after = client.call("continue_", &serde_json::json!({ "deadline_ms": GENEROUS }));
    assert_eq!(after["outcome"], "stopped", "{after}");
    let freed = &after["rebound_data_breakpoints"][0];
    assert_eq!(freed["id"], 2, "{after}");
    assert_eq!(freed["watching"], false, "{after}");
    assert_eq!(freed["unbound"]["unbound"], "place_freed", "{after}");

    let finished = client.call("continue_", &serde_json::json!({ "deadline_ms": GENEROUS }));
    assert_eq!(finished["outcome"], "exited", "{finished}");
    client.finish();
}

/// the interpreter the built agent matches
fn interpreter() -> String {
    bpd_test::agent::matching_interpreter()
        .executable
        .display()
        .to_string()
}

/// a program bpd did not start: a loop over a function in a module it imported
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

/// the module, whose own body ran at import and is gone by the time bpd arrives
#[cfg(unix)]
const WORK: &str = r"LIMIT = 10


def step(n):
    doubled = n * 2
    return doubled // 2 + 1
";

#[cfg(unix)]
#[test]
fn an_attached_program_stops_in_code_it_loaded_before_and_is_given_back_running() {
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
    let mut client = Client::start_with(&bpd);
    client.ask(
        "initialize",
        &serde_json::json!({ "protocolVersion": bpd_mcp::LEGACY_VERSION }),
    );

    for attach in 1..=2 {
        let attached = client.call("attach", &serde_json::json!({ "pid": target.pid() }));
        assert_eq!(
            attached["outcome"], "attached",
            "attach {attach} gave {attached}"
        );

        let inside = line_of(WORK, "doubled = n * 2");
        let module_body = line_of(WORK, "LIMIT = 10");
        let set = client.call(
            "set_breakpoints",
            &serde_json::json!({
                "breakpoints": [
                    { "file": work, "line": inside },
                    { "file": work, "line": module_body },
                ],
            }),
        );
        // the function was imported, and called, before bpd arrived. it is
        // found by the census and bound — not reported as a file bpd has not seen
        assert_eq!(
            set["breakpoints"][0]["bound"], true,
            "attach {attach}: {set}"
        );
        assert_eq!(set["breakpoints"][0]["line"], inside);
        // the module's body ran at import and nothing holds it
        assert_eq!(
            set["breakpoints"][1]["bound"], false,
            "attach {attach}: {set}"
        );
        assert!(
            set["breakpoints"][1]["says"]
                .as_str()
                .is_some_and(|says| says.contains("ran before bpd attached")),
            "attach {attach}: {set}"
        );

        let hit = client.call("wait", &serde_json::json!({ "deadline_ms": GENEROUS }));
        assert_eq!(
            hit["outcome"], "stopped",
            "attach {attach}: wait gave {hit}"
        );
        assert_eq!(hit["frames"][0]["function"], "step");
        assert_eq!(hit["frames"][0]["line"], inside);
        assert_eq!(hit["frames"][1]["function"], "<module>");

        let read = client.call("variables", &serde_json::json!({ "scope": "local" }));
        let n = entry(&read, "n")["value"]["content"]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("n is an int and read as {read}"))
            .parse::<u64>()
            .unwrap_or_else(|error| panic!("n is a number and read as {read}: {error}"));
        let evaluated = client.call("evaluate", &serde_json::json!({ "expression": "n * 10" }));
        assert_eq!(
            evaluated["result"]["value"]["content"]["text"],
            (n * 10).to_string(),
            "attach {attach}: {evaluated}"
        );

        // with nothing set, the program runs on through the deadline
        client.call("set_breakpoints", &serde_json::json!({ "breakpoints": [] }));
        let ran = client.call("continue_", &serde_json::json!({ "deadline_ms": 200 }));
        assert_eq!(
            ran["outcome"], "timed_out",
            "attach {attach}: continue_ gave {ran}"
        );

        let detached = client.call("detach", &serde_json::json!({}));
        assert_eq!(detached["detached"], true, "attach {attach}: {detached}");
        assert!(
            target.running(),
            "attach {attach}: the program did not survive the detach"
        );
    }

    // the program carried on as it was, and ends on its own terms
    std::fs::write(directory.path().join("go"), "").expect("the marker can be written");
    target.until("done", PATIENCE);
    let status = target.ended();
    assert!(
        status.success(),
        "the program bpd gave back exited with {status}"
    );
    client.finish();
}

/// a program that writes a global and opens a file on every turn of its loop
#[cfg(unix)]
const TOUCHING: &str = r#"import os, time
ticks = 0
print("ready", flush=True)
while not os.path.exists("go"):
    ticks += 1
    open("touched", "w").close()
    time.sleep(0.005)
print("done", flush=True)
"#;

#[cfg(unix)]
/// an attribute declared, then used in two ways
const USED: &str = r#"class Config:
    timeout = 30  # declares


def shorten(config):
    config.timeout = 5  # writes it


config = Config()
shorten(config)
print("timeout", config.timeout, flush=True)  # reads it
"#;

#[test]
fn a_breakpoint_with_an_access_answers_with_the_use_it_stopped_before() {
    let fixture = Fixture::new("used", USED);
    let mut client = Client::start();
    client.ask(
        "initialize",
        &serde_json::json!({ "protocolVersion": bpd_mcp::LEGACY_VERSION }),
    );
    client.call(
        "launch",
        &serde_json::json!({ "program": fixture.path(), "python": interpreter() }),
    );
    let set = client.call(
        "set_breakpoints",
        &serde_json::json!({ "breakpoints": [
            { "file": fixture.path(), "line": line_of(USED, "# declares"), "access": "read_write" },
            { "file": fixture.path(), "line": line_of(USED, "# writes it"), "access": "read" },
        ] }),
    );
    let watching = &set["breakpoints"][0];
    assert_eq!(
        watching["watching_attribute"],
        serde_json::json!({ "names": ["timeout"], "class": "Config", "access": "read_write" }),
        "{set}"
    );
    assert_eq!(
        set["breakpoints"][1]["unbound"]["unbound"], "declares_no_attribute",
        "{set}"
    );

    let written = client.call("continue_", &serde_json::json!({ "deadline_ms": GENEROUS }));
    let reason = &written["reason"]["attribute_access"];
    assert_eq!(reason["breakpoints"], serde_json::json!([1]), "{written}");
    assert_eq!(reason["line"], line_of(USED, "# writes it"), "{written}");
    let accessed = &reason["accessed"];
    assert_eq!(accessed["kind"], "write", "{written}");
    assert_eq!(accessed["name"], "timeout", "{written}");
    assert_eq!(accessed["found"]["found"], "class", "{written}");
    assert_eq!(accessed["storing"]["content"]["text"], "5", "{written}");
    assert_eq!(written["frames"][0]["function"], "shorten", "{written}");

    let read = client.call("continue_", &serde_json::json!({ "deadline_ms": GENEROUS }));
    let accessed = &read["reason"]["attribute_access"]["accessed"];
    assert_eq!(accessed["kind"], "read", "{read}");
    assert_eq!(accessed["found"]["found"], "instance", "{read}");
    assert_eq!(accessed["found"]["value"]["content"]["text"], "5", "{read}");
}

#[test]
fn a_detach_gives_the_program_back_with_none_of_its_catchpoints_or_data_breakpoints() {
    // a give back puts every setting a session can change back to what a fresh
    // one has. a catchpoint or a data breakpoint left armed would hold a thread
    // in the next session to attach, for a set that session never asked for
    let bpd = bpd_test::attach::bpd_that_can_attach(BPD.as_ref());
    let Some(interpreter) = bpd_test::attach::attachable(&bpd) else {
        return;
    };
    let directory = tempfile::tempdir().expect("a temporary directory can be made");
    let mut target = bpd_test::attach::Target::start(
        &interpreter.executable,
        directory.path(),
        TOUCHING,
        &[],
        |_| {},
    );
    let script = directory
        .path()
        .canonicalize()
        .expect("the directory exists")
        .join("target.py");
    let mut client = Client::start_with(&bpd);
    client.ask(
        "initialize",
        &serde_json::json!({ "protocolVersion": bpd_mcp::LEGACY_VERSION }),
    );

    let attached = client.call("attach", &serde_json::json!({ "pid": target.pid() }));
    assert_eq!(attached["outcome"], "attached", "{attached}");
    client.call(
        "set_breakpoints",
        &serde_json::json!({
            "breakpoints": [{ "file": script, "line": line_of(TOUCHING, "ticks += 1") }],
        }),
    );
    let held = client.call("wait", &serde_json::json!({ "deadline_ms": GENEROUS }));
    assert_eq!(held["outcome"], "stopped", "{held}");
    client.call("set_breakpoints", &serde_json::json!({ "breakpoints": [] }));

    let ticks = client.call(
        "data_breakpoint_info",
        &serde_json::json!({ "scope": "global", "name": "ticks" }),
    );
    assert_eq!(ticks["watchable"], true, "{ticks}");
    let watched = client.call(
        "set_data_breakpoints",
        &serde_json::json!({ "breakpoints": [{ "place": ticks["place"]["id"] }] }),
    );
    assert_eq!(
        watched["data_breakpoints"][0]["watching"], true,
        "{watched}"
    );
    let caught = client.call(
        "set_catchpoints",
        &serde_json::json!({ "catchpoints": [
            { "id": 1, "event": "open", "condition": "str(args[0]).endswith('touched')" },
        ] }),
    );
    assert!(caught.to_string().contains("armed on `open`"), "{caught}");

    // both are armed in this session: each holds the loop once
    let mut seen = (false, false);
    for _ in 0..4 {
        let stop = client.call("continue_", &serde_json::json!({ "deadline_ms": GENEROUS }));
        assert_eq!(stop["outcome"], "stopped", "{stop}");
        seen.0 |= stop["reason"].get("data_breakpoint").is_some();
        seen.1 |= stop["reason"].get("caught").is_some();
    }
    assert_eq!(seen, (true, true), "both were armed in the first session");

    let detached = client.call("detach", &serde_json::json!({}));
    assert_eq!(detached["detached"], true, "{detached}");
    assert!(target.running(), "the program did not survive the detach");

    let again = client.call("attach", &serde_json::json!({ "pid": target.pid() }));
    assert_eq!(again["outcome"], "attached", "{again}");
    let quiet = client.call("wait", &serde_json::json!({ "deadline_ms": 500 }));
    assert_eq!(
        quiet["outcome"], "timed_out",
        "the second session set nothing, and was held by what the first left: {quiet}"
    );
    let detached = client.call("detach", &serde_json::json!({}));
    assert_eq!(detached["detached"], true, "{detached}");

    std::fs::write(directory.path().join("go"), "").expect("the marker can be written");
    target.until("done", PATIENCE);
    let status = target.ended();
    assert!(
        status.success(),
        "the program bpd gave back exited with {status}"
    );
    client.finish();
}

/// a main thread looping in its own module, and a worker looping in a function
/// it entered before bpd arrived and never calls again
#[cfg(unix)]
const ALREADY_RUNNING: &str = r#"import os, threading, time
import edited

def worker():
    seen = 0
    while not os.path.exists("go"):
        seen += 1
        time.sleep(0.005)

threading.Thread(target=worker, name="worker").start()
print("ready", flush=True)
count = 0
while not os.path.exists("go"):
    count += 1
    time.sleep(0.005)
print("done", flush=True)
"#;

/// a module the program imported, and whose file is edited once it has
#[cfg(unix)]
const EDITED: &str = "def handle(x):\n    return x + 1\n";

#[cfg(unix)]
#[test]
fn code_already_running_in_every_thread_binds_and_an_edited_file_is_refused_by_name() {
    let bpd = bpd_test::attach::bpd_that_can_attach(BPD.as_ref());
    let Some(interpreter) = bpd_test::attach::attachable(&bpd) else {
        return;
    };
    let directory = tempfile::tempdir().expect("a temporary directory can be made");
    let mut target = bpd_test::attach::Target::start(
        &interpreter.executable,
        directory.path(),
        ALREADY_RUNNING,
        &[("edited.py", EDITED)],
        |_| {},
    );
    let here = directory
        .path()
        .canonicalize()
        .expect("the directory exists");
    let script = here.join("target.py");
    // the program holds the code it imported, and the file says something else
    std::fs::write(
        here.join("edited.py"),
        "\n\ndef handle(x):\n    return x + 2\n",
    )
    .expect("the module's file can be rewritten");

    let mut client = Client::start_with(&bpd);
    client.ask(
        "initialize",
        &serde_json::json!({ "protocolVersion": bpd_mcp::LEGACY_VERSION }),
    );
    let attached = client.call("attach", &serde_json::json!({ "pid": target.pid() }));
    assert_eq!(attached["outcome"], "attached", "{attached}");

    // one at a time, so that which thread stops is the breakpoint's doing
    for (line, function) in [
        (line_of(ALREADY_RUNNING, "seen += 1"), "worker"),
        (line_of(ALREADY_RUNNING, "count += 1"), "<module>"),
    ] {
        let set = client.call(
            "set_breakpoints",
            &serde_json::json!({ "breakpoints": [ { "file": script, "line": line } ] }),
        );
        assert_eq!(set["breakpoints"][0]["bound"], true, "{function}: {set}");
        let hit = client.call("wait", &serde_json::json!({ "deadline_ms": GENEROUS }));
        assert_eq!(hit["outcome"], "stopped", "{function}: wait gave {hit}");
        assert_eq!(hit["frames"][0]["function"], function, "{hit}");
        assert_eq!(hit["frames"][0]["line"], line, "{hit}");
        client.call("set_breakpoints", &serde_json::json!({ "breakpoints": [] }));
        client.call("resume", &serde_json::json!({}));
    }

    let set = client.call(
        "set_breakpoints",
        &serde_json::json!({
            "breakpoints": [ { "file": here.join("edited.py"), "line": 4 } ],
        }),
    );
    assert_eq!(set["breakpoints"][0]["bound"], false, "{set}");
    assert!(
        set["breakpoints"][0]["says"]
            .as_str()
            .is_some_and(
                |says| says.contains("has changed since the program loaded it")
                    && says.contains("`handle`")
            ),
        "{set}"
    );
    client.call("set_breakpoints", &serde_json::json!({ "breakpoints": [] }));

    // one debugger at a time: a second attach is refused while this one holds it
    let second = Command::new(&bpd)
        .args(["attach", &target.pid().to_string()])
        .output()
        .expect("the binary was built by the same cargo invocation as this test");
    let refused = String::from_utf8_lossy(&second.stderr);
    assert!(
        !second.status.success() && refused.contains("bpd's agent could not start in pid"),
        "a second attach while one holds the program: {refused}"
    );

    // a program bpd did not start is not bpd's to end
    let ended = client.failure("terminate", &serde_json::json!({}));
    assert!(ended.contains("bpd did not start that process"), "{ended}");

    // an agent that hangs up without detaching gives the program back all the same
    client.finish();
    assert!(target.running(), "the program ended when the client went");
    let again = Command::new(&bpd)
        .args(["attach", &target.pid().to_string()])
        .output()
        .expect("the binary was built by the same cargo invocation as this test");
    assert!(
        again.status.success(),
        "the program was not given back when the client went: {}",
        String::from_utf8_lossy(&again.stderr)
    );

    std::fs::write(directory.path().join("go"), "").expect("the marker can be written");
    target.until("done", PATIENCE);
    let status = target.ended();
    assert!(
        status.success(),
        "the program bpd gave back exited with {status}"
    );
}

/// one entry of a `variables` answer, by name
fn entry<'a>(answer: &'a serde_json::Value, name: &str) -> &'a serde_json::Value {
    answer["entries"]
        .as_array()
        .expect("entries are an array")
        .iter()
        .find(|entry| entry["name"] == name)
        .unwrap_or_else(|| panic!("no variable named `{name}` in {answer}"))
}

/// an MCP client, talking to a real `bpd mcp`
///
/// there is a **watchdog**, and it is not decoration. a server that stops
/// answering leaves this reading a pipe that will never say anything, and a
/// suite that hangs is a suite nobody can tell apart from a slow one. the
/// watchdog ends the server, the read returns nothing, and the failure prints
/// the whole conversation up to the point it stopped
struct Client {
    server: Arc<Mutex<Child>>,
    finished: Arc<AtomicBool>,
    /// `None` once the client has hung up, which is how an MCP session ends
    writes: Option<ChildStdin>,
    reads: BufReader<ChildStdout>,
    seen: Vec<serde_json::Value>,
    seq: i64,
    /// the handle the last `launch` or `attach` answered with, which every
    /// call after it names the way an agent copies it
    session: Option<serde_json::Value>,
    /// whether every request names 2026-07-28 in its `_meta`, rather than
    /// following an `initialize`
    stateless: bool,
}

/// the tools that make or list a session, and so name none
const NAMING_NONE: [&str; 3] = ["launch", "attach", "sessions"];

impl Client {
    fn start() -> Self {
        Self::start_with(BPD.as_ref())
    }

    /// a client of 2026-07-28, which has no handshake
    fn start_stateless() -> Self {
        let mut client = Self::start();
        client.stateless = true;
        client
    }

    fn start_with(bpd: &std::path::Path) -> Self {
        let mut server = Command::new(bpd)
            .arg("mcp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("the binary was built by the same cargo invocation as this test");

        let writes = server.stdin.take().expect("stdin was asked for");
        let reads = BufReader::new(server.stdout.take().expect("stdout was asked for"));

        let server = Arc::new(Mutex::new(server));
        let finished = Arc::new(AtomicBool::new(false));
        watch(&server, &finished);

        Self {
            server,
            finished,
            writes: Some(writes),
            reads,
            seen: Vec::new(),
            seq: 0,
            session: None,
            stateless: false,
        }
    }

    /// how many messages the server has written
    fn said(&self) -> usize {
        self.seen.len()
    }

    /// send a request and read its answer
    fn ask(&mut self, method: &str, params: &serde_json::Value) -> serde_json::Value {
        self.seq += 1;
        let mut params = params.clone();
        if self.stateless && params.get("_meta").is_none() {
            params["_meta"] = serde_json::json!({
                "io.modelcontextprotocol/protocolVersion": bpd_mcp::PROTOCOL_VERSION,
                "io.modelcontextprotocol/clientCapabilities": {},
                "io.modelcontextprotocol/clientInfo": { "name": "bpd tests", "version": "0" },
            });
        }
        let body = serde_json::json!({
            "jsonrpc": "2.0", "id": self.seq, "method": method, "params": params,
        })
        .to_string();
        let writes = self
            .writes
            .as_mut()
            .expect("nothing is sent after the client has hung up");
        writeln!(writes, "{body}").expect("the server is reading its stdin");
        writes.flush().expect("the server is reading its stdin");

        let answered = self.next_message();
        assert_eq!(
            answered["id"], self.seq,
            "this server answers one request at a time, and answered {answered}"
        );
        answered
    }

    /// `arguments`, naming the session this client was last given
    fn naming(&self, tool: &str, arguments: &serde_json::Value) -> serde_json::Value {
        let mut arguments = arguments.clone();
        if let (Some(handle), Some(given)) = (&self.session, arguments.as_object_mut())
            && !NAMING_NONE.contains(&tool)
        {
            given.entry("session").or_insert_with(|| handle.clone());
        }
        arguments
    }

    /// call one tool and require that it worked, returning the parsed content
    fn call(&mut self, tool: &str, arguments: &serde_json::Value) -> serde_json::Value {
        let arguments = self.naming(tool, arguments);
        let answered = self.ask(
            "tools/call",
            &serde_json::json!({ "name": tool, "arguments": arguments }),
        );
        let text = Self::text_of(tool, &answered);
        assert_eq!(
            answered["result"]["isError"], false,
            "`{tool}` failed: {text}"
        );
        let answer: serde_json::Value = serde_json::from_str(&text)
            .unwrap_or_else(|error| panic!("`{tool}` answered with {text}: {error}"));
        if ["launch", "attach"].contains(&tool) && answer["session"].is_string() {
            self.session = Some(answer["session"].clone());
        }
        answer
    }

    /// call one tool and require that it reported a failure, returning the reason
    fn failure(&mut self, tool: &str, arguments: &serde_json::Value) -> String {
        let arguments = self.naming(tool, arguments);
        let answered = self.ask(
            "tools/call",
            &serde_json::json!({ "name": tool, "arguments": arguments }),
        );
        let text = Self::text_of(tool, &answered);
        assert_eq!(
            answered["result"]["isError"], true,
            "`{tool}` was expected to fail and answered {text}"
        );
        text
    }

    fn text_of(tool: &str, answered: &serde_json::Value) -> String {
        answered["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("`{tool}` answered with no text: {answered}"))
            .to_string()
    }

    fn next_message(&mut self) -> serde_json::Value {
        let mut line = String::new();
        let read = self
            .reads
            .read_line(&mut line)
            .expect("the server is writing its stdout");
        assert_ne!(
            read, 0,
            "the server said nothing more. either it hung up, or the watchdog \
             ended it after {PATIENCE:?}. what it had said:\n{:#?}",
            self.seen
        );

        let message: serde_json::Value =
            serde_json::from_str(line.trim()).unwrap_or_else(|error| {
                panic!("the server wrote something that is not JSON-RPC: {error}\n{line}")
            });
        self.seen.push(message.clone());
        message
    }

    /// close the client's end and require that the server ended cleanly
    fn finish(mut self) {
        // hanging up is how an MCP session ends. the debuggee does not outlive
        // it: a program left running with nothing watching it is the state the
        // agent inside it refuses to be in
        drop(self.writes.take());

        let deadline = Instant::now() + PATIENCE;
        loop {
            let ended = self
                .server
                .lock()
                .expect("nothing panics holding the server")
                .try_wait()
                .expect("the server is a real child");
            match ended {
                Some(status) => {
                    self.finished.store(true, Ordering::Relaxed);
                    assert!(status.success(), "`bpd mcp` exited with {status}");
                    return;
                }
                None => assert!(
                    Instant::now() < deadline,
                    "`bpd mcp` did not end after its client hung up"
                ),
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

/// end the server if the test is still waiting on it after [`PATIENCE`]
fn watch(server: &Arc<Mutex<Child>>, finished: &Arc<AtomicBool>) {
    let server = Arc::clone(server);
    let finished = Arc::clone(finished);
    std::thread::Builder::new()
        .name("mcp-watchdog".to_string())
        .spawn(move || {
            let deadline = Instant::now() + PATIENCE;
            while Instant::now() < deadline {
                if finished.load(Ordering::Relaxed) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            end(&server);
        })
        .expect("a watchdog thread can be started");
}

/// end the server, and the debuggee it is holding with it
fn end(server: &Arc<Mutex<Child>>) {
    let mut server = server
        .lock()
        .expect("nothing panics holding the server: every path is a kill or a wait");
    if server
        .try_wait()
        .expect("the server is a real child")
        .is_none()
    {
        let killed = server.kill();
        drop(killed);
        let reaped = server.wait();
        drop(reaped);
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        // a test that failed part way through leaves a server holding a
        // debuggee, and a debuggee with a held thread never exits. left alone it
        // keeps the harness's own stdio open, and the suite looks hung rather
        // than failed
        self.finished.store(true, Ordering::Relaxed);
        end(&self.server);
    }
}

/// a program that does, after bpd has arrived, what a long running one does:
/// reloads a module of constants — `IPython`'s autoreload, a config reloader —
/// and then loops in a function it froze into the collector's permanent
/// generation with `gc.freeze()`, as a pre-forking server does
#[cfg(unix)]
const RELOADS_AND_FREEZES: &str = r#"import gc, importlib, os, time
import settings, work
gc.freeze()
print("ready", flush=True)
while not os.path.exists("reload"):
    time.sleep(0.005)
importlib.reload(settings)
print("reloaded", settings.LIMIT, flush=True)
n = 0
while not os.path.exists("go"):
    n = work.step(n)
    time.sleep(0.005)
print("done", flush=True)
"#;

/// a module with no function, so nothing of it outlives its body
#[cfg(unix)]
const SETTINGS: &str = "LIMIT = 10\n";

#[cfg(unix)]
#[test]
fn a_module_reloaded_after_attach_runs_and_a_function_the_program_froze_binds() {
    let bpd = bpd_test::attach::bpd_that_can_attach(BPD.as_ref());
    let Some(interpreter) = bpd_test::attach::attachable(&bpd) else {
        return;
    };
    let directory = tempfile::tempdir().expect("a temporary directory can be made");
    let mut target = bpd_test::attach::Target::start(
        &interpreter.executable,
        directory.path(),
        RELOADS_AND_FREEZES,
        &[("settings.py", SETTINGS), ("work.py", WORK)],
        |_| {},
    );
    let work = directory
        .path()
        .canonicalize()
        .expect("the directory exists")
        .join("work.py");
    let mut client = Client::start_with(&bpd);
    client.ask(
        "initialize",
        &serde_json::json!({ "protocolVersion": bpd_mcp::LEGACY_VERSION }),
    );
    let attached = client.call("attach", &serde_json::json!({ "pid": target.pid() }));
    assert_eq!(attached["outcome"], "attached", "{attached}");

    // a frozen function is not one `gc.get_objects()` returns, and the program
    // holds it all the same: it is held, so it binds, rather than being said to
    // have run before bpd attached
    let inside = line_of(WORK, "doubled = n * 2");
    let set = client.call(
        "set_breakpoints",
        &serde_json::json!({ "breakpoints": [ { "file": work, "line": inside } ] }),
    );
    assert_eq!(set["breakpoints"][0]["bound"], true, "{set}");

    // a module body bpd has not seen, run while it is attached. it ran into the
    // registry's own bookkeeping and killed the program with a `PanicException`
    std::fs::write(directory.path().join("reload"), "").expect("the marker can be written");
    target.until("reloaded 10", PATIENCE);

    let hit = client.call("wait", &serde_json::json!({ "deadline_ms": GENEROUS }));
    assert_eq!(hit["outcome"], "stopped", "{hit}");
    assert_eq!(hit["frames"][0]["function"], "step", "{hit}");
    assert_eq!(hit["frames"][0]["line"], inside, "{hit}");

    let detached = client.call("detach", &serde_json::json!({}));
    assert_eq!(detached["detached"], true, "{detached}");
    std::fs::write(directory.path().join("go"), "").expect("the marker can be written");
    target.until("done", PATIENCE);
    let status = target.ended();
    assert!(status.success(), "the program exited with {status}");
}

/// a program holding objects whose type is read the way the program's own code
/// would read it — through `__class__`, which django's `LazyObject` answers by
/// evaluating what it wraps — and a module `importlib.util.LazyLoader` loads
/// only when an attribute of it is first read
#[cfg(unix)]
const LAZY: &str = r#"import importlib.util, os, sys, time

class Lazy:
    @property
    def __class__(self):
        print("evaluated", flush=True)
        return Lazy

kept = [Lazy() for _ in range(3)]
spec = importlib.util.find_spec("heavy")
spec.loader = importlib.util.LazyLoader(spec.loader)
heavy = importlib.util.module_from_spec(spec)
sys.modules["heavy"] = heavy
spec.loader.exec_module(heavy)
print("ready", flush=True)
while not os.path.exists("go"):
    time.sleep(0.005)
print("done", flush=True)
"#;

#[cfg(unix)]
const HEAVY: &str = "print(\"heavy ran\", flush=True)\nVALUE = 1\n";

#[cfg(unix)]
#[test]
fn attaching_runs_none_of_the_programs_own_code() {
    let bpd = bpd_test::attach::bpd_that_can_attach(BPD.as_ref());
    let Some(interpreter) = bpd_test::attach::attachable(&bpd) else {
        return;
    };
    let directory = tempfile::tempdir().expect("a temporary directory can be made");
    let mut target = bpd_test::attach::Target::start(
        &interpreter.executable,
        directory.path(),
        LAZY,
        &[("heavy.py", HEAVY)],
        |_| {},
    );
    let mut client = Client::start_with(&bpd);
    client.ask(
        "initialize",
        &serde_json::json!({ "protocolVersion": bpd_mcp::LEGACY_VERSION }),
    );
    let attached = client.call("attach", &serde_json::json!({ "pid": target.pid() }));
    assert_eq!(attached["outcome"], "attached", "{attached}");
    let detached = client.call("detach", &serde_json::json!({}));
    assert_eq!(detached["detached"], true, "{detached}");

    std::fs::write(directory.path().join("go"), "").expect("the marker can be written");
    target.until("done", PATIENCE);
    assert!(target.ended().success());
    // a debugger that evaluates a lazy object, or imports a module the program
    // had deferred, has changed the program it is measuring
    assert_eq!(
        target.said,
        vec!["ready", "done"],
        "the program printed what only its own code prints"
    );
}

/// a program importing a module whose `.pyc` was written by an interpreter run
/// with `-X no_debug_ranges`, as a build step or a docker layer can, while the
/// program runs without it. cpython keeps no columns in what it loads from
/// that `.pyc`, and the file was never edited
#[cfg(unix)]
const LOADS_A_PYC_WITHOUT_COLUMNS: &str = r#"import os, time
import work
print("loaded", os.path.exists(work.__spec__.cached), list(work.step.__code__.co_positions())[1][2], flush=True)
print("ready", flush=True)
n = 0
while not os.path.exists("go"):
    n = work.step(n)
    time.sleep(0.005)
print("done", flush=True)
"#;

#[cfg(unix)]
#[test]
fn a_function_loaded_from_a_pyc_written_without_columns_binds_after_attach() {
    let bpd = bpd_test::attach::bpd_that_can_attach(BPD.as_ref());
    let Some(interpreter) = bpd_test::attach::attachable(&bpd) else {
        return;
    };
    let directory = tempfile::tempdir().expect("a temporary directory can be made");
    let work = directory.path().join("work.py");
    std::fs::write(&work, WORK).expect("the module can be written");
    let compiled = Command::new(&interpreter.executable)
        .args(["-X", "no_debug_ranges", "-m", "py_compile"])
        .arg(&work)
        .output()
        .expect("the interpreter runs");
    assert!(
        compiled.status.success(),
        "{}",
        String::from_utf8_lossy(&compiled.stderr)
    );
    let mut target = bpd_test::attach::Target::start(
        &interpreter.executable,
        directory.path(),
        LOADS_A_PYC_WITHOUT_COLUMNS,
        &[],
        |_| {},
    );
    assert_eq!(
        target.said,
        vec!["loaded True None", "ready"],
        "the program loaded `work` from the `.pyc`, with no columns"
    );
    let work = work.canonicalize().expect("the module exists");
    let mut client = Client::start_with(&bpd);
    client.ask(
        "initialize",
        &serde_json::json!({ "protocolVersion": bpd_mcp::LEGACY_VERSION }),
    );
    let attached = client.call("attach", &serde_json::json!({ "pid": target.pid() }));
    assert_eq!(attached["outcome"], "attached", "{attached}");

    // what decides a line is the same in both, and the columns are only what
    // cpython dropped
    let inside = line_of(WORK, "doubled = n * 2");
    let set = client.call(
        "set_breakpoints",
        &serde_json::json!({ "breakpoints": [ { "file": work, "line": inside } ] }),
    );
    assert_eq!(set["breakpoints"][0]["bound"], true, "{set}");
    let hit = client.call("wait", &serde_json::json!({ "deadline_ms": GENEROUS }));
    assert_eq!(hit["outcome"], "stopped", "{hit}");
    assert_eq!(hit["frames"][0]["line"], inside, "{hit}");

    let detached = client.call("detach", &serde_json::json!({}));
    assert_eq!(detached["detached"], true, "{detached}");
    std::fs::write(directory.path().join("go"), "").expect("the marker can be written");
    target.until("done", PATIENCE);
    assert!(target.ended().success());
}

#[cfg(unix)]
#[test]
fn a_function_loaded_without_columns_from_a_file_edited_since_is_still_changed() {
    let bpd = bpd_test::attach::bpd_that_can_attach(BPD.as_ref());
    let Some(interpreter) = bpd_test::attach::attachable(&bpd) else {
        return;
    };
    let directory = tempfile::tempdir().expect("a temporary directory can be made");
    let work = directory.path().join("work.py");
    std::fs::write(&work, WORK).expect("the module can be written");
    let compiled = Command::new(&interpreter.executable)
        .args(["-X", "no_debug_ranges", "-m", "py_compile"])
        .arg(&work)
        .output()
        .expect("the interpreter runs");
    assert!(compiled.status.success());
    let mut target = bpd_test::attach::Target::start(
        &interpreter.executable,
        directory.path(),
        LOADS_A_PYC_WITHOUT_COLUMNS,
        &[],
        |_| {},
    );
    assert_eq!(target.said, vec!["loaded True None", "ready"]);
    // the same lines, a different body: what runs is not what the file says
    std::fs::write(&work, WORK.replace("n * 2", "n * 3")).expect("the module can be edited");
    let work = work.canonicalize().expect("the module exists");
    let mut client = Client::start_with(&bpd);
    client.ask(
        "initialize",
        &serde_json::json!({ "protocolVersion": bpd_mcp::LEGACY_VERSION }),
    );
    let attached = client.call("attach", &serde_json::json!({ "pid": target.pid() }));
    assert_eq!(attached["outcome"], "attached", "{attached}");
    let set = client.call(
        "set_breakpoints",
        &serde_json::json!({ "breakpoints": [ { "file": work, "line": line_of(WORK, "doubled = n * 2") } ] }),
    );
    assert_eq!(set["breakpoints"][0]["bound"], false, "{set}");
    assert_eq!(
        set["breakpoints"][0]["unbound"]["unbound"], "changed_since_loaded",
        "{set}"
    );
    let detached = client.call("detach", &serde_json::json!({}));
    assert_eq!(detached["detached"], true, "{detached}");
    std::fs::write(directory.path().join("go"), "").expect("the marker can be written");
    target.until("done", PATIENCE);
    assert!(target.ended().success());
}

/// a warm django: its template parsed and cached before bpd arrives, and
/// rendered from the cache from then on, so django never parses it again
#[cfg(unix)]
fn warm_django() -> String {
    format!(
        r#"{}
import os, time
get_template("page.html")
print("ready", flush=True)
renders = 0
while not os.path.exists("go"):
    get_template("page.html").render({{"who": renders}})
    renders += 1
    time.sleep(0.005)
print("done", flush=True)
"#,
        bpd_test::django::preamble(false)
    )
}

#[cfg(unix)]
#[test]
fn a_template_django_parsed_before_attach_binds_and_stops() {
    let bpd = bpd_test::attach::bpd_that_can_attach(BPD.as_ref());
    let Some(interpreter) = bpd_test::attach::attachable(&bpd) else {
        return;
    };
    let directory = tempfile::tempdir().expect("a temporary directory can be made");
    let templates = directory.path().join("templates");
    std::fs::create_dir(&templates).expect("a directory can be made");
    let page = templates.join("page.html");
    std::fs::write(&page, "hello\n{{ who }}\nbye\n").expect("the template can be written");
    let mut target = bpd_test::attach::Target::start(
        &interpreter.executable,
        directory.path(),
        &warm_django(),
        &[],
        |_| {},
    );
    let page = page.canonicalize().expect("the template exists");
    let mut client = Client::start_with(&bpd);
    client.ask(
        "initialize",
        &serde_json::json!({ "protocolVersion": bpd_mcp::LEGACY_VERSION }),
    );
    let attached = client.call("attach", &serde_json::json!({ "pid": target.pid() }));
    assert_eq!(attached["outcome"], "attached", "{attached}");

    // the parse is the one django holds in its cached loader, made before bpd
    // was there to see `Template.__init__` return
    let set = client.call(
        "set_breakpoints",
        &serde_json::json!({ "breakpoints": [ { "file": page, "line": 2 } ] }),
    );
    assert_eq!(set["breakpoints"][0]["bound"], true, "{set}");
    let hit = client.call("wait", &serde_json::json!({ "deadline_ms": GENEROUS }));
    assert_eq!(hit["outcome"], "stopped", "{hit}");
    assert_eq!(hit["frames"][0]["line"], 2, "{hit}");

    let detached = client.call("detach", &serde_json::json!({}));
    assert_eq!(detached["detached"], true, "{detached}");
    std::fs::write(directory.path().join("go"), "").expect("the marker can be written");
    target.until("done", PATIENCE);
    assert!(target.ended().success());
}
