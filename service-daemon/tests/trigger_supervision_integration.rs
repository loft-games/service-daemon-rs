#[path = "support/provider_context.rs"]
mod provider_context;

use service_daemon::{
    DaemonInstanceHandle, DiagnosticGenerationExitKind, DiagnosticLifecycleStats,
    DiagnosticProviderFailureBoundaryKind, DiagnosticProviderFailureRuntimePhase,
    DiagnosticProviderFailureSourceKind, DiagnosticRestartDecisionKind, ProviderError, Registry,
    RestartPolicy, ServiceDaemon, ServiceDiagnosticsSnapshot, TT::*, provider, trigger,
};
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;
use tokio::sync::Notify;
use tokio::time::timeout;

static RETRY_EXHAUSTION_ATTEMPTS: AtomicUsize = AtomicUsize::new(0);
static PANIC_DISPATCH_ATTEMPTS: AtomicUsize = AtomicUsize::new(0);
static TRIGGER_FATAL_PROVIDER_CALLED: AtomicBool = AtomicBool::new(false);
static TRIGGER_DISPATCH_FATAL_PROVIDER_CALLED: AtomicBool = AtomicBool::new(false);
static TOPIC_HOST_QUEUE_SMOKE_RECEIVED: AtomicBool = AtomicBool::new(false);
static SHUTDOWN_INFLIGHT_STARTED: LazyLock<Arc<Notify>> = LazyLock::new(|| Arc::new(Notify::new()));

#[cfg(feature = "cron")]
static CRON_STARTED: LazyLock<Arc<Notify>> = LazyLock::new(|| Arc::new(Notify::new()));

#[cfg(feature = "cron")]
#[derive(Clone)]
#[provider("* * * * * *")]
pub struct CronSmokeSchedule(pub String);

#[cfg(feature = "cron")]
#[trigger(Cron(CronSmokeSchedule), tags = ["__test_cron_host_shutdown__"])]
async fn cron_host_shutdown_trigger() -> anyhow::Result<()> {
    CRON_STARTED.notify_one();
    service_daemon::wait_shutdown().await;
    Ok(())
}

#[cfg(feature = "cron")]
#[tokio::test]
async fn cron_host_dispatches_through_the_runner_and_shuts_down() -> anyhow::Result<()> {
    let daemon = ServiceDaemon::builder()
        .with_registry(
            Registry::builder()
                .with_tag("__test_cron_host_shutdown__")
                .build(),
        )
        .with_restart_policy(phase9_policy())
        .build();
    let cancel = daemon.cancel_token();
    daemon.run().await;
    let started = timeout(Duration::from_secs(5), CRON_STARTED.notified()).await;
    cancel.cancel();
    timeout(Duration::from_secs(5), daemon.wait()).await??;
    started?;

    let service = daemon
        .diagnostics_snapshot()
        .services
        .into_iter()
        .find(|service| service.service_name == "cron_host_shutdown_trigger")
        .expect("cron trigger diagnostics should be recorded");
    assert_eq!(service.aggregate.lifecycle.recoverable_error, 0);
    assert_eq!(service.aggregate.lifecycle.panic, 0);
    assert_eq!(service.aggregate.lifecycle.last_restart_decision, None);
    Ok(())
}

#[provider(Notify)]
pub struct RetryExhaustionSignal;

#[trigger(
    Event(RetryExhaustionSignal),
    tags = ["__test_trigger_retry_exhaustion_supervision__"]
)]
async fn retry_exhaustion_trigger() -> anyhow::Result<()> {
    RETRY_EXHAUSTION_ATTEMPTS.fetch_add(1, Ordering::SeqCst);
    Err(anyhow::anyhow!("retry exhaustion integration failure"))
}

#[provider(Notify)]
pub struct PanicDispatchSignal;

#[trigger(
    Event(PanicDispatchSignal),
    tags = ["__test_trigger_panic_supervision__"]
)]
async fn panic_dispatch_trigger() -> anyhow::Result<()> {
    PANIC_DISPATCH_ATTEMPTS.fetch_add(1, Ordering::SeqCst);
    panic!("trigger dispatch panic integration failure");
}

#[derive(Clone, Default)]
pub struct TriggerFatalConfig;

#[provider]
async fn trigger_fatal_config() -> std::result::Result<TriggerFatalConfig, ProviderError> {
    TRIGGER_FATAL_PROVIDER_CALLED.store(true, Ordering::SeqCst);
    Err(ProviderError::Fatal(
        "trigger provider fatal integration failure".to_string(),
    ))
}

#[provider(Notify)]
pub struct ProviderFailureSignal;

#[trigger(
    Event(ProviderFailureSignal),
    tags = ["__test_trigger_provider_init_supervision__"]
)]
async fn provider_init_failure_trigger(_config: Arc<TriggerFatalConfig>) -> anyhow::Result<()> {
    Ok(())
}

#[derive(Clone, Default)]
pub struct TriggerDispatchFatalConfig;

#[provider]
async fn trigger_dispatch_fatal_config()
-> std::result::Result<TriggerDispatchFatalConfig, ProviderError> {
    TRIGGER_DISPATCH_FATAL_PROVIDER_CALLED.store(true, Ordering::SeqCst);
    Err(ProviderError::Fatal(
        "trigger dispatch provider fatal integration failure".to_string(),
    ))
}

#[provider(Notify)]
pub struct DispatchProviderFailureSignal;

#[trigger(
    Event(DispatchProviderFailureSignal),
    tags = ["__test_trigger_dispatch_provider_failure__"]
)]
async fn dispatch_provider_failure_trigger() -> anyhow::Result<()> {
    let _config = TriggerDispatchFatalConfig::resolve().await?;
    Ok(())
}

#[provider(Notify)]
pub struct ShutdownInFlightSignal;

#[trigger(
    Event(ShutdownInFlightSignal),
    tags = ["__test_trigger_shutdown_inflight_supervision__"]
)]
async fn shutdown_inflight_trigger() -> anyhow::Result<()> {
    SHUTDOWN_INFLIGHT_STARTED.notify_one();
    futures::future::pending::<()>().await;
    Ok(())
}

#[provider(Queue(String))]
pub struct TopicHostSmokeQueue;

#[trigger(
    Queue(TopicHostSmokeQueue),
    tags = ["__test_topic_host_queue_smoke__"]
)]
async fn topic_host_queue_smoke_trigger(payload: String) -> anyhow::Result<()> {
    if payload == "topic-host-queue-smoke" {
        TOPIC_HOST_QUEUE_SMOKE_RECEIVED.store(true, Ordering::SeqCst);
    }
    Ok(())
}

fn phase9_policy() -> RestartPolicy {
    RestartPolicy::builder()
        .initial_delay(Duration::from_millis(10))
        .max_delay(Duration::from_millis(20))
        .jitter_factor(0.0)
        .trigger_max_retries(1)
        .wave_spawn_timeout(Duration::from_millis(200))
        .wave_stop_timeout(Duration::from_millis(300))
        .provider_init_timeout(Duration::from_secs(1))
        .build()
}

async fn wait_for_service_lifecycle<F>(
    daemon: &DaemonInstanceHandle,
    service_name: &str,
    predicate: F,
) -> anyhow::Result<ServiceDiagnosticsSnapshot>
where
    F: Fn(&DiagnosticLifecycleStats) -> bool,
{
    timeout(Duration::from_secs(3), async {
        loop {
            if let Some(service) = daemon
                .diagnostics_snapshot()
                .services
                .into_iter()
                .find(|service| service.service_name == service_name)
                && predicate(&service.aggregate.lifecycle)
            {
                return service;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(Into::into)
}

#[tokio::test]
async fn test_topic_host_queue_trigger_dispatches_payload_without_downcast_panic()
-> anyhow::Result<()> {
    TOPIC_HOST_QUEUE_SMOKE_RECEIVED.store(false, Ordering::SeqCst);

    let daemon = ServiceDaemon::builder()
        .with_registry(
            Registry::builder()
                .with_tag("__test_topic_host_queue_smoke__")
                .build(),
        )
        .with_restart_policy(phase9_policy())
        .build();
    let cancel = daemon.cancel_token();
    daemon.run().await;

    timeout(Duration::from_secs(3), async {
        loop {
            if provider_context::published::<TopicHostSmokeQueue>(&daemon)
                .await
                .receiver_count()
                > 0
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Ok::<(), service_daemon::ProviderInitError>(())
    })
    .await??;

    provider_context::published::<TopicHostSmokeQueue>(&daemon)
        .await
        .push("topic-host-queue-smoke".to_owned())
        .expect("TopicHost smoke queue should have an active receiver");

    timeout(Duration::from_secs(3), async {
        while !TOPIC_HOST_QUEUE_SMOKE_RECEIVED.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;

    cancel.cancel();
    timeout(Duration::from_secs(5), daemon.wait()).await??;

    let service = daemon
        .diagnostics_snapshot()
        .services
        .into_iter()
        .find(|service| service.service_name == "topic_host_queue_smoke_trigger")
        .expect("trigger diagnostics should be recorded");
    assert_eq!(service.aggregate.lifecycle.recoverable_error, 0);
    assert_eq!(service.aggregate.lifecycle.panic, 0);

    Ok(())
}

#[tokio::test]
async fn test_trigger_dispatch_retry_exhaustion_restarts_and_records_diagnostics()
-> anyhow::Result<()> {
    RETRY_EXHAUSTION_ATTEMPTS.store(0, Ordering::SeqCst);

    let daemon = ServiceDaemon::builder()
        .with_registry(
            Registry::builder()
                .with_tag("__test_trigger_retry_exhaustion_supervision__")
                .build(),
        )
        .with_restart_policy(phase9_policy())
        .build();
    let cancel = daemon.cancel_token();
    daemon.run().await;
    tokio::time::sleep(Duration::from_millis(200)).await;

    provider_context::published::<RetryExhaustionSignal>(&daemon)
        .await
        .notify();

    let service = wait_for_service_lifecycle(&daemon, "retry_exhaustion_trigger", |lifecycle| {
        lifecycle.recoverable_error >= 1 && lifecycle.backoff_restart >= 1
    })
    .await?;

    cancel.cancel();
    timeout(Duration::from_secs(5), daemon.wait()).await??;

    assert!(RETRY_EXHAUSTION_ATTEMPTS.load(Ordering::SeqCst) >= 1);
    assert_eq!(service.aggregate.lifecycle.recoverable_error, 1);
    assert_eq!(
        service.aggregate.lifecycle.last_exit_kind,
        Some(DiagnosticGenerationExitKind::RecoverableError)
    );
    assert_eq!(
        service.aggregate.lifecycle.last_restart_decision,
        Some(DiagnosticRestartDecisionKind::BackoffRecoverableError)
    );

    Ok(())
}

#[tokio::test]
async fn test_trigger_dispatch_panic_restarts_and_records_panic_diagnostics() -> anyhow::Result<()>
{
    PANIC_DISPATCH_ATTEMPTS.store(0, Ordering::SeqCst);

    let daemon = ServiceDaemon::builder()
        .with_registry(
            Registry::builder()
                .with_tag("__test_trigger_panic_supervision__")
                .build(),
        )
        .with_restart_policy(phase9_policy())
        .build();
    let cancel = daemon.cancel_token();
    daemon.run().await;
    tokio::time::sleep(Duration::from_millis(200)).await;

    provider_context::published::<PanicDispatchSignal>(&daemon)
        .await
        .notify();

    let service = wait_for_service_lifecycle(&daemon, "panic_dispatch_trigger", |lifecycle| {
        lifecycle.panic >= 1 && lifecycle.backoff_restart >= 1
    })
    .await?;

    cancel.cancel();
    timeout(Duration::from_secs(5), daemon.wait()).await??;

    assert!(PANIC_DISPATCH_ATTEMPTS.load(Ordering::SeqCst) >= 1);
    assert_eq!(service.aggregate.lifecycle.panic, 1);
    assert_eq!(
        service.aggregate.lifecycle.last_exit_kind,
        Some(DiagnosticGenerationExitKind::Panic)
    );
    assert_eq!(
        service.aggregate.lifecycle.last_restart_decision,
        Some(DiagnosticRestartDecisionKind::BackoffPanic)
    );

    Ok(())
}

#[tokio::test]
async fn test_trigger_provider_dependency_init_failure_shuts_down_daemon() -> anyhow::Result<()> {
    TRIGGER_FATAL_PROVIDER_CALLED.store(false, Ordering::SeqCst);

    let daemon = ServiceDaemon::builder()
        .with_registry(
            Registry::builder()
                .with_tag("__test_trigger_provider_init_supervision__")
                .build(),
        )
        .with_restart_policy(phase9_policy())
        .build();
    let shutdown = daemon.cancel_token();
    daemon.run().await;

    timeout(Duration::from_secs(5), shutdown.cancelled()).await?;
    timeout(Duration::from_secs(5), daemon.wait()).await??;

    assert!(TRIGGER_FATAL_PROVIDER_CALLED.load(Ordering::SeqCst));
    let service = daemon
        .diagnostics_snapshot()
        .services
        .into_iter()
        .find(|service| service.service_name == "provider_init_failure_trigger")
        .expect("trigger diagnostics should be recorded");
    assert_eq!(service.aggregate.lifecycle.provider_init_error, 1);
    assert_eq!(
        service.aggregate.lifecycle.last_exit_kind,
        Some(DiagnosticGenerationExitKind::ProviderInitError)
    );
    assert_eq!(service.aggregate.lifecycle.last_restart_decision, None);
    let failure = service
        .aggregate
        .provider_failure
        .last_failure
        .as_ref()
        .expect("trigger provider failure should be projected");
    assert_eq!(failure.provider, "TriggerFatalConfig");
    assert_eq!(
        failure.phase,
        DiagnosticProviderFailureRuntimePhase::ServiceGenerationResolve
    );
    assert_eq!(
        failure.boundary,
        DiagnosticProviderFailureBoundaryKind::SnapshotResolve
    );
    assert_eq!(
        failure.source,
        DiagnosticProviderFailureSourceKind::UserProviderFatal
    );

    Ok(())
}

#[tokio::test]
async fn test_trigger_dispatch_provider_failure_projects_dispatch_phase() -> anyhow::Result<()> {
    TRIGGER_DISPATCH_FATAL_PROVIDER_CALLED.store(false, Ordering::SeqCst);

    let daemon = ServiceDaemon::builder()
        .with_registry(
            Registry::builder()
                .with_tag("__test_trigger_dispatch_provider_failure__")
                .build(),
        )
        .with_restart_policy(phase9_policy())
        .build();
    let cancel = daemon.cancel_token();
    daemon.run().await;
    tokio::time::sleep(Duration::from_millis(200)).await;

    provider_context::published::<DispatchProviderFailureSignal>(&daemon)
        .await
        .notify();

    let service =
        wait_for_service_lifecycle(&daemon, "dispatch_provider_failure_trigger", |lifecycle| {
            lifecycle.recoverable_error >= 1
        })
        .await?;

    cancel.cancel();
    timeout(Duration::from_secs(5), daemon.wait()).await??;

    assert!(TRIGGER_DISPATCH_FATAL_PROVIDER_CALLED.load(Ordering::SeqCst));
    let failure = service
        .aggregate
        .provider_failure
        .last_failure
        .as_ref()
        .expect("dispatch provider failure should be projected");
    assert_eq!(failure.provider, "TriggerDispatchFatalConfig");
    assert_eq!(
        failure.phase,
        DiagnosticProviderFailureRuntimePhase::TriggerDispatchResolve
    );
    assert_eq!(
        failure.boundary,
        DiagnosticProviderFailureBoundaryKind::SnapshotResolve
    );
    assert_eq!(
        failure.source,
        DiagnosticProviderFailureSourceKind::UserProviderFatal
    );

    Ok(())
}

#[tokio::test]
async fn test_trigger_shutdown_with_in_flight_dispatch_does_not_record_recoverable_failure()
-> anyhow::Result<()> {
    let daemon = ServiceDaemon::builder()
        .with_registry(
            Registry::builder()
                .with_tag("__test_trigger_shutdown_inflight_supervision__")
                .build(),
        )
        .with_restart_policy(phase9_policy())
        .build();
    let cancel = daemon.cancel_token();
    daemon.run().await;
    tokio::time::sleep(Duration::from_millis(200)).await;

    provider_context::published::<ShutdownInFlightSignal>(&daemon)
        .await
        .notify();
    timeout(Duration::from_secs(2), SHUTDOWN_INFLIGHT_STARTED.notified()).await?;

    cancel.cancel();
    timeout(Duration::from_secs(5), daemon.wait()).await??;

    let service = daemon
        .diagnostics_snapshot()
        .services
        .into_iter()
        .find(|service| service.service_name == "shutdown_inflight_trigger")
        .expect("trigger diagnostics should be recorded");
    assert_eq!(service.aggregate.lifecycle.recoverable_error, 0);
    assert_eq!(service.aggregate.lifecycle.panic, 0);
    assert!(
        matches!(
            service.aggregate.lifecycle.last_exit_kind,
            None | Some(DiagnosticGenerationExitKind::Shutdown)
        ),
        "shutdown-only trigger generations may stop before registering an exit snapshot, but must not be classified as recoverable failure or panic"
    );
    assert_eq!(service.aggregate.lifecycle.last_restart_decision, None);

    Ok(())
}

#[service_daemon::service(tags = ["__test_trigger_retry_exhaustion_supervision__"])]
async fn publish_retryexhaustionsignal(value: Arc<RetryExhaustionSignal>) -> anyhow::Result<()> {
    provider_context::publish(&value);
    service_daemon::done();
    service_daemon::wait_shutdown().await;
    Ok(())
}

#[service_daemon::service(tags = ["__test_trigger_panic_supervision__"])]
async fn publish_panicdispatchsignal(value: Arc<PanicDispatchSignal>) -> anyhow::Result<()> {
    provider_context::publish(&value);
    service_daemon::done();
    service_daemon::wait_shutdown().await;
    Ok(())
}

#[service_daemon::service(tags = ["__test_trigger_dispatch_provider_failure__"])]
async fn publish_dispatchproviderfailuresignal(
    value: Arc<DispatchProviderFailureSignal>,
) -> anyhow::Result<()> {
    provider_context::publish(&value);
    service_daemon::done();
    service_daemon::wait_shutdown().await;
    Ok(())
}

#[service_daemon::service(tags = ["__test_trigger_shutdown_inflight_supervision__"])]
async fn publish_shutdowninflightsignal(value: Arc<ShutdownInFlightSignal>) -> anyhow::Result<()> {
    provider_context::publish(&value);
    service_daemon::done();
    service_daemon::wait_shutdown().await;
    Ok(())
}

#[service_daemon::service(tags = ["__test_topic_host_queue_smoke__"])]
async fn publish_topic_queue(queue: Arc<TopicHostSmokeQueue>) -> anyhow::Result<()> {
    provider_context::publish(&queue);
    service_daemon::done();
    service_daemon::wait_shutdown().await;
    Ok(())
}
