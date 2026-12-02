//! Regression tests for FHIR behaviours found broken in review: searches
//! that must also run against non-matching rows, reference and token search
//! forms, server-owned `meta`, `vread`, `410 Gone`, `_lastUpdated`,
//! `_format`, and concurrent PATCH.

mod common;

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
};
use common::*;
use serde_json::{Value, json};
use tower::ServiceExt;

fn get(uri: &str, token: &str) -> Request<Body> {
    Request::builder()
        .method("GET")
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap()
}

async fn create(app: &Router, token: &str, resource: Value) -> Value {
    let resource_type = resource["resourceType"].as_str().unwrap().to_owned();
    let (status, body) = send_request(
        app.clone(),
        post_resource_with_token(&resource_type, &resource, token),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "body: {body}");
    body
}

async fn total(app: &Router, token: &str, uri: &str) -> i64 {
    let (status, body) = send_request(app.clone(), get(uri, token)).await;
    assert_eq!(status, StatusCode::OK, "{uri}: {body}");
    body["total"].as_i64().unwrap()
}

#[tokio::test]
async fn string_searches_on_scalar_elements_tolerate_non_matching_rows() {
    let app = build_test_app_auth_required(setup_test_db().await);
    let token = tenant_token("conformance-strings");
    create(
        &app,
        &token,
        json!({"resourceType": "Patient", "name": [{"family": "Nisse", "given": ["Tomte"]}],
               "address": [{"city": "Oslo", "country": "NO", "postalCode": "0150"}]}),
    )
    .await;
    create(
        &app,
        &token,
        json!({"resourceType": "Patient", "name": [{"family": "Other"}],
               "address": [{"city": "Bergen", "country": "NO"}]}),
    )
    .await;

    for (query, expected) in [
        ("family=nis", 1),
        ("family=zzz", 0),
        ("family:contains=the", 1),
        ("given=tom", 1),
        ("address-city=oslo", 1),
        ("address-city=Trondheim", 0),
        ("address-country=SE", 0),
        ("address-postalcode=9", 0),
    ] {
        assert_eq!(
            total(&app, &token, &format!("/fhir/Patient?{query}")).await,
            expected,
            "{query}"
        );
    }
}

#[tokio::test]
async fn reference_searches_accept_bare_ids_and_typed_references() {
    let app = build_test_app_auth_required(setup_test_db().await);
    let token = tenant_token("conformance-references");
    let patient = create(&app, &token, json!({"resourceType": "Patient"})).await;
    let other = create(&app, &token, json!({"resourceType": "Patient"})).await;
    let id = patient["id"].as_str().unwrap();
    create(
        &app,
        &token,
        json!({"resourceType": "Observation", "status": "final", "code": {"text": "x"},
               "subject": {"reference": format!("Patient/{id}")}}),
    )
    .await;
    // An absolute reference to this server is the same local reference.
    create(
        &app,
        &token,
        json!({"resourceType": "Observation", "status": "final", "code": {"text": "y"},
               "subject": {"reference": format!("http://localhost:8080/fhir/Patient/{id}")}}),
    )
    .await;

    for (query, expected) in [
        (format!("subject={id}"), 2),
        (format!("subject=Patient/{id}"), 2),
        (format!("subject=Group/{id}"), 0),
        (format!("patient={id}"), 2),
        (format!("patient=Patient/{id}"), 2),
        (format!("subject={}", other["id"].as_str().unwrap()), 0),
        (
            format!("subject=http://localhost:8080/fhir/Patient/{id}"),
            1,
        ),
    ] {
        assert_eq!(
            total(&app, &token, &format!("/fhir/Observation?{query}")).await,
            expected,
            "{query}"
        );
    }
}

#[tokio::test]
async fn token_searches_accept_a_system_without_a_code() {
    let app = build_test_app_auth_required(setup_test_db().await);
    let token = tenant_token("conformance-tokens");
    create(
        &app,
        &token,
        json!({"resourceType": "Observation", "status": "final",
               "code": {"coding": [{"system": "http://loinc.org", "code": "8867-4"}]}}),
    )
    .await;
    create(
        &app,
        &token,
        json!({"resourceType": "Patient",
               "identifier": [{"system": "urn:example:mrn", "value": "42"}]}),
    )
    .await;

    for (uri, expected) in [
        ("/fhir/Observation?code=http://loinc.org|", 1),
        ("/fhir/Observation?code=http://snomed.info/sct|", 0),
        ("/fhir/Observation?code=http://loinc.org|8867-4", 1),
        ("/fhir/Observation?code=8867-4", 1),
        ("/fhir/Patient?identifier=urn:example:mrn|", 1),
        ("/fhir/Patient?identifier=urn:example:other|", 0),
    ] {
        assert_eq!(total(&app, &token, uri).await, expected, "{uri}");
    }
    let (status, _) = send_request(app, get("/fhir/Observation?code=|", &token)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn meta_is_server_owned_and_vread_serves_every_version() {
    let app = build_test_app_auth_required(setup_test_db().await);
    let token = tenant_token("conformance-meta");
    let created = create(
        &app,
        &token,
        json!({"resourceType": "Patient", "active": true,
               "meta": {"versionId": "999", "lastUpdated": "1999-01-01T00:00:00Z",
                        "tag": [{"code": "kept"}]}}),
    )
    .await;
    let id = created["id"].as_str().unwrap().to_owned();
    assert_eq!(created["meta"]["versionId"], "1");
    assert_ne!(created["meta"]["lastUpdated"], "1999-01-01T00:00:00Z");
    assert_eq!(created["meta"]["tag"][0]["code"], "kept");

    let (status, updated) = send_request(
        app.clone(),
        put_resource_with_token(
            "Patient",
            &id,
            &json!({"resourceType": "Patient", "id": id, "active": false}),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(updated["meta"]["versionId"], "2");

    // Read carries the same meta, and Last-Modified is an HTTP-date.
    let response = app
        .clone()
        .oneshot(get(&format!("/fhir/Patient/{id}"), &token))
        .await
        .unwrap();
    let last_modified = response.headers()["last-modified"]
        .to_str()
        .unwrap()
        .to_owned();
    assert!(last_modified.ends_with(" GMT"), "{last_modified}");
    let read: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap()).unwrap();
    assert_eq!(read["meta"], updated["meta"]);

    let (status, v1) = send_request(
        app.clone(),
        get(&format!("/fhir/Patient/{id}/_history/1"), &token),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v1["active"], true);
    assert_eq!(v1["meta"]["versionId"], "1");

    for missing in ["3", "0", "abc"] {
        let (status, _) = send_request(
            app.clone(),
            get(&format!("/fhir/Patient/{id}/_history/{missing}"), &token),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "version {missing}");
    }

    let (status, _) = send_request(
        app.clone(),
        delete_resource_with_token("Patient", &id, &token),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = send_request(app.clone(), get(&format!("/fhir/Patient/{id}"), &token)).await;
    assert_eq!(status, StatusCode::GONE);
    let (status, _) = send_request(
        app.clone(),
        get(&format!("/fhir/Patient/{id}/_history/3"), &token),
    )
    .await;
    assert_eq!(status, StatusCode::GONE);
    let (status, v2) =
        send_request(app, get(&format!("/fhir/Patient/{id}/_history/2"), &token)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(v2["active"], false);
}

#[tokio::test]
async fn last_updated_and_format_parameters_are_supported() {
    let app = build_test_app_auth_required(setup_test_db().await);
    let token = tenant_token("conformance-last-updated");
    create(&app, &token, json!({"resourceType": "Patient"})).await;

    assert_eq!(
        total(&app, &token, "/fhir/Patient?_lastUpdated=gt2000-01-01").await,
        1
    );
    assert_eq!(
        total(&app, &token, "/fhir/Patient?_lastUpdated=lt2000-01-01").await,
        0
    );
    assert_eq!(
        total(&app, &token, "/fhir/Patient?_format=json&_pretty=true").await,
        1
    );
    assert_eq!(
        total(
            &app,
            &token,
            "/fhir/Patient?_format=application%2Ffhir%2Bjson"
        )
        .await,
        1
    );
    let (status, _) = send_request(app, get("/fhir/Patient?_format=xml", &token)).await;
    assert_eq!(status, StatusCode::NOT_ACCEPTABLE);
}

#[tokio::test]
async fn concurrent_patches_never_lose_an_update() {
    let app = build_test_app_auth_required(setup_test_db().await);
    let token = tenant_token("conformance-concurrent-patch");
    let created = create(
        &app,
        &token,
        json!({"resourceType": "Patient", "name": [{"family": "Start"}]}),
    )
    .await;
    let id = created["id"].as_str().unwrap().to_owned();

    const WRITERS: usize = 6;
    let patches = (0..WRITERS).map(|index| {
        let app = app.clone();
        let request = Request::builder()
            .method("PATCH")
            .uri(format!("/fhir/Patient/{id}"))
            .header("content-type", "application/json-patch+json")
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::from(
                json!([{"op": "add", "path": "/name/-", "value": {"family": format!("N{index}")}}])
                    .to_string(),
            ))
            .unwrap();
        tokio::spawn(async move { app.oneshot(request).await.unwrap().status() })
    });
    let mut succeeded = 0;
    for patch in patches {
        match patch.await.unwrap() {
            StatusCode::OK => succeeded += 1,
            // A patch may give up after repeated lost races, but must then
            // say so rather than report success.
            StatusCode::CONFLICT => {}
            other => panic!("unexpected PATCH status {other}"),
        }
    }

    let (_, patient) = send_request(app, get(&format!("/fhir/Patient/{id}"), &token)).await;
    assert_eq!(
        patient["name"].as_array().unwrap().len(),
        1 + succeeded,
        "every acknowledged patch must be in the stored resource"
    );
    assert_eq!(
        patient["meta"]["versionId"],
        (1 + succeeded).to_string(),
        "one version per acknowledged patch"
    );
}
