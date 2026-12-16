//! Service Daemon Macro Crate
//!
//! This crate provides procedural macros for the `service-daemon` library:
//! - `#[service]` - Mark functions as managed services
//! - `#[trigger]` - Event-driven trigger functions
//! - `#[provider]` - Dependency injection providers
//! - `#[allow(sync_handler)]` - Suppress warnings for intentionally synchronous functions
#![forbid(unsafe_code)]

use proc_macro::TokenStream;
use quote::{format_ident, quote};

mod common;
mod diagnostics;
mod provider;
mod service;
mod trigger;

// Internal Module Structure:
// - trigger/: Macro logic for #[trigger]. Split into mod.rs (main), parser.rs (attributes), and codegen.rs (logic).
// - service/: Macro logic for #[service]. Split into mod.rs (main) and codegen.rs (helpers).
// - provider/: Macro logic for #[provider]. Split into mod.rs, parser.rs, impls.rs,
//   templates/ (special types), and struct_gen.rs (struct orchestration).

/// Marks a function as a service managed by ServiceDaemon.
///
/// The macro automatically registers the service in the global registry
/// using `linkme` - no build.rs or manual registration needed!
///
/// The macro generates:
/// 1. A wrapper function that resolves dependencies from the global container
/// 2. A static registry entry that is automatically collected at link time
///
/// > [!IMPORTANT]
/// > **Async Preferred**: Always prefer `async fn` for services. Synchronous
/// > functions will trigger a runtime warning unless annotated with
/// > `#[allow(sync_handler)]`.
///
/// # Example
/// ```rust,ignore
/// use service_daemon::service;
/// use std::sync::Arc;
///
/// #[service]
/// pub async fn my_service(port: Arc<i32>, db: Arc<String>) -> anyhow::Result<()> {
///     // service implementation
/// }
///
/// // Intentionally synchronous (fast, no I/O):
/// #[service]
/// #[allow(sync_handler)]
/// pub fn my_sync_service() -> anyhow::Result<()> {
///     Ok(())
/// }
/// ```
///
/// Then in main.rs:
/// ```rust,ignore
/// let daemon = ServiceDaemon::builder().build();
/// daemon.run().await;
/// daemon.wait().await?;
/// ```
#[proc_macro_attribute]
pub fn service(attr: TokenStream, item: TokenStream) -> TokenStream {
    service::service_impl(attr, item)
}

/// Marks a struct or function as a type-based dependency provider.
///
/// The macro automatically implements `Provided` for the struct, enabling
/// compile-time verified dependency injection.
///
/// # Example with default value
/// ```rust,ignore
/// use service_daemon::provider;
///
/// #[provider(8080)]
/// pub struct Port(pub i32);
///
/// #[provider("mysql://localhost")]  // Auto-expands to .to_owned()
/// pub struct DbUrl(pub String);
/// ```
///
/// # Example with environment variable
/// ```rust,ignore
/// use service_daemon::provider;
///
/// // String field: env var used directly
/// #[provider("localhost:5432", env = "DATABASE_HOST")]
/// pub struct DatabaseHost(pub String);
///
/// // Non-String field: env var auto-parsed via `.parse()`
/// #[provider(8080, env = "PORT")]
/// pub struct Port(pub i32);
///
/// // Env-only (initialization fails if the env var is missing)
/// #[provider(env = "API_KEY")]
/// pub struct ApiKey(pub String);
/// ```
///
/// # Example with a secret file
/// ```rust,ignore
/// use service_daemon::provider;
///
/// // On Unix, read /run/secrets/db_password before trying DATABASE_PASSWORD.
/// // On Windows, read DATABASE_PASSWORD directly.
/// #[provider(Secret("db_password"), env = "DATABASE_PASSWORD")]
/// pub struct DatabasePassword(String);
/// ```
///
/// `Secret` accepts a file name as a string literal or a path to a
/// `const` or `static` string. On Unix the file is read as UTF-8 during
/// initialization, with `env` as an optional fallback if it is missing. On
/// Windows a configured `env` source is required.
/// The resulting provider redacts formatting for either source. Use
/// `expose_secret()` to borrow the value explicitly. For endpoints, pass
/// `Secret("name")` inside the template, as in `Listen(Secret("bind_addr"))`.
///
/// # Example with template
/// ```rust,ignore
/// use service_daemon::provider;
///
/// #[provider(Queue(String))]
/// pub struct TaskQueue;
///
/// #[provider(Notify)]
/// pub struct MySignal;
/// ```
///
/// # Example with dependencies
/// ```rust,ignore
/// use service_daemon::provider;
/// use std::sync::Arc;
///
/// // Non-Arc fields must implement `Default`.
/// #[provider]
/// pub struct AppConfig {
///     pub port: Arc<Port>,
///     pub db_url: Arc<DbUrl>,
/// }
/// ```
///
/// # Example with async function (dependency injection)
/// ```rust,ignore
/// use service_daemon::{provider, ProviderError};
/// use std::sync::Arc;
///
/// #[provider]
/// pub async fn db_pool(url: Arc<DbUrl>) -> Result<DatabasePool, ProviderError> {
///     DatabasePool::connect(&url)
///         .await
///         .map_err(|e| ProviderError::Retryable(format!("DB connection failed: {e}")))
/// }
/// ```
#[proc_macro_attribute]
pub fn provider(attr: TokenStream, item: TokenStream) -> TokenStream {
    provider::provider_impl(attr, item)
}

/// Marks a shared type as a provider contract.
///
/// A provider contract keeps dependency injection type-checked on the shared
/// output type while allowing downstream crates to register local
/// `#[provider_impl]` fallback candidates for that output.
#[proc_macro_attribute]
pub fn provider_contract(attr: TokenStream, item: TokenStream) -> TokenStream {
    provider::provider_contract_impl(attr, item)
}

/// Registers a local implementation candidate for a `#[provider_contract]`.
///
/// This macro emits a link-time registry entry. If candidates live in a library
/// crate that the final binary or integration-test target does not otherwise
/// reference, explicitly link that crate with `use implementation_crate as _;`.
#[proc_macro_attribute]
pub fn provider_impl(attr: TokenStream, item: TokenStream) -> TokenStream {
    provider::provider_candidate_impl(attr, item)
}

/// Marks a function as an event-driven trigger.
///
/// The macro automatically registers the trigger in the global registry
/// using `linkme`. The trigger will be started by `ServiceDaemon` and will
/// execute the function when the specified event occurs.
///
/// > [!NOTE]
/// > Triggers are specialized services. Like normal services, they should
/// > be asynchronous to avoid blocking the event loop host.
///
/// # Syntax
/// `#[trigger(Template(Target))]` or `#[trigger(Template(Target), priority = N)]`
///
/// where `Template` is a valid trigger template variant and `Target` is the
/// provider type that supplies the event source.
///
/// # Template Types
/// - `Cron`: Uses cron expressions. Target should be a provider for `String` (the cron expression).
/// - `Queue`/`BQueue`: Broadcast queue (fanout). Target should be a `#[provider(Queue(T))]`.
/// - `Event`/`Notify`/`Custom`: Signal trigger. Target should be a `#[provider(Notify)]`.
/// - `Watch`/`State`: State change trigger. Fires when the target provider is modified.
///
/// # Example
/// ```rust,ignore
/// use service_daemon::trigger;
///
/// #[trigger(Event(MyNotifier))]
/// async fn on_event() -> anyhow::Result<()> {
///     println!("Event triggered!");
///     Ok(())
/// }
///
/// #[trigger(Queue(TaskQueue))]
/// async fn on_queue_item(item: String) -> anyhow::Result<()> {
///     println!("Received queue item: {}", item);
///     Ok(())
/// }
///
/// #[trigger(Cron(CleanupSchedule))]
/// async fn on_cron_tick() -> anyhow::Result<()> {
///     println!("Cron triggered!");
///     Ok(())
/// }
///
/// #[trigger(Watch(MetricsData), priority = 80)]
/// async fn on_metrics_changed(snapshot: Arc<MetricsData>) -> anyhow::Result<()> {
///     println!("Metrics changed!");
///     Ok(())
/// }
/// ```
#[proc_macro_attribute]
pub fn trigger(attr: TokenStream, item: TokenStream) -> TokenStream {
    trigger::trigger_impl(attr, item)
}

/// Resolves a daemon-local handle for a registered service.
///
/// The macro accepts a service function path and rewrites it to the wrapper
/// symbol generated by `#[service]`.
///
/// # Example
/// ```rust,ignore
/// #[provider]
/// pub fn worker_handle() -> Result<ServiceHandle, ProviderError> {
///     service_daemon::service_handle!(worker_service)
/// }
/// ```
#[proc_macro]
pub fn service_handle(input: TokenStream) -> TokenStream {
    let mut path = syn::parse_macro_input!(input as syn::Path);

    let Some(last_segment) = path.segments.last_mut() else {
        return TokenStream::from(
            syn::Error::new(
                proc_macro2::Span::call_site(),
                "expected a service function path",
            )
            .to_compile_error(),
        );
    };

    if !matches!(last_segment.arguments, syn::PathArguments::None) {
        return TokenStream::from(
            syn::Error::new_spanned(
                &last_segment.arguments,
                "service_handle! expects a plain service function path",
            )
            .to_compile_error(),
        );
    }

    let wrapper_ident = format_ident!("{}_wrapper", last_segment.ident);
    last_segment.ident = wrapper_ident;

    TokenStream::from(quote! {
        service_daemon::__private::__resolve_service_handle(#path)
    })
}
