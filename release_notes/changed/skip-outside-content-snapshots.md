gpui: `FrameDamage` skips hashing and storing primitives when a custom pass,
surface or native view forces a full redraw. Resetting damage tracking
also releases the previous frame's snapshot.
