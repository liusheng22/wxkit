use super::{
    contact::ContactBook,
    storage::{Counts, Scan},
};
use crate::core::paths::{outside_source, private_subdir};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet},
    fs, io,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

const VERSION: u32 = 1;

#[derive(Deserialize, Serialize)]
struct SnapshotInfo {
    version: u32,
    id: String,
    wxid: String,
    created_at: u64,
    files: u64,
    logical_bytes: u64,
    allocated_bytes_estimate: u64,
    attributed_chats: usize,
    read_errors: u64,
    has_contacts: bool,
    has_resource_index: bool,
    shared_content_files: u64,
}

#[derive(Deserialize, Serialize)]
struct Chat {
    display_name: String,
    kinds: BTreeMap<String, Counts>,
}

#[derive(Deserialize, Serialize)]
struct Snapshot {
    info: SnapshotInfo,
    by_kind: BTreeMap<String, Counts>,
    chats: BTreeMap<String, Chat>,
}

// The same wxid can appear in backups. Keep their history separate from the live account.
fn relative_dir(source: &Path, wxid: &str) -> Result<PathBuf> {
    let source = source.canonicalize()?;
    let mut hash = Sha256::new();
    hash.update(source.as_os_str().as_encoded_bytes());
    hash.update([0]);
    hash.update(wxid.as_bytes());
    Ok(Path::new("storage-snapshots").join(hex::encode(hash.finalize())))
}

fn valid_id(id: &str) -> bool {
    id.split_once('-').is_some_and(|(time, pid)| {
        time.len() == 29
            && time.bytes().all(|b| b.is_ascii_digit())
            && pid.len() == 8
            && pid.bytes().all(|b| b.is_ascii_hexdigit())
    })
}

fn read_dir(source: &Path, data: &Path, wxid: &str) -> Result<PathBuf> {
    outside_source(source, &data.join(relative_dir(source, wxid)?))
}

fn snapshot_path(dir: &Path, id: &str) -> PathBuf {
    dir.join(id).with_extension("json")
}

fn snapshot_file(dir: &Path, id: &str) -> Result<fs::File> {
    ensure!(valid_id(id), "存储快照 ID 无效");
    let path = snapshot_path(dir, id);
    ensure!(
        fs::symlink_metadata(&path)
            .with_context(|| format!("找不到存储快照 {id}"))?
            .is_file(),
        "存储快照文件类型无效"
    );
    Ok(fs::File::open(path)?)
}

fn snapshot_ids(dir: &Path) -> Result<Vec<String>> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut ids = Vec::new();
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let Some(id) = name
            .to_str()
            .and_then(|name| name.strip_suffix(".json"))
            .filter(|id| valid_id(id))
        else {
            continue;
        };
        if entry.file_type()?.is_file() {
            ids.push(id.to_owned());
        }
    }
    ids.sort_unstable();
    Ok(ids)
}

fn validate(info: &SnapshotInfo, wxid: &str, id: &str) -> Result<()> {
    ensure!(
        info.version == VERSION && info.wxid == wxid && info.id == id,
        "存储快照版本、账号或 ID 不匹配"
    );
    Ok(())
}

fn kinds_owned(kinds: &BTreeMap<&'static str, Counts>) -> BTreeMap<String, Counts> {
    kinds
        .iter()
        .map(|(&kind, &counts)| (kind.to_owned(), counts))
        .collect()
}

pub fn capture(
    source: &Path,
    data: &Path,
    scan: &Scan,
    book: &ContactBook,
    resource_available: bool,
) -> Result<Value> {
    let dir = private_subdir(source, data, &relative_dir(source, &scan.wxid)?)?;
    let time = SystemTime::now().duration_since(UNIX_EPOCH)?;
    let id = format!(
        "{:020}{:09}-{:08x}",
        time.as_secs(),
        time.subsec_nanos(),
        std::process::id()
    );
    let snapshot = Snapshot {
        info: SnapshotInfo {
            version: VERSION,
            id,
            wxid: scan.wxid.clone(),
            created_at: time.as_secs(),
            files: scan.files,
            logical_bytes: scan.logical,
            allocated_bytes_estimate: scan.allocated,
            attributed_chats: scan.chats.len(),
            read_errors: scan.read_errors,
            has_contacts: book.usernames().next().is_some(),
            has_resource_index: resource_available,
            shared_content_files: scan.shared_content_files,
        },
        by_kind: kinds_owned(&scan.by_kind),
        chats: scan
            .chats
            .iter()
            .map(|(username, kinds)| {
                (
                    username.clone(),
                    Chat {
                        display_name: book.name(username).to_owned(),
                        kinds: kinds_owned(kinds),
                    },
                )
            })
            .collect(),
    };
    let mut temp = tempfile::NamedTempFile::new_in(&dir)?;
    serde_json::to_writer(temp.as_file_mut(), &snapshot)?;
    temp.as_file().sync_all()?;
    temp.persist_noclobber(snapshot_path(&dir, &snapshot.info.id))?;
    Ok(serde_json::to_value(snapshot.info)?)
}

pub fn list(source: &Path, data: &Path, wxid: &str) -> Result<Value> {
    #[derive(Deserialize)]
    struct Header {
        info: SnapshotInfo,
    }

    let dir = read_dir(source, data, wxid)?;
    let mut snapshots = Vec::new();
    for id in snapshot_ids(&dir)?.into_iter().rev() {
        let reader = io::BufReader::new(snapshot_file(&dir, &id)?);
        let header: Header =
            serde_json::from_reader(reader).with_context(|| format!("读取存储快照 {id} 失败"))?;
        validate(&header.info, wxid, &id)?;
        snapshots.push(header.info);
    }
    Ok(json!({ "wxid": wxid, "snapshots": snapshots }))
}

#[derive(Serialize)]
struct Change {
    before: Counts,
    after: Counts,
    files_delta: i128,
    logical_bytes_delta: i128,
    allocated_bytes_estimate_delta: i128,
}

impl Change {
    fn between(before: Counts, after: Counts) -> Self {
        Self {
            before,
            after,
            files_delta: i128::from(after.files) - i128::from(before.files),
            logical_bytes_delta: i128::from(after.logical) - i128::from(before.logical),
            allocated_bytes_estimate_delta: i128::from(after.allocated)
                - i128::from(before.allocated),
        }
    }
}

fn by_kind(
    before: Option<&BTreeMap<String, Counts>>,
    after: Option<&BTreeMap<String, Counts>>,
) -> BTreeMap<String, Change> {
    let kinds: BTreeSet<_> = before
        .into_iter()
        .chain(after)
        .flat_map(BTreeMap::keys)
        .collect();
    kinds
        .into_iter()
        .filter_map(|kind| {
            let from = before
                .and_then(|counts| counts.get(kind))
                .copied()
                .unwrap_or_default();
            let to = after
                .and_then(|counts| counts.get(kind))
                .copied()
                .unwrap_or_default();
            (from != to).then(|| (kind.clone(), Change::between(from, to)))
        })
        .collect()
}

fn chat_totals(chat: Option<&Chat>) -> Counts {
    let mut totals = Counts::default();
    for counts in chat.into_iter().flat_map(|chat| chat.kinds.values()) {
        totals.files = totals.files.saturating_add(counts.files);
        totals.logical = totals.logical.saturating_add(counts.logical);
        totals.allocated = totals.allocated.saturating_add(counts.allocated);
    }
    totals
}

#[derive(Serialize)]
struct ChatChange<'a> {
    username: &'a str,
    display_name: &'a str,
    totals: Change,
    by_kind: BTreeMap<String, Change>,
}

fn chat_changes<'a>(before: &'a Snapshot, after: &'a Snapshot) -> Vec<ChatChange<'a>> {
    let usernames: BTreeSet<_> = before.chats.keys().chain(after.chats.keys()).collect();
    let mut changes: Vec<_> = usernames
        .into_iter()
        .filter_map(|username| {
            let from = before.chats.get(username);
            let to = after.chats.get(username);
            let kinds = by_kind(from.map(|chat| &chat.kinds), to.map(|chat| &chat.kinds));
            if kinds.is_empty() {
                return None;
            }
            Some(ChatChange {
                username,
                display_name: to.or(from).map_or(username, |chat| &chat.display_name),
                totals: Change::between(chat_totals(from), chat_totals(to)),
                by_kind: kinds,
            })
        })
        .collect();
    changes.sort_unstable_by_key(|change| {
        (
            Reverse(change.totals.logical_bytes_delta.unsigned_abs()),
            change.username,
        )
    });
    changes
}

pub fn diff(
    source: &Path,
    data: &Path,
    wxid: &str,
    from: Option<&str>,
    to: Option<&str>,
    top: usize,
) -> Result<Value> {
    let dir = read_dir(source, data, wxid)?;
    let ids = snapshot_ids(&dir)?;
    let to = to
        .or_else(|| ids.last().map(String::as_str))
        .context("没有可比较的存储快照")?;
    ensure!(valid_id(to), "存储快照 ID 无效");
    let from = from
        .or_else(|| ids.iter().rev().map(String::as_str).find(|&id| id < to))
        .context("需要先保存更早的一份存储快照")?;
    ensure!(valid_id(from) && from < to, "起始快照必须早于结束快照");
    let read = |id: &str| -> Result<Snapshot> {
        let reader = io::BufReader::new(snapshot_file(&dir, id)?);
        let snapshot: Snapshot =
            serde_json::from_reader(reader).with_context(|| format!("读取存储快照 {id} 失败"))?;
        validate(&snapshot.info, wxid, id)?;
        Ok(snapshot)
    };
    let before = read(from)?;
    let after = read(to)?;
    let totals = |info: &SnapshotInfo| Counts {
        files: info.files,
        logical: info.logical_bytes,
        allocated: info.allocated_bytes_estimate,
    };
    let mut notes = vec!["会话变化仅统计已归属的媒体，共享文件可能计入多个会话"];
    if before.info.read_errors != 0 || after.info.read_errors != 0 {
        notes.push("存在未能读取的目录或文件，变化量可能不完整");
    }
    if before.info.has_contacts != after.info.has_contacts
        || before.info.has_resource_index != after.info.has_resource_index
    {
        notes.push("两次扫描的归属数据可用性不同，会话变化也可能来自重新归属");
    }
    let mut chats = chat_changes(&before, &after);
    let changed_chats = chats.len();
    chats.truncate(top);
    Ok(json!({
        "wxid": wxid,
        "from": before.info,
        "to": after.info,
        "totals": Change::between(totals(&before.info), totals(&after.info)),
        "by_kind": by_kind(Some(&before.by_kind), Some(&after.by_kind)),
        "chats": chats,
        "changed_chats": changed_chats,
        "notes": notes,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::storage;

    #[test]
    fn compares_saved_account_snapshots_without_rescanning() -> Result<()> {
        let root = tempfile::tempdir()?;
        let source = root.path().join("wechat");
        let media = source.join("account/msg/attach/hash/2025-04/Img");
        let data = root.path().join("wxkit");
        let book = ContactBook::default();
        fs::create_dir_all(&media)?;

        let scan = |chat: &str, kind| -> Result<Scan> {
            let mut scan = storage::scan(&source.join("account"), "wx-example", &book, None)?;
            scan.chats.insert(
                chat.to_owned(),
                BTreeMap::from([(kind, scan.by_kind[kind])]),
            );
            Ok(scan)
        };
        let thumbnail = media.join("example_t.dat");
        fs::write(&thumbnail, [1; 16])?;
        let first = capture(
            &source,
            &data,
            &scan("old-chat", "img_thumb")?,
            &book,
            false,
        )?;
        fs::remove_file(thumbnail)?;
        fs::write(media.join("example.dat"), [1; 64])?;
        let second = capture(&source, &data, &scan("new-chat", "img_orig")?, &book, false)?;
        fs::remove_dir_all(source.join("account"))?;

        let history = list(&source, &data, "wx-example")?;
        assert_eq!(history["snapshots"][0]["id"], second["id"]);
        assert_eq!(history["snapshots"][1]["id"], first["id"]);
        let result = diff(&source, &data, "wx-example", None, None, 10)?;
        assert_eq!(result["totals"]["logical_bytes_delta"], 48);
        assert_eq!(result["by_kind"]["img_thumb"]["logical_bytes_delta"], -16);
        assert_eq!(result["chats"][0]["username"], "new-chat");
        assert_eq!(
            result["chats"][0]["by_kind"]["img_orig"]["logical_bytes_delta"],
            64
        );
        assert_eq!(result["chats"][1]["username"], "old-chat");
        assert_eq!(result["chats"][1]["totals"]["logical_bytes_delta"], -16);
        assert!(diff(&source, &data, "wx-example", None, Some("../other"), 10).is_err());

        let backup = root.path().join("backup");
        fs::create_dir(&backup)?;
        assert_eq!(list(&backup, &data, "wx-example")?["snapshots"], json!([]));
        Ok(())
    }
}
