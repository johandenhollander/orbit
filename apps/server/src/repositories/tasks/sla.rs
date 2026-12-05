//! SLA targets per project and the first-response and resolution timers of tasks
//! (docs/specs/2026-12-05-sla-timers.md).
//!
//! A project's policy (`project_sla_targets`) gives each priority an optional target per timer, in
//! minutes. A task created in such a project gets a timer (`task_sla_timers`) for each target of
//! its priority, due `created_at + target`. While the task's status pauses SLAs, its open timers
//! stand still (`task_sla_state`). The `sla.scan` job ([`SlaScanner`]) warns at 80 % of a target and
//! marks the breach at 100 %.
//!
//! The arithmetic is pure ([`start`], [`sync`], [`recompute`], [`meet`], [`timer_state`]); the
//! `*_in_tx` functions load a task's rows, apply it and write back what changed. Every task write
//! that can change the outcome calls one of them in its own transaction: task create
//! ([`start_in_tx`]), task update and the other status changes ([`after_update_in_tx`],
//! [`sync_in_tx`]), a status's category or pause flag ([`sync_status_in_tx`]) and a comment
//! ([`first_response_in_tx`]). Imports start no timers and their comments are no first response.

use std::collections::BTreeMap;

use orbit_domain::{Actor, WorkspaceRole};
use orbit_platform::{Database, Id, Row, TimestampMillis, is_transient_lock_error};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{Any, Transaction};
use utoipa::ToSchema;

use super::project_access;
use super::{TaskError, TaskRepository, parse_id, require_manager_tx, require_project};
use crate::audit::{self, AuditOutcome};

/// The timer names, as stored and as the API shows them.
pub const FIRST_RESPONSE: &str = "first_response";
pub const RESOLUTION: &str = "resolution";
/// The priorities a policy can name, most urgent first.
pub const PRIORITIES: [&str; 4] = ["urgent", "high", "medium", "low"];
/// The largest target: one year, in minutes.
pub const MAX_TARGET_MINUTES: i64 = 366 * 24 * 60;

/// Status categories that resolve a task (the categories that set `completed_at`).
const CLOSED: [&str; 3] = ["completed", "cancelled", "duplicate"];
const MINUTE_MS: i64 = 60_000;
/// Timers handled by one round of the scan.
const SCAN_BATCH: i64 = 200;
/// Rounds of one scan; the next scan, a minute later, picks up the rest.
const SCAN_ROUNDS: usize = 50;
/// The job that runs [`SlaScanner::scan`].
pub const SCAN_JOB: &str = "sla.scan";
/// How often [`SCAN_JOB`] runs.
pub const SCAN_INTERVAL_MS: i64 = 60_000;

// ---------------------------------------------------------------------------------------------
// Pure timer arithmetic
// ---------------------------------------------------------------------------------------------

/// One of a task's two timers.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum Timer {
    FirstResponse,
    Resolution,
}

impl Timer {
    pub const ALL: [Self; 2] = [Self::FirstResponse, Self::Resolution];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::FirstResponse => FIRST_RESPONSE,
            Self::Resolution => RESOLUTION,
        }
    }

    pub(crate) fn parse(value: &str) -> Option<Self> {
        match value {
            FIRST_RESPONSE => Some(Self::FirstResponse),
            RESOLUTION => Some(Self::Resolution),
            _ => None,
        }
    }
}

/// The targets of one priority, in minutes; `None` means no timer.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Targets {
    pub first_response: Option<i64>,
    pub resolution: Option<i64>,
}

impl Targets {
    const fn of(self, timer: Timer) -> Option<i64> {
        match timer {
            Timer::FirstResponse => self.first_response,
            Timer::Resolution => self.resolution,
        }
    }
}

/// A stored timer. Times are milliseconds since the epoch.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TimerRow {
    pub timer: Timer,
    pub target_minutes: i64,
    pub due_at: i64,
    pub met_at: Option<i64>,
    pub warned_at: Option<i64>,
    pub breached_at: Option<i64>,
}

impl TimerRow {
    fn new(timer: Timer, target_minutes: i64, due_at: i64) -> Self {
        Self {
            timer,
            target_minutes,
            due_at,
            met_at: None,
            warned_at: None,
            breached_at: None,
        }
    }

    /// When the warning is due: 80 % of the target has passed.
    #[must_use]
    pub fn warns_at(&self) -> i64 {
        self.due_at - minutes_ms(self.target_minutes) / 5
    }
}

/// A task's pause state: since when it is paused, and the paused time before that.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PauseState {
    pub paused_at: Option<i64>,
    pub paused_ms: i64,
}

const fn minutes_ms(minutes: i64) -> i64 {
    minutes.saturating_mul(MINUTE_MS)
}

/// The timers of a new task: one for each target, due `created_at + target`. A task created in a
/// pausing or closed status gets the rest from [`sync`].
#[must_use]
pub fn start(created_at: i64, targets: Targets) -> Vec<TimerRow> {
    Timer::ALL
        .into_iter()
        .filter_map(|timer| {
            targets.of(timer).map(|target| {
                TimerRow::new(timer, target, created_at.saturating_add(minutes_ms(target)))
            })
        })
        .collect()
}

/// Meets a timer at `at`; a met timer keeps its first met time. A timer met after its due time is
/// breached too (the scan may not have marked it yet). While the task is paused (since
/// `paused_since`), the stored due time does not include the running pause: the effective due
/// time is `due_at + (at - paused_since)`, so the timer is late only when the pause began after
/// its due time.
#[must_use]
pub fn meet(mut row: TimerRow, at: i64, paused_since: Option<i64>) -> TimerRow {
    if row.met_at.is_some() {
        return row;
    }
    row.met_at = Some(at);
    let reference = paused_since.map_or(at, |since| since.min(at));
    if reference > row.due_at && row.breached_at.is_none() {
        row.breached_at = Some(at);
    }
    row
}

/// Brings the timers in line with the task's status: `paused` when the status pauses SLAs,
/// `closed` when it is completed, cancelled or duplicate. Leaving a pause adds the paused time to
/// `paused_ms` and to the due time of every open timer. Closing meets the resolution timer, and
/// the first-response timer when it is still open (a resolved task needs no first response).
/// Reopening clears the resolution's met time (its due time stays, a breach stays); a first
/// response is never cleared.
#[must_use]
pub fn sync(
    mut state: PauseState,
    mut timers: Vec<TimerRow>,
    paused: bool,
    closed: bool,
    now: i64,
) -> (PauseState, Vec<TimerRow>) {
    if let Some(since) = state.paused_at
        && !paused
    {
        let paused_for = now.saturating_sub(since).max(0);
        state.paused_ms = state.paused_ms.saturating_add(paused_for);
        state.paused_at = None;
        for row in timers.iter_mut().filter(|row| row.met_at.is_none()) {
            row.due_at = row.due_at.saturating_add(paused_for);
        }
    }
    for row in &mut timers {
        if closed {
            // A pause that goes on (a closed status that pauses) counts as paused time.
            *row = meet(*row, now, state.paused_at);
        } else if row.timer == Timer::Resolution {
            row.met_at = None;
        }
    }
    if paused && state.paused_at.is_none() {
        state.paused_at = Some(now);
    }
    (state, timers)
}

/// The timers after a priority change or a project move, with the `targets` of the new priority
/// and project. A timer that is not met yet is due `created_at + new target + paused_ms` and may
/// warn again; a breach stays. A met timer does not move. A timer without a new target is
/// removed; a new one starts, met at once when its condition already holds (`first_response_at`,
/// `resolved_at`).
#[must_use]
pub fn recompute(
    created_at: i64,
    state: PauseState,
    timers: &[TimerRow],
    targets: Targets,
    first_response_at: Option<i64>,
    resolved_at: Option<i64>,
) -> Vec<TimerRow> {
    let due = |target: i64| {
        created_at
            .saturating_add(minutes_ms(target))
            .saturating_add(state.paused_ms)
    };
    Timer::ALL
        .into_iter()
        .filter_map(|timer| {
            let target = targets.of(timer)?;
            Some(match timers.iter().find(|row| row.timer == timer) {
                Some(row) if row.met_at.is_some() => *row,
                Some(row) => TimerRow {
                    target_minutes: target,
                    due_at: due(target),
                    warned_at: None,
                    ..*row
                },
                None => {
                    let row = TimerRow::new(timer, target, due(target));
                    let met = match timer {
                        // A resolution also ends the wait for a first response.
                        Timer::FirstResponse => match (first_response_at, resolved_at) {
                            (Some(a), Some(b)) => Some(a.min(b)),
                            (a, b) => a.or(b),
                        },
                        Timer::Resolution => resolved_at,
                    };
                    met.map_or(row, |at| meet(row, at, None))
                }
            })
        })
        .collect()
}

/// A timer's state as the API shows it: `met`, `breached`, `paused`, `at_risk` or `running`.
#[must_use]
pub fn timer_state(row: &TimerRow, paused: bool) -> &'static str {
    match row.met_at {
        // `meet` records a late meet as a breach (against the due time with pauses).
        Some(_) if row.breached_at.is_none() => "met",
        Some(_) => "breached",
        None if row.breached_at.is_some() => "breached",
        None if paused => "paused",
        None if row.warned_at.is_some() => "at_risk",
        None => "running",
    }
}

// ---------------------------------------------------------------------------------------------
// API shapes
// ---------------------------------------------------------------------------------------------

/// One timer of a task.
#[derive(Clone, Debug, Serialize, ToSchema)]
#[schema(as = TaskSlaTimer)]
pub struct SlaTimerView {
    /// The target, in minutes.
    pub target_minutes: i64,
    /// The deadline: the creation time plus the target and the time spent in pausing statuses.
    #[schema(value_type = String, format = DateTime)]
    pub due_at: TimestampMillis,
    /// When the target was met: the first response, or the resolution. A reopened task clears the
    /// resolution's.
    #[schema(value_type = Option<String>, format = DateTime, required = true)]
    pub met_at: Option<TimestampMillis>,
    /// When the deadline passed without the target being met; it stays, also after a reopen or
    /// a priority change.
    #[schema(value_type = Option<String>, format = DateTime, required = true)]
    pub breached_at: Option<TimestampMillis>,
    /// `met` (met on time), `breached`, `paused`, `at_risk` (80 % of the target passed) or
    /// `running`.
    pub state: &'static str,
}

/// A task's SLA timers; `null` on a task without timers.
#[derive(Clone, Debug, Serialize, ToSchema)]
#[schema(as = TaskSla)]
pub struct TaskSla {
    /// The task is in a status that pauses SLAs: its open timers stand still.
    pub paused: bool,
    /// `null` when the task's priority has no first-response target.
    #[schema(required = true)]
    pub first_response: Option<SlaTimerView>,
    /// `null` when the task's priority has no resolution target.
    #[schema(required = true)]
    pub resolution: Option<SlaTimerView>,
}

/// The API view of a task's timers; `None` without timers.
#[must_use]
pub fn view(paused: bool, timers: &[TimerRow]) -> Option<TaskSla> {
    if timers.is_empty() {
        return None;
    }
    let of = |timer: Timer| {
        timers
            .iter()
            .find(|row| row.timer == timer)
            .map(|row| SlaTimerView {
                target_minutes: row.target_minutes,
                due_at: TimestampMillis::from_millis(row.due_at),
                met_at: row.met_at.map(TimestampMillis::from_millis),
                breached_at: row.breached_at.map(TimestampMillis::from_millis),
                state: timer_state(row, paused),
            })
    };
    Some(TaskSla {
        paused,
        first_response: of(Timer::FirstResponse),
        resolution: of(Timer::Resolution),
    })
}

/// The SQL columns a task query selects for [`from_task_row`].
pub(crate) fn task_columns_sql(open: &str, close: &str) -> String {
    let timer = |name: &str| {
        format!(
            "(SELECT {open}'target_minutes', task_sla_timers.target_minutes, 'due_at', task_sla_timers.due_at, \
             'met_at', task_sla_timers.met_at, 'warned_at', task_sla_timers.warned_at, \
             'breached_at', task_sla_timers.breached_at{close} FROM task_sla_timers \
             WHERE task_sla_timers.task_id = tasks.id AND task_sla_timers.timer = '{name}') AS sla_{name}_json"
        )
    };
    format!(
        "{}, {}, (SELECT task_sla_state.paused_at FROM task_sla_state WHERE task_sla_state.task_id = tasks.id) AS sla_paused_at",
        timer(FIRST_RESPONSE),
        timer(RESOLUTION)
    )
}

/// Decodes [`task_columns_sql`]'s columns.
pub(crate) fn from_task_row(row: &sqlx::any::AnyRow) -> Option<TaskSla> {
    #[derive(Deserialize)]
    struct Stored {
        target_minutes: i64,
        due_at: i64,
        met_at: Option<i64>,
        warned_at: Option<i64>,
        breached_at: Option<i64>,
    }
    let timers: Vec<TimerRow> = Timer::ALL
        .into_iter()
        .filter_map(|timer| {
            let json: Option<String> = row.get(format!("sla_{}_json", timer.as_str()).as_str());
            let stored: Stored = serde_json::from_str(&json?).ok()?;
            Some(TimerRow {
                timer,
                target_minutes: stored.target_minutes,
                due_at: stored.due_at,
                met_at: stored.met_at,
                warned_at: stored.warned_at,
                breached_at: stored.breached_at,
            })
        })
        .collect();
    let paused = row.get::<Option<i64>, _>("sla_paused_at").is_some();
    view(paused, &timers)
}

/// One priority of a project's SLA policy.
#[derive(Clone, Debug, Deserialize, Serialize, ToSchema)]
#[schema(as = ProjectSlaTarget)]
#[serde(deny_unknown_fields)]
pub struct SlaTarget {
    /// `urgent`, `high`, `medium` or `low`; each at most once.
    pub priority: String,
    /// Minutes until the first response (1 to 527,040); `null` for no first-response timer.
    #[serde(default)]
    #[schema(required = true, minimum = 1, maximum = 527_040)]
    pub first_response_minutes: Option<i64>,
    /// Minutes until the resolution (1 to 527,040); `null` for no resolution timer.
    #[serde(default)]
    #[schema(required = true, minimum = 1, maximum = 527_040)]
    pub resolution_minutes: Option<i64>,
}

/// A project's SLA policy. An empty list means the project has no SLA.
#[derive(Clone, Debug, Deserialize, Serialize, ToSchema)]
#[schema(as = ProjectSla)]
#[serde(deny_unknown_fields)]
pub struct ProjectSla {
    /// The priorities with a target, most urgent first. A priority without a target is left out.
    pub targets: Vec<SlaTarget>,
}

/// Checks and orders a policy: known, distinct priorities and targets in range. A priority
/// without any target is dropped.
fn valid_targets(targets: Vec<SlaTarget>) -> Result<Vec<SlaTarget>, TaskError> {
    let mut by_priority = BTreeMap::new();
    for target in targets {
        let Some(rank) = PRIORITIES.iter().position(|p| *p == target.priority) else {
            return Err(TaskError::Invalid { field: "priority" });
        };
        for minutes in [target.first_response_minutes, target.resolution_minutes]
            .into_iter()
            .flatten()
        {
            if !(1..=MAX_TARGET_MINUTES).contains(&minutes) {
                return Err(TaskError::Invalid { field: "targets" });
            }
        }
        if by_priority.insert(rank, target).is_some() {
            return Err(TaskError::Invalid { field: "priority" });
        }
    }
    Ok(by_priority
        .into_values()
        .filter(|t| t.first_response_minutes.is_some() || t.resolution_minutes.is_some())
        .collect())
}

impl TaskRepository {
    /// The project's SLA policy; anyone who sees the project may read it.
    pub async fn project_sla(
        &self,
        workspace_id: Id,
        project_id: Id,
        actor_id: Id,
    ) -> Result<ProjectSla, TaskError> {
        if self
            .project_grant
            .as_ref()
            .is_some_and(|grant| !grant.contains(&project_id))
        {
            return Err(TaskError::NotFound);
        }
        require_project(self.database.pool(), workspace_id, project_id, actor_id).await?;
        let mut connection = self.database.pool().acquire().await?;
        policy(&mut connection, workspace_id, project_id).await
    }

    /// Replaces the project's SLA policy; an empty list removes it. The new targets apply to
    /// tasks created afterwards and to an open task at its next priority change or move.
    pub async fn set_project_sla(
        &self,
        workspace_id: Id,
        project_id: Id,
        actor_id: Id,
        targets: Vec<SlaTarget>,
        request_id: &str,
        now: TimestampMillis,
    ) -> Result<ProjectSla, TaskError> {
        if self
            .project_grant
            .as_ref()
            .is_some_and(|grant| !grant.contains(&project_id))
        {
            return Err(TaskError::NotFound);
        }
        let targets = valid_targets(targets)?;
        let mut tx = self.database.workspace_transaction(workspace_id).await?;
        require_manager_tx(&mut tx, workspace_id, project_id, actor_id).await?;
        sqlx::query("DELETE FROM project_sla_targets WHERE project_id = $1 AND workspace_id = $2")
            .bind(project_id.to_string())
            .bind(workspace_id.to_string())
            .execute(&mut *tx)
            .await?;
        for target in &targets {
            sqlx::query(
                "INSERT INTO project_sla_targets (project_id, workspace_id, priority, first_response_minutes, resolution_minutes) \
                 VALUES ($1, $2, $3, $4, $5)",
            )
            .bind(project_id.to_string())
            .bind(workspace_id.to_string())
            .bind(&target.priority)
            .bind(target.first_response_minutes)
            .bind(target.resolution_minutes)
            .execute(&mut *tx)
            .await?;
        }
        self.record_write(
            &mut tx,
            workspace_id,
            actor_id,
            ("project.sla_updated", "project"),
            project_id,
            request_id,
            json!({ "targets": targets }),
            now,
        )
        .await?;
        let policy = policy(&mut tx, workspace_id, project_id).await?;
        tx.commit().await?;
        Ok(policy)
    }
}

async fn policy(
    connection: &mut sqlx::AnyConnection,
    workspace_id: Id,
    project_id: Id,
) -> Result<ProjectSla, TaskError> {
    let rows = sqlx::query(
        "SELECT priority, first_response_minutes, resolution_minutes FROM project_sla_targets \
         WHERE project_id = $1 AND workspace_id = $2",
    )
    .bind(project_id.to_string())
    .bind(workspace_id.to_string())
    .fetch_all(&mut *connection)
    .await?;
    let mut targets: Vec<SlaTarget> = rows
        .into_iter()
        .map(|row| SlaTarget {
            priority: row.get("priority"),
            first_response_minutes: row.get("first_response_minutes"),
            resolution_minutes: row.get("resolution_minutes"),
        })
        .collect();
    targets.sort_by_key(|t| PRIORITIES.iter().position(|p| *p == t.priority));
    Ok(ProjectSla { targets })
}

// ---------------------------------------------------------------------------------------------
// Task hooks, in the caller's write transaction
// ---------------------------------------------------------------------------------------------

/// What the timers of a task depend on.
struct TaskFacts {
    workspace_id: Id,
    project_id: Id,
    priority: String,
    created_at: i64,
    completed_at: Option<i64>,
    paused: bool,
    closed: bool,
}

async fn task_facts(
    tx: &mut Transaction<'_, Any>,
    task_id: Id,
) -> Result<Option<TaskFacts>, TaskError> {
    let Some(row) = sqlx::query(
        "SELECT tasks.workspace_id, tasks.project_id, tasks.priority, tasks.created_at, tasks.completed_at, \
         task_statuses.pauses_sla, task_statuses.category FROM tasks \
         JOIN task_statuses ON task_statuses.id = tasks.status_id WHERE tasks.id = $1",
    )
    .bind(task_id.to_string())
    .fetch_optional(&mut **tx)
    .await?
    else {
        return Ok(None);
    };
    let category: String = row.get("category");
    Ok(Some(TaskFacts {
        workspace_id: parse_id(row.get("workspace_id"))?,
        project_id: parse_id(row.get("project_id"))?,
        priority: row.get("priority"),
        created_at: row.get("created_at"),
        completed_at: row.get("completed_at"),
        paused: row.get::<bool, _>("pauses_sla"),
        closed: CLOSED.contains(&category.as_str()),
    }))
}

async fn targets_of(
    tx: &mut Transaction<'_, Any>,
    project_id: Id,
    priority: &str,
) -> Result<Targets, TaskError> {
    Ok(sqlx::query(
        "SELECT first_response_minutes, resolution_minutes FROM project_sla_targets \
         WHERE project_id = $1 AND priority = $2",
    )
    .bind(project_id.to_string())
    .bind(priority)
    .fetch_optional(&mut **tx)
    .await?
    .map(|row| Targets {
        first_response: row.get("first_response_minutes"),
        resolution: row.get("resolution_minutes"),
    })
    .unwrap_or_default())
}

/// The stored state and timers of a task; `None` when it has no SLA state.
async fn load(
    tx: &mut Transaction<'_, Any>,
    task_id: Id,
) -> Result<(Option<PauseState>, Vec<TimerRow>), TaskError> {
    let state = sqlx::query("SELECT paused_at, paused_ms FROM task_sla_state WHERE task_id = $1")
        .bind(task_id.to_string())
        .fetch_optional(&mut **tx)
        .await?
        .map(|row| PauseState {
            paused_at: row.get("paused_at"),
            paused_ms: row.get("paused_ms"),
        });
    let mut timers = Vec::new();
    for row in sqlx::query(
        "SELECT timer, target_minutes, due_at, met_at, warned_at, breached_at FROM task_sla_timers \
         WHERE task_id = $1",
    )
    .bind(task_id.to_string())
    .fetch_all(&mut **tx)
    .await?
    {
        let Some(timer) = Timer::parse(&row.get::<String, _>("timer")) else {
            continue;
        };
        timers.push(TimerRow {
            timer,
            target_minutes: row.get("target_minutes"),
            due_at: row.get("due_at"),
            met_at: row.get("met_at"),
            warned_at: row.get("warned_at"),
            breached_at: row.get("breached_at"),
        });
    }
    timers.sort_by_key(|row| row.timer);
    Ok((state, timers))
}

/// Writes what changed between `before` and `after`. A task without timers keeps no state.
async fn store(
    tx: &mut Transaction<'_, Any>,
    workspace_id: Id,
    task_id: Id,
    before: (Option<PauseState>, &[TimerRow]),
    after: (PauseState, &[TimerRow]),
) -> Result<(), TaskError> {
    let (state, timers) = after;
    if timers.is_empty() {
        if before.0.is_some() || !before.1.is_empty() {
            sqlx::query("DELETE FROM task_sla_timers WHERE task_id = $1")
                .bind(task_id.to_string())
                .execute(&mut **tx)
                .await?;
            sqlx::query("DELETE FROM task_sla_state WHERE task_id = $1")
                .bind(task_id.to_string())
                .execute(&mut **tx)
                .await?;
        }
        return Ok(());
    }
    if before.0 != Some(state) {
        sqlx::query(
            "INSERT INTO task_sla_state (task_id, workspace_id, paused_at, paused_ms) VALUES ($1, $2, $3, $4) \
             ON CONFLICT (task_id) DO UPDATE SET paused_at = excluded.paused_at, paused_ms = excluded.paused_ms",
        )
        .bind(task_id.to_string())
        .bind(workspace_id.to_string())
        .bind(state.paused_at)
        .bind(state.paused_ms)
        .execute(&mut **tx)
        .await?;
    }
    for old in before.1 {
        if !timers.iter().any(|row| row.timer == old.timer) {
            sqlx::query("DELETE FROM task_sla_timers WHERE task_id = $1 AND timer = $2")
                .bind(task_id.to_string())
                .bind(old.timer.as_str())
                .execute(&mut **tx)
                .await?;
        }
    }
    for row in timers {
        if before.1.contains(row) {
            continue;
        }
        sqlx::query(
            "INSERT INTO task_sla_timers (task_id, workspace_id, timer, target_minutes, due_at, met_at, warned_at, breached_at) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8) \
             ON CONFLICT (task_id, timer) DO UPDATE SET target_minutes = excluded.target_minutes, \
             due_at = excluded.due_at, met_at = excluded.met_at, warned_at = excluded.warned_at, \
             breached_at = excluded.breached_at",
        )
        .bind(task_id.to_string())
        .bind(workspace_id.to_string())
        .bind(row.timer.as_str())
        .bind(row.target_minutes)
        .bind(row.due_at)
        .bind(row.met_at)
        .bind(row.warned_at)
        .bind(row.breached_at)
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}

/// Starts the timers of a task that was just created (not by an import).
pub(crate) async fn start_in_tx(
    tx: &mut Transaction<'_, Any>,
    task_id: Id,
    now: TimestampMillis,
) -> Result<(), TaskError> {
    let Some(facts) = task_facts(tx, task_id).await? else {
        return Ok(());
    };
    let targets = targets_of(tx, facts.project_id, &facts.priority).await?;
    let timers = start(facts.created_at, targets);
    if timers.is_empty() {
        return Ok(());
    }
    let (state, timers) = sync(
        PauseState::default(),
        timers,
        facts.paused,
        facts.closed,
        now.as_millis(),
    );
    store(
        tx,
        facts.workspace_id,
        task_id,
        (None, &[]),
        (state, &timers),
    )
    .await
}

/// After a task update: recomputes the timers when the priority or the project changed
/// (`recompute`; also starts timers then, unless `may_start` is false for an import), and follows
/// a status change.
pub(crate) async fn after_update_in_tx(
    tx: &mut Transaction<'_, Any>,
    task_id: Id,
    recompute_timers: bool,
    may_start: bool,
    now: TimestampMillis,
) -> Result<(), TaskError> {
    let (state, timers) = load(tx, task_id).await?;
    if state.is_none() && timers.is_empty() && !(recompute_timers && may_start) {
        return Ok(());
    }
    let Some(facts) = task_facts(tx, task_id).await? else {
        return Ok(());
    };
    let now = now.as_millis();
    let current = state.unwrap_or_default();
    let mut next = timers.clone();
    if recompute_timers {
        let targets = targets_of(tx, facts.project_id, &facts.priority).await?;
        let first_response_at = if targets.first_response.is_some()
            && !timers.iter().any(|row| row.timer == Timer::FirstResponse)
        {
            first_response_at(tx, task_id).await?
        } else {
            None
        };
        let resolved_at = facts.closed.then(|| facts.completed_at.unwrap_or(now));
        next = recompute(
            facts.created_at,
            current,
            &timers,
            targets,
            first_response_at,
            resolved_at,
        );
        // An import moves or removes the timers a task has, but starts none.
        if !may_start {
            next.retain(|row| timers.iter().any(|old| old.timer == row.timer));
        }
    }
    // A task that gets its first timers now starts paused when its status pauses.
    let (next_state, next) = sync(current, next, facts.paused, facts.closed, now);
    store(
        tx,
        facts.workspace_id,
        task_id,
        (state, &timers),
        (next_state, &next),
    )
    .await
}

/// Follows a status change of a task that was made outside a task update (automation,
/// duplicates, GitHub sync).
pub(crate) async fn sync_in_tx(
    tx: &mut Transaction<'_, Any>,
    task_id: Id,
    now: TimestampMillis,
) -> Result<(), TaskError> {
    after_update_in_tx(tx, task_id, false, false, now).await
}

/// Follows a change of a status's category or pause flag in every task of the status, in a few
/// set-based statements: the caller holds the global write lock (`update_status`), and a status
/// can hold thousands of tasks. Every task of the status gets the same `paused` and `closed`, so
/// this is [`sync`] for all of them at once: resume, then meet (closed) or reopen, then pause.
pub(crate) async fn sync_status_in_tx(
    tx: &mut Transaction<'_, Any>,
    workspace_id: Id,
    status_id: Id,
    paused: bool,
    closed: bool,
    now: TimestampMillis,
) -> Result<(), TaskError> {
    const IN_STATUS: &str = "task_id IN (SELECT tasks.id FROM tasks WHERE tasks.workspace_id = $2 AND tasks.status_id = $3)";
    const PAUSED_AT: &str =
        "(SELECT s.paused_at FROM task_sla_state s WHERE s.task_id = task_sla_timers.task_id)";
    let run = |sql: String| {
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(now.as_millis())
            .bind(workspace_id.to_string())
            .bind(status_id.to_string())
    };
    if !paused {
        // The open timers move by the paused time, then the pause ends.
        run(format!(
            "UPDATE task_sla_timers SET due_at = due_at + CASE WHEN $1 > {PAUSED_AT} THEN $1 - {PAUSED_AT} ELSE 0 END \
             WHERE met_at IS NULL AND {PAUSED_AT} IS NOT NULL AND {IN_STATUS}"
        ))
        .execute(&mut **tx)
        .await?;
        run(format!(
            "UPDATE task_sla_state SET paused_ms = paused_ms + CASE WHEN $1 > paused_at THEN $1 - paused_at ELSE 0 END, \
             paused_at = NULL WHERE paused_at IS NOT NULL AND {IN_STATUS}"
        ))
        .execute(&mut **tx)
        .await?;
    }
    if closed {
        // As `meet`: late when the reference (the pause start, else now) is after the due time.
        run(format!(
            "UPDATE task_sla_timers SET met_at = $1, breached_at = COALESCE(breached_at, \
             CASE WHEN COALESCE({PAUSED_AT}, $1) > due_at THEN $1 END) \
             WHERE met_at IS NULL AND {IN_STATUS}"
        ))
        .execute(&mut **tx)
        .await?;
    } else {
        // A reopen clears the resolution only; a first response stays.
        sqlx::query(
            "UPDATE task_sla_timers SET met_at = NULL WHERE timer = $1 AND met_at IS NOT NULL \
             AND task_id IN (SELECT tasks.id FROM tasks WHERE tasks.workspace_id = $2 AND tasks.status_id = $3)",
        )
        .bind(RESOLUTION)
        .bind(workspace_id.to_string())
        .bind(status_id.to_string())
        .execute(&mut **tx)
        .await?;
    }
    if paused {
        run(format!(
            "UPDATE task_sla_state SET paused_at = $1 WHERE paused_at IS NULL AND {IN_STATUS}"
        ))
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}

/// Meets the first-response timer when `author` (who wrote a comment with a non-empty body
/// themselves: not an import, not a service account) is a member who is not a guest and not
/// the task's requester.
pub(crate) async fn first_response_in_tx(
    tx: &mut Transaction<'_, Any>,
    task_id: Id,
    author_id: Id,
    author: &Actor,
    now: TimestampMillis,
) -> Result<(), TaskError> {
    if author.is_guest() {
        return Ok(());
    }
    let Some(row) = sqlx::query(
        "SELECT task_sla_timers.workspace_id, task_sla_timers.target_minutes, task_sla_timers.due_at, \
         task_sla_timers.warned_at, task_sla_timers.breached_at, tasks.creator_id, tasks.creator_service_account_id \
         FROM task_sla_timers JOIN tasks ON tasks.id = task_sla_timers.task_id \
         WHERE task_sla_timers.task_id = $1 AND task_sla_timers.timer = $2 AND task_sla_timers.met_at IS NULL",
    )
    .bind(task_id.to_string())
    .bind(FIRST_RESPONSE)
    .fetch_optional(&mut **tx)
    .await?
    else {
        return Ok(());
    };
    // A task a service account created has no requester among the members.
    let requester = row
        .get::<Option<String>, _>("creator_service_account_id")
        .is_none()
        .then(|| row.get::<String, _>("creator_id"));
    if requester.as_deref() == Some(author_id.to_string().as_str()) {
        return Ok(());
    }
    let before = TimerRow {
        timer: Timer::FirstResponse,
        target_minutes: row.get("target_minutes"),
        due_at: row.get("due_at"),
        met_at: None,
        warned_at: row.get("warned_at"),
        breached_at: row.get("breached_at"),
    };
    let paused_since: Option<i64> =
        sqlx::query_scalar("SELECT paused_at FROM task_sla_state WHERE task_id = $1")
            .bind(task_id.to_string())
            .fetch_optional(&mut **tx)
            .await?
            .flatten();
    let after = meet(before, now.as_millis(), paused_since);
    sqlx::query(
        "UPDATE task_sla_timers SET met_at = $1, breached_at = $2 \
         WHERE task_id = $3 AND timer = $4 AND met_at IS NULL",
    )
    .bind(after.met_at)
    .bind(after.breached_at)
    .bind(task_id.to_string())
    .bind(FIRST_RESPONSE)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// When the task got its first response, for a first-response timer that starts late.
async fn first_response_at(
    tx: &mut Transaction<'_, Any>,
    task_id: Id,
) -> Result<Option<i64>, TaskError> {
    Ok(sqlx::query_scalar::<_, Option<i64>>(
        "SELECT MIN(task_comments.created_at) FROM task_comments \
         JOIN tasks ON tasks.id = task_comments.task_id \
         JOIN memberships ON memberships.workspace_id = task_comments.workspace_id \
              AND memberships.user_id = task_comments.author_id \
         WHERE task_comments.task_id = $1 AND task_comments.author_service_account_id IS NULL \
         AND task_comments.external_id IS NULL AND trim(task_comments.body) <> '' \
         AND memberships.role <> $2 \
         AND (tasks.creator_service_account_id IS NOT NULL OR task_comments.author_id <> tasks.creator_id)",
    )
    .bind(task_id.to_string())
    .bind(WorkspaceRole::Guest.as_str())
    .fetch_one(&mut **tx)
    .await?)
}

// ---------------------------------------------------------------------------------------------
// The scan
// ---------------------------------------------------------------------------------------------

/// What one scan did.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SlaScanOutcome {
    pub warned: u64,
    pub breached: u64,
}

/// `sla.scan`: warns open timers at 80 % of their target and marks the breach at 100 %, with an
/// Inbox notification, a push message and the audit event (and webhook event)
/// `task.sla_warning` or `task.sla_breached`.
#[derive(Clone)]
pub struct SlaScanner {
    database: Database,
}

/// The open, unpaused, unbreached timers `t` of live tasks that are due for a breach at `$1`. It
/// repeats the condition of the partial index `task_sla_timers_open` on `due_at`.
const BREACH_SQL: &str = "t.met_at IS NULL AND t.breached_at IS NULL AND t.due_at <= $1";
/// The timers that are due for a warning at `$1`, through the partial expression index
/// `task_sla_timers_warn` (same condition and expression).
const WARN_SQL: &str = "t.met_at IS NULL AND t.breached_at IS NULL AND t.warned_at IS NULL \
     AND t.due_at - t.target_minutes * 12000 <= $1";

impl SlaScanner {
    #[must_use]
    pub fn new(database: Database) -> Self {
        Self { database }
    }

    /// Handles every timer that is due at `now`, in rounds of up to [`SCAN_BATCH`] breaches and
    /// as many warnings, with one transaction per workspace. Safe to run again: each warning and
    /// breach is claimed once. A workspace whose transaction meets a lock timeout is skipped for
    /// this scan (the next one, a minute later, retries it); the other workspaces go on.
    pub async fn scan(&self, now: TimestampMillis) -> Result<SlaScanOutcome, TaskError> {
        let mut outcome = SlaScanOutcome::default();
        let mut skipped: std::collections::BTreeSet<Id> = std::collections::BTreeSet::new();
        for _ in 0..SCAN_ROUNDS {
            let mut by_workspace: BTreeMap<Id, Vec<(Id, Timer)>> = BTreeMap::new();
            let mut full = false;
            for condition in [BREACH_SQL, WARN_SQL] {
                let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
                    "SELECT t.task_id, t.workspace_id, t.timer FROM task_sla_timers t \
                     JOIN tasks ON tasks.id = t.task_id JOIN projects ON projects.id = tasks.project_id \
                     WHERE {condition} AND tasks.deleted_at IS NULL AND projects.deleted_at IS NULL \
                     AND NOT EXISTS (SELECT 1 FROM task_sla_state s WHERE s.task_id = t.task_id AND s.paused_at IS NOT NULL) \
                     LIMIT {SCAN_BATCH}"
                )))
                .bind(now.as_millis())
                .fetch_all(self.database.pool())
                .await?;
                full |= rows.len() >= SCAN_BATCH as usize;
                for row in rows {
                    let Some(timer) = Timer::parse(&row.get::<String, _>("timer")) else {
                        continue;
                    };
                    let workspace_id = parse_id(row.get("workspace_id"))?;
                    if skipped.contains(&workspace_id) {
                        continue;
                    }
                    let entry = by_workspace.entry(workspace_id).or_default();
                    let item = (parse_id(row.get("task_id"))?, timer);
                    if !entry.contains(&item) {
                        entry.push(item);
                    }
                }
            }
            if by_workspace.is_empty() {
                break;
            }
            for (workspace_id, timers) in by_workspace {
                match self.scan_workspace(workspace_id, &timers, now).await {
                    Ok(done) => {
                        outcome.warned += done.warned;
                        outcome.breached += done.breached;
                    }
                    Err(error) if scan_error_is_transient(&error) => {
                        tracing::warn!(%workspace_id, error = %error, "SLA scan skips a busy workspace until the next round");
                        skipped.insert(workspace_id);
                    }
                    Err(error) => return Err(error),
                }
            }
            if !full {
                break;
            }
        }
        Ok(outcome)
    }

    async fn scan_workspace(
        &self,
        workspace_id: Id,
        timers: &[(Id, Timer)],
        now: TimestampMillis,
    ) -> Result<SlaScanOutcome, TaskError> {
        let mut outcome = SlaScanOutcome::default();
        let mut tx = self.database.workspace_transaction(workspace_id).await?;
        for &(task_id, timer) in timers {
            if let Some((kind, due_at)) = claim(&mut tx, task_id, timer, now).await? {
                notify_in_tx(&mut tx, workspace_id, task_id, timer, kind, due_at, now).await?;
                match kind {
                    Notice::Warning => outcome.warned += 1,
                    Notice::Breached => outcome.breached += 1,
                }
            }
        }
        tx.commit().await?;
        Ok(outcome)
    }
}

/// Whether a scan error should wait for the next round instead of failing loudly.
#[must_use]
pub fn scan_error_is_transient(error: &TaskError) -> bool {
    matches!(error, TaskError::Unavailable(error) if is_transient_lock_error(error))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Notice {
    Warning,
    Breached,
}

impl Notice {
    const fn kind(self) -> &'static str {
        match self {
            Self::Warning => "sla_warning",
            Self::Breached => "sla_breached",
        }
    }

    const fn action(self) -> &'static str {
        match self {
            Self::Warning => "task.sla_warning",
            Self::Breached => "task.sla_breached",
        }
    }
}

/// Marks the timer breached or warned when it still is due (another server or a task write may
/// have handled it since it was read). A breach without an earlier warning sends only the breach.
async fn claim(
    tx: &mut Transaction<'_, Any>,
    task_id: Id,
    timer: Timer,
    now: TimestampMillis,
) -> Result<Option<(Notice, i64)>, TaskError> {
    let paused = "NOT EXISTS (SELECT 1 FROM task_sla_state s WHERE s.task_id = $2 AND s.paused_at IS NOT NULL)";
    let breached: Option<i64> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "UPDATE task_sla_timers SET breached_at = $1, warned_at = COALESCE(warned_at, $1) \
         WHERE task_id = $2 AND timer = $3 AND met_at IS NULL AND breached_at IS NULL AND due_at <= $1 \
         AND {paused} RETURNING due_at"
    )))
    .bind(now.as_millis())
    .bind(task_id.to_string())
    .bind(timer.as_str())
    .fetch_optional(&mut **tx)
    .await?;
    if let Some(due_at) = breached {
        return Ok(Some((Notice::Breached, due_at)));
    }
    let warned: Option<i64> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "UPDATE task_sla_timers SET warned_at = $1 \
         WHERE task_id = $2 AND timer = $3 AND met_at IS NULL AND breached_at IS NULL AND warned_at IS NULL \
         AND due_at - target_minutes * 12000 <= $1 AND {paused} RETURNING due_at"
    )))
    .bind(now.as_millis())
    .bind(task_id.to_string())
    .bind(timer.as_str())
    .fetch_optional(&mut **tx)
    .await?;
    Ok(warned.map(|due_at| (Notice::Warning, due_at)))
}

/// The Inbox notifications and the audit event of one warning or breach. Recipients: the
/// assignees who see the task, or when there is none of them the workspace owners and admins.
/// Each notification names its recipient as the actor (no member did it), as import notices do.
async fn notify_in_tx(
    tx: &mut Transaction<'_, Any>,
    workspace_id: Id,
    task_id: Id,
    timer: Timer,
    notice: Notice,
    due_at: i64,
    now: TimestampMillis,
) -> Result<(), TaskError> {
    let assigned = sqlx::query_scalar::<_, String>(
        "SELECT task_assignees.user_id FROM task_assignees \
         JOIN memberships ON memberships.id = task_assignees.membership_id \
         WHERE task_assignees.task_id = $1 AND memberships.workspace_id = $2",
    )
    .bind(task_id.to_string())
    .bind(workspace_id.to_string())
    .fetch_all(&mut **tx)
    .await?;
    let mut recipients = Vec::new();
    for user_id in assigned {
        let id = parse_id(user_id.clone())?;
        let member: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM memberships JOIN users ON users.id = memberships.user_id \
             WHERE memberships.workspace_id = $1 AND memberships.user_id = $2 AND memberships.role <> $3 \
             AND users.suspended_at IS NULL",
        )
        .bind(workspace_id.to_string())
        .bind(&user_id)
        .bind(WorkspaceRole::Guest.as_str())
        .fetch_one(&mut **tx)
        .await?;
        if member == 1 && project_access::user_sees_task(&mut **tx, task_id, id).await? {
            recipients.push(user_id);
        }
    }
    // No assignee, or none who can be told (a guest, suspended, out of the project): the owners
    // and admins, who see every project.
    if recipients.is_empty() {
        recipients = sqlx::query_scalar::<_, String>(
            "SELECT memberships.user_id FROM memberships JOIN users ON users.id = memberships.user_id \
             WHERE memberships.workspace_id = $1 AND memberships.role IN ($2, $3) AND users.suspended_at IS NULL \
             ORDER BY memberships.user_id",
        )
        .bind(workspace_id.to_string())
        .bind(WorkspaceRole::Owner.as_str())
        .bind(WorkspaceRole::Admin.as_str())
        .fetch_all(&mut **tx)
        .await?;
    }
    for recipient in recipients {
        sqlx::query(
            "INSERT INTO notifications \
             (id, workspace_id, recipient_user_id, actor_user_id, kind, task_id, sla_timer, dedupe_key, created_at) \
             VALUES ($1, $2, $3, $3, $4, $5, $6, $7, $8) ON CONFLICT DO NOTHING",
        )
        .bind(Id::new_v7().to_string())
        .bind(workspace_id.to_string())
        .bind(&recipient)
        .bind(notice.kind())
        .bind(task_id.to_string())
        .bind(timer.as_str())
        .bind(format!(
            "{workspace_id}:{recipient}:{}:{task_id}:{}:{due_at}",
            notice.kind(),
            timer.as_str()
        ))
        .bind(now.as_millis())
        .execute(&mut **tx)
        .await?;
    }
    audit::record(
        tx,
        workspace_id,
        None,
        notice.action(),
        AuditOutcome::Success,
        "task",
        Some(task_id),
        SCAN_JOB,
        sla_metadata(timer, due_at),
        now,
    )
    .await?;
    Ok(())
}

fn sla_metadata(timer: Timer, due_at: i64) -> Value {
    json!({ "timer": timer.as_str(), "due_at": TimestampMillis::from_millis(due_at) })
}

#[cfg(test)]
mod tests {
    use super::*;

    const T0: i64 = 1_700_000_000_000;
    const MIN: i64 = MINUTE_MS;

    fn targets(first: Option<i64>, resolution: Option<i64>) -> Targets {
        Targets {
            first_response: first,
            resolution,
        }
    }

    fn timer(rows: &[TimerRow], timer: Timer) -> TimerRow {
        *rows.iter().find(|row| row.timer == timer).unwrap()
    }

    #[test]
    fn start_sets_due_times_from_the_targets() {
        let rows = start(T0, targets(Some(30), Some(240)));
        assert_eq!(rows.len(), 2);
        assert_eq!(timer(&rows, Timer::FirstResponse).due_at, T0 + 30 * MIN);
        assert_eq!(timer(&rows, Timer::Resolution).due_at, T0 + 240 * MIN);
        assert!(start(T0, targets(None, None)).is_empty());
        let only = start(T0, targets(None, Some(60)));
        assert_eq!(only.len(), 1);
        assert_eq!(only[0].timer, Timer::Resolution);
    }

    #[test]
    fn a_task_created_in_a_pausing_status_starts_paused() {
        let (state, rows) = sync(
            PauseState::default(),
            start(T0, targets(Some(30), None)),
            true,
            false,
            T0,
        );
        assert_eq!(state.paused_at, Some(T0));
        assert_eq!(timer_state(&rows[0], true), "paused");
    }

    #[test]
    fn a_pause_moves_open_due_times_but_not_met_ones() {
        let rows = start(T0, targets(Some(30), Some(240)));
        let rows = vec![meet(rows[0], T0 + 10 * MIN, None), rows[1]];
        let (state, rows) = sync(PauseState::default(), rows, true, false, T0 + 20 * MIN);
        assert_eq!(state.paused_at, Some(T0 + 20 * MIN));
        let (state, rows) = sync(state, rows, false, false, T0 + 50 * MIN);
        assert_eq!(
            state,
            PauseState {
                paused_at: None,
                paused_ms: 30 * MIN
            }
        );
        assert_eq!(timer(&rows, Timer::FirstResponse).due_at, T0 + 30 * MIN);
        assert_eq!(timer(&rows, Timer::Resolution).due_at, T0 + 270 * MIN);
        // A second pause adds up.
        let (state, rows) = sync(state, rows, true, false, T0 + 60 * MIN);
        let (state, rows) = sync(state, rows, false, false, T0 + 70 * MIN);
        assert_eq!(state.paused_ms, 40 * MIN);
        assert_eq!(timer(&rows, Timer::Resolution).due_at, T0 + 280 * MIN);
    }

    #[test]
    fn closing_meets_the_resolution_and_reopening_clears_it() {
        let rows = start(T0, targets(Some(30), Some(240)));
        let (state, rows) = sync(PauseState::default(), rows, false, true, T0 + 60 * MIN);
        let resolution = timer(&rows, Timer::Resolution);
        assert_eq!(resolution.met_at, Some(T0 + 60 * MIN));
        assert_eq!(resolution.breached_at, None);
        assert_eq!(timer_state(&resolution, false), "met");
        // The resolution also ends the open first response: late here (60 > 30 minutes).
        let first = timer(&rows, Timer::FirstResponse);
        assert_eq!(first.met_at, Some(T0 + 60 * MIN));
        assert_eq!(first.breached_at, Some(T0 + 60 * MIN));
        let (_, rows) = sync(state, rows, false, false, T0 + 70 * MIN);
        let resolution = timer(&rows, Timer::Resolution);
        assert_eq!(resolution.met_at, None);
        assert_eq!(resolution.due_at, T0 + 240 * MIN);
        assert_eq!(timer_state(&resolution, false), "running");
        // A reopen keeps the first response.
        assert_eq!(
            timer(&rows, Timer::FirstResponse).met_at,
            Some(T0 + 60 * MIN)
        );
    }

    #[test]
    fn a_meet_during_a_pause_counts_the_pause() {
        let row = start(T0, targets(Some(30), None))[0];
        // Paused at 20 minutes, met at 50: the effective due time is 60, so it is on time.
        let met = meet(row, T0 + 50 * MIN, Some(T0 + 20 * MIN));
        assert_eq!(met.breached_at, None);
        assert_eq!(timer_state(&met, true), "met");
        // A pause that began after the due time does not save it.
        let late = meet(row, T0 + 50 * MIN, Some(T0 + 40 * MIN));
        assert_eq!(late.breached_at, Some(T0 + 50 * MIN));
    }

    #[test]
    fn closing_into_a_pausing_status_counts_the_running_pause() {
        let rows = start(T0, targets(None, Some(60)));
        let (state, rows) = sync(PauseState::default(), rows, true, false, T0 + 30 * MIN);
        // Closed (and still paused) at 100 minutes: paused since 30, so on time.
        let (state, rows) = sync(state, rows, true, true, T0 + 100 * MIN);
        assert_eq!(state.paused_at, Some(T0 + 30 * MIN));
        let resolution = timer(&rows, Timer::Resolution);
        assert_eq!(resolution.met_at, Some(T0 + 100 * MIN));
        assert_eq!(resolution.breached_at, None);
    }

    #[test]
    fn a_late_meet_is_a_breach() {
        let row = start(T0, targets(Some(30), None))[0];
        let late = meet(row, T0 + 31 * MIN, None);
        assert_eq!(late.breached_at, Some(T0 + 31 * MIN));
        assert_eq!(timer_state(&late, false), "breached");
        let on_time = meet(row, T0 + 30 * MIN, None);
        assert_eq!(on_time.breached_at, None);
        assert_eq!(timer_state(&on_time, false), "met");
        // A met timer keeps its first met time.
        assert_eq!(
            meet(on_time, T0 + 90 * MIN, None).met_at,
            Some(T0 + 30 * MIN)
        );
    }

    #[test]
    fn a_priority_change_recomputes_open_timers() {
        let state = PauseState {
            paused_at: None,
            paused_ms: 5 * MIN,
        };
        let mut rows = start(T0, targets(Some(30), Some(240)));
        rows[0] = meet(rows[0], T0 + 10 * MIN, None);
        rows[1].warned_at = Some(T0 + 200 * MIN);
        rows[1].breached_at = Some(T0 + 250 * MIN);
        let next = recompute(T0, state, &rows, targets(Some(15), Some(60)), None, None);
        // The met first response does not move.
        assert_eq!(timer(&next, Timer::FirstResponse), rows[0]);
        let resolution = timer(&next, Timer::Resolution);
        assert_eq!(resolution.target_minutes, 60);
        assert_eq!(resolution.due_at, T0 + 65 * MIN);
        assert_eq!(resolution.warned_at, None);
        assert_eq!(resolution.breached_at, Some(T0 + 250 * MIN));
    }

    #[test]
    fn recompute_removes_timers_without_a_target_and_starts_new_ones() {
        let rows = start(T0, targets(None, Some(240)));
        let next = recompute(
            T0,
            PauseState::default(),
            &rows,
            targets(Some(30), None),
            Some(T0 + 5 * MIN),
            None,
        );
        assert_eq!(next.len(), 1);
        let first = timer(&next, Timer::FirstResponse);
        assert_eq!(first.due_at, T0 + 30 * MIN);
        // A response that already exists meets the new timer.
        assert_eq!(first.met_at, Some(T0 + 5 * MIN));
        assert!(
            recompute(
                T0,
                PauseState::default(),
                &rows,
                Targets::default(),
                None,
                None
            )
            .is_empty()
        );
    }

    #[test]
    fn states_follow_the_spec_order() {
        let mut row = start(T0, targets(Some(30), None))[0];
        assert_eq!(timer_state(&row, false), "running");
        row.warned_at = Some(T0 + 24 * MIN);
        assert_eq!(row.warns_at(), T0 + 24 * MIN);
        assert_eq!(timer_state(&row, false), "at_risk");
        assert_eq!(timer_state(&row, true), "paused");
        row.breached_at = Some(T0 + 30 * MIN);
        assert_eq!(timer_state(&row, true), "breached");
        assert_eq!(
            timer_state(&meet(row, T0 + 40 * MIN, None), false),
            "breached"
        );
    }

    #[test]
    fn view_is_none_without_timers() {
        assert!(view(false, &[]).is_none());
        let sla = view(true, &start(T0, targets(None, Some(60)))).unwrap();
        assert!(sla.paused);
        assert!(sla.first_response.is_none());
        assert_eq!(sla.resolution.unwrap().state, "paused");
    }

    #[test]
    fn policies_are_checked_and_ordered() {
        let target = |priority: &str, first: Option<i64>, resolution: Option<i64>| SlaTarget {
            priority: priority.to_owned(),
            first_response_minutes: first,
            resolution_minutes: resolution,
        };
        let valid = valid_targets(vec![
            target("low", None, Some(2_880)),
            target("urgent", Some(15), Some(240)),
            target("medium", None, None),
        ])
        .unwrap();
        assert_eq!(
            valid
                .iter()
                .map(|t| t.priority.as_str())
                .collect::<Vec<_>>(),
            ["urgent", "low"]
        );
        assert!(valid_targets(vec![target("none", Some(1), None)]).is_err());
        assert!(valid_targets(vec![target("high", Some(0), None)]).is_err());
        assert!(
            valid_targets(vec![
                target("high", Some(1), None),
                target("high", None, Some(2))
            ])
            .is_err()
        );
        assert!(valid_targets(vec![target("high", Some(MAX_TARGET_MINUTES + 1), None)]).is_err());
    }
}
