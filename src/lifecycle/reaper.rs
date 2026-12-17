//! Periodic sweep that scales idle services down to zero.

use super::container::{now_unix, should_stop};
use crate::state::AppState;
use std::collections::HashSet;
use std::future::Future;
use std::sync::{Arc, Mutex, atomic::Ordering};
use tokio::task::JoinHandle;
use tracing::{error, info};

/// Spawns a background loop that checks each service's idle time against its
/// configured cooldown and scales it to zero once exceeded.
pub fn spawn_reaper_thread(state: Arc<AppState>) {
    tokio::spawn(async move {
        let stopping = Stopping::default();
        loop {
            tokio::time::sleep(tokio::time::Duration::from_secs(10)).await;

            let catalog = state.catalog.load();
            let runtimes = state.runtime_states.load();
            let drivers = state.drivers.load();
            let now = now_unix();

            for (name, service_cfg) in &catalog.services {
                let service = service_cfg;
                let Some(cooldown) = service.placement.cooldown_seconds else {
                    continue;
                };
                let Some(runtime) = runtimes.get(name) else {
                    continue;
                };

                let active = runtime.active_connections.load(Ordering::Relaxed);
                let last = runtime.last_accessed_unix.load(Ordering::Relaxed);

                if should_stop(runtime.is_running(), active, last, now, cooldown) {
                    // An MCP task still running (or a result not collected
                    // yet) keeps the app up, or the result would be lost.
                    // A cold start still running would be undone.
                    if state.tasks.holds(name, now) || runtime.start_in_flight() {
                        continue;
                    }
                    // A stop from an earlier sweep is still running.
                    if stopping.contains(name) {
                        continue;
                    }
                    let Some(driver) = drivers.get(name).cloned() else {
                        continue;
                    };
                    info!(
                        service = %name,
                        idle_secs = %now.saturating_sub(last),
                        "💤 Scaling service to zero (stopping container)"
                    );
                    // Each stop runs on its own task: an app that ignores
                    // SIGTERM takes Docker's full stop timeout, and must not
                    // hold up every other app's stop behind it. A failed stop
                    // is retried on the next sweep.
                    let runtime = runtime.clone();
                    let service = name.clone();
                    let ledger = state.ledger.get().cloned();
                    let orgs: Vec<String> = crate::apps::manager::orgs_of(service_cfg)
                        .into_iter()
                        .map(str::to_string)
                        .collect();
                    stopping.spawn(name.clone(), async move {
                        stop_recorded(ledger.as_ref(), &service, &orgs, "idle", || async {
                            match driver.stop().await {
                                Ok(()) => {
                                    runtime.mark_stopped();
                                    true
                                }
                                Err(e) => {
                                    error!(service = %service, "failed to stop service: {e}");
                                    false
                                }
                            }
                        })
                        .await;
                    });
                }
            }
        }
    });
}

/// Stops an app with `stop` (true when it stopped) and records the stop
/// as lifecycle events: `requested`, then `completed` or `failed`, under
/// one operation ID. A stop for `idle` is the app going to sleep; that is
/// not a measure of memory or money saved.
pub async fn stop_recorded<F, Fut>(
    ledger: Option<&Arc<crate::ledger::Ledger>>,
    app: &str,
    orgs: &[String],
    cause: &'static str,
    stop: F,
) -> bool
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = bool>,
{
    use crate::ledger::{LifecycleEvent, new_operation_id, note_lifecycle};
    let orgs: Vec<&str> = orgs.iter().map(String::as_str).collect();
    let op = new_operation_id();
    let event = |phase| {
        LifecycleEvent::new(app, &orgs, "app.stop", phase)
            .op(&op)
            .cause(cause)
    };
    note_lifecycle(ledger, event("requested"));
    let began = std::time::Instant::now();
    let stopped = stop().await;
    note_lifecycle(
        ledger,
        if stopped {
            event("completed").took(began.elapsed())
        } else {
            event("failed").reason("stop_failed").took(began.elapsed())
        },
    );
    stopped
}

/// The services whose stop is still running, so a sweep never starts a
/// second stop of the same service.
#[derive(Clone, Default)]
struct Stopping(Arc<Mutex<HashSet<String>>>);

impl Stopping {
    fn contains(&self, name: &str) -> bool {
        self.0.lock().unwrap().contains(name)
    }

    /// Runs `stop` on its own task unless a stop of `name` is still running.
    fn spawn<F>(&self, name: String, stop: F) -> Option<JoinHandle<()>>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        if !self.0.lock().unwrap().insert(name.clone()) {
            return None;
        }
        let done = Done(self.0.clone(), name);
        Some(tokio::spawn(async move {
            let _done = done;
            stop.await;
        }))
    }
}

/// Takes the name off the list when the stop task ends, even by a panic.
struct Done(Arc<Mutex<HashSet<String>>>, String);

impl Drop for Done {
    fn drop(&mut self) {
        if let Ok(mut set) = self.0.lock() {
            set.remove(&self.1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    // @lat: [[gateway#Service status#Run state#Stops do not wait for each other]]
    #[tokio::test]
    async fn a_slow_stop_does_not_hold_up_the_others() {
        let stopping = Stopping::default();
        let finished = Arc::new(Mutex::new(Vec::new()));
        let started = Instant::now();
        let stop = |name: &'static str, secs: f64| {
            let finished = finished.clone();
            async move {
                tokio::time::sleep(Duration::from_secs_f64(secs)).await;
                finished.lock().unwrap().push(name);
            }
        };

        // An app that ignores SIGTERM, then two that stop at once.
        let slow = stopping.spawn("slow".into(), stop("slow", 0.5)).unwrap();
        let a = stopping.spawn("a".into(), stop("a", 0.01)).unwrap();
        let b = stopping.spawn("b".into(), stop("b", 0.01)).unwrap();
        // The next sweep finds the slow stop still running and skips it.
        assert!(stopping.contains("slow"));
        assert!(stopping.spawn("slow".into(), stop("slow", 0.0)).is_none());

        a.await.unwrap();
        b.await.unwrap();
        assert!(started.elapsed() < Duration::from_millis(400));
        assert_eq!(*finished.lock().unwrap(), ["a", "b"]);
        assert!(!stopping.contains("a"));

        slow.await.unwrap();
        assert_eq!(*finished.lock().unwrap(), ["a", "b", "slow"]);
        // Once done, the next sweep may stop it again.
        assert!(!stopping.contains("slow"));
        assert!(stopping.spawn("slow".into(), async {}).is_some());
    }
}
