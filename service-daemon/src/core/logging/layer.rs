use std::borrow::Cow;
use std::str::FromStr;
use std::sync::Arc;

use jiff::Timestamp;
use tracing::{Event, Subscriber, field, span};
use tracing_subscriber::layer::{Context, Layer};
use tracing_subscriber::registry::LookupSpan;
use uuid::Uuid;

use crate::models::{ServiceInstanceId, service::TriggerInstanceId};

use super::event::{CapturedEvent, CapturedSpan, Fields};
use super::model::{LogEvent, LogLevel};
use super::render::{in_log_processing, render_to_stderr};

/// Collects the message and structured fields from a tracing event.
///
/// Implements dual-path capture:
/// - `record_str`: called for `&str` values, produces clean output without Debug quotes.
/// - `record_debug`: fallback for `fmt::Arguments`, `u64`, `bool`, etc.
///   `fmt::Arguments::Debug` delegates to `Display` (no extra quotes).
struct FieldCollector {
    message: String,
    fields: Vec<(String, String)>,
    /// Captured error chain from `record_error` or an `error` named field.
    error_chain: Option<String>,
}

impl FieldCollector {
    fn new() -> Self {
        Self {
            message: String::new(),
            fields: Vec::new(),
            error_chain: None,
        }
    }

    /// Builds the final message string.
    /// If structured fields are present, appends them as `{ key=value, ... }`.
    fn build_message(mut self) -> (String, Option<String>) {
        use std::fmt::Write as _;
        if !self.fields.is_empty() {
            self.message.push_str(" { ");
            for (index, (name, value)) in self.fields.iter().enumerate() {
                if index != 0 {
                    self.message.push_str(", ");
                }
                let _ = write!(self.message, "{name}={value}");
            }
            self.message.push_str(" }");
        }
        (self.message, self.error_chain)
    }
}

impl tracing::field::Visit for FieldCollector {
    /// Priority path for `&str` values. Avoids Debug quote wrapping on the message field.
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        if field.name() == "message" {
            self.message = value.to_string();
        } else {
            self.fields
                .push((field.name().to_string(), value.to_string()));
        }
    }

    /// Records non-string types (`fmt::Arguments`, `u64`, `bool`, etc.).
    /// `fmt::Arguments::Debug` delegates to `Display`, so no extra quotes are added
    /// for formatted messages like `tracing::info!("port = {}", 80)`.
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        let formatted = format!("{:?}", value);
        if field.name() == "message" {
            self.message = formatted;
        } else if field.name() == "error" {
            // Capture error fields separately for structured logging
            self.error_chain = Some(formatted);
        } else {
            self.fields.push((field.name().to_string(), formatted));
        }
    }
}

/// Captures events into the shared queue for daemon-managed logging.
/// A reentrant event during field capture uses the stderr error path.
///
/// # Span Context Extraction
///
/// `DaemonLayer` requires `LookupSpan` on the subscriber so it can walk the
/// current Span chain and extract `service_instance_id`, `message_id`, and `trigger_instance_id`
/// fields that were injected by `ServiceSupervisor::on_running` and
/// `TracingInterceptor`. Events outside any Span will have `None` for these IDs.
pub struct DaemonLayer;

impl<S> Layer<S> for DaemonLayer
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_new_span(&self, attrs: &span::Attributes<'_>, id: &span::Id, ctx: Context<'_, S>) {
        CaptureLayer::All.on_new_span(attrs, id, ctx);
    }

    fn on_record(&self, id: &span::Id, values: &span::Record<'_>, ctx: Context<'_, S>) {
        CaptureLayer::All.on_record(id, values, ctx);
    }

    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
        CaptureLayer::All.on_event(event, ctx);
    }
}

pub(super) enum CaptureLayer {
    All,
    DefaultLevels,
}

impl<S> Layer<S> for CaptureLayer
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_new_span(&self, attrs: &span::Attributes<'_>, id: &span::Id, ctx: Context<'_, S>) {
        if let Some(span) = ctx.span(id) {
            let mut fields = Fields::new(attrs.metadata());
            attrs.record(&mut fields);
            let mut visitor = SpanFieldVisitor::default();
            fields.record(attrs.metadata(), &mut visitor);
            let mut extensions = span.extensions_mut();
            extensions.replace(Arc::new(CapturedSpan {
                metadata: attrs.metadata(),
                fields,
            }));
            extensions.replace(visitor.fields);
        }
    }

    fn on_record(&self, id: &span::Id, values: &span::Record<'_>, ctx: Context<'_, S>) {
        if let Some(span) = ctx.span(id) {
            let metadata = span.metadata();
            let mut update = Fields::new(metadata);
            values.record(&mut update);
            let mut extensions = span.extensions_mut();
            if let Some(previous) = extensions.get_mut::<SpanFields>() {
                let mut visitor = SpanFieldVisitor {
                    fields: std::mem::take(previous),
                };
                update.record(metadata, &mut visitor);
                *previous = visitor.fields;
            }
            if let Some(snapshot) = extensions.get_mut::<Arc<CapturedSpan>>() {
                Arc::make_mut(snapshot).fields.merge(update);
            }
        }
    }

    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
        let timestamp = Timestamp::now();
        let identity = extract_span_ids(&ctx, event);
        if in_log_processing() {
            render_to_stderr(&identity.project(event, timestamp));
            return;
        }
        let Some(dispatcher) = super::dispatch::dispatcher() else {
            return;
        };
        let common = matches!(self, Self::All) || *event.metadata().level() <= tracing::Level::INFO;
        let metadata = event.metadata();
        let mut fields = Fields::new(metadata);
        // A user-provided Debug or Display implementation can emit another event.
        let _processing = super::render::LogProcessingGuard::enter();
        event.record(&mut fields);
        let scope = if common {
            ctx.event_scope(event)
                .into_iter()
                .flat_map(|scope| scope.from_root())
                .filter_map(|span| span.extensions().get::<Arc<CapturedSpan>>().cloned())
                .collect()
        } else {
            Vec::new()
        };
        dispatcher.submit(CapturedEvent {
            metadata,
            timestamp,
            fields,
            scope,
            console: common,
            diagnostics: common,
            identity,
        });
    }
}

pub(super) struct EventIdentity {
    service_instance_id: Option<ServiceInstanceId>,
    source_service_instance_id: Option<ServiceInstanceId>,
    message_id: Option<Uuid>,
    trigger_instance_id: Option<TriggerInstanceId>,
}

impl EventIdentity {
    pub fn project(&self, event: &Event<'_>, timestamp: Timestamp) -> LogEvent {
        let metadata = event.metadata();
        let mut collector = FieldCollector::new();
        event.record(&mut collector);
        let (message, error_chain) = collector.build_message();
        LogEvent {
            timestamp,
            level: LogLevel::from_tracing(metadata.level()),
            target: Cow::Borrowed(metadata.target()),
            message,
            module_path: metadata.module_path().map(Cow::Borrowed),
            file: metadata.file().map(Cow::Borrowed),
            line: metadata.line(),
            service_instance_id: self.service_instance_id,
            source_service_instance_id: self.source_service_instance_id,
            message_id: self.message_id,
            trigger_instance_id: self.trigger_instance_id,
            error_chain,
        }
    }
}

/// Walks the current Span scope to extract `service_instance_id`, `message_id`, and
/// `trigger_instance_id` fields from ancestor Spans.
///
/// These fields are injected by:
/// - `ServiceSupervisor::on_running` - creates `info_span!("service", service_instance_id = ...)`
/// - `TracingInterceptor` - creates `info_span!("trigger", service_instance_id = ..., message_id = ...)`
///
/// The walk proceeds from innermost (current) to outermost Span, returning
/// the first value found for each field.
fn extract_span_ids<S>(ctx: &Context<'_, S>, event: &Event<'_>) -> EventIdentity
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    let mut service_instance_id = None;
    let mut source_service_instance_id = None;
    let mut message_id = None;
    let mut trigger_instance_id = None;

    if let Some(scope) = ctx.event_scope(event) {
        for span in scope {
            let extensions = span.extensions();

            // 1. Native typed IDs stored in span extensions.
            if service_instance_id.is_none()
                && let Some(sid) = extensions.get::<ServiceInstanceId>()
            {
                service_instance_id = Some(*sid);
            }
            if message_id.is_none()
                && let Some(mid) = extensions.get::<Uuid>()
            {
                message_id = Some(*mid);
            }
            if trigger_instance_id.is_none()
                && let Some(iid) = extensions.get::<TriggerInstanceId>()
            {
                trigger_instance_id = Some(*iid);
            }

            // 2. String span fields from tracing spans.
            if let Some(fields) = extensions.get::<SpanFields>() {
                if service_instance_id.is_none()
                    && let Some(ref s) = fields.service_instance_id
                    && let Ok(id) = ServiceInstanceId::from_str(s)
                {
                    service_instance_id = Some(id);
                }
                if source_service_instance_id.is_none()
                    && let Some(ref s) = fields.source_service_instance_id
                    && let Ok(id) = ServiceInstanceId::from_str(s)
                {
                    source_service_instance_id = Some(id);
                }
                if message_id.is_none()
                    && let Some(ref s) = fields.message_id
                    && let Ok(id) = Uuid::parse_str(s)
                {
                    message_id = Some(id);
                }

                // Trigger instance reconstruction from span fields.
                if trigger_instance_id.is_none()
                    && let (Some(svc), Some(seq)) = (service_instance_id, fields.instance_seq)
                {
                    trigger_instance_id = Some(TriggerInstanceId::new(svc, seq));
                }
            }
        }
    }

    EventIdentity {
        service_instance_id,
        source_service_instance_id: source_service_instance_id.filter(|id| !id.as_uuid().is_nil()),
        message_id,
        trigger_instance_id,
    }
}

/// Storage for extracted span field values, attached to each Span via extensions.
///
/// When `DaemonLayer` sees a new Span with known field names (`service_instance_id`,
/// `message_id`, etc.), it stores their values in a `SpanFields` instance
/// within the Span's extensions. These values are later read by
/// `extract_span_ids` during event processing.
#[derive(Debug, Default)]
struct SpanFields {
    service_instance_id: Option<String>,
    message_id: Option<String>,
    /// The `ServiceInstanceId` of the source service.
    source_service_instance_id: Option<String>,
    /// High 64 bits of `message_id` (Uuid).
    mid_hi: Option<u64>,
    /// Low 64 bits of `message_id` (Uuid).
    mid_lo: Option<u64>,
    /// Numeric sequence component of the trigger instance identifier.
    instance_seq: Option<u64>,
}

/// Visitor that extracts known ID fields from Span attributes during creation.
///
/// Recognizes:
/// - `service_instance_id` - from `ServiceSupervisor::on_running` and `TracingInterceptor`
/// - `message_id` - from `TracingInterceptor` (trigger dispatch)
/// - `source_service_instance_id` / `instance_seq` - trigger context fields from `TracingInterceptor`
///
/// All other fields are ignored. String values are captured via `Display`
/// formatting; numeric values are captured via `record_u64`.
#[derive(Debug, Default)]
struct SpanFieldVisitor {
    fields: SpanFields,
}

impl field::Visit for SpanFieldVisitor {
    fn record_debug(&mut self, field: &field::Field, value: &dyn std::fmt::Debug) {
        let formatted = format!("{:?}", value);
        match field.name() {
            "service_instance_id" => self.fields.service_instance_id = Some(formatted),
            "source_service_instance_id" => {
                self.fields.source_service_instance_id = Some(formatted)
            }
            "message_id" => self.fields.message_id = Some(formatted),
            _ => {} // Ignore unknown fields
        }
    }

    fn record_str(&mut self, field: &field::Field, value: &str) {
        match field.name() {
            "service_instance_id" => self.fields.service_instance_id = Some(value.to_string()),
            "source_service_instance_id" => {
                self.fields.source_service_instance_id = Some(value.to_string())
            }
            "message_id" => self.fields.message_id = Some(value.to_string()),
            _ => {}
        }
    }

    fn record_u64(&mut self, field: &field::Field, value: u64) {
        match field.name() {
            "mid_hi" => self.fields.mid_hi = Some(value),
            "mid_lo" => self.fields.mid_lo = Some(value),
            "instance_seq" => self.fields.instance_seq = Some(value),
            _ => {}
        }
    }
}
