//! `POST /api/parton/enroll/report-failure` through [`pion::runtime::parton_router`] on in-memory
//! Valence: a new agent's own failure lands on its pending ticket as `last_error`, redacted, and
//! bad tokens, mismatched ids and claimed tickets leave the ticket alone.

#![cfg(feature = "runtime")]
// Integration tests use `.expect()` / `.unwrap()` for brevity on fixtures.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::net::SocketAddr;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::connect_info::ConnectInfo;
use axum::http::{header, Request, StatusCode};
use axum::Router;
use chrono::Utc;
use pion::generated::{PionAgentHostEnrollment, PionAgentHostEnrollmentStatus};
use pion::runtime::{parton_router, HasValenceRouter};
use pion::{
    create_host_enrollment, ingest_agent_heartbeat, report_agent_enrollment_failure,
    ContainerStatusSummary, EnrollmentError, HostCapabilities, NodeHeartbeatReport,
};
use serial_test::serial;
use tower::ServiceExt;
use valence::{DatabaseRouter, Model, Valence};

#[derive(Clone)]
struct AppState {
    router: Arc<DatabaseRouter>,
    default_backend_key: String,
}

impl HasValenceRouter for AppState {
    fn valence_router(&self) -> Arc<DatabaseRouter> {
        Arc::clone(&self.router)
    }

    fn default_backend_key(&self) -> &str {
        &self.default_backend_key
    }
}

struct Harness {
    app: Router,
    valence: Valence,
}

async fn harness() -> Harness {
    let boot = pion::valence_bootstrap::bootstrap_sqlite_memory()
        .await
        .unwrap();
    let valence = boot.valence("report_failure_integration").unwrap();
    let state = AppState {
        router: Arc::clone(&boot.router),
        default_backend_key: boot.default_backend_key.clone(),
    };
    Harness {
        app: Router::new()
            .merge(parton_router::<AppState>())
            .with_state(state),
        valence,
    }
}

async fn enroll(valence: &Valence) -> (String, String) {
    create_host_enrollment(
        valence,
        "127.0.0.1".to_string(),
        "local-default".to_string(),
        "default".to_string(),
        86_400,
    )
    .await
    .unwrap()
}

async fn post_report(app: &Router, body: &serde_json::Value) -> (StatusCode, String) {
    let mut req = Request::builder()
        .method("POST")
        .uri("/api/parton/enroll/report-failure")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(serde_json::to_vec(body).unwrap()))
        .unwrap();
    req.extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 40_000))));
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
        .await
        .unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

async fn load_ticket(valence: &Valence, id: &str) -> PionAgentHostEnrollment {
    PionAgentHostEnrollment::get(id, valence, valence::use_!("**Test:** Fixture **Pion Agent Host Enrollment** read for `tests` so the suite can assert the agent-reported failure saved on the ticket. CI and developers running the suite only."))
        .await
        .unwrap()
        .expect("enrollment row")
}

fn first_heartbeat(node_id: &str, token: String) -> NodeHeartbeatReport {
    NodeHeartbeatReport {
        node_id: node_id.to_string(),
        cell_id: "local-default".to_string(),
        capabilities: HostCapabilities {
            hostname: format!("{node_id}.local"),
            arch: "x86_64".to_string(),
            cpu_logical: 4,
            memory_bytes: 8 * 1024 * 1024 * 1024,
            mounts: vec![],
            labels: serde_json::json!({}),
        },
        containers: common::containers_from_summary(ContainerStatusSummary {
            running: 1,
            exited: 0,
            unhealthy: 0,
        }),
        observed_at: Utc::now(),
        enrollment_token: Some(token),
        applied_directive_token: None,
        apply_failed: None,
    }
}

#[tokio::test]
#[serial]
async fn agent_failure_is_saved_redacted_and_ticket_stays_pending() {
    let h = harness().await;
    let (id, token) = enroll(&h.valence).await;
    let secret = token.rsplit_once('.').unwrap().1.to_string();

    std::env::set_var("PION_REQUIRE_CLIENT_CERT", "1");
    let (status, body) = post_report(
        &h.app,
        &serde_json::json!({
            "enrollment_id": id,
            "token": token,
            "error": format!("health check failed: docker not running (token {token}, secret {secret})"),
        }),
    )
    .await;
    std::env::remove_var("PION_REQUIRE_CLIENT_CERT");
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");

    let row = load_ticket(&h.valence, &id).await;
    assert_eq!(*row.status(), PionAgentHostEnrollmentStatus::Pending);
    let last_error = row.last_error().cloned().expect("last_error");
    assert_eq!(
        last_error,
        "agent: health check failed: docker not running (token [redacted] secret [redacted]"
    );
    assert!(!last_error.contains(&secret));
    assert!(row.last_error_at().is_some());
}

#[tokio::test]
#[serial]
async fn wrong_secret_is_rejected_and_nothing_is_saved() {
    let h = harness().await;
    let (id, token) = enroll(&h.valence).await;
    let wrong = format!("{}.wrongsecret", token.rsplit_once('.').unwrap().0);

    let (status, body) = post_report(
        &h.app,
        &serde_json::json!({"enrollment_id": id, "token": wrong, "error": "boom"}),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body, "enrollment rejected");

    let row = load_ticket(&h.valence, &id).await;
    assert!(row.last_error().is_none());
    assert!(row.last_error_at().is_none());
}

#[tokio::test]
#[serial]
async fn enrollment_id_must_match_token() {
    let h = harness().await;
    let (_, token) = enroll(&h.valence).await;
    let (other_id, _) = enroll(&h.valence).await;

    let (status, body) = post_report(
        &h.app,
        &serde_json::json!({"enrollment_id": other_id, "token": token, "error": "boom"}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body, "enrollment_id does not match token");
    assert!(load_ticket(&h.valence, &other_id)
        .await
        .last_error()
        .is_none());
}

#[tokio::test]
#[serial]
async fn claimed_ticket_is_not_overwritten() {
    let h = harness().await;
    let (id, token) = enroll(&h.valence).await;
    ingest_agent_heartbeat(
        &first_heartbeat("agent-node-report-claimed", token.clone()),
        Some("127.0.0.1"),
        &h.valence,
    )
    .await
    .unwrap();

    let (status, _) = post_report(
        &h.app,
        &serde_json::json!({"enrollment_id": id, "token": token, "error": "late failure"}),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let row = load_ticket(&h.valence, &id).await;
    assert_eq!(*row.status(), PionAgentHostEnrollmentStatus::Claimed);
    assert!(row.last_error().is_none());
}

#[tokio::test]
async fn library_call_saves_message_and_returns_ticket_id() {
    let v = common::test_valence("pion_report_failure_library").await;
    let (id, token) = enroll(&v).await;

    let got = report_agent_enrollment_failure(&v, &token, "", Some("127.0.0.1"))
        .await
        .unwrap();
    assert_eq!(got, id);
    assert_eq!(
        load_ticket(&v, &id).await.last_error().map(String::as_str),
        Some("agent: unspecified failure")
    );

    let err = report_agent_enrollment_failure(&v, "  ", "boom", Some("127.0.0.1"))
        .await
        .unwrap_err();
    assert!(matches!(err, EnrollmentError::TokenRequired));
}
