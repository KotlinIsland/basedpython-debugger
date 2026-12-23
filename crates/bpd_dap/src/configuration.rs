//! the `launch.json` entry, as the client sends it
//!
//! every field here is read. a field that were parsed and ignored would be a
//! setting a user could put in their `launch.json`, see accepted, and never get
//! — which is the placeholder ban applied to configuration

use std::path::PathBuf;

use bpd_core::{Detail, Threads};

/// what a `launch` request carries
/// `Serialize` as well as `Deserialize`, and for one reason: a debugged fork is
/// a second session of the same program, and what tells a client how to start it
/// is a configuration this adapter writes. writing it out of the one it was
/// given is what makes the child's session carry the same settings as its
/// parent's — the same `stopTheWorld`, the same value bounds, and the same
/// `debugChildren`, so that a fork of a fork is debugged too
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
#[expect(
    clippy::struct_excessive_bools,
    reason = "it is a wire schema: every field is one a client writes in its \
              `launch.json`, and each is an independent yes-or-no about the \
              session. folding them into a state machine would make the \
              configuration a client writes and the one this parses two \
              different shapes"
)]
pub struct Configuration {
    /// the program to run
    ///
    /// a `launch` names one and is refused without it. an `attach` names none:
    /// the program it takes up is already running, and the one naming
    /// `processId` refuses a configuration that says how to start one
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub program: Option<PathBuf>,

    /// arguments for the program, exactly as it would receive them
    #[serde(default)]
    pub args: Vec<String>,

    /// `program` is a **launcher**: a script that runs the program being
    /// debugged as `__main__`, the way `by run`'s `_by_runner.py` does
    ///
    /// it is entered exactly as a script is. what changes is whose frames are
    /// whose: the launcher's are how the program was started, so no stack shows
    /// them, no step lands in them, and an exception the program does not catch
    /// stops in the program's outermost frame below them — what debugpy does
    /// for `runpy`'s under `python -m`. bpd knows them by the code it compiled
    /// the launcher to, never by a file name
    ///
    /// debugpy is told the same thing as a `rules` entry excluding the
    /// runner's path, which is a file-name match and also the whole of its
    /// just-my-code filter. this is narrower on purpose: it says which frames
    /// started the program, and nothing about which of the program's own frames
    /// are interesting
    #[serde(default)]
    pub launcher: bool,

    /// the interpreter to run under, resolved on `PATH` like any other command
    #[serde(default = "Configuration::python")]
    pub python: PathBuf,

    /// stay stopped before the program's first statement
    ///
    /// bpd holds every program there — it is how a breakpoint gets bound before
    /// anything runs — so this decides whether the client is *told* about it,
    /// not whether it happens
    #[serde(default)]
    pub stop_on_entry: bool,

    /// hold every thread that can be held for the duration of each stop
    ///
    /// off by default, which is bpd's own default: a stop holds one thread and
    /// the rest of the program keeps running. with it on, every stop is
    /// reported to the client as a whole-program one — and only when it really
    /// was, because a thread parked in a C call cannot be held and is named
    /// instead
    #[serde(default)]
    pub stop_the_world: bool,

    /// stop and step only in the program's own code
    ///
    /// **on by default**, which is debugpy's default and what a person stepping
    /// through their own program expects: an exception a library raises and
    /// catches is not a stop, one it raises into the program is a stop where it
    /// arrives in the program, and a step in goes through a library's code to
    /// the next function of the program's it calls. a library is a file that is
    /// not a file — a frozen module, `<string>` — or one in the standard library
    /// or a site-packages directory of the interpreter that runs the program.
    /// off stops and steps in everything
    #[serde(default = "Configuration::on")]
    pub just_my_code: bool,

    /// how much of a value to read, and what the debugger may run to read it
    ///
    /// DAP has nowhere to carry these, and they are the difference between an
    /// object graph that opens and one that reports it ran out of budget. the
    /// omission always says which bound bit, so this is the setting to change
    /// when it does
    #[serde(default)]
    pub variables: Detail,

    /// how far apart the two samples a thread census compares are taken
    ///
    /// what [`bpd_core::Progress::Still`] means: in the same place, this far
    /// apart. the default is [`Threads::SETTLE`]
    #[serde(default = "Configuration::settle_ms")]
    pub thread_settle_ms: u32,

    /// debug a child the program **forks**
    ///
    /// off by default, and deliberately not debugpy's default of on: a debugged
    /// child **stops**, and a setting that produced stopped processes without
    /// being asked for would be a debugger that hangs programs by default
    ///
    /// it needs two things of the client, and both are refused up front rather
    /// than discovered when a child is already held: the client has to support
    /// the `startDebugging` reverse request, and this adapter has to be
    /// reachable by a second connection — `bpd dap --listen`. a fork on a
    /// platform that has none is refused by the agent
    ///
    /// it covers both ways a child comes into being. a **forked** child is held
    /// at the line that forked; a child that was **exec'd** — `subprocess`,
    /// `multiprocessing` with `spawn`, django's `runserver` reloader — is a
    /// fresh interpreter and is held at its own startup, before its program has
    /// been compiled
    ///
    /// it is also the one setting a program can notice: reaching an `exec`'d
    /// child means `PYTHONPATH`, appended. see
    /// [child processes](../../../docs/development/subprocesses.md)
    #[serde(default)]
    pub debug_children: bool,

    /// where the program runs, and therefore what its standard streams are
    ///
    /// the debug console by default, which is what this adapter has always
    /// given a debuggee: pipes, forwarded as `output` events, and `/dev/null`
    /// for stdin. either terminal is the `runInTerminal` reverse request — the
    /// client starts the program in a terminal it owns, so the program has a
    /// **real** one and `isatty()` is true
    ///
    /// it is refused at `launch` unless the client said it supports that
    /// request in `initialize`, because a client that cannot be asked would
    /// leave the session waiting for an agent nothing was going to start
    #[serde(default)]
    pub console: Console,

    /// give the program the stdin `bpd dap --listen` was started with, rather
    /// than an empty one
    ///
    /// off by default, and refused over stdio, where that stdin is the protocol.
    /// what it is for is a client that started the adapter itself and gave it a
    /// stdin **for the program**: `by run --launcher` starts the launcher with
    /// the stdin of the run, which in an IDE is the run's console, and a program
    /// that calls `input()` reads what the person types there — as it would
    /// under debugpy, which runs inside the program's own process
    ///
    /// it is the client saying so rather than bpd deciding it, because only the
    /// client knows whose that stdin is: a listening adapter started from a
    /// shell, a script or a CI job holds a stream that belongs to whatever
    /// started it, and taking it without being told would be the debugger
    /// reading somebody else's input
    #[serde(default)]
    pub inherit_stdin: bool,

    /// the custom events this client reads, by the names `bpd/understands`
    /// takes
    ///
    /// the same list as that request's `events`, added to whatever it has
    /// already said, and in effect before the program runs a line. what a client
    /// names here is sent to it as data and not narrated on the console, and a
    /// launch is the one request that cannot arrive after the program has
    /// started: a client that sends its own `bpd/understands` instead has to
    /// get it in ahead of the `launch`, and one whose platform decides when its
    /// requests go out cannot promise that
    #[serde(default)]
    pub understands: Vec<String>,

    /// turn the recomposition stream on before the program runs a line
    ///
    /// what `bpd/watchRecompositions` with `on` asks, said in the request that
    /// starts the program, so that the first frame is seen whichever order the
    /// client sends the rest in. off by default, which is the agent's own: on,
    /// it reads a record off every audit event the ui runtime raises. a client
    /// turns it off, or on again, with the request
    #[serde(default)]
    pub watch_recompositions: bool,

    /// a rule per exception class, armed before the program runs a line
    ///
    /// `PyCharm`'s exception breakpoints: each one decides for its class and
    /// every subclass of it, the nearest class's rule deciding, with its own
    /// choice about a library's raise — see [`bpd_core::ExceptionClass`], whose
    /// fields these are. the same rules `bpd/setExceptionClasses` replaces
    /// later, and the same ones MCP's `set_exception_breakpoints` takes as
    /// `classes`
    ///
    /// a second way in beside `setExceptionBreakpoints` rather than through
    /// it, because an IDE's DAP layer owns that request and has no field for a
    /// class's library choice. neither replaces the other's half, and where
    /// both name a class this one decides — see
    /// [a rule per class](../../../docs/development/stepping.md#a-rule-per-class)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exception_classes: Option<Vec<bpd_core::ExceptionClass>>,

    /// the catchpoints, armed before the program runs a line
    ///
    /// the same set `bpd/setCatchpoints` replaces later, and the same one MCP's
    /// `set_catchpoints` takes. here as well as there for the reason
    /// `exceptionClasses` is: an IDE's DAP layer owns the configuration
    /// sequence and sends `configurationDone` without waiting for a request of
    /// a plugin's own, so a set sent after the launch can arrive after an
    /// `import` or an `open` in the program's first lines. each one the program
    /// refuses is said on the console, as one `bpd/setCatchpoints` held before
    /// there was a program is — see
    /// [catchpoints](../../../docs/development/catchpoints.md#over-dap-in-the-launch)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catchpoints: Option<Vec<bpd_core::Catchpoint>>,

    /// what a breakpoint's hit holds, by the location of the breakpoint
    ///
    /// `PyCharm`'s suspend policy. DAP's `SourceBreakpoint` has no field for
    /// one and an IDE's DAP layer owns `setBreakpoints`, so it is said beside
    /// the breakpoints, by the file and line a client sets one at — which is
    /// what survives the client sending a file's breakpoints again. the same
    /// set `bpd/setSuspendPolicies` replaces later. a breakpoint no policy names
    /// holds what `stopTheWorld` says, and a policy that names a line with no
    /// breakpoint waits for one — see
    /// [suspend policies](../../../docs/development/breakpoints.md#what-a-hit-holds)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suspend_policies: Option<Vec<SuspendPolicy>>,

    /// which breakpoints are on the uses of the attribute their line declares
    ///
    /// DAP's own way to say it is a breakpoint's `mode`, and an IDE's DAP layer
    /// that owns `setBreakpoints` may have no way to be given one: the intellij
    /// platform's never sends the field. so it can be said beside the
    /// breakpoints as a suspend policy is, by the place a client sets one at.
    /// the same set `bpd/setAttributeBreakpoints` replaces later — see
    /// [attribute breakpoints](../../../docs/development/dap.md#an-attribute-breakpoint-can-be-said-by-location)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attribute_breakpoints: Option<Vec<AttributeBreakpoint>>,

    /// run the program without debugging it
    ///
    /// refused rather than ignored. bpd has no path that launches a program
    /// without its agent, and a client that asked for one and got a debugged
    /// run would be measuring something it did not ask for
    #[serde(default)]
    pub no_debug: bool,
}

/// what the breakpoint at one location holds when it is hit
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SuspendPolicy {
    /// the file, spelled as the client spells it in `setBreakpoints`
    pub path: PathBuf,
    /// the line the client sets the breakpoint at
    pub line: u32,
    /// what a hit holds
    pub suspend: bpd_core::Suspend,
}

/// which uses of an attribute the breakpoint at one place stops on
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttributeBreakpoint {
    /// the file, spelled as the client spells it in `setBreakpoints`
    pub path: PathBuf,
    /// the line the client sets the breakpoint at
    pub line: u32,
    /// the column the client sets the breakpoint at, absent when it names none
    ///
    /// what tells it from a breakpoint on the line itself, which can be set on
    /// the same line and is another breakpoint
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub column: Option<u32>,
    /// the uses it stops on
    pub access: bpd_core::WatchAccess,
}

/// where a debuggee's standard streams come from
///
/// the names are the ones a `launch.json` already has for this, because a
/// person writing one has met them in every other python debugger. what the two
/// terminals differ in is the `kind` of the `runInTerminal` request, and that is
/// the client's own decision about where to put a terminal — bpd has nothing to
/// say about it beyond passing the word through
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Console {
    /// the client's debug console, which is not a terminal
    ///
    /// the program's stdout and stderr are pipes this adapter reads and
    /// forwards as `output` events, and its stdin is `/dev/null`. that is what
    /// `python program.py | client < /dev/null` gives, which is the bare run a
    /// debug console is the same shape as
    #[default]
    InternalConsole,

    /// a terminal inside the client
    IntegratedTerminal,

    /// a terminal the client opens outside itself
    ExternalTerminal,
}

impl Console {
    /// the `kind` of the `runInTerminal` request this asks for, if it asks
    ///
    /// `None` is the debug console, which is not a terminal and asks for
    /// nothing
    pub const fn kind(self) -> Option<&'static str> {
        match self {
            Self::InternalConsole => None,
            Self::IntegratedTerminal => Some("integrated"),
            Self::ExternalTerminal => Some("external"),
        }
    }
}

impl Configuration {
    /// the default of a setting that is on unless it is turned off
    const fn on() -> bool {
        true
    }

    /// the interpreter used when the configuration does not name one
    fn python() -> PathBuf {
        PathBuf::from("python3")
    }

    /// the settle interval used when the configuration does not name one
    fn settle_ms() -> u32 {
        u32::try_from(Threads::SETTLE.as_millis())
            .expect("the core's settle interval is milliseconds that fit a u32")
    }

    /// the settle interval this configuration asks for
    pub const fn settle(&self) -> std::time::Duration {
        std::time::Duration::from_millis(self.thread_settle_ms as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Configuration {
        serde_json::from_str(text).expect("the configuration is valid")
    }

    #[test]
    fn a_configuration_that_names_only_the_program_gets_the_documented_defaults() {
        let configuration = parse(r#"{"program": "/tmp/app.py"}"#);

        assert_eq!(configuration.program, Some(PathBuf::from("/tmp/app.py")));
        assert_eq!(configuration.python, PathBuf::from("python3"));
        assert!(!configuration.stop_on_entry);
        assert!(!configuration.stop_the_world);
        assert!(configuration.just_my_code, "debugpy's default");
        assert!(!configuration.inherit_stdin);
        assert!(!configuration.no_debug);
        // the debug console, which is what this adapter has always given a
        // debuggee. a default of either terminal would change what every
        // existing session's program *is*
        assert_eq!(configuration.console, Console::InternalConsole);
        assert_eq!(configuration.console.kind(), None);
        assert_eq!(configuration.variables, Detail::default());
        assert_eq!(configuration.settle(), Threads::SETTLE);
        // a client that says nothing about bpd's own events is narrated at,
        // and the ui stream is not read off a program nobody asked it of
        assert!(configuration.understands.is_empty());
        assert!(!configuration.watch_recompositions);
    }

    #[test]
    fn every_bound_on_a_value_can_be_set_from_the_launch_configuration() {
        // the omission a value carries says which bound bit and asks for a
        // larger one. a client with no way to give it a larger one would be
        // reading an instruction it cannot follow
        let configuration = parse(
            r#"{"program": "a.py",
                "variables": {"depth": 9, "children": 5, "text": 12,
                              "budget": 64, "attributes": false, "repr": true}}"#,
        );

        assert_eq!(
            configuration.variables,
            Detail {
                depth: 9,
                children: 5,
                text: 12,
                budget: 64,
                attributes: false,
                repr: true,
            }
        );
    }

    #[test]
    fn a_misspelled_bound_is_refused_rather_than_quietly_taking_its_default() {
        // the omission a value carries names a bound and asks for a larger one.
        // a `launch.json` that spells it wrong and is accepted anyway would go
        // on being cut in the same place, with the same advice, for ever
        let error = serde_json::from_str::<Configuration>(
            r#"{"program": "a.py", "variables": {"dept": 9}}"#,
        )
        .expect_err("`dept` is not a bound on a value");
        assert!(error.to_string().contains("dept"), "said {error}");
    }

    #[test]
    fn each_terminal_asks_for_the_kind_of_the_reverse_request_it_is() {
        // the word goes through to the client, which is what decides where a
        // terminal goes. a spelling the client does not know would be a
        // configuration accepted here and refused there
        assert_eq!(
            parse(r#"{"program": "a.py", "console": "integratedTerminal"}"#)
                .console
                .kind(),
            Some("integrated")
        );
        assert_eq!(
            parse(r#"{"program": "a.py", "console": "externalTerminal"}"#)
                .console
                .kind(),
            Some("external")
        );

        // and a spelling that is not one of the three is refused rather than
        // taking the default, which would be a program running somewhere the
        // user did not ask for
        let error = serde_json::from_str::<Configuration>(
            r#"{"program": "a.py", "console": "integrated"}"#,
        )
        .expect_err("`integrated` is not one of the three");
        assert!(
            error.to_string().contains("integratedTerminal"),
            "said {error}"
        );
    }

    #[test]
    fn a_configuration_with_no_program_has_none_rather_than_a_default() {
        // an attach names no program, and a launch that names none is refused
        // by the adapter — `a_launch_naming_no_program_is_refused` — so what
        // this must never do is make one up
        let configuration = serde_json::from_str::<Configuration>(r#"{"args": []}"#)
            .expect("a configuration with no program parses");
        assert_eq!(configuration.program, None);
    }
}
