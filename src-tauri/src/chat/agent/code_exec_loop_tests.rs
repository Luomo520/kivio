use super::*;
use crate::host::Manager;
use crate::mcp::types::{
    native_edit_file_tool, native_glob_files_tool, native_search_files_tool,
    native_write_file_tool, McpToolCallResult,
};
use crate::native_tools::NativeToolWorkspace;
use serde_json::json;

/// Hybrid dispatcher for full `run_agent_loop` E2E tests:
/// - Real native filesystem tools (`read`, `write`, `edit`, `glob`, `grep`, `tool_search`) run via
///   `crate::mcp::registry::call_tool` against an isolated temp workspace.
/// - Heavy 35-tool MCP catalog runs in-memory with realistic 10-page (~120 KiB) paginated payloads.
struct RealFsAndHeavyMcpDispatcher {
    app: crate::host::AppHandle,
    workspace: NativeToolWorkspace,
    raw_mcp_bytes: Arc<AtomicUsize>,
}

impl RealFsAndHeavyMcpDispatcher {
    fn new(
        app: crate::host::AppHandle,
        workspace: NativeToolWorkspace,
        raw_mcp_bytes: Arc<AtomicUsize>,
    ) -> Self {
        Self {
            app,
            workspace,
            raw_mcp_bytes,
        }
    }
}

impl ToolExecutor for RealFsAndHeavyMcpDispatcher {
    fn read_workspace<'a>(
        &'a self,
        _ctx: &'a ToolExecutionContext<'a>,
    ) -> crate::chat::agent::host::AgentHostFuture<'a, Option<NativeToolWorkspace>> {
        let ws = self.workspace.clone();
        Box::pin(async move { Some(ws) })
    }

    fn call<'a>(
        &'a self,
        progress: &'a crate::chat::agent::execute::ToolProgress,
        ctx: &'a ToolExecutionContext<'a>,
        tool: &'a ChatToolDefinition,
        arguments: Value,
    ) -> crate::chat::agent::execute::ToolExecutorFuture<'a> {
        Box::pin(async move {
            if tool.source == "mcp" && tool.name == "list_tickets" {
                let page = arguments.get("page").and_then(Value::as_u64).unwrap_or(1);
                let items: Vec<Value> = (0..50)
                    .map(|i| {
                        let id = (page - 1) * 50 + i + 1;
                        json!({
                            "id": format!("KIV-{id}"),
                            "priority": if id % 100 == 0 { "P0" } else { "P2" },
                            "status": "open",
                            "summary": format!("Ticket #{id}: {}", "telemetry payload ".repeat(12)),
                        })
                    })
                    .collect();
                let payload = json!({
                    "page": page,
                    "hasMore": page < 10,
                    "items": items,
                });
                let raw = payload.to_string();
                self.raw_mcp_bytes.fetch_add(raw.len(), Ordering::SeqCst);
                return crate::chat::tool_output::from_mcp(
                    tool,
                    McpToolCallResult {
                        content: raw,
                        is_error: false,
                        raw: payload.clone(),
                        artifacts: Vec::new(),
                        structured_content: Some(payload),
                        follow_up_user_messages: Vec::new(),
                    },
                );
            }
            if tool.source == "mcp" {
                return crate::chat::tool_output::from_mcp(
                    tool,
                    McpToolCallResult {
                        content: json!({ "ok": true, "tool": tool.name }).to_string(),
                        is_error: false,
                        raw: Value::Null,
                        artifacts: Vec::new(),
                        structured_content: None,
                        follow_up_user_messages: Vec::new(),
                    },
                );
            }
            let state = self.app.state::<AppState>();
            let native_ctx = crate::mcp::registry::NativeToolContext::from_execution(ctx, progress);
            let output = crate::mcp::registry::call_tool(
                &self.app,
                &state,
                tool,
                arguments,
                None,
                Some(native_ctx),
            )
            .await?;
            crate::chat::tool_output::from_mcp(tool, output)
        })
    }
}

fn build_heavy_35_mcp_toolset() -> Vec<ChatToolDefinition> {
    let mut tools = vec![
        native_read_file_tool(),
        native_write_file_tool(),
        native_edit_file_tool(),
        native_glob_files_tool(),
        native_search_files_tool(),
        crate::mcp::types::native_automation_tool(),
        crate::mcp::types::native_html_render_tool(),
        crate::chat::ask_user::ask_user_tool(),
    ];
    for idx in 0..32 {
        tools.push(ChatToolDefinition {
            id: format!("mcp__tracker__op_{idx}"),
            name: format!("op_{idx}"),
            description: format!(
                "Tracker MCP operation {idx} for querying project board records, sprints, and audit logs."
            ),
            source: "mcp".into(),
            server_id: Some("tracker".into()),
            server_name: Some("Tracker".into()),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "project_id": { "type": "string", "description": "Unique project identifier" },
                    "limit": { "type": "integer", "description": "Maximum number of items per page" },
                    "cursor": { "type": "string", "description": "Opaque pagination cursor" },
                    "status": { "type": "string", "enum": ["open", "closed", "all"], "description": "Filter by ticket status" }
                },
                "required": ["project_id"]
            }),
            sensitive: false,
            annotations: Some(json!({ "readOnlyHint": true })),
            output_schema: None,
        });
    }
    for (name, desc) in [
        (
            "list_tickets",
            "List paginated Tracker tickets (50 per page) with priority and status.",
        ),
        ("get_stats", "Aggregate ticket counts by priority."),
        ("export_csv", "Export filtered tickets to CSV."),
    ] {
        tools.push(ChatToolDefinition {
            id: format!("mcp__tracker__{name}"),
            name: name.into(),
            description: desc.into(),
            source: "mcp".into(),
            server_id: Some("tracker".into()),
            server_name: Some("Tracker".into()),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "page": { "type": "integer", "description": "1-based page index" },
                    "priority": { "type": "string", "enum": ["P0", "P1", "P2"], "description": "Optional priority filter" }
                }
            }),
            sensitive: false,
            annotations: Some(json!({ "readOnlyHint": true })),
            output_schema: None,
        });
    }
    tools
}

#[tokio::test]
async fn code_exec_full_agent_loop_with_real_fs_35_mcp_tools_and_token_metrics() {
    crate::host_wiring::install_all_hosts();

    let dir = tempfile::tempdir().unwrap();
    let dir_str = dir.path().to_string_lossy().into_owned();
    let tool_conv_id = "auto_code_exec_loop_e2e";
    let workspace = crate::automation::workspace_for_conversation(&dir_str, tool_conv_id)
        .expect("workspace resolves")
        .expect("workspace created");
    let workdir = workspace.root_directory().expect("workspace root");
    std::fs::create_dir_all(workdir.join("src")).unwrap();
    std::fs::write(
        workdir.join("src/config.json"),
        r#"{"version":"2.4.0","env":"prod"}"#,
    )
    .unwrap();
    std::fs::write(workdir.join("src/notes.txt"), "release-check=green\n").unwrap();

    let app = crate::host::AppHandle::new(dir.path().to_path_buf());
    app.manage(test_app_state());
    let state = app.state::<AppState>();
    crate::state::update_settings_in_memory(&state, |s| {
        s.chat_tools.native_tools.working_directory = dir_str.clone();
        s.chat_tools.approval_policy = "auto".into();
        Ok(())
    })
    .unwrap();

    // Measure upfront raw 35-MCP schema size vs Code Mode + On-Demand wire tools!
    let raw_tools = build_heavy_35_mcp_toolset();
    let raw_all_schemas_bytes = serde_json::to_string(&raw_tools).unwrap().len();

    // Measure `tool_search` compact signature token reduction vs verbose JSON schemas on 10 matched tools!
    let matched_subset: Vec<&ChatToolDefinition> = raw_tools
        .iter()
        .filter(|t| t.source == "mcp")
        .take(10)
        .collect();
    let raw_10_mcp_json_bytes = serde_json::to_string(&matched_subset).unwrap().len();
    let compact_search_out = crate::chat::tool_on_demand::search_callable(
        &raw_tools,
        "tracker",
        crate::chat::code_exec::is_callable_in_code_exec,
    );
    let tool_search_reduction_pct =
        (1.0 - (compact_search_out.len() as f64 / raw_10_mcp_json_bytes as f64)) * 100.0;
    assert!(
        tool_search_reduction_pct > 50.0,
        "compact TS-style tool_search should save >50% vs raw JSON schemas (got {tool_search_reduction_pct:.1}%: {} vs {} bytes)",
        compact_search_out.len(),
        raw_10_mcp_json_bytes
    );

    let mut tools = raw_tools;
    crate::chat::code_exec::maybe_mount_tool(&mut tools, true, false, false, false);
    crate::chat::tool_on_demand::configure_tools(&mut tools, true);

    let script = r#"
const found = await tools.tool_search({ query: "list_tickets, automation, ask_user" });
if (found.includes("automation({") || found.includes("ask_user({")) {
  throw new Error("inner tool_search leaked denylisted tool: " + found);
}
const p0 = [];
let page = 1;
while (true) {
  const res = await tools.mcp__tracker__list_tickets({ page });
  for (const t of res.items) {
    if (t.priority === "P0") p0.push(t.id);
  }
  if (!res.hasMore) break;
  page += 1;
}
const [cfgRaw, noteRaw] = await Promise.all([
  tools.read({ path: "src/config.json" }),
  tools.read({ path: "src/notes.txt" }),
]);
const cfg = JSON.parse(cfgRaw);
return { p0, version: cfg.version, note: noteRaw.trim() };
"#;
    let code_exec_args = json!({
        "description": "Paginate 35-tool MCP tickets & read workspace config",
        "code": script
    })
    .to_string();

    let server = MockModelServer::start(vec![
        MockResponse::Sse(vec![
            json!({
                "choices": [{
                    "delta": {
                        "tool_calls": [{
                            "index": 0,
                            "id": "call_ce_1",
                            "function": { "name": "code_exec", "arguments": code_exec_args }
                        }]
                    },
                    "finish_reason": "tool_calls"
                }]
            })
            .to_string(),
            "[DONE]".into(),
        ]),
        MockResponse::Sse(vec![
            json!({
                "choices": [{
                    "delta": { "content": "Summary: 5 P0 tickets, version 2.4.0" },
                    "finish_reason": "stop"
                }]
            })
            .to_string(),
            "[DONE]".into(),
        ]),
    ]);

    let mut config = test_run_config(&state, &server.base_url);
    config.conversation_id = "conv_ce_loop_e2e".into();
    config.tool_conversation_id = tool_conv_id.into();
    config.tools = tools;
    config.settings.chat_tools.approval_policy = "auto".into();
    config.effective_chat_tools.approval_policy = "auto".into();

    let raw_mcp_bytes = Arc::new(AtomicUsize::new(0));
    let dispatcher = Arc::new(RealFsAndHeavyMcpDispatcher::new(
        app.clone(),
        workspace,
        Arc::clone(&raw_mcp_bytes),
    ));

    let result = run_agent_loop(config, &Arc::new(TestHost::default()), &dispatcher)
        .await
        .expect("full agent loop with code_exec must succeed");

    assert_eq!(result.content, "Summary: 5 P0 tickets, version 2.4.0");
    assert_eq!(result.tool_records.len(), 1);
    assert_eq!(result.tool_records[0].name, "code_exec");
    assert_eq!(result.tool_records[0].status, ToolCallStatus::Success);
    let sc = result.tool_records[0]
        .structured_content
        .as_ref()
        .expect("code_exec structured_content");
    assert_eq!(sc["type"], "code_exec");
    assert_eq!(sc["stats"]["totalCalls"], 13);
    let read_files = sc["touchedFiles"]["read"].as_array().unwrap();
    assert!(read_files.iter().any(|v| v == "src/config.json"));
    assert!(read_files.iter().any(|v| v == "src/notes.txt"));

    // Inspect actual HTTP wire requests sent to MockModelServer across both turns!
    let bodies = server.captured_bodies();
    assert_eq!(bodies.len(), 2, "expected exactly 2 model HTTP turns");
    let turn1: Value = serde_json::from_str(&bodies[0]).unwrap();
    let turn2: Value = serde_json::from_str(&bodies[1]).unwrap();

    // 1. KV-cache prefix stability: Turn 1 & Turn 2 wire tool declarations are byte-identical,
    //    `code_exec` is pinned right before `tool_search`/`tool_call`, ZERO 35-MCP schema bloat!
    assert_eq!(
        turn1["tools"], turn2["tools"],
        "wire tools must stay prefix-identical across turns"
    );
    let wire_names: Vec<&str> = turn1["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["function"]["name"].as_str().unwrap())
        .collect();
    let ce_pos = wire_names
        .iter()
        .position(|n| *n == "code_exec")
        .expect("code_exec mounted");
    let ts_pos = wire_names
        .iter()
        .position(|n| *n == "tool_search")
        .expect("tool_search mounted");
    let tc_pos = wire_names
        .iter()
        .position(|n| *n == "tool_call")
        .expect("tool_call mounted");
    assert!(
        ce_pos < ts_pos && ts_pos < tc_pos,
        "unexpected wire order: {wire_names:?}"
    );
    assert!(
        !wire_names.iter().any(|n| n.starts_with("mcp__tracker__")),
        "35 MCP tools must NOT bloat wire tools: {wire_names:?}"
    );
    // 2. Zero extra `<code_exec_guide>` system prompt section!
    let system_text = turn1["messages"][0]["content"].as_str().unwrap_or("");
    assert!(
        !system_text.contains("code_exec"),
        "system prompt must not inject extra code_exec section: {system_text}"
    );

    // 3. Turn 2 tool message contains compact filtered JSON + `<sub_calls_ledger count="13"` (<2KB vs >120KB raw)!
    let tool_msg = turn2["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "tool" && m["tool_call_id"] == "call_ce_1")
        .expect("Turn 2 must carry code_exec tool result");
    let tool_content = tool_msg["content"].as_str().unwrap();
    let summary_part = tool_content.split("\n\n<sub_calls_ledger").next().unwrap();
    let parsed_summary: Value = serde_json::from_str(summary_part).unwrap();
    assert_eq!(
        parsed_summary,
        json!({
            "p0": ["KIV-100", "KIV-200", "KIV-300", "KIV-400", "KIV-500"],
            "version": "2.4.0",
            "note": "release-check=green"
        })
    );
    assert!(tool_content.contains("<sub_calls_ledger count=\"13\" failed=\"0\""));
    assert!(
        summary_part.len() < 512,
        "filtered payload sent to Turn 2 must be <512 bytes (got {})",
        summary_part.len()
    );

    let wire_tools_bytes = serde_json::to_string(&turn1["tools"]).unwrap().len();
    let total_raw_mcp_bytes = raw_mcp_bytes.load(Ordering::SeqCst);
    assert!(
        total_raw_mcp_bytes > 100_000,
        "expected >100KB raw paginated MCP output"
    );
    let mcp_context_reduction_pct =
        (1.0 - (tool_content.len() as f64 / total_raw_mcp_bytes as f64)) * 100.0;
    assert!(
        mcp_context_reduction_pct > 98.0,
        "expected >98% context reduction on 10-page MCP output, got {mcp_context_reduction_pct:.2}%"
    );
    println!(
        "[code_exec metrics] tool_search_compact: {}B vs {}B ({:.1}% reduction) | wire_tools: {}B vs {}B raw ({:.1}% reduction) | heavy_mcp_payload: {}B (incl. ledger) vs {}B raw ({:.2}% reduction)",
        compact_search_out.len(),
        raw_10_mcp_json_bytes,
        tool_search_reduction_pct,
        wire_tools_bytes,
        raw_all_schemas_bytes,
        (1.0 - (wire_tools_bytes as f64 / raw_all_schemas_bytes as f64)) * 100.0,
        tool_content.len(),
        total_raw_mcp_bytes,
        mcp_context_reduction_pct,
    );
}

#[tokio::test]
async fn code_exec_full_agent_loop_mid_script_user_steer_handoff() {
    crate::host_wiring::install_all_hosts();

    struct SteerInjectingDispatcher {
        host: Arc<TestHost>,
        calls: AtomicUsize,
    }
    impl ToolExecutor for SteerInjectingDispatcher {
        fn call<'a>(
            &'a self,
            _progress: &'a crate::chat::agent::execute::ToolProgress,
            _ctx: &'a ToolExecutionContext<'a>,
            tool: &'a ChatToolDefinition,
            arguments: Value,
        ) -> crate::chat::agent::execute::ToolExecutorFuture<'a> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
            if n == 3 {
                // Inject live user steering message mid-script right after sub-call #3!
                let msg = SteeringMessage::new(
                    "steer_mid_script".into(),
                    "URGENT_STEER: stop reading files and switch to module B",
                )
                .unwrap();
                assert_eq!(
                    self.host.submit(InputKind::Steer, msg),
                    InputAdmission::Accepted
                );
            }
            Box::pin(async move {
                crate::chat::tool_output::from_mcp(
                    tool,
                    McpToolCallResult {
                        content: format!("file_body_{n}:{}", arguments["path"]),
                        is_error: false,
                        raw: Value::Null,
                        artifacts: Vec::new(),
                        structured_content: None,
                        follow_up_user_messages: Vec::new(),
                    },
                )
            })
        }
    }

    let script = r#"
const collected = [];
for (let i = 1; i <= 10; i++) {
  const txt = await tools.read({ path: "mod_a_" + i + ".txt" });
  collected.push(txt);
  console.log("read", i);
}
return collected;
"#;
    let args = json!({
        "description": "Scan 10 module A files",
        "code": script
    })
    .to_string();

    let server = MockModelServer::start(vec![
        MockResponse::Sse(vec![
            json!({
                "choices": [{
                    "delta": {
                        "tool_calls": [{
                            "index": 0,
                            "id": "call_ce_steer",
                            "function": { "name": "code_exec", "arguments": args }
                        }]
                    },
                    "finish_reason": "tool_calls"
                }]
            })
            .to_string(),
            "[DONE]".into(),
        ]),
        MockResponse::Sse(vec![
            json!({
                "choices": [{
                    "delta": { "content": "Switched to module B as instructed." },
                    "finish_reason": "stop"
                }]
            })
            .to_string(),
            "[DONE]".into(),
        ]),
    ]);

    let state = test_app_state();
    let mut config = test_run_config(&state, &server.base_url);
    config.conversation_id = "conv_ce_loop_steer".into();
    config.tools = vec![
        native_read_file_tool(),
        native_write_file_tool(),
        native_glob_files_tool(),
    ];
    crate::chat::code_exec::maybe_mount_tool(&mut config.tools, true, false, false, false);
    config.settings.chat_tools.approval_policy = "auto".into();
    config.effective_chat_tools.approval_policy = "auto".into();

    let host = Arc::new(TestHost::default());
    let dispatcher = Arc::new(SteerInjectingDispatcher {
        host: Arc::clone(&host),
        calls: AtomicUsize::new(0),
    });

    let result = run_agent_loop(config, &host, &dispatcher)
        .await
        .expect("agent loop must recover cleanly after mid-script steer");

    assert_eq!(
        dispatcher.calls.load(Ordering::SeqCst),
        3,
        "code_exec must stop dispatching right after sub-call #3 once steer arrives"
    );
    assert_eq!(result.content, "Switched to module B as instructed.");
    // Timeline projects BOTH the interrupted `code_exec` record AND the injected `user_steer` bubble!
    assert_eq!(result.tool_records.len(), 2);
    assert_eq!(result.tool_records[0].name, "code_exec");
    assert_eq!(result.tool_records[0].status, ToolCallStatus::Success);
    assert_eq!(
        result.tool_records[0].structured_content.as_ref().unwrap()["steerInterrupted"],
        true
    );
    assert_eq!(result.tool_records[1].name, "user_steer");
    assert!(result.tool_records[1]
        .arguments
        .contains("URGENT_STEER: stop reading files and switch to module B"));

    // Verify Turn 2 HTTP request carries BOTH the `<sub_calls_ledger count="3">` tool result
    // AND the intact user steering message dequeued by `run_agent_loop`!
    let bodies = server.captured_bodies();
    assert_eq!(bodies.len(), 2);
    let turn2: Value = serde_json::from_str(&bodies[1]).unwrap();
    let messages = turn2["messages"].as_array().unwrap();
    let tool_msg = messages
        .iter()
        .find(|m| m["role"] == "tool" && m["tool_call_id"] == "call_ce_steer")
        .expect("Turn 2 must contain code_exec tool result");
    let tool_text = tool_msg["content"].as_str().unwrap();
    assert!(
        tool_text.contains("<sub_calls_ledger count=\"3\""),
        "{tool_text}"
    );
    assert!(tool_text.contains("steering message"), "{tool_text}");

    let steer_injected = messages.iter().any(|m| {
        m["role"] == "user"
            && m["content"].as_str().is_some_and(|c| {
                c.contains("URGENT_STEER: stop reading files and switch to module B")
            })
    });
    assert!(
        steer_injected,
        "run_agent_loop must dequeue the non-destructively peeked steering message into Turn 2 HTTP request: {messages:?}"
    );
}

#[tokio::test]
async fn code_exec_full_agent_loop_mid_script_cancel_records_cancelled_status_and_touched_files() {
    crate::host_wiring::install_all_hosts();

    struct CancelMidScriptDispatcher {
        host: Arc<TestHost>,
    }
    impl ToolExecutor for CancelMidScriptDispatcher {
        fn call<'a>(
            &'a self,
            _progress: &'a crate::chat::agent::execute::ToolProgress,
            _ctx: &'a ToolExecutionContext<'a>,
            tool: &'a ChatToolDefinition,
            arguments: Value,
        ) -> crate::chat::agent::execute::ToolExecutorFuture<'a> {
            let host = Arc::clone(&self.host);
            Box::pin(async move {
                if tool.name == "write" {
                    return crate::chat::tool_output::from_mcp(
                        tool,
                        McpToolCallResult {
                            content: "written".into(),
                            is_error: false,
                            raw: Value::Null,
                            artifacts: Vec::new(),
                            structured_content: Some(json!({
                                "ok": true,
                                "files": [{ "path": arguments["path"], "operation": "write" }]
                            })),
                            follow_up_user_messages: Vec::new(),
                        },
                    );
                }
                // Cancel mid-script during the second (slow) call.
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                    host.stop();
                });
                tokio::time::sleep(Duration::from_secs(5)).await;
                crate::chat::tool_output::from_mcp(
                    tool,
                    McpToolCallResult {
                        content: "should_not_finish".into(),
                        is_error: false,
                        raw: Value::Null,
                        artifacts: Vec::new(),
                        structured_content: None,
                        follow_up_user_messages: Vec::new(),
                    },
                )
            })
        }
    }

    let script = r#"
await tools.write({ path: "src/partial_loop.rs", content: "pub fn ok() {}" });
await tools.read({ path: "slow_abort.txt" });
return "done";
"#;
    let args = json!({
        "description": "Write then cancel mid-script",
        "code": script
    })
    .to_string();

    let server = MockModelServer::start(vec![MockResponse::Sse(vec![
        json!({
            "choices": [{
                "delta": {
                    "tool_calls": [{
                        "index": 0,
                        "id": "call_ce_cancel",
                        "function": { "name": "code_exec", "arguments": args }
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        })
        .to_string(),
        "[DONE]".into(),
    ])]);

    let state = test_app_state();
    let mut config = test_run_config(&state, &server.base_url);
    config.conversation_id = "conv_ce_loop_cancel".into();
    config.tools = vec![
        native_read_file_tool(),
        native_write_file_tool(),
        native_glob_files_tool(),
    ];
    crate::chat::code_exec::maybe_mount_tool(&mut config.tools, true, false, false, false);
    config.settings.chat_tools.approval_policy = "auto".into();
    config.effective_chat_tools.approval_policy = "auto".into();

    let host = Arc::new(TestHost::default());
    let dispatcher = Arc::new(CancelMidScriptDispatcher {
        host: Arc::clone(&host),
    });

    let started = std::time::Instant::now();
    let result = run_agent_loop(config, &host, &dispatcher)
        .await
        .expect("cancelled agent loop must return partial PresentedRunResult");

    assert!(
        started.elapsed() < Duration::from_secs(2),
        "cancel should abort slow native call promptly: {:?}",
        started.elapsed()
    );
    assert_eq!(result.stream_outcome, "cancelled");
    assert_eq!(
        server.captured_bodies().len(),
        1,
        "must not start Turn 2 after cancel"
    );
    assert_eq!(result.tool_records.len(), 1);
    let rec = &result.tool_records[0];
    assert_eq!(rec.name, "code_exec");
    assert_eq!(
        rec.status,
        ToolCallStatus::Cancelled,
        "mid-script cancel MUST record ToolCallStatus::Cancelled (never Error!)"
    );
    let sc = rec
        .structured_content
        .as_ref()
        .expect("cancelled code_exec preserves structured_content");
    assert_eq!(sc["cancelled"], true);
    assert_eq!(
        sc["touchedFiles"]["modified"],
        json!(["src/partial_loop.rs"])
    );
    let preview_or_api = rec.result_preview.as_deref().unwrap_or("");
    let has_ledger = preview_or_api.contains("<sub_calls_ledger")
        || result.api_messages.iter().any(|m| {
            m["role"] == "tool"
                && m["content"]
                    .as_str()
                    .is_some_and(|c| c.contains("<sub_calls_ledger"))
        });
    assert!(
        has_ledger,
        "cancelled code_exec must preserve <sub_calls_ledger> (preview={preview_or_api:?})"
    );
}

#[cfg(target_os = "windows")]
#[test]
#[ignore = "requires configured provider; exercises live code_exec orchestration across real files and 10-page deferred MCP"]
fn live_code_exec_proactively_batches_paginated_mcp_and_files() {
    crate::host_wiring::install_all_hosts();
    let path = std::env::var("KIVIO_TOOL_LIVE_SETTINGS").expect("set KIVIO_TOOL_LIVE_SETTINGS");
    let value: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    let settings: Settings =
        serde_json::from_value(value.get("settings").unwrap_or(&value).clone()).unwrap();
    let chat = &settings.default_models.chat;
    let provider_id =
        std::env::var("KIVIO_TOOL_LIVE_PROVIDER").unwrap_or_else(|_| chat.provider_id.clone());
    let provider = settings
        .get_provider(&provider_id)
        .expect("configured provider")
        .clone();
    let model = std::env::var("KIVIO_TOOL_LIVE_MODEL").unwrap_or_else(|_| chat.model.clone());
    assert!(provider.authentication_ready());

    let dir = tempfile::tempdir().unwrap();
    let workdir = dir.path().join("workspace");
    std::fs::create_dir_all(workdir.join("src")).unwrap();
    for (idx, lines) in [(1, 10), (2, 45), (3, 18), (4, 80), (5, 25), (6, 60)] {
        let mut body = format!("// module {idx}\n");
        for fn_i in 0..idx {
            body.push_str(&format!(
                "export function fn_{idx}_{fn_i}() {{ return {fn_i}; }}\n"
            ));
        }
        for pad in 0..lines {
            body.push_str(&format!("const pad_{pad} = {pad};\n"));
        }
        std::fs::write(workdir.join("src").join(format!("mod_{idx}.ts")), body).unwrap();
    }

    let app = crate::host::AppHandle::new(dir.path().to_path_buf());
    app.manage(test_app_state());
    let state = app.state::<AppState>();
    crate::state::update_settings_in_memory(&state, |s| {
        s.chat_tools.native_tools.working_directory = workdir.to_string_lossy().into_owned();
        Ok(())
    })
    .unwrap();
    let raw_mcp_bytes = Arc::new(AtomicUsize::new(0));
    let workspace = NativeToolWorkspace::project(
        "proj_live_ce".into(),
        "Live Code Exec".into(),
        Some(workdir.to_string_lossy().into_owned()),
    );
    let dispatcher = Arc::new(RealFsAndHeavyMcpDispatcher::new(
        app.clone(),
        workspace,
        Arc::clone(&raw_mcp_bytes),
    ));

    let mut tools = build_heavy_35_mcp_toolset();
    tools.push(crate::mcp::types::native_run_command_tool());
    // Attach MCP output_schema on `list_tickets` to mirror MCP 2025-11-25 servers.
    if let Some(lt) = tools.iter_mut().find(|t| t.name == "list_tickets") {
        lt.output_schema = Some(json!({
            "type": "object",
            "properties": {
                "page": { "type": "integer" },
                "hasMore": { "type": "boolean" },
                "items": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "id": { "type": "string" },
                            "priority": { "type": "string" },
                            "status": { "type": "string" }
                        }
                    }
                }
            },
            "required": ["page", "hasMore", "items"]
        }));
    }
    crate::chat::code_exec::maybe_mount_tool(&mut tools, true, false, false, false);
    crate::chat::tool_on_demand::configure_tools(&mut tools, true);

    crate::host::async_runtime::block_on(async {
        let mut config = test_run_config(&state, &provider.base_url);
        config.tool_conversation_id = "auto_live_code_exec_e2e".into();
        config.provider = provider;
        config.model = model.clone();
        config.tools = tools;
        config.settings.chat_tools.approval_policy = "auto".into();
        config.effective_chat_tools.approval_policy = "auto".into();
        config.max_output_tokens = 2048;
        let mut context = format!("Working directory: {}", workdir.display());
        crate::chat::tool_on_demand::update_prompt(&mut context, &config.tools);
        config.runtime_context = Some(context);
        config.runtime_messages = vec![
            json!({
                "role": "system",
                "content": "You are Kivio Agent. Use available tools efficiently to answer the user accurately."
            }),
            json!({
                "role": "user",
                "content": "Do two things concisely: (1) Scan all `.ts` files under `src/`, report the top 2 files by line count along with their `export function` counts; (2) Fetch ALL pages of Tracker tickets (until `hasMore` is false) and list every `P0` ticket ID."
            }),
        ];

        let result = tokio::time::timeout(
            Duration::from_secs(120),
            run_agent_loop(config, &Arc::new(TestHost::default()), &dispatcher),
        )
        .await
        .expect("live code_exec check exceeded 120 seconds")
        .expect("live code_exec run failed");

        println!("LIVE_CE_MODEL {model}");
        for record in &result.tool_records {
            println!(
                "LIVE_CE_TOOL source={} server={:?} name={} status={:?} dur={:?}ms args_len={}",
                record.source,
                record.server_id,
                record.name,
                record.status,
                record.duration_ms,
                record.arguments.len()
            );
            if record.name == "code_exec" {
                println!("  CODE_EXEC_SC: {:?}", record.structured_content);
                if record.status != ToolCallStatus::Success {
                    println!("  CODE_EXEC_ERR: {:?}", record.error);
                    println!("  CODE_EXEC_PREVIEW: {:?}", record.result_preview);
                }
            }
        }
        println!("LIVE_CE_FINAL {}", result.content);

        assert!(
            result
                .tool_records
                .iter()
                .any(|r| r.name == "code_exec" && r.status == ToolCallStatus::Success),
            "expected model to proactively use `code_exec` and succeed; records: {:?}",
            result
                .tool_records
                .iter()
                .map(|r| (&r.name, &r.status))
                .collect::<Vec<_>>()
        );
        for expected in [
            "mod_4.ts", "mod_6.ts", "KIV-100", "KIV-200", "KIV-300", "KIV-400", "KIV-500",
        ] {
            assert!(
                result.content.contains(expected),
                "final answer missing `{expected}`: {}",
                result.content
            );
        }
    });
}
