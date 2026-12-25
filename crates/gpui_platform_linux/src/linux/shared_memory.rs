use std::{
    fs::File,
    io,
    ops::Range,
    os::fd::{FromRawFd as _, OwnedFd},
};

use memmap2::MmapMut;
#[cfg(target_os = "linux")]
use memmap2::UncheckedAdvice;

/// The largest size of a memory page on the processors that Linux runs on.
const MAX_PAGE_SIZE: usize = 64 * 1024;

/// Pixels that a display server can read.
pub(crate) struct SharedMemory {
    memory: MmapMut,
    /// How many of the bytes are in use.
    length: usize,
    /// How many of the bytes may take up memory. The ones behind them never did or were released.
    allocated: usize,
}

impl SharedMemory {
    /// Allocates `pixels` zeroed pixels and room for half as many more, which takes up no memory
    /// until it is used. The server maps them through the returned descriptor, which isn't needed
    /// for anything else.
    pub(crate) fn new(pixels: usize) -> io::Result<(Self, OwnedFd)> {
        let capacity = pixels
            .checked_add(pixels / 2)
            .and_then(|pixels| pixels.checked_mul(size_of::<u32>()))
            .ok_or(io::ErrorKind::InvalidInput)?;
        let length = pixels * size_of::<u32>();
        // SAFETY: the name is a C string, and the result is checked below.
        let descriptor = unsafe { libc::memfd_create(c"gpui-frame".as_ptr(), libc::MFD_CLOEXEC) };
        if descriptor == -1 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the call above just opened this descriptor, so nothing else owns it.
        let file = unsafe { File::from_raw_fd(descriptor) };
        file.set_len(capacity as u64)?;
        // SAFETY: nothing else writes to the file or shrinks it. Only the display server gets
        // the descriptor, to read from it.
        let memory = unsafe { MmapMut::map_mut(&file)? };
        let memory = Self {
            memory,
            length,
            allocated: length,
        };
        Ok((memory, file.into()))
    }

    /// Changes how many pixels are in use and gives the memory of the others back to the system.
    /// The server must not be reading any of them. Their contents are arbitrary afterwards.
    ///
    /// Returns `false` if that needs new memory.
    pub(crate) fn resize(&mut self, pixels: usize) -> bool {
        let Some(length) = pixels
            .checked_mul(size_of::<u32>())
            .filter(|length| *length <= self.memory.len())
        else {
            return false;
        };
        let unused = length.next_multiple_of(MAX_PAGE_SIZE)..self.allocated;
        if !unused.is_empty() {
            let start = unused.start;
            if !self.release(unused) {
                return false;
            }
            self.allocated = start;
        }
        self.length = length;
        self.allocated = self.allocated.max(length);
        true
    }

    #[cfg(target_os = "linux")]
    fn release(&mut self, bytes: Range<usize>) -> bool {
        // SAFETY: the pages stay mapped here and in the server, and read as zeros from now on.
        // Nothing borrows them, because this has the only reference to the memory.
        unsafe {
            self.memory
                .unchecked_advise_range(UncheckedAdvice::Remove, bytes.start, bytes.len())
        }
        .is_ok()
    }

    #[cfg(not(target_os = "linux"))]
    fn release(&mut self, _bytes: Range<usize>) -> bool {
        false
    }

    /// The size of the memory that the server maps, in bytes.
    #[cfg(any(test, feature = "wayland"))]
    pub(crate) fn capacity(&self) -> usize {
        self.memory.len()
    }

    #[cfg(feature = "wayland")]
    pub(crate) fn read_pixels(&self) -> &[u32] {
        bytemuck::cast_slice(&self.memory[..self.length])
    }

    pub(crate) fn pixels(&mut self) -> &mut [u32] {
        bytemuck::cast_slice_mut(&mut self.memory[..self.length])
    }
}

/// Whether [`SharedMemory::resize`] can give memory back. Elsewhere, much smaller frames get new
/// memory.
#[cfg(test)]
pub(crate) const GIVES_MEMORY_BACK: bool = cfg!(target_os = "linux");

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt as _;

    #[test]
    fn unused_pixels_take_up_no_memory() {
        const PIXELS: usize = 1024 * 1024;
        let (mut memory, descriptor) = SharedMemory::new(PIXELS).unwrap();
        let file = File::from(descriptor);
        let allocated = || file.metadata().unwrap().blocks() as usize * 512;
        let size = file.metadata().unwrap().len();
        assert_eq!(size as usize, memory.capacity());
        if GIVES_MEMORY_BACK {
            assert_eq!(allocated(), 0);
        }
        memory.pixels().fill(7);

        // Growing again must not hide the memory from the next time that it shrinks.
        for pixels in [PIXELS - 1, PIXELS / 2 + 5, 100, PIXELS, 100] {
            let length = memory.pixels().len();
            let blocks = |pixels: usize| (pixels * 4).div_ceil(MAX_PAGE_SIZE);
            if !GIVES_MEMORY_BACK && blocks(pixels) < blocks(length) {
                assert!(!memory.resize(pixels));
                assert_eq!(memory.pixels().len(), length);
                continue;
            }
            assert!(memory.resize(pixels));
            assert_eq!(memory.pixels().len(), pixels);
            let kept = length.min(pixels);
            assert!(memory.pixels()[..kept].iter().all(|pixel| *pixel == 7));
            memory.pixels().fill(7);
            if GIVES_MEMORY_BACK {
                assert_eq!(allocated(), blocks(pixels) * MAX_PAGE_SIZE);
            }
        }

        // The server would crash if it read behind the end of the file.
        assert!(memory.resize(PIXELS + PIXELS / 2));
        memory.pixels().fill(8);
        assert_eq!(file.metadata().unwrap().len(), size);
        if GIVES_MEMORY_BACK {
            assert_eq!(allocated(), size as usize);
        }
        drop(memory);
        assert_eq!(file.metadata().unwrap().len(), size);
    }

    #[test]
    fn sizes_that_do_not_fit_change_nothing() {
        let (mut memory, _) = SharedMemory::new(100).unwrap();
        for pixels in [151, usize::MAX / 4, usize::MAX / 4 + 1, usize::MAX] {
            assert!(!memory.resize(pixels), "{pixels}");
            assert_eq!(memory.pixels().len(), 100);
        }
        for pixels in [usize::MAX, usize::MAX / 2, usize::MAX / 4] {
            assert!(SharedMemory::new(pixels).is_err(), "{pixels}");
        }
    }
}
