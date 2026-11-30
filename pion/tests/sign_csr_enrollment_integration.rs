//! `POST /api/parton/enroll/sign-csr` through [`pion::runtime::parton_router`] on in-memory Valence:
//! enrollment token check, CA from a host-installed [`pion::CpMtlsCa`] whose key comes from a
//! [`pion::SecretResolver`], and the route staying open when `PION_REQUIRE_CLIENT_CERT` is on.

#![cfg(feature = "runtime")]
// Integration tests use `.expect()` / `.unwrap()` for brevity on fixtures.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::net::SocketAddr;
use std::sync::{Arc, Once};

use async_trait::async_trait;
use axum::body::Body;
use axum::extract::connect_info::ConnectInfo;
use axum::http::{header, Request, StatusCode};
use axum::Router;
use pion::generated::{PionAgentHostEnrollment, PionAgentHostEnrollmentStatus};
use pion::runtime::{parton_router, HasValenceRouter};
use pion::{
    clear_cp_mtls_ca, create_host_enrollment, revoke_host_enrollment, set_cp_mtls_ca,
    set_default_secret_resolver, CpMtlsCa, CpMtlsCaKeyRef, SecretResolver,
};
use rcgen::{CertificateParams, DistinguishedName, DnType, IsCa, KeyPair, KeyUsagePurpose};
use serial_test::serial;
use tower::ServiceExt;
use valence::{DatabaseRouter, Model, Valence};

const CA_SECRET_ID: &str = "neutrino_secret:cp_mtls_ca";
const CA_KEY_FIELD: &str = "private_key_pem";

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

struct TestCa {
    cert_pem: String,
    key_pem: String,
}

fn test_ca() -> &'static TestCa {
    static CA: std::sync::OnceLock<TestCa> = std::sync::OnceLock::new();
    CA.get_or_init(|| {
        let key = KeyPair::generate().unwrap();
        let mut params = CertificateParams::default();
        params
            .distinguished_name
            .push(DnType::CommonName, "sign-csr test ca");
        params.is_ca = IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        params.key_usages = vec![KeyUsagePurpose::KeyCertSign];
        TestCa {
            cert_pem: params.self_signed(&key).unwrap().pem(),
            key_pem: key.serialize_pem(),
        }
    })
}

/// Stands in for Neutrino: returns the test CA key for the configured secret only.
struct CaKeyResolver;

#[async_trait]
impl SecretResolver for CaKeyResolver {
    async fn resolve_secret_root_field(
        &self,
        _valence: &Valence,
        secret_id: &str,
        version: i64,
        field: &str,
    ) -> Result<String, anyhow::Error> {
        anyhow::ensure!(
            secret_id == CA_SECRET_ID && version == 1 && field == CA_KEY_FIELD,
            "unexpected secret {secret_id} v{version} field {field}"
        );
        Ok(test_ca().key_pem.clone())
    }
}

fn install_ca() {
    static RESOLVER: Once = Once::new();
    RESOLVER.call_once(|| {
        assert!(set_default_secret_resolver(Arc::new(CaKeyResolver)).is_ok());
    });
    set_cp_mtls_ca(CpMtlsCa::new(
        test_ca().cert_pem.clone(),
        CpMtlsCaKeyRef {
            secret_id: CA_SECRET_ID.to_string(),
            version: 1,
            field: CA_KEY_FIELD.to_string(),
        },
    ));
}

fn csr(node_id: &str) -> String {
    let key = KeyPair::generate().unwrap();
    let mut params = CertificateParams::default();
    params.distinguished_name = DistinguishedName::new();
    params.distinguished_name.push(DnType::CommonName, node_id);
    params.serialize_request(&key).unwrap().pem().unwrap()
}

struct Harness {
    app: Router,
    valence: Valence,
}

async fn harness() -> Harness {
    let boot = pion::valence_bootstrap::bootstrap_sqlite_memory()
        .await
        .unwrap();
    let valence = boot.valence("sign_csr_integration").unwrap();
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

async fn post_sign_csr(
    app: &Router,
    peer: [u8; 4],
    body: &serde_json::Value,
) -> (StatusCode, String) {
    let mut req = Request::builder()
        .method("POST")
        .uri("/api/parton/enroll/sign-csr")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(serde_json::to_vec(body).unwrap()))
        .unwrap();
    req.extensions_mut()
        .insert(ConnectInfo(SocketAddr::from((peer, 40_000))));
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
        .await
        .unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

async fn ticket_status(valence: &Valence, id: &str) -> PionAgentHostEnrollmentStatus {
    PionAgentHostEnrollment::get(id, valence, valence::use_!("**Test:** Fixture **Pion Agent Host Enrollment** read for `tests` so the suite can assert sign-csr leaves the ticket pending. CI and developers running the suite only."))
        .await
        .unwrap()
        .expect("enrollment row")
        .status()
        .clone()
}

#[tokio::test]
#[serial]
async fn valid_token_gets_a_cert_and_ticket_stays_pending() {
    let h = harness().await;
    install_ca();
    let (id, token) = enroll(&h.valence).await;

    let (status, body) = post_sign_csr(
        &h.app,
        [127, 0, 0, 1],
        &serde_json::json!({"enrollment_id": id, "token": token, "csr_pem": csr("node-sign-ok")}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let json: serde_json::Value = serde_json::from_str(&body).unwrap();
    let cert_pem = json["cert_pem"].as_str().unwrap();
    assert!(cert_pem.starts_with("-----BEGIN CERTIFICATE-----"));
    assert_eq!(
        json["chain_pem"].as_str(),
        Some(test_ca().cert_pem.as_str())
    );
    assert_eq!(
        ticket_status(&h.valence, &id).await,
        PionAgentHostEnrollmentStatus::Pending
    );
}

#[tokio::test]
#[serial]
async fn route_skips_the_client_cert_gate() {
    let h = harness().await;
    install_ca();
    let (id, token) = enroll(&h.valence).await;

    std::env::set_var("PION_REQUIRE_CLIENT_CERT", "1");
    let (status, body) = post_sign_csr(
        &h.app,
        [127, 0, 0, 1],
        &serde_json::json!({"enrollment_id": id, "token": token, "csr_pem": csr("node-no-cert")}),
    )
    .await;
    std::env::remove_var("PION_REQUIRE_CLIENT_CERT");
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
#[serial]
async fn wrong_secret_is_rejected() {
    let h = harness().await;
    install_ca();
    let (id, token) = enroll(&h.valence).await;
    let wrong = format!("{}.wrongsecret", token.rsplit_once('.').unwrap().0);

    let (status, body) = post_sign_csr(
        &h.app,
        [127, 0, 0, 1],
        &serde_json::json!({"enrollment_id": id, "token": wrong, "csr_pem": csr("node-bad-secret")}),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body, "enrollment rejected");
}

#[tokio::test]
#[serial]
async fn wrong_source_ip_is_rejected() {
    let h = harness().await;
    install_ca();
    let (id, token) = enroll(&h.valence).await;

    let (status, _) = post_sign_csr(
        &h.app,
        [10, 0, 0, 9],
        &serde_json::json!({"enrollment_id": id, "token": token, "csr_pem": csr("node-bad-ip")}),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
#[serial]
async fn revoked_ticket_is_rejected() {
    let h = harness().await;
    install_ca();
    let (id, token) = enroll(&h.valence).await;
    revoke_host_enrollment(&h.valence, &id).await.unwrap();

    let (status, _) = post_sign_csr(
        &h.app,
        [127, 0, 0, 1],
        &serde_json::json!({"enrollment_id": id, "token": token, "csr_pem": csr("node-revoked")}),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
#[serial]
async fn enrollment_id_must_match_token() {
    let h = harness().await;
    install_ca();
    let (_id, token) = enroll(&h.valence).await;

    let (status, _) = post_sign_csr(
        &h.app,
        [127, 0, 0, 1],
        &serde_json::json!({"enrollment_id": "someone-else", "token": token, "csr_pem": csr("node-mismatch")}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
#[serial]
async fn bad_csr_is_a_bad_request() {
    let h = harness().await;
    install_ca();
    let (id, token) = enroll(&h.valence).await;

    let (status, _) = post_sign_csr(
        &h.app,
        [127, 0, 0, 1],
        &serde_json::json!({"enrollment_id": id, "token": token, "csr_pem": "not a csr"}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
#[serial]
async fn no_installed_ca_answers_not_implemented() {
    let h = harness().await;
    clear_cp_mtls_ca();
    let (id, token) = enroll(&h.valence).await;

    let (status, _) = post_sign_csr(
        &h.app,
        [127, 0, 0, 1],
        &serde_json::json!({"enrollment_id": id, "token": token, "csr_pem": csr("node-no-ca")}),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_IMPLEMENTED);
}
