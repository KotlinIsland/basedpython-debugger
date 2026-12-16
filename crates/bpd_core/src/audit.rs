//! every audit event the agent's native hook recognises, by purpose
//!
//! the hook is one function called for every audit event the process raises,
//! and the first thing it does is compare the event's name against a short
//! list. the list used to be the process-making events alone, and it lived in
//! [`crate::spawn`] because two things need the same answer: the agent that
//! compares, and the parity suite that has to know a fixture reached the hook.
//! a second purpose arrived with the trace ring of basedpython-ui, whose
//! runtime announces every record it appends as
//! [`crate::recompose::TRACE_EVENT`]
//!
//! so the lists stay per purpose — [`crate::spawn::making_a_process`] is still
//! what a child is recognised by, and nothing about it changed — and this is
//! the one place that says what the hook watches in total. a front end reading
//! either list reads the same names the hook compares against

use std::ffi::CStr;

use crate::recompose::TRACE_EVENT;
use crate::spawn::making_a_process;

/// every audit event the hook recognises on an interpreter of this version
///
/// the process-making events of that release, and the trace event beside them.
/// the trace event does not change with the release: it is the runtime's and
/// not the interpreter's
#[must_use]
pub fn watched(major: u8, minor: u8) -> Vec<&'static CStr> {
    let mut all = making_a_process(major, minor).to_vec();
    all.push(TRACE_EVENT);
    all
}

/// the events cpython raises as it starts running the program, after
/// everything the interpreter does to start itself
///
/// `pymain_run_python` in `Modules/main.c` raises one of these as it picks
/// what to run — a command, a module, a file, a startup file or stdin — and
/// it has already imported `site` and asked every path hook for an importer
/// for the script by then. both of those raise exceptions that the import
/// system catches, from frames C calls with nothing beneath them, so until
/// one of these has been raised nothing leaving a frame is the program's.
/// `cpython.run_interactivehook` is not one: it is `site`'s readline hook,
/// called after the program on `-i`
pub const PROGRAM_BEGINS: &[&CStr] = &[
    c"cpython.run_command",
    c"cpython.run_file",
    c"cpython.run_module",
    c"cpython.run_startup",
    c"cpython.run_stdin",
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_event_the_program_begins_with_is_one_cpython_raises_on_every_release() {
        // read off the table `scripts/audit_events.py` writes from cpython's
        // source, so a release that renamed or dropped one of these fails here
        // rather than leaving a child whose program never begins
        for event in PROGRAM_BEGINS {
            let name = event.to_str().expect("an audit event's name is ascii");
            for minor in crate::catch::READ_FROM..=crate::catch::READ_THROUGH {
                let raised = crate::catch::raised_on(minor)
                    .expect("the table was read from every release in its range");
                assert!(
                    raised.contains(&name),
                    "`{name}` is not raised by 3.{minor}"
                );
            }
        }
    }

    #[test]
    fn the_trace_event_is_watched_beside_the_process_making_ones_and_is_none_of_them() {
        // the two purposes share one hook and one comparison, and a name on
        // both lists would be an event read as a child and as a record at once
        for (major, minor) in [(3, 13), (3, 14), (3, 15)] {
            let all = watched(major, minor);
            assert!(all.contains(&TRACE_EVENT));
            assert!(
                !making_a_process(major, minor).contains(&TRACE_EVENT),
                "the trace event is not a way of making a process"
            );
            assert_eq!(
                all.len(),
                making_a_process(major, minor).len() + 1,
                "the whole list is the process-making events and the trace event"
            );
        }
    }
}
