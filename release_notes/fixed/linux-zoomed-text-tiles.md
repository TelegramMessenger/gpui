gpui_platform_linux: Reuse rasterized glyphs while text zooms. Sizes with the
same hinting share their glyphs again, as they do in `CosmicTextSystem`.
