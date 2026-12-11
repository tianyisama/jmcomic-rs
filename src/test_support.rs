use crate::{
    config::Config,
    service::{atomic_write, digest, stamp},
    upstream::now,
};
use serde_json::json;
use std::{
    path::{Path, PathBuf},
    time::Duration,
};

pub fn config(root: &Path) -> Config {
    std::fs::create_dir_all(root).unwrap();
    std::fs::write(root.join("option.yml"), "{}\n").unwrap();
    Config {
        root: root.into(),
        option: root.join("option.yml"),
        pdf: root.join("pdf"),
        source: root.join("webp"),
        cover: root.join("cover.png"),
        index: root.join("cache.json"),
        host: "127.0.0.1".into(),
        port: 0,
        connection_limit: 16,
        generation: 1,
        capacity: 4,
        image_threads: 2,
        decode_threads: 1,
        response_slots: 3,
        timeout: Duration::from_secs(5),
        client_timeout: Duration::from_millis(100),
        retries: 0,
        metadata_ttl: Duration::from_secs(30),
        metadata_wait: Duration::from_secs(2),
        metadata_entries: 16,
        random_max: 10000,
        random_reuse: 300.0,
        keep_albums: 20,
        keep_pdfs: 40,
        cleanup: 86400,
        flush: 60,
        temp_age: 86400,
        option_value: json!({"client":{"domain":["http://127.0.0.1:9"]}}),
    }
}

pub fn seed_source(cfg: &Config, id: &str) -> Vec<PathBuf> {
    let root = cfg.source.join(format!("[{id}]fixture"));
    std::fs::create_dir_all(root.join("chapter")).unwrap();
    let mut pages = Vec::new();
    let mut paths = Vec::new();
    for (index, (w, h)) in [(32, 48), (48, 32)].into_iter().enumerate() {
        let path = root.join("chapter").join(format!("{index:05}.jpg"));
        let image =
            image::RgbImage::from_pixel(w, h, image::Rgb([40 + index as u8 * 120, 80, 120]));
        crate::pdf::encode_jpeg(&image, &path, 75).unwrap();
        let stat = stamp(&path).unwrap();
        pages.push(json!({"path":format!("chapter/{index:05}.jpg"),"size":stat.size,"mtime_ns":stat.mtime_ns}));
        paths.push(path);
    }
    let signature = digest(
        serde_json::to_vec(&json!({"album_id":id,"title":"fixture","pages":pages})).unwrap(),
    );
    atomic_write(&root.join(".jmapi-manifest.json"),&serde_json::to_vec(&json!({
        "version":3,"album_id":id,"title":"fixture","created_at":now(),"source_signature":signature,"pages":pages
    })).unwrap()).unwrap();
    image::RgbaImage::from_pixel(48, 32, image::Rgba([20, 80, 160, 100]))
        .save(&cfg.cover)
        .unwrap();
    paths
}
