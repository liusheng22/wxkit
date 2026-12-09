use super::article_workflow::Limits;
use anyhow::{bail, ensure, Context, Result};
use reqwest::header::{ACCEPT, CONTENT_TYPE, LOCATION, USER_AGENT};
use reqwest::{Client, StatusCode};
use serde::Serialize;
use std::collections::BTreeSet;
use std::time::Duration;
use tokio::time::{timeout, timeout_at, Instant};
use url::Url;

const MAX_REDIRECTS: usize = 4;
const PAGE_TIME: Duration = Duration::from_secs(25);
// Public article requests can receive a different response for unknown user agents.
const PAGE_USER_AGENT: &str = concat!(
    "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 ",
    "(KHTML, like Gecko) Chrome/142.0.0.0 Safari/537.36"
);
const IMAGE_TIME: Duration = Duration::from_secs(12);
const ALL_IMAGE_TIME: Duration = Duration::from_secs(60);

#[derive(Clone, Copy)]
enum Kind {
    Page,
    Image,
}

impl Kind {
    fn host_and_path_allowed(self, url: &Url) -> bool {
        match self {
            Self::Page => {
                url.host_str() == Some("mp.weixin.qq.com")
                    && (matches!(url.path(), "/s" | "/mp/appmsg/show")
                        || url.path().starts_with("/s/"))
            }
            Self::Image => matches!(url.host_str(), Some("mmbiz.qpic.cn" | "mmbiz.qlogo.cn")),
        }
    }

    fn accepts(self) -> &'static str {
        match self {
            Self::Page => "text/html, application/xhtml+xml",
            Self::Image => "image/jpeg, image/png, image/gif, image/webp",
        }
    }

    fn allows_content_type(self, mime: &str) -> bool {
        match self {
            Self::Page => matches!(mime, "text/html" | "application/xhtml+xml"),
            Self::Image => Raster::from_mime(mime).is_some(),
        }
    }
}

fn validate_url(mut url: Url, kind: Kind) -> Result<Url> {
    ensure!(
        url.scheme() == "https"
            && url.port().is_none()
            && url.username().is_empty()
            && url.password().is_none(),
        "只支持无凭据的 HTTPS 地址及默认端口"
    );
    ensure!(
        kind.host_and_path_allowed(&url),
        "地址不是受支持的微信公众号文章或图片地址"
    );
    url.set_fragment(None);
    Ok(url)
}

fn parse_download_url(raw: &str, kind: Kind) -> Result<Url> {
    ensure!(!raw.chars().any(char::is_control), "地址含无效字符");
    validate_url(Url::parse(raw).context("地址无效")?, kind)
}

pub(super) fn validate_page_url(raw: &str) -> Result<Url> {
    parse_download_url(raw, Kind::Page)
}

#[cfg_attr(test, derive(Clone))]
pub(crate) enum Reply {
    Redirect(String),
    Body { mime: String, bytes: Vec<u8> },
}

enum Transport {
    Https(Client),
    #[cfg(test)]
    Fixture(std::collections::BTreeMap<String, Reply>),
}

pub struct Fetcher {
    transport: Transport,
}

pub struct Image {
    pub source_url: String,
    pub extension: &'static str,
    pub bytes: Vec<u8>,
}

#[derive(Serialize)]
pub struct ImageFailure {
    pub source_url: String,
    pub error: String,
}

#[derive(Default)]
pub struct Images {
    pub items: Vec<Image>,
    pub failures: Vec<ImageFailure>,
}

impl Fetcher {
    pub fn new() -> Result<Self> {
        let client = Client::builder()
            .https_only(true)
            .redirect(reqwest::redirect::Policy::none())
            .referer(false)
            .no_proxy()
            .connect_timeout(Duration::from_secs(8))
            .timeout(PAGE_TIME)
            .user_agent(concat!("wxkit/", env!("CARGO_PKG_VERSION")))
            .build()?;
        Ok(Self {
            transport: Transport::Https(client),
        })
    }

    /// 测试替身按同一套地址、跳转、类型及大小规则处理固定的响应。
    #[cfg(test)]
    pub(crate) fn fixture(routes: std::collections::BTreeMap<String, Reply>) -> Self {
        Self {
            transport: Transport::Fixture(routes),
        }
    }

    pub async fn page(&self, source_url: &str, max_bytes: usize) -> Result<(String, String)> {
        let (url, _, bytes) = timeout(PAGE_TIME, self.download(source_url, Kind::Page, max_bytes))
            .await
            .context("下载公众号文章超时")??;
        let body = String::from_utf8(bytes).context("公众号文章不是有效的 UTF-8 文本")?;
        Ok((url.into(), body))
    }

    pub async fn images(&self, source_urls: &[String], limits: Limits) -> Images {
        let mut seen = BTreeSet::new();
        let mut result = Images::default();
        let mut total_bytes = 0;
        let batch_deadline = Instant::now() + ALL_IMAGE_TIME;
        for source_url in source_urls {
            if !seen.insert(source_url) {
                continue;
            }
            let remaining = limits.total_image_bytes - total_bytes;
            let downloaded = if seen.len() > limits.image_count {
                Err(anyhow::anyhow!("已达到单篇文章图片数量上限"))
            } else if remaining == 0 {
                Err(anyhow::anyhow!("已达到单篇文章图片下载容量上限"))
            } else if Instant::now() >= batch_deadline {
                Err(anyhow::anyhow!("已达到单篇文章图片下载时间上限"))
            } else {
                let deadline = (Instant::now() + IMAGE_TIME).min(batch_deadline);
                timeout_at(
                    deadline,
                    self.image(source_url, remaining.min(limits.image_bytes)),
                )
                .await
                .context("下载公众号图片超时")
                .and_then(|image| image)
            };
            match downloaded {
                Ok(image) => {
                    total_bytes += image.bytes.len();
                    result.items.push(image);
                }
                Err(error) => result.failures.push(ImageFailure {
                    source_url: source_url.clone(),
                    error: error.to_string(),
                }),
            }
        }
        result
    }

    async fn image(&self, source_url: &str, max_bytes: usize) -> Result<Image> {
        let (_, mime, bytes) = self.download(source_url, Kind::Image, max_bytes).await?;
        let format = Raster::from_mime(&mime).context("不支持该图片格式")?;
        ensure!(format.matches(&bytes), "图片文件内容与响应类型不符");
        Ok(Image {
            source_url: source_url.to_string(),
            extension: format.extension(),
            bytes,
        })
    }

    async fn download(
        &self,
        source_url: &str,
        kind: Kind,
        max_bytes: usize,
    ) -> Result<(Url, String, Vec<u8>)> {
        let mut url = parse_download_url(source_url, kind)?;
        for redirect_count in 0..=MAX_REDIRECTS {
            match self.request(&url, kind, max_bytes).await? {
                Reply::Redirect(location) => {
                    ensure!(redirect_count < MAX_REDIRECTS, "下载跳转次数超过上限");
                    ensure!(
                        !location.chars().any(char::is_control),
                        "跳转地址含无效字符"
                    );
                    let target = url.join(&location).context("下载跳转地址无效")?;
                    if matches!(kind, Kind::Page)
                        && target.host_str() == Some("mp.weixin.qq.com")
                        && target.path() == "/mp/wappoc_appmsgcaptcha"
                    {
                        bail!("微信公众平台要求访问验证，暂时无法下载正文");
                    }
                    url = validate_url(target, kind).context("下载跳转离开允许的地址")?;
                }
                Reply::Body { mime, bytes } => {
                    ensure!(kind.allows_content_type(&mime), "响应内容类型不受支持");
                    ensure!(bytes.len() <= max_bytes, "响应内容超出下载容量上限");
                    return Ok((url, mime, bytes));
                }
            }
        }
        bail!("下载跳转次数超过上限")
    }

    async fn request(&self, url: &Url, kind: Kind, max_bytes: usize) -> Result<Reply> {
        #[cfg(not(test))]
        let Transport::Https(client) = &self.transport;
        #[cfg(test)]
        let client = match &self.transport {
            Transport::Https(client) => client,
            Transport::Fixture(routes) => {
                return routes
                    .get(url.as_str())
                    .cloned()
                    .context("没有匹配的离线响应")
            }
        };
        let mut request = client.get(url.clone()).header(ACCEPT, kind.accepts());
        if matches!(kind, Kind::Page) {
            request = request.header(USER_AGENT, PAGE_USER_AGENT);
        }
        let mut response = request
            .send()
            .await
            .map_err(reqwest::Error::without_url)
            .context("无法连接公众号文章或图片服务器")?;
        let status = response.status();
        if matches!(
            status,
            StatusCode::MOVED_PERMANENTLY
                | StatusCode::FOUND
                | StatusCode::SEE_OTHER
                | StatusCode::TEMPORARY_REDIRECT
                | StatusCode::PERMANENT_REDIRECT
        ) {
            let location = response
                .headers()
                .get(LOCATION)
                .context("下载跳转缺少目标地址")?
                .to_str()
                .context("下载跳转地址无效")?;
            return Ok(Reply::Redirect(location.to_string()));
        }
        ensure!(status == StatusCode::OK, "下载服务返回 HTTP {status}");
        let mime = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|header| header.to_str().ok())
            .and_then(|header| header.split(';').next())
            .context("响应缺少有效的内容类型")?
            .trim()
            .to_ascii_lowercase();
        ensure!(kind.allows_content_type(&mime), "响应内容类型不受支持");
        ensure!(
            response
                .content_length()
                .is_none_or(|len| len <= max_bytes as u64),
            "响应内容超出下载容量上限"
        );
        let mut bytes = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(reqwest::Error::without_url)
            .context("读取下载响应失败")?
        {
            ensure!(
                chunk.len() <= max_bytes - bytes.len(),
                "响应内容超出下载容量上限"
            );
            bytes.extend_from_slice(&chunk);
        }
        Ok(Reply::Body { mime, bytes })
    }
}

enum Raster {
    Jpeg,
    Png,
    Gif,
    WebP,
}

pub(super) fn raster_extension(bytes: &[u8]) -> Option<&'static str> {
    [Raster::Jpeg, Raster::Png, Raster::Gif, Raster::WebP]
        .iter()
        .find(|kind| kind.matches(bytes))
        .map(Raster::extension)
}

impl Raster {
    fn from_mime(mime: &str) -> Option<Self> {
        match mime {
            "image/jpeg" => Some(Self::Jpeg),
            "image/png" => Some(Self::Png),
            "image/gif" => Some(Self::Gif),
            "image/webp" => Some(Self::WebP),
            _ => None,
        }
    }

    fn extension(&self) -> &'static str {
        match self {
            Self::Jpeg => "jpg",
            Self::Png => "png",
            Self::Gif => "gif",
            Self::WebP => "webp",
        }
    }

    fn matches(&self, bytes: &[u8]) -> bool {
        match self {
            Self::Jpeg => bytes.starts_with(b"\xff\xd8\xff"),
            Self::Png => bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
            Self::Gif => bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a"),
            Self::WebP => bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ARTICLE: &str = "https://mp.weixin.qq.com/s/start";
    const IMAGE: &str = "https://mmbiz.qpic.cn/mmbiz_png/test/0";

    fn body(mime: &str, bytes: &[u8]) -> Reply {
        Reply::Body {
            mime: mime.into(),
            bytes: bytes.to_vec(),
        }
    }

    #[tokio::test]
    async fn page_checks_initial_and_redirect_urls() -> Result<()> {
        let final_url = "https://mp.weixin.qq.com/s/final";
        let offsite = "https://mp.weixin.qq.com/s/offsite";
        let fixture = Fetcher::fixture(
            [
                (ARTICLE.into(), Reply::Redirect("/s/final#heading".into())),
                (final_url.into(), body("text/html", b"<p>hello</p>")),
                (
                    offsite.into(),
                    Reply::Redirect("https://mp.weixin.qq.com.example/s/next".into()),
                ),
            ]
            .into(),
        );
        assert_eq!(
            fixture.page(ARTICLE, Limits::default().html_bytes).await?,
            (final_url.into(), "<p>hello</p>".into())
        );
        assert!(fixture
            .page(offsite, Limits::default().html_bytes)
            .await
            .unwrap_err()
            .to_string()
            .contains("跳转离开"));
        for invalid in [
            "http://mp.weixin.qq.com/s/a",
            "https://person@mp.weixin.qq.com/s/a",
            "https://mp.weixin.qq.com:444/s/a",
            "https://mp.weixin.qq.com/wxopen",
        ] {
            let error = fixture
                .page(invalid, Limits::default().html_bytes)
                .await
                .unwrap_err();
            assert!(!error.to_string().contains("离线响应"));
        }
        Ok(())
    }

    #[tokio::test]
    async fn image_failures_allow_other_images_to_complete() {
        let bad_magic = "https://mmbiz.qpic.cn/mmbiz_png/bad/0";
        let svg = "https://mmbiz.qpic.cn/mmbiz_svg/blocked/0";
        let png = b"\x89PNG\r\n\x1a\n";
        let fixture = Fetcher::fixture(
            [
                (IMAGE.into(), body("image/png", png)),
                (bad_magic.into(), body("image/png", b"<svg></svg>")),
                (svg.into(), body("image/svg+xml", b"<svg></svg>")),
            ]
            .into(),
        );
        let report = fixture
            .images(
                &[bad_magic.into(), IMAGE.into(), svg.into(), IMAGE.into()],
                Limits::default(),
            )
            .await;
        assert_eq!(report.items.len(), 1);
        assert_eq!(report.items[0].source_url, IMAGE);
        assert_eq!(report.items[0].bytes, png);
        assert_eq!(report.items[0].extension, "png");
        assert_eq!(report.failures.len(), 2);
        assert_eq!(report.failures[0].source_url, bad_magic);
        assert_eq!(report.failures[1].source_url, svg);
    }

    #[tokio::test]
    async fn applies_configured_limits_to_html_and_unique_images() -> Result<()> {
        let second = "https://mmbiz.qpic.cn/mmbiz_png/second/0";
        let png = b"\x89PNG\r\n\x1a\n";
        let fixture = Fetcher::fixture(
            [
                (ARTICLE.into(), body("text/html", b"<p>hello</p>")),
                (IMAGE.into(), body("image/png", png)),
                (second.into(), body("image/png", png)),
            ]
            .into(),
        );
        let urls = vec![IMAGE.into(), IMAGE.into(), second.into()];
        assert!(fixture.page(ARTICLE, 1).await.is_err());

        let count_limited = fixture.images(&urls, Limits::new(1024, 1, 8, 16)?).await;
        assert_eq!(count_limited.items.len(), 1);
        assert!(count_limited.failures[0].error.contains("数量上限"));

        let item_limited = fixture.images(&urls, Limits::new(1024, 2, 7, 16)?).await;
        assert!(item_limited.items.is_empty());
        assert_eq!(item_limited.failures.len(), 2);

        let total_limited = fixture.images(&urls, Limits::new(1024, 2, 8, 8)?).await;
        assert_eq!(total_limited.items.len(), 1);
        assert!(total_limited.failures[0].error.contains("容量上限"));
        Ok(())
    }

    #[tokio::test]
    async fn redirect_loop_and_oversized_response_stop() {
        let fixture = Fetcher::fixture(
            [
                (ARTICLE.into(), Reply::Redirect(ARTICLE.into())),
                (IMAGE.into(), body("image/png", &[0; 17])),
            ]
            .into(),
        );
        assert!(fixture
            .page(ARTICLE, Limits::default().html_bytes)
            .await
            .unwrap_err()
            .to_string()
            .contains("跳转次数"));
        assert!(fixture
            .download(IMAGE, Kind::Image, 16)
            .await
            .unwrap_err()
            .to_string()
            .contains("下载容量"));
    }
}
