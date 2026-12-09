use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use time::{
    format_description::well_known::Rfc3339, macros::format_description, OffsetDateTime,
    PrimitiveDateTime, UtcOffset,
};
use url::Url;

use super::article_workflow::MAX_HTML_BYTES;
const MAX_TOKENS: usize = 250_000;
const MAX_SCRIPT_TOKENS: usize = MAX_TOKENS * 4;

#[derive(Debug, Deserialize, PartialEq, Eq, Serialize)]
pub(super) enum BodyPart {
    Html(String),
    Image { url: String, alt: String },
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct ArticlePage {
    pub(super) title: String,
    pub(super) author: Option<String>,
    pub(super) publisher: Option<String>,
    pub(super) published_at: Option<i64>,
    pub(super) body: Vec<BodyPart>,
}

#[derive(Debug)]
struct Tag<'a> {
    name: &'a str,
    attributes: Vec<(&'a str, &'a str)>,
    empty: bool,
}

impl Tag<'_> {
    fn named(&self, name: &str) -> bool {
        self.name.eq_ignore_ascii_case(name)
    }

    fn attr(&self, key: &str) -> Option<&str> {
        self.attributes
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(key))
            .map(|(_, value)| *value)
    }
}

enum Token<'a> {
    Start(Tag<'a>),
    End(&'a str),
    Text(&'a str),
    Raw(Tag<'a>, &'a str),
}

fn tag_name_character(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b':')
}

fn void_tag(name: &str) -> bool {
    [
        "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "param",
        "source", "track", "wbr",
    ]
    .iter()
    .any(|tag| name.eq_ignore_ascii_case(tag))
}

fn parse_tag(mut inner: &str) -> Option<Tag<'_>> {
    let name_end = inner
        .bytes()
        .take_while(|&byte| tag_name_character(byte))
        .count();
    if name_end == 0 {
        return None;
    }
    let name = &inner[..name_end];
    inner = &inner[name_end..];
    let mut attributes = Vec::new();
    let mut empty = void_tag(name);
    loop {
        inner = inner.trim_start_matches(char::is_whitespace);
        if inner.is_empty() {
            break;
        }
        if inner == "/" {
            empty = true;
            break;
        }
        let end = inner
            .bytes()
            .take_while(|&byte| !byte.is_ascii_whitespace() && !b"=/'\"<>".contains(&byte))
            .count();
        if end == 0 {
            return None;
        }
        let key = &inner[..end];
        inner = inner[end..].trim_start_matches(char::is_whitespace);
        let mut value = "";
        if let Some(rest) = inner.strip_prefix('=') {
            inner = rest.trim_start_matches(char::is_whitespace);
            let quote = inner.as_bytes().first().copied();
            if matches!(quote, Some(b'\'' | b'"')) {
                let (field, rest) = inner[1..].split_once(char::from(quote?))?;
                value = field;
                inner = rest;
            } else {
                let end = inner
                    .bytes()
                    .take_while(|byte| !byte.is_ascii_whitespace())
                    .count();
                value = &inner[..end];
                inner = &inner[end..];
            }
        }
        if [
            "id", "property", "name", "content", "href", "src", "data-src", "alt",
        ]
        .iter()
        .any(|selected| key.eq_ignore_ascii_case(selected))
            && !attributes
                .iter()
                .any(|(stored, _): &(&str, &str)| stored.eq_ignore_ascii_case(key))
        {
            attributes.push((key, value));
        }
    }
    Some(Tag {
        name,
        attributes,
        empty,
    })
}

fn tag_end(text: &str) -> Option<usize> {
    let mut quote = None;
    for (index, byte) in text.bytes().enumerate() {
        match quote {
            Some(open) if byte == open => quote = None,
            Some(_) => {}
            None if matches!(byte, b'\'' | b'"') => quote = Some(byte),
            None if byte == b'>' => return Some(index),
            None if byte == b'<' => return None,
            None => {}
        }
    }
    None
}

fn raw_end(text: &str, tag: &str) -> Option<(usize, usize)> {
    for (index, _) in text.match_indices("</") {
        let tail = &text[index + 2..];
        let Some(name) = tail.as_bytes().get(..tag.len()) else {
            continue;
        };
        if name.eq_ignore_ascii_case(tag.as_bytes()) {
            let rest = tail[tag.len()..].trim_start_matches(char::is_whitespace);
            if let Some(after) = rest.strip_prefix('>') {
                return Some((index, text.len() - after.len()));
            }
        }
    }
    None
}

fn tokens(mut html: &str, limit: usize) -> Result<Vec<Token<'_>>> {
    let mut result = Vec::new();
    while !html.is_empty() {
        ensure!(
            result.len() < limit,
            "公众号页面的 HTML 元素和文字片段超过解析上限"
        );
        let Some(lt) = html.find('<') else {
            result.push(Token::Text(html));
            break;
        };
        if lt != 0 {
            result.push(Token::Text(&html[..lt]));
        }
        html = &html[lt + 1..];
        if let Some(comment) = html.strip_prefix("!--") {
            html = comment.split_once("-->").map_or("", |(_, rest)| rest);
            continue;
        }
        let Some(end) = tag_end(html) else {
            result.push(Token::Text("<"));
            continue;
        };
        let inner = &html[..end];
        let rest = &html[end + 1..];
        if inner.starts_with(['!', '?']) {
            html = rest;
        } else if let Some(name) = inner.strip_prefix('/') {
            result.push(Token::End(name.trim_end()));
            html = rest;
        } else if let Some(tag) = parse_tag(inner) {
            if !tag.empty
                && ["script", "style", "iframe", "textarea", "xmp", "title"]
                    .iter()
                    .any(|raw| tag.named(raw))
            {
                let (close, after) = raw_end(rest, tag.name).unwrap_or((rest.len(), rest.len()));
                result.push(Token::Raw(tag, &rest[..close]));
                html = &rest[after..];
            } else {
                result.push(Token::Start(tag));
                html = rest;
            }
        } else {
            result.push(Token::Text("<"));
        }
    }
    ensure!(
        result.len() <= limit,
        "公众号页面的 HTML 元素和文字片段超过解析上限"
    );
    Ok(result)
}

fn unescape(mut value: &str) -> String {
    let mut output = String::with_capacity(value.len());
    while let Some((before, entity)) = value.split_once('&') {
        output.push_str(before);
        let reference = entity
            .bytes()
            .take(16)
            .position(|byte| byte == b';')
            .and_then(|end| {
                let character = match &entity[..end] {
                    "amp" => '&',
                    "lt" => '<',
                    "gt" => '>',
                    "quot" => '"',
                    "apos" => '\'',
                    "nbsp" => '\u{a0}',
                    "mdash" => '—',
                    "ndash" => '–',
                    "hellip" => '…',
                    "lsquo" => '‘',
                    "rsquo" => '’',
                    "ldquo" => '“',
                    "rdquo" => '”',
                    "copy" => '©',
                    "middot" => '·',
                    numeric => {
                        let digits = numeric.strip_prefix('#')?;
                        let code = if let Some(hex) = digits.strip_prefix(['x', 'X']) {
                            u32::from_str_radix(hex, 16).ok()?
                        } else {
                            digits.parse().ok()?
                        };
                        char::from_u32(code)?
                    }
                };
                Some((character, end))
            });
        if let Some((character, end)) = reference {
            output.push(character);
            value = &entity[end + 1..];
        } else {
            output.push('&');
            value = entity;
        }
    }
    output.push_str(value);
    output
}

fn escape(value: &str) -> String {
    let mut output = String::with_capacity(value.len());
    for character in value.chars() {
        let replacement = match character {
            '&' => "&amp;",
            '<' => "&lt;",
            '>' => "&gt;",
            '"' => "&quot;",
            '\'' => "&#39;",
            character if !character.is_control() || matches!(character, '\n' | '\r' | '\t') => {
                output.push(character);
                continue;
            }
            _ => continue,
        };
        output.push_str(replacement);
    }
    output
}

fn end_of(tokens: &[Token<'_>], start: usize, name: &str) -> usize {
    let mut depth = 1;
    for (index, token) in tokens.iter().enumerate().skip(start + 1) {
        match token {
            Token::Start(tag) if !tag.empty && tag.named(name) => depth += 1,
            Token::End(end) if end.eq_ignore_ascii_case(name) => {
                depth -= 1;
                if depth == 0 {
                    return index;
                }
            }
            _ => {}
        }
    }
    tokens.len()
}

fn id_tokens<'a, 'b>(tokens: &'a [Token<'b>], id: &str) -> Option<&'a [Token<'b>]> {
    let (start, tag) = tokens
        .iter()
        .enumerate()
        .find_map(|(index, token)| match token {
            Token::Start(tag) if !tag.empty && tag.attr("id") == Some(id) => Some((index, tag)),
            _ => None,
        })?;
    Some(&tokens[start + 1..end_of(tokens, start, tag.name)])
}

fn token_text(tokens: &[Token<'_>]) -> String {
    let mut value = String::new();
    for token in tokens {
        match token {
            Token::Text(text) => value.push_str(&unescape(text)),
            Token::Start(tag) if tag.named("br") => value.push('\n'),
            Token::End(name)
                if matches!(*name, "p" | "pre" | "div" | "li" | "tr" | "blockquote") =>
            {
                value.push('\n');
            }
            _ => {}
        }
    }
    value.trim().to_owned()
}

pub(super) fn plain_text(html: &str) -> String {
    token_text(&tokens(html, MAX_TOKENS * 4).unwrap_or_default())
}

fn text_at(tokens: &[Token<'_>], id: &str) -> Option<String> {
    id_tokens(tokens, id)
        .map(token_text)
        .filter(|text| !text.is_empty())
}

fn meta(tokens: &[Token<'_>], property: &str) -> Option<String> {
    tokens.iter().find_map(|token| {
        let Token::Start(tag) = token else {
            return None;
        };
        if !tag.named("meta") || tag.attr("property").or_else(|| tag.attr("name")) != Some(property)
        {
            return None;
        }
        Some(unescape(tag.attr("content")?.trim())).filter(|value| !value.is_empty())
    })
}

fn https_url(value: &str, source: &Url) -> Option<Url> {
    let value = value.trim();
    if value.is_empty() || value.contains(['\\', '<', '>']) || value.chars().any(|c| c.is_control())
    {
        return None;
    }
    let url = source.join(value).ok()?;
    (url.scheme() == "https"
        && url.host_str().is_some()
        && url.username().is_empty()
        && url.password().is_none()
        && url.port().is_none())
    .then_some(url)
}

fn image_url(raw: &str, source: &Url) -> Option<String> {
    let value = unescape(raw);
    let value = value.trim();
    let candidate = if let Some(rest) = value.strip_prefix("http://") {
        format!("https://{rest}")
    } else {
        value.to_owned()
    };
    let url = https_url(&candidate, source)?;
    matches!(url.host_str(), Some("mmbiz.qpic.cn" | "mmbiz.qlogo.cn")).then(|| url.into())
}

fn markup(body: &mut Vec<BodyPart>, text: &str) {
    if let Some(BodyPart::Html(previous)) = body.last_mut() {
        previous.push_str(text);
    } else {
        body.push(BodyPart::Html(text.to_owned()));
    }
}

fn video_link(body: &mut Vec<BodyPart>, tag: Option<&Tag<'_>>, source: &Url) {
    let link = tag
        .and_then(|tag| tag.attr("data-src").or_else(|| tag.attr("src")))
        .and_then(|value| https_url(&unescape(value), source))
        .filter(|url| {
            matches!(
                url.host_str(),
                Some("mp.weixin.qq.com" | "v.qq.com" | "channels.weixin.qq.com")
            )
        })
        .unwrap_or_else(|| source.clone());
    markup(
        body,
        &format!(
            r#"［视频］<a href="{}" rel="noreferrer">打开原视频页面</a>"#,
            escape(link.as_str())
        ),
    );
}

fn allowed(name: &str) -> bool {
    matches!(
        name,
        "p" | "div"
            | "section"
            | "article"
            | "span"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "strong"
            | "b"
            | "em"
            | "i"
            | "u"
            | "s"
            | "del"
            | "sup"
            | "sub"
            | "ul"
            | "ol"
            | "li"
            | "dl"
            | "dt"
            | "dd"
            | "blockquote"
            | "pre"
            | "code"
            | "kbd"
            | "figure"
            | "figcaption"
            | "table"
            | "caption"
            | "thead"
            | "tbody"
            | "tfoot"
            | "tr"
            | "th"
            | "td"
            | "a"
            | "br"
            | "hr"
    )
}

fn video_tag(name: &str) -> bool {
    matches!(
        name,
        "video" | "mpvideo" | "mp-video" | "channel-video" | "mp-common-videosnap"
    )
}

fn sanitize(
    tokens: &[Token<'_>],
    source: &Url,
    saved: &mut impl FnMut(&str, Option<&str>) -> Option<String>,
) -> Vec<BodyPart> {
    let mut body = Vec::new();
    let mut opened = Vec::<String>::new();
    let mut index = 0;
    let mut content = false;
    while index < tokens.len() {
        match &tokens[index] {
            Token::Text(text) => {
                let text = unescape(text);
                content |= text
                    .chars()
                    .any(|character| !character.is_whitespace() && !character.is_control());
                markup(&mut body, &escape(&text));
            }
            Token::Raw(tag, _) if tag.named("iframe") => {
                let video_source = tag.attr("data-src").or_else(|| tag.attr("src"));
                let is_video = video_source
                    .and_then(|value| https_url(&unescape(value), source))
                    .is_some_and(|url| {
                        matches!(url.host_str(), Some("v.qq.com" | "channels.weixin.qq.com"))
                            || (url.host_str() == Some("mp.weixin.qq.com")
                                && url.path().contains("videoplayer"))
                    });
                if is_video {
                    video_link(&mut body, Some(tag), source);
                    content = true;
                }
            }
            Token::Start(tag) => {
                let name = tag.name.to_ascii_lowercase();
                if video_tag(&name)
                    || matches!(
                        name.as_str(),
                        "object"
                            | "svg"
                            | "math"
                            | "template"
                            | "noscript"
                            | "form"
                            | "button"
                            | "audio"
                            | "canvas"
                    )
                {
                    if video_tag(&name) {
                        video_link(&mut body, Some(tag), source);
                        content = true;
                    }
                    if !tag.empty {
                        index = end_of(tokens, index, &name);
                    }
                } else if name == "img" {
                    let remote = ["data-src", "src"]
                        .iter()
                        .filter_map(|key| tag.attr(key))
                        .find_map(|value| image_url(value, source));
                    let url = tag
                        .attr("src")
                        .and_then(|src| saved(&unescape(src), remote.as_deref()))
                        .or(remote);
                    if let Some(url) = url {
                        body.push(BodyPart::Image {
                            url,
                            alt: unescape(tag.attr("alt").unwrap_or("")),
                        });
                    } else {
                        markup(&mut body, "［图片未保存］");
                    }
                    content = true;
                } else if allowed(&name) {
                    if name == "a" {
                        if let Some(url) = tag
                            .attr("href")
                            .and_then(|value| https_url(&unescape(value), source))
                        {
                            markup(
                                &mut body,
                                &format!(r#"<a href="{}" rel="noreferrer">"#, escape(url.as_str())),
                            );
                        } else {
                            index += 1;
                            continue;
                        }
                    } else {
                        markup(&mut body, &format!("<{name}>"));
                    }
                    if !void_tag(&name) {
                        if tag.empty {
                            markup(&mut body, &format!("</{name}>"));
                        } else {
                            opened.push(name);
                        }
                    }
                }
            }
            Token::End(name) => {
                if let Some(position) = opened
                    .iter()
                    .rposition(|node| node.eq_ignore_ascii_case(name))
                {
                    while opened.len() > position {
                        if let Some(node) = opened.pop() {
                            markup(&mut body, &format!("</{node}>"));
                        }
                    }
                }
            }
            _ => {}
        }
        index += 1;
    }
    for name in opened.into_iter().rev() {
        markup(&mut body, &format!("</{name}>"));
    }
    if content {
        body
    } else {
        Vec::new()
    }
}

// Scan only static string literals and punctuation in inert page scripts.
#[derive(Clone, Copy)]
enum Js<'a> {
    Word(&'a str),
    String(&'a str),
    Symbol(char),
}

fn js_tokens(mut script: &str, limit: usize) -> Result<Vec<Js<'_>>> {
    let mut result = Vec::new();
    while !script.is_empty() {
        script = script.trim_start_matches(char::is_whitespace);
        if let Some(rest) = script.strip_prefix("//") {
            script = rest.split_once('\n').map_or("", |(_, tail)| tail);
        } else if let Some(rest) = script.strip_prefix("/*") {
            script = rest.split_once("*/").map_or("", |(_, tail)| tail);
        } else if let Some(first) = script.as_bytes().first().copied() {
            ensure!(result.len() < limit, "公众号页面的脚本数据超过解析上限");
            if matches!(first, b'\'' | b'"' | b'\x60') {
                let mut escaped = false;
                let Some(end) = script
                    .bytes()
                    .enumerate()
                    .skip(1)
                    .find_map(|(index, byte)| {
                        if escaped {
                            escaped = false;
                        } else if byte == b'\\' {
                            escaped = true;
                        } else if byte == first {
                            return Some(index);
                        }
                        None
                    })
                else {
                    break;
                };
                if first != b'\x60' {
                    result.push(Js::String(&script[1..end]));
                }
                script = &script[end + 1..];
            } else if first.is_ascii_alphanumeric() || matches!(first, b'_' | b'$') {
                let end = script
                    .bytes()
                    .take_while(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'$'))
                    .count();
                result.push(Js::Word(&script[..end]));
                script = &script[end..];
            } else if let Some(character) = script.chars().next() {
                result.push(Js::Symbol(character));
                script = &script[character.len_utf8()..];
            }
        }
    }
    Ok(result)
}

fn js_text(input: &str) -> String {
    let mut value = String::new();
    let mut characters = input.chars();
    while let Some(character) = characters.next() {
        if character != '\\' {
            value.push(character);
            continue;
        }
        match characters.next() {
            Some(escape @ ('x' | 'u')) => {
                let digits: String = characters
                    .by_ref()
                    .take(if escape == 'x' { 2 } else { 4 })
                    .collect();
                if let Some(character) = u32::from_str_radix(&digits, 16)
                    .ok()
                    .and_then(char::from_u32)
                {
                    value.push(character);
                }
            }
            Some('n') => value.push('\n'),
            Some('r') => value.push('\r'),
            Some('t') => value.push('\t'),
            Some('\n' | '\r') => {}
            Some(character) => value.push(character),
            None => break,
        }
    }
    unescape(&value)
}

fn string_field(window: &[Js<'_>], key: &str) -> Option<String> {
    window.windows(3).find_map(|tokens| match tokens {
        [Js::Word(name) | Js::String(name), Js::Symbol(':'), Js::String(value)] if *name == key => {
            Some(js_text(value))
        }
        _ => None,
    })
}

fn enclosure<'a, 'b>(input: &'a [Js<'b>], open: char, close: char) -> Option<&'a [Js<'b>]> {
    if !matches!(input.first(), Some(Js::Symbol(symbol)) if *symbol == open) {
        return None;
    }
    let mut depth = 1;
    for (index, token) in input.iter().enumerate().skip(1) {
        match token {
            Js::Symbol(symbol) if *symbol == open => depth += 1,
            Js::Symbol(symbol) if *symbol == close => {
                depth -= 1;
                if depth == 0 {
                    return Some(&input[1..index]);
                }
            }
            _ => {}
        }
    }
    None
}

fn object_field<'a, 'b>(
    input: &'a [Js<'b>],
    key: &str,
    assignment: char,
    open: char,
    close: char,
) -> Option<&'a [Js<'b>]> {
    input.iter().enumerate().find_map(|(index, token)| {
        if matches!(token, Js::Word(name) | Js::String(name) if *name == key)
            && matches!(input.get(index + 1), Some(Js::Symbol(symbol)) if *symbol == assignment)
        {
            enclosure(input.get(index + 2..)?, open, close)
        } else {
            None
        }
    })
}

fn picture_urls(input: &[Js<'_>], source: &Url) -> Vec<String> {
    let Some(input) = object_field(input, "picture_page_info_list", '=', '[', ']') else {
        return Vec::new();
    };
    let mut found = Vec::new();
    let mut seen = HashSet::new();
    let mut depth = 0usize;
    for (index, token) in input.iter().enumerate() {
        match token {
            Js::Symbol('{' | '[' | '(') => depth += 1,
            Js::Symbol('}' | ']' | ')') => depth = depth.saturating_sub(1),
            Js::Word("cdn_url") | Js::String("cdn_url") if depth == 1 => {
                if let Some([Js::Symbol(':'), Js::String(value)]) = input.get(index + 1..index + 3)
                {
                    if let Some(url) = image_url(&js_text(value), source) {
                        if seen.insert(url.clone()) {
                            found.push(url);
                        }
                    }
                }
            }
            _ => {}
        }
    }
    found
}

fn timestamp(value: &str) -> Option<i64> {
    let value = value.trim();
    if value.len() == 10 && value.bytes().all(|byte| byte.is_ascii_digit()) {
        return value
            .parse::<i64>()
            .ok()
            .filter(|&time| (946_684_800..4_102_444_800).contains(&time));
    }
    if let Ok(time) = OffsetDateTime::parse(value, &Rfc3339) {
        return Some(time.unix_timestamp());
    }
    let utc_eight = UtcOffset::from_hms(8, 0, 0).ok()?;
    let date_time = PrimitiveDateTime::parse(
        value,
        format_description!("[year]-[month]-[day] [hour]:[minute]:[second]"),
    )
    .or_else(|_| {
        PrimitiveDateTime::parse(
            value,
            format_description!("[year]-[month]-[day] [hour]:[minute]"),
        )
    })
    .ok()?;
    Some(date_time.assume_offset(utc_eight).unix_timestamp())
}

fn script_time(script: &[Js<'_>], key: &str) -> Option<i64> {
    script.windows(3).find_map(|window| match window {
        [Js::Word(name), Js::Symbol('=' | ':'), Js::String(value) | Js::Word(value)]
            if *name == key =>
        {
            timestamp(value)
        }
        _ => None,
    })
}

fn script_author(script: &[Js<'_>]) -> Option<String> {
    if let Some(value) = script.windows(4).find_map(|window| match window {
        [Js::Word("var" | "const" | "let"), Js::Word("nickname"), Js::Symbol('='), Js::String(value)] => Some(js_text(value)),
        _ => None,
    }) {
        return Some(value);
    }
    let assignment = script.windows(4).position(|window| {
        matches!(
            window,
            [
                Js::Word("d"),
                Js::Symbol('.'),
                Js::Word("nick_name"),
                Js::Symbol('=')
            ]
        )
    })?;
    enclosure(&script[assignment + 4..], '(', ')')?
        .windows(2)
        .find_map(|window| match window {
            [Js::Symbol(':'), Js::String(value)] => Some(js_text(value)),
            _ => None,
        })
}

fn normalized(value: String) -> Option<String> {
    let text = value.split_whitespace().collect::<Vec<_>>().join(" ");
    (!text.is_empty()).then(|| text.chars().take(300).collect())
}

fn lines_as_paragraphs(content: &str, body: &mut Vec<BodyPart>) {
    for line in content
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
    {
        markup(body, &format!("<p>{}</p>", escape(line)));
    }
}

pub(super) fn parse(html: &str, source_url: &str) -> Result<ArticlePage> {
    parse_saved(html, source_url, &mut |_, _| None)
}

pub(super) fn parse_saved(
    html: &str,
    source_url: &str,
    saved: &mut impl FnMut(&str, Option<&str>) -> Option<String>,
) -> Result<ArticlePage> {
    ensure!(html.len() <= MAX_HTML_BYTES, "公众号页面超出解析大小限制");
    let source = Url::parse(source_url)?;
    ensure!(
        source.scheme() == "https"
            && source.host_str() == Some("mp.weixin.qq.com")
            && source.username().is_empty()
            && source.password().is_none()
            && source.port().is_none(),
        "公众号页面来源 URL 无效"
    );
    let tokens = tokens(html, MAX_TOKENS)?;
    let mut scripts = Vec::new();
    let mut remaining_script_tokens = MAX_SCRIPT_TOKENS;
    for token in &tokens {
        if let Token::Raw(tag, body) = token {
            if tag.named("script") && tag.attr("src").is_none() {
                let script = js_tokens(body, remaining_script_tokens.min(MAX_TOKENS))?;
                remaining_script_tokens -= script.len();
                scripts.push(script);
            }
        }
    }
    let article_title = text_at(&tokens, "activity-name")
        .or_else(|| meta(&tokens, "og:title"))
        .and_then(normalized);
    let display_publisher = text_at(&tokens, "js_name");
    let script_publisher = || scripts.iter().find_map(|script| script_author(script));
    let author = text_at(&tokens, "js_author_name")
        .or_else(|| display_publisher.clone())
        .or_else(|| meta(&tokens, "author"))
        .or_else(script_publisher)
        .and_then(normalized);
    let publisher = display_publisher
        .or_else(script_publisher)
        .and_then(normalized);
    let published_at = meta(&tokens, "article:published_time")
        .as_deref()
        .and_then(timestamp)
        .or_else(|| {
            text_at(&tokens, "publish_time")
                .as_deref()
                .and_then(timestamp)
        })
        .or_else(|| {
            ["oriCreateTime", "ct", "createTimestamp", "createTime"]
                .into_iter()
                .find_map(|key| scripts.iter().find_map(|script| script_time(script, key)))
        });

    let mut rendered = |id| {
        id_tokens(&tokens, id)
            .map(|tokens| sanitize(tokens, &source, saved))
            .unwrap_or_default()
    };
    let mut body = rendered("js_content");
    if body.is_empty() {
        body = rendered("js_text_desc");
        if body.is_empty() {
            body = rendered("js_image_desc");
        }
        if !body
            .iter()
            .any(|part| matches!(part, BodyPart::Image { .. }))
        {
            body.extend(rendered("img-list"));
        }
    }
    let mut text_title = None;
    if body.is_empty() {
        let text = scripts.iter().find_map(|script| {
            string_field(
                object_field(script, "text_page_info", ':', '{', '}')?,
                "content",
            )
        });
        if let Some(text) = text.as_deref().filter(|value| !value.trim().is_empty()) {
            text_title = text
                .lines()
                .find(|line| !line.trim().is_empty())
                .map(str::to_owned)
                .and_then(normalized);
            lines_as_paragraphs(text, &mut body);
        } else {
            let description = scripts.iter().find_map(|script| {
                string_field(
                    object_field(script, "cgiDataNew", '=', '{', '}')?,
                    "content_noencode",
                )
            });
            if let Some(description) = description {
                lines_as_paragraphs(&description, &mut body);
            }
        }
    }
    let mut seen: HashSet<_> = body
        .iter()
        .filter_map(|part| match part {
            BodyPart::Image { url, .. } => Some(url.clone()),
            _ => None,
        })
        .collect();
    for url in scripts
        .iter()
        .flat_map(|script| picture_urls(script, &source))
    {
        if seen.insert(url.clone()) {
            body.push(BodyPart::Image {
                url,
                alt: String::new(),
            });
        }
    }
    if scripts.iter().any(|script| {
        object_field(script, "video_page_info", ':', '{', '}')
            .and_then(|info| string_field(info, "video_id"))
            .is_some_and(|id| !id.is_empty())
    }) && !body
        .iter()
        .any(|part| matches!(part, BodyPart::Html(html) if html.contains("［视频］")))
    {
        video_link(&mut body, None, &source);
    }
    ensure!(
        !body.is_empty(),
        "公众号页面没有可识别正文，可能已删除或需要在微信中查看"
    );
    let title = text_title
        .or(article_title)
        .context("没有找到公众号文章标题")?;
    Ok(ArticlePage {
        title,
        author,
        publisher,
        published_at,
        body,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    const SOURCE: &str = "https://mp.weixin.qq.com/s/fixture";

    #[test]
    fn parser_rejects_excess_tokens_instead_of_truncating() {
        assert!(tokens("<br><br>", 1).is_err());
        assert!(js_tokens("one + two", 2).is_err());
        assert_eq!(tokens("<br>", 1).unwrap().len(), 1);
        assert_eq!(js_tokens("one  ", 1).unwrap().len(), 1);
    }

    #[test]
    fn saved_images_prefer_local_match_and_preserve_remote_fallback() {
        let html = r#"<meta property="og:title" content="图文">
            <div id="js_content">
                <img src="./article_files/a&amp;b.jpg" data-src="http://mmbiz.qpic.cn/first">
                <img src="./article_files/fallback.jpg" data-src="https://mmbiz.qpic.cn/second">
                <img data-src="https://mmbiz.qpic.cn/third">
            </div>"#;
        let mut attempted = Vec::new();
        let page = parse_saved(html, SOURCE, &mut |src, remote| {
            attempted.push((src.to_owned(), remote.map(str::to_owned)));
            (src == "./article_files/a&b.jpg").then(|| "local:first".to_owned())
        })
        .unwrap();
        assert_eq!(
            attempted,
            [
                (
                    "./article_files/a&b.jpg".to_owned(),
                    Some("https://mmbiz.qpic.cn/first".to_owned())
                ),
                (
                    "./article_files/fallback.jpg".to_owned(),
                    Some("https://mmbiz.qpic.cn/second".to_owned())
                ),
            ]
        );
        let images: Vec<_> = page
            .body
            .iter()
            .filter_map(|part| match part {
                BodyPart::Image { url, .. } => Some(url.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            images,
            [
                "local:first",
                "https://mmbiz.qpic.cn/second",
                "https://mmbiz.qpic.cn/third"
            ]
        );
    }

    #[test]
    fn rich_article_keeps_structure_and_excludes_active_content() {
        let page = parse(r#"<!doctype html><html><head>
            <meta property="article:published_time" content="2025-05-03T10:00:00+08:00">
            </head><body><h1 id="activity-name">文章 &amp; 测试</h1>
            <span id="js_author_name">作者</span><span id="js_name">发布账号</span>
            <div id="js_content"><p style="background:url(https://bad.test)">第一段<br>文本</p>
            <pre><code>&lt;script&gt;literal&lt;/script&gt;</code></pre>
            <a href="javascript:alert(1)" onclick="evil()">安全留字</a>
            <a href="/s/other" ping="https://bad.test">链接</a>
            <img data-src="http://mmbiz.qpic.cn/photo?a=1&amp;b=2" alt="照片" srcset="https://bad.test">
            <img src="https://mmbiz.qpic.cn.bad.test/photo">
            <iframe data-src="https://v.qq.com/video"></iframe>
            <iframe src="https://bad.test/frame"></iframe>
            <svg><script>danger()</script><text>略去</text></svg>
            <script>not_body()</script></div><p>围栏外</p></body></html>"#, SOURCE).unwrap();
        assert_eq!(page.title, "文章 & 测试");
        assert_eq!(page.author.as_deref(), Some("作者"));
        assert_eq!(page.publisher.as_deref(), Some("发布账号"));
        assert_eq!(page.published_at, timestamp("2025-05-03 10:00"));
        assert_eq!(page.body.len(), 3);
        let BodyPart::Html(before) = &page.body[0] else {
            panic!("expected HTML")
        };
        assert!(before.contains("<pre><code>&lt;script&gt;literal&lt;/script&gt;</code></pre>"));
        assert!(before.contains(r#"href="https://mp.weixin.qq.com/s/other""#));
        assert!(!before.contains("javascript:"));
        assert!(!before.contains("bad.test"));
        let text = plain_text(before);
        assert_eq!(
            text.split_whitespace().collect::<Vec<_>>(),
            [
                "第一段",
                "文本",
                "<script>literal</script>",
                "安全留字",
                "链接"
            ]
        );
        assert_eq!(
            page.body[1],
            BodyPart::Image {
                url: "https://mmbiz.qpic.cn/photo?a=1&b=2".to_owned(),
                alt: "照片".to_owned()
            }
        );
        let BodyPart::Html(after) = &page.body[2] else {
            panic!("expected HTML")
        };
        assert!(after.contains("［视频］"));
        assert!(after.contains(r#"href="https://v.qq.com/video""#));
        for suppressed in [
            "<iframe",
            "<script",
            "danger",
            "not_body",
            "围栏外",
            "bad.test",
        ] {
            assert!(!after.contains(suppressed));
        }
    }

    #[test]
    fn accepts_script_data_in_text_and_picture_posts_without_running_it() {
        let text = parse(r#"<div id="js_article"></div><script>
            var ct = '1723675200';
            const nickname = "甲";
            window.cgiDataNew = {text_page_info: {content: '首行\x0a第二行 &amp; \u597d <img src="bad">'}};
            </script>"#, SOURCE).unwrap();
        assert_eq!(text.title, "首行");
        assert_eq!(text.published_at, Some(1723675200));
        assert_eq!(text.author.as_deref(), Some("甲"));
        assert_eq!(text.publisher.as_deref(), Some("甲"));
        assert_eq!(
            text.body,
            vec![BodyPart::Html(
                "<p>首行</p><p>第二行 &amp; 好 &lt;img src=&quot;bad&quot;&gt;</p>".to_owned()
            )]
        );
        let pictures = parse(r#"<meta property="og:title" content="图册"><script>
            window.cgiDataNew = {content_noencode: '图说'};
            window.picture_page_info_list = [
               {cdn_url: 'https://mmbiz.qpic.cn/main', watermark_info: {cdn_url: 'https://mmbiz.qpic.cn/watermark'}},
               {cdn_url: 'https://mmbiz.qlogo.cn/second', share_cover: {cdn_url: 'https://mmbiz.qpic.cn/share'}}
            ];
            </script>"#, SOURCE).unwrap();
        assert_eq!(pictures.body.len(), 3);
        assert_eq!(
            pictures.body[1],
            BodyPart::Image {
                url: "https://mmbiz.qpic.cn/main".to_owned(),
                alt: String::new()
            }
        );
        assert_eq!(
            pictures.body[2],
            BodyPart::Image {
                url: "https://mmbiz.qlogo.cn/second".to_owned(),
                alt: String::new()
            }
        );
        assert!(parse("<title>需要验证</title><form>请验证</form>", SOURCE).is_err());
    }
}
