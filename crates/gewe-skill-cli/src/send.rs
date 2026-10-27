//! `gewe-skill send`: the GeWe send family (text, file, image, voice, video, emoji, link, card,
//! mini program, appmsg, forward, revoke).
//!
//! Recipients reuse the read path's identity candidates, but a message is only sent when exactly
//! one candidate remains. Media is staged in the edge outbox for a signed URL and deleted as soon
//! as GeWe answers. Receipts and the sent log keep ids, names and sizes, never message text.

use super::{
    alias_matches, conversation_candidates, edge_admin_url, looks_like_stable_wechat_id,
    message_output::MessageFormat,
};
use clap::{Args, Subcommand};
use gewe_skill_client::GeweSkillClient;
use gewe_skill_core::{extract_tag, identity::merge_identity_matches, mime::detect_mime};
use gewe_skill_types::{IdentityMatch, NormalizedKind, NormalizedMessage};
use regex::Regex;
use serde_json::{json, Map, Value};
use std::{
    collections::HashSet,
    error::Error,
    ffi::OsString,
    fmt::{self, Write as _},
    fs,
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::LazyLock,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

type SendResult<T> = Result<T, Box<dyn Error>>;

/// Placeholder for URLs that only exist after staging; dry runs print it instead of uploading.
const STAGED: &str = "<staged>";
const API_PREFIX: &str = "/gewe/v2/api/message/";
const VOICE_LIMIT_MS: u64 = 60_000;
const SILK_SAMPLE_RATE: u64 = 24_000;
const OUTBOX_TTL_SECONDS: u32 = 600;
const SHOWN_CANDIDATES: usize = 5;
const SENT_LOG_TAIL_BYTES: u64 = 256 * 1024;

static EMOJI_TAG: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?is)<emoji\b[^>]*>").expect("valid emoji regex"));

#[derive(Debug, Clone, Args)]
pub(super) struct SendOptions {
    /// Resolve the recipient and print the GeWe request body; nothing is uploaded or sent.
    #[arg(long, global = true)]
    dry_run: bool,
    /// Resolve the recipient name among chatrooms only.
    #[arg(long, global = true, conflicts_with = "dm")]
    group: bool,
    /// Resolve the recipient name among contacts only.
    #[arg(long, global = true)]
    dm: bool,
    /// Receipt format: one compact JSON line, or one Chinese line.
    #[arg(long, global = true, value_enum, default_value = "json")]
    format: MessageFormat,
}

impl SendOptions {
    fn hint(&self) -> Hint {
        if self.group {
            Hint::Group
        } else if self.dm {
            Hint::Dm
        } else {
            Hint::Any
        }
    }
}

#[derive(Debug, Subcommand)]
pub(super) enum SendCommand {
    /// Send text. Words are joined with spaces; a single `-` reads stdin.
    Text {
        /// Recipient: wxid/chatroom id, or a contact or group name.
        to: String,
        #[arg(required = true)]
        content: Vec<String>,
        /// Mention a group member by name or wxid (repeatable).
        #[arg(long)]
        at: Vec<String>,
        /// Mention everyone (group owner or admin only).
        #[arg(long)]
        at_all: bool,
    },
    /// Send a file from a path or `-` (stdin needs --name).
    File {
        to: String,
        input: String,
        /// File name shown in WeChat; defaults to the path's file name.
        #[arg(long)]
        name: Option<String>,
    },
    /// Send an image from a path, `-`, or an http(s) URL (passed through without staging).
    Image { to: String, input: String },
    /// Send voice. SILK is sent as is; other audio goes through ffmpeg and rust-silk.
    Voice {
        to: String,
        input: String,
        /// Duration for SILK input; otherwise estimated from its 20 ms packets.
        #[arg(long)]
        duration_ms: Option<u64>,
        /// Keep only the first 60 seconds instead of failing.
        #[arg(long)]
        truncate: bool,
    },
    /// Send a video; without --thumb a frame near the start becomes the thumbnail.
    Video {
        to: String,
        input: String,
        /// Thumbnail path or http(s) URL.
        #[arg(long)]
        thumb: Option<String>,
    },
    /// Send a sticker by md5 and size, or reuse the one in a stored message.
    Emoji {
        to: String,
        #[arg(long, requires = "size", conflicts_with = "from_message")]
        md5: Option<String>,
        #[arg(long, requires = "md5")]
        size: Option<u64>,
        /// `message_key` of a stored emoji message.
        #[arg(long, required_unless_present = "md5")]
        from_message: Option<String>,
    },
    /// Send a link card.
    Link {
        to: String,
        #[arg(long)]
        url: String,
        #[arg(long)]
        title: String,
        #[arg(long, default_value = "")]
        desc: String,
        /// Thumbnail path or http(s) URL.
        #[arg(long)]
        thumb: String,
    },
    /// Send a contact card. The card subject is a wxid or a contact name.
    Card {
        to: String,
        card: String,
        /// Name on the card; defaults to the contact's own WeChat nickname, not your remark.
        #[arg(long)]
        nickname: Option<String>,
    },
    /// Send a mini program card.
    Miniapp {
        to: String,
        #[arg(long)]
        mini_app_id: String,
        /// Owner id of the mini program, usually `gh_xxx@app`.
        #[arg(long)]
        user_name: String,
        #[arg(long)]
        title: String,
        #[arg(long)]
        page_path: String,
        #[arg(long)]
        display_name: String,
        /// Cover path or http(s) URL.
        #[arg(long)]
        cover: String,
    },
    /// Send a raw appmsg node from a file or `-`, unchanged.
    Appmsg { to: String, input: String },
    /// Forward a stored message without uploading it again.
    Forward {
        to: String,
        #[arg(long)]
        message_key: String,
        /// Cover for mini program forwards whose stored XML has no thumbnail URL.
        #[arg(long)]
        cover: Option<String>,
    },
    /// Revoke a sent message: the newest one in the sent log, or explicit ids.
    Revoke(RevokeArgs),
}

#[derive(Debug, Clone, Args)]
pub(super) struct RevokeArgs {
    /// Revoke the newest message in the sent log.
    #[arg(long, conflicts_with_all = ["msg_id", "new_msg_id", "create_time", "to"])]
    last: bool,
    #[arg(long, required_unless_present = "last", requires_all = ["new_msg_id", "create_time", "to"])]
    msg_id: Option<String>,
    #[arg(long)]
    new_msg_id: Option<String>,
    #[arg(long)]
    create_time: Option<String>,
    /// Chat the message was sent to (name or id).
    #[arg(long)]
    to: Option<String>,
}

impl SendCommand {
    fn kind(&self) -> &'static str {
        match self {
            Self::Text { .. } => "text",
            Self::File { .. } => "file",
            Self::Image { .. } => "image",
            Self::Voice { .. } => "voice",
            Self::Video { .. } => "video",
            Self::Emoji { .. } => "emoji",
            Self::Link { .. } => "link",
            Self::Card { .. } => "card",
            Self::Miniapp { .. } => "miniapp",
            Self::Appmsg { .. } => "appmsg",
            Self::Forward { .. } => "forward",
            Self::Revoke(_) => "revoke",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Hint {
    Any,
    Group,
    Dm,
}

#[derive(Debug, Clone)]
struct Target {
    wxid: String,
    name: String,
}

impl Target {
    fn is_group(&self) -> bool {
        self.wxid.ends_with("@chatroom")
    }
}

/// One GeWe call: the endpoint, the body without `appId`, and media that still needs staging.
struct Plan {
    kind: &'static str,
    api: &'static str,
    body: Map<String, Value>,
    uploads: Vec<Upload>,
    /// Short detail for the text receipt, such as a file name or a duration.
    detail: Option<String>,
    /// Fields copied into the receipt and the sent log (name, bytes, `text_len`, ...).
    extra: Map<String, Value>,
}

struct Upload {
    field: &'static str,
    name: String,
    content_type: String,
    bytes: Vec<u8>,
}

enum Media {
    Url(String),
    Upload {
        name: String,
        content_type: String,
        bytes: Vec<u8>,
    },
}

impl Plan {
    fn new(kind: &'static str, api: &'static str, to: &Target) -> Self {
        let mut body = Map::new();
        body.insert("toWxid".to_string(), Value::String(to.wxid.clone()));
        Self {
            kind,
            api,
            body,
            uploads: Vec::new(),
            detail: None,
            extra: Map::new(),
        }
    }

    fn field(mut self, key: &str, value: impl Into<Value>) -> Self {
        self.body.insert(key.to_string(), value.into());
        self
    }

    fn media(mut self, field: &'static str, media: Media) -> Self {
        match media {
            Media::Url(url) => {
                self.body.insert(field.to_string(), Value::String(url));
            }
            Media::Upload {
                name,
                content_type,
                bytes,
            } => {
                self.body
                    .insert(field.to_string(), Value::String(STAGED.to_string()));
                self.uploads.push(Upload {
                    field,
                    name,
                    content_type,
                    bytes,
                });
            }
        }
        self
    }

    fn with_extra(mut self, key: &str, value: impl Into<Value>) -> Self {
        self.extra.insert(key.to_string(), value.into());
        self
    }

    fn detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }

    fn detail_suffix(&self) -> String {
        self.detail
            .as_deref()
            .map(|detail| format!(" {detail}"))
            .unwrap_or_default()
    }
}

struct Outcome {
    value: Value,
    text: String,
}

/// Run one send subcommand. Failures print one line and exit non-zero.
pub(super) async fn run(
    client: &GeweSkillClient,
    options: SendOptions,
    command: SendCommand,
) -> SendResult<()> {
    let kind = command.kind();
    match dispatch(client, &options, command).await {
        Ok(outcome) => {
            if options.format == MessageFormat::Text {
                println!("{}", outcome.text);
            } else {
                println!("{}", serde_json::to_string(&outcome.value)?);
            }
            Ok(())
        }
        Err(error) => {
            report_failure(kind, error.as_ref(), options.format);
            std::process::exit(1);
        }
    }
}

fn report_failure(kind: &str, error: &(dyn Error + 'static), format: MessageFormat) {
    let verb = if kind == "revoke" { "撤回" } else { "发送" };
    if format == MessageFormat::Text {
        eprintln!("{verb}失败（{}）：{error}", label(kind));
        return;
    }
    let mut value = json!({ "ok": false, "kind": kind, "error": error.to_string() });
    if let Some(unresolved) = error.downcast_ref::<Unresolved>() {
        value["error"] = Value::String(unresolved.message.clone());
        value["candidates"] = Value::Array(unresolved.candidates.clone());
    }
    println!("{value}");
}

async fn dispatch(
    client: &GeweSkillClient,
    options: &SendOptions,
    command: SendCommand,
) -> SendResult<Outcome> {
    let hint = options.hint();
    let (to, plan) = match command {
        SendCommand::Text {
            to,
            content,
            at,
            at_all,
        } => text_send(client, hint, &to, &content, &at, at_all).await?,
        SendCommand::File { to, input, name } => {
            let to = resolve_target(client, &to, hint, "收件人").await?;
            let input = read_input(&input)?;
            let name = name
                .filter(|name| !name.trim().is_empty())
                .or(input.name)
                .ok_or("从 stdin 读取文件时需要 --name 指定显示的文件名")?;
            let plan = file_plan(&to, &name, input.bytes);
            (to, plan)
        }
        SendCommand::Image { to, input } => {
            let to = resolve_target(client, &to, hint, "收件人").await?;
            let plan = image_plan(&to, &input)?;
            (to, plan)
        }
        SendCommand::Voice {
            to,
            input,
            duration_ms,
            truncate,
        } => {
            let to = resolve_target(client, &to, hint, "收件人").await?;
            let (silk, ms) = prepare_voice(read_input(&input)?.bytes, duration_ms, truncate)?;
            let plan = voice_plan(&to, silk, ms);
            (to, plan)
        }
        SendCommand::Video { to, input, thumb } => {
            let to = resolve_target(client, &to, hint, "收件人").await?;
            let plan = video_plan(&to, &input, thumb.as_deref())?;
            (to, plan)
        }
        SendCommand::Emoji {
            to,
            md5,
            size,
            from_message,
        } => emoji_send(client, hint, &to, md5, size, from_message.as_deref()).await?,
        SendCommand::Link {
            to,
            url,
            title,
            desc,
            thumb,
        } => {
            let to = resolve_target(client, &to, hint, "收件人").await?;
            let plan = link_plan(&to, url, title, desc, &thumb)?;
            (to, plan)
        }
        SendCommand::Card { to, card, nickname } => {
            card_send(client, hint, &to, &card, nickname).await?
        }
        SendCommand::Miniapp {
            to,
            mini_app_id,
            user_name,
            title,
            page_path,
            display_name,
            cover,
        } => {
            let to = resolve_target(client, &to, hint, "收件人").await?;
            let cover = media_arg(&cover, "cover.jpg", "--cover")?;
            let plan = Plan::new("miniapp", "postMiniApp", &to)
                .field("miniAppId", mini_app_id)
                .field("userName", user_name)
                .field("pagePath", page_path)
                .field("displayName", display_name)
                .field("title", title.clone())
                .media("coverImgUrl", cover)
                .detail(title);
            (to, plan)
        }
        SendCommand::Appmsg { to, input } => {
            let to = resolve_target(client, &to, hint, "收件人").await?;
            let plan = appmsg_plan(&to, &input)?;
            (to, plan)
        }
        SendCommand::Forward {
            to,
            message_key,
            cover,
        } => forward_send(client, hint, &to, &message_key, cover.as_deref()).await?,
        SendCommand::Revoke(args) => revoke_plan(client, hint, args).await?,
    };
    deliver(plan, &to, options.dry_run).await
}

async fn text_send(
    client: &GeweSkillClient,
    hint: Hint,
    to: &str,
    words: &[String],
    at: &[String],
    at_all: bool,
) -> SendResult<(Target, Plan)> {
    let to = resolve_target(client, to, hint, "收件人").await?;
    let content = text_content(words)?;
    let mut mentions = Vec::new();
    if !at.is_empty() || at_all {
        if !to.is_group() {
            return Err("--at 与 --at-all 只能用于群聊".into());
        }
        for name in at {
            mentions.push(resolve_mention(client, &to.wxid, name).await?);
        }
    }
    let plan = text_plan(&to, &content, &mentions, at_all);
    Ok((to, plan))
}

async fn emoji_send(
    client: &GeweSkillClient,
    hint: Hint,
    to: &str,
    md5: Option<String>,
    size: Option<u64>,
    from_message: Option<&str>,
) -> SendResult<(Target, Plan)> {
    let to = resolve_target(client, to, hint, "收件人").await?;
    let (md5, size) = match (md5, size, from_message) {
        (Some(md5), Some(size), _) => (md5.trim().to_ascii_lowercase(), size),
        (_, _, Some(key)) => {
            let message = stored_message(client, key).await?;
            message_xml(&message)
                .as_deref()
                .and_then(parse_emoji)
                .ok_or("这条消息里没有表情的 md5 与大小")?
        }
        _ => return Err("请给出 --md5 与 --size，或 --from-message".into()),
    };
    if !is_md5(&md5) {
        return Err("--md5 应为 32 位十六进制".into());
    }
    let plan = Plan::new("emoji", "postEmoji", &to)
        .field("emojiMd5", md5)
        .field("emojiSize", size);
    Ok((to, plan))
}

async fn card_send(
    client: &GeweSkillClient,
    hint: Hint,
    to: &str,
    card: &str,
    nickname: Option<String>,
) -> SendResult<(Target, Plan)> {
    let to = resolve_target(client, to, hint, "收件人").await?;
    let subject = resolve_target(client, card, Hint::Dm, "名片对象").await?;
    // Prefer the person's own nickname so a private remark never leaks into the card.
    let nickname = match nickname.filter(|name| !name.trim().is_empty()) {
        Some(name) => name,
        None => contact_nickname(client, &subject.wxid)
            .await
            .unwrap_or_else(|| subject.name.clone()),
    };
    let plan = Plan::new("card", "postNameCard", &to)
        .field("nameCardWxid", subject.wxid)
        .field("nickName", nickname.clone())
        .detail(nickname);
    Ok((to, plan))
}

async fn forward_send(
    client: &GeweSkillClient,
    hint: Hint,
    to: &str,
    message_key: &str,
    cover: Option<&str>,
) -> SendResult<(Target, Plan)> {
    let to = resolve_target(client, to, hint, "收件人").await?;
    let cover = cover
        .map(|value| media_arg(value, "cover.jpg", "--cover"))
        .transpose()?;
    let spec = forward_spec(&stored_message(client, message_key).await?)?;
    let mut plan = Plan::new("forward", spec.api, &to)
        .with_extra("source_kind", spec.source)
        .detail(label(spec.source));
    plan.body.extend(spec.fields);
    if spec.needs_cover {
        let cover = cover
            .or(spec.cover.map(Media::Url))
            .ok_or("小程序消息里没有可用的封面链接，请加 --cover <URL 或路径>")?;
        plan = plan.media("coverImgUrl", cover);
    }
    Ok((to, plan))
}

async fn revoke_plan(
    client: &GeweSkillClient,
    hint: Hint,
    args: RevokeArgs,
) -> SendResult<(Target, Plan)> {
    if !args.last {
        let to = args.to.as_deref().ok_or("撤回需要 --to")?;
        let target = resolve_target(client, to, hint, "收件人").await?;
        let plan = Plan::new("revoke", "revokeMsg", &target)
            .field("msgId", args.msg_id.unwrap_or_default())
            .field("newMsgId", args.new_msg_id.unwrap_or_default())
            .field("createTime", args.create_time.unwrap_or_default());
        return Ok((target, plan));
    }
    let path = sent_log_path();
    let records = read_sent_records(&path, SENT_LOG_TAIL_BYTES).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            format!("还没有发送记录（{}），无法用 --last", path.display())
        } else {
            format!("读取发送记录失败：{error}")
        }
    })?;
    let record = last_revocable(&records)?;
    let wxid = record["to_wxid"].as_str().unwrap_or_default().to_string();
    if wxid.is_empty() {
        return Err("最近一条发送记录缺少 to_wxid，无法撤回".into());
    }
    let target = Target {
        name: record["to"].as_str().unwrap_or(&wxid).to_string(),
        wxid,
    };
    // Some send APIs answer createTime 0 or null; the local send time is the closest substitute.
    let create_time = record["create_time"]
        .as_i64()
        .filter(|time| *time > 0)
        .or_else(|| {
            record["sent_at"]
                .as_str()
                .and_then(|text| chrono::DateTime::parse_from_rfc3339(text).ok())
                .map(|time| time.timestamp())
        })
        .ok_or("最近一条发送记录缺少 createTime，无法撤回")?;
    let kind = record["kind"].as_str().unwrap_or_default();
    let detail = match record["name"].as_str() {
        Some(name) => format!("{} {name}", label(kind)),
        None => label(kind).to_string(),
    };
    let plan = Plan::new("revoke", "revokeMsg", &target)
        .field("msgId", id_text(&record["msg_id"]))
        .field("newMsgId", id_text(&record["new_msg_id"]))
        .field("createTime", create_time.to_string())
        .with_extra("revoked_kind", kind)
        .detail(detail);
    Ok((target, plan))
}

fn text_content(words: &[String]) -> SendResult<String> {
    let text = if words.len() == 1 && words[0] == "-" {
        let mut text = String::new();
        std::io::stdin()
            .lock()
            .read_to_string(&mut text)
            .map_err(|error| format!("读取 stdin 失败：{error}"))?;
        // Pipes usually end with one newline that the sender did not mean to send.
        let trimmed = text.strip_suffix('\n').unwrap_or(&text);
        trimmed.strip_suffix('\r').unwrap_or(trimmed).to_string()
    } else {
        words.join(" ")
    };
    if text.trim().is_empty() {
        return Err("文字内容为空".into());
    }
    Ok(text)
}

fn text_plan(to: &Target, content: &str, mentions: &[(String, String)], at_all: bool) -> Plan {
    let names = mentions
        .iter()
        .map(|(_, name)| name.clone())
        .collect::<Vec<_>>();
    let content = with_mentions(content, &names, at_all);
    let wxids = mentions
        .iter()
        .map(|(wxid, _)| wxid.clone())
        .collect::<Vec<_>>();
    let mut plan = Plan::new("text", "postText", to);
    if let Some(ats) = ats_field(&wxids, at_all) {
        plan = plan.field("ats", ats);
    }
    let chars = content.chars().count();
    plan.field("content", content)
        .with_extra("text_len", chars)
        .detail(format!("{chars} 字"))
}

/// GeWe needs a visible `@name` in the text for every mention; prepend the missing ones.
fn with_mentions(content: &str, names: &[String], at_all: bool) -> String {
    let mut missing = Vec::new();
    if at_all && !content.contains("@所有人") {
        missing.push("@所有人".to_string());
    }
    for name in names {
        let tag = format!("@{name}");
        if !content.contains(&tag) && !missing.contains(&tag) {
            missing.push(tag);
        }
    }
    if missing.is_empty() {
        content.to_string()
    } else {
        format!("{} {content}", missing.join(" "))
    }
}

fn ats_field(wxids: &[String], at_all: bool) -> Option<String> {
    let mut items = Vec::new();
    if at_all {
        items.push("notify@all".to_string());
    }
    for wxid in wxids {
        if !items.contains(wxid) {
            items.push(wxid.clone());
        }
    }
    (!items.is_empty()).then(|| items.join(","))
}

fn file_plan(to: &Target, name: &str, bytes: Vec<u8>) -> Plan {
    let size = bytes.len();
    let content_type = content_type_for(&bytes, name);
    Plan::new("file", "postFile", to)
        .field("fileName", name)
        .media(
            "fileUrl",
            Media::Upload {
                name: name.to_string(),
                content_type,
                bytes,
            },
        )
        .with_extra("name", name)
        .with_extra("bytes", size)
        .detail(name)
}

fn image_plan(to: &Target, input: &str) -> SendResult<Plan> {
    if is_http_url(input) {
        return Ok(
            Plan::new("image", "postImage", to).media("imgUrl", Media::Url(input.to_string()))
        );
    }
    let input = read_input(input)?;
    let mime = detect_mime(&input.bytes)
        .filter(|mime| mime.starts_with("image/"))
        .ok_or("不是可识别的图片（支持 JPEG、PNG、GIF、WebP）")?;
    let name = input
        .name
        .unwrap_or_else(|| format!("image.{}", image_extension(mime)));
    let size = input.bytes.len();
    Ok(Plan::new("image", "postImage", to)
        .media(
            "imgUrl",
            Media::Upload {
                name: name.clone(),
                content_type: mime.to_string(),
                bytes: input.bytes,
            },
        )
        .with_extra("name", name.clone())
        .with_extra("bytes", size)
        .detail(name))
}

fn link_plan(
    to: &Target,
    url: String,
    title: String,
    desc: String,
    thumb: &str,
) -> SendResult<Plan> {
    if !is_http_url(&url) {
        return Err("--url 需要 http(s) 链接".into());
    }
    let thumb = link_thumb(media_arg(thumb, "thumb.png", "--thumb")?)?;
    Ok(Plan::new("link", "postLink", to)
        .field("linkUrl", url)
        .field("title", title.clone())
        .field("desc", desc)
        .media("thumbUrl", thumb)
        .detail(title))
}

/// GeWe's postLink rejects thumbnails over 51,200 bytes (live check 2026-10-27). Small inputs pass
/// unchanged; anything larger, URLs included, is fetched by ffmpeg and redrawn as a PNG whose long
/// side shrinks until it fits.
const LINK_THUMB_MAX_BYTES: usize = 51_200;

fn link_thumb(media: Media) -> SendResult<Media> {
    if let Media::Upload { bytes, .. } = &media {
        if bytes.len() <= LINK_THUMB_MAX_BYTES {
            return Ok(media);
        }
    }
    let scratch = Scratch::new("link")?;
    let source = match &media {
        Media::Url(url) => OsString::from(url),
        Media::Upload { bytes, .. } => scratch.write("source", bytes)?.into_os_string(),
    };
    let output = scratch.path("thumb.png");
    for side in ["240", "160", "100"] {
        let _ = fs::remove_file(&output);
        let mut ffmpeg = os_args(["-hide_banner", "-loglevel", "error", "-nostdin", "-y", "-i"]);
        ffmpeg.push(source.clone());
        let scale = format!(
            "scale=w='min({side},iw)':h='min({side},ih)':force_original_aspect_ratio=decrease"
        );
        ffmpeg.extend(os_args(["-frames:v", "1", "-vf"]));
        ffmpeg.push(OsString::from(scale));
        ffmpeg.push(output.clone().into_os_string());
        run_tool(&tool("GEWE_SKILL_FFMPEG_BIN", "ffmpeg"), &ffmpeg)?;
        let bytes = fs::read(&output)?;
        if !bytes.is_empty() && bytes.len() <= LINK_THUMB_MAX_BYTES {
            return Ok(Media::Upload {
                name: "thumb.png".to_string(),
                content_type: "image/png".to_string(),
                bytes,
            });
        }
    }
    Err("链接缩略图压不到 50 KB 以内，请换一张小图".into())
}

fn appmsg_plan(to: &Target, input: &str) -> SendResult<Plan> {
    let input = read_input(input)?;
    let size = input.bytes.len();
    let xml = String::from_utf8(input.bytes).map_err(|_| "appmsg 需要 UTF-8 文本")?;
    Ok(Plan::new("appmsg", "postAppMsg", to)
        .field("appmsg", xml)
        .with_extra("bytes", size))
}

fn voice_plan(to: &Target, silk: Vec<u8>, ms: u64) -> Plan {
    let size = silk.len();
    Plan::new("voice", "postVoice", to)
        .field("voiceDuration", ms)
        .media(
            "voiceUrl",
            Media::Upload {
                name: "voice.silk".to_string(),
                content_type: "audio/silk".to_string(),
                bytes: silk,
            },
        )
        .with_extra("duration_ms", ms)
        .with_extra("bytes", size)
        .detail(seconds_label(ms))
}

fn video_plan(to: &Target, input: &str, thumb: Option<&str>) -> SendResult<Plan> {
    let thumb = thumb
        .map(|value| media_arg(value, "thumb.png", "--thumb"))
        .transpose()?;
    let input = read_input(input)?;
    let (seconds, generated) = prepare_video(&input.bytes, thumb.is_none())?;
    let thumb = thumb
        .or_else(|| {
            generated.map(|bytes| Media::Upload {
                name: "thumb.png".to_string(),
                content_type: "image/png".to_string(),
                bytes,
            })
        })
        .ok_or("没有可用的视频缩略图")?;
    let name = input.name.unwrap_or_else(|| "video.mp4".to_string());
    let size = input.bytes.len();
    let content_type = content_type_for(&input.bytes, &name);
    Ok(Plan::new("video", "postVideo", to)
        .field("videoDuration", seconds)
        .media(
            "videoUrl",
            Media::Upload {
                name: name.clone(),
                content_type,
                bytes: input.bytes,
            },
        )
        .media("thumbUrl", thumb)
        .with_extra("name", name)
        .with_extra("bytes", size)
        .with_extra("duration_s", seconds)
        .detail(format!("{seconds} 秒")))
}

async fn deliver(mut plan: Plan, to: &Target, dry_run: bool) -> SendResult<Outcome> {
    if dry_run {
        return Ok(preview(&plan, to));
    }
    let gewe = Gewe::from_env()?;
    let mut outbox = if plan.uploads.is_empty() {
        None
    } else {
        Some(Outbox::from_env()?)
    };
    let uploads = std::mem::take(&mut plan.uploads);
    let result = async {
        if let Some(outbox) = outbox.as_mut() {
            for upload in uploads {
                let field = upload.field;
                let url = outbox.put(upload).await?;
                plan.body.insert(field.to_string(), Value::String(url));
            }
        }
        gewe.post(plan.api, plan.body.clone()).await
    }
    .await;
    // GeWe has copied the media to the WeChat CDN by now; leftovers expire through the edge cron.
    if let Some(outbox) = &outbox {
        outbox.cleanup().await;
    }
    Ok(finish(&plan, to, &result?, &sent_log_path()))
}

fn preview(plan: &Plan, to: &Target) -> Outcome {
    let mut value = json!({
        "ok": true,
        "dry_run": true,
        "kind": plan.kind,
        "to": to.name,
        "to_wxid": to.wxid,
        "api": plan.api,
        "request": plan.body,
    });
    if let Value::Object(object) = &mut value {
        object.extend(plan.extra.clone());
    }
    let text = format!(
        "预演 {}{} → {}（{}）{} {}",
        label(plan.kind),
        plan.detail_suffix(),
        to.name,
        to.wxid,
        plan.api,
        Value::Object(plan.body.clone())
    );
    Outcome { value, text }
}

/// Build the receipt and append it to the sent log. Revoke answers carry no data, so ids fall
/// back to the request body.
fn finish(plan: &Plan, to: &Target, data: &Value, log_path: &Path) -> Outcome {
    let pick = |key: &str| {
        data.get(key)
            .filter(|value| !value.is_null())
            .or_else(|| plan.body.get(key))
            .cloned()
            .unwrap_or(Value::Null)
    };
    let new_msg_id = id_value(&pick("newMsgId"));
    let mut value = json!({
        "ok": true,
        "kind": plan.kind,
        "to": to.name,
        "to_wxid": to.wxid,
        "msg_id": pick("msgId"),
        "new_msg_id": new_msg_id,
        "create_time": number_value(pick("createTime")),
    });
    let mut record = Map::new();
    record.insert(
        "sent_at".to_string(),
        Value::String(chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)),
    );
    if let Value::Object(object) = &mut value {
        object.extend(plan.extra.clone());
        record.extend(object.clone());
    }
    record.remove("ok");
    let log_error = append_sent_record(log_path, &Value::Object(record)).err();
    let verb = if plan.kind == "revoke" {
        "已撤回".to_string()
    } else {
        format!("已发送 {}", label(plan.kind))
    };
    let mut text = format!(
        "{verb}{} → {}（{}）newMsgId={}",
        plan.detail_suffix(),
        to.name,
        to.wxid,
        new_msg_id.as_str().unwrap_or("未知")
    );
    if let Some(error) = log_error {
        let _ = write!(text, "；发送记录未写入：{error}");
        value["log_error"] = Value::String(error.to_string());
    }
    Outcome { value, text }
}

fn label(kind: &str) -> &'static str {
    match kind {
        "text" => "文字",
        "file" => "文件",
        "image" => "图片",
        "voice" => "语音",
        "video" => "视频",
        "emoji" => "表情",
        "link" => "链接",
        "card" => "名片",
        "miniapp" => "小程序",
        "appmsg" => "appmsg",
        "forward" => "转发",
        "revoke" => "撤回",
        _ => "消息",
    }
}

fn seconds_label(ms: u64) -> String {
    format!("{}.{} 秒", ms / 1000, (ms % 1000) / 100)
}

/// Literal ids skip memory resolution; everything else is a human name.
fn is_literal_id(value: &str) -> bool {
    let value = value.trim();
    !value.is_empty()
        && !value.chars().any(char::is_whitespace)
        && (looks_like_stable_wechat_id(value)
            || value == "filehelper"
            || value.ends_with("@openim"))
}

#[derive(Debug)]
struct Unresolved {
    message: String,
    candidates: Vec<Value>,
}

impl fmt::Display for Unresolved {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)?;
        if !self.candidates.is_empty() {
            let names = self
                .candidates
                .iter()
                .map(|item| {
                    format!(
                        "{}（{}）",
                        item["name"].as_str().unwrap_or_default(),
                        item["id"].as_str().unwrap_or_default()
                    )
                })
                .collect::<Vec<_>>()
                .join("、");
            write!(f, "。候选：{names}")?;
        }
        Ok(())
    }
}

impl Error for Unresolved {}

enum Pick<'a> {
    One(&'a IdentityMatch),
    Many(Vec<&'a IdentityMatch>),
    Missing,
}

fn display_name(item: &IdentityMatch) -> String {
    item.display_name
        .clone()
        .filter(|name| !name.trim().is_empty())
        .or_else(|| item.alias.clone())
        .unwrap_or_else(|| item.entity_id.clone())
}

fn is_exact(input: &str, item: &IdentityMatch) -> bool {
    item.entity_id == input.trim() || alias_matches(input, item)
}

/// The first tier with an exact name decides; two exact hits there are ambiguous. Without any
/// exact name, the message is only sent when a single candidate exists across all tiers.
fn pick_in_tiers<'a>(input: &str, tiers: &[Vec<&'a IdentityMatch>]) -> Pick<'a> {
    for tier in tiers {
        let exact = tier
            .iter()
            .copied()
            .filter(|item| is_exact(input, item))
            .collect::<Vec<_>>();
        match exact.len() {
            0 => {}
            1 => return Pick::One(exact[0]),
            _ => return Pick::Many(exact),
        }
    }
    let all = tiers.iter().flatten().copied().collect::<Vec<_>>();
    match all.len() {
        0 => Pick::Missing,
        1 => Pick::One(all[0]),
        _ => Pick::Many(all),
    }
}

/// An exact group name wins over a namesake contact, as in the read path. People are contacts,
/// plus room members that already have a private chat (only probed with `--dm`). With an explicit
/// `--dm`, room members seen only in groups form a last tier, so a named friend without chat
/// history is still reachable while an unflagged name never lands in a stranger's private chat.
fn pick_target<'a>(
    input: &str,
    candidates: &'a [IdentityMatch],
    private_ids: &[String],
    hint: Hint,
) -> Pick<'a> {
    let rooms = candidates
        .iter()
        .filter(|item| item.entity_type == "chatroom")
        .collect::<Vec<_>>();
    let people = candidates
        .iter()
        .filter(|item| {
            item.entity_type == "contact"
                || item.entity_type == "chatroom_member" && private_ids.contains(&item.entity_id)
        })
        .collect::<Vec<_>>();
    match hint {
        Hint::Any => pick_in_tiers(input, &[rooms, people]),
        Hint::Group => pick_in_tiers(input, &[rooms]),
        Hint::Dm => {
            let members = candidates
                .iter()
                .filter(|item| {
                    item.entity_type == "chatroom_member" && !private_ids.contains(&item.entity_id)
                })
                .collect::<Vec<_>>();
            pick_in_tiers(input, &[people, members])
        }
    }
}

fn unresolved(
    what: &str,
    input: &str,
    pick: Pick<'_>,
    fallback: &[IdentityMatch],
) -> Box<dyn Error> {
    let (message, items) = match pick {
        Pick::Many(items) => (
            format!(
                "{what}「{input}」有 {} 个候选，未发送；请改用 ID 或更精确的名字",
                items.len()
            ),
            items,
        ),
        Pick::One(_) | Pick::Missing => {
            let only_in_rooms = fallback
                .iter()
                .any(|item| item.entity_type == "chatroom_member" && is_exact(input, item));
            let hint = if only_in_rooms {
                "；此人只在群里出现过，确认是好友后加 --dm 或改用 ID"
            } else {
                ""
            };
            (
                format!("没有找到{what}「{input}」，未发送{hint}"),
                fallback.iter().collect(),
            )
        }
    };
    let candidates = items
        .into_iter()
        .take(SHOWN_CANDIDATES)
        .map(|item| json!({ "name": display_name(item), "id": item.entity_id, "type": item.entity_type }))
        .collect();
    Box::new(Unresolved {
        message,
        candidates,
    })
}

async fn resolve_target(
    client: &GeweSkillClient,
    input: &str,
    hint: Hint,
    what: &str,
) -> SendResult<Target> {
    let input = input.trim();
    if input.is_empty() {
        return Err(format!("{what}为空").into());
    }
    if is_literal_id(input) {
        let group = input.ends_with("@chatroom");
        if hint == Hint::Group && !group {
            return Err(format!("{what} {input} 不是群 ID，这里需要群").into());
        }
        if hint == Hint::Dm && group {
            return Err(format!("{what} {input} 是群 ID，这里需要个人").into());
        }
        return Ok(Target {
            wxid: input.to_string(),
            name: literal_name(client, input).await,
        });
    }
    let (candidates, private_ids) =
        conversation_candidates(client, input, 200, false, hint == Hint::Dm).await?;
    match pick_target(input, &candidates, &private_ids, hint) {
        Pick::One(item) => Ok(Target {
            wxid: item.entity_id.clone(),
            name: display_name(item),
        }),
        pick => Err(unresolved(what, input, pick, &candidates)),
    }
}

/// Display name for a literal id; memory being unreachable never blocks a literal send.
async fn literal_name(client: &GeweSkillClient, id: &str) -> String {
    if id == "filehelper" {
        return "文件传输助手".to_string();
    }
    client
        .resolve_identity(id, Some(20))
        .await
        .ok()
        .and_then(|response| {
            merge_identity_matches(response.items)
                .into_iter()
                .find(|item| item.entity_id == id)
        })
        .map_or_else(|| id.to_string(), |item| display_name(&item))
}

fn nonempty(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

async fn contact_nickname(client: &GeweSkillClient, wxid: &str) -> Option<String> {
    let profile = client.identity_profile(wxid, None).await.ok()?;
    nonempty(profile.contact?.nickname.as_deref())
}

/// Resolve one `--at` inside the room. The visible name is the member's group card or
/// nickname, never the sender's private remark.
async fn resolve_mention(
    client: &GeweSkillClient,
    room: &str,
    input: &str,
) -> SendResult<(String, String)> {
    let input = input.trim();
    let wxid = if is_literal_id(input) {
        input.to_string()
    } else {
        let response = client.resolve_identity(input, Some(50)).await?;
        let candidates = merge_identity_matches(response.items);
        let mut members = Vec::new();
        for item in candidates
            .iter()
            .filter(|item| item.entity_type != "chatroom")
            .take(20)
        {
            let listed = item.chatroom_id.as_deref() == Some(room)
                || item.chatroom_ids.iter().any(|id| id == room);
            let member = listed
                || client
                    .identity_profile(&item.entity_id, Some(room))
                    .await
                    .ok()
                    .and_then(|profile| profile.chatroom_member)
                    .is_some();
            if member {
                members.push(item);
            }
        }
        match pick_in_tiers(input, &[members]) {
            Pick::One(item) => item.entity_id.clone(),
            pick => return Err(unresolved("群成员", input, pick, &[])),
        }
    };
    let profile = client.identity_profile(&wxid, Some(room)).await.ok();
    let name = profile
        .as_ref()
        .and_then(|profile| profile.chatroom_member.as_ref())
        .and_then(|member| {
            nonempty(member.display_name.as_deref())
                .or_else(|| nonempty(member.nickname.as_deref()))
        })
        .or_else(|| {
            profile
                .as_ref()
                .and_then(|profile| profile.contact.as_ref())
                .and_then(|contact| nonempty(contact.nickname.as_deref()))
        })
        .unwrap_or_else(|| input.to_string());
    Ok((wxid, name))
}

async fn stored_message(client: &GeweSkillClient, key: &str) -> SendResult<NormalizedMessage> {
    client
        .message_context(key, Some(0), Some(0))
        .await?
        .anchor
        .ok_or_else(|| format!("记忆层里找不到消息 {key}").into())
}

/// The message XML without a group speaker prefix (`wxid:\n<msg>…`).
fn message_xml(message: &NormalizedMessage) -> Option<String> {
    if let Some(xml) = message
        .content_xml
        .as_deref()
        .filter(|xml| !xml.trim().is_empty())
    {
        return Some(xml.to_string());
    }
    let raw = message.raw_content.as_deref()?;
    let body = match raw.split_once(":\n") {
        Some((_, rest)) if rest.trim_start().starts_with('<') => rest,
        _ => raw,
    };
    body.trim_start().starts_with('<').then(|| body.to_string())
}

fn message_text(message: &NormalizedMessage) -> Option<String> {
    message
        .content_text
        .clone()
        .or_else(|| {
            let raw = message.raw_content.as_deref()?;
            let text = message
                .sender_wxid
                .as_deref()
                .and_then(|sender| raw.strip_prefix(&format!("{sender}:\n")))
                .unwrap_or(raw);
            Some(text.to_string())
        })
        .filter(|text| !text.trim().is_empty())
}

struct ForwardSpec {
    source: &'static str,
    api: &'static str,
    fields: Map<String, Value>,
    cover: Option<String>,
    needs_cover: bool,
}

/// Map a stored message to the GeWe forward call that reuses its CDN copy.
fn forward_spec(message: &NormalizedMessage) -> SendResult<ForwardSpec> {
    let xml = || {
        message_xml(message).ok_or_else(|| format!("消息 {} 没有可转发的 XML", message.message_key))
    };
    let mut fields = Map::new();
    let (source, api) = match &message.kind {
        NormalizedKind::Image => ("image", "forwardImage"),
        NormalizedKind::File => ("file", "forwardFile"),
        NormalizedKind::Video => ("video", "forwardVideo"),
        NormalizedKind::Link => ("link", "forwardUrl"),
        NormalizedKind::MiniProgram => ("miniapp", "forwardMiniApp"),
        NormalizedKind::Text => {
            let text = message_text(message).ok_or("这条文字消息没有内容")?;
            fields.insert("content".to_string(), Value::String(text));
            return Ok(ForwardSpec {
                source: "text",
                api: "postText",
                fields,
                cover: None,
                needs_cover: false,
            });
        }
        NormalizedKind::Emoji => {
            let (md5, size) = parse_emoji(&xml()?).ok_or("这条表情消息里没有 md5 与大小")?;
            fields.insert("emojiMd5".to_string(), Value::String(md5));
            fields.insert("emojiSize".to_string(), Value::from(size));
            return Ok(ForwardSpec {
                source: "emoji",
                api: "postEmoji",
                fields,
                cover: None,
                needs_cover: false,
            });
        }
        NormalizedKind::FileNotice => {
            return Err("这是文件上传通知，文件本体还没到，无法转发".into());
        }
        kind => {
            return Err(format!(
                "暂不支持转发这类消息（{kind:?}）；appmsg 可用 send appmsg 发送原始节点"
            )
            .into());
        }
    };
    let xml = xml()?;
    let needs_cover = source == "miniapp";
    let cover = if needs_cover {
        miniapp_cover(&xml)
    } else {
        None
    };
    fields.insert("xml".to_string(), Value::String(xml));
    Ok(ForwardSpec {
        source,
        api,
        fields,
        cover,
        needs_cover,
    })
}

fn decode_xml_entities(text: &str) -> String {
    text.replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

fn miniapp_cover(xml: &str) -> Option<String> {
    ["thumburl", "tpthumburl"]
        .into_iter()
        .filter_map(|tag| extract_tag(xml, tag))
        .map(|value| decode_xml_entities(&value))
        .find(|value| is_http_url(value))
}

fn xml_attr(tag: &str, name: &str) -> Option<String> {
    let pattern = format!(
        r#"(?i)(?:^|\s){}\s*=\s*(?:"([^"]*)"|'([^']*)')"#,
        regex::escape(name)
    );
    let captures = Regex::new(&pattern).ok()?.captures(tag)?;
    captures
        .get(1)
        .or_else(|| captures.get(2))
        .map(|value| value.as_str().to_string())
}

/// md5 and byte length of the sticker in an emoji message.
fn parse_emoji(xml: &str) -> Option<(String, u64)> {
    let tag = EMOJI_TAG.find(xml)?.as_str();
    let md5 = xml_attr(tag, "md5")?.to_ascii_lowercase();
    let size = xml_attr(tag, "len")?.trim().parse().ok()?;
    (is_md5(&md5) && size > 0).then_some((md5, size))
}

fn is_md5(value: &str) -> bool {
    value.len() == 32 && value.chars().all(|c| c.is_ascii_hexdigit())
}

fn id_value(value: &Value) -> Value {
    match value {
        Value::Number(number) => Value::String(number.to_string()),
        Value::String(text) if !text.is_empty() => value.clone(),
        _ => Value::Null,
    }
}

fn id_text(value: &Value) -> String {
    match value {
        Value::Number(number) => number.to_string(),
        Value::String(text) => text.clone(),
        _ => String::new(),
    }
}

fn number_value(value: Value) -> Value {
    match &value {
        Value::String(text) => text.parse::<i64>().map_or(value.clone(), Value::from),
        _ => value,
    }
}

struct Input {
    bytes: Vec<u8>,
    name: Option<String>,
}

fn read_input(value: &str) -> SendResult<Input> {
    let (bytes, name) = if value == "-" {
        let mut bytes = Vec::new();
        std::io::stdin()
            .lock()
            .read_to_end(&mut bytes)
            .map_err(|error| format!("读取 stdin 失败：{error}"))?;
        (bytes, None)
    } else {
        let path = Path::new(value);
        let bytes = fs::read(path).map_err(|error| format!("读取 {value} 失败：{error}"))?;
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned());
        (bytes, name)
    };
    if bytes.is_empty() {
        return Err("输入内容为空".into());
    }
    Ok(Input { bytes, name })
}

fn is_http_url(value: &str) -> bool {
    let value = value.trim().to_ascii_lowercase();
    value.starts_with("http://") || value.starts_with("https://")
}

/// A thumbnail or cover argument: URLs pass through, paths are staged.
fn media_arg(value: &str, fallback_name: &str, flag: &str) -> SendResult<Media> {
    if is_http_url(value) {
        return Ok(Media::Url(value.trim().to_string()));
    }
    if value == "-" {
        return Err(format!("{flag} 不能读 stdin，请给 http(s) URL 或文件路径").into());
    }
    let input = read_input(value)?;
    let name = input.name.unwrap_or_else(|| fallback_name.to_string());
    let content_type = content_type_for(&input.bytes, &name);
    Ok(Media::Upload {
        name,
        content_type,
        bytes: input.bytes,
    })
}

/// Magic bytes first, then a short extension list. Unknown types (HTML included) stay
/// `application/octet-stream` so the outbox never serves active content.
fn content_type_for(bytes: &[u8], name: &str) -> String {
    if let Some(mime) = detect_mime(bytes) {
        return mime.to_string();
    }
    let extension = Path::new(name)
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    match extension.as_str() {
        "mp4" | "m4v" => "video/mp4",
        "mov" => "video/quicktime",
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "pdf" => "application/pdf",
        "txt" | "md" | "csv" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
    .to_string()
}

fn image_extension(mime: &str) -> &'static str {
    match mime {
        "image/png" => "png",
        "image/gif" => "gif",
        "image/webp" => "webp",
        _ => "jpg",
    }
}

fn is_silk(bytes: &[u8]) -> bool {
    bytes.starts_with(b"#!SILK_V3") || bytes.starts_with(b"\x02#!SILK_V3")
}

/// Each SILK packet carries 20 ms: count the u16-length-prefixed packets after the header.
fn silk_duration_ms(bytes: &[u8]) -> Option<u64> {
    let mut offset = if bytes.first() == Some(&0x02) { 10 } else { 9 };
    let mut packets = 0_u64;
    while let Some(length) = bytes.get(offset..offset + 2) {
        let length = usize::from(u16::from_le_bytes([length[0], length[1]]));
        if length == 0xFFFF {
            break;
        }
        offset += 2 + length;
        if offset > bytes.len() {
            break;
        }
        packets += 1;
    }
    (packets > 0).then_some(packets * 20)
}

/// Duration of mono s16le PCM, rounded up to whole milliseconds.
fn pcm_duration_ms(length: u64, sample_rate: u64) -> u64 {
    (length / 2).saturating_mul(1000).div_ceil(sample_rate)
}

/// ffprobe prints seconds such as `15.023000`; round up, at least one second.
fn parse_probe_seconds(text: &str) -> Option<u64> {
    let line = text.lines().map(str::trim).find(|line| !line.is_empty())?;
    let (whole, fraction) = line.split_once('.').unwrap_or((line, ""));
    let whole: u64 = whole.parse().ok()?;
    if !fraction.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let round_up = fraction.chars().any(|c| c != '0');
    Some((whole + u64::from(round_up)).max(1))
}

fn os_args<const N: usize>(items: [&str; N]) -> Vec<OsString> {
    items.into_iter().map(OsString::from).collect()
}

fn tool(env_name: &str, default: &str) -> String {
    env_first(&[env_name]).unwrap_or_else(|| default.to_string())
}

fn run_tool(program: &str, args: &[OsString]) -> SendResult<Vec<u8>> {
    let output = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                format!("找不到 {program}，请先安装或用环境变量指定路径")
            } else {
                format!("无法运行 {program}：{error}")
            }
        })?;
    if output.status.success() {
        Ok(output.stdout)
    } else {
        Err(format!(
            "{program} 失败（{}）：{}",
            output.status,
            stderr_tail(&output.stderr)
        )
        .into())
    }
}

/// The last part of a tool's stderr on one line; rust-silk floods it with `\r` progress.
fn stderr_tail(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let flat = text
        .split(['\r', '\n'])
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let chars = flat.chars().collect::<Vec<_>>();
    if chars.len() > 240 {
        format!("…{}", chars[chars.len() - 240..].iter().collect::<String>())
    } else {
        flat
    }
}

/// Private scratch directory for media conversion, removed on drop.
struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> std::io::Result<Self> {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos());
        let path =
            std::env::temp_dir().join(format!("gewe-send-{tag}-{}-{nanos}", std::process::id()));
        private_dir_builder().create(&path)?;
        Ok(Self(path))
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }

    fn write(&self, name: &str, bytes: &[u8]) -> std::io::Result<PathBuf> {
        let path = self.path(name);
        fs::write(&path, bytes)?;
        Ok(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(unix)]
fn private_dir_builder() -> fs::DirBuilder {
    use std::os::unix::fs::DirBuilderExt;
    let mut builder = fs::DirBuilder::new();
    builder.mode(0o700);
    builder
}

#[cfg(not(unix))]
fn private_dir_builder() -> fs::DirBuilder {
    fs::DirBuilder::new()
}

#[cfg(unix)]
fn private_append_options() -> fs::OpenOptions {
    use std::os::unix::fs::OpenOptionsExt;
    let mut options = fs::OpenOptions::new();
    options.create(true).append(true).mode(0o600);
    options
}

#[cfg(not(unix))]
fn private_append_options() -> fs::OpenOptions {
    let mut options = fs::OpenOptions::new();
    options.create(true).append(true);
    options
}

/// SILK passes through; other audio becomes 24 kHz mono PCM, then Tencent SILK.
fn prepare_voice(
    bytes: Vec<u8>,
    duration_ms: Option<u64>,
    truncate: bool,
) -> SendResult<(Vec<u8>, u64)> {
    if is_silk(&bytes) {
        let ms = duration_ms
            .or_else(|| silk_duration_ms(&bytes))
            .filter(|ms| *ms > 0)
            .ok_or("估不出 SILK 时长，请加 --duration-ms")?;
        if ms > VOICE_LIMIT_MS {
            return Err(format!(
                "语音 {} 超过 60 秒；SILK 不能直接截断，请改传原始音频并加 --truncate",
                seconds_label(ms)
            )
            .into());
        }
        return Ok((bytes, ms));
    }
    let scratch = Scratch::new("voice")?;
    let input = scratch.write("input", &bytes)?;
    let pcm = scratch.path("voice.pcm");
    let mut ffmpeg = os_args(["-hide_banner", "-loglevel", "error", "-nostdin", "-y", "-i"]);
    ffmpeg.push(input.into_os_string());
    if truncate {
        ffmpeg.extend(os_args(["-t", "60"]));
    }
    ffmpeg.extend(os_args([
        "-vn",
        "-ac",
        "1",
        "-ar",
        "24000",
        "-f",
        "s16le",
        "-acodec",
        "pcm_s16le",
    ]));
    ffmpeg.push(pcm.clone().into_os_string());
    run_tool(&tool("GEWE_SKILL_FFMPEG_BIN", "ffmpeg"), &ffmpeg)?;
    let ms = pcm_duration_ms(fs::metadata(&pcm)?.len(), SILK_SAMPLE_RATE);
    if ms == 0 {
        return Err("音频解码后没有声音数据".into());
    }
    if ms > VOICE_LIMIT_MS && !truncate {
        return Err(format!(
            "语音 {} 超过 60 秒；加 --truncate 只发前 60 秒",
            seconds_label(ms)
        )
        .into());
    }
    let silk = scratch.path("voice.silk");
    let mut encode = os_args(["encode", "-i"]);
    encode.push(pcm.into_os_string());
    encode.push("-o".into());
    encode.push(silk.clone().into_os_string());
    encode.extend(os_args(["--sample-rate", "24000", "--tencent"]));
    run_tool(&tool("GEWE_SKILL_SILK_BIN", "rust-silk"), &encode)?;
    let encoded = fs::read(&silk)?;
    if !is_silk(&encoded) {
        return Err("rust-silk 的输出不是 SILK".into());
    }
    Ok((encoded, ms.min(VOICE_LIMIT_MS)))
}

/// Video duration in whole seconds, plus a generated thumbnail when none was given.
fn prepare_video(bytes: &[u8], want_thumb: bool) -> SendResult<(u64, Option<Vec<u8>>)> {
    let scratch = Scratch::new("video")?;
    let input = scratch.write("input", bytes)?;
    let mut probe = os_args([
        "-v",
        "error",
        "-show_entries",
        "format=duration",
        "-of",
        "default=noprint_wrappers=1:nokey=1",
    ]);
    probe.push(input.clone().into_os_string());
    let output = run_tool(&tool("GEWE_SKILL_FFPROBE_BIN", "ffprobe"), &probe)?;
    let seconds = parse_probe_seconds(&String::from_utf8_lossy(&output))
        .ok_or("ffprobe 读不出视频时长，请确认文件是视频")?;
    let thumb = if want_thumb {
        Some(video_thumbnail(&scratch, &input, seconds)?)
    } else {
        None
    };
    Ok((seconds, thumb))
}

/// One PNG frame with the long side at most 480 px; GeWe's postVideo rejects JPEG thumbnails
/// (checked 2026-10-27). Half a second in skips the black first frame many encoders emit; very
/// short clips use the first frame.
fn video_thumbnail(scratch: &Scratch, input: &Path, seconds: u64) -> SendResult<Vec<u8>> {
    let output = scratch.path("thumb.png");
    let offsets: &[&str] = if seconds >= 2 { &["0.5", "0"] } else { &["0"] };
    let mut last_error = None;
    for offset in offsets {
        let _ = fs::remove_file(&output);
        let mut ffmpeg = os_args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-nostdin",
            "-y",
            "-ss",
            offset,
            "-i",
        ]);
        ffmpeg.push(input.as_os_str().to_owned());
        ffmpeg.extend(os_args([
            "-frames:v",
            "1",
            "-vf",
            "scale=w='min(480,iw)':h='min(480,ih)':force_original_aspect_ratio=decrease",
        ]));
        ffmpeg.push(output.clone().into_os_string());
        match run_tool(&tool("GEWE_SKILL_FFMPEG_BIN", "ffmpeg"), &ffmpeg) {
            Ok(_) => {
                if let Some(bytes) = fs::read(&output).ok().filter(|bytes| !bytes.is_empty()) {
                    return Ok(bytes);
                }
            }
            Err(error) => last_error = Some(error),
        }
    }
    Err(last_error.unwrap_or_else(|| "ffmpeg 没截出缩略图，请用 --thumb 指定".into()))
}

fn env_first(names: &[&str]) -> Option<String> {
    names.iter().find_map(|name| {
        std::env::var(name)
            .ok()
            .filter(|value| !value.trim().is_empty())
    })
}

fn excerpt(text: &str) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() > 200 {
        format!("{}…", flat.chars().take(200).collect::<String>())
    } else {
        flat
    }
}

/// Direct GeWe calls, written like the memory service's `gewe_post`.
struct Gewe {
    http: reqwest::Client,
    base_url: String,
    token: String,
    app_id: String,
}

impl Gewe {
    fn from_env() -> SendResult<Self> {
        let token = env_first(&["GEWE_SKILL_GEWE_TOKEN", "GEWE_TOKEN"])
            .ok_or("缺少 GEWE_SKILL_GEWE_TOKEN，无法调用 GeWe")?;
        let app_id = env_first(&["GEWE_SKILL_GEWE_APP_ID", "GEWE_APP_ID", "APP_ID"])
            .ok_or("缺少 GEWE_SKILL_GEWE_APP_ID，无法调用 GeWe")?;
        let base_url = env_first(&["GEWE_SKILL_GEWE_BASE_URL", "GEWE_API_BASE_URL"])
            .unwrap_or_else(|| "http://api.geweapi.com".to_string());
        let http = reqwest::Client::builder()
            .timeout(Duration::from_mins(5))
            .build()?;
        Ok(Self {
            http,
            base_url,
            token,
            app_id,
        })
    }

    async fn post(&self, api: &str, mut body: Map<String, Value>) -> SendResult<Value> {
        body.insert("appId".to_string(), Value::String(self.app_id.clone()));
        let url = format!("{}{API_PREFIX}{api}", self.base_url.trim_end_matches('/'));
        let response = self
            .http
            .post(url)
            .header("X-GEWE-TOKEN", &self.token)
            .json(&body)
            .send()
            .await
            .map_err(|error| {
                if error.is_timeout() {
                    "GeWe 超时未答复，消息可能已经发出；先查看会话再决定是否重发".to_string()
                } else {
                    format!("调用 GeWe 失败：{error}")
                }
            })?;
        let status = response.status();
        let text = response
            .text()
            .await
            .map_err(|error| format!("读取 GeWe 响应失败，消息可能已经发出：{error}"))?;
        let value: Value = serde_json::from_str(&text)
            .map_err(|_| format!("GeWe 返回 HTTP {status}，内容不是 JSON：{}", excerpt(&text)))?;
        if value["ret"].as_i64() != Some(200) {
            let message = value["msg"]
                .as_str()
                .map_or_else(|| excerpt(&text), excerpt);
            return Err(format!("GeWe 未受理（ret={}）：{message}", value["ret"]).into());
        }
        Ok(value.get("data").cloned().unwrap_or(Value::Null))
    }
}

/// Edge outbox staging (`PUT /admin/outbox`), remembering keys for cleanup.
struct Outbox {
    http: reqwest::Client,
    edge_url: String,
    admin_token: String,
    keys: Vec<String>,
}

impl Outbox {
    fn from_env() -> SendResult<Self> {
        let admin_token = env_first(&["GEWE_SKILL_EDGE_ADMIN_TOKEN"])
            .ok_or("缺少 GEWE_SKILL_EDGE_ADMIN_TOKEN，无法暂存媒体")?;
        let edge_url = env_first(&["GEWE_SKILL_EDGE_URL"])
            .unwrap_or_else(|| "https://gewe-agent.wangnov-ai.com".to_string());
        let http = reqwest::Client::builder()
            .timeout(Duration::from_mins(5))
            .build()?;
        Ok(Self {
            http,
            edge_url,
            admin_token,
            keys: Vec::new(),
        })
    }

    async fn put(&mut self, upload: Upload) -> SendResult<String> {
        let url = edge_admin_url(
            &self.edge_url,
            "/admin/outbox",
            vec![
                ("name", Some(upload.name)),
                ("ttl", Some(OUTBOX_TTL_SECONDS.to_string())),
            ],
        )?;
        let response = self
            .http
            .put(url)
            .bearer_auth(&self.admin_token)
            .header(reqwest::header::CONTENT_TYPE, upload.content_type)
            .body(upload.bytes)
            .send()
            .await
            .map_err(|error| format!("暂存到 edge 失败：{error}"))?;
        let status = response.status();
        let value: Value = response.json().await.unwrap_or(Value::Null);
        if let (true, Some(key), Some(url)) = (
            status.is_success(),
            value["key"].as_str(),
            value["url"].as_str(),
        ) {
            self.keys.push(key.to_string());
            return Ok(url.to_string());
        }
        Err(match status.as_u16() {
            401 => "edge 拒绝了管理 token（GEWE_SKILL_EDGE_ADMIN_TOKEN）".to_string(),
            404 | 405 => "edge 还没有 /admin/outbox，请先部署新版 edge".to_string(),
            413 => format!("文件超过 edge 上限 {} 字节", value["max_bytes"]),
            _ => format!("暂存到 edge 失败：HTTP {status} {}", value["error"]),
        }
        .into())
    }

    async fn cleanup(&self) {
        for key in &self.keys {
            let Ok(url) = edge_admin_url(
                &self.edge_url,
                "/admin/outbox",
                vec![("key", Some(key.clone()))],
            ) else {
                continue;
            };
            let _ = self
                .http
                .delete(url)
                .bearer_auth(&self.admin_token)
                .timeout(Duration::from_secs(15))
                .send()
                .await;
        }
    }
}

/// `GEWE_SKILL_SENT_LOG`, else `sent.jsonl` next to the edge sync cursor.
fn sent_log_path() -> PathBuf {
    if let Some(path) = env_first(&["GEWE_SKILL_SENT_LOG"]) {
        return PathBuf::from(path);
    }
    let cursor = env_first(&["GEWE_SKILL_SYNC_CURSOR_FILE"])
        .unwrap_or_else(|| "/opt/gewe-skill-memory/data/edge-sync.cursor".to_string());
    Path::new(&cursor)
        .parent()
        .map_or_else(|| PathBuf::from("sent.jsonl"), |dir| dir.join("sent.jsonl"))
}

fn append_sent_record(path: &Path, record: &Value) -> std::io::Result<()> {
    if let Some(parent) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    let mut line = serde_json::to_string(record)?;
    line.push('\n');
    private_append_options()
        .open(path)?
        .write_all(line.as_bytes())
}

/// Records from the last `max_bytes` of the log; a line cut by the window is skipped.
fn read_sent_records(path: &Path, max_bytes: u64) -> std::io::Result<Vec<Value>> {
    let mut file = fs::File::open(path)?;
    let start = file.metadata()?.len().saturating_sub(max_bytes);
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let text = String::from_utf8_lossy(&bytes);
    let mut lines = text.lines();
    if start > 0 {
        lines.next();
    }
    Ok(lines
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(Value::is_object)
        .collect())
}

/// The newest sent message, unless it was already revoked.
fn last_revocable(records: &[Value]) -> Result<&Value, String> {
    let revoked = records
        .iter()
        .filter(|record| record["kind"] == "revoke")
        .filter_map(|record| record["new_msg_id"].as_str())
        .collect::<HashSet<_>>();
    let last = records
        .iter()
        .rev()
        .find(|record| record["kind"] != "revoke")
        .ok_or("发送记录里没有可撤回的消息")?;
    let id = last["new_msg_id"].as_str().unwrap_or_default();
    if id.is_empty() {
        return Err("最近一条发送记录缺少 newMsgId，无法撤回".to_string());
    }
    if revoked.contains(id) {
        return Err(format!(
            "最近一条发送（newMsgId={id}）已撤回；更早的消息请用 --msg-id、--new-msg-id、--create-time、--to 指定"
        ));
    }
    Ok(last)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use gewe_skill_types::SchemaVersion;

    fn candidate(entity_type: &str, id: &str, name: &str) -> IdentityMatch {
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

    fn picked(pick: Pick<'_>) -> Result<String, usize> {
        match pick {
            Pick::One(item) => Ok(item.entity_id.clone()),
            Pick::Many(items) => Err(items.len()),
            Pick::Missing => Err(0),
        }
    }

    fn target(wxid: &str, name: &str) -> Target {
        Target {
            wxid: wxid.to_string(),
            name: name.to_string(),
        }
    }

    fn message(kind: NormalizedKind, xml: Option<&str>, text: Option<&str>) -> NormalizedMessage {
        NormalizedMessage {
            message_key: "v1:test-app:1".to_string(),
            schema_version: SchemaVersion::V1,
            appid: "test-app".to_string(),
            account_wxid: Some("wxid_test_account".to_string()),
            kind,
            type_name: None,
            msg_id: None,
            new_msg_id: None,
            msg_type: None,
            appmsg_type: None,
            from_user: None,
            to_user: None,
            conversation_id: None,
            sender_wxid: None,
            is_group: false,
            is_outgoing: false,
            wechat_created_at: None,
            received_at: "2026-10-27T00:00:00Z".to_string(),
            content_text: text.map(str::to_string),
            content_xml: xml.map(str::to_string),
            push_content: None,
            msg_source: None,
            raw_content: None,
        }
    }

    fn scratch_file(name: &str) -> (Scratch, PathBuf) {
        let scratch = Scratch::new("test").unwrap();
        let path = scratch.path(name);
        (scratch, path)
    }

    #[test]
    fn literal_ids_skip_resolution_and_names_do_not() {
        for id in [
            "wxid_test_friend",
            "gh_test_account",
            "filehelper",
            "12345@chatroom",
            "16880000@openim",
            " wxid_test_friend ",
        ] {
            assert!(is_literal_id(id), "{id}");
        }
        for name in ["测试好友", "wxid test", "", "file helper"] {
            assert!(!is_literal_id(name), "{name}");
        }
    }

    #[test]
    fn silk_header_and_packet_duration() {
        let mut bytes = b"\x02#!SILK_V3".to_vec();
        for size in [3_u16, 0, 5] {
            bytes.extend(size.to_le_bytes());
            bytes.extend(std::iter::repeat_n(7_u8, usize::from(size)));
        }
        assert!(is_silk(&bytes));
        assert_eq!(silk_duration_ms(&bytes), Some(60));
        let mut plain = b"#!SILK_V3".to_vec();
        plain.extend(4_u16.to_le_bytes());
        plain.extend([1, 2, 3, 4]);
        plain.extend(0xFFFF_u16.to_le_bytes());
        assert!(is_silk(&plain));
        assert_eq!(silk_duration_ms(&plain), Some(20));
        // A packet cut short at the end is not counted.
        plain.truncate(plain.len() - 2);
        plain.extend(9_u16.to_le_bytes());
        plain.extend([1, 2]);
        assert_eq!(silk_duration_ms(&plain), Some(20));
        assert!(!is_silk(b"ID3\x04 mp3 data"));
        assert_eq!(silk_duration_ms(b"#!SILK_V3"), None);
    }

    #[test]
    fn pcm_and_probe_durations_round_up() {
        assert_eq!(pcm_duration_ms(48_000, SILK_SAMPLE_RATE), 1000);
        assert_eq!(pcm_duration_ms(48_001, SILK_SAMPLE_RATE), 1000);
        assert_eq!(pcm_duration_ms(48_002, SILK_SAMPLE_RATE), 1001);
        assert_eq!(pcm_duration_ms(2_880_000, SILK_SAMPLE_RATE), 60_000);
        assert_eq!(pcm_duration_ms(0, SILK_SAMPLE_RATE), 0);
        assert_eq!(parse_probe_seconds("15.023000\n"), Some(16));
        assert_eq!(parse_probe_seconds("15.000000"), Some(15));
        assert_eq!(parse_probe_seconds("0.2"), Some(1));
        assert_eq!(parse_probe_seconds("7"), Some(7));
        assert_eq!(parse_probe_seconds("N/A"), None);
        assert_eq!(parse_probe_seconds(""), None);
        assert_eq!(seconds_label(3_250), "3.2 秒");
    }

    #[test]
    fn emoji_xml_yields_md5_and_length_not_the_android_copies() {
        let xml = r#"<msg><emoji fromusername="wxid_test_a" androidmd5="ffffffffffffffffffffffffffffffff" androidlen="1" md5="EAA4D4BAEB3FA874D00D97CF00000000" len="22058" cdnurl="http://example.test/e"></emoji><gameext type="0" content="0"></gameext></msg>"#;
        assert_eq!(
            parse_emoji(xml),
            Some(("eaa4d4baeb3fa874d00d97cf00000000".to_string(), 22058))
        );
        assert_eq!(parse_emoji("<msg><emoji md5='bad' len='1'/></msg>"), None);
        assert_eq!(
            parse_emoji("<msg><img md5=\"eaa4d4baeb3fa874d00d97cf00000000\" len=\"3\"/></msg>"),
            None
        );
    }

    #[test]
    fn forward_maps_each_stored_type_to_its_gewe_call() {
        let file_xml = "<?xml version=\"1.0\"?>\n<msg><appmsg appid=\"\" sdkver=\"0\"><title>a.deb</title><type>6</type><appattach><totallen>3</totallen></appattach></appmsg></msg>";
        for (kind, xml, api) in [
            (
                NormalizedKind::Image,
                "<msg><img aeskey=\"fake\" /></msg>",
                "forwardImage",
            ),
            (NormalizedKind::File, file_xml, "forwardFile"),
            (
                NormalizedKind::Video,
                "<msg><videomsg aeskey=\"fake\" playlength=\"3\" /></msg>",
                "forwardVideo",
            ),
            (
                NormalizedKind::Link,
                "<msg><appmsg><type>5</type><url>http://example.test</url></appmsg></msg>",
                "forwardUrl",
            ),
        ] {
            let spec = forward_spec(&message(kind, Some(xml), None)).unwrap();
            assert_eq!(spec.api, api);
            assert_eq!(spec.fields["xml"], xml);
            assert!(!spec.needs_cover);
        }

        let mini = "<msg><appmsg><type>33</type><thumburl /><appattach><tpthumburl><![CDATA[https://example.test/c?a=1&b=2]]></tpthumburl></appattach></appmsg></msg>";
        let spec = forward_spec(&message(NormalizedKind::MiniProgram, Some(mini), None)).unwrap();
        assert_eq!(spec.api, "forwardMiniApp");
        assert!(spec.needs_cover);
        assert_eq!(
            spec.cover.as_deref(),
            Some("https://example.test/c?a=1&b=2")
        );
        let mini = "<msg><appmsg><type>33</type><thumburl>https://example.test/t?a=1&amp;b=2</thumburl></appmsg></msg>";
        assert_eq!(
            forward_spec(&message(NormalizedKind::MiniProgram, Some(mini), None))
                .unwrap()
                .cover
                .as_deref(),
            Some("https://example.test/t?a=1&b=2")
        );
        let bare = "<msg><appmsg><type>33</type><appattach><cdnthumburl>3057020100</cdnthumburl></appattach></appmsg></msg>";
        assert_eq!(
            forward_spec(&message(NormalizedKind::MiniProgram, Some(bare), None))
                .unwrap()
                .cover,
            None
        );

        let text = forward_spec(&message(NormalizedKind::Text, None, Some("原文"))).unwrap();
        assert_eq!(
            (text.api, text.fields["content"].as_str()),
            ("postText", Some("原文"))
        );
        let emoji = forward_spec(&message(
            NormalizedKind::Emoji,
            Some("<msg><emoji md5=\"0123456789abcdef0123456789abcdef\" len=\"9\" /></msg>"),
            None,
        ))
        .unwrap();
        assert_eq!(emoji.api, "postEmoji");
        assert_eq!(emoji.fields["emojiSize"], 9);
        assert!(forward_spec(&message(NormalizedKind::Quote, Some("<msg/>"), None)).is_err());
        assert!(forward_spec(&message(NormalizedKind::FileNotice, Some("<msg/>"), None)).is_err());
    }

    #[test]
    fn group_prefix_is_stripped_from_raw_xml_and_text() {
        let mut item = message(NormalizedKind::Image, None, None);
        item.raw_content =
            Some("wxid_test_speaker:\n<msg><img aeskey=\"fake\" /></msg>".to_string());
        assert_eq!(
            message_xml(&item).as_deref(),
            Some("<msg><img aeskey=\"fake\" /></msg>")
        );
        let mut item = message(NormalizedKind::Text, None, None);
        item.sender_wxid = Some("wxid_test_speaker".to_string());
        item.raw_content = Some("wxid_test_speaker:\n群里的话".to_string());
        assert_eq!(message_text(&item).as_deref(), Some("群里的话"));
    }

    #[test]
    fn sent_log_round_trip_and_revoke_selection() {
        let (_scratch, path) = scratch_file("nested/sent.jsonl");
        let plan = file_plan(
            &target("wxid_test_friend", "测试好友"),
            "a.docx",
            b"PK\x03\x04x".to_vec(),
        );
        let data = json!({"toWxid": "wxid_test_friend", "createTime": 1_703_841_225, "msgId": 769_523_509, "newMsgId": 4_399_037_329_770_756_000_u64, "type": 6});
        let outcome = finish(&plan, &target("wxid_test_friend", "测试好友"), &data, &path);
        assert_eq!(outcome.value["new_msg_id"], "4399037329770756000");
        assert_eq!(outcome.value["msg_id"], 769_523_509);
        assert_eq!(outcome.value["name"], "a.docx");
        assert_eq!(outcome.value["bytes"], 5);
        assert!(outcome
            .text
            .starts_with("已发送 文件 a.docx → 测试好友（wxid_test_friend）newMsgId=4399"));

        let text = text_plan(
            &target("wxid_test_friend", "测试好友"),
            "不应写入记录的正文",
            &[],
            false,
        );
        finish(
            &text,
            &target("wxid_test_friend", "测试好友"),
            &json!({"msgId": 0, "newMsgId": 11, "createTime": 0}),
            &path,
        );
        let log = fs::read_to_string(&path).unwrap();
        assert!(!log.contains("不应写入记录的正文"));
        let records = read_sent_records(&path, SENT_LOG_TAIL_BYTES).unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(records[1]["text_len"], 9);
        assert!(records[1]["sent_at"].as_str().is_some());
        assert!(records[0].get("ok").is_none());
        assert_eq!(last_revocable(&records).unwrap()["new_msg_id"], "11");

        let revoke = Plan::new(
            "revoke",
            "revokeMsg",
            &target("wxid_test_friend", "测试好友"),
        )
        .field("msgId", "0")
        .field("newMsgId", "11")
        .field("createTime", "1703841225");
        let outcome = finish(
            &revoke,
            &target("wxid_test_friend", "测试好友"),
            &Value::Null,
            &path,
        );
        assert_eq!(outcome.value["new_msg_id"], "11");
        assert_eq!(outcome.value["create_time"], 1_703_841_225);
        let records = read_sent_records(&path, SENT_LOG_TAIL_BYTES).unwrap();
        assert!(last_revocable(&records).unwrap_err().contains("已撤回"));
        // A window that starts mid-line drops the partial line and keeps the rest.
        let last_line = fs::read_to_string(&path)
            .unwrap()
            .lines()
            .last()
            .unwrap()
            .len() as u64;
        let tail = read_sent_records(&path, last_line + 10).unwrap();
        assert_eq!(tail.len(), 1);
        assert_eq!(tail[0]["kind"], "revoke");
    }

    #[test]
    fn text_mentions_prepend_missing_names_and_fill_ats() {
        let room = target("test_group@chatroom", "测试群");
        let mentions = vec![
            ("wxid_test_a".to_string(), "甲".to_string()),
            ("wxid_test_b".to_string(), "乙".to_string()),
        ];
        let plan = text_plan(&room, "@乙 下午开会", &mentions, false);
        assert_eq!(plan.body["content"], "@甲 @乙 下午开会");
        assert_eq!(plan.body["ats"], "wxid_test_a,wxid_test_b");
        assert_eq!(plan.body["toWxid"], "test_group@chatroom");
        let plan = text_plan(&room, "通知", &[], true);
        assert_eq!(plan.body["content"], "@所有人 通知");
        assert_eq!(plan.body["ats"], "notify@all");
        let plan = text_plan(&target("wxid_test_friend", "测试好友"), "你好", &[], false);
        assert!(plan.body.get("ats").is_none());
        assert_eq!(plan.extra["text_len"], 2);
    }

    #[test]
    fn dry_run_body_marks_staged_urls_and_never_carries_app_id() {
        let to = target("wxid_test_friend", "测试好友");
        let plan = file_plan(&to, "周报.docx", b"PK\x03\x04data".to_vec());
        assert_eq!(plan.uploads.len(), 1);
        assert_eq!(plan.uploads[0].content_type, "application/zip");
        let outcome = preview(&plan, &to);
        assert_eq!(outcome.value["dry_run"], true);
        assert_eq!(outcome.value["api"], "postFile");
        assert_eq!(
            outcome.value["request"],
            json!({"fileName": "周报.docx", "fileUrl": STAGED, "toWxid": "wxid_test_friend"})
        );
        assert!(outcome
            .text
            .starts_with("预演 文件 周报.docx → 测试好友（wxid_test_friend）postFile "));
        let voice = voice_plan(&to, b"\x02#!SILK_V3".to_vec(), 3_200);
        assert_eq!(voice.body["voiceDuration"], 3_200);
        assert_eq!(voice.body["voiceUrl"], STAGED);
        let url = image_plan(&to, "https://example.test/a.png").unwrap();
        assert_eq!(url.body["imgUrl"], "https://example.test/a.png");
        assert!(url.uploads.is_empty());
        assert_eq!(
            content_type_for(b"<html>", "a.html"),
            "application/octet-stream"
        );
        assert_eq!(content_type_for(b"plain", "a.MOV"), "video/quicktime");
    }

    #[test]
    fn recipient_must_be_unique_with_exact_groups_first() {
        let friend = candidate("contact", "wxid_test_friend", "测试群");
        let room = candidate("chatroom", "test_group@chatroom", "测试群");
        let candidates = vec![friend.clone(), room.clone()];
        assert_eq!(
            picked(pick_target("测试群", &candidates, &[], Hint::Any)),
            Ok(room.entity_id.clone())
        );
        assert_eq!(
            picked(pick_target("测试群", &candidates, &[], Hint::Dm)),
            Ok(friend.entity_id.clone())
        );

        let candidates = vec![
            candidate("chatroom", "test_group@chatroom", "测试好友的群"),
            candidate("contact", "wxid_test_friend", "测试好友"),
            candidate("contact", "wxid_test_other", "测试好友二"),
        ];
        assert_eq!(
            picked(pick_target("测试好友", &candidates, &[], Hint::Any)),
            Ok("wxid_test_friend".to_string())
        );
        assert_eq!(
            picked(pick_target("测试", &candidates, &[], Hint::Any)),
            Err(3)
        );
        assert_eq!(
            picked(pick_target("测试", &candidates, &[], Hint::Group)),
            Ok("test_group@chatroom".to_string())
        );
        assert_eq!(
            picked(pick_target("wxid_test_other", &candidates, &[], Hint::Any)),
            Ok("wxid_test_other".to_string())
        );

        let twins = vec![
            candidate("contact", "wxid_test_a", "同名"),
            candidate("contact", "wxid_test_b", "同名"),
        ];
        assert_eq!(
            picked(pick_target(
                "同名",
                &twins,
                &["wxid_test_a".to_string()],
                Hint::Any
            )),
            Err(2)
        );

        let stranger = vec![candidate("chatroom_member", "wxid_test_member", "群友")];
        assert_eq!(
            picked(pick_target("群友", &stranger, &[], Hint::Any)),
            Err(0)
        );
        assert_eq!(
            picked(pick_target(
                "群友",
                &stranger,
                &["wxid_test_member".to_string()],
                Hint::Dm
            )),
            Ok("wxid_test_member".to_string())
        );
        assert_eq!(
            picked(pick_target("群友", &stranger, &[], Hint::Dm)),
            Ok("wxid_test_member".to_string())
        );

        let error = unresolved(
            "收件人",
            "测试",
            pick_target("测试", &candidates, &[], Hint::Any),
            &candidates,
        );
        let error = error.downcast_ref::<Unresolved>().unwrap();
        assert_eq!(error.candidates.len(), 3);
        assert!(error.to_string().contains("测试好友（wxid_test_friend）"));
    }

    #[test]
    fn options_parse_after_the_subcommand_and_keep_stdin_dash() {
        let cli = crate::Cli::try_parse_from([
            "gewe-skill",
            "send",
            "text",
            "测试好友",
            "你好",
            "世界",
            "--dry-run",
            "--format",
            "text",
        ])
        .unwrap();
        let crate::Command::Send { options, command } = cli.command else {
            panic!("expected send");
        };
        assert!(options.dry_run);
        assert_eq!(options.format, MessageFormat::Text);
        let SendCommand::Text { to, content, .. } = command else {
            panic!("expected text");
        };
        assert_eq!(
            (to.as_str(), content),
            ("测试好友", vec!["你好".to_string(), "世界".to_string()])
        );

        let cli = crate::Cli::try_parse_from([
            "gewe-skill",
            "send",
            "--group",
            "file",
            "测试群",
            "-",
            "--name",
            "a.txt",
        ])
        .unwrap();
        let crate::Command::Send { options, command } = cli.command else {
            panic!("expected send");
        };
        assert_eq!(options.hint(), Hint::Group);
        assert!(matches!(command, SendCommand::File { ref input, .. } if input == "-"));

        for invalid in [
            vec!["gewe-skill", "send", "revoke"],
            vec!["gewe-skill", "send", "revoke", "--last", "--msg-id", "1"],
            vec!["gewe-skill", "send", "revoke", "--msg-id", "1"],
            vec!["gewe-skill", "send", "emoji", "测试好友", "--md5", "x"],
            vec![
                "gewe-skill",
                "send",
                "text",
                "测试好友",
                "hi",
                "--group",
                "--dm",
            ],
        ] {
            assert!(crate::Cli::try_parse_from(&invalid).is_err(), "{invalid:?}");
        }
        assert!(crate::Cli::try_parse_from(["gewe-skill", "send", "revoke", "--last"]).is_ok());
    }

    #[test]
    fn tool_errors_keep_only_the_stderr_tail() {
        let noise = "Packets encoded: 1234\r".repeat(2000) + "error: bad input";
        let tail = stderr_tail(noise.as_bytes());
        assert!(tail.ends_with("error: bad input"));
        assert!(tail.chars().count() <= 241);
        assert_eq!(stderr_tail(b"line one\nline two\n"), "line one line two");
    }
}
