gpui_macros: Leave `r#` out of the names of actions whose namespace is a Rust keyword, so
`actions!(r#match, [Next])` declares `match::Next`.
