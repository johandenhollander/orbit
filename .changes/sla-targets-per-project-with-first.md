---
type: added
---
SLA targets per project with first-response and resolution timers on tasks

- Project settings → `SLA` sets, per priority, a first-response and a resolution target (also `GET`/`PUT /projects/{project}/sla`). A status with `Pauses SLA` stops the timers while a task waits on the customer
- Task detail shows the timers, and list rows and board cards show the timer that is due first. The web API, the public API, webhooks and the workspace export carry them as `sla`
- At 80 % of a target and at the breach, the assignees get an Inbox notification and a push message, and webhooks get `task.sla_warning` and `task.sla_breached`
