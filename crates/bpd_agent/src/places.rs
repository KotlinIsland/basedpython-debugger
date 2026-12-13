//! what a data breakpoint's target names: the dict a write would store in,
//! and the key
//!
//! answered on a held thread, against one of its frames, and **once**. a
//! variable's path is walked again on the live objects, and an expression is
//! evaluated, so the place that comes back is what the target meant at the
//! moment it was asked — `a.b.c` watches `c` in the dict `a.b` was then,
//! whatever `a.b` comes to be
//!
//! the rule is the one a store follows. a name of a module or a class body is
//! a key of its namespace dict; `obj.name` is a key of `obj.__dict__` unless a
//! data descriptor of its class takes the write instead; `cls.name` is a key of
//! the class's own dict; `mapping[key]` is a key of the mapping when the
//! mapping is a dict. a store that a class of the program's own makes with its
//! own `__setattr__` or `__setitem__` goes wherever that code puts it, so it is
//! refused too. anything else is refused with what stands in the way —
//! see [`bpd_core::Unwatchable`]. nothing is approximated: a watch on a dict a
//! write does not go to is a breakpoint that never fires while the value it
//! was meant for changes

use bpd_core::{Holder, Hop, Scope, Target, Unwatchable, Watchable};
use pyo3::exceptions::{PyKeyError, PySyntaxError};
use pyo3::ffi;
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyFrozenSet, PyList, PyModule, PySet, PyString, PyTuple, PyType};

use crate::conditions::{self, capture};
use crate::{events, storage, watches};

/// the filename an expression's code is compiled under, which a traceback out
/// of it names
const FILENAME: &str = "<bpd data breakpoint>";

/// `ast.PyCF_ONLY_AST`, which has had this value since the flag existed
const ONLY_AST: i32 = 0x400;

/// what a target resolved to: the dict, the key, and what the dict is
type Found<'py> = Result<(Bound<'py, PyDict>, Bound<'py, PyString>, Holder), Unwatchable>;

/// whether a target named from `frame` is a place a write can be watched at
pub(crate) fn place_of(
    python: Python<'_>,
    frame: &Bound<'_, PyAny>,
    target: Target,
) -> PyResult<Watchable> {
    let frame = Frame::of(frame)?;
    let found = match target {
        Target::Variable { scope, name, path } => frame.variable(python, scope, &name, &path)?,
        Target::Expression { expression } => frame.expression(python, &expression)?,
    };
    let (dict, key, holder) = match found {
        Ok(found) => found,
        Err(reason) => return Ok(Watchable::Refused { reason }),
    };
    Ok(match watches::watch(python, &dict, &key, holder)? {
        Ok(place) => Watchable::Place { place },
        Err(reason) => Watchable::Refused { reason },
    })
}

/// one frame, and the namespaces a store in it goes to
struct Frame<'py> {
    globals: Bound<'py, PyAny>,
    locals: Bound<'py, PyAny>,
    optimized: bool,
    varnames: Vec<String>,
    cellvars: Vec<String>,
    freevars: Vec<String>,
    function: String,
}

impl<'py> Frame<'py> {
    fn of(frame: &Bound<'py, PyAny>) -> PyResult<Self> {
        let code = frame.getattr("f_code")?;
        let flags: i32 = code.getattr("co_flags")?.extract()?;
        Ok(Self {
            globals: frame.getattr("f_globals")?,
            // for a module or a class body this is the namespace itself, and
            // for a function it is PEP 667's proxy over the frame's slots
            locals: frame.getattr("f_locals")?,
            optimized: flags & ffi::CO_OPTIMIZED != 0,
            varnames: code.getattr("co_varnames")?.extract()?,
            cellvars: code.getattr("co_cellvars")?.extract()?,
            freevars: code.getattr("co_freevars")?.extract()?,
            function: code.getattr("co_qualname")?.extract()?,
        })
    }

    /// a variable of one scope, and the steps from it
    fn variable(
        &self,
        python: Python<'py>,
        scope: Scope,
        name: &str,
        path: &[Hop],
    ) -> PyResult<Found<'py>> {
        let Some((last, walked)) = path.split_last() else {
            return self.named(python, scope, name);
        };
        let namespace = match scope {
            Scope::Global => &self.globals,
            Scope::Local | Scope::Cell | Scope::Free => &self.locals,
        };
        let mut value = match namespace.get_item(name) {
            Ok(value) => value,
            Err(error) if error.is_instance_of::<PyKeyError>(python) => {
                return Ok(Err(Unwatchable::NoSuchName {
                    scope,
                    name: name.to_string(),
                }));
            }
            Err(error) => return Err(error),
        };
        for hop in walked {
            value = match step(&value, hop)? {
                Ok(next) => next,
                Err(reason) => return Ok(Err(reason)),
            };
        }
        last_step(&value, last)
    }

    /// a name of a scope, as a variables view lists it
    fn named(&self, python: Python<'py>, scope: Scope, name: &str) -> PyResult<Found<'py>> {
        let absent = || {
            Ok(Err(Unwatchable::NoSuchName {
                scope,
                name: name.to_string(),
            }))
        };
        match scope {
            Scope::Global => {
                if !self.globals.contains(name)? {
                    return absent();
                }
                self.in_globals(python, name)
            }
            Scope::Local if self.optimized => {
                if self.varnames.iter().any(|held| held == name) {
                    Ok(Err(Unwatchable::FunctionVariable {
                        name: name.to_string(),
                        scope,
                    }))
                } else {
                    absent()
                }
            }
            Scope::Local => {
                if !self.locals.contains(name)? {
                    return absent();
                }
                self.in_locals(python, name)
            }
            Scope::Cell | Scope::Free => {
                let names = if scope == Scope::Cell {
                    &self.cellvars
                } else {
                    &self.freevars
                };
                if names.iter().any(|held| held == name) {
                    Ok(Err(Unwatchable::FunctionVariable {
                        name: name.to_string(),
                        scope,
                    }))
                } else {
                    absent()
                }
            }
        }
    }

    /// where a store to a bare name in this frame's code goes
    ///
    /// the compiler's answer, from the code object: a cell or a free variable
    /// is a cell, a function's own local is a slot, and anything else a
    /// function names is a global. a module or a class body stores into its
    /// namespace. a name that holds nothing yet is a place all the same — a
    /// write to it is the name being added
    fn bare(&self, python: Python<'py>, name: &str) -> PyResult<Found<'py>> {
        let named = |names: &[String]| names.iter().any(|held| held == name);
        for (scope, names) in [(Scope::Cell, &self.cellvars), (Scope::Free, &self.freevars)] {
            if named(names) {
                return Ok(Err(Unwatchable::FunctionVariable {
                    name: name.to_string(),
                    scope,
                }));
            }
        }
        if self.optimized {
            if named(&self.varnames) {
                return Ok(Err(Unwatchable::FunctionVariable {
                    name: name.to_string(),
                    scope: Scope::Local,
                }));
            }
            return self.in_globals(python, name);
        }
        self.in_locals(python, name)
    }

    /// a key of this frame's globals
    fn in_globals(&self, python: Python<'py>, name: &str) -> PyResult<Found<'py>> {
        let Ok(globals) = self.globals.cast::<PyDict>() else {
            unreachable!("cpython refuses to run code whose globals are not a dict")
        };
        Ok(Ok((
            globals.clone(),
            PyString::new(python, name),
            module(globals)?,
        )))
    }

    /// a key of the namespace a module or a class body stores its names in
    fn in_locals(&self, python: Python<'py>, name: &str) -> PyResult<Found<'py>> {
        if self.locals.is(&self.globals) {
            return self.in_globals(python, name);
        }
        // a class body's namespace is whatever its metaclass's `__prepare__`
        // returned, and only a dict reports its writes
        let Ok(namespace) = self.locals.cast::<PyDict>() else {
            return Ok(Err(Unwatchable::NotADict {
                kind: kind_of(&self.locals)?,
            }));
        };
        // `STORE_NAME` stores into an exact dict directly and into anything
        // else through `PyObject_SetItem`, which is its `__setitem__`
        if let Some(refusal) = overridden(&namespace.get_type(), Stores::Item, Storage::Dict)? {
            return Ok(Err(refusal));
        }
        Ok(Ok((
            namespace.clone(),
            PyString::new(python, name),
            Holder::Namespace {
                function: self.function.clone(),
            },
        )))
    }

    /// what an expression's last step names
    fn expression(&self, python: Python<'py>, expression: &str) -> PyResult<Found<'py>> {
        let compile = python.import("builtins")?.getattr("compile")?;
        let tree = match compile.call1((expression, FILENAME, "eval", ONLY_AST)) {
            Ok(tree) => tree,
            Err(error) if error.is_instance_of::<PySyntaxError>(python) => {
                return Ok(Err(Unwatchable::Raised {
                    expression: expression.to_string(),
                    error: capture(python, &error),
                }));
            }
            Err(error) => return Err(error),
        };
        let body = tree.getattr("body")?;
        let shape: String = body.get_type().name()?.to_string_lossy().into_owned();
        match shape.as_str() {
            "Name" => self.bare(python, &body.getattr("id")?.extract::<String>()?),
            "Attribute" => {
                let value =
                    match self.evaluate(python, expression, &tree, &body.getattr("value")?)? {
                        Ok(value) => value,
                        Err(reason) => return Ok(Err(reason)),
                    };
                attribute(&value, &body.getattr("attr")?.extract::<String>()?)
            }
            "Subscript" => {
                let container =
                    match self.evaluate(python, expression, &tree, &body.getattr("value")?)? {
                        Ok(value) => value,
                        Err(reason) => return Ok(Err(reason)),
                    };
                let key = match self.evaluate(python, expression, &tree, &body.getattr("slice")?)? {
                    Ok(key) => key,
                    Err(reason) => return Ok(Err(reason)),
                };
                subscript(&container, &key)
            }
            other => Ok(Err(Unwatchable::NotAPlace {
                expression: expression.to_string(),
                shape: format!("a `{other}`"),
            })),
        }
    }

    /// evaluate one part of an expression in this frame, as an evaluation is
    ///
    /// the program's own code runs here, so this thread's breakpoints are held
    /// off for the reason an evaluation holds them off, and what it writes is
    /// not a write the program made
    fn evaluate(
        &self,
        python: Python<'py>,
        expression: &str,
        tree: &Bound<'py, PyAny>,
        node: &Bound<'py, PyAny>,
    ) -> PyResult<Result<Bound<'py, PyAny>, Unwatchable>> {
        let part = segment(expression, node)?;
        // the tree's own type is `ast.Expression`, so wrapping the part in it
        // needs no import of `ast` into the program
        let wrapped = tree.get_type().call1((node,))?;
        let compile = python.import("builtins")?.getattr("compile")?;
        let code = compile.call1((wrapped, FILENAME, "eval"))?;
        let _suppressed = conditions::suppress();
        Ok(
            match events::evaluate(python, &code.unbind(), &self.globals, &self.locals) {
                Ok(value) => Ok(value),
                Err(error) => Err(Unwatchable::Raised {
                    expression: part,
                    error: capture(python, &error),
                }),
            },
        )
    }
}

/// the text of one node of an expression, as the client wrote it
///
/// read off the node's offsets rather than through `ast.get_source_segment`,
/// which is in `ast.py` and would import it into the program. the column
/// offsets are utf-8 byte offsets, which is what a rust `str` is indexed by
fn segment(expression: &str, node: &Bound<'_, PyAny>) -> PyResult<String> {
    let first: usize = node.getattr("lineno")?.extract()?;
    let last: usize = node.getattr("end_lineno")?.extract()?;
    let start: usize = node.getattr("col_offset")?.extract()?;
    let end: usize = node.getattr("end_col_offset")?.extract()?;
    let lines: Vec<&str> = expression.split('\n').collect();
    let text = if first == last {
        lines
            .get(first - 1)
            .and_then(|line| line.get(start..end))
            .map(str::to_string)
    } else {
        let mut parts = Vec::new();
        for (number, line) in lines.iter().enumerate().take(last).skip(first - 1) {
            let line_number = number + 1;
            let from = if line_number == first { start } else { 0 };
            let to = if line_number == last { end } else { line.len() };
            parts.push(line.get(from..to).unwrap_or(line));
        }
        Some(parts.join("\n"))
    };
    Ok(text.unwrap_or_else(|| expression.to_string()))
}

/// the module a globals dict belongs to, by the name it holds
fn module(globals: &Bound<'_, PyDict>) -> PyResult<Holder> {
    Ok(match globals.get_item("__name__")? {
        Some(name) if name.is_instance_of::<PyString>() => Holder::Module {
            name: name.extract()?,
        },
        // `exec` run in a dict of the program's own that names no module
        _ => Holder::Dict {
            kind: kind_of(globals.as_any())?,
            address: address(globals.as_any()),
        },
    })
}

/// one step from a value to what a variables view shows inside it
///
/// the same children the view lists, read the same way: an object's
/// attributes out of its instance dict and then the plain data its classes
/// hold, a sequence's items by position, a mapping's entries in its order
fn step<'py>(
    value: &Bound<'py, PyAny>,
    hop: &Hop,
) -> PyResult<Result<Bound<'py, PyAny>, Unwatchable>> {
    let lost = |found: String| {
        Ok(Err(Unwatchable::Lost {
            hop: hop.clone(),
            found,
        }))
    };
    match hop {
        Hop::Attribute(name) => {
            if let Some(stored) = storage::instance_dict(value)?
                && let Some(held) = stored.get_item(name)?
            {
                return Ok(Ok(held));
            }
            let class = value.get_type();
            for owner in storage::mro(&class) {
                let Some(namespace) = storage::type_dict(&owner) else {
                    continue;
                };
                if let Some(held) = namespace.get_item(name)? {
                    return Ok(Ok(held));
                }
            }
            lost(format!(
                "a `{}` holds no attribute `{name}`",
                kind_of(value)?
            ))
        }
        Hop::Item(index) => {
            let at = *index as usize;
            if let Some(items) = items_of(value)? {
                return match items.get_item(at) {
                    Ok(item) => Ok(Ok(item)),
                    Err(_) => lost(format!(
                        "a `{}` of {} items has none at {at}",
                        kind_of(value)?,
                        items.len()
                    )),
                };
            }
            lost(format!("a `{}` has no items", kind_of(value)?))
        }
        Hop::Key(index) => Ok(Err(Unwatchable::ThroughAKey { index: *index })),
        Hop::Value(text) => {
            let Ok(mapping) = value.cast::<PyDict>() else {
                return lost(format!("a `{}` has no entries", kind_of(value)?));
            };
            match entry(mapping, text) {
                Entry::Found { value: held, .. } => Ok(Ok(held)),
                Entry::Absent => lost(format!(
                    "a `{}` of {} entries has none under {text:?}",
                    kind_of(value)?,
                    mapping.len()
                )),
                Entry::Twice => lost(twice(value, text)?),
            }
        }
    }
}

/// the last step of a variable's path, which names the place
///
/// a step that leads nowhere is refused the way it would be part way along
/// the path, by taking it: [`step`] is what says what was there instead
fn last_step<'py>(container: &Bound<'py, PyAny>, hop: &Hop) -> PyResult<Found<'py>> {
    let nowhere = || -> PyResult<Found<'py>> {
        match step(container, hop)? {
            Err(reason) => Ok(Err(reason)),
            Ok(_) => unreachable!(
                "`last_step` only takes a step to say why it leads nowhere, and \
                 checked first that it does"
            ),
        }
    };
    match hop {
        Hop::Attribute(name) => attribute(container, name),
        Hop::Item(_) if items_of(container)?.is_some() => Ok(Err(Unwatchable::Element {
            kind: kind_of(container)?,
        })),
        Hop::Item(_) => nowhere(),
        Hop::Key(_) => Ok(Err(Unwatchable::MappingKey)),
        Hop::Value(text) => {
            let Ok(mapping) = container.cast::<PyDict>() else {
                return nowhere();
            };
            let Entry::Found { key, .. } = entry(mapping, text) else {
                return nowhere();
            };
            subscript(container, &key)
        }
    }
}

/// a list's, a tuple's or an exact set's items, as a view reads them
fn items_of<'py>(value: &Bound<'py, PyAny>) -> PyResult<Option<Bound<'py, PyList>>> {
    if let Ok(list) = value.cast::<PyList>() {
        return Ok(Some(list.get_slice(0, list.len())));
    }
    if let Ok(tuple) = value.cast::<PyTuple>() {
        return Ok(Some(tuple.to_list()));
    }
    if value.is_exact_instance_of::<PySet>() || value.is_exact_instance_of::<PyFrozenSet>() {
        return Ok(Some(events::to_list(value.py(), value)?.cast_into()?));
    }
    Ok(None)
}

/// a dict's nth entry, in its order
fn entry<'py>(mapping: &Bound<'py, PyDict>, text: &str) -> Entry<'py> {
    let mut found = Entry::Absent;
    for (key, value) in mapping.iter() {
        let Ok(key) = key.cast_into::<PyString>() else {
            continue;
        };
        // a key with a lone surrogate has no utf-8, and so is no text a client
        // could have sent
        if key.to_cow().ok().as_deref() != Some(text) {
            continue;
        }
        if matches!(found, Entry::Found { .. }) {
            return Entry::Twice;
        }
        found = Entry::Found {
            key: key.into_any(),
            value,
        };
    }
    found
}

/// what a dict holds under a key's text
enum Entry<'py> {
    /// one entry, and the key it is under
    Found {
        key: Bound<'py, PyAny>,
        value: Bound<'py, PyAny>,
    },
    /// no `str` key has the text
    Absent,
    /// two do: a `str` and a subclass of it that hashes differently can both
    /// be keys of one dict, and the text does not say which was meant
    Twice,
}

/// why a step by a key's text that two keys have is not taken
fn twice(mapping: &Bound<'_, PyAny>, text: &str) -> PyResult<String> {
    Ok(format!(
        "a `{}` holds two entries under keys reading {text:?}, a `str` and a \
         subclass of it that hashes differently, and the text does not say which",
        kind_of(mapping)?
    ))
}

/// where `value.name = …` stores
fn attribute<'py>(value: &Bound<'py, PyAny>, name: &str) -> PyResult<Found<'py>> {
    let python = value.py();
    if let Ok(class) = value.cast::<PyType>() {
        if flags(class) & ffi::Py_TPFLAGS_IMMUTABLETYPE != 0 {
            return Ok(Err(Unwatchable::ImmutableType {
                class: qualified(class)?,
            }));
        }
        if let Some(refusal) = overridden(&class.get_type(), Stores::Attribute, Storage::Class)? {
            return Ok(Err(refusal));
        }
        // `cls.name = …` is `type(cls).__setattr__`, which gives the write to a
        // data descriptor of the metaclass when there is one — `__name__`,
        // `__doc__`, `__qualname__` on `type` itself
        if let Some(refusal) = descriptor(&class.get_type(), name)? {
            return Ok(Err(refusal));
        }
        let Some(namespace) = storage::type_dict(class) else {
            return Ok(Err(Unwatchable::ImmutableType {
                class: qualified(class)?,
            }));
        };
        return Ok(Ok((
            namespace,
            PyString::new(python, name),
            Holder::Class {
                class: qualified(class)?,
            },
        )));
    }

    let storage = if value.is_instance_of::<PyModule>() {
        Storage::Module
    } else {
        Storage::Instance
    };
    if let Some(refusal) = overridden(&value.get_type(), Stores::Attribute, storage)? {
        return Ok(Err(refusal));
    }
    if let Some(refusal) = descriptor(&value.get_type(), name)? {
        return Ok(Err(refusal));
    }
    // off the object rather than as `__dict__`, for the reason a view reads it
    // that way — and it is given its dict here if it had none yet, which is
    // what the first `obj.__dict__` would have done
    let Some(stored) = storage::instance_dict(value)? else {
        return Ok(Err(Unwatchable::NoInstanceDict {
            class: kind_of(value)?,
            name: name.to_string(),
        }));
    };
    let holder = if value.is_instance_of::<PyModule>() {
        module(&stored)?
    } else {
        Holder::Instance {
            class: kind_of(value)?,
            address: address(value),
        }
    };
    Ok(Ok((stored, PyString::new(python, name), holder)))
}

/// the refusal for a write to `name` that a data descriptor of `class` takes
///
/// the first class of the mro that holds the name decides, as attribute
/// lookup decides. a descriptor is a data descriptor when its type defines
/// `__set__` or `__delete__`, read off each class's own dict rather than
/// looked up, which would run a metaclass's code
fn descriptor(class: &Bound<'_, PyType>, name: &str) -> PyResult<Option<Unwatchable>> {
    for owner in storage::mro(class) {
        let Some(namespace) = storage::type_dict(&owner) else {
            continue;
        };
        let Some(held) = namespace.get_item(name)? else {
            continue;
        };
        for kind in storage::mro(&held.get_type()) {
            let Some(methods) = storage::type_dict(&kind) else {
                continue;
            };
            if methods.contains("__set__")? || methods.contains("__delete__")? {
                return Ok(Some(Unwatchable::Descriptor {
                    class: qualified(&owner)?,
                    name: name.to_string(),
                    kind: kind_of(&held)?,
                }));
            }
        }
        return Ok(None);
    }
    Ok(None)
}

/// where `container[key] = …` stores
fn subscript<'py>(container: &Bound<'py, PyAny>, key: &Bound<'py, PyAny>) -> PyResult<Found<'py>> {
    let Ok(mapping) = container.cast::<PyDict>() else {
        if items_of(container)?.is_some()
            || container.is_instance_of::<PyList>()
            || container.is_instance_of::<PyTuple>()
        {
            return Ok(Err(Unwatchable::Element {
                kind: kind_of(container)?,
            }));
        }
        return Ok(Err(Unwatchable::NotADict {
            kind: kind_of(container)?,
        }));
    };
    if let Some(refusal) = overridden(&mapping.get_type(), Stores::Item, Storage::Dict)? {
        return Ok(Err(refusal));
    }
    let Ok(key) = key.cast::<PyString>() else {
        return Ok(Err(Unwatchable::KeyNotStr {
            kind: kind_of(key)?,
        }));
    };
    Ok(Ok((
        mapping.clone(),
        key.clone(),
        Holder::Dict {
            kind: kind_of(container)?,
            address: address(container),
        },
    )))
}

/// which kind of store a target is reached by
#[derive(Clone, Copy)]
enum Stores {
    /// `value.name = …`, through `tp_setattro`
    Attribute,
    /// `mapping[key] = …`, through `mp_ass_subscript`
    Item,
}

/// the builtin type whose own store puts a value under its key
///
/// the place was read off that type's storage, so its slot is the one that
/// stores there and any other is code that decides for itself
#[derive(Clone, Copy)]
enum Storage {
    /// `object.__setattr__`, which stores in the instance dict
    Instance,
    /// `type.__setattr__`, which stores in the class's own dict
    Class,
    /// `module.__setattr__`, which stores in the module's dict
    Module,
    /// `dict.__setitem__`
    Dict,
}

/// the refusal for a store the class of the target makes with a method of its
/// own, if it makes one
///
/// decided by the slot the store goes through rather than by looking for a
/// method named `__setattr__`: a `__delattr__` of the program's moves the slot
/// too, and a type written in C has no python method to find. the method the
/// refusal names is the first of the two that a class of the mro other than
/// the builtin one defines, as attribute lookup finds it
#[expect(
    unsafe_code,
    reason = "`PyType_GetSlot` is the C call that reads a type's slot"
)]
fn overridden(
    class: &Bound<'_, PyType>,
    stores: Stores,
    storage: Storage,
) -> PyResult<Option<Unwatchable>> {
    let (slot, methods) = match stores {
        Stores::Attribute => (ffi::Py_tp_setattro, ["__setattr__", "__delattr__"]),
        Stores::Item => (ffi::Py_mp_ass_subscript, ["__setitem__", "__delitem__"]),
    };
    let builtin = match storage {
        Storage::Instance => &raw mut ffi::PyBaseObject_Type,
        Storage::Class => &raw mut ffi::PyType_Type,
        Storage::Module => &raw mut ffi::PyModule_Type,
        Storage::Dict => &raw mut ffi::PyDict_Type,
    };
    // SAFETY: both are live type objects — the builtin ones are static and
    // live for the process — and reading a slot runs nothing. `PyType_GetSlot`
    // reads a static type's slots as well as a heap type's
    let (own, stored_by) = unsafe {
        (
            ffi::PyType_GetSlot(class.as_type_ptr(), slot),
            ffi::PyType_GetSlot(builtin, slot),
        )
    };
    if own == stored_by {
        return Ok(None);
    }
    for method in methods {
        for owner in storage::mro(class) {
            if owner.as_type_ptr() == builtin {
                break;
            }
            let Some(namespace) = storage::type_dict(&owner) else {
                continue;
            };
            if namespace.contains(method)? {
                return Ok(Some(Unwatchable::StoreOverridden {
                    class: qualified(&owner)?,
                    method: method.to_string(),
                }));
            }
        }
    }
    Ok(Some(Unwatchable::StoreOverridden {
        class: qualified(class)?,
        method: methods[0].to_string(),
    }))
}

/// a type's flags
///
/// through `PyType_GetFlags` rather than the field: a free-threaded build
/// keeps `tp_flags` atomic, and the call is how both kinds of build read it
#[expect(
    unsafe_code,
    reason = "`PyType_GetFlags` is the C call that reads them"
)]
fn flags(class: &Bound<'_, PyType>) -> std::ffi::c_ulong {
    // SAFETY: `as_type_ptr` on a live `Bound<PyType>` is a valid type object
    unsafe { ffi::PyType_GetFlags(class.as_type_ptr()) }
}

/// a class, as `PyType_GetFullyQualifiedName` writes it: qualified by its
/// module unless that is `builtins` or `__main__`
pub(crate) fn qualified(class: &Bound<'_, PyType>) -> PyResult<String> {
    Ok(class.fully_qualified_name()?.to_string_lossy().into_owned())
}

/// `type(value)`, as [`qualified`] writes it
fn kind_of(value: &Bound<'_, PyAny>) -> PyResult<String> {
    qualified(&value.get_type())
}

/// `id(value)`
fn address(value: &Bound<'_, PyAny>) -> u64 {
    value.as_ptr() as u64
}
