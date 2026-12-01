//! FHIR Bulk Data `$export` (system, Patient and Group level).
//!
//! The export is stateless. Kick-off validates the request and answers
//! `202 Accepted` with a status URL that carries an HMAC-signed, expiring
//! description of the export (tenant, token fingerprint, `transactionTime`,
//! types, `_since`, patient set). The status endpoint returns the manifest
//! immediately, and each output file is streamed on request from the version
//! history "as of" `transactionTime`, in keyset-ordered batches. Any replica
//! can serve any step; there are no jobs, workers or stored files.

use axum::{
    body::{Body, Bytes},
    extract::{Path, RawQuery, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::{
    AppState,
    auth::{AccessContext, extract_access_context},
    error::AppError,
    everything::{compartment, cursor},
    search_params::{RESOURCE_TYPES, is_valid_resource_type},
    store::ExportScope,
};

/// How long status and file URLs stay valid.
const EXPORT_LIFETIME_SECONDS: i64 = 24 * 60 * 60;
/// Resources read per database round trip while streaming a file.
const EXPORT_BATCH_SIZE: i64 = 500;
const NDJSON: &str = "application/fhir+ndjson";

/// The signed export description carried in status and file URLs.
#[derive(Debug, Deserialize, Serialize)]
struct ExportToken {
    version: u8,
    tenant_id: String,
    /// Binds the URLs to the requesting tenant, subject and type allow-list.
    auth_fingerprint: String,
    /// The kick-off request, echoed in the manifest.
    request: String,
    transaction_time: DateTime<Utc>,
    since: Option<DateTime<Utc>>,
    types: Vec<String>,
    /// `None` for a system-level export; otherwise compartment scope, with
    /// `Some(None)` meaning every Patient and `Some(Some(ids))` a Group.
    patients: Option<Option<Vec<String>>>,
    expires_at: i64,
}

impl ExportToken {
    fn scope(&self) -> ExportScope<'_> {
        match &self.patients {
            None => ExportScope::System,
            Some(None) => ExportScope::AllPatients,
            Some(Some(ids)) => ExportScope::Patients(ids),
        }
    }
}

pub async fn system_kickoff(
    State(state): State<AppState>,
    headers: HeaderMap,
    RawQuery(query): RawQuery,
) -> Result<Response, AppError> {
    let access = extract_access_context(&headers, &state.auth)?;
    if !access.can_read {
        return Err(AppError::Forbidden);
    }
    kickoff(&state, &access, "$export", query, None).await
}

pub async fn patient_kickoff(
    State(state): State<AppState>,
    headers: HeaderMap,
    RawQuery(query): RawQuery,
) -> Result<Response, AppError> {
    let access = extract_access_context(&headers, &state.auth)?;
    if !access.can_read || !access.can_access_resource_type("Patient") {
        return Err(AppError::Forbidden);
    }
    kickoff(&state, &access, "Patient/$export", query, Some(None)).await
}

pub async fn group_kickoff(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    RawQuery(query): RawQuery,
) -> Result<Response, AppError> {
    let access = extract_access_context(&headers, &state.auth)?;
    if !access.can_read
        || !access.can_access_resource_type("Group")
        || !access.can_access_resource_type("Patient")
    {
        return Err(AppError::Forbidden);
    }
    crate::fhir::validate_fhir_id(&id)?;
    let members = crate::everything::group_patient_ids(&state, &access, &id).await?;
    kickoff(
        &state,
        &access,
        &format!("Group/{id}/$export"),
        query,
        Some(Some(members)),
    )
    .await
}

async fn kickoff(
    state: &AppState,
    access: &AccessContext,
    operation_path: &str,
    query: Option<String>,
    patients: Option<Option<Vec<String>>>,
) -> Result<Response, AppError> {
    let query = query.unwrap_or_default();
    let compartment = patients.is_some();
    let mut since = None;
    let mut requested_types: Option<Vec<String>> = None;
    for (name, value) in url::form_urlencoded::parse(query.as_bytes()) {
        match name.as_ref() {
            "_outputFormat" => {
                if !matches!(value.as_ref(), NDJSON | "application/ndjson" | "ndjson") {
                    return Err(AppError::BadRequest(format!(
                        "unsupported _outputFormat '{value}'; only {NDJSON} is supported"
                    )));
                }
            }
            "_since" => {
                if since.is_some() {
                    return Err(AppError::BadRequest("duplicate _since".to_owned()));
                }
                since = Some(
                    DateTime::parse_from_rfc3339(&value)
                        .map_err(|_| {
                            AppError::BadRequest("_since must be a valid FHIR instant".to_owned())
                        })?
                        .with_timezone(&Utc),
                );
            }
            "_type" => {
                let types = requested_types.get_or_insert_with(Vec::new);
                for resource_type in value.split(',') {
                    if !is_exportable(resource_type, compartment) {
                        return Err(AppError::BadRequest(format!(
                            "resource type '{resource_type}' cannot be exported here"
                        )));
                    }
                    if !access.can_access_resource_type(resource_type) {
                        return Err(AppError::Forbidden);
                    }
                    if !types.iter().any(|existing| existing == resource_type) {
                        types.push(resource_type.to_owned());
                    }
                }
            }
            other => {
                return Err(AppError::BadRequest(format!(
                    "unsupported $export parameter '{other}'"
                )));
            }
        }
    }
    let types = requested_types.unwrap_or_else(|| {
        RESOURCE_TYPES
            .iter()
            .filter(|resource_type| {
                is_exportable(resource_type, compartment)
                    && access.can_access_resource_type(resource_type)
            })
            .map(|resource_type| (*resource_type).to_owned())
            .collect()
    });
    let base = state.fhir_base_url.trim_end_matches('/');
    let request = if query.is_empty() {
        format!("{base}/{operation_path}")
    } else {
        format!("{base}/{operation_path}?{query}")
    };
    let token = ExportToken {
        version: 1,
        tenant_id: access.tenant_id.clone(),
        auth_fingerprint: auth_fingerprint(access)?,
        request,
        transaction_time: state.store.database_now().await?,
        since,
        types,
        patients,
        expires_at: Utc::now().timestamp() + EXPORT_LIFETIME_SECONDS,
    };
    let status_url = format!(
        "{base}/$export-status/{}",
        cursor::sign(&token, &state.cursor_secret)?
    );
    let mut response = StatusCode::ACCEPTED.into_response();
    response.headers_mut().insert(
        header::CONTENT_LOCATION,
        HeaderValue::from_str(&status_url)
            .map_err(|error| AppError::Internal(format!("invalid status URL: {error}")))?,
    );
    Ok(response)
}

/// Compartment exports cover the Patient and its compartment types; a system
/// export covers every stored type. Server AuditEvents are not resources of
/// the store and are read through their own API.
fn is_exportable(resource_type: &str, compartment: bool) -> bool {
    is_valid_resource_type(resource_type)
        && resource_type != "AuditEvent"
        && (!compartment
            || resource_type == "Patient"
            || compartment::is_direct_patient_compartment_type(resource_type))
}

fn auth_fingerprint(access: &AccessContext) -> Result<String, AppError> {
    crate::everything::fingerprint(&json!({
        "tenant": access.tenant_id,
        "subject": access.subject_id,
        "types": access.resource_allow_list,
    }))
}

/// Decode a status/file token and check it belongs to this caller.
fn authorize_token(
    state: &AppState,
    headers: &HeaderMap,
    token: &str,
) -> Result<ExportToken, AppError> {
    let access = extract_access_context(headers, &state.auth)?;
    if !access.can_read {
        return Err(AppError::Forbidden);
    }
    let export: ExportToken =
        cursor::verify(token, &state.cursor_secret).ok_or(AppError::NotFound)?;
    if export.version != 1 || export.expires_at < Utc::now().timestamp() {
        return Err(AppError::NotFound);
    }
    // Another caller (or the same caller with a different allow-list) gets
    // the same answer as for an unknown export.
    if export.tenant_id != access.tenant_id || export.auth_fingerprint != auth_fingerprint(&access)?
    {
        return Err(AppError::NotFound);
    }
    Ok(export)
}

pub async fn status(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(token): Path<String>,
) -> Result<Response, AppError> {
    let export = authorize_token(&state, &headers, &token)?;
    let base = state.fhir_base_url.trim_end_matches('/');
    let mut output = Vec::new();
    for resource_type in &export.types {
        let first = state
            .store
            .export_batch(
                &export.tenant_id,
                resource_type,
                export.transaction_time,
                export.since,
                export.scope(),
                None,
                1,
            )
            .await?;
        if !first.is_empty() {
            output.push(json!({
                "type": resource_type,
                "url": format!("{base}/$export-file/{token}/{resource_type}"),
            }));
        }
    }
    let manifest = json!({
        "transactionTime": export.transaction_time.to_rfc3339(),
        "request": export.request,
        "requiresAccessToken": true,
        "output": output,
        "error": [],
    });
    let mut response = (StatusCode::OK, axum::Json(manifest)).into_response();
    response.extensions_mut().insert(crate::KeepContentType);
    Ok(response)
}

/// Exports are not stored, so there is nothing to cancel or delete; the URLs
/// simply expire. Answer as for a successful cancellation.
pub async fn cancel(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(token): Path<String>,
) -> Result<Response, AppError> {
    authorize_token(&state, &headers, &token)?;
    Ok(StatusCode::ACCEPTED.into_response())
}

pub async fn file(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((token, resource_type)): Path<(String, String)>,
) -> Result<Response, AppError> {
    let export = authorize_token(&state, &headers, &token)?;
    if !export.types.contains(&resource_type) {
        return Err(AppError::NotFound);
    }
    let store = state.store.clone();
    let stream = futures_util::stream::try_unfold(
        (Some(None::<String>), export, resource_type, store),
        |(after, export, resource_type, store)| async move {
            // `None` once the last batch has been sent.
            let Some(after) = after else {
                return Ok::<_, AppError>(None);
            };
            let batch = store
                .export_batch(
                    &export.tenant_id,
                    &resource_type,
                    export.transaction_time,
                    export.since,
                    export.scope(),
                    after.as_deref(),
                    EXPORT_BATCH_SIZE,
                )
                .await?;
            if batch.is_empty() {
                return Ok(None);
            }
            // A full batch may be followed by more: continue after its last id.
            let next = (batch.len() as i64 == EXPORT_BATCH_SIZE)
                .then(|| batch.last().map(|(id, _)| id.clone()));
            let mut bytes = Vec::new();
            for (_, resource) in &batch {
                serde_json::to_writer(&mut bytes, resource).map_err(|error| {
                    AppError::Internal(format!("failed to serialize resource: {error}"))
                })?;
                bytes.push(b'\n');
            }
            Ok(Some((
                Bytes::from(bytes),
                (next, export, resource_type, store),
            )))
        },
    );
    let mut response = Response::new(Body::from_stream(stream));
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(NDJSON));
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::is_exportable;

    #[test]
    fn exportable_types_depend_on_scope() {
        assert!(is_exportable("Organization", false));
        assert!(!is_exportable("Organization", true));
        assert!(is_exportable("Observation", true));
        assert!(is_exportable("Patient", true));
        assert!(!is_exportable("AuditEvent", false));
        assert!(!is_exportable("Nope", false));
    }
}
