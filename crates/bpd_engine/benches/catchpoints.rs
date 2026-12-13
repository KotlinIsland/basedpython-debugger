//! what a catchpoint costs the program, per audit event it raises
//!
//! the audit hook is called for **every** event the process raises, and the
//! commonest one in an ordinary program is `object.__getattr__` — raised by
//! reading a frame's `f_code`, which `inspect`, `logging`, `traceback` and every
//! profiler do. measured on 3.14, a program doing nothing unusual raised three
//! hundred thousand of them a second. so the hook's cost with nothing set has to
//! be nothing measurable, and its cost with a catchpoint set has to be a lookup
//! rather than an interpreter call, until a catchpoint names the event
//!
//! the workload reads `f_code` off one frame in a loop, which raises exactly one
//! `object.__getattr__` per pass and nothing else, and times the loop with the
//! program's own clock — so the fixed cost of starting a session lands outside
//! it. each row runs `iters` passes, so criterion reports **nanoseconds per
//! event**. the rows:
//!
//! - **`bare`** — the interpreter with no debugger, which has no hook at all
//! - **`none set`** — under bpd with no catchpoint. the hook is bpd's own,
//!   installed for child processes, and this is what it costs an event it does
//!   not watch: a comparison against six names and one relaxed load
//! - **`unrelated`** — one catchpoint armed, on `socket.connect`. every event is now
//!   looked up by name, and this one is not found
//! - **`hot, false`** — a catchpoint on `object.__getattr__` whose condition is
//!   `False`. every event is a python evaluation, which is the price of asking
//!   for one, and the row says how much
//! - **`family, false`** — the same through `object.*`, a prefix rather than a
//!   name
//!
//! nothing here takes the debugger's word for the run: every row asserts the
//! program exited cleanly and wrote the loop's time, and the catchpoint rows
//! assert the catchpoint armed. a catchpoint that silently did not arm would
//! post the cheapest number in the table
//!
//! the figures, and the machine they came from, are in
//! `docs/development/catchpoints.md`

// `criterion_group!` generates an undocumented public function, and a bench
// target has no public api for `missing_docs` to be protecting
#![allow(missing_docs)]

use std::path::Path;
use std::process::Command;
use std::time::Duration;

use bpd_core::{Arming, Catchpoint, Running};
use bpd_engine::{Launched, Program};
use bpd_test::debuggee::Fixture;
use criterion::{Criterion, criterion_group, criterion_main};

/// the loop, timed by the program and written beside it in nanoseconds
const WORKLOAD: &str = r#"import pathlib
import sys
import time

passes = int(sys.argv[1])
frame = sys._getframe()
start = time.perf_counter_ns()
for _ in range(passes):
    frame.f_code
elapsed = time.perf_counter_ns() - start
pathlib.Path(__file__).with_name("elapsed").write_text(str(elapsed))
"#;

/// what the loop took, as the program measured it
fn elapsed(fixture: &Fixture) -> Duration {
    let written = std::fs::read_to_string(fixture.directory().join("elapsed"))
        .expect("the workload writes its time before it exits");
    Duration::from_nanos(
        written
            .trim()
            .parse()
            .expect("the workload writes an integer"),
    )
}

/// the loop with no debugger at all
fn bare(fixture: &Fixture, passes: u64) -> Duration {
    let interpreter = bpd_test::agent::matching_interpreter();
    let status = Command::new(&interpreter.executable)
        .arg(fixture.path())
        .arg(passes.to_string())
        .status()
        .expect("the interpreter starts");
    assert!(status.success(), "the bare workload exited with {status}");
    elapsed(fixture)
}

/// the loop under bpd, with `catchpoints` set before it runs
fn debugged(fixture: &Fixture, passes: u64, catchpoints: &[Catchpoint]) -> Duration {
    let interpreter = bpd_test::agent::matching_interpreter();
    let mut debuggee = match bpd_engine::launch(
        interpreter,
        &Program::Script(fixture.path()),
        &[passes.to_string().into()],
    ) {
        Ok(Launched::Stopped(debuggee)) => debuggee,
        Ok(Launched::ExitedBeforeStopping(status)) => {
            panic!("the workload exited with {status} before it stopped")
        }
        Err(error) => panic!("the workload did not launch: {error}"),
    };
    if !catchpoints.is_empty() {
        let resolved = debuggee
            .set_catchpoints(catchpoints.to_vec())
            .expect("the catchpoints were answered");
        for catchpoint in resolved {
            assert!(
                matches!(catchpoint.arming, Arming::Armed { .. }),
                "catchpoint {} did not arm: {}",
                catchpoint.id,
                catchpoint.arming
            );
        }
    }
    match debuggee
        .run(&mut bpd_test::reporting::Unreported)
        .expect("the workload ran")
    {
        Running::Exited { status, .. } => {
            assert!(
                status.success(),
                "the debugged workload exited with {status}"
            );
        }
        other => panic!("nothing in the workload stops, and it ended with {other:?}"),
    }
    elapsed(fixture)
}

fn per_event(criterion: &mut Criterion) {
    let fixture = Fixture::new("hot_events", WORKLOAD);
    let rows: [(&str, Vec<Catchpoint>); 4] = [
        ("none set", Vec::new()),
        ("unrelated", vec![Catchpoint::on(1, "socket.connect")]),
        (
            "hot, false",
            vec![Catchpoint::on(1, "object.__getattr__").when("False")],
        ),
        (
            "family, false",
            vec![Catchpoint::on(1, "object.*").when("False")],
        ),
    ];

    let mut group = criterion.benchmark_group("catch/per_event");
    // a sample is a process, so there are few of them and each is long
    group.sample_size(10);
    group.measurement_time(Duration::from_secs(20));
    group.bench_function("bare", |bencher| {
        bencher.iter_custom(|iters| bare(&fixture, iters));
    });
    for (name, catchpoints) in &rows {
        group.bench_function(*name, |bencher| {
            bencher.iter_custom(|iters| debugged(&fixture, iters, catchpoints));
        });
    }
    group.finish();
    assert!(Path::new(&fixture.path()).exists());
}

criterion_group!(benches, per_event);
criterion_main!(benches);
