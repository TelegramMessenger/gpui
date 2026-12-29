gpui: Reuse a cached view while accessibility is active when drawing it gave the
accessibility tree no node, focus registration or action listener and deferred
nothing. A window whose cached views hold no accessibility nodes no longer
draws all of them in every frame once a screen reader is running.
