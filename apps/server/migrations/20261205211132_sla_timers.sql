-- SLA targets and timers (docs/specs/2026-12-05-sla-timers.md).

-- A project's policy: for each priority an optional first-response and resolution target, in minutes. A project
-- without rows has no SLA.
CREATE TABLE project_sla_targets (
    project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    workspace_id TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    priority TEXT NOT NULL CHECK (priority IN ('urgent', 'high', 'medium', 'low')),
    first_response_minutes INTEGER CHECK (first_response_minutes > 0),
    resolution_minutes INTEGER CHECK (resolution_minutes > 0),
    -- 1: the priority's timers count only the open hours of the project's calendar.
    business_hours INTEGER NOT NULL DEFAULT 0 CHECK (business_hours IN (0, 1)),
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

-- "Waiting on customer": while a task is in such a status, its open timers stand still.
ALTER TABLE task_statuses ADD COLUMN pauses_sla INTEGER NOT NULL DEFAULT 0 CHECK (pauses_sla IN (0, 1));

-- The timers of a task. Times are milliseconds since the epoch.
CREATE TABLE task_sla_timers (
    task_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
    workspace_id TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    timer TEXT NOT NULL CHECK (timer IN ('first_response', 'resolution')),
    target_minutes INTEGER NOT NULL CHECK (target_minutes > 0),
    due_at INTEGER NOT NULL,
    met_at INTEGER,
    warned_at INTEGER,
    breached_at INTEGER,
    -- 1: the timer counts business hours (copied from the target when it starts).
    business_hours INTEGER NOT NULL DEFAULT 0 CHECK (business_hours IN (0, 1)),
    -- When 80 % of the target has passed, in the timer's clock.
    warn_at INTEGER NOT NULL,
    PRIMARY KEY (task_id, timer)
);
-- The `sla.scan` job reads the open timers that can still breach, and those that can still warn.
CREATE INDEX task_sla_timers_open ON task_sla_timers (due_at) WHERE met_at IS NULL AND breached_at IS NULL;
CREATE INDEX task_sla_timers_warn ON task_sla_timers (warn_at)
    WHERE met_at IS NULL AND breached_at IS NULL AND warned_at IS NULL;

-- A task's pause state: set while the task is in a pausing status, and the paused time so far.
CREATE TABLE task_sla_state (
    task_id TEXT PRIMARY KEY REFERENCES tasks(id) ON DELETE CASCADE,
    workspace_id TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    paused_at INTEGER,
    paused_ms INTEGER NOT NULL DEFAULT 0,
    -- The paused time in business hours (the project's calendar at each resume).
    paused_business_ms INTEGER NOT NULL DEFAULT 0
);

-- SLA notices in the inbox: `sla_warning` (80 % of a target passed) and `sla_breached`, with the timer they are
-- about. The kind CHECK changes, so the table is rebuilt as in 20261119105541_github_pull_review (its last shape).
PRAGMA defer_foreign_keys = ON;

CREATE TABLE notifications_backup AS SELECT * FROM notifications;
DROP TABLE notifications;

CREATE TABLE notifications (
    id TEXT PRIMARY KEY,
    workspace_id TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    recipient_user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    actor_user_id TEXT NOT NULL REFERENCES users(id) ON DELETE RESTRICT,
    kind TEXT NOT NULL
        CHECK (kind IN ('task_assigned', 'comment_mentioned', 'description_mentioned',
                        'page_comment_mentioned', 'page_mentioned', 'chat_mentioned',
                        'import_finished', 'chat_reported', 'github_review_requested',
                        'github_review', 'github_merged', 'sla_warning', 'sla_breached')),
    task_id TEXT REFERENCES tasks(id) ON DELETE CASCADE,
    comment_id TEXT REFERENCES task_comments(id) ON DELETE CASCADE,
    page_id TEXT REFERENCES pages(id) ON DELETE CASCADE,
    page_thread_id TEXT REFERENCES page_threads(id) ON DELETE CASCADE,
    page_comment_id TEXT REFERENCES page_comments(id) ON DELETE CASCADE,
    page_block_id TEXT CHECK (page_block_id IS NULL OR length(page_block_id) BETWEEN 1 AND 64),
    chat_conversation_id TEXT REFERENCES chat_conversations(id) ON DELETE CASCADE,
    chat_message_id TEXT REFERENCES chat_messages(id) ON DELETE CASCADE,
    dedupe_key TEXT NOT NULL UNIQUE,
    read_at INTEGER,
    created_at INTEGER NOT NULL,
    pushed_at INTEGER,
    import_source TEXT CHECK (import_source IN ('asana', 'linear', 'trello', 'notion', 'obsidian')),
    import_id TEXT,
    import_status TEXT CHECK (import_status IN ('completed', 'failed')),
    chat_report_id TEXT REFERENCES chat_message_reports(id) ON DELETE CASCADE,
    -- GitHub pull request notices: the repository (`owner/repo`), the number, who acted on GitHub (their login:
    -- they may have no Orbit account), the review's result and the comment to open.
    github_repository TEXT,
    github_pull_number INTEGER,
    github_actor_login TEXT,
    github_review_state TEXT CHECK (github_review_state IN ('approved', 'changes_requested', 'commented')),
    github_comment_id INTEGER,
    -- The timer of an SLA notice.
    sla_timer TEXT CHECK (sla_timer IN ('first_response', 'resolution')),
    CHECK ((kind LIKE 'github_%') = (github_repository IS NOT NULL)),
    CHECK ((github_repository IS NULL) = (github_pull_number IS NULL)),
    CHECK ((github_repository IS NULL) = (github_actor_login IS NULL)),
    CHECK ((kind = 'github_review') = (github_review_state IS NOT NULL)),
    CHECK ((kind IN ('sla_warning', 'sla_breached')) = (sla_timer IS NOT NULL)),
    CHECK ((kind = 'chat_reported') = (chat_report_id IS NOT NULL)),
    CHECK ((kind = 'chat_mentioned') = (chat_conversation_id IS NOT NULL)),
    CHECK ((kind = 'import_finished') = (import_id IS NOT NULL)),
    CHECK ((import_id IS NULL) = (import_source IS NULL) AND (import_id IS NULL) = (import_status IS NULL)),
    CHECK ((chat_conversation_id IS NULL) = (chat_message_id IS NULL)),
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
    )
);

INSERT INTO notifications (id, workspace_id, recipient_user_id, actor_user_id, kind, task_id,
                           comment_id, page_id, page_thread_id, page_comment_id, page_block_id,
                           chat_conversation_id, chat_message_id, dedupe_key, read_at, created_at,
                           pushed_at, import_source, import_id, import_status, chat_report_id,
                           github_repository, github_pull_number, github_actor_login, github_review_state,
                           github_comment_id)
SELECT id, workspace_id, recipient_user_id, actor_user_id, kind, task_id,
       comment_id, page_id, page_thread_id, page_comment_id, page_block_id,
       chat_conversation_id, chat_message_id, dedupe_key, read_at, created_at, pushed_at,
       import_source, import_id, import_status, chat_report_id,
       github_repository, github_pull_number, github_actor_login, github_review_state, github_comment_id
FROM notifications_backup;

DROP TABLE notifications_backup;

CREATE INDEX notifications_inbox ON notifications (
    workspace_id,
    recipient_user_id,
    created_at,
    id
);
CREATE INDEX notifications_task ON notifications (task_id);
CREATE INDEX notifications_comment ON notifications (comment_id);
CREATE INDEX notifications_page ON notifications (page_id);
CREATE INDEX notifications_page_thread ON notifications (page_thread_id);
CREATE INDEX notifications_page_comment ON notifications (page_comment_id);
CREATE INDEX notifications_recipient ON notifications (recipient_user_id);
CREATE INDEX notifications_actor ON notifications (actor_user_id);
CREATE INDEX notifications_chat_message ON notifications (chat_message_id);
-- Reading a conversation marks its unread mention notifications as read.
CREATE INDEX notifications_chat_unread ON notifications (chat_conversation_id, recipient_user_id)
    WHERE read_at IS NULL AND chat_conversation_id IS NOT NULL;
-- The 10-minute dedupe looks up the recipient's latest page mention of a page.
CREATE INDEX notifications_page_mentions ON notifications (page_id, recipient_user_id, created_at)
    WHERE kind = 'page_mentioned';

CREATE INDEX notifications_unpushed ON notifications (id) WHERE pushed_at IS NULL;
CREATE INDEX notifications_chat_report ON notifications (chat_report_id);

CREATE TRIGGER notifications_validate_scope_insert
BEFORE INSERT ON notifications
WHEN NOT EXISTS (
    SELECT 1 FROM memberships
    WHERE memberships.workspace_id = NEW.workspace_id
      AND memberships.user_id = NEW.recipient_user_id
) OR (
    NEW.task_id IS NOT NULL AND NOT EXISTS (
        SELECT 1 FROM tasks
        WHERE tasks.id = NEW.task_id AND tasks.workspace_id = NEW.workspace_id
    )
) OR (
    NEW.comment_id IS NOT NULL AND NOT EXISTS (
        SELECT 1 FROM task_comments
        WHERE task_comments.id = NEW.comment_id
          AND task_comments.task_id = NEW.task_id
          AND task_comments.workspace_id = NEW.workspace_id
    )
) OR (
    NEW.page_id IS NOT NULL AND NOT EXISTS (
        SELECT 1 FROM pages
        WHERE pages.id = NEW.page_id
          AND pages.workspace_id = NEW.workspace_id
          AND (pages.owner_id IS NULL OR pages.owner_id = NEW.recipient_user_id)
    )
) OR (
    NEW.chat_message_id IS NOT NULL AND NOT EXISTS (
        SELECT 1 FROM chat_messages
        JOIN chat_conversations ON chat_conversations.id = chat_messages.conversation_id
        WHERE chat_messages.id = NEW.chat_message_id
          AND chat_messages.conversation_id = NEW.chat_conversation_id
          AND chat_conversations.workspace_id = NEW.workspace_id
    )
) OR (
    NEW.page_comment_id IS NOT NULL AND NOT EXISTS (
        SELECT 1 FROM page_comments
        WHERE page_comments.id = NEW.page_comment_id
          AND page_comments.thread_id = NEW.page_thread_id
          AND page_comments.page_id = NEW.page_id
          AND page_comments.workspace_id = NEW.workspace_id
    )
)
BEGIN
    SELECT RAISE(ABORT, 'notification must belong to the workspace task, a page the recipient can see or a chat message');
END;
