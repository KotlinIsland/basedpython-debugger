//! arriving in a program that is already running, and leaving it running
//!
//! a launched agent is there before the program's first line and sees
//! everything happen. one that `bpd attach` loads through PEP 768 arrives in
//! the middle, on the main thread, between two of its instructions, and has to
//! find what the program already holds — see [`crate::code::take_census`] — and
//! later give it back exactly as it was: nothing armed, nothing held, the tool
//! id free, and the program running
//!
//! the program is **not** stopped on arrival. it is somebody's running
//! program, and holding it at whatever instruction the main thread happened to
//! be on would stop it at a place nobody chose. breakpoints are set on it the
//! way they are set on any running program, and a pause stops it
//!
//! what cannot be taken back: the extension module stays in `sys.modules`,
//! because cpython cannot unload one, and so do the audit hook and the fork
//! handlers, because neither can be removed. all three do nothing in a
//! process with no session — the same state a forked child that was not
//! debugged is in — and a second attach uses them again rather than adding
//! more

use std::sync::atomic::{AtomicBool, Ordering};

use bpd_core::source_map::{LoadedMap, MAP_MODULE};
use bpd_protocol::handoff::Handoff;
use bpd_protocol::message::FromAgent;
use pyo3::exceptions::PyRuntimeError;
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyString};

use crate::cells::ForkCell;
use crate::own_thread::OwnThread;
use crate::{attach, events, own_thread, session, stops};

/// whether this process's session is being given back
///
/// read by every stop before it holds anything: a thread on its way into a
/// stop when the detach began is let through rather than held by a session
/// that is about to stop answering
static DETACHING: AtomicBool = AtomicBool::new(false);

/// whether a give-back has begun and has not finished
///
/// apart from [`DETACHING`], which stays set once the give-back is over: a
/// callback the interpreter had already chosen to call can begin after it, and
/// has to be told that the tool id is gone. and apart from
/// [`attach::in_session`], which goes false as the connection's teardown
/// **starts**, so that nothing more is said on it
static GIVING_BACK: AtomicBool = AtomicBool::new(false);

/// the thread carrying out the last give-back, until somebody has waited for it to go
///
/// cpython counts the threads of the process at `os.fork()`, so the next session waits for
/// this one to be off it, and not only to have finished its work
static GIVER: ForkCell<Option<OwnThread<()>>> = ForkCell::new(nobody);

const fn nobody() -> Option<OwnThread<()>> {
    None
}

fn giver() -> std::sync::MutexGuard<'static, Option<OwnThread<()>>> {
    GIVER
        .get()
        .lock()
        .expect("the thread of a give-back is only put in and taken out under its lock")
}

/// claim the give-back of this session, or `false` when it is claimed already
///
/// claimed by whoever decides on it and not by the thread that carries it out.
/// that thread can be started and not run for as long as the machine is busy,
/// and one that claimed the session it found when it did run could be claiming
/// the next one. every caller is something the teardown waits for — the
/// connection's reader, which it joins, and a writer holding the connection's
/// lock, which it takes — so no claim is made after the session it is for
fn claims_the_give_back() -> bool {
    if DETACHING.swap(true, Ordering::SeqCst) {
        return false;
    }
    GIVING_BACK.store(true, Ordering::SeqCst);
    true
}

/// forget a give-back this process was forked in the middle of
///
/// the thread carrying it out is the parent's, and the child has no session
/// for an attach to wait for the end of
pub(crate) fn abandon() {
    GIVING_BACK.store(false, Ordering::SeqCst);
    GIVER.abandon();
}

/// whether a give-back has begun and has not finished — see [`GIVING_BACK`]
#[cfg(unix)]
pub(crate) fn giving_back() -> bool {
    GIVING_BACK.load(Ordering::SeqCst)
}

/// whether the session is being given back, so a stop must not hold
pub(crate) fn detaching() -> bool {
    DETACHING.load(Ordering::SeqCst)
}

/// open a session in this running program, from the handoff at `path`
///
/// called by the attach script on the main thread. everything that can be
/// refused is refused before the connection is made, as an exception the
/// script writes where `bpd attach` reads it; after it, a failure takes back
/// what was done and is raised the same way
pub(crate) fn arrive(python: Python<'_>, path: &str) -> PyResult<()> {
    crate::verify(python)?;
    match python.detach(the_last_session) {
        Last::Gone => {}
        Last::Copied => {
            return Err(PyRuntimeError::new_err(
                "this process is a copy that a fork made of a program bpd was \
                 debugging, and what python runs in a child after a fork has not \
                 finished in it. if python made the fork, try again. if C code did, \
                 without telling python, bpd cannot attach to this process",
            ));
        }
        Last::StillDebugging => {
            return Err(PyRuntimeError::new_err(
                "the program is already being debugged by bpd. end that session, \
                 or detach it, before attaching again",
            ));
        }
        Last::WaitsForThisThread => {
            return Err(PyRuntimeError::new_err(
                "the program is still being given back by the session before this \
                 one, and that waits for a condition, a log message or an \
                 evaluation of bpd's that the program's main thread is in the \
                 middle of. try again once it has finished",
            ));
        }
        Last::StillGoing => {
            return Err(PyRuntimeError::new_err(format!(
                "the program is still being given back by the session before this \
                 one, after {}s of waiting for it. either a callback or an answer \
                 of bpd's in the program has not finished, or that session's \
                 debugger is still there and is not reading what it was sent; try \
                 again once it has finished or gone",
                GIVEN_BACK_WITHIN.as_secs()
            )));
        }
    }

    // read and deleted before anything else, so the token is on disk for as
    // short a time as there is
    let contents = std::fs::read_to_string(path);
    std::fs::remove_file(path).map_err(|error| {
        PyRuntimeError::new_err(format!(
            "the handoff `{path}` could not be deleted: {error}"
        ))
    })?;
    let handoff = Handoff::parse(&contents.map_err(|error| {
        PyRuntimeError::new_err(format!("the handoff `{path}` could not be read: {error}"))
    })?)
    .map_err(PyRuntimeError::new_err)?;

    crate::claim(python)?;
    // a panic is a bug in bpd, and one here would skip everything below and
    // leave the tool id held, the engine waiting and the session open. it is
    // a failure of the attach like any other, said by the refusal it becomes
    let opened = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| open(python, &handoff)))
        .unwrap_or_else(|panic| {
            let said = panic
                .downcast_ref::<String>()
                .map(String::as_str)
                .or_else(|| panic.downcast_ref::<&str>().copied())
                .unwrap_or("a panic with no message");
            Err(PyRuntimeError::new_err(format!(
                "bpd's agent panicked while attaching, which is a bug in bpd: {said}"
            )))
        });
    if let Err(error) = opened {
        let error = match give_back(python) {
            Ok(()) => error,
            Err(undo) => PyRuntimeError::new_err(format!(
                "{error}, and taking back what was armed failed too: {undo}"
            )),
        };
        // the connection is closed here, before the script writes why, so the
        // engine — which has stopped reading the refusal file once the agent
        // connected — sees the end of the stream and goes back to it. and a
        // session that never began is not one the engine going away gives
        // back a second time: closing it marks it finished, so its reader
        // returns rather than freeing a tool id that is free already
        //
        // with the GIL given back, because it waits for the agent's threads
        // and one of them can be waiting for the GIL
        python.detach(attach::hang_up_detached);
        return Err(error);
    }
    Ok(())
}

/// everything after the tool id is held: the connection, the callbacks, the
/// census, and the word that it is done
fn open(python: Python<'_>, handoff: &Handoff) -> PyResult<()> {
    crate::children::remember(
        python,
        &handoff.endpoint,
        &handoff.child_token,
        &handoff.sitecustomize,
    )?;
    attach::adopt();
    DETACHING.store(false, Ordering::SeqCst);
    attach::attach(&handoff.endpoint, &handoff.token)
        .map_err(|error| PyRuntimeError::new_err(format!("could not connect to bpd: {error}")))?;
    crate::arm(python)?;
    // a child forked from a debugged program has the settings of its parent's session in
    // the memory it inherited, and this session has made none of them
    reset(python)?;
    crate::spawns::install(python)?;
    crate::forks::install(python)?;
    crate::code::take_census(python)?;
    let map = loaded_map(python)?;
    attach::send(&FromAgent::AttachedRunning { map });
    Ok(())
}

/// where the program's basedpython map was imported from, if it has one — see
/// [`LoadedMap`]
///
/// read out of the module's `__dict__` rather than through `getattr`, which a
/// module's `__getattr__` answers with code of the program's
fn loaded_map(python: Python<'_>) -> PyResult<LoadedMap> {
    let modules = PyModule::import(python, "sys")?
        .getattr("modules")?
        .cast_into::<PyDict>()?;
    let Some(module) = modules.get_item(MAP_MODULE)? else {
        return Ok(LoadedMap::Nothing);
    };
    let Ok(module) = module.cast_into::<PyModule>() else {
        return Ok(LoadedMap::Unplaced {
            why: format!("`sys.modules[\"{MAP_MODULE}\"]` is not a module"),
        });
    };
    let Some(file) = module.dict().get_item("__file__")? else {
        return Ok(LoadedMap::Unplaced {
            why: format!("the `{MAP_MODULE}` module has no `__file__`"),
        });
    };
    if !file.is_exact_instance_of::<PyString>() {
        return Ok(LoadedMap::Unplaced {
            why: format!("the `{MAP_MODULE}` module's `__file__` is not a `str`"),
        });
    }
    // a `PathBuf` rather than a `String`, so a file name that is not utf-8 is
    // the file it names. the conversion is `os.fsencode`'s, done in c
    Ok(LoadedMap::From(file.extract::<std::path::PathBuf>()?))
}

/// give the program back, on a thread of the agent's own
///
/// called from the connection's reader, which must not take the GIL — see
/// [`crate::pause`] for why
pub(crate) fn request_detach() {
    if !claims_the_give_back() {
        return;
    }
    match own_thread::spawn("bpd-detach", || detach(true)) {
        // the teardown waits for whoever is here, so it is kept before the give-back can be
        // over
        Ok(thread) => *giver() = Some(thread),
        Err(error) => attach::fatal(&format!(
            "a detach needs a thread of the agent's own, and one could not be \
             started: {error}"
        )),
    }
}

/// the engine has gone, and the program is given back rather than ended
///
/// a program bpd attached to was running before bpd and is not bpd's to end
/// because bpd went away. it is given back exactly as a detach gives it back,
/// with nobody left to tell
pub(crate) fn engine_gone() {
    if !claims_the_give_back() {
        return;
    }
    match own_thread::spawn("bpd-detach", || detach(false)) {
        // the teardown waits for whoever is here, so it is kept before the give-back can be
        // over
        Ok(thread) => *giver() = Some(thread),
        Err(error) => attach::fatal(&format!(
            "the debugger went away, and giving the program back needs a thread \
             of the agent's own, which could not be started: {error}"
        )),
    }
}

/// put every setting back to a fresh session's, let every held thread go, and
/// hand `sys.monitoring` back
///
/// in that order, and the settings twice. first, so that nothing new can stop: with no
/// breakpoint, no exception breakpoint, no catchpoint, no data breakpoint, no
/// recording and no watch, the only
/// thing that holds a thread is one already on its way into a stop, and
/// [`DETACHING`] lets that one through. then the held threads, which are the
/// engine's to have resumed first and are resumed here for the one that raced
/// it. then, once no answer is under way and no thread is inside a callback — see
/// [`events::Inside`] — the settings again, because either can have been a breakpoint
/// being set: a held thread answers what it was asked before it reads that it was let
/// go, and one set that way stopped the next session, which had set none. then the tool
/// id, and last everything the session itself opened
fn detach(answering: bool) {
    let given_back = Python::try_attach(|python| {
        let settings = reset(python);
        stops::resume_all();
        // with the GIL given back, because a thread let go needs it to leave, and an
        // answer that is under way needs it to finish
        let left = python.detach(|| {
            crate::unheld::hang_up();
            callbacks_left()
        });
        // given back whatever a reset said: a tool id left held by a session
        // nobody is answering is worse than one whose settings were not all
        // put back, and both are said. a tool id freed under a thread still in
        // a callback is worse than either, so that one is not done at all
        let (settings, freed) = match left {
            Ok(()) => {
                // what a data breakpoint's callback left to be told is this session's, and
                // the job that would have told it was cleared or never queued. no thread
                // is inside a callback now and none can enter one, so nothing can leave
                // more
                {
                    let _bpds = crate::watches::bpds_own();
                    crate::watches::deliver(python);
                }
                (reset(python), give_back(python))
            }
            Err(inside) => (
                settings,
                Err(PyRuntimeError::new_err(format!(
                    "{inside} thread(s) were still inside bpd's callbacks, or waiting to \
                 arm a pause, after {}s, and freeing `sys.monitoring`'s tool id under \
                 one would raise into the program, so it is still held by bpd: no \
                 breakpoint, step or pause is armed, and a new attach to this \
                 program is refused until it is restarted",
                    LEAVE_WITHIN.as_secs()
                ))),
            ),
        };
        [settings.err(), freed.err()]
            .into_iter()
            .flatten()
            .map(|error| error.to_string())
            .collect::<Vec<_>>()
    });
    // `None` is an interpreter that is finalizing: the program is ending, and
    // there is nothing of it left to give back
    let failed = given_back
        .filter(|failures| !failures.is_empty())
        .map(|failures| failures.join("; "));
    if answering {
        attach::send(&FromAgent::Detached { failed });
    } else if let Some(failed) = &failed {
        attach::tell(&format!(
            "the debugger went away, and giving the program back failed: \
             {failed}. nothing of bpd's will hold a thread of it"
        ));
    }
    attach::hang_up_detached();
    // after everything else: an attach that is waiting opens the next session
    // the moment it sees this, in the same statics
    GIVING_BACK.store(false, Ordering::SeqCst);
}

/// how long an attach waits for the session before it to finish being given
/// back: as long as that give-back waits for a callback, and the settings it
/// puts back either side of it
const GIVEN_BACK_WITHIN: std::time::Duration =
    LEAVE_WITHIN.saturating_add(std::time::Duration::from_secs(5));

/// what an attach finds of the session before it
enum Last {
    /// nothing: there was none, or it has been given back
    Gone,
    /// it is another process's, and this one has yet to give up its copy
    Copied,
    /// it is open, and nobody is giving it back
    StillDebugging,
    /// it is being given back, and that waits for this thread to leave a callback
    WaitsForThisThread,
    /// it was still being given back when the wait for it ran out
    StillGoing,
}

/// what is left of the session before this one, once a give-back that has begun is over
///
/// a give-back runs on a thread of the agent's own, and until it is done the
/// session is the last one's: it has said it detached, or its debugger has
/// gone, and it has not yet freed the tool id. an attach that arrives then is
/// the next session rather than a second one, and refusing it as a program
/// still being debugged says something that is not so. measured on 3.14t and
/// 3.15t in ci: an attach right after an mcp client hung up was refused that way
///
/// what it waits for is the **whole** of the give-back, and not for the session
/// to stop being one. the connection's teardown empties the statics the next
/// session is about to fill, and an attach let in while it was still at it had
/// its own connection shut, or its reader's wakeup closed — which that reader
/// took for a fork's stand-down, and left. measured on 3.14, in one run of 82
/// attaches that each arrived during a detach: one waited for ever for its first
/// answer
///
/// the session is looked at **first**, and the give-back after it. one is claimed before
/// its session ends, so a give-back that is not under way once the session is seen to be
/// over is one that has finished. the other way round, the whole of one could begin
/// between the two looks
fn the_last_session() -> Last {
    if crate::forks::a_copy() {
        return Last::Copied;
    }
    let deadline = std::time::Instant::now() + GIVEN_BACK_WITHIN;
    loop {
        if attach::in_session() {
            if !detaching() {
                return Last::StillDebugging;
            }
        } else if !GIVING_BACK.load(Ordering::SeqCst) {
            break;
        }
        // the interpreter can run the attach script in the middle of a condition. the
        // give-back waits for this thread to leave it, and keeps the tool id when it does
        // not, after which nothing can attach
        if events::Inside::here() {
            return Last::WaitsForThisThread;
        }
        if std::time::Instant::now() >= deadline {
            return Last::StillGoing;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    // taken in a statement of its own, so the lock is not held for the wait
    let giver = giver().take();
    if let Some(giver) = giver
        && giver.join().is_err()
    {
        attach::tell("the thread that gave the program back ended by panicking");
    }
    Last::Gone
}

/// how long a detach waits for the threads inside a callback to leave it
///
/// a callback is short unless it is a thread let go from a stop finishing its
/// way out, or a condition or a log message of the user's being evaluated
const LEAVE_WITHIN: std::time::Duration = std::time::Duration::from_secs(10);

/// wait for every thread inside one of the agent's callbacks to leave it and for every
/// pause to have been armed, or say how many have not
fn callbacks_left() -> Result<(), usize> {
    let deadline = std::time::Instant::now() + LEAVE_WITHIN;
    loop {
        // a pause that is being armed reaches `sys.monitoring` too, from a thread of the
        // agent's own that can have been waiting for the GIL all along
        let inside = events::Inside::count() + crate::pause::arming();
        if inside == 0 {
            return Ok(());
        }
        if std::time::Instant::now() >= deadline {
            return Err(inside);
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

/// every setting a session can change, put back to what a fresh one has
fn reset(python: Python<'_>) -> PyResult<()> {
    crate::breakpoints::apply(python, Vec::new())?;
    crate::catches::set(python, Vec::new());
    crate::watches::apply(python, Vec::new())?;
    crate::exceptions::watch(false, false, Vec::new());
    crate::trail::record(python, false, bpd_core::Depth::default())?;
    crate::ui_trace::watch(false)?;
    crate::libraries::set(python, false)?;
    crate::children::announce(python, false)?;
    crate::forks::debug_children(false);
    crate::pause::cancel();
    crate::unwinds::forget_the_landings();
    session::refresh_events(python)
}

/// take the callbacks and the events off and free the tool id
fn give_back(python: Python<'_>) -> PyResult<()> {
    events::disarm(python)
}
