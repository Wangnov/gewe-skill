//! WeChat message XML for the typed send subcommands: escaping, reading stored message XML, and
//! building quote (57), chat record (19), music (3), solitaire (53) and finder (51) appmsg nodes
//! plus location (48) messages. Layouts follow what WeChat clients send; see `docs/appmsg.md`.

use regex::Regex;
use sha2::{Digest, Sha256};
use std::{fmt::Write as _, sync::LazyLock};

static ENTITY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"&(#[xX][0-9a-fA-F]{1,6}|#[0-9]{1,7}|amp|lt|gt|quot|apos);").expect("entity regex")
});
static CDATA: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)<!\[CDATA\[(.*?)\]\]>").expect("cdata regex"));
static ITEM: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)<i>(.*?)</i>").expect("solitaire item regex"));

/// What WeChat shows instead of a finder card on clients that cannot render one.
const FINDER_FALLBACK_TITLE: &str = "当前微信版本不支持展示该内容，请升级至最新版本。";
const RECORD_URL: &str = "https://support.weixin.qq.com/cgi-bin/mmsupport-bin/readtemplate?t=page/favorite_record__w_unsupport&from=singlemessage&isappinstalled=0";
/// Lines of the chat record preview; the bubble shows about four.
const RECORD_PREVIEW_LINES: usize = 5;
const PREVIEW_CHARS: usize = 60;

/// XML 1.0 forbids most control characters even when escaped; drop them.
fn printable(value: &str) -> impl Iterator<Item = char> + '_ {
    value
        .chars()
        .filter(|c| !c.is_control() || matches!(c, '\t' | '\n' | '\r'))
}

/// Escape element text.
pub(crate) fn escape_text(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in printable(value) {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(c),
        }
    }
    out
}

/// Escape an attribute value written between double quotes.
pub(crate) fn escape_attr(value: &str) -> String {
    escape_text(value)
        .replace('"', "&quot;")
        .replace('\n', "&#x0A;")
}

/// Wrap text in CDATA; a literal `]]>` is split across two sections.
pub(crate) fn cdata(value: &str) -> String {
    format!(
        "<![CDATA[{}]]>",
        printable(value)
            .collect::<String>()
            .replace("]]>", "]]]]><![CDATA[>")
    )
}

/// Decode the predefined entities and numeric character references.
pub(crate) fn decode_entities(text: &str) -> String {
    ENTITY
        .replace_all(text, |caps: &regex::Captures<'_>| {
            let name = &caps[1];
            let decoded = match name {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                _ => {
                    let number = name.trim_start_matches('#');
                    let code = match number.strip_prefix(['x', 'X']) {
                        Some(hex) => u32::from_str_radix(hex, 16).ok(),
                        None => number.parse().ok(),
                    };
                    code.and_then(char::from_u32)
                }
            };
            decoded.map_or_else(|| caps[0].to_string(), String::from)
        })
        .into_owned()
}

/// Element text as WeChat meant it: CDATA sections unwrapped, everything else entity-decoded.
fn element_value(inner: &str) -> String {
    let mut out = String::new();
    let mut last = 0;
    for section in CDATA.captures_iter(inner) {
        let whole = section.get(0).expect("match");
        out.push_str(&decode_entities(&inner[last..whole.start()]));
        out.push_str(&section[1]);
        last = whole.end();
    }
    out.push_str(&decode_entities(&inner[last..]));
    out
}

fn open_tag(tag: &str) -> Option<Regex> {
    Regex::new(&format!(r"<{}(?:\s[^>]*)?>", regex::escape(tag))).ok()
}

/// Inner markup of the first `<tag>` element (attributes allowed), up to its first closing tag.
pub(crate) fn element_inner<'a>(xml: &'a str, tag: &str) -> Option<&'a str> {
    let start = open_tag(tag)?.find(xml)?;
    if start.as_str().ends_with("/>") {
        return Some("");
    }
    let rest = &xml[start.end()..];
    rest.find(&format!("</{tag}>")).map(|end| &rest[..end])
}

/// The first `<tag …>…</tag>` element including its own tags.
pub(crate) fn element<'a>(xml: &'a str, tag: &str) -> Option<&'a str> {
    let start = open_tag(tag)?.find(xml)?;
    if start.as_str().ends_with("/>") {
        return Some(start.as_str());
    }
    let close = format!("</{tag}>");
    let end = xml[start.end()..].find(&close)? + start.end() + close.len();
    Some(&xml[start.start()..end])
}

/// Decoded text of the first `<tag>`; `None` when the tag is missing or empty.
pub(crate) fn tag_text(xml: &str, tag: &str) -> Option<String> {
    let value = element_value(element_inner(xml, tag)?);
    (!value.trim().is_empty()).then_some(value)
}

/// Like [`tag_text`], trimmed; for ids, URLs and numbers.
pub(crate) fn tag_value(xml: &str, tag: &str) -> Option<String> {
    tag_text(xml, tag).map(|value| value.trim().to_string())
}

/// Decoded value of `name="…"` inside one start tag.
pub(crate) fn attr(start_tag: &str, name: &str) -> Option<String> {
    let pattern = format!(
        r#"(?i)(?:^|\s){}\s*=\s*(?:"([^"]*)"|'([^']*)')"#,
        regex::escape(name)
    );
    let captures = Regex::new(&pattern).ok()?.captures(start_tag)?;
    captures
        .get(1)
        .or_else(|| captures.get(2))
        .map(|value| decode_entities(value.as_str()))
}

/// The start tag `<tag …>` of the first such element.
pub(crate) fn start_tag<'a>(xml: &'a str, tag: &str) -> Option<&'a str> {
    let open = Regex::new(&format!(r"<{}(?:\s[^>]*)?/?>", regex::escape(tag))).ok()?;
    open.find(xml).map(|found| found.as_str())
}

/// The `<appmsg>` node of a stored `<msg>`: what postAppMsg takes.
pub(crate) fn appmsg_node(xml: &str) -> Option<&str> {
    let start = Regex::new(r"<appmsg[\s>/]").ok()?.find(xml)?.start();
    let end = xml.rfind("</appmsg>")? + "</appmsg>".len();
    (end > start).then(|| &xml[start..end])
}

/// The appmsg's own `<type>`, its direct child. iOS writes `<refermsg>`, `<weappinfo>` or
/// `<patMsg>` (each with a nested `<type>`) before it, so the first `<type>` is often wrong.
/// Same scanner as ingest uses (`gewe_skill_core::appmsg`).
pub(crate) fn appmsg_type(xml: &str) -> Option<u32> {
    gewe_skill_core::appmsg::appmsg_own_type(xml).and_then(|value| u32::try_from(value).ok())
}

/// Strip a group speaker prefix (`wxid_x:\n`) that WeChat puts before quoted XML.
pub(crate) fn strip_speaker(text: &str) -> &str {
    match text.split_once(":\n") {
        Some((speaker, rest))
            if !speaker.contains(['<', ' ', '\n']) && rest.trim_start().starts_with('<') =>
        {
            rest
        }
        _ => text,
    }
}

/// Replace the text of the first `<tag>` (or an empty `<tag />`) inside `node`.
pub(crate) fn replace_text(node: &str, tag: &str, value: &str) -> String {
    let element = Regex::new(&format!(
        r"(?s)<{0}(?:\s[^>]*)?/>|<{0}(?:\s[^>]*)?>.*?</{0}>",
        regex::escape(tag)
    ))
    .expect("element regex");
    let replacement = format!("<{tag}>{}</{tag}>", escape_text(value));
    element
        .replace(node, regex::NoExpand(&replacement))
        .into_owned()
}

/// `<refermsg>` of a quote (57) reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct QuoteRef {
    /// Raw WeChat type of the quoted message: 1 text, 3 image, 34 voice, 42 card, 43 video,
    /// 47 emoji, 48 location, 49 appmsg.
    pub kind: i64,
    pub svrid: String,
    /// The group id, or the original sender in a private chat.
    pub fromusr: String,
    pub chatusr: String,
    pub displayname: String,
    /// Plain text for type 1, the quoted message XML otherwise.
    pub content: String,
    pub msgsource: Option<String>,
    pub createtime: Option<i64>,
}

pub(crate) fn quote_appmsg(reply: &str, quoted: &QuoteRef) -> String {
    let mut node = format!(
        "<appmsg appid=\"\" sdkver=\"0\"><title>{}</title><des /><action /><type>57</type><showtype>0</showtype><appattach /><refermsg><type>{}</type><svrid>{}</svrid><fromusr>{}</fromusr><chatusr>{}</chatusr><displayname>{}</displayname><content>{}</content>",
        escape_text(reply),
        quoted.kind,
        escape_text(&quoted.svrid),
        escape_text(&quoted.fromusr),
        escape_text(&quoted.chatusr),
        escape_text(&quoted.displayname),
        escape_text(&quoted.content),
    );
    if let Some(source) = quoted.msgsource.as_deref().filter(|s| !s.trim().is_empty()) {
        let _ = write!(node, "<msgsource>{}</msgsource>", escape_text(source));
    }
    if let Some(time) = quoted.createtime.filter(|time| *time > 0) {
        let _ = write!(node, "<createtime>{time}</createtime>");
    }
    node.push_str("</refermsg></appmsg>");
    node
}

/// Reply text and quoted fields of a stored quote (57) message.
#[cfg(test)]
pub(crate) fn parse_quote(xml: &str) -> Option<(String, QuoteRef)> {
    let node = appmsg_node(xml)?;
    let refer = element_inner(node, "refermsg")?;
    let title = tag_text(node, "title").unwrap_or_default();
    let quoted = QuoteRef {
        kind: tag_value(refer, "type")?.parse().ok()?,
        svrid: tag_value(refer, "svrid").unwrap_or_default(),
        fromusr: tag_value(refer, "fromusr").unwrap_or_default(),
        chatusr: tag_value(refer, "chatusr").unwrap_or_default(),
        displayname: tag_text(refer, "displayname").unwrap_or_default(),
        content: tag_text(refer, "content").unwrap_or_default(),
        msgsource: tag_text(refer, "msgsource"),
        createtime: tag_value(refer, "createtime").and_then(|v| v.parse().ok()),
    };
    Some((title, quoted))
}

/// One entry of a chat record (19).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RecordData {
    Text(String),
    Image(RecordImage),
    Video {
        thumb_url: String,
        thumb_key: String,
        data_url: String,
        data_key: String,
        size: String,
        md5: String,
        seconds: String,
    },
    File {
        title: String,
        ext: String,
        data_url: String,
        data_key: String,
        size: String,
        md5: String,
        /// The file appmsg's `appid`, which clients copy into the item.
        app_id: String,
    },
    Link {
        title: String,
        desc: String,
        url: String,
        thumb_url: String,
        thumb_key: String,
    },
}

/// CDN references of an image message for a chat record item. WeChat stores one image as up to
/// three CDN files: the original (`cdnbigimgurl`, `hdlength`), the mid-size copy
/// (`cdnmidimgurl`, `length`) and the thumbnail (`cdnthumburl`, `cdnthumblength`), often under
/// one file id. Records that clients build from the original message point `cdndataurl` at the
/// original with `datasize` = `hdlength` and `fullmd5` = `md5` (the md5 is the original's), and
/// list all three with their CDN file types (1 original, 2 mid, 3 thumbnail) in `<group>`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct RecordImage {
    /// The original when the message has one, else the mid-size copy.
    pub data_url: String,
    pub data_key: String,
    pub size: String,
    pub md5: String,
    /// Whether `data_url` is a separate high-resolution original.
    pub high_quality: bool,
    pub mid_url: String,
    pub mid_size: String,
    pub thumb_url: String,
    pub thumb_key: String,
    pub thumb_size: String,
    pub thumb_width: String,
    pub thumb_height: String,
}

impl RecordData {
    fn summary(&self) -> String {
        match self {
            Self::Text(text) => text.clone(),
            Self::Image { .. } => "[图片]".to_string(),
            Self::Video { .. } => "[视频]".to_string(),
            Self::File { title, .. } => format!("[文件] {title}"),
            Self::Link { title, .. } => format!("[链接] {title}"),
        }
    }

    fn datatype(&self) -> u8 {
        match self {
            Self::Text(_) => 1,
            Self::Image { .. } => 2,
            Self::Video { .. } => 4,
            Self::Link { .. } => 5,
            Self::File { .. } => 8,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RecordItem {
    pub name: String,
    pub head_url: Option<String>,
    pub time: i64,
    /// `2026-10-28 09:30:00`, in the reader's time zone.
    pub time_label: String,
    pub new_msg_id: Option<String>,
    pub data: RecordData,
}

/// Escape for text inside `<recordinfo>`: WeChat also encodes newlines there.
fn record_text(value: &str) -> String {
    escape_text(value).replace('\n', "&#x0A;")
}

fn first_chars(text: &str, limit: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() > limit {
        format!("{}…", flat.chars().take(limit).collect::<String>())
    } else {
        flat
    }
}

/// The `name: summary` preview WeChat shows on the record bubble.
pub(crate) fn record_preview(items: &[RecordItem]) -> String {
    items
        .iter()
        .take(RECORD_PREVIEW_LINES)
        .map(|item| {
            format!(
                "{}: {}",
                item.name,
                first_chars(&item.data.summary(), PREVIEW_CHARS)
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn data_id(index: usize, item: &RecordItem) -> String {
    let mut hasher = Sha256::new();
    hasher.update(format!(
        "{index}|{}|{}|{}",
        item.new_msg_id.as_deref().unwrap_or_default(),
        item.time,
        item.data.summary()
    ));
    hex::encode(hasher.finalize())[..32].to_string()
}

fn push_tag(out: &mut String, tag: &str, value: &str) {
    if !value.is_empty() {
        let _ = write!(out, "<{tag}>{}</{tag}>", record_text(value));
    }
}

fn record_dataitem(index: usize, item: &RecordItem) -> String {
    let mut out = format!(
        "<dataitem datatype=\"{}\" dataid=\"{}\">",
        item.data.datatype(),
        data_id(index, item)
    );
    match &item.data {
        RecordData::Text(text) => push_tag(&mut out, "datadesc", text),
        RecordData::Image(image) => record_image_fields(&mut out, image),
        RecordData::Video {
            thumb_url,
            thumb_key,
            data_url,
            data_key,
            size,
            md5,
            seconds,
        } => {
            push_tag(&mut out, "datafmt", "mp4");
            push_tag(&mut out, "cdnthumburl", thumb_url);
            push_tag(&mut out, "cdnthumbkey", thumb_key);
            push_tag(&mut out, "cdndataurl", data_url);
            push_tag(&mut out, "cdndatakey", data_key);
            push_tag(&mut out, "datasize", size);
            push_tag(&mut out, "fullmd5", md5);
            push_tag(&mut out, "duration", seconds);
        }
        RecordData::File {
            title,
            ext,
            data_url,
            data_key,
            size,
            md5,
            app_id,
        } => {
            push_tag(&mut out, "datatitle", title);
            push_tag(&mut out, "datafmt", ext);
            push_tag(&mut out, "cdndataurl", data_url);
            push_tag(&mut out, "cdndatakey", data_key);
            push_tag(&mut out, "datasize", size);
            push_tag(&mut out, "fullmd5", md5);
            push_tag(&mut out, "appid", app_id);
        }
        RecordData::Link {
            title,
            desc,
            url,
            thumb_url,
            thumb_key,
        } => {
            push_tag(&mut out, "datatitle", title);
            push_tag(&mut out, "datadesc", desc);
            push_tag(&mut out, "link", url);
            push_tag(&mut out, "cdnthumburl", thumb_url);
            push_tag(&mut out, "cdnthumbkey", thumb_key);
            out.push_str("<weburlitem>");
            push_tag(&mut out, "title", title);
            push_tag(&mut out, "desc", desc);
            out.push_str("</weburlitem>");
        }
    }
    push_tag(&mut out, "sourcename", &item.name);
    if let Some(head) = item.head_url.as_deref() {
        push_tag(&mut out, "sourceheadurl", head);
    }
    push_tag(&mut out, "sourcetime", &item.time_label);
    if item.time > 0 {
        let _ = write!(out, "<srcMsgCreateTime>{}</srcMsgCreateTime>", item.time);
    }
    if let Some(id) = item.new_msg_id.as_deref().filter(|id| !id.is_empty()) {
        push_tag(&mut out, "fromnewmsgid", id);
    }
    out.push_str("</dataitem>");
    out
}

/// Image item fields as WeChat clients write them for a record built from the message itself.
fn record_image_fields(out: &mut String, image: &RecordImage) {
    push_tag(out, "datafmt", "jpg");
    push_tag(out, "cdnthumburl", &image.thumb_url);
    push_tag(out, "cdnthumbkey", &image.thumb_key);
    push_tag(out, "thumbsize", &image.thumb_size);
    push_tag(out, "thumbwidth", &image.thumb_width);
    push_tag(out, "thumbheight", &image.thumb_height);
    push_tag(out, "cdndataurl", &image.data_url);
    push_tag(out, "cdndatakey", &image.data_key);
    push_tag(out, "fullmd5", &image.md5);
    push_tag(out, "datasize", &image.size);
    push_tag(out, "filetype", "1");
    if image.high_quality {
        push_tag(out, "ishighqualityresources", "1");
    }
    out.push_str("<group>");
    push_tag(out, "fileid", &image.data_url);
    push_tag(out, "key", &image.data_key);
    push_tag(out, "filetype", "1");
    push_tag(out, "filesize", &image.size);
    push_tag(out, "filemd5", &image.md5);
    // Without a separate original, `fileid` already is the mid-size copy.
    if image.high_quality && !image.mid_url.is_empty() {
        push_tag(out, "midfiletype", "2");
        push_tag(out, "midfilesize", &image.mid_size);
        push_tag(out, "midfileid", &image.mid_url);
        push_tag(out, "midfilekey", &image.data_key);
    }
    if !image.thumb_url.is_empty() {
        push_tag(out, "thumbfiletype", "3");
        push_tag(out, "thumbfiletypesize", &image.thumb_size);
        push_tag(out, "thumbfileid", &image.thumb_url);
        push_tag(out, "thumbfilekey", &image.thumb_key);
    }
    out.push_str("</group>");
}

/// A chat record (19) node; `group` marks records taken from a group chat.
pub(crate) fn record_appmsg(title: &str, items: &[RecordItem], group: bool) -> String {
    let preview = record_preview(items);
    let mut info = format!(
        "<recordinfo><title>{}</title><desc>{}</desc><datalist count=\"{}\">",
        record_text(title),
        record_text(&preview),
        items.len()
    );
    for (index, item) in items.iter().enumerate() {
        info.push_str(&record_dataitem(index, item));
    }
    info.push_str("</datalist>");
    if group {
        info.push_str("<isChatRoom>1</isChatRoom>");
    }
    info.push_str("</recordinfo>");
    format!(
        "<appmsg appid=\"\" sdkver=\"0\"><title>{}</title><des>{}</des><action>view</action><type>19</type><url>{}</url><appattach /><recorditem>{}</recorditem></appmsg>",
        escape_text(title),
        escape_text(&preview),
        escape_text(RECORD_URL),
        cdata(&info)
    )
}

fn attr_or_empty(tag: &str, name: &str) -> String {
    attr(tag, name).unwrap_or_default()
}

fn nonempty_attr(tag: &str, name: &str) -> Option<String> {
    attr(tag, name)
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty() && value != "0")
}

/// Record data for an image message (`<img …>` attributes); `None` without CDN references.
pub(crate) fn record_image(xml: &str) -> Option<RecordData> {
    let tag = start_tag(xml, "img")?;
    let mid_url = nonempty_attr(tag, "cdnmidimgurl").unwrap_or_default();
    let mid_size = nonempty_attr(tag, "length").unwrap_or_default();
    let original = nonempty_attr(tag, "cdnbigimgurl").zip(nonempty_attr(tag, "hdlength"));
    let high_quality = original.is_some();
    let (data_url, size) = match original {
        Some(original) => original,
        None if !mid_url.is_empty() => (mid_url.clone(), mid_size.clone()),
        None => return None,
    };
    let key = attr_or_empty(tag, "aeskey");
    Some(RecordData::Image(RecordImage {
        data_url,
        data_key: key.clone(),
        size,
        md5: attr_or_empty(tag, "md5"),
        high_quality,
        mid_url,
        mid_size,
        thumb_url: attr_or_empty(tag, "cdnthumburl"),
        thumb_key: nonempty_attr(tag, "cdnthumbaeskey").unwrap_or(key),
        thumb_size: attr_or_empty(tag, "cdnthumblength"),
        thumb_width: attr_or_empty(tag, "cdnthumbwidth"),
        thumb_height: attr_or_empty(tag, "cdnthumbheight"),
    }))
}

/// Record data for a video message (`<videomsg …>`).
pub(crate) fn record_video(xml: &str) -> Option<RecordData> {
    let tag = start_tag(xml, "videomsg")?;
    let data_url = attr(tag, "cdnvideourl").filter(|v| !v.is_empty())?;
    let key = attr_or_empty(tag, "aeskey");
    Some(RecordData::Video {
        thumb_url: attr_or_empty(tag, "cdnthumburl"),
        thumb_key: attr(tag, "cdnthumbaeskey")
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| key.clone()),
        data_url,
        data_key: key,
        size: attr_or_empty(tag, "length"),
        md5: attr_or_empty(tag, "md5"),
        seconds: attr_or_empty(tag, "playlength"),
    })
}

/// Record data for a file appmsg (6).
pub(crate) fn record_file(xml: &str) -> Option<RecordData> {
    let node = appmsg_node(xml)?;
    let attach = element_inner(node, "appattach")?;
    let data_url = tag_value(attach, "cdnattachurl")?;
    Some(RecordData::File {
        title: tag_text(node, "title").unwrap_or_default(),
        ext: tag_value(attach, "fileext").unwrap_or_default(),
        data_url,
        data_key: tag_value(attach, "aeskey").unwrap_or_default(),
        size: tag_value(attach, "totallen").unwrap_or_default(),
        md5: tag_value(node, "md5").unwrap_or_default(),
        app_id: start_tag(node, "appmsg")
            .and_then(|tag| attr(tag, "appid"))
            .unwrap_or_default(),
    })
}

/// Record data for a link appmsg (5).
pub(crate) fn record_link(xml: &str) -> Option<RecordData> {
    let node = appmsg_node(xml)?;
    let attach = element_inner(node, "appattach").unwrap_or_default();
    Some(RecordData::Link {
        title: tag_text(node, "title")?,
        desc: tag_text(node, "des").unwrap_or_default(),
        url: tag_value(node, "url").unwrap_or_default(),
        thumb_url: tag_value(attach, "cdnthumburl").unwrap_or_default(),
        thumb_key: tag_value(attach, "cdnthumbaeskey")
            .or_else(|| tag_value(attach, "aeskey"))
            .unwrap_or_default(),
    })
}

/// A music card (type 3). `url` opens the song page, `audio_url` plays in the bubble. `app_id`
/// names the source app; WeChat shows its name and icon under the card, as on QQ 音乐 shares.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Music {
    pub title: String,
    pub singer: String,
    pub url: String,
    pub audio_url: String,
    pub cover: Option<String>,
    pub app_id: String,
}

/// Music apps whose WeChat appid appears in received cards (checked 2026-10-28):
/// `(flag, appid, name)`.
pub(crate) const MUSIC_APPS: [(&str, &str, &str); 2] = [
    ("qq", "wx5aa333606550dfd5", "QQ音乐"),
    ("netease", "wx8dd6ecd81906fd84", "网易云音乐"),
];

pub(crate) fn music_appmsg(music: &Music) -> String {
    let url = escape_text(&music.url);
    let audio = escape_text(&music.audio_url);
    let cover = music.cover.as_deref().map(escape_text).unwrap_or_default();
    format!(
        "<appmsg appid=\"{}\" sdkver=\"0\"><title>{}</title><des>{}</des><action>view</action><type>3</type><showtype>0</showtype><url>{url}</url><lowurl>{url}</lowurl><dataurl>{audio}</dataurl><lowdataurl>{audio}</lowdataurl><thumburl>{cover}</thumburl><songalbumurl>{cover}</songalbumurl><appattach><totallen>0</totallen></appattach></appmsg>",
        escape_attr(&music.app_id),
        escape_text(&music.title),
        escape_text(&music.singer),
    )
}

/// A location message (48). `lat` is WeChat's `x`, `lng` its `y`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Location {
    pub lat: f64,
    pub lng: f64,
    pub scale: u32,
    pub label: String,
    pub poiname: String,
    pub poiid: String,
}

impl Location {
    pub(crate) fn validate(&self) -> Result<(), String> {
        if !(-90.0..=90.0).contains(&self.lat) || !(-180.0..=180.0).contains(&self.lng) {
            return Err("纬度应在 -90 到 90，经度在 -180 到 180".to_string());
        }
        if self.label.trim().is_empty() && self.poiname.trim().is_empty() {
            return Err("位置需要 --label 或 --poi".to_string());
        }
        Ok(())
    }
}

pub(crate) fn location_xml(location: &Location) -> String {
    format!(
        "<?xml version=\"1.0\"?>\n<msg>\n\t<location x=\"{:.6}\" y=\"{:.6}\" scale=\"{}\" label=\"{}\" maptype=\"0\" poiname=\"{}\" poiid=\"{}\" />\n</msg>\n",
        location.lat,
        location.lng,
        location.scale,
        escape_attr(&location.label),
        escape_attr(&location.poiname),
        escape_attr(&location.poiid),
    )
}

pub(crate) fn parse_location(xml: &str) -> Option<Location> {
    let tag = start_tag(xml, "location")?;
    Some(Location {
        lat: attr(tag, "x")?.trim().parse().ok()?,
        lng: attr(tag, "y")?.trim().parse().ok()?,
        scale: attr(tag, "scale")
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(15),
        label: attr_or_empty(tag, "label"),
        poiname: attr_or_empty(tag, "poiname"),
        poiid: attr_or_empty(tag, "poiid"),
    })
}

/// `(username, nickname)` of a contact card (42).
pub(crate) fn parse_card(xml: &str) -> Option<(String, String)> {
    let tag = start_tag(xml, "msg")?;
    let username = attr(tag, "username").filter(|v| !v.trim().is_empty())?;
    Some((username, attr_or_empty(tag, "nickname")))
}

/// The `<finderFeed>` block of a finder share (51), also when it sits escaped inside a quote.
pub(crate) fn finder_feed(xml: &str) -> Option<String> {
    if let Some(feed) = element(xml, "finderFeed") {
        return Some(feed.to_string());
    }
    let quoted = tag_text(element_inner(appmsg_node(xml)?, "refermsg")?, "content")?;
    element(strip_speaker(&quoted), "finderFeed").map(str::to_string)
}

pub(crate) fn finder_appmsg(feed: &str) -> String {
    format!(
        "<appmsg appid=\"\" sdkver=\"0\"><title>{FINDER_FALLBACK_TITLE}</title><type>51</type><url>https://support.weixin.qq.com/update/</url><appattach /><extinfo />{feed}</appmsg>"
    )
}

/// Author nickname and description of a finder feed, for receipts.
pub(crate) fn finder_summary(feed: &str) -> (String, String) {
    (
        tag_text(feed, "nickname").unwrap_or_default(),
        tag_text(feed, "desc").unwrap_or_default(),
    )
}

/// Mini program fields from a stored card (33/36).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct MiniApp {
    pub app_id: String,
    pub user_name: String,
    pub title: String,
    pub page_path: String,
    pub display_name: String,
    /// An http(s) thumbnail when the XML carries one; most cards only have CDN references.
    pub cover: Option<String>,
    /// The mini program's icon (`weappinfo/weappiconurl`), a last-resort cover.
    pub icon: Option<String>,
    /// The card's own cover on the WeChat CDN (`appattach`).
    pub cdn_cover: Option<CdnThumb>,
}

/// A thumbnail stored on the WeChat CDN, as GeWe's downloadCdn wants it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct CdnThumb {
    pub file_id: String,
    pub aes_key: String,
    pub size: String,
}

/// The cover thumbnail (`appattach/cdnthumburl`) of a stored appmsg card.
pub(crate) fn cdn_thumb(node: &str) -> Option<CdnThumb> {
    let attach = element_inner(node, "appattach")?;
    Some(CdnThumb {
        file_id: tag_value(attach, "cdnthumburl")?,
        aes_key: tag_value(attach, "cdnthumbaeskey").or_else(|| tag_value(attach, "aeskey"))?,
        size: tag_value(attach, "cdnthumblength").filter(|size| size != "0")?,
    })
}

pub(crate) fn parse_miniapp(xml: &str) -> Option<MiniApp> {
    let node = appmsg_node(xml)?;
    let info = element_inner(node, "weappinfo")?;
    let cover = ["thumburl", "tpthumburl"]
        .into_iter()
        .filter_map(|tag| tag_value(node, tag))
        .find(|value| value.starts_with("http://") || value.starts_with("https://"));
    Some(MiniApp {
        app_id: tag_value(info, "appid").unwrap_or_default(),
        user_name: tag_value(info, "username")
            .or_else(|| tag_value(node, "sourceusername"))
            .unwrap_or_default(),
        title: tag_text(node, "title").unwrap_or_default(),
        page_path: tag_value(info, "pagepath").unwrap_or_default(),
        display_name: tag_text(node, "sourcedisplayname")
            .or_else(|| tag_text(node, "appname"))
            .unwrap_or_default(),
        cover,
        icon: tag_value(info, "weappiconurl")
            .filter(|value| value.starts_with("http://") || value.starts_with("https://")),
        cdn_cover: cdn_thumb(node),
    })
}

/// Replace `<pagepath>` inside `<weappinfo>`, written as CDATA like WeChat does.
pub(crate) fn replace_page_path(node: &str, page_path: &str) -> String {
    let element = Regex::new(r"(?s)<pagepath(?:\s[^>]*)?/>|<pagepath(?:\s[^>]*)?>.*?</pagepath>")
        .expect("pagepath regex");
    let replacement = format!("<pagepath>{}</pagepath>", cdata(page_path));
    element
        .replace(node, regex::NoExpand(&replacement))
        .into_owned()
}

/// UTF-16 length: WeChat stores solitaire ranges in UTF-16 code units.
fn u16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

fn u16_slice(text: &str, start: usize, len: usize) -> Option<String> {
    let units = text.encode_utf16().collect::<Vec<_>>();
    String::from_utf16(units.get(start..start.checked_add(len)?)?).ok()
}

fn range(value: &str) -> Option<(usize, usize)> {
    let (start, len) = value.trim().split_once('-')?;
    Some((start.parse().ok()?, len.parse().ok()?))
}

/// One solitaire (接龙, 53) entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SolitaireEntry {
    pub wxid: String,
    pub text: String,
    pub time: i64,
}

/// A solitaire: the title text plus the ranges WeChat uses to cut it into header and entries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Solitaire {
    pub title: String,
    /// Raw `<solitaire>` children kept as is: `tt`, `ex`, `au`, `hrt`, `loss`, `sid`.
    head_fields: Vec<(String, String)>,
    /// `(start, len)` of the tail text after the entries, if any.
    tail: Option<(usize, usize)>,
    entries: Vec<(SolitaireEntry, (usize, usize))>,
}

impl Solitaire {
    /// A new solitaire by `author`; `#接龙` is prepended to the topic when missing.
    pub(crate) fn new(author: &str, topic: &str, sid: &str) -> Self {
        let header = if topic.trim_start().starts_with("#接龙") {
            topic.trim().to_string()
        } else {
            format!("#接龙\n{}", topic.trim())
        };
        Self {
            head_fields: vec![
                ("tt".to_string(), format!("0-{}", u16_len(&header))),
                ("s".to_string(), ".".to_string()),
                ("au".to_string(), author.to_string()),
                ("hrt".to_string(), "1".to_string()),
                ("loss".to_string(), "0".to_string()),
                ("sid".to_string(), sid.to_string()),
            ],
            title: header,
            tail: None,
            entries: Vec::new(),
        }
    }

    #[cfg(test)]
    pub(crate) fn entries(&self) -> impl Iterator<Item = &SolitaireEntry> {
        self.entries.iter().map(|(entry, _)| entry)
    }

    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    /// Append `N. text` after the last entry (or after the header and example).
    pub(crate) fn push(&mut self, wxid: &str, text: &str, time: i64) -> Result<(), String> {
        let text = text.trim().replace('\n', " ");
        if text.is_empty() {
            return Err("接龙内容为空".to_string());
        }
        let insert_at = self.entries.last().map_or_else(
            || {
                ["tt", "ex"]
                    .into_iter()
                    .filter_map(|name| self.head_range(name))
                    .map(|(start, len)| start + len)
                    .max()
                    .unwrap_or(0)
            },
            |(_, (start, len))| start + len,
        );
        let units = self.title.encode_utf16().collect::<Vec<_>>();
        if insert_at > units.len() {
            return Err("接龙消息的范围与正文对不上，未修改".to_string());
        }
        let separator = if self.entries.is_empty() {
            "\n\n"
        } else {
            "\n"
        };
        let prefix = format!("{separator}{}. ", self.entries.len() + 1);
        let start = insert_at + u16_len(&prefix);
        let inserted = format!("{prefix}{text}");
        let shift = u16_len(&inserted);
        let mut rebuilt = String::from_utf16(&units[..insert_at]).map_err(|e| e.to_string())?;
        rebuilt.push_str(&inserted);
        rebuilt.push_str(&String::from_utf16(&units[insert_at..]).map_err(|e| e.to_string())?);
        self.title = rebuilt;
        if let Some((tail_start, _)) = self.tail.as_mut().filter(|(s, _)| *s >= insert_at) {
            *tail_start += shift;
        }
        self.entries.push((
            SolitaireEntry {
                wxid: wxid.to_string(),
                text: text.clone(),
                time,
            },
            (start, u16_len(&text)),
        ));
        Ok(())
    }

    fn head_range(&self, name: &str) -> Option<(usize, usize)> {
        self.head_fields
            .iter()
            .find(|(key, _)| key == name)
            .and_then(|(_, value)| range(value))
            .filter(|(_, len)| *len > 0 || name == "tt")
    }

    fn info(&self) -> String {
        let mut out = String::from("<solitaire>");
        for (key, value) in &self.head_fields {
            let _ = write!(out, "<{key}>{}</{key}>", escape_text(value));
        }
        if let Some((start, len)) = self.tail {
            let _ = write!(out, "<tl>{start}-{len}</tl>");
        }
        let _ = write!(out, "<content><s>{}</s>", self.entries.len());
        for (entry, (start, len)) in &self.entries {
            let _ = write!(
                out,
                "<i><u>{}</u><h>0</h><s>.</s><t>{}</t><r>{start}-{len}</r></i>",
                escape_text(&entry.wxid),
                entry.time
            );
        }
        out.push_str("</content></solitaire>");
        out
    }

    pub(crate) fn appmsg(&self) -> String {
        format!(
            "<appmsg appid=\"\" sdkver=\"0\"><title>{}</title><type>53</type><appattach /><extinfo><solitaire_info>{}</solitaire_info></extinfo></appmsg>",
            escape_text(&self.title),
            cdata(&self.info())
        )
    }
}

/// Read a stored solitaire; ranges that do not fit the title are rejected.
pub(crate) fn parse_solitaire(xml: &str) -> Option<Solitaire> {
    let node = appmsg_node(xml)?;
    let title = tag_text(node, "title")?;
    let info = tag_text(node, "solitaire_info")?;
    let body = element_inner(&info, "solitaire")?;
    let content = element_inner(body, "content").unwrap_or_default();
    let head = body.replace(&format!("<content>{content}</content>"), "");
    let mut head_fields = Vec::new();
    let mut tail = None;
    for caps in Regex::new(r"(?s)<(\w+)>(.*?)</\w+>")
        .ok()?
        .captures_iter(&head)
    {
        let (key, value) = (caps[1].to_string(), decode_entities(&caps[2]));
        if key == "tl" {
            tail = range(&value).filter(|(_, len)| *len > 0);
        } else {
            head_fields.push((key, value));
        }
    }
    if !head_fields.iter().any(|(key, _)| key == "tt") {
        return None;
    }
    let total = u16_len(&title);
    let mut entries = Vec::new();
    for caps in ITEM.captures_iter(content) {
        let item = &caps[1];
        let (start, len) = range(&tag_value(item, "r")?)?;
        if start + len > total {
            return None;
        }
        let entry = SolitaireEntry {
            wxid: tag_value(item, "u").unwrap_or_default(),
            text: u16_slice(&title, start, len)?,
            time: tag_value(item, "t")
                .and_then(|v| v.parse().ok())
                .unwrap_or_default(),
        };
        entries.push((entry, (start, len)));
    }
    Some(Solitaire {
        title,
        head_fields,
        tail,
        entries,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // Every fixture below is made up; none of it comes from a real chat.
    const QUOTE_IOS: &str = r#"<?xml version="1.0"?>
<msg><appmsg><title>好的，收到</title><findernamecard><content_type>0</content_type></findernamecard><refermsg><msgsource>&lt;msgsource&gt;&lt;silence&gt;1&lt;/silence&gt;&lt;/msgsource&gt;</msgsource><createtime>1790000000</createtime><fromusr>10000000001@chatroom</fromusr><svrid>1234567890123456789</svrid><content>wxid_test_a:
&lt;?xml version="1.0"?&gt;&lt;msg&gt;&lt;appmsg&gt;&lt;title&gt;示例.pdf&lt;/title&gt;&lt;type&gt;6&lt;/type&gt;&lt;/appmsg&gt;&lt;/msg&gt;</content><chatusr>wxid_test_a</chatusr><type>49</type><displayname>测试甲</displayname></refermsg><patMsg><records><recordNum>0</recordNum></records></patMsg><type>57</type></appmsg><fromusername>wxid_test_b</fromusername></msg>"#;

    #[test]
    fn escaping_round_trips_and_cdata_survives_its_terminator() {
        let raw = "A&B <c> \"q\" ]]> 尾\u{1}";
        assert_eq!(escape_text(raw), "A&amp;B &lt;c&gt; \"q\" ]]&gt; 尾");
        assert_eq!(decode_entities(&escape_text(raw)), "A&B <c> \"q\" ]]> 尾");
        assert_eq!(escape_attr("a\"b\nc"), "a&quot;b&#x0A;c");
        let wrapped = cdata("x]]>y");
        assert_eq!(wrapped, "<![CDATA[x]]]]><![CDATA[>y]]>");
        assert_eq!(element_value(&wrapped), "x]]>y");
        assert_eq!(
            decode_entities("&#x20;&#10;&#26159;&bogus;"),
            " \n是&bogus;"
        );
    }

    #[test]
    fn own_type_skips_nested_types_written_before_it() {
        assert_eq!(appmsg_type(QUOTE_IOS), Some(57));
        let mini = "<msg><appmsg appid=\"\"><title>t</title><weappinfo><type>2</type></weappinfo><type>33</type></appmsg></msg>";
        assert_eq!(appmsg_type(mini), Some(33));
        let record = "<msg><appmsg><type>19</type><recorditem><![CDATA[<recordinfo><type>9</type></recordinfo>]]></recorditem></appmsg></msg>";
        assert_eq!(appmsg_type(record), Some(19));
        let wrapped =
            "<msg><appmsg><des><![CDATA[说明]]></des><type><![CDATA[2001]]></type></appmsg></msg>";
        assert_eq!(appmsg_type(wrapped), Some(2001));
        assert_eq!(appmsg_type("<msg><img aeskey=\"a\"/></msg>"), None);
    }

    #[test]
    fn quote_parses_and_rebuilds_with_escaped_content() {
        let (title, quoted) = parse_quote(QUOTE_IOS).unwrap();
        assert_eq!(title, "好的，收到");
        assert_eq!(quoted.kind, 49);
        assert_eq!(quoted.svrid, "1234567890123456789");
        assert_eq!(quoted.fromusr, "10000000001@chatroom");
        assert_eq!(quoted.displayname, "测试甲");
        assert_eq!(appmsg_type(strip_speaker(&quoted.content)), Some(6));
        assert_eq!(quoted.createtime, Some(1_790_000_000));

        let node = quote_appmsg("回复 <ok> & 好", &quoted);
        assert!(node.starts_with(
            "<appmsg appid=\"\" sdkver=\"0\"><title>回复 &lt;ok&gt; &amp; 好</title>"
        ));
        assert!(node.contains("<type>57</type>"));
        assert!(node.contains("&lt;title&gt;示例.pdf&lt;/title&gt;"));
        let (again_title, again) = parse_quote(&node).unwrap();
        assert_eq!(again_title, "回复 <ok> & 好");
        assert_eq!(again, quoted);
        assert_eq!(appmsg_type(&node), Some(57));

        let bare = QuoteRef {
            kind: 1,
            svrid: "1".into(),
            fromusr: "wxid_test_a".into(),
            chatusr: "wxid_test_a".into(),
            displayname: "甲".into(),
            content: "原文".into(),
            msgsource: None,
            createtime: None,
        };
        let node = quote_appmsg("嗯", &bare);
        assert!(!node.contains("<msgsource>") && !node.contains("<createtime>"));
    }

    fn item(name: &str, data: RecordData) -> RecordItem {
        RecordItem {
            name: name.to_string(),
            head_url: Some("https://example.test/h?a=1&b=2".to_string()),
            time: 1_790_000_000,
            time_label: "2026-09-21 21:33:20".to_string(),
            new_msg_id: Some("1234567890123456789".to_string()),
            data,
        }
    }

    #[test]
    fn chat_record_wraps_escaped_items_in_cdata() {
        let image = record_image("<msg><img aeskey=\"k1\" cdnthumbaeskey=\"k2\" cdnthumburl=\"t1\" cdnthumblength=\"10\" cdnmidimgurl=\"m1\" length=\"99\" md5=\"d1\"/></msg>").unwrap();
        let file = record_file("<msg><appmsg><title>报告 & 附录.pdf</title><type>6</type><appattach><totallen>12</totallen><fileext>pdf</fileext><cdnattachurl>c1</cdnattachurl><aeskey>k3</aeskey></appattach><md5>d2</md5></appmsg></msg>").unwrap();
        let link = record_link("<msg><appmsg><title>标题</title><des>摘要</des><type>5</type><url>https://example.test/?a=1&amp;b=2</url></appmsg></msg>").unwrap();
        let items = vec![
            item("甲", RecordData::Text("第一行\n第二行 ]]> <b>".to_string())),
            item("乙", image),
            item("乙", file),
            item("甲", link),
        ];
        let node = record_appmsg("测试群的聊天记录", &items, true);
        assert_eq!(appmsg_type(&node), Some(19));
        assert!(node.contains("<des>甲: 第一行 第二行 ]]&gt; &lt;b&gt;\n乙: [图片]\n乙: [文件] 报告 &amp; 附录.pdf\n甲: [链接] 标题</des>"));
        let info = tag_text(&node, "recorditem").unwrap();
        assert!(info.starts_with("<recordinfo><title>测试群的聊天记录</title>"));
        assert!(info.contains("<datalist count=\"4\">"));
        assert!(info.contains("<datadesc>第一行&#x0A;第二行 ]]&gt; &lt;b&gt;</datadesc>"));
        assert!(info.contains("<dataitem datatype=\"2\""));
        assert!(info.contains(
            "<cdndataurl>m1</cdndataurl><cdndatakey>k1</cdndatakey><fullmd5>d1</fullmd5><datasize>99</datasize><filetype>1</filetype><group><fileid>m1</fileid>"
        ));
        assert!(info.contains("<cdnthumbkey>k2</cdnthumbkey><thumbsize>10</thumbsize>"));
        assert!(info.contains("<thumbfiletype>3</thumbfiletype><thumbfiletypesize>10</thumbfiletypesize><thumbfileid>t1</thumbfileid><thumbfilekey>k2</thumbfilekey></group>"));
        assert!(!info.contains("ishighqualityresources") && !info.contains("midfileid"));
        assert!(info.contains("<datatitle>报告 &amp; 附录.pdf</datatitle><datafmt>pdf</datafmt><cdndataurl>c1</cdndataurl>"));
        assert!(info.contains("<link>https://example.test/?a=1&amp;b=2</link>"));
        assert!(info.contains("<sourceheadurl>https://example.test/h?a=1&amp;b=2</sourceheadurl>"));
        assert!(info.contains("<fromnewmsgid>1234567890123456789</fromnewmsgid>"));
        assert!(info.ends_with("<isChatRoom>1</isChatRoom></recordinfo>"));
        let ids = Regex::new(r#"dataid="([0-9a-f]{32})""#).unwrap();
        let unique = ids
            .captures_iter(&info)
            .map(|c| c[1].to_string())
            .collect::<std::collections::HashSet<_>>();
        assert_eq!(unique.len(), 4);
        assert!(record_image("<msg><img aeskey=\"k\"/></msg>").is_none());
        // With an original, the item points at it: hdlength is its size and md5 its digest,
        // and the mid-size copy is listed in <group>.
        let RecordData::Image(hd) = record_image("<msg><img aeskey=\"k\" cdnthumburl=\"f\" cdnthumblength=\"3\" cdnthumbwidth=\"96\" cdnthumbheight=\"210\" cdnmidimgurl=\"f\" length=\"9\" cdnbigimgurl=\"f\" hdlength=\"500\" cdnhdwidth=\"0\" md5=\"d\"/></msg>").unwrap() else {
            panic!("image");
        };
        assert_eq!(
            (hd.data_url.as_str(), hd.size.as_str(), hd.high_quality),
            ("f", "500", true)
        );
        assert_eq!((hd.mid_size.as_str(), hd.thumb_key.as_str()), ("9", "k"));
        let mut fields = String::new();
        record_image_fields(&mut fields, &hd);
        assert!(fields.contains("<thumbwidth>96</thumbwidth><thumbheight>210</thumbheight>"));
        assert!(fields.contains("<datasize>500</datasize><filetype>1</filetype><ishighqualityresources>1</ishighqualityresources>"));
        assert!(fields.contains("<midfiletype>2</midfiletype><midfilesize>9</midfilesize><midfileid>f</midfileid><midfilekey>k</midfilekey>"));
        // An empty hdlength means there is no separate original.
        let RecordData::Image(mid) = record_image("<msg><img aeskey=\"k\" cdnmidimgurl=\"m\" length=\"9\" cdnbigimgurl=\"b\" hdlength=\"0\"/></msg>").unwrap() else {
            panic!("image");
        };
        assert_eq!(
            (mid.data_url.as_str(), mid.size.as_str(), mid.high_quality),
            ("m", "9", false)
        );
        assert!(record_video(
            "<msg><videomsg aeskey=\"k\" cdnvideourl=\"v\" playlength=\"3\" length=\"5\"/></msg>"
        )
        .is_some());
    }

    #[test]
    fn music_location_and_card_nodes() {
        let node = music_appmsg(&Music {
            title: "歌名 & 版本".into(),
            singer: "歌手".into(),
            url: "https://music.example.test/song?id=1&from=a".into(),
            audio_url: "https://music.example.test/1.mp3".into(),
            cover: Some("https://music.example.test/c.jpg".into()),
            app_id: MUSIC_APPS[0].1.into(),
        });
        assert_eq!(appmsg_type(&node), Some(3));
        assert!(node.starts_with("<appmsg appid=\"wx5aa333606550dfd5\" sdkver=\"0\">"));
        assert!(node.contains("<title>歌名 &amp; 版本</title><des>歌手</des>"));
        assert!(node.contains("<url>https://music.example.test/song?id=1&amp;from=a</url>"));
        assert!(node.contains("<dataurl>https://music.example.test/1.mp3</dataurl>"));

        let place = Location {
            lat: 31.2304,
            lng: 121.4737,
            scale: 15,
            label: "上海市 \"示例\" 路 & 1 号".into(),
            poiname: "示例广场".into(),
            poiid: String::new(),
        };
        let xml = location_xml(&place);
        assert!(xml.contains("x=\"31.230400\" y=\"121.473700\""));
        assert!(xml.contains("label=\"上海市 &quot;示例&quot; 路 &amp; 1 号\""));
        assert_eq!(parse_location(&xml).unwrap(), place);
        assert!(Location {
            lat: 91.0,
            ..place.clone()
        }
        .validate()
        .is_err());
        assert!(Location {
            label: String::new(),
            poiname: " ".into(),
            ..place
        }
        .validate()
        .is_err());

        let card = "<msg bigheadimgurl=\"\" username=\"gh_test_card\" nickname=\"示例公众号\" alias=\"\" />";
        assert_eq!(
            parse_card(card),
            Some(("gh_test_card".into(), "示例公众号".into()))
        );
    }

    #[test]
    fn finder_feed_is_found_directly_or_inside_a_quote() {
        let feed = "<finderFeed><objectId><![CDATA[15000000000000000001]]></objectId><nickname><![CDATA[示例作者]]></nickname><desc>示例 &amp; 描述</desc></finderFeed>";
        let share = format!("<msg><appmsg><title>x</title><type>51</type>{feed}</appmsg></msg>");
        assert_eq!(finder_feed(&share).as_deref(), Some(feed));
        let quote = format!(
            "<msg><appmsg><title>看这个</title><type>57</type><refermsg><type>49</type><content>wxid_test_a:\n{}</content></refermsg></appmsg></msg>",
            escape_text(&share)
        );
        assert_eq!(finder_feed(&quote).as_deref(), Some(feed));
        let node = finder_appmsg(feed);
        assert_eq!(appmsg_type(&node), Some(51));
        assert_eq!(
            finder_summary(feed),
            ("示例作者".into(), "示例 & 描述".into())
        );
    }

    #[test]
    fn miniapp_fields_and_page_override() {
        let xml = "<msg><appmsg appid=\"\" sdkver=\"0\"><title>示例 &amp; 小程序</title><type>33</type><sourceusername>gh_test@app</sourceusername><sourcedisplayname>示例小程序</sourcedisplayname><weappinfo><pagepath><![CDATA[pages/a?x=1&y=2]]></pagepath><username>gh_test@app</username><appid>wx_test_app</appid><type>2</type></weappinfo></appmsg></msg>";
        let mini = parse_miniapp(xml).unwrap();
        assert_eq!(mini.app_id, "wx_test_app");
        assert_eq!(mini.user_name, "gh_test@app");
        assert_eq!(mini.title, "示例 & 小程序");
        assert_eq!(mini.page_path, "pages/a?x=1&y=2");
        assert_eq!(mini.display_name, "示例小程序");
        assert_eq!(mini.cover, None);
        assert_eq!(mini.icon, None);
        assert_eq!(mini.cdn_cover, None);
        let with_cover = xml.replace(
            "</weappinfo>",
            "<weappiconurl><![CDATA[https://example.test/icon.png]]></weappiconurl></weappinfo><appattach><cdnthumburl>305f</cdnthumburl><cdnthumblength>62585</cdnthumblength><cdnthumbaeskey>k9</cdnthumbaeskey></appattach>",
        );
        let mini2 = parse_miniapp(&with_cover).unwrap();
        assert_eq!(mini2.icon.as_deref(), Some("https://example.test/icon.png"));
        assert_eq!(
            mini2.cdn_cover,
            Some(CdnThumb {
                file_id: "305f".into(),
                aes_key: "k9".into(),
                size: "62585".into()
            })
        );
        let node = appmsg_node(xml).unwrap();
        let changed = replace_page_path(&replace_text(node, "title", "新标题 <1>"), "pages/b");
        assert!(changed.contains("<title>新标题 &lt;1&gt;</title>"));
        assert!(changed.contains("<pagepath><![CDATA[pages/b]]></pagepath>"));
        assert_eq!(appmsg_type(&changed), Some(33));
        assert_eq!(
            replace_text("<appmsg><title /></appmsg>", "title", "a"),
            "<appmsg><title>a</title></appmsg>"
        );
    }

    #[test]
    fn solitaire_new_append_and_round_trip_in_utf16_units() {
        let mut sol = Solitaire::new("wxid_test_owner", "周五聚餐 🍲", "1790000000000_1234");
        assert_eq!(sol.title, "#接龙\n周五聚餐 🍲");
        sol.push("wxid_test_owner", "甲 2 位", 1_790_000_001)
            .unwrap();
        sol.push("wxid_test_b", "乙 & <丙>", 1_790_000_002).unwrap();
        assert_eq!(sol.title, "#接龙\n周五聚餐 🍲\n\n1. 甲 2 位\n2. 乙 & <丙>");
        let node = sol.appmsg();
        assert_eq!(appmsg_type(&node), Some(53));
        // The emoji counts as two UTF-16 units: header 0-11, the first entry starts at 16.
        assert!(node.contains("<tt>0-11</tt>"));
        assert!(node.contains("<r>16-5</r>"));
        let parsed = parse_solitaire(&format!("<msg>{node}</msg>")).unwrap();
        assert_eq!(parsed, sol);
        let texts = parsed.entries().map(|e| e.text.clone()).collect::<Vec<_>>();
        assert_eq!(texts, ["甲 2 位", "乙 & <丙>"]);

        // A stored solitaire with tail text after the entries keeps the tail in place.
        let title = "#接龙\n报名\n\n1. 甲\n\n截止周五";
        let stored = format!(
            "<msg><appmsg><title>{}</title><type>53</type><extinfo><solitaire_info>{}</solitaire_info></extinfo></appmsg></msg>",
            escape_text(title),
            escape_text("<solitaire><tt>0-6</tt><s>.</s><au>wxid_test_owner</au><tl>14-4</tl><content><s>1</s><i><u>wxid_test_owner</u><t>1</t><r>11-1</r></i></content></solitaire>")
        );
        let mut parsed = parse_solitaire(&stored).unwrap();
        assert_eq!(parsed.len(), 1);
        parsed.push("wxid_test_b", "乙", 2).unwrap();
        assert_eq!(parsed.title, "#接龙\n报名\n\n1. 甲\n2. 乙\n\n截止周五");
        let info = tag_text(&parsed.appmsg(), "solitaire_info").unwrap();
        assert!(info.contains("<tl>19-4</tl>"));
        assert!(info.contains("<r>16-1</r>"));
        assert!(parsed.push("wxid_test_b", "  ", 3).is_err());

        let broken = stored.replace("11-1", "11-90");
        assert!(parse_solitaire(&broken).is_none());
    }

    #[test]
    fn element_helpers_handle_attributes_and_self_closing_tags() {
        let xml = "<a><appattach /><b x=\"1\">v &amp; w</b><b>second</b></a>";
        assert_eq!(element_inner(xml, "appattach"), Some(""));
        assert_eq!(tag_text(xml, "b").as_deref(), Some("v & w"));
        assert_eq!(element(xml, "b"), Some("<b x=\"1\">v &amp; w</b>"));
        assert_eq!(tag_text(xml, "missing"), None);
        assert_eq!(strip_speaker("wxid_test_a:\n<msg/>"), "<msg/>");
        assert_eq!(strip_speaker("说: \n不是 XML"), "说: \n不是 XML");
        assert_eq!(
            appmsg_node("<msg><appmsg appid=\"\"><x/></appmsg><y/></msg>"),
            Some("<appmsg appid=\"\"><x/></appmsg>")
        );
    }
}
