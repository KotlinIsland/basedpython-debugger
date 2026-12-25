//! the stopped thread's stack, its scopes, and what can be done to them
//!
//! a frame is materialised **only** at a stop. deciding whether to stop needs a
//! code object's address and a line number and nothing else, which is what
//! makes an uninteresting event cheap — see [`crate::events::current_frame`]
//!
//! ## no frame of bpd's is ever in a stack
//!
//! the agent is native, so the interpreter pushes no python frame to call it
//! and none of the callbacks appear anywhere. there is exactly one python frame
//! that belongs to `bpd`: the `-c` bootstrap the interpreter was entered
//! through, which is the outermost frame of the process and the parent of the
//! program's own module frame. it is remembered when the agent arms itself and
//! the walk stops **at** it, so it is never reported and neither is anything
//! above it
//!
//! ## the scopes are not one namespace
//!
//! `f_locals` merges a frame's locals, the cells a nested function captures
//! from it, and the free variables it captures from an enclosing frame, into
//! one mapping. that mapping is the right thing to *evaluate* against, because
//! it is what `LOAD_NAME` would see — and it is the wrong thing to *report*,
//! because it cannot distinguish a captured variable from a global of the same
//! name. so the names come from the code object, one scope at a time, and the
//! values come from the frame
//!
//! ## what a stop claims about the other threads
//!
//! a stop holds one thread, and every other thread in the process goes on
//! running unless the world has been stopped explicitly. so the held thread's
//! **stack** is a snapshot either way — it is inside a monitoring callback and
//! cannot return, so its frames cannot go away underneath the walk — and
//! everything the frames point *at* is a sample. every answer here carries the
//! mode it was taken in for exactly that reason
//!
//! there is still no request here that walks a thread bpd is not holding: its
//! frames are moving, and a stack read off one would be a description of a
//! moment that has already gone. where a running thread is, stated as the
//! sample it is, is [`crate::threads`]

use std::sync::{Arc, OnceLock};

use bpd_core::{
    Again, Blocked, ContextLayer, Detail, Entry, Evaluated, Frame, FrameId, FrameKind, Holding,
    Holds, Jump, Jumped, Omitted, Refusal, Restarted, Restarting, Retrying, Scope, Selection,
    Suspendable, Unrestartable, Where,
};
use bpd_protocol::message::FromAgent;
use pyo3::exceptions::PyKeyError;
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyList, PyString};

use crate::conditions::{self, capture};
use crate::facts::Prover;
use crate::values::Reader;
use crate::{
    bytecode, events, handled, held, inplace, interpframe, linetable, sources, storage, templates,
    unwinds, world,
};

/// `CO_OPTIMIZED` — the frame keeps its locals in slots the compiler assigned
///
/// true of every function and false of a module or a class body, whose locals
/// are an ordinary namespace mapping. the two are read differently and a
/// debugger that treated them alike would report one of them wrongly
const CO_OPTIMIZED: u32 = 0x1;

/// `CO_GENERATOR`, `CO_COROUTINE`, `CO_ASYNC_GENERATOR` — the three flags for a
/// frame its driver sends into rather than one that is called
///
/// what makes them one group here is the first instruction of the code object:
/// for all three it is the `RESUME` that `send`, `throw` and `await` enter at,
/// rather than the top of the body. restarting such a frame moves to that
/// instruction and ends the frame — see [`Unrestartable::Suspendable`]
const CO_GENERATOR: u32 = 0x20;
const CO_COROUTINE: u32 = 0x80;
const CO_ASYNC_GENERATOR: u32 = 0x200;

/// the frame the agent entered the program from
///
/// held for the life of the process, which costs nothing: it is the outermost
/// frame of the process and is alive for exactly that long anyway
static BOOTSTRAP: OnceLock<Py<PyAny>> = OnceLock::new();

/// the filenames cpython gives the import machinery's own frames
///
/// the import system is frozen into the interpreter and its code objects carry
/// these names. matching on them is how the one lock cpython makes knowable is
/// found — there is no api that says "this thread is importing" — and
/// `the_import_machinery_runs_in_frames_named_after_itself` pins the names in a
/// bare interpreter so a rename in cpython fails a test rather than silently
/// turning the detection off
const IMPORT_MACHINERY: [&str; 2] = [
    "<frozen importlib._bootstrap>",
    "<frozen importlib._bootstrap_external>",
];

/// the import machinery's own frame that knows which module is being imported
const IMPORTING: &str = "_find_and_load";

/// remember the frame the agent was entered from, so no stack ever reports it
///
/// called from `main`, where `sys._getframe()` is the bootstrap's own frame:
/// the agent's entry point is a native function and the interpreter pushes no
/// frame to call one
pub(crate) fn remember_bootstrap(python: Python<'_>) -> PyResult<()> {
    let frame = events::current_frame(python)?;
    BOOTSTRAP
        .set(frame.unbind())
        .map_err(|_| pyo3::exceptions::PyRuntimeError::new_err("the agent was entered twice"))
}

/// one entry of a stack, which is not always a frame the interpreter has
///
/// a django template is not compiled to python, so the only way a template line
/// can appear in a stack at all is for bpd to synthesise an entry for it. the
/// synthesis is not a guess: every `Node.render_annotated` frame in the walk is
/// one template frame, over the node that frame was handed, so
/// `{% include %}` and `{% extends %}` come out as the nested chain they really
/// are
///
/// what must never happen is one being answered as the other, which is why the
/// two are different shapes here and a different [`bpd_core::FrameKind`] in the
/// answer
#[derive(Debug)]
pub(crate) enum Slot<'py> {
    /// a frame the interpreter really has
    Python(Bound<'py, PyAny>),

    /// a django template frame, synthesised over the frame rendering it
    Template {
        /// the node being rendered
        node: Bound<'py, PyAny>,
        /// the `Context` it is being rendered against
        context: Bound<'py, PyAny>,
        /// how far down the stack the `Node.render_annotated` frame is
        python: u32,
        /// the template the node was parsed from
        file: String,
        /// the line of it the node was parsed from
        line: u32,
    },
}

/// one stop, and everything that can be asked about it
///
/// the frames are walked the first time something asks for one and dropped when
/// the stop ends, so a frame id can only name a frame that is still there
pub(crate) struct Stopped<'py> {
    python: Python<'py>,
    stop: u64,
    walked: Option<Vec<Slot<'py>>>,
    /// the event the thread is held in, which is what cpython decides a move by
    held: held::Inside,
}

/// begin a stop against the number it was registered under
///
/// read from inside the callback that is holding the thread, so it is the
/// event this stop is in rather than one a later stop will be
pub(crate) fn begin(python: Python<'_>, stop: u64) -> Stopped<'_> {
    Stopped {
        python,
        stop,
        walked: None,
        held: held::now(python),
    }
}

/// a code object's `co_filename`, as text
///
/// a `co_filename` is a `str`, and one decoded from a path that is not utf-8
/// holds lone surrogates — `surrogateescape` puts them there — which neither
/// utf-8 nor json can carry. such a name is written the way cpython's own
/// traceback writes it to a stream that cannot hold it, with
/// `backslashreplace`: `caf\udce9.py`. reading it as utf-8 failed, and that
/// failure, raised out of a callback or the audit hook, was the program's
/// `exec` or `open` failing because bpd could not spell a file name
///
/// `str.encode` unbound, rather than the method on the value: a `str`
/// subclass is free to make `encode` its own code
pub(crate) fn filename(code: &Bound<'_, PyAny>) -> PyResult<String> {
    let name = code.getattr("co_filename")?;
    let name = name.cast::<PyString>()?;
    if let Ok(text) = name.to_str() {
        return Ok(text.to_string());
    }
    let python = name.py();
    let encoded = python.get_type::<PyString>().getattr("encode")?.call1((
        name,
        "utf-8",
        "backslashreplace",
    ))?;
    let bytes = encoded.cast::<pyo3::types::PyBytes>()?.as_bytes().to_vec();
    Ok(String::from_utf8(bytes)
        .expect("`backslashreplace` writes what utf-8 cannot hold as ascii escapes"))
}

/// the innermost python frame of this thread, or `None` when it has none
///
/// read through `PyEval_GetFrame` rather than `sys._getframe`, which raises an
/// audit event of its own — from inside the audit hook, one more for the hook
/// to decide — and which raises `ValueError` on a thread with no frame rather
/// than saying so: a thread started on a builtin, held at a catch, has none
pub(crate) fn innermost(python: Python<'_>) -> Option<Bound<'_, PyAny>> {
    // SAFETY: called with the GIL held, on the thread whose frame it is. the
    // frame is a borrowed reference owned by the thread's frame chain, which
    // outlives this call, and `from_borrowed_ptr_or_opt` takes a reference of
    // its own. null — no python frame — is the `None`
    #[expect(
        unsafe_code,
        reason = "reading the frame without raising `sys._getframe` is a raw call"
    )]
    unsafe {
        Bound::from_borrowed_ptr_or_opt(python, pyo3::ffi::PyEval_GetFrame().cast())
    }
}

/// whether a frame is the one the agent entered the program from
/// the code object of the `-c` command the interpreter was entered through
///
/// the one thing about the bootstrap that outlives its frame: cpython keeps the
/// source of a `-c` command in `linecache`, keyed on the code object, and
/// [`crate::run`] takes that entry out so the program never sees bpd's line
pub(crate) fn bootstrap_code(python: Python<'_>) -> PyResult<Bound<'_, PyAny>> {
    let frame = BOOTSTRAP.get().unwrap_or_else(|| {
        unreachable!("the bootstrap frame is remembered before the program is entered")
    });
    frame.bind(python).getattr("f_code")
}

pub(crate) fn is_bootstrap(frame: &Bound<'_, PyAny>) -> bool {
    BOOTSTRAP
        .get()
        .is_some_and(|entry| frame.is(entry.bind(frame.py())))
}

/// the code of the launcher the program was entered through, when it was
///
/// a launcher is a script that runs the program being debugged as `__main__`:
/// `by run`'s `_by_runner.py`, started as `<python> _by_runner.py <module>`, is
/// one. its frames are how the program was started rather than part of it, so
/// they are treated the way the bootstrap is
///
/// `runpy`'s under `-m` are deliberately **not** one of these, and the
/// difference is what a bare run shows: a bare `python -m` traceback holds
/// runpy's two frames, and bpd's `-m` matches it. a bare `by run` traceback
/// holds nothing of the runner's — its excepthook takes them out — so a stack
/// that showed them would be one no run without bpd ever shows
///
/// **known by identity, never by name.** bpd compiles the launcher itself, so
/// the code object it runs is in hand, and every function the launcher defines
/// is a code object nested in that one. a frame is the launcher's when the code
/// it runs is one of those objects, which is the exact answer: a file name would
/// be a guess about which code is whose, and wrong for a program with a file of
/// the same name
static LAUNCHER: OnceLock<CodeTree> = OnceLock::new();

/// a code object bpd compiled, and every code object nested in it, known by
/// identity
pub(crate) struct CodeTree {
    /// the outermost code, which keeps every nested code object alive and so
    /// keeps the addresses below meaning what they meant
    _code: Py<PyAny>,
    /// the address of every code object in the tree
    codes: std::collections::BTreeSet<usize>,
}

impl CodeTree {
    /// `code` and every code object in its `co_consts`, recursively
    pub(crate) fn of(code: &Bound<'_, PyAny>) -> PyResult<Self> {
        let kind = code.get_type();
        let mut codes = std::collections::BTreeSet::new();
        let mut pending = vec![code.clone()];
        while let Some(one) = pending.pop() {
            if !codes.insert(one.as_ptr() as usize) {
                continue;
            }
            for constant in one.getattr("co_consts")?.try_iter()? {
                let constant = constant?;
                if constant.get_type().is(&kind) {
                    pending.push(constant);
                }
            }
        }
        Ok(Self {
            _code: code.clone().unbind(),
            codes,
        })
    }

    /// whether this code object is one of the tree's
    pub(crate) fn holds(&self, code: &Bound<'_, PyAny>) -> bool {
        self.codes.contains(&(code.as_ptr() as usize))
    }
}

/// remember the launcher's code, so its frames are never reported as the
/// program's
///
/// called once, with the code object the script compiled to, before it runs
pub(crate) fn remember_launcher(code: &Bound<'_, PyAny>) -> PyResult<()> {
    LAUNCHER.set(CodeTree::of(code)?).map_err(|_| {
        pyo3::exceptions::PyRuntimeError::new_err("the program was entered through two launchers")
    })
}

/// whether this code object is the launcher's
pub(crate) fn is_launchers(code: &Bound<'_, PyAny>) -> bool {
    LAUNCHER.get().is_some_and(|launcher| launcher.holds(code))
}

/// the line a frame is on now, with `0` for none
///
/// `f_lineno` is `None` for an instruction the line table gives no line, and an
/// integer otherwise — and `0` is what a table that names a line nobody wrote
/// says, which `by run` does for every line the transpiler wrote on its own. both
/// are "no line", and both come back as `0`, which no source file has
pub(crate) fn line_now(frame: &Bound<'_, PyAny>) -> PyResult<u32> {
    let line = frame.getattr("f_lineno")?;
    if line.is_none() {
        return Ok(0);
    }
    line.extract()
}

/// whether the program was entered **from** this frame
///
/// the bootstrap, and — when the program was started through a launcher — the
/// launcher's frames below it, down to the one that runs the program. that is
/// the whole of the frames no stack reports and no step lands in: the frame
/// above the last of them is the program's outermost, which is where an
/// exception nothing in the program caught is reported
///
/// a launcher's frame anywhere else — the import hook `by run`'s runner
/// installs, called from inside the program — is not one of these. it is
/// reported where it is, because the program's frames are on both sides of it;
/// what keeps a step out of it is [`is_launchers`]
pub(crate) fn is_entry(frame: &Bound<'_, PyAny>) -> PyResult<bool> {
    let mut current = frame.clone();
    loop {
        if is_bootstrap(&current) {
            return Ok(true);
        }
        if !is_launchers(&current.getattr("f_code")?) {
            return Ok(false);
        }
        let back = current.getattr("f_back")?;
        if back.is_none() {
            // the launcher's code on a thread it started, which is not the chain
            // the program was entered through
            return Ok(false);
        }
        current = back;
    }
}

/// what the thread about to be held is holding that others can wait for
///
/// walked once, at the stop, because that is when it is true. it costs a walk
/// of a stack that is about to be walked anyway, and the stop is already a
/// round trip to the engine, so it is not on any path that has to be cheap
pub(crate) fn holding(python: Python<'_>) -> PyResult<Vec<Holding>> {
    let mut holding = Vec::new();
    let mut importing = None;
    let mut inside_import = false;

    for frame in walk(python)? {
        let code = frame.getattr("f_code")?;
        let file: String = filename(&code)?;
        if !IMPORT_MACHINERY.contains(&file.as_str()) {
            continue;
        }
        inside_import = true;

        // the outermost `_find_and_load` of the walk is the import the program
        // asked for, and the ones under it are its dependencies. the last one
        // seen wins because the walk is innermost first
        let qualname: String = code.getattr("co_qualname")?.extract()?;
        if qualname == IMPORTING {
            let named = frame.getattr("f_locals")?.get_item("name");
            if let Ok(name) = named {
                importing = name.extract::<String>().ok();
            }
        }
    }

    if inside_import {
        holding.push(Holding::ImportSystem { module: importing });
    }
    Ok(holding)
}

impl<'py> Stopped<'py> {
    /// the stack of the thread that stopped, nearest first
    fn frames(&mut self) -> PyResult<&[Slot<'py>]> {
        if self.walked.is_none() {
            self.walked = Some(stack_of(self.python)?);
        }
        Ok(self.walked.as_ref().expect("the branch above filled it in"))
    }

    /// the stack, or as much of it as was asked for
    pub(crate) fn stack(&mut self, top: Option<u32>) -> PyResult<FromAgent> {
        let stop = self.stop;
        let mut restartable = Restartable::new(Stand::of(&self.held));
        let frames = self.frames()?;
        let depth = frames.len();
        let wanted = top.map_or(depth, |top| depth.min(top as usize));

        let mut described = Vec::with_capacity(wanted);
        {
            // held across the analysis for the reason [`Stopped::restart_frame`]
            // holds it: the import of `dis` executes modules, and a breakpoint
            // reached inside one would be a stop whose stack is half debugger
            let _suppressed = conditions::suppress();
            for (index, slot) in frames.iter().take(wanted).enumerate() {
                let can = match slot {
                    Slot::Python(frame) => restartable.next(frame),
                    Slot::Template { .. } => false,
                };
                described.push(describe(
                    slot,
                    FrameId {
                        stop,
                        depth: u32::try_from(index)
                            .expect("a stack is not four billion frames deep"),
                    },
                    can,
                )?);
            }
        }
        let scheduled = crate::tasks::scheduled_by(self.python);
        Ok(FromAgent::Stack {
            frames: described,
            // asked once per stack rather than per frame: it is a property of
            // the task the thread is in, and every frame of this stack is in
            // the same one
            scheduled_by: scheduled.1,
            in_a_task: scheduled.0,
            scheduling_cut: scheduled.2,
            depth,
            mode: world::mode(),
        })
    }

    /// the frame an id names, or the refusal that says why there is none
    ///
    /// the stop half of the id is not checked here, because it is what decided
    /// this stop would be asked at all: a request is routed to the thread the
    /// id's stop is holding, and an id from a stop that has ended is refused
    /// before it ever reaches one
    fn slot(&mut self, id: FrameId) -> PyResult<Result<&Slot<'py>, Refusal>> {
        debug_assert_eq!(
            id.stop, self.stop,
            "a request reached the stop it was not addressed to"
        );
        let frames = self.frames()?;
        let depth = frames.len();
        match frames.get(id.depth as usize) {
            Some(slot) => Ok(Ok(slot)),
            None => Ok(Err(Refusal::NoSuchFrame { frame: id, depth })),
        }
    }

    /// the python frame an id names, refusing when the id names a template one
    ///
    /// a template frame is synthesised and the interpreter has no frame for it,
    /// so there is nothing to read a python scope off and nothing to evaluate
    /// python against. answering from the `Node.render_annotated` frame under
    /// it instead would be reading a variable from another scope entirely,
    /// which is the thing this project exists not to do
    fn frame(
        &mut self,
        id: FrameId,
        wanted: &'static str,
    ) -> PyResult<Result<Bound<'py, PyAny>, Refusal>> {
        Ok(match self.slot(id)? {
            Ok(Slot::Python(frame)) => Ok(frame.clone()),
            Ok(Slot::Template { python, .. }) => Err(Refusal::NotAPythonFrame {
                frame: id,
                wanted: wanted.to_string(),
                python: FrameId {
                    stop: id.stop,
                    depth: *python,
                },
            }),
            Err(reason) => Err(reason),
        })
    }

    /// the source around one frame's current line
    ///
    /// read here rather than in the engine because this is the filesystem the
    /// interpreter read the file from, and because it is the only place the
    /// **code object** is — which is what the file on disk has to be checked
    /// against before a line of it may be shown. see [`crate::source`]
    pub(crate) fn source(&mut self, id: FrameId, around: u32) -> PyResult<FromAgent> {
        let frame = match self.frame(id, "the source around a frame")? {
            Ok(frame) => frame,
            Err(reason) => return Ok(FromAgent::Refused { reason }),
        };
        Ok(FromAgent::Source {
            source: crate::source::around(self.python, &frame, around)?,
        })
    }

    /// the calls a frame's line is still to make — see [`crate::targets`]
    ///
    /// of the executing frame only: a step in goes into a call of its line,
    /// and a deeper frame is suspended in a call it has already made
    pub(crate) fn step_in_targets(&mut self, id: FrameId) -> PyResult<FromAgent> {
        let frame = match self.executing(id, "the calls a step in can choose between")? {
            Ok(frame) => frame,
            Err(Refusal::NotTheExecutingFrame {
                frame, executing, ..
            }) => {
                return Ok(FromAgent::Refused {
                    reason: Refusal::NotTheSteppedFrame { frame, executing },
                });
            }
            Err(reason) => return Ok(FromAgent::Refused { reason }),
        };
        Ok(match crate::targets::of(self.python, &frame)? {
            Ok(targets) => FromAgent::StepInTargets { targets },
            Err(why) => FromAgent::Refused {
                reason: Refusal::CallsUnnamed { frame: id, why },
            },
        })
    }

    /// whether a variable or an expression of a frame names a place a write
    /// can be watched at — see [`crate::places`]
    ///
    /// a template frame is refused for the reason an evaluation in one is
    /// answered by django: what its names mean is the template's resolution,
    /// which builds values rather than naming where they are stored
    pub(crate) fn data_breakpoint_info(
        &mut self,
        id: FrameId,
        target: bpd_core::Target,
    ) -> PyResult<FromAgent> {
        let frame = match self.frame(id, "what a data breakpoint could watch")? {
            Ok(frame) => frame,
            Err(reason) => return Ok(FromAgent::Refused { reason }),
        };
        Ok(FromAgent::DataBreakpointInfo(crate::places::place_of(
            self.python,
            &frame,
            target,
        )?))
    }

    /// what one scope of one frame holds
    ///
    /// read at the deepest whole level the byte budget allows, rather than at
    /// the level asked for until it runs out. the difference is not cosmetic:
    /// a namespace begins with `__builtins__`, so the first way spends the
    /// whole answer on one variable nobody asked about and reports the rest as
    /// missing. when the level is reduced the answer says so
    pub(crate) fn variables(
        &mut self,
        id: FrameId,
        scope: Scope,
        detail: Detail,
        selection: &Selection,
    ) -> PyResult<FromAgent> {
        let frame = match self.frame(id, "the variables of a scope")? {
            Ok(frame) => frame,
            Err(reason) => return Ok(FromAgent::Refused { reason }),
        };
        let place = Place::of(&frame)?;

        let asked = detail.depth;
        let mut used = asked;
        let mut read = self.scope(
            &place,
            scope,
            Detail {
                depth: used,
                ..detail
            },
            selection,
        )?;
        while read.exhausted && used > 0 {
            used -= 1;
            read = self.scope(
                &place,
                scope,
                Detail {
                    depth: used,
                    ..detail
                },
                selection,
            )?;
        }

        let mut omitted = read.omitted;
        if used < asked {
            omitted.push(Omitted::Shallower { asked, used });
        }
        if read.exhausted {
            omitted.push(Omitted::Budget {
                limit: detail.budget,
            });
        }

        Ok(FromAgent::Variables {
            frame: id,
            scope,
            entries: read.entries,
            unbound: read.unbound,
            unreadable: read.unreadable,
            omitted,
            mode: world::mode(),
        })
    }

    /// what is provable about some of a frame's names, and for how long
    ///
    /// the names are resolved the way python resolves them — the first scope of
    /// the frame that holds one wins, in the order the compiler would search —
    /// rather than out of the merged `f_locals`, for the reason the scopes are
    /// reported separately at all
    ///
    /// every name asked about comes back in exactly one of the two lists. a
    /// name that produced no facts and no reason would be indistinguishable
    /// from one bound to something uninteresting
    pub(crate) fn facts(
        &mut self,
        id: FrameId,
        names: Vec<String>,
        limit: bpd_core::Limit,
    ) -> PyResult<FromAgent> {
        let frame = match self.frame(id, "what is provable about a frame's names")? {
            Ok(frame) => frame,
            Err(reason) => return Ok(FromAgent::Refused { reason }),
        };
        let place = Place::of(&frame)?;
        let prover = Prover::new(self.python, limit);

        let mut proved = Vec::new();
        let mut silent = Vec::new();
        for name in names {
            match Self::prove(&place, &prover, &name, limit)? {
                Ok(facts) => proved.extend(facts),
                Err(why) => silent.push(bpd_core::Silent { name, why }),
            }
        }

        Ok(FromAgent::Facts {
            frame: id,
            proved,
            silent,
            mode: world::mode(),
        })
    }

    /// everything provable about one name or dotted path
    fn prove(
        place: &Place<'py>,
        prover: &Prover<'py>,
        name: &str,
        limit: bpd_core::Limit,
    ) -> PyResult<Result<Vec<bpd_core::Fact>, bpd_core::Silence>> {
        let mut segments = name.split('.');
        let root = segments.next().unwrap_or(name);
        let rest: Vec<&str> = segments.collect();

        let segments = rest.len() + 1;
        if segments > limit.depth as usize {
            return Ok(Err(bpd_core::Silence::TooDeep {
                segments,
                limit: limit.depth,
            }));
        }

        let Some(scope) = place.scopes_holding(root)?.into_iter().next() else {
            return Ok(Err(bpd_core::Silence::Unbound));
        };
        let Held::Value(value) = place.read(scope, root)? else {
            return Ok(Err(bpd_core::Silence::Unbound));
        };

        let value = match prover.follow(&value, &rest)? {
            Ok(value) => value,
            Err(why) => return Ok(Err(why)),
        };
        Ok(Ok(prover.about(&value, name, scope)?))
    }

    /// one pass over a scope at one depth
    fn scope(
        &self,
        place: &Place<'py>,
        scope: Scope,
        detail: Detail,
        selection: &Selection,
    ) -> PyResult<Read> {
        let mut reader = Reader::new(self.python, detail).opening_objects_to(selection.objects);
        let mut read = Read::default();
        let selected = |name: &str| {
            selection
                .names
                .as_ref()
                .is_none_or(|names| names.iter().any(|wanted| wanted == name))
        };

        match place.names(scope) {
            // a scope the code object names one variable at a time: the names
            // are the code object's and the values are the frame's
            Some(names) => {
                for name in names.into_iter().filter(|name| selected(name)) {
                    match place.read(scope, &name)? {
                        Held::Value(value) => read.entries.push(Entry {
                            value: reader.read(&value, &name)?,
                            name,
                        }),
                        Held::Unbound => read.unbound.push(name),
                        Held::Unreadable => read.unreadable.push(name),
                    }
                }
            }
            // a whole namespace mapping — a module, a class body, or the
            // globals of anything
            None => {
                let namespace = place.namespace(scope);
                match namespace.cast::<PyDict>() {
                    Ok(mapping) => {
                        let mut items = mapping.items();
                        if selection.names.is_some() {
                            // a key that is not a string is no name, and so not
                            // one of the names asked for
                            let mut kept = Vec::new();
                            for item in items.iter() {
                                let key = item.get_item(0)?;
                                if key
                                    .cast::<PyString>()
                                    .is_ok_and(|key| selected(&key.to_string_lossy()))
                                {
                                    kept.push(item);
                                }
                            }
                            items = PyList::new(self.python, kept)?;
                        }
                        let (entries, omitted) = reader.named(&items, "", detail.depth)?;
                        read.entries = entries;
                        read.omitted.extend(omitted);
                    }
                    Err(_) => read.omitted.push(Omitted::NotADictionary),
                }
            }
        }

        read.exhausted = reader.exhausted();
        Ok(read)
    }

    /// what a template frame's django context holds, layer by layer
    ///
    /// never merged. `django.template.Context` is a stack of dicts and django
    /// resolves a name by walking them from the last backwards, so which layer
    /// holds a name is what decides the render — and a merged mapping is a
    /// report in which that has already happened invisibly
    ///
    /// the byte budget is one budget for the **whole** context rather than one
    /// per layer, and it is retried shallower the same way a scope is: a
    /// context whose outermost layer is large would otherwise spend the answer
    /// there and report the layer the user is looking at as missing
    pub(crate) fn template_context(&mut self, id: FrameId, detail: Detail) -> PyResult<FromAgent> {
        let context = match self.slot(id)? {
            Ok(Slot::Template { context, .. }) => context.clone(),
            Ok(Slot::Python(frame)) => {
                let function = frame.getattr("f_code")?.getattr("co_qualname")?.extract()?;
                return Ok(FromAgent::Refused {
                    reason: Refusal::NotATemplateFrame {
                        frame: id,
                        function,
                    },
                });
            }
            Err(reason) => return Ok(FromAgent::Refused { reason }),
        };

        let dicts = context.getattr("dicts")?;
        let asked = detail.depth;
        let mut used = asked;
        let (mut layers, mut exhausted) = self.layers(&dicts, used, detail)?;
        while exhausted && used > 0 {
            used -= 1;
            (layers, exhausted) = self.layers(&dicts, used, detail)?;
        }

        if used < asked || exhausted {
            let last = layers
                .last_mut()
                .expect("a django context always has at least the builtins layer");
            if used < asked {
                last.omitted.push(Omitted::Shallower { asked, used });
            }
            if exhausted {
                last.omitted.push(Omitted::Budget {
                    limit: detail.budget,
                });
            }
        }

        Ok(FromAgent::TemplateContext {
            frame: id,
            layers,
            mode: world::mode(),
        })
    }

    /// one pass over every layer of a context, at one depth
    fn layers(
        &self,
        dicts: &Bound<'py, PyAny>,
        depth: u32,
        detail: Detail,
    ) -> PyResult<(Vec<ContextLayer>, bool)> {
        let mut reader = Reader::new(self.python, detail);
        let mut layers = Vec::new();

        for (index, layer) in dicts.try_iter()?.enumerate() {
            let layer = layer?;
            let index = u32::try_from(index).expect("a context is not four billion layers deep");
            let mut omitted = Vec::new();
            let entries = match layer.cast::<PyDict>() {
                Ok(mapping) => {
                    let (entries, cut) = reader.named(&mapping.items(), "", depth)?;
                    omitted.extend(cut);
                    entries
                }
                // django pushes dicts, and a `RequestContext` processor that
                // pushed something else would be read as the mapping it is not.
                // saying so is the same answer a module namespace that is not a
                // dictionary gets
                Err(_) => {
                    omitted.push(Omitted::NotADictionary);
                    Vec::new()
                }
            };
            layers.push(ContextLayer {
                index,
                entries,
                omitted,
            });
        }

        let exhausted = reader.exhausted();
        Ok((layers, exhausted))
    }

    /// evaluate an expression in a frame
    pub(crate) fn evaluate(
        &mut self,
        id: FrameId,
        expression: &str,
        detail: Detail,
        statements: bool,
    ) -> PyResult<FromAgent> {
        // the frame decides the language. against a template frame the text is
        // template syntax and django resolves it, because that is what the same
        // text means where the user is looking — `user.profile.name` is a
        // dictionary key before it is an attribute, and `called` is the result
        // of calling it. python in a template frame is reached by naming the
        // python frame underneath, which the template frame carries
        if let Ok(Slot::Template { node, context, .. }) = self.slot(id)? {
            let (node, context) = (node.clone(), context.clone());
            let result =
                match templates::resolve_expression(self.python, &node, &context, expression) {
                    Ok(value) => Evaluated::Value {
                        value: Reader::new(self.python, detail).read(&value, expression)?,
                    },
                    Err(error) => Evaluated::Raised {
                        error: capture(self.python, &error),
                    },
                };
            return Ok(FromAgent::Evaluated {
                result,
                mode: world::mode(),
            });
        }

        let frame = match self.frame(id, "evaluating a python expression")? {
            Ok(frame) => frame,
            Err(reason) => return Ok(FromAgent::Refused { reason }),
        };
        let place = Place::of(&frame)?;

        let result = match place.evaluate(self.python, expression, statements) {
            Ok(value) => Evaluated::Value {
                value: Reader::new(self.python, detail).read(&value, expression)?,
            },
            Err(error) => Evaluated::Raised {
                error: capture(self.python, &error),
            },
        };
        Ok(FromAgent::Evaluated {
            result,
            mode: world::mode(),
        })
    }

    /// what is holding the object an expression names
    ///
    /// the expression is evaluated exactly as [`Self::evaluate`] evaluates one —
    /// there is no other way for a client to point at an object, since an object
    /// has no name of its own that outlives being asked about. what is different
    /// is that the **object** is what the walk needs, not a rendering of it
    ///
    /// a template frame is refused rather than answered against the python
    /// underneath it. django resolves template syntax to a *new* value — a
    /// `{{ user.name }}` is a lookup that builds a string — so what a walk would
    /// find is what the resolution just made, which is a true answer to a
    /// question nobody asked
    pub(crate) fn retainers(&mut self, id: FrameId, expression: &str) -> PyResult<FromAgent> {
        if let Ok(Slot::Template { python, .. }) = self.slot(id)? {
            let beneath = FrameId {
                stop: id.stop,
                depth: *python,
            };
            return Ok(FromAgent::Refused {
                reason: Refusal::NotAPythonFrame {
                    frame: id,
                    wanted: "what is holding an object".to_string(),
                    python: beneath,
                },
            });
        }
        let frame = match self.frame(id, "asking what holds an object")? {
            Ok(frame) => frame,
            Err(reason) => return Ok(FromAgent::Refused { reason }),
        };
        let place = Place::of(&frame)?;
        match place.evaluate(self.python, expression, false) {
            Ok(target) => Ok(FromAgent::Retaining {
                retainers: crate::retainers::holding(self.python, &target, world::mode())?,
            }),
            Err(error) => Ok(FromAgent::Evaluated {
                result: Evaluated::Raised {
                    error: capture(self.python, &error),
                },
                mode: world::mode(),
            }),
        }
    }

    /// move the executing frame to another line of the code it is running
    pub(crate) fn set_next_statement(&mut self, id: FrameId, line: u32) -> PyResult<FromAgent> {
        self.jump(id, Wanted::Line(line), "setting the next statement")
    }

    /// run the executing frame again, from a call its caller makes a second time
    ///
    /// **not a jump**, and the whole answer to why the old restart re-entered a
    /// frame holding the values it already had: nothing here moves the frame to
    /// its own top. it is moved to a line that **returns**, and the caller is
    /// then rewound to the line the call was made from, so the interpreter
    /// builds a frame that has never run
    ///
    /// the move out is an `f_lineno` jump like any other and runs no block's
    /// cleanup — see [`Restarting`]
    ///
    /// every reason it cannot be done is decided here, off the bytecode of the
    /// frame and of its caller, before the frame is moved. what cannot be
    /// decided here is whether cpython will accept a move to an exit, and
    /// that is asked with the assignment itself — a refused one moves nothing
    /// and binds nothing, measured on 3.13, 3.14 and 3.14t, so the offers are
    /// made one at a time until one is taken
    ///
    /// the second half of the answer is [`Restarting`]: what the caller will
    /// run again is a **line**, and what the forced return leaves in it is a
    /// value the program never computed
    pub(crate) fn restart_frame(&mut self, id: FrameId, again: Again) -> PyResult<Restart<'py>> {
        const WANTED: &str = "restarting a frame";

        // **not `executing`.** a frame further down the stack is reachable, by
        // forcing out everything above it first — which is what `above` is, and
        // it is empty for the frame the thread is actually in
        let frame = match self.frame(id, WANTED)? {
            Ok(frame) => frame,
            Err(reason) => return Ok(Restart::Refused(reason)),
        };
        let code = frame.getattr("f_code")?;
        let function: String = code.getattr("co_qualname")?.extract()?;

        // **the event the thread is held in decides which rule applies.**
        // `frame_lineno_set_impl` asks what the thread is in before anything
        // about the frame — see [`crate::held`]. with an exception in flight a
        // frame can be retried through its caller instead, and anywhere else but
        // a line nothing moves at all
        let unmovable = match self.held.clone_ref(self.python) {
            held::Inside::Line => None,
            held::Inside::Unmovable(held_in) => Some(held_in),
            held::Inside::InFlight { held_in, .. } if again == Again::InPlace => Some(held_in),
            held::Inside::InFlight { held_in, exception } => {
                // held for the reason it is held below: the analysis imports
                // `dis`, which runs a module
                let _suppressed = conditions::suppress();
                let exception = exception.into_bound(self.python);
                return self.retry(id, function, &frame, &code, &exception, held_in);
            }
        };

        let above = self.above(&frame)?;
        if !above.is_empty() && again == Again::ThroughTheCaller {
            // rewinding is a one-frame operation: it forces this frame out and
            // rewinds its caller, and neither half says anything about frames
            // that are still live above it
            return Ok(Restart::Refused(self.not_the_executing_frame(id, WANTED)?));
        }
        // held for the whole of this, and it covers two different things.
        //
        // the **analysis** imports `dis` and reads two code objects. it runs
        // none of the program, but the import compiles and executes a module the
        // debuggee may not have loaded, and a breakpoint reached inside it would
        // be a stop whose stack is half debugger. a stack that was described
        // has usually imported it already — see [`Stopped::stack`] — and this
        // does not rely on that
        //
        // the **assignment** runs the warnings machinery, which is replaceable
        // program code, for the reason [`Stopped::jump`] suppresses it. what
        // this also swallows is a `__del__` that a refcount dropped by the move
        // happens to run — same as any other jump, and named here so that it is
        // a known cost rather than a discovery
        let _suppressed = conditions::suppress();

        // **every refusal is [`decide`]'s**, and it is the same function a
        // stack asks to say which of its frames can be restarted at all. two
        // copies of these questions would be a stack offering a restart that
        // the restart then refuses, which is the defect `restartable` exists to
        // remove
        let above = if above.is_empty() {
            Above::Nothing
        } else {
            Above::Frames(&above)
        };
        let decided = match decide(&frame, &code, &above, again, unmovable.is_none())? {
            Ok(decided) => decided,
            Err(reason) => {
                return Ok(Restart::Refused(Refusal::NotRestartable {
                    frame: id,
                    function,
                    reason,
                }));
            }
        };
        // **after** the frame's own reasons, for the order every refusal here
        // keeps: a frame with two is told the one that would still be true if
        // the other were fixed. stepping to a line fixes this one and not a
        // module frame's missing caller, so that one is said first
        if let Some(held_in) = unmovable {
            return Ok(Restart::Refused(Refusal::NotRestartable {
                frame: id,
                function,
                reason: Blocked::NotAtALine { held_in },
            }));
        }
        // an exit waiting to be raised is raised at the line the thread is held
        // on, and its handlers are looked up for that line. a frame moved away from
        // it has a stack those handlers do not fit
        if conditions::an_exit_is_waiting() {
            return Ok(Restart::Refused(Refusal::CouldNotAnswer {
                wanted: WANTED.to_string(),
                error: capture(
                    self.python,
                    &pyo3::exceptions::PyRuntimeError::new_err(
                        "the program was asked to end while bpd was evaluating \
                         something here, and what its signal handler raised is \
                         raised on this line as soon as the thread is let go. a \
                         frame that was moved first would not be there to raise \
                         it in",
                    ),
                ),
            }));
        }
        match decided {
            Decided::Unwind => {
                let Above::Frames(above) = above else {
                    unreachable!("only a frame with frames above it is unwound to")
                };
                Ok(match unwinds::begin(&frame, above)? {
                    Ok(unwinding) => Restart::Unwinding(unwinding),
                    Err(why) => Restart::Refused(Refusal::NotRestartable {
                        frame: id,
                        function,
                        reason: Blocked::InPlace(why),
                    }),
                })
            }
            // **it writes nothing if it refuses**, and it cannot refuse here:
            // [`inplace::plan`] asks what [`decide`] asked, of the same frame,
            // with nothing moved in between. answered as a refusal
            // rather than asserted, because a refusal is the direction to fail
            // in
            Decided::Reset => match inplace::reset(&frame)? {
                Ok(reset) => Ok(Restart::Answered(Restarted::Reset(reset))),
                Err(why) => Ok(Restart::Refused(Refusal::NotRestartable {
                    frame: id,
                    function,
                    reason: Blocked::InPlace(why),
                })),
            },
            Decided::Rewind { rewind, in_place } => self.restart_through_the_caller(
                id,
                function,
                &frame,
                &code,
                rewind,
                in_place.as_ref(),
            ),
        }
    }

    /// rewind the caller to the call, so the interpreter builds a fresh frame
    ///
    /// split out of [`Stopped::restart_frame`] to keep each of the two
    /// mechanisms readable on its own, and because they share nothing but the
    /// frame — this one asks every question there is about the **caller's line**,
    /// and the other asks none of them. the questions themselves were asked by
    /// [`rewindable`], and `rewind` is what they established
    ///
    /// `in_place` is what the reset said when it was tried, so that a refusal
    /// can name both halves. `None` when it was not tried at all, which is what
    /// `Again::ThroughTheCaller` asks for
    fn restart_through_the_caller(
        &mut self,
        id: FrameId,
        function: String,
        frame: &Bound<'py, PyAny>,
        code: &Bound<'py, PyAny>,
        rewind: Rewind<'py>,
        in_place: Option<&bpd_core::Unresettable>,
    ) -> PyResult<Restart<'py>> {
        // what is reported names the ways that were **tried**. a user who asked
        // to rewind the caller is not told about a parameter the frame
        // writes over, because that was never what stood in their way
        let refuse = |reason: Unrestartable| {
            Ok(Restart::Refused(Refusal::NotRestartable {
                frame: id,
                function: function.clone(),
                reason: blocked(in_place.cloned(), reason),
            }))
        };
        let Rewind {
            caller,
            caller_code,
            exits,
            call,
            calls,
        } = rewind;

        // nothing above this point has touched the program. from here it has
        let at = describe_where(frame)?;
        let place = Place::of(frame)?;
        let unbound = place.unbound()?;
        let (was_inside_a_block, finalising) = what_dies_with_it(frame, code, &place)?;
        bind_the_unbound(self.python, &place, &unbound)?;
        let Ok(leaving) = handled::leaving(frame)? else {
            unreachable!(
                "the rewind was decided after the frame was found to be called \
                 directly, which reads it through the calibrated layout"
            )
        };
        let mut refused = None;
        let mut taken = None;
        for exit in &exits {
            // **the frame is not moved to find out whether it can be.** every
            // offset offered here runs nothing before it returns and sits at
            // stack depth zero, so a move that is accepted has landed somewhere
            // read — and one that is refused has moved nothing. an earlier
            // version jumped speculatively and put the frame back, and the
            // put-back relocated it onto a different copy of the same line while
            // the answer said nothing had moved
            match linetable::move_to(frame, code, exit.offset)? {
                Ok(()) => {
                    taken = Some(exit);
                    break;
                }
                // bpd could not establish the mechanism at all, which is not
                // cpython refusing this offset and is not a reason to try the
                // next one: it would fail the same way. nothing was written
                Err(linetable::Unmarked::Unusable(part)) => {
                    return refuse(Unrestartable::ExitNotAddressable {
                        line: exit.line,
                        part,
                    });
                }
                Err(linetable::Unmarked::Refused { error }) => refused = Some(error),
            }
        }
        let Some(taken) = taken else {
            let Some(error) = refused else {
                unreachable!(
                    "the list is not empty, so either an offset was taken or \
                     cpython refused one"
                )
            };
            return Ok(Restart::Answered(Restarted::Refused {
                tried: exits.iter().map(|exit| exit.line).collect(),
                error: capture(self.python, &error),
            }));
        };
        let exit_line = taken.line;
        let discarding = handled::named(self.python, &leaving.moved(frame)?);
        // against the lines the interpreter has, which is what the breakpoint table is
        // keyed by
        let passing = passed_over(code, &taken.passes, &caller_code, call.line);

        Ok(Restart::Arranged {
            restarting: Restarting {
                frame: at,
                exit_line,
                inside_a_block: was_inside_a_block,
                finalising,
                discarding,
                caller: describe_where(&caller)?,
                disturbed: call.disturbed,
                bound_to_none: bound_to_none(frame, &unbound)?,
                // the lines from the forced exit to its return, and the caller's
                // call line — see [`passed_over`]
                unannounced: passing.iter().map(|plan| plan.id).collect(),
                mode: world::mode(),
            },
            passing,
            caller,
            call_line: call.line,
            from: call.from,
            function,
            code: code.clone(),
            calls,
        })
    }

    /// retry a frame from a stop held with an exception in flight
    ///
    /// nothing is moved here, because nothing can be — see
    /// [`bpd_core::Retrying`]. every question is asked off the bytecode of the
    /// caller and the link between the two frames, and what comes back is the
    /// arrangement [`crate::restarts`] carries out as the exception propagates
    fn retry(
        &mut self,
        id: FrameId,
        function: String,
        frame: &Bound<'py, PyAny>,
        code: &Bound<'py, PyAny>,
        exception: &Bound<'py, PyAny>,
        held_in: bpd_core::HeldIn,
    ) -> PyResult<Restart<'py>> {
        let Retry {
            caller,
            line,
            calls,
        } = match retryable(frame, code)? {
            Ok(retry) => retry,
            Err(reason) => {
                return Ok(Restart::Refused(Refusal::NotRestartable {
                    frame: id,
                    function,
                    reason: Blocked::ThroughTheCaller(reason),
                }));
            }
        };

        // every frame the exception will leave, innermost first, and this one
        // last. the frames above it are left the way the program leaves them
        let mut unwound = self.above(frame)?;
        // a stop made in this frame's own `PY_UNWIND` is the exception already
        // leaving it, and that event will not come round again
        let leaving_now = held_in == bpd_core::HeldIn::Unwind && unwound.is_empty();
        unwound.push(frame.clone());

        let caller_code = caller.getattr("f_code")?;
        let file: String = filename(&caller_code)?;
        let passing = passed_over(code, &[], &caller_code, line.line);
        Ok(Restart::Retrying {
            retrying: Retrying {
                frame: describe_where(frame)?,
                discarding: capture(self.python, &PyErr::from_value(exception.clone())),
                unwound: unwound
                    .iter()
                    .map(describe_where)
                    .collect::<PyResult<_>>()?,
                caller: describe_where(&caller)?,
                handler_line: sources::locate(file, line.handler_line).line,
                // the rewind's destination is the one line that will not fire
                // for the pass it lands in. the handler's line does not run at
                // all, so a breakpoint there is not passed over: the handler
                // never runs
                unannounced: passing.iter().map(|plan| plan.id).collect(),
                mode: world::mode(),
            },
            passing,
            frame: frame.clone(),
            caller,
            exception: exception.clone(),
            line,
            function,
            code: code.clone(),
            leaving_now,
            calls,
        })
    }

    /// the frame an id names, when it is the one its thread is executing
    ///
    /// a jump is only sound in that frame. every frame below it is suspended in
    /// a call, and cpython does **not** refuse a move in one — measured on 3.13,
    /// 3.14 and 3.15, the assignment is accepted and the frame goes on with a
    /// value stack that no longer matches where it is, so the function returns
    /// something it never computed. that is the whole reason this check is here
    /// rather than left to the interpreter
    /// the python frames above this one, innermost first
    ///
    /// empty when it **is** the frame the thread is executing, which is the
    /// one-frame case. the walk is by `f_back` from the frame the interpreter is
    /// in, which is the same chain the stack is reported from
    fn above(&mut self, frame: &Bound<'py, PyAny>) -> PyResult<Vec<Bound<'py, PyAny>>> {
        let mut above = Vec::new();
        let mut walk = events::current_frame(self.python)?;
        while !walk.is(frame) {
            above.push(walk.clone());
            let back = walk.getattr("f_back")?;
            assert!(
                !back.is_none(),
                "the frame id was resolved against this thread's own stack, so \
                 walking down from the frame the interpreter is in reaches it",
            );
            walk = back;
        }
        Ok(above)
    }

    /// the refusal a frame that is not the executing one gets
    fn not_the_executing_frame(&mut self, id: FrameId, wanted: &'static str) -> PyResult<Refusal> {
        match self.executing(id, wanted)? {
            Err(reason) => Ok(reason),
            Ok(_) => unreachable!("only asked about a frame that is not the executing one"),
        }
    }

    fn executing(
        &mut self,
        id: FrameId,
        wanted: &'static str,
    ) -> PyResult<Result<Bound<'py, PyAny>, Refusal>> {
        let frame = match self.frame(id, wanted)? {
            Ok(frame) => frame,
            Err(reason) => return Ok(Err(reason)),
        };

        let stop = self.stop;
        let depth = self
            .frames()?
            .iter()
            .position(|slot| matches!(slot, Slot::Python(_)))
            .unwrap_or_else(|| {
                unreachable!(
                    "the walk starts at the frame the interpreter is in, so the \
                     stack of a held thread holds at least one python frame"
                )
            });
        let executing = FrameId {
            stop,
            depth: u32::try_from(depth).expect("a stack is not four billion frames deep"),
        };

        if id != executing {
            return Ok(Err(Refusal::NotTheExecutingFrame {
                frame: id,
                executing,
                wanted: wanted.to_string(),
            }));
        }
        debug_assert!(
            frame.is(&events::current_frame(self.python)?),
            "the innermost python frame of a held thread's stack is the frame \
             the interpreter is in"
        );
        Ok(Ok(frame))
    }

    /// the refusal of a move to where the call made what this frame is the body of, or
    /// that bpd cannot tell from one
    ///
    /// cpython takes one, and it is not a place the frame can go on from — see
    /// [`Refusal::MakesItAgain`]. only at a line: from anything else it refuses every
    /// move, and says so itself
    fn makes_it_again(
        &self,
        id: FrameId,
        frame: &Bound<'_, PyAny>,
        line: u32,
        asked: u32,
    ) -> PyResult<Option<Refusal>> {
        if !matches!(self.held, held::Inside::Line) {
            return Ok(None);
        }
        let code = frame.getattr("f_code")?;
        let lasti = frame.getattr("f_lasti")?.extract()?;
        let lands = bytecode::lands_where_it_was_made(&code, lasti, line)?;
        if lands == bytecode::Lands::Elsewhere {
            return Ok(None);
        }
        let Some(kind) = suspendable(&code)? else {
            unreachable!("code that makes a generator is flagged as the kind it makes")
        };
        let function = code.getattr("co_qualname")?.extract()?;
        Ok(Some(if lands == bytecode::Lands::WhereItWasMade {
            Refusal::MakesItAgain {
                frame: id,
                function,
                line: asked,
                kind,
            }
        } else {
            Refusal::MayMakeItAgain {
                frame: id,
                function,
                line: asked,
                kind,
            }
        }))
    }

    /// move the executing frame, and report what that did to it
    fn jump(&mut self, id: FrameId, wanted: Wanted, what: &'static str) -> PyResult<FromAgent> {
        let frame = match self.executing(id, what)? {
            Ok(frame) => frame,
            Err(reason) => return Ok(FromAgent::Refused { reason }),
        };
        let code = frame.getattr("f_code")?;

        // the line a client names is a line of the file the frame **reported**,
        // and for a basedpython build that is the `.by`. translating it here is
        // the other half of reporting one: a debugger that answered in one
        // file's lines and took orders in another's would be two debuggers
        let Wanted::Line(asked) = wanted;
        let line = match translate(&code, asked)? {
            Ok(line) => line,
            Err(reason) => {
                return Ok(FromAgent::Refused {
                    reason: Refusal::UnmappableLine { frame: id, reason },
                });
            }
        };

        if let Some(reason) = self.makes_it_again(id, &frame, line, asked)? {
            return Ok(FromAgent::Refused { reason });
        }

        // where the frame is now, as a client was told it — the same reading
        // the stack gave, rather than the interpreter's line beside a `.by` one
        let from = describe_where(&frame)?.line;
        // every name of the frame's own slots that holds nothing right now.
        // cpython binds all of them to `None` as part of a jump, which is a
        // change to the program's state that the debugger caused and that
        // nothing else would say
        let unbound = Place::of(&frame)?.unbound()?;
        // what the frame's stack holds, for the move to be squared with — see
        // [`handled`]. a frame with an exception in flight on a build whose
        // layout cannot be read is not moved: the move would throw away an
        // exception bpd could not name
        let leaving = match handled::leaving(&frame)? {
            Ok(leaving) => leaving,
            Err(why) => {
                return Ok(FromAgent::Refused {
                    reason: Refusal::CouldNotAnswer {
                        wanted: what.to_string(),
                        error: capture(
                            self.python,
                            &pyo3::exceptions::PyRuntimeError::new_err(format!(
                                "the frame has an exception in flight where it is, \
                                 and a move would throw it away — but this \
                                 interpreter's frame layout could not be read to \
                                 say which exception ({why:?}), so the frame was \
                                 not moved"
                            )),
                        ),
                    },
                });
            }
        };

        // the assignment runs the warnings machinery, which is the program's own
        // code — `showwarning` is replaceable and `linecache` reads the file. a
        // breakpoint reached inside it would be a stop whose stack is half
        // debugger, which is what this holds off for the same reason a condition
        // does
        let moved = {
            let _suppressed = conditions::suppress();
            frame.setattr("f_lineno", line)
        };
        // straight after the move, before anything reads `sys.exception()`
        let discarding = match moved {
            Ok(()) => {
                in_its_body(&frame)?;
                handled::named(self.python, &leaving.moved(&frame)?)
            }
            Err(_) => Vec::new(),
        };

        // read off the frame rather than assumed from the line that was asked
        // for: no `LINE` event is delivered for the destination, so the frame
        // itself is the only thing that can say where the program is now — and
        // after a refusal it says the same way that nothing moved
        let at = describe_where(&frame)?;

        let outcome = match moved {
            Ok(()) => Jump::Moved {
                from,
                bound_to_none: bound_to_none(&frame, &unbound)?,
                // against the line the frame is on now rather than the line that
                // was asked for. they are the same line, and one of them is a
                // reading and the other is an expectation
                unannounced: inplace::will_not_fire(&frame)?,
                discarding,
            },
            Err(error) => Jump::Refused {
                // the line the client asked for, in the terms it asked in
                wanted: asked,
                error: capture(self.python, &error),
            },
        };

        Ok(FromAgent::Jumped {
            jumped: Jumped {
                at,
                outcome,
                mode: world::mode(),
            },
        })
    }

    /// write a variable of a frame, and report what the frame holds afterwards
    pub(crate) fn set_variable(
        &mut self,
        id: FrameId,
        scope: Scope,
        name: &str,
        value: &str,
        detail: Detail,
    ) -> PyResult<FromAgent> {
        let frame = match self.frame(id, "writing a variable")? {
            Ok(frame) => frame,
            Err(reason) => return Ok(FromAgent::Refused { reason }),
        };
        let place = Place::of(&frame)?;

        // the name has to be in the scope that was asked for, before anything
        // is evaluated. `f_locals` accepts a write of a name the code object
        // does not have and reads it back, while the program goes on reading
        // the fast local the compiler gave it — so a debugger that skipped this
        // check would report a write the program never received
        let holding = place.scopes_holding(name)?;
        if !holding.contains(&scope) {
            return Ok(FromAgent::Refused {
                reason: Refusal::NoSuchVariable {
                    frame: id,
                    scope,
                    name: name.to_string(),
                    elsewhere: holding,
                },
            });
        }
        if !place.writable(scope) {
            return Ok(FromAgent::Refused {
                reason: Refusal::UnreadableVariable {
                    frame: id,
                    scope,
                    name: name.to_string(),
                },
            });
        }

        let result = match place
            .evaluate(self.python, value, false)
            .and_then(|new| place.write(scope, name, &new))
        {
            Ok(()) => match place.read(scope, name)? {
                Held::Value(held) => Evaluated::Value {
                    value: Reader::new(self.python, detail).read(&held, name)?,
                },
                held => unreachable!(
                    "`{name}` was written into a scope that holds it and read \
                     back as {held:?}"
                ),
            },
            Err(error) => Evaluated::Raised {
                error: capture(self.python, &error),
            },
        };
        Ok(FromAgent::Evaluated {
            result,
            mode: world::mode(),
        })
    }
}

/// where a jump is going, before the code object has been looked at
#[derive(Debug, Clone, Copy)]
enum Wanted {
    /// the line the caller named
    Line(u32),
}

/// what a restart request came to, and what the held thread does about it
///
/// three outcomes rather than two, because they leave the thread in three
/// different places: refused and still held, cpython said no and still held, or
/// arranged and about to be **let go** to finish it. an answer that could not
/// tell them apart would be one the engine has to guess the held state from
pub(crate) enum Restart<'py> {
    /// bpd will not do it, and nothing was touched
    Refused(Refusal),

    /// there is an answer and the thread stays held
    Answered(Restarted),

    /// every frame above the target has been sent to a return, and the thread is
    /// to be let go so that they make them — see [`unwinds::begin`]
    Unwinding(bpd_core::Unwinding),

    /// the frame was forced out, and the thread is to be let go to finish it
    Arranged {
        /// what to tell the client was arranged
        restarting: Restarting,
        /// the breakpoints it names as passed over
        passing: Vec<Arc<conditions::Plan>>,
        /// the frame the rewind will be made in
        caller: Bound<'py, PyAny>,
        /// the line of it to rewind to, in the interpreter's own numbering
        call_line: u32,
        /// the offset its span was read from, which the rewind is checked
        /// against
        from: u32,
        /// `co_qualname` of what is being restarted
        function: String,
        /// the code object the fresh frame will run
        code: Bound<'py, PyAny>,
        /// what the caller's line calls
        calls: Call<'py>,
    },

    /// an exception is to be let go, and the frame's caller rewound when it
    /// arrives there
    Retrying {
        /// what to tell the client was arranged
        retrying: Retrying,
        /// the breakpoints it names as passed over
        passing: Vec<Arc<conditions::Plan>>,
        /// the frame being retried, whose leaving is the exception's arrival
        frame: Bound<'py, PyAny>,
        /// the frame the rewind will be made in
        caller: Bound<'py, PyAny>,
        /// the exception being let go
        exception: Bound<'py, PyAny>,
        /// what was read of the caller's line and its handler
        line: bytecode::RetryLine,
        /// `co_qualname` of what is being retried
        function: String,
        /// the code object the fresh frame will run
        code: Bound<'py, PyAny>,
        /// whether the exception is leaving the frame at this very stop
        leaving_now: bool,
        /// what the caller's line calls
        calls: Call<'py>,
    },
}

/// what the retry establishes before it lets anything go
struct Retry<'py> {
    /// the frame that will make the call again
    caller: Bound<'py, PyAny>,
    /// its line, and its handler
    line: bytecode::RetryLine,
    /// what the line calls
    calls: Call<'py>,
}

/// every reason a frame cannot be retried from an exception stop, decided
/// without doing anything
///
/// **the one place these questions are asked**, for the reason [`decide`] is
/// one: the stack's `restartable` at an exception stop is this, and the retry
/// acts on this
///
/// in order of how fundamental each is. a frame called through native code
/// would re-run the native call whatever the caller's line holds, so that is
/// asked before the line is read
fn retryable<'py>(
    frame: &Bound<'py, PyAny>,
    code: &Bound<'py, PyAny>,
) -> PyResult<Result<Retry<'py>, Unrestartable>> {
    if let Some(kind) = suspendable(code)? {
        return Ok(Err(Unrestartable::Suspendable { kind }));
    }
    let caller = frame.getattr("f_back")?;
    if caller.is_none() || is_entry(&caller)? {
        return Ok(Err(Unrestartable::NoCaller));
    }
    if let Some(refusal) = not_called_directly(frame, &caller)? {
        return Ok(Err(refusal));
    }
    // `NotYet`, and that is true of when the line runs again rather than only
    // of now: the rewind binds the caller's unbound locals and puts them back
    // before the line runs — see [`crate::restarts`]
    let line = match bytecode::retry_line(
        &caller.getattr("f_code")?,
        caller.getattr("f_lasti")?.extract()?,
        &namespaces_of(&caller, bytecode::Moved::NotYet)?,
    )? {
        Ok(line) => line,
        Err(reason) => return Ok(Err(reason)),
    };
    let calls = match the_call(&caller, &line.callee, line.line, code)? {
        Ok(calls) => calls,
        Err(reason) => return Ok(Err(reason)),
    };
    Ok(Ok(Retry {
        caller,
        line,
        calls,
    }))
}

/// where the frames above one being restarted stand
///
/// a restart asks about the frames above its target, and a stack asks the same
/// thing of every frame at once. the stack cannot afford to ask it frame by
/// frame — the frames above the one at depth `n` would be asked about `n` times
/// over — so it carries the answer down instead, and this is how [`decide`] is
/// handed either
enum Above<'a, 'py> {
    /// none: this is the frame the thread is executing
    Nothing,
    /// these, innermost first, still to be asked about
    Frames(&'a [Bound<'py, PyAny>]),
    /// asked already, each through [`inplace::leaves`] and in the same order, by
    /// a walk down the stack that reached this frame
    Asked(&'a Result<(), bpd_core::Unresettable>),
}

/// what restart frame would do with a frame, decided and not yet done
enum Decided<'py> {
    /// run it again where it stands — it is the executing frame
    Reset,
    /// force out the frames above it, then run it again where it stands
    Unwind,
    /// force it out and rewind its caller to the call
    Rewind {
        /// what the questions about the caller's line established
        rewind: Rewind<'py>,
        /// why the reset could not do it, when the reset was tried
        in_place: Option<bpd_core::Unresettable>,
    },
}

/// what the rewinding path establishes before it touches anything
struct Rewind<'py> {
    /// the frame that will make the call again
    caller: Bound<'py, PyAny>,
    /// its code
    caller_code: Bound<'py, PyAny>,
    /// where the frame can be forced out, in the order they are offered
    exits: Vec<bytecode::Exit>,
    /// what the caller's line does besides the call
    call: bytecode::CallLine,
    /// what the line calls
    calls: Call<'py>,
}

/// every reason restart frame would refuse a frame, decided without doing
/// anything
///
/// **the one place these questions are asked.** [`Stopped::restart_frame`]
/// acts on the answer and a stack reports it as
/// [`bpd_core::FrameKind::Python::restartable`], so a frame a stack offers is a
/// frame the restart takes up — up to the one thing nothing can decide in
/// advance, which is whether cpython accepts the move to an exit
///
/// nothing here touches the program. it reads code objects, which imports `dis`
/// into the debuggee, and the caller holds [`conditions::suppress`] around it
fn decide<'py>(
    frame: &Bound<'py, PyAny>,
    code: &Bound<'py, PyAny>,
    above: &Above<'_, 'py>,
    again: Again,
    at_a_line: bool,
) -> PyResult<Result<Decided<'py>, Blocked>> {
    // a frame that is not the one the thread is executing is reached only by
    // forcing out everything above it, and only the reset can do that — so a
    // refusal here is final rather than a fall-through to the rewind
    let unwound = match above {
        Above::Nothing => None,
        Above::Frames(frames) => {
            let mut left = Ok(());
            for (index, frame) in frames.iter().enumerate() {
                left = inplace::leaves(frame, index == 0, at_a_line)?;
                if left.is_err() {
                    break;
                }
            }
            Some(match (inplace::resettable(frame, false)?, left) {
                (Err(why), _) | (Ok(()), Err(why)) => Err(why),
                (Ok(()), Ok(())) => inplace::counted(frame, false)?.map(|_| ()),
            })
        }
        Above::Asked(left) => Some(match left {
            // first, because it is already known and everything below a frame
            // that cannot leave is refused for it: a stack whose fourth frame
            // was called by native code is answered for the sixty under it
            // without reading another code object
            Err(why) => Err(why.clone()),
            Ok(()) => match inplace::resettable(frame, false)? {
                Err(why) => Err(why),
                Ok(()) => inplace::counted(frame, false)?.map(|_| ()),
            },
        }),
    };
    if let Some(unwound) = unwound {
        debug_assert!(
            again != Again::ThroughTheCaller,
            "rewinding is a one-frame operation, and a frame with frames above \
             it was refused that before it was decided"
        );
        return Ok(match unwound {
            Ok(()) => Ok(Decided::Unwind),
            Err(why) => Err(Blocked::InPlace(why)),
        });
    }

    // **the reset first, and it writes nothing if it refuses.** every reason it
    // can give is decided off the bytecode and off the layout, before the jump
    // that would move the frame — so a frame it cannot reach is left exactly
    // where the rewinding path finds it
    //
    // first rather than second because it runs none of the caller's code. most
    // of the refusals of the rewind are questions about the caller's line, and
    // a mechanism that never re-enters that line does not have to ask them
    let in_place = match again {
        Again::ThroughTheCaller => None,
        Again::Either | Again::InPlace => match inplace::resettable(frame, true)? {
            Ok(()) if !at_a_line => return Ok(Ok(Decided::Reset)),
            Ok(()) => match inplace::counted(frame, true)? {
                Ok(_) => return Ok(Ok(Decided::Reset)),
                Err(why) => Some(why),
            },
            Err(why) => Some(why),
        },
    };
    if again == Again::InPlace {
        let Some(why) = in_place else {
            unreachable!("`InPlace` takes the arm above, which either returns or says why not")
        };
        return Ok(Err(Blocked::InPlace(why)));
    }
    Ok(match rewindable(frame, code)? {
        Ok(rewind) => Ok(Decided::Rewind { rewind, in_place }),
        Err(reason) => Err(blocked(in_place, reason)),
    })
}

/// every question the rewinding path asks before it touches anything
///
/// in order of how fundamental each is, so that a frame with two reasons is
/// told the one that would still be true if the other were fixed. a module
/// frame has no clean exit **and** no caller, and giving it a `return` would
/// not make it restartable
fn rewindable<'py>(
    frame: &Bound<'py, PyAny>,
    code: &Bound<'py, PyAny>,
) -> PyResult<Result<Rewind<'py>, Unrestartable>> {
    if let Some(kind) = suspendable(code)? {
        return Ok(Err(Unrestartable::Suspendable { kind }));
    }
    let caller = frame.getattr("f_back")?;
    if caller.is_none() || is_entry(&caller)? {
        return Ok(Err(Unrestartable::NoCaller));
    }
    let exits = match bytecode::exit_tails(code, &namespaces_of(frame, bytecode::Moved::First)?)? {
        Ok(exits) => exits,
        Err(reason) => return Ok(Err(reason)),
    };
    if exits.is_empty() {
        return Ok(Err(Unrestartable::NoCleanExit));
    }
    let caller_code = caller.getattr("f_code")?;
    let call = match bytecode::call_line(
        &caller_code,
        caller.getattr("f_lasti")?.extract()?,
        &namespaces_of(&caller, bytecode::Moved::NotYet)?,
    )? {
        Ok(call) => call,
        Err(reason) => return Ok(Err(reason)),
    };
    // the forced return goes to whoever called the frame, and `f_back` steps
    // over native code: a key function's forced return goes into `sorted`,
    // which compares it, rather than into the caller the rewind is made in.
    // after the caller's line is read, which names a frame no `CALL` entered —
    // a property getter — more exactly than this would
    if let Some(refusal) = not_called_directly(frame, &caller)? {
        return Ok(Err(refusal));
    }
    let calls = match the_call(&caller, &call.callee, call.line, code)? {
        Ok(calls) => calls,
        Err(reason) => return Ok(Err(reason)),
    };
    Ok(Ok(Rewind {
        caller,
        caller_code,
        exits,
        call,
        calls,
    }))
}

/// what a caller's line calls, as it was when the restart was asked for
///
/// the second pass over the line loads what it calls **again**, through the
/// name, so what that name holds is the call the restart makes. it is read
/// here, when the restart is decided, and read again when the caller is moved
/// — the program runs in between — by [`still_the_call`]
pub(crate) struct Call<'py> {
    /// where the line loads it from
    pub(crate) callee: bytecode::Callee,
    /// what the name held: a function running the frame's code, or a method of
    /// one
    pub(crate) calls: Bound<'py, PyAny>,
    /// the caller's call instruction, which is the one the fresh frame has to
    /// be entered from
    pub(crate) offset: u32,
}

/// what a name of a frame holds, read without running anything of the program
enum Resolved<'py> {
    /// this
    Value(Bound<'py, PyAny>),
    /// nothing: the load would raise
    Nothing,
    /// what it holds cannot be read without running the program's code — a
    /// namespace that is not a plain dict, or a slot the frame does not expose
    Unreadable,
}

/// what `callee` names in `frame` now, the way the load would find it
fn resolve<'py>(frame: &Bound<'py, PyAny>, callee: &bytecode::Callee) -> PyResult<Resolved<'py>> {
    let place = Place::of(frame)?;
    let name = callee.name.as_str();
    let held = match callee.through {
        // a non-optimized frame's `LOAD_FAST` is a comprehension's hidden local,
        // which its locals mapping does not hold
        bytecode::Load::Fast if !place.optimized => return Ok(Resolved::Unreadable),
        bytecode::Load::Fast => place.read(Scope::Local, name)?,
        bytecode::Load::Cell => {
            let scope = if place.cellvars.iter().any(|cell| cell == name) {
                Scope::Cell
            } else {
                Scope::Free
            };
            place.read(scope, name)?
        }
        bytecode::Load::Global => return global_or_builtin(frame, name),
        // `LOAD_NAME` reads the frame's locals mapping first
        bytecode::Load::Name => {
            let Ok(locals) = place.locals.cast::<PyDict>() else {
                return Ok(Resolved::Unreadable);
            };
            if !place.locals.is_exact_instance_of::<PyDict>() {
                return Ok(Resolved::Unreadable);
            }
            match locals.get_item(name)? {
                Some(value) => return Ok(Resolved::Value(value)),
                None => return global_or_builtin(frame, name),
            }
        }
    };
    Ok(match held {
        Held::Value(value) => Resolved::Value(value),
        Held::Unbound => Resolved::Nothing,
        Held::Unreadable => Resolved::Unreadable,
    })
}

/// a name looked up the way `LOAD_GLOBAL` does: globals, then builtins
///
/// **plain dicts only**: a subclass's lookup can run its `__missing__`, which is
/// the program's code
fn global_or_builtin<'py>(frame: &Bound<'py, PyAny>, name: &str) -> PyResult<Resolved<'py>> {
    for namespace in [frame.getattr("f_globals")?, frame.getattr("f_builtins")?] {
        if !namespace.is_exact_instance_of::<PyDict>() {
            return Ok(Resolved::Unreadable);
        }
        let namespace = namespace.cast_into::<PyDict>()?;
        if let Some(value) = namespace.get_item(name)? {
            return Ok(Resolved::Value(value));
        }
    }
    Ok(Resolved::Nothing)
}

/// the function object a value calls into directly, if it is one
///
/// a plain function, or a bound method of one — the two things a `CALL` enters
/// a python frame from without native code between. anything else is a type, a
/// builtin or an object with a `__call__`, and calling it is not calling this
/// frame's function, even when it goes on to
fn function_of<'py>(value: &Bound<'py, PyAny>) -> PyResult<Option<Bound<'py, PyAny>>> {
    let types = value.py().import("types")?;
    let function = if value.get_type().is(&types.getattr("FunctionType")?) {
        value.clone()
    } else if value.get_type().is(&types.getattr("MethodType")?) {
        // an exact method's `__func__` is the slot, read without a descriptor
        // of the program's
        value.getattr("__func__")?
    } else {
        return Ok(None);
    };
    Ok(function
        .get_type()
        .is(&types.getattr("FunctionType")?)
        .then_some(function))
}

/// whether calling `value` runs `code`, and what it is when it does not
fn runs<'py>(value: &Bound<'py, PyAny>, code: &Bound<'py, PyAny>) -> PyResult<Result<(), Holds>> {
    let Some(function) = function_of(value)? else {
        return Ok(Err(Holds::Other {
            kind: value.get_type().fully_qualified_name()?.extract()?,
        }));
    };
    // a function's `__code__` is a slot of the exact type, read without
    // anything of the program's
    let runs = function.getattr("__code__")?;
    if runs.is(code) {
        return Ok(Ok(()));
    }
    Ok(Err(Holds::Function {
        qualname: runs.getattr("co_qualname")?.extract()?,
        line: runs.getattr("co_firstlineno")?.extract()?,
    }))
}

/// what the caller's line calls, when it is the frame's own function — or why
/// it is not
///
/// asked of the caller where it is suspended in the call, so `f_lasti` is the
/// call instruction
fn the_call<'py>(
    caller: &Bound<'py, PyAny>,
    callee: &bytecode::Callee,
    line: u32,
    code: &Bound<'py, PyAny>,
) -> PyResult<Result<Call<'py>, Unrestartable>> {
    let somewhere_else = |holds| Unrestartable::CallsSomethingElse {
        line,
        name: callee.name.as_str().into(),
        holds: Box::new(holds),
    };
    let calls = match resolve(caller, callee)? {
        Resolved::Value(value) => value,
        Resolved::Nothing => return Ok(Err(somewhere_else(Holds::Nothing))),
        Resolved::Unreadable => return Ok(Err(Unrestartable::CalleeNotNamed { line })),
    };
    if let Err(holds) = runs(&calls, code)? {
        return Ok(Err(somewhere_else(holds)));
    }
    Ok(Ok(Call {
        callee: callee.clone(),
        calls,
        offset: caller.getattr("f_lasti")?.extract()?,
    }))
}

/// asked again at the move: whether the caller's line still calls what it did
/// when the restart was decided, and still runs before the call without raising
///
/// `None` when it does. the program ran in between — the `finally` blocks a
/// retry's exception passed, the finalisers a rewind's forced return set off —
/// and any of it can rebind the name, or unbind one the line reads
pub(crate) fn still_the_call(
    caller: &Bound<'_, PyAny>,
    code: &Bound<'_, PyAny>,
    callee: &bytecode::Callee,
    calls: &Bound<'_, PyAny>,
    line: u32,
    from: u32,
    offset: u32,
) -> PyResult<Option<Unrestartable>> {
    let somewhere_else = |holds| {
        Some(Unrestartable::CallsSomethingElse {
            line,
            name: callee.name.as_str().into(),
            holds: Box::new(holds),
        })
    };
    let now = match resolve(caller, callee)? {
        Resolved::Value(value) => value,
        Resolved::Nothing => return Ok(somewhere_else(Holds::Nothing)),
        Resolved::Unreadable => return Ok(Some(Unrestartable::CalleeNotNamed { line })),
    };
    match runs(&now, code)? {
        // another function object running the same code: its defaults, cells
        // and globals are its own
        Ok(()) if !now.is(calls) => {
            return Ok(somewhere_else(Holds::Copy {
                qualname: code.getattr("co_qualname")?.extract()?,
            }));
        }
        Ok(()) => {}
        Err(holds) => return Ok(somewhere_else(holds)),
    }
    bytecode::before_the_call(
        &caller.getattr("f_code")?,
        from,
        offset,
        line,
        &namespaces_of(caller, bytecode::Moved::NotYet)?,
    )
}

/// the refusal for a frame its caller's line did not call directly, if it did
/// not
///
/// asked by both mechanisms that go through the caller. a rewind hands the
/// frame's forced return to whoever called it, and a retry runs the caller's
/// line again — and through native code, neither is about the caller's call
fn not_called_directly(
    frame: &Bound<'_, PyAny>,
    caller: &Bound<'_, PyAny>,
) -> PyResult<Option<Unrestartable>> {
    Ok(match interpframe::called_directly(frame, caller)? {
        Ok(true) => None,
        Ok(false) => Some(Unrestartable::NotCalledDirectly {
            line: caller.getattr("f_lineno")?.extract()?,
        }),
        Err(_) => Some(Unrestartable::LinkUnknown),
    })
}

/// a refusal of the rewind, naming the reset as well when it was tried
fn blocked(in_place: Option<bpd_core::Unresettable>, reason: Unrestartable) -> Blocked {
    match in_place {
        Some(in_place) => Blocked::Neither {
            in_place,
            through_the_caller: reason,
        },
        None => Blocked::ThroughTheCaller(reason),
    }
}

/// the line of the interpreter's own file that a named line means
///
/// a frame of generated python is reported as the `.by` line behind it, so the
/// line a client names against that frame is a `.by` line and the interpreter
/// has never heard of it. a frame of anything else is reported as itself, and
/// the line means what it says
fn translate(code: &Bound<'_, PyAny>, line: u32) -> PyResult<Result<u32, bpd_core::Unmapped>> {
    let file: String = filename(code)?;
    Ok(sources::to_generated(&file, line).unwrap_or(Ok(line)))
}

/// what the mappings behind a frame's names really are
///
/// two opcodes on the analysis's allow lists run nothing **only** when the
/// mapping behind them is an exact dict, and that is a property of the frame
/// rather than of the code — so it is read here and carried into the analysis
///
/// `moved` is which of the two questions the frame is being read for, and it
/// decides whether its unbound locals are read at all. at its own exit they
/// never matter — the move binds them — and reading them is one lookup through
/// the frame's locals proxy per local, each of which searches the names:
/// measured on 3.14, 5.2 ms of the 6.7 ms a function of 1500 statements took to
/// answer whether it could be restarted, at every stop it was on a stack
pub(crate) fn namespaces_of(
    frame: &Bound<'_, PyAny>,
    moved: bytecode::Moved,
) -> PyResult<bytecode::Namespaces> {
    let globals = frame.getattr("f_globals")?;
    let locals = frame.getattr("f_locals")?;
    // **both**, because a `LOAD_GLOBAL` that misses globals falls through to
    // builtins, and cpython's fast path needs the pair. reading only globals let
    // a plain-dict globals with a dict-subclass `__builtins__` through
    let builtins = frame.getattr("f_builtins")?;
    let globals_exact =
        globals.is_exact_instance_of::<PyDict>() && builtins.is_exact_instance_of::<PyDict>();
    let named = if globals.is_exact_instance_of::<PyDict>() {
        &builtins
    } else {
        &globals
    };
    Ok(bytecode::Namespaces {
        globals_exact,
        globals: named.get_type().name()?.extract()?,
        locals_exact: locals.is_exact_instance_of::<PyDict>(),
        // true when the frame's namespace **is** the global namespace, so a
        // write through it is a write the callee can read. a module body always
        // is; so is an `exec` given only a globals mapping, and a class body
        // whose `__prepare__` hands back `globals()` — measured on 3.13, 3.14
        // and 3.14t. a function is never one, because its locals are slots
        locals_are_globals: locals.is(&globals),
        locals: locals.get_type().name()?.extract()?,
        // read **before** anything moves, off the mappings the frame really
        // has. a name in none of them makes `LOAD_GLOBAL` raise `NameError`,
        // which is a forced exit injecting an exception rather than returning
        unresolvable: unresolvable_names(frame, &globals, &locals, &builtins)?,
        // read **before** anything moves. the move binds unbound locals to
        // `None` and leaves cells alone, so a cell that holds nothing now still
        // holds nothing after it
        unbound_cells: unbound_in(frame, &[Scope::Cell, Scope::Free])?,
        // read **before** anything moves, and only ever asked of the caller.
        // the move binds these to `None`, so at an exit they cannot raise
        // — in the caller's tail, which runs before any move, they can
        unbound_fasts: match moved {
            bytecode::Moved::First => None,
            bytecode::Moved::NotYet => Some(unbound_in(frame, &[Scope::Local])?),
        },
    })
}

/// the names of this frame's slots in `scopes` that hold nothing right now
///
/// one read of the frame per call, which is why the two callers pass a list
/// rather than filtering the same answer twice
fn unbound_in(frame: &Bound<'_, PyAny>, scopes: &[Scope]) -> PyResult<Vec<String>> {
    Ok(Place::of(frame)?
        .unbound_in(scopes)?
        .into_iter()
        .map(|(_, name)| name)
        .collect())
}

/// the names this frame's code looks up globally and its mappings do not hold
///
/// every name in `co_names` that is in neither the frame's locals mapping, its
/// globals, nor its builtins. `LOAD_GLOBAL` and `LOAD_NAME` raise `NameError`
/// for one of those, and the analysis has to know before it moves anything
///
/// `co_names` rather than the instructions, because it is the same list the
/// instructions index into and it is read once per frame instead of once per
/// candidate line
fn unresolvable_names(
    frame: &Bound<'_, PyAny>,
    globals: &Bound<'_, PyAny>,
    locals: &Bound<'_, PyAny>,
    builtins: &Bound<'_, PyAny>,
) -> PyResult<Vec<String>> {
    // **only when they are plain dicts**, and that is not an optimisation.
    // `contains` runs a mapping's own `__contains__`, which is the program's
    // code — asking would be running exactly what this exists to avoid. a
    // mapping that is not a plain dict is refused by the namespace gate anyway,
    // so there is nothing this answer could add
    if !globals.is_exact_instance_of::<PyDict>() || !builtins.is_exact_instance_of::<PyDict>() {
        return Ok(Vec::new());
    }
    // `f_locals` is deliberately consulted **only** when it is a plain dict.
    // every optimized frame's is a `FrameLocalsProxy`, which is not one — and a
    // function's `LOAD_GLOBAL` does not look at locals anyway. a module body's
    // locals *is* its globals, and a class body's is the namespace `LOAD_NAME`
    // reads first
    let namespace = locals.is_exact_instance_of::<PyDict>().then_some(locals);

    let names: Vec<String> = frame.getattr("f_code")?.getattr("co_names")?.extract()?;
    let mut unresolvable = Vec::new();
    for name in names {
        let mut known = globals.contains(&name)? || builtins.contains(&name)?;
        if let Some(namespace) = namespace {
            known = known || namespace.contains(&name)?;
        }
        if !known {
            unresolvable.push(name);
        }
    }
    Ok(unresolvable)
}

/// which kind of frame its driver sends into, when it is one of the three
///
/// all three are refused a restart, and for one reason rather than three:
/// `f_back` of such a frame is whoever **resumed** it, which need not be what
/// produced it — see [`Unrestartable::Suspendable`]
pub(crate) fn suspendable(code: &Bound<'_, PyAny>) -> PyResult<Option<Suspendable>> {
    let flags: u32 = code.getattr("co_flags")?.extract()?;
    Ok([
        (CO_GENERATOR, Suspendable::Generator),
        (CO_COROUTINE, Suspendable::Coroutine),
        (CO_ASYNC_GENERATOR, Suspendable::AsyncGenerator),
    ]
    .into_iter()
    .find(|(flag, _)| flags & flag != 0)
    .map(|(_, kind)| kind))
}

/// whether the interpreter keeps this code's names in slots of the frame
///
/// a module's and a class body's are in a mapping instead, which outlives a frame
/// that is run again
pub(crate) fn optimized(code: &Bound<'_, PyAny>) -> PyResult<bool> {
    let flags: u32 = code.getattr("co_flags")?.extract()?;
    Ok(flags & CO_OPTIMIZED != 0)
}

/// which of the names that held nothing before a jump hold `None` after it
///
/// read back out of the frame rather than predicted from the warning cpython
/// raises. the assertion is the invariant that makes the field's name true: if
/// a jump ever binds an unbound local to something other than `None`, a report
/// that called it `bound_to_none` would be a wrong statement about the program
fn bound_to_none(frame: &Bound<'_, PyAny>, unbound: &[(Scope, String)]) -> PyResult<Vec<String>> {
    let place = Place::of(frame)?;
    let mut bound = Vec::new();
    for (scope, name) in unbound {
        if let Held::Value(value) = place.read(*scope, name)? {
            assert!(
                value.is_none(),
                "cpython binds a frame's unbound locals to `None` when it jumps, \
                 and `{name}` came back holding {value}"
            );
            bound.push(name.clone());
        }
    }
    Ok(bound)
}

/// check that a frame that was moved is in its body
///
/// a move to before it is refused ahead of time, by working out cpython's choice. a frame
/// that is there all the same is one the interpreter can crash on
fn in_its_body(frame: &Bound<'_, PyAny>) -> PyResult<()> {
    let landed: u32 = frame.getattr("f_lasti")?.extract()?;
    let made = bytecode::made_at(&frame.getattr("f_code")?)?;
    assert!(
        made.is_none_or(|made| landed > made),
        "the walk of the frame's stack said a move would not go to where the call made the \
         generator, and it went to {landed}, with the generator made at {made:?}"
    );
    Ok(())
}

/// the breakpoints on the lines a restart passes over, which will not fire
///
/// the lines of the forced exit and the caller's line. an exit really executes — its
/// loads and its return run — and the interpreter does not announce the instruction a
/// jump lands on. it can announce the line again on the way, to the return or to the
/// call, and then `restarts::rewinding` passes over what is on it. one list rather
/// than two: what a client does with one is look it up
fn passed_over(
    code: &Bound<'_, PyAny>,
    exit_lines: &[u32],
    caller_code: &Bound<'_, PyAny>,
    call_line: u32,
) -> Vec<Arc<conditions::Plan>> {
    let on = |code: &Bound<'_, PyAny>, line| {
        crate::breakpoints::hit(code.as_ptr() as usize, line).unwrap_or_default()
    };
    let mut passing: Vec<_> = exit_lines.iter().flat_map(|line| on(code, *line)).collect();
    passing.extend(on(caller_code, call_line));
    passing.sort_unstable_by_key(|plan| plan.id);
    passing.dedup_by_key(|plan| plan.id);
    passing
}

/// bind this frame's unbound locals, so that cpython does not warn about it
///
/// `frame_lineno_set_impl` fills every NULL slot with `None` and raises a
/// `RuntimeWarning` naming how many it filled — into the **debuggee's** stderr,
/// about a move the program did not make. the end state is identical either way
/// and the client is told which names in [`Restarting::bound_to_none`], so the
/// warning was the debugger writing to the program's own output channel and
/// saying nothing new
///
/// slots only. an empty **cell** is a live cell object rather than a NULL slot,
/// so cpython does not bind one either, and binding one here would be a change
/// to the program cpython was never going to make
pub(crate) fn bind_the_unbound(
    python: Python<'_>,
    place: &Place<'_>,
    unbound: &[(Scope, String)],
) -> PyResult<()> {
    for (scope, name) in unbound.iter().filter(|(scope, _)| *scope == Scope::Local) {
        place.write(*scope, name, &python.None().into_bound(python))?;
    }
    Ok(())
}

/// what a forced exit from this frame does besides returning
///
/// both halves are about where the frame **is**, so both are read before it is
/// moved: after the move its offset is the exit and its locals have gone with it
fn what_dies_with_it(
    frame: &Bound<'_, PyAny>,
    code: &Bound<'_, PyAny>,
    place: &Place<'_>,
) -> PyResult<(bool, Vec<String>)> {
    let inside = bytecode::inside_a_block(code, frame.getattr("f_lasti")?.extract()?)?;
    Ok((inside, place.finalising()?))
}

/// whether releasing this value runs code of the program
///
/// nothing here runs code of the program, and that takes care: the MRO and
/// each class's dictionary are read off the type's slots, because reading them
/// as attributes is the metaclass's `__getattribute__`, and whether the value
/// is a suspended generator is decided by its exact type before any attribute
/// of it is read — `inspect.getgeneratorstate` reads `gi_running` off whatever
/// it is handed, which for an object of the program's is the program's own
/// `__getattr__`. see [`crate::storage`]
fn runs_as_it_dies(value: &Bound<'_, PyAny>) -> PyResult<bool> {
    for class in storage::mro(&value.get_type()) {
        if let Some(own) = storage::type_dict(&class)
            && own.contains("__del__")?
        {
            return Ok(true);
        }
    }
    // a generator that has **started and not finished** is closed when its last
    // reference goes, and closing throws `GeneratorExit` into it
    storage::suspended(value)
}

/// the stack as a client sees it: the python frames, with template frames over
///
/// a template frame goes immediately **above** the `Node.render_annotated`
/// frame that renders it, so depth zero at a template breakpoint is the
/// template line and the frame under it is the python that got there
fn stack_of(python: Python<'_>) -> PyResult<Vec<Slot<'_>>> {
    let frames = walk(python)?;
    let mut slots = Vec::with_capacity(frames.len());

    for frame in frames {
        // a node the parser did not build renders through the same frame and
        // has no file or line to be placed at, so it is the python frame alone
        if templates::is_render_frame(&frame)? {
            let (node, context) = templates::rendered(&frame)?;
            if let Some((file, line)) = templates::placed_in_template(&node)? {
                slots.push(Slot::Template {
                    node,
                    context,
                    python: u32::try_from(slots.len() + 1)
                        .expect("a stack is not four billion frames deep"),
                    file,
                    line,
                });
            }
        }
        slots.push(Slot::Python(frame));
    }
    Ok(slots)
}

/// walk the chain from the frame that stopped, stopping where the program was
/// entered from — see [`is_entry`]
fn walk(python: Python<'_>) -> PyResult<Vec<Bound<'_, PyAny>>> {
    let mut frames = Vec::new();
    // `None` on a thread with no python frame at all, whose stack is empty
    let mut current = innermost(python);

    while let Some(frame) = current {
        if is_entry(&frame)? {
            break;
        }
        let back = frame.getattr("f_back")?;
        frames.push(frame);
        current = (!back.is_none()).then_some(back);
    }
    Ok(frames)
}

/// whether each python frame of a stack is one restart frame would take up,
/// walking down it once
///
/// [`decide`] is what answers, asked exactly as [`Stopped::restart_frame`] asks
/// it with [`Again::Either`]. the one difference is how it is told about the
/// frames above: a restart hands it the frames and it asks each one, and this
/// asks each one **once**, as the walk passes it, and hands the answer down.
/// both ask the same [`inplace::leaves`] of the same frames in the same order, so
/// the two can only differ in which reason a refusal names, never in whether
/// there is one
///
/// a stack that could not be described because a frame's restart could not be
/// decided would be a debugger that cannot show where the program is, which is
/// far worse than a restart offered and then refused. so anything that raises
/// here — a program that has put `None` in `sys.modules["dis"]` is one — is
/// answered `true`, which is what DAP takes a frame to be when nothing is said,
/// and the restart itself then says what went wrong
struct Restartable {
    /// what asking the frames passed so far whether they could leave answered,
    /// or `None` when one of them could not be asked
    left: Option<Result<(), bpd_core::Unresettable>>,
    /// whether the next frame is the one the thread is executing
    innermost: bool,
    /// what the event the thread is held in permits
    stand: Stand,
}

/// what the event a thread is held in lets restart frame do, without the detail
///
/// the stack asks it of every frame and needs only which of the three rules
/// applies — see [`Stopped::restart_frame`]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stand {
    /// a line: every mechanism is open
    Line,
    /// an exception in flight: a frame can be retried through its caller
    InFlight,
    /// anywhere else: nothing moves
    Nowhere,
}

impl Stand {
    const fn of(held: &held::Inside) -> Self {
        match held {
            held::Inside::Line => Self::Line,
            held::Inside::InFlight { .. } => Self::InFlight,
            held::Inside::Unmovable(_) => Self::Nowhere,
        }
    }
}

impl Restartable {
    const fn new(stand: Stand) -> Self {
        Self {
            left: Some(Ok(())),
            innermost: true,
            stand,
        }
    }

    /// the answer for the next python frame down the stack
    ///
    /// the caller holds [`conditions::suppress`] around it
    fn next(&mut self, frame: &Bound<'_, PyAny>) -> bool {
        match self.stand {
            Stand::Line => {}
            // **false, and certainly.** cpython asks the thread's event and not
            // the frame, so every frame of the stack is refused for the same
            // reason — and the restart refuses it before reading anything
            Stand::Nowhere => return false,
            // the same function the retry asks, and anything that raises is
            // answered `true` for the reason the note above gives
            Stand::InFlight => {
                return frame
                    .getattr("f_code")
                    .and_then(|code| retryable(frame, &code))
                    .map_or(true, |decided| decided.is_ok());
            }
        }
        let innermost = std::mem::replace(&mut self.innermost, false);
        let decided = match &self.left {
            None => None,
            Some(left) => {
                let above = if innermost {
                    Above::Nothing
                } else {
                    Above::Asked(left)
                };
                frame
                    .getattr("f_code")
                    .and_then(|code| decide(frame, &code, &above, Again::Either, true))
                    .ok()
            }
        };
        // a frame below one that cannot leave cannot be reached, so once the
        // walk has met one it stops reading code objects for the rest of it
        if matches!(self.left, Some(Ok(()))) {
            self.left = inplace::leaves(frame, innermost, true).ok();
        }
        decided.is_none_or(|decided| decided.is_ok())
    }
}

/// read one stack entry's location
///
/// `restartable` is [`Restartable`]'s answer for a python frame and ignored for
/// a template one
fn describe(slot: &Slot<'_>, id: FrameId, restartable: bool) -> PyResult<Frame> {
    match slot {
        Slot::Python(frame) => {
            let code = frame.getattr("f_code")?;
            // a frame of generated python is reported as the `.by` line behind
            // it, with the location the interpreter really has carried beside
            // it. a frame the build did not generate — the standard library,
            // the `_by_runner.py` shim `by run` starts — comes back untouched,
            // because dressing one as basedpython would be inventing a source
            // file for it
            let at = sources::locate(filename(&code)?, line_now(frame)?);
            Ok(Frame {
                id,
                file: at.file,
                line: at.line,
                mapping: at.mapping,
                kind: FrameKind::Python {
                    function: code.getattr("co_qualname")?.extract()?,
                    first_line: code.getattr("co_firstlineno")?.extract()?,
                    restartable,
                },
            })
        }
        Slot::Template {
            node,
            python,
            file,
            line,
            ..
        } => {
            Ok(Frame {
                id,
                file: file.clone(),
                line: *line,
                // a django template is not compiled to python at all, so there
                // is no generated line for a source map to be about
                mapping: None,
                kind: FrameKind::Template {
                    node: node.get_type().getattr("__name__")?.extract()?,
                    python: FrameId {
                        stop: id.stop,
                        depth: *python,
                    },
                },
            })
        }
    }
}

/// the file and line one frame is at
///
/// what a [`StopReason`](bpd_core::StopReason) carries, for the one stop that is
/// not reported from a monitoring callback: a forked child is held in
/// `after_in_child`, where there is no event to have been handed a location by,
/// and the frame chain of the `os.fork()` caller is what says where it is
pub(crate) fn file_and_line(frame: &Bound<'_, PyAny>) -> PyResult<(String, u32)> {
    let file = filename(&frame.getattr("f_code")?)?;
    let line = line_now(frame)?;
    let at = sources::locate(file, line);
    Ok((at.file, at.line))
}

/// where one frame is, without a frame id — there is no stop behind it
///
/// what a thread bpd is **not** holding gets, because a frame id is a handle
/// that stays valid for a stop and a running thread's frame has no such promise
pub(crate) fn describe_where(frame: &Bound<'_, PyAny>) -> PyResult<Where> {
    let code = frame.getattr("f_code")?;
    // mapped like a frame is, and with nowhere to carry the generated location:
    // a `Where` is a sample of a thread bpd is not holding, and there is no
    // frame id on it to ask anything more about. it is the same location a
    // frame of the same code would report, which is what the rule asks for
    let at = sources::locate(filename(&code)?, line_now(frame)?);
    Ok(Where {
        file: at.file,
        line: at.line,
        function: code.getattr("co_qualname")?.extract()?,
    })
}

/// one pass over one scope
#[derive(Debug, Default)]
struct Read {
    entries: Vec<Entry>,
    unbound: Vec<String>,
    unreadable: Vec<String>,
    omitted: Vec<Omitted>,
    /// whether the byte budget ran out before the scope was finished
    exhausted: bool,
}

/// what a name turned out to be in a frame
#[derive(Debug)]
enum Held<'py> {
    /// it holds this
    Value(Bound<'py, PyAny>),
    /// it is a name of the frame and holds nothing yet
    Unbound,
    /// it is a name of the frame and the frame does not expose it
    Unreadable,
}

/// one frame, and the namespaces it reads and writes through
pub(crate) struct Place<'py> {
    globals: Bound<'py, PyAny>,
    locals: Bound<'py, PyAny>,
    optimized: bool,
    varnames: Vec<String>,
    cellvars: Vec<String>,
    freevars: Vec<String>,
}

impl<'py> Place<'py> {
    pub(crate) fn of(frame: &Bound<'py, PyAny>) -> PyResult<Self> {
        let code = frame.getattr("f_code")?;
        let flags: u32 = code.getattr("co_flags")?.extract()?;
        Ok(Self {
            globals: frame.getattr("f_globals")?,
            // PEP 667's write-through proxy on every interpreter bpd supports,
            // so this is the frame's own state rather than a copy of it — which
            // is what makes writing a local something the program observes
            locals: frame.getattr("f_locals")?,
            optimized: flags & CO_OPTIMIZED != 0,
            varnames: code.getattr("co_varnames")?.extract()?,
            cellvars: code.getattr("co_cellvars")?.extract()?,
            freevars: code.getattr("co_freevars")?.extract()?,
        })
    }

    /// the names a scope holds, or `None` when the scope is a whole namespace
    ///
    /// a module's or a class body's locals are a mapping rather than slots the
    /// compiler assigned, so there is no name list to read them one at a time
    fn names(&self, scope: Scope) -> Option<Vec<String>> {
        match scope {
            Scope::Local if self.optimized => Some(self.varnames.clone()),
            Scope::Local | Scope::Global => None,
            Scope::Cell => Some(self.cellvars.clone()),
            Scope::Free => Some(self.freevars.clone()),
        }
    }

    /// the mapping a whole-namespace scope reads
    fn namespace(&self, scope: Scope) -> Bound<'py, PyAny> {
        match scope {
            Scope::Global => self.globals.clone(),
            // for a module frame these are the same object, which is what
            // cpython says a module's local scope is
            Scope::Local | Scope::Cell | Scope::Free => self.locals.clone(),
        }
    }

    /// what the frame holds for a name of one of its own scopes
    fn read(&self, scope: Scope, name: &str) -> PyResult<Held<'py>> {
        let namespace = self.namespace(scope);
        match namespace.get_item(name) {
            Ok(value) => Ok(Held::Value(value)),
            Err(error) if error.is_instance_of::<PyKeyError>(namespace.py()) => {
                Ok(if self.optimized || scope == Scope::Global {
                    // the proxy raises this for a local that has not been
                    // assigned yet, which is a state and not an absence
                    Held::Unbound
                } else {
                    // a module or a class body has no deref storage in its
                    // namespace: a class body's free variables live in cells
                    // that only the function object holds
                    Held::Unreadable
                })
            }
            Err(error) => Err(error),
        }
    }

    /// the names of this frame's own slots that hold nothing right now
    ///
    /// only a frame whose locals are slots the compiler assigned has any: a
    /// module or a class body keeps its locals in a namespace mapping, where a
    /// name that is not there is absent rather than unbound, and cpython's jump
    /// binds nothing in one
    pub(crate) fn unbound(&self) -> PyResult<Vec<(Scope, String)>> {
        self.unbound_in(&[Scope::Local, Scope::Cell, Scope::Free])
    }

    /// [`Place::unbound`], of only the scopes asked about
    ///
    /// each name is a lookup through the locals proxy, and a frame's cells are a
    /// handful where its locals can be hundreds — so a question about the cells
    /// does not read the locals to throw them away
    fn unbound_in(&self, scopes: &[Scope]) -> PyResult<Vec<(Scope, String)>> {
        if !self.optimized {
            return Ok(Vec::new());
        }

        let mut unbound = Vec::new();
        for (scope, names) in [
            (Scope::Local, &self.varnames),
            (Scope::Cell, &self.cellvars),
            (Scope::Free, &self.freevars),
        ] {
            if !scopes.contains(&scope) {
                continue;
            }
            for name in names {
                if matches!(self.read(scope, name)?, Held::Unbound) {
                    unbound.push((scope, name.clone()));
                }
            }
        }
        Ok(unbound)
    }

    /// the names this frame holds whose values run code of the program as it dies
    ///
    /// a type that defines `__del__` anywhere in its mro, or a **suspended**
    /// generator, coroutine or async generator — closing one throws
    /// `GeneratorExit` into it, which runs its `finally` and the `__exit__` of
    /// any `with` inside it
    ///
    /// nothing here runs code of the program. `type(value)` is a slot read,
    /// and so are the MRO and each class's dictionary — see [`runs_as_it_dies`]
    /// for why they are not read as attributes. asking
    /// `hasattr(value, "__del__")` would run a `__getattr__`, which is the one
    /// thing this must not do
    ///
    /// only a frame that keeps its names in slots is scanned. a module or class
    /// body reads through a mapping that may be the program's own code, and
    /// those are refused before this runs — they have no caller
    fn finalising(&self) -> PyResult<Vec<String>> {
        if !self.optimized {
            return Ok(Vec::new());
        }
        let mut found = Vec::new();
        for scope in [Scope::Local, Scope::Cell, Scope::Free] {
            let names = match scope {
                Scope::Local => &self.varnames,
                Scope::Cell => &self.cellvars,
                Scope::Free => &self.freevars,
                Scope::Global => continue,
            };
            for name in names {
                let Held::Value(value) = self.read(scope, name)? else {
                    continue;
                };
                if runs_as_it_dies(&value)? && !found.iter().any(|had| had == name) {
                    found.push(name.clone());
                }
            }
        }
        Ok(found)
    }

    /// every scope of this frame that holds `name`
    fn scopes_holding(&self, name: &str) -> PyResult<Vec<Scope>> {
        let mut holding = Vec::new();
        let named = |names: &[String]| names.iter().any(|held| held == name);

        if if self.optimized {
            named(&self.varnames)
        } else {
            self.locals.contains(name)?
        } {
            holding.push(Scope::Local);
        }
        if named(&self.cellvars) {
            holding.push(Scope::Cell);
        }
        if named(&self.freevars) {
            holding.push(Scope::Free);
        }
        if self.globals.contains(name)? {
            holding.push(Scope::Global);
        }
        Ok(holding)
    }

    /// whether a write to this scope is a write the program will see
    const fn writable(&self, scope: Scope) -> bool {
        match scope {
            Scope::Local | Scope::Global => true,
            // on an optimized frame the proxy writes into the cell itself. on
            // anything else the cell is not reachable from the frame, and
            // writing the name into the namespace would leave a value the
            // compiled code never reads
            Scope::Cell | Scope::Free => self.optimized,
        }
    }

    /// write a name of a scope the frame really has
    fn write(&self, scope: Scope, name: &str, value: &Bound<'py, PyAny>) -> PyResult<()> {
        match scope {
            Scope::Global => self.globals.set_item(name, value),
            Scope::Local | Scope::Cell | Scope::Free => self.locals.set_item(name, value),
        }
    }

    /// evaluate an expression against this frame's own namespaces
    ///
    /// `f_locals` is what is handed over rather than one scope of it, because
    /// this is the one place the merged mapping is the right answer: it is what
    /// `LOAD_NAME` sees, and resolving a name any other way is how a debugger
    /// reads a variable from the wrong scope
    ///
    /// with `statements`, text that does not compile as an expression is
    /// compiled as statements and run in the same two namespaces, and the answer
    /// is `None`. an expression is still evaluated as one first, so `x` answers
    /// `x` and only `x = 1` runs as an assignment — which is pydevd's order. a
    /// write to a local goes through `f_locals`, which since cpython 3.13 is
    /// the frame's own (PEP 667) rather than a copy that is thrown away
    fn evaluate(
        &self,
        python: Python<'py>,
        expression: &str,
        statements: bool,
    ) -> PyResult<Bound<'py, PyAny>> {
        // the program's own code runs here, so this thread's breakpoints are
        // held off for the same reason a condition holds them off: a stop
        // inside an expression of the debugger's would be a stop whose stack is
        // half debugger
        let _suppressed = conditions::suppress();
        let code = match events::compile_expression(python, expression, "<bpd evaluation>") {
            Ok(code) => code,
            Err(error)
                if statements
                    && error.is_instance_of::<pyo3::exceptions::PySyntaxError>(python) =>
            {
                // the error the statements raise is the one reported, because
                // the text was asked to be statements: a half-written `for`
                // is a mistake in a `for`, not in an expression
                let code = events::compile_statements(python, expression, "<bpd evaluation>")?;
                events::execute(python, &code, &self.globals, &self.locals)?;
                return Ok(python.None().into_bound(python));
            }
            Err(error) => return Err(error),
        };
        events::evaluate(python, &code, &self.globals, &self.locals)
    }
}
