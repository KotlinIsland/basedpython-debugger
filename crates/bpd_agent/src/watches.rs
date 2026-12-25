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
//! to be shown
//!
//! ## nothing in the callback lets the thread go
//!
//! the rule the callback is written to is that **nothing it does can detach
//! the thread or stop the world**. a thread that detaches on a free-threaded
//! build — to stop the world, or to wait for a contended `PyMutex` or another
//! object's critical section — suspends every critical section it holds, the
//! mutation's included, and another thread then writes a dict whose own write
//! is half made. measured: arming the landing from the callback, which stops
//! the world there, segfaulted 3.14t and 3.15t with two threads writing
//! watched keys while three more churned the same dict
//!
//! what in cpython can detach, and what the callback does instead:
//!
//! - `sys.monitoring.set_local_events` calls `_PyEval_StopTheWorld`. on a build
//!   with the gil that is a no-op and nothing in arming lets the gil go, so the
//!   landing is armed in the callback, which is what has it land on the very
//!   next instruction. on a free-threaded build it is armed before any write
//!   is made — see below
//! - attribute lookup can miss the type cache and take its `PyMutex`, and can
//!   run a `__getattribute__`: the callback looks nothing up by name
//! - `PyFrame_GetCode` and `PyFrame_GetLasti` take the frame's critical section
//!   on 3.15: where the write was made is read from the frame's own data with
//!   `PyUnstable_InterpreterFrame_GetCode` and `_GetLine`, which take nothing —
//!   see [`crate::interpframe::running`]
//! - `PyUnicode_AsUTF8AndSize` takes the string's critical section the first
//!   time it is asked: no text is read out of the program's objects. a file
//!   and a function are read later, by the thread that tells the client
//! - running python at all — a key's `__eq__`, an `__del__`, the unraisable
//!   hook — can do any of these. no key's comparison is called (see
//!   [`same_key`]), no reference the callback gives up is the last one, and
//!   nothing is reported through the unraisable hook. pyo3's `Python::attach`
//!   is not used either, because attaching gives up the references pyo3 had
//!   deferred, and one of those can be the last
//!
//! what it does do is compare pointers, type slots and two `str` by their code
//! points, walk a dict with `PyDict_Next`, read one field of the thread's state
//! ([`crate::muted`]), take this module's own locks — under which nothing that
//! waits for the interpreter is ever done — and write to the engine's socket,
//! which waits for nothing of the interpreter's
//!
//! ## a free-threaded build arms every instruction ahead of the write
//!
//! there the callback cannot arm the frame that wrote, and nothing armed later
//! is in time: a landing armed by another thread once the callback returned
//! was measured landing several writes late, or at the frame's return, on
//! 3.14t — with a condition then answered against locals the frame had moved
//! past, and a hit count counting one hit for many writes. so while a data
//! breakpoint is set, or a landing waits, a free-threaded build has
//! `INSTRUCTION` armed for the whole program, set by the session where
//! stopping the world is allowed, and a write lands on the next instruction
//! exactly as it does with the gil. that is one native call per instruction on
//! every thread for as long as one is set, which is the price of an answer
//! that is true — the same one gdb pays for a watchpoint it has no hardware
//! for. `INSTRUCTION` is never answered with `DISABLE` while one is set or a
//! landing waits, so nothing a landing needs is ever forgotten
//!
//! ## a write no thread can be held for is said
//!
//! told unprompted, as a [`bpd_core::Unheld`], rather than dropped:
//!
//! - a write with no python frame — a thread started on a builtin, an `atexit`
//!   handler that is one. there is nowhere to hold it
//! - a write inside a profile or trace hook or a `sys.monitoring` callback.
//!   cpython raises no event on a thread inside one, so the frame that wrote
//!   is never seen again, and the frame the hook returns to cannot be named
//!   from inside it
//! - a mutation whose key bpd cannot compare with the watched one without
//!   running the program's own `__eq__` — see [`same_key`]
//! - a write whose code cpython would not instrument, which is the interpreter
//!   out of memory
//!
//! ## what is not a write
//!
//! - storing the object a key already holds. the dict path does not report it
//!   and the inline values path does, so the rule is applied here, once: a
//!   write is a change of **which object** the key holds
//! - a write bpd made: a condition, an evaluation, a `setVariable`, a value
//!   rendered for a stop, anything on a thread bpd holds or on a thread of the
//!   agent's own
//! - a write on a thread whose frames bpd is forcing out for a restart — no
//!   breakpoint fires there either
//! - the collector clearing a dict nothing reaches. it is cleared and then
//!   freed in the same collection, before the frame it ran in goes on, and the
//!   free is what is said: the place is gone, and every breakpoint on it is
//!   told unbound
//!
//! ## the values a write kept outlive the stop
//!
//! what a key held before a write can be the last reference to it, and letting
//! it go runs its `__del__`. that is let go of after the thread is let go,
//! never while the stop is being made: a finaliser run in the middle of one
//! would change the place after the stop had said what it holds. a write the
//! finaliser makes is the program's, and it lands in the frame that was held —
//! the frame the finaliser ran in raises no event, because it ran inside one
//! of bpd's callbacks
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
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicUsize, Ordering};
use std::sync::{Arc, MutexGuard, OnceLock};

use bpd_core::{
    Binding, Change, DataBreakpoint, Detail, Holder, PythonError, Resolved, StopReason, Unbound,
    Unheld, Unholdable, Unwatchable, WatchAccess, Write,
};
use bpd_protocol::message::FromAgent;
use pyo3::ffi;
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyString};

use crate::cells::ForkCell;
use crate::conditions::{self, capture};
use crate::values::Reader;
use crate::{attach, events, interpframe, muted, places, session, sources};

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

// `threading.get_ident()` without the call through the interpreter. see
// `declare_the_thread_ident` in `build.rs`
include!(concat!(env!("OUT_DIR"), "/thread_ident.rs"));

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
///
/// [`NO_WATCHER`] before that. read without a lock, because a forked child reads it
static WATCHER: AtomicI32 = AtomicI32::new(NO_WATCHER);

/// cpython numbers its watchers from nothing up
const NO_WATCHER: c_int = -1;

/// taken by the thread that asks cpython for the watcher, so that only one does
static ASKING: ForkCell<()> = ForkCell::new(|| ());

/// every place minted, every data breakpoint set, and the places that died
static TABLE: ForkCell<Table> = ForkCell::new(Table::empty);

/// whether any data breakpoint is set, readable without the table's lock
static SET: AtomicBool = AtomicBool::new(false);

/// how many landings are armed across every thread
static PENDING: AtomicUsize = AtomicUsize::new(0);

/// the code objects a landing has armed `INSTRUCTION` on, and how many
/// landings are waiting in each
static LANDING_CODES: ForkCell<BTreeMap<usize, (Py<PyAny>, usize)>> = ForkCell::new(BTreeMap::new);

/// what the callback could not do itself, for [`deliver`]
static LEFT: ForkCell<Left> = ForkCell::new(Left::empty);

thread_local! {
    /// the writes this thread made that have not been reported yet, one entry
    /// per frame they were made in
    static LANDINGS: RefCell<Vec<Landing>> = const { RefCell::new(Vec::new()) };
    /// whether this thread is bpd's — held in a stop, or one of the agent's
    /// own — so that what it writes is not the program writing
    static BPDS: Cell<bool> = const { Cell::new(false) };
    /// whether this thread is inside the callback already
    static INSIDE: Cell<bool> = const { Cell::new(false) };
    /// the frame and code a held write's values are being let go of in, while
    /// they are — see [`Released`]
    static RELEASING: Cell<Option<(usize, usize)>> = const { Cell::new(None) };
}

const HELD_FOR: &str = "the data breakpoint table is held only to read or replace entries, \
                        and nothing that can panic runs under it";

fn table() -> MutexGuard<'static, Table> {
    TABLE.get().lock().expect(HELD_FOR)
}

fn landing_codes() -> MutexGuard<'static, BTreeMap<usize, (Py<PyAny>, usize)>> {
    LANDING_CODES.get().lock().expect(HELD_FOR)
}

fn left() -> MutexGuard<'static, Left> {
    LEFT.get().lock().expect(HELD_FOR)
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

/// one write, from the moment it was made until it is reported
///
/// `before` and `after` are `None` for a key with no entry
struct Seen {
    place: bpd_core::watch::Place,
    change: Change,
    before: Option<Py<PyAny>>,
    after: Option<Py<PyAny>>,
    /// the code that wrote, whose file and function are read at the stop
    code: Py<PyAny>,
    line: u32,
}

/// the writes one frame made that have not been reported yet
struct Landing {
    frame: Py<PyAny>,
    code: Py<PyAny>,
    seen: Vec<Seen>,
}

/// what the callback left for a thread that can run python
struct Left {
    /// writes no thread will be held for, to be told
    notices: Vec<Notice>,
    /// whether a thread has taken what was left and is doing it now
    ///
    /// in here rather than in a lock of its own, so that a forked child —
    /// which gets a fresh one of these — is never left waiting on a delivery
    /// a thread the fork did not copy was making
    delivering: bool,
}

/// what one delivery does, taken out of [`Left`] in one go
struct Work {
    notices: Vec<Notice>,
}

impl Left {
    const fn empty() -> Self {
        Self {
            notices: Vec::new(),
            delivering: false,
        }
    }

    /// take what is waiting, unless a delivery is under way
    fn take(&mut self) -> Option<Work> {
        if self.delivering {
            return None;
        }
        self.delivering = true;
        Some(Work {
            notices: std::mem::take(&mut self.notices),
        })
    }
}

/// a delivery under way, finished when this is dropped
struct Delivering;

impl Drop for Delivering {
    fn drop(&mut self) {
        left().delivering = false;
    }
}

/// a write no thread will be held for, as the callback could gather it
struct Notice {
    breakpoints: Vec<u32>,
    place: bpd_core::watch::Place,
    change: Option<Change>,
    thread: u64,
    why: Why,
}

/// why a [`Notice`] holds no thread, with what naming it needs
enum Why {
    /// see [`Unholdable::InsideAHook`]
    InsideAHook { code: Py<PyAny>, line: u32 },
    /// see [`Unholdable::KeyUnjudged`]: the type of the key
    KeyUnjudged { kind: Py<PyAny> },
    /// see [`Unholdable::NotArmed`]. what the write kept is let go of once it
    /// is told, rather than inside the mutation
    #[cfg(not(bpd_free_threaded))]
    NotArmed {
        code: Py<PyAny>,
        line: u32,
        error: PyErr,
        kept: Vec<Py<PyAny>>,
    },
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
pub(crate) fn wants_exits() -> bool {
    SET.load(Ordering::Relaxed) || PENDING.load(Ordering::Relaxed) > 0
}

/// whether the program needs `INSTRUCTION` everywhere for a data breakpoint
///
/// on a free-threaded build, for as long as it needs `PY_UNWIND`: the frame
/// that wrote cannot be armed from the callback there — see the module note
pub(crate) fn wants_every_instruction() -> bool {
    cfg!(bpd_free_threaded) && wants_exits()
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
    let _asking = ASKING.get().lock().expect(HELD_FOR);
    if let Some(id) = watcher_taken() {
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
    WATCHER.store(id, Ordering::SeqCst);
    Ok(id)
}

/// the watcher id, if cpython has given one
fn watcher_taken() -> Option<c_int> {
    let id = WATCHER.load(Ordering::SeqCst);
    (id != NO_WATCHER).then_some(id)
}

/// the dict watcher
///
/// a panic here would cross an `extern "C"` boundary and abort the program, so
/// nothing below it panics on anything the program can choose, and nothing
/// below it can fail: what the callback cannot do it leaves for [`deliver`]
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
    // and nothing is answered or stopped from here on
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
    // SAFETY: cpython calls the watcher with the interpreter attached.
    // `assume_attached` rather than `attach`, because attaching gives up the
    // references pyo3 deferred, and one of those can be the last reference to
    // an object of the program's — see the module note
    let python = unsafe { Python::assume_attached() };
    // whatever exception the mutation is carrying stays the mutation's. taken
    // with the C call rather than `PyErr::take`, which resumes a panic it finds
    // and would abort the program from here
    // SAFETY: attached, as above
    let carried = unsafe { ffi::PyErr_GetRaisedException() };
    // SAFETY: `dict`, `key` and `new_value` are borrowed references — or null,
    // by event — that live for the whole of the call
    let new_value = unsafe { Bound::from_borrowed_ptr_or_opt(python, new_value) };
    write(
        python,
        event,
        dict,
        (!key.is_null()).then_some(key),
        new_value.as_ref(),
    );
    // SAFETY: attached, and `carried` is the reference taken above or null
    unsafe { ffi::PyErr_SetRaisedException(carried) };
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
    // the keys are freed here, outside the lock — see the module note. each is
    // an exact `str` of the agent's own, whose release runs nothing
    drop(gone);
    session::announce_rebinding(resolved);
}

/// one place a mutation might have written, copied out of the table
struct Candidate<'py> {
    place: bpd_core::watch::Place,
    key: Bound<'py, PyString>,
    breakpoints: Vec<u32>,
}

/// decide whether a mutation wrote a watched place, and land it if it did
#[expect(
    unsafe_code,
    reason = "where the write was made is read with the C calls that take no \
              lock — see the module note"
)]
fn write(
    python: Python<'_>,
    event: c_int,
    dict: *mut ffi::PyObject,
    key: Option<*mut ffi::PyObject>,
    new_value: Option<&Bound<'_, PyAny>>,
) {
    let candidates = candidates(python, event, dict as usize, key);
    if candidates.is_empty() {
        return;
    }
    if conditions::evaluating() || BPDS.with(Cell::get) {
        return;
    }
    let releasing = RELEASING.with(Cell::get);
    // a finaliser bpd's own letting go ran is the one write inside a callback
    // that has a frame to land in — see [`Released`]
    let muted = releasing.is_none() && muted::here();
    let thread = thread_ident();
    // SAFETY: attached. a borrowed reference, or null for a thread running no
    // python. `PyEval_GetFrame` makes the frame object if there is none yet,
    // which allocates and runs nothing
    let frame = unsafe { ffi::PyEval_GetFrame() }.cast::<ffi::PyObject>();

    let mut seen = Vec::new();
    let mut notices = Vec::new();
    for candidate in candidates {
        let (change, before, after) =
            match judge(python, event, dict, key, new_value, &candidate.key) {
                Outcome::Elsewhere => continue,
                Outcome::Unjudged { kind } => {
                    notices.push(Notice {
                        breakpoints: candidate.breakpoints,
                        place: candidate.place,
                        change: None,
                        thread,
                        why: Why::KeyUnjudged {
                            kind: kind.unbind(),
                        },
                    });
                    continue;
                }
                Outcome::Wrote {
                    change,
                    before,
                    after,
                } => (change, before, after),
            };
        if frame.is_null() {
            // told from here, rather than left: a write with no frame is also
            // what an `atexit` handler makes, after which no thread of the
            // agent's own can attach to tell it
            attach::send(&FromAgent::Unheld {
                unheld: Unheld {
                    breakpoints: candidate.breakpoints,
                    place: candidate.place,
                    change: Some(change),
                    thread,
                    why: Unholdable::NoFrame,
                },
            });
            continue;
        }
        let data = interpframe::running(frame);
        // SAFETY: `data` is the running frame's own, and both calls read it and
        // take nothing. the code is a new reference
        let (code, line) = unsafe {
            (
                Bound::from_owned_ptr(python, ffi::PyUnstable_InterpreterFrame_GetCode(data)),
                ffi::PyUnstable_InterpreterFrame_GetLine(data),
            )
        };
        // `-1` is an instruction the line table gives no line, which a frame's
        // `f_lineno` reports as `None` — and `frames::line_now` as `0`
        let line = u32::try_from(line).unwrap_or(0);
        if muted {
            notices.push(Notice {
                breakpoints: candidate.breakpoints,
                place: candidate.place,
                change: Some(change),
                thread,
                why: Why::InsideAHook {
                    code: code.unbind(),
                    line,
                },
            });
            continue;
        }
        seen.push(Seen {
            place: candidate.place,
            change,
            before: before.map(Bound::unbind),
            after: after.map(Bound::unbind),
            code: code.unbind(),
            line,
        });
    }

    if !seen.is_empty() {
        let (frame, code) = match releasing {
            // SAFETY: the guard that set these holds both for as long as they
            // are set
            Some((frame, code)) => unsafe {
                (
                    Bound::from_borrowed_ptr(python, frame as *mut ffi::PyObject),
                    Bound::from_borrowed_ptr(python, code as *mut ffi::PyObject),
                )
            },
            // SAFETY: the running frame, checked non-null above for every write
            // that reached `seen`
            None => unsafe {
                (
                    Bound::from_borrowed_ptr(python, frame),
                    seen[0].code.bind(python).clone(),
                )
            },
        };
        notices.extend(record(python, &frame, &code, seen));
    }
    if !notices.is_empty() {
        left().notices.extend(notices);
        crate::unheld::deliver_watches();
    }
}

/// the places on this dict that a mutation of it may have written
///
/// only places with a breakpoint on them: a place minted and never set is
/// watched for its death and for nothing else
fn candidates(
    python: Python<'_>,
    event: c_int,
    dict: usize,
    key: Option<*mut ffi::PyObject>,
) -> Vec<Candidate<'_>> {
    let table = table();
    let mut found = Vec::new();
    for entry in table.places.values().filter(|entry| entry.dict == dict) {
        let breakpoints: Vec<u32> = table
            .armed
            .iter()
            .filter(|armed| armed.request.place == entry.place.id)
            .map(|armed| armed.request.id)
            .collect();
        if breakpoints.is_empty() {
            continue;
        }
        let maybe = match event {
            ADDED | MODIFIED | DELETED => {
                key.is_some_and(|key| same_key(key, entry.key.bind(python)) != Judged::Other)
            }
            CLEARED | CLONED => true,
            _ => false,
        };
        if maybe {
            found.push(Candidate {
                place: entry.place.clone(),
                // a new reference under the lock, which frees nothing. it is
                // given up after the lock is, and the table's own keeps it alive
                key: entry.key.bind(python).clone(),
                breakpoints,
            });
        }
    }
    found
}

/// what a mutation did to one place
enum Outcome<'py> {
    /// nothing: the mutation was of another key, or stored the object the key
    /// already held
    Elsewhere,
    /// it wrote the place. `None` is a key with no entry
    Wrote {
        change: Change,
        before: Option<Bound<'py, PyAny>>,
        after: Option<Bound<'py, PyAny>>,
    },
    /// whether it wrote the place is the program's `__eq__` to decide. the
    /// type of the key that would decide it
    Unjudged { kind: Bound<'py, PyAny> },
}

/// what one mutation did to one watched place
fn judge<'py>(
    python: Python<'py>,
    event: c_int,
    dict: *mut ffi::PyObject,
    key: Option<*mut ffi::PyObject>,
    new_value: Option<&Bound<'py, PyAny>>,
    watched: &Bound<'py, PyString>,
) -> Outcome<'py> {
    let the_key = || {
        key.unwrap_or_else(|| {
            unreachable!("cpython names the key of every addition, change and deletion")
        })
    };
    let stored = || match new_value {
        Some(value) => value.clone(),
        None => unreachable!("cpython passes the new value of every addition and change"),
    };
    match event {
        ADDED => {
            let key = the_key();
            match same_key(key, watched) {
                Judged::Same => Outcome::Wrote {
                    change: Change::Added,
                    before: None,
                    after: Some(stored()),
                },
                Judged::Other => Outcome::Elsewhere,
                // a key the program compares, added to a dict the place has an
                // entry in: had the two been equal, the dict would have changed
                // that entry rather than add another
                Judged::Unjudged => match lookup(python, dict, watched, None).0 {
                    Looked::Found { .. } => Outcome::Elsewhere,
                    Looked::Absent | Looked::Unknown { .. } => Outcome::Unjudged {
                        kind: type_of(python, key),
                    },
                },
            }
        }
        MODIFIED | DELETED => {
            let key = the_key();
            let judged = same_key(key, watched);
            if judged == Judged::Other {
                return Outcome::Elsewhere;
            }
            let probe = (judged == Judged::Unjudged).then_some(key);
            let (looked, probe_stored) = lookup(python, dict, watched, probe);
            match (judged, looked) {
                (_, Looked::Unknown { kind }) => Outcome::Unjudged { kind },
                (Judged::Same, Looked::Found { value }) => {
                    if event == DELETED {
                        return Outcome::Wrote {
                            change: Change::Deleted,
                            before: Some(value),
                            after: None,
                        };
                    }
                    let after = stored();
                    // the one rule across every path cpython stores by: storing
                    // the object the key already holds is not a write. the dict
                    // path does not report one and the inline values path does
                    if value.is(&after) {
                        return Outcome::Elsewhere;
                    }
                    Outcome::Wrote {
                        change: Change::Modified,
                        before: Some(value),
                        after: Some(after),
                    }
                }
                (Judged::Same, Looked::Absent) => unreachable!(
                    "a change or deletion is of an entry the dict holds, under a key \
                     equal to this one — a key bpd judges equal to the watched one is \
                     found by the walk, and one it cannot judge makes the walk unknown"
                ),
                // the place has no entry, so the one changed is another's
                (Judged::Unjudged, Looked::Absent) => Outcome::Elsewhere,
                // the key is itself stored, under an entry that is not the
                // place's: a dict finds a key it holds by identity before it
                // compares anything
                (Judged::Unjudged, Looked::Found { .. }) if probe_stored => Outcome::Elsewhere,
                (Judged::Unjudged, Looked::Found { .. }) => Outcome::Unjudged {
                    kind: type_of(python, key),
                },
                (Judged::Other, _) => unreachable!("a key judged another's returned above"),
            }
        }
        CLEARED => match lookup(python, dict, watched, None).0 {
            Looked::Absent => Outcome::Elsewhere,
            Looked::Found { value } => Outcome::Wrote {
                change: Change::Cleared,
                before: Some(value),
                after: None,
            },
            Looked::Unknown { kind } => Outcome::Unjudged { kind },
        },
        // cpython passes the dict being copied in the key's place, and only
        // ever clones into an empty dict
        CLONED => match lookup(python, the_key(), watched, None).0 {
            Looked::Absent => Outcome::Elsewhere,
            Looked::Found { value } => Outcome::Wrote {
                change: Change::Cloned,
                before: None,
                after: Some(value),
            },
            Looked::Unknown { kind } => Outcome::Unjudged { kind },
        },
        other => unreachable!(
            "`PyDict_WatchEvent` has six members on every supported cpython, and \
             {other} is not one of them"
        ),
    }
}

/// `threading.get_ident()` of this thread, without calling through the
/// interpreter
#[expect(unsafe_code, reason = "see `declare_the_thread_ident` in `build.rs`")]
#[allow(
    clippy::useless_conversion,
    reason = "a C `unsigned long` is 64 bits on unix and 32 on windows"
)]
fn thread_ident() -> u64 {
    // SAFETY: a C call that reads this thread's identity and runs nothing
    u64::from(unsafe { PyThread_get_thread_ident() })
}

/// the type of an object, as a reference of its own
#[expect(unsafe_code, reason = "`Py_TYPE` is a read of the object's header")]
fn type_of(python: Python<'_>, object: *mut ffi::PyObject) -> Bound<'_, PyAny> {
    // SAFETY: a live object, whose type lives at least as long as it does
    unsafe { Bound::from_borrowed_ptr(python, ffi::Py_TYPE(object).cast::<ffi::PyObject>()) }
}

/// how a key compares with a watched one
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Judged {
    /// a dict takes the two for the same key
    Same,
    /// a dict takes the two for different keys
    Other,
    /// the program's own `__eq__` or `__hash__` decides
    Unjudged,
}

/// the slots a key is judged by
struct Slots {
    /// `str`'s own hash
    str_hash: usize,
    /// `str`'s own comparison
    str_compare: usize,
    /// comparisons that answer `NotImplemented` to a `str`, so that a key of a
    /// type with one is never equal to the watched key: `object`'s, which
    /// every type that defines no `__eq__` inherits, and those of `int`,
    /// `float`, `complex`, `bytes`, `tuple`, `set` and `frozenset`. measured in
    /// cpython's `Objects/`: each returns `NotImplemented` for an operand of
    /// another type
    never_a_str: Vec<usize>,
}

static SLOTS: OnceLock<Slots> = OnceLock::new();

/// read the slots, once
#[expect(
    unsafe_code,
    reason = "`PyType_GetSlot` is the C call that reads a type's slot"
)]
fn read_slots() -> Slots {
    let slot = |kind: *mut ffi::PyTypeObject, which: c_int| -> usize {
        // SAFETY: a static builtin type, which lives for the process, and a
        // slot read, which runs nothing
        unsafe { ffi::PyType_GetSlot(kind, which) as usize }
    };
    let str_type = &raw mut ffi::PyUnicode_Type;
    Slots {
        str_hash: slot(str_type, ffi::Py_tp_hash),
        str_compare: slot(str_type, ffi::Py_tp_richcompare),
        never_a_str: [
            &raw mut ffi::PyBaseObject_Type,
            &raw mut ffi::PyLong_Type,
            &raw mut ffi::PyFloat_Type,
            &raw mut ffi::PyComplex_Type,
            &raw mut ffi::PyBytes_Type,
            &raw mut ffi::PyTuple_Type,
            &raw mut ffi::PySet_Type,
            &raw mut ffi::PyFrozenSet_Type,
        ]
        .into_iter()
        .map(|kind| slot(kind, ffi::Py_tp_richcompare))
        .collect(),
    }
}

/// whether a type hashes and compares its `str` the way `str` does
///
/// `None` for a type that is not a `str` at all
#[expect(
    unsafe_code,
    reason = "`PyType_GetSlot` and `PyType_IsSubtype` read a type and run nothing"
)]
fn compared_as_str(kind: *mut ffi::PyTypeObject) -> Option<bool> {
    let slots = SLOTS.get_or_init(read_slots);
    // SAFETY: a live type, and two reads of it
    unsafe {
        if ffi::PyType_IsSubtype(kind, &raw mut ffi::PyUnicode_Type) == 0 {
            return None;
        }
        Some(
            ffi::PyType_GetSlot(kind, ffi::Py_tp_hash) as usize == slots.str_hash
                && ffi::PyType_GetSlot(kind, ffi::Py_tp_richcompare) as usize == slots.str_compare,
        )
    }
}

/// how the key a mutation names compares with a watched key
///
/// the dict's own rule is a hash and then identity or `__eq__`, and this is
/// that rule where it can be applied without running anything. a `str` that
/// hashes and compares as `str` does — the exact type, or a subclass that
/// overrides neither — is the watched key exactly when its code points are.
/// a key whose comparison answers `NotImplemented` to a `str` never is. any
/// other key is compared by the program's own code, which is not run inside a
/// mutation of a dict, and is [`Judged::Unjudged`]
#[expect(
    unsafe_code,
    reason = "a key is judged by its type's slots and, for two `str`, by \
              `PyUnicode_Compare`, which reads their code points and runs nothing"
)]
fn same_key(key: *mut ffi::PyObject, watched: &Bound<'_, PyString>) -> Judged {
    if key == watched.as_ptr() {
        return Judged::Same;
    }
    // SAFETY: a live object, whose header is read
    let kind = unsafe { ffi::Py_TYPE(key) };
    match compared_as_str(kind) {
        Some(true) => {
            // SAFETY: both are `str` — the key by its type, checked above, and
            // the watched key as the exact `str` the agent made it — so the
            // comparison cannot fail
            if unsafe { ffi::PyUnicode_Compare(key, watched.as_ptr()) } == 0 {
                Judged::Same
            } else {
                Judged::Other
            }
        }
        Some(false) => Judged::Unjudged,
        None => {
            let slots = SLOTS.get_or_init(read_slots);
            // SAFETY: a slot read of a live type
            let compare = unsafe { ffi::PyType_GetSlot(kind, ffi::Py_tp_richcompare) } as usize;
            if slots.never_a_str.contains(&compare) {
                Judged::Other
            } else {
                Judged::Unjudged
            }
        }
    }
}

/// what a walk of a dict found for the watched key
enum Looked<'py> {
    /// the entry whose key is the watched one
    Found { value: Bound<'py, PyAny> },
    /// no entry has the watched key
    Absent,
    /// no entry's key is judged the watched one, and one of them is a key the
    /// program compares. the type of the first
    Unknown { kind: Bound<'py, PyAny> },
}

/// what a dict holds for the watched key, as a write finds it, and whether
/// `probe` is itself one of its keys
///
/// the dict still holds the old value: a watcher is called before the
/// mutation it reports. its entries are **walked**, and each key judged as
/// [`same_key`] judges them, rather than the key being looked up: cpython's
/// lookup calls a stored key's `__eq__`, which is the program's code run
/// inside a mutation that is half made
///
/// an entry judged the watched key wins over one the program compares. the
/// two only stand in one dict with equal hashes when the program's `__eq__`
/// said they differed when the second was stored — and that is what it is
/// taken to say now. a comparison that answers differently over time is not
/// one a dict can be read by either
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
fn lookup<'py>(
    python: Python<'py>,
    dict: *mut ffi::PyObject,
    watched: &Bound<'py, PyString>,
    probe: Option<*mut ffi::PyObject>,
) -> (Looked<'py>, bool) {
    // SAFETY: a live object, whose type is read
    assert!(
        unsafe { ffi::PyDict_Check(dict) } != 0,
        "cpython only watches dicts, and only clones from one"
    );
    let mut position: ffi::Py_ssize_t = 0;
    let mut stored: *mut ffi::PyObject = std::ptr::null_mut();
    let mut value: *mut ffi::PyObject = std::ptr::null_mut();
    let mut found = None;
    let mut unjudged = None;
    let mut probe_stored = false;
    // SAFETY: `dict` is a live dict, guarded as above. `PyDict_Next` hands out
    // borrowed references to its entries, which live while the dict is
    // unchanged — and it does not change until this callback returns
    while unsafe { ffi::PyDict_Next(dict, &raw mut position, &raw mut stored, &raw mut value) } != 0
    {
        if probe == Some(stored) {
            probe_stored = true;
        }
        if found.is_some() {
            continue;
        }
        match same_key(stored, watched) {
            // SAFETY: a borrowed reference to a live entry, see above
            Judged::Same => found = Some(unsafe { Bound::from_borrowed_ptr(python, value) }),
            Judged::Unjudged if unjudged.is_none() => unjudged = Some(type_of(python, stored)),
            Judged::Unjudged | Judged::Other => {}
        }
        if found.is_some() && probe.is_none() {
            break;
        }
    }
    let looked = match (found, unjudged) {
        (Some(value), _) => Looked::Found { value },
        (None, Some(kind)) => Looked::Unknown { kind },
        (None, None) => Looked::Absent,
    };
    (looked, probe_stored)
}

/// add writes to this thread's landing in `frame`, arming one if it is the
/// first
///
/// armed here on a build with the gil, and what cpython refused to arm is
/// added to `notices`. a free-threaded build already has every instruction
/// armed — see the module note
fn record(
    python: Python<'_>,
    frame: &Bound<'_, PyAny>,
    code: &Bound<'_, PyAny>,
    seen: Vec<Seen>,
) -> Vec<Notice> {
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
        return Vec::new();
    }
    PENDING.fetch_add(1, Ordering::Relaxed);
    #[cfg(not(bpd_free_threaded))]
    {
        // a new reference under the lock, which frees nothing
        landing_codes()
            .entry(code.as_ptr() as usize)
            .and_modify(|counted| counted.1 += 1)
            .or_insert_with(|| (code.clone().unbind(), 1));
        arm(python, frame, code)
    }
    #[cfg(bpd_free_threaded)]
    Vec::new()
}

/// arm the landing just recorded in `frame`
///
/// on a build with the gil, here: `_PyEval_StopTheWorld` is a no-op there and
/// nothing in `set_local_events` lets the gil go, so arming lets nothing else
/// run in the middle of the mutation — and it lands on the next instruction
#[cfg(not(bpd_free_threaded))]
fn arm(python: Python<'_>, frame: &Bound<'_, PyAny>, code: &Bound<'_, PyAny>) -> Vec<Notice> {
    let Err(error) = session::refresh_code(python, code) else {
        return Vec::new();
    };
    // nothing will raise the event the landing waits for, so it is taken back
    // and every write in it is told instead
    let taken = LANDINGS.with(|landings| {
        let mut landings = landings.borrow_mut();
        let at = landings
            .iter()
            .position(|landing| landing.frame.bind(python).is(frame))
            .expect("the landing was recorded on this thread a moment ago");
        landings.remove(at)
    });
    PENDING.fetch_sub(1, Ordering::Relaxed);
    uncount(python, &taken);
    let thread = thread_ident();
    let breakpoints = |place: &str| -> Vec<u32> {
        table()
            .armed
            .iter()
            .filter(|armed| armed.request.place == place)
            .map(|armed| armed.request.id)
            .collect()
    };
    taken
        .seen
        .into_iter()
        .map(|seen| Notice {
            breakpoints: breakpoints(&seen.place.id),
            place: seen.place,
            change: Some(seen.change),
            thread,
            why: Why::NotArmed {
                code: seen.code,
                line: seen.line,
                error: error.clone_ref(python),
                kept: seen.before.into_iter().chain(seen.after).collect(),
            },
        })
        .collect()
}

/// do what the callback left: tell what no thread will be held for
///
/// called by [`crate::unheld`]'s thread, and by the main thread as the program
/// ends — after which the thread cannot attach to do it
pub(crate) fn deliver(python: Python<'_>) {
    // one delivery at a time, and one that finds another under way waits for
    // it: a stop delivers before it is made, and what it is waiting for was
    // made before the stop was. waited for with the interpreter let go,
    // because the delivery under way needs it
    let work = python.detach(|| {
        loop {
            if let Some(work) = left().take() {
                break work;
            }
            std::thread::sleep(std::time::Duration::from_micros(200));
        }
    });
    let delivering = Delivering;
    // what a write kept is let go of after the delivery is over: a finaliser
    // is the program's code, and one that reached a breakpoint here would wait
    // for this delivery to end
    let mut kept = Vec::new();
    for notice in work.notices {
        let (unheld, values) = told(python, notice);
        attach::send(&FromAgent::Unheld { unheld });
        kept.extend(values);
    }
    drop(delivering);
    drop(kept);
}

/// a notice as the client is told it, and what the write kept
fn told(python: Python<'_>, notice: Notice) -> (Unheld, Vec<Py<PyAny>>) {
    let (why, kept) = match notice.why {
        Why::InsideAHook { code, line } => {
            let (file, line, function) = named(python, &code, line);
            (
                Unholdable::InsideAHook {
                    file,
                    line,
                    function,
                },
                Vec::new(),
            )
        }
        Why::KeyUnjudged { kind } => (
            Unholdable::KeyUnjudged {
                kind: places::qualified(
                    kind.bind(python)
                        .cast::<pyo3::types::PyType>()
                        .expect("what the callback keeps as a key's kind is the key's type"),
                )
                .unwrap_or_else(|error| {
                    format!(
                        "type whose name could not be read: {}",
                        capture(python, &error)
                    )
                }),
            },
            Vec::new(),
        ),
        #[cfg(not(bpd_free_threaded))]
        Why::NotArmed {
            code,
            line,
            error,
            kept: values,
        } => {
            let (file, line, function) = named(python, &code, line);
            (
                Unholdable::NotArmed {
                    file,
                    line,
                    function,
                    error: capture(python, &error),
                },
                values,
            )
        }
    };
    (
        Unheld {
            breakpoints: notice.breakpoints,
            place: notice.place,
            change: notice.change,
            thread: notice.thread,
            why,
        },
        kept,
    )
}

/// the file, line and function a code object wrote at, mapped as a frame's are
fn named(python: Python<'_>, code: &Py<PyAny>, line: u32) -> (String, u32, String) {
    let code = code.bind(python);
    let text = |name: &str| -> String {
        code.getattr(name)
            .expect("`co_filename` and `co_qualname` are members of every code object")
            .cast_into::<PyString>()
            .expect("`co_filename` and `co_qualname` are `str` on every code object")
            .to_string_lossy()
            .into_owned()
    };
    let file = crate::frames::filename(code)
        .expect("`co_filename` is a `str` on every code object, and spelling one with `backslashreplace` cannot fail");
    let at = sources::locate(file, line);
    (at.file, at.line, text("co_qualname"))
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
    // a free-threaded build armed no code for it — see the module note
    #[cfg(not(bpd_free_threaded))]
    {
        uncount(python, &landing);
        session::refresh_code(python, landing.code.bind(python))?;
    }
    disarm(python)?;
    Ok(Some(landing))
}

/// stop counting a landing against the code it armed
#[cfg(not(bpd_free_threaded))]
fn uncount(python: Python<'_>, landing: &Landing) {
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
    // the landing holds the code too, so this frees nothing
    drop(freed);
}

/// take a landing's `INSTRUCTION` off, unless another landing still waits
/// for it
fn disarm(python: Python<'_>) -> PyResult<()> {
    PENDING.fetch_sub(1, Ordering::Relaxed);
    if PENDING.load(Ordering::Relaxed) == 0 && !SET.load(Ordering::Relaxed) {
        session::refresh_events(python)?;
    }
    Ok(())
}

/// whether the frame a landing is taken in runs again
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Frame {
    /// it goes on from here: a line, an instruction, a suspension it will be
    /// resumed from
    GoesOn,
    /// it is being left by an exception, and raises nothing after this
    Leaving,
}

/// the values a landing kept for its writes, let go of when this is dropped
///
/// dropped once the thread is going on, never while it is held — see the
/// module note. a finaliser that runs as they go is the program's code, inside
/// one of bpd's callbacks, and what it writes lands in the frame they were
/// kept in when that frame goes on. one that is being left by an exception
/// raises nothing more to land at, so the write is told as one made inside a
/// callback — which it was
#[must_use = "what a write kept is let go of when this is dropped, which is \
              after the stop the write made"]
pub(crate) struct Released {
    /// the frame and code a finaliser's write lands in, when there is one
    landing: Option<(Py<PyAny>, Py<PyAny>)>,
    kept: Vec<Py<PyAny>>,
}

impl Released {
    const fn nothing() -> Self {
        Self {
            landing: None,
            kept: Vec::new(),
        }
    }
}

impl Drop for Released {
    fn drop(&mut self) {
        if self.kept.is_empty() {
            return;
        }
        let landing = self
            .landing
            .as_ref()
            .map(|(frame, code)| (frame.as_ptr() as usize, code.as_ptr() as usize));
        let was = RELEASING.with(|releasing| releasing.replace(landing));
        drop(std::mem::take(&mut self.kept));
        RELEASING.with(|releasing| releasing.set(was));
    }
}

/// the running frame is where a write of this thread's lands, if it is
///
/// called from `LINE`, `INSTRUCTION` and `PY_UNWIND`. what comes back is the reason to hold the thread
/// for — the caller takes off whatever else the thread had armed before holding
/// it, as it does for a breakpoint — and the values the writes kept, which the
/// caller lets go of after the hold
pub(crate) fn reached(
    python: Python<'_>,
    thread: u64,
    taken_in: Frame,
) -> PyResult<(Option<StopReason>, Released)> {
    let Some(landing) = take_landing(python)? else {
        return Ok((None, Released::nothing()));
    };
    let Landing { frame, code, seen } = landing;
    let reason = decide(python, thread, frame.bind(python), &seen)?;
    let mut released = Released {
        landing: (taken_in == Frame::GoesOn).then_some((frame, code)),
        kept: Vec::new(),
    };
    for seen in seen {
        released
            .kept
            .extend(seen.before.into_iter().chain(seen.after));
    }
    Ok((reason, released))
}

/// what the writes of one landing hold the thread for, if anything
fn decide(
    python: Python<'_>,
    thread: u64,
    frame: &Bound<'_, PyAny>,
    seen: &[Seen],
) -> PyResult<Option<StopReason>> {
    // the breakpoints as the set is **now**: one taken off between the write
    // and here is not a breakpoint any more. and a place whose dict was freed
    // since is gone, which its breakpoints were told: the collector clears a
    // dict nothing reaches before it frees it, and that clear is not a write of
    // the program's
    let plans: Vec<(u32, String, Arc<conditions::Plan>)> = {
        let table = table();
        let mut plans: Vec<(u32, String, Arc<conditions::Plan>)> = Vec::new();
        for seen in seen {
            if !table.places.contains_key(&seen.place.id) {
                continue;
            }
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

    let (file, line) = crate::frames::file_and_line(frame)?;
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
    // a value rendered for the stop is bpd's doing, and so is anything its
    // `__repr__` writes
    let _bpds = bpds_own();
    let mut writes = Vec::new();
    for seen in seen {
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
fn reported(python: Python<'_>, seen: &Seen) -> PyResult<Write> {
    let (file, line, function) = named(python, &seen.code, seen.line);
    let read = |kept: Option<&Py<PyAny>>| -> PyResult<bpd_core::Held> {
        Ok(match kept {
            None => bpd_core::Held::Absent,
            Some(value) => bpd_core::Held::Value {
                value: Box::new(
                    Reader::new(python, Detail::default())
                        .read(value.bind(python), &seen.place.key)?,
                ),
            },
        })
    };
    Ok(Write {
        before: read(seen.before.as_ref())?,
        after: read(seen.after.as_ref())?,
        place: seen.place.clone(),
        change: seen.change,
        file,
        line,
        function,
    })
}

/// name a place, watching its dict from now on
///
/// the same key of the same dict is the same place, whoever asks: a client
/// that asks about a variable twice is given one id and not two
///
/// refused for a key the program hashes or compares itself, and on a build
/// where what the callback reads could not be measured
#[expect(
    unsafe_code,
    reason = "`PyDict_Watch` is the C call that has the watcher see a dict, and \
              `PyUnicode_FromObject` the one that copies a `str` as an exact one"
)]
pub(crate) fn watch(
    python: Python<'_>,
    dict: &Bound<'_, PyDict>,
    key: &Bound<'_, PyString>,
    holder: Holder,
) -> PyResult<Result<bpd_core::watch::Place, Unwatchable>> {
    if !interpframe::measure(python)? {
        return Ok(Err(Unwatchable::Unmeasured {
            reason: "bpd could not find where this interpreter's frame objects keep \
                     their frame's data, which is how a write's callback reads where \
                     it was made without taking a lock"
                .to_string(),
        }));
    }
    if let Err(reason) = muted::measure(python) {
        return Ok(Err(Unwatchable::Unmeasured { reason }));
    }
    if compared_as_str(key.get_type().as_type_ptr()) == Some(false) {
        return Ok(Err(Unwatchable::KeyComparedByProgram {
            kind: places::qualified(&key.get_type())?,
        }));
    }
    let id = match watcher(python) {
        Ok(id) => id,
        Err(error) => return Ok(Err(Unwatchable::NoWatcher { error })),
    };
    let text = key.to_string_lossy().into_owned();
    let address = dict.as_ptr() as usize;
    // an exact `str` of the agent's own, the same text as the key: a subclass
    // that hashes and compares as `str` names the same entry. made before the
    // lock is taken, and dropped after it is let go when the place turns out to
    // exist already — see the module note
    // SAFETY: attached, and `key` is a live `str`
    let held: Py<PyString> = unsafe {
        Bound::from_owned_ptr_or_err(python, ffi::PyUnicode_FromObject(key.as_ptr()))?
            .cast_into::<PyString>()?
            .unbind()
    };

    let mut table = table();
    if let Some(entry) = table.find(address, &text) {
        let place = entry.place.clone();
        drop(table);
        drop(held);
        return Ok(Ok(place));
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
    Ok(Ok(place))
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

    let id = watcher_taken();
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
    offer_forgotten_instructions(python).map(|()| resolved)
}

/// have every instruction offered again, once a write may land on any of them
///
/// a landing is the writing frame's next instruction, whichever it is, and the
/// attribute breakpoints have had the interpreter forget the ones that use
/// nothing they watch. none is forgotten while a data breakpoint is set
fn offer_forgotten_instructions(python: Python<'_>) -> PyResult<()> {
    if wants_exits() && crate::attributes::armed() {
        events::restart(python)?;
    }
    Ok(())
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
    let id = watcher_taken();
    if let (Some(id), Ok(mut table)) = (id, TABLE.get().try_lock()) {
        for entry in table.places.values() {
            // SAFETY: as in `apply` — a live place is a live dict
            let status = unsafe { ffi::PyDict_Unwatch(id, entry.dict as *mut ffi::PyObject) };
            debug_assert_eq!(status, 0, "unwatching a live dict cannot fail");
        }
        table.places.clear();
        table.armed.clear();
    }
    ASKING.abandon();
    TABLE.abandon();
    LANDING_CODES.abandon();
    LEFT.abandon();
    SET.store(false, Ordering::Relaxed);
    PENDING.store(0, Ordering::Relaxed);
}
