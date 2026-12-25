use proc_macro::TokenStream;
use quote::quote;
use syn::{DeriveInput, parse_macro_input, parse_quote};

pub(crate) fn derive_into_element(input: TokenStream) -> TokenStream {
    let mut ast = parse_macro_input!(input as DeriveInput);
    let type_name = &ast.ident;
    if !ast.generics.params.is_empty() {
        ast.generics
            .make_where_clause()
            .predicates
            .push(parse_quote!(Self: ::gpui::View));
    }
    let (impl_generics, type_generics, where_clause) = ast.generics.split_for_impl();

    let r#gen = quote! {
        impl #impl_generics ::gpui::IntoElement for #type_name #type_generics
        #where_clause
        {
            type Element = ::gpui::ViewElement<Self>;

            #[track_caller]
            fn into_element(self) -> Self::Element {
                ::gpui::ViewElement::new(self)
            }

            #[track_caller]
            #[inline(never)]
            fn into_any_element(self) -> ::gpui::AnyElement {
                ::gpui::Element::into_any(::gpui::IntoElement::into_element(self))
            }
        }
    };

    r#gen.into()
}
