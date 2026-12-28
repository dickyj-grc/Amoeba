//! Ends the access of people who left: asks each identity provider, on a
//! timer, whether the users who sign in with it are still active.
//!
//! Only the IdP refusing a user's own refresh token (`invalid_grant`) ends
//! access. An outage, a wrong client secret or a user Amoeba cannot ask
//! about ends no one's.

use crate::auth::idp_sessions::IdpSession;
use crate::auth::providers::Activity;
use crate::auth::users::UserStore;
use crate::state::{AccessChangeError, AppState, LeaverChange};
use futures_util::StreamExt;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::MissedTickBehavior;
use tracing::{error, warn};

/// How many users one identity provider is asked about at once.
const AT_ONCE: usize = 4;

/// What came of checking one user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Active,
    /// Refused by the IdP: every credential ended.
    Ended,
    /// Refused by the IdP but not disabled: the last admin, or `users.json`
    /// could not be written. Asked again next time.
    Kept,
    /// The IdP could not answer, and why. Asked again next time.
    Unavailable(String),
    /// Nothing to ask with until the user signs in again.
    Unchecked,
}

/// Sweeps now and then every `every`, for as long as the gateway runs; never
/// if `every` is zero. Each identity provider has a timer of its own, so one
/// that does not answer delays only the check of its own users.
pub fn spawn(state: Arc<AppState>, every: Duration) {
    if every.is_zero() {
        return;
    }
    for provider in groups(&state) {
        tokio::spawn(sweep_on_a_timer(state.clone(), provider, every));
    }
}

async fn sweep_on_a_timer(state: Arc<AppState>, provider: Option<String>, every: Duration) {
    let mut timer = tokio::time::interval(every);
    // A sweep slowed by an outage is not followed by a burst of them.
    timer.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut unchecked_before = Vec::new();
    loop {
        timer.tick().await;
        let outcomes = match sweep_provider(&state, provider.as_deref()).await {
            Ok(outcomes) => outcomes,
            Err(e) => {
                error!("cannot check for users who left: {e}");
                continue;
            }
        };
        let mut waiting = outcomes.values().filter_map(|o| match o {
            Outcome::Unavailable(why) => Some(why),
            _ => None,
        });
        if let Some(why) = waiting.next() {
            warn!(
                provider = provider.as_deref().unwrap_or_default(),
                users = 1 + waiting.count(),
                "cannot check whether users are still active; they keep their access until the next check: {why}"
            );
        }
        let unchecked: Vec<String> = outcomes
            .into_iter()
            .filter(|(_, o)| *o == Outcome::Unchecked)
            .map(|(name, _)| name)
            .collect();
        // Said when it changes, not at every sweep.
        if !unchecked.is_empty() && unchecked != unchecked_before {
            warn!(
                users = %unchecked.join(", "),
                "cannot check whether these users are still active: no usable identity provider token until they sign in again"
            );
        }
        unchecked_before = unchecked;
    }
}

/// The configured identity providers, and `None` for the users of one that no
/// longer is, who cannot be asked about.
fn groups(state: &AppState) -> Vec<Option<String>> {
    let Some(providers) = state.providers.get() else {
        return Vec::new();
    };
    let ids = providers.ids().map(|id| Some(id.to_string()));
    ids.chain([None]).collect()
}

/// Asks once about every enabled user linked to an IdP.
pub async fn sweep(state: &AppState) -> Result<BTreeMap<String, Outcome>, String> {
    let groups = groups(state);
    let sweeps = groups.iter().map(|p| sweep_provider(state, p.as_deref()));
    let outcomes = futures_util::future::try_join_all(sweeps).await?;
    Ok(outcomes.into_iter().flatten().collect())
}

/// Asks once about every enabled user of one of the [`groups`].
async fn sweep_provider(
    state: &AppState,
    id: Option<&str>,
) -> Result<BTreeMap<String, Outcome>, String> {
    let Some(providers) = state.providers.get() else {
        return Ok(BTreeMap::new());
    };
    let provider = id.and_then(|id| providers.get(id));
    let store = UserStore::load(&state.users_file).map_err(|e| e.to_string())?;
    let linked: Vec<_> = store
        .users
        .into_iter()
        .filter(|(_, user)| !user.is_disabled())
        .filter_map(|(name, user)| Some((name, user.idp?)))
        .filter(|(_, link)| match id {
            Some(id) => link.provider == id,
            None => providers.get(&link.provider).is_none(),
        })
        .collect();
    let can_ask = |name: &str| {
        let session = providers.sessions.get(name);
        session.is_some_and(|s| Some(s.provider.as_str()) == id)
    };
    // Once for everyone: each failed try may take as long as a timeout.
    let unreachable = match provider {
        Some(p) if linked.iter().any(|(name, _)| can_ask(name)) => p.client.discovery().await.err(),
        _ => None,
    };
    let outcomes = futures_util::stream::iter(linked)
        .map(|(name, link)| {
            let unreachable = unreachable.clone().filter(|_| can_ask(&name));
            async move {
                if let Some(why) = unreachable {
                    return (name, Outcome::Unavailable(why));
                }
                let activity = providers.check_active(&state.users_file, &name, &link);
                let outcome = match activity.await {
                    Activity::Active => Outcome::Active,
                    Activity::Left { reason, refused } => {
                        end_access(state, &name, &reason, &refused).await
                    }
                    Activity::Inactive(_) => Outcome::Unchecked,
                    Activity::Unavailable(why) => Outcome::Unavailable(why),
                };
                (name, outcome)
            }
        })
        .buffer_unordered(AT_ONCE)
        .collect()
        .await;
    Ok(outcomes)
}

/// Ends all access of a user whose IdP turned down their session `refused`.
pub async fn end_access(
    state: &AppState,
    user: &str,
    reason: &str,
    refused: &IdpSession,
) -> Outcome {
    match state.disable_leaver(user, refused).await {
        Ok(LeaverChange::Ended) => {
            warn!(user = %user, "ended all access: {reason}");
            Outcome::Ended
        }
        Ok(LeaverChange::SignedInAgain) => Outcome::Active,
        // Disabled or deleted since they were asked about.
        Ok(LeaverChange::AlreadyDisabled) | Err(AccessChangeError::NotFound) => Outcome::Ended,
        Err(AccessChangeError::LastAdmin) => {
            error!(
                user = %user,
                "{reason}, but this is the last admin, who stays so the gateway can be managed; make someone else admin and the next check ends this user's access"
            );
            Outcome::Kept
        }
        Err(AccessChangeError::Unavailable(e) | AccessChangeError::NotSaved { error: e, .. }) => {
            error!(user = %user, "{reason}, but the user could not be disabled; trying again at the next check: {e}");
            Outcome::Kept
        }
    }
}
