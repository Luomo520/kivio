---
status: accepted
---

# 低频工具按需加载

2026-11-09，用户授权主代理在工具瘦身任务中自行决定细节。本文决定内置运行时如何减少每次请求携带的工具定义。前置工作已完成：基线测试（`src-tauri/src/chat/commands/tool_baseline_tests.rs`）、自动化与定时任务工具合并、无知识库时隐藏 `knowledge_search`、描述压缩与工具顺序稳定。

参考实现：oh-my-pi 的 `xd://` 设备（`packages/coding-agent/src/tools/xdev.ts`、`essential-tools.ts`，2026-11-08 快照）；OpenCode 的 Code Mode `search`（MCP 默认不进主列表）；Pi 默认只给 `read`/`bash`/`edit`/`write`。

## 决定

内置工具分为**常驻**和**按需**两类，类别写在 `NativeToolEntry` 上（`load_mode`），是唯一来源；外部 MCP 工具按规模阈值自动纳入同一按需体系。

- 常驻工具照旧进入模型工具列表。
- 当本轮存在至少一个按需工具时，按需工具不进入工具列表，并在波动尾部工具（跨会话编排、`schedule`、`bot_*`、`goal_*`、外部 MCP）之前稳定插入两项极轻量元工具 `tool_search` 与 `tool_call`（合计约 115 tokens，不依赖本轮是否存在文件写入工具 `write`，因此在只读 `Plan` 模式、纯聊 `Chat` 模式及子代理中统一生效）：
  - `tool_search`（`{"query": "<名称/服务名/关键词>"}`）检索当前会话可用的内置与 MCP 按需工具，返回完整说明与输入 JSON Schema（空查询列出精简目录）。
  - `tool_call`（`{"name": "<精确工具名>", "arguments": {...}}`）以原生 JSON 对象参数执行目标工具，避免嵌套 JSON 字符串双重转义。
  - 同时完整保留 `read tool://`、`read tool://<name>`、`write tool://<name>` 与按原名直接调用的向后兼容。
- 系统提示只放 `<on_demand_tools>` 精简目录（内置按需工具一行一个；延迟的 MCP 工具超过 8 项时按 Server 聚合为单行摘要），不内联 schema。

### 常驻与按需的划分

常驻：`read`、`write`、`edit`、`bash`、`grep`、`glob`、`skill`、`ask_user`、`todo_write`、`task`、`web_search`、`web_fetch`、`save_plan`、Goal 工具，以及存在按需工具时自动挂载的 `tool_search`、`tool_call`。

- `web_search`、`ask_user`、`todo_write`、`grep` 固定常驻：网页搜索、交互提问与清单工具与宿主深度集成，隐藏后失去即时调用效果。
- Goal 与 `save_plan` 由会话状态决定是否出现，已经按模式追加，不再加一层。

按需：`automation`、`schedule`、`kivio_inspect`、`kivio_configure`、`html_render`、`html_preview`、`bash_output`、`kill_background`、`memory_*`、`advisor`、`knowledge_search`、`bot_*`、对话编排与跨 CLI 委派工具（`orchestrator_capabilities`、`delegate_task`、`create_threads`、`task_status`、`task_cancel`、`kivio_thread_*`、`kivio_pending_request`、`kivio_submit_output`）。新增内置工具默认按需，需要常驻须说明理由并更新本文。

外部 MCP 工具按规模自动分级（2026-12-26 更新）：
- 未被本轮用户 `@mention` 点名的外部 MCP 工具总计 `<= 4` 个且参数定义 `< 4,800` 字符（约 1,200 tokens）时保持直发，省去额外检索往返；
- 超出该阈值（或显式标注 `deferLoading: true`）时自动转为按需加载，由 `tool_search` 按工具名、Server 名与描述词项检索、`tool_call` 执行；本轮用户显式 `@mention` 的 MCP 服务保持直发。

## 约束

1. **授权不降级。** `tool_call` 与 `write tool://<name>` 执行时，均在 `ApplicationToolExecutor::resolve_tool_call` 中先还原为**被调用工具**，后续审批、会话授权、MCP 凭据范围、plan/chat 只读限制、按 action 的只读判断、Hook、超时和并行策略全部按目标工具元数据判断。只读模式下复合工具（如 `automation`、`schedule`）同步裁剪写入专用巨型参数字段。
2. **可见即可用。** `tool_search` 与 `read tool://` 只检索本轮实际可执行的按需工具，经过与常驻工具相同的过滤（设置开关、模式过滤、子代理角色白名单、工作流禁用）。未显式声明 `tools` 白名单的默认子代理（如 `general`）自动剥离宿主管理与主对话 UI 卡片工具（`automation`、`kivio_inspect`、`kivio_configure`、`html_render`、`html_preview`）。未列出的名字执行时返回与 `disabled_builtin_tool_feedback` 相同的提示。
3. **直接调用与旧协议兼容。** 模型直接调用按需工具原名或通过 `write tool://<name>` 调用时，仍能找到并执行，等价于 `tool_call`；历史记录中的工具卡片照常显示。
4. **子代理。** 角色白名单写的是内部工具名，不写 `tool://` 或 `tool_call`。只读子代理与 `Plan`/`Chat` 模式只能执行只读动作。
5. **展示。** 流式草稿与落盘工具卡片统一显示被调用的目标工具本身（名称、来源 `server_id`、参数、结果），不显示为 `tool_call` 或文件写入包装层。
6. **开关。** 设置中保留“低频工具按需加载”开关，默认开启；关闭时所有可用工具回到工具列表，且不注入 `tool_search` / `tool_call`，用于对照和排障。

## 取舍

- 接受首次使用按需工具多一次 `read` 的往返；参数错误时直接返回 schema，避免再读一次。
- 接受模型需要学会 `tool://` 协议；目录写进系统提示，且直接调用按需工具名仍然有效，降低误用成本。
- 不采用 OpenCode 的 `execute` 脚本方案：需要新的运行时与沙箱，超出本次目标。

## 验收

- 基线测试中 Agent 模式工具数降到常驻集合，Tools token 相对 ec86706a 明显下降，并记录数字。
- 测试覆盖：目录过滤与常驻集合一致；按需工具经 `write tool://` 与直接调用走同一审批与只读判断；plan 模式拒绝写类动作；未授权工具不出现在目录且执行被拒；开关关闭时恢复全量列表。
- 用真实模型验证至少一次 `read tool://` → `write tool://automation`（action=list）完整调用。未执行的验证须在交付说明中明示。
