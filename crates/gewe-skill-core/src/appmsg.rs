//! The appmsg's own `<type>`.
//!
//! A `MsgType=49` message is `<msg><appmsg>…<type>N</type>…</appmsg></msg>`, and nested nodes
//! carry their own `<type>`: iOS writes `<refermsg>` (the quoted message's type) before the
//! appmsg's type, mini programs put `<weappinfo><type>` first, and chat records hide whole
//! messages inside a CDATA `<recorditem>`. Only the direct child of `<appmsg>` counts, so this
//! walks the tags and tracks depth, skipping comments, CDATA, processing instructions and
//! declarations. The edge worker has the same scanner in JavaScript (`appmsgOwnType`).

/// The `<type>` that is a direct child of the first `<appmsg>` element.
#[must_use]
pub fn appmsg_own_type(xml: &str) -> Option<i64> {
    let bytes = xml.as_bytes();
    let mut index = 0;
    let mut depth = 0_usize;
    let mut appmsg_depth: Option<usize> = None;
    while let Some(offset) = xml[index..].find('<') {
        index += offset;
        let rest = &xml[index..];
        match skip_markup(rest) {
            Markup::Skip(length) => {
                index += length;
                continue;
            }
            Markup::Unterminated => return None,
            Markup::Tag => {}
        }
        let closing = bytes.get(index + 1) == Some(&b'/');
        let name_start = index + 1 + usize::from(closing);
        let name_end = name_start
            + xml[name_start..]
                .bytes()
                .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b':'))
                .count();
        if name_end == name_start {
            index += 1;
            continue;
        }
        let tag_end = tag_end(bytes, name_end)?;
        let self_closing = !closing && bytes[tag_end - 1] == b'/';
        let name = &xml[name_start..name_end];
        index = tag_end + 1;
        if closing {
            depth = depth.saturating_sub(1);
            if appmsg_depth == Some(depth) {
                return None;
            }
            continue;
        }
        match appmsg_depth {
            None if name == "appmsg" => {
                if self_closing {
                    return None;
                }
                appmsg_depth = Some(depth);
            }
            Some(level) if depth == level + 1 && name == "type" && !self_closing => {
                return element_text(&xml[index..])?.trim().parse().ok();
            }
            _ => {}
        }
        if !self_closing {
            depth += 1;
        }
    }
    None
}

enum Markup {
    /// A comment, CDATA section, processing instruction or declaration of this length.
    Skip(usize),
    /// One of those that never ends.
    Unterminated,
    /// A start or end tag (or a stray `<`).
    Tag,
}

fn skip_markup(rest: &str) -> Markup {
    let (open, close) = if rest.starts_with("<!--") {
        ("<!--", "-->")
    } else if rest.starts_with("<![CDATA[") {
        ("<![CDATA[", "]]>")
    } else if rest.starts_with("<?") {
        ("<?", "?>")
    } else if rest.starts_with("<!") {
        ("<!", ">")
    } else {
        return Markup::Tag;
    };
    rest[open.len()..]
        .find(close)
        .map_or(Markup::Unterminated, |end| {
            Markup::Skip(open.len() + end + close.len())
        })
}

/// Index of the `>` that ends a start or end tag, ignoring `>` inside quoted attribute values.
fn tag_end(bytes: &[u8], from: usize) -> Option<usize> {
    let mut quote = None;
    for (offset, &byte) in bytes[from..].iter().enumerate() {
        match (quote, byte) {
            (Some(q), _) if byte == q => quote = None,
            (None, b'"' | b'\'') => quote = Some(byte),
            (None, b'>') => return Some(from + offset),
            _ => {}
        }
    }
    None
}

/// Text of an element whose start tag ended right before `rest`: CDATA unwrapped, character
/// references decoded. `None` when another element opens inside.
fn element_text(rest: &str) -> Option<String> {
    let mut out = String::new();
    let mut index = 0;
    loop {
        let offset = rest[index..].find('<')?;
        out.push_str(&decode_references(&rest[index..index + offset]));
        index += offset;
        let tail = &rest[index..];
        if let Some(inner) = tail.strip_prefix("<![CDATA[") {
            let end = inner.find("]]>")?;
            out.push_str(&inner[..end]);
            index += "<![CDATA[".len() + end + "]]>".len();
        } else if let Some(comment) = tail.strip_prefix("<!--") {
            index += 4 + comment.find("-->")? + 3;
        } else if tail.starts_with("</") {
            return Some(out);
        } else {
            return None;
        }
    }
}

fn decode_references(text: &str) -> String {
    if !text.contains('&') {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('&') {
        out.push_str(&rest[..start]);
        let tail = &rest[start..];
        let decoded = tail.find(';').and_then(|end| {
            let name = &tail[1..end];
            let ch = match name {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                _ => name.strip_prefix('#').and_then(|number| {
                    match number.strip_prefix(['x', 'X']) {
                        Some(hex) => u32::from_str_radix(hex, 16).ok(),
                        None => number.parse().ok(),
                    }
                    .and_then(char::from_u32)
                }),
            }?;
            Some((ch, end + 1))
        });
        if let Some((ch, used)) = decoded {
            out.push(ch);
            rest = &tail[used..];
        } else {
            out.push('&');
            rest = &tail[1..];
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::appmsg_own_type;

    // Shapes follow real callbacks; every value is made up.
    const IOS_QUOTE: &str = "wxid_test_b:\n<?xml version=\"1.0\"?>\n<msg><appmsg appid=\"\" sdkver=\"0\"><title>好的</title><des /><refermsg><type>49</type><svrid>1234567890123456789</svrid><fromusr>10000000001@chatroom</fromusr><content>wxid_test_a:\n&lt;msg&gt;&lt;appmsg&gt;&lt;type&gt;6&lt;/type&gt;&lt;/appmsg&gt;&lt;/msg&gt;</content></refermsg><patMsg><records><recordNum>0</recordNum></records></patMsg><type>57</type></appmsg><fromusername>wxid_test_b</fromusername></msg>";
    const ANDROID_QUOTE: &str = "<msg><appmsg appid=\"\" sdkver=\"0\"><title>收到</title><type>57</type><refermsg><type>1</type><svrid>1</svrid><content>原文</content></refermsg></appmsg></msg>";
    const RECORD: &str = "<msg><appmsg appid=\"\" sdkver=\"0\"><title>群聊的聊天记录</title><des>甲: [图片]</des><action>view</action><type>19</type><recorditem><![CDATA[<recordinfo><datalist count=\"1\"><dataitem datatype=\"2\"><type>2</type></dataitem></datalist></recordinfo>]]></recorditem></appmsg></msg>";
    const RECORD_TYPE_LAST: &str = "<msg><appmsg><title>t</title><recorditem><![CDATA[<msg><appmsg><type>5</type></appmsg></msg>]]></recorditem><type>19</type></appmsg></msg>";
    const MINIAPP: &str = "<msg><appmsg appid=\"\" sdkver=\"0\"><title>示例</title><sourcedisplayname>示例小程序</sourcedisplayname><weappinfo><pagepath><![CDATA[pages/a?x=1&y=2]]></pagepath><username>gh_test@app</username><type>2</type></weappinfo><type>33</type><appattach><cdnthumburl>305x</cdnthumburl></appattach></appmsg></msg>";

    #[test]
    fn own_type_ignores_nested_and_hidden_types() {
        assert_eq!(appmsg_own_type(IOS_QUOTE), Some(57));
        assert_eq!(appmsg_own_type(ANDROID_QUOTE), Some(57));
        assert_eq!(appmsg_own_type(RECORD), Some(19));
        assert_eq!(appmsg_own_type(RECORD_TYPE_LAST), Some(19));
        assert_eq!(appmsg_own_type(MINIAPP), Some(33));
    }

    #[test]
    fn comments_attributes_cdata_and_self_closing_tags() {
        let commented = "<msg><appmsg><!-- <type>1</type> --><type/><extinfo /><title a=\"x>y\" b='<type>3</type>'>t</title><type> <![CDATA[2001]]> </type></appmsg></msg>";
        assert_eq!(appmsg_own_type(commented), Some(2001));
        assert_eq!(
            appmsg_own_type("<msg><appmsg><type>&#53;&#55;</type></appmsg></msg>"),
            Some(57)
        );
        // No own type: the scan stops at </appmsg> instead of reading a later <type>.
        assert_eq!(
            appmsg_own_type("<msg><appmsg><title>t</title></appmsg><type>5</type></msg>"),
            None
        );
        assert_eq!(appmsg_own_type("<msg><appmsg /><type>5</type></msg>"), None);
        assert_eq!(appmsg_own_type("<msg><img aeskey=\"a\"/></msg>"), None);
        assert_eq!(appmsg_own_type("<msg><appmsg><type>5"), None);
        assert_eq!(appmsg_own_type("纯文本 a < b"), None);
    }
}
