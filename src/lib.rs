pub mod audit;
pub mod auth;
pub mod auth_failures;
pub mod bundle;
pub mod capability;
pub mod config;
pub mod error;
pub mod everything;
pub mod export;
pub mod fhir;
pub mod include;
pub mod jwks;
pub mod media_type;
pub mod metrics;
pub mod search;
pub mod search_params;
pub mod sort;
pub mod store;
pub mod validation;

pub const DEFAULT_SEARCH_PAGE_COUNT: u32 = 128;
pub const DEFAULT_MAX_SEARCH_PAGE_COUNT: u32 = 2048;
pub const MAX_SEARCH_PARAMETER_OCCURRENCES: usize = 128;
pub const MAX_SEARCH_OR_VALUES_PER_OCCURRENCE: usize = 128;
pub const MAX_SEARCH_TOTAL_VALUES: usize = 512;
pub const MAX_SEARCH_QUERY_BYTES: usize = 64 * 1024;

use auth::AuthConfig;
use axum::{
    Router,
    extract::MatchedPath,
    http::{Method, Request, Response, header},
    middleware::{self, Next},
    response::IntoResponse,
};
use std::sync::Arc;
use store::PgStore;
use tower_helmet::HelmetLayer;
use tower_http::{
    compression::CompressionLayer,
    cors::CorsLayer,
    limit::RequestBodyLimitLayer,
    trace::{MakeSpan, OnResponse, TraceLayer},
};
use tracing::Span;
use utoipa::openapi::{
    Components,
    security::{Http, HttpAuthScheme, SecurityScheme},
};
use utoipa::{Modify, OpenApi};
use utoipa_swagger_ui::{Config as SwaggerUiConfig, SwaggerUi};
use uuid::Uuid;
use validation::FhirSchemaValidator;

/// Maximum request body size: 10 MB.
const MAX_BODY_SIZE: usize = 10 * 1024 * 1024;

#[derive(Clone, Copy, Debug)]
pub struct SearchConfig {
    pub default_count: u32,
    pub max_count: u32,
}

#[derive(Clone)]
pub struct AppState {
    pub store: PgStore,
    pub auth: AuthConfig,
    pub fhir_base_url: String,
    pub search: SearchConfig,
    /// HMAC key used for short-lived, authorization-bound operation cursors.
    pub cursor_secret: Arc<[u8]>,
    pub validator: Arc<FhirSchemaValidator>,
    pub cors_allowed_origins: Vec<header::HeaderValue>,
    pub serve_docs: bool,
    /// Reverse proxies trusted to append the client address to
    /// `X-Forwarded-For` (`TRUSTED_PROXY_HOPS`); 0 trusts none.
    pub trusted_proxy_hops: usize,
}

/// Marks a response whose `application/json` content type must not be
/// relabelled `application/fhir+json` (the Bulk Data manifest is not a FHIR
/// resource).
#[derive(Clone, Copy, Debug)]
pub struct KeepContentType;

/// Server-generated request identifier shared by tracing and persisted audit
/// records. It is deliberately never accepted from caller-controlled headers.
#[derive(Clone, Copy, Debug)]
pub struct CorrelationId(pub Uuid);

/// Marks a response whose successful audit event was inserted by the same
/// transaction as the resource mutation.
#[derive(Clone, Copy, Debug)]
pub struct AtomicAuditRecorded;

#[derive(OpenApi)]
#[openapi(
    info(
        title = "FHIR R6 Server",
        description = "Lightweight Rust FHIR 6.0 server",
        version = "0.1.0",
    ),
    modifiers(&SecurityAddon),
    paths(
        fhir::healthz,
        fhir::readyz,
        fhir::get_metadata,
        fhir::process_bundle,
        fhir::search_resources,
        fhir::create_resource,
        fhir::read_resource,
        fhir::read_resource_history,
        fhir::vread_resource,
        fhir::update_resource,
        fhir::patch_resource,
        fhir::delete_resource,
    )
)]
struct ApiDoc;

struct SecurityAddon;

impl Modify for SecurityAddon {
    fn modify(&self, openapi: &mut utoipa::openapi::OpenApi) {
        openapi
            .components
            .get_or_insert_with(Components::new)
            .add_security_scheme(
                "bearer_auth",
                SecurityScheme::Http(Http::new(HttpAuthScheme::Bearer)),
            );
    }
}

pub fn build_router(state: AppState) -> Router {
    let cors = build_cors_layer(&state.cors_allowed_origins);
    // Privacy-safe trace schema: never record request URIs (which may carry
    // PHI in the query string), headers, or bodies. Only method, matched route
    // template, correlation ID, status, and latency are logged.
    let trace = TraceLayer::new_for_http()
        .make_span_with(PrivacyMakeSpan)
        .on_request(())
        .on_body_chunk(())
        .on_eos(())
        .on_response(PrivacyOnResponse);

    let mut router = fhir::routes();
    if state.serve_docs {
        router = router.merge(
            SwaggerUi::new("/docs")
                .url("/docs/openapi.json", ApiDoc::openapi())
                .config(
                    SwaggerUiConfig::new(["/docs/openapi.json"])
                        .try_it_out_enabled(true)
                        .persist_authorization(true),
                ),
        );
    }

    router
        .layer(middleware::from_fn(fhir_content_type))
        .layer(CompressionLayer::new())
        .layer(RequestBodyLimitLayer::new(MAX_BODY_SIZE))
        .layer(HelmetLayer::with_defaults())
        .layer(trace)
        // Privacy-safe metrics middleware, placed next to the trace layer so
        // logging and metrics share one route-normalization policy. It emits
        // to the metrics-rs global recorder; when the recorder is not
        // installed (metrics disabled) these are harmless no-ops.
        .layer(middleware::from_fn(metrics::http_metrics_middleware))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            audit_middleware,
        ))
        .layer(middleware::from_fn(correlation_id_middleware))
        .layer(cors)
        .with_state(state)
}

async fn correlation_id_middleware(
    mut request: axum::extract::Request,
    next: Next,
) -> axum::response::Response {
    request
        .extensions_mut()
        .insert(CorrelationId(Uuid::new_v4()));
    next.run(request).await
}

/// Append one privacy-minimised record for every authenticated FHIR API
/// interaction. Authentication failures have no trustworthy subject/tenant,
/// so they are reported through `auth_failures` (metric and rate-limited log)
/// instead. Audit failures on error responses are best effort; a successful
/// response is withheld if its audit write fails.
async fn audit_middleware(
    axum::extract::State(state): axum::extract::State<AppState>,
    mut request: axum::extract::Request,
    next: Next,
) -> axum::response::Response {
    let authentication = crate::auth::authenticate(request.headers(), &state.auth);
    // Resolve what an authentication failure report needs before the request
    // is consumed; only rejected requests are reported (see below).
    let auth_failure = authentication.as_ref().err().map(|failure| {
        (
            *failure,
            request
                .extensions()
                .get::<axum::extract::MatchedPath>()
                .map_or("<unmatched>", |route| route.as_str())
                .to_owned(),
            crate::auth_failures::client_ip(&request, state.trusted_proxy_hops),
        )
    });
    let access = authentication.ok();
    let correlation = request
        .extensions()
        .get::<CorrelationId>()
        .copied()
        .unwrap_or(CorrelationId(Uuid::new_v4()));
    if let Some(access) = &access {
        request
            .extensions_mut()
            .insert(crate::audit::MutationAuditContext {
                tenant_id: access.tenant_id.clone(),
                subject_id: access.subject_id.clone(),
                correlation_id: correlation.0,
            });
    }
    let method = request.method().as_str().to_owned();
    let path = request.uri().path().to_owned();
    let (interaction, action, resource_type, resource_id, row_kind) =
        audit_request_shape(&method, &path);
    let response = next.run(request).await;
    // Public endpoints such as `/fhir/metadata` succeed without a token; a
    // failure is only reported when the request was actually rejected.
    if response.status() == axum::http::StatusCode::UNAUTHORIZED
        && let Some((failure, route, client_ip)) = auth_failure
    {
        crate::auth_failures::record(failure, &route, correlation.0, client_ip);
    }
    if let Some(access) = access.filter(|_| path.starts_with("/fhir")) {
        let status = response.status().as_u16();
        let outcome = if status < 400 {
            "success"
        } else if status < 500 {
            "minor-failure"
        } else {
            "serious-failure"
        };
        let reason = normalized_reason(status);
        let metadata = response
            .extensions()
            .get::<crate::audit::AuditResponseMetadata>()
            .copied();
        let event = crate::audit::NewAuditEvent {
            id: Uuid::new_v4(),
            tenant_id: access.tenant_id,
            subject_id: access.subject_id,
            correlation_id: correlation.0,
            interaction,
            action,
            resource_type,
            resource_id,
            http_status: status,
            outcome,
            row_kind,
            result_count: (status < 400)
                .then_some(metadata.map(|facts| facts.result_count))
                .flatten(),
            resource_version: None,
            conditional_create_disposition: None,
            reason_code: reason,
            parent_audit_id: None,
            entry_index: None,
        };
        let already_recorded_atomically =
            response.extensions().get::<AtomicAuditRecorded>().is_some();
        if !already_recorded_atomically && state.store.append_audit(event).await.is_err() {
            ::metrics::counter!("nissefhir_audit_persistence_failures_total").increment(1);
            tracing::error!(correlation_id = %correlation.0, status, reason_code = reason.unwrap_or("unknown"), "audit persistence failed");
            if status < 400 {
                return crate::error::AppError::ServiceUnavailable.into_response();
            }
        }
    }
    response
}

fn audit_request_shape(
    method: &str,
    path: &str,
) -> (
    &'static str,
    char,
    Option<String>,
    Option<String>,
    &'static str,
) {
    if path == "/fhir" {
        return (
            "bundle",
            'E',
            Some("Bundle".to_owned()),
            None,
            "bundle-parent",
        );
    }
    let parts: Vec<_> = path.trim_start_matches("/fhir/").split('/').collect();
    let resource_type = parts
        .first()
        .filter(|s| !s.is_empty())
        .map(|s| (*s).to_owned());
    let resource_id = if parts.len() >= 2 && parts[1] != "_history" {
        Some(parts[1].to_owned())
    } else {
        None
    };
    // Export URLs carry a signed token: never record it as a resource id.
    match parts.first() {
        Some(&"$export-status") => {
            let interaction = if method == "DELETE" {
                "export-cancel"
            } else {
                "export-status"
            };
            return (interaction, 'E', None, None, "standalone");
        }
        Some(&"$export-file") => {
            let file_type = parts.get(2).map(|value| (*value).to_owned());
            return ("export-file", 'R', file_type, None, "standalone");
        }
        _ => {}
    }
    if parts.last() == Some(&"$export") {
        let context_id = (parts.len() >= 3).then(|| parts[1].to_owned());
        let export_type = (parts.len() >= 2).then(|| parts[0].to_owned());
        return ("export", 'E', export_type, context_id, "standalone");
    }
    if parts.last() == Some(&"$everything") {
        let interaction = if parts.first() == Some(&"Group") {
            "group-everything"
        } else {
            "patient-everything"
        };
        let context_id = (parts.len() >= 3).then(|| parts[1].to_owned());
        return (interaction, 'E', resource_type, context_id, "standalone");
    }
    let (interaction, action) = match method {
        "POST" => ("create", 'C'),
        "PUT" | "PATCH" => ("update", 'U'),
        "DELETE" => ("delete", 'D'),
        "GET" if parts.last() == Some(&"_history") => ("history", 'R'),
        "GET" if parts.len() == 4 && parts[2] == "_history" => ("vread", 'R'),
        "GET" if resource_id.is_some() => ("read", 'R'),
        "GET" => ("search", 'E'),
        _ => ("operation", 'E'),
    };
    (
        interaction,
        action,
        resource_type,
        resource_id,
        "standalone",
    )
}

#[cfg(test)]
mod operation_audit_tests {
    use super::audit_request_shape;

    #[test]
    fn export_routes_never_record_the_signed_token() {
        let status = audit_request_shape("GET", "/fhir/$export-status/secret.token");
        assert_eq!(
            (status.0, status.2, status.3),
            ("export-status", None, None)
        );
        let cancel = audit_request_shape("DELETE", "/fhir/$export-status/secret.token");
        assert_eq!(cancel.0, "export-cancel");
        let file = audit_request_shape("GET", "/fhir/$export-file/secret.token/Patient");
        assert_eq!(
            (file.0, file.2.as_deref(), file.3),
            ("export-file", Some("Patient"), None)
        );
        let group = audit_request_shape("GET", "/fhir/Group/g1/$export");
        assert_eq!(
            (group.0, group.2.as_deref(), group.3.as_deref()),
            ("export", Some("Group"), Some("g1"))
        );
        let system = audit_request_shape("GET", "/fhir/$export");
        assert_eq!((system.0, system.2, system.3), ("export", None, None));
    }

    #[test]
    fn everything_routes_have_dedicated_audit_interactions() {
        let patient = audit_request_shape("GET", "/fhir/Patient/p1/$everything");
        assert_eq!(patient.0, "patient-everything");
        assert_eq!(patient.2.as_deref(), Some("Patient"));
        assert_eq!(patient.3.as_deref(), Some("p1"));

        let group = audit_request_shape("POST", "/fhir/Group/g1/$everything");
        assert_eq!(group.0, "group-everything");
        assert_eq!(group.3.as_deref(), Some("g1"));

        let patient_type = audit_request_shape("GET", "/fhir/Patient/$everything");
        assert_eq!(patient_type.0, "patient-everything");
        assert!(patient_type.3.is_none());
    }
}
fn normalized_reason(status: u16) -> Option<&'static str> {
    match status {
        400 => Some("bad-request"),
        403 => Some("forbidden"),
        404 => Some("not-found"),
        405 => Some("method-not-allowed"),
        409 => Some("conflict"),
        412 => Some("precondition-failed"),
        413 => Some("payload-too-large"),
        422 => Some("unprocessable-entity"),
        415 => Some("unsupported-media-type"),
        500..=599 => Some("server-error"),
        _ => None,
    }
}

/// Privacy-safe request span.
///
/// Records only the HTTP method, the matched route template, and a fresh
/// correlation ID. The raw request URI is deliberately *never* recorded,
/// because FHIR search query strings can contain names, identifiers, dates,
/// and other protected health information.
///
/// Redaction policy for resource IDs and tenant identifiers: both can appear
/// in request paths and query strings, so the policy is to never log the raw
/// URI. The matched route template uses `{id}`-style placeholders, so concrete
/// resource IDs and tenant IDs never reach the logs. If tenant-level
/// correlation is ever needed, add an explicitly *hashed* tenant field here.
#[derive(Clone, Debug)]
struct PrivacyMakeSpan;

impl<B> MakeSpan<B> for PrivacyMakeSpan {
    fn make_span(&mut self, request: &Request<B>) -> Span {
        let method = request.method().to_string();
        let route = request
            .extensions()
            .get::<MatchedPath>()
            .map(|p| p.as_str().to_owned())
            .unwrap_or_else(|| "<unmatched>".to_owned());
        let correlation_id = request
            .extensions()
            .get::<CorrelationId>()
            .map(|id| id.0.to_string())
            .unwrap_or_else(|| Uuid::new_v4().to_string());
        tracing::info_span!(
            "http_request",
            method = %method,
            route = %route,
            correlation_id = %correlation_id,
            status = tracing::field::Empty,
            latency_ms = tracing::field::Empty,
        )
    }
}

/// Privacy-safe completion event.
///
/// Records status and latency into the request span and emits an INFO event.
#[derive(Clone, Debug)]
struct PrivacyOnResponse;

impl<B> OnResponse<B> for PrivacyOnResponse {
    fn on_response(self, response: &Response<B>, latency: std::time::Duration, span: &Span) {
        let status = response.status().as_u16();
        let latency_ms = latency.as_millis() as u64;
        span.record("status", status);
        span.record("latency_ms", latency_ms);
        tracing::info!(
            parent: span,
            status,
            latency_ms,
            "request completed"
        );
    }
}

fn build_cors_layer(allowed_origins: &[header::HeaderValue]) -> CorsLayer {
    let cors = CorsLayer::new()
        .allow_methods([
            Method::GET,
            Method::POST,
            Method::PUT,
            Method::PATCH,
            Method::DELETE,
            Method::OPTIONS,
        ])
        .allow_headers([
            header::ACCEPT,
            header::AUTHORIZATION,
            header::CONTENT_TYPE,
            header::IF_MATCH,
            header::HeaderName::from_static("if-none-exist"),
        ])
        .expose_headers([
            header::ETAG,
            header::LOCATION,
            header::HeaderName::from_static("last-modified"),
        ]);

    if allowed_origins.is_empty() {
        cors
    } else {
        cors.allow_origin(allowed_origins.to_vec())
    }
}

/// Middleware that negotiates the `Accept` header and sets
/// `Content-Type: application/fhir+json` on JSON responses from FHIR
/// endpoints.
async fn fhir_content_type(
    request: axum::extract::Request,
    next: Next,
) -> axum::response::Response {
    let is_fhir_path =
        request.uri().path().starts_with("/fhir") || request.uri().path() == "/metadata";
    // Bulk export files are NDJSON, negotiated by the export itself.
    let is_export_file = request.uri().path().starts_with("/fhir/$export-file/");
    if is_fhir_path
        && !is_export_file
        && let Err(err) = crate::media_type::validate_accept(request.headers())
    {
        let mut response = err.into_response();
        set_fhir_content_type(&mut response);
        return response;
    }
    let mut response = next.run(request).await;
    if is_fhir_path && response.extensions().get::<KeepContentType>().is_none() {
        set_fhir_content_type(&mut response);
    }
    response
}

/// Set `Content-Type: application/fhir+json` on JSON responses containing a
/// FHIR resource.
fn set_fhir_content_type(response: &mut axum::response::Response) {
    if let Some(ct) = response.headers().get(header::CONTENT_TYPE)
        && ct.as_bytes().starts_with(b"application/json")
    {
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            header::HeaderValue::from_static("application/fhir+json; charset=utf-8"),
        );
    }
}
