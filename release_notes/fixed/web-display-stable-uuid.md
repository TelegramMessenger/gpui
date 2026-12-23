gpui_platform_web: Derive a deterministic UUID for `WebDisplay` instead of
generating a random v4 UUID on each construction, so display UUIDs stay
consistent across `WebPlatform`, `WebWindow`, and page reloads.
