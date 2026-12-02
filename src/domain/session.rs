use super::{
    contact::{kind, ContactBook},
    decode_wcdb_text, has_table, message, Databases,
};
use anyhow::Result;
use rusqlite::{params, Connection};
use serde::Serialize;
use serde_json::{json, Value};

#[derive(Serialize)]
pub struct Session {
    username: String,
    display_name: String,
    kind: &'static str,
    is_group: bool,
    unread_count: i64,
    is_hidden: bool,
    summary: String,
    last_timestamp: i64,
    sort_timestamp: i64,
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
) -> Result<Vec<Session>> {
    select(db, book, hidden, limit.min(200), offset, None)
}

#[derive(Clone, Copy)]
pub enum Feed {
    Unread,
    Since(i64),
}

fn select(
    db: &Connection,
    book: &ContactBook,
    hidden: bool,
    limit: usize,
    offset: usize,
    feed: Option<Feed>,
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
        Some(Feed::Unread) => (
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
            limit,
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
            Ok(Session {
                username,
                display_name,
                kind,
                is_group: kind == "group",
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

pub fn feed(
    dbs: &Databases<'_>,
    book: &ContactBook,
    mode: Feed,
    hidden: bool,
    limit: usize,
    per_chat: usize,
    raw: bool,
) -> Result<Value> {
    let (sessions, totals) = dbs.read("session/session.db", |db| {
        let totals: (u64, u64) = if matches!(mode, Feed::Unread) {
            db.query_row(
                "SELECT count(*), coalesce(sum(unread_count),0) FROM SessionTable
                WHERE unread_count>0 AND (?1 OR coalesce(is_hidden,0)=0)",
                [hidden],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?
        } else {
            (0, 0)
        };
        Ok((
            select(db, book, hidden, limit.min(100), 0, Some(mode))?,
            totals,
        ))
    })?;
    let since = match mode {
        Feed::Since(ts) => Some(ts),
        Feed::Unread => None,
    };
    let queries: Vec<_> = sessions
        .iter()
        .map(|s| message::Query {
            chat: Some(&s.username),
            since,
            until: None,
            keyword: None,
            offset: 0,
            raw,
            desc: false,
            limit: match mode {
                Feed::Unread => per_chat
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
            "is_group":s.is_group,"unread_count":s.unread_count,"last_timestamp":s.last_timestamp});
        match mode {
            Feed::Unread => chat["summary"] = json!(s.summary),
            Feed::Since(_) => chat["message_count"] = json!(messages.len()),
        }
        chat["messages"] = serde_json::to_value(messages)?;
        chats.push(chat);
    }
    Ok(match mode {
        Feed::Unread => {
            json!({"chats":chats,"total_unread_chats":totals.0,"total_unread_messages":totals.1,"skipped_shards":skipped})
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
