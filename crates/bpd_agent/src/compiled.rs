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
//! windows is not read: its build has no configure, and the table's windows
//! half is what bpd has there

use std::path::PathBuf;
use std::sync::OnceLock;

use pyo3::prelude::*;
#[cfg(unix)]
use pyo3::types::PyModule;

/// the binaries, read off the interpreter when the agent armed
static BINARIES: OnceLock<Vec<PathBuf>> = OnceLock::new();

/// the names of each release's events this build was compiled without, worked
/// out the first time a catchpoint is set
static WITHOUT: OnceLock<Result<Vec<&'static str>, String>> = OnceLock::new();

/// find the build's binaries, while `sys.path` is still the interpreter's
pub(crate) fn remember(python: Python<'_>) -> PyResult<()> {
    if BINARIES.get().is_some() {
        return Ok(());
    }
    let binaries = binaries(python)?;
    if let Err(same) = BINARIES.set(binaries) {
        drop(same);
    }
    Ok(())
}

/// the events of `minor` this build was compiled without
///
/// # errors
///
/// a binary bpd found and could not read, named, since without it no name
/// can be said to be absent
pub(crate) fn without(minor: u8, platform: &str) -> Result<&'static [&'static str], String> {
    WITHOUT
        .get_or_init(|| {
            let wanted = bpd_core::catch::raised_in_c_only(minor, platform);
            if cfg!(windows) {
                return Ok(Vec::new());
            }
            absent(
                BINARIES.get().expect(
                    "the agent finds the binaries as it arms, and a catchpoint is set on \
                     an armed agent",
                ),
                wanted,
            )
        })
        .as_deref()
        .map_err(Clone::clone)
}

/// every name of `wanted` whose literal is in none of `binaries`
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

#[cfg(unix)]
fn binaries(python: Python<'_>) -> PyResult<Vec<PathBuf>> {
    let mut binaries = vec![interpreter_image()?];
    let sys = PyModule::import(python, "sys")?;
    let prefix: PathBuf = sys.getattr("base_exec_prefix")?.extract()?;
    let base = std::fs::canonicalize(&prefix).map_err(|error| {
        pyo3::exceptions::PyOSError::new_err(format!(
            "`{}`, the interpreter's `sys.base_exec_prefix`, could not be resolved to \
             find the standard library's extension modules under it: {error}",
            prefix.display()
        ))
    })?;
    let suffixes: Vec<String> = PyModule::import(python, "_imp")?
        .call_method0("extension_suffixes")?
        .extract()?;
    let entries: Vec<String> = sys.getattr("path")?.extract()?;
    for entry in entries {
        let directory = PathBuf::from(entry);
        // an entry that names no directory — a zip, or nothing — holds no
        // extension module, which cpython cannot load from either
        if !directory.is_dir() {
            continue;
        }
        let unlisted = |error: std::io::Error| {
            pyo3::exceptions::PyOSError::new_err(format!(
                "`{}`, a directory on `sys.path`, could not be read to find the \
                 standard library's extension modules: {error}",
                directory.display()
            ))
        };
        if !the_standard_librarys(&directory, &base).map_err(unlisted)? {
            continue;
        }
        for file in std::fs::read_dir(&directory).map_err(unlisted)? {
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
fn the_standard_librarys(
    directory: &std::path::Path,
    base: &std::path::Path,
) -> std::io::Result<bool> {
    let directory = std::fs::canonicalize(directory)?;
    Ok(directory.starts_with(base)
        && !directory.components().any(|part| {
            matches!(
                part.as_os_str().to_str(),
                Some("site-packages" | "dist-packages")
            )
        }))
}

#[cfg(not(unix))]
fn binaries(_python: Python<'_>) -> PyResult<Vec<PathBuf>> {
    Ok(Vec::new())
}

/// the file the interpreter's own code was loaded from
///
/// asked of the dynamic loader about a function of the C api, so it is
/// `libpython` for a shared build and the executable for a static one, with no
/// guess at which this build is
#[cfg(unix)]
fn interpreter_image() -> PyResult<PathBuf> {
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
        return Err(pyo3::exceptions::PyRuntimeError::new_err(
            "the dynamic loader did not say which file the interpreter was loaded from",
        ));
    }
    // SAFETY: `dli_fname` is a nul terminated path the loader keeps for the
    // life of the image, which is the life of the process
    #[expect(unsafe_code, reason = "reading what `dladdr` wrote")]
    let name = unsafe { std::ffi::CStr::from_ptr(info.dli_fname) };
    Ok(PathBuf::from(std::ffi::OsStr::from_bytes(name.to_bytes())))
}

#[cfg(test)]
mod tests {
    use super::absent;

    #[cfg(unix)]
    #[test]
    fn a_standard_library_reached_through_a_link_to_its_prefix_is_still_its_own() {
        use super::the_standard_librarys;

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
            the_standard_librarys(&dynload, &base),
            the_standard_librarys(&through_the_link, &base),
            the_standard_librarys(&packages, &base),
            the_standard_librarys(&root, &base),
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
