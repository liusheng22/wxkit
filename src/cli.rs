use crate::{
    core::{
        accounts::{self, Account, Db, Scope},
        cache,
        keystore::{inspect_db_key_status, merge_verified_keys, Status, Store},
        paths::{data_root, home, outside_source},
        sqlcipher::KeyMode,
    },
    platform,
};
use anyhow::{bail, ensure, Result};
use clap::{Args, Parser, Subcommand};
use rusqlite::{Connection, OpenFlags};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    fs::File,
    io::{self, BufRead, BufReader, IsTerminal, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

#[derive(Parser)]
#[command(version, about = "微信多账号数据库离线工具")]
pub struct Cli {
    /// 微信程序路径（离线命令无需启动程序）
    #[arg(long, visible_alias = "wechat-app", global = true, default_value_os_t = platform::default_bin())]
    wechat_bin: PathBuf,
    /// xwechat_files 目录
    #[arg(long, global = true)]
    wechat_data_dir: Option<PathBuf>,
    /// 账号目录名
    #[arg(long, global = true)]
    wxid: Option<String>,
    /// 多账号时要求显式指定 --wxid
    #[arg(long, global = true)]
    no_interactive: bool,
    /// 输出 JSON
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// 列出账号与分类统计
    Accounts,
    /// 校验或导入已有密钥
    #[command(subcommand)]
    Keys(Keys),
    /// 查看库清单、表结构或导出快照
    #[command(subcommand)]
    Db(Database),
}

#[derive(Args)]
struct Filter {
    #[arg(long, value_enum, default_value = "all")]
    scope: Scope,
    /// 显式选择 db_storage 内的相对路径，优先于 scope
    #[arg(long)]
    db: Option<String>,
}

#[derive(Subcommand)]
enum Keys {
    /// 离线校验首页 HMAC
    Status(Filter),
    /// 增量抓取或从已有 TSV 文件导入密钥
    Sync {
        #[command(flatten)]
        filter: Filter,
        /// 可选离线输入文件，每行包含相对路径、模式和十六进制密钥（制表符分隔）；不传时自动抓取
        #[arg(long)]
        from: Option<PathBuf>,
        /// 重新抓取/导入已有有效密钥的库
        #[arg(long)]
        force: bool,
        /// 抓取或导入超时时间（秒）
        #[arg(long, default_value_t = 180)]
        timeout: u64,
    },
}

#[derive(Subcommand)]
enum Database {
    /// 列出文件大小、WAL 与密钥状态
    List(Filter),
    /// 只读查看表名和字段定义
    Schema {
        #[arg(long)]
        db: String,
    },
    /// 导出包含已提交 WAL 的明文快照
    Decrypt {
        #[arg(long)]
        db: String,
        #[arg(long)]
        out: PathBuf,
    },
}

impl Cli {
    pub fn run(&self) -> Result<()> {
        let root = data_root(self.wechat_data_dir.as_deref())?;
        let mut accounts = accounts::discover(&root)?;
        if let Some(wxid) = &self.wxid {
            accounts.retain(|a| &a.wxid == wxid);
            ensure!(!accounts.is_empty(), "指定账号不存在");
        }
        if matches!(self.command, Command::Accounts) {
            let mut rows = Vec::new();
            for account in accounts {
                let dbs = account.scan()?;
                let mut counts: BTreeMap<_, usize> =
                    ["contact", "session", "message", "emoticon", "other"]
                        .into_iter()
                        .map(|c| (c, 0))
                        .collect();
                for db in &dbs {
                    *counts.get_mut(db.category).unwrap() += 1;
                }
                rows.push(json!({"wxid":account.wxid, "total":dbs.len(), "categories":counts}));
            }
            return self.print(&rows, &["wxid", "total", "categories"]);
        }
        ensure!(!accounts.is_empty(), "未找到包含 db_storage 的账号");
        let index = if accounts.len() == 1 {
            0
        } else {
            ensure!(
                !self.no_interactive
                    && !self.json
                    && io::stdin().is_terminal()
                    && io::stderr().is_terminal(),
                "有多个账号，请使用 --wxid 指定账号"
            );
            dialoguer::Select::new()
                .with_prompt("选择账号")
                .items(&accounts.iter().map(|a| &a.wxid).collect::<Vec<_>>())
                .default(0)
                .interact()?
        };
        let account = &accounts[index];
        let dbs = account.scan()?;
        let (data, cache_dir) = platform::storage(&home()?);
        let store = Store::load(&data, &account.wxid)?;
        match &self.command {
            Command::Accounts => unreachable!(),
            Command::Keys(Keys::Status(filter)) | Command::Db(Database::List(filter)) => {
                let list = matches!(self.command, Command::Db(_));
                let mut rows = Vec::new();
                for db in accounts::select(&dbs, filter.scope, filter.db.as_deref())? {
                    let status = inspect_db_key_status(db, &store)?;
                    let mut row = if list {
                        serde_json::to_value(db)?
                    } else {
                        json!({"rel_path":db.rel_path})
                    };
                    row["status"] = json!(status);
                    rows.push(row);
                }
                if list {
                    self.print(
                        &rows,
                        &[
                            "rel_path",
                            "category",
                            "size_bytes",
                            "mtime_secs",
                            "wal_size_bytes",
                            "wal_mtime_secs",
                            "status",
                        ],
                    )
                } else {
                    self.print(&rows, &["rel_path", "status"])
                }
            }
            Command::Keys(Keys::Sync {
                filter,
                from,
                force,
                timeout,
            }) => {
                let targets = accounts::select(&dbs, filter.scope, filter.db.as_deref())?;
                let mut pending = BTreeMap::new();
                for db in &targets {
                    match inspect_db_key_status(db, &store)? {
                        Status::Plaintext => continue,
                        Status::Valid if !force => continue,
                        _ => pending.insert(db.rel_path.as_str(), *db),
                    };
                }
                let mut captured = 0usize;
                let mut timed_out = false;
                let mut log_file: Option<PathBuf> = None;
                if !pending.is_empty() {
                    if let Some(input) = from.as_ref() {
                        let before = pending.len();
                        import_keys(
                            &root,
                            &data,
                            account,
                            &mut pending,
                            input,
                            Duration::from_secs(*timeout),
                        )?;
                        captured = before - pending.len();
                    } else {
                        let pending_dbs: Vec<&Db> = pending.values().copied().collect();
                        let log_path = data
                            .join("accounts")
                            .join(&account.wxid)
                            .join("key-sync.log");
                        let summary = platform::capture_keys(
                            &root,
                            &data,
                            &cache_dir,
                            &pending_dbs,
                            &platform::CaptureOptions {
                                wechat_bin: &self.wechat_bin,
                                wxid: &account.wxid,
                                no_interactive: self.no_interactive,
                                timeout: Duration::from_secs(*timeout),
                                log_file: &log_path,
                            },
                        )?;
                        captured = summary.captured;
                        timed_out = summary.timed_out;
                        log_file = Some(summary.log_file);
                        let refreshed = Store::load(&data, &account.wxid)?;
                        pending.retain(|_, db| {
                            !matches!(
                                inspect_db_key_status(db, &refreshed),
                                Ok(Status::Valid | Status::Plaintext)
                            )
                        });
                    }
                }
                self.print(
                    &[json!({
                        "wxid": account.wxid,
                        "selected": targets.len(),
                        "captured": captured,
                        "pending": pending.len(),
                        "timed_out": timed_out,
                        "log_file": log_file,
                    })],
                    &[
                        "wxid",
                        "selected",
                        "captured",
                        "pending",
                        "timed_out",
                        "log_file",
                    ],
                )?;
                ensure!(
                    pending.is_empty(),
                    "部分目标缺少可验证的密钥，已验证记录已保存"
                );
                Ok(())
            }
            Command::Db(Database::Schema { db } | Database::Decrypt { db, .. }) => {
                let db = accounts::select(&dbs, Scope::All, Some(db))?[0];
                if let Command::Db(Database::Decrypt { out, .. }) = &self.command {
                    outside_source(&root, out)?;
                }
                let snap = cache::snapshot(
                    &root,
                    &cache_dir,
                    &account.wxid,
                    db,
                    store.keys.get(&db.rel_path),
                )?;
                if let Command::Db(Database::Decrypt { out, .. }) = &self.command {
                    cache::export(&root, &snap, out)?;
                    self.print(
                        &[json!({"rel_path":db.rel_path, "out":out})],
                        &["rel_path", "out"],
                    )
                } else {
                    self.print(&schema(&snap.path)?, &["table", "columns"])
                }
            }
        }
    }

    fn print(&self, rows: &[Value], columns: &[&str]) -> Result<()> {
        let mut output = io::stdout().lock();
        if self.json {
            serde_json::to_writer(&mut output, rows)?;
            writeln!(output)?;
        } else {
            writeln!(output, "{}", columns.join("\t"))?;
            for row in rows {
                let cells: Vec<_> = columns
                    .iter()
                    .map(|&column| match &row[column] {
                        Value::Null => "-".to_owned(),
                        Value::String(s) => s
                            .replace('\\', "\\\\")
                            .replace('\t', "\\t")
                            .replace('\n', "\\n")
                            .replace('\r', "\\r"),
                        value => value.to_string(),
                    })
                    .collect();
                writeln!(output, "{}", cells.join("\t"))?;
            }
        }
        Ok(())
    }
}

fn import_keys(
    source: &Path,
    base: &Path,
    account: &Account,
    pending: &mut BTreeMap<&str, &Db>,
    input: &Path,
    timeout: Duration,
) -> Result<()> {
    ensure!(input.is_file(), "--from 需要一个普通文件");
    let start = Instant::now();
    for (index, line) in BufReader::new(File::open(input)?).lines().enumerate() {
        ensure!(start.elapsed() < timeout, "导入超时，已验证记录已保存");
        let line = line?;
        let mut parts = line.split('\t');
        let rel = parts.next().unwrap();
        let Some(db) = pending.get(rel) else {
            continue;
        };
        let number = index + 1;
        let mode = match parts.next() {
            Some("raw") => KeyMode::Raw,
            Some("passphrase") => KeyMode::Passphrase,
            _ => bail!("第 {number} 行的密钥模式无效"),
        };
        let mut key = [0; 32];
        ensure!(
            hex::decode_to_slice(parts.next().unwrap_or_default(), &mut key).is_ok()
                && parts.next().is_none(),
            "第 {number} 行的密钥格式无效"
        );
        if merge_verified_keys(source, base, &account.wxid, db, &key, mode)? {
            pending.remove(rel);
            if pending.is_empty() {
                break;
            }
        }
    }
    Ok(())
}

fn schema(path: &Path) -> Result<Vec<Value>> {
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    db.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA query_only=ON;")?;
    let mut tables =
        db.prepare("SELECT name FROM main.sqlite_schema WHERE type='table' ORDER BY name")?;
    let mut rows = Vec::new();
    for table in tables.query_map([], |r| r.get::<_, String>(0))? {
        let name = table?;
        let pragma = format!("PRAGMA main.table_info('{}')", name.replace('\'', "''"));
        let mut info = db.prepare(&pragma)?;
        let columns = info
            .query_map([], |r| {
                Ok(json!({
                    "cid": r.get::<_, i64>(0)?, "name": r.get::<_, String>(1)?,
                    "type": r.get::<_, String>(2)?, "notnull": r.get::<_, i64>(3)?,
                    "dflt_value": r.get::<_, Option<String>>(4)?, "pk": r.get::<_, i64>(5)?,
                }))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.push(json!({"table":name, "columns":columns}));
    }
    Ok(rows)
}
