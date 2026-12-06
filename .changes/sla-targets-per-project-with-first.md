---
type: added
---
SLA targets per project with first-response and resolution timers on tasks

- Project settings → `SLA` sets, per priority, a first-response and a resolution target (also `GET`/`PUT /projects/{project}/sla`). A status with `Pauses SLA` stops the timers while a task waits on the customer
- Task detail shows the timers, and list rows and board cards show the timer that is due first. The web API, the public API, webhooks and the workspace export carry them as `sla`
- At 80 % of a target and at the breach, the assignees get an Inbox notification and a push message, and webhooks get `task.sla_warning` and `task.sla_breached`
- Business hours: `SLA` → `Business hours` sets a time zone, open hours per weekday (`Use Mon–Fri 09:00–17:00` in one click) and closed days, and a `Business hours` switch per priority makes its timers count only open time (`business_hours` in the API). Task detail marks such a timer, and the timers carry `warn_at`
- Task lists filter by `SLA` state (`Breached`, `At risk`, `Paused`, `Running`, `Met`, `Met late`, `No SLA`; `sla`: `breached`, `at_risk`, `paused`, `running`, `met`, `met_late`, `none`) and sort by the next SLA deadline (`SLA due`, `sla_due`), in views and the mobile app, the public API (`?sla=…&sort=sla_due`) and MCP `list_tasks`
