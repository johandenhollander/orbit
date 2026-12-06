# SLA targets and response-time timers for tasks

Date: 2026-12-05. Status: design and first implementation. Issue: #203.

## Why

Teams that do support under a contract must answer and solve requests within agreed times, for example a first
response within 15 or 30 minutes and an urgent incident solved within 4 hours. They must see a deadline coming
before it passes, and they report the results per client. Orbit tasks have priorities and due dates, but no notion
of these targets. This spec adds them per project.

## Scope of the first version

In:

1. An SLA policy per project: for each priority (`urgent`, `high`, `medium`, `low`) an optional first-response
   target and an optional resolution target, in minutes.
2. A status flag `pauses_sla` ("waiting on customer"). While a task is in such a status, its open timers stand
   still.
3. Timers on each task of a project with a policy: due times, the moment each target was met, and warning and
   breach markers.
4. A background scan that warns before a breach and marks the breach: an Inbox notification, a push message, and
   the webhook events `task.sla_warning` and `task.sla_breached`.
5. The timers on the task in the web API, the public REST API, webhook payloads and the workspace export.
6. Web: an SLA settings page per project, the pause flag in the status editor, the timers in task detail, a chip in
   list and board rows, the Inbox copy. Mobile: the timers in task detail, the chip in list rows, the Inbox copy.
7. Business hours: a calendar per project (time zone, weekly open intervals, closed days), and per priority a flag
   that makes its timers count only open time. See [Business hours](#business-hours).
8. An SLA filter (`sla` is one of `breached`, `at_risk`, …) and an ordering by the earliest open deadline
   (`sla_due`) on task lists: the web query, saved views, the public API and MCP. See
   [Filter and sort](#filter-and-sort).

Out (later):

- A requester without an account (#204). The first version treats the task creator as the requester.
- SLA settings on mobile: mobile has no project settings editors for statuses and the project yet.

## Definitions

| Term | Meaning |
| --- | --- |
| Policy | The rows of `project_sla_targets` of one project. A project without rows has no SLA. |
| Target | Minutes for one timer and one priority. `NULL` means no target for that timer. |
| Timer | `first_response` or `resolution` on one task. |
| Requester | The task's creator (`tasks.creator_id`). A task that a service account created has no requester. |
| First response | The first comment with a non-empty body on the task by a workspace member who is not a guest and not the requester. Comments written by an import or by a service account do not count. |
| Resolution | The task enters a status of category `completed`, `cancelled` or `duplicate` (the same rule as the `completed_at` trigger, which counts `duplicate` as done). |
| Paused | The task's status has `pauses_sla = 1`. |
| Calendar | A project's business hours: an IANA time zone, weekly open intervals and closed days. |
| Clock | How a timer counts time: 24/7 (every millisecond) or business hours (only the calendar's open time). |

## Rules

**Start.** When a task is created in a project with a policy and has a priority with a target, each timer with a
target starts. Its due time is `created_at + target` in the timer's clock (see [Business hours](#business-hours)):
the timer copies the `business_hours` flag of its priority's target. A task with priority `none` has no timers.

**Pause.** When a task enters a pausing status, `paused_at` is set. When it leaves it, the paused time is added to
`paused_ms`, its business time (the open time of the project's calendar between `paused_at` and the resume, or the
wall-clock time without a calendar) to `paused_business_ms`, and every timer that is not met yet moves: a 24/7 timer
by the paused time, a business-hours timer by the business time (`due_at = add(due_at, business time)`). A met timer
is never moved. A task created in a pausing status starts paused.

**Met.** A timer is met at the first moment its condition holds: the first response, or the resolution. The met
time is kept. A resolution also meets a first-response timer that is still open (as "time to first response" in
Jira Service Management stops on resolution), on time or late by the same rule. When a task is reopened (it leaves
`completed`, `cancelled` or `duplicate`), the resolution timer runs again with its old due time (plus pauses); its
met time is cleared. A first response is never cleared.

**Priority change, project move.** The due time of every timer that is not met yet is recomputed with the new
target and its clock (the timer takes the new target's `business_hours` flag): `created_at + new target +
paused_ms` for 24/7, `add(created_at, new target + paused_business_ms)` in the new project's calendar for business
hours. A timer whose new target is `NULL` is removed, met or not. A timer that did
not exist yet starts; it is met at once when its condition already holds (an earlier first response, or a closed
task, met at `completed_at`). A task without timers that gets its first ones starts paused when its status pauses. The warning marker of a recomputed timer is cleared, so a new warning can come. A breach marker stays:
a breach is a fact for reporting.

**Policy change.** New targets and a new calendar apply to tasks created afterwards, and to an open task at its next
priority change or project move. Existing due times do not move by themselves, also not when the calendar changes.
This keeps reported due times stable. A resume moves a business-hours timer with the calendar of that moment.

**Warning.** A timer that is not met, not paused and not warned gets a warning when 80 % of its target has passed:
`now >= warn_at`. `warn_at = sub(due_at, target / 5)` in the timer's clock (for 24/7: `due_at - target / 5`); it is
stored and set again whenever `due_at` changes.

**Breach.** A timer that is not met, not paused and not breached is breached when `now >= due_at`. A breach that the
scan finds before any warning also sets `warned_at` and sends only the breach. A timer that is met after its due
time is also breached (the scan may not have run yet); its breach is recorded when it is met, without a
notification. While the task is paused, the stored `due_at` does not include the running pause: the effective due
time is `due_at + (met_at - paused_at)`, so a timer met during a pause is late only when the pause began after
`due_at`. A task closed into a status that also pauses keeps its pause, and the same rule applies. The rule holds
for both clocks: the remaining time of a timer paused before its due time is never negative.

**State** of a timer, as the API shows it:

| State | When |
| --- | --- |
| `met` | `met_at` is set and `breached_at` is empty (met on time, pauses counted) |
| `breached` | `breached_at` is set, met or not |
| `paused` | the task is paused and the timer is not met |
| `at_risk` | `warned_at` is set |
| `running` | otherwise |

## Business hours

A project's SLA policy may have one calendar:

- `timezone`: an IANA name (`Europe/Amsterdam`), known to the bundled tz database (`jiff`).
- `schedule`: open intervals `{ day, start, end }`. `day` is the ISO weekday (1 Monday … 7 Sunday); `start` and
  `end` are local `HH:MM`, `start < end` on the same day (no interval over midnight; `end` may be `24:00`). At
  least one interval in the week, at most 4 a day, and no overlap on a day (touching is allowed). The response
  orders them by day and start.
- `holidays`: up to 400 closed days `YYYY-MM-DD` (1970–2200), whole days in `timezone`. The response sorts them and
  drops duplicates.

Each target row (per priority) has `business_hours` (0/1, default 0). `business_hours = 1` needs a calendar; a `PUT`
without one is refused (`business_hours`). Typical: `urgent` 24/7, the other priorities business hours.

The arithmetic is a pure module (`repositories/tasks/sla/calendar.rs`) on epoch milliseconds, with a `Clock` that is
either 24/7 (the identity: plain addition) or business hours of a calendar, so one code path serves both:

- `add(start, d)`: the moment `d` of open time after `start`. A start outside the open hours waits for the next
  opening; a duration that ends exactly at a closing returns the closing. `add(add(s, a), b) = add(s, a + b)`.
- `sub(due, d)`: the moment `d` of open time before `due` (used for `warn_at`).
- `between(a, b)`: the open time in `[a, b)`, zero when `b <= a`.

The walk goes day by day through local dates: for each date that is not a holiday it takes that weekday's intervals
and converts the local start and end to instants in the time zone. Local opening times stay the same across DST
changes (an office day is 09:00–17:00 local in winter and summer); a local time that a DST change skips moves
forward (jiff's "compatible" rule), so an interval in the skipped hour shrinks; a local time that a fall-back change
repeats takes its first, earlier occurrence (the same rule). A walk looks at most 20 years of
days; a duration the calendar cannot cover in that horizon ends past it, so every loop is bounded. Times are in
milliseconds, so the 80 % point of a target that is not a multiple of 5 minutes is exact.

A business-hours timer of a project without a calendar (for example, the calendar was removed after the timer
started) counts 24/7. A time zone that the tz database no longer knows makes the calendar unreadable; its timers then
count 24/7 too.

A status-wide resume (the pause flag of a status turned off) moves 24/7 timers in SQL. Business-hours timers need the
calendar: one query reads the paused tasks of the status, the business time of every distinct pause start is
computed in one walk over the calendar (from the latest start back to the earliest, each stretch once), and the new
`due_at`, `warn_at` and `paused_business_ms` are written with multi-row `UPDATE … FROM (VALUES …)` statements of up
to 200 rows. All tasks of a status are in one project, so one calendar serves them all. The calendar caches the
converted intervals of each date it walked (bounded), and the resume memoizes each (due time, shift) and (due time,
target), so many timers paused together cost one walk; 250 tasks paused for 60 days resume well within a second.

## Filter and sort

**Task SLA state.** For filtering, each task has one state, the worst that applies, at the request time `now`:

| State | When |
| --- | --- |
| `breached` | an unmet timer has `breached_at`, or the task is not paused and an unmet timer has `due_at <= now` |
| `at_risk` | the task is not paused and an unmet timer has `warned_at`, or `warn_at <= now` |
| `paused` | the task is paused and has an unmet timer |
| `running` | the task has another unmet timer |
| `met` | every timer is met and none is breached |
| `met_late` | every timer is met and at least one is breached |
| `none` | the task has no timers |

Unlike the timer `state` in task records (which follows the scan's markers), the filter also counts a due time or
80 % point that passed before the scan ran.

**Filter.** A condition `{ "field": "sla", "operator": "is" | "is_not", "value": ["breached", "at_risk"] }` in the
filter tree (`POST /tasks/query`, saved views, view-backed lists): `is` matches any of the values, `is_not` none of
them. Validation names the bad value's path, like the other enum filters. The SQL is a `CASE` over a few correlated
lookups on the primary keys of `task_sla_timers` (`task_id`, `timer`) and `task_sla_state` (`task_id`), with `now`
bound as a parameter; it is portable and never NULL, so `NOT IN` is safe.

**Order.** `order_by: "sla_due"` (display options of views and `POST /tasks/query`; `sort=sla_due` in
`GET /tasks`, the public API and MCP) sorts by the earliest `due_at` of the task's unmet timers, a paused task's
extended by the running pause (`due_at + (now - paused_at)`). Tasks without an unmet timer (no timers, or all met)
come last in both directions; ties break by task id in the same direction, as the other orderings. The key depends
on `now`, so the cursor keeps the `now` of the first page and later pages use it.

For a business-hours timer, the `sla_due` key extends a running pause in wall-clock time, not in business hours: an
approximation that keeps the key a plain SQL expression (the exact due time is set when the pause ends). A cursor
also keeps the first page's `now` for the `sla` filter, so a filter and the sort agree across pages.

**Cost.** The `sla` filter and the `sla_due` order are computed per task from the timers (correlated lookups, no
index on the state itself): a list that filters or sorts by SLA evaluates them for every task the other conditions
leave in the workspace (its project scope, filter and `show_completed`). That is a known cost, fine for the task
counts of a support project; a stored per-task state would be the next step if it is not.

**Public API.** `GET …/tasks?sla=breached,at_risk` (comma-separated, any of) and `sort=sla_due` (`order=asc` for the
most urgent first; `desc` is the default as for the other sorts). **MCP** `list_tasks` takes `sla` (an array of
states), `sort` and `order` with the public API's values.

## Data

```sql
CREATE TABLE project_sla_targets (
  project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
  workspace_id TEXT NOT NULL,
  priority TEXT NOT NULL CHECK (priority IN ('urgent', 'high', 'medium', 'low')),
  first_response_minutes BIGINT CHECK (first_response_minutes > 0),
  resolution_minutes BIGINT CHECK (resolution_minutes > 0),
  business_hours BIGINT NOT NULL DEFAULT 0 CHECK (business_hours IN (0, 1)),
  PRIMARY KEY (project_id, priority)
);

CREATE TABLE project_sla_calendars (
  project_id TEXT PRIMARY KEY REFERENCES projects(id) ON DELETE CASCADE,
  workspace_id TEXT NOT NULL,
  timezone TEXT NOT NULL,
  schedule_json TEXT NOT NULL,  -- [{"day": 1, "start": "09:00", "end": "17:00"}, …], normalized
  holidays_json TEXT NOT NULL   -- ["2026-12-25", …], sorted
);

ALTER TABLE task_statuses ADD COLUMN pauses_sla BIGINT NOT NULL DEFAULT 0 CHECK (pauses_sla IN (0, 1));

CREATE TABLE task_sla_timers (
  task_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
  workspace_id TEXT NOT NULL,
  timer TEXT NOT NULL CHECK (timer IN ('first_response', 'resolution')),
  target_minutes BIGINT NOT NULL,
  due_at BIGINT NOT NULL,
  met_at BIGINT,
  warned_at BIGINT,
  breached_at BIGINT,
  business_hours BIGINT NOT NULL DEFAULT 0 CHECK (business_hours IN (0, 1)),
  warn_at BIGINT NOT NULL,
  PRIMARY KEY (task_id, timer)
);

CREATE TABLE task_sla_state (
  task_id TEXT PRIMARY KEY REFERENCES tasks(id) ON DELETE CASCADE,
  workspace_id TEXT NOT NULL,
  paused_at BIGINT,
  paused_ms BIGINT NOT NULL DEFAULT 0,
  paused_business_ms BIGINT NOT NULL DEFAULT 0
);
```

Times are milliseconds since the epoch, as elsewhere. The scan reads the timers that can still breach through a
partial index on `(due_at)` where `met_at IS NULL AND breached_at IS NULL`, and those that can still warn through a
partial index on `(warn_at)` where also `warned_at IS NULL`, with two queries that repeat these conditions.

A change of a status's category or pause flag updates the timers of all tasks in that status with a few set-based
statements inside the status update's transaction (it holds the global write lock, so no per-task loop); the
business-hours part of a resume uses multi-row statements of 200 rows (see [Business hours](#business-hours)).

Notification kinds `sla_warning` and `sla_breached` join the task group of the `notifications` checks. The
recipient is also the actor, as for import notices. A new column `notifications.sla_timer` (`first_response` or
`resolution`, set exactly for these kinds) names the timer, so the Inbox can say which one; `NotificationRecord`
and the public `PublicNotification` show it as `sla_timer`. The dedupe key is
`{workspace}:{recipient}:{kind}:{task}:{timer}:{due_at}`, so a recomputed due time can notify again.

The new tables also reference `workspaces(id) ON DELETE CASCADE`. A target is 1 to 527,040 minutes (366 days).
Replacing a policy writes the audit event `project.sla_updated`.

## API

Web API (session, `can_manage_project` for writes):

- `GET /api/v1/workspaces/{ws}/projects/{project}/sla` →

  ```json
  {
    "targets": [
      { "priority": "urgent", "first_response_minutes": 15, "resolution_minutes": 240, "business_hours": false },
      { "priority": "high", "first_response_minutes": 60, "resolution_minutes": 960, "business_hours": true }
    ],
    "calendar": {
      "timezone": "Europe/Amsterdam",
      "schedule": [{ "day": 1, "start": "09:00", "end": "17:00" }],
      "holidays": ["2026-12-25"]
    }
  }
  ```

  `calendar` is `null` without business hours.
- `PUT …/sla` with the same body replaces the policy and the calendar. An empty list removes the policy; a `null`
  or absent `calendar` removes the calendar. `business_hours` defaults to `false` and `holidays` to `[]`. A refused
  body is a 422 naming the field: `priority`, `targets`, `business_hours` (business hours without a calendar),
  `calendar.timezone`, `calendar.schedule` or `calendar.holidays`. The audit event `project.sla_updated` keeps
  `{ "targets": … }`.
- Status create and update bodies take `pauses_sla: bool`; `StatusRecord` has it.

Public API: the same `GET` and `PUT` under `/api/public/v1/…/projects/{project}/sla` with `tasks:read` and
`tasks:write`.

Task records (web API, public API, webhook payloads, workspace export, MCP task tools) get:

```json
"sla": {
  "paused": false,
  "first_response": { "target_minutes": 30, "due_at": "…", "business_hours": false, "warn_at": "…", "met_at": null, "breached_at": null, "state": "at_risk" },
  "resolution": { "target_minutes": 240, "due_at": "…", "business_hours": true, "warn_at": "…", "met_at": null, "breached_at": null, "state": "running" }
}
```

`sla` is `null` for a task without timers; a timer without a target is `null`. `warn_at` is the 80 % point in the
timer's clock, so a client can show "at risk soon" without the calendar.

Task lists: the filter field `sla` and the ordering `sla_due` ([Filter and sort](#filter-and-sort)).

## Notifications and webhooks

The scan runs every minute (`sla.scan`, one at a time). For each warned or breached timer it writes, in one
workspace transaction:

- an Inbox notification `sla_warning` or `sla_breached` for each assignee who sees the task (an active member who
  is not a guest); when there is no such assignee, for the workspace owners and admins;
- the audit event `task.sla_warning` or `task.sla_breached` with `{ "timer": …, "due_at": … }`. The audit event
  feeds the activity of the task and the webhook events of the same name.

A workspace whose transaction hits a lock timeout is skipped for that scan and retried a minute later; the other
workspaces go on.

Push messages follow the notifications, under the "Assigned to you" preference: "First response due soon",
"Resolution overdue" and so on, with the task title as the body.

## Reporting

A report per client reads, for the tasks of a period, each timer's `target_minutes`, `due_at`, `met_at` and
`breached_at` from the public API or the workspace export. Met within target: `met_at` set and `breached_at`
empty.

## Tests

The timer arithmetic is a pure function with unit tests. Integration tests (SQLite and Postgres) cover:

1. A task in a project with a policy gets due times; priority `none` gets none.
2. The first comment by the requester does not meet the first response; one by another member does.
3. Pause and resume move due times by the paused time; a met timer does not move.
4. Completing meets the resolution timer; reopening clears it.
5. A priority change recomputes due times and clears the warning; a breach stays.
6. The scan warns at 80 %, breaches at 100 %, each once, with notifications, audit events and webhook deliveries.
7. `GET`/`PUT …/sla` permissions; the status flag round trip; the export carries `sla`.

Tests 1-7 are in `apps/server/tests/sla_api.rs`, except the export, which uses the export harness in
`workspace_export_api.rs` (`tasks_carry_their_sla_timers_in_the_export`). `sla_api.rs` also checks that imports
start no timers (also not through a priority change by the import credential), that guest and service-account
comments are no first response, timers met during a pause, a status change over 250 tasks, the scan skipping
trashed tasks, a move to a project without a policy, and the owner fallback. The migration on a populated
`notifications` table is tested in `crates/platform/tests/database.rs` (SQLite; Postgres only alters the table).

Business hours and the filter and sort add: the calendar arithmetic as unit tests in `sla/calendar.rs` (open hours,
starts outside hours, weekends, holidays, several intervals a day, DST in Europe/Amsterdam both ways, add/sub/between
agreeing, bounded walks, validation) and the timer rules in `sla.rs` (start at the next opening, `warn_at`, a
business pause, a priority change between clocks, policy validation); integration tests in `sla_api.rs` for due
times of a task created outside hours past closed days and a holiday, a recompute across Christmas and a weekend in
Amsterdam, the scan warning at `warn_at`, pause and resume in business time (task and status-wide), `PUT`
validation (web and public API), every filter value, and the `sla_due` order with cursors (web query, `GET /tasks`
and the public API). `task_filter.rs` checks that views keep the `sla` filter and the `sla_due` order.

Tasks the Discord integration creates also call the timer start (their priority is `none` today, so no timers).
