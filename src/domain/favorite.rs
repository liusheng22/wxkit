use super::{
    contact::ContactBook, decode_wcdb_text, message::tag_text, open_readonly, write_export,
    Databases,
};
use anyhow::{Context, Result};
use rusqlite::{params, Connection, Row};
use serde::Serialize;
use std::{
    io::{BufWriter, Write},
    path::Path,
};

const DB: &str = "favorite/favorite.db";

#[derive(Serialize)]
pub struct FavoriteItem {
    local_id: i64,
    fav_type: &'static str,
    type_code: i64,
    update_time: i64,
    from_username: String,
    from_name: String,
    chat_name: String,
    title: String,
    summary: String,
    url: String,
    source_name: String,
    tags: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    raw_xml: Option<String>,
}

fn kind(code: i64, xml: &str, link: &str) -> &'static str {
    match code {
        1 => "text",
        2 => "image",
        3 => "voice",
        4 | 16 => "video",
        6 => "location",
        7 => "playlist",
        8 => "file",
        21 => "video_channel",
        5 if xml.contains("<finderFeed") || xml.contains("<finderfeed") => "video_channel",
        5 if url::Url::parse(link).is_ok_and(|url| url.host_str() == Some("mp.weixin.qq.com")) => {
            "article"
        }
        5 => "link",
        _ => "other",
    }
}

fn tags(s: &str) -> Vec<String> {
    if let Ok(items) = serde_json::from_str::<Vec<String>>(s) {
        return items;
    }
    s.split([',', ';', '，', '\n'])
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_owned)
        .collect()
}

impl FavoriteItem {
    fn from_row(row: &Row<'_>, book: &ContactBook, raw: bool) -> rusqlite::Result<Self> {
        let xml = decode_wcdb_text(row.get_ref(3)?, None);
        let url = tag_text(&xml, "url").unwrap_or_default();
        let type_code = row.get(1)?;
        let from_username = decode_wcdb_text(row.get_ref(4)?, None);
        let room = decode_wcdb_text(row.get_ref(5)?, None);
        let title = ["pagetitle", "title", "datatitle"]
            .iter()
            .find_map(|tag| tag_text(&xml, tag))
            .unwrap_or_default();
        let summary = tag_text(&xml, "desc").unwrap_or_else(|| {
            if xml.trim_start().starts_with('<') {
                title.clone()
            } else {
                xml.clone()
            }
        });
        Ok(Self {
            local_id: row.get(0)?,
            type_code,
            update_time: row.get(2)?,
            fav_type: kind(type_code, &xml, &url),
            from_name: book
                .get(&from_username)
                .map(|c| &c.display_name)
                .filter(|n| *n != &from_username)
                .cloned()
                .or_else(|| tag_text(&xml, "fromnickname"))
                .unwrap_or_else(|| from_username.clone()),
            from_username,
            chat_name: book.name(&room).to_owned(),
            title,
            summary,
            url,
            source_name: tag_text(&xml, "sourcename").unwrap_or_default(),
            tags: tags(&decode_wcdb_text(row.get_ref(6)?, None)),
            raw_xml: raw.then_some(xml),
        })
    }

    fn matches(&self, lower: &str) -> bool {
        [
            &self.title,
            &self.summary,
            &self.url,
            &self.source_name,
            &self.from_username,
            &self.from_name,
            &self.chat_name,
        ]
        .into_iter()
        .chain(&self.tags)
        .any(|s| s.to_lowercase().contains(lower))
    }
}

fn select_sql(db: &Connection) -> Result<String> {
    let columns = db
        .prepare("PRAGMA table_info('fav_db_item')")?
        .query_map([], |r| r.get(1))?
        .collect::<rusqlite::Result<Vec<String>>>()?;
    let column = |choices: &[&'static str]| {
        choices
            .iter()
            .copied()
            .find(|name| columns.iter().any(|c| c.eq_ignore_ascii_case(name)))
    };
    let required = |choices: &[&'static str]| {
        column(choices).with_context(|| format!("fav_db_item 缺少字段 {}", choices.join(" / ")))
    };
    let id = required(&["local_id", "localId"])?;
    let ty = required(&["type"])?;
    let ts = required(&["update_time", "createTime"])?;
    let content = required(&["content", "xmlBuf"])?;
    let sender = required(&["fromusr"])?;
    let room = required(&["realchatname"])?;
    let tags = column(&["tag_names", "tagNames"]).unwrap_or("NULL");
    Ok(format!(
        "SELECT {id}, {ty}, {ts}, {content}, {sender}, {room}, {tags} FROM fav_db_item
        WHERE {ts} BETWEEN ?1 AND ?2 ORDER BY {ts} DESC, {id} DESC"
    ))
}

pub struct Query<'a> {
    pub kind: &'a str,
    pub keyword: Option<String>,
    pub since: Option<i64>,
    pub until: Option<i64>,
    pub limit: usize,
    pub offset: usize,
    pub raw: bool,
}

pub fn visit(
    dbs: &Databases<'_>,
    book: &ContactBook,
    q: &Query<'_>,
    mut accept: impl FnMut(FavoriteItem) -> Result<()>,
) -> Result<usize> {
    let snap = dbs.snapshot(DB).context("无法打开收藏库；若缺少有效密钥，请运行 wxkit keys sync --scope favorite 并在微信中打开一次“收藏”页面")?;
    let db = open_readonly(&snap.path)?;
    let mut stmt = db.prepare(&select_sql(&db)?)?;
    let mut rows = stmt.query(params![
        q.since.unwrap_or(i64::MIN),
        q.until.unwrap_or(i64::MAX)
    ])?;
    let mut offset = q.offset;
    let mut count = 0;
    while count < q.limit {
        let Some(row) = rows.next()? else {
            break;
        };
        let item = FavoriteItem::from_row(row, book, q.raw)?;
        if q.kind != "all" && q.kind != item.fav_type
            || q.keyword.as_ref().is_some_and(|k| !item.matches(k))
        {
            continue;
        }
        if offset > 0 {
            offset -= 1;
            continue;
        }
        accept(item)?;
        count += 1;
    }
    Ok(count)
}

pub fn export(
    dbs: &Databases<'_>,
    book: &ContactBook,
    q: &Query<'_>,
    format: &str,
    out: &Path,
) -> Result<usize> {
    let mut count = 0;
    write_export(dbs.root, out, |file| {
        let mut w = BufWriter::new(file);
        if format == "md" {
            writeln!(w, "# 微信收藏\n")?;
        }
        count = visit(dbs, book, q, |item| {
            if format == "jsonl" {
                serde_json::to_writer(&mut w, &item)?;
                writeln!(w)?;
            } else {
                let title = if item.title.is_empty() {
                    item.fav_type
                } else {
                    &item.title
                };
                writeln!(
                    w,
                    "## {title}\n\n{} · {}\n",
                    item.update_time, item.from_name
                )?;
                for field in [&item.summary, &item.url, &item.source_name, &item.chat_name] {
                    if !field.is_empty() {
                        writeln!(w, "{field}\n")?;
                    }
                }
                if !item.tags.is_empty() {
                    writeln!(w, "标签：{}\n", item.tags.join("、"))?;
                }
                if let Some(xml) = item.raw_xml {
                    for line in xml.lines() {
                        writeln!(w, "    {line}")?;
                    }
                    writeln!(w)?;
                }
            }
            Ok(())
        })?;
        w.flush()?;
        Ok(())
    })?;
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn favorite_type_codes_and_web_content() {
        for (code, expected) in [
            (1, "text"),
            (2, "image"),
            (3, "voice"),
            (4, "video"),
            (16, "video"),
            (5, "link"),
            (6, "location"),
            (7, "playlist"),
            (8, "file"),
            (21, "video_channel"),
            (99, "other"),
        ] {
            assert_eq!(kind(code, "", ""), expected);
        }
        assert_eq!(kind(5, "", "https://mp.weixin.qq.com/s/a"), "article");
        assert_eq!(kind(5, "", "https://mp.weixin.qq.com.example.org"), "link");
        assert_eq!(kind(5, "<finderFeed/>", ""), "video_channel");
        assert_eq!(tags(r#"["稍后","收据"]"#), ["稍后", "收据"]);
    }
}
