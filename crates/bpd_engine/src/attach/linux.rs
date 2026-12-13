//! another process's memory on linux, through `process_vm_readv` and
//! `process_vm_writev`
//!
//! both are allowed exactly when the kernel would let this process ptrace the
//! target — `PTRACE_MODE_ATTACH_REALCREDS` — and nothing here ptraces anything.
//! measured in a container: the same user and a dumpable target is enough with
//! no capability, a different user or a target that made itself non-dumpable
//! needs `CAP_SYS_PTRACE`, and the first thing to fail is opening the target's
//! `/proc/<pid>/maps`, with `EACCES`. yama, where the kernel has it, narrows
//! that further by `ptrace_scope`, which is why the refusal reads it — and it
//! narrows only the attach mode, so under yama the maps open and the first
//! thing to fail is the first read of memory, with `EPERM`. measured on
//! github's ubuntu runners, scope 1: the refusal was said as a `libpython`
//! holding no debug offsets until [`Handle::first_read`] said it as one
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

use super::elf::section_of;
use super::{Looked, Refused};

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
        self.read_as_the_kernel_answers(address, into)
            .map_err(|error| format!("`process_vm_readv` failed with {error}"))
    }

    /// the first read of the target's memory, which is where yama's scope is
    /// decided: it does not guard `/proc/<pid>/maps`, which only needs the
    /// read mode of the ptrace check, so a target yama keeps bpd out of opens
    /// and is refused here. a refusal is said as one, never as an image that
    /// holds no debug offsets
    pub(crate) fn first_read(&self, address: u64, into: &mut [u8]) -> Result<(), Refused> {
        let pid = self.pid.unsigned_abs();
        self.read_as_the_kernel_answers(address, into)
            .map_err(|error| match error.raw_os_error() {
                Some(libc::EPERM | libc::EACCES) => {
                    not_permitted(pid, "reading its memory with `process_vm_readv`", &error)
                }
                Some(libc::ESRCH) => Refused::Exited { pid },
                _ => Refused::Read {
                    pid,
                    what: "debug offsets",
                    error: format!("`process_vm_readv` failed with {error}"),
                },
            })
    }

    fn read_as_the_kernel_answers(&self, address: u64, into: &mut [u8]) -> io::Result<()> {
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
        whole(read, into.len())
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
    /// `sys.remote_exec` finds it, in every image rather than in the ones
    /// named like python
    ///
    /// every file mapped at offset 0, the ELF section `.PyRuntime` in it, at
    /// `start + sh_addr - load`, where `load` is the first `PT_LOAD`'s address
    /// rounded down to its alignment. only the headers are read, so a program
    /// mapping a gigabyte of libraries costs a few kilobytes of each. the file
    /// is read through `/proc/<pid>/root`, so it is the target's file even
    /// when it sees a different filesystem than bpd does, and it is checked to
    /// be the inode that is mapped. the first match is often the executable
    /// with no such section, and the interpreter's `libpython` is further down
    /// — measured on the `python:3.14` image — so the scan goes on past a file
    /// that does not hold it
    ///
    /// a file deleted since it was mapped is named with ` (deleted)` after its
    /// path, and what is at the path now is not what is mapped. the executable
    /// opens through `/proc/<pid>/exe` whatever became of its path; any other
    /// opens only through `/proc/<pid>/map_files`, which linux allows with
    /// `CAP_SYS_ADMIN` or `CAP_CHECKPOINT_RESTORE` and nothing less — measured,
    /// `EPERM` for the same user with no capability, so that one is named as
    /// unreadable rather than looked past
    pub(crate) fn runtime(
        &self,
        holds_cookie: impl Fn(u64, &str) -> bool,
    ) -> Result<Result<u64, Looked>, Refused> {
        let pid_number = self.pid.unsigned_abs();
        let maps =
            std::fs::read_to_string(format!("/proc/{}/maps", self.pid)).map_err(|error| {
                not_permitted(
                    pid_number,
                    &format!("reading `/proc/{}/maps`", self.pid),
                    &error,
                )
            })?;
        let executable = std::fs::read_link(format!("/proc/{}/exe", self.pid)).ok();
        let mut looked = Looked::default();
        for line in maps.lines() {
            let mut fields = line.split_ascii_whitespace();
            let (Some(range), Some(_perms), Some(offset), Some(_device), Some(inode)) = (
                fields.next(),
                fields.next(),
                fields.next(),
                fields.next(),
                fields.next(),
            ) else {
                continue;
            };
            let path = fields.collect::<Vec<_>>().join(" ");
            if !path.starts_with('/') || u64::from_str_radix(offset, 16).ok() != Some(0) {
                continue;
            }
            let (Some(start), Ok(inode)) = (
                range
                    .split_once('-')
                    .and_then(|(start, _)| u64::from_str_radix(start, 16).ok()),
                inode.parse::<u64>(),
            ) else {
                continue;
            };
            looked.images += 1;
            let through = if !path.ends_with(" (deleted)") {
                format!("/proc/{}/root{path}", self.pid)
            } else if executable
                .as_deref()
                .is_some_and(|executable| executable.as_os_str() == path.as_str())
            {
                format!("/proc/{}/exe", self.pid)
            } else {
                format!("/proc/{}/map_files/{range}", self.pid)
            };
            let section = match image_section(&through, inode) {
                Ok(section) => section,
                Err(why) => {
                    looked.unreadable.push((path, why));
                    continue;
                }
            };
            if let Some((address, load)) = section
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

/// `.PyRuntime`'s address and the image's load address, out of the file at
/// `path`, once it is known to be the inode the target maps
fn image_section(path: &str, inode: u64) -> Result<Option<(u64, u64)>, String> {
    use std::os::unix::fs::{FileExt, MetadataExt};

    let file =
        std::fs::File::open(path).map_err(|error| format!("opening it failed with {error}"))?;
    let metadata = file
        .metadata()
        .map_err(|error| format!("reading its metadata failed with {error}"))?;
    if metadata.ino() != inode {
        return Err(format!(
            "the file at its path is inode {}, not the inode {inode} the program maps: it \
             was replaced after the program mapped it",
            metadata.ino()
        ));
    }
    Ok(section_of(|offset, length| {
        let mut bytes = vec![0_u8; length];
        file.read_exact_at(&mut bytes, offset).ok()?;
        Some(bytes)
    }))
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
