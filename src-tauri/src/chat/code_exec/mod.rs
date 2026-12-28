//! Native Code Mode (`code_exec`) coordinator for Kivio's built-in Agent runtime.
//!
//! Runs plain ES2023 JavaScript inside an isolated QuickJS-NG sandbox (`engine.rs`)
//! and dispatches `await tools.<name>(args)` sub-calls through the exact same
//! `before_tool_call` -> `dispatcher.call` -> `after_tool_call` security, approval,
//! policy, hook, and redaction pipeline as top-level tool calls — with zero bypasses.

pub(super) mod engine;

#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use parking_lot::Mutex as SyncMutex;
use serde_json::{json, Value};
use tokio::sync::Mutex as AsyncMutex;
use tokio::task::JoinSet;

use crate::bots::vault::VaultRedactions;
use crate::chat::agent::content::{AgentToolCall, AgentToolStatus, InputKind};
use crate::chat::agent::execute::{
    AgentToolOutput, ToolExecutionContext as CoreToolExecutionContext, ToolInvocation,
    ToolPreparation, ToolProgress,
};
use crate::chat::agent::host::{AgentHost, AgentHostFuture};
use crate::chat::ask_user;
use crate::chat::model::{ModelMessage, PendingToolCall};
use crate::chat::tool_runtime::{
    after_tool_call_inner, before_tool_call_inner, redact_vault_secrets, ApplicationHost,
    ApplicationToolExecutor, ToolExecutionContext,
};
use crate::chat::tools::ToolOutput;
use crate::mcp::types::{ChatToolArtifact, ChatToolDefinition, TOOL_CALL_NAME, TOOL_SEARCH_NAME};
use crate::native_tools::{BackgroundCommandStatus, ShellToolOutcome};

use self::engine::{
    spawn_vm, ApprovalClockPauser, EngineConfig, ScriptResult, VmRequest, VmResponse,
    MAX_CPU_TIME_MS, MAX_FFI_VALUE_BYTES, VM_HEAP_LIMIT_BYTES, VM_STACK_LIMIT_BYTES,
};

pub(crate) const CODE_EXEC_NAME: &str = "code_exec";
pub(crate) const APPROVAL_SCRIPT_DESCRIPTION_KEY: &str = "kivioCodeExecDescription";

const DEFAULT_WALL_TIMEOUT_MS: u64 = 120_000;
const MIN_WALL_TIMEOUT_MS: u64 = 100;
const MAX_WALL_TIMEOUT_MS: u64 = 600_000;
const MAX_SUB_CALLS_PER_SCRIPT: usize = 64;
const MAX_SUB_CALLS_PER_MINUTE: usize = 240;
const MAX_PARALLEL_SUB_CALLS: usize = 8;
const MAX_SINGLE_INGRESS_BYTES: usize = MAX_FFI_VALUE_BYTES; // 512 KiB
const MAX_CUMULATIVE_INGRESS_BYTES: usize = 4 * 1024 * 1024; // 4 MiB
const MAX_BASH_OFFLOAD_READ_BYTES: usize = 256 * 1024; // 256 KiB
const MAX_CONSECUTIVE_IDENTICAL_FAILURES: u32 = 3;
const MAX_VISIBLE_SUB_CALLS: usize = 32;
const MAX_BUBBLED_FOLLOW_UP_MESSAGES: usize = 6;
const MCP_CANCEL_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);
const PROGRESS_THROTTLE: Duration = Duration::from_millis(150);
const RATE_LIMIT_WINDOW: Duration = Duration::from_secs(60);
const MAX_RATE_LIMIT_BUCKETS: usize = 256;

static CONVERSATION_SUBCALL_RATES: LazyLock<SyncMutex<HashMap<String, VecDeque<Instant>>>> =
    LazyLock::new(|| SyncMutex::new(HashMap::new()));

/// Tool definition for Kivio's native `code_exec` tool.
///
/// Description is intentionally 6 concise lines, positive-scenario-first with a light
/// direct-call guardrail for 1-2 simple calls; no extra system prompt section is injected.
pub(crate) fn native_code_exec_tool() -> ChatToolDefinition {
    ChatToolDefinition {
        id: "native__code_exec".to_string(),
        name: CODE_EXEC_NAME.to_string(),
        description: "\
Prefer this tool to run >=3 chained/parallel tool calls, loops/pagination, or filter/aggregate large (>10KB) outputs in one turn instead of multiple back-and-forth rounds.
Great for batching `tools.glob` + parallel `tools.read`, multi-query `tools.web_search`/`tools.web_fetch`, `tools.knowledge_search`, or MCP queries; for 1-2 simple calls or a single edit, invoke those tools directly.
Runs ES2023 JavaScript in an isolated sandbox (no direct fs/fetch/timers; type-only TS annotations are stripped) with `Promise.all` support.
Invoke any available tool via `await tools.<name>(args)` or `await tools[\"exact\"](args)` and `return` a concise final result (or `console.log`).
Return shapes: `read` -> raw string; `glob` -> `{matches:[{path}], truncated}`; `grep` -> `{matches:[{path,line,text}], files?}`; `web_search` -> `{queries, citations:[{title,url,snippet}]}`; `knowledge_search` -> `{hits}`; `bash` -> `{output, exit_code, truncated}`; other JSON/MCP tools -> parsed object/array.
Discover on-demand/MCP tool signatures via `await tools.tool_search({query})` (or top-level `tool_search`)."
            .to_string(),
        source: "native".to_string(),
        server_id: None,
        server_name: None,
        input_schema: json!({
            "type": "object",
            "properties": {
                "description": {
                    "type": "string",
                    "description": "Short human-readable summary of what this script does (shown in UI and approval prompts)."
                },
                "code": {
                    "type": "string",
                    "description": "Plain ES2023 async JavaScript body using `await tools.<name>(args)` and `return value`."
                },
                "timeout_ms": {
                    "type": "integer",
                    "description": "Optional wall-clock timeout in ms (default 120000, max 600000; paused during user approval)."
                }
            },
            "required": ["description", "code"],
            "additionalProperties": false
        }),
        sensitive: false,
        annotations: None,
        output_schema: None,
    }
}

/// Single authoritative predicate deciding whether `tool` may be invoked inside `code_exec`
/// and advertised by inner `tools.tool_search` (v4 spec §4 Hard Inner Denylist).
pub(crate) fn is_callable_in_code_exec(tool: &ChatToolDefinition) -> bool {
    if tool.source != "native" {
        return true;
    }
    let canonical = crate::mcp::types::canonical_tool_name(&tool.name);
    !is_inner_denylisted_name(&tool.name) && !is_inner_denylisted_name(canonical)
}

fn is_inner_denylisted_name(name: &str) -> bool {
    if name.starts_with("kivio_thread_")
        || name.starts_with("todo_")
        || name.starts_with("automation_")
        || name.starts_with("schedule_")
    {
        return true;
    }
    matches!(
        name,
        CODE_EXEC_NAME
            | TOOL_CALL_NAME
            | "ask_user"
            | "todo"
            | "todo_write"
            | "save_plan"
            | "save_assistant"
            | "html_render"
            | "html_preview"
            | "kivio_configure"
            | "schedule"
            | "automation"
            | "bot_items"
            | "bot_memory_forget"
            | "memory_modify"
            | "task"
            | "wait"
            | "delegate_task"
            | "create_threads"
            | "task_cancel"
            | "task_status"
            | "orchestrator_capabilities"
            | "kivio_pending_request"
            | "kivio_submit_output"
            | "bot_send"
            | "complete_goal"
            | "goal_complete"
            | "block_goal"
            | "goal_blocked"
            | "wait_goal"
            | "goal_wait"
            | "init_goal_criteria"
            | "initialize_goal_criteria"
            | "report_goal_progress"
    )
}

/// Mounts `code_exec` at the stable KV-cache prefix boundary (immediately before
/// `tool_search`/`tool_call` and volatile tail tools) when enabled and eligible.
pub(crate) fn maybe_mount_tool(
    tools: &mut Vec<ChatToolDefinition>,
    code_mode_enabled: bool,
    chat_mode: bool,
    builder_mode: bool,
    is_bot_kickoff: bool,
) {
    tools.retain(|tool| !(tool.source == "native" && tool.name == CODE_EXEC_NAME));
    if !code_mode_enabled || chat_mode || builder_mode || is_bot_kickoff {
        return;
    }
    let callable_count = tools.iter().filter(|t| is_callable_in_code_exec(t)).count();
    if callable_count < 3 {
        return;
    }
    let insert_at = tools
        .iter()
        .position(|tool| {
            crate::chat::tool_on_demand::is_volatile_tail_tool(tool)
                || (tool.source == "native"
                    && matches!(tool.name.as_str(), TOOL_SEARCH_NAME | TOOL_CALL_NAME))
        })
        .unwrap_or(tools.len());
    tools.insert(insert_at, native_code_exec_tool());
}

/// Deterministic JS identifier mapping (`[^A-Za-z0-9_$]` -> `_`) with collision detection.
/// Colliding tools remain accessible via bracket notation `tools["exact_name"]`; their
/// ambiguous dot identifier is omitted so no cross-namespace guessing can occur.
fn sanitize_js_ident(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '$' {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() || out.as_bytes()[0].is_ascii_digit() {
        out.insert(0, '_');
    }
    out
}

struct CallableCatalog {
    by_wire: HashMap<String, ChatToolDefinition>,
    engine_names: Vec<(String, String)>,
}

impl CallableCatalog {
    fn build(tools: &[ChatToolDefinition]) -> Self {
        let mut callable: Vec<ChatToolDefinition> = tools
            .iter()
            .filter(|t| is_callable_in_code_exec(t))
            .cloned()
            .collect();
        // Always expose read-only filtered `tools.tool_search` inside code_exec even when
        // top-level `tools_on_demand` did not mount it.
        if !callable
            .iter()
            .any(|t| t.source == "native" && t.name == TOOL_SEARCH_NAME)
        {
            callable.push(crate::mcp::types::native_tool_search_tool());
        }

        let mut by_wire: HashMap<String, ChatToolDefinition> = HashMap::new();
        let mut engine_names = Vec::with_capacity(callable.len());

        for tool in callable {
            let wire = tool.openai_tool_name();
            if by_wire.contains_key(&wire) {
                continue;
            }
            // Pass `(js_ident, exact_wire)` for every tool; `engine.rs` detects colliding
            // aliases, emits `Ambiguous tool alias` hints on dot access, and preserves
            // exact bracket notation `tools["exact_wire"]`.
            let ident = sanitize_js_ident(&wire);
            engine_names.push((ident, wire.clone()));
            by_wire.insert(wire, tool);
        }

        // Also offer raw MCP tool names (e.g. `tools.list_tickets`) as collision-checked aliases
        // matching `tool_on_demand::find_for_call` whenever they don't collide with any exact wire,
        // reserved native alias, or inner-denylisted native tool name.
        let mut mcp_raw_aliases: Vec<(String, String)> = Vec::new();
        for (wire, tool) in &by_wire {
            if tool.source == "mcp" {
                let raw_ident = sanitize_js_ident(&tool.name);
                if raw_ident != *wire
                    && !by_wire.contains_key(&raw_ident)
                    && !is_inner_denylisted_name(&raw_ident)
                    && crate::mcp::types::apply_reserved_wire_alias(&raw_ident) == raw_ident
                {
                    mcp_raw_aliases.push((raw_ident, wire.clone()));
                }
            }
        }
        engine_names.extend(mcp_raw_aliases);

        Self {
            by_wire,
            engine_names,
        }
    }

    fn resolve(&self, name: &str) -> Result<&ChatToolDefinition, String> {
        if let Some(tool) = self.by_wire.get(name) {
            return Ok(tool);
        }
        // Native reserved wire alias (e.g. `web_search` <-> `search_web`), exact match only.
        let aliased = crate::mcp::types::apply_reserved_wire_alias(name);
        if aliased != name {
            if let Some(tool) = self.by_wire.get(&aliased).filter(|t| t.source == "native") {
                return Ok(tool);
            }
        }
        if is_inner_denylisted_name(name)
            || is_inner_denylisted_name(crate::mcp::types::canonical_tool_name(name))
        {
            return Err(format!(
                "Tool `{name}` is not allowed inside code_exec; call it directly outside code_exec."
            ));
        }
        Err(format!(
            "Unknown or unavailable tool `{name}` in code_exec. Call `await tools.tool_search({{query}})` to inspect exact callable names."
        ))
    }
}

fn check_virtual_uri_block(canonical_tool: &str, args: &Value) -> Result<(), String> {
    match canonical_tool {
        "write" => {
            if let Some(path) = args.get("path").and_then(Value::as_str).map(str::trim) {
                if path.to_ascii_lowercase().starts_with("tool://") {
                    return Err(
                        "Virtual URI write(\"tool://...\") is forbidden inside code_exec; call `await tools.<name>(args)` directly."
                            .to_string(),
                    );
                }
            }
        }
        "read" => {
            let mut paths = Vec::new();
            if let Some(p) = args.get("path").and_then(Value::as_str) {
                paths.push(p);
            }
            if let Some(arr) = args.get("paths").and_then(Value::as_array) {
                for item in arr.iter().filter_map(Value::as_str) {
                    paths.push(item);
                }
            }
            for raw in paths {
                let lower = raw.trim().to_ascii_lowercase();
                if lower.starts_with("tool://")
                    || lower.starts_with("mcp://")
                    || lower.starts_with("proc://")
                {
                    return Err(format!(
                        "Virtual URI read({raw:?}) is forbidden inside code_exec; use `await tools.tool_search({{query}})` or call tools directly."
                    ));
                }
            }
        }
        _ => {}
    }
    Ok(())
}

fn check_conversation_rate_limit(conversation_id: &str) -> Result<(), String> {
    let now = Instant::now();
    let mut map = CONVERSATION_SUBCALL_RATES.lock();
    if map.len() > MAX_RATE_LIMIT_BUCKETS && !map.contains_key(conversation_id) {
        map.retain(|_, q| {
            while q
                .front()
                .is_some_and(|t| now.duration_since(*t) >= RATE_LIMIT_WINDOW)
            {
                q.pop_front();
            }
            !q.is_empty()
        });
    }
    let queue = map.entry(conversation_id.to_string()).or_default();
    while queue
        .front()
        .is_some_and(|t| now.duration_since(*t) >= RATE_LIMIT_WINDOW)
    {
        queue.pop_front();
    }
    if queue.len() >= MAX_SUB_CALLS_PER_MINUTE {
        return Err(format!(
            "RateLimitError: Exceeded {MAX_SUB_CALLS_PER_MINUTE} code_exec sub-calls per minute in this conversation."
        ));
    }
    queue.push_back(now);
    Ok(())
}

#[derive(Default)]
struct SubHostApprovalState {
    total_denials: usize,
    denied_tools: HashSet<String>,
    consent_denied: bool,
    circuit_breaker_tripped: bool,
}

/// Host wrapper for sub-calls inside a single `code_exec` script.
///
/// Enforces serial approval prompting, pauses the script wall-clock during human approval
/// (no 300s artificial deadline), trips a denial circuit breaker (2 total denials or 1 denial
/// on the same tool), fast-fails after 1 denied/failed session consent, guards headless hosts,
/// and attaches `[脚本: <description>]` context via `record.structured_content` with zero
/// protocol changes.
struct CodeExecSubHost {
    inner: Arc<dyn ApplicationHost>,
    script_description: String,
    interactive_host: bool,
    approval_mutex: Arc<AsyncMutex<()>>,
    clock_pauser: Arc<ApprovalClockPauser>,
    state: Arc<SyncMutex<SubHostApprovalState>>,
}

impl CodeExecSubHost {
    fn new(
        inner: Arc<dyn ApplicationHost>,
        script_description: String,
        interactive_host: bool,
        clock_pauser: Arc<ApprovalClockPauser>,
    ) -> Self {
        Self {
            inner,
            script_description,
            interactive_host,
            approval_mutex: Arc::new(AsyncMutex::new(())),
            clock_pauser,
            state: Arc::new(SyncMutex::new(SubHostApprovalState::default())),
        }
    }

    fn tool_key(record: &AgentToolCall) -> String {
        crate::chat::tool_runtime::tool_signature(
            &record.source,
            record.server_id.as_deref(),
            &record.name,
        )
        .unwrap_or_else(|| format!("{}:{}", record.source, record.name))
    }

    fn circuit_breaker_tripped(&self) -> bool {
        self.state.lock().circuit_breaker_tripped
    }
}

impl AgentHost for CodeExecSubHost {
    fn requires_tool_completion(&self) -> bool {
        self.inner.requires_tool_completion()
    }

    fn hooks(&self) -> Option<&dyn crate::chat::agent::events::AgentEventSink> {
        self.inner.hooks()
    }
}

impl ApplicationHost for CodeExecSubHost {
    fn supports_interactive_approval(&self) -> bool {
        self.interactive_host && self.inner.supports_interactive_approval()
    }

    fn workflow_hooks(&self) -> Option<&crate::chat::workflow_hooks::Runtime> {
        self.inner.workflow_hooks()
    }

    fn request_tool_approval<'a>(
        &'a self,
        ctx: &'a ToolExecutionContext<'a>,
        record: &'a AgentToolCall,
    ) -> AgentHostFuture<'a, bool> {
        Box::pin(async move {
            if !self.supports_interactive_approval() {
                return false;
            }
            let _serial = self.approval_mutex.lock().await;
            let key = Self::tool_key(record);
            {
                let mut st = self.state.lock();
                if st.total_denials >= 2 || st.denied_tools.contains(&key) {
                    st.circuit_breaker_tripped = true;
                    return false;
                }
            }
            let _pause = self.clock_pauser.pause();
            let mut annotated = record.clone();
            if !self.script_description.is_empty() {
                let mut obj = match annotated.structured_content.take() {
                    Some(Value::Object(map)) => map,
                    _ => serde_json::Map::new(),
                };
                obj.insert(
                    APPROVAL_SCRIPT_DESCRIPTION_KEY.to_string(),
                    Value::String(self.script_description.clone()),
                );
                annotated.structured_content = Some(Value::Object(obj));
            }
            let approved = self.inner.request_tool_approval(ctx, &annotated).await;
            if !approved {
                let mut st = self.state.lock();
                st.total_denials += 1;
                st.denied_tools.insert(key);
                if st.total_denials >= 2 {
                    st.circuit_breaker_tripped = true;
                }
            }
            approved
        })
    }

    fn request_session_consent<'a>(
        &'a self,
        ctx: &'a ToolExecutionContext<'a>,
    ) -> AgentHostFuture<'a, bool> {
        Box::pin(async move {
            if !self.supports_interactive_approval() {
                return false;
            }
            let _serial = self.approval_mutex.lock().await;
            if self.state.lock().consent_denied {
                return false;
            }
            let _pause = self.clock_pauser.pause();
            let granted = self.inner.request_session_consent(ctx).await;
            if !granted {
                self.state.lock().consent_denied = true;
            }
            granted
        })
    }

    fn request_user_response<'a>(
        &'a self,
        _ctx: &'a ToolExecutionContext<'a>,
        _record: &'a AgentToolCall,
        _prompt: ask_user::AskUserPromptPayload,
    ) -> AgentHostFuture<'a, ask_user::AskUserResponseResult> {
        Box::pin(async { ask_user::cancelled_response() })
    }
}

/// Per-canonical-path async mutex table for `write`/`edit` sub-calls so concurrent
/// `Promise.all` writes to the same file serialize safely while distinct files run in parallel.
#[derive(Default)]
struct FileWriteLocks {
    locks: SyncMutex<HashMap<PathBuf, Arc<AsyncMutex<()>>>>,
}

impl FileWriteLocks {
    fn lock_for(&self, canonical_path: PathBuf) -> Arc<AsyncMutex<()>> {
        let key = normalize_lock_key(canonical_path);
        let mut map = self.locks.lock();
        Arc::clone(
            map.entry(key)
                .or_insert_with(|| Arc::new(AsyncMutex::new(()))),
        )
    }
}

fn normalize_lock_key(path: PathBuf) -> PathBuf {
    let text = kivio_agent_sdk::coding::files::strip_windows_verbatim_display(&path);
    #[cfg(windows)]
    {
        PathBuf::from(text.replace('\\', "/").to_ascii_lowercase())
    }
    #[cfg(not(windows))]
    {
        PathBuf::from(text)
    }
}

async fn acquire_write_lock_if_needed(
    executor: &ApplicationToolExecutor,
    core_ctx: &CoreToolExecutionContext,
    tool: &ChatToolDefinition,
    args: &Value,
    file_locks: &FileWriteLocks,
) -> Option<tokio::sync::OwnedMutexGuard<()>> {
    if tool.source != "native" {
        return None;
    }
    let canonical = crate::mcp::types::canonical_tool_name(&tool.name);
    if !matches!(canonical, "write" | "edit") {
        return None;
    }
    let raw_path = args
        .get("path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let ctx = executor.snapshot.context(core_ctx);
    let resolved = if let Some(ws) = executor.dispatcher.read_workspace(&ctx).await {
        crate::native_tools::resolve_tool_write_path(&ws, raw_path)
            .ok()
            .unwrap_or_else(|| PathBuf::from(raw_path))
    } else {
        PathBuf::from(raw_path)
    };
    let canonical_target = canonicalize_target_path(&resolved);
    Some(file_locks.lock_for(canonical_target).lock_owned().await)
}

fn canonicalize_target_path(path: &Path) -> PathBuf {
    if let Ok(exact) = std::fs::canonicalize(path) {
        return exact;
    }
    if let (Some(parent), Some(name)) = (path.parent(), path.file_name()) {
        if let Ok(canon_parent) = std::fs::canonicalize(parent) {
            return canon_parent.join(name);
        }
    }
    path.to_path_buf()
}

#[derive(Clone)]
struct SubCallLedgerEntry {
    seq: usize,
    tool: String,
    source: String,
    server_id: Option<String>,
    status: String,
    duration_ms: u64,
    summary: String,
    error: Option<String>,
}

#[derive(Default)]
struct TouchedFilesTracker {
    read: Vec<String>,
    read_seen: HashSet<String>,
    modified: Vec<String>,
    modified_seen: HashSet<String>,
    unbounded: bool,
}

impl TouchedFilesTracker {
    fn record_read(&mut self, path: &str) {
        let trimmed = path.trim();
        if !trimmed.is_empty() && self.read_seen.insert(trimmed.to_string()) {
            self.read.push(trimmed.to_string());
        }
    }

    fn record_modified(&mut self, path: &str) {
        let trimmed = path.trim();
        if !trimmed.is_empty() && self.modified_seen.insert(trimmed.to_string()) {
            self.modified.push(trimmed.to_string());
        }
    }

    fn to_json(&self, redactions: &VaultRedactions) -> Value {
        let read: Vec<String> = self
            .read
            .iter()
            .map(|p| redact_vault_secrets(p, redactions))
            .collect();
        let modified: Vec<String> = self
            .modified
            .iter()
            .map(|p| redact_vault_secrets(p, redactions))
            .collect();
        json!({
            "read": read,
            "modified": modified,
            "unbounded": self.unbounded,
        })
    }
}

struct CitationHoister {
    knowledge_hits: Vec<Value>,
    knowledge_seen: HashSet<String>,
    web_citations: Vec<Value>,
    web_seen_urls: HashSet<String>,
}

impl CitationHoister {
    fn new() -> Self {
        Self {
            knowledge_hits: Vec::new(),
            knowledge_seen: HashSet::new(),
            web_citations: Vec::new(),
            web_seen_urls: HashSet::new(),
        }
    }

    fn ingest(&mut self, tool: &ChatToolDefinition, structured: Option<&Value>) {
        let Some(structured) = structured else {
            return;
        };
        let canonical = crate::mcp::types::canonical_tool_name(&tool.name);
        if canonical == "knowledge_search" || tool.name == "kivio_knowledge_search" {
            if let Some(hits) = structured.get("hits").and_then(Value::as_array) {
                for hit in hits {
                    let dedup_key = hit
                        .get("citation")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .unwrap_or_else(|| hit.to_string());
                    if self.knowledge_seen.insert(dedup_key) {
                        self.knowledge_hits.push(hit.clone());
                    }
                }
            }
        }
        if matches!(
            canonical,
            "web_search" | "search_web" | "google_web_search" | "kivio_web_search"
        ) || matches!(
            tool.name.as_str(),
            "web_search" | "search_web" | "google_web_search" | "kivio_web_search"
        ) {
            if let Some(citations) = structured.get("citations").and_then(Value::as_array) {
                for citation in citations {
                    let Some(url) = citation
                        .get("url")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    else {
                        continue;
                    };
                    if self.web_seen_urls.insert(url.to_string()) {
                        let n = self.web_citations.len() + 1;
                        let mut item = citation.clone();
                        if let Some(obj) = item.as_object_mut() {
                            obj.insert("n".to_string(), json!(n));
                        }
                        self.web_citations.push(item);
                    }
                }
            }
        }
    }
}

struct SubCallOutcome {
    vm_call_id: u64,
    seq: usize,
    tool: ChatToolDefinition,
    args_key: String,
    args: Value,
    duration_ms: u64,
    result: SubCallExecutionResult,
}

enum SubCallExecutionResult {
    Success {
        payload: Value,
        structured_content: Option<Value>,
        artifacts: Vec<ChatToolArtifact>,
        follow_up_messages: Vec<ModelMessage>,
        summary: String,
        touched_unbounded: bool,
    },
    Rejected {
        status: &'static str, // "error" | "skipped"
        error: String,
        summary: String,
        touched_unbounded: bool,
    },
    /// Host WorkflowHook returned `Err(...)`: non-catchable script failure!
    FatalHookError(String),
}

struct PendingDispatch {
    vm_call_id: u64,
    name: String,
    args: Value,
}

#[derive(Default)]
struct RunProgressState {
    description: String,
    entries: Vec<SubCallLedgerEntry>,
    running_count: usize,
    completed_count: usize,
    failed_count: usize,
    skipped_count: usize,
    steer_interrupted: bool,
    cancelled: bool,
    abort_reason: Option<String>,
    cpu_ms: u64,
}

impl RunProgressState {
    fn build_structured_content(
        &self,
        started: Instant,
        touched: &TouchedFilesTracker,
        citations: &CitationHoister,
        redactions: &VaultRedactions,
    ) -> Value {
        let total = self.entries.len();
        let truncated = total.saturating_sub(MAX_VISIBLE_SUB_CALLS);
        let visible: Vec<Value> = self.entries[truncated..]
            .iter()
            .map(|entry| {
                let mut obj = serde_json::Map::new();
                obj.insert("seq".into(), json!(entry.seq));
                obj.insert("tool".into(), json!(entry.tool));
                obj.insert("source".into(), json!(entry.source));
                if let Some(server_id) = &entry.server_id {
                    obj.insert("serverId".into(), json!(server_id));
                }
                obj.insert("status".into(), json!(entry.status));
                obj.insert("durationMs".into(), json!(entry.duration_ms));
                if !entry.summary.is_empty() {
                    obj.insert(
                        "summary".into(),
                        json!(redact_vault_secrets(&entry.summary, redactions)),
                    );
                }
                if let Some(error) = &entry.error {
                    obj.insert(
                        "error".into(),
                        json!(redact_vault_secrets(error, redactions)),
                    );
                }
                Value::Object(obj)
            })
            .collect();

        let mut root = json!({
            "type": CODE_EXEC_NAME,
            "description": redact_vault_secrets(&self.description, redactions),
            "stats": {
                "totalCalls": total,
                "completedCalls": self.completed_count,
                "runningCalls": self.running_count,
                "failedCalls": self.failed_count,
                "skippedCalls": self.skipped_count,
                "maxCalls": MAX_SUB_CALLS_PER_SCRIPT,
                "elapsedMs": started.elapsed().as_millis() as u64,
                "cpuMs": self.cpu_ms,
            },
            "subCalls": visible,
            "subCallsTruncated": truncated,
            "steerInterrupted": self.steer_interrupted,
            "cancelled": self.cancelled,
            "touchedFiles": touched.to_json(redactions),
        });

        if let Some(reason) = &self.abort_reason {
            root["abortReason"] = json!(redact_vault_secrets(reason, redactions));
        }
        if !citations.knowledge_hits.is_empty() {
            let mut hits = Value::Array(citations.knowledge_hits.clone());
            redactions.redact_json(&mut hits);
            root["knowledgeHits"] = hits;
        }
        if !citations.web_citations.is_empty() {
            let mut cites = Value::Array(citations.web_citations.clone());
            redactions.redact_json(&mut cites);
            root["webCitations"] = cites;
        }
        root
    }

    fn render_ledger(&self, started: Instant, redactions: &VaultRedactions) -> String {
        let count = self.entries.len();
        let failed = self.failed_count + self.skipped_count;
        let elapsed_ms = started.elapsed().as_millis() as u64;
        if count == 0 {
            return format!(
                "<sub_calls_ledger count=\"0\" failed=\"0\" elapsed_ms=\"{elapsed_ms}\" />"
            );
        }
        let mut lines = Vec::with_capacity(count + 2);
        lines.push(format!(
            "<sub_calls_ledger count=\"{count}\" failed=\"{failed}\" elapsed_ms=\"{elapsed_ms}\">"
        ));
        for entry in &self.entries {
            let summary = if !entry.summary.is_empty() {
                redact_vault_secrets(&entry.summary, redactions)
            } else if let Some(err) = &entry.error {
                redact_vault_secrets(err, redactions)
            } else {
                String::new()
            };
            let compact = compact_one_line(&summary, 120);
            if compact.is_empty() {
                lines.push(format!(
                    "#{} {} {} {}ms",
                    entry.seq, entry.tool, entry.status, entry.duration_ms
                ));
            } else {
                lines.push(format!(
                    "#{} {} {} {}ms {}",
                    entry.seq, entry.tool, entry.status, entry.duration_ms, compact
                ));
            }
        }
        lines.push("</sub_calls_ledger>".to_string());
        lines.join("\n")
    }
}

fn compact_one_line(raw: &str, max_chars: usize) -> String {
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= max_chars {
        collapsed
    } else {
        let prefix: String = collapsed
            .chars()
            .take(max_chars.saturating_sub(1))
            .collect();
        format!("{prefix}…")
    }
}

fn summarize_subcall_args(tool: &ChatToolDefinition, args: &Value) -> String {
    let canonical = crate::mcp::types::canonical_tool_name(&tool.name);
    match canonical {
        "read" | "write" | "edit" => args
            .get("path")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| {
                args.get("paths")
                    .and_then(Value::as_array)
                    .map(|arr| format!("{} paths", arr.len()))
            })
            .unwrap_or_default(),
        "glob" | "grep" => {
            let pattern = args
                .get("pattern")
                .or_else(|| args.get("glob_pattern"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let path = args.get("path").and_then(Value::as_str).unwrap_or(".");
            if pattern.is_empty() {
                path.to_string()
            } else {
                format!("{pattern} in {path}")
            }
        }
        "bash" => args
            .get("command")
            .and_then(Value::as_str)
            .map(|cmd| compact_one_line(cmd, 80))
            .unwrap_or_default(),
        "tool_search" | "web_search" | "knowledge_search" => args
            .get("query")
            .and_then(Value::as_str)
            .map(|q| compact_one_line(q, 80))
            .unwrap_or_default(),
        "web_fetch" => args
            .get("url")
            .and_then(Value::as_str)
            .map(|u| compact_one_line(u, 80))
            .unwrap_or_default(),
        _ => compact_one_line(&args.to_string(), 80),
    }
}

/// Entry point invoked from `ApplicationToolExecutor::call` when `tool.name == "code_exec"`.
pub(crate) async fn execute(
    executor: Arc<ApplicationToolExecutor>,
    invocation: ToolInvocation,
) -> Result<AgentToolOutput, String> {
    let started = Instant::now();
    let parent_progress = invocation.progress.clone();
    let control = parent_progress.control.clone();
    let core_ctx = invocation.context.clone();

    let base_ctx = executor.snapshot.context(&core_ctx);
    let redactions = Arc::new(executor.build_redactions(&base_ctx)?);

    let description = invocation
        .arguments
        .get("description")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Run tool script")
        .to_string();

    let Some(code) = invocation
        .arguments
        .get("code")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    else {
        let progress = RunProgressState {
            description,
            ..Default::default()
        };
        let ledger = progress.render_ledger(started, &redactions);
        let sc = progress.build_structured_content(
            started,
            &TouchedFilesTracker::default(),
            &CitationHoister::new(),
            &redactions,
        );
        return Ok(ToolOutput {
            content: format!("code_exec requires a non-empty `code` string.\n\n{ledger}"),
            structured_content: Some(sc),
            host_data: Vec::new(),
            follow_up_messages: Vec::new(),
            is_error: true,
        });
    };

    let wall_timeout_ms = invocation
        .arguments
        .get("timeout_ms")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_WALL_TIMEOUT_MS)
        .clamp(MIN_WALL_TIMEOUT_MS, MAX_WALL_TIMEOUT_MS);

    let catalog = Arc::new(CallableCatalog::build(&executor.snapshot.tools));

    let mut vm = match spawn_vm(EngineConfig {
        code: code.to_string(),
        tool_names: catalog.engine_names.clone(),
        cpu_budget_ms: MAX_CPU_TIME_MS,
        wall_timeout_ms,
        heap_limit_bytes: VM_HEAP_LIMIT_BYTES,
        stack_limit_bytes: VM_STACK_LIMIT_BYTES,
    })
    .await
    {
        Ok(vm) => vm,
        Err(err) => {
            let progress = RunProgressState {
                description,
                abort_reason: Some(err.clone()),
                ..Default::default()
            };
            let ledger = progress.render_ledger(started, &redactions);
            let sc = progress.build_structured_content(
                started,
                &TouchedFilesTracker::default(),
                &CitationHoister::new(),
                &redactions,
            );
            return Ok(ToolOutput {
                content: format!(
                    "Failed to start code_exec sandbox: {}\n\n{ledger}",
                    redact_vault_secrets(&err, &redactions)
                ),
                structured_content: Some(sc),
                host_data: Vec::new(),
                follow_up_messages: Vec::new(),
                is_error: true,
            });
        }
    };

    let sub_host = Arc::new(CodeExecSubHost::new(
        Arc::clone(&executor.host),
        description.clone(),
        executor.snapshot.interactive_host,
        Arc::clone(&vm.clock_pauser),
    ));
    let file_locks = Arc::new(FileWriteLocks::default());

    let mut progress_state = RunProgressState {
        description: description.clone(),
        ..Default::default()
    };
    let mut touched = TouchedFilesTracker::default();
    let mut citations = CitationHoister::new();
    let mut artifacts: Vec<ChatToolArtifact> = Vec::new();
    let mut artifact_ids_seen: HashSet<String> = HashSet::new();
    let mut follow_up_messages: Vec<ModelMessage> = Vec::new();
    let mut streamed_console: Vec<(String, String)> = Vec::new();

    let mut pending_queue: VecDeque<PendingDispatch> = VecDeque::new();
    let mut native_in_flight: JoinSet<SubCallOutcome> = JoinSet::new();
    let mut mcp_in_flight: JoinSet<SubCallOutcome> = JoinSet::new();
    let mut consecutive_failures: HashMap<(String, String), u32> = HashMap::new();
    let mut total_dispatched: usize = 0;
    let mut cumulative_ingress_bytes: usize = 0;
    let mut last_progress_emit: Option<Instant> = None;

    let base_parent_card = AgentToolCall {
        id: core_ctx.tool_call_id.to_string(),
        name: CODE_EXEC_NAME.to_string(),
        source: "native".to_string(),
        server_id: None,
        arguments: invocation.arguments.to_string(),
        status: AgentToolStatus::Running,
        output: None,
        output_limit: executor.snapshot.settings.chat_tools.max_tool_output_chars,
        error: None,
        duration_ms: None,
        started_at: Some(chrono::Local::now().timestamp()),
        completed_at: None,
        round: core_ctx.round,
        sensitive: false,
        artifacts: Vec::new(),
        structured_content: None,
        draft: None,
    };

    // Emit initial running card immediately.
    emit_progress(
        &parent_progress,
        &base_parent_card,
        &progress_state,
        started,
        &touched,
        &citations,
        &redactions,
        &mut last_progress_emit,
        true,
    )
    .await;

    let mut resp_tx: Option<tokio::sync::mpsc::UnboundedSender<VmResponse>> =
        Some(vm.resp_tx.clone());
    let mut script_result: Option<ScriptResult> = None;
    let mut wall_timed_out = false;
    let mut fatal_hook_error: Option<String> = None;
    let mut steer_rejections: usize = 0;

    // Helper closure logic is kept inline via loop + helper functions for borrow clarity.
    loop {
        // Drain queued sub-calls up to MAX_PARALLEL_SUB_CALLS.
        let mut abort_for_steer = false;
        while native_in_flight.len() + mcp_in_flight.len() < MAX_PARALLEL_SUB_CALLS {
            let Some(next) = pending_queue.pop_front() else {
                break;
            };
            if control.has_pending(InputKind::Steer) {
                progress_state.steer_interrupted = true;
                progress_state
                    .abort_reason
                    .get_or_insert_with(|| "Interrupted by user steer message".to_string());
                steer_rejections += 1;
                send_vm_error(
                    &resp_tx,
                    next.vm_call_id,
                    "SteerInterruptedError: User sent a steering message; stopping new tool dispatches.",
                );
                while let Some(queued) = pending_queue.pop_front() {
                    send_vm_error(
                        &resp_tx,
                        queued.vm_call_id,
                        "SteerInterruptedError: User sent a steering message; stopping new tool dispatches.",
                    );
                }
                if steer_rejections >= 2 {
                    abort_for_steer = true;
                }
                break;
            }
            dispatch_or_reject_subcall(
                next,
                &catalog,
                &executor,
                &sub_host,
                &core_ctx,
                &control,
                &redactions,
                &file_locks,
                &resp_tx,
                &mut total_dispatched,
                &consecutive_failures,
                &mut progress_state,
                &mut native_in_flight,
                &mut mcp_in_flight,
            );
        }
        if abort_for_steer {
            vm.interrupt_flag.store(true, Ordering::SeqCst);
            if let Some(tx) = resp_tx.take() {
                let _ = tx.send(VmResponse::Abort {
                    reason: "SteerInterruptedError: Interrupted by user steer message".to_string(),
                });
            }
            pending_queue.clear();
            break;
        }

        let effective_elapsed = vm.clock_pauser.effective_elapsed_ms(started);
        if effective_elapsed >= wall_timeout_ms {
            wall_timed_out = true;
            let reason = format!(
                "WallTimeoutError: Script exceeded wall-clock limit of {wall_timeout_ms}ms"
            );
            progress_state.abort_reason = Some(reason.clone());
            vm.interrupt_flag.store(true, Ordering::SeqCst);
            if let Some(tx) = resp_tx.take() {
                let _ = tx.send(VmResponse::Abort { reason });
            }
            break;
        }
        let sleep_ms = (wall_timeout_ms - effective_elapsed).min(250).max(1);

        let completed_outcome = tokio::select! {
            biased;

            _ = control.wait_inactive() => {
                progress_state.cancelled = true;
                progress_state.abort_reason = Some("Cancelled by user".to_string());
                vm.interrupt_flag.store(true, Ordering::SeqCst);
                if let Some(tx) = resp_tx.take() {
                    let _ = tx.send(VmResponse::Abort {
                        reason: "Cancelled by user".to_string(),
                    });
                }
                pending_queue.clear();
                break;
            }

            Some(joined) = native_in_flight.join_next(), if !native_in_flight.is_empty() => joined.ok(),

            Some(joined) = mcp_in_flight.join_next(), if !mcp_in_flight.is_empty() => joined.ok(),

            req = vm.req_rx.recv() => {
                match req {
                    Some(VmRequest::ToolCall { id, name, args }) => {
                        if control.has_pending(InputKind::Steer) {
                            progress_state.steer_interrupted = true;
                            progress_state
                                .abort_reason
                                .get_or_insert_with(|| "Interrupted by user steer message".to_string());
                            steer_rejections += 1;
                            send_vm_error(
                                &resp_tx,
                                id,
                                "SteerInterruptedError: User sent a steering message; stopping new tool dispatches.",
                            );
                            if steer_rejections >= 2 {
                                vm.interrupt_flag.store(true, Ordering::SeqCst);
                                if let Some(tx) = resp_tx.take() {
                                    let _ = tx.send(VmResponse::Abort {
                                        reason: "SteerInterruptedError: Interrupted by user steer message".to_string(),
                                    });
                                }
                                pending_queue.clear();
                                break;
                            }
                        } else {
                            pending_queue.push_back(PendingDispatch {
                                vm_call_id: id,
                                name,
                                args,
                            });
                        }
                    }
                    Some(VmRequest::Console { level, text }) => {
                        if streamed_console.len() < self::engine::MAX_CONSOLE_ITEMS {
                            streamed_console.push((level, redact_vault_secrets(&text, &redactions)));
                        }
                    }
                    Some(VmRequest::Done(result)) => {
                        script_result = Some(result);
                        break;
                    }
                    None => {
                        // VM exited without Done (dropped channel).
                        break;
                    }
                }
                None
            }

            _ = tokio::time::sleep(Duration::from_millis(sleep_ms)) => {
                // Re-evaluated at top of loop using clock_pauser.effective_elapsed_ms(started).
                None
            }
        };

        if let Some(outcome) = completed_outcome {
            if let Some(hook_err) = handle_subcall_outcome(
                outcome,
                &resp_tx,
                &redactions,
                &mut cumulative_ingress_bytes,
                &mut consecutive_failures,
                &mut progress_state,
                &mut touched,
                &mut citations,
                &mut artifacts,
                &mut artifact_ids_seen,
                &mut follow_up_messages,
            ) {
                fatal_hook_error = Some(hook_err.clone());
                progress_state.abort_reason = Some(format!("WorkflowHookError: {hook_err}"));
                vm.interrupt_flag.store(true, Ordering::SeqCst);
                if let Some(tx) = resp_tx.take() {
                    let _ = tx.send(VmResponse::Abort { reason: hook_err });
                }
                pending_queue.clear();
                break;
            }
            emit_progress(
                &parent_progress,
                &base_parent_card,
                &progress_state,
                started,
                &touched,
                &citations,
                &redactions,
                &mut last_progress_emit,
                false,
            )
            .await;
        }
    }

    // Cleanup: abort non-MCP tasks immediately; bounded-drain in-flight MCP calls (<= 5s).
    drop(resp_tx);
    vm.interrupt_flag.store(true, Ordering::SeqCst);

    if !native_in_flight.is_empty() {
        native_in_flight.abort_all();
        while native_in_flight.join_next().await.is_some() {}
    }

    if !mcp_in_flight.is_empty() {
        let drain_deadline = tokio::time::Instant::now() + MCP_CANCEL_DRAIN_TIMEOUT;
        while !mcp_in_flight.is_empty() {
            let remaining = drain_deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                mcp_in_flight.abort_all();
                while mcp_in_flight.join_next().await.is_some() {}
                break;
            }
            match tokio::time::timeout(remaining, mcp_in_flight.join_next()).await {
                Ok(Some(Ok(outcome))) => {
                    let _ = handle_subcall_outcome(
                        outcome,
                        &None,
                        &redactions,
                        &mut cumulative_ingress_bytes,
                        &mut consecutive_failures,
                        &mut progress_state,
                        &mut touched,
                        &mut citations,
                        &mut artifacts,
                        &mut artifact_ids_seen,
                        &mut follow_up_messages,
                    );
                }
                Ok(Some(Err(_))) => {}
                Ok(None) => break,
                Err(_) => {
                    mcp_in_flight.abort_all();
                    while mcp_in_flight.join_next().await.is_some() {}
                    break;
                }
            }
        }
    }

    // Mark any entries still stuck in "running" (aborted on cancel/timeout) as cancelled.
    for entry in &mut progress_state.entries {
        if entry.status == "running" {
            entry.status = "cancelled".to_string();
            progress_state.running_count = progress_state.running_count.saturating_sub(1);
        }
    }

    // Reclaim the blocking VM thread cleanly (bounded wait).
    let _ = tokio::time::timeout(Duration::from_secs(2), &mut vm.join).await;

    // Assemble final output + mandatory `<sub_calls_ledger>` on EVERY exit path.
    // Non-catchable WorkflowHook failure returns `is_error: true` while preserving
    // `structured_content` (`touchedFiles`), `artifacts`, and `<sub_calls_ledger>`.
    let (mut body, is_error) = if let Some(hook_err) = fatal_hook_error {
        let mut parts = vec![format!(
            "WorkflowHookError: {}",
            redact_vault_secrets(&hook_err, &redactions)
        )];
        let logs = format_console_lines(&streamed_console, &redactions);
        if !logs.is_empty() {
            parts.push(format!("[console]\n{logs}"));
        }
        (parts.join("\n\n"), true)
    } else {
        format_final_output(
            script_result,
            &streamed_console,
            &mut progress_state,
            wall_timed_out,
            wall_timeout_ms,
            &redactions,
        )
    };

    let ledger = progress_state.render_ledger(started, &redactions);
    if !body.is_empty() {
        body.push_str("\n\n");
    }
    body.push_str(&ledger);
    let redacted_body = redact_vault_secrets(&body, &redactions);

    let structured_content =
        progress_state.build_structured_content(started, &touched, &citations, &redactions);

    // Final progress update before returning.
    emit_progress(
        &parent_progress,
        &base_parent_card,
        &progress_state,
        started,
        &touched,
        &citations,
        &redactions,
        &mut last_progress_emit,
        true,
    )
    .await;

    Ok(ToolOutput {
        content: redacted_body,
        structured_content: Some(structured_content),
        host_data: artifacts,
        follow_up_messages,
        is_error,
    })
}

#[allow(clippy::too_many_arguments)]
fn dispatch_or_reject_subcall(
    dispatch: PendingDispatch,
    catalog: &CallableCatalog,
    executor: &Arc<ApplicationToolExecutor>,
    sub_host: &Arc<CodeExecSubHost>,
    core_ctx: &CoreToolExecutionContext,
    control: &crate::chat::agent::control::AgentRunHandle,
    redactions: &Arc<VaultRedactions>,
    file_locks: &Arc<FileWriteLocks>,
    resp_tx: &Option<tokio::sync::mpsc::UnboundedSender<VmResponse>>,
    total_dispatched: &mut usize,
    consecutive_failures: &HashMap<(String, String), u32>,
    progress_state: &mut RunProgressState,
    native_in_flight: &mut JoinSet<SubCallOutcome>,
    mcp_in_flight: &mut JoinSet<SubCallOutcome>,
) {
    if *total_dispatched >= MAX_SUB_CALLS_PER_SCRIPT {
        send_vm_error(
            resp_tx,
            dispatch.vm_call_id,
            &format!(
                "CallBudgetError: Reached max {MAX_SUB_CALLS_PER_SCRIPT} sub-calls per code_exec script."
            ),
        );
        return;
    }

    let tool = match catalog.resolve(&dispatch.name) {
        Ok(tool) => tool.clone(),
        Err(err) => {
            send_vm_error(resp_tx, dispatch.vm_call_id, &err);
            return;
        }
    };

    let canonical = crate::mcp::types::canonical_tool_name(&tool.name);
    if let Err(uri_err) = check_virtual_uri_block(canonical, &dispatch.args) {
        send_vm_error(resp_tx, dispatch.vm_call_id, &uri_err);
        return;
    }

    let args_key = serde_json::to_string(&dispatch.args).unwrap_or_default();
    let loop_key = (tool.openai_tool_name(), args_key.clone());
    if consecutive_failures.get(&loop_key).copied().unwrap_or(0)
        >= MAX_CONSECUTIVE_IDENTICAL_FAILURES
    {
        send_vm_error(
            resp_tx,
            dispatch.vm_call_id,
            &format!(
                "LoopGuardError: `{}` failed {MAX_CONSECUTIVE_IDENTICAL_FAILURES} consecutive times with identical arguments. Change arguments or approach.",
                tool.openai_tool_name()
            ),
        );
        return;
    }

    if let Err(rate_err) = check_conversation_rate_limit(&core_ctx.conversation_id) {
        send_vm_error(resp_tx, dispatch.vm_call_id, &rate_err);
        return;
    }

    *total_dispatched += 1;
    let seq = *total_dispatched;
    let summary_preview = summarize_subcall_args(&tool, &dispatch.args);
    progress_state.entries.push(SubCallLedgerEntry {
        seq,
        tool: tool.openai_tool_name(),
        source: tool.source.clone(),
        server_id: tool.server_id.clone(),
        status: "running".to_string(),
        duration_ms: 0,
        summary: summary_preview,
        error: None,
    });
    progress_state.running_count += 1;

    let is_mcp = tool.source == "mcp";
    let executor = Arc::clone(executor);
    let sub_host = Arc::clone(sub_host);
    let core_ctx = core_ctx.clone();
    let control = control.clone();
    let redactions = Arc::clone(redactions);
    let file_locks = Arc::clone(file_locks);
    let vm_call_id = dispatch.vm_call_id;
    let args = dispatch.args;

    let fut = async move {
        let call_started = Instant::now();
        let (effective_args, result) = run_single_subcall(
            &executor,
            &sub_host,
            &core_ctx,
            &control,
            &redactions,
            &file_locks,
            seq,
            &tool,
            args,
        )
        .await;
        SubCallOutcome {
            vm_call_id,
            seq,
            tool,
            args_key,
            args: effective_args,
            duration_ms: call_started.elapsed().as_millis() as u64,
            result,
        }
    };

    if is_mcp {
        mcp_in_flight.spawn(fut);
    } else {
        native_in_flight.spawn(fut);
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_single_subcall(
    executor: &ApplicationToolExecutor,
    sub_host: &Arc<CodeExecSubHost>,
    parent_ctx: &CoreToolExecutionContext,
    control: &crate::chat::agent::control::AgentRunHandle,
    redactions: &VaultRedactions,
    file_locks: &FileWriteLocks,
    seq: usize,
    tool: &ChatToolDefinition,
    args: Value,
) -> (Value, SubCallExecutionResult) {
    // Inner `tools.tool_search`: strictly filtered by `is_callable_in_code_exec`!
    if tool.source == "native" && tool.name == TOOL_SEARCH_NAME {
        let query = args.get("query").and_then(Value::as_str).unwrap_or("");
        let result_text = crate::chat::tool_on_demand::search_callable(
            &executor.snapshot.tools,
            query,
            |candidate| {
                is_callable_in_code_exec(candidate)
                    && !(candidate.source == "native" && candidate.name == TOOL_SEARCH_NAME)
            },
        );
        let redacted = redact_vault_secrets(&result_text, redactions);
        let summary = format!("query={}", compact_one_line(query, 60));
        return (
            args,
            SubCallExecutionResult::Success {
                payload: Value::String(redacted),
                structured_content: None,
                artifacts: Vec::new(),
                follow_up_messages: Vec::new(),
                summary,
                touched_unbounded: false,
            },
        );
    }

    let detached = ToolProgress::detached(control.clone());
    let sub_call_id = format!("{}__sub_{seq}", parent_ctx.tool_call_id);
    let sub_core_ctx = CoreToolExecutionContext {
        conversation_id: Arc::clone(&parent_ctx.conversation_id),
        run_id: Arc::clone(&parent_ctx.run_id),
        message_id: Arc::clone(&parent_ctx.message_id),
        generation: parent_ctx.generation,
        round: parent_ctx.round,
        tool_call_id: Arc::from(sub_call_id.as_str()),
    };
    let mut sub_ctx = executor.snapshot.context(&sub_core_ctx);
    sub_ctx.vault_environment = &[];
    sub_ctx.allow_secret_env = false;
    sub_ctx.vault_redactions = Some(redactions);

    let pending = PendingToolCall {
        id: sub_call_id.clone(),
        function_name: tool.openai_tool_name(),
        arguments_raw: args.to_string(),
        arguments: args.clone(),
        arguments_parse_error: None,
        signature: None,
    };
    let now = chrono::Local::now().timestamp();
    let record = AgentToolCall {
        id: sub_call_id,
        name: tool.name.clone(),
        source: tool.source.clone(),
        server_id: tool.server_id.clone(),
        arguments: pending.arguments_raw.clone(),
        status: AgentToolStatus::Pending,
        output: None,
        output_limit: executor.snapshot.settings.chat_tools.max_tool_output_chars,
        error: None,
        duration_ms: None,
        started_at: Some(now),
        completed_at: None,
        round: parent_ctx.round,
        sensitive: tool.sensitive,
        artifacts: Vec::new(),
        structured_content: None,
        draft: None,
    };

    let prepared = match before_tool_call_inner(
        sub_host.as_ref(),
        control.clone(),
        &detached,
        executor.dispatcher.as_ref(),
        &executor.snapshot.settings,
        &sub_ctx,
        tool,
        pending,
        record,
    )
    .await
    {
        Ok(ToolPreparation::Ready(prepared)) => prepared,
        Ok(ToolPreparation::Complete(rec, msg, _)) => {
            let status = if rec.status == AgentToolStatus::Skipped {
                "skipped"
            } else {
                "error"
            };
            let mut err_msg = redact_vault_secrets(&msg, redactions);
            if err_msg.starts_with("Tool arguments failed schema validation") {
                let sig = crate::chat::tool_on_demand::format_compact_signature(tool);
                err_msg.push_str(&format!("\nExpected signature: {sig}"));
            } else if sub_host.circuit_breaker_tripped() && err_msg.contains("not approved") {
                err_msg = format!(
                    "ApprovalCircuitBreakerError: {err_msg} (approval circuit breaker tripped for this script)."
                );
            }
            let summary = summarize_subcall_args(tool, &args);
            return (
                args,
                SubCallExecutionResult::Rejected {
                    status,
                    summary,
                    error: err_msg,
                    touched_unbounded: false,
                },
            );
        }
        Err(hook_err) => {
            return (args, SubCallExecutionResult::FatalHookError(hook_err));
        }
    };

    let canonical = crate::mcp::types::canonical_tool_name(&tool.name);
    let final_args = prepared.arguments.clone();

    // Re-verify virtual URI guard after `PreToolUse` hooks in case `updatedInput` rewrote a path.
    if let Err(uri_err) = check_virtual_uri_block(canonical, &final_args) {
        let summary = summarize_subcall_args(tool, &final_args);
        return (
            final_args,
            SubCallExecutionResult::Rejected {
                status: "error",
                summary,
                error: uri_err,
                touched_unbounded: false,
            },
        );
    }

    // Acquire per-canonical-path write lock AFTER approval/hooks on post-hook `final_args`
    // so human approval waits never block other edits and rewritten paths serialize safely.
    let _write_lock =
        acquire_write_lock_if_needed(executor, parent_ctx, tool, &final_args, file_locks).await;

    let touched_unbounded = tool.source == "native" && canonical == "bash";

    let exec_fut = executor.execute_inner_subcall(
        &detached,
        &sub_core_ctx,
        tool,
        final_args.clone(),
        redactions,
    );
    let call_result = match prepared.timeout_ms {
        Some(timeout_ms) => {
            match tokio::time::timeout(Duration::from_millis(timeout_ms), exec_fut).await {
                Ok(res) => res,
                Err(_) => Err(prepared.timeout_message.clone()),
            }
        }
        None => exec_fut.await,
    };

    let mut output = match call_result {
        Ok(output) => output,
        Err(err) => {
            let redacted_err = redact_vault_secrets(&err, redactions);
            let summary = summarize_subcall_args(tool, &final_args);
            return (
                final_args,
                SubCallExecutionResult::Rejected {
                    status: "error",
                    summary,
                    error: redacted_err,
                    touched_unbounded,
                },
            );
        }
    };

    // Ingress redaction pass before PostToolUse / VM delivery.
    redact_tool_output(&mut output, redactions);

    match after_tool_call_inner(
        sub_host.as_ref(),
        control.clone(),
        &detached,
        &sub_ctx,
        tool,
        final_args.clone(),
        &output.content,
        prepared.feedback,
    )
    .await
    {
        Ok(update) => {
            if let Some(updated_content) = update.content {
                output.content = redact_vault_secrets(&updated_content, redactions);
            }
            if let Some(updated_follow_ups) = update.follow_up_messages {
                output.follow_up_messages = updated_follow_ups;
            }
        }
        Err(hook_err) => {
            return (final_args, SubCallExecutionResult::FatalHookError(hook_err));
        }
    }

    let exec_res = match map_tool_output_to_js(tool, &final_args, &output, redactions).await {
        Ok((payload, extra_summary)) => {
            let arg_summary = summarize_subcall_args(tool, &final_args);
            let summary = match (arg_summary.is_empty(), extra_summary) {
                (false, Some(extra)) => format!("{arg_summary} ({extra})"),
                (true, Some(extra)) => extra,
                (_, None) => arg_summary,
            };
            SubCallExecutionResult::Success {
                payload,
                structured_content: output.structured_content,
                artifacts: output.host_data,
                follow_up_messages: output.follow_up_messages,
                summary,
                touched_unbounded,
            }
        }
        Err(err) => SubCallExecutionResult::Rejected {
            status: "error",
            summary: summarize_subcall_args(tool, &final_args),
            error: redact_vault_secrets(&err, redactions),
            touched_unbounded,
        },
    };
    (final_args, exec_res)
}

fn redact_tool_output(output: &mut AgentToolOutput, redactions: &VaultRedactions) {
    if redactions.max_len() == 0 {
        return;
    }
    output.content = redact_vault_secrets(&output.content, redactions);
    if let Some(structured) = &mut output.structured_content {
        redactions.redact_json(structured);
    }
    for artifact in &mut output.host_data {
        if let Some(id) = &mut artifact.id {
            *id = redact_vault_secrets(id, redactions);
        }
        artifact.name = redact_vault_secrets(&artifact.name, redactions);
        artifact.mime_type = redact_vault_secrets(&artifact.mime_type, redactions);
        artifact.data_url = redact_vault_secrets(&artifact.data_url, redactions);
        if let Some(path) = &mut artifact.path {
            *path = redact_vault_secrets(path, redactions);
        }
    }
}

/// Deterministic return contract:
/// - `read` (single file) -> raw unnumbered `string` (`structured_content["content"]` fallback `content`)
/// - `bash` -> `{ output, exit_code, truncated, full_output_path? }` via typed `ShellToolOutcome`
///   (reads up to 256 KiB ONLY from trusted `offloaded_log_paths`, ZERO regex scraping!)
/// - Other tools -> `structured_content ?? tryParseJsonObjectOrArray(content) ?? content`,
///   throwing `Error` on MCP/tool `is_error`.
async fn map_tool_output_to_js(
    tool: &ChatToolDefinition,
    _args: &Value,
    output: &AgentToolOutput,
    redactions: &VaultRedactions,
) -> Result<(Value, Option<String>), String> {
    let canonical = crate::mcp::types::canonical_tool_name(&tool.name);

    if tool.source == "native" && canonical == "bash" {
        if let Some(structured) = &output.structured_content {
            if let Ok(outcome) = serde_json::from_value::<ShellToolOutcome>(structured.clone()) {
                if let BackgroundCommandStatus::Error { message } = &outcome.status {
                    return Err(message.clone());
                }
                let exit_code = outcome
                    .exit_code
                    .or(match outcome.status {
                        BackgroundCommandStatus::Exited { code } => code,
                        _ => None,
                    })
                    .unwrap_or(0);
                let mut truncated = outcome.truncated;
                let mut text = output.content.clone();
                let mut full_output_path: Option<String> = None;

                if !outcome.offloaded_log_paths.is_empty() {
                    let paths = outcome.offloaded_log_paths.clone();
                    let stdout_offloaded = outcome.stdout_offloaded;
                    let stderr_offloaded = outcome.stderr_offloaded;
                    full_output_path = Some(paths[0].to_string_lossy().into_owned());
                    if let Ok(Some((loaded, file_truncated))) =
                        tokio::task::spawn_blocking(move || read_trusted_offloaded_logs(&paths))
                            .await
                    {
                        let merged = merge_offloaded_stream_with_inline(
                            &loaded,
                            &output.content,
                            stdout_offloaded,
                            stderr_offloaded,
                        );
                        text = redact_vault_secrets(&merged, redactions);
                        truncated = file_truncated;
                    }
                }

                let mut obj = serde_json::Map::new();
                obj.insert("output".into(), Value::String(text));
                obj.insert("exit_code".into(), json!(exit_code));
                obj.insert("truncated".into(), Value::Bool(truncated));
                if let Some(path) = full_output_path {
                    obj.insert(
                        "full_output_path".into(),
                        Value::String(redact_vault_secrets(&path, redactions)),
                    );
                }
                if let Some(job_id) = outcome.job_id {
                    obj.insert("job_id".into(), Value::String(job_id));
                }
                let note = (exit_code != 0).then(|| format!("exit={exit_code}"));
                return Ok((Value::Object(obj), note));
            }
        }
        if output.is_error {
            return Err(output.content.clone());
        }
        return Ok((
            json!({
                "output": output.content,
                "exit_code": 0,
                "truncated": false,
            }),
            None,
        ));
    }

    if output.is_error {
        return Err(output.content.clone());
    }

    if tool.source == "native" && canonical == "read" {
        if let Some(raw_text) = output
            .structured_content
            .as_ref()
            .and_then(|sc| sc.get("content"))
            .and_then(Value::as_str)
        {
            return Ok((Value::String(raw_text.to_string()), None));
        }
        return Ok((Value::String(output.content.clone()), None));
    }

    if let Some(structured) = &output.structured_content {
        if !structured.is_null() {
            // Unwrap MCP App visual envelope if inner structuredContent is present.
            if structured.get("type").and_then(Value::as_str) == Some("mcp_app") {
                if let Some(inner) = structured
                    .get("toolResult")
                    .and_then(|r| r.get("structuredContent"))
                    .filter(|v| !v.is_null())
                {
                    return Ok((inner.clone(), None));
                }
            }
            return Ok((structured.clone(), None));
        }
    }

    let trimmed = output.content.trim();
    if (trimmed.starts_with('{') && trimmed.ends_with('}'))
        || (trimmed.starts_with('[') && trimmed.ends_with(']'))
    {
        if let Ok(parsed @ (Value::Object(_) | Value::Array(_))) =
            serde_json::from_str::<Value>(trimmed)
        {
            return Ok((parsed, None));
        }
    }

    Ok((Value::String(output.content.clone()), None))
}

/// When exactly one pipe stream (`stdout` OR `stderr`) offloaded to disk while the
/// companion stream stayed inline in `output.content`, merge the inline companion stream
/// using the typed `ShellToolOutcome.{stdout_offloaded, stderr_offloaded}` flags (zero
/// text heuristics, so single-line >16 KiB streams without truncation markers work too).
fn merge_offloaded_stream_with_inline(
    loaded: &str,
    inline_formatted: &str,
    stdout_offloaded: bool,
    stderr_offloaded: bool,
) -> String {
    match (stdout_offloaded, stderr_offloaded) {
        (true, false) => {
            if let Some(err_text) = extract_formatted_stream(inline_formatted, "\nstderr:\n", "")
                .filter(|s| !s.trim().is_empty())
            {
                if loaded.ends_with('\n') {
                    format!("{loaded}stderr:\n{err_text}")
                } else {
                    format!("{loaded}\nstderr:\n{err_text}")
                }
            } else {
                loaded.to_string()
            }
        }
        (false, true) => {
            if let Some(out_text) =
                extract_formatted_stream(inline_formatted, "stdout:\n", "\nstderr:\n")
                    .filter(|s| !s.trim().is_empty())
            {
                if out_text.ends_with('\n') {
                    format!("stdout:\n{out_text}stderr:\n{loaded}")
                } else {
                    format!("stdout:\n{out_text}\nstderr:\n{loaded}")
                }
            } else {
                loaded.to_string()
            }
        }
        (true, true) | (false, false) => loaded.to_string(),
    }
}

fn extract_formatted_stream<'a>(
    formatted: &'a str,
    start_marker: &str,
    end_marker: &str,
) -> Option<&'a str> {
    let start = formatted.find(start_marker)? + start_marker.len();
    let rest = &formatted[start..];
    if end_marker.is_empty() {
        Some(rest)
    } else if let Some(end) = rest.find(end_marker) {
        Some(&rest[..end])
    } else {
        Some(rest)
    }
}

fn truncate_utf8_boundary(bytes: &mut Vec<u8>, max_bytes: usize) {
    if bytes.len() <= max_bytes {
        return;
    }
    bytes.truncate(max_bytes);
    let tail_start = bytes.len().saturating_sub(4);
    if let Err(err) = std::str::from_utf8(&bytes[tail_start..]) {
        if err.error_len().is_none() {
            bytes.truncate(tail_start + err.valid_up_to());
        }
    }
}

fn read_trusted_offloaded_logs(paths: &[PathBuf]) -> Option<(String, bool)> {
    let mut combined = Vec::new();
    let mut truncated = false;
    for path in paths {
        let Ok(file) = std::fs::File::open(path) else {
            continue;
        };
        let remaining = MAX_BASH_OFFLOAD_READ_BYTES.saturating_sub(combined.len());
        if remaining == 0 {
            truncated = true;
            break;
        }
        let mut chunk = Vec::new();
        // Read 1 extra byte to detect whether the file exceeds our 256 KiB cap.
        if file
            .take((remaining + 1) as u64)
            .read_to_end(&mut chunk)
            .is_err()
        {
            continue;
        }
        if chunk.len() > remaining {
            truncate_utf8_boundary(&mut chunk, remaining);
            truncated = true;
        }
        if !combined.is_empty() && !chunk.is_empty() {
            combined.push(b'\n');
        }
        combined.extend_from_slice(&chunk);
    }
    if combined.is_empty() {
        return None;
    }
    Some((String::from_utf8_lossy(&combined).into_owned(), truncated))
}

#[allow(clippy::too_many_arguments)]
fn handle_subcall_outcome(
    outcome: SubCallOutcome,
    resp_tx: &Option<tokio::sync::mpsc::UnboundedSender<VmResponse>>,
    redactions: &VaultRedactions,
    cumulative_ingress_bytes: &mut usize,
    consecutive_failures: &mut HashMap<(String, String), u32>,
    progress_state: &mut RunProgressState,
    touched: &mut TouchedFilesTracker,
    citations: &mut CitationHoister,
    artifacts: &mut Vec<ChatToolArtifact>,
    artifact_ids_seen: &mut HashSet<String>,
    follow_up_messages: &mut Vec<ModelMessage>,
) -> Option<String> {
    progress_state.running_count = progress_state.running_count.saturating_sub(1);
    let loop_key = (outcome.tool.openai_tool_name(), outcome.args_key.clone());

    match outcome.result {
        SubCallExecutionResult::FatalHookError(hook_err) => {
            if let Some(entry) = progress_state
                .entries
                .iter_mut()
                .find(|e| e.seq == outcome.seq)
            {
                entry.status = "error".to_string();
                entry.duration_ms = outcome.duration_ms;
                entry.error = Some(redact_vault_secrets(&hook_err, redactions));
            }
            progress_state.failed_count += 1;
            return Some(hook_err);
        }
        SubCallExecutionResult::Rejected {
            status,
            error,
            summary,
            touched_unbounded,
        } => {
            if touched_unbounded {
                touched.unbounded = true;
            }
            let fail_count = consecutive_failures.entry(loop_key).or_insert(0);
            *fail_count += 1;
            let vm_error = if *fail_count >= MAX_CONSECUTIVE_IDENTICAL_FAILURES {
                format!(
                    "LoopGuardError: `{}` failed {MAX_CONSECUTIVE_IDENTICAL_FAILURES} consecutive times with identical arguments. Last error: {error}",
                    outcome.tool.openai_tool_name()
                )
            } else {
                error.clone()
            };
            if let Some(entry) = progress_state
                .entries
                .iter_mut()
                .find(|e| e.seq == outcome.seq)
            {
                entry.status = status.to_string();
                entry.duration_ms = outcome.duration_ms;
                if !summary.is_empty() {
                    entry.summary = summary;
                }
                entry.error = Some(error);
            }
            if status == "skipped" {
                progress_state.skipped_count += 1;
            } else {
                progress_state.failed_count += 1;
            }
            send_vm_error(resp_tx, outcome.vm_call_id, &vm_error);
            None
        }
        SubCallExecutionResult::Success {
            mut payload,
            structured_content,
            artifacts: sub_artifacts,
            follow_up_messages: sub_follow_ups,
            summary,
            touched_unbounded,
        } => {
            consecutive_failures.remove(&loop_key);
            if touched_unbounded {
                touched.unbounded = true;
            }
            record_touched_files(
                touched,
                &outcome.tool,
                &outcome.args,
                structured_content.as_ref(),
            );
            citations.ingest(&outcome.tool, structured_content.as_ref());
            for artifact in sub_artifacts {
                if let Some(id) = &artifact.id {
                    if !artifact_ids_seen.insert(id.clone()) {
                        continue;
                    }
                }
                artifacts.push(artifact);
            }
            for msg in sub_follow_ups {
                if follow_up_messages.len() < MAX_BUBBLED_FOLLOW_UP_MESSAGES {
                    follow_up_messages.push(msg);
                }
            }

            // Redact JSON payload one more time before measuring & crossing into VM.
            redactions.redact_json(&mut payload);
            let payload_bytes = serde_json::to_string(&payload)
                .map(|s| s.len())
                .unwrap_or(usize::MAX);

            if payload_bytes > MAX_SINGLE_INGRESS_BYTES
                || cumulative_ingress_bytes.saturating_add(payload_bytes)
                    > MAX_CUMULATIVE_INGRESS_BYTES
            {
                let err = format!(
                    "IngressBudgetError: Result from `{}` ({payload_bytes} bytes) exceeds ingress budget (limit 512 KiB/call, {}/{} bytes cumulative). Paginate, use smaller offset/limit, or filter at the source.",
                    outcome.tool.openai_tool_name(),
                    *cumulative_ingress_bytes,
                    MAX_CUMULATIVE_INGRESS_BYTES
                );
                if let Some(entry) = progress_state
                    .entries
                    .iter_mut()
                    .find(|e| e.seq == outcome.seq)
                {
                    entry.status = "error".to_string();
                    entry.duration_ms = outcome.duration_ms;
                    entry.error = Some(err.clone());
                }
                progress_state.failed_count += 1;
                send_vm_error(resp_tx, outcome.vm_call_id, &err);
                return None;
            }

            *cumulative_ingress_bytes += payload_bytes;
            if let Some(entry) = progress_state
                .entries
                .iter_mut()
                .find(|e| e.seq == outcome.seq)
            {
                entry.status = "success".to_string();
                entry.duration_ms = outcome.duration_ms;
                if !summary.is_empty() {
                    entry.summary = summary;
                }
            }
            progress_state.completed_count += 1;
            if let Some(tx) = resp_tx {
                let _ = tx.send(VmResponse::ToolResult {
                    id: outcome.vm_call_id,
                    ok: true,
                    payload,
                });
            }
            None
        }
    }
}

fn record_touched_files(
    touched: &mut TouchedFilesTracker,
    tool: &ChatToolDefinition,
    args: &Value,
    structured: Option<&Value>,
) {
    if tool.source != "native" {
        return;
    }
    let canonical = crate::mcp::types::canonical_tool_name(&tool.name);
    match canonical {
        "read" => {
            if let Some(path) = args.get("path").and_then(Value::as_str) {
                touched.record_read(path);
            }
            if let Some(paths) = args.get("paths").and_then(Value::as_array) {
                for path in paths.iter().filter_map(Value::as_str) {
                    touched.record_read(path);
                }
            }
        }
        "write" | "edit" => {
            let mut recorded_from_structured = false;
            if let Some(files) = structured
                .and_then(|sc| sc.get("files"))
                .and_then(Value::as_array)
            {
                for file in files {
                    if file.get("operation").and_then(Value::as_str) == Some("noop") {
                        continue;
                    }
                    if let Some(path) = file.get("path").and_then(Value::as_str) {
                        touched.record_modified(path);
                        recorded_from_structured = true;
                    }
                }
            }
            if !recorded_from_structured {
                if let Some(path) = args.get("path").and_then(Value::as_str) {
                    touched.record_modified(path);
                }
            }
        }
        "bash" => {
            touched.unbounded = true;
        }
        _ => {}
    }
}

fn send_vm_error(
    resp_tx: &Option<tokio::sync::mpsc::UnboundedSender<VmResponse>>,
    id: u64,
    message: &str,
) {
    if let Some(tx) = resp_tx {
        let payload = if let Some((prefix, rest)) = message.split_once(": ") {
            if !prefix.is_empty()
                && prefix.ends_with("Error")
                && prefix
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_')
            {
                json!({ "name": prefix, "message": rest })
            } else {
                json!({ "message": message })
            }
        } else {
            json!({ "message": message })
        };
        let _ = tx.send(VmResponse::ToolResult {
            id,
            ok: false,
            payload,
        });
    }
}

#[allow(clippy::too_many_arguments)]
async fn emit_progress(
    parent_progress: &ToolProgress,
    base_card: &AgentToolCall,
    progress_state: &RunProgressState,
    started: Instant,
    touched: &TouchedFilesTracker,
    citations: &CitationHoister,
    redactions: &VaultRedactions,
    last_emit: &mut Option<Instant>,
    force: bool,
) {
    let now = Instant::now();
    if !force && last_emit.is_some_and(|prev| now.duration_since(prev) < PROGRESS_THROTTLE) {
        return;
    }
    *last_emit = Some(now);
    let mut card = base_card.clone();
    card.structured_content =
        Some(progress_state.build_structured_content(started, touched, citations, redactions));
    parent_progress.updated(&card).await;
}

fn format_console_lines(lines: &[(String, String)], redactions: &VaultRedactions) -> String {
    lines
        .iter()
        .map(|(level, text)| {
            let clean = redact_vault_secrets(text, redactions);
            if level == "log" || level == "info" {
                clean
            } else {
                format!("[{level}] {clean}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn format_final_output(
    script_result: Option<ScriptResult>,
    streamed_console: &[(String, String)],
    progress_state: &mut RunProgressState,
    wall_timed_out: bool,
    wall_timeout_ms: u64,
    redactions: &VaultRedactions,
) -> (String, bool) {
    if progress_state.cancelled {
        let mut parts = vec!["[Cancelled by user]".to_string()];
        let logs = format_console_lines(streamed_console, redactions);
        if !logs.is_empty() {
            parts.push(logs);
        }
        return (parts.join("\n\n"), true);
    }

    if wall_timed_out {
        let mut parts = vec![format!(
            "WallTimeoutError: Script exceeded wall-clock limit of {wall_timeout_ms}ms (excluding approval wait time)."
        )];
        let logs = format_console_lines(streamed_console, redactions);
        if !logs.is_empty() {
            parts.push(logs);
        }
        return (parts.join("\n\n"), true);
    }

    match script_result {
        Some(ScriptResult::Ok {
            value,
            console,
            cpu_ms,
        }) => {
            progress_state.cpu_ms = cpu_ms;
            let effective_console = if console.is_empty() {
                streamed_console
            } else {
                console.as_slice()
            };
            let logs = format_console_lines(effective_console, redactions);
            let mut parts = Vec::new();
            if progress_state.steer_interrupted {
                parts.push(
                    "[Stopped early: user sent a steering message; partial results below]"
                        .to_string(),
                );
            }
            match value {
                Some(Value::String(s)) => {
                    parts.push(redact_vault_secrets(&s, redactions));
                    if !logs.is_empty() {
                        parts.push(format!("[console]\n{logs}"));
                    }
                }
                Some(Value::Null) => {
                    parts.push("null".to_string());
                    if !logs.is_empty() {
                        parts.push(format!("[console]\n{logs}"));
                    }
                }
                Some(mut v) => {
                    redactions.redact_json(&mut v);
                    let rendered =
                        serde_json::to_string_pretty(&v).unwrap_or_else(|_| v.to_string());
                    parts.push(rendered);
                    if !logs.is_empty() {
                        parts.push(format!("[console]\n{logs}"));
                    }
                }
                None => {
                    if !logs.is_empty() {
                        parts.push(logs);
                    } else if parts.is_empty() {
                        parts.push("(script completed with no return value)".to_string());
                    }
                }
            }
            (parts.join("\n\n"), false)
        }
        Some(ScriptResult::Err {
            kind,
            message,
            stack,
            console,
            cpu_ms,
        }) => {
            progress_state.cpu_ms = cpu_ms;
            let effective_console = if console.is_empty() {
                streamed_console
            } else {
                console.as_slice()
            };
            let logs = format_console_lines(effective_console, redactions);
            if progress_state.steer_interrupted
                && (message.contains("SteerInterruptedError")
                    || kind == "SteerInterruptedError"
                    || kind == "AbortError")
            {
                let mut parts = vec![
                    "[Stopped early: user sent a steering message; partial results below]"
                        .to_string(),
                ];
                if !logs.is_empty() {
                    parts.push(logs);
                }
                return (parts.join("\n\n"), false);
            }
            let mut parts = Vec::new();
            let header = if message.starts_with(&kind) {
                redact_vault_secrets(&message, redactions)
            } else {
                format!("{kind}: {}", redact_vault_secrets(&message, redactions))
            };
            parts.push(header);
            if let Some(stack) = stack.filter(|s| !s.trim().is_empty()) {
                parts.push(redact_vault_secrets(stack.trim(), redactions));
            }
            if kind == "TypeError" && !progress_state.entries.is_empty() {
                parts.push(
                    "Hint: `tools.read` returns a raw string; `tools.glob` returns `{matches:[{path}], truncated}`; `tools.grep` returns `{matches:[{path,line,text}], files?}`; `tools.web_search` returns `{queries, citations:[{title,url,snippet}]}`; `tools.knowledge_search` returns `{hits}`; `tools.bash` returns `{output, exit_code, truncated}`; other JSON/MCP tools return JS objects/arrays directly. Call `tools.tool_search({query})` for exact signatures."
                        .to_string(),
                );
            }
            if !logs.is_empty() {
                parts.push(format!("[console]\n{logs}"));
            }
            (parts.join("\n\n"), true)
        }
        None => {
            if progress_state.steer_interrupted {
                let mut parts = vec![
                    "[Stopped early: user sent a steering message; partial results below]"
                        .to_string(),
                ];
                let logs = format_console_lines(streamed_console, redactions);
                if !logs.is_empty() {
                    parts.push(logs);
                }
                return (parts.join("\n\n"), false);
            }
            let mut parts = vec!["code_exec sandbox terminated unexpectedly.".to_string()];
            let logs = format_console_lines(streamed_console, redactions);
            if !logs.is_empty() {
                parts.push(logs);
            }
            (parts.join("\n\n"), true)
        }
    }
}
