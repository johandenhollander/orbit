-- SLA targets and timers, as in ../20261205211132_sla_timers.sql.
CREATE TABLE project_sla_targets (
    project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    workspace_id TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    priority TEXT NOT NULL CHECK (priority IN ('urgent', 'high', 'medium', 'low')),
    first_response_minutes BIGINT CHECK (first_response_minutes > 0),
    resolution_minutes BIGINT CHECK (resolution_minutes > 0),
    -- 1: the priority's timers count only the open hours of the project's calendar.
    business_hours BIGINT NOT NULL DEFAULT 0 CHECK (business_hours IN (0, 1)),
    PRIMARY KEY (project_id, priority)
);

-- A project's business hours: an IANA time zone, the weekly open intervals
-- (`[{"day": 1, "start": "09:00", "end": "17:00"}]`, ISO weekdays) and the closed days (`["2026-12-25"]`), as JSON.
CREATE TABLE project_sla_calendars (
    project_id TEXT PRIMARY KEY REFERENCES projects(id) ON DELETE CASCADE,
    workspace_id TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    timezone TEXT NOT NULL,
    schedule_json TEXT NOT NULL,
    holidays_json TEXT NOT NULL
);

ALTER TABLE task_statuses ADD COLUMN pauses_sla BIGINT NOT NULL DEFAULT 0 CHECK (pauses_sla IN (0, 1));

CREATE TABLE task_sla_timers (
    task_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
    workspace_id TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    timer TEXT NOT NULL CHECK (timer IN ('first_response', 'resolution')),
    target_minutes BIGINT NOT NULL CHECK (target_minutes > 0),
    due_at BIGINT NOT NULL,
    met_at BIGINT,
    warned_at BIGINT,
    breached_at BIGINT,
    -- 1: the timer counts business hours (copied from the target when it starts).
    business_hours BIGINT NOT NULL DEFAULT 0 CHECK (business_hours IN (0, 1)),
    -- When 80 % of the target has passed, in the timer's clock.
    warn_at BIGINT NOT NULL,
    PRIMARY KEY (task_id, timer)
);
-- The `sla.scan` job reads the open timers that can still breach, and those that can still warn.
CREATE INDEX task_sla_timers_open ON task_sla_timers (due_at) WHERE met_at IS NULL AND breached_at IS NULL;
CREATE INDEX task_sla_timers_warn ON task_sla_timers (warn_at)
    WHERE met_at IS NULL AND breached_at IS NULL AND warned_at IS NULL;

CREATE TABLE task_sla_state (
    task_id TEXT PRIMARY KEY REFERENCES tasks(id) ON DELETE CASCADE,
    workspace_id TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    paused_at BIGINT,
    paused_ms BIGINT NOT NULL DEFAULT 0,
    -- The paused time in business hours (the project's calendar at each resume).
    paused_business_ms BIGINT NOT NULL DEFAULT 0
);

-- SLA notices.
ALTER TABLE notifications ADD COLUMN sla_timer TEXT CHECK (sla_timer IN ('first_response', 'resolution'));

ALTER TABLE notifications DROP CONSTRAINT notifications_kind_check;
ALTER TABLE notifications DROP CONSTRAINT notifications_scope_check;
ALTER TABLE notifications ADD CONSTRAINT notifications_kind_check
    CHECK (kind IN ('task_assigned', 'comment_mentioned', 'description_mentioned',
                    'page_comment_mentioned', 'page_mentioned', 'chat_mentioned',
                    'import_finished', 'chat_reported', 'github_review_requested',
                    'github_review', 'github_merged', 'sla_warning', 'sla_breached'));
ALTER TABLE notifications ADD CONSTRAINT notifications_scope_check
    CHECK (
        (kind IN ('task_assigned', 'comment_mentioned', 'description_mentioned', 'sla_warning', 'sla_breached')
            AND task_id IS NOT NULL
            AND page_id IS NULL AND page_thread_id IS NULL AND page_comment_id IS NULL
            AND page_block_id IS NULL)
        OR (kind = 'page_comment_mentioned'
            AND task_id IS NULL AND comment_id IS NULL
            AND page_id IS NOT NULL AND page_thread_id IS NOT NULL AND page_comment_id IS NOT NULL
            AND page_block_id IS NULL)
        OR (kind = 'page_mentioned'
            AND task_id IS NULL AND comment_id IS NULL
            AND page_id IS NOT NULL AND page_thread_id IS NULL AND page_comment_id IS NULL)
        OR (kind IN ('chat_mentioned', 'import_finished', 'chat_reported', 'github_review_requested',
                     'github_review', 'github_merged')
            AND task_id IS NULL AND comment_id IS NULL
            AND page_id IS NULL AND page_thread_id IS NULL AND page_comment_id IS NULL
            AND page_block_id IS NULL)
    );
ALTER TABLE notifications ADD CONSTRAINT notifications_sla_check
    CHECK ((kind IN ('sla_warning', 'sla_breached')) = (sla_timer IS NOT NULL));
