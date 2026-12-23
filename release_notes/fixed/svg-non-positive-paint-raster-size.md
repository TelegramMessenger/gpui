gpui: Reject non-positive raster dimensions and atlas size limits when
rasterizing SVGs for paint, instead of scaling large negative dimensions down
to a 1x1 raster.
