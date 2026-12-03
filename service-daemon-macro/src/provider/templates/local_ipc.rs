//! Cross-platform local IPC provider templates.

use proc_macro::TokenStream;
use quote::{format_ident, quote};

use super::super::impls::{HelperStyle, ProvidedImplConfig, generate_provided_impl};
use super::super::parser::{EndpointArg, ProviderNamedAttrs, StringTemplateArg};
use super::context::has_clone_derive;
use super::{EndpointStorage, endpoint_display, endpoint_expr, endpoint_io_display};

const ERROR_PIPE_BUSY: i32 = 231;

fn unix_socket_path_expr(struct_name_str: &str) -> proc_macro2::TokenStream {
    quote! {
        fn unix_socket_path(name: &str) -> std::result::Result<std::path::PathBuf, service_daemon::ProviderError> {
            let dir = service_daemon::__private::unix_local_ipc_runtime_dir().map_err(|error| {
                service_daemon::ProviderError::Fatal(format!(
                    "Provider '{}' failed to prepare local IPC runtime directory: {}",
                    #struct_name_str,
                    error
                ))
            })?;
            Ok(dir.join(format!("{name}.sock")))
        }
    }
}

fn validate_logical_name_expr(struct_name_str: &str) -> proc_macro2::TokenStream {
    let display_name = endpoint_display(quote! { name });
    quote! {
        fn validate_logical_name(name: &str, sensitive: bool) -> std::result::Result<(), service_daemon::ProviderError> {
            if name.is_empty()
                || !name.bytes().all(|byte| {
                    byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-')
                })
            {
                return Err(service_daemon::ProviderError::Fatal(format!(
                    "Provider '{}' requires a non-empty local IPC logical name containing only ASCII letters, digits, '.', '_', and '-', got '{}'",
                    #struct_name_str,
                    #display_name
                )));
            }
            Ok(())
        }
    }
}

/// Generates a `LocalIpcListen` provider.
pub(in crate::provider) fn generate_local_ipc_listen_template(
    struct_name: &syn::Ident,
    vis: &syn::Visibility,
    attrs: &[syn::Attribute],
    name: &EndpointArg<StringTemplateArg>,
    named: &ProviderNamedAttrs,
) -> TokenStream {
    let struct_name_str = struct_name.to_string();
    let clone_derive = if has_clone_derive(attrs) {
        quote! {}
    } else {
        quote! { #[derive(Clone)] }
    };
    let name_expr = endpoint_expr(name, named, StringTemplateArg::to_owned_expr);
    let storage = EndpointStorage::new(name);
    let name_type = storage.ty(quote! { std::sync::Arc<String> });
    let name_value = storage.wrap(quote! { std::sync::Arc::new(name) });
    let name_ref = storage.borrow(quote! { self.name });
    let format_name = storage.format(
        quote! { self.name },
        quote! {
            write!(f, "{}", self.name)
        },
    );
    let listener_type = storage.ty(quote! { std::sync::Arc<std::os::unix::net::UnixListener> });
    let listener_value = storage.wrap(quote! { std::sync::Arc::new(listener) });
    let listener = storage.borrow(quote! { self.listener });
    let pipe_name_type = storage.ty(quote! { std::sync::Arc<String> });
    let pipe_name_value = storage.wrap(quote! { std::sync::Arc::new(pipe_name) });
    let pipe_name_ref = storage.borrow(quote! { self.pipe_name });
    let validate_logical_name = validate_logical_name_expr(&struct_name_str);
    let unix_socket_path = unix_socket_path_expr(&struct_name_str);
    let state_name = format_ident!("__{}LocalIpcListenState", struct_name);
    let state_type = storage.ty(quote! { std::sync::Arc<#state_name> });
    let state_value = storage.wrap(quote! { std::sync::Arc::new(#state_name {
        initial_server: service_daemon::__private::tokio::sync::Mutex::new(Some(first_server)),
        accepted_rx: service_daemon::__private::tokio::sync::Mutex::new(None),
    }) });
    let state = storage.borrow(quote! { self.state });
    let display_name = endpoint_display(quote! { name });
    let display_path = endpoint_display(quote! { path.display() });
    let display_pipe = endpoint_display(quote! { pipe_name });
    let display_metadata_error = endpoint_io_display(quote! { metadata_err });
    let display_remove_error = endpoint_io_display(quote! { remove_err });
    let display_unix_error = endpoint_io_display(quote! { e });
    let display_windows_error = endpoint_io_display(quote! { error });

    let type_tokens = quote! { #struct_name };

    let unix_framework_init_fn = quote! {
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
    let unix_managed_init_fn = quote! {
        #struct_name::try_new().map(std::sync::Arc::new)
    };
    let windows_framework_init_fn = unix_framework_init_fn.clone();
    let windows_managed_init_fn = unix_managed_init_fn.clone();

    let unix_cfg = [quote! { #[cfg(unix)] }];
    let windows_cfg = [quote! { #[cfg(windows)] }];
    let unix_provided_impl = generate_provided_impl(ProvidedImplConfig {
        type_tokens: &type_tokens,
        item_attrs: &unix_cfg,
        user_span: struct_name.span(),
        param_entries: &[],
        eager: named.eager,
        framework_init_fn: &unix_framework_init_fn,
        managed_init_fn: &unix_managed_init_fn,
        helper_style: HelperStyle::Fallible,
        provider_origin: format!("#[provider(LocalIpcListen)] struct {struct_name}"),
    });
    let windows_provided_impl = generate_provided_impl(ProvidedImplConfig {
        type_tokens: &type_tokens,
        item_attrs: &windows_cfg,
        user_span: struct_name.span(),
        param_entries: &[],
        eager: named.eager,
        framework_init_fn: &windows_framework_init_fn,
        managed_init_fn: &windows_managed_init_fn,
        helper_style: HelperStyle::Fallible,
        provider_origin: format!("#[provider(LocalIpcListen)] struct {struct_name}"),
    });

    let expanded = quote! {
        #[cfg(not(any(unix, windows)))]
        const _: () = {
            ::std::compile_error!("`LocalIpcListen` provider template requires Unix or Windows target support");
        };

        #[cfg(unix)]
        #(#attrs)*
        #clone_derive
        #vis struct #struct_name {
            name: #name_type,
            listener: #listener_type,
        }

        #[cfg(unix)]
        impl std::fmt::Display for #struct_name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                #format_name
            }
        }

        #[cfg(unix)]
        #unix_provided_impl

        #[cfg(unix)]
        impl #struct_name {
            fn try_new() -> std::result::Result<Self, service_daemon::ProviderError> {
                let (name, sensitive) = #name_expr;
                Self::validate_logical_name(&name, sensitive)?;
                let path = Self::unix_socket_path(&name)?;
                let p = path.as_path();
                match std::fs::symlink_metadata(p) {
                    Ok(_) => {
                        match std::os::unix::net::UnixStream::connect(p) {
                            Ok(_probe_stream) => {
                                return Err(service_daemon::ProviderError::Fatal(format!(
                                    "Provider '{}': local IPC socket '{}' is held by another live process; refusing to bind",
                                    #struct_name_str, #display_path,
                                )));
                            }
                            Err(_probe_err) => {
                                let should_remove_stale_socket = match std::fs::symlink_metadata(p) {
                                    Ok(metadata) => {
                                        let file_type = metadata.file_type();
                                        if !std::os::unix::fs::FileTypeExt::is_socket(&file_type) {
                                            return Err(service_daemon::ProviderError::Fatal(format!(
                                                "Provider '{}': local IPC path '{}' exists but is not a Unix socket; refusing to remove",
                                                #struct_name_str, #display_path,
                                            )));
                                        }
                                        true
                                    }
                                    Err(metadata_err)
                                        if metadata_err.kind() == std::io::ErrorKind::NotFound =>
                                    {
                                        false
                                    }
                                    Err(metadata_err) => {
                                        return Err(service_daemon::ProviderError::Fatal(format!(
                                            "Provider '{}': failed to inspect existing local IPC socket path '{}': {} (kind={:?})",
                                            #struct_name_str, #display_path, #display_metadata_error, metadata_err.kind(),
                                        )));
                                    }
                                };

                                if should_remove_stale_socket {
                                    if let Err(remove_err) = std::fs::remove_file(p) {
                                        if remove_err.kind() != std::io::ErrorKind::NotFound {
                                            return Err(service_daemon::ProviderError::Fatal(format!(
                                                "Provider '{}': failed to remove stale local IPC socket '{}': {} (kind={:?})",
                                                #struct_name_str, #display_path, #display_remove_error, remove_err.kind(),
                                            )));
                                        }
                                    }
                                    ::tracing::warn!(
                                        provider = #struct_name_str,
                                        logical_name = %(#display_name),
                                        path = %(#display_path),
                                        "Removed stale local IPC Unix socket file before binding"
                                    );
                                }
                            }
                        }
                    }
                    Err(metadata_err) if metadata_err.kind() == std::io::ErrorKind::NotFound => {}
                    Err(metadata_err) => {
                        return Err(service_daemon::ProviderError::Fatal(format!(
                            "Provider '{}': failed to inspect existing local IPC socket path '{}': {} (kind={:?})",
                            #struct_name_str, #display_path, #display_metadata_error, metadata_err.kind(),
                        )));
                    }
                }
                let listener = std::os::unix::net::UnixListener::bind(&path).map_err(|e| {
                    let msg = format!(
                        "Provider '{}' failed to bind local IPC Unix socket '{}' for logical name '{}': {}",
                        #struct_name_str, #display_path, #display_name, #display_unix_error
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
                const SOCKET_MODE: u32 = 0o600;
                std::fs::set_permissions(
                    &path,
                    <std::fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(SOCKET_MODE),
                ).map_err(|e| {
                    service_daemon::ProviderError::Fatal(format!(
                        "Provider '{}' failed to set permissions for local IPC Unix socket '{}': {}",
                        #struct_name_str, #display_path, #display_unix_error
                    ))
                })?;
                listener.set_nonblocking(true).map_err(|e| {
                    service_daemon::ProviderError::Fatal(format!(
                        "Provider '{}' failed to set nonblocking for local IPC Unix socket '{}': {}",
                        #struct_name_str, #display_path, #display_unix_error
                    ))
                })?;
                Ok(Self {
                    name: #name_value,
                    listener: #listener_value,
                })
            }

            #validate_logical_name
            #unix_socket_path

            fn get_listener(&self) -> std::io::Result<service_daemon::__private::tokio::net::UnixListener> {
                let cloned = #listener.try_clone()?;
                cloned.set_nonblocking(true)?;
                service_daemon::__private::tokio::net::UnixListener::from_std(cloned)
            }

            async fn accept_raw(&self) -> std::io::Result<service_daemon::__private::tokio::net::UnixStream> {
                let (stream, _) = self.get_listener()?.accept().await?;
                Ok(stream)
            }

            /// Accept one connection as a platform-neutral local IPC stream.
            pub async fn accept(&self) -> std::io::Result<service_daemon::IpcStream> {
                self.accept_raw().await.map(service_daemon::IpcStream::Unix)
            }

            /// Returns the configured local IPC logical name.
            pub fn name(&self) -> &str {
                #name_ref
            }
        }

        #[cfg(windows)]
        struct #state_name {
            initial_server: service_daemon::__private::tokio::sync::Mutex<Option<
                service_daemon::__private::tokio::net::windows::named_pipe::NamedPipeServer,
            >>,
            accepted_rx: service_daemon::__private::tokio::sync::Mutex<Option<
                service_daemon::__private::tokio::sync::mpsc::Receiver<
                    service_daemon::__private::tokio::net::windows::named_pipe::NamedPipeServer,
                >,
            >>,
        }

        #[cfg(windows)]
        impl std::fmt::Debug for #state_name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.debug_struct(stringify!(#state_name)).finish_non_exhaustive()
            }
        }

        #[cfg(windows)]
        #(#attrs)*
        #clone_derive
        #vis struct #struct_name {
            name: #name_type,
            pipe_name: #pipe_name_type,
            state: #state_type,
            max_instances: Option<usize>,
        }

        #[cfg(windows)]
        impl std::fmt::Display for #struct_name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                #format_name
            }
        }

        #[cfg(windows)]
        #windows_provided_impl

        #[cfg(windows)]
        impl #struct_name {
            fn try_new() -> std::result::Result<Self, service_daemon::ProviderError> {
                let (name, sensitive) = #name_expr;
                Self::validate_logical_name(&name, sensitive)?;
                let pipe_name = Self::pipe_name(&name);
                let first_server = Self::create_server_instance(&pipe_name, true).map_err(|error| {
                    Self::classify_server_create_error(&name, &pipe_name, sensitive, true, error)
                })?;
                Ok(Self {
                    name: #name_value,
                    pipe_name: #pipe_name_value,
                    state: #state_value,
                    max_instances: None,
                })
            }

            #validate_logical_name

            fn pipe_name(name: &str) -> String {
                format!(r"\\.\pipe\service-daemon-rs-{name}")
            }

            fn create_server_instance(
                pipe_name: &str,
                is_first_instance: bool,
            ) -> std::io::Result<
                service_daemon::__private::tokio::net::windows::named_pipe::NamedPipeServer,
            > {
                Self::create_server_instance_with_max_instances(pipe_name, is_first_instance, None)
            }

            fn create_server_instance_with_max_instances(
                pipe_name: &str,
                is_first_instance: bool,
                max_instances: Option<usize>,
            ) -> std::io::Result<
                service_daemon::__private::tokio::net::windows::named_pipe::NamedPipeServer,
            > {
                let mut options = service_daemon::__private::tokio::net::windows::named_pipe::ServerOptions::new();
                options.reject_remote_clients(true);
                options.first_pipe_instance(is_first_instance);
                if let Some(max_instances) = max_instances {
                    options.max_instances(max_instances);
                }
                options.create(pipe_name)
            }

            fn classify_server_create_error(
                name: &str,
                pipe_name: &str,
                sensitive: bool,
                is_first_instance: bool,
                error: std::io::Error,
            ) -> service_daemon::ProviderError {
                let msg = if is_first_instance {
                    format!(
                        "Provider '{}' failed to create first local IPC named pipe server instance '{}' for logical name '{}': {}",
                        #struct_name_str, #display_pipe, #display_name, #display_windows_error
                    )
                } else {
                    format!(
                        "Provider '{}' failed to create next local IPC named pipe server instance '{}' for logical name '{}': {}",
                        #struct_name_str, #display_pipe, #display_name, #display_windows_error
                    )
                };
                match error.kind() {
                    std::io::ErrorKind::Interrupted | std::io::ErrorKind::TimedOut => {
                        service_daemon::ProviderError::Retryable(msg)
                    }
                    _ => service_daemon::ProviderError::Fatal(msg),
                }
            }

            async fn start_accept_manager_if_needed(&self) -> std::io::Result<()> {
                let mut accepted_rx = #state.accepted_rx.lock().await;
                if accepted_rx.is_some() {
                    return Ok(());
                }

                let first_server = {
                    let mut initial_server = #state.initial_server.lock().await;
                    initial_server.take().ok_or_else(|| {
                        std::io::Error::other("local IPC named pipe listener lost its initial server instance")
                    })?
                };

                let (accepted_tx, receiver) = service_daemon::__private::tokio::sync::mpsc::channel(1);
                *accepted_rx = Some(receiver);

                let name = std::sync::Arc::clone(#name_ref);
                let pipe_name = std::sync::Arc::clone(#pipe_name_ref);
                let max_instances = self.max_instances;
                service_daemon::__private::tokio::spawn(async move {
                    Self::run_accept_manager(name, pipe_name, first_server, max_instances, accepted_tx).await;
                });

                Ok(())
            }

            async fn run_accept_manager(
                name: std::sync::Arc<String>,
                pipe_name: std::sync::Arc<String>,
                mut pending_server: service_daemon::__private::tokio::net::windows::named_pipe::NamedPipeServer,
                max_instances: Option<usize>,
                accepted_tx: service_daemon::__private::tokio::sync::mpsc::Sender<
                    service_daemon::__private::tokio::net::windows::named_pipe::NamedPipeServer,
                >,
            ) {
                loop {
                    let connect_result = service_daemon::__private::tokio::select! {
                        result = pending_server.connect() => result,
                        () = accepted_tx.closed() => return,
                    };

                    if connect_result.is_err() {
                        match Self::create_next_server_with_retry(
                            name.as_str(),
                            pipe_name.as_str(),
                            max_instances,
                            &accepted_tx,
                        )
                        .await
                        {
                            Some(next_server) => {
                                pending_server = next_server;
                                continue;
                            }
                            None => return,
                        }
                    }

                    if accepted_tx.send(pending_server).await.is_err() {
                        return;
                    }

                    pending_server = match Self::create_next_server_with_retry(
                        name.as_str(),
                        pipe_name.as_str(),
                        max_instances,
                        &accepted_tx,
                    )
                    .await
                    {
                        Some(next_server) => next_server,
                        None => return,
                    };
                }
            }

            async fn create_next_server_with_retry(
                _name: &str,
                pipe_name: &str,
                max_instances: Option<usize>,
                accepted_tx: &service_daemon::__private::tokio::sync::mpsc::Sender<
                    service_daemon::__private::tokio::net::windows::named_pipe::NamedPipeServer,
                >,
            ) -> Option<service_daemon::__private::tokio::net::windows::named_pipe::NamedPipeServer> {
                let mut delay = std::time::Duration::from_millis(10);
                let max_delay = std::time::Duration::from_millis(250);

                loop {
                    match Self::create_server_instance_with_max_instances(pipe_name, false, max_instances) {
                        Ok(server) => return Some(server),
                        Err(_) if accepted_tx.is_closed() => return None,
                        Err(_) => {
                            service_daemon::__private::tokio::select! {
                                () = accepted_tx.closed() => return None,
                                () = service_daemon::__private::tokio::time::sleep(delay) => {}
                            }
                            delay = std::cmp::min(delay.saturating_mul(2), max_delay);
                        }
                    }
                }
            }

            async fn accept_raw(
                &self,
            ) -> std::io::Result<service_daemon::__private::tokio::net::windows::named_pipe::NamedPipeServer> {
                self.start_accept_manager_if_needed().await?;

                let mut accepted_rx = #state.accepted_rx.lock().await;
                let receiver = accepted_rx.as_mut().ok_or_else(|| {
                    std::io::Error::other("local IPC named pipe listener manager did not start")
                })?;

                receiver.recv().await.ok_or_else(|| {
                    std::io::Error::other("local IPC named pipe listener manager stopped")
                })
            }

            /// Accept one connection as a platform-neutral local IPC stream.
            pub async fn accept(&self) -> std::io::Result<service_daemon::IpcStream> {
                self.accept_raw().await.map(service_daemon::IpcStream::NamedPipeServer)
            }

            /// Returns the configured local IPC logical name.
            pub fn name(&self) -> &str {
                #name_ref
            }
        }
    };

    TokenStream::from(expanded)
}

/// Generates a `LocalIpcConnect` provider.
pub(in crate::provider) fn generate_local_ipc_connect_template(
    struct_name: &syn::Ident,
    vis: &syn::Visibility,
    attrs: &[syn::Attribute],
    name: &EndpointArg<StringTemplateArg>,
    named: &ProviderNamedAttrs,
) -> TokenStream {
    let struct_name_str = struct_name.to_string();
    let clone_derive = if has_clone_derive(attrs) {
        quote! {}
    } else {
        quote! { #[derive(Clone)] }
    };
    let name_expr = endpoint_expr(name, named, StringTemplateArg::to_owned_expr);
    let storage = EndpointStorage::new(name);
    let name_type = storage.ty(quote! { std::sync::Arc<String> });
    let name_value = storage.wrap(quote! { std::sync::Arc::new(name) });
    let name_ref = storage.borrow(quote! { self.name });
    let format_name = storage.format(
        quote! { self.name },
        quote! {
            write!(f, "{}", self.name)
        },
    );
    let path_type = storage.ty(quote! { std::sync::Arc<std::path::PathBuf> });
    let path_value = storage.wrap(quote! { std::sync::Arc::new(path) });
    let path = storage.borrow(quote! { self.path });
    let pipe_name_type = storage.ty(quote! { std::sync::Arc<String> });
    let pipe_name_value = storage.wrap(quote! { std::sync::Arc::new(pipe_name) });
    let pipe_name_ref = storage.borrow(quote! { self.pipe_name });
    let validate_logical_name = validate_logical_name_expr(&struct_name_str);
    let unix_socket_path = unix_socket_path_expr(&struct_name_str);

    let type_tokens = quote! { #struct_name };

    let framework_init_fn = quote! {
        service_daemon::__private::init_fallible_with_source(
            #struct_name_str,
            policy,
            cancel,
            service_daemon::__private::ProviderInitSourceKind::SystemIoFatal,
            service_daemon::__private::ProviderInitSourceKind::SystemIoRetryable,
            move || async move { #struct_name::try_new().await },
        )
        .await
    };
    let managed_init_fn = quote! {
        #struct_name::try_new().await.map(std::sync::Arc::new)
    };
    let unix_cfg = [quote! { #[cfg(unix)] }];
    let windows_cfg = [quote! { #[cfg(windows)] }];
    let unix_provided_impl = generate_provided_impl(ProvidedImplConfig {
        type_tokens: &type_tokens,
        item_attrs: &unix_cfg,
        user_span: struct_name.span(),
        param_entries: &[],
        eager: named.eager,
        framework_init_fn: &framework_init_fn,
        managed_init_fn: &managed_init_fn,
        helper_style: HelperStyle::Fallible,
        provider_origin: format!("#[provider(LocalIpcConnect)] struct {struct_name}"),
    });
    let windows_provided_impl = generate_provided_impl(ProvidedImplConfig {
        type_tokens: &type_tokens,
        item_attrs: &windows_cfg,
        user_span: struct_name.span(),
        param_entries: &[],
        eager: named.eager,
        framework_init_fn: &framework_init_fn,
        managed_init_fn: &managed_init_fn,
        helper_style: HelperStyle::Fallible,
        provider_origin: format!("#[provider(LocalIpcConnect)] struct {struct_name}"),
    });

    let expanded = quote! {
        #[cfg(not(any(unix, windows)))]
        const _: () = {
            ::std::compile_error!("`LocalIpcConnect` provider template requires Unix or Windows target support");
        };

        #[cfg(unix)]
        #(#attrs)*
        #clone_derive
        #vis struct #struct_name {
            name: #name_type,
            path: #path_type,
        }

        #[cfg(unix)]
        impl std::fmt::Display for #struct_name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                #format_name
            }
        }

        #[cfg(unix)]
        #unix_provided_impl

        #[cfg(unix)]
        impl #struct_name {
            async fn try_new() -> std::result::Result<Self, service_daemon::ProviderError> {
                let (name, sensitive) = #name_expr;
                Self::validate_logical_name(&name, sensitive)?;
                let path = Self::unix_socket_path(&name)?;
                Ok(Self {
                    name: #name_value,
                    path: #path_value,
                })
            }

            #validate_logical_name
            #unix_socket_path

            async fn connect_raw(&self) -> std::io::Result<service_daemon::__private::tokio::net::UnixStream> {
                service_daemon::__private::tokio::net::UnixStream::connect(&**#path).await
            }

            /// Open a fresh connection as a platform-neutral local IPC stream.
            pub async fn connect(&self) -> std::io::Result<service_daemon::IpcStream> {
                self.connect_raw().await.map(service_daemon::IpcStream::Unix)
            }

            /// Returns the configured local IPC logical name.
            pub fn name(&self) -> &str {
                #name_ref
            }
        }

        #[cfg(windows)]
        #(#attrs)*
        #clone_derive
        #vis struct #struct_name {
            name: #name_type,
            pipe_name: #pipe_name_type,
        }

        #[cfg(windows)]
        impl std::fmt::Display for #struct_name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                #format_name
            }
        }

        #[cfg(windows)]
        #windows_provided_impl

        #[cfg(windows)]
        impl #struct_name {
            async fn try_new() -> std::result::Result<Self, service_daemon::ProviderError> {
                let (name, sensitive) = #name_expr;
                Self::validate_logical_name(&name, sensitive)?;
                let pipe_name = Self::pipe_name(&name);
                Ok(Self {
                    name: #name_value,
                    pipe_name: #pipe_name_value,
                })
            }

            #validate_logical_name

            fn pipe_name(name: &str) -> String {
                format!(r"\\.\pipe\service-daemon-rs-{name}")
            }

            fn open_client(
                pipe_name: &str,
            ) -> std::io::Result<service_daemon::__private::tokio::net::windows::named_pipe::NamedPipeClient> {
                service_daemon::__private::tokio::net::windows::named_pipe::ClientOptions::new()
                    .open(pipe_name)
            }

            async fn open_client_with_busy_retry(
                pipe_name: &str,
            ) -> std::io::Result<service_daemon::__private::tokio::net::windows::named_pipe::NamedPipeClient> {
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                let mut observed_busy = false;
                loop {
                    match Self::open_client(pipe_name) {
                        Ok(client) => return Ok(client),
                        Err(error)
                            if error.raw_os_error() == Some(#ERROR_PIPE_BUSY)
                                && std::time::Instant::now() < deadline =>
                        {
                            observed_busy = true;
                            service_daemon::__private::tokio::time::sleep(
                                std::time::Duration::from_millis(10),
                            )
                            .await;
                        }
                        Err(error)
                            if observed_busy
                                && error.kind() == std::io::ErrorKind::NotFound
                                && std::time::Instant::now() < deadline =>
                        {
                            service_daemon::__private::tokio::time::sleep(
                                std::time::Duration::from_millis(10),
                            )
                            .await;
                        }
                        Err(error) => return Err(error),
                    }
                }
            }

            async fn connect_raw(
                &self,
            ) -> std::io::Result<service_daemon::__private::tokio::net::windows::named_pipe::NamedPipeClient> {
                Self::open_client_with_busy_retry(#pipe_name_ref).await
            }

            /// Open a fresh connection as a platform-neutral local IPC stream.
            pub async fn connect(&self) -> std::io::Result<service_daemon::IpcStream> {
                self.connect_raw()
                    .await
                    .map(service_daemon::IpcStream::NamedPipeClient)
            }

            /// Returns the configured local IPC logical name.
            pub fn name(&self) -> &str {
                #name_ref
            }
        }
    };

    TokenStream::from(expanded)
}
