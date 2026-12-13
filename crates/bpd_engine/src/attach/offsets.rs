//! `_Py_DebugOffsets`, read out of another process
//!
//! the structure is cpython's own table of where things are in its runtime,
//! burned into the `PyRuntime` section so that a process outside it can find
//! them. every field is a `uint64_t`, so a layout is a list of positions
//!
//! the positions are **per minor version** and written down here per minor,
//! because the structure is not stable across them: 3.15 inserts fields into
//! `thread_state` and adds whole structs ahead of `debugger_support`, which
//! moves `debugger_support` from position 89 to 105. the gil and free-threaded
//! builds of one minor share a header byte for byte, and what differs between
//! them is the values. a minor this table does not have is refused by name —
//! reading it with a neighbour's positions would write a script path into
//! whatever happens to be there
//!
//! the positions were read off the headers of the installed 3.14.10, 3.14.10t
//! and 3.15.2 with `offsetof`, and every attach checks what it read against
//! what cpython guarantees about it — see [`Offsets::check`] — which is how a
//! wrong row here becomes a refusal naming the field rather than a write into
//! another process's memory

use std::fmt;

/// the bytes every `_Py_DebugOffsets` starts with
pub(crate) const COOKIE: &[u8; 8] = b"xdebugpy";

/// the bytes of the prefix every layout shares: the cookie, `version` and
/// `free_threaded`
pub(crate) const PREFIX: usize = 24;

/// `_Py_MAX_SCRIPT_PATH_SIZE`, the size of the buffer a script path is written
/// into — the same in every release that has the buffer
const SCRIPT_PATH_SIZE: u64 = 512;

/// a `PY_VERSION_HEX`, taken apart
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Version {
    pub(crate) major: u8,
    pub(crate) minor: u8,
    pub(crate) micro: u8,
    /// `0xA` alpha, `0xB` beta, `0xC` release candidate, `0xF` final
    level: u8,
    serial: u8,
}

impl Version {
    /// the version a `PY_VERSION_HEX` spells
    pub(crate) const fn from_hex(hex: u64) -> Self {
        Self {
            major: ((hex >> 24) & 0xff) as u8,
            minor: ((hex >> 16) & 0xff) as u8,
            micro: ((hex >> 8) & 0xff) as u8,
            level: ((hex >> 4) & 0xf) as u8,
            serial: (hex & 0xf) as u8,
        }
    }

    /// whether this is a final release rather than an alpha, a beta or a
    /// release candidate
    pub(crate) const fn is_final(self) -> bool {
        self.level == 0xf
    }
}

impl fmt::Display for Version {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}.{}.{}", self.major, self.minor, self.micro)?;
        match self.level {
            0xa => write!(formatter, "a{}", self.serial),
            0xb => write!(formatter, "b{}", self.serial),
            0xc => write!(formatter, "rc{}", self.serial),
            0xf => Ok(()),
            other => write!(formatter, " (release level {other:#x})"),
        }
    }
}

/// where the fields bpd reads and writes are, in one minor's structure
///
/// each is a position in the structure counted in `uint64_t`s, not a byte
/// offset — the structure is nothing but those
#[derive(Debug, Clone, Copy)]
struct Layout {
    /// how many `uint64_t`s the whole structure is
    length: usize,
    runtime_size: usize,
    interpreters_head: usize,
    interpreter_size: usize,
    interpreter_id: usize,
    interpreter_next: usize,
    threads_main: usize,
    thread_size: usize,
    eval_breaker: usize,
    remote_debugger_support: usize,
    remote_debugging_enabled: usize,
    pending_call: usize,
    script_path: usize,
    script_path_size: usize,
}

/// 3.14, gil and free-threaded: `offsetof(_Py_DebugOffsets, …) / 8` on the
/// 3.14.10 and 3.14.10t headers
const THREE_FOURTEEN: Layout = Layout {
    length: 95,
    runtime_size: 3,
    interpreters_head: 5,
    interpreter_size: 6,
    interpreter_id: 7,
    interpreter_next: 8,
    threads_main: 10,
    thread_size: 22,
    eval_breaker: 89,
    remote_debugger_support: 90,
    remote_debugging_enabled: 91,
    pending_call: 92,
    script_path: 93,
    script_path_size: 94,
};

/// 3.15: the same on the 3.15.2 headers. `thread_state` grew by three fields
/// and four structs came in ahead of `debugger_support`
const THREE_FIFTEEN: Layout = Layout {
    length: 111,
    runtime_size: 3,
    interpreters_head: 5,
    interpreter_size: 6,
    interpreter_id: 7,
    interpreter_next: 8,
    threads_main: 10,
    thread_size: 22,
    eval_breaker: 105,
    remote_debugger_support: 106,
    remote_debugging_enabled: 107,
    pending_call: 108,
    script_path: 109,
    script_path_size: 110,
};

/// the layout of a minor bpd knows, if it knows it
const fn layout_of(version: Version) -> Option<Layout> {
    match (version.major, version.minor) {
        (3, 14) => Some(THREE_FOURTEEN),
        (3, 15) => Some(THREE_FIFTEEN),
        _ => None,
    }
}

/// the minors there is a layout for, for a refusal that names them
pub(crate) const KNOWN: &str = "3.14 and 3.15";

/// the shared prefix, read
#[derive(Debug, Clone, Copy)]
pub(crate) struct Prefix {
    pub(crate) version: Version,
    pub(crate) free_threaded: bool,
}

impl Prefix {
    /// read the prefix, or `None` when the bytes do not start with the cookie
    pub(crate) fn parse(bytes: &[u8; PREFIX]) -> Option<Self> {
        if &bytes[..8] != COOKIE {
            return None;
        }
        Some(Self {
            version: Version::from_hex(word(bytes, 1)),
            free_threaded: word(bytes, 2) != 0,
        })
    }

    /// how many bytes the whole structure is, for a release whose layout is
    /// known
    pub(crate) fn length(self) -> Option<usize> {
        layout_of(self.version).map(|layout| layout.length * 8)
    }
}

/// the offsets bpd uses, read out of a process and checked
#[derive(Debug, Clone, Copy)]
pub(crate) struct Offsets {
    /// `runtime_state.interpreters_head`, from the start of `_PyRuntime`
    pub(crate) interpreters_head: u64,
    /// `interpreter_state.id`, an `int64_t`: 0 is the main interpreter
    pub(crate) interpreter_id: u64,
    /// `interpreter_state.next`, the interpreter made before this one
    pub(crate) interpreter_next: u64,
    /// `interpreter_state.threads_main`, from the start of an interpreter
    pub(crate) threads_main: u64,
    /// `interpreter_state` `config.remote_debug`, an `int`
    pub(crate) remote_debugging_enabled: u64,
    /// `thread_state.eval_breaker`, a `uintptr_t`
    pub(crate) eval_breaker: u64,
    /// where the script path is written, from the start of a thread state
    pub(crate) script_path: u64,
    /// where the pending flag is written, from the start of a thread state
    pub(crate) pending_call: u64,
    /// how long a path the buffer holds, its terminator included
    pub(crate) script_path_size: u64,
}

/// an offset read out of the target that cannot be what cpython wrote there
///
/// not a refusal about the target: the target is fine, and bpd's table of
/// where its fields are is wrong for it. it names the field so the row in
/// [`THREE_FOURTEEN`] or [`THREE_FIFTEEN`] that disagrees can be found
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Inconsistent {
    pub(crate) field: &'static str,
    pub(crate) value: u64,
    pub(crate) bound: String,
}

impl Offsets {
    /// read the fields out of the whole structure, and check them
    ///
    /// `bytes` is `prefix.length()` bytes long — the caller read exactly that
    pub(crate) fn read(prefix: Prefix, bytes: &[u8]) -> Result<Self, Inconsistent> {
        let layout = layout_of(prefix.version)
            .expect("the caller read the structure at the length this layout gave");
        assert_eq!(
            bytes.len(),
            layout.length * 8,
            "the structure was read at the length its own layout gives"
        );
        let at = |position: usize| word(bytes, position);

        let read = Self {
            interpreters_head: at(layout.interpreters_head),
            interpreter_id: at(layout.interpreter_id),
            interpreter_next: at(layout.interpreter_next),
            threads_main: at(layout.threads_main),
            remote_debugging_enabled: at(layout.remote_debugging_enabled),
            eval_breaker: at(layout.eval_breaker),
            script_path: at(layout.remote_debugger_support) + at(layout.script_path),
            pending_call: at(layout.remote_debugger_support) + at(layout.pending_call),
            script_path_size: at(layout.script_path_size),
        };
        read.check(
            at(layout.runtime_size),
            at(layout.interpreter_size),
            at(layout.thread_size),
        )?;
        Ok(read)
    }

    /// what cpython guarantees about these values, held against what was read
    ///
    /// every offset is into a structure whose size is in the same table, so it
    /// is inside that size; the pending flag and the path are fields of one
    /// struct inside the thread state; the path buffer is
    /// `_Py_MAX_SCRIPT_PATH_SIZE`. a layout row pointing at a neighbouring
    /// field fails at least one of these, because no neighbour of any of them
    /// is a size of 512 with offsets this shape around it
    fn check(
        self,
        runtime_size: u64,
        interpreter_size: u64,
        thread_size: u64,
    ) -> Result<(), Inconsistent> {
        let inside = |field: &'static str, value: u64, width: u64, size: u64, of: &str| {
            if value.checked_add(width).is_some_and(|end| end <= size) {
                Ok(())
            } else {
                Err(Inconsistent {
                    field,
                    value,
                    bound: format!("{of}, which is {size} bytes"),
                })
            }
        };
        if self.script_path_size != SCRIPT_PATH_SIZE {
            return Err(Inconsistent {
                field: "debugger_support.debugger_script_path_size",
                value: self.script_path_size,
                bound: format!("exactly {SCRIPT_PATH_SIZE}, `_Py_MAX_SCRIPT_PATH_SIZE`"),
            });
        }
        inside(
            "runtime_state.interpreters_head",
            self.interpreters_head,
            8,
            runtime_size,
            "`_PyRuntimeState`",
        )?;
        inside(
            "interpreter_state.id",
            self.interpreter_id,
            8,
            interpreter_size,
            "`PyInterpreterState`",
        )?;
        inside(
            "interpreter_state.next",
            self.interpreter_next,
            8,
            interpreter_size,
            "`PyInterpreterState`",
        )?;
        inside(
            "interpreter_state.threads_main",
            self.threads_main,
            8,
            interpreter_size,
            "`PyInterpreterState`",
        )?;
        inside(
            "debugger_support.remote_debugging_enabled",
            self.remote_debugging_enabled,
            4,
            interpreter_size,
            "`PyInterpreterState`",
        )?;
        inside(
            "debugger_support.eval_breaker",
            self.eval_breaker,
            8,
            thread_size,
            "`PyThreadState`",
        )?;
        inside(
            "debugger_support.debugger_pending_call",
            self.pending_call,
            4,
            thread_size,
            "`PyThreadState`",
        )?;
        inside(
            "debugger_support.debugger_script_path",
            self.script_path,
            SCRIPT_PATH_SIZE,
            thread_size,
            "`PyThreadState`",
        )?;
        // `_PyRemoteDebuggerSupport` is `{ int32_t debugger_pending_call; char
        // debugger_script_path[512]; }`, so the path is right after the flag
        if self.script_path != self.pending_call + 4 {
            return Err(Inconsistent {
                field: "debugger_support.debugger_script_path",
                value: self.script_path,
                bound: format!(
                    "four bytes after `debugger_pending_call`, at {}, which is how \
                     `_PyRemoteDebuggerSupport` is laid out",
                    self.pending_call + 4
                ),
            });
        }
        Ok(())
    }
}

/// the `uint64_t` at `position`, in the byte order of this machine
///
/// the target's byte order is this machine's: a process is attached to on the
/// machine it runs on
fn word(bytes: &[u8], position: usize) -> u64 {
    let start = position * 8;
    u64::from_ne_bytes(
        bytes[start..start + 8]
            .try_into()
            .expect("eight bytes were sliced"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_version_reads_as_cpython_spells_it() {
        assert_eq!(Version::from_hex(0x030e_0af0).to_string(), "3.14.10");
        assert!(Version::from_hex(0x030e_0af0).is_final());
        assert_eq!(Version::from_hex(0x030f_00c1).to_string(), "3.15.0rc1");
        assert!(!Version::from_hex(0x030f_00c1).is_final());
        assert_eq!(Version::from_hex(0x0310_00a2).to_string(), "3.16.0a2");
    }

    #[test]
    fn bytes_that_do_not_start_with_the_cookie_are_not_offsets() {
        assert!(Prefix::parse(&[0; PREFIX]).is_none());
    }

    #[test]
    fn a_layout_pointing_at_the_wrong_field_is_caught() {
        // the 3.14 values cpython really writes, with one row of the table
        // pointing one field early: the size of the path buffer is then read
        // out of the path's offset
        let mut words = vec![0_u64; THREE_FOURTEEN.length];
        words[0] = u64::from_ne_bytes(*COOKIE);
        words[1] = 0x030e_0af0;
        words[THREE_FOURTEEN.runtime_size] = 4096;
        words[THREE_FOURTEEN.interpreters_head] = 40;
        words[THREE_FOURTEEN.interpreter_size] = 8192;
        words[THREE_FOURTEEN.threads_main] = 80;
        words[THREE_FOURTEEN.thread_size] = 2048;
        words[THREE_FOURTEEN.eval_breaker] = 24;
        words[THREE_FOURTEEN.remote_debugger_support] = 1000;
        words[THREE_FOURTEEN.remote_debugging_enabled] = 200;
        words[THREE_FOURTEEN.pending_call] = 0;
        words[THREE_FOURTEEN.script_path] = 4;
        words[THREE_FOURTEEN.script_path_size] = 512;
        let bytes: Vec<u8> = words.iter().flat_map(|word| word.to_ne_bytes()).collect();
        let prefix = Prefix::parse(bytes[..PREFIX].try_into().expect("24 bytes"))
            .expect("the cookie is there");

        let read = Offsets::read(prefix, &bytes).expect("these are the values cpython writes");
        assert_eq!(read.script_path, 1004);

        let mut shifted = words;
        shifted[THREE_FOURTEEN.script_path_size] = 4;
        let bytes: Vec<u8> = shifted.iter().flat_map(|word| word.to_ne_bytes()).collect();
        let refused =
            Offsets::read(prefix, &bytes).expect_err("a path buffer of 4 bytes is not cpython's");
        assert_eq!(refused.field, "debugger_support.debugger_script_path_size");
    }
}
