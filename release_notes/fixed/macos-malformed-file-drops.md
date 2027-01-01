gpui_platform_macos: Check the types in the file list when files are dragged into
a window, instead of assuming an array of strings. Drags without any file paths
are now refused.
