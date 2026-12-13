//! django templates: the two code objects bpd watches, and what it reads there
//!
//! django does not compile a template to python. `Template.compile_nodelist`
//! builds a tree of `Node` objects and rendering walks it, so there is no code
//! object for a template line and no source map that could produce one. what
//! there is instead is one method that runs once per node —
//! `Node.render_annotated` — which is a normal python function with a normal
//! code object, and PEP 669 can watch that one code object locally
//!
//! ## the two hooks
//!
//! - `PY_START` on `Node.render_annotated` is how a template line is reached.
//!   the frame it starts has `self`, the node about to render, and `context`
//! - `PY_RETURN` on `Template.__init__` is how a template is *seen*. it
//!   compiles its nodelist as its last act, so the frame that is returning
//!   holds a fully built template with its `origin` and its `nodelist`
//!
//! the second is what makes the first bindable. asking django for a template
//! instead — `engine.get_template(name)` — would **parse** it and populate the
//! loader cache, which is the debugger changing the program. so bpd only ever
//! observes what django loads on its own, and a breakpoint in a template django
//! has not parsed is unbound with that as the reason until it does
//!
//! they are **not** armed on the same condition. `Template.__init__` is armed
//! for as long as django's template machinery is loaded, whatever the
//! breakpoint set holds: a parse bpd did not see is one it never sees again,
//! because django's cached loader keeps the template it built and does not
//! parse that file a second time. `Node.render_annotated` is the expensive
//! one, once per node rendered, and it is armed only while a breakpoint really
//! is bound in a template
//!
//! ## what django will never render
//!
//! a template that opens with `{% extends %}` renders almost none of its own
//! tree: `ExtendsNode.render` renders the *parent's* nodelist, and the parent's
//! `BlockNode.render` reaches back for the overriding block and renders its
//! **body** directly. so the child's `{% block %}` node is never passed to
//! `render_annotated`, and anything the child holds outside every block is
//! never rendered at all. binding to one of those lines would be reporting a
//! breakpoint that can never fire — see [`Region`]
//!
//! the one exception is the body of a `{% partialdef %}`, which django renders
//! from the partial rather than from the tree it was parsed into, so it is
//! rendered wherever it is defined — see [`entries`]
//!
//! ## the one place a frame is materialised to decide
//!
//! everywhere else in this crate an event is answered from a code object's
//! address and a line number, and a frame is built only once a stop is decided.
//! here it cannot be: the node is the whole question and the node is only
//! reachable through the frame. what bounds it is that the hook is on one code
//! object, armed only while a template breakpoint is set, and that the first
//! thing read is an integer compared against the lines any template breakpoint
//! is bound to

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, RwLock};

use bpd_core::{Binding, SourceBreakpoint, Unbound};
use pyo3::prelude::*;
use pyo3::types::{PyType, PyWeakrefReference};

use crate::conditions::Plan;
use crate::events;
use crate::files::{self, FileId};

/// the module every hook is resolved from
///
/// by import name rather than by path: where django is on disk is not something
/// bpd should be guessing at, and `sys.modules` is the interpreter's own answer
const TEMPLATE_MODULE: &str = "django.template.base";

/// where `{% extends %}` and `{% block %}` live
///
/// a separate module from [`TEMPLATE_MODULE`], and it is read at a different
/// time — see [`Tags`]
const LOADER_TAGS_MODULE: &str = "django.template.loader_tags";

/// the code objects bpd watches, resolved once django is importable
#[derive(Debug)]
struct Hooks {
    /// `Node.render_annotated`, where a template line is reached
    render: Py<PyAny>,
    /// `Template.__init__`, where a template becomes visible
    init: Py<PyAny>,
    /// `Template` itself, which the census finds the parses made before an
    /// attach by — see [`census`]
    template: Py<PyAny>,
    /// the `Node.render_annotated` function itself
    ///
    /// what makes "does this node's class override it" answerable. `TextNode`
    /// does, so a line of literal text produces no event and cannot hold a
    /// breakpoint — and binding has to know that rather than reporting a
    /// breakpoint that silently never fires
    inherited: Py<PyAny>,
    /// `django.template.base.Parser`, which a filter expression compiles against
    parser: Py<PyAny>,
    /// `django.template.base.FilterExpression`, django's own expression parser
    ///
    /// held rather than imported when it is wanted, for the reason every other
    /// handle the agent uses is: reaching the import system from inside a
    /// monitoring callback is what corrupted line numbers once already
    filter_expression: Py<PyAny>,
}

/// the two `django.template.loader_tags` classes a walk is decided against
///
/// held apart from [`Hooks`] because they cannot be read at the same time.
/// `sys.modules` holds a module object from the moment its import *begins*, so
/// a lookup that happens while `django.template.loader_tags` is executing finds
/// a module with none of its names on it yet — and django imports that module
/// while building an `Engine`, which is exactly when the agent is being asked
/// to resolve breakpoints
///
/// so these are read at the one moment the module is certainly finished: a
/// `Template` exists, therefore an `Engine` exists, therefore the engine's
/// builtin tag libraries — of which this is one — were imported
#[derive(Debug)]
struct Tags {
    /// `ExtendsNode`, which makes almost all of a template unrenderable
    extends: Py<PyAny>,
    /// `BlockNode`, the one door back into a template an `{% extends %}` skips
    block: Py<PyAny>,
}

/// one text of a template file that django holds a parse of
///
/// a file has as many of these as it has texts django still renders. an edit
/// written into a file keeps the file's identity, so a parse of the new text
/// is a second version of the same file rather than a file bpd has seen — and
/// a program can hold the parse of the old text and go on rendering it, the
/// way a python module compiled again leaves the old module's code callable
/// by anything still holding it. so a template breakpoint is answered from
/// every version, each from its own lines, for the reason a python one binds
/// in every code object compiled from its file
#[derive(Debug)]
struct Version {
    /// the text django parsed, its `Template.source`
    ///
    /// what tells a parse of a new text from another parse of the same one. a
    /// loader that does not cache builds a `Template` per render, and each of
    /// those is this version again rather than one more
    source: String,
    /// the lines of this text breakpoints can bind to
    parsed: Parsed,
    /// a weak reference to every nodelist django renders this text from
    ///
    /// what says the version can still render. a version is held while any of
    /// them lives, and a nodelist is what renders: a `PartialTemplate` the
    /// program holds keeps its body rendering after the loaders have let the
    /// `Template` it came from go, measured against django 6.1. weak, because a
    /// debugger that kept the parse alive would be keeping a text rendering that
    /// the program let go
    entries: Vec<Py<PyWeakrefReference>>,
}

/// one template django has parsed, as far as breakpoints are concerned
#[derive(Debug, Default)]
struct Parsed {
    /// line -> the node classes that render at it, in tree order
    ///
    /// only nodes that render through `Node.render_annotated`. a node whose
    /// class overrides it reaches no event, so a line that has only those is
    /// not a line a breakpoint can bind to
    lines: BTreeMap<u32, Vec<String>>,
}

#[derive(Debug, Default)]
struct State {
    hooks: Option<Hooks>,
    /// resolved the first time a template is walked, and not before
    tags: Option<Tags>,
    /// every text of every template file django holds a parse of, by the
    /// identity of the file it came from, in the order django parsed them
    ///
    /// a file is here only while it has a version, and a version only while it
    /// can render — see [`prune`]
    parsed: BTreeMap<FileId, Vec<Version>>,
    /// `origin.name` -> that file's identity, worked out when it was registered
    ///
    /// so the event path never calls `stat`: by the time a node's line has
    /// matched, the string its origin carries is already known
    by_name: BTreeMap<String, FileId>,
    /// what a bound template breakpoint does, by the template and line it is on
    armed: BTreeMap<(FileId, u32), Vec<Arc<Plan>>>,
    /// every line any template breakpoint is bound to, whatever the template
    ///
    /// the event path's first question, and the one that rejects almost every
    /// node for the cost of one integer comparison
    lines: BTreeSet<u32>,
}

static STATE: RwLock<State> = RwLock::new(State {
    hooks: None,
    tags: None,
    parsed: BTreeMap::new(),
    by_name: BTreeMap::new(),
    armed: BTreeMap::new(),
    lines: BTreeSet::new(),
});

fn read() -> std::sync::RwLockReadGuard<'static, State> {
    STATE
        .read()
        .expect("the template lock is only held for map operations, which do not panic")
}

fn write() -> std::sync::RwLockWriteGuard<'static, State> {
    STATE
        .write()
        .expect("the template lock is only held for map operations, which do not panic")
}

/// find the two code objects, if django's template machinery is loaded
///
/// `sys.modules` rather than `import`: importing django from the agent would
/// put a package in the debuggee that the program never asked for, and doing it
/// from inside a monitoring callback is the trap that corrupted line numbers
/// once already. so this only ever finds a django the program imported itself
///
/// a module is in `sys.modules` from the moment its import **begins**, so a
/// lookup can land on one whose body has not run yet and which has none of its
/// names. `django.template.base` is imported while the agent is being asked to
/// resolve breakpoints — the import of one django module registers a file,
/// which is what makes the agent look again — so this is a state that really
/// happens rather than a defensive branch
///
/// it is not an error and it is not a missed template: nothing can have been
/// parsed by a module that has not finished importing. the answer is "not yet",
/// and the next file django loads asks again
///
/// returns whether the hooks are available now
pub(crate) fn resolve_hooks(python: Python<'_>) -> PyResult<bool> {
    if read().hooks.is_some() {
        return Ok(true);
    }

    let modules = PyModule::import(python, "sys")?.getattr("modules")?;
    let Ok(module) = modules.get_item(TEMPLATE_MODULE) else {
        return Ok(false);
    };
    let (Ok(node), Ok(template), Ok(parser), Ok(filter_expression)) = (
        module.getattr("Node"),
        module.getattr("Template"),
        module.getattr("Parser"),
        module.getattr("FilterExpression"),
    ) else {
        return Ok(false);
    };

    let inherited = node.getattr("render_annotated")?;
    let render = inherited.getattr("__code__")?;
    let init = template.getattr("__init__")?.getattr("__code__")?;

    write().hooks = Some(Hooks {
        render: render.unbind(),
        init: init.unbind(),
        template: template.unbind(),
        inherited: inherited.unbind(),
        parser: parser.unbind(),
        filter_expression: filter_expression.unbind(),
    });
    Ok(true)
}

/// the loader-tag classes, read from a module that has finished importing
///
/// only ever called from [`registered`], where a `Template` has just been built
/// — see [`Tags`] for why the timing is the whole of it
fn resolve_tags(python: Python<'_>) -> PyResult<(Py<PyAny>, Py<PyAny>)> {
    if let Some(tags) = &read().tags {
        return Ok((tags.extends.clone_ref(python), tags.block.clone_ref(python)));
    }

    let modules = PyModule::import(python, "sys")?.getattr("modules")?;
    let Ok(loader_tags) = modules.get_item(LOADER_TAGS_MODULE) else {
        unreachable!(
            "a django `Template` was built, so an `Engine` imported its \
             builtin tag libraries, of which `django.template.loader_tags` is \
             one"
        );
    };
    let extends = loader_tags.getattr("ExtendsNode")?.unbind();
    let block = loader_tags.getattr("BlockNode")?.unbind();

    let pair = (extends.clone_ref(python), block.clone_ref(python));
    write().tags = Some(Tags { extends, block });
    Ok(pair)
}

/// whether django's template machinery is loaded in this process
///
/// what separates "that file is not python and nothing could have parsed it"
/// from "django is here and has not parsed it yet", which are different things
/// to tell a user about an unbound breakpoint
pub(crate) fn available() -> bool {
    read().hooks.is_some()
}

/// the code objects the hooks are on, for whoever arms them
pub(crate) fn hook_codes(python: Python<'_>) -> Vec<Py<PyAny>> {
    read().hooks.as_ref().map_or_else(Vec::new, |hooks| {
        vec![hooks.render.clone_ref(python), hooks.init.clone_ref(python)]
    })
}

/// what the template breakpoints want of one code object
///
/// half of what the interpreter is told about it, for the reason
/// [`crate::breakpoints::local`] is half: `set_local_events` replaces a code
/// object's whole mask
///
/// `Template.__init__` is watched whenever the hooks are resolved, with no
/// breakpoint asking. it was once watched only while a breakpoint was one a
/// parse could answer, and a template django parsed before such a
/// breakpoint existed was never seen: the cached loader hands the same
/// `Template` back on every later `get_template` and never builds it again, so
/// the breakpoint stayed `NotLoaded` — saying django had not parsed a file it
/// had — while the template rendered under it. it is one call and one `stat`
/// per template django builds, which under the cached loader is once per file
/// until the loaders are reset, and the walk itself is only made the first
/// time a text of a file is seen — see [`registered`].
/// `a_breakpoint_set_after_django_parsed_the_template_binds_and_stops` is that
/// program
pub(crate) fn local(address: usize) -> events::Local {
    let state = read();
    let Some(hooks) = &state.hooks else {
        return events::Local::default();
    };

    events::Local {
        line: false,
        instruction: false,
        py_return: hooks.init.as_ptr() as usize == address,
        py_start: !state.armed.is_empty() && hooks.render.as_ptr() as usize == address,
    }
}

/// whether this code object is one the hooks are on
///
/// asked on the `PY_START` path before anything else, because the answer
/// decides whether the interpreter may be told to forget the code object
pub(crate) fn is_render_hook(address: usize) -> bool {
    read()
        .hooks
        .as_ref()
        .is_some_and(|hooks| hooks.render.as_ptr() as usize == address)
}

/// whether this code object is the one a template becomes visible through
pub(crate) fn is_init_hook(address: usize) -> bool {
    read()
        .hooks
        .as_ref()
        .is_some_and(|hooks| hooks.init.as_ptr() as usize == address)
}

/// register the template a returning `Template.__init__` has just built
///
/// returns every file whose template breakpoints may now have another answer:
/// the one just parsed, when its text is one bpd has not walked, and any whose
/// last parse the program has let go since — see [`prune`]
///
/// a sighting is of the file's identity, not of its name, so the name is
/// `stat`ed on every template django builds. a file replaced by rename — an
/// editor's safe write — is a new file at the same path, and django's parse of
/// it is a template bpd has never seen. skipping a parse because its name had
/// been seen left that file unwalked and its breakpoints `NotLoaded`, saying
/// django had not parsed a file it had.
/// `a_template_replaced_by_rename_is_bound_against_the_new_file` is that
/// program
///
/// and a sighting of a file already seen is of a **text**, not of the file. an
/// edit written into the file keeps its identity, and when bpd walked only the
/// first parse of an identity the parse of the new text was never walked: its
/// breakpoints were answered from the old text's lines while django rendered
/// the new one, and never fired.
/// `a_template_edited_in_place_is_bound_against_the_new_parse` is that program
pub(crate) fn registered(python: Python<'_>) -> PyResult<BTreeSet<FileId>> {
    let frame = events::current_frame(python)?;
    let Ok(template) = frame.getattr("f_locals")?.get_item("self") else {
        // the frame of `Template.__init__` has `self` bound before its body
        // runs, so this cannot happen for the code object the hook is on
        unreachable!("`Template.__init__` returned without `self` in its frame");
    };
    seen(python, &template)
}

/// `Template`, when django's template machinery is loaded, for the census to
/// find the parses the program made before bpd attached
///
/// `Template.__init__` is how bpd sees a parse, and one made before an attach
/// is one that hook never saw: a warm server parsed its templates once and
/// renders them from its cached loader, which never parses them again. so an
/// attach looks for every live `Template` the way it looks for every live
/// function, and walks each as if its `__init__` had just returned
pub(crate) fn census(python: Python<'_>) -> PyResult<Option<Bound<'_, PyType>>> {
    if !resolve_hooks(python)? {
        return Ok(None);
    }
    let state = read();
    let Some(hooks) = &state.hooks else {
        unreachable!("the hooks were resolved by the call above, and are never unset");
    };
    Ok(Some(
        hooks.template.bind(python).clone().cast_into::<PyType>()?,
    ))
}

/// a template that has been built, walked and recorded the way
/// [`registered`] records the one whose `__init__` just returned
pub(crate) fn seen(python: Python<'_>, template: &Bound<'_, PyAny>) -> PyResult<BTreeSet<FileId>> {
    let template = template.clone();
    let origin = template.getattr("origin")?;
    let name = origin.getattr("name")?;
    let Ok(name) = name.extract::<String>() else {
        return Ok(BTreeSet::new());
    };
    // a template compiled from a string carries `<unknown source>`, which is
    // not a file and never resolves. it is left out for the reason a code
    // object whose `co_filename` is not a file is: nothing could ever bind to
    // it, and retaining one per parse would grow without bound
    let Ok(identity) = files::identify(std::path::Path::new(&name)) else {
        return Ok(BTreeSet::new());
    };

    // the versions the program has let go are dropped first, so that a loader
    // that does not cache, building a `Template` per render, keeps one weak
    // reference per parse that is alive rather than one per parse it ever made
    let mut changed = prune(python);

    let source: String = template.getattr("source")?.extract()?;
    let entries = entries(&template)?;
    let mut held = entries
        .iter()
        .map(|nodelist| PyWeakrefReference::new(nodelist).map(Bound::unbind))
        .collect::<PyResult<Vec<_>>>()?;
    if joined(&identity, &source, &mut held) {
        return Ok(changed);
    }

    let inherited = {
        let state = read();
        let Some(hooks) = &state.hooks else {
            unreachable!("the init hook only fires while the hooks are resolved");
        };
        hooks.inherited.clone_ref(python)
    };
    let (extends, block) = resolve_tags(python)?;
    let classes = Classes {
        inherited: inherited.bind(python),
        extends: extends.bind(python),
        block: block.bind(python),
    };

    // every nodelist django renders this template from is walked once, from
    // its own entry and as rendered: the template's own, and the body of each
    // partial it defines. a nodelist that is an entry is not walked again from
    // wherever its definition sits, because where the definition sits is not
    // what decides whether django renders it
    let starts: BTreeSet<usize> = entries
        .iter()
        .map(|nodelist| nodelist.as_ptr() as usize)
        .collect();
    let mut parsed = Parsed::default();
    for nodelist in &entries {
        walk(
            nodelist,
            &classes,
            &name,
            Region::Rendered,
            &starts,
            &mut parsed,
        )?;
    }

    // another thread may have walked the same text while this one did, and
    // two versions of one text would report every node of it twice
    if joined(&identity, &source, &mut held) {
        return Ok(changed);
    }
    {
        let mut state = write();
        state.by_name.insert(name, identity.clone());
        state
            .parsed
            .entry(identity.clone())
            .or_default()
            .push(Version {
                source,
                parsed,
                entries: held,
            });
    }
    changed.insert(identity);
    Ok(changed)
}

/// add a parse to the version of `identity` that has the same text, if bpd
/// has one, and say whether it did
///
/// the references are moved under the lock and nothing else is done there:
/// see [`prune`] for why nothing that calls into the interpreter may be
fn joined(identity: &FileId, source: &str, held: &mut Vec<Py<PyWeakrefReference>>) -> bool {
    let mut state = write();
    let Some(version) = state
        .parsed
        .get_mut(identity)
        .and_then(|versions| versions.iter_mut().find(|version| version.source == source))
    else {
        return false;
    };
    version.entries.append(held);
    true
}

/// drop every version the program no longer holds a nodelist of, and say
/// which files lost one
///
/// a version nothing can render is not one a breakpoint may be answered from.
/// left in, the reset a template edit brings — `runserver`'s autoreloader
/// resets the loaders, which lets go of the only parse of the old text —
/// would leave a breakpoint bound to a line of a text that will never render
/// again, while django renders the new one. so a breakpoint is answered from
/// the versions that are held at the moment it is resolved, and every
/// resolution prunes first
///
/// the template lock is held for map operations and increfs only, for the
/// reason [`crate::bytecode`]'s table is: following a weak reference or
/// dropping one can wait on the interpreter, and on a free-threaded build a
/// thread waiting on this lock while attached is one a collection's stop of
/// the world waits for forever. so the references are cloned out, followed
/// with the lock released, and the dead ones are dropped after the guard
pub(crate) fn prune(python: Python<'_>) -> BTreeSet<FileId> {
    let references: Vec<Py<PyWeakrefReference>> = read()
        .parsed
        .values()
        .flatten()
        .flat_map(|version| version.entries.iter())
        .map(|reference| reference.clone_ref(python))
        .collect();
    let dead: BTreeSet<usize> = references
        .iter()
        .filter(|reference| reference.bind(python).upgrade().is_none())
        .map(|reference| reference.as_ptr() as usize)
        .collect();
    drop(references);
    if dead.is_empty() {
        return BTreeSet::new();
    }

    // the references themselves are held by the versions, so an address in
    // `dead` cannot have been reused by the time the lock is taken again
    let mut changed = BTreeSet::new();
    let mut gone = Vec::new();
    {
        let mut state = write();
        for (identity, versions) in &mut state.parsed {
            for version in versions.iter_mut() {
                let (died, live): (Vec<_>, Vec<_>) = std::mem::take(&mut version.entries)
                    .into_iter()
                    .partition(|reference| dead.contains(&(reference.as_ptr() as usize)));
                version.entries = live;
                gone.extend(died);
            }
            let before = versions.len();
            versions.retain(|version| !version.entries.is_empty());
            if versions.len() != before {
                changed.insert(identity.clone());
            }
        }
        state.parsed.retain(|_, versions| !versions.is_empty());
    }
    drop(gone);
    changed
}

/// every nodelist django renders a template from
///
/// `Template.render` renders the template's own nodelist, and that is not the
/// only way in. `{% partialdef name %}` stores its body in the parse's
/// `extra_data["partials"]` as a `PartialTemplate`, and both
/// `{% partial name %}` and the loader asked for `"file.html#name"` render
/// **that body**, directly, wherever the definition sits. so a body defined
/// under an `{% extends %}` and outside every block is rendered, though its
/// `{% partialdef %}` node never is — the region is decided by the entry a
/// nodelist is rendered from, not by the tree it was parsed into
///
/// read exactly as `Engine.get_template` reads it, `getattr(template,
/// "extra_data", {})` and then the `"partials"` key, so a template that defines
/// no partial — or a django from before partials, whose `Template` has no
/// `extra_data` at all — has its own nodelist and nothing else. that is what
/// django would render it from, rather than a guess at it
fn entries<'py>(template: &Bound<'py, PyAny>) -> PyResult<Vec<Bound<'py, PyAny>>> {
    let mut entries = vec![template.getattr("nodelist")?];
    let Ok(extra) = template.getattr("extra_data") else {
        return Ok(entries);
    };
    let Ok(partials) = extra.get_item("partials") else {
        return Ok(entries);
    };
    for partial in partials.call_method0("values")?.try_iter()? {
        entries.push(partial?.getattr("nodelist")?);
    }
    Ok(entries)
}

/// the django classes a walk is decided against, already bound
struct Classes<'py, 'a> {
    /// `Node.render_annotated`, the one function the hook is on
    inherited: &'a Bound<'py, PyAny>,
    /// `ExtendsNode`
    extends: &'a Bound<'py, PyAny>,
    /// `BlockNode`
    block: &'a Bound<'py, PyAny>,
}

/// whether django will ever call `render_annotated` on the nodes of a nodelist
///
/// a template that opens with `{% extends %}` renders **almost none of its own
/// tree**. `ExtendsNode.render` renders the *parent's* nodelist, and the
/// parent's `BlockNode.render` reaches back for the overriding block and
/// renders `block.nodelist` — the child's block *body*, directly. so
/// everything the child holds under its `{% extends %}` is skipped except the
/// bodies of its blocks, and the `{% block %}` tags themselves are skipped too
///
/// measured against django 6.1: a child that extends and holds `{{ stray }}`
/// outside any block, an `{% if %}` outside any block, and a
/// `{% block %}` tag renders none of the three, while a `{% block %}` *nested
/// inside* a rendered block body renders normally
///
/// a region belongs to the entry a nodelist is rendered from, and a partial's
/// body is an entry of its own — see [`entries`]. measured against django 6.1:
/// a `{% partialdef %}` outside every block of an extending template is not
/// rendered, and its body is, by a `{% partial %}` inside a block and by the
/// loader asked for `"child.html#name"`
///
/// this is what separates a template breakpoint that binds from one that would
/// be reported bound and never fire
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Region {
    /// django renders these nodes
    Rendered,
    /// `{% extends %}` is above these nodes and django renders none of them
    Extended,
}

/// where a node was parsed from, when the parser is what built it
///
/// `Parser.extend_nodelist` is what gives a node its `origin` and its `token`:
/// django's `Node` class carries `token = None` and no `origin` at all. so a
/// node a tag's own code built — handed a nodelist the tag made itself, or
/// rendered outside one — has neither, and a `Token` built by hand can carry
/// `lineno=None` too. none of those belongs to a file or has a line, and
/// reading `origin.name` or `token.lineno` off one as though the parser had
/// been there is an `AttributeError` raised out of a hook into django's own
/// frame. it is not a node any breakpoint can name and not a frame a stack can
/// place, and every reader asks this rather than the node.
/// `a_node_a_tags_own_code_built_has_no_line_and_breaks_nothing` renders
/// exactly that node
fn placed(node: &Bound<'_, PyAny>) -> PyResult<Option<(String, u32)>> {
    let Ok(origin) = node.getattr("origin") else {
        return Ok(None);
    };
    let Ok(file) = origin.getattr("name")?.extract::<String>() else {
        return Ok(None);
    };
    let Ok(token) = node.getattr("token") else {
        return Ok(None);
    };
    if token.is_none() {
        return Ok(None);
    }
    let Ok(line) = token.getattr("lineno") else {
        return Ok(None);
    };
    Ok(line
        .extract::<u32>()
        .ok()
        .filter(|line| *line > 0)
        .map(|line| (file, line)))
}

/// where a node being rendered was parsed from, for the stack
///
/// `None` is a node the parser did not build, which is rendered through the
/// same `Node.render_annotated` as any other and is not a template frame:
/// there is no file and no line to report it at. the python frame rendering
/// it is still in the stack, as it is for every node
pub(crate) fn placed_in_template(node: &Bound<'_, PyAny>) -> PyResult<Option<(String, u32)>> {
    placed(node)
}

/// collect every node of a nodelist and everything nested under it
///
/// `child_nodelists` is django's own answer to "what is inside this node" — a
/// `{% block %}` body, both branches of an `{% if %}` — and walking it is what
/// makes a breakpoint inside a tag bind rather than only one at the top level
///
/// a node is only kept when its origin is the template being walked. an
/// `{% extends %}` node's children are the *including* template's, and binding
/// one of them to the wrong file is exactly the quiet wrongness this project
/// refuses
///
/// `entries` are the addresses of the nodelists django renders the template
/// from, which are each walked from their own entry and never again from here
fn walk(
    nodelist: &Bound<'_, PyAny>,
    classes: &Classes<'_, '_>,
    file: &str,
    region: Region,
    entries: &BTreeSet<usize>,
    parsed: &mut Parsed,
) -> PyResult<()> {
    for node in nodelist.try_iter()? {
        let node = node?;

        // `type(node).render_annotated is Node.render_annotated`. `TextNode`
        // overrides it, so a node of literal html renders through a code object
        // the hook is not on and reaches no event. reporting a breakpoint on
        // one as bound would be reporting a breakpoint that never fires
        let renders = node
            .get_type()
            .getattr("render_annotated")?
            .is(classes.inherited.as_any());

        if region == Region::Rendered
            && renders
            && let Some((origin, line)) = placed(&node)?
            && origin == file
        {
            let class: String = node.get_type().getattr("__name__")?.extract()?;
            parsed.lines.entry(line).or_default().push(class);
        }

        // `{% extends %}` puts everything below it out of reach, and a
        // `{% block %}` down there is the one door back in: django hands its
        // body to the parent's block of the same name, which renders it
        let below = if node.is_instance(classes.extends)? {
            Region::Extended
        } else if region == Region::Extended && node.is_instance(classes.block)? {
            Region::Rendered
        } else {
            region
        };

        for name in node.getattr("child_nodelists")?.try_iter()? {
            let name = name?;
            // a partial's body is a nodelist of its own `{% partialdef %}`
            // node, and it is walked from its entry rather than from here
            if let Ok(child) = node.getattr(name.extract::<String>()?.as_str())
                && !child.is_none()
                && !entries.contains(&(child.as_ptr() as usize))
            {
                walk(&child, classes, file, below, entries, parsed)?;
            }
        }
    }
    Ok(())
}

/// bind one breakpoint against a template django has parsed
///
/// the same two rules the python side has, applied to a node tree instead of a
/// line table: a line that has no node moves to the next line that does, and a
/// request past the last such line is unbound naming it
pub(crate) fn resolve(
    request: &SourceBreakpoint,
    identity: &FileId,
    plan: &Arc<Plan>,
    armed: &mut BTreeMap<(FileId, u32), Vec<Arc<Plan>>>,
) -> Binding {
    let state = read();
    let Some(versions) = state.parsed.get(identity) else {
        return Binding::Unbound {
            reason: Unbound::NotLoaded {
                file: request.file.clone(),
                templates_available: state.hooks.is_some(),
            },
        };
    };

    // the line is the first at or after the one asked for that any version
    // renders a node on, and it is armed for all of them. that is the rule a
    // python breakpoint follows over the code objects of a file compiled
    // twice: a version with no node there does not fire, and each version
    // that has one fires at its own node, at a line that is true of the text it
    // was parsed from
    let Some(line) = versions
        .iter()
        .filter_map(|version| version.parsed.lines.range(request.line..).next())
        .map(|(&line, _)| line)
        .min()
    else {
        return Binding::Unbound {
            reason: Unbound::NoRenderedNode {
                file: request.file.clone(),
                requested: request.line,
                last_rendered: versions
                    .iter()
                    .filter_map(|version| version.parsed.lines.keys().next_back().copied())
                    .max(),
            },
        };
    };
    let nodes: Vec<String> = versions
        .iter()
        .filter_map(|version| version.parsed.lines.get(&line))
        .flatten()
        .cloned()
        .collect();

    let plans = armed.entry((identity.clone(), line)).or_default();
    plans.push(Arc::clone(plan));
    plans.sort_unstable_by_key(|plan| plan.id);

    Binding::BoundInTemplate {
        line,
        nodes,
        evaluation: plan.evaluation(),
    }
}

/// replace what the template breakpoints are bound to
pub(crate) fn rearm(armed: BTreeMap<(FileId, u32), Vec<Arc<Plan>>>) {
    let lines = armed.keys().map(|(_, line)| *line).collect();
    let mut state = write();
    state.armed = armed;
    state.lines = lines;
}

/// where a node about to render is, and what the breakpoints there do
#[derive(Debug)]
pub(crate) struct Hit {
    /// the template's path on disk, as `origin.name` carries it
    pub(crate) file: String,
    /// the line of it the node's token begins on
    pub(crate) line: u32,
    /// the breakpoints bound there, smallest id first
    pub(crate) plans: Vec<Arc<Plan>>,
}

/// what the breakpoints want of the node that is about to render, if anything
///
/// the order is the whole cost story. the node's line is an integer and it is
/// compared against the lines *any* template breakpoint is bound to, so a node
/// in a template nothing is watching costs one lookup. only once that matches
/// is the origin read and turned into a file identity, through a map built when
/// the template was registered — so nothing here touches the filesystem
pub(crate) fn rendering(python: Python<'_>) -> PyResult<Option<Hit>> {
    if read().lines.is_empty() {
        return Ok(None);
    }

    let frame = events::current_frame(python)?;
    let Ok(node) = frame.getattr("f_locals")?.get_item("self") else {
        unreachable!("`Node.render_annotated` started without `self` in its frame");
    };

    // a node built by a tag's own code has no file and no line — see
    // [`placed`]. it is not a node any breakpoint is bound to, so there is
    // nothing here to decide and nothing to guess
    let Some((file, line)) = placed(&node)? else {
        return Ok(None);
    };
    if !read().lines.contains(&line) {
        return Ok(None);
    }

    let state = read();
    let Some(identity) = state.by_name.get(&file) else {
        return Ok(None);
    };
    let Some(plans) = state.armed.get(&(identity.clone(), line)) else {
        return Ok(None);
    };

    Ok(Some(Hit {
        file,
        line,
        plans: plans.clone(),
    }))
}

/// whether this frame is a `Node.render_annotated` one
///
/// what the stack walk synthesises a template frame over. it is asked of every
/// frame of a stack that is being walked anyway, at a stop, so it is not on any
/// path that has to be cheap
pub(crate) fn is_render_frame(frame: &Bound<'_, PyAny>) -> PyResult<bool> {
    let state = read();
    let Some(hooks) = &state.hooks else {
        return Ok(false);
    };
    let address = hooks.render.as_ptr() as usize;
    drop(state);
    Ok(frame.getattr("f_code")?.as_ptr() as usize == address)
}

/// resolve an expression the way the template around it would
///
/// django's rules, not python's, and they differ in ways that are usually the
/// bug: `a.b` tries a dictionary key, then an attribute, then a list index, at
/// every step; a name that holds a callable is **called**; and `x|upper` is a
/// filter rather than a `TypeError`
///
/// it is django's own machinery throughout. `FilterExpression` parses the text
/// against a `Parser` carrying the engine's registered libraries and builtins,
/// so a filter the project installed resolves exactly as it does in the
/// template. what bpd adds is one thing: the underlying `Variable` is resolved
/// **first**, so a name the context does not hold comes back as django's own
/// `VariableDoesNotExist` rather than as the engine's `string_if_invalid`,
/// which is `''` by default and would be a debugger reporting an empty string
/// for a variable that is not there
pub(crate) fn resolve_expression<'py>(
    python: Python<'py>,
    node: &Bound<'py, PyAny>,
    context: &Bound<'py, PyAny>,
    expression: &str,
) -> PyResult<Bound<'py, PyAny>> {
    let (parser_class, filter_class) = {
        let state = read();
        let Some(hooks) = &state.hooks else {
            unreachable!(
                "a template frame is only ever synthesised over the \
                 `Node.render_annotated` hook, which is resolved with the rest"
            );
        };
        (
            hooks.parser.clone_ref(python),
            hooks.filter_expression.clone_ref(python),
        )
    };
    let origin = node.getattr("origin")?;

    // the engine the template was loaded by, so its own filter libraries are
    // the ones in scope. `context.template` is bound for the whole of a render;
    // the loader is the same answer by another route, for a context that is
    // being rendered outside one
    let engine = match context.getattr("template").and_then(|template| {
        if template.is_none() {
            Err(pyo3::exceptions::PyAttributeError::new_err(
                "this context is not bound to a template",
            ))
        } else {
            template.getattr("engine")
        }
    }) {
        Ok(engine) => engine,
        Err(_) => origin.getattr("loader")?.getattr("engine")?,
    };

    let parser = parser_class.bind(python).call1((
        pyo3::types::PyList::empty(python),
        engine.getattr("template_libraries")?,
        engine.getattr("template_builtins")?,
        origin,
    ))?;

    let filtered = filter_class.bind(python).call1((expression, parser))?;

    // a literal has no variable to fail, and `is_var` is django's own way of
    // saying which of the two this is
    if filtered.getattr("is_var")?.is_truthy()? {
        filtered
            .getattr("var")?
            .call_method1("resolve", (context,))?;
    }
    filtered.call_method1("resolve", (context,))
}

/// the node and the context a `Node.render_annotated` frame was handed
pub(crate) fn rendered<'py>(
    frame: &Bound<'py, PyAny>,
) -> PyResult<(Bound<'py, PyAny>, Bound<'py, PyAny>)> {
    let locals = frame.getattr("f_locals")?;
    let node = locals.get_item("self")?;
    let context = locals.get_item("context")?;
    Ok((node, context))
}
