//! which of the audit events cpython raises from C this build was compiled with
//!
//! a call that raises an event is compiled where its preprocessor branch is
//! taken and its file is built, and on a posix build both are configure's
//! answers: `os.getxattr` is under `USE_XATTRS`, which `Modules/posixmodule.c`
//! defines only for linux, and `resource.prlimit` under `HAVE_PRLIMIT`. the
//! table cannot read configure, so it lists them as raised off windows, and a
//! catchpoint on one on macos was armed and never stopped
//!
//! what can be read is the build itself. an event raised from C is a string
//! literal at the call, and the compiler keeps a literal in the binary that
//! holds the call — so a name that is in none of the build's binaries is an
//! event the build cannot raise. the converse is not claimed: a literal that is
//! there is a call that may be, and the catchpoint is armed
//!
//! the binaries are the image that holds the interpreter — the executable, or
//! `libpython` — and every extension module in the standard library's
//! directories on `sys.path`, which is where an extension module of the
//! standard library is imported from. a literal is matched with the nul that
//! ends it, because a linker that merges strings keeps one literal as the tail
//! of a longer one and nothing as the head of one
//!
//! only catchpoints need this, so only a catchpoint is refused when it cannot
//! be read. as the agent arms, [`remember`] takes what has to be taken before
//! the program can change it — `sys.path`, `sys.base_exec_prefix` and the
//! extension suffixes as they are, and the image if the loader names it — and
//! nothing it takes can fail the arming: what could not be taken is kept as
//! the reason. resolving the prefix, listing the directories and reading the
//! binaries wait for the first catchpoint, and what fails there is that
//! catchpoint's `BuildUnread`. a debuggee whose prefix no longer exists is
//! debugged, and only its catchpoints say why they cannot be checked
//!
//! windows is not read: its build has no configure, and the table's windows
//! half is what bpd has there

#[cfg(unix)]
use std::path::Path;
use std::path::PathBuf;
use std::sync::OnceLock;

#[cfg(unix)]
use pyo3::prelude::*;
#[cfg(unix)]
use pyo3::types::PyModule;

/// what the interpreter said about where its build is, as the agent armed
#[cfg(unix)]
#[derive(Debug)]
struct Snapshot {
    /// the file the loader says holds the interpreter's code
    image: Result<PathBuf, String>,
    /// `sys.base_exec_prefix`, unresolved
    prefix: Result<PathBuf, String>,
    /// the `str` entries of `sys.path`. an entry of another type is skipped,
    /// as `importlib`'s path finder skips it
    path: Result<Vec<PathBuf>, String>,
    /// `_imp.extension_suffixes()`
    suffixes: Result<Vec<String>, String>,
}

/// what [`remember`] took
#[cfg(unix)]
static SNAPSHOT: OnceLock<Snapshot> = OnceLock::new();

/// the names of each release's events this build was compiled without, worked
/// out the first time a catchpoint is set
static WITHOUT: OnceLock<Result<Vec<&'static str>, String>> = OnceLock::new();

/// take what the build check needs before the program can change it
///
/// nothing here fails the arming: a value that could not be taken is kept as
/// the reason, and given as the catchpoint's when one needs it
#[cfg(unix)]
pub(crate) fn remember(python: Python<'_>) {
    if SNAPSHOT.get().is_some() {
        return;
    }
    let said = |what: &str, error: PyErr| format!("{what} could not be read: {error}");
    let sys = |name: &str| PyModule::import(python, "sys")?.getattr(name);
    let prefix = sys("base_exec_prefix")
        .and_then(|prefix| prefix.extract::<PathBuf>())
        .map_err(|error| said("`sys.base_exec_prefix`", error));
    let path = sys("path")
        .and_then(|path| {
            let mut entries = Vec::new();
            for entry in path.try_iter()? {
                let entry = entry?;
                if entry.is_instance_of::<pyo3::types::PyString>() {
                    entries.push(entry.extract::<PathBuf>()?);
                }
            }
            Ok(entries)
        })
        .map_err(|error| said("`sys.path`", error));
    let suffixes = PyModule::import(python, "_imp")
        .and_then(|imp| imp.call_method0("extension_suffixes")?.extract())
        .map_err(|error| said("`_imp.extension_suffixes()`", error));
    let snapshot = Snapshot {
        image: interpreter_image(),
        prefix,
        path,
        suffixes,
    };
    if let Err(same) = SNAPSHOT.set(snapshot) {
        drop(same);
    }
}

/// the events of `minor` this build was compiled without
///
/// # errors
///
/// what could not be taken or read of the build, named, since without it no
/// name can be said to be absent
pub(crate) fn without(minor: u8, platform: &str) -> Result<&'static [&'static str], String> {
    WITHOUT
        .get_or_init(|| {
            let wanted = bpd_core::catch::raised_in_c_only(minor, platform);
            #[cfg(unix)]
            {
                let snapshot = SNAPSHOT.get().expect(
                    "the agent takes the snapshot as it arms, and a catchpoint is set on \
                     an armed agent",
                );
                absent(&binaries(snapshot)?, wanted)
            }
            // see the module documentation: there is no configure to have
            // answered, and so nothing for the build to have been compiled
            // without that the table does not already say
            #[cfg(not(unix))]
            {
                drop(wanted);
                Ok(Vec::new())
            }
        })
        .as_deref()
        .map_err(Clone::clone)
}

/// every name of `wanted` whose literal is in none of `binaries`
#[cfg(unix)]
fn absent(binaries: &[PathBuf], wanted: Vec<&'static str>) -> Result<Vec<&'static str>, String> {
    let patterns: Vec<Vec<u8>> = wanted
        .iter()
        .map(|name| [name.as_bytes(), b"\0"].concat())
        .collect();
    let searcher = aho_corasick::AhoCorasick::new(&patterns)
        .map_err(|error| format!("the event names could not be searched for: {error}"))?;
    let mut found = vec![false; wanted.len()];
    for binary in binaries {
        let bytes = std::fs::read(binary).map_err(|error| {
            format!(
                "`{}`, a binary of this build, could not be read to find which audit \
                 events it raises: {error}",
                binary.display()
            )
        })?;
        for hit in searcher.find_overlapping_iter(&bytes) {
            found[hit.pattern().as_usize()] = true;
        }
        if found.iter().all(|found| *found) {
            break;
        }
    }
    Ok(wanted
        .into_iter()
        .zip(found)
        .filter_map(|(name, found)| (!found).then_some(name))
        .collect())
}

/// the build's binaries, found from what [`remember`] took
#[cfg(unix)]
fn binaries(snapshot: &Snapshot) -> Result<Vec<PathBuf>, String> {
    let mut binaries = vec![snapshot.image.clone()?];
    let prefix = snapshot.prefix.as_ref().map_err(Clone::clone)?;
    let base = std::fs::canonicalize(prefix).map_err(|error| {
        format!(
            "`{}`, the interpreter's `sys.base_exec_prefix`, could not be resolved to \
             find the standard library's extension modules under it: {error}",
            prefix.display()
        )
    })?;
    let suffixes = snapshot.suffixes.as_ref().map_err(Clone::clone)?;
    for directory in snapshot.path.as_ref().map_err(Clone::clone)? {
        // an entry that names no directory — a zip, or nothing — holds no
        // extension module, which cpython cannot load from either
        if !directory.is_dir() {
            continue;
        }
        let unlisted = |error: std::io::Error| {
            format!(
                "`{}`, a directory on `sys.path`, could not be read to find the \
                 standard library's extension modules: {error}",
                directory.display()
            )
        };
        if !in_the_standard_library(directory, &base).map_err(unlisted)? {
            continue;
        }
        for file in std::fs::read_dir(directory).map_err(unlisted)? {
            let path = file.map_err(unlisted)?.path();
            let is_extension =
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| {
                        suffixes
                            .iter()
                            .any(|suffix| name.ends_with(suffix.as_str()))
                    });
            if is_extension {
                binaries.push(path);
            }
        }
    }
    Ok(binaries)
}

/// whether a directory on `sys.path` is the standard library's, under `base`,
/// the resolved `sys.base_exec_prefix`, and not the packages installed beside it
///
/// resolved before it is compared, because a prefix is often reached through a
/// link and `sys.path` need not go through the same one: homebrew's prefix is
/// `opt/python@3.13`, a link, and its `sys.path` is under the `Cellar` it
/// points into. compared as written, no directory of that build was its
/// standard library's, and every event its extension modules raise was refused
/// as one the build was compiled without
#[cfg(unix)]
fn in_the_standard_library(directory: &Path, base: &Path) -> std::io::Result<bool> {
    let directory = std::fs::canonicalize(directory)?;
    Ok(directory.starts_with(base)
        && !directory.components().any(|part| {
            matches!(
                part.as_os_str().to_str(),
                Some("site-packages" | "dist-packages")
            )
        }))
}

/// the file the interpreter's own code was loaded from
///
/// asked of the dynamic loader about a function of the C api, so it is
/// `libpython` for a shared build and the executable for a static one, with no
/// guess at which this build is
#[cfg(unix)]
fn interpreter_image() -> Result<PathBuf, String> {
    use std::os::unix::ffi::OsStrExt;

    let mut info = std::mem::MaybeUninit::<libc::Dl_info>::zeroed();
    let function: unsafe extern "C" fn() -> std::ffi::c_int = pyo3::ffi::Py_IsInitialized;
    // SAFETY: `dladdr` reads the loader's tables for an address of a loaded
    // image and writes `info`, whose name it points at memory it owns
    #[expect(unsafe_code, reason = "the dynamic loader is only reached through C")]
    let named = unsafe { libc::dladdr(function as *const std::ffi::c_void, info.as_mut_ptr()) };
    // SAFETY: zeroed and then filled by `dladdr` when it returned non-zero
    #[expect(unsafe_code, reason = "reading what `dladdr` wrote")]
    let info = unsafe { info.assume_init() };
    if named == 0 || info.dli_fname.is_null() {
        return Err(
            "the dynamic loader did not say which file the interpreter was loaded from".to_string(),
        );
    }
    // SAFETY: `dli_fname` is a nul terminated path the loader keeps for the
    // life of the image, which is the life of the process
    #[expect(unsafe_code, reason = "reading what `dladdr` wrote")]
    let name = unsafe { std::ffi::CStr::from_ptr(info.dli_fname) };
    Ok(PathBuf::from(std::ffi::OsStr::from_bytes(name.to_bytes())))
}

#[cfg(all(test, unix))]
mod tests {
    use std::path::PathBuf;

    use super::{Snapshot, absent, binaries};

    #[test]
    fn a_prefix_that_cannot_be_resolved_refuses_only_the_build_check_and_names_itself() {
        let gone = std::env::temp_dir()
            .join(format!("bpd_moved_{}", std::process::id()))
            .join("a prefix moved away");
        let snapshot = Snapshot {
            image: Ok(PathBuf::from("/the image is never reached")),
            prefix: Ok(gone.clone()),
            path: Ok(vec![gone.join("lib")]),
            suffixes: Ok(vec![".so".to_string()]),
        };
        let reason = binaries(&snapshot).expect_err("the prefix does not exist");
        assert!(
            reason.contains(&gone.display().to_string()) && reason.contains("base_exec_prefix"),
            "{reason}"
        );

        // and what could not be taken as the agent armed is the reason given
        let snapshot = Snapshot {
            image: Err("the dynamic loader did not say".to_string()),
            ..snapshot
        };
        assert_eq!(
            binaries(&snapshot).expect_err("the image was not named"),
            "the dynamic loader did not say"
        );
    }

    #[test]
    fn a_standard_library_reached_through_a_link_to_its_prefix_is_still_its_own() {
        use super::in_the_standard_library;

        let root = std::env::temp_dir().join(format!("bpd_prefix_{}", std::process::id()));
        let real = root.join("Cellar/python/3.13");
        let dynload = real.join("lib/python3.13/lib-dynload");
        let packages = real.join("lib/python3.13/site-packages");
        std::fs::create_dir_all(&dynload).expect("the temporary directory is writable");
        std::fs::create_dir_all(&packages).expect("the temporary directory is writable");
        // homebrew's shape: the prefix is a link, and `sys.path` is under what
        // it points at
        let link = root.join("opt");
        std::os::unix::fs::symlink(&real, &link).expect("the temporary directory takes a link");
        let base = std::fs::canonicalize(&link).expect("the link was just made");

        let through_the_link = link.join("lib/python3.13/lib-dynload");
        let answers = [
            in_the_standard_library(&dynload, &base),
            in_the_standard_library(&through_the_link, &base),
            in_the_standard_library(&packages, &base),
            in_the_standard_library(&root, &base),
        ]
        .map(|answer| answer.expect("every directory asked about exists"));
        std::fs::remove_dir_all(&root).expect("the temporary directory was made here");
        assert_eq!(answers, [true, true, false, false]);
    }

    #[test]
    fn a_name_is_found_only_whole_and_at_the_end_of_a_literal() {
        let directory = std::env::temp_dir().join(format!("bpd_compiled_{}", std::process::id()));
        std::fs::create_dir_all(&directory).expect("the temporary directory is writable");
        let binary = directory.join("image");
        // `os.spawn` as the tail of a merged literal is there; `os.getxattr`
        // as the head of one, or with no nul after it, is not
        std::fs::write(
            &binary,
            b"\x7fELF\0posix.os.spawn\0os.getxattrs\0os.listxattr",
        )
        .expect("the temporary file is writable");
        let missing = absent(
            &[binary],
            vec!["os.spawn", "os.getxattr", "os.listxattr", "os.remove"],
        )
        .expect("the file was just written");
        assert_eq!(missing, ["os.getxattr", "os.listxattr", "os.remove"]);
        std::fs::remove_dir_all(&directory).expect("the temporary directory was made here");
    }
}
