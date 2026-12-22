//! what this adapter needs of a debug session, and nothing more
//!
//! `bpd_dap` depends on `bpd_core` alone. an adapter that could reach
//! `bpd_engine` would be an adapter shaped by how the agent happens to report
//! something, and how the agent reports something would become what a DAP
//! client sees — so the engine arrives through these traits instead, and the
//! `bpd` binary is where the two are put together
//!
//! the shape is deliberately narrow: answer a [`Request`], say which stops are
//! held, and hand out something that reaches the program while an answer is
//! being waited for. everything else a debugger does is a `Request`, which is
//! the whole point of the capability surface being data

use bpd_core::{Addressed, Reporting, Request, Response, Stop};

/// something a session could not do, as an adapter has to render it
///
/// boxed on purpose. a front end that matched on the *kind* of failure would be
/// deciding something, and a decision belongs in the core where both front ends
/// get it. what an adapter legitimately does with a failure is show it, and
/// [`crate::describe`] is how — with every cause behind it, since the engine's
/// failures carry the socket or the process that actually went wrong
pub type Failed = Box<dyn std::error::Error + Send + Sync + 'static>;

/// how this adapter reaches its client, which decides two things the adapter
/// is asked to do
///
/// **whether its stdin is the protocol.** over stdio it is, and a program
/// handed it would read the client's next message; over either socket it is
/// whatever started bpd's, and a program may be handed it
///
/// **whether a second session can arrive.** DAP's answer to a debuggee that
/// became two processes is the `startDebugging` reverse request: the adapter
/// asks the client to start a second debug session, and that only works if the
/// second session can reach the same engine. a client that spawned this adapter
/// on a pipe would start another `bpd dap` process, with an engine of its own
/// and no [`Session`] of the first one in it; an adapter that dialled its client
/// listens on nothing at all. only a listening one can be reached again
///
/// both are differences in what is **possible** rather than in what is
/// configured, so a launch that asks for the impossible is refused with the
/// reason and what to run instead. a client told to start a session it cannot
/// have would leave the child held for ever, which is the hang this whole
/// feature is arranged around
#[derive(Debug, Clone)]
pub enum Transport {
    /// the pipes this adapter was spawned with: its stdin is the protocol, and
    /// nothing else can connect
    Stdio,

    /// a loopback socket this adapter listens on, which a client can open a
    /// second connection to
    Listening {
        /// the loopback address to connect to
        host: String,
        /// the port
        port: u16,
        /// the header a connection presents its token in
        header: &'static str,
        /// the token, which is this listener's and is the same for every session
        ///
        /// one token rather than one per child, and deliberately: a second token
        /// is a second lifetime to get wrong, and the connection that would use
        /// it is being asked for by an adapter the client has **already**
        /// authenticated to with this one
        token: String,
    },

    /// a socket this adapter dialled, to a client that listens — see
    /// [`crate::connect`]. its stdin is not the protocol, and nothing can
    /// connect to it: it listens on nothing
    Dialled,
}

impl Transport {
    /// whether this adapter's stdin carries the client's messages
    pub const fn stdin_is_the_protocol(&self) -> bool {
        matches!(self, Self::Stdio)
    }
}

/// a debug session: something that answers the capability surface
///
/// `Send` because a second connection is served on a thread of its own, and
/// what it serves is a session of the same debuggee
pub trait Session: Send {
    /// answer one request, addressed to the session it is for
    ///
    /// the address is [`bpd_core::Addressed`] rather than a bare [`Request`]
    /// because a stop is only unique within one debugged process. the adapter
    /// puts one on every request it makes; a request that names a session this
    /// is not is refused rather than answered here
    ///
    /// `reporting` takes what the debuggee says while it runs, which is not the
    /// answer to anything — a logpoint's record, and the acknowledgement of a
    /// pause armed through an [`Interrupt`]
    fn dispatch(
        &mut self,
        asked: Addressed,
        reporting: &mut dyn Reporting,
    ) -> Result<Response, Failed>;

    /// the stops held right now, in the order the session learned of them
    ///
    /// a stop holds one thread and the rest of the program keeps running, so a
    /// second thread can stop while a first is held — and it arrives on the
    /// connection rather than as the answer to anything. the adapter compares
    /// this against what it has already told the client about, which is how a
    /// `stopped` event gets emitted for a thread nobody asked about
    fn held(&self) -> Vec<Stop>;

    /// whether a request failed because the program is over, or is so far into
    /// ending that nothing of it will ever be read again
    ///
    /// asked of the session because a [`Failed`] is opaque here, and because
    /// one ending reads three ways depending on how far it has got: the
    /// interpreter finalizing, the connection closed, and the process reaped
    fn program_is_over(&self, failed: &Failed) -> bool;

    /// what another front end has done to a held stop since this was last asked
    ///
    /// a session can have two front ends — an editor's, which is this one, and
    /// an agent's joined to it — and everything the other one *ends* or *makes*
    /// shows in [`Self::held`]. what does not is a stop that is still held and
    /// is no longer what the client was told: a frame that moved, a world that
    /// was stopped. empty for a session with one front end
    fn elsewhere(&mut self) -> Vec<Elsewhere>;

    /// every stop the client has now been told of, said each time the adapter
    /// has looked at the program and told the client what it found
    ///
    /// the client of a session is the one that hears of a stop first, and has
    /// had its policy for that stop carried out, before another front end acts
    /// on it. this is what says so, and that the adapter is looking at all —
    /// it does not until the client has finished configuring the session
    fn announced(&mut self, stops: &[Stop]);

    /// the client has gone, and the program runs on with nobody watching it
    ///
    /// said before the adapter waits for that program to end, which can be a
    /// long time: another front end that joined this client's session has no
    /// session to be joined to from here on, and is owed that now
    fn left(&mut self);

    /// a handle that reaches the program while this session is waiting on it
    fn interrupt(&self) -> Result<Box<dyn Interrupt>, Failed>;
}

/// something another front end did to a stop that is still held
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Elsewhere {
    /// it moved the held frame to another line, or cpython would not
    Jumped {
        /// the stop whose frame
        stop: u64,
        /// where it is now
        jumped: bpd_core::Jumped,
    },

    /// it restarted a frame
    Restarted {
        /// the stop whose frame
        stop: u64,
        /// how
        restarted: bpd_core::Restarted,
    },

    /// it held every thread that could be held
    WorldStopped {
        /// the stop that is asking, whose resume releases them
        stop: u64,
        /// what was held and what could not be
        stopped: bpd_core::WorldStopped,
    },

    /// it ran code or wrote a variable at a stop, so what was read there may
    /// no longer be what is there
    Wrote {
        /// the stop
        stop: u64,
    },

    /// it is done with a thread this client was refused something about
    ///
    /// a thread answers one thing at a time, so what the client asked of it
    /// meanwhile was refused as busy. whatever that was, it has no answer to it
    /// and can be asked again now
    Free {
        /// the stop holding the thread
        stop: u64,
    },
}

/// a handle that reaches a debuggee that is running
///
/// an event driven front end spends most of a session waiting for the program
/// to do something, and the two things it may then be asked — pause, and stop —
/// are precisely the two that are about a program which is running. so they are
/// on a handle of their own, which the adapter moves to the thread that reads
/// its client
pub trait Interrupt: Send {
    /// send a request without waiting for the answer to it
    ///
    /// only [`Request::Pause`] can be sent to a running program. the
    /// acknowledgement arrives at the [`Reporting`] sink of whatever the
    /// session is waiting on, because that is where the reading end is
    fn deliver(&mut self, request: &Request) -> Result<(), Failed>;

    /// ask the debuggee to end, the way it can handle — a `SIGTERM`, at most
    /// once
    ///
    /// nothing waits for it to end: [`Self::terminate`] is what ends one that
    /// takes longer than the adapter gives it
    fn ask_to_end(&mut self) -> Result<(), Failed>;

    /// end the debuggee
    fn terminate(&mut self) -> Result<(), Failed>;
}

/// which of its own streams the program wrote to
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stream {
    /// the program's stdout
    Stdout,
    /// the program's stderr
    Stderr,
}

/// where the debuggee's own output goes
///
/// the adapter's stdout **is** the protocol, so the program cannot share it:
/// one `print` in the middle of a message and every message after it is
/// unreadable. the launcher hands the program's streams here instead, and the
/// adapter turns each line into an `output` event
///
/// `Send + Sync`, and taking `&self`, because a stream is forwarded by a thread
/// of its own — stdout and stderr are separate pipes and reading one must never
/// wait on the other
pub trait ProgramOutput: Send + Sync + 'static {
    /// the program wrote a line
    fn wrote(&self, stream: Stream, text: &str);
}

/// the command line a client is asked to run in a terminal it owns
///
/// what `runInTerminal` carries, and it is the whole of what bpd would have
/// spawned: the argument vector with the interpreter first, the environment the
/// agent reads, and the directory a spawn would have inherited. a client that
/// dropped any of it would start a different program from the one bpd prepared
///
/// the strings are `String` rather than `OsString` because DAP carries a
/// command line as json. a path that is not utf-8 is refused by whatever builds
/// one of these, naming the value — a lossy conversion here would ask the client
/// to run a path that is not the path
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invocation {
    /// the whole command line, the interpreter first
    pub arguments: Vec<String>,

    /// the variables to set, in addition to the ones the terminal already has
    ///
    /// every one of them is taken back out of the environment by the agent
    /// before any of the program's code runs
    pub env: Vec<(String, String)>,

    /// the directory to run it in
    pub directory: String,
}

/// something that starts a debuggee from a client's launch configuration
///
/// `&self` and `Sync` because more than one connection can be served at once:
/// a debugged fork is a second session of the **same** debuggee, so the two
/// connections reach one of these and it is what holds the thing they share
pub trait Launcher: Sync {
    /// start a program and return it held before its first statement
    ///
    /// `output` is where the program's own stdout and stderr go, and it has to
    /// be reading them before anything waits on the process: a pipe nobody
    /// reads fills up, and a process whose pipe is full stops
    fn launch(
        &self,
        configuration: &crate::Configuration,
        output: std::sync::Arc<dyn ProgramOutput>,
    ) -> Result<Started, Failed>;

    /// have **somebody else** start the program, and wait for its agent
    ///
    /// what `runInTerminal` needs: everything up to the spawn is the same, and
    /// then `ask` is given the [`Invocation`] instead of a process being
    /// started here. the agent connects back exactly as it does from a process
    /// bpd started, which is why this is a different last step rather than a
    /// different launch
    ///
    /// there is no `output` parameter, and its absence is the honest half of
    /// this: the client owns the terminal, the program's streams are that
    /// terminal, and bpd never sees a byte of them. an adapter that took a sink
    /// here would be one that never wrote to it
    ///
    /// `ask` returning an error is the client saying it did not start the
    /// program, and nothing is waited for afterwards
    ///
    /// # errors
    ///
    /// when `ask` fails, and when no agent connects — which on this path cannot
    /// be told from a program that never started, because bpd is not its parent
    fn launch_in_terminal(
        &self,
        configuration: &crate::Configuration,
        ask: &mut dyn FnMut(&Invocation) -> Result<(), Failed>,
    ) -> Result<Started, Failed>;

    /// take up a session this launcher's debuggee already holds
    ///
    /// what a connection that arrived because of a `startDebugging` reverse
    /// request asks for. it starts nothing: the process is already there, it is
    /// already **held** — a debugged fork at the line that forked, and a
    /// debugged `exec` at its own interpreter startup — and what this hands back
    /// is a second view of the one debuggee
    ///
    /// # errors
    ///
    /// when nothing has been launched yet, and when the id names no session this
    /// debuggee holds. an id that resolved to the nearest session would be a
    /// connection driving a program nobody named
    fn attach(&self, session: bpd_core::SessionId) -> Result<Started, Failed>;

    /// attach to a python process that is already running, through PEP 768
    ///
    /// what an `attach` naming `processId` asks for. the program was started
    /// by somebody else and is **running**: nothing is held, and the session
    /// handed back is given back rather than ended when the client is done
    ///
    /// # errors
    ///
    /// every refusal `bpd_engine::attach` makes, in its words
    fn attach_to_process(&self, pid: u32) -> Result<Box<dyn Session>, Failed>;
}

/// what came of a launch
///
/// deliberately closed, for the reason `bpd_engine::Launched` is: a third
/// outcome is something the adapter has to decide about rather than absorb
pub enum Started {
    /// the program is attached and held before its first statement
    Stopped(Box<dyn Session>),

    /// the program finished before it could be stopped
    ///
    /// a program that does not compile never reaches its first statement. it
    /// has already said why on its own stderr, in the interpreter's own words,
    /// so what is left to report is that it ended and with what
    ExitedBeforeStopping {
        /// how it exited, which [`bpd_core::exit_code`] renders as one number
        status: std::process::ExitStatus,
    },
}

/// a failure and every cause behind it, on one line
///
/// the engine reports a socket or a process failure as a chain, and a client
/// that is shown only the outermost link is shown "the control connection to
/// the agent failed" with nothing about which failure that was
pub fn describe(error: &(dyn std::error::Error + 'static)) -> String {
    let mut described = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        described.push_str(": ");
        described.push_str(&cause.to_string());
        source = cause.source();
    }
    described
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, thiserror::Error)]
    #[error("the outer thing failed")]
    struct Outer {
        #[source]
        source: Inner,
    }

    #[derive(Debug, thiserror::Error)]
    #[error("the socket was closed")]
    struct Inner;

    #[test]
    fn a_description_carries_every_cause_behind_the_failure() {
        assert_eq!(
            describe(&Outer { source: Inner }),
            "the outer thing failed: the socket was closed"
        );
    }
}
