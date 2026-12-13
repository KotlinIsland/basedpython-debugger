//! `bpd attach` — attach to a python process that is already running, say
//! where every thread of it is, and give it back
//!
//! the attach itself is PEP 768, spoken by `bpd_engine::attach`, and needs the
//! target to run cpython 3.14 or newer. what this command does with the session
//! is the one thing a command line can do with a program it did not start and
//! must not stop: sample every thread twice, report where each one was and
//! whether it moved, and detach. the program runs throughout, and carries on
//! afterwards exactly as it was
//!
//! a session that stays — breakpoints, stepping, evaluation — is what `bpd dap`
//! and `bpd mcp` attach for, through the same engine call

use std::process::ExitCode;

use bpd_core::{LogRecord, Reporting, SessionId, Spawn, Threads};

use crate::report_error;

/// `bpd attach` arguments
#[derive(Debug, clap::Args)]
pub(crate) struct Args {
    /// the process to attach to
    pid: u32,
}

pub(crate) fn run(args: &Args) -> ExitCode {
    let mut debuggee = match bpd_engine::attach::attach(args.pid) {
        Ok(debuggee) => debuggee,
        Err(error) => {
            report_error(&error);
            return ExitCode::FAILURE;
        }
    };
    println!("attached to pid {}", args.pid);

    let sampled = debuggee.threads(Threads::SETTLE);
    // given back whatever the sample said: a program bpd attached to is left
    // the way it was found on every path out of here
    let detached = debuggee.detach(&mut Told);

    let mut failed = false;
    match sampled {
        Ok(threads) => {
            for thread in &threads.threads {
                let at = thread
                    .at
                    .as_ref()
                    .map_or_else(|| "no python frame".to_owned(), ToString::to_string);
                println!(
                    "thread {}: {at} ({}, sampled {}ms apart)",
                    thread.thread,
                    thread.progress,
                    threads.settle.as_millis()
                );
            }
        }
        Err(error) => {
            report_error(&error);
            failed = true;
        }
    }
    match detached {
        Ok(()) => println!("detached, and pid {} is running", args.pid),
        Err(error) => {
            report_error(&error);
            failed = true;
        }
    }
    if failed {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

/// what the program says while bpd is in it, on bpd's own stderr
///
/// this command sets no breakpoint and debugs no child, so the only things
/// that can arrive are a pause's acknowledgement — and no pause is asked for —
/// and a child the program started, which is said rather than dropped
struct Told;

impl Reporting for Told {
    fn logged(&mut self, record: LogRecord) {
        unreachable!("`bpd attach` sets no logpoint, and the program logged {record:?}")
    }

    fn pausing(&mut self, running: Vec<u64>) {
        unreachable!("`bpd attach` asks for no pause, and one was armed over {running:?}")
    }

    fn spawned(&mut self, child: Spawn) {
        eprintln!("bpd: while attached, the program started {child}");
    }

    fn blind_to(&mut self, blindspot: bpd_core::Blindspot) {
        eprintln!("bpd: {blindspot}");
    }

    fn attached(&mut self, session: SessionId) {
        unreachable!("`bpd attach` debugs no child, and {session} joined")
    }

    fn recomposed(&mut self, recomposed: bpd_core::recompose::Recomposed) {
        unreachable!("`bpd attach` watches no ui, and was sent {recomposed:?}")
    }

    fn missed(&mut self, missed: bpd_core::Missed) {
        unreachable!("`bpd attach` sets no catchpoint, and the agent said: {missed}")
    }

    fn unheld(&mut self, unheld: bpd_core::Unheld) {
        unreachable!("`bpd attach` sets no data breakpoint, and the agent said: {unheld}")
    }
}
