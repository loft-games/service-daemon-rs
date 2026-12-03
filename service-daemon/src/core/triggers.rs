//! Built-in trigger host implementations.
//!
//! Each host implements [`TriggerHost<T>`] with a two-phase lifecycle:
//!
//! 1. **`setup`**: One-time initialisation -- acquire receivers, register cron
//!    jobs, etc. Resources are stored as struct fields.
//! 2. **`handle_step`**: Per-iteration logic -- wait for the next event using
//!    the resources initialised in `setup`.
//!
//! # Adding a new trigger host
//!
//! 1. Define a struct with the resources it needs.
//! 2. Implement `setup` to initialise those resources.
//! 3. Implement `handle_step` using `&mut self` to access them.
//! 4. Done! The engine takes care of the rest.

#[cfg(feature = "cron")]
use anyhow::Error;
use anyhow::Result;
use futures::future::BoxFuture;
use std::any::{Any, TypeId};
use std::ops::Deref;
use std::sync::Arc;
use tokio::sync::{Mutex, broadcast};
use tracing::warn;
#[cfg(feature = "cron")]
use tracing::{error, info};

use crate::core::di::{Provided, WatchableProvided};
use crate::core::managed_state::{TopicReceiver, TrackedNotify, TrackedSender};
#[cfg(feature = "cron")]
use crate::models::ServiceError;
use crate::models::policy::ScalingPolicy;
use crate::models::trigger::{TriggerHost, TriggerTransition};

// ===========================================================================
// SignalHost -- Signal (Notify) Trigger Host
// ===========================================================================

/// Signal-based trigger host.
///
/// Listens for notifications from a `TrackedNotify` and dispatches each
/// accepted notification. Ideal for lightweight, payload-free events.
///
/// # Aliases
/// `TT::Notify`, `TT::Event`, `TT::Signal`, `TT::Custom`.
pub struct SignalHost;

impl<T> TriggerHost<T> for SignalHost
where
    T: Provided + Deref<Target = TrackedNotify> + Send + Sync + 'static,
{
    type Payload = ();

    fn setup(_target: Arc<T>) -> BoxFuture<'static, Result<Self>> {
        Box::pin(async { Ok(SignalHost) })
    }

    fn handle_step<'a>(
        &'a mut self,
        target: &'a Arc<T>,
    ) -> BoxFuture<'a, TriggerTransition<Self::Payload>> {
        Box::pin(async move {
            TriggerTransition::Next((), Some(target.notified_with_identity().await))
        })
    }
}

/// Broadcast queue trigger host (fan-out).
///
/// Subscribes to a `tokio::sync::broadcast` channel and delivers every
/// received message to the handler. All subscribers see all messages.
///
/// The broadcast receiver is stored as a type-erased field (`Box<dyn Any>`)
/// because the payload type `P` is determined by the `TriggerHost<T>` impl
/// (not at the struct level). This avoids the previous `shelve` / magic-string
/// pattern while remaining compatible with the macro's unparameterized
/// `TT::Queue` alias.
///
/// # Aliases
/// `TT::Queue`, `TT::BQueue`, `TT::BroadcastQueue`.
pub struct TopicHost {
    /// Type-erased broadcast receiver bridge, initialized in `setup()`.
    /// Concrete type: `Arc<Mutex<TopicReceiver<P>>>`.
    receiver: Box<dyn Any + Send + Sync>,
    /// `TypeId` of the concrete receiver captured at `setup()` time.
    /// Cross-checked against the per-call `P` in `handle_step()` so a macro
    /// mismatch fails with an actionable diagnostic rather than a bare
    /// downcast panic.
    receiver_type: TypeId,
}

impl<T, P> TriggerHost<T> for TopicHost
where
    T: Provided + Deref<Target = TrackedSender<P>> + Send + Sync + 'static,
    P: Clone + Send + Sync + 'static,
{
    type Payload = P;

    fn setup(target: Arc<T>) -> BoxFuture<'static, Result<Self>> {
        Box::pin(async move {
            let rx: Arc<Mutex<TopicReceiver<P>>> = Arc::new(Mutex::new(target.subscribe_topic()));
            Ok(TopicHost {
                receiver: Box::new(rx),
                receiver_type: TypeId::of::<Arc<Mutex<TopicReceiver<P>>>>(),
            })
        })
    }

    fn handle_step<'a>(
        &'a mut self,
        _target: &'a Arc<T>,
    ) -> BoxFuture<'a, TriggerTransition<Self::Payload>> {
        Box::pin(async move {
            // Cross-check the setup-time `P` against the call-time `P`.
            // These must match because both are driven by the macro's generic
            // param; a mismatch would signal a framework bug (not user error).
            let expected = TypeId::of::<Arc<Mutex<TopicReceiver<P>>>>();
            assert_eq!(
                self.receiver_type, expected,
                "TopicHost payload type mismatch (setup `P` differs from handle_step `P`); \
                 this indicates a macro-generated invariant violation in service-daemon-macro"
            );

            // Recover the concrete receiver type from the type-erased field.
            let rx_bridge: &Arc<Mutex<TopicReceiver<P>>> = self
                .receiver
                .downcast_ref()
                .expect("TopicHost receiver type mismatch (internal bug)");

            // Hold the receiver lock across retries so a Lagged error does not
            // permanently stop the trigger: broadcast guarantees the next
            // `recv()` resumes from the new tail position. This matches the
            // recovery convention used by `LogService` and the topology
            // collector elsewhere in the framework.
            let mut rx = rx_bridge.lock().await;
            loop {
                match rx.recv().await {
                    Ok((payload, identity)) => return TriggerTransition::Next(payload, identity),
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        warn!(
                            skipped = n,
                            "Topic trigger lagged by {} messages, skipping and continuing", n
                        );
                        continue;
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        warn!("Topic trigger channel closed");
                        return TriggerTransition::Stop;
                    }
                }
            }
        })
    }

    /// TopicHost is a streaming event source -- declare elastic scaling.
    fn scaling_policy() -> Option<ScalingPolicy> {
        Some(ScalingPolicy::default())
    }
}

// ===========================================================================
// CronHost -- Cron Trigger Host
// ===========================================================================

#[cfg(feature = "cron")]
use croner::{
    Cron, JobType,
    errors::CronError,
    parser::{CronParser, FixedTimeRule, Seconds},
};
#[cfg(feature = "cron")]
use jiff::{ZonedDateTime, civil::DateTime};
#[cfg(feature = "cron")]
use std::time::Duration;
#[cfg(feature = "cron")]
use tokio::time::Instant;

/// Local-calendar cron trigger backed by Croner and Jiff.
///
/// Each host owns its schedule and waiting progress. Missed ticks coalesce into
/// at most one event; there is no process-wide scheduler or callback bridge.
/// Fixed-time jobs use Croner's `NoWildcard` DST classification. Small clock
/// rollbacks suppress repeated fixed-time runs; wildcard jobs follow the new
/// clock. Corrections larger than three hours reset the scheduling position.
///
/// # Aliases
/// `TT::Cron`.
#[cfg(feature = "cron")]
pub struct CronHost {
    cron: Cron,
    next: Option<ZonedDateTime>,
    observed: ZonedDateTime,
    observed_tick: Instant,
    suppress_until: Option<DateTime>,
}

#[cfg(feature = "cron")]
impl CronHost {
    // Recheck wall time even for distant schedules: Tokio timers use a
    // monotonic clock and cannot themselves notice a system-clock correction.
    const CLOCK_RECHECK: Duration = Duration::from_secs(1);
    const THREE_HOURS_NS: i128 = 3 * 60 * 60 * 1_000_000_000;

    fn new_at(schedule: &str, now: ZonedDateTime, tick: Instant) -> Result<Self> {
        let cron = CronParser::builder()
            .seconds(Seconds::Required)
            .dom_and_dow(true)
            .sloppy_ranges(true)
            .fixed_time_rule(FixedTimeRule::NoWildcard)
            .build()
            .parse(schedule)?;
        let mut host = Self {
            cron,
            next: None,
            observed: now.clone(),
            observed_tick: tick,
            suppress_until: None,
        };
        host.next = host.next_after(&now, false)?;
        Ok(host)
    }

    fn next_after(&self, now: &ZonedDateTime, inclusive: bool) -> Result<Option<ZonedDateTime>> {
        let start = match self.suppress_until {
            Some(boundary) if boundary > now.datetime() => {
                boundary.to_zoned_datetime(now.time_zone().clone())?
            }
            _ => now.clone(),
        };
        let mut next = match self
            .cron
            .find_next_occurrence(&start, inclusive && start == *now)
        {
            Ok(next) => Some(next),
            // Finite year expressions and impossible dates have no future
            // occurrence. Keep observing the clock so a large correction can
            // make a finite expression relevant again, without a retry loop.
            Err(CronError::TimeSearchLimitExceeded) => None,
            Err(error) => return Err(error.into()),
        };
        let large_fold = |offset| {
            matches!(offset,
                jiff::tz::AmbiguousOffset::Fold { before, after }
                    if i128::from(before.seconds() - after.seconds()) * 1_000_000_000 > Self::THREE_HOURS_NS
            )
        };
        let ambiguous = start.time_zone().to_ambiguous_timestamp(start.datetime());
        if self.cron.determine_job_type() == JobType::FixedTime
            && large_fold(ambiguous.offset())
            && ambiguous.later()? == start.timestamp()
        {
            // Croner always suppresses the second fixed-time DST occurrence.
            // A fold larger than three hours is instead a major correction:
            // ask Croner for the civil match and Jiff for its later instant.
            match self
                .cron
                .find_next_occurrence(&start.datetime(), inclusive && start == *now)
            {
                Ok(civil) => {
                    let candidate = start.time_zone().to_ambiguous_zoned_datetime(civil);
                    if large_fold(candidate.offset()) {
                        let candidate = candidate.later()?;
                        if next
                            .as_ref()
                            .is_none_or(|next| candidate.timestamp() < next.timestamp())
                        {
                            next = Some(candidate);
                        }
                    }
                }
                Err(CronError::TimeSearchLimitExceeded) => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(next)
    }

    /// Observe both clocks and accept at most one event, updating all progress
    /// synchronously before returning. Dropping `handle_step` never loses it.
    fn advance(&mut self, now: ZonedDateTime, tick: Instant) -> Result<bool> {
        let elapsed = tick.saturating_duration_since(self.observed_tick);
        let local_elapsed = now
            .datetime()
            .duration_since(self.observed.datetime())
            .as_nanos();
        let correction = local_elapsed - elapsed.as_nanos() as i128;
        let large_correction = correction.abs() > Self::THREE_HOURS_NS;
        let backwards = local_elapsed < 0 || correction <= -1_000_000_000;
        let instant_elapsed = now
            .timestamp()
            .duration_since(self.observed.timestamp())
            .as_nanos();
        let clock_backwards =
            instant_elapsed < 0 || instant_elapsed - elapsed.as_nanos() as i128 <= -1_000_000_000;
        let zone_changed = now.time_zone() != self.observed.time_zone();
        let fixed = self.cron.determine_job_type() == JobType::FixedTime;

        if large_correction {
            self.suppress_until = None;
        } else if backwards && fixed {
            self.suppress_until = Some(
                self.suppress_until
                    .map_or(self.observed.datetime(), |previous| {
                        previous.max(self.observed.datetime())
                    }),
            );
        }
        if self
            .suppress_until
            .is_some_and(|boundary| now.datetime() >= boundary)
        {
            self.suppress_until = None;
        }
        self.observed = now.clone();
        self.observed_tick = tick;

        if large_correction || zone_changed || (clock_backwards && !fixed) {
            // A major correction abandons the old timeline. Wildcard jobs may
            // run again at matching times after a small rollback as well.
            let current_second = jiff::Timestamp::from_second(now.timestamp().as_second())?
                .to_zoned_datetime(now.time_zone().clone());
            self.next = self.next_after(&current_second, true)?;
        }
        let Some(next) = &self.next else {
            return Ok(false);
        };
        if next.timestamp() > now.timestamp() {
            return Ok(false);
        }
        let suppressed = self
            .suppress_until
            .is_some_and(|boundary| next.datetime() <= boundary);
        // Resume strictly after now, rather than replaying each missed tick.
        self.next = self.next_after(&now, false)?;
        if self.next.is_none() {
            info!(schedule = %self.cron.pattern, "Cron schedule has no future occurrence; waiting for shutdown or clock correction");
        }
        Ok(!suppressed)
    }

    async fn wait_next(&mut self) -> TriggerTransition<()> {
        loop {
            let now = ZonedDateTime::now();
            match self.advance(now.clone(), Instant::now()) {
                Ok(true) => return TriggerTransition::Next((), None),
                Ok(false) => {}
                Err(error) => {
                    error!(schedule = %self.cron.pattern, %error, "Cron time calculation failed; stopping trigger");
                    return TriggerTransition::Stop;
                }
            }
            let delay = self.next.as_ref().map_or(Self::CLOCK_RECHECK, |next| {
                Duration::try_from(next.timestamp().duration_since(now.timestamp()))
                    .map_or(Self::CLOCK_RECHECK, |delay| delay.min(Self::CLOCK_RECHECK))
            });
            tokio::time::sleep(delay).await;
        }
    }
}

#[cfg(feature = "cron")]
impl<T> TriggerHost<T> for CronHost
where
    T: Provided + Deref<Target = String> + Send + Sync + 'static,
{
    type Payload = ();

    fn setup(target: Arc<T>) -> BoxFuture<'static, Result<Self>> {
        Box::pin(async move {
            let schedule = target.to_string();
            let host = Self::new_at(&schedule, ZonedDateTime::now(), Instant::now())
                .map_err(|source| {
                    error!(%schedule, error = %source, "CronHost setup failed; trigger will not fire");
                    Error::new(ServiceError::Fatal(format!(
                        "CronHost setup failed for schedule '{schedule}': {source}"
                    )))
                })?;
            info!(%schedule, timezone = ?host.observed.time_zone(), "Initialized local cron schedule");
            if host.next.is_none() {
                warn!(%schedule, "Cron schedule has no future occurrence");
            }
            Ok(host)
        })
    }

    fn handle_step<'a>(
        &'a mut self,
        _target: &'a Arc<T>,
    ) -> BoxFuture<'a, TriggerTransition<Self::Payload>> {
        Box::pin(self.wait_next())
    }
}

// ===========================================================================
// WatchHost -- State Change Trigger Host
// ===========================================================================

/// State-watch trigger host.
///
/// Fires once with the current state snapshot, then idles via
/// `TriggerTransition::Reload`. The generation-scoped dependency watch path
/// restarts us when the target provider changes.
///
/// # Aliases
/// `TT::Watch`, `TT::State`.
pub struct WatchHost;

impl<T> TriggerHost<T> for WatchHost
where
    T: WatchableProvided + Send + Sync + 'static,
{
    type Payload = ();

    fn setup(_target: Arc<T>) -> BoxFuture<'static, Result<Self>> {
        Box::pin(async { Ok(WatchHost) })
    }

    fn handle_step<'a>(
        &'a mut self,
        _target: &'a Arc<T>,
    ) -> BoxFuture<'a, TriggerTransition<Self::Payload>> {
        Box::pin(async {
            // Fire once, then tell the engine to idle until reload.
            TriggerTransition::Reload((), None)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::num::NonZeroUsize;
    use std::time::Duration;

    #[cfg(feature = "cron")]
    mod cron {
        use super::*;
        use jiff::ZonedDateTime;
        use tokio::time::Instant;

        fn zoned(value: &str) -> ZonedDateTime {
            value.parse().unwrap()
        }

        fn check_steps(schedule: &str, start: &str, steps: &[(&str, u64, bool)]) {
            let tick = Instant::now();
            let mut host = CronHost::new_at(schedule, zoned(start), tick).unwrap();
            for &(time, elapsed, expected) in steps {
                assert_eq!(
                    host.advance(zoned(time), tick + Duration::from_secs(elapsed))
                        .unwrap(),
                    expected,
                    "schedule {schedule}, observation {time}",
                );
            }
        }

        #[test]
        fn cron_no_wildcard_lists_suppress_the_second_dst_occurrence() {
            check_steps(
                "0 30 1,13 * * *",
                "2026-11-01T01:29:59-04:00[America/New_York]",
                &[
                    ("2026-11-01T01:30:00-04:00[America/New_York]", 1, true),
                    ("2026-11-01T01:00:00-05:00[America/New_York]", 1801, false),
                    ("2026-11-01T01:30:00-05:00[America/New_York]", 3601, false),
                    ("2026-11-01T13:30:00-05:00[America/New_York]", 46801, true),
                ],
            );
        }

        #[test]
        fn cron_wildcards_and_hourly_alias_run_in_both_dst_passes() {
            for (schedule, missed_in_first_hour) in [("0 */15 * * * *", true), ("@hourly", false)] {
                check_steps(
                    schedule,
                    "2026-11-01T00:59:59-04:00[America/New_York]",
                    &[
                        ("2026-11-01T01:00:00.25-04:00[America/New_York]", 1, true),
                        (
                            "2026-11-01T01:59:59-04:00[America/New_York]",
                            3600,
                            missed_in_first_hour,
                        ),
                        ("2026-11-01T01:00:00.25-05:00[America/New_York]", 3601, true),
                        ("2026-11-01T01:00:00.5-05:00[America/New_York]", 3601, false),
                    ],
                );
            }
        }

        #[test]
        fn cron_no_wildcard_stepped_ranges_remain_interval_jobs() {
            check_steps(
                "0 0 0-23/2 * * *",
                "2026-10-25T01:59:59+02:00[Europe/Berlin]",
                &[
                    ("2026-10-25T02:00:00+02:00[Europe/Berlin]", 1, true),
                    ("2026-10-25T02:00:00+01:00[Europe/Berlin]", 3601, true),
                ],
            );
        }

        #[test]
        fn cron_spring_gap_fixed_jobs_coalesce_and_wildcards_resume() {
            for schedule in ["0 15,30 2 * * *", "0 */15 * * * *"] {
                check_steps(
                    schedule,
                    "2026-03-08T01:59:59-05:00[America/New_York]",
                    &[
                        ("2026-03-08T03:00:00-04:00[America/New_York]", 1, true),
                        ("2026-03-08T03:00:00-04:00[America/New_York]", 1, false),
                    ],
                );
            }
        }

        #[test]
        fn cron_wildcards_repeat_after_a_manual_clock_rollback() {
            check_steps(
                "0 */5 * * * *",
                "2026-11-27T09:59:59+00:00[UTC]",
                &[
                    ("2026-11-27T10:00:00+00:00[UTC]", 1, true),
                    ("2026-11-27T09:55:00.25+00:00[UTC]", 2, true),
                    ("2026-11-27T09:55:00.5+00:00[UTC]", 2, false),
                    ("2026-11-27T10:00:00+00:00[UTC]", 302, true),
                ],
            );
        }

        #[test]
        fn cron_exact_three_hour_rollback_still_protects_fixed_jobs() {
            check_steps(
                "0 0 10 * * *",
                "2026-11-27T09:59:59+00:00[UTC]",
                &[
                    ("2026-11-27T10:00:00+00:00[UTC]", 1, true),
                    ("2026-11-27T07:00:01+00:00[UTC]", 2, false),
                    ("2026-11-27T10:00:00+00:00[UTC]", 10801, false),
                ],
            );
        }

        #[test]
        fn cron_large_rollback_resets_fixed_job_protection() {
            check_steps(
                "0 0 10 * * *",
                "2026-11-27T09:59:59+00:00[UTC]",
                &[
                    ("2026-11-27T10:00:00+00:00[UTC]", 1, true),
                    ("2026-11-27T06:59:59+00:00[UTC]", 2, false),
                    ("2026-11-27T10:00:00+00:00[UTC]", 10803, true),
                ],
            );
        }

        #[test]
        fn cron_large_timezone_rollback_uses_the_new_calendar_position() {
            // Kwajalein repeated 23 hours when moving across the date line.
            check_steps(
                "0 0 2 * * *",
                "1969-09-30T23:59:59+11:00[Pacific/Kwajalein]",
                &[
                    ("1969-09-30T01:00:00-12:00[Pacific/Kwajalein]", 1, false),
                    ("1969-09-30T02:00:00-12:00[Pacific/Kwajalein]", 3601, true),
                ],
            );
        }

        #[test]
        fn cron_small_forward_jump_coalesces_but_large_correction_discards_old_ticks() {
            check_steps(
                "0 0 10,11,12 * * *",
                "2026-11-27T09:59:59+00:00[UTC]",
                &[
                    ("2026-11-27T12:30:00+00:00[UTC]", 1, true),
                    ("2026-11-27T12:30:00+00:00[UTC]", 1, false),
                ],
            );
            check_steps(
                "0 0 1 * * *",
                "2026-11-27T00:59:59+00:00[UTC]",
                &[("2026-11-27T05:00:01+00:00[UTC]", 1, false)],
            );
        }

        #[test]
        fn cron_long_backpressure_is_not_a_clock_correction() {
            check_steps(
                "0 * * * * *",
                "2026-11-27T10:00:00+00:00[UTC]",
                &[
                    ("2026-11-27T15:00:30+00:00[UTC]", 18030, true),
                    ("2026-11-27T15:00:30+00:00[UTC]", 18030, false),
                    ("2026-11-27T15:01:00+00:00[UTC]", 18060, true),
                ],
            );
        }

        #[test]
        fn cron_restart_does_not_replay_downtime_and_finite_schedules_idle() {
            check_steps(
                "0 * * * * *",
                "2026-11-27T12:05:30+00:00[UTC]",
                &[
                    ("2026-11-27T12:05:30+00:00[UTC]", 0, false),
                    ("2026-11-27T12:06:00+00:00[UTC]", 30, true),
                ],
            );
            check_steps(
                "0 0 0 1 1 * 2027",
                "2026-12-31T23:59:59+00:00[UTC]",
                &[
                    ("2027-01-01T00:00:00+00:00[UTC]", 1, true),
                    ("2027-01-01T00:00:01+00:00[UTC]", 2, false),
                    ("2026-12-31T20:00:00+00:00[UTC]", 3, false),
                    ("2027-01-01T00:00:00+00:00[UTC]", 14403, true),
                ],
            );
        }

        #[test]
        fn cron_preserves_seconds_dom_and_dow_and_legacy_step_syntax() {
            let tick = Instant::now();
            let now = zoned("2026-11-27T00:00:01+00:00[UTC]");
            let host = CronHost::new_at("0 0 0 1 * MON", now.clone(), tick).unwrap();
            assert_eq!(host.next.unwrap(), zoned("2027-02-01T00:00:00+00:00[UTC]"));
            let host = CronHost::new_at("0/30 * * * * *", now.clone(), tick).unwrap();
            assert_eq!(host.next.unwrap(), zoned("2026-11-27T00:00:30+00:00[UTC]"));
            assert!(CronHost::new_at("not a schedule", now.clone(), tick).is_err());
            assert!(CronHost::new_at("30 2 * * *", now, tick).is_err());
        }

        #[derive(Clone)]
        struct Schedule(String);

        impl Deref for Schedule {
            type Target = String;
            fn deref(&self) -> &String {
                &self.0
            }
        }

        impl Provided for Schedule {
            async fn resolve() -> std::result::Result<Arc<Self>, crate::ProviderInitError> {
                unreachable!("CronHost tests construct the schedule provider directly")
            }
        }

        #[tokio::test]
        async fn cron_invalid_expression_is_a_fatal_setup_error() {
            let result =
                <CronHost as TriggerHost<Schedule>>::setup(Arc::new(Schedule("invalid".into())))
                    .await;
            let error = result.err().expect("invalid expression must fail setup");
            assert!(matches!(
                error.downcast_ref::<ServiceError>(),
                Some(ServiceError::Fatal(_))
            ));
        }

        #[tokio::test]
        async fn cron_wait_cancellation_preserves_schedule_progress() {
            use futures::FutureExt;
            let now = ZonedDateTime::now();
            let tick = Instant::now();
            let mut host = CronHost::new_at("0 0 0 1 1 * 2099", now, tick).unwrap();
            let expected = host.next.clone().unwrap();
            for _ in 0..3 {
                assert!(host.wait_next().now_or_never().is_none());
                assert_eq!(host.next.as_ref(), Some(&expected));
            }
            let elapsed = Duration::try_from(
                expected
                    .timestamp()
                    .duration_since(host.observed.timestamp()),
            )
            .unwrap();
            assert!(
                host.advance(expected, host.observed_tick + elapsed)
                    .unwrap()
            );
            assert!(host.next.is_none());
        }

        #[tokio::test]
        async fn cron_handle_step_delivers_an_overdue_event_to_the_runner_contract() {
            let now = ZonedDateTime::now();
            let before = now.checked_sub(jiff::SignedDuration::from_secs(2)).unwrap();
            let mut host = CronHost::new_at(
                "* * * * * *",
                before,
                Instant::now() - Duration::from_secs(2),
            )
            .unwrap();
            let target = Arc::new(Schedule("* * * * * *".into()));
            let event = tokio::time::timeout(
                Duration::from_secs(3),
                <CronHost as TriggerHost<Schedule>>::handle_step(&mut host, &target),
            )
            .await
            .unwrap();
            assert!(matches!(event, TriggerTransition::Next((), None)));
            assert!(host.next.as_ref().unwrap().timestamp() > host.observed.timestamp());
        }

        #[cfg(unix)]
        #[tokio::test]
        async fn cron_setup_uses_system_local_timezone() {
            const FLAG: &str = "SD_TEST_CRON_LOCAL_ZONE";
            if std::env::var_os(FLAG).is_some() {
                let host = <CronHost as TriggerHost<Schedule>>::setup(Arc::new(Schedule(
                    "0 0 9 * * *".into(),
                )))
                .await
                .unwrap();
                assert_eq!(host.observed.offset().seconds(), 8 * 60 * 60);
                assert_eq!(host.next.as_ref().unwrap().hour(), 9);
                assert_eq!(host.next.as_ref().unwrap().offset().seconds(), 8 * 60 * 60);
                return;
            }
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "core::triggers::tests::cron::cron_setup_uses_system_local_timezone",
                    "--nocapture",
                ])
                .env("TZ", "CST-8")
                .env(FLAG, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
        }

        #[test]
        fn cron_coalesces_missed_ticks_without_replaying_a_backlog() {
            let start = zoned("2026-11-27T12:00:00+00:00[UTC]");
            let tick = Instant::now();
            let mut host = CronHost::new_at("0 * * * * *", start, tick).unwrap();
            let resumed = zoned("2026-11-27T12:05:30+00:00[UTC]");
            assert!(
                host.advance(resumed.clone(), tick + Duration::from_secs(330))
                    .unwrap()
            );
            assert!(
                !host
                    .advance(resumed, tick + Duration::from_secs(330))
                    .unwrap()
            );
            assert_eq!(host.next.unwrap(), zoned("2026-11-27T12:06:00+00:00[UTC]"));
        }

        #[test]
        fn cron_fixed_time_does_not_repeat_after_a_small_clock_rollback() {
            let tick = Instant::now();
            let mut host = CronHost::new_at(
                "0 0 10 * * *",
                zoned("2026-11-27T09:59:59+00:00[UTC]"),
                tick,
            )
            .unwrap();
            assert!(
                host.advance(
                    zoned("2026-11-27T10:00:00+00:00[UTC]"),
                    tick + Duration::from_secs(1)
                )
                .unwrap()
            );
            assert!(
                !host
                    .advance(
                        zoned("2026-11-27T09:55:00+00:00[UTC]"),
                        tick + Duration::from_secs(2)
                    )
                    .unwrap()
            );
            assert!(
                !host
                    .advance(
                        zoned("2026-11-27T10:00:00+00:00[UTC]"),
                        tick + Duration::from_secs(302)
                    )
                    .unwrap()
            );
        }
    }

    #[derive(Clone)]
    struct TestQueueTarget<P>
    where
        P: Clone + Send + Sync + 'static,
    {
        sender: TrackedSender<P>,
    }

    impl<P> TestQueueTarget<P>
    where
        P: Clone + Send + Sync + 'static,
    {
        fn new(capacity: NonZeroUsize) -> Self {
            Self {
                sender: TrackedSender::new(capacity),
            }
        }
    }

    impl<P> Deref for TestQueueTarget<P>
    where
        P: Clone + Send + Sync + 'static,
    {
        type Target = TrackedSender<P>;

        fn deref(&self) -> &Self::Target {
            &self.sender
        }
    }

    impl<P> Provided for TestQueueTarget<P>
    where
        P: Clone + Send + Sync + 'static,
    {
        async fn resolve() -> std::result::Result<Arc<Self>, crate::ProviderInitError> {
            unreachable!("TopicHost unit tests pass constructed targets directly")
        }
    }

    /// Build a `TopicHost` the same way `<TopicHost as TriggerHost<T>>::setup`
    /// does internally, bypassing the `Provided` trait bound that requires a
    /// full daemon context. This mirrors the production body of `setup()`.
    fn make_topic_host_for<P>(sender: &TrackedSender<P>) -> TopicHost
    where
        P: Clone + Send + Sync + 'static,
    {
        let rx: Arc<Mutex<TopicReceiver<P>>> = Arc::new(Mutex::new(sender.subscribe_topic()));
        TopicHost {
            receiver: Box::new(rx),
            receiver_type: TypeId::of::<Arc<Mutex<TopicReceiver<P>>>>(),
        }
    }

    #[tokio::test]
    async fn topic_host_preserves_identity_across_fanout_and_buffered_sends() -> Result<()> {
        use crate::core::context::{__run_service_scope, DaemonResources, ServiceIdentity};
        use crate::models::ServiceInstanceId;
        use tokio_util::sync::CancellationToken;

        let target = Arc::new(TestQueueTarget::<u32>::new(NonZeroUsize::new(4).unwrap()));
        let mut first = TopicHost::setup(target.clone()).await?;
        let mut second = TopicHost::setup(target.clone()).await?;
        let mut raw = target.subscribe();
        let cloned_sender = target.sender.clone();

        let mut expected = Vec::new();
        for payload in 1..=2 {
            let source = ServiceInstanceId::new_v7();
            let sender = if payload == 1 { &target.sender } else { &cloned_sender };
            let message_id = __run_service_scope(
                ServiceIdentity::new(source, "publisher", CancellationToken::new(), CancellationToken::new()),
                DaemonResources::new(),
                || async {
                    assert_eq!(sender.send(payload).unwrap(), 3);
                    let (message_id, actual_source) = sender.last_id().unwrap();
                    assert_eq!(actual_source, source);
                    message_id
                },
            )
            .await;
            expected.push((payload, (message_id, source)));
        }
        let [(_, (first_message, _)), (_, (second_message, _))] = expected.as_slice() else {
            unreachable!("two publications were sent")
        };
        assert_ne!(first_message, second_message);
        for (payload, identity) in expected {
            assert_eq!(raw.try_recv()?, payload);
            for host in [&mut first, &mut second] {
                let transition = tokio::time::timeout(
                    Duration::from_secs(1),
                    host.handle_step(&target),
                )
                .await?;
                assert!(matches!(transition, TriggerTransition::Next(value, Some(id))
                    if value == payload && id == identity));
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn topic_host_reports_unknown_provenance_for_external_broadcasts() -> Result<()> {
        let (raw, _) = broadcast::channel(1);
        let target = Arc::new(TestQueueTarget {
            sender: TrackedSender::from_sender(raw.clone()),
        });
        let mut host = TopicHost::setup(target.clone()).await?;
        raw.send(42)?;
        target.send(43)?;
        let transition = tokio::time::timeout(Duration::from_secs(1), host.handle_step(&target)).await?;
        assert!(matches!(transition, TriggerTransition::Next(43, None)));
        Ok(())
    }

    #[derive(Clone)]
    struct TestSignalTarget(Arc<TrackedNotify>);

    impl Deref for TestSignalTarget {
        type Target = TrackedNotify;

        fn deref(&self) -> &Self::Target {
            &self.0
        }
    }

    impl Provided for TestSignalTarget {
        async fn resolve() -> std::result::Result<Arc<Self>, crate::ProviderInitError> {
            unreachable!("SignalHost unit tests pass constructed targets directly")
        }
    }

    #[tokio::test]
    async fn signal_host_fans_out_the_first_broadcast_identity() -> Result<()> {
        let target = Arc::new(TestSignalTarget(Arc::new(TrackedNotify::new())));
        let mut first = SignalHost;
        let mut second = SignalHost;
        let mut first_step = std::pin::pin!(first.handle_step(&target));
        let mut second_step = std::pin::pin!(second.handle_step(&target));
        assert!(futures::poll!(&mut first_step).is_pending());
        assert!(futures::poll!(&mut second_step).is_pending());

        target.notify_waiters();
        let first_identity = target.last_id().unwrap();
        target.notify_waiters();
        for step in [&mut first_step, &mut second_step] {
            let transition = tokio::time::timeout(Duration::from_secs(1), step).await?;
            assert!(matches!(transition, TriggerTransition::Next((), Some(id)) if id == first_identity));
        }
        Ok(())
    }

    #[tokio::test]
    #[should_panic(expected = "TopicHost payload type mismatch")]
    async fn topic_host_handle_step_panics_with_named_invariant_when_payload_type_changes() {
        let capacity = NonZeroUsize::new(4).expect("capacity should be non-zero");
        let sender_i32 = TrackedSender::<i32>::new(capacity);
        let mut host = make_topic_host_for(&sender_i32);
        let target_string = Arc::new(TestQueueTarget::<String>::new(capacity));

        <TopicHost as TriggerHost<TestQueueTarget<String>>>::handle_step(&mut host, &target_string)
            .await;
    }

    /// `TopicHost` must capture a concrete `TypeId` at setup time so that a
    /// macro-generated mismatch between the `P` passed to `setup()` and the
    /// `P` used in `handle_step()` fails with a named assertion rather than a
    /// bare downcast panic. This test pins the invariant for two payload
    /// types and verifies the TypeIds are distinct.
    #[test]
    fn topic_host_captures_concrete_receiver_type() {
        let capacity = std::num::NonZeroUsize::new(4).unwrap();
        let sender_i32 = TrackedSender::<i32>::new(capacity);
        let host_i32 = make_topic_host_for(&sender_i32);
        assert_eq!(
            host_i32.receiver_type,
            TypeId::of::<Arc<Mutex<TopicReceiver<i32>>>>(),
        );

        let sender_string = TrackedSender::<String>::new(capacity);
        let host_string = make_topic_host_for(&sender_string);
        assert_eq!(
            host_string.receiver_type,
            TypeId::of::<Arc<Mutex<TopicReceiver<String>>>>(),
        );

        assert_ne!(host_i32.receiver_type, host_string.receiver_type);
    }
}
