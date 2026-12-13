//! another process's memory on macos, through its task port
//!
//! the kernel gives a task port for another process to a caller entitled to
//! one, and `com.apple.security.cs.debugger` is that entitlement for a process
//! that is not hardened — measured, see `docs/development/attach.md`. without
//! it `task_for_pid` answers `KERN_FAILURE`, and so does it for a target with
//! the hardened runtime and no `get-task-allow` whatever the caller carries.
//! the two are told apart by reading both signatures, which is what
//! [`not_permitted`] does: bpd's own entitlements with `csops` on itself, and
//! the target's code signing flags with `csops` on it

#![expect(
    unsafe_code,
    reason = "the mach and libproc calls that read and write another process \
              have no safe binding: each call below states what it relies on"
)]

use std::ffi::c_void;

use super::{Looked, Refused};

type KernReturn = i32;
type MachPort = u32;

const KERN_SUCCESS: KernReturn = 0;
const KERN_INVALID_ADDRESS: KernReturn = 1;
const KERN_PROTECTION_FAILURE: KernReturn = 2;
const KERN_FAILURE: KernReturn = 5;

/// `VM_REGION_BASIC_INFO_64`
const VM_REGION_BASIC_INFO_64: i32 = 9;
/// `VM_REGION_BASIC_INFO_COUNT_64`: the struct is `#pragma pack(4)` and nine
/// `int`s long
const BASIC_INFO_COUNT: u32 = 9;
const VM_PROT_READ: i32 = 1;
const VM_PROT_EXECUTE: i32 = 4;

/// `CS_OPS_STATUS` and `CS_OPS_ENTITLEMENTS_BLOB`
const CS_OPS_STATUS: u32 = 0;
const CS_OPS_ENTITLEMENTS_BLOB: u32 = 7;
/// the code signing flags that decide whether a process can be debugged
const CS_GET_TASK_ALLOW: u32 = 0x4;
const CS_RUNTIME: u32 = 0x1_0000;

/// what macos gives a debugger a task port for, and what bpd has to carry
pub(crate) const ENTITLEMENT: &str = "com.apple.security.cs.debugger";

const MH_MAGIC_64: u32 = 0xfeed_facf;
const LC_SEGMENT_64: u32 = 0x19;

unsafe extern "C" {
    static mach_task_self_: MachPort;
    fn task_for_pid(target: MachPort, pid: i32, task: *mut MachPort) -> KernReturn;
    fn mach_port_deallocate(task: MachPort, name: MachPort) -> KernReturn;
    fn mach_vm_read_overwrite(
        task: MachPort,
        address: u64,
        size: u64,
        data: u64,
        out: *mut u64,
    ) -> KernReturn;
    fn mach_vm_write(task: MachPort, address: u64, data: usize, count: u32) -> KernReturn;
    fn mach_vm_region(
        task: MachPort,
        address: *mut u64,
        size: *mut u64,
        flavor: i32,
        info: *mut i32,
        count: *mut u32,
        object_name: *mut MachPort,
    ) -> KernReturn;
    fn proc_regionfilename(pid: i32, address: u64, buffer: *mut c_void, size: u32) -> i32;
    fn csops(pid: i32, ops: u32, useraddr: *mut c_void, usersize: usize) -> i32;
}

/// the task port of another process, given back when this is dropped
#[derive(Debug)]
pub(crate) struct Handle {
    pid: i32,
    task: MachPort,
}

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: the port was handed to this process by `task_for_pid` and is
        // deallocated once, here. a failure leaves a port name allocated in bpd
        // and nothing in the target, so there is nothing to report it to
        let returned = unsafe { mach_port_deallocate(mach_task_self_, self.task) };
        debug_assert_eq!(
            returned, KERN_SUCCESS,
            "a task port bpd holds is deallocated once"
        );
    }
}

/// the task port of `pid`, or why macos will not give it
pub(crate) fn open(pid: i32) -> Result<Handle, Refused> {
    let mut task: MachPort = 0;
    // SAFETY: `task` is a valid place for the kernel to write a port name
    let returned = unsafe { task_for_pid(mach_task_self_, pid, &raw mut task) };
    if returned == KERN_SUCCESS {
        return Ok(Handle { pid, task });
    }
    Err(not_permitted(pid, returned))
}

/// why `task_for_pid` refused, told from the two signatures involved
fn not_permitted(pid: i32, returned: KernReturn) -> Refused {
    let pid_number = pid.unsigned_abs();
    let Some(flags) = signing_flags(pid) else {
        // `csops` on a pid answers for any process that exists, so one that
        // does not answer is one that is not there
        return Refused::NoSuchProcess { pid: pid_number };
    };
    if !entitled() {
        return Refused::NotEntitled {
            pid: pid_number,
            returned,
            binary: std::env::current_exe()
                .map_or_else(|_| "bpd".to_string(), |path| path.display().to_string()),
        };
    }
    if returned == KERN_FAILURE && flags & CS_RUNTIME != 0 && flags & CS_GET_TASK_ALLOW == 0 {
        return Refused::Hardened {
            pid: pid_number,
            flags,
        };
    }
    Refused::TaskPort {
        pid: pid_number,
        returned,
        flags,
    }
}

/// a process's code signing flags, or `None` when there is no such process
fn signing_flags(pid: i32) -> Option<u32> {
    let mut flags: u32 = 0;
    // SAFETY: `flags` is four writable bytes and the size passed says so
    let returned = unsafe {
        csops(
            pid,
            CS_OPS_STATUS,
            (&raw mut flags).cast(),
            size_of::<u32>(),
        )
    };
    (returned == 0).then_some(flags)
}

/// whether this process is signed with [`ENTITLEMENT`] set to true
///
/// asked of `csops` on bpd itself: the kernel hands a process its own
/// entitlements as the xml plist they were signed with, and hands another
/// process's to nobody — measured. the plist is matched on the key followed by
/// `<true/>`, which is how `codesign` writes a boolean entitlement
pub(crate) fn entitled() -> bool {
    let mut blob = vec![0_u8; 64 * 1024];
    // SAFETY: the buffer is as long as the size passed. the kernel writes a
    // big-endian length after the magic and nothing past the buffer
    let returned = unsafe {
        csops(
            0,
            CS_OPS_ENTITLEMENTS_BLOB,
            blob.as_mut_ptr().cast(),
            blob.len(),
        )
    };
    if returned != 0 {
        return false;
    }
    let length = u32::from_be_bytes([blob[4], blob[5], blob[6], blob[7]]) as usize;
    let Some(plist) = blob.get(8..length.min(blob.len())) else {
        return false;
    };
    let plist = String::from_utf8_lossy(plist);
    let key = format!("<key>{ENTITLEMENT}</key>");
    plist
        .find(&key)
        .is_some_and(|at| plist[at + key.len()..].trim_start().starts_with("<true/>"))
}

impl Handle {
    /// the first read of the target's memory. holding the task port is
    /// macos's whole access check, so a failure here is a failed read rather
    /// than a refusal, and is said as one — never as an image that holds no
    /// debug offsets
    pub(crate) fn first_read(&self, address: u64, into: &mut [u8]) -> Result<(), Refused> {
        self.read(address, into).map_err(|error| Refused::Read {
            pid: self.pid.unsigned_abs(),
            what: "debug offsets",
            error,
        })
    }

    /// read `into.len()` bytes at `address`
    pub(crate) fn read(&self, address: u64, into: &mut [u8]) -> Result<(), String> {
        let mut out: u64 = 0;
        // SAFETY: the kernel writes at most `into.len()` bytes into `into`,
        // which is the size passed, and the length it wrote into `out`
        let returned = unsafe {
            mach_vm_read_overwrite(
                self.task,
                address,
                into.len() as u64,
                into.as_mut_ptr() as u64,
                &raw mut out,
            )
        };
        if returned != KERN_SUCCESS {
            return Err(format!(
                "`mach_vm_read_overwrite` returned {}",
                name(returned)
            ));
        }
        if out != into.len() as u64 {
            return Err(format!(
                "`mach_vm_read_overwrite` read {out} of {} bytes",
                into.len()
            ));
        }
        Ok(())
    }

    /// write `from` at `address`
    pub(crate) fn write(&self, address: u64, from: &[u8]) -> Result<(), String> {
        let count = u32::try_from(from.len()).expect("bpd writes a path or a word, never 4 GiB");
        // SAFETY: the kernel reads `count` bytes from `from`, which is that long
        let returned = unsafe { mach_vm_write(self.task, address, from.as_ptr() as usize, count) };
        if returned == KERN_SUCCESS {
            Ok(())
        } else {
            Err(format!("`mach_vm_write` returned {}", name(returned)))
        }
    }

    /// the address of `_PyRuntime` in the target, found the way cpython's own
    /// `sys.remote_exec` finds it
    ///
    /// every readable, executable region whose file is named `libpython…`,
    /// `python…` or `Python…` is the start of an image's `__TEXT`, and its mach
    /// header is read **out of the target's memory** rather than out of the
    /// file: what is mapped is what is running, where a file at the same path
    /// may since have been replaced. the section is `__DATA,PyRuntime` — cpython names it `PyRuntime`, at
    /// `base + section.addr - __TEXT.vmaddr`
    ///
    /// every image is looked in, whatever it is called. an image's header and
    /// load commands are a few kilobytes, read out of memory, so this is cheap
    /// next to the rest of an attach
    ///
    /// `Ok(Err(_))` when no image holds it — not a python bpd can attach to —
    /// with what was looked through, for the refusal
    pub(crate) fn runtime(
        &self,
        holds_cookie: impl Fn(u64, &str) -> bool,
    ) -> Result<Result<u64, Looked>, String> {
        let mut looked = Looked::default();
        let mut address: u64 = 0;
        loop {
            let mut size: u64 = 0;
            let mut info = [0_i32; BASIC_INFO_COUNT as usize];
            let mut count = BASIC_INFO_COUNT;
            let mut object: MachPort = 0;
            // SAFETY: every out parameter is a valid place of the size the
            // kernel writes, and `count` says how long `info` is
            let returned = unsafe {
                mach_vm_region(
                    self.task,
                    &raw mut address,
                    &raw mut size,
                    VM_REGION_BASIC_INFO_64,
                    info.as_mut_ptr(),
                    &raw mut count,
                    &raw mut object,
                )
            };
            if returned == KERN_INVALID_ADDRESS {
                // past the last region
                return Ok(Err(looked));
            }
            if returned != KERN_SUCCESS {
                return Err(format!("`mach_vm_region` returned {}", name(returned)));
            }

            let protection = info[0];
            if protection & VM_PROT_READ != 0
                && protection & VM_PROT_EXECUTE != 0
                && let Some(path) = self.region_file(address)
            {
                match self.section_in_image(address) {
                    Ok(Some(runtime)) if holds_cookie(runtime, &path) => return Ok(Ok(runtime)),
                    Ok(Some(_) | None) => looked.images += 1,
                    Err(error) => {
                        looked.images += 1;
                        looked.unreadable.push((path, error));
                    }
                }
            }
            address = address.saturating_add(size);
        }
    }

    /// the file a region maps, if it maps one
    fn region_file(&self, address: u64) -> Option<String> {
        let mut buffer = vec![0_u8; 4096];
        let size = u32::try_from(buffer.len()).expect("4096 fits a u32");
        // SAFETY: the buffer is as long as the size passed
        let written =
            unsafe { proc_regionfilename(self.pid, address, buffer.as_mut_ptr().cast(), size) };
        let written = usize::try_from(written)
            .ok()
            .filter(|written| *written > 0)?;
        buffer.truncate(written);
        Some(String::from_utf8_lossy(&buffer).into_owned())
    }

    /// `__DATA,PyRuntime` of the image whose header is at `base`, if it has
    /// one
    fn section_in_image(&self, base: u64) -> Result<Option<u64>, String> {
        let mut header = [0_u8; 32];
        if self.read(base, &mut header).is_err() {
            return Ok(None);
        }
        let word = |bytes: &[u8], at: usize| {
            u32::from_ne_bytes(bytes[at..at + 4].try_into().expect("four bytes"))
        };
        if word(&header, 0) != MH_MAGIC_64 {
            return Ok(None);
        }
        let commands = word(&header, 16);
        let commands_size = word(&header, 20) as usize;
        let mut loaded = vec![0_u8; commands_size];
        self.read(base + 32, &mut loaded)?;

        let long = |bytes: &[u8], at: usize| {
            u64::from_ne_bytes(bytes[at..at + 8].try_into().expect("eight bytes"))
        };
        let name_of = |bytes: &[u8]| {
            let end = bytes
                .iter()
                .position(|byte| *byte == 0)
                .unwrap_or(bytes.len());
            String::from_utf8_lossy(&bytes[..end]).into_owned()
        };

        let mut text_vmaddr = None;
        let mut runtime_addr = None;
        let mut at = 0;
        for _ in 0..commands {
            let Some(command) = loaded.get(at..at + 8) else {
                break;
            };
            let kind = word(command, 0);
            let size = word(command, 4) as usize;
            if size == 0 || at + size > loaded.len() {
                break;
            }
            let segment = &loaded[at..at + size];
            if kind == LC_SEGMENT_64 && segment.len() >= 72 {
                let segname = name_of(&segment[8..24]);
                if segname == "__TEXT" {
                    text_vmaddr = Some(long(segment, 24));
                }
                if segname == "__DATA" {
                    let sections = word(segment, 64) as usize;
                    for index in 0..sections {
                        let start = 72 + index * 80;
                        let Some(section) = segment.get(start..start + 80) else {
                            break;
                        };
                        if name_of(&section[..16]) == "PyRuntime" {
                            runtime_addr = Some(long(section, 32));
                        }
                    }
                }
            }
            at += size;
        }

        Ok(match (text_vmaddr, runtime_addr) {
            (Some(text), Some(runtime)) => Some(base + runtime - text),
            _ => None,
        })
    }

    /// whether the process is still there
    pub(crate) fn alive(&self) -> bool {
        signing_flags(self.pid).is_some()
    }

    /// the effective uid the process runs as
    pub(crate) fn uid(&self) -> Result<u32, String> {
        // SAFETY: an all-zero `proc_bsdinfo` is a valid value of a struct of
        // integers and byte arrays, and the kernel fills it
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let size = i32::try_from(size_of::<libc::proc_bsdinfo>())
            .expect("`proc_bsdinfo` is a few hundred bytes");
        // SAFETY: `info` is `size` writable bytes
        let written = unsafe {
            libc::proc_pidinfo(
                self.pid,
                libc::PROC_PIDTBSDINFO,
                0,
                (&raw mut info).cast(),
                size,
            )
        };
        if written == size {
            Ok(info.pbi_uid)
        } else {
            Err(format!(
                "`proc_pidinfo` wrote {written} of {size} bytes: {}",
                std::io::Error::last_os_error()
            ))
        }
    }
}

/// a `kern_return_t`, with the name the headers give it where it has one
fn name(returned: KernReturn) -> String {
    match returned {
        KERN_INVALID_ADDRESS => "KERN_INVALID_ADDRESS (1)".to_string(),
        KERN_PROTECTION_FAILURE => "KERN_PROTECTION_FAILURE (2)".to_string(),
        KERN_FAILURE => "KERN_FAILURE (5)".to_string(),
        other => format!("{other}"),
    }
}
