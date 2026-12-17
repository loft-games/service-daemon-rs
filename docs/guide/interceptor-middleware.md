# Trigger dispatch and middleware

`TriggerRunner` runs each event in a single tracing span. The message ID,
source, generation, and instance sequence identify the same event across
retries. Each handler attempt receives a fresh timestamp and shares the event's
payload through `Arc`.

The runner captures the effective retry policy and dispatch timeout when it
admits an event. The timeout covers the entire dispatch, including callbacks
and backoff. The concurrency permit stays with that dispatch until it ends.

When a handler returns an error, the runner finishes that attempt's callbacks,
records the failure, and waits for the retry delay. Shutdown or reload can
interrupt the wait. Exhausting the configured failure budget reports a
recoverable failure to the trigger service supervisor.

Middleware registration is internal. Applications can configure retry behavior
through [trigger policies](triggers.md) and implement `TriggerHost` for custom
event sources. See [Trigger middleware](../development/trigger-interceptors.md)
for the framework's callback contract.
