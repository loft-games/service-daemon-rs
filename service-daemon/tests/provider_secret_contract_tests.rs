#[path = "support/provider_context.rs"]
mod provider_context;

use service_daemon::{Provided, ProviderError, provider};
use std::process::Command;

const ENV: &str = "SD_TEST_PROVIDER_SECRET_ENV";
const CASE: &str = "SD_TEST_PROVIDER_SECRET_CASE";
const PORT_FILE: &str = "service-daemon-rs-test-port-45a1f1";

#[derive(Clone)]
#[provider(7, env = ENV, secret = PORT_FILE)]
struct DefaultPort(u16);

#[derive(Clone)]
#[provider(secret = PORT_FILE, env = ENV)]
struct RequiredPort(u16);

#[derive(Clone)]
#[provider(secret = PORT_FILE)]
struct RequiredText(String);

#[derive(Clone, Debug)]
#[provider(7, secret = "../invalid-name", env = ENV)]
struct InvalidSecretName(u16);

#[provider(LocalIpcConnect("default-ipc"), secret = "service-daemon-rs-test-ipc-45a1f1", env = ENV)]
struct IpcClient;

fn run_case(case: &str, env: Option<&str>) {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", "secret_provider_child", "--nocapture"])
        .env(CASE, case)
        .env_remove(ENV);
    if let Some(env) = env {
        command.env(ENV, env);
    }
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "case {case}\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn missing_secret_uses_environment_then_default() {
    run_case("env", Some("23"));
    run_case("default", None);
    run_case("invalid-name", Some("23"));
}

/// Run in a private mount namespace with the fixtures described in the test.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires a writable /run/secrets in an isolated mount namespace"]
fn secret_file_precedes_env_and_read_errors_are_fatal() {
    use std::fs;
    use std::path::Path;

    let root = Path::new("/run/secrets");
    let port = root.join(PORT_FILE);
    let ipc = root.join("service-daemon-rs-test-ipc-45a1f1");
    // Exclusive creation avoids overwriting any existing files.
    fs::File::create_new(&port).unwrap();
    fs::File::create_new(&ipc).unwrap();
    fs::write(&port, " 42 \n").unwrap();
    fs::write(&ipc, "secret-ipc").unwrap();
    run_case("secret", Some("23"));

    fs::write(&port, "invalid-port").unwrap();
    run_case("malformed", Some("23"));
    fs::write(&port, "").unwrap();
    run_case("empty", Some("23"));
    fs::write(&port, [0xff]).unwrap();
    run_case("unreadable", Some("23"));

    fs::remove_file(port).unwrap();
    fs::remove_file(ipc).unwrap();
}

#[tokio::test]
async fn secret_provider_child() {
    let Ok(case) = std::env::var(CASE) else {
        return;
    };
    provider_context::run(async move {
        match case.as_str() {
            "env" => {
                assert_eq!(DefaultPort::default().0, 23);
                assert_eq!(RequiredPort::resolve().await.unwrap().0, 23);
                assert_eq!(IpcClient::try_new().await.unwrap().name(), "23");
            }
            "default" => {
                assert_eq!(DefaultPort::default().0, 7);
                assert_eq!(DefaultPort::resolve_managed().await.unwrap().0, 7);
                assert_eq!(IpcClient::try_new().await.unwrap().name(), "default-ipc");
                let error = RequiredPort::resolve().await.err().unwrap();
                assert!(error.to_string().contains("not set"));
            }
            "invalid-name" => {
                let error = <InvalidSecretName as Provided>::resolve().await.unwrap_err();
                assert!(error.to_string().contains("must be a file name"));
            }
            "secret" => {
                assert_eq!(DefaultPort::default().0, 42);
                assert_eq!(DefaultPort::resolve_managed().await.unwrap().0, 42);
                assert_eq!(RequiredPort::resolve().await.unwrap().0, 42);
                assert_eq!(RequiredText::resolve().await.unwrap().0, " 42 \n");
                assert_eq!(IpcClient::try_new().await.unwrap().name(), "secret-ipc");
            }
            "malformed" | "empty" => {
                assert_eq!(DefaultPort::default().0, 7);
                let error = RequiredPort::resolve().await.err().unwrap().to_string();
                let expected = if case == "empty" { "is empty" } else { "cannot be parsed" };
                assert!(error.contains(expected), "{error}");
                assert!(!error.contains("invalid-port"));
            }
            "unreadable" => {
                let error = DefaultPort::resolve_managed().await.err().unwrap();
                assert!(matches!(error, ProviderError::Fatal(message) if message.contains("cannot read provider secret")));
            }
            _ => panic!("unknown test case {case}"),
        }
    })
    .await;
}
