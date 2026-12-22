//! what this adapter tells a client it can do
//!
//! a capability reported here and not implemented is a placeholder with a wire
//! format: the client hides the feature behind it, or offers it and gets an
//! error at the moment the user needs it. so this list is short, and the
//! reasons the obvious absences are absent are written down beside it rather
//! than left for someone to rediscover
//!
//! ## what is deliberately not advertised, and why
//!
//! - **`supportsHitConditionalBreakpoints`** — DAP carries a hit condition as a
//!   free-form *string*, and what it means is a per-client convention:
//!   `>5`, `=5`, `%5` and a bare `5` are read differently by different
//!   adapters. [`bpd_core::HitCondition`] is deliberately not that string, and
//!   an adapter that guessed which convention a client meant would be a
//!   debugger that stops on the wrong pass. the capability exists in the core
//!   and is reachable from a front end whose request can say which it means
//! - **`supportsEvaluateForHovers`** — an evaluation runs the program's own
//!   code. running it because a mouse passed over an identifier is the debugger
//!   changing the program by accident, so evaluation stays where the user asked
//!   for it
//! - **`supportsSetExpression`**, **`supportsFunctionBreakpoints`**,
//!   **`supportsStepBack`**, **`supportsRestartRequest`** — no capability
//!   behind them exists yet
//! - **`supportsDataBreakpointBytes`** and **`supportsDataBreakpointModes`** —
//!   a data breakpoint watches a key of a dict, through cpython's dict
//!   watchers, and never a range of memory: an address in a cpython process
//!   names an object's header, and a write to the object is not a write there.
//!   the one access a data breakpoint can have is a write, so there is no mode
//!   to choose. a **source** breakpoint has modes, and `breakpointModes` lists
//!   them
//! - **`supportsDelayedStackTraceLoading`** — [`bpd_core::Request::Stack`]
//!   bounds a walk by how many frames from the top, and has no way to start
//!   part way down. a client that paged from the middle would be answered from
//!   a walk that started at the top anyway, which is a claim about cost that is
//!   not true
//! - **`supportsTerminateRequest`** on windows — the request is serviced there,
//!   and ends the debuggee the way `disconnect` does, because windows has no
//!   signal a process can send another that it may handle and then end on its
//!   own. the capability is the promise of a graceful end, and on windows
//!   nothing keeps it

use bpd_core::WatchAccess;

/// one thing a source breakpoint can be asked to do with its line
struct Mode {
    name: &'static str,
    label: &'static str,
    description: &'static str,
    access: Option<WatchAccess>,
}

/// every mode a source breakpoint can have
///
/// the ordinary one is on the list, because a client that offers the modes as a
/// choice needs one to choose to go back to it. a breakpoint with no `mode` is
/// that one too
const MODES: [Mode; 4] = [
    Mode {
        name: "line",
        label: "line",
        description: "stop when the line is about to run",
        access: None,
    },
    Mode {
        name: "attributeAccess",
        label: "attribute read or written",
        description: "stop where the attribute this line declares is read, written or deleted, \
                      on the class or any instance of it",
        access: Some(WatchAccess::ReadWrite),
    },
    Mode {
        name: "attributeRead",
        label: "attribute read",
        description: "stop where the attribute this line declares is read, on the class or any \
                      instance of it",
        access: Some(WatchAccess::Read),
    },
    Mode {
        name: "attributeWrite",
        label: "attribute written",
        description: "stop where the attribute this line declares is written or deleted, on the \
                      class or any instance of it",
        access: Some(WatchAccess::Write),
    },
];

/// what a source breakpoint's `mode` asks for, or the refusal for one that is
/// not advertised
///
/// refused rather than taken for a line breakpoint: a client that named a mode
/// would be told its breakpoint is set, and it would be another one
pub(crate) fn mode(asked: &serde_json::Value) -> Result<Option<WatchAccess>, String> {
    if asked.is_null() {
        return Ok(None);
    }
    MODES
        .iter()
        .find(|mode| asked.as_str() == Some(mode.name))
        .map(|mode| mode.access)
        .ok_or_else(|| {
            let known: Vec<String> = MODES
                .iter()
                .map(|mode| format!("`{}`", mode.name))
                .collect();
            format!(
                "{asked} is not a mode a breakpoint can have. they are {}",
                known.join(", ")
            )
        })
}

/// the `initialize` response body
pub fn capabilities() -> serde_json::Value {
    serde_json::json!({
        // `terminate` asks the program to end the way it can handle — a
        // `SIGTERM`, once — and gives it a few seconds before it is ended. see
        // `read_client`. not on windows, where there is no such signal
        "supportsTerminateRequest": cfg!(unix),

        // `disconnect` honours `terminateDebuggee: false`: the program is let
        // go, nothing stops it again, and bpd waits for it to end rather than
        // leaving it with no parent. see `Adapter::release`
        "supportTerminateDebuggee": true,

        // the client tells bpd when it has finished sending breakpoints, which
        // is what lets the program be held at entry until they are all bound
        "supportsConfigurationDoneRequest": true,

        // `SourceBreakpoint::condition`, compiled in the debuggee when the
        // breakpoint is set — a condition that does not compile makes the
        // breakpoint unbound rather than firing on every pass
        "supportsConditionalBreakpoints": true,

        // `SourceBreakpoint::log`, formatted in the debuggee. `{...}` is a
        // python expression and `{{` is a literal brace, which is DAP's own
        // convention and bpd's
        "supportsLogPoints": true,

        // `Request::SetVariable`, which refuses a name the frame's code object
        // does not have rather than writing one the program can never read
        "supportsSetVariable": true,

        // `Request::Evaluate`, in a named frame
        "supportsEvaluateForHovers": false,

        // `Request::SetNextStatement`. a target is minted for the location the
        // client asks about, and only when it is the file the held thread is
        // executing: a line number means nothing without its file, and cpython
        // would accept the same number against another one
        "supportsGotoTargetsRequest": true,

        // `Request::RestartFrame`, which forces the executing frame to return
        // and rewinds its caller to the call, so the frame that comes back is
        // one the interpreter built. DAP's own wording for this request implies
        // discarding the frames above the one named, and there is no mechanism
        // for that — so a frame that is not the executing one is refused with
        // the reason rather than approximated
        //
        // it fits the protocol's shape exactly: the response goes out, the
        // thread runs, and the `stopped` event with reason `restart` arrives
        // when the fresh frame is entered
        "supportsRestartFrame": true,

        // a stop holds **one thread** and the rest of the program keeps
        // running. this is the capability that says so: without it a client is
        // entitled to believe every stop is a whole-program stop, and every
        // `stopped` event bpd sends would be telling it something untrue
        "supportsSingleThreadExecutionRequests": true,

        // `StopReason::Raised` and `StopReason::Uncaught` carry the exception
        // and its traceback, which is exactly what this request asks for
        "supportsExceptionInfoRequest": true,

        // a rule per exception class — PyCharm's exception breakpoint — with
        // `always`, `unhandled` and `never`, the class the last segment of the
        // option's path. see `Adapter::exception_classes`
        "supportsExceptionOptions": true,

        // `Request::StepInTargets` and a step in with a `targetId`: the calls of
        // the held line, each named by what it calls, and a step into the one
        // chosen that goes through the others
        "supportsStepInTargetsRequest": true,

        // `Request::DataBreakpointInfo` and `Request::SetDataBreakpoints`: a
        // key of a dict, watched with cpython's dict watchers, holds the thread
        // that wrote it. `accessTypes` is only ever `write` — a dict watcher is
        // told about mutations and never about reads — and `canPersist` is
        // false, because a place is one dict of one process
        "supportsDataBreakpoints": true,

        // what a source breakpoint's `mode` may be — see `mode`
        "breakpointModes": MODES
            .iter()
            .map(|mode| serde_json::json!({
                "mode": mode.name,
                "label": mode.label,
                "description": mode.description,
                "appliesTo": ["source"],
            }))
            .collect::<Vec<_>>(),

        "exceptionBreakpointFilters": [
            {
                "filter": "raised",
                "label": "raised exceptions",
                "description":
                    "stop where an exception is raised, whether or not anything \
                     catches it. reported once, in the frame that raised it",
                "default": false,
            },
            {
                "filter": "uncaught",
                "label": "uncaught exceptions",
                "description":
                    "stop where an exception leaves the outermost frame. only \
                     knowable as it unwinds, so the stop is there rather than \
                     where it was raised",
                "default": true,
            },
        ],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_mode_advertised_is_one_a_breakpoint_can_be_set_with_and_no_other_is() {
        let advertised = capabilities();
        let modes = advertised["breakpointModes"]
            .as_array()
            .expect("the modes are a list");
        let taken: Vec<Option<WatchAccess>> = modes
            .iter()
            .map(|one| mode(&one["mode"]).expect("an advertised mode is taken"))
            .collect();
        assert_eq!(
            taken,
            [
                None,
                Some(WatchAccess::ReadWrite),
                Some(WatchAccess::Read),
                Some(WatchAccess::Write)
            ]
        );
        assert_eq!(mode(&serde_json::Value::Null), Ok(None));
        for wrong in [serde_json::json!("hardware"), serde_json::json!(1)] {
            let refused = mode(&wrong).expect_err("it is not advertised");
            assert!(refused.contains("`attributeRead`"), "{refused}");
        }
    }

    #[test]
    fn nothing_is_advertised_as_true_unless_a_request_implements_it() {
        let advertised = capabilities();
        let table = advertised
            .as_object()
            .expect("the capabilities are an object");

        let claimed: Vec<&str> = table
            .iter()
            .filter(|(_, value)| value.as_bool() == Some(true))
            .map(|(name, _)| name.as_str())
            .collect();

        // the list is written out rather than counted, so adding a capability
        // to the json without implementing the request behind it fails here
        let mut expected = vec![
            "supportTerminateDebuggee",
            "supportsConditionalBreakpoints",
            "supportsConfigurationDoneRequest",
            "supportsDataBreakpoints",
            "supportsExceptionInfoRequest",
            "supportsExceptionOptions",
            "supportsGotoTargetsRequest",
            "supportsLogPoints",
            "supportsRestartFrame",
            "supportsSetVariable",
            "supportsSingleThreadExecutionRequests",
            "supportsStepInTargetsRequest",
        ];
        // a graceful end needs a signal the program can handle, which only
        // unix has
        if cfg!(unix) {
            expected.push("supportsTerminateRequest");
        }
        assert_eq!(claimed, expected);
    }

    #[test]
    fn the_thread_model_is_declared_rather_than_left_to_be_assumed() {
        // a stop holds one thread and the others keep running. a client that
        // did not know that would render a whole-program stop, and every read
        // it took would be labelled with a mode it was not taken in
        assert_eq!(
            capabilities()["supportsSingleThreadExecutionRequests"],
            true
        );
    }
}
