//! what a stop is
//!
//! a stop is one thread reporting where it is and then not returning from the
//! callback until the engine says to. while it is stopped the engine can change
//! the breakpoint set, which is answered in place and does not end the stop
//!
//! ## the thread it holds, and the ones it does not
//!
//! a stop holds **one thread**. every other thread in the process keeps
//! running, which is what gdb calls non-stop mode and DAP exposes as
//! `supportsSingleThreadExecutionRequests`. it is the default because a live
//! program should go on living while one of its handlers is inspected
//!
//! **the GIL is released for the whole of a stop.** it would otherwise be the
//! thing deciding the threading behaviour: a gil-enabled build would freeze the
//! process by accident and a free-threaded one would not, and "threads keep
//! running, except on the interpreter most people have" is a capability ladder.
//! so the thread that is held gives the GIL back and takes it again only to
//! answer something
//!
//! the honest consequences are written down rather than discovered:
//!
//! - the held thread's **stack** is stable. it is inside a callback and cannot
//!   return, so nothing tears its frames down underneath an inspection
//! - everything the frames point at is a **sample**. every answer says which
//!   mode it was taken in
//! - **the held thread still holds its locks.** stopping inside `with lock:`
//!   blocks every thread that wants it, and that is the model's real cost. what
//!   is knowable is reported on the stop itself, and the rest is visible through
//!   [`crate::threads`]
//! - stop-the-world is available explicitly, in [`crate::world`]

use std::time::Duration;

use bpd_core::{LogRecord, StopReason};
use bpd_protocol::message::{FromAgent, FromEngine};
use pyo3::prelude::*;

use crate::{
    armed, attach, breakpoints, conditions, events, exceptions, frames, pause, replace, restarts,
    sources, steps, stops, templates, threads, watches, world,
};

/// tell the engine what a logpoint had to say, and carry straight on
///
/// the control connection is taken for the write and released. nothing is read
/// back, so a logpoint on a line executed a million times costs a million
/// writes and **no** round trips — which is the whole reason the message is
/// formatted in here rather than by asking the engine to evaluate something
pub(crate) fn log(record: LogRecord) {
    attach::send(&FromAgent::Logged { record });
}

/// whether every line the program runs is wanted, whichever code it is in
///
/// what arms `LINE` for the whole program, and so what keeps every location
/// from being forgotten while it is: a line one thread has no use for is one
/// another thread is to be caught at, or one the trail has to have. the same
/// goes for a `PY_START`, because cpython reports the line a frame starts on
/// only while that is instrumented — see [`breakpoints::local`]
pub(crate) fn every_line_wanted() -> bool {
    world::parking() || pause::pausing() || crate::trail::recording()
}

/// put the global instrumentation back to what the session currently needs
///
/// `set_events` replaces the whole mask, so everything that can be armed
/// globally is decided here, together. anything that changes one of them comes
/// through this rather than setting its own bit and disarming the rest
///
/// what wants what:
///
/// - `PY_START` discovers code objects, for the **whole session**, and is how a
///   step in catches the frame it enters. discovery is what binds a breakpoint
///   in a module imported later, and it is also how the code of a file is found
///   to replace — which is wanted with nothing set at all: run, pause, edit,
///   reload. it was once armed only while a breakpoint was set, and a module
///   imported with nothing set was then refused a reload as one the interpreter
///   had compiled nothing from, while its functions were running. what it costs
///   is one native call per code object, the first time that one runs —
///   `docs/development/overhead.md` has the number
/// - `LINE` catches a running thread, for stopping the world and for a pause
/// - `PY_UNWIND` is how a step sees its frame left by an exception, and how an
///   exception leaving the outermost frame is found. it **cannot** be a local
///   event — `set_local_events` refuses it — so a step pays for it process wide
/// - `PY_RESUME` and `PY_THROW` are the other two ways a frame is entered, which
///   a step in follows, and where code that uses a watched attribute is found —
///   see [`crate::attributes`]
/// - `RAISE` is the exception breakpoint, and cannot be local either. a restart
///   entering its fresh frame wants it too: the caller raising on its line is
///   the restart ending
/// - `INSTRUCTION` is a data breakpoint's, on a free-threaded build only and
///   only while one is set: there a write's landing cannot be armed in the
///   callback that saw it, so every instruction is armed ahead of it — see
///   [`watches`]
pub(crate) fn refresh_events(python: Python<'_>) -> PyResult<()> {
    let following = armed::armed_anywhere();
    let entering = armed::entering_anywhere();
    events::watch_globally(
        python,
        events::Global {
            py_start: true,
            line: every_line_wanted(),
            py_unwind: following
                || exceptions::uncaught_armed()
                || watches::wants_exits()
                || crate::unwinds::wants_exits(),
            // and the code a watched attribute is used in is looked at as a
            // frame of it is entered
            py_throw: entering || crate::attributes::armed(),
            py_resume: entering || crate::attributes::armed(),
            instruction: watches::wants_every_instruction(),
            // and a restart's caller re-executing its line, which raising
            // ends — see `restarts::raised`
            raised: exceptions::raised_armed() || entering,
        },
    )
}

/// put one code object's instrumentation back to what the session needs
///
/// `set_local_events` replaces a code object's whole mask the way `set_events`
/// replaces the program's, and two things want events on one: a breakpoint
/// bound into it, and a step being made in it. arming either on its own would
/// silently disarm the other — a step through a function that holds a
/// breakpoint would turn the breakpoint off
pub(crate) fn refresh_code(python: Python<'_>, code: &Bound<'_, PyAny>) -> PyResult<()> {
    let address = code.as_ptr() as usize;
    events::watch_locally(
        python,
        code,
        breakpoints::local(address)
            | armed::local(address)
            | templates::local(address)
            | crate::tasks::local(address)
            | watches::local(address)
            | crate::attributes::local(address)
            | crate::unwinds::local(address),
    )
}

/// answer one request from the engine, on the thread that is held
///
/// lifted out of [`stop`] because the list only ever grows: every capability
/// the agent gains is one more arm, and the loop that holds a thread is not the
/// place to read them
fn answer(
    python: Python<'_>,
    stopped: &mut frames::Stopped<'_>,
    ticket: &stops::Ticket,
    thread: u64,
    request: FromEngine,
    reply: &dyn Fn(FromAgent),
) -> PyResult<Answered> {
    match request {
        FromEngine::Stack { top, .. } => {
            let answer = stopped.stack(top)?;
            reply(answer);
        }
        FromEngine::Variables {
            frame,
            scope,
            detail,
            selection,
        } => {
            let answer = stopped.variables(frame, scope, detail, &selection)?;
            reply(answer);
        }
        FromEngine::Retainers { frame, expression } => {
            reply(stopped.retainers(frame, &expression)?);
        }
        FromEngine::Facts {
            frame,
            names,
            limit,
        } => reply(stopped.facts(frame, names, limit)?),
        FromEngine::TemplateContext { frame, detail } => {
            reply(stopped.template_context(frame, detail)?);
        }
        FromEngine::Source { frame, around } => {
            let answer = stopped.source(frame, around)?;
            reply(answer);
        }
        FromEngine::Evaluate {
            frame,
            expression,
            detail,
            statements,
        } => {
            let answer = stopped.evaluate(frame, &expression, detail, statements)?;
            reply(answer);
        }
        FromEngine::SetVariable {
            frame,
            scope,
            name,
            value,
            detail,
        } => {
            let answer = stopped.set_variable(frame, scope, &name, &value, detail)?;
            reply(answer);
        }
        FromEngine::SetNextStatement { frame, line } => {
            let answer = stopped.set_next_statement(frame, line)?;
            reply(answer);
        }
        FromEngine::RestartFrame { frame, again } => {
            return restarting(python, stopped, ticket, thread, frame, again);
        }
        FromEngine::StepInTargets { frame } => {
            let answer = stopped.step_in_targets(frame)?;
            reply(answer);
        }
        FromEngine::DataBreakpointInfo { frame, target } => {
            let answer = stopped.data_breakpoint_info(frame, target)?;
            reply(answer);
        }
        FromEngine::StopTheWorld { settle_ms, .. } => {
            let answer = stop_the_world(python, thread, ticket.stop, settle_ms)?;
            reply(answer);
        }
        // a held thread is attached and already here, so it answers these
        // itself rather than handing them to [`crate::unheld`]'s thread. what
        // it runs is the same function that thread runs — a second
        // implementation is how a breakpoint comes to bind differently
        // depending on whether the program happened to be stopped
        request if request.about_the_process().is_some() => {
            about_the_process(python, request)?;
        }
        // the router only ever sends what a held thread can answer, so
        // anything else is a bug in the routing rather than in the engine
        other => unreachable!("a held thread was handed {other:?} to answer"),
    }

    Ok(Answered::StayHeld)
}

/// answer one request that is about the process rather than about a thread
///
/// which requests those are is
/// [`bpd_protocol::message::FromEngine::about_the_process`]'s to say, in the
/// one place both the engine and the agent read it from. none of them touches a
/// frame, which is what lets [`crate::unheld`] run this on a thread of the
/// agent's own while the program is running and nothing is held
pub(crate) fn about_the_process(python: Python<'_>, request: FromEngine) -> PyResult<()> {
    match request {
        FromEngine::SetBreakpoints { breakpoints } => {
            let resolved = breakpoints::apply(python, breakpoints)?;
            attach::send(&FromAgent::BreakpointsResolved { resolved });
        }
        FromEngine::MapSources { files, by_code } => {
            crate::libraries::by_code(&by_code);
            let files = sources::install(files);
            attach::send(&FromAgent::SourcesMapped { files });
        }
        FromEngine::SetExceptionBreakpoints {
            raised,
            uncaught,
            classes,
        } => {
            // a rule that ignores library files asks which code is a library's
            // at a raise, and the directories are read here, on a held thread,
            // rather than inside the callback that asks
            if classes.iter().any(|rule| !rule.libraries) {
                crate::libraries::prepare(python)?;
            }
            // looked up before anything is armed, so a name that cannot be
            // looked up refuses the request with the old rules still in place
            // rather than answering an error for rules that did take
            let found = classes
                .iter()
                .map(|rule| Ok((rule.name.clone(), exceptions::found(python, &rule.name)?)))
                .collect::<PyResult<std::collections::HashMap<_, _>>>()?;
            exceptions::watch(raised, uncaught, classes);
            refresh_events(python)?;
            let classes = exceptions::classes()
                .into_iter()
                .map(|rule| bpd_core::ArmedClass {
                    found: found
                        .get(&rule.name)
                        .expect("every rule armed was one of this request's, each looked up above")
                        .clone(),
                    rule,
                })
                .collect();
            attach::send(&FromAgent::ExceptionBreakpointsSet {
                raised,
                uncaught,
                classes,
            });
        }
        FromEngine::SetCatchpoints { catchpoints } => {
            let resolved = crate::catches::set(python, catchpoints);
            attach::send(&FromAgent::CatchpointsSet { resolved });
        }
        FromEngine::DebugChildren { on } => debug_children(python, on)?,
        FromEngine::Record { on, depth } => {
            let (held, dropped) = crate::trail::record(python, on, depth)?;
            // the instrumentation follows the mode: recording arms `LINE` for
            // the whole program, and stopping takes it off again
            refresh_events(python)?;
            // a line or a start the interpreter was told to forget before now
            // is one the trail would leave out, and arming `LINE` globally does
            // not undo that
            if on {
                events::restart(python)?;
            }
            attach::send(&FromAgent::Recording { on, held, dropped });
        }
        FromEngine::Trail => {
            attach::send(&FromAgent::Trailed {
                trail: crate::trail::taken(python)?,
            });
        }
        FromEngine::Recompositions => attach::send(&crate::ui_trace::read(python)?),
        FromEngine::WatchRecompositions { on } => {
            attach::send(&crate::ui_trace::watch(on)?);
        }
        FromEngine::JustMyCode { on } => {
            let set = crate::libraries::set(python, on)?;
            // a step decides at events it is already armed for, and a raise is
            // armed whatever this says, so nothing needs re-arming
            attach::send(&FromAgent::JustMyCode(set));
        }
        // the source map and the breakpoint set travel **on** this request when
        // a basedpython build was staged again, rather than arriving as two of
        // their own. the order between them and the code is the debugger's, and
        // it only holds inside one message: the interpreter is attached for the
        // whole of one and no longer, so a sequence of three would leave
        // windows in which another thread reports a location through the wrong
        // table
        FromEngine::ReplaceCode {
            files,
            even_under_a_live_frame,
            remap,
        } => {
            let replaced = replace::replace(python, &files, even_under_a_live_frame, remap)?;
            attach::send(&FromAgent::Replaced { replaced });
        }
        FromEngine::Threads { settle_ms } => {
            let answer = threads::census(python, Duration::from_millis(settle_ms.into()))?;
            attach::send(&answer);
        }
        FromEngine::SetDataBreakpoints { breakpoints } => {
            let resolved = watches::apply(python, breakpoints)?;
            attach::send(&FromAgent::DataBreakpointsResolved { resolved });
        }
        // the caller asked [`FromEngine::about_the_process`] first, and that is
        // the list this match is the other half of
        other => unreachable!("{other:?} is not a request about the process"),
    }

    Ok(())
}

/// what answering a request left the held thread to do
///
/// one request can end the stop that answered it. a restart has to make the
/// caller **run** for there to be a fresh frame, so the thread is let go with
/// the restart armed on it — every other request is answered in place
#[derive(Debug)]
enum Answered {
    /// the stop goes on
    StayHeld,
    /// the stop is over and this thread is finishing a restart
    Restarting,
}

/// arrange a restart, and say whether the thread is to be let go to finish it
///
/// the two halves are in one place because they must not be able to disagree:
/// the answer says an arranged restart is under way, and the same branch is what
/// leaves the held-thread registry and arms the events that finish it. a build
/// where one happened without the other would either be a client waiting for a
/// stop nothing is going to produce, or a frame forced out with nothing watching
fn restarting(
    python: Python<'_>,
    stopped: &mut frames::Stopped<'_>,
    ticket: &stops::Ticket,
    thread: u64,
    frame: bpd_core::FrameId,
    again: bpd_core::Again,
) -> PyResult<Answered> {
    match stopped.restart_frame(frame, again)? {
        frames::Restart::Refused(reason) => {
            attach::send(&FromAgent::Refused { reason });
            Ok(Answered::StayHeld)
        }
        frames::Restart::Answered(restarted) => {
            attach::send(&FromAgent::Restarting { restarted });
            Ok(Answered::StayHeld)
        }
        // the frames are written and the landing is armed, so the thread has to
        // be let go: nothing between here and that may fail
        frames::Restart::Unwinding(unwinding) => {
            stops::leave(ticket.stop);
            attach::send(&FromAgent::Restarting {
                restarted: bpd_core::Restarted::Unwinding(unwinding),
            });
            Ok(Answered::Restarting)
        }
        frames::Restart::Arranged {
            restarting,
            passing,
            caller,
            call_line,
            from,
            function,
            code,
            calls,
        } => {
            // armed before the answer goes out, so that a client which reads it
            // and asks something of this session cannot find a thread that is
            // neither held nor watched for
            restarts::arm(
                python,
                thread,
                ticket.stop,
                &caller,
                call_line,
                from,
                function,
                &code,
                &calls,
                passing,
            )?;
            stops::leave(ticket.stop);
            attach::send(&FromAgent::Restarting {
                restarted: bpd_core::Restarted::Arranged(restarting),
            });
            Ok(Answered::Restarting)
        }
        frames::Restart::Retrying {
            retrying,
            passing,
            frame,
            caller,
            exception,
            line,
            function,
            code,
            leaving_now,
            calls,
        } => {
            // armed before the answer goes out, for the reason a rewind is
            restarts::arm_retry(
                python,
                thread,
                ticket.stop,
                &frame,
                &caller,
                &exception,
                &line,
                function,
                &code,
                leaving_now,
                &calls,
                passing,
            )?;
            stops::leave(ticket.stop);
            attach::send(&FromAgent::Restarting {
                restarted: bpd_core::Restarted::Retrying(retrying),
            });
            Ok(Answered::Restarting)
        }
    }
}

/// report a stop and hold this thread until the engine resumes it
///
/// on return, the interpreter's instrumentation matches whatever breakpoint set
/// the engine left behind
pub(crate) fn stop(python: Python<'_>, thread: u64, reason: StopReason) -> PyResult<()> {
    stop_taking_off(python, crate::Disarmed::nothing(), thread, reason)
}

/// whether this process's session has ended, or is being given back
pub(crate) fn is_over() -> bool {
    #[cfg(unix)]
    if crate::running::detaching() {
        return true;
    }
    attach::detached()
}

/// [`stop`], for a hold that took off a restart an earlier stop arranged
///
/// the stop carries it, because the client was told that restart was arranged
/// and this is the only place it can learn it will not happen — see
/// [`bpd_core::TakenOff`]
pub(crate) fn stop_taking_off(
    python: Python<'_>,
    taken_off: crate::Disarmed,
    thread: u64,
    reason: StopReason,
) -> PyResult<()> {
    // a session being given back holds nothing: the thread that was on its way
    // here when the detach began goes on as though nothing had stopped it
    #[cfg(unix)]
    if crate::running::detaching() {
        return Ok(());
    }
    // and a forked child nothing debugs has nobody to let it go. it is here
    // because the fork was in what decided the stop, such as a condition
    if attach::detached() {
        return Ok(());
    }
    #[cfg(unix)]
    let _held = crate::forks::Held::begin();
    // what a data breakpoint's callback left to be told is told before the
    // stop is, so that a write no thread was held for reaches the client in the
    // order the program made it rather than whenever a thread of the agent's
    // own next gets the interpreter
    watches::deliver(python);
    // everything a stop runs is bpd's, the evaluations a client asks for
    // included: an `open` evaluated at a stop is not the program opening a file
    let _ours = crate::catches::ours();
    // a record the ui runtime wrote before this stop reaches the engine before
    // the stop does: the stream's writer is waited for, with the GIL released,
    // so the rest of the program runs meanwhile. this thread is about to wait
    // for the engine either way
    python.detach(crate::stream::flush);
    // everything this thread runs until it is let go is bpd answering
    // requests — an evaluation, a `setVariable` — and what that writes is not
    // the program writing
    let _bpds = watches::bpds_own();
    let ticket = stops::enter(
        thread,
        reason,
        frames::holding(python)?,
        taken_off.into_taken_off(),
    );
    let mut stopped = frames::begin(python, ticket.stop);
    let mut stepping = None;
    let mut restarting = false;

    loop {
        // the GIL is given back for the whole of the wait. the rest of the
        // program runs while this thread is held, on every build
        let command = python.detach(|| ticket.next());
        let (request, aside) = match command {
            stops::Command::Resume => break,
            stops::Command::Step(kind, target) => {
                stepping = Some((kind, target));
                break;
            }
            stops::Command::Answer(request) => (request, false),
            stops::Command::Aside(request) => (request, true),
        };
        let reply = |answer: FromAgent| {
            // the parent answers what the parent was asked — see
            // [`stops::Ticket::of_the_parent`]
            if ticket.of_the_parent() {
                return;
            }
            if aside {
                stops::answer_aside(ticket.stop, answer);
            } else {
                attach::send(&answer);
            }
        };

        let wanted = request.wanted();
        match answer(python, &mut stopped, &ticket, thread, request, &reply) {
            Ok(Answered::StayHeld) => {}
            // the thread let itself go rather than being told to: the restart is
            // already armed on it, and there is nothing more this stop can be
            // asked
            Ok(Answered::Restarting) => {
                restarting = true;
                break;
            }
            // an error answering is handed back as one, and the stop goes on.
            // it must not leave this function: this is a monitoring callback,
            // and an exception leaving one is raised into the program at the
            // line it is stopped on — as though the program had raised it — with
            // the stop's registry entry and the world's parking left behind
            Err(error) => reply(FromAgent::Refused {
                reason: bpd_core::Refusal::CouldNotAnswer {
                    wanted: wanted.to_string(),
                    error: conditions::capture(python, &error),
                },
            }),
        }
        // what was asked forked, and this is the child. it goes on with the
        // program from the held line, as the parent will when it is let go
        if ticket.of_the_parent() {
            break;
        }
    }

    // the world goes when the last stop that asked for it does, and putting the
    // instrumentation back needs the interpreter — which the connection's
    // reader thread, where a resume arrives, does not have
    world::release(python, ticket.stop, put_events_back)?;

    // the frames go with the stop that minted their ids: a frame id names the
    // stop it belongs to, and there is nothing here for one from an older stop
    // to be answered against
    drop(stopped);
    crate::inplace::have_its_line_announced(python)?;

    // the one exception that does leave here. the program was asked to end and
    // its signal handler ran inside an evaluation of bpd's, so the exit it
    // raised was caught as what the evaluation did. it is the program's, and
    // with nothing evaluating it would have been raised at this line
    if let Some(exit) = conditions::exit_of_the_programs(python) {
        put_events_back(python)?;
        return Err(exit);
    }

    // armed while this thread is still inside the callback, so the first event
    // the program reaches after it returns is already being watched for
    if let Some((kind, target)) = stepping {
        return steps::arm(python, thread, kind, target);
    }
    // a restart armed itself before it answered, for the reason a step is armed
    // here: the events that finish it have to be on before the callback returns
    if restarting {
        return Ok(());
    }

    // whatever this stop armed that the session no longer needs comes off
    put_events_back(python)
}

/// [`refresh_events`] as a stop ends, which a child nothing debugs can be the
/// one to do
///
/// such a child gave the tool id up with the session, so there is nothing left
/// to put back and no tool to ask it of
pub(crate) fn put_events_back(python: Python<'_>) -> PyResult<()> {
    if attach::detached() {
        return Ok(());
    }
    refresh_events(python)
}

/// decide what a child of this process does, and say what is set now
///
/// **one setting reaching two mechanisms**, because there is one question a
/// user asks and two ways a child comes into being:
///
/// - a **fork** inherits memory, so it needs an atomic and nothing else. the
///   process that will fork is the one that has to hold the answer when it does
///   — a fork handler runs inside `os.fork()` and has nobody left to ask
/// - an **`exec`** is a fresh interpreter that inherits only the environment, so
///   it needs the environment written. see [`crate::children`]
///
/// they are set together and never apart. a debuggee where one was on and the
/// other off would debug half the children a program makes, and which half
/// would depend on a start method the user did not choose
///
/// answered on a held thread like everything else. the fork half is one atomic
/// store; the exec half writes `os.environ` and `sys.path`, which needs the
/// interpreter and is why this takes it
#[cfg(unix)]
fn debug_children(python: Python<'_>, on: bool) -> PyResult<()> {
    crate::children::announce(python, on)?;
    crate::forks::debug_children(on);
    attach::send(&FromAgent::DebuggingChildren { on });
    Ok(())
}

/// the same, where there is no `fork`
///
/// turning it **off** is answered rather than refused, and that is not a special
/// case: off is what this platform already does, so the answer is the truth
/// about the process. turning it on is refused, because there is nothing here
/// that could make it true and a client told it took would wait for child
/// sessions that cannot arrive
#[cfg(not(unix))]
fn debug_children(_python: Python<'_>, on: bool) -> PyResult<()> {
    if on {
        attach::send(&FromAgent::Refused {
            reason: bpd_core::Refusal::NoFork {
                platform: std::env::consts::OS.to_string(),
            },
        });
    } else {
        attach::send(&FromAgent::DebuggingChildren { on });
    }
    Ok(())
}

/// hold every thread that can be held, and name the ones that cannot be
fn stop_the_world(
    python: Python<'_>,
    thread: u64,
    stop: u64,
    settle_ms: u32,
) -> PyResult<FromAgent> {
    let targets = threads::running(python, Some(thread))?;
    let stopped = world::stop(
        python,
        stop,
        targets,
        Duration::from_millis(settle_ms.into()),
        |python| {
            refresh_events(python)?;
            // a thread going round a loop inside a code object that holds a
            // breakpoint has already told the interpreter never to offer those
            // lines again, and arming `LINE` globally does not undo that. it
            // would reach no event and be reported as running in native code
            // when it is running python — so the process has its disabled
            // locations restarted, which is the whole cost of this mode
            events::restart(python)
        },
    )?;

    let mut held = stops::held_threads();
    held.extend(stopped.parked);
    held.sort_unstable();
    held.dedup();

    Ok(FromAgent::WorldStopped {
        held,
        native: stopped.native,
    })
}

/// tell the engine that loading a file changed what a breakpoint resolves to
///
/// the program is running when this is sent, so it is an event rather than an
/// answer
pub(crate) fn announce_rebinding(resolved: Vec<bpd_core::Resolved>) {
    if resolved.is_empty() {
        return;
    }
    attach::send(&FromAgent::BreakpointsResolved { resolved });
}

/// the program has ended, and these threads were never let go
///
/// the interpreter is about to finalize, which joins the program's non-daemon
/// threads. a held one cannot be joined, so the process would sit there looking
/// exactly like a hang in bpd when it is the debuggee waiting for a resume that
/// never came. saying so is the difference between a hang and a fact
pub(crate) fn finishing() {
    // a forked child reaches this too, and it reads the registry like anything
    // else: the table it inherited was given up with the rest of the session
    // and replaced, so what it finds is a process holding nothing — which is
    // the truth, and is arrived at rather than special-cased. [`attach::send`]
    // is what keeps a detached process off the connection
    let held = stops::held_threads();
    if !held.is_empty() {
        attach::send(&FromAgent::Finishing { held });
    }
    // what the ui runtime wrote and the stream has not sent yet goes out
    // before the connection is allowed to close: a record dropped on the way
    // out would be one nothing counted
    crate::stream::finish();
    // the session is not over. the interpreter waits for the threads the program still
    // has, and they can be held, reach a breakpoint and fork until they have ended, so
    // a debugger that goes away now is lost like any other
}
