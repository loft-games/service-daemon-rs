use std::{error::Error, fmt, sync::Arc};

use jiff::Timestamp;
use tracing::{Dispatch, Event, Metadata, field, span};

use super::model::LogEvent;

/// Snapshot of tracing data whose original values may borrow the caller's stack.
pub(super) struct CapturedEvent {
    pub metadata: &'static Metadata<'static>,
    pub timestamp: Timestamp,
    pub fields: Fields,
    pub scope: Vec<Arc<CapturedSpan>>,
    pub console: bool,
    pub diagnostics: bool,
    pub identity: super::layer::EventIdentity,
}

#[derive(Clone)]
pub(super) struct CapturedSpan {
    pub metadata: &'static Metadata<'static>,
    pub fields: Fields,
}

#[derive(Clone)]
pub(super) struct Fields(Vec<Option<Value>>);

#[derive(Clone)]
enum Value {
    Debug(String),
    Error(Box<CapturedError>),
    Str(String),
    Bytes(Box<[u8]>),
    I64(i64),
    U64(u64),
    I128(i128),
    U128(u128),
    F64(f64),
    Bool(bool),
}

impl Fields {
    pub fn new(metadata: &Metadata<'_>) -> Self {
        Self(vec![None; metadata.fields().len()])
    }

    fn with_values<T>(
        &self,
        metadata: &'static Metadata<'static>,
        apply: impl FnOnce(&field::ValueSet<'_>) -> T,
    ) -> T {
        // Debug values are snapshots of the original visitor's debug output.
        let values: Vec<_> = self
            .0
            .iter()
            .map(|value| value.as_ref().map(Value::borrow))
            .collect();
        let refs: Vec<_> = values
            .iter()
            .map(|value| value.as_ref().map(ReplayValue::as_value))
            .collect();
        apply(&metadata.fields().value_set_all(&refs))
    }

    pub fn merge(&mut self, update: Self) {
        for (value, update) in self.0.iter_mut().zip(update.0) {
            if update.is_some() {
                *value = update;
            }
        }
    }

    pub fn record(&self, metadata: &'static Metadata<'static>, visitor: &mut dyn field::Visit) {
        self.with_values(metadata, |values| values.record(visitor));
    }

    fn set(&mut self, field: &field::Field, value: Value) {
        self.0[field.index()] = Some(value);
    }

    #[cfg(feature = "file-logging")]
    pub fn heap_bytes(&self) -> usize {
        self.0.capacity() * std::mem::size_of::<Option<Value>>()
            + self
                .0
                .iter()
                .flatten()
                .map(|value| match value {
                    Value::Debug(value) | Value::Str(value) => value.capacity(),
                    Value::Bytes(value) => value.len(),
                    Value::Error(value) => value.heap_bytes(),
                    _ => 0,
                })
                .sum::<usize>()
    }
}

enum ReplayValue<'a> {
    Debug(field::DebugValue<RecordedDebug<'a>>),
    Error(&'a (dyn Error + 'static)),
    Stored(&'a dyn field::Value),
}

impl ReplayValue<'_> {
    fn as_value(&self) -> &dyn field::Value {
        match self {
            Self::Debug(value) => value,
            Self::Error(value) => value,
            Self::Stored(value) => *value,
        }
    }
}

impl Value {
    fn borrow(&self) -> ReplayValue<'_> {
        ReplayValue::Stored(match self {
            Self::Debug(value) => return ReplayValue::Debug(field::debug(RecordedDebug(value))),
            Self::Error(value) => return ReplayValue::Error(value.as_ref()),
            Self::Str(value) => value,
            Self::Bytes(value) => value,
            Self::I64(value) => value,
            Self::U64(value) => value,
            Self::I128(value) => value,
            Self::U128(value) => value,
            Self::F64(value) => value,
            Self::Bool(value) => value,
        })
    }
}

#[derive(Clone, Debug)]
struct CapturedError {
    message: String,
    source: Option<Box<Self>>,
}

impl CapturedError {
    fn capture(error: &(dyn Error + 'static)) -> Box<Self> {
        // A user-provided Error implementation can return a cyclic source chain.
        let messages: Vec<_> = std::iter::successors(Some(error), |&error| error.source())
            .take(64)
            .map(ToString::to_string)
            .collect();
        let mut messages = messages.into_iter().rev();
        let mut captured = Box::new(Self {
            message: messages.next().unwrap_or_default(),
            source: None,
        });
        for message in messages {
            captured = Box::new(Self {
                message,
                source: Some(captured),
            });
        }
        captured
    }

    #[cfg(feature = "file-logging")]
    fn heap_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + self.message.capacity()
            + self.source.as_deref().map_or(0, Self::heap_bytes)
    }
}

impl fmt::Display for CapturedError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl Error for CapturedError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        self.source.as_deref().map(|source| source as &dyn Error)
    }
}

struct RecordedDebug<'a>(&'a str);

impl fmt::Debug for RecordedDebug<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.0)
    }
}

macro_rules! record_number {
    ($method:ident, $ty:ty, $variant:ident) => {
        fn $method(&mut self, field: &field::Field, value: $ty) {
            self.set(field, Value::$variant(value));
        }
    };
}

impl field::Visit for Fields {
    record_number!(record_i64, i64, I64);
    record_number!(record_u64, u64, U64);
    record_number!(record_i128, i128, I128);
    record_number!(record_u128, u128, U128);
    record_number!(record_f64, f64, F64);
    record_number!(record_bool, bool, Bool);

    fn record_str(&mut self, field: &field::Field, value: &str) {
        self.set(field, Value::Str(value.to_owned()));
    }

    fn record_bytes(&mut self, field: &field::Field, value: &[u8]) {
        self.set(field, Value::Bytes(value.into()));
    }

    fn record_debug(&mut self, field: &field::Field, value: &dyn fmt::Debug) {
        self.set(field, Value::Debug(format!("{value:?}")));
    }

    fn record_error(&mut self, field: &field::Field, value: &(dyn std::error::Error + 'static)) {
        self.set(field, Value::Error(CapturedError::capture(value)));
    }
}

impl CapturedEvent {
    #[cfg(feature = "file-logging")]
    pub fn retained_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + self.fields.heap_bytes()
            + self.scope.capacity() * std::mem::size_of::<Arc<CapturedSpan>>()
        // Span snapshots are shared with other events and the active spans.
    }

    pub fn project(&self) -> LogEvent {
        self.fields.with_values(self.metadata, |values| {
            let event = Event::new(self.metadata, values);
            self.identity.project(&event, self.timestamp)
        })
    }

    pub fn render(&self, subscriber: &Dispatch) {
        let mut parent: Option<span::Id> = None;
        for span in &self.scope {
            let child = span.fields.with_values(span.metadata, |values| {
                let attrs = match parent.take() {
                    Some(id) => {
                        // The registry retains its own reference to this parent.
                        let attrs = span::Attributes::child_of(id.clone(), span.metadata, values);
                        let child = subscriber.new_span(&attrs);
                        subscriber.try_close(id);
                        return child;
                    }
                    None => span::Attributes::new_root(span.metadata, values),
                };
                subscriber.new_span(&attrs)
            });
            parent = Some(child);
        }
        self.fields.with_values(self.metadata, |values| {
            subscriber.event(&Event::new_child_of(parent.clone(), self.metadata, values));
        });
        if let Some(id) = parent {
            subscriber.try_close(id);
        }
    }
}
