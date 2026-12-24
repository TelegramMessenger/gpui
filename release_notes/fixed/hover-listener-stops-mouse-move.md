gpui: Let other elements see a mouse move when an `on_hover` listener calls
`cx.stop_propagation` as the pointer leaves, so that the next element under the pointer starts its
hover at once. This includes `InteractiveText::on_hover`.
