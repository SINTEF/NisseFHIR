use std::sync::{Arc, RwLock};

use anyhow::{Context, Result};
use axum::http::{HeaderMap, header};
use jsonwebtoken::{
    Algorithm, DecodingKey, DecodingKeyKind, Validation, decode, decode_header,
    jwk::{AlgorithmParameters, Jwk, JwkSet},
};
use serde::{Deserialize, Serialize};

use crate::error::AppError;

// ---------------------------------------------------------------------------
// Auth configuration variants
// ---------------------------------------------------------------------------

/// JWT verification configuration.
#[derive(Clone)]
pub enum AuthConfig {
    /// Single static key (HMAC secret or asymmetric PEM).
    Static(StaticKeyConfig),
    /// Keys fetched from a JWKS endpoint with background refresh.
    Jwks(JwksConfig),
}

impl std::fmt::Debug for AuthConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Static(_) => f.write_str("AuthConfig::Static(…)"),
            Self::Jwks(_) => f.write_str("AuthConfig::Jwks(…)"),
        }
    }
}

/// Convenience constructors that produce a `Static` variant (backward-compat).
impl AuthConfig {
    pub fn from_hmac_secret(algorithm: Algorithm, secret: &str) -> Result<Self> {
        let validation = build_validation(algorithm, None, None);
        Ok(Self::Static(StaticKeyConfig {
            decoding_key: Arc::new(
                DecodingKey::from_secret(secret.as_bytes()).context("invalid HMAC secret")?,
            ),
            validation: Arc::new(validation),
        }))
    }

    pub fn from_rsa_pem(algorithm: Algorithm, pem: &str) -> Result<Self> {
        let validation = build_validation(algorithm, None, None);
        Ok(Self::Static(StaticKeyConfig::from_rsa_pem(
            pem, validation,
        )?))
    }
}

// --- Static key config ---

#[derive(Clone)]
pub struct StaticKeyConfig {
    pub decoding_key: Arc<DecodingKey>,
    pub validation: Arc<Validation>,
}

impl StaticKeyConfig {
    pub fn new(
        algorithm: Algorithm,
        secret: &str,
        issuer: Option<&str>,
        audience: Option<&str>,
    ) -> Result<Self> {
        let validation = build_validation(algorithm, issuer, audience);
        Ok(Self {
            decoding_key: Arc::new(
                DecodingKey::from_secret(secret.as_bytes()).context("invalid HMAC secret")?,
            ),
            validation: Arc::new(validation),
        })
    }

    /// Load an RSA public key, rejecting any modulus shorter than
    /// [`MIN_RSA_MODULUS_BITS`].
    pub fn from_rsa_pem(pem: &str, validation: Validation) -> Result<Self> {
        let key = DecodingKey::from_rsa_pem(pem.as_bytes())
            .context("failed to parse RSA public key PEM")?;
        let bits = rsa_modulus_bits(&key).context("failed to read the RSA public key modulus")?;
        if bits < MIN_RSA_MODULUS_BITS {
            anyhow::bail!(
                "RSA public key is {bits} bits; at least {MIN_RSA_MODULUS_BITS} bits are required"
            );
        }
        Ok(Self {
            decoding_key: Arc::new(key),
            validation: Arc::new(validation),
        })
    }
}

// --- JWKS config ---

#[derive(Clone)]
pub struct JwksConfig {
    pub key_store: Arc<RwLock<JwkSet>>,
    pub jwks_uri: String,
    pub refresh_secs: u64,
    pub issuer: Option<String>,
    pub audience: Option<String>,
}

// ---------------------------------------------------------------------------
// Claims & access context
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Claims {
    pub sub: Option<String>,
    pub tenant: Option<String>,
    pub scope: Option<String>,
    pub resource_types: Option<Vec<String>>,
    pub exp: Option<u64>,
}

#[derive(Clone, Debug)]
pub struct AccessContext {
    pub tenant_id: String,
    /// The authenticated JWT subject. This is deliberately distinct from the
    /// tenant: one subject may act in a shared tenant.
    pub subject_id: String,
    pub can_read: bool,
    pub can_write: bool,
    pub can_auditlog: bool,
    pub resource_allow_list: Option<Vec<String>>,
}

impl AccessContext {
    pub fn can_access_resource_type(&self, resource_type: &str) -> bool {
        match &self.resource_allow_list {
            Some(allow) => allow.iter().any(|x| x.eq_ignore_ascii_case(resource_type)),
            None => true,
        }
    }
}

// ---------------------------------------------------------------------------
// Token verification
// ---------------------------------------------------------------------------

/// Why a request failed authentication: a small, fixed set so it can label
/// metrics and logs whatever a client sends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuthFailure {
    /// No `Authorization` header.
    Missing,
    /// Not a `Bearer` token, or not a decodable JWT.
    Malformed,
    Expired,
    /// The signature (or the algorithm it claims) does not verify.
    BadSignature,
    /// JWKS mode: no usable key has the token's `kid`.
    UnknownKid,
    /// Signed and current, but a required or configured claim (`sub`, `iss`,
    /// `aud`, `nbf`, `exp`) is missing or does not match.
    InvalidClaims,
    /// The JWKS key store could not be read (a server fault, not the client's).
    KeyStoreUnavailable,
}

impl AuthFailure {
    pub fn code(self) -> &'static str {
        match self {
            Self::Missing => "missing",
            Self::Malformed => "malformed",
            Self::Expired => "expired",
            Self::BadSignature => "bad-signature",
            Self::UnknownKid => "unknown-kid",
            Self::InvalidClaims => "invalid-claims",
            Self::KeyStoreUnavailable => "key-store-unavailable",
        }
    }

    fn from_jwt_error(error: &jsonwebtoken::errors::Error) -> Self {
        use jsonwebtoken::errors::ErrorKind;
        match error.kind() {
            ErrorKind::ExpiredSignature => Self::Expired,
            ErrorKind::InvalidSignature | ErrorKind::InvalidAlgorithm => Self::BadSignature,
            ErrorKind::InvalidIssuer
            | ErrorKind::InvalidAudience
            | ErrorKind::InvalidSubject
            | ErrorKind::ImmatureSignature
            | ErrorKind::MissingRequiredClaim(_) => Self::InvalidClaims,
            _ => Self::Malformed,
        }
    }
}

pub fn extract_access_context(
    headers: &HeaderMap,
    cfg: &AuthConfig,
) -> Result<AccessContext, AppError> {
    authenticate(headers, cfg).map_err(|failure| match failure {
        AuthFailure::KeyStoreUnavailable => {
            AppError::Internal("JWKS key store lock poisoned".into())
        }
        _ => AppError::Unauthorized,
    })
}

/// Verify the bearer token and derive the access context, reporting why
/// verification failed.
pub fn authenticate(headers: &HeaderMap, cfg: &AuthConfig) -> Result<AccessContext, AuthFailure> {
    let authorization = headers
        .get(header::AUTHORIZATION)
        .ok_or(AuthFailure::Missing)?;
    let token = authorization
        .to_str()
        .ok()
        .and_then(|v| v.strip_prefix("Bearer "))
        .ok_or(AuthFailure::Malformed)?;

    let claims = match cfg {
        AuthConfig::Static(sc) => {
            decode::<Claims>(token, &sc.decoding_key, &sc.validation)
                .map_err(|error| AuthFailure::from_jwt_error(&error))?
                .claims
        }
        AuthConfig::Jwks(jc) => verify_with_jwks(token, jc)?,
    };

    // A subject is required for every protected request.  Tenant-less tokens
    // retain the historical single-tenant behaviour, but tenant-only tokens
    // are not attributable and must not be accepted.
    let subject_id = claims.sub.ok_or(AuthFailure::InvalidClaims)?;
    let tenant_id = claims.tenant.unwrap_or_else(|| subject_id.clone());
    let scope = claims.scope.as_deref().unwrap_or("");
    let can_read = scope
        .split_whitespace()
        .any(|s| s.eq_ignore_ascii_case("read"));
    let can_write = scope
        .split_whitespace()
        .any(|s| s.eq_ignore_ascii_case("write"));
    let can_auditlog = scope
        .split_whitespace()
        .any(|s| s.eq_ignore_ascii_case("auditlog"));

    Ok(AccessContext {
        tenant_id,
        subject_id,
        can_read,
        can_write,
        can_auditlog,
        resource_allow_list: claims.resource_types,
    })
}

// ---------------------------------------------------------------------------
// JWKS-specific verification
// ---------------------------------------------------------------------------

fn verify_with_jwks(token: &str, cfg: &JwksConfig) -> Result<Claims, AuthFailure> {
    let header = decode_header(token).map_err(|_| AuthFailure::Malformed)?;
    let kid = header.kid.as_deref().ok_or(AuthFailure::Malformed)?;

    let key_store = cfg
        .key_store
        .read()
        .map_err(|_| AuthFailure::KeyStoreUnavailable)?;
    let jwk = key_store.find(kid).ok_or(AuthFailure::UnknownKid)?;

    // Re-check every key at use time, not only when the set is installed: a
    // set is accepted when at least one key is usable, so it may also carry
    // keys that must never verify a token (EC, too-short RSA, …).
    let (algorithm, decoding_key) = usable_key(jwk).ok_or(AuthFailure::UnknownKid)?;

    let mut validation = Validation::new(algorithm);
    validation.validate_exp = true;
    if let Some(ref iss) = cfg.issuer {
        validation.set_issuer(&[iss]);
    }
    if let Some(ref aud) = cfg.audience {
        validation.set_audience(&[aud]);
    }

    decode::<Claims>(token, &decoding_key, &validation)
        .map_err(|error| AuthFailure::from_jwt_error(&error))
        .map(|td| td.claims)
}

/// Minimum RSA modulus size accepted for JWT verification, for static PEM
/// keys and JWKS keys alike.
///
/// NSA advisory PP-26-4956 (December 2026) treats RSA under 3072 bits and
/// elliptic curves under P-384 as at risk. NisseFHIR goes further and only
/// accepts RSA-4096 or larger. Elliptic-curve and EdDSA keys are not accepted
/// at all: `jsonwebtoken` has no P-521 (`ES512`) support.
pub const MIN_RSA_MODULUS_BITS: usize = 4096;

/// Derive the JWT algorithm from a JWK's metadata or key type.
///
/// Only RSA algorithms are accepted from a JWKS: a JWKS publishes public
/// keys, so symmetric (`oct`) keys have no place there, and elliptic-curve
/// and Edwards keys are below the accepted strength (see
/// [`MIN_RSA_MODULUS_BITS`]).
fn algorithm_for_jwk(jwk: &Jwk) -> Option<Algorithm> {
    if !matches!(jwk.algorithm, AlgorithmParameters::RSA(_)) {
        return None;
    }
    match jwk.common.key_algorithm {
        Some(ref key_alg) => key_algorithm_to_algorithm(key_alg),
        None => Some(Algorithm::RS256),
    }
}

/// Turn a JWK into an algorithm and verification key, or `None` when it must
/// not be used: an unsupported or mismatched algorithm, undecodable key
/// material, or an RSA modulus shorter than [`MIN_RSA_MODULUS_BITS`].
///
/// The family check catches mismatched `alg`/`kty` metadata — for example an
/// RSA key whose `alg` claims `HS256`. `DecodingKey::from_jwk` derives its
/// family from the key type while `algorithm_for_jwk` honors the `alg`
/// metadata, and token verification always fails with `InvalidAlgorithm` when
/// they disagree.
fn usable_key(jwk: &Jwk) -> Option<(Algorithm, DecodingKey)> {
    let algorithm = algorithm_for_jwk(jwk)?;
    let decoding_key = DecodingKey::from_jwk(jwk).ok()?;
    if decoding_key.family() != algorithm.family() {
        return None;
    }
    if rsa_modulus_bits(&decoding_key)? < MIN_RSA_MODULUS_BITS {
        return None;
    }
    Some((algorithm, decoding_key))
}

/// Returns `true` if the JWK can be used for verification (see
/// [`usable_key`]).
///
/// Used to reject JWKS sets that contain no usable keys before they replace a
/// working store (or before the server starts), so a non-empty set of
/// malformed, unsupported, weak or mismatched keys cannot silently break token
/// verification.
pub(crate) fn jwk_is_usable(jwk: &Jwk) -> bool {
    usable_key(jwk).is_some()
}

/// Only RSA signature algorithms are accepted; see [`algorithm_for_jwk`].
fn key_algorithm_to_algorithm(ka: &jsonwebtoken::jwk::KeyAlgorithm) -> Option<Algorithm> {
    use jsonwebtoken::jwk::KeyAlgorithm;
    match ka {
        KeyAlgorithm::RS256 => Some(Algorithm::RS256),
        KeyAlgorithm::RS384 => Some(Algorithm::RS384),
        KeyAlgorithm::RS512 => Some(Algorithm::RS512),
        KeyAlgorithm::PS256 => Some(Algorithm::PS256),
        KeyAlgorithm::PS384 => Some(Algorithm::PS384),
        KeyAlgorithm::PS512 => Some(Algorithm::PS512),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// RSA key size
// ---------------------------------------------------------------------------

/// Size in bits of an RSA decoding key's modulus, or `None` if the key is not
/// RSA or its encoding cannot be read.
///
/// `jsonwebtoken` keeps a JWK's modulus as raw bytes and a PEM key as a
/// PKCS#1 `RSAPublicKey` DER structure, so both are handled here.
pub(crate) fn rsa_modulus_bits(key: &DecodingKey) -> Option<usize> {
    if key.family() != jsonwebtoken::AlgorithmFamily::Rsa {
        return None;
    }
    let modulus = match key.kind() {
        DecodingKeyKind::RsaModulusExponent { n, .. } => n.as_slice(),
        DecodingKeyKind::SecretOrDer(der) => pkcs1_modulus(der)?,
    };
    unsigned_bit_len(modulus)
}

/// Bit length of a big-endian unsigned integer, ignoring leading zero bytes.
fn unsigned_bit_len(bytes: &[u8]) -> Option<usize> {
    let start = bytes.iter().position(|&b| b != 0)?;
    let significant = &bytes[start..];
    Some(significant.len() * 8 - significant[0].leading_zeros() as usize)
}

/// Extract the modulus from a DER `RSAPublicKey ::= SEQUENCE { modulus
/// INTEGER, publicExponent INTEGER }` (RFC 8017, appendix A.1.1).
fn pkcs1_modulus(der: &[u8]) -> Option<&[u8]> {
    let (tag, sequence, rest) = der_tlv(der)?;
    if tag != 0x30 || !rest.is_empty() {
        return None;
    }
    let (tag, modulus, after_modulus) = der_tlv(sequence)?;
    if tag != 0x02 {
        return None;
    }
    let (tag, _exponent, rest) = der_tlv(after_modulus)?;
    if tag != 0x02 || !rest.is_empty() {
        return None;
    }
    Some(modulus)
}

/// Split one DER tag-length-value off `input`: `(tag, value, rest)`.
fn der_tlv(input: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let (&tag, input) = input.split_first()?;
    let (&first, input) = input.split_first()?;
    let (len, input) = if first < 0x80 {
        (usize::from(first), input)
    } else {
        let count = usize::from(first & 0x7f);
        if count == 0 || count > 4 || input.len() < count {
            return None;
        }
        let (len_bytes, input) = input.split_at(count);
        let len = len_bytes
            .iter()
            .fold(0usize, |acc, &b| (acc << 8) | usize::from(b));
        (len, input)
    };
    if input.len() < len {
        return None;
    }
    let (value, rest) = input.split_at(len);
    Some((tag, value, rest))
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

pub fn build_validation(
    algorithm: Algorithm,
    issuer: Option<&str>,
    audience: Option<&str>,
) -> Validation {
    let mut v = Validation::new(algorithm);
    v.validate_exp = true;
    if let Some(iss) = issuer {
        v.set_issuer(&[iss]);
    }
    if let Some(aud) = audience {
        v.set_audience(&[aud]);
    }
    v
}

#[cfg(test)]
mod tests {
    use axum::http::{HeaderMap, HeaderValue, header};
    use jsonwebtoken::{
        Algorithm, DecodingKey, DecodingKeyKind, EncodingKey, Header, decode, encode,
    };

    use super::{AuthConfig, Claims, extract_access_context};

    const TEST_SECRET: &str = "0123456789abcdef0123456789abcdef";

    fn make_config() -> AuthConfig {
        AuthConfig::from_hmac_secret(Algorithm::HS256, TEST_SECRET).unwrap()
    }

    fn encode_claims(claims: &Claims) -> String {
        encode(
            &Header::default(),
            claims,
            &EncodingKey::from_secret(TEST_SECRET.as_bytes()).unwrap(),
        )
        .expect("token should encode")
    }

    fn bearer_headers(token: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {token}")).expect("header should build"),
        );
        headers
    }

    #[test]
    fn accepts_valid_token() {
        let token = encode_claims(&Claims {
            sub: Some("tenant-a".to_owned()),
            tenant: None,
            scope: Some("read write".to_owned()),
            resource_types: Some(vec!["Patient".to_owned()]),
            exp: Some(4_102_444_800),
        });

        let access = extract_access_context(&bearer_headers(&token), &make_config())
            .expect("token should decode");

        assert_eq!(access.tenant_id, "tenant-a");
        assert!(access.can_read);
        assert!(access.can_write);
        assert!(access.can_access_resource_type("Patient"));
        assert!(!access.can_access_resource_type("Observation"));
    }

    #[test]
    fn authentication_failures_have_bounded_reasons() {
        let claims = |sub: Option<&str>, exp: u64| Claims {
            sub: sub.map(str::to_owned),
            tenant: None,
            scope: Some("read".to_owned()),
            resource_types: None,
            exp: Some(exp),
        };
        let config = make_config();
        let reason = |headers: &HeaderMap| super::authenticate(headers, &config).unwrap_err();

        assert_eq!(reason(&HeaderMap::new()), super::AuthFailure::Missing);
        let mut basic = HeaderMap::new();
        basic.insert(header::AUTHORIZATION, HeaderValue::from_static("Basic abc"));
        assert_eq!(reason(&basic), super::AuthFailure::Malformed);
        assert_eq!(
            reason(&bearer_headers("not.a.jwt")),
            super::AuthFailure::Malformed
        );
        assert_eq!(
            reason(&bearer_headers(&encode_claims(&claims(Some("t"), 0)))),
            super::AuthFailure::Expired
        );
        let forged = encode(
            &Header::default(),
            &claims(Some("t"), 4_102_444_800),
            &EncodingKey::from_secret(b"another-secret-another-secret-123").unwrap(),
        )
        .unwrap();
        assert_eq!(
            reason(&bearer_headers(&forged)),
            super::AuthFailure::BadSignature
        );
        assert_eq!(
            reason(&bearer_headers(&encode_claims(&claims(
                None,
                4_102_444_800
            )))),
            super::AuthFailure::InvalidClaims
        );
    }

    #[test]
    fn rejects_expired_token() {
        let token = encode_claims(&Claims {
            sub: Some("t".to_owned()),
            tenant: None,
            scope: Some("read".to_owned()),
            resource_types: None,
            exp: Some(0),
        });

        let result = extract_access_context(&bearer_headers(&token), &make_config());
        assert!(result.is_err());
    }

    #[test]
    fn rejects_wrong_secret() {
        let token = encode(
            &Header::default(),
            &Claims {
                sub: Some("t".to_owned()),
                tenant: None,
                scope: None,
                resource_types: None,
                exp: Some(4_102_444_800),
            },
            &EncodingKey::from_secret("wrong-secret-wrong-secret-wrong!!".as_bytes()).unwrap(),
        )
        .unwrap();

        let result = extract_access_context(&bearer_headers(&token), &make_config());
        assert!(result.is_err());
    }

    #[test]
    fn unauthenticated_returns_error() {
        let headers = HeaderMap::new();
        let result = extract_access_context(&headers, &make_config());
        assert!(result.is_err());
    }

    #[test]
    fn tenant_claim_overrides_sub() {
        let token = encode_claims(&Claims {
            sub: Some("sub-val".to_owned()),
            tenant: Some("tenant-val".to_owned()),
            scope: None,
            resource_types: None,
            exp: Some(4_102_444_800),
        });

        let access =
            extract_access_context(&bearer_headers(&token), &make_config()).expect("should decode");

        assert_eq!(access.tenant_id, "tenant-val");
    }

    #[test]
    fn no_tenant_and_no_sub_is_rejected() {
        let token = encode_claims(&Claims {
            sub: None,
            tenant: None,
            scope: Some("read".to_owned()),
            resource_types: None,
            exp: Some(4_102_444_800),
        });

        let result = extract_access_context(&bearer_headers(&token), &make_config());
        assert!(result.is_err());
    }

    #[test]
    fn scope_read_only() {
        let token = encode_claims(&Claims {
            sub: Some("t".to_owned()),
            tenant: None,
            scope: Some("read".to_owned()),
            resource_types: None,
            exp: Some(4_102_444_800),
        });

        let access = extract_access_context(&bearer_headers(&token), &make_config()).unwrap();
        assert!(access.can_read);
        assert!(!access.can_write);
    }

    #[test]
    fn scope_write_only() {
        let token = encode_claims(&Claims {
            sub: Some("t".to_owned()),
            tenant: None,
            scope: Some("write".to_owned()),
            resource_types: None,
            exp: Some(4_102_444_800),
        });

        let access = extract_access_context(&bearer_headers(&token), &make_config()).unwrap();
        assert!(!access.can_read);
        assert!(access.can_write);
    }

    #[test]
    fn missing_scope_grants_no_access() {
        let token = encode_claims(&Claims {
            sub: Some("t".to_owned()),
            tenant: None,
            scope: None,
            resource_types: None,
            exp: Some(4_102_444_800),
        });

        let access = extract_access_context(&bearer_headers(&token), &make_config()).unwrap();
        assert!(!access.can_read);
        assert!(!access.can_write);
    }

    #[test]
    fn empty_scope_grants_no_access() {
        let token = encode_claims(&Claims {
            sub: Some("t".to_owned()),
            tenant: None,
            scope: Some(String::new()),
            resource_types: None,
            exp: Some(4_102_444_800),
        });

        let access = extract_access_context(&bearer_headers(&token), &make_config()).unwrap();
        assert!(!access.can_read);
        assert!(!access.can_write);
    }

    #[test]
    fn unknown_scope_grants_no_access() {
        let token = encode_claims(&Claims {
            sub: Some("t".to_owned()),
            tenant: None,
            scope: Some("openid profile offline_access".to_owned()),
            resource_types: None,
            exp: Some(4_102_444_800),
        });

        let access = extract_access_context(&bearer_headers(&token), &make_config()).unwrap();
        assert!(!access.can_read);
        assert!(!access.can_write);
    }

    #[test]
    fn combined_read_write_scope() {
        let token = encode_claims(&Claims {
            sub: Some("t".to_owned()),
            tenant: None,
            scope: Some("read write".to_owned()),
            resource_types: None,
            exp: Some(4_102_444_800),
        });

        let access = extract_access_context(&bearer_headers(&token), &make_config()).unwrap();
        assert!(access.can_read);
        assert!(access.can_write);
    }

    #[test]
    fn rejects_missing_exp_claim() {
        let token = encode_claims(&Claims {
            sub: Some("tenant-a".to_owned()),
            tenant: None,
            scope: Some("read write".to_owned()),
            resource_types: None,
            exp: None,
        });

        let result = extract_access_context(&bearer_headers(&token), &make_config());
        assert!(result.is_err());
    }

    #[test]
    fn resource_allow_list_case_insensitive() {
        let token = encode_claims(&Claims {
            sub: Some("t".to_owned()),
            tenant: None,
            scope: None,
            resource_types: Some(vec!["Patient".to_owned()]),
            exp: Some(4_102_444_800),
        });

        let access = extract_access_context(&bearer_headers(&token), &make_config()).unwrap();
        assert!(access.can_access_resource_type("patient"));
        assert!(access.can_access_resource_type("PATIENT"));
        assert!(access.can_access_resource_type("Patient"));
        assert!(!access.can_access_resource_type("Observation"));
    }

    #[test]
    fn no_resource_allow_list_allows_all() {
        let token = encode_claims(&Claims {
            sub: Some("t".to_owned()),
            tenant: None,
            scope: None,
            resource_types: None,
            exp: Some(4_102_444_800),
        });

        let access = extract_access_context(&bearer_headers(&token), &make_config()).unwrap();
        assert!(access.can_access_resource_type("Patient"));
        assert!(access.can_access_resource_type("Observation"));
        assert!(access.can_access_resource_type("AnythingElse"));
    }

    #[test]
    fn malformed_bearer_prefix_is_rejected() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Token some-value"),
        );

        let result = extract_access_context(&headers, &make_config());
        assert!(result.is_err());
    }

    #[test]
    fn jwks_rejects_token_without_kid() {
        use super::JwksConfig;
        use jsonwebtoken::jwk::JwkSet;
        use std::sync::{Arc, RwLock};

        let cfg = AuthConfig::Jwks(JwksConfig {
            key_store: Arc::new(RwLock::new(JwkSet { keys: vec![] })),
            jwks_uri: "https://example.com/.well-known/jwks.json".to_owned(),
            refresh_secs: 300,
            issuer: None,
            audience: None,
        });

        // Default Header has no `kid`, so JWKS lookup should fail.
        let token = encode_claims(&Claims {
            sub: Some("t".to_owned()),
            tenant: None,
            scope: None,
            resource_types: None,
            exp: Some(4_102_444_800),
        });

        let result = extract_access_context(&bearer_headers(&token), &cfg);
        assert!(result.is_err());
    }

    #[test]
    fn jwks_rejects_unknown_kid() {
        use super::JwksConfig;
        use jsonwebtoken::jwk::JwkSet;
        use std::sync::{Arc, RwLock};

        let cfg = AuthConfig::Jwks(JwksConfig {
            key_store: Arc::new(RwLock::new(JwkSet { keys: vec![] })),
            jwks_uri: "https://example.com/.well-known/jwks.json".to_owned(),
            refresh_secs: 300,
            issuer: None,
            audience: None,
        });

        // Use HS256 so we can sign with HMAC but include a kid in the header.
        let mut hdr = Header::new(Algorithm::HS256);
        hdr.kid = Some("nonexistent-kid".to_owned());

        let token = encode(
            &hdr,
            &Claims {
                sub: Some("t".to_owned()),
                tenant: None,
                scope: None,
                resource_types: None,
                exp: Some(4_102_444_800),
            },
            &EncodingKey::from_secret(TEST_SECRET.as_bytes()).unwrap(),
        )
        .unwrap();

        let result = extract_access_context(&bearer_headers(&token), &cfg);
        assert!(result.is_err());
    }

    // -----------------------------------------------------------------------
    // Debug implementation
    // -----------------------------------------------------------------------

    #[test]
    fn debug_static_config() {
        let cfg = make_config();
        let debug = format!("{cfg:?}");
        assert!(debug.contains("Static"));
    }

    #[test]
    fn debug_jwks_config() {
        use super::JwksConfig;
        use jsonwebtoken::jwk::JwkSet;
        use std::sync::{Arc, RwLock};

        let cfg = AuthConfig::Jwks(JwksConfig {
            key_store: Arc::new(RwLock::new(JwkSet { keys: vec![] })),
            jwks_uri: "https://example.com/jwks".to_owned(),
            refresh_secs: 300,
            issuer: None,
            audience: None,
        });
        let debug = format!("{cfg:?}");
        assert!(debug.contains("Jwks"));
    }

    // -----------------------------------------------------------------------
    // RSA / EC PEM constructors
    // -----------------------------------------------------------------------

    #[test]
    fn from_rsa_pem_invalid_key_returns_error() {
        let result = AuthConfig::from_rsa_pem(Algorithm::RS256, "not-a-valid-pem");
        assert!(result.is_err());
    }

    /// 2048 bits: below [`super::MIN_RSA_MODULUS_BITS`].
    const TEST_RSA_2048_PUB_PEM: &str = "-----BEGIN PUBLIC KEY-----\nMIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEAu1SU1LfVLPHCozMxH2Mo\n4lgOEePzNm0tRgeLezV6ffAt0gunVTLw7onLRnrq0/IzW7yWR7QkrmBL7jTKEn5u\n+qKhbwKfBstIs+bMY2Zkp18gnTxklLgs0gG+o0561MRpmHAXE5gTa5RiP3InC8gJ\ncLJPQGmNR/Vu36MThEoSjks2Lg2aaGr/sMbmGrUK5cYXWIFiAPxsWfRMUSN7YZFJ\nkdqPsm9Lo1E9jqnukEif+F61VBJ6mIUfpE6YiOvJim2rk+0M20IHXBQ/8v7U5I7r\nXIq6NKPHKxR3n9+niPKtkHQCb3TGpN/M5W7g7XyxAZ3RYMg+hWqcIGXflNiLt5Ei\nQwIDAQAB\n-----END PUBLIC KEY-----";

    const TEST_RSA_4096_PUB_PEM: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/jwt/rsa-4096-public.pem"
    ));
    const TEST_RSA_4096_PUB_PKCS1_PEM: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/jwt/rsa-4096-public-pkcs1.pem"
    ));
    const TEST_RSA_4096_PRIVATE_PEM: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/jwt/rsa-4096-private.pem"
    ));
    const TEST_RSA_4096_JWK: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/jwt/rsa-4096-public.jwk.json"
    ));
    const TEST_RSA_3072_PUB_PEM: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/jwt/rsa-3072-public.pem"
    ));

    #[test]
    fn from_rsa_pem_valid_key_succeeds() {
        let result = AuthConfig::from_rsa_pem(Algorithm::RS256, TEST_RSA_4096_PUB_PEM);
        assert!(result.is_ok());
        assert!(matches!(result.unwrap(), AuthConfig::Static(_)));
    }

    #[test]
    fn from_rsa_pem_accepts_pkcs1_encoding() {
        assert!(AuthConfig::from_rsa_pem(Algorithm::PS512, TEST_RSA_4096_PUB_PKCS1_PEM).is_ok());
    }

    #[test]
    fn from_rsa_pem_rejects_keys_under_4096_bits() {
        for (pem, bits) in [(TEST_RSA_2048_PUB_PEM, 2048), (TEST_RSA_3072_PUB_PEM, 3072)] {
            let err = AuthConfig::from_rsa_pem(Algorithm::RS256, pem).unwrap_err();
            assert!(
                err.to_string()
                    .contains(&format!("{bits} bits; at least 4096 bits")),
                "{err}"
            );
        }
    }

    #[test]
    fn static_key_config_from_rsa_pem_valid() {
        let result = super::StaticKeyConfig::from_rsa_pem(
            TEST_RSA_4096_PUB_PEM,
            super::build_validation(Algorithm::RS256, None, None),
        );
        assert!(result.is_ok());
    }

    #[test]
    fn static_key_config_new() {
        let cfg =
            super::StaticKeyConfig::new(Algorithm::HS256, TEST_SECRET, Some("iss"), Some("aud"))
                .unwrap();
        // Verify the config was constructed with issuer/audience validation.
        // A token with the matching iss and aud should succeed.
        let token = encode(
            &Header::default(),
            &serde_json::json!({
                "sub": "t",
                "exp": 4_102_444_800u64,
                "iss": "iss",
                "aud": "aud",
            }),
            &EncodingKey::from_secret(TEST_SECRET.as_bytes()).unwrap(),
        )
        .unwrap();

        let result = decode::<Claims>(&token, &cfg.decoding_key, &cfg.validation);
        assert!(result.is_ok());
    }

    #[test]
    fn static_key_config_from_rsa_pem_invalid() {
        let result = super::StaticKeyConfig::from_rsa_pem(
            "not-a-pem",
            super::build_validation(Algorithm::RS256, None, None),
        );
        assert!(result.is_err());
    }

    // -----------------------------------------------------------------------
    // algorithm_for_jwk
    // -----------------------------------------------------------------------

    #[test]
    fn algorithm_for_jwk_rsa_default() {
        use jsonwebtoken::jwk::{AlgorithmParameters, CommonParameters, Jwk, RSAKeyParameters};

        let jwk = Jwk {
            common: CommonParameters {
                public_key_use: None,
                key_operations: None,
                key_algorithm: None,
                key_id: None,
                x509_url: None,
                x509_chain: None,
                x509_sha1_fingerprint: None,
                x509_sha256_fingerprint: None,
            },
            algorithm: AlgorithmParameters::RSA(RSAKeyParameters {
                key_type: Default::default(),
                n: "fake_n".to_owned(),
                e: "fake_e".to_owned(),
            }),
        };

        assert_eq!(super::algorithm_for_jwk(&jwk), Some(Algorithm::RS256));
    }

    #[test]
    fn algorithm_for_jwk_rejects_ec_p256() {
        use jsonwebtoken::jwk::{
            AlgorithmParameters, CommonParameters, EllipticCurve, EllipticCurveKeyParameters, Jwk,
        };

        let jwk = Jwk {
            common: CommonParameters {
                public_key_use: None,
                key_operations: None,
                key_algorithm: None,
                key_id: None,
                x509_url: None,
                x509_chain: None,
                x509_sha1_fingerprint: None,
                x509_sha256_fingerprint: None,
            },
            algorithm: AlgorithmParameters::EllipticCurve(EllipticCurveKeyParameters {
                key_type: Default::default(),
                curve: EllipticCurve::P256,
                x: "x".to_owned(),
                y: "y".to_owned(),
            }),
        };

        assert_eq!(super::algorithm_for_jwk(&jwk), None);
    }

    #[test]
    fn algorithm_for_jwk_rejects_ec_p384() {
        use jsonwebtoken::jwk::{
            AlgorithmParameters, CommonParameters, EllipticCurve, EllipticCurveKeyParameters, Jwk,
        };

        let jwk = Jwk {
            common: CommonParameters {
                public_key_use: None,
                key_operations: None,
                key_algorithm: None,
                key_id: None,
                x509_url: None,
                x509_chain: None,
                x509_sha1_fingerprint: None,
                x509_sha256_fingerprint: None,
            },
            algorithm: AlgorithmParameters::EllipticCurve(EllipticCurveKeyParameters {
                key_type: Default::default(),
                curve: EllipticCurve::P384,
                x: "x".to_owned(),
                y: "y".to_owned(),
            }),
        };

        assert_eq!(super::algorithm_for_jwk(&jwk), None);
    }

    #[test]
    fn algorithm_for_jwk_rejects_octet_key() {
        use jsonwebtoken::jwk::{AlgorithmParameters, CommonParameters, Jwk, OctetKeyParameters};

        let jwk = Jwk {
            common: CommonParameters {
                public_key_use: None,
                key_operations: None,
                key_algorithm: None,
                key_id: None,
                x509_url: None,
                x509_chain: None,
                x509_sha1_fingerprint: None,
                x509_sha256_fingerprint: None,
            },
            algorithm: AlgorithmParameters::OctetKey(OctetKeyParameters {
                key_type: Default::default(),
                value: "secret".to_owned(),
            }),
        };

        assert_eq!(super::algorithm_for_jwk(&jwk), None);
    }

    #[test]
    fn algorithm_for_jwk_rejects_octet_key_pair() {
        use jsonwebtoken::jwk::{
            AlgorithmParameters, CommonParameters, EllipticCurve, Jwk, OctetKeyPairParameters,
        };

        let jwk = Jwk {
            common: CommonParameters {
                public_key_use: None,
                key_operations: None,
                key_algorithm: None,
                key_id: None,
                x509_url: None,
                x509_chain: None,
                x509_sha1_fingerprint: None,
                x509_sha256_fingerprint: None,
            },
            algorithm: AlgorithmParameters::OctetKeyPair(OctetKeyPairParameters {
                key_type: Default::default(),
                curve: EllipticCurve::Ed25519,
                x: "x".to_owned(),
            }),
        };

        assert_eq!(super::algorithm_for_jwk(&jwk), None);
    }

    #[test]
    fn algorithm_for_jwk_unsupported_ec_curve() {
        use jsonwebtoken::jwk::{
            AlgorithmParameters, CommonParameters, EllipticCurve, EllipticCurveKeyParameters, Jwk,
        };

        let jwk = Jwk {
            common: CommonParameters {
                public_key_use: None,
                key_operations: None,
                key_algorithm: None,
                key_id: None,
                x509_url: None,
                x509_chain: None,
                x509_sha1_fingerprint: None,
                x509_sha256_fingerprint: None,
            },
            algorithm: AlgorithmParameters::EllipticCurve(EllipticCurveKeyParameters {
                key_type: Default::default(),
                curve: EllipticCurve::P521,
                x: "x".to_owned(),
                y: "y".to_owned(),
            }),
        };

        assert_eq!(super::algorithm_for_jwk(&jwk), None);
    }

    #[test]
    fn algorithm_for_jwk_uses_key_algorithm_when_present() {
        use jsonwebtoken::jwk::{
            AlgorithmParameters, CommonParameters, Jwk, KeyAlgorithm, RSAKeyParameters,
        };

        let jwk = Jwk {
            common: CommonParameters {
                public_key_use: None,
                key_operations: None,
                key_algorithm: Some(KeyAlgorithm::RS384),
                key_id: None,
                x509_url: None,
                x509_chain: None,
                x509_sha1_fingerprint: None,
                x509_sha256_fingerprint: None,
            },
            algorithm: AlgorithmParameters::RSA(RSAKeyParameters {
                key_type: Default::default(),
                n: "n".to_owned(),
                e: "e".to_owned(),
            }),
        };

        // key_algorithm takes precedence
        assert_eq!(super::algorithm_for_jwk(&jwk), Some(Algorithm::RS384));
    }

    // -----------------------------------------------------------------------
    // key_algorithm_to_algorithm
    // -----------------------------------------------------------------------

    #[test]
    fn key_algorithm_to_algorithm_accepts_only_rsa() {
        use jsonwebtoken::jwk::KeyAlgorithm;

        for (ka, alg) in [
            (KeyAlgorithm::RS256, Algorithm::RS256),
            (KeyAlgorithm::RS384, Algorithm::RS384),
            (KeyAlgorithm::RS512, Algorithm::RS512),
            (KeyAlgorithm::PS256, Algorithm::PS256),
            (KeyAlgorithm::PS384, Algorithm::PS384),
            (KeyAlgorithm::PS512, Algorithm::PS512),
        ] {
            assert_eq!(super::key_algorithm_to_algorithm(&ka), Some(alg));
        }
        for ka in [
            KeyAlgorithm::HS256,
            KeyAlgorithm::HS384,
            KeyAlgorithm::HS512,
            KeyAlgorithm::ES256,
            KeyAlgorithm::ES384,
            KeyAlgorithm::EdDSA,
        ] {
            assert_eq!(super::key_algorithm_to_algorithm(&ka), None, "{ka:?}");
        }
    }

    // -----------------------------------------------------------------------
    // build_validation helper
    // -----------------------------------------------------------------------

    #[test]
    fn build_validation_with_issuer_and_audience() {
        let v = super::build_validation(Algorithm::RS256, Some("iss"), Some("aud"));
        assert!(v.validate_exp);
        // The fact that it doesn't panic is the key check here.
    }

    #[test]
    fn build_validation_without_issuer_and_audience() {
        let v = super::build_validation(Algorithm::HS256, None, None);
        assert!(v.validate_exp);
    }

    // -----------------------------------------------------------------------
    // JWKS verification success path
    // -----------------------------------------------------------------------

    fn rsa_4096_jwk(kid: &str) -> jsonwebtoken::jwk::Jwk {
        let mut jwk: jsonwebtoken::jwk::Jwk = serde_json::from_str(TEST_RSA_4096_JWK).unwrap();
        jwk.common.key_id = Some(kid.to_owned());
        jwk
    }

    fn jwks_config(keys: Vec<jsonwebtoken::jwk::Jwk>, audience: Option<&str>) -> AuthConfig {
        use super::JwksConfig;
        use jsonwebtoken::jwk::JwkSet;
        use std::sync::{Arc, RwLock};

        AuthConfig::Jwks(JwksConfig {
            key_store: Arc::new(RwLock::new(JwkSet { keys })),
            jwks_uri: "https://example.com/jwks".to_owned(),
            refresh_secs: 300,
            issuer: audience.map(|_| "https://issuer.example.com".to_owned()),
            audience: audience.map(str::to_owned),
        })
    }

    fn rsa_4096_token(alg: Algorithm, kid: &str, claims: &serde_json::Value) -> String {
        let mut hdr = Header::new(alg);
        hdr.kid = Some(kid.to_owned());
        encode(
            &hdr,
            claims,
            &EncodingKey::from_rsa_pem(TEST_RSA_4096_PRIVATE_PEM.as_bytes()).unwrap(),
        )
        .unwrap()
    }

    #[test]
    fn jwks_verifies_token_with_matching_kid() {
        let cfg = jwks_config(vec![rsa_4096_jwk("test-kid-1")], None);
        let token = rsa_4096_token(
            Algorithm::RS256,
            "test-kid-1",
            &serde_json::json!({
                "sub": "jwks-tenant",
                "scope": "read write",
                "exp": 4_102_444_800u64,
            }),
        );

        let access = extract_access_context(&bearer_headers(&token), &cfg)
            .expect("JWKS verification should succeed");
        assert_eq!(access.tenant_id, "jwks-tenant");
        assert!(access.can_read);
        assert!(access.can_write);
    }

    #[test]
    fn jwks_verifies_with_issuer_and_audience() {
        let mut jwk = rsa_4096_jwk("kid-iss-aud");
        jwk.common.key_algorithm = Some(jsonwebtoken::jwk::KeyAlgorithm::PS512);
        let cfg = jwks_config(vec![jwk], Some("my-audience"));
        let token = rsa_4096_token(
            Algorithm::PS512,
            "kid-iss-aud",
            &serde_json::json!({
                "sub": "jwks-iss-aud-tenant",
                "scope": "read",
                "exp": 4_102_444_800u64,
                "iss": "https://issuer.example.com",
                "aud": "my-audience",
            }),
        );

        let access = extract_access_context(&bearer_headers(&token), &cfg)
            .expect("JWKS with iss/aud should succeed");
        assert_eq!(access.tenant_id, "jwks-iss-aud-tenant");
        assert!(access.can_read);
        assert!(!access.can_write);
    }

    /// A symmetric key served by a JWKS endpoint must not verify tokens,
    /// even when it sits next to a valid RSA key in the same set.
    #[test]
    fn jwks_rejects_octet_key() {
        use jsonwebtoken::jwk::{AlgorithmParameters, CommonParameters, Jwk, OctetKeyParameters};

        let octet = Jwk {
            common: CommonParameters {
                key_id: Some("oct".to_owned()),
                ..Default::default()
            },
            algorithm: AlgorithmParameters::OctetKey(OctetKeyParameters {
                key_type: Default::default(),
                value: base64url_encode(TEST_SECRET.as_bytes()),
            }),
        };
        let cfg = jwks_config(vec![rsa_4096_jwk("rsa"), octet], None);

        let mut hdr = Header::new(Algorithm::HS256);
        hdr.kid = Some("oct".to_owned());
        let token = encode(
            &hdr,
            &serde_json::json!({"sub": "t", "scope": "read", "exp": 4_102_444_800u64}),
            &EncodingKey::from_secret(TEST_SECRET.as_bytes()).unwrap(),
        )
        .unwrap();

        assert_eq!(
            super::authenticate(&bearer_headers(&token), &cfg).unwrap_err(),
            super::AuthFailure::UnknownKid
        );
    }

    /// An RSA-2048 JWK is ignored at verification time, even inside a set
    /// that also holds a usable key.
    #[test]
    fn jwks_rejects_rsa_key_under_4096_bits() {
        use jsonwebtoken::jwk::{AlgorithmParameters, CommonParameters, Jwk, RSAKeyParameters};

        let weak = DecodingKey::from_rsa_pem(TEST_RSA_2048_PUB_PEM.as_bytes()).unwrap();
        let DecodingKeyKind::SecretOrDer(der) = weak.kind() else {
            panic!("PEM keys are stored as DER");
        };
        let n = super::pkcs1_modulus(der).unwrap();
        let weak_jwk = Jwk {
            common: CommonParameters {
                key_id: Some("weak".to_owned()),
                ..Default::default()
            },
            algorithm: AlgorithmParameters::RSA(RSAKeyParameters {
                key_type: Default::default(),
                n: base64url_encode(n),
                e: "AQAB".to_owned(),
            }),
        };
        assert!(!super::jwk_is_usable(&weak_jwk));
        assert!(super::jwk_is_usable(&rsa_4096_jwk("strong")));

        let cfg = jwks_config(vec![rsa_4096_jwk("strong"), weak_jwk], None);
        // The signature is irrelevant: the key is refused before verifying.
        let token = rsa_4096_token(
            Algorithm::RS256,
            "weak",
            &serde_json::json!({"sub": "t", "exp": 4_102_444_800u64}),
        );
        assert_eq!(
            super::authenticate(&bearer_headers(&token), &cfg).unwrap_err(),
            super::AuthFailure::UnknownKid
        );
    }

    // -----------------------------------------------------------------------
    // RSA modulus size
    // -----------------------------------------------------------------------

    #[test]
    fn rsa_modulus_bits_reads_pem_and_jwk_keys() {
        let bits = |pem: &str| {
            super::rsa_modulus_bits(&DecodingKey::from_rsa_pem(pem.as_bytes()).unwrap())
        };
        assert_eq!(bits(TEST_RSA_2048_PUB_PEM), Some(2048));
        assert_eq!(bits(TEST_RSA_3072_PUB_PEM), Some(3072));
        assert_eq!(bits(TEST_RSA_4096_PUB_PEM), Some(4096));
        assert_eq!(bits(TEST_RSA_4096_PUB_PKCS1_PEM), Some(4096));
        let jwk_key = DecodingKey::from_jwk(&rsa_4096_jwk("k")).unwrap();
        assert_eq!(super::rsa_modulus_bits(&jwk_key), Some(4096));
        let hmac = DecodingKey::from_secret(TEST_SECRET.as_bytes()).unwrap();
        assert_eq!(super::rsa_modulus_bits(&hmac), None);
    }

    #[test]
    fn unsigned_bit_len_ignores_leading_zeros() {
        assert_eq!(super::unsigned_bit_len(&[]), None);
        assert_eq!(super::unsigned_bit_len(&[0, 0]), None);
        assert_eq!(super::unsigned_bit_len(&[1]), Some(1));
        assert_eq!(super::unsigned_bit_len(&[0, 0x80, 0]), Some(16));
        assert_eq!(super::unsigned_bit_len(&[0x01, 0xff]), Some(9));
    }

    #[test]
    fn pkcs1_modulus_rejects_malformed_der() {
        // SEQUENCE { INTEGER 0x05, INTEGER 0x03 }
        let ok = [0x30, 0x06, 0x02, 0x01, 0x05, 0x02, 0x01, 0x03];
        assert_eq!(super::pkcs1_modulus(&ok), Some(&[0x05][..]));
        // Truncated, trailing data, wrong tags, missing exponent.
        assert_eq!(super::pkcs1_modulus(&ok[..7]), None);
        assert_eq!(super::pkcs1_modulus(&[&ok[..], &[0]].concat()), None);
        assert_eq!(super::pkcs1_modulus(&[0x31, 0x03, 0x02, 0x01, 0x05]), None);
        assert_eq!(super::pkcs1_modulus(&[0x30, 0x03, 0x02, 0x01, 0x05]), None);
        // Oversized long-form length.
        assert_eq!(super::pkcs1_modulus(&[0x30, 0x85, 1, 1, 1, 1, 1]), None);
    }

    /// Simple base64url encoding without padding (for constructing JWK OctetKey values).
    fn base64url_encode(input: &[u8]) -> String {
        use std::fmt::Write;
        let mut out = String::new();
        let url_safe = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

        // Use standard base64, then translate
        let chunks = input.chunks(3);
        for chunk in chunks {
            let b0 = chunk[0] as u32;
            let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
            let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
            let triple = (b0 << 16) | (b1 << 8) | b2;

            let _ = write!(
                out,
                "{}",
                url_safe.as_bytes()[((triple >> 18) & 0x3F) as usize] as char
            );
            let _ = write!(
                out,
                "{}",
                url_safe.as_bytes()[((triple >> 12) & 0x3F) as usize] as char
            );
            if chunk.len() > 1 {
                let _ = write!(
                    out,
                    "{}",
                    url_safe.as_bytes()[((triple >> 6) & 0x3F) as usize] as char
                );
            }
            if chunk.len() > 2 {
                let _ = write!(
                    out,
                    "{}",
                    url_safe.as_bytes()[(triple & 0x3F) as usize] as char
                );
            }
        }
        out
    }
}
