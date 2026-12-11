use crate::error::{ApiError, Result};
use crate::logging;
use futures_util::FutureExt;
use serde_json::json;
use std::{
    collections::HashMap,
    future::Future,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::watch;

type Reply<T> = Option<Arc<Result<T>>>;
pub struct Coordinator<T> {
    flights: Mutex<HashMap<String, watch::Receiver<Reply<T>>>>,
    capacity: usize,
    kind: &'static str,
}
impl<T: Clone + Send + Sync + 'static> Coordinator<T> {
    pub fn new(capacity: usize) -> Arc<Self> {
        Self::named(capacity, "")
    }
    pub fn named(capacity: usize, kind: &'static str) -> Arc<Self> {
        Arc::new(Self {
            flights: Mutex::new(HashMap::new()),
            capacity,
            kind,
        })
    }
    pub async fn run<F, Fut>(self: &Arc<Self>, key: String, timeout: Duration, work: F) -> Result<T>
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = Result<T>> + Send + 'static,
    {
        let context = logging::context();
        if self.kind == "pdf" {
            logging::detail(json!({"job":&crate::service::digest(&key)[..8]}));
        }
        let mut rx = {
            let mut flights = self.flights.lock().unwrap();
            if let Some(rx) = flights.get(&key) {
                if self.kind == "pdf" {
                    logging::detail(json!({"task":"shared","cache":"shared"}));
                }
                if self.kind == "metadata" {
                    logging::detail(json!({"cache":"shared"}));
                }
                rx.clone()
            } else {
                if flights.len() >= self.capacity {
                    if self.kind == "pdf" {
                        logging::detail(json!({"task":"rejected"}));
                    }
                    return Err(ApiError::busy());
                }
                let (tx, rx) = watch::channel(None);
                flights.insert(key.clone(), rx.clone());
                let coordinator = self.clone();
                if self.kind == "pdf" {
                    logging::detail(json!({"task":"new"}));
                    logging::debug(
                        "QUEUE",
                        "任务已接收",
                        json!({"active":flights.len(),"capacity":self.capacity}),
                    );
                }
                tokio::spawn(logging::scope(context, async move {
                    let result = std::panic::AssertUnwindSafe(async { work().await })
                        .catch_unwind()
                        .await
                        .unwrap_or_else(|_| {
                            Err(ApiError(
                                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                                "任务执行失败".into(),
                            ))
                        });
                    if coordinator.kind == "pdf" {
                        if let Err(error) = &result {
                            logging::error(
                                "QUEUE",
                                "任务失败",
                                json!({"status":error.0.as_u16(),"error":error.1}),
                            );
                        }
                    }
                    tx.send_replace(Some(Arc::new(result)));
                    coordinator.flights.lock().unwrap().remove(&key);
                }));
                rx
            }
        };
        tokio::time::timeout(timeout, async {
            loop {
                if let Some(result) = rx.borrow().clone() {
                    return (*result).clone();
                }
                rx.changed()
                    .await
                    .map_err(|_| ApiError::upstream("任务已结束"))?;
            }
        })
        .await
        .map_err(|_| ApiError::timeout())?
    }
}
