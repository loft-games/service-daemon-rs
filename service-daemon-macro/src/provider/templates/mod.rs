//! Template generators for built-in provider forms.
//!
//! This module contains generators for:
//! - Notify (Signal) template
//! - Broadcast Queue template
//! - Listen (TCP Listener) template
//! - UnixListen / UnixConnect templates
//! - NamedPipeListen / NamedPipeConnect templates
//! - LocalIpcListen / LocalIpcConnect templates
//!
//! Templates share common initialization logic via [`context::TemplateContext`].

use quote::quote;

use super::impls::{generate_env_override, generate_secret_read};
use super::parser::{EndpointArg, ProviderNamedAttrs};

fn endpoint_expr<T>(
    endpoint: &EndpointArg<T>,
    named: &ProviderNamedAttrs,
    plain: impl FnOnce(&T) -> proc_macro2::TokenStream,
) -> proc_macro2::TokenStream {
    let env = generate_env_override(named);
    match endpoint {
        EndpointArg::Plain(value) => {
            let fallback = plain(value);
            match env {
                Some(value) => quote! { (#value.unwrap_or_else(|| #fallback), false) },
                None => quote! { (#fallback, false) },
            }
        }
        EndpointArg::Secret(file) => {
            let read = generate_secret_read(file);
            let name = file.to_static_str_expr();
            let missing = quote! {{
                let message = if cfg!(windows) {
                    "Sensitive endpoints require a set `env` source on Windows".to_owned()
                } else {
                    format!(
                        "Required secret '{}' for the endpoint is missing and no environment fallback is set",
                        #name
                    )
                };
                service_daemon::ProviderError::Fatal(message)
            }};
            let fallback = match env {
                Some(value) => quote! { #value.ok_or_else(|| #missing)? },
                None => quote! { return Err(#missing) },
            };
            quote! {{
                let value = match #read.map_err(|error| service_daemon::ProviderError::Fatal(error.to_string()))? {
                    Some(value) => value,
                    None => #fallback,
                };
                if value.is_empty() {
                    return Err(service_daemon::ProviderError::Fatal(
                        "Sensitive endpoint configuration is empty".to_owned(),
                    ));
                }
                (value, true)
            }}
        }
    }
}

/// Keep the usual endpoint field types for plain declarations and use redacting
/// storage for explicitly sensitive endpoints.
struct EndpointStorage {
    sensitive: bool,
}

impl EndpointStorage {
    fn new<T>(endpoint: &EndpointArg<T>) -> Self {
        Self {
            sensitive: matches!(endpoint, EndpointArg::Secret(_)),
        }
    }

    fn ty(&self, inner: proc_macro2::TokenStream) -> proc_macro2::TokenStream {
        if self.sensitive {
            quote! { service_daemon::Secret<#inner> }
        } else {
            inner
        }
    }

    fn wrap(&self, value: proc_macro2::TokenStream) -> proc_macro2::TokenStream {
        if self.sensitive {
            quote! { service_daemon::Secret::new(#value) }
        } else {
            value
        }
    }

    fn borrow(&self, field: proc_macro2::TokenStream) -> proc_macro2::TokenStream {
        if self.sensitive {
            quote! { #field.expose_secret() }
        } else {
            quote! { (&#field) }
        }
    }

    fn format(
        &self,
        field: proc_macro2::TokenStream,
        plain: proc_macro2::TokenStream,
    ) -> proc_macro2::TokenStream {
        if self.sensitive {
            quote! { std::fmt::Display::fmt(&#field, f) }
        } else {
            plain
        }
    }
}

// Redact both the selected endpoint and strings derived from it, such as socket paths.
fn endpoint_display(value: proc_macro2::TokenStream) -> proc_macro2::TokenStream {
    quote! {
        if sensitive { "<redacted secret>".to_owned() } else { (#value).to_string() }
    }
}

// I/O errors can contain arbitrary text. Keep only the error kind for secret endpoints.
fn endpoint_io_display(error: proc_macro2::TokenStream) -> proc_macro2::TokenStream {
    quote! {
        if sensitive { format!("{:?}", #error.kind()) } else { #error.to_string() }
    }
}

mod context;
pub(super) use context::has_derive;
mod listen;
mod local_ipc;
mod memory;
mod named_pipe;
mod unix;

pub(super) use listen::generate_listen_template;
pub(super) use local_ipc::{
    generate_local_ipc_connect_template, generate_local_ipc_listen_template,
};
pub(super) use memory::{generate_broadcast_queue_template, generate_notify_template};
pub(super) use named_pipe::{
    generate_named_pipe_connect_template, generate_named_pipe_listen_template,
};
pub(super) use unix::{generate_unix_connect_template, generate_unix_listen_template};
