use memmap2::MmapMut;
use std::{
    ffi::CStr,
    fs::File,
    num::NonZeroI32,
    os::unix::prelude::{AsFd, AsRawFd},
    slice,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};
use wayland_client::{
    protocol::{wl_buffer, wl_shm, wl_shm_pool, wl_surface},
    Connection, Dispatch, QueueHandle,
};

use super::State;
use crate::error::SwResultExt;
use crate::util;
use crate::Pixel;
use crate::SoftBufferError;

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
fn create_memfile() -> File {
    use rustix::fs::{MemfdFlags, SealFlags};

    let name = unsafe { CStr::from_bytes_with_nul_unchecked("softbuffer\0".as_bytes()) };
    let fd = rustix::fs::memfd_create(name, MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING)
        .expect("Failed to create memfd to store buffer.");
    rustix::fs::fcntl_add_seals(&fd, SealFlags::SHRINK | SealFlags::SEAL)
        .expect("Failed to seal memfd.");
    File::from(fd)
}

#[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
fn create_memfile() -> File {
    use rustix::{fs::Mode, io::Errno, shm::OFlags};
    use std::iter;

    // Use a cached RNG to avoid hammering the thread local.
    let mut rng = fastrand::Rng::new();

    for _ in 0..=4 {
        let mut name = String::from("/softbuffer-");
        name.extend(iter::repeat_with(|| rng.alphanumeric()).take(7));
        name.push('\0');

        let name = unsafe { CStr::from_bytes_with_nul_unchecked(name.as_bytes()) };
        // `CLOEXEC` is implied with `shm_open`
        let fd = rustix::shm::open(
            name,
            OFlags::RDWR | OFlags::CREATE | OFlags::EXCL,
            Mode::RWXU,
        );
        if !matches!(fd, Err(Errno::EXIST)) {
            let fd = fd.expect("Failed to create POSIX shm to store buffer.");
            let _ = rustix::shm::unlink(name);
            return File::from(fd);
        }
    }

    panic!("Failed to generate non-existent shm name")
}

// Round size to use for pool for given dimensions, rounding up to power of 2.
//
// Returns `None` if the size doesn't fit in an `i32`, since that's the type the size is sent to
// the compositor as.
pub(super) fn get_pool_size(width: i32, height: i32) -> Option<NonZeroI32> {
    // `byte_stride` doesn't work for wider buffers.
    if width as u32 > u32::MAX / 32 {
        return None;
    }
    // The pool has to hold every row, including the padding that debug builds add to them.
    let size = (u64::from(util::byte_stride(width as u32)) * u64::from(height as u32))
        .checked_next_power_of_two()?;
    NonZeroI32::new(i32::try_from(size).ok()?)
}

/// Map the whole of the given file into memory.
fn map_file(file: &File) -> Result<MmapMut, SoftBufferError> {
    // SAFETY: The file is only ever grown, and where seals are supported it is sealed against
    // shrinking, so the mapped range stays valid for as long as it is used.
    unsafe { MmapMut::map_mut(file.as_raw_fd()) }.swbuf_err("Failed to map shared memory")
}

/// Grow the file to the given size, then map it.
fn grow_and_map(file: &File, size: i32) -> Result<MmapMut, SoftBufferError> {
    file.set_len(size as u64)
        .swbuf_err("Failed to set the size of the shared memory file")?;
    map_file(file)
}

#[derive(Debug)]
pub(super) struct WaylandBuffer {
    qh: QueueHandle<State>,
    tempfile: File,
    map: MmapMut,
    pool: wl_shm_pool::WlShmPool,
    pool_size: i32,
    buffer: wl_buffer::WlBuffer,
    pub width: i32,
    pub height: i32,
    format: wl_shm::Format,
    released: Arc<AtomicBool>,
    pub age: u8,
}

impl WaylandBuffer {
    pub fn new(
        shm: &wl_shm::WlShm,
        width: i32,
        height: i32,
        pool_size: NonZeroI32,
        format: wl_shm::Format,
        qh: &QueueHandle<State>,
    ) -> Result<Self, SoftBufferError> {
        // Create an `mmap` shared memory
        let tempfile = create_memfile();
        let map = grow_and_map(&tempfile, pool_size.get())?;

        // Create wayland shm pool and buffer
        let pool = shm.create_pool(tempfile.as_fd(), pool_size.get(), qh, ());
        let released = Arc::new(AtomicBool::new(true));
        let buffer = pool.create_buffer(
            0,
            width,
            height,
            util::byte_stride(width as u32) as i32,
            format,
            qh,
            released.clone(),
        );

        Ok(Self {
            qh: qh.clone(),
            map,
            tempfile,
            pool,
            pool_size: pool_size.get(),
            buffer,
            width,
            height,
            format,
            released,
            age: 0,
        })
    }

    /// Reconfigure this buffer for the given dimensions.
    ///
    /// If the pool has to be grown and that fails, an error is returned and this buffer is left
    /// in its previous state.
    pub fn configure(
        &mut self,
        width: i32,
        height: i32,
        pool_size: NonZeroI32,
        format: wl_shm::Format,
    ) -> Result<(), SoftBufferError> {
        // If info is the same, there's nothing to do
        if self.width != width || self.height != height || self.format != format {
            // Prepare the bigger pool first. Nothing after this can fail, so the buffer stays
            // usable if growing the pool does fail.
            let new_pool = if pool_size.get() > self.pool_size {
                Some(grow_and_map(&self.tempfile, pool_size.get())?)
            } else {
                None
            };

            // Swap the old pool for the new one
            if let Some(map) = new_pool {
                self.pool.resize(pool_size.get());
                self.pool_size = pool_size.get();
                self.map = map;
            }

            // Swap the old buffer for the new one
            self.buffer.destroy();
            self.buffer = self.pool.create_buffer(
                0,
                width,
                height,
                util::byte_stride(width as u32) as i32,
                format,
                &self.qh,
                self.released.clone(),
            );
            self.width = width;
            self.height = height;
            self.format = format;
        }

        Ok(())
    }

    pub fn attach(&self, surface: &wl_surface::WlSurface) {
        self.released.store(false, Ordering::SeqCst);
        surface.attach(Some(&self.buffer), 0, 0);
    }

    pub fn released(&self) -> bool {
        self.released.load(Ordering::SeqCst)
    }

    fn len(&self) -> usize {
        util::byte_stride(self.width as u32) as usize * self.height as usize / 4
    }

    #[inline]
    pub fn mapped_mut(&mut self) -> &mut [Pixel] {
        // `new` and `configure` only return successfully once the pool holds the whole buffer, so
        // this must never fail. Unlike the `unsafe` block below, a failed check here is a panic
        // instead of undefined behavior.
        assert!(
            self.len() * 4 <= self.map.len(),
            "the mapping ({} bytes) is smaller than the buffer ({} bytes)",
            self.map.len(),
            self.len() * 4
        );
        // SAFETY: We're casting a `&mut [u8]` to `&mut [Pixel]`, and we assume that the memmap
        // allocation s aligned to at least a multiple of 4 bytes, and that the size of the
        // region is large enough.
        unsafe { slice::from_raw_parts_mut(self.map.as_mut_ptr() as *mut Pixel, self.len()) }
    }
}

impl Drop for WaylandBuffer {
    fn drop(&mut self) {
        self.buffer.destroy();
        self.pool.destroy();
    }
}

impl Dispatch<wl_shm_pool::WlShmPool, ()> for State {
    fn event(
        _: &mut State,
        _: &wl_shm_pool::WlShmPool,
        _: wl_shm_pool::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<State>,
    ) {
    }
}

impl Dispatch<wl_buffer::WlBuffer, Arc<AtomicBool>> for State {
    fn event(
        _: &mut State,
        _: &wl_buffer::WlBuffer,
        event: wl_buffer::Event,
        released: &Arc<AtomicBool>,
        _: &Connection,
        _: &QueueHandle<State>,
    ) {
        if let wl_buffer::Event::Release = event {
            released.store(true, Ordering::SeqCst);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The pool size is the size of the buffer's rows, rounded up to a power of two.
    #[test]
    fn pool_size_rounds_up_to_power_of_two() {
        assert_eq!(get_pool_size(300, 300), NonZeroI32::new(1 << 19));
        assert_eq!(get_pool_size(512, 512), NonZeroI32::new(1 << 20));
        assert_eq!(get_pool_size(16_384, 16_384), NonZeroI32::new(1 << 30));
    }

    /// The pool holds every row, including the padding that debug builds add to odd widths.
    #[test]
    fn pool_size_covers_padded_rows() {
        for (width, height) in [(1, 1), (1, 64), (3, 100), (511, 511), (1023, 1024)] {
            let pool = get_pool_size(width, height).unwrap().get() as u64;
            let rows = u64::from(util::byte_stride(width as u32)) * u64::from(height as u32);

            assert!(
                pool >= rows,
                "{width}x{height} needs {rows} bytes but the pool is {pool} bytes"
            );
        }
    }

    /// A pool size that doesn't fit in an `i32` is rejected up front.
    #[test]
    fn pool_size_rejects_oversized_buffers() {
        // Just over 2^28 pixels, so the size rounds up to 2^31. This used to wrap around to a
        // negative size, which made `set_len` fail.
        assert_eq!(get_pool_size(16_385, 16_384), None);
        // The dimensions no longer fit in an `i32` once multiplied.
        assert_eq!(get_pool_size(32_768, 32_768), None);
        // Too wide for its stride to be calculated.
        assert_eq!(get_pool_size(1 << 27, 1), None);
        assert_eq!(get_pool_size(i32::MAX, i32::MAX), None);
    }

    /// Growing a file maps the whole of its new size.
    #[test]
    fn grow_and_map_maps_the_whole_file() {
        let file = create_memfile();
        let map = grow_and_map(&file, 1 << 16).unwrap();

        assert_eq!(file.metadata().unwrap().len(), 1 << 16);
        assert_eq!(map.len(), 1 << 16);
    }

    /// Failing to grow the file is returned instead of being ignored.
    #[test]
    fn grow_and_map_returns_set_len_errors() {
        // A file that is only open for reading can't be resized.
        let path = std::env::temp_dir().join(format!(
            "softbuffer-wayland-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let writable = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        let read_only = std::fs::File::open(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        drop(writable);

        let error = grow_and_map(&read_only, 4096).unwrap_err();

        assert!(
            matches!(
                error,
                SoftBufferError::PlatformError(Some(ref message), Some(_))
                    if message == "Failed to set the size of the shared memory file"
            ),
            "{error:?}"
        );
        assert_eq!(read_only.metadata().unwrap().len(), 0);
    }
}
