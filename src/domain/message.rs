use super::{contact::ContactBook, decode_wcdb_text, write_export, Databases};
use crate::core::accounts::Scope;
use anyhow::{ensure, Context, Result};
use rusqlite::{params_from_iter, Connection, Row};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    io::{BufWriter, Write},
    path::Path,
};
use time::{
    format_description::well_known::Rfc3339, macros::format_description, Date, OffsetDateTime,
    PrimitiveDateTime, UtcOffset,
};

pub fn table_name(username: &str) -> String {
    format!("Msg_{:x}", md5::compute(username.as_bytes()))
}

fn timestamp(s: &str, until: bool, offset: UtcOffset) -> Result<i64> {
    if let Ok(seconds) = s.parse::<i64>() {
        return Ok(seconds);
    }
    if let Ok(t) = OffsetDateTime::parse(s, &Rfc3339) {
        return Ok(t.unix_timestamp());
    }
    if let Ok(date) = Date::parse(s, format_description!("[year]-[month]-[day]")) {
        return Ok(
            date.midnight().assume_offset(offset).unix_timestamp() + if until { 86_399 } else { 0 }
        );
    }
    let datetime = PrimitiveDateTime::parse(
        s,
        format_description!("[year]-[month]-[day] [hour]:[minute]:[second]"),
    )
    .or_else(|_| {
        PrimitiveDateTime::parse(
            s,
            format_description!("[year]-[month]-[day]T[hour]:[minute]:[second]"),
        )
    })
    .context("时间格式无效")?;
    Ok(datetime.assume_offset(offset).unix_timestamp())
}

pub struct Query<'a> {
    pub chat: Option<&'a str>,
    /// 由会话库标记为未读的服务器消息 ID。空切片不匹配任何消息。
    pub server_ids: Option<&'a [i64]>,
    pub keyword: Option<String>,
    pub since: Option<i64>,
    pub until: Option<i64>,
    pub raw: bool,
    pub limit: usize,
    pub offset: usize,
    pub desc: bool,
}

/// 可筛选的消息类型，与消息输出中的 msg_type 对应。
#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Kind {
    Text,
    Image,
    Voice,
    Video,
    Emoji,
    Card,
    Location,
    File,
    Quote,
    Miniprogram,
    ChatHistory,
    Link,
    System,
    Revoke,
    Other,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Image => "image",
            Self::Voice => "voice",
            Self::Video => "video",
            Self::Emoji => "emoji",
            Self::Card => "card",
            Self::Location => "location",
            Self::File => "file",
            Self::Quote => "quote",
            Self::Miniprogram => "miniprogram",
            Self::ChatHistory => "chat_history",
            Self::Link => "link",
            Self::System => "system",
            Self::Revoke => "revoke",
            Self::Other => "other",
        }
    }
}

#[derive(Default)]
pub struct PageOptions<'a> {
    pub chats: &'a [String],
    pub kinds: &'a [Kind],
    pub senders: &'a [String],
    pub cursor: Option<&'a str>,
}

impl Query<'_> {
    fn has_matches(&self) -> bool {
        self.limit != 0
            && self
                .server_ids
                .is_none_or(|ids| ids.iter().any(|&id| id > 0))
    }
}

pub fn time_range(since: Option<&str>, until: Option<&str>) -> Result<(Option<i64>, Option<i64>)> {
    time_range_in_offset(since, until, None)
}

pub fn time_range_in_offset(
    since: Option<&str>,
    until: Option<&str>,
    offset: Option<&str>,
) -> Result<(Option<i64>, Option<i64>)> {
    let offset = match offset.map(str::trim) {
        None => UtcOffset::UTC,
        Some(value) if value.eq_ignore_ascii_case("UTC") || value.eq_ignore_ascii_case("Z") => {
            UtcOffset::UTC
        }
        Some(value) => {
            let [sign @ (b'+' | b'-'), h1, h2, b':', m1, m2] = value.as_bytes() else {
                anyhow::bail!("时区偏移无效，请使用 UTC、Z 或 ±HH:MM");
            };
            let hour = [*h1, *h2];
            let minute = [*m1, *m2];
            ensure!(
                hour.iter().chain(&minute).all(u8::is_ascii_digit)
                    && hour <= *b"23"
                    && minute <= *b"59",
                "时区偏移无效，请使用 UTC、Z 或 ±HH:MM"
            );
            let pair = |[first, second]: [u8; 2]| ((first - b'0') * 10 + second - b'0') as i8;
            let sign = if *sign == b'-' { -1 } else { 1 };
            UtcOffset::from_hms(sign * pair(hour), sign * pair(minute), 0)?
        }
    };
    let since = since.map(|s| timestamp(s, false, offset)).transpose()?;
    let until = until.map(|s| timestamp(s, true, offset)).transpose()?;
    ensure!(
        !matches!((since, until), (Some(a), Some(b)) if a > b),
        "--since 晚于 --until"
    );
    Ok((since, until))
}

#[derive(Serialize)]
pub struct Message {
    pub(crate) chat_username: String,
    chat_name: String,
    pub(crate) local_id: i64,
    pub(crate) server_id: i64,
    sort_seq: i64,
    pub(crate) create_time: i64,
    sender_username: Option<String>,
    sender_name: Option<String>,
    is_self: bool,
    base_type: u32,
    sub_type: u32,
    pub(crate) msg_type: &'static str,
    #[serde(skip)]
    pub(crate) source_shard: String,
    content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    raw: Option<String>,
}

// 微信消息使用的少量文本元素。CDATA 保留字面值，普通元素还原 XML 实体。
fn element<'a>(xml: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}");
    let mut rest = xml;
    while let Some((_, tail)) = rest.split_once(&open) {
        if tail.starts_with('>') || tail.starts_with(char::is_whitespace) {
            return tail
                .split_once('>')?
                .1
                .split_once(&format!("</{tag}>"))
                .map(|(s, _)| s.trim());
        }
        rest = tail;
    }
    None
}

pub(super) fn tag_text(xml: &str, tag: &str) -> Option<String> {
    let text = element(xml, tag)?;
    let value = if let Some(cdata) = text
        .strip_prefix("<![CDATA[")
        .and_then(|s| s.strip_suffix("]]>"))
    {
        cdata.to_owned()
    } else {
        text.replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&apos;", "'")
            .replace("&amp;", "&")
    };
    (!value.is_empty()).then_some(value)
}

fn classify(base: u32, sub: u32) -> (&'static str, &'static str) {
    match (base, sub) {
        (1, _) => ("text", "文本"),
        (3, _) => ("image", "图片"),
        (34, _) => ("voice", "语音"),
        (43 | 62, _) => ("video", "视频"),
        (47, _) => ("emoji", "表情"),
        (42 | 66, _) => ("card", "名片"),
        (48, _) => ("location", "位置"),
        (49, 6) => ("file", "文件"),
        (49, 57) => ("quote", "引用"),
        (49, 33 | 36) => ("miniprogram", "小程序"),
        (49, 19) => ("chat_history", "聊天记录"),
        (49, 0 | 5) => ("link", "链接"),
        (10000, _) => ("system", "系统消息"),
        (10002, _) => ("revoke", "撤回消息"),
        _ => ("other", "其他消息"),
    }
}

fn summarize(base: u32, body: &str, label: &str) -> String {
    if base == 1 || (!body.trim_start().starts_with('<') && matches!(base, 49 | 10000 | 10002)) {
        return body.to_owned();
    }
    let mut parts = Vec::new();
    if base == 49 {
        let app = element(body, "appmsg").unwrap_or(body);
        for tag in ["title", "des", "url"] {
            if let Some(text) = tag_text(app, tag) {
                parts.push(text);
            }
        }
        if let Some(reference) = element(app, "refermsg") {
            let mut quote = Vec::new();
            if let Some(author) = tag_text(reference, "displayname") {
                quote.push(author);
            }
            if let Some(content) = tag_text(reference, "content") {
                if content.trim_start().starts_with('<') {
                    quote.extend(tag_text(&content, "title"));
                } else {
                    quote.push(content);
                }
            }
            if !quote.is_empty() {
                parts.push(format!("引用：{}", quote.join("：")));
            }
        }
    } else if matches!(base, 10000 | 10002) {
        parts.extend(
            ["replacemsg", "plain", "title", "des", "url", "content"]
                .into_iter()
                .filter_map(|tag| tag_text(body, tag))
                .filter(|text| !text.starts_with('<')),
        );
    }
    if parts.is_empty() {
        format!("[{label}]")
    } else {
        parts.join("\n")
    }
}

fn sender_body<'a>(
    body: &'a str,
    sender: Option<&'a str>,
    group: bool,
) -> (Option<&'a str>, &'a str) {
    if group {
        if let Some((prefix, text)) = body.split_once(":\n") {
            let valid = !prefix.is_empty()
                && prefix
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_-@.".contains(&b));
            if valid && (sender.is_none() || sender == Some(prefix) || prefix.starts_with("wxid_"))
            {
                return (sender.or(Some(prefix)), text);
            }
        }
    }
    (sender, body)
}

fn is_self(account: &str, sender: &str) -> bool {
    account == sender
        || account
            .strip_prefix(sender)
            .and_then(|s| s.strip_prefix('_'))
            .is_some_and(|suffix| {
                suffix.len() == 4 && suffix.bytes().all(|b| b.is_ascii_hexdigit())
            })
}

struct Conversation<'a> {
    username: &'a str,
    name: &'a str,
    wxid: &'a str,
    senders: &'a HashMap<i64, String>,
    book: &'a ContactBook,
    source_shard: &'a str,
}

fn raw_body(row: &Row<'_>) -> rusqlite::Result<String> {
    let raw = decode_wcdb_text(row.get_ref(6)?, row.get(8)?);
    if raw.is_empty() {
        Ok(decode_wcdb_text(row.get_ref(7)?, None))
    } else {
        Ok(raw)
    }
}

fn packed_type(row: &Row<'_>) -> rusqlite::Result<(u32, u32)> {
    let packed = row.get::<_, i64>(4)? as u64;
    Ok((packed as u32, (packed >> 32) as u32))
}

impl Conversation<'_> {
    fn sender(&self, row: &Row<'_>) -> rusqlite::Result<Option<&str>> {
        let id: Option<i64> = row.get(5)?;
        Ok(id
            .and_then(|id| self.senders.get(&id))
            .map(String::as_str)
            .filter(|s| !s.is_empty()))
    }

    fn message(
        &self,
        row: &Row<'_>,
        query: &Query<'_>,
        kinds: &[Kind],
        senders: &[String],
    ) -> rusqlite::Result<Option<Message>> {
        let (base, sub) = packed_type(row)?;
        let accepts = |kind| kinds.is_empty() || kinds.iter().any(|filter| filter.name() == kind);
        if (base != 49 || sub != 0) && !accepts(classify(base, sub).0) {
            return Ok(None);
        }
        let sender = self.sender(row)?;
        let group = self.username.ends_with("@chatroom");
        let matches_sender = |sender: &str| {
            senders.iter().any(|candidate| {
                if candidate == "@me" {
                    is_self(self.wxid, sender)
                } else {
                    candidate == sender
                }
            })
        };
        if !senders.is_empty() && sender.map_or(!group, |sender| !matches_sender(sender)) {
            return Ok(None);
        }
        let raw = raw_body(row)?;
        let (sender, body) = sender_body(&raw, sender, group);
        if !senders.is_empty() && !sender.is_some_and(matches_sender) {
            return Ok(None);
        }
        let (msg_type, label) = body_type(base, sub, body);
        if !accepts(msg_type) {
            return Ok(None);
        }
        let content = summarize(base, body, label);
        if query.keyword.as_ref().is_some_and(|k| {
            !content.to_lowercase().contains(k) && !body.to_lowercase().contains(k)
        }) {
            return Ok(None);
        }
        Ok(Some(Message {
            chat_username: self.username.to_owned(),
            chat_name: self.name.to_owned(),
            local_id: row.get(0)?,
            server_id: row.get(1)?,
            sort_seq: row.get(2)?,
            create_time: row.get(3)?,
            base_type: base,
            sub_type: sub,
            msg_type,
            source_shard: self.source_shard.to_owned(),
            content,
            is_self: sender.is_some_and(|s| is_self(self.wxid, s)),
            sender_name: sender.map(|s| self.book.get(s).map_or(s, |c| &c.display_name).to_owned()),
            sender_username: sender.map(str::to_owned),
            raw: query.raw.then_some(raw),
        }))
    }
}

fn body_type(base: u32, sub: u32, body: &str) -> (&'static str, &'static str) {
    let sub = if base == 49 && sub == 0 {
        element(body, "type")
            .and_then(|s| s.parse().ok())
            .unwrap_or(0)
    } else {
        sub
    };
    classify(base, sub)
}

type Order = (i64, i64, i64, String, i64);
#[derive(Clone, PartialEq, Eq, Hash)]
enum Identity {
    Server(String, i64),
    Local(String, i64, i64, i64),
}
impl Message {
    fn identity(&self) -> Identity {
        if self.server_id != 0 {
            Identity::Server(self.chat_username.clone(), self.server_id)
        } else {
            Identity::Local(
                self.chat_username.clone(),
                self.create_time,
                self.sort_seq,
                self.local_id,
            )
        }
    }
    fn order(&self) -> Order {
        (
            self.create_time,
            self.sort_seq,
            self.local_id,
            self.chat_username.clone(),
            self.server_id,
        )
    }
}

// 只保留 offset + limit 条最新且唯一的记录，列表与搜索无需缓存整个聊天历史。
#[derive(Default)]
struct Window {
    rows: BTreeMap<Order, Message>,
    ids: HashMap<Identity, Order>,
}
impl Window {
    fn insert(&mut self, msg: Message, capacity: usize) {
        self.insert_direction(msg, capacity, true);
    }

    fn insert_direction(&mut self, msg: Message, capacity: usize, newest: bool) {
        let id = msg.identity();
        let order = msg.order();
        if let Some(previous) = self.ids.get(&id) {
            if (newest && previous >= &order) || (!newest && previous <= &order) {
                return;
            }
            self.rows.remove(previous);
        }
        self.ids.insert(id, order.clone());
        self.rows.insert(order, msg);
        if self.rows.len() > capacity {
            let (_, removed) = if newest {
                self.rows.pop_first()
            } else {
                self.rows.pop_last()
            }
            .unwrap();
            self.ids.remove(&removed.identity());
        }
    }
}

pub(super) struct Shard<'a> {
    db: &'a Connection,
    book: &'a ContactBook,
    wxid: &'a str,
    senders: HashMap<i64, String>,
    tables: BTreeMap<String, String>,
    source_shard: &'a str,
}

pub(super) struct Sample<'a> {
    pub username: &'a str,
    pub sender: Option<&'a str>,
    pub is_self: bool,
    pub server_id: i64,
    pub create_time: i64,
    pub msg_type: &'static str,
}

#[derive(Clone, Copy)]
enum Chats<'a> {
    All,
    One(&'a str),
    Many(&'a [String]),
}

#[derive(Clone, Copy)]
enum Ids<'a> {
    Any,
    Server(&'a [i64]),
    Local(i64),
}

#[derive(Clone, Copy)]
struct Scan<'a> {
    chats: Chats<'a>,
    table_fallbacks: &'a HashSet<&'a str>,
    since: Option<i64>,
    until: Option<i64>,
    ids: Ids<'a>,
    ordered: bool,
}

fn scan_for<'a>(
    query: &'a Query<'a>,
    chats: Chats<'a>,
    table_fallbacks: &'a HashSet<&'a str>,
) -> Scan<'a> {
    Scan {
        chats,
        table_fallbacks,
        since: query.since,
        until: query.until,
        ids: query.server_ids.map_or(Ids::Any, Ids::Server),
        ordered: true,
    }
}

fn is_message_table(table: &str) -> bool {
    table
        .strip_prefix("Msg_")
        .is_some_and(|hash| hash.len() == 32 && hash.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn row_order(chat: &Conversation<'_>, row: &Row<'_>) -> rusqlite::Result<Order> {
    Ok((
        row.get(3)?,
        row.get(2)?,
        row.get(0)?,
        chat.username.to_owned(),
        row.get(1)?,
    ))
}

impl Shard<'_> {
    fn scan_rows(
        &self,
        scan: Scan<'_>,
        mut visit: impl FnMut(&Conversation<'_>, &Row<'_>) -> Result<bool>,
    ) -> Result<()> {
        let order = if scan.ordered {
            "ORDER BY create_time DESC, 3 DESC, local_id DESC, 2 DESC"
        } else {
            ""
        };
        let mut bindings = vec![
            scan.since.unwrap_or(i64::MIN),
            scan.until.unwrap_or(i64::MAX),
        ];
        let id_filter = match scan.ids {
            Ids::Server(ids) => {
                bindings.extend(ids.iter().copied().filter(|&id| id > 0));
                let placeholders = vec!["?"; bindings.len() - 2].join(",");
                format!("AND server_id IN ({placeholders})")
            }
            Ids::Local(id) => {
                bindings.push(id);
                "AND local_id = ?3".to_owned()
            }
            Ids::Any => String::new(),
        };
        let mut read = |table: &str, username: &str| -> Result<()> {
            let chat = Conversation {
                username,
                name: self.book.name(username),
                wxid: self.wxid,
                senders: &self.senders,
                book: self.book,
                source_shard: self.source_shard,
            };
            let table = table.replace('"', "\"\"");
            let mut stmt = self.db.prepare(&format!("SELECT local_id, coalesce(server_id,0), coalesce(sort_seq,0), create_time, local_type,
                real_sender_id, message_content, compress_content, WCDB_CT_message_content FROM \"{table}\"
                WHERE create_time BETWEEN ?1 AND ?2 {id_filter} {order}"))?;
            let mut rows = stmt.query(params_from_iter(&bindings))?;
            while let Some(row) = rows.next()? {
                if !visit(&chat, row)? {
                    break;
                }
            }
            Ok(())
        };
        let mut read_chat = |username: &str| -> Result<()> {
            let table = table_name(username);
            if self.tables.contains_key(&table) {
                read(&table, username)?;
            } else if scan.table_fallbacks.contains(username) {
                if let Some(owner) = self.tables.get(username) {
                    read(username, owner)?;
                }
            }
            Ok(())
        };
        match scan.chats {
            Chats::One(username) => read_chat(username)?,
            Chats::Many(usernames) => {
                for username in usernames {
                    read_chat(username)?;
                }
            }
            Chats::All => {
                for (table, username) in &self.tables {
                    // 旧版消息搜索仅查询按用户名哈希命名的表；统计扫描全部 Msg_* 表。
                    if scan.ordered && !is_message_table(table) {
                        continue;
                    }
                    read(table, username)?;
                }
            }
        }
        Ok(())
    }

    pub(super) fn samples(
        &self,
        chat: Option<&str>,
        since: Option<i64>,
        until: Option<i64>,
        mut count: impl FnMut(Sample<'_>),
    ) -> Result<()> {
        let table_fallbacks = HashSet::new();
        let scan = Scan {
            chats: chat.map_or(Chats::All, Chats::One),
            table_fallbacks: &table_fallbacks,
            since,
            until,
            ids: Ids::Any,
            ordered: false,
        };
        self.scan_rows(scan, |chat, row| {
            let (base, sub) = packed_type(row)?;
            let sender = chat.sender(row)?;
            let group = chat.username.ends_with("@chatroom");
            // 仅当 XML 决定子类型、或需要群消息前缀补全发送者时解压正文。
            let raw = if (base == 49 && sub == 0) || (group && sender.is_none()) {
                raw_body(row)?
            } else {
                String::new()
            };
            let (sender, body) = sender_body(&raw, sender, group);
            count(Sample {
                username: chat.username,
                sender,
                is_self: sender.is_some_and(|s| is_self(chat.wxid, s)),
                server_id: row.get(1)?,
                create_time: row.get(3)?,
                msg_type: body_type(base, sub, body).0,
            });
            Ok(true)
        })
    }

    fn window(&self, q: &Query<'_>, table_fallbacks: &HashSet<&str>) -> Result<Window> {
        let capacity = q.offset.saturating_add(q.limit);
        let mut window = Window::default();
        if q.has_matches() {
            self.scan_rows(
                scan_for(q, q.chat.map_or(Chats::All, Chats::One), table_fallbacks),
                |chat, row| {
                    if window.rows.len() == capacity {
                        let min = window.rows.first_key_value().unwrap().0;
                        if (row.get(3)?, row.get(2)?, row.get(0)?) < (min.0, min.1, min.2) {
                            return Ok(false);
                        }
                    }
                    if let Some(msg) = chat.message(row, q, &[], &[])? {
                        window.insert(msg, capacity);
                    }
                    Ok(true)
                },
            )?;
        }
        Ok(window)
    }
}

pub(super) fn visit_shards(
    dbs: &Databases<'_>,
    book: &ContactBook,
    mut visit: impl FnMut(&Shard<'_>) -> Result<()>,
) -> Result<Vec<String>> {
    let mut shards: Vec<_> = dbs
        .dbs
        .iter()
        .filter(|d| d.category == "message" && Scope::Chat.includes(&d.rel_path))
        .collect();
    // 数字分片按编号倒序；相同消息优先保留较新分片的副本。
    shards.sort_by_key(|db| {
        let n = db
            .rel_path
            .trim_start_matches("message/message_")
            .trim_end_matches(".db")
            .trim_start_matches('0');
        std::cmp::Reverse((n.len(), n))
    });
    let contact_names: HashMap<_, _> = book.usernames().map(|s| (table_name(s), s)).collect();
    let mut readable = 0;
    let mut skipped = Vec::new();
    for shard in shards {
        let result = dbs.read(&shard.rel_path, |db| {
            let tables = db
                .prepare(
                    "SELECT name FROM main.sqlite_schema WHERE type='table' AND name GLOB 'Msg_*'",
                )?
                .query_map([], |r| r.get(0))?
                .collect::<rusqlite::Result<Vec<String>>>()?;
            let mut senders = HashMap::new();
            if !tables.is_empty() {
                senders = db
                    .prepare("SELECT rowid, user_name FROM Name2Id WHERE user_name IS NOT NULL")?
                    .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .collect::<rusqlite::Result<HashMap<i64, String>>>()?;
            }
            let names: HashMap<_, _> = senders.values().map(|s| (table_name(s), s)).collect();
            let tables = tables
                .into_iter()
                .map(|t| {
                    let username = names
                        .get(&t)
                        .or_else(|| contact_names.get(&t))
                        .copied()
                        .unwrap_or(&t)
                        .clone();
                    (t, username)
                })
                .collect();
            visit(&Shard {
                db,
                book,
                wxid: dbs.wxid,
                senders,
                tables,
                source_shard: &shard.rel_path,
            })
        });
        match result {
            Ok(()) => readable += 1,
            Err(e) => {
                eprintln!("警告：跳过分片 {}：{e:#}", shard.rel_path);
                skipped.push(shard.rel_path.clone());
            }
        }
    }
    ensure!(readable > 0, "没有可读的消息分片");
    Ok(skipped)
}

#[derive(Serialize)]
pub struct Results {
    pub messages: Vec<Message>,
    pub skipped_shards: Vec<String>,
}

fn resolve_table_fallbacks<'a>(
    dbs: &Databases<'_>,
    book: &ContactBook,
    names: impl IntoIterator<Item = &'a str>,
) -> Result<HashSet<&'a str>> {
    let mut fallbacks: HashSet<_> = names
        .into_iter()
        .filter(|name| is_message_table(name) && book.get(name).is_none())
        .collect();
    if !fallbacks.is_empty() {
        // 真正的用户名优先。跨分片检查，避免把碰巧同名的两个会话合并。
        visit_shards(dbs, book, |shard| {
            fallbacks.retain(|name| {
                !shard.tables.contains_key(&table_name(name))
                    && !shard.senders.values().any(|user| user == *name)
            });
            Ok(())
        })?;
    }
    Ok(fallbacks)
}

pub(super) fn query_many(
    dbs: &Databases<'_>,
    book: &ContactBook,
    queries: &[Query<'_>],
) -> Result<(Vec<Vec<Message>>, Vec<String>)> {
    let mut windows: Vec<_> = queries.iter().map(|_| Window::default()).collect();
    let skipped = if !queries.iter().any(Query::has_matches) {
        Vec::new()
    } else {
        let table_fallbacks = resolve_table_fallbacks(
            dbs,
            book,
            queries
                .iter()
                .filter(|q| q.has_matches())
                .filter_map(|q| q.chat),
        )?;
        visit_shards(dbs, book, |shard| {
            // 整个分片读取成功后才合并，避免损坏的分片留下部分结果。
            let local: Vec<_> = queries
                .iter()
                .map(|q| shard.window(q, &table_fallbacks))
                .collect::<Result<_>>()?;
            for ((window, q), batch) in windows.iter_mut().zip(queries).zip(local) {
                for msg in batch.rows.into_values() {
                    window.insert(msg, q.offset.saturating_add(q.limit));
                }
            }
            Ok(())
        })?
    };
    let batches = windows
        .into_iter()
        .zip(queries)
        .map(|(w, q)| {
            let mut rows: Vec<_> = w
                .rows
                .into_values()
                .rev()
                .skip(q.offset)
                .take(q.limit)
                .collect();
            if !q.desc {
                rows.reverse();
            }
            rows
        })
        .collect();
    Ok((batches, skipped))
}

pub fn query(dbs: &Databases<'_>, book: &ContactBook, q: &Query<'_>) -> Result<Results> {
    let (mut batches, skipped_shards) = query_many(dbs, book, std::slice::from_ref(q))?;
    Ok(Results {
        messages: batches.pop().unwrap(),
        skipped_shards,
    })
}

#[derive(Serialize)]
pub struct Page {
    pub messages: Vec<Message>,
    pub skipped_shards: Vec<String>,
    pub next_cursor: Option<String>,
    pub has_more: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Cursor {
    version: u8,
    query: String,
    last: Order,
    skipped: String,
}

fn query_signature(
    dbs: &Databases<'_>,
    query: &Query<'_>,
    options: &PageOptions<'_>,
) -> Result<String> {
    let mut chats: Vec<&str> = options.chats.iter().map(String::as_str).collect();
    chats.extend(query.chat);
    chats.sort_unstable();
    chats.dedup();
    let mut kinds: Vec<_> = options.kinds.iter().copied().map(Kind::name).collect();
    kinds.sort_unstable();
    kinds.dedup();
    let mut hash = Sha256::new();
    hash.update(dbs.root.as_os_str().as_encoded_bytes());
    hash.update([0]);
    hash.update(serde_json::to_vec(&(
        dbs.wxid,
        chats,
        kinds,
        query.server_ids,
        &query.keyword,
        query.since,
        query.until,
    ))?);
    if !options.senders.is_empty() {
        let mut senders: Vec<_> = options.senders.iter().map(String::as_str).collect();
        senders.sort_unstable();
        senders.dedup();
        hash.update(serde_json::to_vec(&senders)?);
    }
    Ok(format!("{:x}", hash.finalize()))
}

fn coverage_signature(dbs: &Databases<'_>, skipped: &[String]) -> Result<String> {
    let mut shards: Vec<_> = dbs
        .dbs
        .iter()
        .filter(|db| db.category == "message" && Scope::Chat.includes(&db.rel_path))
        .map(|db| db.rel_path.as_str())
        .collect();
    shards.sort_unstable();
    Ok(format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&(shards, skipped))?)
    ))
}

fn load_cursor(token: &str, signature: &str) -> Result<Cursor> {
    ensure!(!token.is_empty() && token.len() <= 4096, "消息续页游标无效");
    let data = hex::decode(token).context("消息续页游标无效")?;
    let cursor: Cursor = serde_json::from_slice(&data).context("消息续页游标无效")?;
    ensure!(
        cursor.version == 1 && cursor.query == signature,
        "续页游标与当前账号或消息筛选条件不匹配"
    );
    Ok(cursor)
}

fn preceding_identities(
    dbs: &Databases<'_>,
    book: &ContactBook,
    query: &Query<'_>,
    options: &PageOptions<'_>,
    scan: Scan<'_>,
    last: &Order,
) -> Result<(HashSet<Identity>, Vec<String>)> {
    let mut identities = HashSet::new();
    let newer = Scan {
        since: Some(scan.since.map_or(last.0, |time| time.max(last.0))),
        ..scan
    };
    let skipped = visit_shards(dbs, book, |shard| {
        let mut local = HashSet::new();
        shard.scan_rows(newer, |chat, row| {
            if row_order(chat, row)? < *last {
                return Ok(false);
            }
            if let Some(message) = chat.message(row, query, options.kinds, options.senders)? {
                local.insert(message.identity());
            }
            Ok(true)
        })?;
        identities.extend(local);
        Ok(())
    })?;
    Ok((identities, skipped))
}

pub fn query_page(
    dbs: &Databases<'_>,
    book: &ContactBook,
    query: &Query<'_>,
    options: &PageOptions<'_>,
) -> Result<Page> {
    ensure!(
        options.cursor.is_none() || query.offset == 0,
        "--cursor 与非零 --offset 不能同时使用"
    );
    ensure!(
        query.chat.is_none() || options.chats.is_empty(),
        "会话筛选重复"
    );
    let signature = query_signature(dbs, query, options)?;
    let cursor = options
        .cursor
        .map(|token| load_cursor(token, &signature))
        .transpose()?;
    let mut page = Page {
        messages: Vec::new(),
        skipped_shards: Vec::new(),
        next_cursor: None,
        has_more: false,
    };
    if !query.has_matches() {
        return Ok(page);
    }
    let chats = if options.chats.is_empty() {
        query.chat.map_or(Chats::All, Chats::One)
    } else {
        Chats::Many(options.chats)
    };
    let table_fallbacks = resolve_table_fallbacks(
        dbs,
        book,
        options.chats.iter().map(String::as_str).chain(query.chat),
    )?;
    let scan = scan_for(query, chats, &table_fallbacks);
    let (blocked, previous) = if let Some(cursor) = &cursor {
        // 同一服务器消息在不同分片可拥有不同本地 ID。先排除已出现在边界
        // 之前的所有副本，避免较旧的副本在后续页重新出现。
        let (blocked, skipped) =
            preceding_identities(dbs, book, query, options, scan, &cursor.last)?;
        ensure!(
            coverage_signature(dbs, &skipped)? == cursor.skipped,
            "可读消息分片已变化，请从第一页重新查询"
        );
        (blocked, Some(skipped))
    } else {
        (HashSet::new(), None)
    };
    let last = cursor.as_ref().map(|cursor| &cursor.last);
    let older = Scan {
        until: last.map_or(scan.until, |last| {
            Some(scan.until.map_or(last.0, |time| time.min(last.0)))
        }),
        ..scan
    };
    let capacity = query.offset.saturating_add(query.limit).saturating_add(1);
    let mut window = Window::default();
    page.skipped_shards = visit_shards(dbs, book, |shard| {
        let mut local = Window::default();
        shard.scan_rows(older, |chat, row| {
            let order = row_order(chat, row)?;
            if last.is_some_and(|last| order >= *last) {
                return Ok(true);
            }
            if local.rows.len() == capacity && order < *local.rows.first_key_value().unwrap().0 {
                return Ok(false);
            }
            if let Some(message) = chat.message(row, query, options.kinds, options.senders)? {
                if !blocked.contains(&message.identity()) {
                    local.insert(message, capacity);
                }
            }
            Ok(true)
        })?;
        for message in local.rows.into_values() {
            window.insert(message, capacity);
        }
        Ok(())
    })?;
    ensure!(
        previous.is_none_or(|skipped| skipped == page.skipped_shards),
        "读取期间可用消息分片已变化，请从第一页重新查询"
    );
    let mut messages = window.rows.into_iter().rev().skip(query.offset);
    let rows: Vec<_> = messages.by_ref().take(query.limit).collect();
    page.has_more = messages.next().is_some();
    if page.has_more {
        if let Some((last, _)) = rows.last() {
            page.next_cursor = Some(hex::encode(serde_json::to_vec(&Cursor {
                version: 1,
                query: signature,
                last: last.clone(),
                skipped: coverage_signature(dbs, &page.skipped_shards)?,
            })?));
        }
    }
    page.messages = rows.into_iter().map(|(_, message)| message).collect();
    if !query.desc {
        page.messages.reverse();
    }
    Ok(page)
}

#[derive(Clone, Copy)]
pub enum MessageId {
    Server(i64),
    Local(i64),
}

#[derive(Serialize)]
pub struct ContextResults {
    pub anchor: Option<Message>,
    pub before: Vec<Message>,
    pub after: Vec<Message>,
    pub skipped_shards: Vec<String>,
}

pub fn context(
    dbs: &Databases<'_>,
    book: &ContactBook,
    chat: &str,
    id: MessageId,
    before: usize,
    after: usize,
    raw: bool,
) -> Result<ContextResults> {
    let ids = match id {
        MessageId::Server(id) | MessageId::Local(id) => [id],
    };
    ensure!(ids[0] > 0, "消息 ID 必须大于零");
    let query = Query {
        chat: Some(chat),
        server_ids: None,
        keyword: None,
        since: None,
        until: None,
        raw,
        limit: 1,
        offset: 0,
        desc: true,
    };
    let table_fallbacks = resolve_table_fallbacks(dbs, book, [chat])?;
    let scan = scan_for(&query, Chats::One(chat), &table_fallbacks);
    let select_anchor = Scan {
        ids: match id {
            MessageId::Server(_) => Ids::Server(&ids),
            MessageId::Local(id) => Ids::Local(id),
        },
        ..scan
    };
    let mut found = Window::default();
    let mut unknown_local_source = None;
    let mut ambiguous_local = false;
    let skipped_shards = visit_shards(dbs, book, |shard| {
        let mut local = Window::default();
        shard.scan_rows(select_anchor, |chat, row| {
            if let Some(message) = chat.message(row, &query, &[], &[])? {
                local.insert(message, 2);
            }
            Ok(true)
        })?;
        for message in local.rows.into_values() {
            if matches!(id, MessageId::Local(_)) && message.server_id == 0 {
                let source =
                    unknown_local_source.get_or_insert_with(|| message.source_shard.clone());
                ambiguous_local |= *source != message.source_shard;
            }
            found.insert(message, 2);
        }
        Ok(())
    })?;
    ensure!(
        !ambiguous_local && found.rows.len() <= 1,
        "该会话有多个相同的本地消息 ID，请改用服务器消息 ID"
    );
    let mut result = ContextResults {
        anchor: None,
        before: Vec::new(),
        after: Vec::new(),
        skipped_shards,
    };
    let Some((boundary, anchor)) = found.rows.pop_last() else {
        return Ok(result);
    };
    let anchor_id = anchor.identity();
    result.anchor = Some(anchor);
    if before == 0 && after == 0 {
        return Ok(result);
    }

    let mut after_window = Window::default();
    let mut newer = HashSet::from([anchor_id.clone()]);
    let newer_scan = Scan {
        since: Some(boundary.0),
        ..scan
    };
    let skipped = visit_shards(dbs, book, |shard| {
        let mut local = Window::default();
        let mut identities = HashSet::new();
        shard.scan_rows(newer_scan, |chat, row| {
            if row_order(chat, row)? <= boundary {
                return Ok(false);
            }
            if let Some(message) = chat.message(row, &query, &[], &[])? {
                let id = message.identity();
                if id != anchor_id {
                    if before > 0 {
                        identities.insert(id);
                    }
                    if after > 0 {
                        local.insert_direction(message, after, false);
                    }
                }
            }
            Ok(true)
        })?;
        newer.extend(identities);
        for message in local.rows.into_values() {
            after_window.insert_direction(message, after, false);
        }
        Ok(())
    })?;
    result.skipped_shards.extend(skipped);
    result.after = after_window.rows.into_values().collect();
    if before > 0 {
        let mut before_window = Window::default();
        let older_scan = Scan {
            until: Some(boundary.0),
            ..scan
        };
        let skipped = visit_shards(dbs, book, |shard| {
            let mut local = Window::default();
            shard.scan_rows(older_scan, |chat, row| {
                let order = row_order(chat, row)?;
                if order >= boundary {
                    return Ok(true);
                }
                if local.rows.len() == before && order < *local.rows.first_key_value().unwrap().0 {
                    return Ok(false);
                }
                if let Some(message) = chat.message(row, &query, &[], &[])? {
                    if !newer.contains(&message.identity()) {
                        local.insert(message, before);
                    }
                }
                Ok(true)
            })?;
            for message in local.rows.into_values() {
                before_window.insert(message, before);
            }
            Ok(())
        })?;
        result.skipped_shards.extend(skipped);
        result.before = before_window.rows.into_values().collect();
    }
    result.skipped_shards.sort();
    result.skipped_shards.dedup();
    Ok(result)
}

pub fn export(root: &Path, out: &Path, format: &str, chat: &str, rows: &[Message]) -> Result<()> {
    write_export(root, out, |file| {
        let mut w = BufWriter::new(file);
        if format == "md" {
            writeln!(w, "# {chat}\n")?;
        }
        for m in rows {
            if format == "jsonl" {
                serde_json::to_writer(&mut w, m)?;
                writeln!(w)?;
            } else {
                let when = OffsetDateTime::from_unix_timestamp(m.create_time)
                    .ok()
                    .and_then(|t| t.format(&Rfc3339).ok())
                    .unwrap_or_else(|| m.create_time.to_string());
                let sender = m.sender_name.as_deref().unwrap_or("未知发送者");
                if format == "txt" {
                    writeln!(w, "[{when}] {sender}\n{}\n", m.content)?;
                } else {
                    writeln!(w, "## {when} · {sender}\n\n{}\n", m.content)?;
                }
                if let Some(raw) = &m.raw {
                    writeln!(w, "原文\n")?;
                    for line in raw.lines() {
                        writeln!(w, "    {line}")?;
                    }
                    writeln!(w)?;
                }
            }
        }
        w.flush()?;
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn time_bounds_are_inclusive_and_handle_offsets() -> Result<()> {
        assert_eq!(timestamp("-1", false, UtcOffset::UTC)?, -1);
        assert_eq!(timestamp("1970-01-01", true, UtcOffset::UTC)?, 86_399);
        assert_eq!(timestamp("1970-01-01 00:01:01", false, UtcOffset::UTC)?, 61);
        assert_eq!(
            timestamp("1970-01-01T08:01:01+08:00", false, UtcOffset::UTC)?,
            61
        );
        assert!(time_range(Some("2"), Some("1")).is_err());
        assert!(timestamp("2023-02-29", false, UtcOffset::UTC).is_err());
        Ok(())
    }

    #[test]
    fn time_bounds_support_fixed_offsets_without_overriding_explicit_times() -> Result<()> {
        assert_eq!(
            time_range_in_offset(Some("1970-01-01"), Some("1970-01-01"), Some("+08:00"))?,
            (Some(-28_800), Some(57_599))
        );
        assert_eq!(
            time_range_in_offset(Some("1970-01-01T00:00:00"), None, Some("-05:30"))?,
            (Some(19_800), None)
        );
        assert_eq!(
            time_range_in_offset(Some("1970-01-01T00:00:00Z"), Some("61"), Some("+08:00"))?,
            (Some(0), Some(61))
        );
        for offset in ["UTC", "Z"] {
            assert_eq!(
                time_range_in_offset(Some("1970-01-01 00:00:00"), None, Some(offset))?,
                (Some(0), None)
            );
        }
        for invalid in ["+24:00", "+08:70", "Asia/Shanghai", "08:00"] {
            assert!(time_range_in_offset(Some("1970-01-01"), None, Some(invalid)).is_err());
        }
        Ok(())
    }

    #[test]
    fn unread_ids_select_only_matching_messages_within_time_bounds() -> Result<()> {
        let db = Connection::open_in_memory()?;
        let table = table_name("friend");
        db.execute_batch(&format!(
            "CREATE TABLE {table} (local_id, server_id, sort_seq, create_time, local_type,
                 real_sender_id, message_content, compress_content, WCDB_CT_message_content);
             INSERT INTO {table} VALUES
                 (1, 100, 1, 11, 1, NULL, 'matched', NULL, NULL),
                 (2, 200, 2, 12, 1, NULL, 'unmatched', NULL, NULL),
                 (3, 300, 3, 15, 1, NULL, 'outside time range', NULL, NULL),
                 (4,   0, 4, 13, 1, NULL, 'unknown server ID', NULL, NULL);"
        ))?;
        let book = ContactBook::default();
        let shard = Shard {
            db: &db,
            book: &book,
            wxid: "me",
            senders: HashMap::new(),
            tables: BTreeMap::from([(table, "friend".into())]),
            source_shard: "message/message_0.db",
        };
        let mut query = Query {
            chat: Some("friend"),
            server_ids: Some(&[0, 100, 100, 300]),
            keyword: None,
            since: Some(11),
            until: Some(13),
            raw: false,
            limit: 20,
            offset: 0,
            desc: false,
        };
        let table_fallbacks = HashSet::new();
        let rows = shard.window(&query, &table_fallbacks)?.rows;
        assert_eq!(
            rows.values().map(|msg| msg.server_id).collect::<Vec<_>>(),
            vec![100]
        );
        query.server_ids = Some(&[]);
        assert!(!query.has_matches());
        assert!(shard.window(&query, &table_fallbacks)?.rows.is_empty());
        query.server_ids = None;
        assert_eq!(shard.window(&query, &table_fallbacks)?.rows.len(), 3);
        query.limit = 0;
        query.offset = 1;
        assert!(shard.window(&query, &table_fallbacks)?.rows.is_empty());
        Ok(())
    }

    #[test]
    fn unassigned_chat_search_result_opens_context_without_mixing_regular_chat() -> Result<()> {
        use crate::core::{accounts::Account, keystore::Store};
        use std::fs;

        let tmp = tempfile::tempdir()?;
        let root = tmp.path().join("source");
        let account = Account {
            wxid: "me".into(),
            storage: root.join("me/db_storage"),
        };
        let messages = account.storage.join("message");
        fs::create_dir_all(&messages)?;
        let unmapped_table = table_name("unlisted");
        let schema = "(local_id, server_id, sort_seq, create_time, local_type,
            real_sender_id, message_content, compress_content, WCDB_CT_message_content)";
        let first = Connection::open(messages.join("message_0.db"))?;
        first.execute_batch(&format!(
            "CREATE TABLE Name2Id(user_name);
             CREATE TABLE {unmapped_table}{schema};
             INSERT INTO {unmapped_table} VALUES (1, 42, 1, 100, 1, NULL, 'table hit', NULL, NULL);"
        ))?;
        drop(first);
        let dbs = account.scan()?;
        let cache = tmp.path().join("cache");
        let store = Store::load(&tmp.path().join("data"), &account.wxid)?;
        let reads = Databases {
            root: &root,
            cache: &cache,
            wxid: &account.wxid,
            dbs: &dbs,
            store: &store,
        };
        let book = ContactBook::default();
        let query_scope = Query {
            chat: None,
            server_ids: None,
            keyword: Some("table hit".into()),
            since: None,
            until: None,
            raw: false,
            limit: 1,
            offset: 0,
            desc: true,
        };
        let results = query_page(&reads, &book, &query_scope, &PageOptions::default())?;
        assert_eq!(results.messages[0].chat_username, unmapped_table);
        let selected = context(
            &reads,
            &book,
            &results.messages[0].chat_username,
            MessageId::Server(results.messages[0].server_id),
            0,
            0,
            false,
        )?;
        assert_eq!(selected.anchor.unwrap().content, "table hit");
        let scoped = Query {
            chat: Some(&unmapped_table),
            ..query_scope
        };
        assert_eq!(query(&reads, &book, &scoped)?.messages.len(), 1);

        let ordinary_table = table_name(&unmapped_table);
        let second = Connection::open(messages.join("message_1.db"))?;
        second.execute_batch(&format!(
            "CREATE TABLE Name2Id(user_name);
             INSERT INTO Name2Id VALUES ('{unmapped_table}');
             CREATE TABLE {ordinary_table}{schema};
             INSERT INTO {ordinary_table} VALUES (1, 42, 1, 90, 1, NULL, 'ordinary hit', NULL, NULL);"
        ))?;
        drop(second);
        let dbs = account.scan()?;
        let reads = Databases { dbs: &dbs, ..reads };
        let selected = context(
            &reads,
            &book,
            &unmapped_table,
            MessageId::Server(42),
            0,
            0,
            false,
        )?;
        assert_eq!(selected.anchor.unwrap().content, "ordinary hit");
        assert!(query(&reads, &book, &scoped)?.messages.is_empty());
        Ok(())
    }

    #[test]
    fn cursor_pages_filter_before_limits_and_exclude_older_copies() -> Result<()> {
        use crate::core::{accounts::Account, keystore::Store};
        use std::fs;

        let tmp = tempfile::tempdir()?;
        let root = tmp.path().join("source");
        let account = Account {
            wxid: "me".into(),
            storage: root.join("me/db_storage"),
        };
        let messages = account.storage.join("message");
        fs::create_dir_all(&messages)?;
        let friend = table_name("friend");
        let another = table_name("another");
        let group = table_name("team@chatroom");
        let schema = "(local_id, server_id, sort_seq, create_time, local_type,
             real_sender_id, message_content, compress_content, WCDB_CT_message_content)";
        let db = Connection::open(messages.join("message_0.db"))?;
        db.execute_batch(&format!(
            "CREATE TABLE Name2Id(user_name);
             INSERT INTO Name2Id VALUES ('friend'), ('another'), ('team@chatroom');
             INSERT INTO Name2Id(rowid,user_name) VALUES (20, 'wxid_alice'), (21, 'wxid_bob'), (22, 'me');
             CREATE TABLE {friend}{schema};
             CREATE TABLE {another}{schema};
             CREATE TABLE {group}{schema};
             INSERT INTO {friend} VALUES
                (1, 10, 1, 100, 1, 20, 'first', NULL, NULL),
                (2, 20, 2, 100, 1, 20, 'second', NULL, NULL),
                (3, 30, 3, 100, 1, NULL, 'old duplicate', NULL, NULL),
                (6, 60, 6, 100, 3, NULL, '', NULL, NULL);
             INSERT INTO {another} VALUES
                (1, 50, 1, 100, 1, NULL, 'other chat', NULL, NULL);
             INSERT INTO {group} VALUES
                (1, 70, 7, 100, 1, NULL, 'wxid_alice:' || char(10) || 'legacy sender', NULL, NULL),
                (2, 80, 8, 100, 1, 21, 'wxid_alice:' || char(10) || 'sender metadata wins', NULL, NULL),
                (3, 90, 9, 100, 1, NULL, 'unresolved sender', NULL, NULL),
                (4, 100, 10, 100, 1, 22, '我答应处理', NULL, NULL);"
        ))?;
        drop(db);
        let db = Connection::open(messages.join("message_1.db"))?;
        db.execute_batch(&format!(
            "CREATE TABLE Name2Id(user_name);
             INSERT INTO Name2Id VALUES ('friend');
             CREATE TABLE {friend}{schema};
             INSERT INTO {friend} VALUES
                (4, 30, 4, 100, 1, NULL, 'new duplicate', NULL, NULL),
                (5, 50, 5, 100, 1, NULL, 'newest text', NULL, NULL),
                (2, 21, 0, 99, 1, NULL, 'ambiguous local ID', NULL, NULL);"
        ))?;
        drop(db);
        fs::write(messages.join("message_2.db"), vec![7; 4096])?;
        let dbs = account.scan()?;
        let cache = tmp.path().join("cache");
        let store = Store::load(&tmp.path().join("data"), &account.wxid)?;
        let reads = Databases {
            root: &root,
            cache: &cache,
            wxid: &account.wxid,
            dbs: &dbs,
            store: &store,
        };
        let book = ContactBook::default();
        let query = Query {
            chat: None,
            server_ids: None,
            keyword: None,
            since: Some(100),
            until: None,
            raw: false,
            limit: 1,
            offset: 0,
            desc: true,
        };
        let chats = ["friend".to_owned(), "another".to_owned()];
        let mut cursor = None;
        let mut observations = Vec::new();
        loop {
            let page = query_page(
                &reads,
                &book,
                &query,
                &PageOptions {
                    chats: &chats,
                    kinds: &[Kind::Text],
                    cursor: cursor.as_deref(),
                    senders: &[],
                },
            )?;
            assert_eq!(page.skipped_shards, ["message/message_2.db"]);
            assert_eq!(page.messages.len(), 1);
            let message = &page.messages[0];
            observations.push((message.chat_username.clone(), message.server_id));
            assert!(observations.len() <= 5, "续页返回了重复记录");
            cursor = page.next_cursor;
            if !page.has_more {
                assert!(cursor.is_none());
                break;
            }
            assert!(cursor.is_some());
        }
        assert_eq!(
            observations,
            [
                ("friend".into(), 50),
                ("friend".into(), 30),
                ("friend".into(), 20),
                ("friend".into(), 10),
                ("another".into(), 50),
            ]
        );
        let chats = ["friend".to_owned(), "team@chatroom".to_owned()];
        let senders = ["wxid_alice".to_owned()];
        let sender_query = PageOptions {
            chats: &chats,
            senders: &senders,
            ..PageOptions::default()
        };
        let first = query_page(&reads, &book, &query, &sender_query)?;
        assert_eq!(first.messages[0].server_id, 70);
        assert_eq!(
            first.messages[0].sender_username.as_deref(),
            Some("wxid_alice")
        );
        let cursor = first.next_cursor.as_deref().unwrap();
        let next = query_page(
            &reads,
            &book,
            &query,
            &PageOptions {
                cursor: Some(cursor),
                ..sender_query
            },
        )?;
        assert_eq!(next.messages[0].server_id, 20);
        assert!(query_page(
            &reads,
            &book,
            &query,
            &PageOptions {
                chats: &chats,
                cursor: Some(cursor),
                ..PageOptions::default()
            }
        )
        .is_err());
        let my_messages = query_page(
            &reads,
            &book,
            &query,
            &PageOptions {
                chats: &chats,
                senders: &["@me".to_owned()],
                ..PageOptions::default()
            },
        )?;
        assert_eq!(my_messages.messages[0].server_id, 100);
        assert!(my_messages.messages[0].is_self);
        assert!(!my_messages.has_more);
        let context = context(&reads, &book, "friend", MessageId::Server(30), 2, 2, false)?;
        assert_eq!(context.anchor.unwrap().content, "new duplicate");
        assert_eq!(
            context
                .before
                .iter()
                .map(|m| m.server_id)
                .collect::<Vec<_>>(),
            [10, 20]
        );
        assert_eq!(
            context
                .after
                .iter()
                .map(|m| m.server_id)
                .collect::<Vec<_>>(),
            [50, 60]
        );
        assert_eq!(context.skipped_shards, ["message/message_2.db"]);
        assert!(super::context(&reads, &book, "friend", MessageId::Local(2), 0, 0, false).is_err());
        Ok(())
    }

    #[test]
    fn message_types_and_group_sender() {
        for (base, sub, label) in [
            (1, 0, "text"),
            (3, 0, "image"),
            (34, 0, "voice"),
            (43, 0, "video"),
            (47, 0, "emoji"),
            (42, 0, "card"),
            (48, 0, "location"),
            (49, 5, "link"),
            (49, 6, "file"),
            (49, 57, "quote"),
            (49, 36, "miniprogram"),
            (49, 19, "chat_history"),
            (10000, 0, "system"),
            (10002, 0, "revoke"),
            (999, 1, "other"),
        ] {
            assert_eq!(classify(base, sub).0, label);
        }
        assert_eq!(
            sender_body("wxid_me:\nhi", None, true),
            (Some("wxid_me"), "hi")
        );
        assert_eq!(
            sender_body("wxid_me:\nhi", None, false),
            (None, "wxid_me:\nhi")
        );
        assert!(is_self("wxid_me_0cbe", "wxid_me"));
        assert!(!is_self("wxid_meow_0cbe", "wxid_me"));
        assert_eq!(
            summarize(10002, "<replacemsg><![CDATA[撤回]]></replacemsg>", ""),
            "撤回"
        );
    }
}
