//! Signs Parton agent certificate signing requests (CSRs) with the deployment's control-plane mTLS
//! CA, so a freshly enrolled host can present a client certificate on the `:8443` mTLS frontend.
//!
//! The host application installs the CA once at startup with [`set_cp_mtls_ca`]: the CA
//! certificate (the deployment's `cp_mtls_ca_pem`) and a reference to the CA private key sealed in
//! Neutrino. The key is resolved through the process-wide [`crate::SecretResolver`] each time a CSR
//! is signed and is never stored by Pion.
//!
//! [`sign_enrollment_csr`] checks the agent's enrollment token through the same verify path as
//! heartbeat ingest, then issues a short-lived client certificate (24 h by default). It backs
//! `POST /api/parton/enroll/sign-csr` on [`crate::runtime::parton_router`].

use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use anyhow::Context;
use rcgen::{
    CertificateParams, CertificateSigningRequestParams, DistinguishedName, DnType,
    ExtendedKeyUsagePurpose, IsCa, KeyPair, KeyUsagePurpose, SerialNumber,
};
use valence::Valence;

use super::agent_enrollment::{verify_enrollment_for_csr, EnrollmentError};

/// Default lifetime of an issued client certificate (24 hours).
pub const DEFAULT_CP_MTLS_CERT_TTL: Duration = Duration::from_hours(24);

/// Backdating applied to `not_before` so small clock skew between hosts does not reject a new
/// certificate.
const NOT_BEFORE_SKEW: Duration = Duration::from_mins(5);

/// Neutrino secret holding the CA private key (PEM, PKCS#8) in one field of its sealed JSON.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CpMtlsCaKeyRef {
    /// Neutrino secret id (for example `neutrino_secret:…`).
    pub secret_id: String,
    /// Secret version to read.
    pub version: i64,
    /// Key in the decrypted JSON whose value is the CA private key PEM.
    pub field: String,
}

/// Control-plane mTLS CA used to sign agent CSRs. Install with [`set_cp_mtls_ca`].
#[derive(Debug, Clone)]
pub struct CpMtlsCa {
    /// CA certificate PEM (the deployment's `cp_mtls_ca_pem`). Returned as `chain_pem`.
    pub ca_cert_pem: String,
    /// Where the matching CA private key is sealed.
    pub ca_key: CpMtlsCaKeyRef,
    /// Lifetime of issued client certificates.
    pub cert_ttl: Duration,
}

impl CpMtlsCa {
    /// CA with the default certificate lifetime ([`DEFAULT_CP_MTLS_CERT_TTL`]).
    #[must_use]
    pub fn new(ca_cert_pem: impl Into<String>, ca_key: CpMtlsCaKeyRef) -> Self {
        Self {
            ca_cert_pem: ca_cert_pem.into(),
            ca_key,
            cert_ttl: DEFAULT_CP_MTLS_CERT_TTL,
        }
    }
}

static CP_MTLS_CA: RwLock<Option<Arc<CpMtlsCa>>> = RwLock::new(None);

/// Installs (or replaces, for CA rotation) the process-wide CA used by [`sign_enrollment_csr`].
///
/// Until one is installed, CSR signing answers [`SignCsrError::NotConfigured`] and the HTTP route
/// returns `501`, which Parton treats as "no sign-csr endpoint" and keeps heartbeating.
pub fn set_cp_mtls_ca(ca: CpMtlsCa) {
    *CP_MTLS_CA.write().unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(ca));
}

/// Removes the installed CA; later CSR signing answers [`SignCsrError::NotConfigured`].
pub fn clear_cp_mtls_ca() {
    *CP_MTLS_CA.write().unwrap_or_else(PoisonError::into_inner) = None;
}

fn installed_cp_mtls_ca() -> Option<Arc<CpMtlsCa>> {
    CP_MTLS_CA
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

/// Signed client certificate returned to the agent (`{cert_pem, chain_pem?}` on the wire).
#[derive(Debug, Clone, serde::Serialize)]
pub struct SignedClientCert {
    /// Leaf certificate PEM.
    pub cert_pem: String,
    /// Issuing CA certificate PEM, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chain_pem: Option<String>,
}

/// Why a CSR was not signed.
#[derive(Debug, thiserror::Error)]
pub enum SignCsrError {
    /// No CA installed with [`set_cp_mtls_ca`], or no [`crate::SecretResolver`] to unseal its key.
    #[error("client certificate signing is not configured")]
    NotConfigured,
    /// The request's `enrollment_id` is not the id inside its token.
    #[error("enrollment_id does not match the enrollment token")]
    EnrollmentIdMismatch,
    /// The enrollment token was rejected.
    #[error(transparent)]
    Enrollment(EnrollmentError),
    /// The CSR did not parse, its signature did not verify, or it asked for unsupported extensions.
    #[error("invalid CSR: {0}")]
    InvalidCsr(String),
    /// The CSR subject has no common name (the agent's node id).
    #[error("CSR subject has no common name")]
    MissingCommonName,
    /// The CA key could not be resolved, the CA material did not parse, or signing failed.
    #[error(transparent)]
    Internal(anyhow::Error),
}

impl SignCsrError {
    /// HTTP status for the sign-csr route: `400`, `401`, `501` or `500`.
    #[must_use]
    pub const fn http_status_hint(&self) -> u16 {
        match self {
            Self::NotConfigured => 501,
            Self::EnrollmentIdMismatch | Self::InvalidCsr(_) | Self::MissingCommonName => 400,
            Self::Enrollment(EnrollmentError::Internal(_)) | Self::Internal(_) => 500,
            Self::Enrollment(_) => 401,
        }
    }
}

/// Verifies `token` for `enrollment_id` and signs `csr_pem` with the installed CA.
///
/// The token goes through the heartbeat verify path (pending, unexpired, matching hash and,
/// when enabled, source IP) but the ticket is **not** claimed: the agent's first heartbeat still
/// claims it. The issued certificate carries only the CSR's common name, is not a CA, allows
/// client authentication only and lives for the CA's `cert_ttl`.
///
/// # Errors
///
/// Returns [`SignCsrError`]; see its variants. Use [`SignCsrError::http_status_hint`] to map to HTTP.
pub async fn sign_enrollment_csr(
    valence: &Valence,
    enrollment_id: &str,
    token: &str,
    csr_pem: &str,
    peer_ip: Option<&str>,
) -> Result<SignedClientCert, SignCsrError> {
    let Some(ca) = installed_cp_mtls_ca() else {
        return Err(SignCsrError::NotConfigured);
    };
    let Some(resolver) = crate::default_secret_resolver() else {
        tracing::error!(
            target: "security.enroll",
            "cp_mtls CA is installed but no secret resolver is set; cannot unseal the CA key"
        );
        return Err(SignCsrError::NotConfigured);
    };

    let verified_id = verify_enrollment_for_csr(valence, token, peer_ip)
        .await
        .map_err(SignCsrError::Enrollment)?;
    if verified_id != enrollment_id.trim() {
        return Err(SignCsrError::EnrollmentIdMismatch);
    }

    let ca_key_pem = resolver
        .resolve_secret_root_field(
            valence,
            &ca.ca_key.secret_id,
            ca.ca_key.version,
            &ca.ca_key.field,
        )
        .await
        .context("resolve cp_mtls CA key from Neutrino")
        .map_err(SignCsrError::Internal)?;
    let signed = sign_client_csr(csr_pem, &ca.ca_cert_pem, &ca_key_pem, ca.cert_ttl)?;
    tracing::info!(
        target: "security.enroll",
        enrollment_id = %verified_id,
        "signed agent client certificate"
    );
    Ok(signed)
}

/// Signs `csr_pem` with the CA in `ca_cert_pem` / `ca_key_pem`, valid for `ttl`.
///
/// Only the CSR's common name and public key are used; any other requested attributes or SANs
/// are dropped. `chain_pem` is the CA certificate.
///
/// # Errors
///
/// [`SignCsrError::InvalidCsr`] / [`SignCsrError::MissingCommonName`] for a bad CSR, and
/// [`SignCsrError::Internal`] when the CA material does not parse or signing fails.
pub fn sign_client_csr(
    csr_pem: &str,
    ca_cert_pem: &str,
    ca_key_pem: &str,
    ttl: Duration,
) -> Result<SignedClientCert, SignCsrError> {
    let csr = CertificateSigningRequestParams::from_pem(csr_pem)
        .map_err(|e| SignCsrError::InvalidCsr(e.to_string()))?;
    let common_name = csr
        .params
        .distinguished_name
        .get(&DnType::CommonName)
        .cloned()
        .ok_or(SignCsrError::MissingCommonName)?;
    if dn_value_is_blank(&common_name) {
        return Err(SignCsrError::MissingCommonName);
    }

    let ca_key = KeyPair::from_pem(ca_key_pem)
        .context("parse cp_mtls CA private key")
        .map_err(SignCsrError::Internal)?;
    // `from_ca_cert_pem` keeps the CA's subject (with its string types) and subject key id, so the
    // leaf's issuer and authority key id match the real CA certificate. Re-signing it with the
    // CA key only builds rcgen's issuer handle; that copy is never returned.
    let issuer = CertificateParams::from_ca_cert_pem(ca_cert_pem)
        .context("parse cp_mtls CA certificate")
        .and_then(|params| {
            params
                .self_signed(&ca_key)
                .context("load cp_mtls CA issuer")
        })
        .map_err(SignCsrError::Internal)?;

    let mut params = CertificateParams::default();
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, common_name);
    params.distinguished_name = dn;
    params.is_ca = IsCa::ExplicitNoCa;
    params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
    params.use_authority_key_identifier_extension = true;
    params.serial_number = Some(random_serial());
    let now = time::OffsetDateTime::now_utc();
    params.not_before = now - NOT_BEFORE_SKEW;
    params.not_after = time::Duration::try_from(ttl)
        .ok()
        .and_then(|ttl| now.checked_add(ttl))
        .ok_or_else(|| {
            SignCsrError::Internal(anyhow::anyhow!("cp_mtls cert_ttl is out of range"))
        })?;

    let cert = params
        .signed_by(&csr.public_key, &issuer, &ca_key)
        .context("sign agent client certificate")
        .map_err(SignCsrError::Internal)?;
    Ok(SignedClientCert {
        cert_pem: cert.pem(),
        chain_pem: Some(ca_cert_pem.to_string()),
    })
}

fn dn_value_is_blank(value: &rcgen::DnValue) -> bool {
    use rcgen::DnValue;
    match value {
        DnValue::Utf8String(s) => s.trim().is_empty(),
        DnValue::PrintableString(s) => s.as_str().trim().is_empty(),
        DnValue::Ia5String(s) => s.as_str().trim().is_empty(),
        DnValue::TeletexString(s) => s.as_str().trim().is_empty(),
        _ => false,
    }
}

/// Random positive 16-byte serial with a non-zero leading byte.
fn random_serial() -> SerialNumber {
    let mut bytes: [u8; 16] = rand::random();
    bytes[0] = (bytes[0] & 0x7f) | 0x40;
    SerialNumber::from_slice(&bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rcgen::{DnValue, Ia5String, PrintableString, SanType};
    use rustls_pki_types::{CertificateDer, UnixTime};
    use x509_parser::prelude::{FromDer, ParsedExtension, X509Certificate};

    struct TestCa {
        cert_pem: String,
        key_pem: String,
    }

    fn test_ca() -> TestCa {
        let key = KeyPair::generate().unwrap();
        let mut params = CertificateParams::default();
        let mut dn = DistinguishedName::new();
        dn.push(
            DnType::OrganizationName,
            DnValue::PrintableString(PrintableString::try_from("Unified Field").unwrap()),
        );
        dn.push(DnType::CommonName, "cp mtls test ca");
        params.distinguished_name = dn;
        params.is_ca = IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
        let cert = params.self_signed(&key).unwrap();
        TestCa {
            cert_pem: cert.pem(),
            key_pem: key.serialize_pem(),
        }
    }

    fn csr_for(cn: Option<&str>, sans: Vec<SanType>) -> String {
        let key = KeyPair::generate().unwrap();
        let mut params = CertificateParams::default();
        params.subject_alt_names = sans;
        params.distinguished_name = DistinguishedName::new();
        if let Some(cn) = cn {
            params.distinguished_name.push(DnType::CommonName, cn);
        }
        params.serialize_request(&key).unwrap().pem().unwrap()
    }

    fn der_of(pem_str: &str) -> Vec<u8> {
        use base64::Engine;
        let body: String = pem_str
            .lines()
            .filter(|l| !l.starts_with("-----"))
            .collect();
        base64::engine::general_purpose::STANDARD
            .decode(body)
            .unwrap()
    }

    fn chains_to(ca_pem: &str, leaf_pem: &str) -> bool {
        let ca_der = CertificateDer::from(der_of(ca_pem));
        let leaf_der = CertificateDer::from(der_of(leaf_pem));
        let anchor = webpki::anchor_from_trusted_cert(&ca_der).unwrap();
        let leaf = webpki::EndEntityCert::try_from(&leaf_der).unwrap();
        leaf.verify_for_usage(
            webpki::ALL_VERIFICATION_ALGS,
            &[anchor],
            &[],
            UnixTime::now(),
            webpki::KeyUsage::client_auth(),
            None,
            None,
        )
        .is_ok()
    }

    #[test]
    fn signed_cert_chains_to_ca_for_client_auth() {
        let ca = test_ca();
        let csr = csr_for(Some("node-a"), vec![]);
        let signed =
            sign_client_csr(&csr, &ca.cert_pem, &ca.key_pem, DEFAULT_CP_MTLS_CERT_TTL).unwrap();
        assert_eq!(signed.chain_pem.as_deref(), Some(ca.cert_pem.as_str()));

        assert!(
            chains_to(&ca.cert_pem, &signed.cert_pem),
            "leaf chains to the CA for client auth"
        );
    }

    #[test]
    fn signed_cert_keeps_only_cn_and_is_short_lived_leaf() {
        let ca = test_ca();
        let csr = csr_for(
            Some("node-b"),
            vec![SanType::DnsName(
                Ia5String::try_from("evil.example").unwrap(),
            )],
        );
        let ttl = Duration::from_hours(1);
        let signed = sign_client_csr(&csr, &ca.cert_pem, &ca.key_pem, ttl).unwrap();
        let der = der_of(&signed.cert_pem);
        let (_, cert) = X509Certificate::from_der(&der).unwrap();

        let cns: Vec<_> = cert
            .subject()
            .iter_common_name()
            .map(|cn| cn.as_str().unwrap().to_string())
            .collect();
        assert_eq!(cns, vec!["node-b".to_string()]);
        assert_eq!(cert.subject().iter().count(), 1, "subject is CN only");
        assert!(cert.subject_alternative_name().unwrap().is_none());
        let bc = cert.basic_constraints().unwrap().map(|e| e.value.ca);
        assert_ne!(bc, Some(true), "leaf must not be a CA");
        let eku = cert.extended_key_usage().unwrap().unwrap().value;
        assert!(eku.client_auth && !eku.server_auth);

        let lifetime =
            cert.validity().not_after.timestamp() - cert.validity().not_before.timestamp();
        let expected = i64::try_from((ttl + NOT_BEFORE_SKEW).as_secs()).unwrap();
        assert!((lifetime - expected).abs() <= 2, "lifetime {lifetime}");
    }

    #[test]
    fn default_ttl_is_one_day() {
        let ca = CpMtlsCa::new(
            "pem",
            CpMtlsCaKeyRef {
                secret_id: "neutrino_secret:ca".into(),
                version: 1,
                field: "private_key_pem".into(),
            },
        );
        assert_eq!(ca.cert_ttl, Duration::from_hours(24));
    }

    #[test]
    fn authority_key_id_matches_ca_subject_key_id() {
        let ca = test_ca();
        let signed = sign_client_csr(
            &csr_for(Some("node-c"), vec![]),
            &ca.cert_pem,
            &ca.key_pem,
            DEFAULT_CP_MTLS_CERT_TTL,
        )
        .unwrap();
        let ca_der = der_of(&ca.cert_pem);
        let (_, ca_cert) = X509Certificate::from_der(&ca_der).unwrap();
        let ski = ca_cert
            .extensions()
            .iter()
            .find_map(|e| match e.parsed_extension() {
                ParsedExtension::SubjectKeyIdentifier(k) => Some(k.0.to_vec()),
                _ => None,
            })
            .unwrap();
        let leaf_der = der_of(&signed.cert_pem);
        let (_, leaf) = X509Certificate::from_der(&leaf_der).unwrap();
        let aki = leaf
            .extensions()
            .iter()
            .find_map(|e| match e.parsed_extension() {
                ParsedExtension::AuthorityKeyIdentifier(a) => {
                    a.key_identifier.as_ref().map(|k| k.0.to_vec())
                }
                _ => None,
            })
            .unwrap();
        assert_eq!(aki, ski);
        assert_eq!(leaf.issuer().as_raw(), ca_cert.subject().as_raw());
    }

    #[test]
    fn tampered_csr_is_rejected() {
        let ca = test_ca();
        let csr = csr_for(Some("node-d"), vec![]);
        let mut der = der_of(&csr);
        // Flip a byte inside the subject so the CSR signature no longer verifies.
        let pos = der.windows(6).position(|w| w == b"node-d").unwrap();
        der[pos] = b'm';
        let tampered = {
            use base64::Engine;
            format!(
                "-----BEGIN CERTIFICATE REQUEST-----\n{}\n-----END CERTIFICATE REQUEST-----\n",
                base64::engine::general_purpose::STANDARD.encode(der)
            )
        };
        let err = sign_client_csr(
            &tampered,
            &ca.cert_pem,
            &ca.key_pem,
            DEFAULT_CP_MTLS_CERT_TTL,
        )
        .unwrap_err();
        assert!(matches!(err, SignCsrError::InvalidCsr(_)), "{err:?}");
        assert_eq!(err.http_status_hint(), 400);
    }

    #[test]
    fn garbage_csr_is_rejected() {
        let ca = test_ca();
        let err = sign_client_csr(
            "not a csr",
            &ca.cert_pem,
            &ca.key_pem,
            DEFAULT_CP_MTLS_CERT_TTL,
        )
        .unwrap_err();
        assert!(matches!(err, SignCsrError::InvalidCsr(_)), "{err:?}");
    }

    #[test]
    fn csr_without_common_name_is_rejected() {
        let ca = test_ca();
        let err = sign_client_csr(
            &csr_for(None, vec![]),
            &ca.cert_pem,
            &ca.key_pem,
            DEFAULT_CP_MTLS_CERT_TTL,
        )
        .unwrap_err();
        assert!(matches!(err, SignCsrError::MissingCommonName), "{err:?}");
    }

    #[test]
    fn cert_signed_with_the_wrong_ca_key_does_not_chain() {
        let ca = test_ca();
        let other = test_ca();
        // rcgen cannot tell the key does not match the CA certificate; the result must not verify.
        let signed = sign_client_csr(
            &csr_for(Some("node-e"), vec![]),
            &ca.cert_pem,
            &other.key_pem,
            DEFAULT_CP_MTLS_CERT_TTL,
        )
        .unwrap();
        assert!(!chains_to(&ca.cert_pem, &signed.cert_pem));
    }

    #[test]
    fn status_hints() {
        assert_eq!(SignCsrError::NotConfigured.http_status_hint(), 501);
        assert_eq!(SignCsrError::EnrollmentIdMismatch.http_status_hint(), 400);
        assert_eq!(SignCsrError::MissingCommonName.http_status_hint(), 400);
        assert_eq!(
            SignCsrError::Enrollment(EnrollmentError::TokenMismatch).http_status_hint(),
            401
        );
        assert_eq!(
            SignCsrError::Enrollment(EnrollmentError::Internal(anyhow::anyhow!("db")))
                .http_status_hint(),
            500
        );
        assert_eq!(
            SignCsrError::Internal(anyhow::anyhow!("x")).http_status_hint(),
            500
        );
    }
}
