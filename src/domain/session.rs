use super::{
    contact::{kind, ContactBook},
    decode_wcdb_text, has_table,
};
use anyhow::Result;
use rusqlite::{params, Connection};
use serde::Serialize;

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
    let (title, join) = if has_table(db, "SessionNoContactInfoTable")? {
        (
            "t.session_title",
            "LEFT JOIN SessionNoContactInfoTable t ON t.username=s.username",
        )
    } else {
        ("NULL", "")
    };
    let mut stmt = db.prepare(&format!(
        "SELECT s.username, {title}, s.summary, coalesce(s.unread_count,0),
        coalesce(s.is_hidden,0), coalesce(s.last_timestamp,0), coalesce(s.sort_timestamp,0)
        FROM SessionTable s {join} WHERE (?1 OR s.is_hidden=0)
        ORDER BY s.sort_timestamp DESC, s.last_timestamp DESC, s.username LIMIT ?2 OFFSET ?3"
    ))?;
    let rows = stmt.query_map(
        params![
            hidden,
            limit.min(200),
            i64::try_from(offset).unwrap_or(i64::MAX)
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
