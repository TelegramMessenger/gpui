gpui_refineable: Fields spelled `std::option::Option<T>` or
`core::option::Option<T>` now produce the same `Option<T>` refinement as
`Option<T>`. Replace `Some(Some(value))` with `Some(value)` in patches.
If you use `Some(None)` to clear a field, declare it using a type alias
such as `type Nullable<T> = Option<T>` to retain the extra layer.
