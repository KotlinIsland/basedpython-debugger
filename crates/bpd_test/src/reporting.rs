//! [`Reporting`] sinks for tests that drive a debuggee
//!
//! a running program says several kinds of thing that answer nothing — every
//! one of them is a `bpd_core::Told`, and a logpoint's record, a pause's
//! acknowledgement and a child process it started are three. a test that sets no
//! logpoint, arms no pause and starts no child should say so rather than quietly
//! absorb one, because a fact about the program arriving where nobody looks is
//! how a test passes while proving something else

use bpd_core::{
    Blindspot, LogRecord, Recomposed, Reporting, SessionId, Spawn, TraceRecord, Unheld,
};

/// a sink nothing is supposed to reach, which panics naming what did
///
/// this is what most tests want. a program that logs, pauses or starts a child
/// in a test that expected none of those has done something the test is not
/// about, and the failure says which
pub struct Unreported;

impl Reporting for Unreported {
    fn logged(&mut self, record: LogRecord) {
        panic!("no logpoint was set, and the agent sent {record:?}")
    }

    fn pausing(&mut self, running: Vec<u64>) {
        panic!("no pause was armed, and the agent acknowledged one naming {running:?}")
    }

    fn spawned(&mut self, child: Spawn) {
        panic!("this program was not expected to start a child, and it started {child}")
    }

    fn blind_to(&mut self, blindspot: Blindspot) {
        panic!("this interpreter announced a blind spot nothing here is about: {blindspot}")
    }

    fn attached(&mut self, session: SessionId) {
        panic!("nothing here debugs a forked child, and {session} joined this debuggee")
    }

    fn recomposed(&mut self, recomposed: Recomposed) {
        panic!("nothing here watches the ui recompose, and the agent sent {recomposed:?}")
    }

    fn missed(&mut self, missed: bpd_core::Missed) {
        panic!("no catchpoint here was expected to miss an event, and the agent said: {missed}")
    }

    fn unheld(&mut self, unheld: Unheld) {
        panic!("nothing here expected a write that held no thread, and the agent said: {unheld}")
    }
}

/// a sink that keeps every trace record the ui runtime wrote, for a test about
/// watching it
///
/// the mirror of [`Logs`]. a logpoint reaching one is a test that set a
/// breakpoint it did not mean to, and so is anything else
#[derive(Debug, Default)]
pub struct Recompositions {
    /// every record, in the order it arrived
    pub records: Vec<TraceRecord>,
    /// how many records the agent dropped unsent, in total — the sum of every
    /// `dropped_before`
    ///
    /// kept apart from the records so a test can say the stream was whole,
    /// which is a claim about this number and not about the list
    pub dropped: u64,
}

impl Reporting for Recompositions {
    fn logged(&mut self, record: LogRecord) {
        panic!("no logpoint was set, and the agent sent {record:?}")
    }

    fn pausing(&mut self, running: Vec<u64>) {
        panic!("no pause was armed, and the agent acknowledged one naming {running:?}")
    }

    fn spawned(&mut self, child: Spawn) {
        panic!("this program was not expected to start a child, and it started {child}")
    }

    fn blind_to(&mut self, blindspot: Blindspot) {
        panic!("this interpreter announced a blind spot nothing here is about: {blindspot}")
    }

    fn attached(&mut self, session: SessionId) {
        panic!("nothing here debugs a forked child, and {session} joined this debuggee")
    }

    fn recomposed(&mut self, recomposed: Recomposed) {
        self.dropped += recomposed.dropped_before;
        self.records.push(recomposed.record);
    }

    fn missed(&mut self, missed: bpd_core::Missed) {
        panic!("no catchpoint here was expected to miss an event, and the agent said: {missed}")
    }

    fn unheld(&mut self, unheld: Unheld) {
        panic!("nothing here expected a write that held no thread, and the agent said: {unheld}")
    }
}

/// a sink that keeps every log record, for a test about logpoints
///
/// it keeps all of them, so it is for a logpoint that fires a countable number
/// of times. a test about a logpoint on a hot line needs a sink of its own
#[derive(Debug, Default)]
pub struct Logs {
    /// every record, in the order it arrived
    pub records: Vec<LogRecord>,
}

impl Reporting for Logs {
    fn logged(&mut self, record: LogRecord) {
        self.records.push(record);
    }

    fn pausing(&mut self, running: Vec<u64>) {
        panic!("no pause was armed, and the agent acknowledged one naming {running:?}")
    }

    fn spawned(&mut self, child: Spawn) {
        panic!("this program was not expected to start a child, and it started {child}")
    }

    fn blind_to(&mut self, blindspot: Blindspot) {
        panic!("this interpreter announced a blind spot nothing here is about: {blindspot}")
    }

    fn attached(&mut self, session: SessionId) {
        panic!("nothing here debugs a forked child, and {session} joined this debuggee")
    }

    fn recomposed(&mut self, recomposed: Recomposed) {
        panic!("nothing here watches the ui recompose, and the agent sent {recomposed:?}")
    }

    fn missed(&mut self, missed: bpd_core::Missed) {
        panic!("no catchpoint here was expected to miss an event, and the agent said: {missed}")
    }

    fn unheld(&mut self, unheld: Unheld) {
        panic!("nothing here expected a write that held no thread, and the agent said: {unheld}")
    }
}

/// a sink for a test in which a **second session** joins the debuggee
///
/// a debugged fork opens a connection of its own, and the engine says so as it
/// happens. it is the one report that must not be absorbed: the session that
/// joined is **held**, so a test that ignored it would be a test leaving a
/// stopped process behind
#[derive(Debug, Default)]
pub struct Joining {
    /// every session that joined, in the order they arrived
    pub joined: Vec<SessionId>,
}

impl Reporting for Joining {
    fn logged(&mut self, record: LogRecord) {
        panic!("no logpoint was set, and the agent sent {record:?}")
    }

    fn pausing(&mut self, running: Vec<u64>) {
        panic!("no pause was armed, and the agent acknowledged one naming {running:?}")
    }

    fn spawned(&mut self, child: Spawn) {
        panic!("this program was not expected to start a child, and it started {child}")
    }

    fn blind_to(&mut self, blindspot: Blindspot) {
        panic!("this interpreter announced a blind spot nothing here is about: {blindspot}")
    }

    fn attached(&mut self, session: SessionId) {
        self.joined.push(session);
    }

    fn recomposed(&mut self, recomposed: Recomposed) {
        panic!("nothing here watches the ui recompose, and the agent sent {recomposed:?}")
    }

    fn missed(&mut self, missed: bpd_core::Missed) {
        panic!("no catchpoint here was expected to miss an event, and the agent said: {missed}")
    }

    fn unheld(&mut self, unheld: Unheld) {
        panic!("nothing here expected a write that held no thread, and the agent said: {unheld}")
    }
}

/// a sink that keeps every child the program started
///
/// the mirror of [`Logs`], for a test about spawning. a logpoint reaching one
/// is a test that set a breakpoint it did not mean to
#[derive(Debug, Default)]
pub struct Children {
    /// every child, in the order it was reported
    pub started: Vec<Spawn>,
    /// every way of starting one this interpreter does not let bpd see
    ///
    /// a test that asserts on `started` has to be able to tell "no child" from
    /// "no child bpd can see", or it is a test that passes on a blind spot
    pub unseen: Vec<Blindspot>,
    /// every session that joined the debuggee, in the order they arrived
    ///
    /// a debugged fork is one. it is **held** when it arrives, so a test that
    /// ignored these would be a test that left a stopped process behind
    pub joined: Vec<SessionId>,
}

impl Reporting for Children {
    fn logged(&mut self, record: LogRecord) {
        panic!("no logpoint was set, and the agent sent {record:?}")
    }

    fn pausing(&mut self, running: Vec<u64>) {
        panic!("no pause was armed, and the agent acknowledged one naming {running:?}")
    }

    fn spawned(&mut self, child: Spawn) {
        self.started.push(child);
    }

    fn blind_to(&mut self, blindspot: Blindspot) {
        self.unseen.push(blindspot);
    }

    /// a debugged fork opened a session of its own
    ///
    /// kept beside the children rather than a panic: `Children` is the sink for
    /// a test about a program that starts them, and one that forks under
    /// `debug_children` produces both — the report of the fork, and the session
    /// the child then opened
    fn attached(&mut self, session: SessionId) {
        self.joined.push(session);
    }

    fn recomposed(&mut self, recomposed: Recomposed) {
        panic!("nothing here watches the ui recompose, and the agent sent {recomposed:?}")
    }

    fn missed(&mut self, missed: bpd_core::Missed) {
        panic!("no catchpoint here was expected to miss an event, and the agent said: {missed}")
    }

    fn unheld(&mut self, unheld: Unheld) {
        panic!("nothing here expected a write that held no thread, and the agent said: {unheld}")
    }
}

/// a sink for a test about catchpoints: what they logged, and every event one
/// named that bpd did not stop for
///
/// the two are kept apart because they are opposite claims — a record says a
/// catchpoint decided, and a miss says none could — and a test that read one
/// as the other would pass on the wrong one
#[derive(Debug, Default)]
pub struct Catches {
    /// every log record, in the order it arrived
    pub logged: Vec<LogRecord>,
    /// every catch the agent said it did not stop for
    pub missed: Vec<bpd_core::Missed>,
}

impl Reporting for Catches {
    fn logged(&mut self, record: LogRecord) {
        self.logged.push(record);
    }

    fn pausing(&mut self, running: Vec<u64>) {
        panic!("no pause was armed, and the agent acknowledged one naming {running:?}")
    }

    fn spawned(&mut self, child: Spawn) {
        panic!("this program was not expected to start a child, and it started {child}")
    }

    fn blind_to(&mut self, blindspot: Blindspot) {
        panic!("this interpreter announced a blind spot nothing here is about: {blindspot}")
    }

    fn attached(&mut self, session: SessionId) {
        panic!("nothing here debugs a forked child, and {session} joined this debuggee")
    }

    fn recomposed(&mut self, recomposed: Recomposed) {
        panic!("nothing here watches the ui recompose, and the agent sent {recomposed:?}")
    }

    fn missed(&mut self, missed: bpd_core::Missed) {
        self.missed.push(missed);
    }

    fn unheld(&mut self, unheld: Unheld) {
        panic!("nothing here expected a write that held no thread, and the agent said: {unheld}")
    }
}

/// a sink that keeps every write of a watched place that held no thread, for a
/// test about data breakpoints
///
/// the mirror of [`Logs`]. a logpoint reaching one is a test that set a
/// breakpoint it did not mean to, and so is anything else
#[derive(Debug, Default)]
pub struct Unhelds {
    /// every one, in the order it arrived
    pub writes: Vec<Unheld>,
}

impl Reporting for Unhelds {
    fn logged(&mut self, record: LogRecord) {
        panic!("no logpoint was set, and the agent sent {record:?}")
    }

    fn pausing(&mut self, running: Vec<u64>) {
        panic!("no pause was armed, and the agent acknowledged one naming {running:?}")
    }

    fn spawned(&mut self, child: Spawn) {
        panic!("this program was not expected to start a child, and it started {child}")
    }

    fn blind_to(&mut self, blindspot: Blindspot) {
        panic!("this interpreter announced a blind spot nothing here is about: {blindspot}")
    }

    fn attached(&mut self, session: SessionId) {
        panic!("nothing here debugs a forked child, and {session} joined this debuggee")
    }

    fn recomposed(&mut self, recomposed: Recomposed) {
        panic!("nothing here watches the ui recompose, and the agent sent {recomposed:?}")
    }

    fn missed(&mut self, missed: bpd_core::Missed) {
        panic!("no catchpoint here was expected to miss an event, and the agent said: {missed}")
    }

    fn unheld(&mut self, unheld: Unheld) {
        self.writes.push(unheld);
    }
}
