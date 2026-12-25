//! a process nothing exits ends with its last thread, and the agent's are not it
//!
//! most programs end by returning from `main`, which calls `exit`, and that
//! ends the process whatever else is on it. a program can also end one thread
//! at a time, and then the process ends when the **last** thread does. a child
//! forked from a thread that is not the main one can only end that way: the
//! forking thread is all it has, and that thread's function returns to nothing
//! that would call `exit`
//!
//! the agent's threads are threads of the process like any other, so left alone
//! they are the last ones and the process never ends. measured on 3.14: such a
//! child was left with `bpd-control` alone, waiting for a request, and its
//! parent waited in `waitpid` for ever
//!
//! ## the agent leaves, rather than ending the process
//!
//! the reader finds out that no thread of the program's is left, and returns.
//! its return is then the last thread ending, and what that means is the C
//! library's and the kernel's to do. measured on 3.13, 3.14, 3.15 and a
//! free-threaded 3.14 on macos and on 3.14 on linux: the status is 0, the
//! interpreter is **not** finalized, so no `atexit` function runs and nothing
//! python had buffered is written, and what C's stdio had buffered **is**. a
//! call to `exit` or `_exit` from here would be a guess at all of that
//!
//! ## when it is looked for
//!
//! only once the thread the session was opened on has ended by itself, because until
//! then the program has a thread. that is the thread the process began with, except in
//! a program that embeds python on another one and was attached to, and which it is
//! does not matter: once it has ended, the count is of every thread there is.
//! [`watch_this_thread`] marks it with a `pthread` key, whose destructor runs when its
//! thread ends and does not run when the process exits. from then on the reader looks
//! every [`LOOK_EVERY`]. it has to look, because the thread that ends last can be one
//! that never touched python, and nothing tells the agent about the end of one of those

use std::ffi::c_void;
use std::io;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::{attach, own_thread, session, unheld};

/// how often the reader looks for the program's last thread having ended
///
/// what it costs is how much later than without bpd such a process can end, and
/// it is paid only by one that has outlived the thread its session was opened on
const LOOK_EVERY: Duration = Duration::from_millis(10);

/// whether the thread this session was opened on has ended by itself
static OPENER_HAS_ENDED: AtomicBool = AtomicBool::new(false);

/// the key whose destructor says so, made once per process
///
/// a fork copies it, and copies the forking thread's value for it
static KEY: OnceLock<libc::pthread_key_t> = OnceLock::new();

/// notice when the calling thread, which this session is being opened on, ends
///
/// # errors
///
/// when the process has no `pthread` key left to give, or no memory to keep one
pub(crate) fn watch_this_thread() -> io::Result<()> {
    // a forked child inherits what its parent had seen, and this is a thread of
    // its own that has not ended
    OPENER_HAS_ENDED.store(false, Ordering::SeqCst);
    let key = match KEY.get() {
        Some(key) => *key,
        None => {
            let made = make_key()?;
            *KEY.get_or_init(|| made)
        }
    };
    // the destructor runs only for a value that is not null, and this one is
    // never read
    let value = std::ptr::from_ref(&KEY).cast::<c_void>();
    // SAFETY: the key was made by `pthread_key_create` and is never deleted, and
    // the value is the address of a static
    #[expect(unsafe_code, reason = "a `pthread` key is only reached through C")]
    let failed = unsafe { libc::pthread_setspecific(key, value) };
    if failed == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(failed))
    }
}

fn make_key() -> io::Result<libc::pthread_key_t> {
    let mut key: libc::pthread_key_t = 0;
    // SAFETY: it writes the key it made through a pointer to a local, and keeps
    // a function that lives as long as the agent does, which cpython never
    // unloads
    #[expect(unsafe_code, reason = "a `pthread` key is only reached through C")]
    let failed = unsafe { libc::pthread_key_create(&raw mut key, Some(ended)) };
    if failed == 0 {
        Ok(key)
    } else {
        Err(io::Error::from_raw_os_error(failed))
    }
}

/// the thread this session was opened on is ending, and the process is not
///
/// the reader is waiting without a limit, and is replaced by one that looks. it
/// goes and comes back the way it does around a fork, which is what keeps the
/// two apart when another thread is forking now. nothing here needs the
/// interpreter, which this thread has already left
extern "C" fn ended(_: *mut c_void) {
    OPENER_HAS_ENDED.store(true, Ordering::SeqCst);
    attach::stand_down();
    attach::resume_reading();
}

/// how long the reader waits before it looks, or `None` while there is nothing
/// to look for
pub(crate) fn look_every() -> Option<Duration> {
    OPENER_HAS_ENDED
        .load(Ordering::SeqCst)
        .then_some(LOOK_EVERY)
}

/// whether no thread of the program's is left on the process
pub(crate) fn program_is_over() -> bool {
    match own_thread::alone() {
        Ok(alone) => alone,
        Err(error) => {
            OPENER_HAS_ENDED.store(false, Ordering::SeqCst);
            attach::tell(&format!(
                "the thread this session was opened on has ended, and the \
                 process's other threads could not be counted: {error}. bpd \
                 cannot tell when the last of them ends, so this process will \
                 not end by itself"
            ));
            false
        }
    }
}

/// say what is left to say, before the reader returns and the process ends
///
/// the same end of a session the main thread makes when it runs off the end of
/// the program, made by the reader because no thread of the program's is left
pub(crate) fn finish() {
    unheld::finish();
    session::finishing();
}
