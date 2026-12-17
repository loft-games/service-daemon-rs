# Trigger middleware

`TriggerRunner` shares factories across events. A factory creates one mutable
middleware instance per dispatch. That instance survives retries and can hold
event-local state in `self`. A factory can capture shared configuration or
dependencies. The default factory list is empty. Registration is internal.

## Writing callbacks

Implement either or both methods of `TriggerMiddleware<P>`. The defaults
continue dispatch and perform no cleanup. The runner's private adapter handles
dynamic dispatch for heterogeneous layers.

```rust,ignore
use std::time::Instant;

#[derive(Default)]
struct Timing {
    started: Option<Instant>,
}

impl<P: Send + Sync> TriggerMiddleware<P> for Timing {
    async fn before(&mut self, ctx: &DispatchContext<P>) -> Decision {
        if ctx.attempt > 1 {
            tracing::info!(attempt = ctx.attempt, "Retrying handler");
        }
        self.started = Some(Instant::now());
        Decision::Continue
    }

    async fn after(&mut self, ctx: &DispatchContext<P>, outcome: &Outcome) {
        if let Some(started) = self.started.take() {
            tracing::info!(attempt = ctx.attempt, elapsed = ?started.elapsed(), ?outcome);
        }
    }
}
```

`DispatchContext<P>` provides read-only access to the trigger name, service and
source IDs, generation, instance sequence, message ID, payload, and one-based
attempt number. The runner owns the handler, policy and runtime counters.

## Attempt lifecycle

With two layers A and B, a transient handler failure followed by success runs
the following sequence within one `trigger` span.

```text
attempt 1    A.before   B.before   handler   B.after(Failed)    A.after(Failed)
backoff
attempt 2    A.before   B.before   handler   B.after(Success)   A.after(Success)
```

Each callback returns control to the runner. Two loops traverse the instances
in forward and reverse order. Only layers that returned `Decision::Continue`
receive `after` for that attempt.

| Decision from B | Handler | A receives | Dispatch result |
| --- | --- | --- | --- |
| `Continue` | Runs once | `Success` or `Failed(error)` | Retry policy applies to handler errors |
| `Skip` | Skipped | `Skipped` | Completed |
| `Fail(error)` | Skipped | `Failed(error)` | Error propagated immediately after cleanup |

`after` observes the attempt result before the runner records a retry or waits.
A layer that stops entry owns its own cleanup. Timeouts, task cancellation and
panics can interrupt any callback. Keep mandatory synchronous cleanup in `Drop`.

Run `cargo test -p service-daemon --lib trigger_runner::middleware_tests` to
check deep traversal, short circuits, retries, tracing, concurrent events and
cancellation through the runner.

[Back to Event Triggers](../guide/triggers.md)
