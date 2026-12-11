use crate::{
    config::{Config, album_id},
    error::{ApiError, Result},
};
use aes::cipher::{BlockDecryptMut, KeyInit, block_padding::Pkcs7};
use base64::Engine;
use futures_util::StreamExt;
use reqwest::{Client, Method};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{Arc, RwLock},
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::sync::{OnceCell, Semaphore};

const DATA_SECRET: &str = "185Hcomic3PAPP7R";
const API_DEFAULTS: [&str; 4] = [
    "www.cdnhjk.net",
    "www.cdngwc.cc",
    "www.cdngwc.net",
    "www.cdngwc.club",
];
const IMAGE_DEFAULTS: [&str; 6] = [
    "cdn-msp.jmapiproxy1.cc",
    "cdn-msp.jmapiproxy2.cc",
    "cdn-msp2.jmapiproxy2.cc",
    "cdn-msp3.jmapiproxy2.cc",
    "cdn-msp.jmapinodeudzn.net",
    "cdn-msp3.jmapinodeudzn.net",
];
const DISCOVERY: [&str; 3] = [
    "https://rup4a04-c01.tos-ap-southeast-1.bytepluses.com/newsvr-2025.txt",
    "https://rup4a04-c02.tos-cn-hongkong.bytepluses.com/newsvr-2025.txt",
    "https://rup4a04-c03.tos-cn-beijing.bytepluses.com.cn/newsvr-2025.txt",
];
pub fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}
pub fn text(value: &Value) -> String {
    value
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| value.to_string())
}
fn base(value: &str) -> String {
    if value.starts_with("http://") || value.starts_with("https://") {
        value.trim_end_matches('/').into()
    } else {
        format!("https://{}", value.trim_end_matches('/'))
    }
}
pub fn decrypt(data: &str, ts: &str, secret: &str) -> anyhow::Result<Vec<u8>> {
    let mut bytes = base64::engine::general_purpose::STANDARD.decode(data.trim())?;
    let key = format!("{:x}", md5::compute(format!("{ts}{secret}")));
    let plain = ecb::Decryptor::<aes::Aes256>::new_from_slice(key.as_bytes())
        .map_err(|_| anyhow::anyhow!("invalid AES key"))?
        .decrypt_padded_mut::<Pkcs7>(&mut bytes)
        .map_err(|_| anyhow::anyhow!("invalid API payload padding"))?;
    Ok(plain.to_vec())
}
pub struct Upstream {
    http: Client,
    jar: Arc<reqwest::cookie::Jar>,
    cfg: Config,
    domains: RwLock<Vec<String>>,
    preferred: RwLock<HashMap<String, String>>,
    images: Vec<String>,
    explicit_domain: bool,
    ready: OnceCell<()>,
    version: RwLock<String>,
    pub slots: Semaphore,
}
impl Upstream {
    pub fn new(cfg: &Config) -> anyhow::Result<Self> {
        let jar = Arc::new(reqwest::cookie::Jar::default());
        let mut builder=Client::builder().cookie_provider(jar.clone()).timeout(cfg.client_timeout)
            .connect_timeout(cfg.client_timeout).pool_max_idle_per_host(8)
            .user_agent("Mozilla/5.0 (Linux; Android 9; V1938CT Build/PQ3A.190705.11211812; wv) AppleWebKit/537.36 (KHTML, like Gecko) Version/4.0 Chrome/91.0.4472.114 Safari/537.36");
        if let Some(proxy) = cfg
            .option_value
            .pointer("/client/postman/meta_data/proxies")
        {
            let value = proxy
                .as_str()
                .or_else(|| proxy.get("https").and_then(Value::as_str))
                .or_else(|| proxy.get("http").and_then(Value::as_str));
            if let Some(value) = value.filter(|v| !v.is_empty()) {
                builder = builder.proxy(reqwest::Proxy::all(value)?);
            }
        }
        let domains = std::env::var("JM_API_BASE_URL")
            .ok()
            .map(|s| vec![s])
            .or_else(|| {
                let v = cfg.option_value.pointer("/client/domain")?;
                let v = v.get("api").unwrap_or(v);
                if let Some(s) = v.as_str() {
                    Some(s.lines().map(str::to_string).collect())
                } else {
                    v.as_array().map(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_string)
                            .collect()
                    })
                }
            })
            .filter(|v: &Vec<String>| !v.is_empty());
        let explicit_domain = domains.is_some();
        let domains = domains
            .unwrap_or_else(|| API_DEFAULTS.iter().map(|s| s.to_string()).collect())
            .iter()
            .map(|s| base(s))
            .collect();
        let images = std::env::var("JM_IMAGE_BASE_URL")
            .ok()
            .map(|s| vec![base(&s)])
            .unwrap_or_else(|| IMAGE_DEFAULTS.iter().map(|s| base(s)).collect());
        Ok(Self {
            http: builder.build()?,
            jar,
            cfg: cfg.clone(),
            domains: RwLock::new(domains),
            preferred: RwLock::new(HashMap::new()),
            images,
            explicit_domain,
            ready: OnceCell::new(),
            version: RwLock::new("2.1.2".into()),
            slots: Semaphore::new(4),
        })
    }
    async fn initialize(&self) -> Result<()> {
        self.ready
            .get_or_try_init(|| async {
                if !self.explicit_domain {
                    for url in DISCOVERY {
                        let result = async {
                            let text = self
                                .http
                                .get(url)
                                .send()
                                .await?
                                .error_for_status()?
                                .text()
                                .await?;
                            let plain = decrypt(
                                text.trim_start_matches(|c: char| !c.is_ascii()),
                                "",
                                "diosfjckwpqpdfjkvnqQjsik",
                            )?;
                            let value: Value = serde_json::from_slice(&plain)?;
                            let servers = value["Server"]
                                .as_array()
                                .ok_or_else(|| anyhow::anyhow!("no servers"))?;
                            let domains: Vec<_> =
                                servers.iter().filter_map(Value::as_str).map(base).collect();
                            anyhow::ensure!(!domains.is_empty(), "empty server list");
                            Ok::<_, anyhow::Error>(domains)
                        }
                        .await;
                        if let Ok(domains) = result {
                            *self.domains.write().unwrap() = domains;
                            break;
                        }
                    }
                }
                let settings = self.request("/setting", vec![], None).await?;
                if let Some(version) = settings.get("jm3_version").and_then(Value::as_str) {
                    *self.version.write().unwrap() = version.into();
                }
                if let Some(cookies) = self
                    .cfg
                    .option_value
                    .pointer("/client/postman/meta_data/cookies")
                    .and_then(Value::as_object)
                {
                    for (name, value) in cookies {
                        self.set_cookie(&format!("{name}={}", text(value)));
                    }
                }
                if let Some(plugins) = self
                    .cfg
                    .option_value
                    .pointer("/plugins/after_init")
                    .and_then(Value::as_array)
                {
                    for plugin in plugins {
                        if plugin["plugin"] == "login" {
                            let username = plugin
                                .pointer("/kwargs/username")
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            let password = plugin
                                .pointer("/kwargs/password")
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            if !username.is_empty() {
                                let login = self
                                    .request(
                                        "/login",
                                        vec![],
                                        Some(vec![
                                            ("username".into(), username.into()),
                                            ("password".into(), password.into()),
                                        ]),
                                    )
                                    .await?;
                                if let Some(s) = login["s"].as_str() {
                                    self.set_cookie(&format!("AVS={s}"));
                                }
                            }
                        }
                    }
                }
                Ok::<_, ApiError>(())
            })
            .await?;
        Ok(())
    }
    fn set_cookie(&self, cookie: &str) {
        for domain in self.domains.read().unwrap().iter() {
            if let Ok(url) = url::Url::parse(domain) {
                self.jar.add_cookie_str(cookie, &url);
            }
        }
    }
    fn domains_for(&self, path: &str) -> Vec<String> {
        let mut domains = if path == "image" {
            self.images.clone()
        } else {
            self.domains.read().unwrap().clone()
        };
        if let Some(preferred) = self.preferred.read().unwrap().get(path) {
            if let Some(index) = domains.iter().position(|domain| domain == preferred) {
                let domain = domains.remove(index);
                domains.insert(0, domain);
            }
        }
        domains
    }
    async fn request_bytes<T>(
        &self,
        path: &str,
        query: &[(String, String)],
        form: Option<&[(String, String)]>,
        validate: impl Fn(&[u8], &str) -> anyhow::Result<T>,
    ) -> Result<T> {
        let started = std::time::Instant::now();
        let domains = self.domains_for(path);
        let mut last_error = String::from("没有可用的上游域名");
        for domain in domains {
            for attempt in 0..=self.cfg.retries {
                let ts = (now() as u64).to_string();
                let secret = if path == "/chapter_view_template" {
                    "18comicAPPContent"
                } else {
                    DATA_SECRET
                };
                let version = self.version.read().unwrap().clone();
                let mut request = self
                    .http
                    .request(
                        if form.is_some() {
                            Method::POST
                        } else {
                            Method::GET
                        },
                        format!("{domain}{path}"),
                    )
                    .query(query)
                    .header(
                        "token",
                        format!("{:x}", md5::compute(format!("{ts}{secret}"))),
                    )
                    .header("tokenparam", format!("{ts},{version}"));
                if let Some(form) = form {
                    request = request.form(form);
                }
                let result = async {
                    let response = request.send().await?.error_for_status()?;
                    if matches!(path, "/setting" | "/login") {
                        for cookie in response.cookies() {
                            self.set_cookie(&format!(
                                "{}={}; Path=/",
                                cookie.name(),
                                cookie.value()
                            ));
                        }
                    }
                    if response
                        .content_length()
                        .is_some_and(|n| n > 16 * 1024 * 1024)
                    {
                        anyhow::bail!("metadata too large");
                    }
                    let mut stream = response.bytes_stream();
                    let mut bytes = Vec::new();
                    while let Some(chunk) = stream.next().await {
                        let chunk = chunk?;
                        anyhow::ensure!(
                            bytes.len() + chunk.len() <= 16 * 1024 * 1024,
                            "metadata too large"
                        );
                        bytes.extend_from_slice(&chunk);
                    }
                    Ok::<_, anyhow::Error>(bytes)
                }
                .await;
                match result {
                    Ok(bytes) => match validate(&bytes, &ts) {
                        Ok(value) => {
                            crate::logging::debug(
                                "UPSTREAM",
                                "上游请求完成",
                                json!({"path":path,"domain":domain,"duration_ms":(started.elapsed().as_secs_f64()*100000.0).round()/100.0}),
                            );
                            self.preferred
                                .write()
                                .unwrap()
                                .insert(path.into(), domain.clone());
                            return Ok(value);
                        }
                        Err(error) => {
                            last_error = error.to_string();
                            tracing::warn!(%domain, %path, reason=%last_error, "上游内容无效，切换域名");
                            // An HTTP 200 with missing content is often a bad mirror, not a transient transport error.
                            break;
                        }
                    },
                    Err(error) => {
                        last_error = error.to_string();
                        tracing::debug!(%domain, %path, attempt, "上游连接失败，准备重试");
                    }
                }
                if attempt < self.cfg.retries {
                    tokio::time::sleep(std::time::Duration::from_millis(
                        100 * (attempt + 1) as u64,
                    ))
                    .await;
                }
            }
        }
        tracing::warn!(%path, reason=%last_error, "所有上游域名均失败");
        Err(ApiError::upstream(format!("JM 上游请求失败: {path}")))
    }
    async fn request(
        &self,
        path: &str,
        query: Vec<(String, String)>,
        form: Option<Vec<(String, String)>>,
    ) -> Result<Value> {
        self.request_bytes(path, &query, form.as_deref(), |bytes, ts| {
            let value = parse_json(bytes)?;
            anyhow::ensure!(value["code"].as_i64() == Some(200), "上游业务状态异常");
            let data = if let Some(encoded) = value["data"].as_str() {
                parse_json(&decrypt(encoded, ts, DATA_SECRET)?)?
            } else {
                value["data"].clone()
            };
            validate_payload(path, &query, &data)?;
            Ok(data)
        })
        .await
    }
    pub async fn api(&self, path: &str, query: Vec<(String, String)>) -> Result<Value> {
        let _slot = self.slots.acquire().await.unwrap();
        self.initialize().await?;
        self.request(path, query, None).await
    }
    pub async fn album(&self, id: &str) -> Result<Value> {
        let value = self.api("/album", vec![("id".into(), id.into())]).await?;
        if !value["name"].is_string() {
            return Err(ApiError::upstream("JM 上游未找到相册"));
        }
        Ok(value)
    }
    pub async fn scramble(&self, id: &str) -> Result<u64> {
        let _slot = self.slots.acquire().await.unwrap();
        self.initialize().await?;
        let query = vec![
            ("id".into(), id.into()),
            ("mode".into(), "vertical".into()),
            ("page".into(), "0".into()),
            ("app_img_shunt".into(), "1".into()),
            ("express".into(), "off".into()),
            ("v".into(), (now() as u64).to_string()),
        ];
        self.request_bytes("/chapter_view_template", &query, None, |bytes, _| {
            let html = String::from_utf8_lossy(bytes);
            html.split("scramble_id")
                .skip(1)
                .find_map(|part| {
                    part.split('=')
                        .nth(1)?
                        .trim_start()
                        .chars()
                        .take_while(char::is_ascii_digit)
                        .collect::<String>()
                        .parse()
                        .ok()
                })
                .ok_or_else(|| anyhow::anyhow!("章节模板缺少 scramble_id"))
        })
        .await
    }
    pub async fn image(&self, chapter: &str, name: &str) -> Result<Vec<u8>> {
        let referer = self
            .domains_for("/chapter")
            .first()
            .cloned()
            .unwrap_or_default();
        for domain in self.domains_for("image") {
            for _ in 0..=self.cfg.retries {
                let result = async {
                    let mut url = url::Url::parse(&format!("{domain}/media/photos/"))?;
                    url.path_segments_mut()
                        .map_err(|_| anyhow::anyhow!("invalid image base"))?
                        .pop_if_empty()
                        .push(chapter)
                        .push(name);
                    let response = self
                        .http
                        .get(url)
                        .header("Referer", &referer)
                        .header("X-Requested-With", "com.JMComic3.app")
                        .header(
                            "Accept",
                            "image/avif,image/webp,image/apng,image/svg+xml,image/*,*/*;q=0.8",
                        )
                        .header("Accept-Language", "zh-CN,zh;q=0.9,en-US;q=0.8,en;q=0.7")
                        .send()
                        .await?
                        .error_for_status()?;
                    let max = 64 * 1024 * 1024;
                    anyhow::ensure!(
                        response.content_length().unwrap_or(0) <= max,
                        "image too large"
                    );
                    let mut stream = response.bytes_stream();
                    let mut bytes = Vec::new();
                    while let Some(chunk) = stream.next().await {
                        let chunk = chunk?;
                        anyhow::ensure!(
                            bytes.len() + chunk.len() <= max as usize,
                            "image too large"
                        );
                        bytes.extend_from_slice(&chunk);
                    }
                    anyhow::ensure!(!bytes.is_empty(), "empty image");
                    image::guess_format(&bytes)
                        .map_err(|_| anyhow::anyhow!("上游返回的内容不是图片"))?;
                    Ok::<_, anyhow::Error>(bytes)
                }
                .await;
                if let Ok(bytes) = result {
                    self.preferred
                        .write()
                        .unwrap()
                        .insert("image".into(), domain.clone());
                    return Ok(bytes);
                }
            }
        }
        Err(ApiError::upstream("JM 上游图片下载失败"))
    }
}
fn parse_json(bytes: &[u8]) -> anyhow::Result<Value> {
    let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
    serde_json::from_slice(bytes).map_err(|_| anyhow::anyhow!("上游返回无效 JSON"))
}
fn validate_payload(path: &str, query: &[(String, String)], value: &Value) -> anyhow::Result<()> {
    anyhow::ensure!(value.is_object(), "上游数据不是对象");
    if matches!(path, "/album" | "/chapter") {
        anyhow::ensure!(
            value["name"]
                .as_str()
                .is_some_and(|name| !name.trim().is_empty()),
            "相册或章节缺少名称"
        );
        if let Some((_, id)) = query.iter().find(|(key, _)| key == "id") {
            anyhow::ensure!(text(&value["id"]) == *id, "上游返回了不同的相册或章节");
        }
    }
    if path == "/chapter" {
        anyhow::ensure!(
            value["images"]
                .as_array()
                .is_some_and(|images| !images.is_empty()
                    && images
                        .iter()
                        .all(|name| name.as_str().is_some_and(|name| !name.is_empty()))),
            "章节图片列表为空或格式无效"
        );
    }
    if path == "/login" {
        anyhow::ensure!(
            value["s"]
                .as_str()
                .is_some_and(|session| !session.is_empty()),
            "登录响应缺少有效会话"
        );
    }
    Ok(())
}
pub fn segmentation(scramble: u64, chapter: &str, name: &str) -> u32 {
    let id = chapter.parse::<u64>().unwrap_or_default();
    if id < scramble {
        0
    } else if id < 268850 {
        10
    } else {
        let stem = name.rsplit_once('.').map_or(name, |(a, _)| a);
        let hash = format!("{:x}", md5::compute(format!("{chapter}{stem}")));
        let modulo = if id < 421926 { 10 } else { 8 };
        ((hash.as_bytes()[31] as u32) % modulo) * 2 + 2
    }
}
pub fn chapters(album: &Value, id: &str) -> Result<Vec<String>> {
    let mut series = album["series"].as_array().cloned().unwrap_or_default();
    series.sort_by_key(|v| text(&v["sort"]).parse::<u64>().unwrap_or(1));
    series.dedup_by_key(|v| text(&v["sort"]));
    if series.is_empty() {
        Ok(vec![id.into()])
    } else {
        series.iter().map(|v| album_id(&text(&v["id"]))).collect()
    }
}
pub fn page(value: Value, page: u64) -> Value {
    let results = value["content"]
        .as_array()
        .map(|a| {
            a.iter()
                .map(|v| json!({"id":text(&v["id"]),"title":v["name"]}))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let total = text(&value["total"])
        .parse::<u64>()
        .unwrap_or(results.len() as u64);
    json!({"results":results,"current_page":page,"has_next_page":page<total.div_ceil(80)})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_validation_accepts_empty_search_but_rejects_empty_or_wrong_chapters() {
        assert!(validate_payload("/search", &[], &json!({"total":0,"content":[]})).is_ok());
        let query = vec![("id".into(), "123".into())];
        assert!(
            validate_payload(
                "/chapter",
                &query,
                &json!({"id":123,"name":"chapter","images":[]})
            )
            .is_err()
        );
        assert!(
            validate_payload(
                "/chapter",
                &query,
                &json!({"id":124,"name":"chapter","images":["1.jpg"]})
            )
            .is_err()
        );
        assert!(
            validate_payload(
                "/chapter",
                &query,
                &json!({"id":123,"name":"chapter","images":["1.jpg"]})
            )
            .is_ok()
        );
    }
}
