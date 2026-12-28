//! Cancellable after-queue power countdown. The caller owns the cancellation
//! sender and must display events, including the distinction between canceling
//! the countdown and acknowledging an already submitted shutdown request.
use std::{
    future::Future,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use tokio::sync::{mpsc, watch};

use super::{
    operation_gate::{IdleGeneration, OperationGate},
    power_action::{self, Countdown, PowerAction, WorkState},
};
use crate::persistence::Store;

#[derive(Clone, Debug)]
pub enum PowerEvent {
    Countdown {
        action: PowerAction,
        seconds: u64,
    },
    Canceled(String),
    Requesting(PowerAction),
    /// Windows accepted the request. This does not confirm system shutdown.
    ShutdownRequested,
    SleepReturned,
    Failed(String),
}

fn canceled(cancel: &watch::Receiver<bool>, shutdown: &AtomicBool) -> bool {
    *cancel.borrow() || shutdown.load(Ordering::Acquire)
}

async fn verified_idle(store: &Store, shutdown: &AtomicBool) -> Result<WorkState> {
    let records = store.list_downloads().await.context("check saved queue before power action")?;
    let outstanding_jobs = records
        .iter()
        .filter(|record| {
            matches!(
                record.status.as_str(),
                "Queued"
                    | "Waiting for retry"
                    | "Waiting for schedule"
                    | "Paused"
                    | "Analyzing"
                    | "Downloading"
                    | "Post-processing"
                    | "Pausing"
                    | "Canceling"
            )
        })
        .count();
    Ok(WorkState {
        outstanding_jobs,
        active_workers: 0, // Queue workers must be covered by the shared OperationGate.
        active_tasks: 0,
        state_verified: true,
        shutdown_or_update_started: shutdown.load(Ordering::Acquire),
    })
}

/// Call only for an explicit per-occurrence confirmation. The settings
/// callback must read the current saved policy and return whether this exact
/// action is still enabled. The gate must cover all queue and background work.
///
/// The cancellation sender starts at false and may be set to true at any time.
/// The separate acknowledgement sender must only be set after the user has
/// confirmed Windows shutdown was canceled. This API cannot abort Windows itself.
#[allow(clippy::too_many_arguments)]
pub async fn run<F, Fut>(
    action: PowerAction,
    confirmed: bool,
    store: Store,
    gate: OperationGate,
    shutdown: Arc<AtomicBool>,
    mut cancel: watch::Receiver<bool>,
    mut shutdown_canceled_ack: watch::Receiver<bool>,
    events: mpsc::UnboundedSender<PowerEvent>,
    settings_allow: F,
) where
    F: Fn(PowerAction) -> Fut + Send + Sync,
    Fut: Future<Output = Result<bool>> + Send,
{
    let result = async {
        ensure!(confirmed && action != PowerAction::None, "Power action was not confirmed.");
        ensure!(!canceled(&cancel, &shutdown), "Power action canceled.");
        ensure!(settings_allow(action).await?, "Power action is no longer enabled.");
        let idle: IdleGeneration = gate
            .snapshot()
            .and_then(|snapshot| snapshot.idle_generation)
            .context("Other work is active or operation state is unavailable")?;
        let work = verified_idle(&store, &shutdown).await?;
        let start = Instant::now();
        let countdown =
            Countdown::start(action, true, work, start).context("The queue is not idle")?;

        let mut tick = tokio::time::interval(Duration::from_secs(1));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            ensure!(!canceled(&cancel, &shutdown), "Power action canceled.");
            let remaining = countdown.remaining(Instant::now());
            if remaining.is_zero() {
                break;
            }
            // Admission during the countdown invalidates the original token,
            // even if the new work has already completed.
            ensure!(
                gate.snapshot().and_then(|s| s.idle_generation).is_some(),
                "New work started during the countdown."
            );
            let seconds = remaining.as_secs() + u64::from(remaining.subsec_nanos() != 0);
            let _ = events.send(PowerEvent::Countdown { action, seconds });
            tokio::select! {
                changed = cancel.changed() => {
                    if changed.is_err() || *cancel.borrow_and_update() {
                        bail!("Power action canceled.");
                    }
                }
                _ = tick.tick() => {}
            }
        }

        let commitment = gate.try_commit(idle).map_err(|_| {
            anyhow::anyhow!("Work started during the countdown or operation state is unavailable")
        })?;
        // New admissions are now blocked. Recheck durable state and policy.
        ensure!(!canceled(&cancel, &shutdown), "Power action canceled.");
        let work = verified_idle(&store, &shutdown).await?;
        ensure!(settings_allow(action).await?, "Power action is no longer enabled.");
        ensure!(!canceled(&cancel, &shutdown), "Power action canceled.");
        let permit =
            countdown.finish(Instant::now(), work).context("The queue is no longer idle")?;
        let _ = events.send(PowerEvent::Requesting(action));
        let request_cancel = cancel.clone();
        let request_shutdown = shutdown.clone();
        let (commitment, result) = tokio::task::spawn_blocking(move || {
            let result = if canceled(&request_cancel, &request_shutdown) {
                Err(anyhow::anyhow!("Power action canceled before the Windows request."))
            } else {
                power_action::execute(permit)
            };
            (commitment, result)
        })
        .await
        .context("join Windows power request")?;
        result?;
        match action {
            PowerAction::Shutdown => {
                let _ = events.send(PowerEvent::ShutdownRequested);
                // Windows accepts shutdown asynchronously. Keep admissions
                // frozen until process exit or a new acknowledgement signal.
                loop {
                    if *shutdown_canceled_ack.borrow_and_update() {
                        break;
                    }
                    if shutdown_canceled_ack.changed().await.is_err() {
                        // Dropping a UI sender must not silently reopen admission
                        // while Windows may still be shutting down.
                        std::mem::forget(commitment);
                        bail!("Shutdown acknowledgement channel closed; admission remains frozen.");
                    }
                }
                drop(commitment);
            }
            PowerAction::Sleep => {
                drop(commitment);
                let _ = events.send(PowerEvent::SleepReturned);
            }
            PowerAction::None => unreachable!(),
        }
        Ok::<_, anyhow::Error>(())
    }
    .await;
    if let Err(error) = result {
        tracing::warn!(%error, "after-queue power action stopped");
        let message = format!("{error:#}");
        let _ = events.send(if canceled(&cancel, &shutdown) {
            PowerEvent::Canceled(message)
        } else {
            PowerEvent::Failed(message)
        });
    }
}
