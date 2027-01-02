//! Run-once jobs against a real Docker Engine. Ignored by default; to run:
//!
//! ```bash
//! docker pull alpine:3.22
//! AMOEBA_TEST_JOB_IMAGE=alpine:3.22 cargo test --test jobs_docker -- --ignored
//! ```
//!
//! Any image with a POSIX shell, `wget` and `id` will do.

use amoeba::lifecycle::jobs::{Access, Finished, JOB_LABEL, Job, Jobs, Limits, Outcome, Priority};
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

fn docker(args: &[&str]) -> String {
    let out = Command::new("docker").args(args).output().unwrap();
    assert!(out.status.success(), "docker {args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

fn image() -> String {
    let name = std::env::var("AMOEBA_TEST_JOB_IMAGE").unwrap_or("alpine:3.22".into());
    docker(&["image", "inspect", "-f", "{{.Id}}", &name])
}

fn jobs(dir: &Path) -> Arc<Jobs> {
    let docker = bollard::Docker::connect_with_defaults().unwrap();
    Jobs::new(Some(docker), dir, 1)
}

fn shell(script: &str) -> Job {
    Job {
        kind: "test",
        image: image(),
        command: ["sh", "-c", script].map(String::from).to_vec(),
        limits: Limits {
            time: Duration::from_secs(20),
            memory_mb: 64,
            processes: 32,
            output_bytes: 1024 * 1024,
        },
        access: Access::Closed,
        capabilities: &[],
    }
}

async fn run(jobs: &Arc<Jobs>, job: Job) -> Finished {
    let prepared = jobs.prepare(job).unwrap();
    std::fs::write(prepared.input().join("in.txt"), "hello").unwrap();
    jobs.run(prepared, Priority::Waiting).await
}

fn nothing_left(finished: &Finished) {
    let filter = format!("label={JOB_LABEL}={}", finished.id);
    assert_eq!(docker(&["ps", "-aq", "--filter", &filter]), "");
}

// @lat: [[jobs#Isolation]]
#[tokio::test]
#[ignore = "needs Docker"]
async fn a_job_reads_its_input_and_sees_nothing_else() {
    let dir = tempfile::tempdir().unwrap();
    let jobs = jobs(dir.path());
    let first = run(
        &jobs,
        shell("cat /input/in.txt > /output/result; touch /tmp/mark; id -u; echo oops >&2"),
    )
    .await;
    assert_eq!(first.outcome, Outcome::Ok, "{first:?}");
    assert_eq!(first.read("result").unwrap(), b"hello");
    assert_eq!(first.stdout, b"65534\n");
    assert_eq!(first.stderr, b"oops\n");
    nothing_left(&first);

    // Every line that prints is something a job must not be able to do.
    let second = run(
        &jobs,
        shell(
            "ls /tmp/mark /output/result 2>/dev/null
             touch /input/x 2>/dev/null && echo writes its input
             touch /x 2>/dev/null && echo writes the image
             ls /sys/class/net | grep -v lo && echo has a network
             wget -q -T 2 -O- http://1.1.1.1 >/dev/null 2>&1 && echo reaches the internet
             ls /var/run/docker.sock 2>/dev/null
             env | grep -iE 'secret|token|amoeba'
             grep CapEff /proc/self/status | grep -v 0000000000000000
             true",
        ),
    )
    .await;
    assert_eq!(second.outcome, Outcome::Ok, "{second:?}");
    assert_eq!(String::from_utf8_lossy(&second.stdout), "");
}

// @lat: [[jobs#Ending#Limits]]
#[tokio::test]
#[ignore = "needs Docker"]
async fn a_job_past_a_limit_is_stopped_with_the_right_outcome() {
    let dir = tempfile::tempdir().unwrap();
    let jobs = jobs(dir.path());

    let mut forever = shell("sleep 600 & while :; do :; done");
    forever.limits.time = Duration::from_secs(2);
    let ended = run(&jobs, forever).await;
    assert_eq!(ended.outcome, Outcome::TimedOut, "{ended:?}");
    assert!(ended.took < Duration::from_secs(10), "{:?}", ended.took);
    nothing_left(&ended);

    let ended = run(&jobs, shell("x=a; while :; do x=$x$x$x; done")).await;
    assert_eq!(ended.outcome, Outcome::OutOfMemory, "{ended:?}");
    nothing_left(&ended);

    // A fork bomb stays inside its process limit, and the machine answers.
    let mut bomb = shell("f() { f | f & }; f; sleep 600");
    bomb.limits.time = Duration::from_secs(3);
    let ended = run(&jobs, bomb).await;
    assert_ne!(ended.outcome, Outcome::Ok, "{ended:?}");
    nothing_left(&ended);

    let ended = run(
        &jobs,
        shell("dd if=/dev/zero of=/output/big bs=1M count=900 2>/dev/null; sleep 5"),
    )
    .await;
    assert_eq!(ended.outcome, Outcome::Failed, "{ended:?}");
    assert!(ended.reason.as_ref().unwrap().contains("output"));
    nothing_left(&ended);

    let ended = run(&jobs, shell("yes | head -c 2000000")).await;
    assert!(ended.logs_truncated && ended.stdout.len() <= 256 * 1024);

    let ended = run(&jobs, shell("exit 7")).await;
    assert_eq!((ended.outcome, ended.exit_code), (Outcome::Failed, Some(7)));
    nothing_left(&ended);
}

#[tokio::test]
#[ignore = "needs Docker"]
async fn a_link_in_the_output_is_not_followed() {
    let dir = tempfile::tempdir().unwrap();
    let jobs = jobs(dir.path());
    let ended = run(&jobs, shell("ln -s /etc/passwd /output/result")).await;
    assert_eq!(ended.outcome, Outcome::Ok);
    assert!(ended.read("result").is_err());
    assert!(ended.read("../input/in.txt").is_err());
}

#[tokio::test]
#[ignore = "needs Docker"]
async fn a_moving_tag_and_a_missing_image_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let jobs = jobs(dir.path());
    for image in [
        "alpine:3.22".to_string(),
        format!("sha256:{}", "0".repeat(64)),
    ] {
        let job = Job {
            image,
            ..shell("true")
        };
        let ended = run(&jobs, job).await;
        assert_eq!(ended.outcome, Outcome::Refused, "{ended:?}");
        nothing_left(&ended);
    }
}

/// The caller going away does not leave the container running.
#[tokio::test]
#[ignore = "needs Docker"]
async fn a_caller_that_gives_up_leaves_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let jobs = jobs(dir.path());
    let prepared = jobs.prepare(shell("sleep 2")).unwrap();
    let gone = tokio::time::timeout(
        Duration::from_millis(500),
        jobs.run(prepared, Priority::Waiting),
    )
    .await;
    assert!(gone.is_err());
    // With one slot, this one runs only after the other has ended.
    let next = run(&jobs, shell("true")).await;
    assert_eq!(next.outcome, Outcome::Ok);
    drop(next);
    let run = dir.path().join("cache/.jobs/run");
    assert_eq!(std::fs::read_dir(run).unwrap().count(), 0);
}

// @lat: [[jobs#Leftovers#After a restart]]
#[tokio::test]
#[ignore = "needs Docker"]
async fn a_new_gateway_removes_its_own_leftovers_only() {
    let (dir, other) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let long = |j: Arc<Jobs>| {
        let prepared = j.prepare(shell("sleep 15")).unwrap();
        tokio::spawn(async move { j.run(prepared, Priority::Waiting).await })
    };
    let (_ours, _theirs) = (long(jobs(dir.path())), long(jobs(other.path())));
    let bystander = docker(&["run", "-d", "--rm", &image(), "sleep", "60"]);
    tokio::time::sleep(Duration::from_secs(2)).await;
    let count = || {
        let filter = format!("label={JOB_LABEL}");
        docker(&["ps", "-q", "--filter", &filter]).lines().count()
    };
    assert_eq!(count(), 2);

    // The same state directory, as after a restart.
    jobs(dir.path()).clean_up().await.unwrap();
    assert_eq!(count(), 1, "the other gateway's job goes on");
    assert!(docker(&["ps", "-q", "--no-trunc"]).contains(&bystander));
    docker(&["rm", "-f", &bystander]);
    let _ = _theirs.await;
}
