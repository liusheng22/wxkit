use anyhow::Result;
use rusqlite::Connection;
use std::{
    fs,
    path::{Path, PathBuf},
    time::{Duration, UNIX_EPOCH},
};
use tempfile::TempDir;

pub const USER: &str = "wxid_a";
pub const USER_NAME: &str = "张三";
pub const GROUP: &str = "100@chatroom";
pub const GROUP_NAME: &str = "群A";
pub const OFFICIAL: &str = "gh_demo";
/// 账号目录名（wxkit 以目录名作 wxid）
pub const ACCOUNT: &str = "demo";

pub struct Fixture {
    pub tmp: TempDir,
    pub root: PathBuf,
    pub user: PathBuf,
    pub bin: PathBuf,
}

impl Fixture {
    pub fn new() -> Result<Self> {
        let tmp = tempfile::tempdir()?;
        let bin = tmp.path().join("not-wechat");
        fs::write(&bin, b"")?;
        Ok(Self {
            root: tmp.path().join("xwechat_files"),
            user: tmp.path().join("home"),
            bin,
            tmp,
        })
    }

    pub fn account(&self) -> PathBuf {
        self.root.join("demo")
    }

    pub fn md5hex(&self, text: &str) -> String {
        format!("{:032x}", md5::compute(text.as_bytes()))
    }

    pub fn file(&self, rel: &str, size: usize) -> Result<PathBuf> {
        let path = self.account().join(rel);
        fs::create_dir_all(path.parent().expect("rel 缺少父目录"))?;
        fs::write(&path, vec![b'x'; size])?;
        Ok(path)
    }

    /// 让文件成为"老文件"（默认新建文件是 recent-24h，不会进清理候选）。
    pub fn age(&self, path: &Path, days_ago: i64) -> Result<()> {
        let modified = UNIX_EPOCH
            + Duration::from_secs(
                (std::time::SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_secs() as i64)
                    .unwrap_or(0)
                    - days_ago * 86_400)
                    .max(0) as u64,
            );
        let file = fs::OpenOptions::new().write(true).open(path)?;
        file.set_times(std::fs::FileTimes::new().set_modified(modified))?;
        Ok(())
    }

    pub fn contact_db(&self) -> Result<()> {
        let dir = self.account().join("db_storage/contact");
        fs::create_dir_all(&dir)?;
        let conn = Connection::open(dir.join("contact.db"))?;
        conn.execute_batch(&format!(
            "CREATE TABLE contact(username TEXT NOT NULL, local_type INTEGER, remark TEXT,
            nick_name TEXT, alias TEXT, remark_quan_pin TEXT, remark_pin_yin_initial TEXT,
            pin_yin_initial TEXT, quan_pin TEXT);
            INSERT INTO contact VALUES('{USER}',1,'{USER_NAME}','nick','','','','','');
            INSERT INTO contact VALUES('{GROUP}',2,'','{GROUP_NAME}','','','','','');
            INSERT INTO contact VALUES('{OFFICIAL}',3,'公众号','','','','','','');"
        ))?;
        Ok(())
    }

    /// 明文消息分片（无需密钥即可被 wxkit 读取），用于 dbstat 归因测试。
    pub fn message_db(&self, username: &str, filler_rows: usize) -> Result<String> {
        let md5 = self.md5hex(username);
        let dir = self.account().join("db_storage/message");
        fs::create_dir_all(&dir)?;
        let conn = Connection::open(dir.join("message_0.db"))?;
        conn.execute_batch(&format!(
            "CREATE TABLE \"Msg_{md5}\"(local_id INTEGER PRIMARY KEY, message_content TEXT);"
        ))?;
        let filler = "f".repeat(2048);
        for index in 0..filler_rows {
            conn.execute(
                &format!("INSERT INTO \"Msg_{md5}\"(message_content) VALUES(?1)"),
                [format!("{index}:{filler}")],
            )?;
        }
        Ok(md5)
    }

    #[cfg(unix)]
    pub fn hardlink(&self, from: &Path, to: &Path) -> Result<()> {
        fs::create_dir_all(to.parent().expect("缺少父目录"))?;
        fs::hard_link(from, to)?;
        Ok(())
    }

    #[cfg(not(unix))]
    pub fn hardlink(&self, from: &Path, to: &Path) -> Result<()> {
        fs::create_dir_all(to.parent().expect("缺少父目录"))?;
        fs::copy(from, to)?;
        Ok(())
    }

    // ---- 合成 message_resource.db（明文，无需密钥） ----

    pub fn resource_db(&self, entries: &[ResourceEntry]) -> Result<()> {
        let dir = self.account().join("db_storage/message");
        fs::create_dir_all(&dir)?;
        let conn = Connection::open(dir.join("message_resource.db"))?;
        conn.execute_batch(
            "CREATE TABLE ChatName2Id(user_name TEXT, update_time INTEGER);
            CREATE TABLE MessageResourceInfo(message_id INTEGER PRIMARY KEY, chat_id INTEGER,
                sender_id INTEGER, message_local_type INTEGER, message_create_time INTEGER,
                message_local_id INTEGER, message_svr_id INTEGER, message_origin_source INTEGER,
                packed_info BLOB);
            CREATE TABLE MessageResourceDetail(resource_id INTEGER PRIMARY KEY, message_id INTEGER,
                type INTEGER, size INTEGER, create_time INTEGER, access_time INTEGER,
                status INTEGER, data_index TEXT, packed_info BLOB);",
        )?;
        // ChatName2Id 每个会话一行；rowid 从 1 起，Info.chat_id 引用它。
        let mut chats: Vec<&str> = Vec::new();
        for entry in entries {
            if !chats.contains(&entry.chat) {
                chats.push(entry.chat);
            }
        }
        for chat in &chats {
            conn.execute(
                "INSERT INTO ChatName2Id(user_name, update_time) VALUES(?1, 0)",
                [chat],
            )?;
        }
        let chat_id = |chat: &str| chats.iter().position(|c| *c == chat).unwrap_or(0) as i64 + 1;
        for (index, entry) in entries.iter().enumerate() {
            conn.execute(
                "INSERT INTO MessageResourceInfo(message_id, chat_id, sender_id,
                    message_local_type, message_create_time, message_local_id,
                    message_svr_id, message_origin_source, packed_info)
                 VALUES(?1,?2,0,0,?3,?4,0,0,?5)",
                rusqlite::params![
                    entry.message_id,
                    chat_id(entry.chat),
                    entry.create_time,
                    entry.message_id,
                    entry.md5.as_deref().map(info_packed),
                ],
            )?;
            conn.execute(
                "INSERT INTO MessageResourceDetail(resource_id, message_id, type, size,
                    create_time, access_time, status, data_index, packed_info)
                 VALUES(?1,?2,?3,?4,?5,0,?6,'0',?7)",
                rusqlite::params![
                    (index + 1) as i64,
                    entry.message_id,
                    entry.dtype,
                    entry.size,
                    entry.create_time,
                    entry.status,
                    entry.file_name.as_deref().map(detail_packed),
                ],
            )?;
        }
        Ok(())
    }
}

pub struct ResourceEntry {
    pub message_id: i64,
    pub chat: &'static str,
    pub md5: Option<String>,
    pub dtype: i64,
    pub size: i64,
    pub create_time: i64,
    pub status: i64,
    pub file_name: Option<String>,
}

fn pb_varint(mut value: u64) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        if value == 0 {
            out.push(byte);
            break;
        }
        out.push(byte | 0x80);
    }
    out
}

fn pb_bytes(tag: u64, data: &[u8]) -> Vec<u8> {
    let mut out = pb_varint((tag << 3) | 2);
    out.extend(pb_varint(data.len() as u64));
    out.extend_from_slice(data);
    out
}

/// MessageResourceInfo.packed_info = {2:{1:"<md5hex>"}}。
pub fn info_packed(md5: &str) -> Vec<u8> {
    pb_bytes(2, &pb_bytes(1, md5.as_bytes()))
}

/// MessageResourceDetail.packed_info = {1:{1:"文件名"}}。
pub fn detail_packed(name: &str) -> Vec<u8> {
    pb_bytes(1, &pb_bytes(1, name.as_bytes()))
}
