//! breakpoints on the use of an attribute, rather than on a line
//!
//! a breakpoint with an access is resolved like any other — off the code
//! objects of its file, see [`crate::breakpoints`] — but to a **declaration**:
//! the names its line gives a class, and the class. this module is what then
//! finds the uses
//!
//! ## how a use is seen
//!
//! cpython has no event for an attribute access, and every one python code makes
//! is an instruction: `LOAD_ATTR`, `LOAD_SUPER_ATTR`, `STORE_ATTR` or
//! `DELETE_ATTR`, with the name in it. so the code that names a watched
//! attribute has `INSTRUCTION` armed on it, and nothing else in the process does.
//! what the instruction uses the attribute **on** is the top of the operand
//! stack, read the way a move reads it — see [`crate::interpframe`]
//!
//! ## which code
//!
//! a code object is looked at as a frame of it is **entered** — by a call, a
//! resumption or a `throw()` — and not by walking what is loaded: a dataclass's
//! `__init__` is compiled from a string and belongs to no file, and it is where
//! every one of its fields is first written. a frame already running when the
//! breakpoint is set entered before anyone was looking, so the code of every
//! frame on every stack is looked at then. arming from inside the entering event
//! covers that very call: measured on 3.13, 3.14, 3.14t, 3.15 and 3.15t
//!
//! ## what it costs
//!
//! an instruction of armed code that uses no watched name answers `DISABLE`, so
//! it is offered once. one that uses the name on some unrelated object is never
//! forgotten, because the next pass may use it on a watched one
//! — and neither is the line it begins, when it begins one: see [`local`]
//!
//! ## which class
//!
//! a name says nothing on its own — half a program's classes have a `name`. an
//! access counts when looking the name up on the object goes through the class
//! that declared it: the class is in the MRO, and no class ahead of it has the
//! name in its own namespace. none of that runs the program's code — see
//! [`crate::storage`]. [`Target::recognises`] says how a class is known to be
//! the one the file declares

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use bpd_core::{AccessKind, Accessed, Binding, Detail, Found, Owner, Unbound, WatchAccess};
use pyo3::ffi;
use pyo3::prelude::*;
use pyo3::types::{
    PyDict, PyFunction, PyInt, PyModule, PyString, PyTuple, PyType, PyWeakrefReference,
};

use crate::bytecode::attributes::{self as bytecode, Declared, Site};
use crate::conditions::Plan;
use crate::files::{self, FileId};
use crate::values::Reader;
use crate::{code, events, frames, interpframe, places, session, storage};

/// one breakpoint's declaration, and what to do when it is used
#[derive(Debug)]
pub(crate) struct Target {
    plan: Arc<Plan>,
    access: WatchAccess,
    declared: Declared,
    /// what a module of the file is identified by: the file itself, and for a
    /// `.by` the generated python as well, which is the `__file__` its module may
    /// have
    files: Vec<FileId>,
    /// what [`Self::recognises`] decided about each class, by its address and
    /// with a weak reference to it
    decided: Mutex<HashMap<usize, (Py<PyWeakrefReference>, bool)>>,
}

/// one code object with `INSTRUCTION` on it, and the uses it holds
#[derive(Debug)]
struct Armed {
    /// the strong reference that keeps this code object's address unique
    code: Py<PyAny>,
    sites: Arc<BTreeMap<u32, Site>>,
}

#[derive(Debug)]
struct State {
    targets: Vec<Arc<Target>>,
    /// every name any target declares
    names: Arc<BTreeSet<String>>,
    /// by code object address, which is sound because `Armed` holds the object
    armed: BTreeMap<usize, Armed>,
}

static STATE: RwLock<Option<State>> = RwLock::new(None);

/// whether any breakpoint of this kind is armed, without taking the lock
static SET: AtomicBool = AtomicBool::new(false);

const HELD_FOR: &str = "the attribute table is only held for map operations, which do not panic";

fn read() -> std::sync::RwLockReadGuard<'static, Option<State>> {
    STATE.read().expect(HELD_FOR)
}

fn write() -> std::sync::RwLockWriteGuard<'static, Option<State>> {
    STATE.write().expect(HELD_FOR)
}

/// whether any attribute is being watched
pub(crate) fn armed() -> bool {
    SET.load(Ordering::Relaxed)
}

/// what the watched attributes want of one code object
///
/// its lines as well as its instructions, and nothing here reads the lines.
/// cpython 3.13 runs the instruction a line begins with from what it kept
/// beside `INSTRUMENTED_LINE`, and leaves its `INSTRUCTION` event out when
/// `LINE` has come off that place by the end of the line's own event. a thread
/// is held in that event when a breakpoint is set, so instructions asked for on
/// their own would lose the use it is about to make. [`begins_a_line_here`] is
/// the other way `LINE` comes off
pub(crate) fn local(address: usize) -> events::Local {
    let uses = armed()
        && read()
            .as_ref()
            .is_some_and(|state| state.armed.contains_key(&address));
    events::Local {
        line: uses,
        instruction: uses,
        ..events::Local::default()
    }
}

/// take what binding and arming read through, while a thread is held for it
///
/// a breakpoint whose file is not loaded is bound from the event that loads it,
/// where `dis` may be half way through the program's own import of it — see
/// [`crate::stdlib`] — and where nothing can be measured. so both are had by the
/// time the set is accepted, and a refusal is the answer to the request
pub(crate) fn prepare(python: Python<'_>) -> PyResult<()> {
    crate::stdlib::dis(python)?;
    interpframe::measure(python)?;
    Ok(())
}

/// bind a breakpoint to what the line `asked` selects declares
///
/// `target` is where the declaration goes when there is one, for
/// [`rearm`] to be given with the rest of the set
pub(crate) fn declare(
    python: Python<'_>,
    asked: &Asked<'_>,
    units: &[code::Unit],
    on_the_line: impl Fn(u32) -> bool,
    targets: &mut Vec<Target>,
) -> PyResult<Binding> {
    if !interpframe::measure(python)? {
        return Ok(Binding::Unbound {
            reason: Unbound::OperandsNotReadable,
        });
    }
    let Some(declared) = bytecode::declared(python, units, on_the_line)? else {
        return Ok(Binding::Unbound {
            reason: nothing(asked.file, asked.line),
        });
    };
    let binding = Binding::WatchingAttribute {
        names: declared.names.keys().cloned().collect(),
        class: declared.class.clone(),
        line: asked.line,
        access: asked.access,
        evaluation: asked.plan.evaluation(),
    };
    targets.push(Target {
        plan: Arc::clone(asked.plan),
        access: asked.access,
        declared,
        files: asked.files.clone(),
        decided: Mutex::new(HashMap::new()),
    });
    Ok(binding)
}

/// what [`declare`] is asked to bind
pub(crate) struct Asked<'a> {
    /// the path as the client gave it
    pub(crate) file: &'a Path,
    /// the line as the client gave it
    pub(crate) line: u32,
    pub(crate) access: WatchAccess,
    pub(crate) plan: &'a Arc<Plan>,
    /// what the declaring file, and the generated python behind it, are
    pub(crate) files: Vec<FileId>,
}

/// the refusal for a line that declares nothing
pub(crate) fn nothing(file: &Path, line: u32) -> Unbound {
    Unbound::DeclaresNoAttribute {
        file: file.to_path_buf(),
        line,
    }
}

/// replace what is watched
///
/// a set that watches what the last one did changes nothing, and that is the
/// common case: every breakpoint is resolved again whenever a file one of them
/// is in is loaded
pub(crate) fn rearm(python: Python<'_>, targets: Vec<Target>) -> PyResult<()> {
    let unchanged = {
        let state = read();
        let now = state.as_ref().map_or(&[][..], |state| &state.targets);
        now.len() == targets.len()
            && now
                .iter()
                .zip(&targets)
                .all(|(now, wanted)| now.watches_the_same(wanted))
    };
    if unchanged {
        return Ok(());
    }

    let watching = !targets.is_empty();
    let names = targets
        .iter()
        .flat_map(|target| target.declared.names.keys().cloned())
        .collect();
    let previous = std::mem::replace(
        &mut *write(),
        watching.then(|| State {
            targets: targets.into_iter().map(Arc::new).collect(),
            names: Arc::new(names),
            armed: BTreeMap::new(),
        }),
    );
    SET.store(watching, Ordering::Relaxed);

    // entries are offered again **before** the stacks are read. a frame that
    // enters after this is offered, and one that entered before it is on a stack
    // when they are read — the other order would have a gap between the two
    session::refresh_events(python)?;
    events::restart(python)?;

    // code the last set armed is looked at again, whether or not a frame of it
    // is on a stack: a greenlet's is on none while it is suspended, and going
    // back to it enters nothing. what no longer uses a name is put back
    if let Some(previous) = &previous {
        for armed in previous.armed.values() {
            let code = armed.code.bind(python);
            entered(python, code)?;
            session::refresh_code(python, code)?;
        }
    }
    if watching {
        for (_, frame) in events::current_frames(python)?
            .cast_into::<PyDict>()?
            .iter()
        {
            let mut frame = frame;
            while !frame.is_none() {
                entered(python, &frame.getattr("f_code")?)?;
                frame = frame.getattr("f_back")?;
            }
        }
    }
    Ok(())
}

/// a frame of this code is being entered, so its uses have to be watched
///
/// the common answer is that it names nothing watched, and that is read off
/// `co_names`
pub(crate) fn entered(python: Python<'_>, code: &Bound<'_, PyAny>) -> PyResult<()> {
    if !armed() {
        return Ok(());
    }
    let address = code.as_ptr() as usize;
    loop {
        let names = match read().as_ref() {
            Some(state) if !state.armed.contains_key(&address) => Arc::clone(&state.names),
            _ => return Ok(()),
        };
        let mentioned = code
            .getattr("co_names")?
            .cast_into::<PyTuple>()?
            .iter()
            .any(|name| {
                name.cast::<PyString>()
                    .is_ok_and(|name| names.contains(&*name.to_string_lossy()))
            });
        // a launcher is not the program: its frames are in no stack bpd shows
        if !mentioned || frames::is_launchers(code) {
            return Ok(());
        }
        let sites = bytecode::sites(code, &names)?;
        if sites.is_empty() {
            return Ok(());
        }
        let arming = Armed {
            code: code.clone().unbind(),
            sites: Arc::new(sites),
        };
        let replaced = {
            let mut state = write();
            match state.as_mut() {
                // worked out from another set's names, on another thread
                Some(state) if !Arc::ptr_eq(&state.names, &names) => continue,
                Some(state) => state.armed.insert(address, arming),
                None => return Ok(()),
            }
        };
        // dropped after the guard, because dropping a reference can run code
        drop(replaced);
        return session::refresh_code(python, code);
    }
}

/// what the watched attributes have at one instruction
pub(crate) enum Here {
    /// this code object is not armed for one
    NotMine,
    /// it is, and this instruction uses none
    Nothing,
    /// this instruction uses one of the names
    Used(Site),
}

/// what is at this instruction
pub(crate) fn here(address: usize, offset: u32) -> Here {
    if !armed() {
        return Here::NotMine;
    }
    let sites = match read().as_ref().and_then(|state| state.armed.get(&address)) {
        Some(armed) => Arc::clone(&armed.sites),
        None => return Here::NotMine,
    };
    sites
        .get(&offset)
        .map_or(Here::Nothing, |site| Here::Used(site.clone()))
}

/// whether the line this thread is being offered begins with a use
///
/// such a line is never answered with `DISABLE`: that takes `LINE` off in the
/// line's own event, and 3.13 then runs the use without reporting it — see
/// [`local`]. in a `LINE` event the frame is at the line's first instruction
pub(crate) fn begins_a_line_here(python: Python<'_>, address: usize) -> PyResult<bool> {
    if matches!(here(address, 0), Here::NotMine) {
        return Ok(false);
    }
    let offset: u32 = events::current_frame(python)?
        .getattr("f_lasti")?
        .extract()?;
    Ok(matches!(here(address, offset), Here::Used(_)))
}

/// a use of an attribute some breakpoint is on, about to happen
pub(crate) struct Use<'py> {
    /// what the breakpoints on it do, smallest id first
    pub(crate) plans: Vec<Arc<Plan>>,
    site: Site,
    on: On<'py>,
    storing: Option<Bound<'py, PyAny>>,
}

/// the use the running frame is about to make at `site`, when a breakpoint is
/// on it
pub(crate) fn used<'py>(
    code: &Bound<'py, PyAny>,
    frame: &Bound<'py, PyAny>,
    site: Site,
) -> PyResult<Option<Use<'py>>> {
    let candidates: Vec<Arc<Target>> = read()
        .as_ref()
        .map(|state| {
            state
                .targets
                .iter()
                .filter(|target| {
                    target.access.includes(site.kind)
                        && target.declared.names.contains_key(&site.name)
                })
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    if candidates.is_empty() {
        return Ok(None);
    }

    let top = site.top.unwrap_or_else(|| {
        unreachable!(
            "the instruction using `{}` is running, and cpython's own walk of its \
             code says nothing reaches it",
            site.name
        )
    });
    let operand = |below: usize| {
        interpframe::operand(code, frame, top - below).unwrap_or_else(|| {
            unreachable!(
                "slot {} of the operands of an instruction using `{}` holds no object",
                top - below,
                site.name
            )
        })
    };
    let on = if site.through_super {
        // a `super` the program replaced is a call like any other
        if operand(2).as_ptr() != (&raw mut ffi::PySuper_Type).cast() {
            return Ok(None);
        }
        On::after(&operand(1), operand(0))
    } else {
        On::of(operand(0), site.kind)?
    };

    let mut plans = Vec::new();
    for target in candidates {
        if on.reaches(&target, &site.name)? {
            plans.push(Arc::clone(&target.plan));
        }
    }
    if plans.is_empty() {
        return Ok(None);
    }
    plans.sort_unstable_by_key(|plan| plan.id);
    let storing = (site.kind == AccessKind::Write).then(|| operand(1));
    Ok(Some(Use {
        plans,
        site,
        on,
        storing,
    }))
}

impl Use<'_> {
    /// what a client is told about it
    pub(crate) fn accessed(&self, python: Python<'_>) -> PyResult<Accessed> {
        let read = |value: &Bound<'_, PyAny>| {
            Reader::new(python, Detail::default())
                .read(value, &self.site.name)
                .map(Box::new)
        };
        Ok(Accessed {
            kind: self.site.kind,
            name: self.site.name.clone(),
            owner: self.on.owner()?,
            found: self.on.find(&self.site.name, &read)?,
            storing: self.storing.as_ref().map(read).transpose()?,
        })
    }
}

/// what an attribute is used on, and the classes a lookup of it goes through
struct On<'py> {
    object: Bound<'py, PyAny>,
    /// the MRO of the object's own type, or for a `super` what follows the class
    /// it starts after
    kind: Vec<Bound<'py, PyType>>,
    /// the object's own MRO, when it is a class
    own: Option<Vec<Bound<'py, PyType>>>,
    /// whether it is looked up through a `super`, which reads the classes only
    through_super: bool,
}

impl<'py> On<'py> {
    fn of(object: Bound<'py, PyAny>, access: AccessKind) -> PyResult<Self> {
        // a `super()` kept in a variable reads as `super().name` does. a write
        // on one goes to the `super` object itself, which is an instance of
        // `super` and of nothing the program declared
        if access == AccessKind::Read
            && object.get_type().as_type_ptr() == &raw mut ffi::PySuper_Type
        {
            let member = |name: &str| -> PyResult<Bound<'py, PyAny>> {
                // the two are members of the type, read off it: `super` looks a
                // name read through it up on the program's classes first
                storage::type_dict(&object.get_type())
                    .and_then(|dict| dict.get_item(name).transpose())
                    .unwrap_or_else(|| unreachable!("`super` has a `{name}` member"))?
                    .call_method1("__get__", (&object, object.get_type()))
            };
            return Ok(Self::after(&member("__thisclass__")?, member("__self__")?));
        }
        let own = object.cast::<PyType>().ok().map(storage::mro);
        Ok(Self {
            kind: storage::mro(&object.get_type()),
            own,
            object,
            through_super: false,
        })
    }

    /// what `super(class, object)` goes through
    fn after(class: &Bound<'py, PyAny>, object: Bound<'py, PyAny>) -> Self {
        let rest = |mro: Vec<Bound<'py, PyType>>| {
            let at = mro.iter().position(|one| one.is(class))?;
            Some(mro[at + 1..].to_vec())
        };
        let kind = object
            .cast::<PyType>()
            .ok()
            .and_then(|own| rest(storage::mro(own)))
            .or_else(|| rest(storage::mro(&object.get_type())))
            // cpython raises for a `super` of a class the object is not of, and
            // a lookup that raises reaches nothing
            .unwrap_or_default();
        Self {
            object,
            kind,
            own: None,
            through_super: true,
        }
    }

    /// whether looking `name` up goes through the class `target` declares it on
    fn reaches(&self, target: &Target, name: &str) -> PyResult<bool> {
        let in_a_body = target.declared.names[name];
        for classes in self.own.iter().chain([&self.kind]) {
            for class in classes {
                if target.recognises(class)? {
                    return Ok(true);
                }
                if in_a_body && holds(class, name)?.is_some() {
                    break;
                }
            }
        }
        Ok(false)
    }

    fn owner(&self) -> PyResult<Owner> {
        Ok(match self.object.cast::<PyType>() {
            Ok(class) => Owner::Class {
                class: places::qualified(class)?,
            },
            Err(_) => Owner::Instance {
                class: places::qualified(&self.object.get_type())?,
            },
        })
    }

    /// where the name's value is, looked up in the order cpython does
    ///
    /// a data descriptor of the type, then the object's own storage, then
    /// whatever else the type has
    fn find(
        &self,
        name: &str,
        read: &impl Fn(&Bound<'py, PyAny>) -> PyResult<Box<bpd_core::Value>>,
    ) -> PyResult<Found> {
        if !self.through_super
            && let Some(class) = self.looks_up_its_own_way()?
        {
            return Ok(Found::Overridden {
                class: places::qualified(&class)?,
            });
        }
        let on_the_type = first(&self.kind, name)?;
        if let Some((class, value)) = &on_the_type
            && !self.through_super
            && (defines(value, "__set__")? || defines(value, "__delete__")?)
        {
            return self.held_by(class, value, read);
        }
        if let Some(own) = &self.own {
            if let Some((class, value)) = first(own, name)? {
                return self.held_by(&class, &value, read);
            }
        } else if !self.through_super
            && let Some(dict) = storage::instance_dict(&self.object)?
            && let Some(value) = dict.get_item(name)?
        {
            return Ok(Found::Instance {
                value: read(&value)?,
            });
        }
        match on_the_type {
            Some((class, value)) => self.held_by(&class, &value, read),
            None => Ok(Found::Absent),
        }
    }

    /// what a class holding `value` under the name means for the access
    fn held_by(
        &self,
        class: &Bound<'py, PyType>,
        value: &Bound<'py, PyAny>,
        read: &impl Fn(&Bound<'py, PyAny>) -> PyResult<Box<bpd_core::Value>>,
    ) -> PyResult<Found> {
        // a slot is a descriptor of cpython's own over storage in the instance,
        // so what it holds is the instance's and reading it runs nothing
        if self.own.is_none() && value.get_type().as_type_ptr() == &raw mut ffi::PyMemberDescr_Type
        {
            return match value.call_method1("__get__", (&self.object, self.object.get_type())) {
                Ok(held) => Ok(Found::Instance {
                    value: read(&held)?,
                }),
                Err(error)
                    if error.is_instance_of::<pyo3::exceptions::PyAttributeError>(value.py()) =>
                {
                    Ok(Found::Absent)
                }
                Err(error) => Err(error),
            };
        }
        let class = places::qualified(class)?;
        Ok(if defines(value, "__get__")? {
            Found::Descriptor {
                class,
                kind: places::qualified(&value.get_type())?,
            }
        } else {
            Found::Class {
                class,
                value: read(value)?,
            }
        })
    }

    /// the class whose `__getattribute__` replaces cpython's own lookup
    ///
    /// decided by the slot of the class that defines one, because a type written
    /// in C that uses the ordinary lookup has a `__getattribute__` too
    #[expect(
        unsafe_code,
        reason = "`PyType_GetSlot` is the C call that reads a type's slot"
    )]
    fn looks_up_its_own_way(&self) -> PyResult<Option<Bound<'py, PyType>>> {
        let Some((class, _)) = first(&self.kind, "__getattribute__")? else {
            return Ok(None);
        };
        // SAFETY: each is a live type object, and reading a slot runs nothing
        let slot = |class: *mut ffi::PyTypeObject| unsafe {
            ffi::PyType_GetSlot(class, ffi::Py_tp_getattro)
        };
        let own = slot(class.as_type_ptr());
        let ordinary = [
            &raw mut ffi::PyBaseObject_Type,
            &raw mut ffi::PyType_Type,
            &raw mut ffi::PyModule_Type,
        ]
        .into_iter()
        .any(|builtin| slot(builtin) == own);
        Ok((!ordinary).then_some(class))
    }
}

/// what a class's own namespace holds under a name
fn holds<'py>(class: &Bound<'py, PyType>, name: &str) -> PyResult<Option<Bound<'py, PyAny>>> {
    storage::type_dict(class).map_or(Ok(None), |dict| dict.get_item(name))
}

/// the first of these classes to hold a name, and what it holds
fn first<'py>(
    classes: &[Bound<'py, PyType>],
    name: &str,
) -> PyResult<Option<(Bound<'py, PyType>, Bound<'py, PyAny>)>> {
    for class in classes {
        if let Some(value) = holds(class, name)? {
            return Ok(Some((class.clone(), value)));
        }
    }
    Ok(None)
}

/// whether a value's type defines a method, which is how cpython finds one of
/// its protocols
fn defines(value: &Bound<'_, PyAny>, method: &str) -> PyResult<bool> {
    Ok(first(&storage::mro(&value.get_type()), method)?.is_some())
}

impl Target {
    /// whether this and another are the same breakpoint on the same declaration
    fn watches_the_same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.plan, &other.plan)
            && self.access == other.access
            && self.declared == other.declared
            && self.files == other.files
    }

    /// whether a class is the one the breakpoint's line declares the names on
    ///
    /// a class keeps no reference to the code of its body, so it is known by
    /// what the body gave it. its qualified name, and its first line: a class of
    /// that name with another line is another class, whatever module it says it
    /// is in. a class a decorator rebuilt — `@dataclass(slots=True)` makes a new
    /// one — has both from the first
    ///
    /// cpython takes the line off a class whose `__module__` is assigned, so one
    /// without it is known by the other thing only a `class` statement leaves,
    /// which `type(…)` does not. nothing tells two bodies of one name apart then,
    /// so when the file has two it is neither
    fn recognises(&self, class: &Bound<'_, PyType>) -> PyResult<bool> {
        if !is_qualified_as(class, &self.declared.class)? {
            return Ok(false);
        }
        let line = match holds(class, "__firstlineno__")? {
            Some(line) if line.is_exact_instance_of::<PyInt>() => Some(line.extract::<i64>()?),
            _ => None,
        };
        let from_the_body = match line {
            Some(_) => line == self.declared.line,
            None => {
                self.declared.others.is_empty() && holds(class, "__static_attributes__")?.is_some()
            }
        };
        if !from_the_body {
            return Ok(false);
        }

        // by the class itself, because where one comes from is decided by what
        // is in it. an address is another class's once this one is freed, which
        // is what the weak reference is asked
        let address = class.as_ptr() as usize;
        let known = self
            .decided
            .lock()
            .expect(HELD_FOR)
            .get(&address)
            .map(|(decided, ours)| (decided.clone_ref(class.py()), *ours));
        if let Some((decided, ours)) = known
            && decided
                .bind(class.py())
                .upgrade()
                .is_some_and(|decided| decided.is(class))
        {
            return Ok(ours);
        }
        let ours = self.is_from_our_file(class, line)?;
        let decided = PyWeakrefReference::new(class)?.unbind();
        let replaced = self
            .decided
            .lock()
            .expect(HELD_FOR)
            .insert(address, (decided, ours));
        // dropped after the guard, because dropping a reference can run code
        drop(replaced);
        Ok(ours)
    }

    /// whether a class with the right name comes from the breakpoint's file
    ///
    /// its module's `__file__` says so, or the code of its own methods does. what
    /// is left is a class whose `__module__` is not where it was written, which
    /// libraries do to show where a class is meant to be imported from — so the
    /// file that module does name is asked whether **it** has the class. when it
    /// has, the class is that one; when it has not, it is this file's. a module
    /// that names no file cannot be asked, and then the line has to say it
    fn is_from_our_file(&self, class: &Bound<'_, PyType>, line: Option<i64>) -> PyResult<bool> {
        let python = class.py();
        let named = match holds(class, "__module__")?.map(Bound::cast_into::<PyString>) {
            Some(Ok(module)) => module_file(python, &module.to_string_lossy())?,
            _ => None,
        };
        if named.as_ref().is_some_and(|file| self.files.contains(file)) {
            return Ok(true);
        }
        let mut others = false;
        for (_, value) in storage::type_dict(class).into_iter().flatten() {
            let Ok(function) = value.cast_exact::<PyFunction>() else {
                continue;
            };
            let code = function.getattr("__code__")?;
            let qualname: String = code.getattr("co_qualname")?.extract()?;
            let is_its_own = qualname
                .strip_prefix(self.declared.class.as_str())
                .is_some_and(|rest| rest.starts_with('.'));
            if !is_its_own {
                continue;
            }
            // a method a decorator wrote — a dataclass's `__init__` — is
            // compiled from no file, and says nothing either way
            let Ok(file) = files::identify(Path::new(&frames::filename(&code)?)) else {
                continue;
            };
            if self.files.contains(&file) {
                return Ok(true);
            }
            others = true;
        }
        if others {
            return Ok(false);
        }
        match named {
            None => Ok(line.is_some()),
            Some(file) => {
                let units = code::units_for(python, &file)?;
                Ok(!units.is_empty()
                    && !bytecode::holds_the_class(python, &units, &self.declared.class, line)?)
            }
        }
    }
}

/// whether a class's qualified name is `wanted`
///
/// read off the type: `__qualname__` read as an attribute goes through the
/// metaclass, and that can be the program's code
#[expect(
    unsafe_code,
    reason = "`PyType_GetQualName` is the C call that reads a type's name off it"
)]
fn is_qualified_as(class: &Bound<'_, PyType>, wanted: &str) -> PyResult<bool> {
    // SAFETY: a live type object. it returns a new reference to the name the
    // type holds, or null with an exception set, which is what `from_owned_ptr_or_err`
    // takes
    let name: Bound<'_, PyAny> = unsafe {
        Bound::from_owned_ptr_or_err(class.py(), ffi::PyType_GetQualName(class.as_type_ptr()))
    }?;
    Ok(name.cast::<PyString>()?.to_string_lossy() == wanted)
}

/// the file the module of this name was loaded from, when there is one
///
/// read out of `sys.modules` and the module's own namespace, neither through an
/// attribute: this runs inside a callback, where nothing is imported and nothing
/// of the program's is run
#[expect(
    unsafe_code,
    reason = "`PyImport_GetModuleDict` is the C call that reads `sys.modules` \
              without importing `sys`"
)]
fn module_file(python: Python<'_>, name: &str) -> PyResult<Option<FileId>> {
    // SAFETY: a borrowed reference to the interpreter's own module table, which
    // lives as long as it does
    let modules = unsafe { Bound::from_borrowed_ptr(python, ffi::PyImport_GetModuleDict()) };
    let Ok(modules) = modules.cast_into::<PyDict>() else {
        return Ok(None);
    };
    let Some(module) = modules.get_item(name)? else {
        return Ok(None);
    };
    let Ok(module) = module.cast_into::<PyModule>() else {
        return Ok(None);
    };
    let Some(file) = module.dict().get_item("__file__")? else {
        return Ok(None);
    };
    let Ok(file) = file.cast_into::<PyString>() else {
        return Ok(None);
    };
    Ok(files::identify(Path::new(&*file.to_string_lossy())).ok())
}
