# Provider Strategy Guide

This guide helps you choose how to provide dependencies in your `service-daemon-rs` application. Matching the provider form to the resource keeps framework extension points focused.

---

## 1. Choosing Your Strategy

There are four ways to define a Provider. Choose based on your use case:

| Strategy | When to Use | Example |
| :--- | :--- | :--- |
| **Simple Value** | Static configuration, primitive types, or simple wrappers. | `Port(i32)`, `Config(String)` |
| **Async Function** | External systems, database connections, MQTT, heavy initialization. | `MqttBus`, `DatabasePool` |
| **Built-in template** | Low-level architecture primitives for synchronization, signaling, or networking. | `Notify`, `Listen`, `Queue` |
| **Provider contract** | A shared crate owns the injectable type, while the final app supplies one or more local implementations. | `#[provider_contract]` + `#[provider_impl]` |

---

### Values from environment variables and secret files

For value providers such as `#[provider(true, env = "VERIFY_SSL")]`,
environment conversion follows the field's underlying type:

- `String` preserves whitespace. Other types first apply `str::trim()`.
- An empty value after this step uses the declared default. Without a default,
  it is a missing required configuration and initialization fails fatally.
- For `bool`, `false`, `off`, and `no` (ASCII case-insensitive), and exactly `0`, mean
  `false`. Every other nonempty value means `true`.
- Other types use `FromStr` after trimming. Invalid input uses the default when
  provided, otherwise it is a fatal parse error.
- An absent or unreadable environment variable retains the same fallback or
  required-configuration failure behavior.

Thus `" OFF "` means `false`, and `"   "` uses the default for a bool. For a
`String`, `""` uses the default but `"   "` remains three spaces. Type aliases
follow their underlying type. Socket and address templates apply their own
validation to the selected value.

For sensitive configuration, declare a single-field tuple struct with the
`Secret` template.

```rust
use service_daemon::provider;

#[provider(Secret("app_port"), env = "PORT")]
pub struct SecretValue(u64);
```

On Unix, this reads `/run/secrets/app_port` as UTF-8 and tries the optional
`PORT` fallback only if the file is missing. Native Windows uses the `env`
source directly, so `PORT` must be configured there. A missing required value,
an empty or invalid value, or a file read error fails initialization. Both names
accept string literals or paths to `const` or `static` values of type
`&'static str`. The value uses the same type conversion as environment
configuration. The provider stores a `Secret<T>`, redacts `Display` and
`Debug` for either source, and exposes the value through `expose_secret()`.

Nest `Secret("name")` inside an endpoint template to configure its address, path,
or name using the same platform rules.

```rust
use service_daemon::provider;

#[provider(Listen(Secret("bind_addr")), env = "BIND_ADDR")]
pub struct ServerListener;
```

The TCP, Unix socket, Windows named pipe, and LocalIpc templates redact sensitive
endpoint details in formatting and initialization diagnostics. Their explicit
accessors, such as `local_addr()`, `path()`, and `name()`, still return the
actual endpoint. Plain endpoint declarations retain their normal formatting.

Migrate declarations with `secret = ...` to the standalone or nested
`Secret("name")` template. A sensitive provider requires a configured value from
the file or environment. The macro supplies `Clone` and `Debug` for value
providers. Put any explicit `#[derive(...)]` below `#[provider(...)]`.

## 2. Prefer `#[provider] async fn` for custom resources

For custom providers such as MQTT, Redis, or HTTP clients, use an `async fn` provider instead of changing the framework's built-in templates.

Use the `#[provider]` attribute on an `async fn`:

```rust
use service_daemon::provider;

#[derive(Clone)]
pub struct MqttBus { /* ... */ }

#[provider]
pub async fn mqtt_provider() -> MqttBus {
    // 1. Complex initialization logic here
    let client = connect_to_mqtt().await;
    
    // 2. Background tasks (if needed)
    tokio::spawn(async move { /* lifecycle management */ });

    // 3. Return the type
    MqttBus { client }
}
```

### Why this works well
1. **No framework changes**: Application-specific resources stay in application code.
2. **Full initialization control**: Certificates, retries, and settings stay in the provider body.
3. **Scoped sharing**: Services in the same daemon share a provider slot. Other daemons initialize independently; simulation overrides replace only their own daemon slot.
4. **DI usage**: Inject `Arc<MqttBus>` into any `#[service]` just like a regular provider.

---

## 3. Providing a service handle

Providers can expose a handle to a service definition with `service_handle!(...)`.
This is useful when one provider needs to pass a service definition handle to
another service without looking up the registry by string name.

```rust
use service_daemon::{ProviderError, ServiceHandle, provider, service, service_handle};

struct WorkerJob {
    id: u64,
}

#[service(tags = ["workers"])]
async fn worker_service(#[input] job: &WorkerJob) -> anyhow::Result<()> {
    let _ = job.id;
    service_daemon::done();
    service_daemon::wait_shutdown().await;
    Ok(())
}

#[derive(Clone)]
pub struct WorkerService(ServiceHandle);

#[provider]
pub fn worker_service_handle() -> Result<WorkerService, ProviderError> {
    service_handle!(worker_service).map(WorkerService)
}
```

`service_handle!(worker_service)` targets the wrapper generated by `#[service]`
and resolves it against the current daemon's registry projection. The returned
`ServiceHandle` identifies the selected service definition inside the current
daemon. It carries the daemon identity plus a weak daemon-local control
reference, exposes the static entry metadata such as `ServiceEntryId` and name,
does not identify a running service instance, and does not contain a
`ServiceInstanceId`.

After a service definition is materialized by a daemon, the runtime instance is
identified separately by `ServiceInstanceHandle`. That instance handle carries
both `ServiceInstanceId` and `ServiceEntryId`, so operational APIs can address a
specific running instance while still grouping it back to the static service
definition. Like `ServiceHandle`, it uses a weak daemon-local control reference,
so keeping an instance handle does not keep the daemon alive. `ServiceHandle::instances()`
lists existing runtime instances for that service in the owning daemon.
`DaemonInstanceHandle` also lists instances for the whole daemon or delegates by
`ServiceHandle`. The returned `ServiceInstanceHandle` can read its own status
and runtime facts, request shutdown, wait for shutdown, or remove daemon-local
runtime state for that instance. After the owning daemon is gone, status reads
report `Terminated`, runtime snapshots return `None`, and stop/remove
requests return `false`.

Service definitions without `#[input]` create one runtime instance when the
daemon starts. A service definition with one `#[input] value: &T` parameter is a
template service: it is still selected by the daemon projection and can be
resolved with `service_handle!(...)`, but `ServiceHandle::instances()` starts
empty. `ServiceHandle::create(input).await` accepts an owned `T`, stores it with
the instance, and registers a new runtime instance without starting it.
`ServiceInstanceHandle::start().await` starts a created instance, and
`ServiceHandle::start(input).await` is the create-and-start convenience path.
The daemon must have entered `run()` first. Calls made after `run()` starts but
before startup waves finish wait until startup is complete, so provider code
should only resolve and pass the handle; already-started services should submit
instance creation or startup:

```rust
struct WorkerJob {
    id: u64,
}

#[service(tags = ["workers"])]
async fn worker_service(#[input] job: &WorkerJob) -> anyhow::Result<()> {
    let _ = job.id;
    service_daemon::done();
    service_daemon::wait_shutdown().await;
    Ok(())
}

#[service(tags = ["controller"])]
async fn controller(worker: std::sync::Arc<WorkerService>) -> anyhow::Result<()> {
    service_daemon::done();
    let service = worker.0.clone();
    tokio::spawn(async move {
        let instance = service.start(WorkerJob { id: 1 }).await?;
        instance.remove().await?;
        Ok::<(), anyhow::Error>(())
    });
    service_daemon::wait_shutdown().await;
    Ok(())
}
```

Handle resolution needs daemon scope. Calling it outside daemon context fails
because there is no daemon projection. If the service is
linked into the binary but excluded by the daemon's tag-filtered registry, the
provider fails with a diagnostic provider initialization error. If the target
function is not a `#[service]` entry or its module is not linked into the binary,
resolution fails as an unlinked target.

---

## 4. Cross-crate provider contracts

Use `#[provider_contract]` when a shared crate defines the type that services
inject, but a downstream binary must choose the concrete implementation. This
keeps the dependency key as the shared value type and avoids implementing
provider traits on a foreign type.

For a step-by-step setup across a shared crate, application crate, and final
binary, see the [cross-crate provider tutorial](tutorial/cross-crate-provider-contracts.md).

In the shared crate:

```rust
use service_daemon::{provider_contract, service};
use std::sync::Arc;

#[derive(Clone)]
#[provider_contract(eager = true)]
pub struct SharedSettings {
    source: &'static str,
}

#[service]
pub async fn settings_consumer(settings: Arc<SharedSettings>) -> anyhow::Result<()> {
    let _ = settings.source;
    Ok(())
}
```

In the final app crate:

```rust
use service_daemon::{ProviderError, provider_impl};
use shared::SharedSettings;

#[provider_impl(priority = 80)]
pub async fn primary_settings() -> Result<SharedSettings, ProviderError> {
    Err(ProviderError::Unavailable("not configured here".to_owned()))
}

#[provider_impl(priority = 10)]
pub async fn fallback_settings() -> SharedSettings {
    SharedSettings { source: "fallback" }
}
```

If these implementation functions are compiled into a library target and the
final binary or integration test has no other reference to that library, link it
for its registration side effects:

```rust
use implementation_crate as _;
```

Rust does not link an otherwise unused library merely because it appears in
`Cargo.toml`. The underscore import makes the target boundary explicit while the
candidate functions remain private.

Rules:

- `#[provider_contract]` is applied to the shared output struct and generates
  the normal `Provided`, `ManagedProvided`, and `WatchableProvided` capabilities
  for that type.
- `#[provider_impl]` is applied to local functions returning the contract type
  or `Result<T, ProviderError>`. The return type must implement
  `ProviderContract`, which the contract macro provides.
- A library containing candidates must be referenced by every final binary or
  integration-test target that expects those registrations. Use
  `use implementation_crate as _;` when no ordinary symbol is needed.
- Candidates are tried by descending `priority`; the default priority is `50`.
  Equal priorities are ordered by module path and function name for stable
  fallback behavior.
- Candidate dependencies remain lazy until that candidate is actually attempted.
  Dependencies from lower-priority candidates cannot block a successful
  higher-priority candidate. All candidate dependency edges still participate
  in startup cycle validation.
- `ProviderError::Unavailable` means "this candidate does not apply in the
  current deployment" and advances to the next candidate.
- `ProviderError::Retryable` retries the current candidate until
  `provider_init_timeout`; timeout advances to the next candidate.
- `ProviderError::Fatal` stops the whole contract initialization.
- If no candidate exists, the contract fails provider initialization fatally and
  emits an error-level log. Ordinary `#[provider]` has no fallback, so returning
  `Unavailable` there is fatal.
- `#[provider_contract(eager = true)]` opts a reachable contract into startup
  initialization; the default and `eager = false` remain lazy.
- Every contract is cached per daemon, regardless of which candidate is selected
  or whether its service handle lookup is extracted into a helper.
- Fatal errors, panics, cancellation, and retry-timeout facts retain the existing
  provider-init source diagnostics. If every non-fatal candidate is exhausted,
  the contract ends through the normal user-provider fatal boundary.

The full runnable reference is `cargo run -p example-provider-contract`.

---

## 5. When to use a built-in template

Built-in templates are hardcoded forms inside the `#[provider]` macro. They generate repeated wrapper code for primitives that many applications need.

| Template | Alias | Logic |
| :--- | :--- | :--- |
| `Notify` | `Event` | A `tokio::sync::Notify` wrapper for one-to-one or one-to-all signaling. |
| `Queue(T)` | `BQueue`, `BroadcastQueue` | A `tokio::sync::broadcast` channel for fan-out event distribution. |
| `Listen(PortOrAddr)` | - | A `std::net::TcpListener` wrapper; start with `Listen(8080)` to listen on all IPv4 interfaces. Combined with `eager = true`, binds during the system startup wave; otherwise lazy on first injection. |
| `UnixListen(Path)` | - | **Unix-only.** A `std::os::unix::net::UnixListener` wrapper. Mirrors `Listen` but adds detect-and-unlink for stale socket files (refuses fatally if a live process holds the path). Use `accept().await?` for the common accept loop or `get()?` for manual FD cloning. |
| `UnixConnect(Path)` | - | **Unix-only.** Holds an `Arc<PathBuf>`; `connect().await?` opens a fresh `IpcStream` on each call. `try_connect().await?` remains available for callers that need the raw Tokio `UnixStream`. |
| `NamedPipeListen(Name)` | - | **Windows-only.** Holds a local named pipe listener wrapper. `accept().await?` yields an `IpcStream`; an internal manager replenishes the next pending instance and retries replacement create failures. |
| `NamedPipeConnect(Name)` | - | **Windows-only.** Holds an `Arc<String>` pipe name. Each `connect().await?` opens a fresh `IpcStream` and retries short `ERROR_PIPE_BUSY` windows internally. |
| `LocalIpcListen(Name)` / `LocalIpcConnect(Name)` | - | **Cross-platform local IPC.** Accepts a logical name and maps it to a Unix domain socket on Unix or a Windows named pipe on Windows. Use when business code only needs an `AsyncRead + AsyncWrite` stream. |

`UnixListen(Path)`, `UnixConnect(Path)`, `NamedPipeListen(Name)`,
`NamedPipeConnect(Name)`, `LocalIpcListen(Name)`, and `LocalIpcConnect(Name)`
accept either a string literal or a path to a `const`/`static &'static str`.
The shared `env` attribute accepts the same two forms. Dynamic string
expressions such as `format!(...)` or function calls are rejected by the macro.

### The `Listen` Template

For a TCP server, start with a port number:

```rust
#[provider(Listen(8080), env = "ADAPTER_API_BIND", eager = true)]
pub struct ApiListener;
```

`Listen(8080)` and `Listen("8080")` both bind to `0.0.0.0:8080` (all IPv4
interfaces). Set `ADAPTER_API_BIND=9090` to change the port. For local-only
access, use `Listen("127.0.0.1:8080")` or set the environment variable to
`127.0.0.1:9090`. Full addresses, including IPv6 such as `[::]:8080` and
hostnames such as `localhost:8080`, remain supported.

Ports range from `0` to `65535`; `0` asks the OS to allocate a free port.
String addresses and environment values are trimmed before binding. A nonempty
ASCII-digit string is interpreted as a port; invalid values fail initialization
rather than silently using the default. An empty environment value also fails.

The `Listen` provider gives you a `std::net::TcpListener` wrapped so that multiple services can share the same port across reloads. Two relevant properties:
1. **OS-level sharing**: `get()` clones the underlying file descriptor via the kernel's `dup` syscall, so multiple services or reload generations can hold a `tokio::net::TcpListener` for the same physical port without conflicts.
2. **Environment fallback**: `#[provider(Listen(8080), env = "PORT")]` uses `PORT` when readable, falling back to the declared port when absent or not valid Unicode. `env` may also be a path to a `const`/`static &'static str`.

Like every provider, `Listen` is **lazy by default** -- the bind happens the first time a service requests it. To bind the port during the system startup wave (the case you actually want for health probes and supervisor-style liveness checks), declare it with `eager = true` (see below).

Use loopback addresses for local-only services. A port-only declaration exposes
the listener on external IPv4 interfaces; configure appropriate firewall,
authentication, and TLS or reverse-proxy controls for production deployments.

### The `UnixListen` and `UnixConnect` Templates (Unix Domain Sockets)

These two templates form the UDS counterpart of `Listen`, designed to be used as a pair: one service runs the server-side accept loop, another service (or external process) initiates connections.

```rust
const API_SOCK: &str = "/run/myapp/sock";
const API_SOCK_ENV: &str = "MYAPP_SOCK";

// Server side
#[derive(Clone)]
#[provider(UnixListen(API_SOCK), env = API_SOCK_ENV)]
pub struct ApiSocket;

#[service]
pub async fn api_server(listener: Arc<ApiSocket>) -> anyhow::Result<()> {
    loop {
        let sock = listener.accept().await?;
        // handle sock...
    }
}

// Client side, in the same or a different daemon process
#[derive(Clone)]
#[provider(UnixConnect("/run/peer/sock"), env = "PEER_SOCK", eager = true)]
pub struct PeerClient;

#[service]
pub async fn peer_caller(client: Arc<PeerClient>) -> anyhow::Result<()> {
    let mut conn = client.connect().await?;
    // write/read on conn...
    Ok(())
}
```

Three behaviors that distinguish them from the TCP `Listen` template:

1. **`UnixListen` recovers from stale socket files**: an unclean shutdown leaves the socket file on disk, which on the next start would normally trigger `AddrInUse`. `UnixListen` first probes the path with `UnixStream::connect`. If a live process answers, the framework refuses fatally ("held by another live process"). If the probe fails, the path is unlinked only after the framework confirms that the path itself is a Unix socket; ordinary files and other filesystem nodes are refused and preserved. See [Resilience Guide § 2.3](resilience.md#23-unixlisten-strategy-unix-domain-socket-listener) for the full error taxonomy.

2. **`UnixConnect` is a lightweight endpoint handle**: resolving the provider stores the configured path; dialing happens when user code calls `connect().await?`. Missing peers, permission errors, and other connection failures are ordinary runtime I/O errors at that call site.

3. **Cross-platform builds**: both templates are gated by `#[cfg(unix)]`. On non-Unix targets the macro emits a `compile_error!` at the declaration site rather than silently producing a broken type. To write cross-platform code, wrap the declaration in `#[cfg(unix)] mod uds {...}` so the entire module is excluded on Windows.

> [!NOTE]
> **API form: listener handle cloning is synchronous; socket operations are `async`**. Use `accept().await?` and `connect().await?` for the common server/client paths; both return `service_daemon::IpcStream`. `get()?` and `try_connect().await?` remain available when you need the lower-level listener clone or raw Unix stream.

### The `NamedPipeListen` and `NamedPipeConnect` Templates (Windows Named Pipes)

Windows named pipes are the Windows-side local IPC templates. They are explicit
Windows templates, not aliases for `UnixListen` or `UnixConnect`:

```rust
const API_PIPE: &str = r"\\.\pipe\myapp-api";

// Server side
#[derive(Clone)]
#[provider(NamedPipeListen(API_PIPE))]
pub struct ApiPipe;

#[service]
pub async fn pipe_server(listener: Arc<ApiPipe>) -> anyhow::Result<()> {
    loop {
        let pipe = listener.accept().await?;
        // read/write on pipe...
    }
}

// Client side
#[derive(Clone)]
#[provider(NamedPipeConnect(r"\\.\pipe\peer-api"), eager = true)]
pub struct PeerPipe;

#[service]
pub async fn peer_caller(client: Arc<PeerPipe>) -> anyhow::Result<()> {
    let mut conn = client.connect().await?;
    // write/read on conn...
    Ok(())
}
```

Use these templates when the target deployment is Windows and the dependency is
a specific named pipe endpoint. Use the Unix templates for specific Unix domain
socket paths, use `LocalIpc*` for cross-platform logical local IPC names, and
use `Listen` for TCP sockets.

`NamedPipeListen` validates local-only pipe names, creates the first instance
with `reject_remote_clients(true)` and `first_pipe_instance(true)`, then lazily
starts a listener manager on the first `accept().await?`. Successful accepts
return already connected `NamedPipeServer`s. The manager owns pending instances,
replenishes the next one after each connection, and retries replacement-create
failures internally instead of pushing those transient failures onto business
handlers. ACL and security-descriptor customization is not part of the template
API yet.

`NamedPipeConnect` validates the same local-only pipe name form. Initialization
stores the configured local pipe name; each `connect().await?` opens a fresh
independent `IpcStream` and retries short `ERROR_PIPE_BUSY` windows internally.

Both named pipe templates are gated by `#[cfg(windows)]`. On non-Windows
targets, the macro emits a declaration-site `compile_error!`. To keep a
cross-platform crate compiling, place the declaration in a `#[cfg(windows)]`
module and provide a Unix or TCP alternative in a separate cfg branch.

### The `LocalIpcListen` and `LocalIpcConnect` Templates (Cross-platform Local IPC)

`LocalIpcListen(Name)` and `LocalIpcConnect(Name)` are for local daemon/sidecar
links whose code only needs a byte stream. The template argument is a logical
name, not a filesystem path or pipe path:

```rust
const API_IPC: &str = "myapp-api";
const API_IPC_ENV: &str = "MYAPP_IPC";

#[provider(LocalIpcListen(API_IPC))]
pub struct ApiIpc;

#[provider(LocalIpcConnect(API_IPC), env = API_IPC_ENV, eager = true)]
pub struct ApiClient;
```

Logical names must be non-empty ASCII and may contain only letters, digits, `.`,
`_`, and `-`. Literal names are checked by the macro. Const/static path names
and environment-provided names are validated at provider initialization. If
`env = "VAR"` or `env = CONST_ENV` is set, the environment value replaces the
logical name; it does not provide a raw Unix socket path or named pipe path.

On Unix, the logical name maps to
`$XDG_RUNTIME_DIR/service-daemon-rs/<name>.sock`. If `XDG_RUNTIME_DIR` is
unset or empty, it maps to `std::env::temp_dir()/sd-rs-<effective-uid>/<name>.sock`.
The runtime directory must be absolute. The provider verifies the directory
chain, and the socket directory must be a real directory owned by the service
user with mode `0700`. A configured `XDG_RUNTIME_DIR` must also meet that
ownership and mode requirement. An unsafe directory fails initialization.
Listeners create sockets with mode `0600` and keep the stale-socket cleanup
and live-process refusal behavior. Connectors dial on `connect().await?`.

When upgrading deployments that use the old temporary socket path, upgrade
listeners and connectors together or configure the same private
`XDG_RUNTIME_DIR` for both. If the configured runtime directory already
contains a trusted `service-daemon-rs` directory with a broader mode, stop
both processes and restrict that directory to `0700` before restarting.

On Windows, the logical name maps to
`\\.\pipe\service-daemon-rs-<name>` and reuses the named-pipe local-only,
first-instance ownership and listener manager semantics for listeners.
Connectors resolve the mapped pipe name and dial only when `connect().await?` is
called.

The public generated surface is intentionally small: listeners expose
`name()` and `accept().await?`; connectors expose `name()` and
`connect().await?`. Use `UnixListen` / `UnixConnect` / `NamedPipeListen` /
`NamedPipeConnect` when code needs exact platform endpoint control.

**Avoid creating new built-in templates unless:**
* You are implementing a **generic synchronization primitive** used across many different projects.
* The provider requires **special code generation** (like automatically creating `push()`, `subscribe()`, or `get()` instance methods via macro).

> [!IMPORTANT]
> Business-specific components (MQTT, Database, API Clients) should be implemented as regular `async fn` providers.

---

## 6. Initialization Control: The `eager` Flag

By default, providers are **lazy**; they are only initialized when a service first requests them. If you need a provider to start immediately during the daemon's startup phase, use `eager = true`:

> [!NOTE]
> **Reachable Eager**: A provider marked as `eager` is only initialized if it is **reachable** from your registered services. If no service depends on it (directly or indirectly), it will stay uninitialized to save resources.

```rust
#[provider(Listen("127.0.0.1:8080"), eager = true)]
pub struct WebListener;
```

---

## 7. Choosing `ProviderError::Fatal`, `Retryable`, or `Unavailable`

Use `ProviderError` only from provider functions that intentionally opt into framework-owned initialization semantics by returning `Result<T, ProviderError>`.

Return `ProviderError::Fatal` when retrying cannot make progress without an operator or configuration change:

- required credentials or configuration are malformed;
- a local filesystem or permission problem is deterministic;
- a peer contract is incompatible with the current binary.

Return `ProviderError::Retryable` when the same initialization may succeed soon without changing code or configuration:

- a dependent process is still starting;
- a socket or port is temporarily unavailable during rolling restart;
- a short network or service discovery outage is expected to clear.

Retryable provider errors are bounded by `RestartPolicy::provider_init_timeout`. Once that timeout expires, the framework reports a `ProviderInitError::Timeout`; it does not convert cancellation or timeout into a generic fatal error. Normal service code should still receive providers through DI rather than catching these initialization errors itself.

Return `ProviderError::Unavailable` only from `#[provider_impl]` candidates when
the candidate is not applicable and the framework should try the next
implementation. In an ordinary `#[provider]`, `Unavailable` has no fallback path
and is treated as fatal.

---

## 8. Helper APIs Are Usually Not the Main Path

Most applications should not call provider helper methods directly. Declare providers, inject `Arc<T>` / `Arc<RwLock<T>>` / `Arc<Mutex<T>>` into services or triggers, and let the daemon own initialization, retry, cancellation, and reload behavior.

Helper methods require a service, trigger, watcher, or daemon startup context and use that daemon's provider scope. Without context, fallible helpers return an error; direct `Arc` helpers and watch builders panic with diagnostics before initialization. Tests should resolve inside a driver service or use simulation overrides.

If you are writing tests, diagnostics, or macro-level integrations and need the exact helper return shapes, see [Macro Expansion](../architecture/macro-expansion.md#provider-helper-return-shapes).

---

## 9. Common Misconceptions

* **"I need a built-in template for my DB"**: No. Use an `async fn` provider that returns your connection pool.
* **"Built-in templates are faster"**: No. They use the same `StateManager` and capability traits (`Provided` / `ManagedProvided` / `WatchableProvided`) under the hood. They are shorthand for common primitives.
* **"Provider overrides should be global"**: No. Test-time overrides belong to one simulation daemon and do not affect other daemon instances.
* **"Can I hand-write `Provided`?"**: No. Provider DI requires registration metadata and a generated single-node constructor. Use `#[provider]`; hand-written capability trait impls are not supported as injection entry points.
* **"A shared type can be provided from another crate with ordinary `#[provider]`"**: No. Ordinary providers implement DI traits on the output type. Use `#[provider_contract]` on the shared type and `#[provider_impl]` in the app crate.

---

## 10. Summary Table

| Goal | Best Approach |
| :--- | :--- |
| Inject a constant | `#[provider(80)] struct Port(i32);` |
| Inject a DB Connection | `#[provider] async fn db() -> Pool { ... }` |
| Signal between services | `#[provider(Notify)] struct Signal;` |
| Fan-out events | `#[provider(Queue(String))] struct Bus;` |
| TCP Port Binding (lazy, on first inject) | `#[provider(Listen("127.0.0.1:8080"))] struct HttpListener;` |
| TCP Port Binding (early-bound for probes) | `#[provider(Listen("127.0.0.1:8080"), eager = true)] struct HealthListener;` |
| Unix Socket Listening (lazy) | `#[provider(UnixListen("/run/myapp/sock"))] struct ApiSocket;` |
| Unix Socket Listening (early-bound) | `#[provider(UnixListen("/run/myapp/sock"), eager = true)] struct ApiSocket;` |
| Unix Socket Connecting (lazy) | `#[provider(UnixConnect("/run/peer/sock"))] struct PeerClient;` |
| Unix Socket Connecting (block startup until peer ready) | `#[provider(UnixConnect("/run/peer/sock"), eager = true)] struct PeerClient;` |
| Windows Named Pipe Listening (lazy) | `#[provider(NamedPipeListen(r"\\.\pipe\myapp-api"))] struct ApiPipe;` |
| Windows Named Pipe Connecting (block startup until peer ready) | `#[provider(NamedPipeConnect(r"\\.\pipe\peer-api"), eager = true)] struct PeerPipe;` |
| Early Background Task | `#[provider(eager = true)] async fn setup() -> () { ... }` |
| Shared contract implemented by final app | `#[provider_contract] struct SharedSettings;` plus app-local `#[provider_impl(priority = 80)] async fn settings() -> SharedSettings` |

## Provider ownership and direct helper calls

Provider instances belong to a daemon, not the process. Services and triggers in
one daemon share instances across ordinary generation restarts; separate daemons
initialize independently. `eager = true` only changes initialization timing.

Direct `resolve()`/lock helper return types are unchanged. Without a daemon
context, fallible helpers return a fatal error; helpers returning `Arc` and
`watch_dependency()` panic with a missing-context diagnostic before initialization.
Do not initialize providers in `main()` or test setup expecting subsequent daemons
to inherit them. Use injected dependencies inside a service or simulation overrides.
An ingress service may obtain `service_handle!(worker)` and pass that bound handle
to its router state; consumers need neither a daemon handle nor a global DI lookup.
