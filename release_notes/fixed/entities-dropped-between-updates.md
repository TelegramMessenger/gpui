gpui: Release an entity soon after a task drops its last handle. Its release observers used to wait for the next app update, such as the next input event.
