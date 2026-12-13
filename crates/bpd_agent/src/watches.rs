//! data breakpoints: a dict watcher, the places it watches, and where a write
//! is reported
//!
//! a place is one `str` key of one dict, named when a client asks about it and
//! watched from then on with cpython's dict watchers — `PyDict_Watch` on the
//! dict, and one callback for every mutation of every dict this agent watches.
//! the callback is native and is the whole of the event path: a mutation of a
//! dict nothing watches costs nothing, and one of a watched dict costs a lock,
//! a lookup by address and a comparison of keys
//!
//! ## the stop is never made in the callback
//!
//! cpython calls a dict watcher from the **middle** of the mutation it reports,
//! with the dict still holding the old value and an index into it computed for
//! the write that follows. a stop gives the interpreter back — on a
//! free-threaded build that suspends the dict's critical section — so a thread
//! held there would let every other thread change a dict whose own change was
//! half made. measured: on 3.13 a watcher that lets the GIL go, with three
//! threads writing the same dict, segfaults within the first writes
//!
//! so the callback records the write, with strong references to what the key
//! held before and holds after, and arms a **landing**: `INSTRUCTION` on the
//! code of the frame that made the write. the next instruction that thread runs
//! in that frame is where it is held — after the mutation has finished, usually
//! on the same line. a frame left by an exception before it runs another
//! instruction is held as it is left, at `PY_UNWIND`, while it is still there
//! to be shown. a frame cannot return without running one: the return is an
//! instruction. measured on every supported build: arming from inside the
//! callback lands on the instruction right after the store, with no deadlock
//! on the free-threaded ones while three threads hammer the dict
//!
//! ## what is not a write
//!
//! - storing the object a key already holds. the dict path does not report it
//!   and the inline values path does, so the rule is applied here, once: a
//!   write is a change of **which object** the key holds
//! - a write bpd made: a condition, an evaluation, a `setVariable`, anything
//!   on a thread bpd holds or on a thread of the agent's own
//! - a write on a thread whose frames bpd is forcing out for a restart — no
//!   breakpoint fires there either
//! - a write with no python frame at all, which has nowhere to be held: a
//!   native thread, or the interpreter tearing modules down as it finalizes
//!
//! ## the locks
//!
//! the table is taken from inside cpython's mutation of a dict, on any thread.
//! nothing that can run python, free an object or wait for the interpreter is
//! ever done while it is held: what is decided under it is a comparison of
//! keys and a copy of what was found, and everything that acts — a lookup, the
//! arming, a message — happens after it is let go. a lock held across a call
//! that stops the world is a free-threaded deadlock, and an object freed under
//! it is a watched dict's death reaching this module again on the same thread

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::ffi::c_int;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use bpd_core::{
    Binding, Change, DataBreakpoint, Detail, Holder, PythonError, Resolved, StopReason, Unbound,
    WatchAccess, Write,
};
use pyo3::ffi;
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyString};

use crate::cells::ForkCell;
use crate::conditions::{self, capture};
use crate::values::Reader;
use crate::{events, frames, session, sources};

/// what cpython calls for every mutation of a watched dict
///
/// `event` is a `PyDict_WatchEvent`, which is a C enum and so an `int`
type DictWatchCallback = unsafe extern "C" fn(
    event: c_int,
    dict: *mut ffi::PyObject,
    key: *mut ffi::PyObject,
    new_value: *mut ffi::PyObject,
) -> c_int;

// pyo3-ffi declares `PyDict_Watch`, `PyDict_Unwatch` and `PyDict_ClearWatcher`
// and skips this one with the callback type it takes, so `build.rs` writes the
// declaration — against the library this build's interpreter exports it from,
// for the reason `PySys_AddAuditHook` is declared that way. see
// `declare_the_dict_watcher` there
include!(concat!(env!("OUT_DIR"), "/dict_watcher.rs"));

// `PyDict_WatchEvent`, in the order `PY_FOREACH_DICT_EVENT` declares them —
// the same on 3.13, 3.14 and 3.15
const ADDED: c_int = 0;
const MODIFIED: c_int = 1;
const DELETED: c_int = 2;
const CLONED: c_int = 3;
const CLEARED: c_int = 4;
const DEALLOCATED: c_int = 5;

/// the watcher id cpython gave this agent, once it has given one
///
/// taken the first time a place is asked about, so a program that never asks
/// for a data breakpoint is never registered with: cpython allows eight per
/// interpreter and keeps some of them for itself, and taking one nobody needs
/// would be taking it from the program
static WATCHER: Mutex<Option<c_int>> = Mutex::new(None);

/// every place minted, every data breakpoint set, and the places that died
static TABLE: ForkCell<Table> = ForkCell::new(Table::empty);

/// whether any data breakpoint is set, readable without the table's lock
static SET: AtomicBool = AtomicBool::new(false);

/// how many landings are armed across every thread
static PENDING: AtomicUsize = AtomicUsize::new(0);

/// the code objects a landing has armed `INSTRUCTION` on, and how many
/// landings are waiting in each
static LANDING_CODES: ForkCell<BTreeMap<usize, (Py<PyAny>, usize)>> = ForkCell::new(BTreeMap::new);

thread_local! {
    /// the writes this thread made that have not been reported yet, one entry
    /// per frame they were made in
    static LANDINGS: RefCell<Vec<Landing>> = const { RefCell::new(Vec::new()) };
    /// whether this thread is bpd's — held in a stop, or one of the agent's
    /// own — so that what it writes is not the program writing
    static BPDS: Cell<bool> = const { Cell::new(false) };
    /// whether this thread is inside the callback already
    static INSIDE: Cell<bool> = const { Cell::new(false) };
}

const HELD_FOR: &str = "the data breakpoint table is held only to read or replace entries, \
                        and nothing that can panic runs under it";

fn table() -> MutexGuard<'static, Table> {
    TABLE.get().lock().expect(HELD_FOR)
}

fn landing_codes() -> MutexGuard<'static, BTreeMap<usize, (Py<PyAny>, usize)>> {
    LANDING_CODES.get().lock().expect(HELD_FOR)
}

/// the places, the breakpoints on them, and the places that died
struct Table {
    /// every live place by its id
    places: BTreeMap<String, Entry>,
    /// the places whose dict was freed, by id, until a set leaves them out
    ///
    /// kept so that a set naming one is answered with what happened to it,
    /// rather than with "no such place" for a place the client was given
    freed: BTreeMap<String, bpd_core::watch::Place>,
    /// every data breakpoint of the set, in the order it was set
    armed: Vec<Armed>,
    /// the last place number handed out
    minted: u64,
}

impl Table {
    const fn empty() -> Self {
        Self {
            places: BTreeMap::new(),
            freed: BTreeMap::new(),
            armed: Vec::new(),
            minted: 0,
        }
    }

    /// the id of the place for this key of this dict, if there is one
    fn find(&self, dict: usize, key: &str) -> Option<&Entry> {
        self.places
            .values()
            .find(|entry| entry.dict == dict && entry.place.key == key)
    }

    /// whether any live place is on this dict
    fn watches(&self, dict: usize) -> bool {
        self.places.values().any(|entry| entry.dict == dict)
    }
}

/// one place: a key of a dict
struct Entry {
    /// what a client is told about it
    place: bpd_core::watch::Place,
    /// the dict's address, which names it for as long as it lives — and a
    /// watched dict's death is told to this module before its memory is
    /// reused, so it never names another
    dict: usize,
    /// the key, as an exact `str` of the agent's own
    key: Py<PyString>,
}

/// one data breakpoint of the set
struct Armed {
    request: DataBreakpoint,
    plan: Arc<conditions::Plan>,
}

/// what a key held at one moment of a write, kept until the write is reported
enum Kept {
    Absent,
    Value(Py<PyAny>),
}

/// one write, from the moment it was made until it is reported
struct Seen {
    place: bpd_core::watch::Place,
    change: Change,
    before: Kept,
    after: Kept,
    file: String,
    line: u32,
    function: String,
}

/// the writes one frame made that have not been reported yet
struct Landing {
    frame: Py<PyAny>,
    code: Py<PyAny>,
    seen: Vec<Seen>,
}

/// marks this thread as bpd's until the guard is dropped
pub(crate) struct Bpds {
    was: bool,
}

/// what this thread writes from here until the guard goes is bpd's, not the
/// program's
pub(crate) fn bpds_own() -> Bpds {
    Bpds {
        was: BPDS.with(|flag| flag.replace(true)),
    }
}

impl Drop for Bpds {
    fn drop(&mut self) {
        let was = self.was;
        BPDS.with(|flag| flag.set(was));
    }
}

/// whether the program needs `PY_UNWIND` for a data breakpoint
///
/// while any is set, because a write's frame can be left by an exception
/// before it runs another instruction — and `PY_UNWIND` cannot be armed from
/// inside the callback without stopping the world from inside a dict's
/// mutation. and while any landing is waiting, so a set emptied with one in
/// flight does not strand it
pub(crate) fn wants_unwinds() -> bool {
    SET.load(Ordering::Relaxed) || PENDING.load(Ordering::Relaxed) > 0
}

/// what the landings in the process want of one code object
pub(crate) fn local(address: usize) -> events::Local {
    events::Local {
        instruction: PENDING.load(Ordering::Relaxed) > 0 && landing_codes().contains_key(&address),
        ..events::Local::default()
    }
}

/// whether this thread has a write waiting to be reported
///
/// one thread local read, which is all an `INSTRUCTION` of an armed code
/// object on any other thread pays
pub(crate) fn landing_here() -> bool {
    LANDINGS.with(|landings| !landings.borrow().is_empty())
}

/// the watcher id, taking one from cpython the first time
///
/// `Err` is cpython refusing, with what it said
#[expect(
    unsafe_code,
    reason = "the dict watcher api is a C one, and pyo3-ffi does not wrap it"
)]
fn watcher(python: Python<'_>) -> Result<c_int, PythonError> {
    let mut taken = WATCHER.lock().expect(HELD_FOR);
    if let Some(id) = *taken {
        return Ok(id);
    }
    // SAFETY: called with the interpreter attached, with a callback that lives
    // for the life of the process
    let id = unsafe { PyDict_AddWatcher(written) };
    if id < 0 {
        let error =
            PyErr::take(python).expect("PyDict_AddWatcher returns -1 only with an exception set");
        return Err(capture(python, &error));
    }
    *taken = Some(id);
    Ok(id)
}

/// the dict watcher
///
/// a panic here would cross an `extern "C"` boundary and abort the program, so
/// nothing below it panics on anything the program can choose. what can fail
/// — arming a landing — is reported through cpython's unraisable hook, which
/// is loud and is the only channel there is inside a mutation
#[expect(unsafe_code, reason = "a dict watcher is a C callback")]
unsafe extern "C" fn written(
    event: c_int,
    dict: *mut ffi::PyObject,
    key: *mut ffi::PyObject,
    new_value: *mut ffi::PyObject,
) -> c_int {
    // cpython marks itself uninitialized once `Py_FinalizeEx` is past the
    // program's last code — its atexit handlers — and then clears and frees
    // every module's dict itself. none of that is a write of the program's,
    // nothing is answered or stopped from here on, and pyo3 refuses to attach
    // to an interpreter in this state, which inside this callback is an abort
    // SAFETY: reads a flag of the runtime, which is valid for the whole process
    if unsafe { ffi::Py_IsInitialized() } == 0 {
        return 0;
    }
    if event == DEALLOCATED {
        // never guarded by `INSIDE`: a watched dict freed while this thread is
        // in the callback for another one is still a death, and missing it
        // would leave its address naming whatever is allocated there next
        died(dict as usize);
        return 0;
    }
    if INSIDE.with(Cell::get) {
        return 0;
    }
    // a write arms its landing through `sys.monitoring`, so this is waited out
    // by a detach the way a monitoring callback is — see [`events::Inside`]
    let Some(_inside) = events::Inside::enter() else {
        return 0;
    };
    INSIDE.with(|inside| inside.set(true));
    Python::attach(|python| {
        // SAFETY: cpython calls the watcher with the interpreter attached, and
        // `dict`, `key` and `new_value` are borrowed references — or null, by
        // event — that live for the whole of the call
        let dict = unsafe { Bound::from_borrowed_ptr(python, dict) };
        let key = unsafe { Bound::from_borrowed_ptr_or_opt(python, key) };
        let new_value = unsafe { Bound::from_borrowed_ptr_or_opt(python, new_value) };
        // whatever exception the mutation is carrying stays the mutation's: a
        // lookup below that raised and was cleared must not take it with it
        let carried = PyErr::take(python);
        if let Err(error) = write(python, event, &dict, key.as_ref(), new_value.as_ref()) {
            // without the dict as context, as cpython's own report of a
            // watcher that failed is: the hook would render it, and a module's
            // globals rendered into an error is the error lost in its context
            error.write_unraisable(python, None);
        }
        if let Some(carried) = carried {
            carried.restore(python);
        }
    });
    INSIDE.with(|inside| inside.set(false));
    0
}

/// a watched dict is being freed: every place on it is gone, and every
/// breakpoint on one of them is told unbound
fn died(dict: usize) {
    let (gone, resolved) = {
        let mut table = table();
        let ids: Vec<String> = table
            .places
            .iter()
            .filter(|(_, entry)| entry.dict == dict)
            .map(|(id, _)| id.clone())
            .collect();
        let mut gone = Vec::with_capacity(ids.len());
        let mut resolved = Vec::new();
        for id in ids {
            let entry = table
                .places
                .remove(&id)
                .expect("the id was read out of this table under the same lock");
            for armed in table.armed.iter().filter(|armed| armed.request.place == id) {
                resolved.push(Resolved {
                    id: armed.request.id,
                    binding: Binding::Unbound {
                        reason: Unbound::PlaceFreed {
                            place: entry.place.clone(),
                        },
                    },
                    waiting_for: None,
                });
            }
            table.freed.insert(id, entry.place.clone());
            gone.push(entry);
        }
        (gone, resolved)
    };
    // the keys are freed here, outside the lock — see the module note
    drop(gone);
    session::announce_rebinding(resolved);
}

/// one place a mutation might have written, copied out of the table
struct Candidate {
    place: bpd_core::watch::Place,
    key: Py<PyString>,
}

/// decide whether a mutation wrote a watched place, and arm a landing if it did
fn write(
    python: Python<'_>,
    event: c_int,
    dict: &Bound<'_, PyAny>,
    key: Option<&Bound<'_, PyAny>>,
    new_value: Option<&Bound<'_, PyAny>>,
) -> PyResult<()> {
    let candidates = candidates(python, event, dict.as_ptr() as usize, key);
    if candidates.is_empty() {
        return Ok(());
    }
    if conditions::evaluating() || BPDS.with(Cell::get) || crate::unwinds::armed_here() {
        return Ok(());
    }
    let Some(frame) = writing_frame(python) else {
        return Ok(());
    };

    let mut seen = Vec::new();
    for candidate in candidates {
        // the agent's own copy of the key, the same text as the one the
        // mutation names
        let watched = candidate.key.bind(python);
        let (change, before, after) = match event {
            ADDED => (Change::Added, Kept::Absent, kept(new_value)),
            MODIFIED => {
                let before = lookup(python, dict, watched);
                // the one rule across every path cpython stores by: storing
                // the object the key already holds is not a write. the dict
                // path does not report one and the inline values path does
                if let (Kept::Value(held), Some(stored)) = (&before, new_value)
                    && held.bind(python).is(stored)
                {
                    continue;
                }
                (Change::Modified, before, kept(new_value))
            }
            DELETED => (Change::Deleted, lookup(python, dict, watched), Kept::Absent),
            CLEARED => match lookup(python, dict, watched) {
                Kept::Absent => continue,
                before @ Kept::Value(_) => (Change::Cleared, before, Kept::Absent),
            },
            CLONED => {
                // cpython passes the dict being copied in the key's place,
                // and only ever clones into an empty dict
                let Some(source) = key else {
                    unreachable!("cpython passes the source of a clone as its key")
                };
                match lookup(python, source, watched) {
                    Kept::Absent => continue,
                    after @ Kept::Value(_) => (Change::Cloned, Kept::Absent, after),
                }
            }
            other => unreachable!(
                "`PyDict_WatchEvent` has six members on every supported cpython, and \
                 {other} is not one of them"
            ),
        };
        let (file, line, function) = where_written(&frame)?;
        seen.push(Seen {
            place: candidate.place,
            change,
            before,
            after,
            file,
            line,
            function,
        });
    }
    if seen.is_empty() {
        return Ok(());
    }
    record(python, &frame, seen)
}

/// the places on this dict that a mutation of it may have written
///
/// only places with a breakpoint on them: a place minted and never set is
/// watched for its death and for nothing else
fn candidates(
    python: Python<'_>,
    event: c_int,
    dict: usize,
    key: Option<&Bound<'_, PyAny>>,
) -> Vec<Candidate> {
    let table = table();
    let watched = |entry: &&Entry| {
        entry.dict == dict
            && table
                .armed
                .iter()
                .any(|armed| armed.request.place == entry.place.id)
    };
    let mut found = Vec::new();
    for entry in table.places.values().filter(watched) {
        let wrote = match event {
            ADDED | MODIFIED | DELETED => {
                key.is_some_and(|key| same_key(key, entry.key.bind(python)))
            }
            CLEARED | CLONED => true,
            _ => false,
        };
        if wrote {
            found.push(Candidate {
                place: entry.place.clone(),
                // a new reference under the lock, which frees nothing. it is
                // given up after the lock is
                key: entry.key.clone_ref(python),
            });
        }
    }
    found
}

/// whether the key a mutation names is a watched key
///
/// by the text of a `str`, which is what a `str` key of a dict is found by.
/// cpython's own comparison would run a key's `__eq__` when it is not a
/// `str`, and that is not something to do inside a mutation of a dict — so a
/// key that is not a `str` is never a watched one, which is also why only
/// `str` keys are watchable
#[expect(
    unsafe_code,
    reason = "`PyUnicode_Compare` compares two `str` by their code points and \
              runs nothing, where a rich comparison would run a subclass's \
              `__eq__`"
)]
fn same_key(key: &Bound<'_, PyAny>, watched: &Bound<'_, PyString>) -> bool {
    if key.is(watched) {
        return true;
    }
    if key.cast::<PyString>().is_err() {
        return false;
    }
    // SAFETY: both are live `str` objects — `cast` checked the first and the
    // second is one by its type — so `PyUnicode_Compare` cannot fail, and it
    // reads their code points and nothing else
    unsafe { ffi::PyUnicode_Compare(key.as_ptr(), watched.as_ptr()) == 0 }
}

/// what a dict holds for a key, as a write finds it
///
/// the dict still holds the old value: a watcher is called before the
/// mutation it reports. its entries are **walked**, and each key compared as
/// [`same_key`] compares them, rather than the key being looked up: cpython's
/// lookup compares against a stored key of the program's own type whose hash
/// collides by calling that key's `__eq__`, which is the program's code run
/// inside a mutation that is half made — code that can let the interpreter go,
/// or write the very dict
///
/// the walk needs no lock of its own, and must not take one: the mutation holds
/// the GIL, or on a free-threaded build the dict's critical section, which every
/// path that writes a dict that exists takes, and a clone takes its source's as
/// well. a critical section begun here on a mutex this thread already holds is
/// skipped only when it is the topmost, and otherwise waits on it — which
/// suspends the mutation's own
#[expect(
    unsafe_code,
    reason = "`PyDict_Next` walks a dict's entries and runs nothing"
)]
fn lookup(python: Python<'_>, dict: &Bound<'_, PyAny>, key: &Bound<'_, PyString>) -> Kept {
    assert!(
        dict.cast::<PyDict>().is_ok(),
        "cpython only watches dicts, and only clones from one"
    );
    let mut position: ffi::Py_ssize_t = 0;
    let mut stored: *mut ffi::PyObject = std::ptr::null_mut();
    let mut value: *mut ffi::PyObject = std::ptr::null_mut();
    // SAFETY: `dict` is a live dict, guarded as above. `PyDict_Next` hands out
    // borrowed references to its entries, which live while the dict is
    // unchanged — and it does not change until this callback returns
    while unsafe {
        ffi::PyDict_Next(
            dict.as_ptr(),
            &raw mut position,
            &raw mut stored,
            &raw mut value,
        )
    } != 0
    {
        // SAFETY: both are borrowed references to a live entry, see above
        let stored = unsafe { Bound::from_borrowed_ptr(python, stored) };
        if same_key(&stored, key) {
            // SAFETY: as above
            return Kept::Value(unsafe { Bound::from_borrowed_ptr(python, value) }.unbind());
        }
    }
    Kept::Absent
}

fn kept(value: Option<&Bound<'_, PyAny>>) -> Kept {
    match value {
        Some(value) => Kept::Value(value.clone().unbind()),
        None => unreachable!("cpython passes the new value of every addition and change"),
    }
}

/// the innermost python frame of this thread, which is the one that wrote
///
/// `None` when there is none: a native thread, or the interpreter tearing
/// modules down as it finalizes
#[expect(
    unsafe_code,
    reason = "`PyEval_GetFrame` is the C accessor for the running frame"
)]
fn writing_frame(python: Python<'_>) -> Option<Bound<'_, PyAny>> {
    // SAFETY: called with the interpreter attached. the frame is a borrowed
    // reference, and `from_borrowed_ptr_or_opt` takes one of its own
    unsafe {
        Bound::from_borrowed_ptr_or_opt(python, ffi::PyEval_GetFrame().cast::<ffi::PyObject>())
    }
}

/// the file, line and function a frame is at, as the interpreter has them
///
/// mapped to a `.by` line when the write is reported, rather than here inside
/// the mutation
fn where_written(frame: &Bound<'_, PyAny>) -> PyResult<(String, u32, String)> {
    let code = frame.getattr("f_code")?;
    Ok((
        frames::filename(&code)?,
        frames::line_now(frame)?,
        code.getattr("co_qualname")?.extract()?,
    ))
}

/// add writes to this thread's landing in `frame`, arming one if it is the
/// first
fn record(python: Python<'_>, frame: &Bound<'_, PyAny>, seen: Vec<Seen>) -> PyResult<()> {
    let code = frame.getattr("f_code")?;
    let first = LANDINGS.with(|landings| {
        let mut landings = landings.borrow_mut();
        if let Some(landing) = landings
            .iter_mut()
            .find(|landing| landing.frame.bind(python).is(frame))
        {
            landing.seen.extend(seen);
            return false;
        }
        landings.push(Landing {
            frame: frame.clone().unbind(),
            code: code.clone().unbind(),
            seen,
        });
        true
    });
    if !first {
        return Ok(());
    }
    PENDING.fetch_add(1, Ordering::Relaxed);
    // the new reference is made before the lock is taken, so that the lock is
    // never held over anything that touches a reference count
    let held = code.clone().unbind();
    let unused = {
        let mut codes = landing_codes();
        match codes.entry(code.as_ptr() as usize) {
            std::collections::btree_map::Entry::Occupied(mut counted) => {
                counted.get_mut().1 += 1;
                Some(held)
            }
            std::collections::btree_map::Entry::Vacant(empty) => {
                empty.insert((held, 1));
                None
            }
        }
    };
    drop(unused);
    session::refresh_code(python, &code)
}

/// take this thread's landing in the frame that is running, if it has one
fn take_landing(python: Python<'_>) -> PyResult<Option<Landing>> {
    let frame = events::current_frame(python)?;
    let taken = LANDINGS.with(|landings| {
        let mut landings = landings.borrow_mut();
        landings
            .iter()
            .position(|landing| landing.frame.bind(python).is(&frame))
            .map(|at| landings.remove(at))
    });
    let Some(landing) = taken else {
        return Ok(None);
    };
    disarm(python, &landing)?;
    Ok(Some(landing))
}

/// take a landing's `INSTRUCTION` off its code, unless another landing still
/// waits there
fn disarm(python: Python<'_>, landing: &Landing) -> PyResult<()> {
    let address = landing.code.bind(python).as_ptr() as usize;
    let freed = {
        let mut codes = landing_codes();
        match codes.get_mut(&address) {
            Some(entry) if entry.1 > 1 => {
                entry.1 -= 1;
                None
            }
            Some(_) => codes.remove(&address),
            None => unreachable!("a landing's code is counted from the moment it is armed"),
        }
    };
    PENDING.fetch_sub(1, Ordering::Relaxed);
    drop(freed);
    session::refresh_code(python, landing.code.bind(python))?;
    if PENDING.load(Ordering::Relaxed) == 0 && !SET.load(Ordering::Relaxed) {
        session::refresh_events(python)?;
    }
    Ok(())
}

/// the running frame is where a write of this thread's lands, if it is
///
/// called from `LINE`, `INSTRUCTION` and `PY_UNWIND`. what comes back is the
/// reason to hold the thread for, and the caller takes off whatever else the
/// thread had armed before holding it, as it does for a breakpoint
pub(crate) fn reached(python: Python<'_>, thread: u64) -> PyResult<Option<StopReason>> {
    let Some(landing) = take_landing(python)? else {
        return Ok(None);
    };

    // the breakpoints as the set is **now**: one taken off between the write
    // and here is not a breakpoint any more
    let plans: Vec<(u32, String, Arc<conditions::Plan>)> = {
        let table = table();
        let mut plans: Vec<(u32, String, Arc<conditions::Plan>)> = Vec::new();
        for seen in &landing.seen {
            for armed in table
                .armed
                .iter()
                .filter(|armed| armed.request.place == seen.place.id)
            {
                if !plans.iter().any(|(id, ..)| *id == armed.request.id) {
                    plans.push((
                        armed.request.id,
                        armed.request.place.clone(),
                        Arc::clone(&armed.plan),
                    ));
                }
            }
        }
        plans
    };
    if plans.is_empty() {
        return Ok(None);
    }

    let frame = landing.frame.bind(python);
    let (file, line) = frames::file_and_line(frame)?;
    let at = conditions::Location {
        file: Some(&file),
        line: Some(line),
        thread,
    };

    let mut stopping = Vec::new();
    {
        // held across every condition, so one that calls a function with a
        // breakpoint in it runs to an answer rather than stopping inside itself
        let _suppressed = conditions::suppress();
        let mut place = conditions::Place::unfetched(python);
        for (id, _, plan) in &plans {
            match plan.fire(python, &mut place, &at)? {
                conditions::Fired::Nothing => {}
                conditions::Fired::Stop => stopping.push(*id),
                conditions::Fired::Failed(raised) => {
                    return Ok(Some(StopReason::EvaluationFailed {
                        breakpoint: *id,
                        part: raised.part,
                        expression: raised.expression,
                        file,
                        line,
                        error: raised.error,
                    }));
                }
                conditions::Fired::Passed | conditions::Fired::Logged(_) => {
                    unreachable!("a data breakpoint's plan has no log message and always holds")
                }
            }
        }
    }
    if stopping.is_empty() {
        return Ok(None);
    }
    stopping.sort_unstable();

    let places: Vec<&str> = plans
        .iter()
        .filter(|(id, ..)| stopping.contains(id))
        .map(|(_, place, _)| place.as_str())
        .collect();
    let mut writes = Vec::new();
    for seen in landing.seen {
        if places.contains(&seen.place.id.as_str()) {
            writes.push(reported(python, seen)?);
        }
    }
    Ok(Some(StopReason::DataBreakpoint {
        breakpoints: stopping,
        writes,
        file,
        line,
    }))
}

/// what a write looks like to a client
fn reported(python: Python<'_>, seen: Seen) -> PyResult<Write> {
    let at = sources::locate(seen.file, seen.line);
    let read = |kept: Kept| -> PyResult<bpd_core::Held> {
        Ok(match kept {
            Kept::Absent => bpd_core::Held::Absent,
            Kept::Value(value) => bpd_core::Held::Value {
                value: Box::new(
                    Reader::new(python, Detail::default())
                        .read(value.bind(python), &seen.place.key)?,
                ),
            },
        })
    };
    Ok(Write {
        before: read(seen.before)?,
        after: read(seen.after)?,
        place: seen.place,
        change: seen.change,
        file: at.file,
        line: at.line,
        function: seen.function,
    })
}

/// name a place, watching its dict from now on
///
/// the same key of the same dict is the same place, whoever asks: a client
/// that asks about a variable twice is given one id and not two
///
/// `Err` is cpython refusing a watcher, with what it said
#[expect(
    unsafe_code,
    reason = "`PyDict_Watch` is the C call that has the watcher see a dict"
)]
pub(crate) fn watch(
    python: Python<'_>,
    dict: &Bound<'_, PyDict>,
    key: &Bound<'_, PyString>,
    holder: Holder,
) -> Result<bpd_core::watch::Place, PythonError> {
    let id = watcher(python)?;
    let text = key.to_string_lossy().into_owned();
    let address = dict.as_ptr() as usize;
    // made before the lock is taken, and dropped after it is let go when the
    // place turns out to exist already — see the module note
    let held = key.clone().unbind();

    let mut table = table();
    if let Some(entry) = table.find(address, &text) {
        let place = entry.place.clone();
        drop(table);
        drop(held);
        return Ok(place);
    }
    // SAFETY: the dict is alive — the caller holds it — and the id is one
    // cpython gave this agent. watching is a bit set in the dict, and runs
    // nothing
    let status = unsafe { ffi::PyDict_Watch(id, dict.as_ptr()) };
    assert_eq!(
        status, 0,
        "watching a dict with a watcher id cpython handed out cannot fail"
    );
    table.minted += 1;
    let place = bpd_core::watch::Place {
        id: format!("place-{}", table.minted),
        key: text,
        holder,
    };
    table.places.insert(
        place.id.clone(),
        Entry {
            place: place.clone(),
            dict: address,
            key: held,
        },
    );
    Ok(place)
}

/// replace the data breakpoint set, and say how each resolved
///
/// a place the new set leaves out is forgotten, and its dict is no longer
/// watched unless another place is on it. the places a client asked about and
/// did not set go the same way, which is what keeps a client that asks about
/// every variable it shows from watching all of them
#[expect(
    unsafe_code,
    reason = "`PyDict_Unwatch` is the C call that stops the watcher seeing a dict"
)]
pub(crate) fn apply(python: Python<'_>, requests: Vec<DataBreakpoint>) -> PyResult<Vec<Resolved>> {
    // compiled before the lock is taken, because compiling runs the
    // interpreter — see the module note
    let existing: Vec<(DataBreakpoint, Arc<conditions::Plan>)> = table()
        .armed
        .iter()
        .map(|armed| (armed.request.clone(), Arc::clone(&armed.plan)))
        .collect();
    let mut compiled = Vec::with_capacity(requests.len());
    for request in &requests {
        let kept = existing
            .iter()
            .find(|(old, plan)| old.place == request.place && plan.same_as(request))
            .map(|(_, plan)| Arc::clone(plan));
        compiled.push(match kept {
            Some(plan) => Ok(plan),
            None => conditions::Plan::watching(python, request).map(Arc::new),
        });
    }
    drop(existing);

    let id = *WATCHER.lock().expect(HELD_FOR);
    let (resolved, forgotten, dropped_plans) = {
        let mut table = table();
        let mut resolved = Vec::with_capacity(requests.len());
        let mut armed = Vec::new();
        for (request, plan) in requests.into_iter().zip(compiled) {
            let binding = if request.access != WatchAccess::Write {
                Binding::Unbound {
                    reason: Unbound::ReadsAreNotSeen {
                        access: request.access,
                    },
                }
            } else if let Some(place) = table.freed.get(&request.place) {
                Binding::Unbound {
                    reason: Unbound::PlaceFreed {
                        place: place.clone(),
                    },
                }
            } else if let Some(entry) = table.places.get(&request.place) {
                match plan {
                    Ok(plan) => {
                        let binding = Binding::Watching {
                            place: entry.place.clone(),
                            evaluation: plan.evaluation(),
                        };
                        armed.push(Armed {
                            request: request.clone(),
                            plan,
                        });
                        binding
                    }
                    Err(reason) => Binding::Unbound { reason },
                }
            } else {
                Binding::Unbound {
                    reason: Unbound::NoSuchPlace {
                        place: request.place.clone(),
                    },
                }
            };
            resolved.push(Resolved {
                id: request.id,
                binding,
                waiting_for: None,
            });
        }

        let wanted: Vec<String> = armed
            .iter()
            .map(|armed| armed.request.place.clone())
            .collect();
        let dropped_plans = std::mem::replace(&mut table.armed, armed);
        table.freed.retain(|id, _| wanted.contains(id));
        let leaving: Vec<String> = table
            .places
            .keys()
            .filter(|id| !wanted.contains(id))
            .cloned()
            .collect();
        let mut forgotten = Vec::with_capacity(leaving.len());
        for place in leaving {
            let entry = table
                .places
                .remove(&place)
                .expect("the id was read out of this table under the same lock");
            if !table.watches(entry.dict) {
                let id = id.unwrap_or_else(|| {
                    unreachable!("a place is only minted once a watcher id was taken")
                });
                // SAFETY: the dict is alive. its death would have taken this
                // entry out of the table first, under this lock — and a death
                // on another thread waits for the lock with the dict's memory
                // still its own. unwatching is a bit cleared in the dict, and
                // runs nothing
                let status = unsafe { ffi::PyDict_Unwatch(id, entry.dict as *mut ffi::PyObject) };
                assert_eq!(
                    status, 0,
                    "unwatching a live dict with the id that watched it cannot fail"
                );
            }
            forgotten.push(entry);
        }
        SET.store(!table.armed.is_empty(), Ordering::Relaxed);
        (resolved, forgotten, dropped_plans)
    };
    drop(forgotten);
    drop(dropped_plans);
    session::refresh_events(python)?;
    Ok(resolved)
}

/// give the table up in a forked child
///
/// a place is named by the process that minted it, and the child's session
/// was not given any. the dicts it inherited watched are unwatched when the
/// table can be taken, and the table is replaced either way: a lock held by a
/// thread the fork did not copy is one this process would wait on for ever
///
/// called from the fork's `after_in_child`, with the interpreter attached, so
/// the references the forking thread's landing held are given up at once
#[cfg(unix)]
#[expect(
    unsafe_code,
    reason = "`PyDict_Unwatch` is the C call that stops the watcher seeing a dict"
)]
pub(crate) fn abandon() {
    let landings = LANDINGS.with(|landings| std::mem::take(&mut *landings.borrow_mut()));
    drop(landings);
    let id = *WATCHER.lock().expect(HELD_FOR);
    if let (Some(id), Ok(mut table)) = (id, TABLE.get().try_lock()) {
        for entry in table.places.values() {
            // SAFETY: as in `apply` — a live place is a live dict
            let status = unsafe { ffi::PyDict_Unwatch(id, entry.dict as *mut ffi::PyObject) };
            debug_assert_eq!(status, 0, "unwatching a live dict cannot fail");
        }
        table.places.clear();
        table.armed.clear();
    }
    TABLE.abandon();
    LANDING_CODES.abandon();
    SET.store(false, Ordering::Relaxed);
    PENDING.store(0, Ordering::Relaxed);
}
