use proc_macro::TokenStream;
use quote::quote;
use syn::{DeriveInput, parse_macro_input};

use crate::get_simple_attribute_field;

pub(crate) fn derive_app_context(input: TokenStream) -> TokenStream {
    let ast = parse_macro_input!(input as DeriveInput);

    let Some(app_variable) = get_simple_attribute_field(&ast, "app") else {
        return quote! {
            compile_error!("Derive must have an #[app] attribute to detect the &mut App field");
        }
        .into();
    };

    let type_name = &ast.ident;
    let (impl_generics, type_generics, where_clause) = ast.generics.split_for_impl();

    let r#gen = quote! {
        const _: () = {
            trait __GpuiAppContextTarget: ::gpui::AppContext {
                #[inline]
                fn __gpui_app_context_ref(&self) -> &Self {
                    self
                }

                #[inline]
                fn __gpui_app_context_mut(&mut self) -> &mut Self {
                    self
                }
            }

            impl<__C: ::gpui::AppContext + ?Sized> __GpuiAppContextTarget for __C {}

            impl #impl_generics ::gpui::AppContext for #type_name #type_generics
            #where_clause
            {
                fn new<__T: 'static>(
                    &mut self,
                    build_entity: impl FnOnce(&mut ::gpui::Context<'_, __T>) -> __T,
                ) -> ::gpui::Entity<__T> {
                    ::gpui::AppContext::new(
                        self.#app_variable.__gpui_app_context_mut(),
                        build_entity,
                    )
                }

                fn reserve_entity<__T: 'static>(&mut self) -> ::gpui::Reservation<__T> {
                    ::gpui::AppContext::reserve_entity(self.#app_variable.__gpui_app_context_mut())
                }

                fn insert_entity<__T: 'static>(
                    &mut self,
                    reservation: ::gpui::Reservation<__T>,
                    build_entity: impl FnOnce(&mut ::gpui::Context<'_, __T>) -> __T,
                ) -> ::gpui::Entity<__T> {
                    ::gpui::AppContext::insert_entity(
                        self.#app_variable.__gpui_app_context_mut(),
                        reservation,
                        build_entity,
                    )
                }

                fn update_entity<__T, __R>(
                    &mut self,
                    handle: &::gpui::Entity<__T>,
                    update: impl FnOnce(&mut __T, &mut ::gpui::Context<'_, __T>) -> __R,
                ) -> __R
                where
                    __T: 'static,
                {
                    ::gpui::AppContext::update_entity(
                        self.#app_variable.__gpui_app_context_mut(),
                        handle,
                        update,
                    )
                }

                fn as_mut<'__y, '__z, __T>(
                    &'__y mut self,
                    handle: &'__z ::gpui::Entity<__T>,
                ) -> ::gpui::GpuiBorrow<'__y, __T>
                where
                    __T: 'static,
                {
                    ::gpui::AppContext::as_mut(self.#app_variable.__gpui_app_context_mut(), handle)
                }

                fn read_entity<__T, __R>(
                    &self,
                    handle: &::gpui::Entity<__T>,
                    read: impl FnOnce(&__T, &::gpui::App) -> __R,
                ) -> __R
                where
                    __T: 'static,
                {
                    ::gpui::AppContext::read_entity(
                        self.#app_variable.__gpui_app_context_ref(),
                        handle,
                        read,
                    )
                }

                fn update_window<__T, __F>(&mut self, window: ::gpui::AnyWindowHandle, f: __F) -> ::gpui::Result<__T>
                where
                    __F: FnOnce(::gpui::AnyView, &mut ::gpui::Window, &mut ::gpui::App) -> __T,
                {
                    ::gpui::AppContext::update_window(
                        self.#app_variable.__gpui_app_context_mut(),
                        window,
                        f,
                    )
                }

                fn with_window<__R>(
                    &mut self,
                    entity_id: ::gpui::EntityId,
                    f: impl FnOnce(&mut ::gpui::Window, &mut ::gpui::App) -> __R,
                ) -> Option<__R>
                {
                    ::gpui::AppContext::with_window(
                        self.#app_variable.__gpui_app_context_mut(),
                        entity_id,
                        f,
                    )
                }

                fn read_window<__T, __R>(
                    &self,
                    window: &::gpui::WindowHandle<__T>,
                    read: impl FnOnce(::gpui::Entity<__T>, &::gpui::App) -> __R,
                ) -> ::gpui::Result<__R>
                where
                    __T: 'static,
                {
                    ::gpui::AppContext::read_window(
                        self.#app_variable.__gpui_app_context_ref(),
                        window,
                        read,
                    )
                }

                fn background_spawn<__R>(&self, future: impl std::future::Future<Output = __R> + Send + 'static) -> ::gpui::Task<__R>
                where
                    __R: Send + 'static,
                {
                    ::gpui::AppContext::background_spawn(
                        self.#app_variable.__gpui_app_context_ref(),
                        future,
                    )
                }

                fn read_global<__G, __R>(&self, callback: impl FnOnce(&__G, &::gpui::App) -> __R) -> __R
                where
                    __G: ::gpui::Global,
                {
                    ::gpui::AppContext::read_global(
                        self.#app_variable.__gpui_app_context_ref(),
                        callback,
                    )
                }
            }
        };
    };

    r#gen.into()
}
