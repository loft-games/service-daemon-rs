use parking_lot::{Mutex as PlMutex, RwLock as PlRwLock};
use std::collections::BTreeMap;
use std::future::{Future, poll_fn};
use std::num::NonZeroUsize;
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll, Waker};
use tokio::sync::{
    Notify as TokioNotify, OnceCell, RwLock as TokioRwLock,
    RwLockReadGuard as TokioRwLockReadGuard, RwLockWriteGuard as TokioRwLockWriteGuard, broadcast, watch,
};
use uuid::Uuid;

use crate::{ProviderError, models::ServiceInstanceId};

/// Manages provider snapshots and tracked mutable state.
///
/// `StateManager` starts with immutable snapshots and can promote a provider to
/// tracked `RwLock`/`Mutex` state when mutable injection is requested. `T` must
/// be `Clone` so readers can receive snapshot values after promotion.
pub struct StateManager<T: 'static + Send + Sync + Clone> {
    lock: OnceCell<Arc<TrackedRwLock<T>>>,
    snapshot_cache: OnceCell<Arc<T>>,
    watch_rx: OnceCell<watch::Receiver<Arc<T>>>,
    change_notify: OnceCell<Arc<TokioNotify>>,
    value_epoch: OnceLock<Arc<AtomicU64>>,
}

impl<T: 'static + Send + Sync + Clone> Default for StateManager<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T: 'static + Send + Sync + Clone> StateManager<T> {
    pub const fn new() -> Self {
        Self {
            lock: OnceCell::const_new(),
            snapshot_cache: OnceCell::const_new(),
            watch_rx: OnceCell::const_new(),
            change_notify: OnceCell::const_new(),
            value_epoch: OnceLock::new(),
        }
    }

    /// Create a new StateManager with an initial value.
    pub fn with_value(val: T) -> Self {
        Self::with_arc(Arc::new(val))
    }

    pub(crate) fn with_arc(arc: Arc<T>) -> Self {
        let manager = Self::new();
        manager.snapshot_cache.set(arc).ok();
        manager
    }

    fn epoch_counter(&self) -> Arc<AtomicU64> {
        self.value_epoch
            .get_or_init(|| Arc::new(AtomicU64::new(0)))
            .clone()
    }

    pub(crate) fn value_epoch(&self) -> u64 {
        self.epoch_counter().load(Ordering::Acquire)
    }

    pub(crate) fn snapshot_ready(&self) -> Option<Arc<T>> {
        if let Some(rx) = self.watch_rx.get() {
            return Some(rx.borrow().clone());
        }
        self.snapshot_cache.get().cloned()
    }

    pub(crate) fn rwlock_ready(&self) -> Option<Arc<TrackedRwLock<T>>> {
        self.lock.get().cloned()
    }

    pub(crate) fn mutex_ready(&self) -> Option<Arc<TrackedMutex<T>>> {
        self.lock
            .get()
            .cloned()
            .map(|lock| Arc::new(TrackedMutex { inner: lock }))
    }

    /// Internal helper to get or initialize the shared notification handle.
    async fn get_notify(&self) -> Arc<TokioNotify> {
        self.change_notify
            .get_or_init(|| async { Arc::new(TokioNotify::new()) })
            .await
            .clone()
    }

    /// Resolves as a tracked RwLock.
    pub async fn resolve_rwlock<F, Fut>(&self, init: F) -> Arc<TrackedRwLock<T>>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Arc<T>> + Send,
    {
        self.lock
            .get_or_init(|| async {
                // If we already have a snapshot, use it to seed the lock to avoid double-init
                let initial_arc = if let Some(sn) = self.snapshot_cache.get() {
                    sn.clone()
                } else {
                    init().await
                };

                let val = initial_arc.clone();
                let notify = self.get_notify().await;
                let value_epoch = self.epoch_counter();
                let (tx, rx) = watch::channel(initial_arc);

                // Ensure watch_rx is also populated
                let _ = self.watch_rx.set(rx);

                Arc::new(TrackedRwLock {
                    inner: TokioRwLock::new(val),
                    notify,
                    value_epoch,
                    watch_tx: tx,
                })
            })
            .await
            .clone()
    }

    /// Resolves as a tracked Mutex (backed by the same underlying RwLock).
    pub async fn resolve_mutex<F, Fut>(&self, init: F) -> Arc<TrackedMutex<T>>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Arc<T>> + Send,
    {
        let lock = self.resolve_rwlock(init).await;
        Arc::new(TrackedMutex { inner: lock })
    }

    /// Resolves as a tracked RwLock while allowing initialization to fail.
    pub async fn resolve_rwlock_result<F, Fut, E>(
        &self,
        init: F,
    ) -> Result<Arc<TrackedRwLock<T>>, E>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<Arc<T>, E>> + Send,
    {
        self.lock
            .get_or_try_init(|| async {
                let initial_arc = if let Some(sn) = self.snapshot_cache.get() {
                    sn.clone()
                } else {
                    init().await?
                };

                let val = initial_arc.clone();
                let notify = self.get_notify().await;
                let value_epoch = self.epoch_counter();
                let (tx, rx) = watch::channel(initial_arc);

                // Ensure watch_rx is also populated
                let _ = self.watch_rx.set(rx);

                Ok(Arc::new(TrackedRwLock {
                    inner: TokioRwLock::new(val),
                    notify,
                    value_epoch,
                    watch_tx: tx,
                }))
            })
            .await
            .map(Clone::clone)
    }

    /// Resolves as a tracked Mutex while allowing initialization to fail.
    pub async fn resolve_mutex_result<F, Fut, E>(&self, init: F) -> Result<Arc<TrackedMutex<T>>, E>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<Arc<T>, E>> + Send,
    {
        self.resolve_rwlock_result(init)
            .await
            .map(|lock| Arc::new(TrackedMutex { inner: lock }))
    }

    /// Resolves as a snapshot `Arc<T>` without waiting on the write lock.
    pub async fn resolve_snapshot<F, Fut>(&self, init: F) -> Arc<T>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Arc<T>> + Send,
    {
        // 1. Dynamic Check: If lock is already initialized, we MUST use the managed path
        if let Some(rx) = self.watch_rx.get() {
            return rx.borrow().clone();
        }

        // 2. Fast Path: Plain immutable snapshot cache
        self.snapshot_cache.get_or_init(init).await.clone()
    }

    /// Resolves as a snapshot while allowing initialization to fail.
    pub async fn resolve_snapshot_result<F, Fut, E>(&self, init: F) -> Result<Arc<T>, E>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<Arc<T>, E>> + Send,
    {
        if let Some(rx) = self.watch_rx.get() {
            return Ok(rx.borrow().clone());
        }

        if let Some(snapshot) = self.snapshot_cache.get() {
            return Ok(snapshot.clone());
        }

        self.snapshot_cache
            .get_or_try_init(init)
            .await
            .map(Clone::clone)
    }

    /// Resolves as the raw initialization result.
    pub async fn resolve_managed_result<F, Fut>(
        &self,
        init: F,
    ) -> std::result::Result<Arc<T>, ProviderError>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = std::result::Result<Arc<T>, ProviderError>> + Send,
    {
        // 1. Dynamic Check: If lock is already initialized, we return the latest snapshot
        if let Some(rx) = self.watch_rx.get() {
            return Ok(rx.borrow().clone());
        }

        // 2. Fallible Logic
        init().await
    }

    /// Convenience method to get a snapshot. Panics if not initialized.
    ///
    /// # Panics
    /// Panics if neither `resolve_snapshot` nor `resolve_rwlock` has been
    /// called for this `StateManager` yet. This typically indicates a provider
    /// was accessed before the `ServiceDaemon` had a chance to initialize it.
    pub async fn snapshot(&self) -> Arc<T> {
        if let Some(rx) = self.watch_rx.get() {
            return rx.borrow().clone();
        }
        self.snapshot_cache
            .get()
            .expect(
                "StateManager::snapshot() called before initialization. \
                 Ensure the corresponding provider is registered and the \
                 ServiceDaemon has started before accessing this state.",
            )
            .clone()
    }

    /// Returns a future that resolves when the state is modified.
    pub async fn changed(&self) {
        let observed_epoch = self.value_epoch();
        let _ = self.changed_since(observed_epoch).await;
    }

    pub(crate) async fn changed_since(&self, observed_epoch: u64) -> u64 {
        loop {
            let current_epoch = self.value_epoch();
            if current_epoch != observed_epoch {
                return current_epoch;
            }

            let notify = self.get_notify().await;
            let changed = notify.notified();
            tokio::pin!(changed);
            let _ = changed.as_mut().enable();

            let current_epoch = self.value_epoch();
            if current_epoch != observed_epoch {
                return current_epoch;
            }

            changed.await;
        }
    }
}

/// An asynchronous reader-writer lock with automatic change tracking.
///
/// This type is a tracked version of [tokio::sync::RwLock]. It automatically
/// notifies the `ServiceDaemon` state management system whenever a write lock
/// is released, enabling the [Watch](service_daemon::trigger) trigger to fire.
///
/// For detailed behavioral documentation, see the official [tokio::sync::RwLock].
#[doc(alias = "tokio::sync::RwLock")]
pub struct TrackedRwLock<T: Clone> {
    inner: TokioRwLock<Arc<T>>,
    notify: Arc<TokioNotify>,
    value_epoch: Arc<AtomicU64>,
    watch_tx: watch::Sender<Arc<T>>,
}

impl<T: Clone> TrackedRwLock<T> {
    /// Locks this `RwLock` with shared read access.
    ///
    /// See also [tokio::sync::RwLock::read].
    pub async fn read(&self) -> TrackedReadGuard<'_, T> {
        TrackedReadGuard {
            inner: self.inner.read().await,
        }
    }

    /// Locks this `RwLock` with exclusive write access.
    ///
    /// When the returned `TrackedWriteGuard` is dropped, any `Watch` triggers
    /// listening to this state will be notified **only if the data was actually
    /// mutated** (i.e., `DerefMut` was invoked). This prevents spurious wakeups
    /// when write locks are acquired but no modification occurs.
    ///
    /// See also [tokio::sync::RwLock::write].
    pub async fn write(&self) -> TrackedWriteGuard<'_, T> {
        TrackedWriteGuard {
            inner: self.inner.write().await,
            notify: self.notify.clone(),
            value_epoch: self.value_epoch.clone(),
            watch_tx: &self.watch_tx,
            is_dirty: false,
        }
    }
}

/// RAII structure used to release the shared read access of a `RwLock`.
pub struct TrackedReadGuard<'a, T: Clone> {
    inner: TokioRwLockReadGuard<'a, Arc<T>>,
}

impl<T: Clone> Deref for TrackedReadGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

/// RAII structure used to release the exclusive write access of a `RwLock`
/// and notify state observers.
///
/// Tracks whether the data was actually mutated via `DerefMut` using an
/// internal `is_dirty` flag. Publications clear the flag so `Drop` only emits
/// a change when there is unpublished dirty state.
pub struct TrackedWriteGuard<'a, T: Clone> {
    inner: TokioRwLockWriteGuard<'a, Arc<T>>,
    notify: Arc<TokioNotify>,
    value_epoch: Arc<AtomicU64>,
    watch_tx: &'a watch::Sender<Arc<T>>,
    is_dirty: bool,
}

impl<'a, T: Clone> TrackedWriteGuard<'a, T> {
    fn publish_current(&mut self) {
        let new_val = (*self.inner).clone();
        self.watch_tx.send_replace(new_val);
        self.value_epoch.fetch_add(1, Ordering::AcqRel);
        self.notify.notify_waiters();
        self.is_dirty = false;
    }

    /// Commits the current state to the snapshot channel and notifies listeners.
    /// This can be called multiple times during a single write lock.
    pub fn commit(&mut self) {
        if self.is_dirty {
            self.publish_current();
        }
    }

    /// Replaces the entire state with a new Arc and commits it.
    /// This is the "Total Zero-Copy" path.
    pub fn publish(&mut self, new_val: Arc<T>) {
        *self.inner = new_val.clone();
        self.watch_tx.send_replace(new_val);
        self.value_epoch.fetch_add(1, Ordering::AcqRel);
        self.notify.notify_waiters();
        self.is_dirty = false;
    }
}

impl<T: Clone> Deref for TrackedWriteGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl<T: Clone> DerefMut for TrackedWriteGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.is_dirty = true;
        Arc::make_mut(&mut self.inner)
    }
}

impl<T: Clone> Drop for TrackedWriteGuard<'_, T> {
    fn drop(&mut self) {
        if self.is_dirty {
            self.publish_current();
        }
    }
}

/// An asynchronous mutual exclusion primitive with automatic change tracking.
///
/// This type is a tracked version of [tokio::sync::Mutex]. It automatically
/// notifies the `ServiceDaemon` state management system whenever the lock
/// is released, enabling the [Watch](service_daemon::trigger) trigger to fire.
///
/// For detailed behavioral documentation, see the official [tokio::sync::Mutex].
#[doc(alias = "tokio::sync::Mutex")]
pub struct TrackedMutex<T: Clone> {
    inner: Arc<TrackedRwLock<T>>,
}

impl<T: Clone> TrackedMutex<T> {
    /// Locks this `Mutex`, causing the current task to yield until the lock has been acquired.
    ///
    /// When the returned `TrackedMutexGuard` is dropped, any `Watch` triggers
    /// listening to this state will be notified.
    ///
    /// See also [tokio::sync::Mutex::lock].
    pub async fn lock(&self) -> TrackedMutexGuard<'_, T> {
        TrackedMutexGuard {
            inner: self.inner.write().await,
        }
    }
}

/// RAII structure used to release the exclusive lock of a `Mutex`
/// and notify state observers.
pub struct TrackedMutexGuard<'a, T: Clone> {
    inner: TrackedWriteGuard<'a, T>,
}

impl<T: Clone> Deref for TrackedMutexGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl<T: Clone> DerefMut for TrackedMutexGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.inner
    }
}

// ===========================================================================
// Internal: Identity capture helper
// ===========================================================================

/// Generates a new UUID v7 message ID and captures the current service ID.
/// Used by `TrackedNotify` and `TrackedSender` to maintain causal identity.
#[inline]
fn capture_message_identity() -> MessageIdentity {
    let msg_id = Uuid::now_v7();
    let src_id = super::context::api::current_service_instance_id();
    (msg_id, src_id)
}

pub(crate) type MessageIdentity = (Uuid, ServiceInstanceId);

#[derive(Default)]
struct NotifyState {
    /// Futures created in this epoch can receive its first broadcast even
    /// before they have been polled.
    broadcast: Arc<OnceLock<MessageIdentity>>,
    permit: Option<MessageIdentity>,
    next_waiter: u64,
    waiting: BTreeMap<u64, NotifyRegistration>,
}

struct NotifyRegistration {
    selected: Arc<OnceLock<MessageIdentity>>,
    waker: Waker,
}

impl NotifyState {
    fn notify_one(&mut self, identity: MessageIdentity) -> Option<Waker> {
        if let Some((_, waiter)) = self.waiting.pop_first() {
            let _ = waiter.selected.set(identity);
            Some(waiter.waker)
        } else {
            self.permit.get_or_insert(identity);
            None
        }
    }
}

struct NotifyWaiter<'a> {
    state: &'a PlMutex<NotifyState>,
    broadcast: Arc<OnceLock<MessageIdentity>>,
    selected: Arc<OnceLock<MessageIdentity>>,
    registered: Option<u64>,
}

impl NotifyWaiter<'_> {
    fn poll(&mut self, cx: &Context<'_>) -> Poll<MessageIdentity> {
        let waker = cx.waker().clone();
        let mut state = self.state.lock();
        if let Some(identity) = self.selected.get().or_else(|| self.broadcast.get()) {
            self.registered = None;
            return Poll::Ready(*identity);
        }
        if let Some(id) = self.registered {
            if let Some(waiter) = state.waiting.get_mut(&id) {
                let old_waker = std::mem::replace(&mut waiter.waker, waker);
                drop(state);
                drop(old_waker);
            }
        } else if let Some(identity) = state.permit.take() {
            return Poll::Ready(identity);
        } else {
            let id = state.next_waiter;
            state.next_waiter += 1;
            state.waiting.insert(
                id,
                NotifyRegistration {
                    selected: self.selected.clone(),
                    waker,
                },
            );
            self.registered = Some(id);
        }
        Poll::Pending
    }
}

impl Drop for NotifyWaiter<'_> {
    fn drop(&mut self) {
        if let Some(id) = self.registered.take() {
            let mut state = self.state.lock();
            let removed = state.waiting.remove(&id);
            // Cancellation returns an unconsumed single notification to the
            // next waiter, or leaves one permit for a future waiter.
            let wake = self.selected.get().and_then(|&id| state.notify_one(id));
            drop(state);
            drop(removed);
            if let Some(waker) = wake {
                waker.wake();
            }
        }
    }
}

/// A payload-free notification primitive that captures the message and source
/// ID for each delivered notification.
///
/// Like Tokio Notify, it stores at most one pending single-notification permit.
/// Broadcast notifications wake existing waiters without storing a permit.
#[derive(Default)]
pub struct TrackedNotify {
    state: PlMutex<NotifyState>,
    last_id: PlRwLock<Option<MessageIdentity>>,
}

impl TrackedNotify {
    /// Creates a notifier with no pending notifications.
    pub fn new() -> Self {
        Self::default()
    }

    /// Notifies every waiter that already exists using the same message identity.
    pub fn notify_waiters(&self) {
        let identity = capture_message_identity();
        let mut state = self.state.lock();
        *self.last_id.write() = Some(identity);
        let _ = std::mem::take(&mut state.broadcast).set(identity);
        let waiting = std::mem::take(&mut state.waiting);
        drop(state);
        for waiter in waiting.into_values() {
            waiter.waker.wake();
        }
    }

    /// Notifies the first polled waiter, or stores one permit for a future waiter.
    pub fn notify_one(&self) {
        let identity = capture_message_identity();
        let mut state = self.state.lock();
        *self.last_id.write() = Some(identity);
        let wake = state.notify_one(identity);
        drop(state);
        if let Some(waker) = wake {
            waker.wake();
        }
    }

    /// Waits for a notification.
    pub fn notified(&self) -> impl Future<Output = ()> + '_ {
        let notification = self.notified_with_identity();
        async move {
            notification.await;
        }
    }

    pub(crate) fn notified_with_identity(&self) -> impl Future<Output = MessageIdentity> + '_ {
        let mut waiter = NotifyWaiter {
            state: &self.state,
            broadcast: self.state.lock().broadcast.clone(),
            selected: Arc::new(OnceLock::new()),
            registered: None,
        };
        poll_fn(move |cx| waiter.poll(cx))
    }

    /// Retrieves and clears the most recently recorded publication identity.
    /// This observation is independent of any particular notification received.
    pub fn last_id(&self) -> Option<(Uuid, ServiceInstanceId)> {
        self.last_id.write().take()
    }
}

impl Clone for TrackedNotify {
    /// Creates an independent notifier and copies the last publication identity.
    fn clone(&self) -> Self {
        Self {
            state: PlMutex::default(),
            last_id: PlRwLock::new(*self.last_id.read()),
        }
    }
}

#[derive(Clone)]
pub(crate) struct QueueMessage<P> {
    pub(crate) payload: P,
    pub(crate) identity: MessageIdentity,
}

pub(crate) enum TopicReceiver<P> {
    Tracked(broadcast::Receiver<QueueMessage<P>>),
    Raw(broadcast::Receiver<P>),
}

impl<P: Clone> TopicReceiver<P> {
    pub(crate) async fn recv(
        &mut self,
    ) -> Result<(P, Option<MessageIdentity>), broadcast::error::RecvError> {
        match self {
            Self::Tracked(rx) => rx.recv().await.map(|msg| (msg.payload, Some(msg.identity))),
            Self::Raw(rx) => rx.recv().await.map(|payload| (payload, None)),
        }
    }
}

/// A broadcast sender with event identity tracking for Queue triggers.
pub struct TrackedSender<P> {
    raw: broadcast::Sender<P>,
    tracked: Option<broadcast::Sender<QueueMessage<P>>>,
    last_id: PlRwLock<Option<MessageIdentity>>,
}

impl<P: Clone> TrackedSender<P> {
    /// Creates a tracked sender with the given non-zero queue capacity.
    pub fn new(capacity: NonZeroUsize) -> Self {
        let (raw, _) = broadcast::channel(capacity.get());
        let (tracked, _) = broadcast::channel(capacity.get());
        Self {
            raw,
            tracked: Some(tracked),
            last_id: PlRwLock::new(None),
        }
    }

    /// Wraps an existing broadcast channel. Trigger deliveries on that channel
    /// have unknown provenance because other sender handles can publish directly.
    pub fn from_sender(sender: broadcast::Sender<P>) -> Self {
        Self {
            raw: sender,
            tracked: None,
            last_id: PlRwLock::new(None),
        }
    }

    /// Sends a value to all active receivers and captures its publication identity.
    pub fn send(&self, value: P) -> Result<usize, broadcast::error::SendError<P>> {
        let identity = capture_message_identity();
        *self.last_id.write() = Some(identity);
        let Some(tracked) = &self.tracked else {
            return self.raw.send(value);
        };

        // Existing callers can receive plain payloads through a Tokio receiver.
        // Trigger hosts receive the envelope through a separate channel.
        if self.raw.receiver_count() == 0 {
            return tracked
                .send(QueueMessage { payload: value, identity })
                .map_err(|err| broadcast::error::SendError(err.0.payload));
        }
        if tracked.receiver_count() == 0 {
            return self.raw.send(value);
        }

        let plain_count = self.raw.send(value.clone()).unwrap_or(0);
        match tracked.send(QueueMessage { payload: value, identity }) {
            Ok(count) => Ok(plain_count + count),
            Err(_) if plain_count != 0 => Ok(plain_count),
            Err(err) => Err(broadcast::error::SendError(err.0.payload)),
        }
    }

    /// Creates a payload-only receiver with its own bounded broadcast buffer.
    /// Raw and trigger receivers can observe different ordering of concurrent sends.
    pub fn subscribe(&self) -> broadcast::Receiver<P> {
        self.raw.subscribe()
    }

    pub(crate) fn subscribe_topic(&self) -> TopicReceiver<P> {
        match &self.tracked {
            Some(sender) => TopicReceiver::Tracked(sender.subscribe()),
            None => TopicReceiver::Raw(self.subscribe()),
        }
    }

    /// Returns the number of active receivers across both delivery paths.
    pub fn receiver_count(&self) -> usize {
        self.raw.receiver_count()
            + self.tracked.as_ref().map_or(0, broadcast::Sender::receiver_count)
    }

    /// Retrieves and clears the most recently recorded publication identity.
    /// This observation is independent of any particular payload received.
    pub fn last_id(&self) -> Option<(Uuid, ServiceInstanceId)> {
        self.last_id.write().take()
    }
}

impl<P: Clone> Clone for TrackedSender<P> {
    fn clone(&self) -> Self {
        Self {
            raw: self.raw.clone(),
            tracked: self.tracked.clone(),
            last_id: PlRwLock::new(*self.last_id.read()),
        }
    }
}

// Aliases for the macro "illusion"
pub use TrackedMutex as Mutex;
pub use TrackedRwLock as RwLock;

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::sync::Notify;

    #[tokio::test]
    async fn tracked_notify_passes_a_cancelled_single_notification_to_the_next_waiter() {
        let signal = TrackedNotify::new();
        let mut first = Box::pin(signal.notified());
        let mut second = std::pin::pin!(signal.notified_with_identity());
        assert!(futures::poll!(&mut first).is_pending());
        assert!(futures::poll!(&mut second).is_pending());

        signal.notify_one();
        let identity = signal.last_id().unwrap();
        drop(first);
        assert_eq!(futures::poll!(&mut second), Poll::Ready(identity));
    }

    #[tokio::test]
    async fn tracked_notify_preserves_an_unpolled_broadcast_and_pending_permit() {
        let signal = TrackedNotify::new();
        let mut broadcast = std::pin::pin!(signal.notified_with_identity());
        signal.notify_one();
        let permit_id = signal.last_id().unwrap();
        signal.notify_one();
        signal.notify_waiters();
        let broadcast_id = signal.last_id().unwrap();

        assert_eq!(futures::poll!(&mut broadcast), Poll::Ready(broadcast_id));
        let mut single = std::pin::pin!(signal.notified_with_identity());
        assert_eq!(futures::poll!(&mut single), Poll::Ready(permit_id));
        let mut idle = std::pin::pin!(signal.notified());
        assert!(futures::poll!(&mut idle).is_pending());
    }

    #[tokio::test]
    async fn test_state_manager_zero_copy() {
        let manager = StateManager::<i32>::with_value(10);

        // Initial snapshot
        let snap1 = manager.snapshot().await;
        assert_eq!(*snap1, 10);

        // Second snapshot (should be identical pointer)
        let snap2 = manager.snapshot().await;
        assert!(Arc::ptr_eq(&snap1, &snap2));

        // Setup the lock to test mutation and publish
        let lock = manager.resolve_rwlock(|| async { Arc::new(10) }).await;

        // After write (CoW happens)
        {
            let mut guard = lock.write().await;
            *guard = 20;
            guard.commit(); // Ensure change is pushed back to StateManager
        }

        // After commit, snapshot changes
        let snap4 = manager.snapshot().await;
        assert_eq!(*snap4, 20);
        assert!(!Arc::ptr_eq(&snap1, &snap4));
    }

    #[tokio::test]
    #[should_panic(expected = "StateManager::snapshot() called before initialization")]
    async fn snapshot_panics_before_initialization() {
        let manager = StateManager::<i32>::new();
        let _ = manager.snapshot().await;
    }

    #[tokio::test]
    async fn snapshot_returns_initialized_snapshot() {
        let manager = StateManager::<i32>::new();
        let initial = manager.resolve_snapshot(|| async { Arc::new(7) }).await;
        let snapshot = manager.snapshot().await;

        assert_eq!(*snapshot, 7);
        assert!(Arc::ptr_eq(&initial, &snapshot));
    }

    #[tokio::test]
    async fn test_tracked_rwlock_notification() {
        let notify = Arc::new(Notify::new());
        let (tx, _rx) = watch::channel(Arc::new(0));
        let lock = TrackedRwLock {
            inner: TokioRwLock::new(Arc::new(0)),
            notify: notify.clone(),
            value_epoch: Arc::new(AtomicU64::new(0)),
            watch_tx: tx,
        };

        // Read doesn't notify
        {
            let _guard = lock.read().await;
            let wait = notify.notified();
            drop(_guard);
            assert!(!tokio::select! {
                _ = wait => true,
                _ = tokio::time::sleep(Duration::from_millis(10)) => false,
            });
        }

        // Write WITHOUT mutation does NOT notify (spurious wakeup prevention)
        {
            let _guard = lock.write().await;
            let wait = notify.notified();
            drop(_guard);
            assert!(
                tokio::select! {
                    _ = wait => false,
                    _ = tokio::time::sleep(Duration::from_millis(50)) => true,
                },
                "Write lock without mutation should NOT notify"
            );
        }

        // Write WITH mutation DOES notify
        {
            let mut guard = lock.write().await;
            *guard = 42; // Triggers DerefMut -> sets is_dirty
            let wait = notify.notified();
            drop(guard);
            assert!(
                tokio::select! {
                    _ = wait => true,
                    _ = tokio::time::sleep(Duration::from_millis(100)) => false,
                },
                "Write lock with mutation should notify"
            );
        }
    }

    #[tokio::test]
    async fn test_tracked_rwlock_commit_and_publish() {
        let notify = Arc::new(Notify::new());
        let (tx, mut rx) = watch::channel(Arc::new(10));
        let lock = TrackedRwLock {
            inner: TokioRwLock::new(Arc::new(10)),
            notify: notify.clone(),
            value_epoch: Arc::new(AtomicU64::new(0)),
            watch_tx: tx,
        };

        // Test commit
        {
            let mut guard = lock.write().await;
            *guard = 20;
            guard.commit();
            assert_eq!(**rx.borrow_and_update(), 20);
        }

        // Test publish (zero-copy replacement)
        {
            let mut guard = lock.write().await;
            guard.publish(Arc::new(30));
        }
        assert_eq!(**rx.borrow_and_update(), 30);
    }

    #[tokio::test]
    async fn test_tracked_mutex_notification() {
        let notify = Arc::new(Notify::new());
        let (tx, _rx) = watch::channel(Arc::new(0));
        let rw = Arc::new(TrackedRwLock {
            inner: TokioRwLock::new(Arc::new(0)),
            notify: notify.clone(),
            value_epoch: Arc::new(AtomicU64::new(0)),
            watch_tx: tx,
        });
        let lock = TrackedMutex { inner: rw };

        // Lock WITHOUT mutation does NOT notify (spurious wakeup prevention)
        {
            let _guard = lock.lock().await;
            let wait = notify.notified();
            drop(_guard);
            assert!(
                tokio::select! {
                    _ = wait => false,
                    _ = tokio::time::sleep(Duration::from_millis(50)) => true,
                },
                "Mutex lock without mutation should NOT notify"
            );
        }

        // Lock WITH mutation DOES notify
        {
            let mut guard = lock.lock().await;
            *guard = 99; // Triggers DerefMut -> sets is_dirty
            let wait = notify.notified();
            drop(guard);
            assert!(
                tokio::select! {
                    _ = wait => true,
                    _ = tokio::time::sleep(Duration::from_millis(100)) => false,
                },
                "Mutex lock with mutation should notify"
            );
        }
    }

    #[tokio::test]
    async fn changed_since_returns_after_already_committed_mutation() {
        let manager = StateManager::<i32>::with_value(1);
        let lock = manager.resolve_rwlock(|| async { Arc::new(1) }).await;
        let observed_epoch = manager.value_epoch();

        {
            let mut guard = lock.write().await;
            *guard = 2;
        }

        let changed_epoch = tokio::time::timeout(
            Duration::from_millis(50),
            manager.changed_since(observed_epoch),
        )
        .await
        .expect("changed_since should return for an already advanced epoch");

        assert_eq!(changed_epoch, observed_epoch + 1);
    }

    #[tokio::test]
    async fn changed_since_waits_when_epoch_is_unchanged() {
        let manager = StateManager::<i32>::with_value(1);
        let observed_epoch = manager.value_epoch();

        assert!(
            tokio::time::timeout(
                Duration::from_millis(50),
                manager.changed_since(observed_epoch)
            )
            .await
            .is_err(),
            "changed_since should wait while the observed epoch is current"
        );
    }

    #[tokio::test]
    async fn value_epoch_ignores_noop_write_lock() {
        let manager = StateManager::<i32>::with_value(1);
        let lock = manager.resolve_rwlock(|| async { Arc::new(1) }).await;
        let observed_epoch = manager.value_epoch();

        {
            let guard = lock.write().await;
            let _value = *guard;
        }

        assert_eq!(manager.value_epoch(), observed_epoch);
    }

    #[tokio::test]
    async fn value_epoch_advances_once_per_publication() {
        let manager = StateManager::<i32>::with_value(1);
        let lock = manager.resolve_rwlock(|| async { Arc::new(1) }).await;

        assert_eq!(manager.value_epoch(), 0);

        {
            let mut guard = lock.write().await;
            *guard = 2;
            guard.commit();
            assert_eq!(manager.value_epoch(), 1);
        }
        assert_eq!(manager.value_epoch(), 1);

        {
            let mut guard = lock.write().await;
            guard.commit();
        }
        assert_eq!(manager.value_epoch(), 1);

        {
            let mut guard = lock.write().await;
            guard.publish(Arc::new(3));
        }
        assert_eq!(manager.value_epoch(), 2);

        {
            let mut guard = lock.write().await;
            *guard = 4;
        }
        assert_eq!(manager.value_epoch(), 3);
    }
}
