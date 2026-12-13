//! attaching to a python process bpd did not start, through PEP 768
//!
//! PEP 768 is a protocol between two processes with no interpreter required on
//! the attaching side: cpython publishes where its runtime structures are in a
//! table at the start of its `PyRuntime` section, a debugger writes the path of
//! a script and a flag into the main thread's state and sets a bit in its eval
//! breaker, and the interpreter runs the script at its next safe point. bpd
//! speaks it here, in rust, the way `Python/remote_debugging.c` does — so it
//! needs no python of its own, and never one matching the target
//!
//! what it writes is the same three things `sys.remote_exec` writes, in the same
//! order, and nothing else. there is no ptrace, no signal and no fallback. a
//! target this cannot attach to is refused with what stood in the way — see
//! [`Refused`] — because the alternative ways in are exactly what the project
//! does not do
//!
//! ## what runs in the target
//!
//! the script is a few lines bpd writes, like the `-c` bootstrap a launch
//! enters through: it imports the agent staged for the target's interpreter by
//! its path and hands it a file naming the endpoint and the token. neither is
//! on a command line or in an environment. both files are `0600` in a `0700`
//! directory of the user's cache, the agent deletes the handoff the moment it
//! has read it, and bpd deletes what is left once the agent has spoken
//!
//! the script runs on the **main thread**, at the next point it checks its eval
//! breaker, and only then: cpython raises the request on the main thread's
//! state and no other. a main thread inside a long C call — `time.sleep`, a
//! blocking `accept` — reaches that point when the call returns. measured: 5.5 s
//! behind a sleep of that length, 0.14 s for a busy loop. bpd waits
//! [`REACHED_WITHIN`] for it, then takes the request back and says so

#[cfg(any(target_os = "linux", test))]
mod elf;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod offsets;

#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::cell::RefCell;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::time::Instant;

#[cfg(any(target_os = "linux", target_os = "macos"))]
use bpd_core::python::InterpreterTag;
use bpd_core::python::MINIMUM_ATTACH;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use bpd_protocol::message::FromAgent;

#[cfg(target_os = "linux")]
use linux::Handle;
#[cfg(target_os = "macos")]
use macos::Handle;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use offsets::{Offsets, Prefix, Version};

#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::Listener;
use crate::launch::Debuggee;
use crate::{Error, Result};

/// how long the script is given, once the request is taken, to mark that it
/// started
///
/// the interpreter opens and runs it in the same handling of its eval breaker
/// that took the request, so this is the time to read and compile a few lines
#[cfg(any(target_os = "linux", target_os = "macos"))]
const STARTED_WITHIN: Duration = Duration::from_secs(5);

/// how many interpreters the runtime's list is walked through before it is
/// taken to be read wrongly
///
/// interpreters are created by the program and each costs megabytes, so a list
/// this long is a table of bpd's pointing at the wrong field, or a list read
/// while it was being changed, and not a program
#[cfg(any(target_os = "linux", target_os = "macos"))]
const INTERPRETERS_AT_MOST: u32 = 65_536;

/// how long the main thread is given to reach the script
///
/// the same patience a launch gives an agent to connect. a program whose main
/// thread is parked in C for longer is not one bpd can reach through PEP 768
/// until it comes back, and saying so is better than waiting without limit
pub const REACHED_WITHIN: Duration = Duration::from_secs(30);

/// how long the agent is given, once the script has started, to connect or to
/// say why it could not
#[cfg(any(target_os = "linux", target_os = "macos"))]
const ANSWERED_WITHIN: Duration = Duration::from_secs(30);

/// the bit of `eval_breaker` that asks the interpreter to look at what is
/// pending — `_PY_EVAL_PLEASE_STOP_BIT`, which `_Py_HandlePending` answers by
/// running a remote debugger script when one is pending
#[cfg(any(target_os = "linux", target_os = "macos"))]
const PLEASE_STOP: u64 = 1 << 5;

/// why bpd will not, or could not, attach
///
/// every one of these is about the **target**, the machine or this `bpd`, and
/// says what would change it. none of them leaves anything in the target: each
/// is decided before the first write, or — for the ones after it — the write
/// is taken back where it can be, and the one that cannot is named
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Refused {
    /// attaching is not built for this platform
    #[error(
        "bpd cannot attach to pid {pid}: attaching to a running process is \
         built and verified on linux and macos only, and this is {platform}. \
         launch the program under bpd instead"
    )]
    NotBuilt {
        /// what was asked for
        pid: u32,
        /// `std::env::consts::OS`
        platform: &'static str,
    },

    /// there is no such process
    #[error("there is no process with pid {pid}")]
    NoSuchProcess {
        /// what was asked for
        pid: u32,
    },

    /// the running `bpd` is not signed with the debugger entitlement
    #[error(
        "macos refused bpd a task port for pid {pid} (`task_for_pid` returned \
         {returned}), and this bpd (`{binary}`) is not signed with \
         `com.apple.security.cs.debugger`, which is what macos gives a debugger \
         one for. a released bpd carries it; a bpd built from source has to be \
         signed with it:\n    codesign --force --sign - --entitlements \
         crates/bpd/debugger.entitlements {binary}"
    )]
    NotEntitled {
        /// the target
        pid: u32,
        /// what `task_for_pid` returned
        returned: i32,
        /// the running binary
        binary: String,
    },

    /// the target has the hardened runtime and does not allow debugging
    #[error(
        "macos refused bpd a task port for pid {pid}: the program is signed \
         with the hardened runtime and without \
         `com.apple.security.get-task-allow` (code signing flags {flags:#x}), \
         and macos gives no debugger a task port for such a process, entitled \
         or not. the python.org installer's interpreter is built this way. \
         debug it by launching it under bpd, or use an interpreter that is not \
         hardened — one from uv, homebrew, pyenv or a source build"
    )]
    Hardened {
        /// the target
        pid: u32,
        /// its `csops` status flags
        flags: u32,
    },

    /// macos refused the task port for a reason this does not recognise
    #[error(
        "macos refused bpd a task port for pid {pid}: `task_for_pid` returned \
         {returned}. bpd is signed with `com.apple.security.cs.debugger` and \
         the target's code signing flags ({flags:#x}) allow debugging, so this \
         is a refusal bpd has not seen — the target may belong to another user, \
         which needs bpd to run as root"
    )]
    TaskPort {
        /// the target
        pid: u32,
        /// what `task_for_pid` returned
        returned: i32,
        /// its `csops` status flags
        flags: u32,
    },

    /// linux refused access to the target's memory
    #[error(
        "linux refused bpd access to pid {pid}: {what} failed with {error}. \
         reading and writing another process's memory is allowed when bpd \
         could ptrace it: the same user, a target that has not made itself \
         non-dumpable, and{}",
        yama_says(*yama)
    )]
    NotPermitted {
        /// the target
        pid: u32,
        /// what was being done
        what: String,
        /// what the kernel said
        error: String,
        /// `/proc/sys/kernel/yama/ptrace_scope`, where the kernel has yama
        yama: Option<u8>,
    },

    /// the target runs as somebody else
    #[error(
        "pid {pid} runs as uid {theirs} and bpd as uid {ours}. the agent and \
         the file that hands it the session's token are readable by their \
         owner and nobody else, so the target could not load them. run bpd as \
         the user the program runs as"
    )]
    AnotherUser {
        /// the target
        pid: u32,
        /// its effective uid
        theirs: u32,
        /// bpd's
        ours: u32,
    },

    /// nothing mapped into the target is a python runtime
    #[error(
        "pid {pid} is not a python process: {}",
        not_python(looked, without_offsets)
    )]
    NotPython {
        /// the target
        pid: u32,
        /// what was looked through
        looked: Looked,
        /// the ones of those with a `PyRuntime` section that does not start
        /// with the debug offsets
        without_offsets: Vec<String>,
    },

    /// the target's interpreter predates PEP 768
    #[error(
        "pid {pid} runs python {version}, and attaching to a running process \
         needs {minimum} or newer: PEP 768, which is how bpd gets in, does not \
         exist before it. bpd refuses rather than injecting by another route. \
         launch the program under bpd instead"
    )]
    TooOld {
        /// the target
        pid: u32,
        /// what it runs
        version: String,
        /// [`bpd_core::python::MINIMUM_ATTACH`]
        minimum: String,
    },

    /// the target runs a pre-release
    #[error(
        "pid {pid} runs python {version}, a pre-release. cpython fixes the layout \
         of the structures PEP 768 reads at the final release of a version, and \
         bpd knows the final layouts only. use a final release"
    )]
    PreRelease {
        /// the target
        pid: u32,
        /// what it runs
        version: String,
    },

    /// the target's minor is one this `bpd` has no layout for
    #[error(
        "pid {pid} runs python {version}, and this bpd knows where PEP 768's \
         fields are for python {known} only — the structure that holds them is \
         laid out differently in every minor version. a bpd released after \
         python {version} knows it"
    )]
    UnknownLayout {
        /// the target
        pid: u32,
        /// what it runs
        version: String,
        /// what this `bpd` knows
        known: &'static str,
    },

    /// what was read disagrees with what cpython guarantees about it
    #[error(
        "pid {pid} runs python {version}, and `_Py_DebugOffsets.{field}` reads \
         {value}, which cannot be right: it has to be {bound}. bpd's table of \
         where the fields of python {version} are is wrong for this \
         interpreter, and nothing was written to it. this is a bug in bpd"
    )]
    Inconsistent {
        /// the target
        pid: u32,
        /// what it runs
        version: String,
        /// the field
        field: &'static str,
        /// what it read
        value: u64,
        /// what it has to be
        bound: String,
    },

    /// remote debugging is switched off in the target
    #[error(
        "pid {pid} has remote debugging switched off, so the interpreter will \
         not run what a debugger hands it. it is off when the program was \
         started with `PYTHON_DISABLE_REMOTE_DEBUG` set or with `-X \
         disable-remote-debug` (with hyphens — `-X disable_remote_debug` does \
         nothing), or when python was built with `--without-remote-debug`. \
         start it without them"
    )]
    Disabled {
        /// the target
        pid: u32,
    },

    /// the interpreter has no main thread to run the script on
    #[error(
        "pid {pid} has no main thread state: its interpreter is starting up or \
         shutting down. try again once it is running"
    )]
    NoMainThread {
        /// the target
        pid: u32,
    },

    /// the target has the same python but no agent was built for it
    #[error("{reason}")]
    NoAgent {
        /// what [`crate::agent`] said
        reason: String,
    },

    /// the files the script is handed are too far down to name
    #[error(
        "the attach script would be `{}`, which is {} bytes, and cpython holds \
         the path of a remote debugger script in a buffer of 512 including its \
         terminator. set `XDG_CACHE_HOME` to a shorter directory",
        path.display(), length
    )]
    PathTooLong {
        /// the script
        path: PathBuf,
        /// its length in bytes
        length: usize,
    },

    /// a write into the target failed
    #[error("bpd could not write the {what} into pid {pid}: {error}")]
    Write {
        /// the target
        pid: u32,
        /// which write
        what: &'static str,
        /// what failed
        error: String,
    },

    /// a read of the target failed after it had been opened
    #[error("bpd could not read pid {pid}'s {what}: {error}")]
    Read {
        /// the target
        pid: u32,
        /// what was being read
        what: &'static str,
        /// what failed
        error: String,
    },

    /// the main thread did not reach python in time, and the request was
    /// taken back
    #[error(
        "the main thread of pid {pid} did not run python for {}s, and the \
         interpreter runs a debugger's script on the main thread and nowhere \
         else. it is most likely inside a long C call — a sleep, a blocking \
         read, a lock. the request was taken back and nothing was left in the \
         program. attach again once its main thread is running python",
        within.as_secs()
    )]
    NotReached {
        /// the target
        pid: u32,
        /// how long was waited
        within: Duration,
    },

    /// a request still pending could not be taken back
    #[error(
        "the main thread of pid {pid} did not run python in time, and bpd could not \
         take its request back: deleting the handoff failed with {error}"
    )]
    Withdraw {
        /// the target
        pid: u32,
        /// what failed
        error: String,
    },

    /// the program runs a basedpython build, and the map it runs with is not
    /// one bpd can use
    ///
    /// refused rather than debugged without it, as a launch out of a build with
    /// a map it cannot trust is: every `.by` location would be refused or
    /// wrong, and nothing would say why
    #[error(
        "pid {pid} runs a basedpython build, and bpd cannot use its source map: {why}. {}",
        given_back.as_ref().map_or_else(
            || "the program was given back as it was".to_owned(),
            |failed| format!("giving the program back failed too: {failed}"),
        )
    )]
    Unmapped {
        /// the target
        pid: u32,
        /// what is wrong with the map, and every cause under it
        why: String,
        /// what went wrong giving the program back, if anything did
        given_back: Option<String>,
    },

    /// the script ran and the agent refused, or failed to start
    #[error("bpd's agent could not start in pid {pid}: {reason}")]
    InTarget {
        /// the target
        pid: u32,
        /// what the agent said, or the exception the script caught
        reason: String,
    },

    /// a request is already waiting in the target
    #[error(
        "a request to run a debugger's script is already waiting in pid {pid}: \
         another bpd, or another debugger, is attaching to it now. bpd will not \
         write over it. try again once that attach has finished"
    )]
    Busy {
        /// the target
        pid: u32,
    },

    /// the interpreter ran a script other than bpd's
    #[error(
        "pid {pid} took a request to run another debugger's script, not bpd's: \
         something wrote its own over bpd's before the interpreter took it, so \
         bpd's never ran. try again once that debugger has finished"
    )]
    Superseded {
        /// the target
        pid: u32,
    },

    /// the interpreter took the request and the script did not start
    #[error(
        "pid {pid}'s interpreter took bpd's request and did not run bpd's script \
         within {}s. a program can forbid it — an audit hook of its own that \
         refuses `cpython.remote_debugger_script`, which cpython reports on the \
         program's stderr — and that is what this looks like. launch the program \
         under bpd instead",
        within.as_secs()
    )]
    NotRun {
        /// the target
        pid: u32,
        /// how long it was given
        within: Duration,
    },

    /// the agent connected and then said nothing
    #[error(
        "pid {pid}'s agent connected to bpd and said neither that it was attached \
         nor why not within {}s. bpd hung up, and the agent gives the program back \
         once it sees that",
        within.as_secs()
    )]
    Unfinished {
        /// the target
        pid: u32,
        /// how long it was given
        within: Duration,
    },

    /// the script started and said nothing in time
    #[error(
        "pid {pid} started bpd's attach script and neither connected nor said \
         why within {}s",
        within.as_secs()
    )]
    Silent {
        /// the target
        pid: u32,
        /// how long was waited
        within: Duration,
    },

    /// the target ended while bpd was attaching
    #[error("pid {pid} ended while bpd was attaching to it")]
    Exited {
        /// the target
        pid: u32,
    },
}

fn yama_says(yama: Option<u8>) -> String {
    match yama {
        None | Some(0) => " — since none of those is in the way — `CAP_SYS_PTRACE`".to_owned(),
        Some(1) => " yama's `ptrace_scope` is 1 here, which allows it only for a \
                    descendant of bpd or a process that has opted in with \
                    `prctl(PR_SET_PTRACER, ...)`. run bpd with `CAP_SYS_PTRACE` \
                    or as root, or set `kernel.yama.ptrace_scope` to 0"
            .to_owned(),
        Some(2) => " yama's `ptrace_scope` is 2 here, which allows it only with \
                    `CAP_SYS_PTRACE`. run bpd with it, or as root"
            .to_owned(),
        Some(scope) => format!(
            " yama's `ptrace_scope` is {scope} here, which allows it to nobody, \
             root included, until the machine is rebooted"
        ),
    }
}

/// what a search of a process for a python runtime looked through, when it
/// found none
///
/// every image mapped from a file is looked in, whatever it is called: an
/// interpreter is named by whoever built or embedded it, and a static build
/// renamed to `myserver` holds its runtime in the executable
#[derive(Debug, Default)]
pub struct Looked {
    /// how many images were looked in
    pub images: usize,
    /// the ones that could not be read, each with why
    pub unreadable: Vec<(String, String)>,
}

fn not_python(looked: &Looked, without_offsets: &[String]) -> String {
    if !without_offsets.is_empty() {
        return format!(
            "{} holds a `PyRuntime` section that does not begin with the debug \
             offsets cpython has written there since 3.13. attaching needs python \
             {}.{} or newer",
            without_offsets.join(", "),
            MINIMUM_ATTACH.major,
            MINIMUM_ATTACH.minor
        );
    }
    if !looked.unreadable.is_empty() {
        let unreadable = looked
            .unreadable
            .iter()
            .map(|(image, why)| format!("`{image}` ({why})"))
            .collect::<Vec<_>>()
            .join(", ");
        return format!(
            "bpd looked in every image it maps — {} — and none it could read \
             holds a `PyRuntime` section, but {unreadable} could not be read. \
             if python is among those, that is why it was not found",
            images(looked.images)
        );
    }
    if looked.images == 0 {
        return "nothing is mapped into it from a file".to_owned();
    }
    format!(
        "bpd looked in every image it maps — {} — and none holds a \
         `PyRuntime` section, which every cpython interpreter has",
        images(looked.images)
    )
}

fn images(count: usize) -> String {
    if count == 1 {
        "1 image".to_owned()
    } else {
        format!("{count} images")
    }
}

/// what stands in the way of this bpd attaching to **any** process, before
/// one is named
///
/// `None` when nothing does. whether one given process can be attached to is
/// known only by trying — its interpreter, its environment, its owner — and
/// [`attach`] says which of those stood in the way when one did
pub fn unable() -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        (!macos::entitled()).then(|| {
            let binary = std::env::current_exe()
                .map_or_else(|_| "bpd".to_string(), |path| path.display().to_string());
            format!(
                "this bpd (`{binary}`) is not signed with \
                 `com.apple.security.cs.debugger`, and macos gives a task port for \
                 another process to nothing else. a released bpd carries it; a bpd \
                 built from source has to be signed with it:\n    codesign --force \
                 --sign - --entitlements crates/bpd/debugger.entitlements {binary}"
            )
        })
    }
    #[cfg(target_os = "linux")]
    {
        let scope = std::fs::read_to_string("/proc/sys/kernel/yama/ptrace_scope")
            .ok()
            .and_then(|text| text.trim().parse::<u8>().ok());
        scope.filter(|scope| *scope >= 3).map(|scope| {
            format!(
                "yama's `ptrace_scope` is {scope} here, which lets no process read \
                 another's memory, root included, until the machine is rebooted"
            )
        })
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        Some(format!(
            "attaching is not built on {}: bpd attaches on linux and macos",
            std::env::consts::OS
        ))
    }
}

/// attach to `pid` and hand back a debuggee that is **running**
///
/// nothing is held. the program was running before bpd arrived and goes on
/// running: breakpoints are set on it the way they are set on any running
/// program, and a pause stops it. holding it on arrival would stop a program
/// somebody is using at a place nobody chose
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn attach(pid: u32) -> Result<Debuggee> {
    attach_with(pid, &crate::agent::default_cache()?)
}

/// attaching is not built here, and this says so naming the process
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn attach(pid: u32) -> Result<Debuggee> {
    Err(Error::Attach(Refused::NotBuilt {
        pid,
        platform: std::env::consts::OS,
    }))
}

/// the same, staging the agent into a cache directory of the caller's choosing
///
/// the files handed to the target go in an `attach` directory beside it
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn attach_with(pid: u32, cache: &Path) -> Result<Debuggee> {
    let signed = i32::try_from(pid).map_err(|_| Refused::NoSuchProcess { pid })?;
    let handle = open(signed)?;
    let target = Target::read(pid, &handle)?;

    let theirs = handle.uid().map_err(|error| Refused::Read {
        pid,
        what: "owner",
        error,
    })?;
    let ours = rustix::process::geteuid().as_raw();
    if theirs != ours {
        return Err(Refused::AnotherUser { pid, theirs, ours }.into());
    }

    let artifact = crate::agent::artifact_for_tag(target.tag, &target.version.to_string())
        .map_err(|error| match error {
            Error::LocateAgent { reason } => Error::Attach(Refused::NoAgent { reason }),
            other => other,
        })?;
    let staged = crate::agent::stage_artifact(cache, &artifact)?;
    let hook = crate::agent::stage_child_hook()?;
    let agent = staged.module();

    // a request already waiting is another debugger's — another bpd, or
    // `sys.remote_exec` — and writing over it would leave that debugger waiting
    // for a script that never runs. the check and the write are two operations,
    // as everything across processes is here, and the read back after the
    // request is taken catches the one this misses
    if target.pending(&handle)? {
        return Err(Refused::Busy { pid }.into());
    }
    let listener = Listener::bind()?;
    let files = Files::write(cache, &listener, &agent, hook.python_path())?;

    // recorded before the request is written, so that a signal ending bpd at
    // any moment after it finds a request to take back — see [`abandon`]
    let handle = std::sync::Arc::new(handle);
    let outstanding = Outstanding::record(InFlight {
        handle: std::sync::Arc::clone(&handle),
        pid,
        pending_at: target.thread + target.offsets.pending_call,
        script_at: target.thread + target.offsets.script_path,
        script: files.script.as_os_str().as_encoded_bytes().to_vec(),
        handoff: files.handoff.clone(),
        directory: files.directory.path().to_path_buf(),
    });
    target.request(&handle, &files.script)?;
    let answered = files.answered(pid, &handle, &target, &listener);
    drop(outstanding);
    let (session, loaded) = answered?;

    let mut debuggee = crate::launch::attached_to(listener, session);
    match mapped(&loaded) {
        Ok(None) => {}
        Ok(Some(map)) => debuggee.map_sources(map)?,
        Err(why) => {
            // nothing the person set can have fired yet: nothing is set. so
            // what the program says between the agent arriving and leaving is
            // a spawn or a fork at most, of a session that is not going to be
            let mut aside = crate::launch::Aside::new();
            let given_back = debuggee
                .detach(&mut aside)
                .err()
                .map(|error| error.to_string());
            return Err(Refused::Unmapped {
                pid,
                why,
                given_back,
            }
            .into());
        }
    }
    Ok(debuggee)
}

/// the map an attached program runs with, loaded and checked as a launch's is
///
/// the agent reports where the module came from, and nothing more. the file it
/// names has to be a map by name, in the directory a launch would have found it
/// in, and absolute: a relative one was imported against a working directory
/// the program may since have left
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn mapped(
    loaded: &bpd_core::source_map::LoadedMap,
) -> std::result::Result<Option<bpd_core::SourceMap>, String> {
    use bpd_core::source_map::{LoadedMap, MAP_FILENAME, MAP_MODULE};

    let file = match loaded {
        LoadedMap::Nothing => return Ok(None),
        LoadedMap::Unplaced { why } => return Err(why.clone()),
        LoadedMap::From(file) => file,
    };
    if !file.is_absolute() {
        return Err(format!(
            "its `{MAP_MODULE}` module was imported from `{}`, a relative path, and the \
             directory it is relative to is not known",
            file.display()
        ));
    }
    let directory = file
        .parent()
        .filter(|_| file.file_name() == Some(std::ffi::OsStr::new(MAP_FILENAME)))
        .ok_or_else(|| {
            format!(
                "its `{MAP_MODULE}` module was imported from `{}`, which is not a \
                 `{MAP_FILENAME}` that `by run` wrote",
                file.display()
            )
        })?;
    bpd_core::SourceMap::load(directory)
        .map(Some)
        .map_err(|error| {
            let mut said = error.to_string();
            let mut cause = std::error::Error::source(&error);
            while let Some(under) = cause {
                said.push_str(": ");
                said.push_str(&under.to_string());
                cause = under.source();
            }
            said
        })
}

/// a request bpd has written into a program and whose attach has not ended
#[cfg(any(target_os = "linux", target_os = "macos"))]
struct InFlight {
    handle: std::sync::Arc<Handle>,
    pid: u32,
    /// where the main thread's pending flag is
    pending_at: u64,
    /// where its script path is, and what bpd wrote there
    script_at: u64,
    script: Vec<u8>,
    handoff: PathBuf,
    directory: PathBuf,
}

/// every attach this process has under way
///
/// a `bpd attach` interrupted while the program's main thread is in a long C
/// call ended with its request still pending and its files on disk: the main
/// thread woke, ran the script and found nobody listening. the signal that
/// ends bpd is handled — see `bpd::signals` — and calls [`abandon`] first
#[cfg(any(target_os = "linux", target_os = "macos"))]
static IN_FLIGHT: std::sync::Mutex<Vec<(u64, InFlight)>> = std::sync::Mutex::new(Vec::new());

/// the entry an attach recorded, taken out when it ends however it ends
#[cfg(any(target_os = "linux", target_os = "macos"))]
struct Outstanding(u64);

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl Outstanding {
    fn record(in_flight: InFlight) -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        in_flight_list().push((id, in_flight));
        Self(id)
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl Drop for Outstanding {
    fn drop(&mut self) {
        in_flight_list().retain(|(id, _)| *id != self.0);
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn in_flight_list() -> std::sync::MutexGuard<'static, Vec<(u64, InFlight)>> {
    // a poisoned list is one an attach panicked holding, and what is in it is
    // still every request there is to take back
    IN_FLIGHT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// take back every request an attach of this process has under way, because
/// bpd is about to end
///
/// the handoff goes first, so a request the interpreter takes in the moment
/// before the flag is cleared runs a script that finds no handoff and does
/// nothing. then the pending flag, then the directory. what failed is said on
/// bpd's own stderr, which is all that is left: bpd is ending
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn abandon() {
    for (_, in_flight) in in_flight_list().drain(..) {
        let mut failures = Vec::new();
        if let Err(error) = std::fs::remove_file(&in_flight.handoff)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            failures.push(format!("its handoff could not be deleted: {error}"));
        }
        // only a request that is still bpd's: one another debugger wrote after
        // the interpreter took bpd's is that debugger's to take back
        let mut path = vec![0_u8; in_flight.script.len() + 1];
        let ours = in_flight
            .handle
            .read(in_flight.script_at, &mut path)
            .is_ok()
            && path[..in_flight.script.len()] == in_flight.script[..]
            && path[in_flight.script.len()] == 0;
        if ours
            && let Err(error) = in_flight
                .handle
                .write(in_flight.pending_at, &0_i32.to_ne_bytes())
        {
            failures.push(format!("its pending flag could not be cleared: {error}"));
        }
        if let Err(error) = std::fs::remove_dir_all(&in_flight.directory)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            failures.push(format!(
                "`{}` could not be deleted: {error}",
                in_flight.directory.display()
            ));
        }
        if !failures.is_empty() {
            #[expect(
                clippy::print_stderr,
                reason = "bpd is ending on a signal and its stderr is the only \
                          place left to say it"
            )]
            {
                eprintln!(
                    "bpd: the attach to pid {} was interrupted, and taking its request \
                     back failed: {}",
                    in_flight.pid,
                    failures.join("; ")
                );
            }
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn open(pid: i32) -> Result<Handle, Refused> {
    #[cfg(target_os = "linux")]
    return linux::open(pid);
    #[cfg(target_os = "macos")]
    return macos::open(pid);
}

/// the main interpreter's state, found by walking the runtime's list of them
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn main_interpreter(
    pid: u32,
    spelled: &str,
    runtime: u64,
    offsets: &Offsets,
    word: &dyn Fn(u64, &'static str) -> Result<u64, Refused>,
) -> Result<u64, Refused> {
    // the runtime's list starts with the **newest** interpreter, and the
    // script has to run in the main one: a subinterpreter is not the
    // program bpd debugs, and the agent cannot load into one. cpython's own
    // `sys.remote_exec` writes into the head, and so reaches a
    // subinterpreter the program made last — measured, "module bpd_agent
    // does not support loading in subinterpreters". the main interpreter
    // is the one whose id is 0, and it is the last made of all
    let mut interpreter = word(runtime + offsets.interpreters_head, "interpreter state")?;
    let mut walked = 0_u32;
    loop {
        if interpreter == 0 {
            return Err(Refused::NoMainThread { pid });
        }
        if word(interpreter + offsets.interpreter_id, "interpreter id")? == 0 {
            return Ok(interpreter);
        }
        walked += 1;
        if walked > INTERPRETERS_AT_MOST {
            return Err(Refused::Inconsistent {
                pid,
                version: spelled.to_owned(),
                field: "interpreter_state.next",
                value: interpreter,
                bound: format!(
                    "a list that reaches the main interpreter within \
                     {INTERPRETERS_AT_MOST} steps"
                ),
            });
        }
        interpreter = word(interpreter + offsets.interpreter_next, "interpreter list")?;
    }
}

/// what was read out of the target, before anything is written to it
#[cfg(any(target_os = "linux", target_os = "macos"))]
struct Target {
    pid: u32,
    version: Version,
    tag: InterpreterTag,
    /// the main thread's state
    thread: u64,
    offsets: Offsets,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl Target {
    /// where `_PyRuntime` is in the target, the first image whose section
    /// begins with the debug offsets' cookie. a read the kernel refused is said
    /// as that refusal, since an image that could not be read was not seen to
    /// hold nothing
    fn runtime(pid: u32, handle: &Handle) -> Result<u64, Refused> {
        let without_offsets = RefCell::new(Vec::new());
        let unread = RefCell::new(None);
        let located = handle.runtime(|address, image: &str| {
            let mut cookie = [0_u8; 8];
            match handle.first_read(address, &mut cookie) {
                Ok(()) if &cookie == offsets::COOKIE => true,
                Ok(()) => {
                    without_offsets.borrow_mut().push(image.to_owned());
                    false
                }
                Err(refused) => {
                    unread.borrow_mut().get_or_insert(refused);
                    false
                }
            }
        });
        #[cfg(target_os = "macos")]
        let located = located.map_err(|error| Refused::Read {
            pid,
            what: "memory map",
            error,
        })?;
        #[cfg(target_os = "linux")]
        let located = located?;

        located.map_err(|looked| {
            unread.into_inner().unwrap_or_else(|| Refused::NotPython {
                pid,
                looked,
                without_offsets: without_offsets.into_inner(),
            })
        })
    }

    fn read(pid: u32, handle: &Handle) -> Result<Self, Refused> {
        let runtime = Self::runtime(pid, handle)?;

        let read = |address: u64, into: &mut [u8], what: &'static str| {
            handle
                .read(address, into)
                .map_err(|error| Refused::Read { pid, what, error })
        };

        let mut prefix = [0_u8; offsets::PREFIX];
        read(runtime, &mut prefix, "debug offsets")?;
        let prefix = Prefix::parse(&prefix).expect(
            "the cookie was read at this address a moment ago, in a section of a mapped image",
        );
        let version = prefix.version;
        let spelled = version.to_string();

        if (version.major, version.minor) < (MINIMUM_ATTACH.major, MINIMUM_ATTACH.minor) {
            return Err(Refused::TooOld {
                pid,
                version: spelled,
                minimum: format!("{}.{}", MINIMUM_ATTACH.major, MINIMUM_ATTACH.minor),
            });
        }
        let Some(length) = prefix.length() else {
            return Err(Refused::UnknownLayout {
                pid,
                version: spelled,
                known: offsets::KNOWN,
            });
        };
        if !version.is_final() {
            return Err(Refused::PreRelease {
                pid,
                version: spelled,
            });
        }

        let mut whole = vec![0_u8; length];
        read(runtime, &mut whole, "debug offsets")?;
        let offsets =
            Offsets::read(prefix, &whole).map_err(|inconsistent| Refused::Inconsistent {
                pid,
                version: spelled.clone(),
                field: inconsistent.field,
                value: inconsistent.value,
                bound: inconsistent.bound,
            })?;

        let word = |address: u64, what: &'static str| -> Result<u64, Refused> {
            let mut bytes = [0_u8; 8];
            read(address, &mut bytes, what)?;
            Ok(u64::from_ne_bytes(bytes))
        };
        let interpreter = main_interpreter(pid, &spelled, runtime, &offsets, &word)?;

        let mut enabled = [0_u8; 4];
        read(
            interpreter + offsets.remote_debugging_enabled,
            &mut enabled,
            "remote debugging switch",
        )?;
        if i32::from_ne_bytes(enabled) != 1 {
            return Err(Refused::Disabled { pid });
        }

        let thread = word(interpreter + offsets.threads_main, "main thread state")?;
        if thread == 0 {
            return Err(Refused::NoMainThread { pid });
        }

        Ok(Self {
            pid,
            version,
            tag: InterpreterTag::new(version.major, version.minor, prefix.free_threaded),
            thread,
            offsets,
        })
    }

    /// write the script's path, the pending flag and the breaker bit — what
    /// `_PyRemoteDebug_SendExec` writes, in its order
    ///
    /// the breaker is read, or-ed and written back without the target being
    /// suspended, exactly as `_PyRemoteDebug_SendExec` does it: neither linux
    /// nor macos has a compare-and-swap into another process, and stopping the
    /// target to make the two one would take a ptrace stop or a `SIGSTOP` the
    /// program can see. a bit the interpreter sets in the window between the
    /// two calls is lost, and the one bpd sets is not. what each lost bit costs
    /// is in "the eval breaker" in `docs/development/attach.md`
    fn request(&self, handle: &Handle, script: &Path) -> Result<(), Refused> {
        let pid = self.pid;
        let mut path = script.as_os_str().as_encoded_bytes().to_vec();
        path.push(0);
        let size = usize::try_from(self.offsets.script_path_size)
            .expect("the buffer was checked to be 512 bytes");
        if path.len() > size {
            return Err(Refused::PathTooLong {
                path: script.to_path_buf(),
                length: path.len() - 1,
            });
        }

        let write = |address: u64, bytes: &[u8], what: &'static str| {
            handle
                .write(address, bytes)
                .map_err(|error| Refused::Write { pid, what, error })
        };
        write(self.thread + self.offsets.script_path, &path, "script path")?;
        write(
            self.thread + self.offsets.pending_call,
            &1_i32.to_ne_bytes(),
            "pending flag",
        )?;

        let mut breaker = [0_u8; 8];
        handle
            .read(self.thread + self.offsets.eval_breaker, &mut breaker)
            .map_err(|error| Refused::Read {
                pid,
                what: "eval breaker",
                error,
            })?;
        let breaker = u64::from_ne_bytes(breaker) | PLEASE_STOP;
        write(
            self.thread + self.offsets.eval_breaker,
            &breaker.to_ne_bytes(),
            "eval breaker",
        )
    }

    /// the path in the main thread's script buffer, up to its terminator
    fn script_path(&self, handle: &Handle) -> Result<Vec<u8>, Refused> {
        let size = usize::try_from(self.offsets.script_path_size)
            .expect("the buffer was checked to be 512 bytes");
        let mut buffer = vec![0_u8; size];
        handle
            .read(self.thread + self.offsets.script_path, &mut buffer)
            .map_err(|error| Refused::Read {
                pid: self.pid,
                what: "script path",
                error,
            })?;
        let end = buffer.iter().position(|byte| *byte == 0).unwrap_or(size);
        buffer.truncate(end);
        Ok(buffer)
    }

    /// whether the request is still pending
    fn pending(&self, handle: &Handle) -> Result<bool, Refused> {
        let mut pending = [0_u8; 4];
        handle
            .read(self.thread + self.offsets.pending_call, &mut pending)
            .map_err(|error| Refused::Read {
                pid: self.pid,
                what: "pending flag",
                error,
            })?;
        Ok(i32::from_ne_bytes(pending) != 0)
    }

    /// take the request back, if the interpreter has not taken it yet
    ///
    /// `Ok(true)` when it was still pending and is not now, `Ok(false)` when
    /// the interpreter had taken it, which the caller waits out
    ///
    /// the read and the write are two operations on another process's memory,
    /// and neither linux nor macos has a compare-and-swap across processes.
    /// the interpreter clears the flag and then opens the script, so a request
    /// taken between the read of 1 and the write of 0 is one whose script runs
    /// after bpd has said it took the request back. the handoff is deleted
    /// before the flag, and the script does nothing without one, so what that
    /// script does is nothing — unless bpd has deleted the script itself by the
    /// time the interpreter opens it, when cpython says on the program's stderr
    /// that it could not open it. that window is the interpreter's own few
    /// instructions between clearing the flag and opening the file
    fn withdraw(&self, handle: &Handle, handoff: &Path) -> Result<bool, Refused> {
        if !self.pending(handle)? {
            return Ok(false);
        }
        if let Err(error) = std::fs::remove_file(handoff)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            return Err(Refused::Withdraw {
                pid: self.pid,
                error: error.to_string(),
            });
        }
        handle
            .write(
                self.thread + self.offsets.pending_call,
                &0_i32.to_ne_bytes(),
            )
            .map_err(|error| Refused::Write {
                pid: self.pid,
                what: "pending flag",
                error,
            })?;
        Ok(true)
    }
}

/// the files an attach hands the target, deleted when this is dropped
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[derive(Debug)]
struct Files {
    directory: tempfile::TempDir,
    script: PathBuf,
    handoff: PathBuf,
    refusal: PathBuf,
    /// made by the script as the first thing it does
    started: PathBuf,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl Files {
    /// write the handoff, the script and an empty refusal file
    ///
    /// the directory is made by `tempfile` under the user's cache, which is
    /// held to the agent cache's rules first, and is `0700`. every file in it
    /// is `0600`, opened so by [`private_file`]
    fn write(cache: &Path, listener: &Listener, agent: &Path, hook: &Path) -> Result<Self> {
        use std::os::unix::fs::PermissionsExt as _;

        let parent = cache
            .parent()
            .expect("the agent cache is a directory under the user's cache")
            .join("attach");
        crate::agent::trust_directory(&parent)?;
        // `tempfile` makes a directory with the process's umask applied to
        // `0777` unless it is told otherwise — `0755` under the usual one
        let directory = tempfile::Builder::new()
            .prefix("")
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in(&parent)
            .map_err(failed(&parent))?;

        let handoff = directory.path().join("handoff");
        let script = directory.path().join("attach.py");
        let refusal = directory.path().join("refused");
        let started = directory.path().join("started");

        let contents = bpd_protocol::handoff::Handoff {
            endpoint: listener.endpoint()?.to_string(),
            token: listener.token_hex(),
            child_token: listener.child_token_hex(),
            sitecustomize: hook.display().to_string(),
        }
        .render();
        private_file(&handoff, contents.as_bytes())?;
        private_file(&refusal, b"")?;
        private_file(
            &script,
            script_for(agent, &handoff, &refusal, &started).as_bytes(),
        )?;

        Ok(Self {
            directory,
            script,
            handoff,
            refusal,
            started,
        })
    }

    /// what the target did with the request
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn answered(
        self,
        pid: u32,
        handle: &Handle,
        target: &Target,
        listener: &Listener,
    ) -> Result<(crate::Session, bpd_core::source_map::LoadedMap)> {
        let reached_by = Instant::now() + REACHED_WITHIN;
        let mut taken = false;
        let mut answered_by = reached_by + ANSWERED_WITHIN;
        let mut started_by = reached_by + STARTED_WITHIN;

        let session = loop {
            if let Some(session) = listener.arrived_with_session_token()? {
                break session;
            }
            if let Some(reason) = self.refused()? {
                return Err(Refused::InTarget { pid, reason }.into());
            }
            if !handle.alive() {
                return Err(Refused::Exited { pid }.into());
            }
            if !taken && !target.pending(handle)? {
                taken = true;
                answered_by = Instant::now() + ANSWERED_WITHIN;
                started_by = Instant::now() + STARTED_WITHIN;
                // cpython copies the path when it takes the request and leaves
                // the buffer as it was, so what is there is what it ran
                if target.script_path(handle)? != self.script.as_os_str().as_encoded_bytes() {
                    return Err(Refused::Superseded { pid }.into());
                }
            }
            let now = Instant::now();
            if !taken && now >= reached_by {
                if target.withdraw(handle, &self.handoff)? {
                    return Err(Refused::NotReached {
                        pid,
                        within: REACHED_WITHIN,
                    }
                    .into());
                }
                // taken since the last look, and the script is running or
                // about to: it is waited for like any other
                taken = true;
                answered_by = now + ANSWERED_WITHIN;
                started_by = now + STARTED_WITHIN;
            }
            // the script marks that it started before it does anything else,
            // and it starts the moment the request is taken: one that has not
            // was not run at all
            if taken && now >= started_by && !self.started.exists() {
                return Err(Refused::NotRun {
                    pid,
                    within: STARTED_WITHIN,
                }
                .into());
            }
            if taken && now >= answered_by {
                return Err(Refused::Silent {
                    pid,
                    within: ANSWERED_WITHIN,
                }
                .into());
            }
            std::thread::sleep(crate::ATTACH_POLL);
        };

        // the agent's first word is that it is attached, or why it is not. it
        // is bounded like everything else here: an attach always answers
        let mut session = session;
        if !session.readable_by(Instant::now() + ANSWERED_WITHIN)? {
            return Err(Refused::Unfinished {
                pid,
                within: ANSWERED_WITHIN,
            }
            .into());
        }
        match session.next_event()? {
            Some(FromAgent::AttachedRunning { map }) => {
                // the agent deleted the handoff before it connected and the
                // interpreter has read the script, so nothing here is needed
                // any more — and the directory going is checked rather than
                // assumed, because what it held was a way into the program
                let directory = self.directory.path().to_path_buf();
                self.directory.close().map_err(failed(&directory))?;
                Ok((session, map))
            }
            Some(FromAgent::Refused { reason }) => Err(Refused::InTarget {
                pid,
                reason: reason.to_string(),
            }
            .into()),
            Some(other) => Err(Error::UnexpectedEvent {
                event: format!("{other:?}"),
                expected: "word that the agent is attached",
            }),
            // the agent hangs up when what it does after connecting fails, and
            // the script writes why the moment the agent has returned — after
            // the hang up, so it is waited for here
            None => {
                let by = Instant::now() + ANSWERED_WITHIN;
                loop {
                    if let Some(reason) = self.refused()? {
                        return Err(Refused::InTarget { pid, reason }.into());
                    }
                    if !handle.alive() {
                        return Err(Refused::Exited { pid }.into());
                    }
                    if Instant::now() >= by {
                        return Err(Refused::InTarget {
                            pid,
                            reason: format!(
                                "it connected, hung up, and wrote no reason within {}s",
                                ANSWERED_WITHIN.as_secs()
                            ),
                        }
                        .into());
                    }
                    std::thread::sleep(crate::ATTACH_POLL);
                }
            }
        }
    }

    /// what the script wrote into the refusal file, once it has
    fn refused(&self) -> Result<Option<String>> {
        let written = std::fs::read_to_string(&self.refusal).map_err(failed(&self.refusal))?;
        Ok((!written.is_empty()).then_some(written))
    }

    /// the directory, for a test that checks nothing is left in it
    #[cfg(test)]
    fn directory(&self) -> &Path {
        self.directory.path()
    }
}

/// the script the target runs
///
/// generated, like the `-c` bootstrap a launch is entered through: it is the
/// one python bpd puts in a program it attaches to, and it is the agent's job
/// from the first line it can reach. it runs in a namespace of its own, so
/// nothing in it lands in the program's
///
/// the agent is imported by **path**, through the extension loader, so what
/// loads is the build bpd chose for this interpreter and not whatever the
/// program's `sys.path` would find under the name. one already in
/// `sys.modules` — from an earlier attach — is used only if it is that same
/// file, because an extension module cannot be loaded twice into one process
///
/// its first act is to make the `started` file, which is how bpd tells a
/// script that ran and went quiet from one the interpreter never ran
///
/// it does nothing when the handoff is gone: bpd took the request back, or
/// ended, and a script that ran anyway is the interpreter taking the request in
/// the moment bpd did — see [`Target::withdraw`]
///
/// everything raised goes into the refusal file, and nothing leaves the
/// script: cpython reports an exception that does as an unraisable error on
/// the program's stderr and drops it, measured. a refusal file that cannot be
/// written is one whose bpd has gone, and nobody is left to read why
///
/// that includes what a signal handler of the program's raises while the
/// script runs — a `KeyboardInterrupt` from its `SIGINT`, a `SystemExit` from
/// its `SIGTERM` handler. the program does not get it back, and cannot: cpython
/// drops whatever leaves a debugger's script, and a signal raised again from
/// inside it is handled inside it too — measured, neither
/// `_thread.interrupt_main()` nor `signal.raise_signal(SIGINT)` in a script
/// `sys.remote_exec` ran reached the program. the attach is refused naming it
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn script_for(agent: &Path, handoff: &Path, refusal: &Path, started: &Path) -> String {
    let literal = |path: &Path| python_string(&path.display().to_string());
    format!(
        "def _bpd_attach():\n\
        \x20   import os, sys\n\
        \x20   if not os.path.exists({handoff}):\n\
        \x20       return\n\
        \x20   try:\n\
        \x20       open({started}, \"w\").close()\n\
        \x20   except OSError:\n\
        \x20       return\n\
        \x20   try:\n\
        \x20       path = {agent}\n\
        \x20       held = sys.modules.get(\"bpd_agent\")\n\
        \x20       if held is None:\n\
        \x20           import importlib.machinery, importlib.util\n\
        \x20           loader = importlib.machinery.ExtensionFileLoader(\"bpd_agent\", path)\n\
        \x20           spec = importlib.util.spec_from_file_location(\"bpd_agent\", path, loader=loader)\n\
        \x20           held = importlib.util.module_from_spec(spec)\n\
        \x20           loader.exec_module(held)\n\
        \x20           sys.modules[\"bpd_agent\"] = held\n\
        \x20       elif getattr(held, \"__file__\", None) != path:\n\
        \x20           raise RuntimeError(\n\
        \x20               \"the program already holds a bpd agent from \" + repr(getattr(held, \"__file__\", None))\n\
        \x20               + \", and an extension module cannot be loaded twice into one process. \"\n\
        \x20               \"attach with the bpd that agent came from\"\n\
        \x20           )\n\
        \x20       held.attach_running({handoff})\n\
        \x20   except BaseException as error:\n\
        \x20       try:\n\
        \x20           with open({refusal}, \"w\") as refused:\n\
        \x20               refused.write(type(error).__name__ + \": \" + str(error))\n\
        \x20       except OSError:\n\
        \x20           pass\n\
        _bpd_attach()\n",
        agent = literal(agent),
        handoff = literal(handoff),
        refusal = literal(refusal),
        started = literal(started),
    )
}

/// a python string literal that spells exactly `text`
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn python_string(text: &str) -> String {
    let mut literal = String::with_capacity(text.len() + 2);
    literal.push('"');
    for character in text.chars() {
        match character {
            '\\' => literal.push_str("\\\\"),
            '"' => literal.push_str("\\\""),
            ' '..='~' => literal.push(character),
            other => {
                use std::fmt::Write as _;
                write!(literal, "\\U{:08x}", u32::from(other))
                    .expect("writing to a string cannot fail");
            }
        }
    }
    literal.push('"');
    literal
}

/// a file only its owner can read, holding exactly `bytes`
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn private_file(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write as _;

    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options.open(path).map_err(failed(path))?;
    file.write_all(bytes).map_err(failed(path))?;
    file.sync_all().map_err(failed(path))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn failed(path: &Path) -> impl FnOnce(std::io::Error) -> Error + use<> {
    let path = path.to_path_buf();
    move |source| Error::StageAgent { path, source }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::*;

    #[test]
    fn a_path_is_spelled_as_a_python_literal_of_itself() {
        assert_eq!(python_string("/a/b c"), "\"/a/b c\"");
        assert_eq!(python_string("/a\\\"b"), "\"/a\\\\\\\"b\"");
        assert_eq!(python_string("/caf\u{e9}"), "\"/caf\\U000000e9\"");
    }

    #[test]
    fn the_files_handed_to_the_target_are_its_owners_alone() {
        let cache = tempfile::tempdir().expect("a temporary directory can be made");
        let agents = cache.path().join("agents");
        let listener = Listener::bind().expect("loopback can be bound");
        let files = Files::write(
            &agents,
            &listener,
            Path::new("/agent.so"),
            Path::new("/hook"),
        )
        .expect("the files can be written");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = |path: &Path| {
                std::fs::metadata(path)
                    .expect("the file was just written")
                    .permissions()
                    .mode()
                    & 0o777
            };
            assert_eq!(mode(files.directory()), 0o700);
            for name in ["handoff", "attach.py", "refused"] {
                assert_eq!(mode(&files.directory().join(name)), 0o600, "{name}");
            }
        }

        let directory = files.directory().to_path_buf();
        drop(files);
        assert!(!directory.exists(), "nothing an attach wrote outlives it");
    }
}
