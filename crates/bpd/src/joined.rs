//! one session, two front ends: an MCP client joined to what a DAP client opened
//!
//! an editor runs `bpd dap --listen` and debugs a program through it. an agent
//! asked about that program needs the session the person is looking at rather
//! than one of its own, so an MCP connection to the same port reaches the same
//! [`Debuggee`]. `bpd_dap` serves the port and `bpd_mcp` the tools, neither
//! knows of the other, and this is where the two are put together
//!
//! ## who reads the program
//!
//! a stop, an exit and a line of a logpoint arrive on one connection, and
//! whoever reads it has it. the DAP adapter looks every few milliseconds for as
//! long as its client is there, so it is the **only** one that waits. a joined
//! `wait` never asks the engine to: it watches, in [`Shared`], what those looks
//! found. what is read while an MCP request is answered is found by the MCP
//! side instead, and is owed to the DAP connection, which has it at the start
//! of its next dispatch
//!
//! so each report reaches both front ends whichever of them read it, and
//! neither can take a stop the other then waits for
//!
//! ## who hears first
//!
//! a stop is returned to an agent once the adapter says its client has been
//! told of it. the person's editor shows a stop before an agent steps away from
//! it, and a breakpoint whose policy is to hold the whole program has held it
//!
//! ## nobody waits for an agent's expression
//!
//! the two take turns with the engine, and an expression or a debug script
//! takes as long as the program's code does. so neither is waited for inside a
//! turn: [`Held`] hands the engine over every [`TURN`] while one is under way,
//! and the person's Stop is never behind either of them

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use bpd_core::{
    Addressed, Blindspot, Exit, Forwarded, Joined, LogRecord, Missed, Recomposed, Refusal,
    Reporting, Request, Resolved, Response, Running, SessionId, Spawn, Stop, Unheld, Which,
};
use bpd_dap::Elsewhere;
use bpd_engine::{Asking, Debuggee, Driving};

use crate::turns::{Turn, Turns};

/// what a connection says in its `X-Bpd-Protocol` header to be an MCP one
const PROTOCOL: &str = "mcp";

/// how long a joined wait sleeps before it looks up at whether its client is
/// still there. a change to the session wakes it at once
const LOOK_UP: Duration = Duration::from_millis(50);

/// how long past its deadline a joined wait gives the DAP adapter to look at
/// the program once more
///
/// "still running" is a claim about the program as the deadline passed, so it
/// takes a look from after that: one from before says nothing of what arrived
/// since. the adapter looks every 25ms unless something holds it up
const GRACE: Duration = Duration::from_secs(2);

/// how long a script of an MCP client's that is getting on keeps the engine
/// before it lets the DAP client at it
///
/// a script with a step to make makes it, so this is what each thing the DAP
/// client asks can wait behind one. a script that is waiting keeps nothing — see
/// [`LOOK`]
const TURN: Duration = Duration::from_millis(50);

/// how long an MCP request keeps the engine to wait for what it asked of the
/// program
///
/// once, and what most expressions and steps are done within. anything slower is
/// waited for with the engine let go of and looked at every [`REST`], so however
/// long it runs, nobody waits behind it for longer than a look
const LOOK: Duration = Duration::from_millis(5);

/// how long between two looks for something slower than [`LOOK`], which is how
/// late its answer can be found
const REST: Duration = Duration::from_millis(5);

/// how long a call is held for a session the DAP client is just setting up
///
/// an IDE sends its breakpoints and lets the program go within milliseconds of
/// starting it, and takes a debugged child up as soon as it is told of one. a
/// call that lands in between is answered once it has, and only one that would
/// wait on a client that is not getting on with it is refused
const SETTING_UP: Duration = Duration::from_secs(2);

/// why the shared state is never left half written
const SHARED: &str = "nothing panics holding what two front ends share: every path through it \
                      records or reads what the engine already answered";

type Failed = Box<dyn std::error::Error + Send + Sync + 'static>;

/// what the two front ends of one debuggee keep of each other
#[derive(Default)]
pub(crate) struct Shared {
    /// what the program wrote and the debuggee said that no MCP answer has
    /// carried yet
    pending: Arc<bpd_mcp::Pending>,
    state: Mutex<State>,
    changed: Condvar,
}

#[derive(Default)]
struct State {
    /// the stops held after the last dispatch either front end made
    held: Vec<Stop>,
    sessions: BTreeMap<SessionId, Served>,
}

/// one session a DAP connection serves, or has served
#[derive(Default)]
struct Served {
    /// how many DAP connections are on it now
    connections: usize,
    /// the stops the DAP client has been told of, or `None` until its adapter
    /// has begun looking, which is when the client finished configuring it
    announced: Option<BTreeSet<u64>>,
    /// how many times the adapter has looked and told the client what it found
    looks: u64,
    /// the threads the program was last found finishing with, and how many
    /// times it has been
    finishing: Vec<u64>,
    finishings: u64,
    /// how many of those an MCP answer has said
    finishings_returned: u64,
    /// how it ended, once a wait of the DAP client's found out
    ended: Option<Ended>,
    /// why nothing will be found out about it any more
    lost: Option<String>,
    /// the stops an MCP answer has returned, of those still held
    returned: BTreeSet<u64>,
    /// the stops whose thread was busy with an MCP request when the DAP client
    /// asked something of it, and was refused
    refused: BTreeSet<u64>,
    /// what an MCP request read or did that the DAP client has yet to hear
    owed: Owed,
}

#[derive(Clone, Copy)]
enum Ended {
    Exited {
        status: std::process::ExitStatus,
        output: Forwarded,
    },
    Unread,
}

#[derive(Default)]
struct Owed {
    reports: Vec<Report>,
    rebound: Vec<Resolved>,
    elsewhere: Vec<Elsewhere>,
}

/// something the debuggee said that is the answer to nothing
#[derive(Clone)]
enum Report {
    Logged(LogRecord),
    Pausing(Vec<u64>),
    Spawned(Spawn),
    BlindTo(Blindspot),
    Attached(SessionId),
    Recomposed(Recomposed),
    Missed(Missed),
    Unheld(Unheld),
}

impl Report {
    fn to(self, reporting: &mut dyn Reporting) {
        match self {
            Self::Logged(record) => reporting.logged(record),
            Self::Pausing(running) => reporting.pausing(running),
            Self::Spawned(child) => reporting.spawned(child),
            Self::BlindTo(blindspot) => reporting.blind_to(blindspot),
            Self::Attached(session) => reporting.attached(session),
            Self::Recomposed(recomposed) => reporting.recomposed(recomposed),
            Self::Missed(missed) => reporting.missed(missed),
            Self::Unheld(unheld) => reporting.unheld(unheld),
        }
    }
}

/// what one front end reads, told to both
struct Both<'a, F: FnMut(Report)> {
    reader: &'a mut dyn Reporting,
    other: F,
}

impl<F: FnMut(Report)> Both<'_, F> {
    fn say(&mut self, report: Report) {
        (self.other)(report.clone());
        report.to(self.reader);
    }
}

impl<F: FnMut(Report)> Reporting for Both<'_, F> {
    fn logged(&mut self, record: LogRecord) {
        self.say(Report::Logged(record));
    }

    fn pausing(&mut self, running: Vec<u64>) {
        self.say(Report::Pausing(running));
    }

    fn spawned(&mut self, child: Spawn) {
        self.say(Report::Spawned(child));
    }

    fn blind_to(&mut self, blindspot: Blindspot) {
        self.say(Report::BlindTo(blindspot));
    }

    fn attached(&mut self, session: SessionId) {
        self.say(Report::Attached(session));
    }

    fn recomposed(&mut self, recomposed: Recomposed) {
        self.say(Report::Recomposed(recomposed));
    }

    fn missed(&mut self, missed: Missed) {
        self.say(Report::Missed(missed));
    }

    fn unheld(&mut self, unheld: Unheld) {
        self.say(Report::Unheld(unheld));
    }
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect(SHARED)
    }

    /// the program's own output, for the DAP client and for the next MCP answer
    pub(crate) fn output(
        &self,
        client: Arc<dyn bpd_dap::ProgramOutput>,
    ) -> Arc<dyn bpd_dap::ProgramOutput> {
        Arc::new(Written {
            client,
            pending: Arc::clone(&self.pending),
        })
    }

    /// a DAP connection has taken `session` up
    pub(crate) fn taken_up(&self, session: SessionId) {
        self.state()
            .sessions
            .entry(session)
            .or_default()
            .connections += 1;
    }

    /// a DAP connection on `session` has gone
    pub(crate) fn let_go(&self, session: SessionId) {
        if let Some(served) = self.state().sessions.get_mut(&session) {
            served.connections -= 1;
        }
        self.changed.notify_all();
    }

    /// answer a request of the DAP connection on `on`
    ///
    /// `debuggee` is the caller's turn with the engine, so what is recorded
    /// here is recorded in the order the engine answered
    pub(crate) fn for_the_dap_client(
        &self,
        on: SessionId,
        debuggee: &mut Debuggee,
        asked: Addressed,
        reporting: &mut dyn Reporting,
    ) -> Result<Response, bpd_engine::Error> {
        let waits = matches!(asked.request, Request::Wait { .. });
        let owed = self
            .state()
            .sessions
            .get_mut(&on)
            .map(|served| std::mem::take(&mut served.owed.reports))
            .unwrap_or_default();
        for report in owed {
            report.to(reporting);
        }

        let mut pending = &*self.pending;
        let mut answered = debuggee.dispatch(
            asked,
            &mut Both {
                reader: reporting,
                other: |report: Report| report.to(&mut pending),
            },
        );

        let finished = debuggee.finished_unwatched(on);
        let mut state = self.state();
        state.look_at(debuggee);
        if let Some(served) = state.sessions.get_mut(&on) {
            // an expression whose caller hung up has only now finished, and
            // what the DAP client read at that stop is from before it
            served
                .owed
                .elsewhere
                .extend(finished.into_iter().map(|stop| Elsewhere::Wrote { stop }));
            match &mut answered {
                Ok(Response::Ran(running)) => {
                    let (Running::Stopped { rebound, .. }
                    | Running::Exited { rebound, .. }
                    | Running::Ended { rebound }
                    | Running::Finishing { rebound, .. }
                    | Running::StillRunning { rebound, .. }) = running;
                    // first, because it was read first
                    rebound.splice(0..0, std::mem::take(&mut served.owed.rebound));
                    match running {
                        Running::Exited { status, output, .. } => {
                            served.ended = Some(Ended::Exited {
                                status: *status,
                                output: *output,
                            });
                        }
                        Running::Ended { .. } => served.ended = Some(Ended::Unread),
                        Running::Finishing { threads, .. } => {
                            served.finishing.clone_from(threads);
                            served.finishings += 1;
                        }
                        Running::Stopped { .. } | Running::StillRunning { .. } => {}
                    }
                }
                Ok(Response::Detached) => {
                    served.lost = Some(format!(
                        "the DAP client gave the program of {on} back, so it runs undebugged \
                         and nothing here can reach it"
                    ));
                }
                Err(bpd_engine::Error::Session(bpd_core::Error::Refused {
                    reason: Refusal::Busy { stop, .. },
                })) => {
                    served.refused.insert(*stop);
                }
                Err(error) if waits => {
                    served.lost = Some(bpd_mcp::describe(error));
                }
                Ok(_) | Err(_) => {}
            }
        }
        drop(state);
        self.changed.notify_all();
        answered
    }

    /// what an MCP client did to the stops the DAP client on `on` was told of
    pub(crate) fn elsewhere(&self, on: SessionId) -> Vec<Elsewhere> {
        self.state()
            .sessions
            .get_mut(&on)
            .map(|served| std::mem::take(&mut served.owed.elsewhere))
            .map(|mut elsewhere| {
                // reading everything of a thread again is reading what was
                // written there again
                let free: Vec<u64> = elsewhere
                    .iter()
                    .filter_map(|done| match done {
                        Elsewhere::Free { stop } => Some(*stop),
                        _ => None,
                    })
                    .collect();
                elsewhere.retain(
                    |done| !matches!(done, Elsewhere::Wrote { stop } if free.contains(stop)),
                );
                elsewhere
            })
            .unwrap_or_default()
    }

    /// the DAP client on `on` has been told of `stops`
    pub(crate) fn announced(&self, on: SessionId, stops: &[Stop]) {
        if let Some(served) = self.state().sessions.get_mut(&on) {
            served.announced = Some(stops.iter().map(|stop| stop.stop).collect());
            served.looks += 1;
        }
        self.changed.notify_all();
    }
}

impl State {
    /// record what `debuggee` holds now, and forget what was so of what it no
    /// longer does
    fn look_at(&mut self, debuggee: &Debuggee) {
        self.held = debuggee.held();
        for (session, served) in &mut self.sessions {
            let held = || self.held.iter().filter(|stop| stop.session == *session);
            served
                .returned
                .retain(|returned| held().any(|stop| stop.stop == *returned));

            // a finish found with these held says nothing of a thread that has
            // been let go since, and one with none of them left is over
            served
                .finishing
                .retain(|thread| held().any(|stop| stop.thread == *thread));
            if served.finishing.is_empty() {
                served.finishings_returned = served.finishings;
            }

            let owed = &mut served.owed.elsewhere;
            served.refused.retain(|refused| {
                if !held().any(|stop| stop.stop == *refused) {
                    return false;
                }
                let busy = debuggee.answering(*session, *refused);
                if !busy {
                    owed.push(Elsewhere::Free { stop: *refused });
                }
                busy
            });
        }
    }

    /// `session`, once a DAP client is there and has finished configuring it
    ///
    /// before that there is a program held at its first statement with
    /// breakpoints still to be set, and letting it go from here would run it
    /// past them
    fn serving(&mut self, session: SessionId) -> Result<&mut Served, Failed> {
        let served = self.sessions.get_mut(&session).ok_or_else(|| {
            format!(
                "no DAP client is on {session}. a debugged child is held until the \
                 IDE takes its session up, and nothing is done to it from here \
                 before then. `sessions` lists it either way, so ask again once the \
                 IDE shows it"
            )
        })?;
        if served.connections == 0 && served.ended.is_none() && served.lost.is_none() {
            return Err(over(session));
        }
        if served.announced.is_none() && served.ended.is_none() && served.lost.is_none() {
            return Err(format!(
                "the DAP client has not finished configuring {session}: its breakpoints \
                 are still being set, and the program is held before its first statement \
                 until they are. ask again in a moment"
            )
            .into());
        }
        Ok(served)
    }
}

/// the program's output, on its way to both front ends
struct Written {
    client: Arc<dyn bpd_dap::ProgramOutput>,
    pending: Arc<bpd_mcp::Pending>,
}

impl bpd_dap::ProgramOutput for Written {
    fn wrote(&self, stream: bpd_dap::Stream, text: &str) {
        bpd_mcp::ProgramOutput::wrote(
            &*self.pending,
            match stream {
                bpd_dap::Stream::Stdout => bpd_mcp::Stream::Stdout,
                bpd_dap::Stream::Stderr => bpd_mcp::Stream::Stderr,
            },
            text,
        );
        self.client.wrote(stream, text);
    }
}

/// the MCP server beside a DAP listener
pub(crate) struct Mcp<'a> {
    /// the debuggee, once the DAP client has launched one
    pub(crate) debuggee: &'a Mutex<Option<Arc<Turns<Debuggee>>>>,
    pub(crate) shared: &'a Arc<Shared>,
}

impl bpd_dap::Beside for Mcp<'_> {
    fn protocol(&self) -> &'static str {
        PROTOCOL
    }

    fn ready(&self) -> bool {
        self.debuggee.lock().expect(crate::dap::HOLDING).is_some()
    }

    fn serve(&self, connection: bpd_dap::Connection) -> Result<(), Failed> {
        let debuggee = self
            .debuggee
            .lock()
            .expect(crate::dap::HOLDING)
            .as_ref()
            .map(Arc::clone)
            .expect("a connection is served once there is a debuggee, which is never let go of");
        bpd_mcp::serve_joined(
            Box::new(View {
                debuggee,
                shared: Arc::clone(self.shared),
                over: connection.over,
                before: None,
            }),
            Arc::clone(&self.shared.pending),
            connection.input,
            connection.output,
        )?;
        Ok(())
    }

    fn refusal(&self, reason: &str) -> Vec<u8> {
        bpd_mcp::refusal(reason)
    }
}

/// one MCP connection's view of every session of the debuggee
struct View {
    debuggee: Arc<Turns<Debuggee>>,
    shared: Arc<Shared>,
    /// the client has hung up, or the DAP client's session is over
    over: Arc<AtomicBool>,
    /// what was held when the step or pause that the next wait is for was made
    before: Option<(SessionId, BTreeSet<u64>)>,
}

/// an MCP request's turn with the engine, handed over while it takes its time
struct Held<'a> {
    view: &'a View,
    named: SessionId,
    turn: Option<Turn<'a, Debuggee>>,
    /// when this turn began
    since: Instant,
    /// whether the last look found nothing, so that the next only looks
    waiting: bool,
    /// what the program said that the DAP client is owed
    owed: &'a RefCell<Vec<Report>>,
}

/// why there is a turn to use
const TAKEN: &str = "the turn is only gone while the next one is being taken";

impl Held<'_> {
    /// record what the turn found, for the DAP client and everybody waiting
    fn tell(&mut self) {
        let debuggee = self.turn.as_ref().expect(TAKEN);
        let mut state = self.view.shared.state();
        let before: Vec<u64> = state.held.iter().map(|stop| stop.stop).collect();
        state.look_at(debuggee);
        let moved = !state.held.iter().map(|stop| stop.stop).eq(before);
        if let Some(served) = state.sessions.get_mut(&self.named) {
            served.owed.reports.append(&mut self.owed.borrow_mut());
        }
        drop(state);
        // and only when something did, because this is also what a request that
        // is waiting is woken by, and two of them would keep each other awake
        if moved {
            self.view.shared.changed.notify_all();
        }
    }

    /// how long this may wait for the program with the engine held
    const fn look(&self) -> Duration {
        if self.waiting { Duration::ZERO } else { LOOK }
    }

    fn answer(
        &mut self,
        request: Request,
        reporting: &mut dyn Reporting,
    ) -> Result<Response, bpd_engine::Error> {
        let named = self.named;
        if let Request::RunScript { stop, script } = &request {
            return bpd_engine::run_script(self, named, *stop, script, reporting)
                .map(Response::Transcript);
        }
        let wanted = request.name();
        let Some(mut asking) = Asking::of(named, &request) else {
            return self
                .debuggee()
                .dispatch(Addressed::to(named, request), reporting);
        };
        loop {
            let look = self.look();
            let before = asking.answered();
            if let Some(answered) = self.debuggee().ask_aside(&mut asking, look, reporting)? {
                return Ok(answered);
            }
            if !self.between(asking.answered() == before) {
                self.debuggee().let_be(&asking);
                return Err(bpd_engine::Error::Abandoned { wanted });
            }
        }
    }

    /// whether anybody is waiting for the answer, in a session that goes on
    fn wanted(&self) -> bool {
        !self.view.over.load(Ordering::Relaxed)
            && self
                .view
                .shared
                .state()
                .sessions
                .get(&self.named)
                .is_some_and(|served| served.connections > 0 && served.lost.is_none())
    }
}

impl Driving for Held<'_> {
    fn debuggee(&mut self) -> &mut Debuggee {
        self.turn.as_mut().expect(TAKEN)
    }

    fn patience(&self) -> Option<Duration> {
        Some(self.look())
    }

    fn between(&mut self, waiting: bool) -> bool {
        self.waiting = waiting;
        if self.wanted() && (waiting || self.since.elapsed() >= TURN) {
            self.tell();
            // let go of before the next is asked for, which is what puts this
            // behind whoever is waiting
            drop(self.turn.take());
            if waiting {
                // what is waited for can be read by somebody else's look, which
                // says so. a change that lands before this sleeps is found a
                // rest later
                let shared = &self.view.shared;
                drop(
                    shared
                        .changed
                        .wait_timeout(shared.state(), REST)
                        .expect(SHARED),
                );
            }
            self.turn = Some(self.view.debuggee.take());
            self.since = Instant::now();
        }
        self.wanted()
    }
}

impl View {
    /// make one request of the engine for `named`, and record what it did
    ///
    /// beside the answer is what `named` held as it was made, in the same turn,
    /// which is what a wait for what the request brings about looks past
    fn ask(
        &self,
        named: SessionId,
        request: Request,
        reporting: &mut dyn Reporting,
    ) -> Result<(Response, BTreeSet<u64>), Failed> {
        let debuggee = self.debuggee.take();
        self.shared.state().serving(named)?;

        let stop = request.stop();
        let writes = matches!(
            request,
            Request::SetVariable { .. } | Request::Evaluate { .. } | Request::RunScript { .. }
        );
        let before = debuggee.held();
        // the script's thread, wherever the script leaves it
        let thread = before
            .iter()
            .find(|held| held.session == named && Some(held.stop) == stop)
            .map(|held| held.thread);
        let scripted = matches!(request, Request::RunScript { .. });

        let owed = RefCell::new(Vec::new());
        let mut turn = Held {
            view: self,
            named,
            turn: Some(debuggee),
            since: Instant::now(),
            waiting: false,
            owed: &owed,
        };
        let answered = turn.answer(
            request,
            &mut Both {
                reader: reporting,
                other: |report| owed.borrow_mut().push(report),
            },
        );

        turn.tell();
        let held = turn.debuggee().held();
        let mut state = self.shared.state();
        if let Some(served) = state.sessions.get_mut(&named)
            && let Ok(answered) = &answered
        {
            served.owed.rebound.extend_from_slice(match answered {
                Response::Transcript(ran) => &ran.rebound,
                Response::Replaced(replaced) => &replaced.rebound,
                _ => &[],
            });
            if let Some(stop) = stop.filter(|stop| of(&held, named).contains(stop)) {
                served.owed.elsewhere.extend(match answered {
                    Response::Jumped(jumped) => Some(Elsewhere::Jumped {
                        stop,
                        jumped: jumped.clone(),
                    }),
                    Response::Restarted(restarted) => Some(Elsewhere::Restarted {
                        stop,
                        restarted: restarted.clone(),
                    }),
                    Response::WorldStopped(stopped) => Some(Elsewhere::WorldStopped {
                        stop,
                        stopped: stopped.clone(),
                    }),
                    _ if writes => Some(Elsewhere::Wrote { stop }),
                    _ => None,
                });
            }
            if scripted {
                // the transcript is where the agent reads of it
                served.returned.extend(
                    held.iter()
                        .filter(|held| held.session == named && Some(held.thread) == thread)
                        .map(|held| held.stop),
                );
            }
        }
        drop(state);
        drop(turn);
        self.shared.changed.notify_all();

        match answered {
            Err(bpd_engine::Error::Abandoned { .. }) => Err(over(named)),
            answered => Ok((answered?, of(&before, named))),
        }
    }

    /// wait for the DAP adapter to find something `seen` does not hold
    fn watch(
        &self,
        named: SessionId,
        seen: Option<BTreeSet<u64>>,
        deadline: Option<Duration>,
    ) -> Result<Running, Failed> {
        let began = Instant::now();
        let mut state = self.shared.state();
        let served = state.serving(named)?;
        let seen = seen.unwrap_or_else(|| served.returned.clone());
        // the looks there had been when the deadline passed
        let mut looks = None;
        let finishings = served.finishings_returned;

        loop {
            let waited = began.elapsed();
            let late = deadline.is_some_and(|deadline| waited >= deadline);
            let last = deadline.is_some_and(|deadline| waited >= deadline + GRACE);
            let new: Vec<Stop> = state
                .held
                .iter()
                .filter(|stop| stop.session == named && !seen.contains(&stop.stop))
                .cloned()
                .collect();
            let served = state
                .sessions
                .get_mut(&named)
                .expect("a session a DAP client took up is never forgotten");

            // when nothing will be said of it in time, a stop the client has
            // not been told of yet is a stop all the same
            let found = new.into_iter().find(|stop| {
                last || served
                    .announced
                    .as_ref()
                    .is_some_and(|announced| announced.contains(&stop.stop))
            });
            if let Some(stop) = found {
                served.returned.insert(stop.stop);
                // the bindings a file changed are the DAP client's to be told:
                // it holds the set they are of, and an agent here has no
                // breakpoint of its own for one to be about
                return Ok(Running::Stopped {
                    stop,
                    rebound: Vec::new(),
                });
            }
            match served.ended {
                Some(Ended::Exited { status, output }) => {
                    return Ok(Running::Exited {
                        status,
                        rebound: Vec::new(),
                        output,
                    });
                }
                Some(Ended::Unread) => {
                    return Ok(Running::Ended {
                        rebound: Vec::new(),
                    });
                }
                None => {}
            }
            if let Some(lost) = &served.lost {
                return Err(lost.clone().into());
            }
            if served.finishings > finishings {
                served.finishings_returned = served.finishings;
                return Ok(Running::Finishing {
                    threads: served.finishing.clone(),
                    rebound: Vec::new(),
                });
            }
            // one answer for the two, because the DAP client of the session
            // going is what ends every connection beside it, and which of the
            // two is seen first is a race
            if self.over.load(Ordering::Relaxed) || served.connections == 0 {
                return Err(over(named));
            }
            if late {
                if served.looks > *looks.get_or_insert(served.looks) {
                    return Ok(Running::StillRunning {
                        waited,
                        rebound: Vec::new(),
                    });
                }
                if last {
                    return Err(format!(
                        "the deadline passed and bpd cannot say what the program is doing: \
                         the DAP adapter, which is what reads it, has not looked since. \
                         an expression the IDE is evaluating holds it up for as long as \
                         it runs. {named} is otherwise as it was, and `wait` asks again"
                    )
                    .into());
                }
            }
            state = self
                .shared
                .changed
                .wait_timeout(state, LOOK_UP)
                .expect(SHARED)
                .0;
        }
    }
}

/// why a call has nothing more to wait for
fn over(session: SessionId) -> Failed {
    format!(
        "this call is over: the client that made it hung up, or the DAP client on \
         {session} has gone and nothing is reading what its program does"
    )
    .into()
}

/// the stops of `held` that are `session`'s
fn of(held: &[Stop], session: SessionId) -> BTreeSet<u64> {
    held.iter()
        .filter(|stop| stop.session == session)
        .map(|stop| stop.stop)
        .collect()
}

/// what an MCP client is told when it asks to end a session that is not its own
const NOT_OURS_TO_END: &str = "the session is the DAP client's that opened it, and ends when that \
                               client ends it";

impl bpd_mcp::Session for View {
    fn dispatch(
        &mut self,
        asked: Addressed,
        reporting: &mut dyn Reporting,
    ) -> Result<Response, Failed> {
        let Addressed { session, request } = asked;
        let named = session
            .ok_or("a request on a joined connection names its session, and this one named none")?;
        // for the wait right after a step or a pause and no other
        let before = self.before.take();
        match request {
            Request::Wait { deadline } => {
                let seen = before
                    .filter(|(of, _)| *of == named)
                    .map(|(_, before)| before);
                Ok(Response::Ran(self.watch(named, seen, deadline)?))
            }
            // the resume and the wait are two here, because the wait is not
            // the engine's
            Request::Run { deadline } => {
                let held = of(&bpd_mcp::Session::held(self), named);
                let before = match self.ask(named, Request::Resume { which: Which::All }, reporting)
                {
                    Ok((_, before)) => before,
                    // a program that ended under the resume is one the wait
                    // reports the end of, as the engine's own `Run` does
                    Err(error)
                        if matches!(
                            error.downcast_ref(),
                            Some(bpd_engine::Error::AgentGone { .. })
                        ) =>
                    {
                        held
                    }
                    Err(error) => return Err(error),
                };
                Ok(Response::Ran(self.watch(named, Some(before), deadline)?))
            }
            request => {
                let moves = matches!(request, Request::Step { .. } | Request::Pause);
                let (answered, before) = self.ask(named, request, reporting)?;
                self.before = moves.then_some((named, before));
                Ok(answered)
            }
        }
    }

    fn held(&self) -> Vec<Stop> {
        self.debuggee.take().held()
    }

    fn sessions(&self) -> Vec<Joined> {
        self.debuggee.take().joined()
    }

    fn reachable(&self, session: SessionId) -> Result<(), Failed> {
        let until = Instant::now() + SETTING_UP;
        let mut state = self.shared.state();
        loop {
            let Err(refused) = state.serving(session) else {
                return Ok(());
            };
            // a client that has gone is not one that is still setting up
            let gone = state
                .sessions
                .get(&session)
                .is_some_and(|served| served.connections == 0);
            let left = until.saturating_duration_since(Instant::now());
            if gone || left.is_zero() || self.over.load(Ordering::Relaxed) {
                return Err(refused);
            }
            state = self
                .shared
                .changed
                .wait_timeout(state, left.min(LOOK_UP))
                .expect(SHARED)
                .0;
        }
    }

    fn ended(&self, session: Option<SessionId>) -> Option<Exit> {
        self.debuggee.take().exit_of(session)
    }

    fn terminate(&mut self, _: Option<SessionId>) -> Result<(), Failed> {
        Err(NOT_OURS_TO_END.into())
    }

    fn ask_to_end(&mut self, _: Option<SessionId>) -> Result<(), Failed> {
        Err(NOT_OURS_TO_END.into())
    }
}
