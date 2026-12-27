//! the server: MCP messages in, [`Request`]s out, one answer per call
//!
//! ## why there is only one thread here
//!
//! the DAP adapter needs two, because DAP answers a `continue` immediately and
//! the *stop* arrives later as an event — so something has to be able to reach a
//! program that is running. this front end has no events at all: a control tool
//! resumes the program and **returns the stop it produced**, and the deadline
//! every one of them carries is what makes that safe. there is nothing to
//! correlate, nothing to poll, and nothing that can block for ever
//!
//! ## what it does not do
//!
//! it makes no decision about the program. every question becomes a
//! [`Request`], and the answer is rendered rather than interpreted. two things
//! that look like decisions are not:
//!
//! - **a tool that names no stop.** the rule for that is
//!   [`bpd_core::only_stop`], in the core, because every front end has to apply
//!   it and two of them applying their own would make the same call mean two
//!   things
//! - **breakpoint ids.** a breakpoint's id is its position in the set the client
//!   sent, counting from one. there is no bookkeeping behind it:
//!   [`Request::SetBreakpoints`] already replaces the whole set, so unlike DAP —
//!   which replaces one *file's* breakpoints at a time and has to reassemble the
//!   union — there is nothing here to accumulate

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bpd_core::watch::{DataBreakpoint, Hop, Target, WatchAccess, Watchable};
use bpd_core::{
    Addressed, Detail, Exit, Forwarded, HitCondition, LogRecord, Reporting, Request, Resolved,
    Response, Running, Scope, SessionId, SourceBreakpoint, StepKind, Stop, Threads, Which,
    exit_code, only_stop,
};

use crate::prompts::prompts;
use crate::render;
use crate::resources::resources;
use crate::revision::{
    Cached, Era, LEGACY, LEGACY_VERSION, Refused, SUPPORTED, capabilities, era_of, finish,
    no_cursor, server_info,
};
use crate::session::{Configuration, Launcher, ProgramOutput, Session, Started, Stream, describe};
use crate::skills::{Skill, skills};
use crate::tools::{Tool, joined_tools, tools, withheld};
use crate::wire::{Incoming, Reader, Writer, code};

/// what an agent is told before it has read any tool description
///
/// the host decides whether a *resource* is ever read and the user decides
/// whether a *prompt* is ever invoked, so nothing load bearing may live in
/// either. this and the tool schemas are what always arrive
const INSTRUCTIONS: &str = "bpd is a python debugger. every control tool — \
    `continue_`, `step_over`, `step_in`, `step_out`, `wait`, `pause` — blocks \
    until the program stops again and **returns that stop**, so there are no \
    events to correlate. each of them requires a `deadline_ms`, and when it \
    passes the answer says the program is still running rather than inventing a \
    location for it.\n\n\
    start with `launch`, which holds the program before its first statement \
    and answers with the `session` handle: every other tool but `attach` and \
    `sessions` requires it, because what a call is about is named in the call \
    rather than remembered from the one before. \
    breakpoints, `threads`, `trail` and `replace_code` are about the process \
    and are answered while the program runs; a stack, a variable or an \
    expression needs a thread held.\n\n\
    a stop holds **one thread** and the rest of the program keeps running, so \
    several stops can be outstanding at once and a tool that is about one names \
    it. every read says which mode it was taken in, because a value read while \
    the rest of the program runs is a sample rather than a snapshot.";

/// what an agent joined to a session a DAP client opened is told first
///
/// the same tools with the same schemas, less the ones that would change what
/// the DAP client keeps — so what it needs beside [`INSTRUCTIONS`] is where the
/// sessions come from, whose program it is, and which calls it will be refused
const JOINED_INSTRUCTIONS: &str = "bpd is a python debugger, and this \
    connection is **joined** to the debug session an IDE is running: the \
    program was started from the IDE, a person is looking at it, and what you \
    do here is what they see there. start with `sessions`, which lists the \
    sessions and the `session` handle every other tool requires.\n\n\
    every control tool — `continue_`, `step_over`, `step_in`, `step_out`, \
    `wait`, `pause` — blocks until the program stops again and **returns that \
    stop**, and the IDE is told of the same stop as if one of its own buttons \
    had made it. each requires a `deadline_ms`, and when it passes the answer \
    says the program is still running. a stop the person made is returned by \
    `wait` too, at once when it is still held and nothing has returned it yet.\n\n\
    the session, its breakpoints and its configuration are the IDE's: starting \
    and ending the program and the breakpoint sets are not offered here, and \
    each is refused with the reason. breakpoints are set through the IDE, and this session stops \
    at them.\n\n\
    a stop holds **one thread** and the rest of the program keeps running, so \
    several stops can be outstanding at once and a tool that is about one names \
    it. every read says which mode it was taken in, because a value read while \
    the rest of the program runs is a sample rather than a snapshot.";

/// how many frames of a stop a control tool returns when it is not told
const FRAMES_BY_DEFAULT: u32 = 5;

/// how much of the program's own output is kept between calls
///
/// the most recent, because what a program printed just before it stopped is
/// what the stop is about. whatever fell off the front is counted and reported:
/// an agent cannot see an elision a person would
const OUTPUT_KEPT: usize = 64 << 10;

/// how many logpoint records are kept between calls
///
/// there is no bound on how many a logpoint produces — one on a hot line
/// produces millions — so this keeps the first and counts the rest
const LOGS_KEPT: usize = 200;

/// how many child processes are kept between calls
///
/// a program that starts children in a loop has no bound on this either, and
/// far fewer are worth reading than log records: they say the same thing about
/// the same program. whatever falls off is counted and reported
const CHILDREN_KEPT: usize = 50;

/// how many catches bpd did not stop for are kept between calls
///
/// a failure deciding is said once per event, so a catchpoint on an event the
/// program raises in a loop is one more each time round. whatever falls off is
/// counted and reported
const MISSED_KEPT: usize = 50;

/// how many trace records of the ui runtime are kept between calls
///
/// a busy ui writes one per scope run and one per state write, so there is no
/// bound on these either. the same number as the logs, for the same reason:
/// the first are kept and the rest counted, and an agent that wants more asks
/// more often
const RECOMPOSITIONS_KEPT: usize = 200;

/// how many writes of a watched place that held no thread are kept between
/// calls
///
/// a hook that writes a watched place in a loop says one per iteration, so
/// there is no bound on these either. the first are kept and the rest counted
const UNHELD_KEPT: usize = 200;

/// serve one MCP client over `input` and `output`
///
/// returns when the client hangs up. the debuggee never outlives it: a client
/// that vanishes leaves a program running with nothing watching it, which is the
/// state the agent itself refuses to be in
pub fn serve(
    launcher: &mut dyn Launcher,
    input: Box<dyn std::io::Read + Send>,
    output: Box<dyn std::io::Write + Send>,
) -> Result<(), crate::wire::Error> {
    let mut server = Server::new(Form::Launching(launcher), None, Arc::default());
    let served = converse(&mut server, input, output);
    server.end();
    served
}

/// serve one MCP client **joined** to sessions a DAP client opened
///
/// the same server over the same tools, less [`crate::tools::WITHHELD`], and
/// with one thing turned round: the sessions are the DAP client's, so the end
/// of this connection ends nothing. a client may hang up after every call —
/// nothing a call needs is remembered on the connection, and what no answer has
/// carried yet is kept in `pending`, which outlives it
pub fn serve_joined(
    session: Box<dyn Session>,
    pending: Arc<Pending>,
    input: Box<dyn std::io::Read + Send>,
    output: Box<dyn std::io::Write + Send>,
) -> Result<(), crate::wire::Error> {
    let mut server = Server::new(Form::Joined, Some(session), pending);
    converse(&mut server, input, output)
}

/// everything a client needs to offer a joined session's tools before there is
/// a session to join
///
/// an IDE's MCP server lists its tools up front, so what it forwards has to be
/// known with no program running. this is what a `tools/list`, a
/// `server/discover` and a `skills/get` on a joined connection would answer,
/// in one object: every schema is self-contained, its `$defs` inside it
pub fn describe_joined() -> serde_json::Value {
    let tools: Vec<serde_json::Value> = joined_tools().iter().map(Tool::listing).collect();
    let withheld: Vec<serde_json::Value> = crate::tools::WITHHELD
        .iter()
        .map(|withheld| serde_json::json!({ "name": withheld.name, "reason": withheld.reason }))
        .collect();
    let skills: Vec<serde_json::Value> = skills()
        .iter()
        .map(|skill| {
            let mut described = skill.entry();
            described["text"] = skill.contents()["text"].clone();
            described
        })
        .collect();
    serde_json::json!({
        "supportedVersions": SUPPORTED,
        "serverInfo": server_info(),
        "instructions": JOINED_INSTRUCTIONS,
        "tools": tools,
        "withheld": withheld,
        "skills": skills,
    })
}

/// answer one client's messages until it hangs up
fn converse(
    server: &mut Server<'_>,
    input: Box<dyn std::io::Read + Send>,
    output: Box<dyn std::io::Write + Send>,
) -> Result<(), crate::wire::Error> {
    let mut reader = Reader::new(input);
    let mut writer = Writer::new(output);

    loop {
        match reader.next_message() {
            Ok(None) => break Ok(()),
            Err(error) => break Err(error),
            // a notification carries no id, so JSON-RPC allows no answer to
            // one and there is nothing to say about an unknown one. nothing is
            // gated on `notifications/initialized`: what the handshake
            // revisions ask a client to wait for is the answer to its
            // `initialize`, and that is what [`Server::handshaken`] records
            Ok(Some(Incoming::Notification { .. })) => {}
            Ok(Some(Incoming::Unusable { id, reason })) => {
                // answered under a null id when there was none, which is what
                // JSON-RPC says about a message it could not read. a client
                // whose messages are silently ignored cannot tell this server
                // apart from one that has hung
                let id = id.unwrap_or(serde_json::Value::Null);
                if let Err(error) = writer.failure(&id, code::INVALID_REQUEST, &reason) {
                    break Err(error);
                }
            }
            Ok(Some(Incoming::Request { id, method, params })) => {
                let answered = match server.answer(&method, &params) {
                    Ok(result) => writer.result(&id, result),
                    Err(Refused { code, reason, data }) => {
                        writer.failure_carrying(&id, code, &reason, data)
                    }
                };
                if let Err(error) = answered {
                    break Err(error);
                }
            }
        }
    }
}

// a request this server will not answer is a [`Refused`], which is for the
// protocol going wrong: a method that does not exist, a `tools/call` with no
// `name`, a tool nobody offers. it is distinct from a **tool** that failed,
// which is a successful call whose content says what went wrong — that is the
// shape an agent actually reads
//
// arguments that are not the shape the schema says are deliberately **not** a
// `Refused`. they are the client's own mistake and the model is the one that
// has to correct it, so they are answered as a tool failure that the model is
// certain to see rather than down a channel a host is entitled to hide from it

/// what a tool call answered: json, or the reason it could not
type Answered = Result<serde_json::Value, String>;

/// which of the two servers this is
enum Form<'a> {
    /// it starts its own program, and ends it when the client goes
    Launching(&'a mut dyn Launcher),
    /// it is joined to sessions a DAP client opened, and owns none of them
    Joined,
}

/// how the MCP server answers one client
struct Server<'a> {
    form: Form<'a>,
    session: Option<Box<dyn Session>>,
    /// what the program wrote and the debuggee said that no answer has carried
    pending: Arc<Pending>,
    /// the breakpoints the last `set_breakpoints` asked for
    ///
    /// kept so that a rebinding arriving later can be reported against what was
    /// asked for. it is what the *client* said and nothing about the program
    requested: Vec<SourceBreakpoint>,
    /// the catchpoints the last `set_catchpoints` the session took asked for
    ///
    /// kept for what a catch stop holds, which is the catchpoint's own policy
    /// and is not on the stop
    catching: Vec<bpd_core::Catchpoint>,
    /// the data breakpoints last asked for, for the same reason
    requested_data: Vec<DataBreakpoint>,
    /// whether an `initialize` has been answered
    ///
    /// the one thing this server remembers about the protocol between
    /// requests, and it is the client's own declaration that it speaks a
    /// handshake revision. a 2026-07-28 request never consults it
    handshaken: bool,
}

impl<'a> Server<'a> {
    fn new(form: Form<'a>, session: Option<Box<dyn Session>>, pending: Arc<Pending>) -> Self {
        Self {
            form,
            session,
            pending,
            requested: Vec::new(),
            catching: Vec::new(),
            requested_data: Vec::new(),
            handshaken: false,
        }
    }

    fn answer(
        &mut self,
        method: &str,
        params: &serde_json::Value,
    ) -> Result<serde_json::Value, Refused> {
        let era = era_of(method, params, self.handshaken)?;
        if !era.methods().contains(&method) {
            return Err(Refused::new(
                code::METHOD_NOT_FOUND,
                era.no_such_method(method),
            ));
        }
        let (answered, cached) = match method {
            "initialize" => {
                self.handshaken = true;
                (initialize(params, self.instructions()), Cached::Not)
            }
            "ping" => (serde_json::json!({}), Cached::Not),
            "server/discover" => (discover(self.instructions()), Cached::Public),
            "tools/list" => {
                no_cursor(method, params)?;
                (
                    serde_json::json!({
                        "tools": self.tools().iter().map(Tool::listing).collect::<Vec<_>>(),
                    }),
                    Cached::Public,
                )
            }
            "tools/call" => (self.call(params)?, Cached::Not),
            "resources/list" => {
                no_cursor(method, params)?;
                let mut listed: Vec<serde_json::Value> = resources()
                    .iter()
                    .map(crate::resources::Resource::listing)
                    .collect();
                listed.extend(skills().iter().map(Skill::listing));
                (serde_json::json!({ "resources": listed }), Cached::Public)
            }
            "resources/read" => (read_resource(params, era)?, Cached::Public),
            "prompts/list" => {
                no_cursor(method, params)?;
                (
                    serde_json::json!({
                        "prompts": self
                            .prompts()
                            .iter()
                            .map(crate::prompts::Prompt::listing)
                            .collect::<Vec<_>>(),
                    }),
                    Cached::Public,
                )
            }
            // a prompt filled in with its arguments is not one of the results
            // the revision names as cacheable, and it is not kept as one
            "prompts/get" => (get_prompt(params, &self.prompts())?, Cached::Not),
            "skills/list" => {
                no_cursor(method, params)?;
                (
                    serde_json::json!({
                        "skills": skills().iter().map(Skill::entry).collect::<Vec<_>>(),
                    }),
                    Cached::Public,
                )
            }
            "skills/get" => (get_skill(params)?, Cached::Public),
            other => unreachable!("`{other}` is listed as a method of {era:?} and has no answer"),
        };
        Ok(finish(era, answered, cached))
    }

    /// what this client is told before it has read any tool description
    const fn instructions(&self) -> &'static str {
        match self.form {
            Form::Launching(_) => INSTRUCTIONS,
            Form::Joined => JOINED_INSTRUCTIONS,
        }
    }

    /// the tools this form of the server offers
    fn tools(&self) -> Vec<Tool> {
        match self.form {
            Form::Launching(_) => tools(),
            Form::Joined => joined_tools(),
        }
    }

    /// the investigations this form can carry out
    ///
    /// one that names a tool the form withholds is one an agent would be
    /// refused half way through, so it is not offered
    fn prompts(&self) -> Vec<crate::prompts::Prompt> {
        let offered = self.tools();
        prompts()
            .into_iter()
            .filter(|prompt| {
                prompt
                    .mentions
                    .iter()
                    .all(|mentioned| offered.iter().any(|tool| tool.name == *mentioned))
            })
            .collect()
    }

    fn call(&mut self, params: &serde_json::Value) -> Result<serde_json::Value, Refused> {
        let name = params
            .get("name")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| {
                Refused::new(
                    code::INVALID_PARAMS,
                    "a `tools/call` arrived with no `name`",
                )
            })?;
        let arguments = params
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| serde_json::json!({}));
        let arguments = if arguments.is_null() {
            serde_json::json!({})
        } else {
            arguments
        };

        // a tool this form withholds is bpd's, and the model that calls it has
        // read about it somewhere — a skill, a description. so it is a tool
        // failure carrying the reason, which the model is certain to see,
        // rather than the protocol error a name nobody knows is
        if matches!(self.form, Form::Joined)
            && let Some(withheld) = withheld(name)
        {
            return Ok(content(
                &format!(
                    "`{name}` is not offered on a connection joined to a session a DAP \
                     client opened: {}",
                    withheld.reason
                ),
                true,
            ));
        }
        let offered = self.tools();
        let known: Vec<&str> = offered.iter().map(|tool| tool.name).collect();
        if !known.contains(&name) {
            return Err(Refused::new(
                code::INVALID_PARAMS,
                format!("`{name}` is not a tool bpd offers. it offers: {known:?}"),
            ));
        }

        let answered = self.perform(name, &arguments);
        Ok(match answered {
            Ok(mut result) => {
                self.attach(&mut result);
                content(&text_of(&result), false)
            }
            // a tool failure is a *successful* call whose content says what went
            // wrong. that is what an agent reads — a JSON-RPC error is for the
            // protocol, and a client is entitled to hide one from the model
            Err(reason) => content(&reason, true),
        })
    }

    #[expect(
        clippy::too_many_lines,
        reason = "it is the tool table. one arm per tool, in the order \
                  `tools/list` reports them, is what makes a missing one visible"
    )]
    fn perform(&mut self, name: &str, arguments: &serde_json::Value) -> Answered {
        match name {
            "launch" => {
                let args: Launch = parse(name, arguments)?;
                self.launch(args)
            }
            "attach" => {
                let args: AttachArgs = parse(name, arguments)?;
                self.attach_to(&args)
            }
            "detach" => {
                let args: SessionOnly = parse(name, arguments)?;
                match self.ask_in(&args.session, Request::Detach)? {
                    Response::Detached => {}
                    other => unreachable!("a detach was answered with {other:?}"),
                }
                // the debuggee goes when its last session does, as it does for
                // `terminate`
                if self.session_ids().is_empty() {
                    self.session = None;
                }
                Ok(serde_json::json!({
                    "detached": true,
                    "note": "the program was given back and is running: nothing \
                             of bpd's is armed in it and the debugger tool id is \
                             free, so it can be attached to again",
                }))
            }
            "set_breakpoints" => {
                let args: SetBreakpoints = parse(name, arguments)?;
                self.set_breakpoints(args)
            }
            "data_breakpoint_info" => {
                let args: DataBreakpointInfoArgs = parse(name, arguments)?;
                let target = args.target()?;
                let frame = self.frame_of(
                    args.stop,
                    &args.session,
                    args.frame,
                    "what a data breakpoint could watch",
                )?;
                match self.ask_in(&args.session, Request::DataBreakpointInfo { frame, target })? {
                    Response::DataBreakpointInfo(Watchable::Place { place }) => {
                        Ok(serde_json::json!({
                            "watchable": true,
                            "place": place,
                            "says": format!(
                                "a write to {place} can be watched. set a data \
                                 breakpoint on `{}`",
                                place.id
                            ),
                        }))
                    }
                    Response::DataBreakpointInfo(Watchable::Refused { reason }) => {
                        Ok(serde_json::json!({
                            "watchable": false,
                            "refused": reason,
                            "says": reason.to_string(),
                        }))
                    }
                    other => {
                        unreachable!("a data breakpoint question was answered with {other:?}")
                    }
                }
            }
            "set_data_breakpoints" => {
                let args: SetDataBreakpoints = parse(name, arguments)?;
                self.set_data_breakpoints(args)
            }
            "set_exception_breakpoints" => {
                let args: ExceptionArgs = parse(name, arguments)?;
                match self.ask_in(
                    &args.session,
                    Request::SetExceptionBreakpoints {
                        raised: args.raised,
                        uncaught: args.uncaught,
                        classes: args.classes,
                    },
                )? {
                    Response::ExceptionBreakpoints(armed) => Ok(serde_json::json!({
                        // read back off the agent rather than echoed from the
                        // request: what is armed is what the agent says is armed
                        "raised": armed.raised,
                        "uncaught": armed.uncaught,
                        "classes": armed.classes,
                    })),
                    other => unreachable!("exception breakpoints were answered with {other:?}"),
                }
            }
            "set_catchpoints" => {
                let args: CatchpointArgs = parse(name, arguments)?;
                let asked = args.catchpoints.clone();
                match self.ask_in(
                    &args.session,
                    Request::SetCatchpoints {
                        catchpoints: args.catchpoints,
                    },
                )? {
                    Response::CatchpointsSet { resolved } => {
                        self.catching = asked;
                        Ok(serde_json::json!({
                            "catchpoints": render::catchpoints(&resolved),
                        }))
                    }
                    other => unreachable!("a catchpoint set was answered with {other:?}"),
                }
            }
            "debug_children" => {
                let args: DebugChildrenArgs = parse(name, arguments)?;
                match self.ask_in(&args.session, Request::DebugChildren { on: args.on })? {
                    Response::DebuggingChildren { on } => Ok(serde_json::json!({
                        // read back off the agent rather than echoed from the
                        // request: what is set is what the process that will
                        // fork says is set
                        "debugging_children": on,
                        "note": if on {
                            "a child of this program will open a session of its \
                             own and arrive **held** — a fork at the line that \
                             forked, and one that was `exec`'d at its own \
                             interpreter startup, before its program has been \
                             compiled. it is a second session: `sessions` lists \
                             it, and every tool takes its `session`. it has to \
                             be resumed like any other stop"
                        } else {
                            "a child of this program runs undebugged: a forked \
                             one gives the session up before `os.fork()` \
                             returns, and one that was `exec`'d is never \
                             reached. the child is still reported"
                        },
                    })),
                    other => unreachable!("debugging children was answered with {other:?}"),
                }
            }
            "sessions" => {
                let _: Empty = parse(name, arguments)?;
                if self.session.is_none() {
                    return Err(NO_PROGRAM.to_string());
                }
                Ok(serde_json::json!({ "sessions": render::sessions(&self.joined()) }))
            }
            "continue_" => {
                let args: Waiting = parse(name, arguments)?;
                let ran = self.ran_in(
                    &args.session,
                    Request::Run {
                        deadline: Some(args.deadline()),
                    },
                )?;
                Ok(self.outcome(ran, &args.session, args.frames))
            }
            "step_over" => self.step(name, arguments, StepKind::Over),
            "step_in" => self.step(name, arguments, StepKind::In),
            "step_in_targets" => {
                let args: FrameOnly = parse(name, arguments)?;
                let frame = self.frame_of(
                    args.stop,
                    &args.session,
                    args.frame,
                    "the calls a step in can choose between",
                )?;
                match self.ask_in(&args.session, Request::StepInTargets { frame })? {
                    Response::StepInTargets(targets) => {
                        Ok(serde_json::json!({ "targets": targets }))
                    }
                    other => unreachable!("step in targets were answered with {other:?}"),
                }
            }
            "step_out" => self.step(name, arguments, StepKind::Out),
            "wait" => {
                let args: Waiting = parse(name, arguments)?;
                let ran = self.ran_in(
                    &args.session,
                    Request::Wait {
                        deadline: Some(args.deadline()),
                    },
                )?;
                Ok(self.outcome(ran, &args.session, args.frames))
            }
            "pause" => {
                let args: Waiting = parse(name, arguments)?;
                let running = match self.ask_in(&args.session, Request::Pause)? {
                    Response::Pausing { running } => running,
                    other => unreachable!("a pause was answered with {other:?}"),
                };
                let ran = self.ran_in(
                    &args.session,
                    Request::Wait {
                        deadline: Some(args.deadline()),
                    },
                )?;
                let mut answer = self.outcome(ran, &args.session, args.frames);
                answer["running"] = serde_json::json!(running);
                if running.is_empty() {
                    // `running` is what the agent saw *excluding* what it is
                    // holding, so an empty one has two causes and naming the
                    // wrong one would tell a client its program is stuck in
                    // native code when bpd is what is holding it still
                    let held = self.held_stops();
                    answer["note"] = if held.is_empty() {
                        "the pause is armed and no thread was running python \
                         when it went on. bpd is holding nothing either, so \
                         every thread of the program is parked in a C call, \
                         where there is no monitoring event to hold one at — \
                         nothing will arrive until one of them comes back into \
                         python"
                            .into()
                    } else {
                        format!(
                            "the pause is armed and no thread that bpd is not \
                             already holding was running python. it is holding \
                             {}, and a held thread reaches no line until it is \
                             resumed — so `resume` one of them, or wait for a \
                             thread parked in a C call to come back into python",
                            held.len()
                        )
                        .into()
                    };
                }
                Ok(answer)
            }
            "resume" => {
                let args: Resume = parse(name, arguments)?;
                let which = match args.threads {
                    Some(threads) => Which::Named { threads },
                    None => Which::All,
                };
                match self.ask_in(&args.session, Request::Resume { which })? {
                    Response::Resumed { threads } => Ok(serde_json::json!({
                        "resumed": threads,
                        "held": self.held_now(),
                    })),
                    other => unreachable!("a resume was answered with {other:?}"),
                }
            }
            "stack" => {
                let args: StackArgs = parse(name, arguments)?;
                let stop = self.stop_of(args.stop, &args.session, "the stack")?;
                match self.ask_in(
                    &args.session,
                    Request::Stack {
                        stop,
                        top: args.top,
                    },
                )? {
                    Response::Stack(walked) => Ok(render::stack(&walked)),
                    other => unreachable!("a stack walk was answered with {other:?}"),
                }
            }
            "variables" => {
                let args: VariablesArgs = parse(name, arguments)?;
                let frame = self.frame_of(
                    args.stop,
                    &args.session,
                    args.frame,
                    "the variables of a scope",
                )?;
                match self.ask_in(
                    &args.session,
                    Request::Variables {
                        frame,
                        scope: args.scope,
                        detail: args.detail,
                        selection: bpd_core::Selection {
                            names: args.names,
                            objects: args.objects,
                        },
                    },
                )? {
                    Response::Variables(read) => Ok(render::variables(&read)),
                    other => unreachable!("a scope read was answered with {other:?}"),
                }
            }
            "facts" => {
                let args: FactsArgs = parse(name, arguments)?;
                let frame = self.frame_of(
                    args.stop,
                    &args.session,
                    args.frame,
                    "what is provable about a frame's names",
                )?;
                match self.ask_in(
                    &args.session,
                    Request::Facts {
                        frame,
                        names: args.names,
                        limit: args.limit,
                    },
                )? {
                    Response::Facts(facts) => Ok(render::facts(&facts)),
                    other => unreachable!("a fact request was answered with {other:?}"),
                }
            }
            "template_context" => {
                let args: TemplateContextArgs = parse(name, arguments)?;
                let frame = self.frame_of(
                    args.stop,
                    &args.session,
                    args.frame,
                    "the template context of a frame",
                )?;
                match self.ask_in(
                    &args.session,
                    Request::TemplateContext {
                        frame,
                        detail: args.detail,
                    },
                )? {
                    Response::TemplateContext(context) => Ok(render::template_context(&context)),
                    other => unreachable!("a template context was answered with {other:?}"),
                }
            }
            "evaluate" => {
                let args: EvaluateArgs = parse(name, arguments)?;
                let frame = self.frame_of(
                    args.stop,
                    &args.session,
                    args.frame,
                    "evaluating an expression",
                )?;
                match self.ask_in(
                    &args.session,
                    Request::Evaluate {
                        frame,
                        expression: args.expression,
                        detail: args.detail,
                        statements: args.statements,
                    },
                )? {
                    Response::Evaluated(result) => Ok(render::evaluated(&result)),
                    other => unreachable!("an evaluation was answered with {other:?}"),
                }
            }
            "set_variable" => {
                let args: SetVariableArgs = parse(name, arguments)?;
                let frame =
                    self.frame_of(args.stop, &args.session, args.frame, "writing a variable")?;
                match self.ask_in(
                    &args.session,
                    Request::SetVariable {
                        frame,
                        scope: args.scope,
                        name: args.name,
                        value: args.value,
                        detail: args.detail,
                    },
                )? {
                    Response::Evaluated(result) => Ok(render::evaluated(&result)),
                    other => unreachable!("a variable write was answered with {other:?}"),
                }
            }
            "set_next_statement" => {
                let args: SetNextStatementArgs = parse(name, arguments)?;
                let frame = self.frame_of(
                    args.stop,
                    &args.session,
                    args.frame,
                    "setting the next statement",
                )?;
                match self.ask_in(
                    &args.session,
                    Request::SetNextStatement {
                        frame,
                        line: args.line,
                    },
                )? {
                    Response::Jumped(jumped) => Ok(render::jumped(&jumped)),
                    other => unreachable!("a jump was answered with {other:?}"),
                }
            }
            "restart_frame" => {
                let args: RestartFrameArgs = parse(name, arguments)?;
                let frame =
                    self.frame_of(args.stop, &args.session, args.frame, "restarting a frame")?;
                match self.ask_in(
                    &args.session,
                    Request::RestartFrame {
                        frame,
                        again: args.again,
                    },
                )? {
                    Response::Restarted(restarted) => Ok(render::restarted(&restarted)),
                    other => unreachable!("a restart was answered with {other:?}"),
                }
            }
            "record" => {
                let args: RecordArgs = parse(name, arguments)?;
                match self.ask_in(
                    &args.session,
                    Request::Record {
                        on: args.on,
                        depth: args.depth,
                    },
                )? {
                    Response::Recording { on, held, dropped } => {
                        Ok(render::recording(on, held, dropped))
                    }
                    other => unreachable!("a recording was answered with {other:?}"),
                }
            }
            "trail" => {
                let args: SessionOnly = parse(name, arguments)?;
                match self.ask_in(&args.session, Request::Trail)? {
                    Response::Trail(trail) => Ok(render::trail(&trail)),
                    other => unreachable!("a trail was answered with {other:?}"),
                }
            }
            "recompositions" => {
                let args: SessionOnly = parse(name, arguments)?;
                match self.ask_in(&args.session, Request::Recompositions)? {
                    Response::Recompositions(ring) => Ok(render::recompositions(&ring)),
                    other => unreachable!("the trace ring was answered with {other:?}"),
                }
            }
            "just_my_code" => {
                let args: JustMyCodeArgs = parse(name, arguments)?;
                match self.ask_in(&args.session, Request::JustMyCode { on: args.on })? {
                    Response::JustMyCode(set) => Ok(serde_json::json!({
                        // read back off the agent rather than echoed
                        "just_my_code": set.on,
                        "libraries": set.libraries,
                    })),
                    other => unreachable!("just-my-code was answered with {other:?}"),
                }
            }
            "watch_recompositions" => {
                let args: WatchRecompositionsArgs = parse(name, arguments)?;
                match self.ask_in(&args.session, Request::WatchRecompositions { on: args.on })? {
                    Response::WatchingRecompositions { on } => Ok(render::watching(on)),
                    other => unreachable!("the recomposition watch was answered with {other:?}"),
                }
            }
            "retainers" => {
                let args: RetainersArgs = parse(name, arguments)?;
                let frame = self.frame_of(
                    args.stop,
                    &args.session,
                    args.frame,
                    "what is holding an object",
                )?;
                match self.ask_in(
                    &args.session,
                    Request::Retainers {
                        frame,
                        expression: args.expression,
                    },
                )? {
                    Response::Retainers(retainers) => Ok(render::retainers(&retainers)),
                    other => unreachable!("a retainer walk was answered with {other:?}"),
                }
            }
            "replace_code" => {
                let args: ReplaceCodeArgs = parse(name, arguments)?;
                if args.files().is_empty() {
                    // an empty set asks for nothing to change, which is not
                    // something a replacement can answer. said here rather than
                    // left to the engine, because the engine would be answering
                    // about a process nobody asked it about
                    return Err(
                        "`replace_code` needs `file` or `files` — the path of a file \
                                whose code to replace, on the debuggee's own filesystem. an \
                                empty set asks for nothing to change, which is not something a \
                                replacement can answer"
                            .to_string(),
                    );
                }
                match self.ask_in(
                    &args.session,
                    Request::ReplaceCode {
                        files: args.files(),
                        remap: args.remap,
                        retranspiled: args.retranspiled,
                        even_under_a_live_frame: args.even_under_a_live_frame,
                    },
                )? {
                    Response::Replaced(replaced) => Ok(render::replaced(&replaced)),
                    other => unreachable!("a code replacement was answered with {other:?}"),
                }
            }
            "threads" => {
                let args: ThreadsArgs = parse(name, arguments)?;
                match self.ask_in(
                    &args.session,
                    Request::Threads {
                        settle: args.settle(),
                    },
                )? {
                    Response::Threads(census) => Ok(render::threads(&census)),
                    other => unreachable!("a thread census was answered with {other:?}"),
                }
            }
            "stop_the_world" => {
                let args: WorldArgs = parse(name, arguments)?;
                let stop = self.stop_of(args.stop, &args.session, "stopping the world")?;
                match self.ask_in(
                    &args.session,
                    Request::StopTheWorld {
                        stop,
                        settle: args.settle(),
                    },
                )? {
                    Response::WorldStopped(stopped) => Ok(render::world(&stopped)),
                    other => unreachable!("stopping the world was answered with {other:?}"),
                }
            }
            "run_script" => {
                let args: RunScript = parse(name, arguments)?;
                let stop = self.stop_of(args.stop, &args.session, "running a debug script")?;
                match self.ask_in(
                    &args.session,
                    Request::RunScript {
                        stop,
                        script: bpd_core::Script {
                            steps: args.steps,
                            budget: args.budget,
                        },
                    },
                )? {
                    Response::Transcript(ran) => Ok(render::transcript(&ran)),
                    other => unreachable!("a debug script was answered with {other:?}"),
                }
            }
            "state" => {
                let args: StateArgs = parse(name, arguments)?;
                let session = args.session.clone();
                let stop = self.stop_of(args.stop, &session, "the state of a stop")?;
                match self.ask_in(
                    &session,
                    Request::Query {
                        stop,
                        query: args.query(),
                    },
                )? {
                    Response::State(snapshot) => Ok(render::state(&snapshot)),
                    other => unreachable!("a state query was answered with {other:?}"),
                }
            }
            "diff" => {
                let args: DiffArgs = parse(name, arguments)?;
                match self.ask_in(
                    &args.session,
                    Request::Diff {
                        before: args.before,
                        after: args.after,
                    },
                )? {
                    Response::Difference(difference) => Ok(render::difference(&difference)),
                    other => unreachable!("a difference was answered with {other:?}"),
                }
            }
            "terminate" => {
                let args: TerminateArgs = parse(name, arguments)?;
                let named = self.session_named(&args.session, "ending the program")?;
                if args.graceful {
                    return self.ask_to_end(&args.session, named);
                }
                let last = self.session_ids().len() <= 1;
                let held = self
                    .session
                    .as_mut()
                    .ok_or_else(|| NO_PROGRAM.to_string())?;
                held.terminate(Some(named))
                    .map_err(|error| describe(error.as_ref()))?;
                // the debuggee goes when its last session does. ending one of
                // several leaves the others, and a server that forgot the whole
                // debuggee would strand every process it still holds
                if last {
                    self.session = None;
                }
                Ok(serde_json::json!({ "terminated": true }))
            }
            other => unreachable!("`{other}` was accepted as a tool and has no implementation"),
        }
    }

    /// what starts a program, for the two tools that do
    fn launcher(&mut self) -> &mut dyn Launcher {
        match &mut self.form {
            Form::Launching(launcher) => &mut **launcher,
            Form::Joined => unreachable!(
                "a joined connection withholds every tool that starts a program, \
                 and one of them was performed"
            ),
        }
    }

    // ---- the tools that need more than one request -----------------------

    /// the graceful `terminate`: the signal, and then everything held let go
    ///
    /// a thread held at a stop runs no python, the program's handler among it.
    /// the session goes on and the agent is the one that waits, because a tool
    /// call is not somewhere a program's cleanup can take as long as it takes
    fn ask_to_end(&mut self, handle: &str, named: SessionId) -> Answered {
        let held = self
            .session
            .as_mut()
            .ok_or_else(|| NO_PROGRAM.to_string())?;
        held.ask_to_end(Some(named))
            .map_err(|error| describe(error.as_ref()))?;
        let holding = held.held().iter().any(|stop| stop.session == named);
        if holding {
            match self.ask_in(handle, Request::Resume { which: Which::All })? {
                Response::Resumed { .. } => {}
                other => unreachable!("a resume was answered with {other:?}"),
            }
        }
        Ok(serde_json::json!({ "asked": true }))
    }

    fn launch(&mut self, args: Launch) -> Answered {
        if self.session.is_some() {
            return Err(format!(
                "this server already holds a program, as {}. `terminate` it \
                 before launching another",
                self.session_ids()
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }

        let configuration = Configuration {
            program: args.program,
            python: args.python,
            args: args.args,
            launcher: args.launcher,
        };
        let output = Arc::clone(&self.pending) as Arc<dyn ProgramOutput>;
        let started = self
            .launcher()
            .launch(&configuration, output)
            .map_err(|error| describe(error.as_ref()))?;

        match started {
            Started::Stopped(session) => {
                self.session = Some(session);
                let held = self.held_stops();
                let entry = held.into_iter().next().ok_or_else(|| {
                    "the program was launched and reported no stop, so there is \
                     nothing held to bind a breakpoint against"
                        .to_string()
                })?;
                let mut answer = render::stop(&entry);
                answer["outcome"] = "stopped".into();
                self.with_frames(
                    &mut answer,
                    &entry.session.handle(),
                    entry.stop,
                    args.frames,
                )?;
                Ok(answer)
            }
            Started::ExitedBeforeStopping { code } => Ok(serde_json::json!({
                "outcome": "exited_before_stopping",
                "exit_code": code,
                "note": "the program never reached its first statement — it did \
                         not compile, or the interpreter refused to start it. \
                         what it said is in `output`, in the interpreter's own \
                         words",
            })),
        }
    }

    fn attach_to(&mut self, args: &AttachArgs) -> Answered {
        if self.session.is_some() {
            return Err(
                "this server already holds a program. `terminate` or `detach` \
                        it before attaching to another"
                    .to_string(),
            );
        }
        let session = self
            .launcher()
            .attach(args.pid)
            .map_err(|error| describe(error.as_ref()))?;
        self.session = Some(session);
        let open = self.session_ids();
        let [attached] = open.as_slice() else {
            unreachable!("a program bpd has just attached to holds one session, and held {open:?}")
        };
        Ok(serde_json::json!({
            "outcome": "attached",
            "session": attached.handle(),
            "note": "the program is **running** and nothing is held: it was \
                     running before bpd arrived and goes on running. set \
                     breakpoints on it now, or `pause` it. a breakpoint on a line \
                     only a module body or a class body holds is refused, because \
                     those ran before bpd attached. its output goes where it \
                     went before, and is not in these answers: bpd did not start \
                     it. `detach` gives it back",
        }))
    }

    fn set_breakpoints(&mut self, args: SetBreakpoints) -> Answered {
        let session = &args.session;
        // the id is the position in the set, counting from one. there is nothing
        // to remember: the request replaces the whole set, so an id means the
        // same thing to the client and to the agent without a table in between
        let breakpoints: Vec<SourceBreakpoint> = args
            .breakpoints
            .into_iter()
            .enumerate()
            .map(|(index, wanted)| {
                let id = u32::try_from(index + 1)
                    .expect("a set of more than four billion breakpoints cannot be sent");
                SourceBreakpoint {
                    id,
                    file: wanted.file,
                    line: wanted.line,
                    condition: wanted.condition,
                    hits: wanted.hits,
                    log: wanted.log,
                    after: wanted.after,
                    suspend: wanted.suspend,
                    access: wanted.access,
                }
            })
            .collect();
        self.requested.clone_from(&breakpoints);

        match self.ask_in(
            session,
            Request::SetBreakpoints {
                breakpoints: breakpoints.clone(),
            },
        )? {
            Response::BreakpointsResolved { resolved } => Ok(serde_json::json!({
                "breakpoints": render::breakpoints(&resolved, &breakpoints),
            })),
            other => unreachable!("a breakpoint set was answered with {other:?}"),
        }
    }

    fn set_data_breakpoints(&mut self, args: SetDataBreakpoints) -> Answered {
        // numbered by position, as the source breakpoints are and for the same
        // reason. the two sets are apart, so the ids are too: a report names a
        // data breakpoint under `data_breakpoints` and never under
        // `breakpoints`
        let breakpoints: Vec<DataBreakpoint> = args
            .breakpoints
            .into_iter()
            .enumerate()
            .map(|(index, wanted)| DataBreakpoint {
                id: u32::try_from(index + 1)
                    .expect("a set of more than four billion breakpoints cannot be sent"),
                place: wanted.place,
                access: wanted.access,
                condition: wanted.condition,
                hits: wanted.hits,
            })
            .collect();
        self.requested_data.clone_from(&breakpoints);
        match self.ask_in(
            &args.session,
            Request::SetDataBreakpoints {
                breakpoints: breakpoints.clone(),
            },
        )? {
            Response::DataBreakpointsResolved { resolved } => Ok(serde_json::json!({
                "data_breakpoints": render::data_breakpoints(&resolved, &breakpoints),
            })),
            other => unreachable!("a data breakpoint set was answered with {other:?}"),
        }
    }

    fn step(&mut self, name: &str, arguments: &serde_json::Value, kind: StepKind) -> Answered {
        // `target` is `step_in`'s alone, and the other two refuse it as an
        // argument they do not take
        let args: Stepping = if kind == StepKind::In {
            parse::<SteppingIn>(name, arguments)?.into()
        } else {
            parse(name, arguments)?
        };
        let stop = self.stop_of(args.stop, &args.session, "stepping a thread")?;
        match self.ask_in(
            &args.session,
            Request::Step {
                stop,
                kind,
                target: args.target,
            },
        )? {
            Response::Resumed { .. } => {}
            other => unreachable!("a step was answered with {other:?}"),
        }
        let ran = self.ran_in(
            &args.session,
            Request::Wait {
                deadline: Some(args.deadline()),
            },
        )?;
        Ok(self.outcome(ran, &args.session, args.frames))
    }

    // ---- what the program did --------------------------------------------

    fn ran_in(&mut self, session: &str, request: Request) -> Result<Running, String> {
        match self.ask_in(session, request)? {
            Response::Ran(running) => Ok(running),
            other => unreachable!("a wait was answered with {other:?}"),
        }
    }

    /// what a control tool answers: the stop it produced, or why there is none
    fn outcome(&mut self, running: Running, session: &str, frames: u32) -> serde_json::Value {
        let rebound = match &running {
            Running::Stopped { rebound, .. }
            | Running::Exited { rebound, .. }
            | Running::Ended { rebound }
            | Running::Finishing { rebound, .. }
            | Running::StillRunning { rebound, .. } => rebound.clone(),
        };

        let mut answer = match running {
            Running::Stopped { stop, .. } => {
                let mut stopped = render::stop(&stop);
                stopped["outcome"] = "stopped".into();
                // a breakpoint whose policy is `all` holds the rest of the
                // program before anything is read off this stop, as the
                // `stop_the_world` tool would
                if self.suspends_all(&stop.reason) {
                    match self.ask_in(
                        session,
                        Request::StopTheWorld {
                            stop: stop.stop,
                            settle: Threads::SETTLE,
                        },
                    ) {
                        Ok(Response::WorldStopped(world)) => {
                            stopped["world"] = render::world(&world);
                        }
                        Ok(other) => unreachable!("stopping the world was answered with {other:?}"),
                        Err(reason) => stopped["world_unread"] = reason.into(),
                    }
                }
                // the stop was made whatever becomes of reading it, and this is
                // the one answer it is in. somebody else at the same session can
                // have let the thread go since, and a call that failed over that
                // would leave the stop never said
                if let Err(reason) = self.with_frames(&mut stopped, session, stop.stop, frames) {
                    stopped["frames_unread"] = reason.into();
                }
                stopped
            }
            // `output_complete` is on every exit rather than only the unusual
            // one, because an agent reading a field that appears only when
            // something is wrong cannot tell "nothing was wrong" from "this
            // server does not report it". the note is what carries the reason,
            // and it is only there when there is one
            Running::Exited { status, output, .. } => {
                let mut exited = serde_json::json!({
                    "outcome": "exited",
                    "exit_code": exit_code(status),
                    "output_complete": output == Forwarded::Everything,
                });
                if output == Forwarded::StillHeldOpen {
                    // what bpd waited for and did not get, rather than the
                    // reason it did not get it. naming a cause bpd did not
                    // watch for would be the invention this field exists to
                    // avoid
                    exited["note"] = "the program has exited and its output is still being \
                                      written: bpd waited for the stream it wrote to and it \
                                      did not end, which is what a child outliving the \
                                      program looks like. output after this point was \
                                      written by whatever still holds that stream and not \
                                      by the program that just ended, so it cannot be read \
                                      as part of this run"
                        .into();
                }
                exited
            }
            // a separate outcome from `exited`, and deliberately **without** an
            // `exit_code` field rather than with a null one: the program is
            // over and the number is not bpd's to give
            Running::Ended { .. } => serde_json::json!({
                "outcome": "ended",
                "note": "the program is over and bpd cannot say what it exited \
                         with. bpd did not start that process — it connected to \
                         bpd's listener — so bpd is not its parent, cannot reap \
                         it and never learns its exit status. every stop it had \
                         has ended with it",
            }),
            Running::Finishing { threads, .. } => serde_json::json!({
                "outcome": "finishing",
                "held": threads,
                "note": "the program has run to its end with threads still held. \
                         it cannot exit: the interpreter finalizes by joining \
                         its non-daemon threads and a held one cannot be joined, \
                         so the process is sitting there until they are resumed",
            }),
            // never rendered as a stop. no thread is held, nothing was read off
            // the program, and the program is executing while this is read
            Running::StillRunning { waited, .. } => serde_json::json!({
                "outcome": "timed_out",
                "waited_ms": u64::try_from(waited.as_millis()).unwrap_or(u64::MAX),
                "held": self.held_now(),
                "note": "the deadline passed and the program is still running. \
                         this is not a stop: nothing was held and nothing was read \
                         off the program, so bpd reports no location for it — \
                         not even a sampled one. `threads` is answered while it \
                         runs and says where each thread is, as the sample it is. \
                         `wait` keeps waiting without touching the program; \
                         `pause` holds the next thread that reaches a line, and \
                         then its frames can be asked about",
            }),
        };

        // the two sets are numbered apart, so which one an id is of is the
        // binding's to say rather than the id's
        let (watches, rebound): (Vec<Resolved>, Vec<Resolved>) =
            rebound.into_iter().partition(Resolved::is_of_a_watch);
        if !rebound.is_empty() {
            // loading a file changes what a breakpoint resolves to, and it
            // happened while the program was running. a client never told would
            // go on believing a breakpoint is unbound
            answer["rebound"] = serde_json::json!(render::breakpoints(&rebound, &self.requested));
        }
        if !watches.is_empty() {
            // a watched dict was freed while the program ran, and nothing will
            // write it again. said now, because the breakpoint's set was
            // answered long ago as watching
            answer["rebound_data_breakpoints"] =
                serde_json::json!(render::data_breakpoints(&watches, &self.requested_data));
        }
        answer
    }

    /// whether a stop was made by a breakpoint whose policy is to hold every
    /// thread
    fn suspends_all(&self, reason: &bpd_core::StopReason) -> bool {
        if let bpd_core::StopReason::Caught { catchpoints, .. } = reason {
            return self.catching.iter().any(|catchpoint| {
                catchpoints.contains(&catchpoint.id) && catchpoint.suspend == bpd_core::Suspend::All
            });
        }
        let (bpd_core::StopReason::Breakpoint { breakpoints, .. }
        | bpd_core::StopReason::AttributeAccess { breakpoints, .. }) = reason
        else {
            return false;
        };
        self.requested.iter().any(|breakpoint| {
            breakpoints.contains(&breakpoint.id) && breakpoint.suspend == bpd_core::Suspend::All
        })
    }

    /// add the top of a stop's stack to an answer about it
    fn with_frames(
        &mut self,
        answer: &mut serde_json::Value,
        session: &str,
        stop: u64,
        frames: u32,
    ) -> Result<(), String> {
        if frames == 0 {
            return Ok(());
        }
        match self.ask_in(
            session,
            Request::Stack {
                stop,
                top: Some(frames),
            },
        )? {
            Response::Stack(walked) => {
                let rendered = render::stack(&walked);
                for (key, value) in rendered
                    .as_object()
                    .expect("a rendered stack is an object")
                    .clone()
                {
                    answer[key] = value;
                }
                Ok(())
            }
            other => unreachable!("a stack walk was answered with {other:?}"),
        }
    }

    // ---- the plumbing -----------------------------------------------------

    /// ask one session for something, rendering a failure as a tool failure
    ///
    /// every such tool names its session, and that is the whole of the address.
    /// a stop number counts within one session — every agent counts its stops
    /// from one — so the stop a request is about is looked for among the named
    /// session's own stops, never resolved across all of them first. a number
    /// the named session does not hold is refused naming that session, even
    /// when another session holds a stop with that number: that stop is another
    /// program's, and answering about it, or saying the call is about it, would
    /// be reading the number as unique where it is not
    ///
    /// a program that has ended is the engine's to answer, since how it ended is
    /// what the caller has to be told
    fn ask_in(&mut self, handle: &str, request: Request) -> Result<Response, String> {
        let wanted = request.name();
        let named = self.session_named(handle, wanted)?;
        if let Some(stop) = request.stop()
            && self.ended(Some(named)).is_none()
        {
            let held = self.held_stops();
            let its: Vec<u64> = held
                .iter()
                .filter(|held| held.session == named)
                .map(|held| held.stop)
                .collect();
            if !its.contains(&stop) {
                let others: Vec<String> = held
                    .iter()
                    .filter(|held| held.stop == stop)
                    .map(|held| held.session.to_string())
                    .collect();
                let elsewhere = if others.is_empty() {
                    String::new()
                } else {
                    format!(
                        " — the stop {stop} that is held is {}'s, which is \
                         another program's",
                        others.join(" and ")
                    )
                };
                return Err(format!(
                    "{named} holds no stop {stop}: the stops it holds now are \
                     {its:?}. a stop number counts within the session that \
                     reported it{elsewhere}. a stop ends when its thread is \
                     resumed, and the thread has run on since"
                ));
            }
        }
        let asked = Addressed::to(named, request);
        let Self {
            session, pending, ..
        } = self;
        let session = session.as_mut().ok_or_else(|| NO_PROGRAM.to_string())?;
        session
            .dispatch(asked, &mut &**pending)
            .map_err(|error| describe(error.as_ref()))
    }

    /// the session a handle names, refused when this debuggee holds no such one
    ///
    /// every tool that is about a program names its session, because MCP's
    /// 2026-07-28 revision keeps no state between requests that a request does
    /// not name — and because a stop number alone is unique in one session and
    /// no further. a handle another process minted, or one of a session this
    /// server has let go of, is refused here rather than resolved to the
    /// nearest, for the reason [`bpd_core::only_session`] refuses an id nothing
    /// holds. a session whose program has ended is not let go of until
    /// `terminate` or `detach`, and is answered with how it ended
    fn session_named(&self, handle: &str, wanted: &'static str) -> Result<SessionId, String> {
        let named = SessionId::from_handle(handle).map_err(|error| error.to_string())?;
        let Some(session) = &self.session else {
            return Err(format!("{named} is not open: {NO_PROGRAM}"));
        };
        let named = bpd_core::only_session(&self.session_ids(), Some(named), wanted)
            .map_err(|error| error.to_string())?;
        session
            .reachable(named)
            .map_err(|error| describe(error.as_ref()))?;
        Ok(named)
    }

    fn session_ids(&self) -> Vec<SessionId> {
        self.joined()
            .into_iter()
            .map(|joined| joined.session)
            .collect()
    }

    fn joined(&self) -> Vec<bpd_core::Joined> {
        self.session
            .as_ref()
            .map(|session| session.sessions())
            .unwrap_or_default()
    }

    fn held_stops(&self) -> Vec<Stop> {
        self.session
            .as_ref()
            .map(|session| session.held())
            .unwrap_or_default()
    }

    fn held_now(&self) -> Vec<serde_json::Value> {
        self.held_stops().iter().map(render::stop).collect()
    }

    /// how one session's program ended, or `None` while there is one
    fn ended(&self, session: Option<SessionId>) -> Option<Exit> {
        self.session.as_ref().and_then(|held| held.ended(session))
    }

    /// the stop a tool is about, or the rule for why it cannot be decided
    ///
    /// naming a session narrows the stops it is decided among, which is the
    /// whole use of the argument on a tool that is about one thread: two
    /// sessions each holding one stop is two stops, and "the only one" is then
    /// a question about a program rather than about the debugger
    fn stop_of(
        &self,
        given: Option<u64>,
        session: &str,
        wanted: &'static str,
    ) -> Result<u64, String> {
        let named = self.session_named(session, wanted)?;
        if let Some(stop) = given {
            return Ok(stop);
        }
        let held: Vec<Stop> = self
            .held_stops()
            .into_iter()
            .filter(|stop| stop.session == named)
            .collect();
        only_stop(&held, self.ended(Some(named)), wanted).map_err(|error| error.to_string())
    }

    fn frame_of(
        &self,
        stop: Option<u64>,
        session: &str,
        depth: u32,
        wanted: &'static str,
    ) -> Result<bpd_core::FrameId, String> {
        Ok(bpd_core::FrameId {
            stop: self.stop_of(stop, session, wanted)?,
            depth,
        })
    }

    /// hang the program's own output, and what a logpoint said, on an answer
    ///
    /// only when there is something. an `output` key that is always there and
    /// usually empty is noise in a context window that is being spent
    fn attach(&mut self, answer: &mut serde_json::Value) {
        self.pending.carry(answer);
        if !answer.is_object() {
            unreachable!("every tool answers with an object, and one answered with {answer}");
        }
    }

    /// end the debuggee, if one was ever started
    ///
    /// only the server that starts programs calls it: a joined connection's end
    /// is the end of a conversation, and the sessions are the DAP client's
    ///
    /// a failure here is not reportable: the client is going away, and the only
    /// thing left that could be told is the process that has just been asked to
    /// stop existing
    fn end(&mut self) {
        let Some(held) = self.session.as_mut() else {
            return;
        };
        // every session, not the only one: a debugged fork is a second process
        // and one left running with nothing watching it is exactly the state
        // this exists to prevent. one bpd did not start refuses, which is not a
        // failure to report here — there is nobody left to report it to
        for joined in held.sessions() {
            let ended = held.terminate(Some(joined.session));
            drop(ended);
        }
    }
}

/// what a tool that needs a program says when there is none
const NO_PROGRAM: &str = "no program is running. `launch` one first, or `attach` \
    to one that is already running";

/// the answer to `initialize`, in the revision the client asked for
fn initialize(params: &serde_json::Value, instructions: &str) -> serde_json::Value {
    let asked = params
        .get("protocolVersion")
        .and_then(serde_json::Value::as_str);
    // a version this server understands is echoed; anything else is answered
    // with the newest handshake revision, which is the client's cue to decide.
    // 2026-07-28 is not echoed: it has no handshake, and a client that names it
    // here is about to speak a revision whose requests carry what this answer
    // would be settling
    let version = match asked {
        Some(asked) if LEGACY.contains(&asked) => asked,
        _ => LEGACY_VERSION,
    };

    serde_json::json!({
        "protocolVersion": version,
        "capabilities": capabilities(Era::Handshake),
        "serverInfo": server_info(),
        "instructions": instructions,
    })
}

/// the answer to `server/discover`
///
/// what `initialize` said, said in 2026-07-28's shape: the revisions a request
/// may name rather than the one picked, and the identity in `_meta`, which
/// [`finish`] puts on every answer of the revision
fn discover(instructions: &str) -> serde_json::Value {
    serde_json::json!({
        "supportedVersions": SUPPORTED,
        "capabilities": capabilities(Era::Stateless),
        "instructions": instructions,
    })
}

/// answer a `resources/read`
///
/// a uri nobody offers is a JSON-RPC failure rather than a document saying so:
/// the host chose the uri, the model never sees it, and a page of prose in place
/// of the page that was asked for is a thing an agent could read as true
fn read_resource(params: &serde_json::Value, era: Era) -> Result<serde_json::Value, Refused> {
    let uri = params
        .get("uri")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| {
            Refused::new(
                code::INVALID_PARAMS,
                "a `resources/read` arrived with no `uri`",
            )
        })?;

    if let Some(found) = resources().iter().find(|resource| resource.uri == uri) {
        return Ok(serde_json::json!({ "contents": [found.contents()] }));
    }
    if let Some(found) = skills().iter().find(|skill| skill.uri() == uri) {
        return Ok(serde_json::json!({ "contents": [found.contents()] }));
    }

    let mut offered: Vec<String> = resources()
        .iter()
        .map(|resource| resource.uri.to_string())
        .collect();
    offered.extend(skills().iter().map(Skill::uri));
    Err(Refused::new(
        era.not_found(),
        format!("bpd offers no resource at `{uri}`. it offers: {offered:?}"),
    ))
}

/// answer a `skills/get`
///
/// a uri that is not one of this server's SKILL.md files is invalid params, as
/// the extension says: the same answer `resources/read` gives a uri nothing is
/// at, and never a manifest of something nearby
fn get_skill(params: &serde_json::Value) -> Result<serde_json::Value, Refused> {
    let uri = params
        .get("uri")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| {
            Refused::new(
                code::INVALID_PARAMS,
                "a `skills/get` names the uri of a SKILL.md, and this one names none",
            )
        })?;
    let served = skills();
    let found = served
        .iter()
        .find(|skill| skill.uri() == uri)
        .ok_or_else(|| {
            Refused::new(
                code::INVALID_PARAMS,
                format!(
                    "bpd serves no skill at `{uri}`. the skills it serves are at: {:?}",
                    served.iter().map(Skill::uri).collect::<Vec<_>>()
                ),
            )
        })?;
    Ok(serde_json::json!({ "skill": found.entry() }))
}

/// answer a `prompts/get`
fn get_prompt(
    params: &serde_json::Value,
    offered: &[crate::prompts::Prompt],
) -> Result<serde_json::Value, Refused> {
    let name = params
        .get("name")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| {
            Refused::new(
                code::INVALID_PARAMS,
                "a `prompts/get` arrived with no `name`",
            )
        })?;

    let found = offered
        .iter()
        .find(|prompt| prompt.name == name)
        .ok_or_else(|| {
            Refused::new(
                code::INVALID_PARAMS,
                format!(
                    "bpd offers no prompt called `{name}`. it offers: {:?}",
                    offered.iter().map(|prompt| prompt.name).collect::<Vec<_>>()
                ),
            )
        })?;

    // an argument that is not a string is refused rather than rendered through
    // `Display`, which would put `true` or `1.0` into an investigation as though
    // someone had written it there
    let mut given = std::collections::BTreeMap::new();
    if let Some(arguments) = params.get("arguments")
        && !arguments.is_null()
    {
        let arguments = arguments.as_object().ok_or_else(|| {
            Refused::new(
                code::INVALID_PARAMS,
                "the `arguments` of a `prompts/get` are an object of strings",
            )
        })?;
        for (key, value) in arguments {
            let value = value.as_str().ok_or_else(|| {
                Refused::new(
                    code::INVALID_PARAMS,
                    format!("`{key}` is not a string, and a prompt argument is text"),
                )
            })?;
            given.insert(key.clone(), value.to_string());
        }
    }

    found
        .filled(&given)
        .map_err(|reason| Refused::new(code::INVALID_PARAMS, reason))
}

/// one tool result, as MCP carries it
fn content(text: &str, failed: bool) -> serde_json::Value {
    serde_json::json!({
        "content": [ { "type": "text", "text": text } ],
        "isError": failed,
    })
}

fn text_of(value: &serde_json::Value) -> String {
    serde_json::to_string_pretty(value).expect("a value built from json values serialises")
}

/// read a tool's arguments, refusing one it does not name
///
/// the tool is named in the refusal because an agent that made several calls in
/// one turn is otherwise told which *argument* was wrong without being told
/// which call it belonged to
fn parse<T: serde::de::DeserializeOwned>(
    tool: &str,
    arguments: &serde_json::Value,
) -> Result<T, String> {
    serde_json::from_value(arguments.clone()).map_err(|error| {
        format!(
            "`{tool}` was not called with the arguments it takes: {error}. its \
             schema is in `tools/list`, it requires everything that schema \
             lists under `required`, and it accepts nothing the schema does not \
             name — a misspelled argument that quietly took its default would be \
             a setting asked for and never applied"
        )
    })
}

/// what a program wrote and its debugger said that no answer has carried yet
///
/// MCP has no push, so everything that arrives while nothing is being answered
/// waits here for the next answer, bounded and counted. on stdio it is one
/// client's; joined to a DAP client's session it belongs to the **session**
/// rather than to a connection, because a client may open one connection per
/// call — what was said between two calls goes on the second, whichever
/// connection that is
#[derive(Debug, Default)]
pub struct Pending {
    program: Captured,
    said: Mutex<Said>,
}

/// why what the debuggee said is never left half written
const SAYING: &str =
    "nothing panics holding what the debuggee said: every path through it is a push or a take";

impl Pending {
    /// put everything held on `answer`, and hold none of it any more
    fn carry(&self, answer: &mut serde_json::Value) {
        if let Some(output) = self.program.take() {
            answer["output"] = output;
        }
        let mut said = self.said.lock().expect(SAYING);
        if let Some(said) = said.take() {
            answer["logged"] = said;
        }
        if let Some(children) = said.children() {
            answer["spawned"] = children;
        }
        if let Some(joined) = said.joined() {
            answer["attached"] = joined;
        }
        if let Some(missed) = said.missed() {
            answer["missed"] = missed;
        }
        if let Some(recomposed) = said.recompositions() {
            answer["recompositions"] = recomposed;
        }
        if let Some(unheld) = said.unheld_writes() {
            answer["unheld_writes"] = unheld;
        }
    }
}

impl ProgramOutput for Pending {
    fn wrote(&self, stream: Stream, text: &str) {
        self.program.wrote(stream, text);
    }
}

/// `&Pending`, because two threads tell it things: the one answering a call,
/// and on a joined session the one answering the DAP client
impl Reporting for &Pending {
    fn logged(&mut self, record: LogRecord) {
        self.said.lock().expect(SAYING).logged(record);
    }

    fn pausing(&mut self, running: Vec<u64>) {
        self.said.lock().expect(SAYING).pausing(running);
    }

    fn spawned(&mut self, child: bpd_core::Spawn) {
        self.said.lock().expect(SAYING).spawned(child);
    }

    fn blind_to(&mut self, blindspot: bpd_core::Blindspot) {
        self.said.lock().expect(SAYING).blind_to(blindspot);
    }

    fn attached(&mut self, session: SessionId) {
        self.said.lock().expect(SAYING).attached(session);
    }

    fn missed(&mut self, missed: bpd_core::Missed) {
        Reporting::missed(&mut *self.said.lock().expect(SAYING), missed);
    }

    fn recomposed(&mut self, recomposed: bpd_core::Recomposed) {
        self.said.lock().expect(SAYING).recomposed(recomposed);
    }

    fn unheld(&mut self, unheld: bpd_core::Unheld) {
        self.said.lock().expect(SAYING).unheld(unheld);
    }
}

/// the debuggee's own stdout and stderr, kept until a tool call carries them
///
/// the server's stdout is the protocol, so the program cannot share it. what it
/// wrote is held here and reported on the next answer — most recent first to
/// fall off, because what a program printed just before it stopped is what the
/// stop is about
#[derive(Debug, Default)]
struct Captured {
    held: Mutex<Buffer>,
}

#[derive(Debug, Default)]
struct Buffer {
    text: String,
    dropped: usize,
}

impl Captured {
    fn take(&self) -> Option<serde_json::Value> {
        let mut held = self.held.lock().expect(HOLDING);
        if held.text.is_empty() && held.dropped == 0 {
            return None;
        }
        let text = std::mem::take(&mut held.text);
        let dropped = std::mem::take(&mut held.dropped);
        let mut rendered = serde_json::json!({ "text": text });
        if dropped > 0 {
            rendered["dropped_bytes"] = dropped.into();
            rendered["says"] = format!(
                "the program produced more than the {OUTPUT_KEPT} bytes bpd \
                 keeps between calls, so {dropped} earlier bytes are gone. the \
                 text here is the most recent"
            )
            .into();
        }
        Some(rendered)
    }
}

const HOLDING: &str =
    "nothing panics holding the captured output: every path through it is a push or a take";

impl ProgramOutput for Captured {
    fn wrote(&self, stream: Stream, text: &str) {
        use std::fmt::Write as _;

        let mut held = self.held.lock().expect(HOLDING);
        // categorised inline rather than in two buffers: the order the program
        // wrote them in is information, and two lists lose it
        write!(held.text, "[{stream}] {text}").expect("writing to a string cannot fail");
        if held.text.len() > OUTPUT_KEPT {
            let mut cut = held.text.len() - OUTPUT_KEPT;
            while !held.text.is_char_boundary(cut) {
                cut += 1;
            }
            held.dropped += cut;
            held.text.drain(..cut);
        }
    }
}

/// what the debuggee said that answers nothing
#[derive(Debug, Default)]
struct Said {
    logs: Vec<LogRecord>,
    dropped: usize,
    pausing: Vec<Vec<u64>>,
    children: Vec<bpd_core::Spawn>,
    children_dropped: usize,
    blind: Vec<bpd_core::Blindspot>,
    /// every catch a catchpoint named and bpd did not stop for, since the last
    /// answer, up to [`MISSED_KEPT`]
    missed: Vec<bpd_core::Missed>,
    /// how many arrived after [`MISSED_KEPT`] were kept, since the last answer
    missed_dropped: usize,
    joined: Vec<SessionId>,
    recomposed: Vec<bpd_core::TraceRecord>,
    /// records that arrived after [`RECOMPOSITIONS_KEPT`] were held, since
    /// the last answer
    recomposed_capped: u64,
    /// records the agent's own queue dropped ahead of the ones that arrived,
    /// since the last answer — the sum of every `dropped_before`
    ///
    /// two counts rather than one because the sentence says which happened:
    /// one is cured by asking more often, and the other by a client that
    /// reads the stream while the program runs
    recomposed_unsent: u64,
    /// writes of a watched place that held no thread, since the last answer
    unheld: Vec<bpd_core::Unheld>,
    /// those that arrived after [`UNHELD_KEPT`] were held
    unheld_dropped: usize,
}

impl Said {
    /// the writes of a watched place that held no thread since the last answer
    ///
    /// its own key rather than part of the logs: an agent that found one under
    /// `logged` would read it as a logpoint firing, and it is the opposite — a
    /// data breakpoint that **could not** stop
    fn unheld_writes(&mut self) -> Option<serde_json::Value> {
        if self.unheld.is_empty() && self.unheld_dropped == 0 {
            return None;
        }
        let writes: Vec<serde_json::Value> = self.unheld.iter().map(render::unheld).collect();
        self.unheld.clear();
        let dropped = std::mem::take(&mut self.unheld_dropped);
        let mut rendered = serde_json::json!({ "writes": writes });
        if dropped > 0 {
            rendered["dropped"] = dropped.into();
            rendered["says"] = format!(
                "more than the {UNHELD_KEPT} writes bpd keeps between calls held no thread, so {dropped} later ones are gone. these are the first"
            )
            .into();
        }
        Some(rendered)
    }

    /// the trace records the ui runtime wrote since the last answer, if any
    ///
    /// its own key rather than part of the logs, for the reason a child has
    /// one: an agent that found a trace record under `logged` would read it as
    /// a logpoint firing. `dropped` and `says` are always there when the key
    /// is, because a stream with a bound is a stream whose reader has to be
    /// told where the bound is
    fn recompositions(&mut self) -> Option<serde_json::Value> {
        if self.recomposed.is_empty() && self.recomposed_capped == 0 && self.recomposed_unsent == 0
        {
            return None;
        }
        let records: Vec<serde_json::Value> =
            self.recomposed.iter().map(render::recomposed).collect();
        self.recomposed.clear();
        let capped = std::mem::take(&mut self.recomposed_capped);
        let unsent = std::mem::take(&mut self.recomposed_unsent);
        let says = match (capped, unsent) {
            (0, 0) => format!(
                "{} trace record(s) the ui runtime wrote while this call ran, \
                 every one of them",
                records.len()
            ),
            (capped, 0) => format!(
                "the ui runtime wrote more than the {RECOMPOSITIONS_KEPT} trace \
                 records bpd keeps between calls, so {capped} later ones are \
                 gone. these are the first — ask more often, or read the ring \
                 with `recompositions`"
            ),
            (0, unsent) => format!(
                "{unsent} trace record(s) the ui runtime wrote were dropped in \
                 the program before they could be sent, because nothing was \
                 reading the stream while it ran — the records here have gaps \
                 where those were. the ring `recompositions` reads may still \
                 hold them"
            ),
            (capped, unsent) => format!(
                "{} trace records are gone: {unsent} were dropped in the program \
                 before they could be sent, because nothing was reading the \
                 stream while it ran, and {capped} arrived after the \
                 {RECOMPOSITIONS_KEPT} bpd keeps between calls. ask more often, \
                 or read the ring with `recompositions`",
                capped + unsent
            ),
        };
        Some(serde_json::json!({
            "records": records,
            "dropped": capped + unsent,
            "says": says,
        }))
    }

    fn take(&mut self) -> Option<serde_json::Value> {
        if self.logs.is_empty() && self.dropped == 0 && self.pausing.is_empty() {
            return None;
        }
        let records: Vec<serde_json::Value> = self.logs.iter().map(render::logged).collect();
        let dropped = std::mem::take(&mut self.dropped);
        self.logs.clear();
        let pausing = std::mem::take(&mut self.pausing);

        let mut rendered = serde_json::json!({ "records": records });
        if dropped > 0 {
            rendered["dropped"] = dropped.into();
            rendered["says"] = format!(
                "a logpoint produced more than the {LOGS_KEPT} records bpd keeps \
                 between calls, so {dropped} later ones are gone. these are the \
                 first"
            )
            .into();
        }
        if !pausing.is_empty() {
            rendered["pause_armed_while_running"] = serde_json::json!(pausing);
        }
        Some(rendered)
    }

    /// the catches bpd did not stop for since the last answer, if any
    ///
    /// its own key rather than beside the logs: a log record says a catchpoint
    /// decided, and this says none could
    fn missed(&mut self) -> Option<serde_json::Value> {
        if self.missed.is_empty() {
            return None;
        }
        let missed: Vec<serde_json::Value> = std::mem::take(&mut self.missed)
            .iter()
            .map(render::missed)
            .collect();
        let dropped = std::mem::take(&mut self.missed_dropped);
        let mut rendered = serde_json::json!({
            "catches": missed,
            "silence_is_not_evidence": true,
        });
        if dropped > 0 {
            rendered["dropped"] = dropped.into();
            rendered["says"] = format!(
                "more than the {MISSED_KEPT} missed catches bpd keeps between \
                 calls arrived, so {dropped} later ones are gone. these are the \
                 first"
            )
            .into();
        }
        Some(rendered)
    }

    /// the sessions that joined since the last answer, if any
    ///
    /// its own key, and the one an agent must not miss: a debugged child arrives
    /// **held**, so a session listed here is a process waiting for this agent to
    /// do something about it
    fn joined(&mut self) -> Option<serde_json::Value> {
        if self.joined.is_empty() {
            return None;
        }
        let sessions: Vec<String> = std::mem::take(&mut self.joined)
            .iter()
            .map(|session| session.handle())
            .collect();
        Some(serde_json::json!({
            "sessions": sessions,
            "note": "the program made a child and the child opened a debug \
                     session of its own. it is **held** — a fork at the line \
                     that forked, and one that was `exec`'d at its own startup, \
                     where it has no line and no stack because nothing of its \
                     program has run — and it stays there until something \
                     resumes it. `sessions` lists them all; every tool takes the \
                     `session` of one",
        }))
    }

    /// the children the program started since the last answer, if any
    ///
    /// its own key rather than part of the logs, because it is not something
    /// the program was asked to say. an agent that found it under `logged`
    /// would reasonably read it as a logpoint firing
    fn children(&mut self) -> Option<serde_json::Value> {
        if self.children.is_empty() && self.blind.is_empty() {
            return None;
        }
        let started: Vec<serde_json::Value> = self.children.iter().map(render::spawned).collect();
        self.children.clear();
        let dropped = std::mem::take(&mut self.children_dropped);

        let mut rendered = serde_json::json!({ "started": started });
        if !self.blind.is_empty() {
            // beside the children rather than instead of them: an agent that
            // read `started: []` without this would conclude there were none
            rendered["cannot_see"] = serde_json::json!(
                std::mem::take(&mut self.blind)
                    .iter()
                    .map(render::blind_to)
                    .collect::<Vec<_>>()
            );
        }
        if dropped > 0 {
            rendered["dropped"] = dropped.into();
            rendered["says"] = format!(
                "the program started more than the {CHILDREN_KEPT} children bpd \
                 keeps between calls, so {dropped} later ones are gone. these \
                 are the first"
            )
            .into();
        }
        Some(rendered)
    }
}

impl Reporting for Said {
    fn logged(&mut self, record: LogRecord) {
        if self.logs.len() < LOGS_KEPT {
            self.logs.push(record);
        } else {
            self.dropped += 1;
        }
    }

    fn pausing(&mut self, running: Vec<u64>) {
        self.pausing.push(running);
    }

    fn spawned(&mut self, child: bpd_core::Spawn) {
        if self.children.len() < CHILDREN_KEPT {
            self.children.push(child);
        } else {
            self.children_dropped += 1;
        }
    }

    /// this interpreter hides a whole way of starting a child
    ///
    /// unbounded, unlike the children beside it, because there is a fixed and
    /// very small number of blind spots and each is announced once per program.
    /// dropping this one to save room would be dropping the message that keeps
    /// the rest honest
    fn blind_to(&mut self, blindspot: bpd_core::Blindspot) {
        self.blind.push(blindspot);
    }

    /// a debugged fork opened a session of its own
    ///
    /// unbounded, for the reason a blind spot is and more so: every one of these
    /// is a **held** process. one that was dropped to save room would be a
    /// stopped program nothing was ever told about, which is the hang this
    /// whole feature is arranged to avoid
    fn attached(&mut self, session: SessionId) {
        self.joined.push(session);
    }

    /// the ui runtime wrote a trace record
    ///
    /// bounded like the logs, because a busy ui has no bound of its own, and
    /// counted for the same reason. what the agent's own queue dropped ahead
    /// of it is counted too — into the same `dropped` an agent reads, because
    /// a gap is a gap wherever it was made
    /// a catchpoint named an event bpd did not stop for
    ///
    /// bounded, because a failure deciding is said once per event and an event
    /// can be in a loop. a subinterpreter's is said once per interpreter and
    /// event already
    fn missed(&mut self, missed: bpd_core::Missed) {
        if self.missed.len() < MISSED_KEPT {
            self.missed.push(missed);
        } else {
            self.missed_dropped += 1;
        }
    }

    fn recomposed(&mut self, recomposed: bpd_core::Recomposed) {
        self.recomposed_unsent += recomposed.dropped_before;
        if self.recomposed.len() < RECOMPOSITIONS_KEPT {
            self.recomposed.push(recomposed.record);
        } else {
            self.recomposed_capped += 1;
        }
    }

    /// a watched place was written and no thread was held for it
    ///
    /// bounded like the logs, for the reason they are, and counted
    fn unheld(&mut self, unheld: bpd_core::Unheld) {
        if self.unheld.len() < UNHELD_KEPT {
            self.unheld.push(unheld);
        } else {
            self.unheld_dropped += 1;
        }
    }
}

// ---- the arguments, one struct per tool ----------------------------------
//
// `deny_unknown_fields` on every one of them, matching the schemas'
// `additionalProperties: false`. a misspelled argument that took its default
// silently would be `deadline_ms` missed on a call that then never returns

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Empty {}

/// a tool that takes nothing but the session it is about
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SessionOnly {
    /// the handle of the session it is about
    session: String,
}

/// the process to attach to
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct AttachArgs {
    pid: u32,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct TerminateArgs {
    /// the handle of the session it is about
    session: String,
    #[serde(default)]
    graceful: bool,
}

/// what a forked child of the program should do
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct DebugChildrenArgs {
    /// the handle of the session it is about
    session: String,
    on: bool,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Launch {
    program: PathBuf,
    #[serde(default = "python")]
    python: String,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    launcher: bool,
    #[serde(default = "frames")]
    frames: u32,
}

fn python() -> String {
    "python3".to_string()
}

const fn frames() -> u32 {
    FRAMES_BY_DEFAULT
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SetBreakpoints {
    /// the handle of the session it is about
    session: String,
    breakpoints: Vec<Wanted>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct DataBreakpointInfoArgs {
    /// the handle of the session it is about
    session: String,
    #[serde(default)]
    stop: Option<u64>,
    #[serde(default)]
    frame: u32,
    #[serde(default)]
    expression: Option<String>,
    #[serde(default)]
    scope: Option<Scope>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    path: Option<Vec<Hop>>,
}

impl DataBreakpointInfoArgs {
    /// the one target the arguments name
    ///
    /// an expression, or a scope and a name with the steps beneath it — and
    /// never both, because the two could name different places and an answer
    /// about one would be read as an answer about the other
    fn target(&self) -> Result<Target, String> {
        match (&self.expression, &self.scope, &self.name) {
            (Some(expression), None, None) if self.path.is_none() => Ok(Target::Expression {
                expression: expression.clone(),
            }),
            (None, Some(scope), Some(name)) => Ok(Target::Variable {
                scope: *scope,
                name: name.clone(),
                path: self.path.clone().unwrap_or_default(),
            }),
            _ => Err("`data_breakpoint_info` names what to watch either by \
                      `expression`, or by `scope` and `name` with an optional \
                      `path` — exactly one of the two"
                .to_string()),
        }
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SetDataBreakpoints {
    /// the handle of the session it is about
    session: String,
    breakpoints: Vec<WantedWatch>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct WantedWatch {
    place: String,
    #[serde(default)]
    access: WatchAccess,
    #[serde(default)]
    condition: Option<String>,
    #[serde(default)]
    hits: Option<HitCondition>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Wanted {
    file: PathBuf,
    line: u32,
    #[serde(default)]
    condition: Option<String>,
    #[serde(default)]
    hits: Option<HitCondition>,
    #[serde(default)]
    log: Option<String>,
    /// the breakpoint that has to be hit before this one is armed
    ///
    /// **the position of one in this same list, counting from 1.** an agent
    /// does not choose breakpoint ids here — the server numbers them by where
    /// they appear — so the thing to name is where the earlier one is
    #[serde(default)]
    after: Option<u32>,
    /// what a hit holds — see [`bpd_core::Suspend`]
    #[serde(default)]
    suspend: bpd_core::Suspend,
    /// stop where the attribute the line declares is used — see
    /// [`SourceBreakpoint::access`]
    #[serde(default)]
    access: Option<WatchAccess>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ExceptionArgs {
    /// the handle of the session it is about
    session: String,
    #[serde(default)]
    raised: bool,
    #[serde(default)]
    uncaught: bool,
    #[serde(default)]
    classes: Vec<bpd_core::ExceptionClass>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct CatchpointArgs {
    /// the handle of the session it is about
    session: String,
    catchpoints: Vec<bpd_core::Catchpoint>,
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Waiting {
    /// the handle of the session it is about
    session: String,
    deadline_ms: u64,
    #[serde(default = "frames")]
    frames: u32,
}

impl Waiting {
    const fn deadline(&self) -> Duration {
        Duration::from_millis(self.deadline_ms)
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Stepping {
    /// the handle of the session it is about
    session: String,
    deadline_ms: u64,
    #[serde(default = "frames")]
    frames: u32,
    #[serde(default)]
    stop: Option<u64>,
    /// filled from [`SteppingIn`] alone
    #[serde(skip)]
    target: Option<u32>,
}

/// what `step_in` takes: a step, and the call to step into
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SteppingIn {
    /// the handle of the session it is about
    session: String,
    deadline_ms: u64,
    #[serde(default = "frames")]
    frames: u32,
    #[serde(default)]
    stop: Option<u64>,
    #[serde(default)]
    target: Option<u32>,
}

impl From<SteppingIn> for Stepping {
    fn from(asked: SteppingIn) -> Self {
        Self {
            session: asked.session,
            deadline_ms: asked.deadline_ms,
            frames: asked.frames,
            stop: asked.stop,
            target: asked.target,
        }
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct FrameOnly {
    /// the handle of the session it is about
    session: String,
    #[serde(default)]
    stop: Option<u64>,
    #[serde(default)]
    frame: u32,
}

impl Stepping {
    const fn deadline(&self) -> Duration {
        Duration::from_millis(self.deadline_ms)
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Resume {
    /// the handle of the session it is about
    session: String,
    #[serde(default)]
    threads: Option<Vec<u64>>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct StackArgs {
    /// the handle of the session it is about
    session: String,
    #[serde(default)]
    stop: Option<u64>,
    #[serde(default)]
    top: Option<u32>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct VariablesArgs {
    /// the handle of the session it is about
    session: String,
    #[serde(default)]
    stop: Option<u64>,
    #[serde(default)]
    frame: u32,
    scope: Scope,
    #[serde(default)]
    detail: Detail,
    #[serde(default)]
    names: Option<Vec<String>>,
    #[serde(default)]
    objects: Option<u32>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct FactsArgs {
    /// the handle of the session it is about
    session: String,
    #[serde(default)]
    stop: Option<u64>,
    #[serde(default)]
    frame: u32,
    names: Vec<String>,
    #[serde(default)]
    limit: bpd_core::Limit,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct TemplateContextArgs {
    /// the handle of the session it is about
    session: String,
    #[serde(default)]
    stop: Option<u64>,
    #[serde(default)]
    frame: u32,
    #[serde(default)]
    detail: Detail,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct EvaluateArgs {
    /// the handle of the session it is about
    session: String,
    #[serde(default)]
    stop: Option<u64>,
    #[serde(default)]
    frame: u32,
    expression: String,
    #[serde(default)]
    detail: Detail,
    #[serde(default)]
    statements: bool,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SetVariableArgs {
    /// the handle of the session it is about
    session: String,
    #[serde(default)]
    stop: Option<u64>,
    #[serde(default)]
    frame: u32,
    scope: Scope,
    name: String,
    value: String,
    #[serde(default)]
    detail: Detail,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SetNextStatementArgs {
    /// the handle of the session it is about
    session: String,
    #[serde(default)]
    stop: Option<u64>,
    #[serde(default)]
    frame: u32,
    line: u32,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RestartFrameArgs {
    /// the handle of the session it is about
    session: String,
    #[serde(default)]
    stop: Option<u64>,
    #[serde(default)]
    frame: u32,
    /// which of the two ways to run the frame again, defaulting to either
    #[serde(default)]
    again: bpd_core::Again,
}

/// which file's code to replace
///
/// no stop and no frame: a replacement is about the process rather than about
/// one held thread, and it names the file the same way a breakpoint does
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct WatchRecompositionsArgs {
    /// the handle of the session it is about
    session: String,
    /// whether to forward the ui runtime's records
    on: bool,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct JustMyCodeArgs {
    /// the handle of the session it is about
    session: String,
    /// whether to stop and step only in the program's own code
    on: bool,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RecordArgs {
    /// the handle of the session it is about
    session: String,
    /// whether to record
    on: bool,
    /// how much of each step to keep
    ///
    /// absent is the cheap one. the depths differ by hundreds of times a bare
    /// run, and an agent that said nothing has not asked to pay for the
    /// expensive one
    #[serde(default)]
    depth: bpd_core::Depth,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RetainersArgs {
    /// the handle of the session it is about
    session: String,
    #[serde(default)]
    stop: Option<u64>,
    #[serde(default)]
    frame: u32,
    expression: String,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ReplaceCodeArgs {
    /// the handle of the session it is about
    session: String,
    /// the one file whose code to replace
    ///
    /// kept beside `files` because one file is what this is nearly always about,
    /// and an agent naming a single path should not have to wrap it in a list
    #[serde(default)]
    file: Option<PathBuf>,
    /// several files, replaced together or not at all
    ///
    /// what staging a basedpython build again produces: one edit can change the
    /// python emitted for more than one module, and applying some of them would
    /// leave the process half way between two versions of the build
    #[serde(default)]
    files: Vec<PathBuf>,
    /// read `_by_sourcemap.py` again before replacing anything
    ///
    /// for a basedpython build whose tree was just staged again: the map beside
    /// the generated python was rewritten too, and the new code is compiled as
    /// its `.by` through the new table — the old one no longer describes the
    /// tree. off for a program that is not one, which has no map to read
    #[serde(default)]
    remap: bool,
    /// what `by retranspile` printed for each edited `.by` of a program run in
    /// place, as it printed it
    ///
    /// in place there is no tree to stage an edit into and the run's map is
    /// never rewritten, so the transpile a `.by` is replaced from comes with
    /// the request, and is checked against disk as the map is
    #[serde(default)]
    retranspiled: Vec<bpd_core::source_map::Retranspiled>,
    /// apply it even where a frame is running the code being replaced
    ///
    /// defaults to off, and that default is the guarantee rather than a
    /// convenience: with it on the process runs two versions of one function
    /// until those frames return, and an agent that had not asked for that must
    /// not be handed it
    #[serde(default)]
    even_under_a_live_frame: bool,
}

impl ReplaceCodeArgs {
    /// the files to replace, however they were named
    ///
    /// both spellings at once is not refused: they are one set, and an agent that
    /// sent a file twice meant it once.
    fn files(&self) -> Vec<PathBuf> {
        let mut files = self.files.clone();
        if let Some(file) = &self.file
            && !files.contains(file)
        {
            files.insert(0, file.clone());
        }
        files
    }
}

/// a whole investigation, submitted as data
///
/// the steps and the budget are `bpd_core`'s own types, so what the schema
/// documents and what the engine walks are one definition. a misspelled field
/// inside a step is refused by name for the reason every other argument is
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RunScript {
    /// the handle of the session it is about
    session: String,
    #[serde(default)]
    stop: Option<u64>,
    steps: Vec<bpd_core::Step>,
    budget: bpd_core::Budget,
}

/// a whole state query, as its own arguments
///
/// flat rather than a nested `query` object, because every field of it is a
/// thing the agent is choosing and a level of nesting is a level of schema an
/// agent has to hold in its head. what it builds is `bpd_core::StateQuery`, so
/// there is one definition of what a query is
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct StateArgs {
    /// the handle of the session it is about
    session: String,
    #[serde(default)]
    stop: Option<u64>,
    #[serde(default = "one_frame")]
    frames: u32,
    #[serde(default)]
    scopes: Vec<Scope>,
    #[serde(default)]
    expressions: Vec<bpd_core::Wanted>,
    #[serde(default)]
    source: Option<u32>,
    #[serde(default)]
    detail: Detail,
}

/// how many frames a state query describes when the client does not say
fn one_frame() -> u32 {
    bpd_core::StateQuery::default().frames
}

impl StateArgs {
    fn query(self) -> bpd_core::StateQuery {
        bpd_core::StateQuery {
            frames: self.frames,
            scopes: self.scopes,
            expressions: self.expressions,
            source: self.source,
            detail: self.detail,
        }
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct DiffArgs {
    /// the handle of the session it is about
    session: String,
    before: bpd_core::SnapshotId,
    after: bpd_core::SnapshotId,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ThreadsArgs {
    /// the handle of the session it is about
    session: String,
    #[serde(default)]
    settle_ms: Option<u64>,
}

impl ThreadsArgs {
    fn settle(&self) -> Duration {
        self.settle_ms
            .map_or(Threads::SETTLE, Duration::from_millis)
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct WorldArgs {
    /// the handle of the session it is about
    session: String,
    #[serde(default)]
    stop: Option<u64>,
    #[serde(default)]
    settle_ms: Option<u64>,
}

impl WorldArgs {
    fn settle(&self) -> Duration {
        self.settle_ms
            .map_or(Threads::SETTLE, Duration::from_millis)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    #[test]
    fn a_client_asking_for_a_version_this_server_knows_is_answered_in_it() {
        let known = initialize(
            &serde_json::json!({ "protocolVersion": "2024-11-05" }),
            INSTRUCTIONS,
        );
        assert_eq!(known["protocolVersion"], "2024-11-05");

        // and one it has never heard of is answered with what this server
        // speaks, rather than agreed to
        let unknown = initialize(
            &serde_json::json!({ "protocolVersion": "1999-01-01" }),
            INSTRUCTIONS,
        );
        assert_eq!(unknown["protocolVersion"], LEGACY_VERSION);
        // and 2026-07-28, which has no handshake, is not agreed to by one
        let stateless = initialize(
            &serde_json::json!({ "protocolVersion": "2026-07-28" }),
            INSTRUCTIONS,
        );
        assert_eq!(stateless["protocolVersion"], LEGACY_VERSION);
        // a capability is declared because it is implemented, and for no other
        // reason. an agent that asked for something advertised and got a
        // "method not found" would be reading a manifest that is a lie
        let mut nothing = Nothing;
        let mut server = Server::new(Form::Launching(&mut nothing), None, Arc::default());
        server
            .answer(
                "initialize",
                &serde_json::json!({ "protocolVersion": LEGACY_VERSION }),
            )
            .expect("a handshake revision is answered");
        for (capability, method) in [
            ("tools", "tools/list"),
            ("resources", "resources/list"),
            ("prompts", "prompts/list"),
        ] {
            assert!(
                unknown["capabilities"][capability].is_object(),
                "`{capability}` is implemented and not declared"
            );
            assert!(
                server.answer(method, &serde_json::json!({})).is_ok(),
                "`{capability}` is declared and `{method}` is not answered"
            );
        }
    }

    #[test]
    fn every_capability_discover_declares_is_answered_in_2026_07_28() {
        let mut nothing = Nothing;
        let mut server = Server::new(Form::Launching(&mut nothing), None, Arc::default());
        let stateless = serde_json::json!({ "_meta": {
            (crate::revision::VERSION_KEY): crate::PROTOCOL_VERSION,
            (crate::revision::CAPABILITIES_KEY): {},
        }});
        let discovered = server
            .answer("server/discover", &stateless)
            .expect("discover is the one method every 2026-07-28 server answers");
        assert_eq!(
            discovered["supportedVersions"],
            serde_json::json!([crate::PROTOCOL_VERSION])
        );
        let declared = &discovered["capabilities"];
        for (declared, method) in [
            (&declared["tools"], "tools/list"),
            (&declared["resources"], "resources/list"),
            (&declared["prompts"], "prompts/list"),
            (
                &declared["extensions"][crate::skills::EXTENSION],
                "skills/list",
            ),
        ] {
            assert!(
                declared.is_object(),
                "`{method}` is answered and its capability is not declared: {discovered}"
            );
            let answered = server.answer(method, &stateless).unwrap_or_else(|refused| {
                panic!("`{method}` is declared and refused: {refused:?}")
            });
            assert_eq!(answered["resultType"], "complete", "{answered}");
            assert!(
                answered["ttlMs"].is_u64(),
                "a list carries how long it is fresh: {answered}"
            );
        }

        // and none of it is a method of a revision that opened with a handshake
        let refused = server
            .answer("skills/list", &serde_json::json!({}))
            .expect_err("the extension needs 2026-07-28");
        assert_eq!(refused.code, code::INVALID_PARAMS);
        let ping = server
            .answer("ping", &stateless)
            .expect_err("2026-07-28 removed ping");
        assert_eq!(ping.code, code::METHOD_NOT_FOUND);
    }

    /// a launcher that is never asked to launch anything
    struct Nothing;

    impl Launcher for Nothing {
        fn launch(
            &mut self,
            configuration: &Configuration,
            _output: Arc<dyn ProgramOutput>,
        ) -> Result<Started, crate::session::Failed> {
            panic!("nothing here launches a program, and one asked for {configuration:?}")
        }

        fn attach(&mut self, pid: u32) -> Result<Box<dyn Session>, crate::session::Failed> {
            panic!("nothing here attaches to a program, and one asked for pid {pid}")
        }
    }

    /// two sessions of one debuggee, each holding the stops it is given
    ///
    /// it answers a stack with no frames and records which session each
    /// request was addressed to, which is the thing under test
    struct Two {
        held: Vec<Stop>,
        asked: Arc<Mutex<Vec<Addressed>>>,
    }

    impl Session for Two {
        fn dispatch(
            &mut self,
            asked: Addressed,
            _reporting: &mut dyn Reporting,
        ) -> Result<Response, crate::session::Failed> {
            self.asked
                .lock()
                .expect("nothing panics while holding it")
                .push(asked);
            Ok(Response::Stack(bpd_core::Stack {
                in_a_task: false,
                scheduling_cut: false,
                scheduled_by: Vec::new(),
                frames: Vec::new(),
                depth: 0,
                mode: bpd_core::Mode::NonStop,
            }))
        }

        fn held(&self) -> Vec<Stop> {
            self.held.clone()
        }

        fn sessions(&self) -> Vec<bpd_core::Joined> {
            [session(1), session(2)]
                .into_iter()
                .map(|session| bpd_core::Joined {
                    session,
                    ours: true,
                    held: self
                        .held
                        .iter()
                        .filter(|held| held.session == session)
                        .cloned()
                        .collect(),
                    exit: None,
                })
                .collect()
        }

        fn reachable(&self, _: SessionId) -> Result<(), crate::Failed> {
            // it has one front end, so nobody else is setting a session up
            Ok(())
        }

        fn ended(&self, _session: Option<SessionId>) -> Option<Exit> {
            None
        }

        fn terminate(&mut self, session: Option<SessionId>) -> Result<(), crate::session::Failed> {
            Err(format!("this fake ends nothing, and was asked to end {session:?}").into())
        }

        fn ask_to_end(&mut self, session: Option<SessionId>) -> Result<(), crate::session::Failed> {
            Err(format!("this fake ends nothing, and was asked to end {session:?}").into())
        }
    }

    fn session(number: u64) -> SessionId {
        SessionId::new(
            std::num::NonZeroU64::new(number).expect("the fake's sessions count from one"),
        )
    }

    fn stop(session: SessionId, stop: u64) -> Stop {
        bpd_core::Reported {
            stop,
            thread: stop,
            reason: bpd_core::StopReason::Entry,
            holding: Vec::new(),
            taken_off: None,
        }
        .in_session(session)
    }

    #[test]
    fn a_stop_let_go_before_its_stack_was_read_is_still_said_with_why_there_is_none() {
        let first = session(1);
        let mut nothing = Nothing;
        let mut server = Server::new(Form::Launching(&mut nothing), None, Arc::default());
        // the wait found stop 1, and by the time its stack is asked for the
        // person at the same session has resumed it
        server.session = Some(Box::new(Two {
            held: Vec::new(),
            asked: Arc::default(),
        }));
        let found = server.outcome(
            Running::Stopped {
                stop: stop(first, 1),
                rebound: Vec::new(),
            },
            &first.handle(),
            5,
        );
        assert_eq!(found["outcome"], "stopped", "{found}");
        assert_eq!(found["stop"], 1, "{found}");
        assert!(found["frames"].is_null(), "{found}");
        assert!(
            found["frames_unread"]
                .as_str()
                .is_some_and(|why| why.contains("holds no stop 1")),
            "{found}"
        );
    }

    #[test]
    fn a_stop_number_is_looked_for_among_the_named_sessions_own_stops() {
        let (first, second) = (session(1), session(2));
        let stack = |stop| Request::Stack { stop, top: None };
        let mut nothing = Nothing;
        let mut server = Server::new(Form::Launching(&mut nothing), None, Arc::default());
        let asked = Arc::new(Mutex::new(Vec::new()));
        server.session = Some(Box::new(Two {
            held: vec![stop(first, 1), stop(second, 2)],
            asked: Arc::clone(&asked),
        }));

        // the second session holds no stop 1, and the stop 1 that is held is
        // the first's, which is another program's rather than what was asked
        let refused = server
            .ask_in(&second.handle(), stack(1))
            .expect_err("the second session holds no stop 1");
        assert!(
            refused.starts_with(&format!(
                "{second} holds no stop 1: the stops it holds now are [2]"
            )) && refused.contains(&format!("the stop 1 that is held is {first}'s")),
            "{refused}"
        );
        assert!(
            asked
                .lock()
                .expect("nothing panics while holding it")
                .is_empty(),
            "a refused request reached the engine"
        );

        // each session's own stop is answered, addressed to that session
        server
            .ask_in(&second.handle(), stack(2))
            .expect("the second session holds stop 2");
        server
            .ask_in(&first.handle(), stack(1))
            .expect("the first session holds stop 1");

        // and when both hold a stop 1, the number names the named session's
        server.session = Some(Box::new(Two {
            held: vec![stop(first, 1), stop(second, 1)],
            asked: Arc::clone(&asked),
        }));
        server
            .ask_in(&second.handle(), stack(1))
            .expect("the second session holds a stop 1 of its own");

        let addressed: Vec<(Option<SessionId>, Option<u64>)> = asked
            .lock()
            .expect("nothing panics while holding it")
            .iter()
            .map(|asked| (asked.session, asked.request.stop()))
            .collect();
        assert_eq!(
            addressed,
            [
                (Some(second), Some(2)),
                (Some(first), Some(1)),
                (Some(second), Some(1))
            ]
        );

        // and a number neither holds is refused naming only the session asked
        let neither = server
            .ask_in(&first.handle(), stack(9))
            .expect_err("no session holds stop 9");
        assert!(
            neither.starts_with(&format!(
                "{first} holds no stop 9: the stops it holds now are [1]"
            )) && !neither.contains("another program"),
            "{neither}"
        );
    }

    #[test]
    fn the_programs_output_is_cut_from_the_front_and_says_how_much_went() {
        let captured = Captured::default();
        for _ in 0..1000 {
            captured.wrote(Stream::Stdout, &"x".repeat(100));
        }
        captured.wrote(Stream::Stdout, "the last thing it said\n");

        let taken = captured.take().expect("it wrote something");
        let text = taken["text"].as_str().expect("output is text");
        assert!(
            text.ends_with("the last thing it said\n"),
            "what a program printed just before it stopped is what is kept"
        );
        assert!(
            taken["dropped_bytes"].as_u64().expect("some was dropped") > 0,
            "an elision has to say it happened: {taken}"
        );

        assert!(
            captured.take().is_none(),
            "taking it twice would report the same output on two answers"
        );
    }

    #[test]
    fn a_logpoint_that_produced_more_than_is_kept_says_how_many_are_missing() {
        let mut said = Said::default();
        for hit in 0..(LOGS_KEPT as u64 + 7) {
            said.logged(LogRecord {
                breakpoint: 1,
                file: Some("/tmp/a.py".to_string()),
                line: Some(2),
                thread: 3,
                hit,
                message: "x".to_string(),
                caught: None,
            });
        }

        let taken = said.take().expect("it logged something");
        assert_eq!(
            taken["records"]
                .as_array()
                .expect("records are an array")
                .len(),
            LOGS_KEPT
        );
        assert_eq!(taken["dropped"], 7);
    }

    #[test]
    fn a_ui_that_wrote_more_records_than_are_kept_says_how_many_are_missing() {
        // the same bound the logs have, for the same reason: a busy ui writes
        // a record per scope run, and an agent handed the first two hundred
        // without the count would read them as everything the ui did
        let mut said = Said::default();
        for frame in 0..(RECOMPOSITIONS_KEPT as u64 + 7) {
            said.recomposed(bpd_core::Recomposed {
                record: bpd_core::TraceRecord::Frame {
                    runtime: 0,
                    frame,
                    runs: 1,
                    skips: 0,
                    compose_ns: 1,
                    commit_ns: 2,
                },
                dropped_before: 0,
            });
        }

        let taken = said.recompositions().expect("it kept records");
        assert_eq!(
            taken["records"]
                .as_array()
                .expect("records are an array")
                .len(),
            RECOMPOSITIONS_KEPT
        );
        assert_eq!(taken["dropped"], 7);
        assert!(
            taken["says"]
                .as_str()
                .is_some_and(|said| said.contains("7 later ones are gone")),
            "{taken}"
        );

        // and nothing left over: the next answer carries no key at all rather
        // than an empty one
        assert!(said.recompositions().is_none());
    }

    #[test]
    fn records_the_agent_dropped_unsent_are_counted_into_the_same_number_and_said_apart() {
        // the agent drops a record its queue cannot hold and counts it onto
        // the next that gets through. an agent reading `dropped` gets one
        // number, because a gap is a gap wherever it was made — and the
        // sentence says which, because the two are cured differently
        let mut said = Said::default();
        let frame = |number: u64| bpd_core::TraceRecord::Frame {
            runtime: 0,
            frame: number,
            runs: 1,
            skips: 0,
            compose_ns: 1,
            commit_ns: 2,
        };
        said.recomposed(bpd_core::Recomposed {
            record: frame(1),
            dropped_before: 0,
        });
        said.recomposed(bpd_core::Recomposed {
            record: frame(5),
            dropped_before: 3,
        });

        let taken = said.recompositions().expect("it kept records");
        assert_eq!(
            taken["records"]
                .as_array()
                .expect("records are an array")
                .len(),
            2
        );
        assert_eq!(taken["dropped"], 3);
        assert!(
            taken["says"]
                .as_str()
                .is_some_and(|said| said.contains("3 trace record(s)")
                    && said.contains("dropped in the program")),
            "{taken}"
        );
        assert!(said.recompositions().is_none());

        // and both at once: the cap's count and the agent's, one number, each
        // named
        for number in 0..(RECOMPOSITIONS_KEPT as u64 + 2) {
            said.recomposed(bpd_core::Recomposed {
                record: frame(number),
                dropped_before: u64::from(number == 0),
            });
        }
        let taken = said.recompositions().expect("it kept records");
        assert_eq!(taken["dropped"], 3);
        assert!(
            taken["says"]
                .as_str()
                .is_some_and(|said| said.contains("3 trace records are gone")
                    && said.contains("1 were dropped in the program")
                    && said.contains("2 arrived after")),
            "{taken}"
        );
    }

    #[test]
    fn an_argument_a_tool_does_not_name_is_refused_rather_than_defaulted() {
        // `deadlineMs` instead of `deadline_ms` would otherwise be a call with
        // no deadline at all, which is the one thing this interface promises
        // cannot happen
        let refused = parse::<Waiting>(
            "continue_",
            &serde_json::json!({ "session": "00000000-1", "deadlineMs": 100 }),
        )
        .expect_err("`deadlineMs` is not an argument of this tool");
        assert!(refused.contains("deadlineMs"), "said {refused}");
        assert!(
            refused.contains("`continue_`"),
            "an agent that called several tools has to be told which one this \
             was about, and it said {refused}"
        );

        let taken: Waiting = parse(
            "continue_",
            &serde_json::json!({ "session": "00000000-1", "deadline_ms": 100 }),
        )
        .expect("that is what it is called");
        assert_eq!(taken.deadline(), Duration::from_millis(100));
        assert_eq!(taken.frames, FRAMES_BY_DEFAULT);
    }

    /// the arguments one tool really parses, asked of serde rather than listed
    ///
    /// the same trick `crates/bpd_dap/tests/intellij.rs` uses on the intellij
    /// plugin, for the same seam: a schema and a struct are two descriptions
    /// of one thing, and nothing makes them agree
    macro_rules! parsed_by {
        ($($tool:literal => $args:ty),* $(,)?) => {
            fn arguments_of(tool: &str) -> BTreeSet<String> {
                match tool {
                    $($tool => fields_of::<$args>(),)*
                    other => panic!(
                        "`{other}` is a tool this server offers and nothing here \
                         says what it parses, so nothing checks that its schema \
                         and its arguments agree"
                    ),
                }
            }
        };
    }

    parsed_by! {
        "launch" => Launch,
        "attach" => AttachArgs,
        "detach" => SessionOnly,
        "set_breakpoints" => SetBreakpoints,
        "data_breakpoint_info" => DataBreakpointInfoArgs,
        "set_data_breakpoints" => SetDataBreakpoints,
        "set_exception_breakpoints" => ExceptionArgs,
        "set_catchpoints" => CatchpointArgs,
        "debug_children" => DebugChildrenArgs,
        "sessions" => Empty,
        "continue_" => Waiting,
        "step_over" => Stepping,
        "step_in" => SteppingIn,
        "step_in_targets" => FrameOnly,
        "step_out" => Stepping,
        "wait" => Waiting,
        "pause" => Waiting,
        "resume" => Resume,
        "stack" => StackArgs,
        "variables" => VariablesArgs,
        "facts" => FactsArgs,
        "template_context" => TemplateContextArgs,
        "evaluate" => EvaluateArgs,
        "set_variable" => SetVariableArgs,
        "set_next_statement" => SetNextStatementArgs,
        "restart_frame" => RestartFrameArgs,
        "record" => RecordArgs,
        "trail" => SessionOnly,
        "recompositions" => SessionOnly,
        "watch_recompositions" => WatchRecompositionsArgs,
        "just_my_code" => JustMyCodeArgs,
        "retainers" => RetainersArgs,
        "replace_code" => ReplaceCodeArgs,
        "threads" => ThreadsArgs,
        "stop_the_world" => WorldArgs,
        "run_script" => RunScript,
        "state" => StateArgs,
        "diff" => DiffArgs,
        "terminate" => TerminateArgs,
    }

    #[test]
    fn every_tools_schema_names_exactly_the_arguments_it_parses() {
        // this is the seam the whole "tool schemas are the teaching surface"
        // design rests on. an argument the struct reads and the schema omits is
        // a capability no agent can find — `launch`'s `frames` was exactly that
        // — and one the schema names and the struct does not read is a setting
        // asked for and never applied
        for tool in tools() {
            let declared: BTreeSet<String> = tool.schema["properties"]
                .as_object()
                .expect("a tool schema declares its properties")
                .keys()
                .cloned()
                .collect();
            assert_eq!(
                declared,
                arguments_of(tool.name),
                "`{}`'s schema and its arguments disagree",
                tool.name
            );
        }
    }

    #[test]
    fn the_bounds_on_a_value_are_offered_exactly_as_the_core_reads_them() {
        // `detail` is nested inside four schemas rather than being one of them,
        // so the check above never reaches it
        let detail = crate::tools::detail();
        let declared: BTreeSet<String> = detail["properties"]
            .as_object()
            .expect("the detail schema declares its properties")
            .keys()
            .cloned()
            .collect();
        assert_eq!(declared, fields_of::<Detail>());
    }

    #[test]
    fn a_breakpoint_is_offered_exactly_as_the_server_reads_one() {
        // the breakpoint object is nested inside `set_breakpoints` rather than
        // being a tool's own arguments, so the check above never reaches it —
        // the same hole `detail` has its own test for. measured: with `after`
        // taken out of the schema and left in the struct, every other test in
        // this file still passed
        let breakpoints = tools()
            .into_iter()
            .find(|tool| tool.name == "set_breakpoints")
            .expect("`set_breakpoints` is a tool");
        let declared: BTreeSet<String> =
            breakpoints.schema["properties"]["breakpoints"]["items"]["properties"]
                .as_object()
                .expect("the breakpoint schema declares its properties")
                .keys()
                .cloned()
                .collect();
        assert_eq!(
            declared,
            fields_of::<Wanted>(),
            "a breakpoint field the server reads and the schema omits is one no \
             agent can find, and one the schema names and the server does not \
             read is a setting asked for and never applied"
        );
    }

    /// the field names a `Deserialize` implementation reads
    ///
    /// asked of serde rather than written down, so a struct that gains a field
    /// gains an entry here without anyone remembering to add one
    fn fields_of<'de, T: serde::Deserialize<'de>>() -> BTreeSet<String> {
        let mut found = Vec::new();
        let Err(error) = T::deserialize(Fields { found: &mut found }) else {
            panic!("this deserializer answers a struct with an error, always")
        };
        assert_eq!(
            error.to_string(),
            CAPTURED,
            "the field list was never asked for, so `{}` is not a struct serde reads by name",
            std::any::type_name::<T>()
        );
        found.into_iter().collect()
    }

    /// what the capturing deserializer says once it has the field list
    const CAPTURED: &str = "the field list is the whole of what this wanted";

    /// a deserializer that answers nothing and records the field list it is
    /// offered
    struct Fields<'a> {
        found: &'a mut Vec<String>,
    }

    impl<'de> serde::Deserializer<'de> for Fields<'_> {
        type Error = serde::de::value::Error;

        fn deserialize_struct<V: serde::de::Visitor<'de>>(
            self,
            _name: &'static str,
            fields: &'static [&'static str],
            _visitor: V,
        ) -> Result<V::Value, Self::Error> {
            self.found
                .extend(fields.iter().map(|field| (*field).to_owned()));
            Err(serde::de::Error::custom(CAPTURED))
        }

        fn deserialize_any<V: serde::de::Visitor<'de>>(
            self,
            _visitor: V,
        ) -> Result<V::Value, Self::Error> {
            Err(serde::de::Error::custom(
                "this deserializer only answers structs, and was asked for something else",
            ))
        }

        serde::forward_to_deserialize_any! {
            bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
            bytes byte_buf option unit unit_struct newtype_struct seq tuple
            tuple_struct map enum identifier ignored_any
        }
    }
}
