//! bpd started as a **launcher**, by something that takes the path of one and
//! nothing else
//!
//! `by run --launcher PATH` starts `PATH <python> <runner> <module> <args>`, and
//! has nowhere to put an argument of the launcher's own. on unix a client can
//! put a shell script there. windows starts a process with `CreateProcess`,
//! which runs an executable and never a script, so there the launcher has to be
//! bpd itself, and what it was started as has to come from somewhere other than
//! the command line. it comes from [`bpd_core::LAUNCHER_VARIABLE`]
//!
//! rust-analyzer is cargo's `RUSTC_WRAPPER` this way, for the same reason:
//! cargo takes a path there and nothing else
//!
//! a launcher does not run the command line it was handed. it writes it down
//! and serves DAP, and the client's `launch` is what says what to run, as on
//! every other transport. whoever started the launcher waits on this process for
//! the program's exit, and `bpd dap --listen` already exits as its program did
//!
//! the variable is one of those the engine withholds from the program, so a
//! `bpd` the program starts is an ordinary one

use std::ffi::{OsStr, OsString};
use std::fs::{File, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use crate::{dap, report_error};

/// what it exits with when it was started in a way it cannot serve, which is
/// what clap gives a command line refused for its usage
const USAGE: u8 = 2;

/// what [`bpd_core::LAUNCHER_VARIABLE`] holds, as json
///
/// one variable rather than one per setting, so there is one thing to withhold
/// from the program, and a misspelt setting is refused rather than unread
#[derive(Debug, PartialEq, Eq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Setup {
    /// the file the client reads, which is created or emptied
    record: PathBuf,

    /// the loopback port to listen on, as `bpd dap --listen` takes it
    port: u16,

    /// the bpd that serves the session, when the client has already decided
    ///
    /// without it, one installed beside the interpreter serves, and this one
    /// when there is none — see [`serving`]
    #[serde(default)]
    bpd: Option<PathBuf>,
}

/// why a launcher could not start
#[derive(Debug)]
enum Error {
    Setup(String),
    NothingHanded,
    NotText {
        what: &'static str,
        value: OsString,
    },
    WorkingDirectory(std::io::Error),
    Record {
        path: PathBuf,
        source: std::io::Error,
    },
    HandOver {
        bpd: PathBuf,
        source: std::io::Error,
    },
    Signals(std::io::Error),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let variable = bpd_core::LAUNCHER_VARIABLE;
        match self {
            Self::Setup(why) => write!(
                f,
                "`{variable}` is set, which starts bpd as a launcher, and what it holds is not \
                 usable: {why}. it is json: \
                 {{\"record\": \"FILE\", \"port\": PORT, \"bpd\": \"PATH\"}}, with `bpd` optional"
            ),
            Self::NothingHanded => write!(
                f,
                "`{variable}` is set, which starts bpd as a launcher, and a launcher is handed \
                 an interpreter and the program for it: `by run --launcher bpd MODULE` does \
                 that. unset it to use bpd's own commands"
            ),
            Self::NotText { what, value } => write!(
                f,
                "{what} is `{}`, which is not valid unicode. the client is told it as json and \
                 sends it back in its `launch`, and neither can carry it",
                value.display()
            ),
            Self::WorkingDirectory(_) => {
                write!(f, "the directory bpd was started in could not be read")
            }
            Self::Record { path, .. } => write!(
                f,
                "the record `{}` could not be written, so the client would never learn where \
                 to connect",
                path.display()
            ),
            Self::HandOver { bpd, .. } => write!(
                f,
                "`{}`, the bpd that was to serve this session, could not be started",
                bpd.display()
            ),
            Self::Signals(_) => {
                write!(f, "the signals that ask bpd to end could not be handled")
            }
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Setup(_) | Self::NothingHanded | Self::NotText { .. } => None,
            Self::WorkingDirectory(source)
            | Self::Record { source, .. }
            | Self::HandOver { source, .. }
            | Self::Signals(source) => Some(source),
        }
    }
}

/// what this process was started as a launcher with, if it was
///
/// an empty variable is an unset one: it is how a parent that can add to an
/// environment and not take from it says no
pub(crate) fn asked() -> Option<OsString> {
    std::env::var_os(bpd_core::LAUNCHER_VARIABLE).filter(|setup| !setup.is_empty())
}

/// be the launcher `setup` describes, for the command line `handed`
pub(crate) fn run(setup: &OsStr, handed: &[OsString]) -> ExitCode {
    match launch(setup, handed) {
        Ok(code) => code,
        Err(error) => {
            report_error(&error);
            match error {
                Error::Setup(_) | Error::NothingHanded | Error::NotText { .. } => {
                    ExitCode::from(USAGE)
                }
                _ => ExitCode::FAILURE,
            }
        }
    }
}

fn launch(setup: &OsStr, handed: &[OsString]) -> Result<ExitCode, Error> {
    let setup = setup
        .to_str()
        .ok_or_else(|| Error::Setup("it is not valid unicode".to_string()))?;
    let setup: Setup =
        serde_json::from_str(setup).map_err(|error| Error::Setup(error.to_string()))?;
    let (python, arguments) = handed.split_first().ok_or(Error::NothingHanded)?;
    let cwd = std::env::current_dir().map_err(Error::WorkingDirectory)?;

    let line = recorded(python, arguments, &cwd)?;
    let unwritable = |source| Error::Record {
        path: setup.record.clone(),
        source,
    };
    // the first line is written before the session is served, and the endpoint
    // below it by whichever bpd serves. appending is what keeps both
    File::create(&setup.record).map_err(unwritable)?;
    let mut record = OpenOptions::new()
        .append(true)
        .open(&setup.record)
        .map_err(unwritable)?;
    writeln!(record, "{line}").map_err(unwritable)?;

    let own = std::env::current_exe().ok();
    match serving(setup.bpd, Path::new(python), own.as_deref()) {
        Some(other) => hand_over(other, setup.port, record),
        None => {
            crate::signals::install().map_err(Error::Signals)?;
            Ok(dap::listen_recording(setup.port, record))
        }
    }
}

/// the line that tells the client what this launcher was handed
fn recorded(python: &OsStr, arguments: &[OsString], cwd: &Path) -> Result<String, Error> {
    let text = |what: &'static str, value: &OsStr| {
        value
            .to_str()
            .map(ToString::to_string)
            .ok_or_else(|| Error::NotText {
                what,
                value: value.to_os_string(),
            })
    };
    let arguments = arguments
        .iter()
        .map(|argument| text("an argument for the program", argument))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(serde_json::json!({
        "handed": {
            "python": text("the interpreter", python)?,
            "args": arguments,
            "cwd": text("the working directory", cwd.as_os_str())?,
        }
    })
    .to_string())
}

/// the bpd that serves the session, or `None` when it is this one
///
/// the client's choice, else the one installed beside the interpreter: that is
/// the version the program's project asked for, and which interpreter it is
/// was not known to anybody before the launcher was started
fn serving(chosen: Option<PathBuf>, python: &Path, own: Option<&Path>) -> Option<PathBuf> {
    let bpd = chosen.or_else(|| {
        // a bare name was found on `PATH`, and says nothing about a directory
        let directory = python.parent().filter(|it| !it.as_os_str().is_empty())?;
        let beside = directory.join(format!("bpd{}", std::env::consts::EXE_SUFFIX));
        beside.is_file().then_some(beside)
    })?;
    let canonical = |path: &Path| std::fs::canonicalize(path).ok();
    let is_this_one = own
        .and_then(canonical)
        .is_some_and(|own| canonical(&bpd) == Some(own));
    (!is_this_one).then_some(bpd)
}

/// have another bpd serve the session, with its endpoint going to `record`
///
/// by its command line rather than as a launcher, which it may be too old to
/// be: every bpd that listens says where on its stdout
fn hand_over(bpd: PathBuf, port: u16, record: File) -> Result<ExitCode, Error> {
    let mut command = Command::new(&bpd);
    command
        .args(["dap", "--listen", &port.to_string()])
        .env_remove(bpd_core::LAUNCHER_VARIABLE)
        .stdout(record);
    become_it(command, bpd)
}

/// replace this process, so that what started the launcher waits on, and
/// signals, the bpd that serves
#[cfg(unix)]
fn become_it(mut command: Command, bpd: PathBuf) -> Result<ExitCode, Error> {
    use std::os::unix::process::CommandExt as _;
    Err(Error::HandOver {
        bpd,
        source: command.exec(),
    })
}

/// start it, wait, and exit as it did, where a process cannot be replaced
///
/// Ctrl+C reaches every process on the console, and this one has to outlive it
/// to pass on how the session ended
#[cfg(windows)]
fn become_it(mut command: Command, bpd: PathBuf) -> Result<ExitCode, Error> {
    crate::signals::install().map_err(Error::Signals)?;
    let status = command
        .status()
        .map_err(|source| Error::HandOver { bpd, source })?;
    Ok(ExitCode::from(crate::launch::exit_code(status)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bpd_in(directory: &Path) -> PathBuf {
        let bpd = directory.join(format!("bpd{}", std::env::consts::EXE_SUFFIX));
        std::fs::write(&bpd, "").expect("the directory was just made");
        bpd
    }

    #[test]
    fn the_clients_bpd_serves_before_the_one_beside_the_interpreter() {
        let environment = tempfile::tempdir().expect("a temporary directory");
        let beside = bpd_in(environment.path());
        let python = environment.path().join("python");
        let chosen = PathBuf::from("chosen");

        assert_eq!(
            serving(Some(chosen.clone()), &python, None),
            Some(chosen),
            "the client had already decided"
        );
        assert_eq!(serving(None, &python, None), Some(beside));
    }

    #[test]
    fn this_bpd_serves_when_there_is_no_other() {
        let environment = tempfile::tempdir().expect("a temporary directory");
        let python = environment.path().join("python");
        assert_eq!(serving(None, &python, None), None, "nothing is beside it");
        assert_eq!(
            serving(None, Path::new("python"), None),
            None,
            "a bare name has no directory, and the working directory is not it"
        );

        // through a second spelling, which is what makes it the file that is
        // compared rather than the text
        let own = bpd_in(environment.path());
        let spelled = environment.path().join(".").join(
            own.file_name()
                .expect("it was made from a directory and a name"),
        );
        assert_eq!(serving(None, &python, Some(&spelled)), None);
    }
}
