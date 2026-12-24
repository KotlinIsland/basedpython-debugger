//! catchpoints: stopping when the program **does** something
//!
//! gdb's `catch syscall`, `catch fork` and `catch exec`, said in the words
//! cpython has for it: a PEP 578 audit event. `open`, `socket.connect`,
//! `subprocess.Popen`, `import`, `exec` — every one of them is raised at the
//! moment the program asks for the thing and before it happens, so a stop there
//! is a stop with the file not yet open, the child not yet started and the
//! module's body not yet run
//!
//! a request is a [`Catchpoint`], what became of it is a [`CatchResolved`], and
//! the half of that which says nothing will stop is an [`Uncatchable`] carrying
//! why
//!
//! ## a name is checked, because nothing else checks it
//!
//! cpython has no registry of audit events. an event is a string literal at the
//! call that raises it, so `socket.conect` is a name cpython will accept from a
//! hook and never raise — and a catchpoint set on it is the breakpoint that
//! silently did not bind, which is the one thing a debugger must not report. so
//! every name is checked against [`raised_on`], a table read out of cpython's
//! own source by `scripts/audit_events.py` at each release, and one it does not
//! hold is refused with the names it does
//!
//! a program can raise events of its own through `sys.audit`, and no table has
//! those. a catchpoint says [`Catchpoint::custom`] for one, and is then armed
//! with an answer that says nothing checked the name
//!
//! ## a condition is about the event, not the frame
//!
//! a breakpoint's condition is evaluated in the frame that reached the line,
//! because that frame is the program's and its locals are the thing being
//! asked about. the frame that raises an audit event is usually not the
//! program's — `open` is raised from `pathlib`, `socket.connect` from
//! `http.client`, the open of a module's source from `importlib` — so a
//! condition read against its locals would be a condition about a library's
//! variables that happens to work on one call path and not another. what every
//! raise of an event has is the event: `event`, its name, and `args`, the tuple
//! cpython raised it with. that is the whole namespace, over the builtins

use std::fmt;

use crate::breakpoint::{Evaluation, HitCondition, Suspend};
use crate::exception::PythonError;

mod events;

pub use events::{READ_FROM, READ_THROUGH};

/// a catchpoint as the client asked for it
///
/// `deny_unknown_fields`, because every field here changes what stops: a
/// `conditon` that was quietly ignored would be a catchpoint that stops on
/// every event the client meant to filter
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Catchpoint {
    /// the client's identity for this catchpoint, echoed in every report about
    /// it
    ///
    /// its own numbering, apart from the breakpoints'. a stop names the
    /// catchpoints that decided it in a stop reason of their own, apart from
    /// the one that names breakpoints, so the two can never be read as each
    /// other
    pub id: u32,
    /// the event, exactly — `socket.connect` — or a family of them —
    /// `socket.*`, every event whose name begins `socket.` — or `*`, every
    /// event there is
    pub event: String,
    /// the program raises this event itself, through `sys.audit`, so no table
    /// of cpython's holds it
    ///
    /// off, a name the table does not hold is refused. on, it is armed and the
    /// answer says that nothing checked it
    #[serde(default)]
    pub custom: bool,
    /// a python expression that has to be true before anything happens
    ///
    /// evaluated against the **event** and nothing else: `event` is its name,
    /// `args` the tuple of arguments cpython raised it with, over the builtins.
    /// see [`crate::catch`] on why the frame is not in it
    #[serde(default)]
    pub condition: Option<String>,
    /// how many qualifying events to wait for, counted as a breakpoint counts
    /// hits — see [`HitCondition`]
    #[serde(default)]
    pub hits: Option<HitCondition>,
    /// produce a log record instead of stopping, written as a breakpoint's log
    /// message is, with `event` and `args` to put in it
    #[serde(default)]
    pub log: Option<String>,
    /// what a catch that would stop holds — the same policy a breakpoint has
    #[serde(default)]
    pub suspend: Suspend,
}

impl Catchpoint {
    /// a catchpoint that stops every time the program raises `event`
    pub fn on(id: u32, event: impl Into<String>) -> Self {
        Self {
            id,
            event: event.into(),
            custom: false,
            condition: None,
            hits: None,
            log: None,
            suspend: Suspend::Thread,
        }
    }

    /// stop only when `condition` is true of the event
    #[must_use]
    pub fn when(mut self, condition: impl Into<String>) -> Self {
        self.condition = Some(condition.into());
        self
    }

    /// stop only on the catches `hits` selects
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

    /// hold what `suspend` says when it stops
    #[must_use]
    pub const fn suspending(mut self, suspend: Suspend) -> Self {
        self.suspend = suspend;
        self
    }

    /// the program raises this one itself, so no table can check its name
    #[must_use]
    pub const fn custom(mut self) -> Self {
        self.custom = true;
        self
    }
}

/// what a catchpoint's event names, read
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Named<'a> {
    /// one event, by its whole name
    Exactly(&'a str),
    /// every event whose name begins with this, which ends in a `.` — or is
    /// empty, for `*`
    Family(&'a str),
}

impl<'a> Named<'a> {
    /// read an event as a catchpoint names it, or say why it names nothing
    ///
    /// # errors
    ///
    /// a name that is empty, holds whitespace, or holds a `*` anywhere but as
    /// the whole of its last part
    pub fn read(event: &'a str) -> Result<Self, Uncatchable> {
        let refuse = |why: &str| {
            Err(Uncatchable::NotAName {
                event: event.to_string(),
                why: why.to_string(),
            })
        };
        if event.is_empty() {
            return refuse("it is empty");
        }
        if event.chars().any(char::is_whitespace) {
            return refuse(
                "it holds whitespace, and no audit event's name does — cpython's \
                 are dotted names like `socket.connect`",
            );
        }
        if event == "*" {
            return Ok(Self::Family(""));
        }
        match event.strip_suffix('*') {
            Some(prefix) if prefix.ends_with('.') && !prefix.contains('*') && prefix.len() > 1 => {
                Ok(Self::Family(prefix))
            }
            Some(_) => refuse(
                "a `*` stands for the last part of a name and nothing else: \
                 `socket.*` is every event whose name begins `socket.`, and `*` \
                 is every event",
            ),
            None if event.contains('*') => refuse(
                "a `*` stands for the last part of a name and nothing else: \
                 `socket.*` is every event whose name begins `socket.`, and `*` \
                 is every event",
            ),
            None => Ok(Self::Exactly(event)),
        }
    }

    /// whether an event the program raised is one this names
    #[must_use]
    pub fn matches(self, raised: &str) -> bool {
        match self {
            Self::Exactly(name) => raised == name,
            Self::Family(prefix) => raised.starts_with(prefix),
        }
    }
}

/// where cpython can raise an event, as `scripts/audit_events.py` read it
/// from which build compiles the call and which preprocessor branch it is in
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Raised {
    /// on every platform cpython builds for
    Everywhere,
    /// only on windows: `winreg`, `msvcrt`, `_winapi`, `os.startfile`
    OnWindows,
    /// on every platform but windows: `_posixsubprocess`, `pty.spawn`
    OffWindows,
}

impl Raised {
    /// whether a program running on `platform` — rust's name for it, as
    /// [`Release::platform`] is — can raise it
    fn on(self, platform: &str) -> bool {
        match self {
            Self::Everywhere => true,
            Self::OnWindows => platform == "windows",
            Self::OffWindows => platform != "windows",
        }
    }
}

/// the interpreter a catchpoint is armed in
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Release<'a> {
    /// `sys.version_info.major`
    pub major: u8,
    /// `sys.version_info.minor`
    pub minor: u8,
    /// the platform it runs on, as rust names it — `windows`, `macos`,
    /// `linux` — which is the agent's own build's, and which the program cannot
    /// rebind the way it can `sys.platform`
    pub platform: &'a str,
    /// the events of [`raised_in_c_only`] that this build of cpython was
    /// compiled without — see `Uncatchable::NotInThisBuild`
    pub compiled_without: &'a [&'a str],
}

/// the events cpython raises on one minor release of 3, or `None` when the
/// table was not read from that release
///
/// read out of cpython's own source at the release tags by
/// `scripts/audit_events.py` — see `catch/events.rs` for which ones. on every
/// platform: an event raised only on windows is still an event of the
/// release, and which platforms raise it is [`covered`]'s question
#[must_use]
pub fn raised_on(minor: u8) -> Option<Vec<&'static str>> {
    if !(READ_FROM..=READ_THROUGH).contains(&minor) {
        return None;
    }
    Some(
        events::EVENTS
            .iter()
            .filter(|(_, since, _)| *since <= minor)
            .map(|(name, _, _)| *name)
            .collect(),
    )
}

/// the events of a release cpython raises only from C, on `platform`
///
/// which of them a build can raise is a question about the build: a call under
/// `#ifdef HAVE_PRLIMIT` is compiled where configure found `prlimit`, and the
/// table cannot read configure. what can be read is the build itself — an
/// event raised from C is a string literal in the binary that raises it, and
/// a build whose binaries hold no such literal was compiled without the call
#[must_use]
pub fn raised_in_c_only(minor: u8, platform: &str) -> Vec<&'static str> {
    raised_on(minor)
        .unwrap_or_default()
        .into_iter()
        .filter(|name| !events::FROM_PYTHON.contains(name) && raised_where(name).on(platform))
        .collect()
}

/// where cpython can raise an event of the table
fn raised_where(name: &str) -> Raised {
    events::EVENTS
        .iter()
        .find(|(event, _, _)| *event == name)
        .map_or_else(
            || unreachable!("`{name}` was read off the table it is looked up in"),
            |(_, _, raised)| *raised,
        )
}

/// events raised only while the interpreter starts or finalises
///
/// a catchpoint is set on a running program, after every one of these that
/// starts it has been raised and before the one that ends it is — so a
/// catchpoint on one would be reported set and never fire. read from where
/// cpython raises each: `cpython.run_*` from `Modules/main.c` and
/// `Python/pythonrun.c` as the interpreter picks what to run, and
/// `cpython._PySys_ClearAuditHooks` from `Python/sysmodule.c` as it finalises
const NEVER_WHILE_THE_PROGRAM_RUNS: &[&str] = &[
    "cpython._PySys_ClearAuditHooks",
    "cpython.run_command",
    "cpython.run_file",
    "cpython.run_interactivehook",
    "cpython.run_module",
    "cpython.run_startup",
    "cpython.run_stdin",
];

/// events cpython raises on a running program, but never where bpd holds one
///
/// each is forced by where cpython raises it, named in the reason, and each
/// has a test against a real interpreter that fails when cpython moves it —
/// `the_interpreter_state_events_never_reach_the_main_interpreters_hook` in
/// `crates/bpd_engine/tests/catchpoints.rs`. a program that raises one of
/// these names itself, through `sys.audit`, sets it with `custom`
const NOT_WHERE_BPD_HOLDS: &[(&str, &str)] = &[
    (
        "cpython.PyInterpreterState_Clear",
        "cpython raises it as an interpreter is cleared — a subinterpreter's on \
         that interpreter's own thread state, where bpd holds nothing, and the \
         main interpreter's after it has stopped calling itself initialised, when \
         there is no program left to hold (`interpreter_clear` in \
         `Python/pystate.c`)",
    ),
    (
        "cpython.PyInterpreterState_New",
        "cpython raises it only when C code creates an interpreter on a thread \
         that keeps its thread state while it does, and every way the standard \
         library has — `concurrent.interpreters` and `_interpreters` — swaps the \
         thread state out first (`_PyXI_NewInterpreter` in `Python/crossinterp.c`). \
         cpython calls no audit hook without a thread state (`sys_audit_tstate` in \
         `Python/sysmodule.c`). for C code of the program's own that creates one \
         with its thread state kept, set it with `custom`",
    ),
];

/// what a catchpoint's name covers on one interpreter, or why it covers
/// nothing
///
/// the whole decision about a **name** — the condition and the log message are
/// compiled where the interpreter is, and that is the agent's half. what is
/// returned is every event of the table it covers, sorted, or empty for a
/// custom one, which no table can say anything about
///
/// # errors
///
/// see [`Uncatchable`]
pub fn covered(catchpoint: &Catchpoint, release: Release<'_>) -> Result<Vec<String>, Uncatchable> {
    let Release {
        major,
        minor,
        platform,
        compiled_without,
    } = release;
    let named = Named::read(&catchpoint.event)?;
    let interpreter = format!("{major}.{minor}");
    if let Named::Exactly(name) = named
        && NEVER_WHILE_THE_PROGRAM_RUNS.contains(&name)
    {
        return Err(Uncatchable::NeverWhileTheProgramRuns {
            event: name.to_string(),
        });
    }
    if catchpoint.custom {
        return Ok(Vec::new());
    }
    let Some(table) = raised_on(minor).filter(|_| major == 3) else {
        return Err(Uncatchable::NoTable {
            event: catchpoint.event.clone(),
            interpreter,
        });
    };
    if let Named::Exactly(name) = named
        && let Some((_, why)) = NOT_WHERE_BPD_HOLDS.iter().find(|(event, _)| *event == name)
    {
        return Err(Uncatchable::NotWhereBpdHolds {
            event: name.to_string(),
            why: (*why).to_string(),
        });
    }
    let named_here: Vec<&str> = table
        .iter()
        .copied()
        .filter(|name| {
            named.matches(name)
                && !NEVER_WHILE_THE_PROGRAM_RUNS.contains(name)
                && !NOT_WHERE_BPD_HOLDS.iter().any(|(event, _)| event == name)
        })
        .collect();
    if named_here.is_empty() {
        return Err(Uncatchable::NoSuchEvent {
            event: catchpoint.event.clone(),
            interpreter,
            nearest: nearest(&catchpoint.event, &table),
        });
    }
    let (covers, elsewhere): (Vec<&str>, Vec<&str>) = named_here
        .into_iter()
        .partition(|name| raised_where(name).on(platform));
    if covers.is_empty() {
        return Err(Uncatchable::NotOnThisPlatform {
            event: catchpoint.event.clone(),
            platform: platform.to_string(),
            elsewhere: elsewhere.into_iter().map(ToString::to_string).collect(),
        });
    }
    let (covers, without): (Vec<&str>, Vec<&str>) = covers
        .into_iter()
        .partition(|name| !compiled_without.contains(name));
    if covers.is_empty() {
        return Err(Uncatchable::NotInThisBuild {
            event: catchpoint.event.clone(),
            interpreter,
            without: without.into_iter().map(ToString::to_string).collect(),
        });
    }
    Ok(covers.into_iter().map(ToString::to_string).collect())
}

/// the names of the table nearest to one it does not hold
///
/// the closest by edit distance when anything is close — a typo is one or two
/// characters away from what was meant — and otherwise the events of the same
/// family, which is what somebody who guessed a member's name wants to see
fn nearest(event: &str, table: &[&'static str]) -> Vec<String> {
    let wanted = event.trim_end_matches('*');
    let mut scored: Vec<(usize, &str)> = table
        .iter()
        .map(|name| (distance(wanted, name), *name))
        .collect();
    scored.sort_unstable();
    let close = 2.max(wanted.chars().count() / 5);
    let near: Vec<String> = scored
        .iter()
        .take_while(|(distance, _)| *distance <= close)
        .take(5)
        .map(|(_, name)| (*name).to_string())
        .collect();
    if !near.is_empty() {
        return near;
    }
    let family = wanted.split('.').next().unwrap_or(wanted);
    table
        .iter()
        .filter(|name| name.split('.').next() == Some(family))
        .take(12)
        .map(ToString::to_string)
        .collect()
}

/// levenshtein, over characters
fn distance(from: &str, to: &str) -> usize {
    let to: Vec<char> = to.chars().collect();
    let mut previous: Vec<usize> = (0..=to.len()).collect();
    for (row, left) in from.chars().enumerate() {
        let mut current = vec![row + 1; to.len() + 1];
        for (column, right) in to.iter().enumerate() {
            let substitution = previous[column] + usize::from(left != *right);
            current[column + 1] = substitution
                .min(previous[column + 1] + 1)
                .min(current[column] + 1);
        }
        previous = current;
    }
    previous[to.len()]
}

/// what became of one requested catchpoint
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CatchResolved {
    /// the id the client gave it
    pub id: u32,
    /// whether anything will stop, and on what
    pub arming: Arming,
}

/// whether a catchpoint is armed
///
/// closed, for the reason [`crate::Binding`] is: there is no third state
/// between "the program will be stopped when it does this" and "it will not,
/// and here is why"
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "arming", rename_all = "snake_case")]
pub enum Arming {
    /// armed, on events cpython raises
    Armed {
        /// every event of the interpreter's release this catchpoint covers —
        /// one, for an exact name — so a family's reach is said rather than
        /// implied
        covers: Vec<String>,
        /// the release whose table it was checked against
        interpreter: String,
        /// how the condition will be answered on every catch
        evaluation: Evaluation,
    },

    /// armed, on an event nothing in cpython raises
    ///
    /// what [`Catchpoint::custom`] asks for. armed because the program can
    /// raise any event it likes through `sys.audit`, and **unchecked** because
    /// nothing can say whether it does — so a catchpoint here that never fires
    /// may be one whose name the program never raises, and the answer says so
    /// rather than calling it set the way a checked one is
    Unchecked {
        /// how the condition will be answered on every catch
        evaluation: Evaluation,
    },

    /// nothing will stop, and this is why
    Refused {
        /// what stood in the way
        reason: Uncatchable,
    },
}

/// why a catchpoint is not armed
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "uncatchable", rename_all = "snake_case")]
#[non_exhaustive]
pub enum Uncatchable {
    /// there is no program yet, so there is no interpreter to check the name
    /// against or to compile the condition in
    ///
    /// **not a refusal**, for the reason [`crate::Unbound::NoProgram`] is not:
    /// a front end can be handed catchpoints before it has a program, and
    /// starting one is what arms them
    NoProgram,

    /// what it names cannot be an event's name
    NotAName {
        /// the event as the client wrote it
        event: String,
        /// what is wrong with it
        why: String,
    },

    /// cpython raises no event by that name on this release, or no event in
    /// that family
    NoSuchEvent {
        /// the event as the client wrote it
        event: String,
        /// the release whose table it was checked against
        interpreter: String,
        /// the names the table does hold that are nearest to it
        nearest: Vec<String>,
    },

    /// bpd's table of cpython's events was not read from this release
    ///
    /// using the nearest release's table instead would be guessing at what
    /// this one raises, and a guessed name is a catchpoint reported set that
    /// may never fire
    NoTable {
        /// the event as the client wrote it
        event: String,
        /// the release that is running
        interpreter: String,
    },

    /// the event is raised only while the interpreter starts or finalises, when
    /// there is no program to stop
    NeverWhileTheProgramRuns {
        /// the event
        event: String,
    },

    /// cpython raises the event on a running program, but never on a thread
    /// bpd can hold
    NotWhereBpdHolds {
        /// the event
        event: String,
        /// where cpython raises it, and why that is nowhere bpd holds
        why: String,
    },

    /// every event the name covers is raised only on other platforms
    NotOnThisPlatform {
        /// the event as the client wrote it
        event: String,
        /// the platform the program runs on, as [`Release::platform`] names it
        platform: String,
        /// the events it names, every one raised only on another platform
        elsewhere: Vec<String>,
    },

    /// every event the name covers is one this build of cpython was compiled
    /// without
    ///
    /// the call that raises it is under a configure test the build failed —
    /// `os.getxattr` is compiled where there is linux's `<sys/xattr.h>` — and
    /// the event's name is in none of the build's binaries
    NotInThisBuild {
        /// the event as the client wrote it
        event: String,
        /// the release, as `3.13`
        interpreter: String,
        /// the events it names, every one compiled out of this build
        without: Vec<String>,
    },

    /// bpd could not read this build's binaries, and so cannot say which of
    /// the events cpython raises from C it was compiled with — see
    /// [`Self::NotInThisBuild`]
    BuildUnread {
        /// what could not be read, and why
        reason: String,
    },

    /// another catchpoint of the set has this id
    ///
    /// a stop names the catchpoints that decided it by id, so two with one id
    /// would make a stop that cannot say which of them it was
    SameId,

    /// the condition does not compile
    ConditionInvalid {
        /// the expression as the client wrote it
        condition: String,
        /// what the interpreter said about it
        error: PythonError,
    },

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

impl Uncatchable {
    /// whether this catchpoint may still be armed without being asked for again
    ///
    /// only [`Self::NoProgram`]: everything else is a fact about the name, the
    /// set or the expressions, and none of them changes by itself
    #[must_use]
    pub const fn will_arm_later(&self) -> bool {
        matches!(self, Self::NoProgram)
    }
}

impl fmt::Display for Uncatchable {
    #[expect(
        clippy::too_many_lines,
        reason = "one sentence per reason a catchpoint was not armed, and a \
                  reason split away from the others is one a reader compares \
                  against nothing"
    )]
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoProgram => formatter.write_str(
                "there is no program yet. the catchpoint is checked and armed when \
                 one starts",
            ),
            Self::NotAName { event, why } => {
                write!(
                    formatter,
                    "`{event}` cannot be an audit event's name: {why}"
                )
            }
            Self::NoSuchEvent {
                event,
                interpreter,
                nearest,
            } => {
                write!(
                    formatter,
                    "cpython {interpreter} raises no audit event `{event}`, so a \
                     catchpoint on it would never stop"
                )?;
                if !nearest.is_empty() {
                    write!(
                        formatter,
                        ". the nearest it does raise: {}",
                        nearest.join(", ")
                    )?;
                }
                formatter.write_str(
                    ". an event the program raises itself through `sys.audit` is \
                     set with `custom`",
                )
            }
            Self::NoTable { event, interpreter } => write!(
                formatter,
                "bpd's table of the audit events cpython raises was read from \
                 3.{READ_FROM} through 3.{READ_THROUGH}, and this is {interpreter}. \
                 it cannot say whether {interpreter} raises `{event}`, and using \
                 another release's table would be guessing — set it with `custom` \
                 to arm it unchecked"
            ),
            Self::NeverWhileTheProgramRuns { event } => write!(
                formatter,
                "`{event}` is raised only while the interpreter starts or \
                 finalises, before there is a program to stop or after there is \
                 none, so a catchpoint on it would never stop"
            ),
            Self::NotWhereBpdHolds { event, why } => write!(
                formatter,
                "a catchpoint on `{event}` would never stop: {why}"
            ),
            Self::NotOnThisPlatform {
                event,
                platform,
                elsewhere,
            } => {
                let other = if platform == "windows" {
                    "on platforms other than windows"
                } else {
                    "on windows"
                };
                if elsewhere.len() == 1 && elsewhere[0] == *event {
                    write!(formatter, "cpython raises `{event}` only {other}")?;
                } else {
                    write!(
                        formatter,
                        "every event `{event}` names is one cpython raises only {other}: {}",
                        elsewhere.join(", ")
                    )?;
                }
                write!(
                    formatter,
                    ", and this program runs on `{platform}`, so a catchpoint on it \
                     would never stop. an event the program raises itself through \
                     `sys.audit` is set with `custom`"
                )
            }
            Self::NotInThisBuild {
                event,
                interpreter,
                without,
            } => {
                if without.len() == 1 && without[0] == *event {
                    write!(
                        formatter,
                        "this build of cpython {interpreter} was compiled without \
                         the call that raises `{event}`"
                    )?;
                } else {
                    write!(
                        formatter,
                        "this build of cpython {interpreter} was compiled without \
                         the call that raises every event `{event}` names: {}",
                        without.join(", ")
                    )?;
                }
                formatter.write_str(
                    " — the event's name is in none of its binaries — so a \
                     catchpoint on it would never stop. an event the program \
                     raises itself through `sys.audit` is set with `custom`",
                )
            }
            Self::BuildUnread { reason } => write!(
                formatter,
                "bpd reads which audit events this build of cpython can raise out \
                 of its binaries, and could not: {reason}. only a catchpoint set \
                 with `custom` is armed without that"
            ),
            Self::SameId => formatter.write_str(
                "another catchpoint of this set has the same id, and a stop names \
                 the catchpoints that decided it by id",
            ),
            Self::ConditionInvalid { condition, error } => {
                write!(
                    formatter,
                    "the condition `{condition}` does not compile: {error}"
                )
            }
            Self::LogMessageInvalid {
                log,
                expression,
                reason,
            } => match expression {
                Some(expression) => write!(
                    formatter,
                    "the log message `{log}` cannot be used: `{expression}` {reason}"
                ),
                None => write!(
                    formatter,
                    "the log message `{log}` cannot be used: {reason}"
                ),
            },
        }
    }
}

impl CatchResolved {
    /// what a catchpoint resolves to while there is no program to check it in
    #[must_use]
    pub const fn without_a_program(catchpoint: &Catchpoint) -> Self {
        Self {
            id: catchpoint.id,
            arming: Arming::Refused {
                reason: Uncatchable::NoProgram,
            },
        }
    }
}

/// a catchpoint named an event the program raised, and bpd did not stop for it
///
/// said unprompted, because the event has already gone ahead by the time
/// anyone could ask: a catchpoint that matched and did not stop, said nowhere,
/// is the breakpoint that silently did not fire
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "missed", rename_all = "snake_case")]
#[non_exhaustive]
pub enum Missed {
    /// a subinterpreter raised it
    ///
    /// bpd's monitoring, its frames and every object a condition is compiled
    /// into are the main interpreter's, and a subinterpreter's thread runs on
    /// objects of its own, so nothing is evaluated there and nothing is held.
    /// the catchpoints are the ones whose **name** covers the event; their
    /// conditions were not asked. said once per interpreter and event for each
    /// set of catchpoints, because a subinterpreter running a loop raises the
    /// same event as often as the main one does
    InASubinterpreter {
        /// every catchpoint whose name covers the event, smallest id first
        catchpoints: Vec<u32>,
        /// the event cpython raised
        event: String,
        /// the interpreter's id, as `concurrent.interpreters` numbers it
        interpreter: i64,
    },

    /// raised on a thread bpd was restarting a frame of, where it holds nothing
    ///
    /// the catchpoints are the ones whose **name** covers the event; their conditions
    /// were not asked
    WhileRestarting {
        /// every catchpoint whose name covers the event, smallest id first
        catchpoints: Vec<u32>,
        /// the event cpython raised
        event: String,
        /// the interpreter's identity for the thread that raised it
        thread: u64,
        /// whether it was a finaliser of something the frames held, run as bpd let
        /// go of it. otherwise it was another tool of the program's own, as it was
        /// told of the frames returning
        finalising: bool,
    },

    /// bpd failed, deciding whether to stop or letting the thread go after it
    /// had
    ///
    /// an error of bpd's own, never handed to the program: the program's
    /// operation goes ahead as it would have without bpd, and this is the one
    /// place the failure is said
    Failed {
        /// every catchpoint that was being decided, smallest id first
        catchpoints: Vec<u32>,
        /// the event cpython raised
        event: String,
        /// the interpreter's identity for the thread that raised it
        thread: u64,
        /// what went wrong
        error: PythonError,
        /// whether it went wrong holding the thread or letting it go, rather
        /// than deciding whether to
        holding: bool,
    },
}

impl fmt::Display for Missed {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InASubinterpreter {
                catchpoints,
                event,
                interpreter,
            } => write!(
                formatter,
                "subinterpreter {interpreter} raised `{event}`, which catchpoint \
                 {catchpoints:?} names, and bpd did not stop for it: bpd holds \
                 threads of the main interpreter only, so no condition was asked \
                 and the event went ahead. said once for each event of each \
                 interpreter until the catchpoints are set again"
            ),
            Self::WhileRestarting {
                catchpoints,
                event,
                thread,
                finalising,
            } => {
                let raised = if *finalising {
                    "it was raised by a finaliser of something the restarted frames \
                     held, which bpd was letting go of"
                } else {
                    "it was raised by another tool of the program's own, as it was told \
                     of a frame returning, and the frames were part way to where they \
                     were being sent"
                };
                write!(
                    formatter,
                    "thread {thread} raised `{event}`, which catchpoint \
                     {catchpoints:?} names, while bpd was restarting a frame of it, \
                     and bpd did not stop for it: {raised}. no condition was asked and \
                     the event went ahead"
                )
            }
            Self::Failed {
                catchpoints,
                event,
                thread,
                error,
                holding: false,
            } => write!(
                formatter,
                "bpd failed deciding catchpoint {catchpoints:?} on `{event}`, raised on \
                 thread {thread}, so it did not stop and the event went ahead as it \
                 would have without bpd: {error}"
            ),
            Self::Failed {
                catchpoints,
                event,
                thread,
                error,
                holding: true,
            } => write!(
                formatter,
                "catchpoint {catchpoints:?} decided to hold thread {thread} at \
                 `{event}`, and bpd failed holding it or letting it go: {error}. the \
                 event went ahead as it would have without bpd"
            ),
        }
    }
}

/// what a catchpoint's resolution says, as one sentence
impl fmt::Display for Arming {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Armed {
                covers,
                interpreter,
                ..
            } => match covers.as_slice() {
                [one] => write!(
                    formatter,
                    "armed on `{one}`, which cpython {interpreter} raises"
                ),
                many => write!(
                    formatter,
                    "armed on {} events cpython {interpreter} raises: {}",
                    many.len(),
                    many.join(", ")
                ),
            },
            Self::Unchecked { .. } => formatter.write_str(
                "armed and unchecked: cpython raises no event by this name, and \
                 nothing can say whether the program raises it through \
                 `sys.audit`, so a catchpoint that never stops may be one whose \
                 event never happens",
            ),
            Self::Refused { reason } => write!(formatter, "not armed: {reason}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// a release of 3 on macos, where none of the windows events are raised
    fn release(minor: u8) -> Release<'static> {
        Release {
            major: 3,
            minor,
            platform: "macos",
            compiled_without: &[],
        }
    }

    #[test]
    fn an_event_raised_only_on_another_platform_is_refused_and_a_family_covers_this_ones() {
        for name in ["winreg.OpenKey", "_winapi.CreateProcess", "os.startfile"] {
            let refused = covered(&Catchpoint::on(1, name), release(14))
                .expect_err("windows raises it and macos does not");
            assert!(
                matches!(refused, Uncatchable::NotOnThisPlatform { .. }),
                "{name}: {refused:?}"
            );
            assert!(refused.to_string().contains("only on windows"), "{refused}");
            let windows = Release {
                platform: "windows",
                compiled_without: &[],
                ..release(14)
            };
            assert!(covered(&Catchpoint::on(1, name), windows).is_ok(), "{name}");
            assert!(covered(&Catchpoint::on(1, name).custom(), release(14)).is_ok());
        }
        let refused = covered(&Catchpoint::on(1, "msvcrt.*"), release(14))
            .expect_err("every event of the family is windows'");
        assert!(refused.to_string().contains("msvcrt.locking"), "{refused}");

        // the other way: `_posixsubprocess` is built from `Modules/Setup.stdlib.in`
        // and by no windows project, and `pty` imports `termios`, which windows
        // does not build
        let windows = Release {
            platform: "windows",
            compiled_without: &[],
            ..release(14)
        };
        for name in ["_posixsubprocess.fork_exec", "pty.spawn"] {
            assert!(
                matches!(
                    covered(&Catchpoint::on(1, name), windows),
                    Err(Uncatchable::NotOnThisPlatform { .. })
                ),
                "{name}"
            );
            assert!(
                covered(&Catchpoint::on(1, name), release(14)).is_ok(),
                "{name}"
            );
        }

        // a family reaches what this platform raises, and says so in `covers`
        let os = covered(&Catchpoint::on(1, "os.*"), release(14)).expect("a real family");
        assert!(os.contains(&"os.remove".to_string()));
        assert!(!os.contains(&"os.startfile".to_string()));
        // and what both raise is everywhere, though each raises it from code of
        // its own: `os.system` has a windows and a posix implementation
        assert!(os.contains(&"os.system".to_string()));
        assert!(covered(&Catchpoint::on(1, "os.system"), windows).is_ok());
    }

    #[test]
    fn an_event_cpython_never_raises_where_bpd_holds_is_refused_with_where_it_does() {
        for (event, _) in NOT_WHERE_BPD_HOLDS {
            assert!(
                raised_on(13).is_some_and(|table| table.contains(event)),
                "`{event}` is refused as one cpython raises, so the table has to hold it"
            );
            let refused = covered(&Catchpoint::on(1, *event), release(14))
                .expect_err("cpython never raises it where bpd holds");
            assert!(
                refused.to_string().contains("Python/pystate.c")
                    || refused.to_string().contains("Python/crossinterp.c")
            );
            assert!(covered(&Catchpoint::on(1, *event).custom(), release(14)).is_ok());
            let covers =
                covered(&Catchpoint::on(1, "cpython.*"), release(14)).expect("a real family");
            assert!(!covers.contains(&(*event).to_string()));
        }
    }

    #[test]
    fn a_name_is_an_event_a_family_or_nothing() {
        assert_eq!(Named::read("open"), Ok(Named::Exactly("open")));
        assert_eq!(
            Named::read("socket.connect"),
            Ok(Named::Exactly("socket.connect"))
        );
        assert_eq!(Named::read("socket.*"), Ok(Named::Family("socket.")));
        assert_eq!(Named::read("*"), Ok(Named::Family("")));
        for bad in ["", "socket.*.x", "sock*", "*.connect", "a b", ".*"] {
            assert!(
                matches!(Named::read(bad), Err(Uncatchable::NotAName { .. })),
                "`{bad}` is not a name a catchpoint can be set on"
            );
        }
    }

    #[test]
    fn a_family_is_the_events_whose_name_begins_with_it_and_nothing_else() {
        let family = Named::Family("socket.");
        assert!(family.matches("socket.connect"));
        assert!(!family.matches("socket"));
        assert!(
            !family.matches("socketserver.x"),
            "a family is a dotted prefix, so `socket.*` is not `socketserver`"
        );
        assert!(Named::Family("").matches("anything"));
        assert!(Named::Exactly("open").matches("open"));
        assert!(!Named::Exactly("open").matches("open.x"));
    }

    #[test]
    fn a_misspelled_event_is_refused_with_the_names_cpython_does_raise() {
        let refused = covered(&Catchpoint::on(1, "socket.conect"), release(14))
            .expect_err("cpython raises no `socket.conect`");
        let Uncatchable::NoSuchEvent { nearest, .. } = &refused else {
            panic!("a misspelled name is refused as no such event, and was {refused:?}");
        };
        assert_eq!(nearest.first().map(String::as_str), Some("socket.connect"));
        let said = refused.to_string();
        assert!(said.contains("never stop"), "{said}");
        assert!(said.contains("custom"), "{said}");
    }

    #[test]
    fn a_family_covers_every_event_of_it_the_release_raises() {
        let covers = covered(&Catchpoint::on(1, "socket.*"), release(14)).expect("a real family");
        assert!(covers.iter().all(|name| name.starts_with("socket.")));
        assert!(covers.contains(&"socket.connect".to_string()));
        assert!(covers.contains(&"socket.getaddrinfo".to_string()));

        assert!(matches!(
            covered(&Catchpoint::on(1, "sockets.*"), release(14)),
            Err(Uncatchable::NoSuchEvent { .. })
        ));
    }

    #[test]
    fn an_event_one_release_added_is_refused_on_the_release_before_it() {
        // `_posixsubprocess.fork_exec` became an audit event in 3.14 — the same
        // fact `crate::spawn::making_a_process` turns on
        let catchpoint = Catchpoint::on(1, "_posixsubprocess.fork_exec");
        assert!(covered(&catchpoint, release(14)).is_ok());
        assert!(matches!(
            covered(&catchpoint, release(13)),
            Err(Uncatchable::NoSuchEvent { .. })
        ));
    }

    #[test]
    fn a_release_the_table_was_not_read_from_is_refused_unless_the_name_is_custom() {
        let refused = covered(&Catchpoint::on(1, "open"), release(READ_THROUGH + 1))
            .expect_err("the table says nothing about a release it was not read from");
        assert!(matches!(refused, Uncatchable::NoTable { .. }));
        assert_eq!(
            covered(
                &Catchpoint::on(1, "open").custom(),
                release(READ_THROUGH + 1)
            ),
            Ok(Vec::new())
        );
    }

    #[test]
    fn a_custom_event_is_armed_without_a_table() {
        assert_eq!(
            covered(&Catchpoint::on(1, "myapp.charged").custom(), release(14)),
            Ok(Vec::new())
        );
    }

    #[test]
    fn an_event_raised_only_at_startup_or_finalisation_is_refused_even_as_custom() {
        for event in NEVER_WHILE_THE_PROGRAM_RUNS {
            assert!(
                raised_on(13).is_some_and(|table| table.contains(event)),
                "`{event}` is refused as one cpython raises, so the table has to hold it"
            );
            for catchpoint in [
                Catchpoint::on(1, *event),
                Catchpoint::on(1, *event).custom(),
            ] {
                assert!(matches!(
                    covered(&catchpoint, release(14)),
                    Err(Uncatchable::NeverWhileTheProgramRuns { .. })
                ));
            }
        }
        // and a family that holds them covers the rest of itself
        let covers = covered(&Catchpoint::on(1, "cpython.*"), release(14)).expect("a real family");
        assert!(
            covers
                .iter()
                .all(|name| !NEVER_WHILE_THE_PROGRAM_RUNS.contains(&name.as_str()))
        );
    }

    #[test]
    fn the_table_holds_every_release_it_says_it_was_read_from_and_no_other() {
        for minor in READ_FROM..=READ_THROUGH {
            let table = raised_on(minor).expect("a release the table was read from");
            assert!(table.contains(&"open"));
            assert!(table.contains(&"import"));
            assert!(
                table.windows(2).all(|pair| pair[0] < pair[1]),
                "sorted and unique"
            );
        }
        assert!(raised_on(READ_FROM - 1).is_none());
        assert!(raised_on(READ_THROUGH + 1).is_none());
    }

    #[test]
    fn a_catchpoint_with_a_field_it_does_not_have_is_refused_rather_than_read_without_it() {
        let misspelled = serde_json::json!({ "id": 1, "event": "open", "conditon": "False" });
        assert!(serde_json::from_value::<Catchpoint>(misspelled).is_err());
    }
}
