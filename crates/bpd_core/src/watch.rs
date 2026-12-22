//! data breakpoints: a place that is written, rather than a line that is run
//!
//! a data breakpoint names a **place** — one key of one dict — and stops the
//! thread that writes it. the place is fixed when it is asked about: a
//! [`Target`] is resolved once, against a frame of a held thread, into a
//! [`Place`] the agent names with an id, and a [`DataBreakpoint`] is set with
//! that id. nothing is resolved again afterwards, so `a.b.c` watches `c` in the
//! dict `a.b` was at that moment, whatever `a.b` comes to mean later
//!
//! the mechanism is cpython's dict watchers, and what it cannot see is refused
//! by name rather than watched hollowly — see [`Unwatchable`]. it sees writes
//! only: a dict watcher is told about mutations and never about reads, so a
//! breakpoint that asks for [`WatchAccess::Read`] is refused when it is set

use crate::breakpoint::{Binding, HitCondition, Resolved, Unbound};
use crate::exception::PythonError;
use crate::frame::Scope;
use crate::value::Value;

/// what a data breakpoint is asked about, named from a frame of a held thread
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "target", rename_all = "snake_case")]
pub enum Target {
    /// a variable as a variables view lists it: a name of one scope of the
    /// frame, and then each step into what that name holds
    ///
    /// the steps are walked again on the live objects when this is asked, so a
    /// program that changed what a view showed is answered about what it holds
    /// now — and the [`Place`] that comes back says which key of which dict
    /// that is
    Variable {
        /// the scope the name is in
        scope: Scope,
        /// the name, as the scope holds it
        name: String,
        /// the steps from that name's value to the variable, empty for the
        /// name itself
        path: Vec<Hop>,
    },

    /// an expression, evaluated once in the frame
    ///
    /// its last step names the place: a name, `value.attribute` or
    /// `mapping[key]`. everything before that is evaluated — it is the
    /// program's own code, run by request, the way an evaluation is — and the
    /// place is whatever that evaluated to at that moment
    Expression {
        /// the expression, as the client wrote it
        expression: String,
    },
}

/// the target the way python writes it: `config.timeout`, `boxes["first"].x`
impl std::fmt::Display for Target {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Variable { name, path, .. } => {
                formatter.write_str(name)?;
                path.iter().try_for_each(|hop| write!(formatter, "{hop}"))
            }
            Self::Expression { expression } => formatter.write_str(expression),
        }
    }
}

/// one step from a value to something it holds, as a variables view takes it
///
/// each step names what it reaches the way python itself does: an attribute
/// by its name, an item of a sequence by its position, and a dict's value by
/// its key. a dict's position is not a name python has for anything — it moves
/// when an entry is taken out and put back — so a path that went by one would
/// reach whatever entry is there now rather than the one the view showed
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "hop", content = "at", rename_all = "snake_case")]
pub enum Hop {
    /// an attribute of an object, by name
    Attribute(String),
    /// an item of a list, a tuple or a set, by position
    Item(u32),
    /// the key of a mapping's nth entry, as a view shows a key that is not a
    /// `str`
    ///
    /// never stepped through: a key is not a place, and python names a dict's
    /// key by nothing but its position, which moves — see [`Unwatchable::ThroughAKey`]
    Key(u32),
    /// the value of a dict's entry under a `str` key, by the key's text
    Value(String),
}

impl std::fmt::Display for Hop {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Attribute(name) => write!(formatter, ".{name}"),
            Self::Item(index) => write!(formatter, "[{index}]"),
            Self::Key(index) => write!(formatter, "[{index}].key"),
            Self::Value(key) => write!(formatter, "[{key:?}]"),
        }
    }
}

/// one key of one dict: where a write is stored
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Place {
    /// the agent's name for this place, which a [`DataBreakpoint`] is set with
    ///
    /// opaque to a client, and only meaningful in the process that minted it.
    /// two questions that resolve to the same key of the same dict get the
    /// same id
    pub id: String,
    /// the key
    pub key: String,
    /// what the dict is
    pub holder: Holder,
}

impl std::fmt::Display for Place {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "`{}` in {}", self.key, self.holder)
    }
}

/// what holds the dict a place is a key of
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "holder", rename_all = "snake_case")]
pub enum Holder {
    /// the globals of a module
    Module {
        /// the module's `__name__`, as its globals hold it
        name: String,
    },
    /// the namespace of a frame whose locals are a dict and not a module's —
    /// a class body, or code `exec` was given a dict to run in
    Namespace {
        /// `co_qualname` of the code whose namespace it is
        function: String,
    },
    /// the `__dict__` of one object
    Instance {
        /// the object's type, qualified by its module unless that is
        /// `builtins` or `__main__`, as `PyType_GetFullyQualifiedName`
        /// writes it
        class: String,
        /// `id()` of the object, which tells two instances of one class apart
        address: u64,
    },
    /// a class's own dict, the one its `__dict__` mappingproxy shows
    Class {
        /// the class, qualified by its module
        class: String,
    },
    /// a dict that is a value of the program's
    Dict {
        /// its type, which may be a subclass of `dict`
        kind: String,
        /// `id()` of the dict
        address: u64,
    },
}

impl std::fmt::Display for Holder {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Module { name } => write!(formatter, "the globals of module `{name}`"),
            Self::Namespace { function } => write!(formatter, "the namespace of `{function}`"),
            Self::Instance { class, address } => write!(
                formatter,
                "the `__dict__` of the `{class}` object at {address:#x}"
            ),
            Self::Class { class } => write!(formatter, "the dict of class `{class}`"),
            Self::Dict { kind, address } => write!(formatter, "the `{kind}` at {address:#x}"),
        }
    }
}

/// whether a [`Target`] names a place a write can be watched at
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "watchable", rename_all = "snake_case")]
pub enum Watchable {
    /// it does, and this is the place
    Place {
        /// the key and the dict, with the id to set a breakpoint with
        place: Place,
    },
    /// it does not, and this is why
    Refused {
        /// what stands in the way
        reason: Unwatchable,
    },
}

/// why a target cannot be watched
///
/// every one of these is something cpython's dict watchers cannot see, or a
/// question that has no place for an answer. none of them is approximated: a
/// data breakpoint watching the wrong dict would be one that never fires while
/// the value it was meant for changes, which is the silent failure this
/// project exists not to have
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "unwatchable", rename_all = "snake_case")]
#[non_exhaustive]
pub enum Unwatchable {
    /// a function's local, cell or free variable
    ///
    /// since PEP 667 a function frame's locals are slots the compiled code
    /// writes directly, and `f_locals` is a proxy over them rather than a dict:
    /// there is no dict for a watcher to be told about. a cell is the same —
    /// an object of its own, with no watcher
    FunctionVariable {
        /// the name
        name: String,
        /// which scope of the function it is
        scope: Scope,
    },

    /// the scope has no such name
    NoSuchName {
        /// the scope asked about
        scope: Scope,
        /// the name asked about
        name: String,
    },

    /// a step of the path leads nowhere in the program as it is now
    ///
    /// the path was walked again on the live objects, and every thread but the
    /// held one keeps running, so what a view showed a moment ago may be gone
    Lost {
        /// the step that could not be taken
        hop: Hop,
        /// what was there instead
        found: String,
    },

    /// the object keeps no instance dict
    ///
    /// a class with `__slots__` and a type written in C store attributes in
    /// the object itself, which no dict watcher sees
    NoInstanceDict {
        /// the object's type
        class: String,
        /// the attribute asked about
        name: String,
    },

    /// a write to the attribute calls a data descriptor of the class
    ///
    /// a `property`, a `__slots__` member or any descriptor with `__set__`:
    /// `obj.name = value` runs it rather than storing under the name, so the
    /// key in `__dict__` is never written and a watch there would never fire
    Descriptor {
        /// the class whose mro holds the descriptor
        class: String,
        /// the attribute asked about
        name: String,
        /// the descriptor's type
        kind: String,
    },

    /// a write to it runs a method of the program's own class rather than
    /// storing under the key it was asked under
    ///
    /// `obj.name = value` is `type(obj).__setattr__` and `mapping[key] = value`
    /// is `type(mapping).__setitem__`. when either is the program's own, what
    /// it stores, and under which key of which dict, is whatever its code
    /// decides — a watch on the key the target named would never fire while
    /// the value it was meant for changes
    StoreOverridden {
        /// the class whose mro holds the method
        class: String,
        /// `__setattr__` or `__setitem__`
        method: String,
    },

    /// the class is immutable — a type written in C
    ///
    /// `type.__setattr__` refuses every write to one, so there is nothing a
    /// program can store there to be told about
    ImmutableType {
        /// the class
        class: String,
    },

    /// an element of a sequence
    ///
    /// cpython has watchers for dicts, and none for lists or tuples
    Element {
        /// the sequence's type
        kind: String,
    },

    /// a mapping's key, which is not somewhere anything is stored
    MappingKey,

    /// a path that goes on through a mapping's key
    ///
    /// the key is named by its position, which is the only name python has for
    /// a dict's key and is not one that stays put: an entry taken out and put
    /// back moves to the end. what is at the position now need not be what the
    /// view showed there
    ThroughAKey {
        /// the position the path named
        index: u32,
    },

    /// the mapping is not a dict
    ///
    /// only a dict's own storage reports its writes. a `mappingproxy`, a
    /// `collections.abc.Mapping` of the program's or anything else with a
    /// `__setitem__` stores wherever its own code decides
    NotADict {
        /// the mapping's type
        kind: String,
    },

    /// the key is not a `str`
    ///
    /// whether a write's key is the watched one has to be decided inside the
    /// interpreter's mutation of the dict, where running a key's `__eq__` is
    /// not allowed. only `str` keys are compared there, so only `str` keys are
    /// watched
    KeyNotStr {
        /// the key's type
        kind: String,
    },

    /// the key is a `str` of a class that hashes or compares it with code of
    /// its own
    ///
    /// which entry of a dict a key names is decided by its hash and its
    /// `__eq__`, and a class that defines either has the program's code decide
    /// it. that is not something bpd runs inside a mutation of a dict, so it
    /// could not tell a write of this key from a write of another
    KeyComparedByProgram {
        /// the key's type
        kind: String,
    },

    /// bpd could not measure, on this interpreter, something a write is read
    /// by
    ///
    /// a write is seen in the middle of cpython's mutation of a dict, where no
    /// python can run, so where it was made is read straight out of the
    /// interpreter's own structures — at offsets measured once, against values
    /// bpd already knows, rather than declared. a build those measurements do
    /// not match is one a write could not be placed on
    Unmeasured {
        /// what was not found, and what was seen instead
        reason: String,
    },

    /// the expression's last step is not a name, an attribute or a subscript
    NotAPlace {
        /// the expression, as the client wrote it
        expression: String,
        /// what its last step is
        shape: String,
    },

    /// evaluating part of the expression raised
    Raised {
        /// the part that was evaluated
        expression: String,
        /// what the interpreter raised
        error: PythonError,
    },

    /// cpython would not give bpd a dict watcher
    ///
    /// cpython allows eight per interpreter, keeps some of them for itself,
    /// and hands the rest to whatever asks first. something else in this
    /// process has taken all of them
    NoWatcher {
        /// what cpython said
        error: PythonError,
    },
}

impl std::fmt::Display for Unwatchable {
    #[expect(
        clippy::too_many_lines,
        reason = "one sentence per reason a place cannot be watched, and a \
                  reason split away from the others is one a reader compares \
                  against nothing"
    )]
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::FunctionVariable {
                name,
                scope: Scope::Local,
            } => write!(
                formatter,
                "`{name}` is a local variable of a function, and since PEP 667 a \
                 function's locals are slots of its frame rather than keys of a \
                 dict — cpython can watch a dict and nothing else. watch a global, \
                 an attribute or a dict entry instead"
            ),
            Self::FunctionVariable { name, scope } => write!(
                formatter,
                "`{name}` is a {scope} variable, which lives in a cell — an object \
                 of its own rather than a key of a dict, and cpython can watch a \
                 dict and nothing else. watch a global, an attribute or a dict \
                 entry instead"
            ),
            Self::NoSuchName { scope, name } => {
                write!(formatter, "the {scope} scope has no name `{name}`")
            }
            Self::Lost { hop, found } => write!(
                formatter,
                "`{hop}` leads nowhere in the program as it is now: {found}. every \
                 thread but the held one keeps running, so what was shown may have \
                 changed since"
            ),
            Self::NoInstanceDict { class, name } => write!(
                formatter,
                "a `{class}` keeps no instance dict — it has `__slots__` or is \
                 written in C — so `{name}` is stored in the object itself, where \
                 no dict watcher can see a write"
            ),
            Self::Descriptor { class, name, kind } => write!(
                formatter,
                "`{name}` is a `{kind}` of class `{class}`, and a write to it calls \
                 that descriptor rather than storing under the name, so the key a \
                 watch would be on is never written. watch what the descriptor \
                 stores instead"
            ),
            Self::StoreOverridden { class, method } => write!(
                formatter,
                "a write to it calls `{class}.{method}`, which is the program's \
                 own code and stores wherever it decides, so no key of a dict is \
                 known to be the one written. watch what that method stores \
                 instead"
            ),
            Self::ImmutableType { class } => write!(
                formatter,
                "`{class}` is an immutable type, which refuses every attribute \
                 write, so nothing can be stored in it to be watched"
            ),
            Self::Element { kind } => write!(
                formatter,
                "an element of a `{kind}` cannot be watched: cpython has watchers \
                 for dicts and none for sequences"
            ),
            Self::MappingKey => formatter.write_str(
                "a mapping's key is not somewhere anything is stored. watch its \
                 value instead",
            ),
            Self::ThroughAKey { index } => write!(
                formatter,
                "the path goes on through the key of entry {index} of a mapping, \
                 which names it by its position, and a dict's order moves when an \
                 entry is taken out and put back — so what is at {index} now need \
                 not be what was shown there. name it with an expression instead"
            ),
            Self::NotADict { kind } => write!(
                formatter,
                "a `{kind}` is not a dict, and only a dict's own storage reports \
                 its writes. a class's `__dict__` is a mappingproxy: watch the \
                 attribute on the class instead"
            ),
            Self::KeyNotStr { kind } => write!(
                formatter,
                "the key is a `{kind}`, and only `str` keys are watched: whether a \
                 write is to the watched key is decided inside the interpreter's \
                 mutation of the dict, where a key's own `__eq__` cannot be run"
            ),
            Self::KeyComparedByProgram { kind } => write!(
                formatter,
                "the key is a `{kind}`, a `str` whose class hashes or compares it \
                 with code of its own, so which entry it names is decided by the \
                 program. bpd decides whether a write is to the watched key inside \
                 the interpreter's mutation of the dict, where that code cannot be \
                 run. watch it under a plain `str` key"
            ),
            Self::Unmeasured { reason } => formatter.write_str(reason),
            Self::NotAPlace { expression, shape } => write!(
                formatter,
                "`{expression}` ends in {shape}, which names a value rather than \
                 somewhere it is stored. a data breakpoint watches a name, \
                 `value.attribute` or `mapping[key]`"
            ),
            Self::Raised { expression, error } => {
                write!(formatter, "evaluating `{expression}` raised {error}")
            }
            Self::NoWatcher { error } => write!(
                formatter,
                "cpython would not give bpd a dict watcher ({error}). it allows \
                 eight per interpreter, keeps some for itself and gives the rest \
                 to whatever asks first, and something else in this process has \
                 taken every one"
            ),
        }
    }
}

/// a data breakpoint as the client asked for it
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DataBreakpoint {
    /// the client's identity for this breakpoint, echoed in every report about
    /// it
    pub id: u32,
    /// the [`Place::id`] it watches
    pub place: String,
    /// what kind of access stops
    #[serde(default)]
    pub access: WatchAccess,
    /// a python expression that has to be true before anything happens
    ///
    /// compiled when the breakpoint is set and evaluated in the frame the stop
    /// is made in, which is the frame that wrote — see [`crate::StopReason`]
    #[serde(default)]
    pub condition: Option<String>,
    /// how many qualifying hits to wait for
    #[serde(default)]
    pub hits: Option<HitCondition>,
}

impl DataBreakpoint {
    /// a breakpoint that stops on every write of the place
    pub fn on(id: u32, place: impl Into<String>) -> Self {
        Self {
            id,
            place: place.into(),
            access: WatchAccess::Write,
            condition: None,
            hits: None,
        }
    }

    /// stop only when `condition` is true
    #[must_use]
    pub fn when(mut self, condition: impl Into<String>) -> Self {
        self.condition = Some(condition.into());
        self
    }

    /// stop only on the hits `hits` selects
    #[must_use]
    pub const fn hitting(mut self, hits: HitCondition) -> Self {
        self.hits = Some(hits);
        self
    }

    /// stop on `access` rather than on a write
    #[must_use]
    pub const fn accessing(mut self, access: WatchAccess) -> Self {
        self.access = access;
        self
    }

    /// what a data breakpoint resolves to while there is no program
    ///
    /// a front end can be sent a set before a debuggee exists, the way DAP's
    /// configuration phase sends one. no place exists without a program to
    /// have named it, so the answer is [`Unbound::NoSuchPlace`] — the core's
    /// word for it, so that a front end does not tell a second story
    #[must_use]
    pub fn without_a_program(&self) -> Resolved {
        Resolved {
            id: self.id,
            binding: Binding::Unbound {
                reason: Unbound::NoSuchPlace {
                    place: self.place.clone(),
                },
            },
            waiting_for: None,
        }
    }
}

impl Resolved {
    /// whether this is about a data breakpoint rather than a source one
    ///
    /// the two sets are numbered by their front ends independently, so an id
    /// alone does not say which a resolution told unprompted belongs to. the
    /// binding does: a data breakpoint is told unprompted only when its dict
    /// is freed, and that is a reason no source breakpoint ever has. listed
    /// one variant at a time rather than caught, so a reason added later has
    /// to be put on one side or the other by somebody
    #[must_use]
    #[expect(
        clippy::match_same_arms,
        reason = "one arm per variant **because** a `_` would put the next \
                  variant on a side nobody chose"
    )]
    pub const fn is_of_a_watch(&self) -> bool {
        match &self.binding {
            Binding::Watching { .. } => true,
            Binding::Bound { .. }
            | Binding::BoundInTemplate { .. }
            | Binding::WatchingAttribute { .. } => false,
            Binding::Unbound { reason } => match reason {
                Unbound::NoSuchPlace { .. }
                | Unbound::PlaceFreed { .. }
                | Unbound::ReadsAreNotSeen { .. } => true,
                // a condition is compiled the same way for both kinds, so this
                // one is ambiguous — and it is only ever an answer to a set,
                // never told unprompted, so whoever asked knows which set it
                // answered
                Unbound::ConditionInvalid { .. } => false,
                Unbound::NoProgram { .. }
                | Unbound::Unresolvable { .. }
                | Unbound::NotLoaded { .. }
                | Unbound::NoRenderedNode { .. }
                | Unbound::PartiallyLoaded { .. }
                | Unbound::NoExecutableLine { .. }
                | Unbound::CrossesADefinition { .. }
                | Unbound::NeverArms { .. }
                | Unbound::NoSourceMap { .. }
                | Unbound::Unmappable { .. }
                | Unbound::LogMessageInvalid { .. }
                | Unbound::RanBeforeAttach { .. }
                | Unbound::ChangedSinceLoaded { .. }
                | Unbound::NotReadable { .. }
                | Unbound::DeclaresNoAttribute { .. }
                | Unbound::OperandsNotReadable => false,
            },
        }
    }
}

/// what kind of access a breakpoint stops on
///
/// DAP's three. a breakpoint on an attribute's use takes any of them. a data
/// breakpoint can only watch [`Self::Write`] — a dict watcher is told about
/// mutations and never about reads — and the other two are refused when it is
/// set rather than set and silent
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WatchAccess {
    /// the place is written: added, changed to another object, or removed
    #[default]
    Write,
    /// the place is read
    Read,
    /// the place is read or written
    ReadWrite,
}

impl WatchAccess {
    /// whether a use of this kind is one of them
    ///
    /// a delete is a write, as it is to a data breakpoint
    #[must_use]
    pub const fn includes(self, kind: crate::attribute::AccessKind) -> bool {
        use crate::attribute::AccessKind;
        match (self, kind) {
            (Self::ReadWrite, _)
            | (Self::Read, AccessKind::Read)
            | (Self::Write, AccessKind::Write | AccessKind::Delete) => true,
            (Self::Read, AccessKind::Write | AccessKind::Delete)
            | (Self::Write, AccessKind::Read) => false,
        }
    }
}

impl std::fmt::Display for WatchAccess {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Write => "write",
            Self::Read => "read",
            Self::ReadWrite => "read and write",
        })
    }
}

/// one write a data breakpoint saw
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Write {
    /// the place that was written
    pub place: Place,
    /// what the write did to it
    pub change: Change,
    /// what the key held just before the write
    pub before: Held,
    /// what the key held just after it
    pub after: Held,
    /// the `co_filename` of the frame that made the write
    pub file: String,
    /// the line that frame was on when it made it
    pub line: u32,
    /// `co_qualname` of the code that frame was running
    pub function: String,
}

/// what a write did to the key it was a write of
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Change {
    /// the key was not in the dict and now is
    Added,
    /// the key now holds a different object
    ///
    /// a different object and not a different value: storing the object the
    /// key already holds is not a write, on every path cpython stores by
    Modified,
    /// the key was removed — `del`, `pop`, `popitem`, `delattr`
    Deleted,
    /// the whole dict was emptied while it held the key — `clear()`, or the
    /// collector clearing a dict in a reference cycle before freeing it
    Cleared,
    /// the dict was empty and was filled with a copy of another that held the
    /// key — `{}.update(other)` takes this path
    Cloned,
}

impl std::fmt::Display for Change {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Added => "added",
            Self::Modified => "changed",
            Self::Deleted => "deleted",
            Self::Cleared => "cleared",
            Self::Cloned => "copied in",
        })
    }
}

/// what a key held at one moment of a write
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "held", rename_all = "snake_case")]
pub enum Held {
    /// the key was not in the dict
    Absent,
    /// this object, read as a value is read
    Value {
        /// what it was
        value: Box<Value>,
    },
}

/// a write of a watched place that no thread could be held for
///
/// a data breakpoint holds the thread that wrote, after the write, in the frame
/// that made it. some writes have no such frame, or are made where cpython
/// reports nothing a thread can be held at, and some cannot be told from a
/// write of another key without running the program's own code. each is
/// **said**, unprompted, rather than passed over: a data breakpoint that stayed
/// silent through a write would be telling its client that the place was not
/// written
///
/// it carries no values. what a key held is only safe to read outside the
/// mutation, and keeping the old one alive until then is keeping alive an
/// object whose last reference the program just dropped — which runs its
/// `__del__` somewhere the program never ran it
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Unheld {
    /// the data breakpoints set on the place when the write was seen
    ///
    /// none of their conditions was evaluated and none of their hits counted:
    /// both are answered in the frame that wrote, at the stop, and there was
    /// no stop
    pub breakpoints: Vec<u32>,
    /// the place
    pub place: Place,
    /// what the write did, when it is known
    ///
    /// `None` only when it is not known whether the place was written at all —
    /// see [`Unholdable::KeyUnjudged`]
    pub change: Option<Change>,
    /// the interpreter's identity for the thread that wrote
    pub thread: u64,
    /// why no thread was held
    pub why: Unholdable,
}

/// why a write of a watched place held no thread
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "unholdable", rename_all = "snake_case")]
#[non_exhaustive]
pub enum Unholdable {
    /// the thread was running no python code
    ///
    /// a thread started on a builtin — `_thread.start_new_thread(d.__setitem__,
    /// …)` — or an `atexit` handler that is one: there is no frame to hold it
    /// in, and none comes after
    NoFrame,

    /// made inside a profile or trace hook, or a `sys.monitoring` callback
    ///
    /// cpython raises no monitoring event on a thread while it runs one, so
    /// the frame that wrote can never be held, and the frame it returns to is
    /// not one bpd can name
    InsideAHook {
        /// the `co_filename` of the code that wrote, mapped as a frame's is
        file: String,
        /// the line it wrote on
        line: u32,
        /// the function that wrote
        function: String,
    },

    /// cpython refused to instrument the code that wrote, so its next
    /// instruction raises nothing a thread can be held at
    ///
    /// what arming an `INSTRUCTION` event on one code object fails with is the
    /// interpreter running out of memory for the instrumentation
    NotArmed {
        /// the `co_filename` of the code that wrote, mapped as a frame's is
        file: String,
        /// the line it wrote on
        line: u32,
        /// the function that wrote
        function: String,
        /// what cpython raised
        error: PythonError,
    },

    /// whether the key written is the place's is decided by the key's own
    /// `__eq__`
    ///
    /// a dict compares a key with a stored one of the same hash by calling
    /// `__eq__`, and a key of a class of the program's runs the program's code
    /// for it. bpd does not run the program's code inside a mutation of a dict,
    /// so whether this one wrote the place is not something it can know
    KeyUnjudged {
        /// the key's type
        kind: String,
    },
}

impl std::fmt::Display for Unheld {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let breakpoints = self
            .breakpoints
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        let thread = self.thread;
        let (why, change) = match (&self.why, self.change) {
            (Unholdable::KeyUnjudged { kind }, _) => {
                return write!(
                    formatter,
                    "a mutation of the dict that holds {} on thread {thread} used \
                     a `{kind}` key, and whether that key is this place's is \
                     decided by its own `__eq__`, which bpd does not run inside a \
                     mutation — so it cannot say whether the place was written. \
                     no thread was held for data breakpoints {breakpoints}",
                    self.place
                );
            }
            (why, Some(change)) => (why, change),
            (why, None) => unreachable!(
                "only a key bpd could not judge leaves a write's change unknown, \
                 and this one is {why:?}"
            ),
        };
        write!(formatter, "{} {change} on thread {thread}", self.place)?;
        match why {
            Unholdable::NoFrame => write!(
                formatter,
                ", which was running no python code, so there was no frame to \
                 hold it in"
            )?,
            Unholdable::InsideAHook {
                file,
                line,
                function,
            } => write!(
                formatter,
                " by `{function}` at {}, inside a profile or trace hook or a \
                 `sys.monitoring` callback, where cpython raises no event a \
                 thread can be held at",
                crate::place(file, *line)
            )?,
            Unholdable::NotArmed {
                file,
                line,
                function,
                error,
            } => write!(
                formatter,
                " by `{function}` at {}, and cpython refused to instrument that \
                 code to hold the thread at its next instruction: {error}",
                crate::place(file, *line)
            )?,
            Unholdable::KeyUnjudged { .. } => {
                unreachable!("a key bpd could not judge is said above")
            }
        }
        write!(
            formatter,
            ". no thread was held for data breakpoints {breakpoints}, and no \
             condition was evaluated"
        )
    }
}
