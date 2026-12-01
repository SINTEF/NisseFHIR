mod common;

use std::collections::BTreeSet;

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header},
};
use common::{build_test_app, clean_tenant, restricted_token, setup_test_db, tenant_token};
use fhir_server::{search_params::sql::GeoSearchMode, store::PgStore};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

const BASE: &str = "http://localhost:8080";

struct Reply {
    status: StatusCode,
    content_type: String,
    location: Option<String>,
    body: String,
}

async fn call(app: &Router, method: &str, path: &str, token: &str) -> Reply {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(path)
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let header_text = |name| {
        response
            .headers()
            .get(name)
            .map(|value: &header::HeaderValue| value.to_str().unwrap().to_owned())
    };
    let content_type = header_text(header::CONTENT_TYPE).unwrap_or_default();
    let location = header_text(header::CONTENT_LOCATION);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    Reply {
        status,
        content_type,
        location,
        body: String::from_utf8(body.to_vec()).unwrap(),
    }
}

fn local(url: &str) -> String {
    url.strip_prefix(BASE).unwrap().to_owned()
}

/// Kick off an export and return its manifest.
async fn export(app: &Router, path: &str, token: &str) -> Value {
    let kickoff = call(app, "GET", path, token).await;
    assert_eq!(kickoff.status, StatusCode::ACCEPTED, "{}", kickoff.body);
    let status = call(app, "GET", &local(&kickoff.location.unwrap()), token).await;
    assert_eq!(status.status, StatusCode::OK, "{}", status.body);
    assert!(
        status.content_type.starts_with("application/json"),
        "the manifest is not a FHIR resource: {}",
        status.content_type
    );
    serde_json::from_str(&status.body).unwrap()
}

fn output_types(manifest: &Value) -> BTreeSet<String> {
    manifest["output"]
        .as_array()
        .unwrap()
        .iter()
        .map(|output| output["type"].as_str().unwrap().to_owned())
        .collect()
}

/// Download the NDJSON file of `resource_type` as parsed lines.
async fn file(app: &Router, manifest: &Value, resource_type: &str, token: &str) -> Vec<Value> {
    let url = manifest["output"]
        .as_array()
        .unwrap()
        .iter()
        .find(|output| output["type"] == resource_type)
        .unwrap_or_else(|| panic!("no {resource_type} output in {manifest}"))["url"]
        .as_str()
        .unwrap()
        .to_owned();
    let reply = call(app, "GET", &local(&url), token).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_eq!(reply.content_type, "application/fhir+ndjson");
    reply
        .body
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn ids(resources: &[Value]) -> BTreeSet<String> {
    resources
        .iter()
        .map(|resource| resource["id"].as_str().unwrap().to_owned())
        .collect()
}

fn set(values: &[&str]) -> BTreeSet<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

async fn setup(tenant: &str) -> (Router, PgStore, String) {
    let pool = setup_test_db().await;
    clean_tenant(&pool, tenant).await;
    let store = PgStore::new(pool.clone(), GeoSearchMode::EarthDistance)
        .with_fhir_base_url("http://localhost:8080/fhir")
        .unwrap();
    for resource in [
        json!({"resourceType":"Patient","id":"p1","active":true}),
        json!({"resourceType":"Patient","id":"p2"}),
        json!({"resourceType":"Organization","id":"org1"}),
        json!({"resourceType":"Group","id":"g1","type":"person","membership":"enumerated",
               "member":[{"entity":{"reference":"Patient/p1"}}]}),
        json!({"resourceType":"Observation","id":"o1","status":"final","code":{"text":"a"},
               "subject":{"reference":"Patient/p1"}}),
        json!({"resourceType":"Observation","id":"o2","status":"final","code":{"text":"b"},
               "subject":{"reference":"Patient/p2"}}),
    ] {
        let resource_type = resource["resourceType"].as_str().unwrap().to_owned();
        let id = resource["id"].as_str().unwrap().to_owned();
        store
            .upsert(tenant, &resource_type, &id, resource)
            .await
            .unwrap();
    }
    (build_test_app(pool), store, tenant_token(tenant))
}

#[tokio::test]
async fn system_export_is_a_snapshot_at_transaction_time() {
    let tenant = "export-system";
    let (app, store, token) = setup(tenant).await;
    let manifest = export(&app, "/fhir/$export", &token).await;
    assert_eq!(manifest["requiresAccessToken"], true);
    assert_eq!(manifest["request"], format!("{BASE}/fhir/$export"));
    assert_eq!(
        output_types(&manifest),
        set(&["Group", "Observation", "Organization", "Patient"])
    );

    // Changes after transactionTime are not visible in this export.
    store
        .upsert(
            tenant,
            "Patient",
            "p1",
            json!({"resourceType":"Patient","id":"p1","active":false}),
        )
        .await
        .unwrap();
    store
        .upsert(
            tenant,
            "Patient",
            "p3",
            json!({"resourceType":"Patient","id":"p3"}),
        )
        .await
        .unwrap();
    store.delete(tenant, "Organization", "org1").await.unwrap();

    let patients = file(&app, &manifest, "Patient", &token).await;
    assert_eq!(ids(&patients), set(&["p1", "p2"]));
    let p1 = patients
        .iter()
        .find(|patient| patient["id"] == "p1")
        .unwrap();
    assert_eq!(p1["active"], true, "the version current at transactionTime");
    assert_eq!(
        ids(&file(&app, &manifest, "Organization", &token).await),
        set(&["org1"])
    );

    // A later export with _since only has what changed, without the delete.
    let since = manifest["transactionTime"].as_str().unwrap();
    let later = export(
        &app,
        &format!(
            "/fhir/$export?_type=Patient,Organization&_since={}",
            urlencode(since)
        ),
        &token,
    )
    .await;
    assert_eq!(output_types(&later), set(&["Patient"]));
    assert_eq!(
        ids(&file(&app, &later, "Patient", &token).await),
        set(&["p1", "p3"])
    );
}

fn urlencode(value: &str) -> String {
    url::form_urlencoded::byte_serialize(value.as_bytes()).collect()
}

#[tokio::test]
async fn patient_and_group_exports_cover_compartments_only() {
    let (app, _, token) = setup("export-compartment").await;

    let manifest = export(&app, "/fhir/Patient/$export", &token).await;
    assert_eq!(output_types(&manifest), set(&["Observation", "Patient"]));
    assert_eq!(
        ids(&file(&app, &manifest, "Observation", &token).await),
        set(&["o1", "o2"])
    );

    let manifest = export(&app, "/fhir/Group/g1/$export", &token).await;
    assert_eq!(
        ids(&file(&app, &manifest, "Patient", &token).await),
        set(&["p1"])
    );
    assert_eq!(
        ids(&file(&app, &manifest, "Observation", &token).await),
        set(&["o1"])
    );

    let reply = call(
        &app,
        "GET",
        "/fhir/Patient/$export?_type=Organization",
        &token,
    )
    .await;
    assert_eq!(
        reply.status,
        StatusCode::BAD_REQUEST,
        "not a compartment type"
    );
}

#[tokio::test]
async fn export_urls_are_bound_to_the_caller() {
    let tenant = "export-security";
    let (app, _, token) = setup(tenant).await;
    let kickoff = call(&app, "GET", "/fhir/$export?_type=Patient", &token).await;
    let status_path = local(&kickoff.location.unwrap());

    let other_tenant = tenant_token("export-security-other");
    let narrower = restricted_token(tenant, vec!["Patient".to_owned()]);
    for (path, caller) in [
        (status_path.as_str(), other_tenant.as_str()),
        (status_path.as_str(), narrower.as_str()),
        (&format!("{status_path}x"), token.as_str()),
        (&format!("{status_path}/../Observation"), token.as_str()),
    ] {
        let reply = call(&app, "GET", path, caller).await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND, "{path}");
    }
    let file_path = status_path.replace("$export-status", "$export-file") + "/Observation";
    let reply = call(&app, "GET", &file_path, &token).await;
    assert_eq!(
        reply.status,
        StatusCode::NOT_FOUND,
        "type not in this export"
    );

    let reply = call(&app, "DELETE", &status_path, &token).await;
    assert_eq!(reply.status, StatusCode::ACCEPTED);

    for (path, status) in [
        ("/fhir/$export?_type=AuditEvent", StatusCode::BAD_REQUEST),
        (
            "/fhir/$export?_typeFilter=Patient%3Factive%3Dtrue",
            StatusCode::BAD_REQUEST,
        ),
        (
            "/fhir/$export?_outputFormat=text/csv",
            StatusCode::BAD_REQUEST,
        ),
        ("/fhir/$export?_since=yesterday", StatusCode::BAD_REQUEST),
    ] {
        assert_eq!(
            call(&app, "GET", path, &token).await.status,
            status,
            "{path}"
        );
    }
    let reply = call(&app, "GET", "/fhir/$export?_type=Observation", &narrower).await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);

    // Without _type, a restricted token exports only its types.
    let manifest = export(&app, "/fhir/$export", &narrower).await;
    assert_eq!(output_types(&manifest), set(&["Patient"]));
}

#[tokio::test]
async fn files_stream_across_batches() {
    let tenant = "export-batches";
    let pool = setup_test_db().await;
    clean_tenant(&pool, tenant).await;
    let store = PgStore::new(pool.clone(), GeoSearchMode::EarthDistance);
    for index in 0..1203 {
        let id = format!("p{index:05}");
        store
            .upsert(
                tenant,
                "Patient",
                &id,
                json!({"resourceType":"Patient","id":id}),
            )
            .await
            .unwrap();
    }
    let app = build_test_app(pool);
    let token = tenant_token(tenant);
    let manifest = export(&app, "/fhir/$export?_type=Patient", &token).await;
    let patients = file(&app, &manifest, "Patient", &token).await;
    assert_eq!(patients.len(), 1203);
    assert_eq!(ids(&patients).len(), 1203, "no duplicates across batches");
}
