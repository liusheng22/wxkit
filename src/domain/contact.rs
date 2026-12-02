use super::has_table;
use anyhow::{bail, ensure, Result};
use rusqlite::Connection;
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
    #[serde(skip)]
    pinyin: String,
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
            pinyin: String::new(),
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
}

impl ContactBook {
    pub fn load(db: &Connection) -> Result<Self> {
        let mut book = Self::default();
        for table in ["contact", "stranger"] {
            if table == "stranger" && !has_table(db, table)? {
                continue;
            }
            let mut stmt = db.prepare(&format!(
                "SELECT username, local_type, remark, nick_name, alias,
                remark_quan_pin, remark_pin_yin_initial, pin_yin_initial, quan_pin FROM {table}
                WHERE username IS NOT NULL AND username != '' ORDER BY rowid"
            ))?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                let field = |i| -> rusqlite::Result<String> {
                    Ok(row.get::<_, Option<String>>(i)?.unwrap_or_default())
                };
                let username = field(0)?;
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
                    pinyin: [field(5)?, field(6)?, field(7)?, field(8)?].join("\n"),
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

    pub fn usernames(&self) -> impl Iterator<Item = &String> {
        self.contacts.keys()
    }

    pub fn list(&self, kind_filter: &str, limit: usize, offset: usize) -> Vec<&Contact> {
        self.contacts
            .values()
            .filter(|c| kind_filter == "all" || c.kind == kind_filter)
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
