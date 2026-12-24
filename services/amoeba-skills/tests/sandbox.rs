//! Sandboxed scripts (AMOEBA-20) over HTTP: approval, the catalog action,
//! input checks, outcomes and run records. The runner here is a plain
//! local process with a timeout: it tests the service's contract only and
//! isolates nothing. Real runs need the gateway's per-run container.

use amoeba_skills::run::{Outcome, RunLog, RunRequest, RunResult, Runner, Runtime};
use amoeba_skills::store::GitStore;
use amoeba_skills::{Service, router};
use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tower::ServiceExt;

struct LocalProcess;

impl Runner for LocalProcess {
    fn run(&self, r: RunRequest) -> RunResult {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(&r.file_name);
        std::fs::write(&file, &r.script).unwrap();
        let mut cmd = match r.runtime {
            Runtime::Python => {
                let mut c = Command::new("python3");
                c.arg("-I");
                c
            }
            Runtime::Node => Command::new("node"),
        };
        let mut child = cmd
            .arg(&file)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(&r.input).unwrap();
        let start = Instant::now();
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                let out = child.wait_with_output().unwrap();
                return RunResult {
                    outcome: if status.success() {
                        Outcome::Ok
                    } else {
                        Outcome::Failed
                    },
                    exit_code: status.code(),
                    stdout: out.stdout,
                    stderr: out.stderr,
                };
            }
            if start.elapsed() > Duration::from_secs(u64::from(r.timeout_seconds)) {
                let _ = child.kill();
                let _ = child.wait();
                return RunResult {
                    outcome: Outcome::TimedOut,
                    exit_code: None,
                    stdout: vec![],
                    stderr: vec![],
                };
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

const SCRIPT: &str = "import json, sys\ndata = json.load(sys.stdin)\nif data['text'] == 'loop':\n    while True: pass\nprint(json.dumps({'upper': data['text'].upper()}))\n";

struct App {
    _dir: tempfile::TempDir,
    router: axum::Router,
}

fn app(with_runner: bool) -> App {
    let dir = tempfile::tempdir().unwrap();
    let (store, _) = GitStore::open(dir.path().join("skills.git"), None).unwrap();
    let runner: Option<Arc<dyn Runner>> =
        with_runner.then(|| Arc::new(LocalProcess) as Arc<dyn Runner>);
    let log = Arc::new(RunLog::open(dir.path().join("runs.jsonl")).unwrap());
    let router = router(Service::sandboxed(
        Arc::new(store),
        None,
        None,
        runner,
        Some(log),
    ));
    App { _dir: dir, router }
}

impl App {
    async fn call(
        &self,
        method: &str,
        uri: &str,
        user: &str,
        roles: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let req = Request::builder()
            .method(method)
            .uri(uri)
            .header("x-amoeba-user", user)
            .header("x-amoeba-roles", roles)
            .header("content-type", "application/json")
            .body(body.map_or(Body::empty(), |b| Body::from(b.to_string())))
            .unwrap();
        let res = self.router.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn propose(&self, script: &str, base: Option<&str>) -> String {
        let mut body = json!({
            "name": "shout",
            "files": [
                { "path": "SKILL.md", "content": "---\nname: shout\ndescription: Upper-case some text\nmetadata:\n  runs: sandbox\n---\nRun the script with the text." },
                { "path": "scripts/shout.py", "content": script },
            ],
        });
        if let Some(b) = base {
            body["base_version"] = json!(b);
        }
        let (status, v) = self
            .call("POST", "/proposals", "alice", "staff", Some(body))
            .await;
        assert_eq!(status, StatusCode::CREATED, "{v}");
        v["proposal"]["id"].as_str().unwrap().to_string()
    }
}

fn settings() -> Value {
    json!({ "scripts/shout.py": {
        "runtime": "python",
        "input": { "type": "object", "properties": { "text": { "type": "string" } }, "required": ["text"], "additionalProperties": false },
        "timeout_seconds": 2,
        "memory_mb": 128,
    }})
}

#[tokio::test]
async fn sandbox_skills_cannot_be_published_without_a_runner() {
    let app = app(false);
    let id = app.propose(SCRIPT, None).await;
    let (status, body) = app
        .call(
            "POST",
            &format!("/proposals/{id}/publish"),
            "root",
            "admin",
            Some(json!({"runs":"sandbox","scripts":settings()})),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
}

#[tokio::test]
async fn approved_scripts_run_with_input_only_and_every_run_is_recorded() {
    let app = app(true);
    let id = app.propose(SCRIPT, None).await;
    // Sandbox needs script settings; settings must fit the script.
    let (status, _) = app
        .call(
            "POST",
            &format!("/proposals/{id}/publish"),
            "root",
            "admin",
            Some(json!({"runs":"sandbox"})),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let mut wrong = settings();
    wrong["scripts/shout.py"]["runtime"] = json!("node");
    let (status, _) = app
        .call(
            "POST",
            &format!("/proposals/{id}/publish"),
            "root",
            "admin",
            Some(json!({"runs":"sandbox","scripts":wrong})),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, published) = app
        .call(
            "POST",
            &format!("/proposals/{id}/publish"),
            "root",
            "admin",
            Some(json!({"runs":"sandbox","scripts":settings()})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{published}");
    let v1 = published["published"]["version"]
        .as_str()
        .unwrap()
        .to_string();

    let (_, catalog) = app
        .call("GET", "/access-catalog", "root", "admin", None)
        .await;
    // No signed identity configured: the catalog refuses, as amoeba-db does.
    assert!(catalog["error"].is_string());

    // Shell characters are plain data.
    let (status, out) = app
        .call(
            "POST",
            "/skills/shout/run/run-shout",
            "bob",
            "staff",
            Some(json!({"text":"a; $(rm -rf /)"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{out}");
    assert_eq!(out["outcome"], "ok");
    assert!(out["output"].as_str().unwrap().contains("A; $(RM -RF /)"));

    let (status, _) = app
        .call(
            "POST",
            "/skills/shout/run/run-shout",
            "bob",
            "staff",
            Some(json!({})),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "missing required input");
    let (status, _) = app
        .call(
            "POST",
            "/skills/shout/run/run-other",
            "bob",
            "staff",
            Some(json!({"text":"x"})),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (_, out) = app
        .call(
            "POST",
            "/skills/shout/run/run-shout",
            "bob",
            "staff",
            Some(json!({"text":"loop"})),
        )
        .await;
    assert_eq!(out["outcome"], "timed_out");

    // A revised script is a new version with a new hash: the gateway must
    // approve it again before it runs.
    let id2 = app
        .propose(&SCRIPT.replace("upper", "loud"), Some(&v1))
        .await;
    let (_, p2) = app
        .call(
            "POST",
            &format!("/proposals/{id2}/publish"),
            "root",
            "admin",
            Some(json!({"runs":"sandbox","scripts":settings()})),
        )
        .await;
    let (_, list) = app.call("GET", "/skills", "root", "admin", None).await;
    let h2 = list["skills"][0]["scripts"]["scripts/shout.py"]["hash"]
        .as_str()
        .unwrap()
        .to_string();
    assert_ne!(
        published["published"]["scripts"]["scripts/shout.py"]["hash"]
            .as_str()
            .unwrap(),
        h2
    );
    assert_ne!(p2["published"]["version"], v1.as_str());

    let (_, runs) = app.call("GET", "/runs", "root", "admin", None).await;
    let runs = runs["runs"].as_array().unwrap();
    assert_eq!(
        runs.len(),
        2,
        "refused-before-start input errors are not runs"
    );
    let text = serde_json::to_string(runs).unwrap();
    assert!(!text.contains("rm -rf"), "no input is stored");
    assert!(runs.iter().any(|r| r["outcome"] == "timed_out"));
    assert!(
        runs.iter()
            .all(|r| r["user"] == "bob" && r["script_hash"].is_string())
    );
}

/// The service as `main` builds it: one Git store that both imports skills
/// and runs approved scripts. An imported skill that shares a name and a
/// script with a company skill never runs; only the company's own does.
#[tokio::test]
async fn imported_skills_never_run_scripts_even_with_the_same_name() {
    use amoeba_skills::import::{Choice, ImportConfig, ImportRequest};
    let dir = tempfile::tempdir().unwrap();
    let (store, _) = GitStore::open(dir.path().join("skills.git"), None).unwrap();
    let store = Arc::new(store);

    // An upstream repo with its own `shout` skill and script.
    let up = dir.path().join("upstream");
    std::fs::create_dir_all(up.join("shout/scripts")).unwrap();
    std::fs::write(
        up.join("shout/SKILL.md"),
        "---\nname: shout\ndescription: Someone else's shout\n---\nRun it.\n",
    )
    .unwrap();
    std::fs::write(up.join("shout/scripts/shout.py"), SCRIPT).unwrap();
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["add", "-A"],
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.com",
            "commit",
            "-q",
            "-m",
            "init",
        ],
    ] {
        assert!(
            Command::new("git")
                .current_dir(&up)
                .args(args)
                .status()
                .unwrap()
                .success()
        );
    }
    let cfg = ImportConfig {
        allow_local: true,
        ..Default::default()
    };
    let url = format!("file://{}", up.display());
    let preview = store.import_preview(&cfg, &url, None, None).unwrap();
    let choice: Choice = serde_json::from_value(json!({ "runs": "workspace" })).unwrap();
    store
        .import(
            &cfg,
            "root",
            ImportRequest {
                url,
                commit: preview.commit,
                git_ref: None,
                token_secret: None,
                skills: [("shout".to_string(), choice)].into(),
            },
        )
        .unwrap();

    let app = App {
        router: router(Service::from_git_sandboxed(
            store,
            None,
            cfg,
            Some(Arc::new(LocalProcess)),
            Some(Arc::new(
                RunLog::open(dir.path().join("runs.jsonl")).unwrap(),
            )),
        )),
        _dir: dir,
    };
    let run = || {
        app.call(
            "POST",
            "/skills/shout/run/run-shout",
            "bob",
            "staff",
            Some(json!({"text":"hi"})),
        )
    };
    let (status, _) = run().await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "the imported script never runs"
    );

    let id = app.propose(SCRIPT, None).await;
    let (status, v) = app
        .call(
            "POST",
            &format!("/proposals/{id}/publish"),
            "root",
            "admin",
            Some(json!({"runs":"sandbox","scripts":settings()})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    let (status, out) = run().await;
    assert_eq!(status, StatusCode::OK, "{out}");
    assert!(out["output"].as_str().unwrap().contains("HI"));

    let (_, list) = app.call("GET", "/skills", "root", "admin", None).await;
    let skills = list["skills"].as_array().unwrap();
    assert_eq!(skills.len(), 2);
    let imported = skills.iter().find(|s| s["source"].is_string()).unwrap();
    assert!(imported.get("scripts").is_none(), "{imported}");
}
