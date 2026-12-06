use crate::{
    error::{AppError, Result},
    models::{FileHistory, Job, ReceivedItem, Resource, Settings, Subscription, valid_cid},
    providers::{Providers, ShareEntry, owned, parse_115_share, points, valid_slug},
    store::{Store, now},
};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::sync::Arc;
use tokio::sync::Mutex;

pub struct Engine {
    pub store: Store,
    pub providers: Providers,
    pub config_lock: Mutex<()>,
    pub qr: crate::qrlogin::QrSessions,
    pub tg: crate::telegram::Telegram,
    pub wake: tokio::sync::Notify,
    pub settings_changed: tokio::sync::Notify,
}
impl Engine {
    pub fn new(store: Store) -> Self {
        Self::with_providers(store, Providers::new())
    }
    pub fn with_providers(store: Store, providers: Providers) -> Self {
        Self {
            store,
            providers,
            config_lock: Mutex::new(()),
            qr: Default::default(),
            tg: Default::default(),
            wake: tokio::sync::Notify::new(),
            settings_changed: tokio::sync::Notify::new(),
        }
    }
    /// Queue a transfer of a caller-selected version.
    /// * `target_cid`: empty = 115 root (`0`).
    /// * `max_points`: `None` = the price the caller saw for this version (re-checked right before
    ///   unlocking; a higher live price skips the job), or the settings default when the price was unknown.
    pub async fn enqueue_opt(
        &self,
        resource: Resource,
        target_cid: Option<String>,
        max_points: Option<i64>,
        subscription_id: Option<String>,
    ) -> Result<Option<Job>> {
        let target_cid = target_cid.map(|c| c.trim().to_string()).filter(|c| !c.is_empty()).unwrap_or_else(|| "0".into());
        let max_points = match max_points {
            Some(v) => v,
            None => match resource.unlock_points {
                Some(p) if p >= 0 => p,
                _ => self.store.settings_arc().await?.default_max_points,
            },
        };
        self.enqueue(resource, target_cid, max_points, subscription_id).await
    }
    pub async fn enqueue(
        &self,
        resource: Resource,
        target_cid: String,
        max_points: i64,
        subscription_id: Option<String>,
    ) -> Result<Option<Job>> {
        self.enqueue_transfer(resource, target_cid, max_points, subscription_id, false).await
    }
    pub async fn enqueue_incremental(&self, resource: Resource, target_cid: String) -> Result<Option<Job>> {
        self.enqueue_transfer(resource, target_cid, 0, None, true).await
    }
    async fn enqueue_transfer(
        &self,
        resource: Resource,
        target_cid: String,
        max_points: i64,
        subscription_id: Option<String>,
        incremental: bool,
    ) -> Result<Option<Job>> {
        if !resource.selectable {
            return Err(AppError::bad(format!("{} 资源不能转存到 115", if resource.pan_type.is_empty() { resource.provider.as_str() } else { resource.pan_type.as_str() })));
        }
        if resource.provider != "115"
            || !valid_slug(&resource.slug)
            || !valid_cid(&target_cid)
            || !(0..=1000).contains(&max_points)
        {
            return Err(AppError::bad("资源标识、网盘类型或转存配置无效"));
        }
        let s = self.store.settings_arc().await?;
        let key = account_key(&s);
        let job = Job {
            id: uuid::Uuid::new_v4().to_string(),
            resource,
            target_cid,
            max_points,
            subscription_id,
            status: "queued".into(),
            message: "等待处理".into(),
            created_at: now(),
            updated_at: now(),
            mode: s.mode.clone(),
            account_key: key,
            incremental,
            file_history: None,
            received: vec![],
        };
        if self.store.enqueue(&job).await? {
            self.wake.notify_one();
            self.store
                .activity("queued", &format!("已加入队列：{}", job.resource.title))
                .await?;
            Ok(Some(job))
        } else {
            Ok(None)
        }
    }
    async fn update(
        &self,
        job: &mut Job,
        status: &str,
        message: impl Into<String>,
    ) -> anyhow::Result<()> {
        job.status = status.into();
        job.message = message.into();
        job.updated_at = now();
        self.store.save_job(job).await?;
        if matches!(status, "success" | "failed" | "skipped" | "needs_review") {
            let chat = self.tg.chat_for_job(&job.id);
            crate::telegram::notify_job(
                self,
                chat,
                &job.id,
                status,
                &job.message,
                &job.resource.title,
            )
            .await;
        }
        Ok(())
    }
    pub async fn execute_job(&self, mut job: Job) -> anyhow::Result<()> {
        job.status = "checking".into();
        job.message = "检查资源和转存条件".into();
        job.updated_at = now();
        if !self.store.claim_job(&job).await? {
            return Ok(());
        }
        let settings = self.store.settings_arc().await?;
        if account_key(&settings) != job.account_key {
            let status = if job.incremental { "failed" } else { "needs_review" };
            self.update(
                &mut job,
                status,
                "账号或连接模式已变化，请核对后重新提交",
            )
            .await?;
            return Ok(());
        }
        if job.subscription_id.is_some() {
            // Subscriptions only collect candidates; legacy auto-created jobs never unlock.
            self.update(&mut job, "skipped", "订阅不会自动解锁，请在候选版本中确认后转存")
                .await?;
            return Ok(());
        }
        if settings.mode != "demo" && settings.cookie_115.is_empty() {
            self.update(&mut job, "failed", "尚未配置 115 Cookie，没有发起解锁")
                .await?;
            return Ok(());
        }
        if job.resource.origin == "nullbr" {
            // Feature removed: do not unlock or receive leftover NullBR-queued jobs.
            self.update(&mut job, "skipped", "NullBR 回退已移除，请重新搜索后转存")
                .await?;
            return Ok(());
        }
        if job.incremental {
            return self.execute_incremental(&mut job, &settings).await;
        }
        let detail = match self.providers.detail(&settings, &job.resource.slug).await {
            Ok(v) => v,
            Err(e) => {
                self.update(&mut job, "failed", e.message).await?;
                return Ok(());
            }
        };
        let data = detail.get("data").unwrap_or(&detail);
        // Never spend points on a version that cannot land in 115.
        let pan = crate::providers::text(data, &["pan_type", "website", "provider"]);
        if !pan.is_empty() && !pan.contains("115") {
            self.update(&mut job, "skipped", format!("资源网盘类型为 {pan}，不能转存到 115，未解锁"))
                .await?;
            return Ok(());
        }
        if !owned(data) {
            match points(data) {
                None => {
                    self.update(&mut job, "skipped", "积分未知，已跳过解锁")
                        .await?;
                    return Ok(());
                }
                Some(cost) if cost < 0 || cost > job.max_points => {
                    let cap = job.max_points;
                    self.update(
                        &mut job,
                        "skipped",
                        format!("需要 {cost} 积分，超过上限 {cap}"),
                    )
                    .await?;
                    return Ok(());
                }
                _ => {}
            }
        }
        // Keep the checked account stable throughout external writes.
        let guard = self.config_lock.lock().await;
        if account_key(&*self.store.settings_arc().await?) != job.account_key {
            drop(guard);
            self.update(
                &mut job,
                "needs_review",
                "账号或连接模式已变化，请核对后重新提交",
            )
            .await?;
            return Ok(());
        }
        self.update(&mut job, "unlocking", "正在取得分享链接")
            .await?;
        let link = match self.providers.unlock(&settings, &job.resource.slug).await {
            Ok(link) => link,
            Err(e) => {
                drop(guard);
                self.update(&mut job, "needs_review", e.message).await?;
                return Ok(());
            }
        };
        let share = match parse_115_share(&link) {
            Ok(share) => share,
            Err(e) => {
                drop(guard);
                return self.update(&mut job, "needs_review", e.message).await;
            }
        };
        self.store.save_unlocked_share(job.transfer_scope(), &link).await?;
        self.update(&mut job, "transferring", "正在向 115 接收分享")
            .await?;
        let received = async {
            let root = self.providers.share_root(&settings, &share).await?;
            // Full transfers still send the top-level package. Only seed history when the
            // manifest can be read and the folder contents did not change during the copy.
            let nested = root.iter().any(|e| e.is_dir);
            let (before, target_before) = tokio::join!(
                self.providers.share_files(&share, root.clone()),
                self.providers.receive_snapshot(&settings, &job.target_cid),
            );
            let before = before.ok();
            let target_before = target_before.ok();
            let confirmed = self.providers.receive_entries(&settings, &share, &job.target_cid, &root).await?;
            let files = match (confirmed, before) {
                (true, Some(files)) if !nested || self.providers.share_files(&share, root.clone()).await
                    .is_ok_and(|after| file_history(&share.0, &after).ids == file_history(&share.0, &files).ids) => Some(files),
                _ => None,
            };
            Ok::<_, AppError>((root, target_before, files))
        }.await;
        drop(guard);
        match received {
            Ok((entries, target_before, files)) => {
                self.finish_receive(&mut job, &settings, &entries, target_before.as_deref(), files.as_deref().map(|files| (share.0.as_str(), files))).await?;
            }
            Err(e) => {
                self.update(&mut job, "needs_review", e.message).await?;
                self.store
                    .activity(
                        "review",
                        &format!("{} · 需要核对外部操作结果", job.resource.title),
                    )
                    .await?;
            }
        }
        Ok(())
    }
    async fn execute_incremental(&self, job: &mut Job, settings: &Settings) -> anyhow::Result<()> {
        let Some(link) = self.store.unlocked_share(job.transfer_scope()).await? else {
            return self.update(job, "skipped", "没有已解锁链接缓存，未调用解锁或接收").await;
        };
        let Some(history) = self.store.receipt_history(job.transfer_scope()).await? else {
            return self.update(job, "skipped", "缺少可信的逐文件接收基线，未发起接收").await;
        };
        let files = async {
            let share = parse_115_share(&link)?;
            if history.share != share_fingerprint(&share.0) {
                return Err(AppError::bad("缓存链接的分享已变化，无法确认已有文件"));
            }
            let root = self.providers.share_root(settings, &share).await?;
            let mut files = self.providers.share_files(&share, root).await?;
            files.retain(|file| !history.ids.contains(&file.id));
            Ok::<_, AppError>((share, files))
        }.await;
        let (share, files) = match files {
            Ok(v) => v,
            Err(e) => return self.update(job, "failed", e.message).await,
        };
        if files.is_empty() {
            return self.update(job, "success", "没有新增文件，未发起接收").await;
        }
        if settings.mode != "demo" && files.iter().any(|file| file.name.is_empty() || file.sha1.is_empty()) {
            return self.update(job, "failed", "新增文件缺少名称或 SHA-1，无法确认接收回执，未发起接收").await;
        }
        let mut names = std::collections::BTreeSet::new();
        if files.iter().any(|file| !names.insert(&file.name)) {
            return self.update(job, "failed", "新增文件包含同名条目，无法安全接收到同一目录，未发起接收").await;
        }
        let guard = self.config_lock.lock().await;
        if account_key(&*self.store.settings_arc().await?) != job.account_key {
            drop(guard);
            return self.update(job, "failed", "账号或连接模式已变化，未发起接收").await;
        }
        let target_before = match self.providers.receive_snapshot(settings, &job.target_cid).await {
            Ok(v) => v,
            Err(e) => {
                drop(guard);
                return self.update(job, "failed", e.message).await;
            }
        };
        // Persist the uncertain-write state before sending any request that could copy files.
        self.update(job, "transferring", "正在向 115 接收新增文件").await?;
        let result = self.providers.receive_entries(settings, &share, &job.target_cid, &files).await;
        drop(guard);
        match result {
            Ok(true) => self.finish_receive(job, settings, &files, Some(&target_before), Some((&share.0, &files))).await,
            Ok(false) => self.update(job, "needs_review", "115 未确认哪些新增文件已接收，请核对网盘").await,
            Err(e) => self.update(job, "needs_review", e.message).await,
        }
    }
    async fn finish_receive(&self, job: &mut Job, settings: &Settings, entries: &[ShareEntry], target_before: Option<&[Value]>, manifest: Option<(&str, &[ShareEntry])>) -> anyhow::Result<()> {
        let count = entries.len();
        job.received = entries.iter().map(|e| ReceivedItem {
            name: e.name.clone(), is_dir: e.is_dir, share_id: e.id.clone(),
            parent_cid: job.target_cid.clone(), size: e.size, ..Default::default()
        }).collect();
        if let Some(before) = target_before {
            if let Ok(items) = self.providers.resolve_received(settings, entries, &job.target_cid, before).await {
                job.received = items;
            }
        }
        if let Some((share, files)) = manifest {
            if self.providers.confirm_contents(settings, &job.received, files).await.unwrap_or(false) {
                job.file_history = Some(file_history(share, files));
            }
        }
        if job.incremental && job.file_history.is_none() {
            return self.update(job, "needs_review", "115 返回成功，但未能逐文件确认，请核对网盘；不会重复接收").await;
        }
        let found = job.received.iter().filter(|r| !r.local_id.is_empty()).count();
        let note = format!("本地已定位 {found}/{count} 项");
        let message = if settings.mode == "demo" {
            format!("演示完成：模拟接收 {count} 项，没有发起外部操作")
        } else if job.incremental {
            format!("已接收 {count} 个新增文件 · {note}")
        } else {
            format!("已接收 {count} 个文件或目录 · {note}")
        };
        self.update(job, "success", &message).await?;
        self.store.activity("success", &format!("{} · {message}", job.resource.title)).await?;
        Ok(())
    }
    pub async fn scan(&self, rule: Subscription) -> anyhow::Result<()> {
        let settings = self.store.settings_arc().await?;
        let result = self
            .providers
            .search(&settings, &rule.query, &rule.media_type)
            .await;
        let mut candidates = None;
        let message = match result {
            Err(e) => format!("检查失败：{}", e.message),
            Ok(items) => {
                if account_key(&settings) != account_key(&*self.store.settings_arc().await?) {
                    return Ok(());
                }
                let current = self.store.subscription(&rule.id).await?;
                let Some(rule) = current.filter(|r| {
                    r.enabled && r.query == rule.query && r.media_type == rule.media_type
                }) else {
                    return Ok(());
                };
                let matcher = rule.matcher();
                let matches = items
                    .into_iter()
                    .filter(|r| matcher.matches(r))
                    .collect::<Vec<_>>();
                let count = matches.len();
                // Subscriptions never unlock by themselves (not even 0-point or auto_transfer rules):
                // they record candidate versions; the caller picks one and creates a job.
                candidates = Some(matches.into_iter().take(20).collect());
                format!("匹配 {count} 个候选版本 · 待选择")
            }
        };
        self.store
            .finish_subscription(rule.id, message.clone(), candidates)
            .await?;
        self.store
            .activity("scan", &format!("{} · {message}", rule.name))
            .await?;
        Ok(())
    }
    pub async fn checkin(&self) -> Result<Value> {
        let _guard = self.config_lock.lock().await;
        let mut s = self.store.settings().await?;
        let result = self.providers.checkin(&s).await?;
        s.last_checkin_day = chrono::Local::now().format("%Y-%m-%d").to_string();
        self.store.save_settings(&s).await?;
        self.store
            .activity(
                "checkin",
                if s.mode == "demo" {
                    "演示签到，没有发起外部操作"
                } else {
                    "签到接口已返回成功"
                },
            )
            .await?;
        Ok(result)
    }
    pub async fn run(
        self: Arc<Self>,
        mut stop: tokio::sync::watch::Receiver<bool>,
    ) -> anyhow::Result<()> {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(2));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut next_checkin_retry = 0i64;
        loop {
            if *stop.borrow() {
                return Ok(());
            }
            tokio::select! {
                _ = interval.tick() => {},
                _ = self.wake.notified() => {},
                _ = stop.changed() => { return Ok(()); }
            }
            while !*stop.borrow() {
                let Some(job) = self.store.pending_job().await? else {
                    break;
                };
                if let Err(e) = self.execute_job(job).await {
                    tracing::error!(error=%e,"job persistence failed");
                    return Err(e);
                }
            }
            if *stop.borrow() {
                return Ok(());
            }
            for rule in self.store.due_subscriptions(now(), 3).await? {
                if *stop.borrow() {
                    return Ok(());
                }
                if let Err(e) = self.scan(rule).await {
                    tracing::error!(error=%e,"subscription scan failed");
                }
            }
            if *stop.borrow() {
                return Ok(());
            }
            if let Err(e) = self.cookie_keepalive().await {
                tracing::warn!(error=%e, "cookie keep-alive failed");
            }
            if *stop.borrow() {
                return Ok(());
            }
            let s = self.store.settings_arc().await?;
            let ts = now();
            if s.checkin_enabled && ts >= next_checkin_retry {
                let day = chrono::Local::now().format("%Y-%m-%d").to_string();
                if s.last_checkin_day != day {
                    next_checkin_retry = ts + 3600;
                    if let Err(e) = self.checkin().await {
                        let _ = self
                            .store
                            .activity("error", &format!("签到失败：{}", e.message))
                            .await;
                    }
                }
            }
        }
    }
}
fn share_fingerprint(share_code: &str) -> String {
    hex::encode(Sha256::digest(share_code.as_bytes()))
}
fn file_history(share_code: &str, files: &[ShareEntry]) -> FileHistory {
    FileHistory { share: share_fingerprint(share_code), ids: files.iter().map(|f| f.id.clone()).collect() }
}
pub fn account_key(s: &Settings) -> String {
    hex::encode(Sha256::digest(
        format!(
            "{}\n{}\n{}\n{}\n{}",
            s.mode, s.re0_base_url, s.install_id, s.cookie_115, s.re0_shared_secret
        )
        .as_bytes(),
    ))
}
