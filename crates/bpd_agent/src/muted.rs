//! whether cpython raises monitoring events on this thread right now
//!
//! it does not while the thread is running a profile or trace hook, or any
//! tool's `sys.monitoring` callback — bpd's own included. `call_one_instrument`
//! raises `tstate->tracing` around the call it makes, and
//! `call_instrumentation_vector` returns at once while it is above zero. a
//! data breakpoint's write made there can never be held in the frame that made
//! it, because that frame raises nothing, and the frame the hook returns to is
//! not one that can be named from inside it — see [`crate::watches`]
//!
//! ## why the field is measured
//!
//! `tracing` is a field of `PyThreadState`, which is cpython's own struct and
//! moves: it is at byte 60 on 3.13 and 3.14 and at byte 64 on 3.15, on both
//! kinds of build. this project does not keep a table of that, for the reason
//! [`crate::interpframe`] does not: a table is right until an interpreter it
//! was not written for loads it, and then it is silently wrong about memory
//!
//! so the field is found by **what it does**. `PyThreadState_EnterTracing` is
//! the public call that raises exactly `tracing` by one, and
//! `PyThreadState_LeaveTracing` the one that lowers it again. the first
//! [`WINDOW`] bytes of this thread's state are read before, between and after
//! the two, and the field is the one `int` that rose by one and came back.
//! **one match or none**: another thread can set this thread's
//! `eval_breaker` meanwhile, and a second candidate is a reading taken again
//! rather than a tie broken by preferring one — a build that never gives one
//! is one data breakpoints are refused on
//!
//! [`WINDOW`] is inside the struct on every supported build: `sizeof
//! (PyThreadState)` is 312 bytes on 3.13, 832 on 3.14 and 888 on 3.15, measured
//! against each one's headers, and the field is in the first 64 of all of them

use std::ffi::c_int;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicI32, Ordering};

use pyo3::ffi;
use pyo3::prelude::*;

/// how much of a thread's state is read for the field
const WINDOW: usize = 256;

/// how many readings are taken before a build that never gives one answer is
/// refused
const READINGS: usize = 16;

/// where `tracing` is in `PyThreadState`, counted in `int`s, or why it was not
/// found
static OFFSET: OnceLock<Result<usize, String>> = OnceLock::new();

/// find the field, once, on a thread that is attached
///
/// # errors
///
/// when no reading names exactly one field, with what the readings found
pub(crate) fn measure(_python: Python<'_>) -> Result<(), String> {
    OFFSET
        .get_or_init(|| {
            let mut found = Vec::new();
            for _ in 0..READINGS {
                found = reading();
                if let [offset] = found[..] {
                    return Ok(offset);
                }
            }
            Err(format!(
                "bpd could not find where this interpreter counts the hooks a \
                 thread is inside: {READINGS} readings of a thread's state around \
                 `PyThreadState_EnterTracing` never named one field, and the last \
                 named {}. without it a write made inside a profile or trace hook \
                 would be one bpd waits for and never sees",
                if found.is_empty() {
                    "none".to_string()
                } else {
                    format!(
                        "{} at bytes {:?}",
                        found.len(),
                        found
                            .iter()
                            .map(|at| at * size_of::<c_int>())
                            .collect::<Vec<_>>()
                    )
                }
            ))
        })
        .clone()
        .map(|_| ())
}

/// the `int`s that rose by one across `EnterTracing` and came back across
/// `LeaveTracing`, by index
#[expect(
    unsafe_code,
    reason = "the field is read straight out of the thread's state, which is \
              what measuring it means"
)]
fn reading() -> Vec<usize> {
    // SAFETY: the caller is attached, so this thread has a state, and it is
    // not freed while the thread runs. every read is of an aligned `int`
    // inside the first `WINDOW` bytes, which is inside the struct on every
    // supported build — see the module note — and atomic, because another
    // thread may write this thread's `eval_breaker` meanwhile
    unsafe {
        let state = ffi::PyThreadState_Get();
        let read = || -> Vec<c_int> {
            (0..WINDOW / size_of::<c_int>())
                .map(|at| AtomicI32::from_ptr(state.cast::<i32>().add(at)).load(Ordering::SeqCst))
                .collect()
        };
        let before = read();
        ffi::PyThreadState_EnterTracing(state);
        let inside = read();
        ffi::PyThreadState_LeaveTracing(state);
        let after = read();
        (0..before.len())
            .filter(|&at| inside[at] == before[at].wrapping_add(1) && after[at] == before[at])
            .collect()
    }
}

/// whether cpython is raising no monitoring events on this thread, because it
/// is inside a hook or a monitoring callback
///
/// a read of one field of this thread's own state, so it is safe anywhere —
/// inside a dict watcher included, where nothing that could let the thread go
/// is allowed
#[expect(
    unsafe_code,
    reason = "the field is read straight out of the thread's state"
)]
pub(crate) fn here() -> bool {
    let Some(Ok(offset)) = OFFSET.get() else {
        unreachable!(
            "a place is only watched once the field was measured, and nothing \
             asks this of a write before a place is watched"
        )
    };
    // SAFETY: a dict watcher runs on an attached thread, which has a state for
    // as long as it runs, and `offset` is an aligned `int` inside it — found by
    // `measure` on this build
    unsafe {
        let state = ffi::PyThreadState_GetUnchecked();
        assert!(
            !state.is_null(),
            "cpython calls a dict watcher only on a thread that is attached"
        );
        AtomicI32::from_ptr(state.cast::<i32>().add(*offset)).load(Ordering::Relaxed) > 0
    }
}
