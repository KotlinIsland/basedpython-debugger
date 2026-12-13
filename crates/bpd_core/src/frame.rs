//! frames of a held thread's stack, and the scopes a frame really has

/// which frame of the stopped thread's stack something is asked about
///
/// an id is minted at a stop and names the stop it was minted at, so a client
/// that holds one across a resume finds out rather than reading a frame that is
/// no longer the one it meant. DAP's opaque handle cannot do that: it looks the
/// same before and after, and the debugger has to guess which the client meant
///
/// `depth` counts from the frame that stopped, so `0` is always where the
/// program is now
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub struct FrameId {
    /// which stop this id belongs to, counting from one
    pub stop: u64,
    /// how far down the stack, with the frame that stopped at zero
    pub depth: u32,
}

impl std::fmt::Display for FrameId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "frame {} of stop {}", self.depth, self.stop)
    }
}

/// one frame of the stopped thread's stack
///
/// not every frame in a stack is a frame the interpreter has. a django template
/// is not compiled to python, so the only way a template line can appear at all
/// is for `bpd` to **synthesise** a frame for it — and a synthesised frame that
/// looked like a python frame would be the debugger inventing something the
/// program does not have. [`Frame::kind`] is how a client tells them apart, and
/// everything that is true of only one of them lives in there rather than in a
/// field the other has to fill in with something
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Frame {
    /// how to ask about this frame, for as long as this stop lasts
    pub id: FrameId,
    /// the file the frame is running code from
    ///
    /// `co_filename` for a python frame, and the template's own path for a
    /// template frame
    pub file: String,
    /// the line of that file the frame is on now
    pub line: u32,
    /// what the source map said about the two fields above, when one did
    ///
    /// `None` is the ordinary case: nothing mapped this location and it is the
    /// interpreter's own. for a basedpython build it is what says **which of
    /// the two files** the fields above name — a `.by` line with the generated
    /// location beside it, or generated python with the map's own reason why no
    /// `.by` line is behind it
    ///
    /// it is on a frame and not on a [`crate::StopReason`] because the stop's
    /// location is always this frame's: a breakpoint, a step, a pause, a raise
    /// and a fork all report the code object that is running, which is frame
    /// zero. one field that a client reads once beats seven that have to agree
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mapping: Option<crate::source_map::Mapping>,
    /// what the frame is, and what only that kind of frame has
    ///
    /// flattened on the wire, so a frame is one object carrying a `kind`
    /// discriminator beside the fields that kind has — rather than a `kind`
    /// holding a `kind`
    #[serde(flatten)]
    pub kind: FrameKind,
}

/// what a location at line `0` is, said once for every front end
///
/// no file has a line 0. the interpreter reports one for an instruction its
/// line table gives no line, and `by run` does it on purpose: it compiles a
/// staged module as its `.by` and gives every line the transpiler wrote on its
/// own — a runtime helper, a lowering's scaffolding — line 0, because no line
/// of the `.by` is behind it. a client shown `file:0` opens the file at the top
/// and points at a line that has nothing to do with the code
pub const NO_LINE: &str = "no line: the interpreter reports line 0, which no file has, for code no \
                           source line is behind. `by run` gives code the transpiler wrote on its \
                           own — a runtime helper — line 0 of the `.by`";

/// where a catch was made, as a reader is shown it: [`place`], or that the
/// thread had no python frame — see `StopReason::Caught`
pub fn caught_at(file: Option<&str>, line: Option<u32>) -> String {
    match (file, line) {
        (Some(file), Some(line)) => place(file, line),
        _ => "no line: the thread had no python frame on it".to_string(),
    }
}

/// a location as a reader is shown it: `file:line`, or the file and that the
/// location is at no line of it — see [`NO_LINE`]
pub fn place(file: &str, line: u32) -> String {
    if line == 0 {
        format!("{file}, at no line of it")
    } else {
        format!("{file}:{line}")
    }
}

impl Frame {
    /// what to call this frame in one word
    ///
    /// `co_qualname` for a python frame, and the django node class for a
    /// template frame. it exists so a front end that has one place to put a
    /// name does not have to decide what a template frame's is, and it is
    /// **not** a substitute for reading [`Frame::kind`] — the two frames are
    /// different things and a client that shows only this cannot tell
    pub fn name(&self) -> &str {
        match &self.kind {
            FrameKind::Python { function, .. } => function,
            FrameKind::Template { node, .. } => node,
        }
    }

    /// the python frame this one is, or the one that renders it
    ///
    /// a template frame is synthesised over the `Node.render_annotated` frame
    /// that is really running, and that frame is where python can be evaluated
    /// and where python scopes can be read
    pub const fn python(&self) -> FrameId {
        match &self.kind {
            FrameKind::Python { .. } => self.id,
            FrameKind::Template { python, .. } => *python,
        }
    }
}

/// what a frame is
///
/// deliberately closed. a client that absorbed an unknown kind into a catch-all
/// arm would be rendering a synthesised frame as a real one, which is the whole
/// thing this enum exists to prevent
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FrameKind {
    /// a frame the interpreter really has
    Python {
        /// `co_qualname`
        function: String,
        /// `co_firstlineno`, which separates two code objects with the same name
        first_line: u32,
        /// whether restart frame, asked of this frame with [`crate::Again::Either`],
        /// would be taken up rather than refused
        ///
        /// `false` only when it would **certainly** be refused, decided by the
        /// same function the restart decides with and before anything is done.
        /// `true` is not a promise: the one thing nothing can decide in advance
        /// is whether cpython accepts the move to an exit, and that is only
        /// known by trying — a frame is never hidden from a restart that would
        /// have worked
        ///
        /// on the frame because a client offers a restart per frame. DAP says
        /// an absent `canRestart` means a frame **can** be restarted, so a front
        /// end that had nothing to send offered restarting every frame of every
        /// stack, and the person who took one up was refused for a frame bpd was
        /// never going to restart
        ///
        /// a template frame has nothing to restart, so this is not on one.
        /// deciding it reads code objects, which imports `dis` into the debuggee
        /// — see [`crate::WHAT_READING_THE_BYTECODE_COSTS`]
        restartable: bool,
    },

    /// a frame `bpd` synthesised from a django template node
    ///
    /// the interpreter has no frame for it. django walks a tree of `Node`
    /// objects and calls `Node.render_annotated` once per node, so what is
    /// really running is that method — and the template line it is running is
    /// only knowable from the node it was handed
    Template {
        /// the django node class the tag compiled to — `VariableNode`, `IfNode`
        node: String,
        /// the `Node.render_annotated` frame underneath this one
        ///
        /// python is evaluated there, and its scopes are read there. it is
        /// always the frame one deeper than this one, and it is carried rather
        /// than left to be worked out
        python: FrameId,
    },
}

/// where a name lives, which is not a detail a debugger may round off
///
/// python resolves a name in a function by which of these it is, decided at
/// compile time. merging them into one "variables" mapping — which is what
/// `f_locals` itself does — means a report that cannot distinguish a captured
/// variable from a global of the same name, and "a variable read from the wrong
/// scope" is the thing this project exists not to do
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    /// the frame's own locals — `co_varnames`
    ///
    /// for a module or a class body there are none of these in the code object,
    /// and the frame's namespace mapping is the local scope instead
    Local,

    /// locals of this frame that a nested function captures — `co_cellvars`
    ///
    /// an argument that a closure captures is in this scope **and** in
    /// [`Scope::Local`], because cpython says it is both
    Cell,

    /// variables this frame captures from an enclosing one — `co_freevars`
    ///
    /// the value lives in the enclosing frame's cell. it is not a local of this
    /// frame and it is not a global
    Free,

    /// the module namespace the frame's code was compiled into — `f_globals`
    Global,
}

impl std::fmt::Display for Scope {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Local => "local",
            Self::Cell => "cell",
            Self::Free => "free",
            Self::Global => "global",
        })
    }
}

/// one frame of the stack a task was created on
///
/// **deliberately not a [`Frame`].** a [`Frame`] is something the interpreter
/// has right now: it carries a [`FrameId`], and every scope of it can be read
/// and written. these are a *record*, taken when the task was made — the frames
/// they describe have usually returned by the time anyone looks, and their
/// locals are gone with them
///
/// giving them the same type would offer a client a frame id that resolves to
/// nothing, and a variables request that answers about the wrong frame. so they
/// carry what a record can honestly carry: where it was
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Scheduling {
    /// the file the frame was in
    pub file: String,
    /// the line it was on **when the task was created**, not now
    pub line: u32,
    /// `co_qualname` of the code it was running
    pub function: String,
}

use crate::stop::Mode;

/// what is holding an object, and how
///
/// the answer to "why is this still alive". it is a **python** answer and says
/// so: [`Retainers::coverage`] is the whole of what a walk over the interpreter's
/// referent graph can and cannot see
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Retainers {
    /// the object that was asked about, as the interpreter renders it
    pub of: String,
    /// what holds it, in no particular order
    pub found: Vec<Retainer>,
    /// what a walk of this kind cannot see, always said
    ///
    /// not a footnote. a report that listed holders without saying which kinds
    /// of holder it is blind to would be answering "what is holding this" with
    /// "what is holding this **that the collector tracks**", and those are
    /// different questions
    pub coverage: Coverage,
}

/// one thing that holds an object
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Retainer {
    /// the retainer's type, by name
    pub kind: String,
    /// the retainer itself, as the interpreter renders it, bounded
    pub described: String,
    /// where inside the retainer the object sits, when that is knowable
    ///
    /// `None` is not "nowhere". it is a retainer whose shape this cannot read —
    /// a C type with its own traversal, a container bpd does not know the
    /// insides of — and saying `None` rather than guessing is the difference
    /// between a debugger that does not know and one that invents
    pub through: Option<String>,
}

/// what a retainer walk is blind to
///
/// every one of these is a real hole and none of them is fixable from inside a
/// python-level walk, so the answer carries them rather than a page carrying them
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Coverage {
    /// objects the collector does not track never appear
    ///
    /// an `int`, a `str`, a `float` — anything without GC support — is invisible
    /// to the referent graph. a container of them is visible; they are not
    pub untracked: String,
    /// holders that are not python objects never appear
    ///
    /// a reference held by C or rust is a refcount rather than something the
    /// collector walks, so it cannot be found. **bpd's own are among them** —
    /// the agent holds handles to code objects and to recorded task stacks, and
    /// a report that did not say so would be answering "what is holding this"
    /// while holding it
    pub not_python: String,
    /// whether the world was stopped while this was read
    ///
    /// a heap read while other threads run is a heap that changed underneath the
    /// read. this says which it was rather than implying the stronger one
    pub mode: Mode,
}

/// how much of each step a recording keeps
///
/// the trail's committed shape is [`Self::Where`], and every deeper setting
/// exists to find out where the cost of "what was this variable" actually lives.
/// each adds one step of the work to the one above it
///
/// **no multiple is quoted here on purpose.** the figures this enum used to
/// carry — 30× against 6× — are a prototype's, from a python callback storing
/// into a python ring, so they compare two ways of *storing* with none of bpd's
/// own `LINE` path in either. `crates/bpd_engine/tests/replay_values.rs`
/// measures the real thing with the depths separated, and
/// `docs/development/trail.md` records why nothing from it is published yet
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Depth {
    /// the location only — code object and line
    #[default]
    Where,

    /// and reach the running frame, keeping nothing from it
    ///
    /// a PEP 669 `LINE` event is handed a code object and a line and **not** a
    /// frame, so anything about the state costs a `sys._getframe` per line.
    /// this isolates that call from what is done with what it returns
    Frame,

    /// and materialise `f_locals`, keeping nothing from it
    ///
    /// PEP 667 made `f_locals` a write-through proxy, and asking for it builds
    /// a mapping over the frame's fast locals. nothing so far has separated
    /// this from the two steps around it
    Locals,

    /// and render every local to bounded text
    ///
    /// **text rather than a reference**, which is the design question. a
    /// reference is cheap to take, makes the window unbounded in memory, and
    /// keeps alive objects the program has finished with — which is bpd
    /// perturbing the heap it is describing. rendering costs per line and
    /// bounds both
    Values,
}

impl std::fmt::Display for Depth {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Where => "where",
            Self::Frame => "frame",
            Self::Locals => "locals",
            Self::Values => "values",
        })
    }
}

/// a list that cannot be read without also reading what was left out of it
///
/// **a type, because comments did not hold.** this project's rule is that a
/// bound which bit is reported and never silent, and it has been broken four
/// separate times by four different bounds — a window that counted its dropped
/// steps and not its dropped code objects, a scheduling record cut at its
/// outermost frame, a per-step name cap, a per-answer child cap. each was a
/// `break` or a `truncate` with nothing beside it, and each read as a complete
/// answer
///
/// serialising as a struct rather than as a bare list is the point: a front end
/// that renders this gets `dropped` in the same object and cannot show the items
/// without having been handed the count
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Kept<T> {
    /// what is here
    pub kept: Vec<T>,
    /// how many there were that are not
    ///
    /// zero is the ordinary case and means the list is whole
    pub dropped: u64,
}

impl<T> Kept<T> {
    /// a whole list, nothing left out
    #[must_use]
    pub const fn whole(kept: Vec<T>) -> Self {
        Self { kept, dropped: 0 }
    }

    /// what was kept, and a count of everything that was not — including what
    /// was lost for reasons other than a cap
    ///
    /// a caller that skips entries it could not read has to say so, and this is
    /// where it does: a list of four from a frame of forty otherwise reads as a
    /// frame that binds four
    #[must_use]
    pub const fn counted(kept: Vec<T>, dropped: u64) -> Self {
        Self { kept, dropped }
    }

    /// whether a bound bit
    #[must_use]
    pub const fn cut(&self) -> bool {
        self.dropped > 0
    }
}

/// what a front end says when a stack is in a task whose creation was not seen
///
/// **here, once, because it was wrong in two places at the same time.** both
/// front ends used to say `asyncio.create_task` was watched and that
/// `ensure_future`, `loop.create_task` and a task group's own were not — which
/// is the opposite of what the agent does. it hooks `BaseEventLoop.create_task`
/// *precisely because* all four routes reach it, measured. so the one message a
/// user saw when the answer was incomplete sent them to change their code in a
/// way that could not have helped
///
/// the const below names the reasons, and this doc used to name a shorter list
/// of its own — two where the string says four. one sentence, in one place, is
/// the whole point of the const
pub const TASK_NOT_SEEN: &str = "this stack is inside an asyncio task and bpd did not see \
                                 that task created. the four stdlib routes — `create_task`, \
                                 `ensure_future`, `loop.create_task` and a task group's own \
                                 — all reach the one function bpd watches, so a record is \
                                 missing when the task was made before that hook was armed, \
                                 when its creating stack could not be read, or when it was \
                                 made by something that does not go through that function \
                                 at all: `asyncio.Task(coro)` built directly, or a loop \
                                 that is not cpython's own";

/// where the program went, over a bounded window — and, at a depth that asks for
/// it, what each frame held
///
/// this said "deliberately **only** where … refuses to say what" long after
/// [`Depth::Values`] was built, directly above a [`Visited::held`] that carries
/// the values. what remains true is the shape of the price: the location fits a
/// fixed ring of small entries, and what a variable was costs per **name**, so
/// it is asked for rather than assumed
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Trail {
    /// the steps the window still holds, oldest first
    pub went: Vec<Visited>,
    /// how many steps fell out of the window before these
    ///
    /// the whole of "say plainly where the window ends". a trail of the last
    /// hundred thousand steps that did not say it had discarded two million is
    /// one whose beginning is a fiction — a reader would take the oldest entry
    /// for the start of the recording
    pub dropped: u64,
    /// whether it is still recording
    pub recording: bool,
    /// how many steps the window holds at most
    pub window: u64,
}

/// one place the program was
///
/// no values. that is not an omission — see [`Trail`]
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Visited {
    /// the file it was in
    pub file: String,
    /// the line it was on
    pub line: u32,
    /// `co_qualname` of the code it was running
    pub function: String,
    /// which thread was there
    pub thread: u64,
    /// what the frame held, rendered, when the recording was deep enough
    ///
    /// empty at the depth the trail ships as. text rather than references: a
    /// reference would make the window unbounded in memory and would keep alive
    /// objects the program had finished with
    ///
    /// a [`Kept`] rather than a `Vec`, because the per-step name cap used to cut
    /// with a bare `break` — a frame with forty locals read exactly like one
    /// with sixteen
    ///
    /// and an `Option`, because a read that **failed** is not a frame that held
    /// nothing. every failure path used to answer with an empty list and
    /// `dropped: 0`, which says "this frame bound no names" about a frame whose
    /// names could not be reached at all. `None` is that case, and it is the
    /// only honest answer available: what was lost cannot be counted, because
    /// counting it is the thing that failed
    pub held: Option<Kept<(String, String)>>,
}
