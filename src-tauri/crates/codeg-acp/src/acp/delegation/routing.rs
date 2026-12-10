//! Glue between `delegate_to_agent` and the pure [`super::router`].
//!
//! [`plan_with`] turns the call's routing arguments (`agent_type: "auto"`,
//! `task_kind`, `difficulty`, `effort`) into a concrete agent / model / effort.
//! [`DbRouting`] feeds it with live data (scorecard: available models, quota
//! limits, measured tool errors) and persists what the router learns in
//! `app_metadata` (`phantom.router.stats`, `.profile`, `.log`).

use std::collections::{BTreeMap, HashMap};

use async_trait::async_trait;
use chrono::Utc;
use sea_orm::DatabaseConnection;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::Mutex;

use super::router::{
    self, CandidateModel, Difficulty, Effort, Profile, RouteInput, RouterStats, ScorecardHint,
    Signal, TaskKind,
};
use crate::db::service::app_metadata_service;
use crate::models::model_scorecard::ModelScorecardEntry;
use crate::models::AgentType;

pub const STATS_KEY: &str = "phantom.router.stats";
pub const PROFILE_KEY: &str = "phantom.router.profile";
pub const LOG_KEY: &str = "phantom.router.log";
const LOG_CAP: usize = 300;
/// A free model is only routed to once it has this much measured history:
/// the catalog lists several free models that are deprecated or broken.
const FREE_MIN_TOOL_CALLS: u64 = 20;
/// …or once the router itself has finished this many tasks on it.
const LEARNED_MIN_TASKS: u32 = 3;
/// With at least `LEARNED_MIN_TASKS` tasks, a good rate below this blacklists
/// the (agent, family).
const BLACKLIST_BELOW_RATE: f64 = 0.35;
/// Chance that an easy `auto` task goes to an unmeasured trial model.
const TRIAL_PROBABILITY: f64 = 0.05;

/// Routing-relevant arguments of one `delegate_to_agent` call.
#[derive(Debug, Clone, Default)]
pub struct RoutingArgs {
    /// `agent_type: "auto"`.
    pub auto: bool,
    pub agent_type: Option<AgentType>,
    pub model: Option<String>,
    pub task_kind: Option<TaskKind>,
    pub difficulty: Option<Difficulty>,
    pub effort: Option<Effort>,
    /// How much the work matters; `None` = normal.
    pub priority: Option<router::Priority>,
}

/// What the router chose, as shown to the lead and stored for learning.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RouteInfo {
    pub agent_type: String,
    pub model: String,
    pub family: String,
    pub effort: String,
    pub profile: String,
    pub task_kind: String,
    pub difficulty: String,
    pub reason: String,
    /// `true` when Phantom picked the agent (`auto`), `false` when the lead did.
    pub auto: bool,
}

#[derive(Debug, Clone)]
pub struct RoutePlan {
    pub agent_type: AgentType,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub info: Option<RouteInfo>,
}

/// Pure routing decision over already-loaded data.
pub fn plan_with(
    args: &RoutingArgs,
    pool: &RoutingPool,
    stats: &RouterStats,
    profile: Profile,
    rng: &mut dyn FnMut() -> f64,
) -> Result<RoutePlan, String> {
    let candidates = pool.candidates.as_slice();
    let hints = pool.hints.as_slice();
    let difficulty = args.difficulty.unwrap_or(Difficulty::Normal);
    if !args.auto {
        let agent_type = args
            .agent_type
            .ok_or_else(|| "missing agent_type".to_string())?;
        let effort = args
            .effort
            .or_else(|| args.task_kind.map(|k| router::effort_for(k, difficulty)));
        let info = args.task_kind.map(|kind| {
            let model = args.model.clone().unwrap_or_else(|| "default".to_string());
            RouteInfo {
                agent_type: agent_type.as_wire().to_string(),
                family: router::family_of(&model),
                model,
                effort: effort.map_or("default", |e| e.as_str()).to_string(),
                profile: profile.as_str().to_string(),
                task_kind: kind.as_str().to_string(),
                difficulty: difficulty.as_str().to_string(),
                reason: "agent chosen by the lead".to_string(),
                auto: false,
            }
        });
        return Ok(RoutePlan {
            agent_type,
            model: args.model.clone(),
            effort: effort.map(|e| e.as_str().to_string()),
            info,
        });
    }

    let kind = args.task_kind.unwrap_or(TaskKind::Implement);
    let effort = args.effort.unwrap_or_else(|| router::effort_for(kind, difficulty));
    // Trial: an easy task occasionally goes to an unmeasured model so new
    // models can earn their way into the candidates. Draws from `rng` only
    // when a trial is possible.
    if args.model.is_none()
        && matches!(difficulty, Difficulty::Trivial | Difficulty::Normal)
        && !pool.trials.is_empty()
        && rng() < TRIAL_PROBABILITY
    {
        let idx = ((rng() * pool.trials.len() as f64) as usize).min(pool.trials.len() - 1);
        let t = &pool.trials[idx];
        let info = RouteInfo {
            agent_type: t.agent_type.as_wire().to_string(),
            model: t.model.clone(),
            family: t.family.clone(),
            effort: effort.as_str().to_string(),
            profile: profile.as_str().to_string(),
            task_kind: kind.as_str().to_string(),
            difficulty: difficulty.as_str().to_string(),
            reason: format!("trial: unmeasured model {}/{}", t.agent_type.as_wire(), t.model),
            auto: true,
        };
        return Ok(RoutePlan {
            agent_type: t.agent_type,
            model: Some(t.model.clone()),
            effort: Some(effort.as_str().to_string()),
            info: Some(info),
        });
    }
    // An explicit model narrows `auto` to that model (on whichever agent has
    // it), trial models included so an unmeasured one can still be requested.
    let narrowed: Vec<CandidateModel> = match args.model.as_deref() {
        Some(wanted) => candidates
            .iter()
            .chain(pool.trials.iter())
            .filter(|c| {
                c.model == wanted
                    || c.model.rsplit('/').next() == Some(wanted)
                    || c.family == router::family_of(wanted)
            })
            .cloned()
            .collect(),
        None => candidates.to_vec(),
    };
    if args.model.is_some() && narrowed.is_empty() {
        return Err(format!(
            "model {:?} is not an available routing candidate; omit model or name an agent",
            args.model.as_deref().unwrap_or_default()
        ));
    }
    let pool = if args.model.is_some() { &narrowed } else { candidates };
    let input = RouteInput {
        kind,
        difficulty,
        effort: args.effort,
    };
    let decision = router::route(&input, pool, stats, hints, profile, rng)
        .ok_or_else(|| "router has no available agent/model to pick from".to_string())?;
    let info = RouteInfo {
        agent_type: decision.agent_type.as_wire().to_string(),
        model: decision.model.clone(),
        family: decision.family.clone(),
        effort: decision.effort.as_str().to_string(),
        profile: decision.profile.as_str().to_string(),
        task_kind: kind.as_str().to_string(),
        difficulty: difficulty.as_str().to_string(),
        reason: decision.reason.clone(),
        auto: true,
    };
    Ok(RoutePlan {
        agent_type: decision.agent_type,
        model: Some(decision.model),
        effort: Some(decision.effort.as_str().to_string()),
        info: Some(info),
    })
}

/// How a lead chat session (the Telegram / web chat Phantom opens) is routed:
/// it plans and delegates, so it gets the router's plan/normal pick.
pub const LEAD_CHAT_KIND: TaskKind = TaskKind::Plan;
pub const LEAD_CHAT_DIFFICULTY: Difficulty = Difficulty::Normal;
/// The lead mostly talks and delegates; the heavy work goes to routed
/// delegations with their own effort, so the lead itself runs at medium.
pub const LEAD_CHAT_EFFORT: Effort = Effort::Medium;

/// `pool` narrowed to `agent`: a chat session's agent is fixed by its
/// conversation, so only the model and effort are routed.
pub fn pool_for_agent(pool: RoutingPool, agent: AgentType) -> RoutingPool {
    RoutingPool {
        candidates: pool.candidates.into_iter().filter(|c| c.agent_type == agent).collect(),
        hints: pool.hints.into_iter().filter(|h| h.agent_type == agent).collect(),
        // A lead chat is never a trial run.
        trials: Vec::new(),
    }
}

/// Model + effort for a lead chat on `agent`, over already-loaded data.
/// `None` when the router has nothing for that agent (the agent's own default
/// applies then).
pub fn plan_lead_chat_with(
    agent: AgentType,
    pool: RoutingPool,
    stats: &RouterStats,
    profile: Profile,
) -> Option<RoutePlan> {
    let args = RoutingArgs {
        auto: true,
        task_kind: Some(LEAD_CHAT_KIND),
        difficulty: Some(LEAD_CHAT_DIFFICULTY),
        effort: Some(LEAD_CHAT_EFFORT),
        ..Default::default()
    };
    let pool = pool_for_agent(pool, agent);
    if pool.candidates.is_empty() {
        return None;
    }
    plan_with(&args, &pool, stats, profile, &mut || 1.0).ok()
}

/// Claude quota (5 h, 7 day) in percent at or above which a `calidad` profile
/// stops spending the paid models.
const QUOTA_HIGH_PCT: f64 = 90.0;

/// The profile to route with, given Claude's current quota and a note to show
/// the lead when the quota forced a downgrade.
///
/// `calidad` always prefers the strongest paid model, which is exactly what
/// fails when Claude's quota is spent; past [`QUOTA_HIGH_PCT`] in either window
/// the router falls back to `equilibrado` weights, which prefer the free
/// candidates. Returns the configured profile untouched when the quota is
/// unknown or already below the threshold.
pub fn effective_profile(
    configured: Profile,
    claude: Option<(f64, f64)>,
) -> (Profile, Option<String>) {
    let Some((five_hour, week)) = claude else {
        return (configured, None);
    };
    if configured != Profile::Calidad || (five_hour < QUOTA_HIGH_PCT && week < QUOTA_HIGH_PCT) {
        return (configured, None);
    }
    (
        Profile::Equilibrado,
        Some(format!(
            "Claude quota high ({five_hour:.0}% 5h / {week:.0}% week): routing with equilibrado weights"
        )),
    )
}

/// Drops Claude Code from the pool. Unless `exhausted` (its quota meter is
/// spent), Claude stays when it is the only candidate left, so a low-priority
/// task still gets a plan; with the meter spent a Claude pick can only fail, so
/// it goes even if that empties the pool — the caller then reports the
/// exhaustion instead of falling back to Claude.
pub fn without_claude(pool: &mut RoutingPool, exhausted: bool) {
    let other = |c: &router::CandidateModel| c.agent_type != AgentType::ClaudeCode;
    if exhausted || pool.candidates.iter().any(other) {
        pool.candidates.retain(other);
        pool.trials.retain(other);
    }
}

/// Points the weekly Claude quota may run ahead of the calendar before normal
/// work stops spending the paid models.
const PACE_MARGIN_PCT: f64 = 10.0;

/// Claude's 5-hour window above this makes normal work stop spending it.
const FIVE_HOUR_TIGHT_PCT: f64 = 80.0;

/// Effort ceiling for a Claude pick, so the router never burns the quota on
/// an absurd combination (Opus at xhigh/max). Opus is strong enough at high;
/// the lighter families may reach xhigh. When the quota is tight (`tight`:
/// the profile was paced down) every ceiling drops one level. Other agents
/// are free models and keep their effort.
pub fn claude_effort_cap(family: &str, tight: bool) -> Effort {
    let base = if family.to_ascii_lowercase().contains("opus") {
        Effort::High
    } else {
        Effort::Xhigh
    };
    if tight {
        match base {
            Effort::Xhigh => Effort::High,
            _ => Effort::Medium,
        }
    } else {
        base
    }
}

/// Applies [`claude_effort_cap`] to a routed plan (and its log info).
pub fn clamp_claude_effort(plan: &mut RoutePlan, tight: bool) {
    if plan.agent_type != AgentType::ClaudeCode {
        return;
    }
    let family = plan
        .info
        .as_ref()
        .map(|i| i.family.clone())
        .or_else(|| plan.model.clone())
        .unwrap_or_default();
    let cap = claude_effort_cap(&family, tight);
    let Some(current) = plan.effort.as_deref().and_then(Effort::parse) else {
        return;
    };
    if current <= cap {
        return;
    }
    plan.effort = Some(cap.as_str().to_string());
    if let Some(info) = plan.info.as_mut() {
        info.effort = cap.as_str().to_string();
        info.reason = format!(
            "{} — effort capped {}→{} for {}",
            info.reason,
            current.as_str(),
            cap.as_str(),
            family
        );
    }
}

/// Percent of Claude's 7-day window already elapsed at `now`, from its reset
/// instant. `None` when the reset is unknown or out of range.
pub fn week_elapsed_pct(resets_at: Option<&str>, now: chrono::DateTime<chrono::Utc>) -> Option<f64> {
    let reset = chrono::DateTime::parse_from_rfc3339(resets_at?).ok()?;
    let left = (reset.with_timezone(&chrono::Utc) - now).num_seconds() as f64;
    let week = 7.0 * 86_400.0;
    (0.0..=week).contains(&left).then(|| (1.0 - left / week) * 100.0)
}

/// [`effective_profile`] plus the task's priority and the weekly pace, so
/// `calidad` cannot burn the week on work that does not deserve it:
///
/// - `low` never spends: equilibrado weights.
/// - `normal` spends while the week's use is at most [`PACE_MARGIN_PCT`]
///   points ahead of the time elapsed in the window; past that, equilibrado
///   until the calendar catches up.
/// - `high` spends until the quota itself is nearly gone.
pub fn paced_profile(
    configured: Profile,
    priority: router::Priority,
    claude: Option<(f64, f64)>,
    week_elapsed: Option<f64>,
) -> (Profile, Option<String>) {
    let (profile, note) = effective_profile(configured, claude);
    if profile != Profile::Calidad {
        return (profile, note);
    }
    match priority {
        router::Priority::High => (profile, None),
        router::Priority::Low => (
            Profile::Equilibrado,
            Some("low priority: routing with equilibrado weights".to_string()),
        ),
        router::Priority::Normal => match (claude, week_elapsed) {
            (Some((five_hour, _)), _) if five_hour >= FIVE_HOUR_TIGHT_PCT => (
                Profile::Equilibrado,
                Some(format!(
                    "Claude 5h window at {five_hour:.0}%: routing with equilibrado weights \
                     (priority high overrides)"
                )),
            ),
            (Some((_, week)), Some(elapsed)) if week > elapsed + PACE_MARGIN_PCT => (
                Profile::Equilibrado,
                Some(format!(
                    "Claude week at {week:.0}% with {elapsed:.0}% of it gone: routing with \
                     equilibrado weights (priority high overrides)"
                )),
            ),
            _ => (profile, None),
        },
    }
}

/// `{"difficulty", "hint"}` telling the lead how to retry a failed/bad task.
pub fn escalate_value(info: &RouteInfo) -> Value {
    let next = Difficulty::parse(&info.difficulty).and_then(router::escalate);
    match next {
        Some(d) => json!({
            "difficulty": d.as_str(),
            "hint": format!(
                "re-delegate with agent_type \"auto\", task_kind \"{}\", difficulty \"{}\" (stronger model / more effort)",
                info.task_kind,
                d.as_str()
            ),
        }),
        None => json!({
            "difficulty": info.difficulty,
            "hint": "already at the top difficulty: split the task or handle it yourself",
        }),
    }
}

/// Everything `plan_with` may route to.
#[derive(Debug, Clone, Default)]
pub struct RoutingPool {
    pub candidates: Vec<CandidateModel>,
    pub hints: Vec<ScorecardHint>,
    /// Available models not yet eligible (free, unmeasured) nor blacklisted:
    /// occasionally tried on easy tasks so new models can earn their way in.
    pub trials: Vec<CandidateModel>,
}

/// Finished tasks and overall good rate of one (agent, family) in the stats,
/// summed over every task kind.
fn learned_record(stats: &RouterStats, agent: &str, family: &str) -> (u32, f64, f64) {
    let suffix = format!("|{agent}|{family}");
    stats
        .cells
        .iter()
        .filter(|(k, _)| k.ends_with(&suffix))
        .fold((0, 0.0, 0.0), |(n, good, bad), (_, c)| {
            (n.saturating_add(c.n), good + c.good, bad + c.bad)
        })
}

/// Candidates, trials + scorecard hints from scorecard entries. One entry per
/// (agent, family): Claude Code aliases (`opus`, `sonnet`, …) win over pinned
/// ids. A free model is a candidate once it has measured tool calls or enough
/// finished router tasks; a family that keeps failing is blacklisted.
pub fn candidates_from_scorecard(entries: &[ModelScorecardEntry], stats: &RouterStats) -> RoutingPool {
    // Measured tool calls per (agent, family), across every id spelling.
    let mut measured: HashMap<(String, String), u64> = HashMap::new();
    // (agent, family, category) -> (calls, errors)
    let mut cats: BTreeMap<(String, String, &'static str), (u64, f64)> = BTreeMap::new();
    for e in entries {
        let family = router::family_of(&e.model);
        *measured
            .entry((e.agent_type.clone(), family.clone()))
            .or_default() += e.tool_calls;
        let pairs: [(&'static str, u64, Option<f64>); 4] = [
            ("edit", e.category_calls.edit, e.category_error_pct.edit),
            ("explore", e.category_calls.read, e.category_error_pct.read),
            ("shell", e.category_calls.shell, e.category_error_pct.shell),
            ("research", e.category_calls.web, e.category_error_pct.web),
        ];
        for (cat, calls, pct) in pairs {
            if let (true, Some(pct)) = (calls > 0, pct) {
                let slot = cats
                    .entry((e.agent_type.clone(), family.clone(), cat))
                    .or_default();
                slot.0 += calls;
                slot.1 += pct / 100.0 * calls as f64;
            }
        }
    }

    let mut chosen: BTreeMap<(String, String), &ModelScorecardEntry> = BTreeMap::new();
    let mut trial_chosen: BTreeMap<(String, String), &ModelScorecardEntry> = BTreeMap::new();
    for e in entries {
        if e.available != Some(true) || e.limited {
            continue;
        }
        let Some(agent) = AgentType::from_wire(&e.agent_type) else {
            continue;
        };
        // Hermes is a chat gateway, not a coding sub-agent; Grok applies its
        // model/effort through its own option ids, so `@model`/`@effort`
        // would be silently ignored and the route recorded wrong.
        if matches!(agent, AgentType::Hermes | AgentType::Grok) {
            continue;
        }
        let family = router::family_of(&e.model);
        let key = (e.agent_type.clone(), family.clone());
        let (n, good, bad) = learned_record(stats, &e.agent_type, &family);
        if n >= LEARNED_MIN_TASKS && good / (good + bad).max(f64::EPSILON) < BLACKLIST_BELOW_RATE {
            continue;
        }
        let eligible = router::trusted_unmeasured(&e.model)
            || measured.get(&key).copied().unwrap_or(0) >= FREE_MIN_TOOL_CALLS
            || n >= LEARNED_MIN_TASKS;
        let target = if eligible { &mut chosen } else { &mut trial_chosen };
        let better = |cur: &ModelScorecardEntry| {
            // Prefer the bare family alias (`opus`), then the newest version
            // (`claude-opus-5-5` over `claude-opus-5` over `claude-opus-4-8`).
            let alias = |m: &str| m == family;
            (alias(&e.model), version_key(&e.model))
                > (alias(&cur.model), version_key(&cur.model))
        };
        match target.get(&key) {
            Some(cur) if !better(cur) => {}
            _ => {
                target.insert(key, e);
            }
        }
    }
    let to_models = |map: BTreeMap<(String, String), &ModelScorecardEntry>| -> Vec<CandidateModel> {
        map.into_iter()
            .filter_map(|((agent, family), e)| {
                Some(CandidateModel {
                    agent_type: AgentType::from_wire(&agent)?,
                    model: e.model.clone(),
                    free: router::is_free(&e.model),
                    family,
                })
            })
            .collect()
    };
    let candidates = to_models(chosen);
    let trials = to_models(trial_chosen);
    let hints = cats
        .into_iter()
        .filter_map(|((agent, family, cat), (calls, errors))| {
            Some(ScorecardHint {
                agent_type: AgentType::from_wire(&agent)?,
                family,
                category: cat.to_string(),
                error_pct: if calls == 0 { 0.0 } else { errors / calls as f64 * 100.0 },
                sample: calls,
            })
        })
        .collect();
    RoutingPool {
        candidates,
        hints,
        trials,
    }
}

/// Error codes that come from the child model's own turn. Infrastructure
/// failures (spawn, auth, depth, canceled) say nothing about the model.
const MODEL_FAILURE_CODES: &[&str] = &[
    "subagent_error",
    "child_refusal",
    "child_max_tokens",
    "child_max_turn_requests",
    "child_empty",
    "child_unknown",
    // The agent refused the routed model (deprecated/unavailable): steer away.
    "child_rejected",
];

/// Whether a `Failed` report's code should count against the routed model.
pub fn is_model_failure(error_code: Option<&str>) -> bool {
    error_code.is_some_and(|c| MODEL_FAILURE_CODES.contains(&c))
}

/// Numeric version parts of a model id, dates dropped:
/// `claude-opus-5-5` → [5, 5], `claude-opus-4-5-20251101` → [4, 5].
fn version_key(model: &str) -> Vec<u32> {
    model
        .rsplit('/')
        .next()
        .unwrap_or(model)
        .split(['-', '.', ':'])
        .filter_map(|part| part.parse::<u32>().ok())
        .filter(|n| *n < 10_000)
        .collect()
}

/// What every route error for an exhausted pool starts with.
pub const EXHAUSTED_PREFIX: &str = "Todos los agentes están sin cuota";

/// The error to return when nothing can take the work because every agent is
/// out of quota, with the hour (Bogotá) the soonest one comes back; `None` when
/// quota is not the reason (no limited entry and Claude's meter is fine).
pub fn exhausted_message(
    entries: &[ModelScorecardEntry],
    claude_exhausted: bool,
    claude_resets_at: Option<chrono::DateTime<chrono::Utc>>,
) -> Option<String> {
    let limited: Vec<&ModelScorecardEntry> = entries.iter().filter(|e| e.limited).collect();
    if limited.is_empty() && !claude_exhausted {
        return None;
    }
    let reset = limited
        .iter()
        .filter_map(|e| e.limit_resets_at.as_deref())
        .filter_map(|raw| chrono::DateTime::parse_from_rfc3339(raw.trim()).ok())
        .map(|dt| dt.with_timezone(&chrono::Utc))
        .chain(claude_exhausted.then_some(claude_resets_at).flatten())
        .min();
    Some(match reset {
        Some(at) => format!(
            "{EXHAUSTED_PREFIX}; la primera cuota se restablece a las {} (hora de Bogotá)",
            crate::acp::model_limits::hhmm_bogota(at)
        ),
        None => format!("{EXHAUSTED_PREFIX}; no se conoce la hora en que se restablecen"),
    })
}

/// What `plan` does with a failed auto route. An exhausted pool is an error —
/// handing the work to `fallback_plan` would pick Claude (or OpenCode), the very
/// agents that just ran out, and chain a failing task per attempt (6 Dec). Any
/// other failure must never fail the delegation.
pub fn resolve_plan_failure(
    args: &RoutingArgs,
    profile: Profile,
    disabled: &[String],
    error: String,
) -> Result<RoutePlan, String> {
    if args.model.is_some() || error.starts_with(EXHAUSTED_PREFIX) {
        return Err(error);
    }
    Ok(fallback_plan(args, profile, disabled, &error))
}

/// The plan used when `auto` routing itself fails (no scorecard, no
/// candidates): Claude Code on its own default model, or OpenCode when Claude
/// Code is disabled. A delegation must never fail just because routing did.
pub fn fallback_plan(args: &RoutingArgs, profile: Profile, disabled: &[String], why: &str) -> RoutePlan {
    let claude = AgentType::ClaudeCode.as_wire().into_owned();
    let agent = if disabled.contains(&claude) { AgentType::OpenCode } else { AgentType::ClaudeCode };
    let kind = args.task_kind.unwrap_or(TaskKind::Implement);
    let difficulty = args.difficulty.unwrap_or(Difficulty::Normal);
    let effort = args.effort.unwrap_or_else(|| router::effort_for(kind, difficulty));
    RoutePlan {
        agent_type: agent,
        model: None,
        effort: Some(effort.as_str().to_string()),
        info: Some(RouteInfo {
            agent_type: agent.as_wire().to_string(),
            model: "default".to_string(),
            family: "default".to_string(),
            effort: effort.as_str().to_string(),
            profile: profile.as_str().to_string(),
            task_kind: kind.as_str().to_string(),
            difficulty: difficulty.as_str().to_string(),
            reason: format!("fallback: router unavailable ({why})"),
            auto: true,
        }),
    }
}

/// Broker-facing routing service.
#[async_trait]
pub trait DelegationRouting: Send + Sync {
    async fn plan(&self, args: &RoutingArgs) -> Result<RoutePlan, String>;
    /// Remember which route a started task took, and which conversation
    /// delegated it (only that conversation may rate it).
    async fn remember(&self, task_id: &str, info: &RouteInfo, parent_conversation_id: i32);
    async fn route_of(&self, task_id: &str) -> Option<RouteInfo>;
    /// Record a learning signal. A task's terminal status counts once (also
    /// across restarts); it can be rated once, by its own parent conversation
    /// (`caller`; `None` for terminal statuses).
    async fn record(
        &self,
        task_id: &str,
        signal: Signal,
        caller: Option<i32>,
    ) -> Result<RouteInfo, String>;
}

/// No router (tests, or before the DB is wired): explicit agents only.
pub struct NoRouting;

#[async_trait]
impl DelegationRouting for NoRouting {
    async fn plan(&self, args: &RoutingArgs) -> Result<RoutePlan, String> {
        if args.auto {
            return Err("agent_type \"auto\" is not available here".to_string());
        }
        plan_with(args, &RoutingPool::default(), &RouterStats::default(), Profile::Calidad, &mut || 1.0)
    }
    async fn remember(&self, _task_id: &str, _info: &RouteInfo, _parent: i32) {}
    async fn route_of(&self, _task_id: &str) -> Option<RouteInfo> {
        None
    }
    async fn record(&self, _: &str, _: Signal, _: Option<i32>) -> Result<RouteInfo, String> {
        Err("no router".to_string())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LogEntry {
    at: String,
    task_id: String,
    route: RouteInfo,
    #[serde(default)]
    parent_conversation_id: Option<i32>,
    #[serde(default)]
    outcomes: Vec<String>,
}

fn signal_label(signal: Signal) -> &'static str {
    match signal {
        Signal::Completed => "completed",
        Signal::Failed => "failed",
        Signal::RatedGood => "rated_good",
        Signal::RatedBad => "rated_bad",
    }
}

/// Apply `signal` to a task's log entry; `Ok(true)` when it should also
/// update the stats, `Ok(false)` when it was already counted.
fn apply_to_entry(entry: &mut LogEntry, signal: Signal, caller: Option<i32>) -> Result<bool, String> {
    let has = |labels: &[&str]| entry.outcomes.iter().any(|o| labels.contains(&o.as_str()));
    match signal {
        Signal::Completed | Signal::Failed => {
            if has(&["completed", "failed"]) {
                return Ok(false);
            }
        }
        Signal::RatedGood | Signal::RatedBad => {
            if let (Some(caller), Some(owner)) = (caller, entry.parent_conversation_id) {
                if caller != owner {
                    return Err("this delegation belongs to another conversation".to_string());
                }
            }
            if has(&["rated_good", "rated_bad"]) {
                return Err("this delegation was already rated".to_string());
            }
        }
    }
    entry.outcomes.push(signal_label(signal).to_string());
    Ok(true)
}

/// Cap for the in-memory caches below (cleared wholesale when reached).
const CACHE_CAP: usize = 2000;
const SCORECARD_TTL: std::time::Duration = std::time::Duration::from_secs(60);

/// SQLite-backed router: live scorecard in, learned stats out.
pub struct DbRouting {
    conn: DatabaseConnection,
    /// Serializes every read-modify-write of the router's app_metadata rows.
    io: Mutex<()>,
    cache: Mutex<DbRoutingCache>,
}

#[derive(Default)]
struct DbRoutingCache {
    routes: HashMap<String, RouteInfo>,
    /// Task ids known NOT to be routed (spares a log scan on every poll).
    unrouted: std::collections::HashSet<String>,
    scorecard: Option<(std::time::Instant, Vec<ModelScorecardEntry>)>,
}

impl DbRouting {
    pub fn new(conn: DatabaseConnection) -> Self {
        Self {
            conn,
            io: Mutex::new(()),
            cache: Mutex::new(DbRoutingCache::default()),
        }
    }

    async fn load<T: for<'de> Deserialize<'de> + Default>(&self, key: &str) -> T {
        match app_metadata_service::get_value(&self.conn, key).await {
            Ok(Some(raw)) => serde_json::from_str(&raw).unwrap_or_default(),
            _ => T::default(),
        }
    }

    async fn save<T: Serialize>(&self, key: &str, value: &T) {
        if let Ok(raw) = serde_json::to_string(value) {
            if let Err(e) = app_metadata_service::upsert_value(&self.conn, key, &raw).await {
                tracing::warn!(target: "codeg_lib::acp::delegation::routing", "[Router] failed to save {key}: {e}");
            }
        }
    }

    async fn profile(&self) -> Profile {
        match app_metadata_service::get_value(&self.conn, PROFILE_KEY).await {
            Ok(Some(raw)) => Profile::parse(raw.trim().trim_matches('"')).unwrap_or_default(),
            _ => Profile::default(),
        }
    }

    async fn scorecard(&self) -> Result<Vec<ModelScorecardEntry>, String> {
        if let Some((at, entries)) = &self.cache.lock().await.scorecard {
            if at.elapsed() < SCORECARD_TTL {
                return Ok(entries.clone());
            }
        }
        let card = crate::commands::model_scorecard::model_scorecard_core(&self.conn)
            .await
            .map_err(|e| format!("scorecard unavailable: {e:?}"))?;
        self.cache.lock().await.scorecard = Some((std::time::Instant::now(), card.models.clone()));
        Ok(card.models)
    }

    async fn disabled_agents(&self) -> Vec<String> {
        match crate::db::service::agent_setting_service::list(&self.conn).await {
            Ok(rows) => rows
                .into_iter()
                .filter(|row| !row.enabled)
                .filter_map(|row| serde_json::from_str::<AgentType>(&row.agent_type).ok())
                .map(|a| a.as_wire().into_owned())
                .collect(),
            Err(e) => {
                tracing::warn!(target: "codeg_lib::acp::delegation::routing", "[Router] reading agent settings failed: {e}");
                Vec::new()
            }
        }
    }

    async fn cache_route(&self, task_id: &str, info: &RouteInfo) {
        let mut cache = self.cache.lock().await;
        if cache.routes.len() >= CACHE_CAP {
            cache.routes.clear();
        }
        cache.unrouted.remove(task_id);
        cache.routes.insert(task_id.to_string(), info.clone());
    }
}

#[async_trait]
impl DelegationRouting for DbRouting {
    async fn plan(&self, args: &RoutingArgs) -> Result<RoutePlan, String> {
        let profile = self.profile().await;
        if !args.auto {
            return plan_with(args, &RoutingPool::default(), &RouterStats::default(), profile, &mut || 1.0);
        }
        let disabled = self.disabled_agents().await;
        match self.plan_auto(args, profile, &disabled).await {
            Ok(plan) => Ok(plan),
            // An explicit model the router cannot place is the lead's mistake:
            // say so. Anything else must never fail the delegation.
            Err(e) => {
                tracing::warn!(target: "codeg_lib::acp::delegation::routing", "[Router] auto routing failed ({e})");
                resolve_plan_failure(args, profile, &disabled, e)
            }
        }
    }

    async fn remember(&self, task_id: &str, info: &RouteInfo, parent_conversation_id: i32) {
        self.remember_impl(task_id, info, parent_conversation_id).await
    }

    async fn route_of(&self, task_id: &str) -> Option<RouteInfo> {
        self.route_of_impl(task_id).await
    }

    async fn record(
        &self,
        task_id: &str,
        signal: Signal,
        caller: Option<i32>,
    ) -> Result<RouteInfo, String> {
        self.record_impl(task_id, signal, caller).await
    }
}

impl DbRouting {
    /// Model + effort for a new lead chat session on `agent` (see
    /// [`plan_lead_chat_with`]); quota-aware like `auto` delegations.
    pub async fn plan_lead_chat(&self, agent: AgentType) -> Option<RoutePlan> {
        let entries = match self.scorecard().await {
            Ok(entries) => entries,
            Err(e) => {
                tracing::warn!(target: "codeg_lib::acp::delegation::routing", "[Router] lead chat not routed: {e}");
                return None;
            }
        };
        let stats: RouterStats = self.load(STATS_KEY).await;
        let pool = candidates_from_scorecard(&entries, &stats);
        let claude = crate::commands::usage_meter::claude_usage_effective().await;
        let claude = claude.map(|u| (u.five_hour.percent, u.seven_day.percent));
        let (profile, _) = effective_profile(self.profile().await, claude);
        plan_lead_chat_with(agent, pool, &stats, profile)
    }

    async fn plan_auto(
        &self,
        args: &RoutingArgs,
        profile: Profile,
        disabled: &[String],
    ) -> Result<RoutePlan, String> {
        let entries: Vec<ModelScorecardEntry> = self
            .scorecard()
            .await?
            .into_iter()
            .filter(|e| !disabled.contains(&e.agent_type))
            .collect();
        let stats: RouterStats = self.load(STATS_KEY).await;
        let mut pool = candidates_from_scorecard(&entries, &stats);
        // Spend the paid models only while Claude's quota holds up.
        let claude = crate::commands::usage_meter::claude_usage_effective().await;
        // Quota used up: a Claude pick would only fail, so the best model
        // outside Claude takes the work — and when there is none, the route
        // fails with the reset hour instead of falling back to Claude.
        let claude_exhausted = claude
            .as_ref()
            .is_some_and(crate::commands::usage_meter::quota_exhausted);
        let claude_resets_at = claude
            .as_ref()
            .and_then(crate::commands::usage_meter::exhausted_reset);
        if claude_exhausted {
            without_claude(&mut pool, true);
        }
        let elapsed = claude
            .as_ref()
            .and_then(|u| week_elapsed_pct(u.seven_day.resets_at.as_deref(), chrono::Utc::now()));
        let claude = claude.map(|u| (u.five_hour.percent, u.seven_day.percent));
        let priority = args.priority.unwrap_or_default();
        // Low priority never spends the paid quota (unless nothing else can
        // take the work): equilibrado weights alone still let Claude win.
        if matches!(priority, router::Priority::Low) {
            without_claude(&mut pool, false);
        }
        let (profile, note) = paced_profile(profile, priority, claude, elapsed);
        let tight = note.is_some();
        let mut rng = || rand::random::<f64>();
        let mut plan = plan_with(args, &pool, &stats, profile, &mut rng).map_err(|e| {
            exhausted_message(&entries, claude_exhausted, claude_resets_at).unwrap_or(e)
        })?;
        clamp_claude_effort(&mut plan, tight);
        if let (Some(note), Some(info)) = (note, plan.info.as_mut()) {
            info.reason = format!("{} — {}", info.reason, note);
        }
        Ok(plan)
    }

    async fn remember_impl(&self, task_id: &str, info: &RouteInfo, parent_conversation_id: i32) {
        self.cache_route(task_id, info).await;
        let _io = self.io.lock().await;
        let mut log: Vec<LogEntry> = self.load(LOG_KEY).await;
        log.push(LogEntry {
            at: Utc::now().to_rfc3339(),
            task_id: task_id.to_string(),
            route: info.clone(),
            parent_conversation_id: Some(parent_conversation_id),
            outcomes: Vec::new(),
        });
        if log.len() > LOG_CAP {
            let drop = log.len() - LOG_CAP;
            log.drain(..drop);
        }
        self.save(LOG_KEY, &log).await;
    }

    async fn route_of_impl(&self, task_id: &str) -> Option<RouteInfo> {
        {
            let cache = self.cache.lock().await;
            if let Some(info) = cache.routes.get(task_id) {
                return Some(info.clone());
            }
            if cache.unrouted.contains(task_id) {
                return None;
            }
        }
        let log: Vec<LogEntry> = self.load(LOG_KEY).await;
        let found = log
            .into_iter()
            .rev()
            .find(|e| e.task_id == task_id)
            .map(|e| e.route);
        match &found {
            Some(info) => self.cache_route(task_id, info).await,
            None => {
                let mut cache = self.cache.lock().await;
                if cache.unrouted.len() >= CACHE_CAP {
                    cache.unrouted.clear();
                }
                cache.unrouted.insert(task_id.to_string());
            }
        }
        found
    }

    async fn record_impl(
        &self,
        task_id: &str,
        signal: Signal,
        caller: Option<i32>,
    ) -> Result<RouteInfo, String> {
        // Cheap exit for the common case: a status poll of an unrouted task.
        if self.route_of(task_id).await.is_none() {
            return Err(
                "unknown task_id: only delegations started with task_kind or agent_type \"auto\" can be rated"
                    .to_string(),
            );
        }
        let _io = self.io.lock().await;
        let mut log: Vec<LogEntry> = self.load(LOG_KEY).await;
        let Some(entry) = log.iter_mut().rev().find(|e| e.task_id == task_id) else {
            // Evicted from the capped log: still known in memory, but its
            // outcome can no longer be tracked exactly once.
            return Err("this delegation is too old to learn from".to_string());
        };
        let count = apply_to_entry(entry, signal, caller)?;
        let info = entry.route.clone();
        self.save(LOG_KEY, &log).await;
        if !count || info.family == "default" {
            return Ok(info); // already counted, or no model to learn about
        }
        if let (Some(kind), Some(agent)) = (
            TaskKind::parse(&info.task_kind),
            AgentType::from_wire(&info.agent_type),
        ) {
            let mut stats: RouterStats = self.load(STATS_KEY).await;
            stats.record(kind, agent, &info.family, signal);
            self.save(STATS_KEY, &stats).await;
        }
        Ok(info)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::model_scorecard::{CategoryCounts, CategoryErrorPct};

    fn entry(agent: &str, model: &str, available: bool, tool_calls: u64) -> ModelScorecardEntry {
        ModelScorecardEntry {
            agent_type: agent.to_string(),
            model: model.to_string(),
            label: None,
            available: Some(available),
            conversations: 0,
            turns: 0,
            avg_turn_ms: None,
            p50_turn_ms: None,
            output_tokens_per_s: None,
            output_tokens_per_turn: None,
            cache_hit_pct: None,
            tool_calls,
            tool_error_pct: None,
            category_calls: CategoryCounts::default(),
            category_error_pct: CategoryErrorPct::default(),
            last_used_at: None,
            spec: None,
            strengths: Vec::new(),
            low_sample: false,
            limited: false,
            limit_resets_at: None,
        }
    }

    fn args(auto: bool) -> RoutingArgs {
        RoutingArgs {
            auto,
            ..Default::default()
        }
    }

    #[test]
    fn explicit_agent_keeps_choice_and_derives_effort() {
        let mut a = args(false);
        a.agent_type = Some(AgentType::OpenCode);
        a.task_kind = Some(TaskKind::Explore);
        a.difficulty = Some(Difficulty::Trivial);
        let plan = plan_with(&a, &RoutingPool::default(), &RouterStats::default(), Profile::Calidad, &mut || 1.0)
            .unwrap();
        assert_eq!(plan.agent_type, AgentType::OpenCode);
        assert_eq!(plan.model, None);
        assert_eq!(plan.effort.as_deref(), Some("low"));
        let info = plan.info.unwrap();
        assert!(!info.auto);
        assert_eq!(info.family, "default");
    }

    #[test]
    fn explicit_agent_without_hints_changes_nothing() {
        let mut a = args(false);
        a.agent_type = Some(AgentType::ClaudeCode);
        a.model = Some("opus".into());
        let plan = plan_with(&a, &RoutingPool::default(), &RouterStats::default(), Profile::Calidad, &mut || 1.0)
            .unwrap();
        assert_eq!(plan.model.as_deref(), Some("opus"));
        assert_eq!(plan.effort, None);
        assert!(plan.info.is_none());
    }

    #[test]
    fn lead_chat_stays_on_its_agent_and_plans_with_opus_medium() {
        let entries = vec![
            entry("claude_code", "opus", true, 0),
            entry("claude_code", "sonnet", true, 0),
            entry("open_code", "opencode/space-bunny-free", true, 0),
            entry("open_code", "space-bunny-free", false, 619),
        ];
        let stats = RouterStats::default();
        let pool = candidates_from_scorecard(&entries, &stats);
        let plan = plan_lead_chat_with(AgentType::ClaudeCode, pool.clone(), &stats, Profile::Calidad).unwrap();
        assert_eq!(plan.agent_type, AgentType::ClaudeCode);
        assert_eq!(plan.model.as_deref(), Some("opus"));
        assert_eq!(plan.effort.as_deref(), Some("medium"));
        // Equilibrado may prefer a free model, but never off the chat's agent.
        let plan = plan_lead_chat_with(AgentType::ClaudeCode, pool, &stats, Profile::Equilibrado).unwrap();
        assert_eq!(plan.agent_type, AgentType::ClaudeCode);
    }

    #[test]
    fn lead_chat_on_an_agent_without_candidates_is_not_routed() {
        let entries = vec![entry("claude_code", "opus", true, 0)];
        let stats = RouterStats::default();
        let pool = candidates_from_scorecard(&entries, &stats);
        assert!(plan_lead_chat_with(AgentType::Gemini, pool, &stats, Profile::Calidad).is_none());
    }

    #[test]
    fn auto_routes_plan_hard_to_opus_with_xhigh() {
        let entries = vec![
            entry("claude_code", "opus", true, 0),
            entry("claude_code", "sonnet", true, 0),
            entry("claude_code", "claude-sonnet-5", true, 3000),
            entry("open_code", "opencode/space-bunny-free", true, 0),
            entry("open_code", "space-bunny-free", false, 619),
            entry("open_code", "opencode/exo-free", true, 0),
        ];
        let candidates = candidates_from_scorecard(&entries, &RouterStats::default()).candidates;
        let ids: Vec<String> = candidates
            .iter()
            .map(|c| format!("{}/{}", c.agent_type.as_wire(), c.model))
            .collect();
        // Alias wins for sonnet; unmeasured exo-free is dropped; measured free kept.
        assert!(ids.contains(&"claude_code/sonnet".to_string()), "{ids:?}");
        assert!(!ids.iter().any(|i| i.contains("claude-sonnet-5")), "{ids:?}");
        assert!(!ids.iter().any(|i| i.contains("exo-free")), "{ids:?}");
        assert!(ids.contains(&"open_code/opencode/space-bunny-free".to_string()), "{ids:?}");

        let mut a = args(true);
        a.task_kind = Some(TaskKind::Plan);
        a.difficulty = Some(Difficulty::Hard);
        let plan = plan_with(&a, &RoutingPool { candidates: candidates.clone(), ..Default::default() }, &RouterStats::default(), Profile::Calidad, &mut || 1.0)
            .unwrap();
        assert_eq!(plan.agent_type, AgentType::ClaudeCode);
        assert_eq!(plan.model.as_deref(), Some("opus"));
        assert_eq!(plan.effort.as_deref(), Some("xhigh"));
        assert!(plan.info.unwrap().auto);
    }

    #[test]
    fn limited_and_hermes_models_are_not_candidates() {
        let mut limited = entry("claude_code", "opus", true, 0);
        limited.limited = true;
        let entries = vec![limited, entry("hermes", "gpt-4o", true, 500)];
        let candidates = candidates_from_scorecard(&entries, &RouterStats::default()).candidates;
        assert!(candidates.is_empty());
    }

    #[test]
    fn unmeasured_local_and_mid_models_are_trials_but_frontier_is_a_candidate() {
        let entries = vec![
            entry("open_code", "ollama/gemma:2b", true, 0),
            entry("open_code", "mi-mistral/mistral-small-latest", true, 0),
            entry("codex", "gpt-5.5", true, 0),
            entry("claude_code", "claude-sonnet-5-5", true, 0),
        ];
        let pool = candidates_from_scorecard(&entries, &RouterStats::default());
        let names = |v: &[CandidateModel]| v.iter().map(|c| c.model.clone()).collect::<Vec<_>>();
        let cands = names(&pool.candidates);
        let trials = names(&pool.trials);
        assert!(cands.contains(&"gpt-5.5".to_string()));
        assert!(cands.contains(&"claude-sonnet-5-5".to_string()));
        assert!(trials.contains(&"ollama/gemma:2b".to_string()));
        assert!(trials.contains(&"mi-mistral/mistral-small-latest".to_string()));
    }

    #[test]
    fn a_measured_mid_model_becomes_a_candidate() {
        let entries = vec![entry("open_code", "mi-groq/qwen/qwen3.8-27b", true, 40)];
        let pool = candidates_from_scorecard(&entries, &RouterStats::default());
        assert_eq!(pool.candidates.len(), 1);
        assert!(pool.trials.is_empty());
    }

    #[test]
    fn auto_with_no_candidates_is_an_error() {
        let mut a = args(true);
        a.task_kind = Some(TaskKind::Shell);
        assert!(plan_with(&a, &RoutingPool::default(), &RouterStats::default(), Profile::Calidad, &mut || 1.0).is_err());
    }

    #[test]
    fn escalate_value_points_one_level_up() {
        let info = RouteInfo {
            agent_type: "claude_code".into(),
            model: "sonnet".into(),
            family: "sonnet".into(),
            effort: "medium".into(),
            profile: "calidad".into(),
            task_kind: "implement".into(),
            difficulty: "normal".into(),
            reason: String::new(),
            auto: true,
        };
        assert_eq!(escalate_value(&info)["difficulty"], "hard");
        let top = RouteInfo {
            difficulty: "long".into(),
            ..info
        };
        assert_eq!(escalate_value(&top)["difficulty"], "long");
    }

    fn log_entry(parent: Option<i32>) -> LogEntry {
        LogEntry {
            at: String::new(),
            task_id: "t".into(),
            route: RouteInfo {
                agent_type: "claude_code".into(),
                model: "sonnet".into(),
                family: "sonnet".into(),
                effort: "medium".into(),
                profile: "calidad".into(),
                task_kind: "implement".into(),
                difficulty: "normal".into(),
                reason: String::new(),
                auto: true,
            },
            parent_conversation_id: parent,
            outcomes: Vec::new(),
        }
    }

    #[test]
    fn terminal_counts_once_even_after_restart() {
        let mut e = log_entry(Some(7));
        assert_eq!(apply_to_entry(&mut e, Signal::Completed, None), Ok(true));
        // A second poll (or the same poll after a restart, from the persisted log).
        assert_eq!(apply_to_entry(&mut e, Signal::Completed, None), Ok(false));
        assert_eq!(apply_to_entry(&mut e, Signal::Failed, None), Ok(false));
        assert_eq!(e.outcomes, vec!["completed"]);
    }

    #[test]
    fn rating_once_and_only_by_the_owner() {
        let mut e = log_entry(Some(7));
        assert!(apply_to_entry(&mut e, Signal::RatedBad, Some(8)).is_err());
        assert_eq!(apply_to_entry(&mut e, Signal::RatedGood, Some(7)), Ok(true));
        assert!(apply_to_entry(&mut e, Signal::RatedBad, Some(7)).is_err());
        assert_eq!(e.outcomes, vec!["rated_good"]);
    }

    #[test]
    fn only_model_turn_failures_count() {
        assert!(is_model_failure(Some("child_empty")));
        assert!(is_model_failure(Some("child_rejected")));
        assert!(!is_model_failure(Some("spawn_failed")));
        assert!(!is_model_failure(Some("child_auth_required")));
        assert!(!is_model_failure(None));
    }

    #[test]
    fn auto_with_unknown_model_is_an_error_not_a_silent_fallback() {
        let candidates = vec![CandidateModel {
            agent_type: AgentType::ClaudeCode,
            model: "sonnet".into(),
            family: "sonnet".into(),
            free: false,
        }];
        let mut a = args(true);
        a.model = Some("no-such-model".into());
        assert!(plan_with(&a, &RoutingPool { candidates: candidates.clone(), ..Default::default() }, &RouterStats::default(), Profile::Calidad, &mut || 1.0).is_err());
        a.model = Some("claude-sonnet-5".into()); // same family
        assert!(plan_with(&a, &RoutingPool { candidates: candidates.clone(), ..Default::default() }, &RouterStats::default(), Profile::Calidad, &mut || 1.0).is_ok());
    }

    #[test]
    fn grok_is_not_a_candidate() {
        let entries = vec![entry("grok", "grok-4", true, 0)];
        assert!(candidates_from_scorecard(&entries, &RouterStats::default()).candidates.is_empty());
    }

    #[test]
    fn newest_version_wins_when_there_is_no_alias() {
        let entries = vec![
            entry("claude_code", "claude-opus-5", true, 593),
            entry("claude_code", "claude-opus-5-5", true, 67),
            entry("claude_code", "claude-opus-4-8", true, 0),
            entry("claude_code", "claude-opus-4-5-20251101", true, 0),
        ];
        let candidates = candidates_from_scorecard(&entries, &RouterStats::default()).candidates;
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].model, "claude-opus-5-5");
        assert_eq!(version_key("claude-opus-4-5-20251101"), vec![4, 5]);
    }

    fn free_entries() -> Vec<ModelScorecardEntry> {
        vec![
            entry("claude_code", "sonnet", true, 0),
            entry("open_code", "opencode/mimo-v2.6-flash-free", true, 0),
            entry("open_code", "opencode/exo-free", true, 0),
        ]
    }

    fn finished(stats: &mut RouterStats, kind: TaskKind, family: &str, good: bool) {
        let terminal = if good { Signal::Completed } else { Signal::Failed };
        let rating = if good { Signal::RatedGood } else { Signal::RatedBad };
        stats.record(kind, AgentType::OpenCode, family, terminal);
        stats.record(kind, AgentType::OpenCode, family, rating);
    }

    #[test]
    fn free_model_becomes_eligible_after_three_learned_tasks() {
        let mimo = "free:mimo-v2.6-flash-free";
        let mut stats = RouterStats::default();
        finished(&mut stats, TaskKind::Explore, mimo, true);
        finished(&mut stats, TaskKind::Shell, mimo, true);
        let pool = candidates_from_scorecard(&free_entries(), &stats);
        assert!(!pool.candidates.iter().any(|c| c.family == mimo));
        assert!(pool.trials.iter().any(|c| c.family == mimo));
        finished(&mut stats, TaskKind::Docs, mimo, true);
        let pool = candidates_from_scorecard(&free_entries(), &stats);
        assert!(pool.candidates.iter().any(|c| c.family == mimo));
        assert!(!pool.trials.iter().any(|c| c.family == mimo));
    }

    #[test]
    fn a_family_that_keeps_failing_is_blacklisted() {
        let exo = "free:exo-free";
        let mut stats = RouterStats::default();
        for kind in [TaskKind::Explore, TaskKind::Shell, TaskKind::Docs] {
            finished(&mut stats, kind, exo, false);
        }
        let pool = candidates_from_scorecard(&free_entries(), &stats);
        assert!(!pool.candidates.iter().any(|c| c.family == exo));
        assert!(!pool.trials.iter().any(|c| c.family == exo));
    }

    #[test]
    fn trials_only_on_easy_tasks_and_only_when_the_draw_says_so() {
        let pool = candidates_from_scorecard(&free_entries(), &RouterStats::default());
        assert_eq!(pool.trials.len(), 2); // mimo + exo, both unmeasured
        let mut a = args(true);
        a.task_kind = Some(TaskKind::Shell);
        a.difficulty = Some(Difficulty::Normal);
        // Draw 0.01 < 0.05 → trial; second draw 0.99 → last trial.
        let mut draws = vec![0.01, 0.99].into_iter();
        let plan = plan_with(&a, &pool, &RouterStats::default(), Profile::Calidad, &mut || draws.next().unwrap()).unwrap();
        let info = plan.info.unwrap();
        assert!(info.reason.starts_with("trial: unmeasured model open_code/"), "{}", info.reason);
        assert_eq!(plan.effort.as_deref(), Some("medium"));
        // Draw 0.5 → no trial; the normal route runs.
        let plan = plan_with(&a, &pool, &RouterStats::default(), Profile::Calidad, &mut || 0.5).unwrap();
        assert!(!plan.info.unwrap().reason.starts_with("trial"));
        // Hard never trials, whatever the draw.
        a.difficulty = Some(Difficulty::Hard);
        let plan = plan_with(&a, &pool, &RouterStats::default(), Profile::Calidad, &mut || 0.01).unwrap();
        assert!(!plan.info.unwrap().reason.starts_with("trial"));
    }

    #[test]
    fn an_unmeasured_model_can_still_be_requested_explicitly() {
        let pool = candidates_from_scorecard(&free_entries(), &RouterStats::default());
        let mut a = args(true);
        a.task_kind = Some(TaskKind::Explore);
        a.model = Some("opencode/mimo-v2.6-flash-free".into());
        let plan = plan_with(&a, &pool, &RouterStats::default(), Profile::Calidad, &mut || 0.5).unwrap();
        assert_eq!(plan.model.as_deref(), Some("opencode/mimo-v2.6-flash-free"));
    }

    #[test]
    fn priority_and_weekly_pace_decide_who_spends_the_quota() {
        use router::Priority::{High, Low, Normal};
        let on = |p, week, elapsed| paced_profile(Profile::Calidad, p, Some((10.0, week)), Some(elapsed)).0;
        // On pace: normal and high spend, low never does.
        assert_eq!(on(Normal, 40.0, 35.0), Profile::Calidad);
        assert_eq!(on(High, 40.0, 35.0), Profile::Calidad);
        assert_eq!(on(Low, 5.0, 90.0), Profile::Equilibrado);
        // Ahead of the calendar: normal backs off, high keeps going.
        assert_eq!(on(Normal, 60.0, 30.0), Profile::Equilibrado);
        assert_eq!(on(High, 60.0, 30.0), Profile::Calidad);
        // Nearly spent: nobody spends, with the quota note.
        let (p, note) = paced_profile(Profile::Calidad, High, Some((10.0, 95.0)), Some(99.0));
        assert_eq!(p, Profile::Equilibrado);
        assert!(note.unwrap().starts_with("Claude quota high"));
        // Unknown reset: no pacing. Equilibrado configured: untouched.
        assert_eq!(paced_profile(Profile::Calidad, Normal, Some((10.0, 80.0)), None).0, Profile::Calidad);
        assert_eq!(
            paced_profile(Profile::Equilibrado, High, Some((1.0, 1.0)), Some(50.0)),
            (Profile::Equilibrado, None)
        );
    }

    #[test]
    fn an_exhausted_quota_takes_claude_out_of_the_pool() {
        let stats = RouterStats::default();
        let mut pool = candidates_from_scorecard(
            &[
                entry("claude_code", "sonnet", true, 0),
                entry("open_code", "opencode/mimo-v2.6-flash-free", true, 30),
            ],
            &stats,
        );
        without_claude(&mut pool, false);
        assert!(pool.candidates.iter().all(|c| c.agent_type != AgentType::ClaudeCode));
        assert!(!pool.candidates.is_empty());
        // Nothing else to route to: Claude stays rather than leaving no plan.
        let mut solo = candidates_from_scorecard(&[entry("claude_code", "sonnet", true, 0)], &stats);
        let before = solo.candidates.len();
        without_claude(&mut solo, false);
        assert_eq!(solo.candidates.len(), before);
    }

    #[test]
    fn a_spent_claude_meter_removes_claude_even_when_it_is_the_only_candidate() {
        let stats = RouterStats::default();
        let mut solo = candidates_from_scorecard(&[entry("claude_code", "sonnet", true, 0)], &stats);
        without_claude(&mut solo, true);
        assert!(solo.candidates.is_empty(), "a Claude pick would only fail");
        assert!(solo.trials.is_empty());
        // Not spent: it stays rather than leaving no plan at all.
        let mut kept = candidates_from_scorecard(&[entry("claude_code", "sonnet", true, 0)], &stats);
        let before = kept.candidates.len();
        without_claude(&mut kept, false);
        assert_eq!(kept.candidates.len(), before);
    }

    #[test]
    fn exhausted_message_names_the_reset_hour_in_bogota() {
        let mut limited = entry("claude_code", "sonnet", true, 0);
        limited.limited = true;
        limited.limit_resets_at = Some("2026-12-07T00:30:00+00:00".to_string());
        let msg = exhausted_message(&[limited], false, None).expect("quota is the reason");
        assert!(msg.starts_with(EXHAUSTED_PREFIX), "{msg}");
        assert!(msg.contains("19:30"), "{msg}");
        // Claude's meter alone is reason enough, and the sooner reset wins.
        let sooner = chrono::DateTime::parse_from_rfc3339("2026-12-06T22:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let msg = exhausted_message(&[], true, Some(sooner)).expect("meter spent");
        assert!(msg.contains("17:00"), "{msg}");
    }

    #[test]
    fn exhausted_message_is_none_when_quota_is_not_the_reason() {
        assert!(exhausted_message(&[entry("open_code", "mimo", true, 0)], false, None).is_none());
        assert!(exhausted_message(&[], false, None).is_none());
    }

    #[test]
    fn an_exhausted_pool_is_an_error_not_a_fallback_to_claude() {
        let mut a = args(true);
        a.task_kind = Some(TaskKind::Explore);
        let msg = format!("{EXHAUSTED_PREFIX}; reanudo a las 17:00");
        let out = resolve_plan_failure(&a, Profile::Calidad, &[], msg.clone());
        assert_eq!(out.unwrap_err(), msg);
        // Any other routing failure still must not fail the delegation.
        let plan = resolve_plan_failure(&a, Profile::Calidad, &[], "scorecard unavailable".into())
            .expect("fallback");
        assert_eq!(plan.agent_type, AgentType::ClaudeCode);
    }

    #[test]
    fn week_elapsed_comes_from_the_reset_instant() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-11-15T12:00:00Z").unwrap().with_timezone(&chrono::Utc);
        let pct = week_elapsed_pct(Some("2026-11-19T00:00:00Z"), now).unwrap();
        assert!((pct - 50.0).abs() < 0.01, "{pct}");
        assert_eq!(week_elapsed_pct(None, now), None);
        assert_eq!(week_elapsed_pct(Some("2026-11-10T00:00:00Z"), now), None);
        assert_eq!(week_elapsed_pct(Some("nope"), now), None);
    }

    #[test]
    fn a_nearly_full_quota_keeps_calidad() {
        let (profile, note) = effective_profile(Profile::Calidad, Some((89.9, 89.9)));
        assert_eq!(profile, Profile::Calidad);
        assert!(note.is_none(), "{note:?}");
    }

    #[test]
    fn either_window_at_the_threshold_drops_to_equilibrado() {
        for (five, week) in [(90.0, 0.0), (0.0, 90.0), (99.5, 100.0)] {
            let (profile, note) = effective_profile(Profile::Calidad, Some((five, week)));
            assert_eq!(profile, Profile::Equilibrado, "{five}/{week}");
            let note = note.expect("note");
            assert!(
                note.starts_with(&format!(
                    "Claude quota high ({:.0}% 5h / {:.0}% week)",
                    five, week
                )),
                "{note}"
            );
            assert!(note.ends_with("equilibrado weights"), "{note}");
        }
    }

    #[test]
    fn an_unknown_or_already_low_profile_is_untouched() {
        assert_eq!(effective_profile(Profile::Calidad, None), (Profile::Calidad, None));
        // Equilibrado is already the conservative weights: no note, no change.
        assert_eq!(
            effective_profile(Profile::Equilibrado, Some((100.0, 100.0))),
            (Profile::Equilibrado, None)
        );
    }

    #[test]
    fn a_full_claude_quota_routes_to_the_free_candidate() {
        // Eligible through measured tool calls, so its quality stays at the
        // free prior: the profile alone decides between sonnet and the free
        // model, which is what the quota switch is meant to change.
        let entries = vec![
            entry("claude_code", "sonnet", true, 0),
            entry("open_code", "opencode/mimo-v2.6-flash-free", true, 30),
        ];
        let stats = RouterStats::default();
        let pool = candidates_from_scorecard(&entries, &stats);
        let mut a = args(true);
        a.task_kind = Some(TaskKind::Explore);

        // Quota healthy: calidad spends the paid model.
        let (p, note) = effective_profile(Profile::Calidad, Some((10.0, 10.0)));
        assert!(note.is_none());
        let plan = plan_with(&a, &pool, &stats, p, &mut || 0.5).unwrap();
        assert_eq!(plan.agent_type, AgentType::ClaudeCode, "{:?}", plan.info);

        // Quota spent: the same task now prefers the free candidate.
        let (p, note) = effective_profile(Profile::Calidad, Some((95.0, 95.0)));
        assert!(note.is_some());
        let plan = plan_with(&a, &pool, &stats, p, &mut || 0.5).unwrap();
        assert_eq!(plan.agent_type, AgentType::OpenCode, "{:?}", plan.info);
    }

    #[test]
    fn routing_failure_falls_back_instead_of_failing_the_delegation() {
        let mut a = args(true);
        a.task_kind = Some(TaskKind::Explore);
        a.difficulty = Some(Difficulty::Trivial);
        let plan = fallback_plan(&a, Profile::Calidad, &[], "scorecard unavailable");
        assert_eq!(plan.agent_type, AgentType::ClaudeCode);
        assert_eq!(plan.model, None);
        assert_eq!(plan.effort.as_deref(), Some("low"));
        let info = plan.info.unwrap();
        assert!(info.reason.starts_with("fallback:"), "{}", info.reason);
        assert_eq!(info.family, "default"); // never learned against a model
        // Claude Code disabled → OpenCode.
        let plan = fallback_plan(&a, Profile::Calidad, &["claude_code".to_string()], "x");
        assert_eq!(plan.agent_type, AgentType::OpenCode);
    }

    fn claude_plan(family: &str, effort: &str) -> RoutePlan {
        RoutePlan {
            agent_type: AgentType::ClaudeCode,
            model: Some(format!("claude-{family}")),
            effort: Some(effort.to_string()),
            info: Some(RouteInfo {
                agent_type: "claude_code".to_string(),
                model: format!("claude-{family}"),
                family: family.to_string(),
                effort: effort.to_string(),
                profile: "calidad".to_string(),
                task_kind: "plan".to_string(),
                difficulty: "hard".to_string(),
                reason: "test".to_string(),
                auto: true,
            }),
        }
    }

    #[test]
    fn opus_never_runs_above_high_and_drops_when_quota_is_tight() {
        assert_eq!(claude_effort_cap("opus", false), Effort::High);
        assert_eq!(claude_effort_cap("opus", true), Effort::Medium);
        assert_eq!(claude_effort_cap("sonnet", false), Effort::Xhigh);
        assert_eq!(claude_effort_cap("sonnet", true), Effort::High);

        let mut plan = claude_plan("opus", "xhigh");
        clamp_claude_effort(&mut plan, false);
        assert_eq!(plan.effort.as_deref(), Some("high"));
        let info = plan.info.unwrap();
        assert_eq!(info.effort, "high");
        assert!(info.reason.contains("effort capped xhigh→high"));

        let mut plan = claude_plan("sonnet", "medium");
        clamp_claude_effort(&mut plan, true);
        assert_eq!(plan.effort.as_deref(), Some("medium"), "below the cap stays");
    }

    #[test]
    fn free_agents_keep_their_effort() {
        let mut plan = claude_plan("mimo", "xhigh");
        plan.agent_type = AgentType::OpenCode;
        clamp_claude_effort(&mut plan, true);
        assert_eq!(plan.effort.as_deref(), Some("xhigh"));
    }

    #[test]
    fn normal_priority_paces_on_the_five_hour_window_too() {
        let (p, note) = paced_profile(
            Profile::Calidad,
            router::Priority::Normal,
            Some((85.0, 10.0)),
            Some(50.0),
        );
        assert_eq!(p, Profile::Equilibrado);
        assert!(note.unwrap().contains("5h"));
        let (p, note) = paced_profile(
            Profile::Calidad,
            router::Priority::Normal,
            Some((40.0, 10.0)),
            Some(50.0),
        );
        assert_eq!(p, Profile::Calidad);
        assert!(note.is_none());
    }
}
