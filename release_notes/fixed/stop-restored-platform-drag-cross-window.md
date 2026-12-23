gpui: Clear the tracked platform drag session when `App::stop_active_drag` cancels a restored drag from another window, so a delayed `FileDropEvent::Ended` cannot end a later drag.
