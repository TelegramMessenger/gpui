use proc_macro::TokenStream;
use quote::quote;
use syn::{DeriveInput, parse_macro_input, parse_quote};

pub(crate) fn derive_render(input: TokenStream) -> TokenStream {
    let mut ast = parse_macro_input!(input as DeriveInput);
    let type_name = &ast.ident;

    let bound = if ast.generics.type_params().next().is_some() {
        Some(parse_quote!(Self: 'static + ::core::marker::Sized))
    } else if ast.generics.lifetimes().next().is_some() {
        Some(parse_quote!(Self: 'static))
    } else {
        None
    };
    if let Some(bound) = bound {
        ast.generics.make_where_clause().predicates.push(bound);
    }

    let (impl_generics, type_generics, where_clause) = ast.generics.split_for_impl();

    let r#gen = quote! {
        impl #impl_generics ::gpui::Render for #type_name #type_generics
        #where_clause
        {
            fn render(&mut self, _window: &mut ::gpui::Window, _cx: &mut ::gpui::Context<Self>) -> impl ::gpui::Element {
                ::gpui::Empty
            }
        }
    };

    r#gen.into()
}
