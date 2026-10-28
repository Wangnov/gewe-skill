//! Core normalization and event parsing for GeWe callbacks.

pub mod appmsg;
pub mod identity;
pub mod ids;
pub mod mime;

use gewe_skill_types::{
    ChatroomEventType, ChatroomMember, ChatroomMemberEvent, ChatroomSnapshot, ChatroomSystemEvent,
    IngestEventRequest, NormalizedKind, NormalizedMessage, RawEventEnvelope, SchemaVersion,
};
use regex::Regex;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use thiserror::Error;
use uuid::Uuid;

#[derive(Debug, Error)]
pub enum CoreError {
    #[error("callback payload does not contain a supported GeWe message identity")]
    UnsupportedPayload,
    #[error("missing GeWe app id")]
    MissingAppId,
}

#[derive(Debug, Clone)]
pub struct NormalizedCallback {
    pub raw_event: RawEventEnvelope,
    pub message: NormalizedMessage,
    pub chatroom_snapshot: Option<ChatroomSnapshot>,
    pub chatroom_system_event: Option<ChatroomSystemEvent>,
}

/// 兼容历史 v2 私聊记录未填 `sender_wxid` 的情况；群 ID 不能充当说话人。
#[must_use]
pub fn message_sender_id(message: &NormalizedMessage) -> Option<&str> {
    message
        .sender_wxid
        .as_deref()
        .or_else(|| {
            if message.is_outgoing {
                message
                    .account_wxid
                    .as_deref()
                    .or(message.from_user.as_deref())
            } else {
                message.from_user.as_deref()
            }
        })
        .filter(|id| !id.trim().is_empty() && !id.ends_with("@chatroom"))
}

impl NormalizedCallback {
    #[must_use]
    pub fn into_ingest_request(self) -> IngestEventRequest {
        IngestEventRequest {
            raw_event: self.raw_event,
            message: self.message,
            attachments: Vec::new(),
            chatroom_snapshot: self.chatroom_snapshot,
            chatroom_member_events: Vec::new(),
            chatroom_system_events: self.chatroom_system_event.into_iter().collect(),
        }
    }
}

/// Normalize a callback whose integers may have been rounded on the way (see [`ids`]).
pub fn normalize_callback(
    body: &Value,
    received_at: impl Into<String>,
) -> Result<NormalizedCallback, CoreError> {
    normalize_callback_with(body, received_at, false)
}

/// Normalize a callback. `lossless_ids` says the sender kept every digit of its integers, so
/// `new_msg_id` is marked exact; message keys use the legacy rounded form either way.
pub fn normalize_callback_with(
    body: &Value,
    received_at: impl Into<String>,
    lossless_ids: bool,
) -> Result<NormalizedCallback, CoreError> {
    let received_at = received_at.into();
    let mut normalized = if body.get("Appid").is_some() || body.get("TypeName").is_some() {
        normalize_v1(body, received_at)
    } else if body.get("appid").is_some() || body.get("newMsgId").is_some() {
        normalize_v2(body, received_at)
    } else {
        Err(CoreError::UnsupportedPayload)
    }?;
    let message = &mut normalized.message;
    message.new_msg_id_exact = message
        .new_msg_id
        .as_deref()
        .is_some_and(|id| lossless_ids || ids::id_is_certainly_exact(id));
    Ok(normalized)
}

/// The appmsg's own type and the kind it implies, for a stored message's XML. The scanner skips
/// a group speaker prefix by itself; cutting at the first `:\n` would also cut private-chat
/// quotes whose escaped content starts with one.
#[must_use]
pub fn classify_appmsg_content(content: &str) -> (Option<i64>, NormalizedKind) {
    let appmsg_type = appmsg::appmsg_own_type(content);
    (appmsg_type, classify_appmsg(appmsg_type, Some(content)))
}

pub fn diff_chatroom_snapshots(
    previous: &ChatroomSnapshot,
    current: &ChatroomSnapshot,
) -> Vec<ChatroomMemberEvent> {
    let previous_members: BTreeMap<_, _> = previous
        .members
        .iter()
        .map(|member| (&member.wxid, member))
        .collect();
    let current_members: BTreeMap<_, _> = current
        .members
        .iter()
        .map(|member| (&member.wxid, member))
        .collect();
    let mut events = Vec::new();

    for member in &current.members {
        if !previous_members.contains_key(&member.wxid) {
            events.push(ChatroomMemberEvent {
                event_type: ChatroomEventType::MemberJoined,
                chatroom_id: current.chatroom_id.clone(),
                member_wxid: Some(member.wxid.clone()),
                previous_chatroom_name: previous.chatroom_name.clone(),
                current_chatroom_name: current.chatroom_name.clone(),
                previous_member_count: Some(previous.member_count),
                current_member_count: Some(current.member_count),
                received_at: current.received_at.clone(),
                details: json!({ "member": member }),
            });
        }
    }

    for member in &previous.members {
        if !current_members.contains_key(&member.wxid) {
            events.push(ChatroomMemberEvent {
                event_type: ChatroomEventType::MemberLeft,
                chatroom_id: current.chatroom_id.clone(),
                member_wxid: Some(member.wxid.clone()),
                previous_chatroom_name: previous.chatroom_name.clone(),
                current_chatroom_name: current.chatroom_name.clone(),
                previous_member_count: Some(previous.member_count),
                current_member_count: Some(current.member_count),
                received_at: current.received_at.clone(),
                details: json!({ "member": member }),
            });
        }
    }

    if previous.chatroom_name != current.chatroom_name {
        events.push(ChatroomMemberEvent {
            event_type: ChatroomEventType::ChatroomNameChanged,
            chatroom_id: current.chatroom_id.clone(),
            member_wxid: None,
            previous_chatroom_name: previous.chatroom_name.clone(),
            current_chatroom_name: current.chatroom_name.clone(),
            previous_member_count: Some(previous.member_count),
            current_member_count: Some(current.member_count),
            received_at: current.received_at.clone(),
            details: json!({
                "previous_name": previous.chatroom_name,
                "current_name": current.chatroom_name,
            }),
        });
    }

    if previous.member_count != current.member_count {
        events.push(ChatroomMemberEvent {
            event_type: ChatroomEventType::MemberCountChanged,
            chatroom_id: current.chatroom_id.clone(),
            member_wxid: None,
            previous_chatroom_name: previous.chatroom_name.clone(),
            current_chatroom_name: current.chatroom_name.clone(),
            previous_member_count: Some(previous.member_count),
            current_member_count: Some(current.member_count),
            received_at: current.received_at.clone(),
            details: json!({
                "previous_count": previous.member_count,
                "current_count": current.member_count,
            }),
        });
    }

    events
}

fn normalize_v1(body: &Value, received_at: String) -> Result<NormalizedCallback, CoreError> {
    let appid = scalar(body.get("Appid")).ok_or(CoreError::MissingAppId)?;
    let account_wxid = scalar(body.get("Wxid"));
    let type_name = scalar(body.get("TypeName")).unwrap_or_else(|| "v1".to_string());
    let data = body.get("Data").unwrap_or(&Value::Null);
    let msg_id = scalar_path(data, &["MsgId"]);
    let new_msg_id = scalar_path(data, &["NewMsgId"]);
    let msg_type = int_path(data, &["MsgType"]);
    let from_user = scalar_unwrapped(data.get("FromUserName"));
    let to_user = scalar_unwrapped(data.get("ToUserName"));
    let raw_content = scalar_unwrapped(data.get("Content"));
    let push_content = scalar_unwrapped(data.get("PushContent"));
    let msg_source = scalar_unwrapped(data.get("MsgSource"));
    let create_time = int_path(data, &["CreateTime"]);
    let appmsg_type = raw_content.as_deref().and_then(parse_appmsg_type);
    let stripped_content = raw_content.as_deref().map(strip_group_speaker_prefix);
    let is_outgoing = account_wxid
        .as_deref()
        .is_some_and(|wxid| to_user.as_deref() != Some(wxid) && from_user.as_deref() == Some(wxid));
    let conversation_id = choose_conversation_id(
        from_user.as_deref(),
        to_user.as_deref(),
        account_wxid.as_deref(),
        is_outgoing,
    );
    let sender_wxid = if is_group_conversation(from_user.as_deref()) {
        raw_content.as_deref().and_then(extract_group_sender)
    } else if is_outgoing {
        account_wxid.clone()
    } else {
        from_user.clone()
    };
    let kind = classify_v1(
        &type_name,
        msg_type,
        appmsg_type,
        stripped_content.as_deref(),
    );
    let identity = data
        .get("NewMsgId")
        .and_then(ids::legacy_identity)
        .or_else(|| data.get("MsgId").and_then(ids::legacy_identity))
        .unwrap_or_else(|| sha256_short(body));
    let dedupe_key = stable_dedupe_key("v1", &appid, &identity);
    let content_xml = if matches!(kind, NormalizedKind::System)
        || stripped_content.as_deref().is_some_and(is_likely_xml)
    {
        stripped_content.clone()
    } else {
        None
    };
    let chatroom_snapshot = parse_v1_chatroom_snapshot(data, &received_at);

    let message = NormalizedMessage {
        message_key: dedupe_key.clone(),
        schema_version: SchemaVersion::V1,
        appid: appid.clone(),
        account_wxid: account_wxid.clone(),
        kind: kind.clone(),
        type_name: Some(type_name.clone()),
        msg_id,
        new_msg_id,
        new_msg_id_exact: false,
        msg_type,
        appmsg_type,
        from_user: from_user.clone(),
        to_user,
        conversation_id: conversation_id.clone(),
        sender_wxid,
        is_group: is_group_conversation(conversation_id.as_deref())
            || is_group_conversation(from_user.as_deref()),
        is_outgoing,
        wechat_created_at: create_time,
        received_at: received_at.clone(),
        content_text: stripped_content.clone().filter(|text| !is_likely_xml(text)),
        content_xml,
        push_content,
        msg_source,
        raw_content,
    };
    let chatroom_system_event = parse_chatroom_system_event(&message);
    let raw_event = raw_event(
        body,
        SchemaVersion::V1,
        appid,
        account_wxid,
        dedupe_key,
        received_at,
    );

    Ok(NormalizedCallback {
        raw_event,
        message,
        chatroom_snapshot,
        chatroom_system_event,
    })
}

fn normalize_v2(body: &Value, received_at: String) -> Result<NormalizedCallback, CoreError> {
    let appid = scalar(body.get("appid")).ok_or(CoreError::MissingAppId)?;
    let account_wxid = scalar(body.get("wxid"));
    let msg_id = scalar(body.get("msgId"));
    let new_msg_id = scalar(body.get("newMsgId"));
    let msg_type = int_scalar(body.get("msgType"));
    let from_user = scalar(body.get("fromUser"));
    let to_user = scalar(body.get("toUser"));
    let from_group = scalar(body.get("fromGroup"));
    let raw_content = scalar(body.get("content"));
    let is_outgoing = body.get("isSelf").and_then(Value::as_bool).unwrap_or(false);
    let appmsg_type = raw_content.as_deref().and_then(parse_appmsg_type);
    let conversation_id = from_group.clone().or_else(|| {
        choose_conversation_id(
            from_user.as_deref(),
            to_user.as_deref(),
            account_wxid.as_deref(),
            is_outgoing,
        )
    });
    let kind = classify_message(msg_type, appmsg_type, raw_content.as_deref());
    let identity = body
        .get("newMsgId")
        .and_then(ids::legacy_identity)
        .or_else(|| body.get("msgId").and_then(ids::legacy_identity))
        .unwrap_or_else(|| sha256_short(body));
    let dedupe_key = stable_dedupe_key("v2", &appid, &identity);

    let message = NormalizedMessage {
        message_key: dedupe_key.clone(),
        schema_version: SchemaVersion::V2,
        appid: appid.clone(),
        account_wxid: account_wxid.clone(),
        kind: kind.clone(),
        type_name: msg_type.map(|value| value.to_string()),
        msg_id,
        new_msg_id,
        new_msg_id_exact: false,
        msg_type,
        appmsg_type,
        from_user: from_user.clone(),
        to_user,
        conversation_id: conversation_id.clone(),
        sender_wxid: if is_group_conversation(from_group.as_deref()) {
            from_user
        } else {
            None
        },
        is_group: is_group_conversation(conversation_id.as_deref())
            || body.get("eventCode").and_then(Value::as_str) == Some("group_msg_event"),
        is_outgoing,
        wechat_created_at: int_scalar(body.get("createTime")),
        received_at: received_at.clone(),
        content_text: raw_content.clone().filter(|text| !is_likely_xml(text)),
        content_xml: raw_content.clone().filter(|text| is_likely_xml(text)),
        push_content: scalar(body.get("pushContent")),
        msg_source: scalar(body.get("msgSource")),
        raw_content,
    };
    let chatroom_system_event = parse_chatroom_system_event(&message);
    let raw_event = raw_event(
        body,
        SchemaVersion::V2,
        appid,
        account_wxid,
        dedupe_key,
        received_at,
    );

    Ok(NormalizedCallback {
        raw_event,
        message,
        chatroom_snapshot: None,
        chatroom_system_event,
    })
}

fn raw_event(
    body: &Value,
    schema_version: SchemaVersion,
    appid: String,
    account_wxid: Option<String>,
    dedupe_key: String,
    received_at: String,
) -> RawEventEnvelope {
    RawEventEnvelope {
        id: None,
        event_id: Uuid::now_v7(),
        schema_version,
        appid,
        account_wxid,
        dedupe_key,
        received_at,
        body_sha256: sha256_hex(&body.to_string()),
        body: body.clone(),
    }
}

fn parse_v1_chatroom_snapshot(data: &Value, received_at: &str) -> Option<ChatroomSnapshot> {
    let chatroom_id = scalar_unwrapped(data.get("UserName"))?;
    if !is_group_conversation(Some(&chatroom_id)) {
        return None;
    }
    let member_values = data
        .pointer("/NewChatroomData/ChatRoomMember")?
        .as_array()?;
    let mut members: Vec<_> = member_values
        .iter()
        .filter_map(|member| {
            let wxid = scalar_unwrapped(member.get("UserName"))?;
            Some(ChatroomMember {
                wxid,
                display_name: scalar_unwrapped(member.get("DisplayName"))
                    .or_else(|| scalar_unwrapped(member.get("NickName"))),
                flag: int_path(member, &["MemberFlag"]),
            })
        })
        .collect();
    members.sort_by(|left, right| left.wxid.cmp(&right.wxid));
    let member_json = serde_json::to_string(&members).unwrap_or_default();

    Some(ChatroomSnapshot {
        chatroom_id,
        chatroom_name: scalar_unwrapped(data.get("NickName")),
        chatroom_version: int_path(data, &["ChatroomVersion"]),
        member_count: int_path(data, &["NewChatroomData", "MemberCount"])
            .unwrap_or(members.len() as i64),
        member_hash: sha256_hex(&member_json),
        members,
        received_at: received_at.to_string(),
    })
}

#[must_use]
pub fn parse_chatroom_system_event(message: &NormalizedMessage) -> Option<ChatroomSystemEvent> {
    if !matches!(message.kind, NormalizedKind::System) {
        return None;
    }
    let chatroom_id = message.conversation_id.clone()?;
    if !is_group_conversation(Some(&chatroom_id)) {
        return None;
    }
    let xml = message
        .content_xml
        .as_deref()
        .or(message.raw_content.as_deref())?;
    if !xml.contains("<sysmsg") {
        return None;
    }

    let template = extract_tag(xml, "template")
        .as_deref()
        .map(decode_xml_text)
        .unwrap_or_default();
    let links = extract_links(xml);
    let names = links.get("names").cloned().unwrap_or_default();
    let kickout_names = links.get("kickoutname").cloned().unwrap_or_default();
    let username = links
        .get("username")
        .and_then(|members| members.first())
        .cloned();
    let remark = links
        .get("remark")
        .and_then(|members| members.first())
        .cloned();
    let (event_type, target_members): (ChatroomEventType, Vec<ChatroomMember>) =
        if (template.contains("加入了群聊") || template.contains("邀请")) && !names.is_empty()
        {
            (ChatroomEventType::MemberInvited, names)
        } else if template.contains("移出") {
            (
                ChatroomEventType::MemberRemoved,
                if kickout_names.is_empty() {
                    names
                } else {
                    kickout_names
                },
            )
        } else if template.contains("退出群聊") {
            (ChatroomEventType::MemberLeft, Vec::new())
        } else if template.contains("修改群名") || template.contains("群名") {
            (ChatroomEventType::ChatroomNameChanged, Vec::new())
        } else {
            (ChatroomEventType::SystemUnknown, Vec::new())
        };
    let target_wxids: Vec<_> = target_members
        .iter()
        .map(|member| member.wxid.clone())
        .filter(|value| !value.is_empty())
        .collect();
    let target_names: Vec<_> = target_members
        .iter()
        .map(|member| {
            member
                .display_name
                .clone()
                .unwrap_or_else(|| member.wxid.clone())
        })
        .filter(|value| !value.is_empty())
        .collect();
    let mut actor_wxid = username
        .as_ref()
        .map(|member| member.wxid.clone())
        .filter(|value| !value.is_empty());
    let mut actor_name = username
        .as_ref()
        .and_then(|member| member.display_name.clone())
        .or_else(|| actor_wxid.clone());
    if actor_wxid.is_none() && template.starts_with('你') {
        actor_wxid = message.account_wxid.clone();
        actor_name = Some("你".to_string());
    }

    Some(ChatroomSystemEvent {
        event_type,
        chatroom_id,
        actor_wxid,
        actor_name,
        target_wxid: target_wxids.first().cloned(),
        target_name: target_names.first().cloned(),
        target_wxids,
        target_names,
        previous_value: None,
        current_value: remark
            .and_then(|member| member.display_name.or(Some(member.wxid)))
            .filter(|value| !value.is_empty()),
        template_text: (!template.is_empty()).then_some(template.clone()),
        content_text: Some(render_template(&template, &links)),
        received_at: message.received_at.clone(),
        details: json!({ "links": links }),
    })
}

fn classify_v1(
    type_name: &str,
    msg_type: Option<i64>,
    appmsg_type: Option<i64>,
    content: Option<&str>,
) -> NormalizedKind {
    if type_name.eq_ignore_ascii_case("ModContacts") {
        return NormalizedKind::ChatroomContactsUpdate;
    }
    classify_message(msg_type, appmsg_type, content)
}

fn classify_message(
    msg_type: Option<i64>,
    appmsg_type: Option<i64>,
    content: Option<&str>,
) -> NormalizedKind {
    match msg_type.unwrap_or_default() {
        1 => NormalizedKind::Text,
        3 => NormalizedKind::Image,
        34 => NormalizedKind::Voice,
        42 => NormalizedKind::ContactCard,
        43 | 62 => NormalizedKind::Video,
        47 => NormalizedKind::Emoji,
        48 => NormalizedKind::Location,
        49 => classify_appmsg(appmsg_type, content),
        51 => NormalizedKind::Status,
        10000 | 10002 => NormalizedKind::System,
        _ => NormalizedKind::Unknown,
    }
}

fn classify_appmsg(appmsg_type: Option<i64>, content: Option<&str>) -> NormalizedKind {
    match appmsg_type.unwrap_or_default() {
        5 => NormalizedKind::Link,
        6 => {
            if content.is_some_and(|text| text.contains("<appattach>")) {
                NormalizedKind::File
            } else {
                NormalizedKind::FileNotice
            }
        }
        19 => NormalizedKind::ChatRecord,
        33 | 36 => NormalizedKind::MiniProgram,
        57 => NormalizedKind::Quote,
        74 => NormalizedKind::FileNotice,
        _ => NormalizedKind::AppMsg,
    }
}

fn choose_conversation_id(
    from_user: Option<&str>,
    to_user: Option<&str>,
    account_wxid: Option<&str>,
    is_outgoing: bool,
) -> Option<String> {
    if is_group_conversation(from_user) {
        return from_user.map(ToOwned::to_owned);
    }
    if is_group_conversation(to_user) {
        return to_user.map(ToOwned::to_owned);
    }
    if is_outgoing {
        to_user.map(ToOwned::to_owned)
    } else if from_user == account_wxid {
        to_user.map(ToOwned::to_owned)
    } else {
        from_user.map(ToOwned::to_owned)
    }
}

fn scalar(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        Value::Bool(value) => Some(value.to_string()),
        _ => None,
    }
}

fn scalar_unwrapped(value: Option<&Value>) -> Option<String> {
    let value = value?;
    scalar(Some(value))
        .or_else(|| scalar(value.get("string")))
        .or_else(|| scalar(value.get("String")))
}

fn scalar_path(value: &Value, path: &[&str]) -> Option<String> {
    path.iter()
        .try_fold(value, |current, key| current.get(*key))
        .and_then(|value| scalar(Some(value)).or_else(|| scalar_unwrapped(Some(value))))
}

fn int_path(value: &Value, path: &[&str]) -> Option<i64> {
    path.iter()
        .try_fold(value, |current, key| current.get(*key))
        .and_then(|value| int_scalar(Some(value)))
}

fn int_scalar(value: Option<&Value>) -> Option<i64> {
    match value? {
        Value::Number(number) => number.as_i64(),
        Value::String(text) => text.parse().ok(),
        Value::Object(_) => scalar_unwrapped(value).and_then(|text| text.parse().ok()),
        _ => None,
    }
}

fn is_group_conversation(value: Option<&str>) -> bool {
    value.is_some_and(|text| text.ends_with("@chatroom"))
}

fn strip_group_speaker_prefix(text: &str) -> String {
    text.split_once(":\n")
        .map_or_else(|| text.to_string(), |(_, content)| content.to_string())
}

fn extract_group_sender(text: &str) -> Option<String> {
    text.split_once(":\n")
        .map(|(sender, _)| sender.to_string())
        .filter(|sender| !sender.is_empty())
}

fn is_likely_xml(text: &str) -> bool {
    text.trim_start().starts_with('<')
}

fn parse_appmsg_type(text: &str) -> Option<i64> {
    appmsg::appmsg_own_type(text)
}

fn stable_dedupe_key(schema: &str, appid: &str, identity: &str) -> String {
    format!("{schema}:{appid}:{identity}")
}

fn sha256_short(value: &Value) -> String {
    sha256_hex(&value.to_string()).chars().take(24).collect()
}

fn sha256_hex(text: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(text.as_bytes());
    hex::encode(hasher.finalize())
}

#[must_use]
pub fn extract_tag(xml: &str, tag: &str) -> Option<String> {
    let pattern = format!(r"(?is)<{tag}>(.*?)</{tag}>");
    let re = Regex::new(&pattern).ok()?;
    Some(
        strip_cdata(re.captures(xml)?.get(1)?.as_str())
            .trim()
            .to_string(),
    )
}

fn extract_links(xml: &str) -> BTreeMap<String, Vec<ChatroomMember>> {
    let link_re = Regex::new(r#"(?is)<link\b[^>]*\bname=["']([^"']+)["'][^>]*>(.*?)</link>"#)
        .expect("valid link regex");
    let member_re = Regex::new(r"(?is)<member>(.*?)</member>").expect("valid member regex");
    let mut links = BTreeMap::new();
    for link in link_re.captures_iter(xml) {
        let name = link
            .get(1)
            .map(|m| m.as_str())
            .unwrap_or_default()
            .to_string();
        let body = link.get(2).map(|m| m.as_str()).unwrap_or_default();
        let members = member_re
            .captures_iter(body)
            .map(|member| {
                let member_body = member.get(1).map(|m| m.as_str()).unwrap_or_default();
                ChatroomMember {
                    wxid: extract_tag(member_body, "username")
                        .map(|value| decode_xml_text(&value))
                        .unwrap_or_default(),
                    display_name: extract_tag(member_body, "nickname")
                        .map(|value| decode_xml_text(&value))
                        .filter(|value| !value.is_empty()),
                    flag: None,
                }
            })
            .collect();
        links.insert(name, members);
    }
    links
}

fn render_template(template: &str, links: &BTreeMap<String, Vec<ChatroomMember>>) -> String {
    let mut output = template.to_string();
    for (name, members) in links {
        let label = members
            .iter()
            .map(|member| {
                member
                    .display_name
                    .clone()
                    .unwrap_or_else(|| member.wxid.clone())
            })
            .collect::<Vec<_>>()
            .join(", ");
        output = output.replace(&format!("${name}$"), &label);
    }
    output.trim().to_string()
}

fn strip_cdata(text: &str) -> String {
    text.trim()
        .trim_start_matches("<![CDATA[")
        .trim_end_matches("]]>")
        .to_string()
}

fn decode_xml_text(text: &str) -> String {
    text.replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

fn _member_set(snapshot: &ChatroomSnapshot) -> BTreeSet<String> {
    snapshot
        .members
        .iter()
        .map(|member| member.wxid.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use gewe_skill_types::{ChatroomEventType, NormalizedKind, SchemaVersion};
    use serde_json::json;

    const APPID: &str = "wx_test_app";
    const ACCOUNT: &str = "wxid_account";
    const RECEIVED_AT: &str = "2026-05-26T00:00:00.000Z";

    #[test]
    fn normalizes_v1_group_text_with_sender_prefix() {
        let body = json!({
            "Appid": APPID,
            "Wxid": ACCOUNT,
            "TypeName": "AddMsg",
            "Data": {
                "MsgId": 101,
                "NewMsgId": 10001,
                "MsgType": 1,
                "FromUserName": { "string": "12345@chatroom" },
                "ToUserName": { "string": ACCOUNT },
                "Content": { "string": "wxid_sender:\n你好，测试" },
                "PushContent": { "string": "sender: 你好，测试" },
                "CreateTime": 1770000000
            }
        });

        let normalized = normalize_callback(&body, RECEIVED_AT).expect("v1 group text");

        assert_eq!(normalized.message.schema_version, SchemaVersion::V1);
        assert_eq!(normalized.message.kind, NormalizedKind::Text);
        assert_eq!(normalized.message.message_key, "v1:wx_test_app:10001");
        assert_eq!(
            normalized.message.conversation_id.as_deref(),
            Some("12345@chatroom")
        );
        assert_eq!(
            normalized.message.sender_wxid.as_deref(),
            Some("wxid_sender")
        );
        assert_eq!(
            normalized.message.content_text.as_deref(),
            Some("你好，测试")
        );
        assert!(normalized.message.is_group);
        assert!(!normalized.message.is_outgoing);
    }

    #[test]
    fn normalizes_v2_group_message_using_from_group_mapping() {
        let body = json!({
            "appid": APPID,
            "wxid": ACCOUNT,
            "msgId": "202",
            "newMsgId": "20002",
            "msgType": 1,
            "fromUser": "wxid_sender",
            "toUser": ACCOUNT,
            "fromGroup": "67890@chatroom",
            "isSelf": false,
            "eventCode": "group_msg_event",
            "content": "V2 群消息",
            "createTime": 1770000001
        });

        let normalized = normalize_callback(&body, RECEIVED_AT).expect("v2 group text");

        assert_eq!(normalized.message.schema_version, SchemaVersion::V2);
        assert_eq!(normalized.message.kind, NormalizedKind::Text);
        assert_eq!(normalized.message.message_key, "v2:wx_test_app:20002");
        assert_eq!(
            normalized.message.conversation_id.as_deref(),
            Some("67890@chatroom")
        );
        assert_eq!(
            normalized.message.sender_wxid.as_deref(),
            Some("wxid_sender")
        );
        assert!(normalized.message.is_group);
    }

    #[test]
    fn exact_ids_keep_the_rounded_legacy_key() {
        // A lossless sender passes every digit; the key keeps the double-rounded form that the
        // edge's JSON.parse produced, so earlier rows and links still match.
        let text = r#"{"Appid":"wx_test_app","Wxid":"wxid_account","TypeName":"AddMsg","Data":{"MsgId":1700000001,"NewMsgId":7203458012345725409,"MsgType":49,"FromUserName":{"string":"12345@chatroom"},"ToUserName":{"string":"wxid_account"},"Content":{"string":"wxid_sender:\n<msg><appmsg><title>好</title><refermsg><type>1</type><svrid>1</svrid></refermsg><type>57</type></appmsg></msg>"},"CreateTime":1770000000}}"#;
        let body: Value = serde_json::from_str(text).unwrap();
        let exact = normalize_callback_with(&body, RECEIVED_AT, true).unwrap();
        assert_eq!(
            exact.message.message_key,
            "v1:wx_test_app:7203458012345725000"
        );
        assert_eq!(
            exact.message.new_msg_id.as_deref(),
            Some("7203458012345725409")
        );
        assert!(exact.message.new_msg_id_exact);
        assert_eq!(exact.raw_event.dedupe_key, exact.message.message_key);
        assert_eq!(exact.message.appmsg_type, Some(57));
        assert_eq!(exact.message.kind, NormalizedKind::Quote);

        // The old edge forwarded the rounded number: same key, flagged inexact.
        let rounded: Value =
            serde_json::from_str(&text.replace("7203458012345725409", "7203458012345725000"))
                .unwrap();
        let old = normalize_callback(&rounded, RECEIVED_AT).unwrap();
        assert_eq!(old.message.message_key, exact.message.message_key);
        assert!(!old.message.new_msg_id_exact);
        // Without the flag an id that differs from its rounded form is still known exact.
        assert!(
            normalize_callback(&body, RECEIVED_AT)
                .unwrap()
                .message
                .new_msg_id_exact
        );
        assert_eq!(
            classify_appmsg_content("wxid_sender:\n<msg><appmsg><weappinfo><type>2</type></weappinfo><type>33</type></appmsg></msg>"),
            (Some(33), NormalizedKind::MiniProgram)
        );
        // A private-chat quote has no speaker prefix, but its escaped content may hold one.
        assert_eq!(
            classify_appmsg_content("<msg><appmsg><title>好</title><refermsg><type>49</type><content>wxid_a:\n&lt;msg/&gt;</content></refermsg><type>57</type></appmsg></msg>"),
            (Some(57), NormalizedKind::Quote)
        );
    }

    #[test]
    fn classifies_appmsg_file_only_when_appattach_exists() {
        let file_body = json!({
            "appid": APPID,
            "wxid": ACCOUNT,
            "msgId": "303",
            "newMsgId": "30003",
            "msgType": 49,
            "fromUser": "friend",
            "toUser": ACCOUNT,
            "content": "<msg><appmsg><type>6</type><appattach><totallen>42</totallen></appattach></appmsg></msg>"
        });
        let notice_body = json!({
            "appid": APPID,
            "wxid": ACCOUNT,
            "msgId": "304",
            "newMsgId": "30004",
            "msgType": 49,
            "fromUser": "friend",
            "toUser": ACCOUNT,
            "content": "<msg><appmsg><type>6</type></appmsg></msg>"
        });

        let file = normalize_callback(&file_body, RECEIVED_AT).expect("file appmsg");
        let notice = normalize_callback(&notice_body, RECEIVED_AT).expect("file notice appmsg");

        assert_eq!(file.message.appmsg_type, Some(6));
        assert_eq!(file.message.kind, NormalizedKind::File);
        assert_eq!(notice.message.appmsg_type, Some(6));
        assert_eq!(notice.message.kind, NormalizedKind::FileNotice);
    }

    #[test]
    fn parses_chatroom_invite_system_xml() {
        let system_xml = r#"
            <sysmsg type="sysmsgtemplate">
              <sysmsgtemplate>
                <content_template>
                  <template><![CDATA[$username$邀请$names$加入了群聊]]></template>
                  <link_list>
                    <link name="username">
                      <member>
                        <username><![CDATA[wxid_actor]]></username>
                        <nickname><![CDATA[Alice]]></nickname>
                      </member>
                    </link>
                    <link name="names">
                      <member>
                        <username><![CDATA[wxid_target]]></username>
                        <nickname><![CDATA[Bob]]></nickname>
                      </member>
                    </link>
                  </link_list>
                </content_template>
              </sysmsgtemplate>
            </sysmsg>
        "#;
        let body = json!({
            "Appid": APPID,
            "Wxid": ACCOUNT,
            "TypeName": "AddMsg",
            "Data": {
                "MsgId": 401,
                "NewMsgId": 40001,
                "MsgType": 10000,
                "FromUserName": { "string": "12345@chatroom" },
                "ToUserName": { "string": ACCOUNT },
                "Content": { "string": system_xml },
                "CreateTime": 1770000002
            }
        });

        let normalized = normalize_callback(&body, RECEIVED_AT).expect("system xml");
        let event = normalized
            .chatroom_system_event
            .expect("chatroom system event");

        assert_eq!(normalized.message.kind, NormalizedKind::System);
        assert_eq!(event.event_type, ChatroomEventType::MemberInvited);
        assert_eq!(event.chatroom_id, "12345@chatroom");
        assert_eq!(event.actor_wxid.as_deref(), Some("wxid_actor"));
        assert_eq!(event.actor_name.as_deref(), Some("Alice"));
        assert_eq!(event.target_wxid.as_deref(), Some("wxid_target"));
        assert_eq!(event.target_name.as_deref(), Some("Bob"));
        assert_eq!(
            event.content_text.as_deref(),
            Some("Alice邀请Bob加入了群聊")
        );
    }

    #[test]
    fn diffs_chatroom_snapshots_for_member_and_name_changes() {
        let previous = ChatroomSnapshot {
            chatroom_id: "12345@chatroom".to_string(),
            chatroom_name: Some("旧群名".to_string()),
            chatroom_version: Some(1),
            member_count: 2,
            member_hash: "previous".to_string(),
            received_at: "2026-05-26T00:00:00.000Z".to_string(),
            members: vec![member("wxid_a", "Alice"), member("wxid_b", "Bob")],
        };
        let current = ChatroomSnapshot {
            chatroom_id: "12345@chatroom".to_string(),
            chatroom_name: Some("新群名".to_string()),
            chatroom_version: Some(2),
            member_count: 2,
            member_hash: "current".to_string(),
            received_at: "2026-05-26T00:01:00.000Z".to_string(),
            members: vec![member("wxid_b", "Bob"), member("wxid_c", "Carol")],
        };

        let events = diff_chatroom_snapshots(&previous, &current);
        let event_types = events
            .iter()
            .map(|event| event.event_type.clone())
            .collect::<Vec<_>>();

        assert_eq!(events.len(), 3);
        assert!(event_types.contains(&ChatroomEventType::MemberJoined));
        assert!(event_types.contains(&ChatroomEventType::MemberLeft));
        assert!(event_types.contains(&ChatroomEventType::ChatroomNameChanged));
        assert!(events
            .iter()
            .any(|event| event.member_wxid.as_deref() == Some("wxid_c")));
        assert!(events
            .iter()
            .any(|event| event.member_wxid.as_deref() == Some("wxid_a")));
    }

    fn member(wxid: &str, display_name: &str) -> ChatroomMember {
        ChatroomMember {
            wxid: wxid.to_string(),
            display_name: Some(display_name.to_string()),
            flag: None,
        }
    }
}
