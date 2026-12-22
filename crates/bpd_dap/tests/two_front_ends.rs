//! what the client is told when another front end moves the program under it
//!
//! `bpd dap --listen` lets an agent join the session a DAP client opened, and
//! the two take turns with one engine. so what is held can change between any
//! two things this adapter asks — inside one of its own requests included — and
//! nothing announces it: the stop is simply not there any more
//!
//! the fake here is the engine with that second front end in it. it moves the
//! program at a point the test chose, which a real agent does at whatever point
//! it happens to

use std::io::{BufReader, Write as _};
use std::sync::Arc;

use bpd_core::{
    Addressed, Mode, Reported, Reporting, Request, Response, Running, SessionId, Stop, StopReason,
    Threads,
};
use bpd_dap::{
    Configuration, Elsewhere, Failed, Interrupt, Launcher, ProgramOutput, Session, Started,
};

const FIRST: u64 = 4242;
const SECOND: u64 = 4343;

/// a debuggee another front end is also at
struct Shared {
    held: Vec<Stop>,
    /// what is held once a `threads` has been answered, when an agent stepped
    /// the first thread while it was
    stepped: Option<Vec<Stop>>,
}

impl Session for Shared {
    fn dispatch(
        &mut self,
        asked: Addressed,
        _reporting: &mut dyn Reporting,
    ) -> Result<Response, Failed> {
        match asked.request {
            Request::JustMyCode { on } => Ok(Response::JustMyCode(bpd_core::JustMyCode {
                on,
                libraries: Vec::new(),
            })),
            Request::Threads { settle } => {
                if let Some(stepped) = self.stepped.take() {
                    self.held = stepped;
                }
                Ok(Response::Threads(Threads {
                    threads: Vec::new(),
                    settle,
                    mode: Mode::NonStop,
                }))
            }
            Request::Resume { .. } => {
                let threads = self.held.iter().map(|stop| stop.thread).collect();
                self.held.clear();
                Ok(Response::Resumed { threads })
            }
            // the agent let that thread go between the stop being read and the
            // rest of the program being asked for
            Request::StopTheWorld { stop: stop @ 2, .. } => {
                Err(format!("no thread is held at stop {stop}").into())
            }
            Request::StopTheWorld { .. } => Ok(Response::WorldStopped(bpd_core::WorldStopped {
                held: vec![FIRST],
                native: Vec::new(),
            })),
            Request::Wait { .. } => Ok(Response::Ran(Running::StillRunning {
                waited: std::time::Duration::ZERO,
                rebound: Vec::new(),
            })),
            other => Err(format!("this fake answers no {other:?}").into()),
        }
    }

    fn held(&self) -> Vec<Stop> {
        self.held.clone()
    }

    fn program_is_over(&self, _failed: &Failed) -> bool {
        // nothing this fake refuses is refused for the program having ended
        false
    }

    fn elsewhere(&mut self) -> Vec<Elsewhere> {
        Vec::new()
    }

    fn announced(&mut self, _: &[Stop]) {}

    fn left(&mut self) {}

    fn interrupt(&self) -> Result<Box<dyn Interrupt>, Failed> {
        Ok(Box::new(Reaching))
    }
}

struct Reaching;

impl Interrupt for Reaching {
    fn deliver(&mut self, request: &Request) -> Result<(), Failed> {
        Err(format!("this fake is never interrupted, and got {request:?}").into())
    }

    fn ask_to_end(&mut self) -> Result<(), Failed> {
        Ok(())
    }

    fn terminate(&mut self) -> Result<(), Failed> {
        Ok(())
    }
}

/// launches one [`Shared`]
struct Launches(std::sync::Mutex<Option<Shared>>);

impl Launcher for Launches {
    fn attach_to_process(&self, pid: u32) -> Result<Box<dyn Session>, Failed> {
        Err(format!("this fake attaches to nothing, and was asked for pid {pid}").into())
    }

    fn launch(
        &self,
        _configuration: &Configuration,
        _output: Arc<dyn ProgramOutput>,
    ) -> Result<Started, Failed> {
        let session = self
            .0
            .lock()
            .expect("nothing panics holding the session")
            .take()
            .ok_or("this fake launches once")?;
        Ok(Started::Stopped(Box::new(session)))
    }

    fn launch_in_terminal(
        &self,
        _configuration: &Configuration,
        _ask: &mut dyn FnMut(&bpd_dap::Invocation) -> Result<(), Failed>,
    ) -> Result<Started, Failed> {
        Err("this fake starts nothing in a terminal".into())
    }

    fn attach(&self, session: SessionId) -> Result<Started, Failed> {
        Err(format!("this fake holds no {session}").into())
    }
}

fn stop(stop: u64, thread: u64, reason: StopReason) -> Stop {
    Reported {
        stop,
        thread,
        reason,
        holding: Vec::new(),
        taken_off: None,
    }
    .in_session(SessionId::new(
        std::num::NonZeroU64::new(7).expect("7 is not zero"),
    ))
}

/// everything the adapter says to `asked`, sent one after another
fn conversation(session: Shared, asked: &[(&str, serde_json::Value)]) -> Vec<serde_json::Value> {
    let (to_adapter, mut writes) = std::io::pipe().expect("a pipe is available");
    let (reads, from_adapter) = std::io::pipe().expect("a pipe is available");
    let served = std::thread::spawn(move || {
        bpd_dap::serve(
            &Launches(std::sync::Mutex::new(Some(session))),
            Box::new(to_adapter),
            Box::new(from_adapter),
            &bpd_dap::Transport::Stdio,
        )
    });
    let mut reads = BufReader::new(reads);
    let mut said = Vec::new();
    for (seq, (command, arguments)) in (1..).zip(asked) {
        let body = serde_json::json!({
            "seq": seq, "type": "request", "command": command, "arguments": arguments,
        })
        .to_string();
        write!(writes, "Content-Length: {}\r\n\r\n{body}", body.len())
            .expect("the adapter is reading");
        // one at a time, so that what is under test is what happens inside a
        // request and not what a queue of them does
        loop {
            let message = next(&mut reads).expect("the adapter answers what it is asked");
            let answered = message["request_seq"] == seq;
            said.push(message);
            if answered {
                break;
            }
        }
    }
    drop(writes);
    while let Some(message) = next(&mut reads) {
        said.push(message);
    }
    drop(served.join().expect("the adapter thread ended cleanly"));
    said
}

fn next(reads: &mut impl std::io::BufRead) -> Option<serde_json::Value> {
    let mut line = String::new();
    if reads.read_line(&mut line).expect("the pipe is read") == 0 {
        return None;
    }
    let length = line
        .trim_end()
        .strip_prefix("Content-Length: ")
        .expect("the adapter sends one header")
        .parse()
        .expect("a length is a number");
    reads
        .read_line(&mut String::new())
        .expect("a blank line ends the headers");
    let mut body = vec![0; length];
    reads
        .read_exact(&mut body)
        .expect("as many bytes as were promised");
    Some(serde_json::from_slice(&body).expect("a DAP message"))
}

fn events<'a>(said: &'a [serde_json::Value], event: &str) -> Vec<&'a serde_json::Value> {
    said.iter()
        .filter(|message| message["event"] == event)
        .collect()
}

/// a stopped program, and the requests that get a client as far as its stop
fn started(stop_the_world: bool) -> Vec<(&'static str, serde_json::Value)> {
    vec![
        ("initialize", serde_json::json!({ "adapterID": "bpd" })),
        (
            "launch",
            serde_json::json!({
                "program": "/tmp/fake.py",
                "stopOnEntry": true,
                "stopTheWorld": stop_the_world,
            }),
        ),
        ("configurationDone", serde_json::json!({})),
    ]
}

#[test]
fn a_stop_another_front_end_ended_inside_the_clients_request_is_said_to_have_ended() {
    let session = Shared {
        held: vec![stop(1, FIRST, StopReason::Entry)],
        stepped: Some(vec![stop(2, FIRST, StopReason::Entry)]),
    };
    let mut asked = started(false);
    asked.push(("threads", serde_json::json!({})));
    let said = conversation(session, &asked);
    assert_eq!(
        events(&said, "continued").len(),
        1,
        "the thread ran and stopped again, and `threads` is not what ran it: {said:#?}"
    );
    assert_eq!(events(&said, "stopped").len(), 2, "{said:#?}");
}

#[test]
fn a_stop_the_clients_own_request_ended_is_not_said_back_to_it() {
    let session = Shared {
        held: vec![stop(1, FIRST, StopReason::Entry)],
        stepped: None,
    };
    let mut asked = started(false);
    asked.push(("continue", serde_json::json!({ "threadId": 1 })));
    let said = conversation(session, &asked);
    assert!(
        events(&said, "continued").is_empty(),
        "the answer to `continue` says it: {said:#?}"
    );
}

#[test]
fn a_stop_let_go_before_the_rest_of_the_program_was_held_is_announced_all_the_same() {
    let session = Shared {
        held: vec![
            stop(1, FIRST, StopReason::Entry),
            stop(2, SECOND, StopReason::Entry),
        ],
        stepped: None,
    };
    let mut asked = started(true);
    asked.push(("threads", serde_json::json!({})));
    let said = conversation(session, &asked);
    assert_eq!(
        events(&said, "stopped").len(),
        2,
        "both stops were made, and the client hears of both: {said:#?}"
    );
    assert!(
        events(&said, "output").iter().any(|message| {
            message["body"]["output"]
                .as_str()
                .is_some_and(|text| text.contains("stop 2: the rest of the program was not held"))
        }),
        "and that the program was not held for the second: {said:#?}"
    );
}
