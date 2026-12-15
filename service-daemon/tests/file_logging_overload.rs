#![cfg(feature = "file-logging")]

use std::{
    fs,
    io::{BufRead, BufReader},
    path::PathBuf,
    process::Command,
    time::Duration,
};

use service_daemon::{
    FileLogCompression, FileLogConfig, Registry, RotationPolicy, ServiceDaemon,
    enable_file_logging, file_log_status,
};

const CHILD: &str = "SD_FILE_LOG_OVERLOAD_DIR";
const PRODUCERS: usize = 4;
const RECORDS_PER_PRODUCER: usize = 512;
const RECORD_MARKER: &str = "file-overload-record:";

struct TestDirectory(PathBuf);

impl Drop for TestDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn file_logging_preserves_a_concurrent_burst_across_rotations() -> anyhow::Result<()> {
    if let Some(directory) = std::env::var_os(CHILD) {
        let mut config = FileLogConfig::new(directory.to_string_lossy(), "burst.log");
        config.rotation = RotationPolicy::Interval(Duration::from_millis(400));
        config.rotation_jitter = 0.0;
        config.compression = match std::env::var_os("SD_OVERLOAD_GZIP") {
            Some(_) => FileLogCompression::Gzip,
            None => FileLogCompression::None,
        };
        let payload_size = if std::env::var_os("SD_OVERLOAD_DEFAULT_SIZE").is_some() {
            64 * 1024
        } else {
            config.max_file_size = Some(1024 * 1024);
            8 * 1024
        };
        enable_file_logging(config);
        service_daemon::try_init_logging()?;
        return tokio::runtime::Runtime::new()?.block_on(async {
            let daemon = ServiceDaemon::builder()
                .with_registry(Registry::builder().with_tag("__file_log__").build())
                .build();
            daemon.run().await;
            let active = PathBuf::from(directory).join("burst.log");
            tokio::time::timeout(Duration::from_secs(10), async {
                while !active.exists() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }).await?;
            std::thread::scope(|scope| {
                for producer in 0..PRODUCERS {
                    scope.spawn(move || {
                        let payload = "a".repeat(payload_size);
                        for offset in 0..RECORDS_PER_PRODUCER {
                            let sequence = producer * RECORDS_PER_PRODUCER + offset;
                            tracing::trace!(target: "overload_fixture", "{RECORD_MARKER}{sequence} {payload}");
                        }
                    });
                }
            });
            tokio::time::sleep(Duration::from_millis(450)).await;
            tracing::trace!(target: "overload_fixture", "archive time boundary");
            tokio::time::timeout(Duration::from_secs(10), async {
                while !fs::read_dir(active.parent().unwrap()).unwrap().any(|entry| {
                    entry.unwrap().file_name().to_string_lossy().contains(".segment.")
                }) {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }).await?;
            daemon.shutdown();
            daemon.wait().await?;
            let status = file_log_status().expect("final writer status");
            assert!(status.shutdown_synced, "{status:?}");
            assert_eq!(status.io_errors, 0, "{status:?}");
            assert_eq!(status.rejected_records, 0, "{status:?}");
            assert_eq!(status.unwritten_records, 0, "{status:?}");
            Ok(())
        });
    }

    for (default_size, gzip) in [(false, false), (false, true), (true, false)] {
        let directory = TestDirectory(
            std::env::temp_dir()
                .canonicalize()?
                .join(format!("sd-log-overload-{}", uuid::Uuid::now_v7())),
        );
        fs::create_dir_all(&directory.0)?;
        let mut command = Command::new(std::env::current_exe()?);
        command
            .args([
                "--exact",
                "file_logging_preserves_a_concurrent_burst_across_rotations",
                "--nocapture",
            ])
            .env(CHILD, &directory.0)
            .env("RUST_LOG", "overload_fixture=trace")
            .env_remove("SD_OVERLOAD_GZIP")
            .env_remove("SD_OVERLOAD_DEFAULT_SIZE");
        if gzip {
            command.env("SD_OVERLOAD_GZIP", "1");
        }
        if default_size {
            command.env("SD_OVERLOAD_DEFAULT_SIZE", "1");
        }
        let output = command.output()?;
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stderr}");
        let mut counts = vec![0; PRODUCERS * RECORDS_PER_PRODUCER];
        let mut fragments = 0;
        let mut compressed_fragments = 0;
        for entry in fs::read_dir(&directory.0)? {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with("burst.segment.") {
                fragments += 1;
            } else if name != "burst.log" && !name.starts_with(".burst.log.closed.") {
                continue;
            }
            let file = fs::File::open(entry.path())?;
            let reader: Box<dyn BufRead> = if name.ends_with(".gz") {
                compressed_fragments += 1;
                Box::new(BufReader::new(flate2::read::MultiGzDecoder::new(file)))
            } else {
                Box::new(BufReader::new(file))
            };
            for line in reader.lines() {
                let event: serde_json::Value = serde_json::from_str(&line?)?;
                if let Some(message) = event["message"]
                    .as_str()
                    .and_then(|s| s.strip_prefix(RECORD_MARKER))
                {
                    let (sequence, _) = message
                        .split_once(' ')
                        .expect("sequence followed by payload");
                    counts[sequence.parse::<usize>()?] += 1;
                }
            }
        }
        let missing = counts.iter().filter(|&&count| count == 0).count();
        let duplicates: usize = counts
            .iter()
            .map(|&count| usize::saturating_sub(count, 1))
            .sum();
        assert_eq!(
            (missing, duplicates),
            (0, 0),
            "default_size={default_size}, gzip={gzip}\n{stderr}"
        );
        assert!(fragments > 0);
        assert_eq!(compressed_fragments > 0, gzip, "{stderr}");
    }
    Ok(())
}
