use anyhow::{Error, Result};
use futures::future::BoxFuture;
use jiff::Timestamp;
use std::sync::Arc;
use tracing::{Instrument, info, warn};

use crate::core::context;
use crate::core::runtime_facts::TriggerRuntimeFactsHandle;
use crate::models::policy::{BackoffController, RestartPolicy};
use crate::models::trigger::{TriggerContext, TriggerHandler, TriggerMessage};

use super::dispatch::DispatchContext;
use super::failure::{TriggerDispatchFailure, TriggerDispatchFailureKind};

#[derive(Debug)]
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "Only test factories emit Skip and Fail until middleware registration opens"
    )
)]
pub(super) enum Decision {
    Continue,
    Skip,
    Fail(Error),
}

#[derive(Debug)]
pub(super) enum Outcome {
    Success,
    Skipped,
    Failed(Error),
}

/// One instance per event. Implement either callback with an ordinary `async fn`.
pub(super) trait TriggerMiddleware<P: Send + Sync>: Send + 'static {
    fn before(&mut self, _ctx: &DispatchContext<P>) -> impl Future<Output = Decision> + Send {
        std::future::ready(Decision::Continue)
    }

    fn after(
        &mut self,
        _ctx: &DispatchContext<P>,
        _outcome: &Outcome,
    ) -> impl Future<Output = ()> + Send {
        std::future::ready(())
    }
}

/// Erase only at the heterogeneous collection boundary.
pub(super) trait ErasedMiddleware<P>: Send {
    fn enter<'a>(&'a mut self, ctx: &'a DispatchContext<P>) -> BoxFuture<'a, Decision>;
    fn finish<'a>(
        &'a mut self,
        ctx: &'a DispatchContext<P>,
        outcome: &'a Outcome,
    ) -> BoxFuture<'a, ()>;
}

impl<P: Send + Sync, M: TriggerMiddleware<P>> ErasedMiddleware<P> for M {
    fn enter<'a>(&'a mut self, ctx: &'a DispatchContext<P>) -> BoxFuture<'a, Decision> {
        Box::pin(self.before(ctx))
    }

    fn finish<'a>(
        &'a mut self,
        ctx: &'a DispatchContext<P>,
        outcome: &'a Outcome,
    ) -> BoxFuture<'a, ()> {
        Box::pin(self.after(ctx, outcome))
    }
}

pub(super) trait MiddlewareFactory<P>: Send + Sync {
    fn create(&self) -> Box<dyn ErasedMiddleware<P>>;
}

impl<P, F, M> MiddlewareFactory<P> for F
where
    P: Send + Sync,
    F: Fn() -> M + Send + Sync,
    M: TriggerMiddleware<P>,
{
    fn create(&self) -> Box<dyn ErasedMiddleware<P>> {
        Box::new(self())
    }
}

pub(super) async fn run_dispatch<P: Send + Sync + 'static>(
    mut ctx: DispatchContext<P>,
    factories: &[Arc<dyn MiddlewareFactory<P>>],
    handler: TriggerHandler<P>,
    policy: RestartPolicy,
    runtime_facts: Option<&TriggerRuntimeFactsHandle>,
) -> Result<()> {
    let mid = ctx.message_id.as_u128();
    let span = tracing::info_span!(
        "trigger",
        name = %ctx.trigger_name,
        service_instance_id = %ctx.service_instance_id,
        source_service_instance_id = %ctx.source_service_instance_id,
        instance_seq = ctx.instance_seq,
        message_id = %ctx.message_id,
        mid_hi = (mid >> 64) as u64,
        mid_lo = mid as u64,
    );
    info!(parent: &span, "Trigger fired");

    async move {
        let mut middleware: Vec<_> = factories.iter().map(|factory| factory.create()).collect();
        let mut backoff = BackoffController::new(policy);
        loop {
            let error = match run_attempt(&ctx, &mut middleware, &handler).await? {
                Outcome::Success | Outcome::Skipped => return Ok(()),
                Outcome::Failed(error) => error,
            };
            if !record_retry_failure(&mut backoff, error, runtime_facts).await {
                return Ok(());
            }

            // Preserve the existing failure budget and interruptible final wait.
            if let Some(max) = policy.trigger_max_retries
                && backoff.attempt_count() >= max
            {
                warn!(
                    trigger = %ctx.trigger_name,
                    attempts = backoff.attempt_count(),
                    trigger_max_retries = max,
                    "Trigger handler exceeded max retry limit, giving up"
                );
                return Err(TriggerDispatchFailure::new(
                    TriggerDispatchFailureKind::HandlerRetryExhausted,
                    ctx.trigger_name,
                    ctx.service_instance_id,
                    Some(ctx.instance_seq),
                    Some(ctx.message_id),
                    format!("exceeded max retry limit ({max} attempts)"),
                )
                .into());
            }
            ctx.attempt = backoff.attempt_count().saturating_add(1);
        }
    }
    .instrument(span)
    .await
}

/// Only handler errors participate in retry. A middleware rejection ends the event.
async fn run_attempt<P: Send + Sync + 'static>(
    ctx: &DispatchContext<P>,
    middleware: &mut [Box<dyn ErasedMiddleware<P>>],
    handler: &TriggerHandler<P>,
) -> Result<Outcome> {
    let mut entered = 0;
    let mut decision = Decision::Continue;
    for layer in middleware.iter_mut() {
        decision = layer.enter(ctx).await;
        if !matches!(decision, Decision::Continue) {
            break;
        }
        entered += 1;
    }
    let outcome = match decision {
        Decision::Skip => Outcome::Skipped,
        Decision::Fail(error) => Outcome::Failed(error),
        Decision::Continue => {
            let trigger_ctx = TriggerContext::new(
                ctx.service_instance_id,
                ctx.generation,
                ctx.instance_seq,
                TriggerMessage {
                    message_id: ctx.message_id,
                    source_service_instance_id: ctx.source_service_instance_id,
                    timestamp: Timestamp::now(),
                    payload: ctx.payload.clone(),
                },
            );
            match handler(trigger_ctx).await {
                Ok(()) => Outcome::Success,
                Err(error) => Outcome::Failed(error),
            }
        }
    };
    for layer in middleware[..entered].iter_mut().rev() {
        layer.finish(ctx, &outcome).await;
    }
    match outcome {
        Outcome::Failed(error) if entered < middleware.len() => Err(error),
        outcome => Ok(outcome),
    }
}

/// Log the failure, record it in the backoff controller, and wait for the
/// computed delay. Returns `false` when reload or shutdown interrupts the wait.
async fn record_retry_failure(
    backoff: &mut BackoffController,
    error: Error,
    runtime_facts: Option<&TriggerRuntimeFactsHandle>,
) -> bool {
    let error_message = error.to_string();
    if let Some(runtime_facts) = runtime_facts {
        runtime_facts.record_retry(error_message.clone());
    }
    warn!(
        attempt = backoff.attempt_count().saturating_add(1),
        error = %error,
        "Trigger handler failed, scheduling retry"
    );
    backoff.record_failure();

    if context::is_shutdown() {
        warn!(error = %error, "Trigger handler retry aborted due to shutdown or reload");
        return false;
    }
    if !context::sleep(backoff.current_delay()).await {
        warn!(error = %error, "Trigger handler retry interrupted by shutdown or reload");
        return false;
    }
    true
}
