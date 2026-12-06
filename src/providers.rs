use crate::{
    error::{AppError, Result},
    models::{ReceivedItem, Resource, Settings},
};
use hmac::{Hmac, Mac};
use reqwest::{Client, Method, Response};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    sync::Arc,
    time::Duration,
};
use url::Url;

/// One entry of a 115 share (from `share/snap`).
#[derive(Clone, Debug)]
pub struct ShareEntry {
    pub id: String,
    pub name: String,
    pub is_dir: bool,
    pub size: i64,
    pub(crate) sha1: String,
}

#[derive(Clone)]
pub struct Providers {
    pub http: Client,
    pub resolve_delay: Duration,
    share_base: String,
    tmdb_base: String,
    pub(crate) qr_base: String,
    gateway_slots: Arc<tokio::sync::Semaphore>,
}
impl Providers {
    /// Production endpoints, overridable for offline testing / self-hosted proxies:
    /// `RE0DRIVE_115_BASE_URL` (default https://webapi.115.com) and
    /// `RE0DRIVE_TMDB_BASE_URL` (default https://api.themoviedb.org),
    /// `RE0DRIVE_115_QR_BASE_URL` (default https://qrcodeapi.115.com).
    pub fn new() -> Self {
        let env = |k: &str, d: &str| {
            std::env::var(k)
                .ok()
                .map(|v| v.trim().trim_end_matches('/').to_string())
                .filter(|v| !v.is_empty())
                .unwrap_or_else(|| d.into())
        };
        Self::with_bases(
            env("RE0DRIVE_115_BASE_URL", "https://webapi.115.com"),
            env("RE0DRIVE_TMDB_BASE_URL", "https://api.themoviedb.org"),
        )
        .with_qr_base(env("RE0DRIVE_115_QR_BASE_URL", "https://qrcodeapi.115.com"))
    }
    pub fn with_share_base(share_base: String) -> Self {
        Self::with_bases(share_base, "https://api.themoviedb.org".into())
    }
    pub fn with_bases(share_base: String, tmdb_base: String) -> Self {
        Self {
            http: Client::builder()
                .connect_timeout(Duration::from_secs(8))
                .timeout(Duration::from_secs(25))
                .pool_idle_timeout(Duration::from_secs(90))
                .redirect(reqwest::redirect::Policy::none())
                .user_agent("RE0Drive/0.1")
                .build()
                .expect("HTTP client"),
            share_base: share_base.trim_end_matches('/').into(),
            tmdb_base: tmdb_base.trim_end_matches('/').into(),
            qr_base: "https://qrcodeapi.115.com".into(),
            resolve_delay: Duration::from_millis(1500),
            gateway_slots: Arc::new(tokio::sync::Semaphore::new(4)),
        }
    }
    pub fn with_qr_base(mut self, qr_base: String) -> Self {
        self.qr_base = qr_base.trim_end_matches('/').into();
        self
    }
    pub async fn gateway(
        &self,
        s: &Settings,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<Value> {
        if s.re0_shared_secret.is_empty() {
            return Err(AppError::bad("请先在设置中配置中转 API 签名密钥"));
        }
        let _slot = self
            .gateway_slots
            .acquire()
            .await
            .map_err(|_| AppError::upstream("中转请求队列已关闭"))?;
        let mut url = Url::parse(&s.re0_base_url).map_err(|_| AppError::bad("中转地址无效"))?;
        url.set_path(path);
        url.set_query(None);
        url.set_fragment(None);
        let bytes = body
            .map(|v| serde_json::to_vec(&v).expect("JSON value"))
            .unwrap_or_default();
        let timestamp = chrono::Utc::now().timestamp().to_string();
        let nonce = uuid::Uuid::new_v4().simple().to_string();
        let sig = sign(
            &s.re0_shared_secret,
            &canonical(
                method.as_str(),
                &url,
                &s.install_id,
                &timestamp,
                &nonce,
                &bytes,
            ),
        );
        let mut request = self
            .http
            .request(method.clone(), url)
            .header("Accept", "application/json")
            .header("X-Install-Id", &s.install_id)
            .header("X-Timestamp", timestamp)
            .header("X-Nonce", nonce)
            .header("X-Signature", sig);
        if !bytes.is_empty() {
            request = request
                .header("Content-Type", "application/json")
                .body(bytes);
        }
        let response = request.send().await.map_err(|_| {
            AppError::upstream(if method == Method::GET {
                "中转 API 请求失败，请检查地址和网络"
            } else {
                "外部操作响应未收到，结果需要核对"
            })
        })?;
        let value = read_json(response, "RE0 中转 API").await?;
        check_success(&value, "RE0 中转 API")?;
        Ok(value)
    }
    pub fn auth_url(&self, s: &Settings) -> Result<String> {
        if s.re0_shared_secret.is_empty() {
            return Err(AppError::bad("请先配置中转 API 签名密钥"));
        }
        let mut url = Url::parse(&s.re0_base_url).map_err(|_| AppError::bad("中转地址无效"))?;
        url.set_path("/auth/start");
        url.set_query(None);
        url.set_fragment(None);
        let timestamp = chrono::Utc::now().timestamp().to_string();
        let nonce = uuid::Uuid::new_v4().simple().to_string();
        url.query_pairs_mut()
            .append_pair("install_id", &s.install_id)
            .append_pair("ts", &timestamp)
            .append_pair("nonce", &nonce);
        let signature = sign(
            &s.re0_shared_secret,
            &canonical("GET", &url, &s.install_id, &timestamp, &nonce, b""),
        );
        url.query_pairs_mut().append_pair("sig", &signature);
        Ok(url.into())
    }
    pub async fn status(&self, s: &Settings) -> Result<Value> {
        if s.mode == "demo" {
            return Ok(
                json!({"demo":true,"authorized":false,"message":"演示数据 · 尚未连接真实账号"}),
            );
        }
        let token = self
            .gateway(s, Method::GET, "/api/token/status", None)
            .await?;
        let data = token.get("data").unwrap_or(&token);
        let authorized = data
            .get("has_access_token")
            .or_else(|| token.get("has_access_token"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let user = if authorized {
            let raw = self.gateway(s, Method::GET, "/api/me", None).await?;
            let data = raw.get("data").unwrap_or(&raw);
            let mut safe = serde_json::Map::new();
            for key in [
                "nickname",
                "username",
                "name",
                "points",
                "point",
                "credit",
                "credits",
                "level",
                "group",
                "user_group",
            ] {
                if let Some(v) = data.get(key).filter(|v| v.is_string() || v.is_number()) {
                    safe.insert(key.into(), v.clone());
                }
            }
            Value::Object(safe)
        } else {
            Value::Null
        };
        Ok(json!({"demo":false,"authorized":authorized,"user":user}))
    }
    pub async fn checkin(&self, s: &Settings) -> Result<Value> {
        if s.mode == "demo" {
            return Ok(json!({"demo":true,"message":"演示模式未发送签到请求"}));
        }
        self.gateway(
            s,
            Method::POST,
            "/api/checkin",
            Some(json!({"is_gambler":false})),
        )
        .await
    }
    pub async fn search(
        &self,
        s: &Settings,
        query: &str,
        media_type: &str,
    ) -> Result<Vec<Resource>> {
        self.search_with(s, query, None, media_type).await
    }
    /// `tmdb_id` (or a query that is a bare number / `tmdb:<n>`) queries ONLY that TMDB id.
    /// A title query merges the first 4 TMDB matches.
    pub async fn search_with(
        &self,
        s: &Settings,
        query: &str,
        tmdb_id: Option<&str>,
        media_type: &str,
    ) -> Result<Vec<Resource>> {
        let is_id = |v: &str| !v.is_empty() && v.len() <= 12 && v.bytes().all(|b| b.is_ascii_digit());
        if let Some(t) = tmdb_id {
            if !is_id(t.trim()) {
                return Err(AppError::bad("tmdb_id 必须是数字"));
            }
        }
        if s.mode == "demo" {
            return Ok(demo_resources(tmdb_id.unwrap_or(query), media_type));
        }
        let mut ids = vec![];
        let query = query.trim();
        let id = tmdb_id.map(str::trim).unwrap_or_else(|| query.strip_prefix("tmdb:").unwrap_or(query));
        if is_id(id) {
            ids.push(id.to_string());
        } else {
            if s.tmdb_api_key.is_empty() {
                return Err(AppError::bad(
                    "按片名搜索需要 TMDB API Key；也可以直接输入 tmdb:数字ID",
                ));
            }
            let response = self
                .http
                .get(format!("{}/3/search/{media_type}", self.tmdb_base))
                .query(&[
                    ("api_key", s.tmdb_api_key.as_str()),
                    ("query", query),
                    ("language", "zh-CN"),
                ])
                .send()
                .await
                .map_err(|_| AppError::upstream("TMDB 搜索请求失败"))?;
            let v = read_json(response, "TMDB").await?;
            if let Some(items) = v.get("results").and_then(Value::as_array) {
                for item in items.iter().take(4) {
                    if let Some(id) = item.get("id").and_then(Value::as_u64) {
                        ids.push(id.to_string());
                    }
                }
            }
        }
        let mut result = vec![];
        if ids.len() == 1 {
            let id = &ids[0];
            let v = self
                .gateway(s, Method::GET, &format!("/api/resources/{media_type}/{id}"), None)
                .await?;
            let mut resources = normalize_resources(&v);
            let mut seen = HashSet::with_capacity(resources.len());
            for mut r in resources.drain(..) {
                if seen.insert(r.slug.clone()) {
                    r.tmdb_id = id.clone();
                    r.media_type = media_type.to_string();
                    result.push(r);
                }
            }
        } else if !ids.is_empty() {
            let shared = Arc::new(s.clone());
            let mut tasks = tokio::task::JoinSet::new();
            for id in ids {
                let p = self.clone();
                let s = shared.clone();
                let ty = media_type.to_string();
                tasks.spawn(async move {
                    let v = p
                        .gateway(&s, Method::GET, &format!("/api/resources/{ty}/{id}"), None)
                        .await?;
                    let mut resources = normalize_resources(&v);
                    for r in &mut resources {
                        r.tmdb_id = id.clone();
                        r.media_type = ty.clone();
                    }
                    Ok::<_, AppError>(resources)
                });
            }
            let mut seen = HashSet::new();
            while let Some(res) = tasks.join_next().await {
                for item in res.map_err(|_| AppError::upstream("资源查询任务失败"))?? {
                    if seen.insert(item.slug.clone()) {
                        result.push(item);
                    }
                }
            }
        }
        // Empty relay result stays an explicit empty list (never substitute demo / third-party data).
        result.sort_by(|a, b| {
            (
                !a.selectable,
                !a.is_unlocked,
                a.unlock_points.unwrap_or(i64::MAX),
                a.title.as_str(),
            )
                .cmp(&(
                    !b.selectable,
                    !b.is_unlocked,
                    b.unlock_points.unwrap_or(i64::MAX),
                    b.title.as_str(),
                ))
        });
        Ok(result)
    }
    pub async fn detail(&self, s: &Settings, slug: &str) -> Result<Value> {
        if s.mode == "demo" {
            return Ok(json!({"data":{"unlock_points":0,"is_unlocked":true}}));
        }
        self.gateway(
            s,
            Method::GET,
            &format!("/api/shares/{}", encode_segment(slug)),
            None,
        )
        .await
    }
    pub async fn unlock(&self, s: &Settings, slug: &str) -> Result<String> {
        if s.mode == "demo" {
            return Ok("https://115.com/s/demo_share?password=demo".into());
        }
        let v = self
            .gateway(
                s,
                Method::POST,
                "/api/resources/unlock",
                Some(json!({"slug":slug})),
            )
            .await?;
        let data = v.get("data").unwrap_or(&v);
        let raw = text(data, &["full_url", "url"]);
        if raw.is_empty() {
            return Err(AppError::upstream("解锁响应未包含分享链接，请核对资源状态"));
        }
        let mut url =
            Url::parse(raw.trim()).map_err(|_| AppError::upstream("解锁返回的分享地址无效"))?;
        let code = text(data, &["access_code", "receive_code", "password"]);
        if !code.is_empty()
            && !url.query_pairs().any(|(k, _)| {
                matches!(
                    k.as_ref(),
                    "password" | "pwd" | "receive_code" | "access_code"
                )
            })
        {
            url.query_pairs_mut().append_pair("password", &code);
        }
        Ok(url.into())
    }
    pub async fn receive_115(
        &self,
        s: &Settings,
        share_url: &str,
        target_cid: &str,
    ) -> Result<Vec<ShareEntry>> {
        let share = parse_115_share(share_url)?;
        let root = self.share_root(s, &share).await?;
        self.receive_entries(s, &share, target_cid, &root).await?;
        Ok(root)
    }
    pub(crate) async fn share_root(&self, s: &Settings, share: &(String, String)) -> Result<Vec<ShareEntry>> {
        if s.mode == "demo" {
            return Ok((1..=3)
                .map(|i| ShareEntry { id: format!("{i}"), name: format!("demo-{i}.mkv"), is_dir: false, size: 0, sha1: String::new() })
                .collect());
        }
        self.share_dir(share, "0", &mut 120).await
    }
    pub(crate) async fn share_files(&self, share: &(String, String), mut entries: Vec<ShareEntry>) -> Result<Vec<ShareEntry>> {
        let mut budget = 120;
        let mut dirs = HashSet::new();
        let mut ids = HashSet::new();
        let mut files = Vec::new();
        while let Some(entry) = entries.pop() {
            if entry.is_dir {
                if !dirs.insert(entry.id.clone()) {
                    return Err(AppError::upstream("115 分享目录结构重复或已变化"));
                }
                entries.extend(self.share_dir(share, &entry.id, &mut budget).await?);
            } else if ids.insert(entry.id.clone()) {
                files.push(entry);
            } else {
                return Err(AppError::upstream("115 分享文件列表重复或已变化"));
            }
        }
        Ok(files)
    }
    async fn share_dir(&self, (share_code, receive_code): &(String, String), cid: &str, budget: &mut usize) -> Result<Vec<ShareEntry>> {
        let mut seen = HashSet::new();
        let mut entries: Vec<ShareEntry> = vec![];
        let mut offset = 0usize;
        let mut expected = None;
        let url = format!("{}/share/snap", self.share_base);
        while *budget > 0 {
            *budget -= 1;
            let response = self
                .http
                .get(&url)
                .header("Referer", &self.share_base)
                .query(&[
                    ("share_code", share_code.as_str()),
                    ("receive_code", receive_code.as_str()),
                    ("cid", cid),
                    ("offset", &offset.to_string()),
                    ("limit", "100"),
                    ("app_ver", "99.99.99.99"),
                ])
                .send()
                .await
                .map_err(|_| AppError::upstream("读取 115 分享列表失败"))?;
            let value = read_json(response, "115 分享").await?;
            check_success(&value, "115 分享").map_err(|_| AppError::upstream("115 分享不可读取，请检查链接是否仍有效"))?;
            let data = value.get("data").unwrap_or(&value);
            let list = data
                .get("list")
                .and_then(Value::as_array)
                .ok_or_else(|| AppError::upstream("115 分享响应缺少文件列表"))?;
            for item in list {
                // Files carry a non-zero `fid` (a single-file share has cid 0); folders are
                // identified by their own `cid` and have no fid.
                let fid = text(item, &["fid", "file_id"]);
                let (id, is_dir) = if !fid.is_empty() && fid != "0" {
                    (fid, false)
                } else {
                    (text(item, &["cid"]), true)
                };
                if id == "0" || !crate::models::valid_cid(&id) {
                    return Err(AppError::upstream("115 分享返回了无效的条目 ID"));
                }
                if !seen.insert(id.clone()) {
                    if cid == "0" { continue; }
                    return Err(AppError::upstream("115 分享返回了重复的条目 ID"));
                }
                entries.push(ShareEntry {
                    id,
                    name: text(item, &["n", "file_name", "name"]),
                    is_dir,
                    size: item.get("s").or_else(|| item.get("size")).and_then(|v| v.as_i64().or_else(|| v.as_str()?.parse().ok())).unwrap_or(0),
                    sha1: file_hash(item),
                });
            }
            offset += list.len();
            let count = data.get("count").and_then(|v| v.as_u64().or_else(|| v.as_str()?.parse().ok()));
            if let Some(count) = count {
                if expected.is_some_and(|n| n != count) || offset as u64 > count {
                    return Err(AppError::upstream("115 分享分页期间发生变化"));
                }
                if offset as u64 == count {
                    return Ok(entries);
                }
                expected = Some(count);
            } else if expected.is_none() && list.len() < 100 {
                return Ok(entries);
            }
            if list.is_empty() {
                return Err(AppError::upstream("115 分享分页提前结束"));
            }
        }
        Err(AppError::bad("115 分享扫描超过分页上限"))
    }
    /// Returns false for the legacy "no need to receive again" response, which does not confirm
    /// which files arrived and therefore cannot establish a receipt history.
    pub(crate) async fn receive_entries(
        &self, s: &Settings, (share_code, receive_code): &(String, String), target_cid: &str, entries: &[ShareEntry],
    ) -> Result<bool> {
        if entries.is_empty() {
            return Err(AppError::bad("分享没有可转存的文件"));
        }
        if s.mode == "demo" {
            return Ok(true);
        }
        if s.cookie_115.is_empty() {
            return Err(AppError::bad("请先配置 115 Cookie"));
        }
        let ids = entries.iter().map(|entry| entry.id.as_str()).collect::<BTreeSet<_>>().into_iter().collect::<Vec<_>>().join(",");
        let response = self
            .http
            .post(format!("{}/share/receive", self.share_base))
            .header("Cookie", &s.cookie_115)
            .header("Referer", &self.share_base)
            .form(&[
                ("share_code", share_code.as_str()),
                ("receive_code", receive_code.as_str()),
                ("file_id", ids.as_str()),
                ("cid", target_cid),
            ])
            .send()
            .await
            .map_err(|_| AppError::upstream("115 接收响应未收到，请在网盘中核对结果"))?;
        let v = read_json(response, "115 转存").await?;
        if text(&v, &["error", "message", "msg"]).contains("无需重复接收") {
            return Ok(false);
        }
        check_success(&v, "115 转存").map_err(|_| AppError::upstream("115 未确认接收成功，请在网盘中核对结果"))?;
        if v.get("state").and_then(Value::as_bool) != Some(true) {
            return Err(AppError::upstream(
                "115 接收响应缺少成功标识，请在网盘中核对结果",
            ));
        }
        Ok(true)
    }
    /// List the newest entries of a 115 folder with the user's cookie (read-only).
    pub async fn list_115_dir(&self, s: &Settings, cid: &str, limit: usize) -> Result<Vec<Value>> {
        self.list_115_files(s, cid, limit, false).await
    }
    pub(crate) async fn receive_snapshot(&self, s: &Settings, cid: &str) -> Result<Vec<Value>> {
        if s.mode == "demo" { return Ok(vec![]); }
        self.list_115_files(s, cid, 1150, true).await
    }
    async fn list_115_files(&self, s: &Settings, cid: &str, limit: usize, complete: bool) -> Result<Vec<Value>> {
        let response = self
            .http
            .get(format!("{}/files", self.share_base))
            .header("Cookie", &s.cookie_115)
            .header("Referer", &self.share_base)
            .query(&[
                ("aid", "1"),
                ("cid", cid),
                ("offset", "0"),
                ("limit", &limit.to_string()),
                ("show_dir", "1"),
                ("o", "user_ptime"),
                ("asc", "0"),
                ("format", "json"),
            ])
            .send()
            .await
            .map_err(|_| AppError::upstream("列出 115 目标目录失败"))?;
        let v = read_json(response, "115 目录").await?;
        check_success(&v, "115 目录")?;
        let items = v.get("data").and_then(Value::as_array)
            .ok_or_else(|| AppError::upstream("115 目录响应缺少文件列表"))?;
        let count = v.get("count").and_then(|n| n.as_u64().or_else(|| n.as_str()?.parse().ok()));
        if complete && (items.len() >= limit || count.is_some_and(|n| n != items.len() as u64)) {
            return Err(AppError::upstream("目标目录列表不完整，无法可靠确认新增文件"));
        }
        Ok(items.clone())
    }
    /// Only a unique new local item can be reported as the result of the receive.
    pub(crate) async fn resolve_received(
        &self,
        s: &Settings,
        entries: &[ShareEntry],
        target_cid: &str,
        before: &[Value],
    ) -> Result<Vec<ReceivedItem>> {
        let mut out: Vec<ReceivedItem> = entries
            .iter()
            .map(|e| ReceivedItem {
                name: e.name.clone(),
                is_dir: e.is_dir,
                share_id: e.id.clone(),
                local_id: String::new(),
                parent_cid: target_cid.into(),
                size: e.size,
            })
            .collect();
        if s.mode == "demo" {
            for (i, r) in out.iter_mut().enumerate() {
                r.local_id = format!("900000000000000{i}");
            }
            return Ok(out);
        }
        let old: HashSet<_> = before.iter().map(local_entry_id).collect();
        let mut entry_names = HashMap::<(bool, &str), usize>::new();
        for e in entries {
            *entry_names.entry((e.is_dir, e.name.as_str())).or_default() += 1;
        }
        for attempt in 0..3 {
            if attempt > 0 {
                tokio::time::sleep(self.resolve_delay).await;
            }
            let listing = self.receive_snapshot(s, target_cid).await?;
            let mut by_key = HashMap::<(bool, String), Vec<(String, String, i64)>>::new();
            for item in &listing {
                let (is_dir, id) = local_entry_id(item);
                if id == "0" || !crate::models::valid_cid(&id) || old.contains(&(is_dir, id.clone())) {
                    continue;
                }
                let name = text(item, &["n", "file_name", "name"]);
                if name.is_empty() {
                    continue;
                }
                let sha1 = file_hash(item);
                let size = item
                    .get("s")
                    .and_then(|v| v.as_i64().or_else(|| v.as_str()?.parse().ok()))
                    .unwrap_or(0);
                by_key.entry((is_dir, name)).or_default().push((id, sha1, size));
            }
            for (r, entry) in out.iter_mut().zip(entries) {
                r.local_id.clear();
                if r.name.is_empty() || entry_names[&(r.is_dir, entry.name.as_str())] != 1 {
                    continue;
                }
                if let Some(cands) = by_key.get(&(r.is_dir, r.name.clone())) {
                    let mut matches = cands
                        .iter()
                        .filter(|(_, sha1, _)| entry.sha1.is_empty() || *sha1 == entry.sha1);
                    if let (Some((id, _, size)), None) = (matches.next(), matches.next()) {
                        r.local_id = id.clone();
                        if r.size == 0 {
                            r.size = *size;
                        }
                    }
                }
            }
            if out.iter().all(|r| !r.local_id.is_empty() || r.name.is_empty()) {
                break;
            }
        }
        Ok(out)
    }

    /// A success flag alone does not prove which files landed. Check the content hashes in
    /// the newly created local trees; count duplicate hashes rather than treating them as a set.
    pub(crate) async fn confirm_contents(
        &self, s: &Settings, roots: &[ReceivedItem], files: &[ShareEntry],
    ) -> Result<bool> {
        if s.mode == "demo" { return Ok(true); }
        if roots.iter().any(|item| item.local_id.is_empty()) || files.iter().any(|file| file.sha1.is_empty()) {
            return Ok(false);
        }
        let mut expected = HashMap::<&str, usize>::new();
        let mut file_sha1 = HashMap::<&str, &str>::with_capacity(files.len());
        for file in files {
            *expected.entry(file.sha1.as_str()).or_default() += 1;
            file_sha1.insert(file.id.as_str(), file.sha1.as_str());
        }
        let mut remaining = files.len();
        // Root file hashes were checked by resolve_received. Count only independently seen IDs.
        for root in roots.iter().filter(|item| !item.is_dir) {
            let Some(sha1) = file_sha1.get(root.share_id.as_str()) else {
                return Ok(false);
            };
            let Some(count) = expected.get_mut(sha1) else {
                return Ok(false);
            };
            if *count == 0 {
                return Ok(false);
            }
            *count -= 1;
            remaining -= 1;
        }
        let mut dirs: Vec<_> = roots.iter().filter(|item| item.is_dir).map(|item| item.local_id.clone()).collect();
        let mut seen = HashSet::new();
        let mut seen_files: HashSet<_> = roots.iter().filter(|item| !item.is_dir).map(|item| item.local_id.clone()).collect();
        while remaining > 0 {
            let Some(cid) = dirs.pop() else { return Ok(false) };
            if seen.len() == 120 || !seen.insert(cid.clone()) { return Ok(false); }
            for item in self.receive_snapshot(s, &cid).await? {
                let (is_dir, id) = local_entry_id(&item);
                if id == "0" || !crate::models::valid_cid(&id) { return Ok(false); }
                if is_dir {
                    dirs.push(id);
                } else if seen_files.insert(id) {
                    if let Some(count) = expected.get_mut(file_hash(&item).as_str()) {
                        if *count > 0 {
                            *count -= 1;
                            remaining -= 1;
                        }
                    }
                }
            }
        }
        Ok(true)
    }
}

fn local_entry_id(item: &Value) -> (bool, String) {
    let fid = text(item, &["fid", "file_id"]);
    if fid.is_empty() || fid == "0" { (true, text(item, &["cid"])) } else { (false, fid) }
}

fn file_hash(item: &Value) -> String {
    let hash = text(item, &["sha", "sha1"]);
    if hash.len() == 40 && hash.bytes().all(|b| b.is_ascii_hexdigit()) { hash.to_ascii_lowercase() } else { String::new() }
}
impl Default for Providers {
    fn default() -> Self {
        Self::new()
    }
}

pub fn canonical(
    method: &str,
    url: &Url,
    install_id: &str,
    timestamp: &str,
    nonce: &str,
    body: &[u8],
) -> String {
    let mut pairs = url
        .query_pairs()
        .filter(|(k, _)| k != "sig" && k != "signature")
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect::<Vec<_>>();
    pairs.sort();
    let mut serializer = url::form_urlencoded::Serializer::new(String::new());
    for (k, v) in pairs {
        serializer.append_pair(&k, &v);
    }
    let query = serializer.finish();
    format!(
        "{}\n{}\n{}\n{}\n{}\n{}\n{}",
        method.to_uppercase(),
        url.path(),
        query,
        install_id,
        timestamp,
        nonce,
        hex::encode(Sha256::digest(body))
    )
}
pub fn sign(secret: &str, canonical: &str) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("HMAC key");
    mac.update(canonical.as_bytes());
    hex::encode(mac.finalize().into_bytes())
}
fn encode_segment(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes())
        .collect::<String>()
        .replace('+', "%20")
}
pub fn valid_slug(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 200
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}
pub fn parse_115_share(raw: &str) -> Result<(String, String)> {
    let u = Url::parse(raw).map_err(|_| AppError::bad("115 分享地址无效"))?;
    let host = u.host_str().unwrap_or("");
    if !["115.com", "115cdn.com", "anxia.com"].iter().any(|d| {
        host == *d
            || (host.len() > d.len()
                && host.ends_with(d)
                && host.as_bytes()[host.len() - d.len() - 1] == b'.')
    })
        || !matches!(u.scheme(), "https" | "http")
        || !u.username().is_empty()
        || u.password().is_some()
    {
        return Err(AppError::bad("解锁返回的链接不属于 115 分享"));
    }
    let segments = u
        .path_segments()
        .map(|s| s.collect::<Vec<_>>())
        .unwrap_or_default();
    if segments.len() < 2 || segments[0] != "s" || !valid_slug(segments[1]) {
        return Err(AppError::bad("115 分享码无效"));
    }
    let code = ["password", "pwd", "receive_code", "access_code"]
        .iter()
        .find_map(|key| {
            u.query_pairs()
                .find(|(k, _)| k == *key)
                .map(|(_, v)| v.into_owned())
        })
        .unwrap_or_default();
    Ok((segments[1].into(), code))
}
pub fn text(v: &Value, keys: &[&str]) -> String {
    keys.iter()
        .find_map(|k| {
            v.get(*k).and_then(|v| match v {
                Value::String(s) if !s.is_empty() => Some(s.clone()),
                Value::Number(n) => Some(n.to_string()),
                _ => None,
            })
        })
        .unwrap_or_default()
}
pub fn points(v: &Value) -> Option<i64> {
    for key in [
        "actual_unlock_points",
        "unlock_points",
        "need_points",
        "cost_points",
    ] {
        if let Some(value) = v.get(key) {
            if let Some(n) = value
                .as_i64()
                .or_else(|| value.as_str().and_then(|s| s.parse().ok()))
            {
                return Some(n);
            }
        }
    }
    None
}
pub fn owned(v: &Value) -> bool {
    v.get("is_unlocked")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || v.get("already_owned")
            .and_then(Value::as_bool)
            .unwrap_or(false)
}
/// Known pan-type group keys used by relay responses that group results by drive.
const PAN_KEYS: &[&str] = &["115", "quark", "baidu", "alipan", "aliyun", "xunlei", "189", "139", "ed2k", "magnet", "uc", "123"];
fn raw(v: &Value, keys: &[&str]) -> Value {
    keys.iter()
        .filter_map(|k| v.get(*k))
        .find(|x| !x.is_null() && x.as_str() != Some(""))
        .cloned()
        .unwrap_or(Value::Null)
}
fn flat(v: &Value) -> String {
    use std::fmt::Write;
    match v {
        Value::Array(a) => {
            let mut out = String::new();
            for (i, x) in a.iter().enumerate() {
                if i > 0 {
                    out.push_str(" / ");
                }
                match x {
                    Value::String(s) => out.push_str(s),
                    other => {
                        let _ = write!(out, "{other}");
                    }
                }
            }
            out
        }
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}
/// Normalize relay resource lists. Every resource with a valid slug is kept, including non-115
/// drives (`selectable: false`); array fields are preserved verbatim.
pub fn normalize_resources(v: &Value) -> Vec<Resource> {
    fn walk(v: &Value, hint: &str, out: &mut Vec<Resource>, depth: usize) {
        if depth > 12 || out.len() >= 500 {
            return;
        }
        if let Some(items) = v.as_array() {
            for item in items {
                walk(item, hint, out, depth + 1);
            }
            return;
        }
        let Some(map) = v.as_object() else {
            return;
        };
        let mut slug = text(v, &["slug", "resource_slug", "share_slug"]);
        let source_url = text(v, &["hdhive_url", "resource_url", "source_url"]);
        if slug.is_empty() && !source_url.is_empty() {
            if let Ok(u) = Url::parse(&source_url) {
                slug = u
                    .path_segments()
                    .and_then(|mut s| s.rfind(|v| !v.is_empty()))
                    .unwrap_or("")
                    .into();
            }
        }
        if valid_slug(&slug) {
            let mut pan_type = text(
                v,
                &["pan_type", "website", "website_code", "resource_website", "provider", "disk_type"],
            );
            if pan_type.is_empty() {
                pan_type = hint.into();
            }
            let provider = if pan_type.contains("115") {
                "115".to_string()
            } else if pan_type.is_empty() {
                "unknown".to_string()
            } else {
                pan_type.to_lowercase()
            };
            let video_resolution = raw(v, &["video_resolution", "resolution"]);
            let source = raw(v, &["source", "video_source"]);
            let share_size = raw(v, &["share_size", "size", "file_size"]);
            let mut quality = text(v, &["quality", "version"]);
            if quality.is_empty() {
                quality = flat(&video_resolution);
            }
            out.push(Resource {
                slug,
                title: text(v, &["title", "name", "resource_title", "file_name"]),
                selectable: provider == "115",
                provider,
                pan_type,
                source_url,
                unlock_points: points(v),
                is_unlocked: owned(v),
                quality,
                size: flat(&share_size),
                tmdb_id: String::new(),
                media_type: String::new(),
                share_size,
                video_resolution,
                source,
                subtitle_language: raw(v, &["subtitle_language", "subtitle_languages"]),
                subtitle_type: raw(v, &["subtitle_type", "subtitle_types"]),
                remark: text(v, &["remark", "note", "description"]),
                origin: "relay".into(),
            });
            return;
        }
        for (k, item) in map {
            if item.is_object() || item.is_array() {
                let next = PAN_KEYS
                    .iter()
                    .find(|p| k.eq_ignore_ascii_case(p) || (**p == "115" && k.contains("115")));
                walk(item, next.copied().unwrap_or(hint), out, depth + 1);
            }
        }
    }
    let mut result = vec![];
    walk(v, "", &mut result, 0);
    result
}
pub(crate) async fn read_json(mut response: Response, label: &str) -> Result<Value> {
    const MAX_BYTES: usize = 4 * 1024 * 1024;
    let status = response.status();
    if response.content_length().is_some_and(|n| n > MAX_BYTES as u64) {
        return Err(AppError::upstream(format!("{label} 响应过大")));
    }
    let cap = response.content_length().map(|n| n as usize).unwrap_or(0).min(MAX_BYTES);
    let mut bytes = Vec::with_capacity(cap);
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| AppError::upstream(format!("{label} 响应读取失败")))?
    {
        if bytes.len() + chunk.len() > MAX_BYTES {
            return Err(AppError::upstream(format!("{label} 响应过大")));
        }
        bytes.extend_from_slice(&chunk);
    }
    if !status.is_success() {
        return Err(AppError::upstream(format!(
            "{label} 返回 HTTP {}",
            status.as_u16()
        )));
    }
    serde_json::from_slice(&bytes)
        .map_err(|_| AppError::upstream(format!("{label} 返回了非 JSON 内容")))
}
fn check_success(v: &Value, label: &str) -> Result<()> {
    let failed = v.get("success").and_then(Value::as_bool) == Some(false)
        || v.get("state").and_then(Value::as_bool) == Some(false);
    let code = text(v, &["code"]);
    let explicit_success = v.get("success").and_then(Value::as_bool) == Some(true)
        || v.get("state").and_then(Value::as_bool) == Some(true);
    if failed || (!explicit_success && !code.is_empty() && code != "200" && code != "0") {
        let code = if code.len() < 50 { code } else { String::new() };
        let detail = text(v, &["error", "message", "msg", "errno"]);
        return Err(AppError::upstream(format!(
            "{label} 操作未成功（{code}{}{}），请检查授权、积分或账号状态",
            if detail.is_empty() { "" } else { " · " },
            detail
        )));
    }
    Ok(())
}
pub fn demo_resources(query: &str, media_type: &str) -> Vec<Resource> {
    let title = if query.contains("星际") || query.to_lowercase().contains("interstellar") {
        "星际穿越"
    } else if query.contains("绝命") || media_type == "tv" {
        "绝命毒师"
    } else {
        "沙丘：第二部"
    };
    [
        ("demo_2160", "115", "2160p REMUX · Dolby Vision", "2160P", "REMUX", Some(0), "82.4 GB", "原盘 REMUX，含国语"),
        ("demo_4k", "115", "2160p WEB-DL · HDR10", "2160P", "WEB-DL", Some(2), "24.6 GB", ""),
        ("demo_1080", "115", "1080p BluRay · x265", "1080P", "BluRay", Some(4), "9.8 GB", ""),
        ("demo_quark", "quark", "1080p WEB-DL", "1080P", "WEB-DL", Some(1), "6.1 GB", "夸克网盘，不可转存到 115"),
    ]
    .into_iter()
    .map(|(slug, pan, quality, res, src, p, size, remark)| Resource {
        slug: slug.into(),
        title: format!("{title} · {quality}"),
        provider: pan.into(),
        pan_type: pan.into(),
        selectable: pan == "115",
        source_url: String::new(),
        unlock_points: p,
        is_unlocked: p == Some(0),
        quality: quality.into(),
        size: size.into(),
        tmdb_id: "693134".into(),
        media_type: media_type.into(),
        share_size: json!(size),
        video_resolution: json!([res]),
        source: json!([src]),
        subtitle_language: json!(["简体中文", "English"]),
        subtitle_type: json!(["内嵌"]),
        remark: remark.into(),
        origin: "relay".into(),
    })
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, extract::Query, routing::get};
    use std::collections::HashMap as StdHashMap;

    #[tokio::test]
    async fn resolve_received_and_confirm_contents_handle_many_items_and_duplicate_hashes() {
        let dup_sha = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let uniq_sha = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

        let mut entries = Vec::new();
        let mut folder_items = Vec::new();
        let mut root_listing = Vec::new();

        // Pre-existing file with identical name & sha1 in target folder (must be ignored via `before`).
        let pre_existing = json!({"fid":"999","n":"ep01.mkv","sha":dup_sha,"s":100});
        root_listing.push(pre_existing.clone());

        // 30 root files (2 with identical sha1) + 1 folder containing 20 files (including duplicate sha1).
        for i in 1..=30usize {
            let sha = if i <= 2 { dup_sha.to_string() } else { format!("{i:040x}") };
            let name = format!("root-{i:02}.mkv");
            entries.push(ShareEntry {
                id: format!("{i}"),
                name: name.clone(),
                is_dir: false,
                size: 100 + i as i64,
                sha1: sha.clone(),
            });
            root_listing.push(json!({"fid":format!("{}", 1000 + i),"n":name,"sha":sha,"s":100 + i}));
        }
        entries.push(ShareEntry {
            id: "500".into(),
            name: "Season".into(),
            is_dir: true,
            size: 0,
            sha1: String::new(),
        });
        root_listing.push(json!({"cid":"2500","n":"Season"}));

        let mut all_files: Vec<ShareEntry> = entries
            .iter()
            .filter(|e| !e.is_dir)
            .cloned()
            .collect();
        for i in 1..=20usize {
            let sha = if i == 1 { dup_sha } else { uniq_sha }.to_string();
            let name = format!("ep{i:02}.mkv");
            all_files.push(ShareEntry {
                id: format!("{}", 600 + i),
                name: name.clone(),
                is_dir: false,
                size: 200,
                sha1: sha.clone(),
            });
            folder_items.push(json!({"fid":format!("{}", 3000 + i),"n":name,"sha":sha,"s":200}));
        }

        let app = Router::new().route(
            "/files",
            get(move |Query(q): Query<StdHashMap<String, String>>| {
                let root_listing = root_listing.clone();
                let folder_items = folder_items.clone();
                async move {
                    let data = match q.get("cid").map(String::as_str) {
                        Some("2500") => folder_items,
                        _ => root_listing,
                    };
                    axum::Json(json!({"state":true,"data":data}))
                }
            }),
        );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        let srv = tokio::spawn(async move { axum::serve(l, app).await.unwrap() });

        let mut p = Providers::with_share_base(base);
        p.resolve_delay = Duration::ZERO;
        let s = Settings {
            mode: "gateway".into(),
            cookie_115: "UID=1".into(),
            ..Default::default()
        };

        let resolved = p
            .resolve_received(&s, &entries, "42", &[pre_existing])
            .await
            .unwrap();
        assert_eq!(resolved.len(), 31);
        assert!(resolved.iter().all(|r| !r.local_id.is_empty()));
        assert_eq!(resolved.last().unwrap().local_id, "2500");

        assert!(p.confirm_contents(&s, &resolved, &all_files).await.unwrap());

        // Missing one expected duplicate hash must fail confirmation.
        let mut extra = all_files.clone();
        extra.push(ShareEntry {
            id: "9999".into(),
            name: "missing.mkv".into(),
            is_dir: false,
            size: 1,
            sha1: dup_sha.into(),
        });
        assert!(!p.confirm_contents(&s, &resolved, &extra).await.unwrap());

        srv.abort();
    }
}
