gpui_refineable: `#[derive(Refineable)]` now compiles for structs with no
remaining named fields, such as when all fields are disabled by `#[cfg]`,
returning `true` from `IsEmpty::is_empty`.
