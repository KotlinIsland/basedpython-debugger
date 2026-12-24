//! which monitoring event a thread is inside, for what a stop made there can do
//!
//! cpython decides whether a frame may be moved by the event the **thread** is
//! in, not by the frame: `frame_lineno_set_impl` switches on
//! `tstate->what_event` and permits a move only from `PY_RESUME`, `JUMP`,
//! `BRANCH`, `LINE` and `PY_YIELD`. measured on 3.13, 3.14, 3.14t and 3.15, a
//! suspended ancestor of the raising frame is refused at a `RAISE` exactly as
//! the raising frame is. so a stop made in any other event can move nothing,
//! whichever frame is asked about — and one made with an exception in flight
//! can still have a frame **retried**, once the exception reaches its caller.
//! a frame bpd writes the position of itself is under the same rule, because it
//! is only after a line that the interpreter goes on from where a frame says it is
//!
//! the stop does not know which callback it was made from, and every one of
//! them would have to say so at every place it holds a thread. so each callback
//! that can hold one says it **once**, on entry, and the stop reads it. the
//! record is put back on the way out rather than cleared, so a callback reached
//! while another is still running leaves the outer one's answer in place
//!
//! a stop made outside every callback — the child's first stop, run from
//! `sitecustomize`, and a fork's, run from `os.register_at_fork` — finds nothing
//! recorded, which is [`bpd_core::HeldIn::NoEvent`] and is true: cpython answers
//! `f_lineno can only be set in a trace function` there

use std::cell::RefCell;

use bpd_core::HeldIn;
use pyo3::prelude::*;

/// the event a callback is running for, as far as moving a frame is concerned
#[derive(Debug)]
pub(crate) enum Inside {
    /// a `LINE` event: every mechanism of restart frame is open
    Line,
    /// an event no frame can be sent anywhere from, with nothing in flight
    Unmovable(HeldIn),
    /// a `RAISE` or a `PY_UNWIND`, and the exception it carries
    ///
    /// held, not pointed at, for the reason [`crate::exceptions`] holds the
    /// exception it last reported: an address that came round again would be
    /// read as this exception
    InFlight {
        /// which of the two events
        held_in: HeldIn,
        /// the exception propagating
        exception: Py<PyAny>,
    },
}

impl Inside {
    /// a copy, for a stop to keep while the record goes on changing
    pub(crate) fn clone_ref(&self, python: Python<'_>) -> Self {
        match self {
            Self::Line => Self::Line,
            Self::Unmovable(held_in) => Self::Unmovable(*held_in),
            Self::InFlight { held_in, exception } => Self::InFlight {
                held_in: *held_in,
                exception: exception.clone_ref(python),
            },
        }
    }
}

thread_local! {
    /// the event this thread's innermost running callback is for
    static INSIDE: RefCell<Option<Inside>> = const { RefCell::new(None) };
}

/// the record of one callback, put back to what it replaced when dropped
#[must_use = "the record lasts as long as this guard does"]
pub(crate) struct Entered {
    replaced: Option<Inside>,
}

impl Drop for Entered {
    fn drop(&mut self) {
        let replaced = self.replaced.take();
        INSIDE.with(|cell| *cell.borrow_mut() = replaced);
    }
}

/// say which event this callback is for, until the guard is dropped
pub(crate) fn enter(inside: Inside) -> Entered {
    Entered {
        replaced: INSIDE.with(|cell| cell.replace(Some(inside))),
    }
}

/// say that this callback is for an event no frame can be moved from
pub(crate) fn unmovable(held_in: HeldIn) -> Entered {
    enter(Inside::Unmovable(held_in))
}

/// say that this callback is for an event carrying an exception in flight
pub(crate) fn in_flight(held_in: HeldIn, exception: &Bound<'_, PyAny>) -> Entered {
    debug_assert!(
        held_in.in_flight(),
        "only a `RAISE` or a `PY_UNWIND` carries an exception in flight"
    );
    enter(Inside::InFlight {
        held_in,
        exception: exception.clone().unbind(),
    })
}

/// what the thread is inside now, which is what a stop made now can do
pub(crate) fn now(python: Python<'_>) -> Inside {
    INSIDE.with(|cell| {
        cell.borrow()
            .as_ref()
            .map_or(Inside::Unmovable(HeldIn::NoEvent), |inside| {
                inside.clone_ref(python)
            })
    })
}
