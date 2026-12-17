use anyhow::Result;
use futures::future::BoxFuture;
use futures::stream::FuturesUnordered;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::task::{JoinError, JoinHandle};
use tracing::warn;

use crate::core::context;
use crate::core::provider_init::{ProviderRuntimePhase, with_provider_runtime_phase};
use crate::core::runtime_facts::TriggerRuntimeFactsHandle;
use crate::models::service::ServiceInstanceId;
use uuid::Uuid;

use super::TriggerRunner;
use super::failure::{TriggerDispatchFailure, TriggerDispatchFailureKind};
use super::interceptors::run_dispatch;
use super::message_id::generate_message_id;

pub(super) type DispatchTaskOutcome = std::result::Result<(), TriggerDispatchFailure>;
pub(super) type InFlightDispatches = FuturesUnordered<BoxFuture<'static, DispatchTaskOutcome>>;

pub(super) struct AbortOnDropJoinHandle<T> {
    handle: JoinHandle<T>,
}

impl<T> AbortOnDropJoinHandle<T> {
    pub(super) fn new(handle: JoinHandle<T>) -> Self {
        Self { handle }
    }

    pub(super) async fn join(&mut self) -> std::result::Result<T, JoinError> {
        (&mut self.handle).await
    }
}

impl<T> Drop for AbortOnDropJoinHandle<T> {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

/// Read-only event metadata shared by both callbacks of a single attempt.
pub(super) struct DispatchContext<P> {
    /// One-based attempt number within this dispatch.
    pub attempt: u32,
    /// The `ServiceInstanceId` of the trigger service.
    pub service_instance_id: ServiceInstanceId,
    /// The emitting service instance ID, or the nil ID if the source is unknown.
    pub source_service_instance_id: ServiceInstanceId,
    /// Monotonically increasing sequence number within this trigger service.
    pub instance_seq: u64,
    /// Service generation that owns this dispatch.
    pub generation: u64,
    /// Globally unique identifier for this event instance (UUID v7, time-ordered).
    pub message_id: uuid::Uuid,
    /// Human-readable name of this trigger service (for logging/tracing).
    pub trigger_name: &'static str,
    /// The business payload, wrapped in `Arc` for cheap cloning across retries.
    pub payload: Arc<P>,
}

impl<P: Send + Sync + 'static> TriggerRunner<P> {
    /// Dispatch a single event asynchronously.
    ///
    /// Acquires a semaphore permit, then spawns the dispatch as an
    /// independent tokio task. The event loop does NOT block on completion,
    /// allowing it to immediately process the next event from `handle_step`.
    ///
    /// If the semaphore has no available permits, the event loop will wait
    /// here until a running handler finishes, providing natural backpressure.
    pub(super) async fn dispatch(
        &self,
        payload: P,
        identity: Option<(uuid::Uuid, ServiceInstanceId)>,
        in_flight: &mut InFlightDispatches,
    ) -> Result<()> {
        let seq = self.instance_counter.fetch_add(1, Ordering::Relaxed);
        let (message_id, source_service_instance_id) =
            identity.unwrap_or_else(|| (generate_message_id(), ServiceInstanceId::default()));
        if let Some(policy_overlays) = &self.policy_overlays {
            policy_overlays.apply_effective_concurrency(self.service_instance_id, self.generation);
        }

        let acquire_permit = self.semaphore.clone().acquire_owned();
        #[cfg(feature = "diagnostic-tracing")]
        let acquire_permit = async {
            use std::{
                future::{Future, poll_fn},
                time::Instant,
            };

            if !tracing::enabled!(tracing::Level::TRACE) {
                return acquire_permit.await;
            }

            tokio::pin!(acquire_permit);
            let mut wait_started = None;
            let result = poll_fn(|cx| {
                let poll = acquire_permit.as_mut().poll(cx);
                if poll.is_pending() && wait_started.is_none() {
                    wait_started = Some(Instant::now());
                    tracing::trace!(
                        name: "dispatch_permit_wait_started",
                        trigger = self.name,
                        service_instance_id = %self.service_instance_id,
                        seq,
                        available_permits = self.semaphore.available_permits(),
                        "trigger waiting for dispatch permit"
                    );
                }
                poll
            })
            .await;

            if let Some(started) = wait_started
                && result.is_ok()
            {
                tracing::trace!(
                    name: "dispatch_permit_acquired",
                    trigger = self.name,
                    service_instance_id = %self.service_instance_id,
                    seq,
                    wait_us = started.elapsed().as_micros() as u64,
                    "trigger acquired dispatch permit"
                );
            }
            result
        };
        let permit = acquire_permit.await.map_err(|error| {
            TriggerDispatchFailure::new(
                TriggerDispatchFailureKind::DispatchPermitAcquireFailed,
                self.name,
                self.service_instance_id,
                Some(seq),
                Some(message_id),
                format!("could not acquire dispatch permit: {error}"),
            )
        })?;
        if let Some(runtime_facts) = &self.runtime_facts {
            runtime_facts.record_dispatched();
        }
        let effective_policy = self
            .policy_overlays
            .as_ref()
            .map(|store| {
                context::effective_trigger_policy(
                    store,
                    self.service_instance_id,
                    self.generation,
                    self.base_policy,
                )
            })
            .unwrap_or_else(
                || crate::core::trigger_policy_overlay::EffectiveTriggerPolicy {
                    restart_policy: self.base_policy.restart_policy,
                    dispatch_timeout: None,
                },
            );

        let ctx = DispatchContext {
            attempt: 1,
            service_instance_id: self.service_instance_id,
            source_service_instance_id,
            instance_seq: seq,
            generation: self.generation,
            message_id,
            trigger_name: self.name,
            payload: Arc::new(payload),
        };

        let middleware = self.middleware.clone();
        let handler = self.handler.clone();
        let runtime_facts = self.runtime_facts.clone();
        let trigger_name = self.name;
        let service_instance_id = self.service_instance_id;
        let dispatch_timeout = effective_policy.dispatch_timeout;

        let dispatch_task = context::spawn_with_context(async move {
            let dispatch = with_provider_runtime_phase(
                ProviderRuntimePhase::TriggerDispatchResolve,
                run_dispatch(
                    ctx,
                    &middleware,
                    handler,
                    effective_policy.restart_policy,
                    runtime_facts.as_ref(),
                ),
            );
            let result = run_dispatch_with_timeout(
                dispatch,
                dispatch_timeout,
                trigger_name,
                service_instance_id,
                seq,
                message_id,
            )
            .await;
            drop(permit);
            result
        });

        in_flight.push(Self::observe_dispatch_task(
            trigger_name,
            service_instance_id,
            seq,
            message_id,
            self.runtime_facts.clone(),
            dispatch_task,
        ));

        Ok(())
    }

    pub(super) fn observe_dispatch_task(
        trigger_name: &'static str,
        service_instance_id: ServiceInstanceId,
        instance_seq: u64,
        message_id: Uuid,
        runtime_facts: Option<TriggerRuntimeFactsHandle>,
        handle: JoinHandle<anyhow::Result<()>>,
    ) -> BoxFuture<'static, DispatchTaskOutcome> {
        // The owner may drop the in-flight set before polling this observer.
        let mut handle = AbortOnDropJoinHandle::new(handle);
        Box::pin(async move {
            match handle.join().await {
                Ok(Ok(())) => {
                    if let Some(runtime_facts) = &runtime_facts {
                        runtime_facts.record_completed();
                    }
                    Ok(())
                }
                Ok(Err(error)) => match error.downcast::<TriggerDispatchFailure>() {
                    Ok(failure) => {
                        if let Some(runtime_facts) = &runtime_facts {
                            runtime_facts.record_failed(failure.to_string());
                        }
                        warn!(
                            trigger = %failure.trigger_name(),
                            service_instance_id = %failure.service_instance_id(),
                            instance_seq = ?failure.instance_seq(),
                            message_id = ?failure.message_id(),
                            trigger_failure_kind = %failure.kind().as_str(),
                            error = %failure,
                            "Dispatch completed with typed failure"
                        );
                        Err(failure)
                    }
                    Err(error) => {
                        let error_message = error.to_string();
                        let failure = TriggerDispatchFailure::new(
                            TriggerDispatchFailureKind::DispatchTaskError,
                            trigger_name,
                            service_instance_id,
                            Some(instance_seq),
                            Some(message_id),
                            error_message,
                        );
                        if let Some(runtime_facts) = &runtime_facts {
                            runtime_facts.record_failed(failure.to_string());
                        }
                        warn!(
                            trigger = %trigger_name,
                            service_instance_id = %service_instance_id,
                            instance_seq,
                            message_id = %message_id,
                            trigger_failure_kind = %failure.kind().as_str(),
                            error = %failure,
                            "Dispatch completed with error"
                        );
                        Err(failure)
                    }
                },
                Err(join_error) => {
                    let kind = if join_error.is_panic() {
                        TriggerDispatchFailureKind::DispatchTaskPanic
                    } else {
                        TriggerDispatchFailureKind::DispatchTaskCancelled
                    };
                    let failure = TriggerDispatchFailure::new(
                        kind,
                        trigger_name,
                        service_instance_id,
                        Some(instance_seq),
                        Some(message_id),
                        join_error.to_string(),
                    );
                    if let Some(runtime_facts) = &runtime_facts {
                        runtime_facts.record_failed(failure.to_string());
                    }
                    warn!(
                        trigger = %trigger_name,
                        service_instance_id = %service_instance_id,
                        instance_seq,
                        message_id = %message_id,
                        trigger_failure_kind = %failure.kind().as_str(),
                        error = %failure,
                        "Dispatch task did not complete normally"
                    );
                    Err(failure)
                }
            }
        })
    }
}

async fn run_dispatch_with_timeout(
    dispatch: impl std::future::Future<Output = anyhow::Result<()>>,
    timeout: Option<Duration>,
    trigger_name: &'static str,
    service_instance_id: ServiceInstanceId,
    instance_seq: u64,
    message_id: Uuid,
) -> anyhow::Result<()> {
    let Some(timeout) = timeout else {
        return dispatch.await;
    };
    match tokio::time::timeout(timeout, dispatch).await {
        Ok(result) => result,
        Err(_) => Err(TriggerDispatchFailure::new(
            TriggerDispatchFailureKind::DispatchTimedOut,
            trigger_name,
            service_instance_id,
            Some(instance_seq),
            Some(message_id),
            format!("dispatch did not complete within {timeout:?}"),
        )
        .into()),
    }
}
