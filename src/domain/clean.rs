use super::{
    contact::ContactBook,
    resource::ResourceIndex,
    storage::{self, Group, Rec},
};
use crate::core::paths::{self, outside_source};
use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fs::{self, File},
    io::{BufWriter, IsTerminal, Write},
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicU32, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

/// 清理候选只允许这些前缀（相对账号目录）。db_storage/config 等结构性内容永不在内。
pub const CLEANABLE_PREFIXES: &[&str] = &[
    "msg/attach/",
    "msg/video/",
    "msg/file/",
    "msg/migrate/",
    "cache/",
    "temp/",
    "business/",
];

/// 最近写入保护窗：24 小时内的文件一律不进候选（防与微信写入竞态）。
pub const RECENT_WINDOW_SECS: i64 = 86_400;
/// 无交互模式大批量的强制确认阈值。
pub const LARGE_BYTES: u64 = 20 * 1024 * 1024 * 1024;
pub const LARGE_FILES: u64 = 200_000;

#[derive(Serialize, Clone)]
pub struct Candidate {
    pub rel: String,
    pub kind: &'static str,
    pub size: u64,
    pub mtime: i64,
    pub mtime_ns: u128,
    pub ctime_ns: i128,
    pub dev: u64,
    pub ino: u64,
    pub date: String,
    pub nlink: u64,
    pub chat_username: Option<String>,
    pub chat_name: String,
    pub owners: Vec<String>,
    /// 同一内容被多会话共享（md5/文件名级；清理影响所有会话）。
    pub content_shared: bool,
    pub original_status: Option<&'static str>,
    pub replacement_rel: Option<String>,
}

#[derive(Serialize, Clone)]
pub struct Skip {
    pub rel: String,
    pub kind: &'static str,
    pub reason: String,
}

#[derive(Serialize)]
pub struct Selection {
    pub groups: Vec<Group>,
    pub items: Vec<Candidate>,
    pub skipped: Vec<Skip>,
    pub total_files: u64,
    pub total_bytes: u64,
    pub reclaimable_bytes: u64,
    pub shared_skipped: u64,
    pub shared_skipped_bytes: u64,
    pub summary: SelectionSummary,
    #[serde(skip)]
    thumbnail_chats: BTreeMap<String, BTreeMap<&'static str, FileTotals>>,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Selector {
    pub groups: Vec<Group>,
    pub chats: BTreeSet<String>,
    pub chat_groups: BTreeMap<String, Vec<Group>>,
    pub protected_chats: BTreeSet<String>,
    pub since: Option<i64>,
    pub until: Option<i64>,
    pub min_size: u64,
    pub max_size: Option<u64>,
    pub exts: Vec<String>,
    pub include_shared: bool,
    pub allow_recent: bool,
    pub allow_unverified_thumbs: bool,
    pub details: bool,
}

#[derive(Clone, Copy, Default, Serialize)]
pub struct FileTotals {
    pub files: u64,
    pub bytes: u64,
}

impl FileTotals {
    fn add(&mut self, bytes: u64) {
        self.files += 1;
        self.bytes += bytes;
    }
}

#[derive(Serialize)]
pub struct ChatSummary {
    pub username: String,
    pub display_name: String,
    pub is_group: bool,
    pub same_name: bool,
    pub files: u64,
    pub bytes: u64,
    pub by_kind: BTreeMap<&'static str, FileTotals>,
    pub thumbnails_by_status: BTreeMap<&'static str, FileTotals>,
}

#[derive(Default, Serialize)]
pub struct SelectionSummary {
    pub chats: Vec<ChatSummary>,
    pub by_kind: BTreeMap<&'static str, FileTotals>,
    pub unassigned: BTreeMap<&'static str, FileTotals>,
    pub shared: BTreeMap<&'static str, FileTotals>,
    pub skipped_by_reason: BTreeMap<&'static str, FileTotals>,
    pub thumbnails_by_status: BTreeMap<&'static str, FileTotals>,
    pub read_errors: u64,
}

pub fn in_cleanable_scope(rel: &str) -> bool {
    CLEANABLE_PREFIXES
        .iter()
        .any(|prefix| rel.starts_with(prefix))
}

/// 同目录、同资源名的原件或高清版本才算可确认的替代文件。
pub fn thumbnail_replacement_paths(rel: &str, kind: &str) -> Vec<(String, &'static str)> {
    match kind {
        "img_thumb" | "thumb_m" => rel
            .strip_suffix(if kind == "img_thumb" {
                "_t.dat"
            } else {
                "_t_M.dat"
            })
            .map(|stem| {
                vec![
                    (format!("{stem}.dat"), "local-original"),
                    (format!("{stem}_h.dat"), "local-alternative"),
                ]
            })
            .unwrap_or_default(),
        "video_thumb" => rel
            .strip_suffix("_thumb.jpg")
            .or_else(|| rel.strip_suffix("_thumb.png"))
            .map(|stem| vec![(format!("{stem}.mp4"), "local-original")])
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

fn scope_file(account_root: &Path, rel: &str) -> Option<fs::Metadata> {
    if !in_cleanable_scope(rel)
        || rel
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
        || rel.contains(['\\', ':'])
    {
        return None;
    }
    let path = account_root.join(rel);
    if path.canonicalize().ok()? != path {
        return None;
    }
    let meta = path.symlink_metadata().ok()?;
    meta.is_file().then_some(meta)
}

/// 复核同名替代文件存在、非空且位于已解析的账号目录内。
pub fn valid_replacement(account_root: &Path, replacement_rel: &str) -> bool {
    scope_file(account_root, replacement_rel).is_some_and(|meta| meta.len() > 0)
}

fn note_skip(
    summary: &mut SelectionSummary,
    skipped: &mut Vec<Skip>,
    details: bool,
    file: &Rec,
    kind: &'static str,
    reason: &'static str,
) {
    summary
        .skipped_by_reason
        .entry(reason)
        .or_default()
        .add(file.size);
    if details {
        skipped.push(Skip {
            rel: file.rel.clone(),
            kind,
            reason: reason.to_string(),
        });
    }
}

impl Selection {
    fn refresh_totals(&mut self, book: &ContactBook) {
        self.total_files = self.items.len() as u64;
        self.total_bytes = 0;
        self.reclaimable_bytes = 0;
        self.summary.by_kind.clear();
        let mut name_counts = HashMap::<&str, usize>::new();
        for username in book.usernames() {
            *name_counts.entry(book.name(username)).or_default() += 1;
        }
        let new_chat = |username: &str| {
            let name = book.name(username);
            ChatSummary {
                username: username.to_string(),
                display_name: name.to_string(),
                is_group: username.ends_with("@chatroom"),
                same_name: name_counts.get(name).is_some_and(|count| *count > 1),
                files: 0,
                bytes: 0,
                by_kind: BTreeMap::new(),
                thumbnails_by_status: self
                    .thumbnail_chats
                    .get(username)
                    .cloned()
                    .unwrap_or_default(),
            }
        };
        let mut chats: BTreeMap<_, _> = self
            .thumbnail_chats
            .keys()
            .map(|username| (username.as_str(), new_chat(username)))
            .collect();
        for item in &self.items {
            self.total_bytes += item.size;
            if item.nlink <= 1 {
                self.reclaimable_bytes += item.size;
            }
            self.summary
                .by_kind
                .entry(item.kind)
                .or_default()
                .add(item.size);
            if let Some(username) = item
                .chat_username
                .as_deref()
                .filter(|_| !item.content_shared && item.nlink <= 1)
            {
                let chat = chats.entry(username).or_insert_with(|| new_chat(username));
                chat.files += 1;
                chat.bytes += item.size;
                chat.by_kind.entry(item.kind).or_default().add(item.size);
            }
        }
        self.summary.chats = chats.into_values().collect();
        self.summary
            .chats
            .sort_by(|a, b| b.bytes.cmp(&a.bytes).then(a.username.cmp(&b.username)));
    }

    /// 保存清单只允许原先批准的身份与会话归属继续执行。
    pub fn retain_approved(
        &mut self,
        book: &ContactBook,
        details: bool,
        mut keep: impl FnMut(&Candidate) -> bool,
    ) {
        self.items.retain(|item| {
            if keep(item) {
                return true;
            }
            self.summary
                .skipped_by_reason
                .entry("plan-changed")
                .or_default()
                .add(item.size);
            if details {
                self.skipped.push(Skip {
                    rel: item.rel.clone(),
                    kind: item.kind,
                    reason: "plan-changed".to_string(),
                });
            }
            false
        });
        self.refresh_totals(book);
    }
}

/// 从文件系统遍历构造清理候选。窗口类组必须显式给出 --chat 或 --before。
pub fn select(
    account_root: &Path,
    book: &ContactBook,
    selector: &Selector,
    now: i64,
    resource: Option<&ResourceIndex>,
) -> Result<Selection> {
    let walked = storage::walk(account_root)?;
    let replacements: HashSet<&str> = walked
        .recs
        .iter()
        .filter(|rec| {
            rec.size > 0
                && rec
                    .class
                    .as_ref()
                    .is_some_and(|class| matches!(class.kind, "img_orig" | "img_hd" | "video"))
        })
        .map(|rec| rec.rel.as_str())
        .collect();
    let mut selection =
        select_records(&walked.recs, book, selector, now, resource, false, |rel| {
            replacements.contains(rel)
        })?;
    selection.summary.read_errors = walked.read_errors;
    Ok(selection)
}

/// 执行保存清单前只读取已批准的路径及其替代文件。
pub fn select_paths<'a>(
    account_root: &Path,
    book: &ContactBook,
    selector: &Selector,
    now: i64,
    resource: Option<&ResourceIndex>,
    paths: impl IntoIterator<Item = &'a str>,
) -> Result<Selection> {
    let account_root = account_root.canonicalize()?;
    let mut missing = Vec::new();
    let records: Vec<_> = paths
        .into_iter()
        .filter_map(|rel| {
            if let Some(meta) = scope_file(&account_root, rel) {
                Some(storage::record(rel.to_string(), &meta))
            } else {
                missing.push(rel);
                None
            }
        })
        .collect();
    let mut selection = select_records(&records, book, selector, now, resource, true, |rel| {
        valid_replacement(&account_root, rel)
    })?;
    if !missing.is_empty() {
        selection.summary.skipped_by_reason.insert(
            "plan-missing-or-invalid",
            FileTotals {
                files: missing.len() as u64,
                bytes: 0,
            },
        );
        if selector.details {
            selection
                .skipped
                .extend(missing.into_iter().map(|rel| Skip {
                    rel: rel.to_string(),
                    kind: storage::classify(rel).map_or("unknown", |class| class.kind),
                    reason: "plan-missing-or-invalid".to_string(),
                }));
        }
    }
    Ok(selection)
}

fn select_records(
    records: &[Rec],
    book: &ContactBook,
    selector: &Selector,
    now: i64,
    resource: Option<&ResourceIndex>,
    approved_only: bool,
    replacement_exists: impl Fn(&str) -> bool,
) -> Result<Selection> {
    let scoped = !selector.chats.is_empty() || !selector.chat_groups.is_empty();
    let global_groups = if selector.chats.is_empty() && scoped {
        Vec::new()
    } else if selector.groups.is_empty() {
        storage::SUGGESTED.to_vec()
    } else {
        selector.groups.clone()
    };
    let mut groups = global_groups.clone();
    for group in selector.chat_groups.values().flatten() {
        if !groups.contains(group) {
            groups.push(*group);
        }
    }
    for group in &groups {
        if group.needs_window() && !scoped && selector.until.is_none() {
            bail!("{group:?} 类内容需要指定 --chat 或 --before 才能清理（防止误删全量）");
        }
    }
    let owner_selected = |owner: &str, group| {
        if let Some(groups) = selector.chat_groups.get(owner) {
            groups.contains(&group)
        } else {
            selector.chats.contains(owner) && global_groups.contains(&group)
        }
    };
    let map = storage::md5_map(book);
    let mut summary = SelectionSummary::default();
    let mut thumbnail_chats: BTreeMap<String, BTreeMap<&'static str, FileTotals>> = BTreeMap::new();
    let mut items = Vec::new();
    let mut skipped = Vec::new();
    let mut shared_skipped = FileTotals::default();
    let mut moving = HashSet::new();
    let is_thumbnail = |rec: &Rec| {
        rec.class
            .as_ref()
            .is_some_and(|class| matches!(class.kind, "img_thumb" | "thumb_m" | "video_thumb"))
    };
    // 先确定将移动的原件，供后续缩略图匹配时排除。
    let ordered = records
        .iter()
        .filter(|rec| !is_thumbnail(rec))
        .chain(records.iter().filter(|rec| is_thumbnail(rec)));
    for rec in ordered {
        let Some(class) = rec.class.as_ref() else {
            if approved_only {
                note_skip(
                    &mut summary,
                    &mut skipped,
                    selector.details,
                    rec,
                    "unknown",
                    "plan-no-longer-eligible",
                );
            }
            continue;
        };
        let Some(group) = storage::group_of(class.kind) else {
            if approved_only {
                note_skip(
                    &mut summary,
                    &mut skipped,
                    selector.details,
                    rec,
                    class.kind,
                    "plan-no-longer-eligible",
                );
            }
            continue;
        };
        if !groups.contains(&group)
            || !in_cleanable_scope(&rec.rel)
            || selector.since.is_some_and(|since| rec.mtime < since)
            || selector.until.is_some_and(|until| rec.mtime > until)
            || rec.size < selector.min_size
            || selector.max_size.is_some_and(|max| rec.size > max)
            || (!selector.exts.is_empty()
                && !selector
                    .exts
                    .iter()
                    .any(|ext| ext.eq_ignore_ascii_case(&storage::ext_of(&rec.rel))))
        {
            if approved_only {
                note_skip(
                    &mut summary,
                    &mut skipped,
                    selector.details,
                    rec,
                    class.kind,
                    "plan-no-longer-eligible",
                );
            }
            continue;
        }

        let owners = storage::owners(class, &rec.rel, &map, resource);
        let dir_owner = class.chat_md5.as_ref().and_then(|md5| map.get(md5));
        let shared = owners.len() > 1 || rec.nlink > 1;
        let unassigned = owners.is_empty();
        if shared {
            summary.shared.entry(class.kind).or_default().add(rec.size);
        }
        if unassigned {
            summary
                .unassigned
                .entry(class.kind)
                .or_default()
                .add(rec.size);
        }

        let reason = if owners
            .iter()
            .chain(dir_owner)
            .any(|owner| selector.protected_chats.contains(owner))
        {
            Some("protected-chat")
        } else if dir_owner.is_some_and(|owner| !owners.contains(owner)) {
            Some("conflicting-chat")
        } else if unassigned && (scoped || !selector.protected_chats.is_empty()) {
            Some("unassigned-chat")
        } else if scoped && !owners.iter().any(|owner| owner_selected(owner, group)) {
            Some("other-chat")
        } else if !selector.allow_recent && now.saturating_sub(rec.mtime) < RECENT_WINDOW_SECS {
            Some("recent-24h")
        } else if rec.nlink > 1
            && (!selector.include_shared || !selector.protected_chats.is_empty())
        {
            Some("shared-hardlink")
        } else if owners.len() > 1
            && (!selector.include_shared
                || (scoped && !owners.iter().all(|owner| owner_selected(owner, group))))
        {
            Some("shared-content")
        } else {
            None
        };
        if let Some(reason) = reason {
            if matches!(reason, "shared-hardlink" | "shared-content") {
                shared_skipped.add(rec.size);
            }
            note_skip(
                &mut summary,
                &mut skipped,
                selector.details,
                rec,
                class.kind,
                reason,
            );
            continue;
        }

        let (mut original_status, mut replacement_rel) = (None, None);
        if group == Group::Thumb {
            let alternatives = thumbnail_replacement_paths(&rec.rel, class.kind);
            let status = if let Some((rel, status)) = alternatives
                .iter()
                .find(|(rel, _)| !moving.contains(rel.as_str()) && replacement_exists(rel))
            {
                replacement_rel = Some(rel.clone());
                *status
            } else if alternatives.is_empty() {
                "unrecognized-thumbnail"
            } else if alternatives
                .iter()
                .any(|(rel, _)| moving.contains(rel.as_str()))
            {
                "replacement-also-selected"
            } else {
                "no-local-original"
            };
            original_status = Some(status);
            summary
                .thumbnails_by_status
                .entry(status)
                .or_default()
                .add(rec.size);
            if let [owner] = owners.as_slice() {
                thumbnail_chats
                    .entry(owner.clone())
                    .or_default()
                    .entry(status)
                    .or_default()
                    .add(rec.size);
            }
            if replacement_rel.is_none() && !selector.allow_unverified_thumbs {
                note_skip(
                    &mut summary,
                    &mut skipped,
                    selector.details,
                    rec,
                    class.kind,
                    status,
                );
                continue;
            }
        } else if matches!(class.kind, "img_orig" | "img_hd" | "video") {
            moving.insert(rec.rel.as_str());
        }

        let chat_username = owners.first().cloned();
        let chat_name = chat_username
            .as_deref()
            .map_or("未归属", |username| book.name(username))
            .to_string();
        items.push(Candidate {
            rel: rec.rel.clone(),
            kind: class.kind,
            size: rec.size,
            mtime: rec.mtime,
            mtime_ns: rec.mtime_ns,
            ctime_ns: rec.ctime_ns,
            dev: rec.dev,
            ino: rec.ino,
            date: storage::date_string(rec.mtime),
            nlink: rec.nlink,
            chat_username,
            chat_name,
            content_shared: owners.len() > 1,
            owners,
            original_status,
            replacement_rel,
        });
    }

    items.sort_by(|a, b| b.size.cmp(&a.size).then(a.rel.cmp(&b.rel)));
    let mut selection = Selection {
        groups,
        items,
        skipped,
        total_files: 0,
        total_bytes: 0,
        reclaimable_bytes: 0,
        shared_skipped: shared_skipped.files,
        shared_skipped_bytes: shared_skipped.bytes,
        summary,
        thumbnail_chats,
    };
    selection.refresh_totals(book);
    Ok(selection)
}

fn batch_id() -> String {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{nanos:x}-{:04x}", COUNTER.fetch_add(1, Ordering::Relaxed))
}

#[cfg(unix)]
fn same_volume(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (fs::metadata(a), fs::metadata(b)) {
        (Ok(a), Ok(b)) => a.dev() == b.dev(),
        _ => false,
    }
}

#[cfg(windows)]
fn volume_prefix(path: &Path) -> String {
    match path.canonicalize() {
        Ok(resolved) => {
            let text = resolved.to_string_lossy().to_lowercase();
            if let Some(rest) = text.strip_prefix(r"\\?\unc\") {
                rest.split('\\').take(2).collect::<Vec<_>>().join("\\")
            } else if let Some(rest) = text.strip_prefix(r"\\?\") {
                rest.split('\\').next().unwrap_or_default().to_string()
            } else {
                text
            }
        }
        Err(_) => String::new(),
    }
}

#[cfg(windows)]
fn same_volume(a: &Path, b: &Path) -> bool {
    !volume_prefix(a).is_empty() && volume_prefix(a) == volume_prefix(b)
}

/// 隔离区选址：同卷优先（rename 瞬时且原子）。显式路径必须在微信数据根之外。
pub fn choose_quarantine(
    root: &Path,
    account_root: &Path,
    data_dir: &Path,
    explicit: Option<&Path>,
) -> Result<PathBuf> {
    let account_root = paths::resolve(account_root)?;
    let root = paths::resolve(root)?;
    if let Some(path) = explicit.map(paths::resolve).transpose()? {
        for ancestor in path.ancestors() {
            ensure!(ancestor != root, "--quarantine-dir 不能位于微信数据目录内");
        }
        fs::create_dir_all(&path)?;
        ensure!(
            same_volume(&path, &account_root),
            "--quarantine-dir 必须与微信数据目录同一磁盘卷"
        );
        return Ok(path);
    }
    let mut candidates = vec![data_dir.join("quarantine")];
    if let Some(parent) = account_root.parent() {
        candidates.push(parent.join("wxkit-quarantine"));
    }
    for candidate in &candidates {
        if fs::create_dir_all(candidate).is_err() {
            continue;
        }
        if !same_volume(candidate, &account_root) {
            continue;
        }
        let resolved = paths::resolve(candidate)?;
        ensure!(!resolved.starts_with(&root), "隔离区不能位于微信数据目录内");
        return Ok(resolved);
    }
    bail!("隔离区必须与微信数据目录同一磁盘卷，请用 --quarantine-dir 指定同卷路径")
}

#[cfg(windows)]
fn win_long(path: &Path) -> PathBuf {
    let text = path.as_os_str().to_string_lossy();
    if text.starts_with(r"\\?\") {
        path.to_path_buf()
    } else if let Some(stripped) = text.strip_prefix(r"\\") {
        PathBuf::from(format!(r"\\?\UNC\{stripped}"))
    } else {
        PathBuf::from(format!(r"\\?\{text}"))
    }
}

#[cfg(not(windows))]
fn win_long(path: &Path) -> PathBuf {
    path.to_path_buf()
}

#[derive(Serialize)]
pub struct Batch {
    pub id: String,
    pub dir: PathBuf,
    pub manifest: PathBuf,
}

#[derive(Serialize)]
pub struct RunReport {
    pub batch: String,
    pub moved: u64,
    pub moved_bytes: u64,
    pub isolated_bytes: u64,
    pub released_bytes: u64,
    pub resumed: bool,
    pub reclaimable_bytes: u64,
    pub skipped: Vec<Skip>,
    pub dirs_removed: Vec<String>,
    pub quarantined_at: String,
    pub status: String,
}

fn open_journal(path: &Path) -> Result<File> {
    if let Ok(meta) = fs::symlink_metadata(path) {
        ensure!(meta.is_file(), "执行日志路径无效");
    }
    fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .with_context(|| format!("无法打开执行日志 {}", path.display()))
}

fn sha256_hex(path: &Path) -> Result<String> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let mut file = File::open(win_long(path))?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

/// 建批次目录并写入 plan（manifest.jsonl + batch.json）。落盘发生在确认之后、移动之前。
pub fn create_batch(
    quarantine: &Path,
    wxid: &str,
    account_root: &Path,
    selection: &Selection,
) -> Result<Batch> {
    let id = batch_id();
    ensure!(safe_component(wxid), "账号目录名无效");
    let account_dir = quarantine.join(wxid);
    ensure_real_dirs(quarantine, Path::new(wxid))?;
    let dir = account_dir.join(&id);
    fs::create_dir(&dir).context("无法新建隔离批次目录")?;
    let manifest_path = dir.join("manifest.jsonl");
    let file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&manifest_path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&manifest_path, fs::Permissions::from_mode(0o600))?;
    }
    let mut writer = BufWriter::new(&file);
    let meta = json!({
        "type": "meta", "v": 2, "batch": id, "wxid": wxid,
        "root": account_root.to_string_lossy(),
        "created_at": crate::core::paths::now(),
        "planned": selection.items.len(),
        "planned_bytes": selection.total_bytes,
    });
    writeln!(writer, "{meta}")?;
    for (index, candidate) in selection.items.iter().enumerate() {
        let entry = json!({
            "type": "entry", "id": index, "rel": candidate.rel, "kind": candidate.kind,
            "size": candidate.size, "mtime": candidate.mtime, "nlink": candidate.nlink,
            "chat": candidate.chat_username,
            "identity": {
                "dev": candidate.dev, "ino": candidate.ino,
                "mtime_ns": candidate.mtime_ns, "ctime_ns": candidate.ctime_ns,
            },
            "replacement_rel": candidate.replacement_rel,
        });
        writeln!(writer, "{entry}")?;
    }
    writer.flush()?;
    writer.get_ref().sync_data()?;
    drop(writer);
    write_batch_json(&dir, &id, wxid, account_root, quarantine, selection)?;
    #[cfg(unix)]
    {
        // 让目录项与已同步的清单文件一起落盘。
        File::open(&dir)?.sync_all()?;
        File::open(&account_dir)?.sync_all()?;
    }
    Ok(Batch {
        id,
        dir,
        manifest: manifest_path,
    })
}

fn write_batch_json(
    dir: &Path,
    id: &str,
    wxid: &str,
    account_root: &Path,
    quarantine: &Path,
    selection: &Selection,
) -> Result<()> {
    let value = json!({
        "v": 2, "batch": id, "wxid": wxid,
        "root": account_root.to_string_lossy(),
        "quarantine": quarantine.to_string_lossy(),
        "created_at": crate::core::paths::now(),
        "status": "running",
        "planned": selection.items.len(),
        "planned_bytes": selection.total_bytes,
    });
    write_new(dir.join("batch.json"), &serde_json::to_vec_pretty(&value)?)
}

fn write_new(path: PathBuf, bytes: &[u8]) -> Result<()> {
    let tmp = tempfile::NamedTempFile::new_in(path.parent().context("批次目录无效")?)?;
    tmp.as_file().write_all(bytes)?;
    tmp.as_file().sync_all()?;
    tmp.persist(path)?;
    Ok(())
}

/// 逐文件复核并移动到隔离区。初次执行和续跑都使用同一份持久化清单。
pub fn execute(account_root: &Path, batch: &Batch, hash: bool) -> Result<RunReport> {
    let meta = require_running_batch(account_root, &batch.dir)?;
    update_batch_fields(&batch.dir, |value| value["hash"] = json!(hash))?;
    execute_batch(account_root, &batch.dir, &meta, hash, false)
}

pub fn resume(account_root: &Path, batch_dir: &Path) -> Result<RunReport> {
    let meta = require_running_batch(account_root, batch_dir)?;
    let hash = match meta["hash"].as_bool() {
        Some(hash) => hash,
        None => !journal_digests(batch_dir)?.is_empty(),
    };
    execute_batch(account_root, batch_dir, &meta, hash, true)
}

fn require_running_batch(account_root: &Path, batch_dir: &Path) -> Result<Value> {
    let meta = read_batch_json(batch_dir)?;
    ensure!(meta["status"] == "running", "批次不处于可续跑状态");
    let recorded = meta["root"].as_str().context("批次缺少 root")?;
    ensure!(
        paths::resolve(Path::new(recorded))? == paths::resolve(account_root)?,
        "批次的微信账号目录与当前账号不一致"
    );
    Ok(meta)
}

fn execute_batch(
    account_root: &Path,
    batch_dir: &Path,
    batch: &Value,
    hash: bool,
    resuming: bool,
) -> Result<RunReport> {
    let account_root = paths::resolve(account_root)?;
    let batch_dir = batch_dir.canonicalize()?;
    let entries = read_entries(&batch_dir)?;
    let batch_id = batch["batch"].as_str().context("批次缺少 ID")?;
    let planned_bytes = entries
        .iter()
        .try_fold(0u64, |bytes, entry| bytes.checked_add(entry.size));
    ensure!(
        batch["planned"].as_u64() == Some(entries.len() as u64)
            && planned_bytes.is_some()
            && batch["planned_bytes"].as_u64() == planned_bytes,
        "批次与清单的文件数或字节数不一致"
    );
    let journal_file = open_journal(&batch_dir.join("journal.jsonl"))?;
    let mut journal = BufWriter::new(&journal_file);
    let mut moved = 0u64;
    let mut moved_bytes = 0u64;
    let mut reclaimable = 0u64;
    let mut skipped = Vec::new();
    let show_progress = std::io::stderr().is_terminal() && entries.len() >= 20_000;
    let mut moved_entries = Vec::new();

    macro_rules! fatal {
        ($reason:expr) => {{
            let _ = journal.flush();
            let _ = journal_file.sync_all();
            let reason = $reason;
            let failures = fatal_rollback(
                &batch_dir, &account_root, &mut moved_entries, &reason, resuming,
            );
            if !failures.is_empty() {
                bail!("清理已中止，部分文件回滚失败：{reason}，请核对批次 {batch_id}");
            }
            bail!("清理已中止并回滚本次移动：{reason}");
        }};
    }

    for entry in &entries {
        if show_progress && entry.id > 0 && entry.id.is_multiple_of(20_000) {
            eprintln!(
                "微信清理中：已处理 {}/{} 个文件，已隔离 {moved} 个",
                entry.id,
                entries.len()
            );
        }
        let kind = storage::classify(&entry.rel)
            .context("清单文件类型无效")?
            .kind;
        let mut skip = |reason: &str| -> Result<()> {
            skipped.push(Skip {
                rel: entry.rel.clone(),
                kind,
                reason: reason.into(),
            });
            log_skip(&mut journal, entry.id, reason)
        };
        let origin = account_root.join(&entry.rel);
        let target = batch_dir.join(&entry.rel);
        let origin_meta = match batch_file(&origin) {
            Ok(meta) => meta,
            Err(_) => {
                skip("unsafe-source")?;
                continue;
            }
        };
        let target_meta = match batch_file(&target) {
            Ok(meta) => meta,
            Err(_) => {
                skip("unsafe-quarantine-path")?;
                continue;
            }
        };
        if let Some(meta) = target_meta {
            if resuming && entry.matches(&meta, true) {
                moved += 1;
                moved_bytes += entry.size;
                if entry.nlink <= 1 {
                    reclaimable += entry.size;
                }
                if origin_meta.is_some() {
                    // 微信可能重建了同路径文件。保留原位和已隔离的两份数据。
                    skip("quarantine-conflict")?;
                }
            } else {
                skip("quarantine-conflict")?;
            }
            continue;
        }
        let Some(meta) = origin_meta else {
            skip("vanished")?;
            continue;
        };
        if is_placeholder(&meta) {
            skip("cloud-placeholder")?;
            continue;
        }
        if !entry.matches(&meta, false) {
            skip("changed-since-plan")?;
            continue;
        }
        if let Some(replacement) = &entry.replacement_rel {
            if !valid_replacement(&account_root, replacement) {
                skip("replacement-vanished")?;
                continue;
            }
        }
        let parent = Path::new(&entry.rel)
            .parent()
            .context("清单路径缺少父目录")?;
        if ensure_real_dirs(&batch_dir, parent).is_err() {
            skip("quarantine-mkdir")?;
            continue;
        }
        let digest = if hash {
            match sha256_hex(&origin) {
                Ok(value) => Some(value),
                Err(_) => {
                    skip("hash-failed")?;
                    continue;
                }
            }
        } else {
            None
        };
        // 位置对账使用已同步的 manifest。哈希由本次计算，在移动前同步。
        let event = json!({
            "type": "entry", "id": entry.id, "rel": entry.rel, "kind": kind,
            "size": entry.size, "mtime": entry.mtime, "nlink": entry.nlink, "sha256": digest,
        });
        if let Err(error) = writeln!(journal, "{event}") {
            fatal!(format!("写入执行日志失败: {error}"));
        }
        if hash {
            if let Err(error) = journal.flush().and_then(|()| journal_file.sync_data()) {
                fatal!(format!("同步文件哈希失败: {error}"));
            }
        }
        match fs::rename(win_long(&origin), win_long(&target)) {
            Ok(()) => {
                moved += 1;
                moved_bytes += entry.size;
                if entry.nlink <= 1 {
                    reclaimable += entry.size;
                }
                moved_entries.push(entry.rel.clone());
            }
            Err(error) => match soft_reason(&error) {
                Some(reason) => {
                    skipped.push(Skip {
                        rel: entry.rel.clone(),
                        kind,
                        reason: reason.clone(),
                    });
                    log_skip(&mut journal, entry.id, &reason)?;
                }
                None => fatal!(format!("rename 失败: {error}")),
            },
        }
    }
    let dirs_removed = prune_empty_dirs(&account_root, &entries);
    for rel in &dirs_removed {
        let line = json!({"type": "dir", "rel": rel});
        writeln!(journal, "{line}")?;
    }
    journal.flush()?;
    journal_file.sync_all()?;
    update_batch_fields(&batch_dir, |value| {
        value["status"] = json!("done");
        value["moved"] = json!(moved);
        value["moved_bytes"] = json!(moved_bytes);
        value["isolated_bytes"] = json!(moved_bytes);
        value["released_bytes"] = json!(0);
        value["reclaimable_bytes"] = json!(reclaimable);
        value["skipped"] = json!(skipped.len());
        value["finished_at"] = json!(paths::now());
    })?;
    let quarantine_display = batch_dir
        .parent()
        .and_then(Path::parent)
        .unwrap_or(&batch_dir);
    Ok(RunReport {
        batch: batch_id.to_string(),
        moved,
        moved_bytes,
        isolated_bytes: moved_bytes,
        released_bytes: 0,
        resumed: resuming,
        reclaimable_bytes: reclaimable,
        skipped,
        dirs_removed,
        quarantined_at: quarantine_display.to_string_lossy().into_owned(),
        status: "done".to_string(),
    })
}

/// 只读取清单中原路径上的普通文件。遇到符号链接或路径解析漂移则拒绝。
fn batch_file(path: &Path) -> Result<Option<fs::Metadata>> {
    let meta = match fs::symlink_metadata(win_long(path)) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    ensure!(meta.is_file(), "清单路径不是普通文件");
    ensure!(win_long(path).canonicalize()? == path, "清单路径包含重定向");
    Ok(Some(meta))
}

fn update_batch_fields(dir: &Path, patch: impl FnOnce(&mut Value)) -> Result<()> {
    let path = dir.join("batch.json");
    let mut value: Value = serde_json::from_slice(&fs::read(&path)?)?;
    patch(&mut value);
    write_new(path, &serde_json::to_vec_pretty(&value)?)
}

fn soft_reason(error: &std::io::Error) -> Option<String> {
    let raw = error.raw_os_error();
    let kind = error.kind();
    if matches!(
        kind,
        std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
    ) {
        return Some(format!("{kind}"));
    }
    // EBUSY(16, unix) / ERROR_ACCESS_DENIED(5)、ERROR_SHARING_VIOLATION(32)、
    // ERROR_LOCK_VIOLATION(33)、EXDEV(18)
    if matches!(raw, Some(5) | Some(16) | Some(18) | Some(32) | Some(33)) {
        return Some(format!("busy-or-denied({raw:?})"));
    }
    None
}

#[cfg(windows)]
fn is_placeholder(meta: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const OFFLINE: u32 = 0x1000;
    const RECALL_ON_OPEN: u32 = 0x4_0000;
    const RECALL_ON_DATA_ACCESS: u32 = 0x40_0000;
    let attrs = meta.file_attributes();
    attrs & (OFFLINE | RECALL_ON_OPEN | RECALL_ON_DATA_ACCESS) != 0
}

#[cfg(not(windows))]
fn is_placeholder(_meta: &fs::Metadata) -> bool {
    false
}

fn log_skip(writer: &mut impl Write, id: usize, reason: &str) -> Result<()> {
    let line = json!({"type": "skip", "id": id, "reason": reason});
    writeln!(writer, "{line}")?;
    Ok(())
}

/// 致命错误后只回滚当前进程移动的文件。续跑已有的隔离文件仍可恢复。
fn fatal_rollback(
    batch_dir: &Path,
    account_root: &Path,
    moved_entries: &mut Vec<String>,
    reason: &str,
    resuming: bool,
) -> Vec<String> {
    let mut failures = Vec::new();
    for rel in moved_entries.drain(..).rev() {
        let target = batch_dir.join(&rel);
        let origin = account_root.join(&rel);
        if !target.try_exists().unwrap_or(false) {
            continue;
        }
        if origin.try_exists().unwrap_or(false) {
            // 逆向期间目标被重建：挪入 lost-found，绝不覆盖。
            let safe = batch_dir.join("lost-found").join(&rel);
            if let Some(parent) = safe.parent() {
                let _ = fs::create_dir_all(parent);
            }
            let _ = fs::rename(&target, &safe);
            continue;
        }
        if let Some(parent) = origin.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Err(error) = fs::rename(&target, &origin) {
            failures.push(format!("{rel}: {error}"));
        }
    }
    let _ = update_batch_fields(batch_dir, |value| {
        value["status"] = json!(if resuming || !failures.is_empty() {
            "running"
        } else {
            "aborted"
        });
        value["aborted_reason"] = json!(reason);
        value["finished_at"] = json!(crate::core::paths::now());
    });
    failures
}

/// 从移动条目的父目录自底向上清理空目录。
fn prune_empty_dirs(account_root: &Path, entries: &[Entry]) -> Vec<String> {
    let unique_dirs: BTreeSet<String> = entries
        .iter()
        .filter_map(|candidate| {
            Path::new(&candidate.rel)
                .parent()
                .map(|p| p.to_string_lossy().replace('\\', "/"))
        })
        .collect();
    let mut dirs: Vec<_> = unique_dirs.into_iter().collect();
    dirs.sort_by_key(|dir| std::cmp::Reverse(dir.split('/').count()));
    let mut removed = Vec::new();
    for dir in dirs {
        if !in_cleanable_scope(&format!("{dir}/")) {
            continue;
        }
        let path = account_root.join(&dir);
        if path.canonicalize().ok().as_deref() != Some(path.as_path()) {
            continue;
        }
        let empty = fs::read_dir(&path)
            .map(|mut entries| entries.next().is_none())
            .unwrap_or(false);
        if empty && fs::remove_dir(&path).is_ok() {
            removed.push(dir);
        }
    }
    removed
}

#[derive(serde::Deserialize)]
struct Identity {
    dev: u64,
    ino: u64,
    mtime_ns: u128,
    ctime_ns: i128,
}

#[derive(serde::Deserialize)]
struct Entry {
    #[serde(rename = "type")]
    entry_type: String,
    id: usize,
    rel: String,
    kind: String,
    size: u64,
    mtime: i64,
    nlink: u64,
    identity: Option<Identity>,
    replacement_rel: Option<String>,
}

impl Entry {
    fn matches(&self, meta: &fs::Metadata, moved: bool) -> bool {
        let rec = storage::record(self.rel.clone(), meta);
        rec.size == self.size
            && rec.mtime == self.mtime
            && rec.nlink == self.nlink
            && self.identity.as_ref().is_none_or(|identity| {
                rec.dev == identity.dev
                    && rec.ino == identity.ino
                    && rec.mtime_ns == identity.mtime_ns
                    // rename 会改变已移动 inode 的 ctime，也会影响同批次的其他硬链接。
                    && (moved || self.nlink > 1 || rec.ctime_ns == identity.ctime_ns)
            })
    }
}

fn safe_component(part: &str) -> bool {
    if part.is_empty() || part.contains(['\\', '\0']) || (cfg!(windows) && part.contains(':')) {
        return false;
    }
    let mut components = Path::new(part).components();
    matches!(components.next(), Some(Component::Normal(name)) if name == part)
        && components.next().is_none()
}

fn safe_relative(rel: &str) -> bool {
    rel.split('/').all(safe_component)
}

fn read_entries(batch_dir: &Path) -> Result<Vec<Entry>> {
    use std::io::{BufRead, BufReader};
    let path = batch_dir.join("manifest.jsonl");
    ensure!(batch_file(&path)?.is_some(), "隔离批次缺少清单");
    let mut lines = BufReader::new(File::open(&path)?).lines();
    let header: Value = serde_json::from_str(&lines.next().context("清单头为空")??)?;
    let batch = read_batch_json(batch_dir)?;
    ensure!(
        header["type"] == "meta"
            && matches!(header["v"].as_u64(), Some(1 | 2))
            && header["batch"] == batch["batch"]
            && header["wxid"] == batch["wxid"]
            && header["root"] == batch["root"],
        "清单头与批次信息不一致"
    );
    let mut entries = Vec::new();
    let mut seen = BTreeSet::new();
    for line in lines {
        let entry: Entry = serde_json::from_str(&line?)?;
        ensure!(entry.entry_type == "entry", "清单含无效条目类型");
        ensure!(
            header["v"] != 2 || entry.identity.is_some(),
            "清单缺少文件身份记录"
        );
        ensure!(
            entry.id == entries.len() && seen.insert(entry.rel.clone()),
            "清单条目重复或序号不连续"
        );
        ensure!(
            safe_relative(&entry.rel)
                && in_cleanable_scope(&entry.rel)
                && storage::classify(&entry.rel).is_some_and(|class| {
                    class.kind == entry.kind && storage::group_of(class.kind).is_some()
                }),
            "清单条目不在可清理范围内"
        );
        if let Some(replacement) = &entry.replacement_rel {
            ensure!(
                safe_relative(replacement)
                    && thumbnail_replacement_paths(&entry.rel, &entry.kind)
                        .iter()
                        .any(|(path, _)| path == replacement),
                "清单内的媒体替代路径无效"
            );
        }
        entries.push(entry);
    }
    ensure!(
        entries.iter().all(|entry| entry
            .replacement_rel
            .as_ref()
            .is_none_or(|file| !seen.contains(file))),
        "清单同时包含缩略图及其替代文件"
    );
    Ok(entries)
}

fn read_batch_json(batch_dir: &Path) -> Result<Value> {
    let path = batch_dir.join("batch.json");
    ensure!(batch_file(&path)?.is_some(), "隔离批次缺少元数据");
    let bytes = fs::read(path)?;
    Ok(serde_json::from_slice(&bytes)?)
}

/// 还原批次：manifest 驱动，quarantine 文件存在则移回原位；绝不覆盖现有文件。
pub fn restore(batch_dir: &Path, path_prefix: Option<&str>) -> Result<Value> {
    let batch = read_batch_json(batch_dir)?;
    let root = PathBuf::from(
        batch["root"]
            .as_str()
            .context("批次缺少 root 记录")?
            .to_string(),
    );
    ensure!(
        root.is_dir(),
        "批次记录的账号目录不存在：{}",
        root.display()
    );
    let root = root.canonicalize()?;
    let entries = read_entries(batch_dir)?;
    let mut restored = 0u64;
    let mut restored_bytes = 0u64;
    let mut conflicts = Vec::new();
    let mut noop = 0u64;
    let mut missing = Vec::new();
    let journal = open_journal(&batch_dir.join("restore.jsonl"))?;
    let mut writer = BufWriter::new(&journal);
    for entry in &entries {
        if let Some(prefix) = path_prefix {
            if !entry.rel.starts_with(prefix) {
                continue;
            }
        }
        // manifest 是 wxkit 自己生成的计划；还原前再校验一次白名单，防篡改。
        ensure!(
            in_cleanable_scope(&entry.rel),
            "manifest 含白名单外的路径，拒绝还原：{}",
            entry.rel
        );
        let quarantine_file = batch_dir.join(&entry.rel);
        let origin = root.join(&entry.rel);
        if batch_file(&quarantine_file)?.is_some() {
            if fs::symlink_metadata(&origin).is_ok() {
                conflicts.push(entry.rel.clone());
                continue;
            }
            let relative_parent = Path::new(&entry.rel)
                .parent()
                .unwrap_or(Path::new(""))
                .to_path_buf();
            ensure_real_dirs(&root, &relative_parent)?;
            match fs::rename(win_long(&quarantine_file), win_long(&origin)) {
                Ok(()) => {
                    restored += 1;
                    restored_bytes += entry.size;
                    let line = json!({"type": "restore", "id": entry.id, "rel": entry.rel});
                    writeln!(writer, "{line}")?;
                }
                Err(error) => missing.push(format!("{}: {error}", entry.rel)),
            }
        } else if batch_file(&origin)?.is_some() {
            noop += 1; // 崩溃于 rename 之前：文件从未离开原位。
        } else {
            missing.push(entry.rel.clone());
        }
    }
    writer.flush()?;
    journal.sync_all()?;
    // 清空隔离区文件；批次目录保留以备审计。
    prune_quarantine_tree(batch_dir)?;
    let all_accounted =
        restored + noop == entries.len() as u64 && conflicts.is_empty() && missing.is_empty();
    let status = if all_accounted {
        "restored"
    } else if restored == 0 {
        "restore-empty"
    } else {
        "restore-partial"
    };
    update_status(batch_dir, status)?;
    Ok(json!({
        "batch": batch["batch"], "status": status,
        "restored": restored, "restored_bytes": restored_bytes,
        "noop_pending": noop, "conflicts": conflicts, "missing": missing,
    }))
}

fn update_status(batch_dir: &Path, status: &str) -> Result<()> {
    update_batch_fields(batch_dir, |value| {
        value["status"] = json!(status);
        value["finished_at"] = json!(crate::core::paths::now());
    })
}

/// 目标父目录逐段校验：真实目录才创建，杜绝经 symlink 落到围栏外。
fn ensure_real_dirs(base: &Path, relative: &Path) -> Result<()> {
    let mut current = paths::resolve(base)?;
    for part in relative.components() {
        let Component::Normal(name) = part else {
            bail!("非法路径组件");
        };
        current.push(name);
        match fs::symlink_metadata(&current) {
            Ok(meta) => ensure!(
                meta.is_dir() && !meta.file_type().is_symlink(),
                "路径组件不是真实目录"
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let mut builder = fs::DirBuilder::new();
                builder.recursive(false);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::DirBuilderExt;
                    builder.mode(0o755);
                }
                builder.create(&current)?;
            }
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

fn prune_quarantine_tree(batch_dir: &Path) -> Result<()> {
    let mut stack: Vec<PathBuf> = vec![batch_dir.to_path_buf()];
    let base = batch_dir.to_path_buf();
    while let Some(dir) = stack.pop() {
        if dir == base {
            continue;
        }
        let empty = fs::read_dir(&dir)
            .map(|mut entries| entries.next().is_none())
            .unwrap_or(false);
        if empty && fs::remove_dir(&dir).is_ok() {
            if let Some(parent) = dir.parent() {
                stack.push(parent.to_path_buf());
            }
        }
    }
    Ok(())
}

fn journal_digests(batch_dir: &Path) -> Result<BTreeMap<usize, String>> {
    let path = batch_dir.join("journal.jsonl");
    let mut digests = BTreeMap::new();
    if batch_file(&path)?.is_none() {
        return Ok(digests);
    }
    let text = fs::read_to_string(&path)?;
    for line in text.lines() {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if value["type"] == "entry" {
            if let (Some(id), Some(digest)) = (
                value["id"].as_u64().map(|n| n as usize),
                value["sha256"].as_str(),
            ) {
                digests.insert(id, digest.to_string());
            }
        }
    }
    Ok(digests)
}

/// 对账：每个 manifest 条目判定 位置/大小/校验和 状态。
pub fn verify(batch_dir: &Path, full: bool) -> Result<Value> {
    let batch = read_batch_json(batch_dir)?;
    let root = paths::resolve(Path::new(batch["root"].as_str().context("批次缺少 root")?))?;
    let entries = read_entries(batch_dir)?;
    let digests = full.then(|| journal_digests(batch_dir)).transpose()?;
    let mut at_quarantine = 0u64;
    let mut at_origin = 0u64;
    let mut missing = Vec::new();
    let mut duplicated = Vec::new();
    let mut size_mismatch = Vec::new();
    let mut hash_mismatch = Vec::new();
    let mut bytes_in_quarantine = 0u64;
    for entry in &entries {
        let q = batch_dir.join(&entry.rel);
        let o = root.join(&entry.rel);
        let q_meta = batch_file(&q)?;
        let o_exists = batch_file(&o)?.is_some();
        if q_meta.is_some() && o_exists {
            duplicated.push(entry.rel.clone());
        } else if let Some(meta) = q_meta {
            at_quarantine += 1;
            bytes_in_quarantine += entry.size;
            if meta.len() != entry.size {
                size_mismatch.push(entry.rel.clone());
            } else if full {
                let recorded = digests.as_ref().and_then(|map| map.get(&entry.id).cloned());
                let actual_digest = sha256_hex(&q).ok();
                if let (Some(actual_digest), Some(recorded)) = (actual_digest, recorded) {
                    if actual_digest != recorded {
                        hash_mismatch.push(entry.rel.clone());
                    }
                }
            }
        } else if o_exists {
            at_origin += 1;
        } else {
            missing.push(entry.rel.clone());
        }
    }
    Ok(json!({
        "batch": batch["batch"], "status": batch["status"],
        "entries": entries.len(),
        "at_quarantine": at_quarantine, "bytes_in_quarantine": bytes_in_quarantine,
        "at_origin": at_origin, "missing": missing, "duplicated": duplicated,
        "size_mismatch": size_mismatch, "hash_mismatch": hash_mismatch,
    }))
}

#[derive(Serialize)]
pub struct BatchRow {
    pub batch: String,
    pub status: String,
    pub created_at: u64,
    pub planned: u64,
    pub planned_bytes: u64,
    pub moved: u64,
    pub moved_bytes: u64,
}

/// 批次 id 只允许十六进制与连字符（防路径穿越）。
pub fn valid_batch_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .split('-')
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// 验证批次路径是真实目录，并与目录中的批次、账号和隔离区记录一致。
pub fn batch_path(quarantine: &Path, wxid: &str, id: &str) -> Result<PathBuf> {
    ensure!(safe_component(wxid), "账号目录名无效");
    ensure!(valid_batch_id(id), "批次 ID 无效：{id}");
    let quarantine = quarantine.canonicalize()?;
    let account = quarantine.join(wxid);
    ensure!(
        fs::symlink_metadata(&account).is_ok_and(|meta| meta.is_dir())
            && account.canonicalize()? == account,
        "隔离区账号目录无效"
    );
    let dir = account.join(id);
    ensure!(
        fs::symlink_metadata(&dir).is_ok_and(|meta| meta.is_dir()) && dir.canonicalize()? == dir,
        "未找到有效批次 {id}"
    );
    let batch = read_batch_json(&dir)?;
    let recorded = batch["quarantine"].as_str().context("批次缺少隔离区")?;
    ensure!(
        batch["batch"] == id
            && batch["wxid"] == wxid
            && paths::resolve(Path::new(recorded))? == quarantine,
        "批次 {id} 与当前账号或隔离区不一致"
    );
    Ok(dir)
}

pub fn list(quarantine: &Path, wxid: &str) -> Result<Vec<BatchRow>> {
    ensure!(safe_component(wxid), "账号目录名无效");
    let base = quarantine.join(wxid);
    let mut rows = Vec::new();
    let entries = match fs::read_dir(&base) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(rows),
        Err(error) => return Err(error.into()),
    };
    for entry in entries {
        let entry = entry?;
        let Some(id) = entry
            .file_name()
            .into_string()
            .ok()
            .filter(|id| valid_batch_id(id))
        else {
            continue;
        };
        let Ok(path) = batch_path(quarantine, wxid, &id) else {
            continue;
        };
        let value = read_batch_json(&path)?;
        rows.push(BatchRow {
            batch: id,
            status: value["status"].as_str().unwrap_or_default().to_string(),
            created_at: value["created_at"].as_u64().unwrap_or_default(),
            planned: value["planned"].as_u64().unwrap_or_default(),
            planned_bytes: value["planned_bytes"].as_u64().unwrap_or_default(),
            moved: value["moved"].as_u64().unwrap_or_default(),
            moved_bytes: value["moved_bytes"].as_u64().unwrap_or_default(),
        });
    }
    rows.sort_by_key(|row| std::cmp::Reverse(row.created_at));
    Ok(rows)
}

/// 保留按日期筛选批次的原有回收入口。
pub fn gc(quarantine: &Path, wxid: &str, older_than_days: u64, force: bool) -> Result<Value> {
    let cutoff = paths::now().saturating_sub(older_than_days.saturating_mul(86_400));
    let ids: Vec<_> = list(quarantine, wxid)?
        .into_iter()
        .filter(|row| row.created_at <= cutoff)
        .map(|row| row.batch)
        .collect();
    gc_selected(quarantine, wxid, &ids, force)
}

/// 回收精确指定的批次。所有 ID 必须先通过校验，再开始删除。
pub fn gc_batches(quarantine: &Path, wxid: &str, ids: &[String], force: bool) -> Result<Value> {
    ensure!(!ids.is_empty(), "请指定至少一个需要回收的批次");
    gc_selected(quarantine, wxid, ids, force)
}

fn gc_selected(quarantine: &Path, wxid: &str, ids: &[String], force: bool) -> Result<Value> {
    let mut selected = Vec::new();
    let mut seen = BTreeSet::new();
    let mut total_bytes = 0u64;
    for id in ids.iter().filter(|id| seen.insert(id.as_str())) {
        let dir = batch_path(quarantine, wxid, id)?;
        let batch = read_batch_json(&dir)?;
        let status = batch["status"].as_str().context("批次缺少状态")?;
        ensure!(
            matches!(
                status,
                "done" | "restored" | "aborted" | "restore-partial" | "restore-empty"
            ),
            "批次 {id} 处于 {status} 状态，请先完成或恢复后再回收"
        );
        ensure!(
            !dir.join("lost-found").try_exists()?,
            "批次 {id} 含回滚冲突文件，请先处理 lost-found"
        );
        let mut files = 0u64;
        let mut bytes = 0u64;
        for entry in read_entries(&dir)? {
            if let Some(meta) = batch_file(&dir.join(&entry.rel))? {
                files += 1;
                bytes = bytes.saturating_add(meta.len());
            }
        }
        total_bytes = total_bytes.saturating_add(bytes);
        let payload = gc_payload(&dir)?;
        selected.push((
            id,
            dir,
            payload,
            json!({
                "batch": id, "status": status, "isolated_files": files, "isolated_bytes": bytes
            }),
        ));
    }
    let candidates: Vec<_> = selected.iter().map(|(id, _, _, _)| id).collect();
    let batches: Vec<_> = selected.iter().map(|(_, _, _, value)| value).collect();
    let before = crate::platform::volume_available_bytes(quarantine).ok();
    if !force {
        return Ok(json!({
            "candidates": candidates, "count": candidates.len(), "batches": batches,
            "isolated_bytes": total_bytes, "force_required": true,
            "released_bytes": 0, "volume_available_before_bytes": before
        }));
    }
    let mut removed = Vec::new();
    let mut failed = Vec::new();
    for (id, dir, payload, _) in &selected {
        // 删除数据时保留清单。中途失败后仍可按同一个 ID 预览并继续回收。
        let deletion = payload
            .iter()
            .try_for_each(|path| fs::remove_dir_all(win_long(path)));
        match deletion.and_then(|()| fs::remove_dir_all(win_long(dir))) {
            Ok(()) => removed.push(*id),
            Err(error) => {
                failed.push(json!({"batch": id, "error": error.to_string()}));
                break;
            }
        }
    }
    let after = crate::platform::volume_available_bytes(quarantine).ok();
    let released = before
        .zip(after)
        .map(|(before, after)| after.saturating_sub(before));
    Ok(json!({
        "removed": removed, "count": removed.len(), "failed": failed, "batches": batches,
        "isolated_bytes": total_bytes, "released_bytes": released,
        "volume_available_before_bytes": before, "volume_available_after_bytes": after,
        "note": "释放量为卷可用空间的净增量，可能受其他进程和文件系统快照影响"
    }))
}

fn gc_payload(batch_dir: &Path) -> Result<Vec<PathBuf>> {
    let mut dirs = Vec::new();
    for entry in fs::read_dir(batch_dir)? {
        let entry = entry?;
        match entry.file_name().to_str() {
            Some("msg" | "cache" | "temp" | "business") if entry.file_type()?.is_dir() => {
                dirs.push(entry.path());
            }
            Some("batch.json" | "manifest.jsonl" | "journal.jsonl" | "restore.jsonl")
                if entry.file_type()?.is_file() => {}
            _ => bail!("隔离批次含未知文件或目录：{}", entry.path().display()),
        }
    }
    Ok(dirs)
}

fn sanitize(name: &str) -> String {
    let sanitized: String = name
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if c.is_control() => '_',
            _ => c,
        })
        .collect();
    if safe_component(&sanitized) {
        sanitized
    } else {
        "未归因".to_owned()
    }
}

fn date_segment(rel: &str) -> &str {
    rel.split('/')
        .find(|seg| {
            let b = seg.as_bytes();
            b.len() == 7
                && b[..4].iter().all(u8::is_ascii_digit)
                && b[4] == b'-'
                && b[5..].iter().all(u8::is_ascii_digit)
        })
        .unwrap_or("未按月")
}

/// 聊天文件"搬出归档"：复制（绝不删除）到微信数据目录之外。
#[allow(clippy::too_many_arguments)]
pub fn export_files(
    root: &Path,
    account_root: &Path,
    book: &super::contact::ContactBook,
    chat: Option<&str>,
    since: Option<i64>,
    until: Option<i64>,
    min_size: u64,
    exts: &[String],
    out_root: &Path,
    limit: usize,
    resource: Option<&ResourceIndex>,
    preview: bool,
) -> Result<Value> {
    let resolved_out = outside_source(root, out_root)?;
    let account_root = account_root.canonicalize()?;
    let walked = storage::walk(&account_root)?;
    let mut map = storage::md5_map(book);
    if let Some(chat) = chat {
        map.entry(format!("{:x}", md5::compute(chat.as_bytes())))
            .or_insert_with(|| chat.to_owned());
    }
    let mut files = Vec::new();
    let mut names = HashMap::new();
    for rec in &walked.recs {
        let Some(class) = &rec.class else {
            continue;
        };
        if !matches!(class.kind, "file" | "rec_file") {
            continue;
        }
        let name = rec.rel.rsplit('/').next().unwrap_or_default();
        if resource.is_some() && class.kind == "file" {
            *names.entry(name).or_insert(0usize) += 1;
        }
        if rec.size >= min_size
            && since.is_none_or(|start| rec.mtime >= start)
            && until.is_none_or(|end| rec.mtime <= end)
            && (exts.is_empty()
                || exts
                    .iter()
                    .any(|ext| ext.eq_ignore_ascii_case(&storage::ext_of(&rec.rel))))
        {
            files.push((rec, class, name));
        }
    }
    files.sort_unstable_by(|(a, _, _), (b, _, _)| a.rel.cmp(&b.rel));
    let mut attribution = BTreeMap::from([
        ("verified_path", 0u64),
        ("filename_index_candidate", 0),
        ("ambiguous", 0),
        ("unknown", 0),
        ("other_chat", 0),
    ]);
    let mut entries = Vec::new();
    let mut entry_limit_reached = false;
    let mut reserved = HashSet::new();
    let mut planned = 0u64;
    let mut planned_bytes = 0u64;
    let mut omitted_by_limit = 0u64;
    let mut copied = 0u64;
    let mut copied_bytes = 0u64;
    let mut copy_failed = 0u64;
    let mut excluded = 0u64;
    for (rec, class, file_name) in files {
        let chat_username = class
            .chat_md5
            .as_ref()
            .and_then(|hash| map.get(hash).map(String::as_str));
        let owners = if class.kind == "file" {
            storage::owners(class, &rec.rel, &map, resource)
        } else {
            Vec::new()
        };
        let evidence = if let Some(owner) = chat_username {
            if chat.is_none_or(|requested| requested == owner) {
                "verified_path"
            } else {
                "other_chat"
            }
        } else if owners.is_empty() {
            "unknown"
        } else if chat.is_some_and(|requested| !owners.iter().any(|owner| owner == requested)) {
            "other_chat"
        } else if owners.len() > 1 || names.get(file_name).is_some_and(|&count| count > 1) {
            "ambiguous"
        } else {
            "filename_index_candidate"
        };
        *attribution.entry(evidence).or_default() += 1;
        let eligible = chat.is_none() || evidence == "verified_path";
        if !eligible {
            excluded += 1;
            if matches!(evidence, "filename_index_candidate" | "ambiguous") {
                if entries.len() < limit {
                    entries.push(json!({
                        "source": rec.rel, "size_bytes": rec.size, "attribution": evidence,
                        "candidate_chats": owners, "destination": null, "status": "review_required",
                    }));
                } else {
                    entry_limit_reached = true;
                }
            }
            continue;
        }
        if planned >= limit as u64 {
            omitted_by_limit += 1;
            continue;
        }
        planned += 1;
        planned_bytes += rec.size;
        let chat_dir = sanitize(chat_username.map_or("未归因", |owner| book.name(owner)));
        let date = date_segment(&rec.rel);
        let relative = Path::new(&chat_dir).join(date);
        let dest_dir = resolved_out.join(&relative);
        let mut destination = None;
        let mut error = None;
        let prepare = || -> Result<_> {
            ensure!(safe_component(file_name), "文件名不是普通路径组件");
            ensure!(
                outside_source(root, &dest_dir)? == dest_dir,
                "归档子目录包含符号链接"
            );
            let path = export_destination(&dest_dir, file_name, &reserved)?;
            if preview {
                return Ok((path, 0));
            }
            fs::create_dir_all(&resolved_out)?;
            ensure_real_dirs(&resolved_out, &relative)?;
            copy_archive_file(&account_root, rec, &dest_dir, file_name, path, &reserved)
        };
        let status = match prepare() {
            Ok((path, bytes)) => {
                reserved.insert(path.clone());
                destination = Some(path);
                if preview {
                    "planned"
                } else {
                    copied += 1;
                    copied_bytes += bytes;
                    "copied"
                }
            }
            Err(err) => {
                copy_failed += 1;
                error = Some(err.to_string());
                "failed"
            }
        };
        if entries.len() < limit {
            entries.push(json!({
                "source": rec.rel, "size_bytes": rec.size, "attribution": evidence,
                "chat_username": chat_username, "destination": destination,
                "status": status, "error": error,
            }));
        } else {
            entry_limit_reached = true;
        }
    }
    Ok(json!({
        "out": resolved_out,
        "preview": preview,
        "collision_policy": "numeric_suffix",
        "resource_index_available": resource.is_some_and(ResourceIndex::available),
        "attribution": attribution,
        "planned": planned,
        "planned_bytes": planned_bytes,
        "omitted_by_limit": omitted_by_limit,
        "entries": entries,
        "entries_truncated": entry_limit_reached || omitted_by_limit > 0,
        "copied": copied,
        "copied_bytes": copied_bytes,
        "copy_failed": copy_failed,
        "skipped": excluded + copy_failed,
        "read_errors": walked.read_errors,
    }))
}

fn export_destination(
    directory: &Path,
    name: &str,
    reserved: &HashSet<PathBuf>,
) -> Result<PathBuf> {
    let (stem, ext) = match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => (stem, format!(".{ext}")),
        _ => (name, String::new()),
    };
    for counter in 0..10_000 {
        let filename = if counter == 0 {
            name.to_owned()
        } else {
            format!("{stem} ({counter}){ext}")
        };
        let path = directory.join(filename);
        if !reserved.contains(&path) {
            match fs::symlink_metadata(win_long(&path)) {
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(path),
                Err(err) => return Err(err.into()),
                Ok(_) => {}
            }
        }
    }
    bail!("没有可用的归档文件名")
}

fn copy_archive_file(
    account_root: &Path,
    rec: &Rec,
    directory: &Path,
    name: &str,
    mut destination: PathBuf,
    reserved: &HashSet<PathBuf>,
) -> Result<(PathBuf, u64)> {
    let source = account_root.join(&rec.rel);
    ensure!(
        source.canonicalize()? == source && source.symlink_metadata()?.is_file(),
        "源文件路径已变化"
    );
    let mut origin = File::open(win_long(&source))?;
    let current = storage::record(rec.rel.clone(), &origin.metadata()?);
    ensure!(
        (current.dev, current.ino, current.size, current.mtime_ns)
            == (rec.dev, rec.ino, rec.size, rec.mtime_ns),
        "源文件在扫描后已变化"
    );
    let mut staged = tempfile::NamedTempFile::new_in(win_long(directory))?;
    let bytes = std::io::copy(&mut origin, staged.as_file_mut())?;
    let after = storage::record(rec.rel.clone(), &origin.metadata()?);
    ensure!(
        bytes == rec.size && after.size == rec.size && after.mtime_ns == rec.mtime_ns,
        "源文件在复制时已变化"
    );
    loop {
        match staged.persist_noclobber(win_long(&destination)) {
            Ok(_) => return Ok((destination, bytes)),
            Err(err) if err.error.kind() == std::io::ErrorKind::AlreadyExists => {
                staged = err.file;
                destination = export_destination(directory, name, reserved)?;
            }
            Err(err) => return Err(err.error.into()),
        }
    }
}
