use crate::tool::definition::{
    build_tool_definition_ir, parse_tool_definition_options, strip_helper_attrs,
};
use crate::tool::helpers::{
    fresh_internal_ident, normalize_sdk_paths_in_item_trait, resolve_generated_sdk_paths,
};
use crate::tool::ir::{OutputChannelIr, ToolDefinitionIr};
use proc_macro::TokenStream;
use proc_macro2::Span;
use quote::{ToTokens, format_ident, quote};
use std::collections::HashSet;
use syn::{FnArg, ItemImpl, ItemTrait, PatType, TraitItem, Type};

pub fn native_tool_definition_impl(
    attrs: TokenStream,
    item: TokenStream,
    native: &syn::Ident,
) -> TokenStream {
    let mut item_trait = syn::parse_macro_input!(item as ItemTrait);
    let options = match parse_tool_definition_options(attrs.into()) {
        Ok(options) => options,
        Err(error) => return error.to_compile_error().into(),
    };
    let canonical = syn::Ident::new("golem_native_tool", Span::call_site());
    let preserved = fresh_internal_ident(
        &item_trait.to_token_stream(),
        "__golem_native_preserved",
        item_trait.ident.span(),
    );
    if native != "crate" {
        normalize_sdk_paths_in_item_trait(&mut item_trait, native, &canonical, &preserved);
    }
    let infrastructure_methods = infrastructure_methods(&item_trait);
    let mut metadata_trait = item_trait.clone();
    let context_ty = match remove_context_parameters(&mut metadata_trait) {
        Ok(context_ty) => context_ty,
        Err(error) => return error.to_compile_error().into(),
    };
    remove_host_result_wrappers(&mut metadata_trait);
    let mut ir = match build_tool_definition_ir(&metadata_trait, options.version) {
        Ok(ir) => ir,
        Err(error) => return error.to_compile_error().into(),
    };
    ir.requires_filesystem = options.requires_filesystem;
    ir.aliases = options.aliases;
    let mut descriptor_ir = ir.clone();
    if let Err(error) = remove_cancellation_parameters(&mut descriptor_ir) {
        return error.to_compile_error().into();
    }
    // Context parameters affect native routing, but not the shared tool metadata.
    for command in &mut descriptor_ir.commands {
        if let Some(subtree) = &mut command.subtree
            && let Some(segment) = subtree.path.segments.last_mut()
        {
            segment.arguments = syn::PathArguments::None;
        }
    }
    let descriptor_canonical = syn::Ident::new("golem_rust", Span::call_site());
    let resolve = |tokens| {
        let tokens = resolve_generated_sdk_paths(tokens, native, &descriptor_canonical, &preserved);
        resolve_generated_sdk_paths(tokens, native, &canonical, &preserved)
    };
    let descriptor = match crate::tool::descriptor::synthesize_descriptor_fn(&descriptor_ir) {
        Ok(tokens) => resolve(tokens),
        Err(error) => return error.to_compile_error().into(),
    };
    let descriptor_ident = crate::tool::descriptor::descriptor_fn_ident(&ir.trait_ident);
    strip_helper_attrs(&mut item_trait);
    require_send_futures(&mut item_trait);
    let invoke = match syn::parse2::<TraitItem>(resolve(synthesize_native_invoke(
        &ir,
        &context_ty,
        &infrastructure_methods,
    ))) {
        Ok(invoke) => invoke,
        Err(error) => return error.to_compile_error().into(),
    };
    let descriptor_method: TraitItem = syn::parse_quote! {
        #[doc(hidden)]
        fn __native_tool_descriptor() -> golem_native_tool::Tool {
            #descriptor_ident(&mut golem_native_tool::agentic::ToolBuildCtx::new())
                .and_then(|descriptor| descriptor.try_to_native_tool())
                .expect("native tool descriptor build failed")
        }
    };
    item_trait.items.push(descriptor_method);
    item_trait.items.push(invoke);
    item_trait.items.push(syn::parse_quote! {
        #[doc(hidden)]
        fn native_tool_implementation_annotation() where Self: Sized;
    });
    resolve(quote! {
        #[allow(async_fn_in_trait)]
        #item_trait
        #descriptor
    })
    .into()
}

fn host_result_inner(ty: &Type) -> Option<Type> {
    let Type::Path(path) = ty else { return None };
    let segment = path.path.segments.last()?;
    if segment.ident != "HostResult" {
        return None;
    }
    let syn::PathArguments::AngleBracketed(arguments) = &segment.arguments else {
        return None;
    };
    arguments.args.iter().find_map(|argument| match argument {
        syn::GenericArgument::Type(ty) => Some(ty.clone()),
        _ => None,
    })
}

fn infrastructure_methods(item: &ItemTrait) -> HashSet<String> {
    item.items
        .iter()
        .filter_map(|item| {
            let TraitItem::Fn(method) = item else {
                return None;
            };
            let syn::ReturnType::Type(_, ty) = &method.sig.output else {
                return None;
            };
            host_result_inner(ty).map(|_| method.sig.ident.to_string())
        })
        .collect()
}

fn remove_host_result_wrappers(item: &mut ItemTrait) {
    for item in &mut item.items {
        let TraitItem::Fn(method) = item else {
            continue;
        };
        let syn::ReturnType::Type(_, ty) = &mut method.sig.output else {
            continue;
        };
        if let Some(inner) = host_result_inner(ty) {
            **ty = inner;
        }
    }
}

fn require_send_futures(item: &mut ItemTrait) {
    for trait_item in &mut item.items {
        let TraitItem::Fn(method) = trait_item else {
            continue;
        };
        if method.sig.asyncness.take().is_some() {
            let output = match &method.sig.output {
                syn::ReturnType::Default => syn::parse_quote! { () },
                syn::ReturnType::Type(_, output) => output.as_ref().clone(),
            };
            method.sig.output = syn::parse_quote! {
                -> impl ::std::future::Future<Output = #output> + Send
            };
        }
    }
}

fn remove_context_parameters(item: &mut ItemTrait) -> syn::Result<Type> {
    let mut context_ty = None;
    for trait_item in &mut item.items {
        let TraitItem::Fn(method) = trait_item else {
            continue;
        };
        let Some(FnArg::Typed(first)) = method.sig.inputs.iter().nth(1) else {
            return Err(syn::Error::new_spanned(
                &method.sig,
                "native tool handlers must take `&self` followed by `&mut NativeToolContext`",
            ));
        };
        if !is_context(first) {
            return Err(syn::Error::new_spanned(
                first,
                "the first native tool handler parameter after `&self` must be `&mut NativeToolContext`",
            ));
        }
        let Type::Reference(reference) = first.ty.as_ref() else {
            unreachable!()
        };
        let ty = reference.elem.as_ref().clone();
        if let Some(existing) = &context_ty {
            if existing != &ty {
                return Err(syn::Error::new_spanned(
                    first,
                    "all native tool handlers must use the same context type",
                ));
            }
        } else {
            context_ty = Some(ty);
        }
        method.sig.inputs = method
            .sig
            .inputs
            .clone()
            .into_iter()
            .enumerate()
            .filter_map(|(index, input)| (index != 1).then_some(input))
            .collect();
    }
    context_ty.ok_or_else(|| {
        syn::Error::new_spanned(item, "a native tool must declare at least one handler")
    })
}

fn is_context(arg: &PatType) -> bool {
    let Type::Reference(reference) = arg.ty.as_ref() else {
        return false;
    };
    reference.mutability.is_some()
}

fn terminal_type_is(ty: &Type, expected: &str) -> bool {
    matches!(ty, Type::Path(path) if path.path.segments.last().is_some_and(|segment| segment.ident == expected))
}

fn optional_type_is(ty: &Type, expected: &str) -> bool {
    let Type::Path(path) = ty else { return false };
    let Some(segment) = path.path.segments.last() else {
        return false;
    };
    let syn::PathArguments::AngleBracketed(arguments) = &segment.arguments else {
        return false;
    };
    segment.ident == "Option" && arguments.args.iter().any(|argument| matches!(argument, syn::GenericArgument::Type(inner) if terminal_type_is(inner, expected)))
}

fn is_caller(ty: &Type) -> bool {
    let Type::Path(path) = ty else { return false };
    let segments = path
        .path
        .segments
        .iter()
        .map(|segment| segment.ident.to_string())
        .collect::<Vec<_>>();
    matches!(segments.as_slice(), [sdk, caller] if (sdk == "golem_native_tool" || sdk == "crate") && caller == "Caller")
}
fn is_cancellation(ty: &Type) -> bool {
    terminal_type_is(ty, "NativeToolCancellation")
        || terminal_type_is(ty, "NativeFunctionCancellation")
}

fn remove_cancellation_parameters(ir: &mut ToolDefinitionIr) -> syn::Result<()> {
    for command in &mut ir.commands {
        let cancellation_params = command
            .params
            .iter()
            .filter(|param| is_cancellation(&param.ty))
            .map(|param| param.ident.to_string())
            .collect::<HashSet<_>>();
        if cancellation_params.is_empty() {
            continue;
        }
        if let Some(arg) = command
            .args
            .iter()
            .find(|arg| cancellation_params.contains(&arg.param.to_string()))
        {
            return Err(syn::Error::new_spanned(
                &arg.param,
                "auto-injected NativeToolCancellation parameters cannot have #[arg] attributes because they are not part of the tool input schema",
            ));
        }
        command
            .params
            .retain(|param| !cancellation_params.contains(&param.ident.to_string()));
    }
    Ok(())
}

fn is_stdin(ty: &Type) -> bool {
    terminal_type_is(ty, "NativeToolStdin") || terminal_type_is(ty, "NativeFunctionStdin")
}
fn is_optional_stdin(ty: &Type) -> bool {
    optional_type_is(ty, "NativeToolStdin") || optional_type_is(ty, "NativeFunctionStdin")
}
fn is_stdout(ty: &Type) -> bool {
    terminal_type_is(ty, "NativeToolOutput") || terminal_type_is(ty, "NativeFunctionOutput")
}
fn is_optional_stdout(ty: &Type) -> bool {
    optional_type_is(ty, "NativeToolOutput") || optional_type_is(ty, "NativeFunctionOutput")
}

fn synthesize_native_invoke(
    ir: &ToolDefinitionIr,
    context_ty: &Type,
    infrastructure_methods: &HashSet<String>,
) -> proc_macro2::TokenStream {
    let tool_name = crate::tool::helpers::to_kebab_case(&ir.trait_ident.to_string());
    let arms = ir.commands.iter().map(|command| {
        let method = &command.method_ident;
        let infrastructure_result = infrastructure_methods.contains(&method.to_string());
        let name = crate::tool::helpers::to_kebab_case(&method.to_string());
        let command_name = command.name_override.clone().unwrap_or(name.clone());
        let aliases = &command.aliases;
        let path_match = if name == tool_name {
            quote! { __invocation.command_path.is_empty() }
        } else {
            quote! {
                __invocation.command_path.as_slice() == [#command_name]
                    #( || __invocation.command_path.as_slice() == [#aliases] )*
            }
        };
        let output_channel = |param: &crate::tool::ir::ParamIr| {
            command
                .args
                .iter()
                .find(|arg| arg.param == param.ident)
                .and_then(|arg| arg.output_channel)
                .unwrap_or(OutputChannelIr::Stdout)
        };
        let decode = command.params.iter().map(|param| {
            let ident = &param.ident;
            let ty = &param.ty;
            let field = super::definition::canonical_param_name(ir, command, param, &tool_name);
            if is_caller(ty) {
                quote! { let #ident = __invocation.caller.clone(); }
            } else if is_cancellation(ty) {
                quote! { let #ident = __invocation.cancellation.clone(); }
            } else if is_stdin(ty) {
                quote! { let #ident = match __invocation.stdin.take() { Some(value) => value, None => return Ok(Err(golem_native_tool::NativeToolRpcError::InvalidInput("tool invocation did not contain declared stdin stream".to_string()))) }; }
            } else if is_optional_stdin(ty) {
                quote! { let #ident = __invocation.stdin.take(); }
            } else if is_stdout(ty) {
                match output_channel(param) {
                    OutputChannelIr::Stdout => quote! { let #ident = match __invocation.stdout.take() { Some(value) => value, None => return Ok(Err(golem_native_tool::NativeToolRpcError::InvalidInput("tool invocation did not contain declared stdout stream".to_string()))) }; },
                    OutputChannelIr::Stderr => quote! { let #ident = match __invocation.stderr.take() { Some(value) => value, None => return Ok(Err(golem_native_tool::NativeToolRpcError::InvalidInput("tool invocation did not contain declared stderr stream".to_string()))) }; },
                }
            } else if is_optional_stdout(ty) {
                match output_channel(param) {
                    OutputChannelIr::Stdout => quote! { let #ident = __invocation.stdout.take(); },
                    OutputChannelIr::Stderr => quote! { let #ident = __invocation.stderr.take(); },
                }
            } else { quote! {
                let #ident = {
                    let __index = match __fields.iter().position(|value| value.name == #field) { Some(index) => index, None => return Ok(Err(golem_native_tool::NativeToolRpcError::InvalidInput(format!("missing canonical tool input field `{}`", #field)))) };
                    let __field = __fields.remove(__index);
                    match <#ty as golem_native_tool::FromSchema>::from_value(&__field.value) { Ok(value) => value, Err(error) => return Ok(Err(golem_native_tool::NativeToolRpcError::InvalidInput(error.to_string()))) }
                };
            } }
        });
        let args = command.params.iter().map(|param| &param.ident);
        let raw_call = if command.is_async { quote! { self.#method(__context, #(#args),*).await } } else { quote! { self.#method(__context, #(#args),*) } };
        let call = if infrastructure_result { quote! { (#raw_call)? } } else { raw_call };
        if let Some(subtree) = &command.subtree {
            let child_trait = &subtree.path;
            let child_ty = match &command.output {
                syn::ReturnType::Type(_, ty) => ty.as_ref(),
                syn::ReturnType::Default => unreachable!(),
            };
            return quote! {
                if #path_match || __invocation.command_path.first().is_some_and(|__part| __part == #command_name #( || __part == #aliases )*) {
                    #(#decode)*
                    let __child: #child_ty = #call;
                    if !__invocation.command_path.is_empty() {
                        __invocation.command_path.remove(0);
                    }
                    let __child_tool = <#child_ty as #child_trait>::__native_tool_descriptor();
                    let __child_index = match __child_tool.command_index_by_path(&__invocation.command_path) {
                        Some(index) => index,
                        None => return Ok(Err(golem_native_tool::NativeToolRpcError::InvalidCommandPath(__invocation.command_path.clone()))),
                    };
                    let __child_model = match __child_tool.canonical_input_model(__child_index) {
                        Ok(model) => model,
                        Err(error) => return Ok(Err(golem_native_tool::NativeToolRpcError::InvalidInput(error.to_string()))),
                    };
                    let __child_values = match __child_model.fields.iter().map(|field| {
                            __all_fields.iter()
                                .find(|value| value.name == field.name || value.aliases.iter().any(|alias| alias == &field.name))
                                .map(|value| value.value.clone())
                                .ok_or_else(|| golem_native_tool::NativeToolRpcError::InvalidInput(format!("missing canonical tool input field `{}`", field.name)))
                        }).collect::<::std::result::Result<::std::vec::Vec<_>, _>>() {
                        Ok(values) => values,
                        Err(error) => return Ok(Err(error)),
                    };
                    __invocation.input = golem_native_tool::TypedSchemaValue::new(
                        __child_model.record_schema,
                        golem_native_tool::SchemaValue::Record { fields: __child_values },
                    );
                    return <#child_ty as #child_trait>::__native_tool_invoke(&__child, __context, __invocation).await;
                }
            };
        }
        let (ok, err) = super::definition::split_result(&command.output);
        let encode = if err.is_some() {
            let call = quote! {
                {
                    let __result = #call;
                    use golem_native_tool::CancelledResult as _;
                    if (&&golem_native_tool::CancelProbe(&__result)).reports_cancellation() {
                        return Ok(Err(golem_native_tool::NativeToolRpcError::Cancelled));
                    }
                    __result
                }
            };
            if ok.is_some() {
                quote! { match #call { Ok(value) => golem_native_tool::encode_result(&value).map(|value| golem_native_tool::NativeToolStructuredResult { result: Some(value) }), Err(error) => match golem_native_tool::agentic::ToolErrorSchema::to_error_payload_value(&error) { Ok((name, payload)) => Err(golem_native_tool::NativeToolRpcError::Custom { name, payload }), Err(error) => Err(golem_native_tool::NativeToolRpcError::InvalidResult(error)) } } }
            } else {
                quote! { match #call { Ok(()) => Ok(golem_native_tool::NativeToolStructuredResult { result: None }), Err(error) => match golem_native_tool::agentic::ToolErrorSchema::to_error_payload_value(&error) { Ok((name, payload)) => Err(golem_native_tool::NativeToolRpcError::Custom { name, payload }), Err(error) => Err(golem_native_tool::NativeToolRpcError::InvalidResult(error)) } } }
            }
        } else if ok.is_some() {
            quote! { golem_native_tool::encode_result(&#call).map(|value| golem_native_tool::NativeToolStructuredResult { result: Some(value) }) }
        } else {
            quote! { #call; Ok(golem_native_tool::NativeToolStructuredResult { result: None }) }
        };
        quote! {
            if #path_match {
                #(#decode)*
                let __result: golem_native_tool::NativeToolRpcResult = { #encode };
                return Ok(__result);
            }
        }
    });
    quote! {
        #[doc(hidden)]
        fn __native_tool_invoke<'a>(
            &'a self,
            __context: &'a mut #context_ty,
            mut __invocation: golem_native_tool::NativeToolInvocation<#context_ty>,
        ) -> golem_native_tool::NativeToolFuture<'a, golem_native_tool::HostError>
        where Self: Sync + 'a
        {
            ::std::boxed::Box::pin(async move {
                let __tool = Self::__native_tool_descriptor();
                let __command_index = match __tool.command_index_by_path(&__invocation.command_path) {
                    Some(index) => index,
                    None => return Ok(Err(golem_native_tool::NativeToolRpcError::InvalidCommandPath(__invocation.command_path.clone()))),
                };
                let (_, __input_value) = __invocation.input.clone().into_parts();
                let mut __fields = __tool.decode_canonical_input_record(__command_index, __input_value)
                    .map_err(|error| golem_native_tool::NativeToolRpcError::InvalidInput(error.to_string()));
                let mut __fields = match __fields { Ok(fields) => fields, Err(error) => return Ok(Err(error)) };
                let __all_fields = __fields.clone();
                #(#arms)*
                Ok(Err(golem_native_tool::NativeToolRpcError::InvalidCommandPath(__invocation.command_path)))
            })
        }
    }
}

pub fn native_tool_implementation_impl(
    _attrs: TokenStream,
    item: TokenStream,
    native: &syn::Ident,
    function_invoker: bool,
) -> TokenStream {
    let mut item_impl = syn::parse_macro_input!(item as ItemImpl);
    let Some((_, trait_path, _)) = &item_impl.trait_ else {
        return syn::Error::new_spanned(
            &item_impl.self_ty,
            "#[tool_implementation] must be applied to a trait implementation",
        )
        .to_compile_error()
        .into();
    };
    let self_ty = item_impl.self_ty.clone();
    let context_ty = item_impl.items.iter().find_map(|item| {
        let syn::ImplItem::Fn(method) = item else {
            return None;
        };
        let FnArg::Typed(first) = method.sig.inputs.iter().nth(1)? else {
            return None;
        };
        let Type::Reference(reference) = first.ty.as_ref() else {
            return None;
        };
        Some(reference.elem.as_ref().clone())
    });
    let Some(context_ty) = context_ty else {
        return syn::Error::new_spanned(
            &item_impl.self_ty,
            "native tool implementation has no handler context type",
        )
        .to_compile_error()
        .into();
    };
    item_impl.items.push(
        syn::parse_quote! { fn native_tool_implementation_annotation() where Self: Sized {} },
    );
    let identity = format!(
        "{}_{}",
        self_ty.to_token_stream(),
        trait_path.to_token_stream()
    );
    let identity = identity
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .collect::<String>();
    let wrapper = format_ident!("__GolemNativeToolInvoker{identity}");
    let canonical = syn::Ident::new("golem_native_tool", Span::call_site());
    // Only the function spelling adds this inherent method, so an existing tool implementation
    // keeps compiling next to a user method of the same name in another impl block.
    let function_invoker = function_invoker.then(|| {
        let name = fresh_internal_ident(
            &item_impl.to_token_stream(),
            "native_function_invoker",
            Span::call_site(),
        );
        quote! {
            pub fn #name(self) -> impl golem_native_tool::NativeToolInvoker<#context_ty, golem_native_tool::HostError> {
                self.native_tool_invoker()
            }
        }
    });
    let generics = &item_impl.generics;
    let (impl_generics, ty_generics, where_clause) = generics.split_for_impl();
    let generated = quote! {
        #item_impl
        pub struct #wrapper #impl_generics (pub #self_ty) #where_clause;
        impl #impl_generics #wrapper #ty_generics #where_clause {
            pub fn new(implementation: #self_ty) -> Self { Self(implementation) }
        }
        impl #impl_generics golem_native_tool::NativeToolInvoker<#context_ty, golem_native_tool::HostError> for #wrapper #ty_generics #where_clause {
            fn metadata(&self) -> golem_native_tool::Tool { <#self_ty as #trait_path>::__native_tool_descriptor() }
            fn invoke<'a>(&'a self, context: &'a mut #context_ty, invocation: golem_native_tool::NativeToolInvocation<#context_ty>) -> golem_native_tool::NativeToolFuture<'a, golem_native_tool::HostError> {
                <#self_ty as #trait_path>::__native_tool_invoke(&self.0, context, invocation)
            }
        }
        impl #impl_generics #self_ty #where_clause {
            pub fn native_tool_invoker(self) -> impl golem_native_tool::NativeToolInvoker<#context_ty, golem_native_tool::HostError> {
                #wrapper::new(self)
            }
            #function_invoker
        }
    };
    resolve_generated_sdk_paths(
        generated,
        native,
        &canonical,
        &format_ident!("__unused_native_marker"),
    )
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool::definition::build_tool_definition_ir;
    use test_r::test;

    fn ir(item: ItemTrait) -> ToolDefinitionIr {
        build_tool_definition_ir(&item, None).unwrap()
    }

    #[test]
    fn cancellation_is_removed_from_leaf_and_subtree_descriptor_commands() {
        let mut ir = ir(syn::parse_quote! {
            trait Native {
                fn run(&self, value: String, cancellation: NativeToolCancellation);

                #[command(subtree = Child)]
                fn child(&self, cancellation: golem_native_tool::NativeToolCancellation) -> ChildImpl;
            }
        });

        remove_cancellation_parameters(&mut ir).unwrap();

        assert_eq!(ir.commands[0].params.len(), 1);
        assert_eq!(ir.commands[0].params[0].ident, "value");
        assert!(ir.commands[1].params.is_empty());
    }

    #[test]
    fn cancellation_rejects_arg_annotations_in_native_tools() {
        let mut ir = ir(syn::parse_quote! {
            trait Native {
                #[arg(cancellation = "option")]
                fn run(&self, cancellation: NativeToolCancellation);
            }
        });

        let error = remove_cancellation_parameters(&mut ir).unwrap_err();
        assert!(error.to_string().contains(
            "auto-injected NativeToolCancellation parameters cannot have #[arg] attributes"
        ));
    }
}
