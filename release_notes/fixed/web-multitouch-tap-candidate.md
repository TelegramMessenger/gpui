gpui_platform_web: Clear the pending touch tap candidate when another touch
starts so the automatic virtual-keyboard check on `pointerup` does not summon
the keyboard during multi-touch gestures.
