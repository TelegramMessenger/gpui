gpui, gpui_renderer_cpu: Without a GPU, redraw only the changed parts of a
window when more than eight places change at once, such as a dozen animated
stickers, and skip the text around them faster.
