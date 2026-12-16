# Diagnostics and DaemonLayer

`service-daemon-rs` includes a diagnostic layer built on top of `tracing`. It extracts framework IDs from spans and writes structured log events for console output, file logging, and optional topology diagnostics. For the underlying design, see **[Architecture Overview](../architecture/internal-overview.md)**.

## 1. `DaemonLayer` pipeline

HighPriority execution and its performance controller require the separate
`high-priority` Cargo feature (disabled by default). Enable it on the dependency
before using `#[service(scheduling = HighPriority)]` or the equivalent trigger.
It observes framework-aware `sleep()` calls and can reload an instance onto
different execution resources, stopping repeated low-benefit interventions.
Service authors handle business continuity across reload; the framework does
not promise an absolute latency SLA. Core lifecycle snapshots and the
`diagnostics` topology feature do not require HighPriority.

Add `high-priority` to the `features` list of your existing `service-daemon`
dependency. There is no global public threshold setter. The initial feedback
path uses completed framework-aware sleep drift, not total business-cycle time
or queue backlog; a service without valid sleep observations cannot drive it.
Do not insert artificial sleeps or mandatory round markers just to feed policy.
Trigger concurrency scaling is a separate mechanism from runtime shard expansion.

A pause warning reports the instance, before/after metric when available,
placement, resource count, and reason. Insufficient evidence is not low benefit.
A timed-out policy generation arriving late does not rearm expansion; fresh
healthy evidence or an explicitly observed external reload can permit evaluation
again. These are resource-management semantics, not a lossless reload promise.
Routine HighPriority polling is TRACE-only. DEBUG reports changes in actual
intervention suppression, such as cooldown or the worker cap; normal operation
and waiting for samples do not fill the placement decision history. Intervention
requests and benefit evaluations remain at INFO, with pause and allocation
failures at WARN.
Maintainers can find the internal contract in
[HighPriority feedback control](../architecture/high-priority-feedback.md).

The subscriber captures each event and its span context once into a shared
unbounded queue. A background dispatcher drains available events in batches.
The console formats events with `tracing_subscriber::fmt::layer()` and uses a
lossy `tracing_appender::NonBlocking` writer on its own stderr thread. When the
file sink needs capacity, the dispatcher waits after offering the current
batch to the console. Later console events can therefore be delayed by file
backpressure.

- **`log_service`** (tag `__log__`) manages the console worker during daemon shutdown and restart.
- **`file_log_service`** (tag `__file_log__`, feature `file-logging`) forwards JSON lines to its own buffered writer and processes closed files on a separate archive thread.
- **`topology_collector`** (feature `diagnostics`) reads its own bounded broadcast stream to aggregate causal edges between services.

### Log levels

With `RUST_LOG` unset, `init_logging()` and `try_init_logging()` log INFO and
above to the console and DEBUG and above to files. TRACE is disabled by default.
Setting `RUST_LOG` applies the same `EnvFilter` directives to both outputs,
including target and span filters. For example,
`RUST_LOG='debug,my_app::wire=trace'` enables TRACE for the `my_app::wire` target
and DEBUG elsewhere.

For file output, call `enable_file_logging()` and include `__file_log__` when
selecting services by tag. With a custom subscriber, `DaemonLayer` feeds
the same shared queue for managed console, file and topology outputs. The
subscriber's filters apply to those outputs.

### Dispatch permit tracing

The opt-in `diagnostic-tracing` Cargo feature enables detailed runtime traces.
Add it to the `features` list for your `service-daemon` dependency and enable
TRACE for trigger dispatch when running the application.

```sh
RUST_LOG='info,service_daemon::core::trigger_runner::dispatch=trace' cargo run
```

If a trigger dispatch has to wait for a concurrency permit, the framework
emits `dispatch_permit_wait_started` on the first pending poll. When the permit
is acquired, `dispatch_permit_acquired` reports the elapsed time in `wait_us`.
Both traces carry the trigger name, service instance ID, and dispatch sequence.
The first trace also samples the number of available permits. Immediate
acquisitions skip both events.

### Enabling Diagnostics

**Standard initialization** (recommended for all binaries):

```rust
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    service_daemon::init_logging();

    let daemon = ServiceDaemon::builder().build();
    daemon.run().await;
    daemon.wait().await?;

    Ok(())
}
```

**Test environments** - use `try_init_logging()` to handle parallel test races:

```rust
#[tokio::test]
async fn my_test() {
    let _ = service_daemon::try_init_logging();
    // ... test logic
}
```

**Custom subscriber stacks** (Sentry, OpenTelemetry, etc.) - use `DaemonLayer` directly:

```rust
use service_daemon::DaemonLayer;
use tracing_subscriber::prelude::*;

tracing_subscriber::registry()
    .with(tracing_subscriber::EnvFilter::new("debug"))
    .with(DaemonLayer)
    .with(my_sentry_layer)
    .init();
```

### File logging

Enable the `file-logging` feature, then configure the file sink before starting
the daemon:

```rust
use service_daemon::{FileLogConfig, try_enable_file_logging};

try_enable_file_logging(FileLogConfig::default())?;
```

Framework and application events are written as JSON lines to `logs/latest.log`.
The writer checks the time policy after flushing a batch and hands the closed
file to the archive thread. The default interval is 8 hours with ±5% jitter
(7h36m–8h24m). Each new active file gets a new deadline. Startup can close an
expired file and a clean shutdown leaves the active file in place.

The archive thread splits a closed raw file at record boundaries. Its default
soft target is 100 MiB of uncompressed JSON lines per volume. A volume ends
at the first record boundary at or beyond the target, so an individual record
stays whole and `latest.log` can grow beyond the target.

On Unix, the rotation thread opens the next raw file when rotation is due.
The writer switches at a record boundary. The rotation thread flushes and
closes the old file, then publishes the new file at `latest.log` and makes
the old one available to the archive thread. Linux and macOS can exchange the
two paths atomically on filesystems that support it. The portable fallback
uses two renames, so readers opening `latest.log` may briefly find it absent.
The writer can keep using the new file in either case. On Windows, the file
writer completes the rotation itself.

### Compression and archives

| Stage | Default gzip level | When it runs |
| :--- | :--- | :--- |
| Fragment | 1 | After rotation closes the file. |
| Daily | 6 | At least 24 hours after the starting date ends, once all active fragments for that date have closed. A single fragment also gets recompressed. |
| Monthly | 9 | After the natural month ends and all discovered fragments for that month have reached daily archives. |

Dates use the container OS timezone. A fragment belongs to the date on which it
started, even if it contains records from after midnight. JSON timestamps stay
in UTC. `Daily` and `Hourly` rotation also use local calendar boundaries.
The daily archive delay starts at the next local midnight. If that midnight is
skipped, it starts at the exact time zone transition to the next valid local
time; if midnight occurs twice, it starts at the later occurrence.

Daily and monthly archives are decompressed and recompressed at their configured
levels. Monthly output is split into independent gzip files targeting 1GiB
(1,073,741,824 compressed bytes). Volumes end at line boundaries; a long record
or codec buffering can make a volume larger than the target.

Daily and monthly jobs each add a random delay of 0–30 minutes after becoming
eligible. Each subsequent monthly volume adds another independently sampled
0–30 minute delay after the preceding volume is published. The first volume uses
only the monthly start delay. These delays spread archive work across instances;
fragment compression starts immediately.

| Field in `FileLogConfig.archive` | Maximum random delay | Default |
| :--- | :--- | :--- |
| `daily_start_jitter` | Before a daily job | 30 minutes |
| `monthly_start_jitter` | Before a monthly job's first volume | 30 minutes |
| `monthly_volume_jitter` | Between monthly volumes | 30 minutes |

Set a field to `Duration::ZERO` to disable that delay. Deadlines survive restart
without resampling; an expired deadline resumes immediately. New settings apply
to new archive transactions. Existing transactions keep their saved deadlines
and volume-delay setting.

For example, keep the rotation defaults and set different archive delays:

```rust
use std::time::Duration;
use service_daemon::{FileLogConfig, try_enable_file_logging};

let mut config = FileLogConfig::new("logs", "application.log");
config.archive.daily_start_jitter = Duration::from_secs(10 * 60);
config.archive.monthly_start_jitter = Duration::from_secs(30 * 60);
config.archive.monthly_volume_jitter = Duration::from_secs(5 * 60);
try_enable_file_logging(config)?;
```

Other settings are on `FileLogConfig`: `rotation`, `rotation_jitter` and
`max_file_size` (`None` keeps a closed raw file in one fragment). Its `archive` field also holds
`fragment_compression_level`, `daily_compression_level`,
`monthly_compression_level`, `daily_archive_delay` and `monthly_volume_size`.
Gzip levels accept 0–9. `rotation_jitter` is a finite ratio in `[0, 1)` and applies
only to `Interval(Duration)` rotation.

`FileLogCompression::None` keeps rotation and skips compression and merging.
`RotationPolicy::Never` disables both rotation and archive maintenance. Archives
are not deleted by age or count.

### Filenames and recovery

With the default prefix, files look like this:

| File | Example |
| :--- | :--- |
| Active | `latest.log` |
| Closed raw file | `.latest.log.closed.2026-11-11-10-30-00.<uuid>` |
| Archive fragment | `latest.segment.2026-11-11-10-30-00-<uuid>.1.log.gz` |
| Daily archive | `latest.daily.2026-11-11.1.log.gz` |
| Monthly volume | `latest.monthly.2026-11.part0001.log.gz` |

`file_prefix` is the complete active filename. Custom extensions are preserved;
filenames without extensions stay extensionless. Late historical input creates
additional daily batches or monthly volumes. Completed archives are not rewritten.

Compression requires a protected log directory. See the
[file logging deployment requirements](../development/security-deployment.md#file-logging).

Back up the whole log directory, including `.latest.log.active.json` and
`.service-daemon-archive-v2/`. They contain the deadlines and recovery state.
Sources are kept until their output files have been published; a source spanning
several volumes stays until all of those volumes are complete. Failed jobs keep
their inputs for retry. Shutdown allows two seconds for archive work, then leaves
unfinished and future scheduled jobs for the next startup.

Legacy daily/hourly names, multi-member gzip files and `.needs-repack` markers
are imported automatically. Dates in legacy names are preserved. Natural-month
archives replace the old 30-day repack. Test an upgrade on a full directory copy
and keep the original for rollback; older binaries cannot recover the new state.
See [the archive implementation](../architecture/internal-overview.md#file-archive-processing)
for transaction and scheduling details.

### Errors and output format

`try_enable_file_logging()` returns configuration errors and rejects repeated
setup. `enable_file_logging()` prints those errors to stderr.

The file service accepts records that pass its filter while admission is open.
The dispatcher awaits capacity on the bounded file forwarding queue. The file
forwarding thread serializes events and waits for space on its lossless
`NonBlocking` writer queue. The writer combines records in a byte buffer
before writing the active file. The shared ingress queue can grow while
producers outpace the file writer. `file_log_status().pending_bytes` estimates
the bytes of admitted file events awaiting writer submission.

The writer retries open, write and rotation errors. The status reports
`storage_error`, `io_errors` and accepted `unwritten_records` when the writer
stops. Stderr summarizes changes once per second during operation and gives a
final summary at shutdown.

Queue admission keeps an event in process memory. A successful flush of the
write buffer places its JSON line in the OS file cache. Graceful shutdown
closes admission, drains the pipeline, waits for a background rotation already
in progress and syncs the active file.
`shutdown_synced` reports completion within the daemon's shutdown budget.
The archive thread syncs completed archive outputs before deleting a source.
Process crashes can lose queued records, and a power cut can lose raw file
writes before sync. Use one program owner for each active log file.

The default console formatter uses tracing's text format and enables ANSI on a
terminal. File output serializes `LogEvent` with UTC timestamps and no ANSI
codes. `LogEvent::timestamp` uses `jiff::Timestamp` and produces an RFC 3339
UTC string with up to nanosecond precision. Each line has
these keys:

| Key | JSON shape | Presence |
| :--- | :--- | :--- |
| `timestamp` | RFC 3339 UTC string | always |
| `level` | `"Error"`, `"Warn"`, `"Info"`, `"Debug"`, or `"Trace"` | always |
| `target` | string | always |
| `message` | string | always |
| `module_path` | string or `null` | always |
| `file` | string or `null` | always |
| `line` | integer or `null` | always |
| `service_instance_id`, `source_service_instance_id`, `message_id`, `trigger_instance_id`, `error_chain` | typed JSON value | omitted when unavailable |

### Log batch size

The dispatcher drains up to four times the configured batch size at once
(512 events by default). The same count sizes each bounded output queue and
the topology broadcast queue.

```rust
use std::num::NonZeroUsize;

use service_daemon::set_log_batch_size;

// Reduce batch size for a lightweight embedded daemon.
// Must be called BEFORE init_logging().
if let Some(batch_size) = NonZeroUsize::new(512) {
    if let Err(error) = set_log_batch_size(batch_size) {
        eprintln!("log batch size was not applied: {error}");
    }
}
service_daemon::init_logging();
```

## 2. Behavioral Topology (`diagnostics` feature)

When the `diagnostics` feature is enabled, you can activate the background topology collector. It observes message correlation across the system to build a live map of service interactions.

```rust
use service_daemon::{start_topology_collector, export_mermaid};

// 1. Start the background collector
start_topology_collector();

// ... run your daemon ...

// 2. Export the collected topology as a Mermaid diagram
if let Some(mermaid) = export_mermaid() {
    println!("System Topology:\n{}", mermaid);
}
```

On daemon shutdown, the framework also emits any collected topology through a
`tracing::info!` event with a `topology_mermaid` field. It does not write the
automatic export directly to stdout; the configured subscriber, console logger,
or file logger decides where that event is rendered. The topology can reveal
service names and causal relationships, so route it through the same log controls
as other diagnostics.

This is particularly useful for debugging complex "cascading" triggers where one event leads to a chain of reactions.

## 3. Runtime Pressure Baseline

The daemon keeps a runtime-pressure baseline for diagnostics. Public APIs expose a distilled read-only snapshot from that baseline, while the store, windows, evaluator, and recommendation model remain private.

Two low-level signals feed this baseline:

- **Service sleep drift**: `service_daemon::sleep(duration)` records `requested`, `elapsed`, and `drift = elapsed - requested` when the sleep completes. Reload and shutdown interruptions are counted separately and do not contribute drift.
- **Runtime heartbeat probes**: the framework runs low-frequency internal sleep probes on the daemon-owned Control runtime, on the host Standard body runtime, on each daemon-owned HighPriority runtime shard, and inside each Isolated private runtime generation.

The logical lanes are reported separately as `Control`, `Standard`, `HighPriority`, and `Isolated`. `Control` is an internal diagnostics/control-plane lane, not a user-facing `ServiceScheduling` option. `Standard` represents the host runtime body lane rather than the supervisor/control runtime.

HighPriority startup capacity is derived from the daemon's final declared `HighPriority` service/trigger entries before the initial shard is lazily created. After startup, internal HighPriority runtime control can use shard probe pressure to create additional HighPriority shards within the framework's worker cap and can request cooperative generation rollover. This is separate from advisory recommendations: disabling `SchedulingAdvisoryProfile` stops advisory log emission but does not disable HighPriority scale-out or placement decisions.

Generation outcome logs include a compact summary of sleep/probe observations, restart decisions, policy/effective restart delay, rate-limited restart state, termination, and the internal exit classification. Sleep drift is a wakeup-delay signal: it can be caused by executor pressure, OS scheduling, blocking tasks, I/O wake storms, or test-host load. It is not a CPU profiler and it does not trigger cross-mode migration.

### Public Diagnostics Snapshot

`DaemonInstanceHandle::diagnostics_snapshot()` returns a `DaemonDiagnosticsSnapshot`. The snapshot contains service summaries, generation summaries, logical lane summaries, HighPriority shard summaries, and a bounded recent HighPriority placement decision history.

- Service and generation records expose `declared_scheduling`, the static `ServiceScheduling` declaration generated by `#[service]` or `#[trigger]`.
- Service and generation records also expose the actual `runtime_lane`, optional `high_priority_shard_id`, and optional HighPriority placement decision. For `Standard` and `Isolated`, the shard field is `None`.
- Generation-detail records are bounded to the most recent 1024 generations per service; service and lane aggregates continue accumulating across evicted generation details.
- Lane records expose `DiagnosticRuntimeLane`, including the internal `Control` diagnostics lane for observation-only aggregates.
- HighPriority shard records expose runtime-probe observation aggregates and pressure state per shard. Daemon runtime snapshots expose the companion capacity facts: shard id, worker threads, creation time, active generation count, assigned instance count, and pressure state.
- HighPriority placement decisions include decision kind and reason, such as least-loaded placement, scale-out, policy rollover, cooldown suppression, max-capacity suppression, global-pressure suppression, or insufficient samples.
- Observation stats expose completed/interrupted counts plus total/avg/max/last drift in milliseconds.
- Lifecycle stats expose reload, restart, backoff, rate-limited restart, termination, exit-kind counters, last exit kind, last policy/effective restart delay, and last restart decision.
- Shutdown boundary stats expose bounded shutdown outcomes for isolated runtime join and trigger dispatch drain, including completed/timed-out/panicked counters, residual work, and the last boundary outcome/action.
- Provider failure stats expose provider-init terminal failures in service, generation, and lane aggregates, including failure kind counters, source kind counters, runtime phase counters, resolve boundary counters, retry diagnostics presence, and last observed provider failure facts.
- Daemon-level snapshots retain a bounded recent `provider_failures` list with provider name, runtime phase, resolve boundary, source kind, failure kind, error summary, and retry diagnostics when available.
- Trigger services use the same lifecycle counters: retry exhaustion and dispatch infrastructure errors appear as recoverable exits, while dispatch panics appear as panic exits.
- Standard service and Standard lane records may include read-only `DiagnosticInterpretation` entries with a label, confidence, and investigation hints.
- Snapshot reads are side-effect free: they do not emit advisory logs, mutate the diagnostics store, reload/restart services, scale out HighPriority shards, or change body placement.

The public snapshot is a distilled read model. It does not expose `DiagnosticsStore`, diagnostics windows, recommendation fingerprints, evaluator thresholds, or mutation paths.

### Runtime Facts and Readiness Snapshots

Use runtime facts for health endpoints, debug pages, or operational checks that
need current daemon state:

```rust
let runtime = daemon.runtime();
let readiness = daemon.runtime_readiness();
let services = daemon.runtime_services();
let trigger = trigger_instance.trigger_runtime();
```

`DaemonRuntimeSnapshot` reports daemon identity, uptime, shutdown state, and
registered service/trigger counts. `ServiceRuntimeSnapshot` reports service
identity, declared scheduling, lifecycle status, generation, restart count, and
recent lifecycle timing/error facts. `ReadinessSnapshot` groups services by
status and carries recent errors. It does not compute an `is_ready` or degraded
verdict; applications map the grouped facts to their own readiness contract.

Wall-clock timestamps in runtime snapshots and `TriggerMessage` use
`jiff::Timestamp`. When migrating from `chrono::DateTime<Utc>`, update explicit
type annotations and use `jiff::Timestamp::now()` to capture the current instant.
For local calendar access, convert a timestamp with
`to_zoned_datetime(jiff::tz::TimeZone::system())`. Uptime and elapsed durations
continue to use `std::time::Duration`.

Trigger handlers can read self-scoped pressure without receiving a daemon-wide handle:

```rust
async fn on_event(ctx: TriggerContext<MyEvent>) -> anyhow::Result<()> {
    if let Some(pressure) = ctx.pressure()
        && pressure.in_flight >= pressure.current_limit
    {
        // Application code may skip optional work based on read-only facts.
    }
    Ok(())
}
```

Trigger runtime snapshots include `in_flight`, `current_limit`,
`available_permits`, dispatch/retry counters, recent success/error timestamps,
and optional streaming pressure counters. They do not include application
payloads, private application keys, or runtime handles.

Runtime snapshots are read-only. A trigger that wants to react to pressure can
submit a temporary overlay with
`TriggerContext::request_policy_overlay(...)`; see
[Queue concurrency](triggers.md#7-queue-concurrency-async-dispatch).

### Lifecycle Facts and Restart Decisions

`last_exit_kind` describes why the previous recorded generation ended. `last_restart_decision` describes the most recent restart path the supervisor actually entered. Keeping these facts separate avoids making users infer restart meaning from delay values alone.

- Service generations that return `Ok(())` without a shutdown or reload control signal record `DiagnosticGenerationExitKind::NormalExit` and `DiagnosticRestartDecisionKind::BackoffNormalExit`.
- Reload restarts record `DiagnosticRestartDecisionKind::Immediate`.
- Recoverable service errors, trigger retry exhaustion, and trigger dispatch infrastructure failures record `BackoffRecoverableError`.
- Service panics and trigger dispatch panics record `BackoffPanic`.
- Isolated thread/runtime/bridge startup failures record `BackoffIsolatedStartupFailure`.
- Internal supervisor consistency failures record `BackoffInternalSupervisorError`.
- Shutdown, fatal service errors, and provider-init terminal errors do not create a synthetic restart decision.

Provider-init terminal errors remain coarse in lifecycle/status summaries (`ProviderInitError` as the lifecycle exit kind), while provider failure diagnostics are available as structured snapshot facts. They include runtime phase, generated wrapper boundary, typed source kind, failure kind, and retry-timeout details (`attempts`, elapsed time, last delay, and a bounded recent-error list). Those fields are diagnostic facts only: they do not expose retry controls, mutate providers, or change daemon shutdown behavior.

These fields are observation facts. They do not request a restart, override `RestartPolicy`, or make recommendations executable.

### Snapshot-to-Exporter Boundary

Metrics exporters should be thin adapters over `DaemonDiagnosticsSnapshot`: read the snapshot, map typed fields to vendor names/units/labels, and publish without mutating daemon state. The core runtime intentionally does not ship a Prometheus or OpenTelemetry schema here.

Exporter adapters should treat `#[non_exhaustive]` diagnostics enums defensively, control label cardinality, and account for bounded generation-detail retention. Service and lane aggregates are suitable for cumulative export; generation-level export should be understood as a recent bounded view rather than an infinite event log.

### Read-only Diagnostic Interpretations

The snapshot includes a small interpretation layer on top of the raw counters. It is meant to help humans read Standard runtime symptoms, not to identify a definitive culprit or issue commands.

Interpretation labels include low-sample suppression, host-runtime wake-delay suspicion, service-local wake-delay suspicion, service impacted by Standard lane pressure, blocking-risk suspicion, wake-storm suspicion, and lifecycle instability. Each interpretation carries `DiagnosticConfidence` and `DiagnosticRecommendationHint` values such as continue observing, investigate the host runtime, check blocking work, add business tracing, consider changing the source-level declared mode in a later code change, or investigate lifecycle instability first.

The Standard lane uses runtime heartbeat probe drift to label host-runtime wake delay and wake-storm symptoms. Declared Standard services use their own `service_daemon::sleep()` drift and lifecycle counters to label service-local wake delay, Standard lane impact, blocking risk, wake storm, or lifecycle instability. Lifecycle instability takes precedence over placement-like hints because repeated restarts, panics, fatal errors, or provider init failures are stronger signals than wake-delay interpretation.

These interpretations are still read-only snapshot metadata. They do not read or drive the adaptive scheduling recommendation loop, do not expose public thresholds/windows/samplers, do not configure the host Tokio runtime, and do not trigger reload, restart, remap, worker-count changes, or mode migration.

### Scheduling Advisory Recommendations

The daemon also runs a low-frequency internal analyzer on the control runtime. It samples the diagnostics store into short windows, suppresses low-sample observations, and emits structured `tracing` recommendations only when the recommendation fingerprint changes.

These recommendations are advisory. They can report:

- Standard lane pressure when runtime probe drift is sustained.
- An impacted Standard service when service-level sleep drift is high, without declaring that service to be the culprit.
- Control-plane pressure as an investigation signal, never as a body migration command.
- HighPriority saturation as a warning, not as permission to move more services into HighPriority.
- Isolated resource pressure when isolated startup failures or rate-limited restarts appear.
- Lifecycle instability when restart/backoff signals are high, which suppresses placement-like advice.

The analyzer does not expose a public metrics schema, does not change the declared service scheduling mode, and does not drive HighPriority runtime control decisions. HighPriority scale-out and rollover are handled by the internal HighPriority control loop, not by the advisory analyzer.

The default `SchedulingAdvisoryProfile` keeps this advisory loop enabled. To suppress advisory emission without changing lifecycle or body placement, configure the daemon explicitly:

```rust,ignore
use service_daemon::{SchedulingAdvisoryProfile, ServiceDaemon};

let daemon = ServiceDaemon::builder()
    .with_scheduling_advisory_profile(SchedulingAdvisoryProfile::disabled())
    .build();
```

### Restart and Recovery Signals

When a service generation restarts after a recoverable failure, structured logs include the failure kind, restart decision kind, configured policy delay, effective restart delay, whether the internal storm guard extended the delay, and the number of failures currently visible in the storm window. Lifecycle snapshots track the same last restart decision plus rate-limited restart counts and the last policy/effective delay pair.

For triggers, retry exhaustion and dispatch infrastructure failures use those same restart/recovery signals. A dispatch panic is classified as a panic exit and a panic backoff restart decision, so the `panic` counter, `last_exit_kind`, and `last_restart_decision` distinguish it from ordinary recoverable exhaustion.

Log fields remain diagnostic only. They do not change trigger retry semantics or expose internal recommendation state beyond the public snapshot read model.

## 4. What to Look For

With a custom subscriber, enable a single console renderer to avoid duplicate
output. The default subscriber already installs the asynchronous stderr writer.

Once enabled, you will see structured diagnostic signals in your logs:

### Service Transitions

Logs will include the exact millisecond a service moves between states written through the shared lifecycle plane:

- `Initializing -> Healthy`: Startup handshake successful.
- `NeedReload -> Terminated`: The reloading generation acknowledged cleanup and exited.

For reloads specifically, user code may observe `state() == NeedReload` as soon as the supervisor cancels the generation's reload token. That service-local observation can happen before a separate `Healthy -> NeedReload` write appears in the shared status map.

### Scaling & Pressure Metrics

For triggers with elastic scaling, `DaemonLayer` reports:

- **`current_limit`**: The current concurrency semaphore size.
- **`pressure_ratio`**: A decimal representing how saturated the trigger is.
- **`shadow_permits`**: When scaling down, this shows how many permits are currently ignored by the runner.

### Causal Correlation IDs

Every log event inside a service or trigger Span is automatically tagged with:

- **`service_instance_id`**: The `ServiceInstanceId` of the service instance that produced the event.
- **`source_service_instance_id`**: The `ServiceInstanceId` of the service instance that originally emitted the event, when available.
- **`message_id`**: The globally unique **UUID v7** (time-ordered) of the event that triggered this handler.
- **`trigger_instance_id`**: A composite identifier (`svcinst#<uuid>:<seq>`) that uniquely identifies this trigger invocation generation.

These IDs are `None` for log events outside a service context (e.g., daemon initialization).

- `Panic Counts`: Persistent failure counters.

[Back to README](../../README.md)
