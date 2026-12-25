use super::{image_dat, resource, Databases};
use crate::platform::media_output;
use anyhow::{ensure, Context, Result};
use rusqlite::{params, Connection};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};

const RESOURCE_DB: &str = "message/message_resource.db";
const MAX_DETAIL_ROWS: usize = 32;

pub struct Target<'a> {
    pub chat_username: &'a str,
    pub local_id: i64,
    pub server_id: i64,
    pub create_time: i64,
    pub msg_type: &'a str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Located,
    Candidate,
    StoredInDatabase,
    Missing,
    Ambiguous,
    Unavailable,
    Unsupported,
}

#[derive(Debug, Serialize)]
pub struct Report {
    kind: String,
    pub status: Status,
    reason: Option<&'static str>,
    pub files: Vec<LocalFile>,
    pub database_payload: Option<DatabasePayload>,
    skipped_databases: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct LocalFile {
    pub path: PathBuf,
    pub relative_path: PathBuf,
    pub role: &'static str,
    pub bytes: u64,
    evidence: &'static str,
    #[serde(skip)]
    metadata: fs::Metadata,
}

#[derive(Debug, Serialize)]
pub struct DatabasePayload {
    pub database: String,
    pub bytes: u64,
}

#[derive(Debug, Serialize)]
pub struct ExportedFile {
    pub path: PathBuf,
    pub relative_path: PathBuf,
    pub bytes: u64,
    pub status: Status,
    #[serde(flatten)]
    pub(super) decrypted: Option<Decryption>,
}

#[derive(Debug, Serialize)]
pub(super) struct Decryption {
    decrypted_format: &'static str,
    pub(super) image_type: &'static str,
}

impl Report {
    fn new(target: &Target<'_>, status: Status, reason: &'static str) -> Self {
        Self {
            kind: target.msg_type.to_owned(),
            status,
            reason: Some(reason),
            files: Vec::new(),
            database_payload: None,
            skipped_databases: Vec::new(),
        }
    }
}

pub fn locate(dbs: &Databases<'_>, account_root: &Path, target: Target<'_>) -> Result<Report> {
    if !matches!(target.msg_type, "image" | "video" | "file" | "voice") {
        return Ok(Report::new(&target, Status::Unsupported, "message_type"));
    }
    if target.chat_username.is_empty()
        || (target.server_id <= 0 && (target.local_id <= 0 || target.create_time <= 0))
    {
        return Ok(Report::new(
            &target,
            Status::Unavailable,
            "message_identity",
        ));
    }
    ensure!(safe_component(dbs.wxid), "账号目录名无效");
    let root = dbs.root.canonicalize()?.join(dbs.wxid);
    ensure!(
        account_root.canonicalize()? == root && fs::symlink_metadata(&root)?.is_dir(),
        "消息附件仅可位于当前账号目录"
    );
    if target.msg_type == "voice" {
        return Ok(voice(dbs, &target));
    }
    let indexed = dbs.read(RESOURCE_DB, |db| read_resource(db, &target));
    let mut report = match indexed {
        Ok(Indexed::Found(resource)) => match possible_files(&root, &target, resource) {
            Some((directory, paths)) => find_files(&root, &target, &directory, &paths)?,
            None => Report::new(&target, Status::Unavailable, "resource_metadata"),
        },
        Ok(Indexed::Missing) => Report::new(&target, Status::Missing, "resource_record"),
        Ok(Indexed::Ambiguous) => Report::new(&target, Status::Ambiguous, "resource_records"),
        Err(_) => {
            let mut report = Report::new(&target, Status::Unavailable, "resource_database");
            report.skipped_databases.push(RESOURCE_DB.to_owned());
            report
        }
    };
    report.files.sort_by_key(|item| match item.role {
        "original" => 0,
        "high_resolution" => 1,
        "medium_thumbnail" => 2,
        _ => 3,
    });
    Ok(report)
}

pub fn export_file(
    wechat_root: &Path,
    account_root: &Path,
    report: &Report,
    selected: &Path,
    out: &Path,
    keys: Option<&image_dat::Keys>,
) -> Result<ExportedFile> {
    export_file_with_options(
        wechat_root,
        account_root,
        report,
        selected,
        out,
        keys,
        &super::wxgf::TranscodeOptions::default(),
    )
}

pub fn export_file_with_options(
    wechat_root: &Path,
    account_root: &Path,
    report: &Report,
    selected: &Path,
    out: &Path,
    keys: Option<&image_dat::Keys>,
    wxgf_opts: &super::wxgf::TranscodeOptions<'_>,
) -> Result<ExportedFile> {
    ensure!(
        matches!(report.status, Status::Located | Status::Candidate),
        "本次定位结果没有可导出的附件文件"
    );
    let item = report
        .files
        .iter()
        .find(|item| item.relative_path == selected)
        .context("请选择本次定位返回的附件相对路径")?;
    let root = wechat_root.canonicalize()?;
    let account = account_root.canonicalize()?;
    ensure!(
        account.parent() == Some(root.as_path()) && account_root.symlink_metadata()?.is_dir(),
        "消息附件仅可位于当前账号目录"
    );
    let source = account.join(&item.relative_path);
    let source_parent = source.parent().context("附件来源缺少父目录")?;
    ensure!(
        source == item.path && inside_directory(&account, source_parent)?,
        "附件来源已变化，请重新定位"
    );
    recheck_source(&source, &item.metadata)?;
    let mut input = fs::File::open(&source)?;
    ensure!(
        same_file_snapshot(&item.metadata, &input.metadata()?)?,
        "附件来源已变化，请重新定位"
    );

    let name = out
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| safe_component(name))
        .context("请指定有效的导出文件名")?;
    let parent = out
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let parent = media_output(&root, parent)?;
    let destination = parent.join(name);
    ensure!(
        local_metadata(&destination)?.is_none(),
        "导出目标已存在，请指定新文件名"
    );
    fs::create_dir_all(&parent)?;
    ensure!(
        media_output(&root, &parent)? == parent,
        "导出目录已变化，请重新选择目标"
    );
    let mut temporary = tempfile::NamedTempFile::new_in(&parent)?;

    let (bytes, decrypted) = if let Some(keys) = keys {
        let data = image_dat::read_image(&input)?;
        let read = data.len();
        let mut opts = wxgf_opts.clone();
        if opts.mode == super::wxgf::Mode::Auto
            && out
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("png"))
        {
            opts.prefer_png = true;
        }
        let image = image_dat::decode_with_options(data, keys, &opts)?;
        temporary.write_all(&image.bytes)?;
        (
            read as u64,
            Some(Decryption {
                decrypted_format: image.format,
                image_type: image.image_type,
            }),
        )
    } else {
        let mut reader = (&mut input).take(item.bytes.saturating_add(1));
        (io::copy(&mut reader, temporary.as_file_mut())?, None)
    };
    ensure!(
        bytes == item.bytes && same_file_snapshot(&item.metadata, &input.metadata()?)?,
        "复制期间附件已变化，请重新定位"
    );
    recheck_source(&source, &item.metadata)?;
    temporary.as_file().sync_all()?;
    let bytes = temporary.as_file().metadata()?.len();
    ensure!(
        media_output(&root, &parent)? == parent,
        "导出目录已变化，请重新选择目标"
    );
    temporary
        .persist_noclobber(&destination)
        .map_err(|err| err.error)
        .context("提交附件导出失败")?;
    Ok(ExportedFile {
        path: destination,
        relative_path: item.relative_path.clone(),
        bytes,
        status: report.status,
        decrypted,
    })
}

fn recheck_source(path: &Path, expected: &fs::Metadata) -> Result<()> {
    let current = local_metadata(path)?.context("附件已不存在，请重新定位")?;
    ensure!(
        has_no_alias(path)? && same_file_snapshot(expected, &current)?,
        "附件来源已变化，请重新定位"
    );
    Ok(())
}

fn same_file_snapshot(expected: &fs::Metadata, current: &fs::Metadata) -> Result<bool> {
    if !current.is_file()
        || expected.len() != current.len()
        || expected.modified()? != current.modified()?
    {
        return Ok(false);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok(expected.dev() == current.dev()
            && expected.ino() == current.ino()
            && expected.ctime() == current.ctime()
            && expected.ctime_nsec() == current.ctime_nsec())
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        Ok(expected.creation_time() == current.creation_time())
    }
}

#[derive(Debug)]
struct Resource {
    md5: Option<String>,
    name_and_size: Option<(String, u64)>,
}

enum Indexed {
    Missing,
    Ambiguous,
    Found(Resource),
}

fn read_resource(db: &Connection, target: &Target<'_>) -> Result<Indexed> {
    let filter = if target.server_id > 0 {
        "i.message_svr_id=?2"
    } else {
        "i.message_local_id=?2 AND i.message_create_time=?3"
    };
    let id = if target.server_id > 0 {
        target.server_id
    } else {
        target.local_id
    };
    let mut bind = vec![
        rusqlite::types::Value::from(target.chat_username.to_owned()),
        id.into(),
    ];
    if target.server_id <= 0 {
        bind.push(target.create_time.into());
    }
    let mut statement = db.prepare(&format!(
        "SELECT i.message_id,
                CASE WHEN length(i.packed_info)<=65536 THEN i.packed_info END
         FROM MessageResourceInfo i
         JOIN ChatName2Id c ON c.rowid=i.chat_id
         WHERE c.user_name=?1 AND {filter} LIMIT 2"
    ))?;
    let mut matches = statement.query(rusqlite::params_from_iter(bind))?;
    let Some(row) = matches.next()? else {
        return Ok(Indexed::Missing);
    };
    let message_id: i64 = row.get(0)?;
    let packed: Option<Vec<u8>> = row.get(1)?;
    if matches.next()?.is_some() {
        return Ok(Indexed::Ambiguous);
    }

    let mut resource = Resource {
        md5: packed.as_deref().and_then(resource::md5_from_info_packed),
        name_and_size: None,
    };
    if target.msg_type != "file" {
        return Ok(Indexed::Found(resource));
    }

    let mut statement = db.prepare(
        "SELECT CASE WHEN length(packed_info)<=65536 THEN packed_info END, size
         FROM MessageResourceDetail WHERE message_id=?1 AND length(packed_info)>0
         LIMIT ?2",
    )?;
    let mut details = statement.query(params![message_id, MAX_DETAIL_ROWS + 1])?;
    let mut candidates = BTreeSet::new();
    let mut row_count = 0;
    while let Some(row) = details.next()? {
        row_count += 1;
        if row_count > MAX_DETAIL_ROWS {
            return Ok(Indexed::Ambiguous);
        }
        let packed: Option<Vec<u8>> = row.get(0)?;
        let size: Option<i64> = row.get(1)?;
        if let (Some(name), Some(size)) = (
            packed
                .as_deref()
                .and_then(resource::name_from_detail_packed),
            size.and_then(|n| u64::try_from(n).ok()),
        ) {
            if safe_component(&name) {
                candidates.insert((name, size));
            }
        }
    }
    if candidates.len() > 1 {
        return Ok(Indexed::Ambiguous);
    }
    resource.name_and_size = candidates.pop_first();
    Ok(Indexed::Found(resource))
}

struct Variant {
    child: Option<&'static str>,
    name: String,
    role: &'static str,
    size: Option<u64>,
    evidence: &'static str,
}

fn possible_files(
    root: &Path,
    target: &Target<'_>,
    resource: Resource,
) -> Option<(PathBuf, Vec<Variant>)> {
    let parts: &[(&str, &str, &str)] = match target.msg_type {
        "image" => &[
            ("", ".dat", "original"),
            ("_h", ".dat", "high_resolution"),
            ("_t", ".dat", "thumbnail"),
            ("_t_M", ".dat", "medium_thumbnail"),
        ],
        "video" => &[("", ".mp4", "original"), ("_thumb", ".jpg", "thumbnail")],
        "file" => {
            return resource.name_and_size.map(|(name, size)| {
                (
                    root.join("msg/file"),
                    vec![Variant {
                        child: None,
                        name,
                        role: "original",
                        size: Some(size),
                        evidence: "resource_detail_name_and_size",
                    }],
                )
            });
        }
        _ => unreachable!("定位层只接受支持的消息类型"),
    };
    let md5 = resource.md5?.to_ascii_lowercase();
    let (directory, child) = if target.msg_type == "image" {
        let chat_hash = format!("{:x}", md5::compute(target.chat_username));
        (root.join("msg/attach").join(chat_hash), Some("Img"))
    } else {
        (root.join("msg/video"), None)
    };
    let variants = parts
        .iter()
        .map(|&(suffix, extension, role)| Variant {
            child,
            name: format!("{md5}{suffix}{extension}"),
            role,
            size: None,
            evidence: "resource_md5_filename",
        })
        .collect();
    Some((directory, variants))
}

fn find_files(
    root: &Path,
    target: &Target<'_>,
    directory: &Path,
    variants: &[Variant],
) -> Result<Report> {
    let mut report = Report::new(target, Status::Missing, "local_file");
    if !inside_directory(root, directory)? {
        return Ok(report);
    }
    let mut paths = BTreeMap::new();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        if !entry.file_name().to_str().is_some_and(month_name) || !entry.file_type()?.is_dir() {
            continue;
        }
        let month = entry.path();
        for variant in variants {
            let folder = variant
                .child
                .map_or_else(|| month.clone(), |path| month.join(path));
            if !inside_directory(root, &folder)? {
                continue;
            }
            let file = folder.join(&variant.name);
            let Some(metadata) = local_metadata(&file)? else {
                continue;
            };
            if !metadata.is_file()
                || (variant.size.is_none() && metadata.len() == 0)
                || variant.size.is_some_and(|size| size != metadata.len())
                || !has_no_alias(&file)?
            {
                continue;
            }
            let relative_path = file.strip_prefix(root)?.to_path_buf();
            let found = LocalFile {
                path: file,
                relative_path,
                role: variant.role,
                bytes: metadata.len(),
                evidence: variant.evidence,
                metadata,
            };
            if paths.insert(variant.role, found).is_some() {
                return Ok(Report::new(target, Status::Ambiguous, "local_paths"));
            }
        }
    }
    if !paths.is_empty() {
        if target.msg_type == "file" {
            report.status = Status::Candidate;
            report.reason = Some("name_and_size_only");
        } else {
            report.status = Status::Located;
            report.reason = None;
        }
        report.files = paths.into_values().collect();
    }
    Ok(report)
}

fn inside_directory(root: &Path, directory: &Path) -> Result<bool> {
    let mut current = root.to_path_buf();
    for part in directory.strip_prefix(root)?.components() {
        let Component::Normal(name) = part else {
            return Ok(false);
        };
        current.push(name);
        let Some(metadata) = local_metadata(&current)? else {
            return Ok(false);
        };
        if !metadata.is_dir() {
            return Ok(false);
        }
    }
    has_no_alias(directory)
}

fn has_no_alias(path: &Path) -> Result<bool> {
    match path.canonicalize() {
        Ok(canonical) => Ok(canonical == path),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err).with_context(|| format!("无法核对本地附件路径 {}", path.display())),
    }
}

fn local_metadata(path: &Path) -> Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(Some(metadata)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).with_context(|| format!("无法读取本地附件路径 {}", path.display())),
    }
}

fn safe_component(value: &str) -> bool {
    let mut parts = Path::new(value).components();
    !value.contains(['/', '\\', ':'])
        && !value.chars().any(char::is_control)
        && matches!(
            (parts.next(), parts.next()),
            (Some(Component::Normal(_)), None)
        )
}

fn month_name(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 7
        && bytes[4] == b'-'
        && bytes[..4].iter().all(u8::is_ascii_digit)
        && value
            .get(5..)
            .and_then(|month| month.parse::<u8>().ok())
            .is_some_and(|month| (1..=12).contains(&month))
}

fn voice(dbs: &Databases<'_>, target: &Target<'_>) -> Report {
    let mut report = Report::new(target, Status::Missing, "local_voice_payload");
    let mut readable = 0;
    for db in dbs.dbs {
        let is_media_shard = db
            .rel_path
            .strip_prefix("message/media_")
            .and_then(|name| name.strip_suffix(".db"))
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
        if !is_media_shard {
            continue;
        }
        match dbs.read(&db.rel_path, |conn| {
            read_voice::<u64>(conn, target, "length(v.voice_data)")
        }) {
            Ok(bytes) => {
                readable += 1;
                for bytes in bytes {
                    if report.database_payload.is_some() {
                        report.status = Status::Ambiguous;
                        report.reason = Some("voice_records");
                        report.database_payload = None;
                        return report;
                    }
                    report.database_payload = Some(DatabasePayload {
                        database: db.rel_path.clone(),
                        bytes,
                    });
                }
            }
            Err(_) => report.skipped_databases.push(db.rel_path.clone()),
        }
    }
    if report.database_payload.is_some() {
        report.status = Status::StoredInDatabase;
        report.reason = None;
    } else if readable == 0 || !report.skipped_databases.is_empty() {
        report.status = Status::Unavailable;
        report.reason = Some("voice_database");
    }
    report
}

pub fn voice_bytes(
    dbs: &Databases<'_>,
    target: &Target<'_>,
    payload: &DatabasePayload,
) -> Result<Vec<u8>> {
    ensure!(payload.bytes <= 64 * 1024 * 1024, "语音超过 64 MiB");
    dbs.read(&payload.database, |conn| {
        let mut rows = read_voice::<Vec<u8>>(conn, target, "v.voice_data")?;
        ensure!(rows.len() == 1, "语音记录已变化");
        Ok(rows.remove(0))
    })
}
fn read_voice<T: rusqlite::types::FromSql>(
    conn: &Connection,
    target: &Target<'_>,
    column: &str,
) -> Result<Vec<T>> {
    let filter = if target.server_id > 0 {
        "v.svr_id=?2"
    } else {
        "v.local_id=?2 AND v.create_time=?3"
    };
    let id = if target.server_id > 0 {
        target.server_id
    } else {
        target.local_id
    };
    let mut bind = vec![
        rusqlite::types::Value::from(target.chat_username.to_owned()),
        id.into(),
    ];
    if target.server_id <= 0 {
        bind.push(target.create_time.into());
    }
    let mut statement = conn.prepare(&format!(
        "SELECT {column} FROM VoiceInfo v
         JOIN Name2Id n ON n.rowid=v.chat_name_id
         WHERE n.user_name=?1 AND {filter}
            AND typeof(v.voice_data)='blob' AND length(v.voice_data)>0 LIMIT 2"
    ))?;
    let sizes = statement
        .query_map(rusqlite::params_from_iter(bind), |row| row.get::<_, T>(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(sizes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{accounts::Account, keystore::Store};
    use rusqlite::Connection;
    use tempfile::TempDir;

    const CHAT: &str = "wxid_fixture";
    const ACCOUNT: &str = "wxid_test_account";
    const MD5: &str = "4bff7357f6790dd4e949368e49e37619";

    struct Fixture {
        temp: TempDir,
        root: PathBuf,
        account_root: PathBuf,
    }

    impl Fixture {
        fn new() -> Result<Self> {
            let temp = tempfile::tempdir()?;
            let root = temp.path().join("xwechat_files");
            let account_root = root.join(ACCOUNT);
            fs::create_dir_all(account_root.join("db_storage/message"))?;
            Ok(Self {
                temp,
                root,
                account_root,
            })
        }

        fn database(&self, name: &str) -> Result<Connection> {
            Ok(Connection::open(
                self.account_root.join("db_storage").join(name),
            )?)
        }

        fn resources(&self) -> Result<Connection> {
            let db = self.database(RESOURCE_DB)?;
            db.execute_batch(
                "CREATE TABLE ChatName2Id(user_name TEXT);
                 CREATE TABLE MessageResourceInfo(
                    message_id INTEGER, chat_id INTEGER, message_local_id INTEGER,
                    message_svr_id INTEGER, message_create_time INTEGER, packed_info BLOB
                 );
                 CREATE TABLE MessageResourceDetail(message_id INTEGER, size INTEGER, packed_info BLOB);
                 INSERT INTO ChatName2Id VALUES ('wxid_fixture'), ('wxid_other');",
            )?;
            let mut packed = vec![0x12, 0x22, 0x0a, 0x20];
            packed.extend_from_slice(MD5.as_bytes());
            db.execute(
                "INSERT INTO MessageResourceInfo VALUES (10, 1, 9, 999, 123, ?1)",
                [packed],
            )?;
            Ok(db)
        }

        fn locate(&self, kind: &str, server_id: i64) -> Result<Report> {
            let account = Account {
                wxid: ACCOUNT.to_owned(),
                storage: self.account_root.join("db_storage"),
            };
            let dbs = account.scan()?;
            let store = Store::load(self.temp.path(), ACCOUNT)?;
            let cache = self.temp.path().join("cache");
            locate(
                &Databases {
                    root: &self.root,
                    cache: &cache,
                    wxid: ACCOUNT,
                    dbs: &dbs,
                    store: &store,
                },
                &self.account_root,
                Target {
                    chat_username: CHAT,
                    local_id: 9,
                    server_id,
                    create_time: 123,
                    msg_type: kind,
                },
            )
        }

        fn put(&self, path: &str) -> Result<()> {
            let path = self.account_root.join(path);
            fs::create_dir_all(path.parent().unwrap())?;
            fs::write(path, b"data")?;
            Ok(())
        }
    }

    #[test]
    fn locates_exact_indexed_photo_variants_and_video() -> Result<()> {
        let fixture = Fixture::new()?;
        let db = fixture.resources()?;
        let attach = format!("msg/attach/{:x}", md5::compute(CHAT));
        fixture.put(&format!("{attach}/2026-12/Img/{MD5}.dat"))?;
        fixture.put(&format!("{attach}/2026-12/Img/{MD5}_h.dat"))?;
        fixture.put(&format!("msg/video/2026-11/{MD5}.mp4"))?;
        fixture.put(&format!("msg/video/2026-11/{MD5}_thumb.jpg"))?;
        fixture.put(&format!("msg/attach/another/2026-12/Img/{MD5}.dat"))?;
        drop(db);
        let image = fixture.locate("image", 999)?;
        assert_eq!(image.status, Status::Located);
        assert_eq!(image.files.len(), 2);
        assert_eq!(image.files[0].role, "original");
        assert_eq!(image.files[1].role, "high_resolution");
        let video = fixture.locate("video", 999)?;
        assert_eq!(video.files.len(), 2);
        assert_eq!(video.files[0].evidence, "resource_md5_filename");
        assert_eq!(fixture.locate("video", 1000)?.status, Status::Missing);
        fixture.put(&format!("{attach}/2026-10/Img/{MD5}.dat"))?;
        let conflicting = fixture.locate("image", 999)?;
        assert_eq!(conflicting.status, Status::Ambiguous);
        assert!(conflicting.files.is_empty());
        Ok(())
    }

    #[test]
    fn uses_detail_name_and_size_and_rejects_outside_paths() -> Result<()> {
        let fixture = Fixture::new()?;
        let db = fixture.resources()?;
        let name = "文件.pdf";
        let packed = |name: &str| {
            let mut bytes = vec![0x0a, name.len() as u8 + 2, 0x0a, name.len() as u8];
            bytes.extend_from_slice(name.as_bytes());
            bytes
        };
        db.execute(
            "INSERT INTO MessageResourceDetail VALUES (10, 4, ?1)",
            [packed(name)],
        )?;
        db.execute(
            "INSERT INTO MessageResourceDetail VALUES (10, 4, ?1)",
            [packed("../outside.pdf")],
        )?;
        let original = format!("msg/file/2026-11/{name}");
        fixture.put(&original)?;
        let other = fixture
            .account_root
            .join(format!("msg/file/2026-12/{name}"));
        fs::create_dir_all(other.parent().unwrap())?;
        fs::write(&other, b"wrong size")?;
        let report = fixture.locate("file", 0)?;
        assert_eq!(report.status, Status::Candidate);
        assert_eq!(report.files.len(), 1);
        assert_eq!(report.files[0].bytes, 4);
        fs::write(&other, b"same")?;
        assert_eq!(fixture.locate("file", 999)?.status, Status::Ambiguous);

        fs::remove_file(fixture.account_root.join(original))?;
        let report = serde_json::to_value(fixture.locate("file", 999)?)?;
        assert_eq!(report["status"], "candidate");
        assert_eq!(report["reason"], "name_and_size_only");
        let path = report["files"][0]["path"].as_str().unwrap();
        assert_eq!(Path::new(path), other.canonicalize()?);

        for bad in [
            "..",
            ".",
            "/absolute",
            "nested/name",
            "nested\\name",
            "C:ads",
        ] {
            assert!(!safe_component(bad), "{bad}");
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn lookup_skips_symlinked_media_folders_and_files() -> Result<()> {
        use std::os::unix::fs::symlink;
        let fixture = Fixture::new()?;
        fixture.resources()?;
        let month = fixture.account_root.join("msg/video/2026-12");
        let outside = fixture.temp.path().join("outside");
        fs::create_dir_all(month.parent().unwrap())?;
        fs::create_dir(&outside)?;
        fs::write(outside.join(format!("{MD5}.mp4")), b"data")?;
        symlink(&outside, &month)?;
        assert_eq!(fixture.locate("video", 999)?.status, Status::Missing);
        fs::remove_file(&month)?;
        fs::create_dir(&month)?;
        symlink(
            outside.join(format!("{MD5}.mp4")),
            month.join(format!("{MD5}.mp4")),
        )?;
        assert_eq!(fixture.locate("video", 999)?.status, Status::Missing);
        Ok(())
    }

    #[test]
    fn identifies_voice_blob_by_message_in_media_shard() -> Result<()> {
        let fixture = Fixture::new()?;
        assert_eq!(fixture.locate("voice", 999)?.status, Status::Unavailable);
        let db = fixture.database("message/media_1.db")?;
        db.execute_batch(
            "CREATE TABLE Name2Id(user_name TEXT);
             CREATE TABLE VoiceInfo(
                chat_name_id INTEGER, create_time INTEGER, local_id INTEGER,
                svr_id INTEGER, voice_data BLOB, data_index INTEGER
             );
             INSERT INTO Name2Id VALUES ('wxid_fixture'), ('wxid_other');
             INSERT INTO VoiceInfo VALUES (1, 123, 9, 999, x'010203', 0),
                                          (2, 123, 9, 999, x'0102', 0);",
        )?;
        let report = fixture.locate("voice", 999)?;
        assert_eq!(report.status, Status::StoredInDatabase);
        assert!(report.files.is_empty());
        let item = report.database_payload.unwrap();
        assert_eq!(item.database, "message/media_1.db");
        assert_eq!(item.bytes, 3);
        assert_eq!(fixture.locate("voice", 888)?.status, Status::Missing);
        db.execute_batch("INSERT INTO VoiceInfo VALUES (1, 123, 9, 999, x'0102', 1);")?;
        assert_eq!(fixture.locate("voice", 999)?.status, Status::Ambiguous);
        Ok(())
    }

    #[test]
    fn export_requires_an_exact_selection_and_preserves_candidate_status() -> Result<()> {
        let fixture = Fixture::new()?;
        let db = fixture.resources()?;
        let name = b"report.pdf";
        let mut packed = vec![0x0a, name.len() as u8 + 2, 0x0a, name.len() as u8];
        packed.extend_from_slice(name);
        db.execute(
            "INSERT INTO MessageResourceDetail VALUES (10, 4, ?1)",
            [packed],
        )?;
        let relative = "msg/file/2026-12/report.pdf";
        fixture.put(relative)?;
        let report = fixture.locate("file", 999)?;
        let export = |selected: &Path, out: &Path| {
            export_file(
                &fixture.root,
                &fixture.account_root,
                &report,
                selected,
                out,
                None,
            )
        };
        let out = fixture.temp.path().join("export/history/report.pdf");
        assert!(export(Path::new("msg/file/2026-11/report.pdf"), &out).is_err());
        assert!(!out.exists());
        assert!(export(Path::new(relative), &fixture.root.join("rejected.pdf")).is_err());
        assert!(!fixture.root.join("rejected.pdf").exists());

        let exported = export(Path::new(relative), &out)?;
        assert_eq!(exported.status, Status::Candidate);
        assert_eq!(exported.relative_path, Path::new(relative));
        assert_eq!(exported.bytes, 4);
        assert_eq!(fs::read(&out)?, b"data");
        assert_eq!(fs::read(fixture.account_root.join(relative))?, b"data");

        fs::write(&out, b"existing target")?;
        assert!(export(Path::new(relative), &out).is_err());
        assert_eq!(fs::read(&out)?, b"existing target");

        let changed = out.with_file_name("changed.pdf");
        fs::write(fixture.account_root.join(relative), b"changed source file")?;
        assert!(export(Path::new(relative), &changed).is_err());
        assert!(!changed.exists());
        Ok(())
    }

    #[test]
    fn concurrent_attachment_exports_publish_a_single_complete_file() -> Result<()> {
        let fixture = Fixture::new()?;
        fixture.resources()?;
        let relative = format!("msg/video/2026-12/{MD5}.mp4");
        fixture.put(&relative)?;
        let report = fixture.locate("video", 999)?;
        let out = fixture.temp.path().join("concurrent").join("video.mp4");
        fs::create_dir_all(out.parent().unwrap())?;
        let barrier = std::sync::Barrier::new(2);
        let export = || {
            barrier.wait();
            export_file(
                &fixture.root,
                &fixture.account_root,
                &report,
                Path::new(&relative),
                &out,
                None,
            )
        };
        let published = std::thread::scope(|scope| {
            let first = scope.spawn(export);
            let second = scope.spawn(export);
            usize::from(first.join().unwrap().is_ok()) + usize::from(second.join().unwrap().is_ok())
        });
        assert_eq!(published, 1);
        assert_eq!(fs::read(&out)?, b"data");
        assert_eq!(fs::read_dir(out.parent().unwrap())?.count(), 1);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn attachment_export_rechecks_source_and_destination_aliases() -> Result<()> {
        use std::os::unix::fs::symlink;
        let fixture = Fixture::new()?;
        fixture.resources()?;
        let relative = format!("msg/video/2026-12/{MD5}.mp4");
        fixture.put(&relative)?;
        let report = fixture.locate("video", 999)?;
        let export = |out: &Path| {
            export_file(
                &fixture.root,
                &fixture.account_root,
                &report,
                Path::new(&relative),
                out,
                None,
            )
        };
        let temp = fixture.temp.path();
        let alias = temp.join("out-alias");
        symlink(&fixture.root, &alias)?;
        assert!(export(&alias.join("video.mp4")).is_err());
        assert!(!fixture.root.join("video.mp4").exists());
        let out = temp.join("video.mp4");
        let missing = temp.join("missing.mp4");
        symlink(&missing, &out)?;
        assert!(export(&out).is_err());
        assert!(!missing.exists());

        let outside = temp.join("outside.mp4");
        fs::write(&outside, b"data")?;
        let source = fixture.account_root.join(&relative);
        fs::remove_file(&source)?;
        symlink(&outside, &source)?;
        assert!(export(&temp.join("source-changed.mp4")).is_err());
        assert!(!temp.join("source-changed.mp4").exists());
        Ok(())
    }
}
