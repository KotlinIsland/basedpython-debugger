//! a breakpoint in a django template, against a real django rendering it
//!
//! every number in this file was **measured** rather than designed. django
//! compiles a template to a tree of `Node` objects and renders it by calling
//! `Node.render_annotated` once per node, and which nodes that reaches is not
//! obvious from reading the template — an `{% extends %}` makes django skip
//! nearly the whole of the extending template's own tree. so the version is
//! pinned in [`bpd_test::django::VERSION`] and asserted inside the debuggee.
//! django's template internals are not a stable API, and a suite that silently
//! began measuring a different django would be worse than one that fails
//!
//! the stop discipline is the suite's: the program writes a marker before the
//! render and another after it, so a stop is proved by the second marker
//! **not** being there while the engine is told the program is stopped

// **unix.** the reloader fixture arms `signal.alarm`, which does not exist on
// windows. the sweep that gated the `os.fork()` files twice over missed this,
// because it looked for one construct rather than for the rule: a test fixture
// may use anything the platform has, and this platform is not every platform
#![cfg(unix)]

use std::path::{Path, PathBuf};

use bpd_core::python::Capabilities;
use bpd_core::{
    Binding, Content, Detail, Evaluated, Frame, FrameId, FrameKind, Resolved, Running, Scope,
    SourceBreakpoint, StopReason, TemplateContext, Unbound, Value,
};
use bpd_engine::{Debuggee, Launched};
use bpd_test::debuggee::{Fixture, line_of};

/// the template every other one in this fixture is reached through
///
/// it holds a `{% block %}` the child overrides and a variable outside every
/// block, so a render of the child reaches two of *this* file's lines
const BASE: &str = r"<html>
{% block content %}base default{% endblock %}
{{ footer }}
</html>
";

/// a template that extends, which is the shape nearly every django page has
///
/// `{{ stray }}` and `{{ trailing }}` sit under the `{% extends %}` and outside
/// every block, and django renders **neither** — the values are in the context
/// and never reach the output. the `{% block content %}` tag itself is not
/// rendered either: django renders the *parent's* block node, which reaches
/// back for this block's body and renders that directly. all three are lines a
/// breakpoint must not be reported bound to
const INDEX: &str = r#"{% extends "base.html" %}
{{ stray }}
{% block content %}
  {% with greeting=salute %}
  {{ greeting }}
  {% include "part.html" %}
  {% endwith %}
{% endblock %}
{{ trailing }}
"#;

/// a template reached only through `{% include %}`, and only while rendering
///
/// django parses it the first time the include runs, which is what makes it a
/// test of "a template breakpoint binds the moment django loads the template"
const PART: &str = r"part
{{ who }}
";

/// the program, without the django preamble that goes above it
///
/// `greeting` is in the render context **and** pushed again by the
/// `{% with %}`, which is what makes the layers of a context observable: a
/// debugger that merged them cannot say which one the template reads
const PROGRAM: &str = r#"

def main():
    template = get_template("index.html")
    MARKS.write_text("before")
    rendered = template.render(
        {
            "salute": "hello",
            "greeting": "outer",
            "who": "you",
            "footer": "footer",
            "stray": "stray",
            "trailing": "trailing",
            "shout": "quiet",
        }
    )
    MARKS.write_text("after")
    return rendered


main()
"#;

/// the interpreter the built agent matches, or a failure saying how to get one
fn interpreter() -> &'static Capabilities {
    bpd_test::agent::matching_interpreter()
}

/// a fixture with the three templates beside a program that renders them
///
/// `debug` is the template engine's `'OPTIONS': {'debug': ...}` — the setting
/// `DEBUG = True` turns on by default, and the one the design for this feature
/// expected to decide whether template debugging is possible at all
fn app(debug: bool) -> Fixture {
    let fixture = Fixture::new(
        "app",
        &format!("{}{PROGRAM}", bpd_test::django::preamble(debug)),
    );
    fixture.beside("templates/base.html", BASE);
    fixture.beside("templates/index.html", INDEX);
    fixture.beside("templates/part.html", PART);
    fixture
}

/// where a template of the fixture landed
fn template(fixture: &Fixture, name: &str) -> PathBuf {
    fixture.directory().join("templates").join(name)
}

/// what the program has written by the time it is looked at
///
/// `before` means the render is under way and has not finished, which is what
/// proves a stop rather than the engine's word for one
fn marks(fixture: &Fixture) -> String {
    std::fs::read_to_string(fixture.directory().join("marks")).unwrap_or_default()
}

/// launch a fixture and require that it stopped before running anything
fn launch(fixture: &Fixture) -> Debuggee {
    match bpd_engine::launch(
        interpreter(),
        &bpd_engine::Program::Script(fixture.path()),
        &[],
    ) {
        Ok(Launched::Stopped(debuggee)) => debuggee,
        Ok(Launched::ExitedBeforeStopping(status)) => {
            panic!("the debuggee exited with {status} instead of stopping")
        }
        Err(error) => panic!("the debuggee did not launch: {error}"),
    }
}

/// a template breakpoint is unbound until django parses the template
///
/// the program has run nothing at the entry stop, so django has not been
/// imported and no template has been loaded. every template breakpoint set here
/// is `NotLoaded`, and it is the rebinding announced later that says where it
/// went
fn set(debuggee: &mut Debuggee, breakpoints: Vec<SourceBreakpoint>) {
    for resolution in debuggee
        .set_breakpoints(breakpoints)
        .expect("the breakpoint request was answered")
    {
        match &resolution.binding {
            Binding::Unbound {
                reason: Unbound::NotLoaded { .. },
            } => {}
            other => panic!(
                "breakpoint {} was answered {other:?}, and nothing is loaded yet",
                resolution.id
            ),
        }
    }
}

/// the last thing the agent said about each breakpoint, by id
///
/// every parse of a template re-resolves the whole set, so a breakpoint is
/// spoken about more than once and only the newest answer is its answer
fn latest(rebound: Vec<Resolved>) -> Vec<(u32, Binding)> {
    let mut newest: std::collections::BTreeMap<u32, Binding> = std::collections::BTreeMap::new();
    for resolution in rebound {
        newest.insert(resolution.id, resolution.binding);
    }
    newest.into_iter().collect()
}

/// where a breakpoint bound in a template, or a failure naming what it did
fn in_template(binding: &Binding) -> (u32, &[String]) {
    match binding {
        Binding::BoundInTemplate { line, nodes, .. } => (*line, nodes),
        other => panic!("expected a template binding, got {other:?}"),
    }
}

/// run to the next stop, and hand back the reason with what was rebound on the way
fn run_to_stop(debuggee: &mut Debuggee) -> (StopReason, Vec<(u32, Binding)>) {
    match debuggee
        .run(&mut bpd_test::reporting::Unreported)
        .expect("the debuggee was resumed")
    {
        Running::Stopped { stop, rebound } => (stop.reason, latest(rebound)),
        Running::Exited {
            status, rebound, ..
        } => panic!(
            "it exited with {status} instead of stopping. what it said about \
             the breakpoints was {:?}",
            latest(rebound)
        ),
        Running::StillRunning { waited, .. } => unreachable!(
            "this wait carries no deadline and was answered after {waited:?} \
             with the program still running"
        ),
        // bpd launched this program and holds its child, so it is bpd that
        // reads the exit
        Running::Ended { .. } => unreachable!(
            "the program bpd launched ended without an exit status, and bpd \
             holds its child"
        ),
        Running::Finishing { threads, .. } => {
            panic!("nothing was held, and the debuggee ended holding {threads:?}")
        }
    }
}

/// run to the end, and hand back what was rebound on the way
fn run_to_exit(debuggee: &mut Debuggee) -> Vec<(u32, Binding)> {
    match debuggee
        .run(&mut bpd_test::reporting::Unreported)
        .expect("the debuggee was resumed")
    {
        Running::Exited {
            status, rebound, ..
        } => {
            assert!(status.success(), "the debuggee exited with {status}");
            latest(rebound)
        }
        Running::Stopped { stop, .. } => panic!("it stopped for {stop:?} and was not supposed to"),
        Running::StillRunning { waited, .. } => unreachable!(
            "this wait carries no deadline and was answered after {waited:?} \
             with the program still running"
        ),
        // bpd launched this program and holds its child, so it is bpd that
        // reads the exit
        Running::Ended { .. } => unreachable!(
            "the program bpd launched ended without an exit status, and bpd \
             holds its child"
        ),
        Running::Finishing { threads, .. } => {
            panic!("nothing was held, and the debuggee ended holding {threads:?}")
        }
    }
}

/// clear the breakpoints and let the program finish
fn to_exit(debuggee: &mut Debuggee) {
    debuggee
        .set_breakpoints(Vec::new())
        .expect("the breakpoint set was cleared");
    run_to_exit(debuggee);
}

/// require that the stop is the breakpoint asked for, at the file and line
fn stopped_at(reason: &StopReason, id: u32, file: &Path, at: u32) {
    match reason {
        StopReason::Breakpoint {
            breakpoints,
            file: stopped_file,
            line,
        } => {
            assert_eq!(breakpoints, &[id]);
            assert_eq!(Path::new(stopped_file), file);
            assert_eq!(*line, at);
        }
        other => panic!("expected a breakpoint stop, got {other:?}"),
    }
}

/// the template frames of a stack, as `(file, line, node class)`
///
/// the python frames are dropped because there are twenty of django's under
/// every template line and none of them is what the test is about — but that
/// they are still *there* is asserted separately, because a stack that hid them
/// would be a different lie
fn template_frames(frames: &[Frame]) -> Vec<(String, u32, String)> {
    frames
        .iter()
        .filter_map(|frame| match &frame.kind {
            FrameKind::Template { node, .. } => Some((
                Path::new(&frame.file)
                    .file_name()
                    .expect("a template's origin is a file")
                    .to_string_lossy()
                    .into_owned(),
                frame.line,
                node.clone(),
            )),
            FrameKind::Python { .. } => None,
        })
        .collect()
}

/// the text of a string value, or a failure naming what it was instead
fn text_of(value: &Value) -> &str {
    match &value.content {
        Content::Str { text, .. } => text,
        other => panic!("expected a string, got {other:?}"),
    }
}

/// what one layer of a context holds, sorted
fn names(context: &TemplateContext, layer: usize) -> Vec<&str> {
    let mut held: Vec<&str> = context.layers[layer]
        .entries
        .iter()
        .map(|entry| entry.name.as_str())
        .collect();
    held.sort_unstable();
    held
}

#[test]
fn a_breakpoint_in_a_template_stops_while_it_renders_on_the_line_it_bound_to() {
    let fixture = app(true);
    let index = template(&fixture, "index.html");
    let at = line_of(INDEX, "{{ greeting }}");
    let mut debuggee = launch(&fixture);

    set(&mut debuggee, vec![SourceBreakpoint::at(1, &index, at)]);

    let (reason, rebound) = run_to_stop(&mut debuggee);
    assert_eq!(
        rebound
            .iter()
            .map(|(id, binding)| (*id, in_template(binding)))
            .collect::<Vec<_>>(),
        [(1, (at, ["VariableNode".to_string()].as_slice()))],
        "django compiles `{{{{ greeting }}}}` to one `VariableNode` on the line \
         it was asked for"
    );
    stopped_at(&reason, 1, &index, at);

    // the render has not finished, which is what proves the program is really
    // held rather than the engine merely saying so
    assert_eq!(marks(&fixture), "before");

    // the template frame is the top of the stack, and the python that renders
    // it is still underneath — a stack that dropped django's frames would be
    // hiding the program from the person debugging it
    let stack = debuggee.the_stack(None).expect("the stack was answered");
    assert!(matches!(stack.frames[0].kind, FrameKind::Template { .. }));
    assert_eq!(stack.frames[0].file, index.to_string_lossy());
    assert_eq!(stack.frames[0].line, at);
    assert_eq!(stack.frames[0].name(), "VariableNode");
    assert_eq!(
        stack.frames[1].name(),
        "Node.render_annotated",
        "the frame under a template frame is the django method that renders it"
    );

    // a template frame carries the id of the python frame under it, and that is
    // where python is asked about
    let FrameKind::Template { python, .. } = stack.frames[0].kind else {
        unreachable!("the assertion above pinned it to a template frame");
    };
    assert_eq!(python, stack.frames[1].id);

    to_exit(&mut debuggee);
    assert_eq!(marks(&fixture), "after");
}

#[test]
fn a_template_frame_has_a_layered_context_rather_than_python_scopes() {
    let fixture = app(true);
    let index = template(&fixture, "index.html");
    let at = line_of(INDEX, "{{ greeting }}");
    let mut debuggee = launch(&fixture);

    set(&mut debuggee, vec![SourceBreakpoint::at(1, &index, at)]);
    let (reason, _) = run_to_stop(&mut debuggee);
    stopped_at(&reason, 1, &index, at);

    let top = FrameId { stop: 2, depth: 0 };
    let context = debuggee
        .template_context(top, Detail::default())
        .expect("the template context was answered");

    // measured against django 6.1: the builtins django pushes, the dictionary
    // the render was given, the layer `{% block %}` pushes for `block`, and the
    // one `{% with %}` pushed
    assert_eq!(
        context
            .layers
            .iter()
            .map(|layer| layer.index)
            .collect::<Vec<_>>(),
        [0, 1, 2, 3]
    );
    assert_eq!(names(&context, 0), ["False", "None", "True"]);
    assert_eq!(
        names(&context, 1),
        [
            "footer", "greeting", "salute", "shout", "stray", "trailing", "who"
        ]
    );
    assert_eq!(names(&context, 3), ["greeting"]);

    // the whole point of not flattening: two layers hold `greeting`, they hold
    // different text, and the one django reads is the last
    assert_eq!(
        context
            .shadowed()
            .into_iter()
            .map(|shadowed| (shadowed.name, shadowed.layers))
            .collect::<Vec<_>>(),
        [("greeting".to_string(), vec![1, 3])]
    );
    assert_eq!(
        text_of(context.layers[1].get("greeting").expect("layer 1 holds it")),
        "outer"
    );
    let (layer, value) = context.resolve("greeting").expect("the context holds it");
    assert_eq!(layer.index, 3);
    assert_eq!(text_of(value), "hello");

    // and a python scope is refused rather than answered from the frame
    // underneath, which holds `self` and `context` and not one template name
    let refused = debuggee
        .variables(top, Scope::Local, Detail::default())
        .expect_err("a template frame has no python scopes");
    let message = refused.to_string();
    for expected in ["django template frame", "the template context", "frame 1"] {
        assert!(
            message.contains(expected),
            "the refusal has to say {expected:?}, and it said {message}"
        );
    }

    to_exit(&mut debuggee);
}

#[test]
fn an_include_and_an_extends_are_the_nested_chain_of_frames_they_really_are() {
    let fixture = app(true);
    let part = template(&fixture, "part.html");
    let at = line_of(PART, "{{ who }}");
    let mut debuggee = launch(&fixture);

    // nothing has parsed `part.html` when this is set, and nothing will until
    // the `{% include %}` runs. that it binds at all is the claim under test
    set(&mut debuggee, vec![SourceBreakpoint::at(1, &part, at)]);
    let (reason, rebound) = run_to_stop(&mut debuggee);
    assert_eq!(
        rebound
            .iter()
            .map(|(id, binding)| (*id, in_template(binding)))
            .collect::<Vec<_>>(),
        [(1, (at, ["VariableNode".to_string()].as_slice()))]
    );
    stopped_at(&reason, 1, &part, at);

    let stack = debuggee.the_stack(None).expect("the stack was answered");
    assert_eq!(
        template_frames(&stack.frames),
        [
            ("part.html".to_string(), 2, "VariableNode".to_string()),
            ("index.html".to_string(), 6, "IncludeNode".to_string()),
            ("index.html".to_string(), 4, "WithNode".to_string()),
            ("base.html".to_string(), 2, "BlockNode".to_string()),
            ("index.html".to_string(), 1, "ExtendsNode".to_string()),
        ],
        "the chain is the one django really has: `{{% extends %}}` renders the \
         parent, and the parent's `{{% block %}}` renders the child's body"
    );

    // there is python between every pair of them, and it is still in the stack
    for pair in stack.frames.windows(2) {
        if matches!(pair[0].kind, FrameKind::Template { .. }) {
            assert!(
                matches!(pair[1].kind, FrameKind::Python { .. }),
                "a template frame sits over the python frame that renders it"
            );
        }
    }

    assert_eq!(marks(&fixture), "before");
    to_exit(&mut debuggee);
}

#[test]
fn nothing_an_extends_stops_django_rendering_is_reported_bound() {
    let fixture = app(true);
    let index = template(&fixture, "index.html");
    let mut debuggee = launch(&fixture);

    let stray = line_of(INDEX, "{{ stray }}");
    let block = line_of(INDEX, "{% block content %}");
    let with = line_of(INDEX, "{% with greeting=salute %}");
    let trailing = line_of(INDEX, "{{ trailing }}");
    let include = line_of(INDEX, r#"{% include "part.html" %}"#);

    set(
        &mut debuggee,
        vec![
            SourceBreakpoint::at(1, &index, stray),
            SourceBreakpoint::at(2, &index, block),
            SourceBreakpoint::at(3, &index, trailing),
        ],
    );

    // the two that could move did, onto the same line, and the stop names both
    // of them. that they stopped **at all** is the other half of the claim: a
    // line reported bound has to be a line django really renders
    let (reason, rebound) = run_to_stop(&mut debuggee);
    match &reason {
        StopReason::Breakpoint {
            breakpoints,
            file,
            line,
        } => {
            assert_eq!(breakpoints, &[1, 2]);
            assert_eq!(Path::new(file), index);
            assert_eq!(*line, with);
        }
        other => panic!("expected a breakpoint stop, got {other:?}"),
    }
    assert_eq!(
        rebound.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
        [1, 2, 3]
    );

    // `{{ stray }}` is under the `{% extends %}` and outside every block, and
    // the `{% block content %}` tag is never rendered either — django renders
    // the *parent's* block node and hands it this block's body. so both move
    // down to the first line of the body that django does render
    assert_eq!(
        in_template(&rebound[0].1),
        (with, ["WithNode".to_string()].as_slice())
    );
    assert_eq!(
        in_template(&rebound[1].1),
        (with, ["WithNode".to_string()].as_slice())
    );

    // and `{{ trailing }}` is past the last line django renders, so there is
    // nowhere for it to move to and it is unbound, naming that line
    match &rebound[2].1 {
        Binding::Unbound {
            reason:
                reason @ Unbound::NoRenderedNode {
                    requested,
                    last_rendered,
                    ..
                },
        } => {
            assert_eq!(*requested, trailing);
            assert_eq!(*last_rendered, Some(include));
            let message = reason.to_string();
            assert!(
                message.contains("no node of it renders at or after line"),
                "the reason has to say what is wrong, and it said {message}"
            );
        }
        other => panic!("`{{{{ trailing }}}}` is never rendered, and was answered {other:?}"),
    }

    assert_eq!(marks(&fixture), "before");
    to_exit(&mut debuggee);
    assert_eq!(marks(&fixture), "after");
}

#[test]
fn the_template_engines_debug_option_changes_nothing_bpd_reads() {
    // the design for this feature said `node.token` and `node.origin` are only
    // populated in debug mode, and that bpd would have to refuse template
    // debugging by name when it is off. measured against django 6.1 that is
    // not true: `Parser.extend_nodelist` sets both unconditionally, and debug
    // mode only chooses `DebugLexer` over `Lexer`, whose sole difference is
    // that it records each token's character `position`. nothing bpd reads is
    // `position`, so there is nothing to refuse — and a refusal would be bpd
    // declining to do something it can do correctly
    let mut lines = Vec::new();
    for debug in [true, false] {
        let fixture = app(debug);
        let index = template(&fixture, "index.html");
        let at = line_of(INDEX, "{{ greeting }}");
        let mut debuggee = launch(&fixture);

        set(&mut debuggee, vec![SourceBreakpoint::at(1, &index, at)]);
        let (reason, rebound) = run_to_stop(&mut debuggee);
        assert_eq!(
            rebound
                .iter()
                .map(|(id, binding)| (*id, in_template(binding)))
                .collect::<Vec<_>>(),
            [(1, (at, ["VariableNode".to_string()].as_slice()))],
            "the engine's `debug` option was {debug} and it changed the binding"
        );
        stopped_at(&reason, 1, &index, at);
        assert_eq!(marks(&fixture), "before");

        let stack = debuggee.the_stack(None).expect("the stack was answered");
        lines.push(template_frames(&stack.frames));

        to_exit(&mut debuggee);
        assert_eq!(marks(&fixture), "after");
    }

    assert_eq!(
        lines[0], lines[1],
        "the same template stopped in the same places with the engine's \
         `debug` option on and off"
    );
}

#[test]
fn an_expression_in_a_template_frame_is_template_syntax_and_not_python() {
    let fixture = app(true);
    let index = template(&fixture, "index.html");
    let at = line_of(INDEX, "{{ greeting }}");
    let mut debuggee = launch(&fixture);

    set(&mut debuggee, vec![SourceBreakpoint::at(1, &index, at)]);
    let (reason, _) = run_to_stop(&mut debuggee);
    stopped_at(&reason, 1, &index, at);

    let top = FrameId { stop: 2, depth: 0 };
    let evaluated = |debuggee: &mut Debuggee, expression: &str| match debuggee
        .evaluate(top, expression, Detail::default())
        .expect("the evaluation was answered")
    {
        Evaluated::Value { value } => value,
        Evaluated::Raised { error } => panic!("`{expression}` raised {error}"),
    };

    // django's own resolution, which is why `{% with %}` wins and a filter
    // applies. a python `eval` of either text is a `NameError` and a
    // `SyntaxError`
    assert_eq!(text_of(&evaluated(&mut debuggee, "greeting")), "hello");
    assert_eq!(text_of(&evaluated(&mut debuggee, "shout|upper")), "QUIET");

    // a name the context does not hold is django's own `VariableDoesNotExist`
    // rather than the engine's `string_if_invalid`, which is `''` and would be
    // a debugger reporting an empty string for a variable that is not there
    match debuggee
        .evaluate(top, "absent", Detail::default())
        .expect("the evaluation was answered")
    {
        Evaluated::Raised { error } => {
            assert_eq!(error.kind, "django.template.base.VariableDoesNotExist");
            assert!(
                error.message.contains("Failed lookup for key [absent]"),
                "django's own message says what it looked for, and it said {}",
                error.message
            );
        }
        Evaluated::Value { value } => {
            panic!("`absent` is in no layer of the context, and was answered {value:?}")
        }
    }

    to_exit(&mut debuggee);
}

// ---- the reloader --------------------------------------------------------

/// the program `django.utils.autoreload.restart_with_reloader` produces, in the
/// shape it produces it — read in django 6.1
///
/// ```py
/// def restart_with_reloader():
///     new_environ = {**os.environ, DJANGO_AUTORELOAD_ENV: "true"}
///     args = get_child_arguments()
///     while True:
///         p = subprocess.run(args, env=new_environ, close_fds=False)
///         if p.returncode != 3:
///             return p.returncode
/// ```
///
/// so under the default `runserver` the parent starts `sys.executable` on the
/// same command line with a marker in the environment, and then does **nothing
/// but wait on the exit code**. every request is served by the child, and every
/// breakpoint anyone sets is in code the child runs
///
/// the two details that are django's rather than this test's are both here and
/// both matter: `env=` is a **copy of `os.environ`**, which is what the channel
/// has to survive, and `close_fds=False`, which hands the child every descriptor
/// the parent holds — including this session's
const RELOADER: &str = r#"
import os
import subprocess
import sys

if not os.environ.get("RUN_MAIN"):
    new_environ = {**os.environ, "RUN_MAIN": "true"}
    finished = subprocess.run([sys.executable, __file__], env=new_environ, close_fds=False)
    raise SystemExit(finished.returncode)

import signal

signal.alarm(300)


def serve():
    MARKS.write_text("before")
    rendered = get_template("index.html").render(
        {
            "salute": "hello",
            "greeting": "outer",
            "who": "you",
            "footer": "footer",
            "stray": "stray",
            "trailing": "trailing",
        }
    )
    MARKS.write_text("after")
    return rendered


serve()
"#;

/// how long a wait on a program that is busy with its child is given
const A_MOMENT: std::time::Duration = std::time::Duration::from_secs(2);

/// how long a wait that has to finish is given
const LONG_ENOUGH: std::time::Duration = std::time::Duration::from_mins(1);

/// ask one session for something, collecting whatever the program says on the
/// way
///
/// the sink is a [`bpd_test::reporting::Children`] rather than `Unreported`,
/// because a reloader **does** start a child and says so — that report is what
/// the single-process tests above are entitled to refuse and this one is about
fn ask(
    debuggee: &mut Debuggee,
    at: bpd_core::SessionId,
    request: bpd_core::Request,
    seen: &mut bpd_test::reporting::Children,
) -> bpd_core::Response {
    match debuggee.dispatch(bpd_core::Addressed::to(at, request), seen) {
        Ok(answer) => answer,
        Err(error) => panic!("{at} was not answered: {error}"),
    }
}

/// `#[cfg(unix)]`: this one asks for child debugging, and bpd refuses that on
/// windows by name — no `fork`, nothing to inherit a session, and the `exec`
/// half never built or run there. every other test in this file drives django
/// on both platforms
#[cfg(unix)]
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "it is one reloader's whole life — the setting, the child the \
              reloader execs, the session it opens, a template breakpoint bound \
              in the child's own django and hit mid-render, and both processes \
              ending. splitting it would start django several times and assert \
              on a different half of one sequence each time"
)]
fn a_breakpoint_in_a_template_the_reloaders_child_renders_is_hit_in_the_child() {
    // the whole reason this feature exists. `bpd launch manage.py runserver`
    // attaches to a supervisor that never imports the template engine, so
    // before this a template breakpoint here was reported **unbound** — true,
    // and useless
    let fixture = Fixture::new(
        "manage",
        &format!("{}{RELOADER}", bpd_test::django::preamble(false)),
    );
    fixture.beside("templates/base.html", BASE);
    fixture.beside("templates/index.html", INDEX);
    fixture.beside("templates/part.html", PART);

    let mut seen = bpd_test::reporting::Children::default();
    let mut debuggee = launch(&fixture);
    let parent = match debuggee.sessions().as_slice() {
        [only] => *only,
        open => panic!("one program was launched and the debuggee holds {open:?}"),
    };
    assert!(
        debuggee
            .debug_children(true)
            .expect("the debuggee took the setting"),
        "the agent has to say the setting took"
    );

    match ask(
        &mut debuggee,
        parent,
        bpd_core::Request::Run {
            deadline: Some(A_MOMENT),
        },
        &mut seen,
    ) {
        bpd_core::Response::Ran(Running::StillRunning { .. }) => {}
        other => panic!("the reloader waits on its child: {other:?}"),
    }

    // the child is the fresh interpreter `subprocess.run` started, entered
    // through the staged `sitecustomize` on the end of the `PYTHONPATH` django
    // copied out of `os.environ`
    let child = {
        let mut found = None;
        for _ in 0..60 {
            let open = debuggee.sessions();
            if let Some(joined) = open.iter().find(|id| **id != parent) {
                found = Some(*joined);
                break;
            }
            match ask(
                &mut debuggee,
                parent,
                bpd_core::Request::Wait {
                    deadline: Some(A_MOMENT),
                },
                &mut seen,
            ) {
                bpd_core::Response::Ran(Running::StillRunning { .. }) => {}
                other => panic!("the reloader had nothing to say and answered {other:?}"),
            }
        }
        found.expect("the reloader's child opened a session of its own")
    };

    match ask(
        &mut debuggee,
        child,
        bpd_core::Request::Wait {
            deadline: Some(LONG_ENOUGH),
        },
        &mut seen,
    ) {
        bpd_core::Response::Ran(Running::Stopped { stop, .. }) => assert!(
            matches!(stop.reason, StopReason::Started { .. }),
            "the child arrives held before its program: {:?}",
            stop.reason
        ),
        other => panic!("the child was supposed to arrive held: {other:?}"),
    }

    // `{{ greeting }}` inside the `{% with %}`, which is a line django really
    // renders — the same line the single-process tests above bind against
    let line = line_of(INDEX, "{{ greeting }}");
    match ask(
        &mut debuggee,
        child,
        bpd_core::Request::SetBreakpoints {
            breakpoints: vec![SourceBreakpoint::at(
                1,
                template(&fixture, "index.html"),
                line,
            )],
        },
        &mut seen,
    ) {
        bpd_core::Response::BreakpointsResolved { resolved } => {
            // django has not been asked for the template yet, so it is not
            // loaded and the binding is announced later, while the child runs
            assert!(
                matches!(
                    latest(resolved).as_slice(),
                    [(
                        1,
                        Binding::Unbound { .. }
                            | Binding::Bound { .. }
                            | Binding::BoundInTemplate { .. }
                    )]
                ),
                "the child answered the breakpoint set"
            );
        }
        other => panic!("the child's breakpoints were answered with {other:?}"),
    }

    let (reason, rebound) = match ask(
        &mut debuggee,
        child,
        bpd_core::Request::Run {
            deadline: Some(LONG_ENOUGH),
        },
        &mut seen,
    ) {
        bpd_core::Response::Ran(Running::Stopped { stop, rebound }) => {
            (stop.reason, latest(rebound))
        }
        other => panic!(
            "the child renders the template and was supposed to stop in it: \
             {other:?}"
        ),
    };

    // it bound **in the template**, in the child's own interpreter, and the
    // render is under way rather than finished
    let (bound, nodes) = in_template(&rebound[0].1);
    assert_eq!(bound, line);
    assert!(!nodes.is_empty(), "{nodes:?}");
    let StopReason::Breakpoint { file, line: at, .. } = reason.clone() else {
        panic!("the child stopped for {reason:?}")
    };
    assert_eq!(file, template(&fixture, "index.html").display().to_string());
    assert_eq!(at, line);
    assert_eq!(
        marks(&fixture),
        "before",
        "the child is held inside the render, not after it"
    );

    match ask(
        &mut debuggee,
        child,
        bpd_core::Request::Run {
            deadline: Some(LONG_ENOUGH),
        },
        &mut seen,
    ) {
        bpd_core::Response::Ran(Running::Ended { .. }) => {}
        other => panic!("the child did not end: {other:?}"),
    }
    match ask(
        &mut debuggee,
        parent,
        bpd_core::Request::Wait {
            deadline: Some(LONG_ENOUGH),
        },
        &mut seen,
    ) {
        bpd_core::Response::Ran(Running::Exited { status, .. }) => {
            assert!(status.success(), "the reloader exited {status}");
        }
        other => panic!("the reloader did not end: {other:?}"),
    }
    assert_eq!(marks(&fixture), "after");
}

/// a tag library whose tag builds a node the parser never sees
///
/// `HandBuilt` is what the parser made, and was given an origin and a token.
/// `Made` inside it was built by the tag's own code, so it has neither: `token`
/// is the `None` the `Node` class carries and there is no `origin` at all.
/// `child_nodelists` is how the binding walk reaches it, `Node.render_annotated`
/// is how the render does, and `marker` is a line of python to stop on while
/// it is being rendered
const HANDMADE: &str = r#"from django import template

register = template.Library()


def marker(text):
    seen = text
    return seen


class Made(template.Node):
    def render(self, context):
        return marker(context["who"])


class HandBuilt(template.Node):
    child_nodelists = ("nodelist",)

    def __init__(self, nodelist):
        self.nodelist = nodelist

    def render(self, context):
        return self.nodelist.render(context)


@register.tag
def hand(parser, token):
    return HandBuilt(template.NodeList([Made()]))
"#;

/// a template that uses it, with an ordinary line after it to bind to
const HAND: &str = r"{% load handmade %}{% hand %}
{{ who }}
";

/// the program, which renders it and keeps what came out
const HAND_PROGRAM: &str = r#"

def main():
    template = get_template("hand.html")
    MARKS.write_text("before")
    rendered = template.render({"who": "you"})
    MARKS.write_text("after")
    (HERE / "rendered").write_text(rendered)
    return rendered


main()
"#;

#[test]
fn a_node_a_tags_own_code_built_has_no_line_and_breaks_nothing() {
    // only the parser gives a node an origin and a token. a node a tag built by
    // hand is reached three times: by the walk that binds breakpoints, through
    // `child_nodelists`; by the render hook, through `Node.render_annotated`;
    // and by the stack, when the program is stopped inside its render. reading
    // `origin.name` or `token.lineno` off it as though the parser had been
    // there is an `AttributeError` — out of a hook and into django's own frame
    // for the first two, which is the program crashing on `get_template` with
    // a traceback that names bpd nowhere
    let fixture = Fixture::new(
        "app",
        &format!(
            "{}{HAND_PROGRAM}",
            bpd_test::django::preamble_with_libraries(true, &[("handmade", "handmade")])
        ),
    );
    fixture.beside("handmade.py", HANDMADE);
    fixture.beside("templates/hand.html", HAND);
    let hand = template(&fixture, "hand.html");
    let library = fixture.directory().join("handmade.py");
    let at = line_of(HAND, "{{ who }}");
    let inside = line_of(HANDMADE, "seen = text");
    let mut debuggee = launch(&fixture);

    set(
        &mut debuggee,
        vec![
            SourceBreakpoint::at(1, &hand, at),
            SourceBreakpoint::at(2, &library, inside),
        ],
    );

    // the template loads, and the hand-built node renders first: the program
    // stops inside its render, with the parsed node's frame in the stack and
    // no template frame for the node that has nowhere to be placed
    let (reason, rebound) = run_to_stop(&mut debuggee);
    assert!(
        matches!(&reason, StopReason::Breakpoint { breakpoints, .. } if breakpoints == &[2]),
        "expected the python breakpoint inside the hand-built node's render, got {reason:?}"
    );
    assert_eq!(
        rebound
            .iter()
            .filter(|(id, _)| *id == 1)
            .map(|(id, binding)| (*id, in_template(binding)))
            .collect::<Vec<_>>(),
        [(1, (at, ["VariableNode".to_string()].as_slice()))]
    );
    let stack = debuggee.the_stack(None).expect("the stack was answered");
    assert_eq!(
        template_frames(&stack.frames),
        [("hand.html".to_string(), 1, "HandBuilt".to_string())],
        "the parsed node is a template frame and the hand-built one is not"
    );
    assert_eq!(
        stack
            .frames
            .iter()
            .filter(|frame| frame.name() == "Node.render_annotated")
            .count(),
        2,
        "both nodes render through `Node.render_annotated`, and both frames are there"
    );

    // and then the line the parser did give a node
    let (reason, _) = run_to_stop(&mut debuggee);
    stopped_at(&reason, 1, &hand, at);
    assert_eq!(marks(&fixture), "before");

    to_exit(&mut debuggee);
    assert_eq!(marks(&fixture), "after");
    let rendered = std::fs::read_to_string(fixture.directory().join("rendered"))
        .expect("the program wrote what it rendered");
    assert_eq!(
        rendered, "you\nyou\n",
        "the hand-built node and the parsed one both rendered `who`"
    );
}

// ---- template partials ---------------------------------------------------

/// a page built from partials, the shape an htmx project has
///
/// `row` is defined and not rendered where it is defined: the `{% for %}`
/// renders it through `{% partial row %}`, and a view answering an htmx request
/// renders it alone, by loading `page.html#row`. `banner` is `inline`, so it
/// renders where it is defined as well
const PAGE: &str = r"<ul>
{% partialdef row %}
  <li>{{ item }}</li>
{% endpartialdef %}
{% for item in items %}
  {% partial row %}
{% endfor %}
</ul>
{% partialdef banner inline %}
  <p>{{ banner }}</p>
{% endpartialdef %}
";

/// a page that extends, with its partial defined outside every block
///
/// django renders nothing of an extending template outside its blocks, and the
/// `{% partialdef %}` node is no exception. its **body** is still rendered, by
/// `{% partial card %}` inside the block and by anything that loads
/// `child.html#card`, because the partial django stores is that body
const CHILD: &str = r#"{% extends "base.html" %}
{% partialdef card %}
  {{ title }}
{% endpartialdef %}
{% block content %}
  {% partial card %}
{% endblock %}
"#;

/// the program that renders a template by name, and keeps what came out
///
/// `{name}` is what it asks the loader for and `{context}` what it renders
/// with. once the render is over it asserts the two facts of django's that
/// the binding of a partial rests on, inside the debuggee where django is:
/// that what the loader hands out for `file#name` is a `PartialTemplate`, and
/// that its nodelist is the very one the enclosing template's parse stored in
/// `extra_data["partials"]`. the second is an identity because the engine's
/// default loaders cache, so both lookups reach the one parse
fn rendering(name: &str, context: &str) -> String {
    let (file, partial) = name.split_once('#').unwrap_or((name, ""));
    format!(
        r#"

def main():
    template = get_template({name:?})
    MARKS.write_text("before")
    rendered = template.render({context})
    MARKS.write_text("after")
    (HERE / "rendered").write_text(rendered)

    partial = {partial:?}
    if partial:
        from django.template import PartialTemplate, engines

        engine = engines["django"].engine
        loaded = engine.get_template({name:?})
        assert type(loaded) is PartialTemplate, type(loaded)
        enclosing = engine.get_template({file:?})
        assert enclosing.extra_data["partials"][partial].nodelist is loaded.nodelist


main()
"#
    )
}

/// a fixture of the partial templates beside a program that renders `name`
fn partials(name: &str, context: &str) -> Fixture {
    let fixture = Fixture::new(
        "app",
        &format!(
            "{}{}",
            bpd_test::django::preamble(true),
            rendering(name, context)
        ),
    );
    fixture.beside("templates/base.html", BASE);
    fixture.beside("templates/page.html", PAGE);
    fixture.beside("templates/child.html", CHILD);
    fixture
}

/// what the program rendered, once it has finished
fn rendered(fixture: &Fixture) -> String {
    std::fs::read_to_string(fixture.directory().join("rendered"))
        .expect("the program wrote what it rendered")
}

/// the value of a template expression in the frame at the top of the stack
fn evaluated_at_top(debuggee: &mut Debuggee, expression: &str) -> String {
    let top = debuggee
        .the_stack(None)
        .expect("the stack was answered")
        .frames[0]
        .id;
    match debuggee
        .evaluate(top, expression, Detail::default())
        .expect("the evaluation was answered")
    {
        Evaluated::Value { value } => text_of(&value).to_string(),
        Evaluated::Raised { error } => panic!("`{expression}` raised {error}"),
    }
}

#[test]
fn a_breakpoint_in_an_inline_partial_stops_where_the_partial_is_defined() {
    let fixture = partials("page.html", r#"{"items": [], "banner": "hello"}"#);
    let page = template(&fixture, "page.html");
    let at = line_of(PAGE, "{{ banner }}");
    let mut debuggee = launch(&fixture);

    set(&mut debuggee, vec![SourceBreakpoint::at(1, &page, at)]);
    let (reason, rebound) = run_to_stop(&mut debuggee);
    assert_eq!(
        rebound
            .iter()
            .map(|(id, binding)| (*id, in_template(binding)))
            .collect::<Vec<_>>(),
        [(1, (at, ["VariableNode".to_string()].as_slice()))]
    );
    stopped_at(&reason, 1, &page, at);
    assert_eq!(marks(&fixture), "before");

    let stack = debuggee.the_stack(None).expect("the stack was answered");
    assert_eq!(
        template_frames(&stack.frames),
        [
            ("page.html".to_string(), at, "VariableNode".to_string()),
            (
                "page.html".to_string(),
                line_of(PAGE, "{% partialdef banner inline %}"),
                "PartialDefNode".to_string()
            ),
        ],
        "an inline partial is rendered by its own `{{% partialdef %}}` node"
    );
    assert_eq!(evaluated_at_top(&mut debuggee, "banner"), "hello");

    to_exit(&mut debuggee);
    assert_eq!(marks(&fixture), "after");
}

#[test]
fn a_breakpoint_in_a_partial_stops_each_time_a_partial_tag_renders_it() {
    let fixture = partials(
        "page.html",
        r#"{"items": ["one", "two"], "banner": "hello"}"#,
    );
    let page = template(&fixture, "page.html");
    let at = line_of(PAGE, "{{ item }}");
    let definition = line_of(PAGE, "{% partialdef row %}");
    let mut debuggee = launch(&fixture);

    set(
        &mut debuggee,
        vec![
            SourceBreakpoint::at(1, &page, at),
            SourceBreakpoint::at(2, &page, definition),
        ],
    );
    let (reason, rebound) = run_to_stop(&mut debuggee);
    assert_eq!(
        rebound
            .iter()
            .map(|(id, binding)| (*id, in_template(binding)))
            .collect::<Vec<_>>(),
        [
            (1, (at, ["VariableNode".to_string()].as_slice())),
            (2, (definition, ["PartialDefNode".to_string()].as_slice())),
        ]
    );

    // the definition is a node of the page, and django renders it where it
    // sits — to nothing, because the partial is not `inline`. so a breakpoint
    // on the `{% partialdef %}` line stops there, before the loop, and not
    // where the partial's body is rendered
    stopped_at(&reason, 2, &page, definition);
    assert_eq!(
        template_frames(
            &debuggee
                .the_stack(None)
                .expect("the stack was answered")
                .frames
        ),
        [(
            "page.html".to_string(),
            definition,
            "PartialDefNode".to_string()
        )]
    );

    let (reason, _) = run_to_stop(&mut debuggee);
    stopped_at(&reason, 1, &page, at);
    assert_eq!(marks(&fixture), "before");

    // the partial's body is rendered by the `{% partial %}` tag, inside the
    // loop, and not by its definition — that is the chain django really has
    let stack = debuggee.the_stack(None).expect("the stack was answered");
    assert_eq!(
        template_frames(&stack.frames),
        [
            ("page.html".to_string(), at, "VariableNode".to_string()),
            (
                "page.html".to_string(),
                line_of(PAGE, "{% partial row %}"),
                "PartialNode".to_string()
            ),
            (
                "page.html".to_string(),
                line_of(PAGE, "{% for item in items %}"),
                "ForNode".to_string()
            ),
        ]
    );
    assert_eq!(evaluated_at_top(&mut debuggee, "item"), "one");

    // and again for the second row, which is the same nodes rendered again
    let (reason, _) = run_to_stop(&mut debuggee);
    stopped_at(&reason, 1, &page, at);
    assert_eq!(evaluated_at_top(&mut debuggee, "item"), "two");
    assert_eq!(marks(&fixture), "before");

    to_exit(&mut debuggee);
    assert_eq!(marks(&fixture), "after");
}

#[test]
fn a_breakpoint_in_a_partial_the_loader_hands_out_alone_stops_in_a_fresh_process() {
    // the htmx route: a view renders `page.html#row` and nothing else, in a
    // process that has never rendered `page.html`. django parses the whole of
    // `page.html` to find the partial, and that parse is the one bpd sees
    let fixture = partials("page.html#row", r#"{"item": "solo"}"#);
    let page = template(&fixture, "page.html");
    let at = line_of(PAGE, "{{ item }}");
    let mut debuggee = launch(&fixture);

    set(&mut debuggee, vec![SourceBreakpoint::at(1, &page, at)]);
    let (reason, rebound) = run_to_stop(&mut debuggee);
    assert_eq!(
        rebound
            .iter()
            .map(|(id, binding)| (*id, in_template(binding)))
            .collect::<Vec<_>>(),
        [(1, (at, ["VariableNode".to_string()].as_slice()))]
    );
    stopped_at(&reason, 1, &page, at);
    assert_eq!(marks(&fixture), "before");

    // the partial is the whole render, so its line is the only template frame
    let stack = debuggee.the_stack(None).expect("the stack was answered");
    assert_eq!(
        template_frames(&stack.frames),
        [("page.html".to_string(), at, "VariableNode".to_string())]
    );
    assert_eq!(stack.frames[1].name(), "Node.render_annotated");
    assert_eq!(evaluated_at_top(&mut debuggee, "item"), "solo");

    to_exit(&mut debuggee);
    assert_eq!(marks(&fixture), "after");
    assert_eq!(rendered(&fixture), "\n  <li>solo</li>\n");
}

#[test]
fn a_partial_defined_outside_every_block_of_an_extending_template_is_rendered() {
    // `{% extends %}` puts the `{% partialdef card %}` node out of reach, as it
    // does everything outside a block. the partial's body is not: it is what
    // `{% partial card %}` renders from inside the block. reporting the body
    // unrenderable moved the breakpoint onto the `{% partial %}` tag, a line
    // the user did not ask for and one that is not inside the partial
    let fixture = partials("child.html", r#"{"title": "titled"}"#);
    let child = template(&fixture, "child.html");
    let definition = line_of(CHILD, "{% partialdef card %}");
    let at = line_of(CHILD, "{{ title }}");
    let mut debuggee = launch(&fixture);

    set(
        &mut debuggee,
        vec![
            SourceBreakpoint::at(1, &child, definition),
            SourceBreakpoint::at(2, &child, at),
        ],
    );
    let (reason, rebound) = run_to_stop(&mut debuggee);

    // the definition is never rendered, so a breakpoint on it moves into the
    // body, which is
    assert_eq!(
        rebound
            .iter()
            .map(|(id, binding)| (*id, in_template(binding)))
            .collect::<Vec<_>>(),
        [
            (1, (at, ["VariableNode".to_string()].as_slice())),
            (2, (at, ["VariableNode".to_string()].as_slice())),
        ]
    );
    match &reason {
        StopReason::Breakpoint {
            breakpoints,
            file,
            line,
        } => {
            assert_eq!(breakpoints, &[1, 2]);
            assert_eq!(Path::new(file), child);
            assert_eq!(*line, at);
        }
        other => panic!("expected a breakpoint stop, got {other:?}"),
    }
    assert_eq!(marks(&fixture), "before");

    let stack = debuggee.the_stack(None).expect("the stack was answered");
    assert_eq!(
        template_frames(&stack.frames),
        [
            ("child.html".to_string(), at, "VariableNode".to_string()),
            (
                "child.html".to_string(),
                line_of(CHILD, "{% partial card %}"),
                "PartialNode".to_string()
            ),
            ("base.html".to_string(), 2, "BlockNode".to_string()),
            ("child.html".to_string(), 1, "ExtendsNode".to_string()),
        ]
    );

    to_exit(&mut debuggee);
    assert_eq!(marks(&fixture), "after");
}

#[test]
fn a_partial_of_an_extending_template_the_loader_hands_out_alone_stops() {
    let fixture = partials("child.html#card", r#"{"title": "titled"}"#);
    let child = template(&fixture, "child.html");
    let at = line_of(CHILD, "{{ title }}");
    let mut debuggee = launch(&fixture);

    set(&mut debuggee, vec![SourceBreakpoint::at(1, &child, at)]);
    let (reason, rebound) = run_to_stop(&mut debuggee);
    assert_eq!(
        rebound
            .iter()
            .map(|(id, binding)| (*id, in_template(binding)))
            .collect::<Vec<_>>(),
        [(1, (at, ["VariableNode".to_string()].as_slice()))]
    );
    stopped_at(&reason, 1, &child, at);
    assert_eq!(marks(&fixture), "before");

    // nothing of `base.html` is rendered: the loader handed out the partial,
    // and the partial does not extend anything
    let stack = debuggee.the_stack(None).expect("the stack was answered");
    assert_eq!(
        template_frames(&stack.frames),
        [("child.html".to_string(), at, "VariableNode".to_string())]
    );
    assert_eq!(evaluated_at_top(&mut debuggee, "title"), "titled");

    to_exit(&mut debuggee);
    assert_eq!(marks(&fixture), "after");
    assert_eq!(rendered(&fixture), "\n  titled\n");
}

/// a program that renders the htmx partial, pauses, and renders it again
///
/// the shape of a server that is already up: the first request parsed
/// `page.html` and the cached loader kept it, the breakpoint is set while the
/// program is held between requests, and the second request is served from the
/// cache without django parsing anything
const SERVED_TWICE: &str = r#"

def between_requests():
    held = True
    return held


def main():
    get_template("page.html#row").render({"item": "first"})
    between_requests()
    template = get_template("page.html#row")
    MARKS.write_text("before")
    template.render({"item": "second"})
    MARKS.write_text("after")


main()
"#;

#[test]
fn a_breakpoint_set_after_django_parsed_the_template_binds_and_stops() {
    // the parse hook used to be armed only while some breakpoint was one a
    // parse could answer. nothing was, when `page.html` was parsed here, so
    // the template breakpoint set later was answered `NotLoaded` — saying
    // django had not parsed a file it had — and the second render, from the
    // cache, ran straight through it
    let source = format!("{}{SERVED_TWICE}", bpd_test::django::preamble(true));
    let fixture = Fixture::new("app", &source);
    fixture.beside("templates/base.html", BASE);
    fixture.beside("templates/page.html", PAGE);
    let page = template(&fixture, "page.html");
    let held = SourceBreakpoint::at(1, fixture.path(), line_of(&source, "held = True"));
    let at = line_of(PAGE, "{{ item }}");
    let mut debuggee = launch(&fixture);

    // only python is asked for, so no template breakpoint exists while django
    // parses `page.html`
    debuggee
        .set_breakpoints(vec![held.clone()])
        .expect("the breakpoint request was answered");
    let (reason, _) = run_to_stop(&mut debuggee);
    assert!(
        matches!(&reason, StopReason::Breakpoint { breakpoints, .. } if breakpoints == &[1]),
        "expected the stop between the two requests, got {reason:?}"
    );

    // django has parsed it, bpd saw that, and so the answer is the binding
    // itself rather than a promise of one
    let resolved = debuggee
        .set_breakpoints(vec![held, SourceBreakpoint::at(2, &page, at)])
        .expect("the breakpoint request was answered");
    assert_eq!(
        latest(resolved)
            .iter()
            .filter(|(id, _)| *id == 2)
            .map(|(id, binding)| (*id, in_template(binding)))
            .collect::<Vec<_>>(),
        [(2, (at, ["VariableNode".to_string()].as_slice()))]
    );

    let (reason, _) = run_to_stop(&mut debuggee);
    stopped_at(&reason, 2, &page, at);
    assert_eq!(marks(&fixture), "before");
    assert_eq!(evaluated_at_top(&mut debuggee, "item"), "second");

    to_exit(&mut debuggee);
    assert_eq!(marks(&fixture), "after");
}

/// the template that replaces `page.html`, with code on a line `PAGE` has none
const REPLACED: &str = r"<p>
replaced by rename
</p>
.
.
.
.
.
.
.
.
.
.
{{ moved }}
";

/// a program that renders `page.html`, replaces it by rename, and renders again
///
/// an editor's safe write: the new text goes to a file beside it and is
/// renamed over the original, so the path names a new file. the loaders are
/// reset the way `runserver`'s autoreloader resets them when a template
/// changes, so the second `get_template` parses the new file
const REPLACED_BY_RENAME: &str = r#"

def between_requests():
    held = True
    return held


def main():
    import os

    from django.template import engines

    get_template("page.html").render({"items": ["first"], "banner": "hello"})
    templates = HERE / "templates"
    (templates / "page.html.tmp").write_text((HERE / "replaced").read_text())
    os.replace(templates / "page.html.tmp", templates / "page.html")
    for loader in engines["django"].engine.template_loaders:
        loader.reset()
    between_requests()
    template = get_template("page.html")
    MARKS.write_text("before")
    template.render({"moved": "here"})
    MARKS.write_text("after")


main()
"#;

#[test]
fn a_template_replaced_by_rename_is_bound_against_the_new_file() {
    // a file replaced by rename is a different file, with an identity of its
    // own, and django's parse of it is a template bpd has never seen. skipping
    // a parse because its *name* had been seen before left the new file
    // unwalked: a breakpoint on it was `NotLoaded`, saying django had not
    // parsed a file it had, and the render ran through it
    let source = format!("{}{REPLACED_BY_RENAME}", bpd_test::django::preamble(true));
    let fixture = Fixture::new("app", &source);
    fixture.beside("templates/base.html", BASE);
    fixture.beside("templates/page.html", PAGE);
    fixture.beside("replaced", REPLACED);
    let page = template(&fixture, "page.html");
    let held = SourceBreakpoint::at(1, fixture.path(), line_of(&source, "held = True"));
    let at = line_of(REPLACED, "{{ moved }}");
    assert!(
        u32::try_from(PAGE.lines().count()).expect("a fixture is short") < at,
        "the line has to be one only the new file has code on"
    );
    let mut debuggee = launch(&fixture);

    debuggee
        .set_breakpoints(vec![held.clone()])
        .expect("the breakpoint request was answered");
    let (reason, _) = run_to_stop(&mut debuggee);
    assert!(
        matches!(&reason, StopReason::Breakpoint { breakpoints, .. } if breakpoints == &[1]),
        "expected the stop after the replacement, got {reason:?}"
    );

    // django has not parsed the new file yet: the loaders were reset and
    // nothing has asked for it since
    let resolved = debuggee
        .set_breakpoints(vec![held, SourceBreakpoint::at(2, &page, at)])
        .expect("the breakpoint request was answered");
    assert!(
        matches!(
            latest(resolved).as_slice(),
            [
                (1, Binding::Bound { .. }),
                (
                    2,
                    Binding::Unbound {
                        reason: Unbound::NotLoaded { .. }
                    }
                )
            ]
        ),
        "the new file is not parsed until the next `get_template`"
    );

    let (reason, rebound) = run_to_stop(&mut debuggee);
    assert_eq!(
        rebound
            .iter()
            .map(|(id, binding)| (*id, in_template(binding)))
            .collect::<Vec<_>>(),
        [(2, (at, ["VariableNode".to_string()].as_slice()))]
    );
    stopped_at(&reason, 2, &page, at);
    assert_eq!(marks(&fixture), "before");
    assert_eq!(evaluated_at_top(&mut debuggee, "moved"), "here");

    to_exit(&mut debuggee);
    assert_eq!(marks(&fixture), "after");
}

/// a program that renders `page.html`, edits it in place, and renders again
///
/// an edit written **into** the file, as an editor that does not save by rename
/// does, so the path names the same file with the same identity before and
/// after. the debuggee asserts that, so this cannot quietly turn into the
/// rename case above. the loaders are reset the way `runserver`'s autoreloader
/// resets them, which lets go of the only parse of the old text
const EDITED_IN_PLACE: &str = r#"

def between_requests():
    held = True
    return held


def main():
    import os

    from django.template import engines

    get_template("page.html").render({"items": ["first"], "banner": "hello"})
    page = HERE / "templates" / "page.html"
    before = os.stat(page).st_ino
    page.write_text((HERE / "replaced").read_text())
    assert os.stat(page).st_ino == before, "the edit is written into the same file"
    for loader in engines["django"].engine.template_loaders:
        loader.reset()
    between_requests()
    template = get_template("page.html")
    MARKS.write_text("before")
    template.render({"moved": "here"})
    MARKS.write_text("after")


main()
"#;

#[test]
fn a_template_edited_in_place_is_bound_against_the_new_parse() {
    // the file keeps its identity through an edit made into it, and bpd walked
    // a file only the first time django parsed it, so the parse of the new text
    // was never walked. a breakpoint on it was answered from the old text —
    // bound to a line of it, or `NoRenderedNode` past its end — while django
    // rendered the new text, and it never fired
    let source = format!("{}{EDITED_IN_PLACE}", bpd_test::django::preamble(true));
    let fixture = Fixture::new("app", &source);
    fixture.beside("templates/base.html", BASE);
    fixture.beside("templates/page.html", PAGE);
    fixture.beside("replaced", REPLACED);
    let page = template(&fixture, "page.html");
    let held = SourceBreakpoint::at(1, fixture.path(), line_of(&source, "held = True"));
    let at = line_of(REPLACED, "{{ moved }}");
    assert!(
        u32::try_from(PAGE.lines().count()).expect("a fixture is short") < at,
        "the line has to be one only the new text has code on"
    );
    let mut debuggee = launch(&fixture);

    debuggee
        .set_breakpoints(vec![held.clone()])
        .expect("the breakpoint request was answered");
    let (reason, _) = run_to_stop(&mut debuggee);
    assert!(
        matches!(&reason, StopReason::Breakpoint { breakpoints, .. } if breakpoints == &[1]),
        "expected the stop after the edit, got {reason:?}"
    );

    // the reset let go of the only parse of the old text, and nothing has
    // asked for the new one yet, so django holds no parse of the file at all
    let resolved = debuggee
        .set_breakpoints(vec![held, SourceBreakpoint::at(2, &page, at)])
        .expect("the breakpoint request was answered");
    assert!(
        matches!(
            latest(resolved).as_slice(),
            [
                (1, Binding::Bound { .. }),
                (
                    2,
                    Binding::Unbound {
                        reason: Unbound::NotLoaded { .. }
                    }
                )
            ]
        ),
        "a parse nothing holds any more is not one a breakpoint is answered from"
    );

    let (reason, rebound) = run_to_stop(&mut debuggee);
    assert_eq!(
        rebound
            .iter()
            .map(|(id, binding)| (*id, in_template(binding)))
            .collect::<Vec<_>>(),
        [(2, (at, ["VariableNode".to_string()].as_slice()))]
    );
    stopped_at(&reason, 2, &page, at);
    assert_eq!(marks(&fixture), "before");
    assert_eq!(evaluated_at_top(&mut debuggee, "moved"), "here");

    to_exit(&mut debuggee);
    assert_eq!(marks(&fixture), "after");
}

/// a program that holds on to the parse of `page.html` it rendered, edits the
/// file in place, and renders both the new parse and the one it held
///
/// the way a module-level `get_template` keeps an old parse rendering after
/// the loaders have let it go. both parses are django's, of one file, and
/// both render
const HELD_ACROSS_AN_EDIT: &str = r#"

def between_requests():
    held = True
    return held


def main():
    import os

    from django.template import engines

    old = get_template("page.html")
    old.render({"items": ["first"], "banner": "hello"})
    page = HERE / "templates" / "page.html"
    before = os.stat(page).st_ino
    page.write_text((HERE / "replaced").read_text())
    assert os.stat(page).st_ino == before, "the edit is written into the same file"
    for loader in engines["django"].engine.template_loaders:
        loader.reset()
    between_requests()
    new = get_template("page.html")
    assert new is not old, "the reset made django parse the file again"
    MARKS.write_text("new")
    new.render({"moved": "here"})
    MARKS.write_text("old")
    old.render({"items": ["held"], "banner": "hello"})
    MARKS.write_text("after")


main()
"#;

#[test]
fn a_breakpoint_binds_in_every_parse_of_a_template_django_still_holds() {
    // the rule a python breakpoint follows for a module compiled again, where
    // it binds in the old module's code and the new one's, because anything
    // still holding the old code can still run it. here the program still holds
    // the parse of the old text, and the parse of the new one is made later:
    // each is answered from its own lines
    let source = format!("{}{HELD_ACROSS_AN_EDIT}", bpd_test::django::preamble(true));
    let fixture = Fixture::new("app", &source);
    fixture.beside("templates/base.html", BASE);
    fixture.beside("templates/page.html", PAGE);
    fixture.beside("replaced", REPLACED);
    let page = template(&fixture, "page.html");
    let held = SourceBreakpoint::at(1, fixture.path(), line_of(&source, "held = True"));
    let new_line = line_of(REPLACED, "{{ moved }}");
    let old_line = line_of(PAGE, "{{ item }}");
    assert!(
        u32::try_from(PAGE.lines().count()).expect("a fixture is short") < new_line,
        "one line has to be one only the new text has code on"
    );
    assert!(
        !REPLACED
            .lines()
            .nth(usize::try_from(old_line - 1).expect("a line fits"))
            .expect("the new text is longer than that line")
            .contains('{'),
        "and the other one only the old text has code on"
    );
    let mut debuggee = launch(&fixture);

    debuggee
        .set_breakpoints(vec![held.clone()])
        .expect("the breakpoint request was answered");
    let (reason, _) = run_to_stop(&mut debuggee);
    assert!(
        matches!(&reason, StopReason::Breakpoint { breakpoints, .. } if breakpoints == &[1]),
        "expected the stop after the edit, got {reason:?}"
    );

    // only the old parse exists yet, and the program still holds it
    let resolved = debuggee
        .set_breakpoints(vec![
            held,
            SourceBreakpoint::at(2, &page, new_line),
            SourceBreakpoint::at(3, &page, old_line),
        ])
        .expect("the breakpoint request was answered");
    let resolved = latest(resolved);
    assert!(
        matches!(
            resolved.as_slice(),
            [
                (1, Binding::Bound { .. }),
                (
                    2,
                    Binding::Unbound {
                        reason: Unbound::NoRenderedNode { .. }
                    }
                ),
                (3, Binding::BoundInTemplate { .. })
            ]
        ),
        "the old text has nothing past its end and `{{{{ item }}}}` where it was: {resolved:?}"
    );

    // the new parse binds the line only it has code on, and the old parse
    // keeps the one only it has
    let (reason, rebound) = run_to_stop(&mut debuggee);
    assert_eq!(
        rebound
            .iter()
            .map(|(id, binding)| (*id, in_template(binding)))
            .collect::<Vec<_>>(),
        [(2, (new_line, ["VariableNode".to_string()].as_slice()))]
    );
    stopped_at(&reason, 2, &page, new_line);
    assert_eq!(marks(&fixture), "new");
    assert_eq!(evaluated_at_top(&mut debuggee, "moved"), "here");

    let (reason, _) = run_to_stop(&mut debuggee);
    stopped_at(&reason, 3, &page, old_line);
    assert_eq!(marks(&fixture), "old");
    assert_eq!(evaluated_at_top(&mut debuggee, "item"), "held");

    to_exit(&mut debuggee);
    assert_eq!(marks(&fixture), "after");
}

/// a program whose engine does not cache, so every `get_template` parses
/// `page.html` again, from the same text
///
/// django's own default caches, and a project that lists its loaders without
/// the cached one gets this: a `Template` per render. the first parse is held
/// across the second, so both are alive when the second is made
const PARSED_PER_RENDER: &str = r#"

def between_requests():
    held = True
    return held


def main():
    from django.template import Context, Engine

    engine = Engine(
        dirs=[str(HERE / "templates")],
        loaders=["django.template.loaders.filesystem.Loader"],
    )
    first = engine.get_template("page.html")
    first.render(Context({"items": ["first"], "banner": "hello"}))
    between_requests()
    second = engine.get_template("page.html")
    assert second is not first, "the engine parsed the file again"
    MARKS.write_text("before")
    second.render(Context({"items": ["second"], "banner": "hello"}))
    MARKS.write_text("after")


main()
"#;

#[test]
fn a_template_parsed_again_from_the_same_text_is_the_same_version() {
    // every parse of a file is checked for whether it is a text bpd has
    // walked, and one that is joins that version. were it walked as another,
    // the breakpoint would be bound twice over the same nodes, and re-bound
    // — reported moved — on every render of a template nothing had changed
    let source = format!("{}{PARSED_PER_RENDER}", bpd_test::django::preamble(true));
    let fixture = Fixture::new("app", &source);
    fixture.beside("templates/base.html", BASE);
    fixture.beside("templates/page.html", PAGE);
    let page = template(&fixture, "page.html");
    let held = SourceBreakpoint::at(1, fixture.path(), line_of(&source, "held = True"));
    let at = line_of(PAGE, "{{ item }}");
    let mut debuggee = launch(&fixture);

    debuggee
        .set_breakpoints(vec![held.clone()])
        .expect("the breakpoint request was answered");
    let (reason, _) = run_to_stop(&mut debuggee);
    assert!(
        matches!(&reason, StopReason::Breakpoint { breakpoints, .. } if breakpoints == &[1]),
        "expected the stop between the two parses, got {reason:?}"
    );

    let resolved = debuggee
        .set_breakpoints(vec![held, SourceBreakpoint::at(2, &page, at)])
        .expect("the breakpoint request was answered");
    assert_eq!(
        latest(resolved)
            .iter()
            .filter(|(id, _)| *id == 2)
            .map(|(id, binding)| (*id, in_template(binding)))
            .collect::<Vec<_>>(),
        [(2, (at, ["VariableNode".to_string()].as_slice()))]
    );

    let (reason, rebound) = run_to_stop(&mut debuggee);
    assert!(
        rebound.is_empty(),
        "a parse of the same text changes no binding: {rebound:?}"
    );
    stopped_at(&reason, 2, &page, at);
    assert_eq!(marks(&fixture), "before");
    assert_eq!(evaluated_at_top(&mut debuggee, "item"), "second");

    to_exit(&mut debuggee);
    assert_eq!(marks(&fixture), "after");
}
