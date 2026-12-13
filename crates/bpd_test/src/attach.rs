//! what a test of `bpd attach` needs: a `bpd` the platform lets attach, and a
//! program bpd did not start
//!
//! macos gives a task port for another process to a caller signed with
//! `com.apple.security.cs.debugger`, and cargo signs what it links ad hoc with
//! nothing. so the `bpd` a test attaches with is a **copy** of the one cargo
//! built, beside it — where the agent build is found — signed with the
//! entitlements file the release signs with. a copy rather than the artifact
//! itself, because signing rewrites the file, and a test binary running the
//! artifact meanwhile would be running a file whose signature changed under it
//!
//! linux needs nothing of bpd's, and the program has to let it in: a runner
//! whose yama `ptrace_scope` is 1 lets a process read another's memory only
//! when it is an ancestor, or when the target has named it with
//! `PR_SET_PTRACER`. bpd is never the program's ancestor here — the test
//! starts both — so [`Target`] opts in, the way a program meant to be attached
//! to on such a machine does

use std::io::{BufRead as _, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

/// the `bpd` to attach with: `built`, or on macos a signed copy of it
///
/// # panics
///
/// when the copy cannot be made or signed, saying what failed
pub fn bpd_that_can_attach(built: &Path) -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        static SIGNED: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
        SIGNED.get_or_init(|| signed_copy(built)).clone()
    }
    #[cfg(not(target_os = "macos"))]
    {
        built.to_path_buf()
    }
}

/// the interpreter this run carries an agent for, when it is one bpd can
/// attach to
///
/// `None` on a run whose agent was built for an interpreter older than PEP 768
/// — the 3.13 entries of the CI matrix — and only once `bpd` has been shown to
/// **refuse** that interpreter, by name: a test that needs a program attached
/// to proves the refusal there instead of proving nothing
///
/// # panics
///
/// when the older interpreter is not refused the way it has to be
pub fn attachable(bpd: &Path) -> Option<&'static bpd_core::python::Capabilities> {
    let interpreter = crate::agent::matching_interpreter();
    let minimum = bpd_core::python::MINIMUM_ATTACH;
    if interpreter.version >= minimum {
        return Some(interpreter);
    }
    let directory = tempfile::tempdir().expect("a temporary directory can be made");
    let target = Target::start(
        &interpreter.executable,
        directory.path(),
        "import os, time\nprint(\"ready\", flush=True)\nwhile not os.path.exists(\"go\"):\n    time.sleep(0.005)\n",
        &[],
        |_| {},
    );
    let refused = Command::new(bpd)
        .args(["attach", &target.pid().to_string()])
        .output()
        .expect("the binary was built by the same cargo invocation as this test");
    let said = String::from_utf8_lossy(&refused.stderr);
    assert!(
        !refused.status.success()
            && said.contains(&format!("runs python {}", interpreter.version))
            && said.contains(&format!(
                "needs {}.{} or newer",
                minimum.major, minimum.minor
            )),
        "python {} is older than PEP 768 and was not refused by name: {said}",
        interpreter.version
    );
    std::fs::write(directory.path().join("go"), "").expect("the marker can be written");
    None
}

/// the entitlements a `bpd` that attaches carries, the release's own file
pub fn entitlements() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("bpd")
        .join("debugger.entitlements")
}

#[cfg(target_os = "macos")]
fn signed_copy(built: &Path) -> PathBuf {
    let copy = built.with_file_name("bpd-entitled");
    let lock_path = built.with_file_name(".bpd-entitled.lock");
    let lock = std::fs::File::create(&lock_path)
        .unwrap_or_else(|error| panic!("`{}` could not be made: {error}", lock_path.display()));
    // another test binary may be signing at the same moment
    lock.lock()
        .unwrap_or_else(|error| panic!("`{}` could not be locked: {error}", lock_path.display()));

    let bytes = std::fs::read(built)
        .unwrap_or_else(|error| panic!("`{}` could not be read: {error}", built.display()));
    let stamp = copy.with_extension("source");
    let digest = format!(
        "{:x}",
        sha2::Digest::finalize(<sha2::Sha256 as sha2::Digest>::new_with_prefix(&bytes))
    );
    let current = std::fs::read_to_string(&stamp).is_ok_and(|was| was == digest) && copy.is_file();
    if !current {
        let staging = built.with_file_name(".bpd-entitled.staging");
        std::fs::write(&staging, &bytes).unwrap_or_else(|error| {
            panic!("`{}` could not be written: {error}", staging.display())
        });
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&staging, std::fs::Permissions::from_mode(0o755))
                .unwrap_or_else(|error| {
                    panic!(
                        "`{}` could not be made executable: {error}",
                        staging.display()
                    )
                });
        }
        let signed = Command::new("codesign")
            .args(["--force", "--sign", "-", "--entitlements"])
            .arg(entitlements())
            .arg(&staging)
            .output()
            .unwrap_or_else(|error| panic!("`codesign` could not be run: {error}"));
        assert!(
            signed.status.success(),
            "`codesign` could not sign `{}`: {}",
            staging.display(),
            String::from_utf8_lossy(&signed.stderr)
        );
        std::fs::rename(&staging, &copy).unwrap_or_else(|error| {
            panic!("`{}` could not be put in place: {error}", copy.display())
        });
        std::fs::write(&stamp, &digest)
            .unwrap_or_else(|error| panic!("`{}` could not be written: {error}", stamp.display()));
    }
    copy
}

/// a python program started by the test, not by bpd, and running
///
/// it prints `ready` once everything above `ready_after` in its source has run,
/// and is killed when this is dropped if it has not ended by then
pub struct Target {
    child: Child,
    output: BufReader<ChildStdout>,
    /// every line it has printed so far
    pub said: Vec<String>,
}

/// what a target runs before the program: on linux, the opt in to being read
/// by a process that is not its ancestor — see the module note
///
/// a `sitecustomize` rather than lines put ahead of the script, so that the
/// lines of the script are the lines a test names
const OPT_IN: &str = r#"import sys
if sys.platform == "linux":
    import ctypes
    # PR_SET_PTRACER, PR_SET_PTRACER_ANY
    ctypes.CDLL(None, use_errno=True).prctl(0x59616D61, ctypes.c_ulong(-1), 0, 0, 0)
"#;

impl Target {
    /// run `script` under `interpreter`, with the module files `beside` it,
    /// and wait for it to print `ready`
    ///
    /// `configure` is given the command before the script is added to it, so
    /// an argument it adds is an interpreter option
    ///
    /// # panics
    ///
    /// when it cannot be started, or ends or takes a minute before saying
    /// `ready`, with what it said
    pub fn start(
        interpreter: &Path,
        directory: &Path,
        script: &str,
        beside: &[(&str, &str)],
        configure: impl FnOnce(&mut Command),
    ) -> Self {
        Self::start_with(interpreter, directory, script, beside, true, configure)
    }

    /// the same, without the linux opt in, for a test of what happens when a
    /// program does not make it
    ///
    /// # panics
    ///
    /// as [`Self::start`]
    pub fn start_without_opting_in(
        interpreter: &Path,
        directory: &Path,
        script: &str,
        beside: &[(&str, &str)],
    ) -> Self {
        Self::start_with(interpreter, directory, script, beside, false, |_| {})
    }

    /// run the program at `program` with `arguments`, in `directory`, and wait
    /// for it to print `ready`: a program already on disk, such as the runner
    /// of a basedpython build
    ///
    /// # panics
    ///
    /// as [`Self::start`]
    pub fn start_program(
        interpreter: &Path,
        directory: &Path,
        program: &Path,
        arguments: &[std::ffi::OsString],
    ) -> Self {
        Self::run(interpreter, directory, program, arguments, true, |_| {})
    }

    fn start_with(
        interpreter: &Path,
        directory: &Path,
        script: &str,
        beside: &[(&str, &str)],
        opt_in: bool,
        configure: impl FnOnce(&mut Command),
    ) -> Self {
        for (name, source) in beside {
            let path = directory.join(name);
            std::fs::write(&path, source).unwrap_or_else(|error| {
                panic!("`{}` could not be written: {error}", path.display())
            });
        }
        let path = directory.join("target.py");
        std::fs::write(&path, script)
            .unwrap_or_else(|error| panic!("`{}` could not be written: {error}", path.display()));
        Self::run(interpreter, directory, &path, &[], opt_in, configure)
    }

    fn run(
        interpreter: &Path,
        directory: &Path,
        path: &Path,
        arguments: &[std::ffi::OsString],
        opt_in: bool,
        configure: impl FnOnce(&mut Command),
    ) -> Self {
        let mut command = Command::new(interpreter);
        if opt_in {
            let site = directory.join("opt-in");
            std::fs::create_dir_all(&site)
                .unwrap_or_else(|error| panic!("`{}` could not be made: {error}", site.display()));
            std::fs::write(site.join("sitecustomize.py"), OPT_IN).unwrap_or_else(|error| {
                panic!("`{}` could not be written: {error}", site.display())
            });
            command.env("PYTHONPATH", &site);
        }
        // before the script, so that what it adds may be interpreter options
        configure(&mut command);
        command
            .arg(path)
            .args(arguments)
            .current_dir(directory)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        let mut child = command.spawn().unwrap_or_else(|error| {
            panic!("`{}` could not be started: {error}", interpreter.display())
        });
        let output = BufReader::new(child.stdout.take().expect("stdout was asked for"));
        let mut target = Self {
            child,
            output,
            said: Vec::new(),
        };
        target.until("ready", Duration::from_mins(1));
        target
    }

    /// the process id
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// read what it prints until a line equal to `wanted`
    ///
    /// # panics
    ///
    /// when it ends first, or `patience` passes, with what it said
    pub fn until(&mut self, wanted: &str, patience: Duration) {
        let deadline = Instant::now() + patience;
        loop {
            let mut line = String::new();
            let read = self
                .output
                .read_line(&mut line)
                .expect("the target's stdout is a pipe this test holds");
            assert!(
                read > 0,
                "the target ended before printing `{wanted}`, having said {:?}",
                self.said
            );
            let line = line.trim_end().to_owned();
            self.said.push(line.clone());
            if line == wanted {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "the target did not print `{wanted}` within {patience:?}, having said {:?}",
                self.said
            );
        }
    }

    /// wait for it to end, and say how
    ///
    /// # panics
    ///
    /// when it has not ended within a minute
    pub fn ended(&mut self) -> std::process::ExitStatus {
        let deadline = Instant::now() + Duration::from_mins(1);
        loop {
            if let Some(status) = self
                .child
                .try_wait()
                .expect("the target is a child of this test")
            {
                return status;
            }
            assert!(
                Instant::now() < deadline,
                "the target did not end within a minute"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// whether it is still running
    pub fn running(&mut self) -> bool {
        self.child
            .try_wait()
            .expect("the target is a child of this test")
            .is_none()
    }
}

impl Drop for Target {
    fn drop(&mut self) {
        if self.running() {
            // a test that failed part way leaves its target running, and a
            // target nobody ends outlives the suite
            drop(self.child.kill());
            drop(self.child.wait());
        }
    }
}
