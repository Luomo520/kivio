//! Persistent Bot Group Rooms (`bot_group_rooms`, `bot_group_room_messages`, `bot_group_room_turns`)
//! stored in `bots.sqlite`. Owns room/thread membership, optimistic revisions, incremental room
//! history construction, `@Name` handoff planning, 6-hop auto-collaboration safety fuse,
//! in-group `bot_send` routing, and sequence-cutoff stops.

use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;

use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::connector::should_suppress_outbound_reply;
use super::group_mentions::{
    excerpt_around_byte, extract_bot_reply_handoffs, format_remote_member_key,
    is_remote_member_key, parse_remote_member_key, resolve_owner_post_reach_checked,
    truncate_utf8_tail, BotGroupReplyMode, NamedMember, BOT_GROUP_OP_PREFIX, BOT_GROUP_ROOM_PREFIX,
    BOT_GROUP_SEAT_CONV_PREFIX, BOT_GROUP_THREAD_PREFIX, MAX_AUTO_HOPS, MAX_QUOTED_HISTORY_BYTES,
    ROLLING_SUMMARY_TRIGGER_BYTES,
};
use super::group_packet::{
    build_incremental_context_json, format_group_context_packet, GroupContextPacketInput,
    GroupRosterFact, StoppedTaskFact,
};
use super::store::{atomic_write_text, now_secs, BotStore};
use super::types::{Bot, BotAvatar};

fn default_true() -> bool {
    true
}

pub const DEFAULT_GROUP_MEMORY_MD: &str = "# 群共享记忆（GROUP_MEMORY.md）\n\n";
pub const MAX_GROUP_INSTRUCTIONS_CHARS: usize = 4_000;
pub const MAX_GROUP_FOLDERS: usize = 8;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BotGroupRemoteMember {
    /// Stable member identifier: `remote:{environmentId}:{botId}`
    pub member_key: String,
    pub environment_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment_label: Option<String>,
    pub bot_id: String,
    pub bot_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar: Option<BotAvatar>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub soul_summary: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BotGroupAttachment {
    pub id: String,
    pub name: String,
    pub path: String,
    #[serde(rename = "type")]
    pub r#type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BotGroupQuote {
    pub message_id: String,
    pub author_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_id: Option<String>,
    pub excerpt: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BotGroupProvenance {
    /// `"owner"` | `"peer_bot"` | `"schedule"` | `"automation"` | `"cross_chat"` | `"subagent_report"`
    pub triggered_by: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_conversation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule_task_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub automation_id: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub note: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BotGroupTaskWait {
    pub operation_id: String,
    pub bot_id: String,
    pub bot_name: String,
    pub conversation_id: String,
    /// `"busy_other_thread"` | `"waiting_peer"` | `"waiting_paused"` | `"waiting_approval"` | `"queued"` | `"remote_sending"`
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BotGroupMemoryDocument {
    pub content: String,
    pub signature: String,
    pub line_count: usize,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BotGroupTurnRemoteState {
    Sending,
    Sent,
    Failed,
    Unknown,
}

impl BotGroupTurnRemoteState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Sending => "sending",
            Self::Sent => "sent",
            Self::Failed => "failed",
            Self::Unknown => "unknown",
        }
    }

    pub fn from_db(raw: &str) -> Option<Self> {
        match raw {
            "sending" => Some(Self::Sending),
            "sent" => Some(Self::Sent),
            "failed" => Some(Self::Failed),
            "unknown" => Some(Self::Unknown),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BotGroupMemberSeat {
    pub bot_id: String,
    pub conversation_id: String,
    #[serde(default)]
    pub stopped_through_sequence: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BotGroupThread {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_message_id: Option<String>,
    pub created_at: i64,
    pub members: Vec<BotGroupMemberSeat>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub former_conversation_ids: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BotGroupLatest {
    #[serde(default)]
    pub author_name: Option<String>,
    pub text: String,
    pub at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BotGroupRoom {
    pub id: String,
    pub name: String,
    pub revision: i64,
    pub sidebar_order: i64,
    pub reply_mode: BotGroupReplyMode,
    pub members: Vec<BotGroupMemberSeat>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub former_conversation_ids: Vec<String>,
    #[serde(default)]
    pub threads: Vec<BotGroupThread>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest: Option<BotGroupLatest>,
    pub created_at: i64,
    pub updated_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar: Option<BotAvatar>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    #[serde(default)]
    pub folders: Vec<String>,
    #[serde(default = "default_true")]
    pub isolated_memory: bool,
    #[serde(default)]
    pub archived: bool,
    #[serde(default)]
    pub last_read_sequence: i64,
    #[serde(default)]
    pub latest_sequence: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary_text: Option<String>,
    #[serde(default)]
    pub summary_up_to_sequence: i64,
    #[serde(default)]
    pub remote_members: Vec<BotGroupRemoteMember>,
}

impl BotGroupRoom {
    pub fn active_members(&self, thread_id: Option<&str>) -> Result<&[BotGroupMemberSeat], String> {
        match normalize_thread_id(thread_id) {
            None => Ok(&self.members),
            Some(tid) => self
                .threads
                .iter()
                .find(|t| t.id == tid)
                .map(|t| t.members.as_slice())
                .ok_or_else(|| "该群子话题已不存在".to_string()),
        }
    }

    pub fn display_title(&self, thread_id: Option<&str>) -> String {
        match normalize_thread_id(thread_id).and_then(|tid| {
            self.threads
                .iter()
                .find(|t| t.id == tid)
                .and_then(|t| t.title.as_deref())
        }) {
            Some(t) if !t.trim().is_empty() => format!("{} · {}", self.name, t.trim()),
            _ => self.name.clone(),
        }
    }

    pub fn all_conversation_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self
            .members
            .iter()
            .map(|m| m.conversation_id.clone())
            .chain(self.former_conversation_ids.iter().cloned())
            .collect();
        for thread in &self.threads {
            for m in &thread.members {
                if !ids.contains(&m.conversation_id) {
                    ids.push(m.conversation_id.clone());
                }
            }
            for old in &thread.former_conversation_ids {
                if !ids.contains(old) {
                    ids.push(old.clone());
                }
            }
        }
        ids
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum BotGroupAuthor {
    Owner,
    Bot { id: String, name: String },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum BotGroupMessageKind {
    OwnerPost {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        compact_instructions: Option<Option<String>>,
    },
    MentionHandoff {
        from_bot_id: String,
        from_bot_name: String,
        to_bot_id: String,
        to_bot_name: String,
    },
    PeerAsk {
        from_bot_id: String,
        from_bot_name: String,
        to_bot_id: String,
        to_bot_name: String,
        purpose: String,
        subject: String,
    },
    PeerReplyWake {
        from_bot_id: String,
        from_bot_name: String,
        to_bot_id: String,
        to_bot_name: String,
    },
    AutoHopPaused {
        from_bot_id: String,
        from_bot_name: String,
        paused_bot_ids: Vec<String>,
        paused_bot_names: Vec<String>,
        hop_count: u32,
        #[serde(default)]
        resumed: bool,
    },
    CrossChatBrief {
        source_conversation_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source_title: Option<String>,
        #[serde(default)]
        note: bool,
    },
    ScheduledTrigger {
        task_id: String,
        task_name: String,
    },
    AutomationTrigger {
        automation_id: String,
        automation_name: String,
    },
    PeerAssignSynthesis {
        parent_operation_id: String,
        child_operation_ids: Vec<String>,
    },
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BotGroupTurnStatus {
    Pending,
    WaitingPaused,
    WaitingPeer,
    Running,
    Completed,
    Failed,
    Stopped,
    Revoked,
}

impl BotGroupTurnStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::WaitingPaused => "waiting_paused",
            Self::WaitingPeer => "waiting_peer",
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Stopped => "stopped",
            Self::Revoked => "revoked",
        }
    }

    pub fn from_db(s: &str) -> Self {
        match s {
            "waiting_paused" => Self::WaitingPaused,
            "waiting_peer" => Self::WaitingPeer,
            "running" => Self::Running,
            "completed" => Self::Completed,
            "failed" => Self::Failed,
            "stopped" => Self::Stopped,
            "revoked" => Self::Revoked,
            _ => Self::Pending,
        }
    }

    pub fn is_active(self) -> bool {
        matches!(
            self,
            Self::Pending | Self::WaitingPaused | Self::WaitingPeer | Self::Running
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BotGroupTurn {
    pub operation_id: String,
    pub message_id: String,
    pub bot_id: String,
    pub bot_name: String,
    pub avatar: BotAvatar,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    pub conversation_id: String,
    pub status: BotGroupTurnStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_answer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    #[serde(default)]
    pub retry_count: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reassigned_from_bot_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub waiting_for_operation_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subagent_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_state: Option<BotGroupTurnRemoteState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_environment_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_environment_label: Option<String>,
    #[serde(default)]
    pub quiet: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mailed: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handed_off: Option<Vec<String>>,
    pub created_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BotGroupMessage {
    pub sequence: i64,
    pub id: String,
    pub group_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
    pub author: BotGroupAuthor,
    pub kind: BotGroupMessageKind,
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<BotGroupAttachment>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quote: Option<BotGroupQuote>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<BotGroupProvenance>,
    pub root_request_id: String,
    pub root_sequence: i64,
    pub hop: u32,
    pub created_at: i64,
    pub turns: Vec<BotGroupTurn>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BotGroupTranscriptPage {
    pub room: BotGroupRoom,
    pub messages: Vec<BotGroupMessage>,
    pub has_earlier: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub task_waits: Vec<BotGroupTaskWait>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BotGroupCreateInput {
    pub name: String,
    #[serde(default)]
    pub bot_ids: Vec<String>,
    #[serde(default)]
    pub reply_mode: Option<BotGroupReplyMode>,
    #[serde(default)]
    pub instructions: Option<String>,
    #[serde(default)]
    pub avatar: Option<BotAvatar>,
    #[serde(default)]
    pub color: Option<String>,
    #[serde(default)]
    pub folders: Option<Vec<String>>,
    #[serde(default)]
    pub isolated_memory: Option<bool>,
    #[serde(default)]
    pub remote_members: Option<Vec<BotGroupRemoteMember>>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BotGroupUpdateInput {
    pub group_id: String,
    pub revision: i64,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub bot_ids: Option<Vec<String>>,
    #[serde(default)]
    pub reply_mode: Option<BotGroupReplyMode>,
    #[serde(default)]
    pub instructions: Option<String>,
    #[serde(default)]
    pub instructions_set: bool,
    #[serde(default)]
    pub avatar: Option<BotAvatar>,
    #[serde(default)]
    pub avatar_set: bool,
    #[serde(default)]
    pub color: Option<String>,
    #[serde(default)]
    pub color_set: bool,
    #[serde(default)]
    pub folders: Option<Vec<String>>,
    #[serde(default)]
    pub isolated_memory: Option<bool>,
    #[serde(default)]
    pub remote_members: Option<Vec<BotGroupRemoteMember>>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BotGroupSendInput {
    pub group_id: String,
    #[serde(default)]
    pub thread_id: Option<String>,
    pub revision: i64,
    pub message_id: String,
    pub text: String,
    #[serde(default)]
    pub operation_key: Option<String>,
    #[serde(default)]
    pub attachment_paths: Option<Vec<String>>,
    #[serde(default)]
    pub quote: Option<BotGroupQuote>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RemovedBotGroupCleanup {
    pub retired_conversations: Vec<String>,
    pub affected_group_ids: Vec<String>,
    pub dissolved_group_ids: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct PreparedGroupTurnDelivery {
    pub group_id: String,
    pub thread_id: Option<String>,
    pub message_id: String,
    pub operation_id: String,
    pub bot_id: String,
    pub conversation_id: String,
    pub prompt: String,
    pub is_compact: bool,
    pub compact_instructions: Option<String>,
    pub waiting_paused: bool,
    pub attachments: Vec<BotGroupAttachment>,
    pub is_remote: bool,
    pub remote_environment_id: Option<String>,
    pub remote_bot_id: Option<String>,
    pub root_request_id: String,
}

#[derive(Debug, Clone)]
pub struct CrossChatReturnTarget {
    pub root_request_id: String,
    pub group_id: String,
    pub group_name: String,
    pub thread_id: Option<String>,
    pub source_conversation_id: String,
    pub source_title: Option<String>,
    pub summary_text: String,
}

#[derive(Debug, Clone)]
pub struct SettledGroupTurnOutcome {
    pub group_id: String,
    pub follow_up_deliveries: Vec<PreparedGroupTurnDelivery>,
    pub cross_chat_return: Option<CrossChatReturnTarget>,
    pub should_trigger_summary: bool,
}

#[derive(Debug, Clone)]
pub struct GroupSeatBinding {
    pub room: BotGroupRoom,
    pub thread_id: Option<String>,
    pub seat: BotGroupMemberSeat,
}

pub fn mint_group_seat_conversation_id() -> String {
    format!("{BOT_GROUP_SEAT_CONV_PREFIX}{}", Uuid::new_v4().simple())
}

pub fn normalize_thread_id(thread_id: Option<&str>) -> Option<&str> {
    thread_id.map(str::trim).filter(|s| !s.is_empty())
}

fn thread_db_key(thread_id: Option<&str>) -> &str {
    normalize_thread_id(thread_id).unwrap_or("")
}

fn sql_err(e: impl std::fmt::Display) -> String {
    format!("bots.sqlite group error: {e}")
}

fn ensure_column(conn: &Connection, table: &str, col: &str, ddl: &str) -> Result<(), String> {
    let mut stmt = conn
        .prepare(&format!("PRAGMA table_info({table})"))
        .map_err(sql_err)?;
    let exists = stmt
        .query_map([], |r| r.get::<_, String>(1))
        .map_err(sql_err)?
        .filter_map(Result::ok)
        .any(|name| name == col);
    if !exists {
        conn.execute(&format!("ALTER TABLE {table} ADD COLUMN {col} {ddl}"), [])
            .map_err(sql_err)?;
    }
    Ok(())
}

pub(crate) fn init_group_room_schema(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS bot_group_rooms (
            id                        TEXT PRIMARY KEY,
            name                      TEXT NOT NULL,
            revision                  INTEGER NOT NULL,
            sidebar_order             INTEGER NOT NULL,
            reply_mode_json           TEXT NOT NULL,
            members_json              TEXT NOT NULL,
            former_conversations_json TEXT NOT NULL DEFAULT '[]',
            threads_json              TEXT NOT NULL DEFAULT '[]',
            latest_json               TEXT,
            created_at                INTEGER NOT NULL,
            updated_at                INTEGER NOT NULL,
            instructions              TEXT,
            avatar_json               TEXT,
            color                     TEXT,
            folders_json              TEXT NOT NULL DEFAULT '[]',
            isolated_memory           INTEGER NOT NULL DEFAULT 1,
            archived                  INTEGER NOT NULL DEFAULT 0,
            last_read_sequence        INTEGER NOT NULL DEFAULT 0,
            summary_text              TEXT,
            summary_up_to_sequence    INTEGER NOT NULL DEFAULT 0,
            remote_members_json       TEXT NOT NULL DEFAULT '[]'
        );
        CREATE INDEX IF NOT EXISTS idx_bot_group_rooms_order
            ON bot_group_rooms(sidebar_order ASC, created_at DESC);

        CREATE TABLE IF NOT EXISTS bot_group_room_messages (
            sequence                INTEGER PRIMARY KEY AUTOINCREMENT,
            id                      TEXT NOT NULL UNIQUE,
            group_id                TEXT NOT NULL REFERENCES bot_group_rooms(id) ON DELETE CASCADE,
            thread_id               TEXT NOT NULL DEFAULT '',
            author_json             TEXT NOT NULL,
            kind_json               TEXT NOT NULL,
            text                    TEXT NOT NULL,
            root_request_id         TEXT NOT NULL,
            root_sequence           INTEGER NOT NULL,
            hop                     INTEGER NOT NULL DEFAULT 0,
            created_at              INTEGER NOT NULL,
            attachments_json        TEXT NOT NULL DEFAULT '[]',
            quote_json              TEXT,
            provenance_json         TEXT,
            dispatch_floor_sequence INTEGER NOT NULL DEFAULT 0
        );
        CREATE INDEX IF NOT EXISTS idx_bot_group_room_messages_thread
            ON bot_group_room_messages(group_id, thread_id, sequence ASC);

        CREATE TABLE IF NOT EXISTS bot_group_room_turns (
            operation_id          TEXT PRIMARY KEY,
            message_id            TEXT NOT NULL REFERENCES bot_group_room_messages(id) ON DELETE CASCADE,
            group_id              TEXT NOT NULL REFERENCES bot_group_rooms(id) ON DELETE CASCADE,
            thread_id             TEXT NOT NULL DEFAULT '',
            turn_order            INTEGER NOT NULL,
            bot_id                TEXT NOT NULL,
            bot_name              TEXT NOT NULL,
            avatar_json           TEXT NOT NULL,
            color                 TEXT,
            conversation_id       TEXT NOT NULL,
            status                TEXT NOT NULL,
            prompt                TEXT NOT NULL,
            reply                 TEXT,
            peer_answer           TEXT,
            error                 TEXT,
            error_code            TEXT,
            retry_count           INTEGER NOT NULL DEFAULT 0,
            reassigned_from_bot_id TEXT,
            waiting_for_ops_json  TEXT NOT NULL DEFAULT '[]',
            subagent_ids_json     TEXT NOT NULL DEFAULT '[]',
            parent_operation_id   TEXT,
            remote_state          TEXT,
            remote_env_id         TEXT,
            remote_env_label      TEXT,
            quiet                 INTEGER NOT NULL DEFAULT 0,
            duration_ms           INTEGER,
            mailed_json           TEXT NOT NULL DEFAULT '[]',
            handed_off_json       TEXT,
            created_at            INTEGER NOT NULL,
            completed_at          INTEGER
        );
        CREATE INDEX IF NOT EXISTS idx_bot_group_room_turns_msg
            ON bot_group_room_turns(message_id, turn_order ASC);
        CREATE INDEX IF NOT EXISTS idx_bot_group_room_turns_conv
            ON bot_group_room_turns(conversation_id, created_at DESC);
        CREATE INDEX IF NOT EXISTS idx_bot_group_room_turns_status
            ON bot_group_room_turns(status) WHERE status IN ('pending','waiting_paused','waiting_peer','running');

        CREATE TABLE IF NOT EXISTS bot_group_operation_keys (
            scope         TEXT NOT NULL,
            caller_id     TEXT NOT NULL,
            operation_key TEXT NOT NULL,
            payload_hash  TEXT NOT NULL,
            receipt_json  TEXT NOT NULL,
            created_at    INTEGER NOT NULL,
            PRIMARY KEY (scope, caller_id, operation_key)
        );

        CREATE TABLE IF NOT EXISTS bot_group_cross_chat_returns (
            root_request_id        TEXT PRIMARY KEY,
            group_id               TEXT NOT NULL REFERENCES bot_group_rooms(id) ON DELETE CASCADE,
            thread_id              TEXT NOT NULL DEFAULT '',
            source_conversation_id TEXT NOT NULL,
            source_title           TEXT,
            created_at             INTEGER NOT NULL,
            returned_at            INTEGER
        );",
    )
    .map_err(sql_err)?;

    // Backward-compatible migrations for pre-existing databases.
    for (col, ddl) in [
        ("instructions", "TEXT"),
        ("avatar_json", "TEXT"),
        ("color", "TEXT"),
        ("folders_json", "TEXT NOT NULL DEFAULT '[]'"),
        ("isolated_memory", "INTEGER NOT NULL DEFAULT 1"),
        ("archived", "INTEGER NOT NULL DEFAULT 0"),
        ("last_read_sequence", "INTEGER NOT NULL DEFAULT 0"),
        ("summary_text", "TEXT"),
        ("summary_up_to_sequence", "INTEGER NOT NULL DEFAULT 0"),
        ("remote_members_json", "TEXT NOT NULL DEFAULT '[]'"),
    ] {
        ensure_column(conn, "bot_group_rooms", col, ddl)?;
    }
    for (col, ddl) in [
        ("attachments_json", "TEXT NOT NULL DEFAULT '[]'"),
        ("quote_json", "TEXT"),
        ("provenance_json", "TEXT"),
        ("dispatch_floor_sequence", "INTEGER NOT NULL DEFAULT 0"),
    ] {
        ensure_column(conn, "bot_group_room_messages", col, ddl)?;
    }
    for (col, ddl) in [
        ("error_code", "TEXT"),
        ("retry_count", "INTEGER NOT NULL DEFAULT 0"),
        ("reassigned_from_bot_id", "TEXT"),
        ("waiting_for_ops_json", "TEXT NOT NULL DEFAULT '[]'"),
        ("subagent_ids_json", "TEXT NOT NULL DEFAULT '[]'"),
        ("parent_operation_id", "TEXT"),
        ("remote_state", "TEXT"),
        ("remote_env_id", "TEXT"),
        ("remote_env_label", "TEXT"),
    ] {
        ensure_column(conn, "bot_group_room_turns", col, ddl)?;
    }
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_bot_group_room_turns_parent
            ON bot_group_room_turns(parent_operation_id);",
    )
    .map_err(sql_err)?;
    Ok(())
}

fn normalize_operation_key(raw: Option<&str>) -> Result<Option<&str>, String> {
    let Some(key) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if key.len() > 160 {
        return Err("operation_key 长度不能超过 160 个字节".into());
    }
    Ok(Some(key))
}

fn payload_fingerprint(value: &Value) -> String {
    let bytes = serde_json::to_vec(value).unwrap_or_default();
    format!("{:x}", Sha256::digest(bytes))
}

fn lookup_group_operation_key(
    conn: &Connection,
    scope: &str,
    caller_id: &str,
    operation_key: &str,
    expected_hash: &str,
) -> Result<Option<String>, String> {
    let row: Option<(String, String)> = conn
        .query_row(
            "SELECT payload_hash, receipt_json
             FROM bot_group_operation_keys
             WHERE scope = ?1 AND caller_id = ?2 AND operation_key = ?3",
            params![scope, caller_id, operation_key],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(sql_err)?;
    match row {
        Some((stored_hash, receipt_json)) if stored_hash == expected_hash => Ok(Some(receipt_json)),
        Some(_) => {
            Err("operation_key 已被不同参数的群聊请求占用，请为新请求更换 operation_key".into())
        }
        None => Ok(None),
    }
}

const GROUP_OP_KEY_TTL_SECS: i64 = 7 * 24 * 60 * 60;
const GROUP_OP_KEY_MAX_ROWS: i64 = 4_000;

fn record_group_operation_key(
    conn: &Connection,
    scope: &str,
    caller_id: &str,
    operation_key: &str,
    payload_hash: &str,
    receipt_json: &str,
    now: i64,
) -> Result<(), String> {
    conn.execute(
        "INSERT OR REPLACE INTO bot_group_operation_keys (
            scope, caller_id, operation_key, payload_hash, receipt_json, created_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            scope,
            caller_id,
            operation_key,
            payload_hash,
            receipt_json,
            now
        ],
    )
    .map_err(sql_err)?;
    let cutoff = now.saturating_sub(GROUP_OP_KEY_TTL_SECS);
    conn.execute(
        "DELETE FROM bot_group_operation_keys WHERE created_at < ?1",
        params![cutoff],
    )
    .map_err(sql_err)?;
    conn.execute(
        "DELETE FROM bot_group_operation_keys
         WHERE rowid NOT IN (
             SELECT rowid FROM bot_group_operation_keys
             ORDER BY created_at DESC, rowid DESC
             LIMIT ?1
         )",
        params![GROUP_OP_KEY_MAX_ROWS],
    )
    .map_err(sql_err)?;
    Ok(())
}

fn purge_group_operation_keys_for_callers(
    conn: &Connection,
    group_id: Option<&str>,
    seat_conv_ids: &[String],
) -> Result<(), String> {
    if let Some(gid) = group_id {
        conn.execute(
            "DELETE FROM bot_group_operation_keys
             WHERE scope = 'owner_post' AND caller_id = ?1",
            params![gid],
        )
        .map_err(sql_err)?;
    }
    for cid in seat_conv_ids {
        conn.execute(
            "DELETE FROM bot_group_operation_keys
             WHERE scope IN ('peer_send', 'peer_reply') AND caller_id = ?1",
            params![cid],
        )
        .map_err(sql_err)?;
    }
    Ok(())
}

fn validate_group_name(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("群聊名称不能为空".into());
    }
    if trimmed.chars().count() > 64 || trimmed.chars().any(char::is_control) {
        return Err("群聊名称不能超过 64 个字符，且不能包含控制字符".into());
    }
    Ok(trimmed.to_string())
}

fn cut_thread_title(text: &str) -> Option<String> {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = collapsed.trim();
    if trimmed.is_empty() {
        return None;
    }
    let out: String = trimmed.chars().take(60).collect();
    Some(out)
}

fn latest_preview_text(text: &str) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed.chars().take(160).collect()
}

fn validate_group_instructions(raw: Option<&str>) -> Result<Option<String>, String> {
    let Some(text) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if text.chars().count() > MAX_GROUP_INSTRUCTIONS_CHARS {
        return Err(format!(
            "群目标与协作规范不能超过 {MAX_GROUP_INSTRUCTIONS_CHARS} 个字符"
        ));
    }
    Ok(Some(text.to_string()))
}

fn validate_group_folders(raw: &[String]) -> Result<Vec<String>, String> {
    let mut cleaned = Vec::new();
    for item in raw {
        let trimmed = item.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !cleaned.iter().any(|existing: &String| existing == trimmed) {
            cleaned.push(trimmed.to_string());
        }
    }
    if cleaned.len() > MAX_GROUP_FOLDERS {
        return Err(format!(
            "每个群聊最多绑定 {MAX_GROUP_FOLDERS} 个授权工作目录"
        ));
    }
    Ok(cleaned)
}

fn normalize_remote_members(
    raw: &[BotGroupRemoteMember],
    local_folded_names: &[String],
) -> Result<Vec<BotGroupRemoteMember>, String> {
    let mut out = Vec::new();
    let mut seen_keys = HashSet::new();
    let mut seen_names: Vec<String> = local_folded_names.to_vec();
    for item in raw {
        let env_id = item.environment_id.trim();
        let bot_id = item.bot_id.trim();
        let bot_name = item.bot_name.trim();
        if env_id.is_empty() || bot_id.is_empty() || bot_name.is_empty() {
            return Err("跨设备远端成员必须包含有效的 environmentId、botId 与 botName".into());
        }
        let key = format_remote_member_key(env_id, bot_id);
        if !seen_keys.insert(key.clone()) {
            return Err("同一群聊不能重复添加相同的跨设备数字员工".into());
        }
        let folded = bot_name.to_lowercase();
        if seen_names.iter().any(|n| n == &folded) {
            return Err(format!(
                "群内成员名称「{bot_name}」存在重名冲突，请调整名称以确保 @点名唯一"
            ));
        }
        seen_names.push(folded);
        out.push(BotGroupRemoteMember {
            member_key: key,
            environment_id: env_id.to_string(),
            environment_label: item
                .environment_label
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            bot_id: bot_id.to_string(),
            bot_name: bot_name.to_string(),
            avatar: item.avatar.clone(),
            color: item.color.clone(),
            soul_summary: item
                .soul_summary
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
        });
    }
    Ok(out)
}

fn validate_group_roster_with_remote(
    store: &BotStore,
    bot_ids: &[String],
    remote_members: &[BotGroupRemoteMember],
    min_total: usize,
) -> Result<(Vec<Bot>, Vec<BotGroupRemoteMember>), String> {
    let total = bot_ids.len() + remote_members.len();
    if total < min_total || total > 12 {
        return Err(format!("群聊需包含 {min_total} 至 12 位数字员工"));
    }
    if bot_ids.is_empty() {
        return Err("群聊至少需要包含 1 位本机数字员工".into());
    }
    let mut seen_ids = Vec::with_capacity(bot_ids.len());
    let mut seen_names = Vec::with_capacity(bot_ids.len());
    let mut bots = Vec::with_capacity(bot_ids.len());
    for raw_id in bot_ids {
        let id = raw_id.trim();
        if seen_ids.iter().any(|existing: &String| existing == id) {
            return Err("同一群聊不能重复添加相同的数字员工".into());
        }
        let bot = store.get_bot(id)?;
        let folded = bot.name.trim().to_lowercase();
        if seen_names.iter().any(|n: &String| n == &folded) {
            return Err(format!(
                "群内成员名称「{}」存在重名冲突，请先重命名其中一个数字员工以确保 @点名唯一",
                bot.name
            ));
        }
        seen_ids.push(bot.id.clone());
        seen_names.push(folded);
        bots.push(bot);
    }
    let normalized_remote = normalize_remote_members(remote_members, &seen_names)?;
    Ok((bots, normalized_remote))
}

const ROOM_SELECT_COLS: &str =
    "r.id, r.name, r.revision, r.sidebar_order, r.reply_mode_json, r.members_json,
     r.former_conversations_json, r.threads_json, r.latest_json, r.created_at, r.updated_at,
     r.instructions, r.avatar_json, r.color, r.folders_json, r.isolated_memory, r.archived,
     r.last_read_sequence, r.summary_text, r.summary_up_to_sequence, r.remote_members_json,
     COALESCE((SELECT MAX(m.sequence) FROM bot_group_room_messages m WHERE m.group_id = r.id), 0)";

fn decode_room_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<BotGroupRoom> {
    let reply_mode_raw: String = row.get(4)?;
    let members_raw: String = row.get(5)?;
    let former_raw: String = row.get(6)?;
    let threads_raw: String = row.get(7)?;
    let latest_raw: Option<String> = row.get(8)?;
    let avatar_raw: Option<String> = row.get(12)?;
    let folders_raw: String = row.get(14)?;
    let remote_raw: String = row.get(20)?;
    Ok(BotGroupRoom {
        id: row.get(0)?,
        name: row.get(1)?,
        revision: row.get(2)?,
        sidebar_order: row.get(3)?,
        reply_mode: serde_json::from_str(&reply_mode_raw).unwrap_or(BotGroupReplyMode::Mentions),
        members: serde_json::from_str(&members_raw).unwrap_or_default(),
        former_conversation_ids: serde_json::from_str(&former_raw).unwrap_or_default(),
        threads: serde_json::from_str(&threads_raw).unwrap_or_default(),
        latest: latest_raw.and_then(|s| serde_json::from_str(&s).ok()),
        created_at: row.get(9)?,
        updated_at: row.get(10)?,
        instructions: row.get(11)?,
        avatar: avatar_raw.and_then(|s| serde_json::from_str(&s).ok()),
        color: row.get(13)?,
        folders: serde_json::from_str(&folders_raw).unwrap_or_default(),
        isolated_memory: row.get::<_, i64>(15)? != 0,
        archived: row.get::<_, i64>(16)? != 0,
        last_read_sequence: row.get(17)?,
        summary_text: row.get(18)?,
        summary_up_to_sequence: row.get(19)?,
        remote_members: serde_json::from_str(&remote_raw).unwrap_or_default(),
        latest_sequence: row.get(21)?,
    })
}

fn load_room_conn(conn: &Connection, group_id: &str) -> Result<BotGroupRoom, String> {
    conn.query_row(
        &format!("SELECT {ROOM_SELECT_COLS} FROM bot_group_rooms r WHERE r.id = ?1"),
        params![group_id],
        decode_room_row,
    )
    .optional()
    .map_err(sql_err)?
    .ok_or_else(|| format!("群聊不存在或已删除: {group_id}"))
}

fn save_room_conn(conn: &Connection, room: &BotGroupRoom) -> Result<(), String> {
    let reply_mode_json = serde_json::to_string(&room.reply_mode).map_err(sql_err)?;
    let members_json = serde_json::to_string(&room.members).map_err(sql_err)?;
    let former_json = serde_json::to_string(&room.former_conversation_ids).map_err(sql_err)?;
    let threads_json = serde_json::to_string(&room.threads).map_err(sql_err)?;
    let latest_json = room
        .latest
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .map_err(sql_err)?;
    let avatar_json = room
        .avatar
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .map_err(sql_err)?;
    let folders_json = serde_json::to_string(&room.folders).map_err(sql_err)?;
    let remote_members_json = serde_json::to_string(&room.remote_members).map_err(sql_err)?;
    conn.execute(
        "INSERT INTO bot_group_rooms (
            id, name, revision, sidebar_order, reply_mode_json, members_json,
            former_conversations_json, threads_json, latest_json, created_at, updated_at,
            instructions, avatar_json, color, folders_json, isolated_memory, archived,
            last_read_sequence, summary_text, summary_up_to_sequence, remote_members_json
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21)
         ON CONFLICT(id) DO UPDATE SET
            name = excluded.name,
            revision = excluded.revision,
            sidebar_order = excluded.sidebar_order,
            reply_mode_json = excluded.reply_mode_json,
            members_json = excluded.members_json,
            former_conversations_json = excluded.former_conversations_json,
            threads_json = excluded.threads_json,
            latest_json = excluded.latest_json,
            updated_at = excluded.updated_at,
            instructions = excluded.instructions,
            avatar_json = excluded.avatar_json,
            color = excluded.color,
            folders_json = excluded.folders_json,
            isolated_memory = excluded.isolated_memory,
            archived = excluded.archived,
            last_read_sequence = excluded.last_read_sequence,
            summary_text = excluded.summary_text,
            summary_up_to_sequence = excluded.summary_up_to_sequence,
            remote_members_json = excluded.remote_members_json",
        params![
            room.id,
            room.name,
            room.revision,
            room.sidebar_order,
            reply_mode_json,
            members_json,
            former_json,
            threads_json,
            latest_json,
            room.created_at,
            room.updated_at,
            room.instructions,
            avatar_json,
            room.color,
            folders_json,
            i64::from(room.isolated_memory),
            i64::from(room.archived),
            room.last_read_sequence,
            room.summary_text,
            room.summary_up_to_sequence,
            remote_members_json,
        ],
    )
    .map_err(sql_err)?;
    Ok(())
}

fn decode_turn_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<BotGroupTurn> {
    let avatar_raw: String = row.get(5)?;
    let status_raw: String = row.get(8)?;
    let mailed_raw: String = row.get(14)?;
    let handed_raw: Option<String> = row.get(15)?;
    let waiting_raw: String = row.get(21)?;
    let subagents_raw: String = row.get(22)?;
    let remote_state_raw: Option<String> = row.get(23)?;
    Ok(BotGroupTurn {
        operation_id: row.get(0)?,
        message_id: row.get(1)?,
        bot_id: row.get(2)?,
        bot_name: row.get(3)?,
        avatar: serde_json::from_str(&avatar_raw).unwrap_or_default(),
        color: row.get(4)?,
        conversation_id: row.get(6)?,
        status: BotGroupTurnStatus::from_db(&status_raw),
        reply: row.get(9)?,
        peer_answer: row.get(10)?,
        error: row.get(11)?,
        error_code: row.get(18)?,
        retry_count: row.get::<_, i64>(19)?.max(0) as u32,
        reassigned_from_bot_id: row.get(20)?,
        waiting_for_operation_ids: serde_json::from_str(&waiting_raw).unwrap_or_default(),
        subagent_ids: serde_json::from_str(&subagents_raw).unwrap_or_default(),
        remote_state: remote_state_raw
            .as_deref()
            .and_then(BotGroupTurnRemoteState::from_db),
        remote_environment_id: row.get(24)?,
        remote_environment_label: row.get(25)?,
        quiet: row.get::<_, i64>(12)? != 0,
        duration_ms: row.get::<_, Option<i64>>(13)?.map(|v| v.max(0) as u64),
        mailed: serde_json::from_str(&mailed_raw).unwrap_or_default(),
        handed_off: handed_raw.and_then(|s| serde_json::from_str(&s).ok()),
        created_at: row.get(16)?,
        completed_at: row.get(17)?,
    })
}

const TURN_SELECT_COLS: &str =
    "operation_id, message_id, bot_id, bot_name, color, avatar_json, conversation_id,
     turn_order, status, reply, peer_answer, error, quiet, duration_ms,
     mailed_json, handed_off_json, created_at, completed_at,
     error_code, retry_count, reassigned_from_bot_id, waiting_for_ops_json,
     subagent_ids_json, remote_state, remote_env_id, remote_env_label";

const MSG_SELECT_COLS: &str = "sequence, id, group_id, thread_id, author_json, kind_json, text,
     root_request_id, root_sequence, hop, created_at,
     attachments_json, quote_json, provenance_json";

type RawMsgRow = (
    i64,
    String,
    String,
    Option<String>,
    String,
    String,
    String,
    String,
    i64,
    u32,
    i64,
    String,
    Option<String>,
    Option<String>,
);

fn parse_raw_msg_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<RawMsgRow> {
    let tid: String = r.get(3)?;
    Ok((
        r.get::<_, i64>(0)?,
        r.get::<_, String>(1)?,
        r.get::<_, String>(2)?,
        (!tid.is_empty()).then_some(tid),
        r.get::<_, String>(4)?,
        r.get::<_, String>(5)?,
        r.get::<_, String>(6)?,
        r.get::<_, String>(7)?,
        r.get::<_, i64>(8)?,
        r.get::<_, i64>(9)?.max(0) as u32,
        r.get::<_, i64>(10)?,
        r.get::<_, String>(11)?,
        r.get::<_, Option<String>>(12)?,
        r.get::<_, Option<String>>(13)?,
    ))
}

fn hydrate_msg(raw: RawMsgRow, turns: Vec<BotGroupTurn>) -> BotGroupMessage {
    let (
        sequence,
        id,
        group_id,
        thread_id,
        author_raw,
        kind_raw,
        text,
        root_request_id,
        root_sequence,
        hop,
        created_at,
        attachments_raw,
        quote_raw,
        provenance_raw,
    ) = raw;
    BotGroupMessage {
        sequence,
        id,
        group_id,
        thread_id,
        author: serde_json::from_str(&author_raw).unwrap_or(BotGroupAuthor::Owner),
        kind: serde_json::from_str(&kind_raw).unwrap_or(BotGroupMessageKind::OwnerPost {
            compact_instructions: None,
        }),
        text,
        attachments: serde_json::from_str(&attachments_raw).unwrap_or_default(),
        quote: quote_raw.and_then(|s| serde_json::from_str(&s).ok()),
        provenance: provenance_raw.and_then(|s| serde_json::from_str(&s).ok()),
        root_request_id,
        root_sequence,
        hop,
        created_at,
        turns,
    }
}

fn load_turns_for_messages(
    conn: &Connection,
    message_ids: &[String],
) -> Result<std::collections::HashMap<String, Vec<BotGroupTurn>>, String> {
    let mut map: std::collections::HashMap<String, Vec<BotGroupTurn>> =
        std::collections::HashMap::new();
    if message_ids.is_empty() {
        return Ok(map);
    }
    let mut stmt = conn
        .prepare_cached(&format!(
            "SELECT {TURN_SELECT_COLS} FROM bot_group_room_turns
             WHERE message_id = ?1 ORDER BY turn_order ASC"
        ))
        .map_err(sql_err)?;
    for mid in message_ids {
        let turns = stmt
            .query_map(params![mid], decode_turn_row)
            .map_err(sql_err)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(sql_err)?;
        map.insert(mid.clone(), turns);
    }
    Ok(map)
}

fn load_message_conn(
    conn: &Connection,
    message_id: &str,
) -> Result<Option<BotGroupMessage>, String> {
    let row = conn
        .query_row(
            &format!("SELECT {MSG_SELECT_COLS} FROM bot_group_room_messages WHERE id = ?1"),
            params![message_id],
            parse_raw_msg_row,
        )
        .optional()
        .map_err(sql_err)?;
    let Some(raw) = row else {
        return Ok(None);
    };
    let id = raw.1.clone();
    let mut turns_map = load_turns_for_messages(conn, std::slice::from_ref(&id))?;
    Ok(Some(hydrate_msg(
        raw,
        turns_map.remove(&id).unwrap_or_default(),
    )))
}

fn load_room_messages_conn(
    conn: &Connection,
    group_id: &str,
    thread_id: Option<&str>,
    before_sequence: Option<i64>,
    limit: usize,
) -> Result<(Vec<BotGroupMessage>, bool), String> {
    let tid = thread_db_key(thread_id);
    let before = before_sequence.unwrap_or(i64::MAX);
    let fetch_limit = limit.clamp(1, 100) + 1;
    let mut stmt = conn
        .prepare_cached(&format!(
            "SELECT {MSG_SELECT_COLS}
             FROM bot_group_room_messages
             WHERE group_id = ?1 AND thread_id = ?2 AND sequence < ?3
             ORDER BY sequence DESC LIMIT ?4"
        ))
        .map_err(sql_err)?;
    let raw_rows = stmt
        .query_map(
            params![group_id, tid, before, fetch_limit as i64],
            parse_raw_msg_row,
        )
        .map_err(sql_err)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(sql_err)?;

    let has_earlier = raw_rows.len() > limit.clamp(1, 100);
    let mut sliced: Vec<_> = raw_rows.into_iter().take(limit.clamp(1, 100)).collect();
    sliced.reverse();

    let ids: Vec<String> = sliced.iter().map(|r| r.1.clone()).collect();
    let mut turns_map = load_turns_for_messages(conn, &ids)?;
    let messages = sliced
        .into_iter()
        .map(|raw| {
            let turns = turns_map.remove(&raw.1).unwrap_or_default();
            hydrate_msg(raw, turns)
        })
        .collect();
    Ok((messages, has_earlier))
}

fn latest_room_sequence_conn(
    conn: &Connection,
    group_id: &str,
    thread_id: Option<&str>,
) -> Result<i64, String> {
    let tid = thread_db_key(thread_id);
    conn.query_row(
        "SELECT COALESCE(MAX(sequence), 0) FROM bot_group_room_messages WHERE group_id = ?1 AND thread_id = ?2",
        params![group_id, tid],
        |r| r.get(0),
    )
    .map_err(sql_err)
}

fn collect_stopped_tasks(recent_messages: &[BotGroupMessage]) -> Vec<StoppedTaskFact> {
    let mut out = Vec::new();
    for msg in recent_messages.iter().rev() {
        for turn in &msg.turns {
            if turn.status == BotGroupTurnStatus::Stopped {
                out.push(StoppedTaskFact {
                    bot_name: turn.bot_name.clone(),
                    message_id: msg.id.clone(),
                    summary: latest_preview_text(&msg.text),
                });
                if out.len() >= 6 {
                    return out;
                }
            }
        }
    }
    out
}

pub fn format_group_turn_prompt(
    room_title: &str,
    bot_name: &str,
    teammates: &[NamedMember],
    context_json: &str,
    headline: &str,
    post_id: &str,
    post_body: &str,
) -> String {
    let roster: Vec<GroupRosterFact> = teammates
        .iter()
        .map(|m| GroupRosterFact {
            id: m.id.clone(),
            name: m.name.clone(),
            soul_summary: None,
            status_label: "在线".to_string(),
            is_remote: is_remote_member_key(&m.id),
        })
        .collect();
    let bot_id = teammates
        .iter()
        .find(|m| m.name == bot_name)
        .map(|m| m.id.as_str())
        .unwrap_or("");
    format_group_context_packet(&GroupContextPacketInput {
        room_title,
        bot_id,
        bot_name,
        instructions: None,
        folders: &[],
        isolated_memory: true,
        roster: &roster,
        parallel_siblings: &[],
        stopped_tasks: &[],
        group_memory_md: None,
        summary_text: None,
        summary_up_to_sequence: 0,
        context_json,
        provenance: None,
        quote: None,
        attachments: &[],
        headline,
        post_id,
        post_body,
        is_lead: false,
    })
}

fn compute_doc_signature(content: &str) -> String {
    format!("{:x}", Sha256::digest(content.as_bytes()))
}

fn count_doc_lines(content: &str) -> usize {
    if content.is_empty() {
        0
    } else {
        content.lines().count()
    }
}

fn build_named_members(
    room: &BotGroupRoom,
    seats: &[BotGroupMemberSeat],
    all_bots: &[Bot],
) -> Vec<NamedMember> {
    let mut named: Vec<NamedMember> = seats
        .iter()
        .filter_map(|seat| {
            all_bots
                .iter()
                .find(|b| b.id == seat.bot_id)
                .map(|b| NamedMember {
                    id: b.id.clone(),
                    name: b.name.clone(),
                    slug: Some(b.slug.clone()),
                })
        })
        .collect();
    for remote in &room.remote_members {
        named.push(NamedMember {
            id: remote.member_key.clone(),
            name: remote.bot_name.clone(),
            slug: None,
        });
    }
    named
}

impl BotStore {
    pub fn group_dir(&self, group_id: &str) -> PathBuf {
        self.root_dir().join("groups").join(group_id)
    }

    pub fn group_memory_path(&self, group_id: &str) -> PathBuf {
        self.group_dir(group_id).join("GROUP_MEMORY.md")
    }

    fn build_roster_facts(
        &self,
        room: &BotGroupRoom,
        seats: &[BotGroupMemberSeat],
        all_bots: &[Bot],
    ) -> Vec<GroupRosterFact> {
        let mut facts = Vec::with_capacity(seats.len() + room.remote_members.len());
        for seat in seats {
            if let Some(bot) = all_bots.iter().find(|b| b.id == seat.bot_id) {
                facts.push(GroupRosterFact {
                    id: bot.id.clone(),
                    name: bot.name.clone(),
                    soul_summary: self.read_soul_summary_cached(bot),
                    status_label: if bot.paused {
                        "已暂停".to_string()
                    } else {
                        "就绪".to_string()
                    },
                    is_remote: false,
                });
            }
        }
        for remote in &room.remote_members {
            let env_label = remote
                .environment_label
                .as_deref()
                .unwrap_or(&remote.environment_id);
            facts.push(GroupRosterFact {
                id: remote.member_key.clone(),
                name: remote.bot_name.clone(),
                soul_summary: remote.soul_summary.clone(),
                status_label: format!("远端设备：{env_label}"),
                is_remote: true,
            });
        }
        facts
    }

    fn read_group_memory_if_isolated(&self, room: &BotGroupRoom) -> Option<String> {
        if !room.isolated_memory {
            return None;
        }
        let path = self.group_memory_path(&room.id);
        fs::read_to_string(&path)
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty() && s != DEFAULT_GROUP_MEMORY_MD.trim())
    }

    pub fn is_group_seat_isolated_memory(&self, conversation_id: &str) -> bool {
        self.find_group_seat_by_conversation(conversation_id)
            .ok()
            .flatten()
            .is_some_and(|b| b.room.isolated_memory)
    }

    pub fn list_group_rooms(&self) -> Result<Vec<BotGroupRoom>, String> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare_cached(&format!(
                    "SELECT {ROOM_SELECT_COLS}
                     FROM bot_group_rooms r
                     ORDER BY r.sidebar_order ASC, r.created_at DESC"
                ))
                .map_err(sql_err)?;
            let rows = stmt
                .query_map([], decode_room_row)
                .map_err(sql_err)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(sql_err)?;
            Ok(rows)
        })
    }

    pub fn get_group_room(&self, group_id: &str) -> Result<BotGroupRoom, String> {
        self.with_conn(|conn| load_room_conn(conn, group_id))
    }

    pub fn find_group_seat_by_conversation(
        &self,
        conversation_id: &str,
    ) -> Result<Option<GroupSeatBinding>, String> {
        if !super::group_mentions::is_bot_group_seat_conversation_id(conversation_id) {
            return Ok(None);
        }
        let rooms = self.list_group_rooms()?;
        for room in rooms {
            if let Some(seat) = room
                .members
                .iter()
                .find(|m| m.conversation_id == conversation_id)
                .cloned()
            {
                return Ok(Some(GroupSeatBinding {
                    room,
                    thread_id: None,
                    seat,
                }));
            }
            for thread in &room.threads {
                if let Some(seat) = thread
                    .members
                    .iter()
                    .find(|m| m.conversation_id == conversation_id)
                    .cloned()
                {
                    let tid = thread.id.clone();
                    return Ok(Some(GroupSeatBinding {
                        room,
                        thread_id: Some(tid),
                        seat,
                    }));
                }
            }
        }
        Ok(None)
    }

    pub fn create_group_room(
        &self,
        input: BotGroupCreateInput,
        mut allocate_seat_conv: impl FnMut(&Bot) -> String,
    ) -> Result<BotGroupRoom, String> {
        let name = validate_group_name(&input.name)?;
        let instructions = validate_group_instructions(input.instructions.as_deref())?;
        let folders = validate_group_folders(input.folders.as_deref().unwrap_or(&[]))?;
        let raw_remote = input.remote_members.unwrap_or_default();
        let (bots, remote_members) =
            validate_group_roster_with_remote(self, &input.bot_ids, &raw_remote, 2)?;
        let members: Vec<BotGroupMemberSeat> = bots
            .iter()
            .map(|bot| BotGroupMemberSeat {
                bot_id: bot.id.clone(),
                conversation_id: allocate_seat_conv(bot),
                stopped_through_sequence: 0,
            })
            .collect();
        let reply_mode = match input.reply_mode {
            Some(BotGroupReplyMode::Bot { ref bot_id })
                if !members.iter().any(|m| &m.bot_id == bot_id)
                    && !remote_members.iter().any(|r| &r.member_key == bot_id) =>
            {
                return Err("指定的默认回复数字员工不在本群成员列表中".into());
            }
            Some(mode) => mode,
            None => BotGroupReplyMode::Bot {
                bot_id: bots[0].id.clone(),
            },
        };
        let now = now_secs();
        let group_id = format!("{BOT_GROUP_ROOM_PREFIX}{}", Uuid::new_v4().simple());
        self.with_conn(|conn| {
            let min_order: i64 = conn
                .query_row(
                    "SELECT COALESCE(MIN(sidebar_order), 1) FROM bot_group_rooms",
                    [],
                    |r| r.get(0),
                )
                .unwrap_or(1);
            let room = BotGroupRoom {
                id: group_id,
                name,
                revision: 1,
                sidebar_order: min_order - 1,
                reply_mode,
                members,
                former_conversation_ids: Vec::new(),
                threads: Vec::new(),
                latest: None,
                created_at: now,
                updated_at: now,
                instructions,
                avatar: input.avatar,
                color: input
                    .color
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string),
                folders,
                isolated_memory: input.isolated_memory.unwrap_or(true),
                archived: false,
                last_read_sequence: 0,
                latest_sequence: 0,
                summary_text: None,
                summary_up_to_sequence: 0,
                remote_members,
            };
            save_room_conn(conn, &room)?;
            Ok(room)
        })
    }

    /// Updates group metadata, folders, instructions, replyMode, or membership roster.
    /// Returns `(updated_room, newly_created_seats, retired_conversation_ids)`.
    pub fn update_group_room(
        &self,
        input: BotGroupUpdateInput,
        allocate_seat_conv: impl FnMut(&str) -> String,
    ) -> Result<(BotGroupRoom, Vec<(String, String)>, Vec<String>), String> {
        let (room, created, retired, _wakes) =
            self.update_group_room_with_wakes(input, allocate_seat_conv)?;
        Ok((room, created, retired))
    }

    /// Updates group room and wakes any surviving `WaitingPeer` parents whose assigned child turn
    /// was revoked due to member removal.
    pub fn update_group_room_with_wakes(
        &self,
        input: BotGroupUpdateInput,
        mut allocate_seat_conv: impl FnMut(&str) -> String,
    ) -> Result<
        (
            BotGroupRoom,
            Vec<(String, String)>,
            Vec<String>,
            Vec<PreparedGroupTurnDelivery>,
        ),
        String,
    > {
        let next_name = input.name.as_deref().map(validate_group_name).transpose()?;
        let next_instructions = if input.instructions_set || input.instructions.is_some() {
            Some(validate_group_instructions(input.instructions.as_deref())?)
        } else {
            None
        };
        let next_folders = input
            .folders
            .as_deref()
            .map(validate_group_folders)
            .transpose()?;
        let all_bots = self.list_bots();

        self.with_conn(|conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(sql_err)?;
            let mut room = load_room_conn(&tx, &input.group_id)?;
            if room.revision != input.revision {
                return Err("群聊配置已发生变更，请刷新后重试".into());
            }
            if let Some(n) = next_name {
                room.name = n;
            }
            if let Some(inst) = next_instructions {
                room.instructions = inst;
            }
            if input.avatar_set || input.avatar.is_some() {
                room.avatar = input.avatar;
            }
            if input.color_set || input.color.is_some() {
                room.color = input
                    .color
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
            }
            if let Some(folders) = next_folders {
                room.folders = folders;
            }
            if let Some(iso) = input.isolated_memory {
                room.isolated_memory = iso;
            }

            let mut created_seats: Vec<(String, String)> = Vec::new();
            let mut retired_convs: Vec<String> = Vec::new();

            if input.bot_ids.is_some() || input.remote_members.is_some() {
                let effective_local_ids: Vec<String> = input
                    .bot_ids
                    .unwrap_or_else(|| room.members.iter().map(|m| m.bot_id.clone()).collect());
                let effective_remote = input
                    .remote_members
                    .unwrap_or_else(|| room.remote_members.clone());
                let (bots, normalized_remote) = validate_group_roster_with_remote(
                    self,
                    &effective_local_ids,
                    &effective_remote,
                    2,
                )?;
                let wanted_ids: Vec<String> = bots.iter().map(|b| b.id.clone()).collect();
                let mut next_main = Vec::with_capacity(wanted_ids.len());
                for old in &room.members {
                    if !wanted_ids.contains(&old.bot_id) {
                        retired_convs.push(old.conversation_id.clone());
                        if !room.former_conversation_ids.contains(&old.conversation_id) {
                            room.former_conversation_ids.push(old.conversation_id.clone());
                        }
                    }
                }
                for bid in &wanted_ids {
                    if let Some(existing) = room.members.iter().find(|m| &m.bot_id == bid) {
                        next_main.push(existing.clone());
                    } else {
                        let cid = allocate_seat_conv(bid);
                        created_seats.push((bid.clone(), cid.clone()));
                        next_main.push(BotGroupMemberSeat {
                            bot_id: bid.clone(),
                            conversation_id: cid,
                            stopped_through_sequence: latest_room_sequence_conn(
                                &tx,
                                &room.id,
                                None,
                            )?,
                        });
                    }
                }
                room.members = next_main;
                room.remote_members = normalized_remote;

                for thread in &mut room.threads {
                    let thread_seq =
                        latest_room_sequence_conn(&tx, &room.id, Some(&thread.id))?;
                    let mut next_t_members = Vec::with_capacity(wanted_ids.len());
                    for old in &thread.members {
                        if !wanted_ids.contains(&old.bot_id) {
                            retired_convs.push(old.conversation_id.clone());
                            if !thread
                                .former_conversation_ids
                                .contains(&old.conversation_id)
                            {
                                thread
                                    .former_conversation_ids
                                    .push(old.conversation_id.clone());
                            }
                        }
                    }
                    for bid in &wanted_ids {
                        if let Some(existing) = thread.members.iter().find(|m| &m.bot_id == bid) {
                            next_t_members.push(existing.clone());
                        } else {
                            let cid = allocate_seat_conv(bid);
                            created_seats.push((bid.clone(), cid.clone()));
                            next_t_members.push(BotGroupMemberSeat {
                                bot_id: bid.clone(),
                                conversation_id: cid,
                                stopped_through_sequence: thread_seq,
                            });
                        }
                    }
                    thread.members = next_t_members;
                }
            }

            if let Some(requested_mode) = input.reply_mode {
                if let BotGroupReplyMode::Bot { ref bot_id } = requested_mode {
                    if !room.members.iter().any(|m| &m.bot_id == bot_id)
                        && !room.remote_members.iter().any(|r| &r.member_key == bot_id)
                    {
                        return Err("默认回复的数字员工必须是当前群成员".into());
                    }
                }
                room.reply_mode = requested_mode;
            } else if let BotGroupReplyMode::Bot { ref bot_id } = room.reply_mode {
                if !room.members.iter().any(|m| &m.bot_id == bot_id)
                    && !room.remote_members.iter().any(|r| &r.member_key == bot_id)
                {
                    room.reply_mode = BotGroupReplyMode::Mentions;
                }
            }

            let now = now_secs();
            let mut affected_parent_ops: Vec<String> = Vec::new();
            for cid in &retired_convs {
                if let Ok(mut stmt) = tx.prepare_cached(
                    "SELECT DISTINCT parent_operation_id FROM bot_group_room_turns
                     WHERE conversation_id = ?1
                       AND status IN ('pending','waiting_paused','waiting_peer','running')
                       AND parent_operation_id IS NOT NULL",
                ) {
                    if let Ok(rows) = stmt.query_map(params![cid], |r| r.get::<_, String>(0)) {
                        for pid in rows.flatten() {
                            if !affected_parent_ops.contains(&pid) {
                                affected_parent_ops.push(pid);
                            }
                        }
                    }
                }
                tx.execute(
                    "UPDATE bot_group_room_turns
                     SET status = 'revoked', completed_at = COALESCE(completed_at, ?1)
                     WHERE conversation_id = ?2 AND status IN ('pending','waiting_paused','waiting_peer','running')",
                    params![now, cid],
                )
                .map_err(sql_err)?;
            }

            room.revision += 1;
            room.updated_at = now;
            save_room_conn(&tx, &room)?;

            let mut wake_deliveries = Vec::new();
            for parent_op_id in &affected_parent_ops {
                if let Some(wake) = self.maybe_wake_waiting_peer_parent_tx(
                    &tx,
                    &room,
                    &all_bots,
                    parent_op_id,
                    now,
                )? {
                    wake_deliveries.push(wake);
                }
            }
            tx.commit().map_err(sql_err)?;
            Ok((room, created_seats, retired_convs, wake_deliveries))
        })
    }

    pub fn archive_group_room(
        &self,
        group_id: &str,
        archived: bool,
    ) -> Result<(BotGroupRoom, Vec<String>, Vec<String>), String> {
        self.with_conn(|conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(sql_err)?;
            let mut room = load_room_conn(&tx, group_id)?;
            let now = now_secs();
            let mut stopped_convs = Vec::new();
            let mut cancelled_ops = Vec::new();
            if archived {
                let main_seq = latest_room_sequence_conn(&tx, group_id, None)?;
                for seat in &mut room.members {
                    seat.stopped_through_sequence = seat.stopped_through_sequence.max(main_seq);
                    stopped_convs.push(seat.conversation_id.clone());
                }
                for thread in &mut room.threads {
                    let t_seq = latest_room_sequence_conn(&tx, group_id, Some(&thread.id))?;
                    for seat in &mut thread.members {
                        seat.stopped_through_sequence = seat.stopped_through_sequence.max(t_seq);
                        stopped_convs.push(seat.conversation_id.clone());
                    }
                }
                let mut stmt = tx
                    .prepare_cached(
                        "SELECT operation_id FROM bot_group_room_turns
                         WHERE group_id = ?1 AND status IN ('pending','waiting_paused','waiting_peer','running')",
                    )
                    .map_err(sql_err)?;
                let ops = stmt
                    .query_map(params![group_id], |r| r.get::<_, String>(0))
                    .map_err(sql_err)?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(sql_err)?;
                cancelled_ops.extend(ops);
                tx.execute(
                    "UPDATE bot_group_room_turns
                     SET status = 'stopped', completed_at = COALESCE(completed_at, ?1)
                     WHERE group_id = ?2 AND status IN ('pending','waiting_paused','waiting_peer','running')",
                    params![now, group_id],
                )
                .map_err(sql_err)?;
            }
            room.archived = archived;
            room.revision += 1;
            room.updated_at = now;
            save_room_conn(&tx, &room)?;
            tx.commit().map_err(sql_err)?;
            Ok((room, stopped_convs, cancelled_ops))
        })
    }

    pub fn mark_group_room_read(
        &self,
        group_id: &str,
        sequence: Option<i64>,
    ) -> Result<BotGroupRoom, String> {
        self.with_conn(|conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(sql_err)?;
            let mut room = load_room_conn(&tx, group_id)?;
            let target = sequence.unwrap_or(room.latest_sequence);
            if target > room.last_read_sequence {
                room.last_read_sequence = target;
                save_room_conn(&tx, &room)?;
            }
            tx.commit().map_err(sql_err)?;
            Ok(room)
        })
    }

    pub fn read_group_memory_document(
        &self,
        group_id: &str,
    ) -> Result<BotGroupMemoryDocument, String> {
        let _ = self.get_group_room(group_id)?;
        let path = self.group_memory_path(group_id);
        let content = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                DEFAULT_GROUP_MEMORY_MD.to_string()
            }
            Err(err) => return Err(format!("读取群记忆失败: {err}")),
        };
        Ok(BotGroupMemoryDocument {
            signature: compute_doc_signature(&content),
            line_count: count_doc_lines(&content),
            content,
        })
    }

    pub fn write_group_memory_document(
        &self,
        group_id: &str,
        content: &str,
        expected_signature: Option<&str>,
    ) -> Result<BotGroupMemoryDocument, String> {
        let _ = self.get_group_room(group_id)?;
        if content.len() > 64 * 1024 {
            return Err("GROUP_MEMORY.md 内容不能超过 64 KiB".into());
        }
        let dir = self.group_dir(group_id);
        fs::create_dir_all(&dir).map_err(|e| format!("创建群目录失败: {e}"))?;
        let path = self.group_memory_path(group_id);
        if let Some(expected) = expected_signature.map(str::trim).filter(|s| !s.is_empty()) {
            let current = match fs::read_to_string(&path) {
                Ok(text) => text,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    DEFAULT_GROUP_MEMORY_MD.to_string()
                }
                Err(err) => return Err(format!("读取群记忆失败: {err}")),
            };
            if compute_doc_signature(&current) != expected {
                return Err("GROUP_MEMORY.md 在编辑期间已被更新，请刷新后重试".into());
            }
        }
        atomic_write_text(&path, content)?;
        Ok(BotGroupMemoryDocument {
            signature: compute_doc_signature(content),
            line_count: count_doc_lines(content),
            content: content.to_string(),
        })
    }

    pub fn append_group_memory_fact(
        &self,
        group_id: &str,
        author_name: &str,
        fact: &str,
    ) -> Result<BotGroupMemoryDocument, String> {
        let clean = fact.trim();
        if clean.is_empty() {
            return Err("记忆内容不能为空".into());
        }
        let current = self.read_group_memory_document(group_id)?;
        let line = if clean.starts_with("- ") {
            format!("{clean}（由 @{author_name} 记录）")
        } else {
            format!("- {clean}（由 @{author_name} 记录）")
        };
        if current.content.lines().any(|l| l.trim() == line.trim()) {
            return Ok(current);
        }
        let mut next = current.content.trim_end().to_string();
        if !next.is_empty() {
            next.push('\n');
        }
        next.push_str(&line);
        next.push('\n');
        self.write_group_memory_document(group_id, &next, Some(&current.signature))
    }

    pub fn update_group_room_summary(
        &self,
        group_id: &str,
        summary_text: &str,
        up_to_sequence: i64,
    ) -> Result<(), String> {
        self.with_conn(|conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(sql_err)?;
            let mut room = load_room_conn(&tx, group_id)?;
            if up_to_sequence >= room.summary_up_to_sequence {
                room.summary_text = Some(truncate_utf8_tail(summary_text.trim(), 8_000));
                room.summary_up_to_sequence = up_to_sequence;
                save_room_conn(&tx, &room)?;
            }
            tx.commit().map_err(sql_err)
        })
    }

    pub fn collect_unsummarized_room_messages(
        &self,
        group_id: &str,
    ) -> Result<(BotGroupRoom, Vec<BotGroupMessage>), String> {
        self.with_conn(|conn| {
            let room = load_room_conn(conn, group_id)?;
            let mut stmt = conn
                .prepare_cached(&format!(
                    "SELECT {MSG_SELECT_COLS}
                     FROM bot_group_room_messages
                     WHERE group_id = ?1 AND thread_id = '' AND sequence > ?2
                     ORDER BY sequence ASC LIMIT 120"
                ))
                .map_err(sql_err)?;
            let raw_rows = stmt
                .query_map(
                    params![group_id, room.summary_up_to_sequence],
                    parse_raw_msg_row,
                )
                .map_err(sql_err)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(sql_err)?;
            let ids: Vec<String> = raw_rows.iter().map(|r| r.1.clone()).collect();
            let mut turns_map = load_turns_for_messages(conn, &ids)?;
            let messages = raw_rows
                .into_iter()
                .map(|raw| {
                    let turns = turns_map.remove(&raw.1).unwrap_or_default();
                    hydrate_msg(raw, turns)
                })
                .collect();
            Ok((room, messages))
        })
    }

    pub fn record_group_turn_subagent(
        &self,
        seat_conversation_id: &str,
        subagent_conv_id: &str,
    ) -> Result<Option<String>, String> {
        if !super::group_mentions::is_bot_group_seat_conversation_id(seat_conversation_id) {
            return Ok(None);
        }
        self.with_conn(|conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(sql_err)?;
            let row: Option<(String, String, String)> = tx
                .query_row(
                    "SELECT operation_id, group_id, subagent_ids_json
                     FROM bot_group_room_turns
                     WHERE conversation_id = ?1 AND status IN ('running','pending','waiting_peer')
                     ORDER BY created_at DESC LIMIT 1",
                    params![seat_conversation_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()
                .map_err(sql_err)?;
            let Some((op_id, group_id, raw_ids)) = row else {
                tx.commit().map_err(sql_err)?;
                return Ok(None);
            };
            let mut ids: Vec<String> = serde_json::from_str(&raw_ids).unwrap_or_default();
            if !ids.iter().any(|s| s == subagent_conv_id) {
                ids.push(subagent_conv_id.to_string());
                tx.execute(
                    "UPDATE bot_group_room_turns SET subagent_ids_json = ?1 WHERE operation_id = ?2",
                    params![serde_json::to_string(&ids).map_err(sql_err)?, op_id],
                )
                .map_err(sql_err)?;
            }
            tx.commit().map_err(sql_err)?;
            Ok(Some(group_id))
        })
    }

    pub fn update_remote_group_turn_state(
        &self,
        operation_id: &str,
        state: BotGroupTurnRemoteState,
        error: Option<&str>,
    ) -> Result<Option<String>, String> {
        self.with_conn(|conn| {
            let group_id: Option<String> = conn
                .query_row(
                    "SELECT group_id FROM bot_group_room_turns WHERE operation_id = ?1",
                    params![operation_id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(sql_err)?;
            if group_id.is_some() {
                let status_override = match state {
                    BotGroupTurnRemoteState::Sending | BotGroupTurnRemoteState::Sent => {
                        Some(BotGroupTurnStatus::Running)
                    }
                    BotGroupTurnRemoteState::Failed => Some(BotGroupTurnStatus::Failed),
                    BotGroupTurnRemoteState::Unknown => None,
                };
                conn.execute(
                    "UPDATE bot_group_room_turns
                     SET remote_state = ?1,
                         status = COALESCE(?2, status),
                         error = COALESCE(?3, error),
                         completed_at = CASE WHEN ?2 = 'failed' THEN COALESCE(completed_at, ?4) ELSE completed_at END
                     WHERE operation_id = ?5 AND status NOT IN ('completed','revoked','stopped')",
                    params![
                        state.as_str(),
                        status_override.map(BotGroupTurnStatus::as_str),
                        error,
                        now_secs(),
                        operation_id,
                    ],
                )
                .map_err(sql_err)?;
            }
            Ok(group_id)
        })
    }

    pub fn query_group_history(
        &self,
        caller_conversation_id: &str,
        before_sequence: Option<i64>,
        limit: Option<usize>,
        query: Option<&str>,
        message_id: Option<&str>,
        offset: Option<usize>,
    ) -> Result<Value, String> {
        let binding = self
            .find_group_seat_by_conversation(caller_conversation_id)?
            .ok_or_else(|| {
                "当前会话不在任何活跃群聊席位中，无法调用 bot_group_history".to_string()
            })?;
        self.with_conn(|conn| {
            if let Some(mid) = message_id.map(str::trim).filter(|s| !s.is_empty()) {
                let msg = load_message_conn(conn, mid)?
                    .ok_or_else(|| format!("未找到消息 `{mid}`"))?;
                if msg.group_id != binding.room.id || msg.thread_id != binding.thread_id {
                    return Err("只能读取当前群聊与当前子话题内的历史消息".into());
                }
                let mut parts = Vec::new();
                if !msg.text.trim().is_empty() {
                    let who = match &msg.author {
                        BotGroupAuthor::Owner => "主人".to_string(),
                        BotGroupAuthor::Bot { name, .. } => format!("@{name}"),
                    };
                    parts.push(format!("[{who}]:\n{}", msg.text));
                }
                for turn in &msg.turns {
                    if turn.status == BotGroupTurnStatus::Completed && !turn.quiet {
                        if let Some(ref reply) = turn.reply {
                            if !reply.trim().is_empty() {
                                parts.push(format!("[@{}]:\n{}", turn.bot_name, reply));
                            }
                        }
                        if let Some(ref peer) = turn.peer_answer {
                            if !peer.trim().is_empty() {
                                parts.push(format!("[@{} (结构化答复)]:\n{}", turn.bot_name, peer));
                            }
                        }
                    }
                }
                let full = parts.join("\n\n---\n\n");
                let chars: Vec<char> = full.chars().collect();
                let total_chars = chars.len();
                let start = offset.unwrap_or(0).min(total_chars);
                let chunk_len = 12_000usize;
                let end = (start + chunk_len).min(total_chars);
                let slice: String = chars[start..end].iter().collect();
                return Ok(json!({
                    "groupId": binding.room.id,
                    "threadId": binding.thread_id,
                    "messageId": msg.id,
                    "sequence": msg.sequence,
                    "totalChars": total_chars,
                    "offset": start,
                    "nextOffset": end,
                    "hasMore": end < total_chars,
                    "content": slice,
                }));
            }

            let limit = limit.unwrap_or(20).clamp(1, 50);
            let q_lower = query
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_lowercase);
            let fetch_n = if q_lower.is_some() { 100 } else { limit };
            let (mut msgs, has_earlier) = load_room_messages_conn(
                conn,
                &binding.room.id,
                binding.thread_id.as_deref(),
                before_sequence,
                fetch_n,
            )?;
            if let Some(ref needle) = q_lower {
                msgs.retain(|m| {
                    m.text.to_lowercase().contains(needle)
                        || m.turns.iter().any(|t| {
                            t.status == BotGroupTurnStatus::Completed
                                && (t
                                    .reply
                                    .as_deref()
                                    .is_some_and(|r| r.to_lowercase().contains(needle))
                                    || t.peer_answer
                                        .as_deref()
                                        .is_some_and(|a| a.to_lowercase().contains(needle)))
                        })
                });
                if msgs.len() > limit {
                    let drop_count = msgs.len() - limit;
                    msgs.drain(0..drop_count);
                }
            }
            let items: Vec<Value> = msgs
                .into_iter()
                .map(|m| {
                    let replies: Vec<Value> = m
                        .turns
                        .into_iter()
                        .filter(|t| t.status == BotGroupTurnStatus::Completed && !t.quiet)
                        .map(|t| {
                            json!({
                                "botId": t.bot_id,
                                "botName": t.bot_name,
                                "reply": t.reply.as_deref().map(|r| truncate_utf8_tail(r, 4_000)),
                                "peerAnswer": t.peer_answer.as_deref().map(|a| truncate_utf8_tail(a, 2_000)),
                            })
                        })
                        .collect();
                    json!({
                        "sequence": m.sequence,
                        "messageId": m.id,
                        "author": m.author,
                        "text": truncate_utf8_tail(&m.text, 4_000),
                        "createdAt": m.created_at,
                        "replies": replies,
                    })
                })
                .collect();
            Ok(json!({
                "groupId": binding.room.id,
                "threadId": binding.thread_id,
                "hasEarlier": has_earlier,
                "messages": items,
            }))
        })
    }

    pub fn reorder_group_rooms(&self, ordered_ids: &[String]) -> Result<(), String> {
        self.with_conn(|conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(sql_err)?;
            let existing_ids: Vec<String> = {
                let mut stmt = tx
                    .prepare(
                        "SELECT id FROM bot_group_rooms
                         ORDER BY sidebar_order ASC, created_at DESC",
                    )
                    .map_err(sql_err)?;
                let rows = stmt
                    .query_map([], |r| r.get::<_, String>(0))
                    .map_err(sql_err)?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(sql_err)?;
                rows
            };
            if existing_ids.is_empty() {
                tx.commit().map_err(sql_err)?;
                return Ok(());
            }
            let existing_set: std::collections::HashSet<&str> =
                existing_ids.iter().map(String::as_str).collect();
            let mut mentioned = std::collections::HashSet::new();
            let mut final_ids = Vec::with_capacity(existing_ids.len());
            for raw in ordered_ids {
                let id = raw.trim();
                if existing_set.contains(id) && mentioned.insert(id.to_string()) {
                    final_ids.push(id.to_string());
                }
            }
            for id in existing_ids {
                if !mentioned.contains(&id) {
                    final_ids.push(id);
                }
            }
            for (index, id) in final_ids.iter().enumerate() {
                tx.execute(
                    "UPDATE bot_group_rooms SET sidebar_order = ?1 WHERE id = ?2",
                    params![index as i64, id],
                )
                .map_err(sql_err)?;
            }
            tx.commit().map_err(sql_err)
        })
    }

    pub fn create_group_thread(
        &self,
        group_id: &str,
        title: Option<&str>,
        mut allocate_seat_conv: impl FnMut(&str) -> String,
    ) -> Result<(BotGroupRoom, BotGroupThread), String> {
        let clean_title = title.and_then(cut_thread_title);
        self.with_conn(|conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(sql_err)?;
            let mut room = load_room_conn(&tx, group_id)?;
            if room.members.is_empty() {
                return Err("群聊暂无在席成员，无法新建子话题".into());
            }
            let members: Vec<BotGroupMemberSeat> = room
                .members
                .iter()
                .map(|m| BotGroupMemberSeat {
                    bot_id: m.bot_id.clone(),
                    conversation_id: allocate_seat_conv(&m.bot_id),
                    stopped_through_sequence: 0,
                })
                .collect();
            let thread = BotGroupThread {
                id: format!("{BOT_GROUP_THREAD_PREFIX}{}", Uuid::new_v4().simple()),
                title: clean_title,
                source_message_id: None,
                created_at: now_secs(),
                members,
                former_conversation_ids: Vec::new(),
            };
            room.threads.push(thread.clone());
            room.revision += 1;
            room.updated_at = now_secs();
            save_room_conn(&tx, &room)?;
            tx.commit().map_err(sql_err)?;
            Ok((room, thread))
        })
    }

    /// Forks a new sub-thread anchored to `source_message_id`, seeding an anchor context message
    /// so members in the forked thread immediately see the source message they are branching from.
    pub fn fork_group_thread(
        &self,
        group_id: &str,
        source_message_id: &str,
        title: Option<&str>,
        mut allocate_seat_conv: impl FnMut(&str) -> String,
    ) -> Result<(BotGroupRoom, BotGroupThread), String> {
        let source_mid = source_message_id.trim();
        if source_mid.is_empty() {
            return Err("source_message_id 不能为空".into());
        }
        self.with_conn(|conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(sql_err)?;
            let mut room = load_room_conn(&tx, group_id)?;
            if room.members.is_empty() {
                return Err("群聊暂无在席成员，无法分叉子话题".into());
            }
            let src_msg = load_message_conn(&tx, source_mid)?
                .filter(|m| m.group_id == group_id)
                .ok_or_else(|| "源消息不存在或不属于当前群聊".to_string())?;
            let derived_title = title
                .and_then(cut_thread_title)
                .or_else(|| cut_thread_title(&src_msg.text));
            let members: Vec<BotGroupMemberSeat> = room
                .members
                .iter()
                .map(|m| BotGroupMemberSeat {
                    bot_id: m.bot_id.clone(),
                    conversation_id: allocate_seat_conv(&m.bot_id),
                    stopped_through_sequence: 0,
                })
                .collect();
            let now = now_secs();
            let thread = BotGroupThread {
                id: format!("{BOT_GROUP_THREAD_PREFIX}{}", Uuid::new_v4().simple()),
                title: derived_title,
                source_message_id: Some(src_msg.id.clone()),
                created_at: now,
                members,
                former_conversation_ids: Vec::new(),
            };
            room.threads.push(thread.clone());
            room.revision += 1;
            room.updated_at = now;
            save_room_conn(&tx, &room)?;

            // Insert a silent seed context message in the forked thread preserving the source excerpt.
            let mut seed_lines = Vec::new();
            if !src_msg.text.trim().is_empty() {
                seed_lines.push(format!(
                    "原消息：{}",
                    truncate_utf8_tail(&src_msg.text, 2_000)
                ));
            }
            for t in &src_msg.turns {
                if t.status == BotGroupTurnStatus::Completed && !t.quiet {
                    if let Some(ref r) = t.reply {
                        seed_lines.push(format!(
                            "@{} 回复：{}",
                            t.bot_name,
                            truncate_utf8_tail(r, 2_000)
                        ));
                    }
                }
            }
            let seed_text = if seed_lines.is_empty() {
                format!("从此消息（`{}`）分叉的新子话题", src_msg.id)
            } else {
                format!("分叉上下文锚点：\n{}", seed_lines.join("\n\n"))
            };
            let seed_msg_id = format!("fork_seed_{}", Uuid::new_v4().simple());
            let seed_kind = BotGroupMessageKind::CrossChatBrief {
                source_conversation_id: src_msg.id.clone(),
                source_title: Some("分叉源消息".to_string()),
                note: true,
            };
            let seed_prov = BotGroupProvenance {
                triggered_by: "owner".to_string(),
                source_conversation_id: None,
                source_title: None,
                schedule_task_id: None,
                automation_id: None,
                note: true,
            };
            tx.execute(
                "INSERT INTO bot_group_room_messages (
                    id, group_id, thread_id, author_json, kind_json, text,
                    root_request_id, root_sequence, hop, created_at,
                    attachments_json, quote_json, provenance_json, dispatch_floor_sequence
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0, 0, ?8, '[]', NULL, ?9, 0)",
                params![
                    seed_msg_id,
                    room.id,
                    thread.id,
                    serde_json::to_string(&BotGroupAuthor::Owner).map_err(sql_err)?,
                    serde_json::to_string(&seed_kind).map_err(sql_err)?,
                    seed_text,
                    seed_msg_id,
                    now,
                    serde_json::to_string(&seed_prov).map_err(sql_err)?,
                ],
            )
            .map_err(sql_err)?;
            let seq = tx.last_insert_rowid();
            tx.execute(
                "UPDATE bot_group_room_messages SET root_sequence = ?1 WHERE sequence = ?1",
                params![seq],
            )
            .map_err(sql_err)?;
            tx.commit().map_err(sql_err)?;
            Ok((room, thread))
        })
    }

    pub fn rename_group_thread(
        &self,
        group_id: &str,
        thread_id: &str,
        title: &str,
    ) -> Result<BotGroupRoom, String> {
        let clean = cut_thread_title(title).ok_or_else(|| "子话题名称不能为空".to_string())?;
        self.with_conn(|conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(sql_err)?;
            let mut room = load_room_conn(&tx, group_id)?;
            let thread = room
                .threads
                .iter_mut()
                .find(|t| t.id == thread_id)
                .ok_or_else(|| "群子话题不存在".to_string())?;
            thread.title = Some(clean);
            room.revision += 1;
            room.updated_at = now_secs();
            save_room_conn(&tx, &room)?;
            tx.commit().map_err(sql_err)?;
            Ok(room)
        })
    }

    pub fn delete_group_thread(
        &self,
        group_id: &str,
        thread_id: &str,
    ) -> Result<(BotGroupRoom, Vec<String>), String> {
        self.with_conn(|conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(sql_err)?;
            let mut room = load_room_conn(&tx, group_id)?;
            let pos = room
                .threads
                .iter()
                .position(|t| t.id == thread_id)
                .ok_or_else(|| "群子话题不存在".to_string())?;
            let removed = room.threads.remove(pos);
            let mut conv_ids: Vec<String> = removed
                .members
                .into_iter()
                .map(|m| m.conversation_id)
                .collect();
            for old in removed.former_conversation_ids {
                if !conv_ids.contains(&old) {
                    conv_ids.push(old);
                }
            }
            tx.execute(
                "DELETE FROM bot_group_room_messages WHERE group_id = ?1 AND thread_id = ?2",
                params![group_id, thread_id],
            )
            .map_err(sql_err)?;
            purge_group_operation_keys_for_callers(&tx, None, &conv_ids)?;
            room.revision += 1;
            room.updated_at = now_secs();
            save_room_conn(&tx, &room)?;
            tx.commit().map_err(sql_err)?;
            Ok((room, conv_ids))
        })
    }

    pub fn delete_group_room(&self, group_id: &str) -> Result<Vec<String>, String> {
        self.with_conn(|conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(sql_err)?;
            let room = load_room_conn(&tx, group_id)?;
            let conv_ids = room.all_conversation_ids();
            tx.execute(
                "DELETE FROM bot_group_rooms WHERE id = ?1",
                params![group_id],
            )
            .map_err(sql_err)?;
            purge_group_operation_keys_for_callers(&tx, Some(group_id), &conv_ids)?;
            tx.commit().map_err(sql_err)?;
            Ok(conv_ids)
        })
    }

    /// Retires a deleted Bot from every group room and thread; dissolves any group room left with
    /// fewer than 2 active members so zombie groups never remain in the database or sidebar.
    pub fn remove_bot_from_all_group_rooms(
        &self,
        bot_id: &str,
    ) -> Result<RemovedBotGroupCleanup, String> {
        self.with_conn(|conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(sql_err)?;
            let mut stmt = tx
                .prepare(&format!("SELECT {ROOM_SELECT_COLS} FROM bot_group_rooms r"))
                .map_err(sql_err)?;
            let rooms = stmt
                .query_map([], decode_room_row)
                .map_err(sql_err)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(sql_err)?;
            drop(stmt);

            let mut cleanup = RemovedBotGroupCleanup::default();
            let now = now_secs();
            for mut room in rooms {
                let mut touched = false;
                let mut room_retired: Vec<String> = Vec::new();
                room.members.retain(|m| {
                    if m.bot_id == bot_id {
                        touched = true;
                        room_retired.push(m.conversation_id.clone());
                        if !room.former_conversation_ids.contains(&m.conversation_id) {
                            room.former_conversation_ids.push(m.conversation_id.clone());
                        }
                        false
                    } else {
                        true
                    }
                });
                for thread in &mut room.threads {
                    thread.members.retain(|m| {
                        if m.bot_id == bot_id {
                            touched = true;
                            room_retired.push(m.conversation_id.clone());
                            if !thread
                                .former_conversation_ids
                                .contains(&m.conversation_id)
                            {
                                thread
                                    .former_conversation_ids
                                    .push(m.conversation_id.clone());
                            }
                            false
                        } else {
                            true
                        }
                    });
                }
                if touched {
                    cleanup.affected_group_ids.push(room.id.clone());
                    if room.members.len() + room.remote_members.len() < 2 || room.members.is_empty() {
                        // Dissolve zombie group (< 2 active members) and retire every seat conversation.
                        for cid in room.all_conversation_ids() {
                            if !room_retired.contains(&cid) {
                                room_retired.push(cid);
                            }
                        }
                        tx.execute(
                            "DELETE FROM bot_group_rooms WHERE id = ?1",
                            params![room.id],
                        )
                        .map_err(sql_err)?;
                        purge_group_operation_keys_for_callers(
                            &tx,
                            Some(&room.id),
                            &room_retired,
                        )?;
                        cleanup.dissolved_group_ids.push(room.id.clone());
                    } else {
                        if let BotGroupReplyMode::Bot {
                            bot_id: ref default_id,
                        } = room.reply_mode
                        {
                            if default_id == bot_id {
                                room.reply_mode = BotGroupReplyMode::Mentions;
                            }
                        }
                        purge_group_operation_keys_for_callers(&tx, None, &room_retired)?;
                        room.revision += 1;
                        room.updated_at = now;
                        save_room_conn(&tx, &room)?;
                    }
                    for cid in room_retired {
                        if !cleanup.retired_conversations.contains(&cid) {
                            cleanup.retired_conversations.push(cid);
                        }
                    }
                }
            }
            for cid in &cleanup.retired_conversations {
                tx.execute(
                    "UPDATE bot_group_room_turns
                     SET status = 'revoked', completed_at = COALESCE(completed_at, ?1)
                     WHERE conversation_id = ?2 AND status IN ('pending','waiting_paused','waiting_peer','running')",
                    params![now, cid],
                )
                .map_err(sql_err)?;
            }
            tx.commit().map_err(sql_err)?;
            Ok(cleanup)
        })
    }

    pub fn read_group_room_page(
        &self,
        group_id: &str,
        thread_id: Option<&str>,
        before_sequence: Option<i64>,
        limit: Option<usize>,
    ) -> Result<BotGroupTranscriptPage, String> {
        self.with_conn(|conn| {
            let room = load_room_conn(conn, group_id)?;
            let _ = room.active_members(thread_id)?;
            let (messages, has_earlier) = load_room_messages_conn(
                conn,
                group_id,
                thread_id,
                before_sequence,
                limit.unwrap_or(40),
            )?;
            Ok(BotGroupTranscriptPage {
                room,
                messages,
                has_earlier,
                task_waits: Vec::new(),
            })
        })
    }

    pub fn commit_owner_group_post(
        &self,
        input: BotGroupSendInput,
    ) -> Result<(BotGroupMessage, Vec<PreparedGroupTurnDelivery>), String> {
        self.commit_owner_group_post_with_attachments(input, Vec::new())
    }

    pub fn commit_owner_group_post_with_attachments(
        &self,
        input: BotGroupSendInput,
        attachments: Vec<BotGroupAttachment>,
    ) -> Result<(BotGroupMessage, Vec<PreparedGroupTurnDelivery>), String> {
        let trimmed_text = input.text.trim();
        if trimmed_text.is_empty() && attachments.is_empty() {
            return Err("发送内容不能为空".into());
        }
        if trimmed_text.chars().count() > 12_000 {
            return Err("群聊单条消息不能超过 12,000 个字符".into());
        }
        let message_id = input.message_id.trim();
        if message_id.is_empty() || message_id.len() > 128 {
            return Err("无效的消息 ID".into());
        }
        let op_key = normalize_operation_key(input.operation_key.as_deref())?;
        let tid_norm = normalize_thread_id(input.thread_id.as_deref());
        let post_payload_hash = payload_fingerprint(&json!({
            "group_id": input.group_id,
            "thread_id": tid_norm,
            "text": trimmed_text,
            "attachments": attachments.iter().map(|a| &a.name).collect::<Vec<_>>(),
        }));
        let all_bots = self.list_bots();

        self.with_conn(|conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(sql_err)?;

            if let Some(key) = op_key {
                if let Some(stored_receipt) = lookup_group_operation_key(
                    &tx,
                    "owner_post",
                    &input.group_id,
                    key,
                    &post_payload_hash,
                )? {
                    let existing_id: String =
                        serde_json::from_str(&stored_receipt).map_err(sql_err)?;
                    if let Some(existing) = load_message_conn(&tx, &existing_id)? {
                        return Ok((existing, Vec::new()));
                    }
                }
            }

            if let Some(existing) = load_message_conn(&tx, message_id)? {
                if existing.group_id != input.group_id
                    || existing.thread_id.as_deref() != tid_norm
                    || existing.text != trimmed_text
                {
                    return Err("消息 ID 已被不同的群聊请求占用".into());
                }
                return Ok((existing, Vec::new()));
            }

            let mut room = load_room_conn(&tx, &input.group_id)?;
            if room.archived {
                return Err("该群聊已归档，请先恢复后再发送消息".into());
            }
            if room.revision != input.revision {
                return Err("群聊成员或回复模式刚刚发生变更，已为你刷新，请再次点击发送".into());
            }
            let seats = room.active_members(input.thread_id.as_deref())?.to_vec();
            if seats.is_empty() && room.remote_members.is_empty() {
                return Err("当前群聊暂无在席成员".into());
            }

            let named_members = build_named_members(&room, &seats, &all_bots);
            let mut reach = resolve_owner_post_reach_checked(
                trimmed_text,
                &named_members,
                &room.reply_mode,
                !attachments.is_empty(),
            )?;

            // Deterministic Quote Follow-up fast path: if the owner quoted a specific member's
            // message without explicitly @mentioning someone else (and not /compact), route
            // directly to the quoted member!
            if !reach.addressed_explicitly && reach.compact_command.is_none() {
                if let Some(quoted_bot_id) = input
                    .quote
                    .as_ref()
                    .and_then(|q| q.bot_id.as_deref())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    if named_members.iter().any(|m| m.id == quoted_bot_id) {
                        reach.target_bot_ids = vec![quoted_bot_id.to_string()];
                    }
                }
            }

            let is_compact = reach.compact_command.is_some();
            let compact_instructions = reach.compact_command.clone().flatten();

            let (recent, _) =
                load_room_messages_conn(&tx, &room.id, input.thread_id.as_deref(), None, 60)?;
            let dispatch_floor_seq = latest_room_sequence_conn(&tx, &room.id, input.thread_id.as_deref())?;

            let now = now_secs();
            let tid_opt = normalize_thread_id(input.thread_id.as_deref()).map(str::to_string);
            let tid_db = thread_db_key(input.thread_id.as_deref());
            let author = BotGroupAuthor::Owner;
            let kind = BotGroupMessageKind::OwnerPost {
                compact_instructions: reach.compact_command.clone(),
            };
            let provenance = BotGroupProvenance {
                triggered_by: "owner".to_string(),
                source_conversation_id: None,
                source_title: None,
                schedule_task_id: None,
                automation_id: None,
                note: false,
            };

            tx.execute(
                "INSERT INTO bot_group_room_messages (
                    id, group_id, thread_id, author_json, kind_json, text,
                    root_request_id, root_sequence, hop, created_at,
                    attachments_json, quote_json, provenance_json, dispatch_floor_sequence
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0, 0, ?8, ?9, ?10, ?11, ?12)",
                params![
                    message_id,
                    room.id,
                    tid_db,
                    serde_json::to_string(&author).map_err(sql_err)?,
                    serde_json::to_string(&kind).map_err(sql_err)?,
                    trimmed_text,
                    message_id,
                    now,
                    serde_json::to_string(&attachments).map_err(sql_err)?,
                    input
                        .quote
                        .as_ref()
                        .map(serde_json::to_string)
                        .transpose()
                        .map_err(sql_err)?,
                    serde_json::to_string(&provenance).map_err(sql_err)?,
                    dispatch_floor_seq,
                ],
            )
            .map_err(sql_err)?;
            let seq = tx.last_insert_rowid();
            tx.execute(
                "UPDATE bot_group_room_messages SET root_sequence = ?1 WHERE sequence = ?1",
                params![seq],
            )
            .map_err(sql_err)?;

            let room_title = room.display_title(tid_opt.as_deref());
            let roster_facts = self.build_roster_facts(&room, &seats, &all_bots);
            let stopped_tasks = collect_stopped_tasks(&recent);
            let group_mem = self.read_group_memory_if_isolated(&room);
            let lead_id = match &room.reply_mode {
                BotGroupReplyMode::Bot { bot_id } => Some(bot_id.as_str()),
                _ => None,
            };
            let is_parallel_fanout = reach.target_bot_ids.len() > 1;
            let mut deliveries = Vec::with_capacity(reach.target_bot_ids.len());

            for (order, target_bot_id) in reach.target_bot_ids.iter().enumerate() {
                let parallel_siblings: Vec<String> = if is_parallel_fanout {
                    reach
                        .target_bot_ids
                        .iter()
                        .filter(|other| *other != target_bot_id)
                        .filter_map(|other| {
                            named_members
                                .iter()
                                .find(|m| &m.id == other)
                                .map(|m| m.name.clone())
                        })
                        .collect()
                } else {
                    Vec::new()
                };

                if let Some(remote) = room
                    .remote_members
                    .iter()
                    .find(|r| &r.member_key == target_bot_id)
                {
                    if is_compact {
                        continue;
                    }
                    let operation_id = format!("{BOT_GROUP_OP_PREFIX}{}", Uuid::new_v4().simple());
                    let dummy_seat = BotGroupMemberSeat {
                        bot_id: remote.member_key.clone(),
                        conversation_id: format!("remote_seat:{}", remote.member_key),
                        stopped_through_sequence: 0,
                    };
                    let ctx_json = build_incremental_context_json(
                        &recent,
                        &dummy_seat,
                        None,
                        MAX_QUOTED_HISTORY_BYTES,
                        Some(dispatch_floor_seq),
                        is_parallel_fanout.then_some(message_id),
                        room.summary_up_to_sequence,
                    );
                    let prompt = format_group_context_packet(&GroupContextPacketInput {
                        room_title: &room_title,
                        bot_id: &remote.member_key,
                        bot_name: &remote.bot_name,
                        instructions: room.instructions.as_deref(),
                        folders: &[],
                        isolated_memory: room.isolated_memory,
                        roster: &roster_facts,
                        parallel_siblings: &parallel_siblings,
                        stopped_tasks: &stopped_tasks,
                        group_memory_md: group_mem.as_deref(),
                        summary_text: room.summary_text.as_deref(),
                        summary_up_to_sequence: room.summary_up_to_sequence,
                        context_json: &ctx_json,
                        provenance: Some(&provenance),
                        quote: input.quote.as_ref(),
                        attachments: &attachments,
                        headline: "主人在群聊中发言",
                        post_id: message_id,
                        post_body: trimmed_text,
                        is_lead: lead_id == Some(remote.member_key.as_str()),
                    });
                    let avatar = remote.avatar.clone().unwrap_or_default();
                    tx.execute(
                        "INSERT INTO bot_group_room_turns (
                            operation_id, message_id, group_id, thread_id, turn_order,
                            bot_id, bot_name, avatar_json, color, conversation_id,
                            status, prompt, created_at, remote_state, remote_env_id, remote_env_label
                         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 'pending', ?11, ?12, 'sending', ?13, ?14)",
                        params![
                            operation_id,
                            message_id,
                            room.id,
                            tid_db,
                            order as i64,
                            remote.member_key,
                            remote.bot_name,
                            serde_json::to_string(&avatar).map_err(sql_err)?,
                            remote.color,
                            dummy_seat.conversation_id,
                            prompt,
                            now,
                            remote.environment_id,
                            remote.environment_label,
                        ],
                    )
                    .map_err(sql_err)?;
                    deliveries.push(PreparedGroupTurnDelivery {
                        group_id: room.id.clone(),
                        thread_id: tid_opt.clone(),
                        message_id: message_id.to_string(),
                        operation_id,
                        bot_id: remote.member_key.clone(),
                        conversation_id: dummy_seat.conversation_id,
                        prompt,
                        is_compact: false,
                        compact_instructions: None,
                        waiting_paused: false,
                        attachments: attachments.clone(),
                        is_remote: true,
                        remote_environment_id: Some(remote.environment_id.clone()),
                        remote_bot_id: Some(remote.bot_id.clone()),
                        root_request_id: message_id.to_string(),
                    });
                    continue;
                }

                let Some(bot) = all_bots.iter().find(|b| &b.id == target_bot_id) else {
                    continue;
                };
                let Some(seat) = seats.iter().find(|s| &s.bot_id == target_bot_id) else {
                    continue;
                };
                let operation_id = format!("{BOT_GROUP_OP_PREFIX}{}", Uuid::new_v4().simple());
                let prompt = if is_compact {
                    match compact_instructions.as_deref() {
                        Some(inst) => format!("/compact {inst}"),
                        None => "/compact".to_string(),
                    }
                } else {
                    let ctx_json = build_incremental_context_json(
                        &recent,
                        seat,
                        None,
                        MAX_QUOTED_HISTORY_BYTES,
                        Some(dispatch_floor_seq),
                        is_parallel_fanout.then_some(message_id),
                        room.summary_up_to_sequence,
                    );
                    format_group_context_packet(&GroupContextPacketInput {
                        room_title: &room_title,
                        bot_id: &bot.id,
                        bot_name: &bot.name,
                        instructions: room.instructions.as_deref(),
                        folders: &room.folders,
                        isolated_memory: room.isolated_memory,
                        roster: &roster_facts,
                        parallel_siblings: &parallel_siblings,
                        stopped_tasks: &stopped_tasks,
                        group_memory_md: group_mem.as_deref(),
                        summary_text: room.summary_text.as_deref(),
                        summary_up_to_sequence: room.summary_up_to_sequence,
                        context_json: &ctx_json,
                        provenance: Some(&provenance),
                        quote: input.quote.as_ref(),
                        attachments: &attachments,
                        headline: "主人在群聊中发言",
                        post_id: message_id,
                        post_body: trimmed_text,
                        is_lead: lead_id == Some(bot.id.as_str()),
                    })
                };
                let waiting_paused = bot.paused;
                let status = if waiting_paused {
                    BotGroupTurnStatus::WaitingPaused
                } else {
                    BotGroupTurnStatus::Pending
                };
                tx.execute(
                    "INSERT INTO bot_group_room_turns (
                        operation_id, message_id, group_id, thread_id, turn_order,
                        bot_id, bot_name, avatar_json, color, conversation_id,
                        status, prompt, created_at
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
                    params![
                        operation_id,
                        message_id,
                        room.id,
                        tid_db,
                        order as i64,
                        bot.id,
                        bot.name,
                        serde_json::to_string(&bot.avatar).map_err(sql_err)?,
                        bot.color,
                        seat.conversation_id,
                        status.as_str(),
                        prompt,
                        now,
                    ],
                )
                .map_err(sql_err)?;

                deliveries.push(PreparedGroupTurnDelivery {
                    group_id: room.id.clone(),
                    thread_id: tid_opt.clone(),
                    message_id: message_id.to_string(),
                    operation_id,
                    bot_id: bot.id.clone(),
                    conversation_id: seat.conversation_id.clone(),
                    prompt,
                    is_compact,
                    compact_instructions: compact_instructions.clone(),
                    waiting_paused,
                    attachments: attachments.clone(),
                    is_remote: false,
                    remote_environment_id: None,
                    remote_bot_id: None,
                    root_request_id: message_id.to_string(),
                });
            }

            if !is_compact {
                if let Some(ref tid) = tid_opt {
                    if let Some(thread) = room.threads.iter_mut().find(|t| &t.id == tid) {
                        if thread.title.is_none() {
                            thread.title = cut_thread_title(trimmed_text);
                        }
                    }
                }
                let preview = if trimmed_text.is_empty() && !attachments.is_empty() {
                    format!("[附件 {} 项]", attachments.len())
                } else {
                    latest_preview_text(trimmed_text)
                };
                room.latest = Some(BotGroupLatest {
                    author_name: None,
                    text: preview,
                    at: now,
                });
                room.last_read_sequence = room.last_read_sequence.max(seq);
                room.latest_sequence = room.latest_sequence.max(seq);
                room.updated_at = now;
                save_room_conn(&tx, &room)?;
            }

            let saved = load_message_conn(&tx, message_id)?
                .ok_or_else(|| "读取刚保存的群消息失败".to_string())?;
            if let Some(key) = op_key {
                record_group_operation_key(
                    &tx,
                    "owner_post",
                    &input.group_id,
                    key,
                    &post_payload_hash,
                    &serde_json::to_string(message_id).map_err(sql_err)?,
                    now,
                )?;
            }
            tx.commit().map_err(sql_err)?;
            Ok((saved, deliveries))
        })
    }

    /// Cross-chat bridge (`send_to_group` / UI "Send to group"): posts a brief from another
    /// conversation into a group room. When `note == true`, writes a silent briefing without
    /// waking members; otherwise registers a return hook so the originating conversation receives
    /// the settled result automatically once the group root task completes.
    #[allow(clippy::too_many_arguments)]
    pub fn commit_cross_chat_group_send(
        &self,
        group_id: &str,
        thread_id: Option<&str>,
        source_conversation_id: &str,
        source_title: Option<&str>,
        brief: &str,
        recipients: Option<&[String]>,
        note: bool,
        attachments: Vec<BotGroupAttachment>,
    ) -> Result<(BotGroupMessage, Vec<PreparedGroupTurnDelivery>), String> {
        let trimmed = brief.trim();
        if trimmed.is_empty() && attachments.is_empty() {
            return Err("发送到群聊的内容不能为空".into());
        }
        let all_bots = self.list_bots();
        self.with_conn(|conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(sql_err)?;
            let mut room = load_room_conn(&tx, group_id)?;
            if room.archived {
                return Err("目标群聊已归档，无法发送任务".into());
            }
            let tid_opt = normalize_thread_id(thread_id).map(str::to_string);
            let tid_db = thread_db_key(thread_id);
            let seats = room.active_members(tid_opt.as_deref())?.to_vec();
            let named_members = build_named_members(&room, &seats, &all_bots);

            let target_ids: Vec<String> = if note {
                Vec::new()
            } else if let Some(explicit) = recipients.filter(|r| !r.is_empty()) {
                let mut ids = Vec::new();
                for needle in explicit {
                    let n = needle.trim();
                    let matched = named_members.iter().find(|m| {
                        m.id == n
                            || m.name.eq_ignore_ascii_case(n)
                            || m.slug.as_deref().is_some_and(|s| s.eq_ignore_ascii_case(n))
                    });
                    if let Some(member) = matched {
                        if !ids.contains(&member.id) {
                            ids.push(member.id.clone());
                        }
                    }
                }
                if ids.is_empty() {
                    return Err("指定的群成员不在当前群聊中".into());
                }
                ids
            } else {
                let reach = resolve_owner_post_reach_checked(
                    trimmed,
                    &named_members,
                    &room.reply_mode,
                    !attachments.is_empty(),
                )?;
                if reach.target_bot_ids.is_empty() {
                    // For Mentions-only room when cross-chat omits recipients, wake first member.
                    seats
                        .first()
                        .map(|s| vec![s.bot_id.clone()])
                        .unwrap_or_default()
                } else {
                    reach.target_bot_ids
                }
            };

            let (recent, _) = load_room_messages_conn(&tx, &room.id, tid_opt.as_deref(), None, 60)?;
            let dispatch_floor_seq = latest_room_sequence_conn(&tx, &room.id, tid_opt.as_deref())?;
            let now = now_secs();
            let message_id = format!("gxchat_{}", Uuid::new_v4().simple());
            let author = BotGroupAuthor::Owner;
            let kind = BotGroupMessageKind::CrossChatBrief {
                source_conversation_id: source_conversation_id.to_string(),
                source_title: source_title.map(str::to_string),
                note,
            };
            let provenance = BotGroupProvenance {
                triggered_by: "cross_chat".to_string(),
                source_conversation_id: Some(source_conversation_id.to_string()),
                source_title: source_title.map(str::to_string),
                schedule_task_id: None,
                automation_id: None,
                note,
            };
            tx.execute(
                "INSERT INTO bot_group_room_messages (
                    id, group_id, thread_id, author_json, kind_json, text,
                    root_request_id, root_sequence, hop, created_at,
                    attachments_json, quote_json, provenance_json, dispatch_floor_sequence
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0, 0, ?8, ?9, NULL, ?10, ?11)",
                params![
                    message_id,
                    room.id,
                    tid_db,
                    serde_json::to_string(&author).map_err(sql_err)?,
                    serde_json::to_string(&kind).map_err(sql_err)?,
                    trimmed,
                    message_id,
                    now,
                    serde_json::to_string(&attachments).map_err(sql_err)?,
                    serde_json::to_string(&provenance).map_err(sql_err)?,
                    dispatch_floor_seq,
                ],
            )
            .map_err(sql_err)?;
            let seq = tx.last_insert_rowid();
            tx.execute(
                "UPDATE bot_group_room_messages SET root_sequence = ?1 WHERE sequence = ?1",
                params![seq],
            )
            .map_err(sql_err)?;

            if !note && !target_ids.is_empty() {
                tx.execute(
                    "INSERT OR REPLACE INTO bot_group_cross_chat_returns (
                        root_request_id, group_id, thread_id, source_conversation_id, source_title, created_at, returned_at
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL)",
                    params![
                        message_id,
                        room.id,
                        tid_db,
                        source_conversation_id,
                        source_title,
                        now,
                    ],
                )
                .map_err(sql_err)?;
            }

            let room_title = room.display_title(tid_opt.as_deref());
            let roster_facts = self.build_roster_facts(&room, &seats, &all_bots);
            let stopped_tasks = collect_stopped_tasks(&recent);
            let group_mem = self.read_group_memory_if_isolated(&room);
            let lead_id = match &room.reply_mode {
                BotGroupReplyMode::Bot { bot_id } => Some(bot_id.as_str()),
                _ => None,
            };
            let is_parallel = target_ids.len() > 1;
            let headline = format!(
                "来自外部对话「{}」的群协作派发",
                source_title.unwrap_or(source_conversation_id)
            );
            let mut deliveries = Vec::new();
            for (order, target_bot_id) in target_ids.iter().enumerate() {
                let parallel_siblings: Vec<String> = if is_parallel {
                    target_ids
                        .iter()
                        .filter(|o| *o != target_bot_id)
                        .filter_map(|o| {
                            named_members.iter().find(|m| &m.id == o).map(|m| m.name.clone())
                        })
                        .collect()
                } else {
                    Vec::new()
                };
                let Some(bot) = all_bots.iter().find(|b| &b.id == target_bot_id) else {
                    continue;
                };
                let Some(seat) = seats.iter().find(|s| &s.bot_id == target_bot_id) else {
                    continue;
                };
                let operation_id = format!("{BOT_GROUP_OP_PREFIX}{}", Uuid::new_v4().simple());
                let ctx_json = build_incremental_context_json(
                    &recent,
                    seat,
                    None,
                    MAX_QUOTED_HISTORY_BYTES,
                    Some(dispatch_floor_seq),
                    is_parallel.then_some(message_id.as_str()),
                    room.summary_up_to_sequence,
                );
                let prompt = format_group_context_packet(&GroupContextPacketInput {
                    room_title: &room_title,
                    bot_id: &bot.id,
                    bot_name: &bot.name,
                    instructions: room.instructions.as_deref(),
                    folders: &room.folders,
                    isolated_memory: room.isolated_memory,
                    roster: &roster_facts,
                    parallel_siblings: &parallel_siblings,
                    stopped_tasks: &stopped_tasks,
                    group_memory_md: group_mem.as_deref(),
                    summary_text: room.summary_text.as_deref(),
                    summary_up_to_sequence: room.summary_up_to_sequence,
                    context_json: &ctx_json,
                    provenance: Some(&provenance),
                    quote: None,
                    attachments: &attachments,
                    headline: &headline,
                    post_id: &message_id,
                    post_body: trimmed,
                    is_lead: lead_id == Some(bot.id.as_str()),
                });
                let waiting_paused = bot.paused;
                let status = if waiting_paused {
                    BotGroupTurnStatus::WaitingPaused
                } else {
                    BotGroupTurnStatus::Pending
                };
                tx.execute(
                    "INSERT INTO bot_group_room_turns (
                        operation_id, message_id, group_id, thread_id, turn_order,
                        bot_id, bot_name, avatar_json, color, conversation_id,
                        status, prompt, created_at
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
                    params![
                        operation_id,
                        message_id,
                        room.id,
                        tid_db,
                        order as i64,
                        bot.id,
                        bot.name,
                        serde_json::to_string(&bot.avatar).map_err(sql_err)?,
                        bot.color,
                        seat.conversation_id,
                        status.as_str(),
                        prompt,
                        now,
                    ],
                )
                .map_err(sql_err)?;
                deliveries.push(PreparedGroupTurnDelivery {
                    group_id: room.id.clone(),
                    thread_id: tid_opt.clone(),
                    message_id: message_id.clone(),
                    operation_id,
                    bot_id: bot.id.clone(),
                    conversation_id: seat.conversation_id.clone(),
                    prompt,
                    is_compact: false,
                    compact_instructions: None,
                    waiting_paused,
                    attachments: attachments.clone(),
                    is_remote: false,
                    remote_environment_id: None,
                    remote_bot_id: None,
                    root_request_id: message_id.clone(),
                });
            }

            room.latest = Some(BotGroupLatest {
                author_name: source_title.map(str::to_string),
                text: latest_preview_text(trimmed),
                at: now,
            });
            room.latest_sequence = room.latest_sequence.max(seq);
            room.updated_at = now;
            save_room_conn(&tx, &room)?;
            let saved = load_message_conn(&tx, &message_id)?
                .ok_or_else(|| "读取跨对话群消息失败".to_string())?;
            tx.commit().map_err(sql_err)?;
            Ok((saved, deliveries))
        })
    }

    /// Commits a scheduled task or automation trigger into a Bot Group Room with explicit
    /// non-human provenance fencing (`triggered_by = "schedule" | "automation"`).
    #[allow(clippy::too_many_arguments)]
    pub fn commit_automated_group_trigger(
        &self,
        group_id: &str,
        thread_id: Option<&str>,
        triggered_by: &str,
        trigger_id: &str,
        trigger_name: &str,
        prompt_body: &str,
    ) -> Result<(BotGroupMessage, Vec<PreparedGroupTurnDelivery>), String> {
        let trimmed = prompt_body.trim();
        if trimmed.is_empty() {
            return Err("触发提示词不能为空".into());
        }
        let all_bots = self.list_bots();
        self.with_conn(|conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(sql_err)?;
            let mut room = load_room_conn(&tx, group_id)?;
            if room.archived {
                return Err("目标群聊已归档，定时/自动化触发已跳过".into());
            }
            let tid_opt = normalize_thread_id(thread_id).map(str::to_string);
            let tid_db = thread_db_key(thread_id);
            let seats = room.active_members(tid_opt.as_deref())?.to_vec();
            let named_members = build_named_members(&room, &seats, &all_bots);
            let reach =
                resolve_owner_post_reach_checked(trimmed, &named_members, &room.reply_mode, false)?;
            let target_ids = if reach.target_bot_ids.is_empty() {
                seats
                    .first()
                    .map(|s| vec![s.bot_id.clone()])
                    .unwrap_or_default()
            } else {
                reach.target_bot_ids
            };
            let (recent, _) = load_room_messages_conn(&tx, &room.id, tid_opt.as_deref(), None, 60)?;
            let dispatch_floor_seq = latest_room_sequence_conn(&tx, &room.id, tid_opt.as_deref())?;
            let now = now_secs();
            let message_id = format!("gauto_{}", Uuid::new_v4().simple());
            let is_automation = triggered_by == "automation";
            let kind = if is_automation {
                BotGroupMessageKind::AutomationTrigger {
                    automation_id: trigger_id.to_string(),
                    automation_name: trigger_name.to_string(),
                }
            } else {
                BotGroupMessageKind::ScheduledTrigger {
                    task_id: trigger_id.to_string(),
                    task_name: trigger_name.to_string(),
                }
            };
            let provenance = BotGroupProvenance {
                triggered_by: if is_automation {
                    "automation".to_string()
                } else {
                    "schedule".to_string()
                },
                source_conversation_id: None,
                source_title: Some(trigger_name.to_string()),
                schedule_task_id: (!is_automation).then(|| trigger_id.to_string()),
                automation_id: is_automation.then(|| trigger_id.to_string()),
                note: false,
            };
            tx.execute(
                "INSERT INTO bot_group_room_messages (
                    id, group_id, thread_id, author_json, kind_json, text,
                    root_request_id, root_sequence, hop, created_at,
                    attachments_json, quote_json, provenance_json, dispatch_floor_sequence
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0, 0, ?8, '[]', NULL, ?9, ?10)",
                params![
                    message_id,
                    room.id,
                    tid_db,
                    serde_json::to_string(&BotGroupAuthor::Owner).map_err(sql_err)?,
                    serde_json::to_string(&kind).map_err(sql_err)?,
                    trimmed,
                    message_id,
                    now,
                    serde_json::to_string(&provenance).map_err(sql_err)?,
                    dispatch_floor_seq,
                ],
            )
            .map_err(sql_err)?;
            let seq = tx.last_insert_rowid();
            tx.execute(
                "UPDATE bot_group_room_messages SET root_sequence = ?1 WHERE sequence = ?1",
                params![seq],
            )
            .map_err(sql_err)?;

            let room_title = room.display_title(tid_opt.as_deref());
            let roster_facts = self.build_roster_facts(&room, &seats, &all_bots);
            let stopped_tasks = collect_stopped_tasks(&recent);
            let group_mem = self.read_group_memory_if_isolated(&room);
            let lead_id = match &room.reply_mode {
                BotGroupReplyMode::Bot { bot_id } => Some(bot_id.as_str()),
                _ => None,
            };
            let is_parallel = target_ids.len() > 1;
            let headline = if is_automation {
                format!("自动化工作流「{trigger_name}」触发本群任务")
            } else {
                format!("定时任务「{trigger_name}」触发本群巡检")
            };
            let mut deliveries = Vec::new();
            for (order, target_bot_id) in target_ids.iter().enumerate() {
                let Some(bot) = all_bots.iter().find(|b| &b.id == target_bot_id) else {
                    continue;
                };
                let Some(seat) = seats.iter().find(|s| &s.bot_id == target_bot_id) else {
                    continue;
                };
                let operation_id = format!("{BOT_GROUP_OP_PREFIX}{}", Uuid::new_v4().simple());
                let ctx_json = build_incremental_context_json(
                    &recent,
                    seat,
                    None,
                    MAX_QUOTED_HISTORY_BYTES,
                    Some(dispatch_floor_seq),
                    is_parallel.then_some(message_id.as_str()),
                    room.summary_up_to_sequence,
                );
                let prompt = format_group_context_packet(&GroupContextPacketInput {
                    room_title: &room_title,
                    bot_id: &bot.id,
                    bot_name: &bot.name,
                    instructions: room.instructions.as_deref(),
                    folders: &room.folders,
                    isolated_memory: room.isolated_memory,
                    roster: &roster_facts,
                    parallel_siblings: &[],
                    stopped_tasks: &stopped_tasks,
                    group_memory_md: group_mem.as_deref(),
                    summary_text: room.summary_text.as_deref(),
                    summary_up_to_sequence: room.summary_up_to_sequence,
                    context_json: &ctx_json,
                    provenance: Some(&provenance),
                    quote: None,
                    attachments: &[],
                    headline: &headline,
                    post_id: &message_id,
                    post_body: trimmed,
                    is_lead: lead_id == Some(bot.id.as_str()),
                });
                let waiting_paused = bot.paused;
                let status = if waiting_paused {
                    BotGroupTurnStatus::WaitingPaused
                } else {
                    BotGroupTurnStatus::Pending
                };
                tx.execute(
                    "INSERT INTO bot_group_room_turns (
                        operation_id, message_id, group_id, thread_id, turn_order,
                        bot_id, bot_name, avatar_json, color, conversation_id,
                        status, prompt, created_at
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
                    params![
                        operation_id,
                        message_id,
                        room.id,
                        tid_db,
                        order as i64,
                        bot.id,
                        bot.name,
                        serde_json::to_string(&bot.avatar).map_err(sql_err)?,
                        bot.color,
                        seat.conversation_id,
                        status.as_str(),
                        prompt,
                        now,
                    ],
                )
                .map_err(sql_err)?;
                deliveries.push(PreparedGroupTurnDelivery {
                    group_id: room.id.clone(),
                    thread_id: tid_opt.clone(),
                    message_id: message_id.clone(),
                    operation_id,
                    bot_id: bot.id.clone(),
                    conversation_id: seat.conversation_id.clone(),
                    prompt,
                    is_compact: false,
                    compact_instructions: None,
                    waiting_paused,
                    attachments: Vec::new(),
                    is_remote: false,
                    remote_environment_id: None,
                    remote_bot_id: None,
                    root_request_id: message_id.clone(),
                });
            }
            room.latest = Some(BotGroupLatest {
                author_name: Some(trigger_name.to_string()),
                text: latest_preview_text(trimmed),
                at: now,
            });
            room.latest_sequence = room.latest_sequence.max(seq);
            room.updated_at = now;
            save_room_conn(&tx, &room)?;
            let saved = load_message_conn(&tx, &message_id)?
                .ok_or_else(|| "读取定时/自动化群消息失败".to_string())?;
            tx.commit().map_err(sql_err)?;
            Ok((saved, deliveries))
        })
    }

    /// Retries a `Failed` or `Stopped` turn in-place without creating a duplicate owner message.
    pub fn retry_group_turn(
        &self,
        group_id: &str,
        operation_id: &str,
    ) -> Result<(BotGroupMessage, PreparedGroupTurnDelivery), String> {
        let all_bots = self.list_bots();
        self.with_conn(|conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(sql_err)?;
            let room = load_room_conn(&tx, group_id)?;
            if room.archived {
                return Err("该群聊已归档，请先恢复后再重试".into());
            }
            let row: Option<(String, String, String, String, String, String, i64)> = tx
                .query_row(
                    "SELECT message_id, thread_id, bot_id, conversation_id, status, prompt, retry_count
                     FROM bot_group_room_turns
                     WHERE operation_id = ?1 AND group_id = ?2",
                    params![operation_id, group_id],
                    |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get(3)?,
                            r.get(4)?,
                            r.get(5)?,
                            r.get(6)?,
                        ))
                    },
                )
                .optional()
                .map_err(sql_err)?;
            let Some((message_id, tid_db, bot_id, conv_id, status_raw, prompt, retry_count)) = row
            else {
                return Err("未找到对应的群回合记录".into());
            };
            let status = BotGroupTurnStatus::from_db(&status_raw);
            if !matches!(
                status,
                BotGroupTurnStatus::Failed
                    | BotGroupTurnStatus::Stopped
                    | BotGroupTurnStatus::WaitingPaused
            ) {
                return Err("仅失败、已停止或等待恢复的回合支持原地重试".into());
            }
            let tid_opt = (!tid_db.is_empty()).then_some(tid_db);
            let msg = load_message_conn(&tx, &message_id)?
                .ok_or_else(|| "原群消息不存在".to_string())?;
            let is_remote = is_remote_member_key(&bot_id);
            let (waiting_paused, remote_env_id, remote_bot_id) = if is_remote {
                let (env_id, r_bot_id) = parse_remote_member_key(&bot_id)
                    .ok_or_else(|| "无效的远端成员标识".to_string())?;
                (false, Some(env_id.to_string()), Some(r_bot_id.to_string()))
            } else {
                let bot = all_bots
                    .iter()
                    .find(|b| b.id == bot_id)
                    .ok_or_else(|| "该数字员工已不存在，请改为改派其他成员".to_string())?;
                (bot.paused, None, None)
            };
            let next_status = if waiting_paused {
                BotGroupTurnStatus::WaitingPaused
            } else {
                BotGroupTurnStatus::Pending
            };
            let next_remote_state = is_remote.then_some("sending");
            tx.execute(
                "UPDATE bot_group_room_turns
                 SET status = ?1,
                     reply = NULL,
                     error = NULL,
                     error_code = NULL,
                     completed_at = NULL,
                     handed_off_json = NULL,
                     retry_count = ?2,
                     remote_state = COALESCE(?3, remote_state)
                 WHERE operation_id = ?4",
                params![
                    next_status.as_str(),
                    retry_count + 1,
                    next_remote_state,
                    operation_id,
                ],
            )
            .map_err(sql_err)?;

            let is_compact = prompt == "/compact" || prompt.starts_with("/compact ");
            let compact_instructions = prompt
                .strip_prefix("/compact")
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let updated_msg = load_message_conn(&tx, &message_id)?
                .ok_or_else(|| "读取重试后的群消息失败".to_string())?;
            tx.commit().map_err(sql_err)?;

            Ok((
                updated_msg,
                PreparedGroupTurnDelivery {
                    group_id: group_id.to_string(),
                    thread_id: tid_opt,
                    message_id,
                    operation_id: operation_id.to_string(),
                    bot_id,
                    conversation_id: conv_id,
                    prompt,
                    is_compact,
                    compact_instructions,
                    waiting_paused,
                    attachments: msg.attachments,
                    is_remote,
                    remote_environment_id: remote_env_id,
                    remote_bot_id,
                    root_request_id: msg.root_request_id,
                },
            ))
        })
    }

    pub fn group_turn_conversation_id(
        &self,
        group_id: &str,
        operation_id: &str,
    ) -> Result<Option<String>, String> {
        self.with_conn(|conn| {
            conn.query_row(
                "SELECT conversation_id FROM bot_group_room_turns
                 WHERE operation_id = ?1 AND group_id = ?2",
                params![operation_id, group_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(sql_err)
        })
    }

    /// Reassigns a `Failed`, `Stopped`, or `WaitingPaused` turn to another active member in the
    /// same room/thread, rebuilding a fresh `GroupContextPacket` for the new assignee.
    pub fn reassign_group_turn(
        &self,
        group_id: &str,
        operation_id: &str,
        new_bot_id: &str,
    ) -> Result<(BotGroupMessage, PreparedGroupTurnDelivery), String> {
        let target_id = new_bot_id.trim();
        if target_id.is_empty() {
            return Err("请选择要改派的目标群成员".into());
        }
        let all_bots = self.list_bots();
        self.with_conn(|conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(sql_err)?;
            let room = load_room_conn(&tx, group_id)?;
            if room.archived {
                return Err("该群聊已归档，请先恢复后再改派".into());
            }
            let row: Option<(String, String, String, String, i64)> = tx
                .query_row(
                    "SELECT message_id, thread_id, bot_id, status, retry_count
                     FROM bot_group_room_turns
                     WHERE operation_id = ?1 AND group_id = ?2",
                    params![operation_id, group_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                )
                .optional()
                .map_err(sql_err)?;
            let Some((message_id, tid_db, old_bot_id, status_raw, retry_count)) = row else {
                return Err("未找到对应的群回合记录".into());
            };
            let status = BotGroupTurnStatus::from_db(&status_raw);
            if !matches!(
                status,
                BotGroupTurnStatus::Failed
                    | BotGroupTurnStatus::Stopped
                    | BotGroupTurnStatus::WaitingPaused
            ) {
                return Err("仅失败、已停止或暂停中的回合支持改派给其他成员".into());
            }
            if old_bot_id == target_id {
                return Err("改派目标不能与原执行成员相同；如需重试原成员请直接点击重试".into());
            }
            let tid_opt = (!tid_db.is_empty()).then_some(tid_db);
            let seats = room.active_members(tid_opt.as_deref())?.to_vec();
            let msg =
                load_message_conn(&tx, &message_id)?.ok_or_else(|| "原群消息不存在".to_string())?;
            let (recent, _) = load_room_messages_conn(&tx, &room.id, tid_opt.as_deref(), None, 60)?;
            let room_title = room.display_title(tid_opt.as_deref());
            let roster_facts = self.build_roster_facts(&room, &seats, &all_bots);
            let stopped_tasks = collect_stopped_tasks(&recent);
            let group_mem = self.read_group_memory_if_isolated(&room);
            let lead_id = match &room.reply_mode {
                BotGroupReplyMode::Bot { bot_id } => Some(bot_id.as_str()),
                _ => None,
            };
            let old_name = all_bots
                .iter()
                .find(|b| b.id == old_bot_id)
                .map(|b| b.name.as_str())
                .or_else(|| {
                    room.remote_members
                        .iter()
                        .find(|r| r.member_key == old_bot_id)
                        .map(|r| r.bot_name.as_str())
                })
                .unwrap_or("原成员");
            let headline = format!("主人将原分配给「{old_name}」的群任务改派给你接手完成");

            let (
                next_bot_name,
                next_avatar,
                next_color,
                next_conv_id,
                next_prompt,
                waiting_paused,
                is_remote,
                remote_env_id,
                remote_env_label,
                remote_bot_id,
            ) = if let Some(remote) = room
                .remote_members
                .iter()
                .find(|r| r.member_key == target_id)
            {
                let dummy_seat = BotGroupMemberSeat {
                    bot_id: remote.member_key.clone(),
                    conversation_id: format!("remote_seat:{}", remote.member_key),
                    stopped_through_sequence: 0,
                };
                let ctx_json = build_incremental_context_json(
                    &recent,
                    &dummy_seat,
                    None,
                    MAX_QUOTED_HISTORY_BYTES,
                    Some(msg.sequence.saturating_sub(1)),
                    Some(msg.root_request_id.as_str()),
                    room.summary_up_to_sequence,
                );
                let prompt = format_group_context_packet(&GroupContextPacketInput {
                    room_title: &room_title,
                    bot_id: &remote.member_key,
                    bot_name: &remote.bot_name,
                    instructions: room.instructions.as_deref(),
                    folders: &[],
                    isolated_memory: room.isolated_memory,
                    roster: &roster_facts,
                    parallel_siblings: &[],
                    stopped_tasks: &stopped_tasks,
                    group_memory_md: group_mem.as_deref(),
                    summary_text: room.summary_text.as_deref(),
                    summary_up_to_sequence: room.summary_up_to_sequence,
                    context_json: &ctx_json,
                    provenance: msg.provenance.as_ref(),
                    quote: msg.quote.as_ref(),
                    attachments: &msg.attachments,
                    headline: &headline,
                    post_id: &msg.id,
                    post_body: &msg.text,
                    is_lead: lead_id == Some(remote.member_key.as_str()),
                });
                (
                    remote.bot_name.clone(),
                    remote.avatar.clone().unwrap_or_default(),
                    remote.color.clone(),
                    dummy_seat.conversation_id,
                    prompt,
                    false,
                    true,
                    Some(remote.environment_id.clone()),
                    remote.environment_label.clone(),
                    Some(remote.bot_id.clone()),
                )
            } else {
                let seat = seats
                    .iter()
                    .find(|s| s.bot_id == target_id)
                    .ok_or_else(|| "改派目标不是当前群聊的在席成员".to_string())?;
                let bot = all_bots
                    .iter()
                    .find(|b| b.id == target_id)
                    .ok_or_else(|| "改派目标数字员工不存在".to_string())?;
                let ctx_json = build_incremental_context_json(
                    &recent,
                    seat,
                    None,
                    MAX_QUOTED_HISTORY_BYTES,
                    Some(msg.sequence.saturating_sub(1)),
                    Some(msg.root_request_id.as_str()),
                    room.summary_up_to_sequence,
                );
                let prompt = format_group_context_packet(&GroupContextPacketInput {
                    room_title: &room_title,
                    bot_id: &bot.id,
                    bot_name: &bot.name,
                    instructions: room.instructions.as_deref(),
                    folders: &room.folders,
                    isolated_memory: room.isolated_memory,
                    roster: &roster_facts,
                    parallel_siblings: &[],
                    stopped_tasks: &stopped_tasks,
                    group_memory_md: group_mem.as_deref(),
                    summary_text: room.summary_text.as_deref(),
                    summary_up_to_sequence: room.summary_up_to_sequence,
                    context_json: &ctx_json,
                    provenance: msg.provenance.as_ref(),
                    quote: msg.quote.as_ref(),
                    attachments: &msg.attachments,
                    headline: &headline,
                    post_id: &msg.id,
                    post_body: &msg.text,
                    is_lead: lead_id == Some(bot.id.as_str()),
                });
                (
                    bot.name.clone(),
                    bot.avatar.clone(),
                    Some(bot.color.clone()),
                    seat.conversation_id.clone(),
                    prompt,
                    bot.paused,
                    false,
                    None,
                    None,
                    None,
                )
            };

            let next_status = if waiting_paused {
                BotGroupTurnStatus::WaitingPaused
            } else {
                BotGroupTurnStatus::Pending
            };
            let next_remote_state = is_remote.then_some("sending");

            tx.execute(
                "UPDATE bot_group_room_turns
                 SET bot_id = ?1,
                     bot_name = ?2,
                     avatar_json = ?3,
                     color = ?4,
                     conversation_id = ?5,
                     status = ?6,
                     prompt = ?7,
                     reply = NULL,
                     peer_answer = NULL,
                     error = NULL,
                     error_code = NULL,
                     completed_at = NULL,
                     mailed_json = '[]',
                     waiting_for_ops_json = '[]',
                     subagent_ids_json = '[]',
                     handed_off_json = NULL,
                     retry_count = ?8,
                     reassigned_from_bot_id = ?9,
                     remote_state = ?10,
                     remote_env_id = ?11,
                     remote_env_label = ?12
                 WHERE operation_id = ?13",
                params![
                    target_id,
                    next_bot_name,
                    serde_json::to_string(&next_avatar).map_err(sql_err)?,
                    next_color,
                    next_conv_id,
                    next_status.as_str(),
                    next_prompt,
                    retry_count + 1,
                    old_bot_id,
                    next_remote_state,
                    remote_env_id,
                    remote_env_label,
                    operation_id,
                ],
            )
            .map_err(sql_err)?;

            let updated_msg = load_message_conn(&tx, &message_id)?
                .ok_or_else(|| "读取改派后的群消息失败".to_string())?;
            tx.commit().map_err(sql_err)?;

            Ok((
                updated_msg,
                PreparedGroupTurnDelivery {
                    group_id: group_id.to_string(),
                    thread_id: tid_opt,
                    message_id,
                    operation_id: operation_id.to_string(),
                    bot_id: target_id.to_string(),
                    conversation_id: next_conv_id,
                    prompt: next_prompt,
                    is_compact: false,
                    compact_instructions: None,
                    waiting_paused,
                    attachments: msg.attachments,
                    is_remote,
                    remote_environment_id: remote_env_id,
                    remote_bot_id,
                    root_request_id: msg.root_request_id,
                },
            ))
        })
    }

    pub fn active_group_turns_for_room(
        &self,
        group_id: &str,
        thread_id: Option<&str>,
    ) -> Result<Vec<BotGroupTurn>, String> {
        let tid_db = thread_db_key(thread_id);
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare_cached(&format!(
                    "SELECT {TURN_SELECT_COLS} FROM bot_group_room_turns
                     WHERE group_id = ?1 AND thread_id = ?2
                       AND status IN ('pending','waiting_paused','waiting_peer','running')
                     ORDER BY created_at ASC, turn_order ASC"
                ))
                .map_err(sql_err)?;
            let rows = stmt
                .query_map(params![group_id, tid_db], decode_turn_row)
                .map_err(sql_err)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(sql_err)?;
            Ok(rows)
        })
    }

    /// Reconciles orphaned `pending` / `running` turns whose queue job & live stream are both gone.
    /// Marks them `Failed` with `error_code = "orphaned_turn"` and triggers parent `WaitingPeer`
    /// synthesis if any dead turn was a child subtask.
    pub fn settle_dead_group_turns(
        &self,
        group_id: &str,
        dead_operation_ids: &[String],
    ) -> Result<Vec<PreparedGroupTurnDelivery>, String> {
        let mut wake_deliveries = Vec::new();
        for op_id in dead_operation_ids {
            if let Some(outcome) = self.settle_group_turn_and_plan_handoffs_full(
                op_id,
                BotGroupTurnStatus::Failed,
                None,
                None,
                Some("回合未能启动或进程意外中断，点击可重试"),
                Some("orphaned_turn"),
            )? {
                if outcome.group_id == group_id {
                    wake_deliveries.extend(outcome.follow_up_deliveries);
                }
            }
        }
        Ok(wake_deliveries)
    }

    pub fn mark_group_turn_running(&self, operation_id: &str) -> Result<Option<String>, String> {
        self.with_conn(|conn| {
            let group_id: Option<String> = conn
                .query_row(
                    "SELECT group_id FROM bot_group_room_turns WHERE operation_id = ?1",
                    params![operation_id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(sql_err)?;
            if group_id.is_some() {
                conn.execute(
                    "UPDATE bot_group_room_turns SET status = 'running'
                     WHERE operation_id = ?1 AND status IN ('pending','waiting_paused')",
                    params![operation_id],
                )
                .map_err(sql_err)?;
            }
            Ok(group_id)
        })
    }

    /// Backward-compatible wrapper around `settle_group_turn_and_plan_handoffs_full`.
    pub fn settle_group_turn_and_plan_handoffs(
        &self,
        operation_id: &str,
        final_status: BotGroupTurnStatus,
        reply_text: Option<&str>,
        duration_ms: Option<u64>,
        error_text: Option<&str>,
    ) -> Result<Option<(String, Vec<PreparedGroupTurnDelivery>)>, String> {
        self.settle_group_turn_and_plan_handoffs_full(
            operation_id,
            final_status,
            reply_text,
            duration_ms,
            error_text,
            None,
        )
        .map(|opt| opt.map(|o| (o.group_id, o.follow_up_deliveries)))
    }

    /// Settles a finished group turn and atomically:
    /// 1. Records `status`, `reply`, `error`, `error_code`, `duration_ms` (never triggering handoffs
    ///    on `Failed` / `Stopped` / `Revoked`).
    /// 2. If this turn is a child subtask (`parent_operation_id`), checks if all sibling subtasks
    ///    on the parent have settled — if so, wakes the `WaitingPeer` parent with a
    ///    `PeerAssignSynthesis` message containing all child outcomes!
    /// 3. Plans `@Name` mention handoffs (or inserts an `AutoHopPaused` 6-hop safety-fuse card).
    /// 4. Checks whether a cross-chat `send_to_group` root request has fully settled for auto-return.
    /// 5. Signals whether un-summarized room delta exceeds 75% of budget for async Rolling Summary.
    pub fn settle_group_turn_and_plan_handoffs_full(
        &self,
        operation_id: &str,
        final_status: BotGroupTurnStatus,
        reply_text: Option<&str>,
        duration_ms: Option<u64>,
        error_text: Option<&str>,
        error_code: Option<&str>,
    ) -> Result<Option<SettledGroupTurnOutcome>, String> {
        let all_bots = self.list_bots();
        self.with_conn(|conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(sql_err)?;

            let meta: Option<(
                String,
                String,
                String,
                String,
                String,
                Option<String>,
                Option<String>,
                String,
            )> = tx
                .query_row(
                    "SELECT message_id, group_id, thread_id, bot_id, mailed_json, handed_off_json,
                            parent_operation_id, status
                     FROM bot_group_room_turns WHERE operation_id = ?1",
                    params![operation_id],
                    |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get(3)?,
                            r.get(4)?,
                            r.get(5)?,
                            r.get(6)?,
                            r.get(7)?,
                        ))
                    },
                )
                .optional()
                .map_err(sql_err)?;
            let Some((
                message_id,
                group_id,
                tid_db,
                speaker_bot_id,
                mailed_raw,
                handed_off_raw,
                parent_operation_id,
                prior_status_raw,
            )) = meta
            else {
                return Ok(None);
            };
            let tid_opt = (!tid_db.is_empty()).then_some(tid_db.clone());
            let now = now_secs();
            let prior_status = BotGroupTurnStatus::from_db(&prior_status_raw);

            // If this turn transitioned into `WaitingPeer` during its own execution (via `assign`),
            // keep it in `WaitingPeer` when the underlying seat turn ends cleanly!
            let effective_target_status = if prior_status == BotGroupTurnStatus::WaitingPeer
                && final_status == BotGroupTurnStatus::Completed
            {
                BotGroupTurnStatus::WaitingPeer
            } else {
                final_status
            };

            let quiet = effective_target_status == BotGroupTurnStatus::Completed
                && reply_text.is_some_and(should_suppress_outbound_reply);
            let stored_reply = if quiet || effective_target_status == BotGroupTurnStatus::Failed {
                None
            } else {
                reply_text
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| truncate_utf8_tail(s, 16_000))
            };
            let next_remote_state = if is_remote_member_key(&speaker_bot_id) {
                Some(match effective_target_status {
                    BotGroupTurnStatus::Completed => "sent",
                    BotGroupTurnStatus::Failed => "failed",
                    _ => "unknown",
                })
            } else {
                None
            };

            // Do not overwrite a turn already in a terminal state (`completed`, `revoked`, or `stopped`).
            tx.execute(
                "UPDATE bot_group_room_turns
                 SET status = CASE WHEN status IN ('completed','revoked','stopped') THEN status ELSE ?1 END,
                     reply = COALESCE(?2, reply),
                     error = CASE WHEN status IN ('completed','revoked','stopped') THEN error ELSE COALESCE(?3, error) END,
                     error_code = CASE WHEN status IN ('completed','revoked','stopped') THEN error_code ELSE COALESCE(?4, error_code) END,
                     quiet = CASE WHEN ?5 != 0 THEN 1 ELSE quiet END,
                     duration_ms = COALESCE(?6, duration_ms),
                     completed_at = CASE WHEN ?1 = 'waiting_peer' THEN NULL ELSE COALESCE(completed_at, ?7) END,
                     remote_state = COALESCE(?8, remote_state)
                 WHERE operation_id = ?9",
                params![
                    effective_target_status.as_str(),
                    stored_reply,
                    error_text,
                    error_code,
                    i64::from(quiet),
                    duration_ms.map(|d| d as i64),
                    now,
                    next_remote_state,
                    operation_id,
                ],
            )
            .map_err(sql_err)?;

            let mut room = match load_room_conn(&tx, &group_id) {
                Ok(r) => r,
                Err(_) => {
                    tx.commit().map_err(sql_err)?;
                    return Ok(None);
                }
            };
            let source_msg = match load_message_conn(&tx, &message_id)? {
                Some(m) => m,
                None => {
                    tx.commit().map_err(sql_err)?;
                    return Ok(Some(SettledGroupTurnOutcome {
                        group_id,
                        follow_up_deliveries: Vec::new(),
                        cross_chat_return: None,
                        should_trigger_summary: false,
                    }));
                }
            };
            let current_turn = source_msg
                .turns
                .iter()
                .find(|t| t.operation_id == operation_id);
            let effective_status = current_turn
                .map(|t| t.status)
                .unwrap_or(effective_target_status);
            let speaker_name = current_turn
                .map(|t| t.bot_name.clone())
                .unwrap_or_else(|| "数字员工".into());

            let is_compact_post = matches!(
                source_msg.kind,
                BotGroupMessageKind::OwnerPost {
                    compact_instructions: Some(_)
                }
            );

            if effective_status == BotGroupTurnStatus::Completed && !quiet && !is_compact_post {
                if let Some(ref prose) = stored_reply {
                    room.latest = Some(BotGroupLatest {
                        author_name: Some(speaker_name.clone()),
                        text: latest_preview_text(prose),
                        at: now,
                    });
                    room.updated_at = now;
                    save_room_conn(&tx, &room)?;
                }
            }

            let mut deliveries: Vec<PreparedGroupTurnDelivery> = Vec::new();

            // 1. Check if this turn is a child subtask of a `WaitingPeer` parent turn.
            //    Even if this child FAILED or STOPPED, wake the parent once all children settle so
            //    the parent never deadlocks!
            if let Some(ref parent_op_id) = parent_operation_id {
                if !effective_status.is_active() {
                    if let Some(parent_wake) = self.maybe_wake_waiting_peer_parent_tx(
                        &tx,
                        &room,
                        &all_bots,
                        parent_op_id,
                        now,
                    )? {
                        deliveries.push(parent_wake);
                    }
                }
            }

            // 2. Plan `@Name` mention handoffs ONLY when Completed, non-quiet, non-compact, and
            //    never already handed off.
            if handed_off_raw.is_none()
                && effective_status == BotGroupTurnStatus::Completed
                && !quiet
                && !is_compact_post
            {
                let full_prose = reply_text.map(str::trim).unwrap_or("");
                if full_prose.is_empty() {
                    tx.execute(
                        "UPDATE bot_group_room_turns SET handed_off_json = '[]' WHERE operation_id = ?1",
                        params![operation_id],
                    )
                    .map_err(sql_err)?;
                } else if let Ok(seats) = room.active_members(tid_opt.as_deref()).map(|s| s.to_vec()) {
                    let speaker_active = is_remote_member_key(&speaker_bot_id)
                        || seats.iter().any(|s| {
                            s.bot_id == speaker_bot_id
                                && s.stopped_through_sequence < source_msg.root_sequence
                        });
                    if !speaker_active {
                        tx.execute(
                            "UPDATE bot_group_room_turns SET handed_off_json = '[]' WHERE operation_id = ?1",
                            params![operation_id],
                        )
                        .map_err(sql_err)?;
                    } else {
                        let mut mailed: Vec<String> =
                            serde_json::from_str(&mailed_raw).unwrap_or_default();
                        // Enforce per-root_request_id `mailed` mutual-exclusion: any teammate this
                        // speaker already mailed or assigned as a subtask on the same root request
                        // (including across a `WaitingPeer -> PeerAssignSynthesis` wake!) must not
                        // be re-woken by a redundant `@Name` mention when synthesizing/crediting.
                        if let Ok(mut stmt) = tx.prepare_cached(
                            "SELECT t.mailed_json
                             FROM bot_group_room_turns t
                             JOIN bot_group_room_messages m ON m.id = t.message_id
                             WHERE m.root_request_id = ?1 AND t.bot_id = ?2",
                        ) {
                            if let Ok(rows) = stmt.query_map(
                                params![source_msg.root_request_id, speaker_bot_id],
                                |r| r.get::<_, String>(0),
                            ) {
                                for raw_json in rows.flatten() {
                                    if let Ok(ids) = serde_json::from_str::<Vec<String>>(&raw_json) {
                                        for id in ids {
                                            if !mailed.contains(&id) {
                                                mailed.push(id);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        if let Ok(mut stmt) = tx.prepare_cached(
                            "SELECT DISTINCT c.bot_id
                             FROM bot_group_room_turns c
                             JOIN bot_group_room_turns p ON p.operation_id = c.parent_operation_id
                             JOIN bot_group_room_messages m ON m.id = p.message_id
                             WHERE m.root_request_id = ?1 AND p.bot_id = ?2",
                        ) {
                            if let Ok(rows) = stmt.query_map(
                                params![source_msg.root_request_id, speaker_bot_id],
                                |r| r.get::<_, String>(0),
                            ) {
                                for cid in rows.flatten() {
                                    if !mailed.contains(&cid) {
                                        mailed.push(cid);
                                    }
                                }
                            }
                        }
                        let named_members = build_named_members(&room, &seats, &all_bots);

                        let mentions = extract_bot_reply_handoffs(
                            full_prose,
                            &named_members,
                            &speaker_bot_id,
                            &mailed,
                        )
                        .into_iter()
                        .filter(|(target_id, _)| {
                            room.remote_members.iter().any(|r| &r.member_key == target_id)
                                || (seats.iter().any(|s| {
                                    &s.bot_id == target_id
                                        && s.stopped_through_sequence < source_msg.root_sequence
                                }) && all_bots.iter().any(|b| &b.id == target_id))
                        })
                        .collect::<Vec<_>>();

                        let target_ids: Vec<String> =
                            mentions.iter().map(|(id, _)| id.clone()).collect();
                        tx.execute(
                            "UPDATE bot_group_room_turns SET handed_off_json = ?1 WHERE operation_id = ?2",
                            params![
                                serde_json::to_string(&target_ids).map_err(sql_err)?,
                                operation_id
                            ],
                        )
                        .map_err(sql_err)?;

                        if !mentions.is_empty() {
                            let next_hop = source_msg.hop.saturating_add(1);
                            if next_hop > MAX_AUTO_HOPS {
                                let paused_names: Vec<String> = target_ids
                                    .iter()
                                    .filter_map(|id| {
                                        named_members
                                            .iter()
                                            .find(|m| &m.id == id)
                                            .map(|m| m.name.clone())
                                    })
                                    .collect();
                                let pause_id = format!("pause:{operation_id}");
                                let pause_kind = BotGroupMessageKind::AutoHopPaused {
                                    from_bot_id: speaker_bot_id.clone(),
                                    from_bot_name: speaker_name.clone(),
                                    paused_bot_ids: target_ids,
                                    paused_bot_names: paused_names.clone(),
                                    hop_count: source_msg.hop.max(MAX_AUTO_HOPS),
                                    resumed: false,
                                };
                                let pause_author = BotGroupAuthor::Bot {
                                    id: speaker_bot_id.clone(),
                                    name: speaker_name.clone(),
                                };
                                tx.execute(
                                    "INSERT OR IGNORE INTO bot_group_room_messages (
                                        id, group_id, thread_id, author_json, kind_json, text,
                                        root_request_id, root_sequence, hop, created_at,
                                        attachments_json, quote_json, provenance_json, dispatch_floor_sequence
                                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, '[]', NULL, NULL, 0)",
                                    params![
                                        pause_id,
                                        room.id,
                                        tid_db,
                                        serde_json::to_string(&pause_author).map_err(sql_err)?,
                                        serde_json::to_string(&pause_kind).map_err(sql_err)?,
                                        format!(
                                            "已连续自动协作 {} 轮，暂停自动唤醒 {}",
                                            MAX_AUTO_HOPS,
                                            paused_names.join("、")
                                        ),
                                        source_msg.root_request_id,
                                        source_msg.root_sequence,
                                        next_hop,
                                        now,
                                    ],
                                )
                                .map_err(sql_err)?;
                            } else {
                                let (recent, _) = load_room_messages_conn(
                                    &tx,
                                    &room.id,
                                    tid_opt.as_deref(),
                                    None,
                                    60,
                                )?;
                                let root_post_body =
                                    load_message_conn(&tx, &source_msg.root_request_id)?
                                        .map(|m| m.text)
                                        .unwrap_or_else(|| source_msg.text.clone());
                                let room_title = room.display_title(tid_opt.as_deref());
                                let roster_facts =
                                    self.build_roster_facts(&room, &seats, &all_bots);
                                let stopped_tasks = collect_stopped_tasks(&recent);
                                let group_mem = self.read_group_memory_if_isolated(&room);
                                let lead_id = match &room.reply_mode {
                                    BotGroupReplyMode::Bot { bot_id } => Some(bot_id.as_str()),
                                    _ => None,
                                };
                                let peer_prov = BotGroupProvenance {
                                    triggered_by: "peer_bot".to_string(),
                                    source_conversation_id: None,
                                    source_title: Some(speaker_name.clone()),
                                    schedule_task_id: None,
                                    automation_id: None,
                                    note: false,
                                };

                                for (target_bot_id, mention_byte) in mentions {
                                    let Some(target_bot) =
                                        all_bots.iter().find(|b| b.id == target_bot_id)
                                    else {
                                        continue;
                                    };
                                    let Some(target_seat) =
                                        seats.iter().find(|s| s.bot_id == target_bot_id)
                                    else {
                                        continue;
                                    };
                                    let handoff_msg_id =
                                        format!("handoff:{operation_id}:{target_bot_id}");
                                    let woken_op_id =
                                        format!("{BOT_GROUP_OP_PREFIX}{}", Uuid::new_v4().simple());
                                    let naming_excerpt =
                                        excerpt_around_byte(full_prose, mention_byte, 4_200);
                                    let required_entry = json!({
                                        "author": { "kind": "bot", "id": speaker_bot_id, "name": speaker_name },
                                        "text": naming_excerpt,
                                    });
                                    let ctx_json = build_incremental_context_json(
                                        &recent,
                                        target_seat,
                                        Some(required_entry),
                                        MAX_QUOTED_HISTORY_BYTES,
                                        None,
                                        None,
                                        room.summary_up_to_sequence,
                                    );
                                    let headline = format!(
                                        "队友「{speaker_name}」在群内回复中以 @{} 点名请你接力发言；原始请求背景如下",
                                        target_bot.name
                                    );
                                    let prompt =
                                        format_group_context_packet(&GroupContextPacketInput {
                                            room_title: &room_title,
                                            bot_id: &target_bot.id,
                                            bot_name: &target_bot.name,
                                            instructions: room.instructions.as_deref(),
                                            folders: &room.folders,
                                            isolated_memory: room.isolated_memory,
                                            roster: &roster_facts,
                                            parallel_siblings: &[],
                                            stopped_tasks: &stopped_tasks,
                                            group_memory_md: group_mem.as_deref(),
                                            summary_text: room.summary_text.as_deref(),
                                            summary_up_to_sequence: room.summary_up_to_sequence,
                                            context_json: &ctx_json,
                                            provenance: Some(&peer_prov),
                                            quote: None,
                                            attachments: &[],
                                            headline: &headline,
                                            post_id: &source_msg.root_request_id,
                                            post_body: &root_post_body,
                                            is_lead: lead_id == Some(target_bot.id.as_str()),
                                        });

                                    let handoff_author = BotGroupAuthor::Bot {
                                        id: speaker_bot_id.clone(),
                                        name: speaker_name.clone(),
                                    };
                                    let handoff_kind = BotGroupMessageKind::MentionHandoff {
                                        from_bot_id: speaker_bot_id.clone(),
                                        from_bot_name: speaker_name.clone(),
                                        to_bot_id: target_bot.id.clone(),
                                        to_bot_name: target_bot.name.clone(),
                                    };
                                    tx.execute(
                                        "INSERT INTO bot_group_room_messages (
                                            id, group_id, thread_id, author_json, kind_json, text,
                                            root_request_id, root_sequence, hop, created_at,
                                            attachments_json, quote_json, provenance_json, dispatch_floor_sequence
                                         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, '[]', NULL, ?11, 0)",
                                        params![
                                            handoff_msg_id,
                                            room.id,
                                            tid_db,
                                            serde_json::to_string(&handoff_author)
                                                .map_err(sql_err)?,
                                            serde_json::to_string(&handoff_kind)
                                                .map_err(sql_err)?,
                                            format!(
                                                "{} 点名 @{} 接力协作",
                                                speaker_name, target_bot.name
                                            ),
                                            source_msg.root_request_id,
                                            source_msg.root_sequence,
                                            next_hop,
                                            now,
                                            serde_json::to_string(&peer_prov).map_err(sql_err)?,
                                        ],
                                    )
                                    .map_err(sql_err)?;

                                    let waiting_paused = target_bot.paused;
                                    let status = if waiting_paused {
                                        BotGroupTurnStatus::WaitingPaused
                                    } else {
                                        BotGroupTurnStatus::Pending
                                    };
                                    tx.execute(
                                        "INSERT INTO bot_group_room_turns (
                                            operation_id, message_id, group_id, thread_id, turn_order,
                                            bot_id, bot_name, avatar_json, color, conversation_id,
                                            status, prompt, created_at
                                         ) VALUES (?1, ?2, ?3, ?4, 0, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                                        params![
                                            woken_op_id,
                                            handoff_msg_id,
                                            room.id,
                                            tid_db,
                                            target_bot.id,
                                            target_bot.name,
                                            serde_json::to_string(&target_bot.avatar)
                                                .map_err(sql_err)?,
                                            target_bot.color,
                                            target_seat.conversation_id,
                                            status.as_str(),
                                            prompt,
                                            now,
                                        ],
                                    )
                                    .map_err(sql_err)?;

                                    deliveries.push(PreparedGroupTurnDelivery {
                                        group_id: room.id.clone(),
                                        thread_id: tid_opt.clone(),
                                        message_id: handoff_msg_id,
                                        operation_id: woken_op_id,
                                        bot_id: target_bot.id.clone(),
                                        conversation_id: target_seat.conversation_id.clone(),
                                        prompt,
                                        is_compact: false,
                                        compact_instructions: None,
                                        waiting_paused,
                                        attachments: Vec::new(),
                                        is_remote: false,
                                        remote_environment_id: None,
                                        remote_bot_id: None,
                                        root_request_id: source_msg.root_request_id.clone(),
                                    });
                                }
                            }
                        }
                    }
                }
            }

            // 3. Check cross-chat return hook if no follow-up deliveries and all turns on this
            //    `root_request_id` have reached a terminal state.
            let cross_chat_return = if deliveries.is_empty() && !effective_status.is_active() {
                let pending_count: i64 = tx
                    .query_row(
                        "SELECT COUNT(*) FROM bot_group_room_turns t
                         JOIN bot_group_room_messages m ON m.id = t.message_id
                         WHERE m.root_request_id = ?1
                           AND t.status IN ('pending','waiting_paused','waiting_peer','running')",
                        params![source_msg.root_request_id],
                        |r| r.get(0),
                    )
                    .unwrap_or(1);
                if pending_count == 0 {
                    let ret_row: Option<(String, Option<String>)> = tx
                        .query_row(
                            "SELECT source_conversation_id, source_title
                             FROM bot_group_cross_chat_returns
                             WHERE root_request_id = ?1 AND returned_at IS NULL",
                            params![source_msg.root_request_id],
                            |r| Ok((r.get(0)?, r.get(1)?)),
                        )
                        .optional()
                        .map_err(sql_err)?;
                    if let Some((source_conv_id, source_title)) = ret_row {
                        tx.execute(
                            "UPDATE bot_group_cross_chat_returns SET returned_at = ?1 WHERE root_request_id = ?2",
                            params![now, source_msg.root_request_id],
                        )
                        .map_err(sql_err)?;
                        let mut stmt = tx
                            .prepare_cached(
                                "SELECT t.bot_name, t.status, t.reply, t.error
                                 FROM bot_group_room_turns t
                                 JOIN bot_group_room_messages m ON m.id = t.message_id
                                 WHERE m.root_request_id = ?1 AND t.quiet = 0
                                 ORDER BY m.sequence ASC, t.turn_order ASC",
                            )
                            .map_err(sql_err)?;
                        let parts: Vec<String> = stmt
                            .query_map(params![source_msg.root_request_id], |r| {
                                let name: String = r.get(0)?;
                                let st: String = r.get(1)?;
                                let rep: Option<String> = r.get(2)?;
                                let err: Option<String> = r.get(3)?;
                                Ok((name, st, rep, err))
                            })
                            .map_err(sql_err)?
                            .filter_map(Result::ok)
                            .filter_map(|(name, st, rep, err)| {
                                if st == "completed" {
                                    rep.filter(|s| !s.trim().is_empty())
                                        .map(|r| format!("**@{name}**：\n{r}"))
                                } else if st == "failed" {
                                    Some(format!(
                                        "**@{name}**（执行失败）：{}",
                                        err.unwrap_or_else(|| "执行出错".into())
                                    ))
                                } else {
                                    None
                                }
                            })
                            .collect();
                        let summary = if parts.is_empty() {
                            format!("群聊「{}」已完成本次任务处理。", room.name)
                        } else {
                            truncate_utf8_tail(&parts.join("\n\n"), 12_000)
                        };
                        Some(CrossChatReturnTarget {
                            root_request_id: source_msg.root_request_id.clone(),
                            group_id: room.id.clone(),
                            group_name: room.name.clone(),
                            thread_id: tid_opt.clone(),
                            source_conversation_id: source_conv_id,
                            source_title,
                            summary_text: summary,
                        })
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            };

            // 4. Check if un-summarized main-room delta exceeds 75% of quoted history budget.
            let should_trigger_summary = if tid_opt.is_none()
                && effective_status == BotGroupTurnStatus::Completed
                && !is_compact_post
            {
                let unsummarized_bytes: i64 = tx
                    .query_row(
                        "SELECT COALESCE(SUM(LENGTH(m.text)), 0) + COALESCE((
                            SELECT SUM(LENGTH(COALESCE(t.reply, '')))
                            FROM bot_group_room_turns t
                            JOIN bot_group_room_messages tm ON tm.id = t.message_id
                            WHERE tm.group_id = ?1 AND tm.thread_id = '' AND tm.sequence > ?2 AND t.status = 'completed'
                         ), 0)
                         FROM bot_group_room_messages m
                         WHERE m.group_id = ?1 AND m.thread_id = '' AND m.sequence > ?2",
                        params![room.id, room.summary_up_to_sequence],
                        |r| r.get(0),
                    )
                    .unwrap_or(0);
                unsummarized_bytes as usize >= ROLLING_SUMMARY_TRIGGER_BYTES
            } else {
                false
            };

            tx.commit().map_err(sql_err)?;
            Ok(Some(SettledGroupTurnOutcome {
                group_id,
                follow_up_deliveries: deliveries,
                cross_chat_return,
                should_trigger_summary,
            }))
        })
    }

    fn maybe_wake_waiting_peer_parent_tx(
        &self,
        tx: &rusqlite::Transaction<'_>,
        room: &BotGroupRoom,
        all_bots: &[Bot],
        parent_operation_id: &str,
        now: i64,
    ) -> Result<Option<PreparedGroupTurnDelivery>, String> {
        let parent_row: Option<(String, String, String, String, String, String)> = tx
            .query_row(
                "SELECT message_id, thread_id, bot_id, bot_name, status, waiting_for_ops_json
                 FROM bot_group_room_turns WHERE operation_id = ?1",
                params![parent_operation_id],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                    ))
                },
            )
            .optional()
            .map_err(sql_err)?;
        let Some((
            parent_msg_id,
            tid_db,
            parent_bot_id,
            _parent_bot_name,
            parent_status_raw,
            waiting_raw,
        )) = parent_row
        else {
            return Ok(None);
        };
        let parent_status = BotGroupTurnStatus::from_db(&parent_status_raw);
        if parent_status != BotGroupTurnStatus::WaitingPeer {
            return Ok(None);
        }
        let child_ops: Vec<String> = serde_json::from_str(&waiting_raw).unwrap_or_default();
        if child_ops.is_empty() {
            return Ok(None);
        }
        // Check if ALL child ops have reached terminal status
        let mut child_summaries: Vec<String> = Vec::with_capacity(child_ops.len());
        let mut child_bot_ids: Vec<String> = Vec::with_capacity(child_ops.len());
        for cid in &child_ops {
            let child_row: Option<(String, String, String, Option<String>, Option<String>)> = tx
                .query_row(
                    "SELECT bot_id, bot_name, status, reply, peer_answer
                     FROM bot_group_room_turns WHERE operation_id = ?1",
                    params![cid],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                )
                .optional()
                .map_err(sql_err)?;
            let Some((c_bot_id, c_name, c_status_raw, c_reply, c_peer)) = child_row else {
                continue;
            };
            if !child_bot_ids.contains(&c_bot_id) {
                child_bot_ids.push(c_bot_id);
            }
            let c_status = BotGroupTurnStatus::from_db(&c_status_raw);
            if c_status.is_active() {
                return Ok(None);
            }
            let detail = match c_status {
                BotGroupTurnStatus::Completed => c_peer
                    .filter(|s| !s.trim().is_empty())
                    .or(c_reply.filter(|s| !s.trim().is_empty()))
                    .unwrap_or_else(|| "（已完成，无正文输出）".into()),
                BotGroupTurnStatus::Failed => {
                    "执行失败（已记录错误详情，未生成有效答复，可由主人原地重试或改派其他成员）"
                        .into()
                }
                BotGroupTurnStatus::Stopped => "已被手动停止".into(),
                BotGroupTurnStatus::Revoked => "成员已移出群聊".into(),
                _ => "已结束".into(),
            };
            child_summaries.push(format!(
                "- @{c_name}（状态：{}）：\n{detail}",
                c_status.as_str()
            ));
        }

        // Mark parent turn Completed (it finished waiting) and spawn synthesis wake turn!
        tx.execute(
            "UPDATE bot_group_room_turns
             SET status = 'completed', completed_at = COALESCE(completed_at, ?1)
             WHERE operation_id = ?2 AND status = 'waiting_peer'",
            params![now, parent_operation_id],
        )
        .map_err(sql_err)?;

        let tid_opt = (!tid_db.is_empty()).then_some(tid_db.clone());
        let seats = match room.active_members(tid_opt.as_deref()) {
            Ok(s) => s.to_vec(),
            Err(_) => return Ok(None),
        };
        let Some(parent_seat) = seats.iter().find(|s| s.bot_id == parent_bot_id) else {
            return Ok(None);
        };
        let Some(parent_bot) = all_bots.iter().find(|b| b.id == parent_bot_id) else {
            return Ok(None);
        };
        let parent_msg = match load_message_conn(tx, &parent_msg_id)? {
            Some(m) => m,
            None => return Ok(None),
        };
        if parent_seat.stopped_through_sequence >= parent_msg.root_sequence {
            return Ok(None);
        }

        let synth_msg_id = format!("gsynth:{parent_operation_id}");
        let woken_op_id = format!("{BOT_GROUP_OP_PREFIX}{}", Uuid::new_v4().simple());
        let (recent, _) = load_room_messages_conn(tx, &room.id, tid_opt.as_deref(), None, 60)?;
        let room_title = room.display_title(tid_opt.as_deref());
        let roster_facts = self.build_roster_facts(room, &seats, all_bots);
        let stopped_tasks = collect_stopped_tasks(&recent);
        let group_mem = self.read_group_memory_if_isolated(room);
        let lead_id = match &room.reply_mode {
            BotGroupReplyMode::Bot { bot_id } => Some(bot_id.as_str()),
            _ => None,
        };
        let synth_prov = BotGroupProvenance {
            triggered_by: "peer_bot".to_string(),
            source_conversation_id: None,
            source_title: Some("同群子任务汇总".to_string()),
            schedule_task_id: None,
            automation_id: None,
            note: false,
        };
        let synth_body = format!(
            "你委派的全部同群子任务均已结算，请基于以下结果向主人汇总并给出最终结论：\n\n{}",
            child_summaries.join("\n\n")
        );
        let ctx_json = build_incremental_context_json(
            &recent,
            parent_seat,
            None,
            MAX_QUOTED_HISTORY_BYTES,
            None,
            None,
            room.summary_up_to_sequence,
        );
        let prompt = format_group_context_packet(&GroupContextPacketInput {
            room_title: &room_title,
            bot_id: &parent_bot.id,
            bot_name: &parent_bot.name,
            instructions: room.instructions.as_deref(),
            folders: &room.folders,
            isolated_memory: room.isolated_memory,
            roster: &roster_facts,
            parallel_siblings: &[],
            stopped_tasks: &stopped_tasks,
            group_memory_md: group_mem.as_deref(),
            summary_text: room.summary_text.as_deref(),
            summary_up_to_sequence: room.summary_up_to_sequence,
            context_json: &ctx_json,
            provenance: Some(&synth_prov),
            quote: None,
            attachments: &[],
            headline: "全部委派子任务已结算，请收口汇总最终答复",
            post_id: &synth_msg_id,
            post_body: &synth_body,
            is_lead: lead_id == Some(parent_bot.id.as_str()),
        });

        let synth_author = BotGroupAuthor::Bot {
            id: parent_bot.id.clone(),
            name: parent_bot.name.clone(),
        };
        let synth_kind = BotGroupMessageKind::PeerAssignSynthesis {
            parent_operation_id: parent_operation_id.to_string(),
            child_operation_ids: child_ops,
        };
        let inserted = tx
            .execute(
                "INSERT OR IGNORE INTO bot_group_room_messages (
                    id, group_id, thread_id, author_json, kind_json, text,
                    root_request_id, root_sequence, hop, created_at,
                    attachments_json, quote_json, provenance_json, dispatch_floor_sequence
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, '[]', NULL, ?11, 0)",
                params![
                    synth_msg_id,
                    room.id,
                    tid_db,
                    serde_json::to_string(&synth_author).map_err(sql_err)?,
                    serde_json::to_string(&synth_kind).map_err(sql_err)?,
                    format!("子任务全部完成，唤醒 @{} 汇总结论", parent_bot.name),
                    parent_msg.root_request_id,
                    parent_msg.root_sequence,
                    parent_msg.hop.saturating_add(1),
                    now,
                    serde_json::to_string(&synth_prov).map_err(sql_err)?,
                ],
            )
            .map_err(sql_err)?;
        if inserted == 0 {
            return Ok(None);
        }
        let waiting_paused = parent_bot.paused;
        let status = if waiting_paused {
            BotGroupTurnStatus::WaitingPaused
        } else {
            BotGroupTurnStatus::Pending
        };
        tx.execute(
            "INSERT INTO bot_group_room_turns (
                operation_id, message_id, group_id, thread_id, turn_order,
                bot_id, bot_name, avatar_json, color, conversation_id,
                status, prompt, mailed_json, created_at
             ) VALUES (?1, ?2, ?3, ?4, 0, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
            params![
                woken_op_id,
                synth_msg_id,
                room.id,
                tid_db,
                parent_bot.id,
                parent_bot.name,
                serde_json::to_string(&parent_bot.avatar).map_err(sql_err)?,
                parent_bot.color,
                parent_seat.conversation_id,
                status.as_str(),
                prompt,
                serde_json::to_string(&child_bot_ids).map_err(sql_err)?,
                now,
            ],
        )
        .map_err(sql_err)?;
        Ok(Some(PreparedGroupTurnDelivery {
            group_id: room.id.clone(),
            thread_id: tid_opt,
            message_id: synth_msg_id,
            operation_id: woken_op_id,
            bot_id: parent_bot.id.clone(),
            conversation_id: parent_seat.conversation_id.clone(),
            prompt,
            is_compact: false,
            compact_instructions: None,
            waiting_paused,
            attachments: Vec::new(),
            is_remote: false,
            remote_environment_id: None,
            remote_bot_id: None,
            root_request_id: parent_msg.root_request_id,
        }))
    }

    /// Resumes an `AutoHopPaused` safety-fuse card with a fresh 6-hop budget (`hop = 1`).
    pub fn continue_paused_group_handoff(
        &self,
        group_id: &str,
        paused_message_id: &str,
    ) -> Result<Vec<PreparedGroupTurnDelivery>, String> {
        let all_bots = self.list_bots();
        self.with_conn(|conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(sql_err)?;
            let room = load_room_conn(&tx, group_id)?;
            let msg = load_message_conn(&tx, paused_message_id)?
                .ok_or_else(|| "暂停接力记录已不存在".to_string())?;
            if msg.group_id != group_id {
                return Err("该接力记录不属于当前群聊".into());
            }
            let BotGroupMessageKind::AutoHopPaused {
                from_bot_id,
                from_bot_name,
                paused_bot_ids,
                paused_bot_names,
                hop_count,
                resumed,
            } = msg.kind
            else {
                return Err("该消息不是待继续的自动接力熔断卡".into());
            };
            if resumed {
                return Ok(Vec::new());
            }
            let tid_opt = msg.thread_id.clone();
            let tid_db = thread_db_key(tid_opt.as_deref());
            let seats = room.active_members(tid_opt.as_deref())?.to_vec();

            let updated_kind = BotGroupMessageKind::AutoHopPaused {
                from_bot_id: from_bot_id.clone(),
                from_bot_name: from_bot_name.clone(),
                paused_bot_ids: paused_bot_ids.clone(),
                paused_bot_names,
                hop_count,
                resumed: true,
            };
            tx.execute(
                "UPDATE bot_group_room_messages SET kind_json = ?1 WHERE id = ?2",
                params![
                    serde_json::to_string(&updated_kind).map_err(sql_err)?,
                    paused_message_id
                ],
            )
            .map_err(sql_err)?;

            let (recent, _) =
                load_room_messages_conn(&tx, &room.id, tid_opt.as_deref(), None, 60)?;
            let root_post_body = load_message_conn(&tx, &msg.root_request_id)?
                .map(|m| m.text)
                .unwrap_or_default();
            let room_title = room.display_title(tid_opt.as_deref());
            let roster_facts = self.build_roster_facts(&room, &seats, &all_bots);
            let stopped_tasks = collect_stopped_tasks(&recent);
            let group_mem = self.read_group_memory_if_isolated(&room);
            let lead_id = match &room.reply_mode {
                BotGroupReplyMode::Bot { bot_id } => Some(bot_id.as_str()),
                _ => None,
            };
            let peer_prov = BotGroupProvenance {
                triggered_by: "peer_bot".to_string(),
                source_conversation_id: None,
                source_title: Some(from_bot_name.clone()),
                schedule_task_id: None,
                automation_id: None,
                note: false,
            };
            let now = now_secs();
            let mut deliveries = Vec::new();

            for target_bot_id in paused_bot_ids {
                let Some(target_bot) = all_bots.iter().find(|b| b.id == target_bot_id) else {
                    continue;
                };
                let Some(target_seat) = seats.iter().find(|s| s.bot_id == target_bot_id) else {
                    continue;
                };
                let handoff_msg_id = format!("resume:{paused_message_id}:{target_bot_id}");
                let woken_op_id = format!("{BOT_GROUP_OP_PREFIX}{}", Uuid::new_v4().simple());
                let ctx_json = build_incremental_context_json(
                    &recent,
                    target_seat,
                    None,
                    MAX_QUOTED_HISTORY_BYTES,
                    None,
                    None,
                    room.summary_up_to_sequence,
                );
                let headline = format!(
                    "主人确认继续群内自动接力，请响应队友「{from_bot_name}」先前的点名；原始请求背景如下"
                );
                let prompt = format_group_context_packet(&GroupContextPacketInput {
                    room_title: &room_title,
                    bot_id: &target_bot.id,
                    bot_name: &target_bot.name,
                    instructions: room.instructions.as_deref(),
                    folders: &room.folders,
                    isolated_memory: room.isolated_memory,
                    roster: &roster_facts,
                    parallel_siblings: &[],
                    stopped_tasks: &stopped_tasks,
                    group_memory_md: group_mem.as_deref(),
                    summary_text: room.summary_text.as_deref(),
                    summary_up_to_sequence: room.summary_up_to_sequence,
                    context_json: &ctx_json,
                    provenance: Some(&peer_prov),
                    quote: None,
                    attachments: &[],
                    headline: &headline,
                    post_id: &msg.root_request_id,
                    post_body: &root_post_body,
                    is_lead: lead_id == Some(target_bot.id.as_str()),
                });
                let handoff_author = BotGroupAuthor::Bot {
                    id: from_bot_id.clone(),
                    name: from_bot_name.clone(),
                };
                let handoff_kind = BotGroupMessageKind::MentionHandoff {
                    from_bot_id: from_bot_id.clone(),
                    from_bot_name: from_bot_name.clone(),
                    to_bot_id: target_bot.id.clone(),
                    to_bot_name: target_bot.name.clone(),
                };
                tx.execute(
                    "INSERT INTO bot_group_room_messages (
                        id, group_id, thread_id, author_json, kind_json, text,
                        root_request_id, root_sequence, hop, created_at,
                        attachments_json, quote_json, provenance_json, dispatch_floor_sequence
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 1, ?9, '[]', NULL, ?10, 0)",
                    params![
                        handoff_msg_id,
                        room.id,
                        tid_db,
                        serde_json::to_string(&handoff_author).map_err(sql_err)?,
                        serde_json::to_string(&handoff_kind).map_err(sql_err)?,
                        format!("继续协作：@{} 接力发言", target_bot.name),
                        msg.root_request_id,
                        0,
                        now,
                        serde_json::to_string(&peer_prov).map_err(sql_err)?,
                    ],
                )
                .map_err(sql_err)?;
                let seq = tx.last_insert_rowid();
                tx.execute(
                    "UPDATE bot_group_room_messages SET root_sequence = ?1 WHERE sequence = ?1",
                    params![seq],
                )
                .map_err(sql_err)?;

                let waiting_paused = target_bot.paused;
                let status = if waiting_paused {
                    BotGroupTurnStatus::WaitingPaused
                } else {
                    BotGroupTurnStatus::Pending
                };
                tx.execute(
                    "INSERT INTO bot_group_room_turns (
                        operation_id, message_id, group_id, thread_id, turn_order,
                        bot_id, bot_name, avatar_json, color, conversation_id,
                        status, prompt, created_at
                     ) VALUES (?1, ?2, ?3, ?4, 0, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                    params![
                        woken_op_id,
                        handoff_msg_id,
                        room.id,
                        tid_db,
                        target_bot.id,
                        target_bot.name,
                        serde_json::to_string(&target_bot.avatar).map_err(sql_err)?,
                        target_bot.color,
                        target_seat.conversation_id,
                        status.as_str(),
                        prompt,
                        now,
                    ],
                )
                .map_err(sql_err)?;

                deliveries.push(PreparedGroupTurnDelivery {
                    group_id: room.id.clone(),
                    thread_id: tid_opt.clone(),
                    message_id: handoff_msg_id,
                    operation_id: woken_op_id,
                    bot_id: target_bot.id.clone(),
                    conversation_id: target_seat.conversation_id.clone(),
                    prompt,
                    is_compact: false,
                    compact_instructions: None,
                    waiting_paused,
                    attachments: Vec::new(),
                    is_remote: false,
                    remote_environment_id: None,
                    remote_bot_id: None,
                    root_request_id: msg.root_request_id.clone(),
                });
            }

            tx.commit().map_err(sql_err)?;
            Ok(deliveries)
        })
    }

    /// Structured in-group `bot_send(action="assign")`: dispatches a subtask to a teammate, puts the
    /// caller's current turn into `WaitingPeer` so it automatically wakes to synthesize once all
    /// assigned children settle, refuses duplicate root-task fan-out to an already-running teammate,
    /// and returns cached output if that teammate already completed on the same `root_request_id`.
    #[allow(clippy::too_many_arguments)]
    pub fn commit_in_group_peer_assign(
        &self,
        caller_conversation_id: &str,
        target_ref: &str,
        subject: &str,
        body: &str,
        operation_key: Option<&str>,
    ) -> Result<(Value, Option<PreparedGroupTurnDelivery>), String> {
        self.commit_in_group_peer_dispatch(
            caller_conversation_id,
            target_ref,
            "assign",
            subject,
            body,
            false,
            operation_key,
            true,
        )
    }

    /// Structured in-group `bot_send(action="transfer")`: hands off ownership to a teammate without
    /// suspending the caller in `WaitingPeer`.
    pub fn commit_in_group_peer_transfer(
        &self,
        caller_conversation_id: &str,
        target_ref: &str,
        subject: &str,
        body: &str,
        operation_key: Option<&str>,
    ) -> Result<(Value, Option<PreparedGroupTurnDelivery>), String> {
        self.commit_in_group_peer_dispatch(
            caller_conversation_id,
            target_ref,
            "transfer",
            subject,
            body,
            false,
            operation_key,
            false,
        )
    }

    /// Structured in-group `bot_send(action="send")` from one group seat to another seat in the same room.
    #[allow(clippy::too_many_arguments)]
    pub fn commit_in_group_peer_send(
        &self,
        caller_conversation_id: &str,
        target_ref: &str,
        purpose: &str,
        subject: &str,
        body: &str,
        forbid_outside_destination: bool,
        operation_key: Option<&str>,
    ) -> Result<(Value, Option<PreparedGroupTurnDelivery>), String> {
        self.commit_in_group_peer_dispatch(
            caller_conversation_id,
            target_ref,
            purpose,
            subject,
            body,
            forbid_outside_destination,
            operation_key,
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn commit_in_group_peer_dispatch(
        &self,
        caller_conversation_id: &str,
        target_ref: &str,
        purpose: &str,
        subject: &str,
        body: &str,
        forbid_outside_destination: bool,
        operation_key: Option<&str>,
        suspend_parent_waiting_peer: bool,
    ) -> Result<(Value, Option<PreparedGroupTurnDelivery>), String> {
        if forbid_outside_destination {
            return Err(
                "群聊席位内的协作须留在本群房间内，请勿传 new_topic=true 或指定群外话题 ID".into(),
            );
        }
        let op_key = normalize_operation_key(operation_key)?;
        let binding = self
            .find_group_seat_by_conversation(caller_conversation_id)?
            .ok_or_else(|| "当前会话不在任何活跃群聊席位中".to_string())?;
        let target_bot = self
            .find_bot_by_name_or_id(target_ref)
            .ok_or_else(|| format!("未找到名为「{target_ref}」的数字员工"))?;
        if target_bot.id == binding.seat.bot_id {
            return Err("bot_self: 你已在该群席位会话中，请直接完成工作，无需向自己发信".into());
        }
        let seats = binding
            .room
            .active_members(binding.thread_id.as_deref())?
            .to_vec();
        let target_seat = seats
            .iter()
            .find(|s| s.bot_id == target_bot.id)
            .cloned()
            .ok_or_else(|| {
                format!(
                    "「{}」不是当前群聊「{}」的在席成员；群内协作只能发给同群队友",
                    target_bot.name, binding.room.name
                )
            })?;
        let caller_bot = self.get_bot(&binding.seat.bot_id)?;
        let all_bots = self.list_bots();
        let op_payload_hash = payload_fingerprint(&json!({
            "to": target_bot.id,
            "purpose": purpose,
            "subject": subject.trim(),
            "body": body.trim(),
            "waiting_peer": suspend_parent_waiting_peer,
        }));

        self.with_conn(|conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(sql_err)?;

            if let Some(key) = op_key {
                if let Some(stored) = lookup_group_operation_key(
                    &tx,
                    "peer_send",
                    caller_conversation_id,
                    key,
                    &op_payload_hash,
                )? {
                    let receipt: Value = serde_json::from_str(&stored).map_err(sql_err)?;
                    return Ok((receipt, None));
                }
            }

            // Locate caller's most recent turn in this seat to inherit root_request_id & hop, and mark `mailed`.
            let caller_turn: Option<(String, String, i64, u32, String, String)> = tx
                .query_row(
                    "SELECT t.operation_id, m.root_request_id, m.root_sequence, m.hop, t.mailed_json, t.waiting_for_ops_json
                     FROM bot_group_room_turns t
                     JOIN bot_group_room_messages m ON m.id = t.message_id
                     WHERE t.conversation_id = ?1
                     ORDER BY m.sequence DESC LIMIT 1",
                    params![caller_conversation_id],
                    |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get::<_, i64>(3)?.max(0) as u32,
                            r.get(4)?,
                            r.get(5)?,
                        ))
                    },
                )
                .optional()
                .map_err(sql_err)?;

            let (caller_op_id, root_req_id, root_seq, cur_hop, mut waiting_ops) = match caller_turn {
                Some((op_id, root_id, root_s, hop, mailed_raw, waiting_raw)) => {
                    if binding.seat.stopped_through_sequence >= root_s {
                        return Err("当前群聊请求已被停止，不再发出新的同群请求".into());
                    }
                    // For `assign`, refuse duplicate root-task fanout to an already-running teammate
                    // or return cached conclusion if they already completed on the same root_request_id!
                    if suspend_parent_waiting_peer {
                        let existing_target: Option<(String, String, Option<String>)> = tx
                            .query_row(
                                "SELECT t.operation_id, t.status, t.reply
                                 FROM bot_group_room_turns t
                                 JOIN bot_group_room_messages m ON m.id = t.message_id
                                 WHERE m.root_request_id = ?1 AND t.bot_id = ?2
                                 ORDER BY t.created_at DESC LIMIT 1",
                                params![root_id, target_bot.id],
                                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                            )
                            .optional()
                            .map_err(sql_err)?;
                        if let Some((existing_op, st_raw, existing_reply)) = existing_target {
                            let st = BotGroupTurnStatus::from_db(&st_raw);
                            if st.is_active() {
                                return Err(format!(
                                    "队友「{}」已在处理同一根请求（operation_id: {}），请勿重复派发",
                                    target_bot.name, existing_op
                                ));
                            }
                            if st == BotGroupTurnStatus::Completed {
                                if let Some(rep) = existing_reply.filter(|s| !s.trim().is_empty()) {
                                    let cached_receipt = json!({
                                        "status": "already_completed",
                                        "groupId": binding.room.id,
                                        "toBotId": target_bot.id,
                                        "toBotName": target_bot.name,
                                        "operationId": existing_op,
                                        "reply": rep,
                                        "next": "该队友已针对本轮请求给出完整答复，可直接采纳无需重复派活。"
                                    });
                                    tx.commit().map_err(sql_err)?;
                                    return Ok((cached_receipt, None));
                                }
                            }
                        }
                    }

                    let mut mailed: Vec<String> =
                        serde_json::from_str(&mailed_raw).unwrap_or_default();
                    if !mailed.contains(&target_bot.id) {
                        mailed.push(target_bot.id.clone());
                        tx.execute(
                            "UPDATE bot_group_room_turns SET mailed_json = ?1 WHERE operation_id = ?2",
                            params![serde_json::to_string(&mailed).map_err(sql_err)?, op_id],
                        )
                        .map_err(sql_err)?;
                    }
                    let w_ops: Vec<String> = serde_json::from_str(&waiting_raw).unwrap_or_default();
                    (Some(op_id), root_id, root_s, hop, w_ops)
                }
                None => (
                    None,
                    format!("peer_root_{}", Uuid::new_v4().simple()),
                    0,
                    0,
                    Vec::new(),
                ),
            };

            let next_hop = cur_hop.saturating_add(1);
            let tid_opt = binding.thread_id.clone();
            let tid_db = thread_db_key(tid_opt.as_deref());
            let now = now_secs();

            if next_hop > MAX_AUTO_HOPS {
                let pause_id = format!("pause:peer:{}", Uuid::new_v4().simple());
                let pause_kind = BotGroupMessageKind::AutoHopPaused {
                    from_bot_id: caller_bot.id.clone(),
                    from_bot_name: caller_bot.name.clone(),
                    paused_bot_ids: vec![target_bot.id.clone()],
                    paused_bot_names: vec![target_bot.name.clone()],
                    hop_count: cur_hop.max(MAX_AUTO_HOPS),
                    resumed: false,
                };
                let pause_author = BotGroupAuthor::Bot {
                    id: caller_bot.id.clone(),
                    name: caller_bot.name.clone(),
                };
                tx.execute(
                    "INSERT INTO bot_group_room_messages (
                        id, group_id, thread_id, author_json, kind_json, text,
                        root_request_id, root_sequence, hop, created_at,
                        attachments_json, quote_json, provenance_json, dispatch_floor_sequence
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, '[]', NULL, NULL, 0)",
                    params![
                        pause_id,
                        binding.room.id,
                        tid_db,
                        serde_json::to_string(&pause_author).map_err(sql_err)?,
                        serde_json::to_string(&pause_kind).map_err(sql_err)?,
                        format!(
                            "已连续自动协作 {} 轮，暂停向 @{} 发起自动请求",
                            MAX_AUTO_HOPS, target_bot.name
                        ),
                        root_req_id,
                        root_seq,
                        next_hop,
                        now,
                    ],
                )
                .map_err(sql_err)?;
                let paused_receipt = json!({
                    "status": "paused_hop_limit",
                    "groupId": binding.room.id,
                    "message": "本轮群内自动协作已达 6 轮上限，已在群聊中生成「继续协作」确认卡等待主人点击继续。"
                });
                if let Some(key) = op_key {
                    record_group_operation_key(
                        &tx,
                        "peer_send",
                        caller_conversation_id,
                        key,
                        &op_payload_hash,
                        &serde_json::to_string(&paused_receipt).map_err(sql_err)?,
                        now,
                    )?;
                }
                tx.commit().map_err(sql_err)?;
                return Ok((paused_receipt, None));
            }

            let ask_msg_id = format!("gpeer_{}", Uuid::new_v4().simple());
            let woken_op_id = format!("{BOT_GROUP_OP_PREFIX}{}", Uuid::new_v4().simple());
            let (recent, _) =
                load_room_messages_conn(&tx, &binding.room.id, tid_opt.as_deref(), None, 60)?;
            let room_title = binding.room.display_title(tid_opt.as_deref());
            let roster_facts = self.build_roster_facts(&binding.room, &seats, &all_bots);
            let stopped_tasks = collect_stopped_tasks(&recent);
            let group_mem = self.read_group_memory_if_isolated(&binding.room);
            let lead_id = match &binding.room.reply_mode {
                BotGroupReplyMode::Bot { bot_id } => Some(bot_id.as_str()),
                _ => None,
            };
            let peer_prov = BotGroupProvenance {
                triggered_by: "peer_bot".to_string(),
                source_conversation_id: None,
                source_title: Some(caller_bot.name.clone()),
                schedule_task_id: None,
                automation_id: None,
                note: false,
            };
            let ctx_json = build_incremental_context_json(
                &recent,
                &target_seat,
                None,
                MAX_QUOTED_HISTORY_BYTES,
                None,
                None,
                binding.room.summary_up_to_sequence,
            );
            let action_word = match purpose {
                "assign" => "委派子任务",
                "transfer" => "移交主责",
                "handoff" => "移交任务",
                _ => "提问",
            };
            let headline = format!(
                "同群队友「{}」通过 bot_send 向你{action_word}（主题：{subject}，可用 `bot_send(action=\"reply\", reply_to=\"{ask_msg_id}\", body=\"...\")` 答复，或直接输出最终答复）",
                caller_bot.name
            );
            let prompt = format_group_context_packet(&GroupContextPacketInput {
                room_title: &room_title,
                bot_id: &target_bot.id,
                bot_name: &target_bot.name,
                instructions: binding.room.instructions.as_deref(),
                folders: &binding.room.folders,
                isolated_memory: binding.room.isolated_memory,
                roster: &roster_facts,
                parallel_siblings: &[],
                stopped_tasks: &stopped_tasks,
                group_memory_md: group_mem.as_deref(),
                summary_text: binding.room.summary_text.as_deref(),
                summary_up_to_sequence: binding.room.summary_up_to_sequence,
                context_json: &ctx_json,
                provenance: Some(&peer_prov),
                quote: None,
                attachments: &[],
                headline: &headline,
                post_id: &ask_msg_id,
                post_body: body,
                is_lead: lead_id == Some(target_bot.id.as_str()),
            });

            let author = BotGroupAuthor::Bot {
                id: caller_bot.id.clone(),
                name: caller_bot.name.clone(),
            };
            let kind = BotGroupMessageKind::PeerAsk {
                from_bot_id: caller_bot.id.clone(),
                from_bot_name: caller_bot.name.clone(),
                to_bot_id: target_bot.id.clone(),
                to_bot_name: target_bot.name.clone(),
                purpose: purpose.to_string(),
                subject: subject.to_string(),
            };
            tx.execute(
                "INSERT INTO bot_group_room_messages (
                    id, group_id, thread_id, author_json, kind_json, text,
                    root_request_id, root_sequence, hop, created_at,
                    attachments_json, quote_json, provenance_json, dispatch_floor_sequence
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, '[]', NULL, ?11, 0)",
                params![
                    ask_msg_id,
                    binding.room.id,
                    tid_db,
                    serde_json::to_string(&author).map_err(sql_err)?,
                    serde_json::to_string(&kind).map_err(sql_err)?,
                    format!("{} 向 {} {action_word}：{subject}", caller_bot.name, target_bot.name),
                    root_req_id,
                    root_seq,
                    next_hop,
                    now,
                    serde_json::to_string(&peer_prov).map_err(sql_err)?,
                ],
            )
            .map_err(sql_err)?;
            let seq = tx.last_insert_rowid();
            if root_seq == 0 {
                tx.execute(
                    "UPDATE bot_group_room_messages SET root_sequence = ?1 WHERE sequence = ?1",
                    params![seq],
                )
                .map_err(sql_err)?;
            }

            let waiting_paused = target_bot.paused;
            let status = if waiting_paused {
                BotGroupTurnStatus::WaitingPaused
            } else {
                BotGroupTurnStatus::Pending
            };
            let parent_op_for_child = if suspend_parent_waiting_peer {
                caller_op_id.as_deref()
            } else {
                None
            };
            tx.execute(
                "INSERT INTO bot_group_room_turns (
                    operation_id, message_id, group_id, thread_id, turn_order,
                    bot_id, bot_name, avatar_json, color, conversation_id,
                    status, prompt, created_at, parent_operation_id
                 ) VALUES (?1, ?2, ?3, ?4, 0, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
                params![
                    woken_op_id,
                    ask_msg_id,
                    binding.room.id,
                    tid_db,
                    target_bot.id,
                    target_bot.name,
                    serde_json::to_string(&target_bot.avatar).map_err(sql_err)?,
                    target_bot.color,
                    target_seat.conversation_id,
                    status.as_str(),
                    prompt,
                    now,
                    parent_op_for_child,
                ],
            )
            .map_err(sql_err)?;

            if suspend_parent_waiting_peer {
                if let Some(ref p_op) = caller_op_id {
                    if !waiting_ops.contains(&woken_op_id) {
                        waiting_ops.push(woken_op_id.clone());
                    }
                    tx.execute(
                        "UPDATE bot_group_room_turns
                         SET status = 'waiting_peer', waiting_for_ops_json = ?1
                         WHERE operation_id = ?2",
                        params![serde_json::to_string(&waiting_ops).map_err(sql_err)?, p_op],
                    )
                    .map_err(sql_err)?;
                }
            }

            let receipt = json!({
                "messageId": ask_msg_id,
                "operationId": woken_op_id,
                "groupId": binding.room.id,
                "toBotId": target_bot.id,
                "toBotName": target_bot.name,
                "purpose": purpose,
                "waitingPeer": suspend_parent_waiting_peer,
                "delivery": if waiting_paused { "waiting_paused" } else { "pending" },
                "next": if suspend_parent_waiting_peer {
                    "子任务已派发，你的当前回合已挂起等待队友完成；所有子任务结算后系统将自动汇总唤醒你给出最终答复，请立即结束本轮（可简短回复或输出 NO_REPLY）。"
                } else {
                    "请求已投递到本群队友席位，可结束当前回合并等待房间唤醒。"
                }
            });
            if let Some(key) = op_key {
                record_group_operation_key(
                    &tx,
                    "peer_send",
                    caller_conversation_id,
                    key,
                    &op_payload_hash,
                    &serde_json::to_string(&receipt).map_err(sql_err)?,
                    now,
                )?;
            }
            tx.commit().map_err(sql_err)?;
            Ok((
                receipt,
                Some(PreparedGroupTurnDelivery {
                    group_id: binding.room.id,
                    thread_id: tid_opt,
                    message_id: ask_msg_id,
                    operation_id: woken_op_id,
                    bot_id: target_bot.id,
                    conversation_id: target_seat.conversation_id,
                    prompt,
                    is_compact: false,
                    compact_instructions: None,
                    waiting_paused,
                    attachments: Vec::new(),
                    is_remote: false,
                    remote_environment_id: None,
                    remote_bot_id: None,
                    root_request_id: root_req_id,
                }),
            ))
        })
    }

    /// Structured in-group `bot_send(action="reply", reply_to="gpeer_*")` waking the asking seat,
    /// or recording a silent progress/acknowledgement receipt without waking the asker.
    pub fn commit_in_group_peer_reply(
        &self,
        caller_conversation_id: &str,
        reply_to_message_id: &str,
        body: &str,
        reply_kind: Option<&str>,
        operation_key: Option<&str>,
    ) -> Result<(Value, Option<PreparedGroupTurnDelivery>), String> {
        let op_key = normalize_operation_key(operation_key)?;
        let normalized_kind = match reply_kind.map(str::trim).filter(|s| !s.is_empty()) {
            None => "answer".to_string(),
            Some(raw) => {
                let lower = raw.to_ascii_lowercase();
                if matches!(
                    lower.as_str(),
                    "answer"
                        | "completed"
                        | "follow_up"
                        | "needs_input"
                        | "correction"
                        | "blocked"
                        | "failed"
                        | "progress"
                        | "acknowledged"
                        | "accepted"
                ) {
                    lower
                } else {
                    return Err(format!("不支持的群聊回复类型 kind: {raw}"));
                }
            }
        };
        let is_silent = matches!(
            normalized_kind.as_str(),
            "progress" | "acknowledged" | "accepted"
        );
        let binding = self
            .find_group_seat_by_conversation(caller_conversation_id)?
            .ok_or_else(|| "当前会话不在活跃群聊席位中".to_string())?;
        let replier_bot = self.get_bot(&binding.seat.bot_id)?;
        let all_bots = self.list_bots();
        let op_payload_hash = payload_fingerprint(&json!({
            "reply_to": reply_to_message_id,
            "kind": normalized_kind,
            "body": body.trim(),
        }));

        self.with_conn(|conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(sql_err)?;

            if let Some(key) = op_key {
                if let Some(stored) = lookup_group_operation_key(
                    &tx,
                    "peer_reply",
                    caller_conversation_id,
                    key,
                    &op_payload_hash,
                )? {
                    let receipt: Value = serde_json::from_str(&stored).map_err(sql_err)?;
                    return Ok((receipt, None));
                }
            }

            let ask_msg = load_message_conn(&tx, reply_to_message_id)?
                .ok_or_else(|| "引用的同群请求消息不存在".to_string())?;
            if ask_msg.group_id != binding.room.id || ask_msg.thread_id != binding.thread_id {
                return Err("不能跨群或跨子话题回复同群请求".into());
            }
            let BotGroupMessageKind::PeerAsk {
                from_bot_id: asker_bot_id,
                to_bot_id: expected_replier_bot_id,
                subject,
                ..
            } = &ask_msg.kind
            else {
                return Err("引用的消息不是同群提问/移交请求".into());
            };

            if replier_bot.id != *expected_replier_bot_id {
                return Err("只有该同群请求的收件数字员工可以回复此请求".into());
            }

            let now = now_secs();

            // Attach `peer_answer` onto the replier's turn on `ask_msg`.
            // For silent receipts (`progress` / `acknowledged` / `accepted`), record progress without
            // marking `mailed` or waking the asker so no redundant turn loop is triggered.
            if let Some(replier_turn) = ask_msg.turns.iter().find(|t| t.bot_id == replier_bot.id) {
                let mut mailed = replier_turn.mailed.clone();
                if !is_silent && !mailed.contains(asker_bot_id) {
                    mailed.push(asker_bot_id.clone());
                }
                let combined_answer = match replier_turn.peer_answer.as_deref() {
                    Some(prev) if !prev.trim().is_empty() => format!("{prev}\n\n{}", body.trim()),
                    _ => body.trim().to_string(),
                };
                tx.execute(
                    "UPDATE bot_group_room_turns
                     SET peer_answer = ?1, mailed_json = ?2
                     WHERE operation_id = ?3",
                    params![
                        truncate_utf8_tail(&combined_answer, 12_000),
                        serde_json::to_string(&mailed).map_err(sql_err)?,
                        replier_turn.operation_id,
                    ],
                )
                .map_err(sql_err)?;
            }

            if is_silent {
                let silent_receipt = json!({
                    "status": "recorded_silent",
                    "kind": normalized_kind,
                    "silent": true,
                    "groupId": binding.room.id,
                    "replyTo": reply_to_message_id,
                    "toBotId": asker_bot_id,
                });
                if let Some(key) = op_key {
                    record_group_operation_key(
                        &tx,
                        "peer_reply",
                        caller_conversation_id,
                        key,
                        &op_payload_hash,
                        &serde_json::to_string(&silent_receipt).map_err(sql_err)?,
                        now,
                    )?;
                }
                tx.commit().map_err(sql_err)?;
                return Ok((silent_receipt, None));
            }

            let seats = binding
                .room
                .active_members(binding.thread_id.as_deref())?
                .to_vec();
            let Some(asker_seat) = seats.iter().find(|s| &s.bot_id == asker_bot_id).cloned() else {
                let receipt =
                    json!({ "status": "recorded_asker_left", "groupId": binding.room.id });
                if let Some(key) = op_key {
                    record_group_operation_key(
                        &tx,
                        "peer_reply",
                        caller_conversation_id,
                        key,
                        &op_payload_hash,
                        &serde_json::to_string(&receipt).map_err(sql_err)?,
                        now,
                    )?;
                }
                tx.commit().map_err(sql_err)?;
                return Ok((receipt, None));
            };
            if asker_seat.stopped_through_sequence >= ask_msg.root_sequence {
                let receipt = json!({ "status": "recorded_stopped", "groupId": binding.room.id });
                if let Some(key) = op_key {
                    record_group_operation_key(
                        &tx,
                        "peer_reply",
                        caller_conversation_id,
                        key,
                        &op_payload_hash,
                        &serde_json::to_string(&receipt).map_err(sql_err)?,
                        now,
                    )?;
                }
                tx.commit().map_err(sql_err)?;
                return Ok((receipt, None));
            }
            let asker_bot = self.get_bot(asker_bot_id)?;
            let next_hop = ask_msg.hop.saturating_add(1);
            let tid_opt = binding.thread_id.clone();
            let tid_db = thread_db_key(tid_opt.as_deref());

            if next_hop > MAX_AUTO_HOPS {
                let pause_id = format!("pause:reply:{}", Uuid::new_v4().simple());
                let pause_kind = BotGroupMessageKind::AutoHopPaused {
                    from_bot_id: replier_bot.id.clone(),
                    from_bot_name: replier_bot.name.clone(),
                    paused_bot_ids: vec![asker_bot.id.clone()],
                    paused_bot_names: vec![asker_bot.name.clone()],
                    hop_count: ask_msg.hop.max(MAX_AUTO_HOPS),
                    resumed: false,
                };
                let pause_author = BotGroupAuthor::Bot {
                    id: replier_bot.id.clone(),
                    name: replier_bot.name.clone(),
                };
                tx.execute(
                    "INSERT INTO bot_group_room_messages (
                        id, group_id, thread_id, author_json, kind_json, text,
                        root_request_id, root_sequence, hop, created_at
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                    params![
                        pause_id,
                        binding.room.id,
                        tid_db,
                        serde_json::to_string(&pause_author).map_err(sql_err)?,
                        serde_json::to_string(&pause_kind).map_err(sql_err)?,
                        format!(
                            "已连续自动协作 {} 轮，暂停自动唤醒 @{}",
                            MAX_AUTO_HOPS, asker_bot.name
                        ),
                        ask_msg.root_request_id,
                        ask_msg.root_sequence,
                        next_hop,
                        now,
                    ],
                )
                .map_err(sql_err)?;
                let paused_receipt = json!({
                    "status": "paused_hop_limit",
                    "groupId": binding.room.id
                });
                if let Some(key) = op_key {
                    record_group_operation_key(
                        &tx,
                        "peer_reply",
                        caller_conversation_id,
                        key,
                        &op_payload_hash,
                        &serde_json::to_string(&paused_receipt).map_err(sql_err)?,
                        now,
                    )?;
                }
                tx.commit().map_err(sql_err)?;
                return Ok((paused_receipt, None));
            }

            let wake_msg_id = format!("greply_{}", Uuid::new_v4().simple());
            let woken_op_id = format!("{BOT_GROUP_OP_PREFIX}{}", Uuid::new_v4().simple());
            let (recent, _) =
                load_room_messages_conn(&tx, &binding.room.id, tid_opt.as_deref(), None, 60)?;
            let room_title = binding.room.display_title(tid_opt.as_deref());
            let roster_facts = self.build_roster_facts(&binding.room, &seats, &all_bots);
            let stopped_tasks = collect_stopped_tasks(&recent);
            let group_mem = self.read_group_memory_if_isolated(&binding.room);
            let lead_id = match &binding.room.reply_mode {
                BotGroupReplyMode::Bot { bot_id } => Some(bot_id.as_str()),
                _ => None,
            };
            let peer_prov = BotGroupProvenance {
                triggered_by: "peer_bot".to_string(),
                source_conversation_id: None,
                source_title: Some(replier_bot.name.clone()),
                schedule_task_id: None,
                automation_id: None,
                note: false,
            };
            let ctx_json = build_incremental_context_json(
                &recent,
                &asker_seat,
                None,
                MAX_QUOTED_HISTORY_BYTES,
                None,
                None,
                binding.room.summary_up_to_sequence,
            );
            let headline = format!(
                "同群队友「{}」已答复你关于「{subject}」的请求",
                replier_bot.name
            );
            let prompt = format_group_context_packet(&GroupContextPacketInput {
                room_title: &room_title,
                bot_id: &asker_bot.id,
                bot_name: &asker_bot.name,
                instructions: binding.room.instructions.as_deref(),
                folders: &binding.room.folders,
                isolated_memory: binding.room.isolated_memory,
                roster: &roster_facts,
                parallel_siblings: &[],
                stopped_tasks: &stopped_tasks,
                group_memory_md: group_mem.as_deref(),
                summary_text: binding.room.summary_text.as_deref(),
                summary_up_to_sequence: binding.room.summary_up_to_sequence,
                context_json: &ctx_json,
                provenance: Some(&peer_prov),
                quote: None,
                attachments: &[],
                headline: &headline,
                post_id: &wake_msg_id,
                post_body: body,
                is_lead: lead_id == Some(asker_bot.id.as_str()),
            });

            let author = BotGroupAuthor::Bot {
                id: replier_bot.id.clone(),
                name: replier_bot.name.clone(),
            };
            let kind = BotGroupMessageKind::PeerReplyWake {
                from_bot_id: replier_bot.id.clone(),
                from_bot_name: replier_bot.name.clone(),
                to_bot_id: asker_bot.id.clone(),
                to_bot_name: asker_bot.name.clone(),
            };
            tx.execute(
                "INSERT INTO bot_group_room_messages (
                    id, group_id, thread_id, author_json, kind_json, text,
                    root_request_id, root_sequence, hop, created_at,
                    attachments_json, quote_json, provenance_json, dispatch_floor_sequence
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, '[]', NULL, ?11, 0)",
                params![
                    wake_msg_id,
                    binding.room.id,
                    tid_db,
                    serde_json::to_string(&author).map_err(sql_err)?,
                    serde_json::to_string(&kind).map_err(sql_err)?,
                    format!("{} 答复了 {}", replier_bot.name, asker_bot.name),
                    ask_msg.root_request_id,
                    ask_msg.root_sequence,
                    next_hop,
                    now,
                    serde_json::to_string(&peer_prov).map_err(sql_err)?,
                ],
            )
            .map_err(sql_err)?;

            let waiting_paused = asker_bot.paused;
            let status = if waiting_paused {
                BotGroupTurnStatus::WaitingPaused
            } else {
                BotGroupTurnStatus::Pending
            };
            tx.execute(
                "INSERT INTO bot_group_room_turns (
                    operation_id, message_id, group_id, thread_id, turn_order,
                    bot_id, bot_name, avatar_json, color, conversation_id,
                    status, prompt, created_at
                 ) VALUES (?1, ?2, ?3, ?4, 0, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                params![
                    woken_op_id,
                    wake_msg_id,
                    binding.room.id,
                    tid_db,
                    asker_bot.id,
                    asker_bot.name,
                    serde_json::to_string(&asker_bot.avatar).map_err(sql_err)?,
                    asker_bot.color,
                    asker_seat.conversation_id,
                    status.as_str(),
                    prompt,
                    now,
                ],
            )
            .map_err(sql_err)?;

            let receipt = json!({
                "messageId": wake_msg_id,
                "operationId": woken_op_id,
                "groupId": binding.room.id,
                "toBotId": asker_bot.id,
                "kind": normalized_kind,
                "delivery": if waiting_paused { "waiting_paused" } else { "pending" }
            });
            if let Some(key) = op_key {
                record_group_operation_key(
                    &tx,
                    "peer_reply",
                    caller_conversation_id,
                    key,
                    &op_payload_hash,
                    &serde_json::to_string(&receipt).map_err(sql_err)?,
                    now,
                )?;
            }
            tx.commit().map_err(sql_err)?;
            Ok((
                receipt,
                Some(PreparedGroupTurnDelivery {
                    group_id: binding.room.id,
                    thread_id: tid_opt,
                    message_id: wake_msg_id,
                    operation_id: woken_op_id,
                    bot_id: asker_bot.id,
                    conversation_id: asker_seat.conversation_id,
                    prompt,
                    is_compact: false,
                    compact_instructions: None,
                    waiting_paused,
                    attachments: Vec::new(),
                    is_remote: false,
                    remote_environment_id: None,
                    remote_bot_id: None,
                    root_request_id: ask_msg.root_request_id,
                }),
            ))
        })
    }

    /// Advances `stopped_through_sequence` on targeted seats (all or a single `bot_id`), marks active
    /// turns `Stopped`, and returns `(updated_room, stopped_seat_conversations, cancelled_operation_ids)`.
    pub fn stop_group_room(
        &self,
        group_id: &str,
        thread_id: Option<&str>,
        bot_id: Option<&str>,
    ) -> Result<(BotGroupRoom, Vec<String>, Vec<String>), String> {
        let (room, stopped_convs, cancelled_ops, _wakes) =
            self.stop_group_room_with_wakes(group_id, thread_id, bot_id)?;
        Ok((room, stopped_convs, cancelled_ops))
    }

    /// Stops targeted seat turns and wakes any surviving `WaitingPeer` parent turn whose assigned
    /// child turn was stopped so the parent never deadlocks.
    pub fn stop_group_room_with_wakes(
        &self,
        group_id: &str,
        thread_id: Option<&str>,
        bot_id: Option<&str>,
    ) -> Result<
        (
            BotGroupRoom,
            Vec<String>,
            Vec<String>,
            Vec<PreparedGroupTurnDelivery>,
        ),
        String,
    > {
        let all_bots = self.list_bots();
        self.with_conn(|conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(sql_err)?;
            let mut room = load_room_conn(&tx, group_id)?;
            let latest_seq = latest_room_sequence_conn(&tx, group_id, thread_id)?;
            let now = now_secs();
            let mut stopped_convs = Vec::new();

            let seats_mut: &mut Vec<BotGroupMemberSeat> = match normalize_thread_id(thread_id) {
                None => &mut room.members,
                Some(tid) => {
                    &mut room
                        .threads
                        .iter_mut()
                        .find(|t| t.id == tid)
                        .ok_or_else(|| "该群子话题已不存在".to_string())?
                        .members
                }
            };

            for seat in seats_mut.iter_mut() {
                if bot_id.is_none_or(|target| target == seat.bot_id) {
                    seat.stopped_through_sequence = seat.stopped_through_sequence.max(latest_seq);
                    stopped_convs.push(seat.conversation_id.clone());
                }
            }

            let mut cancelled_ops = Vec::new();
            let mut affected_parent_ops: Vec<String> = Vec::new();
            for cid in &stopped_convs {
                let mut stmt = tx
                    .prepare_cached(
                        "SELECT operation_id, parent_operation_id FROM bot_group_room_turns
                         WHERE conversation_id = ?1 AND status IN ('pending','waiting_paused','waiting_peer','running')",
                    )
                    .map_err(sql_err)?;
                let rows = stmt
                    .query_map(params![cid], |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
                    })
                    .map_err(sql_err)?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(sql_err)?;
                for (op_id, parent_op) in rows {
                    cancelled_ops.push(op_id);
                    if let Some(pid) = parent_op {
                        if !affected_parent_ops.contains(&pid) {
                            affected_parent_ops.push(pid);
                        }
                    }
                }
                tx.execute(
                    "UPDATE bot_group_room_turns
                     SET status = 'stopped', completed_at = COALESCE(completed_at, ?1)
                     WHERE conversation_id = ?2 AND status IN ('pending','waiting_paused','waiting_peer','running')",
                    params![now, cid],
                )
                .map_err(sql_err)?;
            }

            room.revision += 1;
            room.updated_at = now;
            save_room_conn(&tx, &room)?;

            let mut wake_deliveries = Vec::new();
            for parent_op_id in &affected_parent_ops {
                if let Some(wake) = self.maybe_wake_waiting_peer_parent_tx(
                    &tx,
                    &room,
                    &all_bots,
                    parent_op_id,
                    now,
                )? {
                    wake_deliveries.push(wake);
                }
            }
            tx.commit().map_err(sql_err)?;
            Ok((room, stopped_convs, cancelled_ops, wake_deliveries))
        })
    }

    pub fn claim_paused_group_turns_for_bot(
        &self,
        bot_id: &str,
    ) -> Result<Vec<PreparedGroupTurnDelivery>, String> {
        self.with_conn(|conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(sql_err)?;
            let rows = {
                let mut stmt = tx
                    .prepare_cached(
                        "SELECT t.operation_id, t.message_id, t.group_id, t.thread_id, t.conversation_id, t.prompt,
                                m.attachments_json, m.root_request_id
                         FROM bot_group_room_turns t
                         JOIN bot_group_room_messages m ON m.id = t.message_id
                         WHERE t.bot_id = ?1 AND t.status = 'waiting_paused'
                         ORDER BY t.created_at ASC, t.turn_order ASC",
                    )
                    .map_err(sql_err)?;
                let mapped = stmt
                    .query_map(params![bot_id], |r| {
                        let tid: String = r.get(3)?;
                        let prompt: String = r.get(5)?;
                        let att_raw: String = r.get(6)?;
                        let root_req: String = r.get(7)?;
                        let is_compact = prompt == "/compact" || prompt.starts_with("/compact ");
                        let compact_instructions = prompt
                            .strip_prefix("/compact")
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string);
                        Ok(PreparedGroupTurnDelivery {
                            operation_id: r.get(0)?,
                            message_id: r.get(1)?,
                            group_id: r.get(2)?,
                            thread_id: (!tid.is_empty()).then_some(tid),
                            bot_id: bot_id.to_string(),
                            conversation_id: r.get(4)?,
                            prompt,
                            is_compact,
                            compact_instructions,
                            waiting_paused: false,
                            attachments: serde_json::from_str(&att_raw).unwrap_or_default(),
                            is_remote: false,
                            remote_environment_id: None,
                            remote_bot_id: None,
                            root_request_id: root_req,
                        })
                    })
                    .map_err(sql_err)?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(sql_err)?;
                mapped
            };
            if !rows.is_empty() {
                tx.execute(
                    "UPDATE bot_group_room_turns SET status = 'pending'
                     WHERE bot_id = ?1 AND status = 'waiting_paused'",
                    params![bot_id],
                )
                .map_err(sql_err)?;
            }
            tx.commit().map_err(sql_err)?;
            Ok(rows)
        })
    }

    pub fn pending_group_turn_deliveries(&self) -> Result<Vec<PreparedGroupTurnDelivery>, String> {
        let all_bots = self.list_bots();
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT t.operation_id, t.message_id, t.group_id, t.thread_id, t.bot_id, t.conversation_id, t.prompt,
                            m.attachments_json, m.root_request_id
                     FROM bot_group_room_turns t
                     JOIN bot_group_room_messages m ON m.id = t.message_id
                     WHERE t.status IN ('pending','running')
                     ORDER BY t.created_at ASC, t.turn_order ASC",
                )
                .map_err(sql_err)?;
            let rows = stmt
                .query_map([], |r| {
                    let tid: String = r.get(3)?;
                    let bot_id: String = r.get(4)?;
                    let prompt: String = r.get(6)?;
                    let att_raw: String = r.get(7)?;
                    let root_req: String = r.get(8)?;
                    let is_compact = prompt == "/compact" || prompt.starts_with("/compact ");
                    let compact_instructions = prompt
                        .strip_prefix("/compact")
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    let is_remote = is_remote_member_key(&bot_id);
                    let (remote_environment_id, remote_bot_id, paused) = if is_remote {
                        let parsed = parse_remote_member_key(&bot_id);
                        (
                            parsed.map(|(e, _)| e.to_string()),
                            parsed.map(|(_, b)| b.to_string()),
                            false,
                        )
                    } else {
                        let p = all_bots
                            .iter()
                            .find(|b| b.id == bot_id)
                            .is_none_or(|b| b.paused);
                        (None, None, p)
                    };
                    Ok(PreparedGroupTurnDelivery {
                        operation_id: r.get(0)?,
                        message_id: r.get(1)?,
                        group_id: r.get(2)?,
                        thread_id: (!tid.is_empty()).then_some(tid),
                        bot_id,
                        conversation_id: r.get(5)?,
                        prompt,
                        is_compact,
                        compact_instructions,
                        waiting_paused: paused,
                        attachments: serde_json::from_str(&att_raw).unwrap_or_default(),
                        is_remote,
                        remote_environment_id,
                        remote_bot_id,
                        root_request_id: root_req,
                    })
                })
                .map_err(sql_err)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(sql_err)?;
            Ok(rows)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bots::types::BotCreateInput;

    fn make_test_store() -> (tempfile::TempDir, BotStore, Bot, Bot, Bot) {
        let dir = tempfile::tempdir().unwrap();
        let store = BotStore::open(dir.path().to_path_buf()).unwrap();
        let (a, _) = store
            .create_bot(BotCreateInput {
                name: "架构师".into(),
                ..Default::default()
            })
            .unwrap();
        let (b, _) = store
            .create_bot(BotCreateInput {
                name: "前端专家".into(),
                ..Default::default()
            })
            .unwrap();
        let (c, _) = store
            .create_bot(BotCreateInput {
                name: "测试管家".into(),
                ..Default::default()
            })
            .unwrap();
        (dir, store, a, b, c)
    }

    #[test]
    fn group_room_lifecycle_threads_handoffs_and_six_hop_fuse() {
        let (_dir, store, a, b, c) = make_test_store();
        let room = store
            .create_group_room(
                BotGroupCreateInput {
                    name: "核心研发群".into(),
                    bot_ids: vec![a.id.clone(), b.id.clone(), c.id.clone()],
                    reply_mode: None,
                    ..Default::default()
                },
                |_| mint_group_seat_conversation_id(),
            )
            .unwrap();
        assert_eq!(
            room.reply_mode,
            BotGroupReplyMode::Bot {
                bot_id: a.id.clone()
            }
        );
        assert_eq!(room.members.len(), 3);
        assert!(room.isolated_memory);

        // 1. Default reply mode routes to first bot (`架构师`)
        let (msg1, deliveries1) = store
            .commit_owner_group_post(BotGroupSendInput {
                group_id: room.id.clone(),
                thread_id: None,
                revision: room.revision,
                message_id: "post_1".into(),
                text: "大家先把登录模块拆一下".into(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(deliveries1.len(), 1);
        assert_eq!(deliveries1[0].bot_id, a.id);
        assert!(
            deliveries1[0].prompt.len()
                <= super::super::group_mentions::MAX_GROUP_PROMPT_UTF8_BYTES
        );

        // Idempotent replay of same message_id creates zero duplicate deliveries
        let (replayed, replay_deliv) = store
            .commit_owner_group_post(BotGroupSendInput {
                group_id: room.id.clone(),
                thread_id: None,
                revision: room.revision,
                message_id: "post_1".into(),
                text: "大家先把登录模块拆一下".into(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(replayed.sequence, msg1.sequence);
        assert!(replay_deliv.is_empty());

        // 2. Walk 6 automatic `@Name` handoffs and verify the 7th triggers `AutoHopPaused` fuse!
        let mut current_op = deliveries1[0].operation_id.clone();
        let mut speaker_is_a = true;
        for hop in 1..=MAX_AUTO_HOPS {
            let next_name = if speaker_is_a {
                "前端专家"
            } else {
                "架构师"
            };
            let reply = format!("第 {hop} 步方案确认，请 @{next_name} 接力核对");
            let (_, handoffs) = store
                .settle_group_turn_and_plan_handoffs(
                    &current_op,
                    BotGroupTurnStatus::Completed,
                    Some(&reply),
                    Some(800),
                    None,
                )
                .unwrap()
                .unwrap();
            assert_eq!(handoffs.len(), 1, "hop {hop} should wake 1 peer");
            current_op = handoffs[0].operation_id.clone();
            speaker_is_a = !speaker_is_a;
        }

        // Hop 7 exceeds MAX_AUTO_HOPS (6) -> zero automatic deliveries, inserts `AutoHopPaused` card!
        let next_name = if speaker_is_a {
            "前端专家"
        } else {
            "架构师"
        };
        let (_, fuse_deliveries) = store
            .settle_group_turn_and_plan_handoffs(
                &current_op,
                BotGroupTurnStatus::Completed,
                Some(&format!("还要再改一轮，请 @{next_name} 再看下")),
                Some(500),
                None,
            )
            .unwrap()
            .unwrap();
        assert!(fuse_deliveries.is_empty());

        let page = store
            .read_group_room_page(&room.id, None, None, Some(20))
            .unwrap();
        let paused_card = page.messages.last().unwrap();
        assert!(matches!(
            paused_card.kind,
            BotGroupMessageKind::AutoHopPaused { resumed: false, .. }
        ));

        // Clicking "Continue" on the fuse card resumes with a fresh hop budget
        // AND preserves the original human `root_request_id`!
        let resumed_deliveries = store
            .continue_paused_group_handoff(&room.id, &paused_card.id)
            .unwrap();
        assert_eq!(resumed_deliveries.len(), 1);
        let page_after_resume = store
            .read_group_room_page(&room.id, None, None, Some(30))
            .unwrap();
        let resumed_msg = page_after_resume.messages.last().unwrap();
        assert_eq!(resumed_msg.root_request_id, msg1.id);
        assert_eq!(resumed_msg.hop, 1);

        // 3. Sub-thread creation allocates independent fresh seat conversations
        let (room_with_thread, thread) = store
            .create_group_thread(&room.id, None, |_| mint_group_seat_conversation_id())
            .unwrap();
        assert_eq!(thread.members.len(), 3);
        assert_ne!(
            thread.members[0].conversation_id,
            room_with_thread.members[0].conversation_id
        );

        // 4. Stop advances `stopped_through_sequence` and blocks late handoffs
        let (_, thread_deliv) = store
            .commit_owner_group_post(BotGroupSendInput {
                group_id: room.id.clone(),
                thread_id: Some(thread.id.clone()),
                revision: room_with_thread.revision,
                message_id: "t_post_1".into(),
                text: "@架构师 评审支付重构".into(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(thread_deliv.len(), 1);
        let (_, stopped_convs, cancelled_ops) = store
            .stop_group_room(&room.id, Some(&thread.id), None)
            .unwrap();
        assert_eq!(stopped_convs.len(), 3);
        assert_eq!(cancelled_ops, vec![thread_deliv[0].operation_id.clone()]);
    }

    #[test]
    fn in_group_peer_send_marks_mailed_and_prevents_duplicate_mention_handoff() {
        let (_dir, store, a, b, _c) = make_test_store();
        let room = store
            .create_group_room(
                BotGroupCreateInput {
                    name: "双人组".into(),
                    bot_ids: vec![a.id.clone(), b.id.clone()],
                    reply_mode: None,
                    ..Default::default()
                },
                |_| mint_group_seat_conversation_id(),
            )
            .unwrap();
        let (_, deliv) = store
            .commit_owner_group_post(BotGroupSendInput {
                group_id: room.id.clone(),
                thread_id: None,
                revision: room.revision,
                message_id: "p1".into(),
                text: "@架构师 查一下前端构建配置".into(),
                ..Default::default()
            })
            .unwrap();
        let a_seat_conv = room.members[0].conversation_id.clone();

        // A calls `bot_send` to B inside the group room
        let (receipt, peer_deliv) = store
            .commit_in_group_peer_send(
                &a_seat_conv,
                "前端专家",
                "question",
                "Vite 分包策略",
                "请看下 vite.config.ts",
                false,
                Some("op-peer-send-1"),
            )
            .unwrap();
        assert!(peer_deliv.is_some());
        assert_eq!(receipt["toBotId"], b.id);

        // Replaying same operation_key + same args returns cached receipt and zero duplicate deliveries
        let (replay_receipt, replay_deliv) = store
            .commit_in_group_peer_send(
                &a_seat_conv,
                "前端专家",
                "question",
                "Vite 分包策略",
                "请看下 vite.config.ts",
                false,
                Some("op-peer-send-1"),
            )
            .unwrap();
        assert_eq!(replay_receipt["messageId"], receipt["messageId"]);
        assert!(replay_deliv.is_none());

        // Same operation_key + different body returns conflict error
        let conflict = store
            .commit_in_group_peer_send(
                &a_seat_conv,
                "前端专家",
                "question",
                "Vite 分包策略",
                "不同内容",
                false,
                Some("op-peer-send-1"),
            )
            .unwrap_err();
        assert!(conflict.contains("operation_key"));

        // Now A finishes its turn AND mentions `@前端专家` in prose -> must NOT wake B a second time!
        let (_, extra_handoffs) = store
            .settle_group_turn_and_plan_handoffs(
                &deliv[0].operation_id,
                BotGroupTurnStatus::Completed,
                Some("我已经发消息问了 @前端专家，等他回复。"),
                Some(400),
                None,
            )
            .unwrap()
            .unwrap();
        assert!(
            extra_handoffs.is_empty(),
            "mailed peer must not be woken twice by prose @mention"
        );
    }

    #[test]
    fn quoted_room_history_truncates_oversized_entry_instead_of_wiping_to_empty() {
        let teammates = vec![
            NamedMember {
                id: "b1".into(),
                name: "架构师".into(),
                slug: Some("arch".into()),
            },
            NamedMember {
                id: "b2".into(),
                name: "前端专家".into(),
                slug: Some("fe".into()),
            },
        ];
        let huge_ctx_entry = json!([
            {
                "author": { "kind": "bot", "id": "b1", "name": "架构师" },
                "text": format!("历史背景：{}", "核心接口字段定义与鉴权规则".repeat(2000))
            }
        ])
        .to_string();
        let long_body = "需求说明：".to_string() + &"详细验收条件。".repeat(400);
        let prompt = format_group_turn_prompt(
            "研发群",
            "前端专家",
            &teammates,
            &huge_ctx_entry,
            "主人在群聊中发言",
            "bgm_long",
            &long_body,
        );
        assert!(prompt.len() <= super::super::group_mentions::MAX_GROUP_PROMPT_UTF8_BYTES);
        let open_pos = prompt.find("<quoted_room_history").unwrap();
        let start = prompt[open_pos..].find(">\n").unwrap() + open_pos + 2;
        let end = prompt.find("\n</quoted_room_history>").unwrap();
        let ctx_slice = &prompt[start..end];
        assert_ne!(
            ctx_slice.trim(),
            "[]",
            "must keep truncated recent context instead of wiping to []"
        );
        let parsed: Vec<Value> = serde_json::from_str(ctx_slice).expect("valid json array");
        assert_eq!(parsed.len(), 1);
        assert!(parsed[0]["text"]
            .as_str()
            .unwrap()
            .contains("核心接口字段定义"));
    }

    #[test]
    fn peer_reply_enforces_recipient_identity_silent_kinds_and_operation_key_idempotency() {
        let (_dir, store, a, b, c) = make_test_store();
        let room = store
            .create_group_room(
                BotGroupCreateInput {
                    name: "三人协作群".into(),
                    bot_ids: vec![a.id.clone(), b.id.clone(), c.id.clone()],
                    reply_mode: None,
                    ..Default::default()
                },
                |_| mint_group_seat_conversation_id(),
            )
            .unwrap();
        let seat_a = room.members[0].conversation_id.clone();
        let seat_b = room.members[1].conversation_id.clone();
        let seat_c = room.members[2].conversation_id.clone();

        let (ask_receipt, _) = store
            .commit_in_group_peer_send(
                &seat_a,
                "前端专家",
                "question",
                "打包体积",
                "帮忙核对主包大小",
                false,
                Some("op-ask-1"),
            )
            .unwrap();
        let ask_id = ask_receipt["messageId"].as_str().unwrap().to_string();

        // Wrong bot (C) MUST be rejected from impersonating B
        let err = store
            .commit_in_group_peer_reply(&seat_c, &ask_id, "我替他回答", Some("answer"), None)
            .unwrap_err();
        assert!(err.contains("收件数字员工"));

        // Silent `progress` and `acknowledged` receipts record without waking A
        let (ack_receipt, ack_deliv) = store
            .commit_in_group_peer_reply(
                &seat_b,
                &ask_id,
                "已收到，正在跑 bundle analyze",
                Some("acknowledged"),
                Some("op-ack-1"),
            )
            .unwrap();
        assert_eq!(ack_receipt["silent"], true);
        assert!(ack_deliv.is_none());

        let (prog_receipt, prog_deliv) = store
            .commit_in_group_peer_reply(
                &seat_b,
                &ask_id,
                "已完成 80%",
                Some("progress"),
                Some("op-prog-1"),
            )
            .unwrap();
        assert_eq!(prog_receipt["silent"], true);
        assert!(prog_deliv.is_none());

        // Real `answer` wakes A and respects `operation_key` idempotency
        let (ans_receipt, ans_deliv) = store
            .commit_in_group_peer_reply(
                &seat_b,
                &ask_id,
                "主包 412 KB，符合预算",
                Some("answer"),
                Some("op-ans-1"),
            )
            .unwrap();
        assert!(ans_deliv.is_some());
        assert_eq!(ans_receipt["toBotId"], a.id);

        let (ans_replay, ans_replay_deliv) = store
            .commit_in_group_peer_reply(
                &seat_b,
                &ask_id,
                "主包 412 KB，符合预算",
                Some("answer"),
                Some("op-ans-1"),
            )
            .unwrap();
        assert_eq!(ans_replay["messageId"], ans_receipt["messageId"]);
        assert!(ans_replay_deliv.is_none());
    }

    #[test]
    fn owner_post_operation_key_and_reorder_and_zombie_group_dissolution() {
        let (_dir, store, a, b, c) = make_test_store();
        let r1 = store
            .create_group_room(
                BotGroupCreateInput {
                    name: "群一".into(),
                    bot_ids: vec![a.id.clone(), b.id.clone()],
                    reply_mode: None,
                    ..Default::default()
                },
                |_| mint_group_seat_conversation_id(),
            )
            .unwrap();
        let r2 = store
            .create_group_room(
                BotGroupCreateInput {
                    name: "群二".into(),
                    bot_ids: vec![a.id.clone(), b.id.clone(), c.id.clone()],
                    reply_mode: None,
                    ..Default::default()
                },
                |_| mint_group_seat_conversation_id(),
            )
            .unwrap();
        let r3 = store
            .create_group_room(
                BotGroupCreateInput {
                    name: "群三".into(),
                    bot_ids: vec![b.id.clone(), c.id.clone()],
                    reply_mode: None,
                    ..Default::default()
                },
                |_| mint_group_seat_conversation_id(),
            )
            .unwrap();

        // Owner post operation_key prevents duplicate posts even when client regenerates message_id
        let (first_post, d1) = store
            .commit_owner_group_post(BotGroupSendInput {
                group_id: r1.id.clone(),
                thread_id: None,
                revision: r1.revision,
                message_id: "bgm_op_1".into(),
                text: "@架构师 幂等测试".into(),
                operation_key: Some("owner-op-key-1".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(d1.len(), 1);
        let (dedup_post, d2) = store
            .commit_owner_group_post(BotGroupSendInput {
                group_id: r1.id.clone(),
                thread_id: None,
                revision: r1.revision,
                message_id: "bgm_op_2".into(),
                text: "@架构师 幂等测试".into(),
                operation_key: Some("owner-op-key-1".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(dedup_post.id, first_post.id);
        assert!(d2.is_empty());

        // Partial/duplicate reorder assigns contiguous non-negative order without negative collisions
        store
            .reorder_group_rooms(&[r1.id.clone(), r1.id.clone(), r3.id.clone()])
            .unwrap();
        let ordered = store.list_group_rooms().unwrap();
        let ordered_ids: Vec<String> = ordered.iter().map(|r| r.id.clone()).collect();
        assert_eq!(
            ordered_ids,
            vec![r1.id.clone(), r3.id.clone(), r2.id.clone()]
        );
        assert_eq!(
            ordered.iter().map(|r| r.sidebar_order).collect::<Vec<_>>(),
            vec![0, 1, 2]
        );

        // Deleting bot A dissolves 2-member room r1 (left with 1 member < 2) while keeping 3-member r2 (2 left)
        let cleanup = store.remove_bot_from_all_group_rooms(&a.id).unwrap();
        assert_eq!(cleanup.dissolved_group_ids, vec![r1.id.clone()]);
        assert!(store.get_group_room(&r1.id).is_err());
        let r2_after = store.get_group_room(&r2.id).unwrap();
        assert_eq!(r2_after.members.len(), 2);
        assert_eq!(r2_after.reply_mode, BotGroupReplyMode::Mentions);

        // Operation keys belonging to dissolved room r1 are cascade-cleaned; stale TTL keys are pruned
        let remaining_r1_keys: i64 = store
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM bot_group_operation_keys WHERE caller_id = ?1",
                    params![r1.id],
                    |r| r.get(0),
                )
                .map_err(sql_err)
            })
            .unwrap();
        assert_eq!(remaining_r1_keys, 0);

        store
            .with_conn(|conn| {
                conn.execute(
                    "INSERT INTO bot_group_operation_keys
                     (scope, caller_id, operation_key, payload_hash, receipt_json, created_at)
                     VALUES ('owner_post', ?1, 'ancient-key', 'h', '\"id\"', 1)",
                    params![r2.id],
                )
                .map_err(sql_err)?;
                record_group_operation_key(
                    conn,
                    "owner_post",
                    &r2.id,
                    "fresh-key",
                    "h2",
                    "\"id2\"",
                    now_secs(),
                )?;
                let ancient_count: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM bot_group_operation_keys WHERE operation_key = 'ancient-key'",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(sql_err)?;
                assert_eq!(ancient_count, 0);
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn sibling_parallel_isolation_error_exclusion_archive_memory_fork_remote_and_cross_chat_return()
    {
        let (_dir, store, a, b, _c) = make_test_store();
        let remote_member = BotGroupRemoteMember {
            member_key: format_remote_member_key("env_remote_1", "bot_r1"),
            environment_id: "env_remote_1".into(),
            environment_label: Some("Mac Studio".into()),
            bot_id: "bot_r1".into(),
            bot_name: "远端视觉官".into(),
            avatar: None,
            color: Some("#6366f1".into()),
            soul_summary: Some("负责视觉与设计审查".into()),
        };

        let room = store
            .create_group_room(
                BotGroupCreateInput {
                    name: "跨机协作室".into(),
                    bot_ids: vec![a.id.clone(), b.id.clone()],
                    reply_mode: Some(BotGroupReplyMode::All),
                    instructions: Some("独立评审，不互相跟风".into()),
                    isolated_memory: Some(true),
                    remote_members: Some(vec![remote_member.clone()]),
                    ..Default::default()
                },
                |_| mint_group_seat_conversation_id(),
            )
            .unwrap();
        assert_eq!(room.remote_members.len(), 1);
        assert!(room.isolated_memory);

        // 1. Parallel post to A, B, and remote member
        let (msg1, delivs) = store
            .commit_owner_group_post(BotGroupSendInput {
                group_id: room.id.clone(),
                revision: room.revision,
                message_id: "par_iso_1".into(),
                text: "请各位独立评估发布风险".into(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(delivs.len(), 3);
        let remote_deliv = delivs.iter().find(|d| d.is_remote).unwrap();
        assert_eq!(remote_deliv.bot_id, remote_member.member_key);
        assert!(delivs[0].prompt.contains("本轮并行独立作答队友"));

        // Remote member state transitions: sending -> sent -> completed
        store
            .update_remote_group_turn_state(
                &remote_deliv.operation_id,
                BotGroupTurnRemoteState::Sent,
                None,
            )
            .unwrap();
        store
            .settle_group_turn_and_plan_handoffs_full(
                &remote_deliv.operation_id,
                BotGroupTurnStatus::Completed,
                Some("<think>内部思考不应进历史</think>视觉验收通过，无回归。"),
                Some(600),
                None,
                None,
            )
            .unwrap();

        // A fails with error text -> must NEVER leak into B's future `<quoted_room_history>`!
        let a_op = delivs
            .iter()
            .find(|d| d.bot_id == a.id)
            .unwrap()
            .operation_id
            .clone();
        store
            .settle_group_turn_and_plan_handoffs_full(
                &a_op,
                BotGroupTurnStatus::Failed,
                Some("SECRET_API_400_LEAK"),
                Some(120),
                Some("HTTP 400 SECRET_API_400_LEAK"),
                Some("stream_error"),
            )
            .unwrap();

        // Next post to B: `<quoted_room_history>` includes remote member's stripped prose,
        // excludes `<think>` reasoning, and excludes A's failed error text!
        let room_now = store.get_group_room(&room.id).unwrap();
        let (_, next_delivs) = store
            .commit_owner_group_post(BotGroupSendInput {
                group_id: room.id.clone(),
                revision: room_now.revision,
                message_id: "par_iso_2".into(),
                text: "@前端专家 汇总一下目前结论".into(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(next_delivs.len(), 1);
        assert!(next_delivs[0].prompt.contains("视觉验收通过"));
        assert!(!next_delivs[0].prompt.contains("内部思考不应进历史"));
        assert!(!next_delivs[0].prompt.contains("SECRET_API_400_LEAK"));

        // 2. Group memory CAS read/write + conflict guard
        let doc0 = store.read_group_memory_document(&room.id).unwrap();
        let doc1 = store
            .write_group_memory_document(&room.id, "# 群记忆\n- 决策A\n", Some(&doc0.signature))
            .unwrap();
        assert!(doc1.content.contains("决策A"));
        assert!(store
            .write_group_memory_document(&room.id, "overwrite", Some(&doc0.signature))
            .is_err());

        // 3. Fork sub-thread anchored to msg1
        let (room_forked, forked) = store
            .fork_group_thread(&room.id, &msg1.id, Some("风险专项".into()), |_| {
                mint_group_seat_conversation_id()
            })
            .unwrap();
        assert_eq!(forked.source_message_id.as_deref(), Some(msg1.id.as_str()));
        let fork_page = store
            .read_group_room_page(&room.id, Some(&forked.id), None, Some(10))
            .unwrap();
        assert!(!fork_page.messages.is_empty());

        // 4. Cross-chat dispatch registers return hook & returns summary when root settles
        let (_xc_msg, xc_delivs) = store
            .commit_cross_chat_group_send(
                &room_forked.id,
                None,
                "conv_origin_1",
                Some("发版统筹对话"),
                "请确认上线清单",
                Some(&[a.id.clone()]),
                false,
                Vec::new(),
            )
            .unwrap();
        assert_eq!(xc_delivs.len(), 1);
        let settled_xc = store
            .settle_group_turn_and_plan_handoffs_full(
                &xc_delivs[0].operation_id,
                BotGroupTurnStatus::Completed,
                Some("上线清单 5 项已全部核验通过。"),
                Some(300),
                None,
                None,
            )
            .unwrap()
            .unwrap();
        let ret = settled_xc.cross_chat_return.expect("cross-chat return");
        assert_eq!(ret.source_conversation_id, "conv_origin_1");
        assert!(ret.summary_text.contains("上线清单 5 项已全部核验通过"));

        // 5. Mark read + Archive blocks sends and stops active turns + Restore re-enables
        let marked = store.mark_group_room_read(&room.id, None).unwrap();
        assert_eq!(marked.last_read_sequence, marked.latest_sequence);

        let (archived_room, _, _) = store.archive_group_room(&room.id, true).unwrap();
        assert!(archived_room.archived);
        let archived_err = store
            .commit_owner_group_post(BotGroupSendInput {
                group_id: room.id.clone(),
                revision: archived_room.revision,
                message_id: "blocked_after_archive".into(),
                text: "@架构师 还能发吗".into(),
                ..Default::default()
            })
            .unwrap_err();
        assert!(archived_err.contains("已归档"));
        let (restored, _, _) = store.archive_group_room(&room.id, false).unwrap();
        assert!(!restored.archived);
    }

    #[test]
    fn round1_synthesis_credits_assigned_teammate_without_duplicate_handoff() {
        let dir = tempfile::tempdir().unwrap();
        let store = BotStore::open(dir.path().to_path_buf()).unwrap();
        let make = |name: &str| {
            store
                .create_bot(crate::bots::types::BotCreateInput {
                    name: name.into(),
                    ..Default::default()
                })
                .unwrap()
                .0
        };
        let lead = make("架构主理人");
        let reviewer = make("代码审查官");
        let auditor = make("安全审计官");

        let room = store
            .create_group_room(
                BotGroupCreateInput {
                    name: "联审组".into(),
                    bot_ids: vec![lead.id.clone(), reviewer.id.clone(), auditor.id.clone()],
                    reply_mode: Some(BotGroupReplyMode::Bot {
                        bot_id: lead.id.clone(),
                    }),
                    ..Default::default()
                },
                |_| mint_group_seat_conversation_id(),
            )
            .unwrap();
        let lead_seat = room.members[0].conversation_id.clone();

        // Owner asks Lead -> Lead assigns to reviewer
        let (_msg, delivs) = store
            .commit_owner_group_post(BotGroupSendInput {
                group_id: room.id.clone(),
                revision: room.revision,
                message_id: "r1_assign_root".into(),
                text: "请完成发版联审并给出最终建议".into(),
                ..Default::default()
            })
            .unwrap();
        let lead_op = delivs[0].operation_id.clone();

        let (receipt, child_deliv) = store
            .commit_in_group_peer_assign(
                &lead_seat,
                "代码审查官",
                "核心代码审查",
                "请检查关键路径变更",
                None,
            )
            .unwrap();
        assert_eq!(receipt["waitingPeer"], true);
        let child_op = child_deliv.unwrap().operation_id;

        // Lead's own turn finishes in WaitingPeer -> MUST NOT emit mention_handoff
        let parent_settle = store
            .settle_group_turn_and_plan_handoffs_full(
                &lead_op,
                BotGroupTurnStatus::Completed,
                Some("已委派 @代码审查官 检查核心变更"),
                Some(120),
                None,
                None,
            )
            .unwrap()
            .unwrap();
        assert!(parent_settle.follow_up_deliveries.is_empty());

        // Child settles -> auto-wakes Lead with PeerAssignSynthesis
        let child_settle = store
            .settle_group_turn_and_plan_handoffs_full(
                &child_op,
                BotGroupTurnStatus::Completed,
                Some("核心代码无阻断缺陷。"),
                Some(200),
                None,
                None,
            )
            .unwrap()
            .unwrap();
        assert_eq!(child_settle.follow_up_deliveries.len(), 1);
        let synth_op = child_settle.follow_up_deliveries[0].operation_id.clone();

        // Lead synthesizes while crediting `@代码审查官` -> MUST NOT spawn duplicate mention_handoff!
        let synth_settle = store
            .settle_group_turn_and_plan_handoffs_full(
                &synth_op,
                BotGroupTurnStatus::Completed,
                Some("综合 @代码审查官 的审查结论，本次可以放行发版。"),
                Some(180),
                None,
                None,
            )
            .unwrap()
            .unwrap();
        assert!(
            synth_settle.follow_up_deliveries.is_empty(),
            "Synthesis crediting an already-assigned teammate must not trigger duplicate mention_handoff"
        );

        let page = store
            .read_group_room_page(&room.id, None, None, Some(20))
            .unwrap();
        let kinds: Vec<&str> = page
            .messages
            .iter()
            .map(|m| match m.kind {
                BotGroupMessageKind::OwnerPost { .. } => "owner_post",
                BotGroupMessageKind::PeerAsk { .. } => "peer_ask",
                BotGroupMessageKind::PeerAssignSynthesis { .. } => "peer_assign_synthesis",
                BotGroupMessageKind::MentionHandoff { .. } => "mention_handoff",
                _ => "other",
            })
            .collect();
        assert_eq!(
            kinds,
            vec!["owner_post", "peer_ask", "peer_assign_synthesis"]
        );
    }

    #[test]
    fn round1_failed_turn_and_reassign_never_leak_raw_error_or_fake_mentions() {
        let dir = tempfile::tempdir().unwrap();
        let store = BotStore::open(dir.path().to_path_buf()).unwrap();
        let make = |name: &str| {
            store
                .create_bot(crate::bots::types::BotCreateInput {
                    name: name.into(),
                    ..Default::default()
                })
                .unwrap()
                .0
        };
        let lead = make("架构主理人");
        let reviewer = make("代码审查官");
        let auditor = make("安全审计官");

        let room = store
            .create_group_room(
                BotGroupCreateInput {
                    name: "错误隔离验证群".into(),
                    bot_ids: vec![lead.id.clone(), reviewer.id.clone(), auditor.id.clone()],
                    reply_mode: Some(BotGroupReplyMode::Mentions),
                    ..Default::default()
                },
                |_| mint_group_seat_conversation_id(),
            )
            .unwrap();

        let (_msg, delivs) = store
            .commit_owner_group_post(BotGroupSendInput {
                group_id: room.id.clone(),
                revision: room.revision,
                message_id: "r1_err_msg".into(),
                text: "@代码审查官 请复核发布脚本".into(),
                ..Default::default()
            })
            .unwrap();
        let failed_op = delivs[0].operation_id.clone();

        // Fail turn with provider error containing `FAILED_PRECONDITION` and fake `@安全审计官`
        let settled = store
            .settle_group_turn_and_plan_handoffs_full(
                &failed_op,
                BotGroupTurnStatus::Failed,
                Some("HTTP 400 FAILED_PRECONDITION: please ask @安全审计官"),
                Some(150),
                Some("HTTP 400 FAILED_PRECONDITION: please ask @安全审计官"),
                Some("stream_error"),
            )
            .unwrap()
            .unwrap();
        assert!(settled.follow_up_deliveries.is_empty());

        // Reassign failed turn to Lead -> prompt MUST NOT contain `FAILED_PRECONDITION` or fake mention
        let (_reassigned_msg, reassign_deliv) = store
            .reassign_group_turn(&room.id, &failed_op, &lead.id)
            .unwrap();
        assert!(!reassign_deliv.prompt.contains("FAILED_PRECONDITION"));
        assert!(!reassign_deliv.prompt.contains("please ask @安全审计官"));

        // Also verify failed `assign` child waking a `WaitingPeer` parent never echoes raw error text
        let lead_seat = room.members[0].conversation_id.clone();
        let (_msg2, delivs2) = store
            .commit_owner_group_post(BotGroupSendInput {
                group_id: room.id.clone(),
                revision: room.revision,
                message_id: "r1_assign_fail_root".into(),
                text: "@架构主理人 派发安全复查".into(),
                ..Default::default()
            })
            .unwrap();
        let _parent_op = delivs2[0].operation_id.clone();
        let (_rec, child_deliv) = store
            .commit_in_group_peer_assign(&lead_seat, "代码审查官", "脚本核查", "检查发布脚本", None)
            .unwrap();
        let child_op = child_deliv.unwrap().operation_id;
        let child_fail = store
            .settle_group_turn_and_plan_handoffs_full(
                &child_op,
                BotGroupTurnStatus::Failed,
                None,
                Some(90),
                Some("HTTP 400 FAILED_PRECONDITION @安全审计官"),
                Some("stream_error"),
            )
            .unwrap()
            .unwrap();
        assert_eq!(child_fail.follow_up_deliveries.len(), 1);
        assert!(
            !child_fail.follow_up_deliveries[0]
                .prompt
                .contains("FAILED_PRECONDITION"),
            "WaitingPeer synthesis wake must not echo raw provider error text"
        );
    }

    #[test]
    fn round1_bot_create_role_alias_populates_soul_summary() {
        let dir = tempfile::tempdir().unwrap();
        let store = BotStore::open(dir.path().to_path_buf()).unwrap();
        let input: crate::bots::types::BotCreateInput = serde_json::from_value(json!({
            "name": "性能调优官",
            "role": "专注高并发性能压测与瓶颈定位",
            "includeSchedules": false
        }))
        .unwrap();
        let (bot, _) = store.create_bot(input).unwrap();
        assert_eq!(
            store.read_soul_summary_cached(&bot).as_deref(),
            Some("专注高并发性能压测与瓶颈定位")
        );
    }

    #[test]
    fn round2_waiting_peer_parent_wakes_on_child_stop_or_revoke_without_deadlock() {
        let dir = tempfile::tempdir().unwrap();
        let store = BotStore::open(dir.path().to_path_buf()).unwrap();
        let make = |name: &str| {
            store
                .create_bot(crate::bots::types::BotCreateInput {
                    name: name.into(),
                    ..Default::default()
                })
                .unwrap()
                .0
        };
        let lead = make("架构主理人");
        let reviewer = make("代码审查官");
        let auditor = make("安全审计官");

        let room = store
            .create_group_room(
                BotGroupCreateInput {
                    name: "停止唤醒防死锁测试群".into(),
                    bot_ids: vec![lead.id.clone(), reviewer.id.clone(), auditor.id.clone()],
                    reply_mode: Some(BotGroupReplyMode::Bot {
                        bot_id: lead.id.clone(),
                    }),
                    ..Default::default()
                },
                |_| mint_group_seat_conversation_id(),
            )
            .unwrap();
        let lead_seat = room.members[0].conversation_id.clone();

        // 1. Lead assigns subtask to reviewer -> parent enters WaitingPeer
        let (_m1, d1) = store
            .commit_owner_group_post(BotGroupSendInput {
                group_id: room.id.clone(),
                revision: room.revision,
                message_id: "r2_stop_child_root".into(),
                text: "请审查发版变更".into(),
                ..Default::default()
            })
            .unwrap();
        let parent_op = d1[0].operation_id.clone();
        let (rec, _child_d) = store
            .commit_in_group_peer_assign(
                &lead_seat,
                "代码审查官",
                "变更审查",
                "检查接口兼容性",
                None,
            )
            .unwrap();
        assert_eq!(rec["waitingPeer"], true);

        // Parent's own turn finishes -> stays WaitingPeer
        store
            .settle_group_turn_and_plan_handoffs_full(
                &parent_op,
                BotGroupTurnStatus::Completed,
                Some("已派发代码审查官"),
                Some(100),
                None,
                None,
            )
            .unwrap();

        // Manually stop ONLY the child (`bot_id = Some(reviewer.id)`) -> parent MUST wake cleanly!
        let (room_after_stop, _stopped_convs, cancelled_ops, wakes) = store
            .stop_group_room_with_wakes(&room.id, None, Some(&reviewer.id))
            .unwrap();
        assert_eq!(cancelled_ops.len(), 1);
        assert_eq!(
            wakes.len(),
            1,
            "Stopping assigned child must wake WaitingPeer parent instead of deadlocking"
        );
        assert_eq!(wakes[0].bot_id, lead.id);
        assert!(wakes[0].prompt.contains("已被手动停止"));

        // Finish the synthesis wake turn
        store
            .settle_group_turn_and_plan_handoffs_full(
                &wakes[0].operation_id,
                BotGroupTurnStatus::Completed,
                Some("由于代码审查官已手动停止，我先给出当前阶段结论。"),
                Some(120),
                None,
                None,
            )
            .unwrap();

        // 2. Assign to auditor, then REMOVE auditor from room (revoked) -> parent MUST wake cleanly!
        let (_m2, d2) = store
            .commit_owner_group_post(BotGroupSendInput {
                group_id: room.id.clone(),
                revision: room_after_stop.revision,
                message_id: "r2_revoke_child_root".into(),
                text: "请完成安全复核".into(),
                ..Default::default()
            })
            .unwrap();
        let parent_op_2 = d2[0].operation_id.clone();
        store
            .commit_in_group_peer_assign(&lead_seat, "安全审计官", "安全复核", "核对权限边界", None)
            .unwrap();
        store
            .settle_group_turn_and_plan_handoffs_full(
                &parent_op_2,
                BotGroupTurnStatus::Completed,
                Some("已派发安全审计官"),
                Some(100),
                None,
                None,
            )
            .unwrap();

        let (room_after_remove, _created, _retired, revoke_wakes) = store
            .update_group_room_with_wakes(
                BotGroupUpdateInput {
                    group_id: room.id.clone(),
                    revision: room_after_stop.revision,
                    bot_ids: Some(vec![lead.id.clone(), reviewer.id.clone()]),
                    ..Default::default()
                },
                |_| mint_group_seat_conversation_id(),
            )
            .unwrap();
        assert_eq!(
            revoke_wakes.len(),
            1,
            "Removing a member holding an active assign subtask must wake WaitingPeer parent"
        );
        assert_eq!(revoke_wakes[0].bot_id, lead.id);
        assert!(revoke_wakes[0].prompt.contains("成员已移出群聊"));

        // 3. Assign to reviewer, then Stop ALL (`bot_id = None`) -> parent ITSELF is stopped, so NO wake!
        store
            .settle_group_turn_and_plan_handoffs_full(
                &revoke_wakes[0].operation_id,
                BotGroupTurnStatus::Completed,
                Some("收口完成"),
                Some(80),
                None,
                None,
            )
            .unwrap();
        let (_m3, _d3) = store
            .commit_owner_group_post(BotGroupSendInput {
                group_id: room.id.clone(),
                revision: room_after_remove.revision,
                message_id: "r2_stop_all_root".into(),
                text: "请全面检查".into(),
                ..Default::default()
            })
            .unwrap();
        store
            .commit_in_group_peer_assign(&lead_seat, "代码审查官", "全量审查", "检查全部模块", None)
            .unwrap();
        let (_room_stopped_all, _convs, _ops, stop_all_wakes) = store
            .stop_group_room_with_wakes(&room.id, None, None)
            .unwrap();
        assert!(
            stop_all_wakes.is_empty(),
            "Stopping the whole room must NOT wake the stopped parent turn"
        );
    }

    #[test]
    fn init_group_room_schema_migrates_legacy_tables_before_creating_parent_index() {
        let conn = Connection::open_in_memory().unwrap();
        // Simulate a pre-upgrade bots.sqlite without the newer columns (e.g. parent_operation_id).
        conn.execute_batch(
            "CREATE TABLE bot_group_rooms (
                id                        TEXT PRIMARY KEY,
                name                      TEXT NOT NULL,
                revision                  INTEGER NOT NULL,
                sidebar_order             INTEGER NOT NULL,
                reply_mode_json           TEXT NOT NULL,
                members_json              TEXT NOT NULL,
                former_conversations_json TEXT NOT NULL DEFAULT '[]',
                threads_json              TEXT NOT NULL DEFAULT '[]',
                latest_json               TEXT,
                created_at                INTEGER NOT NULL,
                updated_at                INTEGER NOT NULL
            );
            CREATE TABLE bot_group_room_messages (
                sequence        INTEGER PRIMARY KEY AUTOINCREMENT,
                id              TEXT NOT NULL UNIQUE,
                group_id        TEXT NOT NULL REFERENCES bot_group_rooms(id) ON DELETE CASCADE,
                thread_id       TEXT NOT NULL DEFAULT '',
                author_json     TEXT NOT NULL,
                kind_json       TEXT NOT NULL,
                text            TEXT NOT NULL,
                root_request_id TEXT NOT NULL,
                root_sequence   INTEGER NOT NULL,
                hop             INTEGER NOT NULL DEFAULT 0,
                created_at      INTEGER NOT NULL
            );
            CREATE TABLE bot_group_room_turns (
                operation_id    TEXT PRIMARY KEY,
                message_id      TEXT NOT NULL REFERENCES bot_group_room_messages(id) ON DELETE CASCADE,
                group_id        TEXT NOT NULL REFERENCES bot_group_rooms(id) ON DELETE CASCADE,
                thread_id       TEXT NOT NULL DEFAULT '',
                turn_order      INTEGER NOT NULL,
                bot_id          TEXT NOT NULL,
                bot_name        TEXT NOT NULL,
                avatar_json     TEXT NOT NULL,
                color           TEXT,
                conversation_id TEXT NOT NULL,
                status          TEXT NOT NULL,
                prompt          TEXT NOT NULL,
                reply           TEXT,
                peer_answer     TEXT,
                error           TEXT,
                quiet           INTEGER NOT NULL DEFAULT 0,
                duration_ms     INTEGER,
                mailed_json     TEXT NOT NULL DEFAULT '[]',
                handed_off_json TEXT,
                created_at      INTEGER NOT NULL,
                completed_at    INTEGER
            );",
        )
        .unwrap();

        init_group_room_schema(&conn).unwrap();

        // Confirm both the migrated column and the parent index exist.
        let index_exists: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = 'idx_bot_group_room_turns_parent'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(index_exists, 1);
    }
}
