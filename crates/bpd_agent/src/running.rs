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

use crate::{attach, events, session, stops};

/// whether this process's session is being given back
///
/// read by every stop before it holds anything: a thread on its way into a
/// stop when the detach began is let through rather than held by a session
/// that is about to stop answering
static DETACHING: AtomicBool = AtomicBool::new(false);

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
    if !python.detach(given_back_by_the_last) {
        return Err(PyRuntimeError::new_err(format!(
            "the program is still being given back by the session before this \
             one, {}s after that session's debugger went. a thread is still \
             inside one of bpd's callbacks, which is a condition or a log \
             message that has not finished; try again once it has",
            GIVEN_BACK_WITHIN.as_secs()
        )));
    }
    if attach::in_session() {
        return Err(PyRuntimeError::new_err(
            "the program is already being debugged by bpd. end that session, \
             or detach it, before attaching again",
        ));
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
        attach::hang_up_detached();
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
    let spawned = std::thread::Builder::new()
        .name("bpd-detach".to_string())
        .spawn(|| detach(true));
    if let Err(error) = spawned {
        attach::fatal(&format!(
            "a detach needs a thread of the agent's own, and one could not be \
             started: {error}"
        ));
    }
}

/// the engine has gone, and the program is given back rather than ended
///
/// a program bpd attached to was running before bpd and is not bpd's to end
/// because bpd went away. it is given back exactly as a detach gives it back,
/// with nobody left to tell
pub(crate) fn engine_gone() {
    let spawned = std::thread::Builder::new()
        .name("bpd-detach".to_string())
        .spawn(|| detach(false));
    if let Err(error) = spawned {
        attach::fatal(&format!(
            "the debugger went away, and giving the program back needs a thread \
             of the agent's own, which could not be started: {error}"
        ));
    }
}

/// put every setting back to a fresh session's, let every held thread go, and
/// hand `sys.monitoring` back
///
/// in that order. the settings first, so that nothing new can stop: with no
/// breakpoint, no exception breakpoint, no catchpoint, no data breakpoint, no
/// recording and no watch, the only
/// thing that holds a thread is one already on its way into a stop, and
/// [`DETACHING`] lets that one through. then the held threads, which are the
/// engine's to have resumed first and are resumed here for the one that raced
/// it. then, once no thread is inside a callback — see [`events::Inside`] —
/// the tool id
fn detach(answering: bool) {
    if DETACHING.swap(true, Ordering::SeqCst) {
        return;
    }
    let given_back = Python::try_attach(|python| {
        let reset = reset(python);
        stops::resume_all();
        // with the GIL given back, because a thread let go needs it to leave
        let left = python.detach(callbacks_left);
        // given back whatever the reset said: a tool id left held by a session
        // nobody is answering is worse than one whose settings were not all
        // put back, and both are said. a tool id freed under a thread still in
        // a callback is worse than either, so that one is not done at all
        let freed = match left {
            Ok(()) => give_back(python),
            Err(inside) => Err(PyRuntimeError::new_err(format!(
                "{inside} thread(s) were still inside bpd's callbacks after \
                 {}s, and freeing `sys.monitoring`'s tool id under one would \
                 raise into the program, so it is still held by bpd: no \
                 breakpoint, step or pause is armed, and a new attach to this \
                 program is refused until it is restarted",
                LEAVE_WITHIN.as_secs()
            ))),
        };
        [reset.err(), freed.err()]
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
}

/// how long an attach waits for the session before it to finish being given
/// back: as long as that give-back waits for a callback, and the settings it
/// puts back either side of it
const GIVEN_BACK_WITHIN: std::time::Duration =
    LEAVE_WITHIN.saturating_add(std::time::Duration::from_secs(5));

/// wait for a give-back that has begun to finish, and say whether it did
///
/// a give-back runs on a thread of the agent's own, and until it is done the
/// session is the last one's: it has said it detached, or its debugger has
/// gone, and it has not yet freed the tool id. an attach that arrives then is
/// the next session rather than a second one, and refusing it as a program
/// still being debugged says something that is not so. measured on 3.14t and
/// 3.15t in ci: an attach right after an mcp client hung up was refused that way
fn given_back_by_the_last() -> bool {
    let deadline = std::time::Instant::now() + GIVEN_BACK_WITHIN;
    while detaching() && attach::in_session() {
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    true
}

/// how long a detach waits for the threads inside a callback to leave it
///
/// a callback is short unless it is a thread let go from a stop finishing its
/// way out, or a condition or a log message of the user's being evaluated
const LEAVE_WITHIN: std::time::Duration = std::time::Duration::from_secs(10);

/// wait for every thread inside one of the agent's callbacks to leave it, or
/// say how many have not
fn callbacks_left() -> Result<(), usize> {
    let deadline = std::time::Instant::now() + LEAVE_WITHIN;
    loop {
        let inside = events::Inside::count();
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
