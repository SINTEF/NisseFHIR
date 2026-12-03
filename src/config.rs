use std::{
    env, fs,
    net::SocketAddr,
    sync::{Arc, RwLock},
};

use anyhow::{Context, Result, anyhow, bail};
use http::HeaderValue;
use jsonwebtoken::Algorithm;
use jsonwebtoken::jwk::JwkSet;
use tracing::warn;

use crate::auth::{AuthConfig, JwksConfig, StaticKeyConfig, build_validation};
use crate::{DEFAULT_MAX_SEARCH_PAGE_COUNT, DEFAULT_SEARCH_PAGE_COUNT, SearchConfig};

#[derive(Clone, Copy, Debug)]
/// Tunable PostgreSQL connection-pool settings.
pub struct DbPoolConfig {
    pub min_connections: u32,
    pub max_connections: u32,
    pub idle_timeout_secs: Option<u64>,
    pub max_lifetime_secs: Option<u64>,
}

#[derive(Clone, Copy, Debug)]
/// Prometheus metrics configuration.
pub struct MetricsConfig {
    pub enabled: bool,
    pub bind_addr: SocketAddr,
}

#[derive(Clone)]
pub struct AppConfig {
    pub bind_addr: String,
    pub database_url: String,
    pub db_connect_timeout_secs: u64,
    pub db_acquire_timeout_secs: u64,
    pub db_statement_timeout_ms: u64,
    pub db_pool: DbPoolConfig,
    pub auth: AuthConfig,
    pub fhir_base_url: String,
    pub search: SearchConfig,
    /// Explicit HMAC key for operation paging cursors. When unset, the server
    /// uses a random key generated once and shared through the database.
    pub cursor_secret: Option<Arc<[u8]>>,
    /// Upper bound, in seconds, that the server will wait for in-flight
    /// requests to drain after a shutdown signal before forcing exit.
    pub shutdown_timeout_secs: u64,
    pub cors_allowed_origins: Vec<HeaderValue>,
    pub serve_docs: bool,
    /// Number of trusted reverse proxies appending to `X-Forwarded-For`.
    pub trusted_proxy_hops: usize,
    pub metrics: MetricsConfig,
}

impl std::fmt::Debug for AppConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AppConfig")
            .field("bind_addr", &self.bind_addr)
            .field("database_url", &"<redacted>")
            .field("db_connect_timeout_secs", &self.db_connect_timeout_secs)
            .field("db_acquire_timeout_secs", &self.db_acquire_timeout_secs)
            .field("db_statement_timeout_ms", &self.db_statement_timeout_ms)
            .field("db_pool", &self.db_pool)
            .field("auth", &self.auth)
            .field("fhir_base_url", &self.fhir_base_url)
            .field("search", &self.search)
            .field("cursor_secret", &"<redacted>")
            .field("shutdown_timeout_secs", &self.shutdown_timeout_secs)
            .field("cors_allowed_origins", &self.cors_allowed_origins)
            .field("serve_docs", &self.serve_docs)
            .field("trusted_proxy_hops", &self.trusted_proxy_hops)
            .field("metrics", &self.metrics)
            .finish()
    }
}

impl AppConfig {
    pub fn from_env() -> Result<Self> {
        let bind_addr = env::var("BIND_ADDR").unwrap_or_else(|_| "0.0.0.0:8080".to_owned());
        let database_url = load_env_or_file("DATABASE_URL")?
            .context("missing DATABASE_URL or DATABASE_URL_FILE")?;
        let db_connect_timeout_secs = parse_u64_env_var("DB_CONNECT_TIMEOUT_SECS")?.unwrap_or(5);
        let db_acquire_timeout_secs = parse_u64_env_var("DB_ACQUIRE_TIMEOUT_SECS")?.unwrap_or(5);
        let db_statement_timeout_ms =
            parse_u64_env_var("DB_STATEMENT_TIMEOUT_MS")?.unwrap_or(10_000);
        let db_pool = load_db_pool_config()?;

        if db_connect_timeout_secs == 0 {
            bail!("DB_CONNECT_TIMEOUT_SECS must be greater than 0");
        }
        if db_acquire_timeout_secs == 0 {
            bail!("DB_ACQUIRE_TIMEOUT_SECS must be greater than 0");
        }
        if db_statement_timeout_ms == 0 {
            bail!("DB_STATEMENT_TIMEOUT_MS must be greater than 0");
        }

        let shutdown_timeout_secs = parse_u64_env_var("SHUTDOWN_TIMEOUT_SECS")?.unwrap_or(10);
        if shutdown_timeout_secs == 0 {
            bail!("SHUTDOWN_TIMEOUT_SECS must be greater than 0");
        }

        let fhir_base_url =
            env::var("FHIR_BASE_URL").unwrap_or_else(|_| "http://localhost:8080/fhir".to_owned());
        let search = load_search_config()?;
        let cursor_secret = load_cursor_secret()?;
        let auth = load_auth_config()?;
        let cors_allowed_origins = parse_cors_allowed_origins()?;
        let serve_docs = env_flag("SERVE_DOCS");
        let trusted_proxy_hops = parse_u64_env_var("TRUSTED_PROXY_HOPS")?.unwrap_or(0);
        if trusted_proxy_hops > 16 {
            bail!("TRUSTED_PROXY_HOPS must be at most 16");
        }
        let metrics = load_metrics_config()?;

        Ok(Self {
            bind_addr,
            database_url,
            db_connect_timeout_secs,
            db_acquire_timeout_secs,
            db_statement_timeout_ms,
            db_pool,
            auth,
            fhir_base_url,
            search,
            cursor_secret,
            shutdown_timeout_secs,
            cors_allowed_origins,
            serve_docs,
            trusted_proxy_hops: trusted_proxy_hops as usize,
            metrics,
        })
    }
}

/// Optional explicit cursor key. It is deliberately not derived from
/// `JWT_SECRET`: one key per purpose, and asymmetric/JWKS deployments have no
/// shared secret at all. See `PgStore::load_or_create_cursor_secret`.
fn load_cursor_secret() -> Result<Option<Arc<[u8]>>> {
    let Some(secret) = load_env_or_file("CURSOR_SECRET")? else {
        return Ok(None);
    };
    if secret.len() < 32 {
        bail!("CURSOR_SECRET must be at least 32 characters");
    }
    Ok(Some(Arc::from(secret.into_bytes())))
}

// ---------------------------------------------------------------------------
// JWT mode dispatch
// ---------------------------------------------------------------------------

fn load_auth_config() -> Result<AuthConfig> {
    let mode = env::var("JWT_MODE")
        .unwrap_or_else(|_| "static".to_owned())
        .to_ascii_lowercase();
    let issuer = env::var("JWT_ISSUER").ok().filter(|s| !s.is_empty());
    let audience = env::var("JWT_AUDIENCE").ok().filter(|s| !s.is_empty());

    match mode.as_str() {
        "static" => load_static_auth(issuer.as_deref(), audience.as_deref()),
        "jwks" => load_jwks_auth(issuer, audience),
        other => bail!("unsupported JWT_MODE '{other}'; expected 'static' or 'jwks'"),
    }
}

fn load_db_pool_config() -> Result<DbPoolConfig> {
    let min_connections = parse_u32_env_var("DB_POOL_MIN_CONNECTIONS")?.unwrap_or(1);
    let max_connections = parse_u32_env_var("DB_POOL_MAX_CONNECTIONS")?.unwrap_or(10);
    let idle_timeout_secs = parse_u64_env_var("DB_POOL_IDLE_TIMEOUT_SECS")?;
    let max_lifetime_secs = parse_u64_env_var("DB_POOL_MAX_LIFETIME_SECS")?;

    if min_connections == 0 {
        bail!("DB_POOL_MIN_CONNECTIONS must be greater than 0");
    }
    if max_connections == 0 {
        bail!("DB_POOL_MAX_CONNECTIONS must be greater than 0");
    }
    if min_connections > max_connections {
        bail!("DB_POOL_MIN_CONNECTIONS must be less than or equal to DB_POOL_MAX_CONNECTIONS");
    }
    if idle_timeout_secs == Some(0) {
        bail!("DB_POOL_IDLE_TIMEOUT_SECS must be greater than 0");
    }
    if max_lifetime_secs == Some(0) {
        bail!("DB_POOL_MAX_LIFETIME_SECS must be greater than 0");
    }

    Ok(DbPoolConfig {
        min_connections,
        max_connections,
        idle_timeout_secs,
        max_lifetime_secs,
    })
}

fn load_search_config() -> Result<SearchConfig> {
    let default_count =
        parse_u32_env_var("SEARCH_DEFAULT_COUNT")?.unwrap_or(DEFAULT_SEARCH_PAGE_COUNT);
    let max_count = parse_u32_env_var("SEARCH_MAX_COUNT")?.unwrap_or(DEFAULT_MAX_SEARCH_PAGE_COUNT);

    if default_count == 0 {
        bail!("SEARCH_DEFAULT_COUNT must be greater than 0");
    }

    if max_count == 0 {
        bail!("SEARCH_MAX_COUNT must be greater than 0");
    }

    if default_count > max_count {
        bail!("SEARCH_DEFAULT_COUNT must be less than or equal to SEARCH_MAX_COUNT");
    }

    Ok(SearchConfig {
        default_count,
        max_count,
    })
}

// --- static mode ---

fn load_static_auth(issuer: Option<&str>, audience: Option<&str>) -> Result<AuthConfig> {
    let algorithm =
        parse_algorithm(&env::var("JWT_ALGORITHM").unwrap_or_else(|_| "HS512".to_owned()))?;
    let validation = build_validation(algorithm, issuer, audience);

    match algorithm {
        Algorithm::HS256 | Algorithm::HS384 | Algorithm::HS512 => {
            let secret = load_env_or_file("JWT_SECRET")?.with_context(|| {
                format!("missing JWT_SECRET or JWT_SECRET_FILE for {algorithm:?} verification")
            })?;
            validate_hmac_secret(&secret)?;
            maybe_warn_on_development_secret(&secret);
            Ok(AuthConfig::Static(StaticKeyConfig {
                decoding_key: Arc::new(
                    jsonwebtoken::DecodingKey::from_secret(secret.as_bytes())
                        .context("invalid JWT_SECRET")?,
                ),
                validation: Arc::new(validation),
            }))
        }
        Algorithm::RS256
        | Algorithm::RS384
        | Algorithm::RS512
        | Algorithm::PS256
        | Algorithm::PS384
        | Algorithm::PS512 => {
            require_audience(audience, "an RSA public key")?;
            let pem = load_public_key_pem()?;
            Ok(AuthConfig::Static(StaticKeyConfig::from_rsa_pem(
                &pem, validation,
            )?))
        }
        unsupported => bail!("unsupported JWT_ALGORITHM '{unsupported:?}'"),
    }
}

// --- jwks mode ---

/// Minimum allowed JWKS refresh interval, in seconds.
///
/// Zero or unreasonably small values are rejected at configuration time so a
/// misconfiguration cannot hammer the JWKS endpoint or spin the refresh task
/// into a tight loop.
pub const MIN_JWKS_REFRESH_SECS: u64 = 60;

fn load_jwks_auth(issuer: Option<String>, audience: Option<String>) -> Result<AuthConfig> {
    let jwks_uri =
        env::var("JWT_JWKS_URI").context("JWT_JWKS_URI is required when JWT_MODE=jwks")?;
    require_audience(audience.as_deref(), "a JWKS provider")?;

    url::Url::parse(&jwks_uri)
        .with_context(|| format!("JWT_JWKS_URI '{jwks_uri}' is not a valid URL"))?;

    // Distinguish a missing variable (default 300) from an invalid value: a
    // typo or non-numeric value fails configuration instead of silently
    // falling back to the default and hiding the deployment mistake.
    let refresh_secs = parse_u64_env_var("JWT_JWKS_REFRESH_SECS")?.unwrap_or(300);
    if refresh_secs < MIN_JWKS_REFRESH_SECS {
        bail!(
            "JWT_JWKS_REFRESH_SECS must be at least {MIN_JWKS_REFRESH_SECS} seconds (got {refresh_secs})"
        );
    }

    // Start with an empty key store; main.rs performs the initial fetch before
    // serving requests.
    let key_store = Arc::new(RwLock::new(JwkSet { keys: vec![] }));

    Ok(AuthConfig::Jwks(JwksConfig {
        key_store,
        jwks_uri,
        refresh_secs,
        issuer,
        audience,
    }))
}

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

/// Require `JWT_AUDIENCE` when tokens are verified with a public key. Such a
/// key usually belongs to an identity provider that signs tokens for many
/// services; without an audience check, a token minted for any of them (with
/// a `read` scope) would also open this server. An HMAC secret is private to
/// this server, so its tokens cannot have been meant for another service.
fn require_audience(audience: Option<&str>, key_source: &str) -> Result<()> {
    if audience.is_none() {
        bail!(
            "JWT_AUDIENCE is required when tokens are verified with {key_source}: \
             set it to the audience your identity provider puts in tokens for this server"
        );
    }
    Ok(())
}

/// Minimum `JWT_SECRET` length, in bytes. 64 bytes is the HS512 block-size
/// key length RFC 7518 requires for HS512, the default algorithm. The docs
/// generate it with `openssl rand -hex 64` (128 characters, 512 random bits).
const MIN_JWT_SECRET_BYTES: usize = 64;

fn validate_hmac_secret(secret: &str) -> Result<()> {
    if secret.len() < MIN_JWT_SECRET_BYTES {
        bail!(
            "JWT_SECRET must be at least {MIN_JWT_SECRET_BYTES} characters for HMAC JWT \
             verification; generate one with `openssl rand -hex 64`"
        );
    }
    Ok(())
}

fn maybe_warn_on_development_secret(secret: &str) {
    let normalized = secret.to_ascii_lowercase();
    if normalized.contains("change-me")
        || normalized.contains("dev-secret")
        || normalized.contains("example")
        || normalized.contains("test-secret")
    {
        warn!(
            "JWT_SECRET appears to be a development value; do not reuse it outside local testing"
        );
    }
}

fn load_env_or_file(name: &str) -> Result<Option<String>> {
    match env::var(name) {
        Ok(value) if !value.trim().is_empty() => return Ok(Some(value)),
        Ok(_) | Err(env::VarError::NotPresent) => {}
        Err(env::VarError::NotUnicode(_)) => {
            return Err(anyhow!("{name} contains invalid unicode"));
        }
    }

    let file_var = format!("{name}_FILE");
    match env::var(&file_var) {
        Ok(path) if !path.trim().is_empty() => {
            let value = fs::read_to_string(&path)
                .with_context(|| format!("failed to read {name} from {path}"))?;
            let value = value.trim_end_matches(['\r', '\n']).to_owned();
            if value.is_empty() {
                bail!("{file_var} points to an empty file");
            }
            Ok(Some(value))
        }
        Ok(_) | Err(env::VarError::NotPresent) => Ok(None),
        Err(env::VarError::NotUnicode(_)) => Err(anyhow!("{file_var} contains invalid unicode")),
    }
}

fn load_public_key_pem() -> Result<String> {
    match (
        env::var("JWT_PUBLIC_KEY_PEM"),
        env::var("JWT_PUBLIC_KEY_PATH"),
    ) {
        (Ok(pem), _) if !pem.trim().is_empty() => Ok(pem),
        (_, Ok(path)) if !path.trim().is_empty() => fs::read_to_string(&path)
            .with_context(|| format!("failed to read JWT public key from {path}")),
        _ => Err(anyhow!(
            "missing JWT public key; set JWT_PUBLIC_KEY_PEM or JWT_PUBLIC_KEY_PATH"
        )),
    }
}

fn parse_algorithm(value: &str) -> Result<Algorithm> {
    match value.trim().to_ascii_uppercase().as_str() {
        "HS256" => Ok(Algorithm::HS256),
        "HS384" => Ok(Algorithm::HS384),
        "HS512" => Ok(Algorithm::HS512),
        "RS256" => Ok(Algorithm::RS256),
        "RS384" => Ok(Algorithm::RS384),
        "RS512" => Ok(Algorithm::RS512),
        "PS256" => Ok(Algorithm::PS256),
        "PS384" => Ok(Algorithm::PS384),
        "PS512" => Ok(Algorithm::PS512),
        "ES256" | "ES384" | "ES512" | "EDDSA" => bail!(
            "JWT_ALGORITHM '{value}' is no longer supported: elliptic-curve signatures are \
             below the accepted strength; use HS512 or RSA (RS*/PS*) with a key of at least \
             {} bits",
            crate::auth::MIN_RSA_MODULUS_BITS
        ),
        other => bail!("unsupported JWT_ALGORITHM '{other}'"),
    }
}

fn parse_cors_allowed_origins() -> Result<Vec<HeaderValue>> {
    env::var("CORS_ALLOWED_ORIGINS")
        .ok()
        .map(|value| {
            value
                .split(',')
                .map(str::trim)
                .filter(|origin| !origin.is_empty())
                .map(|origin| {
                    HeaderValue::from_str(origin)
                        .with_context(|| format!("invalid CORS origin header value '{origin}'"))
                })
                .collect::<Result<Vec<_>>>()
        })
        .transpose()
        .map(|origins| origins.unwrap_or_default())
}

fn parse_u32_env_var(name: &str) -> Result<Option<u32>> {
    env::var(name)
        .ok()
        .map(|value| {
            value
                .parse::<u32>()
                .with_context(|| format!("{name} must be an unsigned integer"))
        })
        .transpose()
}

fn parse_u64_env_var(name: &str) -> Result<Option<u64>> {
    env::var(name)
        .ok()
        .map(|value| {
            value
                .parse::<u64>()
                .with_context(|| format!("{name} must be an unsigned integer"))
        })
        .transpose()
}

fn env_flag(name: &str) -> bool {
    env::var(name)
        .ok()
        .map(|v| matches!(v.as_str(), "1" | "true" | "TRUE" | "yes" | "YES"))
        .unwrap_or(false)
}

// ---------------------------------------------------------------------------
// Metrics config
// ---------------------------------------------------------------------------

fn load_metrics_config() -> Result<MetricsConfig> {
    let enabled = parse_metrics_enabled()?;
    let bind_addr = env::var("METRICS_BIND_ADDR")
        .unwrap_or_else(|_| "0.0.0.0:9090".to_owned())
        .parse::<SocketAddr>()
        .with_context(|| {
            "METRICS_BIND_ADDR must be a valid socket address (host:port)".to_owned()
        })?;
    Ok(MetricsConfig { enabled, bind_addr })
}

/// Strict, case-insensitive boolean parser for `METRICS_ENABLED`.
///
/// Accepts the repository's established true/false spellings and rejects any
/// other value instead of silently treating a typo as disabled. Defaults to
/// `true` so packaged deployments get monitoring for free.
fn parse_metrics_enabled() -> Result<bool> {
    match env::var("METRICS_ENABLED") {
        Ok(value) => match value.to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" => Ok(true),
            "0" | "false" | "no" => Ok(false),
            other => {
                bail!("METRICS_ENABLED must be a boolean (true/false/yes/no/1/0); got '{other}'")
            }
        },
        Err(env::VarError::NotPresent) => Ok(true),
        Err(env::VarError::NotUnicode(_)) => bail!("METRICS_ENABLED contains invalid unicode"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    // Guard to serialize env-mutating tests (env vars are process-global).
    static ENV_MUTEX: Mutex<()> = Mutex::new(());

    /// Helper: run a closure with specific env vars set, then restore them.
    fn with_env_vars<F: FnOnce()>(vars: &[(&str, Option<&str>)], f: F) {
        let _lock = ENV_MUTEX
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut saved: Vec<(&str, Option<String>)> = Vec::new();
        for &(key, val) in vars {
            saved.push((key, env::var(key).ok()));
            // SAFETY: tests are serialized via ENV_MUTEX so no concurrent access.
            unsafe {
                match val {
                    Some(v) => env::set_var(key, v),
                    None => env::remove_var(key),
                }
            }
        }
        f();
        for (key, old_val) in saved {
            // SAFETY: tests are serialized via ENV_MUTEX so no concurrent access.
            unsafe {
                match old_val {
                    Some(v) => env::set_var(key, v),
                    None => env::remove_var(key),
                }
            }
        }
    }

    // -----------------------------------------------------------------------
    // parse_algorithm
    // -----------------------------------------------------------------------

    #[test]
    fn parse_algorithm_all_supported() {
        assert_eq!(parse_algorithm("HS256").unwrap(), Algorithm::HS256);
        assert_eq!(parse_algorithm("HS384").unwrap(), Algorithm::HS384);
        assert_eq!(parse_algorithm("HS512").unwrap(), Algorithm::HS512);
        assert_eq!(parse_algorithm("RS256").unwrap(), Algorithm::RS256);
        assert_eq!(parse_algorithm("RS384").unwrap(), Algorithm::RS384);
        assert_eq!(parse_algorithm("RS512").unwrap(), Algorithm::RS512);
        assert_eq!(parse_algorithm("PS256").unwrap(), Algorithm::PS256);
        assert_eq!(parse_algorithm("PS384").unwrap(), Algorithm::PS384);
        assert_eq!(parse_algorithm("PS512").unwrap(), Algorithm::PS512);
    }

    #[test]
    fn parse_algorithm_rejects_elliptic_curves() {
        for alg in ["ES256", "ES384", "ES512", "EdDSA"] {
            let err = parse_algorithm(alg).unwrap_err();
            assert!(err.to_string().contains("no longer supported"), "{alg}");
        }
    }

    #[test]
    fn parse_algorithm_case_insensitive() {
        assert_eq!(parse_algorithm("hs256").unwrap(), Algorithm::HS256);
        assert_eq!(parse_algorithm("  Rs384  ").unwrap(), Algorithm::RS384);
    }

    #[test]
    fn parse_algorithm_unsupported() {
        let err = parse_algorithm("NONE").unwrap_err();
        assert!(err.to_string().contains("unsupported JWT_ALGORITHM"));
    }

    // -----------------------------------------------------------------------
    // validate_hmac_secret
    // -----------------------------------------------------------------------

    #[test]
    fn validate_hmac_secret_accepts_long() {
        assert!(validate_hmac_secret(&"a".repeat(64)).is_ok());
    }

    #[test]
    fn validate_hmac_secret_rejects_short() {
        let err = validate_hmac_secret(&"a".repeat(63)).unwrap_err();
        assert!(err.to_string().contains("at least 64 characters"));
    }

    // -----------------------------------------------------------------------
    // maybe_warn_on_development_secret (smoke test — just ensure no panic)
    // -----------------------------------------------------------------------

    #[test]
    fn warn_on_development_secret_does_not_panic() {
        maybe_warn_on_development_secret("change-me-secret-0123456789abcd");
        maybe_warn_on_development_secret("dev-secret-0123456789abcdefghij");
        maybe_warn_on_development_secret("example-0123456789abcdefghijklm");
        maybe_warn_on_development_secret("test-secret-0123456789abcdefghi");
        maybe_warn_on_development_secret("perfect-production-secret-000000");
    }

    #[test]
    fn load_env_or_file_prefers_env_var() {
        let tmp = "/tmp/__test_preferred_env_secret.txt";
        std::fs::write(tmp, "from-file").expect("write tmp file");
        with_env_vars(
            &[
                ("__TEST_SECRET", Some("from-env")),
                ("__TEST_SECRET_FILE", Some(tmp)),
            ],
            || {
                let value = load_env_or_file("__TEST_SECRET").unwrap();
                assert_eq!(value.as_deref(), Some("from-env"));
            },
        );
        let _ = std::fs::remove_file(tmp);
    }

    #[test]
    fn load_env_or_file_reads_file() {
        let tmp = "/tmp/__test_secret_from_file.txt";
        std::fs::write(tmp, "from-file\n").expect("write tmp file");
        with_env_vars(
            &[("__TEST_SECRET", None), ("__TEST_SECRET_FILE", Some(tmp))],
            || {
                let value = load_env_or_file("__TEST_SECRET").unwrap();
                assert_eq!(value.as_deref(), Some("from-file"));
            },
        );
        let _ = std::fs::remove_file(tmp);
    }

    // -----------------------------------------------------------------------
    // env_flag
    // -----------------------------------------------------------------------

    #[test]
    fn env_flag_truthy_values() {
        with_env_vars(&[("__TEST_FLAG", Some("1"))], || {
            assert!(env_flag("__TEST_FLAG"));
        });
        with_env_vars(&[("__TEST_FLAG", Some("true"))], || {
            assert!(env_flag("__TEST_FLAG"));
        });
        with_env_vars(&[("__TEST_FLAG", Some("TRUE"))], || {
            assert!(env_flag("__TEST_FLAG"));
        });
        with_env_vars(&[("__TEST_FLAG", Some("yes"))], || {
            assert!(env_flag("__TEST_FLAG"));
        });
        with_env_vars(&[("__TEST_FLAG", Some("YES"))], || {
            assert!(env_flag("__TEST_FLAG"));
        });
    }

    #[test]
    fn env_flag_falsy_values() {
        with_env_vars(&[("__TEST_FLAG", Some("0"))], || {
            assert!(!env_flag("__TEST_FLAG"));
        });
        with_env_vars(&[("__TEST_FLAG", Some("false"))], || {
            assert!(!env_flag("__TEST_FLAG"));
        });
        with_env_vars(&[("__TEST_FLAG", None)], || {
            assert!(!env_flag("__TEST_FLAG"));
        });
    }

    // -----------------------------------------------------------------------
    // metrics config
    // -----------------------------------------------------------------------

    #[test]
    fn metrics_defaults_enabled_on_0_0_0_0_9090() {
        with_env_vars(
            &[("METRICS_ENABLED", None), ("METRICS_BIND_ADDR", None)],
            || {
                let cfg = load_metrics_config().unwrap();
                assert!(cfg.enabled, "metrics must default to enabled");
                assert_eq!(cfg.bind_addr, "0.0.0.0:9090".parse::<SocketAddr>().unwrap());
            },
        );
    }

    #[test]
    fn metrics_disabled_spellings() {
        for v in ["false", "FALSE", "0", "no", "NO"] {
            with_env_vars(
                &[("METRICS_ENABLED", Some(v)), ("METRICS_BIND_ADDR", None)],
                || {
                    assert!(
                        !load_metrics_config().unwrap().enabled,
                        "'{v}' must disable metrics"
                    );
                },
            );
        }
    }

    #[test]
    fn metrics_enabled_spellings() {
        for v in ["true", "TRUE", "1", "yes", "YES"] {
            with_env_vars(
                &[("METRICS_ENABLED", Some(v)), ("METRICS_BIND_ADDR", None)],
                || {
                    assert!(
                        load_metrics_config().unwrap().enabled,
                        "'{v}' must enable metrics"
                    );
                },
            );
        }
    }

    #[test]
    fn metrics_rejects_invalid_boolean() {
        for v in ["tru", "enabled", " yes", "yes ", "True "] {
            with_env_vars(
                &[("METRICS_ENABLED", Some(v)), ("METRICS_BIND_ADDR", None)],
                || {
                    let err = load_metrics_config().unwrap_err();
                    assert!(
                        err.to_string().contains("METRICS_ENABLED"),
                        "'{v}' must be rejected: {err}"
                    );
                },
            );
        }
    }

    #[test]
    fn metrics_valid_bind_override() {
        with_env_vars(
            &[
                ("METRICS_ENABLED", None),
                ("METRICS_BIND_ADDR", Some("127.0.0.1:9191")),
            ],
            || {
                let cfg = load_metrics_config().unwrap();
                assert_eq!(
                    cfg.bind_addr,
                    "127.0.0.1:9191".parse::<SocketAddr>().unwrap()
                );
            },
        );
    }

    #[test]
    fn metrics_rejects_empty_bind_addr() {
        with_env_vars(
            &[("METRICS_ENABLED", None), ("METRICS_BIND_ADDR", Some(""))],
            || {
                let err = load_metrics_config().unwrap_err();
                assert!(err.to_string().contains("METRICS_BIND_ADDR"));
            },
        );
    }

    #[test]
    fn metrics_rejects_invalid_bind_addr() {
        with_env_vars(
            &[
                ("METRICS_ENABLED", None),
                ("METRICS_BIND_ADDR", Some("not-an-address")),
            ],
            || {
                let err = load_metrics_config().unwrap_err();
                assert!(err.to_string().contains("METRICS_BIND_ADDR"));
            },
        );
    }

    #[test]
    fn from_env_reads_metrics_config() {
        with_env_vars(
            &[
                ("METRICS_ENABLED", Some("false")),
                ("METRICS_BIND_ADDR", Some("127.0.0.1:9191")),
                ("DATABASE_URL", Some("postgres://localhost/test")),
                ("JWT_MODE", Some("static")),
                ("JWT_ALGORITHM", Some("HS256")),
                (
                    "JWT_SECRET",
                    Some("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"),
                ),
            ],
            || {
                let config = AppConfig::from_env().unwrap();
                assert!(!config.metrics.enabled);
                assert_eq!(
                    config.metrics.bind_addr,
                    "127.0.0.1:9191".parse::<SocketAddr>().unwrap()
                );
            },
        );
    }

    // -----------------------------------------------------------------------
    // parse_cors_allowed_origins
    // -----------------------------------------------------------------------

    #[test]
    fn parse_cors_empty_when_unset() {
        with_env_vars(&[("CORS_ALLOWED_ORIGINS", None)], || {
            let origins = parse_cors_allowed_origins().unwrap();
            assert!(origins.is_empty());
        });
    }

    #[test]
    fn parse_cors_single_origin() {
        with_env_vars(
            &[("CORS_ALLOWED_ORIGINS", Some("https://example.com"))],
            || {
                let origins = parse_cors_allowed_origins().unwrap();
                assert_eq!(origins.len(), 1);
                assert_eq!(origins[0].to_str().unwrap(), "https://example.com");
            },
        );
    }

    #[test]
    fn parse_cors_multiple_origins() {
        with_env_vars(
            &[(
                "CORS_ALLOWED_ORIGINS",
                Some("https://a.com, https://b.com , https://c.com"),
            )],
            || {
                let origins = parse_cors_allowed_origins().unwrap();
                assert_eq!(origins.len(), 3);
            },
        );
    }

    // -----------------------------------------------------------------------
    // load_auth_config (integration-level, env-driven)
    // -----------------------------------------------------------------------

    #[test]
    fn load_static_hmac_from_env() {
        with_env_vars(
            &[
                ("JWT_MODE", Some("static")),
                ("JWT_ALGORITHM", Some("HS256")),
                (
                    "JWT_SECRET",
                    Some("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"),
                ),
                ("JWT_ISSUER", None),
                ("JWT_AUDIENCE", None),
                ("JWT_PUBLIC_KEY_PEM", None),
                ("JWT_PUBLIC_KEY_PATH", None),
            ],
            || {
                let auth = load_auth_config().unwrap();
                assert!(matches!(auth, AuthConfig::Static(_)));
            },
        );
    }

    #[test]
    fn load_static_hmac_missing_secret() {
        with_env_vars(
            &[
                ("JWT_MODE", Some("static")),
                ("JWT_ALGORITHM", Some("HS256")),
                ("JWT_SECRET", None),
                ("JWT_SECRET_FILE", None),
                ("JWT_PUBLIC_KEY_PEM", None),
                ("JWT_PUBLIC_KEY_PATH", None),
            ],
            || {
                let result = load_auth_config();
                assert!(result.is_err());
                assert!(result.unwrap_err().to_string().contains("JWT_SECRET"));
            },
        );
    }

    #[test]
    fn load_static_hmac_secret_too_short() {
        with_env_vars(
            &[
                ("JWT_MODE", Some("static")),
                ("JWT_ALGORITHM", Some("HS256")),
                ("JWT_SECRET", Some("short")),
                ("JWT_SECRET_FILE", None),
                ("JWT_PUBLIC_KEY_PEM", None),
                ("JWT_PUBLIC_KEY_PATH", None),
            ],
            || {
                let result = load_auth_config();
                assert!(result.is_err());
                assert!(result.unwrap_err().to_string().contains("at least 64"));
            },
        );
    }

    #[test]
    fn load_unsupported_mode() {
        with_env_vars(&[("JWT_MODE", Some("bogus"))], || {
            let result = load_auth_config();
            assert!(result.is_err());
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("unsupported JWT_MODE")
            );
        });
    }

    #[test]
    fn load_jwks_mode_from_env() {
        with_env_vars(
            &[
                ("JWT_MODE", Some("jwks")),
                (
                    "JWT_JWKS_URI",
                    Some("https://example.com/.well-known/jwks.json"),
                ),
                ("JWT_JWKS_REFRESH_SECS", None),
                ("JWT_ISSUER", Some("https://issuer.example.com")),
                ("JWT_AUDIENCE", Some("my-audience")),
            ],
            || {
                let auth = load_auth_config().unwrap();
                assert!(matches!(auth, AuthConfig::Jwks(_)));
            },
        );
    }

    #[test]
    fn load_jwks_mode_missing_uri() {
        with_env_vars(
            &[
                ("JWT_AUDIENCE", Some("nissefhir")),
                ("JWT_MODE", Some("jwks")),
                ("JWT_JWKS_URI", None),
            ],
            || {
                let result = load_auth_config();
                assert!(result.is_err());
                assert!(result.unwrap_err().to_string().contains("JWT_JWKS_URI"));
            },
        );
    }

    #[test]
    fn public_key_verification_requires_an_audience() {
        for vars in [
            vec![
                ("JWT_MODE", Some("jwks")),
                ("JWT_JWKS_URI", Some("https://example.com/jwks.json")),
                ("JWT_AUDIENCE", None),
            ],
            vec![
                ("JWT_MODE", Some("static")),
                ("JWT_ALGORITHM", Some("RS256")),
                ("JWT_AUDIENCE", None),
            ],
            vec![
                ("JWT_MODE", Some("static")),
                ("JWT_ALGORITHM", Some("PS512")),
                ("JWT_AUDIENCE", Some("")),
            ],
        ] {
            with_env_vars(&vars, || {
                let error = load_auth_config().expect_err("an audience is required");
                assert!(error.to_string().contains("JWT_AUDIENCE is required"));
            });
        }
    }

    #[test]
    fn hmac_verification_does_not_require_an_audience() {
        with_env_vars(
            &[
                ("JWT_MODE", Some("static")),
                ("JWT_ALGORITHM", Some("HS256")),
                (
                    "JWT_SECRET",
                    Some("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"),
                ),
                ("JWT_SECRET_FILE", None),
                ("JWT_AUDIENCE", None),
            ],
            || {
                load_auth_config().expect("HMAC needs no audience");
            },
        );
    }

    #[test]
    fn load_jwks_mode_invalid_uri() {
        with_env_vars(
            &[
                ("JWT_MODE", Some("jwks")),
                ("JWT_JWKS_URI", Some("not a url")),
                ("JWT_ISSUER", None),
                ("JWT_AUDIENCE", Some("nissefhir")),
            ],
            || {
                let result = load_auth_config();
                assert!(result.is_err());
                assert!(result.unwrap_err().to_string().contains("not a valid URL"));
            },
        );
    }

    #[test]
    fn load_jwks_rejects_zero_refresh_secs() {
        with_env_vars(
            &[
                ("JWT_MODE", Some("jwks")),
                ("JWT_JWKS_URI", Some("https://example.com/jwks.json")),
                ("JWT_JWKS_REFRESH_SECS", Some("0")),
                ("JWT_ISSUER", None),
                ("JWT_AUDIENCE", Some("nissefhir")),
            ],
            || {
                let result = load_auth_config();
                assert!(result.is_err());
                assert!(
                    result
                        .unwrap_err()
                        .to_string()
                        .contains("JWT_JWKS_REFRESH_SECS")
                );
            },
        );
    }

    #[test]
    fn load_jwks_rejects_small_refresh_secs() {
        with_env_vars(
            &[
                ("JWT_MODE", Some("jwks")),
                ("JWT_JWKS_URI", Some("https://example.com/jwks.json")),
                ("JWT_JWKS_REFRESH_SECS", Some("10")),
                ("JWT_ISSUER", None),
                ("JWT_AUDIENCE", Some("nissefhir")),
            ],
            || {
                let result = load_auth_config();
                assert!(result.is_err());
                assert!(
                    result
                        .unwrap_err()
                        .to_string()
                        .contains("JWT_JWKS_REFRESH_SECS")
                );
            },
        );
    }

    #[test]
    fn load_jwks_rejects_invalid_refresh_secs() {
        with_env_vars(
            &[
                ("JWT_MODE", Some("jwks")),
                ("JWT_JWKS_URI", Some("https://example.com/jwks.json")),
                ("JWT_JWKS_REFRESH_SECS", Some("abc")),
                ("JWT_ISSUER", None),
                ("JWT_AUDIENCE", Some("nissefhir")),
            ],
            || {
                let result = load_auth_config();
                assert!(result.is_err());
                let err = result.unwrap_err().to_string();
                assert!(
                    err.contains("JWT_JWKS_REFRESH_SECS"),
                    "must reference the variable: {err}"
                );
                assert!(
                    err.contains("unsigned integer"),
                    "must explain the parse failure: {err}"
                );
            },
        );
    }

    #[test]
    fn load_jwks_accepts_min_refresh_secs() {
        with_env_vars(
            &[
                ("JWT_MODE", Some("jwks")),
                ("JWT_JWKS_URI", Some("https://example.com/jwks.json")),
                ("JWT_JWKS_REFRESH_SECS", Some("60")),
                ("JWT_ISSUER", None),
                ("JWT_AUDIENCE", Some("nissefhir")),
            ],
            || {
                let auth = load_auth_config().unwrap();
                let AuthConfig::Jwks(jc) = auth else {
                    panic!("expected Jwks config");
                };
                assert_eq!(jc.refresh_secs, 60);
            },
        );
    }

    #[test]
    fn load_static_rsa_missing_key() {
        with_env_vars(
            &[
                ("JWT_AUDIENCE", Some("nissefhir")),
                ("JWT_MODE", Some("static")),
                ("JWT_ALGORITHM", Some("RS256")),
                ("JWT_SECRET", None),
                ("JWT_SECRET_FILE", None),
                ("JWT_PUBLIC_KEY_PEM", None),
                ("JWT_PUBLIC_KEY_PATH", None),
            ],
            || {
                let result = load_auth_config();
                assert!(result.is_err());
                assert!(result.unwrap_err().to_string().contains("JWT public key"));
            },
        );
    }

    // A 2048-bit RSA public key: below the accepted minimum.
    const TEST_RSA_2048_PUB_PEM: &str = "-----BEGIN PUBLIC KEY-----\nMIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEAu1SU1LfVLPHCozMxH2Mo\n4lgOEePzNm0tRgeLezV6ffAt0gunVTLw7onLRnrq0/IzW7yWR7QkrmBL7jTKEn5u\n+qKhbwKfBstIs+bMY2Zkp18gnTxklLgs0gG+o0561MRpmHAXE5gTa5RiP3InC8gJ\ncLJPQGmNR/Vu36MThEoSjks2Lg2aaGr/sMbmGrUK5cYXWIFiAPxsWfRMUSN7YZFJ\nkdqPsm9Lo1E9jqnukEif+F61VBJ6mIUfpE6YiOvJim2rk+0M20IHXBQ/8v7U5I7r\nXIq6NKPHKxR3n9+niPKtkHQCb3TGpN/M5W7g7XyxAZ3RYMg+hWqcIGXflNiLt5Ei\nQwIDAQAB\n-----END PUBLIC KEY-----";

    const TEST_RSA_4096_PUB_PEM: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/jwt/rsa-4096-public.pem"
    ));

    #[test]
    fn load_static_rsa_with_pem() {
        with_env_vars(
            &[
                ("JWT_MODE", Some("static")),
                ("JWT_ALGORITHM", Some("RS256")),
                ("JWT_SECRET", None),
                ("JWT_SECRET_FILE", None),
                ("JWT_PUBLIC_KEY_PEM", Some(TEST_RSA_4096_PUB_PEM)),
                ("JWT_PUBLIC_KEY_PATH", None),
                ("JWT_ISSUER", None),
                ("JWT_AUDIENCE", Some("nissefhir")),
            ],
            || {
                let auth = load_auth_config().unwrap();
                assert!(matches!(auth, AuthConfig::Static(_)));
            },
        );
    }

    #[test]
    fn load_static_rsa_rejects_keys_under_4096_bits() {
        let rsa_3072 = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/jwt/rsa-3072-public.pem"
        ));
        for pem in [TEST_RSA_2048_PUB_PEM, rsa_3072] {
            with_env_vars(
                &[
                    ("JWT_MODE", Some("static")),
                    ("JWT_ALGORITHM", Some("RS256")),
                    ("JWT_PUBLIC_KEY_PEM", Some(pem)),
                    ("JWT_PUBLIC_KEY_PATH", None),
                    ("JWT_ISSUER", None),
                    ("JWT_AUDIENCE", Some("nissefhir")),
                ],
                || {
                    let err = load_auth_config().expect_err("weak RSA key must be rejected");
                    assert!(format!("{err:#}").contains("at least 4096 bits"), "{err:#}");
                },
            );
        }
    }

    #[test]
    fn load_static_defaults_to_hs512() {
        with_env_vars(
            &[
                ("JWT_MODE", Some("static")),
                ("JWT_ALGORITHM", None),
                (
                    "JWT_SECRET",
                    Some("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"),
                ),
                ("JWT_SECRET_FILE", None),
                ("JWT_ISSUER", None),
                ("JWT_AUDIENCE", None),
            ],
            || {
                let AuthConfig::Static(sc) = load_auth_config().unwrap() else {
                    panic!("expected Static config");
                };
                assert_eq!(sc.validation.algorithms, vec![Algorithm::HS512]);
            },
        );
    }

    #[test]
    fn from_env_missing_database_url() {
        with_env_vars(
            &[("DATABASE_URL", None), ("DATABASE_URL_FILE", None)],
            || {
                let result = AppConfig::from_env();
                assert!(result.is_err());
                assert!(result.unwrap_err().to_string().contains("DATABASE_URL"));
            },
        );
    }

    #[test]
    fn from_env_static_mode_missing_secret_fails_at_startup() {
        with_env_vars(
            &[
                ("DATABASE_URL", Some("postgres://localhost/test")),
                ("DATABASE_URL_FILE", None),
                ("JWT_MODE", Some("static")),
                ("JWT_ALGORITHM", Some("HS256")),
                ("JWT_SECRET", None),
                ("JWT_SECRET_FILE", None),
                ("JWT_ISSUER", None),
                ("JWT_AUDIENCE", None),
                ("JWT_PUBLIC_KEY_PEM", None),
                ("JWT_PUBLIC_KEY_PATH", None),
            ],
            || {
                let result = AppConfig::from_env();
                assert!(result.is_err());
                assert!(result.unwrap_err().to_string().contains("JWT_SECRET"));
            },
        );
    }

    #[test]
    fn load_static_hmac_from_secret_file() {
        let tmp = "/tmp/__test_jwt_secret.txt";
        std::fs::write(
            tmp,
            "a-very-long-secret-from-file-0123456789abcdef0123456789abcdef0123456789\n",
        )
        .expect("write tmp file");
        with_env_vars(
            &[
                ("JWT_MODE", Some("static")),
                ("JWT_ALGORITHM", Some("HS256")),
                ("JWT_SECRET", None),
                ("JWT_SECRET_FILE", Some(tmp)),
                ("JWT_ISSUER", None),
                ("JWT_AUDIENCE", None),
                ("JWT_PUBLIC_KEY_PEM", None),
                ("JWT_PUBLIC_KEY_PATH", None),
            ],
            || {
                let auth = load_auth_config().unwrap();
                assert!(matches!(auth, AuthConfig::Static(_)));
            },
        );
        let _ = std::fs::remove_file(tmp);
    }

    #[test]
    fn from_env_reads_database_url_from_file() {
        let tmp = "/tmp/__test_database_url.txt";
        std::fs::write(tmp, "postgres://localhost/test-from-file\n").expect("write tmp file");
        with_env_vars(
            &[
                ("DATABASE_URL", None),
                ("DATABASE_URL_FILE", Some(tmp)),
                ("JWT_MODE", Some("static")),
                ("JWT_ALGORITHM", Some("HS256")),
                (
                    "JWT_SECRET",
                    Some("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"),
                ),
                ("JWT_SECRET_FILE", None),
                ("JWT_ISSUER", None),
                ("JWT_AUDIENCE", None),
                ("JWT_PUBLIC_KEY_PEM", None),
                ("JWT_PUBLIC_KEY_PATH", None),
            ],
            || {
                let config = AppConfig::from_env().unwrap();
                assert_eq!(config.database_url, "postgres://localhost/test-from-file");
            },
        );
        let _ = std::fs::remove_file(tmp);
    }

    // -----------------------------------------------------------------------
    // load_public_key_pem
    // -----------------------------------------------------------------------

    #[test]
    fn load_public_key_from_inline_pem() {
        with_env_vars(
            &[
                (
                    "JWT_PUBLIC_KEY_PEM",
                    Some("-----BEGIN PUBLIC KEY-----\nfake\n-----END PUBLIC KEY-----"),
                ),
                ("JWT_PUBLIC_KEY_PATH", None),
            ],
            || {
                let pem = load_public_key_pem().unwrap();
                assert!(pem.contains("BEGIN PUBLIC KEY"));
            },
        );
    }

    #[test]
    fn load_public_key_from_file() {
        // Write a temporary file
        let tmp = "/tmp/__test_jwt_public_key.pem";
        std::fs::write(
            tmp,
            "-----BEGIN PUBLIC KEY-----\ntest\n-----END PUBLIC KEY-----",
        )
        .expect("write tmp file");
        with_env_vars(
            &[
                ("JWT_PUBLIC_KEY_PEM", None),
                ("JWT_PUBLIC_KEY_PATH", Some(tmp)),
            ],
            || {
                let pem = load_public_key_pem().unwrap();
                assert!(pem.contains("BEGIN PUBLIC KEY"));
            },
        );
        let _ = std::fs::remove_file(tmp);
    }

    #[test]
    fn load_public_key_missing_both() {
        with_env_vars(
            &[("JWT_PUBLIC_KEY_PEM", None), ("JWT_PUBLIC_KEY_PATH", None)],
            || {
                let result = load_public_key_pem();
                assert!(result.is_err());
            },
        );
    }

    #[test]
    fn load_public_key_empty_pem_falls_through() {
        with_env_vars(
            &[
                ("JWT_PUBLIC_KEY_PEM", Some("   ")),
                ("JWT_PUBLIC_KEY_PATH", None),
            ],
            || {
                let result = load_public_key_pem();
                assert!(result.is_err());
            },
        );
    }

    // -----------------------------------------------------------------------
    // Full AppConfig::from_env with valid HMAC config
    // -----------------------------------------------------------------------

    #[test]
    fn from_env_with_full_hmac_config() {
        with_env_vars(
            &[
                ("DATABASE_URL", Some("postgres://localhost/test")),
                ("DB_CONNECT_TIMEOUT_SECS", Some("6")),
                ("DB_ACQUIRE_TIMEOUT_SECS", Some("7")),
                ("DB_STATEMENT_TIMEOUT_MS", Some("8000")),
                ("SHUTDOWN_TIMEOUT_SECS", Some("12")),
                ("BIND_ADDR", Some("127.0.0.1:9090")),
                ("FHIR_BASE_URL", Some("http://localhost:9090/fhir")),
                ("SEARCH_DEFAULT_COUNT", Some("15")),
                ("SEARCH_MAX_COUNT", Some("60")),
                ("JWT_MODE", Some("static")),
                ("JWT_ALGORITHM", Some("HS256")),
                (
                    "JWT_SECRET",
                    Some("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"),
                ),
                ("JWT_ISSUER", None),
                ("JWT_AUDIENCE", None),
                ("JWT_PUBLIC_KEY_PEM", None),
                ("JWT_PUBLIC_KEY_PATH", None),
                ("CORS_ALLOWED_ORIGINS", Some("https://example.com")),
                ("SERVE_DOCS", Some("true")),
            ],
            || {
                let config = AppConfig::from_env().unwrap();
                assert_eq!(config.bind_addr, "127.0.0.1:9090");
                assert_eq!(config.database_url, "postgres://localhost/test");
                assert_eq!(config.db_connect_timeout_secs, 6);
                assert_eq!(config.db_acquire_timeout_secs, 7);
                assert_eq!(config.db_statement_timeout_ms, 8000);
                assert_eq!(config.shutdown_timeout_secs, 12);
                assert_eq!(config.fhir_base_url, "http://localhost:9090/fhir");
                assert_eq!(config.search.default_count, 15);
                assert_eq!(config.search.max_count, 60);
                assert!(config.serve_docs);
                assert_eq!(config.cors_allowed_origins.len(), 1);
            },
        );
    }

    #[test]
    fn from_env_rejects_invalid_search_page_config() {
        with_env_vars(
            &[
                ("DATABASE_URL", Some("postgres://localhost/test")),
                ("SEARCH_DEFAULT_COUNT", Some("70")),
                ("SEARCH_MAX_COUNT", Some("60")),
                ("JWT_MODE", Some("static")),
                ("JWT_ALGORITHM", Some("HS256")),
                (
                    "JWT_SECRET",
                    Some("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"),
                ),
                ("JWT_ISSUER", None),
                ("JWT_AUDIENCE", None),
                ("JWT_PUBLIC_KEY_PEM", None),
                ("JWT_PUBLIC_KEY_PATH", None),
            ],
            || {
                let error = AppConfig::from_env().unwrap_err();
                assert!(error.to_string().contains(
                    "SEARCH_DEFAULT_COUNT must be less than or equal to SEARCH_MAX_COUNT"
                ));
            },
        );
    }

    #[test]
    fn from_env_uses_default_db_timeouts_when_unset() {
        with_env_vars(
            &[
                ("DATABASE_URL", Some("postgres://localhost/test")),
                ("DB_CONNECT_TIMEOUT_SECS", None),
                ("DB_ACQUIRE_TIMEOUT_SECS", None),
                ("DB_STATEMENT_TIMEOUT_MS", None),
                ("JWT_MODE", Some("static")),
                ("JWT_ALGORITHM", Some("HS256")),
                (
                    "JWT_SECRET",
                    Some("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"),
                ),
                ("JWT_ISSUER", None),
                ("JWT_AUDIENCE", None),
                ("JWT_PUBLIC_KEY_PEM", None),
                ("JWT_PUBLIC_KEY_PATH", None),
            ],
            || {
                let config = AppConfig::from_env().unwrap();
                assert_eq!(config.db_connect_timeout_secs, 5);
                assert_eq!(config.db_acquire_timeout_secs, 5);
                assert_eq!(config.db_statement_timeout_ms, 10_000);
            },
        );
    }

    #[test]
    fn from_env_rejects_zero_shutdown_timeout() {
        with_env_vars(
            &[
                ("DATABASE_URL", Some("postgres://localhost/test")),
                ("SHUTDOWN_TIMEOUT_SECS", Some("0")),
                ("JWT_MODE", Some("static")),
                ("JWT_ALGORITHM", Some("HS256")),
                (
                    "JWT_SECRET",
                    Some("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"),
                ),
                ("JWT_ISSUER", None),
                ("JWT_AUDIENCE", None),
                ("JWT_PUBLIC_KEY_PEM", None),
                ("JWT_PUBLIC_KEY_PATH", None),
            ],
            || {
                let error = AppConfig::from_env().unwrap_err();
                assert!(
                    error
                        .to_string()
                        .contains("SHUTDOWN_TIMEOUT_SECS must be greater than 0")
                );
            },
        );
    }

    #[test]
    fn from_env_uses_default_shutdown_timeout_when_unset() {
        with_env_vars(
            &[
                ("DATABASE_URL", Some("postgres://localhost/test")),
                ("SHUTDOWN_TIMEOUT_SECS", None),
                ("JWT_MODE", Some("static")),
                ("JWT_ALGORITHM", Some("HS256")),
                (
                    "JWT_SECRET",
                    Some("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"),
                ),
                ("JWT_ISSUER", None),
                ("JWT_AUDIENCE", None),
                ("JWT_PUBLIC_KEY_PEM", None),
                ("JWT_PUBLIC_KEY_PATH", None),
            ],
            || {
                let config = AppConfig::from_env().unwrap();
                assert_eq!(config.shutdown_timeout_secs, 10);
            },
        );
    }

    #[test]
    fn from_env_rejects_zero_db_statement_timeout() {
        with_env_vars(
            &[
                ("DATABASE_URL", Some("postgres://localhost/test")),
                ("DB_STATEMENT_TIMEOUT_MS", Some("0")),
                ("JWT_MODE", Some("static")),
                ("JWT_ALGORITHM", Some("HS256")),
                (
                    "JWT_SECRET",
                    Some("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"),
                ),
                ("JWT_ISSUER", None),
                ("JWT_AUDIENCE", None),
                ("JWT_PUBLIC_KEY_PEM", None),
                ("JWT_PUBLIC_KEY_PATH", None),
            ],
            || {
                let error = AppConfig::from_env().unwrap_err();
                assert!(
                    error
                        .to_string()
                        .contains("DB_STATEMENT_TIMEOUT_MS must be greater than 0")
                );
            },
        );
    }

    // -----------------------------------------------------------------------
    // load_db_pool_config
    // -----------------------------------------------------------------------

    #[test]
    fn db_pool_uses_defaults_when_unset() {
        with_env_vars(
            &[
                ("DB_POOL_MIN_CONNECTIONS", None),
                ("DB_POOL_MAX_CONNECTIONS", None),
                ("DB_POOL_IDLE_TIMEOUT_SECS", None),
                ("DB_POOL_MAX_LIFETIME_SECS", None),
            ],
            || {
                let cfg = load_db_pool_config().unwrap();
                assert_eq!(cfg.min_connections, 1);
                assert_eq!(cfg.max_connections, 10);
                assert_eq!(cfg.idle_timeout_secs, None);
                assert_eq!(cfg.max_lifetime_secs, None);
            },
        );
    }

    #[test]
    fn db_pool_reads_explicit_values() {
        with_env_vars(
            &[
                ("DB_POOL_MIN_CONNECTIONS", Some("4")),
                ("DB_POOL_MAX_CONNECTIONS", Some("32")),
                ("DB_POOL_IDLE_TIMEOUT_SECS", Some("120")),
                ("DB_POOL_MAX_LIFETIME_SECS", Some("3600")),
            ],
            || {
                let cfg = load_db_pool_config().unwrap();
                assert_eq!(cfg.min_connections, 4);
                assert_eq!(cfg.max_connections, 32);
                assert_eq!(cfg.idle_timeout_secs, Some(120));
                assert_eq!(cfg.max_lifetime_secs, Some(3600));
            },
        );
    }

    #[test]
    fn db_pool_rejects_zero_min() {
        with_env_vars(&[("DB_POOL_MIN_CONNECTIONS", Some("0"))], || {
            let err = load_db_pool_config().unwrap_err();
            assert!(err.to_string().contains("DB_POOL_MIN_CONNECTIONS"));
        });
    }

    #[test]
    fn db_pool_rejects_zero_max() {
        with_env_vars(&[("DB_POOL_MAX_CONNECTIONS", Some("0"))], || {
            let err = load_db_pool_config().unwrap_err();
            assert!(err.to_string().contains("DB_POOL_MAX_CONNECTIONS"));
        });
    }

    #[test]
    fn db_pool_rejects_min_greater_than_max() {
        with_env_vars(
            &[
                ("DB_POOL_MIN_CONNECTIONS", Some("20")),
                ("DB_POOL_MAX_CONNECTIONS", Some("10")),
            ],
            || {
                let err = load_db_pool_config().unwrap_err();
                assert!(
                    err.to_string()
                        .contains("DB_POOL_MIN_CONNECTIONS must be less than or equal to")
                );
            },
        );
    }

    #[test]
    fn db_pool_rejects_zero_idle_timeout() {
        with_env_vars(&[("DB_POOL_IDLE_TIMEOUT_SECS", Some("0"))], || {
            let err = load_db_pool_config().unwrap_err();
            assert!(err.to_string().contains("DB_POOL_IDLE_TIMEOUT_SECS"));
        });
    }

    #[test]
    fn db_pool_rejects_zero_max_lifetime() {
        with_env_vars(&[("DB_POOL_MAX_LIFETIME_SECS", Some("0"))], || {
            let err = load_db_pool_config().unwrap_err();
            assert!(err.to_string().contains("DB_POOL_MAX_LIFETIME_SECS"));
        });
    }

    #[test]
    fn db_pool_rejects_non_numeric() {
        with_env_vars(&[("DB_POOL_MAX_CONNECTIONS", Some("many"))], || {
            let err = load_db_pool_config().unwrap_err();
            assert!(err.to_string().contains("DB_POOL_MAX_CONNECTIONS"));
        });
    }

    // -----------------------------------------------------------------------
    // AuthConfig Debug implementation
    // -----------------------------------------------------------------------

    #[test]
    fn auth_config_debug_static() {
        with_env_vars(
            &[
                ("JWT_MODE", Some("static")),
                ("JWT_ALGORITHM", Some("HS256")),
                (
                    "JWT_SECRET",
                    Some("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"),
                ),
                ("JWT_PUBLIC_KEY_PEM", None),
                ("JWT_PUBLIC_KEY_PATH", None),
                ("JWT_ISSUER", None),
                ("JWT_AUDIENCE", None),
            ],
            || {
                let auth = load_auth_config().unwrap();
                let debug_str = format!("{auth:?}");
                assert!(debug_str.contains("Static"));
            },
        );
    }

    #[test]
    fn auth_config_debug_jwks() {
        with_env_vars(
            &[
                ("JWT_MODE", Some("jwks")),
                (
                    "JWT_JWKS_URI",
                    Some("https://example.com/.well-known/jwks.json"),
                ),
                ("JWT_ISSUER", None),
                ("JWT_AUDIENCE", Some("nissefhir")),
            ],
            || {
                let auth = load_auth_config().unwrap();
                let debug_str = format!("{auth:?}");
                assert!(debug_str.contains("Jwks"));
            },
        );
    }

    #[test]
    fn load_static_with_issuer_and_audience() {
        with_env_vars(
            &[
                ("JWT_MODE", Some("static")),
                ("JWT_ALGORITHM", Some("HS256")),
                (
                    "JWT_SECRET",
                    Some("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"),
                ),
                ("JWT_ISSUER", Some("https://issuer.example.com")),
                ("JWT_AUDIENCE", Some("my-audience")),
                ("JWT_PUBLIC_KEY_PEM", None),
                ("JWT_PUBLIC_KEY_PATH", None),
            ],
            || {
                let auth = load_auth_config().unwrap();
                assert!(matches!(auth, AuthConfig::Static(_)));
            },
        );
    }
}
