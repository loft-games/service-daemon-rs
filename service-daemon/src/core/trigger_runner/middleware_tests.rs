use super::dispatch::{DispatchContext, InFlightDispatches};
use super::interceptors::{Decision, MiddlewareFactory, Outcome, TriggerMiddleware};
use super::*;
use futures::StreamExt;
use std::sync::Mutex;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::sync::{Barrier, Notify};

type Events = Arc<Mutex<Vec<(usize, u32, &'static str)>>>;

struct Recorder {
    index: usize,
    events: Events,
    attempts: u32,
    stop: Option<Decision>,
}

impl TriggerMiddleware<()> for Recorder {
    async fn before(&mut self, ctx: &DispatchContext<()>) -> Decision {
        self.attempts += 1;
        assert_eq!(self.attempts, ctx.attempt);
        self.events
            .lock()
            .unwrap()
            .push((self.index, ctx.attempt, "before"));
        self.stop.take().unwrap_or(Decision::Continue)
    }

    async fn after(&mut self, ctx: &DispatchContext<()>, outcome: &Outcome) {
        let result = match outcome {
            Outcome::Success => "success",
            Outcome::Skipped => "skipped",
            Outcome::Failed(error) => {
                assert_eq!(error.to_string(), "failure");
                "failed"
            }
        };
        self.events
            .lock()
            .unwrap()
            .push((self.index, ctx.attempt, result));
    }
}

fn recorder(
    index: usize,
    events: &Events,
    stop: Option<fn() -> Decision>,
) -> Arc<dyn MiddlewareFactory<()>> {
    let events = events.clone();
    Arc::new(move || Recorder {
        index,
        events: events.clone(),
        attempts: 0,
        stop: stop.map(|decide| decide()),
    })
}

fn runner(handler: TriggerHandler<()>) -> TriggerRunner<()> {
    TriggerRunner::new(
        "middleware",
        ServiceInstanceId::new_v7(),
        handler,
        RestartPolicy::builder()
            .initial_delay(Duration::from_millis(1))
            .max_delay(Duration::from_millis(1))
            .trigger_max_retries(2)
            .build(),
        None,
    )
}

async fn dispatch_once(runner: &TriggerRunner<()>) -> dispatch::DispatchTaskOutcome {
    let mut tasks = InFlightDispatches::new();
    runner.dispatch((), None, &mut tasks).await.unwrap();
    let result = tasks.next().await.unwrap();
    assert_eq!(runner.semaphore.available_permits(), 1);
    result
}

#[tokio::test]
async fn deep_pipeline_enters_and_exits_in_order() {
    const DEPTH: usize = 10_000;
    let events = Events::default();
    let handler_events = events.clone();
    let mut runner = runner(Arc::new(move |_| {
        handler_events.lock().unwrap().push((DEPTH, 1, "handler"));
        Box::pin(async { Ok(()) })
    }));
    runner.middleware = (0..DEPTH)
        .map(|index| recorder(index, &events, None))
        .collect();
    dispatch_once(&runner).await.unwrap();
    let events = events.lock().unwrap();
    assert_eq!(events.len(), 2 * DEPTH + 1);
    assert_eq!(events[DEPTH], (DEPTH, 1, "handler"));
    for index in 0..DEPTH {
        assert_eq!(events[index], (index, 1, "before"));
        assert_eq!(events[2 * DEPTH - index], (index, 1, "success"));
    }
}

#[tokio::test]
async fn retries_reuse_instances_and_finish_each_attempt() {
    for exhausted in [false, true] {
        let events = Events::default();
        let calls = AtomicUsize::new(0);
        let mut runner = runner(Arc::new(move |_| {
            let first = calls.fetch_add(1, Ordering::Relaxed) == 0;
            Box::pin(async move {
                anyhow::ensure!(!first && !exhausted, "failure");
                Ok(())
            })
        }));
        runner.middleware = Arc::new([recorder(0, &events, None), recorder(1, &events, None)]);
        let result = dispatch_once(&runner).await;
        if exhausted {
            assert_eq!(
                result.unwrap_err().kind(),
                TriggerDispatchFailureKind::HandlerRetryExhausted
            );
        } else {
            result.unwrap();
        }
        let last = if exhausted { "failed" } else { "success" };
        assert_eq!(
            *events.lock().unwrap(),
            [
                (0, 1, "before"),
                (1, 1, "before"),
                (1, 1, "failed"),
                (0, 1, "failed"),
                (0, 2, "before"),
                (1, 2, "before"),
                (1, 2, last),
                (0, 2, last),
            ]
        );
    }
}

#[tokio::test]
async fn short_circuit_finishes_only_the_entered_prefix() {
    use crate::core::context::{__run_service_scope, DaemonResources, ServiceIdentity};
    use tokio_util::sync::CancellationToken;

    for fail in [false, true] {
        for index in [0, 1] {
            let events = Events::default();
            let stop: fn() -> Decision = if fail {
                || Decision::Fail(anyhow::anyhow!("failure"))
            } else {
                || Decision::Skip
            };
            let resources = DaemonResources::new();
            let id = ServiceInstanceId::new_v7();
            let identity = ServiceIdentity::new(
                id,
                "short_circuit",
                CancellationToken::new(),
                CancellationToken::new(),
            );
            let result = __run_service_scope(identity, resources.clone(), || async {
                let mut runner = TriggerRunner::new(
                    "short_circuit",
                    id,
                    Arc::new(|_| panic!("handler reached after short circuit")),
                    RestartPolicy::for_testing(),
                    None,
                );
                runner.middleware = (0..3)
                    .map(|i| recorder(i, &events, (i == index).then_some(stop)))
                    .collect();
                dispatch_once(&runner).await
            })
            .await;
            let pressure = resources
                .runtime_facts
                .trigger_snapshot(id)
                .unwrap()
                .pressure;
            assert_eq!(pressure.dispatched_total, 1);
            assert_eq!(pressure.retry_total, 0);
            assert_eq!(pressure.failed_total, u64::from(fail));
            assert_eq!(pressure.completed_total, u64::from(!fail));
            if fail {
                assert_eq!(
                    result.unwrap_err().kind(),
                    TriggerDispatchFailureKind::DispatchTaskError
                );
            } else {
                result.unwrap();
            }
            let mut expected = vec![(0, 1, "before")];
            if index == 1 {
                expected.push((1, 1, "before"));
                expected.push((0, 1, if fail { "failed" } else { "skipped" }));
            }
            assert_eq!(*events.lock().unwrap(), expected);
        }
    }
}

#[tokio::test]
async fn one_span_and_message_cover_all_attempts() {
    use tracing::Span;

    // Parallel tests can change the process-wide interest of the trigger callsite.
    const CHILD: &str = "SD_TEST_TRIGGER_MIDDLEWARE_SPAN";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "core::trigger_runner::middleware_tests::one_span_and_message_cover_all_attempts",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }

    struct TraceCheck(Arc<Mutex<Option<(Span, uuid::Uuid)>>>);

    impl TriggerMiddleware<()> for TraceCheck {
        async fn before(&mut self, ctx: &DispatchContext<()>) -> Decision {
            let span = Span::current();
            assert_eq!(span.metadata().unwrap().name(), "trigger");
            let mut first = self.0.lock().unwrap();
            let identity = first.get_or_insert_with(|| (span.clone(), ctx.message_id));
            assert_eq!(identity, &(span, ctx.message_id));
            Decision::Continue
        }

        async fn after(&mut self, ctx: &DispatchContext<()>, _: &Outcome) {
            assert_eq!(
                *self.0.lock().unwrap(),
                Some((Span::current(), ctx.message_id))
            );
        }
    }

    let _subscriber = tracing::subscriber::set_default(tracing_subscriber::registry());
    let identity = Arc::new(Mutex::new(None));
    let handler_identity = identity.clone();
    let calls = AtomicUsize::new(0);
    let mut runner = runner(Arc::new(move |ctx| {
        assert_eq!(
            *handler_identity.lock().unwrap(),
            Some((Span::current(), ctx.message.message_id))
        );
        let first = calls.fetch_add(1, Ordering::Relaxed) == 0;
        Box::pin(async move {
            anyhow::ensure!(!first, "retry");
            Ok(())
        })
    }));
    runner.middleware =
        Arc::new(
            [Arc::new(move || TraceCheck(identity.clone())) as Arc<dyn MiddlewareFactory<()>>],
        );
    dispatch_once(&runner).await.unwrap();
}

#[tokio::test]
async fn simultaneous_events_have_independent_instances() {
    struct PerEvent {
        barrier: Arc<Barrier>,
        message: Option<uuid::Uuid>,
    }

    impl TriggerMiddleware<()> for PerEvent {
        async fn before(&mut self, ctx: &DispatchContext<()>) -> Decision {
            assert!(self.message.replace(ctx.message_id).is_none());
            self.barrier.wait().await;
            Decision::Continue
        }

        async fn after(&mut self, ctx: &DispatchContext<()>, _: &Outcome) {
            assert_eq!(self.message.take(), Some(ctx.message_id));
        }
    }

    let barrier = Arc::new(Barrier::new(2));
    let mut runner = TriggerRunner::new(
        "concurrent",
        ServiceInstanceId::new_v7(),
        Arc::new(|_| Box::pin(async { Ok(()) })),
        RestartPolicy::default(),
        Some(ScalingPolicy::builder().initial_concurrency(2).build()),
    );
    runner.middleware = Arc::new([Arc::new(move || PerEvent {
        barrier: barrier.clone(),
        message: None,
    }) as Arc<dyn MiddlewareFactory<()>>]);
    tokio::time::timeout(Duration::from_secs(2), async {
        let mut tasks = InFlightDispatches::new();
        for _ in 0..2 {
            runner.dispatch((), None, &mut tasks).await.unwrap();
        }
        while let Some(result) = tasks.next().await {
            result.unwrap();
        }
    })
    .await
    .unwrap();
    assert_eq!(runner.semaphore.available_permits(), 2);
}

#[tokio::test]
async fn cancelling_pending_after_releases_event_resources() {
    struct Cleanup {
        entered: Arc<Notify>,
        _resource: tokio::sync::OwnedSemaphorePermit,
    }

    impl TriggerMiddleware<()> for Cleanup {
        async fn after(&mut self, _: &DispatchContext<()>, _: &Outcome) {
            self.entered.notify_one();
            std::future::pending::<()>().await;
        }
    }

    let entered = Arc::new(Notify::new());
    let resource = Arc::new(Semaphore::new(1));
    let mut runner = runner(Arc::new(|_| Box::pin(async { Ok(()) })));
    let signal = entered.clone();
    let available = resource.clone();
    runner.middleware = Arc::new([Arc::new(move || Cleanup {
        entered: signal.clone(),
        _resource: available.clone().try_acquire_owned().unwrap(),
    }) as Arc<dyn MiddlewareFactory<()>>]);
    let mut tasks = InFlightDispatches::new();
    runner.dispatch((), None, &mut tasks).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        entered.notified().await;
        assert_eq!(resource.available_permits(), 0);
        assert_eq!(runner.semaphore.available_permits(), 0);
        drop(tasks);
        let _resource = resource.acquire().await.unwrap();
        let _dispatch = runner.semaphore.acquire().await.unwrap();
    })
    .await
    .unwrap();
}
