# Causal tracing in asynchronous chains

In an event-driven system, one trigger handler can fan out, enqueue work, or publish follow-up events. Parent-child spans alone do not fully describe that relationship once execution crosses queues or service boundaries. `service-daemon-rs` records a small causal identity on each event so logs and diagnostics can reconstruct the chain.

## 1. Event identity

Each event carries the fields needed to identify where it came from and which handler is processing it:

1. **MessageId** (`Uuid` v7): a time-ordered unique ID for the event.
2. **source_service_instance_id** (`ServiceInstanceId`): the managed service instance that published the event. Handler metadata uses the nil ID when the source is unknown. Structured logs omit unknown sources and topology records no corresponding edge.
3. **Trigger invocation identity**:
   - **service_instance_id** (`ServiceInstanceId`): the trigger service instance currently handling the event.
   - **instance_seq** (`u64`): a monotonic sequence number for the current trigger invocation.

Together, `service_instance_id` and `instance_seq` form the **TriggerInstanceId**, a runtime identity for one trigger invocation.

## 2. Propagation

When a service runs, the `ServiceSupervisor` creates a `tracing::Span` with the service identity. When a trigger handler runs, the `TriggerRunner` creates a nested span with the incoming `message_id` and the current `instance_seq`. `DaemonLayer` reads those span fields and attaches them to emitted log events.

Queue triggers receive the message ID and source with each payload. Every trigger that receives the same publication sees the same identity, even when other messages have already been sent. A `notify_waiters()` call likewise shares one identity among the waiters it wakes. When a managed handler publishes a follow-up event, that publication gets a new message ID and records the publishing handler's service instance.

A channel wrapped with `TrackedSender::from_sender()` carries raw payloads and cannot identify their source. Triggers assign a message ID at dispatch for events that arrive without one.

## 3. Why this matters

The causal identity lets diagnostics:

- group side effects that came from the same event;
- identify the publishing service for each tracked event;
- connect logs and trigger executions without relying on string-based correlation IDs.

[Back to README](../../README.md)
