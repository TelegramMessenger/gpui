gpui: Load a failed image again when `RetainAllImageCache::remove`, `clear` or
`ImageSource::remove_asset` drops it, instead of keeping its fallback until
something else redraws the view.
