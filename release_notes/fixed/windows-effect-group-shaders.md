gpui_renderer_d3d11: Don't show a hole, or a group without its mask or opacity,
while shaders of effects that share an `EffectContents::Kept` image are being
compiled. The window keeps its last frame for up to 250 ms, and is then drawn
without effects until they are ready. `Window::prepare_effect_shader` avoids the
wait.
