//! Struct provider generation.
//!
//! This module generates providers for structs with automatic field injection.

use proc_macro::TokenStream;
use quote::{quote, quote_spanned};
use syn::ItemStruct;
use syn::parse::Parser;
use syn::spanned::Spanned;

use super::impls::{
    HelperStyle, ProvidedImplConfig, generate_env_override, generate_provided_impl,
    generate_secret_read,
};
use super::parser::{
    EndpointArg, ListenArg, ProviderArgs, ProviderHead, StringTemplateArg, TemplateArg,
};
use super::templates::{
    generate_broadcast_queue_template, generate_listen_template,
    generate_local_ipc_connect_template, generate_local_ipc_listen_template,
    generate_named_pipe_connect_template, generate_named_pipe_listen_template,
    generate_notify_template, generate_unix_connect_template, generate_unix_listen_template,
    has_derive,
};
use crate::common::{WrapperKind, decompose_type};
use crate::diagnostics::{compile_error_at, emit_unused_provider_template_arg_warning};

fn parse_template_arg<T: syn::parse::Parse>(
    template_name: &syn::Ident,
    arg: &TemplateArg,
) -> syn::Result<T> {
    let parser = |input: syn::parse::ParseStream| {
        let value = input.parse::<T>()?;
        if !input.is_empty() {
            return Err(syn::Error::new(
                input.span(),
                format!(
                    "Unexpected tokens inside {template_name} template parentheses; \
                     named attributes like `env` belong outside: \
                     #[provider({template_name}(...), env = \"VAR\")]"
                ),
            ));
        }
        Ok(value)
    };

    parser.parse2(arg.tokens.clone())
}

fn parse_required_template_arg<T: syn::parse::Parse>(
    name: &syn::Ident,
    arg: Option<&TemplateArg>,
    missing_message: &str,
    help: &str,
) -> syn::Result<T> {
    let Some(arg) = arg else {
        return Err(syn::Error::new_spanned(
            name,
            format!("{missing_message}\n\n  = help: {help}\n"),
        ));
    };

    parse_template_arg(name, arg)
}

fn validate_local_ipc_literal(
    template_name: &syn::Ident,
    logical_name: &StringTemplateArg,
) -> syn::Result<()> {
    let Some(value) = logical_name.literal_value() else {
        return Ok(());
    };
    if value.is_empty()
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
    {
        return Err(syn::Error::new_spanned(
            logical_name,
            format!(
                "{template_name} template requires a non-empty logical name containing only ASCII letters, digits, '.', '_', and '-'"
            ),
        ));
    }
    Ok(())
}

/// Attempts to generate a template-based provider if the args specify a known template.
/// Returns `Some(TokenStream)` if a template was matched, `None` otherwise.
///
/// Also emits warnings for unused named arguments (e.g., `capacity` on Notify).
fn try_generate_template(
    struct_name: &syn::Ident,
    vis: &syn::Visibility,
    attrs: &[syn::Attribute],
    provider_args: &ProviderArgs,
) -> syn::Result<Option<TokenStream>> {
    let ProviderHead::BuiltinTemplate { name, arg } = &provider_args.head else {
        return Ok(None);
    };

    let template = match name.to_string().as_str() {
        // Signal templates - no named arguments are useful
        "Notify" | "Event" => {
            if let Some(arg) = arg {
                parse_template_arg::<syn::Type>(name, arg)?;
            }
            if provider_args.named.env.is_some() {
                emit_unused_provider_template_arg_warning!(name, "Notify/Event", "env");
            }
            if provider_args.named.capacity.is_some() {
                emit_unused_provider_template_arg_warning!(name, "Notify/Event", "capacity");
            }
            Some(generate_notify_template(
                struct_name,
                vis,
                attrs,
                provider_args.named.eager,
            ))
        }
        // Broadcast queue templates (fanout - all handlers receive the event)
        "BroadcastQueue" | "Queue" | "BQueue" => {
            let item_type = match arg {
                Some(arg) => parse_required_template_arg::<syn::Type>(
                    name,
                    Some(arg),
                    "Queue template requires an item type",
                    "Usage: #[provider(Queue(String))]",
                )?,
                _ => syn::parse_quote!(String),
            };
            let cap = match std::num::NonZeroUsize::new(provider_args.named.capacity.unwrap_or(100))
            {
                Some(cap) => cap,
                None => {
                    return Err(syn::Error::new_spanned(
                        name,
                        "Queue capacity must be greater than zero",
                    ));
                }
            };
            if provider_args.named.env.is_some() {
                emit_unused_provider_template_arg_warning!(name, "Queue", "env");
            }
            Some(generate_broadcast_queue_template(
                struct_name,
                vis,
                attrs,
                &item_type,
                cap,
                provider_args.named.eager,
            ))
        }
        // Listen template (TCP listener with FD cloning)
        "Listen" => {
            let bind_addr = parse_required_template_arg::<EndpointArg<ListenArg>>(
                name,
                arg.as_ref(),
                "Listen template requires a port or bind address",
                "Usage: #[provider(Listen(8080))]",
            )?;
            if provider_args.named.capacity.is_some() {
                emit_unused_provider_template_arg_warning!(name, "Listen", "capacity");
            }
            Some(generate_listen_template(
                struct_name,
                vis,
                attrs,
                &bind_addr,
                &provider_args.named,
            ))
        }
        // UnixListen template (Unix domain socket listener with FD cloning)
        "UnixListen" => {
            let bind_path = parse_required_template_arg::<EndpointArg<StringTemplateArg>>(
                name,
                arg.as_ref(),
                "UnixListen template requires a bind path",
                r#"Usage: #[provider(UnixListen("/run/myapp/sock"))] or #[provider(UnixListen(MY_SOCKET_PATH))]"#,
            )?;
            if provider_args.named.capacity.is_some() {
                emit_unused_provider_template_arg_warning!(name, "UnixListen", "capacity");
            }
            Some(generate_unix_listen_template(
                struct_name,
                vis,
                attrs,
                &bind_path,
                &provider_args.named,
            ))
        }
        // UnixConnect template (Unix domain socket client; dials on connect()).
        "UnixConnect" => {
            let connect_path = parse_required_template_arg::<EndpointArg<StringTemplateArg>>(
                name,
                arg.as_ref(),
                "UnixConnect template requires a target path",
                r#"Usage: #[provider(UnixConnect("/run/peer/sock"))] or #[provider(UnixConnect(MY_SOCKET_PATH))]"#,
            )?;
            if provider_args.named.capacity.is_some() {
                emit_unused_provider_template_arg_warning!(name, "UnixConnect", "capacity");
            }
            Some(generate_unix_connect_template(
                struct_name,
                vis,
                attrs,
                &connect_path,
                &provider_args.named,
            ))
        }
        // Windows named pipe listener template
        "NamedPipeListen" => {
            let pipe_name = parse_required_template_arg::<EndpointArg<StringTemplateArg>>(
                name,
                arg.as_ref(),
                "NamedPipeListen template requires a pipe name",
                r#"Usage: #[provider(NamedPipeListen(r"\\.\pipe\myapp-api"))] or #[provider(NamedPipeListen(MY_PIPE_NAME))]"#,
            )?;
            if provider_args.named.capacity.is_some() {
                return Err(syn::Error::new_spanned(
                    name,
                    "NamedPipeListen template does not support `capacity`; \
                     Windows named pipe providers only accept pipe name, `env`, and `eager`",
                ));
            }
            Some(generate_named_pipe_listen_template(
                struct_name,
                vis,
                attrs,
                &pipe_name,
                &provider_args.named,
            ))
        }
        // Windows named pipe client template
        "NamedPipeConnect" => {
            let pipe_name = parse_required_template_arg::<EndpointArg<StringTemplateArg>>(
                name,
                arg.as_ref(),
                "NamedPipeConnect template requires a pipe name",
                r#"Usage: #[provider(NamedPipeConnect(r"\\.\pipe\peer-api"))] or #[provider(NamedPipeConnect(MY_PIPE_NAME))]"#,
            )?;
            if provider_args.named.capacity.is_some() {
                return Err(syn::Error::new_spanned(
                    name,
                    "NamedPipeConnect template does not support `capacity`; \
                     Windows named pipe providers only accept pipe name, `env`, and `eager`",
                ));
            }
            Some(generate_named_pipe_connect_template(
                struct_name,
                vis,
                attrs,
                &pipe_name,
                &provider_args.named,
            ))
        }
        // Cross-platform local IPC listener template
        "LocalIpcListen" => {
            let logical_name = parse_required_template_arg::<EndpointArg<StringTemplateArg>>(
                name,
                arg.as_ref(),
                "LocalIpcListen template requires a logical name",
                r#"Usage: #[provider(LocalIpcListen("myapp-api"))] or #[provider(LocalIpcListen(MY_IPC_NAME))]"#,
            )?;
            if let EndpointArg::Plain(plain_name) = &logical_name {
                validate_local_ipc_literal(name, plain_name)?;
            }
            if provider_args.named.capacity.is_some() {
                return Err(syn::Error::new_spanned(
                    name,
                    "LocalIpcListen template does not support `capacity`; \
                     local IPC providers only accept logical name, `env`, and `eager`",
                ));
            }
            Some(generate_local_ipc_listen_template(
                struct_name,
                vis,
                attrs,
                &logical_name,
                &provider_args.named,
            ))
        }
        // Cross-platform local IPC client template
        "LocalIpcConnect" => {
            let logical_name = parse_required_template_arg::<EndpointArg<StringTemplateArg>>(
                name,
                arg.as_ref(),
                "LocalIpcConnect template requires a logical name",
                r#"Usage: #[provider(LocalIpcConnect("peer-api"))] or #[provider(LocalIpcConnect(MY_IPC_NAME))]"#,
            )?;
            if let EndpointArg::Plain(plain_name) = &logical_name {
                validate_local_ipc_literal(name, plain_name)?;
            }
            if provider_args.named.capacity.is_some() {
                return Err(syn::Error::new_spanned(
                    name,
                    "LocalIpcConnect template does not support `capacity`; \
                     local IPC providers only accept logical name, `env`, and `eager`",
                ));
            }
            Some(generate_local_ipc_connect_template(
                struct_name,
                vis,
                attrs,
                &logical_name,
                &provider_args.named,
            ))
        }
        _ => {
            // Unknown template name - emit helpful error at the exact span
            return Err(syn::Error::new_spanned(
                name,
                format!(
                    "Unknown provider template '{}'\n\n  = help: Supported templates: Notify, Event, Queue, BQueue, BroadcastQueue, Secret, Listen, UnixListen, UnixConnect, NamedPipeListen, NamedPipeConnect, LocalIpcListen, LocalIpcConnect\n",
                    name
                ),
            ));
        }
    };

    Ok(template)
}

/// Information about a single-element tuple struct.
struct TupleStructInfo {
    inner_type: syn::Type,
    is_string: bool,
}

impl TupleStructInfo {
    /// Analyzes fields to determine if this is a single-element tuple struct.
    fn from_fields(fields: &syn::Fields) -> Option<Self> {
        if let syn::Fields::Unnamed(f) = fields
            && f.unnamed.len() == 1
        {
            let first_field = f
                .unnamed
                .first()
                .expect("FieldsUnnamed checked for length 1");
            let inner_type = first_field.ty.clone();
            let is_string = Self::is_string_type(&inner_type);
            Some(Self {
                inner_type,
                is_string,
            })
        } else {
            None
        }
    }

    /// Checks whether the type is `String` or `std::string::String`.
    fn is_string_type(ty: &syn::Type) -> bool {
        if let syn::Type::Path(type_path) = ty
            && let Some(seg) = type_path.path.segments.last()
        {
            seg.ident == "String"
        } else {
            false
        }
    }
}

/// Generates a provider for a struct with automatic field injection.
pub fn generate_struct_provider(item: ItemStruct, args: ProviderArgs) -> syn::Result<TokenStream> {
    let struct_name = &item.ident;
    let vis = &item.vis;
    let attrs = &item.attrs;
    let generics = &item.generics;
    let fields = &item.fields;
    let semi = &item.semi_token;

    if let ProviderHead::BuiltinTemplate { name, arg } = &args.head
        && name == "Secret"
    {
        let file = parse_required_template_arg::<StringTemplateArg>(
            name,
            arg.as_ref(),
            "Secret template requires a file name",
            r#"Usage: #[provider(Secret("app_port"), env = "PORT")]"#,
        )?;
        return generate_secret_provider(&item, &file, &args);
    }

    // Template providers replace the normal struct-provider expansion.
    if let Some(template_output) = try_generate_template(struct_name, vis, attrs, &args)? {
        return Ok(template_output);
    }

    // Generate struct definition with proper syntax
    let struct_def = generate_struct_definition(attrs, vis, struct_name, generics, fields, semi);

    // Analyze tuple struct properties
    let tuple_info = TupleStructInfo::from_fields(fields);
    // Generate extra traits ONLY for single-element tuple structs
    let extra_traits = generate_extra_traits(&tuple_info, struct_name);

    // Generate Default impl for single-element tuple structs
    let default_impl = generate_default_impl(&tuple_info, &args, struct_name);

    // Generate constructors for both framework-level and raw managed resolution.
    let framework_init_fn = generate_constructor(struct_name, fields, &tuple_info, &args, false);
    let managed_init_fn = generate_constructor(struct_name, fields, &tuple_info, &args, true);

    // Collect dependency metadata from struct fields for PROVIDER_REGISTRY.
    // Only named fields with Arc-wrapped types are injectable dependencies.
    let param_entries: Vec<proc_macro2::TokenStream> = match fields {
        syn::Fields::Named(named_fields) => named_fields
            .named
            .iter()
            .filter_map(|field| {
                let field_name = field.ident.as_ref()?;
                let (inner_type, wrapper) = decompose_type(&field.ty);
                // Only Arc-wrapped fields are DI dependencies
                wrapper.map(|wrapper| {
                    let field_name_str = field_name.to_string();
                    let type_str = quote!(#inner_type).to_string().replace(' ', "");
                    let dependency_kind = match wrapper {
                        WrapperKind::ArcRwLock(_, _) => quote! { RwLock },
                        WrapperKind::ArcMutex(_, _) => quote! { Mutex },
                        WrapperKind::Arc(_) => quote! { Snapshot },
                    };
                    quote! {
                        service_daemon::__private::ServiceParam {
                            name: #field_name_str,
                            type_name: #type_str,
                            type_id: std::any::TypeId::of::<#inner_type>(),
                            kind: service_daemon::__private::ProviderDependencyKind::#dependency_kind,
                        }
                    }
                })
            })
            .collect(),
        _ => Vec::new(),
    };

    // Generate unique static root manager name.
    //
    // Safety: Rust's `static` items are scoped to the enclosing module, so
    // two structs with the same name in different modules produce separate
    // statics. Within a single module, Rust forbids duplicate type names,
    // making name collisions impossible under normal usage.

    let type_tokens = quote! { #struct_name };
    let eager = args.named.eager;
    let helper_style = struct_provider_helper_style(fields, &tuple_info, &args);
    let provider_origin = format!("#[provider] struct {struct_name}");
    let provided_impl = generate_provided_impl(ProvidedImplConfig {
        type_tokens: &type_tokens,
        item_attrs: &[],
        user_span: struct_name.span(),
        param_entries: &param_entries,
        eager,
        framework_init_fn: &framework_init_fn,
        managed_init_fn: &managed_init_fn,
        helper_style,
        provider_origin,
    });

    let expanded = quote! {
        #struct_def

        #extra_traits

        #default_impl

        #provided_impl
    };

    Ok(TokenStream::from(expanded))
}

fn generate_secret_provider(
    item: &ItemStruct,
    file: &StringTemplateArg,
    args: &ProviderArgs,
) -> syn::Result<TokenStream> {
    let name = &item.ident;
    let vis = &item.vis;
    let attrs = &item.attrs;
    let Some(info) = TupleStructInfo::from_fields(&item.fields) else {
        return Err(syn::Error::new(
            name.span(),
            "Secret requires a single-field tuple struct",
        ));
    };
    if !item.generics.params.is_empty() || item.generics.where_clause.is_some() {
        return Err(syn::Error::new_spanned(
            &item.generics,
            "Secret providers cannot have generic parameters",
        ));
    }
    if args.named.capacity.is_some() {
        return Err(syn::Error::new(
            name.span(),
            "provider attribute `capacity` is only supported on Queue providers",
        ));
    }

    let inner = &info.inner_type;
    let clone_derive = (!has_derive(attrs, "Clone")).then(|| quote! { #[derive(Clone)] });
    let debug_derive = (!has_derive(attrs, "Debug")).then(|| quote! { #[derive(Debug)] });
    let env = args.named.env.as_ref();
    let framework_init_fn = generate_required_secret_constructor(name, file, env, inner, false);
    let managed_init_fn = generate_required_secret_constructor(name, file, env, inner, true);
    let provided_impl = generate_provided_impl(ProvidedImplConfig {
        type_tokens: &quote! { #name },
        item_attrs: &[],
        user_span: name.span(),
        param_entries: &[],
        eager: args.named.eager,
        framework_init_fn: &framework_init_fn,
        managed_init_fn: &managed_init_fn,
        helper_style: HelperStyle::Fallible,
        provider_origin: format!("#[provider(Secret)] struct {name}"),
    });

    Ok(TokenStream::from(quote! {
        #(#attrs)*
        #clone_derive
        #debug_derive
        #vis struct #name(service_daemon::Secret<#inner>);

        impl #name {
            /// Explicitly borrows the sensitive value for use by the application.
            pub fn expose_secret(&self) -> &#inner {
                self.0.expose_secret()
            }
        }

        impl std::fmt::Display for #name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                std::fmt::Display::fmt(&self.0, f)
            }
        }

        #provided_impl
    }))
}

/// Generates the struct definition with proper syntax for different struct kinds.
fn generate_struct_definition(
    attrs: &[syn::Attribute],
    vis: &syn::Visibility,
    struct_name: &syn::Ident,
    generics: &syn::Generics,
    fields: &syn::Fields,
    semi: &Option<syn::token::Semi>,
) -> proc_macro2::TokenStream {
    if semi.is_some() {
        // Tuple struct or unit struct
        quote! {
            #(#attrs)*
            #vis struct #struct_name #generics #fields;
        }
    } else {
        // Named struct
        quote! {
            #(#attrs)*
            #vis struct #struct_name #generics #fields
        }
    }
}

/// Generates extra traits (Deref, Display) for single-element tuple structs.
fn generate_extra_traits(
    tuple_info: &Option<TupleStructInfo>,
    struct_name: &syn::Ident,
) -> proc_macro2::TokenStream {
    if let Some(info) = tuple_info {
        let inner = &info.inner_type;

        // Build Display impl with quote_spanned! so that if the inner type
        // doesn't implement Display, the error points to the user's type (R2).
        let inner_span = inner.span();
        let display_impl = quote_spanned! { inner_span =>
            impl std::fmt::Display for #struct_name {
                fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    std::fmt::Display::fmt(&self.0, f)
                }
            }
        };

        quote! {
            impl std::ops::Deref for #struct_name {
                type Target = #inner;
                fn deref(&self) -> &#inner {
                    &self.0
                }
            }

            #display_impl
        }
    } else {
        quote! {}
    }
}

fn requires_value_source(provider_args: &ProviderArgs) -> bool {
    matches!(
        provider_args.head,
        ProviderHead::DefaultExpr {
            default_value: None
        }
    ) && provider_args.named.env.is_some()
}

fn struct_provider_helper_style(
    fields: &syn::Fields,
    tuple_info: &Option<TupleStructInfo>,
    provider_args: &ProviderArgs,
) -> HelperStyle {
    if tuple_info.is_some() && requires_value_source(provider_args) {
        return HelperStyle::Fallible;
    }

    if let syn::Fields::Named(named_fields) = fields
        && named_fields
            .named
            .iter()
            .any(|field| decompose_type(&field.ty).1.is_some())
    {
        return HelperStyle::Fallible;
    }

    HelperStyle::Infallible
}

/// Generates the Default impl for single-element tuple structs.
fn generate_default_impl(
    tuple_info: &Option<TupleStructInfo>,
    provider_args: &ProviderArgs,
    struct_name: &syn::Ident,
) -> proc_macro2::TokenStream {
    let Some(info) = tuple_info else {
        return quote! {};
    };

    // Extract default value expression from args.
    let default_expr_opt = match &provider_args.head {
        ProviderHead::DefaultExpr { default_value } => default_value.as_ref(),
        _ => None,
    };
    // Capacity on Value providers is semantically invalid - emit error.
    let capacity_error = if provider_args.named.capacity.is_some() {
        compile_error_at(
            struct_name,
            "`capacity` is not supported on value providers; use a template like Queue instead",
        )
    } else {
        quote! {}
    };

    if requires_value_source(provider_args) {
        return capacity_error;
    }

    // Helper to wrap string literals with .to_owned() for String fields
    let expand_value = |expr: &syn::Expr| -> proc_macro2::TokenStream {
        if info.is_string {
            // Check if the expression is a bare string literal without .to_owned() etc.
            if let syn::Expr::Lit(syn::ExprLit {
                lit: syn::Lit::Str(_),
                ..
            }) = expr
            {
                return quote! { #expr.to_owned() };
            }
        }
        quote! { #expr }
    };

    let Some(default_val) = default_expr_opt else {
        return capacity_error;
    };
    let default_tokens = expand_value(default_val);
    let default_body = if let Some(value) = generate_env_override(&provider_args.named) {
        let parse_value = generate_env_value_parse(&info.inner_type);
        quote! {
            #value
                .and_then(|raw_value| #parse_value.and_then(std::result::Result::ok))
                .unwrap_or_else(|| #default_tokens)
        }
    } else {
        default_tokens
    };

    quote! {
        #capacity_error

        impl Default for #struct_name {
            fn default() -> Self {
                Self(#default_body)
            }
        }
    }
}

/// Emit an optional parse result: empty input is missing, not a parse failure.
/// TypeId handles aliases without downcasting or adding a public conversion trait.
fn generate_env_value_parse(inner_type: &syn::Type) -> proc_macro2::TokenStream {
    quote! {{
        let value = if std::any::TypeId::of::<#inner_type>()
            == std::any::TypeId::of::<std::string::String>()
        {
            raw_value.as_str()
        } else {
            raw_value.trim()
        };
        if value.is_empty() {
            None
        } else {
            let value = if std::any::TypeId::of::<#inner_type>()
                == std::any::TypeId::of::<bool>()
            {
                if value == "0" || value.eq_ignore_ascii_case("false")
                    || value.eq_ignore_ascii_case("off")
                    || value.eq_ignore_ascii_case("no")
                {
                    "false"
                } else {
                    "true"
                }
            } else {
                value
            };
            Some(value.parse::<#inner_type>())
        }
    }}
}

fn generate_required_env_constructor(
    struct_name: &syn::Ident,
    env_arg: &StringTemplateArg,
    inner_type: &syn::Type,
    managed_errors: bool,
    sensitive: bool,
) -> proc_macro2::TokenStream {
    let env_expr = env_arg.to_static_str_expr();
    let struct_name_str = struct_name.to_string();

    let missing_message = if sensitive {
        quote! {
            format!("Required environment variable '{}' is not set (needed by provider '{}')",
                #env_expr, #struct_name_str)
        }
    } else {
        quote! {
            format!(
                "Required environment variable '{}' is not set (needed by provider '{}'). Set it or add a default: #[provider(\"...\", env = \"{}\")]",
                #env_expr, #struct_name_str, #env_expr
            )
        }
    };
    let (parse_message, value) = if sensitive {
        (
            quote! { format!("Environment variable '{}' for provider '{}' cannot be parsed",
            #env_expr, #struct_name_str) },
            quote! { service_daemon::Secret::new(value) },
        )
    } else {
        (
            quote! { format!("Environment variable '{}' for provider '{}' cannot be parsed: {}",
            #env_expr, #struct_name_str, error) },
            quote! { value },
        )
    };
    let fatal = |message: proc_macro2::TokenStream, source: proc_macro2::TokenStream| {
        if managed_errors {
            quote! { service_daemon::ProviderError::Fatal(#message) }
        } else {
            quote! {
                service_daemon::__private::ProviderInitFailure::fatal(
                    #struct_name_str, #message, service_daemon::__private::ProviderInitSourceKind::#source,
                )
            }
        }
    };
    let missing_error = fatal(missing_message, quote! { EnvironmentMissing });
    let parse_error = fatal(parse_message, quote! { EnvironmentParse });
    let parse_error_binding = if sensitive {
        quote! { _ }
    } else {
        quote! { error }
    };

    let parse_value = generate_env_value_parse(inner_type);
    quote! {
        let raw_value = std::env::var(#env_expr).map_err(|_| #missing_error)?;
        let value = #parse_value.ok_or_else(|| #missing_error)?
            .map_err(|#parse_error_binding| #parse_error)?;
        Ok(std::sync::Arc::new(#struct_name(#value)))
    }
}

fn generate_required_secret_constructor(
    struct_name: &syn::Ident,
    secret: &StringTemplateArg,
    env: Option<&StringTemplateArg>,
    inner_type: &syn::Type,
    managed_errors: bool,
) -> proc_macro2::TokenStream {
    let read = generate_secret_read(secret);
    let name = secret.to_static_str_expr();
    let provider = struct_name.to_string();
    let fatal_ident = syn::Ident::new("secret_failure", proc_macro2::Span::mixed_site());
    let fatal = if managed_errors {
        quote! { service_daemon::ProviderError::Fatal }
    } else {
        quote! { |message| service_daemon::__private::ProviderInitFailure::fatal(
            #provider,
            message,
            service_daemon::__private::ProviderInitSourceKind::UserProviderFatal,
        ) }
    };
    let fallback = match env {
        Some(env) => {
            generate_required_env_constructor(struct_name, env, inner_type, managed_errors, true)
        }
        None => quote! {
            let message = if cfg!(windows) {
                format!("Secret provider '{}' requires an `env` source on Windows", #provider)
            } else {
                format!("Required secret '{}' is missing for provider '{}'", #name, #provider)
            };
            Err(#fatal_ident(message))
        },
    };
    let parse_value = generate_env_value_parse(inner_type);
    quote! {
        let #fatal_ident = #fatal;
        if let Some(raw_value) = #read.map_err(|error| #fatal_ident(error.to_string()))? {
            let value = #parse_value
                .ok_or_else(|| #fatal_ident(format!("Required secret '{}' is empty for provider '{}'", #name, #provider)))?
                .map_err(|_| #fatal_ident(format!("Secret '{}' for provider '{}' cannot be parsed", #name, #provider)))?;
            Ok(std::sync::Arc::new(#struct_name(service_daemon::Secret::new(value))))
        } else {
            #fallback
        }
    }
}

/// Generates the constructor for the struct provider.
///
/// Supports automatic injection for:
/// - `Arc<T>` fields -> ready snapshot dependency
/// - `Arc<RwLock<T>>` fields -> ready tracked RwLock dependency
/// - `Arc<Mutex<T>>` fields -> ready tracked Mutex dependency
/// - Other fields -> `Default::default()`
///
/// Uses `decompose_type` from `common` to handle Arc pattern matching consistently.
fn generate_constructor(
    struct_name: &syn::Ident,
    fields: &syn::Fields,
    tuple_info: &Option<TupleStructInfo>,
    provider_args: &ProviderArgs,
    managed_errors: bool,
) -> proc_macro2::TokenStream {
    if let Some(info) = tuple_info
        && requires_value_source(provider_args)
        && let Some(env) = &provider_args.named.env
    {
        return generate_required_env_constructor(
            struct_name,
            env,
            &info.inner_type,
            managed_errors,
            false,
        );
    }

    match fields {
        syn::Fields::Named(named_fields) => {
            let field_inits: Vec<_> = named_fields
                .named
                .iter()
                .map(|field| {
                    let field_name = field.ident.as_ref().expect("Named fields must have idents");
                    let field_type = &field.ty;

                    // Use the shared type decomposition from common.rs
                    let (inner_type, wrapper) = decompose_type(field_type);

                    match wrapper {
                        Some(WrapperKind::ArcRwLock(_, _)) => {
                            if managed_errors {
                                quote! {
                                    #field_name: <#inner_type as service_daemon::__private::ProviderDefinition>::ready_rwlock()
                                        .map_err(|e| service_daemon::ProviderError::Fatal(e.to_string()))?
                                }
                            } else {
                                quote! {
                                    #field_name: <#inner_type as service_daemon::__private::ProviderDefinition>::ready_rwlock()
                                        .map_err(service_daemon::__private::ProviderInitFailure::from)?
                                }
                            }
                        }
                        Some(WrapperKind::ArcMutex(_, _)) => {
                            if managed_errors {
                                quote! {
                                    #field_name: <#inner_type as service_daemon::__private::ProviderDefinition>::ready_mutex()
                                        .map_err(|e| service_daemon::ProviderError::Fatal(e.to_string()))?
                                }
                            } else {
                                quote! {
                                    #field_name: <#inner_type as service_daemon::__private::ProviderDefinition>::ready_mutex()
                                        .map_err(service_daemon::__private::ProviderInitFailure::from)?
                                }
                            }
                        }
                        Some(WrapperKind::Arc(_)) => {
                            if managed_errors {
                                quote! {
                                    #field_name: <#inner_type as service_daemon::__private::ProviderDefinition>::ready_snapshot()
                                        .map_err(|e| service_daemon::ProviderError::Fatal(e.to_string()))?
                                }
                            } else {
                                quote! {
                                    #field_name: <#inner_type as service_daemon::__private::ProviderDefinition>::ready_snapshot()
                                        .map_err(service_daemon::__private::ProviderInitFailure::from)?
                                }
                            }
                        }
                        None => {
                            // For non-Arc fields, use Default.
                            // Use quote_spanned! to direct compile errors to the
                            // field declaration rather than obscure macro output.
                            //
                            // The explicit trait-call style `<Type as Default>::default()`
                            // combined with quote_spanned! produces clear diagnostics
                            // that point directly to the user's field type when Default
                            // is not implemented.
                            let field_span = field_type.span();
                            quote_spanned! { field_span =>
                                #field_name: <#field_type as Default>::default()
                            }
                        }
                    }
                })
                .collect();

            quote! {
                Ok(std::sync::Arc::new(#struct_name {
                    #(#field_inits),*
                }))
            }
        }
        syn::Fields::Unnamed(_) | syn::Fields::Unit => {
            // Tuple struct or unit struct - use Default (sync init is fine here)
            quote! {
                Ok(std::sync::Arc::new(#struct_name::default()))
            }
        }
    }
}

#[cfg(test)]
mod env_tests {
    use super::*;

    #[test]
    fn default_and_required_env_share_conversion() {
        for ty in [
            quote!(bool),
            quote!(std::primitive::bool),
            quote!(String),
            quote!(u16),
            quote!(Alias),
        ] {
            let item: ItemStruct = syn::parse2(quote!(struct Config(#ty);)).unwrap();
            let info = TupleStructInfo::from_fields(&item.fields);
            let inner: syn::Type = syn::parse2(ty).unwrap();
            let parse = generate_env_value_parse(&inner).to_string();
            let args: ProviderArgs =
                syn::parse2(quote!(Default::default(), env = "CONFIG")).unwrap();
            let default = generate_default_impl(&info, &args, &item.ident);
            syn::parse2::<syn::ItemImpl>(default.clone()).unwrap();
            assert!(default.to_string().contains(&parse));

            let required_args: ProviderArgs = syn::parse2(quote!(env = "CONFIG")).unwrap();
            let env = required_args.named.env.as_ref().unwrap();
            for managed in [false, true] {
                let constructor =
                    generate_required_env_constructor(&item.ident, env, &inner, managed, false);
                syn::parse2::<syn::Block>(quote!({ #constructor })).unwrap();
                assert!(constructor.to_string().contains(&parse));
                if managed {
                    assert!(constructor.to_string().contains("ProviderError :: Fatal"));
                } else {
                    assert!(constructor.to_string().contains("EnvironmentMissing"));
                    assert!(constructor.to_string().contains("EnvironmentParse"));
                }
            }
        }
    }

    #[test]
    fn required_env_still_has_no_default_impl() {
        let item: ItemStruct = syn::parse_quote!(
            struct Config(bool);
        );
        let info = TupleStructInfo::from_fields(&item.fields);
        let args: ProviderArgs = syn::parse2(quote!(env = "CONFIG")).unwrap();
        assert!(generate_default_impl(&info, &args, &item.ident).is_empty());
    }
}
