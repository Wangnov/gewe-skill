mod attachment_io;
use attachment_io::{
    download_selected_attachment, repair_one_message_attachment, write_file_or_stdout,
};
mod attachment_maintenance;
mod chatroom_events;
mod data_health;
mod message_output;
use crate::data_health::maintenance_data_health_report;
mod appmsg;
mod send;
mod voice_maintenance;

use clap::{ArgAction, Args, Parser, Subcommand, ValueEnum};
use gewe_skill_client::GeweSkillClient;
use gewe_skill_core::{message_sender_id, normalize_callback};
use gewe_skill_types::{
    ApiPage, AttachmentKind, AttachmentRecord, IdentityEventBackfillRequest, IdentityMatch,
    IdentityProfileResponse, IdentityRefreshRequest, MessageQuery, NormalizedKind,
    NormalizedMessage, RawCallbackRequest, SnsFetchRequest, SnsPostQuery, SnsPostRecord,
    SnsResolvedContact, VoiceItem, VoiceQuery, VoiceTranscribeRequest, VoiceWarmRequest,
};
use reqwest::Url;
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

#[derive(Debug, Parser)]
#[command(
    name = "gewe-skill",
    version,
    about = "Agent protocol CLI for GeWe-backed WeChat memory"
)]
struct Cli {
    /// Always emit machine-readable JSON. This is the primary CLI surface.
    #[arg(long, global = true, default_value_t = true)]
    json: bool,

    #[arg(
        long,
        global = true,
        env = "GEWE_SKILL_BASE_URL",
        default_value = "http://127.0.0.1:8788"
    )]
    base_url: String,

    #[arg(
        long,
        global = true,
        env = "GEWE_SKILL_READ_TOKEN",
        hide_env_values = true
    )]
    read_token: Option<String>,

    #[arg(
        long,
        global = true,
        env = "GEWE_SKILL_WRITE_TOKEN",
        hide_env_values = true
    )]
    write_token: Option<String>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Check CLI config, auth presence, and memory service reachability.
    Doctor,
    /// Discover and inspect conversations.
    Conversations {
        #[command(subcommand)]
        command: ConversationsCommand,
    },
    /// Resolve and refresh contacts, chatrooms, and room-scoped member aliases.
    Identity {
        #[command(subcommand)]
        command: IdentityCommand,
    },
    /// Agent-friendly composed read queries that resolve names before fetching evidence.
    Query {
        #[command(subcommand)]
        command: QueryCommand,
    },
    /// Read message windows for group chats and private chats.
    Messages {
        #[command(subcommand)]
        command: MessagesCommand,
    },
    /// Inspect or download synced attachments.
    Attachments {
        #[command(subcommand)]
        command: AttachmentsCommand,
    },
    /// Inspect and transcribe voice messages that have synced audio attachments.
    Voice {
        #[command(subcommand)]
        command: VoiceCommand,
    },
    /// Fetch, store, query, and export WeChat friend Moments/SNS posts.
    Sns {
        #[command(subcommand)]
        command: SnsCommand,
    },
    /// Inspect chatroom snapshots and member/system events.
    Chatrooms {
        #[command(subcommand)]
        command: ChatroomsCommand,
    },
    /// Trusted ingest and normalization operations.
    Ingest {
        #[command(subcommand)]
        command: IngestCommand,
    },
    /// Pull evidence from the Cloudflare edge buffer into memory.
    Sync {
        #[command(subcommand)]
        command: SyncCommand,
    },
    /// Inspect local memory health and backlog before running repair actions.
    Maintenance {
        #[command(subcommand)]
        command: MaintenanceCommand,
    },
    /// Raw read-only API escape hatch using configured auth.
    Request {
        #[command(subcommand)]
        command: RequestCommand,
    },
    /// Send WeChat messages through GeWe. Only for recipients and content the user explicitly approved.
    Send {
        #[command(flatten)]
        options: send::SendOptions,
        #[command(subcommand)]
        command: send::SendCommand,
    },
}

#[derive(Debug, Subcommand)]
enum QueryCommand {
    /// Resolve human names, then read a bounded message window with optional voice transcript evidence.
    Messages {
        #[command(flatten)]
        args: AgentMessageQueryArgs,
    },
    /// Resolve a group name, then read member/system events as one bounded timeline.
    ChatroomEvents {
        #[command(flatten)]
        args: AgentChatroomEventQueryArgs,
    },
}

#[derive(Debug, Subcommand)]
enum ConversationsCommand {
    /// List conversations ordered by newest message.
    List {
        #[arg(long, default_value_t = 50)]
        limit: u32,
        /// json (default) or text: aligned newest time, conversation id, name, latest preview.
        #[arg(long, value_enum, default_value = "json")]
        format: message_output::MessageFormat,
        /// IANA time zone for text output; defaults to TZ, else `Asia/Shanghai`.
        #[arg(long, env = "TZ", default_value = "Asia/Shanghai")]
        timezone: String,
    },
}

#[derive(Debug, Subcommand)]
enum IdentityCommand {
    /// Resolve human wording into stable chatroom/contact/member ids.
    Resolve {
        #[arg(long)]
        q: String,
        #[arg(long)]
        chatroom_id: Option<String>,
        #[arg(long, default_value_t = 10)]
        limit: u32,
    },
    /// Inspect current contact/member display memory and historical aliases for one wxid.
    Inspect {
        #[arg(long)]
        wxid: String,
        #[arg(long)]
        chatroom_id: Option<String>,
    },
    /// Refresh the local identity memory from GeWe read-only APIs.
    Refresh {
        #[arg(long)]
        full: bool,
        #[arg(long)]
        chatroom_id: Option<String>,
        #[arg(long, value_delimiter = ',')]
        wxids: Vec<String>,
        #[arg(long)]
        recent_chatrooms: Option<i64>,
    },
    /// Prepare identity memory for one chatroom without broad contact polling.
    Warm {
        #[arg(long)]
        chatroom_id: String,
        #[arg(long, default_value_t = 200)]
        recent_messages: i64,
        #[arg(long, default_value_t = 50)]
        max_contacts: usize,
    },
}

#[derive(Debug, Subcommand)]
enum MessagesCommand {
    /// List a bounded message window with optional filters.
    List {
        #[command(flatten)]
        filters: MessageFilterArgs,
        #[command(flatten)]
        output: message_output::MessageOutputArgs,
    },
    /// Search message text/XML within an optional scoped window.
    Search {
        #[arg(long)]
        q: String,
        #[command(flatten)]
        filters: MessageFilterArgs,
        #[command(flatten)]
        output: message_output::MessageOutputArgs,
    },
    /// Read messages around a known message key.
    Context {
        #[arg(long)]
        message_key: String,
        #[arg(long, default_value_t = 5)]
        before: u32,
        #[arg(long, default_value_t = 5)]
        after: u32,
        #[command(flatten)]
        output: message_output::MessageOutputArgs,
    },
}

#[derive(Debug, Clone, Args)]
struct MessageFilterArgs {
    #[arg(long)]
    conversation_id: Option<String>,
    #[arg(long)]
    sender_wxid: Option<String>,
    #[arg(long)]
    kind: Option<String>,
    #[arg(long, value_enum, default_value = "any")]
    direction: Direction,
    /// Inclusive RFC 3339 lower bound.
    #[arg(long, visible_alias = "since")]
    after: Option<String>,
    /// Exclusive RFC 3339 upper bound.
    #[arg(long, visible_alias = "until")]
    before: Option<String>,
    #[arg(long)]
    cursor: Option<String>,
    #[arg(long, default_value_t = 50)]
    limit: i64,
    #[arg(long, value_enum, default_value = "desc")]
    order: Order,
}

#[derive(Debug, Clone, Args)]
struct AgentMessageQueryArgs {
    #[command(flatten)]
    output: message_output::MessageOutputArgs,
    /// Resolve and read private conversations only.
    #[arg(long)]
    dm: bool,
    /// Human chatroom/contact wording. The CLI resolves it to conversation_id before reading.
    #[arg(long)]
    conversation: Option<String>,
    /// Exact conversation_id escape hatch. Takes precedence over --conversation.
    #[arg(long)]
    conversation_id: Option<String>,
    /// Human sender/member wording. If conversation is a group, room-scoped member aliases are preferred.
    #[arg(long)]
    sender: Option<String>,
    /// Exact sender_wxid escape hatch. Takes precedence over --sender.
    #[arg(long)]
    sender_wxid: Option<String>,
    /// Optional text/XML search term.
    #[arg(long)]
    q: Option<String>,
    #[arg(long)]
    kind: Option<String>,
    #[arg(long, value_enum, default_value = "any")]
    direction: Direction,
    /// Inclusive RFC 3339 lower bound.
    #[arg(long, visible_alias = "since")]
    after: Option<String>,
    /// Exclusive RFC 3339 upper bound.
    #[arg(long, visible_alias = "until")]
    before: Option<String>,
    #[arg(long)]
    cursor: Option<String>,
    #[arg(long, default_value_t = 50)]
    limit: i64,
    #[arg(long, value_enum, default_value = "desc")]
    order: Order,
    #[arg(long, default_value_t = 10)]
    resolve_limit: u32,
    /// Continue with a broad read if a provided human conversation/sender cannot be resolved.
    #[arg(long)]
    allow_unresolved: bool,
    /// Disable the companion voice query that returns transcript availability for the same scope.
    #[arg(long = "no-voice-transcripts", action = ArgAction::SetFalse, default_value_t = true)]
    voice_transcripts: bool,
    /// Disable exact attachment lookup for the returned message window.
    #[arg(long = "no-attachments", action = ArgAction::SetFalse, default_value_t = true)]
    attachments: bool,
    /// Disable speaker identity lookup for the returned message window.
    #[arg(long = "no-speakers", action = ArgAction::SetFalse, default_value_t = true)]
    speakers: bool,
}

#[derive(Debug, Clone, Args)]
pub(crate) struct AgentChatroomEventQueryArgs {
    /// Human chatroom wording. The CLI resolves it to chatroom_id before reading.
    #[arg(long)]
    pub(crate) conversation: Option<String>,
    /// Exact chatroom_id escape hatch. Takes precedence over --conversation.
    #[arg(long)]
    pub(crate) chatroom_id: Option<String>,
    /// Filter event types such as member_joined, member_left, member_removed, member_invited, chatroom_name_changed.
    #[arg(long, value_delimiter = ',')]
    pub(crate) event_type: Vec<String>,
    #[arg(long)]
    pub(crate) after: Option<String>,
    #[arg(long)]
    pub(crate) before: Option<String>,
    #[arg(long, default_value_t = 50)]
    pub(crate) limit: usize,
    #[arg(long, value_enum, default_value = "desc")]
    pub(crate) order: Order,
    #[arg(long, default_value_t = 20)]
    pub(crate) resolve_limit: u32,
    /// Continue with an empty result if a provided human group name cannot be resolved.
    #[arg(long)]
    pub(crate) allow_unresolved: bool,
    /// Disable snapshot-diff member events.
    #[arg(long = "no-member-events", action = ArgAction::SetFalse, default_value_t = true)]
    pub(crate) member_events: bool,
    /// Disable structured system events.
    #[arg(long = "no-system-events", action = ArgAction::SetFalse, default_value_t = true)]
    pub(crate) system_events: bool,
}

#[derive(Debug, Clone, ValueEnum, PartialEq, Eq)]
enum Direction {
    Any,
    Incoming,
    Outgoing,
}

impl Direction {
    fn query_value(&self) -> Option<String> {
        match self {
            Self::Any => None,
            Self::Incoming => Some("incoming".to_string()),
            Self::Outgoing => Some("outgoing".to_string()),
        }
    }
}

#[derive(Debug, Clone, ValueEnum)]
pub(crate) enum Order {
    Asc,
    Desc,
}

impl Order {
    pub(crate) fn query_value(&self) -> String {
        match self {
            Self::Asc => "asc".to_string(),
            Self::Desc => "desc".to_string(),
        }
    }
}

#[derive(Debug, Subcommand)]
enum AttachmentsCommand {
    /// List recent synced attachment records.
    List {
        #[arg(long, default_value_t = 20)]
        limit: u32,
        #[arg(long)]
        message_key: Option<String>,
        #[arg(long)]
        kind: Option<String>,
    },
    /// Download by message key or sha256. Use --index when a message has multiple attachments.
    Download {
        #[arg(
            long,
            required_unless_present = "message_key",
            conflicts_with = "message_key"
        )]
        sha256: Option<String>,
        #[arg(long, required_unless_present = "sha256")]
        message_key: Option<String>,
        /// One-based attachment index from the selection error or attachments list.
        #[arg(long, requires = "message_key", value_parser = clap::value_parser!(u32).range(1..))]
        index: Option<u32>,
        /// Local output file, or - for unadorned binary stdout.
        #[arg(short = 'o', long, default_value = "-")]
        output: PathBuf,
        /// If memory has no attachment for this message yet, run a targeted
        /// `sync attachment-repair --message-key` first, then download. Needs the edge admin token.
        #[arg(long, requires = "message_key", conflicts_with = "sha256")]
        repair: bool,
        /// Maximum seconds to wait for the targeted repair (with --repair).
        #[arg(long, default_value_t = 60, value_parser = clap::value_parser!(u64).range(1..=600))]
        wait_seconds: u64,
        #[command(flatten)]
        edge: attachment_io::EdgeRepairArgs,
    },
}

#[derive(Debug, Subcommand)]
enum VoiceCommand {
    /// List voice messages with attachment/transcript availability.
    List {
        #[command(flatten)]
        filters: VoiceFilterArgs,
        #[arg(long)]
        missing_only: bool,
    },
    /// Download one voice message's original audio so you can transcribe it locally.
    /// Default is the untouched original (usually SILK); --format wav|mp3 decodes it with
    /// rust-silk + ffmpeg. Use -o - to stream bytes to stdout (gewe.sh pulls them back).
    Download {
        #[arg(long)]
        message_key: String,
        /// Local output file, or - for unadorned binary stdout.
        #[arg(short = 'o', long, default_value = "-")]
        output: PathBuf,
        /// raw keeps the original bytes; wav or mp3 decodes for ordinary audio tools.
        #[arg(long, visible_alias = "decode", value_enum, default_value = "raw")]
        format: attachment_io::VoiceAudioFormat,
        /// If the audio is not synced yet, run a targeted attachment repair first.
        #[arg(long)]
        repair: bool,
        /// Maximum seconds to wait for the targeted repair (with --repair).
        #[arg(long, default_value_t = 60, value_parser = clap::value_parser!(u64).range(1..=600))]
        wait_seconds: u64,
        #[command(flatten)]
        edge: attachment_io::EdgeRepairArgs,
    },
    /// Transcribe one voice message if its audio attachment is available.
    Transcribe {
        #[arg(long)]
        message_key: String,
        #[arg(long)]
        provider: Option<String>,
        #[arg(long)]
        language: Option<String>,
        #[arg(long)]
        force: bool,
    },
    /// Transcribe a bounded window of voice messages.
    Warm {
        #[command(flatten)]
        filters: VoiceFilterArgs,
        #[arg(long)]
        provider: Option<String>,
        #[arg(long)]
        language: Option<String>,
        #[arg(long)]
        force: bool,
    },
}

#[derive(Debug, Clone, Args)]
struct VoiceFilterArgs {
    #[arg(long)]
    conversation_id: Option<String>,
    #[arg(long)]
    sender_wxid: Option<String>,
    #[arg(long)]
    after: Option<String>,
    #[arg(long)]
    before: Option<String>,
    #[arg(long)]
    cursor: Option<String>,
    #[arg(long, default_value_t = 10)]
    limit: i64,
    #[arg(long, value_enum, default_value = "desc")]
    order: Order,
}

#[derive(Debug, Subcommand)]
enum SnsCommand {
    /// Resolve a contact, page through their Moments, and persist the returned posts.
    Fetch {
        #[command(flatten)]
        args: SnsFetchArgs,
    },
    /// List stored Moments posts from local memory.
    List {
        #[command(flatten)]
        filters: SnsFilterArgs,
    },
    /// Export a local AI analysis package, refreshing from GeWe by default.
    Export {
        #[command(flatten)]
        args: SnsExportArgs,
    },
}

#[derive(Debug, Clone, Args)]
struct SnsFetchArgs {
    /// Human nickname, WeChat ID, alias, or other search wording. The CLI resolves it through GeWe.
    #[arg(long)]
    contact: Option<String>,
    /// Exact internal wxid/v3 escape hatch.
    #[arg(long)]
    target_wxid: Option<String>,
    #[arg(long)]
    after: Option<String>,
    #[arg(long)]
    before: Option<String>,
    #[arg(long)]
    max_pages: Option<i64>,
    #[arg(long, default_value_t = 50)]
    limit: i64,
    #[arg(long, default_value_t = false)]
    include_outside_first_page: bool,
    #[arg(long = "no-decrypt", action = ArgAction::SetFalse, default_value_t = true)]
    decrypt: bool,
}

#[derive(Debug, Clone, Args)]
struct SnsFilterArgs {
    #[arg(long)]
    target_wxid: Option<String>,
    #[arg(long)]
    q: Option<String>,
    #[arg(long)]
    after: Option<String>,
    #[arg(long)]
    before: Option<String>,
    #[arg(long)]
    cursor: Option<String>,
    #[arg(long, default_value_t = 50)]
    limit: i64,
    #[arg(long, value_enum, default_value = "desc")]
    order: Order,
}

#[derive(Debug, Clone, Args)]
struct SnsExportArgs {
    /// Human nickname, WeChat ID, alias, or other search wording. When refresh is enabled, this is resolved through GeWe.
    #[arg(long)]
    contact: Option<String>,
    /// Exact internal wxid/v3 escape hatch.
    #[arg(long)]
    target_wxid: Option<String>,
    #[arg(long)]
    after: Option<String>,
    #[arg(long)]
    before: Option<String>,
    #[arg(long)]
    max_pages: Option<i64>,
    #[arg(long, default_value_t = 50)]
    limit: i64,
    #[arg(long, value_enum, default_value = "markdown")]
    format: SnsExportFormat,
    #[arg(short = 'o', long)]
    output: PathBuf,
    #[arg(long = "no-refresh", action = ArgAction::SetFalse, default_value_t = true)]
    refresh: bool,
    #[arg(long = "no-decrypt", action = ArgAction::SetFalse, default_value_t = true)]
    decrypt: bool,
}

#[derive(Debug, Clone, ValueEnum)]
enum SnsExportFormat {
    Markdown,
    Jsonl,
}

#[derive(Debug, Subcommand)]
enum ChatroomsCommand {
    /// List stored membership snapshots for a chatroom.
    Snapshots {
        #[arg(long)]
        chatroom_id: String,
        #[arg(long, default_value_t = 50)]
        limit: u32,
    },
    /// List snapshot-diff member events for a chatroom.
    Events {
        #[arg(long)]
        chatroom_id: String,
        #[arg(long, default_value_t = 50)]
        limit: u32,
    },
    /// List structured system events for a chatroom.
    SystemEvents {
        #[arg(long)]
        chatroom_id: String,
        #[arg(long, default_value_t = 50)]
        limit: u32,
    },
}

#[derive(Debug, Subcommand)]
enum IngestCommand {
    /// Normalize a raw GeWe callback JSON file and print the ingest payload.
    Normalize {
        #[arg(long)]
        file: PathBuf,
        #[arg(long)]
        received_at: Option<String>,
    },
    /// Normalize a raw GeWe callback JSON file and send it to memory.
    File {
        #[arg(long)]
        file: PathBuf,
        #[arg(long)]
        received_at: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
enum SyncCommand {
    /// Pull raw events from gewe-skill-edge admin export and write them to memory.
    Edge {
        #[arg(
            long,
            env = "GEWE_SKILL_EDGE_URL",
            default_value = "https://gewe-agent.wangnov-ai.com"
        )]
        edge_url: String,
        #[arg(long, env = "GEWE_SKILL_EDGE_ADMIN_TOKEN", hide_env_values = true)]
        admin_token: String,
        #[arg(long)]
        after_raw_event_id: Option<i64>,
        #[arg(long, default_value_t = 100)]
        limit: u32,
        #[arg(
            long,
            env = "GEWE_SKILL_SYNC_CURSOR_FILE",
            default_value = "/opt/gewe-skill-memory/data/edge-sync.cursor"
        )]
        cursor_file: PathBuf,
        /// Keep paging until caught up (a page shorter than --limit, or empty), at most --max-pages.
        #[arg(long)]
        drain: bool,
        /// Page cap for --drain.
        #[arg(long, default_value_t = 50, value_parser = clap::value_parser!(u32).range(1..=1000))]
        max_pages: u32,
    },
    /// Pull completed attachments from gewe-skill-edge and store them locally.
    Attachments {
        #[arg(
            long,
            env = "GEWE_SKILL_EDGE_URL",
            default_value = "https://gewe-agent.wangnov-ai.com"
        )]
        edge_url: String,
        #[arg(long, env = "GEWE_SKILL_EDGE_ADMIN_TOKEN", hide_env_values = true)]
        admin_token: String,
        #[arg(long)]
        after_job_id: Option<i64>,
        #[arg(long, default_value_t = 50)]
        limit: u32,
        #[arg(
            long,
            env = "GEWE_SKILL_ATTACHMENT_CURSOR_FILE",
            default_value = "/opt/gewe-skill-memory/data/edge-attachment-sync.cursor"
        )]
        cursor_file: PathBuf,
        /// Page by completion time instead of job id, so old jobs that are downloaded again get picked up when they complete.
        #[arg(long)]
        by_completed: bool,
        /// Start of the completion-time window (RFC 3339); defaults to the completed cursor file, else 7 days ago.
        #[arg(long)]
        completed_after: Option<String>,
        #[arg(
            long,
            env = "GEWE_SKILL_ATTACHMENT_COMPLETED_CURSOR_FILE",
            default_value = "/opt/gewe-skill-memory/data/edge-attachment-sync.completed.cursor"
        )]
        completed_cursor_file: PathBuf,
        #[arg(
            long,
            env = "GEWE_SKILL_ATTACHMENT_DIR",
            default_value = "/opt/gewe-skill-memory/data/attachments"
        )]
        attachment_dir: PathBuf,
        /// Keep paging until caught up (a page shorter than --limit, or empty), at most --max-pages.
        #[arg(long)]
        drain: bool,
        /// Page cap for --drain.
        #[arg(long, default_value_t = 50, value_parser = clap::value_parser!(u32).range(1..=1000))]
        max_pages: u32,
    },
    /// Inspect the edge attachment download queue.
    AttachmentQueue {
        #[arg(
            long,
            env = "GEWE_SKILL_EDGE_URL",
            default_value = "https://gewe-agent.wangnov-ai.com"
        )]
        edge_url: String,
        #[arg(long, env = "GEWE_SKILL_EDGE_ADMIN_TOKEN", hide_env_values = true)]
        admin_token: String,
        #[arg(long)]
        status: Option<String>,
        #[arg(long)]
        asset_type: Option<String>,
        #[arg(long)]
        after_job_id: Option<i64>,
        #[arg(long, default_value_t = 100)]
        limit: u32,
    },
    /// Backfill missing edge attachment download jobs from stored messages.
    AttachmentBackfill {
        #[arg(
            long,
            env = "GEWE_SKILL_EDGE_URL",
            default_value = "https://gewe-agent.wangnov-ai.com"
        )]
        edge_url: String,
        #[arg(long, env = "GEWE_SKILL_EDGE_ADMIN_TOKEN", hide_env_values = true)]
        admin_token: String,
        #[arg(long, default_value = "all")]
        asset_type: String,
        #[arg(long)]
        schema_version: Option<String>,
        #[arg(long, default_value_t = false)]
        include_existing: bool,
        #[arg(long, default_value_t = 100)]
        limit: u32,
    },
    /// Requeue pending/retryable/stale edge attachment download jobs.
    AttachmentRequeue {
        #[arg(
            long,
            env = "GEWE_SKILL_EDGE_URL",
            default_value = "https://gewe-agent.wangnov-ai.com"
        )]
        edge_url: String,
        #[arg(long, env = "GEWE_SKILL_EDGE_ADMIN_TOKEN", hide_env_values = true)]
        admin_token: String,
    },
    /// Reset terminal edge attachment jobs, then send them back to the queue.
    AttachmentRetry {
        #[arg(
            long,
            env = "GEWE_SKILL_EDGE_URL",
            default_value = "https://gewe-agent.wangnov-ai.com"
        )]
        edge_url: String,
        #[arg(long, env = "GEWE_SKILL_EDGE_ADMIN_TOKEN", hide_env_values = true)]
        admin_token: String,
        #[arg(long, default_value = "failed")]
        status: String,
        #[arg(long)]
        asset_type: Option<String>,
        #[arg(long, default_value_t = 20)]
        limit: u32,
    },
    /// Run one bounded attachment queue repair sweep: backfill, requeue, then sync completed files.
    AttachmentRepair {
        /// Repair only this message, without touching global queues or sync cursors.
        #[arg(long)]
        message_key: Option<String>,
        /// Maximum seconds to wait for the targeted download and memory sync.
        #[arg(long, default_value_t = 180, value_parser = clap::value_parser!(u64).range(1..=600))]
        wait_seconds: u64,
        #[arg(
            long,
            env = "GEWE_SKILL_EDGE_URL",
            default_value = "https://gewe-agent.wangnov-ai.com"
        )]
        edge_url: String,
        #[arg(long, env = "GEWE_SKILL_EDGE_ADMIN_TOKEN", hide_env_values = true)]
        admin_token: String,
        #[arg(
            long,
            env = "GEWE_SKILL_ATTACHMENT_REPAIR_ASSET_TYPE",
            default_value = "all"
        )]
        asset_type: String,
        #[arg(long)]
        schema_version: Option<String>,
        #[arg(long, default_value_t = false)]
        include_existing: bool,
        #[arg(
            long,
            env = "GEWE_SKILL_ATTACHMENT_REPAIR_BACKFILL_LIMIT",
            default_value_t = 100
        )]
        backfill_limit: u32,
        #[arg(
            long,
            env = "GEWE_SKILL_ATTACHMENT_REPAIR_SYNC_LIMIT",
            default_value_t = 50
        )]
        sync_limit: u32,
        #[arg(
            long,
            env = "GEWE_SKILL_ATTACHMENT_REPAIR_SETTLE_MS",
            default_value_t = 2_000
        )]
        settle_ms: u64,
        #[arg(
            long,
            env = "GEWE_SKILL_ATTACHMENT_CURSOR_FILE",
            default_value = "/opt/gewe-skill-memory/data/edge-attachment-sync.cursor"
        )]
        cursor_file: PathBuf,
        #[arg(
            long,
            env = "GEWE_SKILL_ATTACHMENT_DIR",
            default_value = "/opt/gewe-skill-memory/data/attachments"
        )]
        attachment_dir: PathBuf,
    },
    /// Pull chatroom snapshots and member/system events from gewe-skill-edge into memory.
    ChatroomEvents {
        #[arg(
            long,
            env = "GEWE_SKILL_EDGE_URL",
            default_value = "https://gewe-agent.wangnov-ai.com"
        )]
        edge_url: String,
        #[arg(long, env = "GEWE_SKILL_EDGE_ADMIN_TOKEN", hide_env_values = true)]
        admin_token: String,
        #[arg(long)]
        chatroom_id: Option<String>,
        #[arg(long)]
        after_snapshot_id: Option<i64>,
        #[arg(long)]
        after_member_event_id: Option<i64>,
        #[arg(long)]
        after_system_event_id: Option<i64>,
        #[arg(long, default_value_t = 100)]
        limit: u32,
        #[arg(
            long,
            env = "GEWE_SKILL_CHATROOM_SNAPSHOT_CURSOR_FILE",
            default_value = "/opt/gewe-skill-memory/data/edge-chatroom-snapshots.cursor"
        )]
        snapshot_cursor_file: PathBuf,
        #[arg(
            long,
            env = "GEWE_SKILL_CHATROOM_MEMBER_EVENT_CURSOR_FILE",
            default_value = "/opt/gewe-skill-memory/data/edge-chatroom-member-events.cursor"
        )]
        member_cursor_file: PathBuf,
        #[arg(
            long,
            env = "GEWE_SKILL_CHATROOM_SYSTEM_EVENT_CURSOR_FILE",
            default_value = "/opt/gewe-skill-memory/data/edge-chatroom-system-events.cursor"
        )]
        system_cursor_file: PathBuf,
    },
}

#[derive(Debug, Subcommand)]
enum MaintenanceCommand {
    /// Correct stored attachment MIME columns and JSON from file headers. Defaults to dry-run.
    AttachmentMimeBackfill {
        #[arg(long, conflicts_with = "apply")]
        dry_run: bool,
        #[arg(long)]
        apply: bool,
    },
    /// Recompute the kind of stored appmsg (`msg_type` 49) messages from the appmsg's own
    /// `<type>`, fixing quotes and mini programs filed as `AppMsg`. Defaults to dry-run.
    ReclassifyAppmsg {
        #[arg(long, conflicts_with = "apply")]
        dry_run: bool,
        #[arg(long)]
        apply: bool,
    },
    /// Replace rounded `newMsgId`s with exact ones from the edge's stored callbacks (kept 30
    /// days). Message keys do not change. Defaults to dry-run.
    BackfillExactMsgIds {
        #[arg(long, conflicts_with = "apply")]
        dry_run: bool,
        #[arg(long)]
        apply: bool,
        /// How far back to look; the edge keeps callback text for 30 days.
        #[arg(long, default_value_t = 31)]
        days: i64,
        #[arg(
            long,
            env = "GEWE_SKILL_EDGE_URL",
            default_value = "https://gewe-agent.wangnov-ai.com"
        )]
        edge_url: String,
        #[arg(long, env = "GEWE_SKILL_EDGE_ADMIN_TOKEN", hide_env_values = true)]
        edge_admin_token: Option<String>,
    },
    /// Summarize memory, attachment, voice transcript, identity, and chatroom event health.
    Status,
    /// Agent-oriented data readiness report with ordered maintenance actions.
    DataHealth {
        /// Include Cloudflare edge attachment queue evidence. Recommended before media-heavy analysis.
        #[arg(long, default_value_t = false)]
        with_edge_queue: bool,
        /// Edge worker base URL.
        #[arg(
            long,
            env = "GEWE_SKILL_EDGE_URL",
            default_value = "https://gewe-agent.wangnov-ai.com"
        )]
        edge_url: String,
        /// Edge admin token.
        #[arg(long, env = "GEWE_SKILL_EDGE_ADMIN_TOKEN", hide_env_values = true)]
        edge_admin_token: Option<String>,
        /// Maximum voice rows to inspect for ASR and attachment readiness.
        #[arg(long, default_value_t = 200)]
        voice_limit: i64,
        /// Maximum edge attachment jobs to inspect when --with-edge-queue is enabled.
        #[arg(long, default_value_t = 1000)]
        edge_queue_limit: u32,
    },
    /// Check recent speaker identity memory without broad contact polling.
    IdentityHealth {
        #[command(flatten)]
        filters: MessageFilterArgs,
        /// Maximum unique speaker scopes to inspect from the returned message window.
        #[arg(long, default_value_t = 100)]
        max_speakers: usize,
        /// Include compact per-speaker profile details in the output.
        #[arg(long, default_value_t = false)]
        include_profiles: bool,
    },
    /// Inspect edge attachment queue health across all asset types.
    AttachmentQueueHealth {
        /// Edge worker base URL.
        #[arg(
            long,
            env = "GEWE_SKILL_EDGE_URL",
            default_value = "https://gewe-agent.wangnov-ai.com"
        )]
        edge_url: String,
        /// Edge admin token.
        #[arg(long, env = "GEWE_SKILL_EDGE_ADMIN_TOKEN", hide_env_values = true)]
        edge_admin_token: Option<String>,
        /// Optional edge asset type filter, such as image, voice, video, emoji, or file.
        #[arg(long)]
        asset_type: Option<String>,
        /// Maximum edge jobs to inspect.
        #[arg(long, default_value_t = 1000)]
        limit: u32,
    },
    /// List actionable voice attachment and ASR maintenance issues.
    VoiceIssues {
        #[command(flatten)]
        filters: VoiceFilterArgs,
        #[arg(long, default_value_t = false)]
        with_edge_queue: bool,
        #[arg(
            long,
            env = "GEWE_SKILL_EDGE_URL",
            default_value = "https://gewe-agent.wangnov-ai.com"
        )]
        edge_url: String,
        #[arg(long, env = "GEWE_SKILL_EDGE_ADMIN_TOKEN", hide_env_values = true)]
        edge_admin_token: Option<String>,
        #[arg(long, default_value_t = 500)]
        edge_queue_limit: u32,
    },
    /// Run a bounded ASR repair pass and return before/after voice issue counts.
    VoiceRepair {
        #[command(flatten)]
        filters: VoiceFilterArgs,
        #[arg(long)]
        provider: Option<String>,
        #[arg(long)]
        language: Option<String>,
        #[arg(long, default_value_t = false)]
        force: bool,
    },
    /// Refresh missing display memory for wxids seen in recent chatroom events.
    IdentityBackfill {
        #[arg(long, default_value_t = 500)]
        event_limit: i64,
        #[arg(long, default_value_t = 10)]
        max_chatrooms: i64,
        #[arg(long, default_value_t = 100)]
        max_wxids: i64,
        #[arg(long = "no-contact-detail", action = ArgAction::SetFalse, default_value_t = true)]
        contact_detail: bool,
        #[arg(long, default_value_t = false)]
        dry_run: bool,
    },
    /// Backfill ready voice messages that do not have completed transcripts yet.
    AsrBackfill {
        #[command(flatten)]
        filters: VoiceFilterArgs,
        #[arg(long)]
        provider: Option<String>,
        #[arg(long)]
        language: Option<String>,
        #[arg(long, default_value_t = false)]
        force: bool,
    },
}

#[derive(Debug, Subcommand)]
enum RequestCommand {
    /// GET a read-only memory API path with configured auth.
    Get {
        #[arg(long)]
        path: String,
        #[arg(long = "query")]
        query_pairs: Vec<String>,
    },
}

#[derive(Debug, Deserialize)]
struct EdgeExportResponse {
    events: Vec<EdgeExportEvent>,
    next_after_raw_event_id: i64,
}

#[derive(Debug, Deserialize)]
struct EdgeExportEvent {
    raw_event_id: i64,
    received_at: String,
    body: Option<Value>,
    /// The edge kept every digit of the body's integers.
    #[serde(default)]
    lossless_ids: bool,
}

#[derive(Debug, Deserialize)]
struct EdgeChatroomSnapshotResponse {
    snapshots: Vec<EdgeChatroomSnapshot>,
    next_after_snapshot_id: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct EdgeChatroomSnapshot {
    id: i64,
    received_at: String,
    chatroom_id: String,
    chatroom_name: Option<String>,
    chatroom_version: Option<i64>,
    member_count: i64,
    member_hash: String,
    members_json: String,
}

#[derive(Debug, Deserialize)]
struct EdgeChatroomMemberEventResponse {
    events: Vec<EdgeChatroomMemberEvent>,
    next_after_event_id: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct EdgeChatroomMemberEvent {
    id: i64,
    received_at: String,
    event_type: String,
    chatroom_id: String,
    member_wxid: Option<String>,
    previous_chatroom_name: Option<String>,
    current_chatroom_name: Option<String>,
    previous_member_count: Option<i64>,
    current_member_count: Option<i64>,
    previous_snapshot_id: Option<i64>,
    current_snapshot_id: Option<i64>,
    details_json: Option<String>,
}

#[derive(Debug, Deserialize)]
struct EdgeChatroomSystemEventResponse {
    events: Vec<EdgeChatroomSystemEvent>,
    next_after_event_id: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct EdgeChatroomSystemEvent {
    id: i64,
    received_at: String,
    event_type: String,
    chatroom_id: String,
    actor_wxid: Option<String>,
    actor_name: Option<String>,
    target_wxid: Option<String>,
    target_name: Option<String>,
    target_wxids_json: Option<String>,
    target_names_json: Option<String>,
    previous_value: Option<String>,
    current_value: Option<String>,
    template_text: Option<String>,
    content_text: Option<String>,
    raw_event_id: Option<i64>,
    message_id: Option<i64>,
    details_json: Option<String>,
}

#[derive(Debug, Deserialize)]
struct EdgeAttachmentResponse {
    attachments: Vec<EdgeAttachment>,
    next_after_job_id: i64,
    #[serde(default)]
    next_completed_after: Option<String>,
}

#[derive(Debug, Deserialize)]
struct EdgeAttachment {
    job_id: i64,
    job_key: Option<String>,
    message_key: Option<String>,
    raw_event_dedupe_key: Option<String>,
    appid: String,
    account_wxid: Option<String>,
    asset_type: String,
    variant: Option<String>,
    size_bytes: Option<i64>,
    mime_type: Option<String>,
    completed_at: Option<String>,
    created_at: Option<String>,
    download_path: String,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    let client = build_client(&cli)?;
    let raw_base_url = cli.base_url.clone();
    let raw_read_token = cli.read_token.clone();

    match cli.command {
        Command::Doctor => print_json(doctor(&cli, &client).await?)?,
        Command::Conversations { command } => match command {
            ConversationsCommand::List {
                limit,
                format,
                timezone,
            } => {
                let page = client.conversations(Some(limit)).await?;
                if format == message_output::MessageFormat::Text {
                    print!(
                        "{}",
                        message_output::render_conversations(&page.items, &timezone)?
                    );
                } else {
                    print_json(page)?;
                }
            }
        },
        Command::Identity { command } => match command {
            IdentityCommand::Resolve {
                q,
                chatroom_id,
                limit,
            } => {
                let mut response = client.resolve_identity(&q, Some(limit)).await?;
                if let Some(chatroom_id) = chatroom_id {
                    let contact_ids = response
                        .items
                        .iter()
                        .filter(|item| item.entity_type == "contact" && item.score >= 0.9)
                        .map(|item| item.entity_id.clone())
                        .collect::<Vec<_>>();
                    response.items.retain(|item| {
                        item.chatroom_id.as_deref() == Some(chatroom_id.as_str())
                            || item.chatroom_ids.contains(&chatroom_id)
                            || (item.entity_type == "chatroom" && item.entity_id == chatroom_id)
                    });
                    for contact_id in contact_ids {
                        let member_response = client
                            .resolve_identity(&contact_id, Some(limit.max(50)))
                            .await?;
                        for mut item in member_response.items {
                            if item.entity_type != "chatroom"
                                && item.chatroom_ids.contains(&chatroom_id)
                            {
                                item.entity_type = "chatroom_member".to_string();
                                item.chatroom_id = Some(chatroom_id.clone());
                            }
                            if item.entity_type != "chatroom_member"
                                || item.chatroom_id.as_deref() != Some(chatroom_id.as_str())
                                || response.items.iter().any(|existing| {
                                    existing.entity_type == item.entity_type
                                        && existing.entity_id == item.entity_id
                                        && existing.chatroom_id == item.chatroom_id
                                })
                            {
                                continue;
                            }
                            response.items.push(item);
                        }
                    }
                }
                response.items = gewe_skill_core::identity::merge_identity_matches(response.items);
                print_json(response)?;
            }
            IdentityCommand::Inspect { wxid, chatroom_id } => {
                print_json(
                    client
                        .identity_profile(&wxid, chatroom_id.as_deref())
                        .await?,
                )?;
            }
            IdentityCommand::Refresh {
                full,
                chatroom_id,
                wxids,
                recent_chatrooms,
            } => {
                let request = IdentityRefreshRequest {
                    full: Some(full),
                    chatroom_id,
                    wxids: (!wxids.is_empty()).then_some(wxids),
                    recent_chatrooms,
                };
                print_json(client.refresh_identity(&request).await?)?;
            }
            IdentityCommand::Warm {
                chatroom_id,
                recent_messages,
                max_contacts,
            } => {
                let max_contacts = max_contacts.clamp(1, 500);
                let chatroom_refresh = client
                    .refresh_identity(&IdentityRefreshRequest {
                        full: Some(false),
                        chatroom_id: Some(chatroom_id.clone()),
                        wxids: None,
                        recent_chatrooms: None,
                    })
                    .await?;

                let messages = client
                    .messages(&MessageQuery {
                        q: None,
                        conversation_id: Some(chatroom_id.clone()),
                        sender_wxid: None,
                        kind: None,
                        direction: None,
                        after: None,
                        before: None,
                        cursor: None,
                        limit: Some(recent_messages.clamp(1, 1000)),
                        order: Some("desc".to_string()),
                        dm: None,
                    })
                    .await?;

                let mut active_wxids = Vec::new();
                for message in &messages.items {
                    let Some(sender_wxid) = message.sender_wxid.as_deref() else {
                        continue;
                    };
                    if sender_wxid.is_empty()
                        || sender_wxid.ends_with("@chatroom")
                        || active_wxids.iter().any(|item| item == sender_wxid)
                    {
                        continue;
                    }
                    active_wxids.push(sender_wxid.to_string());
                    if active_wxids.len() >= max_contacts {
                        break;
                    }
                }

                let contact_refresh = if active_wxids.is_empty() {
                    None
                } else {
                    Some(
                        client
                            .refresh_identity(&IdentityRefreshRequest {
                                full: Some(false),
                                chatroom_id: None,
                                wxids: Some(active_wxids.clone()),
                                recent_chatrooms: None,
                            })
                            .await?,
                    )
                };

                print_json(serde_json::json!({
                    "ok": chatroom_refresh.ok && contact_refresh.as_ref().map(|item| item.ok).unwrap_or(true),
                    "strategy": "chatroom_active_contacts",
                    "chatroom_id": chatroom_id,
                    "recent_messages_scanned": messages.items.len(),
                    "max_contacts": max_contacts,
                    "active_contacts_refreshed": active_wxids.len(),
                    "active_wxids": active_wxids,
                    "chatroom_refresh": chatroom_refresh,
                    "contact_refresh": contact_refresh,
                }))?;
            }
        },
        Command::Send { options, command } => send::run(&client, options, command).await?,
        Command::Query { command } => match command {
            QueryCommand::Messages { args } => {
                let output = args.output.clone();
                let mut result = agent_query_messages(&client, args).await?;
                if result["ok"] == true {
                    result["memory_freshness"] = message_output::memory_freshness(&client).await;
                }
                message_output::print_agent(&result, &output)?;
            }
            QueryCommand::ChatroomEvents { args } => {
                print_json(chatroom_events::agent_query_chatroom_events(&client, args).await?)?;
            }
        },
        Command::Messages { command } => match command {
            MessagesCommand::List { filters, output } => {
                message_output::print_page(&client, &message_query(None, filters), &output).await?;
            }
            MessagesCommand::Search { q, filters, output } => {
                message_output::print_page(&client, &message_query(Some(q), filters), &output)
                    .await?;
            }
            MessagesCommand::Context {
                message_key,
                before,
                after,
                output,
            } => {
                message_output::print_context(&client, &message_key, before, after, &output)
                    .await?;
            }
        },
        Command::Attachments { command } => match command {
            AttachmentsCommand::List {
                limit,
                message_key,
                kind,
            } => {
                let mut page = if let Some(message_key) = message_key {
                    client.attachments_by_message_keys(&[message_key]).await?
                } else {
                    client.recent_attachments(Some(limit)).await?
                };
                if let Some(kind) = kind {
                    page.items
                        .retain(|item| format!("{:?}", item.kind).eq_ignore_ascii_case(&kind));
                }
                print_json(page)?;
            }
            AttachmentsCommand::Download {
                sha256,
                message_key,
                index,
                output,
                repair,
                wait_seconds,
                edge,
            } => {
                let repair = repair.then(|| edge.with_wait(wait_seconds));
                download_selected_attachment(&client, sha256, message_key, index, output, repair)
                    .await?;
            }
        },
        Command::Voice { command } => match command {
            VoiceCommand::List {
                filters,
                missing_only,
            } => {
                print_json(
                    client
                        .voices(&voice_query(filters, Some(missing_only)))
                        .await?,
                )?;
            }
            VoiceCommand::Download {
                message_key,
                output,
                format,
                repair,
                wait_seconds,
                edge,
            } => {
                let repair = repair.then(|| edge.with_wait(wait_seconds));
                attachment_io::download_voice_audio(&client, &message_key, format, output, repair)
                    .await?;
            }
            VoiceCommand::Transcribe {
                message_key,
                provider,
                language,
                force,
            } => {
                print_json(
                    client
                        .transcribe_voice(&VoiceTranscribeRequest {
                            message_key,
                            provider,
                            language,
                            force: Some(force),
                        })
                        .await?,
                )?;
            }
            VoiceCommand::Warm {
                filters,
                provider,
                language,
                force,
            } => {
                print_json(
                    client
                        .warm_voice(&VoiceWarmRequest {
                            conversation_id: filters.conversation_id,
                            sender_wxid: filters.sender_wxid,
                            after: filters.after,
                            before: filters.before,
                            limit: Some(filters.limit),
                            provider,
                            language,
                            force: Some(force),
                        })
                        .await?,
                )?;
            }
        },
        Command::Sns { command } => match command {
            SnsCommand::Fetch { args } => {
                print_json(client.fetch_sns(&sns_fetch_request(args)).await?)?;
            }
            SnsCommand::List { filters } => {
                print_json(client.sns_posts(&sns_query(filters)).await?)?;
            }
            SnsCommand::Export { args } => {
                let stdout = args.output == Path::new("-");
                let report = export_sns_analysis_package(&client, args).await?;
                if !stdout {
                    print_json(report)?;
                }
            }
        },
        Command::Chatrooms { command } => match command {
            ChatroomsCommand::Snapshots { chatroom_id, limit } => {
                print_json(client.chatroom_snapshots(&chatroom_id, Some(limit)).await?)?
            }
            ChatroomsCommand::Events { chatroom_id, limit } => {
                print_json(client.chatroom_events(&chatroom_id, Some(limit)).await?)?
            }
            ChatroomsCommand::SystemEvents { chatroom_id, limit } => print_json(
                client
                    .chatroom_system_events(&chatroom_id, Some(limit))
                    .await?,
            )?,
        },
        Command::Ingest { command } => match command {
            IngestCommand::Normalize { file, received_at } => {
                let payload = normalize_file(file, received_at)?;
                print_json(payload)?;
            }
            IngestCommand::File { file, received_at } => {
                let payload = normalize_file(file, received_at)?;
                print_json(client.write_event(&payload).await?)?;
            }
        },
        Command::Sync { command } => match command {
            SyncCommand::Edge {
                edge_url,
                admin_token,
                after_raw_event_id,
                limit,
                cursor_file,
                drain,
                max_pages,
            } => {
                let pages = if drain { max_pages } else { 1 };
                let result = drain_pages(limit, pages, "next_after_raw_event_id", |page| {
                    // Only the first page honours an explicit start; later pages follow the cursor file.
                    sync_edge(
                        &client,
                        &edge_url,
                        &admin_token,
                        after_raw_event_id.filter(|_| page == 1),
                        limit,
                        cursor_file.clone(),
                    )
                })
                .await?;
                print_json(result)?;
            }
            SyncCommand::Attachments {
                edge_url,
                admin_token,
                after_job_id,
                limit,
                cursor_file,
                by_completed,
                completed_after,
                completed_cursor_file,
                attachment_dir,
                drain,
                max_pages,
            } => {
                let pages = if drain { max_pages } else { 1 };
                let result = drain_pages(limit, pages, "cursor_written", |page| {
                    let client = &client;
                    let edge_url = &edge_url;
                    let admin_token = &admin_token;
                    let completed_after = completed_after.clone().filter(|_| page == 1);
                    let after_job_id = after_job_id.filter(|_| page == 1);
                    let cursor_file = cursor_file.clone();
                    let completed_cursor_file = completed_cursor_file.clone();
                    let attachment_dir = attachment_dir.clone();
                    async move {
                        if by_completed {
                            sync_edge_attachments_by_completed(
                                client,
                                edge_url,
                                admin_token,
                                completed_after,
                                limit,
                                completed_cursor_file,
                                attachment_dir,
                            )
                            .await
                        } else {
                            sync_edge_attachments(
                                client,
                                edge_url,
                                admin_token,
                                after_job_id,
                                limit,
                                cursor_file,
                                attachment_dir,
                            )
                            .await
                        }
                    }
                })
                .await?;
                print_json(result)?;
            }
            SyncCommand::AttachmentQueue {
                edge_url,
                admin_token,
                status,
                asset_type,
                after_job_id,
                limit,
            } => {
                let result = edge_download_jobs(
                    &edge_url,
                    &admin_token,
                    status,
                    asset_type,
                    after_job_id,
                    limit,
                )
                .await?;
                print_json(result)?;
            }
            SyncCommand::AttachmentBackfill {
                edge_url,
                admin_token,
                asset_type,
                schema_version,
                include_existing,
                limit,
            } => {
                let result = backfill_edge_download_jobs(
                    &edge_url,
                    &admin_token,
                    normalize_asset_type_filter(&asset_type),
                    schema_version,
                    include_existing,
                    limit,
                )
                .await?;
                print_json(result)?;
            }
            SyncCommand::AttachmentRequeue {
                edge_url,
                admin_token,
            } => {
                let result = requeue_edge_download_jobs(&edge_url, &admin_token).await?;
                print_json(result)?;
            }
            SyncCommand::AttachmentRetry {
                edge_url,
                admin_token,
                status,
                asset_type,
                limit,
            } => {
                let result = retry_edge_download_jobs(
                    &edge_url,
                    &admin_token,
                    status,
                    normalize_asset_type_filter_opt(asset_type),
                    limit,
                )
                .await?;
                print_json(result)?;
            }
            SyncCommand::AttachmentRepair {
                message_key,
                wait_seconds,
                edge_url,
                admin_token,
                asset_type,
                schema_version,
                include_existing,
                backfill_limit,
                sync_limit,
                settle_ms,
                cursor_file,
                attachment_dir,
            } => {
                let result = if let Some(message_key) = message_key {
                    repair_one_message_attachment(
                        &client,
                        &edge_url,
                        &admin_token,
                        &message_key,
                        wait_seconds,
                        &attachment_dir,
                    )
                    .await?
                } else {
                    repair_edge_attachment_queue(
                        &client,
                        &edge_url,
                        &admin_token,
                        normalize_asset_type_filter(&asset_type),
                        schema_version,
                        include_existing,
                        backfill_limit,
                        sync_limit,
                        settle_ms,
                        cursor_file,
                        attachment_dir,
                    )
                    .await?
                };
                print_json(result)?;
            }
            SyncCommand::ChatroomEvents {
                edge_url,
                admin_token,
                chatroom_id,
                after_snapshot_id,
                after_member_event_id,
                after_system_event_id,
                limit,
                snapshot_cursor_file,
                member_cursor_file,
                system_cursor_file,
            } => {
                let result = sync_chatroom_events(
                    &client,
                    &edge_url,
                    &admin_token,
                    chatroom_id,
                    after_snapshot_id,
                    after_member_event_id,
                    after_system_event_id,
                    limit,
                    snapshot_cursor_file,
                    member_cursor_file,
                    system_cursor_file,
                )
                .await?;
                print_json(result)?;
            }
        },
        Command::Maintenance { command } => match command {
            MaintenanceCommand::AttachmentMimeBackfill { dry_run: _, apply } => {
                let mut cursor = 0;
                let mut scanned = 0;
                let mut changed = 0;
                let mut missing_files = 0;
                let mut concurrent_updates = 0;
                let mut details = Vec::new();
                loop {
                    let report = client.attachment_mime_backfill(!apply, cursor, 200).await?;
                    scanned += report["scanned"].as_u64().unwrap_or(0);
                    changed += report["changed"].as_u64().unwrap_or(0);
                    missing_files += report["missing_files"].as_u64().unwrap_or(0);
                    concurrent_updates += report["concurrent_updates"].as_u64().unwrap_or(0);
                    details.extend(report["changes"].as_array().cloned().unwrap_or_default());
                    let next = report["next_after_id"].as_i64().unwrap_or(cursor);
                    if next <= cursor || report["scanned"].as_u64().unwrap_or(0) < 200 {
                        break;
                    }
                    cursor = next;
                }
                print_json(
                    serde_json::json!({ "ok": true, "dry_run": !apply, "scanned": scanned, "changed": changed, "missing_files": missing_files, "concurrent_updates": concurrent_updates, "changes": details }),
                )?;
            }
            MaintenanceCommand::ReclassifyAppmsg { dry_run: _, apply } => {
                print_json(reclassify_appmsg(&client, !apply).await?)?;
            }
            MaintenanceCommand::BackfillExactMsgIds {
                dry_run: _,
                apply,
                days,
                edge_url,
                edge_admin_token,
            } => {
                let token = edge_admin_token
                    .ok_or("缺少 GEWE_SKILL_EDGE_ADMIN_TOKEN，无法读取 edge 的回调原文")?;
                print_json(
                    backfill_exact_msg_ids(&client, &edge_url, &token, days, !apply).await?,
                )?;
            }
            MaintenanceCommand::Status => {
                print_json(client.maintenance_status().await?)?;
            }
            MaintenanceCommand::DataHealth {
                with_edge_queue,
                edge_url,
                edge_admin_token,
                voice_limit,
                edge_queue_limit,
            } => {
                let status = client.maintenance_status().await?;
                let edge_queue = if with_edge_queue {
                    let Some(admin_token) = edge_admin_token else {
                        return Err(
                            "missing GEWE_SKILL_EDGE_ADMIN_TOKEN for --with-edge-queue".into()
                        );
                    };
                    Some(
                        edge_download_jobs(
                            &edge_url,
                            &admin_token,
                            None,
                            None,
                            None,
                            edge_queue_limit,
                        )
                        .await?,
                    )
                } else {
                    None
                };
                let attachment_queue = if let Some(jobs) = edge_queue.as_ref() {
                    let completed_job_keys = attachment_maintenance::completed_job_keys(jobs);
                    let memory_attachments =
                        client.attachments_by_job_keys(&completed_job_keys).await?;
                    let memory_attachments = serde_json::to_value(memory_attachments)?;
                    Some(attachment_maintenance::queue_health_with_memory(
                        jobs,
                        &memory_attachments,
                    ))
                } else {
                    None
                };
                let voice_issues = voice_maintenance::voice_issues_with_edge_queue(
                    &client,
                    VoiceQuery {
                        conversation_id: None,
                        sender_wxid: None,
                        after: None,
                        before: None,
                        cursor: None,
                        limit: Some(voice_limit),
                        order: Some("desc".to_string()),
                        missing_only: None,
                    },
                    edge_queue,
                )
                .await?;
                print_json(maintenance_data_health_report(
                    status,
                    attachment_queue,
                    voice_issues,
                    with_edge_queue,
                    voice_limit,
                    edge_queue_limit,
                ))?;
            }
            MaintenanceCommand::IdentityHealth {
                filters,
                max_speakers,
                include_profiles,
            } => {
                print_json(
                    maintenance_identity_health(
                        &client,
                        message_query(None, filters),
                        max_speakers,
                        include_profiles,
                    )
                    .await?,
                )?;
            }
            MaintenanceCommand::AttachmentQueueHealth {
                edge_url,
                edge_admin_token,
                asset_type,
                limit,
            } => {
                let admin_token = edge_admin_token.ok_or_else(|| {
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "--edge-admin-token or GEWE_SKILL_EDGE_ADMIN_TOKEN is required for attachment queue health"
                    )
                })?;
                let jobs =
                    edge_download_jobs(&edge_url, &admin_token, None, asset_type, None, limit)
                        .await?;
                let completed_job_keys = attachment_maintenance::completed_job_keys(&jobs);
                let memory_attachments =
                    client.attachments_by_job_keys(&completed_job_keys).await?;
                let memory_attachments = serde_json::to_value(memory_attachments)?;
                let result =
                    attachment_maintenance::queue_health_with_memory(&jobs, &memory_attachments);
                print_json(&result)?;
            }

            MaintenanceCommand::VoiceIssues {
                filters,
                with_edge_queue,
                edge_url,
                edge_admin_token,
                edge_queue_limit,
            } => {
                let edge_queue = if with_edge_queue {
                    let Some(admin_token) = edge_admin_token else {
                        return Err(
                            "missing GEWE_SKILL_EDGE_ADMIN_TOKEN for --with-edge-queue".into()
                        );
                    };
                    Some(
                        edge_download_jobs(
                            &edge_url,
                            &admin_token,
                            None,
                            Some("voice".to_string()),
                            None,
                            edge_queue_limit,
                        )
                        .await?,
                    )
                } else {
                    None
                };
                print_json(
                    voice_maintenance::voice_issues_with_edge_queue(
                        &client,
                        voice_query(filters, None),
                        edge_queue,
                    )
                    .await?,
                )?;
            }
            MaintenanceCommand::VoiceRepair {
                filters,
                provider,
                language,
                force,
            } => {
                print_json(
                    voice_maintenance::voice_repair(
                        &client,
                        voice_query(filters, None),
                        provider,
                        language,
                        force,
                    )
                    .await?,
                )?;
            }
            MaintenanceCommand::IdentityBackfill {
                event_limit,
                max_chatrooms,
                max_wxids,
                contact_detail,
                dry_run,
            } => {
                print_json(
                    client
                        .maintenance_identity_event_backfill(&IdentityEventBackfillRequest {
                            event_limit: Some(event_limit),
                            max_chatrooms: Some(max_chatrooms),
                            max_wxids: Some(max_wxids),
                            contact_detail: Some(contact_detail),
                            dry_run: Some(dry_run),
                        })
                        .await?,
                )?;
            }
            MaintenanceCommand::AsrBackfill {
                filters,
                provider,
                language,
                force,
            } => {
                print_json(
                    client
                        .warm_voice(&VoiceWarmRequest {
                            conversation_id: filters.conversation_id,
                            sender_wxid: filters.sender_wxid,
                            after: filters.after,
                            before: filters.before,
                            limit: Some(filters.limit),
                            provider,
                            language,
                            force: Some(force),
                        })
                        .await?,
                )?;
            }
        },
        Command::Request { command } => match command {
            RequestCommand::Get { path, query_pairs } => {
                print_json(
                    raw_get(
                        &raw_base_url,
                        raw_read_token.as_deref(),
                        &path,
                        &query_pairs,
                    )
                    .await?,
                )?;
            }
        },
    }

    Ok(())
}

fn message_query(q: Option<String>, filters: MessageFilterArgs) -> MessageQuery {
    MessageQuery {
        q,
        conversation_id: filters.conversation_id,
        sender_wxid: filters.sender_wxid,
        kind: filters.kind,
        direction: filters.direction.query_value(),
        after: filters.after,
        before: filters.before,
        cursor: filters.cursor,
        limit: Some(filters.limit),
        order: Some(filters.order.query_value()),
        dm: None,
    }
}

fn sns_fetch_request(args: SnsFetchArgs) -> SnsFetchRequest {
    SnsFetchRequest {
        contact: args.contact,
        target_wxid: args.target_wxid,
        after: args.after,
        before: args.before,
        max_pages: args.max_pages,
        limit: Some(args.limit),
        include_outside_first_page: Some(args.include_outside_first_page),
        decrypt: Some(args.decrypt),
    }
}

fn sns_query(filters: SnsFilterArgs) -> SnsPostQuery {
    SnsPostQuery {
        target_wxid: filters.target_wxid,
        q: filters.q,
        after: filters.after,
        before: filters.before,
        cursor: filters.cursor,
        limit: Some(filters.limit),
        order: Some(filters.order.query_value()),
    }
}

async fn export_sns_analysis_package(
    client: &GeweSkillClient,
    args: SnsExportArgs,
) -> Result<Value, Box<dyn std::error::Error>> {
    let (items, resolved_contact, source, warnings) = if args.refresh {
        let response = client
            .fetch_sns(&SnsFetchRequest {
                contact: args.contact.clone(),
                target_wxid: args.target_wxid.clone(),
                after: args.after.clone(),
                before: args.before.clone(),
                max_pages: args.max_pages,
                limit: Some(args.limit),
                include_outside_first_page: Some(false),
                decrypt: Some(args.decrypt),
            })
            .await?;
        (
            response.items,
            response.resolved_contact,
            "gewe_fetch_then_export",
            response.warnings,
        )
    } else {
        let page = client
            .sns_posts(&SnsPostQuery {
                target_wxid: args.target_wxid.clone(),
                q: args.contact.clone(),
                after: args.after.clone(),
                before: args.before.clone(),
                cursor: None,
                limit: Some(args.limit),
                order: Some("desc".to_string()),
            })
            .await?;
        (page.items, None, "stored_posts_export", Vec::new())
    };

    let rendered = match args.format {
        SnsExportFormat::Markdown => render_sns_markdown(
            args.contact.as_deref(),
            args.target_wxid.as_deref(),
            resolved_contact.as_ref(),
            &items,
            &warnings,
        )?,
        SnsExportFormat::Jsonl => render_sns_jsonl(&items)?,
    };
    write_file_or_stdout(&args.output, rendered.as_bytes())?;
    Ok(serde_json::json!({
        "ok": true,
        "source": source,
        "output": args.output,
        "format": format!("{:?}", args.format).to_ascii_lowercase(),
        "post_count": items.len(),
        "resolved_contact": resolved_contact,
        "warnings": warnings,
        "oldest_create_time_iso": items.iter().filter_map(|item| item.create_time_iso.as_deref()).min(),
        "newest_create_time_iso": items.iter().filter_map(|item| item.create_time_iso.as_deref()).max(),
    }))
}

fn render_sns_jsonl(items: &[SnsPostRecord]) -> Result<String, serde_json::Error> {
    let mut output = String::new();
    for item in items {
        output.push_str(&serde_json::to_string(item)?);
        output.push('\n');
    }
    Ok(output)
}

fn render_sns_markdown(
    contact: Option<&str>,
    target_wxid: Option<&str>,
    resolved: Option<&SnsResolvedContact>,
    items: &[SnsPostRecord],
    warnings: &[serde_json::Value],
) -> Result<String, serde_json::Error> {
    let mut output = String::new();
    let generated_at = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let resolved_target = resolved
        .map(|item| item.target_wxid.as_str())
        .or(target_wxid)
        .unwrap_or("");
    let display_name = resolved
        .and_then(|item| item.nick_name.as_deref())
        .or_else(|| items.iter().find_map(|item| item.nick_name.as_deref()));
    let oldest = items
        .iter()
        .filter_map(|item| item.create_time_iso.as_deref())
        .min()
        .unwrap_or("");
    let newest = items
        .iter()
        .filter_map(|item| item.create_time_iso.as_deref())
        .max()
        .unwrap_or("");
    let content_style_counts = count_sns_field(items, |item| item.content_style.as_deref());
    let media_type_counts = count_sns_media_types(items);
    output.push_str("# 朋友圈分析包\n\n");
    output.push_str(&format!("- generated_at: {generated_at}\n"));
    if let Some(contact) = contact.filter(|value| !value.trim().is_empty()) {
        output.push_str(&format!("- contact_query: {}\n", markdown_inline(contact)));
    }
    if !resolved_target.is_empty() {
        output.push_str(&format!(
            "- target_wxid: {}\n",
            markdown_inline(resolved_target)
        ));
    }
    if let Some(display_name) = display_name {
        output.push_str(&format!(
            "- display_name: {}\n",
            markdown_inline(display_name)
        ));
    }
    output.push_str(&format!("- post_count: {}\n", items.len()));
    if !oldest.is_empty() || !newest.is_empty() {
        output.push_str(&format!("- time_window: {oldest} .. {newest}\n"));
    }
    output.push_str(&format!(
        "- content_style_counts: {}\n",
        serde_json::to_string(&content_style_counts)?
    ));
    output.push_str(&format!(
        "- media_type_counts: {}\n\n",
        serde_json::to_string(&media_type_counts)?
    ));
    output.push_str("## 分析说明\n\n");
    output.push_str("- 每条记录保留稳定 sns_id、发布时间、正文、内容样式、媒体数量、位置标记和基础互动计数字段。\n");
    output.push_str(
        "- Markdown 导出不会展开媒体 URL；需要完整 raw JSON 时请使用 `--format jsonl`。\n",
    );
    output.push_str(
        "- 互动字段只代表当前账号可见范围内的数据，分析时应优先依据内容、时间和主题模式。\n\n",
    );
    if !warnings.is_empty() {
        output.push_str("## 数据限制\n\n");
        for warning in warnings {
            let code = warning
                .get("code")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("warning");
            let message = warning
                .get("message")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            output.push_str(&format!(
                "- {}: {}\n",
                markdown_inline(code),
                markdown_inline(message)
            ));
        }
        output.push('\n');
    }
    output.push_str("## 朋友圈记录\n\n");
    for (index, item) in items.iter().enumerate() {
        let title_time = item.create_time_iso.as_deref().unwrap_or(&item.fetched_at);
        output.push_str(&format!(
            "### {}. {}\n\n",
            index + 1,
            markdown_inline(title_time)
        ));
        output.push_str(&format!("- sns_id: {}\n", markdown_inline(&item.sns_id)));
        if let Some(style) = item.content_style.as_deref() {
            output.push_str(&format!("- content_style: {}\n", markdown_inline(style)));
        }
        output.push_str(&format!(
            "- media: count={}, types={}\n",
            item.media_count,
            serde_json::to_string(&item.media_types)?
        ));
        output.push_str(&format!(
            "- url_count: {}, thumb_count: {}, has_location: {}\n",
            item.url_count, item.thumb_count, item.has_location
        ));
        output.push_str(&format!(
            "- visible_like_count: {}, visible_comment_count: {}, with_user_count: {}\n\n",
            item.like_count, item.comment_count, item.with_user_count
        ));
        output.push_str("正文：\n\n");
        let text = item
            .content_text
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or("(无文字正文)");
        output.push_str(&markdown_blockquote(text));
        output.push('\n');
    }
    Ok(output)
}

fn count_sns_field<'a>(
    items: &'a [SnsPostRecord],
    mut field: impl FnMut(&'a SnsPostRecord) -> Option<&'a str>,
) -> std::collections::BTreeMap<String, usize> {
    let mut counts = std::collections::BTreeMap::new();
    for item in items {
        let key = field(item)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or("unknown")
            .to_string();
        *counts.entry(key).or_default() += 1;
    }
    counts
}

fn count_sns_media_types(items: &[SnsPostRecord]) -> std::collections::BTreeMap<String, usize> {
    let mut counts = std::collections::BTreeMap::new();
    for item in items {
        if item.media_types.is_empty() {
            *counts.entry("none".to_string()).or_default() += 1;
            continue;
        }
        for media_type in &item.media_types {
            *counts.entry(media_type.clone()).or_default() += 1;
        }
    }
    counts
}

fn markdown_inline(value: &str) -> String {
    value.replace('\n', " ").replace('|', "\\|")
}

fn markdown_blockquote(value: &str) -> String {
    value
        .lines()
        .map(|line| format!("> {line}\n"))
        .collect::<String>()
}

async fn agent_query_messages(
    client: &GeweSkillClient,
    args: AgentMessageQueryArgs,
) -> Result<Value, Box<dyn std::error::Error>> {
    let conversation = resolve_conversation_for_query_mode(
        client,
        args.conversation_id.clone(),
        args.conversation.clone(),
        args.resolve_limit,
        args.dm,
    )
    .await?;
    let sender = resolve_sender_for_query(
        client,
        args.sender_wxid.clone(),
        args.sender.clone(),
        conversation.id.as_deref(),
        args.resolve_limit,
    )
    .await?;

    if (args.conversation.is_some() || args.conversation_id.is_some())
        && conversation.id.is_none()
        && (!args.allow_unresolved || args.dm)
    {
        return Ok(serde_json::json!({
            "ok": false,
            "executed": false,
            "error": if args.dm { "dm_conversation_unresolved" } else { "conversation_unresolved" },
            "hint": if args.dm { "未找到该联系人的私聊会话；--dm 只查询已有私聊，不会解析到群。" } else { "未找到会话，请检查名称或使用 --conversation-id。" },
            "resolved": {
                "conversation": conversation.to_json(),
                "sender": sender.to_json(),
            }
        }));
    }
    if args.sender.is_some() && sender.id.is_none() && !args.allow_unresolved {
        return Ok(serde_json::json!({
            "ok": false,
            "executed": false,
            "error": "sender_unresolved",
            "resolved": {
                "conversation": conversation.to_json(),
                "sender": sender.to_json(),
            }
        }));
    }

    let query = MessageQuery {
        q: args.q.clone(),
        conversation_id: conversation.id.clone(),
        sender_wxid: sender.id.clone(),
        kind: args.kind.clone(),
        direction: args.direction.query_value(),
        after: args.after.clone(),
        before: args.before.clone(),
        cursor: args.cursor.clone(),
        limit: Some(args.limit),
        order: Some(args.order.query_value()),
        dm: args.dm.then_some(true),
    };
    let messages: ApiPage<NormalizedMessage> = client.messages(&query).await?;
    let speaker_chatroom_id = conversation
        .id
        .as_deref()
        .filter(|conversation_id| conversation_id.ends_with("@chatroom"));
    let speaker_block =
        agent_speaker_block(client, args.speakers, &messages.items, speaker_chatroom_id).await?;
    let message_keys = messages
        .items
        .iter()
        .map(|message| message.message_key.clone())
        .collect::<Vec<_>>();
    let attachments: Option<ApiPage<AttachmentRecord>> = if args.attachments {
        Some(client.attachments_by_message_keys(&message_keys).await?)
    } else {
        None
    };
    let attachment_block = agent_attachment_block(
        args.attachments,
        &messages.items,
        attachments.as_ref().map(|page| page.items.as_slice()),
    );
    let voice: Option<ApiPage<VoiceItem>> = if args.voice_transcripts {
        Some(client.voices_by_message_keys(&message_keys).await?)
    } else {
        None
    };
    let agent_guidance = agent_message_query_guidance(
        &query,
        &messages,
        &attachment_block,
        voice.as_ref(),
        &speaker_block,
    );
    let resolution_summary =
        agent_query_resolution_summary(&conversation, &sender, &query, &messages);

    Ok(serde_json::json!({
        "ok": true,
        "executed": true,
        "query_mode": "agent_messages",
        "resolved": {
            "conversation": conversation.to_json(),
            "sender": sender.to_json(),
        },
        "resolution_summary": resolution_summary,
        "message_query": query,
        "messages": messages,
        "speakers": speaker_block,
        "attachments": attachment_block,
        "voice": {
            "included": args.voice_transcripts,
            "items": voice.map(|page| page.items).unwrap_or_default()
        },
        "agent_guidance": agent_guidance
    }))
}

fn agent_message_query_guidance(
    query: &MessageQuery,
    messages: &ApiPage<NormalizedMessage>,
    attachment_block: &Value,
    voice: Option<&ApiPage<VoiceItem>>,
    speaker_block: &Value,
) -> Value {
    let returned_count = messages.items.len();
    let limit = query.limit.unwrap_or(50);
    let oldest_received_at = messages
        .items
        .iter()
        .map(|message| message.received_at.as_str())
        .min()
        .map(ToString::to_string);
    let newest_received_at = messages
        .items
        .iter()
        .map(|message| message.received_at.as_str())
        .max()
        .map(ToString::to_string);
    let mut next_actions = Vec::<Value>::new();

    if let Some(cursor) = messages.next_cursor.as_deref() {
        let mut next_query = query.clone();
        next_query.cursor = Some(cursor.to_string());
        next_actions.push(agent_guidance_action(
            10,
            "continue_message_page",
            "more messages are available for the same resolved scope",
            agent_messages_cli(&next_query),
            false,
        ));
    }

    let missing_attachment_count = value_usize_at(
        attachment_block,
        &["summary", "attachment_expected_missing_count"],
    );
    if missing_attachment_count > 0 {
        next_actions.push(agent_guidance_action(
            20,
            "inspect_attachment_readiness",
            "some media-like messages in this returned window do not have synced attachment records",
            vec![
                "gewe-skill".to_string(),
                "--json".to_string(),
                "maintenance".to_string(),
                "data-health".to_string(),
                "--with-edge-queue".to_string(),
            ],
            false,
        ));
        next_actions.push(agent_guidance_action(
            21,
            "repair_attachment_queue",
            "run a bounded attachment queue repair before relying on missing media-like messages",
            attachment_repair_cli(limit),
            false,
        ));
    }

    let voice_summary = voice_guidance_summary(voice);
    let voice_issue_count = value_usize_at(&voice_summary, &["issue_count"]);
    if voice_issue_count > 0 {
        next_actions.push(agent_guidance_action(
            30,
            "inspect_voice_readiness",
            "some voice messages in this scope are missing audio, missing transcript, or have known transcript gaps",
            scoped_voice_issues_cli(query, limit),
            false,
        ));
    }
    let voice_missing_attachment_count =
        value_usize_at(&voice_summary, &["missing_attachment_count"]);
    let voice_asr_pending_count = value_usize_at(&voice_summary, &["asr_pending_count"]);
    if voice_asr_pending_count > 0 && voice_missing_attachment_count == 0 {
        next_actions.push(agent_guidance_action(
            31,
            "backfill_pending_asr",
            "voice attachments are present but some transcripts are missing; run a bounded ASR backfill for the same scope",
            scoped_asr_backfill_cli(query, limit),
            false,
        ));
    }

    let missing_display_count = value_usize_at(
        speaker_block,
        &["summary", "missing_effective_display_count"],
    );
    let identity_refresh_recommended_count = value_usize_at(
        speaker_block,
        &["summary", "identity_refresh_recommended_count"],
    );
    if missing_display_count > 0 || identity_refresh_recommended_count > 0 {
        if let Some(conversation_id) = query
            .conversation_id
            .as_deref()
            .filter(|conversation_id| conversation_id.ends_with("@chatroom"))
        {
            let reason = if identity_refresh_recommended_count > 0 {
                "some speakers in this message window have missing, stale, not-current, or unresolved identity memory"
            } else {
                "some speakers in this message window do not have human-friendly display memory yet"
            };
            next_actions.push(agent_guidance_action(
                40,
                "warm_chatroom_identity",
                reason,
                vec![
                    "gewe-skill".to_string(),
                    "--json".to_string(),
                    "identity".to_string(),
                    "warm".to_string(),
                    "--chatroom-id".to_string(),
                    conversation_id.to_string(),
                    "--recent-messages".to_string(),
                    "200".to_string(),
                    "--max-contacts".to_string(),
                    "50".to_string(),
                ],
                false,
            ));
        }
    }

    if returned_count == 0 {
        let mut broader_query = query.clone();
        broader_query.q = None;
        broader_query.sender_wxid = None;
        broader_query.kind = None;
        broader_query.direction = None;
        broader_query.cursor = None;
        next_actions.push(agent_guidance_action(
            50,
            "broaden_empty_message_query",
            "this exact resolved scope returned no messages; broaden keyword, sender, kind, or direction before concluding absence",
            agent_messages_cli(&broader_query),
            false,
        ));
    }

    if next_actions.is_empty() {
        next_actions.push(agent_guidance_action(
            100,
            "answer_from_current_window",
            "the returned bounded message window has no obvious follow-up maintenance requirement",
            agent_messages_cli(query),
            false,
        ));
    }
    let followup_action_count = next_actions
        .iter()
        .filter_map(|action| action.get("action").and_then(Value::as_str))
        .filter(|action| {
            *action != "continue_message_page" && *action != "answer_from_current_window"
        })
        .count();
    let blocking_followup_count = next_actions
        .iter()
        .filter(|action| {
            action
                .get("blocks_answer")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        })
        .count();
    let answer_readiness = if returned_count == 0 {
        "empty_needs_broaden"
    } else if blocking_followup_count > 0 {
        "blocked_by_followup"
    } else if followup_action_count > 0 {
        "answer_with_followups"
    } else {
        "ready_current_window"
    };

    serde_json::json!({
        "summary": {
            "answer_readiness": answer_readiness,
            "returned_message_count": returned_count,
            "pagination": messages.pagination,
            "limit": limit,
            "has_more": messages.next_cursor.is_some(),
            "next_cursor": messages.next_cursor,
            "oldest_received_at": oldest_received_at,
            "newest_received_at": newest_received_at,
            "query_is_scoped": query.conversation_id.is_some()
                || query.sender_wxid.is_some()
                || query.q.is_some()
                || query.after.is_some()
                || query.before.is_some()
                || query.kind.is_some()
                || query.direction.is_some(),
            "missing_attachment_count": missing_attachment_count,
            "voice": voice_summary,
            "missing_speaker_display_count": missing_display_count,
            "identity_refresh_recommended_count": identity_refresh_recommended_count,
            "followup_action_count": followup_action_count,
            "blocking_followup_count": blocking_followup_count,
        },
        "next_actions": next_actions,
        "agent_notes": [
            "answer_readiness=ready_current_window means the current bounded window is safe to answer from; answer_readiness=answer_with_followups means answer with caveats or run the recommended bounded follow-up first if the user needs completeness",
            "answer_readiness=empty_needs_broaden means the exact query returned no messages, so broaden the scoped query before saying nothing exists",
            "answer from the returned bounded window unless next_actions indicates a needed follow-up for freshness, pagination, attachments, voice, or identity",
            "continue_message_page preserves resolved stable ids; prefer it over re-resolving names when paginating",
            "recommended maintenance commands preserve the current conversation, sender, and time window whenever the target command supports those filters",
            "inspect_attachment_readiness and inspect_voice_readiness are evidence-gathering actions, not automatic proof that data is lost",
            "warm_chatroom_identity is bounded to the resolved chatroom and avoids broad contact-list polling",
            "identity_refresh_recommended_count means at least one returned speaker has missing, stale, not-current, or unresolved contact/member memory"
        ]
    })
}

fn agent_guidance_action(
    priority: u32,
    action: &str,
    reason: &str,
    recommended_cli: Vec<String>,
    blocks_answer: bool,
) -> Value {
    serde_json::json!({
        "priority": priority,
        "action": action,
        "reason": reason,
        "recommended_cli": recommended_cli,
        "blocks_answer": blocks_answer,
    })
}

fn agent_messages_cli(query: &MessageQuery) -> Vec<String> {
    let mut args = vec![
        "gewe-skill".to_string(),
        "--json".to_string(),
        "query".to_string(),
        "messages".to_string(),
    ];
    push_cli_arg(
        &mut args,
        "--conversation-id",
        query.conversation_id.as_deref(),
    );
    push_cli_arg(&mut args, "--sender-wxid", query.sender_wxid.as_deref());
    push_cli_arg(&mut args, "--q", query.q.as_deref());
    push_cli_arg(&mut args, "--kind", query.kind.as_deref());
    push_cli_arg(&mut args, "--direction", query.direction.as_deref());
    push_cli_arg(&mut args, "--after", query.after.as_deref());
    push_cli_arg(&mut args, "--before", query.before.as_deref());
    push_cli_arg(&mut args, "--cursor", query.cursor.as_deref());
    if let Some(limit) = query.limit {
        args.push("--limit".to_string());
        args.push(limit.to_string());
    }
    push_cli_arg(&mut args, "--order", query.order.as_deref());
    if query.dm == Some(true) {
        args.push("--dm".to_string());
    }
    args
}

fn scoped_voice_issues_cli(query: &MessageQuery, limit: i64) -> Vec<String> {
    let mut args = vec![
        "gewe-skill".to_string(),
        "--json".to_string(),
        "maintenance".to_string(),
        "voice-issues".to_string(),
        "--with-edge-queue".to_string(),
    ];
    push_cli_arg(
        &mut args,
        "--conversation-id",
        query.conversation_id.as_deref(),
    );
    push_cli_arg(&mut args, "--sender-wxid", query.sender_wxid.as_deref());
    push_cli_arg(&mut args, "--after", query.after.as_deref());
    push_cli_arg(&mut args, "--before", query.before.as_deref());
    push_cli_arg(&mut args, "--cursor", query.cursor.as_deref());
    args.push("--limit".to_string());
    args.push(limit.clamp(1, 500).to_string());
    push_cli_arg(&mut args, "--order", query.order.as_deref());
    args
}

fn scoped_asr_backfill_cli(query: &MessageQuery, limit: i64) -> Vec<String> {
    let mut args = vec![
        "gewe-skill".to_string(),
        "--json".to_string(),
        "maintenance".to_string(),
        "asr-backfill".to_string(),
    ];
    push_cli_arg(
        &mut args,
        "--conversation-id",
        query.conversation_id.as_deref(),
    );
    push_cli_arg(&mut args, "--sender-wxid", query.sender_wxid.as_deref());
    push_cli_arg(&mut args, "--after", query.after.as_deref());
    push_cli_arg(&mut args, "--before", query.before.as_deref());
    push_cli_arg(&mut args, "--cursor", query.cursor.as_deref());
    args.push("--limit".to_string());
    args.push(limit.clamp(1, 100).to_string());
    push_cli_arg(&mut args, "--order", query.order.as_deref());
    args.push("--provider".to_string());
    args.push("codex-asr".to_string());
    args.push("--language".to_string());
    args.push("zh".to_string());
    args
}

fn attachment_repair_cli(limit: i64) -> Vec<String> {
    vec![
        "gewe-skill".to_string(),
        "--json".to_string(),
        "sync".to_string(),
        "attachment-repair".to_string(),
        "--backfill-limit".to_string(),
        limit.clamp(20, 500).to_string(),
        "--sync-limit".to_string(),
        limit.clamp(20, 500).to_string(),
    ]
}

fn push_cli_arg(args: &mut Vec<String>, name: &str, value: Option<&str>) {
    if let Some(value) = value.map(str::trim).filter(|value| !value.is_empty()) {
        args.push(name.to_string());
        args.push(value.to_string());
    }
}

fn voice_guidance_summary(voice: Option<&ApiPage<VoiceItem>>) -> Value {
    let Some(voice) = voice else {
        return serde_json::json!({
            "included": false,
            "voice_count": 0,
            "issue_count": 0,
        });
    };
    let mut missing_attachment_count = 0usize;
    let mut asr_pending_count = 0usize;
    let mut asr_failed_count = 0usize;
    let mut transcribed_count = 0usize;

    for item in &voice.items {
        let availability = item.availability.trim().to_ascii_lowercase();
        let transcript_status = item
            .transcript
            .as_ref()
            .map(|record| record.status.trim().to_ascii_lowercase());
        if availability == "missing_attachment" || item.attachment.is_none() {
            missing_attachment_count += 1;
        } else if transcript_status.as_deref() == Some("completed") || availability == "transcribed"
        {
            transcribed_count += 1;
        } else if transcript_status.as_deref() == Some("failed")
            || availability == "asr_failed"
            || availability == "failed"
        {
            asr_failed_count += 1;
        } else {
            asr_pending_count += 1;
        }
    }

    serde_json::json!({
        "included": true,
        "voice_count": voice.items.len(),
        "transcribed_count": transcribed_count,
        "missing_attachment_count": missing_attachment_count,
        "asr_pending_count": asr_pending_count,
        "asr_failed_count": asr_failed_count,
        "issue_count": missing_attachment_count + asr_pending_count + asr_failed_count,
    })
}

fn value_usize_at(value: &Value, path: &[&str]) -> usize {
    let mut current = value;
    for segment in path {
        let Some(next) = current.get(*segment) else {
            return 0;
        };
        current = next;
    }
    current
        .as_u64()
        .and_then(|value| usize::try_from(value).ok())
        .or_else(|| {
            current
                .as_i64()
                .and_then(|value| usize::try_from(value).ok())
        })
        .unwrap_or(0)
}

async fn agent_speaker_block(
    client: &GeweSkillClient,
    included: bool,
    messages: &[NormalizedMessage],
    chatroom_id: Option<&str>,
) -> Result<Value, Box<dyn std::error::Error>> {
    let speaker_wxids = collect_message_speaker_wxids(messages);
    let messages_missing_sender_count = messages
        .iter()
        .filter(|message| {
            message_sender_id(message)
                .map(str::trim)
                .unwrap_or_default()
                .is_empty()
        })
        .count();

    if !included {
        return Ok(serde_json::json!({
            "included": false,
            "by_wxid": {},
            "lookup_errors": [],
            "summary": {
                "message_count": messages.len(),
                "speaker_count": speaker_wxids.len(),
                "messages_missing_sender_count": messages_missing_sender_count,
            }
        }));
    }

    let mut by_wxid = serde_json::Map::new();
    let mut by_conversation = serde_json::Map::new();
    let mut lookup_errors = Vec::new();
    let mut missing_effective_display_count = 0usize;
    let mut identity_refresh_recommended_count = 0usize;

    for scope in collect_message_speaker_scopes(messages, chatroom_id, usize::MAX) {
        let wxid = &scope.wxid;
        let room = scope.chatroom_id.as_deref().or(chatroom_id);
        match client.identity_profile(wxid, room).await {
            Ok(profile) => {
                if profile
                    .effective_display_name
                    .as_deref()
                    .map(str::trim)
                    .unwrap_or_default()
                    .is_empty()
                {
                    missing_effective_display_count += 1;
                }
                if profile.memory_status.refresh_recommended {
                    identity_refresh_recommended_count += 1;
                }
                let value = agent_speaker_profile_value(&profile);
                if let Some(room) = room {
                    let room_profiles = by_conversation
                        .entry(room.to_string())
                        .or_insert_with(|| serde_json::json!({}));
                    room_profiles[wxid] = value.clone();
                }
                by_wxid.entry(profile.entity_id.clone()).or_insert(value);
            }
            Err(error) => {
                lookup_errors.push(serde_json::json!({
                    "wxid": wxid,
                    "error": error.to_string(),
                }));
            }
        }
    }

    let resolved_count = by_wxid.len();
    let lookup_error_count = lookup_errors.len();

    Ok(serde_json::json!({
        "included": true,
        "by_wxid": by_wxid,
        "by_conversation": by_conversation,
        "lookup_errors": lookup_errors,
        "summary": {
            "message_count": messages.len(),
            "speaker_count": speaker_wxids.len(),
            "resolved_count": resolved_count,
            "lookup_error_count": lookup_error_count,
            "messages_missing_sender_count": messages_missing_sender_count,
            "missing_effective_display_count": missing_effective_display_count,
            "identity_refresh_recommended_count": identity_refresh_recommended_count,
            "chatroom_id": chatroom_id,
            "chatroom_scoped": chatroom_id.is_some(),
            "agent_notes": [
                "use speakers.by_wxid[message.sender_wxid].effective_display_name for human-facing names",
                "keep message.sender_wxid as the stable evidence id when explaining who said something",
                "use speakers.by_wxid[message.sender_wxid].memory_status to decide whether bounded identity warm is needed",
                "for chatrooms, display names prefer contact remark, then room-scoped card/display names, then nicknames"
            ]
        }
    }))
}

fn agent_speaker_profile_value(profile: &IdentityProfileResponse) -> Value {
    let contact = profile.contact.as_ref().map(|contact| {
        serde_json::json!({
            "wxid": contact.wxid.clone(),
            "nickname": contact.nickname.clone(),
            "remark": contact.remark.clone(),
            "alias": contact.alias.clone(),
            "last_seen_at": contact.last_seen_at.clone(),
            "updated_at": contact.updated_at.clone(),
        })
    });
    let chatroom_member = profile.chatroom_member.as_ref().map(|member| {
        serde_json::json!({
            "chatroom_id": member.chatroom_id.clone(),
            "member_wxid": member.member_wxid.clone(),
            "display_name": member.display_name.clone(),
            "nickname": member.nickname.clone(),
            "is_current": member.is_current,
            "last_seen_at": member.last_seen_at.clone(),
        })
    });

    serde_json::json!({
        "entity_id": profile.entity_id.clone(),
        "chatroom_id": profile.chatroom_id.clone(),
        "effective_display_name": profile.effective_display_name.clone(),
        "display_name_source": profile.display_name_source.clone(),
        "display_name_resolution": profile.display_name_resolution.clone(),
        "memory_status": profile.memory_status.clone(),
        "contact": contact,
        "chatroom_member": chatroom_member,
        "aliases": profile.aliases.clone(),
    })
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct IdentitySpeakerScope {
    chatroom_id: Option<String>,
    wxid: String,
}

#[derive(Debug, Clone)]
struct IdentityProfileLookup {
    scope: IdentitySpeakerScope,
    profile: Option<IdentityProfileResponse>,
    error: Option<String>,
}

async fn maintenance_identity_health(
    client: &GeweSkillClient,
    query: MessageQuery,
    max_speakers: usize,
    include_profiles: bool,
) -> Result<Value, Box<dyn std::error::Error>> {
    let max_speakers = max_speakers.clamp(1, 500);
    let messages = client.messages(&query).await?;
    let scopes = collect_message_speaker_scopes(
        &messages.items,
        query.conversation_id.as_deref(),
        max_speakers,
    );
    let mut lookups = Vec::with_capacity(scopes.len());
    for scope in scopes {
        match client
            .identity_profile(&scope.wxid, scope.chatroom_id.as_deref())
            .await
        {
            Ok(profile) => lookups.push(IdentityProfileLookup {
                scope,
                profile: Some(profile),
                error: None,
            }),
            Err(error) => lookups.push(IdentityProfileLookup {
                scope,
                profile: None,
                error: Some(error.to_string()),
            }),
        }
    }
    Ok(identity_health_report_from_lookups(
        &query,
        &messages,
        lookups,
        max_speakers,
        include_profiles,
    ))
}

fn collect_message_speaker_scopes(
    messages: &[NormalizedMessage],
    fallback_conversation_id: Option<&str>,
    max_speakers: usize,
) -> Vec<IdentitySpeakerScope> {
    let mut scopes = std::collections::BTreeSet::new();
    for message in messages {
        let Some(wxid) = message_sender_id(message).map(str::trim) else {
            continue;
        };
        if wxid.is_empty() || wxid.ends_with("@chatroom") {
            continue;
        }
        let chatroom_id = message
            .conversation_id
            .as_deref()
            .or(fallback_conversation_id)
            .filter(|conversation_id| conversation_id.ends_with("@chatroom"))
            .map(ToString::to_string);
        scopes.insert(IdentitySpeakerScope {
            chatroom_id,
            wxid: wxid.to_string(),
        });
        if scopes.len() >= max_speakers {
            break;
        }
    }
    scopes.into_iter().collect()
}

fn identity_health_report_from_lookups(
    query: &MessageQuery,
    messages: &ApiPage<NormalizedMessage>,
    lookups: Vec<IdentityProfileLookup>,
    max_speakers: usize,
    include_profiles: bool,
) -> Value {
    let speaker_scope_count = lookups.len();
    let mut issues = Vec::<Value>::new();
    let mut profiles = Vec::<Value>::new();
    let mut lookup_errors = Vec::<Value>::new();
    let mut chatroom_issue_counts = std::collections::BTreeMap::<String, usize>::new();
    let mut direct_issue_wxids = Vec::<String>::new();
    let mut missing_effective_display_count = 0usize;
    let mut refresh_recommended_count = 0usize;
    let mut contact_missing_count = 0usize;
    let mut contact_stale_count = 0usize;
    let mut chatroom_member_missing_count = 0usize;
    let mut chatroom_member_stale_count = 0usize;
    let mut chatroom_member_not_current_count = 0usize;

    for lookup in lookups {
        let scope = lookup.scope;
        if let Some(error) = lookup.error {
            lookup_errors.push(serde_json::json!({
                "wxid": scope.wxid,
                "chatroom_id": scope.chatroom_id,
                "error": error,
            }));
            continue;
        }
        let Some(profile) = lookup.profile else {
            continue;
        };
        let missing_effective_display = profile
            .effective_display_name
            .as_deref()
            .map(str::trim)
            .unwrap_or_default()
            .is_empty()
            || profile.display_name_source == "unresolved";
        if missing_effective_display {
            missing_effective_display_count += 1;
        }
        if profile.memory_status.refresh_recommended {
            refresh_recommended_count += 1;
        }
        if !profile.memory_status.contact.present {
            contact_missing_count += 1;
        }
        if profile.memory_status.contact.stale {
            contact_stale_count += 1;
        }
        if let Some(member_status) = profile.memory_status.chatroom_member.as_ref() {
            if !member_status.present {
                chatroom_member_missing_count += 1;
            }
            if member_status.stale {
                chatroom_member_stale_count += 1;
            }
        }
        let chatroom_member_not_current = profile
            .chatroom_member
            .as_ref()
            .is_some_and(|member| !member.is_current);
        if chatroom_member_not_current {
            chatroom_member_not_current_count += 1;
        }

        let has_issue = missing_effective_display
            || profile.memory_status.refresh_recommended
            || chatroom_member_not_current;
        if has_issue {
            if let Some(chatroom_id) = scope.chatroom_id.as_ref() {
                *chatroom_issue_counts
                    .entry(chatroom_id.clone())
                    .or_default() += 1;
            } else if !direct_issue_wxids.iter().any(|item| item == &scope.wxid) {
                direct_issue_wxids.push(scope.wxid.clone());
            }
            issues.push(serde_json::json!({
                "wxid": scope.wxid,
                "chatroom_id": scope.chatroom_id,
                "effective_display_name": profile.effective_display_name.clone(),
                "display_name_source": profile.display_name_source.clone(),
                "memory_reasons": profile.memory_status.reasons.clone(),
                "refresh_recommended": profile.memory_status.refresh_recommended,
                "missing_effective_display": missing_effective_display,
                "chatroom_member_not_current": chatroom_member_not_current,
            }));
        }
        if include_profiles {
            profiles.push(agent_speaker_profile_value(&profile));
        }
    }

    let mut next_actions = Vec::<Value>::new();
    for (chatroom_id, issue_count) in chatroom_issue_counts.iter().take(5) {
        next_actions.push(serde_json::json!({
            "priority": 20,
            "action": "warm_chatroom_identity",
            "reason": "recent speakers in this chatroom have missing, stale, not-current, or unresolved identity memory",
            "chatroom_id": chatroom_id,
            "issue_count": issue_count,
            "recommended_cli": [
                "gewe-skill",
                "--json",
                "identity",
                "warm",
                "--chatroom-id",
                chatroom_id,
                "--recent-messages",
                "200",
                "--max-contacts",
                "50"
            ],
            "blocks_name_sensitive_analysis": true
        }));
    }
    if !direct_issue_wxids.is_empty() {
        let wxids = direct_issue_wxids
            .iter()
            .take(50)
            .cloned()
            .collect::<Vec<_>>()
            .join(",");
        next_actions.push(serde_json::json!({
            "priority": 30,
            "action": "refresh_contact_identity",
            "reason": "recent direct or unscoped speakers have missing, stale, or unresolved contact identity memory",
            "wxid_count": direct_issue_wxids.len(),
            "recommended_cli": [
                "gewe-skill",
                "--json",
                "identity",
                "refresh",
                "--wxids",
                wxids
            ],
            "blocks_name_sensitive_analysis": true
        }));
    }
    if !lookup_errors.is_empty() {
        next_actions.push(serde_json::json!({
            "priority": 40,
            "action": "retry_identity_health",
            "reason": "some local identity profile lookups failed",
            "recommended_cli": [
                "gewe-skill",
                "--json",
                "maintenance",
                "identity-health"
            ],
            "blocks_name_sensitive_analysis": false
        }));
    }
    if next_actions.is_empty() {
        next_actions.push(serde_json::json!({
            "priority": 100,
            "action": "ready_identity_memory",
            "reason": "recent speaker identity memory is present enough for name-sensitive analysis in this bounded window",
            "recommended_cli": [
                "gewe-skill",
                "--json",
                "query",
                "messages"
            ],
            "blocks_name_sensitive_analysis": false
        }));
    }

    let blocking_action_count = next_actions
        .iter()
        .filter(|action| {
            action
                .get("blocks_name_sensitive_analysis")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        })
        .count();
    let ready_for_name_sensitive_analysis = blocking_action_count == 0 && lookup_errors.is_empty();
    let overall_health = if blocking_action_count > 0 {
        "needs_identity_warm"
    } else if !lookup_errors.is_empty() {
        "partial"
    } else {
        "healthy"
    };

    serde_json::json!({
        "ok": true,
        "query_mode": "maintenance_identity_health",
        "overall_health": overall_health,
        "ready_for_name_sensitive_analysis": ready_for_name_sensitive_analysis,
        "summary": {
            "message_count": messages.items.len(),
            "has_more": messages.next_cursor.is_some(),
            "next_cursor": messages.next_cursor,
            "speaker_scope_count": speaker_scope_count,
            "max_speakers": max_speakers,
            "issue_count": issues.len(),
            "lookup_error_count": lookup_errors.len(),
            "missing_effective_display_count": missing_effective_display_count,
            "refresh_recommended_count": refresh_recommended_count,
            "contact_missing_count": contact_missing_count,
            "contact_stale_count": contact_stale_count,
            "chatroom_member_missing_count": chatroom_member_missing_count,
            "chatroom_member_stale_count": chatroom_member_stale_count,
            "chatroom_member_not_current_count": chatroom_member_not_current_count,
            "blocking_action_count": blocking_action_count,
        },
        "message_query": query,
        "issues": issues,
        "lookup_errors": lookup_errors,
        "profiles": profiles,
        "next_actions": next_actions,
        "agent_notes": [
            "identity-health only reads local messages and local identity profiles; it does not poll the full contact list",
            "for chatroom-scoped issues, prefer the recommended bounded identity warm command instead of full identity refresh",
            "ready_for_name_sensitive_analysis means recent speaker names are sufficiently explainable in this bounded window",
            "identity issues do not block message reading, but they do block confident name-sensitive conclusions"
        ]
    })
}

fn collect_message_speaker_wxids(messages: &[NormalizedMessage]) -> Vec<String> {
    let mut wxids = std::collections::BTreeSet::new();
    for message in messages {
        if let Some(wxid) = message_sender_id(message) {
            let wxid = wxid.trim();
            if !wxid.is_empty() {
                wxids.insert(wxid.to_string());
            }
        }
    }
    wxids.into_iter().collect()
}

fn agent_attachment_block(
    included: bool,
    messages: &[NormalizedMessage],
    attachments: Option<&[AttachmentRecord]>,
) -> Value {
    if !included {
        return serde_json::json!({
            "included": false,
            "items": [],
            "by_message_key": {},
            "summary": {
                "message_count": messages.len(),
                "attachment_count": 0
            }
        });
    }

    let attachments = attachments.unwrap_or_default();
    let mut by_message = std::collections::BTreeMap::<String, Vec<&AttachmentRecord>>::new();
    let mut by_kind = std::collections::BTreeMap::<String, usize>::new();
    for attachment in attachments {
        by_message
            .entry(attachment.message_key.clone())
            .or_default()
            .push(attachment);
        *by_kind
            .entry(attachment_kind_value(&attachment.kind).to_string())
            .or_default() += 1;
    }

    let mut by_message_json = serde_json::Map::new();
    for (message_key, items) in &by_message {
        let mut kinds = std::collections::BTreeSet::<String>::new();
        let mut sha256s = Vec::<String>::new();
        for item in items {
            kinds.insert(attachment_kind_value(&item.kind).to_string());
            if let Some(sha256) = item.sha256.as_deref() {
                if !sha256.is_empty() {
                    sha256s.push(sha256.to_string());
                }
            }
        }
        sha256s.sort();
        sha256s.dedup();
        by_message_json.insert(
            message_key.clone(),
            serde_json::json!({
                "count": items.len(),
                "kinds": kinds.into_iter().collect::<Vec<_>>(),
                "sha256s": sha256s,
            }),
        );
    }

    let attachment_expected_message_keys = messages
        .iter()
        .filter(|message| message_kind_expects_attachment(&message.kind))
        .map(|message| message.message_key.clone())
        .collect::<Vec<_>>();
    let attachment_expected_missing_message_keys = attachment_expected_message_keys
        .iter()
        .filter(|message_key| !by_message.contains_key(*message_key))
        .take(20)
        .cloned()
        .collect::<Vec<_>>();

    serde_json::json!({
        "included": true,
        "items": attachments,
        "by_message_key": by_message_json,
        "summary": {
            "message_count": messages.len(),
            "attachment_count": attachments.len(),
            "messages_with_attachments": by_message.len(),
            "attachment_expected_message_count": attachment_expected_message_keys.len(),
            "attachment_expected_missing_count": attachment_expected_message_keys
                .iter()
                .filter(|message_key| !by_message.contains_key(*message_key))
                .count(),
            "attachment_expected_missing_message_keys": attachment_expected_missing_message_keys,
            "by_kind": by_kind,
            "agent_notes": [
                "attachments are looked up exactly by message_key for the returned message window",
                "attachment_expected_missing_count means media-like messages in this window currently have no stored attachment record",
                "voice transcript availability is reported separately under voice.items"
            ]
        }
    })
}

fn attachment_kind_value(kind: &AttachmentKind) -> &'static str {
    match kind {
        AttachmentKind::Image => "image",
        AttachmentKind::Voice => "voice",
        AttachmentKind::Video => "video",
        AttachmentKind::Emoji => "emoji",
        AttachmentKind::File => "file",
    }
}

fn message_kind_expects_attachment(kind: &NormalizedKind) -> bool {
    matches!(
        kind,
        NormalizedKind::Image
            | NormalizedKind::Voice
            | NormalizedKind::Video
            | NormalizedKind::Emoji
            | NormalizedKind::File
    )
}

#[derive(Debug, Clone)]
pub(crate) struct QueryResolution {
    input: Option<String>,
    pub(crate) id: Option<String>,
    selected: Option<IdentityMatch>,
    candidates: Vec<IdentityMatch>,
    source: &'static str,
}

impl QueryResolution {
    fn exact(id: Option<String>) -> Self {
        Self {
            input: id.clone(),
            id,
            selected: None,
            candidates: Vec::new(),
            source: "exact",
        }
    }

    fn missing(input: Option<String>, candidates: Vec<IdentityMatch>) -> Self {
        Self {
            input,
            id: None,
            selected: None,
            candidates,
            source: "unresolved",
        }
    }

    fn from_identity(
        input: Option<String>,
        id: Option<String>,
        selected: Option<IdentityMatch>,
        candidates: Vec<IdentityMatch>,
    ) -> Self {
        Self {
            input,
            id,
            selected,
            candidates,
            source: "identity",
        }
    }

    pub(crate) fn to_json(&self) -> Value {
        serde_json::json!({
            "input": self.input.clone(),
            "id": self.id.clone(),
            "source": self.source,
            "selected": self.selected.clone(),
            "candidates": self.candidates.clone(),
        })
    }

    fn summary_json(&self) -> Value {
        let selected = self.selected.as_ref();
        serde_json::json!({
            "input": self.input.clone(),
            "id": self.id.clone(),
            "source": self.source,
            "resolved": self.id.is_some(),
            "candidate_count": self.candidates.len(),
            "selected_entity_type": selected.map(|item| item.entity_type.clone()),
            "selected_display_name": selected.and_then(|item| item.display_name.clone()),
            "selected_alias": selected.and_then(|item| item.alias.clone()),
            "selected_score": selected.map(|item| item.score),
            "selected_is_current": selected.map(|item| item.is_current),
        })
    }
}

fn agent_query_resolution_summary(
    conversation: &QueryResolution,
    sender: &QueryResolution,
    query: &MessageQuery,
    messages: &ApiPage<NormalizedMessage>,
) -> Value {
    let conversation_kind = query.conversation_id.as_deref().map(|conversation_id| {
        if conversation_id.ends_with("@chatroom") {
            "chatroom"
        } else {
            "direct"
        }
    });
    serde_json::json!({
        "conversation": conversation.summary_json(),
        "sender": sender.summary_json(),
        "scope": {
            "conversation_id": query.conversation_id.clone(),
            "conversation_kind": conversation_kind,
            "sender_wxid": query.sender_wxid.clone(),
            "q": query.q.clone(),
            "kind": query.kind.clone(),
            "direction": query.direction.clone(),
            "after": query.after.clone(),
            "before": query.before.clone(),
            "cursor": query.cursor.clone(),
            "limit": query.limit,
            "order": query.order.clone(),
        },
        "result_window": {
            "returned_message_count": messages.items.len(),
            "has_more": messages.next_cursor.is_some(),
            "next_cursor": messages.next_cursor.clone(),
        },
        "agent_notes": [
            "Use conversation.id and sender.id as stable evidence in answers; display names can change over time.",
            "If source=identity, selected_display_name is the human-readable match that was chosen for the stable id.",
            "If resolved=false and execution still happened, the query was intentionally allowed to run unresolved."
        ]
    })
}

pub(crate) async fn resolve_conversation_for_query(
    client: &GeweSkillClient,
    exact: Option<String>,
    input: Option<String>,
    limit: u32,
) -> Result<QueryResolution, Box<dyn std::error::Error>> {
    if let Some(id) = exact.filter(|v| !v.trim().is_empty()) {
        return Ok(QueryResolution::exact(Some(id)));
    }
    let Some(input) = input.filter(|v| !v.trim().is_empty()) else {
        return Ok(QueryResolution::missing(None, Vec::new()));
    };
    if looks_like_stable_wechat_id(&input) {
        return Ok(QueryResolution::exact(Some(input)));
    }
    let response = client.resolve_identity(&input, Some(limit)).await?;
    let candidates = gewe_skill_core::identity::merge_identity_matches(response.items);
    let selected = candidates
        .iter()
        .find(|item| item.entity_type == "chatroom")
        .or_else(|| candidates.iter().find(|item| item.entity_type == "contact"))
        .or_else(|| {
            candidates
                .iter()
                .find(|item| item.entity_type == "chatroom_member")
        })
        .cloned();
    let id = selected
        .as_ref()
        .and_then(conversation_id_from_identity_match);
    Ok(QueryResolution::from_identity(
        Some(input),
        id,
        selected,
        candidates,
    ))
}

fn alias_matches(input: &str, candidate: &IdentityMatch) -> bool {
    let normalize = |s: &str| s.split_whitespace().collect::<String>().to_lowercase();
    let input = normalize(input);
    candidate
        .matched_aliases
        .iter()
        .chain(candidate.alias.iter())
        .chain(candidate.display_name.iter())
        .any(|alias| normalize(alias) == input)
}

fn select_conversation_candidate(
    input: &str,
    candidates: &[IdentityMatch],
    private_ids: &[String],
    dm: bool,
) -> Option<IdentityMatch> {
    if !dm {
        if let Some(room) = candidates
            .iter()
            .find(|item| item.entity_type == "chatroom" && alias_matches(input, item))
        {
            return Some(room.clone());
        }
    }
    if let Some(contact) = candidates
        .iter()
        .find(|item| item.entity_type == "contact" && private_ids.contains(&item.entity_id))
    {
        return Some(contact.clone());
    }
    if dm {
        return candidates
            .iter()
            .find(|item| item.entity_type != "chatroom" && private_ids.contains(&item.entity_id))
            .cloned();
    }
    candidates
        .iter()
        .find(|item| item.entity_type == "chatroom")
        .or_else(|| candidates.iter().find(|item| item.entity_type == "contact"))
        .or_else(|| {
            candidates
                .iter()
                .find(|item| item.entity_type == "chatroom_member")
        })
        .cloned()
}

async fn resolve_conversation_for_query_mode(
    client: &GeweSkillClient,
    exact: Option<String>,
    input: Option<String>,
    limit: u32,
    dm: bool,
) -> Result<QueryResolution, Box<dyn std::error::Error>> {
    let exact = exact.filter(|v| !v.trim().is_empty());
    let input = input.filter(|v| !v.trim().is_empty());
    let stable = exact.or_else(|| {
        input
            .as_ref()
            .filter(|v| looks_like_stable_wechat_id(v))
            .cloned()
    });
    if let Some(id) = stable {
        if dm
            && (id.ends_with("@chatroom")
                || client
                    .messages(&MessageQuery {
                        conversation_id: Some(id.clone()),
                        dm: Some(true),
                        limit: Some(1),
                        ..MessageQuery::default()
                    })
                    .await?
                    .items
                    .is_empty())
        {
            return Ok(QueryResolution::missing(Some(id), Vec::new()));
        }
        return Ok(QueryResolution::exact(Some(id)));
    }
    let Some(input) = input else {
        return Ok(QueryResolution::missing(None, Vec::new()));
    };
    let (mut candidates, private_ids) =
        conversation_candidates(client, &input, limit, true, dm).await?;
    let selected = select_conversation_candidate(&input, &candidates, &private_ids, dm);
    let id = selected.as_ref().and_then(|item| {
        if dm || private_ids.contains(&item.entity_id) {
            Some(item.entity_id.clone())
        } else {
            conversation_id_from_identity_match(item)
        }
    });
    candidates.truncate(usize::try_from(limit.clamp(1, 200)).unwrap_or(200));
    if id.is_none() {
        return Ok(QueryResolution::missing(Some(input), candidates));
    }
    Ok(QueryResolution::from_identity(
        Some(input),
        id,
        selected,
        candidates,
    ))
}

/// Merged identity candidates for human wording, plus the candidate ids that already have a private chat.
/// Probing is opt-in per entity type because each probe is one message query.
pub(crate) async fn conversation_candidates(
    client: &GeweSkillClient,
    input: &str,
    limit: u32,
    probe_contacts: bool,
    probe_members: bool,
) -> Result<(Vec<IdentityMatch>, Vec<String>), Box<dyn std::error::Error>> {
    let response = client.resolve_identity(input, Some(limit.max(200))).await?;
    let candidates = gewe_skill_core::identity::merge_identity_matches(response.items);
    let mut private_ids = Vec::new();
    // Check the actual conversation rather than a recent global conversation list.
    for candidate in candidates.iter().filter(|item| {
        probe_contacts && item.entity_type == "contact"
            || probe_members && item.entity_type == "chatroom_member"
    }) {
        let page = client
            .messages(&MessageQuery {
                conversation_id: Some(candidate.entity_id.clone()),
                dm: Some(true),
                limit: Some(1),
                ..MessageQuery::default()
            })
            .await?;
        if !page.items.is_empty() {
            private_ids.push(candidate.entity_id.clone());
        }
    }
    Ok((candidates, private_ids))
}

async fn resolve_sender_for_query(
    client: &GeweSkillClient,
    exact: Option<String>,
    input: Option<String>,
    conversation_id: Option<&str>,
    limit: u32,
) -> Result<QueryResolution, Box<dyn std::error::Error>> {
    if exact
        .as_deref()
        .is_some_and(|value| !value.trim().is_empty())
    {
        return Ok(QueryResolution::exact(exact));
    }
    let Some(input) = input.filter(|value| !value.trim().is_empty()) else {
        return Ok(QueryResolution::missing(None, Vec::new()));
    };
    if looks_like_stable_wechat_id(&input) {
        return Ok(QueryResolution::exact(Some(input)));
    }

    let response = client.resolve_identity(&input, Some(limit.max(20))).await?;
    let selected = response
        .items
        .iter()
        .find(|item| {
            item.entity_type != "chatroom"
                && (item.chatroom_id.as_deref() == conversation_id
                    || conversation_id
                        .is_some_and(|room| item.chatroom_ids.iter().any(|id| id == room)))
        })
        .or_else(|| {
            response
                .items
                .iter()
                .find(|item| item.entity_type == "contact")
        })
        .or_else(|| {
            response
                .items
                .iter()
                .find(|item| item.entity_type == "chatroom_member")
        })
        .cloned();
    let id = selected.as_ref().map(|item| item.entity_id.clone());
    Ok(QueryResolution::from_identity(
        Some(input),
        id,
        selected,
        response.items,
    ))
}

fn conversation_id_from_identity_match(item: &IdentityMatch) -> Option<String> {
    match item.entity_type.as_str() {
        "chatroom" | "contact" => Some(item.entity_id.clone()),
        "chatroom_member" => item.chatroom_id.clone(),
        _ => None,
    }
}

pub(crate) fn looks_like_stable_wechat_id(value: &str) -> bool {
    let value = value.trim();
    value.ends_with("@chatroom")
        || value.starts_with("wxid_")
        || value.starts_with("gh_")
        || value.starts_with("openim_")
}

fn voice_query(filters: VoiceFilterArgs, missing_only: Option<bool>) -> VoiceQuery {
    VoiceQuery {
        conversation_id: filters.conversation_id,
        sender_wxid: filters.sender_wxid,
        after: filters.after,
        before: filters.before,
        cursor: filters.cursor,
        limit: Some(filters.limit),
        order: Some(filters.order.query_value()),
        missing_only,
    }
}

async fn doctor(cli: &Cli, client: &GeweSkillClient) -> Result<Value, Box<dyn std::error::Error>> {
    let health = client.healthz().await;
    let read_probe = if cli.read_token.is_some() {
        match client.conversations(Some(1)).await {
            Ok(page) => serde_json::json!({ "ok": true, "sample_count": page.items.len() }),
            Err(error) => serde_json::json!({ "ok": false, "error": error.to_string() }),
        }
    } else {
        serde_json::json!({ "ok": false, "error": "missing_read_token" })
    };
    Ok(serde_json::json!({
        "ok": health.is_ok(),
        "cli": {
            "name": "gewe-skill",
            "version": env!("CARGO_PKG_VERSION"),
            "primary_surface": "agent_json"
        },
        "memory": {
            "base_url": cli.base_url.as_str(),
            "health": match health {
                Ok(value) => serde_json::json!({ "ok": true, "response": value }),
                Err(error) => serde_json::json!({ "ok": false, "error": error.to_string() }),
            },
            "read_probe": read_probe
        },
        "auth": {
            "read_token_available": cli.read_token.is_some(),
            "write_token_available": cli.write_token.is_some(),
            "read_token_source": auth_source("GEWE_SKILL_READ_TOKEN", cli.read_token.as_deref()),
            "write_token_source": auth_source("GEWE_SKILL_WRITE_TOKEN", cli.write_token.as_deref())
        }
    }))
}

fn auth_source(env_name: &str, value: Option<&str>) -> &'static str {
    if value.is_none() {
        "missing"
    } else if std::env::var_os(env_name).is_some() {
        "env"
    } else {
        "flag"
    }
}

async fn raw_get(
    base_url: &str,
    read_token: Option<&str>,
    path: &str,
    query_pairs: &[String],
) -> Result<Value, Box<dyn std::error::Error>> {
    let mut url = Url::parse(base_url)?.join(path.trim_start_matches('/'))?;
    {
        let mut pairs = url.query_pairs_mut();
        for pair in query_pairs {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            pairs.append_pair(key, value);
        }
    }
    let mut request = edge_http().get(url);
    if let Some(token) = read_token {
        request = request.bearer_auth(token);
    }
    let response = request.send().await?;
    let status = response.status();
    let body = response.text().await?;
    let parsed = serde_json::from_str::<Value>(&body).unwrap_or_else(|_| Value::String(body));
    Ok(serde_json::json!({
        "ok": status.is_success(),
        "status": status.as_u16(),
        "body": parsed
    }))
}

fn build_client(cli: &Cli) -> Result<GeweSkillClient, Box<dyn std::error::Error>> {
    let mut client = GeweSkillClient::new(&cli.base_url)?;
    if let Some(token) = &cli.read_token {
        client = client.with_read_token(token.clone());
    }
    if let Some(token) = &cli.write_token {
        client = client.with_write_token(token.clone());
    }
    Ok(client)
}

fn normalize_file(
    path: PathBuf,
    received_at: Option<String>,
) -> Result<gewe_skill_types::IngestEventRequest, Box<dyn std::error::Error>> {
    let text = fs::read_to_string(path)?;
    let json: Value = serde_json::from_str(&text)?;
    let received_at = received_at.unwrap_or_else(|| "1970-01-01T00:00:00.000Z".to_string());
    Ok(normalize_callback(&json, received_at)?.into_ingest_request())
}

/// Walk every appmsg row once, page by page, and add up the kind changes.
async fn reclassify_appmsg(
    client: &GeweSkillClient,
    dry_run: bool,
) -> Result<Value, Box<dyn std::error::Error>> {
    const PAGE: u32 = 2000;
    let mut after_id = 0;
    let (mut scanned, mut changed, mut concurrent) = (0_u64, 0_u64, 0_u64);
    let mut transitions = std::collections::BTreeMap::<String, u64>::new();
    let mut samples = Vec::new();
    loop {
        let page = client.reclassify_appmsg(dry_run, after_id, PAGE).await?;
        let page_scanned = page["scanned"].as_u64().unwrap_or(0);
        scanned += page_scanned;
        changed += page["changed"].as_u64().unwrap_or(0);
        concurrent += page["concurrent_updates"].as_u64().unwrap_or(0);
        if let Some(map) = page["changes"].as_object() {
            for (transition, count) in map {
                *transitions.entry(transition.clone()).or_default() += count.as_u64().unwrap_or(0);
            }
        }
        for sample in page["samples"].as_array().into_iter().flatten() {
            if samples.len() < 20 {
                samples.push(sample.clone());
            }
        }
        let next = page["next_after_id"].as_i64().unwrap_or(after_id);
        if page_scanned < u64::from(PAGE) || next <= after_id {
            break;
        }
        after_id = next;
    }
    Ok(serde_json::json!({
        "ok": true, "dry_run": dry_run, "scanned": scanned, "changed": changed,
        "concurrent_updates": concurrent, "changes": transitions, "samples": samples
    }))
}

/// Exact ids for messages inside the edge's 30-day window: memory lists rows whose id is not
/// known to be exact, the edge reads the digits from the stored callback, memory keeps only ids
/// that round to what it already has.
async fn backfill_exact_msg_ids(
    client: &GeweSkillClient,
    edge_url: &str,
    admin_token: &str,
    days: i64,
    dry_run: bool,
) -> Result<Value, Box<dyn std::error::Error>> {
    const PAGE: u32 = 500;
    const EDGE_BATCH: usize = 100;
    let since = (chrono::Utc::now() - chrono::Duration::days(days.clamp(1, 365)))
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let http = edge_http();
    let ids_url = format!("{}/admin/message-ids", edge_url.trim_end_matches('/'));
    let mut after_id = 0;
    let (mut scanned, mut candidates, mut found, mut missing) = (0_u64, 0_u64, 0_u64, 0_u64);
    let mut counts = std::collections::BTreeMap::<String, u64>::new();
    loop {
        let page = client
            .exact_msg_id_candidates(&since, after_id, PAGE)
            .await?;
        let page_scanned = page["scanned"].as_u64().unwrap_or(0);
        scanned += page_scanned;
        let keys = page["items"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|item| item["message_key"].as_str().map(str::to_string))
            .collect::<Vec<_>>();
        candidates += keys.len() as u64;
        for chunk in keys.chunks(EDGE_BATCH) {
            let answer: Value = http
                .post(&ids_url)
                .bearer_auth(admin_token)
                .json(&serde_json::json!({ "message_keys": chunk }))
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;
            missing += answer["missing"].as_array().map_or(0, Vec::len) as u64;
            let items = answer["items"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|item| item["new_msg_id"].is_string())
                .cloned()
                .collect::<Vec<_>>();
            found += items.len() as u64;
            if items.is_empty() {
                continue;
            }
            let applied = client.apply_exact_msg_ids(dry_run, &items).await?;
            if let Some(map) = applied["counts"].as_object() {
                for (outcome, count) in map {
                    *counts.entry(outcome.clone()).or_default() += count.as_u64().unwrap_or(0);
                }
            }
        }
        let next = page["next_after_id"].as_i64().unwrap_or(after_id);
        if page_scanned < u64::from(PAGE) || next <= after_id {
            break;
        }
        after_id = next;
    }
    Ok(serde_json::json!({
        "ok": true, "dry_run": dry_run, "since": since, "scanned": scanned,
        "inexact_candidates": candidates, "found_on_edge": found, "missing_on_edge": missing,
        "outcomes": counts
    }))
}

/// HTTP client for edge and raw memory requests. Every request is bounded: an edge or proxy
/// connection that goes silent (seen 2026-12-04 through the local proxy) used to hang a sync
/// forever, because `reqwest::Client::new()` has no timeouts at all.
fn edge_http() -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(20))
        // Idle time between reads; large attachments keep streaming, a stalled one fails.
        .read_timeout(Duration::from_secs(60))
        .timeout(Duration::from_secs(600))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

/// Run one sync page, or with `max_pages > 1` keep paging until the edge is caught up.
/// A single page returns its own result unchanged, so plain `sync edge` stays byte-compatible.
async fn drain_pages<F, Fut>(
    limit: u32,
    max_pages: u32,
    progress_key: &str,
    mut page: F,
) -> Result<Value, Box<dyn std::error::Error>>
where
    F: FnMut(u32) -> Fut,
    Fut: std::future::Future<Output = Result<Value, Box<dyn std::error::Error>>>,
{
    if max_pages <= 1 {
        return page(1).await;
    }
    let mut pages = Vec::new();
    let mut stopped = "max_pages";
    for number in 1..=max_pages {
        let result = page(number).await?;
        let scanned = result["scanned"].as_u64().unwrap_or(0);
        let failed = result["failed_count"].as_u64().unwrap_or(0);
        let stalled = pages
            .last()
            .is_some_and(|previous: &Value| previous[progress_key] == result[progress_key]);
        pages.push(result);
        if failed > 0 {
            // Stop at the first failure so the cursor never runs far past it.
            stopped = "page_failed";
            break;
        }
        if scanned == 0 || scanned < u64::from(limit) {
            stopped = "caught_up";
            break;
        }
        if stalled {
            stopped = "no_progress";
            break;
        }
    }
    Ok(merge_drain_pages(&pages, max_pages, stopped))
}

/// One summary with every single-page field: counters are summed, lists concatenated, the
/// starting `after_*` values come from the first page and everything else from the last.
fn merge_drain_pages(pages: &[Value], max_pages: u32, stopped: &str) -> Value {
    let mut merged = pages
        .last()
        .cloned()
        .unwrap_or_else(|| serde_json::json!({}));
    let first = pages.first().cloned().unwrap_or_default();
    if let (Some(merged), Some(first)) = (merged.as_object_mut(), first.as_object()) {
        for (key, value) in first {
            if key.starts_with("after_") || key == "completed_after" {
                merged.insert(key.clone(), value.clone());
            }
        }
        for key in [
            "scanned",
            "written",
            "failed_count",
            "skipped_existing",
            "missing_on_edge",
            "failed",
        ] {
            let values: Vec<&Value> = pages.iter().filter_map(|page| page.get(key)).collect();
            let Some(sample) = values.first() else {
                continue;
            };
            let combined = if sample.is_array() {
                Value::Array(
                    values
                        .iter()
                        .filter_map(|v| v.as_array())
                        .flatten()
                        .cloned()
                        .collect(),
                )
            } else {
                serde_json::json!(values.iter().filter_map(|v| v.as_u64()).sum::<u64>())
            };
            merged.insert(key.to_string(), combined);
        }
        merged.insert(
            "ok".to_string(),
            Value::Bool(pages.iter().all(|page| page["ok"] == true)),
        );
        merged.insert("drain".to_string(), Value::Bool(true));
        merged.insert("pages".to_string(), serde_json::json!(pages.len()));
        merged.insert("max_pages".to_string(), serde_json::json!(max_pages));
        merged.insert("caught_up".to_string(), Value::Bool(stopped == "caught_up"));
        merged.insert("stopped_reason".to_string(), serde_json::json!(stopped));
        merged.insert(
            "page_summaries".to_string(),
            pages
                .iter()
                .map(|page| {
                    serde_json::json!({
                        "scanned": page["scanned"],
                        "written": page["written"],
                        "failed_count": page["failed_count"],
                    })
                })
                .collect(),
        );
    }
    merged
}

async fn sync_edge(
    client: &GeweSkillClient,
    edge_url: &str,
    admin_token: &str,
    after_raw_event_id: Option<i64>,
    limit: u32,
    cursor_file: PathBuf,
) -> Result<Value, Box<dyn std::error::Error>> {
    let after_raw_event_id =
        after_raw_event_id.unwrap_or_else(|| read_cursor(&cursor_file).unwrap_or(0));
    let edge_url = edge_url.trim_end_matches('/');
    let export_url =
        format!("{edge_url}/admin/export?after_raw_event_id={after_raw_event_id}&limit={limit}");
    let export: EdgeExportResponse = edge_http()
        .get(export_url)
        .bearer_auth(admin_token)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;

    let mut written = 0usize;
    let mut failed = Vec::new();
    let mut last_raw_event_id = after_raw_event_id;
    for event in &export.events {
        last_raw_event_id = event.raw_event_id;
        let Some(body) = &event.body else {
            failed.push(serde_json::json!({
                "raw_event_id": event.raw_event_id,
                "error": "missing_body"
            }));
            continue;
        };
        match client
            .write_raw_event(&RawCallbackRequest {
                received_at: event.received_at.clone(),
                body: body.clone(),
                lossless_ids: event.lossless_ids,
            })
            .await
        {
            Ok(_) => written += 1,
            Err(error) => failed.push(serde_json::json!({
                "raw_event_id": event.raw_event_id,
                "error": error.to_string()
            })),
        }
    }

    write_cursor(&cursor_file, export.next_after_raw_event_id)?;

    Ok(serde_json::json!({
        "ok": true,
        "scanned": export.events.len(),
        "written": written,
        "failed": failed,
        "failed_count": failed.len(),
        "after_raw_event_id": after_raw_event_id,
        "last_raw_event_id": last_raw_event_id,
        "next_after_raw_event_id": export.next_after_raw_event_id
    }))
}

async fn sync_chatroom_events(
    client: &GeweSkillClient,
    edge_url: &str,
    admin_token: &str,
    chatroom_id: Option<String>,
    after_snapshot_id: Option<i64>,
    after_member_event_id: Option<i64>,
    after_system_event_id: Option<i64>,
    limit: u32,
    snapshot_cursor_file: PathBuf,
    member_cursor_file: PathBuf,
    system_cursor_file: PathBuf,
) -> Result<Value, Box<dyn std::error::Error>> {
    let after_snapshot_id =
        after_snapshot_id.unwrap_or_else(|| read_cursor(&snapshot_cursor_file).unwrap_or(0));
    let after_member_event_id =
        after_member_event_id.unwrap_or_else(|| read_cursor(&member_cursor_file).unwrap_or(0));
    let after_system_event_id =
        after_system_event_id.unwrap_or_else(|| read_cursor(&system_cursor_file).unwrap_or(0));
    let edge_url = edge_url.trim_end_matches('/');
    let http = edge_http();

    let mut snapshot_url = reqwest::Url::parse(&format!("{edge_url}/admin/chatroom-snapshots"))?;
    snapshot_url
        .query_pairs_mut()
        .append_pair("limit", &limit.to_string())
        .append_pair("after_id", &after_snapshot_id.to_string());
    if let Some(chatroom_id) = chatroom_id.as_deref() {
        snapshot_url
            .query_pairs_mut()
            .append_pair("chatroom_id", chatroom_id);
    }
    let snapshot_response: EdgeChatroomSnapshotResponse = http
        .get(snapshot_url)
        .bearer_auth(admin_token)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;

    let mut member_url = reqwest::Url::parse(&format!("{edge_url}/admin/chatroom-events"))?;
    member_url
        .query_pairs_mut()
        .append_pair("limit", &limit.to_string())
        .append_pair("after_id", &after_member_event_id.to_string());
    if let Some(chatroom_id) = chatroom_id.as_deref() {
        member_url
            .query_pairs_mut()
            .append_pair("chatroom_id", chatroom_id);
    }
    let member_response: EdgeChatroomMemberEventResponse = http
        .get(member_url)
        .bearer_auth(admin_token)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;

    let mut system_url = reqwest::Url::parse(&format!("{edge_url}/admin/chatroom-system-events"))?;
    system_url
        .query_pairs_mut()
        .append_pair("limit", &limit.to_string())
        .append_pair("after_id", &after_system_event_id.to_string());
    if let Some(chatroom_id) = chatroom_id.as_deref() {
        system_url
            .query_pairs_mut()
            .append_pair("chatroom_id", chatroom_id);
    }
    let system_response: EdgeChatroomSystemEventResponse = http
        .get(system_url)
        .bearer_auth(admin_token)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;

    let mut failed = Vec::new();
    let mut snapshots = Vec::new();
    let snapshot_next_from_response = snapshot_response.next_after_snapshot_id;
    let snapshot_rows = snapshot_response.snapshots;
    let snapshot_rows_scanned = snapshot_rows.len();
    let mut max_snapshot_id = after_snapshot_id;
    for snapshot in snapshot_rows {
        max_snapshot_id = max_snapshot_id.max(snapshot.id);
        match serde_json::from_str::<Vec<gewe_skill_types::ChatroomMember>>(&snapshot.members_json)
        {
            Ok(members) => snapshots.push(gewe_skill_types::ChatroomSnapshot {
                chatroom_id: snapshot.chatroom_id,
                chatroom_name: snapshot.chatroom_name,
                chatroom_version: snapshot.chatroom_version,
                member_count: snapshot.member_count,
                members,
                member_hash: snapshot.member_hash,
                received_at: snapshot.received_at,
            }),
            Err(error) => failed.push(serde_json::json!({
                "kind": "snapshot",
                "edge_snapshot_id": snapshot.id,
                "chatroom_id": snapshot.chatroom_id,
                "error": error.to_string()
            })),
        }
    }

    let mut member_events = Vec::new();
    for event in member_response.events {
        match parse_chatroom_event_type(&event.event_type) {
            Ok(event_type) => member_events.push(gewe_skill_types::ChatroomMemberEvent {
                event_type,
                chatroom_id: event.chatroom_id,
                member_wxid: event.member_wxid,
                previous_chatroom_name: event.previous_chatroom_name,
                current_chatroom_name: event.current_chatroom_name,
                previous_member_count: event.previous_member_count,
                current_member_count: event.current_member_count,
                received_at: event.received_at,
                details: edge_event_details(
                    event.details_json.as_deref(),
                    event.id,
                    &[
                        ("previous_snapshot_id", event.previous_snapshot_id),
                        ("current_snapshot_id", event.current_snapshot_id),
                    ],
                ),
            }),
            Err(error) => failed.push(serde_json::json!({
                "kind": "member_event",
                "edge_event_id": event.id,
                "event_type": event.event_type,
                "error": error.to_string()
            })),
        }
    }

    let mut system_events = Vec::new();
    for event in system_response.events {
        match parse_chatroom_event_type(&event.event_type) {
            Ok(event_type) => system_events.push(gewe_skill_types::ChatroomSystemEvent {
                event_type,
                chatroom_id: event.chatroom_id,
                actor_wxid: event.actor_wxid,
                actor_name: event.actor_name,
                target_wxid: event.target_wxid,
                target_name: event.target_name,
                target_wxids: parse_edge_string_vec(event.target_wxids_json.as_deref()),
                target_names: parse_edge_string_vec(event.target_names_json.as_deref()),
                previous_value: event.previous_value,
                current_value: event.current_value,
                template_text: event.template_text,
                content_text: event.content_text,
                received_at: event.received_at,
                details: edge_event_details(
                    event.details_json.as_deref(),
                    event.id,
                    &[
                        ("raw_event_id", event.raw_event_id),
                        ("message_id", event.message_id),
                    ],
                ),
            }),
            Err(error) => failed.push(serde_json::json!({
                "kind": "system_event",
                "edge_event_id": event.id,
                "event_type": event.event_type,
                "error": error.to_string()
            })),
        }
    }

    let snapshot_count = snapshots.len();
    let member_event_count = member_events.len();
    let system_event_count = system_events.len();
    let write_response = client
        .write_chatroom_events(&gewe_skill_types::ChatroomEventWriteRequest {
            snapshots,
            member_events,
            system_events,
        })
        .await?;

    let next_after_snapshot_id = snapshot_next_from_response.unwrap_or(max_snapshot_id);
    let next_after_member_event_id = member_response
        .next_after_event_id
        .unwrap_or(after_member_event_id);
    let next_after_system_event_id = system_response
        .next_after_event_id
        .unwrap_or(after_system_event_id);
    if failed.is_empty() {
        write_cursor(&snapshot_cursor_file, next_after_snapshot_id)?;
        write_cursor(&member_cursor_file, next_after_member_event_id)?;
        write_cursor(&system_cursor_file, next_after_system_event_id)?;
    }

    Ok(serde_json::json!({
        "ok": failed.is_empty(),
        "snapshots_scanned": snapshot_rows_scanned,
        "member_events_scanned": member_event_count + failed.iter().filter(|item| item.get("kind").and_then(Value::as_str) == Some("member_event")).count(),
        "system_events_scanned": system_event_count + failed.iter().filter(|item| item.get("kind").and_then(Value::as_str) == Some("system_event")).count(),
        "snapshots_written": snapshot_count,
        "member_events_written": member_event_count,
        "system_events_written": system_event_count,
        "failed_count": failed.len(),
        "failed": failed,
        "after_snapshot_id": after_snapshot_id,
        "after_member_event_id": after_member_event_id,
        "after_system_event_id": after_system_event_id,
        "next_after_snapshot_id": next_after_snapshot_id,
        "next_after_member_event_id": next_after_member_event_id,
        "next_after_system_event_id": next_after_system_event_id,
        "write_response": write_response
    }))
}

fn parse_chatroom_event_type(
    event_type: &str,
) -> Result<gewe_skill_types::ChatroomEventType, serde_json::Error> {
    serde_json::from_value(Value::String(event_type.to_string()))
}

fn edge_event_details(
    details_json: Option<&str>,
    edge_event_id: i64,
    ids: &[(&str, Option<i64>)],
) -> Value {
    let details = parse_edge_json_value(details_json);
    let mut object = match details {
        Value::Object(object) => object,
        Value::Null => serde_json::Map::new(),
        other => {
            let mut object = serde_json::Map::new();
            object.insert("edge_original_details".to_string(), other);
            object
        }
    };
    object.insert(
        "edge_event_id".to_string(),
        serde_json::json!(edge_event_id),
    );
    for (key, value) in ids {
        if let Some(value) = value {
            object.insert((*key).to_string(), serde_json::json!(value));
        }
    }
    Value::Object(object)
}

fn parse_edge_json_value(raw: Option<&str>) -> Value {
    raw.and_then(|value| serde_json::from_str(value).ok())
        .unwrap_or(Value::Null)
}

fn parse_edge_string_vec(raw: Option<&str>) -> Vec<String> {
    match parse_edge_json_value(raw) {
        Value::Array(values) => values
            .into_iter()
            .filter_map(|value| value.as_str().map(ToString::to_string))
            .collect(),
        Value::String(value) if !value.is_empty() => vec![value],
        _ => Vec::new(),
    }
}

fn read_cursor(path: &PathBuf) -> Option<i64> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

fn write_cursor(path: &PathBuf, value: i64) -> Result<(), std::io::Error> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, format!("{value}\n"))
}

async fn sync_edge_attachments(
    client: &GeweSkillClient,
    edge_url: &str,
    admin_token: &str,
    after_job_id: Option<i64>,
    limit: u32,
    cursor_file: PathBuf,
    attachment_dir: PathBuf,
) -> Result<Value, Box<dyn std::error::Error>> {
    let configured_cursor_overlap = attachment_cursor_overlap();
    let cursor_overlap = configured_cursor_overlap.min(i64::from(limit) / 2);
    let after_job_id = after_job_id
        .unwrap_or_else(|| (read_cursor(&cursor_file).unwrap_or(0) - cursor_overlap).max(0));
    let edge_url = edge_url.trim_end_matches('/');
    let manifest_url =
        format!("{edge_url}/admin/attachments?after_job_id={after_job_id}&limit={limit}");
    let http = edge_http();
    let manifest: EdgeAttachmentResponse = http
        .get(manifest_url)
        .bearer_auth(admin_token)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;

    let stored_cursor = read_cursor(&cursor_file).unwrap_or(0);
    let batch = sync_attachment_batch(
        client,
        &http,
        edge_url,
        admin_token,
        &manifest.attachments,
        &attachment_dir,
    )
    .await;
    let last_job_id = manifest
        .attachments
        .last()
        .map_or(after_job_id, |item| item.job_id);
    let item_results: Vec<(i64, bool)> = batch
        .iter()
        .map(|item| (item.job_id, item.outcome.keeps_cursor_moving()))
        .collect();
    // The overlap re-reads jobs below the stored cursor; a failure there must not drag the cursor backwards.
    let cursor_written =
        attachment_sync_cursor_after_batch(after_job_id, manifest.next_after_job_id, &item_results)
            .max(stored_cursor);
    write_cursor(&cursor_file, cursor_written)?;
    let cursor_blocked_by_failed_job_id = item_results
        .iter()
        .find_map(|(job_id, ok)| (!ok).then_some(*job_id));

    let summary = attachment_batch_summary(&batch);
    Ok(serde_json::json!({
        "ok": true,
        "scanned": manifest.attachments.len(),
        "written": summary.written,
        "skipped_existing": summary.skipped,
        "missing_on_edge": summary.missing,
        "failed": summary.failed,
        "failed_count": summary.failed.len(),
        "after_job_id": after_job_id,
        "last_job_id": last_job_id,
        "next_after_job_id": manifest.next_after_job_id,
        "cursor_written": cursor_written,
        "cursor_blocked_by_failed_job_id": cursor_blocked_by_failed_job_id,
        "cursor_overlap": cursor_overlap,
        "configured_cursor_overlap": configured_cursor_overlap
    }))
}

async fn sync_edge_attachments_by_completed(
    client: &GeweSkillClient,
    edge_url: &str,
    admin_token: &str,
    completed_after: Option<String>,
    limit: u32,
    cursor_file: PathBuf,
    attachment_dir: PathBuf,
) -> Result<Value, Box<dyn std::error::Error>> {
    let after = match completed_after {
        Some(at) => (at, 0),
        None => read_completed_cursor(&cursor_file).unwrap_or_else(|| {
            let start = chrono::Utc::now() - chrono::Duration::days(7);
            (
                start.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                0,
            )
        }),
    };
    let edge_url = edge_url.trim_end_matches('/');
    let http = edge_http();
    let manifest: EdgeAttachmentResponse = http
        .get(format!("{edge_url}/admin/attachments"))
        .query(&[
            ("completed_after", after.0.clone()),
            ("after_job_id", after.1.to_string()),
            ("limit", limit.to_string()),
        ])
        .bearer_auth(admin_token)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;

    let batch = sync_attachment_batch(
        client,
        &http,
        edge_url,
        admin_token,
        &manifest.attachments,
        &attachment_dir,
    )
    .await;
    let next = manifest
        .next_completed_after
        .clone()
        .map(|at| (at, manifest.next_after_job_id));
    let cursor_written = completed_cursor_after_batch(&after, next, &batch);
    write_completed_cursor(&cursor_file, &cursor_written)?;
    let summary = attachment_batch_summary(&batch);

    Ok(serde_json::json!({
        "ok": true,
        "mode": "completed_at",
        "scanned": manifest.attachments.len(),
        "written": summary.written,
        "skipped_existing": summary.skipped,
        "missing_on_edge": summary.missing,
        "failed": summary.failed,
        "failed_count": summary.failed.len(),
        "completed_after": after.0,
        "after_job_id": after.1,
        "cursor_written": format_completed_cursor(&cursor_written)
    }))
}

#[derive(Debug, PartialEq)]
enum AttachmentSyncOutcome {
    Written,
    SkippedExisting,
    MissingOnEdge,
    Failed(String),
}

impl AttachmentSyncOutcome {
    /// Only a retryable failure holds the cursor; an attachment the edge no longer has never comes back.
    fn keeps_cursor_moving(&self) -> bool {
        !matches!(self, Self::Failed(_))
    }
}

struct AttachmentBatchItem {
    job_id: i64,
    completed_at: Option<String>,
    outcome: AttachmentSyncOutcome,
}

struct AttachmentBatchSummary {
    written: usize,
    skipped: usize,
    missing: usize,
    failed: Vec<Value>,
}

async fn sync_attachment_batch(
    client: &GeweSkillClient,
    http: &reqwest::Client,
    edge_url: &str,
    admin_token: &str,
    items: &[EdgeAttachment],
    attachment_dir: &Path,
) -> Vec<AttachmentBatchItem> {
    // Skip jobs memory already holds, so re-reading a window does not download every file again.
    let job_keys: Vec<String> = items
        .iter()
        .filter_map(|item| item.job_key.clone())
        .collect();
    let existing: HashSet<i64> = if job_keys.is_empty() {
        HashSet::new()
    } else {
        client
            .attachments_by_job_keys(&job_keys)
            .await
            .map(|page| {
                page.items
                    .iter()
                    .filter_map(|record| record.edge_job_id)
                    .collect()
            })
            .unwrap_or_default()
    };
    let mut results = Vec::with_capacity(items.len());
    for item in items {
        let outcome = if existing.contains(&item.job_id) {
            AttachmentSyncOutcome::SkippedExisting
        } else {
            match sync_one_attachment(client, http, edge_url, admin_token, item, attachment_dir)
                .await
            {
                Ok(outcome) => outcome,
                Err(error) => AttachmentSyncOutcome::Failed(error.to_string()),
            }
        };
        results.push(AttachmentBatchItem {
            job_id: item.job_id,
            completed_at: item.completed_at.clone(),
            outcome,
        });
    }
    results
}

fn attachment_batch_summary(batch: &[AttachmentBatchItem]) -> AttachmentBatchSummary {
    let mut summary = AttachmentBatchSummary {
        written: 0,
        skipped: 0,
        missing: 0,
        failed: Vec::new(),
    };
    for item in batch {
        match &item.outcome {
            AttachmentSyncOutcome::Written => summary.written += 1,
            AttachmentSyncOutcome::SkippedExisting => summary.skipped += 1,
            AttachmentSyncOutcome::MissingOnEdge => summary.missing += 1,
            AttachmentSyncOutcome::Failed(error) => summary
                .failed
                .push(serde_json::json!({ "job_id": item.job_id, "error": error })),
        }
    }
    summary
}

fn completed_cursor_after_batch(
    after: &(String, i64),
    manifest_next: Option<(String, i64)>,
    batch: &[AttachmentBatchItem],
) -> (String, i64) {
    let mut cursor = after.clone();
    for item in batch {
        if !item.outcome.keeps_cursor_moving() {
            return cursor;
        }
        if let Some(at) = &item.completed_at {
            cursor = (at.clone(), item.job_id);
        }
    }
    manifest_next.unwrap_or(cursor)
}

fn format_completed_cursor(cursor: &(String, i64)) -> String {
    format!("{}|{}", cursor.0, cursor.1)
}

fn parse_completed_cursor(text: &str) -> Option<(String, i64)> {
    let (at, id) = text.trim().rsplit_once('|')?;
    if at.is_empty() {
        return None;
    }
    Some((at.to_string(), id.parse().ok()?))
}

fn read_completed_cursor(path: &PathBuf) -> Option<(String, i64)> {
    parse_completed_cursor(&fs::read_to_string(path).ok()?)
}

fn write_completed_cursor(path: &PathBuf, cursor: &(String, i64)) -> Result<(), std::io::Error> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, format!("{}\n", format_completed_cursor(cursor)))
}

fn attachment_sync_cursor_after_batch(
    after_job_id: i64,
    manifest_next_after_job_id: i64,
    item_results: &[(i64, bool)],
) -> i64 {
    let mut cursor = after_job_id;
    for (job_id, ok) in item_results {
        if !ok {
            return cursor;
        }
        cursor = *job_id;
    }
    manifest_next_after_job_id
}

fn attachment_cursor_overlap() -> i64 {
    std::env::var("GEWE_SKILL_ATTACHMENT_CURSOR_OVERLAP")
        .ok()
        .and_then(|value| value.parse::<i64>().ok())
        .unwrap_or(500)
        .clamp(0, 5000)
}

fn normalize_asset_type_filter(value: &str) -> Option<String> {
    let value = value.trim().to_ascii_lowercase();
    if value.is_empty() || value == "all" || value == "*" {
        None
    } else {
        Some(value)
    }
}

fn normalize_asset_type_filter_opt(value: Option<String>) -> Option<String> {
    value.and_then(|value| normalize_asset_type_filter(&value))
}

fn asset_type_label(value: &Option<String>) -> String {
    value.clone().unwrap_or_else(|| "all".to_string())
}

async fn edge_download_jobs(
    edge_url: &str,
    admin_token: &str,
    status: Option<String>,
    asset_type: Option<String>,
    after_job_id: Option<i64>,
    limit: u32,
) -> Result<Value, Box<dyn std::error::Error>> {
    let http = edge_http();
    edge_admin_get_json(
        &http,
        edge_url,
        admin_token,
        "/admin/download-jobs",
        vec![
            ("limit", Some(limit.to_string())),
            ("after_job_id", after_job_id.map(|value| value.to_string())),
            ("status", status),
            ("asset_type", asset_type),
        ],
    )
    .await
}

async fn backfill_edge_download_jobs(
    edge_url: &str,
    admin_token: &str,
    asset_type: Option<String>,
    schema_version: Option<String>,
    include_existing: bool,
    limit: u32,
) -> Result<Value, Box<dyn std::error::Error>> {
    let http = edge_http();
    edge_admin_post_json(
        &http,
        edge_url,
        admin_token,
        "/admin/backfill-download-jobs",
        vec![
            ("limit", Some(limit.to_string())),
            ("asset_type", asset_type),
            ("schema_version", schema_version),
            (
                "include_existing",
                include_existing.then(|| "true".to_string()),
            ),
        ],
    )
    .await
}

async fn requeue_edge_download_jobs(
    edge_url: &str,
    admin_token: &str,
) -> Result<Value, Box<dyn std::error::Error>> {
    let http = edge_http();
    edge_admin_post_json(
        &http,
        edge_url,
        admin_token,
        "/admin/requeue-downloads",
        vec![],
    )
    .await
}

async fn retry_edge_download_jobs(
    edge_url: &str,
    admin_token: &str,
    status: String,
    asset_type: Option<String>,
    limit: u32,
) -> Result<Value, Box<dyn std::error::Error>> {
    let http = edge_http();
    edge_admin_post_json(
        &http,
        edge_url,
        admin_token,
        "/admin/retry-downloads",
        vec![
            ("limit", Some(limit.to_string())),
            ("status", Some(status)),
            ("asset_type", asset_type),
        ],
    )
    .await
}

async fn repair_edge_attachment_queue(
    client: &GeweSkillClient,
    edge_url: &str,
    admin_token: &str,
    asset_type: Option<String>,
    schema_version: Option<String>,
    include_existing: bool,
    backfill_limit: u32,
    sync_limit: u32,
    settle_ms: u64,
    cursor_file: PathBuf,
    attachment_dir: PathBuf,
) -> Result<Value, Box<dyn std::error::Error>> {
    let http = edge_http();
    let before = edge_admin_get_json(&http, edge_url, admin_token, "/admin/stats", vec![]).await?;
    let queue_limit = backfill_limit.max(sync_limit).max(100);
    let before_queue = edge_download_jobs(
        edge_url,
        admin_token,
        None,
        asset_type.clone(),
        None,
        queue_limit,
    )
    .await?;
    let before_completed_job_keys = attachment_maintenance::completed_job_keys(&before_queue);
    let before_memory_attachments = client
        .attachments_by_job_keys(&before_completed_job_keys)
        .await?;
    let before_memory_attachments = serde_json::to_value(before_memory_attachments)?;
    let before_queue_health =
        attachment_maintenance::queue_health_with_memory(&before_queue, &before_memory_attachments);
    let backfill = backfill_edge_download_jobs(
        edge_url,
        admin_token,
        asset_type.clone(),
        schema_version.clone(),
        include_existing,
        backfill_limit,
    )
    .await?;
    let requeue = requeue_edge_download_jobs(edge_url, admin_token).await?;

    if settle_ms > 0 {
        tokio::time::sleep(Duration::from_millis(settle_ms)).await;
    }

    let sync_after_job_id = read_cursor(&cursor_file);
    let sync = sync_edge_attachments(
        client,
        edge_url,
        admin_token,
        sync_after_job_id,
        sync_limit,
        cursor_file,
        attachment_dir,
    )
    .await?;
    let after = edge_admin_get_json(&http, edge_url, admin_token, "/admin/stats", vec![]).await?;
    let after_queue = edge_download_jobs(
        edge_url,
        admin_token,
        None,
        asset_type.clone(),
        None,
        queue_limit,
    )
    .await?;
    let after_completed_job_keys = attachment_maintenance::completed_job_keys(&after_queue);
    let after_memory_attachments = client
        .attachments_by_job_keys(&after_completed_job_keys)
        .await?;
    let after_memory_attachments = serde_json::to_value(after_memory_attachments)?;
    let after_queue_health =
        attachment_maintenance::queue_health_with_memory(&after_queue, &after_memory_attachments);

    Ok(serde_json::json!({
        "ok": true,
        "query_mode": "sync_attachment_queue_repair",
        "asset_type": asset_type_label(&asset_type),
        "schema_version": schema_version,
        "include_existing": include_existing,
        "settle_ms": settle_ms,
        "before": before,
        "before_queue_health": before_queue_health,
        "backfill": backfill,
        "requeue": requeue,
        "sync_after_job_id": sync_after_job_id,
        "sync": sync,
        "after": after,
        "after_queue_health": after_queue_health,
        "agent_hints": [
            "attachment-repair backfills missing edge jobs, requeues ready jobs, then pulls completed files into memory",
            "asset_type=all covers image, voice, video, emoji, and file jobs",
            "attachment-repair sync starts from the current attachment cursor so fresh completed jobs are not hidden behind the overlap window",
            "after_queue_health is the authoritative repair outcome summary for Agent follow-up decisions",
            "if backfill queued jobs but sync wrote zero files, run attachment-repair again after the edge queue finishes processing",
            "use sync attachment-queue to inspect failed, unavailable, pending, retry_scheduled, and completed jobs before retrying terminal failures"
        ]
    }))
}

async fn edge_admin_get_json(
    http: &reqwest::Client,
    edge_url: &str,
    admin_token: &str,
    path: &str,
    params: Vec<(&str, Option<String>)>,
) -> Result<Value, Box<dyn std::error::Error>> {
    let url = edge_admin_url(edge_url, path, params)?;
    Ok(http
        .get(url)
        .bearer_auth(admin_token)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?)
}

async fn edge_admin_post_json(
    http: &reqwest::Client,
    edge_url: &str,
    admin_token: &str,
    path: &str,
    params: Vec<(&str, Option<String>)>,
) -> Result<Value, Box<dyn std::error::Error>> {
    let url = edge_admin_url(edge_url, path, params)?;
    Ok(http
        .post(url)
        .bearer_auth(admin_token)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?)
}

fn edge_admin_url(
    edge_url: &str,
    path: &str,
    params: Vec<(&str, Option<String>)>,
) -> Result<String, Box<dyn std::error::Error>> {
    let mut url = Url::parse(&format!(
        "{}/{}",
        edge_url.trim_end_matches('/'),
        path.trim_start_matches('/')
    ))?;
    {
        let mut query = url.query_pairs_mut();
        for (key, value) in params {
            if let Some(value) = value.map(|item| item.trim().to_string()) {
                if !value.is_empty() {
                    query.append_pair(key, &value);
                }
            }
        }
    }
    Ok(url.to_string())
}

async fn sync_one_attachment(
    client: &GeweSkillClient,
    http: &reqwest::Client,
    edge_url: &str,
    admin_token: &str,
    item: &EdgeAttachment,
    attachment_dir: &Path,
) -> Result<AttachmentSyncOutcome, Box<dyn std::error::Error>> {
    let download_url = format!("{edge_url}{}", item.download_path);
    let response = http
        .get(download_url)
        .bearer_auth(admin_token)
        .send()
        .await?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(AttachmentSyncOutcome::MissingOnEdge);
    }
    let response = response.error_for_status()?;
    let bytes = response.bytes().await?;
    let sha256 = hex::encode(Sha256::digest(&bytes));
    let object_key = format!("sha256/{}/{}", &sha256[..2], sha256);
    let path = attachment_dir.join(&object_key);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    if !path.exists() {
        fs::write(&path, &bytes)?;
    }

    let kind = parse_attachment_kind(&item.asset_type);
    let message_key = item.message_key.clone().unwrap_or_else(|| {
        item.job_key
            .clone()
            .unwrap_or_else(|| format!("edge-job:{}", item.job_id))
    });
    let raw_event_dedupe_key = item
        .raw_event_dedupe_key
        .clone()
        .unwrap_or_else(|| message_key.clone());
    let record = AttachmentRecord {
        id: None,
        edge_job_id: Some(item.job_id),
        job_key: item.job_key.clone(),
        message_key,
        raw_event_dedupe_key,
        appid: item.appid.clone(),
        account_wxid: item.account_wxid.clone(),
        kind,
        variant: item.variant.clone(),
        source_url: Some(format!("{edge_url}{}", item.download_path)),
        object_key: Some(object_key),
        sha256: Some(sha256),
        size_bytes: Some(item.size_bytes.unwrap_or(bytes.len() as i64)),
        mime_type: Some(gewe_skill_core::mime::corrected_mime(
            &bytes,
            item.mime_type.as_deref(),
        )),
        created_at: item
            .completed_at
            .clone()
            .or_else(|| item.created_at.clone())
            .unwrap_or_else(|| "1970-01-01T00:00:00.000Z".to_string()),
    };
    client.write_attachment(&record).await?;
    Ok(AttachmentSyncOutcome::Written)
}

fn parse_attachment_kind(value: &str) -> AttachmentKind {
    match value {
        "image" => AttachmentKind::Image,
        "voice" => AttachmentKind::Voice,
        "video" => AttachmentKind::Video,
        "emoji" => AttachmentKind::Emoji,
        "file" => AttachmentKind::File,
        _ => AttachmentKind::File,
    }
}

fn print_json(value: impl serde::Serialize) -> Result<(), serde_json::Error> {
    println!("{}", serde_json::to_string_pretty(&value)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolution_candidate(entity_type: &str, id: &str, name: &str) -> IdentityMatch {
        IdentityMatch {
            entity_type: entity_type.to_string(),
            entity_id: id.to_string(),
            chatroom_id: None,
            display_name: Some(name.to_string()),
            alias: Some(name.to_string()),
            source: Some("test".to_string()),
            is_current: true,
            score: 1.0,
            last_seen_at: None,
            sources: Vec::new(),
            chatroom_ids: Vec::new(),
            matched_aliases: Vec::new(),
        }
    }

    #[test]
    fn person_name_with_multiple_groups_selects_the_existing_private_conversation() {
        let candidates = vec![
            resolution_candidate("chatroom", "test_group_a@chatroom", "甲群"),
            resolution_candidate("chatroom", "test_group_b@chatroom", "乙群"),
            resolution_candidate("contact", "wxid_test_friend", "测试好友"),
        ];
        let selected = select_conversation_candidate(
            "测试好友",
            &candidates,
            &["wxid_test_friend".to_string()],
            false,
        )
        .unwrap();
        assert_eq!(selected.entity_id, "wxid_test_friend");
    }

    #[test]
    fn exact_group_name_still_selects_the_group_even_when_a_friend_has_the_same_name() {
        let candidates = vec![
            resolution_candidate("contact", "wxid_test_friend", "测试群"),
            resolution_candidate("chatroom", "test_group@chatroom", "测试群"),
        ];
        assert_eq!(
            select_conversation_candidate(
                "测试群",
                &candidates,
                &["wxid_test_friend".to_string()],
                false
            )
            .unwrap()
            .entity_type,
            "chatroom"
        );
    }

    #[test]
    fn dm_without_a_private_conversation_stays_unresolved() {
        let candidates = vec![
            resolution_candidate("contact", "wxid_test_friend", "测试好友"),
            resolution_candidate("chatroom", "test_group@chatroom", "测试好友所在群"),
        ];
        assert!(select_conversation_candidate("测试好友", &candidates, &[], true).is_none());
    }

    fn test_identity_memory_status(
        refresh_recommended: bool,
    ) -> gewe_skill_types::IdentityMemoryStatus {
        let reasons = if refresh_recommended {
            vec!["contact_stale".to_string()]
        } else {
            Vec::new()
        };
        gewe_skill_types::IdentityMemoryStatus {
            refresh_recommended,
            reasons,
            stale_after_days: 1,
            contact: gewe_skill_types::IdentityMemoryRecordStatus {
                present: true,
                stale: refresh_recommended,
                refresh_recommended,
                stale_after_days: 1,
                age_days: Some(if refresh_recommended { 2 } else { 0 }),
                last_seen_at: Some("2026-05-26T00:00:00Z".to_string()),
                updated_at: Some("2026-05-26T00:00:00Z".to_string()),
            },
            chatroom_member: Some(gewe_skill_types::IdentityMemoryRecordStatus {
                present: true,
                stale: false,
                refresh_recommended: false,
                stale_after_days: 1,
                age_days: Some(0),
                last_seen_at: Some("2026-05-27T00:00:00Z".to_string()),
                updated_at: None,
            }),
        }
    }

    fn test_identity_profile(
        wxid: &str,
        chatroom_id: Option<&str>,
        refresh_recommended: bool,
    ) -> IdentityProfileResponse {
        IdentityProfileResponse {
            entity_id: wxid.to_string(),
            chatroom_id: chatroom_id.map(ToString::to_string),
            effective_display_name: Some("测试成员".to_string()),
            display_name_source: "chatroom_display_name".to_string(),
            display_name_resolution: gewe_skill_types::IdentityDisplayNameResolution {
                selected_source: "chatroom_display_name".to_string(),
                selected_value: Some("测试成员".to_string()),
                candidates: vec![gewe_skill_types::IdentityDisplayNameCandidate {
                    source: "chatroom_display_name".to_string(),
                    value: Some("测试成员".to_string()),
                    selected: true,
                }],
            },
            memory_status: test_identity_memory_status(refresh_recommended),
            contact: Some(gewe_skill_types::IdentityContactProfile {
                wxid: wxid.to_string(),
                nickname: Some("测试昵称".to_string()),
                remark: None,
                alias: None,
                raw: None,
                last_seen_at: Some("2026-05-26T00:00:00Z".to_string()),
                updated_at: Some("2026-05-26T00:00:00Z".to_string()),
            }),
            chatroom_member: chatroom_id.map(|chatroom_id| {
                gewe_skill_types::IdentityChatroomMemberProfile {
                    chatroom_id: chatroom_id.to_string(),
                    member_wxid: wxid.to_string(),
                    display_name: Some("测试成员".to_string()),
                    nickname: Some("测试昵称".to_string()),
                    is_current: true,
                    raw: None,
                    last_seen_at: Some("2026-05-27T00:00:00Z".to_string()),
                }
            }),
            aliases: Vec::new(),
        }
    }

    #[test]
    fn attachment_cursor_stops_before_first_failed_item() {
        let cursor = attachment_sync_cursor_after_batch(
            100,
            250,
            &[(120, true), (140, true), (160, false), (180, true)],
        );
        assert_eq!(cursor, 140);
    }

    #[test]
    fn attachment_cursor_uses_manifest_cursor_when_batch_succeeds() {
        let cursor =
            attachment_sync_cursor_after_batch(100, 250, &[(120, true), (140, true), (160, true)]);
        assert_eq!(cursor, 250);
    }

    #[test]
    fn attachment_cursor_does_not_advance_when_first_item_fails() {
        let cursor = attachment_sync_cursor_after_batch(100, 250, &[(120, false), (140, true)]);
        assert_eq!(cursor, 100);
    }

    #[test]
    fn attachment_id_cursor_never_moves_below_stored_cursor() {
        // Stored cursor 140, overlap re-read starts at 115, and the very first item fails.
        let cursor =
            attachment_sync_cursor_after_batch(115, 250, &[(120, false), (160, true)]).max(140);
        assert_eq!(cursor, 140);
    }

    fn batch_item(job_id: i64, at: &str, outcome: AttachmentSyncOutcome) -> AttachmentBatchItem {
        AttachmentBatchItem {
            job_id,
            completed_at: Some(at.to_string()),
            outcome,
        }
    }

    #[test]
    fn completed_cursor_passes_attachments_missing_on_edge() {
        let after = ("2026-10-23T00:00:00.000Z".to_string(), 0);
        let batch = [
            batch_item(
                9,
                "2026-10-23T01:00:00.000Z",
                AttachmentSyncOutcome::MissingOnEdge,
            ),
            batch_item(
                5,
                "2026-10-23T02:00:00.000Z",
                AttachmentSyncOutcome::SkippedExisting,
            ),
        ];
        let next = ("2026-10-23T02:00:00.000Z".to_string(), 5);
        assert_eq!(
            completed_cursor_after_batch(&after, Some(next.clone()), &batch),
            next
        );
    }

    #[test]
    fn completed_cursor_stops_before_retryable_failure() {
        let after = ("2026-10-23T00:00:00.000Z".to_string(), 0);
        let batch = [
            batch_item(
                9,
                "2026-10-23T01:00:00.000Z",
                AttachmentSyncOutcome::Written,
            ),
            batch_item(
                5,
                "2026-10-23T02:00:00.000Z",
                AttachmentSyncOutcome::Failed("502".into()),
            ),
            batch_item(
                7,
                "2026-10-23T03:00:00.000Z",
                AttachmentSyncOutcome::Written,
            ),
        ];
        let next = Some(("2026-10-23T03:00:00.000Z".to_string(), 7));
        assert_eq!(
            completed_cursor_after_batch(&after, next, &batch),
            ("2026-10-23T01:00:00.000Z".to_string(), 9)
        );
    }

    #[test]
    fn completed_cursor_round_trips_through_text() {
        let cursor = ("2026-10-24T05:12:00.000Z".to_string(), 134_781);
        assert_eq!(
            parse_completed_cursor(&format_completed_cursor(&cursor)),
            Some(cursor)
        );
        assert_eq!(parse_completed_cursor("not-a-cursor"), None);
        assert_eq!(parse_completed_cursor("|12"), None);
    }

    #[test]
    fn asset_type_filter_treats_all_as_unfiltered() {
        assert_eq!(normalize_asset_type_filter("all"), None);
        assert_eq!(normalize_asset_type_filter("*"), None);
        assert_eq!(
            normalize_asset_type_filter(" Voice "),
            Some("voice".to_string())
        );
        assert_eq!(asset_type_label(&None), "all");
    }

    #[test]
    fn edge_admin_url_builds_filtered_queue_url() {
        let url = edge_admin_url(
            "https://example.com/",
            "/admin/download-jobs",
            vec![
                ("limit", Some("20".to_string())),
                ("status", Some("failed".to_string())),
                ("asset_type", Some("voice".to_string())),
                ("schema_version", None),
            ],
        )
        .unwrap();

        assert_eq!(
            url,
            "https://example.com/admin/download-jobs?limit=20&status=failed&asset_type=voice"
        );
    }

    #[test]
    fn agent_attachment_block_reports_exact_window_summary() {
        let messages = vec![
            test_message("m1", gewe_skill_types::NormalizedKind::Image),
            test_message("m2", gewe_skill_types::NormalizedKind::Voice),
            test_message("m3", gewe_skill_types::NormalizedKind::Text),
        ];
        let attachments = vec![AttachmentRecord {
            id: Some(1),
            edge_job_id: Some(10),
            job_key: Some("job:m1:image".to_string()),
            message_key: "m1".to_string(),
            raw_event_dedupe_key: "raw:m1".to_string(),
            appid: "app".to_string(),
            account_wxid: None,
            kind: AttachmentKind::Image,
            variant: None,
            source_url: None,
            object_key: Some("attachments/image.bin".to_string()),
            sha256: Some("sha".to_string()),
            size_bytes: Some(3),
            mime_type: Some("image/jpeg".to_string()),
            created_at: "2026-05-26T00:00:00Z".to_string(),
        }];

        let block = agent_attachment_block(true, &messages, Some(&attachments));

        assert_eq!(block["included"], true);
        assert_eq!(block["summary"]["attachment_count"], 1);
        assert_eq!(block["summary"]["messages_with_attachments"], 1);
        assert_eq!(block["summary"]["attachment_expected_message_count"], 2);
        assert_eq!(block["summary"]["attachment_expected_missing_count"], 1);
        assert_eq!(
            block["summary"]["attachment_expected_missing_message_keys"][0],
            "m2"
        );
        assert_eq!(block["by_message_key"]["m1"]["kinds"][0], "image");
    }

    #[test]
    fn collect_message_speaker_wxids_deduplicates_and_ignores_empty_values() {
        let mut first = test_message("m1", gewe_skill_types::NormalizedKind::Text);
        first.sender_wxid = Some(" wxid_b ".to_string());
        let mut second = test_message("m2", gewe_skill_types::NormalizedKind::Text);
        second.sender_wxid = Some("wxid_a".to_string());
        let mut duplicate = test_message("m3", gewe_skill_types::NormalizedKind::Text);
        duplicate.sender_wxid = Some("wxid_b".to_string());
        let mut missing = test_message("m4", gewe_skill_types::NormalizedKind::Text);
        missing.sender_wxid = Some(" ".to_string());

        let wxids = collect_message_speaker_wxids(&[first, second, duplicate, missing]);

        assert_eq!(wxids, vec!["wxid_a".to_string(), "wxid_b".to_string()]);
    }

    #[test]
    fn collect_message_speaker_scopes_preserves_chatroom_scope() {
        let mut first = test_message("m1", gewe_skill_types::NormalizedKind::Text);
        first.sender_wxid = Some("wxid_a".to_string());
        first.conversation_id = Some("room_a@chatroom".to_string());
        let mut second = test_message("m2", gewe_skill_types::NormalizedKind::Text);
        second.sender_wxid = Some("wxid_a".to_string());
        second.conversation_id = Some("room_b@chatroom".to_string());
        let mut duplicate = test_message("m3", gewe_skill_types::NormalizedKind::Text);
        duplicate.sender_wxid = Some("wxid_a".to_string());
        duplicate.conversation_id = Some("room_a@chatroom".to_string());

        let scopes = collect_message_speaker_scopes(&[first, second, duplicate], None, 10);

        assert_eq!(scopes.len(), 2);
        assert!(scopes.iter().any(|scope| {
            scope.wxid == "wxid_a" && scope.chatroom_id.as_deref() == Some("room_a@chatroom")
        }));
        assert!(scopes.iter().any(|scope| {
            scope.wxid == "wxid_a" && scope.chatroom_id.as_deref() == Some("room_b@chatroom")
        }));
    }

    #[test]
    fn identity_health_recommends_bounded_chatroom_warm_for_stale_speakers() {
        let mut message = test_message("m1", gewe_skill_types::NormalizedKind::Text);
        message.sender_wxid = Some("wxid_a".to_string());
        message.conversation_id = Some("room@chatroom".to_string());
        let messages = ApiPage {
            items: vec![message],
            next_cursor: None,
            pagination: None,
        };
        let query = MessageQuery {
            conversation_id: Some("room@chatroom".to_string()),
            limit: Some(50),
            order: Some("desc".to_string()),
            ..MessageQuery::default()
        };
        let report = identity_health_report_from_lookups(
            &query,
            &messages,
            vec![IdentityProfileLookup {
                scope: IdentitySpeakerScope {
                    chatroom_id: Some("room@chatroom".to_string()),
                    wxid: "wxid_a".to_string(),
                },
                profile: Some(test_identity_profile("wxid_a", Some("room@chatroom"), true)),
                error: None,
            }],
            100,
            false,
        );

        assert_eq!(report["overall_health"], "needs_identity_warm");
        assert_eq!(report["ready_for_name_sensitive_analysis"], false);
        assert_eq!(report["summary"]["refresh_recommended_count"], 1);
        assert_eq!(
            report["next_actions"][0]["action"],
            "warm_chatroom_identity"
        );
        assert_eq!(
            report["next_actions"][0]["recommended_cli"][4],
            "--chatroom-id"
        );
        assert_eq!(
            report["next_actions"][0]["recommended_cli"][5],
            "room@chatroom"
        );
    }

    #[test]
    fn speaker_display_source_prefers_contact_remark_before_group_card() {
        let profile = IdentityProfileResponse {
            entity_id: "wxid_left".to_string(),
            chatroom_id: Some("room@chatroom".to_string()),
            effective_display_name: Some("左备注".to_string()),
            display_name_source: "contact_remark".to_string(),
            display_name_resolution: gewe_skill_types::IdentityDisplayNameResolution {
                selected_source: "contact_remark".to_string(),
                selected_value: Some("左备注".to_string()),
                candidates: vec![
                    gewe_skill_types::IdentityDisplayNameCandidate {
                        source: "contact_remark".to_string(),
                        value: Some("左备注".to_string()),
                        selected: true,
                    },
                    gewe_skill_types::IdentityDisplayNameCandidate {
                        source: "chatroom_display_name".to_string(),
                        value: Some("左（今天你喝水了吗）".to_string()),
                        selected: false,
                    },
                ],
            },
            memory_status: test_identity_memory_status(false),
            contact: Some(gewe_skill_types::IdentityContactProfile {
                wxid: "wxid_left".to_string(),
                nickname: Some("左".to_string()),
                remark: Some("左备注".to_string()),
                alias: None,
                raw: Some(serde_json::json!({"phoneNumList": ["secret"]})),
                last_seen_at: None,
                updated_at: None,
            }),
            chatroom_member: Some(gewe_skill_types::IdentityChatroomMemberProfile {
                chatroom_id: "room@chatroom".to_string(),
                member_wxid: "wxid_left".to_string(),
                display_name: Some("左（今天你喝水了吗）".to_string()),
                nickname: Some("左".to_string()),
                is_current: true,
                raw: Some(serde_json::json!({"bigHeadImgUrl": "secret"})),
                last_seen_at: None,
            }),
            aliases: Vec::new(),
        };

        let value = agent_speaker_profile_value(&profile);
        assert_eq!(value["display_name_source"], "contact_remark");
        assert_eq!(
            value["display_name_resolution"]["selected_source"],
            "contact_remark"
        );
        assert!(value["contact"].get("raw").is_none());
        assert!(value["chatroom_member"].get("raw").is_none());
    }

    #[test]
    fn maintenance_data_health_prioritizes_attachment_sync_before_asr() {
        let report = maintenance_data_health_report(
            serde_json::json!({"ok": true}),
            Some(serde_json::json!({
                "queue_health": "needs_sync",
                "completed_not_ingested_count": 2,
                "retryable_terminal_count": 0,
                "non_retryable_terminal_count": 0,
                "duplicate_job_key_count": 0,
                "duplicate_message_key_count": 0,
                "active_count": 0,
            })),
            serde_json::json!({
                "issue_count": 3,
                "by_issue_type": {
                    "asr_pending": 3
                }
            }),
            true,
            200,
            1000,
        );

        assert_eq!(report["overall_health"], "needs_attachment_sync");
        assert_eq!(report["ready_for_analysis"], false);
        assert_eq!(
            report["next_actions"][0]["action"],
            "sync_completed_attachments"
        );
        assert_eq!(report["next_actions"][1]["action"], "backfill_pending_asr");
    }

    #[test]
    fn maintenance_data_health_blocks_stale_active_attachment_jobs() {
        let report = maintenance_data_health_report(
            serde_json::json!({"ok": true}),
            Some(serde_json::json!({
                "queue_health": "needs_attention",
                "completed_not_ingested_count": 0,
                "retryable_terminal_count": 0,
                "stale_active_count": 1,
                "stale_active_after_minutes": 30,
                "non_retryable_terminal_count": 0,
                "duplicate_job_key_count": 0,
                "duplicate_message_key_count": 0,
                "active_count": 1,
            })),
            serde_json::json!({
                "issue_count": 0,
                "by_issue_type": {}
            }),
            true,
            200,
            1000,
        );

        assert_eq!(report["overall_health"], "needs_attention");
        assert_eq!(report["ready_for_analysis"], false);
        assert_eq!(report["summary"]["stale_active_attachment_count"], 1);
        assert_eq!(
            report["next_actions"][0]["action"],
            "requeue_stale_active_attachment_jobs"
        );
    }

    #[test]
    fn maintenance_data_health_marks_partial_without_edge_queue() {
        let report = maintenance_data_health_report(
            serde_json::json!({"ok": true}),
            None,
            serde_json::json!({
                "issue_count": 0,
                "by_issue_type": {}
            }),
            false,
            200,
            1000,
        );

        assert_eq!(report["overall_health"], "partial");
        assert_eq!(report["ready_for_analysis"], false);
        assert_eq!(
            report["next_actions"][0]["action"],
            "inspect_edge_attachment_queue"
        );
    }

    #[test]
    fn maintenance_data_health_allows_message_key_repeats_for_attachment_variants() {
        let report = maintenance_data_health_report(
            serde_json::json!({"ok": true}),
            Some(serde_json::json!({
                "queue_health": "has_unavailable",
                "completed_not_ingested_count": 0,
                "retryable_terminal_count": 0,
                "non_retryable_terminal_count": 2,
                "duplicate_job_key_count": 0,
                "duplicate_message_key_count": 2,
                "active_count": 0,
            })),
            serde_json::json!({
                "issue_count": 0,
                "by_issue_type": {}
            }),
            true,
            200,
            1000,
        );

        assert_eq!(report["overall_health"], "ready_with_known_gaps");
        assert_eq!(report["ready_for_analysis"], true);
        assert_eq!(report["summary"]["multi_job_message_key_count"], 2);
        assert_eq!(report["next_actions"][0]["action"], "ready_for_analysis");
    }

    #[test]
    fn maintenance_data_health_treats_unavailable_voice_as_known_gap() {
        let report = maintenance_data_health_report(
            serde_json::json!({"ok": true}),
            Some(serde_json::json!({
                "queue_health": "has_unavailable",
                "completed_not_ingested_count": 0,
                "retryable_terminal_count": 0,
                "non_retryable_terminal_count": 2,
                "duplicate_job_key_count": 0,
                "duplicate_message_key_count": 0,
                "active_count": 0,
            })),
            serde_json::json!({
                "issue_count": 2,
                "by_issue_type": {
                    "missing_attachment": 2
                },
                "issues": [
                    {
                        "issue_type": "missing_attachment",
                        "retryable": false,
                        "recommended_action": "explain_attachment_unavailable"
                    },
                    {
                        "issue_type": "missing_attachment",
                        "retryable": false,
                        "recommended_action": "explain_attachment_unavailable"
                    }
                ]
            }),
            true,
            200,
            1000,
        );

        assert_eq!(report["overall_health"], "ready_with_known_gaps");
        assert_eq!(report["ready_for_analysis"], true);
        assert_eq!(
            report["summary"]["known_unavailable_voice_attachment_count"],
            2
        );
        assert_eq!(
            report["summary"]["retryable_missing_voice_attachment_count"],
            0
        );
        assert_eq!(report["next_actions"][0]["action"], "ready_for_analysis");
    }

    #[test]
    fn maintenance_data_health_treats_decoder_asr_failure_as_known_gap() {
        let report = maintenance_data_health_report(
            serde_json::json!({"ok": true}),
            Some(serde_json::json!({
                "queue_health": "healthy",
                "completed_not_ingested_count": 0,
                "retryable_terminal_count": 0,
                "non_retryable_terminal_count": 0,
                "duplicate_job_key_count": 0,
                "duplicate_message_key_count": 0,
                "active_count": 0,
            })),
            serde_json::json!({
                "issue_count": 1,
                "by_issue_type": {
                    "asr_failed": 1
                },
                "issues": [
                    {
                        "issue_type": "asr_failed",
                        "retryable": false,
                        "recommended_action": "explain_asr_unavailable"
                    }
                ]
            }),
            true,
            200,
            1000,
        );

        assert_eq!(report["overall_health"], "ready_with_known_gaps");
        assert_eq!(report["ready_for_analysis"], true);
        assert_eq!(report["summary"]["asr_failed_count"], 1);
        assert_eq!(report["summary"]["retryable_asr_failed_count"], 0);
        assert_eq!(report["summary"]["known_unavailable_asr_count"], 1);
        assert_eq!(report["next_actions"][0]["action"], "ready_for_analysis");
    }

    #[test]
    fn agent_message_guidance_recommends_followups_for_agent_navigation() {
        let mut first = test_message("m1", gewe_skill_types::NormalizedKind::Voice);
        first.received_at = "2026-05-26T01:00:00Z".to_string();
        let mut second = test_message("m2", gewe_skill_types::NormalizedKind::Text);
        second.received_at = "2026-05-26T02:00:00Z".to_string();
        let messages = ApiPage {
            items: vec![first.clone(), second],
            next_cursor: Some("2026-05-26T00:59:59Z".to_string()),
            pagination: None,
        };
        let query = MessageQuery {
            conversation_id: Some("room@chatroom".to_string()),
            limit: Some(2),
            order: Some("desc".to_string()),
            ..MessageQuery::default()
        };
        let attachment_block = serde_json::json!({
            "summary": {
                "attachment_expected_missing_count": 1
            }
        });
        let voice = ApiPage {
            items: vec![VoiceItem {
                message: first,
                attachment: None,
                transcript: None,
                availability: "missing_attachment".to_string(),
                reason: Some("voice_attachment_not_synced".to_string()),
            }],
            next_cursor: None,
            pagination: None,
        };
        let speaker_block = serde_json::json!({
            "summary": {
                "missing_effective_display_count": 1
            }
        });

        let guidance = agent_message_query_guidance(
            &query,
            &messages,
            &attachment_block,
            Some(&voice),
            &speaker_block,
        );

        assert_eq!(guidance["summary"]["has_more"], true);
        assert_eq!(
            guidance["summary"]["answer_readiness"],
            "answer_with_followups"
        );
        assert_eq!(guidance["summary"]["missing_attachment_count"], 1);
        assert_eq!(guidance["summary"]["voice"]["missing_attachment_count"], 1);
        assert_eq!(guidance["summary"]["blocking_followup_count"], 0);
        assert_eq!(
            guidance["next_actions"][0]["action"],
            "continue_message_page"
        );
        assert_eq!(
            guidance["next_actions"][0]["recommended_cli"][4],
            "--conversation-id"
        );
        assert_eq!(
            guidance["next_actions"][0]["recommended_cli"][6],
            "--cursor"
        );
        assert!(guidance["next_actions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|action| action["action"] == "inspect_attachment_readiness"));
        assert!(guidance["next_actions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|action| action["action"] == "inspect_voice_readiness"));
        assert!(guidance["next_actions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|action| action["action"] == "warm_chatroom_identity"));
    }

    #[test]
    fn agent_message_guidance_warms_stale_identity_memory_without_missing_display_names() {
        let mut message = test_message("m1", gewe_skill_types::NormalizedKind::Text);
        message.received_at = "2026-05-26T02:00:00Z".to_string();
        let messages = ApiPage {
            items: vec![message],
            next_cursor: None,
            pagination: None,
        };
        let query = MessageQuery {
            conversation_id: Some("room@chatroom".to_string()),
            limit: Some(5),
            ..MessageQuery::default()
        };
        let attachment_block = serde_json::json!({
            "summary": {
                "attachment_expected_missing_count": 0
            }
        });
        let speaker_block = serde_json::json!({
            "summary": {
                "missing_effective_display_count": 0,
                "identity_refresh_recommended_count": 1
            }
        });

        let guidance = agent_message_query_guidance(
            &query,
            &messages,
            &attachment_block,
            None,
            &speaker_block,
        );

        assert_eq!(guidance["summary"]["identity_refresh_recommended_count"], 1);
        assert!(guidance["next_actions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|action| action["action"] == "warm_chatroom_identity"));
    }

    #[test]
    fn agent_query_resolution_summary_explains_selected_stable_scope() {
        let selected = IdentityMatch {
            entity_type: "chatroom".to_string(),
            entity_id: "room@chatroom".to_string(),
            chatroom_id: Some("room@chatroom".to_string()),
            display_name: Some("DuckCoding技术喝水交流群".to_string()),
            alias: Some("DuckCoding".to_string()),
            source: Some("chatroom".to_string()),
            is_current: true,
            score: 1.0,
            last_seen_at: None,
            sources: Vec::new(),
            chatroom_ids: Vec::new(),
            matched_aliases: Vec::new(),
        };
        let conversation = QueryResolution::from_identity(
            Some("DuckCoding技术喝水交流群".to_string()),
            Some("room@chatroom".to_string()),
            Some(selected.clone()),
            vec![selected],
        );
        let sender = QueryResolution::exact(Some("wxid_sender".to_string()));
        let query = MessageQuery {
            conversation_id: Some("room@chatroom".to_string()),
            sender_wxid: Some("wxid_sender".to_string()),
            limit: Some(5),
            order: Some("desc".to_string()),
            ..MessageQuery::default()
        };
        let messages = ApiPage {
            items: vec![test_message("m1", gewe_skill_types::NormalizedKind::Text)],
            next_cursor: Some("2026-05-26T00:00:00Z".to_string()),
            pagination: None,
        };

        let summary = agent_query_resolution_summary(&conversation, &sender, &query, &messages);

        assert_eq!(summary["conversation"]["resolved"], true);
        assert_eq!(summary["conversation"]["id"], "room@chatroom");
        assert_eq!(
            summary["conversation"]["selected_display_name"],
            "DuckCoding技术喝水交流群"
        );
        assert_eq!(summary["scope"]["conversation_kind"], "chatroom");
        assert_eq!(summary["scope"]["sender_wxid"], "wxid_sender");
        assert_eq!(summary["result_window"]["returned_message_count"], 1);
        assert_eq!(summary["result_window"]["has_more"], true);
    }

    fn test_message(
        message_key: &str,
        kind: gewe_skill_types::NormalizedKind,
    ) -> NormalizedMessage {
        NormalizedMessage {
            message_key: message_key.to_string(),
            schema_version: gewe_skill_types::SchemaVersion::V1,
            appid: "app".to_string(),
            account_wxid: None,
            kind,
            type_name: None,
            msg_id: None,
            new_msg_id: None,
            new_msg_id_exact: false,
            msg_type: None,
            appmsg_type: None,
            from_user: None,
            to_user: None,
            conversation_id: Some("room".to_string()),
            sender_wxid: Some("sender".to_string()),
            is_group: true,
            is_outgoing: false,
            wechat_created_at: None,
            received_at: "2026-05-26T00:00:00Z".to_string(),
            content_text: None,
            content_xml: None,
            push_content: None,
            msg_source: None,
            raw_content: None,
        }
    }

    #[test]
    fn drain_merge_sums_counters_and_keeps_first_start() {
        let pages = vec![
            serde_json::json!({ "ok": true, "scanned": 200, "written": 199, "failed": [], "failed_count": 0,
                "after_raw_event_id": 10, "last_raw_event_id": 210, "next_after_raw_event_id": 210 }),
            serde_json::json!({ "ok": true, "scanned": 7, "written": 7, "failed": [], "failed_count": 0,
                "after_raw_event_id": 210, "last_raw_event_id": 217, "next_after_raw_event_id": 217 }),
        ];
        let merged = merge_drain_pages(&pages, 50, "caught_up");
        assert_eq!(merged["scanned"], 207);
        assert_eq!(merged["written"], 206);
        assert_eq!(merged["failed_count"], 0);
        assert_eq!(merged["after_raw_event_id"], 10);
        assert_eq!(merged["next_after_raw_event_id"], 217);
        assert_eq!(merged["pages"], 2);
        assert_eq!(merged["caught_up"], true);
        assert_eq!(merged["ok"], true);
        assert_eq!(merged["page_summaries"][0]["scanned"], 200);
    }

    fn fake_page(scanned: u64, failed: u64, cursor: u64) -> Value {
        serde_json::json!({ "ok": true, "scanned": scanned, "written": scanned - failed,
            "failed": [], "failed_count": failed, "next_after_raw_event_id": cursor })
    }

    async fn run_drain(results: Vec<Value>, max_pages: u32) -> Value {
        let results = std::sync::Mutex::new(results.into_iter());
        drain_pages(100, max_pages, "next_after_raw_event_id", |_| {
            let next = results.lock().unwrap().next().unwrap();
            async move { Ok(next) }
        })
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn drain_stops_when_caught_up_failed_stalled_or_capped() {
        let caught = run_drain(vec![fake_page(100, 0, 1), fake_page(3, 0, 2)], 50).await;
        assert_eq!(
            (caught["pages"].as_u64(), caught["stopped_reason"].as_str()),
            (Some(2), Some("caught_up"))
        );
        let failed = run_drain(vec![fake_page(100, 1, 1)], 50).await;
        assert_eq!(failed["stopped_reason"], "page_failed");
        assert_eq!(failed["caught_up"], false);
        let stalled = run_drain(vec![fake_page(100, 0, 5), fake_page(100, 0, 5)], 50).await;
        assert_eq!(stalled["stopped_reason"], "no_progress");
        let capped = run_drain(vec![fake_page(100, 0, 1), fake_page(100, 0, 2)], 2).await;
        assert_eq!(capped["stopped_reason"], "max_pages");
        let empty = run_drain(vec![fake_page(0, 0, 1)], 50).await;
        assert_eq!(empty["caught_up"], true);
    }

    #[tokio::test]
    async fn single_page_sync_output_is_unchanged() {
        let page = fake_page(100, 0, 1);
        assert_eq!(run_drain(vec![page.clone()], 1).await, page);
    }

    #[test]
    fn new_cli_flags_parse() {
        let parse = |args: &[&str]| Cli::try_parse_from(args);
        let cli = parse(&[
            "gewe-skill",
            "messages",
            "list",
            "--since",
            "2026-12-04T12:30:00+08:00",
            "--until",
            "2026-12-04T13:00:00+08:00",
            "--format",
            "text",
            "--include-notices",
        ])
        .unwrap();
        let Command::Messages {
            command: MessagesCommand::List { filters, output },
        } = cli.command
        else {
            panic!()
        };
        assert_eq!(filters.after.as_deref(), Some("2026-12-04T12:30:00+08:00"));
        assert_eq!(filters.before.as_deref(), Some("2026-12-04T13:00:00+08:00"));
        assert!(output.include_notices);
        assert!(parse(&[
            "gewe-skill",
            "query",
            "messages",
            "--since",
            "2026-12-04T12:30:00+08:00"
        ])
        .is_ok());
    }

    #[test]
    fn download_and_drain_flags_parse() {
        let parse = |args: &[&str]| Cli::try_parse_from(args);
        let cli = parse(&[
            "gewe-skill",
            "voice",
            "download",
            "--message-key",
            "k",
            "--decode",
            "wav",
            "-o",
            "/tmp/x.wav",
        ])
        .unwrap();
        let Command::Voice {
            command:
                VoiceCommand::Download {
                    format,
                    repair,
                    wait_seconds,
                    ..
                },
        } = cli.command
        else {
            panic!()
        };
        assert_eq!(format, attachment_io::VoiceAudioFormat::Wav);
        assert!(!repair);
        assert_eq!(wait_seconds, 60);
        assert!(parse(&[
            "gewe-skill",
            "attachments",
            "download",
            "--message-key",
            "k",
            "--repair",
            "-o",
            "/tmp/x"
        ])
        .is_ok());
        // --repair needs a message key to repair.
        assert!(parse(&[
            "gewe-skill",
            "attachments",
            "download",
            "--sha256",
            "ab",
            "--repair"
        ])
        .is_err());
        let cli = parse(&[
            "gewe-skill",
            "sync",
            "edge",
            "--admin-token",
            "t",
            "--drain",
        ])
        .unwrap();
        let Command::Sync {
            command: SyncCommand::Edge {
                drain, max_pages, ..
            },
        } = cli.command
        else {
            panic!()
        };
        assert!(drain);
        assert_eq!(max_pages, 50);
        assert!(parse(&[
            "gewe-skill",
            "sync",
            "attachments",
            "--admin-token",
            "t",
            "--drain",
            "--max-pages",
            "3"
        ])
        .is_ok());
        assert!(parse(&[
            "gewe-skill",
            "conversations",
            "list",
            "--format",
            "text",
            "--limit",
            "5"
        ])
        .is_ok());
    }
}
