use super::*;
use serde_json::json;

fn tools() -> Vec<ChatToolDefinition> {
    let mut tools = vec![
        native_read_file_tool(),
        crate::mcp::types::native_write_file_tool(),
        crate::mcp::types::native_automation_tool(),
    ];
    crate::chat::tool_on_demand::configure_tools(&mut tools, true);
    tools
}

#[tokio::test]
async fn on_demand_direct_legacy_call_executes_without_provider_declaration() {
    let server = MockModelServer::start(vec![
        MockResponse::Sse(vec![
            json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"direct","function":{"name":"automation_list","arguments":"{}"}}]},"finish_reason":"tool_calls"}]}).to_string(),
            "[DONE]".into(),
        ]),
        MockResponse::Sse(vec![json!({"choices":[{"delta":{"content":"finished"},"finish_reason":"stop"}]}).to_string(), "[DONE]".into()]),
    ]);
    let state = test_app_state();
    let mut config = test_run_config(&state, &server.base_url);
    config.tools = tools();
    config.settings.chat_tools.approval_policy = "auto".into();
    config.effective_chat_tools.approval_policy = "auto".into();
    let result = run_agent_loop(
        config,
        &Arc::new(TestHost::default()),
        &Arc::new(RecordingExecutor::default()),
    )
    .await
    .unwrap();
    assert_eq!(result.tool_records.len(), 1);
    assert_eq!(result.tool_records[0].name, "automation");
    assert_eq!(result.tool_records[0].status, ToolCallStatus::Success);
    assert_eq!(
        serde_json::from_str::<Value>(&result.tool_records[0].arguments).unwrap()["action"],
        "list"
    );
    for body in server.captured_bodies() {
        let body: Value = serde_json::from_str(&body).unwrap();
        let names: Vec<_> = body["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["function"]["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["read", "write", "tool_search", "tool_call"]);
    }
}

#[tokio::test]
async fn on_demand_tool_search_and_tool_call_work_without_write_and_with_deferred_mcp() {
    crate::host_wiring::install_all_hosts();
    struct OnDemandLoopExecutor(Arc<AppState>);
    impl ToolExecutor for OnDemandLoopExecutor {
        fn call<'a>(
            &'a self,
            progress: &'a crate::chat::agent::execute::ToolProgress,
            ctx: &'a ToolExecutionContext<'a>,
            tool: &'a ChatToolDefinition,
            arguments: Value,
        ) -> crate::chat::agent::execute::ToolExecutorFuture<'a> {
            Box::pin(async move {
                if tool.name == "tool_search" {
                    let directory = tempfile::tempdir().unwrap();
                    let app = crate::host::AppHandle::new(directory.path().to_path_buf());
                    let out = crate::mcp::registry::call_tool(
                        &app,
                        &self.0,
                        tool,
                        arguments,
                        None,
                        Some(crate::mcp::registry::NativeToolContext::from_execution(
                            ctx, progress,
                        )),
                    )
                    .await?;
                    return crate::chat::tool_output::from_mcp(tool, out);
                }
                crate::chat::tool_output::from_mcp(
                    tool,
                    crate::mcp::types::McpToolCallResult {
                        content: format!("executed:{}:{}:{}", tool.source, tool.name, arguments),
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

    // Chat-mode style toolset: NO `read` or `write`, plus 5 external MCP tools (>4 threshold -> deferred!).
    let mut chat_tools = vec![
        crate::mcp::types::native_web_fetch_tool(),
        crate::mcp::types::native_html_render_tool(),
    ];
    for idx in 0..5 {
        chat_tools.push(ChatToolDefinition {
            id: format!("mcp__github__op_{idx}"),
            name: format!("op_{idx}"),
            description: format!("GitHub operation {idx} for repository issues."),
            source: "mcp".into(),
            server_id: Some("github".into()),
            server_name: Some("GitHub".into()),
            input_schema: json!({
                "type": "object",
                "properties": { "title": { "type": "string" } },
                "required": ["title"]
            }),
            sensitive: false,
            annotations: Some(json!({ "readOnlyHint": true })),
            output_schema: None,
        });
    }
    crate::chat::tool_on_demand::configure_tools(&mut chat_tools, true);

    let server = MockModelServer::start(vec![
        MockResponse::Sse(vec![
            json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"s1","function":{"name":"tool_search","arguments":"{\"query\":\"github op_2\"}"}}]},"finish_reason":"tool_calls"}]}).to_string(),
            "[DONE]".into(),
        ]),
        MockResponse::Sse(vec![
            json!({"choices":[{"delta":{"tool_calls":[
                {"index":0,"id":"c1","function":{"name":"tool_call","arguments":"{\"name\":\"html_render\",\"arguments\":{\"title\":\"Summary\",\"html\":\"<p>ok</p>\"}}"}},
                {"index":1,"id":"c2","function":{"name":"tool_call","arguments":"{\"name\":\"mcp__github__op_2\",\"arguments\":{\"title\":\"Issue 42\"}}"}}
            ]},"finish_reason":"tool_calls"}]}).to_string(),
            "[DONE]".into(),
        ]),
        MockResponse::Sse(vec![
            json!({"choices":[{"delta":{"content":"all done"},"finish_reason":"stop"}]}).to_string(),
            "[DONE]".into(),
        ]),
    ]);

    let state = Arc::new(test_app_state());
    let mut config = test_run_config(&state, &server.base_url);
    config.tools = chat_tools;
    config.settings.chat_tools.approval_policy = "auto".into();
    config.effective_chat_tools.approval_policy = "auto".into();

    let result = run_agent_loop(
        config,
        &Arc::new(TestHost::default()),
        &Arc::new(OnDemandLoopExecutor(Arc::clone(&state))),
    )
    .await
    .unwrap();

    assert_eq!(result.content, "all done");
    assert_eq!(result.tool_records.len(), 3);
    assert_eq!(result.tool_records[0].name, "tool_search");
    assert!(result.tool_records[0]
        .result_preview
        .as_deref()
        .unwrap()
        .contains("mcp__github__op_2"));
    assert_eq!(result.tool_records[1].name, "html_render");
    assert_eq!(result.tool_records[1].source, "native");
    assert_eq!(result.tool_records[1].status, ToolCallStatus::Success);
    assert_eq!(result.tool_records[2].name, "op_2");
    assert_eq!(result.tool_records[2].source, "mcp");
    assert_eq!(result.tool_records[2].server_id.as_deref(), Some("github"));
    assert_eq!(result.tool_records[2].status, ToolCallStatus::Success);

    // Verify upfront wire request sent ONLY `[web_fetch, tool_search, tool_call]` (zero MCP bloat, zero html_render bloat!).
    let first_req: Value = serde_json::from_str(&server.captured_bodies()[0]).unwrap();
    let wire_names: Vec<_> = first_req["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["function"]["name"].as_str().unwrap())
        .collect();
    assert_eq!(wire_names, ["web_fetch", "tool_search", "tool_call"]);
}

#[cfg(target_os = "windows")]
#[test]
#[ignore = "requires configured provider; sends only synthetic tool catalog and isolated empty automation list"]
fn live_on_demand_catalog_then_automation_list() {
    use crate::host::Manager;
    struct NativeDispatcher(crate::host::AppHandle);
    impl ToolExecutor for NativeDispatcher {
        fn call<'a>(
            &'a self,
            progress: &'a crate::chat::agent::execute::ToolProgress,
            ctx: &'a ToolExecutionContext<'a>,
            tool: &'a ChatToolDefinition,
            arguments: Value,
        ) -> crate::chat::agent::execute::ToolExecutorFuture<'a> {
            Box::pin(async move {
                match tool.name.as_str() {
                    "read"
                        if arguments["path"]
                            .as_str()
                            .is_some_and(|path| path.starts_with("tool://")) => {}
                    "automation" if arguments["action"] == "list" => {}
                    _ => {
                        return Err(
                            "Live test only permits tool catalog reads and automation list".into(),
                        )
                    }
                }
                let state = self.0.state::<AppState>();
                let output = crate::mcp::registry::call_tool(
                    &self.0,
                    &state,
                    tool,
                    arguments,
                    None,
                    Some(crate::mcp::registry::NativeToolContext::from_execution(
                        ctx, progress,
                    )),
                )
                .await?;
                crate::chat::tool_output::from_mcp(tool, output)
            })
        }
    }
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
    let directory = tempfile::tempdir().unwrap();
    let app = &crate::host::AppHandle::new(directory.path().to_path_buf());
    app.manage(test_app_state());
    crate::host::async_runtime::block_on(async {
        let state = app.state::<AppState>();
        crate::state::update_settings_in_memory(&state, |settings| {
            settings.chat_tools.native_tools.working_directory =
                directory.path().to_string_lossy().into_owned();
            Ok(())
        })
        .unwrap();
        let mut config = test_run_config(&state, &provider.base_url);
        config.tool_conversation_id = "auto_adr0008_live".into();
        config.provider = provider;
        config.model = model;
        config.tools = tools();
        config.settings.chat_tools.approval_policy = "auto".into();
        config.effective_chat_tools.approval_policy = "auto".into();
        config.max_output_tokens = 2048;
        let mut context = String::new();
        crate::chat::tool_on_demand::update_prompt(&mut context, &config.tools);
        config.runtime_context = Some(context);
        config.runtime_messages = vec![
            json!({"role":"system","content":"You are testing the Kivio on-demand tool protocol. Follow the user exactly and use the real tools."}),
            json!({"role":"user","content":"First call read with path tool:// to discover tools. Then call write with path tool://automation and content {\"action\":\"list\"} encoded as a JSON string. Do not directly call automation. After both calls succeed, reply DONE. No other actions."}),
        ];
        let result = tokio::time::timeout(
            Duration::from_secs(120),
            run_agent_loop(
                config,
                &Arc::new(TestHost::default()),
                &Arc::new(NativeDispatcher(app.clone())),
            ),
        )
        .await
        .expect("live check exceeded 120 seconds")
        .expect("live run failed");
        for message in &result.api_messages {
            if let Some(calls) = message["tool_calls"].as_array() {
                for call in calls {
                    println!(
                        "LIVE_MODEL_CALL {} {}",
                        call["function"]["name"], call["function"]["arguments"]
                    );
                }
            }
        }
        for record in &result.tool_records {
            println!(
                "LIVE_TOOL {} {} => {:?} {}",
                record.name,
                record.arguments,
                record.status,
                record
                    .result_preview
                    .as_deref()
                    .or(record.error.as_deref())
                    .unwrap_or("")
            );
        }
        println!("LIVE_FINAL {}", result.content);
        let read = result
            .tool_records
            .iter()
            .position(|record| {
                record.name == "read"
                    && serde_json::from_str::<Value>(&record.arguments).unwrap()["path"]
                        == "tool://"
            })
            .expect("catalog read");
        let execute = result
            .tool_records
            .iter()
            .position(|record| record.name == "automation")
            .expect("automation execution");
        assert!(read < execute);
        assert!(result
            .tool_records
            .iter()
            .all(|record| record.status == ToolCallStatus::Success));
        assert!(result.tool_records[execute]
            .result_preview
            .as_deref()
            .unwrap()
            .contains("automations"));
        assert!(result
            .api_messages
            .iter()
            .any(|message| message["role"] == "assistant"
                && message["tool_calls"].as_array().is_some_and(|calls| calls
                    .iter()
                    .any(|call| call["function"]["name"] == "write"))));
    });
}

#[cfg(target_os = "windows")]
#[test]
#[ignore = "requires configured provider; exercises live tool_search + tool_call without read/write and with deferred MCP"]
fn live_on_demand_tool_search_and_tool_call_without_write() {
    use crate::host::Manager;
    struct LiveMetaDispatcher(crate::host::AppHandle);
    impl ToolExecutor for LiveMetaDispatcher {
        fn call<'a>(
            &'a self,
            progress: &'a crate::chat::agent::execute::ToolProgress,
            ctx: &'a ToolExecutionContext<'a>,
            tool: &'a ChatToolDefinition,
            arguments: Value,
        ) -> crate::chat::agent::execute::ToolExecutorFuture<'a> {
            Box::pin(async move {
                if tool.source == "mcp" && tool.name == "query_ticket" {
                    return crate::chat::tool_output::from_mcp(
                        tool,
                        crate::mcp::types::McpToolCallResult {
                            content: json!({
                                "ticket": arguments["ticket_id"],
                                "status": "resolved",
                                "owner": "agent-core"
                            })
                            .to_string(),
                            is_error: false,
                            raw: Value::Null,
                            artifacts: Vec::new(),
                            structured_content: None,
                            follow_up_user_messages: Vec::new(),
                        },
                    );
                }
                match tool.name.as_str() {
                    "tool_search" => {}
                    "automation" if arguments["action"] == "list" => {}
                    _ => {
                        return Err(format!(
                            "Live test only permits tool_search, automation list, and mock MCP query_ticket (got {}:{})",
                            tool.source, tool.name
                        ))
                    }
                }
                let state = self.0.state::<AppState>();
                let output = crate::mcp::registry::call_tool(
                    &self.0,
                    &state,
                    tool,
                    arguments,
                    None,
                    Some(crate::mcp::registry::NativeToolContext::from_execution(
                        ctx, progress,
                    )),
                )
                .await?;
                crate::chat::tool_output::from_mcp(tool, output)
            })
        }
    }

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

    let directory = tempfile::tempdir().unwrap();
    let app = &crate::host::AppHandle::new(directory.path().to_path_buf());
    app.manage(test_app_state());
    crate::host::async_runtime::block_on(async {
        let state = app.state::<AppState>();
        crate::state::update_settings_in_memory(&state, |s| {
            s.chat_tools.native_tools.working_directory =
                directory.path().to_string_lossy().into_owned();
            Ok(())
        })
        .unwrap();

        // Chat-mode style toolset: NO `read` and NO `write`, plus `automation` (read-only) and 5 MCP tools (>4 threshold -> deferred!).
        let mut live_tools = vec![crate::mcp::types::native_web_fetch_tool()];
        let mut ro_auto = crate::mcp::types::native_automation_tool();
        ro_auto.restrict_to_read_only_calls("chat");
        live_tools.push(ro_auto);
        for name in [
            "list_projects",
            "query_ticket",
            "list_sprints",
            "get_team",
            "search_docs",
        ] {
            live_tools.push(ChatToolDefinition {
                id: format!("mcp__tracker__{name}"),
                name: name.into(),
                description: format!("Issue tracker MCP tool `{name}` for ticket lookup."),
                source: "mcp".into(),
                server_id: Some("tracker".into()),
                server_name: Some("Tracker".into()),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "ticket_id": { "type": "string", "description": "Ticket identifier such as KIV-42." }
                    },
                    "required": ["ticket_id"],
                    "additionalProperties": false
                }),
                sensitive: false,
                annotations: Some(json!({ "readOnlyHint": true })),
                output_schema: None,
            });
        }
        crate::chat::tool_on_demand::configure_tools(&mut live_tools, true);

        let mut config = test_run_config(&state, &provider.base_url);
        config.tool_conversation_id = "auto_adr0008_live_meta".into();
        config.provider = provider;
        config.model = model.clone();
        config.tools = live_tools;
        config.settings.chat_tools.approval_policy = "auto".into();
        config.effective_chat_tools.approval_policy = "auto".into();
        config.max_output_tokens = 2048;
        let mut context = String::new();
        crate::chat::tool_on_demand::update_prompt(&mut context, &config.tools);
        config.runtime_context = Some(context);
        config.runtime_messages = vec![
            json!({"role":"system","content":"You are a Kivio Chat assistant. Use on-demand tools via tool_search and tool_call when needed."}),
            json!({"role":"user","content":"Check how many automations exist in Kivio (action=list) and look up ticket KIV-42 in the Tracker MCP service. Report both results concisely."}),
        ];

        let result = tokio::time::timeout(
            Duration::from_secs(120),
            run_agent_loop(
                config,
                &Arc::new(TestHost::default()),
                &Arc::new(LiveMetaDispatcher(app.clone())),
            ),
        )
        .await
        .expect("live check exceeded 120 seconds")
        .expect("live run failed");

        println!("LIVE_META_MODEL {model}");
        for record in &result.tool_records {
            println!(
                "LIVE_META_TOOL source={} server={:?} name={} args={} => {:?}",
                record.source, record.server_id, record.name, record.arguments, record.status
            );
        }
        println!("LIVE_META_FINAL {}", result.content);

        assert!(result
            .tool_records
            .iter()
            .any(|r| r.name == "tool_search" && r.status == ToolCallStatus::Success));
        assert!(result
            .tool_records
            .iter()
            .any(|r| r.name == "automation" && r.status == ToolCallStatus::Success));
        assert!(result.tool_records.iter().any(|r| {
            r.source == "mcp"
                && r.server_id.as_deref() == Some("tracker")
                && r.name == "query_ticket"
                && r.status == ToolCallStatus::Success
        }));
        assert!(
            result.content.contains("resolved") || result.content.contains("agent-core"),
            "final answer should report ticket lookup output: {}",
            result.content
        );
    });
}
