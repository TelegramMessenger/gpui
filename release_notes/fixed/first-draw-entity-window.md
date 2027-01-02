gpui: Entities created while a new window draws for the first time now belong
to that window. `App::observe_new` callbacks receive it instead of `None`.
