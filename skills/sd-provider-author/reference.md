# `#[provider]` reference

Complete surface of the `#[provider]` macro and its runtime semantics. All forms
and attributes below are the public macro syntax.

## 1. Provider forms

### Value (default constant)

```rust
use service_daemon::provider;

#[provider(8080)]
pub struct Port(pub i32);

#[provider("mysql://localhost")] // string literal auto-expands to .to_owned()
pub struct DbUrl(pub String);
```

The macro generates a `Default` impl from the value. Inject as `Arc<Port>`.

### Values from environment variables and secret files

```rust
// String field: env var used directly.
#[provider("localhost:5432", env = "DATABASE_HOST")]
pub struct DatabaseHost(pub String);

// Non-String field: trim before conversion (bool rules are described below).
#[provider(8080, env = "PORT")]
pub struct Port(pub i32);

// Env-only, no default: initialization FAILS if the env var is missing or empty.
#[provider(env = "API_KEY")]
pub struct ApiKey(pub String);
```

For sensitive values, declare a tuple struct with the `Secret` template.

```rust
use service_daemon::provider;

#[provider(Secret("app_port"), env = "PORT")]
pub struct SecretPort(u16);
```

On Unix the provider reads `/run/secrets/app_port` as UTF-8 and checks the
optional `PORT` fallback only when that file is missing. On Windows it reads
`PORT` directly and requires a configured `env` source. Initialization requires
valid configuration. The provider redacts formatting for either source. Use
`expose_secret()` to borrow the value.

### Template providers

Template names recognized by the macro: `Secret`, `Notify`, `Event`, `Queue`, `BQueue`,
`BroadcastQueue`, `Listen`, `UnixListen`, `UnixConnect`, `NamedPipeListen`,
`NamedPipeConnect`, `LocalIpcListen`, `LocalIpcConnect`. The macro replaces the
struct body with generated code.

```rust
#[provider(Notify)]            // signal source (no payload)
pub struct MySignal;

#[provider(Event)]             // alias family for signal sources
pub struct MyEvent;

#[provider(Queue(String))]     // broadcast queue carrying String payloads
pub struct TaskQueue;

#[provider(Queue(ComplexJob), capacity = 500)] // bounded capacity (must be > 0)
pub struct JobQueue;

#[provider(BQueue(i32))]       // BQueue / BroadcastQueue aliases
pub struct Numbers;

#[provider(Listen(8080))]                         // TCP listener, all IPv4 interfaces
pub struct ApiListener;

#[provider(Listen(8080), env = "LISTEN_ADDR")]     // env accepts a port or full address
pub struct ConfigurableListener;

#[provider(UnixListen("/run/myapp/sock"))]
pub struct ControlSocket;

const PEER_SOCK_PATH: &str = "/run/peer/sock";

#[provider(UnixConnect(PEER_SOCK_PATH), env = "PEER_SOCK", eager = true)]
pub struct PeerSocket;

#[provider(NamedPipeListen(r"\\.\pipe\myapp-api"))]
pub struct WindowsControlPipe;

#[provider(NamedPipeConnect(r"\\.\pipe\peer-api"), env = "PEER_PIPE", eager = true)]
pub struct WindowsPeerPipe;

#[provider(LocalIpcListen("myapp-api"))]
pub struct LocalControlIpc;

#[provider(LocalIpcConnect("peer-api"), env = "PEER_IPC", eager = true)]
pub struct LocalPeerIpc;
```

Template syntax and initialization rules:

- `capacity = N` is only valid on `Queue`/`BQueue` templates and must be `> 0`.
- Prefer `Listen(8080)` for TCP examples; `Listen("8080")` is equivalent. Both
  bind all IPv4 interfaces. Use `Listen("127.0.0.1:8080")` for local-only access
  or a full IPv6/hostname address when needed. `Listen` accepts integer or string
  literals, not const paths. Ports are `0..=65535` (`0` allocates a free port).
  Trimmed overrides accept the same port and address forms. Invalid or empty
  overrides fail initialization.
- `UnixListen`/`UnixConnect`/`NamedPipeListen`/`NamedPipeConnect` take
  a string literal or a path to a `const/static &'static str` address/path.
  `LocalIpcListen`/`LocalIpcConnect` take a string literal or `const/static
  &'static str` logical name containing only ASCII letters, digits, `.`, `_`, and
  `-`; `Queue`/`BQueue` take a **type**.
- Pass `Secret("name")` as an endpoint argument, as in
  `#[provider(Listen(Secret("bind_addr")), env = "BIND_ADDR")]`, to use the
  same source order and redact endpoint formatting and diagnostics.
- Dynamic string expressions such as `format!(...)` or function calls are outside
  the public contract for template paths, env names, and secret names.
- Named attributes (`env`, `capacity`, `eager`) go **outside** the template
  parentheses: `#[provider(Listen("addr"), env = "VAR")]`, never
  `#[provider(Listen("addr", env = "VAR"))]` (that is a compile error).

### Struct provider (composed from other providers)

```rust
use std::sync::Arc;

// Arc<_> fields are resolved as dependencies; non-Arc fields must impl `Default`.
#[provider]
pub struct AppConfig {
    pub port: Arc<Port>,
    pub db_url: Arc<DbUrl>,
}
```

### Async function provider (fallible construction)

```rust
use service_daemon::{provider, ProviderError};
use std::sync::Arc;

#[provider]
pub async fn db_pool(url: Arc<DbUrl>) -> Result<DatabasePool, ProviderError> {
    DatabasePool::connect(&url)
        .await
        .map_err(|e| ProviderError::Retryable(format!("DB connection failed: {e}")))
}
```

### Cross-crate provider contract

Use this when a shared crate owns the injectable type and the final binary owns
the concrete implementation:

```rust
use service_daemon::{ProviderError, provider_contract, provider_impl};

#[derive(Clone)]
#[provider_contract(eager = true)]
pub struct SharedSettings {
    source: &'static str,
}

#[provider_impl(priority = 80)]
pub async fn primary_settings() -> Result<SharedSettings, ProviderError> {
    Err(ProviderError::Unavailable("not configured".to_owned()))
}

#[provider_impl(priority = 10)]
pub async fn fallback_settings() -> SharedSettings {
    SharedSettings { source: "fallback" }
}
```

`#[provider_contract]` generates `Provided`, `ManagedProvided`,
`WatchableProvided`, helper methods, and `ProviderContract` for the shared output
type. `#[provider_impl]` registers a local candidate; it does not implement DI
traits on the returned type. Candidates are tried by descending priority, with a
default priority of `50` and stable equal-priority ordering by module path and
function name. Only the attempted candidate's dependencies are initialized;
every candidate edge still participates in structural cycle detection. A
contract is always daemon-local, including when candidates obtain service handles
through helper functions. Eager initialization changes timing, not ownership.

If the candidate functions live in a library crate and the final binary or test
does not otherwise reference that crate, explicitly link it for registration:

```rust
use implementation_crate as _;
```

A `Cargo.toml` dependency alone does not make an otherwise unused library part of
the final target. The underscore import is the explicit linkage declaration.

## 2. Attributes

| Attribute | Applies to | Meaning |
| :--- | :--- | :--- |
| `env = "VAR"` | value forms | Override/source the value using the conversion rules below. |
| `capacity = N` | `Queue`/`BQueue` | Bounded queue capacity, `N > 0`. |
| `eager = true` | provider forms and `#[provider_contract]` | Initialize at startup instead of lazily (see §4). |

Value/env conversion preserves `String` whitespace and trims all other types
before conversion (including type aliases). Empty input then uses the declared
default; without a default it is a fatal missing-configuration error. Bool
accepts every nonempty value: `false`/`off`/`no` (ASCII case-insensitive) and
exactly `0` are false; all others are true.
Other types use `FromStr`; parse errors fall back to the default or fail fatally
when required. Absent/unreadable variables retain that same fallback/failure
behavior. These rules do not change socket/address template providers.

## 3. `ProviderError` model

Fallible providers return `Result<T, ProviderError>`. Return the plain `T`; the
framework wraps it in `Arc<T>`. `ProviderError` is `#[non_exhaustive]` with:

- `ProviderError::Fatal(String)` — unrecoverable. The framework maps it to an
  internal `Fatal` provider-init error and requests **daemon shutdown** at the
  provider-init boundary. No retry.
- `ProviderError::Retryable(String)` — transient. The framework retries with
  backoff until the provider-init timeout, then maps the terminal result to a
  `Timeout` provider-init error.
- `ProviderError::Unavailable(String)` — candidate non-applicability. Only
  `#[provider_impl]` uses this to advance to the next candidate. Ordinary
  `#[provider]` declarations have no fallback and treat it as fatal.

Classify by whether a retry can plausibly succeed. `Retryable` on permanently
broken config only delays the inevitable timeout; `Fatal` on a not-yet-ready
upstream prevents a recovery that would have worked.

## 4. Lazy vs eager initialization

- **Lazy is the default** for every provider (including `Listen`): it initializes
  the first time a service, trigger, dependency, or helper resolves it.
- `#[provider(..., eager = true)]` initializes during daemon startup. Eager applies
  only to providers **reachable** from the selected services and their dependency
  graph (unreferenced providers are not eagerly built).
- `#[provider_contract(eager = true)]` has the same reachability rule. Candidate
  dependencies remain lazy until that candidate is attempted.
- An eager provider that panics during init is converted into a fatal provider-init
  error (it does not unwind the process).

## 5. Retry/timeout engine (what the framework does)

For `Retryable` failures the framework loops: attempt → on `Retryable`, wait
`min(backoff_delay, remaining_time)`, increase backoff, retry — until
`RestartPolicy::provider_init_timeout` elapses. `provider_init_timeout` **defaults
to `wave_spawn_timeout`**; raise it on the daemon's `RestartPolicy` if `Retryable`
providers need a longer window. Cancellation during init or backoff yields a
distinct cancelled outcome (not fatal).

For provider contracts, each candidate gets its own full provider-init timeout.
`Retryable` timeout advances to the next candidate; `Fatal` and cancellation
stop the contract. Candidate retry diagnostics are recorded before advancing.
Zero candidates and total exhaustion finish through the normal user-provider
fatal boundary and emit an error-level log.

## 6. DI traits (auto-generated — do not hand-implement)

The macro generates three capabilities together:

- `Provided` — resolve a read-only `Arc<T>` snapshot.
- `ManagedProvided` — resolve `Arc<RwLock<T>>` / `Arc<Mutex<T>>` for mutable
  managed state.
- `WatchableProvided` — enables `Watch(T)` triggers (change notification).

Injection sites just declare the type they want (`Arc<T>`, `Arc<RwLock<T>>`,
etc.); the matching trait must exist, which it does for any `#[provider]` type.
For cross-crate contracts, the matching trait exists because the shared crate
marked the output type with `#[provider_contract]`; the final app supplies
`#[provider_impl]` candidates.
Hand-writing these for the same type causes duplicate-impl compile errors.
