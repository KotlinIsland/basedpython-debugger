//! turning a source location into a code object and an offset
//!
//! the rule this module exists to enforce is the one in the architecture doc:
//! `bpd` never reports a breakpoint as set unless there is a code object and an
//! offset behind it. everything else here follows from that — a location that
//! cannot be resolved is reported unbound with the reason, a location that is
//! not executable moves and says where it moved to, and a location in a module
//! that has not been imported is reported unbound now and reported again, on
//! its own, the moment the import makes it bindable

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, RwLock};

use bpd_core::{Binding, NoArming, Resolved, Site, SourceBreakpoint, Unbound};
use pyo3::prelude::*;

use crate::conditions::Plan;
use crate::files::{self, FileId};
use crate::{attributes, code, events, session, templates};

/// one requested breakpoint, with the file it was resolved against
///
/// the identity is worked out when the client sets the breakpoint and kept,
/// rather than recomputed: rebinding is attempted every time a new file is
/// loaded, and a `stat` per breakpoint per import would put the filesystem on
/// a path that runs while the program does
#[derive(Debug)]
struct Pending {
    request: SourceBreakpoint,
    identity: Result<FileId, String>,
    /// the compiled condition, hit count and log message, or why there are none
    ///
    /// compiled once, when the request arrives, and never on the event path.
    /// the hit counter lives in here, which is why an unchanged request keeps
    /// the same `Plan` across a rebinding
    plan: Result<Arc<Plan>, Unbound>,
}

/// a code object with `LINE` events turned on, and what to do at each line
#[derive(Debug)]
struct Armed {
    /// the strong reference that keeps this code object's address unique
    code: Py<PyAny>,
    /// the line its frames start on — see [`code::Unit::starts_on`]
    starts_on: Option<u32>,
    /// line -> what the breakpoints bound to it do, smallest id first
    lines: BTreeMap<u32, Vec<Arc<Plan>>>,
}

#[derive(Debug)]
struct State {
    pending: Vec<Pending>,
    /// what the client was last told about each breakpoint
    reported: BTreeMap<u32, Binding>,
    /// by code object address, which is sound because `Armed` holds the object
    armed: BTreeMap<usize, Armed>,
    /// the breakpoints that have acted at least once since this set was set
    ///
    /// what arms a breakpoint that named [`SourceBreakpoint::after`]. it is the
    /// **process's** memory rather than a thread's, because the interpreter's
    /// local events are per code object: a per-thread sequence would mean
    /// watching the location on every thread and throwing away what the others
    /// saw, which is the cost this feature is supposed not to have
    ///
    /// cleared with the set, because the ids are the client's and a new set
    /// gives them to different breakpoints
    fired: BTreeSet<u32>,
}

impl State {
    const fn new() -> Self {
        Self {
            pending: Vec::new(),
            reported: BTreeMap::new(),
            armed: BTreeMap::new(),
            fired: BTreeSet::new(),
        }
    }
}

static STATE: RwLock<State> = RwLock::new(State::new());

fn read() -> std::sync::RwLockReadGuard<'static, State> {
    STATE
        .read()
        .expect("the breakpoint lock is only held for map operations, which do not panic")
}

fn write() -> std::sync::RwLockWriteGuard<'static, State> {
    STATE
        .write()
        .expect("the breakpoint lock is only held for map operations, which do not panic")
}

/// what the breakpoints bound to this line of this code object do, if any
///
/// the whole of the `LINE` event path's decision. it is a lookup on an address
/// and an integer, and it allocates nothing unless the answer is yes
///
/// the plans are handed back rather than read under the lock, because deciding
/// them runs user python: a condition that imports a module re-enters the
/// rebinding path, which takes this lock for writing, and `RwLock` is not
/// reentrant
pub(crate) fn hit(address: usize, line: u32) -> Option<Vec<Arc<Plan>>> {
    read().armed.get(&address)?.lines.get(&line).cloned()
}

/// [`hit`], leaving out the breakpoints a restart said it goes by without
pub(crate) fn hit_apart_from(
    address: usize,
    line: u32,
    passed: &[Arc<Plan>],
) -> Option<Vec<Arc<Plan>>> {
    let mut plans = hit(address, line)?;
    plans.retain(|plan| !passed.iter().any(|named| named.asks_the_same(plan)));
    (!plans.is_empty()).then_some(plans)
}

/// the breakpoints bound to this line of this code object, by the client's id
///
/// the same lookup [`hit`] makes and none of the deciding: nothing is evaluated
/// and no hit count moves. it exists because a jump's destination line is
/// **not** announced — no `LINE` event is delivered for it — so a breakpoint
/// bound there does not fire for the pass the jump lands in, and the answer to
/// the jump has to say which ones those are
pub(crate) fn bound_at(address: usize, line: u32) -> Vec<u32> {
    read()
        .armed
        .get(&address)
        .and_then(|armed| armed.lines.get(&line))
        .map(|plans| plans.iter().map(|plan| plan.id).collect())
        .unwrap_or_default()
}

/// what the breakpoint set wants of one code object
///
/// half of what the interpreter is told about it — a step being made in the
/// same code object wants the other half, and `set_local_events` takes one mask
///
/// a breakpoint on the line a frame **starts** on wants `PY_START` beside
/// `LINE`, on every call. cpython reports a line only when the instruction
/// before it was on another one, and makes one exception for the instruction
/// that starts a frame: `_Py_call_instrumentation_line` goes on when that is a
/// `RESUME` or an `INSTRUMENTED_RESUME`. a `RESUME` nothing instruments is
/// specialised to a `RESUME_CHECK` the first time it runs, which is neither, so
/// from the next call on the line is never reported. `PY_START` is what keeps
/// it instrumented — `a_line_the_frame_starts_on_is_reported_only_while_its_start_is`
///
/// only that line, so a breakpoint anywhere else in a function costs its calls
/// nothing
pub(crate) fn local(address: usize) -> events::Local {
    let state = read();
    let Some(armed) = state.armed.get(&address) else {
        return events::Local::default();
    };
    events::Local {
        line: true,
        instruction: false,
        py_return: false,
        py_start: armed
            .starts_on
            .is_some_and(|line| armed.lines.contains_key(&line)),
    }
}

/// replace the whole breakpoint set and say how every one of them resolved
pub(crate) fn apply(
    python: Python<'_>,
    requested: Vec<SourceBreakpoint>,
) -> PyResult<Vec<Resolved>> {
    Ok(set(python, requested)?.0)
}

/// replace the whole set and say only what the client has not been told
///
/// what a **remap** arms the set with. the client did not ask for a breakpoint
/// set here — it asked for a build's code to be replaced, and the set is armed
/// again because the tree it was sorted against was staged again. so the answer
/// is the same shape a rebinding has: the ones whose answer is not what the
/// client was last told, and nothing about the ones that did not move
pub(crate) fn rearm(
    python: Python<'_>,
    requested: Vec<SourceBreakpoint>,
) -> PyResult<Vec<Resolved>> {
    Ok(set(python, requested)?.1)
}

/// both answers to replacing the set: every resolution, and the ones that moved
fn set(
    python: Python<'_>,
    requested: Vec<SourceBreakpoint>,
) -> PyResult<(Vec<Resolved>, Vec<Resolved>)> {
    debug_assert!(
        requested
            .iter()
            .map(|request| request.id)
            .collect::<BTreeSet<_>>()
            .len()
            == requested.len(),
        "the engine refuses a request with a repeated breakpoint id, so an id \
         names one breakpoint here"
    );

    if requested.iter().any(|request| request.access.is_some()) {
        attributes::prepare(python)?;
    }

    // a breakpoint the client asked for again, unchanged, keeps its hit counter.
    // rebuilding it would reset the count every time any *other* breakpoint in
    // the set moved, and "the third time this line runs" would quietly mean
    // something else
    let previous: BTreeMap<u32, (SourceBreakpoint, Result<Arc<Plan>, Unbound>)> = read()
        .pending
        .iter()
        .map(|pending| {
            (
                pending.request.id,
                (pending.request.clone(), pending.plan.clone()),
            )
        })
        .collect();

    let pending = requested
        .into_iter()
        .map(|request| Pending {
            identity: files::identify(&request.file),
            plan: match previous.get(&request.id) {
                // the suspend policy is changed in place, so a breakpoint whose
                // policy was all that changed keeps its count too
                Some((before, plan))
                    if SourceBreakpoint {
                        suspend: request.suspend,
                        ..before.clone()
                    } == request =>
                {
                    if let Ok(plan) = plan {
                        plan.suspend(request.suspend);
                    }
                    plan.clone()
                }
                _ => Plan::compile(python, &request).map(Arc::new),
            },
            request,
        })
        .collect();
    write().pending = pending;

    resolve_all(python)
}

/// re-resolve everything and report only what a newly loaded file, or code
/// compiled again from one that was loaded, changed
pub(crate) fn rebind(python: Python<'_>, loaded: &FileId) -> PyResult<Vec<Resolved>> {
    // a `.by` breakpoint is about the generated python behind it too, which a
    // program that imports that python with python's own loader compiles under
    // its own name
    let relevant = read().pending.iter().any(|pending| {
        pending.identity.as_ref() == Ok(loaded)
            || crate::sources::generated_identity(&pending.request.file).as_ref() == Some(loaded)
    });

    // django may have become importable with this file, and that changes the
    // answer for every template breakpoint in the set at once. it is a
    // `sys.modules` lookup, and it stops being asked the moment it succeeds
    let django_arrived = !templates::available() && templates::resolve_hooks(python)?;

    if !relevant && !django_arrived {
        return Ok(Vec::new());
    }

    let (_all, changed) = resolve_all(python)?;
    Ok(changed)
}

/// arm whatever was waiting for the breakpoints that have just acted
///
/// called from the event path, which is why [`acted`] answers first: it takes
/// the lock briefly and says whether anything is waiting at all, so a program
/// whose breakpoints are not in a sequence pays a set insert per hit and nothing
/// else. only when the answer changes is the whole set resolved again, and that
/// happens once per link of a chain rather than once per hit
///
/// resolving from inside a `LINE` callback is safe, and that was measured
/// rather than assumed: on 3.13, 3.14, 3.15 and 3.14t, `set_local_events` on
/// another code object — and on the one the callback is running in — takes
/// effect, and `restart_events` from there is what makes a location that had
/// already returned `DISABLE` be offered again
pub(crate) fn arm_after(python: Python<'_>, acted_ids: &[u32]) -> PyResult<Vec<Resolved>> {
    if !acted(acted_ids) {
        return Ok(Vec::new());
    }
    let (_all, changed) = resolve_all(python)?;
    Ok(changed)
}

/// re-resolve everything and report what the answer is now, where it moved
///
/// what a code replacement is followed by. every breakpoint of the file whose
/// code was replaced was bound to a code object nothing will execute any more,
/// and the line it moved to may have changed with the edit — so the whole set is
/// resolved again against the tree that is running now. a breakpoint left
/// pointing at dead code would be one the client can see is set and that never
/// fires, which is the thing this module exists to prevent
pub(crate) fn reresolve(python: Python<'_>) -> PyResult<Vec<Resolved>> {
    let (_all, changed) = resolve_all(python)?;
    Ok(changed)
}

/// work out every binding, arm the interpreter for it, and record what was said
///
/// returns every resolution and, separately, the ones whose answer is not what
/// the client was last told
fn resolve_all(python: Python<'_>) -> PyResult<(Vec<Resolved>, Vec<Resolved>)> {
    // the resolution reads code objects and line tables, so the lock is not held
    // across it: a rebind runs inside a `PY_START` callback, and a lock held
    // over a call into the interpreter is a lock another thread can be waiting
    // for while it holds the one thing this one needs
    type Snapshot = (
        SourceBreakpoint,
        Result<FileId, String>,
        Result<Arc<Plan>, Unbound>,
    );
    let pending: Vec<Snapshot> = read()
        .pending
        .iter()
        .map(|pending| {
            (
                pending.request.clone(),
                pending.identity.clone(),
                pending.plan.clone(),
            )
        })
        .collect();

    // django's template machinery is only there once the program has imported
    // it, and the answer changes when it does. asking `sys.modules` costs one
    // dictionary lookup per resolution, and a resolution happens when the
    // breakpoint set changes or a new file is loaded — never on an event path
    templates::resolve_hooks(python)?;
    // a template breakpoint is answered from the parses the program still
    // holds, and only those
    templates::prune(python);

    let mut all = Vec::with_capacity(pending.len());
    let mut armed: BTreeMap<usize, Armed> = BTreeMap::new();
    let mut in_templates: BTreeMap<(FileId, u32), Vec<Arc<Plan>>> = BTreeMap::new();
    let mut on_attributes = Vec::new();

    let decided = arming(
        &pending
            .iter()
            .map(|(request, _, _)| request.clone())
            .collect::<Vec<_>>(),
        &read().fired,
    );

    for (request, identity, plan) in pending {
        let waiting = match decided.get(&request.id) {
            Some(Ok(waiting)) => *waiting,
            Some(Err(why)) => {
                // a chain that can never arm is refused **now**, the way a
                // condition that does not compile is: the alternative is a
                // breakpoint reported bound at a line nothing will ever watch
                all.push(Resolved {
                    id: request.id,
                    binding: Binding::Unbound {
                        reason: Unbound::NeverArms {
                            after: request.after.unwrap_or_else(|| {
                                unreachable!("only a breakpoint that named one can fail to arm")
                            }),
                            why: why.clone(),
                        },
                    },
                    waiting_for: None,
                });
                continue;
            }
            None => unreachable!("`arming` decides every breakpoint of the set"),
        };

        // a waiting breakpoint is resolved exactly as any other — the client is
        // told where it bound, because it did bind — and then its arming is
        // thrown away into a map nothing reads. that is what leaves its location
        // with no `LINE` events at all rather than watched and ignored
        let mut unarmed = BTreeMap::new();
        let mut unarmed_templates = BTreeMap::new();
        let mut unarmed_attributes = Vec::new();
        let (into, templates, attributes) = if waiting.is_some() {
            (
                &mut unarmed,
                &mut unarmed_templates,
                &mut unarmed_attributes,
            )
        } else {
            (&mut armed, &mut in_templates, &mut on_attributes)
        };
        let binding = resolve(
            python,
            &request,
            identity.as_ref(),
            &plan,
            into,
            templates,
            attributes,
        )?;
        all.push(Resolved {
            id: request.id,
            binding,
            waiting_for: waiting,
        });
    }

    let previous = {
        let mut state = write();
        std::mem::replace(&mut state.armed, armed)
    };
    templates::rearm(in_templates);
    arm(python, &previous)?;
    attributes::rearm(python, on_attributes)?;

    let mut state = write();
    let changed = all
        .iter()
        .filter(|resolution| state.reported.get(&resolution.id) != Some(&resolution.binding))
        .cloned()
        .collect();
    state.reported = all
        .iter()
        .map(|resolution| (resolution.id, resolution.binding.clone()))
        .collect();
    drop(state);

    Ok((all, changed))
}

/// bind one breakpoint, adding it to `armed` for every code object that holds it
/// what each breakpoint's `after` comes to, over the whole set at once
///
/// a chain is only decidable against every breakpoint in the set, which is why
/// this is one pass over all of them rather than a question asked while each is
/// resolved. `Ok(None)` is armed now — either it named nothing or the one it
/// named has already acted; `Ok(Some(id))` is waiting for `id`; `Err` is a
/// chain that can never arm anything
fn arming(
    pending: &[SourceBreakpoint],
    fired: &BTreeSet<u32>,
) -> BTreeMap<u32, Result<Option<u32>, NoArming>> {
    let ids: BTreeSet<u32> = pending.iter().map(|request| request.id).collect();
    let after: BTreeMap<u32, u32> = pending
        .iter()
        .filter_map(|request| request.after.map(|after| (request.id, after)))
        .collect();

    let mut decided = BTreeMap::new();
    for request in pending {
        let Some(names) = request.after else {
            decided.insert(request.id, Ok(None));
            continue;
        };
        if names == request.id {
            decided.insert(request.id, Err(NoArming::Itself));
            continue;
        }
        if !ids.contains(&names) {
            decided.insert(request.id, Err(NoArming::NoSuchBreakpoint));
            continue;
        }

        // walk the chain back. a cycle is every link waiting for one behind it,
        // so none of them is ever armed and every one of them is refused —
        // reporting only the breakpoint that closed the loop would leave the
        // others looking like they were merely waiting
        let mut through = vec![request.id];
        let mut seen: BTreeSet<u32> = BTreeSet::from([request.id]);
        let mut at = names;
        let cycle = loop {
            through.push(at);
            if !seen.insert(at) {
                break true;
            }
            match after.get(&at) {
                Some(next) => at = *next,
                None => break false,
            }
        };
        decided.insert(
            request.id,
            if cycle {
                Err(NoArming::Cycle { through })
            } else if fired.contains(&names) {
                Ok(None)
            } else {
                Ok(Some(names))
            },
        );
    }
    decided
}

/// remember that these breakpoints acted, and say whether that arms anything
///
/// called from the event path, so it takes the lock for as little as it can and
/// decides nothing about the interpreter. re-arming is the caller's, because
/// doing it here would be doing it under this lock
pub(crate) fn acted(ids: &[u32]) -> bool {
    if ids.is_empty() {
        return false;
    }
    let mut state = write();
    // every id inserted, and **then** the verdict. `any` short-circuits, so the
    // first id that was new would leave the rest unrecorded — and an act nobody
    // wrote down is one nothing ever waits on again
    let inserted: Vec<bool> = ids.iter().map(|id| state.fired.insert(*id)).collect();
    let fresh = inserted.into_iter().any(|fresh| fresh);
    if !fresh {
        return false;
    }
    // something acted for the first time. whether anything was **waiting** for
    // it is the question worth answering, because re-resolving the whole set is
    // not free and a breakpoint nothing waits for must not pay for it
    state.pending.iter().any(|pending| {
        pending
            .request
            .after
            .is_some_and(|after| ids.contains(&after))
    })
}

/// the file's code, with what the census could not see of it compiled again
///
/// a file whose module ran before bpd attached is seen whole by compiling
/// it again, and only for a file the census covered: that is what makes code
/// of it that nothing holds code nothing can run — see `code::take_census`
fn whole(
    python: Python<'_>,
    request: &SourceBreakpoint,
    identity: &FileId,
    units: Vec<code::Unit>,
) -> PyResult<Result<Vec<code::Unit>, Unbound>> {
    if code::whole_file_seen(identity) || !code::in_census(identity) {
        return Ok(Ok(units));
    }
    let file = request.file.clone();
    Ok(match code::recompiled(python, identity, units)? {
        code::Recompiled::Whole(units) => Ok(units),
        code::Recompiled::Changed {
            qualname,
            first_line,
        } => Err(Unbound::ChangedSinceLoaded {
            file,
            function: qualname,
            first_line,
        }),
        code::Recompiled::Unreadable(reason) => Err(Unbound::NotReadable { file, reason }),
    })
}

/// bind a breakpoint in a file the interpreter has compiled nothing from
///
/// a template declares no attribute of a class, whichever line of it, so one
/// that asks for an attribute is refused where a line would have bound
fn in_a_template(
    request: &SourceBreakpoint,
    identity: &FileId,
    plan: &Arc<Plan>,
    in_templates: &mut BTreeMap<(FileId, u32), Vec<Arc<Plan>>>,
) -> Binding {
    if request.access.is_none() {
        return templates::resolve(request, identity, plan, in_templates);
    }
    match templates::resolve(request, identity, plan, &mut BTreeMap::new()) {
        Binding::BoundInTemplate { .. }
        | Binding::Unbound {
            reason: Unbound::NoRenderedNode { .. },
        } => Binding::Unbound {
            reason: attributes::nothing(&request.file, request.line),
        },
        other => other,
    }
}

fn resolve(
    python: Python<'_>,
    request: &SourceBreakpoint,
    identity: Result<&FileId, &String>,
    plan: &Result<Arc<Plan>, Unbound>,
    armed: &mut BTreeMap<usize, Armed>,
    in_templates: &mut BTreeMap<(FileId, u32), Vec<Arc<Plan>>>,
    on_attributes: &mut Vec<attributes::Target>,
) -> PyResult<Binding> {
    // before the file, because an expression that does not compile makes the
    // breakpoint impossible wherever the file turns out to be, and that answer
    // does not change when a module is imported later
    let plan = match plan {
        Ok(plan) => plan,
        Err(reason) => {
            return Ok(Binding::Unbound {
                reason: reason.clone(),
            });
        }
    };

    let identity = match identity {
        Ok(identity) => identity,
        Err(reason) => {
            let loaded_under_that_name = request.file.to_str().is_some_and(code::loaded_under);
            return Ok(Binding::Unbound {
                reason: Unbound::Unresolvable {
                    file: request.file.clone(),
                    reason: reason.clone(),
                    loaded_under_that_name,
                },
            });
        }
    };

    // a `.by` whose module ran as the generated python behind it, because
    // python's own loader imported that python — a tree `by build` lays out,
    // started through its `_by_launch.py` — has no code named after it. its
    // breakpoint is a line of the generated python, through the table, and is
    // reported as the `.by` line that line came from
    let units = code::units_for(python, identity)?;
    if units.is_empty()
        && let Some(bound) =
            through_the_generated_python(python, request, plan, armed, on_attributes)?
    {
        return Ok(bound);
    }
    let units = match whole(python, request, identity, units)? {
        Ok(units) => units,
        Err(reason) => return Ok(Binding::Unbound { reason }),
    };

    // a partial view of a file answers every question about it wrongly and
    // plausibly, so nothing is answered from one
    if !code::whole_file_seen(identity) && !code::in_census(identity) {
        if !units.is_empty() {
            return Ok(Binding::Unbound {
                reason: Unbound::PartiallyLoaded {
                    file: request.file.clone(),
                },
            });
        }
        // the interpreter has compiled nothing from this file. the other thing
        // it could be is a django template, and that is a binding of its own
        // rather than a guess: a template is only bindable once django has
        // parsed it, and bpd has seen it do so
        return Ok(in_a_template(request, identity, plan, in_templates));
    }

    if let Some(access) = request.access {
        let asked = attributes::Asked {
            file: &request.file,
            line: request.line,
            access,
            plan,
            files: std::iter::once(identity.clone())
                .chain(crate::sources::generated_identity(&request.file))
                .collect(),
        };
        return attributes::declare(
            python,
            &asked,
            &units,
            |line| line == request.line,
            on_attributes,
        );
    }

    let executable: BTreeSet<u32> = units
        .iter()
        .flat_map(|unit| unit.lines.keys())
        .copied()
        .collect();
    let Some(&line) = executable.range(request.line..).next() else {
        return Ok(Binding::Unbound {
            reason: Unbound::NoExecutableLine {
                file: request.file.clone(),
                requested: request.line,
                last_executable: executable.last().copied(),
            },
        });
    };

    if let Some(refused) = crossing(python, request, line, &executable, &units)? {
        return Ok(Binding::Unbound { reason: refused });
    }

    // the line is real and the whole file says where it is, and the only code
    // that holds it ran before bpd attached
    if !units
        .iter()
        .any(|unit| unit.live && unit.lines.contains_key(&line))
    {
        return Ok(Binding::Unbound {
            reason: Unbound::RanBeforeAttach {
                file: request.file.clone(),
                line,
            },
        });
    }

    let sites = arm_sites(python, units, line, plan, armed, &request.file);
    Ok(Binding::Bound {
        line,
        sites,
        evaluation: plan.evaluation(),
    })
}

/// arm `plan` on `line` of every unit that holds it, and say where: the sites a
/// binding reports, in a stable order
fn arm_sites(
    python: Python<'_>,
    units: Vec<code::Unit>,
    line: u32,
    plan: &Arc<Plan>,
    armed: &mut BTreeMap<usize, Armed>,
    file: &std::path::Path,
) -> Vec<Site> {
    let mut sites = Vec::new();
    for unit in units {
        let Some(&offset) = unit.lines.get(&line) else {
            continue;
        };
        // code bpd compiled to see the file whole, which nothing runs
        if !unit.live {
            continue;
        }
        sites.push(Site {
            qualname: unit.qualname.clone(),
            first_line: unit.first_line,
            offset,
        });

        let entry = armed
            .entry(unit.code.as_ptr() as usize)
            .or_insert_with(|| Armed {
                code: unit.code.clone_ref(python),
                starts_on: unit.starts_on,
                lines: BTreeMap::new(),
            });
        let plans = entry.lines.entry(line).or_default();
        plans.push(Arc::clone(plan));
        plans.sort_unstable_by_key(|plan| plan.id);
    }

    assert!(
        !sites.is_empty(),
        "line {line} was taken from the union of the line tables of the code \
         objects in `{}`, and the caller refused it unless a live one holds it",
        file.display()
    );
    sites.sort_by(|left, right| {
        (left.first_line, &left.qualname, left.offset).cmp(&(
            right.first_line,
            &right.qualname,
            right.offset,
        ))
    });
    sites
}

/// the binding of a `.by` breakpoint in the generated python behind it, when that
/// python is what the interpreter compiled and nothing is named after the `.by`
///
/// asked only of a file the interpreter has compiled nothing under: `by run`'s
/// runner compiles each module as its `.by`, and that is bound as any file is.
/// `None` when the file is not a `.by` of the installed tables, or the
/// interpreter has not compiled the whole of the generated python yet. the rule a line moves
/// by is the `.by`'s: the line asked for, or the next one the transpiler
/// generated anything for, then its first generated line, then the next
/// executable generated line that a `.by` line is behind — a line the
/// transpiler wrote on its own is never one a breakpoint lands on — and the
/// answer is the `.by` line that one came from
fn through_the_generated_python(
    python: Python<'_>,
    request: &SourceBreakpoint,
    plan: &Arc<Plan>,
    armed: &mut BTreeMap<usize, Armed>,
    on_attributes: &mut Vec<attributes::Target>,
) -> PyResult<Option<Binding>> {
    let Some(file) = request.file.to_str() else {
        return Ok(None);
    };
    let Some(table) = crate::sources::staged_as(file) else {
        return Ok(None);
    };
    let Ok(generated) = files::identify(&table.generated) else {
        return Ok(None);
    };
    if !code::whole_file_seen(&generated) {
        return Ok(None);
    }
    let units = code::units_for(python, &generated)?;

    // the table's lines are only true of the `.by` it was transpiled from
    if let Err(reason) = table.source_unchanged() {
        return Ok(Some(Binding::Unbound {
            reason: Unbound::Unmappable { reason },
        }));
    }
    if let Some(access) = request.access {
        let asked = attributes::Asked {
            file: &request.file,
            line: request.line,
            access,
            plan,
            files: std::iter::once(generated)
                .chain(files::identify(&request.file))
                .collect(),
        };
        return attributes::declare(
            python,
            &asked,
            &units,
            |line| table.to_source(line).is_ok_and(|by| by == request.line),
            on_attributes,
        )
        .map(Some);
    }
    let target = match table.to_generated(request.line) {
        Ok(target) => target,
        Err(reason) => {
            return Ok(Some(Binding::Unbound {
                reason: Unbound::Unmappable { reason },
            }));
        }
    };
    let executable: BTreeSet<u32> = units
        .iter()
        .flat_map(|unit| unit.lines.keys())
        .copied()
        .collect();
    let landing = executable
        .range(target..)
        .find_map(|&at| table.to_source(at).ok().map(|by| (at, by)));
    let Some((line, by_line)) = landing else {
        return Ok(Some(Binding::Unbound {
            reason: Unbound::NoExecutableLine {
                file: request.file.clone(),
                requested: request.line,
                last_executable: executable
                    .iter()
                    .rev()
                    .find_map(|&at| table.to_source(at).ok()),
            },
        }));
    };

    let in_generated = SourceBreakpoint {
        file: table.generated.clone(),
        line: target,
        ..request.clone()
    };
    if let Some(refused) = crossing(python, &in_generated, line, &executable, &units)? {
        let refused = match refused {
            Unbound::CrossesADefinition {
                definition, into, ..
            } => Unbound::CrossesADefinition {
                file: request.file.clone(),
                requested: request.line,
                next: by_line,
                definition,
                into,
            },
            other => other,
        };
        return Ok(Some(Binding::Unbound { reason: refused }));
    }

    let sites = arm_sites(python, units, line, plan, armed, &table.generated);
    Ok(Some(Binding::Bound {
        line: by_line,
        sites,
        evaluation: plan.evaluation(),
    }))
}

/// the refusal a move from the asked-for line to `line` earns, when it crosses a
/// definition's edge
///
/// a move goes no further than the definitions the asked-for line is in. every
/// unit of the file is a definition — the module, a class body, a function, a
/// lambda — and its lines are its block, see [`blocks`]. one that holds exactly
/// one of the two lines is an edge the move would cross — unless every line its
/// code runs on is also run by a unit that holds the asked-for line. that is a
/// lambda or a generator expression inside a statement, and cpython 3.14's
/// `__annotate__` on a `def` line: what runs there runs in the code around it
/// too, at the same time, so it is no edge
///
/// the widest edge is the one named, because the definition a person means is
/// the outermost one the move leaves or enters
fn crossing(
    python: Python<'_>,
    request: &SourceBreakpoint,
    line: u32,
    executable: &BTreeSet<u32>,
    units: &[code::Unit],
) -> PyResult<Option<Unbound>> {
    if line == request.line {
        return Ok(None);
    }
    let blocks = blocks(python, request.line, line, executable, units)?;
    let holds = |unit: usize, at: u32| {
        blocks[unit].is_some_and(|(first, last)| (first..=last).contains(&at))
    };
    let around: Vec<usize> = (0..units.len())
        .filter(|&unit| holds(unit, request.line))
        .collect();
    let inline = |unit: usize| {
        units[unit].lines.keys().filter(|&&at| at != 0).all(|at| {
            around
                .iter()
                .any(|&other| other != unit && units[other].lines.contains_key(at))
        })
    };
    let edge = (0..units.len())
        .filter(|&unit| !inline(unit))
        .filter_map(|unit| {
            let (first, last) = blocks[unit]?;
            (holds(unit, request.line) != holds(unit, line)).then(|| {
                (
                    last.saturating_sub(first),
                    units[unit].qualname.clone(),
                    holds(unit, line),
                )
            })
        })
        .max_by_key(|(width, ..)| *width);
    Ok(
        edge.map(|(_, definition, into)| Unbound::CrossesADefinition {
            file: request.file.clone(),
            requested: request.line,
            next: line,
            definition,
            into,
        }),
    )
}

/// the lines each unit holds, from its first to the last line of its block, or
/// `None` for a unit its code puts on no line
///
/// a block runs past the last line its own code runs on in two ways. a
/// definition nested in it is part of it: a class body's code ends at its last
/// method's `def`, and that method's body is the class's too. and the lines
/// after the last statement that its **indentation** still holds are its own —
/// see [`indented_to`]. measured before this: a breakpoint on a comment
/// indented under a function, after its last statement, moved to the module's
/// next statement and stopped there, in `<module>`, at import — the move across
/// an edge this exists to refuse, made because the comment was past the last
/// line the function's code runs on
///
/// indentation is read only from text proved to be what the interpreter
/// compiled, the way a frame's source is shown, and only for a block that ended
/// above `requested` with nothing run in between, which is the only one it can
/// change the answer for. a file that no longer proves — edited since it was
/// imported — has its blocks end where its code does
fn blocks(
    python: Python<'_>,
    requested: u32,
    next: u32,
    executable: &BTreeSet<u32>,
    units: &[code::Unit],
) -> PyResult<Vec<Option<(u32, u32)>>> {
    let own: Vec<Option<(u32, u32)>> = units
        .iter()
        .map(|unit| {
            let last = unit.lines.keys().copied().filter(|&at| at != 0).max()?;
            Some((unit.first_line, last))
        })
        .collect();
    let mut by_first: Vec<(u32, u32)> = own.iter().flatten().copied().collect();
    by_first.sort_unstable();
    // a definition nested in another begins on a later line the outer one
    // runs, so walking by first line, everything that begins after it and
    // before the reach so far is inside it. one that begins on the **same**
    // line is not: the module begins on line 1 with a `def` written there, and
    // a lambda in a decorator or a default begins on the `def`'s first line
    let reach = |(first, last): (u32, u32)| {
        let from = by_first.partition_point(|&(other, _)| other <= first);
        let mut reach = last;
        for &(other_first, other_last) in &by_first[from..] {
            if other_first > reach {
                break;
            }
            reach = reach.max(other_last);
        }
        reach
    };

    let mut blocks = Vec::with_capacity(units.len());
    for (unit, own) in units.iter().zip(own) {
        let Some((first, last)) = own else {
            blocks.push(None);
            continue;
        };
        let reach = reach((first, last));
        let indented = reach < requested && executable.range(reach + 1..requested).next().is_none();
        let end = if indented {
            match crate::source::numbered(python, unit.code.bind(python))? {
                Ok(text) => indented_to(&crate::source::split(&text), first, reach, next),
                Err(_unproved) => reach,
            }
        } else {
            reach
        };
        blocks.push(Some((first, end)));
    }
    Ok(blocks)
}

/// the last line a block's indentation holds, given the last line its code
/// reaches and the next line any code runs on
///
/// what lies between is lines no code runs on: blank lines, comments, a bare
/// string. one indented deeper than the block's first line — its `def`, its
/// `class` or its first decorator — is inside the block, the way python's own
/// grammar would put a statement written there, and the block ends at the last
/// such line before one that is not. a blank line says nothing about where it
/// belongs, so it is the block's only between two lines that are
///
/// only a `def`, a `class` or a decorator opens a block. a lambda or a
/// generator expression is an expression, and a line indented under the one it
/// starts on is a line of the statement around it
fn indented_to(lines: &[&[u8]], first: u32, reach: u32, next: u32) -> u32 {
    let text = |at: u32| {
        at.checked_sub(1)
            .and_then(|index| lines.get(usize::try_from(index).ok()?))
            .copied()
    };
    let Some(header) = text(first) else {
        return reach;
    };
    if !opens_a_block(header) {
        return reach;
    }
    let depth = indentation(header);
    let mut end = reach;
    for at in reach + 1..next {
        let Some(text) = text(at) else {
            break;
        };
        if text.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        if indentation(text) <= depth {
            break;
        }
        end = at;
    }
    end
}

/// whether a line starts a `def`, an `async def`, a `class` or a decorator
fn opens_a_block(line: &[u8]) -> bool {
    // the first line of a file may begin with the mark cpython's tokenizer
    // skips, and it is still the line the `def` is on
    let line = line.strip_prefix(b"\xef\xbb\xbf").unwrap_or(line);
    let line = line.trim_ascii_start();
    if line.starts_with(b"@") {
        return true;
    }
    let word = line
        .iter()
        .position(|byte| !(byte.is_ascii_alphanumeric() || *byte == b'_'))
        .map_or(line, |end| &line[..end]);
    matches!(word, b"def" | b"class" | b"async")
}

/// a line's indentation in columns, counted the way cpython's tokenizer counts
/// it: a tab moves to the next multiple of eight and a form feed starts over
fn indentation(line: &[u8]) -> usize {
    let mut column = 0;
    for byte in line {
        match byte {
            b' ' => column += 1,
            b'\t' => column = (column / 8 + 1) * 8,
            b'\x0c' => column = 0,
            _ => break,
        }
    }
    column
}

/// make the interpreter's instrumentation match the new `armed` set
///
/// every code object goes through [`crate::session::refresh_code`], which is
/// the one place that decides a code object's whole local mask. assigning
/// `LINE` here directly would disarm a step being made in the same code
/// object, because `set_local_events` is a whole-set assignment
fn arm(python: Python<'_>, previous: &BTreeMap<usize, Armed>) -> PyResult<()> {
    let stale: Vec<Py<PyAny>> = {
        let state = read();
        previous
            .iter()
            .filter(|(address, _)| !state.armed.contains_key(*address))
            .map(|(_, armed)| armed.code.clone_ref(python))
            .collect()
    };
    let live: Vec<Py<PyAny>> = read()
        .armed
        .values()
        .map(|armed| armed.code.clone_ref(python))
        .collect();

    // the django hooks are code objects of django's rather than of the
    // program's, and they are refreshed alongside so that a template breakpoint
    // arms them and the last one going away disarms them again
    let hooks = templates::hook_codes(python);

    for code in stale.iter().chain(&live).chain(&hooks) {
        session::refresh_code(python, code.bind(python))?;
    }

    // a line that has already run returned `DISABLE` and would never be
    // reported again. a breakpoint that lands on one has to undo that, and PEP
    // 669 has no per-location undo
    events::restart(python)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(text: &str) -> Vec<&[u8]> {
        text.lines().map(str::as_bytes).collect()
    }

    #[test]
    fn a_comment_indented_under_a_def_after_its_last_statement_is_in_its_block() {
        let text = lines("def f():\n    x = 1\n    # comment\ny = 2\n");
        assert_eq!(indented_to(&text, 1, 2, 4), 3);
    }

    #[test]
    fn a_comment_at_the_definitions_own_depth_is_not_in_its_block() {
        let text = lines("def f():\n    x = 1\n# module\ny = 2\n");
        assert_eq!(indented_to(&text, 1, 2, 4), 2);
        // a nested def's block ends where its parent's depth comes back
        let nested =
            lines("def outer():\n    def inner():\n        x = 1\n    # outer's\n    y = 2\n");
        assert_eq!(indented_to(&nested, 2, 3, 5), 3);
        let deeper =
            lines("def outer():\n    def inner():\n        x = 1\n        # inner's\n    y = 2\n");
        assert_eq!(indented_to(&deeper, 2, 3, 5), 4);
    }

    #[test]
    fn a_blank_line_is_in_a_block_only_between_two_lines_that_are() {
        let text = lines("def f():\n    x = 1\n\n    # comment\n\n\ny = 2\n");
        assert_eq!(indented_to(&text, 1, 2, 7), 4);
        let trailing = lines("def f():\n    x = 1\n\n\ny = 2\n");
        assert_eq!(indented_to(&trailing, 1, 2, 5), 2);
    }

    #[test]
    fn a_shallower_line_ends_the_block_even_with_a_deeper_one_after_it() {
        let text = lines("def f():\n    x = 1\n# module\n    # stray\ny = 2\n");
        assert_eq!(indented_to(&text, 1, 2, 5), 2);
    }

    #[test]
    fn a_decorator_or_a_class_opens_a_block_and_a_lambda_does_not() {
        let decorated = lines("@wraps\ndef f():\n    x = 1\n    # comment\ny = 2\n");
        assert_eq!(indented_to(&decorated, 1, 3, 5), 4);
        let class = lines("class C:\n    def m(self):\n        pass\n    # comment\nx = 1\n");
        assert_eq!(indented_to(&class, 1, 3, 5), 4);
        let asynchronous = lines("async def f():\n    x = 1\n    # comment\ny = 2\n");
        assert_eq!(indented_to(&asynchronous, 1, 2, 4), 3);
        let lambda = lines("total = map(lambda y:\n    y + 1,\n    # comment\n    ys)\n");
        assert_eq!(indented_to(&lambda, 1, 2, 4), 2);
        assert!(opens_a_block(b"\xef\xbb\xbfdef f():"));
        assert!(!opens_a_block(b"definitely = 1"));
        assert!(!opens_a_block(b"classes = []"));
    }

    #[test]
    fn indentation_is_counted_the_way_the_tokenizer_counts_it() {
        assert_eq!(indentation(b"x"), 0);
        assert_eq!(indentation(b"    x"), 4);
        assert_eq!(indentation(b"\tx"), 8);
        assert_eq!(indentation(b"  \tx"), 8);
        assert_eq!(indentation(b"\t  x"), 10);
        assert_eq!(indentation(b"    \x0cx"), 0);
    }
}
