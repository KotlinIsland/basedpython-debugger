//! which revision of MCP a request is in, and what that revision makes of it
//!
//! two eras, and bpd speaks both. **2026-07-28** has no handshake: every request
//! carries its revision and the client's capabilities in `_meta`, and is
//! accepted or refused on its own. **2025-06-18 and older** open with an
//! `initialize`, after which a request carries neither. most clients in use are
//! still in the second, so a server that spoke only the first would be one they
//! could not start
//!
//! a request that names its revision in `_meta` is in 2026-07-28 and is taken
//! entirely on its own: that revision forbids a request of its own from relying
//! on an earlier one. a request that names none is in a handshake revision only
//! once this server has answered an `initialize`, which is what a client of
//! those revisions opens with. before then it is a 2026-07-28 request missing
//! the `_meta` every one of them carries, and it is refused as one rather than
//! served under the terms of a handshake its client never made
//!
//! what differs between the two is the wrapping and not the answer. a tool
//! call means the same thing in both; 2026-07-28 adds `resultType`, the
//! server's identity and, on what a client may cache, how long for

use crate::skills;

/// the revision this server implements, and the one a request names in `_meta`
pub const PROTOCOL_VERSION: &str = "2026-07-28";

/// the revision an `initialize` that asks for none this server knows is
/// answered in
///
/// the newest of the handshake revisions, which is the client's cue to decide
/// whether it can go on
pub const LEGACY_VERSION: &str = "2025-06-18";

/// the handshake revisions, each answered in its own
///
/// nothing this server says differs between them
pub const LEGACY: [&str; 3] = [LEGACY_VERSION, "2025-03-26", "2024-11-05"];

/// the revisions a request may name in `_meta`, as `server/discover` and a
/// refused version list them
///
/// the handshake revisions are not in it. a client holding either answer picks
/// a revision from this list and, over stdio, must not fall back to an
/// `initialize`, so a handshake revision listed here would be one it is told to
/// speak and has no way to reach. they are reached the way they always were,
/// by a client that opens with `initialize` and never asks `server/discover`
pub const SUPPORTED: [&str; 1] = [PROTOCOL_VERSION];

/// the `_meta` key a 2026-07-28 request names its revision in
pub const VERSION_KEY: &str = "io.modelcontextprotocol/protocolVersion";

/// the `_meta` key a 2026-07-28 request declares the client's capabilities in
pub const CAPABILITIES_KEY: &str = "io.modelcontextprotocol/clientCapabilities";

/// the `_meta` key a 2026-07-28 request may identify the client in
pub const CLIENT_KEY: &str = "io.modelcontextprotocol/clientInfo";

/// the `_meta` key a 2026-07-28 request may ask for log messages in
pub const LOG_LEVEL_KEY: &str = "io.modelcontextprotocol/logLevel";

/// the `_meta` key a 2026-07-28 result identifies the server in
pub const SERVER_KEY: &str = "io.modelcontextprotocol/serverInfo";

/// the levels `logLevel` may name
const LOG_LEVELS: [&str; 8] = [
    "debug",
    "info",
    "notice",
    "warning",
    "error",
    "critical",
    "alert",
    "emergency",
];

/// the JSON-RPC code 2026-07-28 refuses a revision it does not speak with
pub const UNSUPPORTED_VERSION: i64 = -32022;

/// how long a client may keep what this server lists, in milliseconds
///
/// every list, and every page a `resources/read` answers, is compiled into the
/// binary: it cannot change while this process lives, and it is the same for
/// everyone, which is why every one of them is `public`. bounded all the same,
/// because a client may keep it past this process — and a bpd that has since
/// been rebuilt offers different tools. an hour is long enough to spare every
/// re-read in one piece of work and short enough that an upgrade is seen the
/// same day
pub const FRESH_MS: u64 = 3_600_000;

/// the era a request is in
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Era {
    /// 2026-07-28: no handshake, everything about the request in its `_meta`
    Stateless,
    /// a revision that opened with `initialize`
    Handshake,
}

impl Era {
    /// the methods this era has, as a refusal lists them
    pub const fn methods(self) -> &'static [&'static str] {
        match self {
            Self::Stateless => &[
                "server/discover",
                "tools/list",
                "tools/call",
                "resources/list",
                "resources/read",
                "prompts/list",
                "prompts/get",
                "skills/list",
                "skills/get",
            ],
            Self::Handshake => &[
                "initialize",
                "ping",
                "tools/list",
                "tools/call",
                "resources/list",
                "resources/read",
                "prompts/list",
                "prompts/get",
            ],
        }
    }

    /// the other era, for saying where a method of it is
    const fn other(self) -> Self {
        match self {
            Self::Stateless => Self::Handshake,
            Self::Handshake => Self::Stateless,
        }
    }

    /// what this era is called in a refusal
    const fn called(self) -> &'static str {
        match self {
            Self::Stateless => "2026-07-28",
            Self::Handshake => "2025-06-18, 2025-03-26 and 2024-11-05",
        }
    }

    /// the code for a uri nothing is served at
    ///
    /// 2026-07-28 moved it to invalid params. a handshake client still expects
    /// MCP's own, which is what tells it to stop asking rather than to fix the
    /// request
    pub const fn not_found(self) -> i64 {
        match self {
            Self::Stateless => crate::wire::code::INVALID_PARAMS,
            Self::Handshake => crate::wire::code::RESOURCE_NOT_FOUND,
        }
    }

    /// why `method` is not one this era answers
    pub fn no_such_method(self, method: &str) -> String {
        let offered = self.methods().join("`, `");
        let elsewhere = if self.other().methods().contains(&method) {
            format!(
                " `{method}` is a method of {}, which a request is in when it \
                 {}.",
                self.other().called(),
                match self.other() {
                    Self::Stateless => format!("names its revision in `_meta` as `{VERSION_KEY}`"),
                    Self::Handshake =>
                        "carries no revision in `_meta`, after an `initialize`".to_string(),
                }
            )
        } else {
            String::new()
        };
        format!(
            "bpd's MCP server does not implement `{method}` in {}.{elsewhere} in \
             it, bpd offers `{offered}`",
            self.called()
        )
    }
}

/// a request this server will not answer, as JSON-RPC carries one
#[derive(Debug, Clone, PartialEq)]
pub struct Refused {
    /// the JSON-RPC code
    pub code: i64,
    /// what to show
    pub reason: String,
    /// what the code says the refusal carries, for the codes that carry any
    pub data: Option<serde_json::Value>,
}

impl Refused {
    /// a refusal with nothing but a code and a reason
    pub fn new(code: i64, reason: impl Into<String>) -> Self {
        Self {
            code,
            reason: reason.into(),
            data: None,
        }
    }
}

/// the methods that exist only in 2026-07-28
///
/// a request for one with no revision in `_meta` is a 2026-07-28 request that
/// is missing what every one of them carries, rather than a handshake request
/// for a method that era does not have — and saying which is what lets the
/// client fix it
const STATELESS_ONLY: [&str; 3] = ["server/discover", "skills/list", "skills/get"];

/// which era a request is in, refusing one that is malformed in its own
///
/// a request that names a revision in `_meta` is in 2026-07-28 and has to be a
/// whole one: its capabilities are required, and what it may say about the
/// client and the log level has a shape. `clientInfo` and `logLevel` are
/// checked and then not acted on, and that is the revision's own rule rather
/// than an argument this server ignores: a client's identity is self reported
/// and MUST NOT change what a server does, and this server emits no log
/// messages at any level. the capabilities are checked and not consulted for
/// the same kind of reason — this server makes no request of a client and so
/// relies on no capability of one
///
/// `handshaken` is whether this server has answered an `initialize`. a request
/// naming no revision is a handshake one only after that, with the one
/// exception those revisions make themselves: a `ping` may be sent before the
/// handshake is done
///
/// a malformed `clientInfo` refuses the request rather than being dropped. it
/// is optional, and a client that sends none is served the same as any other;
/// one that sends something that is not an `Implementation` has broken the
/// request's schema, and a refusal naming the key is how it finds out, where
/// dropping it would leave a client that is wrong about its own requests never
/// hearing so. no well-formed identity is treated differently from another, so
/// the refusal is about the shape and not about who is asking
pub fn era_of(method: &str, params: &serde_json::Value, handshaken: bool) -> Result<Era, Refused> {
    let invalid = |reason: String| Refused::new(crate::wire::code::INVALID_PARAMS, reason);

    let meta = match params.get("_meta") {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::Object(meta)) => Some(meta),
        Some(other) => {
            return Err(invalid(format!(
                "`_meta` is an object, and this request's is {other}"
            )));
        }
    };
    let Some(version) = meta.and_then(|meta| meta.get(VERSION_KEY)) else {
        if STATELESS_ONLY.contains(&method) {
            return Err(invalid(format!(
                "`{method}` is a 2026-07-28 request, and every one of those \
                 names its revision in `_meta` as `{VERSION_KEY}` and declares \
                 the client's capabilities as `{CAPABILITIES_KEY}`"
            )));
        }
        if handshaken || method == "initialize" || method == "ping" {
            return Ok(Era::Handshake);
        }
        return Err(invalid(format!(
            "`{method}` names no revision, and no `initialize` has been answered \
             here. a 2026-07-28 request names its revision in `_meta` as \
             `{VERSION_KEY}` and declares the client's capabilities as \
             `{CAPABILITIES_KEY}`; a client of an older revision opens with \
             `initialize`"
        )));
    };
    let meta = meta.expect("a revision was read out of the `_meta` it is in");

    let version = version.as_str().ok_or_else(|| {
        invalid(format!(
            "`{VERSION_KEY}` names a revision as a string, and this request's is {version}"
        ))
    })?;
    if version != PROTOCOL_VERSION {
        return Err(Refused {
            code: UNSUPPORTED_VERSION,
            reason: if LEGACY.contains(&version) {
                format!(
                    "bpd speaks {version}, and that revision is reached by \
                     opening with an `initialize` that names it — it is not \
                     named in `_meta`. the one named in `_meta` is \
                     {PROTOCOL_VERSION}"
                )
            } else {
                format!(
                    "bpd does not speak {version}. it speaks {PROTOCOL_VERSION} \
                     per request, and {} after an `initialize`",
                    LEGACY.join(", ")
                )
            },
            data: Some(serde_json::json!({ "supported": SUPPORTED, "requested": version })),
        });
    }

    match meta.get(CAPABILITIES_KEY) {
        Some(serde_json::Value::Object(_)) => {}
        Some(other) => {
            return Err(invalid(format!(
                "`{CAPABILITIES_KEY}` is an object — `{{}}` when the client has \
                 none — and this request's is {other}"
            )));
        }
        None => {
            return Err(invalid(format!(
                "a 2026-07-28 request declares the client's capabilities in \
                 `_meta` as `{CAPABILITIES_KEY}`, `{{}}` when it has none, and \
                 this one does not"
            )));
        }
    }

    if let Some(client) = meta.get(CLIENT_KEY) {
        let named = client.get("name").is_some_and(serde_json::Value::is_string)
            && client
                .get("version")
                .is_some_and(serde_json::Value::is_string);
        if !named {
            return Err(invalid(format!(
                "`{CLIENT_KEY}` is an object with a string `name` and a string \
                 `version`, and this request's is {client}"
            )));
        }
    }

    if let Some(level) = meta.get(LOG_LEVEL_KEY)
        && !level
            .as_str()
            .is_some_and(|level| LOG_LEVELS.contains(&level))
    {
        return Err(invalid(format!(
            "`{LOG_LEVEL_KEY}` is one of {LOG_LEVELS:?}, and this request's is {level}"
        )));
    }

    Ok(Era::Stateless)
}

/// who this server is, as both eras carry it
pub fn server_info() -> serde_json::Value {
    serde_json::json!({
        "name": "bpd",
        "title": "bpd — a debugger for python",
        "version": env!("CARGO_PKG_VERSION"),
    })
}

/// what this server can do, as both eras declare it
///
/// resources are pulled at the host's discretion and prompts are invoked by the
/// user, so neither is a surface an agent can be relied on to see. they carry
/// the deeper model and the canonical investigations, and nothing that is only
/// said there — an agent that never receives one still has the tool schemas and
/// the errors, which is where the semantics live
///
/// the skills extension is declared only in 2026-07-28: it is defined on that
/// revision, and the capabilities of an older one have no field to declare it in
pub fn capabilities(era: Era) -> serde_json::Value {
    let mut declared = serde_json::json!({
        "tools": { "listChanged": false },
        "resources": { "subscribe": false, "listChanged": false },
        "prompts": { "listChanged": false },
    });
    if era == Era::Stateless {
        // no `directoryRead`: the skill is one file, and every file of it is
        // already in its manifest
        declared["extensions"] = serde_json::json!({ (skills::EXTENSION): {} });
    }
    declared
}

/// whether a client may keep a result
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cached {
    /// it may, for [`FRESH_MS`], and across users: it is compiled into bpd
    Public,
    /// it is the answer to something that was done, and is not a list or a page
    Not,
}

/// wrap a result the way the era wants it
///
/// a handshake result is left exactly as it was, because those revisions are
/// answered in their own. a 2026-07-28 one says it is complete, says who
/// answered it, and — where the revision requires it — how long it may be kept
pub fn finish(era: Era, mut result: serde_json::Value, cached: Cached) -> serde_json::Value {
    if era == Era::Handshake {
        return result;
    }
    let Some(object) = result.as_object_mut() else {
        unreachable!("every result is an object, and one was {result}")
    };
    object.insert("resultType".to_string(), "complete".into());
    object.insert(
        "_meta".to_string(),
        serde_json::json!({ (SERVER_KEY): server_info() }),
    );
    if cached == Cached::Public {
        object.insert("ttlMs".to_string(), FRESH_MS.into());
        object.insert("cacheScope".to_string(), "public".into());
    }
    result
}

/// refuse a cursor on a list this server never pages
///
/// bpd hands none out, so any cursor is one it did not mint. answering the
/// first page anyway would be a parameter accepted and ignored, and a client
/// walking pages would read the same page twice
pub fn no_cursor(method: &str, params: &serde_json::Value) -> Result<(), Refused> {
    match params.get("cursor") {
        None | Some(serde_json::Value::Null) => Ok(()),
        Some(cursor) => Err(Refused::new(
            crate::wire::code::INVALID_PARAMS,
            format!(
                "`{method}` was given the cursor {cursor}, and bpd hands out \
                 none: every list it has is one page, with no `nextCursor`"
            ),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stateless(meta: &serde_json::Value) -> serde_json::Value {
        serde_json::json!({ "_meta": meta })
    }

    #[test]
    fn a_request_naming_its_revision_is_stateless_and_one_naming_none_is_not() {
        let named = stateless(&serde_json::json!({
            (VERSION_KEY): PROTOCOL_VERSION,
            (CAPABILITIES_KEY): {},
        }));
        for handshaken in [false, true] {
            assert_eq!(era_of("tools/list", &named, handshaken), Ok(Era::Stateless));
        }
        assert_eq!(
            era_of("tools/list", &serde_json::json!({}), true),
            Ok(Era::Handshake)
        );
        assert_eq!(
            era_of("tools/list", &serde_json::Value::Null, true),
            Ok(Era::Handshake)
        );
    }

    #[test]
    fn a_request_naming_no_revision_before_any_initialize_is_refused() {
        for params in [serde_json::json!({}), serde_json::Value::Null] {
            let refused = era_of("tools/list", &params, false)
                .expect_err("no handshake has been made and no revision is named");
            assert_eq!(refused.code, crate::wire::code::INVALID_PARAMS);
            assert!(refused.reason.contains(VERSION_KEY), "{}", refused.reason);
            assert!(
                refused.reason.contains("`initialize`"),
                "{}",
                refused.reason
            );
        }
        // what opens a handshake, and the one request those revisions allow
        // before it, are still taken in it
        for method in ["initialize", "ping"] {
            assert_eq!(
                era_of(method, &serde_json::json!({}), false),
                Ok(Era::Handshake)
            );
        }
    }

    #[test]
    fn a_revision_bpd_does_not_speak_per_request_is_refused_with_the_list() {
        for requested in ["1900-01-01", LEGACY_VERSION] {
            let refused = era_of(
                "tools/list",
                &stateless(
                    &serde_json::json!({ (VERSION_KEY): requested, (CAPABILITIES_KEY): {} }),
                ),
                true,
            )
            .expect_err("a revision this server does not speak in `_meta`");
            assert_eq!(refused.code, UNSUPPORTED_VERSION);
            // only what may be named in `_meta`: a client holding this list
            // must not fall back to `initialize`
            assert_eq!(
                refused.data,
                Some(
                    serde_json::json!({ "supported": [PROTOCOL_VERSION], "requested": requested })
                )
            );
        }
    }

    #[test]
    fn a_stateless_request_missing_what_every_one_carries_is_refused_by_key() {
        for (method, params, expected) in [
            (
                "tools/list",
                stateless(&serde_json::json!({ (VERSION_KEY): PROTOCOL_VERSION })),
                CAPABILITIES_KEY,
            ),
            (
                "tools/list",
                stateless(
                    &serde_json::json!({ (VERSION_KEY): PROTOCOL_VERSION, (CAPABILITIES_KEY): [] }),
                ),
                CAPABILITIES_KEY,
            ),
            ("server/discover", serde_json::json!({}), VERSION_KEY),
            ("skills/list", serde_json::json!({}), VERSION_KEY),
            (
                "tools/list",
                stateless(&serde_json::json!({
                    (VERSION_KEY): PROTOCOL_VERSION, (CAPABILITIES_KEY): {}, (CLIENT_KEY): { "name": "x" },
                })),
                CLIENT_KEY,
            ),
            (
                "tools/list",
                stateless(&serde_json::json!({
                    (VERSION_KEY): PROTOCOL_VERSION, (CAPABILITIES_KEY): {}, (LOG_LEVEL_KEY): "loud",
                })),
                LOG_LEVEL_KEY,
            ),
            ("tools/list", serde_json::json!({ "_meta": 1 }), "`_meta`"),
        ] {
            let refused = era_of(method, &params, true).expect_err("the request is malformed");
            assert_eq!(refused.code, crate::wire::code::INVALID_PARAMS, "{params}");
            assert!(
                refused.reason.contains(expected),
                "{params} was refused as {}",
                refused.reason
            );
        }
    }

    #[test]
    fn a_handshake_result_is_left_as_it_was_and_a_stateless_one_is_complete() {
        let result = serde_json::json!({ "tools": [] });
        assert_eq!(
            finish(Era::Handshake, result.clone(), Cached::Public),
            result
        );

        let finished = finish(Era::Stateless, result, Cached::Public);
        assert_eq!(finished["resultType"], "complete");
        assert_eq!(finished["ttlMs"], FRESH_MS);
        assert_eq!(finished["cacheScope"], "public");
        assert_eq!(finished["_meta"][SERVER_KEY]["name"], "bpd");

        let done = finish(
            Era::Stateless,
            serde_json::json!({ "content": [] }),
            Cached::Not,
        );
        assert!(
            done.get("ttlMs").is_none(),
            "a tool call is not cacheable: {done}"
        );
    }

    #[test]
    fn a_method_of_the_other_era_is_refused_naming_where_it_is() {
        let ping = Era::Stateless.no_such_method("ping");
        assert!(ping.contains("2025-06-18"), "said {ping}");
        let discover = Era::Handshake.no_such_method("server/discover");
        assert!(discover.contains(VERSION_KEY), "said {discover}");
    }
}
