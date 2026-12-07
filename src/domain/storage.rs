use super::{contact::ContactBook, Databases};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashMap},
    fs,
    io::IsTerminal,
    path::Path,
};

/// 分配块估算粒度（与 du 的块粒度对齐）。
pub const BLOCK: u64 = 4096;
/// 缩略图/缓存等可再生文件的目录指纹白名单（信息性，非安全边界）。
const EXPECTED_TOP: &[&str] = &[
    "msg",
    "db_storage",
    "cache",
    "temp",
    "business",
    "config",
    "resource",
    "apm_record",
    "migrate",
];

#[derive(Clone, Copy, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct Counts {
    pub files: u64,
    pub logical: u64,
    pub allocated: u64,
}

impl Counts {
    fn add(&mut self, size: u64) {
        self.files += 1;
        self.logical += size;
        self.allocated += size.div_ceil(BLOCK) * BLOCK;
    }
}

#[derive(Clone)]
pub struct Class {
    pub category: &'static str,
    pub kind: &'static str,
    /// attach 目录的 md5(用户名)，可经通讯录映射为会话。
    pub chat_md5: Option<String>,
}

#[derive(Clone)]
pub struct Rec {
    pub rel: String,
    pub size: u64,
    pub mtime: i64,
    pub mtime_ns: u128,
    pub ctime_ns: i128,
    pub dev: u64,
    pub ino: u64,
    pub nlink: u64,
    pub class: Option<Class>,
}

pub struct Walked {
    pub recs: Vec<Rec>,
    pub dirs: u64,
    pub symlinks: u64,
    pub read_errors: u64,
    pub top_dirs: Vec<String>,
}

/// 递归遍历账号目录。符号链接一律不进入候选（记录计数），这是路径围栏的一部分。
pub fn walk(account_root: &Path) -> Result<Walked> {
    let mut recs = Vec::new();
    let mut dirs = 0u64;
    let mut symlinks = 0u64;
    let mut read_errors = 0u64;
    let mut entries_seen = 0u64;
    let show_progress = std::io::stderr().is_terminal();
    let mut tops = Vec::new();
    let mut stack = vec![(account_root.to_path_buf(), String::new())];
    while let Some((dir, rel)) = stack.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(_) => {
                read_errors += 1;
                continue;
            }
        };
        for entry in entries {
            let Ok(entry) = entry else {
                read_errors += 1;
                continue;
            };
            entries_seen += 1;
            if show_progress && entries_seen.is_multiple_of(100_000) {
                eprintln!(
                    "微信存储扫描中：已检查 {entries_seen} 个条目（{dirs} 个目录、{} 个文件）",
                    recs.len()
                );
            }
            let Ok(meta) = entry.metadata() else {
                read_errors += 1;
                continue;
            };
            let name = entry.file_name().into_string().unwrap_or_default();
            if name.is_empty() {
                read_errors += 1;
                continue;
            }
            let child_rel = if rel.is_empty() {
                name.clone()
            } else {
                format!("{rel}/{name}")
            };
            let ty = meta.file_type();
            if ty.is_symlink() {
                symlinks += 1;
                continue;
            }
            if ty.is_dir() {
                dirs += 1;
                if rel.is_empty() {
                    tops.push(name.clone());
                }
                stack.push((dir.join(&name), child_rel));
                continue;
            }
            if ty.is_file() {
                recs.push(record(child_rel, &meta));
            }
        }
    }
    tops.sort();
    Ok(Walked {
        recs,
        dirs,
        symlinks,
        read_errors,
        top_dirs: tops,
    })
}

pub fn record(rel: String, meta: &fs::Metadata) -> Rec {
    let modified = meta
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .unwrap_or_default();
    let (dev, ino, nlink, ctime_ns) = identity(meta);
    let class = classify(&rel);
    Rec {
        rel,
        size: meta.len(),
        mtime: modified.as_secs() as i64,
        mtime_ns: modified.as_nanos(),
        ctime_ns,
        dev,
        ino,
        nlink,
        class,
    }
}

#[cfg(unix)]
fn identity(meta: &fs::Metadata) -> (u64, u64, u64, i128) {
    use std::os::unix::fs::MetadataExt;
    let ctime_ns = i128::from(meta.ctime()) * 1_000_000_000 + i128::from(meta.ctime_nsec());
    (meta.dev(), meta.ino(), meta.nlink(), ctime_ns)
}

#[cfg(windows)]
fn identity(_meta: &fs::Metadata) -> (u64, u64, u64, i128) {
    // std 的硬链接/卷序列号/文件索引 API 仍属未稳定特性（windows_by_handle），
    // 稳定后接入 GetFileInformationByHandle。当前在 Windows 上禁用去重统计：
    // (dev=0, ino=0, nlink=1) 使 dedupe 与 shared-hardlink 守卫保持惰性，
    // 归因与清理路径不受影响。
    (0, 0, 1, 0)
}

fn date_ok(seg: &str) -> bool {
    let bytes = seg.as_bytes();
    if bytes.len() != 7
        || bytes[4] != b'-'
        || !bytes[..4].iter().all(u8::is_ascii_digit)
        || !bytes[5..].iter().all(u8::is_ascii_digit)
    {
        return false;
    }
    let month = (bytes[5] - b'0') * 10 + (bytes[6] - b'0');
    (1..=12).contains(&month)
}

fn img_kind(name: &str) -> Option<&'static str> {
    let stem = name.strip_suffix(".dat")?;
    if stem.ends_with("_t_M") {
        Some("thumb_m")
    } else if stem.ends_with("_t") {
        Some("img_thumb")
    } else if stem.ends_with("_h") {
        Some("img_hd")
    } else {
        Some("img_orig")
    }
}

fn business_kind(sub: &str) -> &'static str {
    match sub {
        "sns" => "business_sns",
        "emoticon" => "business_emoticon",
        "xweb" => "business_xweb",
        _ => "business_other",
    }
}

/// 纯函数：把账号内相对路径分类为 (category, kind, chat_md5)。
/// 返回 None 的路径不会进入任何清理候选（理论上不存在：walk 产生的都是文件）。
pub fn classify(rel: &str) -> Option<Class> {
    let segs: Vec<&str> = rel.split('/').collect();
    let chat = |md5: &str| Some(md5.to_string());
    match segs.as_slice() {
        ["msg", "attach", md5, date, "Img", .., name] if date_ok(date) => {
            let kind = img_kind(name).unwrap_or("attach_other");
            Some(Class {
                category: "chat_media",
                kind,
                chat_md5: chat(md5),
            })
        }
        ["msg", "attach", md5, date, "Rec", ..] if date_ok(date) => {
            let kind = match segs.get(6).copied() {
                Some("Img") => "rec_img",
                Some("V") => "rec_video",
                Some("F") => "rec_file",
                Some("A") => "rec_audio",
                _ => "rec_other",
            };
            Some(Class {
                category: "chat_media",
                kind,
                chat_md5: chat(md5),
            })
        }
        ["msg", "attach", md5, ..] => Some(Class {
            category: "chat_media",
            kind: "attach_other",
            chat_md5: chat(md5),
        }),
        ["msg", "video", date, name] if date_ok(date) => Some(Class {
            category: "chat_media",
            kind: if name.contains("_thumb") {
                "video_thumb"
            } else {
                "video"
            },
            chat_md5: None,
        }),
        ["msg", "file", ..] => Some(Class {
            category: "chat_media",
            kind: "file",
            chat_md5: None,
        }),
        ["msg", "migrate", ..] => Some(Class {
            category: "transient",
            kind: "migrate",
            chat_md5: None,
        }),
        ["msg", ..] => Some(Class {
            category: "misc",
            kind: "attach_other",
            chat_md5: None,
        }),
        ["cache", ..] => Some(Class {
            category: "transient",
            kind: "cache",
            chat_md5: None,
        }),
        ["temp", ..] => Some(Class {
            category: "transient",
            kind: "temp",
            chat_md5: None,
        }),
        ["business", sub, ..] => Some(Class {
            category: "business",
            kind: business_kind(sub),
            chat_md5: None,
        }),
        ["db_storage", sub, ..] => Some(Class {
            category: "db_storage",
            kind: match *sub {
                "message" => "db_message",
                "contact" => "db_contact",
                "session" => "db_session",
                "emoticon" => "db_emoticon",
                "favorite" => "db_favorite",
                _ => "db_other",
            },
            chat_md5: None,
        }),
        ["config", ..] | ["resource", ..] | ["apm_record", ..] | ["migrate", ..] => Some(Class {
            category: "misc",
            kind: "misc",
            chat_md5: None,
        }),
        // 账号根目录的散落文件：默认不认识，不进候选。
        [_] => Some(Class {
            category: "misc",
            kind: "misc",
            chat_md5: None,
        }),
        _ => Some(Class {
            category: "misc",
            kind: "misc",
            chat_md5: None,
        }),
    }
}

/// 清理选择的"组"。None 表示该 kind 不可清理（聊天文件/库文件/未知）。
#[derive(Clone, Copy, PartialEq, Eq, Debug, Deserialize, Serialize, clap::ValueEnum)]
pub enum Group {
    /// 三类缩略图（img_thumb + thumb_m + video_thumb），可再生。
    Thumb,
    /// 点开"查看原图"留下的高清副本，清后退回普通清晰度。
    ImgHd,
    /// 图片原件，清后气泡变占位图。
    ImgOrig,
    /// 转发/合并内容的媒体（rec_img/rec_video/rec_audio；rec_file 永不可清）。
    Rec,
    /// 视频原件。
    Video,
    Cache,
    Temp,
    Migrate,
    Business,
}

impl Group {
    pub fn needs_window(self) -> bool {
        !matches!(self, Self::Thumb | Self::ImgHd | Self::Cache | Self::Temp)
    }

    pub fn kinds(self) -> &'static [&'static str] {
        match self {
            Self::Thumb => &["img_thumb", "thumb_m", "video_thumb"],
            Self::ImgHd => &["img_hd"],
            Self::ImgOrig => &["img_orig"],
            Self::Rec => &["rec_img", "rec_video", "rec_audio"],
            Self::Video => &["video"],
            Self::Cache => &["cache"],
            Self::Temp => &["temp"],
            Self::Migrate => &["migrate"],
            Self::Business => &[
                "business_sns",
                "business_emoticon",
                "business_xweb",
                "business_other",
            ],
        }
    }
}

pub fn group_of(kind: &str) -> Option<Group> {
    Group::kinds_of_all()
        .into_iter()
        .find(|group| group.kinds().contains(&kind))
}

impl Group {
    fn kinds_of_all() -> [Group; 9] {
        [
            Self::Thumb,
            Self::ImgHd,
            Self::ImgOrig,
            Self::Rec,
            Self::Video,
            Self::Cache,
            Self::Temp,
            Self::Migrate,
            Self::Business,
        ]
    }
}

/// 建议集：低风险、可再生或仅损失清晰度的组。
pub const SUGGESTED: [Group; 4] = [Group::Thumb, Group::ImgHd, Group::Cache, Group::Temp];

#[derive(Default, Serialize)]
pub struct SharedStats {
    pub groups: u64,
    pub files: u64,
    pub logical: u64,
    pub unique: u64,
}

#[derive(Default, Serialize)]
pub struct DbUsage {
    pub enabled: bool,
    pub chats: BTreeMap<String, u64>,
    pub overhead: u64,
    pub ok_shards: u64,
    pub unavailable_shards: Vec<String>,
}

#[derive(Default, Serialize)]
pub struct Scan {
    pub wxid: String,
    pub files: u64,
    pub dirs: u64,
    pub symlinks: u64,
    pub read_errors: u64,
    pub logical: u64,
    pub allocated: u64,
    pub by_category: BTreeMap<&'static str, Counts>,
    pub by_kind: BTreeMap<&'static str, Counts>,
    pub shared_by_kind: BTreeMap<&'static str, u64>,
    pub shared: SharedStats,
    /// attach 目录 md5 → 会话。display_name 在报告层经通讯录补齐。
    pub chats: BTreeMap<String, BTreeMap<&'static str, Counts>>,
    /// 无法映射到联系人的 attach 目录（含已删除联系人）。
    pub unmatched_attach: BTreeMap<String, Counts>,
    /// 仍无会话归因的视频/聊天文件（资源库未命中）。
    pub unattributed_video: Counts,
    pub unattributed_file: Counts,
    /// 经资源库归因的视频/聊天文件（与 unattributed_* 相加 = 全量）。
    pub attributed_video: Counts,
    pub attributed_file: Counts,
    /// 内容被多会话共享（同一 md5/文件名）的文件数。
    pub shared_content_files: u64,
    pub db: DbUsage,
    pub layout_unknown: Vec<String>,
}

fn md5_hex(text: &str) -> String {
    format!("{:x}", md5::compute(text.as_bytes()))
}

pub fn md5_map(book: &ContactBook) -> HashMap<String, String> {
    book.usernames().map(|u| (md5_hex(u), u.clone())).collect()
}

/// 会话归因结果：(主属主 username, 内容是否被多会话共享)。
pub type ChatOwner = (Option<String>, bool);

/// 把一个磁盘文件归因到会话集合（按 username 排序）。
/// 优先级：资源库 md5/文件名 → attach 目录 md5 → 空集合（无归因）。
pub fn owners(
    class: &Class,
    rel: &str,
    contact_map: &HashMap<String, String>,
    resource: Option<&super::resource::ResourceIndex>,
) -> Vec<String> {
    let name = rel.rsplit('/').next().unwrap_or_default();
    let from_dir = || -> Vec<String> {
        class
            .chat_md5
            .as_ref()
            .and_then(|md5| contact_map.get(md5).cloned())
            .into_iter()
            .collect()
    };
    match class.kind {
        // Img 变体：stem = 去掉 .dat 与变体后缀的资源 md5
        "img_orig" | "img_hd" | "img_thumb" | "thumb_m" => {
            let Some(base) = name.strip_suffix(".dat") else {
                return from_dir();
            };
            let md5 = base
                .strip_suffix("_t_M")
                .or_else(|| base.strip_suffix("_h"))
                .or_else(|| base.strip_suffix("_t"))
                .unwrap_or(base);
            if let Some(res) = resource {
                if let Some(chats) = res.chats_by_md5(md5) {
                    return chats.to_vec();
                }
            }
            from_dir()
        }
        // 视频与封面：文件名 md5
        "video" | "video_thumb" => {
            let md5 = name
                .strip_suffix(".mp4")
                .or_else(|| name.strip_suffix("_thumb.jpg"))
                .unwrap_or(name);
            if let Some(res) = resource {
                if let Some(chats) = res.chats_by_md5(md5) {
                    return chats.to_vec();
                }
            }
            Vec::new()
        }
        // 聊天文件：文件名
        "file" => {
            if let Some(res) = resource {
                if let Some(chats) = res.chats_by_file(name) {
                    return chats.to_vec();
                }
            }
            Vec::new()
        }
        // Rec 内容等已有目录级归因
        _ => from_dir(),
    }
}

/// 按会话统计消息库占用（dbstat 虚表，只读快照）。密钥缺失的分片进 unavailable。
pub fn chat_db_bytes(sources: &Databases<'_>, book: &ContactBook) -> DbUsage {
    let mut usage = DbUsage {
        enabled: true,
        ..Default::default()
    };
    let map = md5_map(book);
    let shards: Vec<&crate::core::accounts::Db> = sources
        .dbs
        .iter()
        .filter(|db| {
            db.rel_path
                .strip_prefix("message/message_")
                .is_some_and(|rest| {
                    rest.strip_suffix(".db")
                        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
                })
        })
        .collect();
    for db in shards {
        let rel = db.rel_path.clone();
        let outcome = sources.read(&rel, |conn| {
            let mut stmt = conn.prepare("SELECT name, sum(pgsize) FROM dbstat GROUP BY name")?;
            let mut rows = stmt.query([])?;
            let mut chats = BTreeMap::<String, u64>::new();
            let mut overhead = 0u64;
            while let Some(row) = rows.next()? {
                let name: String = row.get(0)?;
                let bytes: u64 = row.get::<_, i64>(1)?.max(0) as u64;
                let md5 = if let Some(rest) = name.strip_prefix("Msg_") {
                    Some(rest.to_string())
                } else if let Some(rest) = name.strip_prefix("sqlite_autoindex_Msg_") {
                    rest.rsplit_once('_').map(|(head, _)| head.to_string())
                } else {
                    None
                };
                match md5.and_then(|m| map.get(&m).cloned()) {
                    Some(chat) => *chats.entry(chat).or_default() += bytes,
                    None => overhead += bytes,
                }
            }
            Ok((chats, overhead))
        });
        match outcome {
            Ok((chats, overhead)) => {
                usage.ok_shards += 1;
                for (chat, bytes) in chats {
                    *usage.chats.entry(chat).or_default() += bytes;
                }
                usage.overhead += overhead;
            }
            Err(_) => usage.unavailable_shards.push(rel),
        }
    }
    usage
}

fn md5_prefix(md5: &str) -> String {
    md5.chars().take(8).collect()
}

/// 汇总盘点（纯文件系统遍历；数据库侧统计由 with_db 单独补充）。
pub fn scan(
    account_root: &Path,
    wxid: &str,
    book: &ContactBook,
    resource: Option<&super::resource::ResourceIndex>,
) -> Result<Scan> {
    let walked = walk(account_root)?;
    let map = md5_map(book);
    let mut scan = Scan {
        wxid: wxid.to_string(),
        ..Default::default()
    };
    scan.layout_unknown = walked
        .top_dirs
        .iter()
        .filter(|d| !EXPECTED_TOP.contains(&d.as_str()))
        .cloned()
        .collect();
    let mut seen: HashMap<(u64, u64), (u64, Option<&'static str>)> = HashMap::new();
    for rec in walked.recs {
        let Some(class) = rec.class.as_ref() else {
            continue;
        };
        scan.files += 1;
        scan.logical += rec.size;
        scan.allocated += rec.size.div_ceil(BLOCK) * BLOCK;
        let entry = scan.by_category.entry(class.category).or_default();
        entry.add(rec.size);
        let kind_entry = scan.by_kind.entry(class.kind).or_default();
        kind_entry.add(rec.size);
        // 硬链接组：第二次出现起计入共享统计。
        let key = (rec.dev, rec.ino);
        if rec.ino != 0 && rec.nlink > 1 {
            let seen_entry = seen.entry(key).or_insert((0u64, None));
            if seen_entry.0 == 0 {
                seen_entry.0 = rec.size;
                seen_entry.1 = Some(class.kind);
                scan.shared.groups += 1;
                scan.shared.unique += rec.size;
            } else {
                scan.shared.files += 1;
                scan.shared.logical += rec.size;
                *scan.shared_by_kind.entry(class.kind).or_default() += rec.size;
            }
        }
        if class.category != "chat_media" {
            continue;
        }
        let owner_list = owners(class, &rec.rel, &map, resource);
        if owner_list.len() > 1 {
            scan.shared_content_files += 1;
        }
        if !owner_list.is_empty() {
            for owner in &owner_list {
                let per_chat = scan.chats.entry(owner.clone()).or_default();
                per_chat.entry(class.kind).or_default().add(rec.size);
            }
            if class.kind == "video" {
                scan.attributed_video.add(rec.size);
            } else if class.kind == "file" {
                scan.attributed_file.add(rec.size);
            }
        } else if class.chat_md5.is_some() {
            // attach 目录存在但联系人与资源库都无法解析
            if let Some(md5) = &class.chat_md5 {
                scan.unmatched_attach
                    .entry(md5.clone())
                    .or_default()
                    .add(rec.size);
            }
        } else if class.kind == "video" || class.kind == "video_thumb" {
            scan.unattributed_video.add(rec.size);
        } else if class.kind == "file" {
            scan.unattributed_file.add(rec.size);
        }
    }
    scan.dirs = walked.dirs;
    scan.symlinks = walked.symlinks;
    scan.read_errors = walked.read_errors;
    Ok(scan)
}

/// scan 之后补充数据库侧统计（需要消息库密钥）。
pub fn with_db(scan: &mut Scan, sources: &Databases<'_>, book: &ContactBook) {
    scan.db = chat_db_bytes(sources, book);
}

pub fn summary_value(scan: &Scan, generated_at: u64, book_loaded: bool) -> Value {
    let chats = scan
        .chats
        .iter()
        .map(|(u, kinds)| {
            let media: u64 = kinds.values().map(|c| c.logical).sum();
            json!({"username":u, "media_bytes":media})
        })
        .collect::<Vec<_>>();
    let unmatched: u64 = scan.unmatched_attach.values().map(|c| c.logical).sum();
    let attach: u64 = scan
        .chats
        .values()
        .flat_map(|k| k.values())
        .map(|c| c.logical)
        .sum::<u64>()
        + unmatched;
    json!({
        "wxid": scan.wxid,
        "generated_at": generated_at,
        "totals": {"files":scan.files, "dirs":scan.dirs, "symlinks":scan.symlinks,
            "logical_bytes":scan.logical, "allocated_bytes":scan.allocated,
            "read_errors":scan.read_errors},
        "allocated_note": "allocated≈du 口径（文件按 4KiB 块向上取整；不含目录项开销）",
        "by_category": scan.by_category,
        "by_kind": scan.by_kind,
        "chat_media_bytes": {"attach":attach, "video":scan.unattributed_video.logical, "file":scan.unattributed_file.logical},
        "dedupe": {"groups":scan.shared.groups, "shared_files":scan.shared.files,
            "shared_logical_bytes":scan.shared.logical, "unique_bytes":scan.shared.unique,
            "already_shared_logical_bytes":scan.shared.logical,
            "reclaimable_if_deduped":0,
            "note":"硬链接已共享同一份物理数据；shared_logical_bytes 是逻辑计数，不是可回收空间。本统计不对独立文件做内容哈希"},
        "attribution": {
            "resource_db": scan.attributed_video.files > 0 || scan.attributed_file.files > 0,
            "video": {"attributed_bytes": scan.attributed_video.logical,
                "unattributed_bytes": scan.unattributed_video.logical,
                "rate": (scan.attributed_video.logical as f64)
                    / ((scan.attributed_video.logical + scan.unattributed_video.logical).max(1) as f64)},
            "file": {"attributed_bytes": scan.attributed_file.logical,
                "unattributed_bytes": scan.unattributed_file.logical,
                "rate": (scan.attributed_file.logical as f64)
                    / ((scan.attributed_file.logical + scan.unattributed_file.logical).max(1) as f64)},
            "shared_content_files": scan.shared_content_files,
            "note": "resource_db=false 时运行 wxkit keys sync --scope media 以启用视频/文件归因",
        },
        "db": {"enabled":scan.db.enabled, "chats":scan.db.chats.len(), "overhead":scan.db.overhead,
            "ok_shards":scan.db.ok_shards, "unavailable_shards":scan.db.unavailable_shards},
        "unmatched_attach_dirs": scan.unmatched_attach.len(),
        "attach_dir_examples": scan.unmatched_attach.keys().take(8).map(|md5| md5_prefix(md5)).collect::<Vec<_>>(),
        "chats_count": scan.chats.len(),
        "book_loaded": book_loaded,
        "media_only_note": if book_loaded { Value::Null } else {
            json!("--media-only 模式未解密通讯录：会话归因不可用，attach 目录以 md5 展示") },
        "top_chats_preview": chats.into_iter().take(10).collect::<Vec<_>>(),
        "layout_unknown": scan.layout_unknown,
    })
}

pub fn chats_value(scan: &Scan, db: &DbUsage, book: &ContactBook, top: usize) -> Value {
    let mut rows: Vec<(String, u64)> = scan
        .chats
        .iter()
        .map(|(u, kinds)| {
            let media: u64 = kinds.values().map(|c| c.logical).sum();
            (u.clone(), media)
        })
        .collect();
    for (chat, bytes) in &db.chats {
        let row = rows.iter_mut().find(|(u, _)| u == chat);
        match row {
            Some((_, media)) => *media += bytes,
            None => rows.push((chat.clone(), *bytes)),
        }
    }
    rows.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    let listed = &rows[..top.min(rows.len())];
    let items: Vec<Value> = listed
        .iter()
        .map(|(u, total)| {
            let kinds = scan.chats.get(u);
            let media = kinds.map_or(0, |k| k.values().map(|c| c.logical).sum::<u64>());
            json!({
                "username": u,
                "display_name": book.name(u),
                "is_group": u.ends_with("@chatroom"),
                "media_bytes": media,
                "db_bytes": db.chats.get(u).copied().unwrap_or(0),
                "total_bytes": total,
            })
        })
        .collect();
    json!({
        "chats": items,
        "listed": items.len(),
        "total_chats": rows.len(),
        "db_ok_shards": db.ok_shards,
        "db_unavailable_shards": db.unavailable_shards,
        "note": if !db.enabled {
            "media-only 模式未读取消息库；需要每会话 db_bytes 时去掉 --media-only"
        } else if db.unavailable_shards.is_empty() {
            "全部消息分片已计入"
        } else {
            "部分消息分片缺少密钥，db_bytes 不完整；运行 wxkit keys sync --scope chat 后重试"
        },
    })
}

#[derive(Clone, Serialize)]
pub struct Item {
    pub rel: String,
    pub category: &'static str,
    pub kind: &'static str,
    pub size: u64,
    pub mtime: i64,
    pub date: String,
    pub nlink: u64,
    pub chat_username: Option<String>,
    pub chat_name: String,
    /// 同一 md5/文件名被多会话共享（清理会影响所有会话）。
    pub content_shared: bool,
}

pub struct Items {
    pub rows: Vec<Item>,
    pub total_files: u64,
    pub total_bytes: u64,
    pub shared_skipped: u64,
    pub shared_skipped_bytes: u64,
    pub truncated: bool,
}
#[derive(Default)]
pub struct ItemFilter {
    pub groups: Vec<Group>,
    pub chat: Option<String>,
    pub since: Option<i64>,
    pub until: Option<i64>,
    pub min_size: u64,
    pub max_size: Option<u64>,
    pub exts: Vec<String>,
    pub include_shared: bool,
}

impl ItemFilter {
    /// 空 groups = 全部可清理组（file/rec_file/db_*/misc 等永不在内）。
    fn matches_kind(&self, kind: &str) -> bool {
        if self.groups.is_empty() {
            group_of(kind).is_some()
        } else {
            self.groups
                .iter()
                .any(|group| group.kinds().contains(&kind))
        }
    }
}

fn make_item(rec: &Rec, class: &Class, owner: ChatOwner, book: &ContactBook) -> Item {
    let (chat_username, content_shared) = owner;
    Item {
        rel: rec.rel.clone(),
        category: class.category,
        kind: class.kind,
        size: rec.size,
        mtime: rec.mtime,
        date: date_string(rec.mtime),
        nlink: rec.nlink,
        chat_username: chat_username.clone(),
        chat_name: chat_username
            .as_deref()
            .map(|u| book.name(u).to_string())
            .unwrap_or_else(|| "未归因".to_string()),
        content_shared,
    }
}

/// 人类可读的日期（UTC）。
pub fn date_string(secs: i64) -> String {
    use time::macros::format_description;
    time::OffsetDateTime::from_unix_timestamp(secs)
        .ok()
        .and_then(|value| {
            value
                .date()
                .format(&format_description!("[year]-[month]-[day]"))
                .ok()
        })
        .unwrap_or_default()
}

/// 清理建议与预计释放（只读，基于 scan 聚合）。
pub fn plan_value(scan: &Scan) -> Value {
    let kind_bytes = |kind: &str| {
        scan.by_kind
            .get(kind)
            .map(|counts| counts.logical)
            .unwrap_or(0)
    };
    let kind_files = |kind: &str| {
        scan.by_kind
            .get(kind)
            .map(|counts| counts.files)
            .unwrap_or(0)
    };
    let sum_groups = |groups: &[Group]| -> (u64, u64, u64) {
        let mut files = 0u64;
        let mut logical = 0u64;
        let mut reclaimable = 0u64;
        for group in groups {
            for kind in group.kinds() {
                logical += kind_bytes(kind);
                files += kind_files(kind);
                let shared = scan.shared_by_kind.get(kind).copied().unwrap_or(0);
                reclaimable += kind_bytes(kind).saturating_sub(shared);
            }
        }
        (files, logical, reclaimable)
    };
    let suggested = sum_groups(&SUGGESTED);
    let window = sum_groups(&[
        Group::ImgOrig,
        Group::Rec,
        Group::Video,
        Group::Migrate,
        Group::Business,
    ]);
    let never_kinds = ["file", "rec_file", "rec_other", "attach_other"];
    let never: u64 = never_kinds.iter().map(|kind| kind_bytes(kind)).sum();
    let db_storage: u64 = scan
        .by_category
        .get("db_storage")
        .map(|counts| counts.logical)
        .unwrap_or(0);
    let misc: u64 = scan
        .by_category
        .get("misc")
        .map(|counts| counts.logical)
        .unwrap_or(0);
    json!({
        "wxid": scan.wxid,
        "suggested": {"groups": SUGGESTED.iter().map(|g| format!("{g:?}")).collect::<Vec<_>>(),
            "files": suggested.0, "logical_bytes": suggested.1, "reclaimable_bytes": suggested.2,
            "note": "低风险建议集：缩略图可再生（可能随浏览回填）、高清副本退回普通清晰度、缓存可重建"},
        "window_required": {"groups": ["ImgOrig","Rec","Video","Migrate","Business"],
            "files": window.0, "logical_bytes": window.1, "reclaimable_bytes": window.2,
            "note": "不可再生内容：需显式 --chat 或 --before 才可清理；chat_file 建议用 clean export-files 归档而非删除"},
        "never_clean": {"kinds": never_kinds, "bytes": never,
            "db_storage_bytes": db_storage, "misc_bytes": misc,
            "note": "聊天文件/库文件/未知内容永不在候选集；db_storage 只报告不清理"},
        "unattributed": {"video_bytes": scan.unattributed_video.logical, "file_bytes": scan.unattributed_file.logical,
            "note": "视频与聊天文件 v1 无会话归因，可按时间/大小清理"},
        "total_logical_bytes": scan.logical,
    })
}

/// 文件名扩展名（小写；无扩展名为空串）。
pub fn ext_of(rel: &str) -> String {
    let name = rel.rsplit('/').next().unwrap_or_default();
    name.rsplit_once('.')
        .map(|(_, ext)| ext.to_ascii_lowercase())
        .unwrap_or_default()
}

/// 文件级明细（storage files / clean plan 的数据源）。
pub fn collect_items(
    account_root: &Path,
    book: &ContactBook,
    filter: &ItemFilter,
    limit: usize,
    resource: Option<&super::resource::ResourceIndex>,
) -> Result<Items> {
    let walked = walk(account_root)?;
    let map = md5_map(book);
    let mut rows = Vec::new();
    let mut total_files = 0u64;
    let mut total_bytes = 0u64;
    let mut shared_skipped = 0u64;
    let mut shared_skipped_bytes = 0u64;
    for rec in walked.recs {
        let Some(class) = rec.class.as_ref() else {
            continue;
        };
        if !filter.matches_kind(class.kind) {
            continue;
        }
        if rec.nlink > 1 && !filter.include_shared {
            shared_skipped += 1;
            shared_skipped_bytes += rec.size;
            continue;
        }
        if rec.size < filter.min_size
            || filter.max_size.is_some_and(|max| rec.size > max)
            || filter.since.is_some_and(|since| rec.mtime < since)
            || filter.until.is_some_and(|until| rec.mtime > until)
        {
            continue;
        }
        if !filter.exts.is_empty()
            && !filter
                .exts
                .iter()
                .any(|e| e.eq_ignore_ascii_case(&ext_of(&rec.rel)))
        {
            continue;
        }
        let owner_list = owners(class, &rec.rel, &map, resource);
        let content_shared = owner_list.len() > 1;
        let chat_username = owner_list.first().cloned();
        if let Some(chat) = &filter.chat {
            if !owner_list.iter().any(|owner| owner == chat) {
                continue;
            }
        }
        total_files += 1;
        total_bytes += rec.size;
        if rows.len() < limit {
            rows.push(make_item(
                &rec,
                class,
                (chat_username.clone(), content_shared),
                book,
            ));
        } else if let Some(min_size) = rows.iter().map(|item| item.size).min() {
            // 保留"最大优先"的列表语义：容量满后仅当新条目更大时替换最小项。
            if min_size < rec.size {
                if let Some(index) = rows.iter().position(|item| item.size == min_size) {
                    rows[index] =
                        make_item(&rec, class, (chat_username.clone(), content_shared), book);
                }
            }
        }
    }
    rows.sort_by(|a, b| b.size.cmp(&a.size).then(a.rel.cmp(&b.rel)));
    let truncated = total_files > rows.len() as u64;
    Ok(Items {
        rows,
        total_files,
        total_bytes,
        shared_skipped,
        shared_skipped_bytes,
        truncated,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn class(rel: &str) -> Class {
        classify(rel).unwrap()
    }

    #[test]
    fn classify_attach_variants() {
        let c = class("msg/attach/abc123/2024-01/Img/deadbeef.dat");
        assert_eq!((c.category, c.kind), ("chat_media", "img_orig"));
        assert_eq!(c.chat_md5.as_deref(), Some("abc123"));
        let c = class("msg/attach/abc123/2024-01/Img/deadbeef_h.dat");
        assert_eq!(c.kind, "img_hd");
        let c = class("msg/attach/abc123/2024-01/Img/deadbeef_t.dat");
        assert_eq!(c.kind, "img_thumb");
        let c = class("msg/attach/abc123/2024-01/Img/deadbeef_t_M.dat");
        assert_eq!(c.kind, "thumb_m");
        let c = class("msg/attach/abc123/2024-01/Img/noext");
        assert_eq!(c.kind, "attach_other");
        let c = class("msg/attach/abc123/2024-13/Img/x.dat");
        assert_eq!(c.kind, "attach_other");
        let c = class("msg/attach/abc123/tmp/Img/x.dat");
        assert_eq!(c.kind, "attach_other");
        let c = class("msg/attach/abc123/.DS_Store");
        assert_eq!(c.kind, "attach_other");
    }

    #[test]
    fn classify_rec_video_file_and_misc() {
        assert_eq!(
            class("msg/attach/abc/2023-05/Rec/f44077/V/2.mp4").kind,
            "rec_video"
        );
        assert_eq!(
            class("msg/attach/abc/2023-05/Rec/f44077/F/x.pdf").kind,
            "rec_file"
        );
        assert_eq!(
            class("msg/attach/abc/2023-05/Rec/f44077/A/1").kind,
            "rec_audio"
        );
        assert_eq!(
            class("msg/attach/abc/2023-05/Rec/f44077/Z/1").kind,
            "rec_other"
        );
        assert_eq!(class("msg/video/2024-01/abc.mp4").kind, "video");
        assert_eq!(class("msg/video/2024-01/abc_thumb.jpg").kind, "video_thumb");
        assert_eq!(class("msg/file/2024-02/a.pdf").kind, "file");
        assert_eq!(class("cache/2026-11/x").kind, "cache");
        assert_eq!(class("temp/x").kind, "temp");
        assert_eq!(class("msg/migrate/x").kind, "migrate");
        assert_eq!(class("business/sns/x").kind, "business_sns");
        assert_eq!(class("business/zzz/x").kind, "business_other");
        assert_eq!(class("db_storage/message/message_0.db").kind, "db_message");
        assert_eq!(class("config/x").kind, "misc");
    }

    #[test]
    fn group_rules() {
        assert_eq!(group_of("thumb_m"), Some(Group::Thumb));
        assert_eq!(group_of("img_orig"), Some(Group::ImgOrig));
        assert_eq!(group_of("rec_file"), None);
        assert_eq!(group_of("file"), None);
        assert_eq!(group_of("db_message"), None);
        assert!(!Group::Thumb.needs_window());
        assert!(Group::Video.needs_window());
        assert_eq!(SUGGESTED.len(), 4);
    }

    #[test]
    fn date_validation() {
        assert!(date_ok("2024-01"));
        assert!(!date_ok("2024-13"));
        assert!(!date_ok("202401"));
    }
}
