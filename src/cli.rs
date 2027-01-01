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
        emoji, favorite, image_dat, message, message_attachment, session, sns, stats, storage,
        storage_snapshot, voice, watch, wxgf, Databases,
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
#[command(
    version,
    about = "为 AI Agent 打造的微信工具箱。可在本机搜索和导出聊天记录、提取媒体、统计聊天活动和管理磁盘空间。"
)]
pub struct Cli {
    #[arg(skip)]
    response: Option<std::cell::OnceCell<Vec<u8>>>,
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
    pub(crate) json: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// 统计单个会话或全部聊天，输出终端摘要或 JSON
    Report(domain::report::Options),
    /// 统计本机聊天中的公众号文章、视频号作品与直播分享
    #[command(subcommand)]
    Spread(domain::spread::Command),
    /// 汇总转账红包、文件或小程序
    #[command(subcommand)]
    Extras(domain::extras::Command),
    /// 本地分析末条消息和互动量变化
    #[command(subcommand)]
    Relations(domain::relations::Command),
    /// 管理私有消息索引
    #[command(subcommand)]
    Index(crate::core::msg_index::Command),
    /// 提供只读 HTTP API 与实时消息流
    Serve(crate::http_api::Options),
    /// 只读监听新消息，首次默认建立基线
    Watch(watch::Options),
    /// 导出或在本机转写语音
    #[command(subcommand)]
    Voice(voice::Command),
    /// 列出账号与分类统计
    Accounts,
    /// 校验或导入已有密钥
    #[command(subcommand)]
    Keys(Keys),
    /// 检查密钥可用性与初始化路径
    Status(Filter),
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
    /// 离线解密本地图片
    #[command(subcommand)]
    Media(Media),
    /// 查询本机浏览过的朋友圈和互动通知，下载媒体或导出动态
    #[command(subcommand)]
    Sns(Sns),
    /// 汇总未读会话及最近消息
    Unread {
        /// JSON 输出字节预算
        #[arg(long, default_value_t = 262144)]
        max_bytes: usize,
        /// 最多返回 100 个会话
        #[arg(long, default_value_t = 20)]
        limit: usize,
        /// 每个会话最多 20 条
        #[arg(long, default_value_t = 5)]
        messages_per_chat: usize,
        /// 包含隐藏会话
        #[arg(long)]
        include_hidden: bool,
        /// 选择会话的提醒状态
        #[arg(long, value_enum, default_value = "all")]
        scope: session::UnreadScope,
        /// 指定导入数据的通知字段口径，默认按本机数据来源判断
        #[arg(long, value_enum)]
        notification_layout: Option<session::NotificationLayout>,
        /// 附带原始内容
        #[arg(long)]
        raw: bool,
    },
    /// 按时间查询跨会话的新消息
    NewMessages {
        /// JSON 输出字节预算
        #[arg(long, default_value_t = 262144)]
        max_bytes: usize,
        /// 起始时间，支持日期或 Unix 秒
        #[arg(long, allow_hyphen_values = true)]
        since: Option<String>,
        /// 截止时间，支持日期或 Unix 秒
        #[arg(long, allow_hyphen_values = true)]
        until: Option<String>,
        /// 时区偏移，默认本机当前偏移
        #[arg(long, allow_hyphen_values = true)]
        tz: Option<String>,
        /// 跳过的匹配会话数
        #[arg(long, default_value_t = 0)]
        offset: usize,
        /// 回溯小时数
        #[arg(long, default_value_t = 24)]
        hours: u64,
        /// 最多返回 100 个会话
        #[arg(long, default_value_t = 30)]
        limit_chats: usize,
        /// 每个会话最多 100 条
        #[arg(long, default_value_t = 20)]
        messages_per_chat: usize,
        /// 包含隐藏会话
        #[arg(long)]
        include_hidden: bool,
        /// 附带原始内容
        #[arg(long)]
        raw: bool,
    },
    /// 统计会话、发送者、消息类型和小时分布
    Stats {
        /// 会话名称或微信 ID
        #[arg(long)]
        chat: Option<String>,
        /// 起始时间，支持日期或 Unix 秒
        #[arg(long, allow_hyphen_values = true)]
        since: Option<String>,
        /// 截止时间，支持日期或 Unix 秒
        #[arg(long, allow_hyphen_values = true)]
        until: Option<String>,
        /// 无偏移日期或时间使用的固定时区偏移，默认本机当前偏移
        #[arg(long, visible_alias = "timezone", allow_hyphen_values = true)]
        tz: Option<String>,
        /// 排行最多 100 条
        #[arg(long, default_value_t = 10)]
        top: usize,
    },
    /// 查询、搜索或导出微信收藏夹
    #[command(subcommand)]
    Favorites(Favorites),
    /// 查询本地公众号推送并归档、搜索文章正文
    #[command(subcommand, visible_alias = "mp")]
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
        /// 排行条数
        #[arg(long, default_value_t = 50)]
        top: usize,
        /// 仅统计媒体（不读消息库）
        #[arg(long)]
        media_only: bool,
    },
    /// 文件级明细（按组/会话/时间/大小/扩展名过滤）
    Files {
        /// 文件分组，可重复指定
        #[arg(long, value_delimiter = ',', value_enum)]
        kind: Vec<storage::Group>,
        /// 会话名称或微信 ID
        #[arg(long)]
        chat: Option<String>,
        /// 起始时间，支持日期或 Unix 秒
        #[arg(long, allow_hyphen_values = true)]
        since: Option<String>,
        /// 截止时间，支持日期或 Unix 秒
        #[arg(long, allow_hyphen_values = true)]
        until: Option<String>,
        /// 时区偏移，默认本机当前偏移
        #[arg(long, allow_hyphen_values = true)]
        tz: Option<String>,
        /// 最小文件大小（如 100M）
        #[arg(long)]
        min_size: Option<String>,
        /// 最大文件大小，如 100M
        #[arg(long)]
        max_size: Option<String>,
        /// 按扩展名筛选，可重复指定
        #[arg(long, value_delimiter = ',')]
        ext: Vec<String>,
        /// 最多返回的条数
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
        /// 起始快照名称
        #[arg(long)]
        from: Option<String>,
        /// 结束快照名称
        #[arg(long)]
        to: Option<String>,
        /// 排行条数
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
    /// 起始时间，支持日期或 Unix 秒
    #[arg(long, allow_hyphen_values = true)]
    since: Option<String>,
    /// 仅选择严格早于此时间的文件，日期按当天零点解析
    #[arg(long, allow_hyphen_values = true)]
    before: Option<String>,
    /// 时区偏移，默认本机当前偏移
    #[arg(long, allow_hyphen_values = true)]
    tz: Option<String>,
    /// 最小文件大小，如 1M
    #[arg(long)]
    min_size: Option<String>,
    /// 最大文件大小，如 100M
    #[arg(long)]
    max_size: Option<String>,
    /// 按扩展名筛选，可重复指定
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
    /// 人类可读预览的行数
    #[arg(long, default_value_t = 20)]
    preview: usize,
    /// JSON 文件明细条数上限
    #[arg(long, default_value_t = 200)]
    details_limit: usize,
    /// 显示文件明细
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
    Run {
        #[command(flatten)]
        options: CleanOptions,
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
    },
    /// 复核已保存的清单；--execute 才移动文件
    Apply {
        /// 已保存的清单名称
        #[arg(long)]
        plan: String,
        /// 确认执行操作
        #[arg(long, requires = "execute")]
        yes: bool,
        /// 将清单中的文件移入隔离区
        #[arg(long)]
        execute: bool,
        /// 显示文件明细
        #[arg(long)]
        details: bool,
        /// 记录文件的 SHA-256 校验值
        #[arg(long)]
        hash: bool,
        /// 指定隔离区目录
        #[arg(long)]
        quarantine_dir: Option<PathBuf>,
    },
    /// 续跑已中断的隔离批次
    Resume {
        /// 隔离批次编号
        #[arg(long)]
        batch: String,
        /// 确认执行操作
        #[arg(long)]
        yes: bool,
        /// 指定隔离区目录
        #[arg(long)]
        quarantine_dir: Option<PathBuf>,
    },
    /// 查看历史批次
    List {
        /// 指定隔离区目录
        #[arg(long)]
        quarantine_dir: Option<PathBuf>,
    },
    /// 把隔离区文件移回原位
    Restore {
        /// 隔离批次编号
        #[arg(long)]
        batch: String,
        /// 仅还原匹配该相对路径前缀的条目
        #[arg(long)]
        path: Option<String>,
        /// 指定隔离区目录
        #[arg(long)]
        quarantine_dir: Option<PathBuf>,
    },
    /// 对账批次（位置/大小/校验和）
    Verify {
        /// 隔离批次编号
        #[arg(long)]
        batch: String,
        /// 逐文件 sha256 校验（--hash 执行时才有记录）
        #[arg(long)]
        full: bool,
        /// 指定隔离区目录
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
        /// 永久删除选定的隔离批次
        #[arg(long)]
        force: bool,
        /// 指定隔离区目录
        #[arg(long)]
        quarantine_dir: Option<PathBuf>,
    },
    /// 把聊天文件复制归档到微信数据目录之外（不删除）
    ExportFiles {
        /// 会话名称或微信 ID
        #[arg(long)]
        chat: Option<String>,
        /// 起始时间，支持日期或 Unix 秒
        #[arg(long, allow_hyphen_values = true)]
        since: Option<String>,
        /// 截止时间，支持日期或 Unix 秒
        #[arg(long, allow_hyphen_values = true)]
        until: Option<String>,
        /// 时区偏移，默认本机当前偏移
        #[arg(long, allow_hyphen_values = true)]
        tz: Option<String>,
        /// 最小文件大小，如 1M
        #[arg(long)]
        min_size: Option<String>,
        /// 按扩展名筛选，可重复指定
        #[arg(long, value_delimiter = ',')]
        ext: Vec<String>,
        /// 输出路径
        #[arg(long)]
        out: PathBuf,
        /// 查看归属证据和可复制范围
        #[arg(long)]
        preview: bool,
        /// 最多返回的条数
        #[arg(long, default_value_t = 10_000)]
        limit: usize,
    },
}

#[derive(Subcommand)]
enum Contacts {
    /// 列出联系人标签
    Labels,
    /// 查看群公告
    Announcement {
        /// 会话名称或微信 ID
        #[arg(long)]
        chat: Option<String>,
        /// 最多返回的条数
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
    /// 按类型和标签列出联系人
    List {
        /// 联系人类型
        #[arg(long, default_value="all", value_parser=["all","person","group","official"])]
        kind: String,
        /// 按联系人标签筛选
        #[arg(long)]
        label: Option<String>,
        /// 最多返回的条数
        #[arg(long, default_value_t = 50)]
        limit: usize,
        /// 跳过前几条记录
        #[arg(long, default_value_t = 0)]
        offset: usize,
    },
    /// 搜索联系人名称和账号
    Search {
        /// 联系人名称或微信 ID
        query: String,
        /// 最多返回的条数
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// 查看指定联系人的资料
    Detail {
        /// 联系人名称或微信 ID
        query: String,
    },
    /// 列出指定群聊的成员
    Members {
        /// 返回成员数
        #[arg(long, default_value_t = 100)]
        limit: usize,
        /// 跳过成员数
        #[arg(long, default_value_t = 0)]
        offset: usize,
        /// 会话名称或微信 ID
        #[arg(long)]
        chat: String,
    },
}

#[derive(Subcommand)]
enum Sessions {
    /// 按最近活动时间列出会话
    List {
        /// 最多返回的条数
        #[arg(long, default_value_t = 20)]
        limit: usize,
        /// 跳过前几条记录
        #[arg(long, default_value_t = 0)]
        offset: usize,
        /// 包含隐藏会话
        #[arg(long)]
        include_hidden: bool,
    },
}

#[derive(Args)]
struct TimeRange {
    /// 起始时间（含），支持日期、时间或 Unix 秒
    #[arg(long, allow_hyphen_values = true)]
    since: Option<String>,
    /// 截止时间（含），仅填日期时包含当天
    #[arg(long, allow_hyphen_values = true)]
    until: Option<String>,
    /// 无偏移日期或时间使用的固定时区偏移，默认本机当前偏移
    #[arg(long, visible_alias = "timezone", allow_hyphen_values = true)]
    tz: Option<String>,
}

#[derive(Args)]
struct MessageRange {
    #[command(flatten)]
    time: TimeRange,
    /// 附带原始内容
    #[arg(long)]
    raw: bool,
}
impl std::ops::Deref for MessageRange {
    type Target = TimeRange;
    fn deref(&self) -> &TimeRange {
        &self.time
    }
}

#[derive(Args)]
struct FavoriteFilter {
    /// 收藏类型
    #[arg(long, default_value="all", value_parser=["all","text","image","voice","video","link","article","file","location","playlist","video_channel","other"])]
    kind: String,
    #[command(flatten)]
    range: MessageRange,
}

#[derive(Subcommand)]
enum Favorites {
    /// 按类型和时间列出收藏
    List {
        #[command(flatten)]
        filter: FavoriteFilter,
        /// 最多返回的条数
        #[arg(long, default_value_t = 30)]
        limit: usize,
        /// 跳过前几条记录
        #[arg(long, default_value_t = 0)]
        offset: usize,
    },
    /// 按关键词搜索收藏
    Search {
        /// 搜索关键词
        keyword: String,
        #[command(flatten)]
        filter: FavoriteFilter,
        /// 最多返回的条数
        #[arg(long, default_value_t = 30)]
        limit: usize,
        /// 跳过条数
        #[arg(long, default_value_t = 0)]
        offset: usize,
    },
    /// 导出收藏记录
    Export {
        #[command(flatten)]
        filter: FavoriteFilter,
        /// 导出格式
        #[arg(long, value_parser=["md","jsonl"])]
        format: String,
        /// 输出路径
        #[arg(long)]
        out: PathBuf,
        /// 最多返回的条数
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
    /// 收到推送的起始时间（日期或含时区的 RFC 3339）
    #[arg(long, allow_hyphen_values = true)]
    since: Option<String>,
    /// 收到推送的结束时间（日期或含时区的 RFC 3339）
    #[arg(long, allow_hyphen_values = true)]
    until: Option<String>,
    /// 时区偏移，默认本机当前偏移
    #[arg(long, allow_hyphen_values = true)]
    tz: Option<String>,
    /// 最大文章条数，查询默认 50，导出默认全部
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..=10_000))]
    limit: Option<u32>,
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
        /// 导出格式
        #[arg(long, value_parser = ["md", "jsonl"])]
        format: String,
        /// 输出路径
        #[arg(long)]
        out: PathBuf,
    },
    /// 检查本地推送分片的可读状态和覆盖范围
    Status,
    /// 汇总本机收到过推送的公众号
    Accounts(ArticleFilter),
    /// 分页读取尚未由此命令返回的推送
    New {
        /// 最多返回的条数
        #[arg(long, default_value_t = 50, value_parser = clap::value_parser!(u32).range(1..=10_000))]
        limit: u32,
        /// 预览结果，不更新已查询记录
        #[arg(long)]
        peek: bool,
    },
    /// 联网归档用户指定的公众号文章
    Fetch {
        /// 文章链接，可重复指定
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
        /// 搜索关键词
        keyword: String,
        /// 最多返回的条数
        #[arg(long, default_value_t = 50, value_parser = clap::value_parser!(u32).range(1..=10_000))]
        limit: u32,
    },
    /// 将已归档文章和本地媒体复制为可搬移目录
    ExportArchive {
        /// 归档文章编号，可重复指定
        #[arg(long, required = true)]
        id: Vec<String>,
        /// 输出路径
        #[arg(long)]
        out: PathBuf,
    },
    /// 查看归档正文、媒体和元数据的占用
    Usage,
}

#[derive(Subcommand)]
enum Sns {
    /// 联网从微信 CDN 下载指定动态的图片和 MP4，遇到加密内容自动用 ISAAC-64 解密后保存
    Media {
        /// 动态 ID，取自 sns list 或 sns search 的 feed_id
        #[arg(long)]
        feed_id: u64,
        /// 微信数据目录外的媒体保存目录
        #[arg(long)]
        out: PathBuf,
        /// 优先下载缩略图，无缩略图时回退到原媒体
        #[arg(long)]
        thumb: bool,
        /// 允许覆盖同名媒体文件
        #[arg(long)]
        overwrite: bool,
    },
    /// 按时间倒序列出动态
    List(SnsFilter),
    /// 搜索正文、链接和媒体说明
    Search {
        /// 匹配正文、链接或媒体说明的关键词
        keyword: String,
        #[command(flatten)]
        filter: SnsFilter,
    },
    /// 列出本地互动通知
    Notifications {
        /// 附带脱敏通知正文
        #[arg(long)]
        raw: bool,
        /// 通知类型，支持全部、点赞或评论
        #[arg(long, default_value="all", value_parser=["all","like","comment"])]
        kind: String,
        #[command(flatten)]
        range: TimeRange,
        /// 最多返回的通知条数
        #[arg(long, default_value_t = 50)]
        limit: usize,
        /// 跳过的通知条数
        #[arg(long, default_value_t = 0)]
        offset: usize,
    },
    /// 导出动态到微信目录外
    Export {
        /// 按发布者微信 ID 或联系人名称筛选
        #[arg(long)]
        user: Option<String>,
        #[command(flatten)]
        range: MessageRange,
        /// 导出格式，只有 JSONL 会保留 --raw 指定的原始 XML
        #[arg(long,value_parser=["md","html","jsonl"])]
        format: String,
        /// 联网从微信 CDN 下载图片和 MP4，遇到加密内容自动用 ISAAC-64 解密后保存到同名 _media 目录
        #[arg(long)]
        media: bool,
        /// 配合 --media 优先下载缩略图，无缩略图时回退到原媒体
        #[arg(long, requires = "media")]
        thumb: bool,
        /// 附带本机通知缓存中的互动，HTML 默认包含
        #[arg(long)]
        with_comments: bool,
        /// 微信数据目录外的导出文件路径，默认覆盖同名文件，不接受 --overwrite
        #[arg(long)]
        out: PathBuf,
        /// 最多导出的动态条数，默认全部
        #[arg(long)]
        limit: Option<usize>,
    },
}

#[derive(Args)]
struct SnsFilter {
    /// 按发布者微信 ID 或联系人名称筛选
    #[arg(long)]
    user: Option<String>,
    #[command(flatten)]
    range: MessageRange,
    /// 最多返回的动态条数
    #[arg(long, default_value_t = 30)]
    limit: usize,
    /// 跳过的动态条数
    #[arg(long, default_value_t = 0)]
    offset: usize,
    /// 附带能按动态 ID 关联的本地互动通知
    #[arg(long)]
    with_comments: bool,
}

#[derive(Subcommand)]
enum MediaKey {
    /// 从本地 kvcomm 派生当前账号的 V2 图片密钥，验证后保存
    Derive {
        /// 用于校验的 V2 图片路径，省略时自动查找
        #[arg(long, value_name = "V2_DAT")]
        sample: Option<PathBuf>,
    },
    /// 使用本地 V2 图片校验后保存密钥，推荐用 WXKIT_IMAGE_AES_KEY
    Set {
        /// 用于校验密钥的本地 V2 图片路径
        #[arg(long, value_name = "V2_DAT")]
        sample: PathBuf,
        /// V2 图片密钥（16 字节 ASCII 或 32 位十六进制）
        #[arg(long, value_name = "KEY", allow_hyphen_values = true)]
        aes_key: Option<String>,
        /// 图片 XOR 密钥（两位十六进制）
        #[arg(long, value_name = "HEX")]
        xor_key: Option<String>,
    },
    /// 查看保存及校验状态
    Status {
        /// 用当前账号的 V2 文件实测保存的密钥
        #[arg(long)]
        sample: Option<PathBuf>,
    },
    /// 删除当前账号的图片密钥
    Clear,
}

#[derive(Subcommand)]
enum Media {
    /// 离线管理当前账号的 V2 图片密钥
    #[command(subcommand)]
    Key(MediaKey),
    /// 解密单张图片或目录中的 .dat 和无扩展名 V1/V2 图片
    Decrypt {
        /// 单张图片路径或递归扫描的目录
        #[arg(long = "in")]
        input: PathBuf,
        /// 微信数据目录外的目标路径，单图指定文件，批量指定目录
        #[arg(long)]
        out: PathBuf,
        /// V2 图片密钥，也可用 WXKIT_IMAGE_AES_KEY
        #[arg(long, value_name = "KEY", allow_hyphen_values = true)]
        aes_key: Option<String>,
        /// 手动覆盖 XOR 密钥
        #[arg(long, value_name = "HEX_BYTE")]
        xor_key: Option<String>,
        /// WXGF/HEVC 图片处理模式（auto 优先调用 ffmpeg 转码，无解码器时保留原始 wxgf）
        #[arg(long, value_enum, default_value_t = wxgf::Mode::Auto)]
        wxgf: wxgf::Mode,
        /// 自定义 WXGF/HEVC 解码命令，使用 {input} 和 {output} 占位符
        #[arg(long)]
        decoder_cmd: Option<String>,
        /// 允许覆盖已存在的目标图片
        #[arg(long)]
        overwrite: bool,
    },
}

#[derive(Subcommand)]
enum Messages {
    /// 检查消息分片首页。指定会话或 --deep 时读取快照并统计消息
    Status {
        /// 会话名称或微信 ID，自动启用深查
        #[arg(long)]
        chat: Option<String>,
        /// 读取所有消息分片并检查消息表
        #[arg(long)]
        deep: bool,
    },
    /// 按时间列出指定会话的消息
    List {
        /// 展开全部转发子消息（默认预览前三条）
        #[arg(long)]
        expand_forwarded: bool,
        /// 会话名称或微信 ID
        #[arg(long)]
        chat: String,
        #[command(flatten)]
        range: MessageRange,
        /// 最多返回 500 条，超过时按上限截取
        #[arg(long, default_value_t = 50)]
        limit: usize,
        /// 跳过的消息条数
        #[arg(long, default_value_t = 0)]
        offset: usize,
        /// 按时间倒序返回消息
        #[arg(long)]
        desc: bool,
        /// 消息类型，可重复指定
        #[arg(long = "type", value_enum)]
        kinds: Vec<message::Kind>,
    },
    /// 按关键词、消息类型或发言人搜索消息
    Search {
        /// JSON 输出字节预算
        #[arg(long, default_value_t = 262144)]
        max_bytes: usize,
        /// 展开全部转发子消息
        #[arg(long)]
        expand_forwarded: bool,
        /// 仅检索可见正文，排除元数据、XML 和链接地址
        #[arg(long)]
        content_only: bool,
        /// 跳过全文索引，直接扫描分片
        #[arg(long)]
        no_index: bool,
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
        /// 最多返回 500 条，超过时按上限截取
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
        /// 仅从此分片定位锚点，前后文跨分片合并
        #[arg(long)]
        source_shard: Option<String>,
        #[command(flatten)]
        target: MessageTarget,
        /// 取值范围 0 到 100
        #[arg(long, default_value_t = 5, value_parser = clap::value_parser!(u32).range(0..=100))]
        before: u32,
        /// 取值范围 0 到 100
        #[arg(long, default_value_t = 5, value_parser = clap::value_parser!(u32).range(0..=100))]
        after: u32,
        /// 附带原始消息内容
        #[arg(long)]
        raw: bool,
    },
    /// 汇总撤回通知及前后文，默认复用已有索引，无索引时直扫，无法恢复原文
    Revoked {
        /// 直接扫描消息分片，不使用索引
        #[arg(long)]
        no_index: bool,
        /// 索引不存在时也建立本地索引
        #[arg(long, conflicts_with = "no_index")]
        use_index: bool,
        /// JSON 返回 notices 和 skipped_shards
        #[arg(long)]
        with_meta: bool,
        #[command(flatten)]
        range: TimeRange,
        /// 限定会话，可重复指定
        #[arg(long)]
        chat: Vec<String>,
        /// 最多返回 100 条，超过时按上限截取
        #[arg(long, default_value_t = 20)]
        limit: usize,
        /// 每条撤回通知前的消息条数
        #[arg(long, default_value_t = 5)]
        before: usize,
        /// 每条撤回通知后的消息条数
        #[arg(long, default_value_t = 3)]
        after: usize,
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
        /// 将选中的图片解密到目标文件
        #[arg(long, requires_all=["file","out"])]
        decrypt: bool,
        /// V2 图片密钥，也可用 WXKIT_IMAGE_AES_KEY
        #[arg(
            long,
            requires = "decrypt",
            value_name = "KEY",
            allow_hyphen_values = true
        )]
        aes_key: Option<String>,
        /// 图片 XOR 密钥（两位十六进制）
        #[arg(long, requires = "decrypt", value_name = "HEX_BYTE")]
        xor_key: Option<String>,
        /// WXGF/HEVC 图片处理模式（auto 优先调用 ffmpeg 转码，无解码器时保留原始 wxgf）
        #[arg(
            long,
            requires = "decrypt",
            value_enum,
            default_value_t = wxgf::Mode::Auto
        )]
        wxgf: wxgf::Mode,
        /// 自定义 WXGF/HEVC 解码命令，使用 {input} 和 {output} 占位符
        #[arg(long, requires = "decrypt")]
        decoder_cmd: Option<String>,
    },
    /// 导出单个会话的聊天记录
    Export {
        /// 会话名称或微信 ID
        #[arg(long)]
        chat: String,
        #[command(flatten)]
        options: message::export::Options,
        /// 导出格式，HTML 仅支持全量导出
        #[arg(long, value_parser=["md","jsonl","txt","html"])]
        format: String,
        /// 微信数据目录外的目标文件路径
        #[arg(long)]
        out: PathBuf,
        #[command(flatten)]
        range: MessageRange,
        /// 本次最多导出的消息条数，默认全部
        #[arg(long)]
        limit: Option<usize>,
    },
}

#[derive(Args)]
#[group(skip)]
struct MessageIds {
    /// 服务器消息 ID，与 --local-id 二选一
    #[arg(
        long,
        required_unless_present = "local_id",
        conflicts_with = "local_id",
        allow_negative_numbers = true
    )]
    server_id: Option<i64>,
    /// 本地消息 ID，与 --server-id 二选一
    #[arg(
        long,
        required_unless_present = "server_id",
        allow_negative_numbers = true
    )]
    local_id: Option<i64>,
}

#[derive(Args)]
struct MessageTarget {
    /// 消息所在的会话名称或微信 ID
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
    /// 提取表情下载地址
    Urls {
        /// 输出路径
        #[arg(long)]
        out: Option<PathBuf>,
        /// 在终端打印表情地址
        #[arg(long)]
        print: bool,
    },
    /// 下载并保存表情文件
    Export(EmojiExport),
    /// 按 MD5 提取本账号的表情，默认仅查本地缓存
    Extract {
        /// 32 位十六进制，支持逗号分隔或重复指定
        #[arg(long, required = true, value_delimiter = ',', value_name = "MD5[,MD5...]", value_parser = emoji::parse_md5)]
        md5: Vec<String>,
        /// 微信数据目录外的输出目录
        #[arg(long, value_name = "DIR")]
        out_dir: PathBuf,
        /// 本地没有可用原图时从微信官方图床下载，失败再用缩略图
        #[arg(long)]
        download: bool,
        /// 单个表情的最大字节数
        #[arg(long, default_value_t = 5 * 1024 * 1024, value_parser = clap::value_parser!(u64).range(1..))]
        max_bytes: u64,
    },
}

#[derive(Args)]
struct EmojiExport {
    /// 表情地址列表文件
    #[arg(long)]
    urls_file: Option<PathBuf>,
    /// 表情保存目录
    #[arg(long)]
    out_dir: Option<PathBuf>,
    /// 每组保存的表情数量
    #[arg(long, default_value_t = 50)]
    group_size: usize,
    /// 全部保存到同一目录
    #[arg(long)]
    flat: bool,
    /// 并发下载数
    #[arg(long, default_value_t = 6)]
    concurrency: usize,
    /// 跳过已存在的文件
    #[arg(long)]
    skip_existing: bool,
    /// 单次请求超时秒数
    #[arg(long, default_value_t = 30)]
    http_timeout: u64,
}

#[derive(Args)]
struct Filter {
    /// 选择数据库类别
    #[arg(long, value_enum, default_value = "all")]
    scope: Scope,
    /// 显式选择 db_storage 内的相对路径，优先于 scope
    #[arg(long)]
    db: Option<String>,
}

#[derive(Subcommand)]
enum Keys {
    /// 离线复用当前账号的有效密钥，等同于 sync --reuse-local
    #[command(long_flag = "reuse-local")]
    ReuseLocal(Filter),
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
        /// 数据库相对路径
        #[arg(long)]
        db: String,
    },
    /// 导出包含已提交 WAL 的明文快照
    Decrypt {
        /// 数据库相对路径
        #[arg(long)]
        db: String,
        /// 输出路径
        #[arg(long)]
        out: PathBuf,
    },
}

#[derive(Debug)]
pub(crate) struct InvalidArgument(anyhow::Error);

impl std::fmt::Display for InvalidArgument {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:#}", self.0)
    }
}

#[derive(Debug)]
pub(crate) struct NotFound(pub &'static str);
impl std::fmt::Display for NotFound {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

pub(crate) fn invalid_argument(error: anyhow::Error) -> anyhow::Error {
    if error.is::<NotFound>() {
        return error;
    }
    anyhow::Error::msg(InvalidArgument(error))
}

impl Cli {
    pub(crate) fn http_json(mut self, root: Option<&Path>, wxid: Option<&str>) -> Result<Vec<u8>> {
        self.wechat_data_dir = root.map(Path::to_owned);
        self.wxid = wxid.map(str::to_owned);
        self.json = true;
        self.no_interactive = true;
        self.response = Some(Default::default());
        self.run()?;
        self.response
            .and_then(|cell| cell.into_inner())
            .context("无查询结果")
    }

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
        if let Command::Messages(Messages::Export {
            format, options, ..
        }) = &self.command
        {
            options.validate(format)?;
        }
        if let Command::Serve(options) = &self.command {
            return crate::http_api::serve(
                options,
                self.wechat_data_dir.as_deref(),
                self.wxid.clone(),
            );
        }
        if let Command::Media(Media::Decrypt {
            input,
            out,
            aes_key,
            xor_key,
            wxgf,
            decoder_cmd,
            overwrite,
        }) = &self.command
        {
            let root = match &self.wechat_data_dir {
                Some(root) => root.clone(),
                None => {
                    let home = home()?;
                    platform::default_data_root(&home)
                        .unwrap_or_else(|_| home.join("Documents/xwechat_files"))
                }
            };
            let unique = if self.wxid.is_none() {
                accounts::discover(&root)
                    .ok()
                    .and_then(|mut list| (list.len() == 1).then(|| list.remove(0).wxid))
            } else {
                None
            };
            let (data, _) = platform::storage(&home()?);
            let keys = image_dat::Keys::resolve(
                &root,
                &data,
                self.wxid.as_deref().or(unique.as_deref()),
                aes_key.as_deref(),
                xor_key.as_deref(),
            )?;
            let wxgf_opts = wxgf::TranscodeOptions {
                mode: *wxgf,
                decoder_cmd: decoder_cmd.as_deref(),
                prefer_png: false,
            };
            let rows = image_dat::export(&root, input, out, &keys, *overwrite, &wxgf_opts)?;
            return self.print_rows(
                &rows,
                &[
                    "input",
                    "path",
                    "format",
                    "image_type",
                    "bytes",
                    "read_errors",
                ],
            );
        }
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
            ensure!(
                !accounts.is_empty(),
                "指定账号不存在，请用 wxkit accounts 查看可选账号，再传 --wxid"
            );
        }
        if matches!(self.command, Command::Accounts) {
            let mut rows = Vec::new();
            for account in accounts {
                let dbs = account.scan()?;
                let mut counts: BTreeMap<_, usize> = [
                    "contact", "session", "message", "emoticon", "favorite", "sns", "other",
                ]
                .into_iter()
                .map(|c| (c, 0))
                .collect();
                for db in &dbs {
                    *counts.get_mut(db.category).unwrap() += 1;
                }
                let shards = message_shard_count(&dbs);
                let latest = dbs
                    .iter()
                    .map(|db| db.mtime_secs.max(db.wal_mtime_secs.unwrap_or_default()))
                    .max();
                rows.push(
                    json!({"wxid":account.wxid, "total":dbs.len(), "categories":counts,
                    "message_shards":shards,"last_db_change":latest}),
                );
            }
            return self.print(
                &rows,
                &[
                    "wxid",
                    "total",
                    "message_shards",
                    "last_db_change",
                    "categories",
                ],
            );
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
                "有多个账号，请先运行 wxkit accounts 查看账号和消息分片数，再用 --wxid 指定账号"
            );
            let choices = accounts
                .iter()
                .map(|account| match account.scan() {
                    Ok(dbs) => format!(
                        "{}（{} 个消息分片）",
                        account.wxid,
                        message_shard_count(&dbs)
                    ),
                    Err(_) => format!("{}（无法扫描数据库）", account.wxid),
                })
                .collect::<Vec<_>>();
            dialoguer::Select::new()
                .with_prompt("选择账号")
                .items(&choices)
                .default(0)
                .interact()?
        };
        let account = &accounts[index];
        let (data, cache_dir) = platform::storage(&home()?);
        if let Command::Media(Media::Key(action)) = &self.command {
            let status = match action {
                MediaKey::Derive { sample } => {
                    image_dat::derive_key(&root, &data, &account.wxid, sample.as_deref())?
                }
                MediaKey::Set {
                    sample,
                    aes_key,
                    xor_key,
                } => image_dat::set_key(
                    &root,
                    &data,
                    &account.wxid,
                    sample,
                    image_dat::Keys::parse(aes_key.as_deref(), xor_key.as_deref())?,
                )?,
                _ => image_dat::key_status(
                    &root,
                    &data,
                    &account.wxid,
                    matches!(action, MediaKey::Clear),
                    if let MediaKey::Status { sample } = action {
                        sample.as_deref()
                    } else {
                        None
                    },
                )?,
            };
            if self.json {
                return self.print_object(&status);
            }
            let label = if !status.saved {
                "未保存"
            } else if status.sample_verified == Some(true) {
                "已保存，样本验证通过"
            } else if status.sample_verified == Some(false) {
                "样本验证失败"
            } else if status.record_integrity_ok {
                "本地记录完整，未验证样本"
            } else {
                "记录损坏，请重新校验"
            };
            println!("图片密钥  {label}");
            if let Some(time) = status.updated_at {
                if let Ok(date) = time::OffsetDateTime::from_unix_timestamp(time as i64) {
                    println!(
                        "更新时间  {} UTC",
                        date.format(&time::macros::format_description!(
                            "[year]-[month]-[day] [hour]:[minute]:[second]"
                        ))?
                    );
                }
            }
            return Ok(());
        }
        let dbs = account.scan()?;
        let store = Store::load(&data, &account.wxid)?;
        let sources = Databases {
            root: &root,
            cache: &cache_dir,
            wxid: &account.wxid,
            dbs: &dbs,
            store: &store,
        };
        match &self.command {
            Command::Serve(_) | Command::Accounts | Command::Media(_) => unreachable!(),
            Command::Mcp => unreachable!("MCP 服务器已在 run() 开头处理"),
            Command::Contacts(cmd) => {
                let book = if matches!(cmd, Contacts::Search { .. }) {
                    contact_book_or_empty(&sources)
                } else {
                    sources
                        .read(contact::DB, ContactBook::load)?
                        .with_titles(&sources)
                };
                let fields = &[
                    "username",
                    "display_name",
                    "remark",
                    "nick_name",
                    "alias",
                    "kind",
                    "is_group",
                    "member_count",
                    "group_display_name",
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
                    Contacts::Announcement { chat, limit } => sources.read(contact::DB, |db| {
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
                    }),
                    Contacts::Search { query, limit } => {
                        let hits = book.search(query, *limit);
                        if !book.readable && hits.is_empty() {
                            return Err(invalid_argument(anyhow::Error::msg(ChatFailure {
                                readable: false,
                            })));
                        }
                        self.print_rows(&hits, fields)
                    }
                    Contacts::Detail { query } => sources.read(contact::DB, |db| {
                        self.print_object(&contact::detail(db, &book, query)?)
                    }),
                    Contacts::Members {
                        chat,
                        limit,
                        offset,
                    } => {
                        let room = book.resolve_chat(chat)?.context("未找到群聊")?;
                        let members = book.group_members(&room.username)?;
                        let start = (*offset).min(members.len());
                        let end = start.saturating_add(*limit).min(members.len());
                        if self.json {
                            return self.print_object(&json!({"members":&members[start..end],"total_members":members.len(),"returned":end-start,"offset":offset,"has_more":end<members.len()}));
                        }
                        self.print_rows(&members[start..end], fields)
                    }
                }
            }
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
            Command::Report(opts) => self.summary(&domain::report::run(&sources, opts)?),
            Command::Spread(cmd) => self.summary(&domain::spread::run(&sources, cmd)?),
            Command::Extras(cmd) => self.summary(&domain::extras::run(&sources, cmd)?),
            Command::Relations(cmd) => self.summary(&domain::relations::run(
                &sources,
                cmd,
                self.notification_layout(None),
            )?),
            Command::Index(cmd) => self.summary(&crate::core::msg_index::run(&sources, cmd)?),
            Command::Messages(cmd) => self.messages(account, &sources, &data, cmd),
            Command::Watch(options) => watch::run(account, &sources, &data, options),
            Command::Voice(voice::Command::Status) => self.print_object(&voice::status(&sources)),
            Command::Voice(cmd) => {
                let username =
                    resolve_chat_username(&sources, &contact_book_or_empty(&sources), cmd.chat())?;
                let (rows, skipped) = cmd.run(&sources, &data, &username)?;
                if cmd.batch() {
                    let failed = rows.iter().filter(|r| r["status"] == "failed").count();
                    let omitted = rows.iter().filter(|r| r["status"] == "skipped").count();
                    return self.print_object(&json!({"total":rows.len(),"succeeded":rows.len()-failed-omitted,"failed":failed,"skipped":omitted,"items":rows,"skipped_databases":skipped}));
                }
                if !skipped.is_empty() {
                    if self.json {
                        return self
                            .print_object(&json!({"voices":rows,"skipped_databases":skipped}));
                    }
                    eprintln!("已跳过不可读分片：{}", skipped.join(", "));
                }
                self.print(
                    &rows,
                    &["local_id", "server_id", "format", "path", "text", "cached"],
                )
            }
            Command::Sns(cmd) => self.sns(&sources, cmd),
            Command::Unread {
                max_bytes: _,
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
                capped_limit(*limit, 100),
                capped_option("--messages-per-chat", *messages_per_chat, 20),
                *raw,
                self.notification_layout(*notification_layout),
            )?),
            Command::NewMessages {
                max_bytes: _,
                since,
                until,
                tz,
                offset,
                hours,
                limit_chats,
                messages_per_chat,
                include_hidden,
                raw,
            } => {
                let (since, until) = message::time_range_in_offset(
                    since.as_deref(),
                    until.as_deref(),
                    tz.as_deref(),
                )?;
                let since = since.unwrap_or_else(|| {
                    let seconds = until
                        .map(i128::from)
                        .unwrap_or_else(|| i128::from(crate::core::paths::now()))
                        - i128::from(*hours) * 3600;
                    i64::try_from(seconds).unwrap_or(i64::MIN)
                });
                let mut value = session::feed(
                    &sources,
                    &contact_book_or_empty(&sources),
                    session::Feed::Since {
                        since,
                        until,
                        offset: *offset,
                    },
                    *include_hidden,
                    capped_option("--limit-chats", *limit_chats, 100),
                    capped_option("--messages-per-chat", *messages_per_chat, 100),
                    *raw,
                    self.notification_layout(None),
                )?;
                value["tz"] = json!(message::timezone(tz.as_deref())?);
                self.print_object(&value)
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
                    capped_option("--top", *top, 100),
                    tz.as_deref(),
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
                    if let Some(path) = out {
                        return self.print_object(&json!({"out":path,"total_urls":urls.len(),"sample_urls":&urls[..urls.len().min(10)]}));
                    }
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
            Command::Emoji(Emoji::Extract {
                md5,
                out_dir,
                download,
                max_bytes,
            }) => {
                let result = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()?
                    .block_on(emoji::extract(
                        &sources, &data, md5, out_dir, *download, *max_bytes,
                    ))?;
                self.print_object(&result)
            }
            Command::Status(filter)
            | Command::Keys(Keys::Status(filter))
            | Command::Db(Database::List(filter)) => {
                let list = matches!(self.command, Command::Db(_));
                let mut missing = 0usize;
                let mut incomplete = 0usize;
                let mut rows = Vec::new();
                for db in accounts::select(&dbs, filter.scope, filter.db.as_deref())? {
                    let mut row = if list {
                        serde_json::to_value(db)?
                    } else {
                        json!({"rel_path":db.rel_path})
                    };
                    row["status"] = match inspect_db_key_status(db, &store) {
                        Ok(status) => {
                            missing +=
                                usize::from(matches!(status, Status::Missing | Status::Stale));
                            json!(status)
                        }
                        Err(e)
                            if e.downcast_ref::<io::Error>()
                                .is_some_and(|err| err.kind() == io::ErrorKind::UnexpectedEof) =>
                        {
                            incomplete += 1;
                            json!("incomplete_header")
                        }
                        Err(e) => return Err(e),
                    };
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
                    let (state, hint) = if incomplete > 0 {
                        (
                            "incomplete_header",
                            "有数据库不足一页，无法检查密钥。请核对数据库文件和查询范围。",
                        )
                    } else {
                        key_state(&sources, rows.len(), missing)?
                    };
                    if matches!(self.command, Command::Status(_)) {
                        return self.print_object(&json!({
                            "wxid": account.wxid, "key_state": state, "next_step": hint,
                            "databases": rows,
                            "coverage": {
                                "total": rows.len(), "readable": rows.len() - missing - incomplete,
                                "missing_or_stale": missing, "incomplete_header": incomplete
                            }
                        }));
                    }
                    for row in &mut rows {
                        row["key_state"] = json!(state);
                        row["next_step"] = json!(hint);
                    }
                    self.print(&rows, &["rel_path", "status", "key_state", "next_step"])
                }
            }
            Command::Keys(action) => {
                let (filter, from, reuse_local, force, timeout) = match action {
                    Keys::Sync {
                        filter,
                        from,
                        reuse_local,
                        force,
                        timeout,
                    } => (filter, from.as_ref(), *reuse_local, *force, *timeout),
                    Keys::ReuseLocal(filter) => (filter, None, true, false, 180),
                    Keys::Status(_) => unreachable!(),
                };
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
                    if let Some(input) = from {
                        let before = pending.len();
                        import_keys(
                            &root,
                            &data,
                            account,
                            &mut pending,
                            input,
                            Duration::from_secs(timeout),
                        )?;
                        captured = before - pending.len();
                    } else if reuse_local {
                        let before = pending.len();
                        reuse_local_keys(
                            &sources,
                            &data,
                            &mut pending,
                            Duration::from_secs(timeout),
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
                                timeout: Duration::from_secs(timeout),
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
                let refreshed = Store::load(&data, &account.wxid)?;
                let (state, hint) = key_state(
                    &Databases {
                        store: &refreshed,
                        ..sources
                    },
                    targets.len(),
                    pending.len(),
                )?;
                let hint = if from.is_none() && !reuse_local {
                    sync_next_step(captured, pending.len(), hint)
                } else {
                    hint
                };
                self.print(
                    &[json!({"key_state":state,"next_step":hint,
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
                        "key_state",
                        "next_step",
                        "pending",
                        "timed_out",
                        "log_file",
                    ],
                )?;
                ensure!(
                    pending.is_empty(),
                    "仍有 {} 个数据库缺少可验证的密钥。{hint}",
                    pending.len()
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

    fn sns(&self, dbs: &Databases<'_>, cmd: &Sns) -> Result<()> {
        let unrestricted = TimeRange {
            since: None,
            until: None,
            tz: None,
        };
        let (range, limit, offset, raw) = match cmd {
            Sns::Media { out, .. } => {
                platform::media_output(dbs.root, out)?;
                (&unrestricted, 1, 0, false)
            }
            Sns::Notifications {
                range,
                limit,
                offset,
                ..
            } => (range, *limit, *offset, false),
            Sns::List(f) | Sns::Search { filter: f, .. } => {
                (&f.range.time, f.limit, f.offset, f.range.raw)
            }
            Sns::Export {
                range, limit, out, ..
            } => {
                platform::media_output(dbs.root, out)?;
                (&range.time, limit.unwrap_or(usize::MAX), 0, range.raw)
            }
        };
        let (since, until) = message::time_range_in_offset(
            range.since.as_deref(),
            range.until.as_deref(),
            range.tz.as_deref(),
        )?;
        let output = |items: Value, summary: &sns::Timeline| -> Result<()> {
            let mtime = dbs
                .dbs
                .iter()
                .find(|d| d.rel_path == sns::DB)
                .map(|d| d.mtime_secs);
            self.print_object(&json!({"items":items,"since":since,"until":until,"tz":message::timezone(range.tz.as_deref())?,
            "cache_status":{"sns_db_mtime":mtime,"latest_feed_time":summary.latest,"xml_error_count":summary.xml_errors,"skipped_notification_tables":summary.skipped_notification_tables,"freshness_note":"仅覆盖桌面微信已浏览的缓存，可能缺少最新动态及互动。"}}))
        };
        let page = sns::Page {
            feed_id: match cmd {
                Sns::Media { feed_id, .. } => Some(*feed_id),
                _ => None,
            },
            since,
            until,
            offset,
            limit,
        };
        if let Sns::Notifications { kind, raw, .. } = cmd {
            let mut summary = sns::Timeline::default();
            let rows = dbs.read(sns::DB, |db| {
                if self.json && domain::has_table(db, "SnsTimeLine")? {
                    summary = sns::list(
                        db,
                        &ContactBook::default(),
                        &sns::Page {
                            limit: 0,
                            offset: 0,
                            ..page
                        },
                        None,
                        None,
                        false,
                        false,
                    )?;
                }
                sns::notifications(
                    db,
                    &page,
                    kind,
                    *raw,
                    &mut summary.skipped_notification_tables,
                )
            });
            let rows = match rows {
                Err(_) if limit == 0 => vec![],
                other => other?,
            };
            if self.json {
                return output(serde_json::to_value(rows)?, &summary);
            }
            return self.print_rows(
                &rows,
                &[
                    "create_time",
                    "kind",
                    "feed_id_u64",
                    "from_nickname",
                    "to_nickname",
                    "content",
                ],
            );
        }
        let (user, keyword, comments) = match cmd {
            Sns::List(f) => (f.user.as_deref(), None, f.with_comments),
            Sns::Search { keyword, filter: f } => {
                ensure!(!keyword.trim().is_empty(), "关键词不能为空");
                (f.user.as_deref(), Some(keyword.as_str()), f.with_comments)
            }
            Sns::Export {
                user,
                with_comments,
                format,
                ..
            } => (user.as_deref(), None, *with_comments || format == "html"),
            Sns::Media { .. } => (None, None, false),
            Sns::Notifications { .. } => unreachable!(),
        };
        let book = contact_book_or_empty(dbs);
        let result = dbs.read(sns::DB, |db| {
            sns::list(db, &book, &page, user, keyword, raw, comments)
        });
        let mut timeline = match result {
            Err(_) if limit == 0 && !matches!(cmd, Sns::Export { .. }) => {
                eprintln!("sns/sns.db 缓存不可读，无法统计动态数量与最新发布时间。桌面微信只缓存本机浏览过的朋友圈，如需最新动态请先在电脑微信打开朋友圈刷新后再查");
                if comments {
                    eprintln!("{}", sns::COVERAGE);
                }
                if self.json {
                    return output(json!([]), &sns::Timeline::default());
                }
                return self.print(&[], &[]);
            }
            result => result?,
        };
        if timeline.xml_errors > 0 {
            eprintln!("朋友圈 XML 解析失败 {} 条", timeline.xml_errors);
        }
        let mut rows = std::mem::take(&mut timeline.feeds);
        if comments {
            eprintln!("{}", sns::COVERAGE);
        }
        if let Sns::Media {
            out,
            thumb,
            overwrite,
            ..
        } = cmd
        {
            ensure!(!rows.is_empty(), "本地缓存未找到该动态");
            let report = sns::media::save(dbs.root, &mut rows, out, *thumb, *overwrite, false)?;
            return self.print_rows(
                &report.items,
                &[
                    "index",
                    "live_video",
                    "path",
                    "format",
                    "decrypted",
                    "bytes",
                    "skipped_external",
                    "error",
                ],
            );
        }
        if let Sns::Export {
            format,
            out,
            media,
            thumb,
            ..
        } = cmd
        {
            let report = if *media {
                sns::media::save(dbs.root, &mut rows, out, *thumb, true, true)?
            } else {
                Default::default()
            };
            domain::write_export(dbs.root, out, |file| sns::export(file, &rows, format))?;
            return self.print_object(&json!({"since":since,"until":until,"tz":message::timezone(range.tz.as_deref())?,"out":out,"count":rows.len(),"format":format,
                "media_saved":report.media_saved,"media_decrypted":report.media_decrypted,"media_failed":report.media_failed,
                "xml_errors":timeline.xml_errors,"skipped_notification_tables":timeline.skipped_notification_tables,
                "media_skipped_external":report.media_skipped_external, "media_items":report.items}));
        }
        if rows.is_empty() {
            let modified = dbs
                .dbs
                .iter()
                .find(|db| db.rel_path == sns::DB)
                .map(|db| db.mtime_secs as i64);
            eprintln!("sns/sns.db 最后修改时间 {}，本机缓存总动态数 {}，最新一条动态发布时间 {}。桌面微信只缓存本机浏览过的朋友圈，如需最新动态请先在电脑微信打开朋友圈刷新后再查",
                sns::timestamp(modified), timeline.count, sns::timestamp(timeline.latest));
        }
        let mut columns = vec![
            "create_time",
            "feed_id",
            "display_name",
            "text",
            "link_title",
            "link_url",
            "media",
            "location",
            "app_name",
        ];
        if comments {
            columns.push("comments");
        }
        if raw {
            columns.push("raw");
        }
        if self.json {
            return output(serde_json::to_value(rows)?, &timeline);
        }
        self.print_rows(&rows, &columns)
    }
    fn print_timed_rows(
        &self,
        rows: &[impl Serialize],
        since: Option<i64>,
        until: Option<i64>,
        tz: Option<&str>,
    ) -> Result<()> {
        let mut v = serde_json::to_value(rows)?;
        for row in v.as_array_mut().into_iter().flatten() {
            add_bounds(row, since, until, tz)?
        }
        self.print_object(&v)
    }

    fn print_message_json(
        &self,
        result: &impl serde::Serialize,
        range: &TimeRange,
        expand: bool,
    ) -> Result<()> {
        let mut v = serde_json::to_value(result)?;
        let (since, until) = message::time_range_in_offset(
            range.since.as_deref(),
            range.until.as_deref(),
            range.tz.as_deref(),
        )?;
        v["since"] = json!(since);
        v["until"] = json!(until);
        v["tz"] = json!(message::timezone(range.tz.as_deref())?);
        let mut errors = 0;
        for msg in v["messages"].as_array_mut().into_iter().flatten() {
            errors += usize::from(msg["decode_error"] == true);
            if !expand {
                if let Some(items) = msg.get_mut("forwarded_items").and_then(Value::as_array_mut) {
                    items.truncate(3)
                }
            }
        }
        v["decode_error_count"] = json!(errors);
        self.print_object(&v)
    }
    fn messages(
        &self,
        account: &Account,
        dbs: &Databases<'_>,
        data: &Path,
        cmd: &Messages,
    ) -> Result<()> {
        let book = if matches!(cmd, Messages::Status { chat: None, .. }) {
            ContactBook::default()
        } else {
            contact_book_or_empty(dbs)
        };
        let expand = matches!(
            cmd,
            Messages::List {
                expand_forwarded: true,
                ..
            } | Messages::Search {
                expand_forwarded: true,
                ..
            }
        );
        let (chat, range, limit, offset, desc, kinds) = match cmd {
            Messages::Status { chat, deep } => {
                let username = match chat.as_deref().map(str::trim) {
                    Some(s) => Some(book.resolve_chat(s)?.map_or(s, |c| c.username.as_str())),
                    None => None,
                };
                return self.print_object(&message::status(dbs, &book, username, *deep));
            }
            Messages::List {
                expand_forwarded: _,
                chat,
                range,
                limit,
                offset,
                desc,
                kinds,
            } => (
                chat,
                range,
                capped_limit(*limit, 500),
                *offset,
                *desc,
                kinds.as_slice(),
            ),
            Messages::Search {
                max_bytes: _,
                expand_forwarded: _,
                no_index,
                content_only,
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
                    .map(|name| resolve_chat_username(dbs, &book, name))
                    .collect::<Result<Vec<_>>>()?;
                let senders = sender
                    .iter()
                    .map(|name| {
                        if name == "@me"
                            || book.get(name).is_some()
                            || contact::kind(name, 0) != "other"
                        {
                            Ok(name.clone())
                        } else {
                            if let [room] = chats.as_slice() {
                                if let Some(id) = book.card_sender(room, name)? {
                                    return Ok(id);
                                }
                            }
                            if book.get(name).is_none() && book.resolve_chat(name)?.is_none() {
                                return Ok(name.clone());
                            }
                            resolve_chat_username(dbs, &book, name)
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
                        limit: capped_limit(*limit, 500),
                        offset: *offset,
                        desc: true,
                        raw: range.raw,
                        keyword: keyword.as_deref().map(str::to_lowercase),
                    },
                    &message::PageOptions {
                        chats: &chats,
                        no_index: *no_index,
                        content_only: *content_only,
                        senders: &senders,
                        kinds,
                        cursor: cursor.as_deref(),
                    },
                )?;
                if self.json {
                    return self.print_message_json(&result, range, expand);
                }
                if let Some(cursor) = &result.next_cursor {
                    eprintln!("下一页 --cursor {cursor}");
                }
                return self.print_message_rows(&result.messages, range.raw);
            }
            Messages::Context {
                source_shard,
                target,
                before,
                after,
                raw,
            } => {
                let chat = resolve_chat_username(dbs, &book, &target.chat)?;
                let result = message::context_in(
                    dbs,
                    source_shard.as_deref(),
                    &book,
                    &chat,
                    target.ids.id()?,
                    *before as usize,
                    *after as usize,
                    *raw,
                )?;
                let errors = result
                    .anchor
                    .iter()
                    .chain(&result.before)
                    .chain(&result.after)
                    .filter(|m| m.decode_error)
                    .count();
                let mut v = serde_json::to_value(result)?;
                v["decode_error_count"] = json!(errors);
                return self.print_object(&v);
            }
            Messages::Revoked {
                no_index,
                use_index,
                with_meta,
                range,
                chat,
                limit,
                before,
                after,
            } => {
                let (since, until) = message::time_range_in_offset(
                    range.since.as_deref(),
                    range.until.as_deref(),
                    range.tz.as_deref(),
                )?;
                let chats = chat
                    .iter()
                    .map(|name| resolve_chat_username(dbs, &book, name))
                    .collect::<Result<Vec<_>>>()?;
                let (notices, skipped_shards) = message::revoked(
                    dbs,
                    &book,
                    &chats,
                    since,
                    until,
                    capped_limit(*limit, 100),
                    *before,
                    *after,
                    *no_index,
                    *use_index,
                )?;
                let errors: usize = notices
                    .iter()
                    .map(|n| {
                        usize::from(n.decode_error)
                            + n.before
                                .iter()
                                .chain(&n.after)
                                .filter(|c| c.decode_error)
                                .count()
                    })
                    .sum();
                if self.json && (*with_meta || !skipped_shards.is_empty()) {
                    return self
                        .print_object(&json!({"notices":notices,"decode_error_count":errors,"skipped_shards":skipped_shards.skipped_shards,"shard_errors":skipped_shards.shard_errors,"tz":message::timezone(range.tz.as_deref())?,"since":since,"until":until}));
                }
                let mut rows = Vec::new();
                for notice in notices {
                    let value = serde_json::to_value(&notice)?;
                    if self.json {
                        rows.push(json!({"detail":value,"notice":notice.notice,"chat":notice.chat_name,"time":notice.create_time,"sender":notice.sender_hint,"raw_type":notice.raw_type,"revoke_basis":notice.revoke_basis,"since":since,"until":until,"tz":message::timezone(range.tz.as_deref())?,"decode_error_count":errors}));
                        continue;
                    }
                    rows.push(json!({
                        "raw_type":notice.raw_type,"revoke_basis":notice.revoke_basis,"since":since,"until":until,"tz":message::timezone(range.tz.as_deref())?,"decode_error_count":errors,
                        "chat": notice.chat_name,
                        "time": notice.create_time,
                        "sender": notice.sender_hint,
                        "notice": notice.notice,
                        "before": notice.before.iter().map(|c| format!("{} {}: {}", c.create_time, c.sender_name.as_deref().unwrap_or("-"), c.content)).collect::<Vec<_>>().join(" | "),
                        "after": notice.after.iter().map(|c| format!("{} {}: {}", c.create_time, c.sender_name.as_deref().unwrap_or("-"), c.content)).collect::<Vec<_>>().join(" | "),
                        "detail": value,
                    }));
                }
                return self.print(
                    &rows,
                    &["chat", "time", "sender", "notice", "before", "after"],
                );
            }
            Messages::Attachments {
                target,
                file,
                out,
                decrypt,
                aes_key,
                xor_key,
                wxgf,
                decoder_cmd,
            } => {
                let chat = resolve_chat_username(dbs, &book, &target.chat)?;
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
                    "skipped_shards": result.coverage.skipped_shards,
                    "shard_errors": result.coverage.shard_errors,
                });
                if let (Some(file), Some(out)) = (file, out) {
                    let report = attachment.as_ref().context("未找到指定消息")?;
                    let keys = decrypt
                        .then(|| {
                            image_dat::Keys::resolve(
                                dbs.root,
                                data,
                                Some(dbs.wxid),
                                aes_key.as_deref(),
                                xor_key.as_deref(),
                            )
                        })
                        .transpose()?;
                    let wxgf_opts = wxgf::TranscodeOptions {
                        mode: *wxgf,
                        decoder_cmd: decoder_cmd.as_deref(),
                        prefer_png: false,
                    };
                    let copied = message_attachment::export_file_with_options(
                        dbs.root,
                        account_root,
                        report,
                        file,
                        out,
                        keys.as_ref(),
                        &wxgf_opts,
                    )?;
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
        let username = resolve_chat_username(dbs, &book, chat)?;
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
                self.print_message_json(&result, range, expand)
            } else {
                self.print_message_rows(&result.messages, range.raw)
            };
        }
        if let Messages::Export {
            chat,
            out,
            format,
            options,
            ..
        } = cmd
        {
            let mut receipt = message::export::Job {
                offset: message::parse_offset(range.tz.as_deref())?,
                chat,
                out,
                format,
                data,
                options,
            }
            .run(dbs, &book, &query)?;
            add_bounds(&mut receipt, since, until, range.tz.as_deref())?;
            if self.json && (options.incremental || options.with_media || format == "html") {
                return self.print_object(&receipt);
            }
            if !self.json {
                if let Some(n) = receipt["decode_error_total"].as_u64().filter(|&n| n > 0) {
                    eprintln!("警告：导出文件中有 {n} 条消息正文解码异常");
                } else if receipt["decode_error_total"].is_null() {
                    eprintln!(
                        "旧检查点缺少正文解码记录，本次新增异常 {} 条，历史总数未知",
                        receipt["decode_error_count"]
                    );
                }
            }
            return self.print(
                &[receipt],
                &[
                    "out",
                    "count",
                    "truncated",
                    "messages_complete",
                    "decode_error_count",
                    "decode_error_total",
                    "skipped_shards",
                    "media_exported",
                    "media_missing_file",
                    "media_missing_key",
                    "media_db_unavailable",
                    "media_decode_errors",
                    "media_retried",
                    "media_recovered",
                    "media_still_missing",
                ],
            );
        }
        let results = message::query(dbs, &book, &query)?;
        if self.json {
            self.print_message_json(&results, range, expand)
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
            "sender_role",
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
                filter,
                offset,
            } => (
                Some(filter),
                Some(keyword.to_lowercase()),
                *limit,
                *offset,
                filter.range.raw,
            ),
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
        let tz = filter.and_then(|f| f.range.tz.as_deref());
        if let Favorites::Export { out, format, .. } = cmd {
            let count = favorite::export(dbs, &book, &q, format, out)?;
            self.print(&[json!({"out":out,"count":count,"since":since,"until":until,"tz":message::timezone(tz)?})], &["out", "count"])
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
            if self.json {
                return self.print_timed_rows(&rows, since, until, tz);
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
        let (since, until) = message::time_range_in_offset(
            filter.since.as_deref(),
            filter.until.as_deref(),
            filter.tz.as_deref(),
        )?;
        let query = articles::Filter {
            account: filter.account.as_deref(),
            keyword: filter.keyword.as_deref(),
            since,
            until,
            limit: if matches!(cmd, Articles::Export { .. }) {
                usize::MAX
            } else {
                filter.limit.unwrap_or(50) as usize
            },
            offset: if matches!(cmd, Articles::Export { .. }) {
                0
            } else {
                filter.offset
            },
        };
        if matches!(cmd, Articles::Accounts(_)) {
            let mut v = serde_json::to_value(articles::account_summary(dbs, &book, &query)?)?;
            add_bounds(&mut v, since, until, filter.tz.as_deref())?;
            return self.print_object(&v);
        }
        let result = articles::list(dbs, &book, &query)?;
        if let Articles::Export { out, format, .. } = cmd {
            let total = result.articles.len();
            let start = filter.offset.min(total);
            let end = start
                .saturating_add(filter.limit.map_or(usize::MAX, |v| v as usize))
                .min(total);
            let page = &result.articles[start..end];
            articles::export(dbs.root, out, format, page)?;
            return self.print_object(&json!({
                "out": out,"count":page.len(),"total_matched":total,"exported":page.len(),"truncated":end<total,"has_more":end<total,
                "since":since,"until":until,"tz":message::timezone(filter.tz.as_deref())?,"shards_read": result.shards_read, "skipped_shards": result.skipped_shards,
                "coverage": result.coverage
            }));
        }
        if self.json {
            self.print_object(&json!({
                "count": result.articles.len(), "articles": result.articles,
                "since":since,"until":until,"tz":message::timezone(filter.tz.as_deref())?,"shards_read": result.shards_read, "skipped_shards": result.skipped_shards,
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
                tz,
                min_size,
                max_size,
                ext,
                limit,
            } => {
                let (since, until) = message::time_range_in_offset(
                    since.as_deref(),
                    until.as_deref(),
                    tz.as_deref(),
                )?;
                let filter = storage::ItemFilter {
                    groups: kind.clone(),
                    chat: resolve_username(sources, &book, chat)?,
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
                        "since":since,"until":until,"tz":message::timezone(tz.as_deref())?,"total_files": items.total_files,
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
                let now = crate::core::paths::now() as i64;
                let candidates = |selector: &clean::Selector| {
                    clean::select(&account_dir, &book, selector, now, resource.as_ref())
                };
                let suggested = candidates(&clean::Selector::default())?;
                let window = candidates(&clean::Selector {
                    groups: vec![
                        storage::Group::ImgOrig,
                        storage::Group::Rec,
                        storage::Group::Video,
                        storage::Group::Migrate,
                        storage::Group::Business,
                    ],
                    until: Some(now),
                    ..Default::default()
                })?;
                self.print_object(&storage::plan_value(&scan, &suggested, &window))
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
        let (since, _) =
            message::time_range_in_offset(options.since.as_deref(), None, options.tz.as_deref())?;
        let until =
            message::time_range_in_offset(options.before.as_deref(), None, options.tz.as_deref())?
                .0;
        ensure!(
            !matches!((since,until),(Some(a),Some(b)) if a>b),
            "--since 晚于 --before"
        );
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
        details: Option<usize>,
        plan: Option<&clean_plan::Info>,
        bounds: Option<(&clean::Selector, Option<&str>)>,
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
            if let Some((selector, tz)) = bounds {
                value["tz"] = json!(message::timezone(tz)?);
                value["since"] = json!(selector.since);
                value["until"] = json!(selector.until);
                value["until_exclusive"] = json!(true);
            }
            if let Some(limit) = details {
                let limit = if self.response.is_some() {
                    limit.min(1000)
                } else {
                    limit
                };
                let items = selection.items.len().min(limit);
                let skipped = selection.skipped.len().min(limit - items);
                let total = selection.items.len() + selection.skipped.len();
                value["items"] = json!(&selection.items[..items]);
                value["skipped"] = json!(&selection.skipped[..skipped]);
                value["total_details"] = json!(total);
                value["returned_details"] = json!(items + skipped);
                value["details_truncated"] = json!(items + skipped < total);
            }
            self.print_object(&value)
        } else if details.is_some() {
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
            CleanCmd::Plan { options, .. } | CleanCmd::Run { options, .. } => {
                let execute = matches!(cmd, CleanCmd::Run { execute: true, .. });
                let _guard = execute.then(lock).transpose()?;
                if execute {
                    self.ensure_wechat_closed()?;
                }
                let book = contact_book_or_empty(sources);
                let selector = Self::clean_selector(&book, options).map_err(invalid_argument)?;
                let resource = self.build_resource_index(false, sources);
                let selection = clean::select(
                    &account_dir,
                    &book,
                    &selector,
                    crate::core::paths::now() as i64,
                    resource.as_ref(),
                )?;
                if let CleanCmd::Run {
                    execute: true,
                    yes,
                    quarantine_dir,
                    hash,
                    ..
                } = cmd
                {
                    self.confirm_selection(&selection, *yes)?;
                    let quarantine = quarantine(quarantine_dir.as_deref())?;
                    self.ensure_wechat_closed()?;
                    let batch =
                        clean::create_batch(&quarantine, &account.wxid, &account_dir, &selection)?;
                    drop(selection);
                    return self.print_object(&clean::execute(&account_dir, &batch, *hash)?);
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
                    options.preview.min(options.details_limit),
                    options.details.then_some(options.details_limit),
                    info.as_ref(),
                    Some((&selector, options.tz.as_deref())),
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
                        details.then_some(200),
                        Some(&info),
                        None,
                    );
                }
                if selection.total_files == 0 {
                    return self.print_selection(
                        &selection,
                        "apply-noop",
                        20,
                        details.then_some(200),
                        Some(&info),
                        None,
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
                tz,
                min_size,
                ext,
                out,
                limit,
                preview,
            } => {
                let (since, until) = message::time_range_in_offset(
                    since.as_deref(),
                    until.as_deref(),
                    tz.as_deref(),
                )?;
                let book = contact_book_or_empty(sources);
                let chat = resolve_username(sources, &book, chat)?;
                let resource = chat
                    .as_ref()
                    .and_then(|_| self.build_resource_index(false, sources));
                let mut result = clean::export_files(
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
                add_bounds(&mut result, since, until, tz.as_deref())?;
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

    fn summary(&self, v: &Value) -> Result<()> {
        if self.json || self.response.is_some() {
            return self.print_object(v);
        }
        let mut out = io::stdout().lock();
        let rows = |key: &str| v[key].as_array().map(Vec::as_slice).unwrap_or_default();
        let clean = |s: &str| {
            s.chars()
                .filter(|c| !c.is_control())
                .take(60)
                .collect::<String>()
        };
        let ranking = |out: &mut dyn Write, title: &str, group: &str, label: &str| -> Result<()> {
            if !rows(group).is_empty() {
                writeln!(out, "\n排名      次数  {title}")?;
                for (i, row) in rows(group).iter().enumerate() {
                    writeln!(
                        out,
                        "{:>4}  {:>8}  {}",
                        i + 1,
                        row["count"].as_u64().unwrap_or_default(),
                        clean(row[label].as_str().unwrap_or("未知"))
                    )?;
                }
            }
            Ok(())
        };
        match &self.command {
            Command::Report(_) => {
                writeln!(
                    out,
                    "聊天报告  {}",
                    clean(v["chat_name"].as_str().unwrap_or("全部会话"))
                )?;
                writeln!(
                    out,
                    "消息总数      {}    发出  {}    收到  {}    发送人未知  {}",
                    v["total_messages"], v["sent"], v["received"], v["unknown_sender"]
                )?;
                writeln!(
                    out,
                    "文本字数      发出 {}    收到 {}",
                    v["sent_chars"], v["received_chars"]
                )?;
                writeln!(
                    out,
                    "活跃天数      {} 天    最长连续  {} 天    凌晨发出消息  {} 天",
                    v["active_days"], v["longest_streak_days"], v["late_night_sent_days"]
                )?;
                for (label, key) in [
                    ("发出最多", "peak_sent_day"),
                    ("活跃日消息最少", "quietest_day"),
                ] {
                    if let Some(date) = v[key]["date"].as_str() {
                        writeln!(out, "{label}  {date}（{} 条）", v[key]["count"])?;
                    }
                }
                let night = &v["latest_sent_night"];
                if let (Some(date), Some(time)) = (night["date"].as_str(), night["time"].as_str()) {
                    writeln!(out, "凌晨最晚发出  {date} {time}（00:00–04:59）")?;
                }
                if let Some(hour) = v["peak_hour"]["hour"].as_u64() {
                    writeln!(
                        out,
                        "高峰时段      {hour:02}:00–{:02}:00（{} 条）    高峰星期  {}（{} 条）",
                        hour + 1,
                        v["peak_hour"]["count"],
                        v["peak_weekday"]["label"].as_str().unwrap_or_default(),
                        v["peak_weekday"]["count"]
                    )?;
                }
                if let Some(first) = rows("top_emojis").first() {
                    writeln!(
                        out,
                        "最常出现的方括号表情/标签（[...]）  {}（{} 次）",
                        clean(first["emoji"].as_str().unwrap_or_default()),
                        first["count"]
                    )?;
                }
                let minutes = |key: &str| {
                    v[key]
                        .as_f64()
                        .map_or_else(|| "—".into(), |n| format!("{n:.1} 分钟"))
                };
                writeln!(
                    out,
                    "私聊本人回复  中位数 {}    均值 {}    样本 {}",
                    minutes("direct_self_reply_median_minutes"),
                    minutes("direct_self_reply_avg_minutes"),
                    v["direct_self_reply_sample_count"]
                )?;
                for (label, key) in [("私聊本人", "direct_self"), ("对方", "other")] {
                    let bins = &v["reply_buckets"][key];
                    writeln!(
                        out,
                        "{label}回复（次）  <1 分钟 {}    1–<5 分钟 {}    5–<30 分钟 {}    30 分钟至 4 小时 {}",
                        bins["under_1m"], bins["m1_to_5"], bins["m5_to_30"], bins["m30_to_4h"]
                    )?;
                }
                writeln!(
                    out,
                    "双向换边      中位数 {}    均值 {}",
                    minutes("median_reply_minutes"),
                    minutes("avg_reply_minutes")
                )?;
                for (label, key) in [
                    ("消息最多的私聊", "top_direct_chats"),
                    ("消息最多的群聊", "top_group_chats"),
                    ("本人发言最多的群", "top_sent_groups"),
                    ("发出占比最低的群（收到 ≥50 条）", "top_lurked_groups"),
                ] {
                    if let Some(row) = rows(key).first() {
                        write!(
                            out,
                            "{label}  {}    发出 {}    收到 {}",
                            clean(row["chat_name"].as_str().unwrap_or("未知")),
                            row["sent"],
                            row["received"]
                        )?;
                        if let Some(ratio) = row["send_ratio"].as_f64() {
                            write!(out, "    发出占比 {:.1}%", ratio * 100.)?;
                        }
                        writeln!(out)?;
                    }
                }
                ranking(&mut out, "会话", "top_chats", "chat_name")?;
                ranking(&mut out, "发言人", "top_senders", "sender_name")?;
            }
            Command::Extras(cmd) => {
                use domain::extras::Command::*;
                let title = match cmd {
                    Money(_) => "转账与红包",
                    Files(_) => "文件",
                    Mini(_) => "小程序",
                };
                writeln!(
                    out,
                    "{title}  {}    发出  {}    收到  {}",
                    v["count"], v["sent"], v["received"]
                )?;
                match cmd {
                    Money(_) => {
                        writeln!(out,"注意：本地红包 XML 通常不含金额，金额合计仅反映已知转账，不等同完整收支。")?;
                        writeln!(
                            out,
                            "红包金额未知占比  {:.1}%",
                            v["red_packet_amount_unknown_ratio"]
                                .as_f64()
                                .unwrap_or_default()
                                * 100.
                        )?;
                        writeln!(
                            out,
                            "按状态金额（分） 发起 {}  已收 {}  退回 {}  未知 {}    金额未知  {} 笔    方向未知  {} 笔",
                            v["initiated_amount_fen"],v["received_amount_fen"],v["refunded_amount_fen"],v["unknown_status_amount_fen"],
                            v["amount_unknown_count"],
                            v["direction_unknown_count"]
                        )?;
                    }
                    Files(_) => {
                        writeln!(
                            out,
                            "已知合计  {} 字节  大小未知 {} 条    聊天记录卡片  {}",
                            v["known_total_bytes"],
                            v["unknown_size_count"],
                            v["chat_history_cards"]
                        )?;
                        ranking(&mut out, "扩展名", "by_ext", "fileext")?;
                    }
                    Mini(_) => {
                        writeln!(out, "无名称的记录  {} 条", v["unknown_count"])?;
                        ranking(&mut out, "小程序", "by_app", "app_name")?;
                    }
                }
                ranking(&mut out, "会话", "by_chat", "chat_name")?;
            }
            Command::Relations(cmd) => {
                use domain::relations::Command::*;
                let title = match cmd {
                    Awaiting { .. } => "待回复",
                    Bonds { .. } => "互动趋势",
                };
                writeln!(
                    out,
                    "{title}  共 {} 条，显示 {} 条",
                    v["count"],
                    rows("items").len()
                )?;
                match cmd {
                    Awaiting { .. } => {
                        writeln!(out, "免打扰状态未知  {} 个会话", v["mute_unknown_count"])?
                    }
                    Bonds { .. } => {
                        writeln!(out, "已过滤低频会话  {} 个", v["filtered_low_volume_count"])?
                    }
                }
                for (i, row) in rows("items").iter().enumerate() {
                    let name = clean(row["chat_name"].as_str().unwrap_or("未知"));
                    let snippet = clean(row["snippet"].as_str().unwrap_or_default());
                    write!(out, "{:>4}  ", i + 1)?;
                    match cmd {
                        Awaiting { .. } => writeln!(
                            out,
                            "{:>7.1} 小时  {name}  {snippet}",
                            row["waiting_hours"].as_f64().unwrap_or_default()
                        )?,
                        Bonds { .. } => writeln!(
                            out,
                            "近期日均 {:>6.1}  基线日均 {:>6.1}  {name}",
                            row["recent_per_day"].as_f64().unwrap_or_default(),
                            row["baseline_per_day"].as_f64().unwrap_or_default(),
                        )?,
                    }
                }
            }
            Command::Spread(_) => {
                if v["truncated"] == true {
                    writeln!(
                        out,
                        "共匹配 {} 项，显示前 {} 项",
                        v["total_matched"],
                        rows("items").len()
                    )?;
                }
                writeln!(
                    out,
                    "群数  会话  分享者  次数  首次分享  最近分享  内容标识  标题"
                )?;
                for row in rows("items")
                    .iter()
                    .chain(std::iter::once(v).filter(|_| v["content_id"].is_string()))
                {
                    writeln!(
                        out,
                        "{}  {}  {}  {}  {}  {}  {}  {}",
                        row["group_count"],
                        row["chat_count"],
                        row["sender_count"],
                        row["message_count"],
                        row["first_seen"],
                        row["last_seen"],
                        row["content_id"].as_str().unwrap_or_default(),
                        clean(row["title"].as_str().unwrap_or_default())
                    )?;
                    writeln!(
                        out,
                        "  作者 {}  推送 {}  收藏 {}  朋友圈 {}",
                        clean(row["author"].as_str().unwrap_or_default()),
                        row["in_articles"],
                        row["is_favorited"],
                        row["sns_post_count"]
                    )?;
                }
                for row in rows("chats") {
                    writeln!(
                        out,
                        "{}  {} 次  {} 至 {}",
                        clean(row["chat_name"].as_str().unwrap_or_default()),
                        row["message_count"],
                        row["first_seen"],
                        row["last_seen"]
                    )?;
                }
                for warning in rows("warnings") {
                    writeln!(out, "警告：{}", warning.as_str().unwrap_or_default())?;
                }
            }
            Command::Index(_) => {
                let status = if v["cleared"] == true {
                    "已清除"
                } else if v["busy"] == true {
                    "使用中"
                } else if v["exists"] == true {
                    "已建立"
                } else {
                    "未建立"
                };
                writeln!(
                    out,
                    "消息索引  {status}    {}",
                    v["path"].as_str().unwrap_or_default()
                )?;
                if v["exists"] == true && v["busy"] != true {
                    writeln!(
                        out,
                        "消息  {}    分片  {}    大小  {} 字节    全文检索  {}",
                        v["row_count"],
                        v["shard_count"],
                        v["size_bytes"],
                        if v["fts_enabled"] == true {
                            "开启"
                        } else {
                            "关闭"
                        }
                    )?;
                    if v["rebuilt_shards"].is_number() {
                        writeln!(
                            out,
                            "重建  {}    复用  {}    移除  {}    不可读  {}",
                            v["rebuilt_shards"],
                            v["skipped_shards"],
                            v["removed_shards"],
                            rows("unreadable_shards").len()
                        )?;
                    } else {
                        writeln!(
                            out,
                            "缺失  {}    过期  {}",
                            rows("missing_shards").len(),
                            rows("stale_shards").len()
                        )?;
                    }
                }
            }
            _ => unreachable!(),
        }
        if !rows("skipped_shards").is_empty() {
            writeln!(out, "已跳过 {} 个不可读分片", rows("skipped_shards").len())?;
        }
        Ok(())
    }

    fn print_object(&self, object: &impl Serialize) -> Result<()> {
        if self.json {
            let budget = match &self.command {
                Command::Unread { max_bytes, .. }
                | Command::NewMessages { max_bytes, .. }
                | Command::Messages(Messages::Search { max_bytes, .. }) => Some(*max_bytes),
                _ => None,
            };
            if let Some(max) = budget {
                let mut v = serde_json::to_value(object)?;
                limit_response(&mut v, max);
                let bytes = serde_json::to_vec(&v)?;
                if let Some(cell) = &self.response {
                    ensure!(cell.set(bytes).is_ok(), "重复查询响应");
                } else {
                    let mut w = io::stdout().lock();
                    w.write_all(&bytes)?;
                    writeln!(w)?;
                }
                return Ok(());
            }
        }
        if let Some(cell) = &self.response {
            ensure!(
                cell.set(serde_json::to_vec(object)?).is_ok(),
                "重复查询响应"
            );
            return Ok(());
        }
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
        if self.json {
            return self.print_object(&rows);
        }
        let mut output = io::stdout().lock();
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
        Ok(())
    }
}

// 不改变消息顺序和分页游标。优先保留标识与统计，超预算时省略正文。
fn limit_response(v: &mut Value, max: usize) {
    if v.to_string().len() < max {
        return;
    }
    v["truncated_by_bytes"] = json!(true);
    let mut remaining = max / 2;
    fn shrink(v: &mut Value, remaining: &mut usize) {
        for m in v
            .get_mut("messages")
            .and_then(Value::as_array_mut)
            .into_iter()
            .flatten()
        {
            let size = m.to_string().len();
            if size > *remaining {
                *m = json!({"server_id":m["server_id"],"local_id":m["local_id"],"create_time":m["create_time"],"truncated_by_bytes":true});
            } else {
                *remaining -= size
            }
        }
    }
    shrink(v, &mut remaining);
    for chat in v
        .get_mut("chats")
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
    {
        shrink(chat, &mut remaining);
        if let Some(obj) = chat.as_object_mut() {
            obj.remove("summary");
        }
    }
    if v.to_string().len() >= max {
        *v = json!({"truncated_by_bytes":true,"hint":"请缩小查询范围或提高 --max-bytes 后重试"});
        if v.to_string().len() >= max {
            *v = json!({"truncated_by_bytes":true})
        }
    }
}

#[test]
fn budget_preserves_ids_and_cursor() {
    let mut body = json!({"messages":[{"server_id":17,"content":"长".repeat(5000)}],"next_cursor":"cursor","has_more":true});
    limit_response(&mut body, 256);
    assert!(body.to_string().len() < 256);
    assert_eq!(body["messages"][0]["server_id"], 17);
    assert_eq!(body["truncated_by_bytes"], true);
    assert_eq!(body["next_cursor"], "cursor");
}

fn add_bounds(
    value: &mut Value,
    since: Option<i64>,
    until: Option<i64>,
    tz: Option<&str>,
) -> Result<()> {
    value["tz"] = json!(message::timezone(tz)?);
    value["since"] = json!(since);
    value["until"] = json!(until);
    Ok(())
}
fn capped_limit(limit: usize, max: usize) -> usize {
    capped_option("--limit", limit, max)
}

fn capped_option(flag: &str, limit: usize, max: usize) -> usize {
    if limit > max {
        eprintln!("{flag} {limit} 超过上限，本次最多返回 {max} 条");
    }
    limit.min(max)
}

fn message_shard_count(dbs: &[Db]) -> usize {
    dbs.iter()
        .filter(|db| db.category == "message" && Scope::Chat.includes(&db.rel_path))
        .count()
}

fn sync_next_step(captured: usize, pending: usize, fallback: &str) -> &str {
    if pending > 0 && captured == 0 {
        "本次同步未取得可验证的密钥。请保留脱敏报错，无法仅凭此结果判断登录状态或版本兼容性。"
    } else {
        fallback
    }
}

#[test]
fn zero_result_sync_does_not_suggest_repeating_the_same_command() {
    let hint = sync_next_step(0, 1, "wxkit keys sync");
    assert!(!hint.contains("keys sync"));
    assert!(hint.contains("无法仅凭此结果判断"));
    assert_eq!(sync_next_step(0, 0, ""), "");
    assert_eq!(sync_next_step(1, 1, "partial"), "partial");
}

fn key_state(
    sources: &Databases<'_>,
    selected: usize,
    missing: usize,
) -> Result<(&'static str, &'static str)> {
    if selected == 0 {
        return Ok(("no_databases", "当前范围内没有数据库，请确认账号和查询范围"));
    }
    if missing == 0 {
        return Ok(("ready", ""));
    }
    let init="请通过 wxkit keys sync --from <密钥文件.tsv> 导入有效密钥，或在支持的平台运行 wxkit keys sync 初始化";
    if sources.store.keys.is_empty() {
        return Ok(("first_time_no_keys", init));
    }
    for db in sources.dbs {
        if sources.store.keys.contains_key(&db.rel_path)
            && inspect_db_key_status(db, sources.store).is_ok_and(|s| s == Status::Valid)
        {
            return Ok(("partial_missing_keys","可运行 wxkit keys sync --reuse-local，仍缺失时用 wxkit keys sync --from <密钥文件.tsv> 导入"));
        }
    }
    Ok(("all_keys_expired", init))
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

pub(crate) fn contact_book_or_empty(sources: &Databases<'_>) -> ContactBook {
    sources
        .read(contact::DB, ContactBook::load)
        .unwrap_or_else(|_| {
            eprintln!("警告：通讯录不可读，当前仅使用可验证的会话标识和会话标题");
            ContactBook::default()
        })
        .with_titles(sources)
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
        "w" => value
            .checked_mul(7)
            .context("--older-than 周数过大，换算天数溢出"),
        _ => bail!("时长单位无效: {input:?}（支持 d/w）"),
    }
}

/// 会话参数 → username（优先完整账号，其次备注/昵称/别名）。
fn resolve_username(
    dbs: &Databases<'_>,
    book: &ContactBook,
    chat: &Option<String>,
) -> Result<Option<String>> {
    chat.as_deref()
        .map(|query| resolve_chat_username(dbs, book, query))
        .transpose()
}

pub(crate) fn resolve_chat_username(
    dbs: &Databases<'_>,
    book: &ContactBook,
    query: &str,
) -> Result<String> {
    let query = query.trim();
    if book.get(query).is_some()
        || (!book.readable && contact::kind(query, 0) != "other")
        || message::table_exists(dbs, query)
    {
        return Ok(query.to_owned());
    }
    if let Some(c) = book.resolve_chat(query).map_err(invalid_argument)? {
        return Ok(c.username.clone());
    }
    Err(invalid_argument(anyhow::Error::msg(ChatFailure {
        readable: book.readable,
    })))
}

#[derive(Debug)]
struct ChatFailure {
    readable: bool,
}
impl std::fmt::Display for ChatFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(if self.readable {
            "未找到匹配会话，请检查名称或改传精确 wxid/@chatroom"
        } else {
            "联系人数据库不可读，请先运行 wxkit keys status 检查密钥或改传精确 wxid/@chatroom"
        })
    }
}
pub(crate) fn chat_error(error: &anyhow::Error) -> Option<Value> {
    let failure = error
        .downcast_ref::<InvalidArgument>()?
        .0
        .downcast_ref::<ChatFailure>()?;
    let code = if failure.readable {
        "chat_not_found"
    } else {
        "contacts_unreadable"
    };
    Some(
        json!({"error":{"code":code,"message":failure.to_string(),"hint":"请用 contacts search 核对会话，或用 status 检查库覆盖"}}),
    )
}

fn known_chat(book: &ContactBook, query: &str) -> Result<String> {
    book.resolve_chat(query)?
        .map(|contact| contact.username.clone())
        .context(NotFound("未找到会话"))
}

#[test]
fn command_help_and_plan_flags() {
    use clap::CommandFactory;
    fn verify(cmd: &clap::Command) {
        for sub in cmd.get_subcommands() {
            assert!(sub.get_about().is_some(), "{}", sub.get_name());
            for arg in sub.get_arguments() {
                assert!(
                    arg.get_help().is_some(),
                    "{} {}",
                    sub.get_name(),
                    arg.get_id()
                );
            }
            verify(sub);
        }
    }
    let root = Cli::command();
    verify(&root);
    let plan = root
        .find_subcommand("clean")
        .unwrap()
        .find_subcommand("plan")
        .unwrap();
    for flag in ["execute", "yes", "hash"] {
        assert!(!plan.get_arguments().any(|a| a.get_long() == Some(flag)));
    }
}
