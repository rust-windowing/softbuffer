//! Softbuffer implementation using CoreGraphics.
use crate::error::InitError;
use crate::{backend_interface::*, AlphaMode};
use crate::{Pixel, Rect, SoftBufferError};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Bool, ProtocolObject};
use objc2::{define_class, msg_send, AllocAnyThread, DefinedClass, MainThreadMarker, Message};
use objc2_core_foundation::{CFMutableDictionary, CFNumber, CFRetained, CFString, CFType, CGPoint};
use objc2_core_graphics::CGColorSpace;
use objc2_foundation::{
    ns_string, NSDictionary, NSKeyValueChangeKey, NSKeyValueChangeNewKey,
    NSKeyValueObservingOptions, NSNull, NSNumber, NSObject, NSObjectNSKeyValueObserverRegistration,
    NSString, NSValue,
};
use objc2_io_surface::{
    kIOSurfaceBytesPerElement, kIOSurfaceCacheMode, kIOSurfaceColorSpace, kIOSurfaceHeight,
    kIOSurfaceMapWriteCombineCache, kIOSurfacePixelFormat, kIOSurfaceWidth, IOSurfaceLockOptions,
    IOSurfaceRef,
};
use objc2_quartz_core::{kCAGravityTopLeft, CALayer, CATransaction};
use raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawWindowHandle};

use std::ffi::c_void;
use std::marker::PhantomData;
use std::mem::{size_of, ManuallyDrop};
use std::num::NonZeroU32;
use std::ops::Deref;
use std::ptr;
use std::slice;

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "SoftbufferObserver"]
    #[ivars = SendCALayer]
    #[derive(Debug)]
    struct Observer;

    /// NSKeyValueObserving
    impl Observer {
        #[unsafe(method(observeValueForKeyPath:ofObject:change:context:))]
        fn observe_value(
            &self,
            key_path: Option<&NSString>,
            _object: Option<&AnyObject>,
            change: Option<&NSDictionary<NSKeyValueChangeKey, AnyObject>>,
            _context: *mut c_void,
        ) {
            self.update(key_path, change);
        }
    }
);

impl Observer {
    fn new(layer: &CALayer) -> Retained<Self> {
        let this = Self::alloc().set_ivars(SendCALayer(layer.retain()));
        unsafe { msg_send![super(this), init] }
    }

    fn update(
        &self,
        key_path: Option<&NSString>,
        change: Option<&NSDictionary<NSKeyValueChangeKey, AnyObject>>,
    ) {
        let layer = self.ivars();

        let change =
            change.expect("requested a change dictionary in `addObserver`, but none was provided");
        let new = change
            .objectForKey(unsafe { NSKeyValueChangeNewKey })
            .expect("requested change dictionary did not contain `NSKeyValueChangeNewKey`");

        // NOTE: Setting these values usually causes a quarter second animation to occur, which is
        // undesirable.
        //
        // However, since we're setting them inside an observer, there already is a transaction
        // ongoing, and as such we don't need to wrap this in a `CATransaction` ourselves.

        if key_path == Some(ns_string!("contentsScale")) {
            let new = new.downcast::<NSNumber>().unwrap();
            let scale_factor = new.as_cgfloat();

            // Set the scale factor of the layer to match the root layer when it changes (e.g. if
            // moved to a different monitor, or monitor settings changed).
            layer.setContentsScale(scale_factor);
        } else if key_path == Some(ns_string!("bounds")) {
            let new = new.downcast::<NSValue>().unwrap();
            let bounds = new.get_rect().expect("new bounds value was not CGRect");

            // Set `bounds` and `position` so that the new layer is inside the superlayer.
            //
            // This differs from just setting the `bounds`, as it also takes into account any
            // translation that the superlayer may have that we'd want to preserve.
            layer.setFrame(bounds);
        } else {
            panic!("unknown observed keypath {key_path:?}");
        }
    }
}

#[derive(Debug)]
pub struct CGImpl<D, W> {
    /// Our layer.
    layer: SendCALayer,
    /// The layer that our layer was created from.
    ///
    /// Can also be retrieved from `layer.superlayer()`.
    root_layer: SendCALayer,
    observer: Retained<Observer>,
    color_space: CFRetained<CGColorSpace>,
    /// The buffers that we may render into.
    ///
    /// We don't get any feedback from QuartzCore about when it's done using a buffer, other than
    /// the IOSurface's `is_in_use` (which is a weak signal). Three buffers should be enough, though
    /// theoretically there might be cases where QuartzCore would have a multi-stage pipeline where
    /// it processes the surface in more steps (and such things might change depending on OS
    /// version), so more are made while it holds these, up to [`MAX_BUFFERS`], and let go of again
    /// once they have gone unused for a while.
    ///
    /// Anecdotally, if the user renders 3 times within a single frame (which they probably
    /// shouldn't do, but would be safe), we end up needing 5 buffers.
    ///
    /// Note that having more buffers here shouldn't add any presentation delay, since we still go
    /// directly from drawing to the back buffer and presenting the front buffer.
    ///
    /// <https://github.com/commercial-emacs/commercial-emacs/blob/68f5a28a316ea0c553d4274ce86e95fc4a5a701a/src/nsterm.m#L10552-L10571>
    buffers: Vec<Buffer>,
    /// The width of the current buffers.
    width: u32,
    /// The height of the current buffers.
    height: u32,
    window_handle: W,
    _display: PhantomData<D>,
}

impl<D, W> Drop for CGImpl<D, W> {
    fn drop(&mut self) {
        // SAFETY: Registered in `new`, must be removed before the observer is deallocated.
        unsafe {
            self.root_layer
                .removeObserver_forKeyPath(&self.observer, ns_string!("contentsScale"));
            self.root_layer
                .removeObserver_forKeyPath(&self.observer, ns_string!("bounds"));
        }

        // Remove the layer we created from the root layer.
        self.layer.removeFromSuperlayer();
    }
}

impl<D: HasDisplayHandle, W: HasWindowHandle> SurfaceInterface<D, W> for CGImpl<D, W> {
    type Context = D;
    type Buffer<'surface>
        = BufferImpl<'surface>
    where
        Self: 'surface;

    fn new(window_src: W, _display: &D) -> Result<Self, InitError<W>> {
        // `NSView`/`UIView` can only be accessed from the main thread.
        let _mtm = MainThreadMarker::new().ok_or(SoftBufferError::PlatformError(
            Some("can only access Core Graphics handles from the main thread".to_string()),
            None,
        ))?;

        let root_layer = match window_src.window_handle()?.as_raw() {
            RawWindowHandle::AppKit(handle) => {
                // SAFETY: The pointer came from `WindowHandle`, which ensures that the
                // `AppKitWindowHandle` contains a valid pointer to an `NSView`.
                //
                // We use `NSObject` here to avoid importing `objc2-app-kit`.
                let view: &NSObject = unsafe { handle.ns_view.cast().as_ref() };

                // Force the view to become layer backed
                let _: () = unsafe { msg_send![view, setWantsLayer: Bool::YES] };

                // SAFETY: `-[NSView layer]` returns an optional `CALayer`
                let layer: Option<Retained<CALayer>> = unsafe { msg_send![view, layer] };
                layer.expect("failed making the view layer-backed")
            }
            RawWindowHandle::UiKit(handle) => {
                // SAFETY: The pointer came from `WindowHandle`, which ensures that the
                // `UiKitWindowHandle` contains a valid pointer to an `UIView`.
                //
                // We use `NSObject` here to avoid importing `objc2-ui-kit`.
                let view: &NSObject = unsafe { handle.ui_view.cast().as_ref() };

                // SAFETY: `-[UIView layer]` returns `CALayer`
                let layer: Retained<CALayer> = unsafe { msg_send![view, layer] };
                layer
            }
            _ => return Err(InitError::Unsupported(window_src)),
        };

        // Add a sublayer, to avoid interfering with the root layer, since setting the contents of
        // e.g. a view-controlled layer is brittle.
        //
        // This layer is removed from the root layer when the surface is `Drop`ped.
        let layer = CALayer::new();
        root_layer.addSublayer(&layer);

        // Set the anchor point and geometry. Softbuffer's uses a coordinate system with the origin
        // in the top-left corner.
        //
        // NOTE: This doesn't really matter unless we start modifying the `position` of our layer
        // ourselves, but it's nice to have in place.
        layer.setAnchorPoint(CGPoint::new(0.0, 0.0));
        layer.setGeometryFlipped(true);

        // Do not use auto-resizing mask.
        //
        // This is done to work around a bug in macOS 14 and above, where views using auto layout
        // may end up setting fractional values as the bounds, and that in turn doesn't propagate
        // properly through the auto-resizing mask and with contents gravity.
        //
        // Instead, we keep the bounds of the layer in sync with the root layer using an observer,
        // see below.
        //
        // layer.setAutoresizingMask(kCALayerHeightSizable | kCALayerWidthSizable);

        let observer = Observer::new(&layer);
        // Observe changes to the root layer's bounds and scale factor, and apply them to our layer.
        //
        // The previous implementation updated the scale factor inside `resize`, but this works
        // poorly with transactions, and is generally inefficient. Instead, we update the scale
        // factor only when needed because the super layer's scale factor changed.
        //
        // Note that inherent in this is an explicit design decision: We control the `bounds` and
        // `contentsScale` of the layer directly, and instead let the `resize` call that the user
        // controls only be the size of the underlying buffer.
        //
        // SAFETY: Observer deregistered in `Drop` before the observer object is deallocated.
        unsafe {
            root_layer.addObserver_forKeyPath_options_context(
                &observer,
                ns_string!("contentsScale"),
                NSKeyValueObservingOptions::New | NSKeyValueObservingOptions::Initial,
                ptr::null_mut(),
            );
            root_layer.addObserver_forKeyPath_options_context(
                &observer,
                ns_string!("bounds"),
                NSKeyValueObservingOptions::New | NSKeyValueObservingOptions::Initial,
                ptr::null_mut(),
            );
        }

        // Set the content so that it is placed in the top-left corner if it does not have the same
        // size as the surface itself.
        //
        // TODO(madsmtm): Consider changing this to `kCAGravityResize` to stretch the content if
        // resized to something that doesn't fit, see #177.
        layer.setContentsGravity(unsafe { kCAGravityTopLeft });

        // Default alpha mode is opaque.
        layer.setOpaque(true);

        // The CALayer has a default action associated with a change in the layer contents, causing
        // a quarter second fade transition to happen every time a new buffer is applied.
        //
        // We avoid this by setting the action for the "contents" key to NULL.
        //
        // TODO(madsmtm): Do we want to do the same for bounds/contentsScale for smoother resizing?
        layer.setActions(Some(&NSDictionary::from_slices(
            &[ns_string!("contents")],
            &[ProtocolObject::from_ref(&*NSNull::null())],
        )));

        // The color space we're using. Initialize it here to reduce work later on.
        // TODO: Allow setting this to something else?
        let color_space = CGColorSpace::new_device_rgb().unwrap();

        // Grab initial width and height from the layer (whose properties have just been initialized
        // by the observer using `NSKeyValueObservingOptionInitial`).
        let size = layer.bounds().size;
        let scale_factor = layer.contentsScale();
        let width = (size.width * scale_factor) as u32;
        let height = (size.height * scale_factor) as u32;

        // FIXME(madsmtm): Allow setting this:
        // https://github.com/rust-windowing/softbuffer/pull/320
        let write_combine_cache = false;
        let properties = Buffer::properties(
            width,
            height,
            kCVPixelFormatType_32BGRA,
            4,
            write_combine_cache,
        );
        // This is triple-buffered because that's what QuartzCore / the compositor seems to require:
        // - The front buffer is what's currently assigned to `CALayer.contents`, and was submitted
        //   to the compositor in the previous iteration of the run loop.
        // - The middle buffer is what the compositor is currently drawing from (assuming a 1 frame
        //   delay).
        // - The back buffer is what we'll be drawing into.
        //
        // TODO: Would it ever make sense to control this so it's just double-buffered?
        let buffers = vec![
            Buffer::new(&properties),
            Buffer::new(&properties),
            Buffer::new(&properties),
        ];
        for buffer in &buffers {
            buffer.set_color_space(&color_space);
        }

        Ok(Self {
            layer: SendCALayer(layer),
            root_layer: SendCALayer(root_layer),
            observer,
            color_space,
            buffers,
            width,
            height,
            _display: PhantomData,
            window_handle: window_src,
        })
    }

    #[inline]
    fn window(&self) -> &W {
        &self.window_handle
    }

    #[inline]
    fn supports_alpha_mode(&self, alpha_mode: AlphaMode) -> bool {
        // IOSurface doesn't support `Ignored` nor `Postmultiplied`.
        matches!(alpha_mode, AlphaMode::Opaque | AlphaMode::Premultiplied)
    }

    fn configure(
        &mut self,
        width: NonZeroU32,
        height: NonZeroU32,
        alpha_mode: AlphaMode,
    ) -> Result<(), SoftBufferError> {
        let opaque = match alpha_mode {
            AlphaMode::Opaque => true,
            AlphaMode::Premultiplied => false,
            AlphaMode::Ignored | AlphaMode::Postmultiplied => {
                unreachable!("unsupported alpha mode")
            }
        };
        self.layer.setOpaque(opaque);
        // TODO: Set opaque-ness on root layer too? Is that our responsibility, or Winit's?
        // self.root_layer.setOpaque(opaque);

        let width = width.get();
        let height = height.get();

        // TODO: Is this check desirable?
        if self.width == width && self.height == height {
            return Ok(());
        }

        // Recreate buffers. It's fine to release the old ones, `CALayer.contents` and/or the
        // compositor is going to keep a reference if they're still in use.
        let properties = Buffer::properties(
            width,
            height,
            kCVPixelFormatType_32BGRA,
            4,
            false, // write_combine_cache
        );
        self.buffers = vec![
            Buffer::new(&properties),
            Buffer::new(&properties),
            Buffer::new(&properties),
        ];
        for buffer in &self.buffers {
            buffer.set_color_space(&self.color_space);
        }
        self.width = width;
        self.height = height;

        Ok(())
    }

    fn next_buffer(&mut self, _alpha_mode: AlphaMode) -> Result<BufferImpl<'_>, SoftBufferError> {
        // If the back buffer might be in use by the compositor, draw into another one.
        //
        // TODO: Is this actually the check we want to do? It seems like the compositor doesn't
        // properly set the usage state when the application loses focus, even if you continue
        // rendering there?
        //
        // Should we instead set up a `CVDisplayLink`, and only allow using the back buffer once a
        // certain number of frames have passed since it was presented? Would be better though not
        // perfect, `CVDisplayLink` isn't guaranteed to actually match the display's refresh rate:
        // https://developer.apple.com/library/archive/documentation/GraphicsImaging/Conceptual/CoreVideo/CVProg_Concepts/CVProg_Concepts.html#//apple_ref/doc/uid/TP40001536-CH202-DontLinkElementID_2
        //
        // Another option would be to block here waiting for the buffer to no longer be in use.
        self.find_back_buffer();
        self.trim_buffers();

        // Lock the back buffer to allow writing to it.
        //
        // Either unlocked in `BufferImpl`s `Drop` or `present_with_damage`.
        self.buffers.last().unwrap().lock();

        Ok(BufferImpl {
            buffers: &mut self.buffers,
            layer: &mut self.layer,
        })
    }
}

/// How many buffers are kept however long the rest go unused: the front buffer, assigned to
/// `CALayer.contents`; the one the compositor may still be drawing from; and the back buffer.
const KEPT_BUFFERS: usize = 3;

/// How many presents a buffer beyond [`KEPT_BUFFERS`] goes unused before it is let go of: about a
/// second at 60 Hz, so one the compositor needs now and then isn't made again each time.
const UNUSED_PRESENTS: u8 = 60;

/// The most buffers made while the compositor holds the rest.
///
/// Anecdotally, rendering 3 times within a single frame needs 5.
const MAX_BUFFERS: usize = 5;

impl<D, W> CGImpl<D, W> {
    /// Makes the buffer to draw into next the back buffer.
    ///
    /// Any free buffer will do, not only a new one: while a window is minimized, hidden or on
    /// another Space, the compositor keeps holding an older buffer, which would be the back buffer
    /// again after each present, so a new one was made every frame and never freed (thousands a
    /// minute, observed on macOS 26).
    ///
    /// The free buffer presented most recently is taken, as its contents are the closest to what
    /// is drawn next: as few buffers are drawn into as the compositor lets go of in time, two when
    /// it keeps up. The front buffer, on `CALayer.contents`, never is, as the compositor may not
    /// have taken it yet. A new one is made only if none is free, up to [`MAX_BUFFERS`]; past
    /// that, the oldest is drawn into again, though it may still be held.
    fn find_back_buffer(&mut self) {
        let free = self
            .buffers
            .iter()
            .enumerate()
            .skip(1)
            .filter(|(_, buffer)| !buffer.surface.is_in_use())
            // An age of zero is unknown contents, worse than any other.
            .min_by_key(|(_, buffer)| buffer.age.wrapping_sub(1))
            .map(|(index, _)| index);
        let index = match free {
            Some(index) => index,
            None if self.buffers.len() < MAX_BUFFERS => {
                let write_combine_cache = false;
                let properties = Buffer::properties(
                    self.width,
                    self.height,
                    kCVPixelFormatType_32BGRA,
                    4,
                    write_combine_cache,
                );
                let buffer = Buffer::new(&properties);
                buffer.set_color_space(&self.color_space);
                self.buffers.push(buffer);
                // This should have no effect on latency, but it will affect the `buffer.age()`
                // that users see, so we should try to avoid it.
                tracing::warn!("had to allocate extra buffer in `next_buffer`, you might be rendering faster than the display rate?");
                return;
            }
            None => {
                tracing::trace!("every buffer is in use, drawing into the oldest");
                self.buffers
                    .iter()
                    .enumerate()
                    .skip(1)
                    .max_by_key(|(_, buffer)| buffer.age)
                    .map(|(index, _)| index)
                    .unwrap()
            }
        };
        let buffer = self.buffers.remove(index);
        self.buffers.push(buffer);
    }

    /// Lets go of buffers beyond [`KEPT_BUFFERS`] once they have gone [`UNUSED_PRESENTS`] unused
    /// and the compositor no longer holds them. The front and back buffers are kept.
    fn trim_buffers(&mut self) {
        while self.buffers.len() > KEPT_BUFFERS {
            let back = self.buffers.len() - 1;
            let stalest = (1..back)
                .filter(|&index| {
                    let buffer = &self.buffers[index];
                    // An age of zero, never presented, counts as the oldest.
                    buffer.age.wrapping_sub(1) >= UNUSED_PRESENTS && !buffer.surface.is_in_use()
                })
                .max_by_key(|&index| self.buffers[index].age.wrapping_sub(1));
            let Some(index) = stalest else {
                break;
            };
            self.buffers.remove(index);
        }
    }
}

/// The implementation used for presenting the back buffer to the surface.
#[derive(Debug)]
pub struct BufferImpl<'surface> {
    buffers: &'surface mut Vec<Buffer>,
    layer: &'surface mut SendCALayer,
}

impl Drop for BufferImpl<'_> {
    fn drop(&mut self) {
        // Unlock the buffer we locked above.
        self.buffers.last().unwrap().unlock();
    }
}

impl BufferInterface for BufferImpl<'_> {
    fn byte_stride(&self) -> NonZeroU32 {
        let back = self.buffers.last().unwrap();
        // A multiple of the cache line size, which is `64` on x86_64 and `128` on Aarch64.
        // Check with `sysctl hw.cachelinesize`.
        NonZeroU32::new(back.surface.bytes_per_row() as u32).unwrap()
    }

    fn width(&self) -> NonZeroU32 {
        let back = self.buffers.last().unwrap();
        NonZeroU32::new(back.surface.width() as u32).unwrap()
    }

    fn height(&self) -> NonZeroU32 {
        let back = self.buffers.last().unwrap();
        NonZeroU32::new(back.surface.height() as u32).unwrap()
    }

    fn pixels_mut(&mut self) -> &mut [Pixel] {
        let back_buffer = self.buffers.last_mut().unwrap();
        // SAFETY: Called on the back buffer.
        unsafe { back_buffer.data() }
    }

    fn age(&self) -> u8 {
        let back = self.buffers.last().unwrap();
        back.age
    }

    fn present_with_damage(self, _damage: &[Rect]) -> Result<(), SoftBufferError> {
        // Unlock the buffer now, and avoid the `unlock` in `Drop`.
        //
        // Note that unlocking effectively flushes the changes, without this, the contents might not
        // be visible to the compositor.
        //
        // The code here would be prettier with https://github.com/rust-lang/rfcs/pull/3466.
        let this = &mut *ManuallyDrop::new(self);
        let buffers = &mut *this.buffers;
        let layer = &mut *this.layer;
        buffers.last().unwrap().unlock();

        // Rotate buffers such that the back buffer is now the front buffer.
        buffers.rotate_right(1);

        let (front, rest) = buffers.split_first_mut().unwrap();
        front.age = 1; // This buffer (previously the back buffer) was just rendered into.

        // Bump the age of the other buffers, which stops at `u8::MAX` (too old to be told apart).
        for buffer in rest {
            if buffer.age != 0 {
                buffer.age = buffer.age.saturating_add(1);
            }
        }

        // Wrap layer modifications in a transaction. Unclear if we should keep doing this, see
        // <https://github.com/rust-windowing/softbuffer/pull/275> for discussion about this.
        CATransaction::begin();

        // SAFETY: We set `CALayer.contents` to an `IOSurface`, which is an undocumented option, but
        // it's done in browsers and GDK:
        // https://gitlab.gnome.org/GNOME/gtk/-/blob/4266c3c7b15299736df16c9dec57cd8ec7c7ebde/gdk/macos/GdkMacosTile.c#L44
        // And tested to work at least as far back as macOS 10.12.
        unsafe { layer.setContents(Some(front.surface.as_ref())) };

        CATransaction::commit();
        Ok(())
    }
}

/// A single buffer in Softbuffer.
///
/// Buffers are backed by an `IOSurface`, which is a shared memory buffer that can be passed to the
/// compositor without copying. The best official documentation I've found for how this works is
/// probably this keynote:
/// <https://nonstrict.eu/wwdcindex/wwdc2010/422/>
///
/// The first ~10mins of this keynote is also pretty good, it describes CA and the render server:
/// <https://nonstrict.eu/wwdcindex/wwdc2014/419/>
/// <https://wwdcnotes.com/documentation/wwdcnotes/wwdc14-419-advanced-graphics-and-animations-for-ios-apps/>
///
/// See also these links:
/// - <https://developer.apple.com/library/archive/documentation/Performance/Conceptual/OpenCL_MacProgGuide/SynchronizingIOSurfacesAcrossProcessors/SynchronizingIOSurfacesAcrossProcessors.html>
/// - <http://russbishop.net/cross-process-rendering>
/// - <https://www.chromium.org/developers/design-documents/iosurface-meeting-notes/>
/// - <https://github.com/gpuweb/gpuweb/issues/2535>
/// - <https://github.com/Me1000/out-of-process-calayer-rendering>
#[derive(Debug)]
struct Buffer {
    surface: CFRetained<IOSurfaceRef>,
    age: u8,
}

// SAFETY: `IOSurface` is marked `NS_SWIFT_SENDABLE`, and we only mutate it when we know it's not referenced by anything else,
// and only then behind `&mut`.
unsafe impl Send for Buffer {}
// SAFETY: Same as above.
unsafe impl Sync for Buffer {}

impl Buffer {
    fn new(properties: &CFMutableDictionary<CFString, CFType>) -> Self {
        let surface = unsafe { IOSurfaceRef::new(properties.as_opaque()) }.unwrap();
        Self { surface, age: 0 }
    }

    /// Get properties used when creating the buffer.
    ///
    /// NOTE: "Properties" are distinct from "values"; the former is immutable and can only be set
    /// upon creation, while the latter can be changed (with `IOSurfaceSetValue`).
    fn properties(
        width: u32,
        height: u32,
        pixel_format: u32,
        bytes_per_pixel: u32,
        write_combine_cache: bool,
    ) -> CFRetained<CFMutableDictionary<CFString, CFType>> {
        let properties = CFMutableDictionary::<CFString, CFType>::empty();

        // Set properties of the surface.
        properties.add(
            unsafe { kIOSurfaceWidth },
            &CFNumber::new_isize(width as isize),
        );
        properties.add(
            unsafe { kIOSurfaceHeight },
            &CFNumber::new_isize(height as isize),
        );
        // NOTE: If an unsupported pixel format is provided, the compositor usually won't render
        // anything (which means it'll render whatever was there before, very glitchy).
        //
        // The list of formats is hardware- and OS-dependent, see e.g. the following link:
        // https://developer.apple.com/forums/thread/673868
        //
        // Basically only `kCVPixelFormatType_32BGRA` is guaranteed to work, though from testing,
        // there's a few more that we might be able to use; see the following repository:
        // https://github.com/madsmtm/iosurface-calayer-formats
        properties.add(
            unsafe { kIOSurfacePixelFormat },
            &CFNumber::new_i32(pixel_format as i32),
        );
        properties.add(
            unsafe { kIOSurfaceBytesPerElement },
            &CFNumber::new_i32(bytes_per_pixel as i32),
        );

        // Be a bit more strict about usage of the surface in debug mode.
        #[cfg(debug_assertions)]
        properties.add(
            unsafe { objc2_io_surface::kIOSurfacePixelSizeCastingAllowed },
            &**objc2_core_foundation::CFBoolean::new(false),
        );

        if write_combine_cache {
            properties.add(
                unsafe { kIOSurfaceCacheMode },
                &**CFNumber::new_i32(kIOSurfaceMapWriteCombineCache as _),
            );
        }

        properties
    }

    /// Change the color space of the buffer.
    ///
    /// Defaults to the color space that the layer is currently on (so usually not what you want).
    fn set_color_space(&self, color_space: &CGColorSpace) {
        // This is a "value" we can change at runtime, not a "property" that is fixed at creation.
        unsafe {
            self.surface
                .set_value(kIOSurfaceColorSpace, &color_space.property_list().unwrap())
        }

        // Other valid values are:
        // - `kIOSurfaceName`
        // - `kIOSurfaceICCProfile`
        // - `kIOSurfaceContentHeadroom`
        //
        // We probably don't need to ever set `kIOSurfaceICCProfile`, the color space information
        // set above should contain this.
        //
        // But the other two could be interesting.
    }

    // Another

    // The compositor shouldn't be writing to our surface, let's ensure that with this flag.
    const LOCK_OPTIONS: IOSurfaceLockOptions = IOSurfaceLockOptions::AvoidSync;

    #[track_caller]
    fn lock(&self) {
        let ret = unsafe { self.surface.lock(Self::LOCK_OPTIONS, ptr::null_mut()) };
        if ret != 0 {
            panic!("failed locking buffer: {ret}");
        }
    }

    #[track_caller]
    fn unlock(&self) {
        let ret = unsafe { self.surface.unlock(Self::LOCK_OPTIONS, ptr::null_mut()) };
        if ret != 0 {
            panic!("failed unlocking buffer: {ret}");
        }
    }

    /// # Safety
    ///
    /// Must only be called on the back buffer.
    unsafe fn data(&mut self) -> &mut [Pixel] {
        // Usually free, as `next_buffer` chose it; but past `MAX_BUFFERS` held at once, one in use
        // is drawn into again.

        let num_bytes = self.surface.bytes_per_row() * self.surface.height();
        let ptr = self.surface.base_address().cast::<Pixel>();

        // SAFETY: `IOSurface` is a kernel-managed buffer, which means it's page-aligned, which is
        // plenty for the 4 byte alignment required here.
        //
        // Additionally, the buffer is owned by us, and we're the only ones that are going to write
        // to it. Since we re-use buffers, the buffer _might_ be read by the compositor while we write
        // to it - this is still sound on our side, though it might cause tearing, depending on when
        // the memory is flushed by the kernel, so we try to prevent it by checking `is_in_use`, and
        // choosing another buffer in that case.
        unsafe { slice::from_raw_parts_mut(ptr.as_ptr(), num_bytes / size_of::<Pixel>()) }
    }
}

#[derive(Debug)]
struct SendCALayer(Retained<CALayer>);

// SAFETY: CALayer is dubiously thread safe, like most things in Core Animation.
// But since we make sure to do our changes within a CATransaction, it is
// _probably_ fine for us to use CALayer from different threads.
//
// See also:
// https://developer.apple.com/documentation/quartzcore/catransaction/1448267-lock?language=objc
// https://stackoverflow.com/questions/76250226/how-to-render-content-of-calayer-on-a-background-thread
unsafe impl Send for SendCALayer {}
// SAFETY: Same as above.
unsafe impl Sync for SendCALayer {}

impl Deref for SendCALayer {
    type Target = CALayer;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

// Grabbed from `objc2-core-video` to avoid having to depend on that (for now at least).
#[allow(non_upper_case_globals)]
const kCVPixelFormatType_32BGRA: u32 = 0x42475241;
