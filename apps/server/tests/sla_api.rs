//! SLA targets per project and the first-response and resolution timers of tasks
//! (docs/specs/2026-12-05-sla-timers.md). SQLite by default, Postgres when
//! `ORBIT_TEST_POSTGRES_URL` is set.
use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use orbit_platform::{AuthenticatedUser, Id, PasswordService, TestDatabase, TimestampMillis};
use orbit_server::auth_routes::CookieMode;
use orbit_server::public_api::{PublicApiState, router as public_router};
use orbit_server::repositories::api_tokens::{ApiTokenRepository, ApiTokenScope};
use orbit_server::repositories::identity::{IdentityRepository, SetupRequest};
use orbit_server::repositories::tasks::{SlaScanner, TaskRepository};
use orbit_server::task_routes::{TaskState, task_router};
use orbit_server::webhooks::routes::{WebhookState, webhook_router};
use serde_json::{Value, json};
use tower::ServiceExt;

const MINUTE: i64 = 60_000;

struct Fixture {
    database: TestDatabase,
    identity: Arc<IdentityRepository>,
    app: axum::Router,
    workspace_id: String,
    project_id: String,
    owner_id: Id,
    owner: String,
}

impl Fixture {
    async fn new() -> Self {
        let database = TestDatabase::new().await.unwrap();
        let identity = Arc::new(IdentityRepository::new((*database).clone()));
        let now = TimestampMillis::now();
        identity
            .store_setup_token(
                "operator-secret",
                TimestampMillis::from_millis(now.as_millis() + 60_000),
            )
            .await
            .unwrap();
        let setup = identity
            .complete_setup(
                SetupRequest {
                    token: "operator-secret".to_owned(),
                    email: "owner@example.com".to_owned(),
                    display_name: "Owner".to_owned(),
                    password_hash: PasswordService::default()
                        .hash("correct horse battery")
                        .unwrap(),
                    workspace_name: "Orbit".to_owned(),
                    project_name: "Support".to_owned(),
                },
                now,
            )
            .await
            .unwrap();
        let tokens = ApiTokenRepository::new((*database).clone());
        let tasks = TaskRepository::new((*database).clone());
        let app = task_router(TaskState::new(Arc::clone(&identity), CookieMode::secure()))
            .merge(webhook_router(WebhookState::new(
                Arc::clone(&identity),
                CookieMode::secure(),
                Some([7; 32]),
                false,
            )))
            .merge(public_router(PublicApiState::new(
                Arc::new(tokens),
                Arc::new(tasks),
                "https://orbit.test",
            )));
        Self {
            database,
            identity,
            app,
            workspace_id: setup.workspace_id.to_string(),
            project_id: setup.project_id.to_string(),
            owner_id: setup.user_id,
            owner: format!("__Host-orbit_session={}", setup.session.token),
        }
    }

    async fn send(&self, request: Request<Body>) -> (StatusCode, Value) {
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let value = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap()
        };
        (status, value)
    }

    /// Calls `/api/v1/workspaces/{workspace}{path}` as `session`.
    async fn call(
        &self,
        session: &str,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let request = Request::builder()
            .method(method)
            .uri(format!("/api/v1/workspaces/{}{path}", self.workspace_id))
            .header(header::COOKIE, session);
        self.send(with_body(request, body)).await
    }

    async fn ok(&self, session: &str, method: &str, path: &str, body: Option<Value>) -> Value {
        let (status, value) = self.call(session, method, path, body).await;
        assert!(status.is_success(), "{method} {path}: {status} {value}");
        value
    }

    /// Calls `/api/public/v1/workspaces/{workspace}{path}` with an API token.
    async fn public(
        &self,
        token: &str,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let request = Request::builder()
            .method(method)
            .uri(format!(
                "/api/public/v1/workspaces/{}{path}",
                self.workspace_id
            ))
            .header(header::AUTHORIZATION, format!("Bearer {token}"));
        self.send(with_body(request, body)).await
    }

    async fn token(&self, scope: ApiTokenScope) -> String {
        ApiTokenRepository::new((*self.database).clone())
            .create(
                self.workspace_id.parse().unwrap(),
                self.owner_id,
                format!("cli-{}", Id::new_v7()),
                vec![self.project_id.parse().unwrap()],
                &[scope],
                false,
                None,
                "test",
                TimestampMillis::now(),
            )
            .await
            .unwrap()
            .token
    }

    async fn add_member(&self, email: &str) -> (Id, String) {
        let id = Id::new_v7();
        let now = TimestampMillis::now();
        sqlx::query(
            "INSERT INTO users (id, email, normalized_email, display_name, password_hash, created_at, updated_at) \
             VALUES ($1, $2, $3, 'Member', 'unused', $4, $5)",
        )
        .bind(id.to_string())
        .bind(email)
        .bind(email)
        .bind(now.as_millis())
        .bind(now.as_millis())
        .execute(self.database.pool())
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO memberships (id, workspace_id, user_id, role, version, created_at, updated_at) \
             VALUES ($1, $2, $3, 'member', 0, $4, $5)",
        )
        .bind(Id::new_v7().to_string())
        .bind(&self.workspace_id)
        .bind(id.to_string())
        .bind(now.as_millis())
        .bind(now.as_millis())
        .execute(self.database.pool())
        .await
        .unwrap();
        let session = self
            .identity
            .create_session(
                &AuthenticatedUser {
                    id,
                    email: email.to_owned(),
                    display_name: "Member".to_owned(),
                },
                now,
            )
            .await
            .unwrap();
        (id, format!("__Host-orbit_session={}", session.token))
    }

    async fn status(&self, category: &str) -> String {
        sqlx::query_scalar(
            "SELECT id FROM task_statuses WHERE project_id = $1 AND category = $2 ORDER BY position LIMIT 1",
        )
        .bind(&self.project_id)
        .bind(category)
        .fetch_one(self.database.pool())
        .await
        .unwrap()
    }

    async fn set_policy(&self) {
        self.ok(
            &self.owner,
            "PUT",
            &format!("/projects/{}/sla", self.project_id),
            Some(json!({"targets": [
                {"priority": "urgent", "first_response_minutes": 30, "resolution_minutes": 240},
                {"priority": "high", "first_response_minutes": 60, "resolution_minutes": 480},
                {"priority": "low", "first_response_minutes": null, "resolution_minutes": 2880},
            ]})),
        )
        .await;
    }

    async fn create_task(&self, priority: &str, assignees: &[Id]) -> Value {
        let status_id = self.status("unstarted").await;
        self.ok(
            &self.owner,
            "POST",
            "/tasks",
            Some(json!({
                "project_id": self.project_id,
                "status_id": status_id,
                "title": format!("{priority} request"),
                "priority": priority,
                "assignee_ids": assignees,
            })),
        )
        .await
    }

    async fn task(&self, id: &str) -> Value {
        self.ok(&self.owner, "GET", &format!("/tasks/{id}"), None)
            .await
    }

    async fn patch(&self, id: &str, changes: Value) -> Value {
        let task = self.task(id).await;
        let mut body = changes;
        body["expected_version"] = task["version"].clone();
        self.ok(&self.owner, "PATCH", &format!("/tasks/{id}"), Some(body))
            .await
    }

    async fn scan_at(&self, at: i64) -> (u64, u64) {
        let outcome = SlaScanner::new((*self.database).clone())
            .scan(TimestampMillis::from_millis(at))
            .await
            .unwrap();
        (outcome.warned, outcome.breached)
    }

    async fn count(&self, sql: &str, bind: &str) -> i64 {
        sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_owned()))
            .bind(bind)
            .fetch_one(self.database.pool())
            .await
            .unwrap()
    }
}

fn with_body(request: axum::http::request::Builder, body: Option<Value>) -> Request<Body> {
    match body {
        Some(value) => request
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(value.to_string())),
        None => request.body(Body::empty()),
    }
    .unwrap()
}

fn millis(value: &Value) -> i64 {
    chrono::DateTime::parse_from_rfc3339(value.as_str().unwrap_or_else(|| panic!("{value}")))
        .unwrap()
        .timestamp_millis()
}

fn created(task: &Value) -> i64 {
    millis(&task["created_at"])
}

#[tokio::test]
async fn tasks_in_a_project_with_a_policy_get_due_times_and_priority_none_gets_none() {
    let fixture = Fixture::new().await;
    let before = fixture.create_task("urgent", &[]).await;
    assert_eq!(before["sla"], Value::Null, "no policy yet: {before}");
    fixture.set_policy().await;

    let task = fixture.create_task("urgent", &[]).await;
    let sla = &task["sla"];
    assert_eq!(sla["paused"], false, "{task}");
    let first = &sla["first_response"];
    assert_eq!(first["target_minutes"], 30);
    assert_eq!(millis(&first["due_at"]), created(&task) + 30 * MINUTE);
    assert_eq!(first["met_at"], Value::Null);
    assert_eq!(first["breached_at"], Value::Null);
    assert_eq!(first["state"], "running");
    assert_eq!(
        millis(&sla["resolution"]["due_at"]),
        created(&task) + 240 * MINUTE
    );

    // A priority without a first-response target has no such timer.
    let low = fixture.create_task("low", &[]).await;
    assert_eq!(low["sla"]["first_response"], Value::Null, "{low}");
    assert_eq!(low["sla"]["resolution"]["target_minutes"], 2880);
    for priority in ["none", "medium"] {
        let task = fixture.create_task(priority, &[]).await;
        assert_eq!(task["sla"], Value::Null, "{priority}: {task}");
    }
    // The list carries the timers too.
    let list = fixture
        .ok(
            &fixture.owner,
            "GET",
            &format!("/tasks?project_id={}", fixture.project_id),
            None,
        )
        .await;
    let listed = list["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["id"] == task["id"])
        .unwrap();
    assert_eq!(listed["sla"]["first_response"]["target_minutes"], 30);
    // The task that existed before the policy keeps no timers until its priority changes.
    let kept = fixture.task(before["id"].as_str().unwrap()).await;
    assert_eq!(kept["sla"], Value::Null);
}

#[tokio::test]
async fn the_requester_s_comment_is_no_first_response_and_another_member_s_is() {
    let fixture = Fixture::new().await;
    fixture.set_policy().await;
    let (_, member) = fixture.add_member("agent@example.com").await;
    let task = fixture.create_task("urgent", &[]).await;
    let id = task["id"].as_str().unwrap();
    let comments = format!("/tasks/{id}/comments");

    fixture
        .ok(
            &fixture.owner,
            "POST",
            &comments,
            Some(json!({"body": "Any news?"})),
        )
        .await;
    let read = fixture.task(id).await;
    assert_eq!(
        read["sla"]["first_response"]["met_at"],
        Value::Null,
        "{read}"
    );

    fixture
        .ok(
            &member,
            "POST",
            &comments,
            Some(json!({"body": "Looking into it"})),
        )
        .await;
    let read = fixture.task(id).await;
    let first = &read["sla"]["first_response"];
    assert_ne!(first["met_at"], Value::Null, "{read}");
    assert_eq!(first["state"], "met");
    assert_eq!(first["breached_at"], Value::Null);
    let met_at = first["met_at"].clone();
    // A later answer keeps the first response; the resolution timer still runs.
    fixture
        .ok(&member, "POST", &comments, Some(json!({"body": "More"})))
        .await;
    let read = fixture.task(id).await;
    assert_eq!(read["sla"]["first_response"]["met_at"], met_at);
    assert_eq!(read["sla"]["resolution"]["state"], "running");
}

#[tokio::test]
async fn a_pause_moves_open_due_times_by_the_paused_time_and_leaves_met_ones() {
    let fixture = Fixture::new().await;
    fixture.set_policy().await;
    let (_, member) = fixture.add_member("agent@example.com").await;
    let waiting = fixture
        .ok(
            &fixture.owner,
            "POST",
            &format!("/projects/{}/statuses", fixture.project_id),
            Some(json!({"name": "Waiting on customer", "color": "#aabbcc", "category": "started", "pauses_sla": true})),
        )
        .await;
    assert_eq!(waiting["pauses_sla"], true, "{waiting}");
    let waiting_id = waiting["id"].as_str().unwrap();
    let task = fixture.create_task("urgent", &[]).await;
    let id = task["id"].as_str().unwrap();
    fixture
        .ok(
            &member,
            "POST",
            &format!("/tasks/{id}/comments"),
            Some(json!({"body": "On it"})),
        )
        .await;
    let first_due = fixture.task(id).await["sla"]["first_response"]["due_at"].clone();
    let resolution_due = millis(&task["sla"]["resolution"]["due_at"]);

    let paused = fixture.patch(id, json!({"status_id": waiting_id})).await;
    assert_eq!(paused["sla"]["paused"], true, "{paused}");
    assert_eq!(paused["sla"]["resolution"]["state"], "paused");
    assert_eq!(paused["sla"]["first_response"]["state"], "met");
    // The task waited ten minutes.
    sqlx::query("UPDATE task_sla_state SET paused_at = paused_at - $1 WHERE task_id = $2")
        .bind(10 * MINUTE)
        .bind(id)
        .execute(fixture.database.pool())
        .await
        .unwrap();
    // The scan leaves a paused timer alone, however late.
    assert_eq!(
        fixture.scan_at(created(&task) + 1_000 * MINUTE).await,
        (0, 0)
    );

    let unstarted = fixture.status("unstarted").await;
    let resumed = fixture.patch(id, json!({"status_id": unstarted})).await;
    assert_eq!(resumed["sla"]["paused"], false, "{resumed}");
    let moved = millis(&resumed["sla"]["resolution"]["due_at"]) - resolution_due;
    assert!(
        (10 * MINUTE..11 * MINUTE).contains(&moved),
        "moved by {moved} ms"
    );
    assert_eq!(resumed["sla"]["first_response"]["due_at"], first_due);

    // Turning the status's flag off resumes the tasks in it, too.
    fixture.patch(id, json!({"status_id": waiting_id})).await;
    let status = fixture
        .ok(
            &fixture.owner,
            "PATCH",
            &format!("/projects/{}/statuses/{waiting_id}", fixture.project_id),
            Some(json!({
                "name": "Waiting on customer", "color": "#aabbcc", "category": "started",
                "position": waiting["position"], "pauses_sla": false,
                "expected_version": waiting["version"],
            })),
        )
        .await;
    assert_eq!(status["pauses_sla"], false);
    let read = fixture.task(id).await;
    assert_eq!(read["sla"]["paused"], false, "{read}");
    assert_eq!(read["sla"]["resolution"]["state"], "running");
    // The status list shows the flag.
    let statuses = fixture
        .ok(
            &fixture.owner,
            "GET",
            &format!("/projects/{}/statuses", fixture.project_id),
            None,
        )
        .await;
    assert!(
        statuses["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|status| status["pauses_sla"] == false)
    );
}

#[tokio::test]
async fn completing_meets_the_resolution_and_reopening_clears_it() {
    let fixture = Fixture::new().await;
    fixture.set_policy().await;
    let task = fixture.create_task("urgent", &[]).await;
    let id = task["id"].as_str().unwrap();
    let due = task["sla"]["resolution"]["due_at"].clone();

    let completed = fixture.status("completed").await;
    let done = fixture.patch(id, json!({"status_id": completed})).await;
    let resolution = &done["sla"]["resolution"];
    assert_ne!(resolution["met_at"], Value::Null, "{done}");
    assert_eq!(resolution["state"], "met");
    // A resolution also ends the wait for a first response, on time here.
    assert_eq!(
        done["sla"]["first_response"]["met_at"],
        resolution["met_at"]
    );
    assert_eq!(done["sla"]["first_response"]["state"], "met");
    // A met timer is never warned or breached.
    assert_eq!(fixture.scan_at(created(&task) + 300 * MINUTE).await, (0, 0));
    let read = fixture.task(id).await;
    assert_eq!(read["sla"]["resolution"]["breached_at"], Value::Null);

    let unstarted = fixture.status("unstarted").await;
    let reopened = fixture.patch(id, json!({"status_id": unstarted})).await;
    let resolution = &reopened["sla"]["resolution"];
    assert_eq!(resolution["met_at"], Value::Null, "{reopened}");
    assert_eq!(resolution["due_at"], due);
    assert_eq!(resolution["state"], "running");
    // A reopen keeps the first response.
    assert_ne!(reopened["sla"]["first_response"]["met_at"], Value::Null);

    // Completing after the due time is a breach without a notice.
    sqlx::query("UPDATE task_sla_timers SET due_at = due_at - $1 WHERE task_id = $2 AND timer = 'resolution'")
        .bind(1_000 * MINUTE)
        .bind(id)
        .execute(fixture.database.pool())
        .await
        .unwrap();
    let late = fixture.patch(id, json!({"status_id": completed})).await;
    assert_eq!(late["sla"]["resolution"]["state"], "breached", "{late}");
    assert_ne!(late["sla"]["resolution"]["breached_at"], Value::Null);
}

#[tokio::test]
async fn a_priority_change_recomputes_due_times_and_clears_the_warning_but_not_the_breach() {
    let fixture = Fixture::new().await;
    fixture.set_policy().await;
    let task = fixture.create_task("urgent", &[]).await;
    let id = task["id"].as_str().unwrap();
    // 200 minutes in: the first response (30) is breached, the resolution (240) is at risk.
    assert_eq!(fixture.scan_at(created(&task) + 200 * MINUTE).await, (1, 1));
    let read = fixture.task(id).await;
    assert_eq!(read["sla"]["first_response"]["state"], "breached", "{read}");
    assert_eq!(read["sla"]["resolution"]["state"], "at_risk");
    let breached_at = read["sla"]["first_response"]["breached_at"].clone();

    let high = fixture.patch(id, json!({"priority": "high"})).await;
    let first = &high["sla"]["first_response"];
    assert_eq!(first["target_minutes"], 60, "{high}");
    assert_eq!(millis(&first["due_at"]), created(&task) + 60 * MINUTE);
    assert_eq!(first["breached_at"], breached_at);
    assert_eq!(first["state"], "breached");
    let resolution = &high["sla"]["resolution"];
    assert_eq!(millis(&resolution["due_at"]), created(&task) + 480 * MINUTE);
    assert_eq!(resolution["state"], "running");
    // The resolution can warn again (at 384 minutes).
    assert_eq!(fixture.scan_at(created(&task) + 390 * MINUTE).await, (1, 0));

    // `low` has no first-response target: that timer goes; `none` removes them all.
    let low = fixture.patch(id, json!({"priority": "low"})).await;
    assert_eq!(low["sla"]["first_response"], Value::Null, "{low}");
    assert_eq!(low["sla"]["resolution"]["target_minutes"], 2880);
    let none = fixture.patch(id, json!({"priority": "none"})).await;
    assert_eq!(none["sla"], Value::Null, "{none}");

    // A task made before the policy starts its timers at its next priority change.
    let other = fixture.create_task("none", &[]).await;
    let other_id = other["id"].as_str().unwrap();
    let urgent = fixture.patch(other_id, json!({"priority": "urgent"})).await;
    assert_eq!(
        millis(&urgent["sla"]["first_response"]["due_at"]),
        created(&other) + 30 * MINUTE
    );
}

#[tokio::test]
async fn the_scan_warns_at_80_percent_and_breaches_at_100_percent_once_each() {
    let fixture = Fixture::new().await;
    fixture.set_policy().await;
    let (member_id, member) = fixture.add_member("agent@example.com").await;
    fixture
        .ok(
            &fixture.owner,
            "POST",
            "/webhooks",
            Some(json!({
                "name": "SLA",
                "url": "https://hooks.example.com/orbit",
                "event_types": ["task.sla_warning", "task.sla_breached"],
                "project_ids": [fixture.project_id],
            })),
        )
        .await;
    let task = fixture.create_task("urgent", &[member_id]).await;
    let id = task["id"].as_str().unwrap();
    let start = created(&task);

    assert_eq!(fixture.scan_at(start + 23 * MINUTE).await, (0, 0));
    assert_eq!(fixture.scan_at(start + 24 * MINUTE).await, (1, 0));
    assert_eq!(fixture.scan_at(start + 25 * MINUTE).await, (0, 0));
    let read = fixture.task(id).await;
    assert_eq!(read["sla"]["first_response"]["state"], "at_risk", "{read}");
    assert_eq!(fixture.scan_at(start + 30 * MINUTE).await, (0, 1));
    assert_eq!(fixture.scan_at(start + 31 * MINUTE).await, (0, 0));

    // The assignee's inbox: a warning and a breach of the first response, actor = recipient.
    let inbox = fixture.ok(&member, "GET", "/notifications", None).await;
    let notices: Vec<&Value> = inbox["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|n| n["task_id"] == id && n["kind"].as_str().unwrap().starts_with("sla_"))
        .collect();
    let mut kinds: Vec<&str> = notices
        .iter()
        .map(|n| n["kind"].as_str().unwrap())
        .collect();
    kinds.sort_unstable();
    assert_eq!(kinds, ["sla_breached", "sla_warning"], "{inbox}");
    for notice in &notices {
        assert_eq!(notice["sla_timer"], "first_response");
        assert_eq!(notice["actor_user_id"], member_id.to_string());
    }
    // The owner is no assignee.
    assert_eq!(
        fixture
            .count(
                "SELECT COUNT(*) FROM notifications WHERE recipient_user_id = $1 AND kind LIKE 'sla_%'",
                &fixture.owner_id.to_string(),
            )
            .await,
        0
    );
    // Audit events (the task's activity) and webhook deliveries.
    let activity = fixture
        .ok(
            &fixture.owner,
            "GET",
            &format!("/tasks/{id}/activity"),
            None,
        )
        .await;
    let actions: Vec<&str> = activity["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|event| event["action"].as_str().unwrap())
        .collect();
    assert!(actions.contains(&"task.sla_warning"), "{activity}");
    assert!(actions.contains(&"task.sla_breached"));
    let deliveries: Vec<(String, String)> = sqlx::query_as(
        "SELECT event_type, body FROM webhook_deliveries WHERE resource_id = $1 ORDER BY created_at, id",
    )
    .bind(id)
    .fetch_all(fixture.database.pool())
    .await
    .unwrap();
    assert_eq!(
        deliveries
            .iter()
            .map(|(t, _)| t.as_str())
            .collect::<Vec<_>>(),
        ["task.sla_warning", "task.sla_breached"]
    );
    let body: Value = serde_json::from_str(&deliveries[1].1).unwrap();
    assert_eq!(body["type"], "task.sla_breached");
    assert_eq!(body["data"]["sla"]["timer"], "first_response");
    assert_eq!(millis(&body["data"]["sla"]["due_at"]), start + 30 * MINUTE);
    assert_eq!(
        body["data"]["task"]["sla"]["first_response"]["state"],
        "breached"
    );
    assert_eq!(body["actor"]["user_id"], Value::Null);

    // A breach the scan finds before any warning sends only the breach (the resolution here).
    assert_eq!(fixture.scan_at(start + 241 * MINUTE).await, (0, 1));

    // A task without assignees notifies the owners and admins.
    let unassigned = fixture.create_task("urgent", &[]).await;
    fixture.scan_at(created(&unassigned) + 24 * MINUTE).await;
    assert_eq!(
        fixture
            .count(
                "SELECT COUNT(*) FROM notifications WHERE task_id = $1 AND kind = 'sla_warning'",
                unassigned["id"].as_str().unwrap(),
            )
            .await,
        1
    );
    let owner_inbox = fixture
        .ok(&fixture.owner, "GET", "/notifications", None)
        .await;
    assert!(
        owner_inbox["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|n| n["task_id"] == unassigned["id"] && n["kind"] == "sla_warning"),
        "{owner_inbox}"
    );
}

#[tokio::test]
async fn the_policy_follows_project_permissions_and_token_scopes() {
    let fixture = Fixture::new().await;
    let (_, member) = fixture.add_member("member@example.com").await;
    let path = format!("/projects/{}/sla", fixture.project_id);
    let empty = fixture.ok(&member, "GET", &path, None).await;
    assert_eq!(empty, json!({"targets": [], "calendar": null}));

    let body = json!({"targets": [
        {"priority": "low", "first_response_minutes": null, "resolution_minutes": 2880},
        {"priority": "urgent", "first_response_minutes": 15, "resolution_minutes": 240},
        {"priority": "medium", "first_response_minutes": null, "resolution_minutes": null},
    ]});
    let (status, _) = fixture
        .call(&member, "PUT", &path, Some(body.clone()))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let saved = fixture.ok(&fixture.owner, "PUT", &path, Some(body)).await;
    // Most urgent first; a priority without targets is left out.
    assert_eq!(
        saved,
        json!({"targets": [
            {"priority": "urgent", "first_response_minutes": 15, "resolution_minutes": 240, "business_hours": false},
            {"priority": "low", "first_response_minutes": null, "resolution_minutes": 2880, "business_hours": false},
        ], "calendar": null})
    );
    assert_eq!(fixture.ok(&member, "GET", &path, None).await, saved);
    for invalid in [
        json!({"targets": [{"priority": "none", "resolution_minutes": 10}]}),
        json!({"targets": [{"priority": "high", "resolution_minutes": 0}]}),
        json!({"targets": [{"priority": "high", "resolution_minutes": 10}, {"priority": "high", "first_response_minutes": 5}]}),
    ] {
        let (status, problem) = fixture
            .call(&fixture.owner, "PUT", &path, Some(invalid.clone()))
            .await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{invalid}: {problem}"
        );
    }

    // The public API: tasks:read reads, tasks:write writes.
    let read = fixture.token(ApiTokenScope::TasksRead).await;
    let write = fixture.token(ApiTokenScope::TasksWrite).await;
    let (status, policy) = fixture.public(&read, "GET", &path, None).await;
    assert_eq!(status, StatusCode::OK, "{policy}");
    assert_eq!(policy, saved);
    let (status, _) = fixture
        .public(&read, "PUT", &path, Some(json!({"targets": []})))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, cleared) = fixture
        .public(&write, "PUT", &path, Some(json!({"targets": []})))
        .await;
    assert_eq!(status, StatusCode::OK, "{cleared}");
    assert_eq!(cleared, json!({"targets": [], "calendar": null}));
    assert_eq!(fixture.ok(&member, "GET", &path, None).await, cleared);

    // Public task records and statuses carry the timers and the flag.
    fixture.set_policy().await;
    let task = fixture.create_task("urgent", &[]).await;
    let (status, public_task) = fixture
        .public(
            &read,
            "GET",
            &format!("/tasks/{}", task["id"].as_str().unwrap()),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{public_task}");
    assert_eq!(public_task["sla"]["first_response"]["target_minutes"], 30);
    assert_eq!(public_task["sla"]["resolution"]["state"], "running");
    let (status, statuses) = fixture
        .public(
            &read,
            "GET",
            &format!("/projects/{}/statuses", fixture.project_id),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(statuses["items"][0]["pauses_sla"], false);
    let (status, created) = fixture
        .public(
            &write,
            "POST",
            &format!("/projects/{}/statuses", fixture.project_id),
            Some(json!({"name": "Waiting", "category": "started", "pauses_sla": true})),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(created["pauses_sla"], true);
}

#[tokio::test]
async fn imports_start_no_timers_and_import_comments_are_no_first_response() {
    let fixture = Fixture::new().await;
    fixture.set_policy().await;
    let token = ApiTokenRepository::new((*fixture.database).clone())
        .create(
            fixture.workspace_id.parse().unwrap(),
            fixture.owner_id,
            "importer".to_owned(),
            vec![fixture.project_id.parse().unwrap()],
            &[ApiTokenScope::TasksWrite, ApiTokenScope::TasksImport],
            false,
            None,
            "test",
            TimestampMillis::now(),
        )
        .await
        .unwrap()
        .token;
    let status_id = fixture.status("unstarted").await;
    let (status, imported) = fixture
        .public(
            &token,
            "POST",
            "/tasks",
            Some(json!({
                "project_id": fixture.project_id, "status_id": status_id,
                "title": "From another tool", "priority": "urgent",
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{imported}");
    assert_eq!(imported["sla"], Value::Null, "{imported}");
    // Nor does a priority change through the import credential.
    let (status, changed) = fixture
        .public(
            &token,
            "PATCH",
            &format!("/tasks/{}", imported["id"].as_str().unwrap()),
            Some(json!({"priority": "high", "expected_version": imported["version"]})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{changed}");
    assert_eq!(changed["sla"], Value::Null, "{changed}");

    // A first response written through an import credential does not count.
    let task = fixture.create_task("urgent", &[]).await;
    let id = task["id"].as_str().unwrap();
    let (status, _) = fixture
        .public(
            &token,
            "POST",
            &format!("/tasks/{id}/comments"),
            Some(json!({"body": "Imported reply"})),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(
        fixture.task(id).await["sla"]["first_response"]["met_at"],
        Value::Null
    );
}

async fn create_status(fixture: &Fixture, name: &str, category: &str, pauses_sla: bool) -> Value {
    fixture
        .ok(
            &fixture.owner,
            "POST",
            &format!("/projects/{}/statuses", fixture.project_id),
            Some(json!({"name": name, "color": "#aabbcc", "category": category, "pauses_sla": pauses_sla})),
        )
        .await
}

/// Sets a task's raw due times and pause start relative to now (minutes, negative = past).
async fn shift(fixture: &Fixture, id: &str, due_in: i64, paused_for: Option<i64>) {
    let now = TimestampMillis::now().as_millis();
    sqlx::query("UPDATE task_sla_timers SET due_at = $1 WHERE task_id = $2")
        .bind(now + due_in * MINUTE)
        .bind(id)
        .execute(fixture.database.pool())
        .await
        .unwrap();
    if let Some(paused_for) = paused_for {
        sqlx::query("UPDATE task_sla_state SET paused_at = $1 WHERE task_id = $2")
            .bind(now - paused_for * MINUTE)
            .bind(id)
            .execute(fixture.database.pool())
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn a_timer_met_during_a_pause_counts_the_pause() {
    let fixture = Fixture::new().await;
    fixture.set_policy().await;
    let (_, member) = fixture.add_member("agent@example.com").await;
    let waiting = create_status(&fixture, "Waiting on customer", "started", true).await;
    let closed_waiting =
        create_status(&fixture, "Closed, awaiting confirmation", "completed", true).await;

    // A first response during a pause that began before the (raw) due time is on time.
    let task = fixture.create_task("urgent", &[]).await;
    let id = task["id"].as_str().unwrap();
    fixture.patch(id, json!({"status_id": waiting["id"]})).await;
    shift(&fixture, id, -5, Some(10)).await;
    fixture
        .ok(
            &member,
            "POST",
            &format!("/tasks/{id}/comments"),
            Some(json!({"body": "Here"})),
        )
        .await;
    let read = fixture.task(id).await;
    assert_eq!(read["sla"]["first_response"]["state"], "met", "{read}");
    assert_eq!(read["sla"]["first_response"]["breached_at"], Value::Null);

    // Closing into a pausing status while paused: the running pause counts.
    fixture
        .patch(id, json!({"status_id": closed_waiting["id"]}))
        .await;
    let read = fixture.task(id).await;
    assert_eq!(read["sla"]["resolution"]["state"], "met", "{read}");
    assert_eq!(read["sla"]["resolution"]["breached_at"], Value::Null);

    // A pause that began after the due time does not help.
    let late = fixture.create_task("urgent", &[]).await;
    let late_id = late["id"].as_str().unwrap();
    fixture
        .patch(late_id, json!({"status_id": waiting["id"]}))
        .await;
    shift(&fixture, late_id, -10, Some(5)).await;
    fixture
        .ok(
            &member,
            "POST",
            &format!("/tasks/{late_id}/comments"),
            Some(json!({"body": "Sorry"})),
        )
        .await;
    let read = fixture.task(late_id).await;
    assert_eq!(read["sla"]["first_response"]["state"], "breached", "{read}");
}

#[tokio::test]
async fn guest_and_service_account_comments_are_no_first_response() {
    let fixture = Fixture::new().await;
    fixture.set_policy().await;
    let task = fixture.create_task("urgent", &[]).await;
    let id = task["id"].as_str().unwrap();
    let (guest_id, guest) = fixture.add_member("guest@example.com").await;
    sqlx::query("UPDATE memberships SET role = 'guest' WHERE user_id = $1")
        .bind(guest_id.to_string())
        .execute(fixture.database.pool())
        .await
        .unwrap();
    let (status, _) = fixture
        .call(
            &guest,
            "POST",
            &format!("/tasks/{id}/comments"),
            Some(json!({"body": "Hi"})),
        )
        .await;
    assert!(
        !status.is_success(),
        "a guest does not see the project: {status}"
    );

    let service = ApiTokenRepository::new((*fixture.database).clone())
        .create(
            fixture.workspace_id.parse().unwrap(),
            fixture.owner_id,
            "bot".to_owned(),
            vec![fixture.project_id.parse().unwrap()],
            &[ApiTokenScope::TasksWrite],
            true,
            None,
            "test",
            TimestampMillis::now(),
        )
        .await
        .unwrap()
        .token;
    let (status, comment) = fixture
        .public(
            &service,
            "POST",
            &format!("/tasks/{id}/comments"),
            Some(json!({"body": "Automated reply"})),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{comment}");
    let read = fixture.task(id).await;
    assert_eq!(
        read["sla"]["first_response"]["met_at"],
        Value::Null,
        "{read}"
    );
}

#[tokio::test]
async fn a_status_change_moves_the_timers_of_all_its_tasks() {
    let fixture = Fixture::new().await;
    fixture.set_policy().await;
    let triage = create_status(&fixture, "Triage", "started", false).await;
    let triage_id = triage["id"].as_str().unwrap().to_owned();
    let mut ids = Vec::new();
    for _ in 0..250 {
        let task = fixture.create_task("urgent", &[]).await;
        let id = task["id"].as_str().unwrap().to_owned();
        sqlx::query("UPDATE tasks SET status_id = $1 WHERE id = $2")
            .bind(&triage_id)
            .bind(&id)
            .execute(fixture.database.pool())
            .await
            .unwrap();
        ids.push(id);
    }
    let path = format!("/projects/{}/statuses/{triage_id}", fixture.project_id);
    let mut version = triage["version"].clone();
    let mut update = |category: &str, pauses: bool| {
        let body = json!({
            "name": "Triage", "color": "#aabbcc", "category": category,
            "position": triage["position"], "pauses_sla": pauses, "expected_version": version,
        });
        version = json!(version.as_u64().unwrap() + 1);
        body
    };

    // Pausing the status pauses every task in it, in one cheap statement.
    let body = update("started", true);
    fixture.ok(&fixture.owner, "PATCH", &path, Some(body)).await;
    assert_eq!(
        total(
            &fixture,
            "SELECT COUNT(*) FROM task_sla_state WHERE paused_at IS NOT NULL"
        )
        .await,
        250
    );
    sqlx::query("UPDATE task_sla_state SET paused_at = paused_at - $1")
        .bind(10 * MINUTE)
        .execute(fixture.database.pool())
        .await
        .unwrap();
    let before = fixture.task(&ids[0]).await;
    let body = update("started", false);
    fixture.ok(&fixture.owner, "PATCH", &path, Some(body)).await;
    assert_eq!(
        total(
            &fixture,
            "SELECT COUNT(*) FROM task_sla_state WHERE paused_at IS NOT NULL"
        )
        .await,
        0
    );
    let after = fixture.task(&ids[0]).await;
    let moved = millis(&after["sla"]["resolution"]["due_at"])
        - millis(&before["sla"]["resolution"]["due_at"]);
    assert!(
        (10 * MINUTE..11 * MINUTE).contains(&moved),
        "moved by {moved} ms"
    );

    // A category change to completed resolves them all; back to started reopens the resolution.
    let body = update("completed", false);
    fixture.ok(&fixture.owner, "PATCH", &path, Some(body)).await;
    assert_eq!(
        total(
            &fixture,
            "SELECT COUNT(*) FROM task_sla_timers WHERE met_at IS NOT NULL"
        )
        .await,
        500
    );
    let body = update("started", false);
    fixture.ok(&fixture.owner, "PATCH", &path, Some(body)).await;
    assert_eq!(
        total(&fixture, "SELECT COUNT(*) FROM task_sla_timers WHERE met_at IS NOT NULL AND timer = 'first_response'").await,
        250
    );
    assert_eq!(
        total(
            &fixture,
            "SELECT COUNT(*) FROM task_sla_timers WHERE met_at IS NOT NULL AND timer = 'resolution'"
        )
        .await,
        0
    );
    let read = fixture.task(&ids[0]).await;
    assert_eq!(read["sla"]["resolution"]["state"], "running", "{read}");
}

#[tokio::test]
async fn the_scan_skips_trashed_tasks_and_a_move_out_of_the_policy_removes_timers() {
    let fixture = Fixture::new().await;
    fixture.set_policy().await;
    let task = fixture.create_task("urgent", &[]).await;
    let id = task["id"].as_str().unwrap();
    let read = fixture.task(id).await;
    fixture
        .ok(
            &fixture.owner,
            "DELETE",
            &format!("/tasks/{id}?expected_version={}", read["version"]),
            None,
        )
        .await;
    assert_eq!(fixture.scan_at(created(&task) + 300 * MINUTE).await, (0, 0));

    let other = fixture
        .ok(
            &fixture.owner,
            "POST",
            "/projects",
            Some(json!({"name": "Internal", "key": "INT", "color": "#123456"})),
        )
        .await;
    let moved = fixture.create_task("urgent", &[]).await;
    let moved_id = moved["id"].as_str().unwrap();
    let after = fixture
        .patch(moved_id, json!({"project_id": other["id"]}))
        .await;
    assert_eq!(after["sla"], Value::Null, "{after}");
    assert_eq!(
        fixture
            .count(
                "SELECT COUNT(*) FROM task_sla_timers WHERE task_id = $1",
                moved_id
            )
            .await,
        0
    );
}

#[tokio::test]
async fn assignees_who_cannot_be_told_fall_back_to_owners_and_admins() {
    let fixture = Fixture::new().await;
    fixture.set_policy().await;
    let (member_id, _) = fixture.add_member("away@example.com").await;
    let task = fixture.create_task("urgent", &[member_id]).await;
    sqlx::query("UPDATE users SET suspended_at = 1 WHERE id = $1")
        .bind(member_id.to_string())
        .execute(fixture.database.pool())
        .await
        .unwrap();
    assert_eq!(fixture.scan_at(created(&task) + 24 * MINUTE).await, (1, 0));
    let recipients: Vec<String> = sqlx::query_scalar(
        "SELECT recipient_user_id FROM notifications WHERE task_id = $1 AND kind = 'sla_warning'",
    )
    .bind(task["id"].as_str().unwrap())
    .fetch_all(fixture.database.pool())
    .await
    .unwrap();
    assert_eq!(recipients, [fixture.owner_id.to_string()]);
}

async fn total(fixture: &Fixture, sql: &'static str) -> i64 {
    sqlx::query_scalar::<_, i64>(sql)
        .fetch_one(fixture.database.pool())
        .await
        .unwrap()
}

// ---------------------------------------------------------------------------------------------
// Business hours
// ---------------------------------------------------------------------------------------------

/// The epoch milliseconds of `HH:MM` UTC on a date.
fn utc(date: chrono::NaiveDate, hour: u32, minute: u32) -> i64 {
    date.and_hms_opt(hour, minute, 0)
        .unwrap()
        .and_utc()
        .timestamp_millis()
}

/// A local time in Europe/Amsterdam (`2026-12-24T16:00`), as epoch milliseconds.
fn amsterdam(text: &str) -> i64 {
    let datetime: jiff::civil::DateTime = text.parse().unwrap();
    jiff::tz::TimeZone::get("Europe/Amsterdam")
        .unwrap()
        .to_timestamp(datetime)
        .unwrap()
        .as_millisecond()
}

async fn set_created_at(fixture: &Fixture, id: &str, at: i64) {
    sqlx::query("UPDATE tasks SET created_at = $1 WHERE id = $2")
        .bind(at)
        .bind(id)
        .execute(fixture.database.pool())
        .await
        .unwrap();
}

#[tokio::test]
async fn business_hours_timers_wait_for_the_next_opening_past_closed_days_and_holidays() {
    let fixture = Fixture::new().await;
    let path = format!("/projects/{}/sla", fixture.project_id);
    // Open one day a week, 09:00-17:00 UTC: the weekday two days from now, whose next date is a
    // holiday. A task created now waits nine days, past the closed days and the holiday.
    let today = chrono::Utc::now().date_naive();
    let holiday = today + chrono::Duration::days(2);
    let open = |week: i64| holiday + chrono::Duration::days(7 * week);
    let day = chrono::Datelike::weekday(&holiday).number_from_monday();
    let policy = fixture
        .ok(
            &fixture.owner,
            "PUT",
            &path,
            Some(json!({
                "targets": [
                    {"priority": "urgent", "first_response_minutes": 30, "resolution_minutes": 240},
                    {"priority": "high", "first_response_minutes": 60, "resolution_minutes": 1500, "business_hours": true},
                ],
                "calendar": {
                    "timezone": "UTC",
                    "schedule": [{"day": day, "start": "09:00", "end": "17:00"}],
                    "holidays": [holiday.to_string(), holiday.to_string()],
                },
            })),
        )
        .await;
    assert_eq!(policy["targets"][0]["business_hours"], false, "{policy}");
    assert_eq!(policy["targets"][1]["business_hours"], true);
    assert_eq!(
        policy["calendar"],
        json!({
            "timezone": "UTC",
            "schedule": [{"day": day, "start": "09:00", "end": "17:00"}],
            "holidays": [holiday.to_string()],
        })
    );
    assert_eq!(fixture.ok(&fixture.owner, "GET", &path, None).await, policy);

    let task = fixture.create_task("high", &[]).await;
    let first = &task["sla"]["first_response"];
    assert_eq!(first["business_hours"], true, "{task}");
    assert_eq!(millis(&first["due_at"]), utc(open(1), 10, 0));
    // The 80 % point: 12 minutes of open time before.
    assert_eq!(millis(&first["warn_at"]), utc(open(1), 9, 48));
    // 25 hours: three open days of 8 hours, then 1 hour; the 80 % point is 5 open hours earlier,
    // 1 on the last day and 4 on the day before.
    let resolution = &task["sla"]["resolution"];
    assert_eq!(millis(&resolution["due_at"]), utc(open(4), 10, 0));
    assert_eq!(millis(&resolution["warn_at"]), utc(open(3), 13, 0));

    // A 24/7 priority in the same project counts every minute.
    let urgent = fixture.create_task("urgent", &[]).await;
    let first = &urgent["sla"]["first_response"];
    assert_eq!(first["business_hours"], false);
    assert_eq!(millis(&first["due_at"]), created(&urgent) + 30 * MINUTE);
    assert_eq!(millis(&first["warn_at"]), created(&urgent) + 24 * MINUTE);

    // The scan warns at `warn_at`, not at 80 % of wall-clock time.
    let id = task["id"].as_str().unwrap();
    let warn_at = millis(&resolution["warn_at"]);
    sqlx::query("DELETE FROM task_sla_timers WHERE task_id <> $1 OR timer <> 'resolution'")
        .bind(id)
        .execute(fixture.database.pool())
        .await
        .unwrap();
    assert_ne!(
        warn_at,
        millis(&resolution["due_at"]) - 1500 * MINUTE / 5,
        "the business 80 % point differs from the wall-clock one"
    );
    assert_eq!(fixture.scan_at(warn_at - 1).await, (0, 0));
    assert_eq!(fixture.scan_at(warn_at).await, (1, 0));
    assert_eq!(
        fixture.task(id).await["sla"]["resolution"]["state"],
        "at_risk"
    );

    // A new calendar does not move existing due times; a priority change recomputes in it.
    fixture
        .ok(
            &fixture.owner,
            "PUT",
            &path,
            Some(json!({
                "targets": [
                    {"priority": "urgent", "first_response_minutes": 30, "resolution_minutes": 240, "business_hours": true},
                    {"priority": "high", "first_response_minutes": 60, "resolution_minutes": 1500, "business_hours": true},
                ],
                "calendar": {
                    "timezone": "Europe/Amsterdam",
                    "schedule": (1..=5).map(|day| json!({"day": day, "start": "09:00", "end": "17:00"})).collect::<Vec<_>>(),
                    "holidays": ["2026-12-25"],
                },
            })),
        )
        .await;
    let kept = fixture.task(id).await;
    assert_eq!(kept["sla"]["resolution"]["due_at"], resolution["due_at"]);
    // Created on Thursday 24 December at 16:00 in Amsterdam, then made urgent: the first
    // response is due at 16:30; the resolution (4 hours) has 1 hour on Thursday, Christmas and
    // the weekend are closed, so it is due on Monday 28 December at 12:00.
    let other = fixture.create_task("high", &[]).await;
    let other_id = other["id"].as_str().unwrap();
    set_created_at(&fixture, other_id, amsterdam("2026-12-24T16:00")).await;
    let moved = fixture.patch(other_id, json!({"priority": "urgent"})).await;
    let sla = &moved["sla"];
    assert_eq!(
        millis(&sla["first_response"]["due_at"]),
        amsterdam("2026-12-24T16:30"),
        "{moved}"
    );
    assert_eq!(
        millis(&sla["resolution"]["due_at"]),
        amsterdam("2026-12-28T12:00")
    );
    assert_eq!(
        millis(&sla["resolution"]["warn_at"]),
        amsterdam("2026-12-28T11:12")
    );
    assert_eq!(sla["resolution"]["business_hours"], true);
}

#[tokio::test]
async fn a_business_hours_pause_moves_due_times_by_its_open_time() {
    let fixture = Fixture::new().await;
    // Open around the clock, except the two days before today (UTC): a pause that began on the
    // first of them counts only today's time so far.
    let today = chrono::Utc::now().date_naive();
    let closed = [
        today - chrono::Duration::days(2),
        today - chrono::Duration::days(1),
    ];
    let paused_at = utc(closed[0], 0, 0);
    let today_start = utc(today, 0, 0);
    fixture
        .ok(
            &fixture.owner,
            "PUT",
            &format!("/projects/{}/sla", fixture.project_id),
            Some(json!({
                "targets": [
                    {"priority": "urgent", "first_response_minutes": 30, "resolution_minutes": 240},
                    {"priority": "high", "first_response_minutes": null, "resolution_minutes": 600, "business_hours": true},
                ],
                "calendar": {
                    "timezone": "UTC",
                    "schedule": (1..=7).map(|day| json!({"day": day, "start": "00:00", "end": "24:00"})).collect::<Vec<_>>(),
                    "holidays": closed.iter().map(ToString::to_string).collect::<Vec<_>>(),
                },
            })),
        )
        .await;
    let waiting = create_status(&fixture, "Waiting on customer", "started", true).await;
    let waiting_id = waiting["id"].as_str().unwrap();
    let unstarted = fixture.status("unstarted").await;

    // One task resumes through its own status change, the others through the status's flag.
    let mut tasks = Vec::new();
    for priority in ["high", "urgent", "high", "urgent"] {
        let task = fixture.create_task(priority, &[]).await;
        let id = task["id"].as_str().unwrap().to_owned();
        let due = millis(&task["sla"]["resolution"]["due_at"]);
        fixture.patch(&id, json!({"status_id": waiting_id})).await;
        sqlx::query("UPDATE task_sla_state SET paused_at = $1 WHERE task_id = $2")
            .bind(paused_at)
            .bind(&id)
            .execute(fixture.database.pool())
            .await
            .unwrap();
        tasks.push((id, priority, due));
    }
    let before = TimestampMillis::now().as_millis();
    fixture
        .patch(&tasks[0].0, json!({"status_id": unstarted}))
        .await;
    fixture
        .patch(&tasks[1].0, json!({"status_id": unstarted}))
        .await;
    fixture
        .ok(
            &fixture.owner,
            "PATCH",
            &format!("/projects/{}/statuses/{waiting_id}", fixture.project_id),
            Some(json!({
                "name": "Waiting on customer", "color": "#aabbcc", "category": "started",
                "position": waiting["position"], "pauses_sla": false,
                "expected_version": waiting["version"],
            })),
        )
        .await;
    let after = TimestampMillis::now().as_millis();
    for (id, priority, due) in &tasks {
        let read = fixture.task(id).await;
        let resolution = &read["sla"]["resolution"];
        assert_eq!(read["sla"]["paused"], false, "{read}");
        let moved = millis(&resolution["due_at"]) - due;
        let (paused_ms, business_ms): (i64, i64) = sqlx::query_as(
            "SELECT paused_ms, paused_business_ms FROM task_sla_state WHERE task_id = $1",
        )
        .bind(id)
        .fetch_one(fixture.database.pool())
        .await
        .unwrap();
        assert!(
            (before - paused_at..=after - paused_at).contains(&paused_ms),
            "{priority}: paused {paused_ms}"
        );
        // The two closed days do not count in business hours.
        assert!(
            (before - today_start..=after - today_start).contains(&business_ms),
            "{priority}: business {business_ms}"
        );
        if *priority == "high" {
            assert_eq!(resolution["business_hours"], true);
            assert!(
                (before - today_start..=after - today_start).contains(&moved),
                "{priority}: moved {moved}"
            );
            // The 80 % point follows: 2 open hours before the new due time (all open now).
            assert_eq!(
                millis(&resolution["warn_at"]),
                millis(&resolution["due_at"]) - 120 * MINUTE
            );
        } else {
            assert_eq!(resolution["business_hours"], false);
            assert!(
                (before - paused_at..=after - paused_at).contains(&moved),
                "{priority}: moved {moved}"
            );
        }
    }

    // A priority change keeps the business pause: due = created + target + paused business time.
    let (id, _, _) = &tasks[2];
    let read = fixture.task(id).await;
    let business_ms: i64 =
        sqlx::query_scalar("SELECT paused_business_ms FROM task_sla_state WHERE task_id = $1")
            .bind(id)
            .fetch_one(fixture.database.pool())
            .await
            .unwrap();
    fixture.patch(id, json!({"priority": "urgent"})).await;
    let recomputed = fixture.patch(id, json!({"priority": "high"})).await;
    assert_eq!(
        millis(&recomputed["sla"]["resolution"]["due_at"]),
        created(&read) + 600 * MINUTE + business_ms,
        "{recomputed}"
    );
}

#[tokio::test]
async fn business_hours_policies_are_checked() {
    let fixture = Fixture::new().await;
    let path = format!("/projects/{}/sla", fixture.project_id);
    let target = json!({"priority": "high", "resolution_minutes": 60, "business_hours": true});
    let calendar = |timezone: &str, schedule: Value, holidays: Value| json!({"timezone": timezone, "schedule": schedule, "holidays": holidays});
    let week = json!([{"day": 1, "start": "09:00", "end": "17:00"}]);
    for (body, field) in [
        // business_hours needs a calendar.
        (json!({"targets": [target]}), "business_hours"),
        (
            json!({"targets": [target], "calendar": null}),
            "business_hours",
        ),
        (
            json!({"targets": [target], "calendar": calendar("Europe/Atlantis", week.clone(), json!([]))}),
            "timezone",
        ),
        (
            json!({"targets": [], "calendar": calendar("UTC", json!([]), json!([]))}),
            "schedule",
        ),
        (
            json!({"targets": [], "calendar": calendar("UTC", json!([
                {"day": 2, "start": "09:00", "end": "12:00"},
                {"day": 2, "start": "11:30", "end": "17:00"},
            ]), json!([]))}),
            "schedule",
        ),
        (
            json!({"targets": [], "calendar": calendar("UTC", json!([{"day": 3, "start": "22:00", "end": "02:00"}]), json!([]))}),
            "schedule",
        ),
        (
            json!({"targets": [], "calendar": calendar("UTC", json!([{"day": 8, "start": "09:00", "end": "17:00"}]), json!([]))}),
            "schedule",
        ),
        (
            json!({"targets": [], "calendar": calendar("UTC", week.clone(), json!(["2026-02-30"]))}),
            "holidays",
        ),
    ] {
        let (status, problem) = fixture
            .call(&fixture.owner, "PUT", &path, Some(body.clone()))
            .await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{body}: {problem}"
        );
        assert!(
            problem.to_string().contains(field),
            "{body}: {problem} should name {field}"
        );
    }
    // The public API refuses the same, and takes a valid calendar.
    let write = fixture.token(ApiTokenScope::TasksWrite).await;
    let (status, _) = fixture
        .public(&write, "PUT", &path, Some(json!({"targets": [target]})))
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, saved) = fixture
        .public(
            &write,
            "PUT",
            &path,
            Some(
                json!({"targets": [target], "calendar": calendar("Europe/Amsterdam", json!([
                {"day": 1, "start": "13:00", "end": "17:00"},
                {"day": 1, "start": "08:30", "end": "12:00"},
                {"day": 7, "start": "00:00", "end": "24:00"},
            ]), json!(["2027-01-01", "2026-12-25"]))}),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert_eq!(
        saved["calendar"]["schedule"],
        json!([
            {"day": 1, "start": "08:30", "end": "12:00"},
            {"day": 1, "start": "13:00", "end": "17:00"},
            {"day": 7, "start": "00:00", "end": "24:00"},
        ])
    );
    assert_eq!(
        saved["calendar"]["holidays"],
        json!(["2026-12-25", "2027-01-01"])
    );
    // A policy without a calendar removes it.
    let cleared = fixture
        .ok(&fixture.owner, "PUT", &path, Some(json!({"targets": []})))
        .await;
    assert_eq!(cleared, json!({"targets": [], "calendar": null}));
}

// ---------------------------------------------------------------------------------------------
// Filter and sort
// ---------------------------------------------------------------------------------------------

/// `POST /tasks/query` ids for a filter and an order (`order_by`, `order_direction`).
async fn query_ids(
    fixture: &Fixture,
    filter: Value,
    order: (&str, &str),
    limit: usize,
) -> Vec<String> {
    let mut ids = Vec::new();
    let mut cursor = Value::Null;
    loop {
        let page = fixture
            .ok(
                &fixture.owner,
                "POST",
                "/tasks/query",
                Some(json!({
                    "filter": filter,
                    "order_by": order.0,
                    "order_direction": order.1,
                    "show_completed": "all",
                    "limit": limit,
                    "cursor": cursor,
                })),
            )
            .await;
        ids.extend(
            page["items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|task| task["id"].as_str().unwrap().to_owned()),
        );
        cursor = page["next_cursor"].clone();
        if cursor.is_null() {
            return ids;
        }
    }
}

fn sla_filter(operator: &str, states: &[&str]) -> Value {
    json!({"op": "and", "children": [{"field": "sla", "operator": operator, "value": states}]})
}

/// One task in each SLA state, by state name.
async fn tasks_in_every_state(fixture: &Fixture) -> Vec<(&'static str, String)> {
    fixture.set_policy().await;
    let waiting = create_status(fixture, "Waiting on customer", "started", true).await;
    let completed = fixture.status("completed").await;
    let now = TimestampMillis::now().as_millis();
    let mut tasks = Vec::new();
    for (state, priority) in [
        ("none", "none"),
        ("running", "urgent"),
        ("at_risk", "urgent"),
        ("breached", "urgent"),
        ("paused", "urgent"),
        ("met", "urgent"),
        ("met_late", "urgent"),
    ] {
        let task = fixture.create_task(priority, &[]).await;
        tasks.push((state, task["id"].as_str().unwrap().to_owned()));
    }
    let id = |state: &str| tasks.iter().find(|(s, _)| *s == state).unwrap().1.clone();
    let (at_risk, breached, paused, met, met_late) = (
        id("at_risk"),
        id("breached"),
        id("paused"),
        id("met"),
        id("met_late"),
    );
    let set = |sql: &'static str, id: String, at: i64| async move {
        sqlx::query(sql)
            .bind(at)
            .bind(id)
            .execute(fixture.database.pool())
            .await
            .unwrap();
    };
    // Past its 80 % point (not yet warned by the scan).
    set(
        "UPDATE task_sla_timers SET warn_at = $1 WHERE task_id = $2",
        at_risk,
        now - MINUTE,
    )
    .await;
    // Past its due time (not yet marked by the scan).
    set(
        "UPDATE task_sla_timers SET due_at = $1, warn_at = $1 WHERE task_id = $2 AND timer = 'first_response'",
        breached,
        now - MINUTE,
    )
    .await;
    // Paused: past its due time, but a paused timer does not breach.
    fixture
        .patch(&paused, json!({"status_id": waiting["id"]}))
        .await;
    set(
        "UPDATE task_sla_timers SET due_at = $1, warn_at = $1 WHERE task_id = $2",
        paused,
        now - MINUTE,
    )
    .await;
    fixture.patch(&met, json!({"status_id": completed})).await;
    set(
        "UPDATE task_sla_timers SET due_at = $1 WHERE task_id = $2 AND timer = 'first_response'",
        met_late.clone(),
        now - MINUTE,
    )
    .await;
    fixture
        .patch(&met_late, json!({"status_id": completed}))
        .await;
    tasks
}

#[tokio::test]
async fn the_sla_filter_matches_each_task_s_worst_state() {
    let fixture = Fixture::new().await;
    let tasks = tasks_in_every_state(&fixture).await;
    let id_of = |state: &str| tasks.iter().find(|(s, _)| *s == state).unwrap().1.clone();
    let sorted = |mut ids: Vec<String>| {
        ids.sort();
        ids
    };
    for (state, _) in &tasks {
        let ids = query_ids(&fixture, sla_filter("is", &[state]), ("created", "asc"), 50).await;
        assert_eq!(ids, [id_of(state)], "{state}");
    }
    // Any of several; `is_not` none of them.
    let ids = query_ids(
        &fixture,
        sla_filter("is", &["breached", "at_risk"]),
        ("created", "asc"),
        50,
    )
    .await;
    assert_eq!(
        sorted(ids),
        sorted(vec![id_of("breached"), id_of("at_risk")])
    );
    let ids = query_ids(
        &fixture,
        sla_filter("is_not", &["none", "met", "met_late"]),
        ("created", "asc"),
        50,
    )
    .await;
    assert_eq!(
        sorted(ids),
        sorted(
            ["running", "at_risk", "breached", "paused"]
                .map(id_of)
                .to_vec()
        )
    );
    // A breach the scan recorded stays `breached` (also once it is past), a warning `at_risk`.
    let (status, problem) = fixture
        .call(
            &fixture.owner,
            "POST",
            "/tasks/query",
            Some(json!({
                "filter": sla_filter("is", &["late"]),
                "order_by": "created", "order_direction": "asc", "show_completed": "all",
            })),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{problem}");
    let (status, _) = fixture
        .call(
            &fixture.owner,
            "POST",
            "/tasks/query",
            Some(json!({
                "filter": {"op": "and", "children": [{"field": "sla", "operator": "includes_any", "value": ["met"]}]},
                "order_by": "created", "order_direction": "asc", "show_completed": "all",
            })),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // The public API takes a comma-separated list.
    let read = fixture.token(ApiTokenScope::TasksRead).await;
    let (status, page) = fixture
        .public(&read, "GET", "/tasks?sla=breached,paused", None)
        .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    let ids: Vec<String> = page["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|task| task["id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        sorted(ids),
        sorted(vec![id_of("breached"), id_of("paused")])
    );
    let (status, problem) = fixture
        .public(&read, "GET", "/tasks?sla=breached,soon", None)
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{problem}");
}

#[tokio::test]
async fn sla_due_orders_by_the_earliest_open_deadline() {
    let fixture = Fixture::new().await;
    fixture.set_policy().await;
    let waiting = create_status(&fixture, "Waiting on customer", "started", true).await;
    let completed = fixture.status("completed").await;
    let now = TimestampMillis::now().as_millis();
    let mut ids = Vec::new();
    for priority in ["urgent", "urgent", "urgent", "none", "urgent", "urgent"] {
        let task = fixture.create_task(priority, &[]).await;
        ids.push(task["id"].as_str().unwrap().to_owned());
    }
    let [later, sooner, paused, no_timers, met, tied] = ids.clone().try_into().unwrap();
    let due = |id: String, first: i64, resolution: i64| {
        let pool = fixture.database.pool().clone();
        async move {
            for (timer, at) in [("first_response", first), ("resolution", resolution)] {
                sqlx::query(
                    "UPDATE task_sla_timers SET due_at = $1 WHERE task_id = $2 AND timer = $3",
                )
                .bind(at)
                .bind(&id)
                .bind(timer)
                .execute(&pool)
                .await
                .unwrap();
            }
        }
    };
    // The earliest unmet timer counts.
    due(later.clone(), now + 10 * MINUTE, now + 60 * MINUTE).await;
    due(sooner.clone(), now + 90 * MINUTE, now + 5 * MINUTE).await;
    due(tied.clone(), now + 10 * MINUTE, now + 60 * MINUTE).await;
    // Paused for an hour, due 30 minutes ago: it sorts as due in 30 minutes.
    fixture
        .patch(&paused, json!({"status_id": waiting["id"]}))
        .await;
    due(paused.clone(), now - 30 * MINUTE, now + 500 * MINUTE).await;
    sqlx::query("UPDATE task_sla_state SET paused_at = $1 WHERE task_id = $2")
        .bind(now - 60 * MINUTE)
        .bind(&paused)
        .execute(fixture.database.pool())
        .await
        .unwrap();
    // A completed task has no open timer: last, as a task without timers.
    fixture.patch(&met, json!({"status_id": completed})).await;

    let (first_tie, second_tie) = if later < tied {
        (later.clone(), tied.clone())
    } else {
        (tied.clone(), later.clone())
    };
    let (first_last, second_last) = if no_timers < met {
        (no_timers.clone(), met.clone())
    } else {
        (met.clone(), no_timers.clone())
    };
    let all = json!({"op": "and", "children": []});
    for limit in [50, 2] {
        let asc = query_ids(&fixture, all.clone(), ("sla_due", "asc"), limit).await;
        assert_eq!(
            asc,
            [
                sooner.clone(),
                first_tie.clone(),
                second_tie.clone(),
                paused.clone(),
                first_last.clone(),
                second_last.clone()
            ],
            "asc, {limit} a page"
        );
        let desc = query_ids(&fixture, all.clone(), ("sla_due", "desc"), limit).await;
        assert_eq!(
            desc,
            [
                paused.clone(),
                second_tie.clone(),
                first_tie.clone(),
                sooner.clone(),
                second_last.clone(),
                first_last.clone()
            ],
            "desc, {limit} a page"
        );
    }
    // With an `sla` filter, pages keep the first page's time for the filter and the sort.
    let open = sla_filter("is", &["running", "paused"]);
    for limit in [1, 2, 50] {
        assert_eq!(
            query_ids(&fixture, open.clone(), ("sla_due", "asc"), limit).await,
            [
                sooner.clone(),
                first_tie.clone(),
                second_tie.clone(),
                paused.clone()
            ],
            "filtered asc, {limit} a page"
        );
        assert_eq!(
            query_ids(&fixture, open.clone(), ("sla_due", "desc"), limit).await,
            [
                paused.clone(),
                second_tie.clone(),
                first_tie.clone(),
                sooner.clone()
            ],
            "filtered desc, {limit} a page"
        );
    }
    // The legacy list takes `sort=sla_due` too.
    let page = fixture
        .ok(
            &fixture.owner,
            "GET",
            &format!(
                "/tasks?project_id={}&sort=sla_due&order=asc",
                fixture.project_id
            ),
            None,
        )
        .await;
    assert_eq!(page["items"][0]["id"], sooner.as_str());

    // The public API: `sort=sla_due`, `order=asc` for the most urgent first, with cursors.
    let read = fixture.token(ApiTokenScope::TasksRead).await;
    let mut listed = Vec::new();
    let mut path = "/tasks?sort=sla_due&order=asc&limit=4".to_owned();
    loop {
        let (status, page) = fixture.public(&read, "GET", &path, None).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        listed.extend(
            page["items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|task| task["id"].as_str().unwrap().to_owned()),
        );
        match page["next_cursor"].as_str() {
            Some(cursor) => {
                path = format!("/tasks?sort=sla_due&order=asc&limit=4&cursor={cursor}");
            }
            None => break,
        }
    }
    assert_eq!(
        listed,
        [
            sooner,
            first_tie,
            second_tie,
            paused,
            first_last,
            second_last
        ]
    );
    let (status, _) = fixture.public(&read, "GET", "/tasks?sort=sla", None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn a_status_resume_moves_many_business_hours_timers_quickly() {
    use orbit_server::repositories::tasks::sla::{Calendar, Clock};

    let fixture = Fixture::new().await;
    let schedule: Vec<(u8, &str, &str)> = (1..=5).map(|day| (day, "09:00", "17:00")).collect();
    let calendar = Calendar::new("UTC", &schedule, &[]).unwrap();
    let clock = Clock::Business(&calendar);
    fixture
        .ok(
            &fixture.owner,
            "PUT",
            &format!("/projects/{}/sla", fixture.project_id),
            Some(json!({
                "targets": [{"priority": "high", "first_response_minutes": 60, "resolution_minutes": 600, "business_hours": true}],
                "calendar": {
                    "timezone": "UTC",
                    "schedule": (1..=5).map(|day| json!({"day": day, "start": "09:00", "end": "17:00"})).collect::<Vec<_>>(),
                },
            })),
        )
        .await;
    let waiting = create_status(&fixture, "Waiting on customer", "started", true).await;
    let waiting_id = waiting["id"].as_str().unwrap().to_owned();
    let now = TimestampMillis::now().as_millis();
    let day = 24 * 60 * MINUTE;
    let mut ids = Vec::new();
    for _ in 0..250 {
        let task = fixture.create_task("high", &[]).await;
        ids.push(task["id"].as_str().unwrap().to_owned());
    }
    // Paused for about 60 days: most since the same moment, every tenth a few hours apart.
    for (index, id) in ids.iter().enumerate() {
        let paused_at = if index % 10 == 0 {
            now - 60 * day + (index as i64) * 60 * MINUTE
        } else {
            now - 60 * day
        };
        sqlx::query("UPDATE tasks SET status_id = $1 WHERE id = $2")
            .bind(&waiting_id)
            .bind(id)
            .execute(fixture.database.pool())
            .await
            .unwrap();
        sqlx::query("UPDATE task_sla_state SET paused_at = $1 WHERE task_id = $2")
            .bind(paused_at)
            .bind(id)
            .execute(fixture.database.pool())
            .await
            .unwrap();
    }
    let rows_before: Vec<(String, String, i64, i64)> = sqlx::query_as(
        "SELECT t.task_id, t.timer, t.due_at, s.paused_at FROM task_sla_timers t \
         JOIN task_sla_state s ON s.task_id = t.task_id",
    )
    .fetch_all(fixture.database.pool())
    .await
    .unwrap();
    assert_eq!(rows_before.len(), 500);

    let before = TimestampMillis::now().as_millis();
    let started = std::time::Instant::now();
    fixture
        .ok(
            &fixture.owner,
            "PATCH",
            &format!("/projects/{}/statuses/{waiting_id}", fixture.project_id),
            Some(json!({
                "name": "Waiting on customer", "color": "#aabbcc", "category": "started",
                "position": waiting["position"], "pauses_sla": false,
                "expected_version": waiting["version"],
            })),
        )
        .await;
    let elapsed = started.elapsed();
    let after = TimestampMillis::now().as_millis();
    assert!(
        elapsed < std::time::Duration::from_secs(2),
        "the resume took {elapsed:?}"
    );

    for (task_id, timer, due_before, paused_at) in rows_before {
        let (due_at, warn_at, target): (i64, i64, i64) = sqlx::query_as(
            "SELECT due_at, warn_at, target_minutes FROM task_sla_timers WHERE task_id = $1 AND timer = $2",
        )
        .bind(&task_id)
        .bind(&timer)
        .fetch_one(fixture.database.pool())
        .await
        .unwrap();
        let low = clock.add(due_before, clock.between(paused_at, before));
        let high = clock.add(due_before, clock.between(paused_at, after));
        assert!(
            (low..=high).contains(&due_at),
            "{task_id} {timer}: {due_at} not in {low}..={high}"
        );
        assert_eq!(warn_at, clock.sub(due_at, target * MINUTE / 5));
        let (paused, business): (Option<i64>, i64) = sqlx::query_as(
            "SELECT paused_at, paused_business_ms FROM task_sla_state WHERE task_id = $1",
        )
        .bind(&task_id)
        .fetch_one(fixture.database.pool())
        .await
        .unwrap();
        assert_eq!(paused, None);
        assert!(
            (clock.between(paused_at, before)..=clock.between(paused_at, after))
                .contains(&business),
            "{task_id}: business pause {business}"
        );
    }
}
