//! the tools, and the schemas that are the documentation for them
//!
//! MCP has three primitives and only **tools** are model-controlled: whether a
//! resource is ever read is the host application's choice, and whether a prompt
//! is invoked is the user's. so the semantics live here and in the errors, and
//! nowhere that an agent may never load
//!
//! every schema sets `additionalProperties: false`, and the structs the server
//! parses into set `deny_unknown_fields` to match. a misspelled argument is
//! refused by name rather than silently taking its default — which for
//! `deadline_ms` would be a call that hangs and for `depth` would be a value
//! quietly read shallower than asked for

/// one tool, as `tools/list` reports it
#[derive(Debug, Clone)]
pub struct Tool {
    /// the name a `tools/call` uses
    pub name: &'static str,
    /// a short human label
    pub title: &'static str,
    /// what it does, and what its answer claims
    pub description: String,
    /// the JSON Schema for its arguments
    pub schema: serde_json::Value,
}

impl Tool {
    /// this tool as the object `tools/list` carries
    pub fn listing(&self) -> serde_json::Value {
        serde_json::json!({
            "name": self.name,
            "title": self.title,
            "description": self.description,
            "inputSchema": self.schema,
        })
    }
}

/// what every control tool says about its deadline
const DEADLINE: &str = "how long to wait for the program to stop, in \
    milliseconds. when it passes the answer is `outcome: \"timed_out\"`: the \
    program is **still running**, no thread is held, and bpd reports nothing \
    about where it is. what is read off a frame — a stack, a variable, an \
    expression — needs a held thread and is refused until there is one; what \
    is about the process — `threads`, `set_breakpoints`, `trail`, \
    `replace_code` — is answered while it runs. `wait` keeps waiting; `pause` \
    holds the next thread that reaches a line";

/// what every control tool says about the frames it returns
const FRAMES: &str = "how many frames of the resulting stop to return, counting \
    from the one that stopped. 0 for none, and 5 when it is left out. the answer \
    says how deep the stack really is either way";

/// what a tool that is about one held thread says about naming it
const STOP: &str = "which stop this is about. a stop holds one thread and the \
    rest of the program keeps running, so several can be held at once. omit it \
    when exactly one is — when several are, the call is refused and the refusal \
    lists them";

/// what a tool that is about one session says about naming it
const SESSION: &str = "the handle of the session this is about, exactly as \
    `launch`, `attach` or `sessions` gave it — every stop carries the one it is \
    of. required, because a stop number is unique in one session and no \
    further: a debugged fork is a second session counting its stops from one \
    too, and so is the next program launched. a stop is looked for among this \
    session's own. a session whose program has ended is still answered, with \
    how it ended, until `terminate` or `detach` lets it go; after that its \
    handle is refused, as one another bpd process gave out is, rather than \
    resolved to whatever holds that number now";

/// what a tool that is about one frame says about naming it
const FRAME: &str = "how far down that stop's stack, with 0 the frame the \
    program is in now. a frame belongs to the stop it was reported at: once \
    that thread has run on, asking about it is refused rather than answered \
    about whatever is at that depth now";

/// an object schema, requiring `session` wherever it is a property
///
/// a tool that is about a program names the session, always: it is the
/// explicit handle MCP's 2026-07-28 revision has state carried by, and the
/// thing a stop number is unique within. requiring it here rather than at each
/// tool is what keeps one from being added that forgets
fn object(properties: serde_json::Value, required: &[&str]) -> serde_json::Value {
    let mut required: Vec<&str> = required.to_vec();
    if properties.get("session").is_some() && !required.contains(&"session") {
        required.insert(0, "session");
    }
    let mut schema = serde_json::json!({
        "type": "object",
        "required": required,
        "additionalProperties": false,
    });
    schema["properties"] = properties;
    schema
}

/// a session handle, as a schema
fn handle(description: &str) -> serde_json::Value {
    serde_json::json!({
        "type": "string",
        "pattern": "^[0-9a-f]{8}-[1-9][0-9]*$",
        "description": description,
    })
}

fn integer(description: &str) -> serde_json::Value {
    serde_json::json!({ "type": "integer", "minimum": 0, "description": description })
}

/// the bounds on how much of a value a read may carry
///
/// every field is a field of `bpd_core::Detail`, and every one of them that
/// bites is named in the answer with what it cut and which of these to raise
pub(crate) fn detail() -> serde_json::Value {
    serde_json::json!({
        "type": "object",
        "description": "how much of a value to read. every bound that bites is \
                        named in the answer, with how much there was and which \
                        of these to raise",
        "properties": {
            "depth": integer("how many levels of container or object to open. 0 \
                              reports a value's type and size and opens nothing"),
            "children": integer("how many children of one container to read"),
            "text": integer("how many characters of one string, or bytes of one \
                             `bytes`, to read"),
            "budget": integer("the byte budget for the whole answer"),
            "attributes": { "type": "boolean", "description":
                "read an object's instance dictionary. on by default, because it \
                 is storage rather than behaviour — it never reaches \
                 `__getattr__` or a property. a type is free to make `__dict__` \
                 its own code, which is why it can be turned off" },
            "repr": { "type": "boolean", "description":
                "call `__repr__` on a value with no structural representation. \
                 **off** by default: `__repr__` is arbitrary user code, bpd \
                 cannot interrupt it once it has started, and one that hangs \
                 hangs the debuggee" },
        },
        "additionalProperties": false,
    })
}

/// the arguments a tool about one frame's value shares
fn frame_properties() -> serde_json::Value {
    serde_json::json!({
        "session": handle(SESSION),
        "stop": integer(STOP),
        "frame": integer(FRAME),
        "detail": detail(),
    })
}

/// the steps of a debug script, as a schema that refers to itself
///
/// `if` and `while` carry blocks of steps, so the definition is recursive and
/// goes across as a `$ref` — which is the whole reason the steps are **data**.
/// an MCP tool takes JSON Schema input already, so a tree of them needs no
/// parser, no grammar and no syntax errors, and this is the documentation an
/// agent reads before writing one
#[expect(
    clippy::too_many_lines,
    reason = "it is the step vocabulary, and the descriptions in it are what an \
              agent writes a script from. splitting them into helpers would put \
              a step's name and what it promises in two places"
)]
fn step_definition() -> serde_json::Value {
    let step = |name: &str, what: &str, mut properties: serde_json::Value, required: &[&str]| {
        properties["step"] = serde_json::json!({ "const": name });
        let mut wanted = vec!["step"];
        wanted.extend_from_slice(required);
        let mut schema = object(properties, &wanted);
        schema["description"] = what.into();
        schema
    };
    let block = |what: &str| {
        serde_json::json!({
            "type": "array",
            "description": what,
            "items": { "$ref": "#/$defs/step" },
        })
    };
    let predicate = serde_json::json!({
        "type": "object",
        "description": "a python expression, evaluated in a frame of the stop \
                        the script is at. it has to produce a **`bool`**: \
                        anything else halts the script naming the type it \
                        produced, because truth-testing an object means running \
                        the program's own `__bool__` or `__len__` and branching \
                        on the result. write the comparison down — \
                        `x is not None`, `len(items) > 0`",
        "properties": {
            "expression": { "type": "string", "description": "the expression, as python" },
            "frame": integer(FRAME),
        },
        "required": ["expression"],
        "additionalProperties": false,
    });

    serde_json::json!({ "oneOf": [
        step("step_over", "step the script's thread to the next line of its frame", serde_json::json!({}), &[]),
        step("step_in", "step the script's thread into the next frame it enters", serde_json::json!({}), &[]),
        step("step_out", "run the script's thread's frame to its end", serde_json::json!({}), &[]),
        step(
            "continue",
            "let the script's thread go until it stops again. only that thread: \
             a script drives the one thread its starting stop holds",
            serde_json::json!({}),
            &[],
        ),
        step(
            "run_to",
            "run until the script's thread reaches a source location. the engine \
             arms a breakpoint of its own, runs, and **takes it back off** — \
             which is why this is a step of a script and not a tool. the record \
             says the id it was armed under and what became of it. a location \
             that does not bind halts the script rather than running to nothing",
            serde_json::json!({
                "file": { "type": "string", "description": "the file, as a path" },
                "line": integer("the line to run to"),
                "condition": { "type": "string", "description":
                    "a python expression that has to be true for a hit to count \
                     — the breakpoint condition machinery, unchanged" },
                "hits": { "type": "object", "description":
                    "which of the qualifying hits to stop on, which is how *the \
                     third call with a negative amount* is written",
                    "properties": {
                        "hits": { "type": "string", "enum": ["exactly", "at_least", "every"] },
                        "count": { "type": "integer", "minimum": 1 },
                    },
                    "required": ["hits", "count"],
                    "additionalProperties": false },
            }),
            &["file", "line"],
        ),
        step(
            "eval",
            "evaluate a python expression and record what it produced. this runs \
             the program's own code, by request. one that **raises halts the \
             script**: carrying on past it would record an investigation that \
             did not happen",
            serde_json::json!({
                "expression": { "type": "string", "description": "the expression, as python" },
                "frame": integer(FRAME),
                "detail": detail(),
            }),
            &["expression"],
        ),
        step(
            "stack",
            "record the script's thread's frame chain",
            serde_json::json!({ "top": integer(
                "how many frames, from the one that stopped. omit for all of them"
            ) }),
            &[],
        ),
        step(
            "log",
            "record a note of the script's own. nothing reaches the debuggee — \
             it is text the script wrote, so that a transcript of fifty records \
             says what the script thought it was doing. recording a *value* is \
             `eval`, which costs the program an evaluation",
            serde_json::json!({ "note": { "type": "string" } }),
            &["note"],
        ),
        step(
            "if",
            "run one of two blocks, according to a python predicate",
            serde_json::json!({
                "predicate": predicate,
                "then": block("what runs when it is true"),
                "otherwise": block("what runs when it is false"),
            }),
            &["predicate"],
        ),
        step(
            "while",
            "run a block while a python predicate is true, at most `limit` \
             times. reaching the limit with the predicate still true **stops \
             the script**: the loop did not finish what it was for, and the \
             steps after it would run somewhere they did not expect",
            serde_json::json!({
                "predicate": predicate,
                "limit": { "type": "integer", "minimum": 1, "description":
                    "the most passes of the body there may be. it is required \
                     and cannot be zero — a loop without a bound is a hung \
                     session, so a script that cannot be shown to terminate is \
                     refused at submission rather than discovered at runtime" },
                "body": block("what runs on each pass"),
            }),
            &["predicate", "limit"],
        ),
        step(
            "finish",
            "end the script here, with a reason",
            serde_json::json!({ "because": { "type": "string" } }),
            &["because"],
        ),
    ] })
}

/// what a script may spend
fn budget() -> serde_json::Value {
    serde_json::json!({
        "type": "object",
        "description": "what the whole script may spend. there is no default and \
                        no way to leave it out: a script without one is a \
                        session that can hang. the **byte** budget is usually \
                        the first to bite — a value read inside a loop spends it \
                        long before fifty steps have run",
        "properties": {
            "steps": { "type": "integer", "minimum": 1, "description":
                "how many steps may run — one per record, including the test of \
                 an `if` and each test of a `while`" },
            "wall_ms": { "type": "integer", "minimum": 1, "description":
                "how long the whole script may take. it is also the deadline \
                 every control step waits under, so a script waiting for a \
                 program that never stops spends exactly this" },
            "bytes": { "type": "integer", "minimum": 1, "description":
                "how many bytes of transcript may be recorded. checked after \
                 each record, so one record can carry the total past it — the \
                 transcript says how many were really made either way" },
        },
        "required": ["steps", "wall_ms", "bytes"],
        "additionalProperties": false,
    })
}

/// one step tool, which differ only in which way they go
fn step(name: &'static str, title: &'static str, what: &str) -> Tool {
    Tool {
        name,
        title,
        description: format!(
            "{what}\n\nthis is one thread's step: every other thread in the \
             program goes on running while it happens. it lets the thread go, \
             waits for where it lands, and **returns that stop** — there is no \
             event to correlate and nothing to poll."
        ),
        schema: object(
            serde_json::json!({
                "session": handle(SESSION),
                "stop": integer(STOP),
                "deadline_ms": integer(DEADLINE),
                "frames": integer(FRAMES),
            }),
            &["deadline_ms"],
        ),
    }
}

/// which of a breakpoint's qualifying hits act, as either kind of breakpoint
/// takes it
fn hits() -> serde_json::Value {
    serde_json::json!({
        "type": "object",
        "description": "which of the qualifying hits \
            to act on. a hit qualifies when the \
            condition was true, or when there is no \
            condition; one whose condition raised \
            does not count. this is typed rather \
            than a string, because `>5`, `=5`, `%5` \
            and a bare `5` mean different things in \
            different debuggers and a debugger that \
            guessed would stop on the wrong pass",
        "properties": {
            "hits": { "type": "string",
                "enum": ["exactly", "at_least", "every"],
                "description":
                    "`exactly` the nth hit and \
                     nothing after it, `at_least` the \
                     nth and every one after, `every` \
                     nth hit" },
            "count": { "type": "integer", "minimum": 1 },
        },
        "required": ["hits", "count"],
        "additionalProperties": false,
    })
}

/// a tool the joined form does not offer, and why
///
/// a connection **joined** to a session a DAP client opened — an IDE's — is a
/// second front end on one session, and the first one keeps copies of things.
/// what is withheld is what would change something the DAP client keeps and
/// shows without asking again: the session's lifetime, and a configuration it
/// owns the whole of. each is refused by name, with this, rather than offered
/// and quietly made to disagree with the IDE
#[derive(Debug, Clone, Copy)]
pub struct Withheld {
    /// the tool
    pub name: &'static str,
    /// why a joined connection does not offer it, and what to do instead
    pub reason: &'static str,
}

/// what starting a session from a joined connection would be
const STARTS: &str = "a joined connection reaches the sessions the DAP client \
    that opened this `bpd dap` already holds, and starts none of its own: the \
    program is the IDE's. `sessions` lists what it holds";

/// what ending one from there would be
const ENDS: &str = "the session's lifetime is the DAP client's that opened it. \
    the IDE's stop ends a program with the adapter's grace — the program asked \
    to end, and every thread it holds let go so that its handler can run — and \
    an end from here would skip that and leave the IDE showing a session that is \
    gone. ask the person to stop it, or use the IDE's own control";

/// what replacing a set the IDE owns would be
const OWNED_SET: &str = "the DAP client that opened this session owns the whole \
    set and keeps its own copy — the gutter, and the table the adapter rebuilds \
    every set it arms from — so a set replaced from here is one the IDE goes on \
    showing as it was, and replaces again at its next edit. set them through the \
    IDE, whose breakpoints this session already stops at";

/// what changing the IDE's launch configuration would be
const LAUNCHED_WITH: &str = "it is part of the configuration the DAP client \
    launched the program with, and the IDE goes on acting on what it set: \
    changed from here, the person's session would behave otherwise than their \
    own settings say, with nothing on screen to say why";

/// every tool a joined connection does not offer
pub const WITHHELD: &[Withheld] = &[
    Withheld {
        name: "launch",
        reason: STARTS,
    },
    Withheld {
        name: "attach",
        reason: STARTS,
    },
    Withheld {
        name: "detach",
        reason: ENDS,
    },
    Withheld {
        name: "terminate",
        reason: ENDS,
    },
    Withheld {
        name: "set_breakpoints",
        reason: OWNED_SET,
    },
    Withheld {
        name: "set_exception_breakpoints",
        reason: OWNED_SET,
    },
    Withheld {
        name: "set_catchpoints",
        reason: OWNED_SET,
    },
    Withheld {
        name: "set_data_breakpoints",
        reason: OWNED_SET,
    },
    Withheld {
        name: "debug_children",
        reason: "whether a child is debugged was settled by the DAP client's own \
            launch, against whether it can take one up with `startDebugging`. \
            turned on from here, a child would arrive held with nothing that \
            can show it to the person",
    },
    Withheld {
        name: "just_my_code",
        reason: LAUNCHED_WITH,
    },
    Withheld {
        name: "watch_recompositions",
        reason: "the DAP client chose whether the ui's trace records are streamed \
            to it, and is sent them as events or as console lines by that \
            choice. `recompositions` reads the ring and changes nothing",
    },
];

/// the tools a joined connection offers: every tool, less [`WITHHELD`]
///
/// the same tools, schemas and answers as the stdio server's, so that an IDE
/// forwarding them is forwarding bpd's own vocabulary rather than a second one
pub fn joined_tools() -> Vec<Tool> {
    tools()
        .into_iter()
        .filter(|tool| !WITHHELD.iter().any(|withheld| withheld.name == tool.name))
        .collect()
}

/// why a joined connection does not offer `name`, if it does not
pub fn withheld(name: &str) -> Option<&'static Withheld> {
    WITHHELD.iter().find(|withheld| withheld.name == name)
}

/// every tool this server offers, in the order an agent meets them
#[expect(
    clippy::too_many_lines,
    reason = "it is the tool table, and the descriptions in it are the surface \
              an agent learns bpd from. splitting them into helpers would put \
              a tool's name and what it promises in two places"
)]
pub fn tools() -> Vec<Tool> {
    vec![
        Tool {
            name: "launch",
            title: "launch a program under the debugger",
            description: "start a python program with bpd's agent attached and \
                hold it **before its first statement**, which is where a \
                breakpoint binds against a real interpreter rather than against \
                a guess about one. returns the entry stop, whose `session` is \
                the handle every later call about this program names. set \
                breakpoints after this and before `continue_`."
                .to_string(),
            schema: object(
                serde_json::json!({
                    "program": { "type": "string", "description":
                        "path to the script to run" },
                    "python": { "type": "string", "description":
                        "the interpreter, resolved on PATH like any command. \
                         `python3` when it is left out, which on a great many \
                         machines is older than bpd's minimum — name the one \
                         the program is meant to run under. cpython 3.13 or \
                         newer; anything else is refused by name rather than \
                         limped along" },
                    "args": { "type": "array", "items": { "type": "string" },
                        "description": "arguments for the program, exactly as it \
                                        receives them" },
                    "launcher": { "type": "boolean", "description":
                        "the script is a **launcher**: it runs the program being \
                         debugged as `__main__`, the way `by run`'s \
                         `_by_runner.py` does. its own frames are how the program \
                         was started, so no stack shows them, no step lands in \
                         them, and an exception the program does not catch stops \
                         in the program's outermost frame below them. false when \
                         left out" },
                    "frames": integer(FRAMES),
                }),
                &["program"],
            ),
        },
        Tool {
            name: "attach",
            title: "attach to a python process that is already running",
            description: "attach bpd to a running python program through PEP \
                768, which needs cpython 3.14 or newer in the target — no \
                ptrace, no signal, nothing but what cpython offers a debugger. \
                the program is **not** stopped: it was running before bpd \
                arrived and goes on running, so set breakpoints on it and \
                `wait`, or `pause` it. a breakpoint in a function it already \
                loaded binds; one on a line only a module body or a class body \
                holds is refused, because that code ran before bpd attached. \
                every refusal says what stood in the way — remote debugging \
                switched off, a macos signature, linux's ptrace scope, an \
                interpreter too old. the answer's `session` is the handle \
                every later call about this program names. `detach` gives the \
                program back."
                .to_string(),
            schema: object(
                serde_json::json!({
                    "pid": { "type": "integer", "description":
                        "the process to attach to" },
                }),
                &["pid"],
            ),
        },
        Tool {
            name: "detach",
            title: "give a program bpd attached to back",
            description: "end the session of a program bpd **attached** to and \
                leave it running: every breakpoint and setting comes off, every \
                held thread is let go, and the debugger tool id is freed, so it \
                can be attached to again. refused for a program bpd launched, \
                which `terminate` ends."
                .to_string(),
            schema: object(
                serde_json::json!({
                    "session": handle(SESSION),
                }),
                &[],
            ),
        },
        Tool {
            name: "set_breakpoints",
            title: "replace the whole breakpoint set",
            description: "replace **every** breakpoint with this set — it is not \
                a delta, because a debugger that accumulates edits has two ideas \
                of what is set. ids are the position in this list, counting from \
                one, and every later report names a breakpoint by that id.\n\n\
                the answer says what is really behind each one: the line it \
                bound to (which may not be the line asked for — a blank line, a \
                comment or an elided `pass` moves to the next executable line, \
                and only inside the definitions it is in — a move into or out of \
                a function is refused and says why), \
                every code object it was armed in, and for one that did not bind, \
                why. a breakpoint is never reported as set unless there is a code \
                object and an offset behind it.\n\n\
                answered whether or not a thread is held: the breakpoint table \
                is the process's, so a program that is running binds it on a \
                thread of the agent's own and goes on running."
                .to_string(),
            schema: object(
                serde_json::json!({
                    "session": handle(SESSION),
                    "breakpoints": {
                        "type": "array",
                        "description": "the whole set. an empty array clears them all",
                        "items": object(
                            serde_json::json!({
                                "file": { "type": "string", "description":
                                    "the file, as a path. bpd identifies it by \
                                     what the filesystem says it is, so a \
                                     symlink and an editable install both work \
                                     and a module that is not on disk — a zip, \
                                     a frozen module, a string passed to `exec` \
                                     — is refused with that as the reason" },
                                "line": integer("the line to stop on"),
                                "condition": { "type": "string", "description":
                                    "a python expression that has to be true \
                                     before anything happens, compiled once when \
                                     the breakpoint is set and evaluated in the \
                                     frame that reached the line. one that does \
                                     not compile leaves the breakpoint unbound \
                                     rather than failing later. one that raises \
                                     **stops**, carrying the exception — it has \
                                     not said `false`" },
                                "hits": hits(),
                                "log": { "type": "string", "description":
                                    "produce a log record instead of stopping. \
                                     `{...}` is a python expression evaluated in \
                                     the frame and converted with `str()`; `{{` \
                                     and `}}` are a literal brace. the records \
                                     come back on the next control tool's answer" },
                                "after": integer(
                                    "arm this breakpoint only once another one \
                                     has been hit — the **position** of that one \
                                     in this same list, counting from 1. until \
                                     then it is bound and not armed: its line \
                                     carries no events at all, so waiting costs \
                                     nothing where a condition costs an \
                                     expression on every pass. the answer says \
                                     `armed: false` and `waiting_for` while it \
                                     waits. what arms it is the earlier \
                                     breakpoint **acting** — stopping or logging \
                                     — rather than merely being passed, and it \
                                     is permanent and per process",
                                ),
                                "suspend": {
                                    "type": "string",
                                    "enum": ["all", "thread", "none"],
                                    "default": "thread",
                                    "description": "what a hit holds. `thread` \
                                        holds the thread that hit it and the rest \
                                        run on. `all` holds every thread that can \
                                        be held as well, before the stop is \
                                        answered — the answer's `world` says \
                                        which, as `stop_the_world` would. `none` \
                                        holds nothing: the hit is counted, a \
                                        `log` is written and what waits for it is \
                                        armed, and the program runs on",
                                },
                                "access": {
                                    "type": "string",
                                    "enum": ["read", "write", "read_write"],
                                    "description": "stop where the **attribute** \
                                        this line declares is used, and not on \
                                        the line. the line is one that gives a \
                                        class an attribute: `b = 1`, `c: int` or \
                                        a `def` in its body, or `self.e = …` in \
                                        a method. every `value.b` python code \
                                        runs on the class, a subclass or any \
                                        instance is held **before** it happens, \
                                        with what holds the value and, for a \
                                        write, what is about to be stored. a \
                                        delete is a write. a class that has its \
                                        own `b` in front of this one is another \
                                        attribute. what is not seen: `getattr`, \
                                        `setattr`, C code, a `match` pattern and \
                                        a write into `__dict__` — for those, a \
                                        data breakpoint watches the writes of \
                                        one object. conditions, `hits`, `log` \
                                        and the rest mean what they mean on a \
                                        line, in the frame making the access",
                                },
                            }),
                            &["file", "line"],
                        ),
                    },
                }),
                &["breakpoints"],
            ),
        },
        Tool {
            name: "data_breakpoint_info",
            title: "find the place a write to a variable would be stored",
            description: "resolve what to watch, in a frame of a held thread, to \
                a **place** — one key of one dict — and answer its `id`, which is \
                what `set_data_breakpoints` takes. the place is fixed now: `a.b.c` \
                watches `c` in the dict `a.b` is at this moment, whatever `a.b` \
                comes to mean later.\n\n\
                name it either by `expression` — a name, `value.attribute` or \
                `mapping[key]`, everything before the last step evaluated as the \
                program's own code — or by `scope` and `name`, with `path` the \
                steps a `variables` answer was opened down. what cpython's dict \
                watchers cannot see is refused with the reason rather than \
                watched hollowly: a function's local (since PEP 667 a slot of \
                its frame, not a key of a dict), a `__slots__` member or a \
                property, an attribute of a builtin type, a list element, a key \
                that is not a `str`."
                .to_string(),
            schema: {
                // no `detail`: a place is a key and a dict, and nothing of a
                // value is read to answer one
                let mut properties = serde_json::json!({
                    "session": handle(SESSION),
                    "stop": integer(STOP),
                    "frame": integer(FRAME),
                });
                properties["expression"] = serde_json::json!({
                    "type": "string",
                    "description": "what to watch, as python: a name, \
                                    `value.attribute` or `mapping[key]`. not with \
                                    `scope` and `name`",
                });
                properties["scope"] = serde_json::json!({
                    "type": "string",
                    "enum": ["local", "cell", "free", "global"],
                    "description": "the scope `name` is in. with `name`, and not \
                                    with `expression`",
                });
                properties["name"] = serde_json::json!({
                    "type": "string",
                    "description": "a name of `scope`, as `variables` lists it",
                });
                properties["path"] = serde_json::json!({
                    "type": "array",
                    "description": "the steps from `name`'s value to what to watch, \
                                    as a variables view opens them. walked again on \
                                    the program as it is now, and a step that no \
                                    longer lands is said rather than guessed past",
                    "items": {
                        "type": "object",
                        "properties": {
                            "hop": {
                                "type": "string",
                                "enum": ["attribute", "item", "key", "value"],
                                "description": "`attribute` by name, `item` of a \
                                                list or tuple by position, the \
                                                `value` of a dict's entry by its \
                                                `str` key, and the `key` of a \
                                                mapping's nth entry — which is \
                                                refused, since a key is not a \
                                                place and a dict's order moves",
                            },
                            "at": {
                                "description": "the attribute's name, the \
                                                position counting from 0, or the \
                                                key's text",
                            },
                        },
                        "required": ["hop", "at"],
                        "additionalProperties": false,
                    },
                });
                object(properties, &[])
            },
        },
        Tool {
            name: "set_data_breakpoints",
            title: "replace the whole data breakpoint set",
            description: "replace **every** data breakpoint with this set — not a \
                delta. each names a `place` by the id `data_breakpoint_info` \
                answered, and stops the thread that **writes** it: an assignment, \
                a `del`, a `setattr`, a `clear()`, the key copied in by an update \
                of an empty dict. storing the object a key already holds is not a \
                write. ids are the position in this list, counting from one, and \
                apart from the source breakpoints' ids.\n\n\
                the stop is made **after** the write, in the frame that made it, \
                at its next instruction — so the program already holds the new \
                value and the answer carries what the key held before and after. \
                writes bpd itself makes for a client are not the program's and \
                stop nothing. only a write can be watched: cpython's dict \
                watchers are never told about a read, so `access: read` is \
                refused when it is set. a place whose dict is freed is reported \
                in `rebound_data_breakpoints` on the next answer about the \
                program."
                .to_string(),
            schema: object(
                serde_json::json!({
                    "session": handle(SESSION),
                    "breakpoints": {
                        "type": "array",
                        "description": "the whole set. an empty array clears them all",
                        "items": object(
                            serde_json::json!({
                                "place": { "type": "string", "description":
                                    "the `id` of a place `data_breakpoint_info` \
                                     answered in this process" },
                                "access": {
                                    "type": "string",
                                    "enum": ["write", "read", "read_write"],
                                    "default": "write",
                                    "description": "what stops. only `write` can \
                                        be watched, and the other two are refused \
                                        with the reason",
                                },
                                "condition": { "type": "string", "description":
                                    "a python expression that has to be true, \
                                     evaluated in the frame that wrote, after the \
                                     write. one that does not compile leaves the \
                                     breakpoint unbound. one that raises **stops**, \
                                     carrying the exception" },
                                "hits": hits(),
                            }),
                            &["place"],
                        ),
                    },
                }),
                &["breakpoints"],
            ),
        },
        Tool {
            name: "set_exception_breakpoints",
            title: "stop where an exception is raised or leaves the program",
            description: "the whole setting rather than a delta. `raised` stops \
                where an exception is raised whether or not anything catches it, \
                reported **once**, in the frame that raised it. `uncaught` stops \
                as an exception leaves the program's outermost frame, which is \
                the first moment it is knowable that nothing caught it.\n\n\
                both are paid for process-wide while they are on: the events \
                behind them cannot be armed per code object.\n\n\
                each rule of `classes` comes back with `found`, what its name is \
                in the program now, read without importing anything: `class`, \
                `unresolved` with `why` — not imported yet, or a class no module \
                holds; the rule still decides for a class of that name when one \
                is raised — `not_an_exception` with `what`, or `renamed` with \
                `named`, an alias whose class calls itself `named`, which is the \
                name the rule needs."
                .to_string(),
            schema: object(
                serde_json::json!({
                    "session": handle(SESSION),
                    "raised": { "type": "boolean", "description":
                        "stop where an exception is raised, caught or not" },
                    "uncaught": { "type": "boolean", "description":
                        "stop where an exception leaves the outermost frame" },
                    "classes": {
                        "type": "array",
                        "description": "a rule per exception class, which decides for \
                            that class in place of the two above. the class matches \
                            subclasses, and the rule for the nearest class decides. a \
                            rule with neither `raised` nor `uncaught` leaves its class \
                            out of a filter that is on",
                        "items": object(serde_json::json!({
                            "name": { "type": "string", "description":
                                "`module.QualName`, or a builtin's bare name" },
                            "raised": { "type": "boolean", "description":
                                "stop where one is raised" },
                            "uncaught": { "type": "boolean", "description":
                                "stop where one leaves the program" },
                            "libraries": { "type": "boolean", "description":
                                "stop where a library's code raises one, rather than \
                                 where it first arrives in the program's own code. \
                                 PyCharm's \"ignore library files\" is this, false" },
                        }), &["name", "raised", "uncaught", "libraries"]),
                    },
                }),
                &[],
            ),
        },
        Tool {
            name: "set_catchpoints",
            title: "stop when the program does something",
            description: "the whole set rather than a delta. a catchpoint stops the \
                program when it raises a PEP 578 audit event — `open`, \
                `socket.connect`, `subprocess.Popen`, `import`, `exec`, \
                `os.remove` — **before** cpython does the thing: the file is not \
                open yet, the child does not exist, the module's body has not \
                run. the stop's `reason` is `caught`, with the `event`, its \
                `arguments` read the way a variable is, and the innermost python \
                frame's `file` and `line` — for most events a library's, with the \
                program's own frame further down the stack.\n\n\
                every name is checked against the audit events cpython raises on \
                the running release, read from its source. a name it does not \
                raise is refused with the nearest ones it does, rather than armed \
                and never stopping; `custom` arms an event the program raises \
                itself through `sys.audit`, unchecked. `family.*` is every event \
                whose name begins `family.`, and `*` every event — the answer's \
                `covers` lists them.\n\n\
                events bpd raises itself — reading frames at a stop, evaluating — \
                are never caught. a catchpoint costs nothing while none is set, \
                and one hash lookup per event while any is."
                .to_string(),
            schema: object(
                serde_json::json!({
                    "session": handle(SESSION),
                    "catchpoints": {
                        "type": "array",
                        "items": object(
                            serde_json::json!({
                                "id": integer(
                                    "your id for it, echoed in every stop and log \
                                     record it makes. numbered apart from the \
                                     breakpoints, which this server numbers itself"
                                ),
                                "event": { "type": "string", "description":
                                    "an audit event's whole name, `family.*`, or `*`" },
                                "custom": { "type": "boolean", "description":
                                    "the program raises this event itself through \
                                     `sys.audit`, so no table of cpython's holds \
                                     it. it is armed unchecked: one that never \
                                     stops may be one the program never raises" },
                                "condition": { "type": "string", "description":
                                    "a python expression that has to be true before \
                                     anything happens. it sees `event`, the name, \
                                     and `args`, the tuple of arguments cpython \
                                     raised it with — `args[0].endswith('.json')` \
                                     on `open` — over the builtins. **not** the \
                                     frame's locals: the frame that raises an event \
                                     is usually a library's. one that raises \
                                     **stops**, as `catch_failed`" },
                                "hits": {
                                    "type": "object",
                                    "description": "which of the qualifying events \
                                        to act on, counted as a breakpoint's hits are",
                                    "properties": {
                                        "hits": { "type": "string",
                                            "enum": ["exactly", "at_least", "every"] },
                                        "count": { "type": "integer", "minimum": 1 },
                                    },
                                    "required": ["hits", "count"],
                                    "additionalProperties": false,
                                },
                                "log": { "type": "string", "description":
                                    "produce a log record instead of stopping, \
                                     with `{event}` and `{args[0]}` to put in it. \
                                     the record names the event it `caught`" },
                                "suspend": {
                                    "type": "string",
                                    "enum": ["all", "thread", "none"],
                                    "default": "thread",
                                    "description": "what a catch holds, as a \
                                        breakpoint's `suspend` does",
                                },
                            }),
                            &["id", "event"],
                        ),
                    },
                }),
                &["catchpoints"],
            ),
        },
        Tool {
            name: "debug_children",
            title: "debug the program's children",
            description: "**off by default.** with this on, a child this \
                program starts opens a debug session of its own and arrives \
                **held** — a second session, with its own stops and its own \
                numbering, which `sessions` lists and the `session` argument \
                reaches. with it off a child runs exactly as it would have \
                without a debugger, and is reported rather than debugged.\n\n\
                it covers both ways a child comes into being, and they are held \
                differently because they are different things. a **forked** \
                child is a copy of this process and is held at the line that \
                forked. a child that was **exec'd** — `subprocess`, \
                `multiprocessing` with `spawn` or `forkserver`, django's \
                `runserver` reloader — is a fresh interpreter, so it is held at \
                its own startup, before its program has been compiled: there is \
                no line on that stop and no stack under it, because nothing of \
                the program has run. set breakpoints there and resume.\n\n\
                it must be set **before** the child is made. a fork reads it \
                inside `os.fork()` with nothing left to ask, and an exec reads \
                the environment this writes, which `subprocess` copies before \
                bpd is told anything.\n\n\
                **this is the one setting a program can notice.** an exec'd \
                child is reached through `PYTHONPATH`, appended — so with this \
                on the program's environment gains `PYTHONPATH` and three \
                `BPD_CHILD_*` names, and its `sys.path` gains one last entry. \
                nothing else, and turning it off puts all of it back. a child \
                that is not python inherits the variables and ignores them; a \
                python **grandchild** inherits them and attaches.\n\n\
                a fork on a platform that has none is refused rather than \
                accepted and never acted on. the answer is what the agent says \
                is set, read back rather than echoed."
                .to_string(),
            schema: object(
                serde_json::json!({
                    "session": handle(SESSION),
                    "on": { "type": "boolean", "description":
                        "whether a child of this session's program opens a \
                         session of its own" },
                }),
                &["on"],
            ),
        },
        Tool {
            name: "sessions",
            title: "every session this debuggee holds",
            description: "list the debugged processes. one is ordinary; a second \
                appears when the program made a **child** and `debug_children` \
                was on — this server writes nothing that is not an answer, so \
                this is how a session that arrived while the program was running \
                is found.\n\n\
                each says whether bpd started that process. one bpd did not \
                start — a debugged child — cannot be terminated and has no exit \
                code to read: bpd is not its parent, so what it exited with is \
                not bpd's to give, and both are refused by name rather than \
                invented.\n\n\
                a tool that is about one of these programs requires its \
                `session`, as the handle given here."
                .to_string(),
            schema: object(serde_json::json!({}), &[]),
        },
        Tool {
            name: "continue_",
            title: "let every held thread go, and return the next stop",
            description: "resume everything bpd is holding and wait for what the \
                program does next — **the stop is the return value**. the answer \
                is one of: `stopped` (with the stop and its top frames), \
                `exited` (with the exit code), `ended` (the program is over and \
                bpd cannot say what it exited with, because bpd did not start \
                that process), `finishing` (the program ran to its end with \
                threads still held, so it cannot exit until they are resumed), \
                or `timed_out`."
                .to_string(),
            schema: object(
                serde_json::json!({
                    "session": handle(SESSION),
                    "deadline_ms": integer(DEADLINE),
                    "frames": integer(FRAMES),
                }),
                &["deadline_ms"],
            ),
        },
        step(
            "step_over",
            "step over a line",
            "run to the next line of this frame, whatever it calls on the way. a \
             frame that **suspends** is not left: a `yield` or an `await` hands \
             control away and comes back, so this lands on the next line of the \
             same frame rather than in the generator's consumer or in the event \
             loop.",
        ),
        {
            let mut tool = step(
                "step_in",
                "step into the next frame entered",
                "stop at the first line of the next frame this thread enters — a \
                 function called, a generator or coroutine resumed, or one thrown \
                 into. a line that enters nothing behaves as `step_over`. with \
                 `target`, it goes into that one call of the line and through \
                 every other.",
            );
            tool.schema["properties"]["target"] = serde_json::json!({
                "type": "integer",
                "minimum": 0,
                "description": "the call of the held line to step into, by the \
                                `offset` `step_in_targets` answered with. a call \
                                into a builtin enters no frame, and the step \
                                lands where `step_over` would",
            });
            tool
        },
        Tool {
            name: "step_in_targets",
            title: "the calls the held line is still to make",
            description: "every call of the frame's line at or after where it is, \
                in the order the line makes them, each named by what it calls as \
                the source spells it — `sum`, `self.area` — with the `offset` \
                `step_in`'s `target` takes. `columns` are utf-16 code units counting \
                from one, for a call on one line. only the executing frame has calls \
                to offer, and a file edited since it was compiled is refused rather \
                than named from text that is not what runs."
                .to_string(),
            schema: object(
                serde_json::json!({
                    "session": handle(SESSION),
                    "stop": integer(STOP),
                    "frame": integer(FRAME),
                }),
                &[],
            ),
        },
        step(
            "step_out",
            "run this frame to its end",
            "run until this frame is finished and stop at the next line of its \
             caller. finished, not suspended: a generator that yields is resumed \
             later and is still the frame being stepped, so this runs it to its \
             end.",
        ),
        Tool {
            name: "wait",
            title: "wait for the program without touching it",
            description: "wait for the next thing the program does, resuming \
                nothing and arming nothing. this is what to call after a \
                `timed_out` answer to keep waiting, and it is the only tool that \
                does not perturb the program at all."
                .to_string(),
            schema: object(
                serde_json::json!({
                    "session": handle(SESSION),
                    "deadline_ms": integer(DEADLINE),
                    "frames": integer(FRAMES),
                }),
                &["deadline_ms"],
            ),
        },
        Tool {
            name: "pause",
            title: "hold the next thread that reaches a line",
            description: "the one thing that can be asked of a program with \
                nothing held. there is nothing in cpython that suspends a \
                thread, so this arms a line event for the whole program and \
                holds whichever thread arrives first — which thread that is \
                belongs to the operating system, and the answer says which \
                threads were running python when it went on.\n\n\
                `running` counts only threads bpd is **not** already holding, \
                because a held thread reaches no line until it is resumed. so an \
                empty `running` means nothing will arrive until either a held \
                thread is let go or a thread parked in a C call — where there is \
                no monitoring event to hold one at — comes back into python, and \
                the answer's `note` says which of those two it is."
                .to_string(),
            schema: object(
                serde_json::json!({
                    "session": handle(SESSION),
                    "deadline_ms": integer(DEADLINE),
                    "frames": integer(FRAMES),
                }),
                &["deadline_ms"],
            ),
        },
        Tool {
            name: "resume",
            title: "let held threads go without waiting",
            description: "let threads go and return as soon as they have been \
                let go, without waiting for what they do next. what to use when \
                several threads are held and only some should run on; naming a \
                thread that is not held refuses the whole request rather than \
                half performing it."
                .to_string(),
            schema: object(
                serde_json::json!({
                    "session": handle(SESSION),
                    "threads": { "type": "array", "items": integer("a thread identity"),
                        "description": "the interpreter's thread identities to \
                                        let go, as reported on a stop. omit for \
                                        every thread that is held" },
                }),
                &[],
            ),
        },
        Tool {
            name: "stack",
            title: "one held thread's stack",
            description: "walk the frame chain of a held thread. the held \
                thread's stack is a **snapshot** in either thread mode — it is \
                inside a monitoring callback and cannot return — while \
                everything the frames point at is a sample. no stack is \
                available for a thread bpd is not holding: its frames are moving."
                .to_string(),
            schema: object(
                serde_json::json!({
                    "session": handle(SESSION),
                    "stop": integer(STOP),
                    "top": integer("how many frames to report, from the one that \
                                    stopped. omit for all of them"),
                }),
                &[],
            ),
        },
        Tool {
            name: "variables",
            title: "read one scope of one frame",
            description: "python resolves a name by **which scope it is in**, \
                decided at compile time, so the four are read separately and \
                never merged: `local` is the frame's own locals, `cell` are the \
                locals a nested function captures, `free` are the variables this \
                frame captures from an enclosing one, and `global` is the module \
                namespace. a captured argument is in `local` **and** `cell`, \
                because cpython says it is both.\n\n\
                the answer separates three things a merged mapping would lose: \
                what the scope holds, names the scope has that hold nothing at \
                this line (`unbound`), and names whose value the frame does not \
                expose (`unreadable`). `left_out` names every bound that bit."
                .to_string(),
            schema: object(
                serde_json::json!({
                    "session": handle(SESSION),
                    "stop": integer(STOP),
                    "frame": integer(FRAME),
                    "scope": { "type": "string", "enum": ["local", "cell", "free", "global"],
                        "description": "which scope. `global` is expensive: a \
                                        module namespace begins with \
                                        `__builtins__`" },
                    "detail": detail(),
                    "names": { "type": "array", "items": { "type": "string" },
                        "description": "only these names of the scope. the \
                                        whole budget goes on them rather than \
                                        on everything else the scope holds. a \
                                        name the scope does not have is not in \
                                        the answer" },
                    "objects": { "type": "integer", "minimum": 0,
                        "description": "the first level at which objects \
                                        are not opened, the scope's own values \
                                        being level 0: `0` opens none, `1` \
                                        opens the scope's own and not what they \
                                        hold. an object at that level or below \
                                        is `unopened`, while containers there \
                                        are still read to `detail.depth`" },
                }),
                &["scope"],
            ),
        },
        Tool {
            name: "facts",
            title: "what is provable about a frame's names, and for how long",
            description: "`variables` says what a scope holds **right now**. this says what is true of a name *and* how far past this line that can be carried — which is the half you need to reason about code that has not run yet, and the half you cannot work out from a value.

                every fact carries a `stability`. `permanent` means nothing the program can do makes it false, short of rebinding the name —                 which is in the source you are reading, not in the object. `until` names what would have to happen: the object's contents changing, its attributes being assigned, or its `__class__`                 being reassigned. the judgement comes from cpython itself —                 whether the type is a heap type, whether instances keep a dictionary, and whether the type is one whose storage is its value — so `x == 3` on an `int` is permanent and the same reading of an `int` subclass is not.

                **it runs none of the program.** a reading that would need `__bool__`, `__len__`, a property or a `__getattr__` is not taken and not guessed at: that name comes back in `silent`                 naming what would have run. use `evaluate` when you want the program's own answer and are willing to pay for it.

                a name may be a dotted path — `self.limit` — and every segment is read out of an object's own storage. every name asked about comes back in exactly one of `proved` and `silent`."
                .to_string(),
            schema: {
                // not `frame_properties`: those carry a `detail`, which bounds
                // how much of a value **graph** is read. a fact carries one
                // value and is bounded by `limit` instead, and a schema
                // advertising an argument the tool does not take is an
                // instruction an agent would follow and bpd would refuse
                let mut properties = serde_json::json!({
                    "session": handle(SESSION),
                    "stop": integer(STOP),
                    "frame": integer(FRAME),
                });
                properties["names"] = serde_json::json!({
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "the names to prove things about, each a name or a dotted path. \
                                    named rather than the whole scope because you are the one \
                                    reading the source that mentions them",
                });
                properties["limit"] = serde_json::json!({
                    "type": "object",
                    "properties": {
                        "text": { "type": "integer",
                            "description": "how many characters of a value one fact may carry. a \
                                            longer value produces no fact rather than a cut one, \
                                            because a cut value is a different claim" },
                        "depth": { "type": "integer",
                            "description": "how many segments of a dotted path to follow" },
                    },
                    "additionalProperties": false,
                    "description": "how much one fact may cost. omit for the defaults",
                });
                object(properties, &["names"])
            },
        },
        Tool {
            name: "template_context",
            title: "read a django template frame's context, layer by layer",
            description: "the template equivalent of `variables`, and the only \
                thing that reads a django template frame — one is \
                **synthesised**, the interpreter has no frame for it, and it \
                has no python scopes at all. `stack` says which frames are \
                which: a frame whose `kind` is `template` is one of these, and \
                its `python_frame` is the frame underneath where python is \
                read.\n\n\
                `django.template.Context` is a **stack of dicts** and is \
                reported as one, never merged: django resolves a name by \
                walking the layers from the last backwards, so a name in two \
                layers is a shadowing that decides what the template renders — \
                and that is usually what is being debugged. layer 0 is django's \
                builtins, layer 1 is the dictionary the render was given, and \
                every `{% block %}`, `{% with %}`, `{% for %}` or \
                `{% include ... with %}` that is open adds one."
                .to_string(),
            schema: object(
                serde_json::json!({
                    "session": handle(SESSION),
                    "stop": integer(STOP),
                    "frame": integer(FRAME),
                    "detail": detail(),
                }),
                &[],
            ),
        },
        Tool {
            name: "evaluate",
            title: "evaluate an expression in a frame",
            description: "compiled at the request and evaluated against the \
                frame's own globals and locals, which is what `LOAD_NAME` sees. \
                **this runs the program's own code**, by request.\n\n\
                an expression that raises, and one that does not compile, are \
                both answers carrying the exception rather than failures: the \
                interpreter is the authority on what an expression is. this \
                thread's breakpoints are suppressed while it runs.\n\n\
                **the frame decides the language.** against a frame whose `kind` \
                is `template` the text is django template syntax, not python, \
                and django resolves it: `a.b` is a dictionary key before it is \
                an attribute, a name holding a callable is **called**, and \
                `x|upper` is a filter. that is what the same text means where \
                the user is looking. for python in a template frame, name the \
                `python_frame` the stack reports beside it."
                .to_string(),
            schema: {
                let mut properties = frame_properties();
                properties["expression"] = serde_json::json!({
                    "type": "string",
                    "description": "the expression. python in a python frame, \
                                    and django template syntax in a template one",
                });
                properties["statements"] = serde_json::json!({
                    "type": "boolean",
                    "description": "when the text is not an expression, run it as \
                                    statements in the frame — an assignment, an \
                                    `import`, a `for` — and answer `None`. an \
                                    expression is still evaluated as one first. \
                                    false when left out, so looking never changes \
                                    the program",
                });
                object(properties, &["expression"])
            },
        },
        Tool {
            name: "set_variable",
            title: "write a name of a frame's scope",
            description: "write a name the scope **already has**, and read back \
                what the frame holds afterwards. a name the code object does not \
                have is refused: `f_locals` accepts such a write and keeps it, \
                the compiled function goes on reading its fast locals, and the \
                debugger would be reporting a change the program never received.\n\n\
                writing something *inside* a value is not offered at all — that \
                means running the program's own `__setattr__` or `__setitem__`, \
                which is the program rather than the debugger."
                .to_string(),
            schema: {
                let mut properties = frame_properties();
                properties["scope"] = serde_json::json!({
                    "type": "string",
                    "enum": ["local", "cell", "free", "global"],
                    "description": "which scope the name is in",
                });
                properties["name"] = serde_json::json!({
                    "type": "string",
                    "description": "the name to write",
                });
                properties["value"] = serde_json::json!({
                    "type": "string",
                    "description": "a python expression, evaluated in that frame, \
                                    for the new value",
                });
                object(properties, &["scope", "name", "value"])
            },
        },
        Tool {
            name: "set_next_statement",
            title: "move the held frame to another line",
            description: "move where the program will carry on from, **without \
                running anything**: the thread stays held, at the line it moved \
                to. the lines between where it was and where it is now are not \
                executed.\n\n\
                only in the frame the thread is executing — `frame: 0`, and the \
                frame under a template frame is not it either. a frame further \
                down is suspended in a call, and cpython *accepts* a move in one \
                rather than refusing it: the frame then runs on with a value \
                stack that no longer matches where it is, and returns something \
                it never computed. bpd refuses instead.\n\n\
                what the answer tells you that nothing else would:\n\n\
                - `at` is read off the frame, because **no line event is \
                  delivered for the line a jump moves to**. a debugger that \
                  waited to be told would report the line after it\n\
                - `unannounced` names breakpoints on the destination line that \
                  will **not** fire as the program goes on from there, for the \
                  same reason. they are still set, and fire when it next comes \
                  to the line\n\
                - `bound_to_none` names locals that held nothing and hold `None` \
                  now. cpython binds every unbound local of the frame as part of \
                  a jump — it is a change to the program the debugger caused\n\n\
                it does **not** run the cleanup of a block it leaves: jumping out \
                of a `with` does not call `__exit__` and jumping out of a `try` \
                does not run its `finally`. cpython does not, and bpd does not \
                pretend to.\n\n\
                in a generator, a coroutine or an async generator, a move that \
                would land where the call made it is refused too: the line it \
                begins on, which is its `def`, or its first decorator when it has \
                one. cpython takes that move, and the frame makes a second \
                generator out of itself.\n\n\
                a line cpython will not move to is refused with cpython's own \
                reason — `can't jump into the body of a for loop`, `can only jump \
                from a 'line' trace event` — and the frame does not move."
                .to_string(),
            schema: object(
                serde_json::json!({
                    "session": handle(SESSION),
                    "stop": integer(STOP),
                    "frame": integer(FRAME),
                    "line": integer("the line of that frame's file to move to. it \
                                     has to be a line of the code object the \
                                     frame is running, and whether it can be \
                                     reached from where the frame is is answered \
                                     when the move is made"),
                }),
                &["line"],
            ),
        },
        Tool {
            name: "restart_frame",
            title: "run the held frame again, with the locals a call binds",
            description: "**two ways, and `again` picks.** they are different \
                operations rather than two implementations of one. the default \
                (`either`) prefers the first and falls back to the second.\n\n\
                `in_place` — **run the frame again where it stands.** the frame \
                is moved back to the top of its own body and its locals are put \
                back to what a call that had just started would hold. its \
                **caller is never touched**: it stays suspended in the `CALL`, \
                nothing on its line runs a second time, and when the frame does \
                return its value goes where the program was always going to put \
                it. so `x = f(f2())` restarts `f` without `f2` running twice, and \
                `x = f(obj.attr)` restarts `f` without the property's getter \
                running twice — not because either is analysed and found safe, \
                but because neither is re-executed at all. the same holds for a \
                frame called from C and one reached by an attribute lookup.\n\n\
                **the thread is not resumed and no second stop follows.** this \
                stop is the restart; it stays current and still answers \
                questions, and the frame it names is the restarted frame at its \
                first line. it is the **same frame object**, not a new one — a \
                call would make a new frame and this does not, so anything the \
                program holds it by still holds it.\n\n\
                **it leaves no block.** a `with` the frame was inside gets no \
                `__exit__` and a `try` gets no `finally`, and the body then \
                enters that block again from the top. what the frame was the last \
                holder of is let go of, and that closes a suspended generator — \
                so a `@contextlib.contextmanager` does run its cleanup, and a \
                class with an `__exit__` does not. the answer says \
                `inside_a_block` when this happened.\n\n\
                **a frame that is not the one executing** is reached by having \
                everything above it return first, innermost outward. that is the \
                one reset that **does** resume the thread, so it answers \
                `unwinding` and the reset arrives as a `frame_reset` stop. \
                **nothing of the program runs on the way**: each frame above makes \
                its return and no more, and the rest of the line it was called \
                from does not run. so it does not matter where in its line or its \
                body the frame made the call — `return helper()` as the last \
                statement is reached like any other. the frames above are gone \
                rather than suspended. the other end is `restart_abandoned`, when \
                another `sys.monitoring` tool of the program's raises as it is \
                told of what is happening. one that ends the whole thread that way \
                leaves none to hold, and neither stop comes. what those frames were \
                the last holder \
                of is finalised before the stop, where a breakpoint in a \
                finaliser is not hit.\n\n\
                refused, by name, when: the frame **writes over one of its own \
                parameters** (the parameter slots are the only place what the \
                call passed still exists, so it has been lost); it is a generator or coroutine; or \
                bpd could not establish where this interpreter keeps a frame's \
                locals. and for a frame with others above it, when one of those is \
                a generator or coroutine, was called by **native code** (the key \
                of a `sorted`, an `__init__`), or has no `return` in it at \
                all.\n\n\
                `through_the_caller` — **force the frame out and rewind the \
                caller**, so the interpreter builds a frame that has never run. \
                ask for this when a genuinely new frame is what you want. it \
                **resumes the thread**: do not ask this stop anything more; wait \
                for the next stop, which is `restarted` at the first line of the \
                fresh frame, or `restart_abandoned` when it could not be finished \
                — the frame gone, with that stop carrying which of several \
                reasons it was and what became of the caller's line. a **third** thing can \
                happen: another stop (a breakpoint, an exception, a pause) \
                reaching this thread first takes the restart off, and that stop \
                carries `taken_off` saying so and what the program does \
                instead.\n\n\
                **it runs no block cleanup.** forcing the frame out is an \
                `f_lineno` jump, so a `with` the frame was inside gets no \
                `__exit__` and a `try` gets no `finally` — measured with a plain \
                class context manager: two `__enter__`, one `__exit__`. what the \
                jump does not run, the frame **dying** can: anything it was the \
                last holder of is finalised at that moment — a `__del__`, or the \
                `GeneratorExit` thrown into a suspended generator, which runs its \
                `finally` and the `__exit__` of any `with` inside it. a \
                `@contextlib.contextmanager` is exactly that shape, so its \
                cleanup **does** run, at a point the program never reached.\n\n\
                **its unit is the caller's line, not the call.** everything on \
                that line runs a second time, so a line carrying anything besides \
                the one call is refused by name: an attribute, a subscript, an \
                operator, a store into an attribute, or a second call. so are a \
                frame with no clean exit, a call the caller has no statement \
                after, and a generator or coroutine. **most of these are exactly \
                what `in_place` does not have to ask**, which is why it is the \
                default.\n\n\
                every refusal is decided off the bytecode **before anything is \
                attempted**, and names what stood in the way — of whichever ways \
                were tried. neither is `undo`: side effects the frame already \
                performed are not undone."
                .to_string(),
            schema: object(
                serde_json::json!({
                    "session": handle(SESSION),
                    "stop": integer(STOP),
                    "frame": integer(FRAME),
                    "again": {
                        "type": "string",
                        "enum": ["either", "in_place", "through_the_caller"],
                        "description": "which of the two ways to run the frame \
                            again. `either` (the default) prefers running it \
                            where it stands and falls back to rewinding the \
                            caller. `in_place` keeps the same frame object and \
                            never touches the caller. `through_the_caller` builds \
                            a genuinely new frame and resumes the thread",
                    },
                }),
                &[],
            ),
        },
        Tool {
            name: "record",
            title: "record where the program goes",
            description: "start or stop recording the program's path.\n\n\
                **this is the one mode that turns off what makes bpd fast.** a \
                line is normally watched once and then disabled — six callbacks \
                for nine hundred thousand line executions — and a recorder needs \
                every one of them. measured at about 4x a bare run. it is off by \
                default and worth turning on for a region of a run, not a \
                session.\n\n\
                `depth` decides whether it records **where** only or what the \
                frame held as well. the prices are very different and measured \
                — see the trail documentation — so the cheap one is the \
                default and the expensive one is asked for.\n\n\
                what it keeps of a value is **text**, read without running any \
                of the program: no `repr`, no `__len__`, no `__str__`. that is \
                a weaker answer than a repr and it is one that cannot be wrong, \
                and it is what keeps the window bounded — a reference would \
                keep alive objects the program had finished with.\n\n\
                stopping keeps the trail, because stopping is what you do in \
                order to read it."
                .to_string(),
            schema: object(
                serde_json::json!({
                    "session": handle(SESSION),
                    "on": { "type": "boolean", "description":
                        "whether to record. starting clears any earlier trail, \
                         because one spanning two recordings has a gap in it \
                         that nothing marks" },
                    "depth": {
                        "type": "string",
                        "enum": ["where", "frame", "locals", "values"],
                        "description":
                            "how much of each step to keep. `where` is the \
                             location and is the default. `values` also keeps \
                             what the frame held, rendered as text, and costs \
                             several times as much again. `frame` and `locals` \
                             keep neither and exist so the cost of the other \
                             two can be told apart",
                    },
                }),
                &["on"],
            ),
        },
        Tool {
            name: "trail",
            title: "where the program has been",
            description: "the window of places the program went while recording, \
                oldest first, with the thread that was there.\n\n\
                `dropped` is not decoration: the window holds a fixed number of \
                steps, and anything that fell out of it is counted. a trail \
                whose `dropped` is above zero does **not** begin where the \
                recording did, and reading its oldest entry as the start is the \
                one mistake this answer exists to prevent.\n\n\
                there are no values here. see `record`."
                .to_string(),
            schema: object(
                serde_json::json!({ "session": handle(SESSION) }),
                &[],
            ),
        },
        Tool {
            name: "recompositions",
            title: "why the ui recomposed",
            description: "why the program's ui recomposed: the trace ring the \
                basedpython-ui runtime keeps, read off its own storage without \
                running any of the program — on a held thread, or on one of the \
                agent's own while the program runs.\n\n\
                every record says what happened and why — a scope that ran, with \
                every cause it ran for (a state cell written, at which site, from \
                what to what; an argument that changed; its parent running; a \
                recovery from an error — a key change is `created` on the new \
                scope with the old key under the parent's `disposed`); a state \
                write, with how many readers it reached; a frame, with what it \
                cost; a scope \
                that raised; a write refused during composition. every location \
                is a `.by` line when the build's source map covers it, with the \
                generated python beside it.\n\n\
                `records.dropped` is not decoration: the runtime's ring is \
                bounded and so is this answer, and anything that fell off either \
                is counted. an answer whose `dropped` is above zero does **not** \
                begin where the trace did. a program that never imported the \
                runtime, one whose runtime has tracing off, and one whose runtime \
                writes a format this bpd does not read are each refused by name \
                rather than answered with an empty ring."
                .to_string(),
            schema: object(
                serde_json::json!({ "session": handle(SESSION) }),
                &[],
            ),
        },
        Tool {
            name: "just_my_code",
            title: "stop and step only in the program's own code",
            description: "with this on, an exception a library raises and \
                catches is not a stop, one a library raises into the program is \
                a stop where it first arrives in the program's own code, and a \
                step in goes through a library's code to the next function of \
                the program's that it calls. off by default for an agent: every \
                raise and every frame is stopped and stepped in.\n\n\
                a library is a file that is not a file — a frozen module, \
                `<string>` — or one under the standard library or a \
                site-packages directory of the interpreter running the program, \
                and the answer's `libraries` lists those directories as the \
                interpreter named them."
                .to_string(),
            schema: object(
                serde_json::json!({
                    "session": handle(SESSION),
                    "on": { "type": "boolean", "description":
                        "whether to stop and step only in the program's own code. \
                         what comes back is what the agent says is set" },
                }),
                &["on"],
            ),
        },
        Tool {
            name: "watch_recompositions",
            title: "watch the ui recompose",
            description: "forward every trace record the basedpython-ui runtime \
                writes, as it writes it. the runtime announces each record it \
                appends as an audit event, and with this on the agent reads the \
                record off that event and queues it for a thread of its own to \
                send — the program never waits on the stream. a record the \
                queue cannot hold while nothing is reading is dropped in the \
                program and counted.\n\n\
                the records arrive under a `recompositions` key on the answer to \
                whichever call the program was running during — this server \
                writes nothing that is not an answer — keeping at most two \
                hundred between calls. `dropped` counts both what that bound \
                left out and what the program's queue dropped, and `says` names \
                which. a busy ui writes one per scope run, so read \
                `recompositions` on every control tool's answer while this is \
                on, and turn it off when the question is answered.\n\n\
                accepted before the program has imported the runtime: watching \
                is an interest in records to come, and only `recompositions` \
                needs the runtime to exist."
                .to_string(),
            schema: object(
                serde_json::json!({
                    "session": handle(SESSION),
                    "on": { "type": "boolean", "description":
                        "whether to forward records. what comes back is what the \
                         agent says is set" },
                }),
                &["on"],
            ),
        },
        Tool {
            name: "retainers",
            title: "what is holding an object",
            description: "why an object is still alive. name it with an \
                expression in a frame, the way `evaluate` does — an object has \
                no id of its own that outlives being asked about.\n\n\
                the answer says what holds it and, where the shape can be read, \
                **where inside** each holder it sits: the value under a dict \
                key, an index of a list, an attribute of an object. `through` \
                being absent means the holder's shape could not be read, not \
                that it holds it nowhere.\n\n\
                `coverage` is on every answer and is not a footnote. this walk \
                is the collector's referent graph, which is blind to untracked \
                objects — an int, a str — and to holders that are not python \
                objects at all, **bpd's own included**. a list of holders \
                without that answers a narrower question than the one you asked."
                .to_string(),
            schema: object(
                serde_json::json!({
                    "session": handle(SESSION),
                    "stop": integer(STOP),
                    "frame": integer("which frame of the stack to evaluate in, \
                                      counting from 0 at the top"),
                    "expression": { "type": "string", "description":
                        "a python expression naming the object to ask about, \
                         evaluated in that frame. it runs the program's own \
                         code exactly as `evaluate` does" },
                }),
                &["expression"],
            ),
        },
        Tool {
            name: "replace_code",
            title: "make the running process run the code on disk",
            description: "you edited a file and the process is still running \
                what was there when it was imported. this replaces the code of \
                every function of that file, in place, **without restarting \
                anything** — `function.__code__` is rebound, so a method is \
                caught with it and every instance that already exists sees the \
                new one immediately.\n\n\
                the top level is **not** re-run. no name is bound or unbound and \
                no object is created, so every reference the program already \
                holds is the one it held before.\n\n\
                it is applicable exactly when every difference between the file \
                on disk and the code that is running is inside the body of a \
                function that exists in both and takes the same arguments. \
                anything else is refused — a changed module body, a function or \
                class added or removed, a changed class body, a changed \
                signature, or a frame anywhere in the process that is running \
                code about to change.\n\n\
                **nothing is ever applied partially.** a refusal changes nothing \
                at all and carries *every* reason it had rather than the first, \
                so one call tells you the whole of what to fix.\n\n\
                a frame running the code is refused for honesty rather than \
                safety: cpython accepts the assignment and the frame in flight \
                would run the old code to completion, which means the process \
                would be running two versions of one function until it returned. \
                let it return first.\n\n\
                what tells you this is worth calling is `source` answering \
                `not_the_same_code`: bpd compiles the file and requires the \
                frame's own code object to be in the result, so that answer \
                means the file on disk is no longer what is running."
                .to_string(),
            schema: object(
                serde_json::json!({
                    "session": handle(SESSION),
                    "file": {
                        "type": "string",
                        "description": "the file whose code to replace, on the \
                                        debuggee's own filesystem. it is matched \
                                        by filesystem identity rather than by \
                                        path text, so a symlink and the file it \
                                        points at are the same file. a `.by` may \
                                        be named: the interpreter never compiled \
                                        one, so it is resolved to the generated \
                                        python through the build's own source \
                                        map. give this or `files`",
                    },
                    "files": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "several files, replaced together or not \
                                        at all — every refusal of every one of \
                                        them is collected before anything is \
                                        written. that is what staging a \
                                        basedpython build again produces: the \
                                        transpile is type-directed, so one edit \
                                        can change the python emitted for more \
                                        than one module, and applying some of \
                                        them would leave the process half way \
                                        between two versions of the build. give \
                                        this or `file`",
                    },
                    "remap": {
                        "type": "boolean",
                        "description": "read the build's `_by_sourcemap.py` again \
                                        before replacing anything, and arm the \
                                        whole breakpoint set against the tree it \
                                        describes. for a basedpython build whose \
                                        tree was just staged again: the map \
                                        beside the generated python was rewritten \
                                        too, and the new code is compiled as its \
                                        `.by` through the new table — the old one \
                                        no longer describes the tree. \
                                        it happens in the same message as the \
                                        replacement, before any code is swapped, \
                                        because anything split across two would \
                                        leave a window in which another thread's \
                                        location is mapped through the old one. \
                                        defaults to false, which is right for a \
                                        program that is not a basedpython build \
                                        — it has no map to read",
                    },
                    "retranspiled": {
                        "type": "array",
                        "description": "for a program `by run --in-place` runs: \
                                        what `by retranspile RUN_DIR FILE...` \
                                        printed for each edited `.by`, one json \
                                        object a line, as it printed them. in \
                                        place there is no tree to stage an edit \
                                        into and the run's `_by_sourcemap.py` is \
                                        never rewritten, so the transpile a `.by` \
                                        is replaced from comes with the request — \
                                        `RUN_DIR` is the directory of the \
                                        `_by_runner.py` the program was launched \
                                        as. each is checked against disk before \
                                        anything is compiled from it, and takes \
                                        the place of the entry its `.by` had. \
                                        name the `.by` files in `file` or `files`",
                        "items": {
                            "type": "object",
                            "properties": {
                                "source": { "type": "string" },
                                "key": { "type": "string" },
                                "byPath": { "type": "string" },
                                "lines": { "type": "string" },
                                "columns": { "type": "string" },
                                "digests": {
                                    "type": "object",
                                    "properties": {
                                        "by": { "type": "string" },
                                        "py": { "type": "string" },
                                    },
                                    "required": ["by", "py"],
                                    "additionalProperties": false,
                                },
                                "packages": { "type": "array", "items": { "type": "string" } },
                            },
                            "required": [
                                "source", "key", "byPath", "lines", "columns", "digests", "packages",
                            ],
                            "additionalProperties": false,
                        },
                    },
                    "even_under_a_live_frame": {
                        "type": "boolean",
                        "description": "apply it even where a frame is running \
                                        the code being replaced. defaults to \
                                        false, and that default is a guarantee \
                                        rather than caution: a frame that is \
                                        already running keeps its own code \
                                        object and finishes on the old body, so \
                                        until it returns the process runs two \
                                        versions of one function and a stack is \
                                        evidence about neither. with this on the \
                                        replacement is applied and every frame \
                                        that will finish on the old code is \
                                        named in the answer — a list that is \
                                        true when it is made and not afterwards, \
                                        because those frames return on their own \
                                        schedule and nothing reports when one \
                                        has",
                    },
                }),
                // neither `file` nor `files` alone: one of them is needed and
                // either will do, which `required` cannot say. naming one would
                // make the other unreachable for an agent reading the schema, so
                // the pairing is said in both descriptions and an empty set is
                // refused when it arrives
                &[],
            ),
        },
        Tool {
            name: "threads",
            title: "what every thread of the program is doing",
            description: "the only question that is about threads bpd is **not** \
                holding, and everything it says about one is a sample. two \
                samples are taken `settle_ms` apart and compared: `still` means \
                the thread was in the same place both times.\n\n\
                that is deliberately not a diagnosis. cpython exposes no owner \
                for a lock, so bpd cannot say a thread is waiting for one \
                another thread holds — a thread blocked in `sock.recv` and a \
                thread piled up behind a lock look identical from here.\n\n\
                it is answered whether or not a thread is held — a program that \
                is running is the case it is most for."
                .to_string(),
            schema: object(
                serde_json::json!({
                    "session": handle(SESSION),
                    "settle_ms": integer("how far apart to take the two samples. \
                                          defaults to 50ms, which is long enough \
                                          that a thread going round an ordinary \
                                          python loop is seen to move"),
                }),
                &[],
            ),
        },
        Tool {
            name: "stop_the_world",
            title: "hold every thread that can be held",
            description: "bpd's default is that a stop holds **one** thread and \
                everything else keeps running, on every build — the agent gives \
                the GIL back for the duration of a stop. this asks for the \
                other mode, until the named stop is resumed.\n\n\
                it names the threads it could **not** hold: a thread parked in a \
                C call has released the GIL and reaches no monitoring event, so \
                nothing here can stop it. only an empty `native` is a \
                whole-program snapshot, and every read taken afterwards carries \
                the mode it was taken in."
                .to_string(),
            schema: object(
                serde_json::json!({
                    "session": handle(SESSION),
                    "stop": integer(STOP),
                    "settle_ms": integer("how long to wait for the other threads \
                                          to arrive. defaults to 50ms"),
                }),
                &[],
            ),
        },
        Tool {
            name: "run_script",
            title: "run a whole investigation in one call",
            description: "submit a tree of debugger steps and get back **what \
                happened at every one of them**. this is what removes the round \
                trip per *investigation* rather than per operation: `run to the \
                third call with a negative amount, then step until the total \
                changes, and tell me the frame where it did` is one call.\n\n\
                the steps run in bpd, driving the session. only the predicates \
                reach the debuggee — python expressions evaluated in a chosen \
                frame, through the machinery a breakpoint condition uses — so \
                the program is disturbed by exactly the evaluations that were \
                asked for and nothing else.\n\n\
                **the transcript is the answer, not the final state.** every \
                record says which step of the tree it came from, where the held \
                thread was when it ran, and for a branch which way it went. the \
                same script over the same program produces the same transcript, \
                so one can be re-run to confirm a reading — nothing in it is a \
                wall clock reading.\n\n\
                a script drives **one thread**: the one the stop it names holds. \
                a step that fails halts it, and the rest does not run. a budget \
                is required on all three axes, and exhausting one returns the \
                transcript so far with `partial: true` and the bound that bit."
                .to_string(),
            schema: {
                let mut schema = object(
                    serde_json::json!({
                    "session": handle(SESSION),
                        "stop": integer(STOP),
                        "steps": {
                            "type": "array",
                            "description": "the steps, in the order they run",
                            "items": { "$ref": "#/$defs/step" },
                        },
                        "budget": budget(),
                    }),
                    &["steps", "budget"],
                );
                schema["$defs"] = serde_json::json!({ "step": step_definition() });
                schema
            },
        },
        Tool {
            name: "state",
            title: "describe a stop in one call",
            description: "say what you want to know about a stop and get it in \
                **one** answer: frames, the scopes of each of them, expressions \
                evaluated in a frame, and the source around each frame's line. \
                the tree walk — `stack`, then `variables` per scope, then \
                `variables` again for each nested object — is still there and \
                answers identically, because this is composed of the same \
                requests. what it removes is the round trips.\n\n\
                `detail.budget` bounds the **whole** query rather than each read \
                in it, and anything it did not reach is named in `left_out` \
                rather than being absent. the parts are read in this order: the \
                stack, the expressions, then frame by frame the source and the \
                scopes — so the open ended part is what a spent budget cuts.\n\n\
                the answer carries a `snapshot` id. every state is kept, under a \
                digest of itself, and `diff` compares two of them. an id does \
                **not** go stale: it names a reading that was already taken, so \
                it stays valid across any number of resumes — what ends with the \
                stop is asking that stop anything more.\n\n\
                `source` is only ever shown when bpd can prove it: the debuggee \
                compiles the file and checks that this frame's own code object \
                is in what came out. an edited file says so instead."
                .to_string(),
            schema: object(
                serde_json::json!({
                    "session": handle(SESSION),
                    "stop": integer(STOP),
                    "frames": integer(
                        "how many frames to describe, from the one that stopped. \
                         the scopes and the source are read for these and no \
                         others. defaults to 1, because every extra frame is a \
                         scope read nobody asked for"
                    ),
                    "scopes": {
                        "type": "array",
                        "description": "which scopes of each described frame to \
                                        read. omit for none — a query of \
                                        expressions alone is often the whole \
                                        question",
                        "items": {
                            "type": "string",
                            "enum": ["local", "cell", "free", "global"],
                        },
                    },
                    "expressions": {
                        "type": "array",
                        "description": "expressions to evaluate. **this runs the \
                                        program's own code**, by request. one \
                                        that raises is answered with the \
                                        exception, which is what it did",
                        "items": object(
                            serde_json::json!({
                                "expression": { "type": "string", "description":
                                    "the expression, as python" },
                                "frame": integer(FRAME),
                            }),
                            &["expression"],
                        ),
                    },
                    "source": integer(
                        "how many lines either side of each frame's current line. \
                         omit for none. the window is clamped to the code object \
                         that was verified, because nothing outside it was checked"
                    ),
                    "detail": detail(),
                }),
                &[],
            ),
        },
        Tool {
            name: "diff",
            title: "what changed between two states",
            description: "compare two `snapshot` ids and get back **the \
                difference**, rather than both states to compare yourself.\n\n\
                three things keep it from lying. a value that a bound cut short \
                in either snapshot is in `not_compared`, never in `unchanged` — \
                \"unchanged\" is a claim, and half a value is not evidence for \
                it. a depth of the stack that is running different code in the \
                two is not compared either, because depth is a position rather \
                than an identity. and something only one of the two read is \
                unknown rather than absent, so it is never reported as added or \
                removed.\n\n\
                a snapshot does not expire, so two stops any distance apart can \
                be compared. what each side says is the mode it was read in: in \
                non-stop mode the rest of the program was running, so each state \
                is a sample and the difference is between two samples."
                .to_string(),
            schema: object(
                serde_json::json!({
                    "session": handle(SESSION),
                    "before": { "type": "string", "description":
                        "the snapshot id to compare from, as `state` gave it out" },
                    "after": { "type": "string", "description":
                        "the snapshot id to compare to" },
                }),
                &["before", "after"],
            ),
        },
        Tool {
            name: "terminate",
            title: "end the debuggee",
            description: "kill the program. the last resort rather than a \
                resume: a program that is running cannot be asked for a stack \
                or a value, so this is what is left when it will not stop on its \
                own and will not pause. the \
                session has no program after it. \
                with `graceful`, ask instead: the program is sent a `SIGTERM` it \
                can handle, once, and every held thread is let go so that it can. \
                nothing is ended by this and the session goes on, so call `wait` \
                for how it exits, and `terminate` without `graceful` if it does \
                not."
                .to_string(),
            schema: object(
                serde_json::json!({
                    "session": handle(SESSION),
                    "graceful": { "type": "boolean",
                        "description": "ask the program to end the way it can \
                                        handle rather than killing it. refused on \
                                        windows, which has no such signal" },
                }),
                &[],
            ),
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    /// an answer of `by retranspile` is handed on as it was printed, so the
    /// schema an agent reads has to name what bpd takes, field for field: a
    /// field `by` started printing that the schema does not name is one an agent
    /// is told to leave out and bpd refuses for leaving out
    #[test]
    fn the_schema_of_an_answer_of_by_retranspile_names_every_field_bpd_takes() {
        let replace = tools()
            .into_iter()
            .find(|tool| tool.name == "replace_code")
            .expect("there is a `replace_code`");
        let item = &replace.schema["properties"]["retranspiled"]["items"];
        let answer = serde_json::to_value(bpd_core::source_map::Retranspiled {
            source: "a.by".into(),
            key: "a.py".into(),
            by_path: "a.by".into(),
            lines: String::new(),
            columns: String::new(),
            digests: bpd_core::source_map::RetranspiledDigests {
                by: String::new(),
                py: String::new(),
            },
            packages: Vec::new(),
        })
        .expect("an answer serialises");
        let fields: BTreeSet<&str> = answer
            .as_object()
            .expect("an answer is an object")
            .keys()
            .map(String::as_str)
            .collect();
        let named: BTreeSet<&str> = item["properties"]
            .as_object()
            .expect("the schema names an answer's properties")
            .keys()
            .map(String::as_str)
            .collect();
        let required: BTreeSet<&str> = item["required"]
            .as_array()
            .expect("and which of them are required")
            .iter()
            .filter_map(serde_json::Value::as_str)
            .collect();
        assert_eq!(named, fields);
        assert_eq!(required, fields);
        assert_eq!(item["additionalProperties"], false);
    }

    #[test]
    fn every_tool_is_named_once_and_says_what_it_does() {
        let all = tools();
        let names: BTreeSet<&str> = all.iter().map(|tool| tool.name).collect();
        assert_eq!(names.len(), all.len(), "two tools share a name");

        for tool in &all {
            assert!(
                tool.description.len() > 80,
                "`{}` is the surface an agent learns bpd from and its \
                 description is {} characters",
                tool.name,
                tool.description.len()
            );
        }
    }

    #[test]
    fn no_schema_accepts_an_argument_it_does_not_name() {
        // a misspelled argument that took its default silently is the failure
        // this closes: `deadline_ms` missed would be a call that never returns,
        // and `depth` missed would be a value read shallower than asked for
        for tool in tools() {
            assert_eq!(
                tool.schema["additionalProperties"],
                serde_json::Value::Bool(false),
                "`{}` accepts arguments it does not name",
                tool.name
            );
        }
    }

    #[test]
    fn every_tool_but_the_ones_that_make_or_list_a_session_requires_one() {
        // a tool that is about a program and could be called without naming
        // which would be answered from whatever this server holds — the state
        // carried by process identity that 2026-07-28 forbids, and the stop
        // number alone that a second session or a relaunch makes ambiguous
        for tool in tools() {
            let required = tool.schema["required"]
                .as_array()
                .expect("a schema names what it requires");
            let names_one = required.contains(&serde_json::json!("session"));
            let makes_or_lists = ["launch", "attach", "sessions"].contains(&tool.name);
            assert_eq!(
                names_one, !makes_or_lists,
                "`{}` requires a session: {names_one}",
                tool.name
            );
        }
    }

    #[test]
    fn every_control_tool_requires_a_deadline() {
        // a control tool without one is a call that hangs on a program which
        // does not stop, and hanging is what this whole interface is not
        for name in [
            "continue_",
            "wait",
            "pause",
            "step_over",
            "step_in",
            "step_out",
        ] {
            let tool = tools()
                .into_iter()
                .find(|tool| tool.name == name)
                .unwrap_or_else(|| panic!("`{name}` is not a tool"));
            let required = tool.schema["required"]
                .as_array()
                .expect("a schema names what it requires");
            assert!(
                required.contains(&serde_json::json!("deadline_ms")),
                "`{name}` blocks on the program and does not require a deadline"
            );
        }
    }
}
