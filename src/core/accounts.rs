use super::paths::suffixed;
use anyhow::{ensure, Context, Result};
use clap::ValueEnum;
use serde::Serialize;
use std::fs::{self, File, Metadata};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

pub const HEADER: &[u8; 16] = b"SQLite format 3\0";

pub struct Account {
    pub wxid: String,
    pub storage: PathBuf,
}

pub fn discover(root: &Path) -> Result<Vec<Account>> {
    let mut accounts = Vec::new();
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let storage = entry.path().join("db_storage");
        if entry.file_type()?.is_dir() && storage.symlink_metadata().is_ok_and(|m| m.is_dir()) {
            accounts.push(Account {
                wxid: entry
                    .file_name()
                    .into_string()
                    .ok()
                    .context("账号目录名不是 UTF-8")?,
                storage,
            });
        }
    }
    accounts.sort_by(|a, b| a.wxid.cmp(&b.wxid));
    Ok(accounts)
}

#[derive(Clone, Copy, ValueEnum, Default)]
pub enum Scope {
    #[default]
    All,
    Chat,
    Emoji,
    Favorite,
    /// 公众号推送分片和联系人库
    Articles,
    /// 媒体映射库：message_resource / media_N / hardlink / message_fts
    Media,
}

impl Scope {
    pub fn includes(self, rel: &str) -> bool {
        match self {
            Self::All => true,
            Self::Emoji => rel == "emoticon/emoticon.db",
            Self::Favorite => rel == "favorite/favorite.db",
            Self::Articles => rel == "contact/contact.db" || is_article_shard(rel),
            Self::Chat => {
                matches!(rel, "contact/contact.db" | "session/session.db")
                    || rel
                        .strip_prefix("message/message_")
                        .and_then(|s| s.strip_suffix(".db"))
                        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
            }
            Self::Media => {
                matches!(
                    rel,
                    "message/message_resource.db"
                        | "hardlink/hardlink.db"
                        | "message/message_fts.db"
                ) || rel
                    .strip_prefix("message/media_")
                    .and_then(|s| s.strip_suffix(".db"))
                    .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
            }
        }
    }
}

pub fn is_article_shard(rel: &str) -> bool {
    rel.strip_prefix("message/biz_message_")
        .and_then(|name| name.strip_suffix(".db"))
        .is_some_and(|number| !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()))
}

#[derive(Serialize)]
pub struct Db {
    pub rel_path: String,
    pub abs_path: PathBuf,
    pub category: &'static str,
    pub size_bytes: u64,
    pub mtime_secs: u64,
    pub wal_size_bytes: Option<u64>,
    pub wal_mtime_secs: Option<u64>,
    pub is_plaintext: bool,
    pub salt_hex: Option<String>,
}

pub fn wal_metadata(path: &Path) -> Result<Option<Metadata>> {
    match fs::symlink_metadata(suffixed(path, "-wal")) {
        Ok(m) => {
            ensure!(m.is_file(), "WAL 路径不是普通文件");
            Ok(Some(m))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn mtime_secs(m: &Metadata) -> Result<u64> {
    Ok(m.modified()?.duration_since(UNIX_EPOCH)?.as_secs())
}

impl Account {
    pub fn scan(&self) -> Result<Vec<Db>> {
        let mut dirs = vec![self.storage.clone()];
        let mut databases = Vec::new();
        while let Some(dir) = dirs.pop() {
            for entry in fs::read_dir(dir)? {
                let entry = entry?;
                let ty = entry.file_type()?;
                let path = entry.path();
                if ty.is_dir() {
                    dirs.push(path);
                    continue;
                }
                if !ty.is_file() || path.extension().and_then(|s| s.to_str()) != Some("db") {
                    continue;
                }
                let meta = entry.metadata()?;
                if meta.len() < 4096 {
                    continue;
                }
                let rel_path = path
                    .strip_prefix(&self.storage)?
                    .iter()
                    .map(|s| s.to_str().context("数据库路径不是 UTF-8"))
                    .collect::<Result<Vec<_>>>()?
                    .join("/");
                let category = match rel_path.split_once('/').map(|(dir, _)| dir) {
                    Some("contact") => "contact",
                    Some("session") => "session",
                    Some("message") => "message",
                    Some("emoticon") => "emoticon",
                    Some("favorite") => "favorite",
                    _ => "other",
                };
                let mut header = [0; 16];
                File::open(&path)?.read_exact(&mut header)?;
                let wal = wal_metadata(&path)?;
                let is_plaintext = &header == HEADER;
                databases.push(Db {
                    rel_path,
                    abs_path: path,
                    category,
                    size_bytes: meta.len(),
                    mtime_secs: mtime_secs(&meta)?,
                    wal_size_bytes: wal.as_ref().map(Metadata::len),
                    wal_mtime_secs: wal.as_ref().map(mtime_secs).transpose()?,
                    is_plaintext,
                    salt_hex: (!is_plaintext).then(|| hex::encode(header)),
                });
            }
        }
        databases.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
        Ok(databases)
    }
}

pub fn select<'a>(dbs: &'a [Db], scope: Scope, rel: Option<&str>) -> Result<Vec<&'a Db>> {
    if let Some(rel) = rel {
        let db = dbs
            .iter()
            .find(|db| db.rel_path == rel)
            .context("指定数据库不在账号清单中")?;
        return Ok(vec![db]);
    }
    Ok(dbs
        .iter()
        .filter(|db| scope.includes(&db.rel_path))
        .collect())
}
