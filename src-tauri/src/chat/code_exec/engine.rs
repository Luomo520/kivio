//! QuickJS-NG sandbox engine for Kivio native Code Mode (`code_exec`).
//!
//! Runs pure ES2023 JavaScript on Tokio's warm `spawn_blocking` thread pool with:
//! - Hard heap (`set_memory_limit`) and JS stack (`set_max_stack_size`) caps
//! - Active-CPU + approval-paused wall-clock + external cancellation interrupt handler
//!   (covering bytecode loops, `libregexp` ReDoS backtracking, and microtask loops)
//! - Bounded Rust-side `rquickjs::Value` -> `serde_json::Value` walker immune to
//!   DAG memory bombs, deep nesting stack overflows, prototype pollution, and `toJSON()`
//! - Stalled-promise detection and RAII concurrency permit / thread cleanup.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use rquickjs::context::{intrinsic, EvalOptions};
use rquickjs::function::{Opt, Rest, This};
use rquickjs::object::Property;
use rquickjs::promise::PromiseState;
use rquickjs::{
    qjs, Atom, Context, Ctx, Error as QjsError, Exception, Filter, Function, Object, Promise,
    Runtime, Type, Value,
};

pub(super) const MAX_ACTIVE_SCRIPTS: usize = 8;
pub(super) const VM_HEAP_LIMIT_BYTES: usize = 64 * 1024 * 1024;
pub(super) const VM_STACK_LIMIT_BYTES: usize = 512 * 1024;
pub(super) const MAX_CPU_TIME_MS: u64 = 15_000;
pub(super) const MAX_FFI_VALUE_BYTES: usize = 512 * 1024;
pub(super) const MAX_FFI_DEPTH: usize = 32;
pub(super) const MAX_FFI_NODES: usize = 10_000;
pub(super) const MAX_CONSOLE_ITEMS: usize = 10_000;
pub(super) const MAX_CONSOLE_BYTES: usize = 2 * 1024 * 1024;

const PERMIT_ACQUIRE_TIMEOUT: Duration = Duration::from_secs(30);
const JOBS_PER_POLL: usize = 32;
const REQ_CHANNEL_CAPACITY: usize = 64;
const MAX_INFLIGHT_HOST_CALLS: usize = 128;
const MAX_TOTAL_HOST_CALLS: usize = 256;
const BLOCKING_POLL_SLICE: Duration = Duration::from_millis(25);
const DONE_SEND_TIMEOUT: Duration = Duration::from_millis(500);
const MAX_JSON_TO_JS_DEPTH: usize = 128;

const ABORT_NONE: u8 = 0;
const ABORT_CANCELLED: u8 = 1;
const ABORT_CPU_LIMIT: u8 = 2;
const ABORT_WALL_TIMEOUT: u8 = 3;

const TS_SYNTAX_HINT: &str =
    "code_exec executes ES2023 JavaScript (type-only TS annotations are stripped, but runtime TS syntax like `enum`/`namespace` is unsupported).";

static ACTIVE_SCRIPT_PERMITS: LazyLock<Arc<tokio::sync::Semaphore>> =
    LazyLock::new(|| Arc::new(tokio::sync::Semaphore::new(MAX_ACTIVE_SCRIPTS)));

/// Thread-safe wall-clock pause tracker so interactive approval waits never
/// count toward a script's wall-clock timeout.
pub(super) struct ApprovalClockPauser {
    origin: Instant,
    active_pauses: AtomicUsize,
    paused_ns: AtomicU64,
    current_pause_start_ns: AtomicU64,
    transition_lock: parking_lot::Mutex<()>,
}

impl Default for ApprovalClockPauser {
    fn default() -> Self {
        Self::new()
    }
}

impl ApprovalClockPauser {
    pub(super) fn new() -> Self {
        Self {
            origin: Instant::now(),
            active_pauses: AtomicUsize::new(0),
            paused_ns: AtomicU64::new(0),
            current_pause_start_ns: AtomicU64::new(u64::MAX),
            transition_lock: parking_lot::Mutex::new(()),
        }
    }

    /// Pauses wall-clock timeout accounting until the returned RAII guard drops.
    /// Supports nested or concurrent guards safely.
    pub(super) fn pause(&self) -> PauseGuard<'_> {
        let _guard = self.transition_lock.lock();
        if self.active_pauses.load(Ordering::Relaxed) == 0 {
            let now_ns = elapsed_ns(self.origin);
            self.current_pause_start_ns.store(now_ns, Ordering::Release);
        }
        self.active_pauses.fetch_add(1, Ordering::Release);
        PauseGuard { pauser: self }
    }

    /// Returns elapsed wall-clock milliseconds since `started`, excluding any
    /// time spent while at least one `PauseGuard` was active.
    pub(super) fn effective_elapsed_ms(&self, started: Instant) -> u64 {
        let total_paused_ns: u128 = if self.active_pauses.load(Ordering::Acquire) == 0 {
            // Fast lock-free path: `drop` updates `paused_ns` before decrementing
            // `active_pauses` to 0 with Release ordering.
            self.paused_ns.load(Ordering::Acquire) as u128
        } else {
            let _guard = self.transition_lock.lock();
            let base = self.paused_ns.load(Ordering::Acquire) as u128;
            let start = self.current_pause_start_ns.load(Ordering::Acquire);
            if start != u64::MAX {
                let now = elapsed_ns(self.origin);
                base.saturating_add(now.saturating_sub(start) as u128)
            } else {
                base
            }
        };
        let elapsed = started.elapsed().as_nanos();
        (elapsed.saturating_sub(total_paused_ns) / 1_000_000) as u64
    }

    pub(super) fn is_paused(&self) -> bool {
        self.active_pauses.load(Ordering::Acquire) > 0
    }
}

#[cfg(test)]
pub(super) fn available_script_permits() -> usize {
    ACTIVE_SCRIPT_PERMITS.available_permits()
}

/// RAII guard returned by [`ApprovalClockPauser::pause`].
pub(super) struct PauseGuard<'a> {
    pauser: &'a ApprovalClockPauser,
}

impl Drop for PauseGuard<'_> {
    fn drop(&mut self) {
        let _guard = self.pauser.transition_lock.lock();
        let prev = self.pauser.active_pauses.load(Ordering::Relaxed);
        if prev <= 1 {
            let start = self
                .pauser
                .current_pause_start_ns
                .swap(u64::MAX, Ordering::AcqRel);
            if start != u64::MAX {
                let now = elapsed_ns(self.pauser.origin);
                let delta = now.saturating_sub(start);
                self.pauser.paused_ns.fetch_add(delta, Ordering::Release);
            }
            self.pauser.active_pauses.store(0, Ordering::Release);
        } else {
            self.pauser.active_pauses.store(prev - 1, Ordering::Release);
        }
    }
}

#[inline]
fn elapsed_ns(origin: Instant) -> u64 {
    origin.elapsed().as_nanos().min(u64::MAX as u128) as u64
}

#[derive(Debug, Clone)]
pub(super) struct EngineConfig {
    pub code: String,
    pub tool_names: Vec<(String, String)>,
    pub cpu_budget_ms: u64,
    pub wall_timeout_ms: u64,
    pub heap_limit_bytes: usize,
    pub stack_limit_bytes: usize,
}

#[derive(Debug)]
pub(super) enum VmRequest {
    ToolCall {
        id: u64,
        name: String,
        args: serde_json::Value,
    },
    Console {
        level: String,
        text: String,
    },
    Done(ScriptResult),
}

#[derive(Debug)]
pub(super) enum VmResponse {
    ToolResult {
        id: u64,
        ok: bool,
        payload: serde_json::Value,
    },
    Abort {
        reason: String,
    },
}

#[derive(Debug, Clone)]
pub(super) enum ScriptResult {
    Ok {
        value: Option<serde_json::Value>,
        console: Vec<(String, String)>,
        cpu_ms: u64,
    },
    Err {
        kind: String,
        message: String,
        stack: Option<String>,
        console: Vec<(String, String)>,
        cpu_ms: u64,
    },
}

pub(super) struct RunningVm {
    pub req_rx: tokio::sync::mpsc::Receiver<VmRequest>,
    pub resp_tx: tokio::sync::mpsc::UnboundedSender<VmResponse>,
    pub interrupt_flag: Arc<AtomicBool>,
    pub clock_pauser: Arc<ApprovalClockPauser>,
    pub join: tokio::task::JoinHandle<()>,
}

impl Drop for RunningVm {
    fn drop(&mut self) {
        self.interrupt_flag.store(true, Ordering::Release);
    }
}

/// Acquires a global `MAX_ACTIVE_SCRIPTS` concurrency slot (30s timeout) and
/// spawns a QuickJS-NG sandbox on Tokio's warm `spawn_blocking` thread pool.
pub(super) async fn spawn_vm(config: EngineConfig) -> Result<RunningVm, String> {
    let permit = tokio::time::timeout(
        PERMIT_ACQUIRE_TIMEOUT,
        ACTIVE_SCRIPT_PERMITS.clone().acquire_owned(),
    )
    .await
    .map_err(|_| {
        format!(
            "Timed out waiting for code_exec execution slot (max {MAX_ACTIVE_SCRIPTS} concurrent scripts)"
        )
    })?
    .map_err(|_| "code_exec concurrency semaphore closed".to_string())?;

    let (req_tx, req_rx) = tokio::sync::mpsc::channel::<VmRequest>(REQ_CHANNEL_CAPACITY);
    let (resp_tx, resp_rx) = tokio::sync::mpsc::unbounded_channel::<VmResponse>();
    let interrupt_flag = Arc::new(AtomicBool::new(false));
    let clock_pauser = Arc::new(ApprovalClockPauser::new());
    let rt_handle = tokio::runtime::Handle::current();

    let bg_interrupt = Arc::clone(&interrupt_flag);
    let bg_pauser = Arc::clone(&clock_pauser);
    let join = tokio::task::spawn_blocking(move || {
        // Hold the semaphore permit until the blocking thread completely exits.
        let _permit = permit;
        let result = run_vm_blocking(
            config,
            req_tx.clone(),
            resp_rx,
            bg_interrupt,
            bg_pauser,
            rt_handle.clone(),
        );
        send_done_best_effort(&req_tx, &rt_handle, result);
    });

    Ok(RunningVm {
        req_rx,
        resp_tx,
        interrupt_flag,
        clock_pauser,
        join,
    })
}

/// Tracks active JS compute time only (excluding time parked waiting for host I/O).
struct CpuAccounting {
    origin: Instant,
    accumulated_ns: AtomicU64,
    slice_start_ns: AtomicU64,
}

impl CpuAccounting {
    fn new(origin: Instant) -> Self {
        Self {
            origin,
            accumulated_ns: AtomicU64::new(0),
            slice_start_ns: AtomicU64::new(u64::MAX),
        }
    }

    #[inline]
    fn begin_slice(&self) {
        let now = elapsed_ns(self.origin);
        self.slice_start_ns.store(now, Ordering::Release);
    }

    #[inline]
    fn end_slice(&self) {
        let start = self.slice_start_ns.swap(u64::MAX, Ordering::AcqRel);
        if start != u64::MAX {
            let now = elapsed_ns(self.origin);
            self.accumulated_ns
                .fetch_add(now.saturating_sub(start), Ordering::Release);
        }
    }

    #[inline]
    fn active_ms(&self) -> u64 {
        let mut total_ns = self.accumulated_ns.load(Ordering::Acquire) as u128;
        let start = self.slice_start_ns.load(Ordering::Acquire);
        if start != u64::MAX {
            let now = elapsed_ns(self.origin);
            total_ns = total_ns.saturating_add(now.saturating_sub(start) as u128);
        }
        (total_ns / 1_000_000) as u64
    }
}

struct VmBridgeState<'js> {
    next_call_id: u64,
    total_calls: usize,
    pending_calls: HashMap<u64, (Function<'js>, Function<'js>)>,
    date_to_iso: Option<Function<'js>>,
    bigint_to_str: Option<Function<'js>>,
    error_stack_getter: Option<Function<'js>>,
    console: Vec<(String, String)>,
    console_bytes: usize,
    console_truncated: bool,
    channel_broken: bool,
    req_tx: tokio::sync::mpsc::Sender<VmRequest>,
    rt_handle: tokio::runtime::Handle,
    interrupt_flag: Arc<AtomicBool>,
    clock_pauser: Arc<ApprovalClockPauser>,
    started: Instant,
    wall_timeout_ms: u64,
    abort_reason: Arc<AtomicU8>,
    cpu: Arc<CpuAccounting>,
}

impl<'js> VmBridgeState<'js> {
    fn record_console(&mut self, level: &str, text: String) {
        if self.console_truncated {
            return;
        }
        let item_bytes = level.len().saturating_add(text.len());
        if self.console.len() >= MAX_CONSOLE_ITEMS
            || self.console_bytes.saturating_add(item_bytes) > MAX_CONSOLE_BYTES
        {
            self.console_truncated = true;
            let notice = "[console output truncated: buffer limit reached]".to_string();
            self.console.push(("warn".to_string(), notice.clone()));
            let _ = self.send_req(VmRequest::Console {
                level: "warn".to_string(),
                text: notice,
            });
            return;
        }
        self.console_bytes = self.console_bytes.saturating_add(item_bytes);
        self.console.push((level.to_string(), text.clone()));
        let _ = self.send_req(VmRequest::Console {
            level: level.to_string(),
            text,
        });
    }

    fn send_req(&mut self, msg: VmRequest) -> bool {
        match self.req_tx.try_send(msg) {
            Ok(()) => true,
            Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                self.channel_broken = true;
                false
            }
            Err(tokio::sync::mpsc::error::TrySendError::Full(mut pending)) => {
                // Pause active CPU accounting while waiting for coordinator backpressure.
                let was_active = self.cpu.slice_start_ns.load(Ordering::Acquire) != u64::MAX;
                if was_active {
                    self.cpu.end_slice();
                }
                let ok = loop {
                    if self.interrupt_flag.load(Ordering::Acquire) {
                        let _ = self.abort_reason.compare_exchange(
                            ABORT_NONE,
                            ABORT_CANCELLED,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        );
                        break false;
                    }
                    if self.wall_timeout_ms > 0
                        && self.clock_pauser.effective_elapsed_ms(self.started)
                            >= self.wall_timeout_ms
                    {
                        let _ = self.abort_reason.compare_exchange(
                            ABORT_NONE,
                            ABORT_WALL_TIMEOUT,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        );
                        break false;
                    }
                    let res = self.rt_handle.block_on(async {
                        tokio::time::timeout(BLOCKING_POLL_SLICE, self.req_tx.reserve()).await
                    });
                    match res {
                        Ok(Ok(permit)) => {
                            permit.send(pending);
                            break true;
                        }
                        Ok(Err(_)) => {
                            self.channel_broken = true;
                            break false;
                        }
                        Err(_) => {
                            // Timeout slice expired; re-check interrupt flag and retry.
                            match self.req_tx.try_send(pending) {
                                Ok(()) => break true,
                                Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                                    self.channel_broken = true;
                                    break false;
                                }
                                Err(tokio::sync::mpsc::error::TrySendError::Full(m)) => {
                                    pending = m;
                                }
                            }
                        }
                    }
                };
                if was_active {
                    self.cpu.begin_slice();
                }
                ok
            }
        }
    }
}

/// Ensures `pending_calls` (which hold JS `Function<'js>` references) are ALWAYS
/// cleared before leaving `ctx.with(...)`, breaking any Rust `Rc` <-> QuickJS cycle
/// so `JS_FreeRuntime` never trips GC leak assertions.
struct ClearPendingGuard<'js> {
    state: Rc<RefCell<VmBridgeState<'js>>>,
}

impl Drop for ClearPendingGuard<'_> {
    fn drop(&mut self) {
        let mut st = self.state.borrow_mut();
        st.pending_calls.clear();
        st.date_to_iso = None;
        st.bigint_to_str = None;
        st.error_stack_getter = None;
    }
}

fn send_done_best_effort(
    req_tx: &tokio::sync::mpsc::Sender<VmRequest>,
    rt_handle: &tokio::runtime::Handle,
    result: ScriptResult,
) {
    match req_tx.try_send(VmRequest::Done(result)) {
        Ok(()) | Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {}
        Err(tokio::sync::mpsc::error::TrySendError::Full(msg)) => {
            let _ = rt_handle.block_on(async {
                tokio::time::timeout(DONE_SEND_TIMEOUT, req_tx.send(msg)).await
            });
        }
    }
}

fn run_vm_blocking(
    config: EngineConfig,
    req_tx: tokio::sync::mpsc::Sender<VmRequest>,
    mut resp_rx: tokio::sync::mpsc::UnboundedReceiver<VmResponse>,
    interrupt_flag: Arc<AtomicBool>,
    clock_pauser: Arc<ApprovalClockPauser>,
    rt_handle: tokio::runtime::Handle,
) -> ScriptResult {
    let started = Instant::now();
    let cpu = Arc::new(CpuAccounting::new(started));
    let abort_reason = Arc::new(AtomicU8::new(ABORT_NONE));

    let heap_limit = if config.heap_limit_bytes > 0 {
        config.heap_limit_bytes
    } else {
        VM_HEAP_LIMIT_BYTES
    };
    let stack_limit = if config.stack_limit_bytes > 0 {
        config.stack_limit_bytes
    } else {
        VM_STACK_LIMIT_BYTES
    };
    let cpu_budget_ms = config.cpu_budget_ms;
    let wall_timeout_ms = config.wall_timeout_ms;

    let rt = match Runtime::new() {
        Ok(rt) => rt,
        Err(err) => {
            return ScriptResult::Err {
                kind: "EngineInitError".to_string(),
                message: format!("Failed to initialize QuickJS runtime: {err}"),
                stack: None,
                console: Vec::new(),
                cpu_ms: 0,
            };
        }
    };

    rt.set_memory_limit(heap_limit);
    rt.set_max_stack_size(stack_limit);

    // Interrupt handler covers bytecode loops, ReDoS backtracking (`lre_check_timeout`),
    // active JS CPU time limit, paused-aware wall-clock timeout, and external cancel.
    {
        let flag = Arc::clone(&interrupt_flag);
        let pauser = Arc::clone(&clock_pauser);
        let cpu_ref = Arc::clone(&cpu);
        let reason = Arc::clone(&abort_reason);
        rt.set_interrupt_handler(Some(Box::new(move || {
            if flag.load(Ordering::Acquire) {
                let _ = reason.compare_exchange(
                    ABORT_NONE,
                    ABORT_CANCELLED,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                );
                return true;
            }
            if cpu_budget_ms > 0 && cpu_ref.active_ms() >= cpu_budget_ms {
                let _ = reason.compare_exchange(
                    ABORT_NONE,
                    ABORT_CPU_LIMIT,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                );
                return true;
            }
            if wall_timeout_ms > 0 && pauser.effective_elapsed_ms(started) >= wall_timeout_ms {
                let _ = reason.compare_exchange(
                    ABORT_NONE,
                    ABORT_WALL_TIMEOUT,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                );
                return true;
            }
            false
        })));
    }

    // Pure ES2023 intrinsics ONLY: omit WeakRef/FinalizationRegistry, Performance,
    // DOMException, and explicitly strip SharedArrayBuffer/Atomics added by TypedArrays.
    let ctx = match Context::builder()
        .with::<intrinsic::Date>()
        .with::<intrinsic::Eval>()
        .with::<intrinsic::RegExpCompiler>()
        .with::<intrinsic::RegExp>()
        .with::<intrinsic::Json>()
        .with::<intrinsic::Proxy>()
        .with::<intrinsic::MapSet>()
        .with::<intrinsic::TypedArrays>()
        .with::<intrinsic::Promise>()
        .build(&rt)
    {
        Ok(ctx) => ctx,
        Err(err) => {
            return ScriptResult::Err {
                kind: "EngineInitError".to_string(),
                message: format!("Failed to initialize QuickJS context: {err}"),
                stack: None,
                console: Vec::new(),
                cpu_ms: 0,
            };
        }
    };

    ctx.with(|ctx| {
        let rt_ptr = unsafe { qjs::JS_GetRuntime(ctx.as_raw().as_ptr()) };

        // Strip forbidden non-sandbox globals (SharedArrayBuffer & Atomics are registered
        // inside JS_AddIntrinsicTypedArrays; remove any host/timer globals defensively).
        let globals = ctx.globals();
        for forbidden in [
            "SharedArrayBuffer",
            "Atomics",
            "WeakRef",
            "FinalizationRegistry",
            "performance",
            "setTimeout",
            "setInterval",
            "setImmediate",
            "clearTimeout",
            "clearInterval",
            "queueMicrotask",
        ] {
            let _ = globals.remove(forbidden);
        }

        // Capture intrinsic Date.prototype.toISOString, BigInt.prototype.toString,
        // and Error.prototype.stack getter before user code can pollute them.
        // Stored inside VmBridgeState and cleared by ClearPendingGuard so Rust
        // closures NEVER hold QuickJS GC handles across Context drop.
        let date_to_iso: Option<Function<'_>> = ctx.eval("Date.prototype.toISOString").ok();
        let bigint_to_str: Option<Function<'_>> = ctx.eval("BigInt.prototype.toString").ok();
        let error_stack_getter: Option<Function<'_>> = ctx
            .eval("Object.getOwnPropertyDescriptor(Error.prototype, 'stack')?.get")
            .ok();

        let state = Rc::new(RefCell::new(VmBridgeState {
            next_call_id: 1,
            total_calls: 0,
            pending_calls: HashMap::new(),
            date_to_iso,
            bigint_to_str,
            error_stack_getter,
            console: Vec::new(),
            console_bytes: 0,
            console_truncated: false,
            channel_broken: false,
            req_tx,
            rt_handle: rt_handle.clone(),
            interrupt_flag: Arc::clone(&interrupt_flag),
            clock_pauser: Arc::clone(&clock_pauser),
            started,
            wall_timeout_ms,
            abort_reason: Arc::clone(&abort_reason),
            cpu: Arc::clone(&cpu),
        }));
        let _clear_guard = ClearPendingGuard {
            state: Rc::clone(&state),
        };

        // Install prelude (`tools`, `console`, `inspect`) capturing intrinsics privately.
        if let Err(err) = install_prelude(&ctx, &config.tool_names, &state) {
            return build_err_from_qjs(
                &ctx,
                rt_ptr,
                heap_limit,
                err,
                &config,
                &abort_reason,
                &state,
                &cpu,
            );
        }

        // Wrap user code preserving line 1 line numbers and trailing comment safety.
        let mut wrapped = String::with_capacity(config.code.len() + 20);
        wrapped.push_str("(async () => {");
        wrapped.push_str(&config.code);
        wrapped.push_str("\n})");

        let mut eval_opts = EvalOptions::default();
        eval_opts.global = true;
        eval_opts.strict = true;
        eval_opts.filename = Some("code_exec.js".to_string());

        cpu.begin_slice();
        let async_fn: Function<'_> = match ctx.eval_with_options(wrapped.clone(), eval_opts) {
            Ok(f) => f,
            Err(first_err) => {
                // Zero-overhead fallback: only when QuickJS rejects syntax, try erasing
                // type-only TypeScript annotations via the already-bundled tree-sitter-typescript
                // parser (preserving exact line numbers) and re-compile once.
                let mut retry_fn: Option<Function<'_>> = None;
                let first_exc = if matches!(first_err, QjsError::Exception) {
                    let exc = ctx.catch();
                    let is_syntax_err = exc
                        .as_object()
                        .and_then(|o| read_data_string_prop_safe(o, "name"))
                        .as_deref()
                        == Some("SyntaxError");
                    if is_syntax_err {
                        if let Some(stripped) = strip_typescript_types_with_tree_sitter(&wrapped) {
                            let mut retry_opts = EvalOptions::default();
                            retry_opts.global = true;
                            retry_opts.strict = true;
                            retry_opts.filename = Some("code_exec.js".to_string());
                            if let Ok(f) = ctx.eval_with_options(stripped, retry_opts) {
                                retry_fn = Some(f);
                            } else {
                                // Discard retry exception and surface the original SyntaxError.
                                let _ = ctx.catch();
                            }
                        }
                    }
                    Some(exc)
                } else {
                    None
                };
                match retry_fn {
                    Some(f) => f,
                    None => {
                        cpu.end_slice();
                        if let Some(exc) = first_exc {
                            let (date_fn, bigint_fn) = {
                                let st = state.borrow();
                                (st.date_to_iso.clone(), st.bigint_to_str.clone())
                            };
                            return build_err_from_value(
                                &ctx,
                                rt_ptr,
                                heap_limit,
                                exc,
                                &config,
                                &abort_reason,
                                &state,
                                &cpu,
                                date_fn.as_ref(),
                                bigint_fn.as_ref(),
                            );
                        }
                        return build_err_from_qjs(
                            &ctx,
                            rt_ptr,
                            heap_limit,
                            first_err,
                            &config,
                            &abort_reason,
                            &state,
                            &cpu,
                        );
                    }
                }
            }
        };

        let main_promise: Promise<'_> = match async_fn.call(()) {
            Ok(p) => p,
            Err(err) => {
                cpu.end_slice();
                return build_err_from_qjs(
                    &ctx,
                    rt_ptr,
                    heap_limit,
                    err,
                    &config,
                    &abort_reason,
                    &state,
                    &cpu,
                );
            }
        };
        cpu.end_slice();

        // Cooperative microtask & host-call event loop.
        loop {
            if let Some(limit_err) = check_execution_limits(
                &interrupt_flag,
                &clock_pauser,
                started,
                cpu_budget_ms,
                wall_timeout_ms,
                &abort_reason,
                &state,
                &cpu,
            ) {
                return limit_err;
            }

            // Drain up to JOBS_PER_POLL (32) microtask jobs before re-checking limits.
            let mut ran_any = false;
            let mut job_exception: Option<Value<'_>> = None;

            cpu.begin_slice();
            for _ in 0..JOBS_PER_POLL {
                let mut job_ctx: *mut qjs::JSContext = std::ptr::null_mut();
                let rc = unsafe { qjs::JS_ExecutePendingJob(rt_ptr, &mut job_ctx) };
                if rc == 0 {
                    break;
                } else if rc > 0 {
                    ran_any = true;
                } else {
                    ran_any = true;
                    if !job_ctx.is_null() {
                        let raw_exc = unsafe { qjs::JS_GetException(job_ctx) };
                        job_exception = Some(unsafe { Value::from_raw(ctx.clone(), raw_exc) });
                    }
                    break;
                }
            }
            cpu.end_slice();

            if let Some(exc) = job_exception {
                let (date_fn, bigint_fn) = {
                    let st = state.borrow();
                    (st.date_to_iso.clone(), st.bigint_to_str.clone())
                };
                return build_err_from_value(
                    &ctx,
                    rt_ptr,
                    heap_limit,
                    exc,
                    &config,
                    &abort_reason,
                    &state,
                    &cpu,
                    date_fn.as_ref(),
                    bigint_fn.as_ref(),
                );
            }

            if let Some(limit_err) = check_execution_limits(
                &interrupt_flag,
                &clock_pauser,
                started,
                cpu_budget_ms,
                wall_timeout_ms,
                &abort_reason,
                &state,
                &cpu,
            ) {
                return limit_err;
            }

            if state.borrow().channel_broken {
                return ScriptResult::Err {
                    kind: "InterruptedError".to_string(),
                    message: "Host communication channel closed".to_string(),
                    stack: None,
                    console: take_console(&state),
                    cpu_ms: cpu.active_ms(),
                };
            }

            match main_promise.state() {
                PromiseState::Resolved => {
                    let val = match main_promise.result::<Value<'_>>() {
                        Some(Ok(v)) => v,
                        Some(Err(err)) => {
                            return build_err_from_qjs(
                                &ctx,
                                rt_ptr,
                                heap_limit,
                                err,
                                &config,
                                &abort_reason,
                                &state,
                                &cpu,
                            );
                        }
                        None => Value::new_undefined(ctx.clone()),
                    };
                    let (date_fn, bigint_fn) = {
                        let st = state.borrow();
                        (st.date_to_iso.clone(), st.bigint_to_str.clone())
                    };
                    return finalize_resolved_value(
                        &ctx,
                        val,
                        &config,
                        &abort_reason,
                        &state,
                        &cpu,
                        date_fn.as_ref(),
                        bigint_fn.as_ref(),
                    );
                }
                PromiseState::Rejected => {
                    let _ = main_promise.result::<Value<'_>>();
                    let exc = ctx.catch();
                    let (date_fn, bigint_fn) = {
                        let st = state.borrow();
                        (st.date_to_iso.clone(), st.bigint_to_str.clone())
                    };
                    return build_err_from_value(
                        &ctx,
                        rt_ptr,
                        heap_limit,
                        exc,
                        &config,
                        &abort_reason,
                        &state,
                        &cpu,
                        date_fn.as_ref(),
                        bigint_fn.as_ref(),
                    );
                }
                PromiseState::Pending => {}
            }

            if ran_any && unsafe { qjs::JS_IsJobPending(rt_ptr) } {
                continue;
            }

            // No microtasks remain and main_promise is still Pending:
            // if no host tool calls are in-flight, this promise can never settle.
            if state.borrow().pending_calls.is_empty() {
                return ScriptResult::Err {
                    kind: "StalledPromiseError".to_string(),
                    message: "Script ended with an unsettled Promise and no pending tool calls."
                        .to_string(),
                    stack: None,
                    console: take_console(&state),
                    cpu_ms: cpu.active_ms(),
                };
            }

            // Park outside active CPU accounting while waiting for host tool results.
            match recv_response_bounded(
                &mut resp_rx,
                &rt_handle,
                &interrupt_flag,
                &clock_pauser,
                started,
                wall_timeout_ms,
            ) {
                RecvOutcome::Response(first) => {
                    let mut batch = vec![first];
                    while let Ok(more) = resp_rx.try_recv() {
                        batch.push(more);
                    }
                    for resp in batch {
                        match resp {
                            VmResponse::ToolResult { id, ok, payload } => {
                                if let Err(err) =
                                    deliver_tool_result(&ctx, &state, &cpu, id, ok, payload)
                                {
                                    return build_err_from_qjs(
                                        &ctx,
                                        rt_ptr,
                                        heap_limit,
                                        err,
                                        &config,
                                        &abort_reason,
                                        &state,
                                        &cpu,
                                    );
                                }
                            }
                            VmResponse::Abort { reason } => {
                                return ScriptResult::Err {
                                    kind: "AbortError".to_string(),
                                    message: reason,
                                    stack: None,
                                    console: take_console(&state),
                                    cpu_ms: cpu.active_ms(),
                                };
                            }
                        }
                    }
                }
                RecvOutcome::ChannelClosed | RecvOutcome::Interrupted => {
                    return ScriptResult::Err {
                        kind: "InterruptedError".to_string(),
                        message: "Script execution interrupted".to_string(),
                        stack: None,
                        console: take_console(&state),
                        cpu_ms: cpu.active_ms(),
                    };
                }
                RecvOutcome::WallTimeout => {
                    return ScriptResult::Err {
                        kind: "TimeoutError".to_string(),
                        message: format!(
                            "Script exceeded wall-clock timeout of {wall_timeout_ms}ms"
                        ),
                        stack: None,
                        console: take_console(&state),
                        cpu_ms: cpu.active_ms(),
                    };
                }
            }
        }
    })
}

enum RecvOutcome {
    Response(VmResponse),
    ChannelClosed,
    Interrupted,
    WallTimeout,
}

fn recv_response_bounded(
    resp_rx: &mut tokio::sync::mpsc::UnboundedReceiver<VmResponse>,
    rt_handle: &tokio::runtime::Handle,
    interrupt_flag: &AtomicBool,
    clock_pauser: &ApprovalClockPauser,
    started: Instant,
    wall_timeout_ms: u64,
) -> RecvOutcome {
    loop {
        if let Ok(resp) = resp_rx.try_recv() {
            return RecvOutcome::Response(resp);
        }
        if interrupt_flag.load(Ordering::Acquire) {
            return RecvOutcome::Interrupted;
        }
        if wall_timeout_ms > 0 && clock_pauser.effective_elapsed_ms(started) >= wall_timeout_ms {
            return RecvOutcome::WallTimeout;
        }
        let wait = if wall_timeout_ms > 0 && !clock_pauser.is_paused() {
            let elapsed = clock_pauser.effective_elapsed_ms(started);
            let rem = wall_timeout_ms.saturating_sub(elapsed).max(1);
            Duration::from_millis(rem).min(BLOCKING_POLL_SLICE)
        } else {
            BLOCKING_POLL_SLICE
        };

        match rt_handle.block_on(async { tokio::time::timeout(wait, resp_rx.recv()).await }) {
            Ok(Some(resp)) => return RecvOutcome::Response(resp),
            Ok(None) => return RecvOutcome::ChannelClosed,
            Err(_) => continue,
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn check_execution_limits<'js>(
    interrupt_flag: &AtomicBool,
    clock_pauser: &ApprovalClockPauser,
    started: Instant,
    cpu_budget_ms: u64,
    wall_timeout_ms: u64,
    abort_reason: &AtomicU8,
    state: &Rc<RefCell<VmBridgeState<'js>>>,
    cpu: &CpuAccounting,
) -> Option<ScriptResult> {
    let reason = abort_reason.load(Ordering::Acquire);
    if reason == ABORT_CANCELLED || interrupt_flag.load(Ordering::Acquire) {
        return Some(ScriptResult::Err {
            kind: "InterruptedError".to_string(),
            message: "Script execution interrupted".to_string(),
            stack: None,
            console: take_console(state),
            cpu_ms: cpu.active_ms(),
        });
    }
    if reason == ABORT_CPU_LIMIT || (cpu_budget_ms > 0 && cpu.active_ms() >= cpu_budget_ms) {
        return Some(ScriptResult::Err {
            kind: "CpuTimeoutError".to_string(),
            message: format!("Script exceeded CPU time limit of {cpu_budget_ms}ms"),
            stack: None,
            console: take_console(state),
            cpu_ms: cpu.active_ms(),
        });
    }
    if reason == ABORT_WALL_TIMEOUT
        || (wall_timeout_ms > 0 && clock_pauser.effective_elapsed_ms(started) >= wall_timeout_ms)
    {
        return Some(ScriptResult::Err {
            kind: "TimeoutError".to_string(),
            message: format!("Script exceeded wall-clock timeout of {wall_timeout_ms}ms"),
            stack: None,
            console: take_console(state),
            cpu_ms: cpu.active_ms(),
        });
    }
    None
}

fn install_prelude<'js>(
    ctx: &Ctx<'js>,
    tool_names: &[(String, String)],
    state: &Rc<RefCell<VmBridgeState<'js>>>,
) -> rquickjs::Result<()> {
    // Partition tool_names into exact wire names, unique aliases, and colliding aliases.
    let mut ident_counts: HashMap<&str, HashSet<&str>> = HashMap::new();
    let mut exact_wires: Vec<String> = Vec::with_capacity(tool_names.len());
    let mut seen_wires: HashSet<&str> = HashSet::new();

    for (ident, wire) in tool_names {
        if seen_wires.insert(wire.as_str()) {
            exact_wires.push(wire.clone());
        }
        if !ident.is_empty() {
            ident_counts
                .entry(ident.as_str())
                .or_default()
                .insert(wire.as_str());
        }
    }

    let mut alias_idents: Vec<String> = Vec::new();
    let mut alias_wires: Vec<String> = Vec::new();
    let mut colliding_idents: Vec<String> = Vec::new();
    for (ident, wires) in ident_counts {
        if wires.len() == 1 {
            let wire = *wires.iter().next().unwrap();
            if ident != wire {
                alias_idents.push(ident.to_string());
                alias_wires.push(wire.to_string());
            }
        } else {
            colliding_idents.push(ident.to_string());
        }
    }

    // Host bridge function passed ONLY to the prelude closure (never placed on globalThis).
    let state_for_call = Rc::clone(state);
    let host_call = Function::new(
        ctx.clone(),
        move |ctx: Ctx<'js>,
              wire_name: String,
              raw_args: Opt<Value<'js>>|
              -> rquickjs::Result<Promise<'js>> {
            let (promise, resolve, reject) = ctx.promise()?;

            // Enforce strict VM-side in-flight and total call caps so synchronous
            // bursts (e.g. firing 200+ unawaited `tools.*` calls) reject cleanly
            // without backpressuring or growing channels unboundedly.
            {
                let st = state_for_call.borrow();
                if st.pending_calls.len() >= MAX_INFLIGHT_HOST_CALLS {
                    let err_obj = make_js_error(
                        &ctx,
                        "CallBudgetError",
                        &format!(
                            "Too many concurrent pending tool calls (max {MAX_INFLIGHT_HOST_CALLS} in-flight); await pending calls before starting more."
                        ),
                    )?;
                    let _ = reject.call::<_, ()>((err_obj,));
                    return Ok(promise);
                }
                if st.total_calls >= MAX_TOTAL_HOST_CALLS {
                    let err_obj = make_js_error(
                        &ctx,
                        "CallBudgetError",
                        &format!(
                            "Exceeded maximum tool call dispatch budget ({MAX_TOTAL_HOST_CALLS} calls per script)."
                        ),
                    )?;
                    let _ = reject.call::<_, ()>((err_obj,));
                    return Ok(promise);
                }
            }

            let args_json = match raw_args.0 {
                None => serde_json::json!({}),
                Some(v) if v.is_undefined() || v.is_null() => serde_json::json!({}),
                Some(v) => {
                    let (date_fn, bigint_fn) = {
                        let st = state_for_call.borrow();
                        (st.date_to_iso.clone(), st.bigint_to_str.clone())
                    };
                    let mut walker = ValueWalker::new(
                        MAX_FFI_DEPTH,
                        MAX_FFI_NODES,
                        MAX_FFI_VALUE_BYTES,
                        date_fn.as_ref(),
                        bigint_fn.as_ref(),
                    );
                    match walker.walk(&ctx, &v) {
                        Ok(json) => {
                            if walker.saw_unawaited_promise {
                                state_for_call.borrow_mut().record_console(
                                    "warn",
                                    format!(
                                        "Warning: unawaited Promise passed in arguments to tools.{wire_name}; did you forget `await`?"
                                    ),
                                );
                            }
                            json
                        }
                        Err(walk_err) => {
                            let err_obj =
                                make_js_error(&ctx, walk_err.js_name(), &walk_err.to_string())?;
                            let _ = reject.call::<_, ()>((err_obj,));
                            return Ok(promise);
                        }
                    }
                }
            };

            let id = {
                let mut st = state_for_call.borrow_mut();
                let id = st.next_call_id;
                st.next_call_id += 1;
                st.total_calls += 1;
                st.pending_calls.insert(id, (resolve, reject));
                if !st.send_req(VmRequest::ToolCall {
                    id,
                    name: wire_name,
                    args: args_json,
                }) {
                    st.pending_calls.remove(&id);
                    return Err(Exception::throw_internal(&ctx, "Host channel closed"));
                }
                id
            };
            let _ = id;
            Ok(promise)
        },
    )?;

    // Build console methods & inspect directly as Rust Functions (immune to
    // Array.prototype[Symbol.iterator] = null, JSON.stringify = null, etc.).
    let make_console_fn =
        |level: &'static str, label: &'static str| -> rquickjs::Result<Function<'js>> {
            let st = Rc::clone(state);
            Function::new(
                ctx.clone(),
                move |ctx: Ctx<'js>, args: Rest<Value<'js>>| -> rquickjs::Result<()> {
                    let (date_fn, bigint_fn) = {
                        let s = st.borrow();
                        (s.date_to_iso.clone(), s.bigint_to_str.clone())
                    };
                    let mut saw_promise = false;
                    let mut parts = Vec::with_capacity(args.0.len());
                    let mut remaining = MAX_FFI_VALUE_BYTES;
                    for val in &args.0 {
                        let (part, has_promise) = format_value_for_console(
                            &ctx,
                            val,
                            remaining,
                            date_fn.as_ref(),
                            bigint_fn.as_ref(),
                        );
                        if has_promise {
                            saw_promise = true;
                        }
                        remaining = remaining.saturating_sub(part.len().saturating_add(1));
                        parts.push(part);
                    }
                    let text = parts.join(" ");
                    let mut guard = st.borrow_mut();
                    guard.record_console(level, text);
                    if saw_promise {
                        guard.record_console(
                            "warn",
                            format!(
                        "Warning: unawaited Promise passed to {label}; did you forget `await`?"
                    ),
                        );
                    }
                    Ok(())
                },
            )
        };

    let console_obj = Object::new(ctx.clone())?;
    for (method, level, label) in [
        ("log", "log", "console.log"),
        ("info", "info", "console.info"),
        ("warn", "warn", "console.warn"),
        ("error", "error", "console.error"),
        ("debug", "debug", "console.debug"),
    ] {
        console_obj.prop(
            method,
            Property::from(make_console_fn(level, label)?).enumerable(),
        )?;
    }
    let inspect_fn = make_console_fn("log", "inspect")?;

    // Prelude IIFE captures pure ES2023 intrinsics (`Promise`, `Error`, `Map`,
    // `Object.create(null)`) before user code runs, builds read-only `tools` Proxy,
    // and installs non-writable `tools`, `console`, and `inspect` on `globalThis`.
    let prelude_fn: Function<'js> = ctx.eval(PRELUDE_JS)?;
    prelude_fn.call::<_, ()>((
        host_call,
        console_obj,
        inspect_fn,
        exact_wires,
        alias_idents,
        alias_wires,
        colliding_idents,
    ))?;

    Ok(())
}

const PRELUDE_JS: &str = r#"(function(hostCall, consoleObj, inspectFn, exactWireNames, aliasIdents, aliasWires, collisionNames) {
    "use strict";
    // Capture core ES2023 intrinsics before any user code can shadow or mutate globals.
    const CapturedPromise = Promise;
    const CapturedPromiseReject = Promise.reject.bind(CapturedPromise);
    const CapturedError = Error;
    const CapturedObjectCreate = Object.create;
    const CapturedObjectFreeze = Object.freeze;
    const CapturedObjectDefineProperty = Object.defineProperty;
    const CapturedProxy = Proxy;
    const SymbolToStringTag = Symbol.toStringTag;

    const toolMap = CapturedObjectCreate(null);
    const collisionSet = CapturedObjectCreate(null);
    const fnCache = CapturedObjectCreate(null);
    const nsMap = CapturedObjectCreate(null);
    const nsProxyCache = CapturedObjectCreate(null);
    const exposedKeys = [];

    for (let i = 0; i < exactWireNames.length; i++) {
        const wire = exactWireNames[i];
        toolMap[wire] = wire;
        exposedKeys[exposedKeys.length] = wire;
        if (wire.indexOf("mcp__") === 0) {
            const rest = wire.slice(5);
            const sep = rest.indexOf("__");
            if (sep > 0 && sep + 2 < rest.length) {
                const srv = rest.slice(0, sep);
                const toolName = rest.slice(sep + 2);
                let bucket = nsMap[srv];
                if (bucket === undefined) {
                    bucket = CapturedObjectCreate(null);
                    nsMap[srv] = bucket;
                }
                bucket[toolName] = wire;
            }
        }
    }
    for (let i = 0; i < aliasIdents.length; i++) {
        const ident = aliasIdents[i];
        const wire = aliasWires[i];
        if (toolMap[ident] === undefined) {
            toolMap[ident] = wire;
        }
    }
    for (let i = 0; i < collisionNames.length; i++) {
        collisionSet[collisionNames[i]] = true;
    }

    let availableHint = "";
    if (exposedKeys.length > 0) {
        const cap = exposedKeys.length <= 20 ? exposedKeys.length : 20;
        let parts = "";
        for (let i = 0; i < cap; i++) {
            if (i > 0) parts += ", ";
            parts += exposedKeys[i];
        }
        if (exposedKeys.length > 20) {
            parts += " ... (+" + (exposedKeys.length - 20) + " more)";
        }
        availableHint = " Available tools: " + parts;
    } else {
        availableHint = " No tools registered.";
    }

    function getOrMakeToolFn(wireName) {
        let fn = fnCache[wireName];
        if (fn === undefined) {
            fn = function(args) {
                return hostCall(wireName, args);
            };
            fnCache[wireName] = fn;
        }
        return fn;
    }

    function getOrMakeNsProxy(serverName) {
        let proxy = nsProxyCache[serverName];
        if (proxy !== undefined) return proxy;
        const bucket = nsMap[serverName];
        const bucketKeys = [];
        for (const k in bucket) {
            bucketKeys[bucketKeys.length] = k;
        }
        const target = CapturedObjectCreate(null);
        proxy = new CapturedProxy(target, {
            get(_t, prop) {
                if (typeof prop === "symbol") {
                    if (prop === SymbolToStringTag) return "ToolsNamespace";
                    return undefined;
                }
                if (prop === "then" || prop === "catch" || prop === "finally" || prop === "toJSON") {
                    return undefined;
                }
                const wire = bucket[prop];
                if (wire !== undefined) {
                    return getOrMakeToolFn(wire);
                }
                return function() {
                    const err = new CapturedError(
                        "Unknown tool \"" + prop + "\" on MCP server \"" + serverName + "\"."
                    );
                    err.name = "UnknownToolError";
                    return CapturedPromiseReject(err);
                };
            },
            has(_t, prop) {
                return typeof prop === "string" && bucket[prop] !== undefined;
            },
            ownKeys() {
                const copy = [];
                for (let i = 0; i < bucketKeys.length; i++) {
                    copy[i] = bucketKeys[i];
                }
                return copy;
            },
            getOwnPropertyDescriptor(_t, prop) {
                if (typeof prop === "string" && bucket[prop] !== undefined) {
                    return {
                        enumerable: true,
                        configurable: true,
                        writable: false,
                        value: getOrMakeToolFn(bucket[prop]),
                    };
                }
                return undefined;
            },
            set() {
                throw new CapturedError("tools namespace is read-only");
            },
            deleteProperty() {
                throw new CapturedError("tools namespace is read-only");
            },
        });
        nsProxyCache[serverName] = proxy;
        return proxy;
    }

    const toolsTarget = CapturedObjectCreate(null);
    const toolsProxy = new CapturedProxy(toolsTarget, {
        get(_target, prop) {
            if (typeof prop === "symbol") {
                if (prop === SymbolToStringTag) return "Tools";
                return undefined;
            }
            if (prop === "then" || prop === "catch" || prop === "finally" || prop === "toJSON") {
                return undefined;
            }
            const wireName = toolMap[prop];
            if (wireName !== undefined) {
                return getOrMakeToolFn(wireName);
            }
            if (collisionSet[prop] === true) {
                return function() {
                    const err = new CapturedError(
                        "Ambiguous tool alias \"" + prop + "\" collides across multiple tools; call using exact name: tools[\"<exact_name>\"](args)."
                    );
                    err.name = "UnknownToolError";
                    return CapturedPromiseReject(err);
                };
            }
            if (nsMap[prop] !== undefined) {
                return getOrMakeNsProxy(prop);
            }
            return function() {
                const err = new CapturedError("Unknown tool \"" + prop + "\"." + availableHint);
                err.name = "UnknownToolError";
                return CapturedPromiseReject(err);
            };
        },
        has(_target, prop) {
            return typeof prop === "string" && toolMap[prop] !== undefined;
        },
        ownKeys() {
            const copy = [];
            for (let i = 0; i < exposedKeys.length; i++) {
                copy[i] = exposedKeys[i];
            }
            return copy;
        },
        getOwnPropertyDescriptor(_target, prop) {
            if (typeof prop === "string" && toolMap[prop] !== undefined) {
                return {
                    enumerable: true,
                    configurable: true,
                    writable: false,
                    value: getOrMakeToolFn(toolMap[prop]),
                };
            }
            return undefined;
        },
        set() {
            throw new CapturedError("tools object is read-only");
        },
        deleteProperty() {
            throw new CapturedError("tools object is read-only");
        },
    });

    CapturedObjectFreeze(consoleObj);

    CapturedObjectDefineProperty(globalThis, "tools", {
        value: toolsProxy,
        writable: false,
        enumerable: true,
        configurable: false,
    });
    CapturedObjectDefineProperty(globalThis, "console", {
        value: consoleObj,
        writable: false,
        enumerable: true,
        configurable: false,
    });
    CapturedObjectDefineProperty(globalThis, "inspect", {
        value: inspectFn,
        writable: false,
        enumerable: true,
        configurable: false,
    });
})"#;

fn deliver_tool_result<'js>(
    ctx: &Ctx<'js>,
    state: &Rc<RefCell<VmBridgeState<'js>>>,
    cpu: &CpuAccounting,
    id: u64,
    ok: bool,
    payload: serde_json::Value,
) -> rquickjs::Result<()> {
    let callbacks = state.borrow_mut().pending_calls.remove(&id);
    let Some((resolve, reject)) = callbacks else {
        return Ok(());
    };

    cpu.begin_slice();
    let res = if ok {
        let js_val = json_to_js_value(ctx, &payload)?;
        resolve.call::<_, ()>((js_val,))
    } else {
        let err_obj = payload_to_js_error(ctx, &payload)?;
        reject.call::<_, ()>((err_obj,))
    };
    cpu.end_slice();
    res
}

fn payload_to_js_error<'js>(
    ctx: &Ctx<'js>,
    payload: &serde_json::Value,
) -> rquickjs::Result<Object<'js>> {
    let (name, message) = match payload {
        serde_json::Value::String(s) => ("ToolError", s.as_str()),
        serde_json::Value::Object(map) => {
            let name = map
                .get("name")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("ToolError");
            let msg = map
                .get("message")
                .or_else(|| map.get("error"))
                .and_then(serde_json::Value::as_str)
                .unwrap_or("Tool call failed");
            (name, msg)
        }
        other => {
            let fallback = other.to_string();
            return make_js_error(ctx, "ToolError", &fallback);
        }
    };
    let err_obj = make_js_error(ctx, name, message)?;
    if let serde_json::Value::Object(map) = payload {
        for (k, v) in map {
            if k == "name" || k == "message" {
                continue;
            }
            if let Ok(js_v) = json_to_js_value(ctx, v) {
                let _ = err_obj.prop(
                    k.as_str(),
                    Property::from(js_v).writable().enumerable().configurable(),
                );
            }
        }
    }
    Ok(err_obj)
}

fn make_js_error<'js>(ctx: &Ctx<'js>, name: &str, message: &str) -> rquickjs::Result<Object<'js>> {
    let ex = Exception::from_message(ctx.clone(), message)?;
    let obj = ex.into_object();
    obj.prop("name", Property::from(name).writable().configurable())?;
    Ok(obj)
}

#[allow(clippy::too_many_arguments)]
fn finalize_resolved_value<'js>(
    ctx: &Ctx<'js>,
    val: Value<'js>,
    config: &EngineConfig,
    abort_reason: &AtomicU8,
    state: &Rc<RefCell<VmBridgeState<'js>>>,
    cpu: &CpuAccounting,
    date_to_iso: Option<&Function<'js>>,
    bigint_to_str: Option<&Function<'js>>,
) -> ScriptResult {
    if val.is_undefined() || val.is_function() || val.is_symbol() {
        return ScriptResult::Ok {
            value: None,
            console: take_console(state),
            cpu_ms: cpu.active_ms(),
        };
    }

    let mut walker = ValueWalker::new(
        MAX_FFI_DEPTH,
        MAX_FFI_NODES,
        MAX_FFI_VALUE_BYTES,
        date_to_iso,
        bigint_to_str,
    );
    // Keep active CPU accounting enabled during value walking in case an object
    // exposes an own enumerable getter or Proxy trap that spins infinitely.
    cpu.begin_slice();
    let walked = walker.walk(ctx, &val);
    cpu.end_slice();

    if let Some(abort_res) = abort_reason_to_result(abort_reason, config, state, cpu) {
        return abort_res;
    }

    match walked {
        Ok(json) => {
            if walker.saw_unawaited_promise {
                state.borrow_mut().record_console(
                    "warn",
                    "Warning: unawaited Promise detected in return value; did you forget `await`?"
                        .to_string(),
                );
            }
            ScriptResult::Ok {
                value: Some(json),
                console: take_console(state),
                cpu_ms: cpu.active_ms(),
            }
        }
        Err(walk_err) => ScriptResult::Err {
            kind: walk_err.js_name().to_string(),
            message: format!("Failed to serialize script return value: {walk_err}"),
            stack: None,
            console: take_console(state),
            cpu_ms: cpu.active_ms(),
        },
    }
}

#[allow(clippy::too_many_arguments)]
fn build_err_from_qjs<'js>(
    ctx: &Ctx<'js>,
    rt_ptr: *mut qjs::JSRuntime,
    heap_limit: usize,
    err: QjsError,
    config: &EngineConfig,
    abort_reason: &AtomicU8,
    state: &Rc<RefCell<VmBridgeState<'js>>>,
    cpu: &CpuAccounting,
) -> ScriptResult {
    if let Some(res) = abort_reason_to_result(abort_reason, config, state, cpu) {
        return res;
    }
    match err {
        QjsError::Allocation => ScriptResult::Err {
            kind: "MemoryLimitError".to_string(),
            message: format!(
                "Script exceeded QuickJS heap memory limit ({heap_limit} bytes: out of memory)"
            ),
            stack: None,
            console: take_console(state),
            cpu_ms: cpu.active_ms(),
        },
        QjsError::Exception => {
            let exc = ctx.catch();
            build_err_from_value(
                ctx,
                rt_ptr,
                heap_limit,
                exc,
                config,
                abort_reason,
                state,
                cpu,
                None,
                None,
            )
        }
        other => ScriptResult::Err {
            kind: "EngineError".to_string(),
            message: other.to_string(),
            stack: None,
            console: take_console(state),
            cpu_ms: cpu.active_ms(),
        },
    }
}

#[allow(clippy::too_many_arguments)]
fn build_err_from_value<'js>(
    ctx: &Ctx<'js>,
    rt_ptr: *mut qjs::JSRuntime,
    heap_limit: usize,
    exc: Value<'js>,
    config: &EngineConfig,
    abort_reason: &AtomicU8,
    state: &Rc<RefCell<VmBridgeState<'js>>>,
    cpu: &CpuAccounting,
    date_to_iso: Option<&Function<'js>>,
    bigint_to_str: Option<&Function<'js>>,
) -> ScriptResult {
    if let Some(res) = abort_reason_to_result(abort_reason, config, state, cpu) {
        return res;
    }

    // Script execution is completely finished; allow modest temporary headroom
    // so reading `name`/`message`/`stack` on an OOM exception cannot fail allocation.
    let expanded_limit: qjs::size_t = heap_limit
        .saturating_add(4 * 1024 * 1024)
        .try_into()
        .unwrap_or(qjs::size_t::MAX);
    unsafe {
        qjs::JS_SetMemoryLimit(rt_ptr, expanded_limit);
    }

    let (mut kind, mut message, stack) = if let Some(obj) = exc.as_object() {
        if obj.is_error() {
            // Read only plain data properties along the prototype chain (and invoke only
            // the pre-captured native Error.prototype.stack getter) so hostile user getters
            // on `err.message`/`err.name`/`err.stack` can never execute or hang.
            let name =
                read_data_string_prop_safe(obj, "name").unwrap_or_else(|| "Error".to_string());
            let msg = read_data_string_prop_safe(obj, "message").unwrap_or_default();
            let native_stack_getter = state.borrow().error_stack_getter.clone();
            let stk = read_data_string_prop_safe(obj, "stack")
                .or_else(|| {
                    native_stack_getter.and_then(|getter| {
                        let res = getter.call::<_, Value<'js>>((This(obj.clone()),));
                        match res {
                            Ok(v) => v
                                .as_string()
                                .and_then(|s| s.clone().to_cstring().ok())
                                .map(|c| truncate_utf8_bytes_lossy(c.as_bytes(), 16 * 1024)),
                            Err(_) => {
                                let _ = ctx.catch();
                                None
                            }
                        }
                    })
                })
                .filter(|s| !s.trim().is_empty());
            (name, msg, stk)
        } else {
            cpu.begin_slice();
            let (formatted, _) =
                format_value_for_console(ctx, &exc, 8 * 1024, date_to_iso, bigint_to_str);
            cpu.end_slice();
            ("ThrownValue".to_string(), formatted, None)
        }
    } else if exc.is_null() || exc.is_undefined() {
        // QuickJS may surface null when an OOM prevented constructing an Error object.
        (
            "MemoryLimitError".to_string(),
            "Script terminated abnormally (possible out of memory)".to_string(),
            None,
        )
    } else {
        cpu.begin_slice();
        let (formatted, _) =
            format_value_for_console(ctx, &exc, 8 * 1024, date_to_iso, bigint_to_str);
        cpu.end_slice();
        ("ThrownValue".to_string(), formatted, None)
    };

    if kind == "InternalError" && message.to_ascii_lowercase().contains("out of memory") {
        kind = "MemoryLimitError".to_string();
    }

    if kind == "SyntaxError" && has_typescript_syntax_clues(&config.code, &message) {
        if !message.is_empty() {
            message.push('\n');
        }
        message.push_str(TS_SYNTAX_HINT);
    }

    ScriptResult::Err {
        kind,
        message,
        stack,
        console: take_console(state),
        cpu_ms: cpu.active_ms(),
    }
}

/// Reads a string data property along the prototype chain (up to 8 hops) WITHOUT
/// invoking any JS getters or Proxy traps, making error extraction DoS-proof.
fn read_data_string_prop_safe<'js>(obj: &Object<'js>, prop: &str) -> Option<String> {
    let ctx = obj.ctx();
    let ctx_ptr = ctx.as_raw().as_ptr();
    let mut cur = obj.clone();
    for _ in 0..8 {
        if cur.is_proxy() {
            return None;
        }
        let mut desc = std::mem::MaybeUninit::<qjs::JSPropertyDescriptor>::zeroed();
        let found = unsafe {
            let atom = qjs::JS_NewAtomLen(ctx_ptr, prop.as_ptr() as _, prop.len() as _);
            if atom == qjs::JS_ATOM_NULL {
                return None;
            }
            let res = qjs::JS_GetOwnProperty(ctx_ptr, desc.as_mut_ptr(), cur.as_raw(), atom);
            qjs::JS_FreeAtom(ctx_ptr, atom);
            res
        };
        if found < 0 {
            let _ = ctx.catch();
            return None;
        }
        if found > 0 {
            let desc = unsafe { desc.assume_init() };
            // Own all three JSValues so RAII drops release QuickJS refcounts unconditionally.
            let val = unsafe { Value::from_raw(ctx.clone(), desc.value) };
            let _getter = unsafe { Value::from_raw(ctx.clone(), desc.getter) };
            let _setter = unsafe { Value::from_raw(ctx.clone(), desc.setter) };
            if (desc.flags & (qjs::JS_PROP_GETSET as i32)) != 0 {
                // Refuse to execute user getters during error inspection.
                return None;
            }
            let js_str = val.as_string()?;
            let cstr = js_str.clone().to_cstring().ok()?;
            return Some(truncate_utf8_bytes_lossy(cstr.as_bytes(), 16 * 1024));
        }
        match cur.get_prototype() {
            Some(proto) => cur = proto,
            None => break,
        }
    }
    None
}

fn read_string_prop_safe<'js>(obj: &Object<'js>, prop: &str) -> Option<String> {
    let val: Value<'js> = obj.get(prop).ok()?;
    let js_str = val.as_string()?;
    let cstr = js_str.clone().to_cstring().ok()?;
    Some(truncate_utf8_bytes_lossy(cstr.as_bytes(), 16 * 1024))
}

/// Truncates a UTF-8 byte slice to at most `max_bytes` on a valid UTF-8 character
/// boundary so multi-byte characters (e.g. CJK or emoji) are never split into `\u{FFFD}`.
fn truncate_utf8_bytes_lossy(bytes: &[u8], max_bytes: usize) -> String {
    if bytes.len() <= max_bytes {
        return String::from_utf8_lossy(bytes).into_owned();
    }
    let mut end = max_bytes;
    // If `bytes[end]` is a UTF-8 continuation byte (10xxxxxx), walk back to the
    // leading byte of that multi-byte sequence (at most 3 bytes back).
    let floor = max_bytes.saturating_sub(3);
    while end > floor && (bytes[end] & 0b1100_0000) == 0b1000_0000 {
        end -= 1;
    }
    String::from_utf8_lossy(&bytes[..end]).into_owned()
}

fn abort_reason_to_result<'js>(
    abort_reason: &AtomicU8,
    config: &EngineConfig,
    state: &Rc<RefCell<VmBridgeState<'js>>>,
    cpu: &CpuAccounting,
) -> Option<ScriptResult> {
    match abort_reason.load(Ordering::Acquire) {
        ABORT_CANCELLED => Some(ScriptResult::Err {
            kind: "InterruptedError".to_string(),
            message: "Script execution interrupted".to_string(),
            stack: None,
            console: take_console(state),
            cpu_ms: cpu.active_ms(),
        }),
        ABORT_CPU_LIMIT => Some(ScriptResult::Err {
            kind: "CpuTimeoutError".to_string(),
            message: format!(
                "Script exceeded CPU time limit of {}ms",
                config.cpu_budget_ms
            ),
            stack: None,
            console: take_console(state),
            cpu_ms: cpu.active_ms(),
        }),
        ABORT_WALL_TIMEOUT => Some(ScriptResult::Err {
            kind: "TimeoutError".to_string(),
            message: format!(
                "Script exceeded wall-clock timeout of {}ms",
                config.wall_timeout_ms
            ),
            stack: None,
            console: take_console(state),
            cpu_ms: cpu.active_ms(),
        }),
        _ => None,
    }
}

fn take_console<'js>(state: &Rc<RefCell<VmBridgeState<'js>>>) -> Vec<(String, String)> {
    std::mem::take(&mut state.borrow_mut().console)
}

fn has_typescript_syntax_clues(source: &str, err_msg: &str) -> bool {
    const DIRECT_CLUES: &[&str] = &[
        ": string",
        ": number",
        ": boolean",
        ": any",
        ": unknown",
        ": void",
        ": object",
        ": Record<",
        " as ",
    ];
    for clue in DIRECT_CLUES {
        if source.contains(clue) || err_msg.contains(clue) {
            return true;
        }
    }
    contains_keyword_prefix(source, "interface ")
        || contains_keyword_prefix(source, "type ")
        || contains_keyword_prefix(source, "enum ")
        || contains_keyword_prefix(source, "namespace ")
        || contains_keyword_prefix(err_msg, "interface ")
        || contains_keyword_prefix(err_msg, "type ")
        || contains_keyword_prefix(err_msg, "enum ")
        || contains_keyword_prefix(err_msg, "namespace ")
}

/// Erases type-only TypeScript AST spans using the already-bundled `tree-sitter-typescript`
/// grammar, replacing erased non-newline bytes with ASCII spaces so line numbers stay exact.
/// Returns `None` when no TS-only spans were found.
fn strip_typescript_types_with_tree_sitter(source: &str) -> Option<String> {
    let mut parser = tree_sitter::Parser::new();
    parser
        .set_language(&tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into())
        .ok()?;
    let tree = parser.parse(source, None)?;
    let mut erase_ranges: Vec<(usize, usize)> = Vec::new();
    collect_ts_erase_ranges(tree.root_node(), &mut erase_ranges);
    if erase_ranges.is_empty() {
        return None;
    }
    let mut bytes = source.as_bytes().to_vec();
    let mut changed = false;
    for (start, end) in erase_ranges {
        let s = start.min(bytes.len());
        let e = end.min(bytes.len());
        for b in &mut bytes[s..e] {
            if *b != b'\n' && *b != b'\r' && *b != b' ' {
                *b = b' ';
                changed = true;
            }
        }
    }
    if !changed {
        return None;
    }
    String::from_utf8(bytes).ok()
}

fn collect_ts_erase_ranges(node: tree_sitter::Node<'_>, out: &mut Vec<(usize, usize)>) {
    match node.kind() {
        "type_annotation"
        | "type_predicate_annotation"
        | "opting_type_annotation"
        | "omitting_type_annotation"
        | "type_arguments"
        | "type_parameters"
        | "interface_declaration"
        | "type_alias_declaration"
        | "ambient_declaration"
        | "implements_clause"
        | "accessibility_modifier"
        | "override_modifier" => {
            out.push((node.start_byte(), node.end_byte()));
            return;
        }
        "as_expression" | "satisfies_expression" | "non_null_expression" => {
            if let Some(expr) = node.child(0) {
                collect_ts_erase_ranges(expr, out);
                out.push((expr.end_byte(), node.end_byte()));
                return;
            }
        }
        "type_assertion" => {
            // Angle-bracket cast `<Type>expr`: erase `<Type>`, recurse into `expr`.
            if let Some(expr) = u32::try_from(node.child_count().saturating_sub(1))
                .ok()
                .and_then(|idx| node.child(idx))
            {
                out.push((node.start_byte(), expr.start_byte()));
                collect_ts_erase_ranges(expr, out);
                return;
            }
        }
        "required_parameter" | "optional_parameter" => {
            // Only erase the optional `?` marker and type annotations; never erase TS
            // constructor parameter properties (`private`/`public`/`protected`/`readonly`)
            // because those generate runtime `this.x = x` assignments.
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                if child.kind() == "?" {
                    out.push((child.start_byte(), child.end_byte()));
                } else if child.kind() != "accessibility_modifier" && child.kind() != "readonly" {
                    collect_ts_erase_ranges(child, out);
                }
            }
            return;
        }
        "public_field_definition" => {
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                if matches!(child.kind(), "readonly" | "?" | "!") {
                    out.push((child.start_byte(), child.end_byte()));
                } else {
                    collect_ts_erase_ranges(child, out);
                }
            }
            return;
        }
        _ => {}
    }

    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        collect_ts_erase_ranges(child, out);
    }
}

fn contains_keyword_prefix(text: &str, keyword: &str) -> bool {
    let bytes = text.as_bytes();
    let mut start = 0;
    while let Some(pos) = text[start..].find(keyword) {
        let abs = start + pos;
        let preceded_by_ident = abs > 0 && {
            let prev = bytes[abs - 1];
            prev.is_ascii_alphanumeric() || prev == b'_' || prev == b'$'
        };
        if !preceded_by_ident {
            return true;
        }
        start = abs + keyword.len();
    }
    false
}

// ============================================================================
// Bounded Rust-side FFI conversion: rquickjs::Value -> serde_json::Value
// ============================================================================

#[derive(Debug)]
enum WalkError {
    MaxDepthExceeded(usize),
    MaxNodesExceeded(usize),
    MaxBytesExceeded(usize),
    CircularReference,
    QuickJs(QjsError),
}

impl WalkError {
    fn js_name(&self) -> &'static str {
        match self {
            WalkError::MaxDepthExceeded(_) => "RangeError",
            WalkError::MaxNodesExceeded(_) | WalkError::MaxBytesExceeded(_) => "FfiLimitError",
            WalkError::CircularReference => "TypeError",
            WalkError::QuickJs(_) => "Error",
        }
    }
}

impl std::fmt::Display for WalkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WalkError::MaxDepthExceeded(max) => {
                write!(f, "Value exceeds maximum FFI nesting depth of {max}")
            }
            WalkError::MaxNodesExceeded(max) => {
                write!(f, "Value exceeds maximum FFI node count of {max}")
            }
            WalkError::MaxBytesExceeded(max) => {
                write!(f, "Value exceeds maximum FFI size of {max} bytes")
            }
            WalkError::CircularReference => write!(f, "Value contains a circular reference"),
            WalkError::QuickJs(e) => write!(f, "QuickJS conversion error: {e}"),
        }
    }
}

struct ValueWalker<'a, 'js> {
    max_depth: usize,
    max_nodes: usize,
    max_bytes: usize,
    nodes: usize,
    bytes: usize,
    ancestors: Vec<Value<'js>>,
    saw_unawaited_promise: bool,
    date_to_iso: Option<&'a Function<'js>>,
    bigint_to_str: Option<&'a Function<'js>>,
}

impl<'a, 'js> ValueWalker<'a, 'js> {
    fn new(
        max_depth: usize,
        max_nodes: usize,
        max_bytes: usize,
        date_to_iso: Option<&'a Function<'js>>,
        bigint_to_str: Option<&'a Function<'js>>,
    ) -> Self {
        Self {
            max_depth,
            max_nodes,
            max_bytes,
            nodes: 0,
            bytes: 0,
            ancestors: Vec::with_capacity(max_depth.min(32)),
            saw_unawaited_promise: false,
            date_to_iso,
            bigint_to_str,
        }
    }

    #[inline]
    fn charge_node(&mut self) -> Result<(), WalkError> {
        self.nodes += 1;
        if self.nodes > self.max_nodes {
            return Err(WalkError::MaxNodesExceeded(self.max_nodes));
        }
        Ok(())
    }

    #[inline]
    fn charge_bytes(&mut self, n: usize) -> Result<(), WalkError> {
        self.bytes = self.bytes.saturating_add(n);
        if self.bytes > self.max_bytes {
            return Err(WalkError::MaxBytesExceeded(self.max_bytes));
        }
        Ok(())
    }

    #[inline]
    fn remaining_nodes(&self) -> usize {
        self.max_nodes.saturating_sub(self.nodes)
    }

    fn walk(&mut self, ctx: &Ctx<'js>, val: &Value<'js>) -> Result<serde_json::Value, WalkError> {
        self.walk_depth(ctx, val, 0)
    }

    fn walk_depth(
        &mut self,
        ctx: &Ctx<'js>,
        val: &Value<'js>,
        depth: usize,
    ) -> Result<serde_json::Value, WalkError> {
        if depth > self.max_depth {
            return Err(WalkError::MaxDepthExceeded(self.max_depth));
        }
        self.charge_node()?;

        match val.type_of() {
            Type::Undefined | Type::Uninitialized | Type::Null => {
                self.charge_bytes(4)?;
                Ok(serde_json::Value::Null)
            }
            Type::Bool => {
                let b = val.as_bool().unwrap_or(false);
                self.charge_bytes(if b { 4 } else { 5 })?;
                Ok(serde_json::Value::Bool(b))
            }
            Type::Int => {
                let n = val.as_int().unwrap_or(0);
                self.charge_bytes(12)?;
                Ok(serde_json::Value::Number(n.into()))
            }
            Type::Float => {
                let f = val.as_float().unwrap_or(f64::NAN);
                self.charge_bytes(16)?;
                Ok(js_float_to_json(f))
            }
            Type::BigInt => {
                // Use pre-captured BigInt.prototype.toString instead of JS_ToInt64Ext,
                // which silently truncates BigInts outside i64 modulo 2^64.
                if let Some(s) = bigint_to_decimal_string(ctx, val, self.bigint_to_str) {
                    if let Ok(i) = s.parse::<i64>() {
                        self.charge_bytes(s.len())?;
                        return Ok(serde_json::Value::Number(i.into()));
                    }
                    self.charge_bytes(s.len().saturating_add(2))?;
                    return Ok(serde_json::Value::String(s));
                }
                self.charge_bytes(16)?;
                Ok(serde_json::Value::String("[BigInt]".to_string()))
            }
            Type::String => {
                let js_str = val.as_string().expect("Type::String");
                let cstr = js_str.clone().to_cstring().map_err(WalkError::QuickJs)?;
                self.charge_bytes(cstr.len().saturating_add(2))?;
                let s = String::from_utf8_lossy(cstr.as_bytes()).into_owned();
                Ok(serde_json::Value::String(s))
            }
            Type::Promise => {
                self.saw_unawaited_promise = true;
                let marker = "[Promise (unawaited)]";
                self.charge_bytes(marker.len() + 2)?;
                Ok(serde_json::Value::String(marker.to_string()))
            }
            Type::Function | Type::Constructor | Type::Symbol | Type::Module | Type::Unknown => {
                self.charge_bytes(4)?;
                Ok(serde_json::Value::Null)
            }
            Type::Array => {
                if depth == self.max_depth {
                    return Err(WalkError::MaxDepthExceeded(self.max_depth));
                }
                if self.ancestors.iter().any(|a| a == val) {
                    return Err(WalkError::CircularReference);
                }
                let arr = val.as_array().expect("Type::Array");
                let len = arr.len();
                // Reject huge/sparse arrays in O(1) before any Rust Vec allocation.
                if len > self.remaining_nodes() {
                    return Err(WalkError::MaxNodesExceeded(self.max_nodes));
                }
                self.charge_bytes(2)?;
                self.ancestors.push(val.clone());

                let mut out = Vec::with_capacity(len.min(256));
                let ctx_ptr = ctx.as_raw().as_ptr();
                let raw_arr = arr.as_raw();
                for idx in 0..len {
                    // Check own property first so sparse array holes never read
                    // polluted Object.prototype / Array.prototype indices.
                    let is_own = unsafe {
                        let atom = qjs::JS_NewAtomUInt32(ctx_ptr, idx as u32);
                        let res =
                            qjs::JS_GetOwnProperty(ctx_ptr, std::ptr::null_mut(), raw_arr, atom);
                        qjs::JS_FreeAtom(ctx_ptr, atom);
                        res
                    };
                    if is_own < 0 {
                        self.ancestors.pop();
                        return Err(WalkError::QuickJs(QjsError::Exception));
                    }
                    if is_own == 0 {
                        self.charge_node()?;
                        self.charge_bytes(5)?;
                        out.push(serde_json::Value::Null);
                        continue;
                    }
                    let elem: Value<'js> = match arr.get(idx) {
                        Ok(v) => v,
                        Err(e) => {
                            self.ancestors.pop();
                            return Err(WalkError::QuickJs(e));
                        }
                    };
                    if idx > 0 {
                        if let Err(e) = self.charge_bytes(1) {
                            self.ancestors.pop();
                            return Err(e);
                        }
                    }
                    let converted = match self.walk_depth(ctx, &elem, depth + 1) {
                        Ok(v) => v,
                        Err(e) => {
                            self.ancestors.pop();
                            return Err(e);
                        }
                    };
                    out.push(converted);
                }
                self.ancestors.pop();
                Ok(serde_json::Value::Array(out))
            }
            Type::Object | Type::Exception | Type::Proxy => {
                // Native Date -> ISO string using captured Date.prototype.toISOString (never toJSON!).
                if unsafe { qjs::JS_IsDate(val.as_raw()) } {
                    if let Some(to_iso) = self.date_to_iso {
                        if let Ok(iso) = to_iso.call::<_, String>((This(val.clone()),)) {
                            self.charge_bytes(iso.len() + 2)?;
                            return Ok(serde_json::Value::String(iso));
                        } else {
                            // Clear RangeError for Invalid Date -> JSON null.
                            let _ = ctx.catch();
                            self.charge_bytes(4)?;
                            return Ok(serde_json::Value::Null);
                        }
                    }
                }

                if depth == self.max_depth {
                    return Err(WalkError::MaxDepthExceeded(self.max_depth));
                }
                if self.ancestors.iter().any(|a| a == val) {
                    return Err(WalkError::CircularReference);
                }

                let obj = val.as_object().expect("object-like value");
                // Own enumerable string properties ONLY; never walks prototype chain
                // and never invokes `toJSON()`.
                let keys_iter = obj.own_keys::<Atom>(Filter::new().string().enum_only());
                if keys_iter.len() > self.remaining_nodes() {
                    return Err(WalkError::MaxNodesExceeded(self.max_nodes));
                }

                self.charge_bytes(2)?;
                self.ancestors.push(val.clone());

                let mut map = serde_json::Map::new();
                let ctx_ptr = ctx.as_raw().as_ptr();
                let raw_obj = obj.as_raw();
                let is_proxy = val.is_proxy();

                for atom_res in keys_iter {
                    let atom = match atom_res {
                        Ok(a) => a,
                        Err(e) => {
                            self.ancestors.pop();
                            return Err(WalkError::QuickJs(e));
                        }
                    };

                    let key_cstr = match atom.to_js_string().and_then(|s| s.to_cstring()) {
                        Ok(s) => s,
                        Err(e) => {
                            self.ancestors.pop();
                            return Err(WalkError::QuickJs(e));
                        }
                    };

                    // Re-verify own property if not a Proxy (guards against earlier getters deleting later keys).
                    if !is_proxy {
                        let has_own = unsafe {
                            let raw_atom =
                                qjs::JS_NewAtomLen(ctx_ptr, key_cstr.as_ptr(), key_cstr.len() as _);
                            if raw_atom == qjs::JS_ATOM_NULL {
                                0
                            } else {
                                let res = qjs::JS_GetOwnProperty(
                                    ctx_ptr,
                                    std::ptr::null_mut(),
                                    raw_obj,
                                    raw_atom,
                                );
                                qjs::JS_FreeAtom(ctx_ptr, raw_atom);
                                res
                            }
                        };
                        if has_own <= 0 {
                            continue;
                        }
                    }

                    let prop_val: Value<'js> = match obj.get(atom) {
                        Ok(v) => v,
                        Err(e) => {
                            self.ancestors.pop();
                            return Err(WalkError::QuickJs(e));
                        }
                    };

                    // Standard JSON omits undefined / function / symbol object properties
                    // (and NEVER invokes functions such as `toJSON`).
                    if prop_val.is_undefined() || prop_val.is_function() || prop_val.is_symbol() {
                        continue;
                    }

                    if let Err(e) = self.charge_bytes(key_cstr.len().saturating_add(4)) {
                        self.ancestors.pop();
                        return Err(e);
                    }
                    let key_str = String::from_utf8_lossy(key_cstr.as_bytes()).into_owned();

                    let converted = match self.walk_depth(ctx, &prop_val, depth + 1) {
                        Ok(v) => v,
                        Err(e) => {
                            self.ancestors.pop();
                            return Err(e);
                        }
                    };
                    map.insert(key_str, converted);
                }

                // If an Error had no own enumerable properties, preserve name & message.
                if map.is_empty() && obj.is_error() {
                    if let Some(name) = read_data_string_prop_safe(obj, "name") {
                        let _ = self.charge_bytes(name.len() + 10);
                        map.insert("name".to_string(), serde_json::Value::String(name));
                    }
                    if let Some(msg) = read_data_string_prop_safe(obj, "message") {
                        let _ = self.charge_bytes(msg.len() + 12);
                        map.insert("message".to_string(), serde_json::Value::String(msg));
                    }
                }

                self.ancestors.pop();
                Ok(serde_json::Value::Object(map))
            }
        }
    }
}

fn js_float_to_json(f: f64) -> serde_json::Value {
    if !f.is_finite() {
        return serde_json::Value::Null;
    }
    // Serialize exact safe integers (e.g. timestamps / large IDs outside i32) without `.0`.
    const MAX_SAFE_INT: f64 = 9_007_199_254_740_991.0;
    if f.fract() == 0.0 && (-MAX_SAFE_INT..=MAX_SAFE_INT).contains(&f) {
        if f == 0.0 {
            return serde_json::Value::Number(0.into());
        }
        return serde_json::Value::Number((f as i64).into());
    }
    serde_json::Number::from_f64(f)
        .map(serde_json::Value::Number)
        .unwrap_or(serde_json::Value::Null)
}

fn bigint_to_decimal_string<'js>(
    ctx: &Ctx<'js>,
    val: &Value<'js>,
    bigint_to_str: Option<&Function<'js>>,
) -> Option<String> {
    let f = bigint_to_str?;
    match f.call::<_, Value<'js>>((This(val.clone()),)) {
        Ok(v) => v
            .as_string()
            .and_then(|s| s.clone().to_cstring().ok())
            .map(|c| truncate_utf8_bytes_lossy(c.as_bytes(), MAX_FFI_VALUE_BYTES + 1)),
        Err(_) => {
            let _ = ctx.catch();
            None
        }
    }
}

/// Bounded Rust-side console formatter that never invokes JS `JSON.stringify`,
/// `.toString()`, or `toJSON()`.
fn format_value_for_console<'js>(
    ctx: &Ctx<'js>,
    val: &Value<'js>,
    max_bytes: usize,
    date_to_iso: Option<&Function<'js>>,
    bigint_to_str: Option<&Function<'js>>,
) -> (String, bool) {
    let cap = max_bytes.max(64);
    match val.type_of() {
        Type::Undefined | Type::Uninitialized => ("undefined".to_string(), false),
        Type::Null => ("null".to_string(), false),
        Type::Bool => (
            if val.as_bool().unwrap_or(false) {
                "true"
            } else {
                "false"
            }
            .to_string(),
            false,
        ),
        Type::Int => (val.as_int().unwrap_or(0).to_string(), false),
        Type::Float => {
            let f = val.as_float().unwrap_or(f64::NAN);
            let s = if f.is_nan() {
                "NaN".to_string()
            } else if f.is_infinite() {
                if f.is_sign_positive() {
                    "Infinity".to_string()
                } else {
                    "-Infinity".to_string()
                }
            } else {
                f.to_string()
            };
            (s, false)
        }
        Type::BigInt => {
            let s = bigint_to_decimal_string(ctx, val, bigint_to_str)
                .map(|raw| {
                    if raw.len() <= cap {
                        format!("{raw}n")
                    } else {
                        let truncated = truncate_utf8_bytes_lossy(raw.as_bytes(), cap);
                        format!("{truncated}...[truncated]n")
                    }
                })
                .unwrap_or_else(|| "[BigInt]".to_string());
            (s, false)
        }
        Type::String => {
            let js_str = val.as_string().expect("Type::String");
            match js_str.clone().to_cstring() {
                Ok(cstr) => {
                    let bytes = cstr.as_bytes();
                    if bytes.len() <= cap {
                        (String::from_utf8_lossy(bytes).into_owned(), false)
                    } else {
                        let truncated = truncate_utf8_bytes_lossy(bytes, cap);
                        (format!("{truncated}...[truncated]"), false)
                    }
                }
                Err(_) => ("[unreadable string]".to_string(), false),
            }
        }
        Type::Promise => (
            "[Promise (unawaited — did you forget await?)]".to_string(),
            true,
        ),
        Type::Function | Type::Constructor => ("[Function]".to_string(), false),
        Type::Symbol => ("[Symbol]".to_string(), false),
        Type::Exception => {
            if let Some(obj) = val.as_object() {
                let name =
                    read_data_string_prop_safe(obj, "name").unwrap_or_else(|| "Error".to_string());
                let msg = read_data_string_prop_safe(obj, "message").unwrap_or_default();
                if msg.is_empty() {
                    (name, false)
                } else {
                    (format!("{name}: {msg}"), false)
                }
            } else {
                ("[Error]".to_string(), false)
            }
        }
        Type::Array | Type::Object | Type::Proxy | Type::Module | Type::Unknown => {
            if unsafe { qjs::JS_IsRegExp(val.as_raw()) } {
                if let Some(obj) = val.as_object() {
                    let src = read_string_prop_safe(obj, "source").unwrap_or_default();
                    let flags = read_string_prop_safe(obj, "flags").unwrap_or_default();
                    return (format!("/{src}/{flags}"), false);
                }
            }
            let mut walker = ValueWalker::new(
                MAX_FFI_DEPTH,
                MAX_FFI_NODES,
                cap,
                date_to_iso,
                bigint_to_str,
            );
            match walker.walk(ctx, val) {
                Ok(json) => {
                    let s = serde_json::to_string(&json).unwrap_or_else(|_| "[Object]".to_string());
                    let s = if s.len() > cap {
                        let end = floor_char_boundary(&s, cap);
                        format!("{}...[truncated]", &s[..end])
                    } else {
                        s
                    };
                    (s, walker.saw_unawaited_promise)
                }
                Err(walk_err) => (
                    format!("[unserializable: {walk_err}]"),
                    walker.saw_unawaited_promise,
                ),
            }
        }
    }
}

fn floor_char_boundary(s: &str, max_bytes: usize) -> usize {
    if max_bytes >= s.len() {
        return s.len();
    }
    let mut i = max_bytes;
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

// ============================================================================
// Safe Rust-side conversion: serde_json::Value -> rquickjs::Value
// Uses JS_DefineProperty (`Object::prop`) so `"__proto__"` keys become plain
// own data properties and never mutate prototypes; depth-capped against OOM/stack.
// ============================================================================

fn json_to_js_value<'js>(ctx: &Ctx<'js>, val: &serde_json::Value) -> rquickjs::Result<Value<'js>> {
    json_to_js_value_depth(ctx, val, 0)
}

fn json_to_js_value_depth<'js>(
    ctx: &Ctx<'js>,
    val: &serde_json::Value,
    depth: usize,
) -> rquickjs::Result<Value<'js>> {
    if depth > MAX_JSON_TO_JS_DEPTH {
        return Err(Exception::throw_range(
            ctx,
            "Host payload exceeded maximum nesting depth",
        ));
    }
    match val {
        serde_json::Value::Null => Ok(Value::new_null(ctx.clone())),
        serde_json::Value::Bool(b) => Ok(Value::new_bool(ctx.clone(), *b)),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                if let Ok(i32_val) = i32::try_from(i) {
                    return Ok(Value::new_int(ctx.clone(), i32_val));
                }
                return Ok(Value::new_float(ctx.clone(), i as f64));
            }
            if let Some(u) = n.as_u64() {
                if let Ok(i32_val) = i32::try_from(u) {
                    return Ok(Value::new_int(ctx.clone(), i32_val));
                }
                return Ok(Value::new_float(ctx.clone(), u as f64));
            }
            Ok(Value::new_float(
                ctx.clone(),
                n.as_f64().unwrap_or(f64::NAN),
            ))
        }
        serde_json::Value::String(s) => {
            Ok(rquickjs::String::from_str(ctx.clone(), s)?.into_value())
        }
        serde_json::Value::Array(items) => {
            let arr = rquickjs::Array::new(ctx.clone())?;
            for (idx, item) in items.iter().enumerate() {
                let js_item = json_to_js_value_depth(ctx, item, depth + 1)?;
                arr.set(idx, js_item)?;
            }
            Ok(arr.into_value())
        }
        serde_json::Value::Object(map) => {
            let obj = Object::new(ctx.clone())?;
            for (k, v) in map {
                let js_v = json_to_js_value_depth(ctx, v, depth + 1)?;
                obj.prop(
                    k.as_str(),
                    Property::from(js_v).writable().enumerable().configurable(),
                )?;
            }
            Ok(obj.into_value())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn base_config(code: &str) -> EngineConfig {
        EngineConfig {
            code: code.to_string(),
            tool_names: vec![
                ("echo".to_string(), "echo".to_string()),
                ("mcp_foo_bar".to_string(), "mcp__foo-bar".to_string()),
            ],
            cpu_budget_ms: MAX_CPU_TIME_MS,
            wall_timeout_ms: 5_000,
            heap_limit_bytes: VM_HEAP_LIMIT_BYTES,
            stack_limit_bytes: VM_STACK_LIMIT_BYTES,
        }
    }

    async fn run_simple(config: EngineConfig) -> ScriptResult {
        let mut vm = spawn_vm(config).await.expect("spawn_vm");
        while let Some(req) = vm.req_rx.recv().await {
            if let VmRequest::Done(res) = req {
                let _ = (&mut vm.join).await;
                return res;
            }
        }
        panic!("VM exited without Done");
    }

    #[tokio::test]
    async fn basic_async_return_console_and_inspect() {
        let res = run_simple(base_config(
            r#"
            console.log("hello", 42, { nested: true });
            console.info("info line");
            console.warn("warn line");
            console.error("err line");
            console.debug("debug line");
            inspect("from inspect", [1, 2, 3]);
            const x = await Promise.resolve(21);
            return { answer: x * 2, bigIntSafe: 1735230000000 };
            "#,
        ))
        .await;

        match res {
            ScriptResult::Ok {
                value,
                console,
                cpu_ms: _,
            } => {
                assert_eq!(
                    value,
                    Some(json!({ "answer": 42, "bigIntSafe": 1735230000000i64 }))
                );
                assert_eq!(console.len(), 6);
                assert_eq!(
                    console[0],
                    ("log".into(), "hello 42 {\"nested\":true}".into())
                );
                assert_eq!(console[1], ("info".into(), "info line".into()));
                assert_eq!(console[2], ("warn".into(), "warn line".into()));
                assert_eq!(console[3], ("error".into(), "err line".into()));
                assert_eq!(console[4], ("debug".into(), "debug line".into()));
                assert_eq!(console[5], ("log".into(), "from inspect [1,2,3]".into()));
            }
            ScriptResult::Err { kind, message, .. } => {
                panic!("expected Ok, got {kind}: {message}");
            }
        }
    }

    #[tokio::test]
    async fn unawaited_promise_warns_in_console_inspect_and_return() {
        let res = run_simple(base_config(
            r#"
            const p1 = Promise.resolve(1);
            const p2 = Promise.resolve(2);
            const p3 = Promise.resolve(3);
            console.log(p1);
            inspect(p2);
            return { forgotAwait: p3, ok: true };
            "#,
        ))
        .await;

        match res {
            ScriptResult::Ok { value, console, .. } => {
                assert_eq!(
                    value,
                    Some(json!({ "forgotAwait": "[Promise (unawaited)]", "ok": true }))
                );
                let warns: Vec<&str> = console
                    .iter()
                    .filter(|(lvl, _)| lvl == "warn")
                    .map(|(_, text)| text.as_str())
                    .collect();
                assert!(
                    warns.len() >= 3,
                    "expected warnings for console.log, inspect, and return; got {warns:?}"
                );
                assert!(warns.iter().any(|w| w.contains("console.log")));
                assert!(warns.iter().any(|w| w.contains("inspect")));
                assert!(warns.iter().any(|w| w.contains("return value")));
            }
            other => panic!("expected Ok with warnings, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn promise_all_parallel_tool_calls_and_aliases() {
        let mut cfg = base_config(
            r#"
            const [a, b, c] = await Promise.all([
                tools.echo({ n: 1 }),
                tools.mcp_foo_bar({ n: 2 }),
                tools["mcp__foo-bar"]({ n: 3 }),
            ]);
            let unknownErr = null;
            try {
                await tools.does_not_exist({ x: 1 });
            } catch (e) {
                unknownErr = { name: e.name, message: e.message };
            }
            let collisionErr = null;
            try {
                await tools.dup_tool({});
            } catch (e) {
                collisionErr = { name: e.name, message: e.message };
            }
            const exactA = await tools["dup-tool"]({ k: "exact" });
            return { a, b, c, unknownErr, collisionErr, exactA };
            "#,
        );
        cfg.tool_names.push(("dup_tool".into(), "dup-tool".into()));
        cfg.tool_names.push(("dup_tool".into(), "dup.tool".into()));

        let mut vm = spawn_vm(cfg).await.expect("spawn_vm");
        let mut pending = Vec::new();
        let mut final_res = None;

        while let Some(req) = vm.req_rx.recv().await {
            match req {
                VmRequest::ToolCall { id, name, args } => {
                    pending.push((id, name, args));
                    // Wait until all 3 parallel Promise.all calls arrive before replying out-of-order!
                    if pending.len() == 3 {
                        for (cid, cname, cargs) in pending.drain(..).rev() {
                            vm.resp_tx
                                .send(VmResponse::ToolResult {
                                    id: cid,
                                    ok: true,
                                    payload: json!({ "wire": cname, "args": cargs }),
                                })
                                .unwrap();
                        }
                    } else if pending.len() == 1 && pending[0].1 == "dup-tool" {
                        let (cid, cname, cargs) = pending.pop().unwrap();
                        vm.resp_tx
                            .send(VmResponse::ToolResult {
                                id: cid,
                                ok: true,
                                payload: json!({ "wire": cname, "args": cargs }),
                            })
                            .unwrap();
                    }
                }
                VmRequest::Console { .. } => {}
                VmRequest::Done(res) => {
                    final_res = Some(res);
                    break;
                }
            }
        }
        let _ = (&mut vm.join).await;

        match final_res.expect("Done") {
            ScriptResult::Ok { value, .. } => {
                let v = value.expect("value");
                assert_eq!(v["a"], json!({ "wire": "echo", "args": { "n": 1 } }));
                assert_eq!(
                    v["b"],
                    json!({ "wire": "mcp__foo-bar", "args": { "n": 2 } })
                );
                assert_eq!(
                    v["c"],
                    json!({ "wire": "mcp__foo-bar", "args": { "n": 3 } })
                );
                assert_eq!(v["unknownErr"]["name"], "UnknownToolError");
                assert!(v["unknownErr"]["message"]
                    .as_str()
                    .unwrap()
                    .contains("does_not_exist"));
                assert_eq!(v["collisionErr"]["name"], "UnknownToolError");
                assert!(v["collisionErr"]["message"]
                    .as_str()
                    .unwrap()
                    .contains("Ambiguous"));
                assert_eq!(
                    v["exactA"],
                    json!({ "wire": "dup-tool", "args": { "k": "exact" } })
                );
            }
            ScriptResult::Err { kind, message, .. } => panic!("unexpected err {kind}: {message}"),
        }
    }

    #[tokio::test]
    async fn mcp_server_namespace_and_collision_safe_raw_aliases() {
        let mut cfg = base_config(
            r#"
            const [nsGh, nsGl, uniqueRaw] = await Promise.all([
                tools.github.list_issues({ q: "a" }),
                tools.gitlab.list_issues({ q: "b" }),
                tools.list_tickets({ page: 1 }),
            ]);
            let ambiguousErr = null;
            try { await tools.list_issues({}); } catch (e) { ambiguousErr = e.message; }
            let missingNsTool = null;
            try { await tools.github.nope({}); } catch (e) { missingNsTool = e.message; }
            return { nsGh, nsGl, uniqueRaw, ambiguousErr, missingNsTool, ghKeys: Object.keys(tools.github) };
            "#,
        );
        cfg.tool_names = vec![
            (
                "mcp__github__list_issues".into(),
                "mcp__github__list_issues".into(),
            ),
            ("list_issues".into(), "mcp__github__list_issues".into()),
            (
                "mcp__gitlab__list_issues".into(),
                "mcp__gitlab__list_issues".into(),
            ),
            ("list_issues".into(), "mcp__gitlab__list_issues".into()),
            (
                "mcp__tracker__list_tickets".into(),
                "mcp__tracker__list_tickets".into(),
            ),
            ("list_tickets".into(), "mcp__tracker__list_tickets".into()),
        ];

        let mut vm = spawn_vm(cfg).await.expect("spawn_vm");
        let mut final_res = None;
        while let Some(req) = vm.req_rx.recv().await {
            match req {
                VmRequest::ToolCall { id, name, args } => {
                    vm.resp_tx
                        .send(VmResponse::ToolResult {
                            id,
                            ok: true,
                            payload: json!({ "wire": name, "args": args }),
                        })
                        .unwrap();
                }
                VmRequest::Console { .. } => {}
                VmRequest::Done(res) => {
                    final_res = Some(res);
                    break;
                }
            }
        }
        let _ = (&mut vm.join).await;

        match final_res.expect("Done") {
            ScriptResult::Ok { value: Some(v), .. } => {
                assert_eq!(v["nsGh"]["wire"], "mcp__github__list_issues");
                assert_eq!(v["nsGl"]["wire"], "mcp__gitlab__list_issues");
                assert_eq!(v["uniqueRaw"]["wire"], "mcp__tracker__list_tickets");
                assert!(v["ambiguousErr"].as_str().unwrap().contains("Ambiguous"));
                assert!(v["missingNsTool"]
                    .as_str()
                    .unwrap()
                    .contains("MCP server \"github\""));
                assert_eq!(v["ghKeys"], json!(["list_issues"]));
            }
            other => panic!("expected Ok, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn infinite_loop_cpu_interrupt() {
        let mut cfg = base_config("while (true) {}");
        cfg.cpu_budget_ms = 120;
        let t0 = Instant::now();
        let res = run_simple(cfg).await;
        let elapsed = t0.elapsed();

        assert!(
            elapsed < Duration::from_millis(1000),
            "infinite loop took too long: {elapsed:?}"
        );
        match res {
            ScriptResult::Err { kind, message, .. } => {
                assert_eq!(kind, "CpuTimeoutError", "msg={message}");
            }
            other => panic!("expected CpuTimeoutError, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn infinite_microtask_loop_interrupt() {
        let mut cfg = base_config("while (true) { await null; }");
        cfg.cpu_budget_ms = 120;
        let t0 = Instant::now();
        let res = run_simple(cfg).await;
        let elapsed = t0.elapsed();

        assert!(
            elapsed < Duration::from_millis(1000),
            "microtask loop took too long: {elapsed:?}"
        );
        match res {
            ScriptResult::Err { kind, message, .. } => {
                assert_eq!(kind, "CpuTimeoutError", "msg={message}");
            }
            other => panic!("expected CpuTimeoutError, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn redos_backtracking_interrupted_under_500ms() {
        let mut cfg = base_config(r#"return /(a+)+$/.test("a".repeat(40) + "!");"#);
        cfg.cpu_budget_ms = 150;
        let t0 = Instant::now();
        let res = run_simple(cfg).await;
        let elapsed = t0.elapsed();

        assert!(
            elapsed < Duration::from_millis(500),
            "ReDoS must be interrupted in <500ms, took {elapsed:?}"
        );
        match res {
            ScriptResult::Err { kind, message, .. } => {
                assert_eq!(kind, "CpuTimeoutError", "msg={message}");
            }
            other => panic!("expected CpuTimeoutError on ReDoS, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn heap_oom_64mb_cap_enforced() {
        let cfg = base_config(
            r#"
            const chunks = [];
            while (true) {
                chunks.push("x".repeat(1024 * 1024));
            }
            "#,
        );
        let res = run_simple(cfg).await;
        match res {
            ScriptResult::Err { kind, message, .. } => {
                assert!(
                    kind == "MemoryLimitError"
                        || message.to_ascii_lowercase().contains("out of memory"),
                    "expected OOM error, got {kind}: {message}"
                );
            }
            other => panic!("expected MemoryLimitError, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn dag_exponential_object_rejected_without_oom() {
        let cfg = base_config(
            r#"
            let a = "xxxxxxxx";
            for (let i = 0; i < 30; i++) {
                a = [a, a];
            }
            return a;
            "#,
        );
        let t0 = Instant::now();
        let res = run_simple(cfg).await;
        assert!(t0.elapsed() < Duration::from_secs(2));
        match res {
            ScriptResult::Err { kind, message, .. } => {
                assert_eq!(kind, "FfiLimitError", "msg={message}");
            }
            other => panic!("expected FfiLimitError on DAG bomb, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn deep_10000_object_rejected_without_stack_overflow() {
        let cfg = base_config(
            r#"
            let o = { leaf: 1 };
            for (let i = 0; i < 10000; i++) {
                o = { next: o };
            }
            return o;
            "#,
        );
        let res = run_simple(cfg).await;
        match res {
            ScriptResult::Err { kind, message, .. } => {
                assert_eq!(kind, "RangeError", "msg={message}");
                assert!(message.contains("depth"), "msg={message}");
            }
            other => panic!("expected RangeError on deep nesting, got {other:?}"),
        }

        // Circular reference is also rejected cleanly.
        let cyc = run_simple(base_config(
            r#"
            const a = {};
            a.self = a;
            return a;
            "#,
        ))
        .await;
        match cyc {
            ScriptResult::Err { kind, message, .. } => {
                assert_eq!(kind, "TypeError", "msg={message}");
                assert!(message.contains("circular"), "msg={message}");
            }
            other => panic!("expected TypeError on cycle, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn stalled_promise_detected_immediately() {
        let cfg = base_config("await new Promise(() => {});");
        let t0 = Instant::now();
        let res = run_simple(cfg).await;
        assert!(t0.elapsed() < Duration::from_millis(500));
        match res {
            ScriptResult::Err { kind, .. } => {
                assert_eq!(kind, "StalledPromiseError");
            }
            other => panic!("expected StalledPromiseError, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn prototype_pollution_and_intrinsic_tampering_immunity() {
        let cfg = base_config(
            r#"
            JSON.stringify = null;
            JSON.parse = null;
            Object.prototype.x = 1;
            Object.prototype[0] = "polluted";
            Object.prototype.toJSON = () => "hacked";
            Array.prototype[Symbol.iterator] = null;
            Map.prototype.get = null;
            Error = null;
            Promise = null;

            const echoed = await tools.echo({ clean: "yes" });
            console.log("safe", { k: 1 });
            inspect("still safe");

            let unknownName = null;
            try {
                await tools.missing_tool();
            } catch (e) {
                unknownName = e.name;
            }

            const sparse = new Array(2);
            sparse[1] = "ok";

            return {
                a: 2,
                echoed,
                unknownName,
                sparse,
                toJSON() { throw new Error("must never be called"); },
            };
            "#,
        );

        let mut vm = spawn_vm(cfg).await.expect("spawn_vm");
        let mut final_res = None;
        while let Some(req) = vm.req_rx.recv().await {
            match req {
                VmRequest::ToolCall { id, name, args } => {
                    assert_eq!(name, "echo");
                    // Must NOT include polluted Object.prototype.x!
                    assert_eq!(args, json!({ "clean": "yes" }));
                    vm.resp_tx
                        .send(VmResponse::ToolResult {
                            id,
                            ok: true,
                            payload: json!({ "ok": true, "__proto__": { "safeOwn": 1 } }),
                        })
                        .unwrap();
                }
                VmRequest::Console { .. } => {}
                VmRequest::Done(res) => {
                    final_res = Some(res);
                    break;
                }
            }
        }
        let _ = (&mut vm.join).await;

        match final_res.expect("Done") {
            ScriptResult::Ok { value, console, .. } => {
                let v = value.expect("value");
                assert_eq!(v["a"], 2);
                assert_eq!(v["unknownName"], "UnknownToolError");
                assert_eq!(v["sparse"], json!([null, "ok"]));
                assert!(v.get("x").is_none(), "Object.prototype.x leaked: {v}");
                assert_eq!(v["echoed"]["ok"], true);
                assert!(console
                    .iter()
                    .any(|(l, t)| l == "log" && t == "safe {\"k\":1}"));
                assert!(console.iter().any(|(l, t)| l == "log" && t == "still safe"));
            }
            ScriptResult::Err { kind, message, .. } => {
                panic!("prototype pollution broke engine: {kind}: {message}");
            }
        }
    }

    #[tokio::test]
    async fn approval_clock_pauser_freezes_wall_timeout() {
        // 1. With ApprovalClockPauser held during a 320ms wait, a 150ms wall timeout MUST NOT fire.
        let mut cfg = base_config("return await tools.echo({ wait: true });");
        cfg.wall_timeout_ms = 150;
        let mut vm = spawn_vm(cfg).await.expect("spawn_vm");

        let mut result = None;
        while let Some(req) = vm.req_rx.recv().await {
            match req {
                VmRequest::ToolCall { id, .. } => {
                    let _pause = vm.clock_pauser.pause();
                    // Nested pause also safe
                    {
                        let _nested = vm.clock_pauser.pause();
                        tokio::time::sleep(Duration::from_millis(160)).await;
                    }
                    tokio::time::sleep(Duration::from_millis(160)).await;
                    drop(_pause);
                    vm.resp_tx
                        .send(VmResponse::ToolResult {
                            id,
                            ok: true,
                            payload: json!("approved"),
                        })
                        .unwrap();
                }
                VmRequest::Console { .. } => {}
                VmRequest::Done(res) => {
                    result = Some(res);
                    break;
                }
            }
        }
        let _ = (&mut vm.join).await;
        match result.expect("Done") {
            ScriptResult::Ok { value, .. } => assert_eq!(value, Some(json!("approved"))),
            other => panic!("expected Ok when clock was paused, got {other:?}"),
        }

        // 2. Without pausing, waiting longer than wall_timeout_ms MUST trigger TimeoutError.
        let mut cfg2 = base_config("return await tools.echo({ slow: true });");
        cfg2.wall_timeout_ms = 100;
        let mut vm2 = spawn_vm(cfg2).await.expect("spawn_vm");
        let mut result2 = None;
        while let Some(req) = vm2.req_rx.recv().await {
            match req {
                VmRequest::ToolCall { .. } => {
                    // Deliberately do not reply and do not pause clock.
                }
                VmRequest::Console { .. } => {}
                VmRequest::Done(res) => {
                    result2 = Some(res);
                    break;
                }
            }
        }
        let _ = (&mut vm2.join).await;
        match result2.expect("Done") {
            ScriptResult::Err { kind, .. } => assert_eq!(kind, "TimeoutError"),
            other => panic!("expected TimeoutError when unpaused, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn pure_es2023_intrinsics_only_and_ts_syntax_hint() {
        let res = run_simple(base_config(
            r#"
            return {
                sab: typeof SharedArrayBuffer,
                atomics: typeof Atomics,
                weakRef: typeof WeakRef,
                finReg: typeof FinalizationRegistry,
                perf: typeof performance,
                setTimeout: typeof setTimeout,
                fetch: typeof fetch,
                hasMap: typeof Map === "function",
                hasUint8: typeof Uint8Array === "function",
                iso: new Date(0),
            };
            "#,
        ))
        .await;
        match res {
            ScriptResult::Ok { value, .. } => {
                let v = value.expect("value");
                assert_eq!(v["sab"], "undefined");
                assert_eq!(v["atomics"], "undefined");
                assert_eq!(v["weakRef"], "undefined");
                assert_eq!(v["finReg"], "undefined");
                assert_eq!(v["perf"], "undefined");
                assert_eq!(v["setTimeout"], "undefined");
                assert_eq!(v["fetch"], "undefined");
                assert_eq!(v["hasMap"], true);
                assert_eq!(v["hasUint8"], true);
                assert_eq!(v["iso"], "1970-01-01T00:00:00.000Z");
            }
            other => panic!("expected Ok, got {other:?}"),
        }

        // Type-only TypeScript annotations are transparently stripped via tree-sitter-typescript
        // on the SyntaxError fallback path while preserving exact line numbers.
        let ts_ok = run_simple(base_config(
            r#"
            interface Item { name: string; count: number }
            type Summary = { total: number; first: string };
            const items: Item[] = [{ name: "a", count: 2 }, { name: "b", count: 3 }];
            const map = new Map<string, number>();
            for (const item of items) { map.set(item.name, item.count); }
            function sum(list: Item[], extra?: number): number {
                return list.reduce((acc: number, it: Item) => acc + it.count, extra ?? 0);
            }
            const total = (sum(items) as unknown as number);
            const first = items[0]!.name;
            const names = ["x", null, "y"].filter((s): s is string => typeof s === "string");
            const id = <T,>(v: T): T => v;
            const cfg = { ok: true } as const satisfies { ok: boolean };
            const out: Summary = { total: id(total), first };
            return { ...out, names, ok: cfg.ok };
            "#,
        ))
        .await;
        match ts_ok {
            ScriptResult::Ok { value: Some(v), .. } => {
                assert_eq!(
                    v,
                    json!({ "total": 5, "first": "a", "names": ["x", "y"], "ok": true })
                );
            }
            other => panic!("expected type-only TS script to succeed, got {other:?}"),
        }

        // Line numbers remain exact after multi-line TS interface/type erasure.
        let ts_line_err = run_simple(base_config(
            "interface Header {\n  a: number;\n  b: string;\n}\nconst x: number = 1;\nthrow new Error('boom-line-6');",
        ))
        .await;
        match ts_line_err {
            ScriptResult::Err {
                kind,
                message,
                stack,
                ..
            } => {
                assert_eq!(kind, "Error");
                assert!(message.contains("boom-line-6"));
                assert!(
                    stack.as_deref().unwrap_or("").contains("code_exec.js:6"),
                    "expected stack frame at line 6, got: {stack:?}"
                );
            }
            other => panic!("expected runtime Error at line 6, got {other:?}"),
        }

        // Unsupported runtime TS constructs (enum / namespace / parameter properties) still fail with SyntaxError + hint.
        for ts_runtime_snippet in [
            "enum Color { Red = 1, Blue = 2 }",
            "namespace Foo { export const x = 1; }",
            "class Box { constructor(private val: number) {} }",
        ] {
            let err = run_simple(base_config(ts_runtime_snippet)).await;
            match err {
                ScriptResult::Err { kind, message, .. } => {
                    assert_eq!(kind, "SyntaxError", "snippet={ts_runtime_snippet}");
                    assert!(
                        message.contains(TS_SYNTAX_HINT),
                        "expected TS hint for `{ts_runtime_snippet}`, got: {message}"
                    );
                }
                other => {
                    panic!("expected SyntaxError for `{ts_runtime_snippet}`, got {other:?}")
                }
            }
        }

        // Plain JS SyntaxError does NOT append TS hint.
        let plain_err = run_simple(base_config("const x = (;")).await;
        match plain_err {
            ScriptResult::Err { kind, message, .. } => {
                assert_eq!(kind, "SyntaxError");
                assert!(
                    !message.contains(TS_SYNTAX_HINT),
                    "unexpected TS hint: {message}"
                );
            }
            other => panic!("expected SyntaxError, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn abort_response_is_uncatchable_and_drop_cleans_up_permits() {
        // VmResponse::Abort cannot be swallowed by JS try/catch.
        let cfg = base_config(
            r#"
            try {
                await tools.echo({});
            } catch (e) {
                return "swallowed";
            }
            return "done";
            "#,
        );
        let mut vm = spawn_vm(cfg).await.expect("spawn_vm");
        let mut final_res = None;
        while let Some(req) = vm.req_rx.recv().await {
            match req {
                VmRequest::ToolCall { .. } => {
                    vm.resp_tx
                        .send(VmResponse::Abort {
                            reason: "WorkflowHook blocked".to_string(),
                        })
                        .unwrap();
                }
                VmRequest::Console { .. } => {}
                VmRequest::Done(res) => {
                    final_res = Some(res);
                    break;
                }
            }
        }
        let _ = (&mut vm.join).await;
        match final_res.expect("Done") {
            ScriptResult::Err { kind, message, .. } => {
                assert_eq!(kind, "AbortError");
                assert_eq!(message, "WorkflowHook blocked");
            }
            other => panic!("expected AbortError, got {other:?}"),
        }

        // Dropping RunningVm while JS is spinning or waiting wakes & terminates the
        // blocking thread cleanly and returns its semaphore permit (20 sequential drops > MAX_ACTIVE_SCRIPTS = 8).
        for i in 0..20 {
            let cfg = if i % 2 == 0 {
                base_config("while (true) {}")
            } else {
                base_config("return await tools.echo({ i: 1 });")
            };
            let vm = spawn_vm(cfg).await.expect("spawn_vm");
            let flag = Arc::clone(&vm.interrupt_flag);
            drop(vm);
            assert!(
                flag.load(Ordering::Acquire),
                "RunningVm::drop must set interrupt_flag"
            );
        }

        // Wait briefly for all dropped blocking threads to release their permits.
        let deadline = Instant::now() + Duration::from_secs(3);
        while ACTIVE_SCRIPT_PERMITS.available_permits() < MAX_ACTIVE_SCRIPTS
            && Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            ACTIVE_SCRIPT_PERMITS.available_permits(),
            MAX_ACTIVE_SCRIPTS,
            "all semaphore permits must be released after VMs exit"
        );
    }

    #[tokio::test]
    async fn line_numbers_preserved_and_active_cpu_excludes_host_io() {
        // Line 1 error preserves `:1:` and line 3 error preserves `:3:`.
        let err1 = run_simple(base_config("throw new Error('on_line_1');")).await;
        match err1 {
            ScriptResult::Err {
                kind,
                message,
                stack,
                ..
            } => {
                assert_eq!(kind, "Error");
                assert_eq!(message, "on_line_1");
                let stk = stack.expect("stack trace");
                assert!(stk.contains("code_exec.js:1"), "stack={stk}");
            }
            other => panic!("expected Error on line 1, got {other:?}"),
        }

        let err3 = run_simple(base_config(
            "const a = 1;\nconst b = 2;\nthrow new Error('on_line_3');",
        ))
        .await;
        match err3 {
            ScriptResult::Err { stack, .. } => {
                let stk = stack.expect("stack trace");
                assert!(stk.contains("code_exec.js:3"), "stack={stk}");
            }
            other => panic!("expected Error on line 3, got {other:?}"),
        }

        // Active CPU accounting excludes time parked awaiting host tool calls:
        // cpu_budget_ms = 120ms, host sleeps 280ms -> MUST succeed with low cpu_ms!
        let mut cfg = base_config("return await tools.echo({ slowIo: true });");
        cfg.cpu_budget_ms = 120;
        cfg.wall_timeout_ms = 3_000;
        let mut vm = spawn_vm(cfg).await.expect("spawn_vm");
        let mut res = None;
        while let Some(req) = vm.req_rx.recv().await {
            match req {
                VmRequest::ToolCall { id, .. } => {
                    tokio::time::sleep(Duration::from_millis(280)).await;
                    vm.resp_tx
                        .send(VmResponse::ToolResult {
                            id,
                            ok: true,
                            payload: json!("io_done"),
                        })
                        .unwrap();
                }
                VmRequest::Console { .. } => {}
                VmRequest::Done(r) => {
                    res = Some(r);
                    break;
                }
            }
        }
        let _ = (&mut vm.join).await;
        match res.expect("Done") {
            ScriptResult::Ok { value, cpu_ms, .. } => {
                assert_eq!(value, Some(json!("io_done")));
                assert!(
                    cpu_ms < 100,
                    "host I/O wait must not count toward active cpu_ms (got {cpu_ms}ms)"
                );
            }
            other => panic!("expected Ok after slow host I/O, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn adversarial_ffi_args_sparse_array_getters_stack_and_console_caps() {
        // 1. Oversized args (>512 KiB) & DAG bomb passed to tools.echo are rejected cleanly before reaching host.
        let cfg = base_config(
            r#"
            let dag = "xxxxxxxx";
            for (let i = 0; i < 30; i++) dag = [dag, dag];
            let dagErr = null;
            try { await tools.echo(dag); } catch (e) { dagErr = e.name; }
            let bigErr = null;
            try { await tools.echo({ big: "a".repeat(600 * 1024) }); } catch (e) { bigErr = e.name; }
            return { dagErr, bigErr };
            "#,
        );
        let mut vm = spawn_vm(cfg).await.expect("spawn_vm");
        let mut host_calls = 0usize;
        let mut final_res = None;
        while let Some(req) = vm.req_rx.recv().await {
            match req {
                VmRequest::ToolCall { .. } => host_calls += 1,
                VmRequest::Console { .. } => {}
                VmRequest::Done(r) => {
                    final_res = Some(r);
                    break;
                }
            }
        }
        let _ = (&mut vm.join).await;
        assert_eq!(
            host_calls, 0,
            "bounded FFI walker must reject bad args before sending to host"
        );
        match final_res.expect("Done") {
            ScriptResult::Ok { value, .. } => {
                assert_eq!(
                    value,
                    Some(json!({ "dagErr": "FfiLimitError", "bigErr": "FfiLimitError" }))
                );
            }
            other => panic!("expected Ok with caught FfiLimitErrors, got {other:?}"),
        }

        // 2. Giant sparse array rejected in O(1) without OOM.
        let sparse_res =
            run_simple(base_config("const a = []; a[10_000_000] = 1; return a;")).await;
        match sparse_res {
            ScriptResult::Err { kind, .. } => assert_eq!(kind, "FfiLimitError"),
            other => panic!("expected FfiLimitError on giant sparse array, got {other:?}"),
        }

        // 3. Infinite-loop getter in return value interrupted by CPU budget.
        let mut getter_cfg = base_config("return { get boom() { while (true) {} } };");
        getter_cfg.cpu_budget_ms = 120;
        let t0 = Instant::now();
        let getter_res = run_simple(getter_cfg).await;
        assert!(t0.elapsed() < Duration::from_millis(1000));
        match getter_res {
            ScriptResult::Err { kind, .. } => assert_eq!(kind, "CpuTimeoutError"),
            other => panic!("expected CpuTimeoutError on infinite getter, got {other:?}"),
        }

        // 4. Infinite-loop getters on thrown Error.message & Error.stack NEVER execute during error extraction!
        let mut err_getter_cfg = base_config(
            r#"
            const e = new Error("safe");
            Object.defineProperty(e, "message", { get() { while (true) {} } });
            Object.defineProperty(e, "stack", { get() { while (true) {} } });
            throw e;
            "#,
        );
        err_getter_cfg.cpu_budget_ms = 120;
        let t1 = Instant::now();
        let err_getter_res = run_simple(err_getter_cfg).await;
        assert!(
            t1.elapsed() < Duration::from_millis(500),
            "hostile Error getter must not hang error extraction"
        );
        assert!(matches!(err_getter_res, ScriptResult::Err { .. }));

        // 5. JS call stack overflow caught cleanly by set_max_stack_size.
        let stack_res = run_simple(base_config("function f(n) { return f(n + 1); } f(0);")).await;
        match stack_res {
            ScriptResult::Err { message, .. } => {
                assert!(
                    message.to_ascii_lowercase().contains("stack"),
                    "expected stack overflow error, got: {message}"
                );
            }
            other => panic!("expected stack overflow Err, got {other:?}"),
        }

        // 6. Console byte budget caps output cleanly without OOM.
        let console_res = run_simple(base_config(
            r#"
            const chunk = "x".repeat(64 * 1024);
            for (let i = 0; i < 64; i++) console.log(chunk);
            return "ok";
            "#,
        ))
        .await;
        match console_res {
            ScriptResult::Ok { value, console, .. } => {
                assert_eq!(value, Some(json!("ok")));
                assert!(
                    console
                        .last()
                        .map(|(l, t)| l == "warn" && t.contains("truncated"))
                        .unwrap_or(false),
                    "expected console truncation notice"
                );
            }
            other => panic!("expected Ok with truncated console, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn sync_burst_200_unawaited_tool_calls_never_deadlocks() {
        // Reproduces the P0 bidirectional-channel deadlock scenario:
        // 200 synchronous tool calls fired before awaiting any response.
        let cfg = base_config(
            r#"
            const calls = [];
            for (let i = 0; i < 200; i++) {
                calls.push(tools.echo({ i }));
            }
            const settled = await Promise.allSettled(calls);
            const rejectedBudget = settled.filter(
                (s) => s.status === "rejected" && s.reason && s.reason.name === "CallBudgetError"
            ).length;
            const rejectedHost = settled.filter(
                (s) => s.status === "rejected" && s.reason && s.reason.name === "ToolError"
            ).length;
            return { total: settled.length, rejectedBudget, rejectedHost };
            "#,
        );

        let t0 = Instant::now();
        let mut vm = spawn_vm(cfg).await.expect("spawn_vm");
        let mut final_res = None;
        while let Some(req) = vm.req_rx.recv().await {
            match req {
                VmRequest::ToolCall { id, .. } => {
                    // Non-blocking send on UnboundedSender: can never stall the coordinator.
                    vm.resp_tx
                        .send(VmResponse::ToolResult {
                            id,
                            ok: false,
                            payload: json!("rejected by host"),
                        })
                        .unwrap();
                }
                VmRequest::Console { .. } => {}
                VmRequest::Done(r) => {
                    final_res = Some(r);
                    break;
                }
            }
        }
        let _ = (&mut vm.join).await;

        assert!(
            t0.elapsed() < Duration::from_secs(1),
            "200-call sync burst took too long: {:?}",
            t0.elapsed()
        );
        match final_res.expect("Done") {
            ScriptResult::Ok { value, .. } => {
                let v = value.expect("value");
                assert_eq!(v["total"], 200);
                assert_eq!(v["rejectedHost"], MAX_INFLIGHT_HOST_CALLS as u64);
                assert_eq!(v["rejectedBudget"], (200 - MAX_INFLIGHT_HOST_CALLS) as u64);
            }
            other => panic!("expected Ok from 200-call burst, got {other:?}"),
        }

        // Also verify `send_req` honors `wall_timeout_ms` even if coordinator stops reading `req_rx`.
        let mut stall_cfg = base_config(
            r#"
            for (let i = 0; i < 120; i++) {
                tools.echo({ i });
            }
            return "unreachable";
            "#,
        );
        stall_cfg.wall_timeout_ms = 120;
        let t1 = Instant::now();
        let mut stall_vm = spawn_vm(stall_cfg).await.expect("spawn_vm");
        // Deliberately DO NOT drain `stall_vm.req_rx` until VM exits via wall_timeout_ms!
        let _ = tokio::time::timeout(Duration::from_secs(2), &mut stall_vm.join)
            .await
            .expect("stalled send_req must exit on wall_timeout_ms");
        assert!(
            t1.elapsed() < Duration::from_secs(1),
            "stalled send_req took too long: {:?}",
            t1.elapsed()
        );
    }

    #[tokio::test]
    async fn utf8_multibyte_truncation_never_splits_cjk_or_emoji() {
        let sample = "你好世界🚀🔥测试ABC";
        let raw = sample.as_bytes();
        for cap in 0..=raw.len() + 2 {
            let out = truncate_utf8_bytes_lossy(raw, cap);
            assert!(
                !out.contains('\u{FFFD}'),
                "cap={cap} produced replacement char in `{out}`"
            );
            assert!(
                out.len() <= cap,
                "cap={cap} exceeded byte limit: {}",
                out.len()
            );
            assert!(
                sample.starts_with(&out),
                "cap={cap} not a clean prefix: `{out}`"
            );
        }

        // Throw an Error whose message is >16 KiB of 3-byte CJK chars (16384 % 3 != 0!).
        let err_res = run_simple(base_config(r#"throw new Error("中".repeat(7000));"#)).await;
        match err_res {
            ScriptResult::Err { kind, message, .. } => {
                assert_eq!(kind, "Error");
                assert!(
                    !message.contains('\u{FFFD}'),
                    "error message split CJK char"
                );
                assert!(message.len() <= 16 * 1024);
                assert!(message.starts_with("中中中"));
            }
            other => panic!("expected Error, got {other:?}"),
        }

        // Console log a >512 KiB CJK string (524288 % 3 != 0!).
        let log_res = run_simple(base_config(
            r#"console.log("汉".repeat(200000)); return "ok";"#,
        ))
        .await;
        match log_res {
            ScriptResult::Ok { console, .. } => {
                let (_, text) = console.first().expect("console line");
                assert!(
                    !text.contains('\u{FFFD}'),
                    "console truncation split CJK char"
                );
                assert!(text.ends_with("...[truncated]"));
            }
            other => panic!("expected Ok, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn bigint_dos_terminates_cleanly_within_budget() {
        let mut cfg = base_config("return 2n ** 100000000n;");
        cfg.cpu_budget_ms = 200;
        let t0 = Instant::now();
        let res = run_simple(cfg).await;
        let elapsed = t0.elapsed();

        assert!(
            elapsed < Duration::from_millis(1000),
            "BigInt DoS took too long: {elapsed:?}"
        );
        match res {
            ScriptResult::Err { kind, message, .. } => {
                assert!(
                    matches!(
                        kind.as_str(),
                        "RangeError" | "MemoryLimitError" | "CpuTimeoutError" | "InternalError"
                    ),
                    "unexpected BigInt DoS error kind={kind}, message={message}"
                );
            }
            other => panic!("expected clean error on BigInt DoS, got {other:?}"),
        }

        // Non-DoS large BigInt exceeding i64 converts losslessly to exact decimal string
        // (never silently truncated to 0 modulo 2^64).
        let safe_big = run_simple(base_config(
            "console.log(2n ** 100n); return { big: 2n ** 100n, small: 42n };",
        ))
        .await;
        match safe_big {
            ScriptResult::Ok { value, console, .. } => {
                assert_eq!(
                    value,
                    Some(json!({ "big": "1267650600228229401496703205376", "small": 42 }))
                );
                assert_eq!(
                    console[0],
                    ("log".into(), "1267650600228229401496703205376n".into())
                );
            }
            other => panic!("expected Ok for safe BigInt, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn warm_thread_quickjs_startup_latency_benchmark() {
        // Warm up Tokio's spawn_blocking pool with 1 run, then measure 20 fresh QuickJS-NG
        // sandbox lifecycles (spawn_vm -> Runtime/Context/prelude -> eval -> Done -> join).
        let _ = run_simple(base_config("return 1 + 1;")).await;

        let mut samples_ms: Vec<f64> = Vec::with_capacity(20);
        for i in 0..20 {
            let t0 = Instant::now();
            let res = run_simple(base_config(&format!("return {i} + 1;"))).await;
            let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
            match res {
                ScriptResult::Ok { value, .. } => assert_eq!(value, Some(json!(i + 1))),
                other => panic!("benchmark run {i} failed: {other:?}"),
            }
            samples_ms.push(elapsed_ms);
        }

        samples_ms.sort_by(|a, b| a.total_cmp(b));
        let min_ms = samples_ms[0];
        let median_ms = (samples_ms[9] + samples_ms[10]) / 2.0;
        let p95_ms = samples_ms[18];
        let max_ms = samples_ms[19];
        println!(
            "[code_exec benchmark] QuickJS-NG warm-thread startup (n=20): min={min_ms:.2}ms median={median_ms:.2}ms p95={p95_ms:.2}ms max={max_ms:.2}ms"
        );

        // Generous ceiling so heavily-loaded CI never flakes while catching major regressions.
        assert!(
            median_ms < 50.0,
            "QuickJS warm-thread startup median unexpectedly slow: {median_ms:.2}ms"
        );
    }
}
