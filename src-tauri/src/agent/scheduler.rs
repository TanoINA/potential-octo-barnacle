use super::events::{AgentHost, EventSink};
use super::runner::AgentRunner;
use super::storage::{atomic_write, config_dir, load_settings, save_session};
use super::types::{
    AgentRunRequest, Artifact, ChatMessage, ExecutionMode, Session, SessionData, ToolCallItem,
};
use chrono::{DateTime, Datelike, Local, NaiveDate, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ScheduledJob {
    pub id: String,
    pub name: String,
    pub schedule_kind: String, // "cron" | "once"
    #[serde(default)]
    pub cron_expr: Option<String>,
    #[serde(default)]
    pub run_at_ms: Option<i64>,
    pub prompt: String,
    pub workspace_cwd: String,
    #[serde(default)]
    pub provider_id: Option<String>,
    #[serde(default = "default_schedule_mode")]
    pub execution_mode: ExecutionMode,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub last_run_at: Option<i64>,
    #[serde(default)]
    pub next_run_at: Option<i64>,
    #[serde(default)]
    pub last_status: Option<String>,
    #[serde(default)]
    pub last_session_id: Option<String>,
}

fn default_true() -> bool {
    true
}

fn default_schedule_mode() -> ExecutionMode {
    ExecutionMode::Default
}

fn mode_privilege_rank(mode: ExecutionMode) -> u8 {
    match mode {
        ExecutionMode::RequestReview => 0,
        ExecutionMode::Default => 1,
        ExecutionMode::Auto => 2,
        ExecutionMode::Turbo => 3,
    }
}

fn clamp_schedule_mode(requested: ExecutionMode, caller: ExecutionMode) -> ExecutionMode {
    if mode_privilege_rank(requested) <= mode_privilege_rank(caller) {
        requested
    } else {
        caller
    }
}

fn schedules_path() -> PathBuf {
    config_dir().join("schedules.json")
}

fn parse_cron_field(field: &str, min: u32, max: u32) -> Result<Vec<bool>, String> {
    let mut allowed = vec![false; (max + 1) as usize];
    for part in field.split(',') {
        let part = part.trim();
        if part.is_empty() {
            return Err("Empty cron segment".into());
        }
        let (range_part, step) = if let Some((lhs, rhs)) = part.split_once('/') {
            let s: u32 = rhs.parse().map_err(|_| format!("Invalid cron step: {rhs}"))?;
            if s == 0 {
                return Err("Cron step must be >= 1".into());
            }
            (lhs, s)
        } else {
            (part, 1)
        };
        let (start, end) = if range_part == "*" {
            (min, max)
        } else if let Some((a, b)) = range_part.split_once('-') {
            let lo: u32 = a.parse().map_err(|_| format!("Invalid cron bound: {a}"))?;
            let hi: u32 = b.parse().map_err(|_| format!("Invalid cron bound: {b}"))?;
            if lo < min || hi > max || lo > hi {
                return Err(format!("Cron range {lo}-{hi} out of bounds [{min}..{max}]"));
            }
            (lo, hi)
        } else {
            let v: u32 = range_part
                .parse()
                .map_err(|_| format!("Invalid cron value: {range_part}"))?;
            if v < min || v > max {
                return Err(format!("Cron value {v} out of bounds [{min}..{max}]"));
            }
            if step == 1 {
                (v, v)
            } else {
                (v, max)
            }
        };
        let mut cur = start;
        while cur <= end {
            allowed[cur as usize] = true;
            cur = match cur.checked_add(step) {
                Some(n) => n,
                None => break,
            };
        }
    }
    if !allowed[min as usize..=max as usize].iter().any(|b| *b) {
        return Err(format!("Cron field matched no values: {field}"));
    }
    Ok(allowed)
}

fn normalize_cron_expr(expr: &str) -> &str {
    match expr.trim() {
        "@hourly" => "0 * * * *",
        "@daily" | "@midnight" => "0 0 * * *",
        "@weekly" => "0 0 * * 0",
        "@monthly" => "0 0 1 * *",
        other => other,
    }
}

fn next_cron_fire_in_tz<Tz: TimeZone>(expr: &str, after_ms: i64, tz: &Tz) -> Result<i64, String> {
    let norm = normalize_cron_expr(expr);
    let fields: Vec<&str> = norm.split_whitespace().collect();
    if fields.len() != 5 {
        return Err("Cron expression must have 5 fields (minute hour day month weekday)".into());
    }
    let minutes = parse_cron_field(fields[0], 0, 59)?;
    let hours = parse_cron_field(fields[1], 0, 23)?;
    let doms = parse_cron_field(fields[2], 1, 31)?;
    let months = parse_cron_field(fields[3], 1, 12)?;
    let mut dows = parse_cron_field(fields[4], 0, 7)?;
    if dows[7] {
        dows[0] = true;
    }

    let dom_restricted = fields[2] != "*";
    let dow_restricted = fields[4] != "*";

    let min_ts = after_ms
        .div_euclid(60_000)
        .checked_add(1)
        .and_then(|m| m.checked_mul(60_000))
        .ok_or("Invalid timestamp")?;
    let start_dt = DateTime::<Utc>::from_timestamp_millis(min_ts)
        .ok_or("Invalid timestamp")?
        .with_timezone(tz);

    // Scan up to 4+ years of calendar dates so Feb 29 leap-year schedules resolve quickly.
    let mut date = start_dt.date_naive();
    let max_date = date + chrono::Duration::days(1466);
    while date <= max_date {
        let mon = date.month() as usize;
        if !months[mon] {
            let (next_year, next_month) = if date.month() == 12 {
                (date.year() + 1, 1)
            } else {
                (date.year(), date.month() + 1)
            };
            date = NaiveDate::from_ymd_opt(next_year, next_month, 1)
                .ok_or("Date overflow while computing cron schedule")?;
            continue;
        }
        let dom = date.day() as usize;
        let dow = date.weekday().num_days_from_sunday() as usize;
        let day_ok = if dom_restricted && dow_restricted {
            doms[dom] || dows[dow]
        } else {
            doms[dom] && dows[dow]
        };
        if !day_ok {
            date = date
                .succ_opt()
                .ok_or("Date overflow while computing cron schedule")?;
            continue;
        }

        for h in 0u32..24 {
            if !hours[h as usize] {
                continue;
            }
            for m in 0u32..60 {
                if !minutes[m as usize] {
                    continue;
                }
                let Some(naive) = date.and_hms_opt(h, m, 0) else {
                    continue;
                };
                let candidate_ts = match tz.from_local_datetime(&naive) {
                    chrono::LocalResult::Single(dt) => {
                        let ts = dt.timestamp_millis();
                        (ts >= min_ts).then_some(ts)
                    }
                    chrono::LocalResult::Ambiguous(early, late) => {
                        let e_ts = early.timestamp_millis();
                        let l_ts = late.timestamp_millis();
                        if e_ts >= min_ts {
                            Some(e_ts)
                        } else if l_ts >= min_ts {
                            Some(l_ts)
                        } else {
                            None
                        }
                    }
                    chrono::LocalResult::None => None,
                };
                if let Some(ts) = candidate_ts {
                    return Ok(ts);
                }
            }
        }
        date = date
            .succ_opt()
            .ok_or("Date overflow while computing cron schedule")?;
    }
    Err("No matching cron fire time within 4 years".into())
}

pub fn next_cron_fire_ms(expr: &str, after_ms: i64) -> Result<i64, String> {
    next_cron_fire_in_tz(expr, after_ms, &Local)
}

fn compute_next_run(job: &ScheduledJob, now_ms: i64) -> Result<Option<i64>, String> {
    if !job.enabled {
        return Ok(None);
    }
    match job.schedule_kind.as_str() {
        "cron" => {
            let expr = job
                .cron_expr
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or("Cron schedule requires a cron expression")?;
            Ok(Some(next_cron_fire_ms(expr, now_ms)?))
        }
        "once" => {
            let target = job.run_at_ms.ok_or("One-shot schedule requires runAtMs")?;
            if target <= now_ms && job.last_run_at.is_some() {
                Ok(None)
            } else {
                Ok(Some(target))
            }
        }
        other => Err(format!("Unknown schedule_kind: {other}")),
    }
}

pub async fn load_schedules_from_disk() -> Result<Vec<ScheduledJob>, String> {
    match tokio::fs::read(schedules_path()).await {
        Ok(bytes) => {
            serde_json::from_slice(&bytes).map_err(|e| format!("Invalid schedules.json: {e}"))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(format!("Could not read schedules.json: {e}")),
    }
}

async fn save_schedules_to_disk(jobs: &[ScheduledJob]) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(jobs).map_err(|e| e.to_string())?;
    atomic_write(&schedules_path(), &bytes).await
}

#[derive(Default)]
struct CollectedScheduleRun {
    content: String,
    reasoning: String,
    tools: Vec<ToolCallItem>,
    artifacts: Vec<Artifact>,
    last_error: Option<String>,
    cancelled: bool,
    successful: bool,
    saw_done: bool,
}

struct ScheduleCollectorSink {
    inner: AgentHost,
    target_run_id: String,
    state: Arc<Mutex<CollectedScheduleRun>>,
}

impl EventSink for ScheduleCollectorSink {
    fn emit(&self, topic: &str, payload: serde_json::Value) -> Result<(), String> {
        if topic == "agent-event" {
            if let (Some(kind), Some(data)) = (
                payload.get("type").and_then(|v| v.as_str()),
                payload.get("data"),
            ) {
                let run_matches = data
                    .get("runId")
                    .and_then(|v| v.as_str())
                    .is_some_and(|id| id == self.target_run_id);
                if run_matches {
                    if let Ok(mut st) = self.state.lock() {
                        match kind {
                            "chunk" => {
                                if let Some(text) = data.get("text").and_then(|v| v.as_str()) {
                                    st.content.push_str(text);
                                }
                            }
                            "reasoning" => {
                                if let Some(text) = data.get("text").and_then(|v| v.as_str()) {
                                    st.reasoning.push_str(text);
                                }
                            }
                            "notice" => {
                                if data
                                    .get("resetPartial")
                                    .and_then(|v| v.as_bool())
                                    .unwrap_or(false)
                                {
                                    st.content.clear();
                                    st.reasoning.clear();
                                }
                            }
                            "tool_update" => {
                                if let Some(tool_val) = data.get("tool") {
                                    if let Ok(item) =
                                        serde_json::from_value::<ToolCallItem>(tool_val.clone())
                                    {
                                        if let Some(existing) =
                                            st.tools.iter_mut().find(|t| t.id == item.id)
                                        {
                                            *existing = item;
                                        } else {
                                            st.tools.push(item);
                                        }
                                    }
                                }
                            }
                            "artifact" => {
                                if let Some(art_val) = data.get("artifact") {
                                    if let Ok(art) =
                                        serde_json::from_value::<Artifact>(art_val.clone())
                                    {
                                        if let Some(existing) =
                                            st.artifacts.iter_mut().find(|a| a.id == art.id)
                                        {
                                            *existing = art;
                                        } else {
                                            st.artifacts.push(art);
                                        }
                                    }
                                }
                            }
                            "error" => {
                                if let Some(msg) = data.get("message").and_then(|v| v.as_str()) {
                                    st.last_error = Some(msg.to_string());
                                }
                            }
                            "done" => {
                                st.saw_done = true;
                                st.cancelled = data
                                    .get("cancelled")
                                    .and_then(|v| v.as_bool())
                                    .unwrap_or(false);
                                st.successful = data
                                    .get("successful")
                                    .and_then(|v| v.as_bool())
                                    .unwrap_or(false);
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
        self.inner.emit(topic, payload)
    }
}

struct JobRunGuard {
    svc: Arc<SchedulerService>,
    runner: Option<Arc<AgentRunner>>,
    job_id: String,
    run_id: String,
}

impl Drop for JobRunGuard {
    fn drop(&mut self) {
        if let Some(runner) = &self.runner {
            runner.finish(&self.run_id);
        }
        self.svc.release_job_slot(&self.job_id);
    }
}

pub struct SchedulerService {
    io_lock: tokio::sync::Mutex<()>,
    running_jobs: Arc<Mutex<HashSet<String>>>,
    paused: Arc<AtomicBool>,
    shutdown: CancellationToken,
    wake: Arc<Notify>,
    runner: Mutex<Option<Arc<AgentRunner>>>,
}

impl Default for SchedulerService {
    fn default() -> Self {
        Self::new()
    }
}

impl SchedulerService {
    pub fn new() -> Self {
        Self {
            io_lock: tokio::sync::Mutex::new(()),
            running_jobs: Arc::new(Mutex::new(HashSet::new())),
            paused: Arc::new(AtomicBool::new(false)),
            shutdown: CancellationToken::new(),
            wake: Arc::new(Notify::new()),
            runner: Mutex::new(None),
        }
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Relaxed)
    }

    pub fn set_paused(&self, paused: bool) -> bool {
        self.paused.store(paused, Ordering::Relaxed);
        if !paused {
            self.wake.notify_one();
        }
        paused
    }

    pub fn shutdown(&self) {
        self.shutdown.cancel();
        self.wake.notify_waiters();
        if let Ok(mut guard) = self.runner.lock() {
            *guard = None;
        }
    }

    pub async fn list_jobs(&self) -> Result<Vec<ScheduledJob>, String> {
        let _guard = self.io_lock.lock().await;
        load_schedules_from_disk().await
    }

    pub async fn upsert_job(&self, mut job: ScheduledJob) -> Result<ScheduledJob, String> {
        if job.name.trim().is_empty() || job.prompt.trim().is_empty() {
            return Err("Schedule name and prompt are required".into());
        }
        let is_new = job.id.trim().is_empty();
        if is_new {
            job.id = format!("sched-{}", &Uuid::new_v4().to_string()[..8]);
        }
        let now_ms = Utc::now().timestamp_millis();
        if is_new && job.schedule_kind == "once" {
            if let Some(target) = job.run_at_ms {
                if target <= now_ms {
                    return Err("One-shot schedule time must be in the future".into());
                }
            }
        }
        job.next_run_at = compute_next_run(&job, now_ms)?;

        let _guard = self.io_lock.lock().await;
        let mut jobs = load_schedules_from_disk().await?;
        if let Some(existing) = jobs.iter_mut().find(|j| j.id == job.id) {
            *existing = job.clone();
        } else {
            jobs.push(job.clone());
        }
        save_schedules_to_disk(&jobs).await?;
        self.wake.notify_one();
        Ok(job)
    }

    pub async fn toggle_job(&self, id: &str, enabled: bool) -> Result<ScheduledJob, String> {
        let _guard = self.io_lock.lock().await;
        let mut jobs = load_schedules_from_disk().await?;
        let now_ms = Utc::now().timestamp_millis();
        let target = jobs
            .iter_mut()
            .find(|j| j.id == id)
            .ok_or_else(|| format!("Schedule '{id}' not found"))?;
        target.enabled = enabled;
        target.next_run_at = compute_next_run(target, now_ms)?;
        let updated = target.clone();
        save_schedules_to_disk(&jobs).await?;
        self.wake.notify_one();
        Ok(updated)
    }

    pub async fn delete_job(&self, id: &str) -> Result<(), String> {
        let _guard = self.io_lock.lock().await;
        let mut jobs = load_schedules_from_disk().await?;
        let before = jobs.len();
        jobs.retain(|j| j.id != id);
        if jobs.len() == before {
            return Err(format!("Schedule '{id}' not found"));
        }
        save_schedules_to_disk(&jobs).await
    }

    fn try_acquire_job_slot(&self, id: &str) -> bool {
        self.running_jobs
            .lock()
            .map(|mut set| set.insert(id.to_string()))
            .unwrap_or(false)
    }

    fn release_job_slot(&self, id: &str) {
        if let Ok(mut set) = self.running_jobs.lock() {
            set.remove(id);
        }
    }

    pub fn execute_job(
        self: &Arc<Self>,
        host: AgentHost,
        runner: Arc<AgentRunner>,
        job_id: &str,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<String, String>> + Send + 'static>,
    > {
        let me = Arc::clone(self);
        let job_id = job_id.to_string();
        Box::pin(async move {
            let job = {
                let _guard = me.io_lock.lock().await;
                load_schedules_from_disk()
                    .await?
                    .into_iter()
                    .find(|j| j.id == job_id)
                    .ok_or_else(|| format!("Schedule '{job_id}' not found"))?
            };
            if !me.try_acquire_job_slot(&job.id) {
                return Err(format!("Schedule '{}' is already running", job.name));
            }

            let session_id = format!("sess-sched-{}", Uuid::new_v4());
            let run_id = format!("run-sched-{}", Uuid::new_v4());
            let now_ms = Utc::now().timestamp_millis();
            let user_msg = ChatMessage {
                checkpoint_epoch: None,
                id: format!("msg-{}", Uuid::new_v4()),
                role: "user".into(),
                content: job.prompt.clone(),
                timestamp: now_ms,
                selected_skills: Vec::new(),
                reasoning: None,
                tool_calls: None,
                provider_messages: None,
                is_streaming: None,
                attachments: None,
                image_inputs: None,
                has_image_inputs: None,
                has_provider_messages: None,
                council_turn: None,
                run_id: None,
                run_status: None,
                self_improvement: None,
                preamble: None,
                segments: None,
            };
            let session = Session {
                id: session_id.clone(),
                title: format!("[Schedule] {}", job.name),
                created_at: now_ms,
                updated_at: now_ms,
                message_count: 1,
                workspace_cwd: (!job.workspace_cwd.trim().is_empty())
                    .then(|| job.workspace_cwd.clone()),
                preview: Some(job.prompt.chars().take(120).collect()),
                pinned: false,
                pinned_at: None,
            };
            let mut session_data = SessionData {
                session,
                messages: vec![user_msg.clone()],
                artifacts: Vec::new(),
                model_override: None,
            };
            if let Err(err) = save_session(session_data.clone()).await {
                me.release_job_slot(&job.id);
                return Err(err);
            }

            let svc = Arc::clone(&me);
            let returned_session_id = session_id.clone();
            tokio::spawn(async move {
                let mut slot_guard = JobRunGuard {
                    svc: Arc::clone(&svc),
                    runner: None,
                    job_id: job.id.clone(),
                    run_id: run_id.clone(),
                };
                let collected = Arc::new(Mutex::new(CollectedScheduleRun::default()));
                let collecting_host = AgentHost::new(ScheduleCollectorSink {
                    inner: host.clone(),
                    target_run_id: run_id.clone(),
                    state: Arc::clone(&collected),
                });

                let setup_err = match load_settings().await {
                    Ok(settings) => {
                        let provider = job
                            .provider_id
                            .as_deref()
                            .and_then(|pid| settings.providers.iter().find(|p| p.id == pid))
                            .or_else(|| {
                                settings
                                    .providers
                                    .iter()
                                    .find(|p| p.id == settings.active_provider_id)
                            })
                            .or_else(|| settings.providers.first())
                            .cloned();
                        match provider {
                            Some(provider) => match runner.begin(&run_id, &session_id) {
                                Ok(cancel) => {
                                    slot_guard.runner = Some(Arc::clone(&runner));
                                    let req = AgentRunRequest {
                                        history_window: None,
                                        run_id: run_id.clone(),
                                        session_id: session_id.clone(),
                                        workspace_cwd: (!job.workspace_cwd.trim().is_empty())
                                            .then(|| job.workspace_cwd.clone()),
                                        provider,
                                        system_prompt: (!settings.system_prompt.trim().is_empty())
                                            .then(|| settings.system_prompt.clone()),
                                        messages: vec![user_msg],
                                        thinking: settings.thinking,
                                        reasoning_effort: settings.reasoning_effort,
                                        temperature: settings.temperature,
                                        max_tokens: settings.max_tokens,
                                        max_turns: settings.max_turns,
                                        stream_response: settings.stream_response,
                                        skill_paths: settings.skill_paths.clone(),
                                        mcp_servers: settings.mcp_servers.clone(),
                                        self_improvement_enabled: settings.self_improvement_enabled,
                                        review_config: settings.review_config.clone(),
                                        auto_compaction_enabled: settings.auto_compaction_enabled,
                                        auto_compaction_threshold_tokens: Some(
                                            settings.auto_compaction_threshold_tokens,
                                        ),
                                        execution_mode: job.execution_mode,
                                        security_policy: settings.security_policy.clone(),
                                        unattended: true,
                                    };
                                    runner
                                        .run(collecting_host, job.workspace_cwd.clone(), req, cancel)
                                        .await;
                                    runner.finish(&run_id);
                                    slot_guard.runner = None;
                                    None
                                }
                                Err(err) => Some(err),
                            },
                            None => Some("no provider configured".to_string()),
                        }
                    }
                    Err(err) => Some(err),
                };

                let finished_ms = Utc::now().timestamp_millis();
                let (status_text, run_status, assistant_content, reasoning, tools, artifacts) = {
                    let mut st = collected.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(err) = setup_err {
                        let status = format!("error: {err}");
                        (
                            status,
                            "error".to_string(),
                            format!("Scheduled task failed to start: {err}"),
                            None,
                            Vec::new(),
                            Vec::new(),
                        )
                    } else if st.cancelled {
                        (
                            "cancelled".to_string(),
                            "cancelled".to_string(),
                            if st.content.trim().is_empty() {
                                "Scheduled run was cancelled.".to_string()
                            } else {
                                std::mem::take(&mut st.content)
                            },
                            (!st.reasoning.trim().is_empty())
                                .then(|| std::mem::take(&mut st.reasoning)),
                            std::mem::take(&mut st.tools),
                            std::mem::take(&mut st.artifacts),
                        )
                    } else if let Some(err) = st.last_error.take() {
                        let content = if st.content.trim().is_empty() {
                            format!("Scheduled run error: {err}")
                        } else {
                            format!("{}\n\nError: {err}", st.content)
                        };
                        (
                            format!("error: {err}"),
                            "error".to_string(),
                            content,
                            (!st.reasoning.trim().is_empty())
                                .then(|| std::mem::take(&mut st.reasoning)),
                            std::mem::take(&mut st.tools),
                            std::mem::take(&mut st.artifacts),
                        )
                    } else if st.saw_done && !st.successful {
                        (
                            "error: run did not complete successfully".to_string(),
                            "error".to_string(),
                            if st.content.trim().is_empty() {
                                "Scheduled run did not complete successfully.".to_string()
                            } else {
                                std::mem::take(&mut st.content)
                            },
                            (!st.reasoning.trim().is_empty())
                                .then(|| std::mem::take(&mut st.reasoning)),
                            std::mem::take(&mut st.tools),
                            std::mem::take(&mut st.artifacts),
                        )
                    } else {
                        (
                            "completed".to_string(),
                            "completed".to_string(),
                            std::mem::take(&mut st.content),
                            (!st.reasoning.trim().is_empty())
                                .then(|| std::mem::take(&mut st.reasoning)),
                            std::mem::take(&mut st.tools),
                            std::mem::take(&mut st.artifacts),
                        )
                    }
                };

                let assistant_msg = ChatMessage {
                    checkpoint_epoch: None,
                    id: format!("msg-{}", Uuid::new_v4()),
                    role: "assistant".into(),
                    content: assistant_content,
                    timestamp: finished_ms,
                    selected_skills: Vec::new(),
                    reasoning,
                    tool_calls: (!tools.is_empty()).then_some(tools),
                    provider_messages: None,
                    is_streaming: Some(false),
                    attachments: None,
                    image_inputs: None,
                    has_image_inputs: None,
                    has_provider_messages: None,
                    council_turn: None,
                    run_id: Some(run_id.clone()),
                    run_status: Some(run_status),
                    self_improvement: None,
                    preamble: None,
                    segments: None,
                };
                session_data.messages.push(assistant_msg);
                session_data.artifacts = artifacts;
                session_data.session.updated_at = finished_ms;
                session_data.session.message_count = session_data.messages.len();
                let _ = save_session(session_data).await;

                {
                    let _guard = svc.io_lock.lock().await;
                    if let Ok(mut jobs) = load_schedules_from_disk().await {
                        if let Some(entry) = jobs.iter_mut().find(|j| j.id == job.id) {
                            entry.last_run_at = Some(finished_ms);
                            entry.last_status = Some(status_text.clone());
                            entry.last_session_id = Some(session_id.clone());
                            if entry.schedule_kind == "once" {
                                entry.enabled = false;
                                entry.next_run_at = None;
                            } else {
                                entry.next_run_at =
                                    compute_next_run(entry, finished_ms).ok().flatten();
                            }
                        }
                        let _ = save_schedules_to_disk(&jobs).await;
                    }
                }
                let _ = host.emit(
                    "aether:schedule-updated",
                    serde_json::json!({ "jobId": job.id, "sessionId": session_id, "status": status_text }),
                );
                let _ = host.emit(
                    "aether:notification",
                    serde_json::json!({
                        "title": format!("Scheduled Task: {}", job.name),
                        "body": format!("Finished ({status_text})"),
                    }),
                );
                drop(slot_guard);
            });

            Ok(returned_session_id)
        })
    }

    pub fn start_background_loop(self: &Arc<Self>, host: AgentHost, runner: Arc<AgentRunner>) {
        if let Ok(mut guard) = self.runner.lock() {
            *guard = Some(Arc::clone(&runner));
        }
        let svc = Arc::clone(self);
        let task = async move {
            loop {
                if svc.shutdown.is_cancelled() {
                    break;
                }
                if !svc.is_paused() {
                    let due_ids: Vec<String> = {
                        let _guard = svc.io_lock.lock().await;
                        let now_ms = Utc::now().timestamp_millis();
                        load_schedules_from_disk()
                            .await
                            .unwrap_or_default()
                            .into_iter()
                            .filter(|j| j.enabled && j.next_run_at.is_some_and(|t| t <= now_ms))
                            .map(|j| j.id)
                            .collect()
                    };
                    for id in due_ids {
                        let _ = svc.execute_job(host.clone(), Arc::clone(&runner), &id).await;
                    }
                }
                tokio::select! {
                    _ = svc.shutdown.cancelled() => break,
                    _ = svc.wake.notified() => {}
                    _ = tokio::time::sleep(std::time::Duration::from_secs(15)) => {}
                }
            }
        };
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(task);
        } else {
            tauri::async_runtime::spawn(task);
        }
    }
}

pub async fn execute_manage_schedule_tool(
    scheduler: &Arc<SchedulerService>,
    host: &AgentHost,
    args: &serde_json::Value,
    cwd: &str,
    caller_mode: ExecutionMode,
) -> super::tools::ToolExecutionResult {
    let action = args
        .get("action")
        .and_then(|v| v.as_str())
        .unwrap_or("list");
    let res: Result<String, String> = match action {
        "list" => scheduler
            .list_jobs()
            .await
            .and_then(|jobs| serde_json::to_string_pretty(&jobs).map_err(|e| e.to_string())),
        "create" => {
            let name = args
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let prompt = args
                .get("prompt")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let cron = args
                .get("cron")
                .and_then(|v| v.as_str())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let run_at_ms = args
                .get("runAtIso")
                .and_then(|v| v.as_str())
                .and_then(|iso| DateTime::parse_from_rfc3339(iso).ok())
                .map(|dt| dt.timestamp_millis());
            let (schedule_kind, cron_expr, run_at_ms) = if cron.is_some() {
                ("cron".to_string(), cron, None)
            } else if let Some(target) = run_at_ms {
                if target <= Utc::now().timestamp_millis() {
                    return super::tools::ToolExecutionResult::failure(
                        "'runAtIso' must be in the future".into(),
                    );
                }
                ("once".to_string(), None, Some(target))
            } else {
                return super::tools::ToolExecutionResult::failure(
                    "Provide either 'cron' (5-field expression) or 'runAtIso' (RFC3339)".into(),
                );
            };
            let requested_mode = match args.get("executionMode").and_then(|v| v.as_str()) {
                Some("turbo") => ExecutionMode::Turbo,
                Some("auto") => ExecutionMode::Auto,
                Some("request_review") => ExecutionMode::RequestReview,
                _ => ExecutionMode::Default,
            };
            let mode = clamp_schedule_mode(requested_mode, caller_mode);
            let job = ScheduledJob {
                id: args
                    .get("id")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string(),
                name,
                schedule_kind,
                cron_expr,
                run_at_ms,
                prompt,
                workspace_cwd: cwd.to_string(),
                provider_id: None,
                execution_mode: mode,
                enabled: args.get("enabled").and_then(|v| v.as_bool()).unwrap_or(true),
                last_run_at: None,
                next_run_at: None,
                last_status: None,
                last_session_id: None,
            };
            scheduler
                .upsert_job(job)
                .await
                .and_then(|saved| serde_json::to_string_pretty(&saved).map_err(|e| e.to_string()))
        }
        "toggle" => {
            let id = args.get("id").and_then(|v| v.as_str()).unwrap_or("");
            let enabled = args.get("enabled").and_then(|v| v.as_bool()).unwrap_or(true);
            scheduler
                .toggle_job(id, enabled)
                .await
                .and_then(|saved| serde_json::to_string_pretty(&saved).map_err(|e| e.to_string()))
        }
        "delete" => {
            let id = args.get("id").and_then(|v| v.as_str()).unwrap_or("");
            scheduler
                .delete_job(id)
                .await
                .map(|()| format!("Deleted schedule '{id}'"))
        }
        "run_now" => {
            let id = args.get("id").and_then(|v| v.as_str()).unwrap_or("");
            let runner_opt = scheduler.runner.lock().ok().and_then(|g| g.clone());
            match runner_opt {
                Some(runner) => scheduler
                    .execute_job(host.clone(), runner, id)
                    .await
                    .map(|sid| format!("Triggered schedule '{id}' in session '{sid}'")),
                None => Err("Background scheduler runner is not active in this context".into()),
            }
        }
        other => Err(format!("Unknown manage_schedule action: {other}")),
    };
    match res {
        Ok(out) => {
            let _ = host.emit(
                "aether:schedule-updated",
                serde_json::json!({ "action": action }),
            );
            super::tools::ToolExecutionResult::success(out, None)
        }
        Err(err) => super::tools::ToolExecutionResult::failure(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Timelike;

    #[test]
    fn cron_parser_handles_standard_alias_vixie_or_and_leap_day() {
        let base = DateTime::parse_from_rfc3339("2026-11-29T10:07:30Z")
            .unwrap()
            .timestamp_millis();
        let next_15 = next_cron_fire_in_tz("*/15 * * * *", base, &Utc).unwrap();
        let dt_15 = DateTime::<Utc>::from_timestamp_millis(next_15).unwrap();
        assert_eq!((dt_15.hour(), dt_15.minute()), (10, 15));

        let daily = next_cron_fire_in_tz("@daily", base, &Utc).unwrap();
        let dt_daily = DateTime::<Utc>::from_timestamp_millis(daily).unwrap();
        assert_eq!((dt_daily.hour(), dt_daily.minute(), dt_daily.day()), (0, 0, 30));

        // Vixie cron OR semantics: 15th of month OR Monday (2026-11-30 is Monday)
        let dom_or_dow = next_cron_fire_in_tz("0 9 15 * 1", base, &Utc).unwrap();
        let dt_or = DateTime::<Utc>::from_timestamp_millis(dom_or_dow).unwrap();
        assert_eq!((dt_or.year(), dt_or.month(), dt_or.day(), dt_or.hour()), (2026, 11, 30, 9));

        // Leap day 2028-02-29 resolves cleanly (> 366 days ahead)
        let leap = next_cron_fire_in_tz("0 0 29 2 *", base, &Utc).unwrap();
        let dt_leap = DateTime::<Utc>::from_timestamp_millis(leap).unwrap();
        assert_eq!((dt_leap.year(), dt_leap.month(), dt_leap.day()), (2028, 2, 29));

        assert!(next_cron_fire_in_tz("* * *", base, &Utc).is_err());
        assert!(next_cron_fire_in_tz("99 * * * *", base, &Utc).is_err());
    }

    #[test]
    fn scheduled_job_execution_mode_defaults_to_default_and_clamps() {
        let raw = serde_json::json!({
            "id": "s1",
            "name": "Test",
            "scheduleKind": "cron",
            "cronExpr": "0 9 * * *",
            "prompt": "Hi",
            "workspaceCwd": ""
        });
        let job: ScheduledJob = serde_json::from_value(raw).unwrap();
        assert_eq!(job.execution_mode, ExecutionMode::Default);
        assert_eq!(
            clamp_schedule_mode(ExecutionMode::Turbo, ExecutionMode::Default),
            ExecutionMode::Default
        );
        assert_eq!(
            clamp_schedule_mode(ExecutionMode::Default, ExecutionMode::Turbo),
            ExecutionMode::Default
        );
    }

    #[tokio::test]
    async fn schedule_crud_and_overlap_guard_work() {
        let svc = SchedulerService::new();
        let created = svc
            .upsert_job(ScheduledJob {
                id: String::new(),
                name: "Nightly audit".into(),
                schedule_kind: "cron".into(),
                cron_expr: Some("0 2 * * *".into()),
                run_at_ms: None,
                prompt: "Audit dependencies".into(),
                workspace_cwd: String::new(),
                provider_id: None,
                execution_mode: ExecutionMode::Default,
                enabled: true,
                last_run_at: None,
                next_run_at: None,
                last_status: None,
                last_session_id: None,
            })
            .await
            .unwrap();
        assert!(created.next_run_at.is_some());
        assert_eq!(svc.list_jobs().await.unwrap().len(), 1);

        assert!(svc.try_acquire_job_slot(&created.id));
        assert!(!svc.try_acquire_job_slot(&created.id));
        svc.release_job_slot(&created.id);

        let toggled = svc.toggle_job(&created.id, false).await.unwrap();
        assert!(!toggled.enabled);
        assert!(toggled.next_run_at.is_none());

        svc.delete_job(&created.id).await.unwrap();
        assert!(svc.list_jobs().await.unwrap().is_empty());
    }

    #[test]
    fn start_background_loop_works_outside_tokio_runtime() {
        struct NoopSink;
        impl EventSink for NoopSink {
            fn emit(&self, _topic: &str, _payload: serde_json::Value) -> Result<(), String> {
                Ok(())
            }
        }
        let svc = Arc::new(SchedulerService::new());
        let runner = Arc::new(AgentRunner::with_scheduler(Arc::clone(&svc)));
        svc.start_background_loop(AgentHost::new(NoopSink), runner);
        svc.shutdown();
    }
}
