gpui: Refresh cached inspector element renderers when `App::register_inspector_element` replaces
a registration, and preserve reentrant calls to `App::register_inspector_element` and
`App::set_inspector_renderer` made while rendering the inspector.
