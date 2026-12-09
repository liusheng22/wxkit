use std::collections::HashSet;
use url::Url;

const MAX_XML_BYTES: usize = 4 * 1024 * 1024;
const MAX_ELEMENTS: usize = 16_384;
const MAX_DEPTH: usize = 64;
const MAX_EMBEDDED_DEPTH: usize = 2;

#[derive(Debug, PartialEq, Eq)]
pub(super) struct ArticleFields {
    pub(super) title: String,
    pub(super) url: String,
    pub(super) digest: String,
    pub(super) cover_url: Option<String>,
    pub(super) published_at: Option<i64>,
}

struct Element<'a> {
    name: &'a str,
    content_start: usize,
    content_end: usize,
    parent: Option<usize>,
    children: Vec<usize>,
}

// Retain element boundaries so a nested card's fields cannot leak to its parent.
fn elements(xml: &str) -> Option<Vec<Element<'_>>> {
    let mut nodes: Vec<Element<'_>> = Vec::new();
    let mut open: Vec<usize> = Vec::new();
    let mut offset = 0;
    while let Some(start) = xml[offset..].find('<').map(|index| offset + index) {
        let tail = &xml[start..];
        if let Some((prefix, suffix)) = [("<!--", "-->"), ("<![CDATA[", "]]>"), ("<?", "?>")]
            .into_iter()
            .find(|(prefix, _)| tail.starts_with(prefix))
        {
            offset = start + prefix.len() + tail[prefix.len()..].find(suffix)? + suffix.len();
            continue;
        }
        // DTDs and other declarations are outside the message format.
        if tail.starts_with("<!") {
            return None;
        }

        let end = start + tag_end(tail)?;
        let tag = xml[start + 1..end].trim_end();
        offset = end + 1;
        if let Some(name) = tag.strip_prefix('/') {
            let index = open.pop()?;
            if nodes[index].name != name {
                return None;
            }
            nodes[index].content_end = start;
            continue;
        }
        let empty = tag.ends_with('/');
        let name = tag.trim_end_matches('/').split_ascii_whitespace().next()?;
        if !name.as_bytes()[0].is_ascii_alphabetic() && !name.starts_with('_') {
            return None;
        }
        if !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_.-:".contains(&byte))
            || open.len() >= MAX_DEPTH
            || nodes.len() >= MAX_ELEMENTS
        {
            return None;
        }
        let index = nodes.len();
        let parent = open.last().copied();
        nodes.push(Element {
            name,
            content_start: offset,
            content_end: offset,
            parent,
            children: Vec::new(),
        });
        if let Some(parent) = parent {
            nodes[parent].children.push(index);
        }
        if !empty {
            open.push(index);
        }
    }
    open.is_empty().then_some(nodes)
}

fn tag_end(tail: &str) -> Option<usize> {
    let mut quote = None;
    for (index, byte) in tail.bytes().enumerate().skip(1) {
        match quote {
            Some(delimiter) if byte == delimiter => quote = None,
            Some(_) => {}
            None if matches!(byte, b'\'' | b'"') => quote = Some(byte),
            None if byte == b'>' => return Some(index),
            None if byte == b'<' => return None,
            None => {}
        }
    }
    None
}

fn append_unescaped(mut text: &str, output: &mut String) {
    while let Some((prefix, entity)) = text.split_once('&') {
        output.push_str(prefix);
        // The longest valid numeric reference fits within this window.
        let decoded = entity
            .as_bytes()
            .iter()
            .take(12)
            .position(|&byte| byte == b';')
            .and_then(|end| decode_entity(&entity[..end]).map(|value| (value, end)));
        if let Some((value, end)) = decoded {
            output.push(value);
            text = &entity[end + 1..];
        } else {
            output.push('&');
            text = entity;
        }
    }
    output.push_str(text);
}

fn decode_entity(entity: &str) -> Option<char> {
    let character = match entity {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        numeric => {
            let number = if let Some(hex) = numeric.strip_prefix("#x") {
                u32::from_str_radix(hex, 16).ok()?
            } else {
                numeric.strip_prefix('#')?.parse().ok()?
            };
            char::from_u32(number)?
        }
    };
    (!character.is_control() || matches!(character, '\n' | '\r' | '\t')).then_some(character)
}

fn text_value(mut text: &str) -> Option<String> {
    let mut result = String::new();
    while let Some(start) = text.find('<') {
        append_unescaped(&text[..start], &mut result);
        let chunk = &text[start..];
        if let Some(cdata) = chunk.strip_prefix("<![CDATA[") {
            let (literal, rest) = cdata.split_once("]]>")?;
            result.push_str(literal);
            text = rest;
        } else {
            text = chunk.strip_prefix("<!--")?.split_once("-->")?.1;
        }
    }
    append_unescaped(text, &mut result);
    let value = result.trim();
    (!value.is_empty()).then(|| value.to_owned())
}

fn web_url(value: &str) -> Option<Url> {
    if value.contains(['\\', '<', '>']) || value.chars().any(char::is_whitespace) {
        return None;
    }
    let url = Url::parse(value).ok()?;
    (matches!(url.scheme(), "https" | "http")
        && url.username().is_empty()
        && url.password().is_none()
        && url.port().is_none())
    .then_some(url)
}

fn article_url(value: &str) -> Option<String> {
    let mut url = web_url(value)?;
    if url.host_str() != Some("mp.weixin.qq.com") {
        return None;
    }
    let path = url.path();
    let valid = if path == "/s" {
        url.query().is_some_and(|query| !query.is_empty())
    } else {
        path.strip_prefix("/s/").is_some_and(|slug| {
            !slug.is_empty()
                && slug
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte))
        })
    };
    if !valid {
        return None;
    }
    if url.scheme() == "http" {
        url.set_scheme("https").ok()?;
    }
    Some(url.into())
}

fn cover_url(value: &str) -> Option<String> {
    let url = web_url(value)?;
    (url.scheme() == "https"
        && matches!(
            url.host_str(),
            Some("mmbiz.qpic.cn" | "mmbiz.qlogo.cn" | "mp.weixin.qq.com")
        ))
    .then(|| url.into())
}

fn fields(xml: &str, nodes: &[Element<'_>], node: &Element<'_>) -> Option<ArticleFields> {
    let field = |names: &[&str]| {
        names.iter().find_map(|name| {
            node.children
                .iter()
                .map(|&index| &nodes[index])
                .filter(|child| child.name == *name && child.children.is_empty())
                .find_map(|child| text_value(&xml[child.content_start..child.content_end]))
        })
    };
    let title = field(&["title"])?;
    let url = ["url", "url1"]
        .into_iter()
        .find_map(|name| article_url(&field(&[name])?))?;
    let digest = field(&["digest", "des", "description"]).unwrap_or_default();
    let cover_url = ["cover", "thumburl", "cover_url"]
        .into_iter()
        .find_map(|name| cover_url(&field(&[name])?));
    let published_at = ["pub_time", "publish_time", "pubtime"]
        .into_iter()
        .find_map(|name| {
            let value: i64 = field(&[name])?.parse().ok()?;
            (1..=253_402_300_799).contains(&value).then_some(value)
        });
    Some(ArticleFields {
        title,
        url,
        digest,
        cover_url,
        published_at,
    })
}

fn collect(xml: &str, depth: usize, seen: &mut HashSet<String>, articles: &mut Vec<ArticleFields>) {
    let xml = xml.trim_start_matches('\u{feff}').trim();
    if xml.len() > MAX_XML_BYTES || depth > MAX_EMBEDDED_DEPTH {
        return;
    }
    if xml.starts_with("&lt;") {
        if let Some(decoded) = text_value(xml) {
            collect(&decoded, depth + 1, seen, articles);
        }
        return;
    }
    let Some(nodes) = elements(xml) else {
        return;
    };
    let mut appmsgs_with_items = HashSet::new();
    let mut items = Vec::new();
    for (index, node) in nodes
        .iter()
        .enumerate()
        .filter(|(_, node)| node.name == "item")
    {
        if let Some(article) = fields(xml, &nodes, node) {
            let mut ancestor = node.parent;
            while let Some(parent) = ancestor {
                if nodes[parent].name == "appmsg" {
                    appmsgs_with_items.insert(parent);
                }
                ancestor = nodes[parent].parent;
            }
            items.push((index, article));
        }
    }
    let mut items = items.into_iter().peekable();
    for (index, node) in nodes.iter().enumerate() {
        let article = if items
            .peek()
            .is_some_and(|(item_index, _)| *item_index == index)
        {
            items.next().map(|(_, article)| article)
        } else if node.name == "appmsg" && !appmsgs_with_items.contains(&index) {
            fields(xml, &nodes, node)
        } else {
            None
        };
        if let Some(article) = article {
            if seen.insert(article.url.clone()) {
                articles.push(article);
            }
        }
        if matches!(node.name, "content" | "xml" | "appmsg") && node.children.is_empty() {
            let value = &xml[node.content_start..node.content_end];
            if let Some(embedded) = text_value(value) {
                let markup = embedded.trim_start();
                if markup.starts_with('<') || markup.starts_with("&lt;") {
                    collect(markup, depth + 1, seen, articles);
                }
            }
        }
    }
}

pub(super) fn parse(xml: &str) -> Vec<ArticleFields> {
    let mut articles = Vec::new();
    collect(xml, 0, &mut HashSet::new(), &mut articles);
    articles
}

#[cfg(test)]
mod tests {
    use super::parse;

    #[test]
    fn extracts_each_article_with_its_own_fields() {
        let xml = r#"<msg><appmsg appid="test>app"><title>整组推送</title>
            <url>https://mp.weixin.qq.com/s/wrapper</url><mmreader><category>
            <item><title><![CDATA[晚报 & 快讯]]></title>
                <url>https://mp.weixin.qq.com/s?__biz=123&amp;mid=456&amp;idx=1</url>
                <digest>例子 &#x4e00;</digest>
                <cover><![CDATA[https://mmbiz.qpic.cn/cover/0?a=1&b=2]]></cover>
                <pub_time>1733663100</pub_time>
            </item>
            <item id="2"><title>第二篇</title><url>https://mp.weixin.qq.com/s/second</url></item>
            </category></mmreader></appmsg></msg>"#;
        let articles = parse(xml);
        assert_eq!(articles.len(), 2);
        assert_eq!(articles[0].title, "晚报 & 快讯");
        assert_eq!(
            articles[0].url,
            "https://mp.weixin.qq.com/s?__biz=123&mid=456&idx=1"
        );
        assert_eq!(articles[0].digest, "例子 一");
        assert_eq!(
            articles[0].cover_url.as_deref(),
            Some("https://mmbiz.qpic.cn/cover/0?a=1&b=2")
        );
        assert_eq!(articles[0].published_at, Some(1733663100));
        assert_eq!(articles[1].title, "第二篇");
        assert_eq!(articles[1].published_at, None);
    }

    #[test]
    fn finds_embedded_cards_and_filters_invalid_links_and_xml() {
        let xml = r#"<msg>
            <content><![CDATA[<msg><appmsg><title>嵌套</title>
                <url>https://mp.weixin.qq.com/s/card</url>
                <thumburl>https://tracker.example.com/cover.png</thumburl>
            </appmsg></msg>]]></content>
            <xml>&lt;appmsg&gt;&lt;title&gt;转义&lt;/title&gt;&lt;url&gt;https://mp.weixin.qq.com/s/escaped&lt;/url&gt;&lt;/appmsg&gt;</xml>
            <item><title>HTTP 伪造</title><url>http://mp.weixin.qq.com.example.com/s/invalid</url></item>
            <item><title>伪造</title><url>https://mp.weixin.qq.com.example.com/s/invalid</url></item>
            <item><title>凭据</title><url>https://foo@mp.weixin.qq.com/s/invalid</url></item>
            <item><title>非文章</title><url>https://mp.weixin.qq.com/other</url></item>
            <item><title>重复</title><url>https://mp.weixin.qq.com/s/card</url></item>
            </msg>"#;
        let articles = parse(xml);
        assert_eq!(articles.len(), 2);
        assert_eq!(articles[0].title, "嵌套");
        assert_eq!(articles[0].cover_url, None);
        assert_eq!(articles[1].title, "转义");
        assert!(parse("<appmsg><title>A</title></item>").is_empty());
        assert!(parse("<!DOCTYPE msg SYSTEM 'file:///anything'><msg/>").is_empty());
    }

    #[test]
    fn upgrades_only_legacy_official_article_links() {
        let xml = r#"<msg>
            <item><title>旧链接</title><url>http://mp.weixin.qq.com/s?a=1&amp;b=2</url></item>
            <item><title>非文章</title><url>http://mp.weixin.qq.com/other</url></item>
            <item><title>非公众号</title><url>http://example.com/s/invalid</url></item>
            </msg>"#;
        let articles = parse(xml);
        assert_eq!(articles.len(), 1);
        assert_eq!(articles[0].url, "https://mp.weixin.qq.com/s?a=1&b=2");
    }
}
