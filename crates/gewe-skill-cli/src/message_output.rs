use super::{agent_attachment_block, agent_speaker_block, message_sender_id, print_json};
use chrono::DateTime;
use chrono_tz::Tz;
use clap::{Args, ValueEnum};
use gewe_skill_client::GeweSkillClient;
use gewe_skill_core::{extract_tag, parse_chatroom_system_event};
use gewe_skill_types::{
    ApiPage, ConversationSummary, MessageQuery, NormalizedKind, NormalizedMessage,
};
use regex::Regex;
use serde_json::Value;
use std::collections::HashSet;
use std::fmt::Write;
use std::sync::LazyLock;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub(super) enum MessageFormat {
    #[default]
    Json,
    Text,
}

#[derive(Debug, Clone, Args)]
pub(super) struct MessageOutputArgs {
    #[arg(long, value_enum, default_value = "json")]
    pub format: MessageFormat,
    /// 文本时间的 IANA 时区，默认读取 TZ，否则 `Asia/Shanghai`。
    #[arg(long, env = "TZ", default_value = "Asia/Shanghai")]
    pub timezone: String,
    /// JSON 消息省略 `raw_content` 和 `msg_source`。
    #[arg(long)]
    pub compact: bool,
    /// 文本输出显示全部原始行：默认折叠与同一文件 `file` 消息配对的 `filenotice`。
    #[arg(long)]
    pub include_notices: bool,
}

/// A memory that has not ingested anything for this long is worth a warning in every read.
pub(super) const STALE_AFTER_SECONDS: i64 = 300;

/// Newest message in the whole memory, so every read reports how fresh its evidence is.
/// `/api/messages?limit=1` is answered from `idx_messages_instant` in milliseconds.
pub(super) async fn memory_freshness(client: &GeweSkillClient) -> Value {
    let query = MessageQuery {
        limit: Some(1),
        order: Some("desc".to_string()),
        ..MessageQuery::default()
    };
    match client.messages(&query).await {
        Ok(page) => freshness_at(
            page.items.first().map(|m| m.received_at.as_str()),
            chrono::Utc::now(),
        ),
        // Freshness is advisory; never fail the read because of it.
        Err(_) => Value::Null,
    }
}

pub(super) fn freshness_at(newest: Option<&str>, now: chrono::DateTime<chrono::Utc>) -> Value {
    let lag = newest
        .and_then(|value| DateTime::parse_from_rfc3339(value).ok())
        .map(|time| {
            (now - time.with_timezone(&chrono::Utc))
                .num_seconds()
                .max(0)
        });
    serde_json::json!({
        "newest_received_at": newest,
        "lag_seconds": lag,
        "stale": lag.is_none_or(|lag| lag > STALE_AFTER_SECONDS),
        "stale_after_seconds": STALE_AFTER_SECONDS,
        "checked_at": now.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
    })
}

fn lag_label(seconds: i64) -> String {
    match seconds {
        ..60 => format!("{seconds} 秒"),
        60..3600 => format!("{} 分钟", seconds / 60),
        3600..86_400 => format!("{} 小时 {} 分钟", seconds / 3600, seconds % 3600 / 60),
        _ => format!("{} 天 {} 小时", seconds / 86_400, seconds % 86_400 / 3600),
    }
}

fn freshness_line(
    freshness: &Value,
    timezone: Tz,
) -> Result<Option<String>, Box<dyn std::error::Error>> {
    let Some(newest) = freshness["newest_received_at"].as_str() else {
        return Ok(None);
    };
    let local = DateTime::parse_from_rfc3339(newest)?
        .with_timezone(&timezone)
        .format("%Y-%m-%d %H:%M");
    let lag = freshness["lag_seconds"].as_i64().unwrap_or_default();
    let mut line = format!("全库最新：{local}（滞后 {}）", lag_label(lag));
    if freshness["stale"] == true {
        line.push_str("【注意】已超过 5 分钟没有新消息入库，若预期有新消息，请先运行 gewe-skill sync edge --drain 追平后再读。");
    }
    Ok(Some(line))
}

fn compact(value: &mut Value) {
    match value {
        Value::Object(object) => {
            if object.contains_key("message_key") && object.contains_key("received_at") {
                object.remove("raw_content");
                object.remove("msg_source");
            }
            for value in object.values_mut() {
                compact(value);
            }
        }
        Value::Array(values) => {
            for value in values {
                compact(value);
            }
        }
        _ => {}
    }
}

pub(super) fn print_agent(
    result: &Value,
    output: &MessageOutputArgs,
) -> Result<(), Box<dyn std::error::Error>> {
    if output.format == MessageFormat::Text {
        print!(
            "{}",
            render(result, &output.timezone, output.include_notices)?
        );
    } else {
        let mut result = result.clone();
        if output.compact {
            compact(&mut result);
        }
        print_json(result)?;
    }
    Ok(())
}

async fn enrich(
    client: &GeweSkillClient,
    page: &ApiPage<NormalizedMessage>,
    query: &MessageQuery,
) -> Result<Value, Box<dyn std::error::Error>> {
    let keys = page
        .items
        .iter()
        .map(|m| m.message_key.clone())
        .collect::<Vec<_>>();
    let attachments = client.attachments_by_message_keys(&keys).await?;
    let speakers = agent_speaker_block(
        client,
        true,
        &page.items,
        query
            .conversation_id
            .as_deref()
            .filter(|id| id.ends_with("@chatroom")),
    )
    .await?;
    let voice = client.voices_by_message_keys(&keys).await?;
    Ok(
        serde_json::json!({ "ok": true, "messages": page, "message_query": query, "speakers": speakers,
        "attachments": agent_attachment_block(true, &page.items, Some(&attachments.items)), "voice": { "items": voice.items } }),
    )
}

pub(super) async fn print_page(
    client: &GeweSkillClient,
    query: &MessageQuery,
    output: &MessageOutputArgs,
) -> Result<(), Box<dyn std::error::Error>> {
    let page = client.messages(query).await?;
    let mut result = if output.format == MessageFormat::Text {
        enrich(client, &page, query).await?
    } else {
        serde_json::to_value(page)?
    };
    // Additive field: older readers ignore it, newer ones see how stale the evidence is.
    result["memory_freshness"] = memory_freshness(client).await;
    print_agent(&result, output)
}

pub(super) async fn print_context(
    client: &GeweSkillClient,
    key: &str,
    before: u32,
    after: u32,
    output: &MessageOutputArgs,
) -> Result<(), Box<dyn std::error::Error>> {
    let context = client
        .message_context(key, Some(before), Some(after))
        .await?;
    if output.format == MessageFormat::Json {
        return print_agent(&serde_json::to_value(context)?, output);
    }
    if context.anchor.is_none() {
        println!("未找到消息，返回 0 条。");
        return Ok(());
    }
    let items: Vec<_> = context
        .before
        .into_iter()
        .chain(context.anchor)
        .chain(context.after)
        .collect();
    let query = MessageQuery {
        conversation_id: context.conversation_id,
        order: Some("asc".to_string()),
        after: items.first().map(|m| m.received_at.clone()),
        before: items
            .last()
            .and_then(|m| DateTime::parse_from_rfc3339(&m.received_at).ok())
            .map(|time| (time + chrono::Duration::milliseconds(1)).to_rfc3339()),
        ..MessageQuery::default()
    };
    let page = ApiPage {
        items,
        next_cursor: None,
        pagination: context.pagination,
    };
    print_agent(&enrich(client, &page, &query).await?, output)
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn xml_text(xml: &str) -> String {
    static TAGS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?s)<[^>]*>").expect("valid XML display regex"));
    static NUMERIC: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"&#(x[0-9a-fA-F]+|[0-9]+);").expect("valid entity regex"));
    let text = xml
        .replace("<![CDATA[", "")
        .replace("]]>", "")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&");
    let text = NUMERIC.replace_all(&text, |caps: &regex::Captures| {
        let entity = &caps[1];
        let code = entity
            .strip_prefix('x')
            .map_or_else(|| entity.parse::<u32>(), |hex| u32::from_str_radix(hex, 16));
        code.ok()
            .and_then(char::from_u32)
            .map_or_else(|| caps[0].to_string(), |ch| ch.to_string())
    });
    one_line(&TAGS.replace_all(&text, " "))
}

fn tag(xml: &str, name: &str) -> String {
    extract_tag(xml, name)
        .map(|s| xml_text(&s))
        .unwrap_or_default()
}
fn excerpt(text: &str) -> String {
    let mut result: String = text.chars().take(80).collect();
    if text.chars().count() > 80 {
        result.push('…');
    }
    result
}

fn body(message: &NormalizedMessage, result: &Value) -> String {
    let xml = message
        .content_xml
        .as_deref()
        .or(message.raw_content.as_deref())
        .unwrap_or_default();
    match message.kind {
        NormalizedKind::Image => {
            let sha = result["attachments"]["by_message_key"][&message.message_key]["sha256s"][0]
                .as_str()
                .map_or_else(
                    || "附件缺失".to_string(),
                    |sha| sha.chars().take(8).collect::<String>(),
                );
            format!("[图片 {sha}]")
        }
        NormalizedKind::Voice => {
            let transcript = result["voice"]["items"]
                .as_array()
                .and_then(|items| {
                    items
                        .iter()
                        .find(|item| item["message"]["message_key"] == message.message_key)
                })
                .filter(|item| item["transcript"]["status"] == "completed")
                .and_then(|item| item["transcript"]["text"].as_str())
                .filter(|s| !s.trim().is_empty());
            format!("[语音 {}]", one_line(transcript.unwrap_or("未转写")))
        }
        NormalizedKind::File => format!("[文件 {}]", tag(xml, "title")),
        // Only unpaired notices reach the text output by default; see `paired_file_notices`.
        NormalizedKind::FileNotice => format!("[文件通知 {}]", tag(xml, "title")),
        NormalizedKind::Quote => {
            let referenced = extract_tag(xml, "refermsg").unwrap_or_default();
            let content = tag(&referenced, "content");
            let summary = if content.is_empty() {
                "非文本消息".to_string()
            } else {
                excerpt(&content)
            };
            format!("[引用 {summary}] {}", tag(xml, "title"))
        }
        NormalizedKind::Link => format!("[链接 {}]", tag(xml, "title")),
        NormalizedKind::Emoji => "[表情]".to_string(),
        NormalizedKind::Video => "[视频]".to_string(),
        NormalizedKind::System => parse_chatroom_system_event(message)
            .and_then(|event| event.content_text)
            .or_else(|| message.content_text.clone())
            .map_or_else(
                || {
                    let text = ["replacemsg", "plain", "content", "template"]
                        .iter()
                        .map(|name| tag(xml, name))
                        .find(|s| !s.is_empty())
                        .unwrap_or_default();
                    if text.is_empty() {
                        "[系统消息]".to_string()
                    } else {
                        text
                    }
                },
                |s| xml_text(&s),
            ),
        NormalizedKind::Text => one_line(message.content_text.as_deref().unwrap_or_default()),
        _ => {
            let title = tag(xml, "title");
            if title.is_empty() {
                format!(
                    "[{}]",
                    match message.kind {
                        NormalizedKind::Location => "位置",
                        NormalizedKind::ContactCard => "名片",
                        NormalizedKind::ChatRecord => "聊天记录",
                        NormalizedKind::MiniProgram => "小程序",
                        _ => "非文本消息",
                    }
                )
            } else {
                format!("[分享 {title}]")
            }
        }
    }
}

/// Message kinds whose bytes can be downloaded; text lines end with their `message_key`.
fn has_downloadable_media(kind: &NormalizedKind) -> bool {
    matches!(
        kind,
        NormalizedKind::File
            | NormalizedKind::Image
            | NormalizedKind::Voice
            | NormalizedKind::Video
    )
}

fn file_signature(message: &NormalizedMessage) -> Option<(String, String)> {
    let xml = message
        .content_xml
        .as_deref()
        .or(message.raw_content.as_deref())?;
    let title = tag(xml, "title");
    (!title.is_empty()).then(|| (title, tag(xml, "totallen")))
}

/// WeChat delivers one shared file twice: a `file` message that carries the attachment and an
/// attachment-less `filenotice` (appmsg type 74) for the same upload. Real pairs (2026-12-03):
/// the `file`'s `<overwrite_newmsgid>` equals the notice's `new_msg_id`, both carry the same
/// title and `totallen`, come from the same sender, and arrive within a second of each other.
/// Returns the keys of notices that duplicate a `file` in the same window.
pub(super) fn paired_file_notices(messages: &[NormalizedMessage]) -> HashSet<String> {
    const PAIR_WINDOW_SECONDS: i64 = 120;
    let instant = |m: &NormalizedMessage| {
        DateTime::parse_from_rfc3339(&m.received_at)
            .ok()
            .map(|t| t.timestamp())
    };
    let files: Vec<&NormalizedMessage> = messages
        .iter()
        .filter(|m| m.kind == NormalizedKind::File)
        .collect();
    let overwritten: HashSet<String> = files
        .iter()
        .filter_map(|m| {
            m.content_xml
                .as_deref()
                .or(m.raw_content.as_deref())
                .and_then(|xml| extract_tag(xml, "overwrite_newmsgid"))
        })
        .map(|id| id.trim().to_string())
        .filter(|id| !id.is_empty())
        .collect();
    messages
        .iter()
        .filter(|notice| notice.kind == NormalizedKind::FileNotice)
        .filter(|notice| {
            if notice
                .new_msg_id
                .as_deref()
                .is_some_and(|id| overwritten.contains(id))
            {
                return true;
            }
            let Some(signature) = file_signature(notice) else {
                return false;
            };
            files.iter().any(|file| {
                file.conversation_id == notice.conversation_id
                    && message_sender_id(file) == message_sender_id(notice)
                    && file_signature(file).as_ref() == Some(&signature)
                    && matches!((instant(file), instant(notice)), (Some(a), Some(b)) if (a - b).abs() <= PAIR_WINDOW_SECONDS)
            })
        })
        .map(|notice| notice.message_key.clone())
        .collect()
}

/// How a text line names its speaker: 我, 系统, the room/contact display name, or 未知成员.
fn speaker_name<'a>(message: &NormalizedMessage, result: &'a Value) -> &'a str {
    if message.is_outgoing
        || message_sender_id(message).is_some_and(|id| message.account_wxid.as_deref() == Some(id))
    {
        return "我";
    }
    if message.kind == NormalizedKind::System {
        return "系统";
    }
    message_sender_id(message)
        .and_then(|id| {
            message
                .conversation_id
                .as_deref()
                .and_then(|room| {
                    result["speakers"]["by_conversation"][room][id]["effective_display_name"]
                        .as_str()
                })
                .or_else(|| result["speakers"]["by_wxid"][id]["effective_display_name"].as_str())
        })
        .unwrap_or("未知成员")
}

pub(super) fn render(
    result: &Value,
    timezone: &str,
    include_notices: bool,
) -> Result<String, Box<dyn std::error::Error>> {
    let timezone: Tz = timezone
        .trim_start_matches(':')
        .parse()
        .map_err(|_| "无法识别时区，请使用 Asia/Shanghai 或 UTC 等 IANA 名称")?;
    if result["ok"] == false {
        return Ok(format!(
            "{}\n",
            result["hint"]
                .as_str()
                .unwrap_or("未解析到会话或发送者，请检查名称或使用精确 ID。")
        ));
    }
    let messages: Vec<NormalizedMessage> =
        serde_json::from_value(result["messages"]["items"].clone())?;
    let local_time = |value: &str, format: &str| {
        DateTime::parse_from_rfc3339(value)
            .map(|t| t.with_timezone(&timezone).format(format).to_string())
    };
    let hidden = if include_notices {
        HashSet::new()
    } else {
        paired_file_notices(&messages)
    };
    let mut rendered = String::new();
    for message in &messages {
        if hidden.contains(&message.message_key) {
            continue;
        }
        let name = speaker_name(message, result);
        let key = if has_downloadable_media(&message.kind) {
            format!(" [key={}]", message.message_key)
        } else {
            String::new()
        };
        writeln!(
            rendered,
            "{} {}: {}{key}",
            local_time(&message.received_at, "%m-%d %H:%M")?,
            one_line(name),
            body(message, result)
        )?;
    }
    let page = &result["messages"]["pagination"];
    let range = match (
        page["start_at"]
            .as_str()
            .or_else(|| messages.iter().map(|m| m.received_at.as_str()).min()),
        page["end_at"]
            .as_str()
            .or_else(|| messages.iter().map(|m| m.received_at.as_str()).max()),
    ) {
        (Some(start), Some(end)) => format!(
            "{} ～ {}",
            local_time(start, "%Y-%m-%d %H:%M")?,
            local_time(end, "%Y-%m-%d %H:%M")?
        ),
        _ => "无".to_string(),
    };
    let order = page["order"]
        .as_str()
        .or(result["message_query"]["order"].as_str())
        .unwrap_or("desc");
    let selection = if page["selection"] == "context" {
        "消息上下文"
    } else if order == "asc" {
        "范围内最早 N 条，正序"
    } else {
        "范围内最新 N 条，倒序"
    };
    let more = |side: &str, order: &str| {
        let has = &page[format!("has_{side}")];
        let cursor = &page[format!("{side}_cursor")];
        match (has.as_bool(), cursor.as_str()) {
            (Some(true), Some(cursor)) => {
                format!("有（--order {order} --cursor '{cursor}'，保留原筛选条件）")
            }
            (Some(false), _) => "无".to_string(),
            _ => "未知（服务端需升级以提供分页统计）".to_string(),
        }
    };
    let missing = if result["attachments"]["included"] == true {
        result["attachments"]["summary"]["attachment_expected_missing_count"].to_string()
    } else {
        "未检查".to_string()
    };
    let folded = if hidden.is_empty() {
        String::new()
    } else {
        format!(
            "（已折叠 {} 条与文件重复的文件通知，加 --include-notices 显示）",
            hidden.len()
        )
    };
    writeln!(rendered, "共 {} 条{folded}；接收时间 {} ({timezone})；{selection}；更早：{}；更晚：{}；附件缺失 {missing} 条。", messages.len() - hidden.len(), range, more("earlier", "desc"), more("later", "asc"))?;
    if let Some(line) = freshness_line(&result["memory_freshness"], timezone)? {
        writeln!(rendered, "{line}")?;
    }
    Ok(rendered)
}

/// Terminal columns: CJK and other wide characters take two; the ellipsis we add takes one.
fn char_width(c: char) -> usize {
    if c != '…' && c.len_utf8() >= 3 {
        2
    } else {
        1
    }
}

fn display_width(text: &str) -> usize {
    text.chars().map(char_width).sum()
}

/// Cut to at most `width` columns, marking the cut with `…`, then pad to exactly `width`.
fn fit(text: &str, width: usize) -> String {
    let text = one_line(text);
    let mut out = String::new();
    let mut used = 0;
    let total = display_width(&text);
    for c in text.chars() {
        let w = char_width(c);
        if total > width && used + w > width.saturating_sub(1) {
            out.push('…');
            used += 1;
            break;
        }
        out.push(c);
        used += w;
    }
    out.push_str(&" ".repeat(width.saturating_sub(used)));
    out
}

/// `conversations list --format text`: one aligned line per conversation, newest first.
pub(super) fn render_conversations(
    items: &[ConversationSummary],
    timezone: &str,
) -> Result<String, Box<dyn std::error::Error>> {
    let timezone: Tz = timezone
        .trim_start_matches(':')
        .parse()
        .map_err(|_| "无法识别时区，请使用 Asia/Shanghai 或 UTC 等 IANA 名称")?;
    let id_width = items
        .iter()
        .map(|item| display_width(&item.conversation_id))
        .max()
        .unwrap_or(0)
        .clamp(8, 32);
    let mut rendered = String::new();
    for item in items {
        let time = item
            .last_message_at
            .as_deref()
            .and_then(|value| DateTime::parse_from_rfc3339(value).ok())
            .map_or_else(
                || "-          ".to_string(),
                |t| t.with_timezone(&timezone).format("%m-%d %H:%M").to_string(),
            );
        let name = item
            .display_name
            .as_deref()
            .filter(|name| !name.trim().is_empty())
            .unwrap_or(if item.is_group {
                "（未命名群）"
            } else {
                "（未知联系人）"
            });
        let preview = item.last_message_preview.as_deref().unwrap_or_default();
        let line = format!(
            "{time}  {}  {}  {}",
            fit(&item.conversation_id, id_width),
            fit(name, 20),
            fit(preview, 40)
        );
        writeln!(rendered, "{}", line.trim_end())?;
    }
    writeln!(
        rendered,
        "共 {} 个会话，按最新消息倒序（{timezone}）。",
        items.len()
    )?;
    Ok(rendered)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn message(key: &str, kind: &str, at: &str, xml: Option<&str>, new_msg_id: &str) -> Value {
        json!({
            "message_key": key, "schema_version": "v1", "appid": "app", "account_wxid": "wxid_me",
            "kind": kind, "type_name": "AddMsg", "msg_id": "1", "new_msg_id": new_msg_id,
            "new_msg_id_exact": true, "msg_type": 49, "appmsg_type": null, "from_user": "123@chatroom",
            "to_user": "wxid_me", "conversation_id": "123@chatroom", "sender_wxid": "wxid_alice",
            "is_group": true, "is_outgoing": false, "wechat_created_at": null, "received_at": at,
            "content_text": if kind == "TEXT" { Some("你好") } else { None }, "content_xml": xml,
            "push_content": null, "msg_source": null, "raw_content": null
        })
    }

    fn file_xml(title: &str, size: u64, overwrite: Option<&str>) -> String {
        let overwrite = overwrite.map_or_else(String::new, |id| {
            format!("<overwrite_newmsgid>{id}</overwrite_newmsgid>")
        });
        format!("<msg><appmsg><title>{title}</title><appattach><totallen>{size}</totallen>{overwrite}</appattach></appmsg></msg>")
    }

    fn messages(values: Vec<Value>) -> Vec<NormalizedMessage> {
        serde_json::from_value(Value::Array(values)).unwrap()
    }

    #[allow(clippy::needless_pass_by_value)]
    fn page(values: Vec<Value>) -> Value {
        json!({ "ok": true, "messages": { "items": values }, "message_query": { "order": "asc" },
            "attachments": { "included": true, "summary": { "attachment_expected_missing_count": 0 } } })
    }

    #[test]
    fn notice_paired_by_overwrite_newmsgid_is_folded() {
        let items = messages(vec![
            message(
                "file",
                "FILE",
                "2026-12-03T06:12:31.058Z",
                Some(&file_xml("BP.pdf", 10, Some("3958"))),
                "2830",
            ),
            message(
                "notice",
                "FILE_NOTICE",
                "2026-12-03T06:12:31.381Z",
                Some(&file_xml("other-title.pdf", 99, None)),
                "3958",
            ),
        ]);
        assert_eq!(
            paired_file_notices(&items),
            HashSet::from(["notice".to_string()])
        );
    }

    #[test]
    fn notice_paired_by_title_size_sender_and_time_is_folded() {
        let items = messages(vec![
            message(
                "notice",
                "FILE_NOTICE",
                "2026-12-03T06:12:52.503Z",
                Some(&file_xml("a.pdf", 10, None)),
                "1",
            ),
            message(
                "file",
                "FILE",
                "2026-12-03T06:12:52.586Z",
                Some(&file_xml("a.pdf", 10, None)),
                "2",
            ),
        ]);
        assert_eq!(paired_file_notices(&items).len(), 1);
    }

    #[test]
    fn lone_or_distant_notice_is_kept() {
        let items = messages(vec![
            message(
                "file",
                "FILE",
                "2026-12-03T06:00:00Z",
                Some(&file_xml("a.pdf", 10, None)),
                "2",
            ),
            // Same file, but ten minutes later: a re-share, not the paired notice.
            message(
                "late",
                "FILE_NOTICE",
                "2026-12-03T06:10:00Z",
                Some(&file_xml("a.pdf", 10, None)),
                "3",
            ),
            message(
                "other",
                "FILE_NOTICE",
                "2026-12-03T06:00:01Z",
                Some(&file_xml("b.pdf", 10, None)),
                "4",
            ),
        ]);
        assert!(paired_file_notices(&items).is_empty());
    }

    #[test]
    fn text_folds_paired_notice_and_tags_media_keys() {
        let result = page(vec![
            message(
                "v1:app:file",
                "FILE",
                "2026-12-04T04:30:00Z",
                Some(&file_xml("BP.pdf", 10, Some("9"))),
                "8",
            ),
            message(
                "v1:app:notice",
                "FILE_NOTICE",
                "2026-12-04T04:30:01Z",
                Some(&file_xml("BP.pdf", 10, None)),
                "9",
            ),
            message(
                "v1:app:lone",
                "FILE_NOTICE",
                "2026-12-04T04:31:00Z",
                Some(&file_xml("solo.zip", 5, None)),
                "10",
            ),
            message("v1:app:img", "IMAGE", "2026-12-04T04:32:00Z", None, "11"),
            message("v1:app:text", "TEXT", "2026-12-04T04:33:00Z", None, "12"),
        ]);
        let text = render(&result, "Asia/Shanghai", false).unwrap();
        assert!(text.contains("[文件 BP.pdf] [key=v1:app:file]"), "{text}");
        assert!(!text.contains("v1:app:notice"), "{text}");
        assert!(text.contains("[文件通知 solo.zip]"), "{text}");
        assert!(!text.contains("[key=v1:app:lone]"), "{text}");
        assert!(text.contains("[key=v1:app:img]"), "{text}");
        assert!(!text.contains("[key=v1:app:text]"), "{text}");
        assert!(text.contains("共 4 条（已折叠 1 条"), "{text}");

        let all = render(&result, "Asia/Shanghai", true).unwrap();
        assert!(all.contains("[文件通知 BP.pdf]"), "{all}");
        assert!(all.contains("共 5 条；"), "{all}");
    }

    #[test]
    fn freshness_reports_lag_and_staleness() {
        let now = DateTime::parse_from_rfc3339("2026-12-04T09:36:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let fresh = freshness_at(Some("2026-12-04T09:35:00Z"), now);
        assert_eq!(fresh["lag_seconds"], 60);
        assert_eq!(fresh["stale"], false);
        let stale = freshness_at(Some("2026-12-04T09:00:00Z"), now);
        assert_eq!(stale["lag_seconds"], 2160);
        assert_eq!(stale["stale"], true);
        assert_eq!(freshness_at(None, now)["stale"], true);

        let tz: Tz = "Asia/Shanghai".parse().unwrap();
        let line = freshness_line(&fresh, tz).unwrap().unwrap();
        assert_eq!(line, "全库最新：2026-12-04 17:35（滞后 1 分钟）");
        let warn = freshness_line(&stale, tz).unwrap().unwrap();
        assert!(
            warn.starts_with("全库最新：2026-12-04 17:00（滞后 36 分钟）【注意】"),
            "{warn}"
        );
        assert!(freshness_line(&Value::Null, tz).unwrap().is_none());
    }

    #[test]
    fn render_appends_freshness_line() {
        let mut result = page(vec![message(
            "k",
            "TEXT",
            "2026-12-04T09:35:00Z",
            None,
            "1",
        )]);
        result["memory_freshness"] = json!({ "newest_received_at": "2026-12-04T09:35:00Z", "lag_seconds": 5, "stale": false });
        let text = render(&result, "Asia/Shanghai", false).unwrap();
        assert!(
            text.ends_with("全库最新：2026-12-04 17:35（滞后 5 秒）\n"),
            "{text}"
        );
    }

    #[test]
    fn lag_labels_scale() {
        assert_eq!(lag_label(59), "59 秒");
        assert_eq!(lag_label(61), "1 分钟");
        assert_eq!(lag_label(3_660), "1 小时 1 分钟");
        assert_eq!(lag_label(90_000), "1 天 1 小时");
    }

    #[test]
    fn conversations_text_is_aligned() {
        let items: Vec<ConversationSummary> = serde_json::from_value(json!([
            { "conversation_id": "wxid_test_friend_01", "display_name": "张三", "is_group": false,
              "last_message_at": "2026-12-04T09:35:00Z", "last_message_preview": "好的\n明天见", "message_count": 3 },
            { "conversation_id": "12345@chatroom", "display_name": null, "is_group": true,
              "last_message_at": "2026-12-04T09:30:00Z", "last_message_preview": null, "message_count": 1 }
        ]))
        .unwrap();
        let text = render_conversations(&items, "Asia/Shanghai").unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            lines[0],
            "12-04 17:35  wxid_test_friend_01  张三                  好的 明天见"
        );
        assert!(
            lines[1].starts_with("12-04 17:30  12345@chatroom       （未命名群）"),
            "{text}"
        );
        assert_eq!(lines[2], "共 2 个会话，按最新消息倒序（Asia/Shanghai）。");
    }

    #[test]
    fn fit_truncates_by_display_width() {
        assert_eq!(fit("abc", 5), "abc  ");
        assert_eq!(fit("一二三四五六", 6), "一二… ");
        assert_eq!(display_width(&fit("一二三四五六", 6)), 6);
    }
}
