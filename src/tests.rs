use crate::{config::album_id, coordinator::Coordinator, error::ApiError};
use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

#[test]
fn ids_preserve_full_twenty_digit_range() {
    assert_eq!(album_id(" JM000123 ").unwrap(), "123");
    assert_eq!(
        album_id("99999999999999999999").unwrap(),
        "99999999999999999999"
    );
    for bad in ["0", "JM", "../123", "123x", "100000000000000000000"] {
        assert!(album_id(bad).is_err());
    }
}

#[tokio::test]
async fn timeout_and_cancelled_waiter_do_not_cancel_shared_work() {
    let queue = Coordinator::new(1);
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let result = queue
        .run(
            "same".into(),
            Duration::from_millis(5),
            move || async move {
                count.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(80)).await;
                Ok(42)
            },
        )
        .await;
    assert!(matches!(
        result,
        Err(ApiError(axum::http::StatusCode::GATEWAY_TIMEOUT, _))
    ));
    let full = queue
        .run("other".into(), Duration::from_secs(1), || async { Ok(0) })
        .await;
    assert!(matches!(
        full,
        Err(ApiError(axum::http::StatusCode::SERVICE_UNAVAILABLE, _))
    ));
    let value = queue
        .run("same".into(), Duration::from_secs(1), || async {
            panic!("duplicate executed")
        })
        .await
        .unwrap();
    assert_eq!(value, 42);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn failed_task_releases_admission() {
    let queue = Coordinator::<usize>::new(1);
    assert!(
        queue
            .run("bad".into(), Duration::from_secs(1), || async {
                Err(ApiError::bad("fixture"))
            })
            .await
            .is_err()
    );
    tokio::task::yield_now().await;
    assert_eq!(
        queue
            .run("good".into(), Duration::from_secs(1), || async { Ok(7) })
            .await
            .unwrap(),
        7
    );
}

#[tokio::test]
async fn pdf_cache_survives_directory_rename_and_v1_migration() {
    use crate::{
        service::{PdfRequest, Service},
        test_support,
    };
    let temp = tempfile::tempdir().unwrap();
    let old = temp.path().join("before");
    let renamed = temp.path().join("after");
    let cfg = test_support::config(&old);
    test_support::seed_source(&cfg, "123");
    let request = PdfRequest {
        album: "123".into(),
        request_id: "123".into(),
        password: "123".into(),
        title_type: 2,
        cover: true,
        random: 8,
    };
    let state = Service::new(cfg.clone()).await.unwrap();
    let (artifact, lease) = state.pdf(request.clone()).await.unwrap();
    let original = std::fs::read(&artifact.path).unwrap();
    assert_eq!(
        original
            .windows(13)
            .filter(|bytes| *bytes == b"% jmapi-noop-")
            .count(),
        8
    );
    drop(lease);
    state.flush().await.unwrap();
    drop(state);

    // Simulate a deployed v1 index, keeping the original file timestamps intact.
    let legacy = serde_json::json!({"version":1,"artifacts":{"123/encrypted-a665a4592042__cover__random-8":artifact},"sources":{"123":[cfg.source.join("[123]fixture"),1.0]}});
    std::fs::write(&cfg.index, serde_json::to_vec(&legacy).unwrap()).unwrap();
    assert!(
        old.canonicalize()
            .unwrap()
            .starts_with(temp.path().canonicalize().unwrap())
    );
    assert_eq!(renamed.parent(), Some(temp.path()));
    std::fs::rename(&old, &renamed).unwrap();
    // The former installation may still contain unrelated data; migration must not delete it.
    let old_pdf = old.join("pdf/123/encrypted-a665a4592042__cover__random-8/123.pdf");
    std::fs::create_dir_all(old_pdf.parent().unwrap()).unwrap();
    std::fs::write(&old_pdf, b"keep old installation").unwrap();
    let new_cfg = test_support::config(&renamed);
    let new_state = Service::new(new_cfg.clone()).await.unwrap();
    let (moved, moved_lease) = new_state.pdf(request.clone()).await.unwrap();
    assert!(moved.path.starts_with(&new_cfg.pdf));
    assert_eq!(std::fs::read(&moved.path).unwrap(), original);
    assert!(new_cfg.index.with_extension("v1.bak").is_file());
    drop(moved_lease);
    new_state.flush().await.unwrap();
    drop(new_state);
    let persisted = std::fs::read_to_string(&new_cfg.index).unwrap();
    assert!(!persisted.contains("before"));
    assert!(!persisted.contains("after"));
    let second = temp.path().join("final");
    assert!(
        renamed
            .canonicalize()
            .unwrap()
            .starts_with(temp.path().canonicalize().unwrap())
    );
    assert_eq!(second.parent(), Some(temp.path()));
    std::fs::rename(&renamed, &second).unwrap();
    let final_cfg = test_support::config(&second);
    let final_state = Service::new(final_cfg.clone()).await.unwrap();
    let (final_pdf, final_lease) = final_state.pdf(request).await.unwrap();
    assert_eq!(std::fs::read(&final_pdf.path).unwrap(), original);
    drop(final_lease);
    std::fs::remove_file(&final_pdf.path).unwrap();
    final_state.cleanup().await;
    final_state.flush().await.unwrap();
    let index: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&final_cfg.index).unwrap()).unwrap();
    assert!(index["artifacts"].as_object().unwrap().is_empty());
    assert_eq!(std::fs::read(old_pdf).unwrap(), b"keep old installation");
}

#[tokio::test]
async fn http_pdf_contract_works_with_native_qpdf() {
    use crate::{pdf::Qpdf, routes, service::Service, test_support};
    use http_body_util::BodyExt;
    use tower::ServiceExt;
    let temp = tempfile::tempdir().unwrap();
    let cfg = test_support::config(temp.path());
    test_support::seed_source(&cfg, "123");
    let state = Service::new(cfg.clone()).await.unwrap();
    let app = routes::router(state);
    let request = axum::http::Request::builder()
        .uri("/get_pdf_path/JM00123?cover=true&randomize=8")
        .body(axum::body::Body::empty())
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), 200);
    let data: serde_json::Value =
        serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let path = std::path::Path::new(data["data"].as_str().unwrap());
    assert!(path.starts_with(&cfg.pdf));
    assert_eq!(path.file_name().unwrap(), "123.pdf");
    let qpdf = Qpdf::load(&cfg.root).unwrap();
    qpdf.validate(path, "JM00123", 3).unwrap();
    assert!(qpdf.validate(path, "123", 3).is_err());
    let request = axum::http::Request::builder()
        .uri("/get_pdf/JM00123?cover=true&randomize=8&pdf=true")
        .header("range", "bytes=0-31")
        .body(axum::body::Body::empty())
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), 206);
    assert_eq!(
        response.into_body().collect().await.unwrap().to_bytes(),
        &std::fs::read(path).unwrap()[..32]
    );
}
