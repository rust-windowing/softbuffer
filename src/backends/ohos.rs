//! Implementation of software buffering for OpenHarmony.

use std::fmt;
use std::marker::PhantomData;
use std::mem::MaybeUninit;
use std::num::{NonZeroI32, NonZeroU32};

#[cfg(doc)]
use raw_window_handle::OhosNdkWindowHandle;
use raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawWindowHandle};

use crate::error::{InitError, SwResultExt};
use crate::{AlphaMode, BufferInterface, Pixel, Rect, SoftBufferError, SurfaceInterface};
use ohos_native_window_binding::{region_from_top_left, NativeBufferFormat, NativeWindow, Region};

/// Maximum number of disjoint dirty rectangles tracked per swapchain buffer before collapsing into
/// a single bounding rectangle.
const MAX_DAMAGE_RECTS: usize = 4;

/// Maximum number of distinct swapchain buffer sequence numbers tracked in LRU order.
const MAX_TRACKED_SLOTS: usize = 8;

/// Pixel conversion mode selected per dequeued buffer from [`NativeBufferFormat`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PixelCopyMode {
    /// Target format is `RGBA_8888` or `RGBX_8888`: swap R/B and set byte 3 to `0xff`.
    Rgba,
    /// Target format is `BGRA_8888`: keep B/G/R byte order and set byte 3 to `0xff`.
    Bgra,
    /// Target format is `BGRX_8888`: keep B/G/R byte order; compositor ignores byte 3.
    Bgrx,
}

impl PixelCopyMode {
    fn from_format(format: NativeBufferFormat) -> Option<Self> {
        match format {
            NativeBufferFormat::RGBA_8888 | NativeBufferFormat::RGBX_8888 => Some(Self::Rgba),
            NativeBufferFormat::BGRA_8888 => Some(Self::Bgra),
            NativeBufferFormat::BGRX_8888 => Some(Self::Bgrx),
            _ => None,
        }
    }
}

/// Half-open pixel rectangle `[x0, x1) x [y0, y1)` within the surface.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PixelBox {
    x0: usize,
    y0: usize,
    x1: usize,
    y1: usize,
}

impl PixelBox {
    const EMPTY: Self = Self {
        x0: 0,
        y0: 0,
        x1: 0,
        y1: 0,
    };

    #[inline]
    fn full(width: usize, height: usize) -> Self {
        Self {
            x0: 0,
            y0: 0,
            x1: width,
            y1: height,
        }
    }

    #[inline]
    fn from_damage_rect(rect: Rect, width: usize, height: usize) -> Option<Self> {
        let x0 = usize::try_from(rect.x).ok()?;
        let y0 = usize::try_from(rect.y).ok()?;
        if x0 >= width || y0 >= height {
            return None;
        }
        let w = usize::try_from(rect.width.get()).ok()?;
        let h = usize::try_from(rect.height.get()).ok()?;
        let x1 = x0.saturating_add(w).min(width);
        let y1 = y0.saturating_add(h).min(height);
        (x0 < x1 && y0 < y1).then_some(Self { x0, y0, x1, y1 })
    }

    #[inline]
    fn is_empty(self) -> bool {
        self.x0 >= self.x1 || self.y0 >= self.y1
    }

    #[inline]
    fn is_full(self, width: usize, height: usize) -> bool {
        self.x0 == 0 && self.y0 == 0 && self.x1 == width && self.y1 == height
    }

    #[inline]
    fn touches_or_overlaps(self, other: Self) -> bool {
        self.x0 <= other.x1 && other.x0 <= self.x1 && self.y0 <= other.y1 && other.y0 <= self.y1
    }

    #[inline]
    fn union(self, other: Self) -> Self {
        Self {
            x0: self.x0.min(other.x0),
            y0: self.y0.min(other.y0),
            x1: self.x1.max(other.x1),
            y1: self.y1.max(other.y1),
        }
    }
}

/// Fixed-capacity set of disjoint dirty rectangles; collapses into a single bounding rectangle if
/// more than [`MAX_DAMAGE_RECTS`] disjoint regions accumulate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DamageAccum {
    rects: [PixelBox; MAX_DAMAGE_RECTS],
    len: usize,
}

impl DamageAccum {
    const EMPTY: Self = Self {
        rects: [PixelBox::EMPTY; MAX_DAMAGE_RECTS],
        len: 0,
    };

    fn full(width: usize, height: usize) -> Self {
        let mut out = Self::EMPTY;
        out.add(PixelBox::full(width, height));
        out
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline]
    fn is_full(&self, width: usize, height: usize) -> bool {
        self.len == 1 && self.rects[0].is_full(width, height)
    }

    #[inline]
    fn as_slice(&self) -> &[PixelBox] {
        &self.rects[..self.len]
    }

    fn add(&mut self, mut rect: PixelBox) {
        if rect.is_empty() {
            return;
        }
        // Iteratively merge any existing box that overlaps or touches `rect` so stored boxes
        // remain disjoint and we never copy overlapping pixels twice.
        let mut merged = true;
        while merged {
            merged = false;
            let mut i = 0;
            while i < self.len {
                if self.rects[i].touches_or_overlaps(rect) {
                    rect = self.rects[i].union(rect);
                    self.len -= 1;
                    self.rects[i] = self.rects[self.len];
                    merged = true;
                } else {
                    i += 1;
                }
            }
        }
        if self.len < MAX_DAMAGE_RECTS {
            self.rects[self.len] = rect;
            self.len += 1;
        } else {
            let mut combined = rect;
            for existing in &self.rects[..self.len] {
                combined = combined.union(*existing);
            }
            self.rects[0] = combined;
            self.len = 1;
        }
    }

    fn merge_from(&mut self, other: &Self) {
        for &rect in other.as_slice() {
            self.add(rect);
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct SlotState {
    seq_num: u32,
    format: NativeBufferFormat,
    dirty: DamageAccum,
}

/// Tracks accumulated dirty regions for each swapchain buffer (keyed by
/// `NativeWindowBuffer::seq_num`) so `present_with_damage` only copies pixels modified since that
/// specific slot was last populated.
#[derive(Debug, Default)]
struct SlotRing {
    slots: Vec<SlotState>,
}

impl SlotRing {
    fn clear(&mut self) {
        self.slots.clear();
    }

    /// Computes which rectangles must be copied from the persistent backing buffer into `seq_num`
    /// without mutating tracked state (committed only after flush succeeds).
    fn preview_copy(
        &self,
        seq_num: u32,
        format: NativeBufferFormat,
        frame_damage: &DamageAccum,
        full: PixelBox,
    ) -> DamageAccum {
        if let Some(slot) = self
            .slots
            .iter()
            .find(|slot| slot.seq_num == seq_num && slot.format == format)
        {
            let mut to_copy = slot.dirty;
            to_copy.merge_from(frame_damage);
            to_copy
        } else {
            DamageAccum::full(full.x1, full.y1)
        }
    }

    /// Records a successful flush of `seq_num` containing `frame_damage`.
    fn commit(&mut self, seq_num: u32, format: NativeBufferFormat, frame_damage: &DamageAccum) {
        let mut found_idx = None;
        for (idx, slot) in self.slots.iter_mut().enumerate() {
            if slot.seq_num == seq_num {
                slot.format = format;
                slot.dirty = DamageAccum::EMPTY;
                found_idx = Some(idx);
            } else {
                slot.dirty.merge_from(frame_damage);
            }
        }
        if let Some(idx) = found_idx {
            // Keep slots in LRU order so active swapchain buffers are never evicted.
            let slot = self.slots.remove(idx);
            self.slots.push(slot);
        } else {
            if self.slots.len() >= MAX_TRACKED_SLOTS {
                self.slots.remove(0);
            }
            self.slots.push(SlotState {
                seq_num,
                format,
                dirty: DamageAccum::EMPTY,
            });
        }
    }
}

#[cfg(any(
    all(
        target_arch = "aarch64",
        target_endian = "little",
        target_feature = "neon"
    ),
    all(
        target_arch = "x86_64",
        target_endian = "little",
        target_feature = "sse2"
    ),
))]
#[inline]
fn write_pixel_rgba(out: &mut [MaybeUninit<u8>], pixel: u32) {
    let [b, g, r, _] = pixel.to_le_bytes();
    out[0].write(r);
    out[1].write(g);
    out[2].write(b);
    out[3].write(0xff);
}

#[cfg(any(
    all(
        target_arch = "aarch64",
        target_endian = "little",
        target_feature = "neon"
    ),
    all(
        target_arch = "x86_64",
        target_endian = "little",
        target_feature = "sse2"
    ),
))]
#[inline]
fn write_pixel_bgra(out: &mut [MaybeUninit<u8>], pixel: u32) {
    let [b, g, r, _] = pixel.to_le_bytes();
    out[0].write(b);
    out[1].write(g);
    out[2].write(r);
    out[3].write(0xff);
}

#[cfg(any(
    all(
        target_arch = "aarch64",
        target_endian = "little",
        target_feature = "neon"
    ),
    all(
        target_arch = "x86_64",
        target_endian = "little",
        target_feature = "sse2"
    ),
))]
#[inline]
fn write_pixel_bgrx(out: &mut [MaybeUninit<u8>], pixel: u32) {
    let [b, g, r, x] = pixel.to_le_bytes();
    out[0].write(b);
    out[1].write(g);
    out[2].write(r);
    out[3].write(x);
}

/// Copies `src` (`0xXXRRGGBB` pixels) into `dst` (`RGBA_8888` / `RGBX_8888` bytes, alpha `0xff`)
/// using ARM64 NEON swizzle and non-temporal streaming stores (`stnp`) to avoid read-for-ownership
/// traffic and L2/L3 cache pollution.
#[cfg(all(
    target_arch = "aarch64",
    target_endian = "little",
    target_feature = "neon"
))]
#[inline]
fn copy_row_rgba(dst: &mut [MaybeUninit<u8>], src: &[u32]) {
    use std::arch::aarch64::{vld1q_u8, vorrq_u8, vqtbl1q_u8, vst1q_u8};
    use std::arch::asm;

    const SHUFFLE_IDX: [u8; 16] = [2, 1, 0, 3, 6, 5, 4, 7, 10, 9, 8, 11, 14, 13, 12, 15];
    const ALPHA_MASK: [u8; 16] = [0, 0, 0, 0xff, 0, 0, 0, 0xff, 0, 0, 0, 0xff, 0, 0, 0, 0xff];

    debug_assert_eq!(dst.len(), src.len() * 4);
    let len = src.len();
    let mut i = 0;

    // Align `dst` to 16 bytes for optimal `stnp` streaming bursts when row starts unaligned.
    let align_off = dst.as_mut_ptr().align_offset(16);
    if align_off != usize::MAX && align_off > 0 && align_off % 4 == 0 {
        let head = (align_off / 4).min(len);
        while i < head {
            write_pixel_rgba(&mut dst[i * 4..(i + 1) * 4], src[i]);
            i += 1;
        }
    }

    let src_bytes = src.as_ptr().cast::<u8>();
    let dst_bytes = dst.as_mut_ptr().cast::<u8>();

    // SAFETY: `aarch64` guarantees NEON and ARMv8 `stnp`. Every offset stays within `src` and
    // `dst` (`len * 4` bytes). `vld1q_u8`/`vst1q_u8` accept any alignment, and `stnp` writes
    // 32-byte non-temporal bursts directly to surface memory without evicting CPU caches.
    unsafe {
        let idx = vld1q_u8(SHUFFLE_IDX.as_ptr());
        let alpha = vld1q_u8(ALPHA_MASK.as_ptr());

        while i + 16 <= len {
            let off = i * 4;
            let s0 = vld1q_u8(src_bytes.add(off));
            let s1 = vld1q_u8(src_bytes.add(off + 16));
            let s2 = vld1q_u8(src_bytes.add(off + 32));
            let s3 = vld1q_u8(src_bytes.add(off + 48));

            let d0 = vorrq_u8(vqtbl1q_u8(s0, idx), alpha);
            let d1 = vorrq_u8(vqtbl1q_u8(s1, idx), alpha);
            let d2 = vorrq_u8(vqtbl1q_u8(s2, idx), alpha);
            let d3 = vorrq_u8(vqtbl1q_u8(s3, idx), alpha);

            let out = dst_bytes.add(off);
            asm!(
                "stnp {d0:q}, {d1:q}, [{out}]",
                "stnp {d2:q}, {d3:q}, [{out}, #32]",
                out = in(reg) out,
                d0 = in(vreg) d0,
                d1 = in(vreg) d1,
                d2 = in(vreg) d2,
                d3 = in(vreg) d3,
                options(nostack, preserves_flags),
            );
            i += 16;
        }
        while i + 4 <= len {
            let off = i * 4;
            let s0 = vld1q_u8(src_bytes.add(off));
            let d0 = vorrq_u8(vqtbl1q_u8(s0, idx), alpha);
            vst1q_u8(dst_bytes.add(off), d0);
            i += 4;
        }
    }

    for (&pixel, out) in src[i..].iter().zip(dst[i * 4..].chunks_exact_mut(4)) {
        write_pixel_rgba(out, pixel);
    }
}

/// Copies `src` (`0xXXRRGGBB` pixels) into `dst` (`BGRA_8888` bytes, alpha `0xff`) using ARM64
/// NEON + non-temporal streaming stores (`stnp`).
#[cfg(all(
    target_arch = "aarch64",
    target_endian = "little",
    target_feature = "neon"
))]
#[inline]
fn copy_row_bgra(dst: &mut [MaybeUninit<u8>], src: &[u32]) {
    use std::arch::aarch64::{vld1q_u8, vorrq_u8, vst1q_u8};
    use std::arch::asm;

    const ALPHA_MASK: [u8; 16] = [0, 0, 0, 0xff, 0, 0, 0, 0xff, 0, 0, 0, 0xff, 0, 0, 0, 0xff];

    debug_assert_eq!(dst.len(), src.len() * 4);
    let len = src.len();
    let mut i = 0;

    let align_off = dst.as_mut_ptr().align_offset(16);
    if align_off != usize::MAX && align_off > 0 && align_off % 4 == 0 {
        let head = (align_off / 4).min(len);
        while i < head {
            write_pixel_bgra(&mut dst[i * 4..(i + 1) * 4], src[i]);
            i += 1;
        }
    }

    let src_bytes = src.as_ptr().cast::<u8>();
    let dst_bytes = dst.as_mut_ptr().cast::<u8>();

    // SAFETY: `aarch64` guarantees NEON and ARMv8 `stnp`. Every offset stays within `src` and
    // `dst` (`len * 4` bytes).
    unsafe {
        let alpha = vld1q_u8(ALPHA_MASK.as_ptr());

        while i + 16 <= len {
            let off = i * 4;
            let d0 = vorrq_u8(vld1q_u8(src_bytes.add(off)), alpha);
            let d1 = vorrq_u8(vld1q_u8(src_bytes.add(off + 16)), alpha);
            let d2 = vorrq_u8(vld1q_u8(src_bytes.add(off + 32)), alpha);
            let d3 = vorrq_u8(vld1q_u8(src_bytes.add(off + 48)), alpha);

            let out = dst_bytes.add(off);
            asm!(
                "stnp {d0:q}, {d1:q}, [{out}]",
                "stnp {d2:q}, {d3:q}, [{out}, #32]",
                out = in(reg) out,
                d0 = in(vreg) d0,
                d1 = in(vreg) d1,
                d2 = in(vreg) d2,
                d3 = in(vreg) d3,
                options(nostack, preserves_flags),
            );
            i += 16;
        }
        while i + 4 <= len {
            let off = i * 4;
            let d0 = vorrq_u8(vld1q_u8(src_bytes.add(off)), alpha);
            vst1q_u8(dst_bytes.add(off), d0);
            i += 4;
        }
    }

    for (&pixel, out) in src[i..].iter().zip(dst[i * 4..].chunks_exact_mut(4)) {
        write_pixel_bgra(out, pixel);
    }
}

/// Zero-swizzle non-temporal streaming copy for `BGRX_8888` on little-endian `aarch64`.
#[cfg(all(
    target_arch = "aarch64",
    target_endian = "little",
    target_feature = "neon"
))]
#[inline]
fn copy_row_bgrx(dst: &mut [MaybeUninit<u8>], src: &[u32]) {
    use std::arch::aarch64::{vld1q_u8, vst1q_u8};
    use std::arch::asm;

    debug_assert_eq!(dst.len(), src.len() * 4);
    let len = src.len();
    let mut i = 0;

    let align_off = dst.as_mut_ptr().align_offset(16);
    if align_off != usize::MAX && align_off > 0 && align_off % 4 == 0 {
        let head = (align_off / 4).min(len);
        while i < head {
            write_pixel_bgrx(&mut dst[i * 4..(i + 1) * 4], src[i]);
            i += 1;
        }
    }

    let src_bytes = src.as_ptr().cast::<u8>();
    let dst_bytes = dst.as_mut_ptr().cast::<u8>();

    // SAFETY: `aarch64` guarantees NEON and ARMv8 `stnp`. Every offset stays within `src` and
    // `dst` (`len * 4` bytes).
    unsafe {
        while i + 16 <= len {
            let off = i * 4;
            let d0 = vld1q_u8(src_bytes.add(off));
            let d1 = vld1q_u8(src_bytes.add(off + 16));
            let d2 = vld1q_u8(src_bytes.add(off + 32));
            let d3 = vld1q_u8(src_bytes.add(off + 48));

            let out = dst_bytes.add(off);
            asm!(
                "stnp {d0:q}, {d1:q}, [{out}]",
                "stnp {d2:q}, {d3:q}, [{out}, #32]",
                out = in(reg) out,
                d0 = in(vreg) d0,
                d1 = in(vreg) d1,
                d2 = in(vreg) d2,
                d3 = in(vreg) d3,
                options(nostack, preserves_flags),
            );
            i += 16;
        }
        while i + 4 <= len {
            let off = i * 4;
            let d0 = vld1q_u8(src_bytes.add(off));
            vst1q_u8(dst_bytes.add(off), d0);
            i += 4;
        }
    }

    for (&pixel, out) in src[i..].iter().zip(dst[i * 4..].chunks_exact_mut(4)) {
        write_pixel_bgrx(out, pixel);
    }
}

/// Copies `src` (`0xXXRRGGBB` pixels) into `dst` (`RGBA_8888` / `RGBX_8888`, alpha `0xff`) on
/// `x86_64`, using SSSE3 (`pshufb`) when available and SSE2 otherwise, with non-temporal stores
/// (`movntdq`) on 16-byte aligned spans.
#[cfg(all(
    target_arch = "x86_64",
    target_endian = "little",
    target_feature = "sse2"
))]
#[inline]
fn copy_row_rgba(dst: &mut [MaybeUninit<u8>], src: &[u32]) {
    if std::is_x86_feature_detected!("ssse3") {
        // SAFETY: `is_x86_feature_detected!("ssse3")` verified CPU support at runtime.
        unsafe { copy_row_rgba_ssse3(dst, src) };
    } else {
        // SAFETY: `x86_64` guarantees SSE2.
        unsafe { copy_row_rgba_sse2(dst, src) };
    }
}

#[cfg(all(
    target_arch = "x86_64",
    target_endian = "little",
    target_feature = "sse2"
))]
#[target_feature(enable = "ssse3")]
unsafe fn copy_row_rgba_ssse3(dst: &mut [MaybeUninit<u8>], src: &[u32]) {
    use std::arch::x86_64::{
        __m128i, _mm_loadu_si128, _mm_or_si128, _mm_set1_epi32, _mm_setr_epi8, _mm_shuffle_epi8,
        _mm_storeu_si128, _mm_stream_si128,
    };

    debug_assert_eq!(dst.len(), src.len() * 4);
    let len = src.len();
    let mut i = 0;

    let align_off = dst.as_mut_ptr().align_offset(16);
    let aligned_stream = align_off != usize::MAX && align_off % 4 == 0;
    if aligned_stream && align_off > 0 {
        let head = (align_off / 4).min(len);
        while i < head {
            write_pixel_rgba(&mut dst[i * 4..(i + 1) * 4], src[i]);
            i += 1;
        }
    }

    let src_bytes = src.as_ptr().cast::<u8>();
    let dst_bytes = dst.as_mut_ptr().cast::<u8>();

    let idx = _mm_setr_epi8(2, 1, 0, 3, 6, 5, 4, 7, 10, 9, 8, 11, 14, 13, 12, 15);
    let alpha = _mm_set1_epi32(0xff00_0000_u32 as i32);

    while i + 16 <= len {
        let off = i * 4;
        // SAFETY: `off + 64 <= len * 4` so all loads and stores are in bounds; when
        // `aligned_stream` is true, `dst_bytes.add(off)` is 16-byte aligned for `_mm_stream_si128`.
        unsafe {
            let d0 = _mm_or_si128(
                _mm_shuffle_epi8(_mm_loadu_si128(src_bytes.add(off).cast::<__m128i>()), idx),
                alpha,
            );
            let d1 = _mm_or_si128(
                _mm_shuffle_epi8(
                    _mm_loadu_si128(src_bytes.add(off + 16).cast::<__m128i>()),
                    idx,
                ),
                alpha,
            );
            let d2 = _mm_or_si128(
                _mm_shuffle_epi8(
                    _mm_loadu_si128(src_bytes.add(off + 32).cast::<__m128i>()),
                    idx,
                ),
                alpha,
            );
            let d3 = _mm_or_si128(
                _mm_shuffle_epi8(
                    _mm_loadu_si128(src_bytes.add(off + 48).cast::<__m128i>()),
                    idx,
                ),
                alpha,
            );
            if aligned_stream {
                _mm_stream_si128(dst_bytes.add(off).cast::<__m128i>(), d0);
                _mm_stream_si128(dst_bytes.add(off + 16).cast::<__m128i>(), d1);
                _mm_stream_si128(dst_bytes.add(off + 32).cast::<__m128i>(), d2);
                _mm_stream_si128(dst_bytes.add(off + 48).cast::<__m128i>(), d3);
            } else {
                _mm_storeu_si128(dst_bytes.add(off).cast::<__m128i>(), d0);
                _mm_storeu_si128(dst_bytes.add(off + 16).cast::<__m128i>(), d1);
                _mm_storeu_si128(dst_bytes.add(off + 32).cast::<__m128i>(), d2);
                _mm_storeu_si128(dst_bytes.add(off + 48).cast::<__m128i>(), d3);
            }
        }
        i += 16;
    }
    while i + 4 <= len {
        let off = i * 4;
        // SAFETY: `off + 16 <= len * 4`.
        unsafe {
            let d0 = _mm_or_si128(
                _mm_shuffle_epi8(_mm_loadu_si128(src_bytes.add(off).cast::<__m128i>()), idx),
                alpha,
            );
            _mm_storeu_si128(dst_bytes.add(off).cast::<__m128i>(), d0);
        }
        i += 4;
    }

    for (&pixel, out) in src[i..].iter().zip(dst[i * 4..].chunks_exact_mut(4)) {
        write_pixel_rgba(out, pixel);
    }
}

#[cfg(all(
    target_arch = "x86_64",
    target_endian = "little",
    target_feature = "sse2"
))]
#[target_feature(enable = "sse2")]
unsafe fn copy_row_rgba_sse2(dst: &mut [MaybeUninit<u8>], src: &[u32]) {
    use std::arch::x86_64::{
        __m128i, _mm_and_si128, _mm_loadu_si128, _mm_or_si128, _mm_set1_epi32, _mm_slli_epi32,
        _mm_srli_epi32, _mm_storeu_si128, _mm_stream_si128,
    };

    debug_assert_eq!(dst.len(), src.len() * 4);
    let len = src.len();
    let mut i = 0;

    let align_off = dst.as_mut_ptr().align_offset(16);
    let aligned_stream = align_off != usize::MAX && align_off % 4 == 0;
    if aligned_stream && align_off > 0 {
        let head = (align_off / 4).min(len);
        while i < head {
            write_pixel_rgba(&mut dst[i * 4..(i + 1) * 4], src[i]);
            i += 1;
        }
    }

    let src_bytes = src.as_ptr().cast::<u8>();
    let dst_bytes = dst.as_mut_ptr().cast::<u8>();
    let mask_g = _mm_set1_epi32(0x0000_ff00_u32 as i32);
    let mask_r = _mm_set1_epi32(0x0000_00ff_u32 as i32);
    let mask_b = _mm_set1_epi32(0x00ff_0000_u32 as i32);
    let alpha = _mm_set1_epi32(0xff00_0000_u32 as i32);

    while i + 4 <= len {
        let off = i * 4;
        // SAFETY: `off + 16 <= len * 4`; `dst_bytes.add(off)` is 16-byte aligned if `aligned_stream`.
        unsafe {
            let s = _mm_loadu_si128(src_bytes.add(off).cast::<__m128i>());
            let r = _mm_and_si128(_mm_srli_epi32(s, 16), mask_r);
            let g = _mm_and_si128(s, mask_g);
            let b = _mm_and_si128(_mm_slli_epi32(s, 16), mask_b);
            let d = _mm_or_si128(_mm_or_si128(r, g), _mm_or_si128(b, alpha));
            if aligned_stream {
                _mm_stream_si128(dst_bytes.add(off).cast::<__m128i>(), d);
            } else {
                _mm_storeu_si128(dst_bytes.add(off).cast::<__m128i>(), d);
            }
        }
        i += 4;
    }

    for (&pixel, out) in src[i..].iter().zip(dst[i * 4..].chunks_exact_mut(4)) {
        write_pixel_rgba(out, pixel);
    }
}

/// Copies `src` (`0xXXRRGGBB` pixels) into `dst` (`BGRA_8888`, alpha `0xff`) on `x86_64` using
/// SSE2 + non-temporal stores (`movntdq`) on 16-byte aligned spans.
#[cfg(all(
    target_arch = "x86_64",
    target_endian = "little",
    target_feature = "sse2"
))]
#[inline]
fn copy_row_bgra(dst: &mut [MaybeUninit<u8>], src: &[u32]) {
    use std::arch::x86_64::{
        __m128i, _mm_loadu_si128, _mm_or_si128, _mm_set1_epi32, _mm_storeu_si128, _mm_stream_si128,
    };

    debug_assert_eq!(dst.len(), src.len() * 4);
    let len = src.len();
    let mut i = 0;

    let align_off = dst.as_mut_ptr().align_offset(16);
    let aligned_stream = align_off != usize::MAX && align_off % 4 == 0;
    if aligned_stream && align_off > 0 {
        let head = (align_off / 4).min(len);
        while i < head {
            write_pixel_bgra(&mut dst[i * 4..(i + 1) * 4], src[i]);
            i += 1;
        }
    }

    let src_bytes = src.as_ptr().cast::<u8>();
    let dst_bytes = dst.as_mut_ptr().cast::<u8>();

    // SAFETY: `x86_64` guarantees SSE2; all loads/stores are in bounds and 16-byte aligned when
    // `aligned_stream` is true.
    unsafe {
        let alpha = _mm_set1_epi32(0xff00_0000_u32 as i32);
        while i + 16 <= len {
            let off = i * 4;
            let d0 = _mm_or_si128(_mm_loadu_si128(src_bytes.add(off).cast::<__m128i>()), alpha);
            let d1 = _mm_or_si128(
                _mm_loadu_si128(src_bytes.add(off + 16).cast::<__m128i>()),
                alpha,
            );
            let d2 = _mm_or_si128(
                _mm_loadu_si128(src_bytes.add(off + 32).cast::<__m128i>()),
                alpha,
            );
            let d3 = _mm_or_si128(
                _mm_loadu_si128(src_bytes.add(off + 48).cast::<__m128i>()),
                alpha,
            );
            if aligned_stream {
                _mm_stream_si128(dst_bytes.add(off).cast::<__m128i>(), d0);
                _mm_stream_si128(dst_bytes.add(off + 16).cast::<__m128i>(), d1);
                _mm_stream_si128(dst_bytes.add(off + 32).cast::<__m128i>(), d2);
                _mm_stream_si128(dst_bytes.add(off + 48).cast::<__m128i>(), d3);
            } else {
                _mm_storeu_si128(dst_bytes.add(off).cast::<__m128i>(), d0);
                _mm_storeu_si128(dst_bytes.add(off + 16).cast::<__m128i>(), d1);
                _mm_storeu_si128(dst_bytes.add(off + 32).cast::<__m128i>(), d2);
                _mm_storeu_si128(dst_bytes.add(off + 48).cast::<__m128i>(), d3);
            }
            i += 16;
        }
        while i + 4 <= len {
            let off = i * 4;
            let d0 = _mm_or_si128(_mm_loadu_si128(src_bytes.add(off).cast::<__m128i>()), alpha);
            _mm_storeu_si128(dst_bytes.add(off).cast::<__m128i>(), d0);
            i += 4;
        }
    }

    for (&pixel, out) in src[i..].iter().zip(dst[i * 4..].chunks_exact_mut(4)) {
        write_pixel_bgra(out, pixel);
    }
}

/// Zero-swizzle non-temporal streaming copy for `BGRX_8888` on `x86_64`.
#[cfg(all(
    target_arch = "x86_64",
    target_endian = "little",
    target_feature = "sse2"
))]
#[inline]
fn copy_row_bgrx(dst: &mut [MaybeUninit<u8>], src: &[u32]) {
    use std::arch::x86_64::{__m128i, _mm_loadu_si128, _mm_storeu_si128, _mm_stream_si128};

    debug_assert_eq!(dst.len(), src.len() * 4);
    let len = src.len();
    let mut i = 0;

    let align_off = dst.as_mut_ptr().align_offset(16);
    let aligned_stream = align_off != usize::MAX && align_off % 4 == 0;
    if aligned_stream && align_off > 0 {
        let head = (align_off / 4).min(len);
        while i < head {
            write_pixel_bgrx(&mut dst[i * 4..(i + 1) * 4], src[i]);
            i += 1;
        }
    }

    let src_bytes = src.as_ptr().cast::<u8>();
    let dst_bytes = dst.as_mut_ptr().cast::<u8>();

    // SAFETY: `x86_64` guarantees SSE2; all loads/stores are in bounds and 16-byte aligned when
    // `aligned_stream` is true.
    unsafe {
        while i + 16 <= len {
            let off = i * 4;
            let d0 = _mm_loadu_si128(src_bytes.add(off).cast::<__m128i>());
            let d1 = _mm_loadu_si128(src_bytes.add(off + 16).cast::<__m128i>());
            let d2 = _mm_loadu_si128(src_bytes.add(off + 32).cast::<__m128i>());
            let d3 = _mm_loadu_si128(src_bytes.add(off + 48).cast::<__m128i>());
            if aligned_stream {
                _mm_stream_si128(dst_bytes.add(off).cast::<__m128i>(), d0);
                _mm_stream_si128(dst_bytes.add(off + 16).cast::<__m128i>(), d1);
                _mm_stream_si128(dst_bytes.add(off + 32).cast::<__m128i>(), d2);
                _mm_stream_si128(dst_bytes.add(off + 48).cast::<__m128i>(), d3);
            } else {
                _mm_storeu_si128(dst_bytes.add(off).cast::<__m128i>(), d0);
                _mm_storeu_si128(dst_bytes.add(off + 16).cast::<__m128i>(), d1);
                _mm_storeu_si128(dst_bytes.add(off + 32).cast::<__m128i>(), d2);
                _mm_storeu_si128(dst_bytes.add(off + 48).cast::<__m128i>(), d3);
            }
            i += 16;
        }
        while i + 4 <= len {
            let off = i * 4;
            let d0 = _mm_loadu_si128(src_bytes.add(off).cast::<__m128i>());
            _mm_storeu_si128(dst_bytes.add(off).cast::<__m128i>(), d0);
            i += 4;
        }
    }

    for (&pixel, out) in src[i..].iter().zip(dst[i * 4..].chunks_exact_mut(4)) {
        write_pixel_bgrx(out, pixel);
    }
}

/// Chunked 32-bit word swizzle into an L1-resident stack buffer followed by burst `memcpy`,
/// targeting `armv7-unknown-linux-ohos` (`REV` + `ROR` + `ORR` + libc burst copy) and any other
/// architecture without an explicit SIMD path above.
#[cfg(not(any(
    all(
        target_arch = "aarch64",
        target_endian = "little",
        target_feature = "neon"
    ),
    all(
        target_arch = "x86_64",
        target_endian = "little",
        target_feature = "sse2"
    ),
)))]
#[inline]
fn copy_row_rgba(dst: &mut [MaybeUninit<u8>], src: &[u32]) {
    let mut tmp = [0u32; 512];
    for (dst_chunk, src_chunk) in dst.chunks_mut(512 * 4).zip(src.chunks(512)) {
        let out = &mut tmp[..src_chunk.len()];
        for (d, &pixel) in out.iter_mut().zip(src_chunk) {
            #[cfg(target_endian = "little")]
            {
                *d = pixel.swap_bytes().rotate_right(8) | 0xff00_0000;
            }
            #[cfg(not(target_endian = "little"))]
            {
                let [b, g, r, _] = pixel.to_le_bytes();
                *d = u32::from_ne_bytes([r, g, b, 0xff]);
            }
        }
        // SAFETY: `out` is initialized for `src_chunk.len() * 4` bytes and disjoint from `dst_chunk`.
        unsafe {
            std::ptr::copy_nonoverlapping(
                out.as_ptr().cast::<MaybeUninit<u8>>(),
                dst_chunk.as_mut_ptr(),
                src_chunk.len() * 4,
            );
        }
    }
}

/// Chunked 32-bit word copy for `BGRA_8888` on `armv7a` and portable targets.
#[cfg(not(any(
    all(
        target_arch = "aarch64",
        target_endian = "little",
        target_feature = "neon"
    ),
    all(
        target_arch = "x86_64",
        target_endian = "little",
        target_feature = "sse2"
    ),
)))]
#[inline]
fn copy_row_bgra(dst: &mut [MaybeUninit<u8>], src: &[u32]) {
    let mut tmp = [0u32; 512];
    for (dst_chunk, src_chunk) in dst.chunks_mut(512 * 4).zip(src.chunks(512)) {
        let out = &mut tmp[..src_chunk.len()];
        for (d, &pixel) in out.iter_mut().zip(src_chunk) {
            #[cfg(target_endian = "little")]
            {
                *d = pixel | 0xff00_0000;
            }
            #[cfg(not(target_endian = "little"))]
            {
                let [b, g, r, _] = pixel.to_le_bytes();
                *d = u32::from_ne_bytes([b, g, r, 0xff]);
            }
        }
        // SAFETY: `out` is initialized for `src_chunk.len() * 4` bytes and disjoint from `dst_chunk`.
        unsafe {
            std::ptr::copy_nonoverlapping(
                out.as_ptr().cast::<MaybeUninit<u8>>(),
                dst_chunk.as_mut_ptr(),
                src_chunk.len() * 4,
            );
        }
    }
}

/// Direct `memcpy` for `BGRX_8888` on little-endian `armv7a` and portable targets.
#[cfg(not(any(
    all(
        target_arch = "aarch64",
        target_endian = "little",
        target_feature = "neon"
    ),
    all(
        target_arch = "x86_64",
        target_endian = "little",
        target_feature = "sse2"
    ),
)))]
#[inline]
fn copy_row_bgrx(dst: &mut [MaybeUninit<u8>], src: &[u32]) {
    debug_assert_eq!(dst.len(), src.len() * 4);
    #[cfg(target_endian = "little")]
    // SAFETY: `src` is initialized for `src.len() * 4` bytes and disjoint from `dst`.
    unsafe {
        std::ptr::copy_nonoverlapping(
            src.as_ptr().cast::<MaybeUninit<u8>>(),
            dst.as_mut_ptr(),
            src.len() * 4,
        );
    }
    #[cfg(not(target_endian = "little"))]
    copy_row_bgra(dst, src);
}

#[inline]
fn finish_streaming_stores() {
    #[cfg(all(
        target_arch = "x86_64",
        target_endian = "little",
        target_feature = "sse2"
    ))]
    // SAFETY: `x86_64` guarantees SSE2 `_mm_sfence` to order non-temporal stores before unmap.
    unsafe {
        std::arch::x86_64::_mm_sfence();
    }
    #[cfg(all(
        target_arch = "aarch64",
        target_endian = "little",
        target_feature = "neon"
    ))]
    std::sync::atomic::fence(std::sync::atomic::Ordering::Release);
}

fn copy_rect(
    dst_bytes: &mut [MaybeUninit<u8>],
    src_pixels: &[u32],
    width: usize,
    stride_bytes: usize,
    rect: PixelBox,
    mode: PixelCopyMode,
) {
    let row_pixels = rect.x1 - rect.x0;
    let row_bytes = row_pixels * 4;
    let x_byte_off = rect.x0 * 4;
    for y in rect.y0..rect.y1 {
        let src_start = y * width + rect.x0;
        let dst_start = y * stride_bytes + x_byte_off;
        let input = &src_pixels[src_start..src_start + row_pixels];
        let output = &mut dst_bytes[dst_start..dst_start + row_bytes];
        match mode {
            PixelCopyMode::Rgba => copy_row_rgba(output, input),
            PixelCopyMode::Bgra => copy_row_bgra(output, input),
            PixelCopyMode::Bgrx => copy_row_bgrx(output, input),
        }
    }
}

fn copy_damage_rects(
    dst_bytes: &mut [MaybeUninit<u8>],
    src_pixels: &[u32],
    width: usize,
    stride_bytes: usize,
    rects: &[PixelBox],
    mode: PixelCopyMode,
) {
    for &rect in rects {
        copy_rect(dst_bytes, src_pixels, width, stride_bytes, rect, mode);
    }
    finish_streaming_stores();
}

/// Progressive negotiation state for preferred zero-swizzle pixel format (`BGRA_8888`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BufferConfigStage {
    /// Requested `BGRA_8888` so little-endian `0xXXRRGGBB` streams without R/B channel swizzle.
    PreferredBgra,
    /// Restored the window's original pixel format (typically `RGBA_8888`).
    Original,
    /// Confirmed working on at least one buffer request and map.
    Confirmed,
}

enum PresentAttemptError {
    /// Recoverable during initial format negotiation before any frame has succeeded.
    Negotiable(SoftBufferError),
    /// Non-negotiable error returned directly to the caller.
    Fatal(SoftBufferError),
}

#[inline]
fn pixels_as_u32(pixels: &[Pixel]) -> &[u32] {
    const _: () = {
        assert!(std::mem::size_of::<Pixel>() == std::mem::size_of::<u32>());
        assert!(std::mem::align_of::<Pixel>() == std::mem::align_of::<u32>());
    };
    // SAFETY: `Pixel` is `#[repr(C), repr(align(4))]` with four `u8` fields (`b, g, r, a` on
    // OpenHarmony, matching little-endian `0xAARRGGBB` `u32` layout) and no padding bytes.
    unsafe { std::slice::from_raw_parts(pixels.as_ptr().cast::<u32>(), pixels.len()) }
}

/// Non-generic swapchain and backing-buffer state shared with [`BufferImpl`].
struct OpenHarmonyState {
    native_window: NativeWindow,
    /// Configured buffer size (`width`, `height`) set via [`SurfaceInterface::configure`].
    size: Option<(NonZeroU32, NonZeroU32)>,
    /// Persistent backing buffer so callers can perform incremental updates
    /// (`age() == 1`) instead of repainting every pixel each frame.
    buffer: Vec<Pixel>,
    /// Whether `buffer` holds the last successfully presented frame.
    buffer_presented: bool,
    /// Per-swapchain-slot dirty region tracker keyed by `NativeWindowBuffer::seq_num`.
    slots: SlotRing,
    /// Original window pixel format recorded before requesting `BGRA_8888`, for fallback.
    orig_format: Option<NativeBufferFormat>,
    config_stage: BufferConfigStage,
}

impl fmt::Debug for OpenHarmonyState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenHarmonyState")
            .field("native_window", &self.native_window.raw())
            .field("size", &self.size)
            .field("buffer_presented", &self.buffer_presented)
            .field("config_stage", &self.config_stage)
            .finish_non_exhaustive()
    }
}

/// The handle to a window for software buffering.
pub struct OpenHarmonyImpl<D, W> {
    state: OpenHarmonyState,
    window: W,
    _display: PhantomData<D>,
}

impl<D, W: fmt::Debug> fmt::Debug for OpenHarmonyImpl<D, W> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenHarmonyImpl")
            .field("native_window", &self.state.native_window.raw())
            .field("window", &self.window)
            .field("size", &self.state.size)
            .field("buffer_presented", &self.state.buffer_presented)
            .field("config_stage", &self.state.config_stage)
            .finish_non_exhaustive()
    }
}

impl OpenHarmonyState {
    fn apply_initial_tuning(&mut self) {
        if let Ok(format) = self.native_window.format() {
            if format != NativeBufferFormat::BUTT {
                self.orig_format = Some(format);
            }
        }

        // Prefer `BGRA_8888` so little-endian `0xXXRRGGBB` pixels stream with zero channel
        // swizzle (while keeping the window's default DMA-BUF usage/heap untouched).
        if self.orig_format == Some(NativeBufferFormat::BGRA_8888) {
            self.config_stage = BufferConfigStage::Original;
        } else if self
            .native_window
            .set_format(NativeBufferFormat::BGRA_8888)
            .is_ok()
        {
            self.config_stage = BufferConfigStage::PreferredBgra;
        } else {
            self.config_stage = BufferConfigStage::Original;
        }
    }

    fn advance_fallback_config(&mut self) -> bool {
        match self.config_stage {
            BufferConfigStage::PreferredBgra => {
                self.slots.clear();
                if let Some(orig_format) = self.orig_format {
                    let _ = self.native_window.set_format(orig_format);
                }
                self.config_stage = BufferConfigStage::Original;
                true
            }
            BufferConfigStage::Original | BufferConfigStage::Confirmed => false,
        }
    }

    fn present_buffer(&mut self, age: u8, damage: Option<&[Rect]>) -> Result<(), SoftBufferError> {
        let (width, height) = self.size.ok_or_else(|| {
            SoftBufferError::PlatformError(
                Some("Must set size of surface before calling `present()`".to_owned()),
                None,
            )
        })?;
        let width_usize = width.get() as usize;
        let height_usize = height.get() as usize;
        let full = PixelBox::full(width_usize, height_usize);

        let frame_damage = match (age, damage) {
            (0, _) | (_, None) => DamageAccum::full(width_usize, height_usize),
            (_, Some(rects)) => {
                let mut acc = DamageAccum::EMPTY;
                for &rect in rects {
                    if let Some(clamped) =
                        PixelBox::from_damage_rect(rect, width_usize, height_usize)
                    {
                        acc.add(clamped);
                    }
                }
                acc
            }
        };

        loop {
            match self.try_present_once(width, height, full, &frame_damage) {
                Ok(()) => return Ok(()),
                Err(PresentAttemptError::Negotiable(err)) => {
                    if !self.advance_fallback_config() {
                        return Err(err);
                    }
                }
                Err(PresentAttemptError::Fatal(err)) => return Err(err),
            }
        }
    }

    fn try_present_once(
        &mut self,
        width: NonZeroU32,
        height: NonZeroU32,
        full: PixelBox,
        frame_damage: &DamageAccum,
    ) -> Result<(), PresentAttemptError> {
        let width_usize = width.get() as usize;
        let height_usize = height.get() as usize;

        // `request_buffer_unmapped()` aborts automatically on drop if any check below fails,
        // avoiding both uninitialized flushes and redundant `Map`/`Unmap` when damage is empty.
        let mut window_buf = self
            .native_window
            .request_buffer_unmapped()
            .swbuf_err("Failed to request native window buffer")
            .map_err(PresentAttemptError::Negotiable)?;

        if window_buf.width() != width_usize || window_buf.height() != height_usize {
            let actual_w = window_buf.width();
            let actual_h = window_buf.height();
            let _ = window_buf.abort();
            self.slots.clear();
            let _ = self
                .native_window
                .set_buffer_geometry(width.get() as i32, height.get() as i32);
            return Err(PresentAttemptError::Fatal(SoftBufferError::PlatformError(
                Some(format!(
                    "Native window buffer size {actual_w}x{actual_h} did not match surface size {width}x{height}"
                )),
                None,
            )));
        }

        let format = window_buf.format();
        let Some(copy_mode) = PixelCopyMode::from_format(format) else {
            let _ = window_buf.abort();
            return Err(PresentAttemptError::Negotiable(
                SoftBufferError::PlatformError(
                    Some(format!(
                        "Unsupported OpenHarmony native buffer format {format:?}"
                    )),
                    None,
                ),
            ));
        };

        let stride_bytes = window_buf.stride_bytes();
        let width_bytes = width_usize * 4;
        let Some(expected_bytes) = stride_bytes.checked_mul(height_usize) else {
            return Err(PresentAttemptError::Fatal(SoftBufferError::PlatformError(
                Some("Native window buffer byte size overflow".to_owned()),
                None,
            )));
        };
        if stride_bytes < width_bytes || stride_bytes % 4 != 0 || expected_bytes == 0 {
            return Err(PresentAttemptError::Fatal(SoftBufferError::PlatformError(
                Some(format!(
                    "Native window buffer layout mismatch: stride_bytes={stride_bytes} width_bytes={width_bytes}"
                )),
                None,
            )));
        }

        let seq_num = window_buf.seq_num();
        let copy_damage = self.slots.preview_copy(seq_num, format, frame_damage, full);

        if !copy_damage.is_empty() {
            let dst_bytes = window_buf
                .try_bytes()
                .swbuf_err("Failed to map native window buffer bytes")
                .map_err(PresentAttemptError::Negotiable)?;
            if dst_bytes.len() < expected_bytes {
                return Err(PresentAttemptError::Fatal(SoftBufferError::PlatformError(
                    Some(format!(
                        "Native window buffer layout mismatch: len={} expected>={expected_bytes}",
                        dst_bytes.len()
                    )),
                    None,
                )));
            }
            copy_damage_rects(
                &mut dst_bytes[..expected_bytes],
                pixels_as_u32(&self.buffer),
                width_usize,
                stride_bytes,
                copy_damage.as_slice(),
                copy_mode,
            );
        }

        let mut region_rects = [Region {
            x: 0,
            y: 0,
            w: 0,
            h: 0,
        }; MAX_DAMAGE_RECTS];
        let flush_rects: &[Region] =
            if frame_damage.is_empty() || frame_damage.is_full(width_usize, height_usize) {
                &[]
            } else {
                let mut count = 0;
                let mut all_valid = true;
                for src in frame_damage.as_slice() {
                    if let Some(region) = region_from_top_left(
                        src.x0 as i32,
                        src.y0 as i32,
                        (src.x1 - src.x0) as u32,
                        (src.y1 - src.y0) as u32,
                        height_usize,
                    ) {
                        region_rects[count] = region;
                        count += 1;
                    } else {
                        all_valid = false;
                        break;
                    }
                }
                if all_valid {
                    &region_rects[..count]
                } else {
                    &[]
                }
            };

        window_buf
            .flush_with_damage(flush_rects)
            .swbuf_err("Failed to flush native window buffer")
            .map_err(PresentAttemptError::Fatal)?;

        self.config_stage = BufferConfigStage::Confirmed;
        self.slots.commit(seq_num, format, frame_damage);
        self.buffer_presented = true;
        Ok(())
    }
}

impl<D: HasDisplayHandle, W: HasWindowHandle> SurfaceInterface<D, W> for OpenHarmonyImpl<D, W> {
    type Context = D;
    type Buffer<'surface>
        = BufferImpl<'surface>
    where
        Self: 'surface;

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

        let mut state = OpenHarmonyState {
            native_window,
            size: None,
            buffer: Vec::new(),
            buffer_presented: false,
            slots: SlotRing::default(),
            orig_format: None,
            config_stage: BufferConfigStage::Original,
        };
        state.apply_initial_tuning();
        Ok(Self {
            state,
            window,
            _display: PhantomData,
        })
    }

    #[inline]
    fn window(&self) -> &W {
        &self.window
    }

    #[inline]
    fn supports_alpha_mode(&self, alpha_mode: AlphaMode) -> bool {
        matches!(alpha_mode, AlphaMode::Opaque | AlphaMode::Ignored)
    }

    fn configure(
        &mut self,
        width: NonZeroU32,
        height: NonZeroU32,
        _alpha_mode: AlphaMode,
    ) -> Result<(), SoftBufferError> {
        let (width_i32, height_i32) = (|| {
            let width_i32 = NonZeroI32::try_from(width).ok()?;
            let height_i32 = NonZeroI32::try_from(height).ok()?;
            width.get().checked_mul(4)?;
            let w = usize::try_from(width.get()).ok()?;
            let h = usize::try_from(height.get()).ok()?;
            w.checked_mul(h)?;
            w.checked_mul(4)?;
            Some((width_i32, height_i32))
        })()
        .ok_or(SoftBufferError::SizeOutOfRange { width, height })?;

        if self.state.size == Some((width, height)) {
            return Ok(());
        }

        self.state
            .native_window
            .set_buffer_geometry(width_i32.get(), height_i32.get())
            .swbuf_err("Failed to set buffer geometry on NativeWindow")?;

        self.state.size = Some((width, height));
        self.state.buffer_presented = false;
        self.state.slots.clear();
        Ok(())
    }

    fn next_buffer(&mut self, _alpha_mode: AlphaMode) -> Result<BufferImpl<'_>, SoftBufferError> {
        let (width, height) = self.state.size.ok_or_else(|| {
            SoftBufferError::PlatformError(
                Some("Must set size of surface before calling `next_buffer()`".to_owned()),
                None,
            )
        })?;
        let len = width.get() as usize * height.get() as usize;
        if self.state.buffer.len() != len {
            self.state.buffer.resize(len, Pixel::INIT);
            self.state.buffer_presented = false;
        }
        let age = if self.state.buffer_presented { 1 } else { 0 };
        if age == 0 {
            self.state.slots.clear();
        }
        // Mark invalid until `present()` succeeds so dropping `BufferImpl` without presenting
        // never leaves a stale `age() == 1` or stale swapchain slot cache on the next call.
        self.state.buffer_presented = false;

        Ok(BufferImpl {
            state: &mut self.state,
            width,
            height,
            age,
        })
    }

    /// Fetch the buffer from the window.
    fn fetch(&mut self) -> Result<Vec<Pixel>, SoftBufferError> {
        Err(SoftBufferError::Unimplemented)
    }
}

#[derive(Debug)]
pub struct BufferImpl<'surface> {
    state: &'surface mut OpenHarmonyState,
    width: NonZeroU32,
    height: NonZeroU32,
    age: u8,
}

impl BufferInterface for BufferImpl<'_> {
    #[inline]
    fn byte_stride(&self) -> NonZeroU32 {
        NonZeroU32::new(self.width.get() * 4).unwrap()
    }

    #[inline]
    fn width(&self) -> NonZeroU32 {
        self.width
    }

    #[inline]
    fn height(&self) -> NonZeroU32 {
        self.height
    }

    #[inline]
    fn pixels_mut(&mut self) -> &mut [Pixel] {
        &mut self.state.buffer
    }

    #[inline]
    fn age(&self) -> u8 {
        self.age
    }

    fn present_with_damage(self, damage: &[Rect]) -> Result<(), SoftBufferError> {
        self.state.present_buffer(self.age, Some(damage))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_src(width: usize, height: usize) -> Vec<u32> {
        (0..width * height)
            .map(|i| {
                let r = ((i * 37 + 11) & 0xff) as u32;
                let g = ((i * 73 + 29) & 0xff) as u32;
                let b = ((i * 19 + 7) & 0xff) as u32;
                let a = ((i * 13 + 5) & 0xff) as u32;
                (a << 24) | (r << 16) | (g << 8) | b
            })
            .collect()
    }

    fn verify_rect_copy(
        width: usize,
        height: usize,
        stride: usize,
        dst_align_shift: usize,
        rect: PixelBox,
        mode: PixelCopyMode,
    ) {
        let src = make_src(width, height);
        let stride_bytes = stride * 4;
        let sentinel = 0xaa_u8;
        let mut backing =
            vec![MaybeUninit::<u8>::new(sentinel); dst_align_shift + stride_bytes * height];
        let dst = &mut backing[dst_align_shift..dst_align_shift + stride_bytes * height];

        copy_damage_rects(dst, &src, width, stride_bytes, &[rect], mode);

        for y in 0..height {
            let row = &dst[y * stride_bytes..y * stride_bytes + width * 4];
            for x in 0..width {
                // SAFETY: every byte in `dst` was initialized with `sentinel` before copy.
                let actual = unsafe {
                    [
                        row[x * 4].assume_init(),
                        row[x * 4 + 1].assume_init(),
                        row[x * 4 + 2].assume_init(),
                        row[x * 4 + 3].assume_init(),
                    ]
                };
                if x >= rect.x0 && x < rect.x1 && y >= rect.y0 && y < rect.y1 {
                    let [b, g, r, a] = src[y * width + x].to_le_bytes();
                    let expected = match mode {
                        PixelCopyMode::Rgba => [r, g, b, 0xff],
                        PixelCopyMode::Bgra => [b, g, r, 0xff],
                        PixelCopyMode::Bgrx => {
                            if cfg!(target_endian = "little") {
                                [b, g, r, a]
                            } else {
                                [b, g, r, 0xff]
                            }
                        }
                    };
                    assert_eq!(
                        actual, expected,
                        "mismatch at ({x},{y}) w={width} mode={mode:?} rect={rect:?}"
                    );
                } else {
                    assert_eq!(
                        actual, [sentinel; 4],
                        "outside rect mutated at ({x},{y}) rect={rect:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn copy_rect_all_modes_widths_and_alignments() {
        for &mode in &[
            PixelCopyMode::Rgba,
            PixelCopyMode::Bgra,
            PixelCopyMode::Bgrx,
        ] {
            for &align_shift in &[0, 4, 8, 12] {
                for &width in &[1, 3, 4, 15, 16, 17, 31, 32, 33, 65, 520] {
                    verify_rect_copy(
                        width,
                        3,
                        width + 2,
                        align_shift,
                        PixelBox::full(width, 3),
                        mode,
                    );
                }
                // Sub-rectangle with unaligned x0 and odd width.
                verify_rect_copy(
                    70,
                    6,
                    74,
                    align_shift,
                    PixelBox {
                        x0: 3,
                        y0: 1,
                        x1: 56,
                        y1: 5,
                    },
                    mode,
                );
            }
        }
    }

    #[test]
    fn slot_ring_accumulates_per_buffer_damage_for_triple_buffering() {
        let mut ring = SlotRing::default();
        let full = PixelBox::full(100, 100);
        let fmt = NativeBufferFormat::BGRA_8888;

        let mut d1 = DamageAccum::EMPTY;
        d1.add(PixelBox {
            x0: 0,
            y0: 0,
            x1: 100,
            y1: 100,
        });
        assert_eq!(ring.preview_copy(1, fmt, &d1, full).as_slice(), &[full]);
        ring.commit(1, fmt, &d1);

        let mut d2 = DamageAccum::EMPTY;
        d2.add(PixelBox {
            x0: 10,
            y0: 10,
            x1: 20,
            y1: 20,
        });
        // Unseen slot 2 must get a full copy.
        assert_eq!(ring.preview_copy(2, fmt, &d2, full).as_slice(), &[full]);
        ring.commit(2, fmt, &d2);

        let mut d3 = DamageAccum::EMPTY;
        d3.add(PixelBox {
            x0: 60,
            y0: 60,
            x1: 70,
            y1: 70,
        });
        // Unseen slot 3 must get a full copy.
        assert_eq!(ring.preview_copy(3, fmt, &d3, full).as_slice(), &[full]);
        ring.commit(3, fmt, &d3);

        // Returning to slot 1: it missed d2 and d3, plus current frame d4.
        let mut d4 = DamageAccum::EMPTY;
        d4.add(PixelBox {
            x0: 15,
            y0: 15,
            x1: 25,
            y1: 25,
        });
        let to_copy = ring.preview_copy(1, fmt, &d4, full);
        // d2 (10..20) and d4 (15..25) overlap and merge into 10..25; d3 (60..70) stays disjoint.
        assert_eq!(to_copy.as_slice().len(), 2);
        assert!(to_copy.as_slice().contains(&PixelBox {
            x0: 10,
            y0: 10,
            x1: 25,
            y1: 25,
        }));
        assert!(to_copy.as_slice().contains(&PixelBox {
            x0: 60,
            y0: 60,
            x1: 70,
            y1: 70,
        }));
        ring.commit(1, fmt, &d4);

        // Returning to slot 1 immediately with empty damage requires zero copies.
        assert!(ring
            .preview_copy(1, fmt, &DamageAccum::EMPTY, full)
            .is_empty());
    }
}
