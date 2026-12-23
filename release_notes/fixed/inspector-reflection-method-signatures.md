gpui_macros: Exclude `async`, `unsafe`, and non-`Self` typed-receiver methods
from `#[derive_inspector_reflection]`, while keeping `self`, `mut self`, and
`self: Self`. Previously, `async fn(self) -> Self` methods panicked at runtime
when invoked through reflection, and `unsafe` or arbitrary-receiver methods
such as `self: &mut Self`, `self: Arc<Self>`, and `self: Pin<&mut Self>` failed
to compile.
