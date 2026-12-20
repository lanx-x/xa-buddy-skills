//! Compile a skill's inherent methods into the SDK's typed dispatch table.
use proc_macro::TokenStream;
use proc_macro2::TokenStream as Tokens;
use quote::{format_ident, quote};
use std::collections::HashSet;
use syn::{parse_macro_input, Error, FnArg, ImplItem, ItemImpl, LitStr, ReturnType, Type};

#[proc_macro_attribute]
pub fn xa_skill(options: TokenStream, item: TokenStream) -> TokenStream {
    if !options.is_empty() {
        return Error::new(
            proc_macro2::Span::call_site(),
            "#[xa_skill] takes no arguments",
        )
        .to_compile_error()
        .into();
    }
    expand(parse_macro_input!(item as ItemImpl))
        .unwrap_or_else(Error::into_compile_error)
        .into()
}

fn type_name(ty: &Type) -> String {
    if let Type::Path(p) = ty {
        p.path.segments.last().unwrap().ident.to_string()
    } else {
        String::new()
    }
}

fn expand(mut block: ItemImpl) -> syn::Result<Tokens> {
    if block.trait_.is_some() || !block.generics.params.is_empty() {
        return Err(Error::new_spanned(
            block,
            "use #[xa_skill] on a concrete inherent impl",
        ));
    }
    let ty = &block.self_ty;
    let sdk = quote!(::xa_skill_sdk::__private);
    let mut seen = HashSet::new();
    let mut hooks = vec![];
    let mut crons = vec![];
    let mut routes = vec![];
    let mut init = quote!(#ty);
    for item in &mut block.items {
        let ImplItem::Fn(f) = item else { continue };
        let Some(pos) = f.attrs.iter().position(|a| {
            a.path().get_ident().is_some_and(|n| {
                matches!(
                    n.to_string().as_str(),
                    "init"
                        | "on_voice"
                        | "on_event"
                        | "on_media"
                        | "on_audio_session"
                        | "on_cron"
                        | "on_config_change"
                        | "on_shutdown"
                        | "triggers"
                        | "get"
                        | "post"
                        | "put"
                        | "delete"
                        | "patch"
                        | "audio"
                        | "background"
                )
            })
        }) else {
            continue;
        };
        let attr = f.attrs.remove(pos);
        let name = &f.sig.ident;
        let kind = attr.path().get_ident().unwrap().to_string();
        let k = kind.as_str();
        let route = matches!(k, "get" | "post" | "put" | "delete" | "patch" | "audio");
        let label = if route || k == "on_cron" {
            let lit = attr.parse_args::<LitStr>()?;
            let value = lit.value();
            if value.is_empty() || (route && !value.starts_with('/')) {
                return Err(Error::new_spanned(
                    lit,
                    "provide a nonempty cron id or a route starting with /",
                ));
            }
            value
        } else {
            attr.meta.require_path_only()?;
            String::new()
        };
        if !seen.insert((kind.clone(), label.clone())) {
            return Err(Error::new_spanned(attr, "duplicate skill handler"));
        }
        let rec = f.sig.receiver();
        if (k == "init" && rec.is_some())
            || (k != "init"
                && !rec.is_some_and(|r| r.reference.is_some() && r.mutability.is_none()))
        {
            return Err(Error::new_spanned(
                &f.sig,
                "handlers require &self; #[init] takes no receiver",
            ));
        }
        let mut args = vec![];
        let mut params = vec![];
        let mut has_req = false;
        for (i, arg) in f.sig.inputs.iter().enumerate() {
            let FnArg::Typed(arg) = arg else { continue };
            let t = &arg.ty;
            let a = format_ident!("arg_{i}");
            let n = type_name(t);
            if route {
                params.push(quote!(#a:#t));
                args.push(quote!(#a));
            } else if matches!(
                n.as_str(),
                "AudioStore"
                    | "Config"
                    | "ConfigStore"
                    | "Triggers"
                    | "Devices"
                    | "DataDir"
                    | "HttpClient"
            ) {
                args.push(quote!(host.provide::<#t>()?));
            } else if n == "Executor" && k == "background" {
                args.push(quote!(host.executor()));
            } else if n == "MediaSession" && matches!(k, "on_voice" | "on_cron" | "on_event") {
                args.push(quote!(reservation));
            } else if n == "AudioSession" && k == "on_audio_session" {
                args.push(quote!(session));
            } else if matches!(k, "on_voice" | "on_event" | "on_media" | "on_cron")
                && !has_req
                && n != "Executor"
            {
                args.push(quote!(req));
                has_req = true;
            } else {
                return Err(Error::new_spanned(
                    arg,
                    "unsupported dependency for this skill handler",
                ));
            }
        }
        let wait = f.sig.asyncness.map(|_| quote!(.await));
        let fallible = matches!(&f.sig.output,ReturnType::Type(_,t) if type_name(t)=="Result");
        let check = fallible.then(|| quote!(?));
        let call = quote!(self.#name(#(#args),*)#wait #check);
        if route {
            let (router, verb) = if k == "audio" {
                (quote!(audio), format_ident!("get"))
            } else {
                (quote!(api), format_ident!("{}", k))
            };
            let body = quote!(skill.#name(#(#args),*)#wait);
            let response = if fallible {
                quote!(#sdk::api_result(#body))
            } else {
                quote!(#sdk::response(#body))
            };
            routes.push(quote! {
                {
                    let skill=self.clone();
                    #router=#router.route(#label,#sdk::axum::routing::#verb(move |#(#params),*| {
                        let skill=skill.clone();
                        async move { #response }
                    }));
                }
            });
            continue;
        }
        let hook = match k {
            "init" => {
                init = quote!(Self::#name(#(#args),*)#wait #check);
                continue;
            }
            "on_cron" => {
                crons.push(quote!(#label => #sdk::cron_result(#call),));
                continue;
            }
            "on_voice" => {
                quote!(async fn voice(&self,host:&#sdk::Host,req:#sdk::Voice,reservation:#sdk::MediaSession)->#sdk::Result<#sdk::VoiceInvokeResponse>{ #sdk::voice_result(#call) })
            }
            "on_media" => {
                quote!(async fn media(&self,host:&#sdk::Host,req:#sdk::MediaEvent)->#sdk::Result<Option<#sdk::Action>>{Ok(#call)})
            }
            "on_audio_session" => {
                quote!(async fn audio_session(&self,host:&#sdk::Host,session:#sdk::AudioSession)->#sdk::Result<()>{Ok(#call)})
            }
            "on_event" => {
                quote!(async fn event(&self,host:&#sdk::Host,req:#sdk::Event,reservation:#sdk::MediaSession)->#sdk::Result<Vec<#sdk::Action>>{Ok(#call)})
            }
            "on_config_change" => {
                quote!(async fn configure(&self,host:&#sdk::Host)->#sdk::Result<()>{Ok(#call)})
            }
            "on_shutdown" => {
                quote!(async fn shutdown(&self,host:&#sdk::Host)->#sdk::Result<()>{Ok(#call)})
            }
            "background" => {
                quote!(async fn background(&self,host:&#sdk::Host)->#sdk::Result<()>{Ok(#call)})
            }
            "triggers" => {
                quote!(fn triggers(&self,host:&#sdk::Host)->#sdk::Result<Option<#sdk::CoreDynamicTriggersRequest>>{Ok(Some(#call))})
            }
            _ => unreachable!(),
        };
        hooks.push(hook);
    }
    Ok(quote! {
        #block
        #[#sdk::async_trait]
        impl #sdk::Definition for #ty {
            async fn initialize(host:&#sdk::Host)->#sdk::Result<Self>{Ok(#init)}
            #(#hooks)*
            async fn cron(&self,host:&#sdk::Host,req:#sdk::Cron,reservation:#sdk::MediaSession)->#sdk::Result<#sdk::CronInvokeResponse>{
                match req.cron_id.as_str() {
                    #(#crons)*
                    _=>#sdk::unknown_cron(&req.cron_id),
                }
            }
            fn routes(self: ::std::sync::Arc<Self>)->(#sdk::axum::Router,#sdk::axum::Router){
                let mut api=#sdk::axum::Router::new();
                let mut audio=#sdk::axum::Router::new();
                #(#routes)*
                (api,audio)
            }
        }
        fn main() -> #sdk::Result<()> { #sdk::start::<#ty>() }
    })
}
