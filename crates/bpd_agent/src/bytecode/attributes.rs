//! where a code object uses attributes, and what a line of a class declares
//!
//! both are read from the bytecode rather than from the source, for the reason
//! every binding is: the code is what the interpreter runs. a line of a `.by`
//! and a line of a `.py` are the same question, and names come back the way the
//! interpreter spells them — `__x` in a class `A` is `_A__x` here and in every
//! instruction that uses it

use std::collections::{BTreeMap, BTreeSet};

use bpd_core::AccessKind;
use pyo3::ffi;
use pyo3::prelude::*;
use pyo3::types::{PyCode, PyInt, PyString, PyTuple};

use super::{read, stacks};
use crate::code::Unit;
use crate::interpframe;

/// one instruction that uses an attribute
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Site {
    /// the attribute it names
    pub(crate) name: String,
    /// what it does to it
    pub(crate) kind: AccessKind,
    /// whether it is `super().name`, which cpython makes one instruction of
    pub(crate) through_super: bool,
    /// the slot of `localsplus` holding the top of the operand stack as the
    /// instruction is about to run
    ///
    /// the object the attribute is used on, for every one of them. what a
    /// store is about to put there is the slot below, and so is the class a
    /// `super` starts after, with `super` itself below that
    ///
    /// `None` for an instruction cpython's own walk of the code never reaches,
    /// which is one that never runs
    pub(crate) top: Option<usize>,
}

/// what an instruction does to the attribute it names, if it names one
fn uses(opname: &str) -> Option<AccessKind> {
    match opname {
        "LOAD_ATTR" | "LOAD_SUPER_ATTR" => Some(AccessKind::Read),
        "STORE_ATTR" => Some(AccessKind::Write),
        "DELETE_ATTR" => Some(AccessKind::Delete),
        _ => None,
    }
}

/// whether the argument of an instruction is the name of an attribute
pub(super) fn names_an_attribute(opname: &str) -> bool {
    uses(opname).is_some()
}

/// the instructions of `code` that use an attribute named in `wanted`, by offset
pub(crate) fn sites(
    code: &Bound<'_, PyAny>,
    wanted: &BTreeSet<String>,
) -> PyResult<BTreeMap<u32, Site>> {
    let kept = read(code)?;
    let mut sites = BTreeMap::new();
    let mut below = None;
    for one in &kept.instructions {
        let (Some(name), Some(kind)) = (&one.attribute, uses(&one.opname)) else {
            continue;
        };
        if !wanted.contains(name) {
            continue;
        }
        let locals = match below {
            Some(locals) => locals,
            None => *below.insert(interpframe::nlocalsplus(code)?),
        };
        let top = stacks::at(code, one.offset)?.map(|stack| {
            let depth = stack.len();
            assert!(
                depth > 0,
                "`{}` at offset {} takes the object it uses `{name}` on from the \
                 stack, so the stack is not empty there",
                one.opname,
                one.offset
            );
            locals + depth - 1
        });
        sites.insert(
            one.offset,
            Site {
                name: name.clone(),
                kind,
                through_super: one.opname == "LOAD_SUPER_ATTR",
                top,
            },
        );
    }
    Ok(sites)
}

/// the attributes one line of a file declares, and the class it declares them on
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Declared {
    /// each name, and whether the class's own **body** declares it
    ///
    /// one stored through a method's first parameter is on the instance, so a
    /// class of its own further down the hierarchy does not hide it
    pub(crate) names: BTreeMap<String, bool>,
    /// `__qualname__` of the class
    pub(crate) class: String,
    /// the `__firstlineno__` its body gives the class
    pub(crate) line: Option<i64>,
    /// the `__firstlineno__` of every **other** class body of the file with
    /// that qualified name
    pub(crate) others: BTreeSet<i64>,
}

/// the names a class body binds that the compiler wrote rather than the program
///
/// they are on the class's first line, where they would otherwise make a
/// breakpoint on `class A:` one on `__module__`. measured on 3.13, 3.14 and 3.15;
/// a name with a `.` in front is one no program can write
fn is_the_compilers(name: &str) -> bool {
    name.starts_with('.')
        || matches!(
            name,
            "__module__"
                | "__qualname__"
                | "__firstlineno__"
                | "__static_attributes__"
                | "__type_params__"
                | "__classcell__"
                | "__classdict__"
                | "__classdictcell__"
                | "__annotations__"
                | "__annotate__"
                | "__annotate_func__"
                | "__conditional_annotations__"
        )
}

/// one instruction, with the line it is on and its argument as an object
///
/// not [`super::Instruction`], which is kept for as long as the code lives and so
/// holds nothing from the line table — see [`super::Read`]
struct Lined<'py> {
    opname: String,
    argval: Bound<'py, PyAny>,
    line: Option<u32>,
}

/// every instruction of a code object but the prefixes and the padding
fn lined<'py>(code: &Bound<'py, PyAny>) -> PyResult<Vec<Lined<'py>>> {
    let dis = crate::stdlib::dis(code.py())?;
    let mut all = Vec::new();
    for entry in dis.call_method1("get_instructions", (code,))?.try_iter()? {
        let entry = entry?;
        let opname: String = entry.getattr("opname")?.extract()?;
        if matches!(opname.as_str(), "EXTENDED_ARG" | "NOP" | "CACHE") {
            continue;
        }
        all.push(Lined {
            argval: entry.getattr("argval")?,
            line: entry.getattr("line_number")?.extract()?,
            opname,
        });
    }
    Ok(all)
}

/// whether a unit is a class's body
///
/// a function's code is optimized and has a namespace of its own, and so has
/// everything nested in one. a class body has neither, and the only other code
/// that has neither is a module's
fn is_a_class_body(unit: &Unit, python: Python<'_>) -> PyResult<bool> {
    let flags: i32 = unit.code.bind(python).getattr("co_flags")?.extract()?;
    Ok(flags & (ffi::CO_OPTIMIZED | ffi::CO_NEWLOCALS) == 0 && unit.qualname != "<module>")
}

/// what the lines `asked` selects declare, or `None` when they declare nothing
///
/// `units` is every code object of the file. a line is inside one class, so the
/// first that declares something on it is the only one
pub(crate) fn declared(
    python: Python<'_>,
    units: &[Unit],
    asked: impl Fn(u32) -> bool,
) -> PyResult<Option<Declared>> {
    let mut found: Option<(&Unit, BTreeMap<String, bool>)> = None;
    for unit in units {
        if !unit.lines.keys().any(|line| asked(*line)) {
            continue;
        }
        let (body, names, in_the_body) = if is_a_class_body(unit, python)? {
            (unit, bound_in_a_body(unit.code.bind(python), &asked)?, true)
        } else {
            let Some((body, member)) = class_around(python, units, unit)? else {
                continue;
            };
            let code = unit.code.bind(python);
            let name: String = code.getattr("co_name")?.extract()?;
            if name == "__annotate__" {
                (body, annotated(&lined(code)?, &asked, false), true)
            } else if member.is_static {
                continue;
            } else {
                (body, stored_through_self(code, &asked)?, false)
            }
        };
        if names.is_empty() {
            continue;
        }
        let (first, all) = found.get_or_insert_with(|| (body, BTreeMap::new()));
        if first.qualname != body.qualname || first.first_line != body.first_line {
            continue;
        }
        for name in names {
            *all.entry(name).or_insert(false) |= in_the_body;
        }
    }
    let Some((body, names)) = found else {
        return Ok(None);
    };

    let line = first_line_given(body.code.bind(python))?;
    let mut others = BTreeSet::new();
    for unit in units {
        if unit.qualname == body.qualname
            && is_a_class_body(unit, python)?
            && let Some(other) = first_line_given(unit.code.bind(python))?
            && Some(other) != line
        {
            others.insert(other);
        }
    }
    Ok(Some(Declared {
        names,
        class: body.qualname.clone(),
        line,
        others,
    }))
}

/// the names a class body binds on the lines asked about
fn bound_in_a_body(
    code: &Bound<'_, PyAny>,
    asked: &impl Fn(u32) -> bool,
) -> PyResult<BTreeSet<String>> {
    let all = lined(code)?;
    let mut names = annotated(&all, asked, true);
    for one in &all {
        if one.opname == "STORE_NAME" && one.line.is_some_and(asked) {
            let name: String = one.argval.extract()?;
            if !is_the_compilers(&name) {
                names.insert(name);
            }
        }
    }
    Ok(names)
}

/// the names annotated on the lines asked about, which is how a dataclass
/// declares a field with no default
///
/// `c: int` compiles to `annotations['c'] = int`, and the line is the one the
/// name's own `LOAD_CONST` is on: 3.14 puts the store on the class's line. a
/// class body names `__annotations__`, which is what tells it from the program's
/// own `registry['c'] = 1`; 3.14's `__annotate__` holds the dict on the stack and
/// contains nothing the program wrote but the annotations
fn annotated(all: &[Lined<'_>], asked: &impl Fn(u32) -> bool, in_a_body: bool) -> BTreeSet<String> {
    all.windows(3)
        .filter(|three| {
            three[2].opname == "STORE_SUBSCR"
                && three[1].opname == "LOAD_CONST"
                && three[1].line.is_some_and(asked)
                && if in_a_body {
                    three[0].opname == "LOAD_NAME"
                        && three[0]
                            .argval
                            .extract::<String>()
                            .is_ok_and(|name| name == "__annotations__")
                } else {
                    three[0].opname == "COPY"
                }
        })
        .filter_map(|three| three[1].argval.extract::<String>().ok())
        .collect()
}

/// the names stored through a method's first parameter on the lines asked about
fn stored_through_self(
    code: &Bound<'_, PyAny>,
    asked: &impl Fn(u32) -> bool,
) -> PyResult<BTreeSet<String>> {
    let mut names = BTreeSet::new();
    if code.getattr("co_argcount")?.extract::<u32>()? == 0 {
        return Ok(names);
    }
    let own: String = code.getattr("co_varnames")?.get_item(0)?.extract()?;
    for two in lined(code)?.windows(2) {
        let [before, store] = two else {
            unreachable!("a window of two holds two")
        };
        if store.opname == "STORE_ATTR"
            && store.line.is_some_and(asked)
            && last_loaded(before)?.as_deref() == Some(own.as_str())
        {
            names.insert(store.argval.extract()?);
        }
    }
    Ok(names)
}

/// the variable an instruction leaves on top of the stack, if it loads one
///
/// a fused instruction loads two, or stores one and loads the other, and in each
/// the second name is what ends up on top
fn last_loaded(one: &Lined<'_>) -> PyResult<Option<String>> {
    match one.opname.as_str() {
        "LOAD_FAST" | "LOAD_FAST_BORROW" | "LOAD_FAST_CHECK" | "LOAD_DEREF" => {
            Ok(Some(one.argval.extract()?))
        }
        "LOAD_FAST_LOAD_FAST" | "LOAD_FAST_BORROW_LOAD_FAST_BORROW" | "STORE_FAST_LOAD_FAST" => {
            Ok(Some(one.argval.cast::<PyTuple>()?.get_item(1)?.extract()?))
        }
        _ => Ok(None),
    }
}

/// one code object a class body makes a function of
struct Member {
    qualname: String,
    first_line: u32,
    /// whether the body hands it to `staticmethod`, whose first parameter is an
    /// argument like any other
    is_static: bool,
}

/// the class whose body makes a function of `unit`, when one does
fn class_around<'a>(
    python: Python<'_>,
    units: &'a [Unit],
    unit: &Unit,
) -> PyResult<Option<(&'a Unit, Member)>> {
    let Some((outer, _)) = unit.qualname.rsplit_once('.') else {
        return Ok(None);
    };
    for body in units {
        if body.qualname != outer || !is_a_class_body(body, python)? {
            continue;
        }
        let member = members(body.code.bind(python))?
            .into_iter()
            .find(|one| one.qualname == unit.qualname && one.first_line == unit.first_line);
        if let Some(member) = member {
            return Ok(Some((body, member)));
        }
    }
    Ok(None)
}

/// the functions a class body makes, in the order it makes them
fn members(body: &Bound<'_, PyAny>) -> PyResult<Vec<Member>> {
    let mut members = Vec::new();
    let mut is_static = false;
    for one in lined(body)? {
        match one.opname.as_str() {
            "LOAD_NAME" if one.argval.extract::<String>()? == "staticmethod" => is_static = true,
            "STORE_NAME" => is_static = false,
            "LOAD_CONST" if one.argval.is_instance_of::<PyCode>() => {
                member(&one.argval, is_static, &mut members)?;
            }
            _ => {}
        }
    }
    Ok(members)
}

/// add a code object a class body loads, going through the scope a generic
/// method's type parameters are in, which cpython puts around the method
fn member(code: &Bound<'_, PyAny>, is_static: bool, into: &mut Vec<Member>) -> PyResult<()> {
    let name: String = code.getattr("co_name")?.extract()?;
    if name.starts_with("<generic parameters of ") {
        for constant in code.getattr("co_consts")?.try_iter()? {
            let constant = constant?;
            if constant.is_instance_of::<PyCode>() {
                member(&constant, is_static, into)?;
            }
        }
        return Ok(());
    }
    into.push(Member {
        qualname: code.getattr("co_qualname")?.extract()?,
        first_line: code.getattr("co_firstlineno")?.extract()?,
        is_static,
    });
    Ok(())
}

/// the line a class body stores as the class's `__firstlineno__`
///
/// read from what the body stores rather than from `co_firstlineno`, because it
/// is compared with what the class then holds and the two need not agree: a
/// build that maps its lines maps the code object's and not this constant
fn first_line_given(body: &Bound<'_, PyAny>) -> PyResult<Option<i64>> {
    for two in lined(body)?.windows(2) {
        let [value, store] = two else {
            unreachable!("a window of two holds two")
        };
        if store.opname == "STORE_NAME"
            && store.argval.is_instance_of::<PyString>()
            && store.argval.extract::<String>()? == "__firstlineno__"
            && value.argval.is_instance_of::<PyInt>()
        {
            return Ok(Some(value.argval.extract()?));
        }
    }
    Ok(None)
}

/// whether the file has a class body with this qualified name that gives its
/// class this first line, or any at all when the class no longer says which
pub(crate) fn holds_the_class(
    python: Python<'_>,
    units: &[Unit],
    qualname: &str,
    line: Option<i64>,
) -> PyResult<bool> {
    for unit in units {
        if unit.qualname == qualname
            && is_a_class_body(unit, python)?
            && (line.is_none() || first_line_given(unit.code.bind(python))? == line)
        {
            return Ok(true);
        }
    }
    Ok(false)
}
