use crate::{
    config::album_id,
    error::{ApiError, Result},
    logging,
    service::{PdfRequest, Service},
    upstream,
};
use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use base64::Engine;
use serde_json::json;
use std::{collections::HashMap, sync::Arc};
use tokio::io::{AsyncReadExt, AsyncSeekExt};

type Params = HashMap<String, String>;
pub fn router(service: Arc<Service>) -> Router {
    Router::new()
        .route("/health", get(|| async { Json(json!({"status":"ok"})) }))
        .route(
            "/docs",
            get(|| async {
                (
                    StatusCode::FOUND,
                    [(header::LOCATION, "https://jm-api.apifox.cn")],
                )
            }),
        )
        .route("/get_pdf/{id}", get(get_pdf))
        .route("/get_pdf_path/{id}", get(get_path))
        .route("/album/{id}", get(album))
        .route("/search", get(search))
        .route("/categories", get(categories))
        .layer(axum::middleware::from_fn(logging::request_log))
        .with_state(service)
}
fn truth(params: &Params, key: &str) -> bool {
    params.get(key).is_some_and(|v| {
        matches!(
            v.trim().to_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}
fn request(id: String, params: &Params, max: usize) -> Result<PdfRequest> {
    let req_id = id.trim().to_string();
    let album = album_id(&req_id)?;
    let password = if params
        .get("passwd")
        .is_some_and(|v| matches!(v.to_lowercase().as_str(), "false" | "0"))
    {
        String::new()
    } else {
        req_id.clone()
    };
    let random = params
        .get("randomize")
        .map_or(Ok(0), |v| v.parse::<i64>())
        .map_err(|_| ApiError::bad("randomize 必须是非负整数"))?;
    if random < 0 {
        return Err(ApiError::bad("randomize 必须是非负整数"));
    }
    if random as u64 > max as u64 {
        return Err(ApiError::bad(format!("randomize 不能大于 {max}")));
    }
    Ok(PdfRequest {
        album,
        request_id: req_id,
        password,
        title_type: params
            .get("Titletype")
            .and_then(|v| v.parse().ok())
            .unwrap_or(2),
        cover: truth(params, "cover"),
        random: random as usize,
    })
}
async fn get_path(
    State(state): State<Arc<Service>>,
    Path(id): Path<String>,
    Query(params): Query<Params>,
) -> Result<Response> {
    let request = request(id, &params, state.cfg.random_max)?;
    let (artifact, _lease) = state.pdf(request.clone()).await?;
    logging::detail(json!({"album":request.album,"pages":artifact.pages,"pdf_path":artifact.path}));
    Ok(Json(json!({"success":true,"message":"PDF 获取成功","data":artifact.path.to_string_lossy(),"name":request.name(&artifact.source.title)})).into_response())
}
async fn get_pdf(
    State(state): State<Arc<Service>>,
    Path(id): Path<String>,
    Query(params): Query<Params>,
    headers: HeaderMap,
) -> Result<Response> {
    let slot = state.responses.clone().try_acquire_owned().map_err(|_| {
        ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "PDF 请求槽已满，请稍后重试".into(),
        )
    })?;
    let request = request(id, &params, state.cfg.random_max)?;
    let (artifact, lease) = state.pdf(request.clone()).await?;
    logging::detail(json!({"album":request.album,"pages":artifact.pages,"pdf_path":artifact.path}));
    // Open before reading length: random refreshes may atomically replace the pathname.
    let mut file = tokio::fs::File::open(&artifact.path)
        .await
        .map_err(|e| ApiError::from(anyhow::anyhow!(e)))?;
    let length = file
        .metadata()
        .await
        .map_err(|e| ApiError::from(anyhow::anyhow!(e)))?
        .len();
    let name = request.name(&artifact.source.title);
    if truth(&params, "pdf") {
        let etag = format!("\"{}-{}\"", artifact.stamp.mtime_ns, length);
        if headers
            .get(header::IF_NONE_MATCH)
            .is_some_and(|v| v.to_str().is_ok_and(|s| s == etag || s == "*"))
        {
            let mut response = StatusCode::NOT_MODIFIED.into_response();
            response
                .headers_mut()
                .insert(header::ETAG, etag.parse().unwrap());
            return Ok(response);
        }
        let range = headers
            .get(header::RANGE)
            .and_then(|v| v.to_str().ok())
            .filter(|_| {
                headers
                    .get(header::IF_RANGE)
                    .is_none_or(|v| v.to_str().is_ok_and(|s| s == etag))
            });
        let (start, end, status) = match range {
            Some(value) => match byte_range(value, length) {
                Some((s, e)) => (s, e, StatusCode::PARTIAL_CONTENT),
                None => {
                    let mut response = StatusCode::RANGE_NOT_SATISFIABLE.into_response();
                    response.headers_mut().insert(
                        header::CONTENT_RANGE,
                        format!("bytes */{length}").parse().unwrap(),
                    );
                    return Ok(response);
                }
            },
            None => (0, length.saturating_sub(1), StatusCode::OK),
        };
        file.seek(std::io::SeekFrom::Start(start))
            .await
            .map_err(|e| ApiError::from(anyhow::anyhow!(e)))?;
        let count = end - start + 1;
        let stream = async_stream::try_stream! {
            let (_lease,_slot)=(lease,slot);
            let mut remaining=count;let mut buffer=vec![0;64*1024];
            while remaining>0 {let amount=(remaining as usize).min(buffer.len());let n=file.read(&mut buffer[..amount]).await?;if n==0{Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof,"PDF truncated"))?;}remaining-=n as u64;yield Bytes::copy_from_slice(&buffer[..n]);}
        };
        let mut response = Response::new(stream_body(stream));
        *response.status_mut() = status;
        let h = response.headers_mut();
        h.insert(header::CONTENT_TYPE, "application/pdf".parse().unwrap());
        h.insert(header::CONTENT_LENGTH, count.into());
        h.insert(header::ACCEPT_RANGES, "bytes".parse().unwrap());
        h.insert(header::ETAG, etag.parse().unwrap());
        if status == StatusCode::PARTIAL_CONTENT {
            h.insert(
                header::CONTENT_RANGE,
                format!("bytes {start}-{end}/{length}").parse().unwrap(),
            );
        }
        let encoded = url::form_urlencoded::byte_serialize(name.as_bytes())
            .collect::<String>()
            .replace('+', "%20");
        let ascii = if name.is_ascii() {
            name.replace(['"', '\\', '\r', '\n'], "")
        } else {
            format!("{}.pdf", request.album)
        };
        h.insert(
            header::CONTENT_DISPOSITION,
            format!("attachment; filename=\"{ascii}\"; filename*=UTF-8''{encoded}")
                .parse()
                .map_err(|_| ApiError::bad("下载文件名无效"))?,
        );
        Ok(response)
    } else {
        let mut prefix =
            serde_json::to_string(&json!({"success":true,"message":"PDF 获取成功","name":name}))
                .unwrap();
        prefix.pop();
        prefix.push_str(",\"data\":\"");
        let count = prefix.len() as u64 + length.div_ceil(3) * 4 + 2;
        let stream = async_stream::try_stream! {
            let (_lease,_slot)=(lease,slot);yield Bytes::from(prefix);
            let mut buffer=vec![0;192*1024];let mut carry=0;
            loop {
                let n=file.read(&mut buffer[carry..]).await?;
                if n==0{if carry>0{yield Bytes::from(base64::engine::general_purpose::STANDARD.encode(&buffer[..carry]));}break;}
                let total=carry+n;let full=total/3*3;
                if full>0{yield Bytes::from(base64::engine::general_purpose::STANDARD.encode(&buffer[..full]));}
                carry=total-full;buffer.copy_within(full..total,0);
            }
            yield Bytes::from_static(b"\"}");
        };
        let mut response = Response::new(stream_body(stream));
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            "application/json; charset=utf-8".parse().unwrap(),
        );
        response
            .headers_mut()
            .insert(header::CONTENT_LENGTH, count.into());
        Ok(response)
    }
}
fn stream_body(
    stream: impl futures_util::Stream<Item = std::io::Result<Bytes>> + Send + 'static,
) -> Body {
    Body::from_stream(stream)
}
fn byte_range(value: &str, length: u64) -> Option<(u64, u64)> {
    let range = value.strip_prefix("bytes=")?;
    let (start, end) = range.split_once('-')?;
    if start.is_empty() {
        let suffix = end.parse::<u64>().ok()?;
        return (suffix > 0 && length > 0)
            .then_some((length.saturating_sub(suffix), length.saturating_sub(1)));
    }
    let start = start.parse::<u64>().ok()?;
    let end = if end.is_empty() {
        length.checked_sub(1)?
    } else {
        end.parse::<u64>().ok()?.min(length.checked_sub(1)?)
    };
    (start <= end && start < length).then_some((start, end))
}
fn page(params: &Params) -> Result<u64> {
    let page = params
        .get("page")
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(1);
    if page < 1 {
        Err(ApiError::bad("page 必须是大于 0 的整数"))
    } else {
        Ok(page as u64)
    }
}
async fn album(State(state): State<Arc<Service>>, Path(id): Path<String>) -> Result<Response> {
    let id = album_id(&id)?;
    let data=state.metadata(format!("album:{id}"),move|client|async move{
        let album=client.album(&id).await?;
        Ok(json!({"id":upstream::text(&album["id"]),"title":album["name"],"tags":album["tags"].as_array().cloned().unwrap_or_default()}))
    }).await?;
    logging::detail(json!({"album":data["id"],"tags":data["tags"].as_array().map_or(0,Vec::len)}));
    Ok(
        Json(json!({"success":true,"message":"Album details retrieved","data":data}))
            .into_response(),
    )
}
async fn search(
    State(state): State<Arc<Service>>,
    Query(params): Query<Params>,
) -> Result<Response> {
    let query = params
        .get("query")
        .map(|s| s.trim())
        .unwrap_or("")
        .to_string();
    if query.is_empty() {
        return Err(ApiError::bad("Missing 'query' parameter"));
    }
    if query.chars().count() > 200 {
        return Err(ApiError::bad("query 不能超过 200 个字符"));
    }
    let page = page(&params)?;
    logging::detail(json!({"query":query,"page":page}));
    let data=state.metadata(format!("search:{query}:{page}"),move|client|async move{
        let data=client.api("/search",vec![("search_query".into(),query),("page".into(),page.to_string()),("main_tag".into(),"0".into()),("o".into(),"mr".into()),("t".into(),"a".into())]).await?;
        if data.get("redirect_aid").is_some_and(|v|!v.is_null()) {
            let id=upstream::text(&data["redirect_aid"]);let album=client.album(&id).await?;
            return Ok(json!({"results":[{"id":id,"title":album["name"]}],"current_page":page,"has_next_page":false}));
        }
        Ok(upstream::page(data,page))
    }).await?;
    logging::detail(
        json!({"page":page,"results":data["results"].as_array().map_or(0,Vec::len),"has_next_page":data["has_next_page"]}),
    );
    Ok(Json(json!({"success":true,"message":"Search successful","data":data})).into_response())
}
async fn categories(
    State(state): State<Arc<Service>>,
    Query(params): Query<Params>,
) -> Result<Response> {
    let page = page(&params)?;
    let get = |key: &str, default: &str| {
        params
            .get(key)
            .map(|s| s.to_lowercase())
            .unwrap_or_else(|| default.into())
    };
    let time = match get("time", "all").as_str() {
        "today" | "t" => "t",
        "week" | "w" => "w",
        "month" | "m" => "m",
        _ => "a",
    }
    .to_string();
    let cat = get("category", "all");
    let category = match cat.as_str() {
        "doujin" | "single" | "short" | "another" | "hanman" | "meiman" | "english_site" => cat,
        "cosplay" | "doujin_cosplay" => "doujin_cosplay".into(),
        "3d" => "3D".into(),
        _ => "0".into(),
    };
    let order = match get("order_by", "latest").as_str() {
        "view" => "mv",
        "picture" => "mp",
        "like" => "tf",
        "month_rank" => "mv_m",
        "week_rank" => "mv_w",
        "day_rank" => "mv_t",
        _ => "mr",
    }
    .to_string();
    let data = state
        .metadata(
            format!("categories:{page}:{time}:{category}:{order}"),
            move |client| async move {
                let sort = if time == "a" {
                    order.clone()
                } else {
                    format!("{order}_{time}")
                };
                let data = client
                    .api(
                        "/categories/filter",
                        vec![
                            ("page".into(), page.to_string()),
                            ("order".into(), "".into()),
                            ("c".into(), category.clone()),
                            ("o".into(), sort),
                        ],
                    )
                    .await?;
                let mut data = upstream::page(data, page);
                data["params_used"] = json!({"time":time,"category":category,"order_by":order});
                Ok(data)
            },
        )
        .await?;
    logging::detail(
        json!({"page":page,"results":data["results"].as_array().map_or(0,Vec::len),"has_next_page":data["has_next_page"],"category":data["params_used"]["category"],"time":data["params_used"]["time"],"order_by":data["params_used"]["order_by"]}),
    );
    Ok(
        Json(json!({"success":true,"message":"Categories retrieved successfully","data":data}))
            .into_response(),
    )
}
