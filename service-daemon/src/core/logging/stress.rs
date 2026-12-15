//! End-to-end opt-in workload for the production subscriber and services.
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

use crate::{FileLogCompression, FileLogConfig, Registry, RotationPolicy, ServiceDaemon};

static ROTATION_NS: AtomicU64 = AtomicU64::new(0);
static ROTATIONS: AtomicU64 = AtomicU64::new(0);
static RETIREMENT_NS: AtomicU64 = AtomicU64::new(0);
static ARCHIVE_STEPS: AtomicU64 = AtomicU64::new(0);
static ARCHIVING: AtomicBool = AtomicBool::new(false);

pub(super) fn rotation(elapsed: Duration) {
    ROTATION_NS.fetch_max(elapsed.as_nanos() as u64, Relaxed);
    ROTATIONS.fetch_add(1, Relaxed);
}

#[cfg(target_os = "linux")]
pub(super) fn retirement(elapsed: Duration) {
    RETIREMENT_NS.fetch_max(elapsed.as_nanos() as u64, Relaxed);
}

pub(super) fn archive_step(active: bool) {
    ARCHIVING.store(active, Relaxed);
    if active {
        ARCHIVE_STEPS.fetch_add(1, Relaxed);
    }
}

fn percentile(times: &mut [u64]) -> u64 {
    times.sort_unstable();
    times
        .get(times.len().saturating_sub(1) * 99 / 100)
        .copied()
        .unwrap_or(0)
}

#[test]
#[ignore = "run with a fresh directory and a parent process that reads stderr"]
fn unified_logging_stress() -> anyhow::Result<()> {
    const PRODUCERS: usize = 4;
    const PAYLOAD_BYTES: usize = 8192;
    let directory = std::env::var("SD_STRESS_DIRECTORY")?;
    let rate: usize = std::env::var("SD_STRESS_RATE")?.parse()?;
    let records: usize = std::env::var("SD_STRESS_RECORDS")?.parse()?;
    anyhow::ensure!(records.is_multiple_of(PRODUCERS) && rate > 0);

    let mut config = FileLogConfig::new(&directory, "stress.log");
    config.rotation = RotationPolicy::Interval(Duration::from_secs(2));
    config.rotation_jitter = 0.0;
    config.compression = if std::env::var_os("SD_STRESS_GZIP").is_some() {
        FileLogCompression::Gzip
    } else {
        FileLogCompression::None
    };
    crate::try_enable_file_logging(config)?;
    crate::try_init_logging()?;

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let daemon = ServiceDaemon::builder()
            .with_registry(Registry::builder().with_tag("__log__").with_tag("__file_log__").build())
            .build();
        daemon.run().await;
        tokio::time::timeout(Duration::from_secs(5), async {
            while !std::path::Path::new(&directory).join("stress.log").exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }).await?;

        let probing = std::sync::Arc::new(AtomicBool::new(true));
        let probe = tokio::spawn({
            let probing = probing.clone();
            async move {
                let mut idle = Vec::new();
                let mut active = Vec::new();
                let mut marks = 0;
                let mut deadline = tokio::time::Instant::now();
                while probing.load(Relaxed) {
                    deadline += Duration::from_millis(10);
                    tokio::time::sleep_until(deadline).await;
                    let elapsed = (tokio::time::Instant::now() - deadline).as_nanos() as u64;
                    if ARCHIVING.load(Relaxed) {
                        active.push(elapsed);
                    } else {
                        idle.push(elapsed);
                    }
                    if (active.len() + idle.len()).is_multiple_of(20) {
                        tracing::info!(target: "stress_fixture", "PROBE_INFO {marks:06}");
                        tracing::warn!(target: "stress_fixture", "PROBE_WARN {marks:06}");
                        marks += 1;
                    }
                }
                (active, idle, marks)
            }
        });

        let start = Instant::now() + Duration::from_millis(20);
        let mut measurements = tokio::task::spawn_blocking(move || {
            std::thread::scope(|scope| {
                let producers: Vec<_> = (0..PRODUCERS).map(|worker| {
                    scope.spawn(move || {
                        let mut pattern = String::with_capacity(PAYLOAD_BYTES);
                        let mut seed = worker as u32 + 1;
                        for _ in 0..160 {
                            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                            pattern.push(char::from(b'a' + (seed >> 24) as u8 % 26));
                        }
                        let payload = pattern.repeat(PAYLOAD_BYTES.div_ceil(pattern.len()));
                        let payload = &payload[..PAYLOAD_BYTES];
                        let mut calls = Vec::with_capacity(records / PRODUCERS);
                        for sequence in (worker..records).step_by(PRODUCERS) {
                            if sequence / PRODUCERS % 8 == 0 {
                                let due = start + Duration::from_secs_f64(sequence as f64 / rate as f64);
                                std::thread::sleep(due.saturating_duration_since(Instant::now()));
                            }
                            let before = Instant::now();
                            tracing::trace!(target: "stress_fixture", "ITEM {sequence:09} {payload}");
                            calls.push(before.elapsed().as_nanos() as u64);
                        }
                        calls
                    })
                }).collect();
                producers.into_iter().flat_map(|producer| producer.join().unwrap()).collect::<Vec<_>>()
            })
        }).await?;
        let elapsed = start.elapsed().as_secs_f64();
        probing.store(false, Relaxed);
        let (mut active, mut idle, marks) = probe.await?;
        daemon.shutdown();
        daemon.wait().await?;

        let status = crate::file_log_status().expect("file log status");
        assert!(status.shutdown_synced, "{status:?}");
        println!("SD_STRESS {}", serde_json::json!({
            "records": records,
            "producer_mib_s": (records * PAYLOAD_BYTES) as f64 / (1024.0 * 1024.0 * elapsed),
            "call_max_ns": measurements.iter().copied().max(),
            "call_p99_ns": percentile(&mut measurements),
            "ingress_peak_bytes": super::dispatch::dispatcher().unwrap().peak_ingress_bytes(),
            "rotate_max_ns": ROTATION_NS.load(Relaxed),
            "retirement_max_ns": RETIREMENT_NS.load(Relaxed),
            "rotations": ROTATIONS.load(Relaxed),
            "archive_steps": ARCHIVE_STEPS.load(Relaxed),
            "probe_archive_count": active.len(),
            "probe_archive_max_ns": active.iter().copied().max(),
            "probe_archive_p99_ns": percentile(&mut active),
            "probe_idle_max_ns": idle.iter().copied().max(),
            "probe_idle_p99_ns": percentile(&mut idle),
            "expected_console_probes": marks * 2,
            "console_drops": super::services::console_drops(),
            "io_errors": status.io_errors,
            "unwritten": status.unwritten_records,
            "rejected": status.rejected_records,
        }));
        Ok(())
    })
}
