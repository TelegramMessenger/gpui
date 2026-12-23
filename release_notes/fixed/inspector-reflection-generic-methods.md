gpui_macros: Let traits with `#[derive_inspector_reflection]` have methods with
type or const parameters. The generated code called them without arguments and
didn't compile. Such methods are now left out of the reflected methods.
