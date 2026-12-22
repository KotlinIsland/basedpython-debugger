//! breakpoints: what the client asked for, and what is actually behind it
//!
//! the rule the whole module serves is that `bpd` never reports a breakpoint as
//! set unless there is a code object and an offset behind it. a request is a
//! [`SourceBreakpoint`], what became of it is a [`Resolved`], and the half of
//! that which says nothing will stop is an [`Unbound`] carrying why

use std::num::NonZeroU32;
use std::path::PathBuf;

use crate::exception::PythonError;
use crate::watch::WatchAccess;

/// a breakpoint as the client asked for it
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SourceBreakpoint {
    /// the client's identity for this breakpoint, echoed in every report about it
    pub id: u32,
    /// the file the user named, spelled however they spelled it
    pub file: PathBuf,
    /// the line the user asked for
    pub line: u32,
    /// a python expression that has to be true before anything happens
    ///
    /// compiled once, when the breakpoint is set, and evaluated in the frame
    /// that reached the line. an expression that does not compile makes the
    /// breakpoint [`Unbound`], because a breakpoint whose condition can never
    /// be answered can never fire
    #[serde(default)]
    pub condition: Option<String>,
    /// how many qualifying hits to wait for
    ///
    /// a hit qualifies when the condition was true, or when there is no
    /// condition. a hit whose condition raised does not count, because it did
    /// not answer
    #[serde(default)]
    pub hits: Option<HitCondition>,
    /// produce a log record instead of stopping
    ///
    /// the text is emitted as it is written, except that `{...}` is a python
    /// expression evaluated in the frame and converted with `str()`. `{{` and
    /// `}}` are a literal brace
    #[serde(default)]
    pub log: Option<String>,
    /// the breakpoint that has to be hit before this one is armed at all
    ///
    /// "stop in the handler, but only after the request that set this flag came
    /// through". the id of another breakpoint in the **same set** — the set is
    /// replaced whole on every request, so there is nothing else it could name
    ///
    /// until that one has a qualifying hit, this one is bound and **not armed**:
    /// its location has no `LINE` events at all, so it costs nothing rather than
    /// being watched and ignored. what that means for what it can count is in
    /// [`HitCondition`] — a hit before arming is one the interpreter never
    /// reported, so it cannot be counted
    ///
    /// arming is **per process and permanent**. per process because the
    /// interpreter's local events are per code object rather than per thread, so
    /// a per-thread sequence would mean watching the location on every thread
    /// and discarding what the others saw — the cost this is supposed not to
    /// have. permanent because the case it is for is a flag being set once, and
    /// a sequence that re-arms is a different feature rather than a setting on
    /// this one
    #[serde(default)]
    pub after: Option<u32>,
    /// what a hit that would stop holds
    ///
    /// `PyCharm`'s suspend policy, per breakpoint. a stop holds one thread by
    /// default and the rest of the program runs on, which is
    /// [`Suspend::Thread`]
    #[serde(default)]
    pub suspend: Suspend,
    /// stop where the attribute this line **declares** is used, instead of on
    /// the line
    ///
    /// the line is one that declares an attribute of a class — `b = 1` in its
    /// body, `self.e = …` in a method of it — and every other part of the
    /// breakpoint means what it means on a line, answered in the frame that is
    /// about to make the access. a delete is a write. see [`crate::attribute`]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access: Option<WatchAccess>,
}

/// what a breakpoint's hit holds
///
/// `PyCharm`'s "suspend: all, thread", and the suspend box unticked. measured
/// against pycharm 263.7607's own debugger, which suspends the other threads at
/// their next traced line for `ALL` and leaves them running for `THREAD`
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Suspend {
    /// the thread that hit it, and every other thread that can be held — the
    /// stop is a stop of the world, released when this one is resumed
    ///
    /// the agent holds the thread as it holds one for [`Suspend::Thread`], and
    /// a front end holds the rest with [`crate::Request::StopTheWorld`] before
    /// it reports the stop, which is what it already does for every stop when
    /// told to. a thread parked in a C call cannot be held and is named instead
    All,
    /// the thread that hit it, and nothing else
    #[default]
    Thread,
    /// nothing: the hit is counted, its log message is written and what waits
    /// for it is armed, and the thread runs on
    ///
    /// a breakpoint that cannot answer — its condition or its log message
    /// raised — still stops, because that is how it says so
    None,
}

impl SourceBreakpoint {
    /// a breakpoint that stops on every pass over the line
    pub fn at(id: u32, file: impl Into<PathBuf>, line: u32) -> Self {
        Self {
            id,
            file: file.into(),
            line,
            condition: None,
            hits: None,
            log: None,
            after: None,
            suspend: Suspend::Thread,
            access: None,
        }
    }

    /// stop where the attribute the line declares is used, rather than on it
    #[must_use]
    pub const fn accessing(mut self, access: WatchAccess) -> Self {
        self.access = Some(access);
        self
    }

    /// the same, armed only once the breakpoint `after` has been hit
    #[must_use]
    pub fn after(mut self, after: u32) -> Self {
        self.after = Some(after);
        self
    }

    /// stop only when `condition` is true
    #[must_use]
    pub fn when(mut self, condition: impl Into<String>) -> Self {
        self.condition = Some(condition.into());
        self
    }

    /// stop only on the hits `hits` selects
    #[must_use]
    pub const fn counting(mut self, hits: HitCondition) -> Self {
        self.hits = Some(hits);
        self
    }

    /// log `template` instead of stopping
    #[must_use]
    pub fn logging(mut self, template: impl Into<String>) -> Self {
        self.log = Some(template.into());
        self
    }

    /// hold what `suspend` says on a hit, rather than the one thread
    #[must_use]
    pub const fn suspending(mut self, suspend: Suspend) -> Self {
        self.suspend = suspend;
        self
    }
}

/// which of a breakpoint's qualifying hits it acts on
///
/// deliberately closed, and deliberately not DAP's `hitCondition` string. that
/// string means different things in different clients, and a debugger that
/// guesses which one a client meant is a debugger that stops on the wrong pass
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "hits", rename_all = "snake_case")]
pub enum HitCondition {
    /// only the nth qualifying hit, and nothing after it
    Exactly {
        /// which hit
        count: NonZeroU32,
    },
    /// the nth qualifying hit and every one after it
    AtLeast {
        /// the first hit that acts
        count: NonZeroU32,
    },
    /// every nth qualifying hit
    Every {
        /// the interval
        count: NonZeroU32,
    },
}

/// one thing a logpoint had to say
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct LogRecord {
    /// the breakpoint that produced it
    pub breakpoint: u32,
    /// the `co_filename` of the code object that was running
    ///
    /// `None` only for a catchpoint's record, of an event raised on a thread
    /// with no python frame: a breakpoint is always at a line
    pub file: Option<String>,
    /// the line it was produced on, `None` with `file`
    pub line: Option<u32>,
    /// the interpreter's identity for the thread that produced it
    pub thread: u64,
    /// which qualifying hit of that breakpoint this was, counting from one
    pub hit: u64,
    /// the log message, with every `{...}` replaced by `str()` of its value
    pub message: String,
    /// the audit event a **catchpoint** logged, when it was one
    ///
    /// set, it says `breakpoint` is the id of a [`crate::Catchpoint`] rather
    /// than of a breakpoint: the two are numbered apart, and a record that did
    /// not say which it came from would be credited to whichever breakpoint
    /// happened to have the same id
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caught: Option<String>,
}

/// what became of one requested breakpoint
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Resolved {
    /// the id the client gave it
    pub id: u32,
    /// whether there is a code object behind it, and where
    pub binding: Binding,
    /// the breakpoint this one is still waiting for, if it is waiting
    ///
    /// beside the binding rather than inside it, because it is a different
    /// question. [`Binding`] says whether the interpreter **has** somewhere to
    /// stop; this says whether it is watching it yet, and a breakpoint can be
    /// bound to a real line and not armed
    ///
    /// `None` is the ordinary breakpoint, armed the moment it binds. `Some` is
    /// one that named [`SourceBreakpoint::after`], and reporting it as plainly
    /// bound would leave a user waiting at a line the interpreter is not
    /// watching, with the debugger having said it was
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting_for: Option<u32>,
}

impl Resolved {
    /// what a breakpoint resolves to while there is no program to bind it in
    ///
    /// a front end can be asked for breakpoints **before** a debuggee exists.
    /// DAP is built that way — `initialized` is the adapter saying "send me
    /// your configuration now", and a client is entitled to send every
    /// breakpoint it has and only then ask for a program — so the honest answer
    /// has to be sayable without an interpreter to ask
    ///
    /// it is here rather than in the adapter for the reason
    /// [`Unbound::will_bind_later`] is here: what a breakpoint's state is
    /// called is the core's vocabulary, and a front end that worded its own
    /// would be a second story about the same fact. nothing is invented — the
    /// binding is [`Unbound`], because nothing is bound, and the reason is
    /// [`Unbound::NoProgram`], which says so and says that starting one is what
    /// changes it
    #[must_use]
    pub fn without_a_program(breakpoint: &SourceBreakpoint) -> Self {
        Self {
            id: breakpoint.id,
            binding: Binding::Unbound {
                reason: Unbound::NoProgram {
                    file: breakpoint.file.clone(),
                    line: breakpoint.line,
                },
            },
            // not `Some`, and not a claim either way. `waiting_for` is about a
            // breakpoint that **bound** and is not armed yet; this one did not
            // bind, so the question has not arisen
            waiting_for: None,
        }
    }
}

/// whether a breakpoint has a code object and an offset behind it
///
/// deliberately closed. there is no third state between "the interpreter will
/// stop here" and "it will not, and here is why", and `#[non_exhaustive]` would
/// invite a client to absorb one into a catch-all arm — which is how a
/// breakpoint ends up displayed as neither set nor refused
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "binding", rename_all = "snake_case")]
pub enum Binding {
    /// the interpreter will stop here
    Bound {
        /// the executable line it sits on
        ///
        /// not necessarily the line that was asked for — a request on a blank
        /// line, a comment or an elided `pass` moves to the next executable
        /// line, and this is where it went
        line: u32,
        /// every code object that holds that line, and where in each
        sites: Vec<Site>,
        /// how the condition will be answered on every hit
        evaluation: Evaluation,
    },

    /// the interpreter will stop here, while a django template renders
    ///
    /// a separate variant rather than a [`Site`] with the python fields left
    /// blank, because there is no code object and no offset behind a template
    /// breakpoint and there never will be: django compiles a template to a tree
    /// of `Node` objects, not to python. what is behind it is a node, reached
    /// through `Node.render_annotated`
    BoundInTemplate {
        /// the template line it sits on
        ///
        /// not necessarily the line that was asked for. a line with no node
        /// that renders through `Node.render_annotated` — a blank line, or one
        /// that is nothing but literal text — moves to the next line that has
        /// one, and this is where it went
        line: u32,
        /// the node classes django compiled that line to, in tree order
        ///
        /// more than one when a line holds more than one tag. reported for the
        /// reason [`Site::offset`] is: the client can see what is really behind
        /// its request rather than being told it worked
        nodes: Vec<String>,
        /// how the condition will be answered on every hit
        evaluation: Evaluation,
    },

    /// a write of one key of one dict will stop the thread that makes it
    ///
    /// a data breakpoint's binding, and a separate variant for the reason
    /// [`Binding::BoundInTemplate`] is one: there is no line and no code object
    /// behind it. what is behind it is a dict cpython has been told to report
    /// the mutations of, and the key it is watched for
    Watching {
        /// the key and the dict
        place: crate::watch::Place,
        /// how the condition will be answered on every hit
        evaluation: Evaluation,
    },

    /// a use of the attribute the line declares will stop the thread making it
    ///
    /// a [`SourceBreakpoint::access`]'s binding, and a separate variant because
    /// nothing will stop at the line. what is behind it is the class's own code,
    /// which is where the attribute's name and its class were read from. the
    /// places that use the attribute are found as the program enters them, so
    /// there is no list of them to give
    WatchingAttribute {
        /// the attributes the line declares, as the interpreter names them —
        /// `x = y = 1` declares two
        names: Vec<String>,
        /// `__qualname__` of the class that declares them
        class: String,
        /// the line, which is the one asked for: a declaration is not looked
        /// for on another line
        line: u32,
        /// which uses stop
        access: WatchAccess,
        /// how the condition will be answered on every hit
        evaluation: Evaluation,
    },

    /// nothing will stop, and this is why
    Unbound {
        /// what stood in the way
        reason: Unbound,
    },
}

/// why a breakpoint's `after` can never arm it
///
/// three ways, and they are told apart because the thing to do about each is
/// different: a typo'd id is fixed by naming a breakpoint that exists, and a
/// cycle is fixed by breaking it somewhere the client has to choose
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "no_arming", rename_all = "snake_case")]
pub enum NoArming {
    /// no breakpoint in the set has that id
    ///
    /// the set is replaced whole on every request, so there is nowhere else it
    /// could have meant — a breakpoint that was in the *previous* set is not in
    /// this program's any more
    NoSuchBreakpoint,

    /// it named itself, so it would have to be hit before it could be hit
    Itself,

    /// the chain it is in comes back to it
    Cycle {
        /// the ids the chain runs through, starting and ending at this one
        through: Vec<u32>,
    },
}

impl std::fmt::Display for NoArming {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoSuchBreakpoint => formatter.write_str(
                "no breakpoint in this set has that id. the set is replaced \
                 whole on every request, so one that was in an earlier set is \
                 not in this program's any more",
            ),
            Self::Itself => formatter.write_str(
                "it named itself, so it would have to be hit before it could be \
                 hit",
            ),
            Self::Cycle { through } => {
                formatter.write_str("the chain comes back to it: ")?;
                for (at, id) in through.iter().enumerate() {
                    if at > 0 {
                        formatter.write_str(" after ")?;
                    }
                    write!(formatter, "{id}")?;
                }
                formatter.write_str(
                    ". nothing in a cycle is ever armed, because every link is \
                     waiting for one behind it",
                )
            }
        }
    }
}

/// how a breakpoint's condition is answered
///
/// reported for the same reason [`Site::offset`] is: the client can see what is
/// actually behind its request, rather than being told it worked
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Evaluation {
    /// there is no condition, so every hit qualifies
    Always,

    /// `name <op> literal`, compared natively against the frame's fast locals
    ///
    /// the interpreter answers it instead when `name` is not a local of the
    /// frame that hit the line, because resolving a global the way `LOAD_NAME`
    /// does is the interpreter's job and reimplementing it is how a debugger
    /// reads a variable from the wrong scope. the answer is the same either
    /// way, which is what `crates/bpd_engine/tests/conditions.rs` pins
    Comparison,

    /// compiled once when the breakpoint was set, and evaluated by the
    /// interpreter against the frame on every hit
    Expression,
}

/// one code object a breakpoint is armed in
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Site {
    /// `co_qualname` — which function, lambda, comprehension or class body
    pub qualname: String,
    /// `co_firstlineno`, which separates two code objects with the same name
    pub first_line: u32,
    /// the first instrumentable bytecode offset for the bound line
    ///
    /// a line covers several offsets, and a stop anywhere but the first would
    /// land mid-statement
    pub offset: u32,
}

/// why a breakpoint has nothing behind it
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "unbound", rename_all = "snake_case")]
#[non_exhaustive]
pub enum Unbound {
    /// there is no program yet, so there is no interpreter to bind it in
    ///
    /// **not a refusal.** a breakpoint can be set before a debuggee exists, and
    /// in DAP it usually is: `initialized` is the adapter asking for the
    /// client's configuration, and the client is entitled to send every
    /// breakpoint it has and only then ask for a program. what cannot be done
    /// yet is binding one — there is no code object anywhere to bind it to —
    /// and saying so is the only answer that is true at that moment
    ///
    /// it is the same shape as [`Self::NotLoaded`] one step earlier: that is a
    /// file the interpreter has not read, this is an interpreter that does not
    /// exist. both bind when the thing that is missing arrives, which is why
    /// both answer `true` to [`Self::will_bind_later`], and neither is a
    /// breakpoint the user should be shown as armed
    NoProgram {
        /// the path as the client gave it
        file: PathBuf,
        /// the line that was asked for
        ///
        /// carried so the reason can name the whole request. nothing checks it
        /// against the file: there is no interpreter to check it with, and a
        /// front end that read the file itself would be answering a question
        /// about the program from something that is not the program
        line: u32,
    },

    /// the path does not name a file on disk
    Unresolvable {
        /// the path as the client gave it
        file: PathBuf,
        /// what the filesystem said
        reason: String,
        /// whether the interpreter has code carrying exactly that filename
        ///
        /// true is the shape of a module loaded from a zip archive, a frozen
        /// module, or a string handed to `exec` — the name is real, the file
        /// is not
        loaded_under_that_name: bool,
    },

    /// the path is a file, and nothing in the process has read it as code
    ///
    /// there are two ways a file becomes bindable and neither holds: the
    /// interpreter has compiled no python from it, and django holds no parse of
    /// a template from it — it has made none, or the program has let go of
    /// every one it made
    NotLoaded {
        /// the path as the client gave it
        file: PathBuf,
        /// whether django's template machinery is loaded in this process
        ///
        /// it decides which of the two routes is worth naming. with django in
        /// the process an unloaded `.html` is a template that has not been
        /// rendered yet; without it, nothing in the process could ever have
        /// parsed one
        templates_available: bool,
    },

    /// django has parsed the template and no node of it renders at that line
    ///
    /// the analogue of [`Unbound::NoExecutableLine`], and a separate reason
    /// because "executable" is not what a template line is. django compiles a
    /// template to `Node` objects and renders each through
    /// `Node.render_annotated` — but `TextNode` **overrides** that method, so a
    /// line of nothing but literal text produces no event and cannot hold a
    /// breakpoint
    NoRenderedNode {
        /// the path as the client gave it
        file: PathBuf,
        /// the line that was asked for
        requested: u32,
        /// the last line of the template a node renders on, if it has one
        last_rendered: Option<u32>,
    },

    /// the interpreter has run code from the file, but never the file itself
    ///
    /// binding walks down from the code object the file's module compiled to,
    /// so without it only part of the file is visible — and every answer taken
    /// from a partial view is wrong in a way that looks right. so nothing is
    /// answered from one
    PartiallyLoaded {
        /// the path as the client gave it
        file: PathBuf,
    },

    /// the line is held only by code that ran before bpd attached and that
    /// nothing in the program holds now
    ///
    /// a module's body and a class body run once, at import, and are gone by
    /// the time bpd attaches to a program already running. bpd sees the whole
    /// file by compiling it again — see `ChangedSinceLoaded` for when that is
    /// refused — and a line only such a body holds is one no thread will run
    /// again, unless the module is imported again
    RanBeforeAttach {
        /// the path as the client gave it
        file: PathBuf,
        /// the line the breakpoint moved to, which is the one nothing holds
        line: u32,
    },

    /// the file is not the text the program is running
    ///
    /// after an attach, the structure of a file whose module body ran before
    /// bpd is read by compiling the file again, and that is only the program's
    /// structure if every function the program holds is one of what it
    /// compiles to. one is not, so the file was edited after the program
    /// loaded it, and every line of it would be placed against a text the
    /// program is not running
    ChangedSinceLoaded {
        /// the path as the client gave it
        file: PathBuf,
        /// the `co_qualname` of the code that is not in the file now
        function: String,
        /// its first line, as the program has it
        first_line: u32,
    },

    /// after an attach, the file could not be read or compiled to see its
    /// whole structure
    NotReadable {
        /// the path as the client gave it
        file: PathBuf,
        /// what went wrong
        reason: String,
    },

    /// the file is loaded and has no executable line at or after the one asked for
    NoExecutableLine {
        /// the path as the client gave it
        file: PathBuf,
        /// the line that was asked for
        requested: u32,
        /// the last line of that file the interpreter can stop on, if it has one
        last_executable: Option<u32>,
    },

    /// the line is not executable, and the next one that is lies inside a
    /// definition this one is not inside, or outside one this one is inside
    ///
    /// a breakpoint on a blank line, a comment or an elided `pass` moves to the
    /// next executable line — inside the same function. one that moved across a
    /// definition's edge would stop somewhere else in **time** as well as on the
    /// page: measured in the IDE, a blank line after one function's body moved
    /// to the `def` of the next, a line of the module that runs once, at
    /// import, and stopped there before either function had run. "inside" is
    /// the lines a definition's code spans, from its first line to the last
    /// line its code runs on
    CrossesADefinition {
        /// the path as the client gave it
        file: PathBuf,
        /// the line that was asked for
        requested: u32,
        /// the next executable line, which the move would have gone to
        next: u32,
        /// the qualified name of the definition whose edge lies between them
        definition: String,
        /// whether `next` is inside it, which makes the move one into it rather
        /// than out of it
        into: bool,
    },

    /// the condition does not compile
    ///
    /// nothing about the file is wrong. a breakpoint whose condition cannot be
    /// answered can never fire, so it is refused now — with the interpreter's
    /// own words — rather than at some line the user is waiting on
    ConditionInvalid {
        /// the expression as the client wrote it
        condition: String,
        /// what the interpreter said about it
        error: PythonError,
    },

    /// it waits for a breakpoint that can never hit it
    ///
    /// nothing about the file is wrong. the same rule
    /// [`Self::ConditionInvalid`] follows: a breakpoint that can never fire is
    /// refused **now**, rather than at a line somebody sits waiting on. a
    /// sequence whose first link is missing never arms anything after it, so
    /// every breakpoint in the chain is refused rather than the one that named
    /// it
    NeverArms {
        /// the breakpoint id it named
        after: u32,
        /// why that one can never arm it
        why: NoArming,
    },

    /// the file is basedpython and bpd was given no source map for this program
    ///
    /// a `.by` runs only in a build `by run` staged, whose runner compiles each
    /// module as its `.by` — and a build is found by the map beside it. with no
    /// map this program is not one, and nothing in it will ever be compiled as a
    /// `.by`; the alternative would be binding to a `.py` of the same name and
    /// hoping the lines line up, which is the identity fallback the source
    /// mapping rule exists to forbid
    NoSourceMap {
        /// the path as the client gave it
        file: PathBuf,
    },

    /// the source map has no place for that `.by`
    ///
    /// the map of a staged tree was loaded and verified, and the `.by` is not
    /// part of the build it describes — so `by run` staged nothing from it, and
    /// nothing in this program will ever be compiled as it. the reason is the
    /// map's own — see [`crate::source_map::Unmapped`]. a program run in place
    /// imports a `.by` its map does not name, one added since it started, so
    /// there a breakpoint on one waits as one on a module not imported yet does
    Unmappable {
        /// why the map could not place it
        reason: crate::source_map::Unmapped,
    },

    /// a data breakpoint named a place this program has no such name for
    ///
    /// a place is named by asking about a variable or an expression of a held
    /// frame, and the name lives in the process that minted it until a set of
    /// data breakpoints leaves it out or its dict is freed. one from another
    /// program, from before a restart, or made up is none of those
    NoSuchPlace {
        /// the id as the client gave it
        place: String,
    },

    /// the dict a data breakpoint watched has been freed
    ///
    /// told unprompted, the moment it happens: a watch on a dict that no
    /// longer exists can never fire, and leaving it reported as set would be a
    /// breakpoint bound for ever to nothing. bpd keeps no reference to a
    /// watched dict, so watching one does not keep it alive
    PlaceFreed {
        /// the place it was watching
        place: crate::watch::Place,
    },

    /// a data breakpoint asked to stop on a read
    ///
    /// cpython's dict watchers are told about mutations and never about reads,
    /// so a read cannot be seen. it is refused rather than set as a write
    /// breakpoint, which would stop on something other than what was asked
    ReadsAreNotSeen {
        /// what was asked for
        access: WatchAccess,
    },

    /// a breakpoint on an attribute's use is on a line that declares none
    ///
    /// it does not move to one that does: the next declaration is another
    /// attribute, and a breakpoint on that is not what was asked for
    DeclaresNoAttribute {
        /// the path as the client gave it
        file: PathBuf,
        /// the line that was asked for
        line: u32,
    },

    /// the object an attribute is used on cannot be read on this interpreter
    ///
    /// it is on the operand stack, whose place in a frame is measured rather
    /// than assumed, and on this build the measurement matched nothing
    OperandsNotReadable,

    /// the log message cannot be used
    LogMessageInvalid {
        /// the template as the client wrote it
        log: String,
        /// the embedded expression at fault, when one of them is
        expression: Option<String>,
        /// what is wrong with it
        reason: String,
    },
}

impl Unbound {
    /// whether this breakpoint may still bind, or is refused for good
    ///
    /// the one question a client acts on differently. DAP has a `reason` on an
    /// unverified breakpoint that is either `pending` — not bound yet, may bind
    /// later — or `failed`, and an editor is entitled to stop hoping about the
    /// second one
    ///
    /// it lives here rather than in an adapter because **which refusals are
    /// temporary is the core's fact**. an adapter that matched the one variant
    /// it happened to know about would get it wrong the moment a reason it did
    /// not know arrived, and an editor told `failed` stops hoping about a
    /// breakpoint that was about to bind
    #[must_use]
    #[expect(
        clippy::match_same_arms,
        reason = "the arms are listed one per variant **because** their bodies \
                  agree today. collapsing them into a `_` is what let a wrapped \
                  reason be classified by nobody, and it is what would let the \
                  next variant be called permanent without a decision"
    )]
    pub fn will_bind_later(&self) -> bool {
        match self {
            // there is no program, and starting one is the next thing the
            // client is going to do. this is the most temporary refusal there
            // is: nothing about the breakpoint has been examined yet
            Self::NoProgram { .. } => true,

            // the file is not loaded, and loading it is a thing that happens
            Self::NotLoaded { .. } => true,

            // and everything else is settled. **listed rather than caught**,
            // because a `_` arm would classify the next variant as permanent
            // without anybody deciding that — and the cost of being wrong is an
            // editor that stops hoping about a breakpoint which would have bound
            //
            // the file is not there, or is not a file at all
            Self::Unresolvable { .. } => false,
            // django has parsed the template already and no node renders at
            // that line. **the rule**: temporary means it binds as the program
            // keeps running, without the source changing. `NotLoaded` does —
            // an import is the program running. this needs the file itself to
            // be edited, which is not, and it is why `NoExecutableLine` below
            // is `false` on exactly the same argument — the doc on this variant
            // calls the two analogues, and they now answer alike
            //
            // this was briefly `true`, on the grounds that a parse hook was
            // kept armed for it. that said the hook was worth keeping — not that
            // this breakpoint can bind
            Self::NoRenderedNode { .. } => false,
            // only part of the file is visible, and nothing answers from a
            // partial view — see the variant's own doc
            Self::PartiallyLoaded { .. } => false,
            // a body that ran once runs again when its module is imported
            // again, and that is the program running
            Self::RanBeforeAttach { .. } => true,
            // the file has to be put back, which is the source changing
            Self::ChangedSinceLoaded { .. } => false,
            // a file that cannot be read is not read by the program running
            Self::NotReadable { .. } => false,
            // the file is loaded and has no such line
            Self::NoExecutableLine { .. } => false,
            // the file is loaded, and where its lines are does not change
            // while it runs
            Self::CrossesADefinition { .. } => false,
            // a condition that does not compile never will
            Self::ConditionInvalid { .. } => false,
            // the breakpoint it waits for can never arm it
            Self::NeverArms { .. } => false,
            // no map was given for this program
            Self::NoSourceMap { .. } => false,
            // the map is loaded and cannot place the line: its own answer, and
            // nothing arriving later changes it
            Self::Unmappable { .. } => false,
            // the log message is malformed
            Self::LogMessageInvalid { .. } => false,
            // a place is minted by asking about one, and nothing the program
            // does later makes an id it never minted into one
            Self::NoSuchPlace { .. } => false,
            // a freed dict is not coming back, and a new dict at the same
            // address is a different dict
            Self::PlaceFreed { .. } => false,
            // reads are not something a dict watcher is told about, and that
            // does not change while the program runs
            Self::ReadsAreNotSeen { .. } => false,
            // the file is loaded, and what its lines declare does not change
            // while it runs
            Self::DeclaresNoAttribute { .. } => false,
            // the interpreter does not become another build
            Self::OperandsNotReadable => false,
        }
    }
}

/// [`Unbound::NoProgram`], and what will change it
///
/// worded as a stage rather than as a failure, because that is what it is: the
/// client is answering `initialized`, and asking for a program is the next
/// thing it does. what a person must not read out of it is that the breakpoint
/// was lost — that is exactly the belief the refusal this replaced produced
fn no_program(
    formatter: &mut std::fmt::Formatter<'_>,
    file: &std::path::Path,
    line: u32,
) -> std::fmt::Result {
    write!(
        formatter,
        "no program has been started yet, so there is no interpreter to bind \
         line {line} of `{}` in. it is held exactly as it was asked for and \
         bound for real the moment one starts — a client that sends its \
         breakpoints before it asks for a program loses none of them",
        file.display()
    )
}

/// [`Unbound::NotLoaded`], which has two routes into a file and neither taken
///
/// a `.html` in a process that has django in it is a template that has not been
/// rendered yet, and that binds later. the same file in a process without
/// django is a file nothing could ever have parsed
fn not_loaded(
    formatter: &mut std::fmt::Formatter<'_>,
    file: &std::path::Path,
    templates_available: bool,
) -> std::fmt::Result {
    write!(
        formatter,
        "the interpreter has not loaded any code from `{}`. it will bind if \
         that file is imported later",
        file.display()
    )?;
    if templates_available {
        formatter.write_str(
            ". django is in this process and holds no parse of it either — none \
             yet, or none since the program let its last one go, as a loader \
             reset does when a template is edited. a template breakpoint binds \
             when django parses the template, so this one binds when something \
             renders it",
        )
    } else {
        Ok(())
    }
}

/// [`Unbound::NoRenderedNode`], and the two ways a template line reaches no node
fn no_rendered_node(
    formatter: &mut std::fmt::Formatter<'_>,
    file: &std::path::Path,
    requested: u32,
    last_rendered: Option<u32>,
) -> std::fmt::Result {
    write!(
        formatter,
        "django has parsed `{}` and no node of it renders at or after line \
         {requested}",
        file.display()
    )?;
    match last_rendered {
        Some(last) => write!(
            formatter,
            ". the last line that renders one is line {last}. a line of nothing \
             but literal text is not one of them, and neither is anything an \
             `{{% extends %}}` puts out of reach: django renders neither \
             through the method bpd watches"
        ),
        None => formatter.write_str(
            ". no line of it renders through the method bpd watches. a template \
             of nothing but literal text is one way that happens, and so is one \
             whose `{% extends %}` leaves django rendering none of its own \
             nodes",
        ),
    }
}

/// why a move across a definition's edge is refused — see
/// [`Unbound::CrossesADefinition`]
fn crosses(
    formatter: &mut std::fmt::Formatter<'_>,
    file: &std::path::Path,
    requested: u32,
    next: u32,
    definition: &str,
    into: bool,
) -> std::fmt::Result {
    let edge = if into {
        format!("is inside `{definition}`, and line {requested} is not")
    } else {
        format!("is outside `{definition}`, and line {requested} is inside it")
    };
    write!(
        formatter,
        "line {requested} of `{}` is not executable, and the next line that is, \
         {next}, {edge}. a breakpoint moves to the next executable line only inside \
         the same definitions, because across one it would stop at another time as \
         well as another place. set it on a line of the code you mean",
        file.display()
    )
}

/// [`Unbound::NoSourceMap`], and what would have produced one
fn no_source_map(
    formatter: &mut std::fmt::Formatter<'_>,
    file: &std::path::Path,
) -> std::fmt::Result {
    write!(
        formatter,
        "`{}` is basedpython source, and this program is not a basedpython \
         build: there is no `_by_sourcemap.py` beside it. a `.by` runs only in a \
         build `by run` staged, whose runner compiles each module as its `.by`, \
         so nothing in this program will ever be compiled as this file. start \
         the program with `by run --launcher` and a launcher that runs bpd, which \
         debugs the build `by run` wrote",
        file.display()
    )
}

impl std::fmt::Display for Unbound {
    #[expect(
        clippy::too_many_lines,
        reason = "one sentence per reason a breakpoint did not bind, and a \
                  reason split away from the others is one a reader compares \
                  against nothing"
    )]
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoProgram { file, line } => no_program(formatter, file, *line),
            Self::NeverArms { after, why } => write!(
                formatter,
                "it is armed only once breakpoint {after} has been hit, and \
                 {why}. a breakpoint that can never arm can never fire, so it \
                 is refused now rather than at a line somebody is waiting on"
            ),
            Self::Unresolvable {
                file,
                reason,
                loaded_under_that_name,
            } => {
                write!(
                    formatter,
                    "`{}` is not a file on disk: {reason}",
                    file.display()
                )?;
                if *loaded_under_that_name {
                    write!(
                        formatter,
                        ". the interpreter has loaded code under exactly that \
                         name, so it came from somewhere that is not the \
                         filesystem — a zip archive, a frozen module, or a \
                         string passed to `exec`. bpd binds breakpoints to \
                         files it can identify on disk, and cannot identify \
                         that one"
                    )?;
                }
                Ok(())
            }
            Self::NotLoaded {
                file,
                templates_available,
            } => not_loaded(formatter, file, *templates_available),
            Self::NoRenderedNode {
                file,
                requested,
                last_rendered,
            } => no_rendered_node(formatter, file, *requested, *last_rendered),
            Self::PartiallyLoaded { file } => write!(
                formatter,
                "the interpreter has run code from `{}` but never the file \
                 itself, so bpd has seen only part of it and cannot say where a \
                 breakpoint in it would go. a module first reached from inside \
                 a breakpoint's condition does this, because the interpreter \
                 reports no code object created while a monitoring callback is \
                 running. import it somewhere the program itself runs, or take \
                 the condition that imports it off",
                file.display()
            ),
            Self::RanBeforeAttach { file, line } => write!(
                formatter,
                "line {line} of `{}` is held only by code that ran before bpd \
                 attached — the module's body or a class body, which run once \
                 when the module is imported — and nothing in the program \
                 holds that code now. no thread will run the line unless the \
                 module is imported again, and the breakpoint binds if it is. \
                 put it in a function the program calls",
                file.display()
            ),
            Self::ChangedSinceLoaded {
                file,
                function,
                first_line,
            } => write!(
                formatter,
                "`{}` has changed since the program loaded it: `{function}`, \
                 which the program holds starting at line {first_line}, is not \
                 code the file compiles to now. bpd attached after the module \
                 ran and reads the file's structure from the file, so it \
                 cannot say which code a line of it is in. put the file back \
                 the way it was, or reload the module",
                file.display()
            ),
            Self::NotReadable { file, reason } => write!(
                formatter,
                "bpd attached after the module of `{}` ran, and reads the \
                 file's structure from the file, and {reason}",
                file.display()
            ),
            Self::NoExecutableLine {
                file,
                requested,
                last_executable,
            } => {
                write!(
                    formatter,
                    "`{}` has no executable line at or after line {requested}",
                    file.display()
                )?;
                match last_executable {
                    Some(last) => write!(formatter, ". the last one is line {last}"),
                    None => write!(formatter, ". it has no executable lines at all"),
                }
            }
            Self::CrossesADefinition {
                file,
                requested,
                next,
                definition,
                into,
            } => crosses(formatter, file, *requested, *next, definition, *into),
            Self::NoSourceMap { file } => no_source_map(formatter, file),
            Self::Unmappable { reason } => write!(formatter, "{reason}"),
            Self::ConditionInvalid { condition, error } => write!(
                formatter,
                "the condition `{condition}` does not compile: {error}. a \
                 breakpoint whose condition cannot be answered can never fire, \
                 so it is not set"
            ),
            Self::LogMessageInvalid {
                log,
                expression,
                reason,
            } => {
                write!(formatter, "the log message `{log}` cannot be used")?;
                match expression {
                    Some(expression) => {
                        write!(formatter, ": `{{{expression}}}` {reason}")
                    }
                    None => write!(formatter, ": {reason}"),
                }
            }
            Self::DeclaresNoAttribute { file, line } => write!(
                formatter,
                "line {line} of `{}` declares no attribute of a class. one that \
                 does binds a name in a class body — `b = 1`, `c: int`, a `def` — \
                 or stores through a method's first parameter, as `self.e = 1` \
                 does. a name of a module is not an attribute of a class: stop \
                 where one is written with a data breakpoint",
                file.display()
            ),
            Self::OperandsNotReadable => formatter.write_str(
                "bpd could not find where this interpreter's frames keep their \
                 operands, which is where the object an attribute is used on is \
                 read from. a breakpoint on a line, or a data breakpoint on one \
                 object's attribute, does not need it",
            ),
            Self::NoSuchPlace { .. } | Self::PlaceFreed { .. } | Self::ReadsAreNotSeen { .. } => {
                self.about_a_watch(formatter)
            }
        }
    }
}

impl Unbound {
    /// the reasons only a data breakpoint has, said apart from the rest so
    /// that each list stays one a reader can hold
    fn about_a_watch(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoSuchPlace { place } => write!(
                formatter,
                "this program has no place named `{place}`. a place is named by \
                 asking about a variable or an expression of a stopped program, \
                 and its name lasts until a set of data breakpoints leaves it out \
                 or its dict is freed"
            ),
            Self::PlaceFreed { place } => write!(
                formatter,
                "the dict it watched, holding {place}, has been freed, so nothing \
                 can write it any more and the breakpoint can never fire"
            ),
            Self::ReadsAreNotSeen { access } => write!(
                formatter,
                "it asks to stop on a {access}, and only a write can be watched: \
                 cpython's dict watchers are told about mutations and never about \
                 reads. set it to stop on a write"
            ),
            other => unreachable!("`{other:?}` is not a reason only a data breakpoint has"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "one case per reason, side by side so a missing one shows"
    )]
    fn every_unbound_reason_says_what_to_do_about_it() {
        let file = PathBuf::from("/tmp/program.py");
        let cases = [
            (
                Unbound::Unresolvable {
                    file: file.clone(),
                    reason: "Not a directory (os error 20)".to_string(),
                    loaded_under_that_name: true,
                },
                "zip archive",
            ),
            (
                Unbound::NotLoaded {
                    file: file.clone(),
                    templates_available: false,
                },
                "imported later",
            ),
            (
                Unbound::NotLoaded {
                    file: file.clone(),
                    templates_available: true,
                },
                "holds no parse of it either",
            ),
            (
                Unbound::NoRenderedNode {
                    file: file.clone(),
                    requested: 4,
                    last_rendered: Some(2),
                },
                "the last line that renders one is line 2",
            ),
            (
                Unbound::NoRenderedNode {
                    file: file.clone(),
                    requested: 4,
                    last_rendered: None,
                },
                "no line of it renders through the method bpd watches",
            ),
            (
                Unbound::PartiallyLoaded { file: file.clone() },
                "never the file itself",
            ),
            (
                Unbound::RanBeforeAttach {
                    file: file.clone(),
                    line: 3,
                },
                "line 3 of",
            ),
            (
                Unbound::ChangedSinceLoaded {
                    file: file.clone(),
                    function: "handle".to_owned(),
                    first_line: 7,
                },
                "`handle`, which the program holds starting at line 7",
            ),
            (
                Unbound::NotReadable {
                    file: file.clone(),
                    reason: "reading it failed: denied".to_owned(),
                },
                "reading it failed: denied",
            ),
            (
                Unbound::NoExecutableLine {
                    file: file.clone(),
                    requested: 40,
                    last_executable: Some(12),
                },
                "the last one is line 12",
            ),
            (
                Unbound::NoExecutableLine {
                    file: file.clone(),
                    requested: 40,
                    last_executable: None,
                },
                "no executable lines at all",
            ),
            (
                Unbound::NoSourceMap { file: file.clone() },
                "by run --launcher",
            ),
            (
                Unbound::DeclaresNoAttribute {
                    file: file.clone(),
                    line: 7,
                },
                "line 7 of `/tmp/program.py` declares no attribute",
            ),
            (
                Unbound::Unmappable {
                    reason: crate::source_map::Unmapped::NoGeneratedLine {
                        file,
                        requested: 4,
                        last_mapped: Some(2),
                    },
                },
                "the last line it generated anything for is line 2",
            ),
        ];

        for (reason, expected) in cases {
            let said = reason.to_string();
            assert!(
                said.contains("/tmp/program.py"),
                "a refusal must name the file, got {said}"
            );
            assert!(said.contains(expected), "expected {expected:?} in {said:?}");
        }
    }

    #[test]
    fn a_refused_condition_or_log_message_quotes_the_thing_that_is_wrong() {
        let cases = [
            (
                Unbound::ConditionInvalid {
                    condition: "value ==".to_string(),
                    error: PythonError {
                        kind: "SyntaxError".to_string(),
                        message: "invalid syntax".to_string(),
                        traceback: Vec::new(),
                    },
                },
                ["value ==", "SyntaxError: invalid syntax", "can never fire"],
            ),
            (
                Unbound::LogMessageInvalid {
                    log: "count is {".to_string(),
                    expression: None,
                    reason: "there is a `{` that is never closed".to_string(),
                },
                ["count is {", "never closed", "cannot be used"],
            ),
            (
                Unbound::LogMessageInvalid {
                    log: "count is {1 +}".to_string(),
                    expression: Some("1 +".to_string()),
                    reason: "does not compile: SyntaxError: invalid syntax".to_string(),
                },
                ["{1 +}", "does not compile", "cannot be used"],
            ),
        ];

        for (reason, expected) in cases {
            let said = reason.to_string();
            for wanted in expected {
                assert!(said.contains(wanted), "expected {wanted:?} in {said:?}");
            }
        }
    }

    /// every `Unbound` this test knows how to build, so the sweep below is
    /// about the enum rather than about three variants somebody picked
    #[expect(
        clippy::too_many_lines,
        reason = "one entry per variant, which is the point: a variant left out \
                  of the list is a reason the sweep never checks"
    )]
    fn every_reason() -> Vec<(Unbound, bool)> {
        use std::path::PathBuf;
        // every variant, not six of eleven. the comment used to say this and the
        // list did not do it — and `will_bind_later` had a `_` arm underneath,
        // so a new variant would have been classified permanent by nobody
        vec![
            (
                Unbound::NotLoaded {
                    file: PathBuf::from("/tmp/app.py"),
                    templates_available: false,
                },
                true,
            ),
            (
                Unbound::Unresolvable {
                    file: PathBuf::from("/tmp/app.py"),
                    reason: "no such file".to_string(),
                    loaded_under_that_name: false,
                },
                false,
            ),
            (
                Unbound::PartiallyLoaded {
                    file: PathBuf::from("/tmp/app.py"),
                },
                false,
            ),
            (
                Unbound::RanBeforeAttach {
                    file: PathBuf::from("/tmp/app.py"),
                    line: 3,
                },
                true,
            ),
            (
                Unbound::ChangedSinceLoaded {
                    file: PathBuf::from("/tmp/app.py"),
                    function: "handle".to_owned(),
                    first_line: 7,
                },
                false,
            ),
            (
                Unbound::NotReadable {
                    file: PathBuf::from("/tmp/app.py"),
                    reason: "reading it failed".to_owned(),
                },
                false,
            ),
            (
                Unbound::NoExecutableLine {
                    file: PathBuf::from("/tmp/app.py"),
                    requested: 9,
                    last_executable: Some(4),
                },
                false,
            ),
            (
                Unbound::NoSourceMap {
                    file: PathBuf::from("/src/app.by"),
                },
                false,
            ),
            (
                Unbound::Unmappable {
                    reason: crate::source_map::Unmapped::NotInTheMap {
                        file: PathBuf::from("/src/app.by"),
                    },
                },
                false,
            ),
            (
                Unbound::NoRenderedNode {
                    file: PathBuf::from("/tmp/index.html"),
                    requested: 3,
                    last_rendered: Some(9),
                },
                false,
            ),
            (
                Unbound::ConditionInvalid {
                    condition: "x ==".to_string(),
                    error: PythonError {
                        kind: "SyntaxError".to_string(),
                        message: "invalid syntax".to_string(),
                        traceback: Vec::new(),
                    },
                },
                false,
            ),
            (
                Unbound::NeverArms {
                    after: 3,
                    why: NoArming::NoSuchBreakpoint,
                },
                false,
            ),
            (
                Unbound::LogMessageInvalid {
                    log: "{x".to_string(),
                    expression: None,
                    reason: "unbalanced brace".to_string(),
                },
                false,
            ),
            (
                Unbound::NoSuchPlace {
                    place: "place-9".to_string(),
                },
                false,
            ),
            (
                Unbound::PlaceFreed {
                    place: crate::watch::Place {
                        id: "place-1".to_string(),
                        key: "x".to_string(),
                        holder: crate::watch::Holder::Dict {
                            kind: "dict".to_string(),
                            address: 0x10,
                        },
                    },
                },
                false,
            ),
            (
                Unbound::ReadsAreNotSeen {
                    access: WatchAccess::Read,
                },
                false,
            ),
            (
                Unbound::DeclaresNoAttribute {
                    file: PathBuf::from("/tmp/app.py"),
                    line: 3,
                },
                false,
            ),
            (Unbound::OperandsNotReadable, false),
        ]
    }

    #[test]
    fn every_reason_says_whether_it_is_temporary_the_way_it_was_decided() {
        for (reason, temporary) in every_reason() {
            assert_eq!(
                reason.will_bind_later(),
                temporary,
                "this is the wrong answer: {reason:?}"
            );
        }
    }
}
