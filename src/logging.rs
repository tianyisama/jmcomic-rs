use axum::{
    body::{Body, Bytes},
    extract::Request,
    middleware::Next,
    response::Response,
};
use http_body::{Body as HttpBody, Frame, SizeHint};
use regex::Regex;
use serde_json::{Map, Value, json};
use std::{
    fmt,
    future::Future,
    io::IsTerminal,
    pin::Pin,
    sync::{
        Arc, LazyLock, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    task::{Context, Poll},
    time::Instant,
};
use time::{OffsetDateTime, UtcOffset, macros::format_description};
use tracing::{
    Event, Level, Subscriber,
    field::{Field, Visit},
};
use tracing_subscriber::{
    EnvFilter,
    fmt::{FmtContext, FormatEvent, FormatFields, format::Writer},
    registry::LookupSpan,
};

static SEQUENCE: AtomicU64 = AtomicU64::new(1);
static SENSITIVE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)(\b(?:password|passwd|authorization|cookies?|tokenparam|token|avs|secret|api_key|access_token)\b["']?\s*[:=]\s*)(?:\{[^}]*\}|\[[^\]]*\]|"[^"]*"|'[^']*'|[^\s,;}\]&]+)"#).unwrap()
});
static CREDENTIALS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)(https?://)[^/\s@]+@").unwrap());
static BEARER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\bBearer\s+[a-z0-9._~+/=-]+").unwrap());
const ORDER: &[&str] = &[
    "method",
    "path",
    "status",
    "duration_ms",
    "ready_ms",
    "bytes",
    "query",
    "page",
    "album",
    "cover",
    "randomize",
    "encrypted",
    "cache",
    "results",
    "tags",
    "has_next_page",
    "task",
    "job",
    "pages",
    "images",
    "pdf_path",
    "outcome",
    "error_type",
    "error",
];

tokio::task_local! { static REQUEST_LOG:Arc<RequestLog>; }
pub struct RequestLog {
    id: String,
    method: String,
    path: String,
    operation: &'static str,
    started: Instant,
    fields: Mutex<Map<String, Value>>,
}
pub fn context() -> Option<Arc<RequestLog>> {
    REQUEST_LOG.try_with(Arc::clone).ok()
}
pub fn detail(fields: Value) {
    if let (Some(context), Value::Object(fields)) = (context(), fields) {
        context
            .fields
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .extend(fields);
    }
}
pub async fn scope<F: Future>(context: Option<Arc<RequestLog>>, future: F) -> F::Output {
    match context {
        Some(context) => REQUEST_LOG.scope(context, future).await,
        None => future.await,
    }
}
pub fn spawn_blocking<F, T>(work: F) -> tokio::task::JoinHandle<T>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    let context = context();
    tokio::task::spawn_blocking(move || match context {
        Some(context) => REQUEST_LOG.sync_scope(context, work),
        None => work(),
    })
}
pub fn info(event: &str, message: &str, fields: Value) {
    emit(Level::INFO, event, message, fields, None)
}
pub fn debug(event: &str, message: &str, fields: Value) {
    emit(Level::DEBUG, event, message, fields, None)
}
pub fn error(event: &str, message: &str, fields: Value) {
    emit(Level::ERROR, event, message, fields, None)
}
fn emit(level: Level, event: &str, message: &str, fields: Value, request_id: Option<&str>) {
    let request_id = request_id.unwrap_or("");
    match level {
        Level::ERROR => tracing::error!(event,request_id,fields=%fields,"{message}"),
        Level::WARN => tracing::warn!(event,request_id,fields=%fields,"{message}"),
        Level::INFO => tracing::info!(event,request_id,fields=%fields,"{message}"),
        _ => tracing::debug!(event,request_id,fields=%fields,"{message}"),
    }
}

fn clean_text(text: &str) -> String {
    let text = CREDENTIALS.replace_all(text, "${1}[redacted]@");
    let text = BEARER.replace_all(&text, "Bearer [redacted]");
    let text = SENSITIVE.replace_all(&text, "${1}[redacted]");
    let mut result = String::new();
    for (index, ch) in text.chars().enumerate() {
        if index >= 512 {
            result.push('…');
            break;
        }
        match ch {
            '\n' => result.push_str(r"\n"),
            '\r' => result.push_str(r"\r"),
            '\t' => result.push_str(r"\t"),
            c if c.is_control() => {
                use std::fmt::Write;
                let _ = write!(result, "\\u{:04x}", c as u32);
            }
            c => result.push(c),
        }
    }
    result
}
fn clean(value: Value) -> Value {
    match value {
        Value::String(s) => Value::String(clean_text(&s)),
        Value::Array(values) => Value::Array(values.into_iter().take(30).map(clean).collect()),
        Value::Object(fields) => Value::Object(
            fields
                .into_iter()
                .map(|(key, value)| {
                    let value = if matches!(
                        key.to_lowercase().as_str(),
                        "password"
                            | "passwd"
                            | "authorization"
                            | "cookie"
                            | "cookies"
                            | "token"
                            | "tokenparam"
                            | "avs"
                            | "secret"
                            | "api_key"
                            | "access_token"
                    ) {
                        json!("[redacted]")
                    } else {
                        clean(value)
                    };
                    (key, value)
                })
                .collect(),
        ),
        value => value,
    }
}
#[derive(Default)]
struct Fields(Map<String, Value>);
impl Visit for Fields {
    fn record_str(&mut self, field: &Field, value: &str) {
        self.0.insert(field.name().into(), json!(value));
    }
    fn record_i64(&mut self, field: &Field, value: i64) {
        self.0.insert(field.name().into(), json!(value));
    }
    fn record_u64(&mut self, field: &Field, value: u64) {
        self.0.insert(field.name().into(), json!(value));
    }
    fn record_bool(&mut self, field: &Field, value: bool) {
        self.0.insert(field.name().into(), json!(value));
    }
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        self.0
            .insert(field.name().into(), json!(format!("{value:?}")));
    }
}
struct LogFormat {
    json: bool,
    offset: UtcOffset,
}
impl<S, N> FormatEvent<S, N> for LogFormat
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
{
    fn format_event(
        &self,
        _ctx: &FmtContext<'_, S, N>,
        mut writer: Writer<'_>,
        event: &Event<'_>,
    ) -> fmt::Result {
        let mut fields = Fields::default();
        event.record(&mut fields);
        let message = fields
            .0
            .remove("message")
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_default();
        let category = fields
            .0
            .remove("event")
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_else(|| {
                let target = event.metadata().target();
                if target.ends_with("upstream") {
                    "UPSTREAM"
                } else if target.ends_with("service") || target.ends_with("pdf") {
                    "PDF"
                } else if target.ends_with("coordinator") {
                    "QUEUE"
                } else {
                    "SERVER"
                }
                .into()
            });
        let request_id = fields
            .0
            .remove("request_id")
            .and_then(|v| v.as_str().filter(|v| !v.is_empty()).map(str::to_owned))
            .or_else(|| context().map(|ctx| ctx.id.clone()));
        if let Some(Value::String(data)) = fields.0.remove("fields") {
            if let Ok(Value::Object(data)) = serde_json::from_str(&data) {
                fields.0.extend(data);
            }
        }
        let fields = clean(Value::Object(fields.0));
        let message = clean_text(&message);
        let level = event.metadata().level();
        let now = OffsetDateTime::now_utc().to_offset(self.offset);
        if self.json {
            let timestamp=now.format(format_description!("[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3][offset_hour sign:mandatory]:[offset_minute]")).map_err(|_|fmt::Error)?;
            return writeln!(
                writer,
                "{}",
                json!({"time":timestamp,"engine":"rust","level":level.as_str(),"event":category,"request_id":request_id,"message":message,"fields":fields})
            );
        }
        let timestamp = now
            .format(format_description!(
                "[year]-[month]-[day] [hour]:[minute]:[second].[subsecond digits:3]"
            ))
            .map_err(|_| fmt::Error)?;
        if writer.has_ansi_escapes() {
            let color = match *level {
                Level::ERROR => 31,
                Level::WARN => 33,
                Level::INFO => 32,
                _ => 36,
            };
            write!(
                writer,
                "\x1b[90m{timestamp}\x1b[0m \x1b[{color}m{:<5}\x1b[0m",
                level.as_str()
            )?;
        } else {
            write!(writer, "{timestamp} {:<5}", level.as_str())?;
        }
        write!(
            writer,
            " {:<8} [{:9}] {message}",
            category,
            request_id.as_deref().unwrap_or("-")
        )?;
        if let Value::Object(mut fields) = fields {
            if category == "HTTP" {
                let method = fields.remove("method").unwrap_or(Value::Null);
                let path = fields.remove("path").unwrap_or(Value::Null);
                let status = fields.remove("status").unwrap_or(Value::Null);
                let duration = fields
                    .remove("duration_ms")
                    .and_then(|v| v.as_f64())
                    .unwrap_or(0.0);
                write!(
                    writer,
                    " | {} {} → {} {duration:.2}ms",
                    method.as_str().unwrap_or(""),
                    path.as_str().unwrap_or(""),
                    if status.is_null() {
                        "-".into()
                    } else {
                        status.to_string()
                    }
                )?;
                if !path
                    .as_str()
                    .is_some_and(|path| path.starts_with("/get_pdf/"))
                {
                    fields.remove("bytes");
                    fields.remove("ready_ms");
                }
                if fields.get("outcome") == Some(&json!("complete")) {
                    fields.remove("outcome");
                }
            }
            let keys = ORDER
                .iter()
                .filter(|key| fields.contains_key(**key))
                .map(|s| s.to_string())
                .chain(
                    fields
                        .keys()
                        .filter(|key| !ORDER.contains(&key.as_str()))
                        .cloned(),
                );
            let mut first = true;
            for key in keys {
                write!(
                    writer,
                    "{}{}={}",
                    if first { " | " } else { " " },
                    key,
                    display_value(&key, &fields[&key])
                )?;
                first = false;
            }
        }
        writeln!(writer)
    }
}
fn display_value(key: &str, value: &Value) -> String {
    if let Some(text) = value.as_str() {
        if key != "query"
            && !text.is_empty()
            && !text
                .chars()
                .any(|ch| ch.is_whitespace() || "\"=|".contains(ch))
        {
            return text.into();
        }
    }
    value.to_string()
}
pub fn configure() -> anyhow::Result<()> {
    let level = std::env::var("JM_LOG_LEVEL")
        .unwrap_or_else(|_| "INFO".into())
        .to_lowercase();
    let level = if level == "warning" {
        "warn"
    } else {
        level.as_str()
    };
    let filter = EnvFilter::try_new(format!("warn,jmapi_rust={level}"))
        .unwrap_or_else(|_| EnvFilter::new("warn,jmapi_rust=info"));
    let json = std::env::var("JM_LOG_FORMAT").is_ok_and(|v| v.eq_ignore_ascii_case("json"));
    let mode = std::env::var("JM_LOG_COLOR")
        .unwrap_or_else(|_| "auto".into())
        .to_lowercase();
    let color = !json
        && std::env::var_os("NO_COLOR").is_none()
        && (mode == "always" || mode == "auto" && std::io::stdout().is_terminal());
    #[cfg(windows)]
    if color && std::io::stdout().is_terminal() {
        let _ = nu_ansi_term::enable_ansi_support();
    }
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(color)
        .event_format(LogFormat {
            json,
            offset: UtcOffset::current_local_offset().unwrap_or(UtcOffset::UTC),
        })
        .with_writer(std::io::stdout)
        .try_init()
        .map_err(|e| anyhow::anyhow!(e.to_string()))?;
    Ok(())
}

fn operation(path: &str) -> &'static str {
    if path == "/search" {
        "搜索"
    } else if path == "/categories" {
        "分类"
    } else if path.starts_with("/album/") {
        "详情/标签"
    } else if path.starts_with("/get_pdf_path/") {
        "PDF 路径"
    } else if path.starts_with("/get_pdf/") {
        "PDF 传输"
    } else if path == "/health" {
        "健康检查"
    } else {
        "HTTP 请求"
    }
}
fn milliseconds(start: Instant) -> f64 {
    (start.elapsed().as_secs_f64() * 100_000.0).round() / 100.0
}
struct Completion {
    log: Arc<RequestLog>,
    status: Option<u16>,
    ready_ms: Option<f64>,
    bytes: u64,
    expected: Option<u64>,
    finished: bool,
}
impl Completion {
    fn finish(&mut self, outcome: &str) {
        if self.finished {
            return;
        }
        self.finished = true;
        let outcome =
            if outcome == "complete" && self.expected.is_some_and(|length| length != self.bytes) {
                "failed"
            } else {
                outcome
            };
        let mut fields = self
            .log
            .fields
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        fields.extend(json!({"method":self.log.method,"path":self.log.path,"status":self.status,"duration_ms":milliseconds(self.log.started),"ready_ms":self.ready_ms,"bytes":self.bytes,"outcome":outcome}).as_object().unwrap().clone());
        let failed = outcome == "failed" || self.status.is_some_and(|status| status >= 500);
        let warning = outcome == "cancelled" || self.status.is_some_and(|status| status >= 400);
        let level = if failed {
            Level::ERROR
        } else if warning {
            Level::WARN
        } else if self.log.path == "/health" {
            Level::DEBUG
        } else {
            Level::INFO
        };
        let ending = if outcome == "cancelled" {
            "取消"
        } else if failed || warning {
            "失败"
        } else {
            "完成"
        };
        emit(
            level,
            "HTTP",
            &format!("{}{ending}", self.log.operation),
            Value::Object(fields),
            Some(&self.log.id),
        );
    }
}
impl Drop for Completion {
    fn drop(&mut self) {
        self.finish("cancelled");
    }
}
struct LoggedBody {
    inner: Body,
    completion: Completion,
}
impl HttpBody for LoggedBody {
    type Data = Bytes;
    type Error = axum::Error;
    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        let this = self.get_mut();
        let result = Pin::new(&mut this.inner).poll_frame(cx);
        match &result {
            Poll::Ready(Some(Ok(frame))) => {
                if let Some(bytes) = frame.data_ref() {
                    this.completion.bytes += bytes.len() as u64;
                }
            }
            Poll::Ready(Some(Err(error))) => {
                this.completion
                    .log
                    .fields
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert("error".into(), json!(error.to_string()));
                this.completion.finish("failed");
            }
            Poll::Ready(None) => this.completion.finish("complete"),
            _ => {}
        }
        result
    }
    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }
    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}
impl Drop for LoggedBody {
    fn drop(&mut self) {
        if self.inner.is_end_stream() || self.completion.expected == Some(self.completion.bytes) {
            self.completion.finish("complete");
        }
    }
}
pub async fn request_log(request: Request, next: Next) -> Response {
    let path = request.uri().path().to_string();
    let mut fields = Map::new();
    for (key, value) in url::form_urlencoded::parse(request.uri().query().unwrap_or("").as_bytes())
    {
        if matches!(
            key.as_ref(),
            "query"
                | "page"
                | "time"
                | "category"
                | "order_by"
                | "Titletype"
                | "cover"
                | "randomize"
                | "pdf"
        ) {
            fields.insert(key.into_owned(), json!(value));
        }
    }
    let log = Arc::new(RequestLog {
        id: format!("r{:08x}", SEQUENCE.fetch_add(1, Ordering::Relaxed)),
        method: request.method().to_string(),
        operation: operation(&path),
        path,
        started: Instant::now(),
        fields: Mutex::new(fields),
    });
    let mut completion = Completion {
        log: log.clone(),
        status: None,
        ready_ms: None,
        bytes: 0,
        expected: None,
        finished: false,
    };
    let response = scope(Some(log.clone()), async move {
        debug(
            "HTTP",
            &format!("{}开始", log.operation),
            json!({"method":log.method,"path":log.path}),
        );
        next.run(request).await
    })
    .await;
    completion.status = Some(response.status().as_u16());
    completion.ready_ms = Some(milliseconds(completion.log.started));
    let (mut parts, body) = response.into_parts();
    parts
        .headers
        .insert("x-request-id", completion.log.id.parse().unwrap());
    if body.is_end_stream()
        || completion.log.method == "HEAD"
        || matches!(parts.status.as_u16(), 204 | 304)
    {
        completion.finish("complete");
        return Response::from_parts(parts, body);
    }
    completion.expected = parts
        .headers
        .get("content-length")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse().ok())
        .or_else(|| body.size_hint().exact());
    Response::from_parts(
        parts,
        Body::new(LoggedBody {
            inner: body,
            completion,
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::StreamExt;
    use std::io::Write;
    #[test]
    fn secrets_and_control_characters_are_removed() {
        let value=clean(json!({"token":"hidden","error":"Authorization: Bearer hidden-key\nCookie={'AVS':'private'} https://user:pass@host/\u{1b}[31m"})).to_string();
        for secret in ["hidden", "hidden-key", "private", "user:pass"] {
            assert!(!value.contains(secret));
        }
        assert!(!value.contains('\u{1b}'));
    }

    #[derive(Clone, Default)]
    struct Buffer(Arc<Mutex<Vec<u8>>>);
    impl Write for Buffer {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Buffer {
        type Writer = Self;
        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    fn observe_body(expected: u64, fail: bool) -> Value {
        let buffer = Buffer::default();
        let subscriber = tracing_subscriber::fmt()
            .event_format(LogFormat {
                json: true,
                offset: UtcOffset::UTC,
            })
            .with_writer(buffer.clone())
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            let log = Arc::new(RequestLog {
                id: "r00000001".into(),
                method: "GET".into(),
                path: "/get_pdf/123".into(),
                operation: "PDF 传输",
                started: Instant::now(),
                fields: Mutex::new(Map::new()),
            });
            let items = if fail {
                vec![
                    Ok(Bytes::from_static(b"abc")),
                    Err(std::io::Error::other("read failed")),
                ]
            } else {
                vec![Ok(Bytes::from_static(b"abc"))]
            };
            let inner = Body::from_stream(
                futures_util::stream::iter(items).chain(futures_util::stream::pending()),
            );
            let mut body = LoggedBody {
                inner,
                completion: Completion {
                    log,
                    status: Some(200),
                    ready_ms: Some(0.0),
                    bytes: 0,
                    expected: Some(expected),
                    finished: false,
                },
            };
            let waker = futures_util::task::noop_waker();
            let mut context = Context::from_waker(&waker);
            assert!(matches!(
                Pin::new(&mut body).poll_frame(&mut context),
                Poll::Ready(Some(Ok(_)))
            ));
            if fail {
                assert!(matches!(
                    Pin::new(&mut body).poll_frame(&mut context),
                    Poll::Ready(Some(Err(_)))
                ));
            }
            drop(body);
        });
        let bytes = buffer.0.lock().unwrap();
        let output = String::from_utf8_lossy(&bytes);
        let lines = output.lines().collect::<Vec<_>>();
        assert_eq!(lines.len(), 1);
        serde_json::from_str(lines[0]).unwrap()
    }

    #[test]
    fn bodies_log_completion_cancellation_and_errors_once() {
        let complete = observe_body(3, false);
        assert_eq!(complete["fields"]["outcome"], "complete");
        assert_eq!(complete["fields"]["bytes"], 3);
        let cancelled = observe_body(10, false);
        assert_eq!(cancelled["fields"]["outcome"], "cancelled");
        let failed = observe_body(10, true);
        assert_eq!(failed["fields"]["outcome"], "failed");
        assert_eq!(failed["level"], "ERROR");
    }
}
