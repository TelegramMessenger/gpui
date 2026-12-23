gpui_platform_web: Draw the window again after the browser took its WebGPU
device or WebGL2 context away, for example because its GPU process restarted,
instead of leaving the page blank until it's reloaded.
