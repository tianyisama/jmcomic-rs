use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::{
    env,
    path::{Path, PathBuf},
    time::Duration,
};

#[derive(Clone)]
pub struct Config {
    pub root: PathBuf,
    pub option: PathBuf,
    pub pdf: PathBuf,
    pub source: PathBuf,
    pub cover: PathBuf,
    pub index: PathBuf,
    pub host: String,
    pub port: u16,
    pub connection_limit: usize,
    pub generation: usize,
    pub capacity: usize,
    pub image_threads: usize,
    pub decode_threads: usize,
    pub response_slots: usize,
    pub timeout: Duration,
    pub client_timeout: Duration,
    pub retries: usize,
    pub metadata_ttl: Duration,
    pub metadata_wait: Duration,
    pub metadata_entries: usize,
    pub random_max: usize,
    pub random_reuse: f64,
    pub keep_albums: usize,
    pub keep_pdfs: usize,
    pub cleanup: u64,
    pub flush: u64,
    pub temp_age: u64,
    pub option_value: Value,
}
pub fn number(name: &str, default: usize, min: usize, max: usize) -> usize {
    env::var(name)
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(default)
        .clamp(min, max)
}
pub fn absolute(root: &Path, value: impl AsRef<Path>) -> PathBuf {
    let p = value.as_ref();
    let p = if p.is_absolute() {
        p.to_path_buf()
    } else {
        root.join(p)
    };
    // Normalize without requiring a not-yet-created output directory to exist.
    let mut out = PathBuf::new();
    for part in p.components() {
        if part == std::path::Component::ParentDir {
            out.pop();
        } else if part != std::path::Component::CurDir {
            out.push(part);
        }
    }
    out
}
pub fn native_path(path: &Path) -> Result<PathBuf> {
    let parent = path.parent().context("missing parent directory")?;
    Ok(std::fs::canonicalize(parent)?.join(path.file_name().context("missing filename")?))
}
impl Config {
    pub fn load(root: PathBuf) -> Result<Self> {
        let root = std::path::absolute(root)?;
        let path = |name: &str, default: &str| {
            absolute(&root, env::var(name).unwrap_or_else(|_| default.into()))
        };
        let option = path("JM_OPTION_FILE", "option.yml");
        let option_value: Value =
            serde_yaml::from_str(&std::fs::read_to_string(&option).context("read option.yml")?)?;
        if !option_value.is_object() {
            bail!("option.yml 顶层必须是对象");
        }
        if option_value
            .pointer("/client/impl")
            .and_then(Value::as_str)
            .is_some_and(|v| v != "api")
        {
            bail!("Rust 第一阶段使用 api 客户端，请将 client.impl 设为 api");
        }
        if let Some(plugins) = option_value.get("plugins").and_then(Value::as_object) {
            for (hook, value) in plugins {
                if let Some(entries) = value.as_array() {
                    for plugin in entries {
                        if hook != "after_init" || plugin["plugin"] != "login" {
                            bail!("Rust 第一阶段仅迁移当前使用的 after_init/login 插件");
                        }
                    }
                }
            }
        }
        let source = env::var("JM_SOURCE_DIR")
            .map(|v| absolute(&root, v))
            .unwrap_or_else(|_| {
                absolute(
                    option.parent().unwrap(),
                    option_value
                        .pointer("/dir_rule/base_dir")
                        .and_then(Value::as_str)
                        .unwrap_or("webp"),
                )
            });
        let generation = number("JM_GENERATION_WORKERS", 1, 1, 4);
        Ok(Self {
            option,
            source,
            pdf: path("JM_PDF_DIR", "pdf"),
            cover: path("JM_COVER_FILE", "cover_up/cover_up.png"),
            index: path("JM_CACHE_INDEX", ".jmapi-rust-cache.json"),
            root,
            host: env::var("JM_HOST").unwrap_or_else(|_| "0.0.0.0".into()),
            port: number("JM_PORT", 8699, 1, 65535) as u16,
            connection_limit: number("JM_CONNECTION_LIMIT", 64, 8, 512),
            generation,
            capacity: number("JM_GENERATION_QUEUE_SIZE", 4, 1, 32).max(generation),
            image_threads: option_limit(
                &option_value,
                "/download/threading/image",
                number("JM_IMAGE_THREADS", 4, 1, 8),
                1,
            ),
            decode_threads: number("JM_DECODE_THREADS", 2, 1, 4),
            response_slots: number("JM_PDF_REQUEST_SLOTS", 3, 1, 30),
            timeout: Duration::from_secs(number("JM_TASK_TIMEOUT", 3600, 1, 21600) as u64),
            client_timeout: Duration::from_secs(number("JM_CLIENT_TIMEOUT", 30, 1, 180) as u64),
            retries: option_limit(
                &option_value,
                "/client/retry_times",
                number("JM_CLIENT_RETRIES", 2, 0, 5),
                0,
            ),
            metadata_ttl: Duration::from_secs(
                number("JM_METADATA_CACHE_SECONDS", 60, 1, 3600) as u64
            ),
            metadata_wait: Duration::from_secs(
                number("JM_METADATA_WAIT_SECONDS", 120, 1, 600) as u64
            ),
            metadata_entries: number("JM_METADATA_CACHE_ENTRIES", 256, 16, 4096),
            random_max: number("JM_RANDOMIZE_MAX", 10000, 1, 100000),
            random_reuse: number("JM_RANDOMIZE_REUSE_SECONDS", 300, 1, 86400) as f64,
            keep_albums: number("JM_CACHE_KEEP_ALBUMS", 20, 1, 1000),
            keep_pdfs: number("JM_CACHE_KEEP_PDFS", 40, 1, 5000),
            cleanup: number("JM_CACHE_CLEANUP_INTERVAL", 600, 1, 86400) as u64,
            flush: number("JM_CACHE_INDEX_FLUSH_INTERVAL", 5, 1, 60) as u64,
            temp_age: number("JM_TEMP_MAX_AGE", 86400, 300, 604800) as u64,
            option_value,
        })
    }
}
fn option_limit(value: &Value, path: &str, limit: usize, min: usize) -> usize {
    value
        .pointer(path)
        .and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        })
        .map(|n| (n as usize).clamp(min, limit))
        .unwrap_or(limit)
}
pub fn album_id(value: &str) -> crate::error::Result<String> {
    let v = value.trim();
    let digits = if v.get(..2).is_some_and(|s| s.eq_ignore_ascii_case("jm")) {
        &v[2..]
    } else {
        v
    };
    if digits.len() > 20 {
        return Err(crate::error::ApiError::bad("相册 ID 过长"));
    }
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(crate::error::ApiError::bad(
            "相册 ID 必须是数字，或 JM 加数字",
        ));
    }
    let normal = digits.trim_start_matches('0');
    if normal.is_empty() {
        return Err(crate::error::ApiError::bad("相册 ID 必须大于 0"));
    }
    Ok(normal.into())
}
pub fn filename(name: &str) -> String {
    let clean: String = name
        .chars()
        .filter(|c| !c.is_control() && !"\\/:*?\"<>|".contains(*c))
        .collect();
    let clean: String = clean
        .trim()
        .trim_end_matches(['.', ' '])
        .chars()
        .take(140)
        .collect();
    let clean = clean.trim_end_matches(['.', ' ']);
    if clean.is_empty() {
        "未命名".into()
    } else {
        clean.into()
    }
}
