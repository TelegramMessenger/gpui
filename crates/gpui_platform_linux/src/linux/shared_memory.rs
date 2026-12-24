use std::{
    fs::File,
    io,
    os::fd::{FromRawFd as _, OwnedFd},
};

use memmap2::MmapMut;

/// Pixels that a display server can read.
pub(crate) struct SharedMemory(MmapMut);

impl SharedMemory {
    /// Allocates `pixels` zeroed pixels. The server maps them through the returned descriptor,
    /// which isn't needed for anything else.
    pub(crate) fn new(pixels: usize) -> io::Result<(Self, OwnedFd)> {
        // SAFETY: the name is a C string, and the result is checked below.
        let descriptor = unsafe { libc::memfd_create(c"gpui-frame".as_ptr(), libc::MFD_CLOEXEC) };
        if descriptor == -1 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the call above just opened this descriptor, so nothing else owns it.
        let file = unsafe { File::from_raw_fd(descriptor) };
        file.set_len((pixels * size_of::<u32>()) as u64)?;
        // SAFETY: nothing else writes to the file or shrinks it. Only the display server gets
        // the descriptor, to read from it.
        let memory = unsafe { MmapMut::map_mut(&file)? };
        Ok((Self(memory), file.into()))
    }

    #[cfg(feature = "wayland")]
    pub(crate) fn read_pixels(&self) -> &[u32] {
        bytemuck::cast_slice(&self.0)
    }

    pub(crate) fn pixels(&mut self) -> &mut [u32] {
        bytemuck::cast_slice_mut(&mut self.0)
    }
}
