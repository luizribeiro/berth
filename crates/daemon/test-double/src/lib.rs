//! Production services must implement every required operation. A test double can
//! leave fallible requests it never handles to answer NotImplemented.

use proc_macro::TokenStream;
use quote::quote;
use syn::{FnArg, Ident, ItemTrait, ReturnType, TraitItem, Type, parse_macro_input, parse_quote};

#[proc_macro_attribute]
pub fn double(name: TokenStream, item: TokenStream) -> TokenStream {
    let name = parse_macro_input!(name as Ident);
    let service = parse_macro_input!(item as ItemTrait);
    let original = &service.ident;
    let mut methods = service.items.clone();
    let mut forwards = Vec::new();
    for item in &mut methods {
        let TraitItem::Fn(method) = item else {
            return syn::Error::new_spanned(item, "expected a service method")
                .into_compile_error()
                .into();
        };
        let sig = &method.sig;
        let id = &sig.ident;
        let args = sig.inputs.iter().filter_map(|arg| match arg {
            FnArg::Receiver(_) => None,
            FnArg::Typed(arg) => Some(&arg.pat),
        });
        let wait = sig.asyncness.map(|_| quote!(.await));
        forwards.push(quote! {
            #sig {
                <Self as #name>::#id(self, #(#args),*) #wait
            }
        });

        if method.default.is_none()
            && sig.asyncness.is_some()
            && let ReturnType::Type(_, ty) = &sig.output
            && let Type::Path(ty) = &**ty
            && ty.path.segments.last().is_some_and(|s| s.ident == "Result")
        {
            method.default = Some(parse_quote!({
                Err(Problem::not_implemented(Self::UNSUPPORTED))
            }));
            method.semi_token = None;
        }
    }
    quote! {
        #service

        #[allow(unused_variables)]
        #[async_trait]
        pub trait #name: Send + Sync {
            const UNSUPPORTED: &'static str = "this fake";
            #(#methods)*
        }

        #[async_trait]
        impl<T: #name> #original for T {
            #(#forwards)*
        }
    }
    .into()
}
