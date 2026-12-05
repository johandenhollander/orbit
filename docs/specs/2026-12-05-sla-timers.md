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

Out (later):

- Business hours and holidays. The first version counts wall-clock time.
- A filter or sort "SLA at risk / breached" (needs new server filter fields).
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

## Rules

**Start.** When a task is created in a project with a policy and has a priority with a target, each timer with a
target starts. Its due time is `created_at + target`. A task with priority `none` has no timers.

**Pause.** When a task enters a pausing status, `paused_at` is set. When it leaves it, the paused time is added to
`paused_ms` and to the due time of every timer that is not met yet. A met timer is never moved. A task created in a
pausing status starts paused.

**Met.** A timer is met at the first moment its condition holds: the first response, or the resolution. The met
time is kept. A resolution also meets a first-response timer that is still open (as "time to first response" in
Jira Service Management stops on resolution), on time or late by the same rule. When a task is reopened (it leaves
`completed`, `cancelled` or `duplicate`), the resolution timer runs again with its old due time (plus pauses); its
met time is cleared. A first response is never cleared.

**Priority change, project move.** The due time of every timer that is not met yet is recomputed:
`created_at + new target + paused_ms`. A timer whose new target is `NULL` is removed, met or not. A timer that did
not exist yet starts; it is met at once when its condition already holds (an earlier first response, or a closed
task, met at `completed_at`). A task without timers that gets its first ones starts paused when its status pauses. The warning marker of a recomputed timer is cleared, so a new warning can come. A breach marker stays:
a breach is a fact for reporting.

**Policy change.** New targets apply to tasks created afterwards, and to an open task at its next priority change
or project move. Existing due times do not move by themselves. This keeps reported due times stable.

**Warning.** A timer that is not met, not paused and not warned gets a warning when 80 % of its target has passed:
`now >= due_at - target / 5`.

**Breach.** A timer that is not met, not paused and not breached is breached when `now >= due_at`. A breach that the
scan finds before any warning also sets `warned_at` and sends only the breach. A timer that is met after its due
time is also breached (the scan may not have run yet); its breach is recorded when it is met, without a
notification. While the task is paused, the stored `due_at` does not include the running pause: the effective due
time is `due_at + (met_at - paused_at)`, so a timer met during a pause is late only when the pause began after
`due_at`. A task closed into a status that also pauses keeps its pause, and the same rule applies.

**State** of a timer, as the API shows it:

| State | When |
| --- | --- |
| `met` | `met_at` is set and `breached_at` is empty (met on time, pauses counted) |
| `breached` | `breached_at` is set, met or not |
| `paused` | the task is paused and the timer is not met |
| `at_risk` | `warned_at` is set |
| `running` | otherwise |

## Data

```sql
CREATE TABLE project_sla_targets (
  project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
  workspace_id TEXT NOT NULL,
  priority TEXT NOT NULL CHECK (priority IN ('urgent', 'high', 'medium', 'low')),
  first_response_minutes BIGINT CHECK (first_response_minutes > 0),
  resolution_minutes BIGINT CHECK (resolution_minutes > 0),
  PRIMARY KEY (project_id, priority)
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
  PRIMARY KEY (task_id, timer)
);

CREATE TABLE task_sla_state (
  task_id TEXT PRIMARY KEY REFERENCES tasks(id) ON DELETE CASCADE,
  workspace_id TEXT NOT NULL,
  paused_at BIGINT,
  paused_ms BIGINT NOT NULL DEFAULT 0
);
```

Times are milliseconds since the epoch, as elsewhere. The scan reads the timers that can still breach through a
partial index on `(due_at)` where `met_at IS NULL AND breached_at IS NULL`, and those that can still warn through a
partial index on `(due_at - target_minutes * 12000)` where also `warned_at IS NULL`, with two queries that repeat
these conditions.

A change of a status's category or pause flag updates the timers of all tasks in that status with a few set-based
statements inside the status update's transaction (it holds the global write lock, so no per-task loop).

Notification kinds `sla_warning` and `sla_breached` join the task group of the `notifications` checks. The
recipient is also the actor, as for import notices. A new column `notifications.sla_timer` (`first_response` or
`resolution`, set exactly for these kinds) names the timer, so the Inbox can say which one; `NotificationRecord`
and the public `PublicNotification` show it as `sla_timer`. The dedupe key is
`{workspace}:{recipient}:{kind}:{task}:{timer}:{due_at}`, so a recomputed due time can notify again.

The new tables also reference `workspaces(id) ON DELETE CASCADE`. A target is 1 to 527,040 minutes (366 days).
Replacing a policy writes the audit event `project.sla_updated`.

## API

Web API (session, `can_manage_project` for writes):

- `GET /api/v1/workspaces/{ws}/projects/{project}/sla` → `{ targets: [{ priority, first_response_minutes,
  resolution_minutes }] }`
- `PUT …/sla` with the same body replaces the policy. An empty list removes it.
- Status create and update bodies take `pauses_sla: bool`; `StatusRecord` has it.

Public API: the same `GET` and `PUT` under `/api/public/v1/…/projects/{project}/sla` with `tasks:read` and
`tasks:write`.

Task records (web API, public API, webhook payloads, MCP task tools) get:

```json
"sla": {
  "paused": false,
  "first_response": { "target_minutes": 30, "due_at": "…", "met_at": null, "breached_at": null, "state": "at_risk" },
  "resolution": { "target_minutes": 240, "due_at": "…", "met_at": null, "breached_at": null, "state": "running" }
}
```

`sla` is `null` for a task without timers; a timer without a target is `null`.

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

Tasks the Discord integration creates also call the timer start (their priority is `none` today, so no timers).
