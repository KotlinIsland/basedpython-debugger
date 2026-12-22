//! a program bpd attached to is running while the client configures it, so it
//! can stop before the client has finished
//!
//! a launched program is held at its entry until `configurationDone`, and no
//! other stop can come before it. one bpd attached to is not held at all: a
//! breakpoint the client sets in a function the program is calling is hit at
//! once, and the stop can arrive **on the way** to the answer to the very
//! request that set it. the adapter tells a client of nothing before the
//! session begins — see `begin` — so a stop read then is held and unannounced,
//! and the wait that follows reports only what is new. found by the real
//! attach in `crates/bpd/tests/dap.rs` failing about one run in seven, with the
//! breakpoint verified and the thread held at it and the editor never told
//!
//! the fake makes that interleaving the only one: its answer to
//! `setBreakpoints` comes with a stop already held

use std::io::{BufRead as _, BufReader, Read, Write};
use std::sync::Arc;
use std::time::Duration;

use bpd_core::{
    Addressed, Reported, Reporting, Request, Response, Running, SessionId, Stop, StopReason,
};
use bpd_dap::{
    Configuration, Elsewhere, Failed, Interrupt, Launcher, ProgramOutput, Session, Started,
};

/// the interpreter's identity for the one thread this fake ever holds
const THREAD: u64 = 4242;

/// the process this fake pretends to attach to
const PID: u32 = 4243;

/// a running program whose first breakpoint is hit while it is being set
struct Attached {
    held: Vec<Stop>,
}

impl Session for Attached {
    fn dispatch(
        &mut self,
        asked: Addressed,
        _reporting: &mut dyn Reporting,
    ) -> Result<Response, Failed> {
        match asked.request {
            Request::SetBreakpoints { breakpoints } => {
                // the stop read on the way to this answer, as a real session
                // reads one that arrived on the connection before it
                self.held = vec![
                    Reported {
                        stop: 1,
                        thread: THREAD,
                        reason: StopReason::Breakpoint {
                            breakpoints: vec![0],
                            file: "/tmp/fake.py".to_string(),
                            line: 2,
                        },
                        holding: Vec::new(),
                        taken_off: None,
                    }
                    .in_session(SessionId::new(
                        std::num::NonZeroU64::new(1).expect("1 is not zero"),
                    )),
                ];
                assert!(
                    breakpoints.is_empty(),
                    "this conversation sets none, so nothing has to be resolved"
                );
                Ok(Response::BreakpointsResolved {
                    resolved: Vec::new(),
                })
            }
            // nothing new: the only stop there is was read already
            Request::Wait { deadline } => {
                if let Some(deadline) = deadline {
                    std::thread::sleep(deadline);
                }
                Ok(Response::Ran(Running::StillRunning {
                    waited: deadline.unwrap_or_default(),
                    rebound: Vec::new(),
                }))
            }
            Request::JustMyCode { on } => Ok(Response::JustMyCode(bpd_core::JustMyCode {
                on,
                libraries: Vec::new(),
            })),
            Request::Detach => {
                self.held.clear();
                Ok(Response::Detached)
            }
            other => {
                Err(format!("this fake answers what an attach asks, and got {other:?}").into())
            }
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
        // this fake has one front end, so nothing is done from another
        Vec::new()
    }

    /// this fake has one front end, so there is nobody to wait for the client to
    /// have been told
    fn announced(&mut self, _: &[Stop]) {}

    /// and nobody to be told that the client has gone
    fn left(&mut self) {}

    fn interrupt(&self) -> Result<Box<dyn Interrupt>, Failed> {
        Ok(Box::new(Unreached))
    }
}

/// nothing is interrupted in this conversation
struct Unreached;

impl Interrupt for Unreached {
    fn deliver(&mut self, request: &Request) -> Result<(), Failed> {
        Err(format!("this fake is never interrupted, and got {request:?}").into())
    }

    fn ask_to_end(&mut self) -> Result<(), Failed> {
        Err("this fake started no process and is not its parent".into())
    }

    fn terminate(&mut self) -> Result<(), Failed> {
        Err("this fake started no process and is not its parent".into())
    }
}

struct Attaches;

impl Launcher for Attaches {
    fn attach_to_process(&self, pid: u32) -> Result<Box<dyn Session>, Failed> {
        assert_eq!(pid, PID, "the pid the client named");
        Ok(Box::new(Attached { held: Vec::new() }))
    }

    fn launch(
        &self,
        _configuration: &Configuration,
        _output: Arc<dyn ProgramOutput>,
    ) -> Result<Started, Failed> {
        Err("this fake only attaches".into())
    }

    fn launch_in_terminal(
        &self,
        _configuration: &Configuration,
        _ask: &mut dyn FnMut(&bpd_dap::Invocation) -> Result<(), Failed>,
    ) -> Result<Started, Failed> {
        Err("this fake only attaches".into())
    }

    fn attach(&self, session: SessionId) -> Result<Started, Failed> {
        Err(format!("this fake holds no {session}").into())
    }
}

#[test]
fn a_stop_made_while_the_client_configured_an_attached_program_is_announced_when_it_finishes() {
    let (to_adapter, mut writes) = std::io::pipe().expect("a pipe is available");
    let (reads, from_adapter) = std::io::pipe().expect("a pipe is available");
    let served = std::thread::spawn(move || {
        bpd_dap::serve(
            &Attaches,
            Box::new(to_adapter),
            Box::new(from_adapter),
            &bpd_dap::Transport::Stdio,
        )
    });

    let mut reader = Messages::new(reads);
    let mut messages = Vec::new();
    ask(&mut writes, 1, "initialize", &serde_json::json!({}));
    ask(
        &mut writes,
        2,
        "attach",
        &serde_json::json!({ "processId": PID }),
    );
    read_until(&mut reader, &mut messages, |message| {
        message["type"] == "response" && message["request_seq"] == 2
    });
    ask(
        &mut writes,
        3,
        "setBreakpoints",
        &serde_json::json!({ "source": { "path": "/tmp/fake.py" }, "breakpoints": [] }),
    );
    ask(&mut writes, 4, "configurationDone", &serde_json::json!({}));

    // the reader is on a thread of its own so that a stop never announced
    // fails here, after a bound, rather than hanging the suite
    let (found, arrived) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        read_until(&mut reader, &mut messages, |message| {
            message["type"] == "event" && message["event"] == "stopped"
        });
        found.send(messages).ok();
    });
    let messages = arrived
        .recv_timeout(Duration::from_secs(10))
        .unwrap_or_else(|_| {
            panic!(
                "the thread held at the breakpoint was never announced, so an editor \
             shows a program running that is not"
            )
        });
    let stopped = messages.last().expect("the stop was read");
    assert_eq!(stopped["body"]["reason"], "breakpoint", "{stopped}");
    assert_eq!(
        stopped["body"]["hitBreakpointIds"],
        serde_json::json!([0]),
        "{stopped}"
    );

    ask(&mut writes, 5, "disconnect", &serde_json::json!({}));
    drop(writes);
    served
        .join()
        .expect("the adapter thread ended cleanly")
        .expect("a program given back ends the session cleanly");
}

/// send one framed request
fn ask(writes: &mut std::io::PipeWriter, seq: i64, command: &str, arguments: &serde_json::Value) {
    let body = serde_json::json!({
        "seq": seq, "type": "request", "command": command, "arguments": arguments,
    })
    .to_string();
    write!(writes, "Content-Length: {}\r\n\r\n{body}", body.len()).expect("the adapter is reading");
    writes.flush().expect("the adapter is reading");
}

/// read up to and including the first message `wanted` accepts
fn read_until(
    reader: &mut Messages,
    messages: &mut Vec<serde_json::Value>,
    wanted: impl Fn(&serde_json::Value) -> bool,
) {
    loop {
        let message = reader
            .next_message()
            .unwrap_or_else(|| panic!("the adapter hung up, having said {messages:?}"));
        let done = wanted(&message);
        messages.push(message);
        if done {
            return;
        }
    }
}

/// the adapter's output, split back into messages
struct Messages {
    reads: BufReader<std::io::PipeReader>,
}

impl Messages {
    fn new(reads: std::io::PipeReader) -> Self {
        Self {
            reads: BufReader::new(reads),
        }
    }

    fn next_message(&mut self) -> Option<serde_json::Value> {
        let mut length = None;
        loop {
            let mut line = String::new();
            if self.reads.read_line(&mut line).ok()? == 0 {
                return None;
            }
            let line = line.trim_end();
            if line.is_empty() {
                break;
            }
            if let Some(value) = line.strip_prefix("Content-Length: ") {
                length = value.parse::<usize>().ok();
            }
        }

        let mut body = vec![0u8; length?];
        self.reads.read_exact(&mut body).ok()?;
        serde_json::from_slice(&body).ok()
    }
}
