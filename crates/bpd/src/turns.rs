//! a lock handed over in the order it was asked for

use std::ops::{Deref, DerefMut};
use std::sync::{Condvar, Mutex, MutexGuard};

/// a value one thread holds at a time, given next to whoever asked first
///
/// `std`'s mutex promises nothing about who gets it next, and a thread that lets
/// go and asks again at once has it back before a thread already waiting has
/// woken. the debuggee is held that way: a connection waiting on a running
/// program waits in slices and lets go between them so that another connection
/// can ask about the program, and behind a mutex the other connection waited
/// seconds for a slice it never got between
pub(crate) struct Turns<T> {
    queue: Mutex<Queue>,
    called: Condvar,
    value: Mutex<T>,
}

/// who has asked, and whose turn it is
struct Queue {
    /// the ticket the next thread to ask is given
    issued: u64,
    /// the ticket of the thread that has the value
    serving: u64,
}

/// why the queue's lock is never poisoned
const QUEUE: &str = "nothing panics holding the queue: it is held to count a ticket and no longer";

/// why the value's lock is poisoned only by a holder that panicked
const VALUE: &str = "nothing panics holding a value taken in turns: every path through it is one dispatch or one read";

impl<T> Turns<T> {
    pub(crate) fn new(value: T) -> Self {
        Self {
            queue: Mutex::new(Queue {
                issued: 0,
                serving: 0,
            }),
            called: Condvar::new(),
            value: Mutex::new(value),
        }
    }

    /// the value, once every thread that asked before this one has had it
    pub(crate) fn take(&self) -> Turn<'_, T> {
        let mut queue = self.queue.lock().expect(QUEUE);
        let ticket = queue.issued;
        queue.issued += 1;
        let queue = self
            .called
            .wait_while(queue, |queue| queue.serving != ticket)
            .expect(QUEUE);
        drop(queue);
        Turn {
            turns: self,
            value: Some(self.value.lock().expect(VALUE)),
        }
    }

    /// how many threads are waiting for the value behind the one that has it
    #[cfg(test)]
    fn waiting(&self) -> u64 {
        let queue = self.queue.lock().expect(QUEUE);
        (queue.issued - queue.serving).saturating_sub(1)
    }
}

/// one thread's turn with the value, which passes to the next when dropped
pub(crate) struct Turn<'a, T> {
    turns: &'a Turns<T>,
    /// held until the turn ends, and let go of before the next is called, so
    /// the next holder never finds it still locked
    value: Option<MutexGuard<'a, T>>,
}

/// why the value is there to be read
const HELD: &str = "a turn holds its value until it is dropped";

impl<T> Deref for Turn<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        self.value.as_ref().expect(HELD)
    }
}

impl<T> DerefMut for Turn<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        self.value.as_mut().expect(HELD)
    }
}

impl<T> Drop for Turn<'_, T> {
    fn drop(&mut self) {
        drop(self.value.take());
        self.turns.queue.lock().expect(QUEUE).serving += 1;
        self.turns.called.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::thread;

    use super::Turns;

    #[test]
    fn a_holder_that_asks_again_at_once_waits_behind_a_thread_already_waiting() {
        // the shape of a sliced wait: the holder lets go and asks straight
        // back, and a thread that was already waiting has to come first
        for _ in 0..100 {
            let turns = Arc::new(Turns::new(Vec::new()));
            let mine = turns.take();

            let waiting = thread::spawn({
                let turns = Arc::clone(&turns);
                move || turns.take().push("the thread that was waiting")
            });
            while turns.waiting() == 0 {
                thread::yield_now();
            }

            drop(mine);
            turns.take().push("the holder, asking again");
            waiting
                .join()
                .expect("the waiting thread only pushes onto a vector");

            assert_eq!(
                *turns.take(),
                ["the thread that was waiting", "the holder, asking again"],
                "the turn went back to the holder that asked after the waiting thread"
            );
        }
    }
}
