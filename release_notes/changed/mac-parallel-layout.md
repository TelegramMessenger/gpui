gpui_platform_apple: Let several threads lay out text at once. `PlatformTextSystem::layout_line` no longer keeps other threads
from the fonts while Core Text sets a line or shapes a styled ASCII run.
