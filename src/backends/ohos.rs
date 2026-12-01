//! Implementation of software buffering for OpenHarmony.

use std::fmt;
use std::marker::PhantomData;
use std::mem::MaybeUninit;
use std::num::{NonZeroI32, NonZeroU32};

#[cfg(doc)]
use raw_window_handle::OhosNdkWindowHandle;
use raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawWindowHandle};

use crate::error::{InitError, SwResultExt};
use crate::{BufferInterface, Rect, SoftBufferError, SurfaceInterface};
use ohos_native_window_binding::{NativeBufferFormat, NativeWindow};

/// The handle to a window for software buffering.
pub struct OpenHarmonyImpl<D, W> {
    native_window: NativeWindow,
    window: W,
    /// Configured buffer size (`width`, `height`) set via [`Self::resize`].
    size: Option<(NonZeroU32, NonZeroU32)>,
    /// Persistent `0x00RRGGBB` backing buffer so callers can perform incremental updates
    /// (`age() == 1`) instead of repainting every pixel each frame.
    buffer: Vec<u32>,
    /// Reusable L1-cached scanline buffer used to swizzle pixels before burst-copying into
    /// the DMA-backed `OHNativeWindowBuffer`.
    row: Vec<MaybeUninit<u8>>,
    /// Whether `buffer` holds the last successfully presented frame.
    buffer_presented: bool,
    _display: PhantomData<D>,
}

impl<D, W: fmt::Debug> fmt::Debug for OpenHarmonyImpl<D, W> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenHarmonyImpl")
            .field("native_window", &self.native_window.raw())
            .field("window", &self.window)
            .field("size", &self.size)
            .field("buffer_presented", &self.buffer_presented)
            .finish_non_exhaustive()
    }
}

impl<D: HasDisplayHandle, W: HasWindowHandle> OpenHarmonyImpl<D, W> {
    fn present_buffer(&mut self) -> Result<(), SoftBufferError> {
        let (width, height) = self.size.ok_or_else(|| {
            SoftBufferError::PlatformError(
                Some("Must set size of surface before calling `present()`".to_owned()),
                None,
            )
        })?;
        let width_usize = width.get() as usize;
        let height_usize = height.get() as usize;

        let mut native_window_buffer = self
            .native_window
            .request_buffer(None)
            .swbuf_err("Failed to request native window buffer")?;

        if native_window_buffer.width() != width_usize
            || native_window_buffer.height() != height_usize
        {
            let actual_w = native_window_buffer.width();
            let actual_h = native_window_buffer.height();
            drop(native_window_buffer);
            let _ = self
                .native_window
                .set_buffer_geometry(width.get() as i32, height.get() as i32);
            return Err(SoftBufferError::PlatformError(
                Some(format!(
                    "Native window buffer size {actual_w}x{actual_h} did not match surface size {width}x{height}"
                )),
                None,
            ));
        }

        let format = native_window_buffer.format();
        let is_bgra = match format {
            NativeBufferFormat::RGBA_8888 | NativeBufferFormat::RGBX_8888 => false,
            NativeBufferFormat::BGRA_8888 | NativeBufferFormat::BGRX_8888 => true,
            _ => {
                return Err(SoftBufferError::PlatformError(
                    Some(format!(
                        "Unsupported OpenHarmony native buffer format {format:?}"
                    )),
                    None,
                ));
            }
        };

        let Some(lines) = native_window_buffer.lines() else {
            return Err(SoftBufferError::PlatformError(
                Some("Failed to map native window buffer lines".to_owned()),
                None,
            ));
        };

        let row_bytes = width_usize * 4;
        if self.row.len() != row_bytes {
            self.row.resize(row_bytes, MaybeUninit::uninit());
        }

        let input_lines = self.buffer.chunks_exact(width_usize);
        // Swizzle into an L1-cached row buffer first, then burst-copy (`memcpy`) each scanline
        // into the DMA-backed `OHNativeWindowBuffer`. Writing individual bytes directly to
        // uncached or write-combining surface memory is much slower on ARM64.
        if !is_bgra {
            for (output, input) in lines.zip(input_lines) {
                for (dst, &pixel) in self.row.chunks_exact_mut(4).zip(input) {
                    let [b, g, r, _] = pixel.to_le_bytes();
                    dst[0].write(r);
                    dst[1].write(g);
                    dst[2].write(b);
                    dst[3].write(0xff);
                }
                output.copy_from_slice(&self.row);
            }
        } else {
            for (output, input) in lines.zip(input_lines) {
                for (dst, &pixel) in self.row.chunks_exact_mut(4).zip(input) {
                    let [b, g, r, _] = pixel.to_le_bytes();
                    dst[0].write(b);
                    dst[1].write(g);
                    dst[2].write(r);
                    dst[3].write(0xff);
                }
                output.copy_from_slice(&self.row);
            }
        }

        // Dropping `native_window_buffer` unmaps and flushes the buffer to the compositor.
        drop(native_window_buffer);
        self.buffer_presented = true;
        Ok(())
    }
}

impl<D: HasDisplayHandle, W: HasWindowHandle> SurfaceInterface<D, W> for OpenHarmonyImpl<D, W> {
    type Context = D;
    type Buffer<'a>
        = BufferImpl<'a, D, W>
    where
        Self: 'a;

    /// Create a new [`OpenHarmonyImpl`] from an [`OhosNdkWindowHandle`].
    fn new(window: W, _display: &Self::Context) -> Result<Self, InitError<W>> {
        let raw = window.window_handle()?.as_raw();
        let RawWindowHandle::OhosNdk(a) = raw else {
            return Err(InitError::Unsupported(window));
        };

        // Acquire a new owned reference to the window, that will be freed on drop.
        // SAFETY: `HasWindowHandle` guarantees `a.native_window` is a valid live
        // `OHNativeWindow` pointer for the lifetime of `window`, which we store in `Self`.
        let native_window = unsafe { NativeWindow::retain_from_ptr(a.native_window) }
            .swbuf_err("Failed to retain reference to NativeWindow")?;

        Ok(Self {
            native_window,
            window,
            size: None,
            buffer: Vec::new(),
            row: Vec::new(),
            buffer_presented: false,
            _display: PhantomData,
        })
    }

    #[inline]
    fn window(&self) -> &W {
        &self.window
    }

    fn resize(&mut self, width: NonZeroU32, height: NonZeroU32) -> Result<(), SoftBufferError> {
        let (width_i32, height_i32) = (|| {
            let width_i32 = NonZeroI32::try_from(width).ok()?;
            let height_i32 = NonZeroI32::try_from(height).ok()?;
            let w = usize::try_from(width.get()).ok()?;
            let h = usize::try_from(height.get()).ok()?;
            w.checked_mul(h)?;
            w.checked_mul(4)?;
            Some((width_i32, height_i32))
        })()
        .ok_or(SoftBufferError::SizeOutOfRange { width, height })?;

        if self.size == Some((width, height)) {
            return Ok(());
        }

        self.native_window
            .set_buffer_geometry(width_i32.get(), height_i32.get())
            .swbuf_err("Failed to set buffer geometry on NativeWindow")?;

        self.size = Some((width, height));
        self.buffer_presented = false;
        Ok(())
    }

    fn buffer_mut(&mut self) -> Result<BufferImpl<'_, D, W>, SoftBufferError> {
        let (width, height) = self.size.ok_or_else(|| {
            SoftBufferError::PlatformError(
                Some("Must set size of surface before calling `buffer_mut()`".to_owned()),
                None,
            )
        })?;
        let len = width.get() as usize * height.get() as usize;
        if self.buffer.len() != len {
            self.buffer.resize(len, 0);
            self.buffer_presented = false;
        }
        let age = if self.buffer_presented { 1 } else { 0 };
        // Mark invalid until `present()` succeeds so dropping `BufferImpl` without presenting
        // never leaves a stale `age() == 1` on the next call.
        self.buffer_presented = false;

        Ok(BufferImpl {
            imp: self,
            width,
            height,
            age,
        })
    }

    /// Fetch the buffer from the window.
    fn fetch(&mut self) -> Result<Vec<u32>, SoftBufferError> {
        Err(SoftBufferError::Unimplemented)
    }
}

#[derive(Debug)]
pub struct BufferImpl<'a, D, W> {
    imp: &'a mut OpenHarmonyImpl<D, W>,
    width: NonZeroU32,
    height: NonZeroU32,
    age: u8,
}

impl<D: HasDisplayHandle, W: HasWindowHandle> BufferInterface for BufferImpl<'_, D, W> {
    #[inline]
    fn width(&self) -> NonZeroU32 {
        self.width
    }

    #[inline]
    fn height(&self) -> NonZeroU32 {
        self.height
    }

    #[inline]
    fn pixels(&self) -> &[u32] {
        &self.imp.buffer
    }

    #[inline]
    fn pixels_mut(&mut self) -> &mut [u32] {
        &mut self.imp.buffer
    }

    #[inline]
    fn age(&self) -> u8 {
        self.age
    }

    fn present(self) -> Result<(), SoftBufferError> {
        self.imp.present_buffer()
    }

    fn present_with_damage(self, _damage: &[Rect]) -> Result<(), SoftBufferError> {
        self.present()
    }
}
