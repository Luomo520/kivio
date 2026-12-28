//! Host runtime bridge for Kivio Bot Group Rooms (`kivio_work::bots::group_rooms`).
//! Coordinates member seat `Conversation` creation/retirement, `additional_directories` folder
//! sync, shared attachment claiming, 96 KiB `GroupContextPacket` dispatch via `OrchestrationQueue`,
//! `/compact` execution, accurate turn-end settlement (`stream_outcome == "error"`), dead-turn
//! self-healing, `WaitingPeer` synthesis, async rolling summaries, cross-chat bridging, and
//! cross-device remote member delivery.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use base64::{engine::general_purpose::STANDARD, Engine};
use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::app_mcp::peers::{post_persistent_peer_action, Action};
use crate::chat::{
    commands::catalog::create_chat_conversation_configured,
    model::{
        generate_request_from_openai_messages, generate_via_stream_collect, GenerateOptions,
        GenerateRequestContext,
    },
    model_metadata::chat_max_output_tokens_on_wire,
    orchestration::{
        enqueue_peer_bot_message, enqueue_peer_bot_message_with_inputs,
        inputs::{DeliveryInputs, UploadedFile},
        BOT_EVENT_OWNER,
    },
    orchestration_queue::{OrchestrationQueue, QueueStatus},
    storage::load_conversation,
};
use crate::host::{AppHandle, Emitter, Manager};
use crate::peer_handoff::{ensure_service, LinkedSenderThread, PeerAccessLevel};
use crate::state::AppState;

pub use kivio_work::bots::group_mentions::BotGroupReplyMode;
pub use kivio_work::bots::group_mentions::{
    is_bot_group_operation_id, is_bot_group_seat_conversation_id, is_remote_member_key,
};
pub use kivio_work::bots::group_rooms::{
    mint_group_seat_conversation_id, BotGroupAttachment, BotGroupAuthor, BotGroupCreateInput,
    BotGroupLatest, BotGroupMemberSeat, BotGroupMemoryDocument, BotGroupMessage,
    BotGroupMessageKind, BotGroupProvenance, BotGroupQuote, BotGroupRemoteMember, BotGroupRoom,
    BotGroupSendInput, BotGroupTaskWait, BotGroupThread, BotGroupTranscriptPage, BotGroupTurn,
    BotGroupTurnRemoteState, BotGroupTurnStatus, BotGroupUpdateInput, CrossChatReturnTarget,
    PreparedGroupTurnDelivery, SettledGroupTurnOutcome,
};

pub const GROUP_ROOM_CHANGED_EVENT: &str = "bot-group-room-changed";

const DEAD_TURN_HEAL_THROTTLE: Duration = Duration::from_secs(15);
const DEAD_TURN_MIN_AGE_SECS: i64 = 10;
const MAX_GROUP_ATTACHMENT_BYTES: u64 = 8 * 1024 * 1024;
const MAX_GROUP_ATTACHMENTS_PER_MSG: usize = 8;

static DEAD_TURN_HEAL_LAST_CHECK: LazyLock<Mutex<HashMap<String, Instant>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static ROLLING_SUMMARY_IN_FLIGHT: LazyLock<Mutex<HashSet<String>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BotGroupThreadCreated {
    pub room: BotGroupRoom,
    pub thread: BotGroupThread,
}

pub fn emit_group_changed(app: &AppHandle, group_id: &str) {
    let _ = app.emit(GROUP_ROOM_CHANGED_EVENT, group_id);
    super::emit_changed(app);
}

fn validate_local_group_folders(app: &AppHandle, folders: &[String]) -> Result<(), String> {
    if folders.is_empty() {
        return Ok(());
    }
    let data_root = app
        .path()
        .app_data_dir()
        .map_err(|e| format!("无法定位应用数据目录: {e}"))?;
    for raw in folders {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        kivio_remote::remote_web::policy::validate_group_folder_path(
            Path::new(trimmed),
            &data_root,
        )
        .map_err(|err| {
            err.detail
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(|| err.detail.to_string())
        })?;
    }
    Ok(())
}

fn folders_to_additional_directories(folders: &[String]) -> Vec<crate::chat::AdditionalDirectory> {
    folders
        .iter()
        .map(|path| crate::chat::AdditionalDirectory {
            path: path.clone(),
            name: None,
        })
        .collect()
}

async fn sync_seat_additional_directories(
    app: &AppHandle,
    conv_id: &str,
    folders: &[String],
) -> Result<(), String> {
    if !is_bot_group_seat_conversation_id(conv_id) {
        return Ok(());
    }
    let wanted = folders_to_additional_directories(folders);
    crate::chat::repository::repository(app)
        .mutate_if(app, conv_id, None, move |conv| {
            // Preserve strict bot_id / project_id / set_id mutual exclusion:
            // group folders are synced ONLY to `additional_directories`, NEVER `project_id`.
            debug_assert!(conv.project_id.is_none());
            if conv.additional_directories == wanted {
                return Ok(false);
            }
            conv.additional_directories = wanted;
            Ok(true)
        })
        .await
        .map(|_| ())
        .map_err(crate::chat::repository::repository_error)
}

async fn sync_room_seat_folders(app: &AppHandle, room: &BotGroupRoom) {
    let mut seat_ids: Vec<String> = room
        .members
        .iter()
        .map(|m| m.conversation_id.clone())
        .collect();
    for thread in &room.threads {
        for seat in &thread.members {
            if !seat_ids.contains(&seat.conversation_id) {
                seat_ids.push(seat.conversation_id.clone());
            }
        }
    }
    for cid in seat_ids {
        let _ = sync_seat_additional_directories(app, &cid, &room.folders).await;
    }
}

async fn ensure_seat_conversation(
    app: &AppHandle,
    bot_id: &str,
    conv_id: &str,
    room_title: &str,
    folders: &[String],
) -> Result<(), String> {
    if let Ok(existing) = load_conversation(app, conv_id) {
        let wanted = folders_to_additional_directories(folders);
        let needs_unarchive = existing.archived;
        let needs_folders = existing.additional_directories != wanted;
        if needs_unarchive || needs_folders {
            let _ = crate::chat::repository::repository(app)
                .mutate_if(app, conv_id, None, move |conv| {
                    conv.archived = false;
                    conv.additional_directories = wanted;
                    Ok(true)
                })
                .await;
        }
        return Ok(());
    }
    let bot = super::service(app).store.get_bot(bot_id)?;
    let title = format!("群席位 · {room_title}");
    let (provider_id, model, launch) =
        super::effective_conversation_launch_for_bot(app, &bot, conv_id.to_string(), title)?;
    let state = app.state::<AppState>();
    create_chat_conversation_configured(
        app,
        state.inner(),
        provider_id,
        model,
        None,
        None,
        None,
        None,
        false,
        Some(launch),
    )
    .await
    .map(|_| ())?;
    if !folders.is_empty() {
        let _ = sync_seat_additional_directories(app, conv_id, folders).await;
    }
    Ok(())
}

async fn retire_seat_conversations(app: &AppHandle, conv_ids: &[String]) {
    if conv_ids.is_empty() {
        return;
    }
    let state = app.state::<AppState>();
    let set: HashSet<String> = conv_ids.iter().cloned().collect();
    for cid in &set {
        state.cancel_chat_generation(cid);
    }
    for cid in &set {
        let _ = state
            .external_live_sessions()
            .retire_conversation(cid)
            .await;
        crate::external_agents::session::clear_live_handle(app, cid);
        let _ = state.forget_chat_conversation_runtime(cid).await;
    }
    crate::chat::orchestration::forget_deleted_conversations(app, &set);
    let repo = crate::chat::repository::repository(app);
    for cid in &set {
        let _ = repo
            .mutate_if(app, cid, None, |conv| {
                if conv.archived {
                    return Ok(false);
                }
                conv.archived = true;
                Ok(true)
            })
            .await;
    }
    if let Some(bots) = super::try_service(app) {
        bots.context_cache.evict_conversations(&set);
    }
}

fn strip_pasted_uuid_prefix(raw: &str) -> &str {
    let Some(rest) = raw.strip_prefix("paste-") else {
        return raw;
    };
    // Match `paste-<36-char-uuid>-<name>` (e.g. `paste-550e8400-e29b-41d4-a716-446655440000-foo.png`)
    if rest.len() > 37 && rest.as_bytes()[36] == b'-' {
        let candidate = &rest[..36];
        if Uuid::parse_str(candidate).is_ok() {
            let tail = &rest[37..];
            if !tail.trim().is_empty() {
                return tail;
            }
        }
    }
    // Match `paste-<32-char-hex-uuid>-<name>`
    if rest.len() > 33 && rest.as_bytes()[32] == b'-' {
        let candidate = &rest[..32];
        if Uuid::parse_str(candidate).is_ok() {
            let tail = &rest[33..];
            if !tail.trim().is_empty() {
                return tail;
            }
        }
    }
    raw
}

fn sanitize_attachment_filename(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || matches!(c, '.' | '_' | '-' | ' ') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = cleaned.trim().trim_matches('.');
    if trimmed.is_empty() {
        "file.bin".to_string()
    } else {
        trimmed.chars().take(96).collect()
    }
}

fn guess_attachment_type_and_mime(path: &Path) -> (String, Option<String>) {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "png" => ("image".into(), Some("image/png".into())),
        "jpg" | "jpeg" => ("image".into(), Some("image/jpeg".into())),
        "webp" => ("image".into(), Some("image/webp".into())),
        "gif" => ("image".into(), Some("image/gif".into())),
        "bmp" => ("image".into(), Some("image/bmp".into())),
        "pdf" => ("file".into(), Some("application/pdf".into())),
        "txt" | "log" | "md" => ("file".into(), Some("text/plain".into())),
        "json" => ("file".into(), Some("application/json".into())),
        "csv" => ("file".into(), Some("text/csv".into())),
        "html" | "htm" => ("file".into(), Some("text/html".into())),
        _ => ("file".into(), None),
    }
}

/// Claims uploaded/pasted files into `<appDataDir>/bots/groups/<groupId>/attachments/` so all
/// group members share a durable, sandboxed copy cleaned up when the room is deleted.
fn claim_group_attachments(
    app: &AppHandle,
    group_id: &str,
    raw_paths: Option<&[String]>,
) -> Result<Vec<BotGroupAttachment>, String> {
    let Some(paths) = raw_paths.filter(|p| !p.is_empty()) else {
        return Ok(Vec::new());
    };
    if paths.len() > MAX_GROUP_ATTACHMENTS_PER_MSG {
        return Err(format!(
            "单条群消息最多附带 {MAX_GROUP_ATTACHMENTS_PER_MSG} 个附件"
        ));
    }
    let att_dir = super::service(app)
        .store
        .group_dir(group_id)
        .join("attachments");
    fs::create_dir_all(&att_dir).map_err(|e| format!("创建群附件目录失败: {e}"))?;

    let mut total_bytes = 0u64;
    let mut claimed = Vec::with_capacity(paths.len());
    for raw in paths {
        let src = PathBuf::from(raw.trim());
        let meta =
            fs::metadata(&src).map_err(|e| format!("无法读取附件 `{}`: {e}", src.display()))?;
        if !meta.is_file() {
            return Err(format!("附件路径不是普通文件: {}", src.display()));
        }
        total_bytes = total_bytes.saturating_add(meta.len());
        if total_bytes > MAX_GROUP_ATTACHMENT_BYTES {
            return Err("群消息附件总大小不能超过 8 MiB".into());
        }
        let orig_name = src
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("attachment.bin");
        let display_name = strip_pasted_uuid_prefix(orig_name);
        let safe_name = sanitize_attachment_filename(display_name);
        let id = format!("gatt_{}", Uuid::new_v4().simple());
        let dest =
            crate::utils::strip_windows_verbatim_prefix(att_dir.join(format!("{id}_{safe_name}")));
        fs::copy(&src, &dest).map_err(|e| format!("保存群附件失败: {e}"))?;
        let (kind, mime_type) = guess_attachment_type_and_mime(&dest);
        claimed.push(BotGroupAttachment {
            id,
            name: safe_name,
            path: dest.to_string_lossy().into_owned(),
            r#type: kind,
            mime_type,
            size_bytes: Some(meta.len()),
        });
    }
    Ok(claimed)
}

/// Converts claimed group attachments into `DeliveryInputs` (respecting `DeliveryInputs` 4-file /
/// 2 MiB base64 per-turn ceiling) so member seat turns receive them natively.
fn build_delivery_inputs_for_attachments(attachments: &[BotGroupAttachment]) -> DeliveryInputs {
    if attachments.is_empty() {
        return DeliveryInputs::default();
    }
    let mut uploaded = Vec::new();
    let mut total_b64 = 0usize;
    for att in attachments.iter().take(4) {
        let Ok(bytes) = fs::read(&att.path) else {
            continue;
        };
        let encoded = STANDARD.encode(&bytes);
        if encoded.len() > 700_000 || total_b64 + encoded.len() > 2 * 1024 * 1024 {
            continue;
        }
        let candidate = UploadedFile {
            name: sanitize_attachment_filename(&att.name),
            data_base64: encoded,
        };
        if candidate.validate().is_ok() {
            total_b64 += candidate.data_base64.len();
            uploaded.push(candidate);
        }
    }
    DeliveryInputs {
        attachments: uploaded,
        output_schema: None,
    }
}

pub async fn create_room(
    app: &AppHandle,
    input: BotGroupCreateInput,
) -> Result<BotGroupRoom, String> {
    if let Some(ref folders) = input.folders {
        validate_local_group_folders(app, folders)?;
    }
    let room = super::service(app)
        .store
        .create_group_room(input, |_| mint_group_seat_conversation_id())?;
    for member in &room.members {
        if let Err(err) = ensure_seat_conversation(
            app,
            &member.bot_id,
            &member.conversation_id,
            &room.name,
            &room.folders,
        )
        .await
        {
            let _ = super::service(app).store.delete_group_room(&room.id);
            let created: Vec<String> = room
                .members
                .iter()
                .map(|m| m.conversation_id.clone())
                .collect();
            retire_seat_conversations(app, &created).await;
            return Err(err);
        }
    }
    emit_group_changed(app, &room.id);
    Ok(room)
}

pub async fn update_room(
    app: &AppHandle,
    input: BotGroupUpdateInput,
) -> Result<BotGroupRoom, String> {
    if let Some(ref folders) = input.folders {
        validate_local_group_folders(app, folders)?;
    }
    let folders_changed = input.folders.is_some();
    let (room, created_seats, retired_convs, wake_deliveries) = super::service(app)
        .store
        .update_group_room_with_wakes(input, |_| mint_group_seat_conversation_id())?;
    for (bot_id, conv_id) in &created_seats {
        let _ = ensure_seat_conversation(app, bot_id, conv_id, &room.name, &room.folders).await;
    }
    if folders_changed {
        sync_room_seat_folders(app, &room).await;
    }
    if !retired_convs.is_empty() {
        retire_seat_conversations(app, &retired_convs).await;
    }
    emit_group_changed(app, &room.id);
    if !wake_deliveries.is_empty() {
        let app_clone = app.clone();
        crate::host::async_runtime::spawn(async move {
            dispatch_deliveries(&app_clone, wake_deliveries).await;
        });
    }
    Ok(room)
}

pub fn reorder_rooms(app: &AppHandle, ordered_ids: Vec<String>) -> Result<(), String> {
    super::service(app)
        .store
        .reorder_group_rooms(&ordered_ids)?;
    super::emit_changed(app);
    Ok(())
}

pub async fn archive_room(
    app: &AppHandle,
    group_id: &str,
    archived: bool,
) -> Result<BotGroupRoom, String> {
    let (room, stopped_convs, cancelled_ops) = super::service(app)
        .store
        .archive_group_room(group_id, archived)?;
    if let Some(queue) = app.try_state::<OrchestrationQueue>() {
        for op_id in &cancelled_ops {
            let _ = queue.cancel(BOT_EVENT_OWNER, op_id);
        }
    }
    if let Some(state) = app.try_state::<AppState>() {
        for cid in &stopped_convs {
            state.cancel_chat_generation(cid);
        }
    }
    emit_group_changed(app, group_id);
    Ok(room)
}

pub fn mark_read(
    app: &AppHandle,
    group_id: &str,
    sequence: Option<i64>,
) -> Result<BotGroupRoom, String> {
    let room = super::service(app)
        .store
        .mark_group_room_read(group_id, sequence)?;
    emit_group_changed(app, group_id);
    Ok(room)
}

pub fn read_group_memory(
    app: &AppHandle,
    group_id: &str,
) -> Result<BotGroupMemoryDocument, String> {
    super::service(app)
        .store
        .read_group_memory_document(group_id)
}

pub fn write_group_memory(
    app: &AppHandle,
    group_id: &str,
    content: &str,
    expected_signature: Option<&str>,
) -> Result<BotGroupMemoryDocument, String> {
    let doc = super::service(app).store.write_group_memory_document(
        group_id,
        content,
        expected_signature,
    )?;
    emit_group_changed(app, group_id);
    Ok(doc)
}

pub async fn delete_room(app: &AppHandle, group_id: &str) -> Result<(), String> {
    let group_dir = super::service(app).store.group_dir(group_id);
    let conv_ids = super::service(app).store.delete_group_room(group_id)?;
    retire_seat_conversations(app, &conv_ids).await;
    let _ = fs::remove_dir_all(group_dir);
    emit_group_changed(app, group_id);
    Ok(())
}

pub async fn create_thread(
    app: &AppHandle,
    group_id: &str,
    title: Option<String>,
) -> Result<BotGroupThreadCreated, String> {
    let (room, thread) =
        super::service(app)
            .store
            .create_group_thread(group_id, title.as_deref(), |_| {
                mint_group_seat_conversation_id()
            })?;
    let display = room.display_title(Some(&thread.id));
    for member in &thread.members {
        let _ = ensure_seat_conversation(
            app,
            &member.bot_id,
            &member.conversation_id,
            &display,
            &room.folders,
        )
        .await;
    }
    emit_group_changed(app, &room.id);
    Ok(BotGroupThreadCreated { room, thread })
}

pub async fn fork_thread(
    app: &AppHandle,
    group_id: &str,
    source_message_id: &str,
    title: Option<String>,
) -> Result<BotGroupThreadCreated, String> {
    let (room, thread) = super::service(app).store.fork_group_thread(
        group_id,
        source_message_id,
        title.as_deref(),
        |_| mint_group_seat_conversation_id(),
    )?;
    let display = room.display_title(Some(&thread.id));
    for member in &thread.members {
        let _ = ensure_seat_conversation(
            app,
            &member.bot_id,
            &member.conversation_id,
            &display,
            &room.folders,
        )
        .await;
    }
    emit_group_changed(app, &room.id);
    Ok(BotGroupThreadCreated { room, thread })
}

pub fn rename_thread(
    app: &AppHandle,
    group_id: &str,
    thread_id: &str,
    title: &str,
) -> Result<BotGroupRoom, String> {
    let room = super::service(app)
        .store
        .rename_group_thread(group_id, thread_id, title)?;
    emit_group_changed(app, &room.id);
    Ok(room)
}

pub async fn delete_thread(
    app: &AppHandle,
    group_id: &str,
    thread_id: &str,
) -> Result<BotGroupRoom, String> {
    let (room, conv_ids) = super::service(app)
        .store
        .delete_group_thread(group_id, thread_id)?;
    retire_seat_conversations(app, &conv_ids).await;
    emit_group_changed(app, &room.id);
    Ok(room)
}

/// Reads a transcript page, running 15s-throttled dead-turn self-healing for orphaned turns and
/// computing live `taskWaits` transparency metadata for the composer bar.
pub fn read_room_page(
    app: &AppHandle,
    group_id: &str,
    thread_id: Option<&str>,
    before_sequence: Option<i64>,
    limit: Option<usize>,
) -> Result<BotGroupTranscriptPage, String> {
    if before_sequence.is_none() {
        reconcile_dead_turns_throttled(app, group_id, thread_id, false);
    }
    let bots = super::service(app);
    let mut page = bots
        .store
        .read_group_room_page(group_id, thread_id, before_sequence, limit)?;
    page.task_waits = compute_task_waits(app, group_id, thread_id);
    Ok(page)
}

fn reconcile_dead_turns_throttled(
    app: &AppHandle,
    group_id: &str,
    thread_id: Option<&str>,
    force: bool,
) {
    let key = format!("{group_id}:{}", thread_id.unwrap_or(""));
    let now_instant = Instant::now();
    if !force {
        let mut cache = DEAD_TURN_HEAL_LAST_CHECK.lock().unwrap();
        if cache
            .get(&key)
            .is_some_and(|prev| now_instant.duration_since(*prev) < DEAD_TURN_HEAL_THROTTLE)
        {
            return;
        }
        cache.insert(key, now_instant);
    }
    let Some(bots) = super::try_service(app) else {
        return;
    };
    let Ok(active_turns) = bots.store.active_group_turns_for_room(group_id, thread_id) else {
        return;
    };
    if active_turns.is_empty() {
        return;
    }
    let queue = app.try_state::<OrchestrationQueue>();
    let state = app.try_state::<AppState>();
    let now_ts = super::store::now_secs();
    let mut dead_ops = Vec::new();
    for turn in active_turns {
        if !matches!(
            turn.status,
            BotGroupTurnStatus::Pending | BotGroupTurnStatus::Running
        ) {
            continue;
        }
        if is_remote_member_key(&turn.bot_id) {
            continue;
        }
        // Give newly committed turns a brief grace window before classifying as orphaned.
        if !force && now_ts.saturating_sub(turn.created_at) < DEAD_TURN_MIN_AGE_SECS {
            continue;
        }
        let in_queue = queue.as_ref().is_some_and(|q| {
            q.lookup_request(BOT_EVENT_OWNER, &format!("bot-peer:{}", turn.operation_id))
                .is_some_and(|j| j.status.is_pending())
        });
        let has_live_stream = state
            .as_ref()
            .is_some_and(|s| s.chat_runtime().has_active_reply(&turn.conversation_id));
        if !in_queue && !has_live_stream {
            dead_ops.push(turn.operation_id);
        }
    }
    if dead_ops.is_empty() {
        return;
    }
    if let Ok(wake_deliveries) = bots.store.settle_dead_group_turns(group_id, &dead_ops) {
        emit_group_changed(app, group_id);
        if !wake_deliveries.is_empty() {
            let app_clone = app.clone();
            crate::host::async_runtime::spawn(async move {
                dispatch_deliveries(&app_clone, wake_deliveries).await;
            });
        }
    }
}

fn compute_task_waits(
    app: &AppHandle,
    group_id: &str,
    thread_id: Option<&str>,
) -> Vec<BotGroupTaskWait> {
    let Some(bots) = super::try_service(app) else {
        return Vec::new();
    };
    let Ok(active_turns) = bots.store.active_group_turns_for_room(group_id, thread_id) else {
        return Vec::new();
    };
    let state = app.try_state::<AppState>();
    let mut waits = Vec::new();
    for turn in active_turns {
        if turn.remote_state == Some(BotGroupTurnRemoteState::Sending) {
            let env = turn
                .remote_environment_label
                .as_deref()
                .or(turn.remote_environment_id.as_deref())
                .unwrap_or("远端设备");
            waits.push(BotGroupTaskWait {
                operation_id: turn.operation_id,
                bot_id: turn.bot_id,
                bot_name: turn.bot_name,
                conversation_id: turn.conversation_id,
                reason: "remote_sending".into(),
                detail: Some(format!("正在向远端设备「{env}」投递任务…")),
            });
            continue;
        }
        match turn.status {
            BotGroupTurnStatus::WaitingPaused => {
                waits.push(BotGroupTaskWait {
                    operation_id: turn.operation_id,
                    bot_id: turn.bot_id,
                    bot_name: turn.bot_name,
                    conversation_id: turn.conversation_id,
                    reason: "waiting_paused".into(),
                    detail: Some("该成员处于暂停状态，恢复后自动继续".into()),
                });
            }
            BotGroupTurnStatus::WaitingPeer => {
                let n = turn.waiting_for_operation_ids.len().max(1);
                waits.push(BotGroupTaskWait {
                    operation_id: turn.operation_id,
                    bot_id: turn.bot_id,
                    bot_name: turn.bot_name,
                    conversation_id: turn.conversation_id,
                    reason: "waiting_peer".into(),
                    detail: Some(format!("等待 {n} 项同群子任务完成后汇总")),
                });
            }
            BotGroupTurnStatus::Running => {
                if let Some(ref st) = state {
                    let summary = st
                        .chat_protocol()
                        .conversation_run_summary(&turn.conversation_id);
                    if summary.wait_kind.is_some() {
                        waits.push(BotGroupTaskWait {
                            operation_id: turn.operation_id,
                            bot_id: turn.bot_id,
                            bot_name: turn.bot_name,
                            conversation_id: turn.conversation_id,
                            reason: "waiting_approval".into(),
                            detail: Some("等待你的工具权限确认或回答提问".into()),
                        });
                    }
                }
            }
            BotGroupTurnStatus::Pending => {
                let busy_elsewhere = state
                    .as_ref()
                    .is_some_and(|st| st.chat_runtime().has_active_reply(&turn.conversation_id));
                waits.push(BotGroupTaskWait {
                    operation_id: turn.operation_id,
                    bot_id: turn.bot_id,
                    bot_name: turn.bot_name,
                    conversation_id: turn.conversation_id,
                    reason: if busy_elsewhere {
                        "busy_other_thread".into()
                    } else {
                        "queued".into()
                    },
                    detail: Some(if busy_elsewhere {
                        "席位正在处理前序任务，完成后自动接续".into()
                    } else {
                        "排队等待席位空闲".into()
                    }),
                });
            }
            _ => {}
        }
    }
    waits
}

pub async fn send_owner_post(
    app: &AppHandle,
    input: BotGroupSendInput,
) -> Result<BotGroupMessage, String> {
    let attachments =
        claim_group_attachments(app, &input.group_id, input.attachment_paths.as_deref())?;
    let (msg, deliveries) = super::service(app)
        .store
        .commit_owner_group_post_with_attachments(input, attachments)?;
    emit_group_changed(app, &msg.group_id);
    if !deliveries.is_empty() {
        let app_clone = app.clone();
        crate::host::async_runtime::spawn(async move {
            dispatch_deliveries(&app_clone, deliveries).await;
        });
    }
    Ok(msg)
}

#[allow(clippy::too_many_arguments)]
pub async fn send_from_chat(
    app: &AppHandle,
    group_id: &str,
    thread_id: Option<&str>,
    source_conversation_id: &str,
    source_title: Option<&str>,
    brief: &str,
    recipients: Option<&[String]>,
    note: bool,
    attachment_paths: Option<&[String]>,
) -> Result<BotGroupMessage, String> {
    let attachments = claim_group_attachments(app, group_id, attachment_paths)?;
    let (msg, deliveries) = super::service(app).store.commit_cross_chat_group_send(
        group_id,
        thread_id,
        source_conversation_id,
        source_title,
        brief,
        recipients,
        note,
        attachments,
    )?;
    emit_group_changed(app, &msg.group_id);
    if !deliveries.is_empty() {
        let app_clone = app.clone();
        crate::host::async_runtime::spawn(async move {
            dispatch_deliveries(&app_clone, deliveries).await;
        });
    }
    Ok(msg)
}

#[allow(clippy::too_many_arguments)]
pub async fn send_automated_trigger(
    app: &AppHandle,
    group_id: &str,
    thread_id: Option<&str>,
    triggered_by: &str,
    trigger_id: &str,
    trigger_name: &str,
    prompt_body: &str,
) -> Result<BotGroupMessage, String> {
    let (msg, deliveries) = super::service(app).store.commit_automated_group_trigger(
        group_id,
        thread_id,
        triggered_by,
        trigger_id,
        trigger_name,
        prompt_body,
    )?;
    emit_group_changed(app, &msg.group_id);
    if !deliveries.is_empty() {
        let app_clone = app.clone();
        crate::host::async_runtime::spawn(async move {
            dispatch_deliveries(&app_clone, deliveries).await;
        });
    }
    Ok(msg)
}

/// Removes a failed group turn's `(user[id == operation_id], trailing non-user messages)` from a
/// group seat conversation (`conv_bgs_*`) so raw provider errors (e.g. HTTP 400 `FAILED_PRECONDITION`)
/// never poison subsequent LLM prompts on that seat and in-place retries never collide with
/// `reuse_saved_input`.
async fn prune_failed_seat_turn_messages(app: &AppHandle, conv_id: &str, operation_id: &str) {
    if !is_bot_group_seat_conversation_id(conv_id) || !is_bot_group_operation_id(operation_id) {
        return;
    }
    let op = operation_id.to_string();
    let _ = crate::chat::repository::repository(app)
        .mutate_if(app, conv_id, None, move |conv| {
            let mut changed = false;
            while let Some(pos) = conv.messages.iter().position(|m| m.id == op) {
                let mut end = pos + 1;
                while end < conv.messages.len() && conv.messages[end].role != "user" {
                    end += 1;
                }
                conv.messages.drain(pos..end);
                changed = true;
            }
            Ok(changed)
        })
        .await;
}

pub async fn retry_turn(
    app: &AppHandle,
    group_id: &str,
    operation_id: &str,
) -> Result<BotGroupMessage, String> {
    if let Some(queue) = app.try_state::<OrchestrationQueue>() {
        queue.release_finished_group_attempt(operation_id)?;
    }
    let (msg, delivery) = super::service(app)
        .store
        .retry_group_turn(group_id, operation_id)?;
    prune_failed_seat_turn_messages(app, &delivery.conversation_id, operation_id).await;
    emit_group_changed(app, group_id);
    let app_clone = app.clone();
    crate::host::async_runtime::spawn(async move {
        dispatch_deliveries(&app_clone, vec![delivery]).await;
    });
    Ok(msg)
}

pub async fn reassign_turn(
    app: &AppHandle,
    group_id: &str,
    operation_id: &str,
    new_bot_id: &str,
) -> Result<BotGroupMessage, String> {
    if let Some(queue) = app.try_state::<OrchestrationQueue>() {
        queue.release_finished_group_attempt(operation_id)?;
    }
    let old_conv_id = super::service(app)
        .store
        .group_turn_conversation_id(group_id, operation_id)
        .ok()
        .flatten();
    let (msg, delivery) =
        super::service(app)
            .store
            .reassign_group_turn(group_id, operation_id, new_bot_id)?;
    if let Some(prev_cid) = old_conv_id {
        prune_failed_seat_turn_messages(app, &prev_cid, operation_id).await;
    }
    prune_failed_seat_turn_messages(app, &delivery.conversation_id, operation_id).await;
    emit_group_changed(app, group_id);
    let app_clone = app.clone();
    crate::host::async_runtime::spawn(async move {
        dispatch_deliveries(&app_clone, vec![delivery]).await;
    });
    Ok(msg)
}

pub async fn continue_paused_handoff(
    app: &AppHandle,
    group_id: &str,
    message_id: &str,
) -> Result<(), String> {
    let deliveries = super::service(app)
        .store
        .continue_paused_group_handoff(group_id, message_id)?;
    emit_group_changed(app, group_id);
    if !deliveries.is_empty() {
        let app_clone = app.clone();
        crate::host::async_runtime::spawn(async move {
            dispatch_deliveries(&app_clone, deliveries).await;
        });
    }
    Ok(())
}

pub fn stop_room(
    app: &AppHandle,
    group_id: &str,
    thread_id: Option<&str>,
    bot_id: Option<&str>,
) -> Result<BotGroupRoom, String> {
    let (room, stopped_convs, cancelled_ops, wake_deliveries) = super::service(app)
        .store
        .stop_group_room_with_wakes(group_id, thread_id, bot_id)?;
    if let Some(queue) = app.try_state::<OrchestrationQueue>() {
        for op_id in &cancelled_ops {
            let _ = queue.cancel(BOT_EVENT_OWNER, op_id);
        }
    }
    if let Some(state) = app.try_state::<AppState>() {
        for cid in &stopped_convs {
            state.cancel_chat_generation(cid);
        }
    }
    emit_group_changed(app, group_id);
    if !wake_deliveries.is_empty() {
        let app_clone = app.clone();
        crate::host::async_runtime::spawn(async move {
            dispatch_deliveries(&app_clone, wake_deliveries).await;
        });
    }
    Ok(room)
}

/// Called from `chat::sub_agent::runner` whenever a `conv_sub_*` child session is created under
/// a group seat conversation (`conv_bgs_*`).
pub(crate) fn on_subagent_spawned(
    app: &AppHandle,
    root_conversation_id: &str,
    subagent_conv_id: &str,
) {
    if !is_bot_group_seat_conversation_id(root_conversation_id) {
        return;
    }
    if let Some(bots) = super::try_service(app) {
        if let Ok(Some(group_id)) = bots
            .store
            .record_group_turn_subagent(root_conversation_id, subagent_conv_id)
        {
            let _ = app.emit(GROUP_ROOM_CHANGED_EVENT, group_id);
        }
    }
}

pub async fn dispatch_deliveries(app: &AppHandle, deliveries: Vec<PreparedGroupTurnDelivery>) {
    for d in deliveries {
        if d.waiting_paused {
            continue;
        }
        if d.is_remote {
            let app_clone = app.clone();
            crate::host::async_runtime::spawn(async move {
                dispatch_remote_group_turn(&app_clone, d).await;
            });
            continue;
        }
        let (room_title, room_folders) = super::try_service(app)
            .and_then(|b| b.store.get_group_room(&d.group_id).ok())
            .map(|r| (r.display_title(d.thread_id.as_deref()), r.folders))
            .unwrap_or_else(|| ("群聊".to_string(), Vec::new()));

        if let Err(err) = ensure_seat_conversation(
            app,
            &d.bot_id,
            &d.conversation_id,
            &room_title,
            &room_folders,
        )
        .await
        {
            if let Some(bots) = super::try_service(app) {
                let _ = bots.store.settle_group_turn_and_plan_handoffs_full(
                    &d.operation_id,
                    BotGroupTurnStatus::Failed,
                    None,
                    None,
                    Some(&err),
                    Some("seat_init_failed"),
                );
            }
            emit_group_changed(app, &d.group_id);
            continue;
        }

        if d.is_compact {
            let app_c = app.clone();
            crate::host::async_runtime::spawn(async move {
                if let Some(bots) = super::try_service(&app_c) {
                    let _ = bots.store.mark_group_turn_running(&d.operation_id);
                }
                let _ = app_c.emit(GROUP_ROOM_CHANGED_EVENT, &d.group_id);
                let started = Instant::now();
                let res = crate::chat::commands::context::chat_compress_context_with_instructions(
                    app_c.clone(),
                    app_c.state::<AppState>(),
                    d.conversation_id.clone(),
                    d.compact_instructions.clone(),
                )
                .await;
                let elapsed = started.elapsed().as_millis() as u64;
                if let Some(bots) = super::try_service(&app_c) {
                    match res {
                        Ok(_) => {
                            let _ = bots.store.settle_group_turn_and_plan_handoffs_full(
                                &d.operation_id,
                                BotGroupTurnStatus::Completed,
                                Some("已完成本房间席位会话的上下文摘要压缩。"),
                                Some(elapsed),
                                None,
                                None,
                            );
                        }
                        Err(err) => {
                            let _ = bots.store.settle_group_turn_and_plan_handoffs_full(
                                &d.operation_id,
                                BotGroupTurnStatus::Failed,
                                None,
                                Some(elapsed),
                                Some(&err),
                                Some("compact_failed"),
                            );
                        }
                    }
                }
                emit_group_changed(&app_c, &d.group_id);
            });
            continue;
        }

        // Skip re-enqueue if already queued/running in OrchestrationQueue (startup replay idempotency).
        if app.try_state::<OrchestrationQueue>().is_some_and(|q| {
            q.lookup_request(BOT_EVENT_OWNER, &format!("bot-peer:{}", d.operation_id))
                .is_some_and(|j| j.status.is_pending())
        }) {
            continue;
        }

        let inputs = build_delivery_inputs_for_attachments(&d.attachments);
        if let Err(err) = enqueue_peer_bot_message_with_inputs(
            app,
            Some(&d.bot_id),
            &d.conversation_id,
            &d.prompt,
            &d.operation_id,
            inputs,
        )
        .await
        {
            if let Some(bots) = super::try_service(app) {
                let is_paused = bots
                    .store
                    .get_bot(&d.bot_id)
                    .map(|b| b.paused)
                    .unwrap_or(false);
                if !is_paused {
                    let _ = bots.store.settle_group_turn_and_plan_handoffs_full(
                        &d.operation_id,
                        BotGroupTurnStatus::Failed,
                        None,
                        None,
                        Some(&err),
                        Some("enqueue_failed"),
                    );
                }
            }
            emit_group_changed(app, &d.group_id);
        }
    }
}

/// P4: Dispatches a group turn to a paired remote Bot over `/peer/v1` (`Action::Bot`), updating
/// `sending -> sent / failed / unknown` and merging the remote reply back into the room turn.
async fn dispatch_remote_group_turn(app: &AppHandle, delivery: PreparedGroupTurnDelivery) {
    let Some(bots) = super::try_service(app) else {
        return;
    };
    let Some(env_raw) = delivery.remote_environment_id.as_deref() else {
        let _ = bots.store.settle_group_turn_and_plan_handoffs_full(
            &delivery.operation_id,
            BotGroupTurnStatus::Failed,
            None,
            None,
            Some("缺少远端环境 ID"),
            Some("remote_invalid_env"),
        );
        emit_group_changed(app, &delivery.group_id);
        return;
    };
    let Ok(env_uuid) = env_raw.parse::<Uuid>() else {
        let _ = bots.store.settle_group_turn_and_plan_handoffs_full(
            &delivery.operation_id,
            BotGroupTurnStatus::Failed,
            None,
            None,
            Some("远端环境 ID 格式无效"),
            Some("remote_invalid_env"),
        );
        emit_group_changed(app, &delivery.group_id);
        return;
    };
    let Some(remote_bot_id) = delivery.remote_bot_id.clone() else {
        return;
    };
    let Ok(svc) = ensure_service(app) else {
        let _ = bots.store.update_remote_group_turn_state(
            &delivery.operation_id,
            BotGroupTurnRemoteState::Failed,
            Some("多设备连接服务未就绪"),
        );
        emit_group_changed(app, &delivery.group_id);
        return;
    };

    let _ = bots.store.update_remote_group_turn_state(
        &delivery.operation_id,
        BotGroupTurnRemoteState::Sending,
        None,
    );
    emit_group_changed(app, &delivery.group_id);

    let operation_hex = super::remote::digest(&[&delivery.group_id, &delivery.operation_id]);
    let sender = LinkedSenderThread {
        environment_id: svc.store().environment_id().to_string(),
        thread_id: format!("group:{}", delivery.group_id),
        title: bots
            .store
            .get_group_room(&delivery.group_id)
            .map(|r| r.name)
            .unwrap_or_else(|_| "Bot 群聊".into()),
    };
    let started = Instant::now();
    let send_res = post_persistent_peer_action(
        svc.store(),
        env_uuid,
        &Action::Bot {
            request: super::remote::Request::Send {
                operation: operation_hex.clone(),
                to: remote_bot_id,
                expected_home: None,
                purpose: "question".into(),
                subject: format!("群聊任务 · {}", sender.title),
                body: delivery.prompt.clone(),
                from_bot_id: None,
                from_bot_name: Some(sender.title.clone()),
                from_bot_avatar: None,
                from_bot_color: None,
            },
        },
        Some(PeerAccessLevel::FullAccess),
        Some(&sender),
    )
    .await;

    match send_res {
        Ok(val) => {
            if val["phase"].as_str() == Some("failed") {
                let err = val["detail"]
                    .as_str()
                    .or_else(|| val["error"].as_str())
                    .unwrap_or("远端成员拒绝接收该群任务");
                let _ = bots.store.settle_group_turn_and_plan_handoffs_full(
                    &delivery.operation_id,
                    BotGroupTurnStatus::Failed,
                    None,
                    Some(started.elapsed().as_millis() as u64),
                    Some(err),
                    Some("remote_rejected"),
                );
                emit_group_changed(app, &delivery.group_id);
                return;
            }
            let _ = bots.store.update_remote_group_turn_state(
                &delivery.operation_id,
                BotGroupTurnRemoteState::Sent,
                None,
            );
            emit_group_changed(app, &delivery.group_id);
        }
        Err(err) => {
            let _ = bots.store.settle_group_turn_and_plan_handoffs_full(
                &delivery.operation_id,
                BotGroupTurnStatus::Failed,
                None,
                Some(started.elapsed().as_millis() as u64),
                Some(&format!("远端投递失败：{err}")),
                Some("remote_transport_error"),
            );
            emit_group_changed(app, &delivery.group_id);
            return;
        }
    }

    // Poll remote status with bounded backoff until reply arrives or timeout.
    let mut delay_ms = 1_500u64;
    for _ in 0..40 {
        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
        delay_ms = (delay_ms + 1_000).min(8_000);
        let status_res = post_persistent_peer_action(
            svc.store(),
            env_uuid,
            &Action::Bot {
                request: super::remote::Request::Status {
                    operation: operation_hex.clone(),
                },
            },
            Some(PeerAccessLevel::FullAccess),
            Some(&sender),
        )
        .await;
        if let Ok(val) = status_res {
            let phase = val["phase"].as_str().unwrap_or("");
            if matches!(phase, "completed" | "needs_input") {
                let reply = val["detail"]
                    .as_str()
                    .or_else(|| val["reply"].as_str())
                    .unwrap_or("（远端成员已完成）");
                handle_settled_outcome(
                    app,
                    bots.store.settle_group_turn_and_plan_handoffs_full(
                        &delivery.operation_id,
                        BotGroupTurnStatus::Completed,
                        Some(reply),
                        Some(started.elapsed().as_millis() as u64),
                        None,
                        None,
                    ),
                );
                return;
            }
            if matches!(phase, "failed" | "reply_failed") {
                let err = val["detail"].as_str().unwrap_or("远端成员执行失败");
                handle_settled_outcome(
                    app,
                    bots.store.settle_group_turn_and_plan_handoffs_full(
                        &delivery.operation_id,
                        BotGroupTurnStatus::Failed,
                        None,
                        Some(started.elapsed().as_millis() as u64),
                        Some(err),
                        Some("remote_failed"),
                    ),
                );
                return;
            }
        }
    }

    // Still unknown after polling window -> mark `unknown` without failing permanently.
    let _ = bots.store.update_remote_group_turn_state(
        &delivery.operation_id,
        BotGroupTurnRemoteState::Unknown,
        Some("远端成员暂未回传最终结果，网络恢复后可重试"),
    );
    emit_group_changed(app, &delivery.group_id);
}

fn handle_settled_outcome(
    app: &AppHandle,
    settled: Result<Option<SettledGroupTurnOutcome>, String>,
) {
    match settled {
        Ok(Some(outcome)) => {
            emit_group_changed(app, &outcome.group_id);
            if !outcome.follow_up_deliveries.is_empty() {
                let app_clone = app.clone();
                let deliveries = outcome.follow_up_deliveries;
                crate::host::async_runtime::spawn(async move {
                    dispatch_deliveries(&app_clone, deliveries).await;
                });
            }
            if let Some(ret) = outcome.cross_chat_return {
                let app_clone = app.clone();
                crate::host::async_runtime::spawn(async move {
                    deliver_cross_chat_return(&app_clone, ret).await;
                });
            }
            if outcome.should_trigger_summary {
                let app_clone = app.clone();
                let gid = outcome.group_id;
                crate::host::async_runtime::spawn(async move {
                    trigger_rolling_summary_async(&app_clone, &gid).await;
                });
            }
        }
        Ok(None) => {}
        Err(err) => eprintln!("[bots] settle group turn failed: {err}"),
    }
}

fn deterministic_cross_chat_return_msg_id(root_request_id: &str) -> String {
    let digest =
        Sha256::digest(format!("kivio:group_cross_chat_return:{root_request_id}").as_bytes());
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x50; // version 5
    bytes[8] = (bytes[8] & 0x3f) | 0x80; // RFC 4122 variant
    format!("msg_{}", Uuid::from_bytes(bytes))
}

async fn deliver_cross_chat_return(app: &AppHandle, target: CrossChatReturnTarget) {
    let safe_summary = target
        .summary_text
        .replace("</peer_bot_reply", "</peer_bot\u{2060}_reply");
    let mut return_text = format!(
        "[Bot 群聊协作回执 · 来自「群聊 · {}」]\n\
         群聊已完成你发起的协作请求（root_request_id: `{}`），汇总结论如下：\n\
         <peer_bot_reply from=\"{}\">\n{}\n</peer_bot_reply>",
        target.group_name, target.root_request_id, target.group_name, safe_summary
    );
    // Defensively neutralize any quoted slash command tokens inside group replies so
    // `validate_automation_prompt` never rejects a legitimate cross-chat return.
    if crate::chat::commands::send::validate_automation_prompt(&return_text).is_err() {
        return_text = return_text
            .lines()
            .map(|line| {
                if line.trim_start().starts_with('/') {
                    format!("\u{200b}{line}")
                } else {
                    line.to_string()
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
    }
    // `send_reserved` requires a valid `msg_<uuid>` user_message_id for cross-chat deliveries;
    // derive a deterministic UUID from `root_request_id` so retries remain idempotent.
    let msg_id = deterministic_cross_chat_return_msg_id(&target.root_request_id);
    if let Err(err) = enqueue_peer_bot_message(
        app,
        None,
        &target.source_conversation_id,
        &return_text,
        &msg_id,
    )
    .await
    {
        eprintln!(
            "[bots] cross-chat return to {} failed: {err}",
            target.source_conversation_id
        );
    }
}

/// Background single-flight Rolling Summary updater (never blocks send!).
async fn trigger_rolling_summary_async(app: &AppHandle, group_id: &str) {
    {
        let mut inflight = ROLLING_SUMMARY_IN_FLIGHT.lock().unwrap();
        if !inflight.insert(group_id.to_string()) {
            return;
        }
    }
    struct Guard(String);
    impl Drop for Guard {
        fn drop(&mut self) {
            ROLLING_SUMMARY_IN_FLIGHT.lock().unwrap().remove(&self.0);
        }
    }
    let _guard = Guard(group_id.to_string());

    let Some(bots) = super::try_service(app) else {
        return;
    };
    let Ok((room, msgs)) = bots.store.collect_unsummarized_room_messages(group_id) else {
        return;
    };
    // Keep the newest 8 messages verbatim; summarize everything older than that!
    if msgs.len() <= 10 {
        return;
    }
    let split_idx = msgs.len().saturating_sub(8);
    let to_summarize = &msgs[..split_idx];
    let Some(new_up_to_seq) = to_summarize.last().map(|m| m.sequence) else {
        return;
    };
    if new_up_to_seq <= room.summary_up_to_sequence {
        return;
    }

    let state = app.state::<AppState>();
    let settings = state.settings_read().clone();
    let (provider_id, model) = settings.effective_title_summary_model_for_session(None);
    let Some(provider) = settings
        .get_provider(&provider_id)
        .filter(|p| p.authentication_ready())
        .cloned()
    else {
        return;
    };
    if model.trim().is_empty() {
        return;
    }

    let mut transcript = String::new();
    if let Some(prev) = room
        .summary_text
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    {
        transcript.push_str("[已有摘要]\n");
        transcript.push_str(prev);
        transcript.push_str("\n\n[新增群聊记录]\n");
    }
    for m in to_summarize {
        if !m.text.trim().is_empty() {
            let author = match &m.author {
                BotGroupAuthor::Owner => "主人".to_string(),
                BotGroupAuthor::Bot { name, .. } => format!("@{name}"),
            };
            transcript.push_str(&format!("#{} {}: {}\n", m.sequence, author, m.text.trim()));
        }
        for t in &m.turns {
            if t.status == BotGroupTurnStatus::Completed && !t.quiet {
                if let Some(ref r) = t.reply {
                    let clean =
                        kivio_work::bots::group_mentions::strip_reasoning_and_tool_chatter(r);
                    if !clean.is_empty() {
                        transcript.push_str(&format!(
                            "  -> @{}: {}\n",
                            t.bot_name,
                            kivio_work::bots::group_mentions::truncate_utf8_head(&clean, 1_000)
                        ));
                    }
                }
            }
        }
    }

    let system_prompt = "你是群聊滚动摘要压缩器。请将已有摘要与新增群聊记录合并为简洁、高信息密度的结构化中文摘要（<= 1200 字），\
        重点保留：1) 已达成共识与决策；2) 各成员明确结论与产出路径；3) 尚未闭环的待办事项与阻塞点。\
        严禁编造未出现的事实，忽略寒暄与报错重试噪音。";
    let messages = vec![
        json!({ "role": "system", "content": system_prompt }),
        json!({ "role": "user", "content": transcript }),
    ];
    let (thinking_enabled, thinking_level) =
        crate::chat::model_metadata::lightweight_thinking_for_model(Some(&provider), &model);
    let request = generate_request_from_openai_messages(
        &model,
        messages,
        None,
        GenerateOptions {
            thinking_enabled,
            thinking_level,
            max_tokens: chat_max_output_tokens_on_wire(
                Some(&provider),
                &model,
                settings.chat.max_output_tokens.min(2048),
            ),
            ..GenerateOptions::default()
        },
        "Bot group rolling summary",
        GenerateRequestContext::new(None, None),
    );
    if let Ok(output) = generate_via_stream_collect(state.inner(), &provider, 1, request).await {
        let trimmed = output.text.trim();
        if !trimmed.is_empty() {
            let _ = bots
                .store
                .update_group_room_summary(group_id, trimmed, new_up_to_seq);
            emit_group_changed(app, group_id);
        }
    }
}

/// Called from `send.rs` right when the queued `bgt_op_*` user message is committed to the seat conversation.
pub(crate) fn on_input_saved(app: &AppHandle, operation_id: &str) {
    if !is_bot_group_operation_id(operation_id) {
        return;
    }
    if let Some(bots) = super::try_service(app) {
        if let Ok(Some(group_id)) = bots.store.mark_group_turn_running(operation_id) {
            let _ = app.emit(GROUP_ROOM_CHANGED_EVENT, group_id);
        }
    }
}

/// Inspects a seat conversation's assistant turn corresponding to `operation_id` and resolves
/// `(reply_text, duration_ms, stream_outcome, error_detail)`.
fn inspect_seat_turn_result(
    app: &AppHandle,
    conv_id: &str,
    operation_id: &str,
) -> (Option<String>, Option<u64>, Option<String>, Option<String>) {
    load_conversation(app, conv_id)
        .ok()
        .and_then(|conv| {
            let pos = conv.messages.iter().rposition(|m| m.id == operation_id)?;
            let assistant = conv.messages[pos + 1..]
                .iter()
                .take_while(|m| m.role != "user")
                .filter(|m| m.role == "assistant")
                .last()?;
            let raw_content =
                (!assistant.content.trim().is_empty()).then(|| assistant.content.clone());
            let err_detail = if assistant.stream_outcome.as_deref() == Some("error") {
                raw_content
                    .clone()
                    .or_else(|| Some("模型响应返回错误状态 (stream_outcome=error)".into()))
            } else {
                None
            };
            Some((
                raw_content,
                assistant.run_duration_ms,
                assistant.stream_outcome.clone(),
                err_detail,
            ))
        })
        .unwrap_or((None, None, None, None))
}

/// Called from `OrchestrationQueue` / `bots::peer::notify_queue_settled` when a `bgt_op_*` turn settles.
/// Inspects BOTH `QueueStatus::Failed` AND seat assistant `stream_outcome == Some("error")` so API
/// errors (400/429/etc.) always settle as `BotGroupTurnStatus::Failed` (never `Completed`, never
/// triggering handoffs, never polluting `<quoted_room_history>`).
pub(crate) fn on_queue_settled(app: &AppHandle, operation_id: &str) {
    if !is_bot_group_operation_id(operation_id) {
        return;
    }
    let Some(bots) = super::try_service(app) else {
        return;
    };
    let job = app
        .try_state::<OrchestrationQueue>()
        .and_then(|q| q.lookup_request(BOT_EVENT_OWNER, &format!("bot-peer:{operation_id}")));

    let conv_id = job.as_ref().map(|j| j.thread_id.clone());
    let (conv_reply, conv_duration, conv_outcome, conv_err_detail) = conv_id
        .as_deref()
        .map(|cid| inspect_seat_turn_result(app, cid, operation_id))
        .unwrap_or((None, None, None, None));

    let (status, reply_text, error_text, error_code, duration_ms) = match job.as_ref() {
        Some(j) => {
            let dur = conv_duration.or_else(|| {
                j.started_at
                    .zip(j.finished_at)
                    .map(|(s, f)| (f - s).max(0) as u64)
            });
            // Critical invariant: if seat assistant recorded `stream_outcome == "error"`, ALWAYS
            // settle as `Failed` even if `OrchestrationQueue` reported `Completed`!
            if conv_outcome.as_deref() == Some("error") {
                (
                    BotGroupTurnStatus::Failed,
                    None,
                    j.error
                        .clone()
                        .or(conv_err_detail)
                        .or_else(|| Some("成员模型请求失败".to_string())),
                    Some("stream_error"),
                    dur,
                )
            } else if conv_outcome.as_deref() == Some("cancelled") {
                (BotGroupTurnStatus::Stopped, conv_reply, None, None, dur)
            } else {
                match j.status {
                    QueueStatus::Completed => {
                        let reply = conv_reply.or_else(|| {
                            j.response
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_owned)
                        });
                        (BotGroupTurnStatus::Completed, reply, None, None, dur)
                    }
                    QueueStatus::Cancelled | QueueStatus::Interrupted => {
                        (BotGroupTurnStatus::Stopped, conv_reply, None, None, dur)
                    }
                    QueueStatus::Failed => (
                        BotGroupTurnStatus::Failed,
                        None,
                        Some(
                            j.error
                                .clone()
                                .or(conv_err_detail)
                                .unwrap_or_else(|| "回合执行失败".to_string()),
                        ),
                        Some("queue_failed"),
                        dur,
                    ),
                    _ => return,
                }
            }
        }
        None => (
            BotGroupTurnStatus::Failed,
            None,
            Some("群席位回合未能入队执行".to_string()),
            Some("queue_missing"),
            conv_duration,
        ),
    };

    let settled = bots.store.settle_group_turn_and_plan_handoffs_full(
        operation_id,
        status,
        reply_text.as_deref(),
        duration_ms,
        error_text.as_deref(),
        error_code,
    );
    if status == BotGroupTurnStatus::Failed {
        if let Some(cid) = conv_id {
            let app_clone = app.clone();
            let op_clone = operation_id.to_string();
            crate::host::async_runtime::spawn(async move {
                prune_failed_seat_turn_messages(&app_clone, &cid, &op_clone).await;
            });
        }
    }
    handle_settled_outcome(app, settled);
}

pub(crate) async fn on_bot_unpaused(app: &AppHandle, bot_id: &str) {
    let Some(bots) = super::try_service(app) else {
        return;
    };
    if let Ok(deliveries) = bots.store.claim_paused_group_turns_for_bot(bot_id) {
        if !deliveries.is_empty() {
            let group_ids: HashSet<String> =
                deliveries.iter().map(|d| d.group_id.clone()).collect();
            for gid in &group_ids {
                let _ = app.emit(GROUP_ROOM_CHANGED_EVENT, gid);
            }
            dispatch_deliveries(app, deliveries).await;
        }
    }
}

pub(crate) async fn on_bot_deleted(app: &AppHandle, bot_id: &str) {
    let Some(bots) = super::try_service(app) else {
        return;
    };
    if let Ok(cleanup) = bots.store.remove_bot_from_all_group_rooms(bot_id) {
        if !cleanup.retired_conversations.is_empty() {
            retire_seat_conversations(app, &cleanup.retired_conversations).await;
        }
        for dissolved_id in &cleanup.dissolved_group_ids {
            let _ = fs::remove_dir_all(bots.store.group_dir(dissolved_id));
        }
        for gid in &cleanup.affected_group_ids {
            emit_group_changed(app, gid);
        }
    }
}

pub(crate) async fn resume_pending_on_startup(app: &AppHandle) {
    let Some(bots) = super::try_service(app) else {
        return;
    };
    if let Ok(pending) = bots.store.pending_group_turn_deliveries() {
        if !pending.is_empty() {
            dispatch_deliveries(app, pending).await;
        }
    }
}

pub(super) async fn in_group_peer_send(
    app: &AppHandle,
    caller_conversation_id: &str,
    args: &super::tools::BotSendCallArgs,
) -> Result<Value, String> {
    let to = args.to.as_deref().ok_or("send 需要传入目标队友 to")?;
    let purpose = match args.purpose.as_deref() {
        Some("question") => "question",
        Some("handoff") => "handoff",
        _ => return Err("群内协作 send 请指定 purpose 为 question 或 handoff".into()),
    };
    let subject = args
        .subject
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or("send 需要传入简要主题 subject")?;
    let body = args
        .body
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or("send 需要传入正文 body")?;
    let forbid_outside = args.new_topic == Some(true)
        || args
            .conversation_id
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
        || args.item_number.is_some();

    let (receipt, delivery) = super::service(app).store.commit_in_group_peer_send(
        caller_conversation_id,
        to,
        purpose,
        subject,
        body,
        forbid_outside,
        args.operation_key.as_deref(),
    )?;
    if let Some(gid) = receipt["groupId"].as_str() {
        emit_group_changed(app, gid);
    }
    if let Some(d) = delivery {
        let app_clone = app.clone();
        crate::host::async_runtime::spawn(async move {
            dispatch_deliveries(&app_clone, vec![d]).await;
        });
    }
    Ok(receipt)
}

pub(super) async fn in_group_peer_assign(
    app: &AppHandle,
    caller_conversation_id: &str,
    args: &super::tools::BotSendCallArgs,
) -> Result<Value, String> {
    let to = args.to.as_deref().ok_or("assign 需要传入目标队友 to")?;
    let body = args
        .body
        .as_deref()
        .or(args.task.as_deref())
        .or(args.brief.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or("assign 需要传入子任务说明 body（或 task）")?;
    let subject = args
        .subject
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| super::tools::derive_task_subject(body, to));

    let (receipt, delivery) = super::service(app).store.commit_in_group_peer_assign(
        caller_conversation_id,
        to,
        &subject,
        body,
        args.operation_key.as_deref(),
    )?;
    if let Some(gid) = receipt["groupId"].as_str() {
        emit_group_changed(app, gid);
    }
    if let Some(d) = delivery {
        let app_clone = app.clone();
        crate::host::async_runtime::spawn(async move {
            dispatch_deliveries(&app_clone, vec![d]).await;
        });
    }
    Ok(receipt)
}

pub(super) async fn in_group_peer_transfer(
    app: &AppHandle,
    caller_conversation_id: &str,
    args: &super::tools::BotSendCallArgs,
) -> Result<Value, String> {
    let to = args.to.as_deref().ok_or("transfer 需要传入目标队友 to")?;
    let body = args
        .body
        .as_deref()
        .or(args.task.as_deref())
        .or(args.brief.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or("transfer 需要传入移交说明 body")?;
    let subject = args
        .subject
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| super::tools::derive_task_subject(body, to));

    let (receipt, delivery) = super::service(app).store.commit_in_group_peer_transfer(
        caller_conversation_id,
        to,
        &subject,
        body,
        args.operation_key.as_deref(),
    )?;
    if let Some(gid) = receipt["groupId"].as_str() {
        emit_group_changed(app, gid);
    }
    if let Some(d) = delivery {
        let app_clone = app.clone();
        crate::host::async_runtime::spawn(async move {
            dispatch_deliveries(&app_clone, vec![d]).await;
        });
    }
    Ok(receipt)
}

pub(super) fn in_group_remember(
    app: &AppHandle,
    caller_conversation_id: &str,
    args: &super::tools::BotSendCallArgs,
) -> Result<Value, String> {
    let binding = super::service(app)
        .store
        .find_group_seat_by_conversation(caller_conversation_id)?
        .ok_or_else(|| "action=remember 仅支持在 Bot 群聊席位内调用".to_string())?;
    if !binding.room.isolated_memory {
        return Err("当前群聊未开启群独立记忆隔离，无法写入 GROUP_MEMORY.md".into());
    }
    let fact = args
        .fact
        .as_deref()
        .or(args.body.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or("remember 需要传入要记录的事实 fact（或 body）")?;
    let speaker = super::service(app)
        .store
        .get_bot(&binding.seat.bot_id)
        .map(|b| b.name)
        .unwrap_or_else(|_| "群成员".into());
    let doc =
        super::service(app)
            .store
            .append_group_memory_fact(&binding.room.id, &speaker, fact)?;
    emit_group_changed(app, &binding.room.id);
    Ok(json!({
        "status": "saved",
        "groupId": binding.room.id,
        "lineCount": doc.line_count,
        "signature": doc.signature,
    }))
}

pub(super) fn cross_chat_list_groups(app: &AppHandle) -> Result<Value, String> {
    let bots = super::service(app);
    let all_bots = bots.store.list_bots();
    let rooms = bots.store.list_group_rooms()?;
    let entries: Vec<Value> = rooms
        .into_iter()
        .filter(|r| !r.archived)
        .map(|r| {
            let members: Vec<Value> = r
                .members
                .iter()
                .filter_map(|seat| {
                    all_bots.iter().find(|b| b.id == seat.bot_id).map(|b| {
                        json!({
                            "id": b.id,
                            "name": b.name,
                            "soulSummary": bots.store.read_soul_summary_cached(b),
                            "paused": b.paused,
                        })
                    })
                })
                .collect();
            json!({
                "groupId": r.id,
                "name": r.name,
                "instructions": r.instructions,
                "replyMode": r.reply_mode,
                "folders": r.folders,
                "isolatedMemory": r.isolated_memory,
                "members": members,
                "remoteMembers": r.remote_members,
                "threads": r.threads.iter().map(|t| json!({
                    "id": t.id,
                    "title": t.title,
                })).collect::<Vec<_>>(),
            })
        })
        .collect();
    Ok(json!({ "groups": entries }))
}

pub(super) async fn cross_chat_send_to_group(
    app: &AppHandle,
    caller_conversation_id: &str,
    caller_title: Option<&str>,
    args: &super::tools::BotSendCallArgs,
) -> Result<Value, String> {
    let group_id = args
        .group_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or("send_to_group 需要传入目标 group_id（请先调用 list_groups 查询）")?;
    let brief = args
        .brief
        .as_deref()
        .or(args.body.as_deref())
        .or(args.task.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or("send_to_group 需要传入 brief（或 body）")?;
    let note = args.note.unwrap_or(false);
    let msg = send_from_chat(
        app,
        group_id,
        args.thread_id.as_deref(),
        caller_conversation_id,
        caller_title,
        brief,
        args.recipients.as_deref(),
        note,
        args.attachments.as_deref(),
    )
    .await?;
    Ok(json!({
        "status": if note { "noted" } else { "dispatched" },
        "groupId": msg.group_id,
        "threadId": msg.thread_id,
        "messageId": msg.id,
        "turnCount": msg.turns.len(),
        "note": note,
        "next": if note {
            "简报已写入群时间线（静默模式，未唤醒成员）。"
        } else {
            "任务已派发至目标群聊，群内根任务结算后会自动将结果回传至本对话。"
        }
    }))
}

pub(super) async fn in_group_peer_reply(
    app: &AppHandle,
    caller_conversation_id: &str,
    args: &super::tools::BotSendCallArgs,
) -> Result<Value, String> {
    let reply_to = args
        .reply_to
        .as_deref()
        .or(args.request_id.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or("reply 需要传入 reply_to（同群请求消息 ID）")?;
    let body = args
        .body
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or("reply 需要传入答复正文 body")?;

    let reply_kind = args
        .kind
        .as_deref()
        .or(args.reply_kind.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let (receipt, delivery) = super::service(app).store.commit_in_group_peer_reply(
        caller_conversation_id,
        reply_to,
        body,
        reply_kind,
        args.operation_key.as_deref(),
    )?;
    if let Some(gid) = receipt["groupId"].as_str() {
        emit_group_changed(app, gid);
    }
    if let Some(d) = delivery {
        let app_clone = app.clone();
        crate::host::async_runtime::spawn(async move {
            dispatch_deliveries(&app_clone, vec![d]).await;
        });
    }
    Ok(receipt)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bots::tools::{execute_bot_tool, BOT_GROUP_HISTORY_TOOL, BOT_SEND_TOOL};
    use crate::bots::types::{BotCreateInput, BotUpdateInput};
    use crate::bots::Bots;
    use crate::chat::repository::{repository, ConversationRepository};
    use crate::chat::storage::{ConversationLibraryQuery, ConversationSearchScope};
    use crate::chat::types::ChatMessage;
    use serde_json::json;

    #[tokio::test]
    async fn group_room_host_runtime_isolates_seats_routes_bot_send_and_handles_paused_handoffs() {
        crate::host_wiring::install_all_hosts();
        let dir = tempfile::tempdir().unwrap();
        let app = crate::host::AppHandle::new(dir.path().join("app"));
        app.manage(crate::state::test_app_state());
        app.manage(ConversationRepository::default());
        app.manage(Bots::load(dir.path().join("bots")).unwrap());

        let (bot_a, home_a) = crate::bots::create_bot_and_home_chat_with_kickoff(
            &app,
            BotCreateInput {
                name: "架构师".into(),
                include_schedules: Some(false),
                ..Default::default()
            },
            false,
        )
        .await
        .unwrap();
        let (bot_b, _home_b) = crate::bots::create_bot_and_home_chat_with_kickoff(
            &app,
            BotCreateInput {
                name: "审查员".into(),
                include_schedules: Some(false),
                ..Default::default()
            },
            false,
        )
        .await
        .unwrap();
        let (bot_c, _home_c) = crate::bots::create_bot_and_home_chat_with_kickoff(
            &app,
            BotCreateInput {
                name: "测试员".into(),
                include_schedules: Some(false),
                ..Default::default()
            },
            false,
        )
        .await
        .unwrap();

        // 1. Create a real group room and verify real seat conversations exist on disk
        let room = create_room(
            &app,
            BotGroupCreateInput {
                name: "核心研发群".into(),
                bot_ids: vec![
                    bot_a.bot.id.clone(),
                    bot_b.bot.id.clone(),
                    bot_c.bot.id.clone(),
                ],
                reply_mode: Some(BotGroupReplyMode::All),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(room.members.len(), 3);
        let seat_a_id = room.members[0].conversation_id.clone();
        let seat_b_id = room.members[1].conversation_id.clone();
        let seat_c_id = room.members[2].conversation_id.clone();
        assert!(is_bot_group_seat_conversation_id(&seat_a_id));

        let seat_a_conv = load_conversation(&app, &seat_a_id).unwrap();
        assert_eq!(seat_a_conv.bot_id.as_deref(), Some(bot_a.bot.id.as_str()));
        assert!(!seat_a_conv.archived);

        // 2. Active seat conversation cannot be deleted/archived directly
        let guard_err =
            crate::bots::ensure_not_bot_home_conversation(&app, &seat_a_conv, "删除").unwrap_err();
        assert!(guard_err.contains("核心研发群"));

        // 3. Seat conversations MUST NOT leak into repository.list, search, query_library, single-Bot topics, or inbox visible_titles
        let listed = repository(&app)
            .list(&app, 0, 100, None, None, None)
            .await
            .unwrap();
        assert!(listed.iter().any(|c| c.id == home_a.id));
        assert!(!listed
            .iter()
            .any(|c| is_bot_group_seat_conversation_id(&c.id)));

        let searched = repository(&app)
            .search(
                &app,
                "main",
                "群席位",
                50,
                ConversationSearchScope::default(),
            )
            .await
            .unwrap();
        assert!(!searched
            .iter()
            .any(|h| is_bot_group_seat_conversation_id(&h.item.id)));

        let library = repository(&app)
            .query_library(
                &app,
                ConversationLibraryQuery {
                    limit: 50,
                    shelf: "all".into(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert!(!library
            .items
            .iter()
            .any(|h| is_bot_group_seat_conversation_id(&h.item.id)));

        let topics_a = crate::bots::routing::list_topics(&app, &bot_a.bot)
            .await
            .unwrap();
        assert_eq!(topics_a.len(), 1);
        assert_eq!(topics_a[0].id, home_a.id);

        let check_ids: HashSet<String> =
            [home_a.id.clone(), seat_a_id.clone()].into_iter().collect();
        let inbox_titles = crate::chat::inbox::visible_titles(&app, &check_ids).unwrap();
        assert!(inbox_titles.contains_key(&home_a.id));
        assert!(!inbox_titles.contains_key(&seat_a_id));

        // 4. Native `bot_send` tool inside a group seat routes within the room & forbids `create`
        let list_res = execute_bot_tool(
            &app,
            &seat_a_id,
            BOT_SEND_TOOL,
            &json!({ "action": "list" }),
        )
        .await
        .unwrap();
        assert_eq!(list_res["currentGroup"]["id"], room.id);
        assert!(list_res["bots"]
            .as_array()
            .unwrap()
            .iter()
            .all(|entry| entry["inCurrentGroup"] == true));

        let create_err = execute_bot_tool(
            &app,
            &seat_a_id,
            BOT_SEND_TOOL,
            &json!({ "action": "create", "name": "临时助手" }),
        )
        .await
        .unwrap_err();
        assert!(create_err.contains("群聊席位会话内不支持直接创建新 Bot"));

        // Commit an owner post first so seat_a has an active turn context
        let (owner_msg, owner_deliveries) = crate::bots::service(&app)
            .store
            .commit_owner_group_post(BotGroupSendInput {
                group_id: room.id.clone(),
                thread_id: None,
                revision: room.revision,
                message_id: "bgm_host_test_1".into(),
                text: "@架构师 评估方案并向审查员确认".into(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(owner_deliveries.len(), 1);
        let op_a = owner_deliveries[0].operation_id.clone();

        // `bot_send(action="send")` inside seat_a creates a `PeerAsk` to seat_b
        let send_receipt = execute_bot_tool(
            &app,
            &seat_a_id,
            BOT_SEND_TOOL,
            &json!({
                "action": "send",
                "to": "审查员",
                "purpose": "question",
                "subject": "索引设计",
                "body": "复合索引顺序是否合理？"
            }),
        )
        .await
        .unwrap();
        let peer_ask_id = send_receipt["messageId"].as_str().unwrap().to_string();
        assert!(peer_ask_id.starts_with("gpeer_"));

        // `bot_send(action="reply")` inside seat_b attaches `peerAnswer` and wakes seat_a
        let reply_receipt = execute_bot_tool(
            &app,
            &seat_b_id,
            BOT_SEND_TOOL,
            &json!({
                "action": "reply",
                "reply_to": peer_ask_id,
                "body": "复合索引 (group_id, thread_id, sequence) 完全合理。"
            }),
        )
        .await
        .unwrap();
        assert!(reply_receipt["messageId"]
            .as_str()
            .unwrap()
            .starts_with("greply_"));

        // 5. Pause `测试员`, settle `架构师` turn mentioning BOTH `@审查员` (already mailed via bot_send!) and `@测试员` (paused)
        crate::bots::update_bot_and_sync(
            &app,
            &bot_c.bot.id,
            BotUpdateInput {
                paused: Some(true),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        let (_, handoffs) = crate::bots::service(&app)
            .store
            .settle_group_turn_and_plan_handoffs(
                &op_a,
                BotGroupTurnStatus::Completed,
                Some("已汇总 @审查员 的意见，接下来请 @测试员 补齐回归用例。"),
                Some(850),
                None,
            )
            .unwrap()
            .unwrap();
        assert_eq!(handoffs.len(), 1);
        assert_eq!(handoffs[0].bot_id, bot_c.bot.id);
        assert!(handoffs[0].waiting_paused);

        let claimed = crate::bots::service(&app)
            .store
            .claim_paused_group_turns_for_bot(&bot_c.bot.id)
            .unwrap();
        assert_eq!(claimed.len(), 1);
        assert_eq!(claimed[0].bot_id, bot_c.bot.id);
        assert!(!claimed[0].waiting_paused);

        // 6. Create a sub-thread and verify independent seat conversations; then remove `测试员` and verify seat retirement
        let sub = create_thread(&app, &room.id, Some("压测子话题".into()))
            .await
            .unwrap();
        assert_eq!(sub.thread.members.len(), 3);
        let sub_seat_c = sub.thread.members[2].conversation_id.clone();
        assert_ne!(sub_seat_c, seat_c_id);
        assert!(!load_conversation(&app, &sub_seat_c).unwrap().archived);

        let updated_room = update_room(
            &app,
            BotGroupUpdateInput {
                group_id: room.id.clone(),
                revision: sub.room.revision,
                bot_ids: Some(vec![bot_a.bot.id.clone(), bot_b.bot.id.clone()]),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(updated_room.members.len(), 2);
        assert!(load_conversation(&app, &seat_c_id).unwrap().archived);
        assert!(load_conversation(&app, &sub_seat_c).unwrap().archived);
        assert!(crate::bots::ensure_not_bot_home_conversation(
            &app,
            &load_conversation(&app, &seat_c_id).unwrap(),
            "删除"
        )
        .is_ok());

        let page = crate::bots::service(&app)
            .store
            .read_group_room_page(&room.id, None, None, Some(20))
            .unwrap();
        assert!(page.messages.iter().any(|m| m.id == owner_msg.id));
    }

    #[tokio::test]
    async fn folders_sync_only_to_seat_additional_directories_and_never_leak_to_home_chat() {
        crate::host_wiring::install_all_hosts();
        let dir = tempfile::tempdir().unwrap();
        let app_dir = dir.path().join("app");
        let work_folder = dir.path().join("project_repo");
        fs::create_dir_all(&work_folder).unwrap();
        let folder_str = work_folder.to_string_lossy().into_owned();

        let app = crate::host::AppHandle::new(app_dir.clone());
        app.manage(crate::state::test_app_state());
        app.manage(ConversationRepository::default());
        app.manage(Bots::load(dir.path().join("bots")).unwrap());

        let (bot_a, home_a) = crate::bots::create_bot_and_home_chat_with_kickoff(
            &app,
            BotCreateInput {
                name: "工程师".into(),
                include_schedules: Some(false),
                ..Default::default()
            },
            false,
        )
        .await
        .unwrap();
        let (bot_b, home_b) = crate::bots::create_bot_and_home_chat_with_kickoff(
            &app,
            BotCreateInput {
                name: "评审官".into(),
                include_schedules: Some(false),
                ..Default::default()
            },
            false,
        )
        .await
        .unwrap();

        // Reject app_data_dir as group folder
        let bad_app_data = create_room(
            &app,
            BotGroupCreateInput {
                name: "非法目录群".into(),
                bot_ids: vec![bot_a.bot.id.clone(), bot_b.bot.id.clone()],
                folders: Some(vec![app_dir.to_string_lossy().into_owned()]),
                ..Default::default()
            },
        )
        .await;
        assert!(bad_app_data.is_err());

        let room = create_room(
            &app,
            BotGroupCreateInput {
                name: "代码协作群".into(),
                bot_ids: vec![bot_a.bot.id.clone(), bot_b.bot.id.clone()],
                folders: Some(vec![folder_str.clone()]),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        // Seat conversations MUST get `folders` in `additional_directories` and NEVER `project_id`
        for seat in &room.members {
            let conv = load_conversation(&app, &seat.conversation_id).unwrap();
            assert_eq!(conv.bot_id.as_deref(), Some(seat.bot_id.as_str()));
            assert!(conv.project_id.is_none());
            let dir_paths: Vec<&str> = conv
                .additional_directories
                .iter()
                .map(|d| d.path.as_str())
                .collect();
            assert_eq!(dir_paths, vec![folder_str.as_str()]);
        }

        // Bot personal Home Chats MUST NEVER receive group folders
        assert!(load_conversation(&app, &home_a.id)
            .unwrap()
            .additional_directories
            .is_empty());
        assert!(load_conversation(&app, &home_b.id)
            .unwrap()
            .additional_directories
            .is_empty());
    }

    #[tokio::test]
    async fn stream_error_settles_failed_retry_reassign_dead_turn_heal_waiting_peer_history_and_cross_chat(
    ) {
        crate::host_wiring::install_all_hosts();
        let dir = tempfile::tempdir().unwrap();
        let app = crate::host::AppHandle::new(dir.path().join("app"));
        app.manage(crate::state::test_app_state());
        app.manage(ConversationRepository::default());
        app.manage(Bots::load(dir.path().join("bots")).unwrap());

        let (bot_a, home_a) = crate::bots::create_bot_and_home_chat_with_kickoff(
            &app,
            BotCreateInput {
                name: "主理人".into(),
                purpose: Some("统筹架构与收口".into()),
                include_schedules: Some(false),
                ..Default::default()
            },
            false,
        )
        .await
        .unwrap();
        let (bot_b, _home_b) = crate::bots::create_bot_and_home_chat_with_kickoff(
            &app,
            BotCreateInput {
                name: "安全专家".into(),
                purpose: Some("审查权限与安全边界".into()),
                include_schedules: Some(false),
                ..Default::default()
            },
            false,
        )
        .await
        .unwrap();
        let (bot_c, _home_c) = crate::bots::create_bot_and_home_chat_with_kickoff(
            &app,
            BotCreateInput {
                name: "性能专家".into(),
                purpose: Some("压测与延迟优化".into()),
                include_schedules: Some(false),
                ..Default::default()
            },
            false,
        )
        .await
        .unwrap();

        let room = create_room(
            &app,
            BotGroupCreateInput {
                name: "架构评审室".into(),
                bot_ids: vec![
                    bot_a.bot.id.clone(),
                    bot_b.bot.id.clone(),
                    bot_c.bot.id.clone(),
                ],
                reply_mode: Some(BotGroupReplyMode::Bot {
                    bot_id: bot_a.bot.id.clone(),
                }),
                instructions: Some("每次评审先由主理人拆解，再由专家并行审查".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let seat_a = room.members[0].conversation_id.clone();
        let seat_b = room.members[1].conversation_id.clone();

        // 1. Bare `@Member` with no body MUST be rejected (except `/compact`)
        let bare_err = super::super::service(&app)
            .store
            .commit_owner_group_post(BotGroupSendInput {
                group_id: room.id.clone(),
                revision: room.revision,
                message_id: "bgm_bare".into(),
                text: "@主理人".into(),
                ..Default::default()
            })
            .unwrap_err();
        assert!(bare_err.contains("正文"));

        // 2. Parallel fanout (`@安全专家 @性能专家`) isolates sibling answers on same `root_request_id`
        let (par_msg, par_delivs) = super::super::service(&app)
            .store
            .commit_owner_group_post(BotGroupSendInput {
                group_id: room.id.clone(),
                revision: room.revision,
                message_id: "bgm_par_1".into(),
                text: "@安全专家 @性能专家 分别评估新版鉴权方案".into(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(par_delivs.len(), 2);
        assert!(par_delivs[0].prompt.contains("本轮并行独立作答队友"));
        assert!(par_delivs[0].prompt.contains("<group_facts>"));
        assert!(par_delivs[0].prompt.contains("<current_assignment>"));

        // Simulate `stream_outcome == "error"` on seat_b (API 400 error mentioning `@性能专家` inside error text!)
        let op_b = par_delivs[0].operation_id.clone();
        repository(&app)
            .mutate_if(&app, &seat_b, None, |conv| {
                let user_msg: ChatMessage = serde_json::from_value(json!({
                    "id": op_b,
                    "role": "user",
                    "content": "prompt",
                    "timestamp": 100
                }))
                .unwrap();
                let err_msg: ChatMessage = serde_json::from_value(json!({
                    "id": "asst_err_1",
                    "role": "assistant",
                    "content": "API 400 FAILED_PRECONDITION: @性能专家 region blocked",
                    "stream_outcome": "error",
                    "timestamp": 101
                }))
                .unwrap();
                conv.messages.push(user_msg);
                conv.messages.push(err_msg);
                Ok(true)
            })
            .await
            .unwrap();
        let (_, _, outcome, err_detail) = inspect_seat_turn_result(&app, &seat_b, &op_b);
        assert_eq!(outcome.as_deref(), Some("error"));
        assert!(err_detail.unwrap().contains("FAILED_PRECONDITION"));

        // Settle `op_b` as Failed -> MUST NOT trigger handoff to `@性能专家`, MUST NOT appear in quoted history!
        let settled_err = super::super::service(&app)
            .store
            .settle_group_turn_and_plan_handoffs_full(
                &op_b,
                BotGroupTurnStatus::Failed,
                Some("API 400 @性能专家"),
                Some(320),
                Some("API 400 FAILED_PRECONDITION"),
                Some("stream_error"),
            )
            .unwrap()
            .unwrap();
        assert!(settled_err.follow_up_deliveries.is_empty());

        // Retry `op_b` in-place
        let (retried_msg, retry_deliv) = super::super::service(&app)
            .store
            .retry_group_turn(&room.id, &op_b)
            .unwrap();
        let retried_turn = retried_msg
            .turns
            .iter()
            .find(|t| t.operation_id == op_b)
            .unwrap();
        assert_eq!(retried_turn.status, BotGroupTurnStatus::Pending);
        assert_eq!(retried_turn.retry_count, 1);
        assert_eq!(retry_deliv.operation_id, op_b);

        // Fail again and Reassign `op_b` from `安全专家` -> `主理人`
        let _ = super::super::service(&app)
            .store
            .settle_group_turn_and_plan_handoffs_full(
                &op_b,
                BotGroupTurnStatus::Failed,
                None,
                None,
                Some("quota exhausted"),
                Some("quota"),
            )
            .unwrap();
        let (reassigned_msg, reassign_deliv) = super::super::service(&app)
            .store
            .reassign_group_turn(&room.id, &op_b, &bot_a.bot.id)
            .unwrap();
        let reassigned_turn = reassigned_msg
            .turns
            .iter()
            .find(|t| t.operation_id == op_b)
            .unwrap();
        assert_eq!(reassigned_turn.bot_id, bot_a.bot.id);
        assert_eq!(
            reassigned_turn.reassigned_from_bot_id.as_deref(),
            Some(bot_b.bot.id.as_str())
        );
        assert_eq!(reassign_deliv.bot_id, bot_a.bot.id);

        // 3. Dead-turn self-healing reconciles orphaned turns (not in queue & no live stream) -> Failed!
        reconcile_dead_turns_throttled(&app, &room.id, None, true);
        let healed_page = read_room_page(&app, &room.id, None, None, Some(20)).unwrap();
        let healed_par = healed_page
            .messages
            .iter()
            .find(|m| m.id == par_msg.id)
            .unwrap();
        assert!(healed_par
            .turns
            .iter()
            .all(|t| t.status == BotGroupTurnStatus::Failed
                && t.error_code.as_deref() == Some("orphaned_turn")));

        // 4. WaitingPeer via `bot_send(action="assign")`: parent suspends, refuses duplicate root fanout,
        //    and auto-wakes with `PeerAssignSynthesis` when child settles!
        let (_, lead_deliv) = super::super::service(&app)
            .store
            .commit_owner_group_post(BotGroupSendInput {
                group_id: room.id.clone(),
                revision: room.revision,
                message_id: "bgm_lead_1".into(),
                text: "请拆解并审查支付接口改造方案".into(),
                ..Default::default()
            })
            .unwrap();
        let parent_op = lead_deliv[0].operation_id.clone();

        let assign_receipt = execute_bot_tool(
            &app,
            &seat_a,
            BOT_SEND_TOOL,
            &json!({
                "action": "assign",
                "to": "安全专家",
                "subject": "鉴权审查",
                "body": "请核对支付接口的签名校验"
            }),
        )
        .await
        .unwrap();
        assert_eq!(assign_receipt["waitingPeer"], true);
        let child_op = assign_receipt["operationId"].as_str().unwrap().to_string();

        // Duplicate root-task fanout to already-running `安全专家` MUST be refused!
        let dup_err = execute_bot_tool(
            &app,
            &seat_a,
            BOT_SEND_TOOL,
            &json!({
                "action": "assign",
                "to": "安全专家",
                "subject": "重复派发",
                "body": "再查一遍"
            }),
        )
        .await
        .unwrap_err();
        assert!(dup_err.contains("已在处理同一根请求"));

        // Parent's own seat finishing keeps parent in `WaitingPeer` (not prematurely Completed!)
        let parent_settle = super::super::service(&app)
            .store
            .settle_group_turn_and_plan_handoffs_full(
                &parent_op,
                BotGroupTurnStatus::Completed,
                Some("已派发安全专家检查"),
                Some(200),
                None,
                None,
            )
            .unwrap()
            .unwrap();
        assert!(parent_settle.follow_up_deliveries.is_empty());

        // Child settles -> automatically wakes parent with `PeerAssignSynthesis`!
        let child_settle = super::super::service(&app)
            .store
            .settle_group_turn_and_plan_handoffs_full(
                &child_op,
                BotGroupTurnStatus::Completed,
                Some("签名校验存在重放风险，建议加入 nonce。"),
                Some(450),
                None,
                None,
            )
            .unwrap()
            .unwrap();
        assert_eq!(child_settle.follow_up_deliveries.len(), 1);
        assert_eq!(child_settle.follow_up_deliveries[0].bot_id, bot_a.bot.id);
        assert!(child_settle.follow_up_deliveries[0]
            .prompt
            .contains("重放风险"));

        // 5. `bot_group_history` tool + `remember` writing to `GROUP_MEMORY.md`
        let hist = execute_bot_tool(
            &app,
            &seat_a,
            BOT_GROUP_HISTORY_TOOL,
            &json!({ "query": "重放风险", "limit": 10 }),
        )
        .await
        .unwrap();
        assert!(!hist["messages"].as_array().unwrap().is_empty());

        let rem = execute_bot_tool(
            &app,
            &seat_a,
            BOT_SEND_TOOL,
            &json!({ "action": "remember", "fact": "支付接口必须启用 nonce 防重放" }),
        )
        .await
        .unwrap();
        assert_eq!(rem["status"], "saved");
        let gmem = read_group_memory(&app, &room.id).unwrap();
        assert!(gmem.content.contains("nonce 防重放"));

        // 6. Cross-chat `list_groups` & `send_to_group` (from `home_a` single-Bot chat)
        let groups_res = execute_bot_tool(
            &app,
            &home_a.id,
            BOT_SEND_TOOL,
            &json!({ "action": "list_groups" }),
        )
        .await
        .unwrap();
        assert_eq!(groups_res["groups"].as_array().unwrap().len(), 1);

        let note_res = execute_bot_tool(
            &app,
            &home_a.id,
            BOT_SEND_TOOL,
            &json!({
                "action": "send_to_group",
                "group_id": room.id,
                "brief": "发版窗口已延后到周五",
                "note": true
            }),
        )
        .await
        .unwrap();
        assert_eq!(note_res["status"], "noted");
        assert_eq!(note_res["turnCount"], 0);

        let dispatch_res = execute_bot_tool(
            &app,
            &home_a.id,
            BOT_SEND_TOOL,
            &json!({
                "action": "send_to_group",
                "group_id": room.id,
                "brief": "请评估灰度发布风险"
            }),
        )
        .await
        .unwrap();
        assert_eq!(dispatch_res["status"], "dispatched");
        assert_eq!(dispatch_res["turnCount"], 1);
    }

    #[tokio::test]
    async fn round1_host_attachment_cleanup_retry_reassign_queue_release_and_cross_chat_return() {
        crate::host_wiring::install_all_hosts();
        let dir = tempfile::tempdir().unwrap();
        let app = crate::host::AppHandle::new(dir.path().join("app"));
        app.manage(crate::state::test_app_state());
        app.manage(ConversationRepository::default());
        app.manage(OrchestrationQueue::load(&dir.path().join("queue")).unwrap());
        app.manage(Bots::load(dir.path().join("bots")).unwrap());

        // 1. Pasted UUID prefix stripping + non-verbatim claimed attachment path
        assert_eq!(
            strip_pasted_uuid_prefix(
                "paste-550e8400-e29b-41d4-a716-446655440000-architecture-funnel.png"
            ),
            "architecture-funnel.png"
        );
        assert_eq!(
            strip_pasted_uuid_prefix("plain-diagram.png"),
            "plain-diagram.png"
        );

        let (bot_a, home_a) = crate::bots::create_bot_and_home_chat_with_kickoff(
            &app,
            serde_json::from_value(json!({
                "name": "主理人",
                "role": "统筹发布架构评审",
                "includeSchedules": false
            }))
            .unwrap(),
            false,
        )
        .await
        .unwrap();
        assert_eq!(bot_a.soul_summary.as_deref(), Some("统筹发布架构评审"));
        assert!(!bot_a.home_path.starts_with(r"\\?\"));
        assert!(!bot_a.skills_path.starts_with(r"\\?\"));

        let (bot_b, _home_b) = crate::bots::create_bot_and_home_chat_with_kickoff(
            &app,
            BotCreateInput {
                name: "安全官".into(),
                purpose: Some("负责安全审计".into()),
                include_schedules: Some(false),
                ..Default::default()
            },
            false,
        )
        .await
        .unwrap();

        let room = create_room(
            &app,
            BotGroupCreateInput {
                name: "Round1回归群".into(),
                bot_ids: vec![bot_a.bot.id.clone(), bot_b.bot.id.clone()],
                reply_mode: Some(BotGroupReplyMode::Mentions),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        // Claim a pasted PNG whose filename has `paste-<uuid>-`
        let src_png = dir
            .path()
            .join("paste-550e8400-e29b-41d4-a716-446655440000-architecture-funnel.png");
        fs::write(&src_png, b"\x89PNG\r\n\x1a\nfake").unwrap();
        let claimed = claim_group_attachments(
            &app,
            &room.id,
            Some(&[src_png.to_string_lossy().into_owned()]),
        )
        .unwrap();
        assert_eq!(claimed.len(), 1);
        assert_eq!(claimed[0].name, "architecture-funnel.png");
        assert!(!claimed[0].path.starts_with(r"\\?\"));

        // 2. Failed turn seat pruning + OrchestrationQueue `release_finished_group_attempt`
        let seat_a = room.members[0].conversation_id.clone();
        let (_msg, delivs) = crate::bots::service(&app)
            .store
            .commit_owner_group_post(BotGroupSendInput {
                group_id: room.id.clone(),
                revision: room.revision,
                message_id: "r1_prune_msg".into(),
                text: "@主理人 复查配置".into(),
                ..Default::default()
            })
            .unwrap();
        let op_id = delivs[0].operation_id.clone();

        // Put a simulated failed message pair inside seat_a
        repository(&app)
            .mutate_if(&app, &seat_a, None, |conv| {
                let u: ChatMessage = serde_json::from_value(json!({
                    "id": op_id,
                    "role": "user",
                    "content": "prompt",
                    "timestamp": 100
                }))
                .unwrap();
                let a: ChatMessage = serde_json::from_value(json!({
                    "id": "asst_400",
                    "role": "assistant",
                    "content": "API 400 FAILED_PRECONDITION @安全官",
                    "stream_outcome": "error",
                    "timestamp": 101
                }))
                .unwrap();
                conv.messages.push(u);
                conv.messages.push(a);
                Ok(true)
            })
            .await
            .unwrap();
        prune_failed_seat_turn_messages(&app, &seat_a, &op_id).await;
        let seat_after = load_conversation(&app, &seat_a).unwrap();
        assert!(
            seat_after.messages.is_empty(),
            "Failed seat turn messages must be pruned so raw errors never poison retries"
        );

        // `release_finished_group_attempt` must accept `bgt_op_*` and return Ok when not pending
        app.state::<OrchestrationQueue>()
            .release_finished_group_attempt(&op_id)
            .unwrap();

        // 3. Cross-chat return delivery builds a valid `msg_<uuid>` ID & non-retired header for BOTH
        //    an ordinary conversation (`conv_*`) and a Bot conversation (`home_a`)
        let ordinary_conv = create_chat_conversation_configured(
            &app,
            app.state::<AppState>().inner(),
            Some("openai".into()),
            Some("gpt-4o-mini".into()),
            None,
            None,
            None,
            None,
            false,
            None,
        )
        .await
        .unwrap();

        for target_conv_id in [ordinary_conv.id.clone(), home_a.id.clone()] {
            let ret = CrossChatReturnTarget {
                root_request_id: format!("gxchat_{}", Uuid::new_v4().simple()),
                group_id: room.id.clone(),
                group_name: room.name.clone(),
                thread_id: None,
                source_conversation_id: target_conv_id.clone(),
                source_title: Some("来源对话".into()),
                summary_text: "【跨对话联审回执】所有检查项已通过。".into(),
            };
            deliver_cross_chat_return(&app, ret.clone()).await;
            let expected_msg_id = deterministic_cross_chat_return_msg_id(&ret.root_request_id);
            let expected_req = format!("bot-peer:{expected_msg_id}");
            let queued = app
                .state::<OrchestrationQueue>()
                .lookup_request(BOT_EVENT_OWNER, &expected_req)
                .expect("cross-chat return must be enqueued with valid msg_<uuid> request id");
            assert_eq!(queued.thread_id, target_conv_id);
            assert!(queued.id.starts_with("msg_"));
            assert!(Uuid::parse_str(queued.id.strip_prefix("msg_").unwrap()).is_ok());
            assert!(!crate::bots::peer::is_retired_relay_prompt(
                &queued.text,
                true
            ));
            assert!(queued.text.contains("【跨对话联审回执】"));
        }

        // 4. `dock_resolve_cwd` must never leak Windows verbatim `\\?\` prefixes to `chat_skills_list`
        let resolved_draft_cwd = crate::dock::dock_resolve_cwd(app.clone(), None, None)
            .await
            .unwrap();
        assert!(
            !resolved_draft_cwd.starts_with(r"\\?\"),
            "dock_resolve_cwd must strip Windows verbatim prefix: {resolved_draft_cwd}"
        );
        let resolved_conv_cwd =
            crate::dock::dock_resolve_cwd(app.clone(), Some(ordinary_conv.id.clone()), None)
                .await
                .unwrap();
        assert!(
            !resolved_conv_cwd.starts_with(r"\\?\"),
            "dock_resolve_cwd(conv) must strip Windows verbatim prefix: {resolved_conv_cwd}"
        );
    }
}
