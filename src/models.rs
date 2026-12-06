use serde::{Deserialize, Serialize};

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub mode: String,
    pub re0_base_url: String,
    pub install_id: String,
    pub re0_shared_secret: String,
    pub tmdb_api_key: String,
    pub cookie_115: String,
    pub default_target_cid: String,
    pub default_max_points: i64,
    pub checkin_enabled: bool,
    pub last_checkin_day: String,
    // --- 115 Cookie keep-alive ---
    pub cookie_check_enabled: bool,
    /// Minutes between validity checks.
    pub cookie_check_minutes: u32,
    /// "unknown" | "valid" | "expired" (runtime state, not a secret).
    pub cookie_status: String,
    pub cookie_checked_at: i64,
    /// An expiry alert was already sent for the current cookie (reset when it becomes valid/replaced).
    pub cookie_alerted: bool,
    // --- Telegram bot (long polling) ---
    pub tg_enabled: bool,
    /// Secret; never echoed.
    pub tg_bot_token: String,
    /// Comma-separated numeric chat/user ids allowed to use the bot.
    pub tg_allowed_chats: String,
}
impl Default for Settings {
    fn default() -> Self {
        Self {
            mode: "demo".into(),
            re0_base_url: "https://re0.tgtodrive.top".into(),
            install_id: format!("inst_{}", uuid::Uuid::new_v4().simple()),
            re0_shared_secret: String::new(),
            tmdb_api_key: String::new(),
            cookie_115: String::new(),
            default_target_cid: "0".into(),
            default_max_points: 20,
            checkin_enabled: false,
            last_checkin_day: String::new(),
            cookie_check_enabled: true,
            cookie_check_minutes: 360,
            cookie_status: "unknown".into(),
            cookie_checked_at: 0,
            cookie_alerted: false,
            tg_enabled: false,
            tg_bot_token: String::new(),
            tg_allowed_chats: String::new(),
        }
    }
}
impl Settings {
    pub fn set_cookie_115(&mut self, cookie: String) {
        if self.cookie_115 != cookie {
            self.cookie_115 = cookie;
            self.cookie_status = if self.cookie_115.is_empty() {
                "expired".into()
            } else {
                "unknown".into()
            };
            self.cookie_checked_at = 0;
            self.cookie_alerted = false;
        }
    }
    /// Parsed Telegram allowlist (ignores blanks / non-numeric entries).
    pub fn tg_allowlist(&self) -> Vec<i64> {
        self.tg_allowlist_iter().collect()
    }
    pub(crate) fn tg_allowlist_iter(&self) -> impl Iterator<Item = i64> + '_ {
        self.tg_allowed_chats
            .split([',', ' ', '\n'])
            .filter_map(|v| v.trim().parse().ok())
    }
    pub(crate) fn has_tg_allowlist(&self) -> bool {
        self.tg_allowlist_iter().next().is_some()
    }
    pub(crate) fn tg_allows(&self, chat_id: i64, user_id: Option<i64>) -> bool {
        self.tg_allowlist_iter()
            .any(|id| id == chat_id || user_id == Some(id))
    }
    pub fn public(&self) -> serde_json::Value {
        serde_json::json!({"mode":self.mode,"re0_base_url":self.re0_base_url,"install_id":self.install_id,"default_target_cid":self.default_target_cid,"default_max_points":self.default_max_points,"checkin_enabled":self.checkin_enabled,"has_re0_secret":!self.re0_shared_secret.is_empty(),"has_tmdb_key":!self.tmdb_api_key.is_empty(),"has_115_cookie":!self.cookie_115.is_empty(),"last_checkin_day":self.last_checkin_day,
            "cookie_check_enabled":self.cookie_check_enabled,"cookie_check_minutes":self.cookie_check_minutes,"cookie_status":self.cookie_status,"cookie_checked_at":self.cookie_checked_at,
            "tg_enabled":self.tg_enabled,"has_tg_token":!self.tg_bot_token.is_empty(),"tg_allowed_chats":self.tg_allowed_chats})
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Resource {
    pub slug: String,
    pub title: String,
    /// Normalized: "115" when transferable, otherwise the lower-cased raw pan type (e.g. "quark", "ed2k").
    pub provider: String,
    pub source_url: String,
    pub unlock_points: Option<i64>,
    pub is_unlocked: bool,
    pub quality: String,
    #[serde(default)]
    pub size: String,
    #[serde(default)]
    pub tmdb_id: String,
    #[serde(default)]
    pub media_type: String,
    /// Raw relay `pan_type` (or equivalent) exactly as returned.
    #[serde(default)]
    pub pan_type: String,
    /// Only 115 resources can be queued. Non-115 results are still listed with `selectable: false`.
    #[serde(default = "yes")]
    pub selectable: bool,
    /// Raw relay values, kept verbatim (often arrays).
    #[serde(default)]
    pub share_size: serde_json::Value,
    #[serde(default)]
    pub video_resolution: serde_json::Value,
    #[serde(default)]
    pub source: serde_json::Value,
    #[serde(default)]
    pub subtitle_language: serde_json::Value,
    #[serde(default)]
    pub subtitle_type: serde_json::Value,
    #[serde(default)]
    pub remark: String,
    /// Result origin. Legacy values such as `"nullbr"` may still appear on old jobs; new
    /// results are always `"relay"`. Unknown keys in saved settings (e.g. old nullbr_*) are ignored by serde.
    #[serde(default = "relay_origin")]
    pub origin: String,
}
fn relay_origin() -> String {
    "relay".into()
}
fn yes() -> bool {
    true
}
fn push_json_value(out: &mut String, v: &serde_json::Value) {
    use std::fmt::Write;
    match v {
        serde_json::Value::Array(a) => {
            for (i, x) in a.iter().enumerate() {
                if i > 0 {
                    out.push(' ');
                }
                match x {
                    serde_json::Value::String(s) => out.push_str(s),
                    serde_json::Value::Null => {}
                    other => {
                        let _ = write!(out, "{other}");
                    }
                }
            }
        }
        serde_json::Value::Null => {}
        serde_json::Value::String(s) => out.push_str(s),
        other => {
            let _ = write!(out, "{other}");
        }
    }
}

impl Resource {
    /// Text used for keyword / quality matching: title + all descriptive fields.
    pub fn match_text(&self) -> String {
        let cap = self.title.len() + self.quality.len() + self.remark.len() + 64;
        let mut buf = String::with_capacity(cap);
        buf.push_str(&self.title);
        buf.push(' ');
        buf.push_str(&self.quality);
        for v in [
            &self.video_resolution,
            &self.source,
            &self.subtitle_language,
            &self.subtitle_type,
        ] {
            buf.push(' ');
            push_json_value(&mut buf, v);
        }
        buf.push(' ');
        buf.push_str(&self.remark);
        buf.to_lowercase()
    }
}

/// One item received into the 115 target folder, resolved to the *local* id after receive.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ReceivedItem {
    pub name: String,
    pub is_dir: bool,
    /// Share-side id that was received (snap fid for files, snap cid for folders).
    pub share_id: String,
    /// Local id in the user's 115 after receive: file fid, or the folder's own cid. Empty if not found.
    pub local_id: String,
    /// Folder that contains the received item (the job's target cid).
    pub parent_cid: String,
    pub size: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Subscription {
    pub id: String,
    pub name: String,
    pub query: String,
    pub media_type: String,
    pub target_cid: String,
    pub max_points: i64,
    pub quality: String,
    pub include_keywords: String,
    pub exclude_keywords: String,
    pub interval_minutes: u32,
    pub auto_transfer: bool,
    pub enabled: bool,
    pub last_run: Option<i64>,
    pub last_result: String,
    pub next_run: i64,
    /// Matching versions found by the last scan. Subscriptions never unlock by themselves:
    /// the caller picks a version and creates a job.
    pub candidates: Vec<Resource>,
}
impl Default for Subscription {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            query: String::new(),
            media_type: "movie".into(),
            target_cid: "0".into(),
            max_points: 20,
            quality: String::new(),
            include_keywords: String::new(),
            exclude_keywords: String::new(),
            interval_minutes: 30,
            auto_transfer: false,
            enabled: true,
            last_run: None,
            last_result: String::new(),
            next_run: 0,
            candidates: vec![],
        }
    }
}
pub(crate) struct SubscriptionMatcher {
    max_points: i64,
    quality: String,
    include: Vec<String>,
    exclude: Vec<String>,
}
impl SubscriptionMatcher {
    pub(crate) fn matches(&self, r: &Resource) -> bool {
        if r.provider != "115" || !r.selectable {
            return false;
        }
        if !r.is_unlocked && r.unlock_points.is_none_or(|n| n < 0 || n > self.max_points) {
            return false;
        }
        let text = r.match_text();
        if !self.quality.is_empty() && !text.contains(&self.quality) {
            return false;
        }
        self.include.iter().all(|v| text.contains(v))
            && !self.exclude.iter().any(|v| text.contains(v))
    }
}
impl Subscription {
    pub(crate) fn matcher(&self) -> SubscriptionMatcher {
        let keywords = |s: &str| {
            s.split([',', '，', '\n'])
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_lowercase)
                .collect::<Vec<_>>()
        };
        SubscriptionMatcher {
            max_points: self.max_points,
            quality: self.quality.to_lowercase(),
            include: keywords(&self.include_keywords),
            exclude: keywords(&self.exclude_keywords),
        }
    }
    pub fn matches(&self, r: &Resource) -> bool {
        self.matcher().matches(r)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct FileHistory {
    pub share: String,
    pub ids: std::collections::BTreeSet<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Job {
    pub id: String,
    pub resource: Resource,
    pub target_cid: String,
    pub max_points: i64,
    pub subscription_id: Option<String>,
    pub status: String,
    pub message: String,
    pub created_at: i64,
    pub updated_at: i64,
    pub mode: String,
    pub account_key: String,
    #[serde(default)]
    pub incremental: bool,
    /// Confirmed share file IDs, including descendants of received directories.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) file_history: Option<FileHistory>,
    /// Items received into 115 with their local ids (filled after a successful receive).
    #[serde(default)]
    pub received: Vec<ReceivedItem>,
}

impl Job {
    pub(crate) fn transfer_scope(&self) -> String {
        format!("{}:{}:{}", self.account_key, self.resource.slug, self.target_cid)
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Activity {
    pub id: i64,
    pub kind: String,
    pub message: String,
    pub created_at: i64,
}

pub fn valid_cid(cid: &str) -> bool {
    !cid.is_empty() && cid.len() <= 20 && cid.bytes().all(|b| b.is_ascii_digit())
}
pub fn valid_media_type(value: &str) -> bool {
    matches!(value, "movie" | "tv")
}

impl Default for Resource {
    fn default() -> Self {
        Self {
            slug: String::new(),
            title: String::new(),
            provider: "115".into(),
            source_url: String::new(),
            unlock_points: None,
            is_unlocked: false,
            quality: String::new(),
            size: String::new(),
            tmdb_id: String::new(),
            media_type: String::new(),
            pan_type: String::new(),
            selectable: true,
            share_size: serde_json::Value::Null,
            video_resolution: serde_json::Value::Null,
            source: serde_json::Value::Null,
            subtitle_language: serde_json::Value::Null,
            subtitle_type: serde_json::Value::Null,
            remark: String::new(),
            origin: relay_origin(),
        }
    }
}
