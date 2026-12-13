//! the standard library modules bpd reads the program through at a stop
//!
//! a stop is made wherever the program is, and that includes half way through
//! an import of its own. an import bpd made there would be the program's: of a
//! module whose body is running, cpython hands back the module as far as the
//! body has got — `dis` without `get_instructions` — and of one the program's
//! thread is held at the `import` event of, bpd would run the body itself, and
//! the program's own import would be a lookup that runs nothing of it
//!
//! so a module is taken from where the program left it, never half of one:
//!
//! - one bpd already took is used again — it is held from the first time
//! - one in `sys.modules` is taken when its body has finished, which is when
//!   `importlib` has cleared `__spec__._initializing`, the flag it sets for
//!   exactly as long as the body runs
//! - one part way through its body is refused, naming that
//! - one not imported at all is imported as bpd's own, unless this thread is
//!   held at the `import` event of it, which is refused, naming that
//!
//! they are not imported before the program runs. every module a debuggee has
//! that a bare run does not is a program that can tell it is debugged —
//! `the_only_modules_a_debuggee_gains_are_the_ones_written_down`, in
//! `crates/bpd/tests/launch_parity.rs`, holds that list to two
//!
//! `asyncio` is read and never imported — see [`asyncio`]

use std::collections::HashMap;
use std::sync::Mutex;

use pyo3::exceptions::PyRuntimeError;
use pyo3::prelude::*;
use pyo3::types::PyModule;

/// every module taken so far, by name
static HELD: Mutex<Option<HashMap<&'static str, Py<PyModule>>>> = Mutex::new(None);

fn held() -> std::sync::MutexGuard<'static, Option<HashMap<&'static str, Py<PyModule>>>> {
    HELD.lock()
        .expect("the held modules are only locked for a map lookup or insert, which do not panic")
}

/// `dis`, which is the interpreter's own reading of its bytecode
pub(crate) fn dis(python: Python<'_>) -> PyResult<Bound<'_, PyModule>> {
    module(python, "dis", "reads a code object's instructions")
}

/// `gc`
pub(crate) fn gc(python: Python<'_>) -> PyResult<Bound<'_, PyModule>> {
    module(python, "gc", "finds what holds an object")
}

/// `types`
pub(crate) fn types(python: Python<'_>) -> PyResult<Bound<'_, PyModule>> {
    module(python, "types", "tells a function from a generator")
}

/// `weakref`
pub(crate) fn weakref(python: Python<'_>) -> PyResult<Bound<'_, PyModule>> {
    module(python, "weakref", "keeps a task without keeping it alive")
}

/// `name`, taken by the rule the module documentation gives, or the reason it
/// cannot be — `reads` saying what bpd reads through it
fn module<'py>(
    python: Python<'py>,
    name: &'static str,
    reads: &str,
) -> PyResult<Bound<'py, PyModule>> {
    if let Some(module) = held().as_ref().and_then(|held| held.get(name)) {
        return Ok(module.bind(python).clone());
    }
    let modules = PyModule::import(python, "sys")?.getattr("modules")?;
    let found = modules.call_method1("get", (name,))?;
    let module = if found.is_none() {
        if crate::catches::held_importing().as_deref() == Some(name) {
            return Err(PyRuntimeError::new_err(format!(
                "this thread is held at the program's `import {name}`, before it has \
                 run, and bpd {reads} through `{name}` — importing it now would be \
                 running the program's import as bpd's own. ask again from another \
                 stop, or once the import is done"
            )));
        }
        // what the import raised is the answer, as it raised it: a program that
        // made `dis` unimportable is told the `ModuleNotFoundError` it caused
        PyModule::import(python, name)?
    } else {
        found.cast_into::<PyModule>()?
    };
    if initializing(&module)? {
        return Err(PyRuntimeError::new_err(format!(
            "the program is part way through importing `{name}`, and bpd {reads} \
             through it — the module has only as much of its body as has run. ask \
             again once the import is done"
        )));
    }
    held()
        .get_or_insert_with(HashMap::new)
        .insert(name, module.clone().unbind());
    Ok(module)
}

/// whether a module's body is still running, as `importlib` marks it
fn initializing(module: &Bound<'_, PyAny>) -> PyResult<bool> {
    let spec = match module.getattr("__spec__") {
        Ok(spec) if !spec.is_none() => spec,
        // a module with no spec was not made by `importlib`, and there is no
        // import of it to be part way through
        _ => return Ok(false),
    };
    match spec.getattr("_initializing") {
        Ok(flag) => flag.is_truthy(),
        // `importlib` deletes nothing, but a spec made by hand need not have it
        Err(_) => Ok(false),
    }
}

/// the program's `asyncio`, if it has finished importing it
///
/// read out of `sys.modules` rather than imported, because a program with no
/// `asyncio` has no task, and importing it to find that out would be bpd
/// running the largest import of the standard library at every stop. one part
/// way through its body has no loop running either, since a loop is started
/// from the finished module
pub(crate) fn asyncio(python: Python<'_>) -> PyResult<Option<Bound<'_, PyAny>>> {
    let modules = PyModule::import(python, "sys")?.getattr("modules")?;
    let module = modules.call_method1("get", ("asyncio",))?;
    if module.is_none() || initializing(&module)? {
        return Ok(None);
    }
    Ok(Some(module))
}
