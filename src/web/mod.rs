//! Loopback browser explorer. Binds to 127.0.0.1 only.
//!
//! All engine queries and SQLite session operations run inside
//! `tokio::task::spawn_blocking` against a writer-fair `SharedEngine`
//! (`Arc<parking_lot::RwLock<Engine>>`), keeping the async runtime non-blocking
//! and avoiding writer starvation under concurrent query load.

use crate::contract::{self, BudgetMode, MarkdownOpts};
use crate::engine::{Engine, PageQuery};
use crate::follow;
use crate::session::SessionStore;
use crate::sources;
use crate::{shared_engine, SharedEngine};
use anyhow::Result;
use axum::extract::{Path, Query, State};
use axum::http::{header, Request, StatusCode};
use axum::middleware::{self, Next};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use rust_embed::RustEmbed;
use serde::Deserialize;
use serde_json::json;
use std::convert::Infallible;
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast;

#[derive(RustEmbed)]
#[folder = "src/web/static"]
struct Asset;

#[derive(Clone)]
pub struct AppState {
    pub engine: SharedEngine,
    pub session: Arc<SessionStore>,
    pub tx: broadcast::Sender<String>,
    pub token: String,
    pub port: u16,
    pub redact_markdown: bool,
    pub enable_mcp: bool,
}

pub struct ServeOpts {
    pub port: u16,
    pub db_path: PathBuf,
    pub follow_files: Vec<PathBuf>,
    pub follow_sessions: Vec<(u32, PathBuf)>,
    pub follow_stdin: bool,
    pub ssh: Vec<String>,
    pub docker: Vec<String>,
    pub journald: Vec<String>,
    pub remote_lines: usize,
    pub redact_markdown: bool,
    pub enable_mcp: bool,
}

pub fn router(state: AppState) -> Router {
    let mut app = Router::new()
        .route("/", get(index_html))
        .route("/app.js", get(app_js))
        .route("/app.css", get(app_css))
        .route("/favicon.ico", get(favicon))
        .route("/api/summary", get(summary))
        .route("/api/query", get(query_events))
        .route("/api/patterns", get(patterns))
        .route("/api/facets", get(facets))
        .route("/api/context", get(context))
        .route("/api/histogram", get(histogram))
        .route("/api/trace", get(trace))
        .route("/api/stream", get(stream))
        .route("/api/bookmarks", get(list_bookmarks).post(add_bookmark))
        .route(
            "/api/bookmarks/{id}",
            axum::routing::delete(delete_bookmark),
        )
        .route("/api/views", get(list_views).post(add_view))
        .route("/api/markdown", get(markdown));
    if state.enable_mcp {
        let mcp_svc =
            crate::mcp::http_service(state.engine.clone(), state.redact_markdown, state.port);
        app = app.nest_service("/mcp", mcp_svc);
    }
    app.layer(middleware::from_fn_with_state(state.clone(), gate))
        .with_state(state)
}

pub async fn serve(engine: Engine, opts: ServeOpts) -> Result<()> {
    let (tx, _rx) = broadcast::channel(1024);
    let engine = shared_engine(engine);
    for path in opts.follow_files {
        tokio::spawn(follow::follow_path(engine.clone(), path, tx.clone()));
    }
    for (file_id, dir) in opts.follow_sessions {
        tokio::spawn(follow::follow_session(
            engine.clone(),
            file_id,
            dir,
            tx.clone(),
        ));
    }
    if opts.follow_stdin {
        tokio::spawn(follow::follow_stdin(engine.clone(), tx.clone()));
    }
    for spec in opts.ssh {
        let origin = match follow::ssh_origin(&spec) {
            Ok(origin) => origin,
            Err(err) => {
                eprintln!("logfog: {err:#}");
                continue;
            }
        };
        let args = match ssh_follow_args(&spec) {
            Ok(args) => args,
            Err(err) => {
                eprintln!("logfog: {err:#}");
                continue;
            }
        };
        tokio::spawn(follow::follow_command(
            engine.clone(),
            "ssh",
            args,
            origin,
            tx.clone(),
        ));
    }
    for container in opts.docker {
        let args = match sources::docker_follow_args(&container, opts.remote_lines) {
            Ok(args) => args,
            Err(err) => {
                eprintln!("logfog: {err:#}");
                continue;
            }
        };
        tokio::spawn(follow::follow_command(
            engine.clone(),
            "docker",
            args,
            follow::docker_origin(&container),
            tx.clone(),
        ));
    }
    for unit in opts.journald {
        let args = match sources::journal_follow_args(&unit, opts.remote_lines) {
            Ok(args) => args,
            Err(err) => {
                eprintln!("logfog: {err:#}");
                continue;
            }
        };
        tokio::spawn(follow::follow_command(
            engine.clone(),
            "journalctl",
            args,
            follow::journal_origin(&unit),
            tx.clone(),
        ));
    }
    let session = Arc::new(SessionStore::open(&opts.db_path)?);
    let token = random_token()?;
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, opts.port)).await?;
    let addr = listener.local_addr()?;
    let state = AppState {
        engine,
        session,
        tx,
        token: token.clone(),
        port: addr.port(),
        redact_markdown: opts.redact_markdown,
        enable_mcp: opts.enable_mcp,
    };
    let app = router(state);
    eprintln!("LogFog explorer at http://{addr}/?token={token}");
    if opts.enable_mcp {
        eprintln!(
            "LogFog MCP (Streamable HTTP) at http://{addr}/mcp (header: x-logfog-token: {token})"
        );
    }
    axum::serve(listener, app).await?;
    Ok(())
}

fn ssh_follow_args(spec: &str) -> Result<Vec<String>> {
    sources::ssh_args(spec, true)
}

fn asset_response(path: &str) -> Response {
    match Asset::get(path) {
        Some(content) => {
            let mime = match path.rsplit('.').next() {
                Some("css") => "text/css; charset=utf-8",
                Some("js") => "text/javascript; charset=utf-8",
                Some("html") => "text/html; charset=utf-8",
                Some("svg") => "image/svg+xml",
                _ => "application/octet-stream",
            };
            ([(header::CONTENT_TYPE, mime)], content.data.into_owned()).into_response()
        }
        None => (StatusCode::NOT_FOUND, "not found").into_response(),
    }
}

async fn index_html() -> Response {
    asset_response("index.html")
}
async fn app_js() -> Response {
    asset_response("app.js")
}
async fn app_css() -> Response {
    asset_response("app.css")
}
async fn favicon() -> StatusCode {
    StatusCode::NO_CONTENT
}

#[derive(Deserialize)]
struct QArgs {
    #[serde(default)]
    q: String,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    offset: Option<usize>,
    from_ns: Option<i64>,
    to_ns: Option<i64>,
    sort: Option<String>,
    buckets: Option<usize>,
    id: Option<u32>,
    file_id: Option<u32>,
    offset_bytes: Option<u64>,
    line: Option<u32>,
    n: Option<u32>,
}

async fn markdown(State(st): State<AppState>, Query(args): Query<QArgs>) -> Response {
    let Some(id) = args.id else {
        return bad(anyhow::anyhow!("id is required"));
    };
    let engine = st.engine.clone();
    let lines = args.n.unwrap_or(20);
    let redact = st.redact_markdown;
    match run_blocking(move || {
        let eng = engine.read();
        contract::build_markdown(
            &eng,
            MarkdownOpts {
                id: Some(id),
                file_id: None,
                offset: None,
                line: None,
                lines,
                budget: None,
                mode: BudgetMode::Text,
                redact,
            },
        )
    })
    .await
    {
        Ok(out) => (
            [(header::CONTENT_TYPE, "text/markdown; charset=utf-8")],
            out.text,
        )
            .into_response(),
        Err(err) => bad(err),
    }
}

async fn summary(State(st): State<AppState>, Query(args): Query<QArgs>) -> Response {
    let engine = st.engine.clone();
    let q = args.q;
    match run_blocking(move || {
        let eng = engine.read();
        eng.summary(&q)
    })
    .await
    {
        Ok(summary) => Json(summary).into_response(),
        Err(err) => bad(err),
    }
}

async fn query_events(State(st): State<AppState>, Query(args): Query<QArgs>) -> Response {
    let engine = st.engine.clone();
    let q = args.q;
    let from_ns = args.from_ns;
    let to_ns = args.to_ns;
    let offset = args.offset.unwrap_or(0);
    let limit = args.limit.unwrap_or(200).min(5_000);
    match run_blocking(move || {
        let eng = engine.read();
        eng.query_page(PageQuery {
            query: &q,
            from_ns,
            to_ns,
            after: None,
            offset,
            limit,
            token_budget: None,
            dedup: false,
            newest_first: false,
        })
    })
    .await
    {
        Ok(page) => Json(page).into_response(),
        Err(err) => bad(err),
    }
}

async fn patterns(State(st): State<AppState>, Query(args): Query<QArgs>) -> Response {
    let engine = st.engine.clone();
    let q = args.q;
    let sort = args.sort.unwrap_or_else(|| "count".into());
    match run_blocking(move || {
        let eng = engine.read();
        eng.patterns(&q, &sort)
    })
    .await
    {
        Ok(rows) => Json(json!({ "patterns": rows })).into_response(),
        Err(err) => bad(err),
    }
}

async fn facets(State(st): State<AppState>, Query(args): Query<QArgs>) -> Response {
    let engine = st.engine.clone();
    let q = args.q;
    match run_blocking(move || {
        let eng = engine.read();
        eng.facets_for(&q, 12)
    })
    .await
    {
        Ok(facets) => Json(json!({ "facets": facets })).into_response(),
        Err(err) => bad(err),
    }
}

async fn histogram(State(st): State<AppState>, Query(args): Query<QArgs>) -> Response {
    let engine = st.engine.clone();
    let q = args.q;
    let buckets = args.buckets.unwrap_or(48);
    match run_blocking(move || {
        let eng = engine.read();
        eng.histogram(&q, buckets)
    })
    .await
    {
        Ok(hist) => Json(hist).into_response(),
        Err(err) => bad(err),
    }
}

async fn context(State(st): State<AppState>, Query(args): Query<QArgs>) -> Response {
    let engine = st.engine.clone();
    let id = args.id;
    let file_id = args.file_id;
    let offset = args.offset_bytes.or(args.offset.map(|n| n as u64));
    let line = args.line;
    let n = args.n.unwrap_or(20);
    match run_blocking(move || {
        let eng = engine.read();
        eng.context(id, file_id, offset, line, n)
    })
    .await
    {
        Ok(ctx) => Json(ctx).into_response(),
        Err(err) => bad(err),
    }
}

async fn trace(State(st): State<AppState>, Query(args): Query<TraceArgs>) -> Response {
    let engine = st.engine.clone();
    let id = args.id;
    let id_out = id.clone();
    match run_blocking(move || {
        let eng = engine.read();
        Ok(eng.trace(&id))
    })
    .await
    {
        Ok(events) => Json(json!({ "id": id_out, "events": events })).into_response(),
        Err(err) => bad(err),
    }
}

#[derive(Deserialize)]
struct TraceArgs {
    id: String,
}

async fn stream(
    State(st): State<AppState>,
) -> Sse<impl futures::Stream<Item = Result<Event, Infallible>>> {
    let rx = st.tx.subscribe();
    let stream = futures::stream::unfold(rx, |mut rx| async move {
        loop {
            match rx.recv().await {
                Ok(data) => return Some((Ok(Event::default().data(data)), rx)),
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => return None,
            }
        }
    });
    Sse::new(stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
}

#[derive(Deserialize)]
struct BookmarkIn {
    label: String,
    query: String,
}

async fn list_bookmarks(State(st): State<AppState>) -> Response {
    let session = st.session.clone();
    match run_blocking(move || session.list_bookmarks()).await {
        Ok(rows) => Json(rows).into_response(),
        Err(err) => bad(err),
    }
}

async fn add_bookmark(State(st): State<AppState>, Json(body): Json<BookmarkIn>) -> Response {
    let session = st.session.clone();
    match run_blocking(move || session.add_bookmark(&body.label, &body.query)).await {
        Ok(row) => (StatusCode::CREATED, Json(row)).into_response(),
        Err(err) => bad(err),
    }
}

async fn delete_bookmark(State(st): State<AppState>, Path(id): Path<i64>) -> Response {
    let session = st.session.clone();
    match run_blocking(move || session.delete_bookmark(id)).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(err) => bad(err),
    }
}

#[derive(Deserialize)]
struct ViewIn {
    name: String,
    query: String,
}

async fn list_views(State(st): State<AppState>) -> Response {
    let session = st.session.clone();
    match run_blocking(move || session.list_views()).await {
        Ok(rows) => Json(rows).into_response(),
        Err(err) => bad(err),
    }
}

async fn add_view(State(st): State<AppState>, Json(body): Json<ViewIn>) -> Response {
    let session = st.session.clone();
    match run_blocking(move || session.add_view(&body.name, &body.query)).await {
        Ok(row) => (StatusCode::CREATED, Json(row)).into_response(),
        Err(err) => bad(err),
    }
}

async fn run_blocking<T, F>(f: F) -> Result<T>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T> + Send + 'static,
{
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|err| anyhow::anyhow!("worker failed: {err}"))?
}

fn bad(err: anyhow::Error) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({ "error": err.to_string() })),
    )
        .into_response()
}

async fn gate(State(st): State<AppState>, req: Request<axum::body::Body>, next: Next) -> Response {
    let host = req
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if !host_ok(host, st.port) {
        return (StatusCode::FORBIDDEN, "host not allowed").into_response();
    }
    if let Some(origin) = req
        .headers()
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
    {
        if !origin_ok(origin, st.port) {
            return (StatusCode::FORBIDDEN, "origin not allowed").into_response();
        }
    }
    if token_from(&req).as_deref() != Some(st.token.as_str()) {
        return (StatusCode::UNAUTHORIZED, "token required").into_response();
    }
    let stamp = req.uri().query().is_some_and(|q| q.contains("token="));
    let token = st.token.clone();
    let mut res = next.run(req).await;
    if stamp {
        let value = format!("logfog_token={token}; Path=/; HttpOnly; SameSite=Strict");
        if let Ok(parsed) = header::HeaderValue::from_str(&value) {
            res.headers_mut().insert(header::SET_COOKIE, parsed);
        }
    }
    res
}

fn host_ok(host: &str, port: u16) -> bool {
    host == format!("127.0.0.1:{port}")
        || host == format!("localhost:{port}")
        || host == format!("[::1]:{port}")
}

fn origin_ok(origin: &str, port: u16) -> bool {
    origin == format!("http://127.0.0.1:{port}")
        || origin == format!("http://localhost:{port}")
        || origin == format!("http://[::1]:{port}")
}

fn token_from(req: &Request<axum::body::Body>) -> Option<String> {
    if let Some(value) = req
        .headers()
        .get("x-logfog-token")
        .and_then(|v| v.to_str().ok())
    {
        return Some(value.to_string());
    }
    if let Some(auth) = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    {
        if let Some(bearer) = auth
            .strip_prefix("Bearer ")
            .or_else(|| auth.strip_prefix("bearer "))
        {
            return Some(bearer.trim().to_string());
        }
    }
    if let Some(cookie) = req
        .headers()
        .get(header::COOKIE)
        .and_then(|v| v.to_str().ok())
    {
        for part in cookie.split(';') {
            if let Some(value) = part.trim().strip_prefix("logfog_token=") {
                return Some(value.to_string());
            }
        }
    }
    req.uri().query().and_then(|query| {
        query
            .split('&')
            .find_map(|pair| pair.strip_prefix("token=").map(str::to_string))
    })
}

pub fn random_token() -> Result<String> {
    let mut buf = [0u8; 16];
    getrandom::fill(&mut buf).map_err(|err| anyhow::anyhow!("os randomness failed: {err}"))?;
    Ok(buf.iter().map(|byte| format!("{byte:02x}")).collect())
}
