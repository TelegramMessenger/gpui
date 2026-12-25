gpui: Show the first frame of a long GIF or WebP animation without decoding the
others, and decode those in the background while they play. An animation whose
frames take more than 20 MiB together no longer keeps all of them in memory.
