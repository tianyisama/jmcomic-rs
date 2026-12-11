use crate::service::{Artifact, Index};
use anyhow::{Context, Result, bail, ensure};
use std::{
    collections::HashMap,
    fs, io,
    path::{Component, Path, PathBuf},
};

pub const VERSION: u32 = 2;

pub struct Loaded {
    pub index: Index,
    pub migrated: bool,
    pub rejected: usize,
}

#[derive(Debug, PartialEq, Eq)]
pub enum PathState {
    Present,
    Missing,
    Outside,
}

fn components(value: &str) -> Result<Vec<String>> {
    let value = value.replace('\\', "/");
    ensure!(
        !value.is_empty() && !value.starts_with('/'),
        "cache path must be relative"
    );
    let parts = value.split('/').map(str::to_owned).collect::<Vec<_>>();
    ensure!(
        parts.iter().all(|part| !part.is_empty()
            && part != "."
            && part != ".."
            && !part.contains(':')
            && !part.chars().any(char::is_control)),
        "invalid relative cache path"
    );
    Ok(parts)
}

fn relative(root: &Path, path: &Path) -> Result<PathBuf> {
    let path = path
        .strip_prefix(root)
        .context("cache record uses another root")?;
    let parts = path
        .components()
        .map(|part| match part {
            Component::Normal(value) => value
                .to_str()
                .map(str::to_owned)
                .context("non UTF-8 cache path"),
            _ => bail!("invalid cache path component"),
        })
        .collect::<Result<Vec<_>>>()?;
    let value = parts.join("/");
    components(&value)?;
    Ok(PathBuf::from(value))
}

pub fn join(root: &Path, stored: &Path) -> Result<PathBuf> {
    let parts = components(stored.to_str().context("non UTF-8 cache path")?)?;
    let path = parts
        .iter()
        .fold(root.to_path_buf(), |path, part| path.join(part));
    ensure!(
        inspect(&path, &[root.to_path_buf()])? != PathState::Outside,
        "cache path escapes configured root"
    );
    Ok(path)
}

/// Missing files are distinct from escaping paths. Resolve the nearest existing
/// ancestor as well, so a missing file behind an outside symlink remains outside.
pub fn inspect(path: &Path, roots: &[PathBuf]) -> io::Result<PathState> {
    if !path.is_absolute() || path.components().any(|p| matches!(p, Component::ParentDir)) {
        return Ok(PathState::Outside);
    }
    if roots.iter().any(|root| path == root) {
        return Ok(PathState::Outside);
    }
    let canonical_roots = roots
        .iter()
        .filter_map(|root| fs::canonicalize(root).ok())
        .collect::<Vec<_>>();
    for root in roots {
        if path == root || !path.starts_with(root) {
            continue;
        }
        let canonical_root = match fs::canonicalize(root) {
            Ok(root) => root,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(PathState::Missing),
            Err(error) => return Err(error),
        };
        let mut ancestor = path;
        loop {
            match fs::symlink_metadata(ancestor) {
                Ok(_) => match fs::canonicalize(ancestor) {
                    Ok(resolved) => {
                        if ancestor == path && canonical_roots.contains(&resolved) {
                            return Ok(PathState::Outside);
                        }
                        if !resolved.starts_with(&canonical_root) {
                            break;
                        }
                        return Ok(if ancestor == path {
                            PathState::Present
                        } else {
                            PathState::Missing
                        });
                    }
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {
                        return Ok(PathState::Missing);
                    }
                    Err(error) => return Err(error),
                },
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    let Some(parent) = ancestor.parent() else {
                        return Ok(PathState::Outside);
                    };
                    if ancestor == root {
                        return Ok(PathState::Missing);
                    }
                    ancestor = parent;
                }
                Err(error) => return Err(error),
            }
        }
    }
    Ok(PathState::Outside)
}

fn pdf_relative(key: &str) -> Result<(String, PathBuf)> {
    let parts = components(key)?;
    ensure!(parts.len() == 2, "invalid artifact key");
    let album = crate::config::album_id(&parts[0])?;
    ensure!(album == parts[0], "non-normalized album key");
    let variant = parts[1].split("__").collect::<Vec<_>>();
    ensure!(variant.len() == 3, "invalid PDF variant");
    ensure!(
        variant[0] == "plain"
            || variant[0].strip_prefix("encrypted-").is_some_and(
                |hash| hash.len() == 12 && hash.bytes().all(|ch| ch.is_ascii_hexdigit())
            ),
        "invalid password variant"
    );
    ensure!(
        matches!(variant[1], "cover" | "no-cover"),
        "invalid cover variant"
    );
    ensure!(
        variant[2] == "original"
            || variant[2]
                .strip_prefix("random-")
                .is_some_and(|count| count.parse::<u64>().is_ok_and(|n| n > 0)),
        "invalid random variant"
    );
    Ok((album.clone(), PathBuf::from(format!("{key}/{album}.pdf"))))
}

fn album_relative(id: &str, path: &Path) -> Result<PathBuf> {
    let parts = components(path.to_str().context("non UTF-8 source path")?)?;
    ensure!(
        parts.len() == 1 && parts[0].starts_with(&format!("[{id}]")),
        "invalid album directory"
    );
    Ok(PathBuf::from(&parts[0]))
}

fn legacy_album(id: &str, path: &Path) -> Result<PathBuf> {
    let value = path
        .to_str()
        .context("non UTF-8 legacy path")?
        .replace('\\', "/");
    album_relative(id, Path::new(value.rsplit('/').next().unwrap_or("")))
}

fn legacy_image(root: &Path, path: &Path) -> Result<PathBuf> {
    let root = root
        .to_str()
        .context("non UTF-8 legacy root")?
        .replace('\\', "/");
    let path = path
        .to_str()
        .context("non UTF-8 legacy image")?
        .replace('\\', "/");
    let value = path
        .strip_prefix(&(root.trim_end_matches('/').to_owned() + "/"))
        .context("legacy image is outside its album")?;
    components(value)?;
    Ok(PathBuf::from(value))
}

fn restore(
    key: &str,
    mut artifact: Artifact,
    legacy: bool,
    pdf: &Path,
    source: &Path,
) -> Result<Artifact> {
    let (album, expected) = pdf_relative(key)?;
    if !legacy {
        ensure!(
            artifact.path == expected,
            "artifact path does not match its key"
        );
    } else {
        let old = artifact
            .path
            .to_str()
            .context("non UTF-8 legacy PDF")?
            .replace('\\', "/");
        let suffix = expected.to_str().unwrap();
        ensure!(
            old == suffix || old.ends_with(&format!("/{suffix}")),
            "invalid legacy artifact path"
        );
    }
    let stored_root = if legacy {
        legacy_album(&album, &artifact.source.root)?
    } else {
        album_relative(&album, &artifact.source.root)?
    };
    let root = join(source, &stored_root)?;
    ensure!(
        !artifact.source.images.is_empty()
            && artifact.source.images.len() == artifact.source.stamps.len(),
        "invalid source image list"
    );
    let images = artifact
        .source
        .images
        .iter()
        .map(|image| {
            let relative = if legacy {
                legacy_image(&artifact.source.root, image)?
            } else {
                image.clone()
            };
            join(&root, &relative)
        })
        .collect::<Result<Vec<_>>>()?;
    artifact.path = join(pdf, &expected)?;
    artifact.source.root = root;
    artifact.source.images = images;
    Ok(artifact)
}

pub fn decode(bytes: &[u8], pdf: &Path, source: &Path) -> Result<Loaded> {
    let stored: Index = serde_json::from_slice(bytes)?;
    ensure!(
        matches!(stored.version, 1 | VERSION),
        "unsupported cache index version"
    );
    let legacy = stored.version == 1;
    let mut index = Index::default();
    let mut rejected = 0;
    for (key, artifact) in stored.artifacts {
        match restore(&key, artifact, legacy, pdf, source) {
            Ok(artifact) => {
                index.artifacts.insert(key, artifact);
            }
            Err(_) => rejected += 1,
        }
    }
    for (id, (path, accessed)) in stored.sources {
        let restored = (|| {
            ensure!(crate::config::album_id(&id)? == id, "invalid source key");
            let path = if legacy {
                legacy_album(&id, &path)?
            } else {
                album_relative(&id, &path)?
            };
            join(source, &path)
        })();
        match restored {
            Ok(path) => {
                index.sources.insert(id, (path, accessed));
            }
            Err(_) => rejected += 1,
        }
    }
    Ok(Loaded {
        index,
        migrated: legacy,
        rejected,
    })
}

pub fn encode(index: &Index, pdf: &Path, source: &Path) -> Result<Vec<u8>> {
    let mut stored = Index::default();
    for (key, artifact) in &index.artifacts {
        let encoded = (|| -> Result<Artifact> {
            let (_, expected) = pdf_relative(key)?;
            let mut artifact = artifact.clone();
            let path = relative(pdf, &artifact.path)?;
            ensure!(path == expected, "artifact uses a different PDF root");
            let root = relative(source, &artifact.source.root)?;
            let images = artifact
                .source
                .images
                .iter()
                .map(|image| relative(&artifact.source.root, image))
                .collect::<Result<Vec<_>>>()?;
            artifact.path = path;
            artifact.source.root = root;
            artifact.source.images = images;
            Ok(artifact)
        })();
        if let Ok(artifact) = encoded {
            stored.artifacts.insert(key.clone(), artifact);
        }
    }
    stored.sources = index
        .sources
        .iter()
        .filter_map(|(id, (path, accessed))| {
            relative(source, path)
                .ok()
                .map(|path| (id.clone(), (path, *accessed)))
        })
        .collect::<HashMap<_, _>>();
    Ok(serde_json::to_vec(&stored)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::{Source, Stamp};

    fn sample(root: &Path) -> Index {
        let mut index = Index::default();
        let key = "123/plain__no-cover__original";
        let source = root.join("webp/[123]fixture");
        let artifact = Artifact {
            path: root.join("pdf").join(key).join("123.pdf"),
            source: Source {
                title: "fixture".into(),
                root: source.clone(),
                images: vec![source.join("chapter/00001.jpg")],
                stamps: vec![Stamp {
                    size: 10,
                    mtime_ns: 10,
                }],
                signature: "fixture".into(),
            },
            stamp: Stamp {
                size: 100,
                mtime_ns: 10,
            },
            cover: None,
            accessed: 1.0,
            randomized: 1.0,
            pages: 1,
        };
        index.artifacts.insert(key.into(), artifact);
        index.sources.insert("123".into(), (source, 1.0));
        index
    }

    #[test]
    fn relative_index_rebases_to_current_root() {
        let temp = tempfile::tempdir().unwrap();
        let old = temp.path().join("old-installation");
        let new = temp.path().join("new-installation");
        fs::create_dir_all(new.join("pdf")).unwrap();
        fs::create_dir_all(new.join("webp")).unwrap();
        let bytes = encode(&sample(&old), &old.join("pdf"), &old.join("webp")).unwrap();
        assert!(!String::from_utf8_lossy(&bytes).contains("old-installation"));
        let stored: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            stored["artifacts"]["123/plain__no-cover__original"]["source"]["images"][0],
            "chapter/00001.jpg"
        );
        let loaded = decode(&bytes, &new.join("pdf"), &new.join("webp")).unwrap();
        assert!(!loaded.migrated);
        assert_eq!(loaded.rejected, 0);
        let artifact = &loaded.index.artifacts["123/plain__no-cover__original"];
        assert_eq!(
            artifact.path,
            new.join("pdf/123/plain__no-cover__original/123.pdf")
        );
        assert_eq!(
            artifact.source.images[0],
            new.join("webp/[123]fixture/chapter/00001.jpg")
        );
    }

    #[test]
    fn windows_and_unix_v1_indexes_migrate_without_old_directory_access() {
        let temp = tempfile::tempdir().unwrap();
        for old_root in ["C:\\old\\application", "/old/application"] {
            let mut old = sample(Path::new("unused"));
            old.version = 1;
            let artifact = old
                .artifacts
                .get_mut("123/plain__no-cover__original")
                .unwrap();
            let slash = if old_root.starts_with('C') { "\\" } else { "/" };
            artifact.path = PathBuf::from(format!(
                "{old_root}{slash}pdf{slash}123{slash}plain__no-cover__original{slash}123.pdf"
            ));
            artifact.source.root =
                PathBuf::from(format!("{old_root}{slash}webp{slash}[123]fixture"));
            artifact.source.images = vec![PathBuf::from(format!(
                "{}{slash}chapter{slash}00001.jpg",
                artifact.source.root.display()
            ))];
            old.sources
                .insert("123".into(), (artifact.source.root.clone(), 1.0));
            let current = temp.path();
            fs::create_dir_all(current.join("pdf")).unwrap();
            fs::create_dir_all(current.join("webp")).unwrap();
            let loaded = decode(
                &serde_json::to_vec(&old).unwrap(),
                &current.join("pdf"),
                &current.join("webp"),
            )
            .unwrap();
            assert!(loaded.migrated);
            assert_eq!(loaded.rejected, 0);
            assert!(
                loaded.index.artifacts["123/plain__no-cover__original"]
                    .path
                    .starts_with(current)
            );
        }
    }

    #[test]
    fn malformed_index_paths_are_rejected() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::create_dir_all(root.join("pdf")).unwrap();
        fs::create_dir_all(root.join("webp")).unwrap();
        let bytes = encode(&sample(root), &root.join("pdf"), &root.join("webp")).unwrap();
        let mut value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        value["artifacts"]["123/plain__no-cover__original"]["source"]["images"][0] =
            serde_json::json!("../../outside.txt");
        let loaded = decode(
            &serde_json::to_vec(&value).unwrap(),
            &root.join("pdf"),
            &root.join("webp"),
        )
        .unwrap();
        assert_eq!(loaded.rejected, 1);
        assert!(loaded.index.artifacts.is_empty());
        for invalid in [
            "../outside",
            "C:/other/file",
            "/absolute/file",
            "foo/../bar",
            "foo\\..\\bar",
        ] {
            assert!(join(root, Path::new(invalid)).is_err(), "{invalid}");
        }
    }

    #[test]
    fn missing_files_are_not_outside_paths() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir(&root).unwrap();
        assert_eq!(
            inspect(&root.join("missing/123.pdf"), std::slice::from_ref(&root)).unwrap(),
            PathState::Missing
        );
        assert_eq!(
            inspect(temp.path(), std::slice::from_ref(&root)).unwrap(),
            PathState::Outside
        );
        assert_eq!(
            inspect(&root, std::slice::from_ref(&root)).unwrap(),
            PathState::Outside
        );
        let nested = root.join("nested");
        fs::create_dir(&nested).unwrap();
        assert_eq!(
            inspect(&nested, &[root, nested.clone()]).unwrap(),
            PathState::Outside
        );
    }

    #[cfg(unix)]
    #[test]
    fn outside_symlinks_and_missing_children_are_rejected() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let outside = temp.path().join("outside");
        fs::create_dir(&root).unwrap();
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("keep"), b"safe").unwrap();
        std::os::unix::fs::symlink(&outside, root.join("link")).unwrap();
        for path in [root.join("link/keep"), root.join("link/missing")] {
            assert_eq!(
                inspect(&path, std::slice::from_ref(&root)).unwrap(),
                PathState::Outside
            );
        }
        assert!(join(&root, Path::new("link/keep")).is_err());
        assert_eq!(
            inspect(&root.join("link/keep"), &[root.clone(), root.join("link")]).unwrap(),
            PathState::Present
        );
        assert_eq!(
            inspect(&root.join("link"), &[root.clone(), root.join("link")]).unwrap(),
            PathState::Outside
        );
        assert_eq!(fs::read(outside.join("keep")).unwrap(), b"safe");
    }
}
