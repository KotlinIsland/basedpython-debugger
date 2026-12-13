//! another process's memory on linux, through `process_vm_readv` and
//! `process_vm_writev`
//!
//! both are allowed exactly when the kernel would let this process ptrace the
//! target — `PTRACE_MODE_ATTACH_REALCREDS` — and nothing here ptraces anything.
//! measured in a container: the same user and a dumpable target is enough with
//! no capability, a different user or a target that made itself non-dumpable
//! needs `CAP_SYS_PTRACE`, and the first thing to fail is opening the target's
//! `/proc/<pid>/maps`, with `EACCES`. yama, where the kernel has it, narrows
//! that further by `ptrace_scope`, which is why the refusal reads it
//!
//! cpython falls back to writing `/proc/<pid>/mem` when `process_vm_writev` is
//! missing (`ENOSYS`). this does not: a kernel without the call is older than
//! 3.2, and one write path is one thing to have verified

#![expect(
    unsafe_code,
    reason = "`process_vm_readv` and `process_vm_writev` have no safe binding: \
              each call below states what it relies on"
)]

use std::io;

use super::Refused;

/// the ELF section cpython puts `_PyRuntime` in
const SECTION: &str = ".PyRuntime";

/// a process whose memory this one may read and write
#[derive(Debug)]
pub(crate) struct Handle {
    pid: i32,
}

/// `pid`, once its memory map has been read — the first thing the kernel's
/// access check guards
pub(crate) fn open(pid: i32) -> Result<Handle, Refused> {
    let pid_number = pid.unsigned_abs();
    match std::fs::read_to_string(format!("/proc/{pid}/maps")) {
        Ok(_) => Ok(Handle { pid }),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            Err(Refused::NoSuchProcess { pid: pid_number })
        }
        Err(error) => Err(not_permitted(
            pid_number,
            &format!("reading `/proc/{pid}/maps`"),
            &error,
        )),
    }
}

/// why the kernel refused, with what decides it on this machine
pub(crate) fn not_permitted(pid: u32, what: &str, error: &io::Error) -> Refused {
    Refused::NotPermitted {
        pid,
        what: what.to_string(),
        error: error.to_string(),
        yama: std::fs::read_to_string("/proc/sys/kernel/yama/ptrace_scope")
            .ok()
            .and_then(|scope| scope.trim().parse().ok()),
    }
}

impl Handle {
    /// read `into.len()` bytes at `address`
    pub(crate) fn read(&self, address: u64, into: &mut [u8]) -> Result<(), String> {
        let local = libc::iovec {
            iov_base: into.as_mut_ptr().cast(),
            iov_len: into.len(),
        };
        let remote = libc::iovec {
            iov_base: usize::try_from(address)
                .expect("a 64-bit address")
                .cast_mut_ptr(),
            iov_len: into.len(),
        };
        // SAFETY: `local` describes `into`, which is writable for its length.
        // `remote` is an address in the other process, which the kernel checks
        let read = unsafe {
            libc::process_vm_readv(self.pid, &raw const local, 1, &raw const remote, 1, 0)
        };
        whole(read, into.len()).map_err(|error| format!("`process_vm_readv` failed with {error}"))
    }

    /// write `from` at `address`
    pub(crate) fn write(&self, address: u64, from: &[u8]) -> Result<(), String> {
        let local = libc::iovec {
            iov_base: from.as_ptr().cast_mut().cast(),
            iov_len: from.len(),
        };
        let remote = libc::iovec {
            iov_base: usize::try_from(address)
                .expect("a 64-bit address")
                .cast_mut_ptr(),
            iov_len: from.len(),
        };
        // SAFETY: `local` describes `from`, which the kernel only reads.
        // `remote` is an address in the other process, which the kernel checks
        let written = unsafe {
            libc::process_vm_writev(self.pid, &raw const local, 1, &raw const remote, 1, 0)
        };
        whole(written, from.len())
            .map_err(|error| format!("`process_vm_writev` failed with {error}"))
    }

    /// the address of `_PyRuntime` in the target, found the way cpython's own
    /// `sys.remote_exec` finds it
    ///
    /// every file mapped at offset 0 whose name contains `python`, the ELF
    /// section `.PyRuntime` in it, at `start + sh_addr - load`, where `load` is
    /// the first `PT_LOAD`'s address rounded down to its alignment. the file is
    /// read through `/proc/<pid>/root`, so it is the target's file even when it
    /// sees a different filesystem than bpd does. the first match is often the
    /// executable with no such section, and the interpreter's `libpython` is
    /// further down — measured on the `python:3.14` image — so the scan goes on
    /// past a file that does not hold it
    pub(crate) fn runtime(
        &self,
        holds_cookie: impl Fn(u64, &str) -> bool,
    ) -> Result<Result<u64, Vec<String>>, Refused> {
        let pid_number = self.pid.unsigned_abs();
        let maps =
            std::fs::read_to_string(format!("/proc/{}/maps", self.pid)).map_err(|error| {
                not_permitted(
                    pid_number,
                    &format!("reading `/proc/{}/maps`", self.pid),
                    &error,
                )
            })?;
        let mut looked = Vec::new();
        for line in maps.lines() {
            let mut fields = line.split_ascii_whitespace();
            let (Some(range), Some(_perms), Some(offset), Some(_device), Some(_inode)) = (
                fields.next(),
                fields.next(),
                fields.next(),
                fields.next(),
                fields.next(),
            ) else {
                continue;
            };
            let path = fields.collect::<Vec<_>>().join(" ");
            if !path.starts_with('/') || path.ends_with(" (deleted)") {
                continue;
            }
            if u64::from_str_radix(offset, 16).ok() != Some(0) {
                continue;
            }
            let file = path.rsplit('/').next().unwrap_or(&path);
            if !file.contains("python") {
                continue;
            }
            let Some(start) = range
                .split_once('-')
                .and_then(|(start, _)| u64::from_str_radix(start, 16).ok())
            else {
                continue;
            };
            looked.push(path.clone());
            let through_root = format!("/proc/{}/root{path}", self.pid);
            let Ok(image) = std::fs::read(&through_root) else {
                continue;
            };
            if let Some((address, load)) = section_of(&image)
                && let Some(runtime) = (start + address).checked_sub(load)
                && holds_cookie(runtime, &path)
            {
                return Ok(Ok(runtime));
            }
        }
        Ok(Err(looked))
    }

    /// the effective uid the process runs as, from the second field of
    /// `Uid:` in its status
    pub(crate) fn uid(&self) -> Result<u32, String> {
        let status = std::fs::read_to_string(format!("/proc/{}/status", self.pid))
            .map_err(|error| error.to_string())?;
        status
            .lines()
            .find_map(|line| line.strip_prefix("Uid:"))
            .and_then(|ids| ids.split_ascii_whitespace().nth(1))
            .and_then(|effective| effective.parse().ok())
            .ok_or_else(|| "its status has no `Uid:` line with an effective uid".to_owned())
    }

    /// whether the process is still there
    pub(crate) fn alive(&self) -> bool {
        std::path::Path::new(&format!("/proc/{}", self.pid)).exists()
    }
}

/// `.PyRuntime`'s `sh_addr`, and the image's load address, in a 64-bit ELF
fn section_of(image: &[u8]) -> Option<(u64, u64)> {
    if image.get(..4)? != b"\x7fELF" || *image.get(4)? != 2 {
        return None;
    }
    let half = |at: usize| -> Option<u64> {
        Some(u64::from(u16::from_ne_bytes(
            image.get(at..at + 2)?.try_into().ok()?,
        )))
    };
    let word = |at: usize| -> Option<u64> {
        Some(u64::from(u32::from_ne_bytes(
            image.get(at..at + 4)?.try_into().ok()?,
        )))
    };
    let long = |at: usize| -> Option<u64> {
        Some(u64::from_ne_bytes(image.get(at..at + 8)?.try_into().ok()?))
    };
    let index = |value: u64| usize::try_from(value).ok();

    let program_headers = index(long(0x20)?)?;
    let section_headers = index(long(0x28)?)?;
    let program_size = index(half(0x36)?)?;
    let program_count = index(half(0x38)?)?;
    let section_size = index(half(0x3a)?)?;
    let section_count = index(half(0x3c)?)?;
    let names_index = index(half(0x3e)?)?;

    let header = |at: usize| section_headers + at * section_size;
    let names = index(long(header(names_index) + 24)?)?;

    let mut address = None;
    for at in 0..section_count {
        let name = names + index(word(header(at))?)?;
        let end = image.get(name..)?.iter().position(|byte| *byte == 0)?;
        if &image[name..name + end] == SECTION.as_bytes() {
            address = Some(long(header(at) + 16)?);
            break;
        }
    }
    let address = address?;

    for at in 0..program_count {
        let start = program_headers + at * program_size;
        // `PT_LOAD`
        if word(start)? == 1 {
            let vaddr = long(start + 16)?;
            let align = long(start + 48)?.max(1);
            return Some((address, vaddr - vaddr % align));
        }
    }
    None
}

/// a whole transfer, or the error that stopped it
fn whole(transferred: isize, wanted: usize) -> Result<(), io::Error> {
    match usize::try_from(transferred) {
        Err(_) => Err(io::Error::last_os_error()),
        Ok(done) if done == wanted => Ok(()),
        Ok(done) => Err(io::Error::other(format!(
            "{done} of {wanted} bytes were transferred"
        ))),
    }
}

/// an address in another process, as the pointer type `iovec` carries
trait AsRemote {
    fn cast_mut_ptr(self) -> *mut libc::c_void;
}

impl AsRemote for usize {
    fn cast_mut_ptr(self) -> *mut libc::c_void {
        // an address in **another** process: never dereferenced here, only
        // handed to the kernel, which checks it against that process's map
        std::ptr::without_provenance_mut(self)
    }
}
