//! a thread of the agent's own, joined all the way to the kernel
//!
//! the agent takes its threads off the process before a fork, because cpython
//! counts the process's operating system threads at `os.fork()` and a program
//! can record the warning that count raises — see [`crate::forks`]. `join` is
//! what was meant to say a thread is gone, and **on linux it says so early**.
//! `pthread_join` returns when the kernel clears the thread's id at exit, and
//! the kernel takes the thread out of the count cpython reads from
//! `/proc/self/stat` a little later, in the same exit. measured in a container
//! with two cpus: 53 of 20000 joins were still counted the moment `join`
//! returned, 158 of 20000 with the cpus busy, and the count took up to 900
//! reads to settle. ci found it as a debuggee on a loaded runner recording a
//! `DeprecationWarning` for its own fork that a bare run does not
//!
//! so on linux a join also waits for `/proc/self/task/<tid>` to be gone. the
//! kernel lowers the count before it unhashes the thread, under one lock, so a
//! thread whose directory has gone is one cpython no longer counts. a `/proc`
//! that is not mounted answers the same way, and that is right rather than
//! lucky: cpython reads its count from `/proc` too, and without it counts only
//! the threads `threading` knows about, which an agent thread never is
//!
//! it is linux only because linux is where it was measured. the same fork
//! suite passes on every macos job, and the count macos gives cpython comes
//! from `task_threads` rather than from anything a join could run ahead of

use std::io;
#[cfg(target_os = "linux")]
use std::sync::Arc;
#[cfg(unix)]
use std::sync::MutexGuard;
#[cfg(target_os = "linux")]
use std::sync::atomic::{AtomicI32, Ordering};
use std::thread::JoinHandle;

#[cfg(unix)]
use crate::cells::ForkCell;

/// a running thread of the agent's, and what it hands back when it returns
pub(crate) struct OwnThread<T> {
    handle: JoinHandle<T>,
    /// the kernel's id for it, stored by the thread before anything else
    #[cfg(target_os = "linux")]
    kernel_id: Arc<AtomicI32>,
}

/// how many threads of the agent's own are on the process
///
/// a thread puts itself in as the first thing it does and takes itself out as
/// the last, both under this lock. so while the lock is held every thread it
/// counts is alive, which is what makes [`alone`] exact
///
/// in a [`ForkCell`] because a forked child has none of its parent's threads
#[cfg(unix)]
static OURS: ForkCell<usize> = ForkCell::new(none_yet);

#[cfg(unix)]
const fn none_yet() -> usize {
    0
}

#[cfg(unix)]
fn ours() -> MutexGuard<'static, usize> {
    OURS.get().lock().expect(
        "nothing panics while holding the count of the agent's threads: it is \
         added to, taken from and compared",
    )
}

/// the calling thread being one of the agent's, for as long as this lives
#[cfg(unix)]
struct Counted;

#[cfg(unix)]
impl Counted {
    fn this_thread() -> Self {
        *ours() += 1;
        Self
    }
}

#[cfg(unix)]
impl Drop for Counted {
    fn drop(&mut self) {
        *ours() -= 1;
    }
}

/// forget the threads of the process this one was forked from
#[cfg(unix)]
pub(crate) fn abandon() {
    OURS.abandon();
}

/// whether every thread left on the process is one of the agent's own
///
/// the kernel's count is one read, so a thread that starts another and ends is
/// not missed between the two. every way it can differ from the agent's own is
/// on the high side — a thread of the agent's that has not counted itself yet
/// or has just stopped, one the kernel has not finished letting go of — so this
/// can be late and is never early
///
/// # errors
///
/// when the process's threads could not be counted
#[cfg(unix)]
pub(crate) fn alone() -> io::Result<bool> {
    let ours = ours();
    Ok(on_the_process()? == *ours)
}

/// how many threads the kernel has on this process
#[cfg(target_os = "macos")]
fn on_the_process() -> io::Result<usize> {
    let mut info = std::mem::MaybeUninit::<libc::proc_taskinfo>::zeroed();
    let size = libc::c_int::try_from(size_of::<libc::proc_taskinfo>())
        .expect("the structure is about a hundred bytes");
    let this = libc::c_int::try_from(std::process::id()).expect("a pid is a c `int`");
    // SAFETY: it writes at most `size` bytes to `info`, which is that many
    #[expect(unsafe_code, reason = "the kernel's count is only reached through C")]
    let written = unsafe {
        libc::proc_pidinfo(
            this,
            libc::PROC_PIDTASKINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if written != size {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: zeroed, and then written whole by the call above
    #[expect(unsafe_code, reason = "reading what `proc_pidinfo` wrote")]
    let info = unsafe { info.assume_init() };
    let threads = usize::try_from(info.pti_threadnum).map_err(io::Error::other)?;
    // rosetta keeps a thread of its own, `com.apple.rosetta.exceptionserver`, on
    // every process it translates, and the kernel counts it. measured on macos 26:
    // it is there from the start, and in a forked child at once
    Ok(threads - usize::from(translated()?))
}

/// whether this process is `x86_64` code that rosetta is running on apple silicon
#[cfg(target_os = "macos")]
fn translated() -> io::Result<bool> {
    let mut translated: libc::c_int = 0;
    let mut size = size_of::<libc::c_int>();
    // SAFETY: the name is a c string, and it writes at most `size` bytes to an
    // `int` that is that many
    #[expect(unsafe_code, reason = "a sysctl is only read through C")]
    let failed = unsafe {
        libc::sysctlbyname(
            c"sysctl.proc_translated".as_ptr(),
            (&raw mut translated).cast(),
            &raw mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if failed == 0 {
        return Ok(translated == 1);
    }
    let error = io::Error::last_os_error();
    // an intel mac has no such name
    if error.kind() == io::ErrorKind::NotFound {
        return Ok(false);
    }
    Err(error)
}

/// how many threads the kernel has on this process
///
/// asked for by name and never opened. a descriptor of the agent's that comes
/// and goes would take the number a program that closes one and opens another
/// expects to be given, and a program that has none left could not be counted
#[cfg(target_os = "linux")]
fn on_the_process() -> io::Result<usize> {
    use std::os::unix::fs::MetadataExt as _;

    // before the count, and not after: once it has ended it stays ended, and
    // stays in the count until it is the only one left
    let first_has_ended = match std::fs::read_link("/proc/self/exe") {
        Ok(_) => false,
        // what `/proc/self` names is the thread the process began with, and one
        // that has ended has no program left to name
        Err(error) if error.kind() == io::ErrorKind::NotFound => true,
        Err(error) => return Err(error),
    };
    let links = std::fs::metadata("/proc/self/task")?.nlink();
    counted(links, first_has_ended).ok_or_else(|| {
        io::Error::other(format!(
            "`/proc/self/task` has {links} links, which does not say how many \
             threads there are"
        ))
    })
}

/// the threads `/proc/self/task` counts that have not ended
///
/// a directory has two links of its own, and this one has another for each
/// thread. the thread a process began with stays in linux's count after it has
/// ended, as a zombie, until every other thread has too. the thread that asks is
/// always one of them, so none at all is a `/proc` that does not count
#[cfg(target_os = "linux")]
fn counted(links: u64, first_has_ended: bool) -> Option<usize> {
    let threads = usize::try_from(links.checked_sub(2)?).ok()?;
    threads
        .checked_sub(usize::from(first_has_ended))
        .filter(|threads| *threads > 0)
}

/// how many threads the kernel has on this process, where bpd cannot ask
#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
fn on_the_process() -> io::Result<usize> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "bpd reads the kernel's count of a process's threads on linux and macos only",
    ))
}

/// start `work` on a thread of the agent's own, named `name`
///
/// # errors
///
/// when the operating system would not start a thread
pub(crate) fn spawn<T, F>(name: &str, work: F) -> io::Result<OwnThread<T>>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    #[cfg(target_os = "linux")]
    let kernel_id = Arc::new(AtomicI32::new(0));
    #[cfg(target_os = "linux")]
    let recorded = Arc::clone(&kernel_id);

    let handle = std::thread::Builder::new()
        .name(name.to_string())
        .spawn(move || {
            // before anything else, and dropped after everything else
            #[cfg(unix)]
            let _counted = Counted::this_thread();
            #[cfg(target_os = "linux")]
            recorded.store(
                rustix::thread::gettid().as_raw_nonzero().get(),
                Ordering::SeqCst,
            );
            // a thread of the agent's own runs nothing of the program's, so no
            // event it raises is one a catchpoint is for
            let _ours = crate::catches::ours();
            work()
        })?;

    Ok(OwnThread {
        handle,
        #[cfg(target_os = "linux")]
        kernel_id,
    })
}

impl<T> OwnThread<T> {
    /// wait for the thread to return, and for the kernel to have let it go
    ///
    /// `Err` is the thread having panicked, exactly as [`JoinHandle::join`]
    /// says it
    pub(crate) fn join(self) -> std::thread::Result<T> {
        let returned = self.handle.join();
        #[cfg(target_os = "linux")]
        gone(self.kernel_id.load(Ordering::SeqCst));
        returned
    }
}

/// wait until the kernel no longer has a thread by this id in this process
#[cfg(target_os = "linux")]
fn gone(kernel_id: i32) {
    assert!(
        kernel_id > 0,
        "a joined thread stored its kernel id as the first thing it did"
    );
    let task = format!("/proc/self/task/{kernel_id}");
    loop {
        match std::fs::symlink_metadata(&task) {
            Ok(_) => std::thread::yield_now(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return,
            Err(error) => crate::attach::fatal(&format!(
                "{task} could not be read ({error}), so whether a thread the \
                 agent joined is still counted cannot be known, and a fork now \
                 could change what the program records"
            )),
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn a_joined_thread_is_no_longer_one_the_kernel_has() {
        // two thousand rounds, because the window is a fraction of a percent
        // of joins wide: a plain `join` in place of this one fails here with
        // near certainty on a machine with any load at all
        for _ in 0..2000 {
            let thread = spawn("bpd-test", || {
                rustix::thread::gettid().as_raw_nonzero().get()
            })
            .expect("a thread starts");
            let kernel_id = thread.join().expect("the thread returned");
            assert!(
                !std::path::Path::new(&format!("/proc/self/task/{kernel_id}")).exists(),
                "thread {kernel_id} was joined and the kernel still has it"
            );
        }
    }

    #[test]
    fn a_first_thread_that_has_ended_is_not_counted_though_linux_still_has_it() {
        assert_eq!(counted(5, false), Some(3));
        assert_eq!(counted(5, true), Some(2));
        // a `/proc` that keeps no count in its links
        assert_eq!(counted(2, false), None);
        assert_eq!(counted(1, false), None);
        // the thread that asks is on the process, so it is counted
        assert!(on_the_process().expect("linux counts the threads of a process") >= 1);
    }
}
