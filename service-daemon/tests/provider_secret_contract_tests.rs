#[path = "support/provider_context.rs"]
mod provider_context;

use service_daemon::{
    Provided, ProviderError, Registry, RestartPolicy, ServiceDaemon, provider, service,
};
use std::process::Command;
use std::sync::Mutex;
use std::time::Duration;

const ENV: &str = "SD_TEST_PROVIDER_SECRET_ENV";
const CASE: &str = "SD_TEST_PROVIDER_SECRET_CASE";
const PORT_FILE: &str = "service-daemon-rs-test-port-45a1f1";
const ENDPOINT_FILE: &str = "service-daemon-rs-test-endpoint-45a1f1";
const INVALID_ENDPOINT: &str = "endpoint fixture 45a1f1";
const INVALID_PORT: &str = "65536451";
const REDACTED: &str = "<redacted secret>";
static SECRET_FIXTURES: Mutex<()> = Mutex::new(());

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

#[provider(Listen(0), secret = ENDPOINT_FILE, env = ENV)]
struct SecretTcp;

#[cfg(unix)]
#[provider(UnixListen("unused.sock"), secret = ENDPOINT_FILE, env = ENV)]
struct SecretUnixListener;

#[cfg(unix)]
#[provider(UnixConnect("unused.sock"), secret = ENDPOINT_FILE, env = ENV)]
struct SecretUnixClient;

#[cfg(windows)]
#[provider(NamedPipeListen(r"\\.\pipe\unused"), secret = ENDPOINT_FILE, env = ENV)]
struct SecretPipeListener;

#[cfg(windows)]
#[provider(NamedPipeConnect(r"\\.\pipe\unused"), secret = ENDPOINT_FILE, env = ENV)]
struct SecretPipeClient;

#[provider(LocalIpcListen("unused"), secret = ENDPOINT_FILE, env = ENV)]
struct SecretIpcListener;

#[provider(LocalIpcConnect("unused"), secret = ENDPOINT_FILE, env = ENV)]
struct SecretIpcClient;

#[service(tags = ["__secret_endpoint_retry"])]
async fn secret_endpoint_retry(_endpoint: std::sync::Arc<SecretTcp>) -> anyhow::Result<()> {
    panic!("the test listener must fail initialization");
}

fn run_case(case: &str, env: Option<&str>) {
    run_case_with_stderr(case, env);
}

fn run_case_with_stderr(case: &str, env: Option<&str>) -> String {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", "secret_provider_child", "--nocapture"])
        .env(CASE, case)
        .env_remove(ENV);
    if case == "endpoint-secret-local-ipc-stale" {
        command.env("XDG_RUNTIME_DIR", "/run/secrets/sd-test-runtime");
    }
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
    String::from_utf8(output.stderr).unwrap()
}

#[test]
fn missing_secret_uses_environment_then_default() {
    let _fixtures = SECRET_FIXTURES.lock().unwrap();
    run_case("env", Some("23"));
    run_case("default", None);
    run_case("invalid-name", Some("23"));
}

#[test]
fn endpoint_environment_fallback_keeps_diagnostics() {
    let _fixtures = SECRET_FIXTURES.lock().unwrap();
    run_case("endpoint-env-port", Some(INVALID_PORT));
    run_case("endpoint-env-name", Some(INVALID_ENDPOINT));
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires a writable /run/secrets in an isolated mount namespace"]
fn endpoint_secret_is_redacted_in_errors_and_traces() {
    use std::fs;
    use std::net::TcpListener;
    use std::os::unix::net::UnixListener;
    use std::path::Path;

    let _fixtures = SECRET_FIXTURES.lock().unwrap();
    let file = Path::new("/run/secrets").join(ENDPOINT_FILE);
    fs::File::create_new(&file).unwrap();
    fs::write(&file, INVALID_PORT).unwrap();
    run_case("endpoint-secret-port", Some("0"));
    fs::write(&file, INVALID_ENDPOINT).unwrap();
    run_case("endpoint-secret-name", Some("valid-fallback"));

    let socket = file.with_extension("sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let path = socket.to_str().unwrap();
    fs::write(&file, path).unwrap();
    run_case("endpoint-secret-unix-conflict", None);
    drop(listener);
    let stderr = run_case_with_stderr("endpoint-secret-unix-stale", None);
    assert!(stderr.contains("Removed stale Unix socket file before binding"));
    assert!(stderr.contains(REDACTED));
    assert!(!stderr.contains(path));
    fs::remove_file(socket).unwrap();

    let logical_name = "ipc-fixture-45a1f1";
    use std::os::unix::fs::DirBuilderExt;
    let runtime = file.with_file_name("sd-test-runtime");
    let dir = runtime.join("service-daemon-rs");
    let mut builder = fs::DirBuilder::new();
    builder.mode(0o700);
    builder.create(&runtime).unwrap();
    builder.create(&dir).unwrap();
    let socket = dir.join(format!("{logical_name}.sock"));
    drop(UnixListener::bind(&socket).unwrap());
    fs::write(&file, logical_name).unwrap();
    let stderr = run_case_with_stderr("endpoint-secret-local-ipc-stale", None);
    assert!(stderr.contains("Removed stale local IPC Unix socket file before binding"));
    assert!(stderr.contains(REDACTED));
    assert!(!stderr.contains(logical_name));
    fs::remove_file(socket).unwrap();
    fs::remove_dir(dir).unwrap();
    fs::remove_dir(runtime).unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap().to_string();
    fs::write(&file, &address).unwrap();
    let stderr = run_case_with_stderr("endpoint-secret-retry", None);
    assert!(stderr.contains("Provider init retryable error"));
    assert!(stderr.contains("AddrInUse"));
    assert!(stderr.contains(REDACTED));
    assert!(!stderr.contains(&address));
    fs::remove_file(file).unwrap();
}

fn assert_endpoint_error(error: ProviderError, detail: &str, value: &str, secret: bool) {
    let ProviderError::Fatal(message) = error else {
        panic!("expected fatal endpoint failure, got {error:?}");
    };
    assert!(message.contains(detail), "{message}");
    if secret {
        assert!(message.contains(REDACTED), "{message}");
        assert!(!message.contains(value), "{message}");
    } else {
        assert!(message.contains(value), "{message}");
    }
}

async fn check_ipc_name_errors(secret: bool) {
    assert_endpoint_error(
        SecretIpcListener::try_new().err().unwrap(),
        "local IPC logical name",
        INVALID_ENDPOINT,
        secret,
    );
    assert_endpoint_error(
        SecretIpcClient::try_new().await.err().unwrap(),
        "local IPC logical name",
        INVALID_ENDPOINT,
        secret,
    );
    #[cfg(windows)]
    {
        assert_endpoint_error(
            SecretPipeListener::try_new().err().unwrap(),
            "local Windows named pipe",
            INVALID_ENDPOINT,
            secret,
        );
        assert_endpoint_error(
            SecretPipeClient::try_new().await.err().unwrap(),
            "local Windows named pipe",
            INVALID_ENDPOINT,
            secret,
        );
    }
}

async fn check_retry_diagnostics() {
    let daemon = ServiceDaemon::builder()
        .with_registry(
            Registry::builder()
                .with_tag("__secret_endpoint_retry")
                .build(),
        )
        .with_restart_policy(
            RestartPolicy::builder()
                .provider_init_timeout(Duration::from_millis(500))
                .build(),
        )
        .build();
    daemon.run().await;
    tokio::time::timeout(Duration::from_secs(5), daemon.wait())
        .await
        .unwrap()
        .unwrap();

    let value = std::fs::read_to_string(format!("/run/secrets/{ENDPOINT_FILE}")).unwrap();
    let diagnostics = daemon.diagnostics_snapshot();
    let failure = diagnostics
        .provider_failures
        .iter()
        .find(|failure| failure.provider == "SecretTcp")
        .expect("expected TCP initialization failure");
    let retry = failure.retry.as_ref().expect("expected retry diagnostics");
    assert!(retry.attempts > 0);
    assert!(!retry.recent_errors.is_empty());
    for error in std::iter::once(&failure.error).chain(&retry.recent_errors) {
        assert!(error.contains(REDACTED), "{error}");
        assert!(error.contains("AddrInUse"), "{error}");
        assert!(!error.contains(&value), "{error}");
    }
}

/// Run in a private mount namespace with the fixtures described in the test.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires a writable /run/secrets in an isolated mount namespace"]
fn secret_file_precedes_env_and_read_errors_are_fatal() {
    use std::fs;
    use std::path::Path;

    let _fixtures = SECRET_FIXTURES.lock().unwrap();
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
    if case.starts_with("endpoint-") {
        tracing_subscriber::fmt()
            .with_ansi(false)
            .with_max_level(tracing::Level::DEBUG)
            .with_writer(std::io::stderr)
            .init();
    }
    if case == "endpoint-secret-retry" {
        check_retry_diagnostics().await;
        return;
    }
    provider_context::run(async move {
        match case.as_str() {
            "endpoint-env-port" | "endpoint-secret-port" => assert_endpoint_error(
                SecretTcp::try_new().err().unwrap(),
                "Listen port",
                INVALID_PORT,
                case == "endpoint-secret-port",
            ),
            "endpoint-env-name" | "endpoint-secret-name" => {
                check_ipc_name_errors(case == "endpoint-secret-name").await;
            }
            #[cfg(unix)]
            "endpoint-secret-unix-conflict" => {
                let path = SecretUnixClient::try_new().await.unwrap();
                let path = path.path().to_str().unwrap();
                assert_endpoint_error(
                    SecretUnixListener::try_new().err().unwrap(),
                    "held by another live process",
                    path,
                    true,
                );
            }
            #[cfg(unix)]
            "endpoint-secret-unix-stale" => {
                SecretUnixListener::try_new().unwrap();
            }
            #[cfg(unix)]
            "endpoint-secret-local-ipc-stale" => {
                SecretIpcListener::try_new().unwrap();
            }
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
