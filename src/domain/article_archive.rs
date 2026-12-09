//! 本地文章归档按官方链接去重，完整目录准备好后再更新当前版本。
use super::{
    article_fetch::validate_page_url,
    article_page::{plain_text, ArticlePage, BodyPart},
};
use crate::core::paths;
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
    fs::{self, File},
    io::{self, Write},
    path::{Path, PathBuf},
};
use url::Url;

const FORMATS: &[&str] = &["article.md", "article.html", "metadata.json"];
const RETRY_BODY: &str = "retry-body.json";
const VERSION: u32 = 1;

pub struct ArchiveImage {
    pub url: String,
    pub extension: &'static str,
    pub bytes: Vec<u8>,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Coverage {
    pub requested_images: usize,
    pub downloaded_images: usize,
    pub missing_images: Vec<String>,
    pub images_requested: bool,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Record {
    pub id: String,
    pub title: String,
    pub source_url: String,
    pub author: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publisher: Option<String>,
    pub published_at: Option<i64>,
    pub archived_at: u64,
    pub coverage: Coverage,
    #[serde(default, skip_serializing_if = "path_empty")]
    pub path: PathBuf,
}

fn path_empty(path: &Path) -> bool {
    path.as_os_str().is_empty()
}

#[derive(Deserialize, Serialize)]
struct Metadata {
    version: u32,
    #[serde(flatten)]
    record: Record,
    images: BTreeMap<String, String>,
}

#[derive(Default, Serialize)]
pub struct Usage {
    pub path: PathBuf,
    pub articles: u64,
    pub files: u64,
    pub bytes: u64,
    pub body_bytes: u64,
    pub media_bytes: u64,
    pub metadata_bytes: u64,
    pub other_bytes: u64,
}

pub struct Store {
    source: Option<PathBuf>,
    data: PathBuf,
    root: PathBuf,
}

impl Store {
    pub fn open(source: Option<&Path>, data: &Path) -> Result<Self> {
        let source = source.map(paths::resolve).transpose()?;
        if let Ok(metadata) = data.symlink_metadata() {
            ensure!(metadata.is_dir(), "归档存储路径无效");
        }
        let data = match &source {
            Some(source) => paths::outside_source(source, data)?,
            None => paths::resolve(data)?,
        };
        let root = data.join("articles");
        directory_exists(&root)?;
        Ok(Self { source, data, root })
    }

    fn records(&self) -> Result<Vec<Record>> {
        if !directory_exists(&self.root)? {
            return Ok(Vec::new());
        }
        let mut records = Vec::new();
        for entry in fs::read_dir(&self.root)? {
            let entry = entry?;
            let name = entry.file_name();
            if let Some(id) = name.to_str().filter(|id| valid_id(id)) {
                if let Some(stored) = self.read(id)? {
                    records.push(stored.record);
                }
            }
        }
        records.sort_by(|left, right| {
            right
                .archived_at
                .cmp(&left.archived_at)
                .then_with(|| left.id.cmp(&right.id))
        });
        Ok(records)
    }

    fn read(&self, id: &str) -> Result<Option<Metadata>> {
        ensure!(valid_id(id), "归档 ID 无效");
        let entry = self.root.join(id);
        if !directory_exists(&self.root)? || !directory_exists(&entry)? {
            return Ok(None);
        }
        let pointer = entry.join("current");
        if !file_exists(&pointer)? {
            return Ok(None);
        }
        let version = fs::read_to_string(pointer)?;
        ensure!(valid_revision(&version), "归档版本记录无效");
        let dir = entry.join(version);
        ensure!(directory_exists(&dir)?, "归档版本目录缺失");
        let mut meta: Metadata =
            serde_json::from_reader(File::open(require_file(&dir, "metadata.json")?)?)?;
        ensure!(
            meta.version == VERSION
                && meta.record.id == id
                && archive_id(&validate_page_url(&meta.record.source_url)?) == id,
            "归档元数据与 ID 不匹配"
        );
        meta.record.path = dir;
        Ok(Some(meta))
    }

    pub fn archived(&self, source_url: &str) -> Result<Option<Record>> {
        self.archived_for_fetch(source_url, false)
            .map(|(record, _)| record)
    }

    pub(super) fn archived_for_fetch(
        &self,
        source_url: &str,
        download_images: bool,
    ) -> Result<(Option<Record>, Option<ArticlePage>)> {
        let id = archive_id(&validate_page_url(source_url)?);
        if !directory_exists(&self.root)? {
            return Ok((None, None));
        }
        let _lock = paths::lock_file(&self.root, OsStr::new("operations.lock"))?;
        let Some(Metadata { record, .. }) = self.read(&id)? else {
            return Ok((None, None));
        };
        let path = record.path.join(RETRY_BODY);
        let page =
            if download_images && !record.coverage.missing_images.is_empty() && file_exists(&path)?
            {
                Some(ArticlePage {
                    title: record.title.clone(),
                    author: record.author.clone(),
                    publisher: record.publisher.clone(),
                    published_at: record.published_at,
                    body: serde_json::from_reader(io::BufReader::new(File::open(path)?))?,
                })
            } else {
                None
            };
        Ok((Some(record), page))
    }

    pub(super) fn store(
        &self,
        source_url: &str,
        page: &ArticlePage,
        images: &[ArchiveImage],
        images_requested: bool,
    ) -> Result<Record> {
        self.store_if_current(source_url, page, images, images_requested, None)
    }

    pub(super) fn store_if_current(
        &self,
        source_url: &str,
        page: &ArticlePage,
        images: &[ArchiveImage],
        images_requested: bool,
        expected_revision: Option<&Path>,
    ) -> Result<Record> {
        let source_url = validate_page_url(source_url)?;
        let id = archive_id(&source_url);
        if let Some(source) = &self.source {
            paths::private_subdir(source, &self.data, Path::new("articles"))?;
        } else {
            create_private_dir(&self.data)?;
            create_private_dir(&self.root)?;
        }
        let _lock = paths::lock_file(&self.root, OsStr::new("operations.lock"))?;
        let previous = self.read(&id)?;
        if let Some(expected_revision) = expected_revision {
            let current = previous.as_ref().context("补图期间原归档已移除")?;
            if current.record.path != expected_revision {
                return Ok(current.record.clone());
            }
        }
        let fresh: BTreeMap<_, _> = images
            .iter()
            .filter(|image| valid_extension(image.extension) && !image.bytes.is_empty())
            .map(|image| (image.url.as_str(), image))
            .collect();
        let requested: BTreeSet<_> = page.body.iter().filter_map(image_url).collect();
        let mut reusable = BTreeMap::new();
        if let Some(previous) = &previous {
            for (url, name) in &previous.images {
                if let Ok(path) = archived_image(&previous.record.path, name) {
                    if path.metadata()?.len() > 0 {
                        reusable.insert(url.as_str(), (path, name));
                    }
                }
            }
            let recovered = requested
                .iter()
                .any(|url| fresh.contains_key(url) && !reusable.contains_key(url));
            if !recovered || reusable.keys().any(|url| !requested.contains(url)) {
                return Ok(previous.record.clone());
            }
        }
        let entry = self.root.join(&id);
        create_private_dir(&entry)?;
        let revision = tempfile::Builder::new().prefix("rev-").tempdir_in(&entry)?;
        let mut stored_images = BTreeMap::new();
        let mut missing_images = Vec::new();
        for url in &requested {
            let filename = match (reusable.get(url), fresh.get(url)) {
                (Some((path, name)), _) => {
                    let images_dir = revision.path().join("images");
                    create_private_dir(&images_dir)?;
                    copy_synced(path, &images_dir.join(name))?;
                    (*name).clone()
                }
                (None, Some(image)) => {
                    let name = format!("{}.{}", digest(url), image.extension);
                    let images_dir = revision.path().join("images");
                    create_private_dir(&images_dir)?;
                    write_synced(&images_dir.join(&name), &image.bytes)?;
                    name
                }
                (None, None) => {
                    missing_images.push(url.to_string());
                    continue;
                }
            };
            stored_images.insert(url.to_string(), filename);
        }
        let mut record = Record {
            id,
            title: page.title.clone(),
            source_url: source_url.to_string(),
            author: page.author.clone(),
            publisher: page.publisher.clone(),
            published_at: page.published_at,
            archived_at: paths::now(),
            coverage: Coverage {
                requested_images: requested.len(),
                downloaded_images: stored_images.len(),
                missing_images,
                images_requested,
            },
            path: PathBuf::new(),
        };
        let rendered = render(page, source_url.as_str(), &stored_images);
        write_synced(
            &revision.path().join("article.html"),
            rendered.html.as_bytes(),
        )?;
        write_synced(
            &revision.path().join("article.md"),
            rendered.markdown.as_bytes(),
        )?;
        write_synced(
            &revision.path().join("search.txt"),
            rendered.text.as_bytes(),
        )?;
        if !record.coverage.missing_images.is_empty() {
            let mut body = io::BufWriter::new(File::create_new(revision.path().join(RETRY_BODY))?);
            serde_json::to_writer(&mut body, &page.body)?;
            body.flush()?;
            body.get_ref().sync_all()?;
        }
        write_synced(
            &revision.path().join("metadata.json"),
            &serde_json::to_vec_pretty(&Metadata {
                version: VERSION,
                record: record.clone(),
                images: stored_images,
            })?,
        )?;
        let revision = revision.keep();
        let name = revision
            .file_name()
            .and_then(OsStr::to_str)
            .context("归档版本名无效")?;
        if let Err(error) = paths::write_private(&entry.join("current"), name.as_bytes()) {
            let _ = fs::remove_dir_all(&revision);
            return Err(error);
        }
        if let Some(previous) = previous {
            // 当前指针已经持久化，旧目录只在新版本提交成功后回收。
            let _ = fs::remove_dir_all(previous.record.path);
        }
        record.path = revision;
        Ok(record)
    }

    pub fn search(&self, query: &str, limit: usize) -> Result<Vec<Record>> {
        if !directory_exists(&self.root)? || limit == 0 {
            return Ok(Vec::new());
        }
        let _lock = paths::lock_file(&self.root, OsStr::new("operations.lock"))?;
        let query = query.trim().to_lowercase();
        let mut matches = Vec::new();
        for record in self.records()? {
            let matched = query.is_empty()
                || record.title.to_lowercase().contains(&query)
                || record.source_url.to_lowercase().contains(&query)
                || record
                    .author
                    .as_ref()
                    .is_some_and(|author| author.to_lowercase().contains(&query))
                || fs::read_to_string(require_file(&record.path, "search.txt")?)?
                    .to_lowercase()
                    .contains(&query);
            if matched {
                matches.push(record);
                if matches.len() == limit {
                    break;
                }
            }
        }
        Ok(matches)
    }

    pub fn usage(&self) -> Result<Usage> {
        let mut usage = Usage {
            path: self.root.clone(),
            ..Usage::default()
        };
        if directory_exists(&self.root)? {
            let _lock = paths::lock_file(&self.root, OsStr::new("operations.lock"))?;
            usage.articles = self.records()?.len() as u64;
            tally(&self.root, &mut usage)?;
        }
        Ok(usage)
    }

    pub fn export_many(&self, ids: &[String], out: &Path) -> Result<Vec<Record>> {
        ensure!(!ids.is_empty(), "必须选择要导出的文章");
        ensure!(directory_exists(&self.root)?, "归档目录不存在");
        let _lock = paths::lock_file(&self.root, OsStr::new("operations.lock"))?;
        let mut seen = BTreeSet::new();
        let entries = ids
            .iter()
            .filter(|id| seen.insert(*id))
            .map(|id| self.read(id)?.with_context(|| format!("找不到归档 {id}")))
            .collect::<Result<Vec<_>>>()?;
        ensure!(
            !out.try_exists()? && out.symlink_metadata().is_err(),
            "导出目录已存在"
        );
        let out = paths::outside_source(&self.root, out)?;
        if let Some(source) = &self.source {
            paths::outside_source(source, &out)?;
        }
        let parent = out.parent().context("导出目录路径无效")?;
        fs::create_dir_all(parent)?;
        let staged = tempfile::tempdir_in(parent)?;
        let mut records = Vec::with_capacity(entries.len());
        for entry in entries {
            let stage_path = staged.path().join(&entry.record.id);
            let final_path = out.join(&entry.record.id);
            create_private_dir(&stage_path)?;
            for name in FORMATS {
                copy_synced(
                    &require_file(&entry.record.path, name)?,
                    &stage_path.join(name),
                )?;
            }
            if !entry.images.is_empty() {
                let images = stage_path.join("images");
                create_private_dir(&images)?;
                for name in entry.images.values() {
                    copy_synced(
                        &archived_image(&entry.record.path, name)?,
                        &images.join(name),
                    )?;
                }
            }
            records.push(Record {
                path: final_path,
                ..entry.record
            });
        }
        // 独占创建目标，避免覆盖同名目录。发布前所有文件已完成写入。
        create_new_dir(&out)?;
        let mut published = Vec::new();
        let result: Result<()> = (|| {
            for entry in fs::read_dir(staged.path())? {
                let entry = entry?;
                let target = out.join(entry.file_name());
                ensure!(target.symlink_metadata().is_err(), "导出文件已存在");
                fs::rename(entry.path(), &target)?;
                published.push(target);
            }
            Ok(())
        })();
        if let Err(error) = result {
            for path in published {
                if path.is_dir() {
                    let _ = fs::remove_dir_all(path);
                } else {
                    let _ = fs::remove_file(path);
                }
            }
            let _ = fs::remove_dir(&out);
            return Err(error);
        }
        Ok(records)
    }
}

fn archive_id(url: &Url) -> String {
    if url.path().strip_prefix("/s/").is_some_and(|slug| {
        !slug.is_empty()
            && slug
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
    }) {
        return digest(url.path());
    }
    let mut biz = Vec::new();
    let mut mid = Vec::new();
    let mut idx = Vec::new();
    for (key, value) in url.query_pairs() {
        match key.as_ref() {
            "__biz" => biz.push(value),
            "mid" => mid.push(value),
            "idx" => idx.push(value),
            _ => {}
        }
    }
    if let ([biz], [mid], [idx]) = (biz.as_slice(), mid.as_slice(), idx.as_slice()) {
        if let (Ok(mid), Ok(idx)) = (mid.parse::<u64>(), idx.parse::<u64>()) {
            if !biz.is_empty() {
                return digest(&format!("/s:{mid}:{idx}:{biz}"));
            }
        }
    }
    digest(url.as_str())
}

fn digest(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

fn valid_id(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
}

fn valid_extension(extension: &str) -> bool {
    matches!(extension, "jpg" | "jpeg" | "png" | "gif" | "webp" | "avif")
}

fn valid_revision(value: &str) -> bool {
    value.strip_prefix("rev-").is_some_and(|suffix| {
        (1..=32).contains(&suffix.len()) && suffix.bytes().all(|c| c.is_ascii_alphanumeric())
    })
}

fn directory_exists(path: &Path) -> Result<bool> {
    match path.symlink_metadata() {
        Ok(metadata) => {
            ensure!(metadata.is_dir(), "归档目录路径无效");
            Ok(true)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn file_exists(path: &Path) -> Result<bool> {
    match path.symlink_metadata() {
        Ok(metadata) => {
            ensure!(metadata.is_file(), "归档文件路径无效");
            Ok(true)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn require_file(parent: &Path, name: &str) -> Result<PathBuf> {
    let path = parent.join(name);
    ensure!(file_exists(&path)?, "归档内容缺少 {name}");
    Ok(path)
}

fn archived_image(dir: &Path, name: &str) -> Result<PathBuf> {
    ensure!(
        name.split_once('.')
            .is_some_and(|(id, extension)| valid_id(id) && valid_extension(extension)),
        "归档图片文件名无效"
    );
    let images = dir.join("images");
    ensure!(directory_exists(&images)?, "归档图片目录缺失");
    require_file(&images, name)
}

fn create_new_dir(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new().mode(0o700).create(path)
    }
    #[cfg(not(unix))]
    fs::create_dir(path)
}

fn create_private_dir(path: &Path) -> Result<()> {
    if !directory_exists(path)? {
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            fs::create_dir_all(parent)?;
        }
        match create_new_dir(path) {
            Ok(()) => {}
            Err(error)
                if error.kind() == io::ErrorKind::AlreadyExists && directory_exists(path)? => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

fn write_synced(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut file = File::create_new(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

fn copy_synced(from: &Path, to: &Path) -> Result<()> {
    let mut from = File::open(from)?;
    let mut to = File::create_new(to)?;
    io::copy(&mut from, &mut to)?;
    to.sync_all()?;
    Ok(())
}

fn tally(dir: &Path, usage: &mut Usage) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let metadata = entry.path().symlink_metadata()?;
        if metadata.is_dir() {
            tally(&entry.path(), usage)?;
        } else if metadata.is_file() {
            let size = metadata.len();
            usage.files = usage.files.saturating_add(1);
            usage.bytes = usage.bytes.saturating_add(size);
            let kind = match entry.file_name().to_str() {
                _ if dir.file_name() == Some(OsStr::new("images")) => &mut usage.media_bytes,
                Some("article.md" | "article.html") => &mut usage.body_bytes,
                Some("metadata.json" | "current" | "search.txt" | RETRY_BODY) => {
                    &mut usage.metadata_bytes
                }
                _ => &mut usage.other_bytes,
            };
            *kind = kind.saturating_add(size);
        }
    }
    Ok(())
}

fn image_url(part: &BodyPart) -> Option<&str> {
    match part {
        BodyPart::Image { url, .. } => Some(url),
        BodyPart::Html(_) => None,
    }
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

struct Rendered {
    html: String,
    markdown: String,
    text: String,
}

fn render(page: &ArticlePage, url: &str, images: &BTreeMap<String, String>) -> Rendered {
    let title = escape(&page.title);
    let url = escape(url);
    let author = page.author.as_deref().map(escape);
    let mut html = format!(
        "<!doctype html><html lang=\"zh\"><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
         <meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; img-src 'self' file:; style-src 'unsafe-inline'; base-uri 'none'; form-action 'none'\">\
         <meta name=\"referrer\" content=\"no-referrer\">\
         <title>{title}</title>\
         <style>body{{margin:2rem auto;padding:0 1rem;max-width:48rem;font:1.1rem/1.7 system-ui}}\
         img{{max-width:100%;height:auto}}pre,table{{max-width:100%;overflow:auto}}a{{overflow-wrap:anywhere}}</style>\
         <main><header><h1>{title}</h1><p><a href=\"{url}\">微信原文</a></p>",
    );
    let author_html = author.map_or_else(String::new, |author| format!("<p>{author}</p>"));
    html.push_str(&author_html);
    html.push_str("</header><article>");
    let mut text = String::new();
    let mut body = String::new();
    for part in &page.body {
        match part {
            BodyPart::Html(fragment) => body.push_str(fragment),
            BodyPart::Image { url, alt } => {
                let tag = match images.get(url) {
                    Some(name) => format!("<img src=\"images/{name}\" alt=\"{}\">", escape(alt)),
                    None => format!("<span>［图片未归档］{}</span>", escape(alt)),
                };
                body.push_str(&tag);
            }
        }
    }
    text.push_str(&plain_text(&body));
    html.push_str(&body);
    html.push_str("</article></main></html>");
    // 单行 HTML 块避免 Markdown 把正文或标题中的图片标记再次解析。
    let markdown = format!(
        "<article><h1>{title}</h1>{author_html}<p><a href=\"{url}\">微信原文</a></p>{body}</article>"
    ).replace('\r', "&#13;").replace('\n', "&#10;") + "\n";
    Rendered {
        html,
        markdown,
        text,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supplements_partial_archive_and_exports_without_clobber() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let source = temp.path().join("wechat");
        fs::create_dir(&source)?;
        let store = Store::open(Some(&source), &temp.path().join("state"))?;
        let url = "https://mp.weixin.qq.com/s/demo";
        let first_image = "https://mmbiz.qpic.cn/a";
        let second_image = "https://mmbiz.qpic.cn/b";
        let page = ArticlePage {
            title: "离线示例".to_string(),
            author: Some("作者".to_string()),
            publisher: Some("发布账号".to_string()),
            published_at: Some(123),
            body: vec![
                BodyPart::Html("<p>查询这里</p>".to_string()),
                BodyPart::Image {
                    url: first_image.to_string(),
                    alt: "一".to_string(),
                },
                BodyPart::Image {
                    url: second_image.to_string(),
                    alt: "二".to_string(),
                },
            ],
        };
        let image = |url: &str, bytes| ArchiveImage {
            url: url.to_string(),
            extension: "png",
            bytes,
        };
        let initial = store.store(url, &page, &[image(first_image, vec![1, 2, 3])], true)?;
        assert_eq!(initial.publisher.as_deref(), Some("发布账号"));
        let mut legacy = serde_json::to_value(&initial)?;
        legacy.as_object_mut().unwrap().remove("publisher");
        assert_eq!(serde_json::from_value::<Record>(legacy)?.publisher, None);
        assert_eq!(initial.coverage.missing_images, [second_image]);
        assert_eq!(
            store
                .archived("https://mp.weixin.qq.com/s/demo?from=chat#heading")?
                .unwrap()
                .id,
            initial.id,
        );
        let unchanged = store.store(url, &page, &[], true)?;
        assert_eq!(unchanged.path, initial.path);
        assert_eq!(store.archived_for_fetch(url, true)?.1.as_ref(), Some(&page));
        fs::remove_file(initial.path.join(RETRY_BODY))?;
        assert!(store.archived_for_fetch(url, true)?.1.is_none());
        assert_eq!(store.archived(url)?.unwrap().id, initial.id);
        let recovered = store.store(url, &page, &[image(second_image, vec![4, 5])], true)?;
        assert_eq!(recovered.id, initial.id);
        assert_eq!(recovered.coverage.downloaded_images, 2);
        assert!(recovered.coverage.missing_images.is_empty());
        assert!(!recovered.path.join(RETRY_BODY).exists());
        let third_image = "https://mmbiz.qpic.cn/c";
        let mut old_page = page;
        old_page.body.push(BodyPart::Image {
            url: third_image.to_owned(),
            alt: String::new(),
        });
        let unchanged = store.store_if_current(
            url,
            &old_page,
            &[image(third_image, vec![6])],
            true,
            Some(&initial.path),
        )?;
        assert_eq!(unchanged.path, recovered.path);
        assert_eq!(store.search("查询", 3)?.len(), 1);
        let usage = store.usage()?;
        assert_eq!(usage.articles, 1);
        assert_eq!(usage.media_bytes, 5);
        assert!(usage.body_bytes > 0);
        assert_eq!(
            usage.bytes,
            usage.body_bytes + usage.media_bytes + usage.metadata_bytes + usage.other_bytes
        );

        let out = temp.path().join("export");
        let exported = store.export_many(std::slice::from_ref(&recovered.id), &out)?;
        let html = fs::read_to_string(exported[0].path.join("article.html"))?;
        assert!(html.contains("img-src 'self' file:"));
        assert!(html.contains("src=\"images/"));
        assert!(!html.contains("src=\"https:"));
        assert!(exported[0].path.join("article.md").is_file());
        assert!(exported[0].path.join("metadata.json").is_file());
        assert_eq!(fs::read_dir(exported[0].path.join("images"))?.count(), 2);
        assert!(store
            .export_many(std::slice::from_ref(&recovered.id), &out)
            .is_err());
        assert!(store
            .export_many(&[recovered.id], &source.join("export"))
            .is_err());
        Ok(())
    }
}
