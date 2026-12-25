//! a program bpd attached to, between one session and the next
//!
//! a give-back runs on a thread of the agent's own, and the engine it is given
//! back by can hold it up at any point: by not reading, or by asking for it
//! while a callback is running. bpd's own engine reads everything and hangs up
//! at once, so an order that needs one of those has to be made by a peer that
//! speaks the protocol itself. what is here is that peer, against the built
//! agent in a real interpreter
//!
//! the program loads the agent and calls what the attach script calls, on its
//! main thread. how `bpd attach` gets that script to run is
//! `crates/bpd/tests/attach.rs`'s to test
#![cfg(unix)]

use std::io::Read as _;
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use bpd_core::python::MINIMUM_ATTACH;
use bpd_core::{Detail, FrameId, SourceBreakpoint};
use bpd_protocol::handoff::Handoff;
use bpd_protocol::message::{self, FromAgent, FromEngine};
use bpd_protocol::{TOKEN_LEN, frame};
use bpd_test::attach::Target;
use bpd_test::basedpython_ui::stand_in;
use bpd_test::debuggee::{Fixture, line_of};

/// how long anything that is going to happen is given to
const PATIENCE: Duration = Duration::from_mins(1);

/// how long something that must not happen is watched for
///
/// a machine too slow to do it in this long lets the test pass, and never
/// makes it fail
const A_MOMENT: Duration = Duration::from_secs(1);

/// how many records the program announces at once
const RECORDS: usize = 12;

/// how much text each carries, which is more than the socket holds: the
/// receiving end is given a quarter of a megabyte, and neither linux nor macos
/// grows a sending one past four
const TEXT: usize = 6 << 20;

/// how long the agent waits for a callback before it keeps the tool id, which is
/// `LEAVE_WITHIN` in `bpd_agent`'s `running`
const LEAVE_WITHIN: Duration = Duration::from_secs(10);

/// how many times a pause is asked for as the program is given back. which of the two gets
/// the interpreter first is the operating system's to say
const ROUNDS: u8 = 6;

/// a program that does what the test asks for by making a file, and says what
/// came of it in another
const PROGRAM: &str = r#"import ctypes
import os
import sys
import threading
import time
import warnings

sys.path.insert(0, sys.argv[1])
import bpd_agent
from basedpython_ui import runtime as rt

TEXT = "x" * int(sys.argv[2])
RECORDS = int(sys.argv[3])
# called holding the GIL, so nothing else runs python while it is asked
GIL = ctypes.PyDLL(None)
KEEPING = False
WENT_ON = False
UNRAISABLE = []
LOCK = threading.Lock()
sys.unraisablehook = lambda raised: UNRAISABLE.append(repr(raised.exc_value))
runtime = rt.Runtime()


def say(name, value=""):
    with open(name + ".part", "w") as file:
        file.write(value)
    os.replace(name + ".part", name)


def asked(name):
    if not os.path.exists(name):
        return False
    os.remove(name)
    return True


def slow():
    say("inside")
    while not os.path.exists("leave"):
        time.sleep(0.002)
    return False


def reached():
    return 1  # the condition is evaluated here


def before_fork():
    if KEEPING:
        return
    if asked("hold-fork"):
        say("forking")
        while not os.path.exists("let-fork-go"):
            time.sleep(0.002)
    if asked("fork-directly"):
        # not one of python's: no fork handler of its runs
        pid = GIL.fork()
        if not pid:
            os._exit(0)
        os.waitpid(pid, 0)
    if asked("fork-and-go-on"):
        pid = os.fork()
        if pid:
            os.waitpid(pid, 0)
        else:
            # goes on into the fork this is a handler of, which has a child of its own
            global WENT_ON
            WENT_ON = True
            say("attach-in-the-handler")
            say("handle-in-the-child")
    if asked("take-the-lock"):
        say("taking")
        with LOCK:
            pass
    return  # the handler is done


def after_fork_in_the_child():
    if not asked("handle-in-the-child"):
        return
    if asked("fork-in-the-handler"):
        pid = os.fork()
        if not pid:
            os._exit(0)
        os.waitpid(pid, 0)
    if asked("attach-in-the-handler"):
        attach("3")
    parent = os.getppid()
    say("in-the-child")  # before the agent has given the session up
    while os.getppid() == parent and not asked("leave-the-child"):
        time.sleep(0.002)


def after_fork():
    if asked("record-in-the-handler"):
        runtime.record((4, 0, 0, "root", "one", True))
    if asked("wait-for-it"):
        say("waiting")
        LOCK.acquire()
        LOCK.release()


os.register_at_fork(
    before=before_fork,
    after_in_parent=after_fork,
    after_in_child=after_fork_in_the_child,
)


def locks():
    with LOCK:
        return 1  # with the lock


def surroundings():
    return repr((os.environ.get("PYTHONPATH"), sorted(os.environ), sys.path))


UNTOUCHED = surroundings()


def attaches():
    say("inside")
    while not asked("attach-2"):
        time.sleep(0.002)
    attach("2")
    return False


def fork():
    with warnings.catch_warnings(record=True) as seen:
        warnings.simplefilter("always")
        pid = os.fork()
        if not pid:
            os._exit(0)
        os.waitpid(pid, 0)
    if WENT_ON:
        os._exit(0)
    say("unraisable", repr(UNRAISABLE))
    say("forked", repr([str(warning.message).split("(")[0] for warning in seen]))


def attach(which):
    say(f"attaching-{which}")
    try:
        bpd_agent.attach_running(f"handoff-{which}")
    except BaseException as error:
        say(f"refused-{which}", str(error))
        return False
    return True


print("ready", flush=True)
while True:
    time.sleep(0.002)
    for which in ("1", "2"):
        if asked(f"attach-{which}"):
            attach(which)
    if asked("record"):
        for number in range(RECORDS):
            runtime.record((4, number, 0, "root", TEXT, True))
        say("recorded")
    if asked("reach"):
        threading.Thread(target=reached, daemon=True).start()
    if asked("lock"):
        threading.Thread(target=locks, daemon=True).start()
    if asked("hold-the-lock"):
        LOCK.acquire()
        say("locked")
    if asked("release-the-lock"):
        LOCK.release()
    if asked("reach-here"):
        reached()
    if asked("fork"):
        fork()
    if asked("fork-on-a-thread"):
        threading.Thread(target=fork, daemon=True).start()
    if asked("load"):
        import runpy
        runpy.run_path("other.py")
        say("loaded")
    if asked("fork-a-child-that-stays"):
        parent = os.getpid()
        if os.fork():
            say("forked", "")
        else:
            while os.getppid() == parent:
                time.sleep(0.002)
                if asked("attach-3"):
                    attach("3")
                if asked("fork-in-the-child"):
                    fork()
                if asked("load-in-the-child"):
                    import runpy
                    runpy.run_path("other.py")
                    say("loaded")
            os._exit(0)
    if asked("keep-the-gil"):
        fork_too = asked("and-fork")
        sys.setswitchinterval(60)
        KEEPING = True
        say("keeping")
        while GIL.access(b"let-go", 0):
            pass
        pid = os.fork() if fork_too else None
        if pid == 0:
            now = surroundings()
            say("surroundings", "" if now == UNTOUCHED else f"{UNTOUCHED} became {now}")
            os._exit(0)
        KEEPING = False
        sys.setswitchinterval(0.005)
        os.remove("let-go")
        if fork_too:
            os.waitpid(pid, 0)
            say("forked", "")
    if asked("copy-myself"):
        # a fork python is not told of, whose child goes on
        again = asked("and-again")
        pid = GIL.fork()
        if not pid and again:
            pid = GIL.fork()
            if pid:
                os.waitpid(pid, 0)
                os._exit(0)
        if not pid:
            parent = os.getppid()
            if attach("3"):
                while os.getppid() == parent and not asked("leave-the-copy"):
                    time.sleep(0.002)
            os._exit(0)
        os.waitpid(pid, 0)
        say("copied")
    if asked("end-the-main-thread"):
        ctypes.CDLL(None).pthread_exit(None)
    if asked("until-the-tool-id-is-free"):
        while sys.monitoring.get_tool(0) is not None:
            time.sleep(0.002)
        say("free")
"#;

/// the program, running, with nothing attached
struct Program {
    // ended before the directory it runs in goes, which is the order fields
    // are dropped in
    target: Target,
    fixture: Fixture,
}

impl Program {
    /// `None` on a run whose agent is for an interpreter bpd does not attach
    /// to, where there is no give-back. that it is refused by name is what
    /// `bpd_test::attach::attachable` proves, in the tests that attach
    fn start() -> Option<Self> {
        let interpreter = bpd_test::agent::matching_interpreter();
        if interpreter.version < MINIMUM_ATTACH {
            return None;
        }
        let fixture = Fixture::new("app", PROGRAM);
        stand_in(&fixture);
        let agent = bpd_test::agent::staged_for(interpreter);
        let target = Target::start_program(
            &interpreter.executable,
            fixture.directory(),
            &fixture.path(),
            &[
                agent.python_path().as_os_str().to_owned(),
                TEXT.to_string().into(),
                RECORDS.to_string().into(),
            ],
        );
        Some(Self { target, fixture })
    }

    fn file(&self, name: &str) -> PathBuf {
        self.fixture.directory().join(name)
    }

    fn ask(&self, name: &str) {
        std::fs::write(self.file(name), "").expect("a file can be made beside the program");
    }

    /// wait for the program to say `name`, and take back what it said
    fn said(&self, name: &str) -> String {
        let path = self.file(name);
        let deadline = Instant::now() + PATIENCE;
        while !path.exists() {
            assert!(
                Instant::now() < deadline,
                "the program did not say `{name}` within {PATIENCE:?}"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        let said = std::fs::read_to_string(&path).expect("the file is moved into place whole");
        std::fs::remove_file(&path).expect("nothing else takes it back");
        said
    }

    /// have it fork, and say what `warnings` recorded of it
    fn forks(&self) -> String {
        self.ask("fork");
        self.said("forked")
    }

    /// have it attach to an engine that is listening, and return that engine
    fn attaches(&self, which: u8) -> Listening {
        let listening = Listening::for_the(self, which);
        self.ask(&format!("attach-{which}"));
        self.said(&format!("attaching-{which}"));
        listening
    }

    /// a session, open
    fn attached(&self, which: u8) -> Session {
        self.attaches(which)
            .joined_within(PATIENCE)
            .unwrap_or_else(|| panic!("session {which} was never opened"))
            .open()
    }

    /// let go of the callback a give-back that began after `since` is waiting for
    fn lets_the_callback_go(&self, since: Instant) {
        self.ask("leave");
        let took = since.elapsed();
        assert!(
            took < LEAVE_WITHIN,
            "this machine took {took:?} to get here, and the agent waits {LEAVE_WITHIN:?} \
             for a callback: it is too slow for this test, which says nothing about the \
             agent"
        );
    }

    /// put a thread inside a breakpoint's condition, which it stays in until
    /// `leave` is asked for: a give-back waits for it before it frees the tool
    /// id
    fn hold_a_callback(&self, session: &mut Session) {
        let line = line_of(self.fixture.source(), "the condition is evaluated here");
        session.ask(&FromEngine::SetBreakpoints {
            breakpoints: vec![SourceBreakpoint {
                condition: Some("slow()".to_owned()),
                ..SourceBreakpoint::at(1, self.fixture.path(), line)
            }],
        });
        match session.hears() {
            FromAgent::BreakpointsResolved { .. } => {}
            other => panic!("the breakpoint was not answered: {other:?}"),
        }
        self.ask("reach");
        self.said("inside");
    }
}

/// an engine an attach was asked for, before the agent has connected
struct Listening {
    listener: TcpListener,
    token: [u8; TOKEN_LEN],
}

impl Listening {
    fn for_the(program: &Program, which: u8) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("loopback has a free port");
        listener
            .set_nonblocking(true)
            .expect("a listener can be polled");
        // on the listener, which is where what it accepts takes its own from
        rustix::net::sockopt::set_socket_recv_buffer_size(&listener, 256 << 10)
            .expect("a receive buffer can be made smaller");
        let handoff = Handoff {
            endpoint: listener
                .local_addr()
                .expect("a bound listener has an address")
                .to_string(),
            token: format!("{which:02x}").repeat(TOKEN_LEN),
            child_token: "cd".repeat(TOKEN_LEN),
            // a directory that is on no path until bpd puts it there, as the staged one is
            sitecustomize: program.file("site").display().to_string(),
        };
        std::fs::write(program.file(&format!("handoff-{which}")), handoff.render())
            .expect("a file can be made beside the program");
        Self {
            listener,
            token: [which; TOKEN_LEN],
        }
    }

    /// the agent's connection, if it makes one in time
    fn joined_within(&self, patience: Duration) -> Option<Session> {
        let deadline = Instant::now() + patience;
        let mut stream = loop {
            match self.listener.accept() {
                Ok((stream, _)) => break stream,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(error) => panic!("the listener failed: {error}"),
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(2));
        };
        // macos hands an accepted socket the listener's own setting
        stream
            .set_nonblocking(false)
            .expect("a connection can be waited on");
        // what an agent that never answers ends as, rather than as a test that
        // never does
        stream
            .set_read_timeout(Some(PATIENCE))
            .expect("a minute is a timeout a socket takes");
        frame::read_handshake(&mut stream, &self.token).expect("the agent presents the token");
        frame::write_handshake(&mut stream, &self.token).expect("the agent reads the handshake");
        Some(Session {
            stream,
            buffer: Vec::new(),
        })
    }
}

/// the engine's end of a session
struct Session {
    stream: TcpStream,
    buffer: Vec<u8>,
}

impl Session {
    /// read the word that the agent is attached, which is its first
    fn open(mut self) -> Self {
        match self.hears() {
            FromAgent::AttachedRunning { .. } => self,
            other => panic!("a session opened with {other:?}"),
        }
    }

    fn ask(&mut self, request: &FromEngine) {
        message::write(&mut self.stream, request).expect("the agent is reading");
    }

    fn hears(&mut self) -> FromAgent {
        message::read(&mut self.stream, &mut self.buffer)
            .expect("the agent answers")
            .expect("the agent has not hung up")
    }

    /// a breakpoint on the program's one line that has `line` in it
    fn breaks_at(&mut self, program: &Program, line: &str) {
        let line = line_of(program.fixture.source(), line);
        self.ask(&FromEngine::SetBreakpoints {
            breakpoints: vec![SourceBreakpoint::at(1, program.fixture.path(), line)],
        });
        match self.hears() {
            FromAgent::BreakpointsResolved { .. } => {}
            other => panic!("the breakpoint was not answered: {other:?}"),
        }
    }

    /// the thread the next stop holds
    fn stopped(&mut self) -> u64 {
        self.stopped_at().0
    }

    /// that thread, and the number of the stop
    fn stopped_at(&mut self) -> (u64, u64) {
        loop {
            match self.hears() {
                FromAgent::Stopped { stop } => return (stop.thread, stop.stop),
                FromAgent::Spawned { .. } | FromAgent::Recomposed { .. } => {}
                other => panic!("no thread was held: {other:?}"),
            }
        }
    }

    fn lets_go(&mut self, thread: u64) {
        self.ask(&FromEngine::Resume {
            which: bpd_core::Which::Named {
                threads: vec![thread],
            },
        });
        loop {
            match self.hears() {
                FromAgent::Resumed { threads } => {
                    assert_eq!(threads, [thread]);
                    return;
                }
                FromAgent::Spawned { .. } => {}
                other => panic!("let go of, the agent said {other:?}"),
            }
        }
    }

    /// ask what only a thread of the agent's own can answer here, because
    /// nothing is held, and require the answer to be the next thing said
    fn answers(&mut self) {
        self.ask(&FromEngine::Threads { settle_ms: 0 });
        match self.hears() {
            FromAgent::Threads { .. } => {}
            other => panic!("asked for the threads, the agent said {other:?}"),
        }
    }

    /// read up to the give-back having begun
    fn until_it_is_being_given_back(&mut self) {
        loop {
            match self.hears() {
                FromAgent::Resumed { threads } => {
                    assert!(threads.is_empty(), "nothing was held, and {threads:?} was");
                    return;
                }
                FromAgent::Spawned { .. } => {}
                other => panic!("while giving the program back the agent said {other:?}"),
            }
        }
    }

    /// read up to the program having been given back, and the hang-up after it
    fn until_it_is_given_back(&mut self) {
        loop {
            match self.hears() {
                FromAgent::Detached { failed } => {
                    assert_eq!(failed, None);
                    break;
                }
                FromAgent::Spawned { .. } => {}
                other => panic!("while giving the program back the agent said {other:?}"),
            }
        }
        self.read_to_the_end();
    }

    /// read whatever is left, up to the agent hanging up
    fn read_to_the_end(&mut self) {
        std::io::copy(&mut self.stream, &mut std::io::sink())
            .expect("the agent closes the connection of a session that is over");
    }
}

#[test]
fn the_next_session_opens_once_the_last_ones_connection_is_down_and_hears_nothing_of_it() {
    // the give-back is held at its last step, with the tool id already free: a
    // frame larger than the socket is being written to an engine that has
    // stopped reading, so the connection cannot be taken down yet. an attach
    // that did not wait for that had its own connection taken down by it, and
    // waited for ever for an answer nothing was left to read the question of
    let Some(program) = Program::start() else {
        return;
    };
    let mut first = being_taken_down(&program);

    let listening = program.attaches(2);
    assert!(
        listening.joined_within(A_MOMENT).is_none(),
        "a second session was opened while the first one's connection was still \
         being taken down"
    );

    first.read_to_the_end();
    let mut second = listening
        .joined_within(PATIENCE)
        .expect("the second session opens once the first is down")
        .open();
    // the next thing said, so none of the records the first session had
    // queued: this one never asked to watch
    second.answers();
    second.ask(&FromEngine::Detach);
    second.until_it_is_being_given_back();
    second.until_it_is_given_back();
}

/// a session being given back, with the tool id free and its connection still up until
/// what is left on it has been read
fn being_taken_down(program: &Program) -> Session {
    let mut first = program.attached(1);
    program.hold_a_callback(&mut first);
    first.ask(&FromEngine::WatchRecompositions { on: true });
    match first.hears() {
        FromAgent::Watching { on } => assert!(on),
        other => panic!("the watch was not answered: {other:?}"),
    }
    // announced into the stream's queue, all of them before the give-back can
    // turn the watch off
    program.ask("record");
    program.said("recorded");

    // the engine is gone as far as the agent can tell, and this end still
    // decides what is read
    first
        .stream
        .shutdown(Shutdown::Write)
        .expect("the connection is open");
    // nothing is read until the give-back has had time to reach the connection, or every
    // record could be written before it got a word in
    std::thread::sleep(A_MOMENT);
    let mut read = 0;
    let mut since;
    let mut last = Instant::now();
    loop {
        // the give-back's wait for the callback can begin while the record before
        // `resumed` is being read
        since = last;
        last = Instant::now();
        // not decoded: for a record this size that is most of a slow machine's 10 s
        assert!(
            frame::read_frame_into(&mut first.stream, &mut first.buffer)
                .expect("the agent answers"),
            "the agent has hung up"
        );
        if first.buffer.len() > TEXT {
            read += 1;
            continue;
        }
        let said = String::from_utf8_lossy(&first.buffer);
        assert!(
            said.contains(r#""event":"resumed""#),
            "while giving the program back the agent said {said}"
        );
        break;
    }
    assert!(
        read < RECORDS,
        "all {RECORDS} records were written before the give-back got a word in, so \
         nothing is left to hold it with"
    );
    // the length of the next one, and nothing after it: it is being written
    // now and cannot be finished
    let mut length = [0; 4];
    first
        .stream
        .read_exact(&mut length)
        .expect("a record follows");
    let length = usize::try_from(u32::from_le_bytes(length)).expect("a length fits");
    assert!(
        length > TEXT,
        "a record of {length} bytes fits in the socket"
    );

    program.lets_the_callback_go(since);
    program.ask("until-the-tool-id-is-free");
    program.said("free");
    first
}

#[test]
fn a_session_after_one_that_ended_inside_a_fork_is_answered() {
    // `os.fork()` runs its `before` handlers, and the session ends before its
    // `after_in_parent` ones. the fork is over either way, and a next session
    // that still counted it would wait for it before it answered anything
    let Some(program) = Program::start() else {
        return;
    };
    let mut first = program.attached(1);
    program.hold_a_callback(&mut first);
    let since = Instant::now();
    first.ask(&FromEngine::Detach);
    first.until_it_is_being_given_back();

    program.ask("hold-fork");
    program.ask("fork");
    program.said("forking");
    program.lets_the_callback_go(since);
    first.until_it_is_given_back();
    program.ask("let-fork-go");
    program.said("forked");

    let mut second = program.attached(2);
    second.answers();
    // and one that begins and ends inside the session is still counted
    program.forks();
    match second.hears() {
        FromAgent::Spawned { .. } => {}
        other => panic!("the fork was reported as {other:?}"),
    }
    second.answers();
}

#[test]
fn a_session_opened_inside_a_fork_is_not_ended_by_it() {
    // the other way round: the fork began with no session, on a thread, and
    // its `after_in_parent` handlers find one. there is nothing they stood
    // down and so nothing to put back
    let Some(program) = Program::start() else {
        return;
    };
    program.ask("hold-fork");
    program.ask("fork-on-a-thread");
    program.said("forking");

    let mut session = program.attached(1);
    program.ask("let-fork-go");
    program.said("forked");
    assert_eq!(
        program.said("unraisable"),
        "[]",
        "the agent's fork handler raised into the program"
    );
    session.answers();
}

#[test]
fn a_program_given_back_forks_as_it_did_before() {
    // cpython counts the process's threads at `os.fork()`, and a program can
    // record the warning it raises for more than one. a thread of the agent's
    // left behind by a session that is over is one nothing stands down
    let Some(program) = Program::start() else {
        return;
    };
    assert_eq!(program.forks(), "[]", "the program has one thread");

    let mut session = program.attached(1);
    // each of these is a thread of the agent's own, beside the reader
    session.answers();
    session.ask(&FromEngine::WatchRecompositions { on: true });
    match session.hears() {
        FromAgent::Watching { on } => assert!(on),
        other => panic!("the watch was not answered: {other:?}"),
    }
    session.ask(&FromEngine::Detach);
    session.until_it_is_being_given_back();
    session.until_it_is_given_back();

    // the hang-up is not the give-back's last act, and an attach waits for
    // that. this one has no handoff, so waiting is all it does
    program.ask("attach-2");
    program.said("attaching-2");
    let refused = program.said("refused-2");
    assert!(refused.contains("could not be deleted"), "{refused}");

    assert_eq!(program.forks(), "[]", "what the session left behind");
}

#[test]
fn a_breakpoint_a_held_thread_was_still_to_set_is_not_the_next_sessions() {
    // a held thread answers what it was asked in order, and is let go only
    // after that. so what was queued behind a slow evaluation is carried out
    // once the settings have been put back, and would be the next session's
    let Some(program) = Program::start() else {
        return;
    };
    let other = program
        .fixture
        .sibling("other", "def f():\n    return 1\n\n\nf()\n");
    let line = line_of(program.fixture.source(), "the condition is evaluated here");
    let mut first = program.attached(1);
    first.ask(&FromEngine::SetBreakpoints {
        breakpoints: vec![SourceBreakpoint::at(1, program.fixture.path(), line)],
    });
    match first.hears() {
        FromAgent::BreakpointsResolved { .. } => {}
        other => panic!("the breakpoint was not answered: {other:?}"),
    }
    program.ask("reach");
    let stop = match first.hears() {
        FromAgent::Stopped { stop } => stop.stop,
        other => panic!("the thread was not held: {other:?}"),
    };
    first.ask(&FromEngine::Evaluate {
        frame: FrameId { stop, depth: 0 },
        expression: "slow()".to_owned(),
        detail: Detail::default(),
        statements: false,
    });
    program.said("inside");
    first.ask(&FromEngine::SetBreakpoints {
        breakpoints: vec![SourceBreakpoint::at(7, other, 2)],
    });
    let since = Instant::now();
    first.ask(&FromEngine::Detach);
    // said after the settings were put back the first time
    match first.hears() {
        FromAgent::Resumed { threads } => assert_eq!(threads.len(), 1),
        other => panic!("while giving the program back the agent said {other:?}"),
    }
    program.lets_the_callback_go(since);
    first.read_to_the_end();

    let mut second = program.attached(2);
    // the next thing said, so neither a breakpoint resolved nor a stop
    second.answers();
    program.ask("load");
    program.said("loaded");
    second.answers();
}

#[test]
fn a_child_of_a_fork_the_session_ended_inside_can_be_attached_to() {
    // the parent counted the fork before its session ended, and the child has
    // that count in the memory it inherited
    let Some(program) = Program::start() else {
        return;
    };
    let mut first = program.attached(1);
    program.hold_a_callback(&mut first);
    let since = Instant::now();
    first.ask(&FromEngine::Detach);
    first.until_it_is_being_given_back();
    program.ask("hold-fork");
    program.ask("fork-a-child-that-stays");
    program.said("forking");
    program.lets_the_callback_go(since);
    first.until_it_is_given_back();
    program.ask("let-fork-go");
    program.said("forked");

    program.attached(3).answers();
}

#[test]
fn a_child_forked_while_a_thread_was_held_can_be_given_back() {
    // the held thread is inside a callback, and stays in the parent. counted in the child
    // as well, it is one the child's give-back waits for and never sees leave
    let Some(program) = Program::start() else {
        return;
    };
    let line = line_of(program.fixture.source(), "the condition is evaluated here");
    let mut session = program.attached(1);
    session.ask(&FromEngine::SetBreakpoints {
        breakpoints: vec![SourceBreakpoint::at(1, program.fixture.path(), line)],
    });
    match session.hears() {
        FromAgent::BreakpointsResolved { .. } => {}
        other => panic!("the breakpoint was not answered: {other:?}"),
    }
    program.ask("reach");
    match session.hears() {
        FromAgent::Stopped { .. } => {}
        other => panic!("the thread was not held: {other:?}"),
    }
    program.ask("fork-a-child-that-stays");
    program.said("forked");

    let mut child = program.attached(3);
    child.answers();
    program.ask("fork-in-the-child");
    assert_eq!(
        program.said("forked"),
        "[]",
        "the child's own fork had a thread of the agent's on the process, for a thread \
         that is held in the parent"
    );
    child.ask(&FromEngine::Detach);
    child.until_it_is_being_given_back();
    child.until_it_is_given_back();
}

#[test]
fn a_child_forked_once_the_give_back_has_begun_has_no_session_that_answers_nothing() {
    // the program keeps the GIL from before the detach until it has forked, so the setting
    // that gives a child a session of its own has not been put back. a child that opened
    // one inherited that it was being given back: it held nothing and answered nothing
    let Some(program) = Program::start() else {
        return;
    };
    let listening = program.attaches(1);
    let mut session = listening
        .joined_within(PATIENCE)
        .expect("the session was opened")
        .open();
    session.ask(&FromEngine::DebugChildren { on: true });
    match session.hears() {
        FromAgent::DebuggingChildren { on } => assert!(on),
        other => panic!("the setting was not answered: {other:?}"),
    }
    program.ask("and-fork");
    program.ask("keep-the-gil");
    program.said("keeping");
    session.ask(&FromEngine::Detach);
    // nothing says when the reader has taken it. where it had not by then, the child has a
    // session that answers, which is as good
    std::thread::sleep(A_MOMENT);
    program.ask("let-go");

    let joined = listening.joined_within(A_MOMENT).map(|mut child| {
        child.ask(&FromEngine::Threads { settle_ms: 0 });
        while !matches!(child.hears(), FromAgent::Threads { .. }) {}
    });
    drop(listening);
    program.said("forked");
    let changed = program.said("surroundings");
    if joined.is_none() {
        // what the child starts would otherwise look for the session that is ending
        assert_eq!(changed, "", "what the child was left with");
    }
    session.until_it_is_being_given_back();
    session.until_it_is_given_back();
}

#[test]
fn a_pause_asked_for_as_the_program_is_given_back_goes_with_the_session() {
    // both wait for the interpreter, on threads of their own. a pause that got it last
    // found the tool id freed, and ended the program for it
    let Some(program) = Program::start() else {
        return;
    };
    for round in 0..ROUNDS {
        let mut session = program.attached(1 + round % 2);
        program.ask("keep-the-gil");
        program.said("keeping");
        session.ask(&FromEngine::Pause);
        session
            .stream
            .shutdown(Shutdown::Write)
            .expect("the connection is open");
        std::thread::sleep(Duration::from_millis(50));
        program.ask("let-go");
        session.read_to_the_end();
    }
    // the next thing said, so no pause of a session that has gone
    let mut last = program.attached(1);
    last.answers();
}

#[test]
fn an_attach_that_arrives_in_a_condition_the_give_back_waits_for_does_not_wait_for_it() {
    // the interpreter runs the attach script wherever the main thread is. an attach that
    // waited there kept the condition from finishing, so the tool id was kept and nothing
    // could attach to the program again
    let Some(program) = Program::start() else {
        return;
    };
    let line = line_of(program.fixture.source(), "the condition is evaluated here");
    let mut first = program.attached(1);
    first.ask(&FromEngine::SetBreakpoints {
        breakpoints: vec![SourceBreakpoint {
            condition: Some("attaches()".to_owned()),
            ..SourceBreakpoint::at(1, program.fixture.path(), line)
        }],
    });
    match first.hears() {
        FromAgent::BreakpointsResolved { .. } => {}
        other => panic!("the breakpoint was not answered: {other:?}"),
    }
    program.ask("reach-here");
    program.said("inside");
    first.ask(&FromEngine::Detach);
    first.until_it_is_being_given_back();
    let listening = program.attaches(2);
    let refused = program.said("refused-2");
    assert!(refused.contains("in the middle of"), "{refused}");
    drop(listening);
    first.until_it_is_given_back();

    program.attached(2).answers();
}

#[test]
fn a_session_with_a_forked_child_has_none_of_the_parents_breakpoints() {
    // they are in the memory the child inherited, and they were bound as soon as the
    // child loaded what they are in
    let Some(program) = Program::start() else {
        return;
    };
    let other = program
        .fixture
        .sibling("other", "def f():\n    return 1\n\n\nf()\n");
    let mut parent = program.attached(1);
    parent.ask(&FromEngine::SetBreakpoints {
        breakpoints: vec![SourceBreakpoint::at(7, other, 2)],
    });
    match parent.hears() {
        FromAgent::BreakpointsResolved { .. } => {}
        other => panic!("the breakpoint was not answered: {other:?}"),
    }
    program.ask("fork-a-child-that-stays");
    program.said("forked");

    let mut child = program.attached(3);
    program.ask("load-in-the-child");
    program.said("loaded");
    // the next thing said, so neither a breakpoint resolved nor a stop
    child.answers();
}

#[test]
fn an_attached_program_ends_with_its_last_thread_while_the_session_is_open() {
    // its main thread ends itself, so nothing calls `exit`, and what is left on the process
    // is the agent's
    let Some(mut program) = Program::start() else {
        return;
    };
    let mut session = program.attached(1);
    // answered on a second thread of the agent's, so both have to leave
    session.answers();
    program.ask("end-the-main-thread");
    session.read_to_the_end();
    let status = program.target.ended();
    assert!(status.success(), "the program exited with {status}");
}

#[test]
fn a_thread_held_in_a_before_handler_of_an_attached_program_is_answered() {
    a_thread_held_in_a_handler_is_answered("    if asked(\"hold-fork\"):");
}

#[test]
fn a_thread_held_in_an_after_handler_of_an_attached_program_is_answered() {
    a_thread_held_in_a_handler_is_answered("    if asked(\"wait-for-it\"):");
}

/// hold the forking thread in one of the program's own fork handlers, let it go, and
/// require the fork to have been the one the program would have had
///
/// the program registered its handlers before the agent did. so its `before` one runs
/// after the agent's, and its `after_in_parent` one runs before
fn a_thread_held_in_a_handler_is_answered(at: &str) {
    let Some(program) = Program::start() else {
        return;
    };
    let mut session = program.attached(1);
    session.breaks_at(&program, at);
    the_fork_is_answered_and_is_as_it_was(&program, session);
}

#[test]
fn a_thread_held_after_a_fork_that_is_not_pythons_changes_nothing_of_pythons_own() {
    // the first copy takes the agent's threads off, and holding the thread puts them back.
    // so they have to go again at the second, which is the one cpython counts threads for
    let Some(program) = Program::start() else {
        return;
    };
    let mut session = program.attached(1);
    session.breaks_at(&program, "return  # the handler is done");
    program.ask("fork-directly");
    the_fork_is_answered_and_is_as_it_was(&program, session);
}

fn the_fork_is_answered_and_is_as_it_was(program: &Program, mut session: Session) {
    program.ask("fork");
    let stop = session.stopped();
    session.lets_go(stop);
    assert_eq!(
        program.said("forked"),
        "[]",
        "a thread of the agent's was on the process when it forked"
    );
    assert_eq!(program.said("unraisable"), "[]");
    session.answers();
}

#[test]
fn a_thread_held_while_an_after_handler_waits_for_it_is_answered() {
    // held before the fork, so nothing the agent does as a thread is held comes after the
    // reader has gone
    let Some(program) = Program::start() else {
        return;
    };
    let mut session = program.attached(1);
    session.breaks_at(&program, "return 1  # with the lock");
    program.ask("lock");
    let stop = session.stopped();
    program.ask("wait-for-it");
    program.ask("fork");
    program.said("waiting");
    session.lets_go(stop);
    program.said("forked");
    assert_eq!(program.said("unraisable"), "[]");
    session.answers();
}

#[test]
fn a_thread_with_records_to_stream_is_held_in_an_after_handler() {
    // it waits for what it recorded to be written before it is held, and a fork takes the
    // thread that writes it off the process as well
    let Some(program) = Program::start() else {
        return;
    };
    let mut session = program.attached(1);
    session.breaks_at(&program, "    if asked(\"wait-for-it\"):");
    session.ask(&FromEngine::WatchRecompositions { on: true });
    match session.hears() {
        FromAgent::Watching { on } => assert!(on),
        other => panic!("the watch was not turned on: {other:?}"),
    }
    program.ask("record-in-the-handler");
    program.ask("fork");
    let stop = session.stopped();
    session.lets_go(stop);
    program.said("forked");
    session.answers();
}

#[test]
fn what_was_asked_before_a_thread_was_held_inside_a_fork_is_answered_by_it() {
    // the thread that answers a running program is off the process for the whole of the
    // fork. an engine waits for its answer before it asks for anything else, so one that
    // waited for the fork would wait for a thread nobody could ask to be let go
    let Some(program) = Program::start() else {
        return;
    };
    let mut session = program.attached(1);
    session.breaks_at(&program, "return  # the handler is done");
    program.ask("hold-fork");
    program.ask("fork");
    program.said("forking");
    session.ask(&FromEngine::Threads { settle_ms: 0 });
    // long enough for it to have been read. nothing says when it has
    std::thread::sleep(A_MOMENT);
    program.ask("let-fork-go");
    let stop = session.stopped();
    match session.hears() {
        FromAgent::Threads { .. } => {}
        other => panic!("asked for the threads, the agent said {other:?}"),
    }
    session.lets_go(stop);
    program.said("forked");
    session.answers();
}

#[test]
fn what_was_asked_of_a_busy_thread_inside_a_fork_is_answered_once_it_is_done() {
    let Some(program) = Program::start() else {
        return;
    };
    let mut session = program.attached(1);
    session.breaks_at(&program, "return 1  # with the lock");
    program.ask("lock");
    let (thread, stop) = session.stopped_at();
    program.ask("hold-fork");
    program.ask("fork");
    program.said("forking");
    session.ask(&FromEngine::Aside {
        asked: Box::new(FromEngine::Evaluate {
            frame: FrameId { stop, depth: 0 },
            expression: "slow()".to_owned(),
            detail: Detail::default(),
            statements: false,
        }),
    });
    program.said("inside");
    session.ask(&FromEngine::Threads { settle_ms: 0 });
    std::thread::sleep(A_MOMENT);
    program.ask("leave");
    let mut answered = (false, false);
    while answered != (true, true) {
        match session.hears() {
            FromAgent::Aside { .. } => answered.0 = true,
            FromAgent::Threads { .. } => answered.1 = true,
            FromAgent::Spawned { .. } => {}
            other => panic!("asked for two things, the agent said {other:?}"),
        }
    }
    session.lets_go(thread);
    program.ask("let-fork-go");
    program.said("forked");
    session.answers();
}

#[test]
fn a_child_in_its_own_fork_handler_is_not_held_on_the_parents_session() {
    a_child_in_its_own_fork_handler_leaves_the_parents_session_alone(&[]);
}

#[test]
fn a_child_that_forks_in_its_own_fork_handler_does_not_read_the_parents_session() {
    a_child_in_its_own_fork_handler_leaves_the_parents_session_alone(&["fork-in-the-handler"]);
}

/// the program registered its `after_in_child` handler before the agent did, so it runs in
/// a child that has not given up its copy of the session
fn a_child_in_its_own_fork_handler_leaves_the_parents_session_alone(asked: &[&str]) {
    let Some(program) = Program::start() else {
        return;
    };
    let mut session = program.attached(1);
    session.breaks_at(&program, "# before the agent has given the session up");
    program.ask("handle-in-the-child");
    for name in asked {
        program.ask(name);
    }
    program.ask("fork");
    match session.hears() {
        FromAgent::Spawned { .. } => {}
        other => panic!("the fork was reported as {other:?}"),
    }
    program.said("in-the-child");
    // more than one, because a child reading as well takes some and not all
    for _ in 0..20 {
        session.answers();
    }
    program.ask("leave-the-child");
    program.said("forked");
    session.answers();
}

#[test]
fn what_was_waiting_behind_an_answer_when_a_fork_began_is_answered_by_a_held_thread() {
    // the thread was held before the fork, so it had no reason to look for anything the
    // fork left behind. the first question takes the answering thread as long as it
    // settles, and the fork waits for that one. the second is still in its queue
    let Some(program) = Program::start() else {
        return;
    };
    let mut session = program.attached(1);
    session.breaks_at(&program, "return 1  # with the lock");
    session.ask(&FromEngine::Threads { settle_ms: 4000 });
    session.ask(&FromEngine::Threads { settle_ms: 0 });
    // read before the thread is held, which would answer the second itself
    std::thread::sleep(A_MOMENT);
    program.ask("lock");
    let thread = match session.hears() {
        FromAgent::Stopped { stop } => stop.thread,
        other => panic!(
            "the thread is held while the first answer settles, or this is about nothing: \
             {other:?}"
        ),
    };
    program.ask("take-the-lock");
    program.ask("fork");
    let mut answered = 0;
    while answered < 2 {
        match session.hears() {
            FromAgent::Threads { .. } => answered += 1,
            FromAgent::Spawned { .. } => {}
            other => panic!("asked for the threads twice, the agent said {other:?}"),
        }
    }
    session.lets_go(thread);
    program.said("forked");
    session.answers();
}

#[test]
fn an_attach_to_a_copy_python_was_not_told_of_is_refused_for_that() {
    let Some(program) = Program::start() else {
        return;
    };
    let mut session = program.attached(1);
    let _listening = Listening::for_the(&program, 3);
    program.ask("copy-myself");
    let refused = program.said("refused-3");
    assert!(
        refused.contains("this process is a copy that a fork made"),
        "{refused}"
    );
    program.said("copied");
    session.answers();
}

#[test]
fn a_copy_of_a_copy_made_as_the_program_is_given_back_is_refused_too() {
    // the give-back is not under way in the first copy, and what it had yet to end is as
    // it was in both
    let Some(program) = Program::start() else {
        return;
    };
    let mut first = being_taken_down(&program);
    let _listening = Listening::for_the(&program, 3);
    program.ask("and-again");
    program.ask("copy-myself");
    let refused = program.said("refused-3");
    assert!(
        refused.contains("this process is a copy that a fork made"),
        "{refused}"
    );
    program.said("copied");
    first.read_to_the_end();
}

#[test]
fn a_copy_of_a_program_that_was_given_back_can_be_attached_to() {
    // the C library calls what the agent left with it, but there was no session for the
    // copy to inherit
    let Some(program) = Program::start() else {
        return;
    };
    let mut session = program.attached(1);
    session.ask(&FromEngine::Detach);
    session.until_it_is_being_given_back();
    session.until_it_is_given_back();
    let mut copy = attached_to_a_copy(&program);
    copy.answers();
    program.ask("leave-the-copy");
    program.said("copied");
}

#[test]
fn a_copy_made_while_a_fork_of_the_last_session_goes_on_is_answered() {
    // the thread that is inside the fork is not in the copy, so nothing there ends it
    let Some(program) = Program::start() else {
        return;
    };
    let mut session = program.attached(1);
    program.ask("hold-the-lock");
    program.said("locked");
    program.ask("take-the-lock");
    program.ask("fork-on-a-thread");
    program.said("taking");
    session.ask(&FromEngine::Detach);
    session.until_it_is_being_given_back();
    session.until_it_is_given_back();
    let mut copy = attached_to_a_copy(&program);
    copy.answers();
    program.ask("leave-the-copy");
    program.said("copied");
    program.ask("release-the-lock");
    program.said("forked");
}

/// a session in a copy that python was not told of, made once the last has been given back
///
/// nobody waits for the give-back's last act before the first copy is made. one made ahead
/// of it is refused, and another is made
fn attached_to_a_copy(program: &Program) -> Session {
    let listening = Listening::for_the(program, 3);
    let deadline = Instant::now() + PATIENCE;
    program.ask("copy-myself");
    loop {
        if let Some(copy) = listening.joined_within(Duration::from_millis(20)) {
            return copy.open();
        }
        if program.file("refused-3").exists() {
            let refused = program.said("refused-3");
            program.said("copied");
            assert!(Instant::now() < deadline, "{refused}");
            program.ask("copy-myself");
        }
        assert!(Instant::now() < deadline, "the copy never attached");
    }
}

#[test]
fn an_attach_before_a_child_has_given_up_its_copy_is_refused_after_a_give_back_too() {
    // the agent's own handler has yet to run in this child, and it would end the session
    let Some(program) = Program::start() else {
        return;
    };
    given_back(&program);
    let _listening = Listening::for_the(&program, 3);
    program.ask("attach-in-the-handler");
    program.ask("handle-in-the-child");
    program.ask("fork");
    let refused = program.said("refused-3");
    assert!(
        refused.contains("if python made the fork, try again"),
        "{refused}"
    );
    program.said("in-the-child");
    program.ask("leave-the-child");
    program.said("forked");
}

/// a session opened and given back, to its end
fn given_back(program: &Program) {
    let mut session = program.attached(1);
    session.ask(&FromEngine::Detach);
    session.until_it_is_being_given_back();
    session.until_it_is_given_back();
    // the hang-up is not the give-back's last act, and an attach waits for that. this one
    // has no handoff, so waiting is all it does
    program.ask("attach-2");
    program.said("attaching-2");
    let refused = program.said("refused-2");
    assert!(refused.contains("could not be deleted"), "{refused}");
}

#[test]
fn a_child_that_goes_on_into_the_fork_it_was_made_in_has_children_like_any_other() {
    // made by a `before` handler of the outer fork, which the child then makes as well.
    // the agent was told of that fork once, in the parent
    let Some(program) = Program::start() else {
        return;
    };
    given_back(&program);
    let _listening = Listening::for_the(&program, 3);
    program.ask("fork-and-go-on");
    program.ask("fork");
    let refused = program.said("refused-3");
    assert!(
        refused.contains("if python made the fork, try again"),
        "{refused}"
    );
    program.said("in-the-child");
    program.ask("leave-the-child");
    program.said("forked");
}

#[test]
fn a_program_that_waits_in_a_before_handler_can_be_paused_there() {
    let Some(program) = Program::start() else {
        return;
    };
    let mut session = program.attached(1);
    program.ask("hold-fork");
    program.ask("fork");
    program.said("forking");
    match session.hears() {
        FromAgent::Spawned { .. } => {}
        other => panic!("the fork was reported as {other:?}"),
    }
    session.ask(&FromEngine::Pause);
    match session.hears() {
        FromAgent::Pausing { .. } => {}
        other => panic!("the pause was answered with {other:?}"),
    }
    let thread = session.stopped();
    program.ask("let-fork-go");
    session.lets_go(thread);
    program.said("forked");
    session.answers();
}
