use axum::{
    Router,
    body::{Body, to_bytes},
    extract::{Request, State},
    http::{Method, StatusCode},
    response::Response,
    routing::any,
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use re0drive::{
    engine::Engine,
    models::{Resource, Subscription},
    providers::{Providers, canonical, sign},
    store::Store,
    web,
};
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};
use url::Url;

struct Temp(PathBuf);
impl Temp {
    fn new() -> Self {
        let p = std::env::temp_dir().join(format!("re0drive-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
struct Server {
    base: String,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}
async fn serve(router: Router) -> Server {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    Server {
        base,
        task: tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        }),
    }
}
struct Fixture {
    cost: Option<i64>,
    bad_unlock: bool,
    bad_receive: bool,
    unlocks: AtomicUsize,
    receives: AtomicUsize,
    snaps: AtomicUsize,
    checkins: AtomicUsize,
    added_episodes: AtomicUsize,
    received_batches: Mutex<Vec<Vec<usize>>>,
    partial_success: std::sync::atomic::AtomicBool,
    duplicate_names: std::sync::atomic::AtomicBool,
    paused_path: Mutex<Option<&'static str>>,
    request_started: tokio::sync::Notify,
    resume_request: tokio::sync::Notify,
}
impl Fixture {
    fn new(cost: Option<i64>, bad_unlock: bool, bad_receive: bool) -> Arc<Self> {
        Arc::new(Self {
            cost,
            bad_unlock,
            bad_receive,
            unlocks: AtomicUsize::new(0),
            receives: AtomicUsize::new(0),
            snaps: AtomicUsize::new(0),
            checkins: AtomicUsize::new(0),
            added_episodes: AtomicUsize::new(0),
            received_batches: Mutex::new(Vec::new()),
            partial_success: false.into(),
            duplicate_names: false.into(),
            paused_path: Mutex::new(None),
            request_started: tokio::sync::Notify::new(),
            resume_request: tokio::sync::Notify::new(),
        })
    }
}
fn json_response(v: Value) -> Response {
    Response::builder()
        .header("content-type", "application/json")
        .body(Body::from(v.to_string()))
        .unwrap()
}
fn fixture_file(id: usize, local: bool) -> Value {
    let name = if id > 500 { format!("E{:02}.mkv", id - 500) } else { format!("Root-{id}.mkv") };
    json!({"fid": if local { id + 1000 } else { id }.to_string(), "n":name,"sha":format!("{id:040x}"),"s":id*37})
}
async fn fixture(State(f): State<Arc<Fixture>>, req: Request) -> Response {
    let method = req.method().clone();
    let uri = req.uri().clone();
    let headers = req.headers().clone();
    let body = to_bytes(req.into_body(), 32 * 1024).await.unwrap();
    let pause_at = *f.paused_path.lock().unwrap();
    let paused = pause_at == Some(uri.path()) || (pause_at == Some("/files after receive")
        && uri.path() == "/files" && f.receives.load(Ordering::SeqCst) > 1);
    if paused && uri.path() != "/share/receive" {
        f.request_started.notify_one();
        f.resume_request.notified().await;
    }
    if uri.path().starts_with("/api/") {
        let head = |k| headers.get(k).unwrap().to_str().unwrap();
        let url = Url::parse(&format!("http://fixture{uri}")).unwrap();
        assert_eq!(head("x-install-id"), "fixture-install");
        assert_eq!(
            head("x-signature"),
            sign(
                "fixture-key",
                &canonical(
                    method.as_str(),
                    &url,
                    head("x-install-id"),
                    head("x-timestamp"),
                    head("x-nonce"),
                    &body
                )
            )
        );
        assert!(
            headers.get("cookie").is_none(),
            "115 cookie must not be sent to gateway"
        );
    }
    match (method, uri.path()) {
        (Method::GET, "/api/token/status") => {
            json_response(json!({"success":true,"data":{"has_access_token":true}}))
        }
        (Method::GET, "/api/me") => json_response(
            json!({"success":true,"data":{"username":"fixture","points":9,"access_token":"must-not-return","refresh_token":"must-not-return"}}),
        ),
        (Method::GET, "/api/resources/movie/123") => json_response(
            json!({"success":true,"data":{"115":[{"slug":"fixture-share","title":"Test 2160p HDR","unlock_points":2,"quality":"2160p"}],"quark":[{"slug":"q","title":"Other"}]}}),
        ),
        (Method::GET, "/api/shares/fixture-share") => json_response(
            json!({"success":true,"data":{"actual_unlock_points":f.cost,"unlock_points":f.cost,"is_unlocked":false}}),
        ),
        (Method::POST, "/api/resources/unlock") => {
            f.unlocks.fetch_add(1, Ordering::SeqCst);
            assert_eq!(
                serde_json::from_slice::<Value>(&body).unwrap(),
                json!({"slug":"fixture-share"})
            );
            if f.bad_unlock {
                return Response::new(Body::from("operation accepted, truncated response"));
            }
            json_response(
                json!({"success":true,"data":{"full_url":"https://115.com/s/fixture-share","access_code":"a1b2"}}),
            )
        }
        (Method::POST, "/api/checkin") => {
            f.checkins.fetch_add(1, Ordering::SeqCst);
            assert_eq!(&body[..], br#"{"is_gambler":false}"#);
            json_response(json!({"success":true,"data":{"points":3}}))
        }
        (Method::GET, "/share/snap") => {
            f.snaps.fetch_add(1, Ordering::SeqCst);
            assert!(headers.get("cookie").is_none());
            let q = Url::parse(&format!("http://fixture{uri}"))
                .unwrap()
                .query_pairs()
                .into_owned()
                .collect::<std::collections::HashMap<_, _>>();
            assert_eq!(q["share_code"], "fixture-share");
            assert_eq!(q["receive_code"], "a1b2");
            assert_eq!(q["limit"], "100");
            let offset = q["offset"].parse::<usize>().unwrap();
            if q["cid"] == "100" {
                assert_eq!(offset, 0);
                return json_response(json!({"state":true,"data":{"list":[{"cid":"300","n":"Season 1"}],"count":1}}));
            }
            if q["cid"] == "300" {
                assert_eq!(offset, 0);
                let count = 2 + f.added_episodes.load(Ordering::SeqCst);
                let mut items = (1..=count).map(|n| fixture_file(500+n, false)).collect::<Vec<_>>();
                if f.duplicate_names.load(Ordering::SeqCst) { items[3]["n"] = items[2]["n"].clone(); }
                return json_response(json!({"state":true,"data":{"list":items,"count":count}}));
            }
            assert_eq!(q["cid"], "0");
            let items = (offset + 1..=(offset + 100).min(102))
                .map(|id| {
                    if id == 100 {
                        json!({"fid":0,"cid":id.to_string(),"n":"directory"})
                    } else {
                        fixture_file(id, false)
                    }
                })
                .collect::<Vec<_>>();
            json_response(json!({"state":true,"data":{"list":items,"count":102}}))
        }
        (Method::POST, "/share/receive") => {
            f.receives.fetch_add(1, Ordering::SeqCst);
            assert_eq!(
                headers.get("cookie").unwrap(),
                "UID=test; CID=test; SEID=test"
            );
            let form = url::form_urlencoded::parse(&body)
                .into_owned()
                .collect::<std::collections::HashMap<_, _>>();
            assert_eq!(form["share_code"], "fixture-share");
            assert_eq!(form["receive_code"], "a1b2");
            assert_eq!(form["cid"], "42");
            let mut ids = form["file_id"]
                .split(',')
                .map(|s| s.parse::<usize>().unwrap())
                .collect::<Vec<_>>();
            ids.sort();
            f.received_batches.lock().unwrap().push(ids);
            if paused {
                f.request_started.notify_one();
                f.resume_request.notified().await;
            }
            if f.bad_receive {
                Response::builder()
                    .status(StatusCode::BAD_GATEWAY)
                    .body(Body::from("upstream result unknown"))
                    .unwrap()
            } else {
                json_response(json!({"state":true}))
            }
        }
        (Method::GET, "/files") => {
            let url = Url::parse(&format!("http://fixture{uri}")).unwrap();
            let cid = url.query_pairs().find(|(key, _)| key == "cid").unwrap().1;
            let batches = f.received_batches.lock().unwrap();
            let items = match cid.as_ref() {
                "1100" => vec![json!({"cid":"1300","n":"Season 1"})],
                "1300" => vec![fixture_file(501, true), fixture_file(502, true)],
                "42" if batches.len() == 1 && f.added_episodes.load(Ordering::SeqCst) == 0 => {
                    (1..=102).map(|id| if id == 100 { json!({"cid":"1100","n":"directory"}) } else { fixture_file(id, true) }).collect()
                }
                "42" if batches.len() > 1 => batches.last().unwrap().iter()
                    .take(if f.partial_success.load(Ordering::SeqCst) { 1 } else { usize::MAX })
                    .copied().map(|id| fixture_file(id, true)).collect(),
                _ => vec![], // QMS removed the old package before the first incremental update.
            };
            let mut items = items;
            if cid == "42" {
                let mut existing = fixture_file(503, true);
                existing["fid"] = json!("9900");
                items.insert(0, existing); // Even identical content existed before the write.
            }
            json_response(json!({"state":true,"data":items}))
        }
        _ => Response::builder().status(404).body(Body::empty()).unwrap(),
    }
}
async fn harness(f: Arc<Fixture>) -> (Temp, Server, Engine) {
    let dir = Temp::new();
    let srv = serve(Router::new().fallback(any(fixture)).with_state(f)).await;
    let store = Store::open(&dir.0).await.unwrap();
    let mut s = store.settings().await.unwrap();
    s.mode = "gateway".into();
    s.re0_base_url = srv.base.clone();
    s.install_id = "fixture-install".into();
    s.re0_shared_secret = "fixture-key".into();
    s.cookie_115 = "UID=test; CID=test; SEID=test".into();
    store.save_settings(&s).await.unwrap();
    let mut providers = Providers::with_share_base(srv.base.clone());
    providers.resolve_delay = std::time::Duration::ZERO;
    let engine = Engine::with_providers(store, providers);
    (dir, srv, engine)
}
fn resource() -> Resource {
    Resource {
        slug: "fixture-share".into(),
        title: "Fixture 2160p HDR".into(),
        provider: "115".into(),
        source_url: String::new(),
        unlock_points: Some(1),
        is_unlocked: false,
        quality: "2160p".into(),
        size: String::new(),
        tmdb_id: "123".into(),
        media_type: "movie".into(),
        ..Default::default()
    }
}
#[tokio::test]
async fn signed_search_unlock_and_paginated_115_receive() {
    let f = Fixture::new(Some(3), false, false);
    let (_dir, _srv, e) = harness(f.clone()).await;
    let s = e.store.settings().await.unwrap();
    let result = e.providers.search(&s, "tmdb:123", "movie").await.unwrap();
    assert_eq!(result.len(), 2, "non-115 results are kept");
    assert_eq!(result[0].tmdb_id, "123");
    assert!(result[0].selectable && !result[1].selectable);
    let status = e.providers.status(&s).await.unwrap();
    assert!(status["authorized"].as_bool().unwrap());
    assert!(status["user"].get("access_token").is_none());
    let j = e
        .enqueue(resource(), "42".into(), 4, None)
        .await
        .unwrap()
        .unwrap();
    let id = j.id.clone();
    assert!(
        e.enqueue(resource(), "42".into(), 4, None)
            .await
            .unwrap()
            .is_none()
    );
    e.execute_job(j).await.unwrap();
    assert_eq!(e.store.job(id).await.unwrap().unwrap().status, "success");
    assert_eq!(f.unlocks.load(Ordering::SeqCst), 1);
    assert_eq!(f.receives.load(Ordering::SeqCst), 1);
    assert_eq!(*f.received_batches.lock().unwrap(), vec![(1..=102).collect::<Vec<_>>()]);
    assert_eq!(f.snaps.load(Ordering::SeqCst), 6);
    assert_eq!(e.store.job_stats().await.unwrap()["success"], 1);
    e.checkin().await.unwrap();
    assert_eq!(f.checkins.load(Ordering::SeqCst), 1);
    assert!(
        !e.store
            .settings()
            .await
            .unwrap()
            .last_checkin_day
            .is_empty()
    );
}
#[tokio::test]
async fn incremental_receives_only_new_leaf_files_after_reopening_database() {
    let f = Fixture::new(Some(3), false, false);
    let (dir, _srv, e) = harness(f.clone()).await;
    let update = || e.enqueue_incremental(resource(), "42".into());
    let missing = update().await.unwrap().unwrap();
    e.execute_job(missing.clone()).await.unwrap();
    assert_eq!(e.store.job(missing.id).await.unwrap().unwrap().status, "skipped");
    assert_eq!(f.unlocks.load(Ordering::SeqCst), 0);
    assert_eq!(f.snaps.load(Ordering::SeqCst), 0);

    let initial = e.enqueue(resource(), "42".into(), 3, None).await.unwrap().unwrap();
    assert!(update().await.unwrap().is_none(), "full transfer is already queued");
    e.execute_job(initial).await.unwrap();
    let providers = e.providers.clone();
    drop(e);
    let e = Engine::with_providers(Store::open(&dir.0).await.unwrap(), providers);
    {
        let db = rusqlite::Connection::open(dir.0.join("re0drive.db")).unwrap();
        let encrypted: String = db.query_row("SELECT encrypted FROM unlocked_shares", [], |r| r.get(0)).unwrap();
        let raw = STANDARD.decode(encrypted).unwrap();
        assert!(raw.len() > 28, "stored nonce, ciphertext and authentication tag");
        assert!(!String::from_utf8_lossy(&raw).contains("115.com/s/fixture-share"));
        assert!(!String::from_utf8_lossy(&raw).contains("password=a1b2"));
    }
    assert!(e.enqueue(resource(), "42".into(), 3, None).await.unwrap().is_none());
    let wrong_target = e.enqueue_incremental(resource(), "43".into()).await.unwrap().unwrap();
    e.execute_job(wrong_target.clone()).await.unwrap();
    assert!(e.store.job(wrong_target.id).await.unwrap().unwrap().message.contains("缓存"));

    let update = || e.enqueue_incremental(resource(), "42".into());
    f.added_episodes.store(1, Ordering::SeqCst);
    let (a, b) = tokio::join!(update(), update());
    let admitted: Vec<_> = [a.unwrap(), b.unwrap()].into_iter().flatten().collect();
    assert_eq!(admitted.len(), 1, "concurrent submissions admit exactly one job");
    let job = admitted.into_iter().next().unwrap();
    let (a, b) = tokio::join!(e.execute_job(job.clone()), e.execute_job(job.clone()));
    a.unwrap();
    b.unwrap();
    let job = e.store.job(job.id).await.unwrap().unwrap();
    assert_eq!(job.status, "success");
    assert_eq!(job.received.iter().map(|r| r.share_id.as_str()).collect::<Vec<_>>(), ["503"]);
    assert_eq!(job.received[0].local_id, "1503", "never bind the pre-existing identical file");

    f.added_episodes.store(2, Ordering::SeqCst);
    e.execute_job(update().await.unwrap().unwrap()).await.unwrap();
    let unchanged = update().await.unwrap().unwrap();
    e.execute_job(unchanged.clone()).await.unwrap();
    let unchanged = e.store.job(unchanged.id).await.unwrap().unwrap();
    assert_eq!(unchanged.status, "success");
    assert!(unchanged.received.is_empty());
    assert_eq!(*f.received_batches.lock().unwrap(), vec![(1..=102).collect::<Vec<_>>(), vec![503], vec![504]]);
    assert_eq!(f.unlocks.load(Ordering::SeqCst), 1, "only the full transfer calls unlock");
}

#[tokio::test]
async fn a_share_changed_during_full_receive_is_not_an_incremental_baseline() {
    let f = Fixture::new(Some(3), false, false);
    let (_dir, _srv, e) = harness(f.clone()).await;
    *f.paused_path.lock().unwrap() = Some("/share/receive");
    let full = e.enqueue(resource(), "42".into(), 3, None).await.unwrap().unwrap();
    let e = Arc::new(e);
    let worker = tokio::spawn({
        let e = e.clone();
        let full = full.clone();
        async move { e.execute_job(full).await.unwrap() }
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), f.request_started.notified()).await.unwrap();
    f.added_episodes.store(1, Ordering::SeqCst);
    *f.paused_path.lock().unwrap() = None;
    f.resume_request.notify_one();
    worker.await.unwrap();
    assert_eq!(e.store.job(full.id).await.unwrap().unwrap().status, "success");

    let incremental = e.enqueue_incremental(resource(), "42".into()).await.unwrap().unwrap();
    e.execute_job(incremental.clone()).await.unwrap();
    let saved = e.store.job(incremental.id).await.unwrap().unwrap();
    assert_eq!(saved.status, "skipped");
    assert!(saved.message.contains("基线"));
    assert_eq!(f.receives.load(Ordering::SeqCst), 1);
    assert_eq!(f.unlocks.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn incremental_rejects_duplicate_names_and_does_not_confirm_partial_success() {
    let f = Fixture::new(Some(3), false, false);
    let (_dir, _srv, e) = harness(f.clone()).await;
    let initial = e.enqueue(resource(), "42".into(), 3, None).await.unwrap().unwrap();
    e.execute_job(initial).await.unwrap();
    let update = || e.enqueue_incremental(resource(), "42".into());
    f.added_episodes.store(2, Ordering::SeqCst);
    f.duplicate_names.store(true, Ordering::SeqCst);
    let job = update().await.unwrap().unwrap();
    e.execute_job(job.clone()).await.unwrap();
    assert_eq!(e.store.job(job.id).await.unwrap().unwrap().status, "failed");
    assert_eq!(f.receives.load(Ordering::SeqCst), 1);

    f.duplicate_names.store(false, Ordering::SeqCst);
    f.partial_success.store(true, Ordering::SeqCst);
    let job = update().await.unwrap().unwrap();
    e.execute_job(job.clone()).await.unwrap();
    let saved = e.store.job(job.id).await.unwrap().unwrap();
    assert_eq!(saved.status, "needs_review");
    assert!(serde_json::to_value(&saved).unwrap().get("file_history").is_none());
    assert_eq!(*f.received_batches.lock().unwrap(), vec![(1..=102).collect::<Vec<_>>(), vec![503, 504]]);
    assert!(update().await.unwrap().is_none());
    assert_eq!(f.unlocks.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn incremental_restart_replays_only_read_only_work() {
    for (path, recovered_status) in [("/share/snap", "queued"), ("/files", "queued"), ("/share/receive", "needs_review"), ("/files after receive", "needs_review")] {
        let f = Fixture::new(Some(3), false, false);
        let (dir, _srv, e) = harness(f.clone()).await;
        let initial = e.enqueue(resource(), "42".into(), 3, None).await.unwrap().unwrap();
        e.execute_job(initial).await.unwrap();
        f.added_episodes.store(1, Ordering::SeqCst);
        *f.paused_path.lock().unwrap() = Some(path);
        let job = e.enqueue_incremental(resource(), "42".into()).await.unwrap().unwrap();
        let id = job.id.clone();
        let e = Arc::new(e);
        let worker = tokio::spawn({
            let e = e.clone();
            async move { e.execute_job(job).await.unwrap() }
        });
        tokio::time::timeout(std::time::Duration::from_secs(2), f.request_started.notified()).await.unwrap();
        worker.abort();
        assert!(worker.await.unwrap_err().is_cancelled());
        *f.paused_path.lock().unwrap() = None;
        f.resume_request.notify_one();
        let providers = e.providers.clone();
        drop(e);

        let e = Engine::with_providers(Store::open(&dir.0).await.unwrap(), providers);
        e.store.recover_jobs().await.unwrap();
        let recovered = e.store.job(id).await.unwrap().unwrap();
        assert_eq!(recovered.status, recovered_status, "interrupted {path}");
        if recovered_status == "needs_review" {
            assert!(e.store.pending_job().await.unwrap().is_none());
            assert!(e.enqueue_incremental(resource(), "42".into()).await.unwrap().is_none());
        } else {
            e.execute_job(recovered.clone()).await.unwrap();
            assert_eq!(e.store.job(recovered.id).await.unwrap().unwrap().status, "success");
        }
        assert_eq!(f.received_batches.lock().unwrap().as_slice(), &[(1..=102).collect::<Vec<_>>(), vec![503]]);
        assert_eq!(f.unlocks.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn fresh_cost_over_cap_or_unknown_never_unlocks() {
    for cost in [Some(8), None, Some(-1)] {
        let f = Fixture::new(cost, false, false);
        let (_dir, _srv, e) = harness(f.clone()).await;
        let j = e
            .enqueue(resource(), "42".into(), 4, None)
            .await
            .unwrap()
            .unwrap();
        let id = j.id.clone();
        e.execute_job(j).await.unwrap();
        assert_eq!(e.store.job(id).await.unwrap().unwrap().status, "skipped");
        assert_eq!(f.unlocks.load(Ordering::SeqCst), 0);
        assert_eq!(f.receives.load(Ordering::SeqCst), 0);
    }
}
#[tokio::test]
async fn uncertain_effects_are_held_for_review() {
    for (bad_unlock, bad_receive) in [(true, false), (false, true)] {
        let f = Fixture::new(Some(2), bad_unlock, bad_receive);
        let (_dir, _srv, e) = harness(f.clone()).await;
        let j = e
            .enqueue(resource(), "42".into(), 4, None)
            .await
            .unwrap()
            .unwrap();
        let id = j.id.clone();
        e.execute_job(j).await.unwrap();
        assert_eq!(
            e.store.job(id).await.unwrap().unwrap().status,
            "needs_review"
        );
        assert!(e.store.pending_job().await.unwrap().is_none());
        assert_eq!(f.unlocks.load(Ordering::SeqCst), 1);
        assert_eq!(f.receives.load(Ordering::SeqCst), usize::from(bad_receive));
    }
}
#[tokio::test]
async fn credentials_or_subscription_changes_stop_queued_jobs() {
    let f = Fixture::new(Some(2), false, false);
    let (_dir, _srv, e) = harness(f.clone()).await;
    let j = e
        .enqueue(resource(), "42".into(), 4, None)
        .await
        .unwrap()
        .unwrap();
    let id = j.id.clone();
    let mut s = e.store.settings().await.unwrap();
    s.install_id = "another-install".into();
    e.store.save_settings(&s).await.unwrap();
    e.execute_job(j).await.unwrap();
    assert_eq!(
        e.store.job(id).await.unwrap().unwrap().status,
        "needs_review"
    );
    let rule = Subscription {
        id: "deleted".into(),
        name: "old".into(),
        query: "tmdb:123".into(),
        ..Default::default()
    };
    e.store.save_subscription(&rule).await.unwrap();
    let j = e
        .enqueue(resource(), "43".into(), 4, Some(rule.id.clone()))
        .await
        .unwrap()
        .unwrap();
    let id = j.id.clone();
    e.store.delete_subscription(rule.id).await.unwrap();
    e.execute_job(j).await.unwrap();
    assert_eq!(e.store.job(id).await.unwrap().unwrap().status, "skipped");
    assert_eq!(f.unlocks.load(Ordering::SeqCst), 0);
}
#[tokio::test]
async fn account_changes_stop_after_price_check_and_wait_during_external_writes() {
    use sha2::{Digest, Sha256};
    use std::time::Duration;

    for path in ["/api/shares/fixture-share", "/api/resources/unlock"] {
        let f = Fixture::new(Some(2), false, false);
        *f.paused_path.lock().unwrap() = Some(path);
        let (_dir, _upstream, engine) = harness(f.clone()).await;
        let engine = Arc::new(engine);
        let app = serve(web::router(engine.clone())).await;
        let token = "a".repeat(64);
        engine
            .store
            .add_session(hex::encode(Sha256::digest(token.as_bytes())))
            .await
            .unwrap();
        let s = engine.store.settings().await.unwrap();
        let settings = json!({
            "mode": s.mode, "re0_base_url": s.re0_base_url,
            "install_id": "another-install", "default_target_cid": s.default_target_cid,
            "default_max_points": s.default_max_points, "checkin_enabled": s.checkin_enabled,
        });
        let job = engine
            .enqueue(resource(), "42".into(), 4, None)
            .await
            .unwrap()
            .unwrap();
        let id = job.id.clone();
        let worker = tokio::spawn({
            let engine = engine.clone();
            async move { engine.execute_job(job).await.unwrap() }
        });
        tokio::time::timeout(Duration::from_secs(2), f.request_started.notified())
            .await
            .unwrap();
        let mut update = tokio::spawn(async move {
            reqwest::Client::new()
                .put(format!("{}/api/settings", app.base))
                .header("cookie", format!("re0drive_session={token}"))
                .header("X-RE0Drive-Request", "1")
                .json(&settings)
                .send()
                .await
                .unwrap()
                .status()
        });
        if path.starts_with("/api/shares/") {
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(2), &mut update)
                    .await
                    .unwrap()
                    .unwrap(),
                200
            );
            f.resume_request.notify_one();
            worker.await.unwrap();
            assert_eq!(
                engine.store.job(id).await.unwrap().unwrap().status,
                "needs_review"
            );
            assert_eq!(f.unlocks.load(Ordering::SeqCst), 0);
            assert_eq!(f.receives.load(Ordering::SeqCst), 0);
        } else {
            assert!(
                tokio::time::timeout(Duration::from_millis(100), &mut update)
                    .await
                    .is_err()
            );
            f.resume_request.notify_one();
            worker.await.unwrap();
            assert_eq!(update.await.unwrap(), 200);
            assert_eq!(
                engine.store.job(id).await.unwrap().unwrap().status,
                "success"
            );
            assert_eq!(f.unlocks.load(Ordering::SeqCst), 1);
            assert_eq!(f.receives.load(Ordering::SeqCst), 1);
        }
    }
}

#[tokio::test]
async fn shutdown_finishes_current_transfer_without_starting_checkin() {
    use std::time::Duration;

    let f = Fixture::new(Some(2), false, false);
    *f.paused_path.lock().unwrap() = Some("/api/shares/fixture-share");
    let (_dir, _upstream, engine) = harness(f.clone()).await;
    let engine = Arc::new(engine);
    let mut settings = engine.store.settings().await.unwrap();
    settings.checkin_enabled = true;
    settings.cookie_check_enabled = false;
    engine.store.save_settings(&settings).await.unwrap();
    let job = engine
        .enqueue(resource(), "42".into(), 4, None)
        .await
        .unwrap()
        .unwrap();
    let (stop, receiver) = tokio::sync::watch::channel(false);
    let worker = tokio::spawn(engine.clone().run(receiver));
    tokio::time::timeout(Duration::from_secs(2), f.request_started.notified())
        .await
        .unwrap();
    stop.send(true).unwrap();
    f.resume_request.notify_one();
    tokio::time::timeout(Duration::from_secs(2), worker)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(
        engine.store.job(job.id).await.unwrap().unwrap().status,
        "success"
    );
    assert_eq!(f.checkins.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn restart_recovers_jobs_beyond_the_display_limit_and_keeps_config_encrypted() {
    let dir = Temp::new();
    let store = Store::open(&dir.0).await.unwrap();
    let e = Engine::new(store.clone());
    let mut s = store.settings().await.unwrap();
    s.cookie_115 = "DO-NOT-STORE-IN-PLAINTEXT".into();
    store.save_settings(&s).await.unwrap();
    let mut early = e
        .enqueue(resource(), "42".into(), 4, None)
        .await
        .unwrap()
        .unwrap();
    early.status = "unlocking".into();
    store.save_job(&early).await.unwrap();
    for n in 0..205 {
        let mut r = resource();
        r.slug = format!("resource-{n}");
        e.enqueue(r, "42".into(), 4, None).await.unwrap();
    }
    assert_eq!(store.jobs().await.unwrap().len(), 200);
    store.recover_jobs().await.unwrap();
    assert_eq!(
        store.job(early.id).await.unwrap().unwrap().status,
        "needs_review"
    );
    drop(e);
    drop(store);
    let reopened = Store::open(&dir.0).await.unwrap();
    assert_eq!(
        reopened.settings().await.unwrap().cookie_115,
        "DO-NOT-STORE-IN-PLAINTEXT"
    );
    assert_eq!(reopened.job_stats().await.unwrap()["pending"], 205);
    let marker = b"DO-NOT-STORE-IN-PLAINTEXT";
    for path in [dir.0.join("re0drive.db"), dir.0.join("re0drive.db-wal")] {
        if let Ok(bytes) = std::fs::read(path) {
            assert!(!bytes.windows(marker.len()).any(|w| w == marker));
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(dir.0.join("master.key"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
}
#[tokio::test]
async fn admin_session_csrf_and_write_only_settings() {
    let dir = Temp::new();
    let e = Arc::new(Engine::new(Store::open(&dir.0).await.unwrap()));
    let srv = serve(web::router(e)).await;
    let http = reqwest::Client::new();
    assert_eq!(
        http.get(format!("{}/api/settings", srv.base))
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    let setup = format!("{}/api/auth/setup", srv.base);
    assert_eq!(
        http.post(&setup)
            .json(&json!({"username":"admin","password":"fixture-password"}))
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    let response = http
        .post(&setup)
        .header("X-RE0Drive-Request", "1")
        .json(&json!({"username":"admin","password":"fixture-password"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let cookie = response
        .headers()
        .get("set-cookie")
        .unwrap()
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string();
    assert!(response.headers().get("content-security-policy").is_some());
    let v = http
        .get(format!("{}/api/settings", srv.base))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert!(v.get("cookie_115").is_none());
    assert!(v.get("re0_shared_secret").is_none());
    let updated = json!({"mode":"demo","re0_base_url":v["re0_base_url"],"install_id":v["install_id"],"default_target_cid":"42","default_max_points":2,"checkin_enabled":false,"cookie_115":"fixture-private-cookie"});
    let response = http
        .put(format!("{}/api/settings", srv.base))
        .header("cookie", &cookie)
        .header("X-RE0Drive-Request", "1")
        .json(&updated)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let text = response.text().await.unwrap();
    assert!(!text.contains("fixture-private-cookie"));
    let response = http
        .post(format!("{}/api/auth/logout", srv.base))
        .header("cookie", &cookie)
        .header("X-RE0Drive-Request", "1")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(
        http.get(format!("{}/api/settings", srv.base))
            .header("cookie", cookie)
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
}

#[tokio::test]
async fn symbolic_gateway_status_is_valid_and_bootstrap_is_consumed() {
    let dir = Temp::new();
    let srv = serve(Router::new().route(
        "/api/token/status",
        axum::routing::get(|| async {
            axum::Json(
                json!({"success":true,"code":"REAUTH_REQUIRED","data":{"has_access_token":false}}),
            )
        }),
    ))
    .await;
    let bootstrap = json!({"re0_shared_secret":"imported-fixture-key","re0_base_url":srv.base,"install_id":"imported-install"});
    std::fs::write(dir.0.join("bootstrap.json"), bootstrap.to_string()).unwrap();
    let store = Store::open(&dir.0).await.unwrap();
    assert!(!dir.0.join("bootstrap.json").exists());
    let settings = store.settings().await.unwrap();
    assert_eq!(settings.mode, "gateway");
    assert_eq!(settings.install_id, "imported-install");
    assert_eq!(settings.re0_shared_secret, "imported-fixture-key");
    let status = Providers::new().status(&settings).await.unwrap();
    assert_eq!(status["authorized"], false);
    assert_eq!(status["demo"], false);
}

#[tokio::test]
async fn skipped_resources_can_be_requeued_without_duplicating_success() {
    let dir = Temp::new();
    let e = Engine::new(Store::open(&dir.0).await.unwrap());
    let mut job = e
        .enqueue(resource(), "42".into(), 4, None)
        .await
        .unwrap()
        .unwrap();
    job.status = "skipped".into();
    e.store.save_job(&job).await.unwrap();
    let new = e
        .enqueue(resource(), "42".into(), 4, None)
        .await
        .unwrap()
        .unwrap();
    assert_ne!(job.id, new.id);
    assert_eq!(e.store.jobs().await.unwrap().len(), 1);
    e.execute_job(new).await.unwrap();
    assert!(
        e.enqueue(resource(), "42".into(), 4, None)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn empty_115_confirmation_is_not_reported_as_success() {
    let srv = serve(
        Router::new()
            .route(
                "/share/snap",
                axum::routing::get(|| async {
                    axum::Json(json!({"state":true,"data":{"list":[{"fid":"1"}],"count":1}}))
                }),
            )
            .route(
                "/share/receive",
                axum::routing::post(|| async { axum::Json(json!({})) }),
            ),
    )
    .await;
    let settings = re0drive::models::Settings {
        mode: "gateway".into(),
        cookie_115: "fixture-cookie".into(),
        ..Default::default()
    };
    let error = Providers::with_share_base(srv.base.clone())
        .receive_115(&settings, "https://115.com/s/abc?password=fixture", "42")
        .await
        .unwrap_err();
    assert!(error.message.contains("成功标识"));
}

#[tokio::test]
async fn dashboard_and_static_assets_support_etag_304_and_invalidate_on_mutation() {
    let dir = Temp::new();
    let e = Arc::new(Engine::new(Store::open(&dir.0).await.unwrap()));
    let srv = serve(web::router(e)).await;
    let http = reqwest::Client::new();

    // Static assets return ETag and 304 on If-None-Match.
    for path in ["/", "/app.js", "/style.css"] {
        let r1 = http.get(format!("{}{path}", srv.base)).send().await.unwrap();
        assert_eq!(r1.status(), 200);
        let etag = r1
            .headers()
            .get("etag")
            .expect("static etag")
            .to_str()
            .unwrap()
            .to_string();
        assert_eq!(
            r1.headers()
                .get("cache-control")
                .unwrap()
                .to_str()
                .unwrap(),
            "private, no-cache"
        );
        let r2 = http
            .get(format!("{}{path}", srv.base))
            .header("if-none-match", &etag)
            .send()
            .await
            .unwrap();
        assert_eq!(r2.status(), 304);
        assert_eq!(r2.headers().get("etag").unwrap().to_str().unwrap(), etag);
    }

    // Set up admin session.
    let resp = http
        .post(format!("{}/api/auth/setup", srv.base))
        .header("X-RE0Drive-Request", "1")
        .json(&json!({"username":"admin","password":"fixture-password"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let cookie = resp
        .headers()
        .get("set-cookie")
        .unwrap()
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string();

    // Dashboard returns ETag + Cache-Control: no-store, and 304 when unchanged.
    let d1 = http
        .get(format!("{}/api/dashboard", srv.base))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(d1.status(), 200);
    assert_eq!(d1.headers().get("cache-control").unwrap(), "no-store");
    let etag1 = d1.headers().get("etag").unwrap().to_str().unwrap().to_string();
    let body1 = d1.json::<Value>().await.unwrap();
    assert_eq!(body1["subscriptions"].as_array().unwrap().len(), 0);

    let d2 = http
        .get(format!("{}/api/dashboard", srv.base))
        .header("cookie", &cookie)
        .header("if-none-match", &etag1)
        .send()
        .await
        .unwrap();
    assert_eq!(d2.status(), 304);
    assert_eq!(d2.headers().get("cache-control").unwrap(), "no-store");

    // Mutate via save_subscription -> ETag bumps and 200 returns new subscription.
    let sub_resp = http
        .post(format!("{}/api/subscriptions", srv.base))
        .header("cookie", &cookie)
        .header("X-RE0Drive-Request", "1")
        .json(&json!({
            "name":"Dune","query":"tmdb:693134","media_type":"movie",
            "target_cid":"0","max_points":4,"quality":"","include_keywords":"",
            "exclude_keywords":"","interval_minutes":30,"enabled":true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(sub_resp.status(), 200);

    let d3 = http
        .get(format!("{}/api/dashboard", srv.base))
        .header("cookie", &cookie)
        .header("if-none-match", &etag1)
        .send()
        .await
        .unwrap();
    assert_eq!(d3.status(), 200);
    let etag2 = d3.headers().get("etag").unwrap().to_str().unwrap().to_string();
    assert_ne!(etag1, etag2);
    let body2 = d3.json::<Value>().await.unwrap();
    assert_eq!(body2["subscriptions"].as_array().unwrap().len(), 1);

    // Mutate via enqueue -> ETag bumps again.
    let enq = http
        .post(format!("{}/api/jobs", srv.base))
        .header("cookie", &cookie)
        .header("X-RE0Drive-Request", "1")
        .json(&json!({"resource": resource(), "target_cid": "0"}))
        .send()
        .await
        .unwrap();
    assert_eq!(enq.status(), 200);
    let d4 = http
        .get(format!("{}/api/dashboard", srv.base))
        .header("cookie", &cookie)
        .header("if-none-match", &etag2)
        .send()
        .await
        .unwrap();
    assert_eq!(d4.status(), 200);
    let etag3 = d4.headers().get("etag").unwrap().to_str().unwrap().to_string();
    assert_ne!(etag2, etag3);

    // Mutate via save_settings -> ETag bumps again.
    let s = body2["settings"].clone();
    let save_s = http
        .put(format!("{}/api/settings", srv.base))
        .header("cookie", &cookie)
        .header("X-RE0Drive-Request", "1")
        .json(&json!({
            "mode": s["mode"],
            "re0_base_url": s["re0_base_url"],
            "install_id": s["install_id"],
            "default_target_cid": "123",
            "default_max_points": 5,
            "checkin_enabled": false,
            "cookie_check_enabled": true,
            "cookie_check_minutes": 60
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(save_s.status(), 200);
    let d5 = http
        .get(format!("{}/api/dashboard", srv.base))
        .header("cookie", &cookie)
        .header("if-none-match", &etag3)
        .send()
        .await
        .unwrap();
    assert_eq!(d5.status(), 200);
    assert_ne!(d5.headers().get("etag").unwrap().to_str().unwrap(), etag3);
}

#[tokio::test]
async fn store_caches_stay_consistent_across_mutations_and_reopen() {
    let dir = Temp::new();
    let store = Store::open(&dir.0).await.unwrap();

    // Settings cache
    let mut s = store.settings().await.unwrap();
    s.default_target_cid = "777".into();
    store.save_settings(&s).await.unwrap();
    assert_eq!(store.settings().await.unwrap().default_target_cid, "777");

    // Sessions cache
    store.add_session("h1".into()).await.unwrap();
    assert!(store.valid_session("h1".into()).await.unwrap());
    store.delete_session("h1".into()).await.unwrap();
    assert!(!store.valid_session("h1".into()).await.unwrap());

    // Machine token cache
    assert!(store.api_token_info().await.unwrap().is_none());
    store
        .set_api_token("tokhash1".into(), "r0d_111111".into())
        .await
        .unwrap();
    assert!(store.check_api_token("tokhash1".into()).await.unwrap());
    assert!(!store.check_api_token("wronghash".into()).await.unwrap());
    let info = store.api_token_info().await.unwrap().unwrap();
    assert_eq!(info["prefix"], "r0d_111111");
    assert!(info["last_used"].is_i64());
    store.delete_api_token().await.unwrap();
    assert!(!store.check_api_token("tokhash1".into()).await.unwrap());
    assert!(store.api_token_info().await.unwrap().is_none());

    // Pending job cache
    assert!(store.pending_job().await.unwrap().is_none());
    let e = Engine::new(store.clone());
    let mut job = e.enqueue(resource(), "42".into(), 4, None).await.unwrap().unwrap();
    assert_eq!(store.pending_job().await.unwrap().unwrap().id, job.id);
    job.status = "skipped".into();
    store.save_job(&job).await.unwrap();
    assert!(store.pending_job().await.unwrap().is_none());
    job.status = "queued".into();
    store.save_job(&job).await.unwrap();
    assert_eq!(store.pending_job().await.unwrap().unwrap().id, job.id);

    // Reopen verifies persisted DB state matches cache
    drop(e);
    drop(store);
    let reopened = Store::open(&dir.0).await.unwrap();
    assert_eq!(reopened.settings().await.unwrap().default_target_cid, "777");
    assert_eq!(reopened.pending_job().await.unwrap().unwrap().id, job.id);
}
