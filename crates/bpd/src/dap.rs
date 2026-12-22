//! `bpd dap` — speak the debug adapter protocol, on stdio or on a socket
//!
//! this is the composition root, and it is the whole reason `bpd_dap` depends
//! on `bpd_core` alone: the adapter says what it needs of a session, and this
//! is where `bpd_engine` is put behind it. an adapter that could reach the
//! engine would be an adapter shaped by how the agent happens to report
//! something
//!
//! the program's own stdout and stderr are **pipes**, not this process's. an
//! adapter's stdout is the protocol, and one `print` from the debuggee in the
//! middle of a message would make every message after it unreadable
//!
//! its stdin is **`/dev/null`**, for the mirror image of that reason: over
//! stdio this process's stdin is the protocol, and a debuggee reading it took
//! the client's next request out of the stream. under `--listen` it belongs to
//! whatever spawned this. neither is the debuggee's
//!
//! the one launch that is none of the above is `runInTerminal`, where the
//! client starts the program in a terminal it owns: there are no pipes then and
//! no `/dev/null` either, because the program's three streams are that terminal
//! and bpd is not even its parent
//!
//! under `--listen` the protocol is on the socket instead, and this process's
//! stdout carries exactly one line: where the adapter bound and what a client
//! has to present. that is why the port can be reported at all — it is the one
//! transport where stdout is not the protocol

use std::ffi::OsString;
use std::io::{BufRead as _, BufReader, Read, Write as _};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use bpd_core::python::Capabilities;
use bpd_core::{Addressed, Reporting, Request, Response, SessionId, Stop};
use bpd_dap::{
    Configuration, Elsewhere, Failed, Launcher, Listening, ProgramOutput, Session, Started, Stream,
    Transport,
};
use bpd_engine::{Debuggee, Forwarders, Launched, Program};

use crate::joined::{Mcp, Shared};
use crate::report_error;
use crate::turns::{Turn, Turns};

/// `bpd dap` arguments
///
/// there is one, and it chooses a transport rather than configuring a session.
/// everything a session needs is in the `launch` request the client sends,
/// which is where an editor's `launch.json` ends up — a flag for one of those
/// would be a second place to configure the same thing, and the two would
/// disagree
#[derive(Debug, clap::Args)]
pub(crate) struct Args {
    /// listen on this loopback TCP port for one client, instead of speaking on
    /// stdin and stdout
    ///
    /// `0` binds a port the operating system chooses. either way the port that
    /// was really bound, and the token a client must present, are printed on
    /// stdout as one line of json before the first connection is accepted
    ///
    /// the address is not configurable and the port is all this takes: a DAP
    /// message runs the debuggee's own code, so this listens on 127.0.0.1 and
    /// there is nothing to widen it to
    #[arg(long, value_name = "PORT", conflicts_with = "connect")]
    listen: Option<u16>,

    /// connect to a client listening at this address, instead of speaking on
    /// stdin and stdout
    ///
    /// the other way round from `--listen`, for a client that cannot reach a
    /// port bpd binds — a container's loopback is not reachable through a
    /// published port. the client chooses a token and hands it over in
    /// `BPD_DAP_TOKEN`, never on the command line, and bpd presents it on its
    /// first message. a client that is not there, or closes the connection
    /// without a request, ends bpd with status 69
    #[arg(long, value_name = "HOST:PORT")]
    connect: Option<String>,
}

/// what `bpd dap --connect` exits with when the client was not there to serve
///
/// `EX_UNAVAILABLE` from `sysexits.h`: a status of its own, so that whoever
/// started bpd can tell a client that never answered from a session that ran —
/// whose status is the program's
const UNREACHED: u8 = 69;

/// what it exits with when there is no token it could present
///
/// the status a command line refused for its usage gets, which is what a
/// missing token is
const NO_TOKEN: u8 = 2;

pub(crate) fn run(args: &Args) -> std::process::ExitCode {
    if let Some(address) = &args.connect {
        return connect(address);
    }
    match args.listen {
        Some(port) => listened(listen(port, |endpoint| {
            println!("{endpoint}");
            std::io::stdout().flush()
        })),
        // nothing else can connect to a pair of pipes somebody spawned, and
        // that is what makes `debugChildren` refusable on this transport rather
        // than half deliverable: a second session would be a second `bpd dap`
        // process, with an engine of its own that this debuggee is not in
        //
        // and the exit is the adapter's own. an editor spawned this on its
        // pipes to talk to, the program's exit reached it in `exited`, and an
        // adapter exiting non-zero is what an editor reports as the adapter
        // having failed
        None => match bpd_dap::serve(
            &Engine::default(),
            Box::new(std::io::stdin()),
            Box::new(std::io::stdout()),
            &Transport::Stdio,
        ) {
            Ok(_) => std::process::ExitCode::SUCCESS,
            Err(error) => failed_to_serve(&error),
        },
    }
}

/// serve as `--listen` does, with the line saying where appended to `record`
///
/// for a launcher, whose stdout is the program's as far as whoever started it
/// knows: the endpoint would be a line of the program's output there
pub(crate) fn listen_recording(port: u16, mut record: std::fs::File) -> std::process::ExitCode {
    listened(listen(port, |endpoint| {
        writeln!(record, "{endpoint}")?;
        record.flush()
    }))
}

/// how this process exits after listening
///
/// **the program's exit is this process's.** an adapter that listens was not
/// spawned by the client it serves, and the one thing that starts it that way
/// today starts it *as the program*: `by run --launcher` runs `LAUNCHER
/// <python> <runner> <module>`, the launcher is this or execs it, and `by run`
/// — and the IDE behind it — waits on this process for the program's exit.
/// measured before this: a program that exited 3 was a run that exited 0
///
/// a session whose program bpd did not see exit has nothing to pass on, and the
/// adapter's own success is what is left to report
fn listened(
    served: Result<Option<std::process::ExitStatus>, bpd_dap::listen::Error>,
) -> std::process::ExitCode {
    match served {
        Ok(exit) => exit.map_or(std::process::ExitCode::SUCCESS, |status| {
            std::process::ExitCode::from(crate::launch::exit_code(status))
        }),
        Err(error) => failed_to_serve(&error),
    }
}

/// stdout is the protocol, or the one line that said where it is, and the client
/// is already gone either way. this goes to stderr — which is where an editor
/// keeps its adapter log
fn failed_to_serve(error: &dyn std::error::Error) -> std::process::ExitCode {
    report_error(error);
    std::process::ExitCode::FAILURE
}

/// dial the client at `address` and serve it, exiting as `--listen` does
///
/// **the program's exit is this process's**, for the reason it is under
/// `--listen`: what starts bpd this way starts it in the program's place
fn connect(address: &str) -> std::process::ExitCode {
    use bpd_dap::connect;

    // lossily, so that a value that is not unicode is refused for what it holds
    // rather than reported as absent
    let token =
        std::env::var_os(connect::TOKEN_VARIABLE).map(|token| token.to_string_lossy().into_owned());
    let token = match connect::token(token.as_deref()) {
        Ok(token) => token,
        Err(error) => {
            report_error(&error);
            return std::process::ExitCode::from(NO_TOKEN);
        }
    };
    match connect::serve(address, &token, &Engine::default()) {
        Ok(exit) => exit.map_or(std::process::ExitCode::SUCCESS, |status| {
            std::process::ExitCode::from(crate::launch::exit_code(status))
        }),
        Err(error) => {
            report_error(&error);
            if error.unreached() {
                std::process::ExitCode::from(UNREACHED)
            } else {
                std::process::ExitCode::FAILURE
            }
        }
    }
}

/// bind, say where, and serve the one client that presents the token
///
/// `announce` writes the endpoint and **flushes** it before anything is
/// accepted, so a script that reads a line and then connects cannot lose the
/// race it would have had to run if it had to guess a port
fn listen(
    port: u16,
    announce: impl FnOnce(&str) -> std::io::Result<()>,
) -> Result<Option<std::process::ExitStatus>, bpd_dap::listen::Error> {
    let listening = Listening::bind(port)?;

    let engine = Engine::default();
    let beside = Mcp {
        debuggee: &engine.debuggee,
        shared: &engine.shared,
    };

    if let Err(error) = announce(&listening.announcement(&beside)) {
        // whoever started this is waiting on that line to know where to
        // connect, and a listener nobody can find is a hang with no cause
        panic!("the endpoint could not be written, so nothing can learn it: {error}");
    }

    listening.serve(&engine, &|said| eprintln!("bpd dap: {said}"), &beside)
}

/// the engine, as the adapter's launcher
///
/// it holds the debuggee rather than handing one out and forgetting it, because
/// a debugged fork is a second **session of the same debuggee** — two DAP
/// connections, one engine. [`Turns`] is what the two share it through, and
/// [`Attached`] is one connection's view of one session of it
#[derive(Default)]
struct Engine {
    debuggee: Mutex<Option<Arc<Turns<Debuggee>>>>,
    /// what an MCP client joined beside the DAP one is told, and tells it
    shared: Arc<Shared>,
}

/// what a lock on the engine's own field is only ever held to do
pub(crate) const HOLDING: &str =
    "nothing panics holding the debuggee: every path through it is one dispatch or one read";

impl Engine {
    /// probe the interpreter a configuration names, once nothing else is running
    ///
    /// the refusal is the same on both launch paths, and it is here rather than
    /// in each so that a second `launch` cannot get past it by choosing the
    /// other one
    fn ready_for(&self, configuration: &Configuration) -> Result<Capabilities, Failed> {
        if self.debuggee.lock().expect(HOLDING).is_some() {
            return Err(
                "this adapter already has a program. a second connection to it takes up a \
                 session of that one, which is what a `startDebugging` reverse request asks a \
                 client to do"
                    .into(),
            );
        }
        Ok(Capabilities::probe(&configuration.python)?)
    }

    /// keep what a launch produced, as the session this connection serves
    fn hold(&self, launched: Launched) -> Result<Started, Failed> {
        Ok(match launched {
            Launched::Stopped(debuggee) => {
                let session = only_session_of(&debuggee)?;
                let held = Arc::new(Turns::new(debuggee));
                *self.debuggee.lock().expect(HOLDING) = Some(Arc::clone(&held));
                Started::Stopped(Box::new(self.attached(held, session)))
            }
            // only a launch bpd **spawned** can answer with this: it is the
            // child's exit status, and a program started in the client's own
            // terminal has no status bpd can read. the engine reports that one
            // as a failure naming the terminal instead
            Launched::ExitedBeforeStopping(status) => Started::ExitedBeforeStopping { status },
        })
    }

    /// one connection's view of `session`, which is taken up by making it
    fn attached(&self, debuggee: Arc<Turns<Debuggee>>, session: SessionId) -> Attached {
        self.shared.taken_up(session);
        Attached {
            left: false,
            debuggee,
            shared: Arc::clone(&self.shared),
            session,
        }
    }

    /// the debuggee, once something has launched one
    fn held(&self) -> Result<Arc<Turns<Debuggee>>, Failed> {
        self.debuggee
            .lock()
            .expect(HOLDING)
            .as_ref()
            .map(Arc::clone)
            .ok_or_else(|| {
                Failed::from(
                    "nothing has been launched on this adapter yet, so there is no session to take \
                     up",
                )
            })
    }
}

impl Launcher for Engine {
    fn launch(
        &self,
        configuration: &Configuration,
        output: Arc<dyn ProgramOutput>,
    ) -> Result<Started, Failed> {
        let interpreter = self.ready_for(configuration)?;
        let output = self.shared.output(output);
        let launched = bpd_engine::launch_piped(
            &interpreter,
            &program_of(configuration),
            &arguments_of(configuration),
            // the adapter refused `inheritStdin` over stdio before this, where
            // this process's stdin is the protocol
            if configuration.inherit_stdin {
                bpd_engine::Stdin::Inherited
            } else {
                bpd_engine::Stdin::Empty
            },
            // handed back rather than detached: the engine waits for these
            // before it reports the program over, so that a client is never
            // told a program has finished while a line it printed is still in
            // a pipe
            move |stdout, stderr| {
                Forwarders::on(vec![
                    forward(stdout, Stream::Stdout, &output),
                    forward(stderr, Stream::Stderr, &output),
                ])
            },
        )?;
        self.hold(launched)
    }

    /// the same launch, with the client running the command line instead
    ///
    /// the engine prepares everything a spawn needs and hands it over, so what
    /// differs is the last step. the two conversions here are DAP's rather than
    /// the engine's: a command line goes over the wire as **json strings**, and
    /// a path that is not utf-8 is refused by name rather than being made into
    /// one that nearly is
    fn launch_in_terminal(
        &self,
        configuration: &Configuration,
        ask: &mut dyn FnMut(&bpd_dap::Invocation) -> Result<(), Failed>,
    ) -> Result<Started, Failed> {
        let interpreter = self.ready_for(configuration)?;
        let launched = bpd_engine::launch_in_terminal(
            &interpreter,
            &program_of(configuration),
            &arguments_of(configuration),
            |invocation| ask(&carried(invocation)?),
        )?;
        self.hold(launched)
    }

    fn attach(&self, named: SessionId) -> Result<Started, Failed> {
        let held = self.held()?;
        {
            let debuggee = held.take();
            // refused rather than resolved to the nearest, which is the rule
            // every request naming a session already follows
            bpd_core::only_session(&debuggee.sessions(), Some(named), "taking up a session")?;
        }
        Ok(Started::Stopped(Box::new(self.attached(held, named))))
    }

    fn attach_to_process(&self, pid: u32) -> Result<Box<dyn Session>, Failed> {
        let debuggee = bpd_engine::attach::attach(pid)?;
        let session = only_session_of(&debuggee)?;
        let held = Arc::new(Turns::new(debuggee));
        *self.debuggee.lock().expect(HOLDING) = Some(Arc::clone(&held));
        Ok(Box::new(self.attached(held, session)))
    }
}

/// the program's own arguments, as the engine takes them
fn arguments_of(configuration: &Configuration) -> Vec<OsString> {
    configuration
        .args
        .iter()
        .map(|argument| OsString::from(argument.clone()))
        .collect()
}

/// the engine's invocation, as DAP can carry it
///
/// DAP carries a command line as json, which is text. a path that is not utf-8
/// is refused **naming the value**, because the alternative is asking a client
/// to run a path that is not the path — a replacement character where a byte
/// was, and a program that runs from somewhere else or does not run at all
fn carried(invocation: &bpd_engine::Invocation) -> Result<bpd_dap::Invocation, Failed> {
    let text = |what: &str, value: &std::ffi::OsStr| -> Result<String, Failed> {
        value.to_str().map(ToString::to_string).ok_or_else(|| {
            Failed::from(format!(
                "{what} is `{}`, which is not valid utf-8. DAP carries the \
                 command line for `runInTerminal` as json strings, and bpd will \
                 not ask a client to run a path that is not the path. run this \
                 one on the debug console instead, which needs no such \
                 conversion",
                value.to_string_lossy()
            ))
        })
    };

    let mut arguments = Vec::with_capacity(invocation.arguments.len());
    for argument in &invocation.arguments {
        arguments.push(text("an argument of the command line", argument)?);
    }
    let mut env = Vec::with_capacity(invocation.env.len());
    for (name, value) in &invocation.env {
        env.push((
            name.clone(),
            text(&format!("the value of `{name}`"), value)?,
        ));
    }

    Ok(bpd_dap::Invocation {
        arguments,
        env,
        directory: text(
            "the directory bpd is running in",
            invocation.directory.as_os_str(),
        )?,
    })
}

/// the session a freshly launched debuggee holds, which is its only one
fn only_session_of(debuggee: &Debuggee) -> Result<SessionId, Failed> {
    let sessions = debuggee.sessions();
    Ok(bpd_core::only_session(
        &sessions,
        None,
        "the session a launch produced",
    )?)
}

/// copy one of the program's streams to the client, a line at a time
///
/// a line at a time rather than a fixed block, because a block boundary can
/// fall inside a character and `\n` never can — so nothing arrives with a
/// replacement character bpd put there. anything the program wrote that is not
/// utf8 is still replaced, and that is the program's own bytes rather than the
/// reader's cut
fn forward(
    stream: impl Read + Send + 'static,
    which: Stream,
    output: &Arc<dyn ProgramOutput>,
) -> JoinHandle<()> {
    let output = Arc::clone(output);
    let started = std::thread::Builder::new()
        .name(format!("bpd-dap-{which:?}"))
        .spawn(move || {
            let mut reader = BufReader::new(stream);
            let mut line = Vec::new();
            loop {
                line.clear();
                match reader.read_until(b'\n', &mut line) {
                    Ok(0) | Err(_) => return,
                    Ok(_) => output.wrote(which, &String::from_utf8_lossy(&line)),
                }
            }
        });

    started.unwrap_or_else(|error| {
        // the pipe would fill and the program would stop on its next `print`,
        // which is a debuggee that looks hung for a reason nothing reported
        panic!(
            "the debuggee's {which:?} needs a thread to forward it, and one could not be started: {error}"
        )
    })
}

/// one DAP connection's view of one session of a debuggee
///
/// a DAP session **is** a connection, so this is where "the session this
/// connection serves" is written down. a request that names none is the
/// adapter's own — a wait, a resume, the breakpoint set — and it means this
/// connection's session rather than "whichever there is": with a debugged fork
/// open there are two, and the only-session rule would refuse rather than pick
struct Attached {
    debuggee: Arc<Turns<Debuggee>>,
    shared: Arc<Shared>,
    session: SessionId,
    /// whether the client this is for has gone, which is said once
    left: bool,
}

impl Drop for Attached {
    fn drop(&mut self) {
        Session::left(self);
    }
}

impl Attached {
    fn debuggee(&self) -> Turn<'_, Debuggee> {
        self.debuggee.take()
    }
}

impl Session for Attached {
    fn dispatch(
        &mut self,
        asked: Addressed,
        reporting: &mut dyn Reporting,
    ) -> Result<Response, Failed> {
        let asked = match asked.session {
            Some(_) => asked,
            None => Addressed::to(self.session, asked.request),
        };
        Ok(self
            .shared
            .for_the_dap_client(self.session, &mut self.debuggee(), asked, reporting)?)
    }

    /// the stops **this connection's** session holds
    ///
    /// filtered rather than all of them: another connection's stops are another
    /// program's threads, and a client shown one would be shown a thread it can
    /// neither walk nor resume
    fn held(&self) -> Vec<Stop> {
        self.debuggee()
            .held()
            .into_iter()
            .filter(|stop| stop.session == self.session)
            .collect()
    }

    fn program_is_over(&self, failed: &Failed) -> bool {
        failed
            .downcast_ref::<bpd_engine::Error>()
            .is_some_and(bpd_engine::Error::program_is_over)
    }

    fn elsewhere(&mut self) -> Vec<Elsewhere> {
        self.shared.elsewhere(self.session)
    }

    fn announced(&mut self, stops: &[Stop]) {
        self.shared.announced(self.session, stops);
    }

    fn left(&mut self) {
        if !std::mem::replace(&mut self.left, true) {
            self.shared.let_go(self.session);
        }
    }

    fn interrupt(&self) -> Result<Box<dyn bpd_dap::Interrupt>, Failed> {
        Ok(Box::new(Reaching(
            self.debuggee().interrupt(Some(self.session))?,
        )))
    }
}

/// the engine's interrupt, as the adapter's
struct Reaching(bpd_engine::Interrupt);

impl bpd_dap::Interrupt for Reaching {
    fn deliver(&mut self, request: &Request) -> Result<(), Failed> {
        Ok(self.0.deliver(request)?)
    }

    fn ask_to_end(&mut self) -> Result<(), Failed> {
        Ok(self.0.ask_to_end()?)
    }

    fn terminate(&mut self) -> Result<(), Failed> {
        Ok(self.0.terminate()?)
    }
}

/// what the configuration asks to run, and whether it is the program or what
/// starts it
fn program_of(configuration: &Configuration) -> Program {
    let program = configuration
        .program
        .clone()
        .expect("the adapter refuses a launch that names no program before it reaches here");
    if configuration.launcher {
        Program::Launcher(program)
    } else {
        Program::Script(program)
    }
}
