gpui: Normalize `image/x-png`, `image/x-tiff`, `image/x-ico`, and `image/icon`
MIME aliases to their canonical `ImageFormat` so clipboard preference ranking
and `DefaultImageDecoder` recognize them.
