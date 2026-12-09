use crate::{
    core::{
        accounts::{self, Account, Db, Scope},
        cache,
        keystore::{inspect_db_key_status, merge_verified_keys, Status, Store},
        paths::{data_root, home, outside_source},
        sqlcipher::KeyMode,
    },
    domain::{
        self, article_archive, article_saved, article_workflow, articles, clean, clean_plan,
        contact::{self, ContactBook},
        emoji, favorite, message, message_attachment, session, stats, storage, storage_snapshot,
        Databases,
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
        /// 选择会话的提醒状态
        #[arg(long, value_enum, default_value = "all")]
        scope: session::UnreadScope,
        /// 指定导入数据的通知字段口径，默认按本机数据来源判断
        #[arg(long, value_enum)]
        notification_layout: Option<session::NotificationLayout>,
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
        /// 无偏移日期或时间使用的固定时区偏移，默认 UTC
        #[arg(long, visible_alias = "timezone", allow_hyphen_values = true)]
        tz: Option<String>,
        #[arg(long, default_value_t = 10)]
        top: usize,
    },
    /// 查询、搜索或导出微信收藏夹
    #[command(subcommand)]
    Favorites(Favorites),
    /// 查询本地公众号推送并归档、搜索文章正文
    #[command(subcommand)]
    Articles(Articles),
    /// 提取表情地址或下载图片
    #[command(subcommand)]
    Emoji(Emoji),
    /// 盘点磁盘占用（只读，不写微信目录）
    #[command(subcommand)]
    Storage(StorageCmd),
    /// 隔离式清理（默认预览；--execute 移入隔离区，可还原）
    #[command(subcommand)]
    Clean(CleanCmd),
    /// 启动 MCP 服务器（stdio，供 Claude/Cursor/OpenCode 等 Agent 调用）
    Mcp,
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
    /// 保存当前磁盘占用快照
    Snapshot,
    /// 列出保存的存储快照
    Snapshots,
    /// 比较两份已保存的快照，默认比较最近两份
    Diff {
        #[arg(long)]
        from: Option<String>,
        #[arg(long)]
        to: Option<String>,
        #[arg(long, default_value_t = 50)]
        top: usize,
    },
}

#[derive(Args)]
struct CleanOptions {
    /// 清理组（thumb,img-hd,img-orig,rec,video,cache,temp,migrate,business）；缺省=建议集
    #[arg(long, value_delimiter = ',', value_enum)]
    kind: Vec<storage::Group>,
    /// 限定会话；可重复指定 --chat。
    #[arg(long)]
    chat: Vec<String>,
    /// 为指定会话选择类型，可重复指定（格式：会话=thumb,img-hd）
    #[arg(long, value_name = "CHAT=KINDS")]
    chat_kind: Vec<String>,
    /// 保留指定会话的文件，可重复指定
    #[arg(long)]
    protect: Vec<String>,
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
    /// 允许清理找不到本地替代版本的缩略图
    #[arg(long)]
    allow_unverified_thumbs: bool,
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
    /// 人类可读预览的行数
    #[arg(long, default_value_t = 20)]
    preview: usize,
    /// 显示文件明细（JSON 输出包含全部匹配项）
    #[arg(long)]
    details: bool,
}

#[derive(Subcommand)]
enum CleanCmd {
    /// 预览清理候选（只读）
    Plan {
        #[command(flatten)]
        options: CleanOptions,
        /// 保存清单，供 clean apply 使用
        #[arg(long)]
        save: Option<String>,
    },
    /// 执行清理：默认预览；--execute 才移动到隔离区
    Run(CleanOptions),
    /// 复核已保存的清单；--execute 才移动文件
    Apply {
        #[arg(long)]
        plan: String,
        #[arg(long, requires = "execute")]
        yes: bool,
        #[arg(long)]
        execute: bool,
        #[arg(long)]
        details: bool,
        #[arg(long)]
        hash: bool,
        #[arg(long)]
        quarantine_dir: Option<PathBuf>,
    },
    /// 续跑已中断的隔离批次
    Resume {
        #[arg(long)]
        batch: String,
        #[arg(long)]
        yes: bool,
        #[arg(long)]
        quarantine_dir: Option<PathBuf>,
    },
    /// 查看历史批次
    List {
        #[arg(long)]
        quarantine_dir: Option<PathBuf>,
    },
    /// 把隔离区文件移回原位
    Restore {
        #[arg(long)]
        batch: String,
        /// 仅还原匹配该相对路径前缀的条目
        #[arg(long)]
        path: Option<String>,
        #[arg(long)]
        quarantine_dir: Option<PathBuf>,
    },
    /// 对账批次（位置/大小/校验和）
    Verify {
        #[arg(long)]
        batch: String,
        /// 逐文件 sha256 校验（--hash 执行时才有记录）
        #[arg(long)]
        full: bool,
        #[arg(long)]
        quarantine_dir: Option<PathBuf>,
    },
    /// 预览或永久删除指定批次的隔离区内容（--force 才删除）
    Gc {
        /// 保留时长，如 30d / 2w
        #[arg(long, conflicts_with = "batch")]
        older_than: Option<String>,
        /// 指定要回收的批次，可重复指定
        #[arg(long)]
        batch: Vec<String>,
        #[arg(long)]
        force: bool,
        #[arg(long)]
        quarantine_dir: Option<PathBuf>,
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
        /// 查看归属证据和可复制范围
        #[arg(long)]
        preview: bool,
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
    /// 查看指定联系人的资料
    Detail {
        query: String,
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
    /// 无偏移日期或时间使用的固定时区偏移，默认 UTC
    #[arg(long, visible_alias = "timezone", allow_hyphen_values = true)]
    tz: Option<String>,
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

#[derive(Args)]
struct ArticleFilter {
    /// 公众号名称或微信内部账号 ID
    #[arg(long)]
    account: Option<String>,
    /// 搜索文章标题、摘要或链接
    #[arg(long)]
    keyword: Option<String>,
    /// 收到推送的起始时间（UTC 日期或含时区的 RFC 3339）
    #[arg(long, allow_hyphen_values = true)]
    since: Option<String>,
    /// 收到推送的结束时间（UTC 日期或含时区的 RFC 3339）
    #[arg(long, allow_hyphen_values = true)]
    until: Option<String>,
    /// 最大文章条数
    #[arg(long, default_value_t = 50, value_parser = clap::value_parser!(u32).range(1..=10_000))]
    limit: u32,
    /// 跳过多少条结果
    #[arg(long, default_value_t = 0)]
    offset: usize,
}

#[derive(Args)]
struct ArticleLimits {
    /// 单篇 HTML 的最大解码体积，单位 MiB
    #[arg(long, default_value_t = 8, value_parser = clap::value_parser!(u32).range(1..=32))]
    max_html_mib: u32,
    /// 单篇单次处理的图片数量上限
    #[arg(long, default_value_t = 48, value_parser = clap::value_parser!(u32).range(1..=256))]
    max_images: u32,
    /// 单张图片的最大体积，单位 MiB
    #[arg(long, default_value_t = 5, value_parser = clap::value_parser!(u32).range(1..=20))]
    max_image_mib: u32,
    /// 单篇单次处理的图片总量上限，单位 MiB
    #[arg(long, default_value_t = 24, value_parser = clap::value_parser!(u32).range(1..=96))]
    max_total_image_mib: u32,
}

impl ArticleLimits {
    fn limits(&self) -> Result<article_workflow::Limits> {
        const MIB: usize = 1024 * 1024;
        article_workflow::Limits::new(
            self.max_html_mib as usize * MIB,
            self.max_images as usize,
            self.max_image_mib as usize * MIB,
            self.max_total_image_mib as usize * MIB,
        )
    }
}

#[derive(Subcommand)]
enum Articles {
    /// 按收到推送的时间倒序列出文章
    List(ArticleFilter),
    /// 将文章摘要和原文链接导出为文件
    Export {
        #[command(flatten)]
        filter: ArticleFilter,
        #[arg(long, value_parser = ["md", "jsonl"])]
        format: String,
        #[arg(long)]
        out: PathBuf,
    },
    /// 检查本地推送分片的可读状态和覆盖范围
    Status,
    /// 汇总本机收到过推送的公众号
    Accounts(ArticleFilter),
    /// 分页读取尚未由此命令返回的推送
    New {
        #[arg(long, default_value_t = 50, value_parser = clap::value_parser!(u32).range(1..=10_000))]
        limit: u32,
        /// 预览结果，不更新已查询记录
        #[arg(long)]
        peek: bool,
    },
    /// 联网归档用户指定的公众号文章
    Fetch {
        #[arg(long, required_unless_present = "urls_file")]
        url: Vec<String>,
        /// UTF-8 文本，每行一条 URL
        #[arg(long)]
        urls_file: Option<PathBuf>,
        /// 只归档正文与元数据
        #[arg(long)]
        no_images: bool,
        #[command(flatten)]
        limits: ArticleLimits,
    },
    /// 离线导入浏览器保存的公众号文章 HTML 和本地图片
    ImportHtml {
        /// 浏览器保存的 UTF-8 HTML 文件
        #[arg(long)]
        file: PathBuf,
        /// 原始微信公众号文章链接
        #[arg(long)]
        url: String,
        #[command(flatten)]
        limits: ArticleLimits,
    },
    /// 离线搜索已归档的正文和标题
    Search {
        keyword: String,
        #[arg(long, default_value_t = 50, value_parser = clap::value_parser!(u32).range(1..=10_000))]
        limit: u32,
    },
    /// 将已归档文章和本地媒体复制为可搬移目录
    ExportArchive {
        #[arg(long, required = true)]
        id: Vec<String>,
        #[arg(long)]
        out: PathBuf,
    },
    /// 查看归档正文、媒体和元数据的占用
    Usage,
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
        /// 消息类型，可重复指定
        #[arg(long = "type", value_enum)]
        kinds: Vec<message::Kind>,
    },
    Search {
        /// 要查找的字面关键词。指定消息类型或发言人时可省略。
        #[arg(required_unless_present_any = ["kinds", "sender"])]
        keyword: Option<String>,
        /// 限定会话，可重复指定
        #[arg(long)]
        chat: Vec<String>,
        /// 发言人名称或微信 ID，可重复指定，@me 表示当前账号
        #[arg(long)]
        sender: Vec<String>,
        #[command(flatten)]
        range: MessageRange,
        #[arg(long, default_value_t = 50)]
        limit: usize,
        /// 消息类型，可重复指定
        #[arg(long = "type", value_enum)]
        kinds: Vec<message::Kind>,
        /// 上一页 JSON 的 next_cursor
        #[arg(long, conflicts_with = "offset")]
        cursor: Option<String>,
        /// 首次查询跳过的命中数
        #[arg(long, default_value_t = 0)]
        offset: usize,
    },
    /// 查看指定消息及前后文
    Context {
        #[command(flatten)]
        target: MessageTarget,
        #[arg(long, default_value_t = 5, value_parser = clap::value_parser!(u32).range(0..=100))]
        before: u32,
        #[arg(long, default_value_t = 5, value_parser = clap::value_parser!(u32).range(0..=100))]
        after: u32,
        #[arg(long)]
        raw: bool,
    },
    /// 定位指定消息的本地附件
    Attachments {
        #[command(flatten)]
        target: MessageTarget,
        /// 从本次附件结果选定要复制的相对路径
        #[arg(long, requires = "out")]
        file: Option<PathBuf>,
        /// 要写入的完整目标文件路径
        #[arg(long, requires = "file")]
        out: Option<PathBuf>,
    },
    Export {
        #[arg(long)]
        chat: String,
        #[arg(long, value_parser=["md","jsonl","txt"])]
        format: String,
        #[arg(long)]
        out: PathBuf,
        #[command(flatten)]
        range: MessageRange,
        #[arg(long)]
        limit: Option<usize>,
    },
}

#[derive(Args)]
#[group(skip)]
struct MessageIds {
    #[arg(
        long,
        required_unless_present = "local_id",
        conflicts_with = "local_id",
        allow_negative_numbers = true
    )]
    server_id: Option<i64>,
    #[arg(
        long,
        required_unless_present = "server_id",
        allow_negative_numbers = true
    )]
    local_id: Option<i64>,
}

#[derive(Args)]
struct MessageTarget {
    #[arg(long)]
    chat: String,
    #[command(flatten)]
    ids: MessageIds,
}

impl MessageIds {
    fn id(&self) -> Result<message::MessageId> {
        match (self.server_id, self.local_id) {
            (Some(id), None) => Ok(message::MessageId::Server(id)),
            (None, Some(id)) => Ok(message::MessageId::Local(id)),
            _ => bail!("请指定一个消息 ID"),
        }
    }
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
    /// 增量同步数据库密钥
    Sync {
        #[command(flatten)]
        filter: Filter,
        /// 从 TSV 导入密钥，每行包含相对路径、模式和十六进制密钥
        #[arg(long)]
        from: Option<PathBuf>,
        /// 仅复用同账号在本机已验证的密钥，逐库校验，不启动或扫描微信
        #[arg(long, conflicts_with = "from")]
        reuse_local: bool,
        /// 重新同步已有有效密钥的库
        #[arg(long)]
        force: bool,
        /// 同步超时时间（秒）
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
    fn notification_layout(
        &self,
        explicit: Option<session::NotificationLayout>,
    ) -> session::NotificationLayout {
        use session::NotificationLayout;
        explicit.unwrap_or_else(|| {
            if self.wechat_data_dir.is_some() {
                NotificationLayout::Unknown
            } else if cfg!(target_os = "macos") {
                NotificationLayout::Macos
            } else if cfg!(windows) {
                NotificationLayout::Windows
            } else {
                NotificationLayout::Unknown
            }
        })
    }

    pub fn run(&self) -> Result<()> {
        if matches!(self.command, Command::Mcp) {
            let mut globals = Vec::new();
            if let Some(dir) = &self.wechat_data_dir {
                globals.push("--wechat-data-dir".to_string());
                globals.push(dir.to_string_lossy().to_string());
            }
            if let Some(wxid) = &self.wxid {
                globals.push("--wxid".to_string());
                globals.push(wxid.clone());
            }
            if self.no_interactive {
                globals.push("--no-interactive".to_string());
            }
            return crate::mcp::run(&globals);
        }
        if let Command::Articles(
            cmd @ (Articles::Fetch { .. }
            | Articles::ImportHtml { .. }
            | Articles::Search { .. }
            | Articles::ExportArchive { .. }
            | Articles::Usage),
        ) = &self.command
        {
            return self.article_archive(cmd);
        }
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
            Command::Mcp => unreachable!("MCP 服务器已在 run() 开头处理"),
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
                    Contacts::Detail { query } => {
                        self.print_object(&contact::detail(db, &book, query)?)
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
                    session::list(
                        db,
                        &book,
                        *include_hidden,
                        *limit,
                        *offset,
                        self.notification_layout(None),
                    )
                })?;
                self.print_rows(
                    &rows,
                    &[
                        "username",
                        "display_name",
                        "kind",
                        "unread_count",
                        "notification",
                        "is_hidden",
                        "summary",
                        "last_timestamp",
                        "sort_timestamp",
                    ],
                )
            }
            Command::Messages(cmd) => self.messages(account, &sources, cmd),
            Command::Unread {
                limit,
                messages_per_chat,
                include_hidden,
                scope,
                notification_layout,
                raw,
            } => self.print_object(&session::feed(
                &sources,
                &contact_book_or_empty(&sources),
                session::Feed::Unread(*scope),
                *include_hidden,
                *limit,
                *messages_per_chat,
                *raw,
                self.notification_layout(*notification_layout),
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
                    self.notification_layout(None),
                )?)
            }
            Command::Stats {
                chat,
                since,
                until,
                tz,
                top,
            } => {
                let (since, until) = message::time_range_in_offset(
                    since.as_deref(),
                    until.as_deref(),
                    tz.as_deref(),
                )?;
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
            Command::Articles(cmd) => self.articles(&sources, &data, cmd),
            Command::Storage(cmd) => self.storage_cmd(account, &sources, &data, cmd),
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
                reuse_local,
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
                    } else if *reuse_local {
                        let before = pending.len();
                        reuse_local_keys(
                            &sources,
                            &data,
                            &mut pending,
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

    fn messages(&self, account: &Account, dbs: &Databases<'_>, cmd: &Messages) -> Result<()> {
        let book = contact_book_or_empty(dbs);
        let (chat, range, limit, offset, desc, kinds) = match cmd {
            Messages::List {
                chat,
                range,
                limit,
                offset,
                desc,
                kinds,
            } => (
                chat,
                range,
                (*limit).min(500),
                *offset,
                *desc,
                kinds.as_slice(),
            ),
            Messages::Search {
                keyword,
                chat,
                sender,
                range,
                limit,
                kinds,
                cursor,
                offset,
            } => {
                let (since, until) = message::time_range_in_offset(
                    range.since.as_deref(),
                    range.until.as_deref(),
                    range.tz.as_deref(),
                )?;
                let chats = chat
                    .iter()
                    .map(|name| resolve_chat_username(&book, name))
                    .collect::<Result<Vec<_>>>()?;
                let senders = sender
                    .iter()
                    .map(|name| {
                        if name == "@me" {
                            Ok(name.clone())
                        } else {
                            resolve_chat_username(&book, name)
                        }
                    })
                    .collect::<Result<Vec<_>>>()?;
                let result = message::query_page(
                    dbs,
                    &book,
                    &message::Query {
                        server_ids: None,
                        chat: None,
                        since,
                        until,
                        limit: (*limit).min(500),
                        offset: *offset,
                        desc: true,
                        raw: range.raw,
                        keyword: keyword.as_deref().map(str::to_lowercase),
                    },
                    &message::PageOptions {
                        chats: &chats,
                        senders: &senders,
                        kinds,
                        cursor: cursor.as_deref(),
                    },
                )?;
                if self.json {
                    return self.print_object(&result);
                }
                if let Some(cursor) = &result.next_cursor {
                    eprintln!("下一页 --cursor {cursor}");
                }
                return self.print_message_rows(&result.messages, range.raw);
            }
            Messages::Context {
                target,
                before,
                after,
                raw,
            } => {
                let chat = resolve_chat_username(&book, &target.chat)?;
                let result = message::context(
                    dbs,
                    &book,
                    &chat,
                    target.ids.id()?,
                    *before as usize,
                    *after as usize,
                    *raw,
                )?;
                return self.print_object(&result);
            }
            Messages::Attachments { target, file, out } => {
                let chat = resolve_chat_username(&book, &target.chat)?;
                let result = message::context(dbs, &book, &chat, target.ids.id()?, 0, 0, false)?;
                let account_root = account.storage.parent().context("账号目录无效")?;
                let attachment = result
                    .anchor
                    .as_ref()
                    .map(|anchor| {
                        message_attachment::locate(
                            dbs,
                            account_root,
                            message_attachment::Target {
                                chat_username: &anchor.chat_username,
                                local_id: anchor.local_id,
                                server_id: anchor.server_id,
                                create_time: anchor.create_time,
                                msg_type: anchor.msg_type,
                            },
                        )
                    })
                    .transpose()?;
                let mut output = json!({
                    "message": result.anchor,
                    "attachment": attachment,
                    "skipped_shards": result.skipped_shards,
                });
                if let (Some(file), Some(out)) = (file, out) {
                    let report = attachment.as_ref().context("未找到指定消息")?;
                    let copied =
                        message_attachment::export_file(dbs.root, account_root, report, file, out)?;
                    output["export"] = serde_json::to_value(copied)?;
                }
                return self.print_object(&output);
            }
            Messages::Export {
                chat,
                range,
                limit,
                out,
                ..
            } => {
                outside_source(dbs.root, out)?;
                (
                    chat,
                    range,
                    limit.unwrap_or(usize::MAX),
                    0,
                    false,
                    &[] as &[message::Kind],
                )
            }
        };
        let (since, until) = message::time_range_in_offset(
            range.since.as_deref(),
            range.until.as_deref(),
            range.tz.as_deref(),
        )?;
        let book = contact_book_or_empty(dbs);
        let username = resolve_chat_username(&book, chat)?;
        let query = message::Query {
            server_ids: None,
            chat: Some(&username),
            since,
            until,
            limit,
            offset,
            desc,
            raw: range.raw,
            keyword: None,
        };
        if !kinds.is_empty() {
            let result = message::query_page(
                dbs,
                &book,
                &query,
                &message::PageOptions {
                    kinds,
                    ..Default::default()
                },
            )?;
            return if self.json {
                self.print_object(&result)
            } else {
                self.print_message_rows(&result.messages, range.raw)
            };
        }
        let results = message::query(dbs, &book, &query)?;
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
            self.print_message_rows(&results.messages, range.raw)
        }
    }

    fn print_message_rows(&self, messages: &[message::Message], raw: bool) -> Result<()> {
        let mut fields = vec![
            "create_time",
            "chat_username",
            "chat_name",
            "server_id",
            "local_id",
            "sender_username",
            "sender_name",
            "is_self",
            "msg_type",
            "content",
        ];
        if raw {
            fields.push("raw");
        }
        self.print_rows(messages, &fields)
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
        let (since, until) = message::time_range_in_offset(
            filter.and_then(|f| f.range.since.as_deref()),
            filter.and_then(|f| f.range.until.as_deref()),
            filter.and_then(|f| f.range.tz.as_deref()),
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

    fn articles(&self, dbs: &Databases<'_>, data: &Path, cmd: &Articles) -> Result<()> {
        let book = contact_book_or_empty(dbs);
        let filter = match cmd {
            Articles::List(filter) | Articles::Accounts(filter) => filter,
            Articles::Export { filter, out, .. } => {
                outside_source(dbs.root, out)?;
                filter
            }
            Articles::Status => return self.print_object(&articles::diagnose(dbs, &book)),
            Articles::New { limit, peek } => {
                let result = articles::new_articles(dbs, &book, data, *limit as usize, *peek)?;
                self.print_object(&result)?;
                io::stdout().lock().flush()?;
                return result.acknowledge();
            }
            _ => unreachable!("独立归档命令在查找微信账号之前处理"),
        };
        let (since, until) = message::time_range(filter.since.as_deref(), filter.until.as_deref())?;
        let query = articles::Filter {
            account: filter.account.as_deref(),
            keyword: filter.keyword.as_deref(),
            since,
            until,
            limit: filter.limit as usize,
            offset: filter.offset,
        };
        if matches!(cmd, Articles::Accounts(_)) {
            return self.print_object(&articles::account_summary(dbs, &book, &query)?);
        }
        let result = articles::list(dbs, &book, &query)?;
        if let Articles::Export { out, format, .. } = cmd {
            articles::export(dbs.root, out, format, &result.articles)?;
            return self.print_object(&json!({
                "out": out, "count": result.articles.len(),
                "shards_read": result.shards_read, "skipped_shards": result.skipped_shards,
                "coverage": result.coverage
            }));
        }
        if self.json {
            self.print_object(&json!({
                "count": result.articles.len(), "articles": result.articles,
                "shards_read": result.shards_read, "skipped_shards": result.skipped_shards,
                "coverage": result.coverage
            }))
        } else {
            self.print_rows(
                &result.articles,
                &[
                    "account",
                    "title",
                    "received_at",
                    "published_at",
                    "url",
                    "digest",
                ],
            )
        }
    }

    fn article_archive(&self, cmd: &Articles) -> Result<()> {
        let home = home()?;
        let source = self
            .wechat_data_dir
            .clone()
            .or_else(|| platform::default_data_root(&home).ok());
        let (data, _) = platform::storage(&home);
        let store = article_archive::Store::open(source.as_deref(), &data)?;
        match cmd {
            Articles::Fetch {
                url,
                urls_file,
                no_images,
                limits,
            } => {
                let urls = article_workflow::inputs(url, urls_file.as_deref())?;
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()?;
                let report = rt.block_on(article_workflow::fetch(
                    &store,
                    &urls,
                    !no_images,
                    limits.limits()?,
                ))?;
                self.print_object(&report)?;
                ensure!(report.failed == 0, "部分文章归档失败");
                Ok(())
            }
            Articles::Search { keyword, limit } => {
                let rows = store.search(keyword, *limit as usize)?;
                self.print_object(&json!({"count": rows.len(), "articles": rows}))
            }
            Articles::ImportHtml { file, url, limits } => {
                self.print_object(&article_saved::import(&store, file, url, limits.limits()?)?)
            }
            Articles::ExportArchive { id, out } => {
                let rows = store.export_many(id, out)?;
                self.print_object(&json!({"out": out, "count": rows.len(), "articles": rows}))
            }
            Articles::Usage => self.print_object(&store.usage()?),
            _ => unreachable!("只读推送命令按微信账号处理"),
        }
    }

    fn storage_cmd(
        &self,
        account: &Account,
        sources: &Databases<'_>,
        data: &Path,
        cmd: &StorageCmd,
    ) -> Result<()> {
        let account_dir = account
            .storage
            .parent()
            .context("账号目录无效")?
            .to_path_buf();
        match cmd {
            StorageCmd::Snapshots => {
                return self.print_object(&storage_snapshot::list(
                    sources.root,
                    data,
                    &account.wxid,
                )?);
            }
            StorageCmd::Diff { from, to, top } => {
                return self.print_object(&storage_snapshot::diff(
                    sources.root,
                    data,
                    &account.wxid,
                    from.as_deref(),
                    to.as_deref(),
                    *top,
                )?);
            }
            _ => {}
        }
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
            StorageCmd::Snapshot => {
                let scan = storage::scan(&account_dir, &account.wxid, &book, resource.as_ref())?;
                self.print_object(&storage_snapshot::capture(
                    sources.root,
                    data,
                    &scan,
                    &book,
                    resource.is_some(),
                )?)
            }
            StorageCmd::Snapshots | StorageCmd::Diff { .. } => unreachable!(),
        }
    }

    fn clean_selector(book: &ContactBook, options: &CleanOptions) -> Result<clean::Selector> {
        let (since, until) =
            message::time_range(options.since.as_deref(), options.before.as_deref())?;
        let mut chat_groups = BTreeMap::<String, Vec<storage::Group>>::new();
        for rule in &options.chat_kind {
            let (query, kinds) = rule
                .rsplit_once('=')
                .context("--chat-kind 需要 会话=类型")?;
            let username = known_chat(book, query)?;
            for kind in kinds.split(',') {
                let group = <storage::Group as clap::ValueEnum>::from_str(kind.trim(), false)
                    .map_err(anyhow::Error::msg)?;
                let groups = chat_groups.entry(username.clone()).or_default();
                if !groups.contains(&group) {
                    groups.push(group);
                }
            }
        }
        Ok(clean::Selector {
            groups: options.kind.clone(),
            chats: options
                .chat
                .iter()
                .map(|query| known_chat(book, query))
                .collect::<Result<_>>()?,
            chat_groups,
            protected_chats: options
                .protect
                .iter()
                .map(|query| known_chat(book, query))
                .collect::<Result<_>>()?,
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
            allow_unverified_thumbs: options.allow_unverified_thumbs,
            details: options.details,
        })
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
        details: bool,
        plan: Option<&clean_plan::Info>,
    ) -> Result<()> {
        if self.json {
            let mut value = json!({
                "mode": mode, "plan": plan, "groups": selection.groups,
                "total_files": selection.total_files, "total_bytes": selection.total_bytes,
                "reclaimable_bytes": selection.reclaimable_bytes,
                "shared_skipped": selection.shared_skipped,
                "shared_skipped_bytes": selection.shared_skipped_bytes,
                "summary": selection.summary,
            });
            if details {
                value["items"] = serde_json::to_value(&selection.items)?;
                value["skipped"] = serde_json::to_value(&selection.skipped)?;
            }
            self.print_object(&value)
        } else if details {
            eprintln!(
                "预览 {} 个候选文件，共 {} 字节",
                selection.total_files, selection.total_bytes
            );
            self.print_rows(
                &selection.items[..preview.min(selection.items.len())],
                &[
                    "chat_name",
                    "kind",
                    "size",
                    "date",
                    "original_status",
                    "rel",
                ],
            )
        } else {
            if let Some(plan) = plan {
                eprintln!("清单 {}", plan.name);
            }
            eprintln!(
                "可移入隔离区 {} 个文件，共 {:.2} GB",
                selection.total_files,
                selection.total_bytes as f64 / 1e9
            );
            let summary = &selection.summary;
            for (reason, totals) in &summary.skipped_by_reason {
                eprintln!(
                    "跳过 {reason}  {} 个文件  {} 字节",
                    totals.files, totals.bytes
                );
            }
            for (label, totals) in [("未归属", &summary.unassigned), ("共享", &summary.shared)]
            {
                for (kind, totals) in totals {
                    eprintln!(
                        "{label} {kind}  {} 个文件  {} 字节",
                        totals.files, totals.bytes
                    );
                }
            }
            for (status, totals) in &summary.thumbnails_by_status {
                eprintln!(
                    "缩略图 {status}  {} 个文件  {} 字节",
                    totals.files, totals.bytes
                );
            }
            if summary.read_errors > 0 {
                eprintln!("扫描时无法读取 {} 项", summary.read_errors);
            }
            let rows = summary
                .chats
                .iter()
                .take(preview)
                .map(|chat| {
                    let bytes = |kind| chat.by_kind.get(kind).map_or(0, |count| count.bytes);
                    json!({
                        "会话": chat.display_name, "会话ID": chat.username,
                        "类型": if chat.is_group { "群聊" } else { "私聊" },
                        "同名": chat.same_name, "文件数": chat.files, "总字节": chat.bytes,
                        "缩略图": bytes("img_thumb") + bytes("thumb_m"),
                        "视频封面": bytes("video_thumb"), "高清副本": bytes("img_hd"),
                    })
                })
                .collect::<Vec<_>>();
            self.print(
                &rows,
                &[
                    "会话",
                    "会话ID",
                    "类型",
                    "同名",
                    "文件数",
                    "总字节",
                    "缩略图",
                    "视频封面",
                    "高清副本",
                ],
            )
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
        let scope = clean_plan::Scope {
            source: root,
            account_dir: &account_dir,
            data,
            wxid: &account.wxid,
        };
        let quarantine =
            |dir: Option<&Path>| clean::choose_quarantine(root, &account_dir, data, dir);
        let lock = || -> Result<File> {
            let dir = crate::core::paths::private_subdir(
                root,
                data,
                &Path::new("clean-locks").join(&account.wxid),
            )?;
            crate::core::paths::lock_file(&dir, std::ffi::OsStr::new("operations.lock"))
        };
        match cmd {
            CleanCmd::Plan { options, .. } | CleanCmd::Run(options) => {
                let execute = matches!(cmd, CleanCmd::Run(_)) && options.execute;
                ensure!(
                    !options.execute || execute,
                    "请用 clean run 或 clean apply 执行清理"
                );
                let _guard = execute.then(lock).transpose()?;
                if execute {
                    self.ensure_wechat_closed()?;
                }
                let book = contact_book_or_empty(sources);
                let selector = Self::clean_selector(&book, options)?;
                let resource = self.build_resource_index(false, sources);
                let selection = clean::select(
                    &account_dir,
                    &book,
                    &selector,
                    crate::core::paths::now() as i64,
                    resource.as_ref(),
                )?;
                if execute {
                    self.confirm_selection(&selection, options.yes)?;
                    let quarantine = quarantine(options.quarantine_dir.as_deref())?;
                    self.ensure_wechat_closed()?;
                    let batch =
                        clean::create_batch(&quarantine, &account.wxid, &account_dir, &selection)?;
                    drop(selection);
                    return self.print_object(&clean::execute(&account_dir, &batch, options.hash)?);
                }
                let (mode, info) = match cmd {
                    CleanCmd::Plan { save, .. } => (
                        "plan",
                        save.as_ref()
                            .map(|name| clean_plan::save(&scope, name, &selector, &selection))
                            .transpose()?,
                    ),
                    _ => ("dry-run", None),
                };
                self.print_selection(
                    &selection,
                    mode,
                    options.preview,
                    options.details,
                    info.as_ref(),
                )
            }
            CleanCmd::Apply {
                plan,
                execute,
                yes,
                details,
                hash,
                quarantine_dir,
            } => {
                let _guard = execute.then(lock).transpose()?;
                if *execute {
                    self.ensure_wechat_closed()?;
                }
                let book = contact_book_or_empty(sources);
                let resource = self.build_resource_index(false, sources);
                let (info, selection) =
                    clean_plan::revalidate(&scope, plan, &book, resource.as_ref(), *details)?;
                if !execute {
                    return self.print_selection(
                        &selection,
                        "apply-preview",
                        20,
                        *details,
                        Some(&info),
                    );
                }
                if selection.total_files == 0 {
                    return self.print_selection(
                        &selection,
                        "apply-noop",
                        20,
                        *details,
                        Some(&info),
                    );
                }
                let preflight_skips = serde_json::to_value(&selection.summary.skipped_by_reason)?;
                for (reason, counts) in &selection.summary.skipped_by_reason {
                    eprintln!("复核跳过 {reason}  {} 个文件", counts.files);
                }
                self.confirm_selection(&selection, *yes)?;
                let quarantine = quarantine(quarantine_dir.as_deref())?;
                self.ensure_wechat_closed()?;
                let batch =
                    clean::create_batch(&quarantine, &account.wxid, &account_dir, &selection)?;
                drop(selection);
                let mut report =
                    serde_json::to_value(clean::execute(&account_dir, &batch, *hash)?)?;
                report["plan"] = serde_json::to_value(info)?;
                report["preflight_skipped_by_reason"] = preflight_skips;
                self.print_object(&report)
            }
            CleanCmd::Resume {
                batch,
                yes,
                quarantine_dir,
            } => {
                let _guard = lock()?;
                let quarantine = quarantine(quarantine_dir.as_deref())?;
                let dir = clean::batch_path(&quarantine, &account.wxid, batch)?;
                self.confirm_clean(&format!("续跑清理批次 {batch}"), *yes, false)?;
                self.ensure_wechat_closed()?;
                self.print_object(&clean::resume(&account_dir, &dir)?)
            }
            CleanCmd::List { quarantine_dir } => {
                let quarantine = quarantine(quarantine_dir.as_deref())?;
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
            CleanCmd::Restore {
                batch,
                path,
                quarantine_dir,
            } => {
                let _guard = lock()?;
                let quarantine = quarantine(quarantine_dir.as_deref())?;
                let dir = clean::batch_path(&quarantine, &account.wxid, batch)?;
                let result = clean::restore(&dir, path.as_deref())?;
                self.print_object(&result)
            }
            CleanCmd::Verify {
                batch,
                full,
                quarantine_dir,
            } => {
                let quarantine = quarantine(quarantine_dir.as_deref())?;
                let dir = clean::batch_path(&quarantine, &account.wxid, batch)?;
                let result = clean::verify(&dir, *full)?;
                self.print_object(&result)
            }
            CleanCmd::Gc {
                older_than,
                batch,
                force,
                quarantine_dir,
            } => {
                let _guard = force.then(lock).transpose()?;
                let quarantine = quarantine(quarantine_dir.as_deref())?;
                let result = if batch.is_empty() {
                    let days = parse_days(older_than.as_deref().unwrap_or("30d"))?;
                    clean::gc(&quarantine, &account.wxid, days, *force)?
                } else {
                    clean::gc_batches(&quarantine, &account.wxid, batch, *force)?
                };
                self.print_object(&result)?;
                ensure!(
                    result["failed"].as_array().is_none_or(Vec::is_empty),
                    "部分隔离批次未能回收"
                );
                Ok(())
            }
            CleanCmd::ExportFiles {
                chat,
                since,
                until,
                min_size,
                ext,
                out,
                limit,
                preview,
            } => {
                let (since, until) = message::time_range(since.as_deref(), until.as_deref())?;
                let book = contact_book_or_empty(sources);
                let chat = resolve_username(&book, chat)?;
                let resource = chat
                    .as_ref()
                    .and_then(|_| self.build_resource_index(false, sources));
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
                    resource.as_ref(),
                    *preview,
                )?;
                self.print_object(&result)
            }
        }
    }

    fn ensure_wechat_closed(&self) -> Result<()> {
        ensure!(
            !platform::wechat_running(&self.wechat_bin),
            "检测到微信正在运行：清理前请先完全退出微信"
        );
        Ok(())
    }

    fn confirm_selection(&self, selection: &clean::Selection, yes: bool) -> Result<()> {
        ensure!(selection.total_files > 0, "候选为空，无需执行");
        self.confirm_clean(
            &format!(
                "将移动 {} 个文件 / {:.2} GB 到隔离区（可 restore 还原）",
                selection.total_files,
                selection.total_bytes as f64 / 1e9,
            ),
            yes,
            selection.total_bytes > clean::LARGE_BYTES
                || selection.total_files > clean::LARGE_FILES,
        )
    }

    fn confirm_clean(&self, prompt: &str, yes: bool, large: bool) -> Result<()> {
        if self.no_interactive || !io::stdin().is_terminal() || !io::stderr().is_terminal() {
            ensure!(yes, "无交互模式执行清理需要 --yes 确认（{prompt}）");
        } else {
            ensure!(
                dialoguer::Confirm::new()
                    .with_prompt(prompt)
                    .default(false)
                    .interact()?,
                "已取消"
            );
            if large {
                ensure!(
                    dialoguer::Confirm::new()
                        .with_prompt("本次超过大批量阈值，再次确认")
                        .default(false)
                        .interact()?,
                    "已取消"
                );
            }
        }
        Ok(())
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

fn reuse_local_keys(
    sources: &Databases<'_>,
    data: &Path,
    pending: &mut BTreeMap<&str, &Db>,
    timeout: Duration,
) -> Result<()> {
    let start = Instant::now();
    let mut candidates = BTreeMap::new();
    for db in sources.dbs {
        if let Some(key) = sources.store.keys.get(&db.rel_path) {
            ensure!(start.elapsed() < timeout, "本地密钥复用超时");
            if inspect_db_key_status(db, sources.store).is_ok_and(|status| status == Status::Valid)
            {
                candidates.insert(key.bytes()?, key.mode);
            }
        }
    }
    for db in pending.values().copied().collect::<Vec<_>>() {
        for (key, mode) in &candidates {
            ensure!(
                start.elapsed() < timeout,
                "本地密钥复用超时，已验证记录已保存"
            );
            if merge_verified_keys(sources.root, data, sources.wxid, db, key, *mode)? {
                pending.remove(db.rel_path.as_str());
                break;
            }
        }
    }
    Ok(())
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
    chat.as_deref()
        .map(|query| resolve_chat_username(book, query))
        .transpose()
}

fn resolve_chat_username(book: &ContactBook, query: &str) -> Result<String> {
    Ok(book
        .resolve_chat(query)?
        .map_or_else(|| query.to_owned(), |contact| contact.username.clone()))
}

fn known_chat(book: &ContactBook, query: &str) -> Result<String> {
    book.resolve_chat(query)?
        .map(|contact| contact.username.clone())
        .with_context(|| format!("未找到会话：{query}"))
}
