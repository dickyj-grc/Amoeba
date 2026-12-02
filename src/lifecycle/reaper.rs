//! Periodic sweep that scales idle services down to zero.

use super::container::{now_unix, should_stop};
use crate::state::AppState;
use std::sync::{Arc, atomic::Ordering};
use tracing::{error, info};

/// Spawns a background loop that checks each service's idle time against its
/// configured cooldown and scales it to zero once exceeded.
pub fn spawn_reaper_thread(state: Arc<AppState>) {
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(tokio::time::Duration::from_secs(10)).await;

            let catalog = state.catalog.load();
            let runtimes = state.runtime_states.load();
            let drivers = state.drivers.load();
            let now = now_unix();

            for (name, service) in &catalog.services {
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
                    info!(
                        service = %name,
                        idle_secs = %now.saturating_sub(last),
                        "💤 Scaling service to zero (stopping container)"
                    );

                    if let Some(driver) = drivers.get(name) {
                        // A failed stop just gets retried on the next sweep; it
                        // never blocks the reaper loop from checking other services.
                        match driver.stop().await {
                            Ok(()) => runtime.mark_stopped(),
                            Err(e) => error!(service = %name, "failed to stop service: {e}"),
                        }
                    }
                }
            }
        }
    });
}
