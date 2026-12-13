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

/// the events cpython raises on one minor release of 3, or `None` when the
/// table was not read from that release
///
/// read out of cpython's own source at the release tags by
/// `scripts/audit_events.py` — see `catch/events.rs` for which ones. on every
/// platform: an event raised only on windows is still an event of the release,
/// and a catchpoint on it is a catchpoint that a windows run of the program
/// can reach
#[must_use]
pub fn raised_on(minor: u8) -> Option<Vec<&'static str>> {
    if !(READ_FROM..=READ_THROUGH).contains(&minor) {
        return None;
    }
    Some(
        events::EVENTS
            .iter()
            .filter(|(_, since)| *since <= minor)
            .map(|(name, _)| *name)
            .collect(),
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
pub fn covered(catchpoint: &Catchpoint, major: u8, minor: u8) -> Result<Vec<String>, Uncatchable> {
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
    let covers: Vec<String> = table
        .iter()
        .filter(|name| named.matches(name) && !NEVER_WHILE_THE_PROGRAM_RUNS.contains(name))
        .map(ToString::to_string)
        .collect();
    if covers.is_empty() {
        return Err(Uncatchable::NoSuchEvent {
            event: catchpoint.event.clone(),
            interpreter,
            nearest: nearest(&catchpoint.event, &table),
        });
    }
    Ok(covers)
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
        let refused = covered(&Catchpoint::on(1, "socket.conect"), 3, 14)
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
        let covers = covered(&Catchpoint::on(1, "socket.*"), 3, 14).expect("a real family");
        assert!(covers.iter().all(|name| name.starts_with("socket.")));
        assert!(covers.contains(&"socket.connect".to_string()));
        assert!(covers.contains(&"socket.getaddrinfo".to_string()));

        assert!(matches!(
            covered(&Catchpoint::on(1, "sockets.*"), 3, 14),
            Err(Uncatchable::NoSuchEvent { .. })
        ));
    }

    #[test]
    fn an_event_one_release_added_is_refused_on_the_release_before_it() {
        // `_posixsubprocess.fork_exec` became an audit event in 3.14 — the same
        // fact `crate::spawn::making_a_process` turns on
        let catchpoint = Catchpoint::on(1, "_posixsubprocess.fork_exec");
        assert!(covered(&catchpoint, 3, 14).is_ok());
        assert!(matches!(
            covered(&catchpoint, 3, 13),
            Err(Uncatchable::NoSuchEvent { .. })
        ));
    }

    #[test]
    fn a_release_the_table_was_not_read_from_is_refused_unless_the_name_is_custom() {
        let refused = covered(&Catchpoint::on(1, "open"), 3, READ_THROUGH + 1)
            .expect_err("the table says nothing about a release it was not read from");
        assert!(matches!(refused, Uncatchable::NoTable { .. }));
        assert_eq!(
            covered(&Catchpoint::on(1, "open").custom(), 3, READ_THROUGH + 1),
            Ok(Vec::new())
        );
    }

    #[test]
    fn a_custom_event_is_armed_without_a_table() {
        assert_eq!(
            covered(&Catchpoint::on(1, "myapp.charged").custom(), 3, 14),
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
                    covered(&catchpoint, 3, 14),
                    Err(Uncatchable::NeverWhileTheProgramRuns { .. })
                ));
            }
        }
        // and a family that holds them covers the rest of itself
        let covers = covered(&Catchpoint::on(1, "cpython.*"), 3, 14).expect("a real family");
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
