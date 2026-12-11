use crate::{
    cache_store::{self, PathState},
    config::{Config, filename},
    coordinator::Coordinator,
    error::{ApiError, Result},
    logging,
    pdf::{self, Qpdf},
    upstream::{self, Upstream, now},
};
use anyhow::{Context, ensure};
use futures_util::{StreamExt, TryStreamExt, stream};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    fs::{File, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, RwLock},
    time::{Instant, UNIX_EPOCH},
};
use tokio::sync::{Notify, Semaphore};

pub fn digest(data: impl AsRef<[u8]>) -> String {
    hex::encode(Sha256::digest(data))
}
#[derive(Clone, Serialize, Deserialize, PartialEq)]
pub struct Stamp {
    pub size: u64,
    pub mtime_ns: u64,
}
pub fn stamp(path: &Path) -> anyhow::Result<Stamp> {
    let meta = std::fs::metadata(path)?;
    Ok(Stamp {
        size: meta.len(),
        mtime_ns: meta.modified()?.duration_since(UNIX_EPOCH)?.as_nanos() as u64,
    })
}
#[derive(Clone, Serialize, Deserialize)]
pub struct Source {
    pub title: String,
    pub root: PathBuf,
    pub images: Vec<PathBuf>,
    pub stamps: Vec<Stamp>,
    pub signature: String,
}
#[derive(Clone, Serialize, Deserialize)]
pub struct Artifact {
    pub path: PathBuf,
    pub source: Source,
    pub stamp: Stamp,
    pub cover: Option<Stamp>,
    pub accessed: f64,
    pub randomized: f64,
    pub pages: usize,
}
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Index {
    pub(crate) version: u32,
    pub(crate) artifacts: HashMap<String, Artifact>,
    pub(crate) sources: HashMap<String, (PathBuf, f64)>,
}
impl Default for Index {
    fn default() -> Self {
        Self {
            version: cache_store::VERSION,
            artifacts: HashMap::new(),
            sources: HashMap::new(),
        }
    }
}
#[derive(Default)]
struct Cache {
    index: Index,
    leases: HashMap<String, usize>,
    evicting: HashSet<String>,
}
pub struct Lease {
    cache: Arc<Mutex<Cache>>,
    album: String,
}
impl Drop for Lease {
    fn drop(&mut self) {
        let mut cache = self.cache.lock().unwrap();
        if let Some(n) = cache.leases.get_mut(&self.album) {
            *n -= 1;
            if *n == 0 {
                cache.leases.remove(&self.album);
            }
        }
    }
}
#[derive(Clone)]
pub struct PdfRequest {
    pub album: String,
    pub request_id: String,
    pub password: String,
    pub title_type: i32,
    pub cover: bool,
    pub random: usize,
}
impl PdfRequest {
    pub fn name(&self, title: &str) -> String {
        match self.title_type {
            0 => format!("{}.pdf", self.request_id),
            1 => format!("{}.pdf", filename(title)),
            _ => format!("[{}] {}.pdf", self.request_id, filename(title)),
        }
    }
    fn variant(&self) -> String {
        let password = if self.password.is_empty() {
            "plain".into()
        } else {
            format!("encrypted-{}", &digest(&self.password)[..12])
        };
        format!(
            "{password}__{}__{}",
            if self.cover { "cover" } else { "no-cover" },
            if self.random > 0 {
                format!("random-{}", self.random)
            } else {
                "original".into()
            }
        )
    }
    fn key(&self) -> String {
        format!("{}/{}", self.album, self.variant())
    }
}
struct Runtime {
    client: Arc<Upstream>,
    source: PathBuf,
    epoch: u64,
}
pub struct Service {
    pub cfg: Config,
    runtime: RwLock<Arc<Runtime>>,
    source_roots: Mutex<HashSet<PathBuf>>,
    qpdf: Qpdf,
    cache: Arc<Mutex<Cache>>,
    changed: Notify,
    flush_lock: tokio::sync::Mutex<()>,
    cleanup_lock: tokio::sync::Mutex<()>,
    jobs: Arc<Coordinator<Artifact>>,
    sources: Arc<Coordinator<Source>>,
    pub metadata_jobs: Arc<Coordinator<Value>>,
    pub metadata: Mutex<HashMap<String, (Instant, Instant, Value)>>,
    download: Arc<Semaphore>,
    decode: Arc<Semaphore>,
    generation: Arc<Semaphore>,
    pub responses: Arc<Semaphore>,
    _instance: File,
}
impl Service {
    pub async fn new(cfg: Config) -> anyhow::Result<Arc<Self>> {
        std::fs::create_dir_all(&cfg.pdf)?;
        std::fs::create_dir_all(&cfg.source)?;
        // One cache owner: process-local leases and a shared index must not have competing writers.
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(cfg.pdf.join(".jmapi-rust.lock"))?;
        fs2::FileExt::try_lock_exclusive(&lock).context("已有 Rust 服务使用此 PDF 缓存目录")?;
        let mut migrated = false;
        let index = match std::fs::read(&cfg.index) {
            Ok(bytes) => match cache_store::decode(&bytes, &cfg.pdf, &cfg.source) {
                Ok(loaded) => {
                    migrated = loaded.migrated;
                    if loaded.rejected > 0 {
                        logging::info(
                            "CACHE",
                            "已忽略无效缓存记录",
                            json!({"records":loaded.rejected}),
                        );
                    }
                    if migrated {
                        let backup = cfg.index.with_extension("v1.bak");
                        match OpenOptions::new()
                            .write(true)
                            .create_new(true)
                            .open(&backup)
                        {
                            Ok(mut file) => {
                                file.write_all(&bytes)?;
                                file.sync_all()?;
                            }
                            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                            Err(error) => tracing::warn!(event="CACHE",%error,"旧索引备份失败"),
                        }
                    }
                    loaded.index
                }
                Err(error) => {
                    tracing::warn!(event="CACHE",%error,"忽略无效缓存索引");
                    Index::default()
                }
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Index::default(),
            Err(error) => {
                tracing::warn!(event="CACHE",%error,"缓存索引读取失败");
                Index::default()
            }
        };
        let state = Arc::new(Self {
            qpdf: Qpdf::load(&cfg.root)?,
            runtime: RwLock::new(Arc::new(Runtime {
                client: Arc::new(Upstream::new(&cfg)?),
                source: cfg.source.clone(),
                epoch: 0,
            })),
            source_roots: Mutex::new(HashSet::from([cfg.source.clone()])),
            cache: Arc::new(Mutex::new(Cache {
                index,
                ..Default::default()
            })),
            changed: Notify::new(),
            flush_lock: tokio::sync::Mutex::new(()),
            cleanup_lock: tokio::sync::Mutex::new(()),
            jobs: Coordinator::named(cfg.capacity, "pdf"),
            sources: Coordinator::new(cfg.capacity * 2),
            metadata_jobs: Coordinator::named(cfg.metadata_entries, "metadata"),
            metadata: Mutex::new(HashMap::new()),
            download: Arc::new(Semaphore::new(cfg.image_threads)),
            decode: Arc::new(Semaphore::new(cfg.decode_threads)),
            generation: Arc::new(Semaphore::new(cfg.generation)),
            responses: Arc::new(Semaphore::new(cfg.response_slots)),
            cfg,
            _instance: lock,
        });
        if migrated {
            state.flush().await?;
            logging::info(
                "CACHE",
                "缓存索引已迁移为相对路径",
                json!({"version":cache_store::VERSION}),
            );
        }
        let weak = Arc::downgrade(&state);
        tokio::spawn(async move {
            let mut tick = 0;
            let mut option_stamp = weak.upgrade().and_then(|s| stamp(&s.cfg.option).ok());
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                let Some(state) = weak.upgrade() else { break };
                tick += 1;
                let current = stamp(&state.cfg.option).ok();
                if current != option_stamp {
                    let root = state.cfg.root.clone();
                    let replacement = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
                        let cfg = Config::load(root)?;
                        let client = Arc::new(Upstream::new(&cfg)?);
                        std::fs::create_dir_all(&cfg.source)?;
                        Ok((cfg.source, client))
                    })
                    .await;
                    match replacement {
                        Ok(Ok((source, client))) => {
                            state.source_roots.lock().unwrap().insert(source.clone());
                            let mut runtime = state.runtime.write().unwrap();
                            let epoch = runtime.epoch + 1;
                            *runtime = Arc::new(Runtime {
                                client,
                                source,
                                epoch,
                            });
                            state.metadata.lock().unwrap().clear();
                            option_stamp = current;
                            logging::info(
                                "SERVER",
                                "配置已重载",
                                json!({"option_file":state.cfg.option}),
                            );
                        }
                        Ok(Err(error)) => {
                            tracing::warn!(event="SERVER",error=%error,"配置重载失败，保留原配置")
                        }
                        Err(error) => {
                            tracing::warn!(event="SERVER",error=%error,"配置重载任务失败，保留原配置")
                        }
                    }
                }
                if tick % state.cfg.cleanup == 0 {
                    state.cleanup().await;
                }
                if tick % state.cfg.flush == 0 {
                    if let Err(error) = state.flush().await {
                        tracing::warn!(event="CACHE",%error,"缓存索引写入失败");
                    }
                }
            }
        });
        Ok(state)
    }
    async fn lease(&self, album: &str) -> Lease {
        loop {
            let notified = self.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut cache = self.cache.lock().unwrap();
                if !cache.evicting.contains(album) {
                    *cache.leases.entry(album.into()).or_default() += 1;
                    return Lease {
                        cache: self.cache.clone(),
                        album: album.into(),
                    };
                }
            }
            notified.await;
        }
    }
    pub async fn flush(&self) -> anyhow::Result<()> {
        let _writer = self.flush_lock.lock().await;
        let source = self.runtime.read().unwrap().source.clone();
        let index = self.cache.lock().unwrap().index.clone();
        let bytes = cache_store::encode(&index, &self.cfg.pdf, &source)?;
        let path = self.cfg.index.clone();
        tokio::task::spawn_blocking(move || atomic_write(&path, &bytes)).await??;
        Ok(())
    }
    fn cover_path(&self) -> Result<PathBuf> {
        if self.cfg.cover.is_file() {
            return Ok(self.cfg.cover.clone());
        }
        let files = std::fs::read_dir(self.cfg.cover.parent().unwrap())
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.is_file()
                    && p.extension().is_some_and(|s| {
                        ["jpg", "jpeg", "png", "webp"]
                            .contains(&s.to_string_lossy().to_ascii_lowercase().as_str())
                    })
            })
            .collect::<Vec<_>>();
        if files.len() == 1 {
            Ok(files[0].clone())
        } else {
            Err(ApiError(
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                "未找到唯一的封面图片".into(),
            ))
        }
    }
    async fn cached(
        &self,
        req: &PdfRequest,
        cover: Option<&Path>,
        source_root: &Path,
    ) -> Option<Artifact> {
        let item = {
            self.cache
                .lock()
                .unwrap()
                .index
                .artifacts
                .get(&req.key())
                .cloned()
        }?;
        let expected = self
            .cfg
            .pdf
            .join(&req.album)
            .join(req.variant())
            .join(format!("{}.pdf", req.album));
        if item.path != expected || !item.source.root.starts_with(source_root) {
            return None;
        }
        if req.random > 0 && !(0.0..=self.cfg.random_reuse).contains(&(now() - item.randomized)) {
            return None;
        }
        let item_copy = item.clone();
        let cover = cover.map(Path::to_path_buf);
        let pdf_root = self.cfg.pdf.clone();
        let source_root = source_root.to_path_buf();
        let valid = tokio::task::spawn_blocking(move || {
            cache_store::inspect(&item_copy.path, &[pdf_root])
                .is_ok_and(|s| s == PathState::Present)
                && cache_store::inspect(&item_copy.source.root, &[source_root])
                    .is_ok_and(|s| s == PathState::Present)
                && stamp(&item_copy.path).is_ok_and(|s| s == item_copy.stamp)
                && cover.map(|p| stamp(&p).ok()).unwrap_or(None) == item_copy.cover
                && item_copy
                    .source
                    .images
                    .iter()
                    .zip(&item_copy.source.stamps)
                    .all(|(p, s)| stamp(p).is_ok_and(|actual| actual == *s))
        })
        .await
        .ok()?;
        if !valid {
            return None;
        }
        let mut cache = self.cache.lock().unwrap();
        let updated = cache.index.artifacts.get_mut(&req.key())?;
        updated.accessed = now();
        if req.random > 0 {
            updated.randomized = updated.accessed;
        }
        let result = updated.clone();
        cache
            .index
            .sources
            .insert(req.album.clone(), (result.source.root.clone(), now()));
        Some(result)
    }
    pub async fn pdf(self: &Arc<Self>, req: PdfRequest) -> Result<(Artifact, Lease)> {
        logging::detail(
            json!({"album":req.album,"encrypted":!req.password.is_empty(),"cover":req.cover,"randomize":req.random}),
        );
        let lease = self.lease(&req.album).await;
        let runtime = self.runtime.read().unwrap().clone();
        let cover = if req.cover {
            Some(self.cover_path()?)
        } else {
            None
        };
        if let Some(artifact) = self.cached(&req, cover.as_deref(), &runtime.source).await {
            logging::detail(json!({"cache":"hit"}));
            return Ok((artifact, lease));
        }
        let state = self.clone();
        logging::detail(json!({"cache":"miss"}));
        let key = format!("{}:{}", runtime.epoch, req.key());
        let task_req = req.clone();
        let artifact = self
            .jobs
            .run(key, self.cfg.timeout, move || async move {
                let _lease = state.lease(&task_req.album).await;
                if let Some(artifact) = state
                    .cached(&task_req, cover.as_deref(), &runtime.source)
                    .await
                {
                    logging::detail(json!({"cache":"hit"}));
                    return Ok(artifact);
                }
                let source_state = state.clone();
                let id = task_req.album.clone();
                let source_key = format!("{}:{id}", runtime.epoch);
                let source = state
                    .sources
                    .run(source_key, state.cfg.timeout, move || async move {
                        source_state.ensure_source(&id, runtime).await
                    })
                    .await?;
                let _permit = state.generation.clone().acquire_owned().await.unwrap();
                let destination = cache_store::join(&state.cfg.pdf,Path::new(&format!("{}/{}/{}.pdf",task_req.album,task_req.variant(),task_req.album)))?;
                let qpdf = state.qpdf.clone();
                let work_source = source.clone();
                let password = task_req.password.clone();
                let random = task_req.random;
                let included = task_req.cover;
                let old = {
                    state
                        .cache
                        .lock()
                        .unwrap()
                        .index
                        .artifacts
                        .get(&task_req.key())
                        .cloned()
                };
                let started=Instant::now();
                let album=task_req.album.clone();
                let artifact = logging::spawn_blocking(move || -> anyhow::Result<Artifact> {
                    let mut images = work_source.images.clone();
                    let cover_stamp = cover.as_ref().map(|p| stamp(p)).transpose()?;
                    if let Some(cover) = &cover {
                        images.insert(0, cover.clone());
                    }
                    let reusable = old.as_ref().is_some_and(|a| {
                        a.source.signature == work_source.signature
                            && a.cover == cover_stamp
                            && stamp(&a.path).is_ok_and(|s| s == a.stamp)
                    });
                    if !reusable {
                        logging::info("PDF","生成开始",json!({"album":album,"pages":images.len(),"encrypted":!password.is_empty(),"cover":included,"randomize":random}));
                        pdf::build(&qpdf, &images, &destination, &password, included)?;
                    } else if random>0 {
                        logging::detail(json!({"cache":"refresh"}));
                        logging::info("PDF","刷新随机标记",json!({"album":album,"randomize":random}));
                    }
                    if random > 0 {
                        pdf::randomize(&qpdf, &destination, random, &password, images.len())?;
                    }
                    Ok(Artifact {
                        stamp: stamp(&destination)?,
                        path: destination,
                        source: work_source,
                        cover: cover_stamp,
                        accessed: now(),
                        randomized: now(),
                        pages: images.len(),
                    })
                })
                .await
                .map_err(|e| ApiError::from(anyhow::anyhow!(e)))??;
                {
                    let mut cache = state.cache.lock().unwrap();
                    cache
                        .index
                        .sources
                        .insert(task_req.album.clone(), (source.root.clone(), now()));
                    cache
                        .index
                        .artifacts
                        .insert(task_req.key(), artifact.clone());
                }
                state.cleanup().await;
                state.flush().await?;
                logging::info("PDF","生成完成",json!({"album":task_req.album,"pages":artifact.pages,"pdf_path":artifact.path,"duration_ms":(started.elapsed().as_secs_f64()*100000.0).round()/100.0}));
                Ok(artifact)
            })
            .await?;
        {
            let mut cache = self.cache.lock().unwrap();
            if let Some(a) = cache.index.artifacts.get_mut(&req.key()) {
                a.accessed = now();
                if req.random > 0 {
                    a.randomized = now();
                }
            }
        }
        Ok((artifact, lease))
    }
    async fn ensure_source(self: &Arc<Self>, id: &str, runtime: Arc<Runtime>) -> Result<Source> {
        let started = Instant::now();
        let _lease = self.lease(id).await;
        let root = runtime.source.clone();
        let lookup = id.to_string();
        if let Some(source) = tokio::task::spawn_blocking(move || find_source(&root, &lookup))
            .await
            .map_err(|e| ApiError::from(anyhow::anyhow!(e)))?
        {
            self.cache
                .lock()
                .unwrap()
                .index
                .sources
                .insert(id.into(), (source.root.clone(), now()));
            return Ok(source);
        }
        logging::info("DOWNLOAD", "下载开始", json!({"album":id}));
        let album = runtime.client.album(id).await?;
        let title = album["name"].as_str().unwrap_or(id).trim().to_string();
        let root = cache_store::join(
            &runtime.source,
            Path::new(&format!("[{id}]{}", filename(&title))),
        )?;
        tokio::fs::create_dir_all(&root)
            .await
            .map_err(|e| ApiError::from(anyhow::anyhow!(e)))?;
        let mut paths = Vec::new();
        for chapter in upstream::chapters(&album, id)? {
            let data = runtime
                .client
                .api("/chapter", vec![("id".into(), chapter.clone())])
                .await?;
            let scramble = runtime.client.scramble(&chapter).await?;
            let names = data["images"]
                .as_array()
                .ok_or_else(|| ApiError::upstream("JM 章节缺少图片列表"))?;
            let dir = cache_store::join(&root, Path::new(&chapter))?;
            tokio::fs::create_dir_all(&dir)
                .await
                .map_err(|e| ApiError::from(anyhow::anyhow!(e)))?;
            let jobs = names
                .iter()
                .map(|value| {
                    let name = value
                        .as_str()
                        .unwrap_or("")
                        .split('?')
                        .next()
                        .unwrap_or("")
                        .to_string();
                    let destination = dir.join(format!(
                        "{}.jpg",
                        Path::new(&name)
                            .file_stem()
                            .unwrap_or_default()
                            .to_string_lossy()
                    ));
                    (name, destination)
                })
                .collect::<Vec<_>>();
            for (name, _) in &jobs {
                if name.is_empty()
                    || name.contains(['/', '\\', ':', '*', '"', '<', '>', '|'])
                    || name.chars().any(char::is_control)
                    || name == "."
                    || name == ".."
                {
                    return Err(ApiError::upstream("JM 图片名称无效"));
                }
            }
            let images = stream::iter(jobs.into_iter().map(|(name, destination)| {
                let state = self.clone();
                let chapter = chapter.clone();
                let client = runtime.client.clone();
                async move {
                    let _network = state.download.clone().acquire_owned().await.unwrap();
                    let bytes = client.image(&chapter, &name).await?;
                    // Keep the download permit through decoding: completed downloads cannot queue unbounded byte buffers.
                    let permit = state.decode.clone().acquire_owned().await.unwrap();
                    let num = upstream::segmentation(scramble, &chapter, &name);
                    let output = destination.clone();
                    logging::spawn_blocking(move || -> anyhow::Result<()> {
                        let _permit = permit;
                        let tmp = tempfile::Builder::new()
                            .prefix(".image-")
                            .suffix(".jpg")
                            .tempfile_in(std::fs::canonicalize(output.parent().unwrap())?)?;
                        pdf::decode_image(&bytes, tmp.path(), num)?;
                        pdf::verify_image(tmp.path())?;
                        tmp.persist(crate::config::native_path(&output)?)?;
                        Ok(())
                    })
                    .await
                    .map_err(|e| ApiError::from(anyhow::anyhow!(e)))??;
                    Ok::<_, ApiError>(destination)
                }
            }))
            .buffered(self.cfg.image_threads)
            .try_collect::<Vec<_>>()
            .await?;
            paths.extend(images);
        }
        let album_id = id.to_string();
        let source = tokio::task::spawn_blocking(move || -> anyhow::Result<Source> {
            ensure!(!paths.is_empty(), "相册没有下载到任何图片");
            let stamps = paths
                .iter()
                .map(|p| stamp(p))
                .collect::<anyhow::Result<Vec<_>>>()?;
            let pages: Vec<_> = paths
                .iter()
                .zip(&stamps)
                .map(|(path, stamp)| {
                    let relative = path
                        .strip_prefix(&root)
                        .unwrap()
                        .to_string_lossy()
                        .replace('\\', "/");
                    json!({"path": relative, "size": stamp.size, "mtime_ns": stamp.mtime_ns})
                })
                .collect();
            let source_data = json!({"album_id": album_id, "title": title, "pages": pages});
            let signature = digest(serde_json::to_vec(&source_data)?);
            let manifest = json!({
                "version": 3,
                "album_id": album_id,
                "title": title,
                "created_at": now(),
                "source_signature": signature,
                "pages": pages
            });
            atomic_write(
                &root.join(".jmapi-manifest.json"),
                &serde_json::to_vec(&manifest)?,
            )?;
            Ok(Source {
                title,
                root,
                images: paths,
                stamps,
                signature,
            })
        })
        .await
        .map_err(|e| ApiError::from(anyhow::anyhow!(e)))?
        .map_err(ApiError::from)?;
        self.cache
            .lock()
            .unwrap()
            .index
            .sources
            .insert(id.into(), (source.root.clone(), now()));
        logging::info(
            "DOWNLOAD",
            "下载完成",
            json!({"album":id,"images":source.images.len(),"duration_ms":(started.elapsed().as_secs_f64()*100000.0).round()/100.0}),
        );
        Ok(source)
    }
    pub async fn metadata<F, Fut>(self: &Arc<Self>, key: String, loader: F) -> Result<Value>
    where
        F: FnOnce(Arc<Upstream>) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = Result<Value>> + Send + 'static,
    {
        let runtime = self.runtime.read().unwrap().clone();
        let key = format!("{}:{key}", runtime.epoch);
        {
            let mut cache = self.metadata.lock().unwrap();
            if let Some((expires, used, value)) = cache.get_mut(&key) {
                if *expires > Instant::now() {
                    logging::detail(json!({"cache":"hit"}));
                    *used = Instant::now();
                    return Ok(value.clone());
                }
            }
        }
        let state = self.clone();
        let cache_key = key.clone();
        logging::detail(json!({"cache":"miss"}));
        self.metadata_jobs
            .run(key, self.cfg.metadata_wait, move || async move {
                let value =
                    tokio::time::timeout(state.cfg.metadata_wait, loader(runtime.client.clone()))
                        .await
                        .map_err(|_| ApiError::timeout())??;
                let mut cache = state.metadata.lock().unwrap();
                cache.insert(
                    cache_key,
                    (
                        Instant::now() + state.cfg.metadata_ttl,
                        Instant::now(),
                        value.clone(),
                    ),
                );
                while cache.len() > state.cfg.metadata_entries {
                    let oldest = cache
                        .iter()
                        .min_by_key(|(_, (_, used, _))| used)
                        .map(|(k, _)| k.clone())
                        .unwrap();
                    cache.remove(&oldest);
                }
                Ok(value)
            })
            .await
    }
    pub(crate) async fn cleanup(self: &Arc<Self>) {
        let _cleanup = self.cleanup_lock.lock().await;
        let mut victims = Vec::new();
        {
            let mut cache = self.cache.lock().unwrap();
            let mut albums = cache
                .index
                .sources
                .iter()
                .map(|(id, (_, used))| (id.clone(), *used))
                .collect::<Vec<_>>();
            albums.sort_by(|a, b| b.1.total_cmp(&a.1));
            let expired: HashSet<_> = albums
                .into_iter()
                .skip(self.cfg.keep_albums)
                .map(|(id, _)| id)
                .filter(|id| !cache.leases.contains_key(id))
                .collect();
            let mut artifacts = cache
                .index
                .artifacts
                .iter()
                .map(|(k, a)| (k.clone(), a.clone()))
                .collect::<Vec<_>>();
            artifacts.sort_by(|a, b| b.1.accessed.total_cmp(&a.1.accessed));
            for (i, (key, artifact)) in artifacts.into_iter().enumerate() {
                let album = key.split('/').next().unwrap().to_string();
                if !cache.leases.contains_key(&album) {
                    let evict = expired.contains(&album) || i >= self.cfg.keep_pdfs;
                    cache.evicting.insert(album.clone());
                    victims.push((Some(key), album, artifact.path, false, evict));
                }
            }
            let sources = cache.index.sources.clone();
            for (id, (path, _)) in sources {
                if !cache.leases.contains_key(&id) {
                    let evict = expired.contains(&id);
                    cache.evicting.insert(id.clone());
                    victims.push((None, id, path, true, evict));
                }
            }
        }
        let state = self.clone();
        let _ = logging::spawn_blocking(move || {
            let mut removed_pdfs = 0;
            let mut removed_albums = 0;
            for (key, id, path, dir,evict) in victims {
                let roots=if dir {
                    state.source_roots.lock().unwrap().iter().cloned().collect::<Vec<_>>()
                } else {
                    vec![state.cfg.pdf.clone()]
                };
                let result=match cache_store::inspect(&path,&roots) {
                    Ok(PathState::Present) if !evict=>continue,
                    Ok(PathState::Present) if dir=>std::fs::remove_dir_all(&path),
                    Ok(PathState::Present)=>std::fs::remove_file(&path),
                    Ok(PathState::Missing)=>Ok(()),
                    Ok(PathState::Outside)=>{
                        tracing::warn!(event="CACHE",path=%path.display(),"已移除越界缓存记录，保留目录外文件");
                        Ok(())
                    }
                    Err(error)=>Err(error),
                };
                if result.is_ok() && evict && !dir {
                    let mut parent = path.parent();
                    while let Some(directory) = parent {
                        if directory == state.cfg.pdf
                            || !directory.starts_with(&state.cfg.pdf)
                            || std::fs::remove_dir(directory).is_err()
                        {
                            break;
                        }
                        parent = directory.parent();
                    }
                }
                let mut cache = state.cache.lock().unwrap();
                if result.is_ok()
                    || result
                        .as_ref()
                        .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
                {
                    if let Some(key) = key {
                        removed_pdfs += 1;
                        cache.index.artifacts.remove(&key);
                    } else {
                        removed_albums += 1;
                        cache.index.sources.remove(&id);
                    }
                } else if let Err(error) = result {
                    tracing::warn!(event="CACHE",%error,path=%path.display(),"缓存清理失败");
                }
            }
            state.cache.lock().unwrap().evicting.clear();
            state.changed.notify_waiters();
            let protected = state
                .cache
                .lock()
                .unwrap()
                .leases
                .keys()
                .cloned()
                .collect::<HashSet<_>>();
            remove_stale_temps(
                &state.cfg.pdf,
                now() - state.cfg.temp_age as f64,
                &protected,
            );
            if removed_pdfs > 0 || removed_albums > 0 {
                logging::info(
                    "CACHE",
                    "缓存清理完成",
                    json!({"pdfs":removed_pdfs,"albums":removed_albums}),
                );
            }
        })
        .await;
    }
}
fn remove_stale_temps(root: &Path, cutoff: f64, protected: &HashSet<String>) {
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let album = path
                .strip_prefix(root)
                .ok()
                .and_then(|p| p.components().next())
                .map(|c| c.as_os_str().to_string_lossy().into_owned());
            if album.is_some_and(|id| protected.contains(&id)) {
                continue;
            }
            if kind.is_dir() {
                pending.push(path);
                continue;
            }
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if kind.is_file()
                && [
                    ".building-",
                    ".encrypted-",
                    ".random-",
                    ".jmapi-image-",
                    ".metadata-",
                ]
                .iter()
                .any(|prefix| name.starts_with(prefix))
                && stamp(&path).is_ok_and(|s| (s.mtime_ns as f64 / 1e9) < cutoff)
            {
                let _ = std::fs::remove_file(path);
            }
        }
    }
}
pub fn atomic_write(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    let dir = path.parent().context("missing parent")?;
    std::fs::create_dir_all(dir)?;
    let mut file = tempfile::Builder::new()
        .prefix(".metadata-")
        .suffix(".tmp")
        .tempfile_in(std::fs::canonicalize(dir)?)?;
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    file.persist(crate::config::native_path(path)?)?;
    Ok(())
}
fn find_source(base: &Path, id: &str) -> Option<Source> {
    for entry in std::fs::read_dir(base).ok()?.flatten() {
        let root = entry.path();
        if !root.is_dir()
            || !entry
                .file_name()
                .to_string_lossy()
                .starts_with(&format!("[{id}]"))
        {
            continue;
        }
        if !cache_store::inspect(&root, &[base.to_path_buf()])
            .is_ok_and(|s| s == PathState::Present)
        {
            continue;
        }
        if let Ok(source) = read_source(&root, id) {
            return Some(source);
        }
    }
    None
}
fn read_source(root: &Path, id: &str) -> anyhow::Result<Source> {
    let value: Value = serde_json::from_slice(&std::fs::read(root.join(".jmapi-manifest.json"))?)?;
    ensure!(
        value["version"] == 3 && value["album_id"] == id,
        "invalid manifest"
    );
    let title = value["title"]
        .as_str()
        .context("missing title")?
        .to_string();
    let pages = value["pages"].as_array().context("missing pages")?;
    ensure!(!pages.is_empty(), "empty manifest");
    let mut images = Vec::new();
    let mut stamps = Vec::new();
    let canonical_root = std::fs::canonicalize(root)?;
    for page in pages {
        let relative = Path::new(page["path"].as_str().context("missing path")?);
        ensure!(!relative.is_absolute(), "absolute image path");
        let path = root.join(relative);
        let canonical = std::fs::canonicalize(&path)?;
        ensure!(
            canonical.starts_with(&canonical_root) && canonical != canonical_root,
            "image outside album"
        );
        let actual = stamp(&path)?;
        ensure!(
            actual.size > 0 && page["size"] == actual.size && page["mtime_ns"] == actual.mtime_ns,
            "stale manifest"
        );
        images.push(path);
        stamps.push(actual);
    }
    let signature = digest(serde_json::to_vec(
        &json!({"album_id":id,"title":title,"pages":pages}),
    )?);
    ensure!(
        value["source_signature"] == signature,
        "manifest signature mismatch"
    );
    Ok(Source {
        title,
        root: root.into(),
        images,
        stamps,
        signature,
    })
}
