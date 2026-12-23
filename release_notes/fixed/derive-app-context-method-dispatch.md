gpui_macros: Dispatch `#[derive(AppContext)]` methods through `::gpui::AppContext`
instead of unqualified dot calls so contexts wrapping `AsyncWindowContext` or
scopes with conflicting trait methods compile.
