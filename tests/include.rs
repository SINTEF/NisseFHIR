mod common;

use std::collections::BTreeSet;

use axum::{
    body::Body,
    http::{Request, StatusCode, header},
};
use common::{
    build_test_app, clean_tenant, restricted_token, send_request, setup_test_db, tenant_token,
};
use fhir_server::{search_params::sql::GeoSearchMode, store::PgStore};
use serde_json::{Value, json};

fn get(path: &str, token: &str) -> Request<Body> {
    Request::builder()
        .uri(path)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap()
}

/// `Type/id` of the entries with the given `search.mode`.
fn entries(bundle: &Value, mode: &str) -> BTreeSet<String> {
    bundle["entry"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|entry| entry["search"]["mode"] == mode)
        .map(|entry| {
            format!(
                "{}/{}",
                entry["resource"]["resourceType"].as_str().unwrap(),
                entry["resource"]["id"].as_str().unwrap()
            )
        })
        .collect()
}

fn set(values: &[&str]) -> BTreeSet<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

async fn setup(tenant: &str, resources: Vec<Value>) -> (axum::Router, String) {
    let pool = setup_test_db().await;
    clean_tenant(&pool, tenant).await;
    let store = PgStore::new(pool.clone(), GeoSearchMode::EarthDistance)
        .with_fhir_base_url("http://localhost:8080/fhir")
        .unwrap();
    for resource in resources {
        let resource_type = resource["resourceType"].as_str().unwrap().to_owned();
        let id = resource["id"].as_str().unwrap().to_owned();
        store
            .upsert(tenant, &resource_type, &id, resource)
            .await
            .unwrap();
    }
    (build_test_app(pool), tenant_token(tenant))
}

fn observation(id: &str, extra: Value) -> Value {
    let mut resource = json!({
        "resourceType":"Observation","id":id,"status":"final","code":{"text":id}
    });
    resource
        .as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    resource
}

fn clinic() -> Vec<Value> {
    vec![
        json!({"resourceType":"Patient","id":"p1"}),
        json!({"resourceType":"Patient","id":"p2"}),
        json!({"resourceType":"Group","id":"g1","type":"person","membership":"enumerated"}),
        json!({"resourceType":"Organization","id":"org1"}),
        json!({"resourceType":"Practitioner","id":"pr1"}),
        json!({
            "resourceType":"PractitionerRole","id":"role1",
            "practitioner":{"reference":"Practitioner/pr1"},
            "organization":{"reference":"Organization/org1"}
        }),
        observation(
            "o1",
            json!({"subject":{"reference":"Patient/p1"},"performer":[{"reference":"PractitionerRole/role1"}]}),
        ),
        observation("o2", json!({"subject":{"reference":"Patient/p2"}})),
        observation("o3", json!({"subject":{"reference":"Group/g1"}})),
    ]
}

#[tokio::test]
async fn include_follows_one_parameter_with_optional_target_type() {
    let (app, token) = setup("include-forward", clinic()).await;

    let (status, bundle) = send_request(
        app.clone(),
        get("/fhir/Observation?_include=Observation:subject", &token),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{bundle}");
    assert_eq!(bundle["total"], 3, "included resources are not counted");
    assert_eq!(
        entries(&bundle, "match"),
        set(&["Observation/o1", "Observation/o2", "Observation/o3"])
    );
    assert_eq!(
        entries(&bundle, "include"),
        set(&["Patient/p1", "Patient/p2", "Group/g1"])
    );

    let (_, bundle) = send_request(
        app.clone(),
        get(
            "/fhir/Observation?_include=Observation:subject:Patient",
            &token,
        ),
    )
    .await;
    assert_eq!(
        entries(&bundle, "include"),
        set(&["Patient/p1", "Patient/p2"])
    );

    // `patient` is subject.where(resolve() is Patient): the Group is not one.
    let (_, bundle) = send_request(
        app.clone(),
        get("/fhir/Observation?_include=Observation:patient", &token),
    )
    .await;
    assert_eq!(
        entries(&bundle, "include"),
        set(&["Patient/p1", "Patient/p2"])
    );

    // A resource is never both a match and an include, nor included twice.
    let (_, bundle) = send_request(
        app,
        get(
            "/fhir/Observation?_include=Observation:subject&_include=Observation:patient",
            &token,
        ),
    )
    .await;
    assert_eq!(bundle["entry"].as_array().unwrap().len(), 6);
}

#[tokio::test]
async fn revinclude_adds_resources_that_reference_the_matches() {
    let (app, token) = setup("include-reverse", clinic()).await;
    let (status, bundle) = send_request(
        app,
        get("/fhir/Patient?_revinclude=Observation:subject", &token),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{bundle}");
    assert_eq!(
        entries(&bundle, "match"),
        set(&["Patient/p1", "Patient/p2"])
    );
    assert_eq!(
        entries(&bundle, "include"),
        set(&["Observation/o1", "Observation/o2"])
    );
}

#[tokio::test]
async fn iterate_follows_included_resources_and_plain_include_does_not() {
    let (app, token) = setup("include-iterate", clinic()).await;

    let (status, bundle) = send_request(
        app.clone(),
        get(
            "/fhir/Observation?_id=o1&_include=Observation:performer&_include:iterate=PractitionerRole:practitioner&_include:iterate=PractitionerRole:organization",
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{bundle}");
    assert_eq!(
        entries(&bundle, "include"),
        set(&[
            "PractitionerRole/role1",
            "Practitioner/pr1",
            "Organization/org1"
        ])
    );

    // Without :iterate the source type must be the searched type.
    let (status, _) = send_request(
        app.clone(),
        get(
            "/fhir/Observation?_include=PractitionerRole:practitioner",
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // _revinclude:iterate from the included role back to its Observations.
    let (status, bundle) = send_request(
        app,
        get(
            "/fhir/Practitioner?_revinclude=PractitionerRole:practitioner&_revinclude:iterate=Observation:performer",
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{bundle}");
    assert_eq!(
        entries(&bundle, "include"),
        set(&["PractitionerRole/role1", "Observation/o1"])
    );
}

#[tokio::test]
async fn inclusion_respects_the_token_resource_type_allow_list() {
    let (app, _) = setup("include-authorization", clinic()).await;
    let observations_only = restricted_token("include-authorization", vec!["Observation".into()]);

    // Unnamed targets of a forbidden type are left out.
    let (status, bundle) = send_request(
        app.clone(),
        get(
            "/fhir/Observation?_include=Observation:subject",
            &observations_only,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{bundle}");
    assert!(entries(&bundle, "include").is_empty());

    // Naming a forbidden type fails instead of looking complete.
    for path in [
        "/fhir/Observation?_include=Observation:subject:Patient",
        "/fhir/Observation?_revinclude=Provenance:target",
    ] {
        let (status, _) = send_request(app.clone(), get(path, &observations_only)).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}");
    }
}

#[tokio::test]
async fn paging_links_keep_inclusions_and_each_page_includes_its_own() {
    let (app, token) = setup("include-paging", clinic()).await;
    let (_, first) = send_request(
        app.clone(),
        get(
            "/fhir/Observation?_count=1&_include=Observation:subject",
            &token,
        ),
    )
    .await;
    assert_eq!(entries(&first, "include"), set(&["Patient/p1"]));
    let next = first["link"]
        .as_array()
        .unwrap()
        .iter()
        .find(|link| link["relation"] == "next")
        .unwrap()["url"]
        .as_str()
        .unwrap()
        .trim_start_matches("http://localhost:8080")
        .to_owned();
    assert!(next.contains("_include=Observation%3Asubject"), "{next}");
    let (status, second) = send_request(app, get(&next, &token)).await;
    assert_eq!(status, StatusCode::OK, "{second}");
    assert_eq!(entries(&second, "match"), set(&["Observation/o2"]));
    assert_eq!(entries(&second, "include"), set(&["Patient/p2"]));
}

#[tokio::test]
async fn versioned_and_dangling_references() {
    let (app, token) = setup(
        "include-versions",
        vec![
            json!({"resourceType":"Patient","id":"p1","active":true}),
            json!({"resourceType":"Patient","id":"p1","active":false}),
            observation(
                "o1",
                json!({"subject":{"reference":"Patient/p1/_history/1"}}),
            ),
            observation("o2", json!({"subject":{"reference":"Patient/missing"}})),
        ],
    )
    .await;
    let (status, bundle) = send_request(
        app,
        get("/fhir/Observation?_include=Observation:subject", &token),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{bundle}");
    let included: Vec<&Value> = bundle["entry"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|entry| entry["search"]["mode"] == "include")
        .collect();
    assert_eq!(included.len(), 1, "the dangling reference is skipped");
    assert_eq!(
        included[0]["fullUrl"],
        "http://localhost:8080/fhir/Patient/p1/_history/1"
    );
    assert_eq!(included[0]["resource"]["active"], true);
}

#[tokio::test]
async fn iteration_is_bounded_and_says_so() {
    // o0 -> o1 -> ... -> o5 through hasMember: longer than the round limit.
    let chain: Vec<Value> = (0..6)
        .map(|index| {
            let extra = if index < 5 {
                json!({"hasMember":[{"reference":format!("Observation/o{}", index + 1)}]})
            } else {
                json!({})
            };
            observation(&format!("o{index}"), extra)
        })
        .collect();
    let (app, token) = setup("include-bounded", chain).await;
    let (status, bundle) = send_request(
        app,
        get(
            "/fhir/Observation?_id=o0&_include:iterate=Observation:has-member",
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{bundle}");
    assert_eq!(
        entries(&bundle, "include"),
        set(&[
            "Observation/o1",
            "Observation/o2",
            "Observation/o3",
            "Observation/o4"
        ])
    );
    let outcome = bundle["entry"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["search"]["mode"] == "outcome")
        .expect("a bounded iteration is reported");
    assert_eq!(outcome["resource"]["issue"][0]["severity"], "warning");
}

#[tokio::test]
async fn invalid_inclusions_are_rejected() {
    let (app, token) = setup("include-invalid", clinic()).await;
    for path in [
        "/fhir/Observation?_include=Observation:status",
        "/fhir/Observation?_include=Observation:*",
        "/fhir/Observation?_include:recurse=Observation:subject",
        "/fhir/Patient?_revinclude=Observation:subject:Group",
    ] {
        let (status, _) = send_request(app.clone(), get(path, &token)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{path}");
    }
}
