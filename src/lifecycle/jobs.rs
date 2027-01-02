//! Run-once jobs: one program in a new container, its result, then the
//! container is gone. For work Amoeba itself decides to do, such as a scan
//! before an app goes live. Nothing a user or an AI client sends defines a
//! job: image, command and limits come from the gateway's own code.
//!
//! A job has no network, no secrets, no Docker socket and no root user. It
//! reads `/input` and writes `/output`, both new for each job. Everything is
//! kept under `<config dir>/cache/.jobs`, which backups leave out.

use super::docker_container::ensure_egress_network;
use super::sandbox::{self, EGRESS_NETWORK, NON_ROOT_USER, SCRATCH_PATHS};
use bollard::Docker;
use bollard::container::{
    Config, CreateContainerOptions, ListContainersOptions, LogOutput, LogsOptions,
    RemoveContainerOptions, StartContainerOptions, StopContainerOptions, WaitContainerOptions,
};
use bollard::errors::Error as BollardError;
use bollard::models::{HealthConfig, HostConfig, HostConfigLogConfig};
use futures_util::StreamExt;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::oneshot;
use tracing::{info, warn};

/// Set on every job container; the value is the job's ID.
pub const JOB_LABEL: &str = "amoeba.job";
/// Which gateway made it, so two gateways on one Docker host never remove
/// each other's jobs.
const OWNER_LABEL: &str = "amoeba.job.owner";
/// Where a job finds its input (read-only) and leaves its result.
pub const INPUT: &str = "/input";
pub const OUTPUT: &str = "/output";
/// Where a [`Access::Download`] job finds its kept folder.
pub const KEPT: &str = "/kept";
/// Jobs that run at the same time: `AMOEBA_JOB_SLOTS`, default 1.
pub const SLOTS_ENV: &str = "AMOEBA_JOB_SLOTS";
/// Standard output and error kept, each.
pub const MAX_LOG_BYTES: usize = 256 * 1024;
/// How often a running job's output folder is measured.
const MEASURE_EVERY: Duration = Duration::from_millis(250);
/// Files and folders a job may leave, so many empty ones are stopped too.
const MAX_OUTPUT_ENTRIES: u64 = 10_000;

/// What a job may reach. Chosen in the gateway's code for each kind of job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    /// Nothing but its two folders.
    Closed,
    /// The internet and a folder kept between runs, mounted at [`KEPT`]. For
    /// fetching public data such as a vulnerability database; such a job may
    /// have no input.
    Download { kept: &'static str },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub time: Duration,
    pub memory_mb: u64,
    pub processes: i64,
    /// Everything in the output folder together.
    pub output_bytes: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            time: Duration::from_secs(300),
            memory_mb: 512,
            processes: 128,
            output_bytes: 32 * 1024 * 1024,
        }
    }
}

/// Someone waiting goes before the schedule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Priority {
    Waiting,
    Scheduled,
}

/// One job to run.
#[derive(Debug, Clone)]
pub struct Job {
    /// What it is for, in names and logs: lowercase letters and hyphens.
    pub kind: &'static str,
    /// An image ID or a name with a digest, already on this machine. A tag
    /// is refused, since it can point at something else tomorrow.
    pub image: String,
    /// The whole command; the image's own entrypoint is not used.
    pub command: Vec<String>,
    pub limits: Limits,
    pub access: Access,
    /// Linux capabilities on top of none.
    pub capabilities: &'static [&'static str],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The program finished without an error. What its exit code means
    /// beyond that is the caller's business.
    Ok,
    Failed,
    TimedOut,
    OutOfMemory,
    /// It never started.
    Refused,
}

impl Outcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Outcome::Ok => "ok",
            Outcome::Failed => "failed",
            Outcome::TimedOut => "timed_out",
            Outcome::OutOfMemory => "out_of_memory",
            Outcome::Refused => "refused",
        }
    }
}

/// How a job ended. Its output folder is deleted when this is dropped.
#[derive(Debug)]
pub struct Finished {
    pub id: String,
    pub outcome: Outcome,
    pub exit_code: Option<i64>,
    /// Why it did not end as [`Outcome::Ok`].
    pub reason: Option<String>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    /// Either was cut at [`MAX_LOG_BYTES`].
    pub logs_truncated: bool,
    pub took: Duration,
    folder: Folder,
}

impl Finished {
    /// A file the job left in [`OUTPUT`]. A link is not followed: the job
    /// could point it at a file of the gateway.
    pub fn read(&self, name: &str) -> Result<Vec<u8>, String> {
        let path = Path::new(name);
        if path.components().count() != 1
            || !matches!(
                path.components().next(),
                Some(std::path::Component::Normal(_))
            )
        {
            return Err(format!("'{name}' is not a plain file name"));
        }
        let path = self.folder.output().join(path);
        let meta = std::fs::symlink_metadata(&path).map_err(|e| format!("{name}: {e}"))?;
        if !meta.is_file() {
            return Err(format!("{name} is not a regular file"));
        }
        std::fs::read(&path).map_err(|e| format!("{name}: {e}"))
    }
}

/// A job's folder, removed with everything in it when dropped.
#[derive(Debug)]
struct Folder(PathBuf);

impl Folder {
    fn input(&self) -> PathBuf {
        self.0.join("input")
    }
    fn output(&self) -> PathBuf {
        self.0.join("output")
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        if let Err(e) = std::fs::remove_dir_all(&self.0)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            warn!("could not remove the job folder {}: {e}", self.0.display());
        }
    }
}

/// A job with its folders, waiting for its input files and then
/// [`Jobs::run`]. Dropping it instead leaves nothing behind.
#[derive(Debug)]
pub struct Prepared {
    id: String,
    job: Job,
    folder: Folder,
}

impl Prepared {
    /// Write the input files here.
    pub fn input(&self) -> PathBuf {
        self.folder.input()
    }
}

/// Runs jobs, a few at a time. One per gateway.
pub struct Jobs {
    docker: Option<Docker>,
    /// `<config dir>/cache`, the root Docker mounts from.
    cache: PathBuf,
    queue: Arc<Queue>,
    /// Job folders older than this are an earlier gateway's.
    created: std::time::SystemTime,
    /// This gateway's ID on its job containers, once leftovers are gone.
    ready: tokio::sync::OnceCell<String>,
}

impl Jobs {
    pub fn new(docker: Option<Docker>, config_dir: &Path, slots: usize) -> Arc<Self> {
        Arc::new(Self {
            docker,
            cache: config_dir.join(crate::ops::backup::CACHE_DIR),
            queue: Queue::new(slots),
            created: std::time::SystemTime::now(),
            ready: tokio::sync::OnceCell::new(),
        })
    }

    /// [`SLOTS_ENV`], or 1.
    pub fn slots_from_env() -> usize {
        std::env::var(SLOTS_ENV)
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .filter(|n| *n > 0)
            .unwrap_or(1)
    }

    fn root(&self) -> PathBuf {
        // A leading dot: never an app's name.
        self.cache.join(".jobs")
    }

    /// Makes the folders of a job. Put its files in [`Prepared::input`].
    pub fn prepare(&self, job: Job) -> std::io::Result<Prepared> {
        let id = format!("{}-{}", job.kind, uuid::Uuid::new_v4().simple());
        private_dir(&self.root())?;
        let folder = Folder(self.root().join("run").join(&id));
        private_dir(&folder.input())?;
        private_dir(&folder.output())?;
        // The job is not root. Its folder's parents let nobody else in.
        open_to_all(&folder.output())?;
        Ok(Prepared { id, job, folder })
    }

    /// Waits for a free slot, runs the job and returns how it ended. It runs
    /// to its end and is cleaned up even when the caller stops waiting.
    // @lat: [[jobs#Ending]]
    pub async fn run(self: &Arc<Self>, prepared: Prepared, priority: Priority) -> Finished {
        let jobs = self.clone();
        let id = prepared.id.clone();
        let folder = Folder(prepared.folder.0.clone());
        let task = tokio::spawn(async move {
            let _slot = jobs.queue.enter(priority).await;
            jobs.run_now(prepared).await
        });
        match task.await {
            Ok(finished) => {
                std::mem::forget(folder);
                finished
            }
            Err(e) => Finished {
                outcome: Outcome::Failed,
                ..refused(id, folder, format!("the job's task stopped: {e}"))
            },
        }
    }

    async fn run_now(&self, prepared: Prepared) -> Finished {
        let Prepared { id, job, folder } = prepared;
        let started = Instant::now();
        let mut finished = match self.start(&id, &job, &folder).await {
            Err(why) => refused(id, folder, why),
            Ok(docker) => {
                // Read while it runs: Docker keeps only the newest part of a
                // long log.
                let output = folder.output();
                let (ended, (stdout, stderr, logs_truncated)) =
                    tokio::join!(watch(docker, &id, &output, &job.limits), logs(docker, &id),);
                Finished {
                    id,
                    outcome: ended.outcome,
                    exit_code: ended.exit_code,
                    reason: ended.reason,
                    stdout,
                    stderr,
                    logs_truncated,
                    took: Duration::ZERO,
                    folder,
                }
            }
        };
        // After every outcome, also when the start failed halfway.
        if let Some(docker) = &self.docker
            && let Err(e) = remove(docker, &finished.id).await
        {
            warn!(job = %finished.id, "could not remove the job's container: {e}");
        }
        let _ = std::fs::remove_dir_all(finished.folder.input());
        finished.took = started.elapsed();
        info!(
            job = %finished.id,
            outcome = finished.outcome.as_str(),
            exit_code = finished.exit_code,
            ms = finished.took.as_millis() as u64,
            "job ended"
        );
        finished
    }

    /// Creates and starts the container, or says why not.
    async fn start(&self, id: &str, job: &Job, folder: &Folder) -> Result<&Docker, String> {
        let docker = self
            .docker
            .as_ref()
            .ok_or("jobs need Docker, and the gateway has no connection to it")?;
        if super::names::docker_is_off() {
            return Err(super::names::DOCKER_IS_OFF.into());
        }
        if !is_pinned_image(&job.image) {
            return Err(format!(
                "a job's image must be an image ID or have a digest, not '{}'",
                job.image
            ));
        }
        if job.command.is_empty() {
            return Err("a job needs a command".into());
        }
        let owner = self.clean_up().await?;
        let source = sandbox::files_source(docker, &self.cache).await?;
        let mounted = |path: &Path, target: &str, read_only: bool| {
            let below = path.strip_prefix(&self.cache).unwrap_or(path);
            source.mount(&below.to_string_lossy(), target, read_only)
        };
        let mut mounts = vec![
            mounted(&folder.input(), INPUT, true),
            mounted(&folder.output(), OUTPUT, false),
        ];
        let network = match job.access {
            Access::Closed => "none",
            Access::Download { kept } => {
                let has_input = std::fs::read_dir(folder.input())
                    .map_err(|e| e.to_string())?
                    .next()
                    .is_some();
                if has_input {
                    return Err("a job with internet access may not have input files".into());
                }
                let kept = self.root().join("kept").join(kept);
                private_dir(&kept)
                    .and_then(|()| open_to_all(&kept))
                    .map_err(|e| e.to_string())?;
                mounts.push(mounted(&kept, KEPT, false));
                ensure_egress_network(docker)
                    .await
                    .map_err(|e| e.to_string())?;
                EGRESS_NETWORK
            }
        };
        let image = docker
            .inspect_image(&job.image)
            .await
            .map_err(|e| format!("image {}: {e}", job.image))?;
        // A volume the image declares would be writable and without a limit.
        let volumes = image.config.and_then(|c| c.volumes).unwrap_or_default();
        let scratch = SCRATCH_PATHS
            .iter()
            .map(|p| p.to_string())
            .chain(volumes.into_keys())
            .map(|p| (p, "rw,nosuid,nodev,size=64m,mode=1777".to_string()))
            .collect();

        let memory = (job.limits.memory_mb * 1024 * 1024) as i64;
        let host_config = HostConfig {
            network_mode: Some(network.into()),
            mounts: Some(mounts),
            tmpfs: Some(scratch),
            readonly_rootfs: Some(true),
            memory: Some(memory),
            // The same as `memory`: no swap on top.
            memory_swap: Some(memory),
            pids_limit: Some(job.limits.processes),
            cap_drop: Some(vec!["ALL".into()]),
            cap_add: (!job.capabilities.is_empty())
                .then(|| job.capabilities.iter().map(|c| c.to_string()).collect()),
            security_opt: Some(vec!["no-new-privileges:true".into()]),
            // A job that only prints cannot fill the disk.
            log_config: Some(HostConfigLogConfig {
                typ: Some("json-file".into()),
                config: Some(HashMap::from([
                    ("max-size".into(), "4m".into()),
                    ("max-file".into(), "1".into()),
                ])),
            }),
            ..Default::default()
        };
        let config = Config {
            image: Some(job.image.clone()),
            entrypoint: Some(job.command.clone()),
            user: Some(NON_ROOT_USER.to_string()),
            working_dir: Some("/tmp".to_string()),
            labels: Some(HashMap::from([
                (JOB_LABEL.to_string(), id.to_string()),
                (OWNER_LABEL.to_string(), owner.to_string()),
            ])),
            healthcheck: Some(HealthConfig {
                test: Some(vec!["NONE".into()]),
                ..Default::default()
            }),
            host_config: Some(host_config),
            ..Default::default()
        };
        let options = CreateContainerOptions {
            name: container_name(id),
            platform: None,
        };
        docker
            .create_container(Some(options), config)
            .await
            .map_err(|e| format!("could not create the container: {e}"))?;
        docker
            .start_container(&container_name(id), None::<StartContainerOptions<String>>)
            .await
            .map_err(|e| format!("could not start the container: {e}"))?;
        Ok(docker)
    }

    /// Removes what an earlier run of this gateway left: its job containers
    /// and every job folder. Done once, before the first job; the gateway
    /// also asks for it at startup. Returns this gateway's ID.
    // @lat: [[jobs#Leftovers]]
    pub async fn clean_up(&self) -> Result<&str, String> {
        let docker = self.docker.as_ref().ok_or("no connection to Docker")?;
        self.ready
            .get_or_try_init(|| async {
                let owner = self.owner().map_err(|e| e.to_string())?;
                let filters = HashMap::from([(
                    "label".to_string(),
                    vec![JOB_LABEL.to_string(), format!("{OWNER_LABEL}={owner}")],
                )]);
                let left = docker
                    .list_containers(Some(ListContainersOptions {
                        all: true,
                        filters,
                        ..Default::default()
                    }))
                    .await
                    .map_err(|e| format!("could not look for old jobs: {e}"))?;
                for container in left {
                    let labels = container.labels.unwrap_or_default();
                    let (Some(id), Some(job)) = (container.id, labels.get(JOB_LABEL)) else {
                        continue;
                    };
                    docker
                        .remove_container(&id, Some(FORCE))
                        .await
                        .map_err(|e| format!("could not remove the old job {job}: {e}"))?;
                    warn!(job = %job, outcome = "failed", "the gateway stopped during this job; its container is removed");
                }
                if let Err(e) = self.remove_old_folders() {
                    warn!("could not remove old job folders: {e}");
                }
                Ok(owner)
            })
            .await
            .map(String::as_str)
    }

    fn remove_old_folders(&self) -> std::io::Result<()> {
        let run = self.root().join("run");
        if !run.exists() {
            return Ok(());
        }
        for entry in std::fs::read_dir(run)? {
            let entry = entry?;
            if entry.metadata()?.modified()? < self.created {
                std::fs::remove_dir_all(entry.path())?;
            }
        }
        Ok(())
    }

    /// A random ID kept with the gateway's state.
    fn owner(&self) -> std::io::Result<String> {
        private_dir(&self.root())?;
        let path = self.root().join("owner");
        if let Ok(id) = std::fs::read_to_string(&path)
            && uuid::Uuid::parse_str(id.trim()).is_ok()
        {
            return Ok(id.trim().to_string());
        }
        let id = uuid::Uuid::new_v4().to_string();
        std::fs::write(&path, &id)?;
        Ok(id)
    }
}

const FORCE: RemoveContainerOptions = RemoveContainerOptions {
    force: true,
    v: true,
    link: false,
};

fn container_name(id: &str) -> String {
    format!("amoeba-job-{id}")
}

fn refused(id: String, folder: Folder, why: String) -> Finished {
    Finished {
        id,
        outcome: Outcome::Refused,
        exit_code: None,
        reason: Some(why),
        stdout: Vec::new(),
        stderr: Vec::new(),
        logs_truncated: false,
        took: Duration::ZERO,
        folder,
    }
}

/// `sha256:<64 hex>`, alone or after `<name>@`: exactly one image, always.
fn is_pinned_image(image: &str) -> bool {
    let id = image.rsplit_once('@').map_or(image, |(_, id)| id);
    id.strip_prefix("sha256:")
        .is_some_and(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn private_dir(path: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(path)?;
    // The job reads its input as another user.
    #[cfg(unix)]
    if path.ends_with("input") {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))?;
    }
    Ok(())
}

fn open_to_all(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o777))?;
    }
    Ok(())
}

struct Ended {
    outcome: Outcome,
    exit_code: Option<i64>,
    reason: Option<String>,
}

/// Waits for the container to end and stops it, with every process in it,
/// at a limit.
async fn watch(docker: &Docker, id: &str, output: &Path, limits: &Limits) -> Ended {
    let name = container_name(id);
    let mut wait = docker.wait_container(&name, None::<WaitContainerOptions<String>>);
    let deadline = tokio::time::Instant::now() + limits.time;
    let too_large = || too_large(output, limits.output_bytes);
    let stopped = loop {
        tokio::select! {
            ended = wait.next() => match ended {
                // A non-zero exit code comes as an error; the state has it.
                Some(Ok(_)) | Some(Err(BollardError::DockerContainerWaitError { .. })) | None => {
                    break too_large().then(|| (Outcome::Failed, output_reason(limits)));
                }
                Some(Err(e)) => break Some((Outcome::Failed, format!("lost the container: {e}"))),
            },
            () = tokio::time::sleep_until(deadline) => {
                break Some((
                    Outcome::TimedOut,
                    format!("stopped after {} seconds", limits.time.as_secs()),
                ));
            }
            () = tokio::time::sleep(MEASURE_EVERY) => {
                if too_large() {
                    break Some((Outcome::Failed, output_reason(limits)));
                }
            }
        }
    };
    if stopped.is_some() {
        // `t: 0` kills at once, and with it every process in the container.
        let _ = docker
            .stop_container(&name, Some(StopContainerOptions { t: 0 }))
            .await;
    }
    let state = docker
        .inspect_container(&name, None)
        .await
        .ok()
        .and_then(|c| c.state);
    let exit_code = state.as_ref().and_then(|s| s.exit_code);
    let oom = state.as_ref().and_then(|s| s.oom_killed) == Some(true);
    let (outcome, reason) = match stopped {
        Some((outcome, why)) => (outcome, Some(why)),
        None if oom => (
            Outcome::OutOfMemory,
            Some(format!("needed more than {} MB", limits.memory_mb)),
        ),
        None => match exit_code {
            Some(0) => (Outcome::Ok, None),
            Some(code) => (Outcome::Failed, Some(format!("exit code {code}"))),
            None => (Outcome::Failed, Some("how it ended is unknown".into())),
        },
    };
    Ended {
        outcome,
        exit_code,
        reason,
    }
}

fn output_reason(limits: &Limits) -> String {
    format!(
        "wrote more than {} bytes or {MAX_OUTPUT_ENTRIES} files to its output",
        limits.output_bytes
    )
}

/// Whether a folder holds more than `bytes`. Links are not followed.
fn too_large(dir: &Path, bytes: u64) -> bool {
    let (mut size, mut entries) = (0u64, 0u64);
    let mut stack = vec![dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            entries += 1;
            let Ok(meta) = std::fs::symlink_metadata(entry.path()) else {
                continue;
            };
            if meta.is_dir() {
                stack.push(entry.path());
            } else {
                size += meta.len();
            }
            if size > bytes || entries > MAX_OUTPUT_ENTRIES {
                return true;
            }
        }
    }
    false
}

/// Standard output and error until the container ends, or until either is
/// full.
async fn logs(docker: &Docker, id: &str) -> (Vec<u8>, Vec<u8>, bool) {
    let mut stream = docker.logs(
        &container_name(id),
        Some(LogsOptions::<String> {
            stdout: true,
            stderr: true,
            follow: true,
            ..Default::default()
        }),
    );
    let (mut out, mut err, mut cut): (Vec<u8>, Vec<u8>, bool) = Default::default();
    while let Some(Ok(chunk)) = stream.next().await {
        let (target, bytes) = match chunk {
            LogOutput::StdErr { message } => (&mut err, message),
            other => (&mut out, other.into_bytes()),
        };
        let room = MAX_LOG_BYTES - target.len();
        target.extend_from_slice(&bytes[..bytes.len().min(room)]);
        if bytes.len() > room {
            cut = true;
            break;
        }
    }
    (out, err, cut)
}

async fn remove(docker: &Docker, id: &str) -> Result<(), BollardError> {
    match docker
        .remove_container(&container_name(id), Some(FORCE))
        .await
    {
        Err(BollardError::DockerResponseServerError {
            status_code: 404, ..
        }) => Ok(()),
        other => other,
    }
}

/// Lets `slots` jobs in at once; the rest wait by [`Priority`], then in the
/// order they came.
struct Queue {
    state: Mutex<QueueState>,
}

struct QueueState {
    free: usize,
    next: u64,
    waiting: BTreeMap<(Priority, u64), oneshot::Sender<Slot>>,
}

/// Held while a job runs. Dropping it lets the next one in.
struct Slot(Option<Arc<Queue>>);

impl Queue {
    fn new(slots: usize) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(QueueState {
                free: slots,
                next: 0,
                waiting: BTreeMap::new(),
            }),
        })
    }

    async fn enter(self: &Arc<Self>, priority: Priority) -> Slot {
        let waiting = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.free > 0 {
                state.free -= 1;
                return Slot(Some(self.clone()));
            }
            let (tx, rx) = oneshot::channel();
            let place = (priority, state.next);
            state.next += 1;
            state.waiting.insert(place, tx);
            rx
        };
        waiting.await.expect("the queue never drops a sender")
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        let Some(queue) = self.0.take() else { return };
        let mut state = queue.state.lock().unwrap_or_else(|e| e.into_inner());
        while let Some((_, next)) = state.waiting.pop_first() {
            match next.send(Slot(Some(queue.clone()))) {
                Ok(()) => return,
                // Nobody waits there any more. Emptied, so that dropping it
                // does not come back here with the lock held.
                Err(mut slot) => slot.0 = None,
            }
        }
        state.free += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(image: &str) -> Job {
        Job {
            kind: "test",
            image: image.into(),
            command: vec!["true".into()],
            limits: Limits::default(),
            access: Access::Closed,
            capabilities: &[],
        }
    }

    // @lat: [[jobs#Queue]]
    #[tokio::test]
    async fn someone_waiting_goes_before_the_schedule() {
        let queue = Queue::new(1);
        let running = queue.enter(Priority::Scheduled).await;
        let order = Arc::new(Mutex::new(Vec::new()));
        let mut tasks = Vec::new();
        for (name, priority) in [
            ("nightly 1", Priority::Scheduled),
            ("nightly 2", Priority::Scheduled),
            ("deploy", Priority::Waiting),
        ] {
            let (queue, order) = (queue.clone(), order.clone());
            tasks.push(tokio::spawn(async move {
                let _slot = queue.enter(priority).await;
                order.lock().unwrap().push(name);
            }));
            tokio::task::yield_now().await;
        }
        // One that gave up is passed over.
        let gone = tokio::spawn({
            let queue = queue.clone();
            async move {
                let _slot = queue.enter(Priority::Waiting).await;
            }
        });
        tokio::task::yield_now().await;
        gone.abort();
        let _ = gone.await;
        drop(running);
        for task in tasks {
            task.await.unwrap();
        }
        assert_eq!(*order.lock().unwrap(), ["deploy", "nightly 1", "nightly 2"]);
        assert_eq!(queue.state.lock().unwrap().free, 1);
    }

    #[tokio::test]
    async fn without_docker_a_job_is_refused_and_leaves_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let jobs = Jobs::new(None, dir.path(), 1);
        let prepared = jobs.prepare(job("sha256:x")).unwrap();
        std::fs::write(prepared.input().join("a"), "x").unwrap();
        let finished = jobs.run(prepared, Priority::Waiting).await;
        assert_eq!(finished.outcome, Outcome::Refused);
        assert!(finished.reason.as_ref().unwrap().contains("Docker"));
        drop(finished);
        let left = std::fs::read_dir(dir.path().join("cache/.jobs/run")).unwrap();
        assert_eq!(left.count(), 0);
    }

    #[test]
    fn only_an_exact_image_is_taken() {
        let hex = "a".repeat(64);
        assert!(is_pinned_image(&format!("sha256:{hex}")));
        assert!(is_pinned_image(&format!("aquasec/trivy@sha256:{hex}")));
        for moving in ["alpine", "alpine:3.22", "sha256:abc", "x@sha256:"] {
            assert!(!is_pinned_image(moving), "{moving}");
        }
    }

    #[test]
    fn output_is_measured_without_following_links() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("a")).unwrap();
        std::fs::write(dir.path().join("a/b"), vec![0; 100]).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("/", dir.path().join("root")).unwrap();
        assert!(!too_large(dir.path(), 300));
        assert!(too_large(dir.path(), 99));
    }
}
