//! End-to-end tests for the /admin/apps API: install, list, and uninstall
//! Amoeba App Packages.

use amoeba::auth::jwt::{local_engine, local_engine_with_revocation};
use amoeba::auth::middleware::{
    require_admin_role, require_deploy_access, unified_auth_middleware,
};
use amoeba::auth::revocation::RevocationStore;
use amoeba::routing::apps_admin::{
    app_file_history, build_app_image, build_status, cancel_build, delete_app_file, get_app_file,
    get_app_status, get_app_tools, get_library_entry, install_app, install_from_library,
    issue_service_token, list_app_files, list_apps, list_library, list_service_tokens,
    put_app_file, revoke_service_token, uninstall_app, update_app_policy, update_app_settings,
};
use amoeba::state::AppState;
use axum::{
    Router,
    body::Body,
    extract::DefaultBodyLimit,
    http::{Request, StatusCode, header::AUTHORIZATION},
    middleware,
    routing::{delete, get, patch, post},
};
use jsonwebtoken::{EncodingKey, Header, encode};
use serde::{Deserialize, Serialize};
use std::io::Write;
use tower::ServiceExt;

const JWT_SECRET: &str = "test-apps-admin-api-secret";

#[derive(Serialize, Deserialize)]
struct TestClaims {
    sub: String,
    org_id: Option<String>,
    roles: Vec<String>,
    exp: usize,
    jti: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    kind: Option<String>,
}

fn token_with_roles(roles: &[&str]) -> String {
    token_for("tester", roles)
}

fn token_for(sub: &str, roles: &[&str]) -> String {
    token_of_kind(sub, roles, None)
}

fn token_of_kind(sub: &str, roles: &[&str], kind: Option<&str>) -> String {
    let claims = TestClaims {
        kind: kind.map(String::from),
        sub: sub.into(),
        org_id: None,
        roles: roles.iter().map(|r| r.to_string()).collect(),
        exp: 9_999_999_999,
        jti: "test-jti".into(),
    };
    encode(
        &Header::default(),
        &claims,
        &EncodingKey::from_secret(JWT_SECRET.as_bytes()).unwrap(),
    )
    .unwrap()
}

/// A catalog in a folder of its own: installs write `secrets/` and more next
/// to it, and tests run at the same time.
fn temp_catalog_path(label: &str) -> String {
    let dir = std::env::temp_dir().join(format!(
        "amoeba-apps-admin-api-test-{}-{label}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("services.json").to_str().unwrap().to_string()
}

fn build_app(catalog_path: &str) -> Router {
    build_app_with(catalog_path, None)
}

fn build_app_with(catalog_path: &str, revocation: Option<RevocationStore>) -> Router {
    // Installs start a readiness probe, which would create real containers
    // on the developer's Docker (one named after each app). Point the
    // gateway at an address where nothing listens instead.
    unsafe { std::env::set_var("DOCKER_HOST", "tcp://127.0.0.1:9") };
    let jwt_engine = std::sync::Arc::new(match &revocation {
        Some(store) => local_engine_with_revocation(JWT_SECRET, store.clone()),
        None => local_engine(JWT_SECRET),
    });
    let state = AppState::new(
        catalog_path,
        "/nonexistent/users.json",
        jwt_engine,
        revocation,
    );

    // Mirrors src/main.rs: deploy routes also take a `deployer` token.
    let deploy_routes = Router::new()
        .route("/apps", post(install_app).get(list_apps))
        .route(
            "/apps/:name",
            get(get_app_status)
                .delete(uninstall_app)
                .patch(update_app_policy),
        )
        .route("/apps/:name/settings", patch(update_app_settings))
        .route(
            "/apps/:name/build",
            post(build_app_image).get(build_status).delete(cancel_build),
        )
        .route("/library", get(list_library))
        .route("/library/:id", get(get_library_entry))
        .route("/library/:id/install", post(install_from_library))
        .route("/apps/:name/token", post(issue_service_token))
        .route("/apps/:name/files", get(list_app_files))
        .route(
            "/apps/:name/files/:folder/*path",
            get(get_app_file).put(put_app_file).delete(delete_app_file),
        )
        .route("/apps/:name/file-history", get(app_file_history))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            require_deploy_access,
        ));
    let admin_routes = Router::new()
        .route(
            "/services/catalog/odoo",
            get(amoeba::routing::apps_admin::odoo_catalog_template),
        )
        .route(
            "/services/catalog/preview",
            post(amoeba::routing::apps_admin::preview_catalog),
        )
        .route(
            "/services/external",
            post(amoeba::routing::apps_admin::register_external),
        )
        .route("/apps/:name/tools", get(get_app_tools))
        .route(
            "/apps/:name/tools/approve",
            post(amoeba::routing::apps_admin::approve_app_tools),
        )
        .route(
            "/services/:name/catalog",
            get(amoeba::routing::apps_admin::get_access_catalog)
                .patch(amoeba::routing::apps_admin::update_access_catalog_grants),
        )
        .route("/apps/:name/tokens", get(list_service_tokens))
        .route("/apps/:name/tokens/:jti", delete(revoke_service_token))
        .route_layer(middleware::from_fn(require_admin_role))
        .merge(deploy_routes)
        .layer(DefaultBodyLimit::max(10 * 1024 * 1024));

    Router::new()
        .nest("/admin", admin_routes)
        .layer(middleware::from_fn_with_state(
            state.clone(),
            unified_auth_middleware,
        ))
        .with_state(state)
}

// @lat: [[access-catalog#Odoo template]]
#[tokio::test]
async fn odoo_template_previews_fixture_and_keeps_keys_out_of_the_catalog() {
    use serde_json::json;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("services.json");
    std::fs::write(&file, r#"{"version":1,"services":{},"machines":{}}"#).unwrap();
    let app = build_app(file.to_str().unwrap());
    let admin = token_with_roles(&["admin"]);
    let get = app
        .clone()
        .oneshot(plain_request("GET", "/admin/services/catalog/odoo", &admin))
        .await
        .unwrap();
    let bytes = axum::body::to_bytes(get.into_body(), 16384).await.unwrap();
    let template: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let post = |path: &str, value: serde_json::Value| {
        Request::post(path)
            .header(AUTHORIZATION, format!("Bearer {admin}"))
            .header("content-type", "application/json")
            .body(Body::from(value.to_string()))
            .unwrap()
    };
    let result = app
        .clone()
        .oneshot(post(
            "/admin/services/catalog/preview",
            json!({
                "source":template["catalog"],"fixture":[{"model":"sale.order","name":"Sales Order"}]
            }),
        ))
        .await
        .unwrap();
    assert_eq!(result.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(result.into_body(), 16384)
        .await
        .unwrap();
    let data: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(data["resources"][0]["actions"].as_array().unwrap().len(), 4);
    assert_eq!(
        data["resources"][0]["actions"][2]["input"]["properties"]["ids"]["type"],
        "array"
    );
    let result = app
        .oneshot(post(
            "/admin/services/external",
            json!({
                "name":"odoo-fixture","template":"odoo-json2","external":{"url":"https://8.8.8.8",
                    "credentials":[{"role":"admin","secret":"CATALOG_1"}]},
                "secrets":{"CATALOG_1":"synthetic-fixture-key"}
            }),
        ))
        .await
        .unwrap();
    assert_eq!(result.status(), StatusCode::CREATED);
    assert!(
        !std::fs::read_to_string(&file)
            .unwrap()
            .contains("synthetic-fixture-key")
    );
    let key = dir.path().join("secrets/odoo-fixture/CATALOG_1");
    assert_eq!(
        std::fs::read_to_string(&key).unwrap(),
        "synthetic-fixture-key"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(key).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    let config = amoeba::config::watcher::load_catalog(file.to_str().unwrap()).unwrap();
    let service = &config.services["odoo-fixture"];
    use amoeba::routing::operation::resolve_operation;
    assert_eq!(
        resolve_operation(service, "POST", "json/2/sale.order/write").as_deref(),
        Some("sale.order.write")
    );
    assert_eq!(
        service.permissions.keys().cloned().collect::<Vec<_>>(),
        ["catalog.read"]
    );
}

// @lat: [[access-catalog#Sources#Query source]]
#[tokio::test]
async fn query_and_openapi_preview_use_only_the_supplied_fixture() {
    use serde_json::json;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("services.json");
    std::fs::write(&file, r#"{"version":1,"services":{},"machines":{}}"#).unwrap();
    let app = build_app(file.to_str().unwrap());
    let admin = token_with_roles(&["admin"]);
    let query = json!({"source":"query","request":{"method":"POST","path":"/models",
        "body":{"fields":["model","label"]}},"items":"$.data[*]",
        "resource":{"id":"{model}","label":"{label}"},
        "actions":[{"id":"read","operation":"{model}.search_read","kind":"read",
            "match":{"path":"json/2/{model}/search_read","methods":["POST"]}}]});
    let openapi = json!({"openapi":"3.1.0","servers":[{"url":"https://not-contacted.invalid"}],
        "paths":{"/books/{id}":{"get":{"operationId":"books.read","summary":"Read book"}}}});
    let cases = [
        (
            json!({"source":query,"fixture":{"data":[{"model":"sale.order","label":"Sales Order"}]}}),
            StatusCode::OK,
            "sale.order.search_read",
            "json/2/sale.order/search_read",
        ),
        (
            json!({"source":query,"fixture":{"data":[{"model":"../private","label":"Unsafe"}]}}),
            StatusCode::BAD_REQUEST,
            "",
            "",
        ),
        (
            json!({"source":{"source":"openapi","spec":openapi}}),
            StatusCode::OK,
            "books.read",
            "books/{id}",
        ),
    ];
    for (input, expected, operation, path) in cases {
        let response = app
            .clone()
            .oneshot(
                Request::post("/admin/services/catalog/preview")
                    .header(AUTHORIZATION, format!("Bearer {admin}"))
                    .header("content-type", "application/json")
                    .body(Body::from(input.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), expected);
        if expected == StatusCode::OK {
            let bytes = axum::body::to_bytes(response.into_body(), 8192)
                .await
                .unwrap();
            let result: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            let action = &result["resources"][0]["actions"][0];
            assert_eq!(action["operation"], operation);
            assert_eq!(action["match"]["path"], path);
        }
    }
    let catalog = amoeba::config::watcher::load_catalog(file.to_str().unwrap()).unwrap();
    assert!(catalog.services.is_empty());
}

// @lat: [[access-catalog#External services]]
#[tokio::test]
async fn external_registration_checks_destinations_and_has_no_workload() {
    use serde_json::json;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("services.json");
    std::fs::write(&file, r#"{"version":1,"services":{},"machines":{}}"#).unwrap();
    let app = build_app(file.to_str().unwrap());
    let admin = token_with_roles(&["admin"]);
    let ordinary = token_with_roles(&["viewer"]);
    let request =
        |role: &str, url: &str| {
            Request::post("/admin/services/external")
        .header(AUTHORIZATION, format!("Bearer {role}"))
        .header("content-type", "application/json")
        .body(Body::from(json!({"name":"fixture","external":{"url":url,
            "credentials":[{"role":"writer","secret":"A"},{"role":"reader","secret":"B"}]}
        }).to_string())).unwrap()
        };
    for (role, url, status) in [
        (&ordinary, "https://8.8.8.8/api", StatusCode::FORBIDDEN),
        (&admin, "https://127.0.0.1/api", StatusCode::BAD_REQUEST),
        (&admin, "http://8.8.8.8/api", StatusCode::BAD_REQUEST),
        (&admin, "https://8.8.8.8/api", StatusCode::CREATED),
        (&admin, "https://8.8.8.8/other", StatusCode::CONFLICT),
    ] {
        // A literal public address makes registration deterministic and performs
        // neither a DNS lookup nor an outbound connection.
        let response = app.clone().oneshot(request(role, url)).await.unwrap();
        assert_eq!(response.status(), status);
    }
    let catalog = amoeba::config::watcher::load_catalog(file.to_str().unwrap()).unwrap();
    let service = &catalog.services["fixture"];
    assert!(service.container.is_none() && service.stack_spec.is_none());
    assert!(service.machine_name(&catalog).is_none());
    assert!(service.permissions.is_empty());
    let external = service.external.as_ref().unwrap();
    assert_eq!(external.url, "https://8.8.8.8/api");
    assert_eq!(
        external.secret_for_roles(&["reader".into(), "writer".into()]),
        Some("A")
    );
    assert_eq!(external.secret_for_roles(&["reader".into()]), Some("B"));
    assert_eq!(external.secret_for_roles(&["viewer".into()]), None);
}

fn sample_package_zip() -> Vec<u8> {
    package_named("test-app")
}

fn package_named(name: &str) -> Vec<u8> {
    package_with_catalog(name, "")
}

fn package_with_catalog(name: &str, catalog: &str) -> Vec<u8> {
    let manifest = r#"
api_version: v1
name: test-app
version: 1.0.0
description: Test app
app:
  type: image
  image: hello-world:latest
placement:
  port: 8080
  cooldown_seconds: 60
permissions:
  read: [admin]
schema:
  secrets:
    TOKEN:
      description: API token
      required: true
"#;

    let mut buf = Vec::new();
    {
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(&mut buf));
        let options: zip::write::FileOptions<()> = zip::write::FileOptions::default();
        zip.start_file("amoeba.yaml", options).unwrap();
        zip.write_all(
            manifest
                .replace("name: test-app", &format!("name: {name}"))
                .as_bytes(),
        )
        .unwrap();
        zip.write_all(catalog.as_bytes()).unwrap();
        zip.finish().unwrap();
    }
    buf
}

// @lat: [[access-catalog#Sources#MCP source]]
#[tokio::test]
async fn mcp_catalog_reads_only_matching_pins_and_revocation_keeps_a_deny() {
    use amoeba::apps::tools::{fingerprint, tool_operation};
    use amoeba::routing::operation::{AccessDeny, authorize};
    use serde_json::json;
    use std::sync::Arc;

    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("services.json");
    let approved = json!({"name":"find","description":"Approved","inputSchema":{"type":"object"}});
    let changed = json!({"name":"change","description":"Current"});
    let stale = json!({"name":"stale","description":"Not the approved definition"});
    let mut config = json!({"version":1,
        "machines":{"local":{"type":"vm","drivers":["docker"],"resources":{}}},
        "services":{"fixture":{"placement":{"type":"vm","ip":"127.0.0.1","port":1},
            "container":{"image":"not-started-in-test"}, "permissions":{"add":["reader"],"tool:*":["reader"]},
            "catalog":{"source":"mcp"},
            "tools":{"approved":{"find":fingerprint(&approved), "change":fingerprint(&changed), "stale":"old"},
                "changed":{"change":fingerprint(&changed)}}}}
    });
    std::fs::write(&file, config.to_string()).unwrap();
    assert!(amoeba::config::watcher::load_catalog(file.to_str().unwrap()).is_err());
    config["services"]["fixture"]["interface"] = json!({"type":"mcp","path":"/mcp"});
    std::fs::write(&file, config.to_string()).unwrap();
    let state = AppState::new(
        file.to_str().unwrap(),
        "/nonexistent/users.json",
        Arc::new(local_engine(JWT_SECRET)),
        None,
    );
    let admin = token_with_roles(&["admin"]);
    let reader = local_engine(JWT_SECRET)
        .verify_token(&token_with_roles(&["reader"]))
        .await
        .unwrap();
    state.tool_index.update(
        "fixture",
        &[approved, changed, stale, json!({"name":"unapproved"})],
    );
    let router = Router::new()
        .route(
            "/admin/services/:name/catalog",
            get(amoeba::routing::apps_admin::get_access_catalog)
                .patch(amoeba::routing::apps_admin::update_access_catalog_grants),
        )
        .route_layer(middleware::from_fn(require_admin_role))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            unified_auth_middleware,
        ))
        .with_state(state);
    let url = "/admin/services/fixture/catalog";
    let response = router
        .clone()
        .oneshot(plain_request("GET", url, &admin))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), 8192)
        .await
        .unwrap();
    let result: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let actions = result["resources"][0]["actions"].as_array().unwrap();
    assert_eq!(actions.len(), 1);
    assert_eq!(actions[0]["operation"], "tool:find");
    assert_eq!(actions[0]["input"]["type"], "object");

    for (before, after) in [(vec![], vec!["reader"]), (vec!["reader"], vec![])] {
        let response = router
            .clone()
            .oneshot(
                Request::patch(url)
                    .header(AUTHORIZATION, format!("Bearer {admin}"))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!([{"resource":"fixture","action":actions[0],
                "expected_roles":before,"roles":after}])
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
    }
    let service = amoeba::config::watcher::load_catalog(file.to_str().unwrap())
        .unwrap()
        .services
        .remove("fixture")
        .unwrap();
    let operation = tool_operation(&service, "find").unwrap();
    assert_eq!(operation, "tool:find");
    assert_eq!(
        authorize(&service, &reader, &operation),
        Err(AccessDeny::Role)
    );
    assert_eq!(
        authorize(
            &service,
            &reader,
            &tool_operation(&service, "other").unwrap()
        ),
        Ok(())
    );
}

// @lat: [[access-catalog#Sources#Static source and read API]]
#[tokio::test]
async fn static_catalog_is_admin_only_and_does_not_grant_permissions() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("services.json");
    std::fs::write(&file, r#"{"version":1,"services":{},"machines":{}}"#).unwrap();
    let app = build_app(file.to_str().unwrap());
    let admin = token_with_roles(&["admin"]);
    let ordinary = token_with_roles(&["analyst"]);
    let use_token = token_of_kind("tester", &["admin"], Some("use"));
    let static_catalog = r#"
catalog:
  source: static
  resources:
    - id: books
      label: Books
      actions:
        - id: write
          operation: books.write
          kind: update
          match: {path: "books/{id}", methods: [POST]}
"#;
    for (name, catalog, expected) in [
        ("advisory", static_catalog.to_string(), StatusCode::CREATED),
        ("legacy", String::new(), StatusCode::CREATED),
        (
            "invalid",
            static_catalog.replace("books/{id}", "books/**/bad"),
            StatusCode::BAD_REQUEST,
        ),
    ] {
        let package = package_with_catalog(name, &catalog);
        let response = app
            .clone()
            .oneshot(multipart_install_request(
                Some(&admin),
                &package,
                r#"{"secrets":{"TOKEN":"synthetic-test"}}"#,
            ))
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 8192)
            .await
            .unwrap();
        assert_eq!(
            status,
            expected,
            "{name}: {}",
            String::from_utf8_lossy(&bytes)
        );
    }
    for (name, token, expected) in [
        ("advisory", None, StatusCode::UNAUTHORIZED),
        ("advisory", Some(&ordinary), StatusCode::FORBIDDEN),
        ("advisory", Some(&use_token), StatusCode::FORBIDDEN),
        ("advisory", Some(&admin), StatusCode::OK),
        ("legacy", Some(&admin), StatusCode::OK),
        ("invalid", Some(&admin), StatusCode::NOT_FOUND),
    ] {
        let mut request = Request::builder().uri(format!("/admin/services/{name}/catalog"));
        if let Some(token) = token {
            request = request.header(AUTHORIZATION, format!("Bearer {token}"));
        }
        let response = app
            .clone()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), expected);
        if expected == StatusCode::OK {
            assert_eq!(response.headers()["cache-control"], "no-store");
            let bytes = axum::body::to_bytes(response.into_body(), 8192)
                .await
                .unwrap();
            let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            if name == "legacy" {
                assert!(json["resources"].is_null());
            } else {
                assert_eq!(
                    json["resources"][0]["actions"][0]["operation"],
                    "books.write"
                );
            }
        }
    }
    let loaded = amoeba::config::watcher::load_catalog(file.to_str().unwrap()).unwrap();
    let service = &loaded.services["advisory"];
    assert!(service.operation_rules.is_none());
    assert!(!service.permissions.contains_key("books.write"));
    let caller = local_engine(JWT_SECRET).verify_token(&admin).await.unwrap();
    let operation = amoeba::routing::operation::resolve_operation(service, "POST", "books/42");
    assert_eq!(operation.as_deref(), Some("add"));
    assert_eq!(
        amoeba::routing::operation::authorize(service, &caller, operation.as_deref().unwrap()),
        Err(amoeba::routing::operation::AccessDeny::Role)
    );
}

// @lat: [[access-catalog#Console flow#Editing access]]
#[tokio::test]
async fn catalog_grants_save_policy_and_conflicting_or_stale_edits_do_not() {
    use amoeba::routing::operation::{AccessDeny, authorize, resolve_operation};
    use serde_json::json;

    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("services.json");
    std::fs::write(&file, r#"{"version":1,"services":{},"machines":{}}"#).unwrap();
    let app = build_app(file.to_str().unwrap());
    let admin = token_with_roles(&["admin"]);
    let writer_token = token_with_roles(&["writer"]);
    let package = package_with_catalog(
        "grid",
        r#"
catalog:
  source: static
  resources:
    - id: books
      label: Books
      actions:
        - id: write
          operation: books.write
          kind: update
          match: {path: "books/{id}", methods: [POST]}
"#,
    );
    let response = app
        .clone()
        .oneshot(multipart_install_request(
            Some(&admin),
            &package,
            r#"{"secrets":{"TOKEN":"synthetic"}}"#,
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let action = json!({"id":"write","operation":"books.write","kind":"update",
        "match":{"path":"books/{id}","methods":["POST"]}});
    let grant = |action: serde_json::Value, expected: &[&str], roles: &[&str]| json!([{"resource":"books","action":action,"expected_roles":expected,"roles":roles}]);
    let patch = |token: &str, values: serde_json::Value| {
        Request::patch("/admin/services/grid/catalog")
            .header(AUTHORIZATION, format!("Bearer {token}"))
            .header("content-type", "application/json")
            .body(Body::from(values.to_string()))
            .unwrap()
    };
    let load = || {
        amoeba::config::watcher::load_catalog(file.to_str().unwrap())
            .unwrap()
            .services
            .remove("grid")
            .unwrap()
    };
    for (token, edit, status) in [
        (
            &writer_token,
            grant(action.clone(), &[], &["writer"]),
            StatusCode::FORBIDDEN,
        ),
        (
            &admin,
            grant(action.clone(), &[], &["writer"]),
            StatusCode::NO_CONTENT,
        ),
        (
            &admin,
            grant(action.clone(), &[], &["other"]),
            StatusCode::CONFLICT,
        ),
        (
            &admin,
            grant(
                json!({"id":"write","operation":"books.write","kind":"update","match":{"path":"**","methods":["POST"]}}),
                &["writer"],
                &["other"],
            ),
            StatusCode::CONFLICT,
        ),
        (
            &admin,
            json!([{"action":{"id":"custom","operation":"other.write","kind":"update",
            "match":{"path":"books/*","methods":["POST"]}},"expected_roles":[],"roles":["other"]}]),
            StatusCode::BAD_REQUEST,
        ),
    ] {
        let response = app.clone().oneshot(patch(token, edit)).await.unwrap();
        assert_eq!(response.status(), status);
    }
    let claims = local_engine(JWT_SECRET)
        .verify_token(&writer_token)
        .await
        .unwrap();
    let service = load();
    assert_eq!(service.permissions["books.write"], ["writer"]);
    assert!(!service.permissions.contains_key("other.write"));
    assert_eq!(
        resolve_operation(&service, "POST", "books/42").as_deref(),
        Some("books.write")
    );
    assert_eq!(authorize(&service, &claims, "books.write"), Ok(()));
    assert_eq!(authorize(&service, &claims, "add"), Err(AccessDeny::Role));
    let response = app
        .oneshot(patch(&admin, grant(action, &["writer"], &[])))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let service = load();
    assert_eq!(
        resolve_operation(&service, "POST", "books/42").as_deref(),
        Some("books.write")
    );
    assert_eq!(
        authorize(&service, &claims, "books.write"),
        Err(AccessDeny::Role)
    );
}

// @lat: [[access-catalog#Sources#Endpoint source and adapter apps]]
#[tokio::test]
async fn endpoint_catalog_uses_the_proxy_and_never_follows_redirects() {
    use amoeba::apps::state::AppLifecycleState;
    use amoeba::lifecycle::container::ServiceRuntimeState;
    use axum::response::{IntoResponse, Redirect};
    use serde_json::json;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    let hits = Arc::new(AtomicUsize::new(0));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let upstream_hits = hits.clone();
    let redirect_hits = hits.clone();
    let upstream = Router::new()
        .route(
            "/access-catalog",
            get(move |headers: axum::http::HeaderMap| {
                let hits = upstream_hits.clone();
                async move {
                    assert!(headers.contains_key("x-amoeba-identity"));
                    match hits.fetch_add(1, Ordering::SeqCst) {
                        0 => axum::Json(json!({"resources":[
                            {"id":"fixture","label":"Fixture","actions":[]}
                        ]}))
                        .into_response(),
                        1 => Redirect::temporary("/unexpected").into_response(),
                        _ => axum::Json(json!({"resources":[
                            {"id":"", "label":"Invalid","actions":[]}
                        ]}))
                        .into_response(),
                    }
                }
            }),
        )
        .route(
            "/unexpected",
            get(move || async move {
                redirect_hits.fetch_add(100, Ordering::SeqCst);
                StatusCode::IM_A_TEAPOT
            }),
        );
    let server = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });

    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("services.json");
    let mut catalog = json!({"version":1,
        "machines":{"local":{"type":"vm","drivers":["docker"],"resources":{}}},
        "services":{"fixture":{"placement":{"type":"vm","ip":"127.0.0.1","port":port},
            "container":{"image":"unused-fixture:local"}, "permissions":{"read":["admin"]},
            "catalog":{"source":"endpoint","path":"https://example.invalid/access-catalog"}}}
    });
    std::fs::write(&file, catalog.to_string()).unwrap();
    assert!(amoeba::config::watcher::load_catalog(file.to_str().unwrap()).is_err());
    catalog["services"]["fixture"]["catalog"]["path"] = json!("/access-catalog");
    std::fs::write(&file, catalog.to_string()).unwrap();
    let state = AppState::new(
        file.to_str().unwrap(),
        "/nonexistent/users.json",
        Arc::new(local_engine(JWT_SECRET)),
        None,
    );
    state.set_app_state("fixture", Arc::new(AppLifecycleState::ready()));
    let runtime = Arc::new(ServiceRuntimeState::new());
    runtime.touch();
    runtime.mark_running();
    state
        .runtime_states
        .store(Arc::new([("fixture".into(), runtime)].into()));
    let app = Router::new()
        .route(
            "/admin/services/:name/catalog",
            get(amoeba::routing::apps_admin::get_access_catalog),
        )
        .route_layer(middleware::from_fn(require_admin_role))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            unified_auth_middleware,
        ))
        .with_state(state);
    let admin = token_with_roles(&["admin"]);
    let user = token_with_roles(&["viewer"]);
    for (token, expected, count) in [
        (&user, StatusCode::FORBIDDEN, 0),
        (&admin, StatusCode::OK, 1),
        (&admin, StatusCode::BAD_GATEWAY, 2),
        (&admin, StatusCode::BAD_GATEWAY, 3),
    ] {
        let response = app
            .clone()
            .oneshot(plain_request(
                "GET",
                "/admin/services/fixture/catalog",
                token,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), expected);
        assert_eq!(hits.load(Ordering::SeqCst), count);
        if expected == StatusCode::OK {
            let bytes = axum::body::to_bytes(response.into_body(), 8192)
                .await
                .unwrap();
            let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(value["resources"][0]["id"], "fixture");
        }
    }
    server.abort();
}

/// A package with a `/scripts` folder seeded with `run.js`.
fn package_with_files(name: &str) -> Vec<u8> {
    let manifest = format!(
        r#"
api_version: v1
name: {name}
version: 1.0.0
description: Test app with scripts
app:
  type: image
  image: hello-world:latest
placement:
  port: 8080
  cooldown_seconds: 60
permissions:
  read: [admin]
files:
  - mount: /scripts
    seed: scripts
"#
    );
    let mut buf = Vec::new();
    {
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(&mut buf));
        let options: zip::write::FileOptions<()> = zip::write::FileOptions::default();
        zip.start_file("amoeba.yaml", options).unwrap();
        zip.write_all(manifest.as_bytes()).unwrap();
        zip.start_file("scripts/run.js", options).unwrap();
        zip.write_all(b"console.log('v1')").unwrap();
        zip.finish().unwrap();
    }
    buf
}

fn multipart_install_request(token: Option<&str>, package: &[u8], values: &str) -> Request<Body> {
    let boundary = "----FormBoundary7MA4YWxkTrZu0gW";
    let mut body: Vec<u8> = Vec::new();
    let crlf = b"\r\n";

    body.extend_from_slice(format!("--{boundary}").as_bytes());
    body.extend_from_slice(crlf);
    body.extend_from_slice(
        b"Content-Disposition: form-data; name=\"package\"; filename=\"test-app.amoeba.zip\"",
    );
    body.extend_from_slice(crlf);
    body.extend_from_slice(b"Content-Type: application/zip");
    body.extend_from_slice(crlf);
    body.extend_from_slice(crlf);
    body.extend_from_slice(package);
    body.extend_from_slice(crlf);

    body.extend_from_slice(format!("--{boundary}").as_bytes());
    body.extend_from_slice(crlf);
    body.extend_from_slice(b"Content-Disposition: form-data; name=\"values\"");
    body.extend_from_slice(crlf);
    body.extend_from_slice(b"Content-Type: application/json");
    body.extend_from_slice(crlf);
    body.extend_from_slice(crlf);
    body.extend_from_slice(values.as_bytes());
    body.extend_from_slice(crlf);

    body.extend_from_slice(format!("--{boundary}--").as_bytes());
    body.extend_from_slice(crlf);

    let mut builder = Request::builder().method("POST").uri("/admin/apps").header(
        "content-type",
        format!("multipart/form-data; boundary={boundary}"),
    );
    if let Some(t) = token {
        builder = builder.header(AUTHORIZATION, format!("Bearer {t}"));
    }
    builder.body(Body::from(body)).unwrap()
}

#[tokio::test]
async fn rejects_install_without_a_token() {
    let catalog = temp_catalog_path("no-token");
    let app = build_app(&catalog);
    let package = sample_package_zip();

    let req = multipart_install_request(None, &package, "{}");
    let res = app.oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);

    std::fs::remove_file(&catalog).ok();
}

#[tokio::test]
async fn rejects_install_from_non_admin_role() {
    let catalog = temp_catalog_path("non-admin");
    let app = build_app(&catalog);
    let token = token_with_roles(&["viewer"]);
    let package = sample_package_zip();

    let req = multipart_install_request(Some(&token), &package, "{}");
    let res = app.oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN);

    std::fs::remove_file(&catalog).ok();
}

#[tokio::test]
async fn admin_can_install_list_and_uninstall_app() {
    let catalog = temp_catalog_path("full-flow");
    let token = token_with_roles(&["admin"]);
    let package = sample_package_zip();

    // Install
    let app = build_app(&catalog);
    let req = multipart_install_request(
        Some(&token),
        &package,
        r#"{"secrets":{"TOKEN":"secret123"}}"#,
    );
    let res = app.oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::CREATED);

    // List
    let app = build_app(&catalog);
    let req = Request::builder()
        .method("GET")
        .uri("/admin/apps")
        .header(AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();
    let res = app.oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    // Uninstall
    let app = build_app(&catalog);
    let req = Request::builder()
        .method("DELETE")
        .uri("/admin/apps/test-app")
        .header(AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();
    let res = app.oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::NO_CONTENT);

    // Cleanup
    let catalog_path = std::path::Path::new(&catalog);
    let config_dir = catalog_path.parent().unwrap();
    std::fs::remove_dir_all(config_dir.join("secrets")).ok();
    std::fs::remove_file(&catalog).ok();
}

fn tenant_package() -> Vec<u8> {
    let manifest = r#"
api_version: v1
name: tenant-app
app:
  type: image
  image: hello-world:latest
placement:
  port: 8080
tenant: org_client_alpha
permissions:
  read: [mcp:tenant-app, analyst]
"#;
    let mut buf = Vec::new();
    {
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(&mut buf));
        let options: zip::write::FileOptions<()> = zip::write::FileOptions::default();
        zip.start_file("amoeba.yaml", options).unwrap();
        zip.write_all(manifest.as_bytes()).unwrap();
        zip.finish().unwrap();
    }
    buf
}

#[tokio::test]
async fn scoped_token_is_bound_to_the_service_tenant() {
    let catalog = temp_catalog_path("scoped-token");
    let admin = token_with_roles(&["admin"]);
    let app = build_app(&catalog);
    let res = app
        .oneshot(multipart_install_request(
            Some(&admin),
            &tenant_package(),
            "{}",
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CREATED);

    let app = build_app(&catalog);
    let req = Request::builder()
        .method("POST")
        .uri("/admin/apps/tenant-app/token")
        .header(AUTHORIZATION, format!("Bearer {admin}"))
        .header("content-type", "application/json")
        .body(Body::from("{}"))
        .unwrap();
    let res = app.oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = axum::body::to_bytes(res.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["org_id"], "org_client_alpha");
    assert_eq!(json["role"], "mcp:tenant-app");

    let decoded = jsonwebtoken::decode::<TestClaims>(
        json["token"].as_str().unwrap(),
        &jsonwebtoken::DecodingKey::from_secret(JWT_SECRET.as_bytes()).unwrap(),
        &jsonwebtoken::Validation::default(),
    )
    .unwrap();
    assert_eq!(decoded.claims.org_id.as_deref(), Some("org_client_alpha"));
    assert_eq!(decoded.claims.roles, vec!["mcp:tenant-app".to_string()]);
    assert_eq!(decoded.claims.sub, "mcp:tenant-app");

    std::fs::remove_file(&catalog).ok();
}

fn admin_json(method: &str, uri: &str, body: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header(
            AUTHORIZATION,
            format!("Bearer {}", token_with_roles(&["admin"])),
        )
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

async fn json_body(res: axum::response::Response) -> serde_json::Value {
    let body = axum::body::to_bytes(res.into_body(), usize::MAX)
        .await
        .unwrap();
    serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null)
}

// @lat: [[deploy#Service tokens#Lifetime, list and revoke]]
#[tokio::test]
async fn service_tokens_can_be_long_lived_listed_and_revoked() {
    let dir = tempfile::tempdir().unwrap();
    let catalog = dir.path().join("services.json");
    let catalog = catalog.to_str().unwrap();
    let revocation = RevocationStore::new();
    let app = || build_app_with(catalog, Some(revocation.clone()));

    let admin = token_with_roles(&["admin"]);
    let res = app()
        .oneshot(multipart_install_request(
            Some(&admin),
            &tenant_package(),
            "{}",
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CREATED);

    // Longer than a year is refused before anything is signed.
    let res = app()
        .oneshot(admin_json(
            "POST",
            "/admin/apps/tenant-app/token",
            r#"{"ttl_seconds":40000000}"#,
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);

    let thirty_days = 30 * 24 * 60 * 60;
    let res = app()
        .oneshot(admin_json(
            "POST",
            "/admin/apps/tenant-app/token",
            &format!(r#"{{"ttl_seconds":{thirty_days},"label":"Cursor on laptop"}}"#),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let issued = json_body(res).await;
    let jti = issued["jti"].as_str().unwrap().to_string();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let expires_at = issued["expires_at"].as_u64().unwrap();
    assert!(expires_at >= now + thirty_days - 5 && expires_at <= now + thirty_days + 5);
    assert_eq!(issued["service"], "tenant-app");

    // The list has the metadata, never the token.
    let res = app()
        .oneshot(admin_json("GET", "/admin/apps/tenant-app/tokens", ""))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let list = json_body(res).await;
    assert_eq!(list.as_array().unwrap().len(), 1);
    assert_eq!(list[0]["jti"], jti.as_str());
    assert_eq!(list[0]["label"], "Cursor on laptop");
    assert!(list[0].get("token").is_none());
    assert!(
        !std::fs::read_to_string(dir.path().join("issued_tokens.json"))
            .unwrap()
            .contains(issued["token"].as_str().unwrap())
    );

    let revoke_uri = format!("/admin/apps/tenant-app/tokens/{jti}");
    let res = app()
        .oneshot(admin_json("DELETE", &revoke_uri, ""))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NO_CONTENT);
    assert!(revocation.is_revoked(&jti).await);

    let res = app()
        .oneshot(admin_json("GET", "/admin/apps/tenant-app/tokens", ""))
        .await
        .unwrap();
    assert_eq!(json_body(res).await, serde_json::json!([]));
    let res = app()
        .oneshot(admin_json("DELETE", &revoke_uri, ""))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
}

// @lat: [[deploy#Source builds#Live progress]]
#[tokio::test]
async fn build_status_reports_the_latest_build_and_cancel_needs_a_running_one() {
    let dir = tempfile::tempdir().unwrap();
    let catalog = dir.path().join("services.json");
    let catalog = catalog.to_str().unwrap();
    // One state for every request, as in the gateway, so builds are shared.
    let app = build_app(catalog);

    let res = app
        .clone()
        .oneshot(admin_json("GET", "/admin/apps/status-app/build", ""))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
    let res = app
        .clone()
        .oneshot(admin_json("DELETE", "/admin/apps/status-app/build", ""))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);

    // Not a Dockerfile, so docker (or its absence) fails it fast.
    let res = app
        .clone()
        .oneshot(admin_json(
            "POST",
            "/admin/apps/status-app/build",
            r#"{"source":"dockerfile","dockerfile":"NOT A DOCKERFILE"}"#,
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::UNPROCESSABLE_ENTITY);

    let res = app
        .clone()
        .oneshot(admin_json("GET", "/admin/apps/status-app/build", ""))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let status = json_body(res).await;
    assert_eq!(status["state"], "failed");
    assert!(status["step"].as_str().unwrap().starts_with("docker build"));
    assert!(
        status["log"]
            .as_array()
            .unwrap()
            .iter()
            .any(|l| l.as_str().unwrap().starts_with("$ docker build"))
    );
    let res = app
        .oneshot(admin_json("DELETE", "/admin/apps/status-app/build", ""))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
}

// @lat: [[deploy#App library#Install from the library]]
#[tokio::test]
async fn library_apps_are_listed_and_install_with_their_setup() {
    let dir = tempfile::tempdir().unwrap();
    let catalog = dir.path().join("services.json");
    let catalog = catalog.to_str().unwrap();
    let app = build_app(catalog);

    let res = app
        .clone()
        .oneshot(admin_json("GET", "/admin/library", ""))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let list = json_body(res).await;
    let lightpanda = list
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["id"] == "lightpanda-mcp")
        .expect("lightpanda-mcp is in the library");
    assert_eq!(lightpanda["interface"]["type"], "mcp");
    assert_eq!(lightpanda["images"][0], "lightpanda/browser");
    assert_eq!(lightpanda["port"], 9222);

    let res = app
        .clone()
        .oneshot(admin_json(
            "POST",
            "/admin/library/lightpanda-mcp/install",
            r#"{"name":"browser"}"#,
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CREATED);
    let saved: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(catalog).unwrap()).unwrap();
    let svc = &saved["services"]["browser"];
    assert_eq!(svc["container"]["image"], "lightpanda/browser:latest");
    assert_eq!(svc["container"]["command"][1], "mcp");
    assert_eq!(svc["local_upstream"], true);
    assert_eq!(svc["interface"]["path"], "/mcp");
    assert_eq!(svc["permissions"]["add"][1], "mcp:browser");

    let res = app
        .clone()
        .oneshot(admin_json(
            "POST",
            "/admin/library/no-such-app/install",
            "{}",
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
    let res = app
        .oneshot(admin_json(
            "POST",
            "/admin/library/lightpanda-mcp/install",
            r#"{"name":"Bad Name"}"#,
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn policy_patch_switches_a_service_to_per_org_permissions() {
    let catalog = temp_catalog_path("policy-patch");
    let admin = token_with_roles(&["admin"]);
    let app = build_app(&catalog);
    let res = app
        .oneshot(multipart_install_request(
            Some(&admin),
            &tenant_package(),
            "{}",
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CREATED);

    let app = build_app(&catalog);
    let req = Request::builder()
        .method("PATCH")
        .uri("/admin/apps/tenant-app")
        .header(AUTHORIZATION, format!("Bearer {admin}"))
        .header("content-type", "application/json")
        .body(Body::from(
            r#"{"tenant_permissions":{"org_client_alpha":{"read":["viewer"]},"org_client_beta":{"read":["analyst"]}}}"#,
        ))
        .unwrap();
    let res = app.oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    let saved = std::fs::read_to_string(&catalog).unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&saved).unwrap();
    let service = &parsed["services"]["tenant-app"];
    assert!(service.get("tenant").is_none());
    assert_eq!(
        service["tenant_permissions"]["org_client_beta"]["read"][0],
        "analyst"
    );
    assert!(service["tenant_permissions"]["org_client_alpha"]["add"].is_null());

    std::fs::remove_file(&catalog).ok();
}

fn build_request(token: &str, name: &str, body: &str) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri(format!("/admin/apps/{name}/build"))
        .header(AUTHORIZATION, format!("Bearer {token}"))
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

// @lat: [[deploy#Source builds#Input checks]]
#[tokio::test]
async fn build_endpoint_is_admin_only_and_rejects_unsafe_input_before_running_anything() {
    let app = build_app(&temp_catalog_path("build"));
    let admin = token_with_roles(&["admin"]);
    let git = r#"{"source":"git","url":"https://github.com/acme/api.git"}"#;

    let res = app
        .clone()
        .oneshot(build_request(&token_with_roles(&["analyst"]), "api", git))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN);

    for (name, body) in [
        ("Api", git),
        ("api", r#"{"source":"git","url":"file:///etc"}"#),
        (
            "api",
            r#"{"source":"git","url":"https://x/y.git","ref":"--upload-pack=x"}"#,
        ),
        ("api", r#"{"source":"dockerfile","dockerfile":""}"#),
        (
            "api",
            r#"{"source":"dockerfile","dockerfile":"FROM x","context_url":"ext::sh"}"#,
        ),
    ] {
        let res = app
            .clone()
            .oneshot(build_request(&admin, name, body))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST, "{name} {body}");
    }

    // An unknown source kind fails JSON parsing.
    let res = app
        .oneshot(build_request(&admin, "api", r#"{"source":"tarball"}"#))
        .await
        .unwrap();
    assert!(res.status().is_client_error());
}

// @lat: [[deploy#App library#Name conflicts and settings]]
#[tokio::test]
async fn taken_names_need_replace_and_settings_survive_upgrades() {
    let dir = tempfile::tempdir().unwrap();
    let catalog = dir.path().join("services.json");
    let catalog = catalog.to_str().unwrap();
    let app = build_app(catalog);
    let call =
        |method: &str, uri: &str, body: &str| app.clone().oneshot(admin_json(method, uri, body));
    let install = "/admin/library/lightpanda-mcp/install";

    let res = call("POST", install, r#"{"overrides":{"memory":"2Gi"}}"#)
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CREATED);

    // The name is taken: refused, naming what holds it.
    let res = call("POST", install, "{}").await.unwrap();
    assert_eq!(res.status(), StatusCode::CONFLICT);
    let message = String::from_utf8(
        axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(
        message.contains("the app library's lightpanda-mcp 1.0.0"),
        "{message}"
    );

    // Settings changed after install apply now and are reported.
    let res = call(
        "PATCH",
        "/admin/apps/lightpanda/settings",
        r#"{"cooldown_seconds":0,"permissions":{"add":["admin","research"]}}"#,
    )
    .await
    .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let status = json_body(res).await;
    assert_eq!(status["settings"]["memory"], "2048Mi");
    assert_eq!(status["settings"]["cooldown_seconds"], 0);
    assert_eq!(status["source"]["id"], "lightpanda-mcp");

    // Upgrading the same app keeps them all.
    let res = call("POST", install, r#"{"replace":true}"#).await.unwrap();
    assert_eq!(res.status(), StatusCode::CREATED);
    let res = call("GET", "/admin/apps/lightpanda", "").await.unwrap();
    let status = json_body(res).await;
    assert_eq!(status["settings"]["memory"], "2048Mi");
    assert_eq!(status["settings"]["cooldown_seconds"], 0);
    assert_eq!(
        status["settings"]["permissions"]["add"],
        serde_json::json!(["admin", "research"])
    );

    // Unknown or invalid settings are refused.
    let res = call(
        "PATCH",
        "/admin/apps/lightpanda/settings",
        r#"{"image":"x"}"#,
    )
    .await
    .unwrap();
    assert!(res.status().is_client_error());
    let res = call(
        "PATCH",
        "/admin/apps/lightpanda/settings",
        r#"{"memory":"lots"}"#,
    )
    .await
    .unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
}

// @lat: [[gateway#Service status#Reloads keep app states]]
// AppState::new starts the reaper, so it needs a Tokio runtime.
#[tokio::test(flavor = "multi_thread")]
async fn app_states_survive_concurrent_catalog_reloads() {
    use amoeba::apps::state::AppLifecycleState;
    use std::sync::Arc;

    let dir = tempfile::tempdir().unwrap();
    let catalog = dir.path().join("services.json");
    std::fs::write(&catalog, r#"{"version":1,"services":{}}"#).unwrap();
    let state = AppState::new(
        catalog.to_str().unwrap(),
        "/nonexistent/users.json",
        Arc::new(local_engine(JWT_SECRET)),
        None,
    );

    let reloader = {
        let state = state.clone();
        std::thread::spawn(move || {
            for _ in 0..2_000 {
                state.reload_catalog().unwrap();
            }
        })
    };
    let registered: Vec<_> = (0..300)
        .map(|i| {
            let name = format!("app-{i}");
            let app_state = Arc::new(AppLifecycleState::installed());
            state.set_app_state(&name, app_state.clone());
            (name, app_state)
        })
        .collect();
    reloader.join().unwrap();

    for (name, app_state) in registered {
        let stored = state.app_state(&name).expect("state kept");
        assert!(Arc::ptr_eq(&stored, &app_state), "{name} was replaced");
    }
}

fn plain_request(method: &str, uri: &str, token: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header(AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap()
}

// @lat: [[gateway#Personal tokens#Deploy tokens]]
#[tokio::test]
async fn a_deployer_manages_only_the_apps_it_deployed() {
    let catalog = temp_catalog_path("deployer");
    let app = build_app(&catalog);
    let admin = token_for("root", &["admin"]);
    let bob = token_for("bob", &["deployer"]);
    let eve = token_for("eve", &["deployer"]);
    let viewer = token_for("vic", &["viewer"]);
    let values = r#"{"secrets": {"TOKEN": "x"}, "replace": true}"#;
    let call = |req: Request<Body>| {
        let app = app.clone();
        async move { app.oneshot(req).await.unwrap().status() }
    };

    // Bob deploys his app; the admin deploys another.
    assert_eq!(
        call(multipart_install_request(
            Some(&bob),
            &package_named("bob-app"),
            values
        ))
        .await,
        StatusCode::CREATED
    );
    assert_eq!(
        call(multipart_install_request(
            Some(&admin),
            &package_named("ops-app"),
            values
        ))
        .await,
        StatusCode::CREATED
    );
    let deployed_by = |name: &str| {
        let text = std::fs::read_to_string(&catalog).unwrap();
        let doc: serde_json::Value = serde_json::from_str(&text).unwrap();
        doc["services"][name]["deployed_by"]
            .as_str()
            .map(String::from)
    };
    assert_eq!(deployed_by("bob-app").as_deref(), Some("bob"));
    assert_eq!(deployed_by("ops-app").as_deref(), Some("root"));

    // Bob sees and manages his own app only.
    let res = app
        .clone()
        .oneshot(plain_request("GET", "/admin/apps", &bob))
        .await
        .unwrap();
    assert_eq!(json_body(res).await["apps"], serde_json::json!(["bob-app"]));
    assert_eq!(
        call(plain_request("GET", "/admin/apps/bob-app", &bob)).await,
        StatusCode::OK
    );
    assert_eq!(
        call(plain_request("GET", "/admin/apps/ops-app", &bob)).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        call(plain_request("DELETE", "/admin/apps/ops-app", &bob)).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        call(plain_request("DELETE", "/admin/apps/bob-app", &eve)).await,
        StatusCode::FORBIDDEN
    );
    // Replacing someone else's app by installing over its name is refused.
    assert_eq!(
        call(multipart_install_request(
            Some(&bob),
            &package_named("ops-app"),
            values
        ))
        .await,
        StatusCode::FORBIDDEN
    );
    // Admin-only routes stay closed, even for his own app.
    assert_eq!(
        call(plain_request("GET", "/admin/apps/bob-app/tools", &bob)).await,
        StatusCode::FORBIDDEN
    );
    // Without admin or deployer, nothing.
    assert_eq!(
        call(plain_request("GET", "/admin/apps", &viewer)).await,
        StatusCode::FORBIDDEN
    );

    assert_eq!(
        call(plain_request("DELETE", "/admin/apps/bob-app", &bob)).await,
        StatusCode::NO_CONTENT
    );
    std::fs::remove_file(&catalog).ok();
}

// @lat: [[gateway#Personal tokens]]
#[tokio::test]
async fn service_tokens_are_marked_so_they_cannot_mint_personal_tokens() {
    let catalog = temp_catalog_path("service-kind");
    let app = build_app(&catalog);
    let admin = token_with_roles(&["admin"]);
    let res = app
        .clone()
        .oneshot(multipart_install_request(
            Some(&admin),
            &sample_package_zip(),
            r#"{"secrets": {"TOKEN": "x"}}"#,
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CREATED);
    let res = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/admin/apps/test-app/token")
                .header(AUTHORIZATION, format!("Bearer {admin}"))
                .header("content-type", "application/json")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    let token = json_body(res).await["token"].as_str().unwrap().to_string();
    let claims = amoeba::auth::jwt::local_engine(JWT_SECRET)
        .verify_token(&token)
        .await
        .unwrap();
    assert_eq!(claims.kind.as_deref(), Some("service"));
    assert!(!claims.is_sign_in());
    std::fs::remove_file(&catalog).ok();
}

// @lat: [[gateway#Personal tokens]]
#[tokio::test]
async fn a_use_token_keeps_admin_but_not_the_admin_api() {
    let catalog = temp_catalog_path("use-kind");
    let app = build_app(&catalog);
    let use_token = token_of_kind("root", &["admin", "deployer"], Some("use"));
    for (method, uri) in [("GET", "/admin/apps"), ("GET", "/admin/apps/x/tools")] {
        let res = app
            .clone()
            .oneshot(plain_request(method, uri, &use_token))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN, "{uri}");
    }
    let sign_in = token_for("root", &["admin"]);
    let res = app
        .oneshot(plain_request("GET", "/admin/apps", &sign_in))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    std::fs::remove_file(&catalog).ok();
}

fn put_request(uri: &str, token: &str, body: &str) -> Request<Body> {
    Request::builder()
        .method("PUT")
        .uri(uri)
        .header(AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::from(body.to_string()))
        .unwrap()
}

// @lat: [[gateway#Personal tokens#Deploy tokens#Deployers change their own app files]]
#[tokio::test]
async fn a_deployer_changes_files_only_on_its_own_apps() {
    let catalog = temp_catalog_path("deployer-files");
    let app = build_app(&catalog);
    let admin = token_for("root", &["admin"]);
    let bob = token_for("bob", &["deployer"]);
    let eve = token_for("eve", &["deployer"]);
    let viewer = token_for("vic", &["viewer"]);
    let pid = std::process::id();
    let mine = format!("bob-scripts-{pid}");
    let theirs = format!("ops-scripts-{pid}");
    let call = |req: Request<Body>| {
        let app = app.clone();
        async move { app.oneshot(req).await.unwrap() }
    };
    for (token, name) in [(&bob, &mine), (&admin, &theirs)] {
        let res = call(multipart_install_request(
            Some(token),
            &package_with_files(name),
            "{}",
        ))
        .await;
        assert_eq!(res.status(), StatusCode::CREATED, "{name}");
    }

    // Bob reads, changes and audits the files of the app he deployed.
    let files = format!("/admin/apps/{mine}/files");
    let file = format!("{files}/scripts/run.js");
    assert_eq!(
        call(plain_request("GET", &files, &bob)).await.status(),
        StatusCode::OK
    );
    let res = call(put_request(&file, &bob, "console.log('v2')")).await;
    assert!(res.status().is_success(), "{}", res.status());
    let res = call(plain_request("GET", &file, &bob)).await;
    let body = axum::body::to_bytes(res.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(&body[..], b"console.log('v2')");
    let history = json_body(
        call(plain_request(
            "GET",
            &format!("/admin/apps/{mine}/file-history"),
            &bob,
        ))
        .await,
    )
    .await;
    let text = history.to_string();
    assert!(
        text.contains("\"bob\""),
        "the change is recorded as bob's: {text}"
    );

    // Someone else's app: no reading, writing, deleting or history.
    let other = format!("/admin/apps/{theirs}/files/scripts/run.js");
    for req in [
        plain_request("GET", &format!("/admin/apps/{theirs}/files"), &bob),
        plain_request("GET", &other, &bob),
        put_request(&other, &bob, "pwned"),
        plain_request("DELETE", &other, &bob),
        plain_request("GET", &format!("/admin/apps/{theirs}/file-history"), &bob),
        put_request(&file, &eve, "pwned"),
        put_request(&file, &viewer, "pwned"),
    ] {
        let uri = req.uri().to_string();
        let method = req.method().to_string();
        assert_eq!(
            call(req).await.status(),
            StatusCode::FORBIDDEN,
            "{method} {uri}"
        );
    }
    // A use token keeps the deployer role but never opens the admin API.
    let use_token = token_of_kind("bob", &["deployer"], Some("use"));
    assert_eq!(
        call(put_request(&file, &use_token, "pwned")).await.status(),
        StatusCode::FORBIDDEN
    );
    // Admins still reach every app's files.
    assert!(
        call(put_request(&other, &admin, "console.log('ops')"))
            .await
            .status()
            .is_success()
    );

    for (token, name) in [(&bob, &mine), (&admin, &theirs)] {
        call(plain_request(
            "DELETE",
            &format!("/admin/apps/{name}"),
            token,
        ))
        .await;
    }
    std::fs::remove_file(&catalog).ok();
}

// @lat: [[gateway#Request records#Issuing a trusted token]]
#[tokio::test]
async fn only_an_admin_issues_a_token_that_sets_request_ids() {
    // Its own folder: the issued-token list is kept next to the catalog.
    let dir = tempfile::tempdir().unwrap();
    let catalog = dir.path().join("services.json");
    let catalog = catalog.to_str().unwrap();
    let app = build_app(catalog);
    let admin = token_for("root", &["admin"]);
    let bob = token_for("bob", &["deployer"]);
    let res = app
        .clone()
        .oneshot(multipart_install_request(
            Some(&bob),
            &package_named("bob-app"),
            r#"{"secrets": {"TOKEN": "x"}}"#,
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CREATED);
    let issue = |bearer: &str, body: &str| {
        Request::builder()
            .method("POST")
            .uri("/admin/apps/bob-app/token")
            .header(AUTHORIZATION, format!("Bearer {bearer}"))
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap()
    };
    let engine = local_engine(JWT_SECRET);

    // The deployer still gets an ordinary token for its own app...
    let res = app.clone().oneshot(issue(&bob, "{}")).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let plain = json_body(res).await;
    assert!(plain.get("request_id_authority").is_none());
    let claims = engine
        .verify_token(plain["token"].as_str().unwrap())
        .await
        .unwrap();
    assert!(!claims.may_set_request_id());

    // ...but not one that sets request IDs.
    let res = app
        .clone()
        .oneshot(issue(&bob, r#"{"request_id_authority":true}"#))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN);

    // An admin can, and the token carries the signed claim.
    let res = app
        .clone()
        .oneshot(issue(
            &admin,
            r#"{"request_id_authority":true,"label":"Workflow Service"}"#,
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let trusted = json_body(res).await;
    assert_eq!(trusted["request_id_authority"], true);
    let claims = engine
        .verify_token(trusted["token"].as_str().unwrap())
        .await
        .unwrap();
    assert!(claims.may_set_request_id());
    assert_eq!(claims.kind.as_deref(), Some("service"));

    // The label alone grants nothing: "Workflow Service" without the flag is ordinary.
    let res = app
        .clone()
        .oneshot(issue(&admin, r#"{"label":"Workflow Service"}"#))
        .await
        .unwrap();
    let labelled = json_body(res).await;
    let claims = engine
        .verify_token(labelled["token"].as_str().unwrap())
        .await
        .unwrap();
    assert!(!claims.may_set_request_id());

    // The admin's token list shows which token holds the authority.
    let res = app
        .clone()
        .oneshot(plain_request("GET", "/admin/apps/bob-app/tokens", &admin))
        .await
        .unwrap();
    let list = json_body(res).await;
    let marked: Vec<_> = list
        .as_array()
        .unwrap()
        .iter()
        .filter(|t| t["request_id_authority"] == true)
        .map(|t| t["jti"].clone())
        .collect();
    assert_eq!(marked, [trusted["jti"].clone()]);
}

/// An installed service whose catalog is a bundled OpenAPI spec.
fn openapi_package(name: &str, permissions: &str, spec: &serde_json::Value) -> Vec<u8> {
    let catalog = serde_json::json!({"source":"openapi","spec":spec});
    let manifest = format!(
        "api_version: v1\nname: {name}\nversion: 1.0.0\ndescription: Test app\napp:\n  type: image\n  image: hello-world:latest\nplacement:\n  port: 8080\n  cooldown_seconds: 60\n{permissions}schema:\n  secrets:\n    TOKEN:\n      description: API token\n      required: true\ncatalog: {catalog}\n"
    );
    let mut buf = Vec::new();
    {
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(&mut buf));
        let options: zip::write::FileOptions<()> = zip::write::FileOptions::default();
        zip.start_file("amoeba.yaml", options).unwrap();
        zip.write_all(manifest.as_bytes()).unwrap();
        zip.finish().unwrap();
    }
    buf
}

/// A gateway with one catalog file, driven through the admin API.
struct CatalogEnv {
    app: Router,
    file: std::path::PathBuf,
    admin: String,
    _dir: tempfile::TempDir,
}

impl CatalogEnv {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("services.json");
        std::fs::write(&file, r#"{"version":1,"services":{},"machines":{}}"#).unwrap();
        let app = build_app(file.to_str().unwrap());
        CatalogEnv {
            app,
            file,
            admin: token_with_roles(&["admin"]),
            _dir: dir,
        }
    }

    async fn install(&self, package: Vec<u8>) {
        let response = self
            .app
            .clone()
            .oneshot(multipart_install_request(
                Some(&self.admin),
                &package,
                r#"{"secrets":{"TOKEN":"synthetic"}}"#,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
    }

    async fn send(&self, request: Request<Body>) -> (StatusCode, serde_json::Value) {
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        let body = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| serde_json::Value::String(String::from_utf8_lossy(&bytes).into()));
        (status, body)
    }

    async fn catalog(&self, name: &str) -> serde_json::Value {
        let (status, body) = self
            .send(
                Request::get(format!("/admin/services/{name}/catalog"))
                    .header(AUTHORIZATION, format!("Bearer {}", self.admin))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }

    async fn save(&self, name: &str, grants: serde_json::Value) -> (StatusCode, serde_json::Value) {
        self.send(
            Request::patch(format!("/admin/services/{name}/catalog"))
                .header(AUTHORIZATION, format!("Bearer {}", self.admin))
                .header("content-type", "application/json")
                .body(Body::from(grants.to_string()))
                .unwrap(),
        )
        .await
    }

    fn bytes(&self) -> Vec<u8> {
        std::fs::read(&self.file).unwrap()
    }

    fn service(&self, name: &str) -> amoeba::config::schema::ServiceConfig {
        amoeba::config::watcher::load_catalog(self.file.to_str().unwrap())
            .unwrap()
            .services
            .remove(name)
            .unwrap()
    }
}

/// The action listed for `path` in a catalog response, with its resource id.
fn suggested(catalog: &serde_json::Value, path: &str) -> (serde_json::Value, serde_json::Value) {
    catalog["resources"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|r| {
            r["actions"]
                .as_array()
                .unwrap()
                .iter()
                .map(move |a| (r["id"].clone(), a.clone()))
        })
        .find(|(_, a)| a["match"]["path"] == path)
        .unwrap_or_else(|| panic!("no suggestion for {path}"))
}

fn grant_of(
    resource: &serde_json::Value,
    action: &serde_json::Value,
    roles: &[&str],
) -> serde_json::Value {
    serde_json::json!([{"resource":resource,"action":action,"expected_roles":[],"roles":roles}])
}

/// What the proxy decides for a writer (proxy.rs resolves, then authorizes).
async fn writer_may(
    service: &amoeba::config::schema::ServiceConfig,
    method: &str,
    path: &str,
) -> (String, bool) {
    let claims = local_engine(JWT_SECRET)
        .verify_token(&token_with_roles(&["writer"]))
        .await
        .unwrap();
    let op = amoeba::routing::operation::resolve_operation(service, method, path)
        .expect("resolves")
        .into_owned();
    let allowed = amoeba::routing::operation::authorize(service, &claims, &op).is_ok();
    (op, allowed)
}

// @lat: [[access-catalog#Console flow#Editing access#Refused suggestions]]
#[tokio::test]
async fn conflicting_operation_names_are_refused_and_change_nothing() {
    use serde_json::json;
    let env = CatalogEnv::new();
    // `/inventory` claims the name OpenAPI derives for `/books`.
    let spec = json!({"openapi":"3.1.0","paths":{
        "/books":{"get":{"summary":"List books"}},
        "/inventory":{"get":{"operationId":"openapi.get.books"}},
        "/authors":{"get":{"operationId":"authors.list"}}}});
    env.install(openapi_package(
        "dup",
        "permissions:\n  read: [admin]\n",
        &spec,
    ))
    .await;
    let catalog = env.catalog("dup").await;
    let invalid = catalog["invalid"].as_array().unwrap();
    assert_eq!(invalid.len(), 2, "{invalid:?}");
    for (item, path, other) in [
        (&invalid[0], "books", "GET inventory"),
        (&invalid[1], "inventory", "GET books"),
    ] {
        assert_eq!(item["operation"], "openapi.get.books");
        assert_eq!(item["methods"], json!(["GET"]));
        assert_eq!(item["path"], path);
        assert!(item["reason"].as_str().unwrap().contains(other), "{item}");
    }

    // Neither conflicting suggestion can be saved, alone or together, by a
    // direct API call; the file and enforcement stay as they were.
    let before = env.bytes();
    let (books_res, books) = suggested(&catalog, "books");
    let (inv_res, inventory) = suggested(&catalog, "inventory");
    for edit in [
        grant_of(&books_res, &books, &["writer"]),
        grant_of(&inv_res, &inventory, &["writer"]),
        json!([
            grant_of(&books_res, &books, &["writer"])[0],
            grant_of(&inv_res, &inventory, &["writer"])[0]
        ]),
    ] {
        let (status, body) = env.save("dup", edit).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(
            body.as_str().unwrap().contains("cannot be granted"),
            "{body}"
        );
    }
    assert_eq!(env.bytes(), before);
    let service = env.service("dup");
    assert_eq!(
        writer_may(&service, "GET", "books").await,
        ("read".into(), false)
    );
    assert_eq!(
        writer_may(&service, "GET", "inventory").await,
        ("read".into(), false)
    );

    // An unrelated suggestion stays usable.
    let (authors_res, authors) = suggested(&catalog, "authors");
    let (status, body) = env
        .save("dup", grant_of(&authors_res, &authors, &["writer"]))
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let service = env.service("dup");
    assert_eq!(
        writer_may(&service, "GET", "authors").await,
        ("authors.list".into(), true)
    );
    assert_eq!(
        writer_may(&service, "GET", "inventory").await,
        ("read".into(), false)
    );

    // Shared operations without a matcher, or with the same matcher, stay valid.
    env.install(package_with_catalog(
        "shared",
        r#"
catalog:
  source: static
  resources:
    - id: books
      label: Books
      actions:
        - {id: list, operation: books.read, kind: read}
        - {id: write, operation: books.write, kind: update, match: {path: "books/{id}", methods: [POST]}}
    - id: stock
      label: Stock
      actions:
        - {id: list, operation: books.read, kind: read}
        - {id: write, operation: books.write, kind: update, match: {path: "/books/{id}/", methods: [post]}}
"#,
    ))
    .await;
    assert_eq!(env.catalog("shared").await["invalid"], json!([]));
}

// @lat: [[access-catalog#Sources#OpenAPI source]]
#[tokio::test]
async fn reserved_operation_ids_are_reported_and_cannot_be_saved() {
    use serde_json::json;
    let env = CatalogEnv::new();
    let spec = json!({"openapi":"3.1.0","paths":{
        "/r":{"get":{"operationId":"read"}},
        "/a":{"post":{"operationId":"add"}},
        "/u":{"put":{"operationId":"update"}},
        "/d":{"delete":{"operationId":"delete"}},
        "/ok":{"get":{"summary":"No operationId: generated name"}}}});
    env.install(openapi_package(
        "res",
        "permissions:\n  read: [admin]\n",
        &spec,
    ))
    .await;
    let catalog = env.catalog("res").await;
    let mut invalid: Vec<(String, String, String)> = catalog["invalid"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| {
            assert!(
                item["reason"].as_str().unwrap().contains("reserved"),
                "{item}"
            );
            (
                item["operation"].as_str().unwrap().into(),
                item["methods"][0].as_str().unwrap().into(),
                item["path"].as_str().unwrap().into(),
            )
        })
        .collect();
    invalid.sort();
    assert_eq!(
        invalid,
        [
            ("add", "POST", "a"),
            ("delete", "DELETE", "d"),
            ("read", "GET", "r"),
            ("update", "PUT", "u")
        ]
        .map(|(o, m, p)| (o.to_string(), m.to_string(), p.to_string()))
    );

    let before = env.bytes();
    for path in ["r", "a", "u", "d"] {
        let (resource, action) = suggested(&catalog, path);
        let (status, body) = env
            .save("res", grant_of(&resource, &action, &["writer"]))
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    }
    // A custom action may not take a reserved name either; the message says
    // which operation, method and path, and why.
    let (status, body) = env
        .save(
            "res",
            json!([{"action":{"id":"custom","operation":"read","kind":"other",
                "match":{"path":"r","methods":["GET"]}},"expected_roles":["admin"],"roles":["writer"]}]),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let message = body.as_str().unwrap();
    assert!(message.contains("'read' (GET r) is reserved"), "{message}");
    assert_eq!(env.bytes(), before);

    // A missing operationId keeps its generated, unambiguous name.
    let (resource, action) = suggested(&catalog, "ok");
    assert_eq!(action["operation"], "openapi.get.ok");
    let (status, body) = env
        .save("res", grant_of(&resource, &action, &["writer"]))
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    assert_eq!(
        writer_may(&env.service("res"), "GET", "ok").await,
        ("openapi.get.ok".into(), true)
    );
}

// @lat: [[access-catalog#Principle: the catalog only suggests]]
#[tokio::test]
async fn upstream_operation_id_changes_never_rewrite_saved_policy() {
    use serde_json::json;
    let env = CatalogEnv::new();
    let spec = json!({"openapi":"3.1.0","paths":{"/books":{"get":{"operationId":"books.list"}}}});
    env.install(openapi_package(
        "up",
        "permissions:\n  read: [admin]\n",
        &spec,
    ))
    .await;
    let catalog = env.catalog("up").await;
    let (resource, action) = suggested(&catalog, "books");
    let (status, body) = env
        .save("up", grant_of(&resource, &action, &["writer"]))
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let saved = env.service("up");
    let policy = |s: &amoeba::config::schema::ServiceConfig| {
        (
            serde_json::to_value(&s.operation_rules).unwrap(),
            s.permissions.clone(),
        )
    };
    assert_eq!(
        writer_may(&saved, "GET", "books").await,
        ("books.list".into(), true)
    );

    // The upstream renames, then drops, the operationId. Only the suggestion changes.
    for (changed, suggested_now) in [
        (json!({"get":{"operationId":"books.index"}}), "books.index"),
        (json!({"get":{"summary":"no id"}}), "openapi.get.books"),
    ] {
        let mut file: serde_json::Value = serde_json::from_slice(&env.bytes()).unwrap();
        file["services"]["up"]["catalog"]["spec"]["paths"]["/books"] = changed;
        std::fs::write(&env.file, serde_json::to_vec_pretty(&file).unwrap()).unwrap();
        let service = env.service("up");
        assert_eq!(policy(&service), policy(&saved));
        assert_eq!(
            writer_may(&service, "GET", "books").await,
            ("books.list".into(), true)
        );
        let (status, preview) = env
            .send(
                Request::post("/admin/services/catalog/preview")
                    .header(AUTHORIZATION, format!("Bearer {}", env.admin))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({"source":{"source":"openapi","spec":file["services"]["up"]["catalog"]["spec"]}}).to_string(),
                    ))
                    .unwrap(),
            )
            .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            preview["resources"][0]["actions"][0]["operation"],
            suggested_now
        );
        assert_eq!(preview["invalid"], json!([]));
    }
}

impl CatalogEnv {
    async fn approve(&self, name: &str, review: &str) -> (StatusCode, serde_json::Value) {
        self.send(
            Request::post(format!("/admin/apps/{name}/tools/approve"))
                .header(AUTHORIZATION, format!("Bearer {}", self.admin))
                .header("x-amoeba-catalog-review", review)
                .body(Body::empty())
                .unwrap(),
        )
        .await
    }

    /// Rewrites the bundled spec on disk, then waits until the gateway serves a
    /// different tool revision than `old`.
    async fn change_spec(&self, name: &str, spec: serde_json::Value, old: &str) -> String {
        let mut file: serde_json::Value = serde_json::from_slice(&self.bytes()).unwrap();
        file["services"][name]["catalog"]["spec"] = spec;
        std::fs::write(&self.file, serde_json::to_vec_pretty(&file).unwrap()).unwrap();
        for _ in 0..200 {
            let review = self.catalog(name).await["mcp_review"]
                .as_str()
                .unwrap()
                .to_string();
            if review != old {
                return review;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("the gateway never reloaded the changed spec");
    }
}

/// `/inventory` collides with the generated name of `/books`; `/authors` is valid.
fn mixed_spec(inventory_id: &str, authors_summary: &str) -> serde_json::Value {
    serde_json::json!({"openapi":"3.1.0","paths":{
        "/books":{"get":{"summary":"List books"}},
        "/inventory":{"get":{"operationId":inventory_id,"summary":"List stock"}},
        "/authors":{"get":{"operationId":"authors.list","summary":authors_summary}}}})
}

// @lat: [[access-catalog#Tools from the catalog#Naming and listing]]
#[tokio::test]
async fn tool_approval_uses_the_same_eligible_definitions_as_the_catalog_read() {
    use serde_json::json;
    let env = CatalogEnv::new();
    env.install(openapi_package(
        "mix",
        "permissions:\n  read: [admin]\n",
        &mixed_spec("openapi.get.books", "List authors"),
    ))
    .await;
    let catalog = env.catalog("mix").await;
    assert_eq!(catalog["invalid"].as_array().unwrap().len(), 2);
    let first = catalog["mcp_review"].as_str().unwrap().to_string();

    // The revision shown with the catalog approves exactly its eligible tools.
    let (status, body) = env.approve("mix", &first).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["approved"].as_array().unwrap().len(), 1, "{body}");
    assert!(
        body["approved"][0].as_str().unwrap().contains("authors"),
        "{body}"
    );
    let pins = env.service("mix").tools.unwrap();
    assert_eq!(pins.approved.len(), 1);

    // A valid definition changes after the read: the old revision is stale.
    let second = env
        .change_spec(
            "mix",
            mixed_spec("openapi.get.books", "Authors, renamed"),
            &first,
        )
        .await;
    let (status, body) = env.approve("mix", &first).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(env.service("mix").tools.unwrap(), pins);

    // An invalid suggestion becomes eligible: a new revision, the old one is
    // refused, and only a fresh approval publishes the new tools.
    let third = env
        .change_spec(
            "mix",
            mixed_spec("inventory.list", "Authors, renamed"),
            &second,
        )
        .await;
    let catalog = env.catalog("mix").await;
    assert_eq!(catalog["invalid"], json!([]));
    let (status, body) = env.approve("mix", &second).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(env.service("mix").tools.unwrap(), pins);
    let (status, body) = env.approve("mix", &third).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["approved"].as_array().unwrap().len(), 3, "{body}");
}

// @lat: [[access-catalog#Console flow#Editing access]]
#[tokio::test]
async fn an_existing_permission_stays_revocable_next_to_a_refused_suggestion() {
    use serde_json::json;
    let env = CatalogEnv::new();
    let spec = json!({"openapi":"3.1.0","paths":{"/r":{"get":{"operationId":"read"}}}});
    env.install(openapi_package(
        "keep",
        "permissions:\n  read: [admin, writer]\n",
        &spec,
    ))
    .await;
    assert_eq!(env.catalog("keep").await["invalid"][0]["operation"], "read");
    // The grid's "Existing access" row: no resource, no matcher.
    let (status, body) = env
        .save(
            "keep",
            json!([{"action":{"id":"read","operation":"read","kind":"other"},
                "expected_roles":["admin","writer"],"roles":["admin"]}]),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let service = env.service("keep");
    assert_eq!(service.permissions["read"], ["admin"]);
    assert!(service.operation_rules.iter().flatten().next().is_none());
    assert_eq!(
        writer_may(&service, "GET", "r").await,
        ("read".into(), false)
    );
}
