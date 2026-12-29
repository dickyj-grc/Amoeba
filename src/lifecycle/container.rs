//! Container start/stop, active connection counting, cooldown timers.

use super::address::AddressMemory;
use futures_util::FutureExt;
use futures_util::future::{BoxFuture, Shared};
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::net::TcpStream;
use tokio::time::timeout;

/// Runtime tracker for active connections and activity timestamps.
pub struct ServiceRuntimeState {
    pub last_accessed_unix: AtomicU64,
    pub active_connections: AtomicU64,
    /// Whether this service has ever received a real request. `new()` sets
    /// `last_accessed_unix` to the construction time, so without this flag a
    /// never-touched service would look "recently active" to
    /// `should_scale_to_zero`/`is_occupying_capacity` for a full cooldown
    /// window after startup or hot-reload.
    pub has_activated: AtomicBool,
    /// The address found at the last cold start: Apple containers get a fresh
    /// IP on every start, and Docker's are reached by address because a name
    /// may be another app's. `None` before that and while stopped;
    /// `driver::current_host` says when the configured name may be used.
    resolved_host: RwLock<Option<String>>,
    /// What Docker last said about that address.
    address_memory: Arc<AddressMemory>,
    /// HTTP clients made for that address (see [`Self::client_for`]).
    clients: Mutex<Vec<AppClient>>,
    /// Whether the gateway last started or stopped the workload, as
    /// `RUN_UNKNOWN`/`RUN_RUNNING`/`RUN_STOPPED`. Unknown until the first
    /// start or stop, e.g. after a gateway restart with containers still up.
    run_state: AtomicU8,
    /// The cold start in progress, if any. Requests that arrive while it
    /// runs wait on the same start instead of starting the workload again,
    /// and it keeps going after they give up (see [`begin_or_join_start`]).
    starting: Mutex<Option<(ColdStartFuture, String)>>,
    /// Unix seconds when the cold start in `starting` began.
    start_began_unix: AtomicU64,
    /// Requests that decided to start or join a cold start and have not
    /// finished it yet. Raised before the request touches the service, so a
    /// request that sees the service as just used also sees a start coming,
    /// even before it is in `starting` (see [`Self::announce_start`]).
    starts_pending: AtomicU64,
}

/// An HTTP client that reaches `name` at `ip` without DNS.
struct AppClient {
    name: String,
    ip: IpAddr,
    catalog: bool,
    client: reqwest::Client,
}

/// A request's announced cold start; withdrawn when dropped.
pub struct PendingStart(Arc<ServiceRuntimeState>);

impl Drop for PendingStart {
    fn drop(&mut self) {
        self.0.starts_pending.fetch_sub(1, Ordering::Release);
    }
}

/// How a cold start (driver start, then the readiness wait) ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ColdStart {
    Ready,
    /// The driver could not start the workload; the error text.
    StartFailed(String),
    /// Started, but nothing answered on the port within the readiness budget.
    NotReady,
}

/// A cold start that any number of requests can wait on.
pub type ColdStartFuture = Shared<BoxFuture<'static, ColdStart>>;

const RUN_UNKNOWN: u8 = 0;
const RUN_RUNNING: u8 = 1;
const RUN_STOPPED: u8 = 2;

impl ServiceRuntimeState {
    pub fn new() -> Self {
        Self {
            last_accessed_unix: AtomicU64::new(now_unix()),
            active_connections: AtomicU64::new(0),
            has_activated: AtomicBool::new(false),
            resolved_host: RwLock::new(None),
            address_memory: Arc::default(),
            clients: Mutex::new(Vec::new()),
            run_state: AtomicU8::new(RUN_UNKNOWN),
            starting: Mutex::new(None),
            start_began_unix: AtomicU64::new(0),
            starts_pending: AtomicU64::new(0),
        }
    }

    /// Announces that this request will start or join a cold start. Call it
    /// before [`Self::touch`]: the release fence orders the announcement
    /// before the touch, so [`Self::start_pending`] sees it in any request
    /// that sees the touch.
    pub fn announce_start(self: &Arc<Self>) -> PendingStart {
        self.starts_pending.fetch_add(1, Ordering::Relaxed);
        std::sync::atomic::fence(Ordering::Release);
        PendingStart(self.clone())
    }

    /// Whether another request has announced a cold start it has not
    /// finished. Call it after reading the activity counters.
    pub fn start_pending(&self) -> bool {
        std::sync::atomic::fence(Ordering::Acquire);
        self.starts_pending.load(Ordering::Relaxed) > 0
    }

    /// Whether a cold start is running right now.
    pub fn start_in_flight(&self) -> bool {
        self.starting.lock().unwrap().is_some()
    }

    /// Unix seconds when the running cold start began; `None` when none runs.
    pub fn starting_since(&self) -> Option<u64> {
        let slot = self.starting.lock().unwrap();
        slot.as_ref()
            .map(|_| self.start_began_unix.load(Ordering::Relaxed))
    }

    pub fn mark_running(&self) {
        self.run_state.store(RUN_RUNNING, Ordering::Relaxed);
    }

    /// Also forgets the address: a stopped container's may go to another.
    pub fn mark_stopped(&self) {
        self.clear_resolved_host();
        self.run_state.store(RUN_STOPPED, Ordering::Relaxed);
    }

    /// `Some(true)` after a start, `Some(false)` after a stop, `None` before
    /// either.
    pub fn is_running(&self) -> Option<bool> {
        match self.run_state.load(Ordering::Relaxed) {
            RUN_RUNNING => Some(true),
            RUN_STOPPED => Some(false),
            _ => None,
        }
    }

    pub fn touch(&self) {
        self.last_accessed_unix.store(now_unix(), Ordering::Relaxed);
        self.has_activated.store(true, Ordering::Relaxed);
    }

    pub fn resolved_host(&self) -> Option<String> {
        self.resolved_host.read().unwrap().clone()
    }

    pub fn set_resolved_host(&self, host: String) {
        *self.resolved_host.write().unwrap() = Some(host);
    }

    /// Also forgets what Docker said about it.
    pub fn clear_resolved_host(&self) {
        *self.resolved_host.write().unwrap() = None;
        self.address_memory.forget();
        self.clients.lock().unwrap().clear();
    }

    pub fn address_memory(&self) -> &Arc<AddressMemory> {
        &self.address_memory
    }

    /// The client kept for `name` at `ip`, else the one `build` makes, which
    /// replaces those for another address.
    pub fn client_for(
        &self,
        name: &str,
        ip: IpAddr,
        catalog: bool,
        build: impl FnOnce() -> Result<reqwest::Client, String>,
    ) -> Result<reqwest::Client, String> {
        let mut clients = self.clients.lock().unwrap();
        clients.retain(|c| c.name == name && c.ip == ip);
        if let Some(kept) = clients.iter().find(|c| c.catalog == catalog) {
            return Ok(kept.client.clone());
        }
        let client = build()?;
        clients.push(AppClient {
            name: name.to_string(),
            ip,
            catalog,
            client: client.clone(),
        });
        Ok(client)
    }
}

impl Default for ServiceRuntimeState {
    fn default() -> Self {
        Self::new()
    }
}

pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// How long a start waits for a service's port: its own
/// `placement.startup_timeout_seconds` when set above zero, else
/// `AMOEBA_READINESS_TIMEOUT_MS` (default 30 s), which tests lower so an
/// intentionally-unreachable backend fails fast.
pub fn readiness_budget(startup_timeout_seconds: Option<u64>) -> Duration {
    if let Some(secs) = startup_timeout_seconds.filter(|s| *s > 0) {
        return Duration::from_secs(secs);
    }
    let budget_ms: u64 = std::env::var("AMOEBA_READINESS_TIMEOUT_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(30_000);
    Duration::from_millis(budget_ms)
}

/// Bounded poll-connect against the upstream host:port, used as the
/// dependency-free readiness check after a driver reports a service started
/// (works uniformly across the container/compose-file/inline-stack_spec
/// scenarios, since all of them expose a plain TCP port). `budget` comes
/// from [`readiness_budget`].
pub async fn wait_until_ready(host: &str, port: u16, budget: Duration) -> bool {
    let deadline = Instant::now() + budget;

    loop {
        if port_answers(host, port).await {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// One quick connection attempt; nothing is sent.
pub async fn port_answers(host: &str, port: u16) -> bool {
    let attempt = timeout(Duration::from_millis(250), TcpStream::connect((host, port)));
    matches!(attempt.await, Ok(Ok(_)))
}

/// The longest a request waits for a cold start before it gets a retryable
/// answer, from `AMOEBA_COLD_START_MAX_WAIT_SECS` (default 100 s). Tunnels
/// and AI clients drop a request after about two minutes (OpenAI's tunnel
/// at 120 s), so the default answers well before that.
pub fn cold_start_max_wait() -> Duration {
    let secs = std::env::var("AMOEBA_COLD_START_MAX_WAIT_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|s| *s > 0)
        .unwrap_or(DEFAULT_COLD_START_MAX_WAIT_SECS);
    Duration::from_secs(secs)
}

pub const DEFAULT_COLD_START_MAX_WAIT_SECS: u64 = 100;

/// The `Retry-After` a request gets when its cold start outlasts
/// [`cold_start_max_wait`].
pub const COLD_START_RETRY_AFTER_SECS: u64 = 5;

/// Joins the cold start already running for this workload, or begins one
/// with `begin`. The start runs on its own task, so it finishes even when
/// every request waiting on it has given up; a retry then finds the
/// workload ready instead of starting it again.
pub fn begin_or_join_start(
    runtime: &Arc<ServiceRuntimeState>,
    begin: impl FnOnce() -> BoxFuture<'static, ColdStart>,
) -> ColdStartFuture {
    begin_or_join_wake(runtime, |_| begin()).0
}

/// A cold start one request began or joined.
pub struct Wake {
    pub start: ColdStartFuture,
    /// Names the start: every request that waits on it gets the same ID.
    pub operation_id: String,
    /// The start was already running: this request did not begin it.
    pub joined: bool,
}

/// [`begin_or_join_start`] that also names the start, so each request can
/// say which start it waited on and only the one that began it records the
/// start. `begin` gets the new start's operation ID.
pub fn begin_or_join_wake(
    runtime: &Arc<ServiceRuntimeState>,
    begin: impl FnOnce(&str) -> BoxFuture<'static, ColdStart>,
) -> (ColdStartFuture, Wake) {
    let mut slot = runtime.starting.lock().unwrap();
    if let Some((start, id)) = slot.as_ref() {
        let wake = Wake {
            start: start.clone(),
            operation_id: id.clone(),
            joined: true,
        };
        return (start.clone(), wake);
    }
    let operation_id = uuid::Uuid::new_v4().to_string();
    // The start leaves the slot as it finishes, before any waiter sees its
    // result. Cleared only by a later task, the slot still held a finished
    // start when the next request came, and that request joined it: a
    // failed start answered again instead of the next request going on.
    let began = begin(&operation_id);
    let owner = Arc::downgrade(runtime);
    let id = operation_id.clone();
    let start = async move {
        let ended = began.await;
        if let Some(runtime) = owner.upgrade() {
            let mut slot = runtime.starting.lock().unwrap();
            if slot.as_ref().is_some_and(|(_, held)| *held == id) {
                *slot = None;
            }
        }
        ended
    }
    .boxed()
    .shared();
    runtime
        .start_began_unix
        .store(now_unix(), Ordering::Relaxed);
    *slot = Some((start.clone(), operation_id.clone()));
    drop(slot);
    let wake = Wake {
        start: start.clone(),
        operation_id,
        joined: false,
    };

    // Drives the start to its end even if every waiter gives up.
    tokio::spawn(start.clone());
    (start, wake)
}

/// Waits up to `max` for a cold start. `None` means it is still running.
pub async fn wait_for_start(start: ColdStartFuture, max: Duration) -> Option<ColdStart> {
    timeout(max, start).await.ok()
}

/// Decides whether an idle service should be scaled down to zero.
pub fn should_scale_to_zero(
    active_connections: u64,
    last_accessed_unix: u64,
    now_unix: u64,
    cooldown_seconds: u64,
) -> bool {
    active_connections == 0 && now_unix.saturating_sub(last_accessed_unix) >= cooldown_seconds
}

/// Whether the reaper should stop a service now: idle past its cooldown and
/// not already known to be stopped. Without the second check a stopped
/// service was "stopped" again on every sweep.
pub fn should_stop(
    running: Option<bool>,
    active_connections: u64,
    last_accessed_unix: u64,
    now_unix: u64,
    cooldown_seconds: u64,
) -> bool {
    running != Some(false)
        && should_scale_to_zero(
            active_connections,
            last_accessed_unix,
            now_unix,
            cooldown_seconds,
        )
}

/// When the reaper will put a running service to sleep, in Unix seconds, or
/// `None` when nothing is counting down: no idle shutdown, not known to be
/// running, requests in flight, or an MCP task holding it. The reaper sweeps
/// every 10 seconds, so the stop lands up to 10 seconds after this.
// @lat: [[gateway#Gateway#Service status#Sleep countdown]]
pub fn sleeps_at(
    running: Option<bool>,
    active_connections: u64,
    last_accessed_unix: u64,
    cooldown_seconds: Option<u64>,
    held_by_task: bool,
) -> Option<u64> {
    if running != Some(true) || active_connections > 0 || held_by_task {
        return None;
    }
    cooldown_seconds.map(|c| last_accessed_unix.saturating_add(c))
}

/// Whether a service is currently occupying its machine's capacity budget:
/// mid-request, recently accessed within its cooldown window, or always-on
/// (no cooldown configured, i.e. a warm/stateful service the reaper never
/// manages). A service that has never activated never counts, regardless of
/// how recent its constructor-time `last_accessed_unix` looks.
pub fn is_occupying_capacity(
    cooldown_seconds: Option<u64>,
    has_activated: bool,
    active_connections: u64,
    last_accessed_unix: u64,
    now_unix: u64,
) -> bool {
    match cooldown_seconds {
        None => true,
        Some(cooldown) => {
            has_activated
                && !should_scale_to_zero(active_connections, last_accessed_unix, now_unix, cooldown)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // @lat: [[gateway#Gateway#Cold start cap#Slow starts answer retryably]]
    #[tokio::test]
    async fn a_slow_start_gives_up_waiting_but_keeps_running() {
        let runtime = Arc::new(ServiceRuntimeState::new());
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        let start = begin_or_join_start(&runtime, || {
            async move {
                let _ = released.await;
                ColdStart::Ready
            }
            .boxed()
        });
        assert_eq!(
            wait_for_start(start, Duration::from_millis(20)).await,
            None,
            "the wait is capped"
        );
        assert!(runtime.start_in_flight(), "the start keeps going");

        // A retry joins the same start instead of beginning another.
        let retry = begin_or_join_start(&runtime, || {
            async { ColdStart::StartFailed("started twice".into()) }.boxed()
        });
        release.send(()).unwrap();
        assert_eq!(
            wait_for_start(retry, Duration::from_secs(5)).await,
            Some(ColdStart::Ready)
        );
        for _ in 0..100 {
            if !runtime.start_in_flight() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(!runtime.start_in_flight(), "a finished start is cleared");
    }

    // @lat: [[gateway#Gateway#Cold start cap#A finished start leaves its slot]]
    #[tokio::test]
    async fn a_finished_start_is_gone_before_its_waiters_see_the_result() {
        let runtime = Arc::new(ServiceRuntimeState::new());
        let failed = begin_or_join_start(&runtime, || {
            async { ColdStart::StartFailed("no driver".into()) }.boxed()
        });
        assert_eq!(
            wait_for_start(failed, Duration::from_secs(5)).await,
            Some(ColdStart::StartFailed("no driver".into()))
        );
        // No yield in between: the spawned task has not run yet.
        assert!(!runtime.start_in_flight(), "the failed start left the slot");
        let next = begin_or_join_start(&runtime, || async { ColdStart::Ready }.boxed());
        assert_eq!(
            wait_for_start(next, Duration::from_secs(5)).await,
            Some(ColdStart::Ready),
            "the next request begins a new start instead of joining the failed one"
        );
        assert!(!runtime.start_in_flight());
    }

    // @lat: [[gateway#Gateway#Cold start cap#Wait bound is configurable]]
    #[test]
    fn cold_start_max_wait_reads_env_with_default() {
        // One test owns the variable, so parallel tests don't race on it.
        unsafe { std::env::remove_var("AMOEBA_COLD_START_MAX_WAIT_SECS") };
        assert_eq!(cold_start_max_wait(), Duration::from_secs(100));
        unsafe { std::env::set_var("AMOEBA_COLD_START_MAX_WAIT_SECS", "45") };
        assert_eq!(cold_start_max_wait(), Duration::from_secs(45));
        unsafe { std::env::set_var("AMOEBA_COLD_START_MAX_WAIT_SECS", "0") };
        assert_eq!(cold_start_max_wait(), Duration::from_secs(100));
        unsafe { std::env::set_var("AMOEBA_COLD_START_MAX_WAIT_SECS", "soon") };
        assert_eq!(cold_start_max_wait(), Duration::from_secs(100));
        unsafe { std::env::remove_var("AMOEBA_COLD_START_MAX_WAIT_SECS") };
    }

    #[test]
    fn new_state_starts_with_no_active_connections() {
        let state = ServiceRuntimeState::new();
        assert_eq!(state.active_connections.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn resolved_host_starts_none() {
        let state = ServiceRuntimeState::new();
        assert_eq!(state.resolved_host(), None);
    }

    #[test]
    fn set_resolved_host_is_visible_via_resolved_host() {
        let state = ServiceRuntimeState::new();
        state.set_resolved_host("192.168.64.3".to_string());
        assert_eq!(state.resolved_host(), Some("192.168.64.3".to_string()));
        state.mark_stopped();
        assert_eq!(state.resolved_host(), None, "a stopped app has no address");
    }

    #[test]
    fn touch_updates_last_accessed_forward_in_time() {
        let state = ServiceRuntimeState::new();
        state.last_accessed_unix.store(0, Ordering::Relaxed);
        state.touch();
        assert!(state.last_accessed_unix.load(Ordering::Relaxed) > 0);
    }

    #[test]
    fn scales_to_zero_when_idle_past_cooldown() {
        assert!(should_scale_to_zero(0, 100, 200, 60));
    }

    #[test]
    fn sleeps_at_counts_down_only_for_an_idle_running_service() {
        assert_eq!(sleeps_at(Some(true), 0, 100, Some(60), false), Some(160));
        assert_eq!(
            sleeps_at(Some(true), 0, 100, None, false),
            None,
            "always on"
        );
        assert_eq!(sleeps_at(Some(true), 1, 100, Some(60), false), None, "busy");
        assert_eq!(
            sleeps_at(Some(true), 0, 100, Some(60), true),
            None,
            "task holds it"
        );
        assert_eq!(
            sleeps_at(Some(false), 0, 100, Some(60), false),
            None,
            "asleep"
        );
        assert_eq!(sleeps_at(None, 0, 100, Some(60), false), None, "unknown");
    }

    #[test]
    fn does_not_scale_to_zero_with_active_connections() {
        assert!(!should_scale_to_zero(1, 100, 200, 60));
    }

    #[test]
    fn does_not_scale_to_zero_before_cooldown_elapsed() {
        assert!(!should_scale_to_zero(0, 190, 200, 60));
    }

    #[test]
    fn scale_check_does_not_underflow_when_clock_looks_stale() {
        // last_accessed_unix newer than now_unix should not panic/underflow.
        assert!(!should_scale_to_zero(0, 500, 200, 60));
    }

    #[test]
    fn new_state_starts_not_activated() {
        let state = ServiceRuntimeState::new();
        assert!(!state.has_activated.load(Ordering::Relaxed));
    }

    #[test]
    fn touch_marks_runtime_state_as_activated() {
        let state = ServiceRuntimeState::new();
        state.touch();
        assert!(state.has_activated.load(Ordering::Relaxed));
    }

    #[test]
    fn is_occupying_capacity_always_true_for_warm_stateful_service() {
        assert!(is_occupying_capacity(None, false, 0, 0, 1_000_000));
    }

    #[test]
    fn is_occupying_capacity_false_when_never_activated() {
        // Even with a recent last_accessed_unix (as set by ServiceRuntimeState::new()),
        // a service that has never received a real request should not count.
        assert!(!is_occupying_capacity(Some(60), false, 0, 200, 200));
    }

    #[test]
    fn is_occupying_capacity_true_when_active_connections_present() {
        assert!(is_occupying_capacity(Some(60), true, 1, 100, 200));
    }

    #[test]
    fn is_occupying_capacity_true_within_cooldown_window() {
        assert!(is_occupying_capacity(Some(60), true, 0, 190, 200));
    }

    #[test]
    fn is_occupying_capacity_false_once_cooldown_elapsed() {
        assert!(!is_occupying_capacity(Some(60), true, 0, 100, 200));
    }

    // @lat: [[gateway#Service status#Run state]]
    #[test]
    fn reaper_stops_an_idle_service_once() {
        let state = ServiceRuntimeState::new();
        assert_eq!(state.is_running(), None);
        // Unknown (e.g. after a gateway restart): stop it to be safe.
        assert!(should_stop(state.is_running(), 0, 0, 1_000, 300));
        state.mark_stopped();
        assert!(!should_stop(state.is_running(), 0, 0, 1_000, 300));
        state.mark_running();
        assert_eq!(state.is_running(), Some(true));
        assert!(should_stop(state.is_running(), 0, 0, 1_000, 300));
        assert!(!should_stop(state.is_running(), 1, 0, 1_000, 300));
    }
}
