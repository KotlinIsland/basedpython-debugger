//! every code object the program has, and the line table of each
//!
//! PEP 669 has no "code object created" event, so there is no notification to
//! subscribe to. the only way to see every code object — including ones `exec`
//! builds long after the program started — is a global `PY_START` that
//! registers each one the first time it is called and then returns `DISABLE`
//!
//! that alone is not enough to bind a breakpoint, because a code object that
//! has never been called has never fired anything. what closes the gap is that
//! a module's code object holds its functions, its classes, its lambdas and its
//! generator expressions in `co_consts`, recursively. registering the module
//! gives the whole tree, and binding walks it

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::RwLock;

use pyo3::prelude::*;
use pyo3::types::{PyDict, PyList, PyTuple};

use crate::files::{self, FileId};

/// what the program has compiled so far
#[derive(Debug)]
struct Registry {
    /// the code objects seen at `PY_START`, by their own `co_filename`
    ///
    /// only files that identify on disk are kept. code from a zip archive, a
    /// frozen module or a string handed to `exec` can never be the target of a
    /// breakpoint — bpd binds to files it can identify — so retaining it would
    /// be a leak that grows with every `exec` a program performs
    roots: BTreeMap<String, Vec<Py<PyAny>>>,

    /// what each distinct `co_filename` resolves to, worked out once
    resolved: BTreeMap<String, Result<FileId, String>>,

    /// the filenames that turned out to be the same file
    by_id: BTreeMap<FileId, BTreeSet<String>>,

    /// the addresses of the code objects in `roots`
    ///
    /// `restart_events` re-enables `PY_START` everywhere, so a code object is
    /// offered again after every breakpoint change. an address is a sound key
    /// here only because `roots` holds a strong reference to everything in this
    /// set, which is what stops the allocator handing the same address to a
    /// different code object
    retained: BTreeSet<usize>,

    /// the files whose own module-level code object has been registered
    ///
    /// binding walks down from the roots, so the whole tree is only reachable
    /// when the module is one of them. see [`whole_file_seen`]
    whole: BTreeSet<FileId>,

    /// for each file binding has walked, the address of every code object the
    /// last walk reached
    ///
    /// what tells a root that is new code from one that is not. a function is
    /// registered the first time it is called, and it was already reached
    /// through its module; a module compiled **again** under a file that is
    /// already loaded — `importlib.reload`, `runpy` over a file that was
    /// imported, an `exec` of the file's text under its name — is a tree no walk
    /// has seen, and the bindings were worked out without it. see
    /// [`Registered::Again`]. an address is a sound key for the reason it is in
    /// `retained`: every code object a walk reaches is held by a root
    walked: BTreeMap<FileId, BTreeSet<usize>>,

    /// the files the agent took a census of when it attached to a program
    /// already running — see [`take_census`]
    ///
    /// for one of these the census registered every function, generator and
    /// frame of the file that existed then, and [`register`] has seen every
    /// code object of it run since. so a code object of the file that none of
    /// those reaches is one nothing in the program holds, and it is what lets
    /// [`recompiled`] answer for a file whose module body ran before bpd did
    census: BTreeSet<FileId>,
}

/// what registering a code object found
#[derive(Debug)]
pub(crate) enum Registered {
    /// the first code object seen under a filename naming a real file: the
    /// moment a breakpoint's answer can change from "that module is not
    /// loaded" to a binding
    First(FileId),
    /// a code object of a file binding has already walked, which that walk did
    /// not reach: code compiled from the file again, whose lines the bindings
    /// were worked out without
    Again(FileId),
    /// nothing a binding could change for
    Known,
}

impl Registry {
    const fn new() -> Self {
        Self {
            roots: BTreeMap::new(),
            resolved: BTreeMap::new(),
            by_id: BTreeMap::new(),
            retained: BTreeSet::new(),
            whole: BTreeSet::new(),
            walked: BTreeMap::new(),
            census: BTreeSet::new(),
        }
    }
}

static REGISTRY: RwLock<Registry> = RwLock::new(Registry::new());

fn read() -> std::sync::RwLockReadGuard<'static, Registry> {
    REGISTRY
        .read()
        .expect("the code registry lock is only held for map operations, which do not panic")
}

fn write() -> std::sync::RwLockWriteGuard<'static, Registry> {
    REGISTRY
        .write()
        .expect("the code registry lock is only held for map operations, which do not panic")
}

/// record a code object the interpreter is about to run, and say whether a
/// breakpoint's answer can have changed with it
pub(crate) fn register(code: &Bound<'_, PyAny>) -> PyResult<Registered> {
    let attribute = code.getattr("co_filename")?;
    // borrowed, not copied: this runs once per code object in the program, and
    // the answer for a filename that is already known is a lookup and nothing
    // else. one that is not utf-8 is spelled as `frames::filename` spells it
    let filename: Cow<'_, str> = match attribute.extract() {
        Ok(filename) => filename,
        Err(_) => Cow::Owned(crate::frames::filename(code)?),
    };
    let address = code.as_ptr() as usize;

    // the second attribute this path reads, and it buys the invariant that
    // `units_for` depends on: a module's code object is the root of the whole
    // tree, and one that is *not* a module reaches only what is under it
    let attribute = code.getattr("co_qualname")?;
    let qualname: Cow<'_, str> = attribute.extract()?;
    let is_module = qualname == "<module>";

    let mut registry = write();
    match registry.resolved.get(&*filename).cloned() {
        Some(Err(_)) => return Ok(Registered::Known),
        Some(Ok(id)) => {
            let mut registered = Registered::Known;
            if registry.retained.insert(address) {
                registry
                    .roots
                    .get_mut(&*filename)
                    .expect("a filename that resolved was given a roots entry when it resolved")
                    .push(code.clone().unbind());
                if registry
                    .walked
                    .get(&id)
                    .is_some_and(|reached| !reached.contains(&address))
                {
                    registered = Registered::Again(id.clone());
                }
            }
            if is_module {
                registry.whole.insert(id);
            }
            return Ok(registered);
        }
        None => {}
    }

    let identity = files::identify(Path::new(&*filename));
    let filename = filename.into_owned();
    let newly = match &identity {
        Ok(id) => {
            registry
                .roots
                .insert(filename.clone(), vec![code.clone().unbind()]);
            registry.retained.insert(address);
            registry
                .by_id
                .entry(id.clone())
                .or_default()
                .insert(filename.clone());
            if is_module {
                registry.whole.insert(id.clone());
            }
            Registered::First(id.clone())
        }
        Err(_) => Registered::Known,
    };
    registry.resolved.insert(filename, identity);
    Ok(newly)
}

/// whether the file's own module-level code object has been registered
///
/// binding walks **down** from the roots registered for a file, so a root that
/// is not the module reaches only the code objects nested inside it. the union
/// of executable lines is then a subset of the file's, and every answer taken
/// from it is wrong in a way that looks right: a breakpoint moves past the line
/// it should have landed on, a line that belongs to two code objects is armed
/// in one of them, and a refusal names a last executable line that is not the
/// file's last
///
/// the only way to reach that state is a code object first run **inside a
/// monitoring callback** — a module a breakpoint's condition imports — because
/// the interpreter does not report `PY_START` while a tool is already in a
/// callback. it is measured in
/// `the_interpreter_does_not_report_an_event_raised_from_inside_a_callback`
pub(crate) fn whole_file_seen(wanted: &FileId) -> bool {
    read().whole.contains(wanted)
}

/// whether the interpreter has compiled anything under exactly this filename
///
/// the difference between "you typed a path that does not exist" and "that code
/// is real but does not come from the filesystem"
pub(crate) fn loaded_under(filename: &str) -> bool {
    read().resolved.contains_key(filename)
}

/// one code object, with everything binding needs to know about it
#[derive(Debug)]
pub(crate) struct Unit {
    /// the code object itself, which is what `set_local_events` is given
    pub(crate) code: Py<PyAny>,
    /// `co_qualname`
    pub(crate) qualname: String,
    /// `co_firstlineno`
    pub(crate) first_line: u32,
    /// every executable line, and the first instrumentable offset for each
    pub(crate) lines: BTreeMap<u32, u32>,
    /// the line its frames start on, which is the line of its `RESUME` when
    /// that has one — 3.15 gives a generator expression's none
    ///
    /// `None` for a module, whose `RESUME` cpython puts on line 0
    pub(crate) starts_on: Option<u32>,
    /// whether this is code the program holds, rather than code bpd compiled
    /// from the file to see its whole structure — see [`recompiled`]. only a
    /// live unit is ever armed
    pub(crate) live: bool,
}

/// every code object compiled from the file with this identity
///
/// the walk starts at the roots registered for that file and descends through
/// `co_consts`. a code object is kept only if its **own** `co_filename` is that
/// same file — normally every descendant's is, but `CodeType.replace` can give
/// a code object a filename its children do not share, and binding a child to a
/// file it does not belong to would be exactly the quiet wrongness this project
/// refuses
pub(crate) fn units_for(python: Python<'_>, wanted: &FileId) -> PyResult<Vec<Unit>> {
    // the roots are copied out and the lock released before any python is
    // touched, so the registry is never held across a call into the interpreter
    let roots: Vec<Py<PyAny>> = {
        let registry = read();
        let Some(filenames) = registry.by_id.get(wanted) else {
            return Ok(Vec::new());
        };
        filenames
            .iter()
            .filter_map(|filename| registry.roots.get(filename))
            .flatten()
            .map(|code| code.clone_ref(python))
            .collect()
    };

    let mut seen = BTreeSet::new();
    let mut found = Vec::new();
    for root in &roots {
        let root = root.bind(python).clone();
        let code_type = root.get_type().into_any();
        descend(&root, &code_type, &mut seen, &mut found)?;
    }
    write().walked.insert(wanted.clone(), seen);

    let mut units = Vec::with_capacity(found.len());
    for (filename, unit) in found {
        if identity_of(&filename).as_ref() == Ok(wanted) {
            units.push(unit);
        }
    }
    Ok(units)
}

/// forget everything registered for a file and register this tree instead
///
/// what a code replacement leaves behind. the roots for a file are the code
/// objects the interpreter has run from it, and after a replacement every live
/// function of that file runs the **new** tree — so the old roots describe code
/// nothing will execute, and a breakpoint bound through them would be armed on a
/// code object no thread will ever reach. binding walks down from the roots, so
/// swapping the root is the whole of it
///
/// the addresses go with the objects. `retained` is what stops the allocator
/// handing one code object's address to another, and it is only sound while
/// `roots` holds the reference — so an address whose object is being dropped
/// here has to be forgotten in the same breath, or a code object that later
/// lands on it would be taken for one that is already registered
///
/// `whole` is left alone: the module-level code object of that file is exactly
/// what is being put in
pub(crate) fn adopt(
    python: Python<'_>,
    wanted: &FileId,
    module: &Bound<'_, PyAny>,
) -> PyResult<()> {
    let filename: String = crate::frames::filename(module)?;
    debug_assert_eq!(
        module.getattr("co_qualname")?.extract::<String>()?,
        "<module>",
        "a file's root is its module-level code object, and binding walks down \
         from it"
    );

    let mut registry = write();
    let filenames: Vec<String> = registry
        .by_id
        .get(wanted)
        .map(|filenames| filenames.iter().cloned().collect())
        .unwrap_or_default();

    let mut dropped = Vec::new();
    for name in filenames {
        if let Some(roots) = registry.roots.remove(&name) {
            for root in &roots {
                registry.retained.remove(&(root.as_ptr() as usize));
            }
            dropped.push(roots);
        }
    }

    registry.retained.insert(module.as_ptr() as usize);
    registry
        .roots
        .insert(filename.clone(), vec![module.clone().unbind()]);
    registry
        .by_id
        .entry(wanted.clone())
        .or_default()
        .insert(filename.clone());
    registry.resolved.insert(filename, Ok(wanted.clone()));
    registry.whole.insert(wanted.clone());
    // the addresses of the dropped tree are about to be free for the allocator
    // to hand out again, so what was walked is forgotten with them. the
    // re-binding that follows a replacement walks the tree put in
    registry.walked.remove(wanted);
    drop(registry);

    // outside the lock, because dropping the last reference to a code object
    // runs the deallocator, and the registry must never be held over the
    // interpreter. bound rather than dropped as a `Py`, so the decref happens
    // here rather than being queued for whenever the GIL is next taken — the
    // address has already been forgotten, and an object still alive after that
    // is one the registry could see twice
    for roots in dropped {
        for root in roots {
            drop(root.into_bound(python));
        }
    }
    Ok(())
}

/// the identity of a file a module was loaded from, recorded so that a
/// breakpoint naming it finds it
///
/// only `register` writes `resolved`, because a filename resolved there is
/// one with a `roots` entry, and `register` relies on that the next time code
/// of the file runs. a module that defines no function — a module of settings
/// — has no code the census can register, and recording it as resolved killed
/// the program the moment it was reloaded: `register` found the filename
/// resolved and no `roots` entry for it
fn identity_of(filename: &str) -> Result<FileId, String> {
    let identity = files::identify(Path::new(filename));
    if let Ok(id) = &identity {
        write()
            .by_id
            .entry(id.clone())
            .or_default()
            .insert(filename.to_string());
    }
    identity
}

/// collect a code object and everything nested inside it
fn descend(
    code: &Bound<'_, PyAny>,
    code_type: &Bound<'_, PyAny>,
    seen: &mut BTreeSet<usize>,
    found: &mut Vec<(String, Unit)>,
) -> PyResult<()> {
    if !seen.insert(code.as_ptr() as usize) {
        return Ok(());
    }
    found.push(inspect(code)?);

    for item in code.getattr("co_consts")?.try_iter()? {
        let item = item?;
        if item.is_instance(code_type)? {
            descend(&item, code_type, seen, found)?;
        }
    }
    Ok(())
}

/// read one code object's line table
fn inspect(code: &Bound<'_, PyAny>) -> PyResult<(String, Unit)> {
    let filename: String = crate::frames::filename(code)?;
    let qualname: String = code.getattr("co_qualname")?.extract()?;
    let first_line: u32 = code.getattr("co_firstlineno")?.extract()?;

    let mut lines: BTreeMap<u32, u32> = BTreeMap::new();
    let mut starts_on = None;
    for entry in code.call_method0("co_lines")?.try_iter()? {
        let (start, _end, line): (u32, u32, Option<u32>) = entry?.extract()?;

        // the table is in offset order, and what cpython puts before the
        // `RESUME` is on its line or on none — see
        // `the_first_line_a_line_table_gives_is_the_one_the_frame_starts_on`
        starts_on = starts_on.or(line);

        // an entry with no line is bytecode the compiler could not attribute to
        // one. line 0 is cpython's way of saying the same thing for a module's
        // leading `RESUME` — source lines are 1-based, so 0 is not one of them
        let Some(line) = line.filter(|line| *line > 0) else {
            continue;
        };

        // one line covers several offsets, and the breakpoint goes on the
        // first: a stop at any of the others would land mid-statement
        lines
            .entry(line)
            .and_modify(|first| *first = (*first).min(start))
            .or_insert(start);
    }

    Ok((
        filename,
        Unit {
            code: code.clone().unbind(),
            qualname,
            first_line,
            lines,
            starts_on: starts_on.filter(|line| *line > 0),
            live: true,
        },
    ))
}

/// register the code of a program that was running before the agent arrived
///
/// `PY_START` sees code the first time it runs **after** the agent armed it,
/// so everything the program already holds is found here instead: the code of
/// every function, generator, coroutine and async generator, and of every
/// frame on every thread's stack. functions rather than code objects, because
/// the gil build's collector does not track code objects and the free-threaded
/// one does — measured — and a census that saw different things on the two
/// builds would bind breakpoints differently on them. every function is a
/// collected object on both
///
/// **unless the program froze it.** `gc.freeze()` moves everything into a
/// generation `gc.get_objects()` does not list, which is what a pre-forking
/// server does before it forks. so when anything is frozen the census also
/// walks everything reachable from what the collector lists, from
/// `sys.modules` and from every frame, through `gc.get_referents` — which is
/// each type's own traversal and runs nothing the program defined. a frozen
/// function reachable from none of those is held by nothing python can name —
/// a C extension's static at most — and is not seen
///
/// and every template django holds a parse of, when django is loaded — see
/// [`crate::templates::census`]
///
/// and every file a loaded module came from, whether or not any of its code
/// is still held: a module that defines no function has run all of its code by
/// the time bpd arrives, and it was loaded all the same
///
/// **none of the program's code runs.** a type is read off the object itself
/// — `Py_TYPE` — and never through `isinstance`, which asks the object for its
/// `__class__`: django's `LazyObject` answers that by evaluating what it
/// wraps. and a module's `__file__` is read from its `__dict__`, because a
/// module `importlib.util.LazyLoader` made runs its whole body on the first
/// attribute read through it. the four kinds looked for cannot be subclassed,
/// so an exact type check is every instance of them
pub(crate) fn take_census(python: Python<'_>) -> PyResult<()> {
    let types = crate::stdlib::types(python)?;
    let held_by = [
        (types.getattr("FunctionType")?, "__code__"),
        (types.getattr("GeneratorType")?, "gi_code"),
        (types.getattr("CoroutineType")?, "cr_code"),
        (types.getattr("AsyncGeneratorType")?, "ag_code"),
    ];
    let gc = crate::stdlib::gc(python)?;
    let modules = PyModule::import(python, "sys")?
        .getattr("modules")?
        .cast_into::<PyDict>()?;

    let mut frames = Vec::new();
    for (_, frame) in crate::events::current_frames(python)?
        .cast_into::<PyDict>()?
        .iter()
    {
        let mut frame = frame;
        while !frame.is_none() {
            let back = frame.getattr("f_back")?;
            frames.push(frame);
            frame = back;
        }
    }

    let mut objects: Vec<Bound<'_, PyAny>> = gc
        .call_method0("get_objects")?
        .cast_into::<PyList>()?
        .iter()
        .collect();
    let frozen: usize = gc.call_method0("get_freeze_count")?.extract()?;
    if frozen > 0 {
        objects = reachable(&gc, objects, &modules, &frames)?;
    }

    // django's `Template` can be subclassed, so its instances are every
    // object whose type has it in its mro. `is_subclass` against a class whose
    // metaclass is `type` itself is `PyType_IsSubtype`, a walk of `tp_mro` in
    // C, and asks the object nothing
    let template = crate::templates::census(python)?;
    let mut templates = Vec::new();
    let mut found = Vec::new();
    for object in &objects {
        let kind = object.get_type();
        for (held, attribute) in &held_by {
            if kind.is(held) {
                found.push(object.getattr(*attribute)?);
            }
        }
        if let Some(template) = &template
            && kind.is_subclass(template)?
        {
            templates.push(object.clone());
        }
    }
    for frame in &frames {
        found.push(frame.getattr("f_code")?);
    }

    let mut files = BTreeSet::new();
    for code in &found {
        if let Registered::First(id) | Registered::Again(id) = register(code)? {
            files.insert(id);
        }
        let filename: String = crate::frames::filename(code)?;
        if let Ok(id) = identity_of(&filename) {
            files.insert(id);
        }
    }
    for (_, module) in modules.iter() {
        let Ok(module) = module.cast_into::<PyModule>() else {
            continue;
        };
        if let Some(file) = module.dict().get_item("__file__")?
            && let Ok(file) = file.extract::<String>()
            && let Ok(id) = identity_of(&file)
        {
            files.insert(id);
        }
    }

    write().census.extend(files);
    // no breakpoint is set yet, so a template's file has no breakpoint for it
    // to change the answer of
    for template in &templates {
        crate::templates::seen(python, template)?;
    }
    Ok(())
}

/// everything reachable from `listed`, `sys.modules` and `frames`
///
/// through `gc.get_referents`, a batch at a time, each object once by its
/// address. what is held here is held for the length of the census only
fn reachable<'py>(
    gc: &Bound<'py, PyModule>,
    listed: Vec<Bound<'py, PyAny>>,
    modules: &Bound<'py, PyDict>,
    frames: &[Bound<'py, PyAny>],
) -> PyResult<Vec<Bound<'py, PyAny>>> {
    const BATCH: usize = 4096;

    let mut seen = BTreeSet::new();
    let mut every = Vec::new();
    let mut next = Vec::new();
    let roots = listed
        .into_iter()
        .chain(std::iter::once(modules.clone().into_any()))
        .chain(frames.iter().cloned());
    for object in roots {
        if seen.insert(object.as_ptr() as usize) {
            next.push(object.clone());
            every.push(object);
        }
    }
    while !next.is_empty() {
        let batch: Vec<_> = next.drain(..next.len().min(BATCH)).collect();
        let referents = gc
            .call_method1("get_referents", PyTuple::new(gc.py(), batch)?)?
            .cast_into::<PyList>()?;
        for object in referents.iter() {
            if seen.insert(object.as_ptr() as usize) {
                next.push(object.clone());
                every.push(object);
            }
        }
    }
    Ok(every)
}

/// whether the census covered this file — see [`take_census`]
pub(crate) fn in_census(wanted: &FileId) -> bool {
    read().census.contains(wanted)
}

/// a whole view of a file the census covered, from the file itself
#[derive(Debug)]
pub(crate) enum Recompiled {
    /// every code object the file compiles to now, with the live one in place
    /// of each the program holds. one the program does not hold is a body that
    /// ran before bpd arrived and will not run again
    Whole(Vec<Unit>),
    /// a live code object of the file is not one the file compiles to now
    Changed {
        /// its `co_qualname`
        qualname: String,
        /// its `co_firstlineno`
        first_line: u32,
    },
    /// the file could not be read, or does not compile
    Unreadable(String),
}

/// a code object and every one nested in it, each with its location table as
/// cpython keeps it without columns
///
/// what a program loads from a `.pyc` written under `-X no_debug_ranges` has
/// no columns, even in a program running with them, while the file compiled
/// again in that program has them — `remove_column_info` in
/// `Objects/codeobject.c`. a live code object that is its own image here has
/// none to compare, and is held against the tree's images: equal there is
/// equal in everything but the columns, which is every instruction on the
/// same line. one that has columns is held against the tree as it is
fn without_columns<'py>(
    code: &Bound<'py, PyAny>,
    kind: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let python = code.py();
    let mut constants = Vec::new();
    for constant in code.getattr("co_consts")?.try_iter()? {
        let constant = constant?;
        constants.push(if constant.get_type().is(kind) {
            without_columns(&constant, kind)?
        } else {
            constant
        });
    }
    let table: Vec<u8> = code.getattr("co_linetable")?.extract()?;
    let keywords = PyDict::new(python);
    keywords.set_item("co_consts", PyTuple::new(python, constants)?)?;
    keywords.set_item(
        "co_linetable",
        pyo3::types::PyBytes::new(python, &crate::linetable::without_columns(&table)),
    )?;
    code.call_method("replace", (), Some(&keywords))
}

/// the file compiled the way the import system compiles it, and the live code
/// held against it
///
/// `compile(source, filename, "exec", dont_inherit=True, optimize=-1)` is
/// `SourceLoader.source_to_code`. the tree it gives is the file's whole
/// structure **only if it is the structure the program is running**, which is
/// asked of every live code object: each has to equal one in the tree. code
/// equality is the bytecode, the constants, the names and the line table —
/// measured equal between an imported, called and instrumented function and
/// the same file compiled again, on 3.14, 3.14t and 3.15 — but for one loaded
/// without columns, which [`without_columns`] is for. one that equals nothing
/// is code from another text of the file, and the file has changed since the
/// program loaded it
///
/// the units handed in are the live ones [`units_for`] walked; what comes back
/// is the tree's, each one the program holds replaced by every live code
/// object equal to it — a module imported twice holds two
pub(crate) fn recompiled(
    python: Python<'_>,
    wanted: &FileId,
    live: Vec<Unit>,
) -> PyResult<Recompiled> {
    let filename = {
        let registry = read();
        registry
            .by_id
            .get(wanted)
            .and_then(|filenames| filenames.iter().next().cloned())
            .expect("a file the census covered was identified under a filename")
    };
    let source = match std::fs::read(&filename) {
        Ok(source) => source,
        Err(error) => {
            return Ok(Recompiled::Unreadable(format!(
                "reading it failed: {error}"
            )));
        }
    };

    let compile = PyModule::import(python, "builtins")?.getattr("compile")?;
    let arguments = PyDict::new(python);
    arguments.set_item("dont_inherit", true)?;
    arguments.set_item("optimize", -1)?;
    let module = match compile.call(
        (
            pyo3::types::PyBytes::new(python, &source),
            &filename,
            "exec",
        ),
        Some(&arguments),
    ) {
        Ok(module) => module,
        Err(error) => {
            return Ok(Recompiled::Unreadable(format!(
                "it does not compile now: {}",
                error.value(python)
            )));
        }
    };

    let mut seen = BTreeSet::new();
    let mut compiled = Vec::new();
    descend(
        &module,
        &module.get_type().into_any(),
        &mut seen,
        &mut compiled,
    )?;

    // compiled code object -> its place in `compiled`, looked up by equality
    let places = PyDict::new(python);
    for (place, (_, unit)) in compiled.iter().enumerate() {
        places.set_item(unit.code.bind(python), place)?;
    }

    // the same, each with no columns anywhere in it, made only when a live code
    // object has none — see [`without_columns`]
    let mut bare_places = None;
    let kind = module.get_type().into_any();

    let mut held: Vec<Vec<Unit>> = (0..compiled.len()).map(|_| Vec::new()).collect();
    for unit in live {
        let code = unit.code.bind(python);
        let mut place = places.get_item(code)?;
        if place.is_none() {
            let bare = without_columns(code, &kind)?;
            if bare.eq(code)? {
                let bare_places = match &bare_places {
                    Some(bare_places) => bare_places,
                    None => {
                        let made = PyDict::new(python);
                        for (at, (_, compiled)) in compiled.iter().enumerate() {
                            made.set_item(without_columns(compiled.code.bind(python), &kind)?, at)?;
                        }
                        bare_places.insert(made)
                    }
                };
                place = bare_places.get_item(&bare)?;
            }
        }
        let Some(place) = place else {
            return Ok(Recompiled::Changed {
                qualname: unit.qualname,
                first_line: unit.first_line,
            });
        };
        held[place.extract::<usize>()?].push(unit);
    }

    let mut units = Vec::with_capacity(compiled.len());
    for ((_, unit), live) in compiled.into_iter().zip(held) {
        if live.is_empty() {
            units.push(Unit {
                live: false,
                ..unit
            });
        } else {
            units.extend(live);
        }
    }
    Ok(Recompiled::Whole(units))
}
