use crate::{
    engine::{Engine, account_key},
    error::{AppError, Result},
    models::{Resource, Subscription, valid_cid, valid_media_type},
};
use argon2::{
    Argon2,
    password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString},
};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::sync::{Arc, OnceLock};
use tower_http::{compression::CompressionLayer, trace::TraceLayer};

type App = Arc<Engine>;
pub fn router(engine: App) -> Router {
    let protected = Router::new()
        .route("/api/dashboard", get(dashboard))
        .route("/api/settings", get(settings).put(save_settings))
        .route("/api/accounts/re0/status", get(re0_status))
        .route("/api/accounts/re0/authorize", post(authorize))
        .route("/api/accounts/checkin", post(checkin))
        .route("/api/accounts/115/cookie-status", get(cookie_status).post(cookie_check))
        .route("/api/login/115/apps", get(qr115_apps))
        .route("/api/login/115/start", post(qr115_start))
        .route("/api/login/115/status", get(qr115_status))
        .route("/api/login/re0/start", post(re0_qr_start))
        .route("/api/login/re0/status", get(re0_qr_status))
        .route(
            "/api/subscriptions",
            get(subscriptions).post(save_subscription),
        )
        .route(
            "/api/subscriptions/{id}",
            post(update_subscription).delete(delete_subscription),
        )
        .route("/api/subscriptions/{id}/run", post(run_subscription))
        .route("/api/jobs/{id}/retry", post(retry_job))
        .route(
            "/api/machine-token",
            get(token_info).post(token_rotate).delete(token_revoke),
        )
        .route("/api/auth/logout", post(logout))
        .route_layer(middleware::from_fn_with_state(engine.clone(), require_auth));
    // Routes Hermes may call with `Authorization: Bearer <machine token>` (or a browser session).
    let machine = Router::new()
        .route("/api/resources/search", post(search))
        .route("/api/jobs", get(jobs).post(enqueue))
        .route("/api/jobs/{id}", get(job))
        .route_layer(middleware::from_fn_with_state(engine.clone(), require_auth_or_token));
    Router::new()
        .merge(protected)
        .merge(machine)
        .route("/", get(index_html))
        .route("/app.js", get(app_js))
        .route("/style.css", get(style_css))
        .route(
            "/health",
            get(|| async { Json(json!({"status":"ok","version":env!("CARGO_PKG_VERSION")})) }),
        )
        .route("/api/auth/status", get(auth_status))
        .route("/api/auth/setup", post(setup))
        .route("/api/auth/login", post(login))
        .layer(middleware::from_fn(headers_and_csrf))
        .layer(DefaultBodyLimit::max(32 * 1024))
        .layer(CompressionLayer::new())
        .layer(TraceLayer::new_for_http())
        .with_state(engine)
}
fn etag_matches(headers: &HeaderMap, etag: &str) -> bool {
    headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|raw| raw.split(',').any(|part| part.trim() == etag))
}
fn static_asset(
    headers: &HeaderMap,
    content_type: &'static str,
    body: &'static str,
    etag_cell: &OnceLock<String>,
) -> Response {
    let etag = etag_cell.get_or_init(|| {
        let digest = Sha256::digest(body.as_bytes());
        format!("\"{}\"", hex::encode(&digest[..8]))
    });
    if etag_matches(headers, etag) {
        return (
            StatusCode::NOT_MODIFIED,
            [
                (header::ETAG, etag.as_str()),
                (header::CACHE_CONTROL, "private, no-cache"),
            ],
        )
            .into_response();
    }
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, content_type),
            (header::ETAG, etag.as_str()),
            (header::CACHE_CONTROL, "private, no-cache"),
        ],
        body,
    )
        .into_response()
}
async fn index_html(headers: HeaderMap) -> Response {
    static ETAG: OnceLock<String> = OnceLock::new();
    static_asset(
        &headers,
        "text/html; charset=utf-8",
        include_str!("../web/index.html"),
        &ETAG,
    )
}
async fn app_js(headers: HeaderMap) -> Response {
    static ETAG: OnceLock<String> = OnceLock::new();
    static_asset(
        &headers,
        "text/javascript; charset=utf-8",
        include_str!("../web/app.js"),
        &ETAG,
    )
}
async fn style_css(headers: HeaderMap) -> Response {
    static ETAG: OnceLock<String> = OnceLock::new();
    static_asset(
        &headers,
        "text/css; charset=utf-8",
        include_str!("../web/style.css"),
        &ETAG,
    )
}
fn bearer(headers: &HeaderMap) -> Option<&str> {
    headers
        .get("authorization")?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")
        .map(str::trim)
}
async fn headers_and_csrf(request: Request, next: Next) -> Response {
    // Bearer requests carry no ambient browser credential, so CSRF is not applicable to them —
    // but only on the machine routes, which then authenticate by token only.
    let bearer_exempt = bearer(request.headers()).is_some()
        && MACHINE_PATHS.contains(&request.uri().path());
    if !bearer_exempt
        && request.uri().path().starts_with("/api/")
        && !matches!(request.method().as_str(), "GET" | "HEAD" | "OPTIONS")
        && request
            .headers()
            .get("x-re0drive-request")
            .and_then(|v| v.to_str().ok())
            != Some("1")
    {
        return AppError {
            status: StatusCode::FORBIDDEN,
            message: "请求来源校验失败".into(),
        }
        .into_response();
    }
    let mut response = next.run(request).await;
    for (k, v) in [
        ("x-content-type-options", "nosniff"),
        ("referrer-policy", "no-referrer"),
        (
            "content-security-policy",
            "default-src 'self'; script-src 'self'; style-src 'self'; img-src 'self' data:; connect-src 'self'; base-uri 'none'; frame-ancestors 'none'; form-action 'self'",
        ),
    ] {
        response.headers_mut().insert(
            axum::http::header::HeaderName::from_static(k),
            HeaderValue::from_static(v),
        );
    }
    if !response.headers().contains_key(header::CACHE_CONTROL) {
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    response
}
const MACHINE_PATHS: &[&str] = &["/api/resources/search", "/api/jobs"];
fn session_token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get("cookie")?
        .to_str()
        .ok()?
        .split(';')
        .find_map(|s| s.trim().strip_prefix("re0drive_session="))
}
fn token_hash(s: &str) -> String {
    hex::encode(Sha256::digest(s.as_bytes()))
}
async fn require_auth(State(app): State<App>, request: Request, next: Next) -> Result<Response> {
    let token = session_token(request.headers()).ok_or_else(AppError::unauthorized)?;
    if token.len() != 64 || !app.store.valid_session(token_hash(token)).await? {
        return Err(AppError::unauthorized());
    }
    Ok(next.run(request).await)
}
async fn require_auth_or_token(
    State(app): State<App>,
    request: Request,
    next: Next,
) -> Result<Response> {
    if request.headers().contains_key("authorization") {
        // An Authorization header means token auth only; no fallback to cookies.
        let token = bearer(request.headers()).ok_or_else(AppError::unauthorized)?;
        if !valid_machine_token(token) || !app.store.check_api_token(token_hash(token)).await? {
            return Err(AppError::unauthorized());
        }
        return Ok(next.run(request).await);
    }
    require_auth(State(app), request, next).await
}
fn valid_machine_token(t: &str) -> bool {
    t.len() == 68
        && t.starts_with("r0d_")
        && t[4..].bytes().all(|b| b.is_ascii_hexdigit())
}
async fn token_info(State(app): State<App>) -> Result<Json<Value>> {
    Ok(Json(json!({"token":app.store.api_token_info().await?})))
}
/// Create or rotate the machine token. The plaintext is returned exactly once.
async fn token_rotate(State(app): State<App>) -> Result<Json<Value>> {
    let mut bytes = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    let token = format!("r0d_{}", hex::encode(bytes));
    let prefix = token[..10].to_string();
    app.store.set_api_token(token_hash(&token), prefix).await?;
    app.store.activity("security", "已生成新的机器令牌（旧令牌失效）").await?;
    Ok(Json(json!({
        "token": token,
        "info": app.store.api_token_info().await?,
        "notice": "令牌只显示这一次，请立即保存"
    })))
}
async fn token_revoke(State(app): State<App>) -> Result<Json<Value>> {
    app.store.delete_api_token().await?;
    app.store.activity("security", "已撤销机器令牌").await?;
    Ok(Json(json!({"ok":true})))
}
/// Job as exposed over the API: without internal account and receipt data.
#[derive(Serialize)]
struct PublicJob<'a> {
    id: &'a str,
    resource: &'a Resource,
    target_cid: &'a str,
    max_points: i64,
    subscription_id: &'a Option<String>,
    status: &'a str,
    message: &'a str,
    created_at: i64,
    updated_at: i64,
    mode: &'a str,
    incremental: bool,
    received: &'a [crate::models::ReceivedItem],
}
fn public_job(job: &crate::models::Job) -> PublicJob<'_> {
    PublicJob {
        id: &job.id,
        resource: &job.resource,
        target_cid: &job.target_cid,
        max_points: job.max_points,
        subscription_id: &job.subscription_id,
        status: &job.status,
        message: &job.message,
        created_at: job.created_at,
        updated_at: job.updated_at,
        mode: &job.mode,
        incremental: job.incremental,
        received: &job.received,
    }
}
fn public_jobs(jobs: &[crate::models::Job]) -> Vec<PublicJob<'_>> {
    jobs.iter().map(public_job).collect()
}
async fn job(State(app): State<App>, Path(id): Path<String>) -> Result<Json<Value>> {
    let job = app
        .store
        .job(id)
        .await?
        .ok_or_else(|| AppError {
            status: StatusCode::NOT_FOUND,
            message: "任务不存在".into(),
        })?;
    Ok(Json(json!({"job":public_job(&job)})))
}
async fn auth_status(State(app): State<App>, headers: HeaderMap) -> Result<Json<Value>> {
    let configured = app.store.admin().await?.is_some();
    let authenticated = if let Some(t) = session_token(&headers) {
        t.len() == 64 && app.store.valid_session(token_hash(t)).await?
    } else {
        false
    };
    Ok(Json(
        json!({"configured":configured,"authenticated":authenticated}),
    ))
}
#[derive(Deserialize)]
struct Login {
    username: String,
    password: String,
}
async fn password_hash(password: String) -> Result<String> {
    tokio::task::spawn_blocking(move || {
        let mut salt = [0u8; 16];
        rand::thread_rng().fill_bytes(&mut salt);
        let salt = SaltString::encode_b64(&salt).map_err(|_| AppError::bad("密码处理失败"))?;
        Argon2::default()
            .hash_password(password.as_bytes(), &salt)
            .map(|v| v.to_string())
            .map_err(|_| AppError::bad("密码处理失败"))
    })
    .await
    .map_err(|_| AppError::bad("密码处理失败"))?
}
fn validate_login(v: &Login) -> Result<()> {
    if v.username.trim().is_empty()
        || v.username.len() > 64
        || v.password.len() < 8
        || v.password.len() > 128
    {
        return Err(AppError::bad("用户名需为 1–64 字符，密码需为 8–128 字符"));
    }
    Ok(())
}
fn login_rate_limit() -> Result<()> {
    static ATTEMPTS: OnceLock<std::sync::Mutex<(i64, u32)>> = OnceLock::new();
    let mut value = ATTEMPTS
        .get_or_init(|| std::sync::Mutex::new((0, 0)))
        .lock()
        .expect("login limiter");
    if crate::store::now() - value.0 > 60 {
        *value = (crate::store::now(), 0);
    }
    value.1 += 1;
    if value.1 > 20 {
        return Err(AppError {
            status: StatusCode::TOO_MANY_REQUESTS,
            message: "登录尝试过多，请稍后重试".into(),
        });
    }
    Ok(())
}
async fn session_response(app: &App, headers: &HeaderMap) -> Result<Response> {
    let mut bytes = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut bytes);
    let token = hex::encode(bytes);
    app.store.add_session(token_hash(&token)).await?;
    let secure = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        == Some("https")
        || std::env::var("RE0DRIVE_COOKIE_SECURE").as_deref() == Ok("1");
    let cookie = format!(
        "re0drive_session={token}; Path=/; HttpOnly; SameSite=Strict; Max-Age=604800{}",
        if secure { "; Secure" } else { "" }
    );
    Ok(([("set-cookie", cookie)], Json(json!({"ok":true}))).into_response())
}
async fn setup(
    State(app): State<App>,
    headers: HeaderMap,
    Json(v): Json<Login>,
) -> Result<Response> {
    login_rate_limit()?;
    validate_login(&v)?;
    if app.store.admin().await?.is_some() {
        return Err(AppError::bad("管理员已创建，请登录"));
    }
    let hash = password_hash(v.password).await?;
    if !app
        .store
        .create_admin(v.username.trim().into(), hash)
        .await?
    {
        return Err(AppError::bad("管理员已创建，请登录"));
    }
    session_response(&app, &headers).await
}
async fn login(
    State(app): State<App>,
    headers: HeaderMap,
    Json(v): Json<Login>,
) -> Result<Response> {
    login_rate_limit()?;
    validate_login(&v)?;
    let Some((username, hash)) = app.store.admin().await? else {
        return Err(AppError::bad("请先创建管理员"));
    };
    let valid = tokio::task::spawn_blocking(move || {
        username == v.username
            && PasswordHash::new(&hash).is_ok_and(|hash| {
                Argon2::default()
                    .verify_password(v.password.as_bytes(), &hash)
                    .is_ok()
            })
    })
    .await
    .map_err(|_| AppError::bad("登录处理失败"))?;
    if !valid {
        return Err(AppError::unauthorized());
    }
    session_response(&app, &headers).await
}
async fn logout(State(app): State<App>, headers: HeaderMap) -> Result<Response> {
    if let Some(t) = session_token(&headers) {
        app.store.delete_session(token_hash(t)).await?;
    }
    Ok((
        [(
            "set-cookie",
            "re0drive_session=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0",
        )],
        Json(json!({"ok":true})),
    )
        .into_response())
}
async fn settings(State(app): State<App>) -> Result<Json<Value>> {
    Ok(Json(app.store.settings_arc().await?.public()))
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SettingsUpdate {
    mode: String,
    re0_base_url: String,
    install_id: String,
    default_target_cid: String,
    default_max_points: i64,
    checkin_enabled: bool,
    #[serde(default)]
    re0_shared_secret: String,
    #[serde(default)]
    tmdb_api_key: String,
    #[serde(default)]
    cookie_115: String,
    #[serde(default)]
    clear_re0_secret: bool,
    #[serde(default)]
    clear_tmdb_key: bool,
    #[serde(default)]
    clear_115_cookie: bool,
    #[serde(default)]
    cookie_check_enabled: bool,
    #[serde(default = "default_cookie_mins")]
    cookie_check_minutes: u32,
    #[serde(default)]
    tg_enabled: bool,
    #[serde(default)]
    tg_bot_token: String,
    #[serde(default)]
    tg_allowed_chats: String,
    #[serde(default)]
    clear_tg_token: bool,
}
fn default_cookie_mins() -> u32 { 360 }
async fn save_settings(
    State(app): State<App>,
    Json(v): Json<SettingsUpdate>,
) -> Result<Json<Value>> {
    if !matches!(v.mode.as_str(), "demo" | "gateway") {
        return Err(AppError::bad("连接模式无效"));
    }
    let parsed =
        url::Url::parse(v.re0_base_url.trim()).map_err(|_| AppError::bad("中转 API 地址无效"))?;
    if !matches!(parsed.scheme(), "https" | "http")
        || parsed.host_str().is_none()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err(AppError::bad("请填写不含账号、查询或片段的中转 API 地址"));
    }
    if !valid_cid(&v.default_target_cid)
        || !(0..=1000).contains(&v.default_max_points)
        || v.install_id.is_empty()
        || v.install_id.len() > 200
        || v.install_id.contains(['\r', '\n'])
        || v.cookie_115.contains(['\r', '\n'])
        || !(5..=1440).contains(&v.cookie_check_minutes)
        || v.tg_allowed_chats.len() > 500
        || v.tg_bot_token.contains(['\r', '\n'])
    {
        return Err(AppError::bad("目录、积分上限或账号配置无效"));
    }
    let _guard = app.config_lock.lock().await;
    let mut s = app.store.settings().await?;
    if s.mode != v.mode
        || s.install_id != v.install_id
        || s.re0_base_url != v.re0_base_url.trim().trim_end_matches('/')
    {
        s.last_checkin_day.clear();
    }
    s.mode = v.mode;
    s.re0_base_url = v.re0_base_url.trim().trim_end_matches('/').into();
    s.install_id = v.install_id;
    s.default_target_cid = v.default_target_cid;
    s.default_max_points = v.default_max_points;
    s.checkin_enabled = v.checkin_enabled;
    s.cookie_check_enabled = v.cookie_check_enabled;
    s.cookie_check_minutes = v.cookie_check_minutes;
    s.tg_enabled = v.tg_enabled;
    s.tg_allowed_chats = v
        .tg_allowed_chats
        .split([',', ' ', '\n'])
        .filter_map(|x| {
            let t = x.trim();
            if t.is_empty() { None } else { t.parse::<i64>().ok().map(|n| n.to_string()) }
        })
        .collect::<Vec<_>>()
        .join(",");
    for (target, value, clear) in [
        (
            &mut s.re0_shared_secret,
            v.re0_shared_secret,
            v.clear_re0_secret,
        ),
        (&mut s.tmdb_api_key, v.tmdb_api_key, v.clear_tmdb_key),
        (&mut s.tg_bot_token, v.tg_bot_token, v.clear_tg_token),
    ] {
        if clear {
            target.clear();
        } else if !value.trim().is_empty() {
            *target = value.trim().into();
        }
    }
    if v.clear_115_cookie {
        s.set_cookie_115(String::new());
    } else if !v.cookie_115.trim().is_empty() {
        s.set_cookie_115(v.cookie_115.trim().into());
    }
    app.store.save_settings(&s).await?;
    app.settings_changed.notify_waiters();
    app.wake.notify_one();
    app.store
        .activity("settings", "账号和默认规则已更新")
        .await?;
    Ok(Json(s.public()))
}
#[derive(Serialize)]
struct DashboardBody<'a> {
    settings: Value,
    subscriptions: &'a [Subscription],
    jobs: Vec<PublicJob<'a>>,
    activity: &'a [crate::models::Activity],
    stats: crate::store::JobStats,
}
async fn dashboard(State(app): State<App>, headers: HeaderMap) -> Result<Response> {
    let ver = app.store.dashboard_version();
    let etag = format!("W/\"{ver}\"");
    if etag_matches(&headers, &etag) {
        return Ok((StatusCode::NOT_MODIFIED, [(header::ETAG, etag)]).into_response());
    }
    let (rules, jobs, logs, stats) = app.store.dashboard_snapshot().await?;
    let s = app.store.settings_arc().await?;
    let body = DashboardBody {
        settings: s.public(),
        subscriptions: &rules,
        jobs: public_jobs(&jobs),
        activity: &logs,
        stats,
    };
    Ok((StatusCode::OK, [(header::ETAG, etag)], Json(body)).into_response())
}
#[derive(Deserialize)]
struct Search {
    #[serde(default)]
    query: String,
    media_type: String,
    /// Query only this TMDB id (no title search, no merging of other ids).
    #[serde(default, deserialize_with = "id_string")]
    tmdb_id: Option<String>,
}
fn id_string<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Option<String>, D::Error> {
    Ok(match Option::<Value>::deserialize(d)? {
        Some(Value::String(s)) if !s.trim().is_empty() => Some(s.trim().to_string()),
        Some(Value::Number(n)) => Some(n.to_string()),
        _ => None,
    })
}
async fn search(State(app): State<App>, Json(v): Json<Search>) -> Result<Json<Value>> {
    if (v.query.trim().is_empty() && v.tmdb_id.is_none())
        || v.query.len() > 300
        || !valid_media_type(&v.media_type)
    {
        return Err(AppError::bad("请填写片名或 TMDB ID，并选择电影/剧集"));
    }
    let s = app.store.settings_arc().await?;
    // Interactive search is never filtered by a points cap; the caller chooses the version.
    let resources = app
        .providers
        .search_with(&s, &v.query, v.tmdb_id.as_deref(), &v.media_type)
        .await?;
    Ok(Json(json!({"mode":s.mode,"total":resources.len(),"resources":resources})))
}
async fn re0_status(State(app): State<App>) -> Result<Json<Value>> {
    let s = app.store.settings_arc().await?;
    Ok(Json(app.providers.status(&s).await?))
}
async fn authorize(State(app): State<App>) -> Result<Json<Value>> {
    let s = app.store.settings_arc().await?;
    if s.mode == "demo" {
        return Err(AppError::bad("请切换到中转 API 模式并配置签名密钥"));
    }
    Ok(Json(json!({"url":app.providers.auth_url(&s)?})))
}
async fn checkin(State(app): State<App>) -> Result<Json<Value>> {
    Ok(Json(app.checkin().await?))
}
async fn cookie_status(State(app): State<App>) -> Result<Json<Value>> {
    let s = app.store.settings_arc().await?;
    Ok(Json(json!({
        "status": s.cookie_status,
        "checked_at": s.cookie_checked_at,
        "has_cookie": !s.cookie_115.is_empty(),
        "check_enabled": s.cookie_check_enabled,
        "check_minutes": s.cookie_check_minutes,
    })))
}
async fn cookie_check(State(app): State<App>) -> Result<Json<Value>> {
    // Force a probe now (bypass the interval).
    app.cookie_keepalive_force(true)
        .await
        .map_err(|e| AppError::upstream(e.to_string()))?;
    cookie_status(State(app)).await
}
async fn subscriptions(State(app): State<App>) -> Result<Json<Vec<Subscription>>> {
    Ok(Json(app.store.subscriptions().await?))
}
fn validate_rule(v: &Subscription) -> Result<()> {
    if v.name.trim().is_empty()
        || v.name.len() > 120
        || v.query.trim().is_empty()
        || v.query.len() > 300
        || !valid_media_type(&v.media_type)
        || !valid_cid(&v.target_cid)
        || !(0..=1000).contains(&v.max_points)
        || !(5..=1440).contains(&v.interval_minutes)
        || v.include_keywords.len() > 500
        || v.exclude_keywords.len() > 500
        || v.quality.len() > 80
    {
        return Err(AppError::bad(
            "请检查订阅名称、搜索条件、目录和检查间隔（5–1440 分钟）",
        ));
    }
    Ok(())
}
async fn save_subscription(
    State(app): State<App>,
    Json(mut v): Json<Subscription>,
) -> Result<Json<Subscription>> {
    validate_rule(&v)?;
    v.id = uuid::Uuid::new_v4().to_string();
    v.next_run = 0;
    v.last_run = None;
    v.last_result = "等待首次检查".into();
    v.candidates = vec![];
    app.store.save_subscription(&v).await?;
    app.wake.notify_one();
    Ok(Json(v))
}
async fn update_subscription(
    State(app): State<App>,
    Path(id): Path<String>,
    Json(mut v): Json<Subscription>,
) -> Result<Json<Subscription>> {
    validate_rule(&v)?;
    let old = app
        .store
        .subscription(&id)
        .await?
        .ok_or_else(|| AppError::bad("订阅不存在"))?;
    v.id = id;
    v.last_run = old.last_run;
    v.last_result = old.last_result;
    v.candidates = if v.query == old.query && v.media_type == old.media_type { old.candidates } else { vec![] };
    v.next_run = if v.query != old.query || v.enabled && !old.enabled {
        0
    } else {
        old.next_run
    };
    app.store.save_subscription(&v).await?;
    if v.enabled && v.next_run == 0 {
        app.wake.notify_one();
    }
    Ok(Json(v))
}
async fn delete_subscription(
    State(app): State<App>,
    Path(id): Path<String>,
) -> Result<Json<Value>> {
    app.store.delete_subscription(id).await?;
    Ok(Json(json!({"ok":true})))
}
async fn run_subscription(State(app): State<App>, Path(id): Path<String>) -> Result<Json<Value>> {
    let mut r = app
        .store
        .subscription(&id)
        .await?
        .ok_or_else(|| AppError::bad("订阅不存在"))?;
    if !r.enabled {
        return Err(AppError::bad("请先启用订阅"));
    }
    r.next_run = 0;
    app.store.save_subscription(&r).await?;
    app.wake.notify_one();
    Ok(Json(json!({"ok":true,"message":"已安排检查"})))
}
async fn jobs(State(app): State<App>) -> Result<Json<Value>> {
    Ok(Json(json!({"jobs":public_jobs(&app.store.jobs().await?)})))
}
#[derive(Deserialize)]
struct Transfer {
    resource: Resource,
    /// Optional; empty/missing = 115 root folder ("0").
    #[serde(default, deserialize_with = "id_string")]
    target_cid: Option<String>,
    /// Optional; missing = the selected version's listed price.
    #[serde(default)]
    max_points: Option<i64>,
    #[serde(default)]
    incremental: bool,
}
async fn enqueue(State(app): State<App>, Json(v): Json<Transfer>) -> Result<Json<Value>> {
    if v.target_cid.as_deref().is_some_and(|c| !valid_cid(c))
        || v.max_points.is_some_and(|p| !(0..=1000).contains(&p))
    {
        return Err(AppError::bad("目标目录或积分上限无效"));
    }
    let job = if v.incremental {
        app.enqueue_incremental(v.resource, v.target_cid.unwrap_or_else(|| "0".into())).await?
    } else {
        app.enqueue_opt(v.resource, v.target_cid, v.max_points, None).await?
    };
    Ok(Json(json!({"job":job.as_ref().map(public_job),"duplicate":job.is_none()})))
}
#[derive(Deserialize)]
struct Retry {
    #[serde(default)]
    reviewed: bool,
}
async fn retry_job(
    State(app): State<App>,
    Path(id): Path<String>,
    Json(v): Json<Retry>,
) -> Result<Json<Value>> {
    let mut job = app
        .store
        .job(id)
        .await?
        .ok_or_else(|| AppError::bad("任务不存在"))?;
    if !matches!(job.status.as_str(), "failed" | "needs_review" | "skipped") {
        return Err(AppError::bad("这个任务不需要重试"));
    }
    if job.incremental {
        return Err(AppError::bad(if job.status == "needs_review" {
            "增量接收结果未确认，不能自动重试，请核对网盘"
        } else {
            "请重新提交增量更新请求"
        }));
    }
    if job.status == "needs_review" && !v.reviewed {
        return Err(AppError::bad("请先核对积分和网盘中的结果"));
    }
    let s = app.store.settings_arc().await?;
    if account_key(&s) != job.account_key {
        return Err(AppError::bad("原任务账号已变化，请重新搜索并创建任务"));
    }
    job.status = "queued".into();
    job.message = "已安排重新处理".into();
    job.updated_at = crate::store::now();
    app.store.save_job(&job).await?;
    app.wake.notify_one();
    Ok(Json(json!({"ok":true})))
}

async fn qr115_apps() -> impl IntoResponse {
    static APPS_JSON: OnceLock<String> = OnceLock::new();
    let body = APPS_JSON.get_or_init(|| {
        json!({"apps": crate::qrlogin::APPS_115.iter().map(|(id, label)| json!({"id": id, "label": label})).collect::<Vec<_>>()}).to_string()
    });
    ([(header::CONTENT_TYPE, "application/json")], body.as_str())
}
#[derive(Deserialize)]
struct QrStart {
    app: String,
}
async fn qr115_start(State(app): State<App>, Json(v): Json<QrStart>) -> Result<Json<Value>> {
    Ok(Json(app.qr115_start(&v.app).await?))
}
#[derive(Deserialize)]
struct QrPoll {
    uid: String,
}
async fn qr115_status(State(app): State<App>, axum::extract::Query(q): axum::extract::Query<QrPoll>) -> Result<Json<Value>> {
    if q.uid.is_empty() || q.uid.len() > 64 || !q.uid.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') {
        return Err(AppError::bad("二维码标识无效"));
    }
    Ok(Json(app.qr115_status(&q.uid).await?))
}
async fn re0_qr_start(State(app): State<App>) -> Result<Json<Value>> {
    Ok(Json(app.re0_qr_start().await?))
}
async fn re0_qr_status(State(app): State<App>) -> Result<Json<Value>> {
    Ok(Json(app.re0_qr_status().await?))
}
