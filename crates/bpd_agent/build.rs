//! refuse at build time to build an agent that could never work
//!
//! the agent is not `abi3`: it reads `sys.monitoring` and interpreter internals
//! that change between releases, so a build is only loadable by the interpreter
//! it was compiled against. that interpreter is chosen by `PYO3_PYTHON`, or by
//! whatever `python3` is on PATH, and neither is guaranteed to be one `bpd`
//! supports
//!
//! building against an unsupported interpreter would produce an artifact that
//! cannot possibly do its job, and the failure would surface much later as a
//! missing attribute on `sys`. it is caught here instead

fn main() {
    let config = pyo3_build_config::get();
    let version = config.version();

    // the minimum in `bpd_core::python::MINIMUM_SUPPORTED`, repeated because a
    // build script cannot depend on a workspace crate. the test
    // `the_agent_build_minimum_matches_the_support_policy` keeps the two honest
    let (minimum_major, minimum_minor) = (3, 13);

    if (version.major, version.minor) < (minimum_major, minimum_minor) {
        println!(
            "cargo::error=bpd_agent is being built against python {}.{}, and it \
             needs {minimum_major}.{minimum_minor} or newer — PEP 669 does not \
             exist before then. set PYO3_PYTHON to a supported interpreter, for \
             example `PYO3_PYTHON=python3.14 cargo build`",
            version.major, version.minor
        );
        return;
    }

    // a free-threaded build is a **different abi**, not a variant of the same
    // one: different struct layouts, a different `EXT_SUFFIX`, different
    // reference counting. `sys.version_info` reports 3.14 for both, so a stamp
    // of the version alone cannot tell them apart and the agent would wave
    // through a load it must refuse. the `t` follows cpython's own suffix
    let free_threaded = config
        .build_flags()
        .0
        .contains(&pyo3_build_config::BuildFlag::Py_GIL_DISABLED);

    // recorded so `the_agent_build_minimum_matches_the_support_policy` can put
    // the number above beside `bpd_core::python::MINIMUM_SUPPORTED`. a build
    // script cannot depend on a workspace crate, so the two are written twice
    // and a test is the only thing that can keep them the same
    println!("cargo::rustc-env=BPD_AGENT_MINIMUM={minimum_major}.{minimum_minor}");

    // recorded so the agent can refuse at import time when it is loaded by an
    // interpreter other than the one it was compiled for
    println!(
        "cargo::rustc-env=BPD_AGENT_PYTHON={}.{}{}",
        version.major,
        version.minor,
        if free_threaded { "t" } else { "" }
    );
    println!("cargo::rerun-if-env-changed=PYO3_PYTHON");

    // the one place the agent's code differs by build: on a free-threaded one,
    // instrumenting code stops the world, and a data breakpoint's landing is
    // armed off the thread that wrote for that reason. see `crate::watches`
    println!("cargo::rustc-check-cfg=cfg(bpd_free_threaded)");
    if free_threaded {
        println!("cargo::rustc-cfg=bpd_free_threaded");
    }

    // **and on the interpreter itself**, so that upgrading the python at that
    // path rebuilds the agent that was compiled against the old one. the
    // variable holding the same text is not the same interpreter, and pyo3
    // emits only `rerun-if-env-changed` triggers
    //
    // what this catches is the interpreter's own file changing. what it cannot
    // catch is the **name** resolving somewhere else — a symlink repointed, or
    // `PYO3_PYTHON=python` meaning 3.13 in one ci job and 3.15 in the next —
    // because cargo compares the mtime of whatever the path leads to now, and
    // another interpreter that was installed last week is not newer. measured:
    // building against 3.13 through a symlink, repointing it at 3.14 and
    // building again leaves the artifact stamped `3.13`
    //
    // `PYO3_ENVIRONMENT_SIGNATURE` is what covers that, and it is the
    // interpreter's tag in `ci.yaml`. the agent refuses at import either way,
    // which is the design working — but a build that produces an artifact
    // saying one thing and being another has already wasted somebody's day
    if let Some(executable) = config.executable() {
        println!("cargo::rerun-if-changed={executable}");
    }

    declare_the_audit_hook(config);
    declare_the_dict_watcher(config);
    declare_the_thread_ident(config);
    declare_the_opcodes(config);
}

/// write the opcode number the agent tells a `raise` statement by
///
/// an exception propagating into a frame and a `raise` statement raising it
/// again arrive as the same `RAISE` event with the same object, and the one
/// thing that separates them is the instruction the event names. that is
/// `RAISE_VARARGS`, whose number is not stable between releases — so it is read
/// from the interpreter this agent is built for, which is the only one that can
/// load it, rather than imported from `dis` inside a program that never asked
/// for `dis`
fn declare_the_opcodes(config: &pyo3_build_config::InterpreterConfig) {
    let Some(executable) = config.executable() else {
        println!(
            "cargo::error=this interpreter's configuration names no executable, \
             and the agent needs to ask it for its opcode numbers — a cross \
             build has to set PYO3_PYTHON to an interpreter that runs here"
        );
        return;
    };

    let asked = std::process::Command::new(executable)
        .args([
            "-I",
            "-c",
            "import opcode; print(opcode.opmap['RAISE_VARARGS'])",
        ])
        .output();
    let answer = match asked {
        Ok(output) if output.status.success() => {
            String::from_utf8_lossy(&output.stdout).trim().to_string()
        }
        Ok(output) => {
            println!(
                "cargo::error=`{executable}` could not say what RAISE_VARARGS is: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
            return;
        }
        Err(error) => {
            println!("cargo::error=`{executable}` could not be run: {error}");
            return;
        }
    };
    let Ok(raise_varargs) = answer.parse::<u8>() else {
        println!(
            "cargo::error=`{executable}` answered `{answer}` for RAISE_VARARGS, \
             which is not an opcode number"
        );
        return;
    };

    let out = std::path::PathBuf::from(
        std::env::var_os("OUT_DIR").expect("cargo sets OUT_DIR for a build script"),
    );
    let at = out.join("opcodes.rs");
    std::fs::write(
        &at,
        format!(
            "// generated by build.rs — see `declare_the_opcodes`\n\
             /// the instruction a `raise` statement compiles to\n\
             pub(crate) const RAISE_VARARGS: u8 = {raise_varargs};\n"
        ),
    )
    .unwrap_or_else(|error| panic!("could not write {}: {error}", at.display()));
}

/// write the declaration of `PySys_AddAuditHook` this build needs
///
/// cpython exports it and pyo3-ffi does not declare it, so the agent declares
/// it itself — and on windows that declaration has to say **which library** the
/// symbol comes from. a bare `extern "C"` block names no library, which unix
/// does not care about (the interpreter's symbols are already in the process)
/// and windows will not link at all: `unresolved external symbol
/// PySys_AddAuditHook`, which is what every windows job in ci said
///
/// the name is `python313`, `python314t`, and so on — one per interpreter, and
/// therefore not something that can be written down here. it is taken from the
/// same `pyo3_build_config` that pyo3-ffi takes its own from, for whichever
/// interpreter this agent is being built against, which is the property the
/// whole agent-per-tag design already has
fn declare_the_audit_hook(config: &pyo3_build_config::InterpreterConfig) {
    declare(
        config,
        "audit_hook.rs",
        "declare_the_audit_hook",
        "the only interface cpython offers for a native audit hook is a C one",
        "fn PySys_AddAuditHook(hook: AuditHook, user: *mut c_void) -> c_int;",
    );
}

/// write the declaration of `PyDict_AddWatcher` this build needs
///
/// skipped by pyo3-ffi along with the callback type it takes, while the
/// functions that use the id it returns — `PyDict_Watch`, `PyDict_Unwatch`,
/// `PyDict_ClearWatcher` — are declared there. the library is named for the
/// reason [`declare_the_audit_hook`] gives
fn declare_the_dict_watcher(config: &pyo3_build_config::InterpreterConfig) {
    declare(
        config,
        "dict_watcher.rs",
        "declare_the_dict_watcher",
        "the only interface cpython offers for a dict watcher is a C one",
        "fn PyDict_AddWatcher(callback: DictWatchCallback) -> c_int;",
    );
}

/// declare `PyThread_get_thread_ident`, which pyo3-ffi does not
///
/// a dict watcher names the thread that wrote, and the call through `_thread`
/// that every other callback makes is a call through the interpreter, which a
/// dict watcher does not make — see `crate::watches`
fn declare_the_thread_ident(config: &pyo3_build_config::InterpreterConfig) {
    declare(
        config,
        "thread_ident.rs",
        "declare_the_thread_ident",
        "the thread's identity is a C call, and pyo3-ffi does not declare it",
        "fn PyThread_get_thread_ident() -> std::ffi::c_ulong;",
    );
}

/// write one interpreter symbol's declaration into `file`, against the
/// library this build's interpreter exports it from
fn declare(
    config: &pyo3_build_config::InterpreterConfig,
    file: &str,
    writer: &str,
    reason: &str,
    signature: &str,
) {
    let out = std::path::PathBuf::from(
        std::env::var_os("OUT_DIR").expect("cargo sets OUT_DIR for a build script"),
    );

    let windows = std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows");
    let attribute = if windows {
        let Some(dll) = config.lib_name() else {
            println!(
                "cargo::error=this interpreter's configuration carries no \
                 library name, and on windows the agent cannot declare \
                 `{signature}` without one — a python installed without its \
                 development files is the usual cause"
            );
            return;
        };

        // `raw-dylib` imports straight from the dll by name and needs no import
        // library on disk, which is what pyo3-ffi does for its own symbols. on
        // x86 the imported names are undecorated, and everywhere else they are
        // not — the same split pyo3-ffi makes, for the same reason
        let undecorated = if std::env::var("CARGO_CFG_TARGET_ARCH").as_deref() == Ok("x86") {
            ", import_name_type = \"undecorated\""
        } else {
            ""
        };
        format!("#[link(name = \"{dll}\", kind = \"raw-dylib\"{undecorated})]\n")
    } else {
        String::new()
    };

    let declaration = format!(
        "// generated by build.rs — see `{writer}`\n\
         #[expect(\n\
         \x20   unsafe_code,\n\
         \x20   reason = \"{reason}\"\n\
         )]\n\
         {attribute}\
         unsafe extern \"C\" {{\n\
         \x20   {signature}\n\
         }}\n"
    );

    let at = out.join(file);
    std::fs::write(&at, declaration)
        .unwrap_or_else(|error| panic!("could not write {}: {error}", at.display()));
}
