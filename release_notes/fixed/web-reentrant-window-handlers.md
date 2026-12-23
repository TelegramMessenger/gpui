gpui_platform_web: Keep window callbacks and input handlers replaced during
their own execution (even if the replacement is later removed) instead of
overwriting or restoring the previous handler.
