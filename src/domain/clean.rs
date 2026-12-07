use super::storage::{self, Group};
use crate::core::paths::{self, outside_source};
use anyhow::{bail, ensure, Context, Result};
use serde::Serialize;
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{BufWriter, Write},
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
    pub date: String,
    pub nlink: u64,
    pub chat_username: Option<String>,
    pub chat_name: String,
    /// 同一内容被多会话共享（md5/文件名级；清理影响所有会话）。
    pub content_shared: bool,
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
}

#[derive(Default)]
pub struct Selector {
    pub groups: Vec<Group>,
    pub chat: Option<String>,
    pub since: Option<i64>,
    pub until: Option<i64>,
    pub min_size: u64,
    pub max_size: Option<u64>,
    pub exts: Vec<String>,
    pub include_shared: bool,
    pub allow_recent: bool,
}

pub fn in_cleanable_scope(rel: &str) -> bool {
    CLEANABLE_PREFIXES
        .iter()
        .any(|prefix| rel.starts_with(prefix))
}

/// 从文件系统遍历构造清理候选。窗口类组必须显式给出 --chat 或 --before。
pub fn select(
    account_root: &Path,
    book: &super::contact::ContactBook,
    selector: &Selector,
    now: i64,
    resource: Option<&super::resource::ResourceIndex>,
) -> Result<Selection> {
    let mut groups = selector.groups.clone();
    if groups.is_empty() {
        groups = storage::SUGGESTED.to_vec();
    }
    for group in &groups {
        if group.needs_window() && selector.chat.is_none() && selector.until.is_none() {
            bail!(
                "{group:?} 类内容需要同时指定 --chat 或 --before 才能清理（防止误删全量）；\
                低风险建议集（thumb/img_hd/cache/temp）无需窗口条件"
            );
        }
    }
    let map = storage::md5_map(book);
    let walked = storage::walk(account_root)?;
    let mut items = Vec::new();
    let mut skipped = Vec::new();
    let mut total_files = 0u64;
    let mut total_bytes = 0u64;
    let mut reclaimable_bytes = 0u64;
    let mut shared_skipped = 0u64;
    let mut shared_skipped_bytes = 0u64;
    for rec in &walked.recs {
        let Some(class) = rec.class.as_ref() else {
            continue;
        };
        let Some(group) = storage::group_of(class.kind) else {
            continue;
        };
        if !groups.contains(&group) {
            continue;
        }
        let owner_list = storage::owners(class, &rec.rel, &map, resource);
        let content_shared = owner_list.len() > 1;
        let chat_username = owner_list.first().cloned();
        let chat_name = chat_username
            .as_deref()
            .map(|u| book.name(u).to_string())
            .unwrap_or_else(|| "未归因".to_string());
        let skip = |reason: String, skipped: &mut Vec<Skip>| {
            skipped.push(Skip {
                rel: rec.rel.clone(),
                kind: class.kind,
                reason,
            });
        };
        if !selector.allow_recent && now - rec.mtime < RECENT_WINDOW_SECS {
            skip("recent-24h".to_string(), &mut skipped);
            continue;
        }
        if rec.nlink > 1 && !selector.include_shared {
            shared_skipped += 1;
            shared_skipped_bytes += rec.size;
            skip("shared-hardlink".to_string(), &mut skipped);
            continue;
        }
        // 指定会话清理时，多会话共享的内容默认保护（时间窗批量清理不受限）。
        if content_shared && selector.chat.is_some() && !selector.include_shared {
            shared_skipped += 1;
            shared_skipped_bytes += rec.size;
            skip("shared-content".to_string(), &mut skipped);
            continue;
        }
        if let Some(chat) = &selector.chat {
            if !owner_list.iter().any(|owner| owner == chat) {
                skip("other-chat".to_string(), &mut skipped);
                continue;
            }
        }
        if selector.since.is_some_and(|since| rec.mtime < since)
            || selector.until.is_some_and(|until| rec.mtime > until)
            || rec.size < selector.min_size
            || selector.max_size.is_some_and(|max| rec.size > max)
        {
            continue;
        }
        if !selector.exts.is_empty()
            && !selector
                .exts
                .iter()
                .any(|e| e.eq_ignore_ascii_case(&storage::ext_of(&rec.rel)))
        {
            continue;
        }
        total_files += 1;
        total_bytes += rec.size;
        // 释放量口径：硬链接组未整组选择时按 0 计（其它链接仍占空间）。
        reclaimable_bytes += if rec.nlink > 1 { 0 } else { rec.size };
        items.push(Candidate {
            rel: rec.rel.clone(),
            kind: class.kind,
            size: rec.size,
            mtime: rec.mtime,
            date: storage::date_string(rec.mtime),
            nlink: rec.nlink,
            chat_username,
            chat_name,
            content_shared,
        });
    }
    items.sort_by(|a, b| b.size.cmp(&a.size).then(a.rel.cmp(&b.rel)));
    Ok(Selection {
        groups,
        items,
        skipped,
        total_files,
        total_bytes,
        reclaimable_bytes,
        shared_skipped,
        shared_skipped_bytes,
    })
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
    pub reclaimable_bytes: u64,
    pub skipped: Vec<Skip>,
    pub dirs_removed: Vec<String>,
    pub quarantined_at: String,
    pub status: String,
}

fn open_journal(path: &Path) -> Result<File> {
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
    let dir = quarantine.join(wxid).join(&id);
    ensure!(!dir.try_exists().unwrap_or(false), "批次目录已存在");
    fs::create_dir_all(&dir)?;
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
        "type": "meta", "v": 1, "batch": id, "wxid": wxid,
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
        });
        writeln!(writer, "{entry}")?;
    }
    writer.flush()?;
    writer.get_ref().sync_data()?;
    drop(writer);
    write_batch_json(&dir, &id, wxid, account_root, quarantine, selection)?;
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
        "v": 1, "batch": id, "wxid": wxid,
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

/// 逐文件复核后 rename 到隔离区。致命错误回滚整批；单文件软失败跳过并记录。
pub fn execute(
    account_root: &Path,
    batch: &Batch,
    selection: &Selection,
    hash: bool,
) -> Result<RunReport> {
    let account_root = paths::resolve(account_root)?;
    let journal_file = open_journal(&batch.dir.join("journal.jsonl"))?;
    let mut journal = BufWriter::new(&journal_file);
    let mut moved = 0u64;
    let mut moved_bytes = 0u64;
    let mut reclaimable = 0u64;
    let mut skipped: Vec<Skip> = Vec::new();

    let mut moved_entries: Vec<(usize, String)> = Vec::new();

    macro_rules! fatal {
        ($reason:expr) => {{
            let _ = journal.flush();
            let _ = journal_file.sync_all();
            let reason: String = ($reason).into();
            let _ = fatal_rollback(
                &batch.dir,
                &account_root,
                &mut moved_entries,
                reason.as_str(),
            );
            bail!("清理已中止并回滚：{reason}")
        }};
    }

    for (id, candidate) in selection.items.iter().enumerate() {
        let rel = candidate.rel.as_str();
        // 1) plan 漂移防护：路径必须仍分类出同一种类并在白名单内。
        let Some(class) = storage::classify(rel) else {
            fatal!("分类失败")
        };
        if class.kind != candidate.kind || !in_cleanable_scope(rel) {
            fatal!("种类或范围校验失败")
        }
        // 2) 真实路径围栏：逐段解析，杜绝 symlink/.. 逃逸。
        let origin = account_root.join(rel);
        let Ok(resolved_origin) = paths::resolve(&origin) else {
            fatal!("路径解析失败")
        };
        if !resolved_origin.starts_with(&account_root) {
            fatal!("路径逃逸")
        }
        // 3) lstat 复核：与 plan 时的 size/mtime 一致才移动。
        let Ok(meta) = fs::symlink_metadata(win_long(&resolved_origin)) else {
            skipped.push(Skip {
                rel: rel.to_string(),
                kind: candidate.kind,
                reason: "vanished".into(),
            });
            log_skip(&mut journal, id, "vanished")?;
            continue;
        };
        if is_placeholder(&meta) {
            skipped.push(Skip {
                rel: rel.to_string(),
                kind: candidate.kind,
                reason: "cloud-placeholder".into(),
            });
            log_skip(&mut journal, id, "cloud-placeholder")?;
            continue;
        }
        if meta.len() != candidate.size {
            fatal!("文件大小与计划不一致")
        }
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64)
            .unwrap_or_default();
        if mtime != candidate.mtime {
            fatal!("文件修改时间与计划不一致")
        }
        // 4) 隔离区目标。
        let target = batch.dir.join(rel);
        if target.try_exists().unwrap_or(false) {
            skipped.push(Skip {
                rel: rel.to_string(),
                kind: candidate.kind,
                reason: "quarantine-conflict".into(),
            });
            log_skip(&mut journal, id, "quarantine-conflict")?;
            continue;
        }
        if let Some(parent) = target.parent() {
            if fs::create_dir_all(parent).is_err() {
                skipped.push(Skip {
                    rel: rel.to_string(),
                    kind: candidate.kind,
                    reason: "quarantine-mkdir".into(),
                });
                log_skip(&mut journal, id, "quarantine-mkdir")?;
                continue;
            }
        }
        let digest = hash.then(|| sha256_hex(&resolved_origin).ok()).flatten();
        // 5) 先记 pending 再 rename：崩溃时 restore/verify 依据"两侧谁存在"判定。
        let entry = json!({
            "type": "entry", "id": id, "rel": rel, "kind": candidate.kind,
            "size": candidate.size, "mtime": mtime, "nlink": candidate.nlink,
            "sha256": digest,
        });
        writeln!(journal, "{entry}")?;
        journal.flush()?;
        let _ = journal_file.sync_data();
        match fs::rename(win_long(&resolved_origin), win_long(&target)) {
            Ok(()) => {
                moved += 1;
                moved_bytes += candidate.size;
                reclaimable += if candidate.nlink > 1 {
                    0
                } else {
                    candidate.size
                };
                moved_entries.push((id, rel.to_string()));
            }
            Err(error) => match soft_reason(&error) {
                Some(reason) => {
                    skipped.push(Skip {
                        rel: rel.to_string(),
                        kind: candidate.kind,
                        reason: reason.clone(),
                    });
                    log_skip(&mut journal, id, &reason)?;
                }
                None => fatal!(format!("rename 失败: {error}")),
            },
        }
    }
    // 6) 清理腾空的目录（向上直到白名单根），并记录。
    let dirs_removed: Vec<String> = prune_empty_dirs(&account_root, selection);
    for rel in &dirs_removed {
        let line = json!({"type": "dir", "rel": rel});
        writeln!(journal, "{line}")?;
    }
    journal.flush()?;
    journal_file.sync_all()?;
    update_batch_fields(&batch.dir, |value| {
        value["status"] = json!("done");
        value["moved"] = json!(moved);
        value["moved_bytes"] = json!(moved_bytes);
        value["reclaimable_bytes"] = json!(reclaimable);
        value["skipped"] = json!(skipped.len());
        value["finished_at"] = json!(crate::core::paths::now());
    })?;
    let quarantine_display = batch.dir.parent().and_then(Path::parent).map_or_else(
        || batch.dir.to_string_lossy().to_string(),
        |p| p.to_string_lossy().to_string(),
    );
    Ok(RunReport {
        batch: batch.id.clone(),
        moved,
        moved_bytes,
        reclaimable_bytes: reclaimable,
        skipped,
        dirs_removed,
        quarantined_at: quarantine_display,
        status: "done".to_string(),
    })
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

type MovedEntry = (usize, String);

/// 致命错误：逆向回滚本批已移动文件，批次标记 aborted。
fn fatal_rollback(
    batch_dir: &Path,
    account_root: &Path,
    moved_entries: &mut Vec<MovedEntry>,
    reason: &str,
) -> Vec<String> {
    let mut failures = Vec::new();
    for (_, rel) in moved_entries.drain(..).rev() {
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
        value["status"] = json!("aborted");
        value["aborted_reason"] = json!(reason);
        value["finished_at"] = json!(crate::core::paths::now());
    });
    failures
}

/// 从移动条目的父目录自底向上清理空目录。
fn prune_empty_dirs(account_root: &Path, selection: &Selection) -> Vec<String> {
    let mut dirs: Vec<String> = selection
        .items
        .iter()
        .filter_map(|candidate| {
            Path::new(&candidate.rel)
                .parent()
                .map(|p| p.to_string_lossy().replace('\\', "/"))
        })
        .collect();
    dirs.sort_by_key(|dir| std::cmp::Reverse(dir.split('/').count()));
    dirs.dedup();
    let mut removed = Vec::new();
    for dir in dirs {
        if !in_cleanable_scope(&format!("{dir}/")) {
            continue;
        }
        let path = account_root.join(&dir);
        let empty = fs::read_dir(&path)
            .map(|mut entries| entries.next().is_none())
            .unwrap_or(false);
        if empty && fs::remove_dir(&path).is_ok() {
            removed.push(dir);
        }
    }
    removed
}

struct Entry {
    id: usize,
    rel: String,
    size: u64,
}

fn read_entries(batch_dir: &Path) -> Result<Vec<Entry>> {
    let text = fs::read_to_string(batch_dir.join("manifest.jsonl"))?;
    let mut entries = Vec::new();
    for line in text.lines() {
        let value: Value = serde_json::from_str(line)?;
        if value["type"] == "entry" {
            entries.push(Entry {
                id: value["id"].as_u64().unwrap_or_default() as usize,
                rel: value["rel"]
                    .as_str()
                    .context("manifest 缺少 rel")?
                    .to_string(),
                size: value["size"].as_u64().unwrap_or_default(),
            });
        }
    }
    Ok(entries)
}

fn read_batch_json(batch_dir: &Path) -> Result<Value> {
    let bytes = fs::read(batch_dir.join("batch.json"))?;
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
        if quarantine_file.try_exists().unwrap_or(false) {
            if origin.try_exists().unwrap_or(false) {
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
        } else if origin.try_exists().unwrap_or(false) {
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
    let Ok(text) = fs::read_to_string(&path) else {
        return Ok(digests);
    };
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
    let root = PathBuf::from(batch["root"].as_str().context("批次缺少 root")?.to_string());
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
        let q_exists = q.try_exists().unwrap_or(false);
        let o_exists = o.try_exists().unwrap_or(false);
        if q_exists && o_exists {
            duplicated.push(entry.rel.clone());
        } else if q_exists {
            at_quarantine += 1;
            bytes_in_quarantine += entry.size;
            let actual = fs::symlink_metadata(win_long(&q))
                .map(|meta| meta.len())
                .unwrap_or(0);
            if actual != entry.size {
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

pub fn list(quarantine: &Path, wxid: &str) -> Result<Vec<BatchRow>> {
    let base = quarantine.join(wxid);
    let mut rows = Vec::new();
    let Ok(entries) = fs::read_dir(&base) else {
        return Ok(rows);
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(bytes) = fs::read(path.join("batch.json")) else {
            continue;
        };
        let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
            continue;
        };
        // id 由 wxkit 生成（十六进制-序号）；非法值直接忽略，防伪造 batch.json 穿越删除。
        let Some(id) = value["batch"].as_str().filter(|id| valid_batch_id(id)) else {
            continue;
        };
        rows.push(BatchRow {
            batch: id.to_string(),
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

/// gc：仅删除过期批次的隔离区内容，绝不触碰原目录。
pub fn gc(quarantine: &Path, wxid: &str, older_than_days: u64, force: bool) -> Result<Value> {
    let cutoff = crate::core::paths::now().saturating_sub(older_than_days.saturating_mul(86_400));
    let rows = list(quarantine, wxid)?;
    let mut candidates = Vec::new();
    for row in &rows {
        ensure!(
            row.status != "running",
            "批次 {} 仍在执行中，先完成或回滚后再 gc",
            row.batch
        );
        if row.created_at <= cutoff {
            candidates.push(row.batch.clone());
        }
    }
    if !force {
        return Ok(json!({
            "candidates": candidates, "count": candidates.len(), "force_required": true,
        }));
    }
    let mut removed = Vec::new();
    for id in &candidates {
        let dir = quarantine.join(wxid).join(id);
        fs::remove_dir_all(&dir).with_context(|| format!("删除批次失败 {id}"))?;
        removed.push(id.clone());
    }
    Ok(json!({"removed": removed, "count": removed.len()}))
}

fn sanitize(name: &str) -> String {
    name.chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            _ => c,
        })
        .collect()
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
) -> Result<Value> {
    let resolved_out = outside_source(root, out_root)?;
    let walked = storage::walk(account_root)?;
    let map = storage::md5_map(book);
    let mut copied = 0u64;
    let mut copied_bytes = 0u64;
    let mut skipped = 0u64;
    fs::create_dir_all(&resolved_out)?;
    for rec in &walked.recs {
        let Some(class) = rec.class.as_ref() else {
            continue;
        };
        if !matches!(class.kind, "file" | "rec_file") {
            continue;
        }
        if rec.size < min_size
            || since.is_some_and(|s| rec.mtime < s)
            || until.is_some_and(|u| rec.mtime > u)
        {
            continue;
        }
        if !exts.is_empty()
            && !exts
                .iter()
                .any(|e| e.eq_ignore_ascii_case(&storage::ext_of(&rec.rel)))
        {
            continue;
        }
        let chat_username = class
            .chat_md5
            .as_ref()
            .and_then(|md5| map.get(md5).cloned());
        if let Some(chat) = chat {
            if chat_username.as_deref() != Some(chat) {
                skipped += 1;
                continue;
            }
        }
        if copied >= limit as u64 {
            break;
        }
        let chat_dir = chat_username
            .as_deref()
            .map(|u| book.name(u).to_string())
            .unwrap_or_else(|| "未归因".to_string());
        let chat_dir = sanitize(&chat_dir);
        let date = date_segment(&rec.rel);
        let file_name = rec.rel.rsplit('/').next().unwrap_or_default().to_string();
        let relative = Path::new(&chat_dir).join(date);
        ensure_real_dirs(&resolved_out, &relative)?;
        let dest_dir = resolved_out.join(&relative);
        let mut dest = dest_dir.join(&file_name);
        let mut counter = 1u32;
        while dest.try_exists().unwrap_or(false) {
            let (stem, ext) = match file_name.rsplit_once('.') {
                Some((stem, ext)) => (stem.to_string(), format!(".{ext}")),
                None => (file_name.clone(), String::new()),
            };
            dest = dest_dir.join(format!("{stem} ({counter}){ext}"));
            counter += 1;
        }
        let origin = account_root.join(&rec.rel);
        match fs::copy(win_long(&origin), win_long(&dest)) {
            Ok(bytes) => {
                copied += 1;
                copied_bytes += bytes;
            }
            Err(_) => skipped += 1,
        }
    }
    Ok(json!({
        "out": resolved_out, "copied": copied, "copied_bytes": copied_bytes, "skipped": skipped,
    }))
}
