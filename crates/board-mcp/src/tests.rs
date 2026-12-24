//! Committed contract tests (AGENTS.md test policy, category 1: the wire).
//!
//! The `tools/list` and error-mapping goldens pin the MCP surface ADR 0002
//! freezes: a changed snapshot is a protocol change and is reviewed as one.

use std::collections::BTreeMap;

use board_protocol::rpc::METHOD_NAMES;
use board_protocol::{ApiError, ErrorCode, Manifest};
use serde_json::{Value, json};

use crate::result;
use crate::tools::{self, Kind, NEVER_EXPOSED, NOT_YET_EXPOSED};
use crate::toolset::{Toolset, Toolsets};

/// A `board_inbox_read` reply that is not a read result is an error, not an
/// empty list; a reply that decodes, also with no messages, is unchanged.
#[test]
fn an_inbox_read_reply_of_the_wrong_type_is_an_error() {
    let wrong = json!({ "messages": 5, "cursor": "x", "replayed": false });
    let error = result::read_messages(wrong, None).unwrap_err();
    assert_eq!(&*error.message, "invalid result for method `read_messages`");
    let reply = board_protocol::ReadMessagesResult {
        messages: Vec::new(),
        cursor: board_core::Cursor::start(board_core::StoreId::new()),
        inbox_cursor: None,
        replayed: false,
    };
    let reply = serde_json::to_value(reply).unwrap();
    let shown = result::read_messages(reply.clone(), None).unwrap();
    assert_eq!(shown.structured_content, Some(reply));
}

#[test]
fn every_method_is_one_tool_or_never_exposed() {
    let mut placed: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for spec in tools::all() {
        let method = match spec.kind {
            Kind::Rpc { method, .. } => method,
            Kind::AgentUpdate => "update_agent",
            Kind::InboxWait | Kind::TaskWait => continue,
        };
        placed.entry(method).or_default().push(spec.name);
    }
    for method in NEVER_EXPOSED {
        placed.entry(method).or_default().push("<never exposed>");
    }
    for method in NOT_YET_EXPOSED {
        placed.entry(method).or_default().push("<not yet exposed>");
    }
    for method in METHOD_NAMES {
        let places = placed.remove(method).unwrap_or_default();
        assert_eq!(
            places.len(),
            1,
            "`{method}` must be a tool, never exposed or not yet exposed, exactly once (ADR 0002), found {places:?}"
        );
    }
    assert!(placed.is_empty(), "tools name unknown methods: {placed:?}");
}

#[test]
fn tool_names_follow_the_naming_rule() {
    let mut seen = std::collections::BTreeSet::new();
    for spec in tools::all() {
        assert!(spec.name.len() <= 64, "{} is too long", spec.name);
        assert!(
            spec.name.starts_with("board_")
                && spec
                    .name
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_'),
            "{} breaks `board_<area>_<verb>`",
            spec.name
        );
        assert!(seen.insert(spec.name), "{} is listed twice", spec.name);
    }
}

#[test]
fn the_default_toolset_is_core_and_toolsets_parse() {
    assert_eq!(Toolsets::default(), Toolsets::CORE);
    assert_eq!("".parse::<Toolsets>().unwrap(), Toolsets::CORE);
    assert_eq!("all".parse::<Toolsets>().unwrap(), Toolsets::ALL);
    let some: Toolsets = "core, board_admin".parse().unwrap();
    assert!(some.contains(Toolset::Core) && some.contains(Toolset::BoardAdmin));
    assert!(!some.contains(Toolset::Items));
    assert!("core,admin".parse::<Toolsets>().is_err());
}

#[test]
fn a_tool_is_listed_only_when_the_manifest_lists_its_method() {
    let mut manifest = Manifest::current();
    assert!(tools::tool_names(Toolsets::ALL, &manifest).contains(&"board_item_find"));
    manifest.methods.retain(|method| method != "find_items");
    assert!(!tools::tool_names(Toolsets::ALL, &manifest).contains(&"board_item_find"));
    assert!(tools::tool_names(Toolsets::ALL, &manifest).contains(&"board_task_claim_next_owned"));
    manifest
        .methods
        .retain(|method| method != "claim_next_owned_task");
    let names = tools::tool_names(Toolsets::ALL, &manifest);
    assert!(!names.contains(&"board_task_claim_next_owned"));
    assert!(names.contains(&"board_task_claim_next"));
    manifest
        .methods
        .retain(|method| method != "claim_next_task");
    let names = tools::tool_names(Toolsets::ALL, &manifest);
    assert!(!names.contains(&"board_task_claim_next"));
    assert!(names.contains(&"board_item_claim"));
}

/// The full `tools/list` for every toolset against the current manifest:
/// names, toolsets, schemas and annotations.
#[test]
fn tools_list_golden() {
    let manifest = Manifest::current();
    let listed: Vec<Value> = tools::listed(Toolsets::ALL, &manifest)
        .map(|spec| {
            let mut tool = serde_json::to_value(spec.tool_for(&manifest)).unwrap();
            tool.as_object_mut()
                .unwrap()
                .insert("x-toolset".to_owned(), json!(spec.toolset.name()));
            tool
        })
        .collect();
    insta::assert_json_snapshot!("tools_list", listed);
    insta::assert_json_snapshot!(
        "default_tool_names",
        tools::tool_names(Toolsets::default(), &manifest)
    );
}

/// One case per daemon `ErrorCode`: a tool execution error, or the JSON-RPC
/// error for faults a model cannot act on. With and without unread mail.
#[test]
fn error_mapping_golden() {
    let codes = [
        ErrorCode::InvalidRequest,
        ErrorCode::Unauthorized,
        ErrorCode::Forbidden,
        ErrorCode::NotFound,
        ErrorCode::Conflict,
        ErrorCode::SnapshotRequired,
        ErrorCode::Unsupported,
        ErrorCode::Unavailable,
        ErrorCode::RateLimited,
        ErrorCode::Timeout,
        ErrorCode::Internal,
        ErrorCode::Unknown,
    ];
    let mut cases = BTreeMap::new();
    for code in codes {
        let error = if code == ErrorCode::Conflict {
            ApiError::with_details(
                code,
                "item version is 3, not 2",
                Some(json!({ "reason": "version_mismatch", "current_version": 3 })),
                false,
            )
        } else {
            ApiError::new(code, "example message")
        };
        let mapped = match result::from_error(error, None) {
            Ok(result) => json!({ "tool_result": result }),
            Err(error) => json!({ "jsonrpc_error": error }),
        };
        let name = serde_json::to_value(code)
            .unwrap()
            .as_str()
            .unwrap()
            .to_owned();
        cases.insert(name, mapped);
    }
    // The query budget stop stays typed and retryable for the client:
    // board_item_query's two stops.
    for error in [
        ApiError::query_budget("the query used its time budget"),
        ApiError::query_busy("the query waited for capacity until its deadline"),
    ] {
        let name = format!(
            "unavailable_{}",
            error
                .details
                .as_ref()
                .and_then(|d| d["reason"].as_str())
                .unwrap_or("")
        );
        cases.insert(
            name,
            json!({ "tool_result": result::from_error(error, None).unwrap() }),
        );
    }
    cases.insert(
        "unsupported_store_gap".to_owned(),
        json!({ "tool_result": result::from_error(ApiError::store_unsupported("wiki pages"), None).unwrap() }),
    );
    cases.insert(
        "not_found_with_unread".to_owned(),
        json!({ "tool_result": result::from_error(ApiError::new(ErrorCode::NotFound, "no such item"), Some(2)).unwrap() }),
    );
    cases.insert(
        "unavailable_outcome_unknown".to_owned(),
        json!({ "tool_result": result::from_error(result::unknown_outcome("add_comment"), None).unwrap() }),
    );
    cases.insert(
        "success_with_unread".to_owned(),
        json!({ "tool_result": result::success(json!({"replayed": false}), Some(1)) }),
    );
    insta::assert_json_snapshot!("error_mapping", cases);
}

/// Every object schema that declares `properties` is closed, as `check`
/// enforces, and free-form maps stay open (ADR 0002, "Tools").
#[test]
fn every_tool_schema_closes_its_objects() {
    fn walk(tool: &str, node: &Value, path: &str) {
        match node {
            Value::Object(object) => {
                if object.contains_key("properties") {
                    assert_eq!(
                        object.get("additionalProperties"),
                        Some(&Value::Bool(false)),
                        "{tool}: the object at `{path}` must set additionalProperties: false"
                    );
                }
                for (key, inner) in object {
                    walk(tool, inner, &format!("{path}/{key}"));
                }
            }
            Value::Array(items) => {
                for (index, inner) in items.iter().enumerate() {
                    walk(tool, inner, &format!("{path}/{index}"));
                }
            }
            _ => {}
        }
    }
    let manifest = Manifest::current();
    for tool in tools::tool_definitions(Toolsets::ALL, &manifest) {
        walk(&tool.name, &Value::Object((*tool.input_schema).clone()), "");
    }
}

/// `board_item_answer_wait` requires a non-null `wait` in its schema and in
/// `check`, although the wire params keep it optional (#110).
#[test]
fn answer_wait_requires_wait() {
    let manifest = Manifest::current();
    let tool = tools::tool_definitions(Toolsets::ALL, &manifest)
        .into_iter()
        .find(|tool| tool.name == "board_item_answer_wait")
        .unwrap();
    let schema = Value::Object((*tool.input_schema).clone());
    assert!(
        schema["required"]
            .as_array()
            .unwrap()
            .contains(&json!("wait")),
        "{schema}"
    );
    assert_eq!(schema["properties"]["wait"]["type"], "string");
    let spec = tools::all()
        .iter()
        .find(|spec| spec.name == "board_item_answer_wait")
        .unwrap();
    let answer = json!({ "item": "web#1", "answers": [{ "question_id": "q1", "selected": [0] }] });
    for missing in [answer.clone(), {
        let mut with_null = answer.clone();
        with_null["wait"] = Value::Null;
        with_null
    }] {
        let error = spec.check(missing.as_object().unwrap()).unwrap_err();
        assert_eq!(error.code, ErrorCode::InvalidRequest);
        assert!(
            error.details == Some(json!({ "reason": "malformed_request", "field": "wait" })),
            "details match: false"
        );
    }
    let mut given = answer;
    given["wait"] = json!("wqt_00000000000000000000000000");
    spec.check(given.as_object().unwrap()).unwrap();
}

#[test]
fn wait_guard_arguments_explain_how_to_refresh_the_manifest() {
    let mut older = Manifest::current();
    older.features.retain(|feature| feature != "wait.guard");
    assert!(!tools::tool_names(Toolsets::ALL, &older).contains(&"board_item_set_waiting"));
    for (name, argument) in [
        ("board_item_clear_waiting", "force"),
        ("board_item_set_waiting", "replace"),
    ] {
        let spec = tools::all().iter().find(|spec| spec.name == name).unwrap();
        let args = json!({argument: true});
        let error = spec
            .check_features(args.as_object().unwrap(), &older)
            .unwrap_err();
        for part in [
            argument,
            "wait.guard",
            "board daemon status",
            "restart `board mcp`",
        ] {
            assert!(error.message.contains(part), "{}", error.message);
        }
    }
}

#[test]
fn reply_to_needs_the_comment_threads_feature() {
    let spec = tools::all()
        .iter()
        .find(|spec| spec.name == "board_comment_add")
        .unwrap();
    let reply =
        json!({ "item": "web#1", "body": "yes", "reply_to": "cmt_00000000000000000000000000" });
    let mut older = Manifest::current();
    older
        .features
        .retain(|feature| feature != board_protocol::feature::COMMENT_THREADS);
    let error = spec
        .check_features(reply.as_object().unwrap(), &older)
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::Unsupported);
    assert!(
        error.message.contains("comment.threads"),
        "{}",
        error.message
    );
    spec.check_features(reply.as_object().unwrap(), &Manifest::current())
        .unwrap();
    for name in [
        "board_comment_thread_list",
        "board_comment_resolve",
        "board_comment_reopen",
    ] {
        let spec = tools::all().iter().find(|spec| spec.name == name).unwrap();
        assert!(
            !spec.supported_by(&older),
            "{name} requires comment.threads"
        );
        assert!(spec.supported_by(&Manifest::current()));
        assert!(!tools::tool_names(Toolsets::ALL, &older).contains(&name));
    }
    let root = json!({ "item": "web#1", "body": "yes", "reply_to": null });
    spec.check_features(root.as_object().unwrap(), &older)
        .unwrap();
}

/// The list is built from what the startup manifest and the manifest of the
/// current connection both announce: a downgrade drops a method and a
/// feature, and an upgrade adds neither.
#[test]
fn the_listed_manifest_keeps_what_both_manifests_announce() {
    let without = |method: &str, feature: &str| {
        let mut manifest = Manifest::current();
        manifest.methods.retain(|name| name != method);
        manifest.features.retain(|name| name != feature);
        manifest
    };
    let feature = board_protocol::feature::COMMENT_IF_VERSION;
    // Downgrade: the current connection lacks a method and a feature.
    let listed = tools::listed_manifest(&Manifest::current(), &without("get_item", feature));
    assert!(!listed.has_method("get_item"));
    assert!(!listed.has_feature(feature));
    assert!(!tools::tool_names(Toolsets::ALL, &listed).contains(&"board_item_get"));
    assert!(listed.has_method("list_boards"));
    // Upgrade: the startup manifest lacks them, the current connection has them.
    let listed = tools::listed_manifest(&without("get_item", feature), &Manifest::current());
    assert!(!listed.has_method("get_item"));
    assert!(!listed.has_feature(feature));
    assert!(!tools::tool_names(Toolsets::ALL, &listed).contains(&"board_item_get"));
    // Same manifests: the list is as before.
    let same = tools::listed_manifest(&Manifest::current(), &Manifest::current());
    assert_eq!(same, Manifest::current());
}

/// `tools/list` offers `if_version` on `board_comment_add` only when the
/// daemon announces `comment.if_version`: an older daemon would ignore it,
/// and the call refuses it there. The call check stays for a client that
/// sends it anyway.
#[test]
fn if_version_is_listed_only_with_the_comment_if_version_feature() {
    let listed = |manifest: &Manifest| -> Value {
        let tool = tools::tool_definitions(Toolsets::ALL, manifest)
            .into_iter()
            .find(|tool| tool.name == "board_comment_add")
            .unwrap();
        Value::Object((*tool.input_schema).clone())
    };
    let current = listed(&Manifest::current());
    assert!(
        current["properties"].get("if_version").is_some(),
        "{current}"
    );
    let mut older = Manifest::current();
    older
        .features
        .retain(|feature| feature != board_protocol::feature::COMMENT_IF_VERSION);
    let schema = listed(&older);
    assert!(schema["properties"].get("if_version").is_none(), "{schema}");
    assert!(schema["properties"].get("body").is_some(), "{schema}");
    let spec = tools::all()
        .iter()
        .find(|spec| spec.name == "board_comment_add")
        .unwrap();
    let guarded = json!({ "item": "web#1", "body": "yes", "if_version": 3 });
    let error = spec
        .check_features(guarded.as_object().unwrap(), &older)
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::Unsupported);
}

/// `urgent: true` against a daemon without
/// `delivery.urgency` is `unsupported`; an older daemon would store an
/// ordinary message and report success. An omitted or `false` urgent passes.
#[test]
fn urgent_send_needs_the_delivery_urgency_feature() {
    let spec = tools::all()
        .iter()
        .find(|spec| spec.name == "board_inbox_send")
        .unwrap();
    let mut older = Manifest::current();
    older
        .features
        .retain(|feature| feature != board_protocol::feature::DELIVERY_URGENCY);
    let urgent = json!({ "recipients": ["ops"], "body": "gate failed", "urgent": true });
    let error = spec
        .check_features(urgent.as_object().unwrap(), &older)
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::Unsupported);
    assert!(
        error.message.contains("delivery.urgency"),
        "{}",
        error.message
    );
    spec.check_features(urgent.as_object().unwrap(), &Manifest::current())
        .unwrap();
    for plain in [
        json!({ "recipients": ["ops"], "body": "fyi" }),
        json!({ "recipients": ["ops"], "body": "fyi", "urgent": false }),
    ] {
        spec.check_features(plain.as_object().unwrap(), &older)
            .unwrap();
    }
}

#[test]
fn board_appearance_parameters_require_the_manifest_feature() {
    let current = Manifest::current();
    let mut older = current.clone();
    older
        .features
        .retain(|f| f != board_protocol::feature::BOARD_APPEARANCE);
    for tool in ["board_create", "board_update"] {
        let spec = tools::all().iter().find(|spec| spec.name == tool).unwrap();
        let schema = spec.tool_for(&older);
        for field in ["icon", "color"] {
            assert!(schema.input_schema["properties"].get(field).is_none());
            for value in [json!("folder"), Value::Null] {
                let args = serde_json::Map::from_iter([(field.to_owned(), value)]);
                assert_eq!(
                    spec.check_features(&args, &older).unwrap_err().code,
                    ErrorCode::Unsupported
                );
                spec.check_features(&args, &current).unwrap();
            }
        }
    }
}

/// An estimate argument against a daemon without `item.estimate` is
/// `unsupported`, never silently dropped; a null (a clear) passes. The
/// schemas state the stored range, 0 to 64.
#[test]
fn estimate_arguments_need_the_item_estimate_feature() {
    let mut older = Manifest::current();
    older
        .features
        .retain(|feature| feature != board_protocol::feature::ITEM_ESTIMATE);
    for (tool, arguments) in [
        (
            "board_item_create",
            json!({ "board": "web", "kind": "task", "title": "Sized", "estimate": 3 }),
        ),
        (
            "board_item_update",
            json!({ "item": "web#1", "estimate": 3 }),
        ),
        (
            "board_update",
            json!({ "board": "web", "estimate_scale": "linear" }),
        ),
    ] {
        let spec = tools::all().iter().find(|spec| spec.name == tool).unwrap();
        let error = spec
            .check_features(arguments.as_object().unwrap(), &older)
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::Unsupported, "{tool}");
        assert!(
            error.message.contains("item.estimate"),
            "{tool}: {}",
            error.message
        );
        spec.check_features(arguments.as_object().unwrap(), &Manifest::current())
            .unwrap();
    }
    let update = tools::all()
        .iter()
        .find(|spec| spec.name == "board_item_update")
        .unwrap();
    update
        .check_features(
            json!({ "item": "web#1", "estimate": null })
                .as_object()
                .unwrap(),
            &older,
        )
        .unwrap();
    let schema = serde_json::Value::Object((*update.tool().input_schema).clone());
    let text = schema.to_string();
    assert!(text.contains("\"maximum\":64"), "{text}");
    assert!(!text.contains("\"maximum\":255"), "{text}");
}

/// A `due` argument against a daemon without `item.due` is
/// `unsupported`, never silently dropped. On an update a `null` clear is
/// gated too (an older daemon would report success and keep the date, #177
/// gate); a `null` on a create sets nothing and passes. The schema states
/// the date form.
#[test]
fn due_arguments_need_the_item_due_feature() {
    let mut older = Manifest::current();
    older
        .features
        .retain(|feature| feature != board_protocol::feature::ITEM_DUE);
    for (tool, arguments) in [
        (
            "board_item_create",
            json!({ "board": "web", "kind": "task", "title": "Dated", "due": "2026-11-20" }),
        ),
        (
            "board_item_update",
            json!({ "item": "web#1", "due": "2026-11-20" }),
        ),
    ] {
        let spec = tools::all().iter().find(|spec| spec.name == tool).unwrap();
        let error = spec
            .check_features(arguments.as_object().unwrap(), &older)
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::Unsupported, "{tool}");
        assert!(
            error.message.contains("item.due"),
            "{tool}: {}",
            error.message
        );
        spec.check_features(arguments.as_object().unwrap(), &Manifest::current())
            .unwrap();
        let schema = serde_json::Value::Object((*spec.tool().input_schema).clone());
        assert!(schema.to_string().contains("\"format\":\"date\""), "{tool}");
    }
    let update = tools::all()
        .iter()
        .find(|spec| spec.name == "board_item_update")
        .unwrap();
    let clear = json!({ "item": "web#1", "due": null });
    let error = update
        .check_features(clear.as_object().unwrap(), &older)
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::Unsupported);
    assert!(error.message.contains("item.due"), "{}", error.message);
    update
        .check_features(clear.as_object().unwrap(), &Manifest::current())
        .unwrap();
    let create = tools::all()
        .iter()
        .find(|spec| spec.name == "board_item_create")
        .unwrap();
    create
        .check_features(
            json!({ "board": "web", "kind": "task", "title": "Undated", "due": null })
                .as_object()
                .unwrap(),
            &older,
        )
        .unwrap();
}

/// A token in a daemon error's message or details never reaches the client,
/// as a tool error or as a JSON-RPC error (AGENTS.md: token handling).
#[test]
fn errors_are_redacted_before_they_reach_the_client() {
    let token = format!("bat_{}", "a2".repeat(26));
    let details = json!({
        "token": token,
        "nested": [{ "hint": format!("use Bearer {token} again") }],
        "count": 3,
    });
    for code in [
        ErrorCode::Conflict,
        ErrorCode::Internal,
        ErrorCode::Unsupported,
    ] {
        let error = ApiError::with_details(
            code,
            format!("refused {token}."),
            Some(details.clone()),
            false,
        );
        let mapped = match result::from_error(error, None) {
            Ok(result) => serde_json::to_string(&result).unwrap(),
            Err(error) => serde_json::to_string(&error).unwrap(),
        };
        assert!(
            !mapped.contains(&token),
            "{code:?} leaked a token: {mapped}"
        );
        assert!(mapped.contains("<redacted>"), "{mapped}");
    }
    let plain = result::tool_error(&ApiError::new(ErrorCode::NotFound, "no bat_ here"), None);
    assert!(
        serde_json::to_string(&plain)
            .unwrap()
            .contains("no bat_ here"),
        "text without a token stays as it is"
    );
}

/// The server over a fake daemon: waits that never end and an unread
/// refresh that stalls, served over in-memory pipes.
mod served {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    use board_core::IdempotencyKey;
    use board_protocol::{ApiError, Manifest, RequestBody};
    use serde_json::{Value, json};
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader, DuplexStream, Lines};
    use tokio::io::{ReadHalf, WriteHalf};

    use crate::backend::{
        InboxWaitFilter, InboxWaitMatch, MissedFlag, TaskWaitEnd, TaskWaitTarget,
    };
    use crate::{Backend, MAX_IN_FLIGHT_CALLS, McpServer, SharedLimits, StdioEnd, Toolsets};

    /// Sets its flag when dropped: shows that a wait future was dropped.
    struct DropFlag(Arc<AtomicBool>);

    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    struct Fake {
        manifest: Manifest,
        /// `task_wait` returns `Deleted` at once; otherwise it never ends.
        wait_ends: bool,
        /// `task_wait` notes that it skipped events (a reset) before it waits.
        marks_missed: bool,
        /// `call` never ends.
        calls_hang: bool,
        /// `ended` reports a shutdown at once.
        ends: bool,
        dropped: Arc<AtomicBool>,
    }

    impl Backend for Fake {
        fn manifest(&self) -> &Manifest {
            &self.manifest
        }

        fn call(
            &self,
            _: RequestBody,
            _: Option<IdempotencyKey>,
        ) -> impl Future<Output = Result<Value, ApiError>> + Send {
            let hang = self.calls_hang;
            async move {
                if hang {
                    std::future::pending::<()>().await;
                }
                Ok(json!({ "agent": { "name": "fake" } }))
            }
        }

        fn unread_count(&self) -> impl Future<Output = Option<u64>> + Send {
            std::future::ready(Some(4))
        }

        async fn refresh_unread(&self) {
            std::future::pending::<()>().await;
        }

        async fn inbox_wait(&self, _: InboxWaitFilter) -> Result<InboxWaitMatch, ApiError> {
            std::future::pending().await
        }

        async fn log_moved(&self, _: crate::LogWatch) -> Result<(), ApiError> {
            std::future::pending().await
        }

        async fn ended(&self) -> ApiError {
            if self.ends {
                ApiError::unavailable("the board daemon is shutting down", true)
            } else {
                std::future::pending().await
            }
        }

        async fn task_wait(
            &self,
            _: TaskWaitTarget,
            missed: MissedFlag,
        ) -> Result<TaskWaitEnd, ApiError> {
            let _flag = DropFlag(Arc::clone(&self.dropped));
            if self.marks_missed {
                missed.set();
            }
            if self.wait_ends {
                Ok(TaskWaitEnd::Deleted)
            } else {
                std::future::pending().await
            }
        }
    }

    struct Client {
        lines: Lines<BufReader<ReadHalf<DuplexStream>>>,
        write: WriteHalf<DuplexStream>,
        dropped: Arc<AtomicBool>,
    }

    impl Client {
        async fn send(&mut self, frame: Value) {
            self.write
                .write_all(format!("{frame}\n").as_bytes())
                .await
                .unwrap();
        }

        /// The next frame, within `limit`.
        async fn next(&mut self, limit: Duration) -> Value {
            let line = tokio::time::timeout(limit, self.lines.next_line())
                .await
                .expect("no frame within the limit")
                .unwrap()
                .unwrap();
            serde_json::from_str(&line).unwrap()
        }
    }

    async fn start(wait_ends: bool) -> Client {
        start_with(wait_ends, false, None).await
    }

    /// A server over the fake; with `limits`, the HTTP caps.
    async fn start_with(wait_ends: bool, calls_hang: bool, limits: Option<SharedLimits>) -> Client {
        start_full(Manifest::current(), wait_ends, calls_hang, limits).await
    }

    async fn start_full(
        manifest: Manifest,
        wait_ends: bool,
        calls_hang: bool,
        limits: Option<SharedLimits>,
    ) -> Client {
        let dropped = Arc::new(AtomicBool::new(false));
        let backend = Fake {
            manifest,
            wait_ends,
            marks_missed: false,
            calls_hang,
            ends: false,
            dropped: Arc::clone(&dropped),
        };
        let server = match limits {
            Some(limits) => McpServer::with_limits(backend, Toolsets::default(), limits),
            None => McpServer::new(backend, Toolsets::default()),
        };
        connect(server, 1 << 16, dropped).await
    }

    /// An initialized client of `server` over a pipe of `buffer` bytes.
    async fn connect<B: Backend>(
        server: McpServer<B>,
        buffer: usize,
        dropped: Arc<AtomicBool>,
    ) -> Client {
        let (client, server_io) = tokio::io::duplex(buffer);
        let (input, output) = tokio::io::split(server_io);
        tokio::spawn(server.serve_io(input, output));
        let (read, write) = tokio::io::split(client);
        let mut client = Client {
            lines: BufReader::new(read).lines(),
            write,
            dropped,
        };
        client
            .send(
                json!({ "jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {
                "protocolVersion": "2025-11-25", "capabilities": {},
                "clientInfo": { "name": "t", "version": "1" } } }),
            )
            .await;
        client.next(Duration::from_secs(5)).await;
        client
            .send(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }))
            .await;
        client
    }

    fn task_wait(id: u64, timeout_secs: u64) -> Value {
        json!({ "jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {
            "name": "board_task_wait",
            "arguments": { "item": "web#1", "status": "done", "timeout_secs": timeout_secs } } })
    }

    /// A manifest that announces MCP Events.
    fn events_manifest() -> Manifest {
        let mut manifest = Manifest::current();
        manifest
            .features
            .push(board_protocol::feature::MCP_EVENTS.to_owned());
        manifest
    }

    /// A client of a server whose daemon calls never end.
    async fn hanging(limits: Option<SharedLimits>, ends: bool) -> Client {
        let backend = Fake {
            manifest: events_manifest(),
            wait_ends: false,
            marks_missed: false,
            calls_hang: true,
            ends,
            dropped: Arc::new(AtomicBool::new(false)),
        };
        let server = match limits {
            Some(limits) => McpServer::with_limits(backend, Toolsets::default(), limits),
            None => McpServer::new(backend, Toolsets::default()),
        };
        connect(server, 1 << 16, Arc::new(AtomicBool::new(false))).await
    }

    fn poll(id: u64) -> Value {
        json!({ "jsonrpc": "2.0", "id": id, "method": "events/poll",
            "params": { "name": "fleet_board.board_event", "cursor": null } })
    }

    /// The next frame with `id`; other frames are dropped.
    async fn reply(client: &mut Client, id: u64) -> Value {
        loop {
            let frame = client.next(Duration::from_secs(600)).await;
            if frame["id"] == id {
                return frame;
            }
        }
    }

    /// M2 (gate fix 1): a poll takes one of the agent's call permits and one
    /// of the daemon's poll permits. Over either cap it is `-32025` with
    /// `data.limit` and `retryable: true`; a finished poll frees its permits.
    /// (Gate fix 2) a poll that does not finish ends at its deadline with a
    /// retryable `timeout`.
    #[tokio::test(start_paused = true)]
    async fn polls_are_admitted_within_the_agent_and_daemon_caps() {
        // The agent cap: the calls in progress, shared with tool calls.
        let mut alice = hanging(
            Some(SharedLimits::for_agent(&crate::DaemonLimits::new())),
            false,
        )
        .await;
        for id in 1..=16 {
            alice.send(poll(id)).await;
        }
        // The paused clock moves only when every task waits: the 16 polls
        // hold their permits first.
        tokio::time::sleep(Duration::from_millis(1)).await;
        alice.send(poll(17)).await;
        let refused = reply(&mut alice, 17).await;
        assert_eq!(refused["error"]["code"], -32025, "{refused}");
        assert_eq!(refused["error"]["data"]["limit"], "agent_calls");
        assert_eq!(refused["error"]["data"]["retryable"], true);

        // The daemon cap, across agents.
        let daemon = crate::DaemonLimits::with_polls(1);
        let mut bob = hanging(Some(SharedLimits::for_agent(&daemon)), false).await;
        let mut carol = hanging(Some(SharedLimits::for_agent(&daemon)), false).await;
        bob.send(poll(1)).await;
        // Bob's poll holds the daemon permit until its deadline.
        tokio::time::sleep(Duration::from_millis(1)).await;
        carol.send(poll(1)).await;
        let refused = reply(&mut carol, 1).await;
        assert_eq!(refused["error"]["code"], -32025, "{refused}");
        assert_eq!(refused["error"]["data"]["limit"], "daemon_polls");

        // The deadline ends Bob's poll (the paused clock jumps to it) and
        // frees the permit: Carol's next poll is admitted, and ends at its
        // own deadline, not with a refusal.
        let ended = reply(&mut bob, 1).await;
        assert_eq!(ended["error"]["data"]["reason"], "timeout", "{ended}");
        assert_eq!(ended["error"]["data"]["retryable"], true);
        carol.send(poll(2)).await;
        let admitted = reply(&mut carol, 2).await;
        assert_eq!(admitted["error"]["data"]["reason"], "timeout", "{admitted}");
    }

    /// M2.2 (Codex B2): a stream cancelled while it starts (its first
    /// daemon read does not end) frees its permit at once.
    #[tokio::test(start_paused = true)]
    async fn a_stream_cancelled_while_it_starts_frees_its_permit() {
        let limits = SharedLimits::for_agent(&crate::DaemonLimits::new());
        let mut client = hanging(Some(limits.clone()), false).await;
        for id in 1..=8u64 {
            client
                .send(
                    json!({ "jsonrpc": "2.0", "id": id, "method": "events/stream",
                    "params": { "name": "fleet_board.board_event", "cursor": null } }),
                )
                .await;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
        assert_eq!(limits.open_streams(), 8);
        client
            .send(
                json!({ "jsonrpc": "2.0", "method": "notifications/cancelled",
                "params": { "requestId": 1, "reason": "test" } }),
            )
            .await;
        tokio::time::sleep(Duration::from_millis(1)).await;
        // Well before the 10 s start deadline.
        assert_eq!(limits.open_streams(), 7);
    }

    /// M2 (gate fix 2): a daemon shutdown (or a revocation, `ended`) ends a
    /// poll that waits on the daemon at once, with the daemon's code and
    /// `retryable` in `data`.
    #[tokio::test(start_paused = true)]
    async fn a_shutdown_ends_a_poll_at_once() {
        let mut client = hanging(None, true).await;
        let started = tokio::time::Instant::now();
        client.send(poll(1)).await;
        let ended = reply(&mut client, 1).await;
        assert!(started.elapsed() < crate::events::POLL_DEADLINE, "{ended}");
        assert_eq!(ended["error"]["code"], -32603, "{ended}");
        assert_eq!(ended["error"]["data"]["reason"], "unavailable");
        assert_eq!(ended["error"]["data"]["retryable"], true);
    }

    /// M2: an events validation error never echoes an agent token on
    /// stdio (ADR 0002): the error is the fixed decode error, and stdio has
    /// no HTTP response filter after the server.
    #[tokio::test]
    async fn events_errors_never_echo_a_token() {
        let mut manifest = Manifest::current();
        manifest
            .features
            .push(board_protocol::feature::MCP_EVENTS.to_owned());
        let mut client = start_full(manifest, false, false, None).await;
        let fake = "bat_ab12cd34ef56gh78";
        let cases = [
            (
                "events/poll",
                json!({ "name": "fleet_board.board_event", "maxEvents": fake }),
                Some("maxEvents"),
            ),
            (
                "events/poll",
                json!({ "name": "fleet_board.board_event", "arguments": { "kinds": fake } }),
                Some("kinds"),
            ),
            (
                "events/poll",
                json!({ "name": "fleet_board.inbox_message", "arguments": { "topics": fake } }),
                Some("topics"),
            ),
            ("events/poll", json!({}), Some("name")),
            ("events/stream", json!({}), Some("name")),
        ];
        let fixed_message =
            "the request does not match the method's schema; compare it with the schema";
        for (id, (method, params, field)) in (1_u64..).zip(cases) {
            client
                .send(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }))
                .await;
            let reply = client.next(Duration::from_secs(5)).await;
            assert_eq!(reply["id"], id);
            assert_eq!(reply["error"]["code"], -32602);
            // Never print the reply: it could carry the token.
            assert!(
                !reply.to_string().contains(fake),
                "case {id}: an events error echoed a token"
            );
            assert!(
                reply["error"]["message"] == fixed_message,
                "case {id}: message matches: false"
            );
            assert!(
                reply["error"]["data"]["reason"] == "malformed_request",
                "case {id}: reason matches: false"
            );
            assert!(
                reply["error"]["data"]["field"].as_str() == field,
                "case {id}: field matches: false"
            );
        }
        assert!(
            matches!(
                crate::events::Request::parse(Some(json!(false))),
                Err(error) if error.code.0 == -32602
                    && error.message == fixed_message
                    && error.data.as_ref().is_some_and(|data| {
                        data["reason"] == "malformed_request" && data.get("field").is_none()
                    })
            ),
            "non-object Events params: fixed reply without field: false"
        );
    }

    /// A stalled unread refresh never holds a wait past its deadline: a
    /// timeout returns at once with the cached count, and a wait that ended
    /// by itself returns within its deadline.
    #[tokio::test]
    async fn a_stalled_unread_refresh_never_holds_a_task_wait() {
        for (wait_ends, expected) in [(false, "timeout"), (true, "item_deleted")] {
            let mut client = start(wait_ends).await;
            let started = Instant::now();
            client.send(task_wait(1, 1)).await;
            let reply = client.next(Duration::from_secs(8)).await;
            let took = started.elapsed();
            assert!(
                took < Duration::from_millis(1800),
                "{expected}: took {took:?}"
            );
            let result = &reply["result"];
            assert_eq!(result["structuredContent"]["reason"], expected, "{reply}");
            assert_eq!(result["_meta"]["dev.fleet-board/unread"], 4, "{reply}");
        }
    }

    /// A task wait that skipped events (a reset or `snapshot_required`) and
    /// then timed out says so: its result carries `may_have_missed: true`. A
    /// plain timeout has no such field (#217 review run 2, R2-D01).
    #[tokio::test]
    async fn a_task_wait_timeout_after_skipped_events_says_so() {
        for marks_missed in [false, true] {
            let dropped = Arc::new(AtomicBool::new(false));
            let backend = Fake {
                manifest: Manifest::current(),
                wait_ends: false,
                marks_missed,
                calls_hang: false,
                ends: false,
                dropped: Arc::clone(&dropped),
            };
            let mut client = connect(
                McpServer::new(backend, Toolsets::default()),
                1 << 16,
                dropped,
            )
            .await;
            client.send(task_wait(1, 1)).await;
            let reply = client.next(Duration::from_secs(8)).await;
            let content = &reply["result"]["structuredContent"];
            assert_eq!(
                content["reason"], "timeout",
                "marks_missed={marks_missed}: not a timeout"
            );
            if marks_missed {
                assert_eq!(
                    content["may_have_missed"], true,
                    "a timeout after skipped events does not say so"
                );
            } else {
                assert!(
                    content.get("may_have_missed").is_none(),
                    "a plain timeout carries may_have_missed"
                );
            }
        }
    }

    /// `notifications/cancelled` ends a task wait: the backend's wait future
    /// is dropped and its permit is freed for the next wait.
    #[tokio::test]
    async fn a_cancelled_task_wait_is_dropped_and_frees_its_permit() {
        let mut client = start(false).await;
        for id in 1..=8 {
            client.send(task_wait(id, 300)).await;
        }
        // Each wait holds a permit: a ninth is refused while they run.
        client.send(task_wait(9, 1)).await;
        let refused = client.next(Duration::from_secs(5)).await;
        assert_eq!(refused["id"], 9, "{refused}");
        assert_eq!(
            refused["result"]["structuredContent"]["error"]["code"], "rate_limited",
            "{refused}"
        );
        for id in 1..=8 {
            client
                .send(
                    json!({ "jsonrpc": "2.0", "method": "notifications/cancelled",
                    "params": { "requestId": id, "reason": "test" } }),
                )
                .await;
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while !client.dropped.load(Ordering::SeqCst) {
            assert!(
                Instant::now() < deadline,
                "the cancelled wait was not dropped"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // The permits are free again: a short wait runs to its timeout.
        tokio::time::sleep(Duration::from_millis(200)).await;
        client.send(task_wait(10, 1)).await;
        let reply = client.next(Duration::from_secs(5)).await;
        assert_eq!(reply["id"], 10, "{reply}");
        assert_eq!(
            reply["result"]["structuredContent"]["reason"], "timeout",
            "{reply}"
        );
    }

    /// H8: with the HTTP caps, an agent's calls in progress are capped: the
    /// 17th is refused with a retryable `rate_limited` while 16 run.
    #[tokio::test]
    async fn the_seventeenth_call_in_progress_is_rate_limited() {
        let limits = SharedLimits::for_agent(&crate::DaemonLimits::new());
        let mut client = start_with(false, true, Some(limits)).await;
        let calls = u64::try_from(MAX_IN_FLIGHT_CALLS).unwrap();
        for id in 1..=calls + 1 {
            client
                .send(json!({ "jsonrpc": "2.0", "id": id, "method": "tools/call",
                    "params": { "name": "board_whoami", "arguments": {} } }))
                .await;
        }
        let refused = client.next(Duration::from_secs(5)).await;
        assert_eq!(refused["id"], calls + 1, "{refused}");
        let error = &refused["result"]["structuredContent"]["error"];
        assert_eq!(error["code"], "rate_limited", "{refused}");
        assert_eq!(error["retryable"], true, "{refused}");
    }

    /// A failed write ends the session (`OutputClosed`), although the input
    /// stays open; rmcp alone would keep serving.
    #[tokio::test]
    async fn a_closed_output_ends_the_session() {
        let (mut write, input) = tokio::io::duplex(1 << 16);
        let (read, output) = tokio::io::duplex(1 << 16);
        let backend = Fake {
            manifest: Manifest::current(),
            wait_ends: true,
            marks_missed: false,
            calls_hang: false,
            ends: false,
            dropped: Arc::new(AtomicBool::new(false)),
        };
        let served =
            tokio::spawn(McpServer::new(backend, Toolsets::default()).serve_io(input, output));
        let mut lines = BufReader::new(read).lines();
        write
            .write_all(
                format!(
                    "{}\n",
                    json!({ "jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {
                        "protocolVersion": "2025-11-25", "capabilities": {},
                        "clientInfo": { "name": "t", "version": "1" } } })
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        lines.next_line().await.unwrap();
        // The client closes its reader; its input to the server stays open.
        drop(lines);
        for frame in [
            json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
            json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": { "name": "board_whoami", "arguments": {} } }),
        ] {
            write
                .write_all(format!("{frame}\n").as_bytes())
                .await
                .unwrap();
        }
        let end = tokio::time::timeout(Duration::from_secs(5), served)
            .await
            .expect("the session outlived its closed output")
            .unwrap()
            .unwrap();
        assert_eq!(end, StdioEnd::OutputClosed);
        drop(write);
    }

    /// M2.2: a scripted board log for `events/stream` tests.
    mod streams {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
        use std::time::Duration;

        use board_core::{Cursor, EventTag, IdempotencyKey, Seq, StoreId};
        use board_protocol::rpc::EventBatch;
        use board_protocol::{ApiError, EventEnvelope, Manifest, RequestBody};
        use serde_json::{Value, json};
        use tokio::sync::{Notify, watch};

        use super::{Client, connect};
        use crate::backend::{
            InboxWaitFilter, InboxWaitMatch, MissedFlag, TaskWaitEnd, TaskWaitTarget,
        };
        use crate::events::cursor_test_support::{CursorStream, encode};
        use crate::{
            Backend, DaemonLimits, LogWatch, MAX_AGENT_STREAMS, McpServer, SharedLimits,
            StreamTiming, Toolsets,
        };

        /// What the fake board log does.
        struct Script {
            store: StoreId,
            /// `events_after` calls so far.
            reads: AtomicUsize,
            /// Reads still to fail.
            failures: AtomicU32,
            /// Every read returns a full page of new events.
            endless: bool,
            /// New events the next read returns.
            pending: AtomicU64,
            /// How many of those come first with a time far in the past.
            old: AtomicU64,
            /// The redaction generation `(started, finished)`.
            redaction: std::sync::Mutex<(u64, u64)>,
            /// Reads return events of kind `redacted` (the rows after a delete).
            marked: AtomicBool,
            /// Each read takes this long (virtual time).
            read_time: std::sync::Mutex<Duration>,
            /// The backend's credential epoch.
            epoch: AtomicU64,
            /// Wakes a stream that waits for the log.
            moved: Notify,
            /// Ends every stream as revoked.
            revoked: watch::Sender<bool>,
            /// Ends every stream as a daemon shutdown.
            stopped: watch::Sender<bool>,
            /// A revocation that only `revoked` watches, as on stdio.
            token_revoked: watch::Sender<bool>,
            /// An endless read returns one event (a partial page).
            trickle: AtomicBool,
            /// The log always has moved: a wait ends at once.
            always_moved: AtomicBool,
            /// The revocation watch fails (not a revocation).
            watch_failed: watch::Sender<bool>,
            /// The revocation watch loses its connection: it sets the
            /// stream's `closed` flag, then waits for `watch_failed` (as
            /// stdio waits for its classify read).
            watch_closes: watch::Sender<bool>,
            /// The next `events_after` read arms the watch (a success or a
            /// failure): the watch's next poll sets `closed`, in that same
            /// poll (#174 re-check 4, tests A and D).
            close_after_read: AtomicBool,
            /// Armed by a read; the watch closes on its next poll.
            close_armed: AtomicBool,
            /// The revocation watch's future was dropped (its stream ended).
            watch_dropped: Arc<AtomicBool>,
            /// The credential changes (the epoch rises) once, just before the
            /// next `daemon_status` read (a startup read) is served.
            bump_epoch_on_status: AtomicBool,
            /// The `daemon_status` reads served after that change.
            stale_status_reads: AtomicUsize,
        }

        impl Script {
            fn new(endless: bool) -> Arc<Self> {
                Arc::new(Self {
                    store: StoreId::new(),
                    reads: AtomicUsize::new(0),
                    failures: AtomicU32::new(0),
                    endless,
                    pending: AtomicU64::new(0),
                    old: AtomicU64::new(0),
                    redaction: std::sync::Mutex::new((0, 0)),
                    marked: AtomicBool::new(false),
                    read_time: std::sync::Mutex::new(Duration::ZERO),
                    epoch: AtomicU64::new(0),
                    moved: Notify::new(),
                    revoked: watch::Sender::new(false),
                    stopped: watch::Sender::new(false),
                    token_revoked: watch::Sender::new(false),
                    trickle: AtomicBool::new(false),
                    always_moved: AtomicBool::new(false),
                    watch_failed: watch::Sender::new(false),
                    watch_closes: watch::Sender::new(false),
                    close_after_read: AtomicBool::new(false),
                    close_armed: AtomicBool::new(false),
                    watch_dropped: Arc::new(AtomicBool::new(false)),
                    bump_epoch_on_status: AtomicBool::new(false),
                    stale_status_reads: AtomicUsize::new(0),
                })
            }

            /// Appends `count` events and wakes the waiting stream.
            fn append(&self, count: u64) {
                self.pending.fetch_add(count, Ordering::SeqCst);
                self.moved.notify_one();
            }

            /// A cursor for `fleet_board.board_event` with no arguments.
            fn cursor(&self) -> String {
                self.cursor_for(json!({}))
            }

            /// A cursor for `fleet_board.board_event` with `arguments`.
            fn cursor_for(&self, arguments: Value) -> String {
                encode(
                    "fleet_board.board_event",
                    arguments,
                    CursorStream::Board,
                    None,
                    Cursor::start(self.store),
                )
            }
        }

        struct Log {
            manifest: Manifest,
            script: Arc<Script>,
        }

        impl Log {
            /// The scripted credential change before a `daemon_status` read
            /// (once).
            fn change_before_status(&self, request: &Value) {
                if request["method"] == "daemon_status"
                    && self
                        .script
                        .bump_epoch_on_status
                        .swap(false, Ordering::SeqCst)
                {
                    self.script.epoch.fetch_add(1, Ordering::SeqCst);
                }
            }

            fn new(script: &Arc<Script>) -> Self {
                let mut manifest = Manifest::current();
                manifest
                    .features
                    .push(board_protocol::feature::MCP_EVENTS.to_owned());
                Self {
                    manifest,
                    script: Arc::clone(script),
                }
            }

            fn events_after(&self, params: &Value) -> Result<Value, ApiError> {
                let script = &self.script;
                script.reads.fetch_add(1, Ordering::SeqCst);
                if script
                    .failures
                    .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                    .is_ok()
                {
                    return Err(ApiError::query_busy("the store is busy"));
                }
                let after: Cursor = serde_json::from_value(params["after"].clone())
                    .map_err(|error| ApiError::internal(error.to_string()))?;
                let limit = params["limit"].as_u64().unwrap_or(100);
                let count = if script.endless {
                    if script.trickle.load(Ordering::SeqCst) {
                        1
                    } else {
                        limit
                    }
                } else {
                    let pending = script.pending.load(Ordering::SeqCst).min(limit);
                    script.pending.fetch_sub(pending, Ordering::SeqCst);
                    pending
                };
                let old = script.old.swap(0, Ordering::SeqCst);
                let events: Vec<EventEnvelope> = (1..=count)
                    .map(|n| {
                        let seq = after.seq.0 + n;
                        let at = if n <= old {
                            board_core::Timestamp(0)
                        } else {
                            board_core::Timestamp::now()
                        };
                        serde_json::from_value(json!({
                            "cursor": Cursor {
                                store_id: script.store,
                                seq: Seq(seq),
                                tag: EventTag(1),
                            },
                            "seq": seq,
                            "at": at,
                            "kind": if script.marked.load(Ordering::SeqCst) { "redacted" } else { "item_moved" },
                            "data": {},
                        }))
                        .map_err(|error| ApiError::internal(error.to_string()))
                    })
                    .collect::<Result<_, _>>()?;
                let cursor = events.last().map_or(after, |event| event.cursor);
                serde_json::to_value(EventBatch {
                    snapshot_required: None,
                    events,
                    cursor,
                    has_more: None,
                })
                .map_err(|error| ApiError::internal(error.to_string()))
            }
        }

        impl Backend for Log {
            fn manifest(&self) -> &Manifest {
                &self.manifest
            }

            async fn call(
                &self,
                body: RequestBody,
                _: Option<IdempotencyKey>,
            ) -> Result<Value, ApiError> {
                let read_time = *self.script.read_time.lock().unwrap();
                if !read_time.is_zero() {
                    tokio::time::sleep(read_time).await;
                }
                serde_json::to_value(&body)
                    .map_err(|error| ApiError::internal(error.to_string()))
                    .and_then(|request| match request["method"].as_str() {
                        Some("events_after") => {
                            if self.script.close_after_read.swap(false, Ordering::SeqCst) {
                                self.script.close_armed.store(true, Ordering::SeqCst);
                            }
                            self.events_after(&request["params"])
                        }
                        Some("daemon_status") => {
                            self.change_before_status(&request);
                            if self.script.epoch.load(Ordering::SeqCst) != 0 {
                                self.script
                                    .stale_status_reads
                                    .fetch_add(1, Ordering::SeqCst);
                            }
                            Ok(json!({
                                "version": "test", "build": "test", "pid": 1,
                                "started_at": 0, "store_id": self.script.store,
                                "cursor": Cursor::start(self.script.store),
                                "subscribers": 0,
                            }))
                        }
                        _ => Err(ApiError::internal("the fake log has no such method")),
                    })
            }

            fn redaction_generation(&self) -> Option<(u64, u64)> {
                Some(*self.script.redaction.lock().unwrap())
            }

            fn credential_epoch(&self) -> u64 {
                self.script.epoch.load(Ordering::SeqCst)
            }

            /// Refuses a read whose epoch is not current, as the real
            /// backends do (#174 re-check, item 3a). A change scripted for
            /// this read lands before the check.
            async fn bound_call(&self, body: RequestBody, epoch: u64) -> Result<Value, ApiError> {
                if let Ok(request) = serde_json::to_value(&body) {
                    self.change_before_status(&request);
                }
                if self.script.epoch.load(Ordering::SeqCst) != epoch {
                    return Err(ApiError::unauthorized("the agent credential changed"));
                }
                self.background_call(body).await
            }

            fn unread_count(&self) -> impl Future<Output = Option<u64>> + Send {
                std::future::ready(None)
            }

            async fn inbox_wait(&self, _: InboxWaitFilter) -> Result<InboxWaitMatch, ApiError> {
                std::future::pending().await
            }

            async fn task_wait(
                &self,
                _: TaskWaitTarget,
                _: MissedFlag,
            ) -> Result<TaskWaitEnd, ApiError> {
                std::future::pending().await
            }

            async fn log_moved(&self, _: LogWatch) -> Result<(), ApiError> {
                if !self.script.always_moved.load(Ordering::SeqCst) {
                    self.script.moved.notified().await;
                }
                Ok(())
            }

            async fn revoked(&self, closed: watch::Sender<bool>) -> ApiError {
                /// Marks the watch's future dropped.
                struct Dropped(Arc<AtomicBool>);
                impl Drop for Dropped {
                    fn drop(&mut self) {
                        self.0.store(true, Ordering::SeqCst);
                    }
                }
                let _dropped = Dropped(Arc::clone(&self.script.watch_dropped));
                let mut revoked = self.script.token_revoked.subscribe();
                let mut failed = self.script.watch_failed.subscribe();
                let mut closes = self.script.watch_closes.subscribe();
                // Ready on the first poll after a read armed it (no waker:
                // the stream polls its end watch on every send and wait).
                let armed = std::future::poll_fn(|_| {
                    if self.script.close_armed.load(Ordering::SeqCst) {
                        std::task::Poll::Ready(())
                    } else {
                        std::task::Poll::Pending
                    }
                });
                tokio::select! {
                    _ = closes.wait_for(|closes| *closes) => {}
                    () = armed => {}
                    _ = revoked.wait_for(|revoked| *revoked) => {
                        return ApiError::unauthorized("the agent token was revoked during the stream");
                    }
                    _ = failed.wait_for(|failed| *failed) => {
                        return ApiError::unavailable("the revocation watch failed", true);
                    }
                }
                // The connection is lost: the stream sends nothing more, and
                // the watch decides how it ends when `watch_failed` is set.
                closed.send_replace(true);
                let _ = failed.wait_for(|failed| *failed).await;
                ApiError::unavailable("the revocation watch lost its connection", true)
            }

            async fn ended(&self) -> ApiError {
                let mut revoked = self.script.revoked.subscribe();
                let mut stopped = self.script.stopped.subscribe();
                tokio::select! {
                    _ = revoked.wait_for(|revoked| *revoked) => {
                        ApiError::unauthorized("the agent token was revoked during the stream")
                    }
                    _ = stopped.wait_for(|stopped| *stopped) => {
                        ApiError::unavailable("the board daemon stopped", true)
                    }
                }
            }
        }

        /// A long limit: the paused clock jumps to each timer, so a short
        /// one would fire before the stream's own timers.
        const LONG: Duration = Duration::from_secs(600);

        async fn client(
            script: &Arc<Script>,
            limits: Option<SharedLimits>,
            buffer: usize,
        ) -> Client {
            let server = match limits {
                Some(limits) => {
                    McpServer::with_limits(Log::new(script), Toolsets::default(), limits)
                }
                None => McpServer::new(Log::new(script), Toolsets::default()),
            };
            connect(server, buffer, Arc::new(AtomicBool::new(false))).await
        }

        fn stream(id: u64, cursor: &str) -> Value {
            json!({ "jsonrpc": "2.0", "id": id, "method": "events/stream", "params": {
                "name": "fleet_board.board_event", "cursor": cursor } })
        }

        impl Client {
            /// The next frame that `keep` accepts; other frames are dropped.
            async fn next_where(&mut self, keep: impl Fn(&Value) -> bool) -> Value {
                loop {
                    let frame = self.next(LONG).await;
                    if keep(&frame) {
                        return frame;
                    }
                }
            }
        }

        fn method(frame: &Value) -> &str {
            frame["method"].as_str().unwrap_or("")
        }

        fn of(frame: &Value, id: u64) -> bool {
            frame["id"] == id
                || frame["params"]["_meta"]["io.modelcontextprotocol/subscriptionId"] == id
        }

        /// S1, S6: `active` first, a heartbeat with the cursor when the log
        /// is quiet, then each new event in seq order, with its cursor and
        /// the subscription id.
        #[tokio::test(start_paused = true)]
        async fn a_stream_confirms_beats_and_delivers_in_order() {
            let script = Script::new(false);
            let mut client = client(&script, None, 1 << 16).await;
            let started = tokio::time::Instant::now();
            client.send(stream(1, &script.cursor())).await;
            let active = client.next(LONG).await;
            assert_eq!(method(&active), "notifications/events/active", "{active}");
            assert_eq!(active["params"]["truncated"], false);
            assert_eq!(
                active["params"]["_meta"]["io.modelcontextprotocol/subscriptionId"],
                1
            );
            let beat = client.next(LONG).await;
            assert_eq!(method(&beat), "notifications/events/heartbeat", "{beat}");
            assert_eq!(beat["params"]["cursor"], active["params"]["cursor"]);
            assert!(started.elapsed() >= StreamTiming::default().heartbeat);

            script.append(2);
            let mut seqs = Vec::new();
            for _ in 0..2 {
                let event = client.next(LONG).await;
                assert_eq!(method(&event), "notifications/events/event", "{event}");
                assert!(event["params"]["cursor"].is_string(), "{event}");
                seqs.push(event["params"]["data"]["seq"].as_u64().unwrap_or(0));
            }
            assert_eq!(seqs, [1, 2]);
        }

        /// S4, S5, S11: a stream over the agent's cap or the daemon's cap
        /// is `-32025` with `data.limit`; a cancelled stream frees its
        /// permit; streams do not use the wait or call permits.
        #[tokio::test(start_paused = true)]
        async fn streams_are_capped_per_agent_and_per_daemon() {
            let script = Script::new(false);
            // The daemon cap equals one agent's cap here, so a second agent
            // meets it.
            let daemon = DaemonLimits::with_streams(MAX_AGENT_STREAMS);
            let limits = SharedLimits::for_agent(&daemon);
            let mut alice = client(&script, Some(limits.clone()), 1 << 16).await;
            let cursor = script.cursor();
            for id in 1..=MAX_AGENT_STREAMS as u64 {
                alice.send(stream(id, &cursor)).await;
                let active = alice
                    .next_where(|f| method(f) == "notifications/events/active" && of(f, id))
                    .await;
                assert_eq!(active["params"]["truncated"], false);
            }
            assert_eq!(limits.open_streams(), MAX_AGENT_STREAMS);
            let over = MAX_AGENT_STREAMS as u64 + 1;
            alice.send(stream(over, &cursor)).await;
            let refused = alice.next_where(|f| f["id"] == over).await;
            assert_eq!(refused["error"]["code"], -32025, "{refused}");
            assert_eq!(refused["error"]["data"]["limit"], "agent_streams");

            // A cancelled stream frees its permit (a condition, not a sleep).
            alice
                .send(
                    json!({ "jsonrpc": "2.0", "method": "notifications/cancelled",
                    "params": { "requestId": 1, "reason": "test" } }),
                )
                .await;
            for _ in 0..100 {
                if limits.open_streams() < MAX_AGENT_STREAMS {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert_eq!(limits.open_streams(), MAX_AGENT_STREAMS - 1);

            // The daemon cap: one more agent fills it, then nobody gets one.
            let mut bob = client(&script, Some(SharedLimits::for_agent(&daemon)), 1 << 16).await;
            bob.send(stream(1, &cursor)).await;
            bob.next_where(|f| method(f) == "notifications/events/active")
                .await;
            bob.send(stream(2, &cursor)).await;
            let refused = bob.next_where(|f| f["id"] == 2).await;
            assert_eq!(refused["error"]["code"], -32025, "{refused}");
            assert_eq!(refused["error"]["data"]["limit"], "daemon_streams");
        }

        /// S7: a reader that stops reading ends its stream at the send
        /// deadline. The stream does not keep reading the log while it
        /// cannot send: it holds at most one page.
        #[tokio::test(start_paused = true)]
        async fn a_stalled_reader_ends_its_stream_without_buffering() {
            let script = Script::new(true);
            let limits = SharedLimits::for_agent(&DaemonLimits::new());
            let mut client = client(&script, Some(limits.clone()), 4096).await;
            client.send(stream(1, &script.cursor())).await;
            // Never read again. The stream must end by itself.
            let deadline = StreamTiming::default().send_deadline;
            let started = tokio::time::Instant::now();
            for _ in 0..600 {
                if script.reads.load(Ordering::SeqCst) > 0 && limits.open_streams() == 0 {
                    break;
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            assert_eq!(limits.open_streams(), 0, "the stalled stream is still open");
            assert!(started.elapsed() >= deadline);
            let reads = script.reads.load(Ordering::SeqCst);
            assert!(reads <= 2, "the stalled stream read {reads} pages");
            drop(client);
        }

        /// S9: a revoked credential ends the stream with
        /// `notifications/events/terminated` (`-32024`) and the final result.
        #[tokio::test(start_paused = true)]
        async fn a_revocation_terminates_the_stream() {
            let script = Script::new(false);
            let mut client = client(&script, None, 1 << 16).await;
            client.send(stream(1, &script.cursor())).await;
            client
                .next_where(|f| method(f) == "notifications/events/active")
                .await;
            script.revoked.send_replace(true);
            let terminated = client
                .next_where(|f| method(f) == "notifications/events/terminated")
                .await;
            assert_eq!(
                terminated["params"]["error"]["code"], -32024,
                "{terminated}"
            );
            let result = client.next_where(|f| f["id"] == 1).await;
            assert_eq!(result["result"], json!({ "_meta": {} }), "{result}");
        }

        /// S10 (Codex B3): a daemon shutdown ends the stream with its final
        /// result only: no `error`, no `terminated` (the subscription holds).
        #[tokio::test(start_paused = true)]
        async fn a_shutdown_ends_the_stream_with_its_result_only() {
            let script = Script::new(false);
            let mut client = client(&script, None, 1 << 16).await;
            client.send(stream(1, &script.cursor())).await;
            client
                .next_where(|f| method(f) == "notifications/events/active")
                .await;
            let started = tokio::time::Instant::now();
            script.stopped.send_replace(true);
            let next = client.next(LONG).await;
            assert_eq!(next["id"], 1, "{next}");
            assert_eq!(next["result"], json!({ "_meta": {} }), "{next}");
            assert!(started.elapsed() < StreamTiming::default().heartbeat);
        }

        /// R1-D02 of #174 run 1: events that `maxAgeMs` skips are a gap,
        /// reported where it occurs (before the events after it), with the
        /// cursor of the last skipped event, so a client that reconnects from
        /// that cursor still gets the later events.
        #[tokio::test(start_paused = true)]
        async fn a_max_age_gap_comes_before_the_events_after_it() {
            let script = Script::new(false);
            let mut client = client(&script, None, 1 << 16).await;
            client
                .send(
                    json!({ "jsonrpc": "2.0", "id": 1, "method": "events/stream", "params": {
                    "name": "fleet_board.board_event", "cursor": script.cursor(),
                    "maxAgeMs": 60_000 } }),
                )
                .await;
            client
                .next_where(|f| method(f) == "notifications/events/active")
                .await;
            // Three events: the first two are far too old.
            script.old.store(2, Ordering::SeqCst);
            script.append(3);
            let gap = client.next(LONG).await;
            assert_eq!(method(&gap), "notifications/events/active", "{gap}");
            assert_eq!(gap["params"]["truncated"], true);
            let event = client.next(LONG).await;
            assert_eq!(method(&event), "notifications/events/event", "{event}");
            assert_eq!(event["params"]["data"]["seq"], 3);
            assert_ne!(gap["params"]["cursor"], event["params"]["cursor"]);
        }

        /// #174 r4, R4-D03: the epoch is checked right before each send. A
        /// credential change while a gap notice is sent (here: held by a
        /// 64-byte pipe that the client does not read) ends the stream
        /// before the event after the gap: the next frame is `terminated`,
        /// never that event.
        #[tokio::test(start_paused = true)]
        async fn a_credential_change_during_a_gap_notice_sends_no_event() {
            let script = Script::new(false);
            let mut client = client(&script, None, 64).await;
            client
                .send(
                    json!({ "jsonrpc": "2.0", "id": 1, "method": "events/stream", "params": {
                    "name": "fleet_board.board_event", "cursor": script.cursor(),
                    "maxAgeMs": 60_000 } }),
                )
                .await;
            client
                .next_where(|f| method(f) == "notifications/events/active")
                .await;
            // Three events: the first two are a gap. The stream reads them
            // and waits in the gap notice's send.
            script.old.store(2, Ordering::SeqCst);
            script.append(3);
            tokio::time::sleep(Duration::from_secs(1)).await;
            script.epoch.store(1, Ordering::SeqCst);
            let gap = client.next(LONG).await;
            assert_eq!(method(&gap), "notifications/events/active", "{gap}");
            assert_eq!(gap["params"]["truncated"], true, "{gap}");
            let next = client.next(LONG).await;
            assert_eq!(
                method(&next),
                "notifications/events/terminated",
                "a frame after the gap left after the credential change: {next}"
            );
            assert_eq!(next["params"]["error"]["code"], -32024, "{next}");
        }

        /// R2-D04 of #174 run 2: an open stream is bound to the credential
        /// it started with. A credential change (on stdio, a re-read token
        /// after a revocation) ends it with `terminated`; no later event goes
        /// out under the new credential.
        #[tokio::test(start_paused = true)]
        async fn a_credential_change_ends_the_stream() {
            let script = Script::new(false);
            let mut client = client(&script, None, 1 << 16).await;
            client.send(stream(1, &script.cursor())).await;
            client
                .next_where(|f| method(f) == "notifications/events/active")
                .await;
            script.epoch.store(1, Ordering::SeqCst);
            script.append(1);
            let next = client.next(LONG).await;
            assert_eq!(method(&next), "notifications/events/terminated", "{next}");
            assert_eq!(next["params"]["error"]["code"], -32024, "{next}");
            let result = client.next_where(|f| f["id"] == 1).await;
            assert_eq!(result["result"], json!({ "_meta": {} }), "{result}");
        }

        /// Starts a 300-event page that the client does not read: the
        /// stream waits on its sends. Returns the client after 3 events.
        async fn held_page(script: &Arc<Script>) -> Client {
            // A small pipe: sends wait for the reader, so the page is held.
            let mut client = client(script, None, 4096).await;
            client
                .send(
                    json!({ "jsonrpc": "2.0", "id": 1, "method": "events/stream", "params": {
                    "name": "fleet_board.board_event", "cursor": script.cursor(),
                    "maxEvents": 300 } }),
                )
                .await;
            client
                .next_where(|f| method(f) == "notifications/events/active")
                .await;
            script.append(300);
            for _ in 0..3 {
                client
                    .next_where(|f| method(f) == "notifications/events/event")
                    .await;
            }
            client
        }

        /// Reads to the final result: the events, and the `terminated`.
        /// Heartbeats keep a stream that did not end busy, so the read has
        /// its own limit.
        async fn read_to_result(client: &mut Client) -> (usize, Option<Value>) {
            let mut events = 3;
            let mut terminated = None;
            tokio::time::timeout(Duration::from_secs(3600), async {
                loop {
                    let frame = client.next(LONG).await;
                    match method(&frame) {
                        "notifications/events/event" => events += 1,
                        "notifications/events/terminated" => terminated = Some(frame),
                        _ if frame["id"] == 1 => return,
                        _ => {}
                    }
                }
            })
            .await
            .unwrap_or_else(|_| panic!("the stream did not end ({events} events sent)"));
            (events, terminated)
        }

        /// R3-D02 of #174 run 3: a revocation that only the backend's
        /// `revoked` watch sees (stdio) ends the stream while it sends a
        /// page; the rest of the page does not go out.
        #[tokio::test(start_paused = true)]
        async fn a_revocation_while_a_page_is_sent_ends_the_stream() {
            let script = Script::new(false);
            let mut client = held_page(&script).await;
            script.token_revoked.send_replace(true);
            let (events, terminated) = read_to_result(&mut client).await;
            let terminated = terminated.expect("no terminated after the revocation");
            assert_eq!(
                terminated["params"]["error"]["code"], -32024,
                "{terminated}"
            );
            assert!(
                events < 300,
                "the stream sent the whole page after the revocation"
            );
        }

        /// R3-D02 of #174 run 3: a credential change while the stream sends
        /// a page ends it before the next event.
        #[tokio::test(start_paused = true)]
        async fn a_credential_change_while_a_page_is_sent_ends_the_stream() {
            let script = Script::new(false);
            let mut client = held_page(&script).await;
            script.epoch.store(1, Ordering::SeqCst);
            let (events, terminated) = read_to_result(&mut client).await;
            let terminated = terminated.expect("no terminated after the change");
            assert_eq!(
                terminated["params"]["error"]["code"], -32024,
                "{terminated}"
            );
            assert!(
                events < 300,
                "the stream sent the whole page after the credential change"
            );
        }

        /// #174 Table S, S1: a revocation watch that fails (not a revocation)
        /// stops the stream at once, and its final response is a retryable
        /// error, never the normal result.
        #[tokio::test(start_paused = true)]
        async fn a_failed_revocation_watch_ends_with_an_error() {
            let script = Script::new(false);
            let mut client = client(&script, None, 1 << 16).await;
            client.send(stream(1, &script.cursor())).await;
            client
                .next_where(|f| method(f) == "notifications/events/active")
                .await;
            script.watch_failed.send_replace(true);
            let end = client.next_where(|f| f["id"] == 1).await;
            assert!(
                end.get("error").is_some(),
                "the stream ended with a normal result after its watch failed: {end}"
            );
            assert_eq!(end["error"]["data"]["retryable"], true, "{end}");
        }

        /// A stream whose agent caps are the defaults, with its limits.
        async fn limited(script: &Arc<Script>) -> (Client, SharedLimits) {
            let limits = SharedLimits::for_agent(&crate::DaemonLimits::new());
            let client = client(script, Some(limits.clone()), 1 << 16).await;
            (client, limits)
        }

        /// The stream's final response, or `None` when none comes in 5 s.
        async fn final_response(client: &mut Client) -> Option<Value> {
            tokio::time::timeout(Duration::from_secs(5), client.next_where(|f| f["id"] == 1))
                .await
                .ok()
        }

        /// #174 re-check 4, test A (same poll): the watch sets `closed` in
        /// the very poll of the send that holds a ready event (a read armed
        /// it; the send polls the end watch first). The closed branch of
        /// that same select wins: the event does not go out, and the end is
        /// the watch's (a retryable error).
        #[tokio::test(start_paused = true)]
        async fn a_watch_that_closes_in_the_poll_of_a_send_stops_that_send() {
            let script = Script::new(false);
            let mut client = client(&script, None, 1 << 16).await;
            client.send(stream(1, &script.cursor())).await;
            client
                .next_where(|f| method(f) == "notifications/events/active")
                .await;
            script.close_after_read.store(true, Ordering::SeqCst);
            script.append(1);
            tokio::time::sleep(Duration::from_secs(1)).await;
            assert!(
                script.close_armed.load(Ordering::SeqCst),
                "precondition: the read did not arm the watch"
            );
            script.watch_failed.send_replace(true);
            let end = client.next(LONG).await;
            assert_ne!(
                method(&end),
                "notifications/events/event",
                "an event left in the poll that closed the watch: {end}"
            );
            assert_eq!(end["id"], 1, "{end}");
            assert_eq!(end["error"]["data"]["retryable"], true, "{end}");
        }

        /// #174 re-check 4 (idle): a watch that closes while the stream
        /// sends nothing ends it at once: the stream frees its permit before
        /// the watch has decided, with no event to wake it, and the end is
        /// the watch's (a retryable error).
        #[tokio::test(start_paused = true)]
        async fn an_idle_stream_frees_its_permit_when_its_watch_closes() {
            let script = Script::new(false);
            let (mut client, limits) = limited(&script).await;
            client.send(stream(1, &script.cursor())).await;
            client
                .next_where(|f| method(f) == "notifications/events/active")
                .await;
            assert_eq!(limits.open_streams(), 1, "precondition: one open stream");
            script.watch_closes.send_replace(true);
            tokio::time::sleep(Duration::from_millis(10)).await;
            assert_eq!(
                limits.open_streams(),
                0,
                "the stream held its permit while its closed watch decided"
            );
            script.watch_failed.send_replace(true);
            let end = final_response(&mut client)
                .await
                .expect("no final response");
            assert!(end.get("error").is_some(), "{end}");
            assert_eq!(end["error"]["data"]["retryable"], true, "{end}");
        }

        /// #174 re-check 4, test C: a cancellation while the closed watch
        /// decides ends the stream at once: the stream stops waiting for the
        /// watch (it drops it) before the watch has decided, and it sends no
        /// response (base MCP), also when the watch decides later.
        #[tokio::test(start_paused = true)]
        async fn a_cancellation_while_a_closed_watch_decides_sends_no_response() {
            let script = Script::new(false);
            let (mut client, _limits) = limited(&script).await;
            client.send(stream(1, &script.cursor())).await;
            client
                .next_where(|f| method(f) == "notifications/events/active")
                .await;
            script.watch_closes.send_replace(true);
            tokio::time::sleep(Duration::from_millis(10)).await;
            assert!(
                !script.watch_dropped.load(Ordering::SeqCst),
                "precondition: the stream no longer waits for its closed watch"
            );
            client
                .send(
                    json!({ "jsonrpc": "2.0", "method": "notifications/cancelled",
                    "params": { "requestId": 1, "reason": "test" } }),
                )
                .await;
            tokio::time::sleep(Duration::from_millis(10)).await;
            assert!(
                script.watch_dropped.load(Ordering::SeqCst),
                "the cancelled stream still waited for its closed watch"
            );
            script.watch_failed.send_replace(true);
            let end = final_response(&mut client).await;
            assert!(
                end.is_none(),
                "a cancelled stream answered after its watch decided: {end:?}"
            );
        }

        /// #174 re-check 5: a daemon shutdown that comes while the closed
        /// watch decides does not end the stream with a normal result: only
        /// a cancellation interrupts that decision, and the end is the
        /// watch's (a retryable error).
        #[tokio::test(start_paused = true)]
        async fn a_shutdown_while_a_closed_watch_decides_keeps_the_watch_end() {
            let script = Script::new(false);
            let mut client = client(&script, None, 1 << 16).await;
            client.send(stream(1, &script.cursor())).await;
            client
                .next_where(|f| method(f) == "notifications/events/active")
                .await;
            script.watch_closes.send_replace(true);
            tokio::time::sleep(Duration::from_millis(10)).await;
            // The shutdown is ready while the watch still decides.
            script.stopped.send_replace(true);
            tokio::time::sleep(Duration::from_millis(10)).await;
            script.watch_failed.send_replace(true);
            let end = final_response(&mut client)
                .await
                .expect("no final response");
            assert!(
                end.get("error").is_some(),
                "a shutdown during the watch's decision gave a normal result: {end}"
            );
            assert_eq!(end["error"]["data"]["retryable"], true, "{end}");
        }

        /// #174 re-check 4, test D: the third read error in a row comes in
        /// the poll that closes the watch. Its `terminated` does not go out:
        /// the watch's end (a retryable error) replaces it.
        #[tokio::test(start_paused = true)]
        async fn a_third_read_error_after_the_watch_closes_keeps_the_watch_end() {
            let script = Script::new(false);
            let mut client = client(&script, None, 1 << 16).await;
            client.send(stream(1, &script.cursor())).await;
            client
                .next_where(|f| method(f) == "notifications/events/active")
                .await;
            script.failures.store(2, Ordering::SeqCst);
            script.append(0);
            for _ in 0..2 {
                client
                    .next_where(|f| method(f) == "notifications/events/error")
                    .await;
            }
            // The third read fails too, and arms the watch.
            script.failures.store(1, Ordering::SeqCst);
            script.close_after_read.store(true, Ordering::SeqCst);
            tokio::time::sleep(StreamTiming::default().heartbeat * 2).await;
            assert!(
                script.close_armed.load(Ordering::SeqCst),
                "precondition: the third read did not arm the watch"
            );
            script.watch_failed.send_replace(true);
            let end = client.next(LONG).await;
            assert_ne!(
                method(&end),
                "notifications/events/terminated",
                "the read error's terminated left after the watch closed: {end}"
            );
            assert_eq!(end["id"], 1, "{end}");
            assert_eq!(end["error"]["data"]["retryable"], true, "{end}");
        }

        /// #174 Table S, S2: the startup reads are bound to the epoch that
        /// the stream noted, and the epoch is checked before `active`: a
        /// credential change during them ends the request with an
        /// unauthorized error and no notification. The change lands just
        /// before a startup read; a bound read is refused, so no read is
        /// served on the changed credential (an unbound read would be, and
        /// only the later epoch check would catch it; #174 re-check, 3a).
        #[tokio::test(start_paused = true)]
        async fn a_credential_change_during_the_startup_reads_sends_no_active() {
            let script = Script::new(false);
            script.bump_epoch_on_status.store(true, Ordering::SeqCst);
            let mut client = client(&script, None, 1 << 16).await;
            client
                .send(
                    json!({ "jsonrpc": "2.0", "id": 1, "method": "events/stream",
                    "params": { "name": "fleet_board.board_event", "cursor": null } }),
                )
                .await;
            let first = client.next(LONG).await;
            assert_ne!(
                method(&first),
                "notifications/events/active",
                "the stream sent active after a credential change: {first}"
            );
            assert_eq!(first["id"], 1, "{first}");
            assert_eq!(first["error"]["code"], -32024, "{first}");
            assert_eq!(
                script.stale_status_reads.load(Ordering::SeqCst),
                0,
                "a startup read was served after the credential changed"
            );
        }

        /// R3-D05 of #174 run 3: partial pages that the filters empty, each
        /// brought by a wake that is always ready, never go past the
        /// heartbeat.
        #[tokio::test(start_paused = true)]
        async fn filtered_partial_pages_still_beat() {
            let script = Script::new(true);
            script.trickle.store(true, Ordering::SeqCst);
            script.always_moved.store(true, Ordering::SeqCst);
            *script.read_time.lock().unwrap() = Duration::from_secs(1);
            let mut client = client(&script, None, 1 << 16).await;
            let arguments = json!({ "kinds": ["comment_added"] });
            client
                .send(
                    json!({ "jsonrpc": "2.0", "id": 1, "method": "events/stream", "params": {
                    "name": "fleet_board.board_event",
                    "cursor": script.cursor_for(arguments.clone()),
                    "arguments": arguments } }),
                )
                .await;
            client
                .next_where(|f| method(f) == "notifications/events/active")
                .await;
            let beat = client.next(LONG).await;
            assert_eq!(method(&beat), "notifications/events/heartbeat", "{beat}");
        }

        /// R2-D05 of #174 run 2: a backlog of full pages that the filters
        /// drop never goes past the heartbeat.
        #[tokio::test(start_paused = true)]
        async fn a_filtered_backlog_still_beats() {
            let script = Script::new(true);
            *script.read_time.lock().unwrap() = Duration::from_secs(1);
            let mut client = client(&script, None, 1 << 16).await;
            let arguments = json!({ "kinds": ["comment_added"] });
            client
                .send(
                    json!({ "jsonrpc": "2.0", "id": 1, "method": "events/stream", "params": {
                    "name": "fleet_board.board_event",
                    "cursor": script.cursor_for(arguments.clone()),
                    "arguments": arguments } }),
                )
                .await;
            client
                .next_where(|f| method(f) == "notifications/events/active")
                .await;
            // Every page is full, and the filter drops every event.
            let beat = client.next(LONG).await;
            assert_eq!(method(&beat), "notifications/events/heartbeat", "{beat}");
        }

        /// R2-D01 of #174 run 2: a delete that starts while the stream holds
        /// a page drops the rest of the page; the stream reads again (the
        /// redacted rows) from the last event it sent.
        #[tokio::test(start_paused = true)]
        async fn a_delete_drops_the_rest_of_a_held_page() {
            let script = Script::new(false);
            // A small pipe: sends wait for the reader, so the page is held.
            let mut client = client(&script, None, 4096).await;
            client
                .send(
                    json!({ "jsonrpc": "2.0", "id": 1, "method": "events/stream", "params": {
                    "name": "fleet_board.board_event", "cursor": script.cursor(),
                    "maxEvents": 300 } }),
                )
                .await;
            client
                .next_where(|f| method(f) == "notifications/events/active")
                .await;
            script.append(300);
            for _ in 0..3 {
                client
                    .next_where(|f| method(f) == "notifications/events/event")
                    .await;
            }
            // A delete starts and commits; the store now holds redacted rows.
            script.marked.store(true, Ordering::SeqCst);
            *script.redaction.lock().unwrap() = (1, 1);
            // The rows a read finds now (redacted).
            script.pending.store(300, Ordering::SeqCst);
            let mut old = 3;
            loop {
                let event = client
                    .next_where(|f| method(f) == "notifications/events/event")
                    .await;
                if event["params"]["data"]["kind"] == "redacted" {
                    break;
                }
                old += 1;
                assert!(
                    old < 300,
                    "the stream sent the whole held page after the delete"
                );
            }
            // At most what the transport already held (rmcp queues 64).
            assert!(old < 100, "{old} held events went out after the delete");
        }

        /// S12: a daemon error is `notifications/events/error` and the
        /// stream reads again at the next tick; three in a row end it.
        #[tokio::test(start_paused = true)]
        async fn daemon_errors_are_reported_then_end_the_stream() {
            let script = Script::new(false);
            script.failures.store(1, Ordering::SeqCst);
            script.pending.store(1, Ordering::SeqCst);
            let mut client = client(&script, None, 1 << 16).await;
            client.send(stream(1, &script.cursor())).await;
            let kinds: Vec<String> = {
                let mut kinds = Vec::new();
                for _ in 0..3 {
                    kinds.push(method(&client.next(LONG).await).to_owned());
                }
                kinds
            };
            assert_eq!(
                kinds,
                [
                    "notifications/events/active",
                    "notifications/events/error",
                    "notifications/events/event"
                ]
            );

            script.failures.store(3, Ordering::SeqCst);
            script.append(0);
            let terminated = client
                .next_where(|f| method(f) == "notifications/events/terminated")
                .await;
            // The poll's error contract (Codex B1): capacity pressure is
            // -32025, with the daemon's reason, retryable and details.
            let error = &terminated["params"]["error"];
            assert_eq!(error["code"], -32025, "{terminated}");
            assert_eq!(error["data"]["reason"], "unavailable");
            assert_eq!(error["data"]["retryable"], true);
            assert_eq!(error["data"]["details"]["reason"], "query_busy");
            let result = client.next_where(|f| f["id"] == 1).await;
            assert_eq!(result["result"], json!({ "_meta": {} }), "{result}");
        }
    }
}

/// M2: the `events/list` catalog is a wire contract (ADR 0002, "M2 Events"):
/// the event names, delivery modes and schemas evolve additively only.
#[test]
fn events_catalog_golden() {
    insta::assert_json_snapshot!("events_catalog", crate::events::descriptors());
}

/// M2: an event cursor works only for the stream, the agent and the
/// normalized arguments it was minted for (ADR 0002, "M2 Events").
#[test]
fn event_cursors_are_bound_to_stream_agent_and_filter() {
    use crate::events::cursor_test_support::{
        CursorStream, CursorTargets, decode, encode, encode_with,
    };
    use board_core::{AgentId, BoardId, Cursor, ItemId, StoreId, TaskId};
    let pos = Cursor::start(StoreId::new());
    let alice = AgentId::new();
    let bob = AgentId::new();
    let name = "fleet_board.inbox_message";
    let args = json!({ "topics": ["comment", "status"] });
    let cursor = encode(name, args.clone(), CursorStream::Inbox, Some(alice), pos);
    assert_eq!(
        decode(&cursor, name, args, CursorStream::Inbox, Some(alice)).unwrap(),
        pos
    );
    // The order of list arguments does not matter.
    let reordered = json!({ "topics": ["status", "comment"] });
    assert!(decode(&cursor, name, reordered, CursorStream::Inbox, Some(alice)).is_ok());
    let refused = |result: Result<Cursor, rmcp::ErrorData>| {
        let error = result.unwrap_err();
        assert_eq!(
            error.code,
            rmcp::model::ErrorCode::INVALID_PARAMS,
            "{error:?}"
        );
    };
    // Another agent, other arguments, the other stream, garbage.
    refused(decode(
        &cursor,
        name,
        json!({ "topics": ["comment", "status"] }),
        CursorStream::Inbox,
        Some(bob),
    ));
    refused(decode(
        &cursor,
        name,
        json!({ "topics": ["comment"] }),
        CursorStream::Inbox,
        Some(alice),
    ));
    let board = encode(
        "fleet_board.board_event",
        json!({}),
        CursorStream::Board,
        None,
        pos,
    );
    refused(decode(
        &board,
        name,
        json!({}),
        CursorStream::Inbox,
        Some(alice),
    ));
    refused(decode(
        &board,
        "fleet_board.item_status",
        json!({}),
        CursorStream::Board,
        None,
    ));
    refused(decode(
        "not-a-cursor",
        name,
        json!({}),
        CursorStream::Inbox,
        Some(alice),
    ));
    // The targets must have the shape of the arguments: an edited cursor
    // cannot drop its board or item ids to follow every board.
    let status = "fleet_board.item_status";
    let one = json!({ "item": "web#1", "boards": ["web"] });
    let targets = CursorTargets {
        boards: vec![BoardId::new()],
        item: Some(ItemId::Task(TaskId::new())),
        ..CursorTargets::default()
    };
    let bound = encode_with(status, one.clone(), CursorStream::Board, None, targets, pos);
    assert!(decode(&bound, status, one.clone(), CursorStream::Board, None).is_ok());
    let widened = encode(status, one.clone(), CursorStream::Board, None, pos);
    refused(decode(
        &widened,
        status,
        one.clone(),
        CursorStream::Board,
        None,
    ));
    // Nor carry more board ids than the arguments name (gate fix 3).
    let grown = CursorTargets {
        boards: vec![BoardId::new(), BoardId::new()],
        item: Some(ItemId::Task(TaskId::new())),
        ..CursorTargets::default()
    };
    let grown = encode_with(status, one.clone(), CursorStream::Board, None, grown, pos);
    refused(decode(&grown, status, one, CursorStream::Board, None));
}

/// R1-D03 of #174 run 1: the `maxAgeMs` floor is fixed when the request
/// arrives, so a stream's live events never expire while it is open.
#[test]
fn the_max_age_floor_is_fixed_when_the_request_arrives() {
    let request = crate::events::Request::parse(Some(
        json!({ "name": "fleet_board.board_event", "maxAgeMs": 1000 }),
    ))
    .unwrap();
    let first = request.floor();
    // Wait until the clock moves (a condition, not a sleep).
    let start = board_core::Timestamp::now().millis();
    while board_core::Timestamp::now().millis() == start {
        std::hint::spin_loop();
    }
    assert_eq!(request.floor(), first);
}

/// M2: occurrence timestamps are ISO 8601 in UTC with milliseconds.
#[test]
fn event_timestamps_are_iso_8601() {
    use board_core::Timestamp;
    for (millis, expected) in [
        (0, "1970-01-01T00:00:00.000Z"),
        (1_794_756_550_037, "2026-11-15T15:29:10.037Z"),
        (951_782_400_000, "2000-02-29T00:00:00.000Z"),
        (-1, "1969-12-31T23:59:59.999Z"),
    ] {
        assert_eq!(crate::events::iso8601(Timestamp(millis)), expected);
    }
}
