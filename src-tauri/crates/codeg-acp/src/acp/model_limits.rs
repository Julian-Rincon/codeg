//! Model quota failover, detection half: notice an agent connection reporting
//! that it is out of tokens/usage, and persist that fact so `model_scorecard`
//! can exclude it from `best_for` and `commands::phantom_successor` can route
//! around it.
//!
//! Mirrors `acp::model_catalog`'s wiring end to end: [`detect_limit`] is a
//! cheap, synchronous read called from the single choke point every ACP event
//! funnels through — [`crate::acp::emit::emit_with_state_built`],
//! right after the event is applied to `SessionState` — and [`record_hit`]
//! hands the actual database write to a spawned task so a DB hiccup can never
//! stall the hot event path. Unlike the catalog (one `app_metadata` row per
//! agent), every agent's current limit lives in ONE row — `KEY` — as a JSON
//! map, because a limit hit is rare enough that the extra read-modify-write
//! this costs is a non-issue, and a single row means `model_scorecard` (which
//! wants every agent's state at once) never has to scan by key prefix.
//!
//! Detection is necessarily a heuristic: ACP carries no first-class "you are
//! out of quota" signal. codeg reads the JetBrains AIR `SessionFailure`
//! `category: "limit"` upsert when the adapter has one, and falls back to
//! pattern-matching the free-text `Error` message every adapter always has —
//! see [`detect_limit`] for the exact rules.

use std::collections::{BTreeMap, HashMap};
use std::sync::OnceLock;

use chrono::{DateTime, TimeZone, Utc};
use regex::Regex;
use sea_orm::DatabaseConnection;
use serde::{Deserialize, Serialize};

use crate::acp::types::{AcpEvent, SessionFailureRecord};
use crate::db::error::DbError;
use crate::db::service::app_metadata_service;
use crate::models::AgentType;

/// The single `app_metadata` row this module reads and writes. Value is a
/// JSON object: one entry per outstanding limit, keyed by
/// `AgentType::as_wire()` (account-wide) or `agent|family` (one model) — see
/// [`entry_key`].
pub const KEY: &str = "phantom.model_limits";

/// When no reset time could be parsed out of the failure text, an entry is
/// still lazily expired this long after it was recorded — a stuck "limited"
/// flag that nothing ever clears would silently blackhole an agent forever.
const DEFAULT_EXPIRY_HOURS: i64 = 5;

pub use crate::models::phantom::LimitScope;

/// What [`detect_limit`] found in one event, before the caller has resolved
/// which model (if any) was active on the connection.
#[derive(Debug, Clone, PartialEq)]
pub struct LimitHit {
    pub scope: LimitScope,
    /// The adapter's own wording, for display — `SessionFailureRecord::title`
    /// or the `Error` event's `message`, whichever produced the match.
    pub message: String,
    /// The raw substring that suggested a reset time (`"resets 5am"`,
    /// `"try again in 3h"`, …), kept verbatim for display even when
    /// [`Self::resets_at`] could not be computed from it.
    pub resets_hint: Option<String>,
    /// Best-effort absolute reset time, in UTC.
    pub resets_at: Option<DateTime<Utc>>,
}

/// What gets persisted for one agent inside the [`KEY`] JSON map.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StoredLimit {
    pub scope: LimitScope,
    /// The model this hit applies to. Always `None` for [`LimitScope::Account`]
    /// (the whole agent is out, not one model); may still be `None` for
    /// [`LimitScope::Model`] when the connection's active model could not be
    /// resolved at hit time (an agent with no model selector at all).
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub model: Option<String>,
    pub message: String,
    pub hit_at: DateTime<Utc>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub resets_hint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub resets_at: Option<DateTime<Utc>>,
}

impl StoredLimit {
    /// The instant this entry should stop being treated as limited: its own
    /// `resets_at` when known, otherwise [`DEFAULT_EXPIRY_HOURS`] after
    /// `hit_at`.
    pub fn expires_at(&self) -> DateTime<Utc> {
        self.resets_at
            .unwrap_or_else(|| self.hit_at + chrono::Duration::hours(DEFAULT_EXPIRY_HOURS))
    }

    fn is_expired(&self, now: DateTime<Utc>) -> bool {
        now >= self.expires_at()
    }
}

type LimitsMap = BTreeMap<String, StoredLimit>;

/// Set once at startup by [`init`] — see `acp::model_catalog::init` for why a
/// second call is a silent no-op and why the startup ordering makes the
/// "dropped for lacking a database" window a non-issue in practice.
static DB_CONN: OnceLock<DatabaseConnection> = OnceLock::new();

pub fn init(conn: DatabaseConnection) {
    let _ = DB_CONN.set(conn);
}

// ─── Detection ──────────────────────────────────────────────────────────

/// Case-insensitive substrings that, anywhere in an `Error`/failure message,
/// mean "this is a quota/rate exhaustion, not an ordinary failure". Kept as
/// one flat list rather than a regex — these are adapter-authored free text
/// from at least three different vendors, so a substring match is both the
/// most robust option and the easiest to extend.
const QUOTA_PATTERNS: &[&str] = &[
    "session limit",
    "usage limit",
    "5-hour limit",
    "5 hour limit",
    "weekly limit",
    "7-day limit",
    "7 day limit",
    "hit your limit",
    "rate limit",
    "rate_limit",
    "quota",
    "insufficient_quota",
    "out of credits",
    "credit balance",
    "spend limit",
    "exceeded your",
    "too many requests",
    "429",
];

/// Narrower subset used to promote a `severity: "warning"` `SessionFailure`
/// to a real hit. A warning-level AIR record is usually a transient,
/// auto-recovering condition (see the type's own docs); only promote it when
/// the text itself says the quota is actually spent, not merely throttled —
/// "rate limit" / "too many requests" / "429" stay error-severity-only.
const EXHAUSTED_PATTERNS: &[&str] = &[
    "session limit",
    "usage limit",
    "5-hour limit",
    "5 hour limit",
    "weekly limit",
    "7-day limit",
    "7 day limit",
    "hit your limit",
    "quota",
    "insufficient_quota",
    "out of credits",
    "credit balance",
    "spend limit",
    "exceeded your",
];

/// Phrasing that means the WHOLE account/session is out, as opposed to one
/// model or provider key. Anything else defaults to [`LimitScope::Model`] —
/// see the module doc and the type's own docs for why that is the safer
/// default (a model-scoped false-Account would silently take every agent
/// model out of rotation).
const ACCOUNT_SCOPE_PATTERNS: &[&str] = &[
    "session limit",
    "usage limit",
    "plan limit",
    "5-hour limit",
    "5 hour limit",
    "weekly limit",
    "7-day limit",
    "7 day limit",
    "hit your limit",
];

/// Agents whose quota is one subscription window shared by every model
/// (Claude's 5 h / weekly windows, the ChatGPT plan behind Codex). For them an
/// exhausted-quota message is account-wide even without the "session limit"
/// wording; OpenCode & co. only borrow a provider key, so they stay
/// model-scoped.
fn quota_is_account_wide(agent_type: AgentType) -> bool {
    matches!(agent_type, AgentType::ClaudeCode | AgentType::Codex)
}

fn contains_any(haystack: &str, needles: &[&str]) -> bool {
    let lower = haystack.to_lowercase();
    needles.iter().any(|n| lower.contains(n))
}

fn classify_scope(agent_type: AgentType, text: &str) -> LimitScope {
    if contains_any(text, ACCOUNT_SCOPE_PATTERNS)
        // A transient throttle ("rate limit", "429") clears in seconds and is
        // never promoted; only a spent quota is.
        || (quota_is_account_wide(agent_type) && contains_any(text, EXHAUSTED_PATTERNS))
    {
        LimitScope::Account
    } else {
        LimitScope::Model
    }
}

fn detect_from_failure(agent_type: AgentType, record: &SessionFailureRecord) -> Option<LimitHit> {
    if record.category != "limit" {
        return None;
    }
    let combined = format!(
        "{} {}",
        record.title,
        record.details.as_deref().unwrap_or_default()
    );
    if record.severity == "warning" && !contains_any(&combined, EXHAUSTED_PATTERNS) {
        return None;
    }
    let scope = classify_scope(agent_type, &combined);
    let (resets_hint, resets_at) = parse_reset_hint(&combined);
    let message = if record.title.trim().is_empty() {
        combined.trim().to_string()
    } else {
        record.title.clone()
    };
    Some(LimitHit {
        scope,
        message,
        resets_hint,
        resets_at,
    })
}

fn detect_from_text(
    agent_type: AgentType,
    message: &str,
    details: Option<&str>,
) -> Option<LimitHit> {
    let combined = format!("{message} {}", details.unwrap_or_default());
    if !contains_any(&combined, QUOTA_PATTERNS) {
        return None;
    }
    let scope = classify_scope(agent_type, &combined);
    let (resets_hint, resets_at) = parse_reset_hint(&combined);
    Some(LimitHit {
        scope,
        message: message.to_string(),
        resets_hint,
        resets_at,
    })
}

/// Inspect one ACP event for a quota/usage-limit signal. Detection is
/// text-based; `agent_type` only decides the *scope* of a spent quota (see
/// [`quota_is_account_wide`]) and is logged when a hit is found.
///
/// Checks, in order: a JetBrains AIR `SessionFailure` whose `category` is
/// `"limit"` (any `severity: "error"`; `severity: "warning"` only when the
/// text itself says the quota is exhausted rather than merely throttled —
/// see [`EXHAUSTED_PATTERNS`]), then a plain `Error` event whose `message`/
/// `details` matches one of [`QUOTA_PATTERNS`]. Every other event variant —
/// including the non-terminal `TurnRetrying` — is not inspected: a retry
/// banner is by definition not a spent quota.
pub fn detect_limit(agent_type: AgentType, event: &AcpEvent) -> Option<LimitHit> {
    let hit = match event {
        AcpEvent::SessionFailure { record } => detect_from_failure(agent_type, record),
        AcpEvent::Error {
            message, details, ..
        } => detect_from_text(agent_type, message, details.as_deref()),
        _ => None,
    }?;
    tracing::info!(
        target: "codeg_lib::acp::model_limits",
        agent_type = %agent_type.as_wire(),
        scope = ?hit.scope,
        resets_hint = ?hit.resets_hint,
        "model_limits: detected a quota/usage-limit hit"
    );
    Some(hit)
}

// ─── Reset-time parsing ─────────────────────────────────────────────────

fn reset_clock_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)resets?\s*(?:at\s*)?(\d{1,2})(?::(\d{2}))?\s*(am|pm)(?:\s*\(([A-Za-z0-9_/+-]+)\))?",
        )
        .expect("reset-clock pattern is a valid regex")
    })
}

fn try_again_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)try again in\s*(\d+)\s*(hours?|hrs?|h|minutes?|mins?|m|seconds?|secs?|s)\b",
        )
        .expect("try-again pattern is a valid regex")
    })
}

fn retry_after_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)retry-after:?\s*(\d+)").expect("retry-after pattern is a valid regex")
    })
}

fn to_24h(hour12: u32, meridiem: &str) -> u32 {
    let h = hour12 % 12;
    if meridiem.eq_ignore_ascii_case("pm") {
        h + 12
    } else {
        h
    }
}

fn duration_for(n: i64, unit: &str) -> chrono::Duration {
    let unit = unit.to_lowercase();
    if unit.starts_with('h') {
        chrono::Duration::hours(n)
    } else if unit.starts_with('m') {
        chrono::Duration::minutes(n)
    } else {
        chrono::Duration::seconds(n)
    }
}

/// Next wall-clock occurrence of `hour:minute` in timezone `tz`, at or after
/// `now`. Generic over `chrono::TimeZone` so the same logic serves both a
/// parsed IANA name (`chrono_tz::Tz`) and the process's local timezone
/// (`chrono::Local`) — see [`compute_reset_at`]. `None` only for a
/// pathological (nonexistent/ambiguous with no earliest) local time, which a
/// clock-hour input never produces in practice.
fn next_occurrence_utc<Z: TimeZone>(tz: Z, hour: u32, minute: u32) -> Option<DateTime<Utc>>
where
    Z::Offset: Copy,
{
    let now_in_tz = Utc::now().with_timezone(&tz);
    let today = now_in_tz.date_naive();
    let naive = today.and_hms_opt(hour, minute, 0)?;
    let mut candidate = tz.from_local_datetime(&naive).earliest()?;
    if candidate <= now_in_tz {
        candidate += chrono::Duration::days(1);
    }
    Some(candidate.with_timezone(&Utc))
}

fn compute_reset_at(hour24: u32, minute: u32, tz_name: Option<&str>) -> Option<DateTime<Utc>> {
    match tz_name.and_then(|s| s.parse::<chrono_tz::Tz>().ok()) {
        Some(tz) => next_occurrence_utc(tz, hour24, minute),
        None => next_occurrence_utc(chrono::Local, hour24, minute),
    }
}

/// Pull a reset hint out of free text, trying each pattern in turn and
/// stopping at the first match: a wall-clock time (`"resets 5am"`, optionally
/// with minutes and/or an IANA zone in parens), a relative wait
/// (`"try again in 3h"`), or an HTTP `Retry-After`-style second count.
/// `resets_hint` is always the raw matched substring (for display even when
/// the absolute time below couldn't be computed); `resets_at` is best-effort
/// and `None` when nothing matched or the match couldn't be turned into a
/// timestamp.
fn parse_reset_hint(text: &str) -> (Option<String>, Option<DateTime<Utc>>) {
    if let Some(caps) = reset_clock_re().captures(text) {
        let whole = caps.get(0).map(|m| m.as_str().trim().to_string());
        let hour12: u32 = caps
            .get(1)
            .and_then(|m| m.as_str().parse().ok())
            .unwrap_or(0);
        let minute: u32 = caps
            .get(2)
            .and_then(|m| m.as_str().parse().ok())
            .unwrap_or(0);
        let meridiem = caps.get(3).map(|m| m.as_str()).unwrap_or("am");
        let tz_name = caps.get(4).map(|m| m.as_str());
        let hour24 = to_24h(hour12, meridiem);
        return (whole, compute_reset_at(hour24, minute, tz_name));
    }
    if let Some(caps) = try_again_re().captures(text) {
        let whole = caps.get(0).map(|m| m.as_str().trim().to_string());
        let n: i64 = caps
            .get(1)
            .and_then(|m| m.as_str().parse().ok())
            .unwrap_or(0);
        let unit = caps.get(2).map(|m| m.as_str()).unwrap_or("s");
        return (whole, Some(Utc::now() + duration_for(n, unit)));
    }
    if let Some(caps) = retry_after_re().captures(text) {
        let whole = caps.get(0).map(|m| m.as_str().trim().to_string());
        let secs: i64 = caps
            .get(1)
            .and_then(|m| m.as_str().parse().ok())
            .unwrap_or(0);
        return (whole, Some(Utc::now() + chrono::Duration::seconds(secs)));
    }
    (None, None)
}

// ─── Persistence ────────────────────────────────────────────────────────

/// Record a detected hit for `agent_type`. `model` is the connection's
/// active model at hit time (see `acp::connection::current_model_id_from_opts`),
/// supplied by the caller rather than resolved here — this module has no
/// access to `SessionState`. Ignored (dropped) for [`LimitScope::Account`],
/// where it would be misleading: the whole agent is out, not one model.
///
/// Cheap and synchronous up to the spawn; the actual read-modify-write against
/// [`KEY`] happens in a detached task so this never blocks the ACP event path
/// it is called from. A DB hiccup is logged and dropped, matching
/// `model_catalog::record_seen`.
pub fn record_hit(agent_type: AgentType, hit: LimitHit, model: Option<String>) {
    let Some(conn) = DB_CONN.get().cloned() else {
        tracing::debug!(
            target: "codeg_lib::acp::model_limits",
            agent_type = %agent_type.as_wire(),
            "model_limits: database not wired up yet, dropping a limit hit"
        );
        return;
    };
    let agent_wire = agent_type.as_wire().into_owned();
    let stored = StoredLimit {
        model: match hit.scope {
            LimitScope::Account => None,
            LimitScope::Model => model,
        },
        scope: hit.scope,
        message: hit.message,
        hit_at: Utc::now(),
        resets_hint: hit.resets_hint,
        resets_at: hit.resets_at,
    };
    tokio::spawn(async move {
        if let Err(e) = persist_hit(&conn, &agent_wire, stored).await {
            tracing::warn!(
                target: "codeg_lib::acp::model_limits",
                agent_type = %agent_wire,
                error = %e,
                "model_limits: failed to persist a limit hit"
            );
        }
    });
}

/// Like [`record_hit`], but never shortens a limit already in force: a breaker
/// that opens for a few minutes must not replace a quota limit that lasts hours.
pub fn record_hit_unless_longer(agent_type: AgentType, hit: LimitHit) {
    let Some(conn) = DB_CONN.get().cloned() else {
        return;
    };
    let agent_wire = agent_type.as_wire().into_owned();
    let stored = StoredLimit {
        model: None,
        scope: hit.scope,
        message: hit.message,
        hit_at: Utc::now(),
        resets_hint: hit.resets_hint,
        resets_at: hit.resets_at,
    };
    tokio::spawn(async move {
        if let Some(live) = account_limit(&load_all(&conn).await, &agent_wire) {
            if live.expires_at() >= stored.expires_at() {
                return;
            }
        }
        if let Err(e) = persist_hit(&conn, &agent_wire, stored).await {
            tracing::warn!(
                target: "codeg_lib::acp::model_limits",
                agent_type = %agent_wire,
                error = %e,
                "model_limits: failed to persist a breaker"
            );
        }
    });
}

async fn read_map(conn: &DatabaseConnection) -> LimitsMap {
    match app_metadata_service::get_value(conn, KEY).await {
        Ok(Some(raw)) => serde_json::from_str(&raw).unwrap_or_default(),
        _ => LimitsMap::default(),
    }
}

/// Merge one hit into the stored map. Expired entries are dropped on the way
/// (lazy expiry, same as [`load_all`]).
///
/// - An account-wide hit replaces everything recorded for the agent: it covers
///   every model, so the model entries add nothing.
/// - A model-scoped hit NEVER overwrites a live account-wide one (the 6 Dec
///   incident: an `opus` entry was stored over Claude's 5-hour limit and Claude
///   looked usable again). Otherwise it lands under its own `agent|family` key,
///   so limits for several models of one agent coexist.
pub async fn persist_hit(
    conn: &DatabaseConnection,
    agent_wire: &str,
    stored: StoredLimit,
) -> Result<(), DbError> {
    let mut map = read_map(conn).await;
    let now = Utc::now();
    map.retain(|_, v| !v.is_expired(now));
    match stored.scope {
        LimitScope::Account => {
            map.retain(|k, _| !belongs_to(k, agent_wire));
            map.insert(agent_wire.to_string(), stored);
        }
        LimitScope::Model => {
            if map
                .iter()
                .any(|(k, v)| belongs_to(k, agent_wire) && v.scope == LimitScope::Account)
            {
                return Ok(());
            }
            let key = entry_key(agent_wire, stored.model.as_deref());
            map.insert(key, stored);
        }
    }
    let json = serde_json::to_string(&map).unwrap_or_else(|_| "{}".to_string());
    app_metadata_service::upsert_value(conn, KEY, &json).await
}

/// Read every agent's current limit, already filtered to the still-active
/// ones (an expired entry is dropped here rather than eagerly swept from the
/// row — the same lazy-expiry approach as everywhere else the codebase reads
/// TTL'd state). Keyed by `AgentType::as_wire()`.
pub async fn load_all(conn: &DatabaseConnection) -> HashMap<String, StoredLimit> {
    let map = read_map(conn).await;
    let now = Utc::now();
    map.into_iter()
        .filter(|(_, v)| !v.is_expired(now))
        .collect()
}


// ─── Lookup helpers ─────────────────────────────────────────────────────

/// Storage key of one entry inside [`KEY`]'s map. An account-wide limit lives
/// under the bare agent wire name; a model-scoped one under `agent|family`, so
/// several models of one agent can be limited at once (`claude_code|opus` and
/// `claude_code|sonnet`). Entries written before this scheme (a model-scoped
/// one under the bare agent name) still resolve: every lookup goes through
/// [`agent_entries`], which matches both shapes.
fn entry_key(agent_wire: &str, model: Option<&str>) -> String {
    match model.map(str::trim).filter(|m| !m.is_empty()) {
        Some(m) => format!(
            "{agent_wire}|{}",
            crate::acp::delegation::router::family_of(m)
        ),
        None => agent_wire.to_string(),
    }
}

fn belongs_to(key: &str, agent_wire: &str) -> bool {
    key == agent_wire
        || key
            .strip_prefix(agent_wire)
            .is_some_and(|rest| rest.starts_with('|'))
}

/// Whether two model spellings name the same model — or, for Claude, the same
/// family: the alias a connection reports (`opus`, from
/// `current_model_id_from_opts`) and the full id the scorecard keys on
/// (`claude-opus-5-5`). A provider prefix (`opencode/x`) is ignored.
pub fn same_model(a: &str, b: &str) -> bool {
    let norm = |s: &str| s.trim().to_lowercase();
    let (a, b) = (norm(a), norm(b));
    if a.is_empty() || b.is_empty() {
        return false;
    }
    if a == b {
        return true;
    }
    let tail = |s: &str| s.rsplit('/').next().unwrap_or(s).to_string();
    tail(&a) == tail(&b)
        || crate::acp::delegation::router::family_of(&a)
            == crate::acp::delegation::router::family_of(&b)
}

/// Every entry of `limits` (as returned by [`load_all`]) that belongs to
/// `agent_wire`, whichever key shape it was stored under.
pub fn agent_entries<'a>(
    limits: &'a HashMap<String, StoredLimit>,
    agent_wire: &str,
) -> Vec<&'a StoredLimit> {
    limits
        .iter()
        .filter(|(k, _)| belongs_to(k, agent_wire))
        .map(|(_, v)| v)
        .collect()
}

/// The live account-wide limit of `agent_wire`, if any: while it holds, every
/// model of the agent is out.
pub fn account_limit<'a>(
    limits: &'a HashMap<String, StoredLimit>,
    agent_wire: &str,
) -> Option<&'a StoredLimit> {
    agent_entries(limits, agent_wire)
        .into_iter()
        .find(|l| l.scope == LimitScope::Account)
}

/// The entry that currently applies to `(agent_wire, model)`: the account-wide
/// one, else the most recent model-scoped entry naming the same model (alias
/// or full id — see [`same_model`]).
pub fn limit_applying<'a>(
    limits: &'a HashMap<String, StoredLimit>,
    agent_wire: &str,
    model: &str,
) -> Option<&'a StoredLimit> {
    account_limit(limits, agent_wire).or_else(|| {
        agent_entries(limits, agent_wire)
            .into_iter()
            .filter(|l| l.scope == LimitScope::Model)
            .filter(|l| l.model.as_deref().is_some_and(|m| same_model(m, model)))
            .max_by_key(|l| l.hit_at)
    })
}

/// The soonest instant any live limit lifts (an entry with no parsed reset
/// counts as lapsing [`DEFAULT_EXPIRY_HOURS`] after it was recorded).
pub fn earliest_reset(limits: &HashMap<String, StoredLimit>) -> Option<DateTime<Utc>> {
    limits.values().map(StoredLimit::expires_at).min()
}

/// `HH:MM` of `at` in Bogotá time — where Julian reads the hour.
pub fn hhmm_bogota(at: DateTime<Utc>) -> String {
    at.with_timezone(&chrono_tz::America::Bogota)
        .format("%H:%M")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acp::types::{AcpEvent as Ev, SessionFailureRecord as Rec};

    fn failure(category: &str, severity: &str, title: &str, details: Option<&str>) -> Ev {
        Ev::SessionFailure {
            record: Rec {
                id: "f1".to_string(),
                revision: 1,
                category: category.to_string(),
                severity: severity.to_string(),
                title: title.to_string(),
                details: details.map(str::to_string),
                actions: vec![],
                resolved: false,
                echoed_in_reply: false,
                echoed_text: None,
            },
        }
    }

    fn error_event(message: &str, details: Option<&str>) -> Ev {
        Ev::Error {
            message: message.to_string(),
            agent_type: "claude_code".to_string(),
            code: None,
            details: details.map(str::to_string),
            terminal: false,
        }
    }

    // ─── detect_limit: SessionFailure ─────────────────────────────────────

    #[test]
    fn session_failure_limit_category_error_severity_is_always_a_hit() {
        let ev = failure("limit", "error", "You've hit your session limit", None);
        let hit = detect_limit(AgentType::ClaudeCode, &ev).expect("detected");
        assert_eq!(hit.scope, LimitScope::Account);
    }

    #[test]
    fn session_failure_non_limit_category_is_never_a_hit() {
        let ev = failure("connection", "error", "Lost connection to the agent", None);
        assert!(detect_limit(AgentType::ClaudeCode, &ev).is_none());
    }

    #[test]
    fn session_failure_warning_without_exhaustion_language_is_not_a_hit() {
        // A transient rate-limit warning that auto-recovers, not a spent quota.
        let ev = failure("limit", "warning", "Rate limited, retrying shortly", None);
        assert!(detect_limit(AgentType::ClaudeCode, &ev).is_none());
    }

    #[test]
    fn session_failure_warning_with_exhaustion_language_is_promoted_to_a_hit() {
        let ev = failure(
            "limit",
            "warning",
            "You have exceeded your current quota",
            None,
        );
        assert!(detect_limit(AgentType::ClaudeCode, &ev).is_some());
    }

    #[test]
    fn session_failure_falls_back_to_details_when_title_is_empty() {
        let ev = failure(
            "limit",
            "error",
            "",
            Some("usage limit reached, resets 5am"),
        );
        let hit = detect_limit(AgentType::ClaudeCode, &ev).expect("detected");
        assert_eq!(hit.scope, LimitScope::Account);
        assert!(hit.message.contains("resets 5am"));
    }

    // ─── detect_limit: Error text (Claude / OpenCode-OpenRouter / generic) ─

    #[test]
    fn claude_session_limit_text_is_detected_as_account_scope() {
        let ev = error_event("You've hit your session limit · resets 5am", None);
        let hit = detect_limit(AgentType::ClaudeCode, &ev).expect("detected");
        assert_eq!(hit.scope, LimitScope::Account);
        assert_eq!(hit.resets_hint.as_deref(), Some("resets 5am"));
    }

    #[test]
    fn openrouter_429_text_is_detected_as_model_scope() {
        let ev = error_event(
            "OpenRouter error 429: Rate limit exceeded, please try again in 20s",
            None,
        );
        let hit = detect_limit(AgentType::OpenCode, &ev).expect("detected");
        assert_eq!(hit.scope, LimitScope::Model);
        assert_eq!(hit.resets_hint.as_deref(), Some("try again in 20s"));
    }

    #[test]
    fn generic_openai_style_quota_text_is_detected() {
        let ev = error_event(
            "insufficient_quota: You exceeded your current quota, check your plan and billing details.",
            None,
        );
        // A plain provider key (OpenCode) only loses the model it was using...
        let hit = detect_limit(AgentType::OpenCode, &ev).expect("detected");
        assert_eq!(hit.scope, LimitScope::Model);
        // ...but Codex's quota belongs to the whole ChatGPT account.
        let hit = detect_limit(AgentType::Codex, &ev).expect("detected");
        assert_eq!(hit.scope, LimitScope::Account);
    }

    // ─── scope: Claude/Codex windows are account-wide (the 6 Dec incident) ──

    #[test]
    fn claude_five_hour_limit_text_is_account_scope() {
        // Verbatim from the incident: this used to land as `Model` (so a single
        // Opus entry "limited" Claude) and did not even match QUOTA_PATTERNS.
        let ev = error_event(
            "You've hit your 5-hour limit · resets 5pm (America/Bogota)",
            None,
        );
        let hit = detect_limit(AgentType::ClaudeCode, &ev).expect("detected");
        assert_eq!(hit.scope, LimitScope::Account);
        assert_eq!(
            hit.resets_hint.as_deref(),
            Some("resets 5pm (America/Bogota)")
        );
    }

    #[test]
    fn claude_weekly_and_seven_day_limits_are_account_scope() {
        for text in [
            "You've hit your weekly limit · resets Mon 9am",
            "Claude usage: you have reached your 7-day limit",
            "You've hit your limit · resets 3am",
        ] {
            let ev = error_event(text, None);
            let hit = detect_limit(AgentType::ClaudeCode, &ev)
                .unwrap_or_else(|| panic!("not detected: {text}"));
            assert_eq!(hit.scope, LimitScope::Account, "{text}");
        }
    }

    #[test]
    fn session_failure_with_a_five_hour_limit_is_account_scope() {
        let ev = failure(
            "limit",
            "error",
            "You've hit your 5-hour limit",
            Some("resets 5pm (America/Bogota)"),
        );
        let hit = detect_limit(AgentType::ClaudeCode, &ev).expect("detected");
        assert_eq!(hit.scope, LimitScope::Account);
    }

    #[test]
    fn a_warning_that_says_the_five_hour_limit_is_hit_is_promoted() {
        let ev = failure("limit", "warning", "You've hit your 5-hour limit", None);
        assert!(detect_limit(AgentType::ClaudeCode, &ev).is_some());
    }

    #[test]
    fn any_exhausted_quota_on_claude_or_codex_is_account_scope() {
        let ev = error_event("You exceeded your current quota", None);
        for agent in [AgentType::ClaudeCode, AgentType::Codex] {
            let hit = detect_limit(agent, &ev).expect("detected");
            assert_eq!(hit.scope, LimitScope::Account, "{agent:?}");
        }
        // The same words on an agent that only borrows a provider key stay
        // model-scoped.
        let hit = detect_limit(AgentType::OpenCode, &ev).expect("detected");
        assert_eq!(hit.scope, LimitScope::Model);
    }

    #[test]
    fn a_transient_rate_limit_is_not_promoted_to_account_scope() {
        // A throttle clears in seconds; treating it as the whole account being
        // out would blackhole Claude for the default 5 h window.
        let ev = error_event("429 Too Many Requests: rate limit, retry in a moment", None);
        let hit = detect_limit(AgentType::ClaudeCode, &ev).expect("detected");
        assert_eq!(hit.scope, LimitScope::Model);
    }

    #[test]
    fn ordinary_error_text_is_not_a_hit() {
        let ev = error_event("Failed to parse the agent's response", None);
        assert!(detect_limit(AgentType::ClaudeCode, &ev).is_none());
    }

    #[test]
    fn turn_retrying_is_never_inspected_even_with_quota_wording() {
        // Non-terminal by design (see the type's own docs) — never a hit.
        let ev = Ev::TurnRetrying {
            message: "quota exceeded, retrying".to_string(),
            error_status: Some(429),
            attempt: Some(1),
            max_retries: Some(3),
            retry_delay_ms: Some(1000),
            echoed_in_reply: false,
            echoed_text: None,
        };
        assert!(detect_limit(AgentType::Codex, &ev).is_none());
    }

    #[test]
    fn details_are_matched_alongside_the_message() {
        let ev = error_event("Request failed", Some("429 too many requests"));
        assert!(detect_limit(AgentType::Codex, &ev).is_some());
    }

    // ─── reset-hint parsing ─────────────────────────────────────────────

    #[test]
    fn parses_a_bare_am_pm_clock_time() {
        let (hint, at) = parse_reset_hint("You've hit your limit, resets 5am");
        assert_eq!(hint.as_deref(), Some("resets 5am"));
        assert!(at.is_some());
    }

    #[test]
    fn parses_resets_at_phrasing_with_minutes() {
        let (hint, at) = parse_reset_hint("limit reached, resets at 11:30pm");
        assert_eq!(hint.as_deref(), Some("resets at 11:30pm"));
        assert!(at.is_some());
    }

    #[test]
    fn a_clock_time_already_passed_today_rolls_to_tomorrow() {
        // 00:00 has certainly already passed relative to "now" in any
        // timezone reachable from this process, so the computed instant must
        // be at least a few hours out, never in the past.
        let (_, at) = parse_reset_hint("resets 12am");
        let at = at.expect("computed a reset time");
        assert!(at > Utc::now() - chrono::Duration::minutes(1));
    }

    #[test]
    fn parses_try_again_in_hours() {
        let now = Utc::now();
        let (hint, at) = parse_reset_hint("rate limited, try again in 3h");
        assert_eq!(hint.as_deref(), Some("try again in 3h"));
        let at = at.expect("computed");
        assert!(at >= now + chrono::Duration::minutes(179));
        assert!(at <= now + chrono::Duration::minutes(181));
    }

    #[test]
    fn parses_retry_after_seconds() {
        let now = Utc::now();
        let (hint, at) = parse_reset_hint("429 Too Many Requests. Retry-After: 120");
        assert_eq!(hint.as_deref(), Some("Retry-After: 120"));
        let at = at.expect("computed");
        assert!(at >= now + chrono::Duration::seconds(115));
        assert!(at <= now + chrono::Duration::seconds(125));
    }

    #[test]
    fn no_recognizable_pattern_yields_no_hint() {
        let (hint, at) = parse_reset_hint("quota exceeded, contact support");
        assert!(hint.is_none());
        assert!(at.is_none());
    }

    // ─── expiry ───────────────────────────────────────────────────────────

    #[test]
    fn an_entry_with_a_known_reset_time_expires_exactly_then() {
        let hit_at = Utc::now() - chrono::Duration::minutes(10);
        let resets_at = Utc::now() + chrono::Duration::minutes(10);
        let entry = StoredLimit {
            scope: LimitScope::Account,
            model: None,
            message: "m".to_string(),
            hit_at,
            resets_hint: None,
            resets_at: Some(resets_at),
        };
        assert!(!entry.is_expired(Utc::now()));
        assert!(entry.is_expired(resets_at + chrono::Duration::seconds(1)));
    }

    #[test]
    fn an_entry_with_no_reset_time_expires_after_the_default_window() {
        let hit_at = Utc::now() - chrono::Duration::hours(4);
        let entry = StoredLimit {
            scope: LimitScope::Account,
            model: None,
            message: "m".to_string(),
            hit_at,
            resets_hint: None,
            resets_at: None,
        };
        assert!(!entry.is_expired(Utc::now()), "4h < the 5h default window");
        assert!(entry.is_expired(hit_at + chrono::Duration::hours(6)));
    }

    // ─── persistence round-trip ────────────────────────────────────────

    #[tokio::test]
    async fn load_all_drops_expired_entries_and_keeps_live_ones() {
        let db = crate::db::test_helpers::fresh_in_memory_db().await;
        let live = StoredLimit {
            scope: LimitScope::Model,
            model: Some("claude-sonnet-5".to_string()),
            message: "live".to_string(),
            hit_at: Utc::now(),
            resets_hint: None,
            resets_at: Some(Utc::now() + chrono::Duration::hours(1)),
        };
        let expired = StoredLimit {
            scope: LimitScope::Account,
            model: None,
            message: "expired".to_string(),
            hit_at: Utc::now() - chrono::Duration::hours(10),
            resets_hint: None,
            resets_at: Some(Utc::now() - chrono::Duration::hours(1)),
        };
        persist_hit(&db.conn, "claude_code", live.clone())
            .await
            .expect("persist live");
        persist_hit(&db.conn, "codex", expired)
            .await
            .expect("persist expired");

        let all = load_all(&db.conn).await;
        assert_eq!(all.len(), 1);
        assert_eq!(agent_entries(&all, "claude_code"), vec![&live]);
        assert!(agent_entries(&all, "codex").is_empty());
    }

    #[tokio::test]
    async fn record_hit_drops_the_model_for_account_scope() {
        let db = crate::db::test_helpers::fresh_in_memory_db().await;
        init(db.conn.clone());
        record_hit(
            AgentType::ClaudeCode,
            LimitHit {
                scope: LimitScope::Account,
                message: "session limit".to_string(),
                resets_hint: None,
                resets_at: None,
            },
            Some("claude-sonnet-5".to_string()),
        );
        // The write is spawned; give the runtime a turn to run it.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let all = load_all(&db.conn).await;
        let entry = all.get("claude_code").expect("recorded");
        assert_eq!(entry.scope, LimitScope::Account);
        assert!(entry.model.is_none());
    }

    #[tokio::test]
    async fn a_second_hit_for_the_same_model_replaces_the_first_without_touching_others() {
        let db = crate::db::test_helpers::fresh_in_memory_db().await;
        persist_hit(
            &db.conn,
            "claude_code",
            StoredLimit {
                scope: LimitScope::Model,
                model: Some("claude-opus-5".to_string()),
                message: "first".to_string(),
                hit_at: Utc::now(),
                resets_hint: None,
                resets_at: Some(Utc::now() + chrono::Duration::hours(1)),
            },
        )
        .await
        .expect("first persist");
        persist_hit(
            &db.conn,
            "codex",
            StoredLimit {
                scope: LimitScope::Account,
                model: None,
                message: "other agent".to_string(),
                hit_at: Utc::now(),
                resets_hint: None,
                resets_at: Some(Utc::now() + chrono::Duration::hours(1)),
            },
        )
        .await
        .expect("second persist");
        persist_hit(
            &db.conn,
            "claude_code",
            StoredLimit {
                scope: LimitScope::Model,
                model: Some("claude-opus-5".to_string()),
                message: "second".to_string(),
                hit_at: Utc::now(),
                resets_hint: None,
                resets_at: Some(Utc::now() + chrono::Duration::hours(1)),
            },
        )
        .await
        .expect("third persist");

        let all = load_all(&db.conn).await;
        assert_eq!(all.len(), 2);
        let claude = agent_entries(&all, "claude_code");
        assert_eq!(claude.len(), 1);
        assert_eq!(claude[0].message, "second");
        assert_eq!(agent_entries(&all, "codex")[0].message, "other agent");
    }

    // ─── several models per agent; Account is never overwritten (6 Dec) ────

    fn stored(scope: LimitScope, model: Option<&str>, msg: &str, hours: i64) -> StoredLimit {
        StoredLimit {
            scope,
            model: model.map(str::to_string),
            message: msg.to_string(),
            hit_at: Utc::now(),
            resets_hint: None,
            resets_at: Some(Utc::now() + chrono::Duration::hours(hours)),
        }
    }

    #[test]
    fn same_model_matches_the_alias_and_the_full_name_of_one_family() {
        assert!(same_model("opus", "claude-opus-5-5"));
        assert!(same_model("claude-sonnet-5-5", "sonnet"));
        assert!(same_model(" Claude-Opus-5-5 ", "claude-opus-5-5"));
        assert!(same_model("opencode/deepseek-v4.1-flash-free", "deepseek-v4.1-flash-free"));
        assert!(same_model("opencode/big-pickle", "big-pickle"));
        assert!(!same_model("opus", "claude-sonnet-5-5"));
        assert!(!same_model("deepseek-v4.1-flash-free", "mimo-v2.6-flash-free"));
        assert!(!same_model("", "opus"));
        assert!(!same_model("opus", "  "));
    }

    #[tokio::test]
    async fn a_model_hit_never_overwrites_a_live_account_limit() {
        let db = crate::db::test_helpers::fresh_in_memory_db().await;
        persist_hit(
            &db.conn,
            "claude_code",
            stored(LimitScope::Account, None, "5-hour limit", 3),
        )
        .await
        .expect("account");
        persist_hit(
            &db.conn,
            "claude_code",
            stored(LimitScope::Model, Some("opus"), "opus 429", 1),
        )
        .await
        .expect("model");
        let all = load_all(&db.conn).await;
        let account = account_limit(&all, "claude_code").expect("account survives");
        assert_eq!(account.message, "5-hour limit");
        assert_eq!(agent_entries(&all, "claude_code").len(), 1);
    }

    #[tokio::test]
    async fn hits_for_several_models_of_one_agent_are_all_kept() {
        let db = crate::db::test_helpers::fresh_in_memory_db().await;
        persist_hit(
            &db.conn,
            "claude_code",
            stored(LimitScope::Model, Some("opus"), "first", 1),
        )
        .await
        .expect("opus");
        persist_hit(
            &db.conn,
            "claude_code",
            stored(LimitScope::Model, Some("claude-sonnet-5-5"), "second", 1),
        )
        .await
        .expect("sonnet");
        let all = load_all(&db.conn).await;
        assert_eq!(
            limit_applying(&all, "claude_code", "claude-opus-5-5").map(|l| l.message.as_str()),
            Some("first")
        );
        assert_eq!(
            limit_applying(&all, "claude_code", "sonnet").map(|l| l.message.as_str()),
            Some("second")
        );
        assert!(limit_applying(&all, "claude_code", "claude-haiku-5-5").is_none());
        assert!(account_limit(&all, "claude_code").is_none());
    }

    #[tokio::test]
    async fn an_account_hit_covers_every_model_and_replaces_the_model_entries() {
        let db = crate::db::test_helpers::fresh_in_memory_db().await;
        persist_hit(
            &db.conn,
            "claude_code",
            stored(LimitScope::Model, Some("opus"), "model", 1),
        )
        .await
        .expect("model");
        persist_hit(
            &db.conn,
            "claude_code",
            stored(LimitScope::Account, None, "account", 3),
        )
        .await
        .expect("account");
        let all = load_all(&db.conn).await;
        assert_eq!(agent_entries(&all, "claude_code").len(), 1);
        assert_eq!(
            limit_applying(&all, "claude_code", "claude-haiku-5-5").map(|l| l.message.as_str()),
            Some("account")
        );
    }

    #[tokio::test]
    async fn a_model_hit_replaces_an_expired_account_limit() {
        let db = crate::db::test_helpers::fresh_in_memory_db().await;
        persist_hit(
            &db.conn,
            "claude_code",
            stored(LimitScope::Account, None, "old window", -1),
        )
        .await
        .expect("expired account");
        persist_hit(
            &db.conn,
            "claude_code",
            stored(LimitScope::Model, Some("opus"), "fresh", 1),
        )
        .await
        .expect("model");
        let all = load_all(&db.conn).await;
        assert!(account_limit(&all, "claude_code").is_none());
        assert!(limit_applying(&all, "claude_code", "opus").is_some());
    }

    #[test]
    fn earliest_reset_is_the_soonest_end_of_any_live_limit() {
        let mut limits = HashMap::new();
        limits.insert("codex".to_string(), stored(LimitScope::Account, None, "a", 2));
        limits.insert("claude_code".to_string(), stored(LimitScope::Account, None, "b", 1));
        // No reset known: it lapses after the default window, so it never wins.
        let mut unknown = stored(LimitScope::Account, None, "c", 0);
        unknown.resets_at = None;
        limits.insert("open_code".to_string(), unknown);
        let soonest = earliest_reset(&limits).expect("some");
        let expected = Utc::now() + chrono::Duration::hours(1);
        assert!((soonest - expected).num_seconds().abs() < 5);
        assert!(earliest_reset(&HashMap::new()).is_none());
    }

    #[test]
    fn hhmm_bogota_formats_in_colombian_time() {
        let at = DateTime::parse_from_rfc3339("2026-12-07T00:30:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(hhmm_bogota(at), "19:30");
    }
}
