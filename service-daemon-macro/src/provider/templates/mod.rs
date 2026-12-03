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

use super::impls::generate_value_override;
use super::parser::ProviderNamedAttrs;

fn endpoint_expr(
    named: &ProviderNamedAttrs,
    fallback: proc_macro2::TokenStream,
) -> proc_macro2::TokenStream {
    match generate_value_override(
        named,
        quote! { |error| service_daemon::ProviderError::Fatal(error.to_string()) },
    ) {
        Some(value) => quote! { #value.unwrap_or_else(|| (#fallback, false)) },
        None => quote! { (#fallback, false) },
    }
}

// Redact both the selected endpoint and strings derived from it, such as socket paths.
fn endpoint_display(value: proc_macro2::TokenStream) -> proc_macro2::TokenStream {
    quote! {
        if from_secret { "<redacted secret>".to_owned() } else { (#value).to_string() }
    }
}

// I/O errors can contain arbitrary text. Keep only the error kind for secret endpoints.
fn endpoint_io_display(error: proc_macro2::TokenStream) -> proc_macro2::TokenStream {
    quote! {
        if from_secret { format!("{:?}", #error.kind()) } else { #error.to_string() }
    }
}

mod context;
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
