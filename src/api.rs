use anyhow::{anyhow, Result};
use async_trait::async_trait;
use reqwest::Client;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::Value;
use std::time::Duration;
use tokio::time::sleep;

pub const DEFAULT_WIKI_BASE_URL: &str = "https://developer.gp.qq.com";
pub const DEFAULT_API_BASE_URL: &str = "https://developer.gp.qq.com";

#[derive(Clone)]
pub struct HttpJsonClient {
    pub client: Client,
    pub base_url: String,
    pub retries: usize,
    pub retry_delay: Duration,
}
impl HttpJsonClient {
    pub fn new(base_url: impl Into<String>) -> Self {
        Self {
            client: Client::new(),
            base_url: base_url.into().trim_end_matches('/').to_owned(),
            retries: 2,
            retry_delay: Duration::from_millis(300),
        }
    }
    pub fn with_client(base_url: impl Into<String>, client: Client) -> Self {
        Self {
            client,
            base_url: base_url.into().trim_end_matches('/').to_owned(),
            retries: 2,
            retry_delay: Duration::from_millis(300),
        }
    }
    async fn post_json<T: DeserializeOwned>(&self, url: &str, body: &Value) -> Result<T> {
        let mut last = None;
        for attempt in 0..=self.retries {
            match self.client.post(url).json(body).send().await {
                Ok(resp) if resp.status().is_success() => match resp.json::<T>().await {
                    Ok(value) => return Ok(value),
                    Err(error) => last = Some(anyhow!(error)),
                },
                Ok(resp) => {
                    last = Some(anyhow!("request failed, status {}: {}", resp.status(), url))
                }
                Err(error) => last = Some(anyhow!(error)),
            }
            if attempt < self.retries {
                sleep(self.retry_delay.mul_f64((attempt + 1) as f64)).await;
            }
        }
        Err(last.unwrap_or_else(|| anyhow!("request failed: {url}")))
    }
}

#[async_trait]
pub trait WikiClient: Send + Sync {
    async fn fetch_category_tree(&self) -> Result<CategoryTree>;
    async fn fetch_article(&self, id: &str) -> Result<Article>;
    async fn download_image(&self, url: &str) -> Result<ImageDownload>;
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CategoryTree {
    pub tree: Value,
    pub version: i64,
    #[serde(rename = "updateTime")]
    pub update_time: i64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Article {
    pub id: String,
    pub title: String,
    pub body: String,
    #[serde(rename = "updateTime")]
    pub update_time: i64,
    #[serde(rename = "addTime", default)]
    pub add_time: i64,
}
#[derive(Debug, Clone)]
pub struct ImageDownload {
    pub bytes: Vec<u8>,
    pub content_type: String,
}

#[derive(Clone)]
pub struct WikiHttpClient {
    pub inner: HttpJsonClient,
}
impl WikiHttpClient {
    pub fn new(base_url: impl Into<String>) -> Self {
        Self {
            inner: HttpJsonClient::new(base_url),
        }
    }
}
#[derive(Debug, Deserialize)]
struct DocsTreeEnvelope {
    #[serde(default)]
    code: i64,
    #[serde(default)]
    msg: Option<String>,
    data: DocsTreeData,
}
#[derive(Debug, Deserialize, Default)]
struct DocsTreeData {
    #[serde(default)]
    items: Vec<Value>,
}
#[derive(Debug, Deserialize)]
struct DocsDocumentEnvelope {
    #[serde(default)]
    code: i64,
    #[serde(default)]
    msg: Option<String>,
    data: Option<DocsDocumentData>,
}
#[derive(Debug, Deserialize, Default)]
struct DocsDocumentData {
    #[serde(default)]
    title: String,
    #[serde(default)]
    path_hash: String,
    #[serde(default)]
    markdown: String,
}
#[derive(Debug)]
pub struct MissingDocument;

impl std::fmt::Display for MissingDocument {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("official document is listed but unavailable")
    }
}

impl std::error::Error for MissingDocument {}

pub fn is_missing_document(error: &anyhow::Error) -> bool {
    error.downcast_ref::<MissingDocument>().is_some()
}
#[async_trait]
impl WikiClient for WikiHttpClient {
    async fn fetch_category_tree(&self) -> Result<CategoryTree> {
        let url = format!("{}/user/docssvr/GetTree", self.inner.base_url);
        let p: DocsTreeEnvelope = self
            .inner
            .post_json(&url, &serde_json::json!({"category": "wiki"}))
            .await?;
        ensure_docs_success(p.code, p.msg, &url)?;
        Ok(CategoryTree {
            tree: Value::Array(p.data.items),
            version: 0,
            update_time: 0,
        })
    }
    async fn fetch_article(&self, id: &str) -> Result<Article> {
        let url = format!("{}/user/docssvr/GetDocument", self.inner.base_url);
        let p: DocsDocumentEnvelope = self
            .inner
            .post_json(
                &url,
                &serde_json::json!({"category": "wiki", "path_hash": id}),
            )
            .await?;
        if p.code == 170004 {
            return Err(MissingDocument.into());
        }
        ensure_docs_success(p.code, p.msg, &url)?;
        let data = p
            .data
            .ok_or_else(|| anyhow!("docs API response missing data: {url}"))?;
        let article_id = if data.path_hash.is_empty() {
            id
        } else {
            &data.path_hash
        };
        Ok(Article {
            id: article_id.to_owned(),
            title: data.title,
            body: data.markdown,
            update_time: 0,
            add_time: 0,
        })
    }
    async fn download_image(&self, url: &str) -> Result<ImageDownload> {
        let mut last = None;
        for attempt in 0..=self.inner.retries {
            match self.inner.client.get(url).send().await {
                Ok(resp) if resp.status().is_success() => {
                    let ct = resp
                        .headers()
                        .get(reqwest::header::CONTENT_TYPE)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("application/octet-stream")
                        .to_owned();
                    match resp.bytes().await {
                        Ok(b) => {
                            return Ok(ImageDownload {
                                bytes: b.to_vec(),
                                content_type: ct,
                            })
                        }
                        Err(e) => last = Some(anyhow!(e)),
                    }
                }
                Ok(resp) => last = Some(anyhow!("图片请求失败，状态码 {}：{}", resp.status(), url)),
                Err(e) => last = Some(anyhow!(e)),
            }
            if attempt < self.inner.retries {
                sleep(self.inner.retry_delay.mul_f64((attempt + 1) as f64)).await;
            }
        }
        Err(last.unwrap_or_else(|| anyhow!("image request failed: {url}")))
    }
}

fn ensure_docs_success(code: i64, message: Option<String>, url: &str) -> Result<()> {
    if code != 0 {
        return Err(anyhow!(
            message.unwrap_or_else(|| format!("docs API error: {url}"))
        ));
    }
    Ok(())
}

#[async_trait]
pub trait ApiClient: Send + Sync {
    async fn fetch_catalog(&self) -> Result<Value>;
    async fn fetch_detail(&self, path_hash: &str) -> Result<Value>;
}
#[derive(Clone)]
pub struct ApiHttpClient {
    pub inner: HttpJsonClient,
}
impl ApiHttpClient {
    pub fn new(base_url: impl Into<String>) -> Self {
        Self {
            inner: HttpJsonClient::new(base_url),
        }
    }
}
#[async_trait]
impl ApiClient for ApiHttpClient {
    async fn fetch_catalog(&self) -> Result<Value> {
        let url = format!("{}/user/docssvr/GetTree", self.inner.base_url);
        let p: DocsTreeEnvelope = self
            .inner
            .post_json(&url, &serde_json::json!({"category": "api"}))
            .await?;
        ensure_docs_success(p.code, p.msg, &url)?;
        Ok(Value::Array(p.data.items))
    }
    async fn fetch_detail(&self, path_hash: &str) -> Result<Value> {
        let url = format!("{}/user/docssvr/GetDocument", self.inner.base_url);
        let p: DocsDocumentEnvelope = self
            .inner
            .post_json(
                &url,
                &serde_json::json!({"category": "api", "path_hash": path_hash}),
            )
            .await?;
        ensure_docs_success(p.code, p.msg, &url)?;
        let data = p
            .data
            .ok_or_else(|| anyhow!("docs API response missing data: {url}"))?;
        Ok(
            serde_json::json!({"title": data.title, "path_hash": data.path_hash, "markdown": data.markdown}),
        )
    }
}
