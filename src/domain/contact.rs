use super::has_table;
use anyhow::{bail, ensure, Context, Result};
use rusqlite::{params, types::ValueRef, Connection};
use serde::Serialize;
use std::collections::BTreeMap;

pub const DB: &str = "contact/contact.db";

#[derive(Clone, Serialize)]
pub struct Contact {
    pub username: String,
    pub display_name: String,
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
}

impl Contact {
    fn unnamed(username: String) -> Self {
        let kind = kind(&username, 0);
        Self {
            display_name: username.clone(),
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

fn label_ids(mut input: &[u8]) -> Option<Vec<i64>> {
    let mut ids = Vec::new();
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
                if field == 30 && groups.is_empty() {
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
            }
            3 => groups.push(field),
            4 if groups.pop() == Some(field) => {}
            5 => input = input.get(4..)?,
            _ => return None,
        }
    }
    groups.is_empty().then_some(ids)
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
        if has_table(db, "chat_room")? {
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
        Ok(book)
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
            .filter(|c| [c.remark.as_str(), &c.nick_name, &c.alias].contains(&query))
            .take(10)
            .collect();
        if candidates.is_empty() {
            candidates = self.search(query, 10);
        }
        match candidates.as_slice() {
            [] => Ok(None),
            [c] => Ok(Some(c)),
            _ => bail!(
                "匹配多个会话，请指定 username：{}",
                candidates
                    .iter()
                    .map(|c| format!("{} ({})", c.display_name, c.username))
                    .collect::<Vec<_>>()
                    .join("、")
            ),
        }
    }

    pub fn group_members(&self, room: &str) -> Result<Vec<Contact>> {
        ensure!(room.ends_with("@chatroom"), "指定会话不是群聊");
        Ok(self
            .members
            .get(room)
            .into_iter()
            .flatten()
            .map(|name| {
                self.get(name)
                    .cloned()
                    .unwrap_or_else(|| Contact::unnamed(name.clone()))
            })
            .collect())
    }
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
