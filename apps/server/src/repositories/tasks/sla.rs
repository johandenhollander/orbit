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
//!
//! A priority's targets may count business hours: the project's [`Calendar`] (weekly open
//! intervals in a time zone, minus closed days). Each timer keeps the flag it started with and
//! does its arithmetic through a [`Clock`]; the 24/7 clock is the identity, so one code path
//! serves both.

pub mod calendar;

use std::collections::{BTreeMap, BTreeSet, HashMap};

use orbit_domain::{Actor, WorkspaceRole};
use orbit_platform::{Database, Id, Row, SqlBuilder, TimestampMillis, is_transient_lock_error};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{Any, Transaction};
use utoipa::ToSchema;

pub use self::calendar::{Calendar, CalendarError, Clock};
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

/// The targets of one priority, in minutes; `None` means no timer. `business_hours`: the
/// timers count the open hours of the project's calendar.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Targets {
    pub first_response: Option<i64>,
    pub resolution: Option<i64>,
    pub business_hours: bool,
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
    /// The timer counts business hours (copied from the target when it started).
    pub business_hours: bool,
    /// When the warning is due: 80 % of the target has passed, in the timer's clock.
    pub warn_at: i64,
}

impl TimerRow {
    fn new(timer: Timer, target_minutes: i64, due_at: i64, business_hours: bool) -> Self {
        Self {
            timer,
            target_minutes,
            due_at,
            met_at: None,
            warned_at: None,
            breached_at: None,
            business_hours,
            warn_at: due_at,
        }
    }

    /// The clock the timer counts in, with the project's calendar.
    #[must_use]
    pub fn clock(self, calendar: Option<&Calendar>) -> Clock<'_> {
        Clock::of(self.business_hours, calendar)
    }

    /// Sets `due_at` and the `warn_at` that follows from it.
    fn due(mut self, due_at: i64, calendar: Option<&Calendar>) -> Self {
        self.due_at = due_at;
        self.warn_at = warn_at(
            self.due_at,
            self.target_minutes,
            Clock::of(self.business_hours, calendar),
        );
        self
    }
}

/// The 80 % point of a timer due at `due_at`: a fifth of the target before it, in `clock`.
#[must_use]
pub fn warn_at(due_at: i64, target_minutes: i64, clock: Clock<'_>) -> i64 {
    clock.sub(due_at, minutes_ms(target_minutes) / 5)
}

/// A task's pause state: since when it is paused, and the paused time before that, in wall-clock
/// time and in business hours (the project's calendar at each resume; wall-clock time without a
/// calendar).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PauseState {
    pub paused_at: Option<i64>,
    pub paused_ms: i64,
    pub paused_business_ms: i64,
}

const fn minutes_ms(minutes: i64) -> i64 {
    minutes.saturating_mul(MINUTE_MS)
}

/// The timers of a new task: one for each target, due `created_at + target` in the target's
/// clock (business hours start at the next opening). A task created in a pausing or closed
/// status gets the rest from [`sync`].
#[must_use]
pub fn start(created_at: i64, targets: Targets, calendar: Option<&Calendar>) -> Vec<TimerRow> {
    let clock = Clock::of(targets.business_hours, calendar);
    Timer::ALL
        .into_iter()
        .filter_map(|timer| {
            targets.of(timer).map(|target| {
                TimerRow::new(timer, target, 0, targets.business_hours)
                    .due(clock.add(created_at, minutes_ms(target)), calendar)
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
/// `paused_ms` (and its business hours in the project's `calendar` to `paused_business_ms`) and
/// moves the due time of every open timer by the paused time in the timer's clock. Closing meets
/// the resolution timer, and the first-response timer when it is still open (a resolved task needs
/// no first response). Reopening clears the resolution's met time (its due time stays, a breach
/// stays); a first response is never cleared.
#[must_use]
pub fn sync(
    mut state: PauseState,
    mut timers: Vec<TimerRow>,
    paused: bool,
    closed: bool,
    now: i64,
    calendar: Option<&Calendar>,
) -> (PauseState, Vec<TimerRow>) {
    if let Some(since) = state.paused_at
        && !paused
    {
        let paused_for = Clock::Wall.between(since, now);
        let paused_business = Clock::of(true, calendar).between(since, now);
        state.paused_ms = state.paused_ms.saturating_add(paused_for);
        state.paused_business_ms = state.paused_business_ms.saturating_add(paused_business);
        state.paused_at = None;
        for row in timers.iter_mut().filter(|row| row.met_at.is_none()) {
            let clock = row.clock(calendar);
            let shift = match clock {
                Clock::Wall => paused_for,
                Clock::Business(_) => paused_business,
            };
            *row = row.due(clock.add(row.due_at, shift), calendar);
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
/// and project. A timer that is not met yet takes the new target's clock and is due
/// `created_at + new target + paused_ms` (24/7), or `created_at + new target +
/// paused_business_ms` in business hours of the project's `calendar`; it may warn again, and a
/// breach stays. A met timer does not move. A timer without a new target is removed; a new one
/// starts, met at once when its condition already holds (`first_response_at`, `resolved_at`).
#[must_use]
pub fn recompute(
    created_at: i64,
    state: PauseState,
    timers: &[TimerRow],
    targets: Targets,
    first_response_at: Option<i64>,
    resolved_at: Option<i64>,
    calendar: Option<&Calendar>,
) -> Vec<TimerRow> {
    let business = targets.business_hours;
    let due = |target: i64| match Clock::of(business, calendar) {
        Clock::Wall => created_at
            .saturating_add(minutes_ms(target))
            .saturating_add(state.paused_ms),
        clock => clock.add(
            created_at,
            minutes_ms(target).saturating_add(state.paused_business_ms),
        ),
    };
    Timer::ALL
        .into_iter()
        .filter_map(|timer| {
            let target = targets.of(timer)?;
            Some(match timers.iter().find(|row| row.timer == timer) {
                Some(row) if row.met_at.is_some() => *row,
                Some(row) => TimerRow {
                    target_minutes: target,
                    warned_at: None,
                    business_hours: business,
                    ..*row
                }
                .due(due(target), calendar),
                None => {
                    let row = TimerRow::new(timer, target, 0, business).due(due(target), calendar);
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
    /// The deadline: the creation time plus the target and the time spent in pausing statuses,
    /// counted in business hours when `business_hours` is true.
    #[schema(value_type = String, format = DateTime)]
    pub due_at: TimestampMillis,
    /// The timer counts only the open hours of the project's calendar (it took the flag of its
    /// priority's target when it started, or at its last priority change or move).
    pub business_hours: bool,
    /// When 80 % of the target has passed (in business hours for a business-hours timer): the
    /// timer is `at_risk` from then on.
    #[schema(value_type = String, format = DateTime)]
    pub warn_at: TimestampMillis,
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
                business_hours: row.business_hours,
                warn_at: TimestampMillis::from_millis(row.warn_at),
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
             'breached_at', task_sla_timers.breached_at, 'business_hours', task_sla_timers.business_hours, \
             'warn_at', task_sla_timers.warn_at{close} FROM task_sla_timers \
             WHERE task_sla_timers.task_id = tasks.id AND task_sla_timers.timer = '{name}') AS sla_{name}_json"
        )
    };
    format!(
        "{}, {}, (SELECT task_sla_state.paused_at FROM task_sla_state WHERE task_sla_state.task_id = tasks.id) AS sla_paused_at",
        timer(FIRST_RESPONSE),
        timer(RESOLUTION)
    )
}

/// A task's SLA state for filtering, worst first: `breached` (an unmet timer is breached, or
/// unpaused and past its due time), `at_risk` (an unmet unpaused timer is warned or past its 80 %
/// point), `paused` (the task is paused with an unmet timer), `running` (other unmet timers),
/// `met` (every timer met on time), `met_late` (every timer met, at least one breached) and
/// `none` (no timers).
pub const TASK_STATES: [&str; 7] = [
    "breached", "at_risk", "paused", "running", "met", "met_late", "none",
];

/// The task SLA state ([`TASK_STATES`]) of the outer `tasks` row at `now`: a few lookups on the
/// timers' primary key (`task_id`, `timer`) and the state's (`task_id`). Never NULL.
pub(crate) fn push_task_state(query: &mut SqlBuilder, now: i64) {
    const TIMERS: &str = "SELECT 1 FROM task_sla_timers x WHERE x.task_id = tasks.id";
    const PAUSED: &str = "EXISTS (SELECT 1 FROM task_sla_state s WHERE s.task_id = tasks.id AND s.paused_at IS NOT NULL)";
    query
        .push("(CASE WHEN NOT EXISTS (")
        .push(TIMERS)
        .push(") THEN 'none' WHEN EXISTS (")
        .push(TIMERS)
        .push(" AND x.met_at IS NULL AND (x.breached_at IS NOT NULL OR (x.due_at <= ")
        .push_bind(now)
        .push(" AND NOT ")
        .push(PAUSED)
        .push("))) THEN 'breached' WHEN EXISTS (")
        .push(TIMERS)
        .push(" AND x.met_at IS NULL) THEN (CASE WHEN ")
        .push(PAUSED)
        .push(" THEN 'paused' WHEN EXISTS (")
        .push(TIMERS)
        .push(" AND x.met_at IS NULL AND (x.warned_at IS NOT NULL OR x.warn_at <= ")
        .push_bind(now)
        .push(")) THEN 'at_risk' ELSE 'running' END) WHEN EXISTS (")
        .push(TIMERS)
        .push(" AND x.breached_at IS NOT NULL) THEN 'met_late' ELSE 'met' END)");
}

/// The `sla_due` sort key of the outer `tasks` row at `now`: the earliest due time of its unmet
/// timers, a paused task's extended by the running pause (`due_at + now - paused_at`); NULL
/// when no timer is open.
pub(crate) fn push_due_key(query: &mut SqlBuilder, now: i64) {
    query
        .push("(SELECT MIN(CASE WHEN s.paused_at IS NOT NULL AND ")
        .push_bind(now)
        .push(" > s.paused_at THEN x.due_at + (")
        .push_bind(now)
        .push(
            " - s.paused_at) ELSE x.due_at END) FROM task_sla_timers x \
               LEFT JOIN task_sla_state s ON s.task_id = x.task_id \
               WHERE x.task_id = tasks.id AND x.met_at IS NULL)",
        );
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
        business_hours: i64,
        warn_at: i64,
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
                business_hours: stored.business_hours != 0,
                warn_at: stored.warn_at,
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
    /// The priority's timers count only the open hours of `calendar`, which must then be set.
    /// Default: false (24/7).
    #[serde(default)]
    #[schema(default = false)]
    pub business_hours: bool,
}

/// One open interval of a weekday, in the calendar's time zone.
#[derive(Clone, Debug, Deserialize, Serialize, ToSchema)]
#[schema(as = ProjectSlaInterval)]
#[serde(deny_unknown_fields)]
pub struct SlaInterval {
    /// The ISO weekday: 1 is Monday, 7 is Sunday.
    #[schema(minimum = 1, maximum = 7)]
    pub day: u8,
    /// `HH:MM`, `00:00` to `23:59`.
    #[schema(example = "09:00")]
    pub start: String,
    /// `HH:MM` after `start` on the same day; `24:00` is the end of the day.
    #[schema(example = "17:00")]
    pub end: String,
}

/// A project's business hours: when the timers of business-hours targets run.
#[derive(Clone, Debug, Deserialize, Serialize, ToSchema)]
#[schema(as = ProjectSlaCalendar)]
#[serde(deny_unknown_fields)]
pub struct SlaCalendar {
    /// An IANA time zone, such as `Europe/Amsterdam`.
    #[schema(example = "Europe/Amsterdam")]
    pub timezone: String,
    /// The open intervals of the week: at least one, at most 4 a day, without overlap. The
    /// response orders them by day and start.
    pub schedule: Vec<SlaInterval>,
    /// Closed days (`YYYY-MM-DD`, whole days in `timezone`), at most 400. The response sorts
    /// them and drops duplicates.
    #[serde(default)]
    pub holidays: Vec<String>,
}

impl SlaCalendar {
    /// The calendar for the arithmetic; the name of the bad part when it is invalid.
    pub fn calendar(&self) -> Result<Calendar, CalendarError> {
        let schedule: Vec<(u8, &str, &str)> = self
            .schedule
            .iter()
            .map(|interval| (interval.day, interval.start.as_str(), interval.end.as_str()))
            .collect();
        let holidays: Vec<&str> = self.holidays.iter().map(String::as_str).collect();
        Calendar::new(&self.timezone, &schedule, &holidays)
    }

    /// Ordered intervals and sorted, distinct closed days.
    fn normalized(mut self) -> Self {
        self.schedule
            .sort_by(|a, b| (a.day, &a.start).cmp(&(b.day, &b.start)));
        let holidays: BTreeSet<String> = self.holidays.into_iter().collect();
        self.holidays = holidays.into_iter().collect();
        self
    }
}

/// A project's SLA policy. An empty list means the project has no SLA.
#[derive(Clone, Debug, Deserialize, Serialize, ToSchema)]
#[schema(as = ProjectSla)]
#[serde(deny_unknown_fields)]
pub struct ProjectSla {
    /// The priorities with a target, most urgent first. A priority without a target is left out.
    pub targets: Vec<SlaTarget>,
    /// The business hours of targets with `business_hours`; `null` (or absent) for none.
    #[serde(default)]
    #[schema(required = true)]
    pub calendar: Option<SlaCalendar>,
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

/// Checks a whole policy: [`valid_targets`], a valid calendar, and a calendar for every target
/// that counts business hours.
fn valid_policy(policy: ProjectSla) -> Result<ProjectSla, TaskError> {
    let targets = valid_targets(policy.targets)?;
    let calendar = match policy.calendar {
        Some(calendar) => {
            calendar.calendar().map_err(|error| TaskError::Invalid {
                field: match error {
                    CalendarError::Timezone => "calendar.timezone",
                    CalendarError::Schedule => "calendar.schedule",
                    CalendarError::Holidays => "calendar.holidays",
                },
            })?;
            Some(calendar.normalized())
        }
        None => None,
    };
    if calendar.is_none() && targets.iter().any(|target| target.business_hours) {
        return Err(TaskError::Invalid {
            field: "business_hours",
        });
    }
    Ok(ProjectSla { targets, calendar })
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

    /// Replaces the project's SLA policy and calendar; an empty list removes the policy. The new
    /// targets and calendar apply to tasks created afterwards and to an open task at its next
    /// priority change or move (a resume uses the calendar at that moment).
    pub async fn set_project_sla(
        &self,
        workspace_id: Id,
        project_id: Id,
        actor_id: Id,
        policy_in: ProjectSla,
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
        let ProjectSla { targets, calendar } = valid_policy(policy_in)?;
        let calendar_json = calendar
            .as_ref()
            .map(|calendar| {
                Ok::<_, TaskError>((
                    serde_json::to_string(&calendar.schedule)
                        .map_err(|_| TaskError::Invalid { field: "calendar" })?,
                    serde_json::to_string(&calendar.holidays)
                        .map_err(|_| TaskError::Invalid { field: "calendar" })?,
                ))
            })
            .transpose()?;
        let mut tx = self.database.workspace_transaction(workspace_id).await?;
        require_manager_tx(&mut tx, workspace_id, project_id, actor_id).await?;
        sqlx::query("DELETE FROM project_sla_targets WHERE project_id = $1 AND workspace_id = $2")
            .bind(project_id.to_string())
            .bind(workspace_id.to_string())
            .execute(&mut *tx)
            .await?;
        for target in &targets {
            sqlx::query(
                "INSERT INTO project_sla_targets (project_id, workspace_id, priority, first_response_minutes, resolution_minutes, business_hours) \
                 VALUES ($1, $2, $3, $4, $5, $6)",
            )
            .bind(project_id.to_string())
            .bind(workspace_id.to_string())
            .bind(&target.priority)
            .bind(target.first_response_minutes)
            .bind(target.resolution_minutes)
            .bind(i64::from(target.business_hours))
            .execute(&mut *tx)
            .await?;
        }
        match (&calendar, calendar_json) {
            (Some(calendar), Some((schedule, holidays))) => {
                sqlx::query(
                    "INSERT INTO project_sla_calendars (project_id, workspace_id, timezone, schedule_json, holidays_json) \
                     VALUES ($1, $2, $3, $4, $5) ON CONFLICT (project_id) DO UPDATE SET \
                     timezone = excluded.timezone, schedule_json = excluded.schedule_json, \
                     holidays_json = excluded.holidays_json",
                )
                .bind(project_id.to_string())
                .bind(workspace_id.to_string())
                .bind(&calendar.timezone)
                .bind(schedule)
                .bind(holidays)
                .execute(&mut *tx)
                .await?;
            }
            _ => {
                sqlx::query(
                    "DELETE FROM project_sla_calendars WHERE project_id = $1 AND workspace_id = $2",
                )
                .bind(project_id.to_string())
                .bind(workspace_id.to_string())
                .execute(&mut *tx)
                .await?;
            }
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
        "SELECT priority, first_response_minutes, resolution_minutes, business_hours FROM project_sla_targets \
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
            business_hours: row.get::<i64, _>("business_hours") != 0,
        })
        .collect();
    targets.sort_by_key(|t| PRIORITIES.iter().position(|p| *p == t.priority));
    let calendar = stored_calendar(connection, project_id).await?;
    Ok(ProjectSla { targets, calendar })
}

/// The project's stored calendar, as the API shows it.
async fn stored_calendar(
    connection: &mut sqlx::AnyConnection,
    project_id: Id,
) -> Result<Option<SlaCalendar>, TaskError> {
    let Some(row) = sqlx::query(
        "SELECT timezone, schedule_json, holidays_json FROM project_sla_calendars WHERE project_id = $1",
    )
    .bind(project_id.to_string())
    .fetch_optional(&mut *connection)
    .await?
    else {
        return Ok(None);
    };
    let schedule: Option<Vec<SlaInterval>> =
        serde_json::from_str(&row.get::<String, _>("schedule_json")).ok();
    let holidays: Option<Vec<String>> =
        serde_json::from_str(&row.get::<String, _>("holidays_json")).ok();
    let calendar = schedule
        .zip(holidays)
        .map(|(schedule, holidays)| SlaCalendar {
            timezone: row.get("timezone"),
            schedule,
            holidays,
        });
    if calendar.is_none() {
        tracing::warn!(%project_id, "stored SLA calendar JSON does not parse; the project shows no calendar");
    }
    Ok(calendar)
}

/// The project's calendar for the arithmetic; `None` without one (or with one that no longer
/// parses, such as a time zone that left the database: its timers then count 24/7).
pub(crate) async fn calendar_of(
    connection: &mut sqlx::AnyConnection,
    project_id: Id,
) -> Result<Option<Calendar>, TaskError> {
    let Some(stored) = stored_calendar(connection, project_id).await? else {
        return Ok(None);
    };
    match stored.calendar() {
        Ok(calendar) => Ok(Some(calendar)),
        Err(error) => {
            tracing::warn!(%project_id, ?error, "SLA calendar no longer parses; its business-hours timers count 24/7");
            Ok(None)
        }
    }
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
        "SELECT first_response_minutes, resolution_minutes, business_hours FROM project_sla_targets \
         WHERE project_id = $1 AND priority = $2",
    )
    .bind(project_id.to_string())
    .bind(priority)
    .fetch_optional(&mut **tx)
    .await?
    .map(|row| Targets {
        first_response: row.get("first_response_minutes"),
        resolution: row.get("resolution_minutes"),
        business_hours: row.get::<i64, _>("business_hours") != 0,
    })
    .unwrap_or_default())
}

/// The stored state and timers of a task; `None` when it has no SLA state.
async fn load(
    tx: &mut Transaction<'_, Any>,
    task_id: Id,
) -> Result<(Option<PauseState>, Vec<TimerRow>), TaskError> {
    let state = sqlx::query(
        "SELECT paused_at, paused_ms, paused_business_ms FROM task_sla_state WHERE task_id = $1",
    )
    .bind(task_id.to_string())
    .fetch_optional(&mut **tx)
    .await?
    .map(|row| PauseState {
        paused_at: row.get("paused_at"),
        paused_ms: row.get("paused_ms"),
        paused_business_ms: row.get("paused_business_ms"),
    });
    let mut timers = Vec::new();
    for row in sqlx::query(
        "SELECT timer, target_minutes, due_at, met_at, warned_at, breached_at, business_hours, warn_at \
         FROM task_sla_timers WHERE task_id = $1",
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
            business_hours: row.get::<i64, _>("business_hours") != 0,
            warn_at: row.get("warn_at"),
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
            "INSERT INTO task_sla_state (task_id, workspace_id, paused_at, paused_ms, paused_business_ms) \
             VALUES ($1, $2, $3, $4, $5) ON CONFLICT (task_id) DO UPDATE SET paused_at = excluded.paused_at, \
             paused_ms = excluded.paused_ms, paused_business_ms = excluded.paused_business_ms",
        )
        .bind(task_id.to_string())
        .bind(workspace_id.to_string())
        .bind(state.paused_at)
        .bind(state.paused_ms)
        .bind(state.paused_business_ms)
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
            "INSERT INTO task_sla_timers (task_id, workspace_id, timer, target_minutes, due_at, met_at, warned_at, \
             breached_at, business_hours, warn_at) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10) \
             ON CONFLICT (task_id, timer) DO UPDATE SET target_minutes = excluded.target_minutes, \
             due_at = excluded.due_at, met_at = excluded.met_at, warned_at = excluded.warned_at, \
             breached_at = excluded.breached_at, business_hours = excluded.business_hours, \
             warn_at = excluded.warn_at",
        )
        .bind(task_id.to_string())
        .bind(workspace_id.to_string())
        .bind(row.timer.as_str())
        .bind(row.target_minutes)
        .bind(row.due_at)
        .bind(row.met_at)
        .bind(row.warned_at)
        .bind(row.breached_at)
        .bind(i64::from(row.business_hours))
        .bind(row.warn_at)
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
    if targets.first_response.is_none() && targets.resolution.is_none() {
        return Ok(());
    }
    let calendar = if targets.business_hours {
        calendar_of(tx, facts.project_id).await?
    } else {
        None
    };
    let timers = start(facts.created_at, targets, calendar.as_ref());
    let (state, timers) = sync(
        PauseState::default(),
        timers,
        facts.paused,
        facts.closed,
        now.as_millis(),
        calendar.as_ref(),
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
    let targets = if recompute_timers {
        Some(targets_of(tx, facts.project_id, &facts.priority).await?)
    } else {
        None
    };
    // The calendar is needed only to resume (the business pause) or to recompute business timers.
    let resumes = current.paused_at.is_some() && !facts.paused;
    let calendar = if resumes || targets.is_some_and(|targets| targets.business_hours) {
        calendar_of(tx, facts.project_id).await?
    } else {
        None
    };
    if let Some(targets) = targets {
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
            calendar.as_ref(),
        );
        // An import moves or removes the timers a task has, but starts none.
        if !may_start {
            next.retain(|row| timers.iter().any(|old| old.timer == row.timer));
        }
    }
    // A task that gets its first timers now starts paused when its status pauses.
    let (next_state, next) = sync(
        current,
        next,
        facts.paused,
        facts.closed,
        now,
        calendar.as_ref(),
    );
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

/// Rows that one multi-row statement writes.
const WRITE_BATCH: usize = 200;

/// Follows a change of a status's category or pause flag in every task of the status, with
/// set-based and multi-row statements: the caller holds the global write lock (`update_status`),
/// and a status can hold thousands of tasks. Every task of the status gets the same `paused` and
/// `closed`, so this is [`sync`] for all of them at once: resume, then meet (closed) or reopen,
/// then pause. A resume moves 24/7 timers in SQL; business-hours timers need the calendar, so
/// their new due times are computed here (one calendar walk for all pauses) and written in
/// batches of [`WRITE_BATCH`] rows.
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
        let project_id: Option<String> =
            sqlx::query_scalar("SELECT project_id FROM task_statuses WHERE id = $1")
                .bind(status_id.to_string())
                .fetch_optional(&mut **tx)
                .await?;
        let calendar = match project_id {
            Some(project_id) => calendar_of(tx, parse_id(project_id)?).await?,
            None => None,
        };
        // The open 24/7 timers move by the paused time (every timer, without a calendar).
        let shift = format!("CASE WHEN $1 > {PAUSED_AT} THEN $1 - {PAUSED_AT} ELSE 0 END");
        let wall_only = if calendar.is_some() {
            " AND business_hours = 0"
        } else {
            ""
        };
        run(format!(
            "UPDATE task_sla_timers SET due_at = due_at + {shift}, warn_at = warn_at + {shift} \
             WHERE met_at IS NULL AND {PAUSED_AT} IS NOT NULL{wall_only} AND {IN_STATUS}"
        ))
        .execute(&mut **tx)
        .await?;
        if let Some(calendar) = &calendar {
            resume_business_in_tx(tx, workspace_id, status_id, calendar, now.as_millis()).await?;
        }
        // Then the pause ends. Without a calendar, the business pause is the wall-clock pause.
        let business = if calendar.is_some() {
            "paused_business_ms"
        } else {
            "paused_business_ms + CASE WHEN $1 > paused_at THEN $1 - paused_at ELSE 0 END"
        };
        run(format!(
            "UPDATE task_sla_state SET paused_ms = paused_ms + CASE WHEN $1 > paused_at THEN $1 - paused_at ELSE 0 END, \
             paused_business_ms = {business}, paused_at = NULL WHERE paused_at IS NOT NULL AND {IN_STATUS}"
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

/// The business-hours part of a status-wide resume (before the pauses end): adds each paused
/// task's pause, in business hours of `calendar`, to its `paused_business_ms` and to the due
/// times of its open business-hours timers.
async fn resume_business_in_tx(
    tx: &mut Transaction<'_, Any>,
    workspace_id: Id,
    status_id: Id,
    calendar: &Calendar,
    now: i64,
) -> Result<(), TaskError> {
    const IN_STATUS: &str =
        "IN (SELECT tasks.id FROM tasks WHERE tasks.workspace_id = $1 AND tasks.status_id = $2)";
    let pauses: Vec<(String, i64)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT task_id, paused_at FROM task_sla_state WHERE paused_at IS NOT NULL AND task_id {IN_STATUS}"
    )))
    .bind(workspace_id.to_string())
    .bind(status_id.to_string())
    .fetch_all(&mut **tx)
    .await?;
    if pauses.is_empty() {
        return Ok(());
    }
    // The business time from each pause start to now, walking each stretch of the calendar once:
    // from the latest start back to the earliest, each start adds the stretch to the next one.
    let clock = Clock::Business(calendar);
    let starts: BTreeSet<i64> = pauses.iter().map(|(_, at)| *at).collect();
    let mut business: HashMap<i64, i64> = HashMap::with_capacity(starts.len());
    let (mut total, mut next) = (0_i64, now);
    for &start in starts.iter().rev() {
        total = total.saturating_add(clock.between(start, next));
        business.insert(start, total);
        next = next.min(start);
    }
    let timers: Vec<(String, String, i64, i64, i64)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT t.task_id, t.timer, t.due_at, t.target_minutes, s.paused_at FROM task_sla_timers t \
         JOIN task_sla_state s ON s.task_id = t.task_id \
         WHERE t.met_at IS NULL AND t.business_hours = 1 AND s.paused_at IS NOT NULL AND t.task_id {IN_STATUS}"
    )))
    .bind(workspace_id.to_string())
    .bind(status_id.to_string())
    .fetch_all(&mut **tx)
    .await?;
    // Many timers share a due time and a pause start (tasks created and paused together): each
    // (due time, shift) and each (new due time, target) is walked once.
    let mut moved: HashMap<(i64, i64), i64> = HashMap::new();
    let mut warns: HashMap<(i64, i64), i64> = HashMap::new();
    for chunk in timers.chunks(WRITE_BATCH) {
        let mut query = SqlBuilder::new(
            "UPDATE task_sla_timers SET due_at = v.column3, warn_at = v.column4 FROM (VALUES ",
        );
        for (index, (task_id, timer, due_at, target_minutes, paused_at)) in chunk.iter().enumerate()
        {
            let shift = business.get(paused_at).copied().unwrap_or(0);
            let due = *moved
                .entry((*due_at, shift))
                .or_insert_with(|| clock.add(*due_at, shift));
            let warn = *warns
                .entry((due, *target_minutes))
                .or_insert_with(|| warn_at(due, *target_minutes, clock));
            if index > 0 {
                query.push(", ");
            }
            query
                .push("(")
                .push_bind(task_id.clone())
                .push(", ")
                .push_bind(timer.clone())
                .push(", ")
                .push_bind(due)
                .push(", ")
                .push_bind(warn)
                .push(")");
        }
        query.push(
            ") AS v WHERE task_sla_timers.task_id = v.column1 AND task_sla_timers.timer = v.column2",
        );
        query.build().execute(&mut **tx).await?;
    }
    for chunk in pauses.chunks(WRITE_BATCH) {
        let mut query = SqlBuilder::new(
            "UPDATE task_sla_state SET paused_business_ms = paused_business_ms + v.column2 FROM (VALUES ",
        );
        for (index, (task_id, paused_at)) in chunk.iter().enumerate() {
            if index > 0 {
                query.push(", ");
            }
            query
                .push("(")
                .push_bind(task_id.clone())
                .push(", ")
                .push_bind(business.get(paused_at).copied().unwrap_or(0))
                .push(")");
        }
        query.push(") AS v WHERE task_sla_state.task_id = v.column1");
        query.build().execute(&mut **tx).await?;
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
         task_sla_timers.warned_at, task_sla_timers.breached_at, task_sla_timers.business_hours, \
         task_sla_timers.warn_at, tasks.creator_id, tasks.creator_service_account_id \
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
        business_hours: row.get::<i64, _>("business_hours") != 0,
        warn_at: row.get("warn_at"),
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
/// The timers that are due for a warning at `$1`, through the partial index
/// `task_sla_timers_warn` on `warn_at` (same condition).
const WARN_SQL: &str = "t.met_at IS NULL AND t.breached_at IS NULL AND t.warned_at IS NULL \
     AND t.warn_at <= $1";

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
         AND warn_at <= $1 AND {paused} RETURNING due_at"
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
            business_hours: false,
        }
    }

    fn timer(rows: &[TimerRow], timer: Timer) -> TimerRow {
        *rows.iter().find(|row| row.timer == timer).unwrap()
    }

    #[test]
    fn start_sets_due_times_from_the_targets() {
        let rows = start(T0, targets(Some(30), Some(240)), None);
        assert_eq!(rows.len(), 2);
        assert_eq!(timer(&rows, Timer::FirstResponse).due_at, T0 + 30 * MIN);
        assert_eq!(timer(&rows, Timer::Resolution).due_at, T0 + 240 * MIN);
        assert!(start(T0, targets(None, None), None).is_empty());
        let only = start(T0, targets(None, Some(60)), None);
        assert_eq!(only.len(), 1);
        assert_eq!(only[0].timer, Timer::Resolution);
    }

    #[test]
    fn a_task_created_in_a_pausing_status_starts_paused() {
        let (state, rows) = sync(
            PauseState::default(),
            start(T0, targets(Some(30), None), None),
            true,
            false,
            T0,
            None,
        );
        assert_eq!(state.paused_at, Some(T0));
        assert_eq!(timer_state(&rows[0], true), "paused");
    }

    #[test]
    fn a_pause_moves_open_due_times_but_not_met_ones() {
        let rows = start(T0, targets(Some(30), Some(240)), None);
        let rows = vec![meet(rows[0], T0 + 10 * MIN, None), rows[1]];
        let (state, rows) = sync(
            PauseState::default(),
            rows,
            true,
            false,
            T0 + 20 * MIN,
            None,
        );
        assert_eq!(state.paused_at, Some(T0 + 20 * MIN));
        let (state, rows) = sync(state, rows, false, false, T0 + 50 * MIN, None);
        assert_eq!(
            state,
            PauseState {
                paused_at: None,
                paused_ms: 30 * MIN,
                paused_business_ms: 30 * MIN,
            }
        );
        assert_eq!(timer(&rows, Timer::FirstResponse).due_at, T0 + 30 * MIN);
        assert_eq!(timer(&rows, Timer::Resolution).due_at, T0 + 270 * MIN);
        // A second pause adds up.
        let (state, rows) = sync(state, rows, true, false, T0 + 60 * MIN, None);
        let (state, rows) = sync(state, rows, false, false, T0 + 70 * MIN, None);
        assert_eq!(state.paused_ms, 40 * MIN);
        assert_eq!(timer(&rows, Timer::Resolution).due_at, T0 + 280 * MIN);
    }

    #[test]
    fn closing_meets_the_resolution_and_reopening_clears_it() {
        let rows = start(T0, targets(Some(30), Some(240)), None);
        let (state, rows) = sync(
            PauseState::default(),
            rows,
            false,
            true,
            T0 + 60 * MIN,
            None,
        );
        let resolution = timer(&rows, Timer::Resolution);
        assert_eq!(resolution.met_at, Some(T0 + 60 * MIN));
        assert_eq!(resolution.breached_at, None);
        assert_eq!(timer_state(&resolution, false), "met");
        // The resolution also ends the open first response: late here (60 > 30 minutes).
        let first = timer(&rows, Timer::FirstResponse);
        assert_eq!(first.met_at, Some(T0 + 60 * MIN));
        assert_eq!(first.breached_at, Some(T0 + 60 * MIN));
        let (_, rows) = sync(state, rows, false, false, T0 + 70 * MIN, None);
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
        let row = start(T0, targets(Some(30), None), None)[0];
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
        let rows = start(T0, targets(None, Some(60)), None);
        let (state, rows) = sync(
            PauseState::default(),
            rows,
            true,
            false,
            T0 + 30 * MIN,
            None,
        );
        // Closed (and still paused) at 100 minutes: paused since 30, so on time.
        let (state, rows) = sync(state, rows, true, true, T0 + 100 * MIN, None);
        assert_eq!(state.paused_at, Some(T0 + 30 * MIN));
        let resolution = timer(&rows, Timer::Resolution);
        assert_eq!(resolution.met_at, Some(T0 + 100 * MIN));
        assert_eq!(resolution.breached_at, None);
    }

    #[test]
    fn a_late_meet_is_a_breach() {
        let row = start(T0, targets(Some(30), None), None)[0];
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
            paused_business_ms: 0,
        };
        let mut rows = start(T0, targets(Some(30), Some(240)), None);
        rows[0] = meet(rows[0], T0 + 10 * MIN, None);
        rows[1].warned_at = Some(T0 + 200 * MIN);
        rows[1].breached_at = Some(T0 + 250 * MIN);
        let next = recompute(
            T0,
            state,
            &rows,
            targets(Some(15), Some(60)),
            None,
            None,
            None,
        );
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
        let rows = start(T0, targets(None, Some(240)), None);
        let next = recompute(
            T0,
            PauseState::default(),
            &rows,
            targets(Some(30), None),
            Some(T0 + 5 * MIN),
            None,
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
                None,
                None
            )
            .is_empty()
        );
    }

    #[test]
    fn states_follow_the_spec_order() {
        let mut row = start(T0, targets(Some(30), None), None)[0];
        assert_eq!(timer_state(&row, false), "running");
        row.warned_at = Some(T0 + 24 * MIN);
        assert_eq!(row.warn_at, T0 + 24 * MIN);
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
        let sla = view(true, &start(T0, targets(None, Some(60)), None)).unwrap();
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
            business_hours: false,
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

    /// Monday to Friday 09:00-17:00 in Amsterdam, Christmas closed.
    fn office() -> Calendar {
        let schedule: Vec<(u8, &str, &str)> = (1..=5).map(|day| (day, "09:00", "17:00")).collect();
        Calendar::new("Europe/Amsterdam", &schedule, &["2026-12-25"]).unwrap()
    }

    fn local(text: &str) -> i64 {
        let datetime: jiff::civil::DateTime = text.parse().unwrap();
        jiff::tz::TimeZone::get("Europe/Amsterdam")
            .unwrap()
            .to_timestamp(datetime)
            .unwrap()
            .as_millisecond()
    }

    fn business(first: Option<i64>, resolution: Option<i64>) -> Targets {
        Targets {
            first_response: first,
            resolution,
            business_hours: true,
        }
    }

    #[test]
    fn business_hours_timers_start_at_the_next_opening() {
        let calendar = office();
        // Friday 18:00: the clock starts on Monday 09:00.
        let created = local("2026-12-11T18:00");
        let rows = start(created, business(Some(60), Some(600)), Some(&calendar));
        let first = timer(&rows, Timer::FirstResponse);
        assert!(first.business_hours);
        assert_eq!(first.due_at, local("2026-12-14T10:00"));
        // 80 % of 60 minutes: 48 minutes of open time, 12 before the due time.
        assert_eq!(first.warn_at, local("2026-12-14T09:48"));
        // 10 hours: Monday 8 hours, Tuesday 2.
        let resolution = timer(&rows, Timer::Resolution);
        assert_eq!(resolution.due_at, local("2026-12-15T11:00"));
        // 80 % point: 2 hours of open time before, Monday 17:00.
        assert_eq!(resolution.warn_at, local("2026-12-15T09:00"));
        // Without a calendar a business-hours target counts 24/7.
        let rows = start(created, business(Some(60), None), None);
        assert_eq!(rows[0].due_at, created + 60 * MIN);
        assert_eq!(rows[0].warn_at, created + 48 * MIN);
    }

    #[test]
    fn wall_clock_timers_warn_at_80_percent() {
        let rows = start(T0, targets(Some(30), Some(240)), Some(&office()));
        assert!(!rows[0].business_hours);
        assert_eq!(timer(&rows, Timer::FirstResponse).warn_at, T0 + 24 * MIN);
        assert_eq!(timer(&rows, Timer::Resolution).warn_at, T0 + 192 * MIN);
    }

    #[test]
    fn a_business_pause_moves_due_times_by_its_open_time() {
        let calendar = office();
        let created = local("2026-12-14T09:00");
        let rows = start(created, business(Some(60), Some(600)), Some(&calendar));
        let wall = start(created, targets(None, Some(600)), Some(&calendar));
        // Paused Monday 16:00 to Tuesday 10:00: one hour Monday, one hour Tuesday open.
        let paused = sync(
            PauseState::default(),
            rows,
            true,
            false,
            local("2026-12-14T16:00"),
            Some(&calendar),
        );
        let (state, rows) = sync(
            paused.0,
            paused.1,
            false,
            false,
            local("2026-12-15T10:00"),
            Some(&calendar),
        );
        assert_eq!(state.paused_ms, 18 * 60 * MIN);
        assert_eq!(state.paused_business_ms, 2 * 60 * MIN);
        // The first response (due Monday 10:00) moves by 2 open hours: Monday 12:00.
        let first = timer(&rows, Timer::FirstResponse);
        assert_eq!(first.due_at, local("2026-12-14T12:00"));
        assert_eq!(first.warn_at, local("2026-12-14T11:48"));
        // The resolution (due Tuesday 11:00) moves to Tuesday 13:00.
        assert_eq!(
            timer(&rows, Timer::Resolution).due_at,
            local("2026-12-15T13:00")
        );
        // A 24/7 timer in the same project moves by the wall-clock pause.
        let paused = sync(
            PauseState::default(),
            wall,
            true,
            false,
            local("2026-12-14T16:00"),
            Some(&calendar),
        );
        let (_, wall) = sync(
            paused.0,
            paused.1,
            false,
            false,
            local("2026-12-15T10:00"),
            Some(&calendar),
        );
        assert_eq!(wall[0].due_at, created + 600 * MIN + 18 * 60 * MIN);
        assert_eq!(wall[0].warn_at, wall[0].due_at - 120 * MIN);
        // A recompute gives the same due times: created + target + the business pause.
        let again = recompute(
            created,
            state,
            &rows,
            business(Some(60), Some(600)),
            None,
            None,
            Some(&calendar),
        );
        assert_eq!(
            timer(&again, Timer::Resolution).due_at,
            local("2026-12-15T13:00")
        );
        assert_eq!(
            timer(&again, Timer::FirstResponse).due_at,
            local("2026-12-14T12:00")
        );
    }

    #[test]
    fn a_priority_change_takes_the_new_target_s_clock() {
        let calendar = office();
        let created = local("2026-12-24T16:00");
        let rows = start(created, targets(None, Some(120)), Some(&calendar));
        assert_eq!(rows[0].due_at, created + 120 * MIN);
        // To a business-hours priority: 1 hour on the 24th, then the 25th (closed) and the
        // weekend, Monday 28th 10:00.
        let next = recompute(
            created,
            PauseState::default(),
            &rows,
            business(None, Some(120)),
            None,
            None,
            Some(&calendar),
        );
        assert!(next[0].business_hours);
        assert_eq!(next[0].due_at, local("2026-12-28T10:00"));
        // And back to 24/7.
        let back = recompute(
            created,
            PauseState::default(),
            &next,
            targets(None, Some(120)),
            None,
            None,
            Some(&calendar),
        );
        assert!(!back[0].business_hours);
        assert_eq!(back[0].due_at, created + 120 * MIN);
    }

    #[test]
    fn calendars_are_part_of_the_policy() {
        let interval = |day: u8, start: &str, end: &str| SlaInterval {
            day,
            start: start.to_owned(),
            end: end.to_owned(),
        };
        let target = SlaTarget {
            priority: "high".to_owned(),
            first_response_minutes: Some(60),
            resolution_minutes: None,
            business_hours: true,
        };
        let calendar = SlaCalendar {
            timezone: "Europe/Amsterdam".to_owned(),
            schedule: vec![
                interval(2, "09:00", "17:00"),
                interval(1, "13:00", "17:00"),
                interval(1, "09:00", "12:00"),
            ],
            holidays: vec![
                "2026-12-26".to_owned(),
                "2026-12-25".to_owned(),
                "2026-12-25".to_owned(),
            ],
        };
        let valid = valid_policy(ProjectSla {
            targets: vec![target.clone()],
            calendar: Some(calendar.clone()),
        })
        .unwrap();
        let normalized = valid.calendar.unwrap();
        assert_eq!(
            normalized
                .schedule
                .iter()
                .map(|i| (i.day, i.start.as_str()))
                .collect::<Vec<_>>(),
            [(1, "09:00"), (1, "13:00"), (2, "09:00")]
        );
        assert_eq!(normalized.holidays, ["2026-12-25", "2026-12-26"]);
        let field = |policy: ProjectSla| match valid_policy(policy) {
            Err(TaskError::Invalid { field }) => field,
            other => panic!("{other:?}"),
        };
        assert_eq!(
            field(ProjectSla {
                targets: vec![target.clone()],
                calendar: None
            }),
            "business_hours"
        );
        let mut bad = calendar.clone();
        bad.timezone = "Europe/Atlantis".to_owned();
        assert_eq!(
            field(ProjectSla {
                targets: vec![],
                calendar: Some(bad)
            }),
            "calendar.timezone"
        );
        let mut bad = calendar.clone();
        bad.schedule.push(interval(1, "11:00", "14:00"));
        assert_eq!(
            field(ProjectSla {
                targets: vec![],
                calendar: Some(bad)
            }),
            "calendar.schedule"
        );
        let mut bad = calendar;
        bad.holidays.push("2026-02-30".to_owned());
        assert_eq!(
            field(ProjectSla {
                targets: vec![],
                calendar: Some(bad)
            }),
            "calendar.holidays"
        );
    }
}
