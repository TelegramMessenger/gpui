gpui: The image loader passes embedded bytes from `AssetSource` directly to the
decoder, saving one allocation and a full copy of the encoded image.
