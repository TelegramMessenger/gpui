gpui_macros: Let traits with `#[derive_inspector_reflection]` have methods with
raw identifiers, such as `r#move`. The macro panicked on them. The inspector
finds them by the name without `r#`.
