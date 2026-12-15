#![cfg(feature = "file-logging")]

use std::{fs, path::PathBuf, time::Duration};

use service_daemon::{
    FileLogCompression, FileLogConfig, Registry, RestartPolicy, ServiceDaemon, enable_file_logging,
    file_log_status,
};

struct TestPath(PathBuf);

impl Drop for TestPath {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
async fn file_logging_reports_an_unavailable_path_and_recovers_queued_records() -> anyhow::Result<()>
{
    let path = TestPath(std::env::temp_dir().join(format!(
        "sd-file-logging-invalid-dir-{}",
        uuid::Uuid::now_v7()
    )));
    fs::write(&path.0, b"not a directory")?;

    let mut config = FileLogConfig::new(path.0.to_string_lossy(), "test-app");
    config.compression = FileLogCompression::None;
    enable_file_logging(config);
    service_daemon::try_init_logging()?;

    let daemon = ServiceDaemon::builder()
        .with_registry(Registry::builder().with_tag("__file_log__").build())
        .with_restart_policy(RestartPolicy::for_testing())
        .build();
    daemon.run().await;

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(status) = file_log_status()
                && status.storage_error.is_some()
            {
                assert!(status.io_errors > 0);
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;

    // A stalled file forwarder eventually fills the bounded downstream
    // queues. The producer still completes before the path is restored.
    const RECORDS: usize = 2048;
    tokio::time::timeout(
        Duration::from_secs(2),
        tokio::task::spawn_blocking(|| {
            for sequence in 0..RECORDS {
                tracing::error!(target: "sd_file_degrade_test", "unavailable:{sequence:04}");
            }
        }),
    )
    .await??;
    assert!(file_log_status().is_some_and(|status| status.pending_bytes > 0));
    fs::remove_file(&path.0)?;
    fs::create_dir(&path.0)?;
    tokio::time::timeout(Duration::from_secs(5), async {
        while file_log_status().is_none_or(|status| status.storage_error.is_some()) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;

    daemon.shutdown();
    tokio::time::timeout(Duration::from_secs(5), daemon.wait()).await??;
    let output = fs::read_to_string(path.0.join("test-app"))?;
    let mut counts = vec![0; RECORDS];
    for line in output.lines() {
        let log: serde_json::Value = serde_json::from_str(line)?;
        if let Some(sequence) = log["message"]
            .as_str()
            .and_then(|message| message.strip_prefix("unavailable:"))
        {
            counts[sequence.parse::<usize>()?] += 1;
        }
    }
    assert!(counts.iter().all(|count| *count == 1));
    let status = file_log_status().expect("final writer status");
    assert!(status.shutdown_synced);
    assert_eq!(status.rejected_records, 0);
    assert_eq!(status.unwritten_records, 0);
    Ok(())
}
