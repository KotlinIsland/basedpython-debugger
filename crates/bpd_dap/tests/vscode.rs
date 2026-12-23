//! the vs code extension contributes exactly what the adapter reads
//!
//! `editors/vscode/` is a registration and nothing else: vs code resolves a
//! launch configuration's `type` through an extension, so without one no vs
//! code user can name `bpd` at all. what it declares is a json schema for a
//! `launch.json` entry, and what the adapter reads is
//! [`bpd_dap::Configuration`] — two descriptions of one thing, in two languages,
//! in two files
//!
//! this is the seam where they drift. an attribute in the schema that the
//! adapter does not read is a setting a user can write, see completed, and
//! never get — the placeholder ban in a `package.json`. an attribute the
//! adapter reads and the schema omits is a capability nobody can find
//!
//! **the field lists are asked of serde rather than written down here.** a
//! `Deserialize` implementation hands its field list to the deserializer, so a
//! struct that gains a field gains an entry in this test without anyone
//! remembering to add one — which is the whole point of it
//!
//! what this **cannot** check is that the extension loads, that vs code accepts
//! the manifest, or that the javascript runs, because none of those is
//! reachable from a rust test runner. what checks those is `editors/vscode/test/`,
//! which downloads a real vs code and starts a real session through the
//! extension — a different suite, run by a different job, and the one that
//! answers whether any of this works at all

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use bpd_core::Detail;
use bpd_dap::Configuration;

mod fields;
use fields::fields_of;

/// the extension's directory, from this crate
fn extension() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../editors/vscode")
}

/// a file of the extension, read whole
fn source(name: &str) -> String {
    let file = extension().join(name);
    std::fs::read_to_string(&file)
        .unwrap_or_else(|error| panic!("{} is part of the extension: {error}", file.display()))
}

/// the extension's manifest
fn manifest() -> serde_json::Value {
    serde_json::from_str(&source("package.json")).expect("the manifest is json")
}

/// the one `debuggers` entry, which is the whole of the registration
fn debugger() -> serde_json::Value {
    let manifest = manifest();
    let debuggers = manifest["contributes"]["debuggers"]
        .as_array()
        .expect("the extension contributes a debugger")
        .clone();
    assert_eq!(
        debuggers.len(),
        1,
        "one adapter, so one entry. a second would be a second type nothing implements"
    );
    debuggers
        .into_iter()
        .next()
        .expect("the length was just asserted")
}

/// the schema for a `launch` configuration
fn launch() -> serde_json::Value {
    debugger()["configurationAttributes"]["launch"].clone()
}

/// the properties of a json schema object
fn properties(schema: &serde_json::Value) -> &serde_json::Map<String, serde_json::Value> {
    schema["properties"]
        .as_object()
        .expect("a schema object declares properties")
}

/// the names of those properties
fn declared(schema: &serde_json::Value) -> BTreeSet<String> {
    properties(schema).keys().cloned().collect()
}

/// a `u32` attribute: the bounds are the rust type's, the default the adapter's
fn whole(schema: &serde_json::Value, default: u32) {
    assert_eq!(schema["type"], "integer");
    assert_eq!(schema["minimum"], 0);
    assert_eq!(schema["maximum"], serde_json::json!(u32::MAX));
    assert_eq!(schema["default"], serde_json::json!(default));
}

/// a `bool` attribute
fn flag(schema: &serde_json::Value, default: bool) {
    assert_eq!(schema["type"], "boolean");
    assert_eq!(schema["default"], serde_json::json!(default));
}

#[test]
fn the_extension_contributes_exactly_the_attributes_the_adapter_reads() {
    // `noDebug` is the one field the adapter reads that is deliberately not
    // contributed, and the reason is the same one that keeps a capability out
    // of `initialize`: bpd has no path that launches a program without its
    // agent, so the setting cannot be honoured. vs code sends it itself for
    // "run without debugging" — it is not something a `launch.json` is meant to
    // hold — and the adapter refuses it by name with what to do instead
    //
    // `understands` is the other, and for a different reason: it is a client
    // saying which of bpd's own events it reads as data, which is a fact about
    // the client and not a setting a person has. this extension reads none of
    // them, and a `launch.json` that named one would switch off the console
    // narration of something nothing is then listening to
    let justified: BTreeSet<String> = [String::from("noDebug"), String::from("understands")].into();

    let read = fields_of::<Configuration>();
    assert!(
        read.is_superset(&justified),
        "`noDebug` and `understands` are excused here because the adapter reads them. \
         it no longer reads {:?}, so the excuse is stale",
        &justified - &read,
    );

    assert_eq!(&read - &justified, declared(&launch()));
}

#[test]
fn every_contributed_attribute_declares_the_type_and_the_default_the_adapter_uses() {
    // the adapter's defaults are whatever a configuration naming only the
    // program comes out as. a declared default that disagreed would be a value
    // vs code writes into a `launch.json` and bpd never uses
    let adapter: Configuration = serde_json::from_str(r#"{"program": "a.py"}"#)
        .expect("a program is the whole of a valid configuration");

    let launch = launch();
    assert_eq!(
        launch["required"],
        serde_json::json!(["program"]),
        "everything but the program parsed above without being given, so \
         everything but the program is optional"
    );

    for (name, schema) in properties(&launch) {
        match name.as_str() {
            "program" => {
                assert_eq!(schema["type"], "string");
                assert!(
                    schema["default"].is_null(),
                    "`program` is required, so a default is a value nothing ever uses"
                );
            }
            "args" => {
                assert_eq!(schema["type"], "array");
                assert_eq!(schema["items"]["type"], "string");
                assert_eq!(schema["default"], serde_json::json!(adapter.args));
            }
            "python" => {
                assert_eq!(schema["type"], "string");
                assert_eq!(schema["default"], serde_json::json!(adapter.python));
            }
            // the one attribute that is a choice of three rather than a value.
            // the words are the adapter's own — they are what serde reads — and
            // a schema that offered a fourth would be completing a spelling the
            // adapter refuses
            "console" => {
                assert_eq!(schema["type"], "string");
                assert_eq!(
                    schema["enum"],
                    serde_json::json!([
                        "internalConsole",
                        "integratedTerminal",
                        "externalTerminal"
                    ])
                );
                assert_eq!(
                    schema["default"],
                    serde_json::to_value(adapter.console).expect("a console is one of three words")
                );
            }
            "stopOnEntry" => flag(schema, adapter.stop_on_entry),
            "launcher" => flag(schema, adapter.launcher),
            "justMyCode" => flag(schema, adapter.just_my_code),
            "inheritStdin" => flag(schema, adapter.inherit_stdin),
            "stopTheWorld" => flag(schema, adapter.stop_the_world),
            "debugChildren" => flag(schema, adapter.debug_children),
            "watchRecompositions" => flag(schema, adapter.watch_recompositions),
            "threadSettleMs" => whole(schema, adapter.thread_settle_ms),
            "suspendPolicies" => suspend_policies(schema),
            "attributeBreakpoints" => attribute_breakpoints(schema),
            "exceptionClasses" => exception_classes(schema),
            "catchpoints" => catchpoints(schema),
            "variables" => {
                assert_eq!(schema["type"], "object");
                assert!(
                    schema["default"].is_null(),
                    "each bound carries its own default, so a default for the whole \
                     object is a second place for them to disagree"
                );
            }
            // no catch-all that passes: an attribute vs code offers and the
            // adapter does not read is the thing this test exists to stop
            other => panic!(
                "the extension contributes `{other}`, which `bpd_dap::Configuration` \
                 does not read. a user would write it, see it completed, and never get it"
            ),
        }
    }
}

/// a list of suspend policies, each exactly the fields the adapter reads of one,
/// and the words of a suspend the core's own
fn suspend_policies(schema: &serde_json::Value) {
    assert_eq!(schema["type"], "array");
    assert!(schema["default"].is_null(), "absent is no policies");
    let policy = &schema["items"];
    assert_eq!(policy["additionalProperties"], false);
    assert_eq!(declared(policy), fields_of::<bpd_dap::SuspendPolicy>());
    let words: Vec<bpd_core::Suspend> =
        serde_json::from_value(policy["properties"]["suspend"]["enum"].clone())
            .expect("every word offered is one the core reads");
    assert_eq!(
        words,
        [
            bpd_core::Suspend::All,
            bpd_core::Suspend::Thread,
            bpd_core::Suspend::None
        ]
    );
    let line = &policy["properties"]["line"];
    assert_eq!(line["type"], "integer");
    assert_eq!(line["maximum"], serde_json::json!(u32::MAX));
}

/// a list of attribute breakpoints, each exactly the fields the adapter reads of
/// one, and the words of an access the core's own
fn attribute_breakpoints(schema: &serde_json::Value) {
    assert_eq!(schema["type"], "array");
    assert!(schema["default"].is_null(), "absent is none");
    let breakpoint = &schema["items"];
    assert_eq!(breakpoint["additionalProperties"], false);
    assert_eq!(
        declared(breakpoint),
        fields_of::<bpd_dap::AttributeBreakpoint>()
    );
    let words: Vec<bpd_core::WatchAccess> =
        serde_json::from_value(breakpoint["properties"]["access"]["enum"].clone())
            .expect("every word offered is one the core reads");
    assert_eq!(
        words,
        [
            bpd_core::WatchAccess::Read,
            bpd_core::WatchAccess::Write,
            bpd_core::WatchAccess::ReadWrite
        ]
    );
}

/// a list of exception rules, each exactly the fields the core reads of one,
/// all of them required because none of them has a default there
fn exception_classes(schema: &serde_json::Value) {
    assert_eq!(schema["type"], "array");
    assert!(
        schema["default"].is_null(),
        "absent is no rules, and a declared empty list would be a second \
         way of saying it"
    );
    let rule = &schema["items"];
    assert_eq!(rule["additionalProperties"], false);
    assert_eq!(
        declared(rule),
        fields_of::<bpd_core::ExceptionClass>(),
        "a rule is offered exactly as the core reads one"
    );
    let required: BTreeSet<String> = rule["required"]
        .as_array()
        .expect("a rule says which fields it needs")
        .iter()
        .map(|field| field.as_str().expect("a field name").to_string())
        .collect();
    assert_eq!(required, fields_of::<bpd_core::ExceptionClass>());
}

/// a list of catchpoints, each exactly the fields the core reads of one, with
/// the words of a hit condition and a suspend the core's own
fn catchpoints(schema: &serde_json::Value) {
    assert_eq!(schema["type"], "array");
    assert!(schema["default"].is_null(), "absent is no catchpoints");
    let catchpoint = &schema["items"];
    assert_eq!(catchpoint["additionalProperties"], false);
    assert_eq!(
        declared(catchpoint),
        fields_of::<bpd_core::Catchpoint>(),
        "a catchpoint is offered exactly as the core reads one"
    );
    // the two without a `#[serde(default)]`, read back from the core: a
    // catchpoint parsed from these alone is one the adapter takes
    assert_eq!(catchpoint["required"], serde_json::json!(["id", "event"]));
    let least: bpd_core::Catchpoint =
        serde_json::from_value(serde_json::json!({ "id": 1, "event": "open" }))
            .expect("a catchpoint needs only its id and its event");
    assert_eq!(least, bpd_core::Catchpoint::on(1, "open"));

    let properties = &catchpoint["properties"];
    let suspends: Vec<bpd_core::Suspend> =
        serde_json::from_value(properties["suspend"]["enum"].clone())
            .expect("every suspend offered is one the core reads");
    assert_eq!(
        suspends,
        [
            bpd_core::Suspend::All,
            bpd_core::Suspend::Thread,
            bpd_core::Suspend::None
        ]
    );
    let id = &properties["id"];
    assert_eq!(id["type"], "integer");
    assert_eq!(id["maximum"], serde_json::json!(u32::MAX));

    let hits = &properties["hits"];
    assert_eq!(hits["additionalProperties"], false);
    let count = std::num::NonZeroU32::MIN;
    let offered: Vec<serde_json::Value> = hits["properties"]["hits"]["enum"]
        .as_array()
        .expect("the kinds of hit condition are listed")
        .clone();
    let read: Vec<serde_json::Value> = [
        bpd_core::HitCondition::Exactly { count },
        bpd_core::HitCondition::AtLeast { count },
        bpd_core::HitCondition::Every { count },
    ]
    .iter()
    .map(|condition| {
        let written = serde_json::to_value(condition).expect("a hit condition is json");
        assert_eq!(
            declared(hits),
            written
                .as_object()
                .expect("a hit condition is an object")
                .keys()
                .cloned()
                .collect(),
            "a hit condition is offered exactly as the core writes one"
        );
        written["hits"].clone()
    })
    .collect();
    assert_eq!(offered, read);
    assert_eq!(hits["properties"]["count"]["minimum"], 1);
    assert_eq!(
        hits["properties"]["count"]["maximum"],
        serde_json::json!(u32::MAX)
    );
}

#[test]
fn the_bounds_on_a_value_are_contributed_exactly_as_the_core_reads_them() {
    let variables = launch()["properties"]["variables"].clone();

    // `Detail` is deserialised with `deny_unknown_fields`, because a client's
    // spelling of one of these is the only way to raise a bound the answer told
    // it to raise. the schema says the same thing, so vs code says it first
    assert_eq!(variables["additionalProperties"], false);
    assert_eq!(declared(&variables), fields_of::<Detail>());

    let adapter = Detail::default();
    for (name, schema) in properties(&variables) {
        match name.as_str() {
            "depth" => whole(schema, adapter.depth),
            "children" => whole(schema, adapter.children),
            "text" => whole(schema, adapter.text),
            "budget" => whole(schema, adapter.budget),
            "attributes" => flag(schema, adapter.attributes),
            "repr" => flag(schema, adapter.repr),
            other => panic!("the extension contributes a bound `{other}` that `Detail` has not"),
        }
    }
}

#[test]
fn the_extension_offers_no_request_the_adapter_does_not_implement() {
    // attaching is PEP 768, needs cpython 3.14, and is not built —
    // `bpd_dap` refuses an `attach` request by name. a schema that completed
    // `"request": "attach"` would be the same placeholder as an advertised
    // capability with nothing behind it: the user gets the affordance, and the
    // refusal at the moment they need it
    let debugger = debugger();
    let requests: Vec<&String> = debugger["configurationAttributes"]
        .as_object()
        .expect("the debugger declares the requests it takes")
        .keys()
        .collect();
    assert_eq!(requests, ["launch"]);
}

#[test]
fn every_snippet_writes_a_configuration_the_adapter_would_accept() {
    let debugger = debugger();
    let contributed = declared(&launch());
    // vs code's own keys. every configuration carries them and no adapter reads
    // them out of the launch request
    let editors: BTreeSet<String> = ["name", "type", "request"]
        .into_iter()
        .map(String::from)
        .collect();

    let mut bodies: Vec<serde_json::Value> = debugger["configurationSnippets"]
        .as_array()
        .expect("the extension contributes snippets, which is what completion offers")
        .iter()
        .map(|snippet| snippet["body"].clone())
        .collect();
    bodies.extend(
        debugger["initialConfigurations"]
            .as_array()
            .expect("the extension contributes what a new launch.json starts as")
            .iter()
            .cloned(),
    );
    assert!(!bodies.is_empty(), "nothing was checked");

    for body in bodies {
        assert_eq!(body["type"], debugger["type"]);
        assert_eq!(body["request"], "launch");
        for key in body
            .as_object()
            .expect("a configuration is an object")
            .keys()
        {
            assert!(
                contributed.contains(key) || editors.contains(key),
                "a snippet writes `{key}` into a launch.json, and it is neither \
                 vs code's own nor an attribute bpd reads"
            );
        }
    }
}

#[test]
fn breakpoints_are_contributed_for_every_language_the_debugger_claims() {
    // without this a user cannot set a breakpoint in the editor at all, and a
    // debugger nobody can put a breakpoint in is a registration that does not
    // work
    let manifest = manifest();
    let allowed: BTreeSet<&str> = manifest["contributes"]["breakpoints"]
        .as_array()
        .expect("the extension says where a breakpoint may be set")
        .iter()
        .map(|entry| {
            entry["language"]
                .as_str()
                .expect("a breakpoint contribution names a language")
        })
        .collect();

    for language in debugger()["languages"]
        .as_array()
        .expect("the debugger names the languages it debugs")
    {
        let language = language.as_str().expect("a language is a name");
        assert!(
            allowed.contains(language),
            "the debugger claims `{language}` and no breakpoint may be set in it"
        );
    }
}

#[test]
fn the_manifest_and_the_javascript_agree_on_what_they_register() {
    // a text check, and it is worth saying what it can and cannot do: it proves
    // the two files spell the same type and the same setting, which is the
    // drift that silently produces an extension that loads and never activates.
    // it proves nothing about what the javascript then does, which is not
    // something this test runner can run
    let manifest = manifest();
    let source = source("extension.js");

    let entry = manifest["main"]
        .as_str()
        .expect("the extension has an entry");
    assert_eq!(entry, "./extension.js", "the entry point read above");

    let kind = debugger()["type"]
        .as_str()
        .expect("the debugger has a type")
        .to_owned();
    assert!(
        manifest["activationEvents"]
            .as_array()
            .expect("the extension says when it is needed")
            .contains(&serde_json::json!(format!("onDebugResolve:{kind}"))),
        "nothing activates the extension when a `{kind}` session starts, so the \
         factory that names the executable is never registered"
    );
    assert!(
        source.contains(&format!("registerDebugAdapterDescriptorFactory(\"{kind}\"")),
        "the manifest contributes `{kind}` and the extension registers a factory \
         for something else"
    );

    // the adapter is the `bpd` binary itself, run as `bpd dap`
    assert!(
        source.contains("[\"dap\"]"),
        "the adapter is not started as `bpd dap`"
    );

    let settings: Vec<&String> = manifest["contributes"]["configuration"]["properties"]
        .as_object()
        .expect("the extension declares its settings")
        .keys()
        .collect();
    assert_eq!(
        settings,
        ["bpd.executable"],
        "a setting declared and never read is a config option that is parsed and ignored"
    );
    assert!(source.contains("\"bpd.executable\""));
    assert!(source.contains("getConfiguration(\"bpd\""));
    assert!(source.contains(".get(\"executable\")"));
}
