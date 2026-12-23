gpui_refineable: Every `#[refineable(...)]` attribute of a struct now applies, so
`#[cfg_attr(feature = "serde", refineable(Serialize))]` works next to another one.
