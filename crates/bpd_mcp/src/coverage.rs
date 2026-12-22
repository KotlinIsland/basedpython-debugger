//! how every capability of the core reaches an agent
//!
//! the sibling of `bpd_dap::coverage`, and the reason the parity rule is a test
//! rather than a review habit. [`reach_of`] matches [`Request`] with **no
//! catch-all arm**, so a variant added to the core is a compile error here
//! rather than a capability an agent silently does not have, and
//! [`reach_of_facet`] does the same for the capabilities carried inside a
//! request
//!
//! [`carriage_of`] is the same thing for the other direction — what the debugger
//! **says** without being asked. that half was held by `bpd_core::Reporting`,
//! which has no default bodies, so an implementation had to exist and an empty
//! one satisfied it. as [`bpd_core::Told`] it is data, and the same exhaustive
//! match applies
//!
//! `crates/bpd_mcp/tests/coverage.rs` drives the server through a whole session
//! and checks these tables against what the session was really asked and what the
//! client was really told. `crates/bpd/tests/parity.rs` is the two-sided half,
//! and compares them against DAP's answers

use bpd_core::parity::{Carried, Facet, Reach, Told};
use bpd_core::session::Request;

pub use bpd_core::parity::surface;

/// how one capability reaches an agent
///
/// the match is exhaustive and has no catch-all arm, which is the whole point
/// of the function
pub const fn reach_of(request: &Request) -> Reach {
    match request {
        Request::SetBreakpoints { .. } => Reach::Direct("set_breakpoints"),
        Request::SetExceptionBreakpoints { .. } => Reach::Direct("set_exception_breakpoints"),
        Request::SetCatchpoints { .. } => Reach::Direct("set_catchpoints"),
        Request::DebugChildren { .. } => Reach::Direct("debug_children"),

        // the composed form DAP cannot use is the one an agent wants: the
        // answer to `continue_` **is** the stop it produced, so there is no
        // event to correlate and nothing to poll
        Request::Run { .. } => Reach::Direct("continue_"),

        Request::Wait { .. } => Reach::Direct(
            "wait, and the tail of every other control tool — a step, a pause \
             and a launch all end by waiting for what the program did",
        ),

        Request::Resume { .. } => Reach::Direct("resume"),
        Request::Step { .. } => Reach::Direct("step_over, step_in and step_out"),
        Request::StepInTargets { .. } => Reach::Direct("step_in_targets"),
        Request::DataBreakpointInfo { .. } => Reach::Direct("data_breakpoint_info"),
        Request::SetDataBreakpoints { .. } => Reach::Direct("set_data_breakpoints"),
        Request::Pause => Reach::Direct("pause"),
        Request::Detach => Reach::Direct("detach"),
        Request::Threads { .. } => Reach::Direct("threads"),
        Request::StopTheWorld { .. } => Reach::Direct("stop_the_world"),

        Request::Stack { .. } => Reach::Direct(
            "stack, and the `frames` of every control tool — an agent that had \
             to ask again for where it stopped would be paying the round trip \
             this interface exists to remove",
        ),

        Request::Variables { .. } => Reach::Direct("variables"),

        // an agent reasoning about what a branch will do is the same reader
        // an editor's inlay hint is, and it needs the same second half: not
        // what a name holds, but how far past this line that can be carried
        Request::Facts { .. } => Reach::Direct("facts"),

        Request::TemplateContext { .. } => Reach::Direct("template_context"),
        Request::Evaluate { .. } => Reach::Direct("evaluate"),
        Request::SetVariable { .. } => Reach::Direct("set_variable"),
        Request::SetNextStatement { .. } => Reach::Direct("set_next_statement"),
        Request::RestartFrame { .. } => Reach::Direct("restart_frame"),
        Request::Record { .. } => Reach::Direct("record"),
        Request::Trail => Reach::Direct("trail"),
        Request::Retainers { .. } => Reach::Direct("retainers"),
        Request::ReplaceCode { .. } => Reach::Direct("replace_code"),

        // an agent asking why a ui recomposed is the same reader an editor's
        // badge is, and it reads the same ring: the records whole, with the
        // count of what is not there beside them
        Request::Recompositions => Reach::Direct("recompositions"),
        Request::WatchRecompositions { .. } => Reach::Direct("watch_recompositions"),
        Request::JustMyCode { .. } => Reach::Direct("just_my_code"),

        // the shape this front end exists for, in one call: an agent says what
        // it wants to know and is answered with it, instead of walking a tree
        Request::Query { .. } => Reach::Direct("state"),
        Request::Diff { .. } => Reach::Direct("diff"),

        // the shape this whole front end exists for, taken one step further: an
        // MCP tool takes JSON Schema input, so a tree of steps goes across as
        // itself and the schema is the documentation an agent reads
        Request::RunScript { .. } => Reach::Direct("run_script"),
    }
}

/// how one capability carried inside a request reaches an agent
///
/// exhaustive, for the reason [`reach_of`] is
pub const fn reach_of_facet(facet: Facet) -> Reach {
    match facet {
        // its own key on the stack answer, never merged into `frames`: an agent
        // handed one seamless list would reason about a call chain that never
        // happened
        Facet::Scheduling => Reach::Direct("`scheduled_by` on the `stack` answer"),

        // on the frame itself, beside `function`, so an agent reading a stack
        // knows which frames `restart_frame` would take up before it asks
        Facet::Restartable => {
            Reach::Direct("`restartable` on a python frame in stack and in state")
        }

        // an argument of the same tool that starts one, with the depths as an
        // enum so an agent is offered them rather than having to know them
        Facet::RecordingDepth => Reach::Direct("`depth` on the `record` tool"),

        // beside the frames rather than inside them, so an agent reading the
        // record meets the caveat about it in the same object
        Facet::SchedulingCut => Reach::Direct(
            "`scheduled_by_cut` and `scheduled_by_cut_says` on the `stack` \
             answer",
        ),

        // `after` on a breakpoint of `set_breakpoints`, naming a **position** in
        // the same list: this server numbers breakpoints by where they appear,
        // so a position is the only thing an agent can name. the answer carries
        // `armed: false` and `waiting_for` beside `bound`
        Facet::Sequenced => Reach::Direct(
            "`after` on a `set_breakpoints` breakpoint, with `armed` and \
             `waiting_for` on the answer",
        ),

        // an argument of the tool that carries the replacement itself. the
        // report comes back in the answer's notes and **above** the changes,
        // because it is what the changes have to be read against
        Facet::LiveReplacement => Reach::Direct(
            "`even_under_a_live_frame` on `replace_code`, with every frame still \
             on the old code in the answer",
        ),

        // `files` beside `file` on the same tool, because an agent naming one
        // path should not have to wrap it in a list to say the ordinary thing.
        // both together are one set: an agent that named a file twice meant it
        // once
        Facet::ManyFilesAtOnce => {
            Reach::Direct("`files` on `replace_code`, with one entry per file in the answer")
        }

        // an argument rather than something the tool decides: whether the map
        // beside the generated python was rewritten is a fact about what the
        // caller just did to the tree, and reading it again when nothing did
        // would cost a reload to learn nothing had changed
        Facet::Remap => {
            Reach::Direct("`remap` on `replace_code`, with what the reload installed in the answer")
        }

        // an argument of the same tool, of the answers `by retranspile`
        // printed, as it printed them: the transpile an edit of a program run in
        // place is replaced from is the caller's to have made, as a re-stage is
        Facet::Retranspiled => Reach::Direct(
            "`retranspiled` on `replace_code`, with what the reload installed in the answer",
        ),

        // an argument of the tool that starts the program
        Facet::Launcher => Reach::Direct("`launcher` on the `launch` tool"),

        Facet::Statements => Reach::Direct("`statements` on the `evaluate` tool"),
        Facet::ExceptionClasses => Reach::Direct("`classes` on `set_exception_breakpoints`"),
        Facet::StepTarget => Reach::Direct("`target` on `step_in`, from `step_in_targets`"),

        // one of the two ways the tool names what to watch, the other being a
        // scope, a name and the steps a variables answer was opened down
        Facet::WatchExpression => Reach::Direct("`expression` on `data_breakpoint_info`"),
        Facet::AttributeAccess => Reach::Direct("`access` on each breakpoint of `set_breakpoints`"),
        Facet::Suspend => Reach::Direct("`suspend` on each breakpoint of `set_breakpoints`"),
        Facet::ExceptionClassLibraries => {
            Reach::Direct("`libraries` on each of `set_exception_breakpoints`'s `classes`")
        }

        // the server speaks on its stdin, so there is no stdin of its own that is
        // not the protocol to hand a program. an agent's program takes its input
        // from a file, an argument or the environment
        Facet::InheritedStdin => Reach::Unreachable {
            why: "`bpd mcp` speaks MCP on its stdin, so the one stdin it has is the \
                  protocol, and a program reading it would be reading the agent's \
                  next call",
        },

        // the capability DAP has no route for. an MCP tool takes JSON Schema
        // input, so the typed form goes across as itself and there is no
        // convention to guess at
        Facet::HitCondition => Reach::Direct(
            "the `hits` object of a breakpoint in `set_breakpoints`, which \
             carries the kind and the count as themselves",
        ),

        Facet::ScopeSelection => Reach::Direct("`names` and `objects` on the `variables` tool"),

        Facet::GracefulEnd => Reach::Direct("`graceful` on the `terminate` tool"),
        Facet::AttachToRunning => Reach::Direct("the `attach` tool, and `detach`"),

        Facet::ValueBounds => Reach::Direct(
            "the `detail` object of `variables`, `evaluate`, `set_variable` and \
             `state`, which is per call rather than per session",
        ),

        // MCP has no push, so a second session has to be **learnable**: the
        // `sessions` tool is how an agent finds out one exists, and the
        // `session` argument is how it says which one a call is for. it is
        // required everywhere: 2026-07-28 keeps no state a request does not
        // name, and a stop number is unique in one session and no further
        Facet::Session => Reach::Direct(
            "sessions, which lists them, and the `session` handle every tool \
             that is about a program requires. a stop carries the handle of \
             the session it was reported from, and a `session` that disagrees \
             with it is refused",
        ),

        // an MCP answer is JSON, so both locations go on the frame as
        // themselves. `generated` is the pair an agent can act on — set a
        // breakpoint in it, read that file — and `mapped` is the sentence, the
        // same one DAP puts on a source's `origin`
        Facet::GeneratedLocation => Reach::Direct(
            "the `mapped` and `generated` fields of a frame in stack and in \
             state, which carry the sentence `bpd_core::Mapping` renders and \
             the generated file and line themselves",
        ),

        // the one facet an MCP tool cannot carry, and the only one that is not
        // a payload: everything else here is a shape, and JSON Schema carries
        // any shape. a terminal is a thing the client has to **have**
        Facet::Terminal => Reach::Unreachable {
            why: "there is no terminal on this side to give. an MCP client is an \
                  agent — it reads the program's output out of a tool's answer, \
                  and there is no terminal in that picture for a debuggee to run \
                  on, no keystrokes to deliver to one and nothing that would \
                  render an escape sequence. DAP's `runInTerminal` works because \
                  it asks a client that **owns** a terminal to make one, and the \
                  equivalent here would be this server opening a pseudo-terminal \
                  and calling it the agent's — which is `isatty()` answering \
                  `True` about a thing that is not a terminal, in a debugger \
                  whose whole rule is that what it reports is true. an agent \
                  that needs a program to consume input gives it a file, an \
                  argument or the environment",
        },
    }
}

/// how one thing the debugger says reaches an agent
///
/// exhaustive, for the reason [`reach_of`] is: a fact added to the core is a
/// compile error here rather than a fact an agent silently never hears
///
/// every entry is [`Carried::Pulled`], and that is the whole asymmetry between
/// the two front ends. MCP has no push — this server writes nothing that is not
/// an answer to something the client asked — so a fact that arrives while the
/// program is running is kept and handed over on the next answer instead of
/// being sent when it happens. it is a route rather than a gap, and it is the
/// one that has to be watched: a server that kept a fact and never handed it
/// over would look exactly like this until somebody read what an answer really
/// carried, which is what `crates/bpd_mcp/tests/coverage.rs` does
pub const fn carriage_of(told: Told) -> Carried {
    match told {
        Told::Logged => Carried::Pulled(
            "the `logged` key of the answer to whichever call the program was \
             running during, with the breakpoint, the file, the line, the thread \
             and which qualifying hit it was",
        ),

        Told::Pausing => Carried::Pulled(
            "`pause_armed_while_running` under the `logged` key, which is the \
             threads that were running python when the pause went on",
        ),

        // its own key rather than part of the logs. an agent that found a child
        // under `logged` would reasonably read it as a logpoint having fired
        Told::Spawned => Carried::Pulled(
            "`spawned.started` on the answer to the call the program was running \
             during, one entry per child, each saying what bpd can tell about it \
             being python and, under `taking_up`, whether bpd was asked to take \
             it up as a session of its own",
        ),

        Told::BlindSpot => Carried::Pulled(
            "`spawned.cannot_see`, beside the children rather than instead of \
             them — an agent that read `started: []` without it would conclude \
             there were none — with `silence_is_not_evidence` as the field to act \
             on",
        ),

        // its own key, and not beside the logs: a record says a catchpoint
        // decided, and this says none could
        Told::Missed => Carried::Pulled(
            "the `missed` key of the next answer: each catch with its \
             catchpoints, event and why bpd did not stop, the sentence beside \
             it, and `silence_is_not_evidence` as the field to act on",
        ),

        Told::Attached => Carried::Pulled(
            "`attached.sessions` on the next answer, and the `sessions` tool \
             afterwards. both, because MCP has no push and a **held** process \
             nothing was told about is a hung program: the answer is what makes \
             it news, and the tool is what makes it learnable by an agent that \
             was not listening",
        ),

        // its own key, for the reason a child has one: an agent that found a
        // trace record under `logged` would read it as a logpoint. bounded
        // like the logs and counted, because a busy ui writes one per scope run
        Told::Recomposed => Carried::Pulled(
            "`recompositions.records` on the answer to the call the program was \
             running during, each record whole, keeping at most two hundred \
             between calls with the rest — and what the agent's queue dropped \
             ahead of each, its `dropped_before` — counted in \
             `recompositions.dropped`",
        ),

        // its own key, for the reason a child has one: an agent that found
        // one under `logged` would read it as a logpoint firing
        Told::Unheld => Carried::Pulled(
            "`unheld_writes.writes` on the answer to the call the program was \
             running during, each with the core's sentence under `says` and the \
             write as data — the place, what it did, the thread, why no thread \
             could be held and the data breakpoints set on it — keeping at most \
             two hundred between calls and counting the rest in \
             `unheld_writes.dropped`",
        ),

        Told::Stopped => Carried::Pulled(
            "`outcome: stopped` on the answer to the control tool that let the \
             program run, with the stop, the thread, the reason and the frames — \
             one call, one answer, and no event to correlate",
        ),

        // `output_complete` is the half that would otherwise go missing: an
        // agent that read `exited` as the end of the program's output would
        // attribute a child's later lines to a run that had already ended
        Told::Exited => Carried::Pulled(
            "`outcome: exited`, carrying `exit_code` and `output_complete` — with \
             a `note` saying what still holds the stream when it is false",
        ),

        Told::Finishing => Carried::Pulled(
            "`outcome: finishing`, carrying `held` — the threads that have to be \
             resumed before the interpreter can finalize",
        ),

        // a separate outcome from `exited`, and deliberately without an
        // `exit_code` field rather than with a null one: the program is over and
        // the number is not bpd's to give
        Told::Ended => Carried::Pulled(
            "`outcome: ended`, deliberately with no `exit_code` field at all — a \
             null would read as a number that was measured",
        ),

        // the outcome DAP has nowhere to put, and the one this front end most
        // needs: every control tool here blocks until the program stops again,
        // so a deadline that passes is what the call returns
        Told::StillRunning => Carried::Pulled(
            "`outcome: timed_out`, carrying `waited_ms` and what is held now. it \
             is never rendered as a stop: nothing was held and nothing was read \
             off the program, so no location is reported for it, not even a \
             sampled one",
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::tools;

    #[test]
    fn every_tool_a_reach_names_is_a_tool_this_server_offers() {
        // the table is prose, and prose drifts. every name in it that looks like
        // a tool has to be one, or the coverage test is checking a claim about
        // something that does not exist
        let offered: Vec<&str> = tools().iter().map(|tool| tool.name).collect();

        for request in surface() {
            let (Reach::Direct(how) | Reach::OnItsOwn(how)) = reach_of(&request) else {
                continue;
            };
            let first = how
                .split([',', ' '])
                .next()
                .expect("a split always yields one piece");
            assert!(
                offered.contains(&first),
                "`{}` is said to be reached through `{first}`, which is not a \
                 tool. what is offered: {offered:?}",
                request.name()
            );
        }
    }
}
