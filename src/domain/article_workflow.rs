use super::{
    article_archive::{ArchiveImage, Record, Store},
    article_fetch::{Fetcher, ImageFailure},
    article_page::{self, BodyPart},
};
use anyhow::{ensure, Context, Result};
use serde::Serialize;
use std::{
    collections::HashSet,
    fs::{self, File},
    io::Read,
    path::Path,
};

const MAX_URLS: usize = 100;
const MAX_LIST_BYTES: u64 = 256 * 1024;
const MIB: usize = 1024 * 1024;
pub(super) const MAX_HTML_BYTES: usize = 32 * MIB;

/// 每次处理单篇文章时的正文与新取得图片限额。
#[derive(Clone, Copy)]
pub struct Limits {
    pub(super) html_bytes: usize,
    pub(super) image_count: usize,
    pub(super) image_bytes: usize,
    pub(super) total_image_bytes: usize,
}

impl Limits {
    pub fn new(
        html_bytes: usize,
        image_count: usize,
        image_bytes: usize,
        total_image_bytes: usize,
    ) -> Result<Self> {
        for (name, value, max) in [
            ("HTML 字节数", html_bytes, MAX_HTML_BYTES),
            ("单篇图片数", image_count, 256),
            ("单图字节数", image_bytes, 20 * MIB),
            ("单篇图片总字节数", total_image_bytes, 96 * MIB),
        ] {
            ensure!(
                (1..=max).contains(&value),
                "{name}限额必须在 1 到 {max} 之间"
            );
        }
        Ok(Self {
            html_bytes,
            image_count,
            image_bytes,
            total_image_bytes,
        })
    }
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            html_bytes: 8 * MIB,
            image_count: 48,
            image_bytes: 5 * MIB,
            total_image_bytes: 24 * MIB,
        }
    }
}

/// 显式选择文章。文件只接受有限长度的 UTF-8 行列表。
pub fn inputs(urls: &[String], file: Option<&Path>) -> Result<Vec<String>> {
    let mut inputs = Vec::new();
    let mut seen = HashSet::new();
    let mut add = |url: &str| -> Result<()> {
        let url = url.trim();
        if !url.is_empty() && seen.insert(url.to_owned()) {
            ensure!(inputs.len() < MAX_URLS, "一次最多归档 {MAX_URLS} 篇文章");
            inputs.push(url.to_owned());
        }
        Ok(())
    };
    for url in urls {
        add(url)?;
    }
    if let Some(path) = file {
        ensure!(fs::metadata(path)?.is_file(), "URL 清单必须是普通文件");
        let file = File::open(path).context("无法打开文章 URL 清单")?;
        let meta = file.metadata()?;
        ensure!(
            meta.is_file() && meta.len() <= MAX_LIST_BYTES,
            "URL 清单超过允许大小或不是普通文件"
        );
        let mut text = String::new();
        file.take(MAX_LIST_BYTES + 1).read_to_string(&mut text)?;
        ensure!(text.len() as u64 <= MAX_LIST_BYTES, "URL 清单超过允许大小");
        for line in text.trim_start_matches('\u{feff}').lines() {
            if !line.trim_start().starts_with('#') {
                add(line)?;
            }
        }
    }
    ensure!(!inputs.is_empty(), "请指定要归档的文章 URL");
    Ok(inputs)
}

#[derive(Serialize)]
pub struct Item {
    input: String,
    status: &'static str,
    record: Option<Record>,
    image_failures: Vec<ImageFailure>,
    error: Option<String>,
}

#[derive(Serialize)]
pub struct Report {
    pub failed: usize,
    saved: usize,
    partial: usize,
    reused: usize,
    articles: Vec<Item>,
}

pub async fn fetch(
    store: &Store,
    urls: &[String],
    download_images: bool,
    limits: Limits,
) -> Result<Report> {
    let fetcher = Fetcher::new()?;
    Ok(fetch_with(store, &fetcher, urls, download_images, limits).await)
}

async fn fetch_with(
    store: &Store,
    fetcher: &Fetcher,
    urls: &[String],
    download_images: bool,
    limits: Limits,
) -> Report {
    let mut report = Report {
        failed: 0,
        saved: 0,
        partial: 0,
        reused: 0,
        articles: Vec::with_capacity(urls.len()),
    };
    for input in urls {
        let mut item = Item {
            input: input.clone(),
            status: "failed",
            record: None,
            image_failures: Vec::new(),
            error: None,
        };
        match fetch_one(store, fetcher, input, download_images, limits).await {
            Ok((record, reused, failures)) => {
                item.status = if reused {
                    report.reused += 1;
                    "reused"
                } else if download_images && !record.coverage.missing_images.is_empty() {
                    report.partial += 1;
                    "partial"
                } else {
                    report.saved += 1;
                    "saved"
                };
                item.image_failures = failures;
                item.record = Some(record);
            }
            Err(error) => {
                report.failed += 1;
                item.error = Some(format!("{error:#}"));
            }
        }
        report.articles.push(item);
    }
    report
}

async fn fetch_one(
    store: &Store,
    fetcher: &Fetcher,
    input: &str,
    download_images: bool,
    limits: Limits,
) -> Result<(Record, bool, Vec<ImageFailure>)> {
    let (previous, retry_page) = store.archived_for_fetch(input, download_images)?;
    if let Some(record) = &previous {
        if !download_images || record.coverage.missing_images.is_empty() {
            return Ok((record.clone(), true, Vec::new()));
        }
    }
    let page = match retry_page {
        Some(page) => page,
        None => {
            let (final_url, html) = fetcher.page(input, limits.html_bytes).await?;
            article_page::parse(&html, &final_url)?
        }
    };
    let (images, failures) = if download_images {
        let missing = previous.as_ref().map(|record| {
            record
                .coverage
                .missing_images
                .iter()
                .collect::<HashSet<_>>()
        });
        let urls: Vec<_> = page
            .body
            .iter()
            .filter_map(|part| match part {
                BodyPart::Image { url, .. }
                    if missing.as_ref().is_none_or(|urls| urls.contains(url)) =>
                {
                    Some(url.clone())
                }
                _ => None,
            })
            .collect();
        let images = fetcher.images(&urls, limits).await;
        (
            images
                .items
                .into_iter()
                .map(|image| ArchiveImage {
                    url: image.source_url,
                    extension: image.extension,
                    bytes: image.bytes,
                })
                .collect(),
            images.failures,
        )
    } else {
        (Vec::new(), Vec::new())
    };
    let record = store.store_if_current(
        input,
        &page,
        &images,
        download_images,
        previous.as_ref().map(|record| record.path.as_path()),
    )?;
    Ok((record, false, failures))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::article_fetch::Reply;
    use std::collections::BTreeMap;

    const ARTICLE: &str = "https://mp.weixin.qq.com/s/fixture";
    const BLOCKED: &str = "https://mp.weixin.qq.com/s/blocked";
    const FIRST: &str = "https://mmbiz.qpic.cn/mmbiz_jpg/one/640";
    const SECOND: &str = "https://mmbiz.qpic.cn/mmbiz_jpg/two/640";

    fn html(content: &str) -> Reply {
        Reply::Body {
            mime: "text/html".into(),
            bytes: content.as_bytes().to_vec(),
        }
    }

    fn image() -> Reply {
        Reply::Body {
            mime: "image/jpeg".into(),
            bytes: vec![0xff, 0xd8, 0xff, 0xd9],
        }
    }

    #[tokio::test]
    async fn archives_and_retries_a_partial_batch_then_exports_offline() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(None, &dir.path().join("data"))?;
        let article = format!(
            "<h1 id='activity-name'>公众号文章</h1><div id='js_content'>\
            <p>正文关键字</p><img data-src='{FIRST}'><img data-src='{SECOND}'>\
            <script>alert(0)</script></div>"
        );
        let fetcher = Fetcher::fixture(BTreeMap::from([
            (ARTICLE.into(), html(&article)),
            (
                BLOCKED.into(),
                html("<title>访问受限</title><div>请登录</div>"),
            ),
            (FIRST.into(), image()),
        ]));
        let result = fetch_with(
            &store,
            &fetcher,
            &[ARTICLE.into(), BLOCKED.into()],
            true,
            Limits::default(),
        )
        .await;
        assert_eq!((result.partial, result.failed), (1, 1));
        assert_eq!(result.articles[0].image_failures.len(), 1);
        let initial = result.articles[0].record.as_ref().unwrap();
        assert_eq!(initial.coverage.missing_images, [SECOND]);
        assert_eq!(store.search("正文关键字", 1)?[0].id, initial.id);

        let retry = Fetcher::fixture(BTreeMap::from([(SECOND.into(), image())]));
        let result = fetch_with(&store, &retry, &[ARTICLE.into()], true, Limits::default()).await;
        assert_eq!((result.saved, result.partial, result.failed), (1, 0, 0));
        let record = result.articles[0].record.as_ref().unwrap();
        assert_eq!(record.id, initial.id);
        assert_eq!(record.coverage.downloaded_images, 2);

        let offline = Fetcher::fixture(BTreeMap::new());
        assert_eq!(
            fetch_with(&store, &offline, &[ARTICLE.into()], true, Limits::default())
                .await
                .reused,
            1
        );
        let export = dir.path().join("export");
        store.export_many(std::slice::from_ref(&record.id), &export)?;
        let moved = dir.path().join("moved");
        fs::rename(export, &moved)?;
        let exported = moved.join(&record.id);
        let html = fs::read_to_string(exported.join("article.html"))?;
        assert!(html.contains("正文关键字"));
        assert!(!html.contains("<script") && !html.contains("mmbiz.qpic.cn"));
        let images: Vec<_> = html.match_indices("src=\"images/").collect();
        assert_eq!(images.len(), 2);
        for (position, _) in images {
            let path = html[position + 5..].split('"').next().unwrap();
            assert!(exported.join(path).is_file());
        }
        assert!(exported.join("article.md").is_file());
        assert!(exported.join("metadata.json").is_file());
        Ok(())
    }
}
