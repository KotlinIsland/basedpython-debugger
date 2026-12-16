//! `bpd doctor` — ask an interpreter whether it can be debugged
//!
//! this exits non-zero when the answer is no, so it is usable as a check in a
//! script. the report is printed either way, because "which of my six
//! interpreters can you drive" is the question people actually have

use std::path::PathBuf;
use std::process::ExitCode;

use bpd_core::python::{Capabilities, MINIMUM_ATTACH, MINIMUM_SUPPORTED, RemoteDebug};

use crate::report_error;

/// `bpd doctor` arguments
#[derive(Debug, clap::Args)]
pub(crate) struct Args {
    /// the interpreter to ask, resolved on PATH like any other command
    #[arg(default_value = "python3")]
    interpreter: PathBuf,

    /// print the report as one json object on stdout, for a program to read,
    /// with the refusal in it rather than on stderr
    #[arg(long)]
    json: bool,
}

pub(crate) fn run(args: &Args) -> ExitCode {
    if args.json {
        return run_json(&args.interpreter);
    }
    let capabilities = match Capabilities::probe(&args.interpreter) {
        Ok(capabilities) => capabilities,
        Err(error) => {
            report_error(&error);
            return ExitCode::FAILURE;
        }
    };

    report(&capabilities);
    println!();

    if let Err(error) = capabilities.require_debuggable() {
        report_error(&error);
        return ExitCode::FAILURE;
    }

    println!("this interpreter can be debugged");

    // what the interpreter supports is the `PEP 768` field above. this line is
    // about what bpd offers, and those are two different facts: an interpreter
    // with the api is reached only by a bpd that can attach here, and saying
    // "available" on the strength of the interpreter alone would send a
    // reader to a command that refuses them
    println!(
        "{}",
        attaching(capabilities.remote_debug, bpd_engine::attach::unable())
    );

    ExitCode::SUCCESS
}

/// the report as json, with the same verdict and exit status as the text one
///
/// the attach answer carries both halves apart — `interpreter` and `unable` —
/// and `available` only when neither stands in the way, so a client asks bpd
/// whether it can attach rather than measuring the version itself
fn run_json(interpreter: &std::path::Path) -> ExitCode {
    let capabilities = match Capabilities::probe(interpreter) {
        Ok(capabilities) => capabilities,
        Err(error) => {
            println!(
                "{}",
                serde_json::json!({
                    "interpreter": interpreter.display().to_string(),
                    "debuggable": false,
                    "refused": with_causes(&error),
                })
            );
            return ExitCode::FAILURE;
        }
    };
    let refused = capabilities.require_debuggable().err();
    let unable = bpd_engine::attach::unable();
    let remote_debug = match capabilities.remote_debug {
        RemoteDebug::Available => "available",
        RemoteDebug::MissingApi => "missing_api",
        RemoteDebug::DisabledByEnvironment => "disabled_by_environment",
    };
    let report = serde_json::json!({
        "interpreter": capabilities.interpreter.display().to_string(),
        "executable": capabilities.executable.display().to_string(),
        "version": capabilities.version.to_string(),
        "minimum": MINIMUM_SUPPORTED.to_string(),
        "implementation": capabilities.implementation.to_string(),
        "free_threaded": capabilities.free_threaded,
        "debug_build": capabilities.debug_build,
        "ext_suffix": capabilities.ext_suffix,
        "monitoring": capabilities.monitoring,
        "debuggable": refused.is_none(),
        "refused": refused.as_ref().map(|error| with_causes(error)),
        "attach": {
            "available": refused.is_none()
                && capabilities.remote_debug == RemoteDebug::Available
                && unable.is_none(),
            "interpreter": remote_debug,
            "minimum": MINIMUM_ATTACH.to_string(),
            "unable": unable,
            "says": attaching(capabilities.remote_debug, unable),
        },
    });
    println!("{report}");
    if refused.is_some() {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

/// an error and its causes in one sentence, as `report_error` prints them
fn with_causes(error: &(dyn std::error::Error + 'static)) -> String {
    use std::fmt::Write as _;
    let mut said = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        write!(said, "\n  caused by: {cause}").expect("writing to a String cannot fail");
        source = cause.source();
    }
    said
}

/// what doctor says about attaching: the interpreter's half, and this bpd's
fn attaching(interpreter: RemoteDebug, unable: Option<String>) -> String {
    match (interpreter, unable) {
        (RemoteDebug::MissingApi, _) => format!(
            "attaching to an already running process needs python \
             {MINIMUM_ATTACH} or newer — see `PEP 768` above"
        ),
        (_, Some(why)) => {
            format!("attaching to an already running process is not possible from this bpd: {why}")
        }
        (RemoteDebug::DisabledByEnvironment, None) => {
            "attaching to an already running process is refused by a program \
             started from this environment, which sets `PYTHON_DISABLE_REMOTE_DEBUG`"
                .to_string()
        }
        (RemoteDebug::Available, None) => {
            "attaching to an already running process is available: `bpd attach <pid>`".to_string()
        }
    }
}

fn report(capabilities: &Capabilities) {
    field(
        "interpreter",
        &capabilities.interpreter.display().to_string(),
    );
    field("executable", &capabilities.executable.display().to_string());
    field(
        "version",
        &format!(
            "{} ({}), minimum is {MINIMUM_SUPPORTED}",
            capabilities.version, capabilities.implementation
        ),
    );
    field("build", &build(capabilities));
    field(
        "extension",
        capabilities
            .ext_suffix
            .as_deref()
            .unwrap_or("unknown — this interpreter reports no EXT_SUFFIX"),
    );
    field(
        "PEP 669",
        if capabilities.monitoring {
            "`sys.monitoring` present"
        } else {
            "`sys.monitoring` missing"
        },
    );
    field("PEP 768", &capabilities.remote_debug.to_string());
}

fn build(capabilities: &Capabilities) -> String {
    let mut parts = vec![if capabilities.free_threaded {
        "free-threaded"
    } else {
        "gil"
    }];
    if capabilities.debug_build {
        parts.push("pydebug");
    }
    parts.join(", ")
}

fn field(name: &str, value: &str) {
    println!("{name:<12} {value}");
}
