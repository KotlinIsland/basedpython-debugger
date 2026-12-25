//! the frame's own data, reached by a layout that is measured rather than declared
//!
//! cpython will move a running frame — `frame.f_lineno = line` pops the operand
//! stack, closes what it pops and sets the instruction pointer. three things it
//! will not do, and a restart needs all of them:
//!
//! - move a frame that is **not the one executing**. it crashes rather than
//!   refuses, measured on 3.13, 3.14 and 3.15, and the frames of a stack that is
//!   to be unwound are all but one of them not executing
//! - move one with more than 21 values on its stack, or across an instruction its
//!   own walk of the code gives up on
//! - **unbind a local**. a jump binds every unbound local of the frame to `None`,
//!   so a frame moved to the top of its own body starts with names bound that a
//!   frame the interpreter had just built would not have:
//!
//! ```py
//! def f(arg):
//!     if arg == "never":
//!         cond = 1
//!     print(cond)          # a fresh call raises UnboundLocalError
//! ```
//!
//! so a restart does not ask cpython to move anything. it writes what a move is:
//! where the frame is, what is on its stack, and what its locals hold — see
//! [`Move`]. everything that can be refused is read and decided before the first
//! word is written, and what is written are plain stores, which cannot fail
//! half way
//!
//! ## why the layout is measured
//!
//! `_PyInterpreterFrame` is internal and it moves. `localsplus` is word 9 on
//! 3.13, which has an `int stacktop`, and word 10 on 3.14 and 3.15, which have a
//! `_PyStackRef *stackpointer` instead. `f_frame` is word 3 of `PyFrameObject`
//! under the gil and word 5 without it, because a free-threaded `PyObject_HEAD`
//! is four words rather than two. that is a per-version, per-build table, and
//! this project does not hand-maintain one — a table is right until an
//! interpreter it was not written for loads it, and then it is silently wrong
//! about somebody's memory
//!
//! so nothing here is declared. every field is **found by matching a value the
//! debugger already knows** — `f_back` against the frame above it, `f_executable`
//! against the code object, `localsplus` against a probe whose locals are one
//! owned reference, one immortal, and one that is never bound at all. a build
//! that does not match is a build this refuses on, and refusing is a restart
//! that does not happen rather than a write into a field that is not there
//!
//! ## what an empty slot is, and which slots own what they hold
//!
//! both measured, for the same reason. `PyStackRef_NULL` is `0` on 3.13, whose
//! slots are plain `PyObject *`, and `1` on 3.14 and 3.15, whose `Py_TAG_REFCNT`
//! is set on a reference the slot does not own
//!
//! the ownership rule needs no table and is the one thing here that is argued
//! rather than measured: a pointer to a `PyObject` is at least eight-aligned, so
//! its low two bits are clear, and **every** tagged form cpython puts in a slot
//! sets one of them — `Py_TAG_REFCNT` and `Py_TAG_DEFERRED` are both `1`,
//! `Py_INT_TAG` is `3`, `Py_TAG_INVALID` is `2`. so a slot holding `bits` owns a
//! reference exactly when `bits & 3 == 0`, and a slot that does not own one is
//! left alone. an immortal, a deferred reference and a tagged int are all things
//! `PyStackRef_CLOSE` does nothing to, and so is this
//!
//! ## the other `unsafe` that writes
//!
//! [`crate::linetable`] is the first, and this is held to the same standard: the
//! layout is not believed, it is **checked** against the code object the frame
//! says it is running, immediately before any write, every time. a frame whose
//! data does not hold its own code object is a refusal and not a write
#![allow(
    unsafe_code,
    reason = "`_PyInterpreterFrame` is internal, and the layout reaching it is \
              measured against known values and re-checked before every write — \
              see the module note"
)]

use std::sync::OnceLock;

use pyo3::prelude::*;
use pyo3::types::PyDict;

use crate::bytecode::stacks;

/// how far into either object a field is looked for
///
/// `PyFrameObject` is ten words and `localsplus` is never past word twelve on
/// any build this supports, so both scans are bounded well above where the
/// answer is and bounded again by the object's own reported size
const SLOTS: usize = 16;

/// the low bits every tagged form of a slot sets, and a real pointer clears
const TAG_BITS: usize = 3;

/// why a frame's own data could not be reached
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Unreachable {
    /// the layout did not match on this build, so nothing here is known
    Uncalibrated,
    /// the frame's data does not hold the code object the frame says it runs
    ///
    /// the check that stands between a measured layout and a write into
    /// somebody else's memory. it has never fired
    NotItsOwnCode,
}

/// where the fields this needs sit, in whole words
#[derive(Debug, Clone, Copy)]
pub(crate) struct Layout {
    /// the word of `PyFrameObject` holding `f_frame`
    f_frame: usize,
    /// the word of `_PyInterpreterFrame` holding `f_executable`
    executable: usize,
    /// the word `localsplus` begins at
    localsplus: usize,
    /// what a slot holding nothing holds
    null_bits: usize,
    /// what a slot holding `None` holds
    none_bits: usize,
}

/// the layout of this interpreter's frames, once calibrated
///
/// `None` once a calibration has been attempted and did not match, so a build
/// this does not understand costs one probe rather than one per request
static LAYOUT: OnceLock<Option<Layout>> = OnceLock::new();

/// the layout of this interpreter's frames, calibrated once
fn layout(python: Python<'_>) -> PyResult<Option<Layout>> {
    if let Some(found) = LAYOUT.get() {
        return Ok(*found);
    }
    let calibrated = calibrate(python)?;
    Ok(*LAYOUT.get_or_init(|| calibrated))
}

/// calibrate the layout now, and say whether this build matched it
///
/// what has to have happened before [`running`] is asked anything, because
/// that is asked where nothing can be calibrated
pub(crate) fn measure(python: Python<'_>) -> PyResult<bool> {
    Ok(layout(python)?.is_some())
}

/// the interpreter's own data for a frame object, read with no lock taken and
/// no python run
///
/// for a dict watcher, which is called in the middle of a mutation: cpython's
/// accessors for a frame take the frame's critical section on a free-threaded
/// 3.15, and one that has to wait for it lets the mutation's own go. the word
/// read is the one the calibration found `f_frame` at, and the unstable api
/// that reads the data back — `PyUnstable_InterpreterFrame_GetCode` and
/// `_GetLine` — takes nothing
///
/// # panics
///
/// when the layout was never measured, or did not match: a place is only
/// watched once [`measure`] said it did
pub(crate) fn running(frame: *mut pyo3::ffi::PyObject) -> *mut pyo3::ffi::_PyInterpreterFrame {
    let Some(Some(layout)) = LAYOUT.get() else {
        unreachable!("a place is only watched once the frame layout was measured and matched")
    };
    // SAFETY: `frame` is a live frame object, and the calibration found
    // `f_frame` inside every frame object's own size on this build. a running
    // frame's object points at the data on the thread's stack for as long as
    // it runs
    let data = unsafe { frame.cast::<usize>().add(layout.f_frame).read() };
    assert!(
        data != 0 && data % size_of::<usize>() == 0,
        "a running frame's `f_frame` is its data, which is never null and is word aligned"
    );
    data as *mut pyo3::ffi::_PyInterpreterFrame
}

/// unbind every local of `frame` that `keep` does not name
///
/// `keep` is one flag per `localsplus` slot, in the interpreter's own order —
/// arguments first, then the rest of the locals, then cells and free variables.
/// the slots it does not name are put back to empty and what they held is
/// released
///
/// for a frame that was moved by assigning to `f_lineno`, and **called after
/// that, never before**: the jump is what binds the unbound locals to `None`, so
/// a pass made first would leave exactly the slots this exists to clear
pub(crate) fn unbind_locals(
    frame: &Bound<'_, PyAny>,
    keep: &[bool],
) -> PyResult<Result<(), Unreachable>> {
    let python = frame.py();
    let Some(layout) = layout(python)? else {
        return Ok(Err(Unreachable::Uncalibrated));
    };
    let code = frame.getattr("f_code")?;
    let Some(data) = data_of(&layout, frame, &code)? else {
        return Ok(Err(Unreachable::NotItsOwnCode));
    };
    assert_eq!(
        keep.len(),
        nlocalsplus(&code)?,
        "the caller decides slot by slot, so it has decided about every slot",
    );

    for (index, keeping) in keep.iter().enumerate() {
        if *keeping {
            continue;
        }
        // SAFETY: `data` was checked to hold this frame's own code object at
        // `executable`, so it is this frame's data, and `index` is inside the
        // `nlocalsplus` slots every frame of this code object has
        let word = unsafe { data.add(layout.localsplus + index) };
        let bits = unsafe { word.read() };
        if bits == layout.null_bits {
            continue;
        }
        // emptied **before** the reference is released, so that nothing which
        // runs during the release can see the slot still naming what it held
        unsafe { word.write(layout.null_bits) };
        if bits & TAG_BITS == 0 {
            // an owned reference, and the frame is the owner — see the module
            // note on why a tagged slot is left alone
            unsafe { pyo3::ffi::Py_DecRef(bits as *mut pyo3::ffi::PyObject) };
        }
    }
    Ok(Ok(()))
}

/// how many slots `localsplus` has for this code object
///
/// `co_nlocalsplus`, which python does not expose. a parameter a closure
/// captures is named in **both** `co_varnames` and `co_cellvars` and has one
/// slot — `MAKE_CELL 0` turns the parameter's own slot into its cell — so it is
/// counted once. adding the three lengths counted it twice, which nothing
/// noticed while every slot past the locals was one a caller kept; the stack
/// begins where these end, and [`stack_object`] reads it
pub(crate) fn nlocalsplus(code: &Bound<'_, PyAny>) -> PyResult<usize> {
    let locals: Vec<String> = code.getattr("co_varnames")?.extract()?;
    let cells: Vec<String> = code.getattr("co_cellvars")?.extract()?;
    let free = code.getattr("co_freevars")?.len()?;
    Ok(locals.len() + cells.iter().filter(|cell| !locals.contains(cell)).count() + free)
}

/// the object in slot `index` of this frame's operand stack
///
/// `index` counts from the bottom of the stack, which begins where
/// `localsplus` ends. **the caller vouches that the slot is live** — that the
/// frame's stack is at least `index + 1` deep where it is now — because the
/// stack pointer is not something this reads: it is what
/// [`crate::bytecode::stacks`] works out from the code, the way cpython's own
/// move does
///
/// `None` for a slot that holds no object at all — empty, or a tagged int —
/// which a slot the caller expects an exception in never is
pub(crate) fn stack_object<'py>(
    frame: &Bound<'py, PyAny>,
    index: usize,
) -> PyResult<Result<Option<Bound<'py, PyAny>>, Unreachable>> {
    let python = frame.py();
    let Some(layout) = layout(python)? else {
        return Ok(Err(Unreachable::Uncalibrated));
    };
    let code = frame.getattr("f_code")?;
    let Some(data) = data_of(&layout, frame, &code)? else {
        return Ok(Err(Unreachable::NotItsOwnCode));
    };
    // SAFETY: `data` was checked to hold this frame's own code object, and the
    // caller vouches that the slot is inside the live part of its stack. a read
    let bits = unsafe {
        data.add(layout.localsplus + nlocalsplus(&code)? + index)
            .read()
    };
    let pointer = bits & !TAG_BITS;
    // `Py_INT_TAG` sets both low bits and is not a pointer at all
    if bits == layout.null_bits || pointer == 0 || bits & TAG_BITS == TAG_BITS {
        return Ok(Ok(None));
    }
    // SAFETY: a live stack slot holding an object reference, whose tag bits are
    // cleared. borrowed, and the new reference is the frame's object kept alive
    // for as long as the caller needs it
    Ok(Ok(Some(unsafe {
        Bound::from_borrowed_ptr(python, pointer as *mut pyo3::ffi::PyObject)
    })))
}

/// the object in one slot of the running frame's own data, counted from where
/// `localsplus` begins
///
/// [`stack_object`] for the event path, which reads one on every use of a
/// watched attribute: nothing is looked up by name and nothing is asked its
/// size, because a frame that is running is one whose data [`running`] knows how
/// to reach. the caller vouches that the slot is live, as it does there
///
/// # panics
///
/// when the layout was never measured, or did not match, and when the frame's
/// data does not hold the code it is running: an attribute is only watched once
/// [`measure`] said it did
pub(crate) fn operand<'py>(
    code: &Bound<'py, PyAny>,
    frame: &Bound<'py, PyAny>,
    slot: usize,
) -> Option<Bound<'py, PyAny>> {
    let data = running(frame.as_ptr()).cast::<usize>();
    let Some(Some(layout)) = LAYOUT.get() else {
        unreachable!("`running` has just read the layout")
    };
    // SAFETY: `data` is a running frame's, and `executable` is a word every
    // frame's data has. a read
    let held = unsafe { data.add(layout.executable).read() };
    assert_eq!(
        held & !TAG_BITS,
        code.as_ptr() as usize,
        "a running frame's data holds the code object it is running"
    );
    // SAFETY: checked just above to be this frame's data, and the caller vouches
    // that the slot is live. a read
    let bits = unsafe { data.add(layout.localsplus + slot).read() };
    let pointer = bits & !TAG_BITS;
    if bits == layout.null_bits || pointer == 0 || bits & TAG_BITS == TAG_BITS {
        return None;
    }
    // SAFETY: a live slot holding an object reference, as in [`stack_object`]
    Some(unsafe { Bound::from_borrowed_ptr(code.py(), pointer as *mut pyo3::ffi::PyObject) })
}

/// this frame's `_PyInterpreterFrame`, once it has proved it is that
///
/// the proof is the code object: a frame's data holds the thing the frame says
/// it is executing, and one that does not is not this frame's data — which is
/// the difference between a measured layout and a write into somebody else's
/// memory
fn data_of(
    layout: &Layout,
    frame: &Bound<'_, PyAny>,
    code: &Bound<'_, PyAny>,
) -> PyResult<Option<*mut usize>> {
    if layout.f_frame >= words_of(frame)? {
        return Ok(None);
    }
    // SAFETY: inside the frame object's own reported size, and a read
    let data = unsafe { frame.as_ptr().cast::<usize>().add(layout.f_frame).read() };
    if data == 0 || data % size_of::<usize>() != 0 {
        return Ok(None);
    }
    let data = data as *mut usize;
    // SAFETY: `data` is word-aligned and non-null, and the calibration
    // established that a frame's data holds its code object at this word. it is
    // a read, and a mismatch returns rather than writing
    let held = unsafe { data.add(layout.executable).read() };
    Ok((held & !TAG_BITS == code.as_ptr() as usize).then_some(data))
}

/// how many whole words the interpreter says this object occupies
fn words_of(object: &Bound<'_, PyAny>) -> PyResult<usize> {
    let size: usize = object
        .py()
        .import("sys")?
        .call_method1("getsizeof", (object,))?
        .extract()?;
    Ok(size / size_of::<usize>())
}

/// the probe whose frame the layout is matched against
///
/// a generator, deliberately. a suspended generator keeps its locals, and its
/// frame's data lives **inside the generator object** — so every read the
/// calibration makes is bounded by an object bpd is holding and has asked the
/// size of, rather than a dereference of whatever a word happens to contain
///
/// its three locals are the whole signature: one owned reference, one immortal,
/// and one the interpreter never binds at all. between them they pin the word
/// `localsplus` starts at and say what an empty slot holds on this build
const PROBE: &str = "import sys


def probe():
    held = ['bpd frame probe']
    immortal = None
    if held is None:
        never = 1
    yield sys._getframe()
";

/// find the layout by matching values bpd already knows
///
/// nothing here is declared. `f_executable` is matched against the probe's own
/// code object, `localsplus` against the probe's three locals, and the word
/// holding `f_frame` against the generator the data is inside
///
/// **one match or none.** two candidates is not a tie to be broken by
/// preferring the lower — it is this not knowing which word is the field, and
/// the next thing it would do with that is write
fn calibrate(python: Python<'_>) -> PyResult<Option<Layout>> {
    let builtins = python.import("builtins")?;
    let namespace = PyDict::new(python);
    let compiled = builtins.call_method1("compile", (PROBE, "<bpd frame probe>", "exec"))?;
    builtins.call_method1("exec", (compiled, &namespace))?;
    let Some(probe) = namespace.get_item("probe")? else {
        unreachable!("the probe source defines `probe`, and `exec` has just run it")
    };
    let generator = probe.call0()?;
    let frame = builtins.call_method1("next", (&generator,))?;
    let code = frame.getattr("f_code")?;
    let held = frame.getattr("f_locals")?.get_item("held")?;
    let none = python.None();

    let word = size_of::<usize>();
    let low = generator.as_ptr() as usize;
    let high = low + words_of(&generator)? * word;
    let slots = nlocalsplus(&code)?;
    assert_eq!(
        slots, 3,
        "the probe binds `held` and `immortal`, never binds `never`, and has no \
         cells or free variables",
    );

    let mut found: Vec<Layout> = Vec::new();
    for f_frame in 0..words_of(&frame)?.min(SLOTS) {
        // SAFETY: inside the frame object's own reported size, and a read
        let data = unsafe { frame.as_ptr().cast::<usize>().add(f_frame).read() };
        if data < low || data >= high || data % word != 0 {
            continue;
        }
        // every read below this line is inside the generator, which is held for
        // the whole of the scan, and bounded by what is left of it
        let left = (high - data) / word;
        let data = data as *const usize;
        for executable in 0..left.min(SLOTS) {
            // SAFETY: bounded by `left`, which is what remains of the generator
            let held_there = unsafe { data.add(executable).read() };
            if held_there & !TAG_BITS != code.as_ptr() as usize {
                continue;
            }
            for localsplus in 0..SLOTS {
                if localsplus + slots > left {
                    break;
                }
                // SAFETY: the three reads are bounded by the check above
                let read = |at: usize| unsafe { data.add(localsplus + at).read() };
                let (none_bits, null_bits) = (read(1), read(2));
                let matches = read(0) == held.as_ptr() as usize
                    && none_bits & !TAG_BITS == none.as_ptr() as usize
                    && null_bits <= 1;
                if matches {
                    found.push(Layout {
                        f_frame,
                        executable,
                        localsplus,
                        null_bits,
                        none_bits,
                    });
                }
            }
        }
    }
    Ok(match found.len() {
        1 => found.pop(),
        _ => None,
    })
}

/// whether `frame` was called by `caller` directly, with nothing native between
///
/// `f_back` cannot say: it is `_PyFrame_GetFirstComplete` of the interpreter's
/// own `previous` link, which steps over the frames cpython pushes for a call
/// out to native code and back — the entry frame of `sorted` calling its key,
/// the shim of a class call running `__init__`. so a frame called through one
/// has the same `f_back` as a frame called directly. `previous` itself is the
/// caller's own data on a direct call and one of those frames on any other,
/// and that is what is compared
///
/// read only, and only of two frames the thread is executing — the frame and
/// every frame below it are live while a stop holds the thread
pub(crate) fn called_directly(
    frame: &Bound<'_, PyAny>,
    caller: &Bound<'_, PyAny>,
) -> PyResult<Result<bool, Unreachable>> {
    let python = frame.py();
    let Some(layout) = layout(python)? else {
        return Ok(Err(Unreachable::Uncalibrated));
    };
    let Some(previous) = previous(python, layout)? else {
        return Ok(Err(Unreachable::Uncalibrated));
    };
    let (Some(data), Some(below)) = (
        data_of(&layout, frame, &frame.getattr("f_code")?)?,
        data_of(&layout, caller, &caller.getattr("f_code")?)?,
    ) else {
        return Ok(Err(Unreachable::NotItsOwnCode));
    };
    // SAFETY: `data` was checked to hold this frame's own code object, so it is
    // this frame's data, and `previous` is a header word before `localsplus`
    // that every frame has. a read
    let linked = unsafe { data.add(previous).read() };
    Ok(Ok(linked == below as usize))
}

/// the word of `_PyInterpreterFrame` holding `previous`, calibrated once
///
/// `None` when the probe did not find exactly one word holding its caller
fn previous(python: Python<'_>, layout: Layout) -> PyResult<Option<usize>> {
    static PREVIOUS: OnceLock<Option<usize>> = OnceLock::new();
    if let Some(found) = PREVIOUS.get() {
        return Ok(*found);
    }
    let calibrated = calibrate_previous(python, layout)?;
    Ok(*PREVIOUS.get_or_init(|| calibrated))
}

/// the probe the link is matched against: one python function calling another
///
/// `inner` hands its own frame and its caller's to the scan while both are
/// executing, so both frames' data is on the thread's data stack and live for
/// the whole of it. a plain function called by `CALL` is pushed by the
/// interpreter inline, so `inner`'s `previous` is `outer`'s data — unless a PEP
/// 523 frame evaluator is installed, which makes every call native, and then
/// nothing matches and the link is reported unknown rather than guessed
const LINK_PROBE: &str = "import sys


def outer(scan):
    return inner(scan)


def inner(scan):
    return scan(sys._getframe(0), sys._getframe(1))
";

/// find the word holding `previous` by matching it against a known caller
///
/// the scan is of the header words only — before `localsplus` — of a frame
/// whose data was checked to hold its own code object, and **one match or
/// none**, for the reason [`calibrate`] gives
fn calibrate_previous(python: Python<'_>, layout: Layout) -> PyResult<Option<usize>> {
    let builtins = python.import("builtins")?;
    let namespace = PyDict::new(python);
    let compiled =
        builtins.call_method1("compile", (LINK_PROBE, "<bpd frame link probe>", "exec"))?;
    builtins.call_method1("exec", (compiled, &namespace))?;
    let Some(outer) = namespace.get_item("outer")? else {
        unreachable!("the probe source defines `outer`, and `exec` has just run it")
    };
    let scan = pyo3::types::PyCFunction::new_closure(
        python,
        Some(c"scan"),
        None,
        move |arguments: &Bound<'_, pyo3::types::PyTuple>,
              _: Option<&Bound<'_, PyDict>>|
              -> PyResult<Vec<usize>> {
            let inner = arguments.get_item(0)?;
            let outer = arguments.get_item(1)?;
            let (Some(data), Some(below)) = (
                data_of(&layout, &inner, &inner.getattr("f_code")?)?,
                data_of(&layout, &outer, &outer.getattr("f_code")?)?,
            ) else {
                return Ok(Vec::new());
            };
            Ok((0..layout.localsplus)
                .filter(|word| *word != layout.executable)
                // SAFETY: a header word of a frame that is executing, whose data
                // was checked to hold its own code object. a read
                .filter(|word| unsafe { data.add(*word).read() } == below as usize)
                .collect())
        },
    )?;
    let found: Vec<usize> = outer.call1((scan,))?.extract()?;
    Ok(match found.as_slice() {
        [one] => Some(*one),
        _ => None,
    })
}

/// whether this frame's data can be reached at all, and moved
///
/// both layouts and the code-object check, asked before a restart decides
/// anything else about a frame
pub(crate) fn reachable(frame: &Bound<'_, PyAny>) -> PyResult<Result<(), Unreachable>> {
    let python = frame.py();
    let Some(layout) = layout(python)? else {
        return Ok(Err(Unreachable::Uncalibrated));
    };
    if position(python, layout)?.is_none() {
        return Ok(Err(Unreachable::Uncalibrated));
    }
    let code = frame.getattr("f_code")?;
    match data_of(&layout, frame, &code)? {
        Some(_) => Ok(Ok(())),
        None => Ok(Err(Unreachable::NotItsOwnCode)),
    }
}

/// where the fields that say where a frame **is** sit
#[derive(Debug, Clone, Copy)]
struct Position {
    /// the word holding `instr_ptr`, the instruction the frame is at
    instr_ptr: usize,
    /// the `uint16_t` holding `return_offset`: how many code units past
    /// `instr_ptr` the frame goes on from when what it called returns
    return_offset: usize,
    /// what says how deep the frame's stack is
    depth: Depth,
}

/// how a build records how deep a frame's stack is
#[derive(Debug, Clone, Copy)]
enum Depth {
    /// the `int` counting slots from the start of `localsplus`, which is 3.13's
    /// `stacktop`
    Counted(usize),
    /// the word pointing past the last live slot, which is `stackpointer` from
    /// 3.14 on
    Pointed(usize),
}

/// where those fields are, calibrated once
fn position(python: Python<'_>, layout: Layout) -> PyResult<Option<Position>> {
    static POSITION: OnceLock<Option<Position>> = OnceLock::new();
    if let Some(found) = POSITION.get() {
        return Ok(*found);
    }
    let calibrated = calibrate_position(python, layout)?;
    Ok(*POSITION.get_or_init(|| calibrated))
}

/// the probes the position fields are matched against
///
/// `depths` is one generator suspended at five places and three depths, so the
/// field that follows where it is and the one that follows how deep it is are
/// each the only one that does. the other three are a frame suspended in a call
/// of each width there is, handing its own frame over while it is: a `CALL` and
/// its caches, a `CALL_FUNCTION_EX`, and a `SEND`, which goes on from the end of
/// its loop
const POSITION_PROBE: &str = "import sys


def depths():
    held = 'bpd frame probe'
    yield sys._getframe()
    yield 1
    (1, held, (yield 2))
    (1, held, 3, held, (yield 3), 4)
    yield 5


def inner(scan):
    return scan(sys._getframe(0), sys._getframe(1))


def by_call(scan):
    return inner(scan)


def by_star(*scan):
    return inner(*scan)


def driven(scan):
    yield scan(sys._getframe(0), sys._getframe(1))


def by_send(scan):
    yield from driven(scan)
";

/// find the position fields by matching them against frames whose place and
/// depth are known
///
/// **one match or none** for each, for the reason [`calibrate`] gives. only the
/// header words are read, before `localsplus`, of a frame whose data was checked
/// to hold its own code object
fn calibrate_position(python: Python<'_>, layout: Layout) -> PyResult<Option<Position>> {
    let builtins = python.import("builtins")?;
    let namespace = PyDict::new(python);
    let compiled = builtins.call_method1(
        "compile",
        (POSITION_PROBE, "<bpd frame position probe>", "exec"),
    )?;
    builtins.call_method1("exec", (compiled, &namespace))?;
    let probe = |name: &str| -> PyResult<Bound<'_, PyAny>> {
        Ok(namespace
            .get_item(name)?
            .unwrap_or_else(|| unreachable!("the probe source defines `{name}`")))
    };

    let generator = probe("depths")?.call0()?;
    let next = || builtins.call_method1("next", (&generator,));
    let frame = next()?;
    let code = frame.getattr("f_code")?;
    let Some(data) = data_of(&layout, &frame, &code)? else {
        return Ok(None);
    };
    let locals = nlocalsplus(&code)?;
    let mut seen = Vec::new();
    for step in 0..5 {
        if step > 0 {
            next()?;
        }
        let lasti: u32 = frame.getattr("f_lasti")?.extract()?;
        // a suspended `yield` has given its value away, so its stack is one
        // shallower than it is when the instruction begins
        let Ok(before) = stacks::asked(&code, lasti)? else {
            return Ok(None);
        };
        let Some(depth) = before.len().checked_sub(1) else {
            return Ok(None);
        };
        seen.push(Suspended {
            lasti: lasti as usize,
            depth: locals + depth,
            // SAFETY: header words of a suspended frame whose data was checked
            // to hold its own code object, inside the generator held above
            words: (0..layout.localsplus)
                .map(|word| unsafe { data.add(word).read() })
                .collect(),
        });
    }

    let counted: Vec<usize> = (0..layout.localsplus * 2)
        .filter(|at| seen.iter().all(|one| one.int(*at) == one.depth))
        .collect();
    let first = data as usize + layout.localsplus * size_of::<usize>();
    let pointed: Vec<usize> = (0..layout.localsplus)
        .filter(|at| {
            seen.iter()
                .all(|one| one.words[*at] == first + one.depth * size_of::<usize>())
        })
        .collect();
    let depth = match (counted.as_slice(), pointed.as_slice()) {
        ([at], []) => Depth::Counted(*at),
        ([], [at]) => Depth::Pointed(*at),
        _ => return Ok(None),
    };
    let at: Vec<usize> = (0..layout.localsplus)
        .filter(|at| {
            seen.iter().all(|one| {
                one.words[*at].wrapping_sub(seen[0].words[*at])
                    == one.lasti.wrapping_sub(seen[0].lasti)
            })
        })
        .collect();
    let [instr_ptr] = at.as_slice() else {
        return Ok(None);
    };

    let Some(return_offset) = calibrate_return_offset(python, layout, depth, probe)? else {
        return Ok(None);
    };
    Ok(Some(Position {
        instr_ptr: *instr_ptr,
        return_offset,
        depth,
    }))
}

/// the `uint16_t` of the header that is `return_offset`, matched in the three
/// frames of [`POSITION_PROBE`] that are in the middle of a call
fn calibrate_return_offset<'py>(
    python: Python<'py>,
    layout: Layout,
    depth: Depth,
    probe: impl Fn(&str) -> PyResult<Bound<'py, PyAny>>,
) -> PyResult<Option<usize>> {
    let scan = pyo3::types::PyCFunction::new_closure(
        python,
        Some(c"scan"),
        None,
        move |arguments: &Bound<'_, pyo3::types::PyTuple>,
              _: Option<&Bound<'_, PyDict>>|
              -> PyResult<Option<Vec<usize>>> {
            let (called, caller) = (arguments.get_item(0)?, arguments.get_item(1)?);
            // a call that went out to native code writes no `return_offset`, and
            // `CALL_FUNCTION_EX` does that whenever a tool is told of calls, as
            // `cProfile` is. what is in the field then is left from before
            if called_directly(&called, &caller)? != Ok(true) {
                return Ok(None);
            }
            Ok(Some(going_on(&layout, depth, &caller)?))
        },
    )?;
    let called: Option<Vec<usize>> = probe("by_call")?.call1((&scan,))?.extract()?;
    let starred: Option<Vec<usize>> = probe("by_star")?.call1((&scan,))?.extract()?;
    let sent: Option<Vec<usize>> = python
        .import("builtins")?
        .call_method1("next", (probe("by_send")?.call1((&scan,))?,))?
        .extract()?;
    let said: Vec<Vec<usize>> = [called, starred, sent].into_iter().flatten().collect();
    let Some((first, others)) = said.split_first() else {
        return Ok(None);
    };
    let all: Vec<usize> = first
        .iter()
        .copied()
        .filter(|at| others.iter().all(|other| other.contains(at)))
        .collect();
    let [return_offset] = all.as_slice() else {
        return Ok(None);
    };
    Ok(Some(*return_offset))
}

/// what the header of a suspended probe held, and what it should say
struct Suspended {
    /// where it was, in bytes from the start of its code
    lasti: usize,
    /// how many slots of `localsplus` were live, the stack's included
    depth: usize,
    words: Vec<usize>,
}

impl Suspended {
    /// the `int` at this place of the header, or an impossible count for one
    /// that is negative
    fn int(&self, at: usize) -> usize {
        let bytes = self.words[at / 2].to_ne_bytes();
        let half = &bytes[at % 2 * 4..][..4];
        let int = i32::from_ne_bytes(half.try_into().expect("half a word is four bytes"));
        usize::try_from(int).unwrap_or(usize::MAX)
    }
}

/// every `uint16_t` of a suspended frame's header that says how far on from the
/// call it goes on from
fn going_on(layout: &Layout, depth: Depth, frame: &Bound<'_, PyAny>) -> PyResult<Vec<usize>> {
    let code = frame.getattr("f_code")?;
    let lasti: u32 = frame.getattr("f_lasti")?.extract()?;
    let (Some(data), Some(from)) = (
        data_of(layout, frame, &code)?,
        crate::bytecode::goes_on_from(&code, lasti)?,
    ) else {
        return Ok(Vec::new());
    };
    let wanted = (from - lasti) / 2;
    Ok((0..layout.localsplus * 4)
        // the bytes already known to be the depth's are not a second field
        .filter(|at| match depth {
            Depth::Counted(int) => at / 2 != int,
            Depth::Pointed(word) => at / 4 != word,
        })
        // SAFETY: inside the header words of a frame that is executing, whose
        // data was checked to hold its own code object. a read
        .filter(|at| u32::from(unsafe { data.cast::<u16>().add(*at).read() }) == wanted)
        .collect())
}

/// how many values are on this frame's stack, as the frame itself says
///
/// `None` when it says nothing: the interpreter keeps the stack pointer to
/// itself while a frame runs and writes it down before it leaves the frame for
/// anything else, and 3.13 marks one that is not written down as `-1`
///
/// for a frame [`reachable`] has answered for
///
/// # panics
///
/// when the layouts were never measured, or did not match
pub(crate) fn depth(frame: &Bound<'_, PyAny>) -> PyResult<Option<usize>> {
    let (layout, position, data) = moving(frame)?;
    let code = frame.getattr("f_code")?;
    let locals = nlocalsplus(&code)?;
    let live = match position.depth {
        // SAFETY: a header field of a frame [`moving`] checked. a read
        Depth::Counted(at) => usize::try_from(unsafe { data.cast::<i32>().add(at).read() }).ok(),
        Depth::Pointed(at) => {
            // SAFETY: as above
            let pointer = unsafe { data.add(at).read() };
            let first = data as usize + layout.localsplus * size_of::<usize>();
            pointer
                .checked_sub(first)
                .filter(|bytes| bytes % size_of::<usize>() == 0)
                .map(|bytes| bytes / size_of::<usize>())
        }
    };
    let deepest: usize = code.getattr("co_stacksize")?.extract()?;
    Ok(live
        .and_then(|live| live.checked_sub(locals))
        .filter(|depth| *depth <= deepest))
}

/// the layouts and the data of a frame [`reachable`] has answered for
fn moving(frame: &Bound<'_, PyAny>) -> PyResult<(Layout, Position, *mut usize)> {
    let python = frame.py();
    let (Some(layout), code) = (layout(python)?, frame.getattr("f_code")?) else {
        unreachable!("a frame is only moved once its layout was measured and matched")
    };
    let Some(position) = position(python, layout)? else {
        unreachable!("a frame is only moved once its layout was measured and matched")
    };
    let Some(data) = data_of(&layout, frame, &code)? else {
        unreachable!("a frame is only moved once its data was found to hold its own code object")
    };
    Ok((layout, position, data))
}

/// where a frame is being sent
#[derive(Debug, Clone)]
pub(crate) struct Destination {
    /// the instruction it is at afterwards
    pub(crate) at: u32,
    /// where it goes on from when the frame it called returns, for a frame that
    /// is not the one executing
    pub(crate) returned_into_at: Option<u32>,
    /// whether it is left with a `None` on its stack, for the return it is sent
    /// to to take
    pub(crate) handed_none: bool,
    /// the slots of `localsplus` that are emptied, by index
    pub(crate) emptied: Vec<usize>,
    /// the slots that are given a cell of their own, as a call would make them
    pub(crate) cells: Vec<Cell>,
}

/// a slot of `localsplus` a call puts a fresh cell in
#[derive(Debug, Clone, Copy)]
pub(crate) struct Cell {
    pub(crate) slot: usize,
    /// whether it is a parameter, whose cell starts out holding the argument
    pub(crate) parameter: bool,
}

/// one frame about to be moved, with every address worked out and nothing
/// written
///
/// the two halves are apart so that a restart that moves many frames either
/// moves all of them or none: [`Move::to`] is everything that can fail, and
/// [`Move::make`] is stores
pub(crate) struct Move {
    localsplus: *mut usize,
    instr_ptr: *mut usize,
    /// what `instr_ptr` becomes
    ///
    /// worked out from what it was and how far the frame is being moved, rather
    /// than from the start of the code: a free-threaded build runs each thread
    /// on its own copy of the bytecode, and a frame says which copy it is in only
    /// by pointing into it
    at: usize,
    return_offset: Option<(*mut u16, u16)>,
    stack: Stack,
    /// every slot being emptied: the locals asked for, and the whole live stack
    emptied: Vec<usize>,
    /// the cells made for it already, and the slots they go in
    cells: Vec<(usize, Py<PyAny>)>,
    /// the slot the stack begins at
    bottom: usize,
    null_bits: usize,
    /// what is left on the stack, when anything is
    handed: Option<usize>,
}

/// the cell a call would have made for a slot that holds `bits`
///
/// only a parameter's old one is looked at. the slot of any other can hold no cell
/// at all while a comprehension the compiler wrote into the function is running,
/// which takes the slot for a name of its own and keeps what was there on the stack.
/// one that did so to a parameter is refused before this is asked
fn fresh_cell(python: Python<'_>, bits: usize, cell: Cell) -> PyResult<Py<PyAny>> {
    let argument = if cell.parameter {
        assert!(
            bits != 0 && bits & TAG_BITS == 0,
            "slot {} holds the cell the start of its code put there, and it holds \
             {bits:#x}",
            cell.slot
        );
        // SAFETY: an untagged word of a slot is an object the slot owns
        let had = unsafe { Bound::from_borrowed_ptr(python, bits as *mut pyo3::ffi::PyObject) };
        // SAFETY: `had` is a live object. `PyCell_Get` answers with a reference of
        // its own, or null for an empty cell
        unsafe {
            assert!(
                pyo3::ffi::PyCell_Check(had.as_ptr()) != 0,
                "slot {} holds a cell, and it holds a `{}`",
                cell.slot,
                had.get_type()
            );
            Bound::from_owned_ptr_or_opt(python, pyo3::ffi::PyCell_Get(had.as_ptr()))
        }
    } else {
        None
    };
    let holds = argument
        .as_ref()
        .map_or(std::ptr::null_mut(), Bound::as_ptr);
    // SAFETY: `PyCell_New` takes a live object or null, and makes a new reference
    unsafe { Ok(Bound::from_owned_ptr_or_err(python, pyo3::ffi::PyCell_New(holds))?.unbind()) }
}

/// where a frame is and how deep its stack is, in the interpreter's own terms
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Place {
    instr_ptr: usize,
    stack: usize,
}

/// the field that says how deep the stack is, to be written
enum Stack {
    Counted(*mut i32),
    Pointed(*mut usize),
}

impl Move {
    /// work out a move of `frame`, whose stack is `depth` deep
    ///
    /// for a frame [`reachable`] has answered for, and whose [`depth`] the caller
    /// has read
    pub(crate) fn to(
        frame: &Bound<'_, PyAny>,
        depth: usize,
        destination: &Destination,
    ) -> PyResult<Self> {
        let (layout, position, data) = moving(frame)?;
        let bottom = nlocalsplus(&frame.getattr("f_code")?)?;
        assert!(
            destination.emptied.iter().all(|slot| *slot < bottom),
            "only a local is emptied by name, and the stack begins at {bottom}: {:?}",
            destination.emptied
        );
        let lasti: u32 = frame.getattr("f_lasti")?.extract()?;
        let mut cells = Vec::with_capacity(destination.cells.len());
        for cell in &destination.cells {
            assert!(
                cell.slot < bottom,
                "a cell is a local: {cell:?} of {bottom}"
            );
            // SAFETY: a slot of this frame's `localsplus`, below its stack
            let bits = unsafe { data.add(layout.localsplus + cell.slot).read() };
            cells.push((cell.slot, fresh_cell(frame.py(), bits, *cell)?));
        }
        // SAFETY: every address below is a header field or a slot of `data`,
        // which [`moving`] checked to be this frame's own. addresses are formed
        // here and nothing is written; `instr_ptr` is read
        unsafe {
            let instr_ptr = data.add(position.instr_ptr);
            Ok(Self {
                localsplus: data.add(layout.localsplus),
                instr_ptr,
                at: instr_ptr
                    .read()
                    .wrapping_add(destination.at as usize)
                    .wrapping_sub(lasti as usize),
                return_offset: destination.returned_into_at.map(|from| {
                    let units = (from - destination.at) / 2;
                    (
                        data.cast::<u16>().add(position.return_offset),
                        u16::try_from(units).unwrap_or_else(|_| {
                            unreachable!(
                                "a return {units} code units on is refused before a \
                                 frame is moved to it"
                            )
                        }),
                    )
                }),
                stack: match position.depth {
                    Depth::Counted(at) => Stack::Counted(data.cast::<i32>().add(at)),
                    Depth::Pointed(at) => Stack::Pointed(data.add(at)),
                },
                emptied: destination
                    .emptied
                    .iter()
                    .copied()
                    .chain(bottom..bottom + depth)
                    .collect(),
                cells,
                bottom,
                null_bits: layout.null_bits,
                handed: destination.handed_none.then_some(layout.none_bits),
            })
        }
    }

    /// where the frame would be after this move, were its stack `depth` deep
    pub(crate) fn place(&self, depth: usize) -> Place {
        let live = self.bottom + depth;
        Place {
            instr_ptr: self.at,
            stack: match self.stack {
                Stack::Counted(_) => live,
                Stack::Pointed(_) => self.localsplus as usize + live * size_of::<usize>(),
            },
        }
    }

    /// where the frame is now, read off the frame
    pub(crate) fn now(&self) -> Place {
        // SAFETY: header fields of the frame [`Move::to`] was given, which is on
        // this thread's stack still. reads
        unsafe {
            Place {
                instr_ptr: self.instr_ptr.read(),
                stack: match self.stack {
                    Stack::Counted(at) => usize::try_from(at.read()).unwrap_or(usize::MAX),
                    Stack::Pointed(at) => at.read(),
                },
            }
        }
    }

    /// make the move, and keep everything the frame lets go of in `held`
    ///
    /// kept rather than released, because releasing runs the program's
    /// finalisers: one that ran between two of these would run while half the
    /// stack was moved
    ///
    /// the frame must be the one [`Move::to`] was given, not run since
    pub(crate) fn make(self, python: Python<'_>, held: &mut Vec<Py<PyAny>>) {
        for slot in &self.emptied {
            // SAFETY: a live slot of this frame's `localsplus` — see
            // [`Move::to`] — and the frame is this thread's, which is here
            let word = unsafe { self.localsplus.add(*slot) };
            let bits = unsafe { word.read() };
            if bits == self.null_bits {
                continue;
            }
            unsafe { word.write(self.null_bits) };
            if bits & TAG_BITS == 0 {
                // SAFETY: an untagged slot owns its reference — see the module
                // note — and it has just been taken out of the slot
                held.push(unsafe {
                    Bound::from_owned_ptr(python, bits as *mut pyo3::ffi::PyObject).unbind()
                });
            }
        }
        for (slot, cell) in self.cells {
            // SAFETY: as above. the new cell's reference goes into the slot
            let word = unsafe { self.localsplus.add(slot) };
            let bits = unsafe { word.read() };
            unsafe { word.write(cell.into_ptr() as usize) };
            if bits != self.null_bits && bits & TAG_BITS == 0 {
                // SAFETY: as above, and it has just been taken out of the slot
                held.push(unsafe {
                    Bound::from_owned_ptr(python, bits as *mut pyo3::ffi::PyObject).unbind()
                });
            }
        }
        let live = self.bottom + usize::from(self.handed.is_some());
        // SAFETY: as above. a stack with a return in its code is at least one
        // deep, so the slot `None` goes into is the frame's
        unsafe {
            if let Some(none) = self.handed {
                self.localsplus.add(self.bottom).write(none);
            }
            match self.stack {
                Stack::Counted(at) => {
                    at.write(i32::try_from(live).expect("a frame does not have two billion slots"));
                }
                Stack::Pointed(at) => at.write(self.localsplus.add(live) as usize),
            }
            self.instr_ptr.write(self.at);
            if let Some((at, units)) = self.return_offset {
                at.write(units);
            }
        }
    }
}
