use crate::{
    core::{
        accounts::{self, Account, Db, Scope},
        cache,
        keystore::{inspect_db_key_status, merge_verified_keys, Status, Store},
        paths::{data_root, home, outside_source},
        sqlcipher::KeyMode,
    },
    domain::{
        self, clean,
        contact::{self, ContactBook},
        emoji, favorite, message, session, stats, storage, Databases,
    },
    platform,
};
use anyhow::{bail, ensure, Context, Result};
use clap::{Args, Parser, Subcommand};
use serde::Serialize;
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
    /// 查询联系人与群成员
    #[command(subcommand)]
    Contacts(Contacts),
    /// 查看会话与未读数
    #[command(subcommand)]
    Sessions(Sessions),
    /// 查询、搜索和导出聊天记录
    #[command(subcommand)]
    Messages(Messages),
    /// 汇总未读会话及最近消息
    Unread {
        #[arg(long, default_value_t = 20)]
        limit: usize,
        #[arg(long, default_value_t = 5)]
        messages_per_chat: usize,
        #[arg(long)]
        include_hidden: bool,
        #[arg(long)]
        raw: bool,
    },
    /// 按时间查询跨会话的新消息
    NewMessages {
        #[arg(long, allow_hyphen_values = true)]
        since: Option<String>,
        #[arg(long, default_value_t = 24)]
        hours: u64,
        #[arg(long, default_value_t = 30)]
        limit_chats: usize,
        #[arg(long, default_value_t = 20)]
        messages_per_chat: usize,
        #[arg(long)]
        include_hidden: bool,
        #[arg(long)]
        raw: bool,
    },
    /// 统计会话、发送者、消息类型和 UTC 小时分布
    Stats {
        #[arg(long)]
        chat: Option<String>,
        #[arg(long, allow_hyphen_values = true)]
        since: Option<String>,
        #[arg(long, allow_hyphen_values = true)]
        until: Option<String>,
        #[arg(long, default_value_t = 10)]
        top: usize,
    },
    /// 查询、搜索或导出微信收藏夹
    #[command(subcommand)]
    Favorites(Favorites),
    /// 提取表情地址或下载图片
    #[command(subcommand)]
    Emoji(Emoji),
    /// 盘点磁盘占用（只读，不写微信目录）
    #[command(subcommand)]
    Storage(StorageCmd),
    /// 隔离式清理（默认预览；--execute 移入隔离区，可还原）
    #[command(subcommand)]
    Clean(CleanCmd),
}

#[derive(Subcommand)]
enum StorageCmd {
    /// 汇总占用（总量、分类、种类、去重、对账口径）
    Summary {
        /// 仅扫描媒体与文件（不读任何数据库，无需密钥）
        #[arg(long)]
        media_only: bool,
    },
    /// 每会话的媒体与数据库占用排行
    Chats {
        #[arg(long, default_value_t = 50)]
        top: usize,
        /// 仅统计媒体（不读消息库）
        #[arg(long)]
        media_only: bool,
    },
    /// 文件级明细（按组/会话/时间/大小/扩展名过滤）
    Files {
        #[arg(long, value_delimiter = ',', value_enum)]
        kind: Vec<storage::Group>,
        #[arg(long)]
        chat: Option<String>,
        #[arg(long, allow_hyphen_values = true)]
        since: Option<String>,
        #[arg(long, allow_hyphen_values = true)]
        until: Option<String>,
        /// 最小文件大小（如 100M）
        #[arg(long)]
        min_size: Option<String>,
        #[arg(long)]
        max_size: Option<String>,
        #[arg(long, value_delimiter = ',')]
        ext: Vec<String>,
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
    /// 清理建议与预计释放（只读）
    Plan,
}

#[derive(Args)]
struct CleanOptions {
    /// 清理组（thumb,img-hd,img-orig,rec,video,cache,temp,migrate,business）；缺省=建议集
    #[arg(long, value_delimiter = ',', value_enum)]
    kind: Vec<storage::Group>,
    #[arg(long)]
    chat: Option<String>,
    #[arg(long, allow_hyphen_values = true)]
    since: Option<String>,
    #[arg(long, allow_hyphen_values = true)]
    before: Option<String>,
    #[arg(long)]
    min_size: Option<String>,
    #[arg(long)]
    max_size: Option<String>,
    #[arg(long, value_delimiter = ',')]
    ext: Vec<String>,
    /// 包含硬链接共享文件（默认跳过）
    #[arg(long)]
    include_shared: bool,
    /// 允许包含 24 小时内修改的文件（默认保护）
    #[arg(long)]
    allow_recent: bool,
    /// 真正执行（缺省只预览）
    #[arg(long)]
    execute: bool,
    /// 无交互模式的执行确认
    #[arg(long)]
    yes: bool,
    /// 移动时计算 sha256 写入执行日志
    #[arg(long)]
    hash: bool,
    /// 显式指定隔离区（必须与数据目录同卷且在微信目录外）
    #[arg(long)]
    quarantine_dir: Option<PathBuf>,
    /// 人类可读预览的条目数
    #[arg(long, default_value_t = 20)]
    preview: usize,
}

#[derive(Subcommand)]
enum CleanCmd {
    /// 预览清理候选（只读）
    Plan(CleanOptions),
    /// 执行清理：默认预览；--execute 才移动到隔离区
    Run(CleanOptions),
    /// 查看历史批次
    List,
    /// 把隔离区文件移回原位
    Restore {
        #[arg(long)]
        batch: String,
        /// 仅还原匹配该相对路径前缀的条目
        #[arg(long)]
        path: Option<String>,
    },
    /// 对账批次（位置/大小/校验和）
    Verify {
        #[arg(long)]
        batch: String,
        /// 逐文件 sha256 校验（--hash 执行时才有记录）
        #[arg(long)]
        full: bool,
    },
    /// 物理删除过期批次的隔离区内容（--force 才删除）
    Gc {
        /// 保留时长，如 30d / 2w
        #[arg(long, default_value = "30d")]
        older_than: String,
        #[arg(long)]
        force: bool,
    },
    /// 把聊天文件复制归档到微信数据目录之外（不删除）
    ExportFiles {
        #[arg(long)]
        chat: Option<String>,
        #[arg(long, allow_hyphen_values = true)]
        since: Option<String>,
        #[arg(long, allow_hyphen_values = true)]
        until: Option<String>,
        #[arg(long)]
        min_size: Option<String>,
        #[arg(long, value_delimiter = ',')]
        ext: Vec<String>,
        #[arg(long)]
        out: PathBuf,
        #[arg(long, default_value_t = 10_000)]
        limit: usize,
    },
}

#[derive(Subcommand)]
enum Contacts {
    Labels,
    Announcement {
        #[arg(long)]
        chat: Option<String>,
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
    List {
        #[arg(long, default_value="all", value_parser=["all","person","group","official"])]
        kind: String,
        #[arg(long)]
        label: Option<String>,
        #[arg(long, default_value_t = 50)]
        limit: usize,
        #[arg(long, default_value_t = 0)]
        offset: usize,
    },
    Search {
        query: String,
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    Members {
        #[arg(long)]
        chat: String,
    },
}

#[derive(Subcommand)]
enum Sessions {
    List {
        #[arg(long, default_value_t = 20)]
        limit: usize,
        #[arg(long, default_value_t = 0)]
        offset: usize,
        #[arg(long)]
        include_hidden: bool,
    },
}

#[derive(Args)]
struct MessageRange {
    #[arg(long, allow_hyphen_values = true)]
    since: Option<String>,
    #[arg(long, allow_hyphen_values = true)]
    until: Option<String>,
    #[arg(long)]
    raw: bool,
}

#[derive(Args)]
struct FavoriteFilter {
    #[arg(long, default_value="all", value_parser=["all","text","image","voice","video","link","article","file","location","other"])]
    kind: String,
    #[command(flatten)]
    range: MessageRange,
}

#[derive(Subcommand)]
enum Favorites {
    List {
        #[command(flatten)]
        filter: FavoriteFilter,
        #[arg(long, default_value_t = 30)]
        limit: usize,
        #[arg(long, default_value_t = 0)]
        offset: usize,
    },
    Search {
        keyword: String,
        #[arg(long, default_value_t = 30)]
        limit: usize,
        #[arg(long)]
        raw: bool,
    },
    Export {
        #[command(flatten)]
        filter: FavoriteFilter,
        #[arg(long, value_parser=["md","jsonl"])]
        format: String,
        #[arg(long)]
        out: PathBuf,
        #[arg(long)]
        limit: Option<usize>,
    },
}

#[derive(Subcommand)]
enum Messages {
    List {
        #[arg(long)]
        chat: String,
        #[command(flatten)]
        range: MessageRange,
        #[arg(long, default_value_t = 50)]
        limit: usize,
        #[arg(long, default_value_t = 0)]
        offset: usize,
        #[arg(long)]
        desc: bool,
    },
    Search {
        keyword: String,
        #[arg(long)]
        chat: Option<String>,
        #[command(flatten)]
        range: MessageRange,
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
    Export {
        #[arg(long)]
        chat: String,
        #[arg(long, value_parser=["md","jsonl"])]
        format: String,
        #[arg(long)]
        out: PathBuf,
        #[command(flatten)]
        range: MessageRange,
        #[arg(long)]
        limit: Option<usize>,
    },
}

#[derive(Subcommand)]
enum Emoji {
    Urls {
        #[arg(long)]
        out: Option<PathBuf>,
        #[arg(long)]
        print: bool,
    },
    Export(EmojiExport),
}

#[derive(Args)]
struct EmojiExport {
    #[arg(long)]
    urls_file: Option<PathBuf>,
    #[arg(long)]
    out_dir: Option<PathBuf>,
    #[arg(long, default_value_t = 50)]
    group_size: usize,
    #[arg(long)]
    flat: bool,
    #[arg(long, default_value_t = 6)]
    concurrency: usize,
    #[arg(long)]
    skip_existing: bool,
    #[arg(long, default_value_t = 30)]
    http_timeout: u64,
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
        if let Command::Emoji(Emoji::Export(options)) = &self.command {
            if let Some(path) = &options.urls_file {
                let root = match &self.wechat_data_dir {
                    Some(path) => path.clone(),
                    None => {
                        let home = home()?;
                        platform::default_data_root(&home)
                            .unwrap_or_else(|_| home.join("Documents/xwechat_files"))
                    }
                };
                return self.export_emoji(&root, options, emoji::file_urls(path)?);
            }
        }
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
                let mut counts: BTreeMap<_, usize> = [
                    "contact", "session", "message", "emoticon", "favorite", "other",
                ]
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
        let sources = Databases {
            root: &root,
            cache: &cache_dir,
            wxid: &account.wxid,
            dbs: &dbs,
            store: &store,
        };
        match &self.command {
            Command::Accounts => unreachable!(),
            Command::Contacts(cmd) => sources.read(contact::DB, |db| {
                let book = ContactBook::load(db)?;
                let fields = &[
                    "username",
                    "display_name",
                    "remark",
                    "nick_name",
                    "alias",
                    "kind",
                    "is_group",
                    "member_count",
                    "labels",
                ];
                match cmd {
                    Contacts::List {
                        kind,
                        label,
                        limit,
                        offset,
                    } => {
                        self.print_rows(&book.list(kind, label.as_deref(), *limit, *offset), fields)
                    }
                    Contacts::Labels => self.print_rows(
                        &book.labels(),
                        &["label_id", "name", "sort_order", "contact_count"],
                    ),
                    Contacts::Announcement { chat, limit } => {
                        let mut rows = contact::announcements(db, &book, chat.as_deref(), *limit)?;
                        if chat.is_some() {
                            self.print_object(&rows.pop().context("未找到该群的公告记录")?)
                        } else {
                            self.print_rows(
                                &rows,
                                &[
                                    "username",
                                    "display_name",
                                    "announcement",
                                    "editor_username",
                                    "editor_name",
                                    "publish_time",
                                ],
                            )
                        }
                    }
                    Contacts::Search { query, limit } => {
                        self.print_rows(&book.search(query, *limit), fields)
                    }
                    Contacts::Members { chat } => {
                        let room = book.resolve_chat(chat)?.context("未找到群聊")?;
                        self.print_rows(&book.group_members(&room.username)?, fields)
                    }
                }
            }),
            Command::Sessions(Sessions::List {
                limit,
                offset,
                include_hidden,
            }) => {
                let book = contact_book_or_empty(&sources);
                let rows = sources.read("session/session.db", |db| {
                    session::list(db, &book, *include_hidden, *limit, *offset)
                })?;
                self.print_rows(
                    &rows,
                    &[
                        "username",
                        "display_name",
                        "kind",
                        "unread_count",
                        "is_hidden",
                        "summary",
                        "last_timestamp",
                        "sort_timestamp",
                    ],
                )
            }
            Command::Messages(cmd) => self.messages(&sources, cmd),
            Command::Unread {
                limit,
                messages_per_chat,
                include_hidden,
                raw,
            } => self.print_object(&session::feed(
                &sources,
                &contact_book_or_empty(&sources),
                session::Feed::Unread,
                *include_hidden,
                *limit,
                *messages_per_chat,
                *raw,
            )?),
            Command::NewMessages {
                since,
                hours,
                limit_chats,
                messages_per_chat,
                include_hidden,
                raw,
            } => {
                let (since, _) = message::time_range(since.as_deref(), None)?;
                let since = since.unwrap_or_else(|| {
                    let seconds = i128::from(crate::core::paths::now()) - i128::from(*hours) * 3600;
                    i64::try_from(seconds).unwrap_or(i64::MIN)
                });
                self.print_object(&session::feed(
                    &sources,
                    &contact_book_or_empty(&sources),
                    session::Feed::Since(since),
                    *include_hidden,
                    *limit_chats,
                    *messages_per_chat,
                    *raw,
                )?)
            }
            Command::Stats {
                chat,
                since,
                until,
                top,
            } => {
                let (since, until) = message::time_range(since.as_deref(), until.as_deref())?;
                self.print_object(&stats::query(
                    &sources,
                    &contact_book_or_empty(&sources),
                    chat.as_deref(),
                    since,
                    until,
                    *top,
                )?)
            }
            Command::Favorites(cmd) => self.favorites(&sources, cmd),
            Command::Storage(cmd) => self.storage_cmd(account, &sources, cmd),
            Command::Clean(cmd) => self.clean_cmd(&root, account, &sources, &data, cmd),
            Command::Emoji(Emoji::Urls { out, print }) => {
                let urls = sources.read(emoji::DB, emoji::urls)?;
                if let Some(path) = out {
                    domain::write_export(&root, path, |file| {
                        for url in &urls {
                            writeln!(file, "{url}")?;
                        }
                        Ok(())
                    })?;
                }
                if self.json {
                    self.print(
                        &urls
                            .iter()
                            .map(|url| json!({"url":url}))
                            .collect::<Vec<_>>(),
                        &["url"],
                    )
                } else if *print || out.is_none() {
                    let mut w = io::stdout().lock();
                    for url in urls {
                        writeln!(w, "{url}")?;
                    }
                    Ok(())
                } else {
                    self.print(&[json!({"out":out,"count":urls.len()})], &["out", "count"])
                }
            }
            Command::Emoji(Emoji::Export(options)) => {
                self.export_emoji(&root, options, sources.read(emoji::DB, emoji::urls)?)
            }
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

    fn messages(&self, dbs: &Databases<'_>, cmd: &Messages) -> Result<()> {
        let (chat, range, limit, offset, desc, keyword) = match cmd {
            Messages::List {
                chat,
                range,
                limit,
                offset,
                desc,
            } => (Some(chat), range, (*limit).min(500), *offset, *desc, None),
            Messages::Search {
                keyword,
                chat,
                range,
                limit,
            } => (
                chat.as_ref(),
                range,
                (*limit).min(500),
                0,
                true,
                Some(keyword.to_lowercase()),
            ),
            Messages::Export {
                chat,
                range,
                limit,
                out,
                ..
            } => {
                outside_source(dbs.root, out)?;
                (
                    Some(chat),
                    range,
                    limit.unwrap_or(usize::MAX),
                    0,
                    false,
                    None,
                )
            }
        };
        let (since, until) = message::time_range(range.since.as_deref(), range.until.as_deref())?;
        let book = contact_book_or_empty(dbs);
        let username = chat
            .map(|s| -> Result<&str> {
                Ok(book.resolve_chat(s)?.map_or(s.as_str(), |c| &c.username))
            })
            .transpose()?;
        let results = message::query(
            dbs,
            &book,
            &message::Query {
                chat: username,
                since,
                until,
                limit,
                offset,
                desc,
                raw: range.raw,
                keyword,
            },
        )?;
        if let Messages::Export {
            chat, out, format, ..
        } = cmd
        {
            message::export(dbs.root, out, format, chat, &results.messages)?;
            self.print(&[json!({"out":out, "count":results.messages.len(), "skipped_shards":results.skipped_shards})], &["out","count","skipped_shards"])
        } else if self.json {
            let mut output = io::stdout().lock();
            serde_json::to_writer(&mut output, &results)?;
            writeln!(output)?;
            Ok(())
        } else {
            let mut fields = vec![
                "create_time",
                "chat_username",
                "chat_name",
                "sender_username",
                "sender_name",
                "is_self",
                "msg_type",
                "content",
            ];
            if range.raw {
                fields.push("raw");
            }
            self.print_rows(&results.messages, &fields)
        }
    }

    fn favorites(&self, dbs: &Databases<'_>, cmd: &Favorites) -> Result<()> {
        let (filter, keyword, limit, offset, raw) = match cmd {
            Favorites::List {
                filter,
                limit,
                offset,
            } => (Some(filter), None, *limit, *offset, filter.range.raw),
            Favorites::Search {
                keyword,
                limit,
                raw,
            } => (None, Some(keyword.to_lowercase()), *limit, 0, *raw),
            Favorites::Export {
                filter, limit, out, ..
            } => {
                outside_source(dbs.root, out)?;
                (
                    Some(filter),
                    None,
                    limit.unwrap_or(usize::MAX),
                    0,
                    filter.range.raw,
                )
            }
        };
        let (since, until) = message::time_range(
            filter.and_then(|f| f.range.since.as_deref()),
            filter.and_then(|f| f.range.until.as_deref()),
        )?;
        let q = favorite::Query {
            kind: filter.map_or("all", |f| f.kind.as_str()),
            keyword,
            since,
            until,
            limit,
            offset,
            raw,
        };
        let book = contact_book_or_empty(dbs);
        if let Favorites::Export { out, format, .. } = cmd {
            let count = favorite::export(dbs, &book, &q, format, out)?;
            self.print(&[json!({"out":out,"count":count})], &["out", "count"])
        } else {
            let mut rows = Vec::new();
            favorite::visit(dbs, &book, &q, |item| {
                rows.push(serde_json::to_value(item)?);
                Ok(())
            })?;
            let mut fields = vec![
                "local_id",
                "fav_type",
                "type_code",
                "update_time",
                "from_username",
                "from_name",
                "chat_name",
                "title",
                "summary",
                "url",
                "source_name",
                "tags",
            ];
            if raw {
                fields.push("raw_xml");
            }
            self.print(&rows, &fields)
        }
    }

    fn storage_cmd(
        &self,
        account: &Account,
        sources: &Databases<'_>,
        cmd: &StorageCmd,
    ) -> Result<()> {
        let account_dir = account
            .storage
            .parent()
            .context("账号目录无效")?
            .to_path_buf();
        let media_only = matches!(
            cmd,
            StorageCmd::Summary {
                media_only: true,
                ..
            } | StorageCmd::Chats {
                media_only: true,
                ..
            }
        );
        let book = if media_only {
            ContactBook::default()
        } else {
            contact_book_or_empty(sources)
        };
        let resource = self.build_resource_index(media_only, sources);
        match cmd {
            StorageCmd::Summary { .. } => {
                let mut scan =
                    storage::scan(&account_dir, &account.wxid, &book, resource.as_ref())?;
                if !media_only {
                    storage::with_db(&mut scan, sources, &book);
                }
                self.print_object(&storage::summary_value(
                    &scan,
                    crate::core::paths::now(),
                    !media_only,
                ))
            }
            StorageCmd::Chats { top, .. } => {
                let mut scan =
                    storage::scan(&account_dir, &account.wxid, &book, resource.as_ref())?;
                if !media_only {
                    storage::with_db(&mut scan, sources, &book);
                }
                self.print_object(&storage::chats_value(&scan, &scan.db, &book, *top))
            }
            StorageCmd::Files {
                kind,
                chat,
                since,
                until,
                min_size,
                max_size,
                ext,
                limit,
            } => {
                let (since, until) = message::time_range(since.as_deref(), until.as_deref())?;
                let filter = storage::ItemFilter {
                    groups: kind.clone(),
                    chat: resolve_username(&book, chat)?,
                    since,
                    until,
                    min_size: parse_size(min_size.as_deref())?,
                    max_size: match max_size {
                        Some(value) => Some(parse_size(Some(value))?),
                        None => None,
                    },
                    exts: ext.clone(),
                    include_shared: false,
                };
                let items = storage::collect_items(
                    &account_dir,
                    &book,
                    &filter,
                    (*limit).clamp(1, 10_000),
                    resource.as_ref(),
                )?;
                if self.json {
                    self.print_object(&json!({
                        "total_files": items.total_files,
                        "total_bytes": items.total_bytes,
                        "shared_skipped": items.shared_skipped,
                        "shared_skipped_bytes": items.shared_skipped_bytes,
                        "truncated": items.truncated,
                        "limit": limit,
                        "rows": items.rows,
                    }))
                } else {
                    eprintln!(
                        "匹配 {} 个文件 / {:.2} GB（显示最大 {} 条）",
                        items.total_files,
                        items.total_bytes as f64 / 1e9,
                        items.rows.len(),
                    );
                    self.print_rows(&items.rows, &["chat_name", "kind", "size", "date", "rel"])
                }
            }
            StorageCmd::Plan => {
                let mut scan =
                    storage::scan(&account_dir, &account.wxid, &book, resource.as_ref())?;
                storage::with_db(&mut scan, sources, &book);
                self.print_object(&storage::plan_value(&scan))
            }
        }
    }

    fn build_selection(
        &self,
        account_dir: &Path,
        sources: &Databases<'_>,
        options: &CleanOptions,
        resource: Option<&domain::resource::ResourceIndex>,
    ) -> Result<clean::Selection> {
        let book = contact_book_or_empty(sources);
        let (since, until) =
            message::time_range(options.since.as_deref(), options.before.as_deref())?;
        let selector = clean::Selector {
            groups: options.kind.clone(),
            chat: resolve_username(&book, &options.chat)?,
            since,
            until,
            min_size: parse_size(options.min_size.as_deref())?,
            max_size: match &options.max_size {
                Some(value) => Some(parse_size(Some(value))?),
                None => None,
            },
            exts: options.ext.clone(),
            include_shared: options.include_shared,
            allow_recent: options.allow_recent,
        };
        clean::select(
            account_dir,
            &book,
            &selector,
            crate::core::paths::now() as i64,
            resource,
        )
    }

    /// 资源索引：media_only 或密钥缺失时为 None（视频/文件退回无归因路径）。
    fn build_resource_index(
        &self,
        skip: bool,
        sources: &Databases<'_>,
    ) -> Option<domain::resource::ResourceIndex> {
        if skip {
            return None;
        }
        let index = domain::resource::build(sources);
        index.available().then_some(index)
    }

    fn print_selection(
        &self,
        selection: &clean::Selection,
        mode: &str,
        preview: usize,
    ) -> Result<()> {
        if self.json {
            let mut value = serde_json::to_value(selection)?;
            value["mode"] = json!(mode);
            if mode == "dry-run" {
                value["note"] =
                    json!("加 --execute 才会移动文件；移入隔离区后可用 clean restore 还原");
            }
            self.print_object(&value)
        } else {
            eprintln!(
                "{}：{} 个文件 / {:.2} GB，预计释放 {:.2} GB；硬链接跳过 {} 个 / {:.2} GB；白名单外跳过 {} 条",
                mode,
                selection.total_files,
                selection.total_bytes as f64 / 1e9,
                selection.reclaimable_bytes as f64 / 1e9,
                selection.shared_skipped,
                selection.shared_skipped_bytes as f64 / 1e9,
                selection.skipped.len(),
            );
            if selection.groups.is_empty() {
                eprintln!("未指定 --kind：使用低风险建议集（thumb/img-hd/cache/temp）");
            }
            let rows = &selection.items[..preview.min(selection.items.len())];
            self.print_rows(rows, &["chat_name", "kind", "size", "date", "rel"])
        }
    }

    fn clean_cmd(
        &self,
        root: &Path,
        account: &Account,
        sources: &Databases<'_>,
        data: &Path,
        cmd: &CleanCmd,
    ) -> Result<()> {
        let account_dir = account
            .storage
            .parent()
            .context("账号目录无效")?
            .to_path_buf();
        match cmd {
            CleanCmd::Plan(options) => {
                let resource = self.build_resource_index(false, sources);
                let selection =
                    self.build_selection(&account_dir, sources, options, resource.as_ref())?;
                self.print_selection(&selection, "plan", options.preview)
            }
            CleanCmd::Run(options) => {
                ensure!(
                    !platform::wechat_running(&self.wechat_bin),
                    "检测到微信正在运行：清理前请先完全退出微信"
                );
                let resource = self.build_resource_index(false, sources);
                let selection =
                    self.build_selection(&account_dir, sources, options, resource.as_ref())?;
                if !options.execute {
                    return self.print_selection(&selection, "dry-run", options.preview);
                }
                ensure!(selection.total_files > 0, "候选为空，无需执行");
                let quarantine = clean::choose_quarantine(
                    root,
                    &account_dir,
                    data,
                    options.quarantine_dir.as_deref(),
                )?;
                let large = selection.total_bytes > clean::LARGE_BYTES
                    || selection.total_files > clean::LARGE_FILES;
                if self.no_interactive || !io::stdin().is_terminal() || !io::stderr().is_terminal()
                {
                    ensure!(
                        options.yes,
                        "无交互模式执行清理需要 --yes 确认（将移动 {} 个文件 / {:.2} GB 到隔离区）",
                        selection.total_files,
                        selection.total_bytes as f64 / 1e9,
                    );
                } else {
                    let confirmed = dialoguer::Confirm::new()
                        .with_prompt(format!(
                            "将移动 {} 个文件 / {:.2} GB 到隔离区（可 restore 还原），是否继续",
                            selection.total_files,
                            selection.total_bytes as f64 / 1e9,
                        ))
                        .default(false)
                        .interact()?;
                    ensure!(confirmed, "已取消");
                    if large {
                        let confirmed = dialoguer::Confirm::new()
                            .with_prompt("本次超过大批量阈值，再次确认")
                            .default(false)
                            .interact()?;
                        ensure!(confirmed, "已取消");
                    }
                }
                let batch =
                    clean::create_batch(&quarantine, &account.wxid, &account_dir, &selection)?;
                let report = clean::execute(&account_dir, &batch, &selection, options.hash)?;
                self.print_object(&report)
            }
            CleanCmd::List => {
                let quarantine = clean::choose_quarantine(root, &account_dir, data, None)?;
                let rows = clean::list(&quarantine, &account.wxid)?;
                self.print_rows(
                    &rows,
                    &[
                        "batch",
                        "status",
                        "created_at",
                        "planned",
                        "planned_bytes",
                        "moved",
                        "moved_bytes",
                    ],
                )
            }
            CleanCmd::Restore { batch, path } => {
                let quarantine = clean::choose_quarantine(root, &account_dir, data, None)?;
                let dir = batch_dir(&quarantine, &account.wxid, batch)?;
                let result = clean::restore(&dir, path.as_deref())?;
                self.print_object(&result)
            }
            CleanCmd::Verify { batch, full } => {
                let quarantine = clean::choose_quarantine(root, &account_dir, data, None)?;
                let dir = batch_dir(&quarantine, &account.wxid, batch)?;
                let result = clean::verify(&dir, *full)?;
                self.print_object(&result)
            }
            CleanCmd::Gc { older_than, force } => {
                let days = parse_days(older_than)?;
                let quarantine = clean::choose_quarantine(root, &account_dir, data, None)?;
                let result = clean::gc(&quarantine, &account.wxid, days, *force)?;
                self.print_object(&result)
            }
            CleanCmd::ExportFiles {
                chat,
                since,
                until,
                min_size,
                ext,
                out,
                limit,
            } => {
                let (since, until) = message::time_range(since.as_deref(), until.as_deref())?;
                let book = contact_book_or_empty(sources);
                let chat = resolve_username(&book, chat)?;
                let result = clean::export_files(
                    root,
                    &account_dir,
                    &book,
                    chat.as_deref(),
                    since,
                    until,
                    parse_size(min_size.as_deref())?,
                    ext,
                    out,
                    *limit,
                )?;
                self.print_object(&result)
            }
        }
    }

    fn print_object(&self, object: &impl Serialize) -> Result<()> {
        let mut output = io::stdout().lock();
        if self.json {
            serde_json::to_writer(&mut output, object)?;
        } else {
            serde_json::to_writer_pretty(&mut output, object)?;
        }
        writeln!(output)?;
        Ok(())
    }

    fn export_emoji(&self, root: &Path, options: &EmojiExport, urls: Vec<String>) -> Result<()> {
        let out = match &options.out_dir {
            Some(path) => path.clone(),
            None => home()?
                .join("Downloads")
                .join(format!("wxkit_emoji_{}", crate::core::paths::now())),
        };
        let counts = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()?
            .block_on(emoji::export(
                root,
                &out,
                urls,
                if options.flat { 0 } else { options.group_size },
                options.skip_existing,
                options.concurrency,
                options.http_timeout,
            ))?;
        self.print(&[json!({"out_dir":out,"downloaded":counts.downloaded,"skipped":counts.skipped,"failed":counts.failed})], &["out_dir","downloaded","skipped","failed"])?;
        ensure!(counts.failed == 0, "部分表情导出失败");
        Ok(())
    }

    fn print_rows<T: Serialize>(&self, rows: &[T], columns: &[&str]) -> Result<()> {
        let values = rows
            .iter()
            .map(serde_json::to_value)
            .collect::<serde_json::Result<Vec<_>>>()?;
        self.print(&values, columns)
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
    let db = domain::open_readonly(path)?;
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

fn contact_book_or_empty(sources: &Databases<'_>) -> ContactBook {
    sources
        .read(contact::DB, ContactBook::load)
        .unwrap_or_else(|e| {
            eprintln!("警告：通讯录不可读，使用会话标识：{e:#}");
            ContactBook::default()
        })
}

/// "100M" / "1.5G" / 字节数 → 字节（K/M/G/T 按 1024 进制）。
fn parse_size(input: Option<&str>) -> Result<u64> {
    let Some(text) = input.map(str::trim).filter(|t| !t.is_empty()) else {
        return Ok(0);
    };
    let split = text
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(text.len());
    let (number, unit) = text.split_at(split);
    let value: f64 = number
        .parse()
        .with_context(|| format!("大小格式无效: {input:?}"))?;
    let normalized = unit.trim().to_ascii_lowercase().replace("ib", "b");
    let multiplier = match normalized.as_str() {
        "" | "b" => 1.0,
        "k" | "kb" => 1024.0,
        "m" | "mb" => 1024.0 * 1024.0,
        "g" | "gb" => 1024f64 * 1024.0 * 1024.0,
        "t" | "tb" => 1024f64 * 1024.0 * 1024.0 * 1024.0,
        _ => bail!("大小单位无效: {input:?}（支持 B/K/M/G/T）"),
    };
    ensure!(value.is_finite() && value >= 0.0, "大小格式无效: {input:?}");
    Ok((value * multiplier) as u64)
}

/// "30d" / "2w" / "45" → 天数。
fn parse_days(input: &str) -> Result<u64> {
    let text = input.trim().to_ascii_lowercase();
    let split = text
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(text.len());
    let (number, unit) = text.split_at(split);
    let value: u64 = number
        .parse()
        .with_context(|| format!("时长格式无效: {input:?}"))?;
    match unit {
        "" | "d" => Ok(value),
        "w" => Ok(value * 7),
        _ => bail!("时长单位无效: {input:?}（支持 d/w）"),
    }
}

/// 会话参数 → username（优先完整账号，其次备注/昵称/别名）。
fn resolve_username(book: &ContactBook, chat: &Option<String>) -> Result<Option<String>> {
    Ok(match chat {
        Some(query) => Some(
            book.resolve_chat(query)?
                .map_or_else(|| query.clone(), |contact| contact.username.clone()),
        ),
        None => None,
    })
}

/// 批次 id 校验（同 clean::valid_batch_id），再拼接路径。
fn batch_dir(quarantine: &Path, wxid: &str, batch: &str) -> Result<PathBuf> {
    ensure!(clean::valid_batch_id(batch), "批次 id 无效");
    let dir = quarantine.join(wxid).join(batch);
    ensure!(dir.is_dir(), "未找到批次 {}", batch);
    Ok(dir)
}
