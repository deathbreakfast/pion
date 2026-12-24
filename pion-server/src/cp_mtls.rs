//! Control-plane mTLS CA for `POST /api/parton/enroll/sign-csr`.
//!
//! At boot `pion-server` installs [`NeutrinoSecretResolver`] as Pion's process-wide
//! [`pion::SecretResolver`] and calls [`apply_cp_mtls_ca`], which reads the CA from env:
//!
//! - `PION_CP_MTLS_CA_PEM_PATH`: file holding the CA certificate PEM.
//! - `PION_CP_MTLS_CA_KEY_SECRET_ID`: Neutrino secret holding the CA private key.
//! - `PION_CP_MTLS_CA_KEY_SECRET_VERSION`: optional; when unset, the secret's current version.
//! - `PION_CP_MTLS_CA_KEY_FIELD`: key in the sealed JSON, default `private_key_pem`.
//!
//! With neither the path nor the secret id set, the CA stays cleared and sign-csr answers `501`.
//! On `SIGHUP` the binary calls [`apply_cp_mtls_ca`] again, which re-reads the certificate file
//! and, unless the version is pinned, picks up the secret's newest version after a rotation.

use std::sync::Arc;

use anyhow::{bail, Context};
use async_trait::async_trait;
use neutrino::{list_secrets, SecretId, ValenceSealedStore};
use pion::{CpMtlsCa, CpMtlsCaKeyRef, SecretResolver};
use serde_json::Value;
use valence::Valence;

/// Env var naming the CA certificate PEM file.
pub const ENV_CA_PEM_PATH: &str = "PION_CP_MTLS_CA_PEM_PATH";
/// Env var naming the Neutrino secret that holds the CA private key.
pub const ENV_CA_KEY_SECRET_ID: &str = "PION_CP_MTLS_CA_KEY_SECRET_ID";
/// Env var pinning the CA key's secret version (unset: current version).
pub const ENV_CA_KEY_SECRET_VERSION: &str = "PION_CP_MTLS_CA_KEY_SECRET_VERSION";
/// Env var naming the key in the sealed JSON that holds the CA private key PEM.
pub const ENV_CA_KEY_FIELD: &str = "PION_CP_MTLS_CA_KEY_FIELD";
/// Default for [`ENV_CA_KEY_FIELD`], matching Gluon's sealed CA key shape.
pub const DEFAULT_CA_KEY_FIELD: &str = "private_key_pem";

/// Resolves Pion secret refs by unsealing the pinned version from Neutrino.
pub struct NeutrinoSecretResolver;

#[async_trait]
impl SecretResolver for NeutrinoSecretResolver {
    async fn resolve_secret_root_field(
        &self,
        valence: &Valence,
        secret_id: &str,
        version: i64,
        field: &str,
    ) -> Result<String, anyhow::Error> {
        let store = ValenceSealedStore {
            valence: Arc::new(valence.clone()),
            request_actor: None,
        };
        let revealed = store
            .reveal_at_version(&SecretId(secret_id.to_string()), version)
            .await
            .map_err(|e| anyhow::anyhow!("reveal {secret_id} v{version} from neutrino: {e}"))?;
        extract_json_field(revealed.plaintext.as_slice(), field)
            .with_context(|| format!("secret {secret_id} v{version}"))
    }
}

/// Installs [`NeutrinoSecretResolver`] unless a resolver is already installed.
pub fn install_secret_resolver() {
    if pion::set_default_secret_resolver(Arc::new(NeutrinoSecretResolver)).is_err() {
        tracing::debug!("a pion secret resolver was already installed; keeping it");
    }
}

/// Reads a non-empty string `field` from a JSON-object secret. Errors never echo the plaintext.
fn extract_json_field(plaintext: &[u8], field: &str) -> anyhow::Result<String> {
    let v: Value = serde_json::from_slice(plaintext)
        .map_err(|_| anyhow::anyhow!("sealed plaintext is not JSON"))?;
    match v.get(field).and_then(Value::as_str) {
        Some(s) if !s.is_empty() => Ok(s.to_string()),
        Some(_) => bail!("field `{field}` is empty"),
        None => bail!("field `{field}` is missing"),
    }
}

/// CA settings read from env.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CpMtlsCaEnv {
    /// Path to the CA certificate PEM.
    pub ca_pem_path: String,
    /// Neutrino secret id of the CA key.
    pub secret_id: String,
    /// Pinned secret version, or `None` for the current one.
    pub version: Option<i64>,
    /// Key in the sealed JSON.
    pub field: String,
}

fn env_trimmed(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

impl CpMtlsCaEnv {
    /// Reads the CA settings. `Ok(None)` when neither the PEM path nor the secret id is set.
    ///
    /// # Errors
    ///
    /// Returns an error when only one of the two is set, or the version is not a positive integer.
    pub fn from_env() -> anyhow::Result<Option<Self>> {
        let path = env_trimmed(ENV_CA_PEM_PATH);
        let secret_id = env_trimmed(ENV_CA_KEY_SECRET_ID);
        let (ca_pem_path, secret_id) = match (path, secret_id) {
            (None, None) => return Ok(None),
            (Some(p), Some(s)) => (p, s),
            (Some(_), None) => bail!("{ENV_CA_PEM_PATH} is set but {ENV_CA_KEY_SECRET_ID} is not"),
            (None, Some(_)) => bail!("{ENV_CA_KEY_SECRET_ID} is set but {ENV_CA_PEM_PATH} is not"),
        };
        let version = match env_trimmed(ENV_CA_KEY_SECRET_VERSION) {
            None => None,
            Some(v) => match v.parse::<i64>() {
                Ok(n) if n > 0 => Some(n),
                _ => bail!("{ENV_CA_KEY_SECRET_VERSION} must be a positive integer, got `{v}`"),
            },
        };
        let field =
            env_trimmed(ENV_CA_KEY_FIELD).unwrap_or_else(|| DEFAULT_CA_KEY_FIELD.to_string());
        Ok(Some(Self {
            ca_pem_path,
            secret_id,
            version,
            field,
        }))
    }
}

/// Strips Neutrino's record-table prefix so `neutrino_secret:abc` and `abc` compare equal.
fn bare_secret_id(id: &str) -> &str {
    id.strip_prefix("neutrino_secret:").unwrap_or(id)
}

/// Current version of `secret_id`, read from Neutrino metadata (nothing is unsealed).
async fn current_secret_version(valence: &Valence, secret_id: &str) -> anyhow::Result<i64> {
    let want = bare_secret_id(secret_id);
    let rows = list_secrets(valence, None)
        .await
        .map_err(|e| anyhow::anyhow!("list neutrino secrets: {e}"))?;
    rows.iter()
        .find(|r| bare_secret_id(&r.id) == want)
        .map(|r| r.current_version)
        .with_context(|| format!("neutrino secret {secret_id} not found"))
}

/// Builds the CA from env: `Ok(None)` when it is not configured.
///
/// # Errors
///
/// Returns an error when the env is incomplete, the PEM file is unreadable or holds no
/// certificate, or the secret's current version cannot be read.
pub async fn load_cp_mtls_ca(valence: &Valence) -> anyhow::Result<Option<CpMtlsCa>> {
    let Some(cfg) = CpMtlsCaEnv::from_env()? else {
        return Ok(None);
    };
    let ca_cert_pem = std::fs::read_to_string(&cfg.ca_pem_path)
        .with_context(|| format!("read {ENV_CA_PEM_PATH}={}", cfg.ca_pem_path))?;
    if !ca_cert_pem.contains("-----BEGIN CERTIFICATE-----") {
        bail!("{} holds no PEM CERTIFICATE", cfg.ca_pem_path);
    }
    let version = match cfg.version {
        Some(v) => v,
        None => current_secret_version(valence, &cfg.secret_id).await?,
    };
    Ok(Some(CpMtlsCa::new(
        ca_cert_pem,
        CpMtlsCaKeyRef {
            secret_id: cfg.secret_id,
            version,
            field: cfg.field,
        },
    )))
}

/// Installs the CA from env with [`pion::set_cp_mtls_ca`], or clears it when env leaves it unset.
///
/// # Errors
///
/// Returns the [`load_cp_mtls_ca`] error and leaves the installed CA unchanged.
pub async fn apply_cp_mtls_ca(valence: &Valence) -> anyhow::Result<()> {
    if let Some(ca) = load_cp_mtls_ca(valence).await? {
        tracing::info!(
            secret_id = %ca.ca_key.secret_id,
            version = ca.ca_key.version,
            "cp_mtls CA installed; sign-csr is enabled"
        );
        pion::set_cp_mtls_ca(ca);
    } else {
        tracing::info!("cp_mtls CA not configured; sign-csr answers 501");
        pion::clear_cp_mtls_ca();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use std::net::SocketAddr;
    use std::sync::Arc;

    use axum::body::Body;
    use axum::extract::connect_info::ConnectInfo;
    use axum::http::{header, Request, StatusCode};
    use axum::Router;
    use neutrino::secret_store::{PutSecretRequest, SecretStore};
    use rcgen::{CertificateParams, DnType, IsCa, KeyPair, KeyUsagePurpose};
    use serial_test::serial;
    use tower::ServiceExt;
    use valence::Valence;

    use super::*;

    const ALL_ENV: &[&str] = &[
        ENV_CA_PEM_PATH,
        ENV_CA_KEY_SECRET_ID,
        ENV_CA_KEY_SECRET_VERSION,
        ENV_CA_KEY_FIELD,
    ];

    fn clear_env() {
        for name in ALL_ENV {
            std::env::remove_var(name);
        }
    }

    struct Fixture {
        app: Router,
        valence: Valence,
    }

    async fn fixture() -> Fixture {
        clear_env();
        if std::env::var_os("NEUTRINO_MASTER_KEY").is_none() {
            std::env::set_var("NEUTRINO_MASTER_KEY", "0".repeat(64));
        }
        let boot = pion::valence_bootstrap::bootstrap_sqlite_memory()
            .await
            .unwrap();
        let valence = boot.valence("pion_server_cp_mtls_test").unwrap();
        let app = crate::app(crate::AppState {
            router: Arc::clone(&boot.router),
            default_backend_key: boot.default_backend_key.clone(),
            metrics_handle: crate::prometheus_handle(),
        });
        install_secret_resolver();
        Fixture { app, valence }
    }

    struct Ca {
        cert_pem: String,
        key_pem: String,
    }

    fn make_ca(cn: &str) -> Ca {
        let key = KeyPair::generate().unwrap();
        let mut params = CertificateParams::default();
        params.distinguished_name.push(DnType::CommonName, cn);
        params.is_ca = IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        params.key_usages = vec![KeyUsagePurpose::KeyCertSign];
        Ca {
            cert_pem: params.self_signed(&key).unwrap().pem(),
            key_pem: key.serialize_pem(),
        }
    }

    fn store(valence: &Valence) -> ValenceSealedStore {
        ValenceSealedStore {
            valence: Arc::new(valence.clone()),
            request_actor: None,
        }
    }

    async fn seal(valence: &Valence, plaintext: &Value) -> (String, i64) {
        let r = store(valence)
            .put(PutSecretRequest {
                name: "cp_mtls_ca_key".to_string(),
                scope_path: "/pion-server/test/cp_mtls_ca".to_string(),
                kind: "cp_mtls_ca_key".to_string(),
                plaintext: serde_json::to_vec(plaintext).unwrap(),
                owner_actor: "system".to_string(),
            })
            .await
            .unwrap();
        (r.id.0, r.version)
    }

    fn csr(node_id: &str) -> String {
        let key = KeyPair::generate().unwrap();
        let mut params = CertificateParams::default();
        params.distinguished_name.push(DnType::CommonName, node_id);
        params.serialize_request(&key).unwrap().pem().unwrap()
    }

    async fn post_sign_csr(f: &Fixture, node_id: &str) -> (StatusCode, String) {
        let (id, token) = pion::create_host_enrollment(
            &f.valence,
            "127.0.0.1".to_string(),
            "local-default".to_string(),
            "default".to_string(),
            86_400,
        )
        .await
        .unwrap();
        let body =
            serde_json::json!({"enrollment_id": id, "token": token, "csr_pem": csr(node_id)});
        let mut req = Request::builder()
            .method("POST")
            .uri("/api/parton/enroll/sign-csr")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();
        req.extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 40_000))));
        let res = f.app.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
            .await
            .unwrap();
        (status, String::from_utf8(bytes.to_vec()).unwrap())
    }

    #[test]
    #[serial]
    fn env_unset_means_not_configured() {
        clear_env();
        assert_eq!(CpMtlsCaEnv::from_env().unwrap(), None);
    }

    #[test]
    #[serial]
    fn half_configured_env_is_an_error() {
        clear_env();
        std::env::set_var(ENV_CA_PEM_PATH, "/tmp/ca.pem");
        let err = CpMtlsCaEnv::from_env().unwrap_err().to_string();
        assert!(err.contains(ENV_CA_KEY_SECRET_ID), "{err}");
        clear_env();
        std::env::set_var(ENV_CA_KEY_SECRET_ID, "neutrino_secret:x");
        let err = CpMtlsCaEnv::from_env().unwrap_err().to_string();
        assert!(err.contains(ENV_CA_PEM_PATH), "{err}");
        clear_env();
    }

    #[test]
    #[serial]
    fn version_must_be_positive_and_field_defaults() {
        clear_env();
        std::env::set_var(ENV_CA_PEM_PATH, "/tmp/ca.pem");
        std::env::set_var(ENV_CA_KEY_SECRET_ID, "neutrino_secret:x");
        let cfg = CpMtlsCaEnv::from_env().unwrap().unwrap();
        assert_eq!(cfg.version, None);
        assert_eq!(cfg.field, DEFAULT_CA_KEY_FIELD);
        std::env::set_var(ENV_CA_KEY_SECRET_VERSION, "0");
        assert!(CpMtlsCaEnv::from_env().is_err());
        std::env::set_var(ENV_CA_KEY_SECRET_VERSION, "3");
        std::env::set_var(ENV_CA_KEY_FIELD, "pem");
        let cfg = CpMtlsCaEnv::from_env().unwrap().unwrap();
        assert_eq!(cfg.version, Some(3));
        assert_eq!(cfg.field, "pem");
        clear_env();
    }

    #[test]
    fn missing_field_does_not_echo_plaintext() {
        let err = extract_json_field(br#"{"other":"s3cret-value"}"#, "private_key_pem")
            .unwrap_err()
            .to_string();
        assert!(err.contains("missing"), "{err}");
        assert!(!err.contains("s3cret-value"));
        let err = extract_json_field(b"s3cret-value", "f")
            .unwrap_err()
            .to_string();
        assert!(!err.contains("s3cret-value"));
    }

    #[tokio::test]
    #[serial]
    async fn resolver_unseals_the_pinned_version() {
        let f = fixture().await;
        let (id, version) =
            seal(&f.valence, &serde_json::json!({"private_key_pem": "pem-1"})).await;
        let got = NeutrinoSecretResolver
            .resolve_secret_root_field(&f.valence, &id, version, "private_key_pem")
            .await
            .unwrap();
        assert_eq!(got, "pem-1");
        let err = NeutrinoSecretResolver
            .resolve_secret_root_field(&f.valence, &id, version, "absent")
            .await
            .unwrap_err();
        assert!(!format!("{err:#}").contains("pem-1"));
    }

    #[tokio::test]
    #[serial]
    async fn unpinned_version_follows_rotation() {
        let f = fixture().await;
        let ca = make_ca("rotation ca");
        let dir = tempfile::tempdir().unwrap();
        let pem_path = dir.path().join("ca.pem");
        std::fs::write(&pem_path, &ca.cert_pem).unwrap();
        let (id, v1) = seal(
            &f.valence,
            &serde_json::json!({"private_key_pem": ca.key_pem}),
        )
        .await;
        std::env::set_var(ENV_CA_PEM_PATH, &pem_path);
        std::env::set_var(ENV_CA_KEY_SECRET_ID, &id);

        let loaded = load_cp_mtls_ca(&f.valence).await.unwrap().unwrap();
        assert_eq!(loaded.ca_key.version, v1);

        let rotated = store(&f.valence)
            .rotate(
                &SecretId(id.clone()),
                serde_json::to_vec(&serde_json::json!({"private_key_pem": "pem-2"})).unwrap(),
                "system",
            )
            .await
            .unwrap();
        let reloaded = load_cp_mtls_ca(&f.valence).await.unwrap().unwrap();
        assert_eq!(reloaded.ca_key.version, rotated.version);
        assert!(rotated.version > v1);

        std::env::set_var(ENV_CA_KEY_SECRET_VERSION, v1.to_string());
        let pinned = load_cp_mtls_ca(&f.valence).await.unwrap().unwrap();
        assert_eq!(pinned.ca_key.version, v1);
        clear_env();
    }

    #[tokio::test]
    #[serial]
    async fn sign_csr_signs_with_env_ca_and_answers_501_without_it() {
        let f = fixture().await;
        let ca = make_ca("pion-server test ca");
        let dir = tempfile::tempdir().unwrap();
        let pem_path = dir.path().join("ca.pem");
        std::fs::write(&pem_path, &ca.cert_pem).unwrap();
        let (id, _) = seal(
            &f.valence,
            &serde_json::json!({"private_key_pem": ca.key_pem}),
        )
        .await;

        std::env::set_var(ENV_CA_PEM_PATH, &pem_path);
        std::env::set_var(ENV_CA_KEY_SECRET_ID, &id);
        apply_cp_mtls_ca(&f.valence).await.unwrap();
        let (status, body) = post_sign_csr(&f, "node-env-ca").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let json: Value = serde_json::from_str(&body).unwrap();
        assert!(json["cert_pem"]
            .as_str()
            .unwrap()
            .starts_with("-----BEGIN CERTIFICATE-----"));
        assert_eq!(json["chain_pem"].as_str(), Some(ca.cert_pem.as_str()));

        clear_env();
        apply_cp_mtls_ca(&f.valence).await.unwrap();
        let (status, _) = post_sign_csr(&f, "node-no-ca").await;
        assert_eq!(status, StatusCode::NOT_IMPLEMENTED);
    }

    #[tokio::test]
    #[serial]
    async fn failed_reload_keeps_the_installed_ca() {
        let f = fixture().await;
        let ca = make_ca("keep ca");
        let dir = tempfile::tempdir().unwrap();
        let pem_path = dir.path().join("ca.pem");
        std::fs::write(&pem_path, &ca.cert_pem).unwrap();
        let (id, _) = seal(
            &f.valence,
            &serde_json::json!({"private_key_pem": ca.key_pem}),
        )
        .await;
        std::env::set_var(ENV_CA_PEM_PATH, &pem_path);
        std::env::set_var(ENV_CA_KEY_SECRET_ID, &id);
        apply_cp_mtls_ca(&f.valence).await.unwrap();

        std::fs::write(&pem_path, "not a cert").unwrap();
        assert!(apply_cp_mtls_ca(&f.valence).await.is_err());
        let (status, body) = post_sign_csr(&f, "node-keep").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        clear_env();
        pion::clear_cp_mtls_ca();
    }
}
