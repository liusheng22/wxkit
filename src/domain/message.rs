use super::{contact::ContactBook, decode_wcdb_text, write_export, Databases};
use crate::core::accounts::Scope;
use anyhow::{ensure, Context, Result};
use rusqlite::{params_from_iter, Connection, Row};
use serde::Serialize;
use std::{
    collections::{BTreeMap, HashMap},
    io::{BufWriter, Write},
    path::Path,
};
use time::{
    format_description::well_known::Rfc3339, macros::format_description, Date, OffsetDateTime,
    PrimitiveDateTime,
};

pub fn table_name(username: &str) -> String {
    format!("Msg_{:x}", md5::compute(username.as_bytes()))
}

fn timestamp(s: &str, until: bool) -> Result<i64> {
    if let Ok(seconds) = s.parse::<i64>() {
        return Ok(seconds);
    }
    if let Ok(t) = OffsetDateTime::parse(s, &Rfc3339) {
        return Ok(t.unix_timestamp());
    }
    if let Ok(date) = Date::parse(s, format_description!("[year]-[month]-[day]")) {
        return Ok(date.midnight().assume_utc().unix_timestamp() + if until { 86_399 } else { 0 });
    }
    Ok(PrimitiveDateTime::parse(
        s,
        format_description!("[year]-[month]-[day] [hour]:[minute]:[second]"),
    )
    .context("时间格式无效")?
    .assume_utc()
    .unix_timestamp())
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

impl Query<'_> {
    fn has_matches(&self) -> bool {
        self.limit != 0
            && self
                .server_ids
                .is_none_or(|ids| ids.iter().any(|&id| id > 0))
    }
}

pub fn time_range(since: Option<&str>, until: Option<&str>) -> Result<(Option<i64>, Option<i64>)> {
    let since = since.map(|s| timestamp(s, false)).transpose()?;
    let until = until.map(|s| timestamp(s, true)).transpose()?;
    ensure!(
        !matches!((since, until), (Some(a), Some(b)) if a > b),
        "--since 晚于 --until"
    );
    Ok((since, until))
}

#[derive(Serialize)]
pub struct Message {
    chat_username: String,
    chat_name: String,
    local_id: i64,
    server_id: i64,
    sort_seq: i64,
    create_time: i64,
    sender_username: Option<String>,
    sender_name: Option<String>,
    is_self: bool,
    base_type: u32,
    sub_type: u32,
    msg_type: &'static str,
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

    fn message(&self, row: &Row<'_>, query: &Query<'_>) -> rusqlite::Result<Option<Message>> {
        let (base, sub) = packed_type(row)?;
        let raw = raw_body(row)?;
        let (sender, body) = sender_body(
            &raw,
            self.sender(row)?,
            self.username.ends_with("@chatroom"),
        );
        let (msg_type, label) = body_type(base, sub, body);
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
#[derive(PartialEq, Eq, Hash)]
enum Identity {
    Server(i64),
    Local(String, i64, i64, i64),
}
impl Message {
    fn identity(&self) -> Identity {
        if self.server_id != 0 {
            Identity::Server(self.server_id)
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
        let id = msg.identity();
        let order = msg.order();
        if let Some(previous) = self.ids.get(&id) {
            if previous >= &order {
                return;
            }
            self.rows.remove(previous);
        }
        self.ids.insert(id, order.clone());
        self.rows.insert(order, msg);
        if self.rows.len() > capacity {
            let (_, removed) = self.rows.pop_first().unwrap();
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
}

pub(super) struct Sample<'a> {
    pub username: &'a str,
    pub sender: Option<&'a str>,
    pub is_self: bool,
    pub server_id: i64,
    pub create_time: i64,
    pub msg_type: &'static str,
}

impl Shard<'_> {
    fn scan_rows(
        &self,
        chat: Option<&str>,
        since: Option<i64>,
        until: Option<i64>,
        server_ids: Option<&[i64]>,
        ordered: bool,
        mut visit: impl FnMut(&Conversation<'_>, &Row<'_>) -> Result<bool>,
    ) -> Result<()> {
        let order = if ordered {
            "ORDER BY create_time DESC, 3 DESC, local_id DESC, 2 DESC"
        } else {
            ""
        };
        let mut bindings = vec![since.unwrap_or(i64::MIN), until.unwrap_or(i64::MAX)];
        let id_filter = if let Some(ids) = server_ids {
            bindings.extend(ids.iter().copied().filter(|&id| id > 0));
            let placeholders = vec!["?"; bindings.len() - 2].join(",");
            format!("AND server_id IN ({placeholders})")
        } else {
            String::new()
        };
        let mut read = |table: &str, username: &str| -> Result<()> {
            let chat = Conversation {
                username,
                name: self.book.name(username),
                wxid: self.wxid,
                senders: &self.senders,
                book: self.book,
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
        if let Some(username) = chat {
            let table = table_name(username);
            if self.tables.contains_key(&table) {
                read(&table, username)?;
            }
        } else {
            for (table, username) in &self.tables {
                // 旧版消息搜索仅查询按用户名哈希命名的表；统计扫描全部 Msg_* 表。
                if ordered
                    && !table
                        .strip_prefix("Msg_")
                        .is_some_and(|h| h.len() == 32 && h.bytes().all(|b| b.is_ascii_hexdigit()))
                {
                    continue;
                }
                read(table, username)?;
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
        self.scan_rows(chat, since, until, None, false, |chat, row| {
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

    fn window(&self, q: &Query<'_>) -> Result<Window> {
        let capacity = q.offset.saturating_add(q.limit);
        let mut window = Window::default();
        if q.has_matches() {
            self.scan_rows(q.chat, q.since, q.until, q.server_ids, true, |chat, row| {
                if window.rows.len() == capacity {
                    let min = window.rows.first_key_value().unwrap().0;
                    if (row.get(3)?, row.get(2)?, row.get(0)?) < (min.0, min.1, min.2) {
                        return Ok(false);
                    }
                }
                if let Some(msg) = chat.message(row, q)? {
                    window.insert(msg, capacity);
                }
                Ok(true)
            })?;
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

pub(super) fn query_many(
    dbs: &Databases<'_>,
    book: &ContactBook,
    queries: &[Query<'_>],
) -> Result<(Vec<Vec<Message>>, Vec<String>)> {
    let mut windows: Vec<_> = queries.iter().map(|_| Window::default()).collect();
    let skipped = if !queries.iter().any(Query::has_matches) {
        Vec::new()
    } else {
        visit_shards(dbs, book, |shard| {
            // 整个分片读取成功后才合并，避免损坏的分片留下部分结果。
            let local: Vec<_> = queries
                .iter()
                .map(|q| shard.window(q))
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
                writeln!(
                    w,
                    "## {} · {}\n\n{}\n",
                    when,
                    m.sender_name.as_deref().unwrap_or("未知发送者"),
                    m.content
                )?;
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
        assert_eq!(timestamp("-1", false)?, -1);
        assert_eq!(timestamp("1970-01-01", true)?, 86_399);
        assert_eq!(timestamp("1970-01-01 00:01:01", false)?, 61);
        assert_eq!(timestamp("1970-01-01T08:01:01+08:00", false)?, 61);
        assert!(time_range(Some("2"), Some("1")).is_err());
        assert!(timestamp("2023-02-29", false).is_err());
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
        let rows = shard.window(&query)?.rows;
        assert_eq!(
            rows.values().map(|msg| msg.server_id).collect::<Vec<_>>(),
            vec![100]
        );
        query.server_ids = Some(&[]);
        assert!(!query.has_matches());
        assert!(shard.window(&query)?.rows.is_empty());
        query.server_ids = None;
        assert_eq!(shard.window(&query)?.rows.len(), 3);
        query.limit = 0;
        query.offset = 1;
        assert!(shard.window(&query)?.rows.is_empty());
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
