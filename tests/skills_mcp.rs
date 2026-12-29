//! The MCP Skills extension (SEP-2640) end to end through the gateway
//! router: a synthetic skill library that answers like amoeba-skills, the
//! real Access Catalog grant and approval pathway, then `/mcp/hub` and
//! `/mcp` as a Skills-capable client sees them.

use amoeba::apps::state::AppLifecycleState;
use amoeba::auth::jwt::local_engine;
use amoeba::auth::middleware::{require_admin_role, unified_auth_middleware};
use amoeba::lifecycle::container::ServiceRuntimeState;
use amoeba::metering::request_log::request_record;
use amoeba::routing::apps_admin::{
    approve_app_tools, get_access_catalog, update_access_catalog_grants,
};
use amoeba::routing::hub;
use amoeba::routing::installed_mcp::mcp_handler;
use amoeba::routing::ledger_routes::activity_requests;
use amoeba::routing::proxy::{proxy_handler, proxy_handler_root};
use amoeba::routing::skills_mcp::EXTENSION;
use amoeba::state::AppState;
use axum::{
    Json, Router,
    extract::{Path, Query},
    http::StatusCode,
    middleware,
    response::IntoResponse,
    routing::{any, get, post},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::TcpListener;

const SECRET: &str = "test-skills-mcp-secret";
const SERVICE: &str = "amoeba-skills";

type Library = Arc<Mutex<BTreeMap<String, BTreeMap<String, String>>>>;

fn skill_md(name: &str, description: &str, body: &str) -> String {
    format!(
        "---\nname: {name}\ndescription: {description}\nmetadata:\n  triggers: \"tutup buku\"\n---\n{body}\n"
    )
}

fn digest(content: &str) -> String {
    let hex: String = Sha256::digest(content.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    format!("sha256:{hex}")
}

/// Answers like amoeba-skills: the access catalog, reads and manifests.
async fn library() -> (u16, Library) {
    let skills: Library = Arc::new(Mutex::new(BTreeMap::from([
        (
            "alpha".to_string(),
            BTreeMap::from([
                (
                    "SKILL.md".to_string(),
                    skill_md("alpha", "Close the month", "Read references/checklist.md."),
                ),
                (
                    "references/checklist.md".to_string(),
                    "1. Reconcile".to_string(),
                ),
                ("templates/memo.md".to_string(), "Dear team".to_string()),
            ]),
        ),
        (
            "beta".to_string(),
            BTreeMap::from([(
                "SKILL.md".to_string(),
                skill_md("beta", "Secret ops runbook", "Restart things."),
            )]),
        ),
    ])));
    let (catalog_lib, read_lib, manifest_lib) = (skills.clone(), skills.clone(), skills.clone());
    let app = Router::new()
        .route(
            "/access-catalog",
            get(move || {
                let names: Vec<String> = catalog_lib.lock().unwrap().keys().cloned().collect();
                async move {
                    let resources: Vec<Value> = names
                        .iter()
                        .map(|name| {
                            json!({"id": name, "label": name, "actions": [{
                                "id": "read", "operation": format!("skill.{name}.read"), "kind": "read",
                                "description": format!("Read the {name} skill"),
                                "match": {"path": format!("skills/{name}"), "methods": ["GET"]},
                                "input": {"type": "object", "properties": {"file": {"type": "string"}, "version": {"type": "string"}}, "additionalProperties": false}
                            }]})
                        })
                        .collect();
                    Json(json!({"resources": resources}))
                }
            }),
        )
        .route(
            "/skills/:name",
            get(
                move |Path(name): Path<String>, Query(q): Query<HashMap<String, String>>| {
                    let files = read_lib.lock().unwrap().get(&name).cloned();
                    async move {
                        let Some(files) = files else {
                            return StatusCode::NOT_FOUND.into_response();
                        };
                        let path = q.get("file").cloned().unwrap_or("SKILL.md".into());
                        match files.get(&path) {
                            Some(content) => Json(json!({
                                "name": name, "version": "v-test", "path": path, "content": content
                            }))
                            .into_response(),
                            None => StatusCode::NOT_FOUND.into_response(),
                        }
                    }
                },
            ),
        )
        .route(
            "/skills/:name/manifest",
            get(move |Path(name): Path<String>| {
                let files = manifest_lib.lock().unwrap().get(&name).cloned();
                async move {
                    let Some(files) = files else {
                        return StatusCode::NOT_FOUND.into_response();
                    };
                    let skill_md = &files["SKILL.md"];
                    let yaml = skill_md
                        .strip_prefix("---\n")
                        .and_then(|r| r.split_once("\n---"))
                        .map(|(f, _)| f)
                        .unwrap();
                    let frontmatter: Value = serde_yaml::from_str(yaml).unwrap();
                    let list: Vec<Value> = files
                        .iter()
                        .map(|(path, content)| {
                            json!({"path": path, "size": content.len(), "digest": digest(content)})
                        })
                        .collect();
                    Json(json!({"name": name, "version": "v-test", "latest": true,
                        "frontmatter": frontmatter, "files": list}))
                    .into_response()
                }
            }),
        );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (port, skills)
}

struct Gateway {
    port: u16,
    skills: Library,
    dir: tempfile::TempDir,
}

async fn spawn() -> Gateway {
    spawn_with(false).await
}

async fn spawn_with(ledger: bool) -> Gateway {
    let (upstream, skills) = library().await;
    let dir = tempfile::tempdir().unwrap();
    let catalog = dir.path().join("services.json");
    std::fs::write(
        &catalog,
        json!({
            "version": 1,
            "machines": {"local": {"type":"vm","drivers":["docker"],"resources":{}}},
            "services": {
                SERVICE: {
                    "placement": {"type":"vm","ip":"127.0.0.1","port":upstream,"cooldown_seconds":null},
                    "container": {"image":"not-started-in-this-test"},
                    // As in examples/app-packages/amoeba-skills/amoeba.yaml.
                    "operation_rules": [
                        {"operation":"catalog.read","match_type":"path","path":"access-catalog","values":["GET"]},
                        {"operation":"skill.{name}.read","match_type":"path","path":"skills/{name}","values":["GET"]},
                        {"operation":"skill.{name}.read","match_type":"path","path":"skills/{name}/manifest","values":["GET"]}
                    ],
                    "permissions": {"catalog.read": ["admin"]},
                    "catalog": {"source":"endpoint","path":"/access-catalog"}
                }
            }
        })
        .to_string(),
    )
    .unwrap();
    if let Err(e) = amoeba::config::watcher::load_catalog(catalog.to_str().unwrap()) {
        panic!("fixture catalog does not load: {e}");
    }
    let state = AppState::new(
        catalog.to_str().unwrap(),
        "/nonexistent/users.json",
        Arc::new(local_engine(SECRET)),
        None,
    );
    if ledger {
        let settings = amoeba::ledger::LedgerSettings {
            path: dir
                .path()
                .join("ledger.sqlite")
                .to_str()
                .unwrap()
                .to_string(),
            environment: "test-isolated".into(),
            data_class: "synthetic_test".into(),
            queue_capacity: 64,
            durable_wait_ms: 2000,
            idle_gap_ms: 1_800_000,
            allow_test_clock: false,
            allow_test_hooks: false,
            test_writer_delay_ms: 0,
        };
        assert!(
            state
                .ledger
                .set(amoeba::ledger::Ledger::open(settings).unwrap())
                .is_ok()
        );
    }
    state.set_app_state(SERVICE, Arc::new(AppLifecycleState::ready()));
    let runtime = Arc::new(ServiceRuntimeState::new());
    runtime.touch();
    runtime.mark_running();
    state
        .runtime_states
        .store(Arc::new([(SERVICE.into(), runtime)].into()));
    let admin = Router::new()
        .route(
            "/services/:name/catalog",
            get(get_access_catalog).patch(update_access_catalog_grants),
        )
        .route("/apps/:name/tools/approve", post(approve_app_tools))
        .route("/activity/requests", get(activity_requests))
        .route_layer(middleware::from_fn(require_admin_role))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            unified_auth_middleware,
        ));
    let app = Router::new()
        .route("/mcp", post(mcp_handler))
        .route(hub::HUB_PATH, post(hub::handle))
        .route("/v1/:service_name/", any(proxy_handler_root))
        .route("/v1/:service_name/*subpath", any(proxy_handler))
        .nest("/admin", admin)
        .with_state(state.clone())
        .layer(middleware::from_fn_with_state(
            state.clone(),
            request_record,
        ));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Gateway { port, skills, dir }
}

fn token(sub: &str, roles: &[&str]) -> String {
    org_token(sub, None, roles)
}

fn org_token(sub: &str, org: Option<&str>, roles: &[&str]) -> String {
    local_engine(SECRET)
        .issue_token(
            sub,
            org,
            &roles.iter().map(|r| r.to_string()).collect::<Vec<_>>(),
            Duration::from_secs(600),
        )
        .unwrap()
}

impl Gateway {
    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }

    async fn rpc(&self, path: &str, bearer: &str, method: &str, params: Value) -> Value {
        let res = reqwest::Client::new()
            .post(self.url(path))
            .bearer_auth(bearer)
            .json(&json!({"jsonrpc":"2.0","id":1,"method":method,"params":params}))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK, "{path} {method}");
        res.json().await.unwrap()
    }

    async fn result(&self, path: &str, bearer: &str, method: &str, params: Value) -> Value {
        let reply = self.rpc(path, bearer, method, params).await;
        assert!(reply.get("error").is_none(), "{method}: {reply}");
        reply["result"].clone()
    }

    async fn error(&self, path: &str, bearer: &str, method: &str, params: Value) -> Value {
        let reply = self.rpc(path, bearer, method, params).await;
        assert!(reply.get("result").is_none(), "{method}: {reply}");
        reply["error"].clone()
    }

    /// Reads the catalog (filling the tool index), grants each skill's read
    /// action to the given roles, and approves the tools.
    async fn grant_and_approve(&self, grants: &[(&str, &[&str])]) {
        let admin = token("root", &["admin"]);
        let client = reqwest::Client::new();
        let catalog: Value = client
            .get(self.url(&format!("/admin/services/{SERVICE}/catalog")))
            .bearer_auth(&admin)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let resources = catalog["resources"].as_array().expect("catalog resources");
        let mut changes = Vec::new();
        for (skill, roles) in grants {
            let resource = resources
                .iter()
                .find(|r| r["id"] == *skill)
                .unwrap_or_else(|| panic!("no resource {skill}: {catalog}"));
            changes.push(json!({"resource": skill, "action": resource["actions"][0],
                "expected_roles": [], "roles": roles}));
        }
        let res = client
            .patch(self.url(&format!("/admin/services/{SERVICE}/catalog")))
            .bearer_auth(&admin)
            .json(&changes)
            .send()
            .await
            .unwrap();
        assert_eq!(
            res.status(),
            StatusCode::NO_CONTENT,
            "{}",
            res.text().await.unwrap()
        );
        let revision = catalog["mcp_review"].as_str().unwrap_or_default();
        let res = client
            .post(self.url(&format!("/admin/apps/{SERVICE}/tools/approve")))
            .bearer_auth(&admin)
            .header("x-amoeba-catalog-review", revision)
            .send()
            .await
            .unwrap();
        assert_eq!(
            res.status(),
            StatusCode::OK,
            "{}",
            res.text().await.unwrap()
        );
    }
}

// @lat: [[skills#Skills over MCP#Listing follows the grant]]
#[tokio::test]
async fn skills_are_listed_read_and_verified_per_grant() {
    let gw = spawn().await;
    let finance = token("ana", &["finance"]);
    let ops = token("oki", &["ops"]);
    let nobody = token("nia", &["visitor"]);

    // No library in the tool index yet: no extension, no skills methods.
    let init = gw
        .result(
            hub::HUB_PATH,
            &finance,
            "initialize",
            json!({"protocolVersion":"2025-11-25","capabilities":{}}),
        )
        .await;
    assert!(init["capabilities"].get("extensions").is_none(), "{init}");
    let err = gw
        .error(hub::HUB_PATH, &finance, "skills/list", json!({}))
        .await;
    assert_eq!(err["code"], -32601);

    gw.grant_and_approve(&[("alpha", &["finance"]), ("beta", &["ops"])])
        .await;

    for path in [hub::HUB_PATH, "/mcp"] {
        let init = gw
            .result(
                path,
                &finance,
                "initialize",
                json!({"protocolVersion":"2025-11-25","capabilities":{}}),
            )
            .await;
        assert_eq!(
            init["capabilities"]["extensions"][EXTENSION]["directoryRead"], true,
            "{path}: {init}"
        );
        assert!(init["capabilities"]["resources"].is_object(), "{path}");
        assert!(
            init["instructions"]
                .as_str()
                .unwrap()
                .contains("skills/list"),
            "{path}"
        );

        // Only the granted skill, as a complete SEP-2640 entry.
        let listed = gw.result(path, &finance, "skills/list", json!({})).await;
        let skills = listed["skills"].as_array().unwrap();
        assert_eq!(skills.len(), 1, "{path}: {listed}");
        let alpha = &skills[0];
        assert_eq!(alpha["uri"], "skill://alpha/SKILL.md");
        assert_eq!(alpha["frontmatter"]["name"], "alpha");
        assert_eq!(alpha["frontmatter"]["metadata"]["triggers"], "tutup buku");
        let resources = alpha["resources"].as_array().unwrap();
        assert_eq!(resources.len(), 3);

        // Every file reads back with the listed digest and size.
        for resource in resources {
            let uri = resource["uri"].as_str().unwrap();
            let read = gw
                .result(path, &finance, "resources/read", json!({"uri": uri}))
                .await;
            let text = read["contents"][0]["text"].as_str().unwrap();
            assert_eq!(read["contents"][0]["uri"], uri);
            assert_eq!(digest(text), resource["digest"], "{uri}");
            assert_eq!(
                text.len() as u64,
                resource["size"].as_u64().unwrap(),
                "{uri}"
            );
        }

        // skills/get gives the same entry.
        let got = gw
            .result(
                path,
                &finance,
                "skills/get",
                json!({"uri":"skill://alpha/SKILL.md"}),
            )
            .await;
        assert_eq!(&got["skill"], alpha, "{path}");

        // Directory reads list direct children.
        let root = gw
            .result(
                path,
                &finance,
                "resources/directory/read",
                json!({"uri":"skill://alpha"}),
            )
            .await;
        let names: Vec<&str> = root["resources"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["SKILL.md", "references", "templates"], "{path}");

        let listed = gw.result(path, &ops, "skills/list", json!({})).await;
        assert_eq!(listed["skills"].as_array().unwrap().len(), 1);
        assert_eq!(listed["skills"][0]["uri"], "skill://beta/SKILL.md");
        let listed = gw.result(path, &nobody, "skills/list", json!({})).await;
        assert_eq!(listed["skills"], json!([]), "{path}");
    }

    // The hub's own search agrees with the listing.
    let found = gw
        .result(
            hub::HUB_PATH,
            &finance,
            "tools/call",
            json!({"name":"search_tools","arguments":{"query":""}}),
        )
        .await;
    let tools: Vec<&str> = found["structuredContent"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["tool"].as_str().unwrap())
        .collect();
    assert_eq!(tools, ["alpha_read"]);
}

// @lat: [[skills#Skills over MCP#Hidden skills look unknown]]
#[tokio::test]
async fn a_skill_without_a_grant_looks_like_no_skill() {
    let gw = spawn().await;
    gw.grant_and_approve(&[("alpha", &["finance"]), ("beta", &["ops"])])
        .await;
    let finance = token("ana", &["finance"]);
    for (method, granted_but_hidden, missing) in [
        (
            "skills/get",
            "skill://beta/SKILL.md",
            "skill://nope/SKILL.md",
        ),
        (
            "resources/read",
            "skill://beta/SKILL.md",
            "skill://nope/SKILL.md",
        ),
        ("resources/directory/read", "skill://beta", "skill://nope"),
    ] {
        let hidden = gw
            .error(
                hub::HUB_PATH,
                &finance,
                method,
                json!({"uri": granted_but_hidden}),
            )
            .await;
        let unknown = gw
            .error(hub::HUB_PATH, &finance, method, json!({"uri": missing}))
            .await;
        assert_eq!(hidden["code"], -32602, "{method}");
        assert_eq!(unknown["code"], -32602, "{method}");
        assert_eq!(
            hidden["message"]
                .as_str()
                .unwrap()
                .replace(granted_but_hidden, "<uri>"),
            unknown["message"]
                .as_str()
                .unwrap()
                .replace(missing, "<uri>"),
            "{method}: the errors must not tell the two apart"
        );
    }
    // A granted skill's missing file and a non-SKILL.md skills/get look unknown too.
    for (method, uri) in [
        ("resources/read", "skill://alpha/nope.md"),
        ("skills/get", "skill://alpha/references/checklist.md"),
        (
            "resources/directory/read",
            "skill://alpha/references/checklist.md",
        ),
    ] {
        let err = gw
            .error(hub::HUB_PATH, &finance, method, json!({"uri": uri}))
            .await;
        assert_eq!(err["code"], -32602, "{method} {uri}: {err}");
    }
}

// @lat: [[skills#Skills over MCP#New versions change digests]]
#[tokio::test]
async fn publishing_a_new_version_changes_the_digests() {
    let gw = spawn().await;
    gw.grant_and_approve(&[("alpha", &["finance"])]).await;
    let finance = token("ana", &["finance"]);
    let held = gw
        .result(
            hub::HUB_PATH,
            &finance,
            "skills/get",
            json!({"uri":"skill://alpha/SKILL.md"}),
        )
        .await["skill"]
        .clone();

    gw.skills.lock().unwrap().get_mut("alpha").unwrap().insert(
        "references/checklist.md".into(),
        "1. Reconcile\n2. Lock the period".into(),
    );

    // A host holding the old entry fails verification on read...
    let old = held["resources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["uri"] == "skill://alpha/references/checklist.md")
        .unwrap()
        .clone();
    let read = gw
        .result(
            hub::HUB_PATH,
            &finance,
            "resources/read",
            json!({"uri": old["uri"]}),
        )
        .await;
    let text = read["contents"][0]["text"].as_str().unwrap();
    assert_ne!(digest(text), old["digest"]);
    // ...and skills/get gives it the new digests.
    let fresh = gw
        .result(
            hub::HUB_PATH,
            &finance,
            "skills/get",
            json!({"uri":"skill://alpha/SKILL.md"}),
        )
        .await["skill"]
        .clone();
    assert_ne!(fresh["resources"], held["resources"]);
    let new = fresh["resources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["uri"] == old["uri"])
        .unwrap();
    assert_eq!(new["digest"], digest(text));
}

// @lat: [[skills#Skills over MCP#Reads of SKILL.md are recorded]]
#[tokio::test]
async fn reading_skill_md_is_recorded_without_content() {
    let gw = spawn_with(true).await;
    gw.grant_and_approve(&[("alpha", &["finance"])]).await;
    let finance = token("ana", &["finance"]);
    for uri in [
        "skill://alpha/SKILL.md",
        "skill://alpha/references/checklist.md",
    ] {
        gw.result(
            hub::HUB_PATH,
            &finance,
            "resources/read",
            json!({"uri": uri}),
        )
        .await;
    }
    let db = rusqlite::Connection::open_with_flags(
        gw.dir.path().join("ledger.sqlite"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let rows: Vec<(String, String, String, Option<String>)> = db
        .prepare("SELECT service, tool, sub, reason FROM ledger_events WHERE tool LIKE 'skill.activated:%'")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        rows,
        [(
            SERVICE.to_string(),
            "skill.activated:alpha".to_string(),
            "ana".to_string(),
            Some("v-test".to_string())
        )],
        "one event, for SKILL.md only, naming the skill and version"
    );
}

// @lat: [[activity#Activity read API#Skill reads in real traffic]]
#[tokio::test]
async fn activity_names_the_skills_that_were_read() {
    let gw = spawn_with(true).await;
    gw.grant_and_approve(&[("alpha", &["finance"])]).await;
    let ana = org_token("ana", Some("org-a"), &["finance"]);
    let call = |tool: &str, args: Value| json!({"name": "call_tool", "arguments": {"service": SERVICE, "tool": tool, "arguments": args}});
    let secret = "argument-that-must-not-be-stored";
    let md = json!({"uri": "skill://alpha/SKILL.md"});
    let file = json!({"uri": "skill://alpha/references/checklist.md"});
    let with_version = json!({"name": "alpha", "version": "v-test"});
    let without_version = json!({"name": "alpha", "version": null});
    // In order: endpoint, method, params, and the skill Activity must show.
    let steps = [
        (
            hub::HUB_PATH,
            "resources/read",
            md.clone(),
            with_version.clone(),
        ),
        ("/mcp", "resources/read", md, with_version),
        (hub::HUB_PATH, "resources/read", file, Value::Null),
        (hub::HUB_PATH, "skills/list", json!({}), Value::Null),
        ("/mcp", "skills/list", json!({}), Value::Null),
        (
            hub::HUB_PATH,
            "skills/get",
            json!({"uri": "skill://alpha/SKILL.md"}),
            Value::Null,
        ),
        (
            hub::HUB_PATH,
            "tools/call",
            json!({"name": "search_tools", "arguments": {"query": secret}}),
            Value::Null,
        ),
        (
            hub::HUB_PATH,
            "tools/call",
            call("alpha_read", json!({"query": {}})),
            without_version,
        ),
        // A documented limit: /mcp records no call event for a tools/call.
        (
            "/mcp",
            "tools/call",
            json!({"name": format!("{SERVICE}__alpha_read"), "arguments": {}}),
            Value::Null,
        ),
        // A made-up tool name, and a read the app refuses.
        (
            hub::HUB_PATH,
            "tools/call",
            call("skill.activated:alpha", json!({})),
            Value::Null,
        ),
        (
            hub::HUB_PATH,
            "tools/call",
            call("alpha_read", json!({"query": {"file": secret}})),
            Value::Null,
        ),
    ];
    for (path, method, params, _) in &steps {
        gw.rpc(path, &ana, method, params.clone()).await;
    }

    // Records are stored just after each answer.
    let admin = org_token("root", Some("org-a"), &["admin"]);
    let mut rows = Vec::new();
    for _ in 0..100 {
        let page: Value = reqwest::Client::new()
            .get(gw.url("/admin/activity/requests"))
            .bearer_auth(&admin)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        rows = page["items"].as_array().unwrap().clone();
        if rows.len() >= steps.len() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    rows.reverse();
    let shown: Vec<Value> = rows.iter().map(|r| r["skill"].clone()).collect();
    let want: Vec<Value> = steps.iter().map(|s| s.3.clone()).collect();
    assert_eq!(shown, want, "{rows:#?}");

    // Neither arguments nor skill content reach the store.
    let db = rusqlite::Connection::open_with_flags(
        gw.dir.path().join("ledger.sqlite"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    for table in ["ledger_events", "http_requests"] {
        let mut stmt = db.prepare(&format!("SELECT * FROM {table}")).unwrap();
        let columns = stmt.column_count();
        let mut stored = stmt.query([]).unwrap();
        while let Some(row) = stored.next().unwrap() {
            for i in 0..columns {
                let cell = format!("{:?}", row.get_ref(i).unwrap().as_str().unwrap_or_default());
                for private in [secret, "Read references/checklist.md", "Reconcile"] {
                    assert!(!cell.contains(private), "{table}: {cell}");
                }
            }
        }
    }
}

// @lat: [[skills#Skills over MCP#Conformance check]]
#[tokio::test]
async fn the_conformance_client_passes_against_both_endpoints() {
    let python = std::process::Command::new("python3")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success());
    if !python {
        eprintln!("python3 not found; skipping conformance/skills/check_skills.py");
        return;
    }
    let gw = spawn().await;
    gw.grant_and_approve(&[("alpha", &["finance"]), ("beta", &["ops"])])
        .await;
    let tokens = gw.dir.path();
    std::fs::write(tokens.join("reader.token"), token("ana", &["finance"])).unwrap();
    std::fs::write(tokens.join("visitor.token"), token("nia", &["visitor"])).unwrap();
    let script = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/conformance/skills/check_skills.py"
    );
    for endpoint in [hub::HUB_PATH, "/mcp"] {
        let mut cmd = tokio::process::Command::new("python3");
        cmd.arg(script)
            .args(["--endpoint", &gw.url(endpoint)])
            .arg("--token-file")
            .arg(tokens.join("reader.token"))
            .args(["--expect", "skill://alpha/SKILL.md"])
            .args(["--hidden", "skill://beta/SKILL.md"])
            .arg("--empty-token-file")
            .arg(tokens.join("visitor.token"));
        let out = cmd.output().await.unwrap();
        let log = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.status.success(), "{endpoint}:\n{log}");
        assert!(
            log.contains("all skills checks passed"),
            "{endpoint}:\n{log}"
        );
    }
}
