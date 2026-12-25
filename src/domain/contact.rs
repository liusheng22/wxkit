use super::has_table;
use anyhow::{bail, ensure, Context, Result};
use rusqlite::{params, types::ValueRef, Connection, OptionalExtension};
use serde::Serialize;
use std::collections::BTreeMap;

pub const DB: &str = "contact/contact.db";

#[derive(Clone, Serialize)]
pub struct Contact {
    pub username: String,
    pub display_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group_display_name: Option<String>,
    pub remark: String,
    pub nick_name: String,
    pub alias: String,
    pub kind: &'static str,
    pub is_group: bool,
    pub member_count: Option<usize>,
    pub labels: Vec<String>,
    #[serde(skip)]
    label_ids: Vec<i64>,
    #[serde(skip)]
    pinyin: String,
    #[serde(skip)]
    pub(super) chat_room_notify: Option<i64>,
    #[serde(skip)]
    pub(super) flag: Option<i64>,
}

pub fn kind(username: &str, local_type: i64) -> &'static str {
    if username.ends_with("@chatroom") {
        "group"
    } else if username.starts_with("gh_") {
        "official"
    } else if matches!(
        username,
        "filehelper"
            | "weixin"
            | "fmessage"
            | "newsapp"
            | "medianote"
            | "floatbottle"
            | "qmessage"
            | "tmessage"
            | "qqmail"
            | "mphelper"
    ) {
        "system"
    } else if username.starts_with("wxid_") || local_type == 1 {
        "person"
    } else {
        "other"
    }
}

impl Contact {
    fn unnamed(username: String) -> Self {
        let kind = kind(&username, 0);
        Self {
            display_name: username.clone(),
            group_display_name: None,
            username,
            kind,
            is_group: kind == "group",
            remark: String::new(),
            nick_name: String::new(),
            alias: String::new(),
            member_count: None,
            labels: Vec::new(),
            label_ids: Vec::new(),
            pinyin: String::new(),
            chat_room_notify: None,
            flag: None,
        }
    }

    fn matches(&self, lower: &str) -> bool {
        [
            &self.username,
            &self.display_name,
            &self.remark,
            &self.nick_name,
            &self.alias,
            &self.pinyin,
        ]
        .iter()
        .any(|field| field.to_lowercase().contains(lower))
    }
}

#[derive(Default)]
pub struct ContactBook {
    contacts: BTreeMap<String, Contact>,
    pub readable: bool,
    cards: BTreeMap<String, BTreeMap<String, String>>,
    members: BTreeMap<String, Vec<String>>,
    labels: BTreeMap<i64, Label>,
}

#[derive(Serialize)]
pub struct Label {
    label_id: i64,
    name: String,
    sort_order: i64,
    contact_count: usize,
}

fn varint(input: &mut &[u8]) -> Option<u64> {
    let mut value = 0;
    for shift in (0..64).step_by(7) {
        let (&byte, tail) = input.split_first()?;
        *input = tail;
        if shift == 63 && byte > 1 {
            return None;
        }
        value |= u64::from(byte & 0x7f) << shift;
        if byte < 128 {
            return Some(value);
        }
    }
    None
}

fn top_level_bytes(mut input: &[u8], wanted: u64) -> Option<Vec<&[u8]>> {
    let mut fields = Vec::new();
    let mut groups = Vec::new();
    while !input.is_empty() {
        let key = varint(&mut input)?;
        let field = key >> 3;
        if !(1..1 << 29).contains(&field) {
            return None;
        }
        match key & 7 {
            0 => {
                varint(&mut input)?;
            }
            1 => input = input.get(8..)?,
            2 => {
                let len = usize::try_from(varint(&mut input)?).ok()?;
                let (value, rest) = input.split_at_checked(len)?;
                input = rest;
                if field == wanted && groups.is_empty() {
                    fields.push(value);
                }
            }
            3 => groups.push(field),
            4 if groups.pop() == Some(field) => {}
            5 => input = input.get(4..)?,
            _ => return None,
        }
    }
    groups.is_empty().then_some(fields)
}

fn label_ids(input: &[u8]) -> Option<Vec<i64>> {
    let mut ids = Vec::new();
    for value in top_level_bytes(input, 30)? {
        for id in std::str::from_utf8(value)
            .ok()?
            .split(',')
            .filter_map(|s| s.trim().parse().ok())
        {
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
    }
    Some(ids)
}

impl ContactBook {
    pub fn load(db: &Connection) -> Result<Self> {
        let mut book = Self::default();
        let column = |name: &str| -> Result<bool> {
            Ok(db.query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('contact') WHERE name=?1 COLLATE NOCASE)",
                [name],
                |row| row.get(0),
            )?)
        };
        let has_room_notify = column("chat_room_notify")?;
        let has_flag = column("flag")?;
        if has_table(db, "contact_label")? {
            let mut labels = db.prepare("SELECT label_id_, coalesce(label_name_,''), coalesce(sort_order_,0) FROM contact_label")?;
            for label in labels.query_map([], |r| {
                Ok(Label {
                    label_id: r.get(0)?,
                    name: r.get(1)?,
                    sort_order: r.get(2)?,
                    contact_count: 0,
                })
            })? {
                let label = label?;
                book.labels.insert(label.label_id, label);
            }
        }
        for table in ["contact", "stranger"] {
            if table == "stranger" && !has_table(db, table)? {
                continue;
            }
            let is_contact = table == "contact";
            let extra = if is_contact && !book.labels.is_empty() && column("extra_buffer")? {
                "extra_buffer"
            } else {
                "NULL"
            };
            let room_notify = if is_contact && has_room_notify {
                "chat_room_notify"
            } else {
                "NULL"
            };
            let flag = if is_contact && has_flag {
                "flag"
            } else {
                "NULL"
            };
            let mut stmt = db.prepare(&format!(
                "SELECT username, local_type, remark, nick_name, alias,
                remark_quan_pin, remark_pin_yin_initial, pin_yin_initial, quan_pin,
                {extra}, {room_notify}, {flag} FROM {table}
                WHERE username IS NOT NULL AND username != '' ORDER BY rowid"
            ))?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                let field = |i| -> rusqlite::Result<String> {
                    Ok(row.get::<_, Option<String>>(i)?.unwrap_or_default())
                };
                let integer = |i| -> rusqlite::Result<Option<i64>> {
                    Ok(match row.get_ref(i)? {
                        ValueRef::Integer(n) => Some(n),
                        _ => None,
                    })
                };
                let username = field(0)?;
                if book.contacts.contains_key(&username) {
                    continue;
                }
                let label_ids = match row.get_ref(9)? {
                    ValueRef::Blob(bytes) => label_ids(bytes).unwrap_or_default(),
                    _ => Vec::new(),
                };
                let mut labels = Vec::new();
                for id in &label_ids {
                    if let Some(label) = book.labels.get_mut(id) {
                        label.contact_count += 1;
                        labels.push(label.name.clone());
                    }
                }
                let kind = kind(&username, row.get::<_, Option<i64>>(1)?.unwrap_or_default());
                let (remark, nick_name, alias) = (field(2)?, field(3)?, field(4)?);
                let display_name = [&remark, &nick_name, &alias]
                    .into_iter()
                    .find(|s| !s.trim().is_empty())
                    .unwrap_or(&username)
                    .clone();
                book.contacts.entry(username.clone()).or_insert(Contact {
                    username,
                    display_name,
                    group_display_name: None,
                    remark,
                    nick_name,
                    alias,
                    kind,
                    is_group: kind == "group",
                    member_count: None,
                    labels,
                    label_ids,
                    pinyin: [field(5)?, field(6)?, field(7)?, field(8)?].join("\n"),
                    chat_room_notify: integer(10)?,
                    flag: integer(11)?,
                });
            }
        }
        if has_table(db, "chat_room")?
            && has_table(db, "chatroom_member")?
            && has_table(db, "name2id")?
        {
            let mut stmt = db.prepare("SELECT DISTINCT r.username, n.username
                FROM chat_room r LEFT JOIN chatroom_member m ON m.room_id=r.id
                LEFT JOIN (SELECT rowid AS member_id, username FROM name2id) n ON n.member_id=m.member_id
                WHERE r.username IS NOT NULL ORDER BY r.username, n.username")?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                let room: String = row.get(0)?;
                let members = book.members.entry(room.clone()).or_default();
                if let Some(member) = row.get(1)? {
                    members.push(member);
                }
                book.contacts
                    .entry(room.clone())
                    .or_insert_with(|| Contact::unnamed(room))
                    .member_count = Some(members.len());
            }
        }
        if has_table(db, "chat_room")? {
            let columns = |table: &str| -> Result<Vec<String>> {
                Ok(db
                    .prepare("SELECT lower(name) FROM pragma_table_info(?)")?
                    .query_map([table], |r| r.get(0))?
                    .collect::<rusqlite::Result<_>>()?)
            };
            let cols = columns("chat_room")?;
            for col in ["ext_buffer", "room_data"] {
                if !cols.iter().any(|s| s == col) {
                    continue;
                }
                let mut stmt = db.prepare(&format!(
                    "SELECT username,{col} FROM chat_room WHERE username IS NOT NULL"
                ))?;
                let mut rows = stmt.query([])?;
                while let Some(r) = rows.next()? {
                    let room: String = r.get(0)?;
                    let ValueRef::Blob(buf) = r.get_ref(1)? else {
                        continue;
                    };
                    // RoomData 的重复成员字段，每项的 1、2 分别为用户名和群内显示名。
                    for member in top_level_bytes(buf, 1).unwrap_or_default() {
                        let field = |n| nonempty_text(top_level_bytes(member, n)?.first()?);
                        if let (Some(id), Some(card)) = (field(1), field(2)) {
                            let members = book.members.entry(room.clone()).or_default();
                            if !members.contains(&id) {
                                members.push(id.clone())
                            }
                            book.cards.entry(room.clone()).or_default().insert(id, card);
                        }
                    }
                    if let Some(members) = book.members.get(&room) {
                        book.contacts
                            .entry(room.clone())
                            .or_insert_with(|| Contact::unnamed(room))
                            .member_count = Some(members.len());
                    }
                }
            }
            let cols = columns("chatroom_member")?;
            if let Some(col) = ["display_name", "room_nickname", "nick_name"]
                .into_iter()
                .find(|k| cols.iter().any(|s| s == k))
            {
                if has_table(db, "name2id")? {
                    let mut stmt=db.prepare(&format!("SELECT r.username,n.username,m.{col} FROM chatroom_member m JOIN chat_room r ON r.id=m.room_id JOIN name2id n ON n.rowid=m.member_id WHERE trim(m.{col})!='' AND r.username IS NOT NULL AND n.username IS NOT NULL"))?;
                    let mut rows = stmt.query([])?;
                    while let Some(r) = rows.next()? {
                        book.cards
                            .entry(r.get(0)?)
                            .or_default()
                            .insert(r.get(1)?, r.get(2)?);
                    }
                }
            }
        }
        book.readable = true;
        Ok(book)
    }
    pub fn with_titles(mut self, sources: &super::Databases<'_>) -> Self {
        let _=sources.read("session/session.db",|db|{
            if has_table(db,"SessionNoContactInfoTable")?{
                let mut stmt=db.prepare("SELECT username,session_title FROM SessionNoContactInfoTable WHERE username LIKE '%@chatroom' AND trim(session_title)!=''")?;
                let mut rows=stmt.query([])?;
                while let Some(r)=rows.next()?{
                    let id:String=r.get(0)?;
                    let c=self.contacts.entry(id.clone()).or_insert_with(||Contact::unnamed(id));
                    if c.display_name==c.username{c.display_name=r.get(1)?;}
                }
            }
            Ok(())
        });
        self
    }
    pub fn card(&self, room: &str, user: &str) -> Option<&str> {
        self.cards.get(room)?.get(user).map(String::as_str)
    }
    pub fn card_sender(&self, room: &str, name: &str) -> Result<Option<String>> {
        let mut matches = self
            .cards
            .get(room)
            .into_iter()
            .flatten()
            .filter(|(_, s)| s.as_str() == name);
        let first = matches.next();
        ensure!(matches.next().is_none(), "群名片重名，请指定发送人微信 ID");
        Ok(first.map(|(id, _)| id.clone()))
    }
    pub fn get(&self, username: &str) -> Option<&Contact> {
        self.contacts.get(username)
    }

    pub fn name<'a>(&'a self, username: &'a str) -> &'a str {
        self.get(username).map_or(username, |c| &c.display_name)
    }

    pub fn usernames(&self) -> impl Iterator<Item = &String> {
        self.contacts.keys()
    }

    pub fn labels(&self) -> Vec<&Label> {
        let mut labels: Vec<_> = self.labels.values().collect();
        labels.sort_by_key(|l| (l.sort_order, l.label_id));
        labels
    }

    pub fn list(
        &self,
        kind_filter: &str,
        label: Option<&str>,
        limit: usize,
        offset: usize,
    ) -> Vec<&Contact> {
        let selected = label.map(|s| {
            let lower = s.to_lowercase();
            self.labels
                .values()
                .filter(|l| l.label_id.to_string() == s || l.name.to_lowercase() == lower)
                .map(|l| l.label_id)
                .collect::<Vec<_>>()
        });
        self.contacts
            .values()
            .filter(|c| kind_filter == "all" || c.kind == kind_filter)
            .filter(|c| {
                selected
                    .as_ref()
                    .is_none_or(|ids| c.label_ids.iter().any(|id| ids.contains(id)))
            })
            .skip(offset)
            .take(limit)
            .collect()
    }

    pub fn search(&self, query: &str, limit: usize) -> Vec<&Contact> {
        let lower = query.to_lowercase();
        self.contacts
            .values()
            .filter(|c| c.matches(&lower))
            .take(limit)
            .collect()
    }

    pub fn resolve_chat(&self, query: &str) -> Result<Option<&Contact>> {
        ensure!(!query.trim().is_empty(), "会话名称为空");
        if let Some(contact) = self.get(query) {
            return Ok(Some(contact));
        }
        let mut candidates: Vec<_> = self
            .contacts
            .values()
            .filter(|c| {
                [
                    c.display_name.as_str(),
                    c.remark.as_str(),
                    &c.nick_name,
                    &c.alias,
                ]
                .contains(&query)
            })
            .take(10)
            .collect();
        if candidates.is_empty() {
            candidates = self.search(query, 10);
        }
        one_match(&candidates)
    }

    fn resolve_detail(&self, query: &str) -> Result<&Contact> {
        let query = query.trim();
        ensure!(!query.is_empty(), "联系人名称为空");
        if let Some(contact) = self.get(query) {
            return Ok(contact);
        }
        let aliases: Vec<_> = self
            .contacts
            .values()
            .filter(|contact| contact.alias.eq_ignore_ascii_case(query))
            .take(10)
            .collect();
        if let Some(contact) = one_match(&aliases)? {
            return Ok(contact);
        }
        self.resolve_chat(query)?
            .context(crate::cli::NotFound("未找到联系人"))
    }

    pub fn group_members(&self, room: &str) -> Result<Vec<Contact>> {
        ensure!(room.ends_with("@chatroom"), "指定会话不是群聊");
        Ok(self
            .members
            .get(room)
            .into_iter()
            .flatten()
            .map(|name| {
                let mut c = self
                    .get(name)
                    .cloned()
                    .unwrap_or_else(|| Contact::unnamed(name.clone()));
                c.group_display_name =
                    Some(self.card(room, name).unwrap_or(&c.display_name).to_owned());
                c
            })
            .collect())
    }
}

fn one_match<'a>(candidates: &[&'a Contact]) -> Result<Option<&'a Contact>> {
    match candidates {
        [] => Ok(None),
        [contact] => Ok(Some(contact)),
        _ => bail!(
            "匹配多个会话，请指定 username：{}",
            candidates
                .iter()
                .map(|contact| format!("{} ({})", contact.display_name, contact.username))
                .collect::<Vec<_>>()
                .join("、")
        ),
    }
}

#[derive(Serialize)]
pub struct ContactDetail<'a> {
    #[serde(flatten)]
    pub contact: &'a Contact,
    pub signature: Option<String>,
    pub description: Option<String>,
    pub big_head_url: Option<String>,
    pub small_head_url: Option<String>,
}

fn nonempty_text(bytes: &[u8]) -> Option<String> {
    let value = std::str::from_utf8(bytes).ok()?.trim();
    (!value.is_empty() && !value.contains('\0')).then(|| value.to_owned())
}

pub fn detail<'a>(
    db: &Connection,
    book: &'a ContactBook,
    query: &str,
) -> Result<ContactDetail<'a>> {
    let contact = book
        .resolve_detail(query)
        .map_err(crate::cli::invalid_argument)?;
    let mut result = ContactDetail {
        contact,
        signature: None,
        description: None,
        big_head_url: None,
        small_head_url: None,
    };
    for table in ["contact", "stranger"] {
        if !has_table(db, table)? {
            continue;
        }
        let mut statement = db.prepare("SELECT lower(name) FROM pragma_table_info(?1)")?;
        let columns = statement
            .query_map([table], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let column = |name: &'static str| {
            if columns.iter().any(|column| column == name) {
                name
            } else {
                "NULL"
            }
        };
        let sql = format!(
            "SELECT {}, {}, {}, {} FROM {table} WHERE username=?1 ORDER BY rowid LIMIT 1",
            column("description"),
            column("big_head_url"),
            column("small_head_url"),
            column("extra_buffer")
        );
        let fields = db
            .query_row(&sql, [&contact.username], |row| {
                let text = |index| -> rusqlite::Result<Option<String>> {
                    Ok(match row.get_ref(index)? {
                        ValueRef::Text(value) => nonempty_text(value),
                        _ => None,
                    })
                };
                // WeFlow 的联系人解析将额外信息中的顶层字段 4 用于个性签名。
                let signature = match row.get_ref(3)? {
                    ValueRef::Blob(value) => top_level_bytes(value, 4)
                        .into_iter()
                        .flatten()
                        .find_map(nonempty_text),
                    _ => None,
                };
                Ok((text(0)?, text(1)?, text(2)?, signature))
            })
            .optional()?;
        if let Some((description, big_head_url, small_head_url, signature)) = fields {
            result.description = description;
            result.big_head_url = big_head_url;
            result.small_head_url = small_head_url;
            result.signature = signature;
            break;
        }
    }
    Ok(result)
}

#[derive(Serialize)]
pub struct Announcement {
    username: String,
    display_name: String,
    announcement: String,
    editor_username: String,
    editor_name: String,
    publish_time: i64,
}

pub fn announcements(
    db: &Connection,
    book: &ContactBook,
    chat: Option<&str>,
    limit: usize,
) -> Result<Vec<Announcement>> {
    let username = chat
        .map(|query| -> Result<&str> {
            let id = book.resolve_chat(query)?.map_or(query, |c| &c.username);
            ensure!(id.ends_with("@chatroom"), "指定会话不是群聊");
            Ok(id)
        })
        .transpose()?;
    let mut stmt = db.prepare("SELECT username_, coalesce(announcement_,''), coalesce(announcement_editor_,''), coalesce(announcement_publish_time_,0)
        FROM chat_room_info_detail WHERE (?1 IS NULL AND trim(announcement_) != '') OR username_=?1
        ORDER BY announcement_publish_time_ DESC, username_ LIMIT ?2").context("读取群公告表失败")?;
    let rows = stmt.query_map(
        params![
            username,
            if username.is_some() {
                1
            } else {
                i64::try_from(limit).unwrap_or(i64::MAX)
            }
        ],
        |r| {
            let username: String = r.get(0)?;
            let editor_username: String = r.get(2)?;
            Ok(Announcement {
                display_name: book.name(&username).to_owned(),
                editor_name: book.name(&editor_username).to_owned(),
                username,
                editor_username,
                announcement: r.get(1)?,
                publish_time: r.get(3)?,
            })
        },
    )?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_only_use_top_level_length_delimited_field_30() {
        let mut bytes = vec![0x08, 0x81, 1, 0x11]; // varint、fixed64
        bytes.extend([0; 8]);
        bytes.extend([0x1d, 0, 0, 0, 0, 0x23, 0xf2, 1, 1, b'9', 0x24]); // fixed32、group
        bytes.extend([0x2a, 4, 0xf2, 1, 1, b'9']); // 其他 length-delimited 字段
        bytes.extend([0xf2, 1, 6]);
        bytes.extend(b"1,5,12");
        bytes.extend([0xf2, 1, 1, b'1']);
        assert_eq!(label_ids(&bytes), Some(vec![1, 5, 12]));
        for invalid in [&[0xf2, 1, 9][..], &[0xff; 10], &[0x23], &[0x0f], &[0x24]] {
            assert_eq!(label_ids(invalid), None);
        }
    }

    #[test]
    fn kind_precedence_and_chat_resolution() -> Result<()> {
        for (id, ty, expected) in [
            ("gh_x@chatroom", 1, "group"),
            ("gh_x", 1, "official"),
            ("filehelper", 1, "system"),
            ("wxid_x", 0, "person"),
            ("old_id", 1, "person"),
            ("service", 0, "other"),
        ] {
            assert_eq!(kind(id, ty), expected);
        }
        let mut book = ContactBook::default();
        for i in 0..12 {
            let mut c = Contact::unnamed(format!("wxid_{i:02}"));
            c.nick_name = "同名".into();
            c.alias = format!("Alice{i:02}");
            c.remark = "wxid_00".into();
            book.contacts.insert(c.username.clone(), c);
        }
        assert_eq!(book.resolve_chat("wxid_00")?.unwrap().username, "wxid_00");
        assert_eq!(book.resolve_chat("ICE04")?.unwrap().username, "wxid_04");
        let error = book.resolve_chat("同名").err().unwrap().to_string();
        assert_eq!(error.matches('(').count(), 10);
        assert!(!error.contains("wxid_10"));
        Ok(())
    }

    #[test]
    fn detail_prefers_username_and_exact_alias_and_reads_profile_fields() -> Result<()> {
        let db = Connection::open_in_memory()?;
        db.execute_batch(
            "CREATE TABLE contact(username, local_type, remark, nick_name, alias,
                remark_quan_pin, remark_pin_yin_initial, pin_yin_initial, quan_pin,
                description, big_head_url, small_head_url, extra_buffer);
             INSERT INTO contact VALUES
                ('wxid_friend',1,'好友备注','小李','Alice',NULL,NULL,NULL,NULL,
                 '备注描述','https://example.invalid/large',NULL,x'2206e4bda0e5a5bd'),
                ('wxid_other',1,'Alice','Alice','Another',NULL,NULL,NULL,NULL,
                 NULL,NULL,NULL,NULL),
                ('Alice',1,NULL,'用户名优先','Else',NULL,NULL,NULL,NULL,
                 NULL,NULL,NULL,NULL);",
        )?;
        let book = ContactBook::load(&db)?;
        assert_eq!(detail(&db, &book, "Alice")?.contact.username, "Alice");
        let profile = detail(&db, &book, "  ALICE  ")?;
        assert_eq!(profile.contact.username, "wxid_friend");
        assert_eq!(profile.contact.kind, "person");
        assert_eq!(profile.signature.as_deref(), Some("你好"));
        assert_eq!(profile.description.as_deref(), Some("备注描述"));
        assert_eq!(
            profile.big_head_url.as_deref(),
            Some("https://example.invalid/large")
        );
        assert!(profile.small_head_url.is_none());
        Ok(())
    }

    #[test]
    fn detail_keeps_older_schemas_and_reports_ambiguity() -> Result<()> {
        let db = Connection::open_in_memory()?;
        db.execute_batch(
            "CREATE TABLE contact(username, local_type, remark, nick_name, alias,
                remark_quan_pin, remark_pin_yin_initial, pin_yin_initial, quan_pin);
             INSERT INTO contact VALUES
                ('wxid_1',1,NULL,'同名','Shared',NULL,NULL,NULL,NULL),
                ('wxid_2',1,NULL,'同名','shared',NULL,NULL,NULL,NULL),
                ('wxid_3',1,NULL,'可搜索',NULL,'FindMe',NULL,NULL,NULL);",
        )?;
        let book = ContactBook::load(&db)?;
        let profile = detail(&db, &book, "find")?;
        assert_eq!(profile.contact.username, "wxid_3");
        assert!(profile.description.is_none());
        assert!(profile.signature.is_none());
        assert!(profile.big_head_url.is_none());
        assert!(profile.small_head_url.is_none());
        for query in ["Shared", "同名"] {
            let error = detail(&db, &book, query).err().unwrap().to_string();
            assert!(error.contains("wxid_1"));
            assert!(error.contains("wxid_2"));
        }
        assert!(detail(&db, &book, "未知").is_err());
        Ok(())
    }
}
