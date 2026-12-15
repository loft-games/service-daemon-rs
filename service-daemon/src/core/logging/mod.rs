mod dispatch;
mod event;
mod layer;
pub(crate) mod model;
mod render;
mod services;

#[cfg(feature = "file-logging")]
mod archive;

#[cfg(feature = "file-logging")]
mod file;

#[cfg(feature = "file-logging")]
mod file_config;

#[cfg(feature = "file-logging")]
mod rotation;

pub use layer::DaemonLayer;
pub use model::{LogBatchSizeError, MAX_LOG_BATCH_SIZE, set_log_batch_size};

#[cfg(feature = "file-logging")]
pub use file::{FileLogStatus, enable_file_logging, file_log_status, try_enable_file_logging};
#[cfg(feature = "file-logging")]
pub use file_config::{
    FileLogArchiveConfig, FileLogCompression, FileLogConfig, FileLogConfigError, RotationPolicy,
};

use tracing_subscriber::prelude::*;

/// Installs the global tracing subscriber for console and file logging.
///
/// With `RUST_LOG` unset, the console logs INFO and above; files log DEBUG and
/// above. TRACE is disabled by default. Setting `RUST_LOG` applies the same
/// `EnvFilter` directives to both outputs, including target and span filters.
///
/// To add layers such as Sentry or OpenTelemetry, build a subscriber with
/// [`DaemonLayer`] and your own filters. The filter below applies to both outputs:
///
/// ```rust,ignore
/// use service_daemon::DaemonLayer;
/// use tracing_subscriber::prelude::*;
///
/// tracing_subscriber::registry()
///     .with(tracing_subscriber::EnvFilter::new("info"))
///     .with(DaemonLayer)
///     .with(my_sentry_layer)
///     .init();
/// ```
///
/// Enable file output separately with `enable_file_logging()`.
///
/// If a global tracing subscriber has already been set, this function logs a
/// warning through the existing subscriber and leaves it unchanged. Use
/// [`try_init_logging()`] when callers need to observe that condition.
pub fn init_logging() {
    if let Err(err) = try_init_logging() {
        tracing::warn!(
            error = %err,
            "init_logging skipped because a global tracing subscriber is already initialized"
        );
    }
}

/// Fallible variant of [`init_logging()`] for callers that need explicit
/// initialization status.
///
/// Returns `Err` instead of logging a warning when a global subscriber has
/// already been set. This is safe to call from multiple `#[tokio::test]`
/// functions running in parallel.
///
/// # Example
/// ```rust,ignore
/// #[tokio::test]
/// async fn my_test() {
///     let _ = service_daemon::try_init_logging();
///     // ... test logic
/// }
/// ```
pub fn try_init_logging() -> Result<(), tracing_subscriber::util::TryInitError> {
    use tracing_subscriber::EnvFilter;

    let (capture, filter) = match std::env::var("RUST_LOG") {
        Ok(directives) => (
            layer::CaptureLayer::All,
            EnvFilter::try_new(directives).unwrap_or_else(|_| EnvFilter::new("info")),
        ),
        Err(_) => (
            layer::CaptureLayer::DefaultLevels,
            EnvFilter::new(if cfg!(feature = "file-logging") {
                "debug"
            } else {
                "info"
            }),
        ),
    };
    services::init_with_console(|| {
        tracing_subscriber::registry()
            .with(capture.with_filter(filter))
            .try_init()
    })
}

#[cfg(test)]
mod tests {
    use super::model::{
        DEFAULT_BATCH_SIZE, LOG_QUEUE_BATCH_MULTIPLIER, LogBatchSizeError, LogEvent, LogLevel,
        MAX_LOG_BATCH_SIZE, MAX_LOG_QUEUE_CAPACITY, get_log_queue,
        log_queue_capacity_for_batch_size, set_log_batch_size_in, validate_log_batch_size,
    };
    use super::render::render_to_string;
    use super::*;
    use crate::models::{ServiceInstanceId, service::TriggerInstanceId};
    use jiff::Timestamp;
    use std::borrow::Cow;
    use std::num::NonZeroUsize;
    use std::sync::{Arc, OnceLock};
    use uuid::Uuid;

    #[test]
    fn init_logging_does_not_panic_when_global_subscriber_already_exists() {
        let _ = tracing::subscriber::set_global_default(tracing_subscriber::registry());

        let result = std::panic::catch_unwind(init_logging);

        assert!(result.is_ok());
    }

    #[test]
    fn log_batch_size_accepts_documented_maximum() {
        assert_eq!(validate_log_batch_size(MAX_LOG_BATCH_SIZE), Ok(()));
        assert_eq!(
            log_queue_capacity_for_batch_size(MAX_LOG_BATCH_SIZE),
            Ok(MAX_LOG_QUEUE_CAPACITY)
        );
    }

    #[test]
    fn log_batch_size_rejects_values_above_documented_maximum() {
        let requested = MAX_LOG_BATCH_SIZE + 1;
        assert_eq!(
            validate_log_batch_size(requested),
            Err(LogBatchSizeError::TooLarge {
                requested,
                max: MAX_LOG_BATCH_SIZE,
            })
        );
        assert_eq!(
            log_queue_capacity_for_batch_size(requested),
            Err(LogBatchSizeError::TooLarge {
                requested,
                max: MAX_LOG_BATCH_SIZE,
            })
        );
    }

    #[test]
    fn log_queue_capacity_is_derived_from_valid_batch_size() {
        assert_eq!(
            log_queue_capacity_for_batch_size(DEFAULT_BATCH_SIZE),
            Ok(DEFAULT_BATCH_SIZE * LOG_QUEUE_BATCH_MULTIPLIER)
        );
    }

    #[test]
    fn set_log_batch_size_in_rejects_duplicate_configuration() {
        let storage = OnceLock::new();
        let first = NonZeroUsize::new(256).unwrap();
        let second = NonZeroUsize::new(512).unwrap();

        assert_eq!(set_log_batch_size_in(&storage, false, first), Ok(()));
        assert_eq!(
            set_log_batch_size_in(&storage, false, second),
            Err(LogBatchSizeError::AlreadyInitialized {
                requested: 512,
                active: 256,
            })
        );
    }

    #[test]
    fn set_log_batch_size_in_rejects_late_configuration() {
        let storage = OnceLock::new();
        let requested = NonZeroUsize::new(512).unwrap();

        assert_eq!(
            set_log_batch_size_in(&storage, true, requested),
            Err(LogBatchSizeError::AlreadyInitialized {
                requested: 512,
                active: DEFAULT_BATCH_SIZE,
            })
        );
    }

    // -----------------------------------------------------------------------
    // Helper: build a synthetic LogEvent with specified fields for testing
    // -----------------------------------------------------------------------
    fn make_event(
        level: LogLevel,
        message: &str,
        service_instance_id: Option<ServiceInstanceId>,
        source_service_instance_id: Option<ServiceInstanceId>,
        message_id: Option<Uuid>,
        trigger_instance_id: Option<TriggerInstanceId>,
        error_chain: Option<&str>,
    ) -> LogEvent {
        LogEvent {
            timestamp: Timestamp::now(),
            level,
            target: Cow::Borrowed("test::target"),
            message: message.to_string(),
            module_path: None,
            file: None,
            line: None,
            service_instance_id,
            source_service_instance_id,
            message_id,
            trigger_instance_id,
            error_chain: error_chain.map(|s| s.to_string()),
        }
    }

    // =======================================================================
    // 5A: ConsoleRenderer ANSI color output tests
    // =======================================================================

    #[cfg(feature = "file-logging")]
    #[test]
    fn json_timestamps_preserve_utc_instants_and_nanoseconds() {
        for (input, expected) in [
            ("2026-09-14T20:30:45Z", "2026-09-14T20:30:45Z"),
            ("2026-09-15T04:30:45.123+08:00", "2026-09-14T20:30:45.123Z"),
            ("2026-09-14T20:30:45.123456Z", "2026-09-14T20:30:45.123456Z"),
            (
                "2026-09-14T20:30:45.123456789Z",
                "2026-09-14T20:30:45.123456789Z",
            ),
        ] {
            let mut event = make_event(LogLevel::Info, "timestamp", None, None, None, None, None);
            event.timestamp = input.parse().unwrap();
            let mut json = serde_json::to_value(&event).unwrap();
            assert_eq!(json["timestamp"], expected);
            let restored: LogEvent = serde_json::from_value(json.clone()).unwrap();
            assert_eq!(restored.timestamp, event.timestamp);

            // Existing JSONL files can contain an explicit numeric UTC offset.
            json["timestamp"] = serde_json::json!(input);
            let restored: LogEvent = serde_json::from_value(json).unwrap();
            assert_eq!(restored.timestamp, event.timestamp);
        }
    }

    #[cfg(unix)]
    #[test]
    fn render_timestamp_respects_process_timezone() {
        const CHILD_TZ: &str = "SD_LOG_RENDER_TEST_TZ";
        if let Ok(zone) = std::env::var(CHILD_TZ) {
            let mut event = make_event(LogLevel::Info, "timezone", None, None, None, None, None);
            event.timestamp = "2026-09-14T20:30:45.123Z".parse().unwrap();
            let original = event.timestamp;
            let output = render_to_string(&event);
            let timestamp = output.split_whitespace().next().unwrap();
            let expected = match zone.as_str() {
                "UTC0" => "2026-09-14T20:30:45.123+00:00",
                "CST-8" => "2026-09-15T04:30:45.123+08:00",
                _ => panic!("unexpected test timezone: {zone}"),
            };
            assert_eq!(timestamp, expected);
            assert_eq!(timestamp.parse::<Timestamp>().unwrap(), original);
            assert_eq!(event.timestamp, original);
            #[cfg(feature = "file-logging")]
            {
                let json: serde_json::Value =
                    serde_json::from_str(&super::render::format_event_json(&event)).unwrap();
                assert_eq!(json["timestamp"], "2026-09-14T20:30:45.123Z");
            }
            return;
        }

        // POSIX zones need no zoneinfo database. Each fresh process initializes
        // its own local timezone, without mutating the parallel test runner.
        for zone in ["UTC0", "CST-8"] {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "core::logging::tests::render_timestamp_respects_process_timezone",
                    "--nocapture",
                ])
                .env("TZ", zone)
                .env(CHILD_TZ, zone)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "timezone {zone}:\n{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
        }
    }

    #[test]
    fn render_info_level_contains_green_ansi_code() {
        let event = make_event(LogLevel::Info, "hello world", None, None, None, None, None);
        let output = render_to_string(&event);
        // Green foreground: \x1b[32m
        assert!(
            output.contains("\x1b[32m"),
            "INFO output should contain green ANSI code, got: {}",
            output
        );
        // Reset code: \x1b[0m
        assert!(
            output.contains("\x1b[0m"),
            "output should contain ANSI reset code"
        );
    }

    #[test]
    fn render_error_level_contains_red_ansi_code() {
        let event = make_event(
            LogLevel::Error,
            "something broke",
            None,
            None,
            None,
            None,
            None,
        );
        let output = render_to_string(&event);
        // Red foreground: \x1b[31m
        assert!(
            output.contains("\x1b[31m"),
            "ERROR output should contain red ANSI code, got: {}",
            output
        );
    }

    #[test]
    fn render_warn_level_contains_yellow_ansi_code() {
        let event = make_event(LogLevel::Warn, "caution", None, None, None, None, None);
        let output = render_to_string(&event);
        // Yellow foreground: \x1b[33m
        assert!(
            output.contains("\x1b[33m"),
            "WARN output should contain yellow ANSI code, got: {}",
            output
        );
    }

    #[test]
    fn render_debug_level_contains_cyan_ansi_code() {
        let event = make_event(
            LogLevel::Debug,
            "verbose detail",
            None,
            None,
            None,
            None,
            None,
        );
        let output = render_to_string(&event);
        assert!(
            output.contains("\x1b[36m"),
            "DEBUG output should contain cyan ANSI code, got: {}",
            output
        );
    }

    // =======================================================================
    // 5A continued: ID and error_chain rendering in console output
    // =======================================================================

    #[test]
    fn render_includes_service_instance_id_when_present() {
        let service_instance_id = ServiceInstanceId::new(uuid::Uuid::from_u128(123));
        let event = make_event(
            LogLevel::Info,
            "msg",
            Some(service_instance_id),
            None,
            None,
            None,
            None,
        );
        let output = render_to_string(&event);
        assert!(
            output.contains(&format!("service_instance_id={service_instance_id}")),
            "output should contain service_instance_id, got: {}",
            output
        );
    }

    #[test]
    fn render_includes_all_ids_when_present() {
        let service_instance_id = ServiceInstanceId::new(uuid::Uuid::from_u128(1));
        let trigger_service_instance_id = ServiceInstanceId::new(uuid::Uuid::from_u128(3));
        let test_iid = TriggerInstanceId::new(trigger_service_instance_id, 0);
        let msg_id = Uuid::parse_str("0195e342-8874-7065-a86d-3e6a457b0195").unwrap();
        let event = make_event(
            LogLevel::Info,
            "triggered",
            Some(service_instance_id),
            None,
            Some(msg_id),
            Some(test_iid),
            None,
        );
        let output = render_to_string(&event);
        assert!(
            output.contains(&format!("service_instance_id={service_instance_id}")),
            "missing service_instance_id"
        );
        assert!(
            output.contains("message_id=0195e342-8874-7065-a86d-3e6a457b0195"),
            "missing message_id"
        );
        assert!(
            output.contains(&format!("trigger_instance_id={test_iid}")),
            "missing trigger_instance_id, got: {}",
            output
        );
    }

    #[test]
    fn render_includes_error_chain_when_present() {
        let event = make_event(
            LogLevel::Error,
            "operation failed",
            None,
            None,
            None,
            None,
            Some("connection refused"),
        );
        let output = render_to_string(&event);
        assert!(
            output.contains("error=connection refused"),
            "output should contain error chain, got: {}",
            output
        );
    }

    #[test]
    fn render_omits_ids_when_none() {
        let event = make_event(LogLevel::Info, "init phase", None, None, None, None, None);
        let output = render_to_string(&event);
        assert!(
            !output.contains("service_instance_id="),
            "should not contain service_instance_id when None"
        );
        assert!(
            !output.contains("message_id="),
            "should not contain message_id when None"
        );
        assert!(
            !output.contains("trigger_instance_id="),
            "should not contain trigger_instance_id when None"
        );
        assert!(
            !output.contains("error="),
            "should not contain error when None"
        );
    }

    // =======================================================================
    // 5B: LogEvent ID propagation via DaemonLayer + Span context
    // =======================================================================

    /// Installs a temporary subscriber with DaemonLayer, runs the closure,
    /// and returns collected LogEvents from the broadcast queue.
    ///
    /// Uses `tracing::subscriber::with_default` for test isolation - does NOT
    /// set a global subscriber, so tests can run in parallel.
    fn collect_events_with_daemon_layer(f: impl FnOnce()) -> Vec<Arc<LogEvent>> {
        let mut rx = get_log_queue().tx.subscribe();

        // Drain any stale events from prior tests sharing the global queue
        while rx.try_recv().is_ok() {}

        let subscriber = tracing_subscriber::registry().with(DaemonLayer);

        tracing::subscriber::with_default(subscriber, f);
        if let Some(dispatcher) = super::dispatch::dispatcher() {
            let _ = dispatcher.barrier().blocking_recv();
        }

        // Collect only events produced during our closure
        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }
        events
    }

    #[test]
    fn daemon_layer_captures_service_instance_id_from_span() {
        let service_instance_id = ServiceInstanceId::new(uuid::Uuid::from_u128(42));
        let service_instance_id_field = service_instance_id.to_string();
        let events = collect_events_with_daemon_layer(|| {
            let span =
                tracing::info_span!("service", service_instance_id = service_instance_id_field);
            let _enter = span.enter();
            tracing::info!("svc_id_test_marker");
        });

        let event = events
            .iter()
            .find(|e| e.message.contains("svc_id_test_marker"))
            .expect("should have captured the event");

        assert_eq!(
            event.service_instance_id,
            Some(service_instance_id),
            "service_instance_id should be extracted from Span"
        );
    }

    #[test]
    fn daemon_layer_captures_message_id_from_nested_span() {
        let msg_id_str = "0195e342-8874-7065-a86d-3e6a457b0195";
        let msg_id = Uuid::parse_str(msg_id_str).unwrap();
        let outer_service_id = ServiceInstanceId::new(uuid::Uuid::from_u128(1)).to_string();
        let trigger_service_id = ServiceInstanceId::new(uuid::Uuid::from_u128(2));
        let trigger_service_id_field = trigger_service_id.to_string();

        let events = collect_events_with_daemon_layer(|| {
            let service_span =
                tracing::info_span!("service", service_instance_id = outer_service_id);
            let _svc_enter = service_span.enter();

            let trigger_span = tracing::info_span!(
                "trigger",
                service_instance_id = trigger_service_id_field,
                message_id = msg_id_str,
                instance_seq = 7u64,
            );
            let _trig_enter = trigger_span.enter();
            tracing::info!("nested_span_test_marker");
        });

        let event = events
            .iter()
            .find(|e| e.message.contains("nested_span_test_marker"))
            .expect("should have captured the event");

        assert_eq!(
            event.service_instance_id,
            Some(trigger_service_id),
            "service_instance_id should come from innermost span"
        );
        assert_eq!(
            event.message_id,
            Some(msg_id),
            "message_id should be extracted from trigger span"
        );
        let expected_iid = TriggerInstanceId::new(trigger_service_id, 7);
        assert_eq!(
            event.trigger_instance_id,
            Some(expected_iid),
            "trigger_instance_id should be reconstructed from span fields"
        );
    }

    #[test]
    fn daemon_layer_returns_none_ids_outside_span() {
        let events = collect_events_with_daemon_layer(|| {
            tracing::info!("no_span_ctx_marker");
        });

        let event = events
            .iter()
            .find(|e| e.message.contains("no_span_ctx_marker"))
            .expect("should capture the event");

        assert!(
            event.service_instance_id.is_none(),
            "service_instance_id should be None outside span"
        );
        assert!(
            event.message_id.is_none(),
            "message_id should be None outside span"
        );
        assert!(
            event.trigger_instance_id.is_none(),
            "trigger_instance_id should be None outside span"
        );
    }

    // =======================================================================
    // 5C: Async queue delivery (non-blocking) verification
    // =======================================================================

    #[test]
    fn daemon_layer_delivers_events_via_broadcast_queue() {
        let events = collect_events_with_daemon_layer(|| {
            tracing::info!("queue_alpha_marker");
            tracing::warn!("queue_beta_marker");
        });

        let alpha = events
            .iter()
            .find(|e| e.message.contains("queue_alpha_marker"))
            .expect("alpha event should be in the queue");
        let beta = events
            .iter()
            .find(|e| e.message.contains("queue_beta_marker"))
            .expect("beta event should be in the queue");

        assert_eq!(alpha.level, LogLevel::Info);
        assert_eq!(beta.level, LogLevel::Warn);
    }

    #[test]
    fn daemon_layer_console_send_is_non_blocking() {
        // The console broadcast queue accepts a burst while its receiver is idle.
        let event_count = 100;
        let events = collect_events_with_daemon_layer(|| {
            for i in 0..event_count {
                tracing::debug!(index = i, "burst_marker");
            }
        });

        let burst_events: Vec<_> = events
            .iter()
            .filter(|e| e.message.contains("burst_marker"))
            .collect();

        assert_eq!(
            burst_events.len(),
            event_count,
            "all {} burst events should arrive in the queue without blocking",
            event_count
        );
    }
}

#[cfg(all(test, feature = "file-logging"))]
pub(crate) mod benchmarks;

#[cfg(all(test, feature = "file-logging"))]
mod stress;
