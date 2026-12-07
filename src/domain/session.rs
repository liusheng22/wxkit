use super::{
    contact::{kind, ContactBook},
    decode_wcdb_text, has_table, message, Databases,
};
use anyhow::Result;
use clap::ValueEnum;
use rusqlite::{params, Connection};
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::BTreeMap;

#[derive(Serialize)]
pub struct Session {
    username: String,
    display_name: String,
    kind: &'static str,
    is_group: bool,
    unread_count: i64,
    is_hidden: bool,
    notification: Notification,
    summary: String,
    last_timestamp: i64,
    sort_timestamp: i64,
}

#[derive(Clone, Copy, Serialize, ValueEnum, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum NotificationLayout {
    Macos,
    Windows,
    WindowsZeroMuted,
    WindowsOneMuted,
    Unknown,
}

#[derive(Clone, Copy, Serialize, ValueEnum, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Notification {
    Unmuted,
    Muted,
    Unknown,
    Aggregate,
}

#[derive(Clone, Copy, Default, ValueEnum)]
pub enum UnreadScope {
    #[default]
    All,
    Unmuted,
    Muted,
    Unknown,
    Aggregate,
}

impl UnreadScope {
    fn matches(self, state: Notification) -> bool {
        match self {
            Self::All => true,
            Self::Unmuted => state == Notification::Unmuted,
            Self::Muted => state == Notification::Muted,
            Self::Unknown => state == Notification::Unknown,
            Self::Aggregate => state == Notification::Aggregate,
        }
    }
}

fn notification(book: &ContactBook, username: &str, layout: NotificationLayout) -> Notification {
    if matches!(
        username,
        "@placeholder_foldgroup" | "brandsessionholder" | "brandservicesessionholder"
    ) {
        return Notification::Aggregate;
    }
    let Some(contact) = book.get(username) else {
        return Notification::Unknown;
    };
    let muted = match (layout, contact.kind, contact.chat_room_notify) {
        (NotificationLayout::Macos | NotificationLayout::WindowsZeroMuted, "group", Some(0))
        | (NotificationLayout::WindowsOneMuted, "group", Some(1)) => Some(true),
        (NotificationLayout::Macos | NotificationLayout::WindowsZeroMuted, "group", Some(1))
        | (NotificationLayout::WindowsOneMuted, "group", Some(0)) => Some(false),
        (_, "person", _) if layout != NotificationLayout::Unknown => contact
            .flag
            .filter(|flag| *flag > 0)
            .map(|flag| flag & 0x200 != 0),
        _ => None,
    };
    match muted {
        Some(true) => Notification::Muted,
        Some(false) => Notification::Unmuted,
        None => Notification::Unknown,
    }
}

fn display_name<'a>(
    username: &'a str,
    contact: Option<&'a str>,
    title: Option<&'a str>,
) -> &'a str {
    contact
        .filter(|name| *name != username)
        .or(title.filter(|s| !s.trim().is_empty()))
        .unwrap_or(username)
}

pub fn list(
    db: &Connection,
    book: &ContactBook,
    hidden: bool,
    limit: usize,
    offset: usize,
    layout: NotificationLayout,
) -> Result<Vec<Session>> {
    select(db, book, hidden, limit.min(200), offset, None, layout)
}

#[derive(Clone, Copy)]
pub enum Feed {
    Unread(UnreadScope),
    Since(i64),
}

#[allow(clippy::too_many_arguments)]
fn select(
    db: &Connection,
    book: &ContactBook,
    hidden: bool,
    limit: usize,
    offset: usize,
    feed: Option<Feed>,
    layout: NotificationLayout,
) -> Result<Vec<Session>> {
    let (title, join) = if has_table(db, "SessionNoContactInfoTable")? {
        (
            "t.session_title",
            "LEFT JOIN SessionNoContactInfoTable t ON t.username=s.username",
        )
    } else {
        ("NULL", "")
    };
    let (filter, order, since) = match feed {
        Some(Feed::Since(ts)) => ("", "s.last_timestamp DESC", Some(ts)),
        Some(Feed::Unread(_)) => (
            "AND s.unread_count > 0",
            "s.sort_timestamp DESC, s.last_timestamp DESC",
            None,
        ),
        None => ("", "s.sort_timestamp DESC, s.last_timestamp DESC", None),
    };
    let mut stmt = db.prepare(&format!(
        "SELECT s.username, {title}, s.summary, coalesce(s.unread_count,0),
        coalesce(s.is_hidden,0), coalesce(s.last_timestamp,0), coalesce(s.sort_timestamp,0)
        FROM SessionTable s {join} WHERE (?1 OR coalesce(s.is_hidden,0)=0) {filter}
        AND (?4 IS NULL OR s.last_timestamp>=?4)
        ORDER BY {order}, s.username LIMIT ?2 OFFSET ?3"
    ))?;
    let rows = stmt.query_map(
        params![
            hidden,
            i64::try_from(limit).unwrap_or(i64::MAX),
            i64::try_from(offset).unwrap_or(i64::MAX),
            since
        ],
        |row| {
            let username: String = row.get(0)?;
            let contact = book.get(&username);
            let kind = contact.map_or_else(|| kind(&username, 0), |c| c.kind);
            let title: Option<String> = row.get(1)?;
            let display_name = display_name(
                &username,
                contact.map(|c| c.display_name.as_str()),
                title.as_deref(),
            )
            .to_owned();
            let notification = notification(book, &username, layout);
            Ok(Session {
                username,
                display_name,
                kind,
                is_group: kind == "group",
                notification,
                summary: decode_wcdb_text(row.get_ref(2)?, None),
                unread_count: row.get(3)?,
                is_hidden: row.get(4)?,
                last_timestamp: row.get(5)?,
                sort_timestamp: row.get(6)?,
            })
        },
    )?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

fn unread_message_ids(db: &Connection, username: &str, limit: usize) -> Result<Option<Vec<i64>>> {
    let mut statement = db.prepare(
        "SELECT l.server_id FROM SessionUnreadListTable_1 l JOIN Name2Id n
            ON n.rowid=l.username_id WHERE n.user_name=?1 AND l.server_id>0
         ORDER BY l.create_time DESC, l.server_id DESC LIMIT ?2",
    )?;
    let ids: Vec<i64> = statement
        .query_map(params![username, limit], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok((!ids.is_empty()).then_some(ids))
}

#[derive(Default, Serialize)]
struct UnreadTotal {
    chats: usize,
    messages: u64,
}

#[derive(Default, Serialize)]
struct NotificationTotals {
    unmuted: UnreadTotal,
    muted: UnreadTotal,
    unknown: UnreadTotal,
    aggregate: UnreadTotal,
}

impl NotificationTotals {
    fn add(&mut self, session: &Session) {
        let totals = match session.notification {
            Notification::Unmuted => &mut self.unmuted,
            Notification::Muted => &mut self.muted,
            Notification::Unknown => &mut self.unknown,
            Notification::Aggregate => &mut self.aggregate,
        };
        totals.chats += 1;
        totals.messages = totals
            .messages
            .saturating_add(session.unread_count.max(0) as u64);
    }
}

#[allow(clippy::too_many_arguments)]
pub fn feed(
    dbs: &Databases<'_>,
    book: &ContactBook,
    mode: Feed,
    hidden: bool,
    limit: usize,
    per_chat: usize,
    raw: bool,
    layout: NotificationLayout,
) -> Result<Value> {
    let (sessions, exact_ids, totals, breakdown) = dbs.read("session/session.db", |db| {
        let mut sessions = select(
            db,
            book,
            hidden,
            if matches!(mode, Feed::Unread(_)) {
                usize::MAX
            } else {
                limit.min(100)
            },
            0,
            Some(mode),
            layout,
        )?;
        let mut totals = UnreadTotal::default();
        let mut breakdown = NotificationTotals::default();
        let mut exact_ids = BTreeMap::new();
        if let Feed::Unread(scope) = mode {
            for session in &sessions {
                breakdown.add(session);
                if scope.matches(session.notification) {
                    totals.chats += 1;
                    totals.messages = totals.messages.saturating_add(session.unread_count as u64);
                }
            }
            sessions.retain(|session| scope.matches(session.notification));
            sessions.truncate(limit.min(100));
            if per_chat > 0
                && has_table(db, "SessionUnreadListTable_1")?
                && has_table(db, "Name2Id")?
            {
                for session in &sessions {
                    if let Some(ids) = unread_message_ids(db, &session.username, per_chat.min(20))?
                    {
                        exact_ids.insert(session.username.clone(), ids);
                    }
                }
            }
        }
        Ok((sessions, exact_ids, totals, breakdown))
    })?;
    let since = match mode {
        Feed::Since(ts) => Some(ts),
        Feed::Unread(_) => None,
    };
    let queries: Vec<_> = sessions
        .iter()
        .map(|s| message::Query {
            chat: Some(&s.username),
            server_ids: exact_ids.get(&s.username).map(Vec::as_slice),
            since,
            until: None,
            keyword: None,
            offset: 0,
            raw,
            desc: false,
            limit: match mode {
                Feed::Unread(_) => per_chat
                    .min(20)
                    .min(usize::try_from(s.unread_count.max(1)).unwrap_or(usize::MAX)),
                Feed::Since(_) => per_chat.min(100),
            },
        })
        .collect();
    let (batches, skipped) = message::query_many(dbs, book, &queries)?;
    let mut chats = Vec::new();
    let mut total_messages = 0;
    for (s, messages) in sessions.into_iter().zip(batches) {
        total_messages += messages.len();
        let mut chat = json!({"username":s.username, "display_name":s.display_name, "kind":s.kind,
            "is_group":s.is_group,"unread_count":s.unread_count,"last_timestamp":s.last_timestamp,
            "notification":s.notification});
        match mode {
            Feed::Unread(_) => {
                chat["summary"] = json!(s.summary);
                chat["messages_basis"] = json!(if per_chat == 0 {
                    "not_requested"
                } else if exact_ids.contains_key(&s.username) {
                    "unread_list"
                } else {
                    "recent_preview"
                });
                if let Some(ids) = exact_ids.get(&s.username) {
                    chat["unread_ids_requested"] = json!(ids.len());
                }
            }
            Feed::Since(_) => chat["message_count"] = json!(messages.len()),
        }
        chat["messages"] = serde_json::to_value(messages)?;
        chats.push(chat);
    }
    Ok(match mode {
        Feed::Unread(_) => {
            json!({"chats":chats,"total_unread_chats":totals.chats,"total_unread_messages":totals.messages,
                "notification_layout":layout,"unread_by_notification":breakdown,"skipped_shards":skipped,
                "count_basis":"local_session_database"})
        }
        Feed::Since(ts) => {
            json!({"since":ts,"chats":chats,"total_chats":chats.len(),"total_messages":total_messages,"skipped_shards":skipped})
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_fall_back_to_session_title_then_username() {
        assert_eq!(display_name("wxid_a", Some("备注"), Some("标题")), "备注");
        assert_eq!(display_name("wxid_a", Some("wxid_a"), Some("标题")), "标题");
        assert_eq!(display_name("wxid_a", None, Some("  ")), "wxid_a");
    }
}
