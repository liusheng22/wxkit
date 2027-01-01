pub mod article_archive;
mod article_fetch;
mod article_page;
pub mod article_saved;
pub mod article_workflow;
mod article_xml;
pub mod articles;
pub mod clean;
pub mod clean_plan;
pub mod contact;
mod content_id;
pub mod emoji;
pub mod extras;
pub mod favorite;
pub mod image_dat;
pub mod message;
pub mod message_attachment;
pub mod relations;
pub mod report;
pub mod resource;
pub mod session;
pub mod sns;
pub mod spread;
mod state;
pub mod stats;
pub mod storage;
pub mod storage_snapshot;
pub mod voice;
pub mod watch;
pub mod wxgf;

use crate::core::{accounts::Db, cache, keystore::Store, paths::outside_source};
use anyhow::{Context, Result};
use rusqlite::{types::ValueRef, Connection, OpenFlags};
use std::{fs, io::Read, path::Path};

pub struct Databases<'a> {
    pub root: &'a Path,
    pub cache: &'a Path,
    pub wxid: &'a str,
    pub dbs: &'a [Db],
    pub store: &'a Store,
}

impl Databases<'_> {
    pub fn read<T>(&self, rel: &str, query: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        let snap = self.snapshot(rel)?;
        query(&open_readonly(&snap.path)?)
    }

    fn snapshot(&self, rel: &str) -> Result<cache::Snapshot> {
        let db = self
            .dbs
            .iter()
            .find(|db| db.rel_path == rel)
            .with_context(|| format!("未找到 {rel}"))?;
        cache::snapshot(
            self.root,
            self.cache,
            self.wxid,
            db,
            self.store.keys.get(rel),
        )
    }
}

pub fn open_readonly(path: &Path) -> Result<Connection> {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    conn.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA query_only=ON;")?;
    Ok(conn)
}

pub(crate) fn has_table(db: &Connection, name: &str) -> rusqlite::Result<bool> {
    db.query_row("SELECT EXISTS(SELECT 1 FROM main.sqlite_schema WHERE type='table' AND name=? COLLATE NOCASE)", [name], |r| r.get(0))
}

pub fn write_export(
    root: &Path,
    out: &Path,
    write: impl FnOnce(&mut fs::File) -> Result<()>,
) -> Result<()> {
    write_export_with_policy(root, out, false, write)
}

fn write_export_with_policy(
    root: &Path,
    out: &Path,
    no_overwrite: bool,
    write: impl FnOnce(&mut fs::File) -> Result<()>,
) -> Result<()> {
    let path = outside_source(root, out)?;
    let dir = path.parent().context("导出路径缺少父目录")?;
    fs::create_dir_all(dir)?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    write(tmp.as_file_mut())?;
    if no_overwrite {
        tmp.persist_noclobber(path)?;
    } else {
        tmp.persist(path)?;
    }
    Ok(())
}

const TEXT_LIMIT: usize = 4 * 1024 * 1024;
const ZSTD_MAGIC: &[u8] = &[0x28, 0xb5, 0x2f, 0xfd];

// 在初始化解码器前限制帧声明的历史窗口。单段帧使用内容长度作为窗口。
fn bounded_window(frame: &[u8]) -> Option<bool> {
    let (&descriptor, rest) = frame.strip_prefix(ZSTD_MAGIC)?.split_first()?;
    if descriptor & 0x20 == 0 {
        let window = *rest.first()?;
        let base = 1u64 << (10 + (window >> 3));
        return Some(base + base / 8 * u64::from(window & 7) <= TEXT_LIMIT as u64);
    }
    let start = [0, 1, 2, 4][usize::from(descriptor & 3)];
    let width = [1, 2, 4, 8][usize::from(descriptor >> 6)];
    let mut size = [0; 8];
    size[..width].copy_from_slice(rest.get(start..start + width)?);
    Some(u64::from_le_bytes(size) <= (TEXT_LIMIT - if width == 2 { 256 } else { 0 }) as u64)
}

pub fn decode_wcdb_text(value: ValueRef<'_>, compression_type: Option<i64>) -> String {
    decode_checked(value, compression_type).0
}

fn decode_checked(value: ValueRef<'_>, compression_type: Option<i64>) -> (String, bool) {
    fn text(bytes: &[u8]) -> (String, bool) {
        let value = String::from_utf8_lossy(bytes);
        let failed = matches!(value, std::borrow::Cow::Owned(_));
        (value.into_owned(), failed)
    }
    let bytes = match value {
        ValueRef::Text(b) | ValueRef::Blob(b) => b,
        ValueRef::Null => return (String::new(), false),
        _ => return (String::new(), true),
    };
    if compression_type != Some(4) && !bytes.starts_with(ZSTD_MAGIC) {
        return text(bytes);
    }
    if bounded_window(bytes) != Some(true) {
        return (String::new(), true);
    }
    let Ok(decoder) = ruzstd::decoding::StreamingDecoder::new(bytes) else {
        return (String::new(), true);
    };
    let mut output = Vec::new();
    if decoder
        .take(TEXT_LIMIT as u64 + 1)
        .read_to_end(&mut output)
        .is_err()
        || output.len() > TEXT_LIMIT
    {
        return (String::new(), true);
    }
    text(&output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn export_destination_created_while_writing_is_preserved() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("source");
        fs::create_dir(&root)?;
        let out = dir.path().join("file");
        let result = write_export_with_policy(&root, &out, true, |_| {
            fs::write(&out, "keep")?;
            Ok(())
        });
        assert!(result.is_err());
        assert_eq!(fs::read_to_string(out)?, "keep");
        Ok(())
    }

    #[test]
    fn wcdb_text_handles_lossy_input_truncation_and_expansion() {
        let frame = [0x28, 0xb5, 0x2f, 0xfd, 0x20, 3, 25, 0, 0, b'a', b'b', b'c'];
        for ct in [None, Some(4)] {
            assert_eq!(decode_wcdb_text(ValueRef::Blob(&frame), ct), "abc");
        }
        assert_eq!(decode_wcdb_text(ValueRef::Text(&[b'x', 0xff]), None), "x�");
        assert_eq!(decode_wcdb_text(ValueRef::Null, None), "");
        assert_eq!(decode_wcdb_text(ValueRef::Blob(&frame[..8]), Some(4)), "");
        assert_eq!(decode_wcdb_text(ValueRef::Blob(&[0; 9]), Some(4)), "");

        // 未声明总长度的帧，用 33 个 RLE 块产生超过 4 MiB 的解码输出。
        let mut large = vec![0x28, 0xb5, 0x2f, 0xfd, 0, 0x38];
        for i in 0..33 {
            let header = ((128 * 1024u32) << 3) | 2 | u32::from(i == 32);
            large.extend_from_slice(&header.to_le_bytes()[..3]);
            large.push(b'a');
        }
        assert!(decode_wcdb_text(ValueRef::Blob(&large), None).is_empty());
        assert_eq!(
            bounded_window(&[0x28, 0xb5, 0x2f, 0xfd, 0, 0xff]),
            Some(false)
        );
    }
}
