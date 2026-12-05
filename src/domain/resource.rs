use super::Databases;
use anyhow::Result;
use std::collections::HashMap;

/// 媒体资源索引：把磁盘文件名（图片/视频 md5、聊天文件名）映射到会话。
/// 数据来自 `message/message_resource.db`（密钥缺失时 available=false，全部走无归因路径）。
pub struct ResourceIndex {
    available: bool,
    /// 资源 md5(hex32) → 会话列表（按 username 排序；>1 表示内容被多会话共享）。
    md5_chats: HashMap<[u8; 16], Vec<String>>,
    /// 聊天文件名 → 会话列表。
    file_chats: HashMap<String, Vec<String>>,
}

impl ResourceIndex {
    pub fn available(&self) -> bool {
        self.available
    }

    pub fn chats_by_md5(&self, hex: &str) -> Option<&[String]> {
        let key = md5_from_hex(hex)?;
        self.md5_chats.get(&key).map(|v| v.as_slice())
    }

    pub fn chats_by_file(&self, name: &str) -> Option<&[String]> {
        self.file_chats.get(name).map(|v| v.as_slice())
    }
}

impl Default for ResourceIndex {
    fn default() -> Self {
        Self {
            available: false,
            md5_chats: HashMap::new(),
            file_chats: HashMap::new(),
        }
    }
}

fn md5_from_hex(hex: &str) -> Option<[u8; 16]> {
    if hex.len() != 32 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut out = [0u8; 16];
    hex::decode_to_slice(hex, &mut out).ok()?;
    Some(out)
}

// ---- 最小 protobuf 读取（packed_info 字段） ----

#[allow(dead_code)]
enum Pb<'a> {
    Var(u64),
    Bytes(&'a [u8]),
}

fn pb_fields(buf: &[u8]) -> Option<Vec<(u64, Pb<'_>)>> {
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < buf.len() {
        let (key, next) = pb_varint(buf, i)?;
        i = next;
        match key & 7 {
            0 => {
                let (v, next) = pb_varint(buf, i)?;
                i = next;
                out.push((key >> 3, Pb::Var(v)));
            }
            2 => {
                let (len, next) = pb_varint(buf, i)?;
                i = next;
                let end = i.checked_add(len as usize)?;
                let bytes = buf.get(i..end)?;
                i = end;
                out.push((key >> 3, Pb::Bytes(bytes)));
            }
            1 => {
                let bytes = buf.get(i..i.checked_add(8)?)?;
                i += 8;
                out.push((key >> 3, Pb::Bytes(bytes)));
            }
            5 => {
                let bytes = buf.get(i..i.checked_add(4)?)?;
                i += 4;
                out.push((key >> 3, Pb::Bytes(bytes)));
            }
            _ => return None,
        }
    }
    Some(out)
}

fn pb_varint(buf: &[u8], mut i: usize) -> Option<(u64, usize)> {
    let mut value = 0u64;
    let mut shift = 0u32;
    loop {
        let byte = *buf.get(i)?;
        i += 1;
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Some((value, i));
        }
        shift += 7;
        if shift > 63 {
            return None;
        }
    }
}

/// MessageResourceInfo.packed_info = {2:{1:"<md5hex>"}}。
fn md5_from_info_packed(packed: &[u8]) -> Option<String> {
    for (field, value) in pb_fields(packed)? {
        if field == 2 {
            let bytes = match value {
                Pb::Bytes(bytes) => bytes,
                _ => continue,
            };
            for (inner, value) in pb_fields(bytes)? {
                if inner == 1 {
                    match value {
                        Pb::Bytes(hex) => {
                            let text = std::str::from_utf8(hex).ok()?;
                            return md5_from_hex(text).map(|_| text.to_string());
                        }
                        _ => continue,
                    }
                }
            }
        }
    }
    None
}

/// MessageResourceDetail.packed_info = {1:{1:"文件名", 2:"显示名"}}。
fn name_from_detail_packed(packed: &[u8]) -> Option<String> {
    for (field, value) in pb_fields(packed)? {
        if field == 1 {
            let bytes = match value {
                Pb::Bytes(bytes) => bytes,
                _ => continue,
            };
            for (inner, value) in pb_fields(bytes)? {
                if inner == 1 {
                    match value {
                        Pb::Bytes(name) => {
                            let text = std::str::from_utf8(name).ok()?;
                            if !text.is_empty() && !text.contains('/') && !text.contains('\\') {
                                return Some(text.to_string());
                            }
                            return None;
                        }
                        _ => continue,
                    }
                }
            }
        }
    }
    None
}

/// 构建资源索引。任一步失败都降级为 unavailable（不影响其它统计）。
pub fn build(sources: &Databases<'_>) -> ResourceIndex {
    let mut index = ResourceIndex::default();
    let outcome = (|| -> Result<()> {
        let has_tables = sources.read("message/message_resource.db", |conn| {
            let mut names = conn.prepare("SELECT name FROM sqlite_schema WHERE type='table'")?;
            let mut rows = names.query([])?;
            let mut found = (false, false, false);
            while let Some(row) = rows.next()? {
                let name: String = row.get(0)?;
                match name.as_str() {
                    "MessageResourceInfo" => found.0 = true,
                    "MessageResourceDetail" => found.1 = true,
                    "ChatName2Id" => found.2 = true,
                    _ => {}
                }
            }
            Ok(found)
        })?;
        if !matches!(has_tables, (true, true, true)) {
            return Ok(());
        }
        // chat_id(rowid) → username。
        let mut chat_ids: HashMap<i64, String> = HashMap::new();
        sources.read("message/message_resource.db", |conn| {
            let mut stmt =
                conn.prepare("SELECT rowid, user_name FROM ChatName2Id WHERE user_name != ''")?;
            let rows = stmt.query_map([], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })?;
            for row in rows {
                let (id, name) = row?;
                chat_ids.insert(id, name);
            }
            Ok(())
        })?;

        // md5 → 会话集合：全量扫描 Info（99 万行）。
        let mut md5_chats: HashMap<[u8; 16], Vec<String>> = HashMap::new();
        sources.read("message/message_resource.db", |conn| {
            let mut stmt = conn.prepare(
                "SELECT chat_id, packed_info FROM MessageResourceInfo WHERE length(packed_info)>0",
            )?;
            let rows = stmt.query_map([], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, Vec<u8>>(1)?))
            })?;
            for row in rows {
                let (chat_id, packed) = row?;
                let Some(md5) = md5_from_info_packed(&packed) else {
                    continue;
                };
                let Some(key) = md5_from_hex(&md5) else {
                    continue;
                };
                let Some(username) = chat_ids.get(&chat_id) else {
                    continue;
                };
                let entry = md5_chats.entry(key).or_default();
                if !entry.contains(username) {
                    entry.push(username.clone());
                }
            }
            Ok(())
        })?;
        for list in md5_chats.values_mut() {
            list.sort();
        }

        // 文件名 → 会话：Detail 带文件名的行（约 5 万）join Info。
        let mut file_rows: Vec<(i64, String)> = Vec::new();
        sources.read("message/message_resource.db", |conn| {
            let mut stmt = conn.prepare(
                "SELECT message_id, packed_info FROM MessageResourceDetail WHERE length(packed_info)>0",
            )?;
            let rows = stmt.query_map([], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, Vec<u8>>(1)?))
            })?;
            for row in rows {
                let (message_id, packed) = row?;
                if let Some(name) = name_from_detail_packed(&packed) {
                    file_rows.push((message_id, name));
                }
            }
            Ok(())
        })?;
        let mut file_chats: HashMap<String, Vec<String>> = HashMap::new();
        sources.read("message/message_resource.db", |conn| {
            let mut stmt =
                conn.prepare("SELECT chat_id FROM MessageResourceInfo WHERE message_id = ?1")?;
            for (message_id, name) in &file_rows {
                let chat_id = stmt
                    .query_row([message_id], |row| row.get::<_, i64>(0))
                    .ok();
                let Some(username) = chat_id.and_then(|id| chat_ids.get(&id)) else {
                    continue;
                };
                let entry = file_chats.entry(name.clone()).or_default();
                if !entry.contains(username) {
                    entry.push(username.clone());
                }
            }
            Ok(())
        })?;
        for list in file_chats.values_mut() {
            list.sort();
        }
        index = ResourceIndex {
            available: true,
            md5_chats,
            file_chats,
        };
        Ok(())
    })();
    if outcome.is_err() {
        return ResourceIndex::default();
    }
    index
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_info_and_detail_packed() {
        // Info: {2:{1:"<md5>"}}
        let md5 = "544a01f70bbed1aa8bdd02ddc0f77e6d";
        let mut info = vec![0x12, 0x22, 0x0a, 0x20];
        info.extend_from_slice(md5.as_bytes());
        assert_eq!(md5_from_info_packed(&info).as_deref(), Some(md5));
        // Detail: {1:{1:"a.pdf",2:"a"}}
        let mut name_inner = vec![0x0a, 5];
        name_inner.extend_from_slice(b"a.pdf");
        name_inner.extend_from_slice(&[0x12, 1, b'a']);
        let mut detail = vec![0x0a, name_inner.len() as u8];
        detail.extend_from_slice(&name_inner);
        assert_eq!(name_from_detail_packed(&detail).as_deref(), Some("a.pdf"));
        assert_eq!(md5_from_hex("zz"), None);
    }
}
