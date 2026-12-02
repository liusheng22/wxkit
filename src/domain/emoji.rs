use super::has_table;
use crate::core::paths::outside_source;
use anyhow::{bail, ensure, Context, Result};
use reqwest::{header::CONTENT_TYPE, Client};
use rusqlite::Connection;
use serde::Serialize;
use std::{collections::HashSet, fs, io::Write, path::Path, time::Duration};
use tokio::task::JoinSet;
use url::Url;

pub const DB: &str = "emoticon/emoticon.db";
const EXTENSIONS: [&str; 4] = ["gif", "jpg", "png", "webp"];

fn candidates(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | '\\'))
        .filter_map(|s| {
            let start = s
                .find("http://")
                .into_iter()
                .chain(s.find("https://"))
                .min()?;
            let candidate = s[start..].trim_end_matches(')');
            Url::parse(candidate).ok()?.host_str()?;
            Some(candidate)
        })
}

pub fn file_urls(path: &Path) -> Result<Vec<String>> {
    let input = fs::read_to_string(path)?;
    let mut seen = HashSet::new();
    let urls: Vec<_> = candidates(&input)
        .filter(|u| seen.insert(*u))
        .map(str::to_owned)
        .collect();
    ensure!(!urls.is_empty(), "文件中没有 HTTP 表情地址");
    Ok(urls)
}

fn score_emoticon_url(url: &str) -> i32 {
    let u = url.to_ascii_lowercase();
    let mut score = 0;
    for (pattern, points) in [
        ("/stodownload", 1000),
        ("filekey=", 100),
        ("m=", 50),
        ("mmbiz.qpic.cn", -300),
        ("/mmemoticon/", -100),
    ] {
        if u.contains(pattern) {
            score += points;
        }
    }
    if u.starts_with("https://") {
        score += 20;
    }
    if u.contains("wxapp.tc.qq.com") {
        score += 500;
    } else if u.contains("vweixinf.tc.qq.com") {
        score += 400;
    }
    score
}

pub fn urls(db: &Connection) -> Result<Vec<String>> {
    for table in [
        "kFavEmoticonOrderTable",
        "kCustomEmoticonOrderTable",
        "kNonStoreEmoticonTable",
    ] {
        let from = if table == "kNonStoreEmoticonTable" {
            "kNonStoreEmoticonTable n ORDER BY n.rowid".to_owned()
        } else {
            if !has_table(db, table)? {
                continue;
            }
            format!(
                "{table} o JOIN kNonStoreEmoticonTable n ON o.md5=n.md5 ORDER BY o.rowid, n.rowid"
            )
        };
        let mut stmt = db.prepare(&format!("SELECT n.md5, n.cdn_url, n.tp_url, n.thumb_url, n.extern_url, n.encrypt_url FROM {from}"))?;
        let mut rows = stmt.query([])?;
        let mut urls = Vec::new();
        let mut seen = HashSet::new();
        while let Some(row) = rows.next()? {
            let Some(md5) = row.get::<_, Option<String>>(0)? else {
                continue;
            };
            if md5.trim().is_empty() || seen.contains(&md5) {
                continue;
            }
            let mut best = None;
            for i in 1..=5 {
                if let Some(value) = row.get::<_, Option<String>>(i)? {
                    for candidate in candidates(&value) {
                        let url = candidate
                            .strip_prefix("http://")
                            .map_or_else(|| candidate.to_owned(), |s| format!("https://{s}"));
                        let rank = (score_emoticon_url(&url), url.len());
                        if best.as_ref().is_none_or(|(previous, _)| rank > *previous) {
                            best = Some((rank, url));
                        }
                    }
                }
            }
            if let Some((_, url)) = best {
                seen.insert(md5);
                urls.push(url);
            }
        }
        if !urls.is_empty() {
            return Ok(urls);
        }
    }
    Ok(Vec::new())
}

fn download_candidates(input: &str) -> Result<Vec<Url>> {
    let original = Url::parse(input)?;
    let mut urls = Vec::new();
    let mut push = |mut u: Url| {
        if !urls.contains(&u) {
            urls.push(u.clone());
        }
        if u.host_str() == Some("vweixinf.tc.qq.com")
            && u.set_host(Some("wxapp.tc.qq.com")).is_ok()
            && !urls.contains(&u)
        {
            urls.push(u);
        }
    };
    push(original.clone());
    if let Some((prefix, tail)) = original.path().rsplit_once("/stodownload") {
        if (tail.is_empty() || tail.starts_with('.')) && original.query().is_some() {
            for ext in EXTENSIONS {
                let mut u = original.clone();
                u.set_path(&format!("{prefix}/stodownload.{ext}"));
                push(u);
            }
        }
    }
    Ok(urls)
}

fn extension(bytes: &[u8], mime: &str, url: &Url) -> Option<&'static str> {
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Some("gif");
    }
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some("png");
    }
    if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        return Some("webp");
    }
    if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        return Some("jpg");
    }
    let mime = mime.split(';').next()?.trim().to_ascii_lowercase();
    match mime.as_str() {
        "image/jpeg" | "image/jpg" => Some("jpg"),
        "image/png" => Some("png"),
        "image/gif" => Some("gif"),
        "image/webp" => Some("webp"),
        "text/html" => None,
        _ => {
            let suffix = url.path().rsplit_once('.')?.1;
            if suffix.eq_ignore_ascii_case("jpeg") {
                Some("jpg")
            } else {
                EXTENSIONS
                    .into_iter()
                    .find(|ext| suffix.eq_ignore_ascii_case(ext))
            }
        }
    }
}

async fn download(client: &Client, url: Url, dir: &Path, root: &Path, stem: &str) -> Result<()> {
    let mut response = client.get(url).send().await?.error_for_status()?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    let mut header = Vec::with_capacity(12);
    while let Some(chunk) = response.chunk().await? {
        header.extend(chunk.iter().take(12 - header.len()));
        file.write_all(&chunk)?;
    }
    ensure!(!header.is_empty(), "表情文件为空");
    let mime = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let ext = extension(&header, mime, response.url()).context("无法识别图片格式")?;
    file.persist(outside_source(root, &dir.join(format!("{stem}.{ext}")))?)?;
    Ok(())
}

fn existing(root: &Path, dir: &Path, stem: &str) -> Result<bool> {
    for ext in EXTENSIONS {
        if outside_source(root, &dir.join(format!("{stem}.{ext}")))?.is_file() {
            return Ok(true);
        }
    }
    Ok(false)
}

async fn download_one(
    client: &Client,
    source: &str,
    root: &Path,
    dir: &Path,
    stem: &str,
) -> Result<()> {
    fs::create_dir_all(dir)?;
    let mut last_error = None;
    for url in download_candidates(source)? {
        match download(client, url, dir, root, stem).await {
            Ok(()) => return Ok(()),
            Err(e) => last_error = Some(e),
        }
    }
    bail!("表情下载失败：{}", last_error.context("没有下载地址")?)
}

fn http_client(timeout: u64) -> Result<Client> {
    let builder = Client::builder()
        .timeout(Duration::from_secs(timeout))
        .user_agent(concat!("wxkit/", env!("CARGO_PKG_VERSION")));
    // 无桌面会话的 macOS CLI 也可下载，代理从标准环境变量读取。
    #[cfg(target_os = "macos")]
    let builder = {
        let mut builder = builder.no_proxy();
        for (scheme, env) in [
            ("https", "https_proxy"),
            ("http", "http_proxy"),
            ("all", "all_proxy"),
        ] {
            if let Some(value) = [env.to_owned(), env.to_uppercase()]
                .iter()
                .filter_map(|key| std::env::var(key).ok())
                .find(|v| !v.is_empty())
            {
                let proxy = match scheme {
                    "https" => reqwest::Proxy::https(value),
                    "http" => reqwest::Proxy::http(value),
                    _ => reqwest::Proxy::all(value),
                }
                .map_err(|_| anyhow::anyhow!("代理地址无效：{env}"))?;
                builder = builder.proxy(proxy.no_proxy(reqwest::NoProxy::from_env()));
            }
        }
        builder
    };
    Ok(builder.build()?)
}

#[derive(Default, Serialize)]
pub struct Counts {
    pub downloaded: usize,
    pub skipped: usize,
    pub failed: usize,
}

pub async fn export(
    root: &Path,
    out: &Path,
    urls: Vec<String>,
    group_size: usize,
    skip_existing: bool,
    concurrency: usize,
    timeout: u64,
) -> Result<Counts> {
    ensure!(concurrency > 0 && timeout > 0, "并发数与超时必须大于零");
    let out = outside_source(root, out)?;
    fs::create_dir_all(&out)?;
    let mut client = None;
    let mut jobs = urls.into_iter().enumerate();
    let mut active = JoinSet::new();
    let mut counts = Counts::default();
    loop {
        while active.len() < concurrency {
            let Some((index, url)) = jobs.next() else {
                break;
            };
            let dir = if let Some(group) = index.checked_div(group_size) {
                let first = group * group_size + 1;
                out.join(format!(
                    "{}_{}_组",
                    first,
                    first.saturating_add(group_size - 1)
                ))
            } else {
                out.clone()
            };
            let dir = outside_source(root, &dir)?;
            let stem = format!("{:06}", index + 1);
            if skip_existing && existing(root, &dir, &stem)? {
                counts.skipped += 1;
                continue;
            }
            let client = match &client {
                Some(c) => Client::clone(c),
                None => client.insert(http_client(timeout)?).clone(),
            };
            let root = root.to_owned();
            active.spawn(
                async move { (index, download_one(&client, &url, &root, &dir, &stem).await) },
            );
        }
        let Some(result) = active.join_next().await else {
            break;
        };
        match result? {
            (_, Ok(())) => counts.downloaded += 1,
            (index, Err(e)) => {
                eprintln!("第 {} 个表情失败：{e}", index + 1);
                counts.failed += 1;
            }
        }
    }
    Ok(counts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_format_precedence_and_cdn_fallback() -> Result<()> {
        let url = Url::parse("https://vweixinf.tc.qq.com/stodownload.JPG?m=a")?;
        assert_eq!(extension(b"GIF89a", "image/png", &url), Some("gif"));
        assert_eq!(extension(b"RIFF1234WEBP", "image/gif", &url), Some("webp"));
        assert_eq!(
            extension(b"", "image/png; charset=binary", &url),
            Some("png")
        );
        assert_eq!(
            extension(b"", "application/octet-stream", &url),
            Some("jpg")
        );
        assert_eq!(extension(b"<html>", "text/html", &url), None);
        let urls = download_candidates(url.as_str())?;
        assert_eq!(urls[0], url);
        assert_eq!(urls[1].host_str(), Some("wxapp.tc.qq.com"));
        assert!(urls
            .iter()
            .any(|u| u.path() == "/stodownload.gif" && u.query() == Some("m=a")));
        Ok(())
    }
}
