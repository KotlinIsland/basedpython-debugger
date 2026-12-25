//! moving a frame's instruction pointer, and what that does to the frame
//!
//! two operations, and they are **not** the same act. **set next statement**
//! moves the frame that is executing to another line of the code it is running:
//! one assignment to `frame.f_lineno`, and nothing is resumed. **restart frame**
//! runs a frame again, by forcing it to *return* and rewinding its **caller** to
//! the call — two of those assignments, with the program running in between, so
//! that the frame which comes back is one the interpreter built rather than the
//! old one put back at its top. see [`Restarting`]
//!
//! everything below is about the jump, and is true of both: a restart is made of
//! two of them
//!
//! ## where the program is afterwards is derived, never waited for
//!
//! **no `LINE` event is delivered for the line a jump moves to.** measured on
//! 3.13, 3.14 and 3.15: jumping from the third statement of a three-statement
//! body back to the first runs `A, B, A, B, C` while the events are
//! `A, B, C, B, C`. the destination really is where the frame is and it really
//! does run — the event for it is simply not sent
//!
//! so [`Jumped::at`] is read **off the frame** after the assignment, and a
//! debugger that waited to be told would report the line after the one it moved
//! to. the same fact is why [`Jump::Moved::unannounced`] exists: a breakpoint on
//! the destination line does not fire as the program goes on from there, and a
//! client that was not told would watch a program run past a breakpoint it can
//! see is set. a function written on one line, and not a generator or a coroutine, is
//! the exception: a jump to that line goes to where the frame starts, which is before the line. and the program can come
//! back to the line within the statement it moved to, when that is split over source
//! lines or is a `with`: it is announced then, and a breakpoint on it fires
//!
//! ## what a jump does to the frame besides moving it
//!
//! cpython binds **every unbound local of the frame to `None`** as part of the
//! jump, and warns that it did — `RuntimeWarning: assigning None to 2 unbound
//! locals`. that is a change to the program's own state, made because the
//! debugger was asked to move, and [`Jump::Moved::bound_to_none`] is what says
//! which names it happened to. they are read back out of the frame afterwards
//! rather than predicted
//!
//! ## what a jump does not do
//!
//! it does not run the cleanup of any block it leaves. measured on 3.13, 3.14
//! and 3.15: jumping out of a `with` body does not call `__exit__`, and jumping
//! out of a `try` does not run its `finally`. cpython accepts both — this is not
//! a refusal it makes — so what is on the other side of a jump is a program with
//! a context manager still open. `bpd` does not pretend otherwise and does not
//! undo it: the frames a jump skips were not executed, and the effects they
//! would have had did not happen

use crate::exception::PythonError;
use crate::stop::Mode;
use crate::thread::Where;

/// what restarting a frame arranged, and what is going to run again
///
/// **restart frame does not move the frame it names.** it forces that frame to
/// **return** — by moving it to a line of its own code that is only loads and a
/// return — and then rewinds the **caller** to the line the call was made from,
/// so that the caller makes the call again and the interpreter builds a frame
/// that was never run before. that is what makes the locals genuinely fresh
///
/// **it does not run the cleanup of a block it leaves.** forcing the frame out
/// is an assignment to `f_lineno` like any other, and the module note above
/// applies to it unchanged: measured on 3.13 and 3.14 with a plain class context
/// manager, a restart from inside a `with` gives two `__enter__` and **one**
/// `__exit__`, and one from inside a `try/finally` runs the body twice and the
/// `finally` once. an earlier version of this claimed the opposite, on a
/// `@contextlib.contextmanager` fixture whose `finally` runs when the generator
/// is collected rather than when the block is left
///
/// the unit is the caller's **line**, not the call. everything on that line
/// runs again, which is why a line carrying anything observable besides the one
/// call is refused rather than restarted — see [`Unrestartable`]
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Restarting {
    /// the frame that was forced out, and where it was when it was
    pub frame: Where,

    /// the line of its own code object it was moved to, so that it returns
    ///
    /// **it was moved partway into that line, not to its start.** the exit is
    /// the point where a return's value is loaded, so that the loads and the
    /// return are all that runs — and cpython fuses a function's implicit
    /// `return None` onto the last statement's line, so that point is usually in
    /// the middle of a range rather than at its start. a client rendering this
    /// is naming the line the frame returned *from*, which is the honest thing
    /// to show; it is not a line the whole of which ran
    pub exit_line: u32,

    /// the caller, at the line it is going to run again
    ///
    /// its `line` is the call line: the whole of it re-executes, and the frame
    /// the restart produces is the one that line's call builds
    pub caller: Where,

    /// the names the forced return's value is written into before the rewind
    ///
    /// **not always the caller's own locals.** `STORE_GLOBAL` is allowed beside
    /// the call, so `global stashed; stashed = f(1)` puts one of these in the
    /// **module's** globals and the caller's locals are empty. an earlier
    /// version of this said "the names the caller's line binds", and a client resolving
    /// that against a Locals scope found nothing and concluded the value was
    /// untouched
    ///
    /// the forced return is a **real** return with a real value, so the rest of
    /// the call line runs with it: `got = f(x)` stores it in `got`. that is a
    /// value the program never computed, sitting in a live frame, and it is
    /// here because nothing else in a session would ever mention it
    ///
    /// it is overwritten when the restarted call returns for real. until then
    /// it is what the caller holds, and a client reading the caller's locals
    /// during the restarted run is reading this rather than the program's
    pub disturbed: Vec<String>,

    /// whether the frame was inside a `with` or a `try` when it was forced out
    ///
    /// its offset was covered by an entry of its code object's exception table.
    /// carried so that "no `__exit__` and no `finally` ran" is said when there
    /// **was** one to run and not otherwise: it is true of the operation either
    /// way, and a caveat repeated at every restart is one a reader skips
    pub inside_a_block: bool,

    /// names in the forced-out frame that run code of the program as it dies
    ///
    /// a value whose type defines `__del__`, or a suspended generator — closing
    /// one throws `GeneratorExit` into it, which runs its `finally` and the
    /// `__exit__` of any `with` inside it. the frame dies **now**, at a moment
    /// the program never reached, so these run now
    ///
    /// **not a closed list, in two directions.** bpd cannot know whether the
    /// frame was the last holder, so these are what *may* run; and its scan sees
    /// a `__del__` on a type and a suspended generator, not a finaliser a C type
    /// keeps to itself — so an empty list is not "nothing runs". the unqualified
    /// fact stays in the sentence that is always said; this only **names** what
    /// can be named, because "finalising can run arbitrary code" is a sentence
    /// nobody can act on and `conn` is one they can
    pub finalising: Vec<String>,

    /// locals of the forced-out frame that held nothing before the move and
    /// hold `None` after it
    ///
    /// cpython's doing rather than `bpd`'s, exactly as for any other jump. read
    /// back out of the frame rather than predicted. it is reported even though
    /// the frame is about to die, because the frame is **live** at the moment
    /// the answer is made and a client reading its locals then reads these
    pub bound_to_none: Vec<String>,

    /// exceptions in flight in the forced-out frame, which the move out of it
    /// threw away — see [`discarding_told`]
    pub discarding: Vec<PythonError>,

    /// breakpoints this restart passes over, on the lines it moves to
    ///
    /// no `LINE` event is delivered for the instruction a jump lands on, and a
    /// restart makes **two** jumps. so it is both the lines from the
    /// [`Restarting::exit_line`] to the return, which really do execute, and the
    /// caller's call line the rewind lands on. either can be announced again on the
    /// way, when it is split over source lines or is the line the caller starts on,
    /// and it is passed over then too: a stop there would take the restart off. a
    /// breakpoint on one is still set and fires the next time the program comes to that
    /// line, which can be in the restarted call itself
    ///
    /// one list rather than two: they are breakpoint ids, and what a client does
    /// with them is look them up
    pub unannounced: Vec<u32>,

    /// how the program was moving while this was arranged
    pub mode: Mode,
}

impl Restarting {
    /// what a restart did that neither protocol has a field for
    ///
    /// **here** rather than in each adapter, because two of these are claims
    /// about the program's state and a front end that worded one differently
    /// would be a front end somebody trusts differently. it was written three
    /// times — twice in the DAP adapter and once in MCP's renderer — and the
    /// sentence about cleanup existed on only one of the three paths
    ///
    /// each front end still adds its own: DAP says nothing about waiting for a
    /// stop because its `stopped` event is the wait, and MCP has to say it
    /// because an agent would otherwise ask this stop another question
    #[must_use]
    pub fn told(&self) -> Vec<String> {
        let mut told = vec![format!(
            "`{}` was forced to return from line {} and the thread has been let \
             go — `{}` will run line {} again, the **whole** line. the frame is \
             gone, so anything it was the **last holder** of is finalised now, \
             which can run a `__del__`",
            self.frame.function, self.exit_line, self.caller.function, self.caller.line,
        )];
        // **every one of the rest is conditional, and that is the point.** they
        // were three unconditional paragraphs saying what forcing any frame out
        // does, which is true of the operation rather than of this use of it —
        // read once and skipped forever after, taking the lines that do matter
        // with them. what is here now is what happened this time
        if self.inside_a_block {
            told.push(format!(
                "**no block cleanup:** `{}` was inside a `with` or a `try` at \
                 line {}, and the move out is a jump — so no `__exit__` and no \
                 `finally` ran",
                self.frame.function, self.frame.line,
            ));
        }
        if let Some(discarded) = discarding_told(&self.discarding) {
            told.push(discarded);
        }
        if !self.finalising.is_empty() {
            told.push(format!(
                "{} in `{}` are ones bpd can see run code when they are \
                 released — a `__del__`, or a suspended generator whose \
                 `finally` runs when it is closed. it cannot see a finaliser a C \
                 type keeps to itself, so this is what it found rather than what \
                 there is",
                named(&self.finalising),
                self.frame.function,
            ));
        }
        if !self.disturbed.is_empty() {
            told.push(format!(
                "{} now hold the forced return's value — a value the program \
                 never computed — until the restarted call finishes. they are \
                 names `{}` binds in its **own** locals, never a global or a \
                 cell: a line that writes one of those after the call is refused",
                named(&self.disturbed),
                self.caller.function,
            ));
        }
        if !self.unannounced.is_empty() {
            told.push(format!(
                "breakpoint(s) {} are on a line this restart passes over, on the \
                 way out of the frame or on the way back to the call, and will not \
                 fire there. they are still set, and fire the next time the program \
                 comes to that line, which can be in the restarted call itself",
                self.unannounced
                    .iter()
                    .map(u32::to_string)
                    .collect::<Vec<_>>()
                    .join(", "),
            ));
        }
        // **`bound_to_none` is deliberately not narrated.** it is a real change
        // to the frame and the field carries it, but the frame is destroyed
        // microseconds later — so a sentence saying those names "hold `None`
        // now" is read after the thing holding them has gone. a reader asked
        // what it meant, and the honest answer was that it meant nothing to them
        told
    }
}

/// a list of names, as a sentence rather than as a rust value
///
/// `{:?}` on a `Vec<String>` renders `["b"]`, which is debug output in the
/// middle of an english sentence — a reader asked what it was supposed to mean
fn named(names: &[String]) -> String {
    names
        .iter()
        .map(|name| format!("`{name}`"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// what a move out of a handler did with the exceptions in flight there
///
/// one sentence, in one place, for every answer that moves a frame — a jump, a
/// reset, a rewind's forced return and an unwind's — because each of them can
/// be made from inside a `finally` the exception is running, or at a `with`
/// line before its `__exit__` has been called, and each then **throws the
/// exception away**: cpython's move pops it off the frame's stack with
/// everything else. the program would have re-raised it, or handed it to
/// `__exit__`, and it will now do neither
///
/// an exception an `except` already caught is not one of these. the handler
/// took it, and leaving the handler early is not discarding anything that was
/// going anywhere
///
/// `None` when there was nothing in flight, which is almost always
#[must_use]
pub fn discarding_told(discarding: &[PythonError]) -> Option<String> {
    if discarding.is_empty() {
        return None;
    }
    let listed = discarding
        .iter()
        .map(|error| format!("`{error}`"))
        .collect::<Vec<_>>()
        .join(", ");
    Some(format!(
        "**an exception in flight was thrown away:** {listed} had not been \
         caught where the frame was — a `finally` that would re-raise it, an \
         `except` that had not matched it yet, or a `with` line before \
         `__exit__` saw it — and the move dropped it with the rest of the \
         frame's stack. it will not be raised and no `__exit__` will see it. \
         `sys.exception()` is put back to what was being handled outside that \
         block",
    ))
}

/// what retrying a frame from an exception stop arranged
///
/// **nothing was moved, and nothing could be.** cpython moves no frame while
/// the thread is in a `RAISE` or a `PY_UNWIND` — see [`Blocked::NotAtALine`].
/// what it does deliver is a line event in the first frame on the way down that
/// has a `try` or a `with` around where it is, and the caller was checked to be
/// one. so the exception is let go and propagates as the program's own
/// unwinding, and at that line event, before the handler has run anything of
/// the program, the caller is rewound to the call — which discards the
/// exception — and makes the call again
///
/// what that buys over a restart from a line is the cleanup. the frames the
/// exception leaves on its way run their own `finally` blocks and `__exit__`
/// methods, **once**, exactly as they would have without a debugger: measured
/// on 3.13, 3.14, 3.14t and 3.15, against a callee with a `with` and a
/// `try/finally` of its own, both ran for the call that raised and then again
/// for the retried call, and the caller's own `with` stayed open across the
/// retry and was exited once at the end. nothing is forced to return, so no
/// value the program never computed is written anywhere
///
/// the unit is still the caller's **line**: it runs again from its start. only
/// what ran before the call is asked about, because the rest of the line never
/// ran — the call raised
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Retrying {
    /// the frame being retried, where it was when the exception was in flight
    pub frame: Where,

    /// the exception that will be discarded when the caller is rewound
    pub discarding: PythonError,

    /// the frames the exception will leave on its way, innermost first
    ///
    /// the frame being retried is the last of them. each runs its own cleanup
    /// as it goes — that is the program unwinding, not bpd — and each is gone
    /// afterwards, as it would have been
    pub unwound: Vec<Where>,

    /// the caller, at the line it is going to run again
    pub caller: Where,

    /// the line of the caller's handler where the rewind is made
    ///
    /// the `finally`, the `except` or the `with` line around the call, which is
    /// where cpython delivers the line event. the rewind happens before that
    /// line runs anything, so an `except` there never matches and a `with`'s
    /// `__exit__` is not called — the block stays open around the retried call
    pub handler_line: u32,

    /// breakpoints on the call line that will not fire for the pass the rewind
    /// lands in
    ///
    /// passed over for the reasons [`Restarting::unannounced`] gives. they are still
    /// set and fire the next time the line runs
    pub unannounced: Vec<u32>,

    /// how the program was moving while this was arranged
    pub mode: Mode,
}

impl Retrying {
    /// what a retry does that neither protocol has a field for
    ///
    /// here for the reason [`Restarting::told`] is: both front ends render it,
    /// and a claim about the program worded twice is trusted twice
    #[must_use]
    pub fn told(&self) -> Vec<String> {
        let mut told = vec![format!(
            "the thread has been let go with `{}` still in flight. it propagates \
             as the program's own unwinding, leaving {} — each runs its own \
             `finally` blocks and `__exit__` methods, once, as it would have \
             without a debugger. when it reaches `{}` at line {}, before \
             anything there runs, `{}` is rewound to line {} and runs the \
             **whole** line again, discarding the exception",
            self.discarding,
            named(
                &self
                    .unwound
                    .iter()
                    .map(|frame| frame.function.clone())
                    .collect::<Vec<_>>()
            ),
            self.caller.function,
            self.handler_line,
            self.caller.function,
            self.caller.line,
        )];
        told.push(format!(
            "if something on the way catches it, or raises another exception, \
             the program goes on as it would have and the retry is abandoned \
             where control leaves `{}` — the stop that says so names which",
            self.frame.function,
        ));
        told.push(
            "nothing the call that raised did is undone: a global it wrote, an \
             argument it mutated, a file it opened stay as they are, and the \
             retried call runs against them"
                .to_string(),
        );
        if !self.unannounced.is_empty() {
            told.push(format!(
                "breakpoint(s) {} are on line {}, which the rewind moves to, and \
                 will not fire for the pass it lands in. they are still set",
                self.unannounced
                    .iter()
                    .map(u32::to_string)
                    .collect::<Vec<_>>()
                    .join(", "),
                self.caller.line,
            ));
        }
        told
    }
}

/// what became of a restart
///
/// deliberately not a `bool` and deliberately not [`Jumped`]: the two outcomes
/// leave the program in **different** states. an arranged restart has already
/// forced a frame out and the thread has been let go to finish it; a refused
/// one moved nothing and the thread is still held exactly where it was
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "restarted", rename_all = "snake_case")]
pub enum Restarted {
    /// the frame was forced out and the caller will make the call again
    ///
    /// the thread has been **let go** to finish it, and where it gets to
    /// arrives as a stop of its own: [`crate::StopReason::Restarted`] when the
    /// fresh frame is entered, and [`crate::StopReason::RestartAbandoned`] when
    /// it could not be finished after the frame had already gone — carrying
    /// which of [`crate::Abandoned`]'s reasons it was, a list that is
    /// `non_exhaustive` and is not enumerated here for that reason
    ///
    /// or a third: anything else that holds this thread first — a breakpoint,
    /// an exception, a pause — takes the restart off, and the stop it makes
    /// says so in [`crate::Stop::taken_off`]. a stopped world does not take it
    /// off: a parked thread is asked nothing, and carries on with it when the
    /// world goes
    Arranged(Restarting),

    /// the frame was run again where it stood, and the thread is still in it
    ///
    /// no second stop follows this one and none should be waited for. the frame
    /// is at its first line now, the caller was never touched, and nothing on
    /// the caller's line was re-executed — see [`Reset`]
    Reset(Reset),

    /// frames above the one asked about are being forced out so that it can be
    /// reset
    ///
    /// **the thread has been let go**, unlike [`Restarted::Reset`]. the reset
    /// itself arrives as [`crate::StopReason::FrameReset`] once the frames above
    /// have returned — or as [`crate::StopReason::RestartAbandoned`]
    /// if another tool of the program's own raised on the way
    Unwinding(Unwinding),

    /// at an exception stop: the exception is let go, and the frame's caller
    /// will be rewound to the call when the exception reaches it
    ///
    /// **the thread has been let go**, as for [`Restarted::Arranged`], and the
    /// same two stops can follow: [`crate::StopReason::Restarted`] at the first
    /// line of the fresh frame, or [`crate::StopReason::RestartAbandoned`]
    /// saying why the retry was not made — or a stop of something else that
    /// held the thread first, a breakpoint in a `finally` on the way being the
    /// ordinary one, which took the retry off and says so in
    /// [`crate::Stop::taken_off`]. see [`Retrying`]
    Retrying(Retrying),

    /// cpython refused to move the frame to an exit on any of its lines
    ///
    /// no code of the program ran: a refused assignment to `f_lineno` moves
    /// nothing and binds nothing — measured on 3.13, 3.14 and 3.14t — so the
    /// thread is still held where it was
    ///
    /// **not quite "nothing happened",** which is what this said. deciding a
    /// refusal reads the frame's bytecode, and reading it imports `dis` into the
    /// debuggee — with `opcode` and `_opcode` behind it. no frame moved and no
    /// name of the program's changed, but `sys.modules` did, and a debuggee can
    /// see that. it is disclosed in [`WHAT_READING_THE_BYTECODE_COSTS`] rather
    /// than glossed
    ///
    /// it is usually not this request that imported it. a stack says of each
    /// frame whether a restart would be taken up —
    /// [`crate::FrameKind::Python::restartable`] — and that is decided off the
    /// same bytecode, so the first stack bpd describes is where `dis` arrives.
    /// what it still is not is an import at agent startup: a session that never
    /// asks for a stack or a restart is never charged for it
    Refused {
        /// the line of every exit that was offered to cpython, in the order they
        /// were
        /// tried
        ///
        /// more than one because a function can have several returns and
        /// cpython accepts a move to some of them and not others — a `return`
        /// inside a `for` body answers `can't jump into the body of a for loop`
        /// while a `return` at the top level of the same function is fine
        tried: Vec<u32>,
        /// cpython's own refusal of the last one, with its reason intact
        error: PythonError,
    },
}

/// what a jump did, and where the frame is now
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Jumped {
    /// where the frame is **now**, read off the frame after the attempt
    ///
    /// after a refusal this is where it still is, read the same way rather than
    /// assumed from the fact that the jump did not happen
    pub at: Where,
    /// what became of it
    pub outcome: Jump,
    /// how the program was moving while this was done
    pub mode: Mode,
}

/// what became of a jump
///
/// deliberately closed, and deliberately not a `bool`: a jump that cpython
/// refused carries cpython's own reason, and a caller that was handed `false`
/// would have to invent one
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "jumped", rename_all = "snake_case")]
pub enum Jump {
    /// the frame moved
    Moved {
        /// the line it was on before
        from: u32,
        /// locals that held nothing before the jump and hold `None` after it
        ///
        /// cpython's doing rather than `bpd`'s: assigning to `f_lineno` binds
        /// every unbound local of the frame to `None` and warns that it did.
        /// read back out of the frame after the jump, so this is what the frame
        /// really holds rather than what it was expected to
        bound_to_none: Vec<String>,
        /// breakpoints on the destination line that will **not** fire as the
        /// program goes on from there
        ///
        /// no `LINE` event is delivered for the instruction a jump lands on, so a
        /// breakpoint bound there is not offered the line as it begins. it is still
        /// set, and it fires when the program next comes to the line — which can be
        /// before the statement is over, when it is split over source lines or is a
        /// `with`
        ///
        /// a function written on one line, and not a generator or a coroutine, is
        /// the exception: a jump to that line goes to where the frame starts, with the line still ahead of it, so a
        /// breakpoint there does fire and is not named here
        unannounced: Vec<u32>,
        /// exceptions in flight where the frame was, which the move threw away
        /// — see [`discarding_told`]
        discarding: Vec<PythonError>,
    },

    /// cpython refused it, and the frame did not move
    Refused {
        /// the line that was asked for
        wanted: u32,
        /// cpython's own refusal, with its reason intact
        ///
        /// `can't jump into the body of a for loop`,
        /// `can only jump from a 'line' trace event`, `line 3 comes before the
        /// current code block`. every one of them names something the caller can
        /// act on, and rewriting them into a message of `bpd`'s would lose that
        error: PythonError,
    },
}

/// what deciding a restart costs the debuggee even when it is refused
///
/// one sentence, in one place, because it belongs on both front ends and a
/// second copy is how the two drift. it is a **disclosure**, not a warning: the
/// import is how the bytecode gets read at all, and reading it is what lets a
/// refusal be decided before anything moves
///
/// **and not only a restart's.** a stack says of every frame whether a restart
/// would be taken up, decided off the same bytecode, so describing a stack is
/// the usual first reader — the sentence says so, rather than letting a refused
/// restart take the blame for an import that happened at the stop
///
/// **deliberately not a list.** an earlier version named `dis`, `opcode` and
/// `_opcode`, and the real delta is 13 modules on 3.13 and 15 on 3.14 — a
/// closed list in a sentence whose whole point is "a program can tell" is the
/// same defect as no sentence at all. the floor it does claim is pinned by
/// `the_disclosure_does_not_undercount_what_reading_the_bytecode_imports`
pub const WHAT_READING_THE_BYTECODE_COSTS: &str = "reading a frame's bytecode — which bpd does for every stack it \
     describes, to say which frames can be restarted, as well as for a restart — \
     imports `dis` into the debuggee once, and everything `dis` imports with it: \
     more than a dozen modules, and which ones depends on the interpreter. no \
     frame moved and no name of the program's changed, but `sys.modules` did, \
     and a program that inspects it can tell";

/// why a frame cannot be restarted
///
/// only about **restart frame**. set next statement moves to a line the caller
/// named, and whether that line is reachable is cpython's answer rather than
/// this one
///
/// every one of these is decided **before anything is attempted**, off the
/// bytecode of the frame and of its caller. that is the whole shape of this
/// feature: a restart either runs none of the program's code because it was
/// refused, or it is one bpd has read the instructions for and knows what
/// re-running them does. there is no case where it finds out halfway
///
/// "cannot disturb the program" is what this said, and reading the bytecode
/// imports `dis` into the debuggee — see [`WHAT_READING_THE_BYTECODE_COSTS`]
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "unrestartable", rename_all = "snake_case")]
#[non_exhaustive]
pub enum Unrestartable {
    /// the frame is one its driver sends into rather than one that is called
    ///
    /// a generator, a coroutine or an async generator. what rules all three out
    /// is that `f_back` is **whoever resumed the frame**, which need not be
    /// what produced it — and the whole mechanism is "make the caller's line
    /// build the frame again"
    ///
    /// measured on 3.13, 3.14 and 3.14t, and both halves are worse than a
    /// missed opportunity:
    ///
    /// - a **generator** forced out returns, so `next(it)` raises
    ///   `StopIteration` — which propagates out of the caller instead of
    ///   reaching a line event, and the program dies. the caller's line
    ///   `second = next(it)` passes every other test this enum makes, so
    ///   nothing else would have caught it
    /// - a **coroutine** driven by a task has `f_back` inside the event loop —
    ///   `asyncio.events.Handle._run` — and rewinding *that* line answered
    ///   `InvalidStateError: __step(): already done`. the loop, not the
    ///   program's frame, is what got rewound
    ///
    /// a coroutine awaited in place *does* restart correctly, and it is refused
    /// with the rest because nothing in the frame distinguishes it from the
    /// task case: both are a coroutine frame whose `f_back` is a python frame
    Suspendable {
        /// which of the three it is, in the words `co_flags` distinguishes
        kind: Suspendable,
    },

    /// nowhere in its code object returns without running the program first
    ///
    /// a frame is forced out by moving it to the point where a return's value is
    /// loaded, so that the loads and the return are all that runs. what is left
    /// over is a function **every** return of which returns an expression —
    /// `def size(path): return path.stat().st_size` has one `RETURN_VALUE` and
    /// the instruction before it is the call. there is no sequence in such a
    /// function that produces a value and returns without running its code, so
    /// there is nothing to move to
    NoCleanExit,

    /// the exit is there, and bpd could not make cpython able to name it
    ///
    /// `frame.f_lineno` lands only on a `co_lines` range start, and the exit is
    /// usually in the middle of one — so bpd puts a line table in front of the
    /// code object for the length of one assignment, carrying a line the code
    /// object does not otherwise have, starting at the exit. this is that
    /// mechanism failing to establish itself
    ///
    /// it fails **closed**: the table is put back, the frame is not written to,
    /// and this says which half could not be established rather than reporting a
    /// function that has an exit as one that does not
    ExitNotAddressable {
        /// the line the exit is on
        line: u32,
        /// which half
        part: Address,
    },

    /// nothing bpd would report called it
    ///
    /// the mechanism rewinds the **caller** — that is where the fresh frame
    /// comes from. the outermost frame of the program has no caller but bpd's
    /// own bootstrap, and there is nothing above it to run the call again
    NoCaller,

    /// something else on the caller's line would run again with it
    ///
    /// the rewind re-executes the caller's whole line, so **everything** on it
    /// runs a second time. what is permitted there is an allow list of
    /// instructions that provably run no code of the program — loads, stack
    /// shuffles, and a store into the names the caller's line binds — and anything else is
    /// refused by name
    ///
    /// an allow list rather than a list of the dangerous ones, deliberately: an
    /// opcode a future interpreter adds is refused rather than silently
    /// permitted. measured shapes, all of them ordinary lines:
    ///
    /// | the line | what is on it | why |
    /// | --- | --- | --- |
    /// | `x = f(obj.attr)` | `LOAD_ATTR` | a property runs user code |
    /// | `x = f(d[k])` | `BINARY_OP` | `__getitem__` runs user code |
    /// | `x = f(k + 1)` | `BINARY_OP` | `__add__` runs user code |
    /// | `if f(k):` | `TO_BOOL` | `__bool__` runs user code |
    /// | `obj.slot = f(k)` | `STORE_ATTR` | a setter runs, with the forced return's value |
    SomethingElseOnTheLine {
        /// the caller's line the call is on
        line: u32,
        /// the instruction that is not on the allow list, by `opname`
        opcode: String,
    },

    /// the caller's line makes more than one call, and all of them would re-run
    ///
    /// `[f(), f()]`, a conditional expression with a call in each branch. the
    /// unit of a rewind is the line, so a line with two calls on it re-runs a
    /// call that had **already completed** — measured: the caller's own list
    /// gains an entry
    ///
    /// counted over **every** range the line has rather than the one the caller
    /// is stopped in. `co_lines` yields a range per contiguous run, and a
    /// conditional expression has one per branch — each of which looks like an
    /// ordinary single call on its own
    ///
    /// a comprehension is **not** one of these: PEP 709 inlines it into the
    /// enclosing frame, so its call really is the only `CALL` on the line, and
    /// what refuses it is the `GET_ITER` and `LOAD_FAST_AND_CLEAR` the construct
    /// puts there — see [`Unrestartable::SomethingElseOnTheLine`]
    MoreThanOneCall {
        /// the caller's line the call is on
        line: u32,
        /// how many calls that line makes
        calls: u32,
    },

    /// the call is the last thing the caller does, so no line event follows it
    ///
    /// the rewind can only be driven from a `LINE` event: cpython answers
    /// `can only jump from a 'line' trace event` to anything else, so
    /// `PY_RETURN` cannot drive it. when a `RETURN` lies **after the call** in
    /// the span, execution never enters another line of the caller and there is
    /// nowhere the rewind could be made from
    ///
    /// after the call, specifically. one **before** it means the span crosses a
    /// copy boundary, which is [`Unrestartable::CopiedLine`] and a different
    /// fact — reporting that as this one told a caller that already binds its
    /// result to a name to bind its result to a name
    NothingRunsAfterTheCall {
        /// the caller's line the call is on
        line: u32,
    },

    /// the call reads back a name the same line stores into
    ///
    /// `x = f(x)`. the forced return really returns, so the rest of the line
    /// runs and `x` holds a value the program never computed **before** the
    /// rewind — and the re-executed line then calls `f` with bpd's invention
    /// rather than with the program's value. the restarted call would not be the
    /// call that was restarted
    TheCallReadsWhatItStores {
        /// the caller's line the call is on
        line: u32,
        /// the name that is both read and written
        name: String,
    },

    /// the line has more than one copy of its instructions
    ///
    /// cpython **duplicates** a `finally` body: one copy for the normal path and
    /// one for the exception path. so one call inside a `finally` has two `CALL`
    /// instructions, in two `co_lines` ranges of the same line — and when the
    /// caller is stopped in the second, the span the analysis would read starts
    /// in the first and swallows both
    ///
    /// the shape is genuinely restartable. what bpd cannot do is say **which
    /// copy a rewind would land in**: cpython picks the destination by stack
    /// depth rather than by offset, and that is interpreter internals this
    /// project will not hand-maintain. so it is refused, and the reason is that
    /// rather than something about the call
    CopiedLine {
        /// the caller's line the call is on
        line: u32,
        /// how many separate runs of instructions the line's code is in
        ///
        /// `co_lines` ranges, not copies of a body — the two coincide for a
        /// duplicated `finally` and for very little else. calling this `copies`
        /// is what let the sentence assert a `finally` that, in most of the
        /// cases that reach it, is not there: a call split over source lines, a
        /// `with` header, a loop header and a decorator all put a line's code in
        /// more than one run
        runs: u32,
    },

    /// every way out of the frame reads a name that would raise
    ///
    /// a forced exit has to **return**, and two reads on the allow list raise
    /// instead when the frame does not hold what they name: `LOAD_DEREF` on a
    /// cell that holds nothing, and `LOAD_GLOBAL` on a name in neither globals
    /// nor builtins. cpython binds a frame's unbound **locals** to `None` as
    /// part of a move and leaves both of those alone
    ///
    /// this is what a function whose every `return` reads one gets, instead of
    /// [`Unrestartable::NoCleanExit`] — which would send somebody looking for a
    /// `return` they can see they already have
    ExitWouldRaise {
        /// which frame's line this is about
        whose: Whose,
        /// the line, in the frame [`Whose`] names — one that would otherwise
        /// have been an exit, or the caller's own call line
        line: u32,
        /// the name whose read raises
        name: String,
    },

    /// the caller is stopped at an instruction with no line of the source
    ///
    /// there is no line to rewind to, and picking a nearby one would be picking
    /// which statement runs again
    /// **no producer test, and the reason is that nothing can produce it.** the
    /// caller is found by locating `f_lasti` in the caller's own `co_lines`, and
    /// a frame that is executing a call is executing an instruction its own line
    /// table covers — cpython emits a line-table entry for every instruction it
    /// can stop at. so this is the branch that fires if that stops being true,
    /// and it names the offset rather than guessing a nearby line, because a
    /// guess would be guessing which statement runs again
    CallerHasNoLine {
        /// the instruction offset the caller is stopped at
        lasti: u32,
    },

    /// a namespace the span reads or writes is not a plain dictionary
    ///
    /// **both halves of this are program code, and only one of them was
    /// checked.** a `STORE_NAME` into a class body built through a `__prepare__`
    /// of its own runs that mapping's `__setitem__`. and a `LOAD_GLOBAL` whose
    /// globals is a **dict subclass** falls off cpython's exact-dict fast path
    /// and calls `PyObject_GetItem`, running `__getitem__` or `__missing__` —
    /// measured: a callee exiting through `return LATE` ran the program's
    /// `__missing__` during the forced exit, and the answer said `Arranged`
    ///
    /// so a span that reads a global or a name, or writes one, is permitted only
    /// when the mapping behind it is an **exact** dict
    NamespaceIsNotADict {
        /// which frame's line this is about
        whose: Whose,
        /// whether the instruction reads through the namespace or writes to it
        access: Access,
        /// which of the frame's mappings it is
        through: Through,
        /// the line, in the frame [`Whose`] names
        line: u32,
        /// what the namespace is, by type name
        namespace: String,
    },
    /// the tail writes a name the restarted call could read, and bpd cannot see
    /// whether it does
    ///
    /// [`Restarting::disturbed`] and the read guard both track names **on the
    /// caller's line**, and neither sees state the *callee* reads that the tail
    /// writes and the caller's line never reads back. measured: `got, G = f(),
    /// 99` with `global G` and an `f` that reads `G` answered `Arranged` and
    /// reported `Restarted`, and the restarted call read `99` where every
    /// undebugged run reads `1` — the program's own output changed and nothing
    /// said so. a cell shared with a closure does the same
    ///
    /// so `STORE_GLOBAL` and `STORE_DEREF` after the call are refused outright,
    /// and so is **any** `STORE_NAME` when the caller's locals are its globals —
    /// which is a module body, and also an `exec` given only globals or a class
    /// body whose `__prepare__` returns `globals()` — measured, and all three
    /// are the same hazard. bpd would have to read the
    /// callee's code, and everything it calls, to do better, and a debugger that
    /// guesses at that is worse than one that says it cannot know
    ///
    /// **what this costs, measured over both stdlibs.** a tail that writes a
    /// global or a cell is 143 of 7401 permitted call sites on 3.13 and 150 of
    /// 7520 on 3.14. the module-body rule is the larger one and wants its own
    /// denominator rather than that one: of the 1128 permitted sites that are
    /// **in** a module body on 3.13, 520 are refused and 608 still restart; on
    /// 3.14 it is 537 of 1156, with 619 restarting. a little under half, and a
    /// majority of module-level calls are unaffected — an earlier version of
    /// this said "very nearly every module-level restart", which was asserted
    /// rather than measured and is wrong by about a factor of two
    ///
    /// the module-body case is refused rather than excused because the
    /// alternative was to treat it and `got, G = f(), 99` on **likelihood rather
    /// than on kind**, and "unlikely" is not a justification this project takes.
    /// what survives is any module-level line that stores nothing **after** the
    /// call: a bare call statement, one whose result is discarded, a decorator,
    /// and `f(w := 3)`, whose store lands before the call
    TailWritesSharedState {
        /// the caller's line the call is on
        line: u32,
        /// the name the tail writes that the callee might read
        name: String,
    },

    /// the frame was not entered by a call, so there is no call to make again
    ///
    /// a restart rewinds the **caller** to the call it made. a frame reached
    /// another way has no such instruction: measured on 3.13 and 3.14, the frame
    /// of a property reached by `got = sink(obj.attr)` has its caller stopped at
    /// `LOAD_ATTR`, a comprehension over a custom iterator has it at `FOR_ITER`,
    /// and an `await` has it at `SEND`
    ///
    /// separate from [`Unrestartable::SomethingElseOnTheLine`] because the two
    /// were one variant and one sentence, and that sentence ended "put the call
    /// on a line of its own, with its arguments already in locals" — advice for
    /// a line that already looks like that, about a call that does not exist
    ///
    /// **`SEND` is deliberately not named here.** an `await` does stop the
    /// caller at `SEND`, but the frame it enters is a coroutine and
    /// [`Unrestartable::Suspendable`] refuses it before this analysis runs; the
    /// frame an `await` reaches that could produce this is `__await__`, entered
    /// at `GET_AWAITABLE`. and it is not true that nothing the user writes
    /// changes it: `next(it)` restarts where a `for` loop's `FOR_ITER` does not,
    /// and a property getter restarts once its `fget` is on a line of its own.
    /// **`type(obj).attr.fget(obj)` is not that line** — it is two calls, so it
    /// is refused as [`Unrestartable::MoreThanOneCall`]; an earlier version of
    /// this message offered it as the remedy and it did not work
    NotEnteredByACall {
        /// the caller's line it is stopped on
        line: u32,
        /// the opcode the caller is stopped at, which is how it entered
        opcode: String,
    },

    /// the span does something with the call's value that bpd cannot follow
    ///
    /// `disturbed` is worked out by walking the rest of the line and tracking
    /// which stores consume the value the call left on the stack. the walk knows
    /// every opcode the allow list permits, and it models the stack from the
    /// call's own value down — what the caller pushed **before** the call is not
    /// modelled, and does not need to be, because none of it came from the call
    ///
    /// so what it gives up on is a `SWAP` it cannot follow: one that would put
    /// the call's value below that floor, where a later store could still reach
    /// it and this could not see, and one on an empty modelled stack, where
    /// there is no top to swap at all. swept over both stdlibs, no permitted call site
    /// has a `SWAP` after the call at all — 0 of 7401 on 3.13 and 0 of 7520 on
    /// 3.14 — so this is a door left locked rather than one anybody walks into
    ///
    /// **an earlier version blamed the allow list and the walk drifting apart,**
    /// and fired on about one permitted call site in a hundred: it seeded the
    /// stack with one slot and treated any pop past it as unmodellable, so
    /// `first, second = spare, f(1)` was refused. nothing had drifted — a value
    /// below the floor is an answer, not a gap
    ///
    /// refused rather than guessed, because the alternative is naming the wrong
    /// slots as holding a value the program never computed, which is the thing
    /// `disturbed` exists to say
    SpanNotUnderstood {
        /// the caller's line the call is on
        line: u32,
    },

    /// at an exception stop: nothing in the caller catches or cleans up around
    /// the call, so the exception passes through it without a line event
    ///
    /// a frame moves only from a line event, and while an exception is in
    /// flight cpython delivers one in a frame it passes through **exactly when
    /// that frame has a handler covering where it is** — a `try` or a `with`.
    /// measured on 3.13, 3.14, 3.14t and 3.15: a frame without one gets a
    /// `RAISE` and a `PY_UNWIND` and nothing else, and `frame_lineno_set_impl`
    /// answers `can only jump from a 'line' trace event` to both. so the caller
    /// is never somewhere it can be rewound from
    ///
    /// decided off the caller's exception table, which is what cpython itself
    /// looks a handler up in
    NoHandlerAroundTheCall {
        /// the caller's line the call is on
        line: u32,
    },

    /// at an exception stop: the handler around the call executes something
    /// before cpython delivers a line event in it
    ///
    /// the handler is entered and runs straight through until its first
    /// instruction on a line other than the call's — that is where the line
    /// event is, measured against the interpreter in 16 shapes on 3.13, 3.14,
    /// 3.14t and 3.15 with no disagreement. what may come before it is an allow
    /// list, `PUSH_EXC_INFO` and loads. anything else has run, and may have
    /// changed what the exception is or whether it is handled, before there is
    /// a moment to rewind from. the common shape is a call inside an `except`
    /// body: the handler around it is the cleanup that ends the `except`, and
    /// it runs `POP_EXCEPT` on no line at all and re-raises — measured on all
    /// four builds
    HandlerRunsBeforeItsLine {
        /// the caller's line the call is on
        line: u32,
        /// the first instruction of the handler not on the allow list
        opcode: String,
    },

    /// at an exception stop: the caller's line made calls that finished before
    /// the one that raised, and a retry runs the line from its start
    ///
    /// only the calls **before** it count. the rest of the line never ran — the
    /// call raised — so the retried call runs them once, as the program would
    /// have
    FinishedCallsBeforeIt {
        /// the caller's line the call is on
        line: u32,
        /// how many calls on it finished before the one that raised
        finished: u32,
    },

    /// the frame was not called by its caller's line directly
    ///
    /// something native stands between them: `sorted`'s `key`, a class whose
    /// `__init__` the type's call runs, a C function calling back into python.
    /// `f_back` skips native code, so the caller looks like the frame that made
    /// the call — but the call its line makes is to the native code, and
    /// running the line again runs **that** again from the start. the first
    /// fresh frame of this function it made would be a different call: the key
    /// of the first element rather than of the one that raised
    ///
    /// read off the interpreter's own link from the frame to the one below it,
    /// which on a direct call is the caller's frame and on any other is a frame
    /// the interpreter pushed for the native call
    ///
    /// asked of the rewind as well as the retry. the rewind's forced return
    /// goes to the native code, and before this was asked a key function's
    /// went into `sorted` — with `None`, the local cpython binds — which raised
    /// `TypeError` comparing it, and the program died of an exception bpd had
    /// caused
    NotCalledDirectly {
        /// the caller's line the call is on
        line: u32,
    },

    /// bpd could not establish how this interpreter links a frame to the one
    /// below it, so it cannot tell a direct call from one made through native
    /// code
    LinkUnknown,
    /// the line calls whatever a name holds, and that is not the function the
    /// frame is running
    ///
    /// running the line again loads what it calls **again**, from the name, and
    /// calls that. a function that rebinds its own name — `global fetch; fetch
    /// = fallback` — or deletes it, or a caller that rebinds the name it calls
    /// through, makes the second pass a call to something else, or a
    /// `NameError` the program would never have raised. measured before this
    /// was asked: a retry answered as one, and the program ran `fallback` and
    /// exited with no stop at all
    ///
    /// asked twice. once when the restart is asked for, against the frame's own
    /// code, and again **at the move**, against the very object the name held
    /// the first time — because the program runs between the two. the frames a
    /// retry's exception leaves run their `finally` blocks, and a rewind's
    /// forced-out frame runs its finalisers, and either can rebind the name.
    /// the second asking is what [`crate::Abandoned::NoLongerRestartable`]
    /// carries
    CallsSomethingElse {
        /// the caller's line the call is on
        line: u32,
        /// the name the line loads what it calls from
        name: Box<str>,
        /// what that name holds instead
        holds: Box<Holds>,
    },

    /// what the caller's line calls is not loaded from a name on that line, or
    /// is loaded from one that cannot be read without running the program's
    /// code
    ///
    /// the one thing [`Unrestartable::CallsSomethingElse`] has to be able to
    /// do is read what the second pass would call, and that is a name the line
    /// loads. a callee that reached the call some other way — a value already
    /// on the stack when the line began — cannot be read before the line runs,
    /// and a name in a namespace that is not an exact dict is read by that
    /// namespace's own `__getitem__` or `__missing__`. either is refused rather
    /// than called again unchecked
    CalleeNotNamed {
        /// the caller's line the call is on
        line: u32,
    },
}

/// what a name a line calls through holds, when it is not the frame's function
///
/// said to name what the second pass over the line would really have called
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "holds", rename_all = "snake_case")]
#[non_exhaustive]
pub enum Holds {
    /// nothing: the name is unbound, or was deleted
    Nothing,
    /// a function running other code
    Function {
        /// `co_qualname` of the code it runs
        qualname: String,
        /// the line that code begins at
        line: u32,
    },
    /// another function object running the **same** code
    ///
    /// only ever said at the move: when the restart was asked for the name held
    /// a function running the frame's code, and now it holds a different one
    /// that does too. a copy, a closure made again, a function rebuilt with
    /// `types.FunctionType` — its defaults, its cells and its globals are its
    /// own, so calling it is not the same call
    Copy {
        /// `co_qualname` of the code both run
        qualname: String,
    },
    /// something that is not a function
    Other {
        /// the qualified name of its type
        kind: String,
    },
}

impl std::fmt::Display for Holds {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Nothing => formatter.write_str("nothing"),
            Self::Function { qualname, line } => {
                write!(formatter, "`{qualname}`, which begins at line {line}")
            }
            Self::Copy { qualname } => write!(
                formatter,
                "another function object running `{qualname}`'s code, whose \
                 defaults, cells and globals are its own"
            ),
            Self::Other { kind } => write!(formatter, "a `{kind}`"),
        }
    }
}

/// which of the two ways to run a frame again
///
/// they are not two implementations of one operation. **in place** reuses the
/// frame the program already has and never touches its caller; **through the
/// caller** rewinds the caller to the call so the interpreter builds a frame
/// that has never run. one keeps the frame's identity and the other keeps the
/// caller's line unexecuted, and no single answer is right for both
///
/// the default is [`Again::Either`] and it prefers the reset, because the reset
/// runs none of the caller's code — every question the rewind has to ask about
/// whether a restart is safe is a question about that line
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Again {
    /// whichever of the two works, preferring the one that leaves the caller alone
    ///
    /// the reset is tried first and the rewind is the fallback. a refusal from
    /// this carries **both** reasons, because a user told only one of them would
    /// go and change the thing that was not in the way
    #[default]
    Either,

    /// run the frame again where it stands, or say why that cannot be done
    ///
    /// the caller is not touched and nothing on its line runs a second time. the
    /// frame object is the one the program already has
    InPlace,

    /// rewind the caller to the call, or say why that cannot be done
    ///
    /// asked for when a **new** frame is what is wanted rather than the old one
    /// started over — the frame object is fresh, and anything holding the old
    /// one is holding a frame that has gone
    ThroughTheCaller,
}

impl std::fmt::Display for Again {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Either => "either way",
            Self::InPlace => "where it stands",
            Self::ThroughTheCaller => "through the caller",
        })
    }
}

/// what stood in the way of running a frame again
///
/// which halves are here says which were **tried**, and that follows from what
/// was asked for. a user who asked to rewind the caller is not told about a
/// parameter the frame writes over, because that was never what stood in their way
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Blocked {
    /// running it where it stands was asked for, and could not be done
    InPlace(Unresettable),

    /// rewinding the caller was asked for, and could not be done
    ThroughTheCaller(Unrestartable),

    /// either would have done, and neither could
    ///
    /// **both, because the two fail for unrelated reasons.** one is about the
    /// frame's own locals and one is about the caller's line, so a user told
    /// only the second would go and rewrite a call site that was never what
    /// stood in the way
    Neither {
        /// what stopped it being run again where it stands
        in_place: Unresettable,
        /// what stopped the caller being rewound to the call
        through_the_caller: Unrestartable,
    },

    /// the thread is held in an event no frame can be sent anywhere from
    ///
    /// for a frame run again where it stands, because the interpreter goes on from
    /// where a frame says it is only after a line, and otherwise finishes what it
    /// was doing. for a caller that is rewound, because cpython refuses the move
    ///
    /// **the question is about the thread, not the frame.**
    /// `frame_lineno_set_impl` switches on `tstate->what_event` and permits a
    /// move only from `PY_RESUME`, `JUMP`, `BRANCH`, `LINE` and `PY_YIELD` —
    /// measured on 3.13, 3.14, 3.14t and 3.15, a suspended ancestor of the
    /// raising frame is refused at a `RAISE` exactly as the raising frame is.
    /// so at such a stop every frame of the stack is refused for the same
    /// reason, and neither mechanism is worth asking about
    ///
    /// an exception stop reaches this only when running the frame again where
    /// it stands was asked for: through the caller, it is retried instead — see
    /// [`Retrying`]
    NotAtALine {
        /// the event the thread is held in
        held_in: HeldIn,
    },
}

/// the event a held thread is inside, when it is not a line
///
/// what restart frame can do is decided by this, because it is what cpython
/// decides a move by, and what it goes on from afterwards. a thread held at a line can be moved; one held anywhere
/// else cannot, and one held with an exception in flight can have a frame
/// retried once the exception reaches its caller
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HeldIn {
    /// a frame's `PY_START` — the entry stop, and a template breakpoint
    Start,
    /// an `INSTRUCTION` event — where a step out of a frame lands
    Instruction,
    /// a frame's `PY_RETURN` — where a retry finds the exception was caught
    Return,
    /// a `RAISE`, with the exception in flight
    Raise,
    /// a `PY_UNWIND`, with the exception in flight
    Unwind,
    /// an `EXCEPTION_HANDLED` — what ended a restart is on its way into a handler
    Handled,
    /// no monitoring event at all — a stop made from a hook the interpreter
    /// calls outside `sys.monitoring`, such as one run after a fork
    NoEvent,
}

impl HeldIn {
    /// what cpython answers a move made from here, word for word
    ///
    /// `frame_lineno_set_impl` in cpython's `Objects/frameobject.c`, and
    /// measured: a `PY_START` callback gets the first, every other event
    /// outside the permitted ones the second, and code running outside any
    /// callback the third
    #[must_use]
    pub const fn cpython_says(self) -> &'static str {
        match self {
            Self::Start => "can't jump from the 'call' trace event of a new frame",
            Self::Instruction | Self::Return | Self::Raise | Self::Unwind | Self::Handled => {
                "can only jump from a 'line' trace event"
            }
            Self::NoEvent => "f_lineno can only be set in a trace function",
        }
    }

    /// whether an exception is in flight, which is what a retry needs
    #[must_use]
    pub const fn in_flight(self) -> bool {
        matches!(self, Self::Raise | Self::Unwind)
    }
}

impl std::fmt::Display for HeldIn {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Start => "the `PY_START` event of a frame that has not run yet",
            Self::Instruction => "an `INSTRUCTION` event, part way through a line",
            Self::Return => "the `PY_RETURN` event of a frame that is returning",
            Self::Raise => "a `RAISE` event, with the exception in flight",
            Self::Unwind => "a `PY_UNWIND` event, with the exception in flight",
            Self::Handled => "an `EXCEPTION_HANDLED` event, on the way into a handler",
            Self::NoEvent => "no monitoring event at all",
        })
    }
}

impl std::fmt::Display for Blocked {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InPlace(why) => write!(
                formatter,
                "running it again where it stands would keep its caller \
                 suspended in the call, and {why}"
            ),
            Self::ThroughTheCaller(why) => write!(
                formatter,
                "rewinding its caller to the call builds a frame that has never \
                 run, and {why}"
            ),
            Self::Neither {
                in_place,
                through_the_caller,
            } => write!(
                formatter,
                "bpd has two ways to do it and neither reaches this frame. \
                 running it again where it stands would keep its caller \
                 suspended in the call, and {in_place}. rewinding its caller to \
                 the call instead builds a frame that has never run, and \
                 {through_the_caller}"
            ),
            Self::NotAtALine { held_in } if held_in.in_flight() => write!(
                formatter,
                "the thread is held in {held_in}, and no frame can be sent anywhere \
                 from there: the interpreter goes on with what it was doing, \
                 whatever the frame says. asked to move one, cpython answers \
                 `{}`, about the thread rather than the frame. running a \
                 frame again where it stands is a move made while the thread is \
                 held, so it cannot be done at this stop. retrying the frame \
                 through its caller is a different operation, made after the \
                 exception has propagated to the caller: ask for `either` or \
                 `through_the_caller`, and it is done or refused with its own \
                 reason",
                held_in.cpython_says()
            ),
            Self::NotAtALine { held_in } => write!(
                formatter,
                "the thread is held in {held_in}, and the interpreter goes on from \
                 where a frame was sent only when it is let go from a line, a \
                 jump, a branch, a resume or a yield. asked to move one anywhere \
                 else, cpython answers `{}`, and it asks that about the thread \
                 rather than the frame, so no frame of this stack can be sent \
                 anywhere from here. step to a line and restart from there",
                held_in.cpython_says()
            ),
        }
    }
}

/// a frame that was run again where it stood
///
/// the frame was **not** rebuilt. it was moved back to the top of its own body
/// and its locals were put back to what a frame the interpreter had just built
/// would hold — so the caller was never touched, and nothing the caller's line
/// does was re-executed. that is why this reaches shapes the rewinding restart
/// refuses: `x = f(f2())` without `f2` running twice, `x = f(obj.attr)` without
/// the getter running twice, a frame called from C, a frame reached by
/// `LOAD_ATTR`
///
/// the thread is still held, in the same frame, at its first line. there is no
/// second stop to wait for, which is the other difference from [`Restarting`]
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Reset {
    /// the frame, at the line it is about to run again
    ///
    /// **the same frame object it was.** a fresh call makes a new frame and this
    /// does not, so `id(frame)` is unchanged and anything the program holds it
    /// by still holds it. said here because it is the one way this differs from
    /// the call being made again, and a client that did not say so would be
    /// reporting a new frame that is not one
    pub frame: Where,

    /// the parameters, which hold what the call bound them to unless something
    /// outside the body wrote one
    ///
    /// they are not re-evaluated and they are not re-derived: the `CALL` moved
    /// the caller's operands into these slots. bpd cannot see a write that came
    /// through `f_locals` or the `cell_contents` of a closure that captured one, or
    /// one a client made at an earlier stop. a frame that writes over one of its own parameters is refused rather than restarted with
    /// bpd's value — see
    /// [`Unresettable::RebindsAParameter`]
    pub kept: Vec<String>,

    /// whether the frame was inside a `with` or a `try` when it was reset
    ///
    /// **and the block was not left.** the frame is put back at its first line and
    /// what was on its stack is let go of, which is not the same thing as running
    /// a block's cleanup. a `with` the frame was inside gets no `__exit__` and a
    /// `try` gets no `finally`, and the body then re-enters that `with` from the
    /// top — so the program has two `__enter__` against one `__exit__`
    ///
    /// what letting go does is finalise anything the frame was the last holder of,
    /// and a `@contextmanager` is a suspended generator: it is closed then, and
    /// closing one runs its `finally`. so its cleanup can have run after all, by
    /// that road, where a class with an `__exit__` has had none
    ///
    /// said rather than left to be found, because it is the one thing a reset
    /// does that a call made afresh would never do. running the cleanup first is
    /// a chain of jumps through the compiler's own `__exit__` path and is not
    /// built yet
    pub inside_a_block: bool,

    /// the locals put back to unbound
    ///
    /// a frame that has just been called has bound its parameters and nothing
    /// else, and one that is run again has to start the same way: `def f(a):` with
    /// a conditional `cond = 1` in it raises `UnboundLocalError` where a real call
    /// does. a name here is unbound now, which is **not** the same as bound to
    /// `None`
    pub emptied: Vec<String>,

    /// whether the body keeps its names somewhere that running it again does not
    /// empty
    ///
    /// a module's names are its globals and a class body's are the mapping the
    /// class is made from. neither is the frame's, and other code can be reading
    /// them, so they are left as they are — and a body that starts over finds
    /// every name its first pass bound still bound
    pub names_still_bound: bool,

    /// breakpoints on the line it is at that will not fire as it goes on from there
    ///
    /// a function is put back at its `def`, and its first line is announced when
    /// it gets there. a module has nothing before its first line, so it is put back
    /// at the line itself, which the interpreter does not announce until the program
    /// comes back to it
    pub unannounced: Vec<u32>,

    /// exceptions in flight where the frame was, which sending it back to its
    /// first line threw away — see [`discarding_told`]
    pub discarding: Vec<PythonError>,
}

impl Reset {
    /// what a client is told about a frame that was run again where it stood
    ///
    /// short, and conditional past the first line, for the reason
    /// [`Restarting::told`] is: a paragraph printed at every restart is a
    /// paragraph nobody reads, and one nobody reads is one that does not warn
    ///
    /// the first line always says two things because a client that believed
    /// either of them wrong would be wrong about the program — that **no second
    /// stop is coming**, which is the opposite of the rewinding restart, and
    /// that this is the frame it already had rather than a new one
    pub fn told(&self) -> Vec<String> {
        let mut said = vec![
            "the frame is back at its first line and the thread is still held in \
             it — this stop is the restart, and no other one is coming. it is the \
             same frame object, not a new one, and its caller was never touched, \
             so nothing else on the caller's line ran a second time"
                .to_string(),
        ];
        said.extend(self.changed());
        said
    }

    /// what running the frame again changed about it, which is every line of
    /// [`Self::told`] but the first
    ///
    /// apart because a reset that had to unwind first lands as a stop of its own,
    /// where "no other stop is coming" is not something anybody would think
    pub fn changed(&self) -> Vec<String> {
        let mut said = Vec::new();
        if self.inside_a_block {
            said.push(format!(
                "it was inside a `with` or a `try`, and **that block was not \
                 left** — no `__exit__`, no `finally` — and the body will enter it \
                 again from the top. {CLOSED_AS_IT_WENT}"
            ));
        }
        if let Some(discarded) = discarding_told(&self.discarding) {
            said.push(discarded);
        }
        if !self.emptied.is_empty() {
            said.push(format!(
                "{} unbound again, the way a call that had just started would \
                 have them — not bound to `None`",
                named(&self.emptied)
            ));
        }
        if self.names_still_bound {
            said.push(
                "its body binds its names in a namespace rather than in the \
                 frame, and that was left alone: a name the first pass bound is \
                 still bound"
                    .to_string(),
            );
        }
        if !self.unannounced.is_empty() {
            said.push(format!(
                "breakpoint(s) {} are on the line it is at and will not fire as it \
                 goes on from there. they are still set, and they fire when the \
                 program next comes to that line, which can be before the statement \
                 is over when it is split over lines or is a `with`",
                self.unannounced
                    .iter()
                    .map(u32::to_string)
                    .collect::<Vec<_>>()
                    .join(", "),
            ));
        }
        if !self.kept.is_empty() {
            said.push(format!(
                "{} hold what they held, read out of the frame rather than worked \
                 out again. nothing in the body writes to one, so that is what the \
                 call passed unless it was set another way — by the debugger, \
                 through `f_locals`, or through the `cell_contents` of a closure \
                 that captured it",
                named(&self.kept)
            ));
        }
        said
    }
}

/// the way a block nothing left can have been cleaned up after all
///
/// said wherever "no `__exit__`" is, because on its own that is not true of the
/// most common context manager there is
const CLOSED_AS_IT_WENT: &str = "what the frame was the last holder of was let \
     go of, and that closes a suspended generator: a `@contextmanager` runs its \
     cleanup then, where a class with an `__exit__` has had none";

/// the qualified names of some discarded frames
fn functions(frames: &[Discarded]) -> Vec<String> {
    frames.iter().map(|one| one.at.function.clone()).collect()
}

/// the same, for a borrowed selection of them
fn functions_of(frames: &[&Discarded]) -> Vec<String> {
    frames.iter().map(|one| one.at.function.clone()).collect()
}

/// a reset that had to force frames out from above it first
///
/// a frame is run again by the interpreter going on with it, and it does not
/// while there are frames above it. so they go first, innermost outward, each sent
/// to a return of its own — which is one instruction, and nothing of the program's
///
/// unlike [`Reset`], **the thread is let go** — the interpreter has to actually
/// run for those frames to return — and the reset itself lands as a stop of its
/// own, [`crate::StopReason::FrameReset`]
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Unwinding {
    /// the frame that will be run again, where it is now
    pub frame: Where,

    /// the frames above it, innermost first, that are being forced out
    ///
    /// they are **gone**, not suspended: each returns, and nothing puts them
    /// back. anything they were the last holder of is finalised at the landing,
    /// before the stop there is made
    pub above: Vec<Discarded>,
}

/// a frame forced out of the way so that the one below it could be reset
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Discarded {
    /// where it was when it was forced out
    pub at: Where,

    /// whether it was inside a `with` or a `try`, whose cleanup did not run
    ///
    /// the same fact [`Reset::inside_a_block`] carries about the frame being
    /// reset, asked about each frame being **discarded** — which was a gap, and
    /// a worse one: that frame is not coming back, so a context manager it had
    /// open is open for the rest of the run with nothing left that could close
    /// it — short of being finalised with the frame, as [`Reset::inside_a_block`]
    /// says
    pub inside_a_block: bool,

    /// exceptions in flight in it, which forcing it out throws away — see
    /// [`discarding_told`]
    pub discarding: Vec<PythonError>,
}

impl Unwinding {
    /// what a client is told about a reset that had to unwind first
    ///
    /// two lines, and both are things a client that assumed otherwise would be
    /// wrong about: that a stop is coming, which is the opposite of a one-frame
    /// reset, and that the frames above are gone rather than waiting
    pub fn told(&self) -> Vec<String> {
        let mut said = vec![
            format!(
                "the thread has been let go so that {} above it can return. wait \
                 for the next stop, which is `frame_reset` at the first line of \
                 the frame that was asked about. nothing of the program runs on \
                 the way there, so the only other end is `restart_abandoned`, \
                 when another `sys.monitoring` or `sys.settrace` tool raises as \
                 it is told of what is happening. a `sys.monitoring` tool that moves \
                 one of those frames instead sends it back into the program until it \
                 returns. one that ends the whole thread \
                 that way leaves no thread to hold, and then neither stop comes",
                match self.above.len() {
                    1 => "the frame".to_string(),
                    many => format!("the {many} frames"),
                }
            ),
            format!(
                "{} gone rather than suspended, and nothing more of the program \
                 runs on the way out. what was held there and nowhere else is \
                 finalised before that stop, where a breakpoint in the finaliser \
                 is not hit",
                match self.above.as_slice() {
                    [only] => format!("`{}` is", only.at.function),
                    many => format!("{} are", named(&functions(many))),
                }
            ),
        ];
        // said only about the frames it is true of, for the reason
        // `Reset::inside_a_block` is said only when there was cleanup to skip.
        // and it is worse here than there: a discarded frame is not coming back,
        // so a context manager it had open stays open for the rest of the run
        // with nothing left that could close it
        let blocked: Vec<&Discarded> = self
            .above
            .iter()
            .filter(|frame| frame.inside_a_block)
            .collect();
        if !blocked.is_empty() {
            said.push(format!(
                "{} inside a `with` or a `try`, and **that block was not left** — \
                 no `__exit__`, no `finally` — and {} not coming back, so what it \
                 had open stays open unless it closes as it is finalised. \
                 {CLOSED_AS_IT_WENT}",
                match blocked.as_slice() {
                    [only] => format!("`{}` was", only.at.function),
                    many => format!("{} were", named(&functions_of(many))),
                },
                if blocked.len() == 1 {
                    "it is"
                } else {
                    "they are"
                }
            ));
        }
        let discarding: Vec<PythonError> = self
            .above
            .iter()
            .flat_map(|frame| frame.discarding.iter().cloned())
            .collect();
        if let Some(discarded) = discarding_told(&discarding) {
            said.push(discarded);
        }
        said
    }
}

/// why a frame could not be run again where it stood
///
/// separate from [`Unrestartable`] and deliberately so: that enum is about a
/// **caller** — whether its line can be re-executed — and none of it applies
/// here, because this mechanism never touches the caller. a frame refused by
/// both is refused for two unrelated reasons
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Unresettable {
    /// the frame writes over one of its own parameters
    ///
    /// the arguments are the one thing about a call that cannot be worked out
    /// again. the `CALL` **moved** the caller's operands into the frame's
    /// parameter slots, so the caller's stack no longer holds them and there is
    /// nowhere else they survive — the slots themselves are the only copy. a
    /// parameter a closure captures is in a cell rather than a slot, and a function
    /// written inside this one can write that
    ///
    /// so a frame that writes over one has lost what it was called with, and
    /// restarting it would call it with bpd's value rather than the program's.
    /// the same objection refuses `x = f(x)` on the rewinding path
    ///
    /// decided **statically, over the whole code object**, rather than from what
    /// has run: a frame stopped before its own store would pass a test of what
    /// has already happened and then run the store on the second pass
    RebindsAParameter {
        /// the parameter it writes over
        name: String,
    },

    /// a comprehension in the frame takes the place of a variable it closes over
    ///
    /// when the comprehension has a variable of the same name, and something inside
    /// **it** captures that one. cpython makes the new cell in the slot the enclosing
    /// function's was in, and never puts that back. a frame run again would read the
    /// comprehension's from its first line, where a call reads the enclosing
    /// function's
    ///
    /// decided over the whole code object, as [`Self::RebindsAParameter`] is
    LosesAFreeVariable {
        /// the variable, which is the comprehension's as well
        name: String,
    },

    /// the frame is one its driver sends into rather than one that is called
    ///
    /// a generator, a coroutine or an async generator. resetting one where it
    /// stands would leave the object driving it holding a frame that is about to
    /// run its body from the top again, and what that does to the driver's own
    /// idea of how far along it is — `gi_frame_state`, and a `send` already in
    /// flight — is not something bpd has measured
    ///
    /// so it is refused until it has been, rather than tried to find out. the
    /// mechanism has no reason of its own to exclude these: the caller is never
    /// touched, which is exactly what makes the rewinding path refuse them
    Suspendable {
        /// which of the three it is, in the words `co_flags` distinguishes
        kind: Suspendable,
    },

    /// a frame above the one asked about has no way to return
    ///
    /// resetting a frame means the frames above it have to go first, and each goes
    /// by returning: it is sent to a return instruction of its own code. a
    /// function that only ever loops or raises has none, and the interpreter has
    /// no other way to leave a frame that is not an exception
    ///
    /// or it has some, and every one of them is where a handler of the function
    /// would catch what is raised there. the compiler puts a return outside the
    /// blocks it leaves, so that is bytecode something rewrote
    AFrameAboveNeverReturns {
        /// the frame that cannot be made to return
        function: String,
    },

    /// a frame above the one asked about returns too far from where it starts
    ///
    /// where a frame goes on from when what it called returns is kept in sixteen
    /// bits, counted from where the frame stands. a function with more than 65535
    /// code units before the first of its returns is out of reach of that
    AFrameAboveReturnsTooFarOn {
        /// the frame that cannot be made to return
        function: String,
    },

    /// a frame above the one asked about would return with a value left on its
    /// stack, on an interpreter that ends the program for that
    ///
    /// a debug build of 3.13 only. half the functions there return a constant of
    /// their own rather than what is on the stack, so the value the frame above
    /// hands one is still there when it returns. a release build frees it with the
    /// frame, and a debug build asserts that there is nothing to free
    AFrameAboveCannotTakeAValue {
        /// the frame it would happen in
        function: String,
    },

    /// a frame above the one asked about is one its driver sends into
    ///
    /// a generator, a coroutine or an async generator between the target and the
    /// top. forcing one out makes it **return**, which raises `StopIteration` in
    /// whatever was driving it rather than handing control back down the stack
    /// the way an ordinary return does
    AFrameAboveIsSuspendable {
        /// the frame in the way
        function: String,
        /// which of the three it is
        kind: Suspendable,
    },

    /// a frame above the one asked about was entered from native code
    ///
    /// the `key` of a `sorted`, a function `map` calls, an `__init__`. `f_back`
    /// steps over the native code, so the frame below looks like the caller and
    /// is not: a forced return is handed to the native code, which carries on
    /// with a value the program never computed and may call the program again
    /// before the frame below runs anything. measured on 3.14: `sorted` called
    /// its key a second time during the unwind, and raised `TypeError` in the
    /// program on being handed `None`
    ///
    /// **an `__init__` is no exception**, though the `None` it is forced to
    /// return is what it returns anyway. `list(map(C, items))` enters one from
    /// native code just as `C()` does, with the same `f_back`, and there the
    /// native code goes on to build the next object
    AFrameAboveWasCalledThroughNative {
        /// the frame in the way
        function: String,
    },

    /// bpd could not read which frame a frame above this one returns to
    ///
    /// the interpreter's own link between two frames is matched against a probe,
    /// for the reason [`Self::LayoutUnknown`] gives, and a program running under
    /// a PEP 523 frame evaluator is one where nothing matches
    AFrameAboveHasAnUnknownLink {
        /// the frame in the way
        function: String,
    },

    /// how deep a frame's stack is could not be established
    ///
    /// every value on the stack of a frame that is moved is let go of, so it is
    /// counted two ways first: by the interpreter's own stack pointer, and by
    /// walking the code to where the frame is. a slot let go of that the
    /// interpreter still counts, or left behind that it does not, would crash the
    /// program somewhere unrelated, so a frame the two disagree about is not
    /// touched
    ///
    /// no program has been seen to produce it: they agree over the standard
    /// library's call sites, on every build this supports
    StackMiscounted {
        /// the frame it is about
        function: String,
        /// the instruction it is at
        offset: u32,
        /// how many values the code says, or `None` when it could not say
        expected: Option<u32>,
        /// how many the frame says, or `None` when it did not say
        found: Option<u32>,
    },

    /// the code object's instructions do not agree with each other
    ///
    /// what is on a frame's stack is worked out by following its code from the
    /// start, and two paths to one instruction have to leave the same things
    /// there. every compiler's do. a program that rewrites its own bytecode can
    /// make one that does not, and then nothing can be said about the frame
    CodeDoesNotAddUp {
        /// the frame it is about
        function: String,
        /// the instruction where it stops adding up
        offset: u32,
        /// what is wrong there
        why: Box<str>,
    },

    /// every `sys.monitoring` tool id is held by something else
    ///
    /// a frame that is returned into has a value on its stack that has to come off
    /// before its first line runs, and bpd listens for that on a tool id of its
    /// own, claimed for as long as it takes — see `docs/development/jumps.md`.
    /// there are six ids a program can hold. bpd's own is one, and this is the
    /// other five being taken
    ///
    /// about the frame asked about only when frames have to be forced out above it
    NoToolIdLeft,

    /// the frames above are being forced out for another restart already
    ///
    /// nothing of the program runs while that goes on, so nobody can ask — unless
    /// another tool moved one of those frames, which runs on as the program until it
    /// returns, or forked there, which holds the child as it is
    AlreadyUnwinding,

    /// a parameter's cell has been emptied from outside the body
    ///
    /// a parameter a closure captures is kept in a cell, and `del` of that cell's
    /// `cell_contents` loses what the call passed. no call begins that way
    LostAParameter {
        /// the parameter
        name: String,
    },

    /// the body has no first line to be put back at
    ///
    /// the instruction a body begins with carries no line of the file. an empty
    /// module is one, and so is code something other than a compiler made
    NoTopToReturnTo,

    /// bpd could not work out where this interpreter keeps a frame's locals, its
    /// stack or its position
    ///
    /// the fields are found by matching values bpd already knows against a probe
    /// it compiles itself, because their offsets move between versions and
    /// between the gil and free-threaded builds. a build where the match is not
    /// unique is one bpd says it cannot do this on, rather than one it guesses
    /// about
    LayoutUnknown,

    /// the frame's data did not hold the code object the frame says it runs
    ///
    /// the check that stands between a measured layout and a write into memory
    /// that is not this frame's. it is made before anything is written, and it
    /// has never fired
    LayoutNotThisFrame,
}

/// how many values one side of [`Unresettable::StackMiscounted`] counted
fn values(count: Option<u32>) -> String {
    match count {
        None => "is no telling what is".to_string(),
        Some(1) => "is 1 value".to_string(),
        Some(count) => format!("are {count} values"),
    }
}

/// how [`Unresettable::StackMiscounted`] is said
fn stack_miscounted(
    formatter: &mut std::fmt::Formatter<'_>,
    function: &str,
    offset: u32,
    expected: Option<u32>,
    found: Option<u32>,
) -> std::fmt::Result {
    write!(
        formatter,
        "`{function}` is at offset {offset}, where its code says there {} on its \
         stack and the frame says there {}. what is on it would have to be let go \
         of, and bpd will not do that to a stack it cannot count — please report \
         this",
        values(expected),
        values(found)
    )
}

/// how [`Unresettable::CodeDoesNotAddUp`] is said
fn code_does_not_add_up(
    formatter: &mut std::fmt::Formatter<'_>,
    function: &str,
    offset: u32,
    why: &str,
) -> std::fmt::Result {
    write!(
        formatter,
        "what is on the stack of `{function}` cannot be worked out: {why}, at offset \
         {offset}. no compiler makes code like that, so something rewrote it"
    )
}

impl std::fmt::Display for Unresettable {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::RebindsAParameter { name } => write!(
                formatter,
                "its own parameter `{name}` is written over, by it, by a \
                 comprehension in it or by a function inside it, and that is the \
                 only place what it was called with still exists"
            ),
            Self::LosesAFreeVariable { name } => write!(
                formatter,
                "a comprehension in it has a `{name}` of its own that something \
                 inside captures, and the interpreter leaves that one where the \
                 `{name}` of the function around it was"
            ),
            Self::Suspendable { kind } => write!(
                formatter,
                "it is {kind}, and what resetting one does to the object driving \
                 it is not something bpd has measured"
            ),
            Self::AFrameAboveNeverReturns { function } => write!(
                formatter,
                "`{function}` is above it and has no `return` it can be sent to: \
                 it only ever loops or raises, and a frame has to return to get \
                 out of the way"
            ),
            Self::AFrameAboveReturnsTooFarOn { function } => write!(
                formatter,
                "`{function}` is above it, and every `return` it has is more than \
                 65535 code units from where it starts, which is as far as the \
                 interpreter can be told to go on from"
            ),
            Self::AFrameAboveCannotTakeAValue { function } => write!(
                formatter,
                "`{function}` is above it and returns only constants of its own, so \
                 it would return with the value the frame above it handed it still \
                 on its stack. this is a debug build of cpython 3.13, which ends \
                 the program for that"
            ),
            Self::AFrameAboveIsSuspendable { function, kind } => write!(
                formatter,
                "`{function}` is above it and is {kind}, so forcing it out would \
                 raise `StopIteration` in whatever drives it rather than \
                 returning down the stack"
            ),
            Self::AFrameAboveWasCalledThroughNative { function } => write!(
                formatter,
                "`{function}` is above it and was called by native code rather \
                 than by the frame below it directly, so forcing it out would \
                 hand that native code a value the program never computed, and it \
                 could raise or call the program again. `{function}` itself is \
                 not stopped from being run again by this"
            ),
            Self::AFrameAboveHasAnUnknownLink { function } => write!(
                formatter,
                "`{function}` is above it, and bpd could not read from this \
                 interpreter whether native code called it, which is what would \
                 be handed its forced return"
            ),
            Self::StackMiscounted {
                function,
                offset,
                expected,
                found,
            } => stack_miscounted(formatter, function, *offset, *expected, *found),
            Self::CodeDoesNotAddUp {
                function,
                offset,
                why,
            } => code_does_not_add_up(formatter, function, *offset, why),
            Self::NoToolIdLeft => formatter.write_str(
                "the frames above it have to return first, and bpd listens for that \
                 on a `sys.monitoring` tool id of its own: every id is taken, so \
                 stop one of the tools that hold them and ask again",
            ),
            Self::AlreadyUnwinding => formatter.write_str(
                "this thread is part way through another restart, which a tool of the \
                 program's own got in the way of: it moved a frame that was on its way \
                 out, or forked there. let the thread go, and that restart ends when the \
                 frames above have returned",
            ),
            Self::LostAParameter { name } => write!(
                formatter,
                "its parameter `{name}` holds nothing any more. a closure captured it, \
                 and the cell the two share has been emptied through `cell_contents`, \
                 so what the call passed is gone"
            ),
            Self::NoTopToReturnTo => formatter.write_str(
                "the instruction its body begins with carries no line, so it has \
                 no first line to be put back at",
            ),
            Self::LayoutUnknown => formatter.write_str(
                "bpd could not establish where this interpreter keeps a frame's \
                 locals, its stack and its position, and will not write to a \
                 field it has not verified",
            ),
            Self::LayoutNotThisFrame => formatter.write_str(
                "the frame's own data did not hold the code object the frame says \
                 it is running",
            ),
        }
    }
}

/// which frame's line a refusal is about
///
/// two of the refusals below are produced **twice**: once about a line the
/// frame would be forced out through, and once about the line its caller makes
/// the call from. they are the same fact about bytecode and completely
/// different things to be told, and for a while they shared one message written
/// for the caller — so a user refused because of a `LOAD_GLOBAL` on the frame's
/// own `return` was told the caller's line stored into a `__prepare__` namespace
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Whose {
    /// a line the frame would be forced out through
    TheFrame,
    /// the line the caller makes the call from, which the rewind re-executes
    TheCaller,
}

/// which of a frame's mappings a refusal is about
///
/// the third axis, and it was found the way the first two were: one arm served
/// two mappings and told the user about the wrong one. a caller-side **read**
/// refused because a class body's `__prepare__` namespace is not a plain dict
/// was closed with "cpython's fast path for a global needs the globals **and**
/// the builtins to be plain dicts" — true, and about neither mapping in play,
/// because the globals and the builtins were both plain dicts and the
/// `OrderedDict` was `f_locals`
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Through {
    /// `f_globals` or `f_builtins`, which `LOAD_GLOBAL` reads as a pair
    GlobalsOrBuiltins,
    /// `f_locals`, which a module body and a class body keep their names in
    Locals,
}

/// what an instruction does through a namespace
///
/// **orthogonal to [`Whose`], and that is the point.** the first attempt at this
/// split used the producer alone, which moved the defect instead of removing it:
/// a caller-side refusal raised by a `LOAD_GLOBAL` still got wording about a
/// store running `__setitem__` under a `__prepare__` class body. where the line
/// came from and what the instruction does are two axes, and the falsity lived
/// on the second
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Access {
    /// `LOAD_GLOBAL` or `LOAD_NAME` — runs `__getitem__` or `__missing__`
    Reads,
    /// `STORE_NAME` — runs `__setitem__`
    Writes,
}

/// which half of addressing an exit could not be established
///
/// `f_lineno` lands only on a line's first instruction, and a function's exit is
/// usually in the middle of one — the implicit `return None` cpython fuses onto
/// the last statement. so bpd puts a line table in front of the code object for
/// the length of one assignment, carrying a line the code object does not
/// otherwise have, starting at the exit. two things have to hold for that, and
/// this is which of them did not
///
/// neither is about the program. both are bpd failing to read this interpreter,
/// and both fail closed
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Address {
    /// the word of the code object holding `co_linetable` could not be verified
    ///
    /// it is found by comparing the object's own words against the address of
    /// its own `co_linetable`, so a failure here is not "the layout looks
    /// wrong" — it is "the one word that has to be this object's line table is
    /// not"
    Field,
    /// the table bpd built did not read back as the one mark it has to be
    ///
    /// asked of `co_lines()` with the table in place and the frame still where
    /// it was, so this is cpython parsing what bpd wrote before anything moved
    Mark,
}

impl std::fmt::Display for Address {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Field => {
                "the word of the code object that holds `co_linetable` did not \
                 hold it"
            }
            Self::Mark => {
                "the line table bpd built did not read back as one line starting \
                 at the exit"
            }
        })
    }
}

/// what kind of frame its driver sends into
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Suspendable {
    /// `CO_GENERATOR`
    Generator,
    /// `CO_COROUTINE`
    Coroutine,
    /// `CO_ASYNC_GENERATOR`
    AsyncGenerator,
}

impl std::fmt::Display for Suspendable {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Generator => "a generator",
            Self::Coroutine => "a coroutine",
            Self::AsyncGenerator => "an async generator",
        })
    }
}

impl std::fmt::Display for Unrestartable {
    #[expect(
        clippy::too_many_lines,
        reason = "one arm per refusal, and every one of them is a whole \
                  sentence naming what stood in the way and what would work \
                  instead. splitting them out would put half of a message \
                  somewhere nobody reading the variant would find it — the same \
                  reason `Refusal`'s own `Display` carries this"
    )]
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Suspendable { kind } => write!(
                formatter,
                "it is {kind}, and a restart works by making the caller run the \
                 call again — but `f_back` of such a frame is whoever **resumed** \
                 it, which need not be what produced it. measured on 3.13, 3.14 \
                 and 3.14t: forcing a generator out makes the caller's `next()` \
                 raise `StopIteration`, which leaves the caller instead of \
                 reaching a line event, and a coroutine driven by a task has \
                 `f_back` inside `asyncio.events.Handle._run`, where the rewind \
                 answered `InvalidStateError: __step(): already done`. set the \
                 next statement to a line of the body instead, which re-executes \
                 it without needing the caller"
            ),
            Self::NoCleanExit => formatter.write_str(
                "every return in its code object returns an expression, so there \
                 is nowhere bpd can put it that produces a value and returns \
                 without running the program — `return path.stat().st_size` has \
                 the call immediately before the return. a function that falls \
                 off its end, or that returns a name or a constant anywhere, has \
                 one. give it a `return` of a name or a constant, or set the \
                 next statement to a line of the body instead",
            ),
            Self::ExitNotAddressable { line, part } => write!(
                formatter,
                "the exit on line {line} is there and bpd could not make cpython \
                 able to name it: {part}. `f_lineno` lands only on a line's first \
                 instruction, and the exit is in the middle of one, so bpd puts \
                 a line table in front of the code object for the length of one \
                 assignment. nothing was written and the frame did not move. set \
                 the next statement to a line of the body instead, and report \
                 this — it is bpd failing to read this interpreter, not the \
                 program"
            ),
            Self::NoCaller => formatter.write_str(
                "nothing bpd would report called it, and a restart is the caller \
                 making the call again. this is the outermost frame of the \
                 program, so there is no frame above it to re-run anything — set \
                 the next statement to a line of it instead",
            ),
            Self::TailWritesSharedState { line, name } => write!(
                formatter,
                "the caller's line {line} writes `{name}` after the call, and it \
                 writes it somewhere the callee can see — a global, a cell \
                 shared with a closure, or any name at all when the caller's \
                 namespace **is** the global namespace — a module body, or an \
                 `exec` or class body made to share one. the \
                 tail runs before the rewind, so the restarted call would run \
                 with the new value; whether it reads `{name}` at all is inside \
                 the callee, and bpd does not read the callee's code to guess. \
                 write it before the call, or into a local the callee cannot \
                 reach. a call from inside a function restarts; from a module \
                 body it depends on the line, and a little over half of them do"
            ),
            Self::NotEnteredByACall { line, opcode } => write!(
                formatter,
                "the caller is stopped at `{opcode}` on line {line}, not at a \
                 call — so this frame was not entered by one, and a restart has \
                 nothing to rewind the caller **to**. a property getter reached \
                 as `obj.attr` is entered through `LOAD_ATTR`, and a \
                 comprehension's iterator through `FOR_ITER`\n\n\
                 what changes it is reaching the same code **through a call**, \
                 on a line that makes only one: `seen = next(it)` restarts where \
                 a `for` loop's `FOR_ITER` does not, and a property getter \
                 restarts if its `fget` is hoisted to a line of its own first — \
                 `type(obj).attr.fget(obj)` on one line is two calls and is \
                 refused for that instead. use set next statement inside the \
                 frame if you do not want to rewrite the line"
            ),
            // `CALL_FUNCTION_EX` is the call itself rather than something
            // sharing its line, so the generic remedy is false of it: the call
            // in `got = f(*args)` **is** on a line of its own with its argument
            // already in a local, and it is still refused
            Self::SomethingElseOnTheLine { line, opcode } if opcode == "CALL_FUNCTION_EX" => {
                write!(
                    formatter,
                    "the caller's line {line} calls with `*args` or `**kwargs`, \
                     which `CALL_FUNCTION_EX` unpacks by **iterating** what it \
                     is given — so the second call would not be the call that \
                     was restarted: a generator or a one-shot iterator is empty \
                     by then, and bpd cannot tell one of those from a list. this \
                     is the call itself rather than something sharing its line, \
                     so moving it will not help. passing the arguments \
                     positionally is what makes it restartable"
                )
            }
            Self::SomethingElseOnTheLine { line, opcode } => write!(
                formatter,
                "the caller's line {line} runs `{opcode}`, which is not something \
                 bpd can prove runs no code of the program — and a restart \
                 re-executes that **whole line**, so it would run again. an \
                 attribute is a property, a subscript is a `__getitem__`, and an \
                 operator is a dunder. put the call on a line of its own, with \
                 its arguments already in locals, and it can be restarted"
            ),
            Self::MoreThanOneCall { line, calls } => write!(
                formatter,
                "the caller's line {line} makes {calls} calls, and a restart \
                 re-executes the whole line — so it would re-run the ones that \
                 had already finished. measured: the sibling calls of `[f(), \
                 f()]` really do run again, and a comprehension re-runs every \
                 iteration because PEP 709 inlines it into the caller's own \
                 frame. put the call on a line of its own and it can be \
                 restarted"
            ),
            Self::NothingRunsAfterTheCall { line } => write!(
                formatter,
                "the call is the last thing the caller does on line {line}, so no \
                 line event follows it — and cpython answers `can only jump from \
                 a 'line' trace event` to a rewind driven from anywhere else. \
                 there is nowhere the caller could be moved from. give the caller \
                 a statement after the call — binding the result to a name is \
                 enough — and it can be restarted"
            ),
            Self::TheCallReadsWhatItStores { line, name } => write!(
                formatter,
                "the caller's line {line} reads `{name}` before the call and \
                 writes it after, and the tail of the line runs **before** the \
                 rewind. so by the time the line is re-executed `{name}` holds \
                 what the tail put there rather than what it held when the call \
                 was made, and bpd cannot say the second call would be the call \
                 that was restarted. it does not matter whose value the tail \
                 puts there: `x = f(x)` reads back what bpd forced the frame to \
                 return, and `a, x = f(x), other` reads back the program's own \
                 `other`. bpd refuses on the read-and-write rather than on where \
                 the value goes, so a line that writes `{name}` back the value it \
                 already had is refused too — that is a refusal of a restart \
                 that would have been sound, and it is the direction this errs \
                 in. write the result to a name the call does not read and it \
                 can be restarted"
            ),
            Self::CopiedLine { line, runs } => write!(
                formatter,
                "the caller's line {line} has its instructions in {runs} \
                 separate runs, and the caller is not stopped in the first. \
                 cpython picks the destination of a move by stack depth rather \
                 than by offset, so bpd cannot say which run a rewind would land \
                 in, and it will not guess. a line gets more than one run from a \
                 call split over several source lines, from a `with` or loop \
                 header, and from a `finally`, whose body cpython duplicates — \
                 bpd cannot tell which of those this is. putting the call on a \
                 line of its own is what makes it restartable"
            ),
            Self::ExitWouldRaise {
                whose: Whose::TheFrame,
                line,
                name,
            } => write!(
                formatter,
                "line {line} is one of the lines it could be forced out through, \
                 and it reads `{name}`, which the frame holds nothing for. a read \
                 like that **raises** rather than returning, so forcing the frame \
                 out would inject an exception into the program instead of \
                 leaving it — and no other line was usable either, or one of them \
                 would have been taken. cpython binds a frame's unbound locals to \
                 `None` when it moves, and leaves empty cells and unbound globals \
                 alone"
            ),
            Self::ExitWouldRaise {
                whose: Whose::TheCaller,
                line,
                name,
            } => write!(
                formatter,
                "the caller's line {line} reads `{name}`, which the caller holds \
                 nothing for, and a restart runs the whole of that line a second \
                 time — so the re-execution **raises**. where on the line the \
                 read sits decides whether it raises before the call is made \
                 again or after, and neither is a restart"
            ),
            Self::CallerHasNoLine { lasti } => write!(
                formatter,
                "the caller is stopped at offset {lasti}, which its own line \
                 table gives no line of the source. there is nothing to rewind \
                 it to, and picking a nearby line would be picking which \
                 statement runs again"
            ),
            // a write through a namespace is `STORE_NAME`, which only ever
            // goes through `f_locals` — there is no store on the allow list
            // that writes through globals, and `STORE_GLOBAL` is absent from
            // `THROUGH_LOCALS` because `PyDict_SetItem` bypasses `__setitem__`
            Self::SpanNotUnderstood { line } => write!(
                formatter,
                "bpd could not follow what line {line} does with the value the \
                 call returns, so it cannot say which of the caller's names \
                 would hold a value the program never computed. that is a gap in \
                 bpd rather than something to change about the program — please \
                 report the line, and set the next statement by hand meanwhile"
            ),
            Self::NoHandlerAroundTheCall { line } => write!(
                formatter,
                "the exception is still in flight, and cpython moves no frame \
                 until it delivers a line event — which, while an exception \
                 passes through a frame, it does only in a frame with a `try` or \
                 a `with` around where it is. the caller's call on line {line} \
                 has neither, so the exception leaves the caller with only a \
                 `RAISE` and a `PY_UNWIND`, and cpython answers `can only jump \
                 from a 'line' trace event` to both. there is never a moment to \
                 rewind it from. a frame further down whose caller catches or \
                 cleans up around its call can be retried; so can this one, from \
                 a breakpoint before the raise"
            ),
            Self::HandlerRunsBeforeItsLine { line, opcode } => write!(
                formatter,
                "the exception is still in flight and the caller's call on line \
                 {line} is inside a handler, but the handler executes \
                 `{opcode}` before cpython delivers a line event in it — so it \
                 would have run, and could have changed what the exception is or \
                 whether it is handled, before there was a moment to rewind the \
                 caller. a call inside an `except` body meets this: the handler \
                 around it is the cleanup that ends the `except`, which runs \
                 `POP_EXCEPT` on no line at all and re-raises"
            ),
            Self::FinishedCallsBeforeIt { line, finished } => write!(
                formatter,
                "the caller's line {line} made {finished} call{} that finished \
                 before the one that raised, and a retry runs the whole line \
                 again from its start — so {} would run a second time. what \
                 comes after the call that raised never ran, and is not counted. \
                 put the call on a line of its own and it can be retried",
                if *finished == 1 { "" } else { "s" },
                if *finished == 1 { "it" } else { "they" },
            ),
            Self::NotCalledDirectly { line } => write!(
                formatter,
                "the frame was not called by the caller's line {line} directly: \
                 native code stands between them — `sorted`'s `key`, a class's \
                 `__init__` run by calling the class, a C function calling back. \
                 a value this frame was made to return would go to that native \
                 code rather than to the line, and running the line again would \
                 run the native call again from its start, whose first fresh \
                 frame of this function would be a different call from this one. \
                 bpd read this off the interpreter's own link from the frame to \
                 the one below it"
            ),
            Self::LinkUnknown => write!(
                formatter,
                "bpd could not establish how this interpreter links a frame to \
                 the one below it, so it cannot tell a direct call from one made \
                 through native code — and running the caller's line again is \
                 only the same call when it is direct"
            ),
            Self::CallsSomethingElse { line, name, holds } => write!(
                formatter,
                "the caller's line {line} calls whatever `{name}` holds, and \
                 `{name}` holds {holds} rather than the function this frame is \
                 running. running the line again loads it again, so the second \
                 pass would {} — not this call made again",
                if matches!(**holds, Holds::Nothing) {
                    "raise loading it"
                } else {
                    "call that instead"
                }
            ),
            Self::CalleeNotNamed { line } => write!(
                formatter,
                "what the caller's line {line} calls is not loaded from a name \
                 on that line, or is loaded from one bpd cannot read without \
                 running the program's code — a namespace that is not a plain \
                 dict — so bpd cannot read what a second pass over it would \
                 call, and calling it again unread could be calling something \
                 other than this frame's function"
            ),
            Self::NamespaceIsNotADict {
                whose: Whose::TheCaller,
                access: Access::Writes,
                through: _,
                line,
                namespace,
            } => write!(
                formatter,
                "the caller's line {line} stores into a namespace that is a \
                 `{namespace}` rather than a plain dict, so the store runs that \
                 mapping's own `__setitem__` — code of the program, handed the \
                 value of a return the program never made. a class body built \
                 through `__prepare__` is where this comes from"
            ),
            Self::NamespaceIsNotADict {
                whose: Whose::TheCaller,
                access: Access::Reads,
                through: Through::GlobalsOrBuiltins,
                line,
                namespace,
            } => write!(
                formatter,
                "the caller's line {line} reads a global through a namespace \
                 that is a `{namespace}` rather than a plain dict, so the read \
                 runs that mapping's own `__getitem__` or `__missing__` — code \
                 of the program, run again every time the line is. cpython's \
                 fast path for a global needs the globals **and** the builtins \
                 to be plain dicts, and a miss in one falls through to the other"
            ),
            Self::NamespaceIsNotADict {
                whose: Whose::TheCaller,
                access: Access::Reads,
                through: Through::Locals,
                line,
                namespace,
            } => write!(
                formatter,
                "the caller's line {line} reads a name through the frame's own \
                 locals, which are a `{namespace}` rather than a plain dict, so \
                 the read runs that mapping's own `__getitem__` or \
                 `__missing__` — code of the program, run again every time the \
                 line is. a class body built through `__prepare__` is where a \
                 frame gets locals that are not a plain dict"
            ),
            Self::NamespaceIsNotADict {
                whose: Whose::TheFrame,
                access,
                through,
                line,
                namespace,
            } => write!(
                formatter,
                "line {line} is one of the lines it could be forced out through, \
                 and {} a name there goes through {} — so it runs that mapping's \
                 own {}, which is code of the program. {}",
                match access {
                    Access::Reads => "reading",
                    // unreachable today: nothing that writes a name is allowed
                    // at an exit, which `bpd_agent::bytecode` asserts. said
                    // rather than left to a wildcard, so that allowing one is a
                    // sentence somebody has to write
                    Access::Writes => "writing",
                },
                match access {
                    Access::Reads => "`__getitem__` or `__missing__`",
                    // and the dunder has to move with the verb. it did not: the
                    // write arm said `__getitem__`, so allowing a store on an
                    // exit would have shipped a false sentence rather than
                    // forced somebody to write a true one
                    Access::Writes => "`__setitem__`",
                },
                match through {
                    Through::GlobalsOrBuiltins =>
                        format!("a namespace that is a `{namespace}` rather than a plain dict"),
                    Through::Locals => format!(
                        "the frame's own locals, which are a `{namespace}` rather than a plain \
                         dict"
                    ),
                },
                match through {
                    Through::GlobalsOrBuiltins =>
                        "cpython's fast path for a global needs the globals **and** the builtins \
                         to be plain dicts, and a miss in one falls through to the other",
                    Through::Locals =>
                        "a class body built through `__prepare__` is where a frame gets locals \
                         that are not a plain dict",
                }
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// **every variant, across every discriminant it carries, rendered and read**
    ///
    /// the method finding rather than a finding of its own. two refusals are
    /// produced from more than one place and carried one message written for
    /// one of them, and every review round found a fresh sentence that was false
    /// for a producer nobody had printed. reasoning about whether a message is
    /// true is what kept failing; producing it and reading it is what this is
    ///
    /// so a combination that cannot arise is named here with the reason, rather
    /// than left out — the same standard the guards are held to
    #[test]
    // **what the table leaves out, and why.** the rows below cover every variant
    // and, for the ones that carry discriminants, every combination that arises
    // — with one exception, argued rather than omitted:
    //
    // - `(TheFrame, Writes)` is unreachable: a frame is forced out through a
    //   line of loads and a return, and nothing that writes through a namespace
    //   is allowed on one. the list that guarantees it is the agent's `EXITING`,
    //   which this crate cannot see, so the assertion lives beside that list in
    //   `bpd_agent::bytecode::an_exit_line_holds_nothing_that_writes_a_name`
    // - `(*, Writes, GlobalsOrBuiltins)` is structurally impossible: the globals
    //   branch of `refuses` returns `Access::Reads` unconditionally, because
    //   `STORE_GLOBAL` goes through `PyDict_SetItem` and runs no `__setitem__`
    //
    // `(TheCaller, Writes)` **does** arise and has a row. an earlier note here
    // argued it could not, on the grounds that a call must load its callee and
    // every allow-listed way to do that in a namespace frame is `LOAD_NAME`,
    // which `refuses` meets first. that is false: `refuses` checks globals
    // before locals, so a `global f` inside a prepared class body loads through
    // `LOAD_GLOBAL` — which is on `THROUGH_GLOBALS` only — and the first
    // refusing instruction is the `STORE_NAME`. measured on 3.13 and 3.14
    //
    // nothing forces a row to exist. `Display`'s match makes a new **variant** a
    // compile error and a new **discriminant** of an existing one is not — it
    // falls into an arm that already compiles, which is how a wording written
    // for one producer went out under another
    //
    // `ExitNotAddressable` has a row per [`Address`], and both arise: `Field` is
    // an interpreter whose code object does not hold its own line table where
    // the calibration found it, and `Mark` is the table bpd built not reading
    // back as one line starting at the exit. neither is about the program, and
    // the two send a reader to different places
    fn every_refusal_renders_a_sentence_that_is_true_of_its_own_case() {
        // a row silently deleted is a producer nobody renders again, and the
        // table is data so nothing else would notice. the number is here to be
        // changed **deliberately** — every variant, plus one row per extra
        // discriminant combination that arises
        assert_eq!(
            every_refusal().len(),
            34,
            "a row was added or removed; check it is one that arises and say so \
             in the note above"
        );
        for (reason, wanted, forbidden) in every_refusal() {
            // **the composed refusal**, not the inner clause. a user never sees
            // `Unrestartable`'s own `Display` — it arrives wrapped in
            // `Refusal::NotRestartable`'s preamble, which says "rewinds its
            // caller to the call". asserting a `forbidden` against the clause
            // alone let a row forbid "caller" and pass while the string a user
            // reads contained it, which is the guarantee this table exists to
            // hold. the `wanted` entries are checked against the same string for
            // the mirror reason: one satisfied by the preamble is not a check
            let said = crate::Refusal::NotRestartable {
                frame: crate::FrameId { stop: 1, depth: 2 },
                function: "work".to_string(),
                // the rows below are about the rewinding half alone. a table
                // checking two messages at once is a table that says which of
                // them failed by not saying
                reason: Blocked::ThroughTheCaller(reason.clone()),
            }
            .to_string();
            for expected in wanted {
                assert!(
                    said.contains(expected),
                    "expected {expected:?} in {reason:?}\n  said {said:?}"
                );
            }
            for wrong in forbidden {
                assert!(
                    !said.contains(wrong),
                    "{reason:?} is not that: {wrong:?} in {said:?}"
                );
            }
        }
    }

    /// one of every refusal, with what its sentence must and must not say
    ///
    /// data rather than a body, because the list **is** the test: a producer
    /// whose wording nobody printed is how four false claims shipped
    ///
    /// **nothing forces a row to exist.** `Display`'s match makes a new variant
    /// a compile error, and a new *discriminant* of an existing one is not — it
    /// falls into an arm that already compiles, which is exactly how a wording
    /// written for one producer went out under another. so a discriminant added
    /// below has to be added here by hand, and the count that follows is what
    /// somebody comparing the two reads first
    #[expect(
        clippy::too_many_lines,
        reason = "one entry per refusal per discriminant, which is the point of \
                  it — a shorter list is a producer nobody rendered"
    )]
    fn every_refusal() -> Vec<(Unrestartable, Vec<&'static str>, Vec<&'static str>)> {
        vec![
            (
                Unrestartable::Suspendable {
                    kind: Suspendable::Generator,
                },
                vec!["a generator", "StopIteration", "set the next statement"],
                vec![],
            ),
            (
                Unrestartable::Suspendable {
                    kind: Suspendable::Coroutine,
                },
                vec!["a coroutine", "set the next statement"],
                vec![],
            ),
            (
                Unrestartable::Suspendable {
                    kind: Suspendable::AsyncGenerator,
                },
                vec!["an async generator", "set the next statement"],
                vec![],
            ),
            (
                Unrestartable::NoCleanExit,
                vec!["returns an expression", "falls off its end"],
                vec![],
            ),
            (
                Unrestartable::ExitNotAddressable {
                    line: 31,
                    part: Address::Mark,
                },
                vec!["line 31", "did not read back", "nothing was written"],
                vec![],
            ),
            (
                Unrestartable::ExitNotAddressable {
                    line: 31,
                    part: Address::Field,
                },
                vec!["line 31", "`co_linetable`", "nothing was written"],
                vec![],
            ),
            (
                Unrestartable::NoCaller,
                vec!["outermost frame", "set the next statement"],
                vec![],
            ),
            (
                Unrestartable::SomethingElseOnTheLine {
                    line: 12,
                    opcode: "LOAD_ATTR".to_string(),
                },
                vec!["line 12", "`LOAD_ATTR`"],
                vec![],
            ),
            (
                Unrestartable::MoreThanOneCall { line: 4, calls: 2 },
                vec!["line 4", "2 calls"],
                vec![],
            ),
            (
                Unrestartable::NothingRunsAfterTheCall { line: 9 },
                vec!["line 9", "can only jump from a 'line' trace event"],
                vec![],
            ),
            (
                Unrestartable::TheCallReadsWhatItStores {
                    line: 7,
                    name: "seed".to_string(),
                },
                vec![
                    "line 7",
                    "`seed`",
                    "a name the call does not read",
                    // the half this guard was missing: the rule is the
                    // read-then-write, not whose value ends up in the name
                    "it does not matter whose value the tail puts there",
                    // and it must admit the direction it errs in, rather than
                    // asserting the call definitely changes
                    "would have been sound",
                ],
                vec![],
            ),
            (
                // the discriminant the table's own doc warns about: a new one on
                // an existing variant is not a compile error, so it falls into
                // an arm that already compiles — which is how this one shipped
                // advice that its own case cannot follow
                Unrestartable::SomethingElseOnTheLine {
                    line: 16,
                    opcode: "CALL_FUNCTION_EX".to_string(),
                },
                vec!["line 16", "*args", "iterating", "positionally"],
                vec!["put the call on a line of its own"],
            ),
            (
                Unrestartable::CopiedLine { line: 44, runs: 2 },
                vec!["line 44", "2 separate runs", "a line of its own"],
                // it must not assert the cause it cannot know. most lines that
                // reach this are not in a `finally` at all — swept over both
                // stdlibs, 3723 of 4161 on 3.13 and 3758 of 4219 on 3.14
                vec!["move it out of the `finally`"],
            ),
            (
                Unrestartable::TailWritesSharedState {
                    line: 23,
                    name: "SEEN".to_string(),
                },
                vec![
                    "line 23",
                    "`SEEN`",
                    "shared with a closure",
                    "before the call",
                ],
                // it must not claim to know the callee reads it — that is the
                // thing it refuses **because** it cannot know
                vec!["the callee reads", "would read"],
            ),
            (
                Unrestartable::NotEnteredByACall {
                    line: 17,
                    opcode: "LOAD_ATTR".to_string(),
                },
                vec![
                    "line 17",
                    "`LOAD_ATTR`",
                    "not entered by one",
                    // it must say what *does* work, because something does — and
                    // must not offer the one-line `fget` form, which is two
                    // calls and refused for that instead
                    "hoisted to a line of its own",
                ],
                // the remedy the shared sentence used to end with, which this
                // case cannot follow: the call it names does not exist
                vec![
                    // the shared remedy, which is what this variant was split
                    // out to stop it giving. "a line of its own" alone is too
                    // broad now: hoisting the `fget` to one is the real remedy
                    "put the call on a line of its own",
                    "arguments already in locals",
                    // both falsified by its own examples, and both were there
                    "no way to write the line",
                    "`SEND`",
                    // and the one-line `fget` form, which is two calls
                    "`type(obj).attr.fget(obj)` restarts",
                ],
            ),
            (
                Unrestartable::SpanNotUnderstood { line: 11 },
                vec!["line 11", "could not follow", "gap in bpd"],
                // it must not tell the user to change their program: there is
                // nothing wrong with it, and the walk is bpd's to fix
                vec!["and it can be restarted", "put the call"],
            ),
            (
                Unrestartable::CallerHasNoLine { lasti: 42 },
                vec!["offset 42", "no line of the source"],
                vec![],
            ),
            (
                Unrestartable::NoHandlerAroundTheCall { line: 14 },
                vec![
                    "line 14",
                    "`try` or a `with`",
                    "can only jump from a 'line' trace event",
                ],
                // a caller with no handler is not one the user is told to
                // change: the frame below can be retried, or this one from a
                // breakpoint, and both are said
                vec!["put the call"],
            ),
            (
                Unrestartable::HandlerRunsBeforeItsLine {
                    line: 15,
                    opcode: "POP_EXCEPT".to_string(),
                },
                vec!["line 15", "`POP_EXCEPT`", "`except` body"],
                vec![],
            ),
            (
                Unrestartable::FinishedCallsBeforeIt {
                    line: 16,
                    finished: 1,
                },
                vec!["line 16", "1 call that finished", "never ran"],
                vec!["1 calls"],
            ),
            (
                Unrestartable::NotCalledDirectly { line: 17 },
                vec!["line 17", "native code", "`sorted`", "a different call"],
                vec![],
            ),
            (
                Unrestartable::LinkUnknown,
                vec!["links a frame", "direct call"],
                vec![],
            ),
            (
                Unrestartable::CallsSomethingElse {
                    line: 9,
                    name: "fetch".into(),
                    holds: Box::new(Holds::Function {
                        qualname: "fallback".to_string(),
                        line: 30,
                    }),
                },
                vec!["line 9", "`fetch` holds `fallback`", "line 30", "call that"],
                vec!["nothing"],
            ),
            (
                Unrestartable::CallsSomethingElse {
                    line: 9,
                    name: "fetch".into(),
                    holds: Box::new(Holds::Nothing),
                },
                vec!["`fetch` holds nothing"],
                vec!["begins at"],
            ),
            (
                Unrestartable::CallsSomethingElse {
                    line: 9,
                    name: "fetch".into(),
                    holds: Box::new(Holds::Copy {
                        qualname: "fetch".to_string(),
                    }),
                },
                vec!["another function object", "`fetch`'s code", "globals"],
                vec!["nothing"],
            ),
            (
                Unrestartable::CallsSomethingElse {
                    line: 9,
                    name: "fetch".into(),
                    holds: Box::new(Holds::Other {
                        kind: "str".to_string(),
                    }),
                },
                vec!["holds a `str`"],
                vec!["nothing"],
            ),
            (
                Unrestartable::CalleeNotNamed { line: 9 },
                vec!["line 9", "not loaded from a name", "not a plain dict"],
                vec![],
            ),
            (
                // the frame's own exit, blocked by a **read** through the
                // globals pair. it is one of possibly several blocked lines, not
                // the only way out — the agent records the first it meets
                Unrestartable::NamespaceIsNotADict {
                    whose: Whose::TheFrame,
                    access: Access::Reads,
                    through: Through::GlobalsOrBuiltins,
                    line: 4,
                    namespace: "Missing".to_string(),
                },
                vec!["line 4", "`Missing`", "__missing__", "builtins"],
                vec![
                    "the only way out",
                    "stores",
                    "__setitem__",
                    "__prepare__",
                    "the caller's line",
                    "own locals",
                ],
            ),
            (
                // the same line blocked through the frame's **locals**. the
                // globals sentence would be false here: a class body's locals can
                // be a `__prepare__` mapping with globals and builtins both plain
                Unrestartable::NamespaceIsNotADict {
                    whose: Whose::TheFrame,
                    access: Access::Reads,
                    through: Through::Locals,
                    line: 4,
                    namespace: "OrderedDict".to_string(),
                },
                vec!["line 4", "`OrderedDict`", "__missing__", "__prepare__"],
                vec!["builtins", "the only way out", "the caller's line"],
            ),
            (
                // the caller's line, blocked by a **read** through the globals
                // pair. this is the case the producer-only split still shipped
                // the store wording for
                Unrestartable::NamespaceIsNotADict {
                    whose: Whose::TheCaller,
                    access: Access::Reads,
                    through: Through::GlobalsOrBuiltins,
                    line: 8,
                    namespace: "Missing".to_string(),
                },
                vec![
                    "the caller's line",
                    "line 8",
                    "`Missing`",
                    "__missing__",
                    "builtins",
                ],
                vec!["stores into", "__setitem__", "__prepare__"],
            ),
            (
                // and the caller's line blocked by a read through its **locals**,
                // which is what a class body making the call really produces. the
                // globals-and-builtins sentence named neither mapping in play
                Unrestartable::NamespaceIsNotADict {
                    whose: Whose::TheCaller,
                    access: Access::Reads,
                    through: Through::Locals,
                    line: 8,
                    namespace: "OrderedDict".to_string(),
                },
                vec![
                    "the caller's line",
                    "line 8",
                    "`OrderedDict`",
                    "__missing__",
                    "__prepare__",
                ],
                vec!["builtins", "stores into", "__setitem__"],
            ),
            (
                // and the caller's line blocked by a **store**, which is the only
                // case the original wording was ever true of
                Unrestartable::NamespaceIsNotADict {
                    whose: Whose::TheCaller,
                    access: Access::Writes,
                    through: Through::Locals,
                    line: 3,
                    namespace: "OrderedDict".to_string(),
                },
                vec![
                    "the caller's line",
                    "line 3",
                    "`OrderedDict`",
                    "__setitem__",
                    "__prepare__",
                ],
                vec!["__missing__"],
            ),
            (
                Unrestartable::ExitWouldRaise {
                    whose: Whose::TheFrame,
                    line: 9,
                    name: "cell".to_string(),
                },
                vec!["line 9", "`cell`", "raises"],
                // it is the first blocked line the agent met, not proof that
                // every other one reads the same name — and it is the **frame's**
                // exit, so it must not be described as the caller's. the
                // preamble says "rewinds its caller to the call", which is why
                // this forbids the clause rather than the word
                vec!["every line", "the caller's line"],
            ),
            (
                Unrestartable::ExitWouldRaise {
                    whose: Whose::TheCaller,
                    line: 11,
                    name: "NEVER_BOUND".to_string(),
                },
                vec!["the caller's line", "line 11", "`NEVER_BOUND`", "raises"],
                // the span is scanned both sides of the call, so a raising read
                // **after** it does not stop the call being made again
                vec!["would not reach the call"],
            ),
        ]
    }

    /// the json a client reads an arranged restart out of, pinned
    ///
    /// `Restarted` goes out whole, so this shape *is* the wire. it is pinned
    /// for the reason a refused jump's is: a reader that cannot tell the two
    /// outcomes apart would render a program whose frame was forced out and a
    /// program nothing happened to as the same thing, and those are opposite
    /// states
    #[test]
    fn an_arranged_restart_and_a_refused_one_serialise_as_different_tags() {
        let arranged = Restarted::Arranged(Restarting {
            frame: Where {
                file: "/tmp/p/app.py".to_string(),
                line: 9,
                function: "work".to_string(),
            },
            exit_line: 11,
            caller: Where {
                file: "/tmp/p/app.py".to_string(),
                line: 20,
                function: "main".to_string(),
            },
            inside_a_block: false,
            finalising: Vec::new(),
            disturbed: vec!["got".to_string()],
            bound_to_none: vec!["later".to_string()],
            discarding: Vec::new(),
            unannounced: vec![20],
            mode: Mode::NonStop,
        });
        let json = serde_json::to_value(&arranged).expect("Restarted serialises");
        assert_eq!(json["restarted"], "arranged");
        assert_eq!(json["exit_line"], 11);
        assert_eq!(json["caller"]["line"], 20);
        assert_eq!(json["disturbed"][0], "got");

        let refused = Restarted::Refused {
            tried: vec![11, 14],
            error: bpd_core_error(),
        };
        let json = serde_json::to_value(&refused).expect("Restarted serialises");
        assert_eq!(json["restarted"], "refused");
        assert_eq!(json["tried"][1], 14);
        // an object, never a string, for the reason a refused jump's is
        assert!(json["error"].is_object(), "was {}", json["error"]);
        assert_eq!(json["error"]["kind"], "ValueError");
    }

    #[test]
    fn a_stop_nothing_moves_from_is_refused_with_cpythons_own_sentence() {
        // the sentence is cpython's, and the advice differs by whether an
        // exception is in flight: only then is there another way to ask
        for held_in in [
            HeldIn::Start,
            HeldIn::Instruction,
            HeldIn::Return,
            HeldIn::Raise,
            HeldIn::Unwind,
            HeldIn::Handled,
            HeldIn::NoEvent,
        ] {
            let said = Blocked::NotAtALine { held_in }.to_string();
            assert!(said.contains(held_in.cpython_says()), "{said}");
            assert!(said.contains("rather than the frame"), "{said}");
            assert_eq!(
                said.contains("through_the_caller"),
                held_in.in_flight(),
                "only a stop with an exception in flight can retry: {said}"
            );
        }
    }

    #[test]
    fn a_retry_says_which_frames_the_exception_leaves_and_that_the_line_runs_again() {
        let at = |line, function: &str| Where {
            file: "/tmp/p/app.py".to_string(),
            line,
            function: function.to_string(),
        };
        let retrying = Retrying {
            frame: at(30, "flaky"),
            discarding: bpd_core_error(),
            unwound: vec![at(30, "flaky"), at(40, "deeper")],
            caller: at(50, "main"),
            handler_line: 52,
            unannounced: vec![50],
            mode: Mode::NonStop,
        };
        let told = retrying.told().join(" ");
        for wanted in [
            "`flaky`, `deeper`",
            "once",
            "line 52",
            "line 50",
            "**whole** line",
            "abandoned",
            "breakpoint(s) 50",
        ] {
            assert!(told.contains(wanted), "{wanted:?} missing from: {told}");
        }
        let json =
            serde_json::to_value(Restarted::Retrying(retrying)).expect("Restarted serialises");
        assert_eq!(json["restarted"], "retrying");
        assert_eq!(json["handler_line"], 52);
        assert!(json["discarding"].is_object(), "was {}", json["discarding"]);
    }

    #[test]
    fn a_refused_jump_carries_cpythons_own_words() {
        // the whole reason the outcome is an enum rather than a bool. cpython
        // supplies a reason a caller can act on, and it is not paraphrased
        let refused = Jump::Refused {
            wanted: 12,
            error: PythonError {
                kind: "ValueError".to_string(),
                message: "can't jump into the body of a for loop".to_string(),
                traceback: Vec::new(),
            },
        };
        let Jump::Refused { error, .. } = &refused else {
            panic!("it was built as a refusal")
        };
        assert_eq!(
            error.to_string(),
            "ValueError: can't jump into the body of a for loop"
        );
    }

    /// the json a client reads a refusal out of, pinned
    ///
    /// `Jumped` goes out whole on `bpd/moved`, so this shape *is* the wire. it is
    /// pinned because getting it wrong on the reading side is silent: an `error`
    /// read as a string rather than as the object it is yields nothing, which
    /// turns a refusal into a move that disturbed nothing and reports it as
    /// nothing at all — and a client that asked bpd to stop narrating has no
    /// other channel for it. the intellij plugin did exactly that
    #[test]
    fn a_refusal_serialises_as_a_tagged_outcome_and_an_error_object() {
        let jumped = Jumped {
            at: Where {
                file: "/tmp/p/bain.by".to_string(),
                line: 2,
                function: "work".to_string(),
            },
            outcome: Jump::Refused {
                wanted: 4,
                error: bpd_core_error(),
            },
            mode: Mode::NonStop,
        };

        let json = serde_json::to_value(&jumped).expect("Jumped serialises");
        let outcome = &json["outcome"];

        // the tag is what says which case this is. a reader that infers it from
        // whether some other key parsed has no way to tell a refusal it cannot
        // read from a move
        assert_eq!(outcome["jumped"], "refused");
        assert_eq!(outcome["wanted"], 4);
        // an object, never a string
        assert!(outcome["error"].is_object(), "was {}", outcome["error"]);
        assert_eq!(outcome["error"]["kind"], "ValueError");
        assert_eq!(
            outcome["error"]["message"],
            "can't jump into the body of a for loop"
        );
    }

    /// and the other case, so the two are pinned against each other
    #[test]
    fn a_move_serialises_with_the_lists_a_client_acts_on() {
        let jumped = Jumped {
            at: Where {
                file: "/tmp/p/bain.by".to_string(),
                line: 1,
                function: "work".to_string(),
            },
            outcome: Jump::Moved {
                from: 3,
                bound_to_none: vec!["later".to_string()],
                unannounced: vec![7],
                discarding: vec![bpd_core_error()],
            },
            mode: Mode::NonStop,
        };

        let json = serde_json::to_value(&jumped).expect("Jumped serialises");
        assert_eq!(json["outcome"]["jumped"], "moved");
        assert_eq!(json["outcome"]["bound_to_none"][0], "later");
        assert_eq!(json["outcome"]["unannounced"][0], 7);
        // an object a client can read the type off, as a refusal's error is
        assert_eq!(json["outcome"]["discarding"][0]["kind"], "ValueError");
    }

    #[test]
    fn a_move_that_threw_nothing_away_says_nothing_about_it() {
        assert_eq!(discarding_told(&[]), None);
    }

    #[test]
    fn a_move_that_threw_an_exception_away_names_it_and_what_it_will_not_do() {
        let told = discarding_told(&[bpd_core_error(), bpd_core_error()])
            .expect("two exceptions were thrown away");
        assert_eq!(
            told.matches("`ValueError: can't jump into the body of a for loop`")
                .count(),
            2,
            "each is named: {told}"
        );
        for said in ["will not be raised", "no `__exit__`", "`sys.exception()`"] {
            assert!(told.contains(said), "{said:?} is not in {told}");
        }
    }

    fn bpd_core_error() -> PythonError {
        PythonError {
            kind: "ValueError".to_string(),
            message: "can't jump into the body of a for loop".to_string(),
            traceback: Vec::new(),
        }
    }
}
