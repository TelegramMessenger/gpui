gpui: Shrink alternating root and actively reused child `FrameRecord` buffers,
`record_pool`, transaction scratch vectors, and `FreedRecords` buffers after 64
consecutive frames of low usage.
