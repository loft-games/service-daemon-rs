//! TCP listener provider template.

use proc_macro::TokenStream;
use quote::quote;

use super::super::impls::{HelperStyle, ProvidedImplConfig, generate_provided_impl};
use super::super::parser::{EndpointArg, ListenArg, ProviderNamedAttrs};
use super::context::has_clone_derive;
use super::{EndpointStorage, endpoint_display, endpoint_expr, endpoint_io_display};

/// Generates a Listen (TCP Listener) provider with kernel-level FD cloning.
///
/// The generated struct wraps `Arc<std::net::TcpListener>` to satisfy the
/// `Clone` requirement of `Provided`. The `try_new()` constructor performs the
/// fallible bind and classifies OS errors into provider errors. The `get()` method clones the
/// underlying OS socket via `try_clone()` and converts to an async
/// `tokio::net::TcpListener` for each caller, returning OS/runtime errors to
/// the calling service.
///
/// # Generated code shape
///
/// ```rust,ignore
/// pub struct MyListener(pub std::sync::Arc<std::net::TcpListener>);
///
/// impl MyListener {
///     pub fn try_new() -> Result<Self, service_daemon::ProviderError> { /* bind + classify */ }
///     pub fn get(&self) -> std::io::Result<tokio::net::TcpListener> { /* try_clone + from_std */ }
/// }
/// ```
pub(in crate::provider) fn generate_listen_template(
    struct_name: &syn::Ident,
    vis: &syn::Visibility,
    attrs: &[syn::Attribute],
    addr: &EndpointArg<ListenArg>,
    named: &ProviderNamedAttrs,
) -> TokenStream {
    let struct_name_str = struct_name.to_string();

    // Listen uses a custom fallible initializer (bind may fail).
    // We bypass TemplateContext here to control constructor/init generation.
    let clone_derive = if has_clone_derive(attrs) {
        quote! {}
    } else {
        quote! { #[derive(Clone)] }
    };

    let addr_expr = endpoint_expr(addr, named, |addr| {
        let addr = &addr.0;
        quote! { #addr.to_owned() }
    });
    let storage = EndpointStorage::new(addr);
    let listener_type = storage.ty(quote! { std::sync::Arc<std::net::TcpListener> });
    let listener_value = storage.wrap(quote! { std::sync::Arc::new(listener) });
    let listener = storage.borrow(quote! { self.0 });
    let format_listener = storage.format(
        quote! { self.0 },
        quote! {
            match self.0.local_addr() {
                Ok(addr) => write!(f, "{}", addr),
                Err(_) => write!(f, "<unresolved>"),
            }
        },
    );

    let display_addr = endpoint_display(quote! { addr });
    let display_error = endpoint_io_display(quote! { e });

    let type_tokens = quote! { #struct_name };
    let framework_init_fn = quote! {
        service_daemon::__private::init_fallible_with_source(
            #struct_name_str,
            policy,
            cancel,
            service_daemon::__private::ProviderInitSourceKind::SystemIoFatal,
            service_daemon::__private::ProviderInitSourceKind::SystemIoRetryable,
            move || async move { #struct_name::try_new() },
        )
        .await
    };
    let managed_init_fn = quote! {
        #struct_name::try_new().map(std::sync::Arc::new)
    };

    let provided_impl = generate_provided_impl(ProvidedImplConfig {
        type_tokens: &type_tokens,
        item_attrs: &[],
        user_span: struct_name.span(),
        param_entries: &[],
        eager: named.eager,
        framework_init_fn: &framework_init_fn,
        managed_init_fn: &managed_init_fn,
        helper_style: HelperStyle::Fallible,
        provider_origin: format!("#[provider(Listen)] struct {struct_name}"),
    });

    let expanded = quote! {
        #(#attrs)*
        #clone_derive
        #vis struct #struct_name(pub #listener_type);

        impl #struct_name {
            pub fn try_new() -> std::result::Result<Self, service_daemon::ProviderError> {
                let (addr, sensitive) = #addr_expr;
                let addr = addr.trim();
                let addr = if !addr.is_empty() && addr.bytes().all(|byte| byte.is_ascii_digit()) {
                    let port = addr.parse::<u16>().map_err(|_| {
                        service_daemon::ProviderError::Fatal(format!(
                            "Provider '{}' Listen port '{}' must be in 0..=65535",
                            #struct_name_str, #display_addr
                        ))
                    })?;
                    format!("0.0.0.0:{port}")
                } else {
                    addr.to_owned()
                };
                let listener = std::net::TcpListener::bind(&addr).map_err(|e| {
                    let msg = format!(
                        "Provider '{}' failed to bind TCP port '{}': {}",
                        #struct_name_str, #display_addr, #display_error
                    );
                    match e.kind() {
                        std::io::ErrorKind::AddrInUse
                        | std::io::ErrorKind::Interrupted
                        | std::io::ErrorKind::TimedOut => {
                            service_daemon::ProviderError::Retryable(msg)
                        }
                        _ => service_daemon::ProviderError::Fatal(msg),
                    }
                })?;
                listener.set_nonblocking(true).map_err(|e| {
                    service_daemon::ProviderError::Fatal(format!(
                        "Provider '{}' failed to set nonblocking for '{}': {}",
                        #struct_name_str, #display_addr, #display_error
                    ))
                })?;
                Ok(Self(#listener_value))
            }
        }

        impl std::ops::Deref for #struct_name {
            type Target = std::net::TcpListener;
            fn deref(&self) -> &std::net::TcpListener {
                #listener
            }
        }

        impl std::fmt::Display for #struct_name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                #format_listener
            }
        }

        #provided_impl

        impl #struct_name {
            /// Obtain an async `tokio::net::TcpListener` by cloning the underlying OS socket.
            ///
            /// Each call creates a new file descriptor via the kernel's `dup` syscall,
            /// allowing multiple services or reload generations to share the same
            /// physical listening port concurrently.
            pub fn get(&self) -> std::io::Result<service_daemon::__private::tokio::net::TcpListener> {
                let cloned = #listener.try_clone()?;
                cloned.set_nonblocking(true)?;
                service_daemon::__private::tokio::net::TcpListener::from_std(cloned)
            }

            /// Returns the local address this listener is bound to.
            pub fn local_addr(&self) -> std::io::Result<std::net::SocketAddr> {
                #listener.local_addr()
            }
        }
    };

    TokenStream::from(expanded)
}
