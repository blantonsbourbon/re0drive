use crate::models::{Activity, FileHistory, Job, Settings, Subscription};
use anyhow::Result;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use chacha20poly1305::{
    ChaCha20Poly1305, Nonce,
    aead::{Aead, KeyInit, Payload},
};
use rand::RngCore;
use rusqlite::{Connection as SqliteConn, OptionalExtension, params};
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::{
    collections::HashMap,
    path::Path,
    sync::{
        Arc, RwLock,
        atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering},
    },
};
use tokio_rusqlite::Connection;

enum ApiTokenCache {
    Unknown,
    Absent,
    Present {
        hash: String,
        prefix: String,
        created_at: i64,
        last_used: Option<i64>,
    },
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct JobStats {
    pub pending: i64,
    pub success: i64,
    pub review: i64,
    pub subscriptions: usize,
}

#[derive(Clone)]
pub struct Store {
    db: Connection,
    key: Arc<[u8; 32]>,
    settings_cache: Arc<RwLock<Option<Arc<Settings>>>>,
    sessions_cache: Arc<RwLock<HashMap<String, i64>>>,
    api_token_cache: Arc<RwLock<ApiTokenCache>>,
    has_pending_jobs: Arc<AtomicBool>,
    next_sub_due: Arc<AtomicI64>,
    dashboard_version: Arc<AtomicU64>,
}

fn decode<T: DeserializeOwned>(s: String) -> rusqlite::Result<T> {
    serde_json::from_str(&s).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e))
    })
}

pub fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

fn query_job_stats(c: &SqliteConn) -> rusqlite::Result<JobStats> {
    let (pending, success, review) = c.query_row(
        "SELECT
           (SELECT COUNT(*) FROM jobs WHERE status IN ('queued','checking','unlocking','transferring')),
           (SELECT COUNT(*) FROM jobs WHERE status='success' AND json_extract(doc,'$.mode')!='demo'),
           (SELECT COUNT(*) FROM jobs WHERE status='needs_review')",
        [],
        |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?)),
    )?;
    Ok(JobStats {
        pending,
        success,
        review,
        subscriptions: 0,
    })
}

fn load_api_token_row(c: &SqliteConn) -> rusqlite::Result<ApiTokenCache> {
    let row = c
        .query_row(
            "SELECT token_hash,prefix,created_at,last_used FROM api_token WHERE id=1",
            [],
            |r| {
                Ok(ApiTokenCache::Present {
                    hash: r.get(0)?,
                    prefix: r.get(1)?,
                    created_at: r.get(2)?,
                    last_used: r.get(3)?,
                })
            },
        )
        .optional()?;
    Ok(row.unwrap_or(ApiTokenCache::Absent))
}

fn decrypt_settings(key: &[u8; 32], encrypted: &str) -> Result<Settings> {
    let data = STANDARD.decode(encrypted)?;
    anyhow::ensure!(data.len() > 12, "invalid encrypted settings");
    let cipher = ChaCha20Poly1305::new(key.into());
    let plaintext = cipher
        .decrypt(Nonce::from_slice(&data[..12]), &data[12..])
        .map_err(|_| {
            anyhow::anyhow!(
                "settings decryption failed; preserve master.key with database backup"
            )
        })?;
    Ok(serde_json::from_slice(&plaintext)?)
}

impl Store {
    pub async fn open(path: &Path) -> Result<Self> {
        std::fs::create_dir_all(path)?;
        let key_path = path.join("master.key");
        let key: [u8; 32] = if key_path.exists() {
            std::fs::read(&key_path)?
                .try_into()
                .map_err(|_| anyhow::anyhow!("master.key must be exactly 32 bytes"))?
        } else {
            let mut key = [0u8; 32];
            rand::thread_rng().fill_bytes(&mut key);
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            use std::io::Write;
            options.open(&key_path)?.write_all(&key)?;
            key
        };
        let db = Connection::open(path.join("re0drive.db")).await?;
        db.call(|c| {
            c.execute_batch(
                "PRAGMA journal_mode=WAL;
                 PRAGMA synchronous=NORMAL;
                 PRAGMA busy_timeout=5000;
                 PRAGMA foreign_keys=ON;
                 PRAGMA temp_store=MEMORY;
                 PRAGMA cache_size=-8000;
                 CREATE TABLE IF NOT EXISTS config(id INTEGER PRIMARY KEY CHECK(id=1), encrypted TEXT NOT NULL);
                 CREATE TABLE IF NOT EXISTS admin(id INTEGER PRIMARY KEY CHECK(id=1), username TEXT NOT NULL, password_hash TEXT NOT NULL);
                 CREATE TABLE IF NOT EXISTS sessions(token_hash TEXT PRIMARY KEY, expires INTEGER NOT NULL);
                 CREATE TABLE IF NOT EXISTS api_token(id INTEGER PRIMARY KEY CHECK(id=1), token_hash TEXT NOT NULL, prefix TEXT NOT NULL, created_at INTEGER NOT NULL, last_used INTEGER);
                 CREATE TABLE IF NOT EXISTS subscriptions(id TEXT PRIMARY KEY, doc TEXT NOT NULL);
                 CREATE TABLE IF NOT EXISTS jobs(id TEXT PRIMARY KEY, dedup TEXT NOT NULL UNIQUE, status TEXT NOT NULL, doc TEXT NOT NULL, created_at INTEGER NOT NULL);
                 CREATE INDEX IF NOT EXISTS jobs_status ON jobs(status,created_at);
                 CREATE INDEX IF NOT EXISTS jobs_created ON jobs(created_at);
                 CREATE TABLE IF NOT EXISTS unlocked_shares(scope TEXT PRIMARY KEY, encrypted TEXT NOT NULL);
                 CREATE TABLE IF NOT EXISTS activity(id INTEGER PRIMARY KEY AUTOINCREMENT,kind TEXT NOT NULL,message TEXT NOT NULL,created_at INTEGER NOT NULL);",
            )?;
            Ok(())
        })
        .await?;
        let store = Self {
            db,
            key: Arc::new(key),
            settings_cache: Arc::new(RwLock::new(None)),
            sessions_cache: Arc::new(RwLock::new(HashMap::new())),
            api_token_cache: Arc::new(RwLock::new(ApiTokenCache::Unknown)),
            has_pending_jobs: Arc::new(AtomicBool::new(true)),
            next_sub_due: Arc::new(AtomicI64::new(0)),
            dashboard_version: Arc::new(AtomicU64::new(1)),
        };
        let has_config = store
            .db
            .call(|c| {
                Ok(c.query_row("SELECT COUNT(*) FROM config", [], |r| r.get::<_, i64>(0))? > 0)
            })
            .await?;
        if !has_config {
            let mut settings = Settings::default();
            if let Ok(secret) = std::env::var("RE0_GATEWAY_SECRET") {
                if !secret.is_empty() {
                    settings.re0_shared_secret = secret;
                    settings.mode = "gateway".into();
                }
            }
            if let Ok(id) = std::env::var("RE0_INSTALL_ID") {
                settings.install_id = id;
            }
            if let Ok(url) = std::env::var("RE0_GATEWAY_URL") {
                settings.re0_base_url = url;
            }
            store.save_settings(&settings).await?;
        }
        let bootstrap_path = path.join("bootstrap.json");
        if bootstrap_path.exists() {
            #[derive(serde::Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Bootstrap {
                re0_shared_secret: String,
                install_id: Option<String>,
                re0_base_url: Option<String>,
            }
            let bytes = std::fs::read(&bootstrap_path)?;
            anyhow::ensure!(bytes.len() <= 8192, "bootstrap config too large");
            let bootstrap: Bootstrap = serde_json::from_slice(&bytes)
                .map_err(|_| anyhow::anyhow!("invalid bootstrap config"))?;
            anyhow::ensure!(
                !bootstrap.re0_shared_secret.is_empty(),
                "empty bootstrap signing key"
            );
            let mut settings = store.settings().await?;
            settings.re0_shared_secret = bootstrap.re0_shared_secret;
            settings.mode = "gateway".into();
            settings.last_checkin_day.clear();
            if let Some(id) = bootstrap.install_id {
                anyhow::ensure!(
                    !id.is_empty() && id.len() <= 200 && !id.contains(['\r', '\n']),
                    "invalid bootstrap install id"
                );
                settings.install_id = id;
            }
            if let Some(base) = bootstrap.re0_base_url {
                let u = url::Url::parse(&base)?;
                anyhow::ensure!(
                    matches!(u.scheme(), "https" | "http")
                        && u.host_str().is_some()
                        && u.username().is_empty()
                        && u.password().is_none()
                        && u.query().is_none()
                        && u.fragment().is_none(),
                    "invalid bootstrap gateway URL"
                );
                settings.re0_base_url = base.trim_end_matches('/').into();
            }
            store.save_settings(&settings).await?;
            std::fs::remove_file(bootstrap_path)?;
            tracing::info!("client connection imported into encrypted settings");
        }
        Ok(store)
    }

    pub fn dashboard_version(&self) -> u64 {
        self.dashboard_version.load(Ordering::Acquire)
    }

    pub(crate) async fn settings_arc(&self) -> Result<Arc<Settings>> {
        if let Some(cached) = self.settings_cache.read().unwrap_or_else(|e| e.into_inner()).clone() {
            return Ok(cached);
        }
        let key = self.key.clone();
        let cache = self.settings_cache.clone();
        let loaded = self
            .db
            .call(move |c| {
                let encrypted: String =
                    c.query_row("SELECT encrypted FROM config WHERE id=1", [], |r| r.get(0))?;
                let parsed = decrypt_settings(&key, &encrypted).map_err(|e| {
                    rusqlite::Error::FromSqlConversionFailure(
                        0,
                        rusqlite::types::Type::Text,
                        e.into(),
                    )
                })?;
                let arc = Arc::new(parsed);
                let mut guard = cache.write().unwrap_or_else(|e| e.into_inner());
                Ok(guard.get_or_insert_with(|| arc.clone()).clone())
            })
            .await?;
        Ok(loaded)
    }

    pub async fn settings(&self) -> Result<Settings> {
        Ok((*self.settings_arc().await?).clone())
    }

    pub async fn save_settings(&self, settings: &Settings) -> Result<()> {
        let mut nonce = [0u8; 12];
        rand::thread_rng().fill_bytes(&mut nonce);
        let cipher = ChaCha20Poly1305::new((&*self.key).into());
        let encrypted = cipher
            .encrypt(
                Nonce::from_slice(&nonce),
                serde_json::to_vec(settings)?.as_ref(),
            )
            .map_err(|_| anyhow::anyhow!("settings encryption failed"))?;
        let mut combined = Vec::with_capacity(12 + encrypted.len());
        combined.extend_from_slice(&nonce);
        combined.extend_from_slice(&encrypted);
        let data = STANDARD.encode(&combined);
        let snapshot = Arc::new(settings.clone());
        let cache = self.settings_cache.clone();
        let dash = self.dashboard_version.clone();
        self.db
            .call(move |c| {
                c.execute(
                    "INSERT INTO config(id,encrypted) VALUES(1,?1) ON CONFLICT(id) DO UPDATE SET encrypted=excluded.encrypted",
                    [data],
                )?;
                *cache.write().unwrap_or_else(|e| e.into_inner()) = Some(snapshot);
                dash.fetch_add(1, Ordering::Release);
                Ok(())
            })
            .await?;
        Ok(())
    }

    pub async fn admin(&self) -> Result<Option<(String, String)>> {
        Ok(self
            .db
            .call(|c| {
                Ok(c.query_row(
                    "SELECT username,password_hash FROM admin WHERE id=1",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?)
            })
            .await?)
    }

    pub async fn create_admin(&self, username: String, hash: String) -> Result<bool> {
        Ok(self
            .db
            .call(move |c| {
                Ok(c.execute(
                    "INSERT OR IGNORE INTO admin(id,username,password_hash) VALUES(1,?1,?2)",
                    params![username, hash],
                )? == 1)
            })
            .await?)
    }

    pub async fn add_session(&self, hash: String) -> Result<()> {
        let cache = self.sessions_cache.clone();
        self.db
            .call(move |c| {
                let ts = now();
                let expires = ts + 86400 * 7;
                c.execute("DELETE FROM sessions WHERE expires < ?1", [ts])?;
                c.execute(
                    "INSERT INTO sessions(token_hash,expires) VALUES(?1,?2)",
                    params![hash, expires],
                )?;
                let mut guard = cache.write().unwrap_or_else(|e| e.into_inner());
                if guard.len() > 64 {
                    guard.retain(|_, &mut exp| exp > ts);
                }
                guard.insert(hash, expires);
                Ok(())
            })
            .await?;
        Ok(())
    }

    pub async fn valid_session(&self, hash: String) -> Result<bool> {
        let ts = now();
        {
            let guard = self.sessions_cache.read().unwrap_or_else(|e| e.into_inner());
            if let Some(&exp) = guard.get(&hash) {
                if exp > ts {
                    return Ok(true);
                }
            }
        }
        let cache = self.sessions_cache.clone();
        Ok(self
            .db
            .call(move |c| {
                let exp: Option<i64> = c
                    .query_row(
                        "SELECT expires FROM sessions WHERE token_hash=?1 AND expires>?2",
                        params![hash, ts],
                        |r| r.get(0),
                    )
                    .optional()?;
                if let Some(exp) = exp {
                    let mut guard = cache.write().unwrap_or_else(|e| e.into_inner());
                    if guard.len() >= 1024 {
                        guard.retain(|_, &mut e| e > ts);
                        if guard.len() >= 1024 {
                            guard.clear();
                        }
                    }
                    guard.insert(hash, exp);
                    Ok(true)
                } else {
                    Ok(false)
                }
            })
            .await?)
    }

    pub async fn delete_session(&self, hash: String) -> Result<()> {
        let cache = self.sessions_cache.clone();
        self.db
            .call(move |c| {
                c.execute("DELETE FROM sessions WHERE token_hash=?1", [&hash])?;
                cache.write().unwrap_or_else(|e| e.into_inner()).remove(&hash);
                Ok(())
            })
            .await?;
        Ok(())
    }

    /// Replace the single machine (Bearer) token. Only the sha256 hash and a short display prefix are stored.
    pub async fn set_api_token(&self, hash: String, prefix: String) -> Result<()> {
        let cache = self.api_token_cache.clone();
        self.db
            .call(move |c| {
                let ts = now();
                c.execute(
                    "INSERT OR REPLACE INTO api_token(id,token_hash,prefix,created_at,last_used) VALUES(1,?1,?2,?3,NULL)",
                    params![hash, prefix, ts],
                )?;
                *cache.write().unwrap_or_else(|e| e.into_inner()) = ApiTokenCache::Present {
                    hash,
                    prefix,
                    created_at: ts,
                    last_used: None,
                };
                Ok(())
            })
            .await?;
        Ok(())
    }

    pub async fn delete_api_token(&self) -> Result<()> {
        let cache = self.api_token_cache.clone();
        self.db
            .call(move |c| {
                c.execute("DELETE FROM api_token", [])?;
                *cache.write().unwrap_or_else(|e| e.into_inner()) = ApiTokenCache::Absent;
                Ok(())
            })
            .await?;
        Ok(())
    }

    async fn ensure_api_token_cache(&self) -> Result<()> {
        if !matches!(
            *self.api_token_cache.read().unwrap_or_else(|e| e.into_inner()),
            ApiTokenCache::Unknown
        ) {
            return Ok(());
        }
        let cache = self.api_token_cache.clone();
        self.db
            .call(move |c| {
                let row = load_api_token_row(c)?;
                let mut guard = cache.write().unwrap_or_else(|e| e.into_inner());
                if matches!(*guard, ApiTokenCache::Unknown) {
                    *guard = row;
                }
                Ok(())
            })
            .await?;
        Ok(())
    }

    /// Public metadata of the machine token (never the token or its hash).
    pub async fn api_token_info(&self) -> Result<Option<serde_json::Value>> {
        self.ensure_api_token_cache().await?;
        let guard = self.api_token_cache.read().unwrap_or_else(|e| e.into_inner());
        Ok(match &*guard {
            ApiTokenCache::Present {
                prefix,
                created_at,
                last_used,
                ..
            } => Some(serde_json::json!({
                "prefix": prefix,
                "created_at": created_at,
                "last_used": last_used,
            })),
            ApiTokenCache::Absent | ApiTokenCache::Unknown => None,
        })
    }

    /// Constant-time-ish check of a token hash; updates `last_used` on success (throttled to 60s).
    pub async fn check_api_token(&self, hash: String) -> Result<bool> {
        self.ensure_api_token_cache().await?;
        let ts = now();
        let (ok, need_update) = {
            let guard = self.api_token_cache.read().unwrap_or_else(|e| e.into_inner());
            match &*guard {
                ApiTokenCache::Present {
                    hash: stored,
                    last_used,
                    ..
                } => {
                    let ok = stored.len() == hash.len()
                        && stored
                            .bytes()
                            .zip(hash.bytes())
                            .fold(0u8, |a, (x, y)| a | (x ^ y))
                            == 0;
                    let update = ok && last_used.is_none_or(|t| ts - t >= 60);
                    (ok, update)
                }
                ApiTokenCache::Absent | ApiTokenCache::Unknown => (false, false),
            }
        };
        if ok && need_update {
            let cache = self.api_token_cache.clone();
            self.db
                .call(move |c| {
                    c.execute("UPDATE api_token SET last_used=?1 WHERE id=1", [ts])?;
                    let mut guard = cache.write().unwrap_or_else(|e| e.into_inner());
                    if let ApiTokenCache::Present {
                        hash: stored,
                        last_used,
                        ..
                    } = &mut *guard
                    {
                        if stored == &hash {
                            *last_used = Some(ts);
                        }
                    }
                    Ok(())
                })
                .await?;
        }
        Ok(ok)
    }

    pub async fn subscriptions(&self) -> Result<Vec<Subscription>> {
        Ok(self
            .db
            .call(|c| {
                let mut s = c.prepare("SELECT doc FROM subscriptions ORDER BY rowid DESC")?;
                let rows = s.query_map([], |r| decode(r.get(0)?))?;
                Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
            })
            .await?)
    }

    pub async fn subscription(&self, id: &str) -> Result<Option<Subscription>> {
        let id = id.to_string();
        Ok(self
            .db
            .call(move |c| {
                Ok(c.query_row("SELECT doc FROM subscriptions WHERE id=?1", [id], |r| {
                    decode(r.get(0)?)
                })
                .optional()?)
            })
            .await?)
    }

    pub(crate) async fn due_subscriptions(
        &self,
        now_ts: i64,
        limit: usize,
    ) -> Result<Vec<Subscription>> {
        if self.next_sub_due.load(Ordering::Acquire) > now_ts {
            return Ok(vec![]);
        }
        let next_due = self.next_sub_due.clone();
        let limit = limit as i64;
        Ok(self
            .db
            .call(move |c| {
                let mut s = c.prepare(
                    "SELECT doc FROM subscriptions
                     WHERE json_extract(doc,'$.enabled')=1
                       AND COALESCE(json_extract(doc,'$.next_run'),0)<=?1
                     ORDER BY rowid DESC LIMIT ?2",
                )?;
                let rows = s.query_map(params![now_ts, limit], |r| decode(r.get(0)?))?;
                let out = rows.collect::<rusqlite::Result<Vec<Subscription>>>()?;
                if out.is_empty() {
                    let min_next: Option<i64> = c.query_row(
                        "SELECT MIN(COALESCE(json_extract(doc,'$.next_run'),0))
                         FROM subscriptions WHERE json_extract(doc,'$.enabled')=1",
                        [],
                        |r| r.get(0),
                    )?;
                    let cached = min_next.map(|m| m.max(now_ts + 1)).unwrap_or(i64::MAX);
                    next_due.store(cached, Ordering::Release);
                }
                Ok(out)
            })
            .await?)
    }

    pub async fn save_subscription(&self, rule: &Subscription) -> Result<()> {
        let id = rule.id.clone();
        let doc = serde_json::to_string(rule)?;
        let next_due = self.next_sub_due.clone();
        let dash = self.dashboard_version.clone();
        self.db
            .call(move |c| {
                c.execute(
                    "INSERT INTO subscriptions(id,doc) VALUES(?1,?2) ON CONFLICT(id) DO UPDATE SET doc=excluded.doc",
                    params![id, doc],
                )?;
                next_due.store(0, Ordering::Release);
                dash.fetch_add(1, Ordering::Release);
                Ok(())
            })
            .await?;
        Ok(())
    }

    pub async fn delete_subscription(&self, id: String) -> Result<()> {
        let next_due = self.next_sub_due.clone();
        let dash = self.dashboard_version.clone();
        self.db
            .call(move |c| {
                c.execute("DELETE FROM subscriptions WHERE id=?1", [id])?;
                next_due.store(0, Ordering::Release);
                dash.fetch_add(1, Ordering::Release);
                Ok(())
            })
            .await?;
        Ok(())
    }

    pub async fn finish_subscription(
        &self,
        id: String,
        message: String,
        candidates: Option<Vec<crate::models::Resource>>,
    ) -> Result<()> {
        let next_due = self.next_sub_due.clone();
        let dash = self.dashboard_version.clone();
        self.db
            .call(move |c| {
                let current: Option<Subscription> = c
                    .query_row("SELECT doc FROM subscriptions WHERE id=?1", [&id], |r| {
                        decode(r.get(0)?)
                    })
                    .optional()?;
                if let Some(mut rule) = current {
                    let ts = now();
                    rule.last_run = Some(ts);
                    rule.last_result = message;
                    if let Some(cand) = candidates {
                        rule.candidates = cand;
                    }
                    rule.next_run = ts + i64::from(rule.interval_minutes) * 60;
                    let doc = serde_json::to_string(&rule)
                        .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
                    c.execute(
                        "UPDATE subscriptions SET doc=?1 WHERE id=?2",
                        params![doc, id],
                    )?;
                    next_due.store(0, Ordering::Release);
                    dash.fetch_add(1, Ordering::Release);
                }
                Ok(())
            })
            .await?;
        Ok(())
    }

    pub async fn enqueue(&self, job: &Job) -> Result<bool> {
        let id = job.id.clone();
        let dedup = job.transfer_scope();
        let doc = serde_json::to_string(job)?;
        let created = job.created_at;
        // Keep the original exact key for full transfers. Incremental keys add an ID suffix;
        // binding the prefix pattern lets SQLite use the unique dedup index.
        let incremental_keys = format!("{dedup}:*");
        let has_pending = self.has_pending_jobs.clone();
        let dash = self.dashboard_version.clone();
        if job.incremental {
            return Ok(self
                .db
                .call(move |c| {
                    let inserted = c.execute(
                        "INSERT INTO jobs(id,dedup,status,doc,created_at)
                         SELECT ?1,?2 || ':' || ?1,'queued',?3,?4 WHERE NOT EXISTS (
                           SELECT 1 FROM jobs WHERE (dedup=?2 OR dedup GLOB ?5)
                           AND status IN ('queued','checking','unlocking','transferring','needs_review')
                         )",
                        params![id, dedup, doc, created, incremental_keys],
                    )? == 1;
                    if inserted {
                        has_pending.store(true, Ordering::Release);
                        dash.fetch_add(1, Ordering::Release);
                    }
                    Ok(inserted)
                })
                .await?);
        }
        Ok(self
            .db
            .call(move |c| {
                let inserted = c.execute(
                    "INSERT INTO jobs(id,dedup,status,doc,created_at)
                     SELECT ?1,?2,'queued',?3,?4 WHERE NOT EXISTS (
                       SELECT 1 FROM jobs WHERE dedup GLOB ?5
                       AND status IN ('queued','checking','transferring','needs_review')
                     ) ON CONFLICT(dedup) DO UPDATE SET id=excluded.id,status=excluded.status,
                         doc=excluded.doc,created_at=excluded.created_at WHERE jobs.status='skipped'",
                    params![id, dedup, doc, created, incremental_keys],
                )? == 1;
                if inserted {
                    has_pending.store(true, Ordering::Release);
                    dash.fetch_add(1, Ordering::Release);
                }
                Ok(inserted)
            })
            .await?)
    }

    pub(crate) async fn receipt_history(&self, scope: String) -> Result<Option<FileHistory>> {
        Ok(self
            .db
            .call(move |c| {
                let incremental_keys = format!("{scope}:*");
                let mut stmt = c.prepare(
                    "SELECT dedup,doc ->> '$.file_history' FROM jobs
                     WHERE status='success' AND (dedup=?1 OR dedup GLOB ?2)
                     ORDER BY (dedup=?1) DESC",
                )?;
                let mut rows = stmt.query([&scope, &incremental_keys])?;
                let Some(row) = rows.next()? else {
                    return Ok(None);
                };
                if row.get::<_, String>(0)? != scope {
                    return Ok(None);
                }
                let Some(doc) = row.get::<_, Option<String>>(1)? else {
                    return Ok(None);
                };
                let mut history: FileHistory = decode(doc)?;
                while let Some(row) = rows.next()? {
                    if let Some(doc) = row.get::<_, Option<String>>(1)? {
                        let confirmed: FileHistory = decode(doc)?;
                        if confirmed.share != history.share {
                            return Ok(None);
                        }
                        history.ids.extend(confirmed.ids);
                    }
                }
                Ok(Some(history))
            })
            .await?)
    }

    pub(crate) async fn save_unlocked_share(&self, scope: String, link: &str) -> Result<()> {
        let mut nonce = [0u8; 12];
        rand::thread_rng().fill_bytes(&mut nonce);
        let aad = format!("unlocked-share:{scope}");
        let ciphertext = ChaCha20Poly1305::new((&*self.key).into())
            .encrypt(
                Nonce::from_slice(&nonce),
                Payload {
                    msg: link.as_bytes(),
                    aad: aad.as_bytes(),
                },
            )
            .map_err(|_| anyhow::anyhow!("share link encryption failed"))?;
        let mut combined = Vec::with_capacity(12 + ciphertext.len());
        combined.extend_from_slice(&nonce);
        combined.extend_from_slice(&ciphertext);
        let encrypted = STANDARD.encode(&combined);
        self.db
            .call(move |c| {
                c.execute(
                    "INSERT INTO unlocked_shares VALUES(?1,?2)
                     ON CONFLICT(scope) DO UPDATE SET encrypted=excluded.encrypted",
                    params![scope, encrypted],
                )?;
                Ok(())
            })
            .await?;
        Ok(())
    }

    pub(crate) async fn unlocked_share(&self, scope: String) -> Result<Option<String>> {
        let aad = format!("unlocked-share:{scope}");
        let encrypted: Option<String> = self
            .db
            .call(move |c| {
                Ok(c.query_row(
                    "SELECT encrypted FROM unlocked_shares WHERE scope=?1",
                    [scope],
                    |r| r.get(0),
                )
                .optional()?)
            })
            .await?;
        let Some(encrypted) = encrypted else {
            return Ok(None);
        };
        let data = STANDARD.decode(encrypted)?;
        anyhow::ensure!(data.len() > 12, "invalid encrypted share link");
        let plaintext = ChaCha20Poly1305::new((&*self.key).into())
            .decrypt(
                Nonce::from_slice(&data[..12]),
                Payload {
                    msg: &data[12..],
                    aad: aad.as_bytes(),
                },
            )
            .map_err(|_| anyhow::anyhow!("share link decryption failed"))?;
        Ok(Some(
            String::from_utf8(plaintext)
                .map_err(|_| anyhow::anyhow!("invalid decrypted share link"))?,
        ))
    }

    pub async fn jobs(&self) -> Result<Vec<Job>> {
        Ok(self
            .db
            .call(|c| {
                let mut s = c.prepare(
                    "SELECT doc FROM jobs ORDER BY created_at DESC,rowid DESC LIMIT 200",
                )?;
                let rows = s.query_map([], |r| decode(r.get(0)?))?;
                Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
            })
            .await?)
    }

    pub async fn pending_job(&self) -> Result<Option<Job>> {
        if !self.has_pending_jobs.load(Ordering::Acquire) {
            return Ok(None);
        }
        let has_pending = self.has_pending_jobs.clone();
        Ok(self
            .db
            .call(move |c| {
                let job: Option<Job> = c
                    .query_row(
                        "SELECT doc FROM jobs WHERE status='queued' ORDER BY created_at,rowid LIMIT 1",
                        [],
                        |r| decode(r.get(0)?),
                    )
                    .optional()?;
                if job.is_none() {
                    has_pending.store(false, Ordering::Release);
                }
                Ok(job)
            })
            .await?)
    }

    pub async fn job(&self, id: String) -> Result<Option<Job>> {
        Ok(self
            .db
            .call(move |c| {
                Ok(c.query_row("SELECT doc FROM jobs WHERE id=?1", [id], |r| {
                    decode(r.get(0)?)
                })
                .optional()?)
            })
            .await?)
    }

    pub async fn save_job(&self, job: &Job) -> Result<()> {
        let id = job.id.clone();
        let status = job.status.clone();
        let doc = serde_json::to_string(job)?;
        let is_queued = status == "queued";
        let has_pending = self.has_pending_jobs.clone();
        let dash = self.dashboard_version.clone();
        self.db
            .call(move |c| {
                c.execute(
                    "UPDATE jobs SET status=?1,doc=?2 WHERE id=?3",
                    params![status, doc, id],
                )?;
                if is_queued {
                    has_pending.store(true, Ordering::Release);
                }
                dash.fetch_add(1, Ordering::Release);
                Ok(())
            })
            .await?;
        Ok(())
    }

    pub(crate) async fn claim_job(&self, job: &Job) -> Result<bool> {
        let id = job.id.clone();
        let doc = serde_json::to_string(job)?;
        let dash = self.dashboard_version.clone();
        Ok(self
            .db
            .call(move |c| {
                let claimed = c.execute(
                    "UPDATE jobs SET status='checking',doc=?2 WHERE id=?1 AND status='queued'",
                    params![id, doc],
                )? == 1;
                if claimed {
                    dash.fetch_add(1, Ordering::Release);
                }
                Ok(claimed)
            })
            .await?)
    }

    pub async fn recover_jobs(&self) -> Result<()> {
        let has_pending = self.has_pending_jobs.clone();
        let dash = self.dashboard_version.clone();
        self.db
            .call(move |c| {
                let tx = c.unchecked_transaction()?;
                let active: Vec<Job> = {
                    let mut s = tx.prepare(
                        "SELECT doc FROM jobs WHERE status IN ('checking','unlocking','transferring')",
                    )?;
                    let rows = s.query_map([], |r| decode(r.get(0)?))?;
                    rows.collect::<rusqlite::Result<Vec<_>>>()?
                };
                let mut any_updated = false;
                let mut any_queued = false;
                for mut job in active {
                    if job.status == "checking" {
                        job.status = "queued".into();
                        job.message = "重启后恢复读取任务".into();
                        any_queued = true;
                    } else if matches!(job.status.as_str(), "unlocking" | "transferring") {
                        job.status = "needs_review".into();
                        job.message = "服务重启中断了外部操作，请核对网盘和积分后处理".into();
                    } else {
                        continue;
                    }
                    let doc = serde_json::to_string(&job)
                        .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
                    tx.execute(
                        "UPDATE jobs SET status=?1,doc=?2 WHERE id=?3",
                        params![job.status, doc, job.id],
                    )?;
                    any_updated = true;
                }
                tx.commit()?;
                if any_queued {
                    has_pending.store(true, Ordering::Release);
                }
                if any_updated {
                    dash.fetch_add(1, Ordering::Release);
                }
                Ok(())
            })
            .await?;
        Ok(())
    }

    pub async fn job_stats(&self) -> Result<serde_json::Value> {
        let stats = self.db.call(|c| Ok(query_job_stats(c)?)).await?;
        Ok(serde_json::json!({
            "pending": stats.pending,
            "success": stats.success,
            "review": stats.review,
        }))
    }

    pub(crate) async fn dashboard_snapshot(
        &self,
    ) -> Result<(Vec<Subscription>, Vec<Job>, Vec<Activity>, JobStats)> {
        Ok(self
            .db
            .call(|c| {
                let subs = {
                    let mut s = c.prepare("SELECT doc FROM subscriptions ORDER BY rowid DESC")?;
                    let rows = s.query_map([], |r| decode(r.get(0)?))?;
                    rows.collect::<rusqlite::Result<Vec<Subscription>>>()?
                };
                let jobs = {
                    let mut s = c.prepare(
                        "SELECT doc FROM jobs ORDER BY created_at DESC,rowid DESC LIMIT 200",
                    )?;
                    let rows = s.query_map([], |r| decode(r.get(0)?))?;
                    rows.collect::<rusqlite::Result<Vec<Job>>>()?
                };
                let logs = {
                    let mut s = c.prepare(
                        "SELECT id,kind,message,created_at FROM activity ORDER BY id DESC LIMIT 60",
                    )?;
                    let rows = s.query_map([], |r| {
                        Ok(Activity {
                            id: r.get(0)?,
                            kind: r.get(1)?,
                            message: r.get(2)?,
                            created_at: r.get(3)?,
                        })
                    })?;
                    rows.collect::<rusqlite::Result<Vec<Activity>>>()?
                };
                let mut stats = query_job_stats(c)?;
                stats.subscriptions = subs.iter().filter(|r| r.enabled).count();
                Ok((subs, jobs, logs, stats))
            })
            .await?)
    }

    pub async fn activity(&self, kind: &str, message: &str) -> Result<()> {
        let kind = kind.to_string();
        let message = message.chars().take(500).collect::<String>();
        let dash = self.dashboard_version.clone();
        self.db
            .call(move |c| {
                c.execute(
                    "INSERT INTO activity(kind,message,created_at) VALUES(?1,?2,?3)",
                    params![kind, message, now()],
                )?;
                c.execute(
                    "DELETE FROM activity WHERE id < (SELECT id FROM activity ORDER BY id DESC LIMIT 1 OFFSET 999)",
                    [],
                )?;
                dash.fetch_add(1, Ordering::Release);
                Ok(())
            })
            .await?;
        Ok(())
    }

    pub async fn activities(&self) -> Result<Vec<Activity>> {
        Ok(self
            .db
            .call(|c| {
                let mut s = c.prepare(
                    "SELECT id,kind,message,created_at FROM activity ORDER BY id DESC LIMIT 60",
                )?;
                let rows = s.query_map([], |r| {
                    Ok(Activity {
                        id: r.get(0)?,
                        kind: r.get(1)?,
                        message: r.get(2)?,
                        created_at: r.get(3)?,
                    })
                })?;
                Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
            })
            .await?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn due_subscriptions_cache_tracks_enabled_and_next_run() {
        let dir = std::env::temp_dir().join(format!("re0drive-store-test-{}", uuid::Uuid::new_v4()));
        let store = Store::open(&dir).await.unwrap();
        let t = now();
        assert!(store.due_subscriptions(t, 3).await.unwrap().is_empty());
        // Cached i64::MAX fast path
        assert!(store.due_subscriptions(t + 10_000, 3).await.unwrap().is_empty());

        let sub = Subscription {
            id: "s1".into(),
            name: "Dune".into(),
            query: "tmdb:693134".into(),
            enabled: true,
            next_run: t + 120,
            interval_minutes: 30,
            ..Default::default()
        };
        store.save_subscription(&sub).await.unwrap();
        assert!(store.due_subscriptions(t, 3).await.unwrap().is_empty());
        assert_eq!(store.due_subscriptions(t + 120, 3).await.unwrap().len(), 1);

        // finish_subscription moves next_run into the future
        store
            .finish_subscription("s1".into(), "ok".into(), Some(vec![]))
            .await
            .unwrap();
        assert!(store.due_subscriptions(t + 120, 3).await.unwrap().is_empty());

        // Re-enabling or updating next_run = 0 invalidates cache
        let mut sub_now = store.subscription("s1").await.unwrap().unwrap();
        sub_now.next_run = 0;
        store.save_subscription(&sub_now).await.unwrap();
        assert_eq!(store.due_subscriptions(t, 3).await.unwrap().len(), 1);

        // Disabling excludes from due_subscriptions
        sub_now.enabled = false;
        store.save_subscription(&sub_now).await.unwrap();
        assert!(store.due_subscriptions(t + 1000, 3).await.unwrap().is_empty());

        let (subs, _jobs, _acts, stats) = store.dashboard_snapshot().await.unwrap();
        assert_eq!(subs.len(), 1);
        assert_eq!(stats.subscriptions, 0);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
