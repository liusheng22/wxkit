use super::{
    article_archive::{ArchiveImage, Record, Store},
    article_fetch::raster_extension,
    article_page,
    article_workflow::Limits,
};
use anyhow::{ensure, Context, Result};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::Read,
    path::{Component, Path, PathBuf},
};

pub fn import(store: &Store, html: &Path, source: &str, limits: Limits) -> Result<Record> {
    let bytes = read_regular_file(html, limits.html_bytes).context("无法读取保存的文章 HTML")?;
    let text = String::from_utf8(bytes).context("文章 HTML 必须为 UTF-8")?;
    let name = html
        .file_stem()
        .and_then(|name| name.to_str())
        .context("无法识别与 HTML 同名的图片目录")?;
    let folder = format!("{name}_files");
    let directory = html.with_file_name(&folder);
    let missing = store
        .archived(source)?
        .map(|record| record.coverage.missing_images.into_iter().collect());
    let mut files = SavedImages {
        folder,
        directory,
        images: BTreeMap::new(),
        attempted: BTreeSet::new(),
        bytes: 0,
        limits,
        missing,
    };
    let page =
        article_page::parse_saved(&text, source, &mut |src, remote| files.resolve(src, remote))?;
    let images: Vec<_> = files.images.into_values().collect();
    store.store(source, &page, &images, true)
}

struct SavedImages {
    folder: String,
    directory: PathBuf,
    images: BTreeMap<String, ArchiveImage>,
    attempted: BTreeSet<(String, String)>,
    bytes: usize,
    limits: Limits,
    missing: Option<BTreeSet<String>>,
}

impl SavedImages {
    fn resolve(&mut self, src: &str, remote: Option<&str>) -> Option<String> {
        let path = src.split(['?', '#']).next()?;
        let path = path.strip_prefix("./").unwrap_or(path);
        let (directory, file) = path.split_once('/')?;
        if decode_component(directory)? != self.folder {
            return None;
        }
        let name = decode_component(file)?;
        let key = remote.map_or_else(|| format!("本地图片/{name}"), str::to_owned);
        if self
            .missing
            .as_ref()
            .is_some_and(|missing| !missing.contains(&key))
            || self.images.contains_key(&key)
            || self.attempted.len() >= self.limits.image_count
            || self.bytes >= self.limits.total_image_bytes
            || !self.attempted.insert((key.clone(), name.clone()))
        {
            return Some(key);
        }
        // Chrome 的「网页，完整」把资源放在 HTML 旁边的独立目录里。
        // 仅接受该目录的直接子文件。
        if fs::symlink_metadata(&self.directory).is_ok_and(|metadata| metadata.is_dir()) {
            let limit = self
                .limits
                .image_bytes
                .min(self.limits.total_image_bytes - self.bytes);
            if let Ok(bytes) = read_regular_file(&self.directory.join(name), limit) {
                if let Some(extension) = raster_extension(&bytes) {
                    self.bytes += bytes.len();
                    self.images.insert(
                        key.clone(),
                        ArchiveImage {
                            url: key.clone(),
                            extension,
                            bytes,
                        },
                    );
                }
            }
        }
        Some(key)
    }
}

fn read_regular_file(path: &Path, limit: usize) -> Result<Vec<u8>> {
    let metadata = path.symlink_metadata()?;
    ensure!(metadata.is_file(), "路径必须指向普通文件");
    ensure!(metadata.len() <= limit as u64, "文件超过允许大小");
    let input = File::open(path)?;
    let mut bytes = Vec::new();
    input.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= limit, "文件超过允许大小");
    Ok(bytes)
}

fn decode_component(value: &str) -> Option<String> {
    let mut raw = value.as_bytes();
    let mut bytes = Vec::with_capacity(raw.len());
    while let Some((&byte, rest)) = raw.split_first() {
        if byte == b'%' {
            let mut decoded = [0];
            hex::decode_to_slice(rest.get(..2)?, &mut decoded).ok()?;
            bytes.push(decoded[0]);
            raw = &rest[2..];
        } else {
            bytes.push(byte);
            raw = rest;
        }
    }
    let value = String::from_utf8(bytes).ok()?;
    if value.contains(['/', '\\', ':']) || value.chars().any(char::is_control) {
        return None;
    }
    let mut parts = Path::new(&value).components();
    matches!(
        (parts.next(), parts.next()),
        (Some(Component::Normal(_)), None)
    )
    .then_some(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_imports_and_uses_retry_budget_to_fill_missing_images() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let store = Store::open(None, &temp.path().join("data"))?;
        let file = temp.path().join("article.html");
        fs::write(
            &file,
            r#"
            <h1 id="activity-name">测试文章</h1>
            <div id="js_content">
              <p>可以独立读取的文章正文</p>
              <img src="article_files/a.png">
              <img src="article_files/b.png">
            </div>
        "#,
        )?;
        let images = temp.path().join("article_files");
        fs::create_dir(&images)?;
        let png = b"\x89PNG\r\n\x1a\n";
        fs::write(images.join("a.png"), png)?;
        fs::write(images.join("b.png"), png)?;

        let source = "https://mp.weixin.qq.com/s/fixture";
        assert!(import(&store, &file, source, Limits::new(1, 1, 8, 8)?).is_err());
        let limits = Limits::new(1024, 1, 8, 8)?;
        let partial = import(&store, &file, source, limits)?;
        assert_eq!(partial.coverage.downloaded_images, 1);
        assert_eq!(partial.coverage.missing_images, ["本地图片/b.png"]);
        let complete = import(&store, &file, source, limits)?;
        assert_eq!(complete.id, partial.id);
        assert_eq!(complete.coverage.downloaded_images, 2);
        assert!(complete.coverage.missing_images.is_empty());
        Ok(())
    }
}
