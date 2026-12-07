use super::{
    clean::{self, Candidate, Selection, Selector},
    contact::ContactBook,
    resource::ResourceIndex,
};
use crate::core::paths;
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::File,
    io::{BufRead, BufReader, BufWriter, Write},
    path::{Component, Path, PathBuf},
};
use tempfile::NamedTempFile;

const VERSION: u32 = 1;

pub struct Scope<'a> {
    pub source: &'a Path,
    pub account_dir: &'a Path,
    pub data: &'a Path,
    pub wxid: &'a str,
}

#[derive(Deserialize, Serialize)]
pub struct Info {
    pub name: String,
    pub created_at: u64,
    pub total_files: u64,
    pub total_bytes: u64,
}

#[derive(Deserialize, Serialize)]
struct Header<S> {
    version: u32,
    info: Info,
    wxid: String,
    account_dir: PathBuf,
    selector: S,
}

#[derive(Deserialize, Serialize)]
struct Entry {
    kind: String,
    size: u64,
    mtime_ns: u128,
    ctime_ns: i128,
    dev: u64,
    ino: u64,
    nlink: u64,
    owners: Vec<String>,
    original_status: Option<String>,
    replacement_rel: Option<String>,
}

impl From<&Candidate> for Entry {
    fn from(item: &Candidate) -> Self {
        Self {
            kind: item.kind.to_owned(),
            size: item.size,
            mtime_ns: item.mtime_ns,
            ctime_ns: item.ctime_ns,
            dev: item.dev,
            ino: item.ino,
            nlink: item.nlink,
            owners: item.owners.clone(),
            original_status: item.original_status.map(str::to_owned),
            replacement_rel: item.replacement_rel.clone(),
        }
    }
}

impl Entry {
    fn matches(&self, item: &Candidate) -> bool {
        self.kind == item.kind
            && self.size == item.size
            && self.mtime_ns == item.mtime_ns
            && self.ctime_ns == item.ctime_ns
            && self.dev == item.dev
            && self.ino == item.ino
            && self.nlink == item.nlink
            && self.owners == item.owners
            && self.original_status.as_deref() == item.original_status
            && self.replacement_rel == item.replacement_rel
    }
}

fn plan_relative(scope: &Scope<'_>, name: &str) -> Result<PathBuf> {
    ensure!(
        (1..=64).contains(&name.len())
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')),
        "计划名须为 1 至 64 个字母、数字、短横线或下划线"
    );
    let mut components = Path::new(scope.wxid).components();
    ensure!(
        matches!(components.next(), Some(Component::Normal(part)) if part == scope.wxid)
            && components.next().is_none(),
        "计划账号不合法"
    );
    Ok(Path::new("plans").join(scope.wxid))
}

fn account_dir(scope: &Scope<'_>) -> Result<PathBuf> {
    let source = scope
        .source
        .canonicalize()
        .context("无法定位微信数据目录")?;
    let account = scope
        .account_dir
        .canonicalize()
        .context("无法定位计划账号目录")?;
    ensure!(
        account.is_dir() && account == source.join(scope.wxid),
        "计划账号目录与微信数据目录不匹配"
    );
    Ok(account)
}

fn plan_name(name: &str) -> String {
    format!("plan-{name}.jsonl")
}

pub fn save(
    scope: &Scope<'_>,
    name: &str,
    selector: &Selector,
    selection: &Selection,
) -> Result<Info> {
    let relative = plan_relative(scope, name)?;
    let header = Header {
        version: VERSION,
        info: Info {
            name: name.to_owned(),
            created_at: paths::now(),
            total_files: selection.total_files,
            total_bytes: selection.total_bytes,
        },
        wxid: scope.wxid.to_owned(),
        account_dir: account_dir(scope)?,
        selector,
    };
    let dir = paths::private_subdir(scope.source, scope.data, &relative)?;
    let file_name = dir.join(plan_name(name));
    let mut file = NamedTempFile::new_in(&dir)?;
    {
        let mut writer = BufWriter::new(file.as_file_mut());
        serde_json::to_writer(&mut writer, &header)?;
        writer.write_all(b"\n")?;
        for item in &selection.items {
            serde_json::to_writer(&mut writer, &(&item.rel, Entry::from(item)))?;
            writer.write_all(b"\n")?;
        }
        writer.flush()?;
    }
    file.as_file().sync_all()?;
    file.persist_noclobber(&file_name)
        .with_context(|| format!("保存计划 {name} 失败，请选择未使用的计划名"))?;
    Ok(header.info)
}

fn open_plan(scope: &Scope<'_>, name: &str) -> Result<BufReader<File>> {
    let relative = plan_relative(scope, name)?;
    ensure!(
        scope
            .data
            .symlink_metadata()
            .is_ok_and(|meta| meta.is_dir()),
        "未找到计划 {name}"
    );
    let mut dir = paths::outside_source(scope.source, scope.data)?;
    // 不跟随状态目录下的符号链接，也不为查询创建目录。
    for part in relative.components() {
        dir.push(part.as_os_str());
        ensure!(
            dir.symlink_metadata().is_ok_and(|meta| meta.is_dir()),
            "未找到计划 {name}"
        );
    }
    let path = dir.join(plan_name(name));
    ensure!(
        path.symlink_metadata().is_ok_and(|meta| meta.is_file()),
        "未找到计划 {name}"
    );
    Ok(BufReader::new(File::open(path)?))
}

pub fn revalidate(
    scope: &Scope<'_>,
    name: &str,
    book: &ContactBook,
    resource: Option<&ResourceIndex>,
    details: bool,
) -> Result<(Info, Selection)> {
    let mut lines = open_plan(scope, name)?.lines();
    let header: Header<Selector> = serde_json::from_str(&lines.next().context("计划为空")??)?;
    ensure!(header.version == VERSION, "不支持此版本的计划");
    let account = account_dir(scope)?;
    ensure!(
        header.info.name == name && header.wxid == scope.wxid && header.account_dir == account,
        "计划名称或账号与当前请求不匹配"
    );
    let mut entries = BTreeMap::new();
    let mut bytes = 0u64;
    for line in lines {
        let (rel, entry): (String, Entry) = serde_json::from_str(&line?)?;
        ensure!(
            clean::in_cleanable_scope(&rel)
                && !rel.contains(['\\', ':', '\0'])
                && rel.split('/').all(|p| !matches!(p, "" | "." | "..")),
            "计划包含范围外的路径"
        );
        bytes = bytes.checked_add(entry.size).context("计划大小溢出")?;
        ensure!(entries.insert(rel, entry).is_none(), "计划包含重复的文件");
    }
    ensure!(
        entries.len() as u64 == header.info.total_files && bytes == header.info.total_bytes,
        "计划的文件数或大小与保存时不匹配"
    );
    let mut selector = header.selector;
    selector.details = details;
    let mut selection = clean::select_paths(
        &account,
        book,
        &selector,
        paths::now() as i64,
        resource,
        entries.keys().map(String::as_str),
    )?;
    selection.retain_approved(book, details, |item| {
        entries
            .get(&item.rel)
            .is_some_and(|entry| entry.matches(item))
    });
    Ok((header.info, selection))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::storage::Group;
    use std::fs;

    #[test]
    fn saved_plan_only_keeps_unchanged_approved_items() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let source = temp.path().join("xwechat_files");
        let account = source.join("account");
        let data = temp.path().join("state");
        let scope = Scope {
            source: &source,
            account_dir: &account,
            data: &data,
            wxid: "account",
        };
        fs::create_dir_all(account.join("cache"))?;
        for item in ["keep", "change", "missing"] {
            fs::write(account.join("cache").join(item), "saved")?;
        }
        let book = ContactBook::default();
        let selector = Selector {
            groups: vec![Group::Cache],
            allow_recent: true,
            ..Default::default()
        };
        let selection = clean::select(&account, &book, &selector, paths::now() as i64, None)?;
        let plan = save(&scope, "approved", &selector, &selection)?;
        assert_eq!(plan.total_files, 3);
        assert!(save(&scope, "approved", &selector, &selection).is_err());
        assert!(save(&scope, "../outside", &selector, &selection).is_err());

        fs::write(account.join("cache/change"), "changed")?;
        fs::remove_file(account.join("cache/missing"))?;
        fs::write(account.join("cache/new"), "new")?;
        let (info, approved) = revalidate(&scope, "approved", &book, None, true)?;
        assert_eq!(info.total_files, 3);
        assert_eq!(approved.total_files, 1);
        assert_eq!(approved.items[0].rel, "cache/keep");
        assert!(approved
            .skipped
            .iter()
            .any(|skip| skip.rel == "cache/change"));
        assert!(approved
            .skipped
            .iter()
            .any(|skip| skip.rel == "cache/missing"));

        let other_source = temp.path().join("other");
        let other_account = other_source.join("account");
        fs::create_dir_all(&other_account)?;
        let other = Scope {
            source: &other_source,
            account_dir: &other_account,
            ..scope
        };
        assert!(revalidate(&other, "approved", &book, None, true).is_err());
        Ok(())
    }
}
