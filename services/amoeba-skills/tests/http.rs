//! The skills service over HTTP, as the gateway calls it: signed identity,
//! the access catalog, proposing, reviewing, publishing and reading by
//! version. No gateway is needed; tokens are signed here with a test key.

use amoeba_skills::store::GitStore;
use amoeba_skills::{IdentityKey, Service, router};
use axum::body::Body;
use axum::http::{Request, StatusCode};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use http_body_util::BodyExt;
use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tower::ServiceExt;

const SEED: [u8; 32] = [7; 32];
const PKCS8_PREFIX: [u8; 16] = [
    0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22, 0x04, 0x20,
];

fn public_key() -> String {
    URL_SAFE_NO_PAD.encode(
        ed25519_dalek::SigningKey::from_bytes(&SEED)
            .verifying_key()
            .to_bytes(),
    )
}

fn token(user: &str, roles: &[&str]) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let mut der = PKCS8_PREFIX.to_vec();
    der.extend_from_slice(&SEED);
    encode(
        &Header::new(Algorithm::EdDSA),
        &json!({
            "sub": user, "roles": roles,
            "aud": "amoeba-skills", "iss": "amoeba", "iat": now, "exp": now + 60
        }),
        &EncodingKey::from_ed_der(&der),
    )
    .unwrap()
}

struct App {
    _dir: tempfile::TempDir,
    router: axum::Router,
}

fn app() -> App {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("skills.git");
    let (store, _) = GitStore::open(&path, None).unwrap();
    let key = IdentityKey::new(&public_key(), "amoeba-skills").unwrap();
    let _ = path;
    let router = router(Service::from_git(
        Arc::new(store),
        Some(key),
        Default::default(),
    ));
    App { _dir: dir, router }
}

impl App {
    async fn call(
        &self,
        method: &str,
        uri: &str,
        who: Option<(&str, &[&str])>,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut req = Request::builder().method(method).uri(uri);
        if let Some((user, roles)) = who {
            req = req.header("x-amoeba-identity", token(user, roles));
        }
        // Plain headers must never count once the service has the key.
        req = req.header("x-amoeba-roles", "admin");
        let body = match body {
            Some(b) => {
                req = req.header("content-type", "application/json");
                Body::from(b.to_string())
            }
            None => Body::empty(),
        };
        let res = self
            .router
            .clone()
            .oneshot(req.body(body).unwrap())
            .await
            .unwrap();
        let status = res.status();
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, value)
    }
}

const ADMIN: (&str, &[&str]) = ("root", &["admin"]);
const ALICE: (&str, &[&str]) = ("alice", &["finance"]);
const BOB: (&str, &[&str]) = ("bob", &["finance"]);

fn skill(body: &str, runs: &str) -> Value {
    json!({
        "name": "month-end-close",
        "message": "First version",
        "files": [
            { "path": "SKILL.md", "content": format!("---\nname: month-end-close\ndescription: Close the monthly books in Odoo\nmetadata:\n  triggers: \"close the books, tutup buku\"\n  requires: \"odoo:account.move.read\"\n  runs: \"{runs}\"\n---\n{body}\n") },
            { "path": "references/checklist.md", "content": format!("checklist {body}") },
        ],
    })
}

#[tokio::test]
async fn unsigned_callers_and_plain_headers_are_refused() {
    let app = app();
    let (status, _) = app.call("GET", "/proposals", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _) = app.call("GET", "/access-catalog", Some(ALICE), None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = app
        .call(
            "POST",
            "/proposals/x/publish",
            Some(ALICE),
            Some(json!({"runs":"chat"})),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn propose_review_publish_and_read_through_the_catalog() {
    let app = app();
    let (status, created) = app
        .call("POST", "/proposals", Some(ALICE), Some(skill("v1", "chat")))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id = created["proposal"]["id"].as_str().unwrap().to_string();

    // A draft: not in the catalog, not readable, and hidden from other staff.
    let (_, catalog) = app.call("GET", "/access-catalog", Some(ADMIN), None).await;
    assert_eq!(
        catalog["resources"].as_array().unwrap().len(),
        1,
        "only the propose action"
    );
    let (status, _) = app
        .call("GET", "/skills/month-end-close", Some(ALICE), None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (_, mine) = app.call("GET", "/proposals", Some(ALICE), None).await;
    assert_eq!(mine["proposals"].as_array().unwrap().len(), 1);
    let (_, theirs) = app.call("GET", "/proposals", Some(BOB), None).await;
    assert!(theirs["proposals"].as_array().unwrap().is_empty());
    let (status, _) = app
        .call("GET", &format!("/proposals/{id}"), Some(BOB), None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (_, review) = app
        .call("GET", &format!("/proposals/{id}"), Some(ADMIN), None)
        .await;
    assert_eq!(review["suggested_type"], "chat");
    assert_eq!(review["requires"][0]["service"], "odoo");

    // The type must be confirmed, and sandbox cannot be published yet.
    let (status, _) = app
        .call(
            "POST",
            &format!("/proposals/{id}/publish"),
            Some(ADMIN),
            Some(json!({})),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, _) = app
        .call(
            "POST",
            &format!("/proposals/{id}/publish"),
            Some(ADMIN),
            Some(json!({"runs":"sandbox"})),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, published) = app
        .call(
            "POST",
            &format!("/proposals/{id}/publish"),
            Some(ADMIN),
            Some(json!({"runs":"workspace"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{published}");
    let v1 = published["published"]["version"]
        .as_str()
        .unwrap()
        .to_string();

    let (_, catalog) = app.call("GET", "/access-catalog", Some(ADMIN), None).await;
    let action = &catalog["resources"][0]["actions"][0];
    assert_eq!(catalog["resources"][0]["id"], "month-end-close");
    assert_eq!(action["operation"], "skill.month-end-close.read");
    assert_eq!(action["match"]["path"], "skills/month-end-close");
    let desc = action["description"].as_str().unwrap();
    assert!(desc.starts_with("Needs a local project folder and terminal."));
    assert!(desc.contains("tutup buku") && desc.contains("[sha256:"));

    let (status, read) = app
        .call("GET", "/skills/month-end-close", Some(BOB), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(read["version"], v1.as_str());
    assert_eq!(read["files"], json!(["references/checklist.md"]));
    assert!(read["note"].as_str().unwrap().contains(&v1));

    // A revision; the reader who started on v1 still gets v1's files.
    let mut rev = skill("v2", "chat");
    rev["base_version"] = json!(v1);
    let (_, created) = app.call("POST", "/proposals", Some(BOB), Some(rev)).await;
    let id2 = created["proposal"]["id"].as_str().unwrap().to_string();
    let (_, read) = app
        .call("GET", "/skills/month-end-close", Some(BOB), None)
        .await;
    assert_eq!(
        read["version"],
        v1.as_str(),
        "old version stays live while waiting"
    );
    let (_, published) = app
        .call(
            "POST",
            &format!("/proposals/{id2}/publish"),
            Some(ADMIN),
            Some(json!({"runs":"chat"})),
        )
        .await;
    let v2 = published["published"]["version"]
        .as_str()
        .unwrap()
        .to_string();
    let (_, file) = app
        .call(
            "GET",
            &format!("/skills/month-end-close?file=references/checklist.md&version={v1}"),
            Some(ALICE),
            None,
        )
        .await;
    assert_eq!(file["content"], "checklist v1");
    let (_, catalog) = app.call("GET", "/access-catalog", Some(ADMIN), None).await;
    let desc2 = catalog["resources"][0]["actions"][0]["description"]
        .as_str()
        .unwrap();
    assert_ne!(
        desc, desc2,
        "an edit changes the catalog entry, so it needs approval again"
    );

    let (status, _) = app
        .call(
            "GET",
            "/skills/month-end-close?file=../../etc/passwd",
            Some(ALICE),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Rollback, then archive: gone from reads and the catalog.
    let (status, back) = app
        .call(
            "POST",
            "/skills/month-end-close/rollback",
            Some(ADMIN),
            Some(json!({"version": v1})),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_ne!(back["published"]["version"], v2.as_str());
    let (status, _) = app
        .call("POST", "/skills/month-end-close/archive", Some(ADMIN), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = app
        .call("GET", "/skills/month-end-close", Some(ALICE), None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (_, catalog) = app.call("GET", "/access-catalog", Some(ADMIN), None).await;
    assert_eq!(catalog["resources"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn conflicting_revisions_and_invalid_skills() {
    let app = app();
    let (_, created) = app
        .call("POST", "/proposals", Some(ALICE), Some(skill("v1", "chat")))
        .await;
    let id = created["proposal"]["id"].as_str().unwrap();
    let (_, published) = app
        .call(
            "POST",
            &format!("/proposals/{id}/publish"),
            Some(ADMIN),
            Some(json!({"runs":"chat"})),
        )
        .await;
    let v1 = published["published"]["version"]
        .as_str()
        .unwrap()
        .to_string();

    let (status, body) = app
        .call("POST", "/proposals", Some(BOB), Some(skill("new", "chat")))
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["current_version"], v1.as_str());

    let mut a = skill("a", "chat");
    a["base_version"] = json!(v1);
    let mut b = skill("b", "chat");
    b["base_version"] = json!(v1);
    let (_, a) = app.call("POST", "/proposals", Some(ALICE), Some(a)).await;
    let (_, b) = app.call("POST", "/proposals", Some(BOB), Some(b)).await;
    let (a, b) = (
        a["proposal"]["id"].as_str().unwrap(),
        b["proposal"]["id"].as_str().unwrap(),
    );
    let (status, _) = app
        .call(
            "POST",
            &format!("/proposals/{a}/publish"),
            Some(ADMIN),
            Some(json!({"runs":"chat"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = app
        .call(
            "POST",
            &format!("/proposals/{b}/publish"),
            Some(ADMIN),
            Some(json!({"runs":"chat"})),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(body["current_version"].is_string());

    let (status, body) = app
        .call(
            "POST",
            "/proposals",
            Some(ALICE),
            Some(json!({"name":"x","files":[{"path":"SKILL.md","content":"nope"}]})),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(body["errors"].is_array());

    let (status, _) = app
        .call(
            "POST",
            &format!("/proposals/{b}/reject"),
            Some(ADMIN),
            Some(json!({"reason":"superseded"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let (_, all) = app
        .call("GET", "/proposals?status=all", Some(ADMIN), None)
        .await;
    assert_eq!(all["proposals"].as_array().unwrap().len(), 3);
}

#[tokio::test]
async fn admins_can_export_the_repository() {
    let app = app();
    let req = Request::get("/export")
        .header("x-amoeba-identity", token("root", &["admin"]))
        .body(Body::empty())
        .unwrap();
    let res = app.router.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    let mut archive = tar::Archive::new(&bytes[..]);
    let names: Vec<String> = archive
        .entries()
        .unwrap()
        .map(|e| e.unwrap().path().unwrap().to_string_lossy().into_owned())
        .collect();
    assert!(names.iter().any(|n| n == "skills.git/HEAD"));
}

/// Publishes `body` as month-end-close (a revision when `base` is given)
/// and returns the new version.
async fn publish(app: &App, body: &str, base: Option<&str>) -> String {
    let mut input = skill(body, "chat");
    if let Some(base) = base {
        input["base_version"] = json!(base);
    }
    let (_, created) = app
        .call("POST", "/proposals", Some(ALICE), Some(input))
        .await;
    let id = created["proposal"]["id"].as_str().unwrap().to_string();
    let (status, published) = app
        .call(
            "POST",
            &format!("/proposals/{id}/publish"),
            Some(ADMIN),
            Some(json!({"runs":"chat"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{published}");
    published["published"]["version"]
        .as_str()
        .unwrap()
        .to_string()
}

// @lat: [[skills#Skills over MCP#Manifest]]
#[tokio::test]
async fn the_manifest_lists_every_file_with_digest_and_size() {
    let app = app();
    let (status, _) = app
        .call("GET", "/skills/month-end-close/manifest", Some(BOB), None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "nothing published yet");
    let v1 = publish(&app, "v1", None).await;

    let (status, m1) = app
        .call("GET", "/skills/month-end-close/manifest", Some(BOB), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{m1}");
    assert_eq!(m1["version"], v1.as_str());
    // Verbatim frontmatter, metadata included.
    assert_eq!(m1["frontmatter"]["name"], "month-end-close");
    assert_eq!(
        m1["frontmatter"]["metadata"]["triggers"],
        "close the books, tutup buku"
    );
    let files = m1["files"].as_array().unwrap();
    assert_eq!(
        files
            .iter()
            .map(|f| f["path"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["SKILL.md", "references/checklist.md"]
    );
    // Digest and size match the bytes a read returns.
    let (_, read) = app
        .call(
            "GET",
            "/skills/month-end-close?file=references/checklist.md",
            Some(BOB),
            None,
        )
        .await;
    let content = read["content"].as_str().unwrap();
    use sha2::Digest;
    let hex: String = sha2::Sha256::digest(content.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    assert_eq!(files[1]["digest"], format!("sha256:{hex}"));
    assert_eq!(files[1]["size"], content.len());

    // A new version changes the digests; the old one stays readable by version.
    let v2 = publish(&app, "v2", Some(&v1)).await;
    let (_, m2) = app
        .call("GET", "/skills/month-end-close/manifest", Some(BOB), None)
        .await;
    assert_eq!(m2["version"], v2.as_str());
    assert_ne!(m2["files"][0]["digest"], m1["files"][0]["digest"]);
    let (_, old) = app
        .call(
            "GET",
            &format!("/skills/month-end-close/manifest?version={v1}"),
            Some(BOB),
            None,
        )
        .await;
    assert_eq!(old["files"], m1["files"]);

    let (status, _) = app
        .call("GET", "/skills/month-end-close/manifest", None, None)
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}
