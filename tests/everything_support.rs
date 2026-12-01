mod common;

use std::collections::BTreeSet;

use axum::{
    body::Body,
    http::{Request, StatusCode, header},
};
use common::{clean_tenant, send_request, setup_test_db, tenant_token};
use fhir_server::{search_params::sql::GeoSearchMode, store::PgStore};
use serde_json::{Value, json};

const TENANT: &str = "everything-support";

fn get(path: &str, token: &str) -> Request<Body> {
    Request::builder()
        .uri(path)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap()
}

fn entry_keys(bundle: &Value) -> BTreeSet<String> {
    bundle["entry"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| {
            format!(
                "{}/{}",
                entry["resource"]["resourceType"].as_str().unwrap(),
                entry["resource"]["id"].as_str().unwrap()
            )
        })
        .collect()
}

fn next_path(bundle: &Value) -> Option<String> {
    bundle["link"].as_array()?.iter().find_map(|link| {
        (link["relation"] == "next").then(|| {
            link["url"]
                .as_str()
                .unwrap()
                .trim_start_matches("http://localhost:8080")
                .to_owned()
        })
    })
}

fn keys(values: &[&str]) -> BTreeSet<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

async fn seed(store: &PgStore) {
    let resources = [
        json!({"resourceType":"Patient","id":"p1"}),
        json!({"resourceType":"Organization","id":"org1","name":"Clinic"}),
        json!({"resourceType":"Practitioner","id":"pr1"}),
        json!({
            "resourceType":"PractitionerRole","id":"role1",
            "practitioner":{"reference":"Practitioner/pr1"},
            "organization":{"reference":"Organization/org1"}
        }),
        json!({
            "resourceType":"Observation","id":"o1","status":"final","code":{"text":"in range"},
            "subject":{"reference":"Patient/p1"},
            "performer":[{"reference":"PractitionerRole/role1"}],
            "effectiveDateTime":"2025-02-15"
        }),
        json!({
            "resourceType":"Observation","id":"o2","status":"final","code":{"text":"too old"},
            "subject":{"reference":"Patient/p1"},
            "effectiveDateTime":"2020-06-01"
        }),
    ];
    for resource in resources {
        let resource_type = resource["resourceType"].as_str().unwrap().to_owned();
        let id = resource["id"].as_str().unwrap().to_owned();
        store
            .upsert(TENANT, &resource_type, &id, resource)
            .await
            .unwrap();
    }
}

/// Unfiltered and date-filtered extraction return the same supporting
/// resources (depth one, plus depth two through PractitionerRole), and the
/// date-filtered path, which discovers keys before loading bodies, pages
/// complete resources.
#[tokio::test]
async fn date_filtered_extraction_pages_full_bodies_with_depth_two_support() {
    let pool = setup_test_db().await;
    clean_tenant(&pool, TENANT).await;
    let store = PgStore::new(pool.clone(), GeoSearchMode::EarthDistance)
        .with_fhir_base_url("http://localhost:8080/fhir")
        .unwrap();
    seed(&store).await;
    let token = tenant_token(TENANT);

    let app = common::build_test_app(pool.clone());
    let (status, bundle) =
        send_request(app.clone(), get("/fhir/Patient/p1/$everything", &token)).await;
    assert_eq!(status, StatusCode::OK, "{bundle}");
    assert_eq!(
        entry_keys(&bundle),
        keys(&[
            "Patient/p1",
            "Observation/o1",
            "Observation/o2",
            "PractitionerRole/role1",
            "Practitioner/pr1",
            "Organization/org1",
        ]),
        "support is depth one, plus depth two through PractitionerRole"
    );

    // Date-filtered path: o2 is outside the care window, so only support
    // reachable from o1 remains, including depth two through the role. Page
    // one entry at a time to exercise the page-only body loading.
    let mut path = Some(
        "/fhir/Patient/p1/$everything?_type=Observation,PractitionerRole,Practitioner,Organization&start=2025-01-01&end=2025-12-31&_count=1"
            .to_owned(),
    );
    let mut seen = BTreeSet::new();
    let mut pages = 0;
    while let Some(current) = path {
        let (status, bundle) = send_request(app.clone(), get(&current, &token)).await;
        assert_eq!(status, StatusCode::OK, "{bundle}");
        assert_eq!(bundle["entry"].as_array().unwrap().len(), 1);
        assert_eq!(bundle["total"], 5);
        for entry in bundle["entry"].as_array().unwrap() {
            // The key query only carries care-date projections; every
            // returned entry must be the full stored body.
            assert!(
                entry["resource"]["resourceType"].is_string()
                    && entry["resource"]["id"].is_string(),
                "entries carry full stored bodies, not care-date projections: {entry}"
            );
            if entry["resource"]["id"] == "o1" {
                assert_eq!(entry["resource"]["code"]["text"], "in range");
            }
        }
        seen.extend(entry_keys(&bundle));
        path = next_path(&bundle);
        pages += 1;
    }
    assert_eq!(pages, 5);
    assert_eq!(
        seen,
        keys(&[
            "Patient/p1",
            "Observation/o1",
            "PractitionerRole/role1",
            "Practitioner/pr1",
            "Organization/org1",
        ])
    );
}

#[tokio::test]
async fn generated_cursor_secret_is_created_once_and_shared() {
    let pool = setup_test_db().await;
    let store = PgStore::new(pool, GeoSearchMode::EarthDistance);
    let first = store.load_or_create_cursor_secret().await.unwrap();
    let second = store.load_or_create_cursor_secret().await.unwrap();
    assert_eq!(first, second);
    assert!(first.len() >= 32);
}
