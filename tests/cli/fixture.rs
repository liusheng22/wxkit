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
        format!("{:x}", md5::compute(text.as_bytes()))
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
}
