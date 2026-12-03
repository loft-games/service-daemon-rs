# Security and Deployment Contract

This maintainer note records deployment boundaries that the framework does not
enforce automatically. It is documentation-first: changing these rules should be
handled separately from runtime behavior changes.

## Scope

The framework provides service orchestration, dependency providers, triggers,
status reporting, and optional file logging. It does not provide application
authentication, TLS termination, request authorization, secret redaction,
network perimeter controls, host hardening, or operating-system service
installation.

Treat examples as framework-topology references. They show how to wire services,
providers, triggers, and shutdown behavior; they are not production deployment
templates.

## Logging Safety

Framework logging does not redact sensitive data automatically. Structured
fields, messages, targets, source locations, and captured error chains are
rendered as supplied by the application and dependencies. Application code is
responsible for keeping passwords, tokens, API keys, authorization headers,
connection strings, session identifiers, and personal data out of log events.

Prefer logging stable non-secret identifiers, coarse status fields, counts, and
error categories. If an external error can contain a secret-bearing URL, header,
or request body, sanitize it before attaching it to `tracing` fields or returning
it through an error path that may be recorded.

### File Logging

The `file-logging` feature is best-effort persistence for operational logs, not
a strong audit trail:

- if the file writer cannot initialize, the framework logs a warning
  and continues with console logging only;
- if a file-log consumer lags behind the broadcast queue, some events may not be
  persisted to file;
- if the background file queue drops lines or the appender reports write errors,
  the sink reports cumulative health counters on stderr;
- rotation archives are compressed in a bounded background queue; if an archive
  attempt fails, the source rotation remains available for retry;
- file ownership, directory permissions, disk retention, backup, shipping, and
  tamper resistance are deployment responsibilities. The framework does not
  delete old archives by count or age.

Each active file must have one program owner. Give processes with different
permissions separate log directories. Use distinct prefixes when trusted
processes share a directory. External rotation and truncation are unsupported.

For compression, use a log directory and parents that untrusted users cannot
replace. On Unix, use a path without symbolic links and a log directory owned by
the daemon user with group and other writes disabled. On Windows, set directory
ACLs to restrict modification to the daemon and trusted operators, and use a
path without reparse points. If directory validation fails at startup, the
worker reports the failure and leaves rotated files uncompressed. Log writing
and rotation continue.

Back up the whole directory, including the active sidecar and
`.service-daemon-archive-v2/`. These files hold deadlines and recovery state.
Before upgrading, test migration on a directory copy and retain the original for
rollback. Keep legacy shipping globs alongside the new `segment`, `daily` and
`monthly` patterns; custom prefixes preserve their extensions.

`FileLogCompression::None` leaves rotated files uncompressed.
`RotationPolicy::Never` disables rotation and archive maintenance. Sources are
removed after their archive outputs are published. Archives are not deleted by
age or count. See [file logging](../guide/diagnostics.md#file-logging) for defaults,
configuration, filenames and error handling.

For audit-grade logging, deploy an external log pipeline with explicit
durability, access control, retention, and monitoring guarantees.

## Unix Socket Deployment

`UnixListen` and `UnixConnect` are Unix-only local IPC templates. A Unix socket
path is part of the deployment security boundary because the parent directory
controls who can create, replace, or connect to the socket.

For production deployments:

- place sockets under a private runtime directory such as `/run/<app>/`;
- make the directory owned by the service user or service group;
- use restrictive directory permissions, typically `0700` for one service user
  or `0750` when a service group needs access;
- avoid shared world-writable directories such as `/tmp` for production socket
  paths;
- prefer an environment override for deployment-specific paths instead of
  baking host paths into source code.

The framework's stale-socket cleanup is intentionally conservative: it should
not turn a shared directory into a safe production boundary. In a shared
directory, another local user can create race conditions, confusing leftover
paths, or denial-of-service conditions around the socket name.

## TCP Listener Exposure

`Listen` binds the configured address early during provider initialization. The
bind address is a deployment decision:

- use loopback addresses such as `127.0.0.1:<port>` for local-only services;
- bind externally only when firewall policy, authentication, authorization,
  rate limiting, TLS or reverse-proxy controls, request-size limits, and
  observability are already designed;
- review every environment variable that can override a bind address before
  exposing it in production.

Examples may use `Listen` to demonstrate framework wiring. They do not imply
that the framework supplies HTTP security controls for production APIs.

## Example Boundaries

`examples/web-api` is an adoption reference for Axum integration, request
envelopes, CORS wiring, OpenAPI documentation, maintenance triggers, and graceful
shutdown. It is not a production-ready API server template. In particular,
production users must provide their own authentication, authorization, input
policy, CORS policy, TLS, request limits, abuse protection, and deployment
hardening.

`examples/unix-domain-socket` uses a `/tmp` socket path so it is easy to run
locally. That path is not production-safe; production deployments should use a
private runtime directory as described above.

Other examples should be read according to the example-layer table in
`docs/development/release-validation.md`.
