/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Zero-copy page frames on macOS.
//!
//! Servo's WebRender draws with the GPU (OpenGL on CGL, through surfman)
//! into IOSurfaces. GPUI's Metal renderer samples the newest one directly
//! through `Window::paint_surface`, so a frame is never read back to the CPU,
//! converted or uploaded again.
//!
//! Surfaces rotate: WebRender draws into the bound back surface while GPUI
//! shows the front one. A surface GPUI may still be sampling stays "in use"
//! (IOSurface's use count, held by the CVPixelBuffer and Metal texture made
//! from it), and is never handed back to WebRender until it is released.

use std::{
    cell::{Cell, RefCell},
    ffi::c_void,
    rc::Rc,
    sync::Arc,
};

use core_foundation::base::TCFType;
use core_video::pixel_buffer::{CVPixelBuffer, CVPixelBufferRef};
use dpi::PhysicalSize;
use euclid::default::Size2D as UntypedSize2D;
use gleam::gl::{self, Gl};
use image::RgbaImage;
use servo::{DeviceIntRect, RenderingContext};
use surfman::{
    Connection, Context, ContextAttributeFlags, ContextAttributes, Device, Error, GLApi, GLVersion,
    Surface, SurfaceAccess, SurfaceTexture, SurfaceType,
};

#[link(name = "CoreVideo", kind = "framework")]
unsafe extern "C" {
    fn CVPixelBufferCreateWithIOSurface(
        allocator: *const c_void,
        surface: *const c_void,
        attributes: *const c_void,
        out: *mut CVPixelBufferRef,
    ) -> i32;
}

#[link(name = "IOSurface", kind = "framework")]
unsafe extern "C" {
    fn IOSurfaceIsInUse(surface: *const c_void) -> bool;
}

/// Surfaces kept for reuse beyond the bound and front ones.
const SPARE_SURFACES: usize = 3;

pub struct IoSurfaceRenderingContext {
    gleam: Rc<dyn Gl>,
    glow: Arc<glow::Context>,
    device: Device,
    context: RefCell<Context>,
    size: Cell<PhysicalSize<u32>>,
    /// The last presented frame and the pixel buffer GPUI draws it from.
    front: RefCell<Option<(Surface, CVPixelBuffer)>>,
    spare: RefCell<Vec<Surface>>,
    /// Frames presented, and how many needed a new surface because every
    /// spare was still in use (for measuring the rotation).
    pub presented: Cell<u64>,
    pub allocated: Cell<u64>,
}

impl IoSurfaceRenderingContext {
    pub fn new(size: PhysicalSize<u32>) -> Result<Self, Error> {
        let connection = Connection::new()?;
        let adapter = connection.create_hardware_adapter()?;
        let device = connection.create_device(&adapter)?;
        let flags =
            ContextAttributeFlags::ALPHA | ContextAttributeFlags::DEPTH | ContextAttributeFlags::STENCIL;
        let version = match connection.gl_api() {
            GLApi::GLES => GLVersion { major: 3, minor: 0 },
            GLApi::GL => GLVersion { major: 3, minor: 2 },
        };
        let descriptor = device.create_context_descriptor(&ContextAttributes { flags, version })?;
        let mut context = device.create_context(&descriptor, None)?;
        if let Err(error) = device.make_context_current(&context) {
            let _ = device.destroy_context(&mut context);
            return Err(error);
        }
        let gleam = unsafe { gl::GlFns::load_with(|name| device.get_proc_address(&context, name)) };
        let glow = unsafe {
            glow::Context::from_loader_function(|name| device.get_proc_address(&context, name))
        };
        let this = Self {
            gleam,
            glow: Arc::new(glow),
            device,
            context: RefCell::new(context),
            size: Cell::new(size),
            front: RefCell::new(None),
            spare: RefCell::new(Vec::new()),
            presented: Cell::new(0),
            allocated: Cell::new(0),
        };
        let surface = this.new_surface(size)?;
        this.bind(surface)?;
        Ok(this)
    }

    /// The newest frame, for `Window::paint_surface`. Cloning only retains it.
    pub fn frame(&self) -> Option<CVPixelBuffer> {
        self.front.borrow().as_ref().map(|(_, buffer)| buffer.clone())
    }

    fn new_surface(&self, size: PhysicalSize<u32>) -> Result<Surface, Error> {
        self.allocated.set(self.allocated.get() + 1);
        let size = euclid::default::Size2D::new(size.width as i32, size.height as i32);
        self.device.create_surface(
            &self.context.borrow(),
            SurfaceAccess::GPUOnly,
            SurfaceType::Generic { size },
        )
    }

    fn bind(&self, surface: Surface) -> Result<(), Error> {
        let mut context = self.context.borrow_mut();
        self.device
            .bind_surface_to_context(&mut context, surface)
            .map_err(|(error, mut surface)| {
                let _ = self.device.destroy_surface(&mut context, &mut surface);
                error
            })
    }

    fn destroy(&self, mut surface: Surface) {
        let _ = self.device.destroy_surface(&mut self.context.borrow_mut(), &mut surface);
    }

    fn io_surface(&self, surface: &Surface) -> *const c_void {
        let native = self.device.native_surface(surface);
        fn as_void<T>(value: &T) -> *const c_void {
            value as *const T as *const c_void
        }
        let ptr = as_void(&*native.0);
        // `native` drops its extra retain here; the surface keeps its own.
        ptr
    }

    fn in_use(&self, surface: &Surface) -> bool {
        unsafe { IOSurfaceIsInUse(self.io_surface(surface)) }
    }

    fn pixel_buffer(&self, surface: &Surface) -> Option<CVPixelBuffer> {
        let mut out: CVPixelBufferRef = std::ptr::null_mut();
        let status = unsafe {
            CVPixelBufferCreateWithIOSurface(std::ptr::null(), self.io_surface(surface), std::ptr::null(), &mut out)
        };
        (status == 0 && !out.is_null()).then(|| unsafe { CVPixelBuffer::wrap_under_create_rule(out) })
    }

    /// A free surface of this size for WebRender's next frame.
    fn next_back_surface(&self, size: PhysicalSize<u32>) -> Result<Surface, Error> {
        let want = euclid::default::Size2D::new(size.width as i32, size.height as i32);
        let mut spare = self.spare.borrow_mut();
        // Surfaces from before a resize are never reused.
        let (keep, stale): (Vec<_>, Vec<_>) =
            spare.drain(..).partition(|s| self.device.surface_info(s).size == want);
        *spare = keep;
        drop(spare);
        for surface in stale {
            self.destroy(surface);
        }
        let mut spare = self.spare.borrow_mut();
        if let Some(index) = spare.iter().position(|s| !self.in_use(s)) {
            return Ok(spare.remove(index));
        }
        drop(spare);
        self.new_surface(size)
    }
}

impl Drop for IoSurfaceRenderingContext {
    fn drop(&mut self) {
        let mut context = self.context.borrow_mut();
        if let Ok(Some(mut surface)) = self.device.unbind_surface_from_context(&mut context) {
            let _ = self.device.destroy_surface(&mut context, &mut surface);
        }
        if let Some((mut surface, _)) = self.front.borrow_mut().take() {
            let _ = self.device.destroy_surface(&mut context, &mut surface);
        }
        for mut surface in self.spare.borrow_mut().drain(..) {
            let _ = self.device.destroy_surface(&mut context, &mut surface);
        }
        let _ = self.device.destroy_context(&mut context);
    }
}

impl RenderingContext for IoSurfaceRenderingContext {
    fn prepare_for_rendering(&self) {
        let framebuffer = self
            .device
            .context_surface_info(&self.context.borrow())
            .ok()
            .flatten()
            .and_then(|info| info.framebuffer_object)
            .map_or(0, |framebuffer| framebuffer.0.get());
        self.gleam.bind_framebuffer(gl::FRAMEBUFFER, framebuffer);
    }

    /// Reads the bound back surface; only screenshots use this.
    fn read_to_image(&self, rect: DeviceIntRect) -> Option<RgbaImage> {
        self.prepare_for_rendering();
        let (width, height) = (rect.width(), rect.height());
        if width <= 0 || height <= 0 {
            return None;
        }
        let gl_y = self.size.get().height as i32 - rect.max.y;
        let mut pixels = self.gleam.read_pixels(rect.min.x, gl_y, width, height, gl::RGBA, gl::UNSIGNED_BYTE);
        // OpenGL rows run bottom to top.
        let stride = width as usize * 4;
        let flipped: Vec<u8> = pixels.chunks_exact(stride).rev().flatten().copied().collect();
        pixels = flipped;
        RgbaImage::from_raw(width as u32, height as u32, pixels)
    }

    fn size(&self) -> PhysicalSize<u32> {
        self.size.get()
    }

    fn resize(&self, size: PhysicalSize<u32>) {
        if size.width == 0 || size.height == 0 || self.size.get() == size {
            return;
        }
        self.size.set(size);
        let size2d = euclid::default::Size2D::new(size.width as i32, size.height as i32);
        let _ = self.device.resize_bound_surface(&mut self.context.borrow_mut(), size2d);
    }

    /// Hands the frame WebRender just drew to GPUI and binds a free surface
    /// for the next one. Unbinding flushes OpenGL, so the IOSurface is
    /// complete before Metal samples it.
    fn present(&self) {
        let rendered = {
            let mut context = self.context.borrow_mut();
            match self.device.unbind_surface_from_context(&mut context) {
                Ok(Some(surface)) => surface,
                _ => return,
            }
        };
        let size = self.size.get();
        match self.next_back_surface(size).and_then(|next| self.bind(next)) {
            Ok(()) => {}
            Err(error) => log::error!("Couldn't bind a new IOSurface: {error:?}"),
        }
        let Some(buffer) = self.pixel_buffer(&rendered) else {
            log::error!("Couldn't wrap the IOSurface in a CVPixelBuffer");
            self.spare.borrow_mut().push(rendered);
            return;
        };
        if let Some((old, _buffer)) = self.front.borrow_mut().replace((rendered, buffer)) {
            let mut spare = self.spare.borrow_mut();
            spare.push(old);
            while spare.len() > SPARE_SURFACES {
                let surface = spare.remove(0);
                drop(spare);
                self.destroy(surface);
                spare = self.spare.borrow_mut();
            }
        }
        self.presented.set(self.presented.get() + 1);
    }

    fn make_current(&self) -> Result<(), Error> {
        self.device.make_context_current(&self.context.borrow())
    }

    fn gleam_gl_api(&self) -> Rc<dyn Gl> {
        self.gleam.clone()
    }

    fn glow_gl_api(&self) -> Arc<glow::Context> {
        self.glow.clone()
    }

    fn create_texture(&self, surface: Surface) -> Option<(SurfaceTexture, u32, UntypedSize2D<i32>)> {
        let mut context = self.context.borrow_mut();
        let size = self.device.surface_info(&surface).size;
        let texture = self.device.create_surface_texture(&mut context, surface).ok()?;
        let object = self.device.surface_texture_object(&texture).map(|t| t.0.get()).unwrap_or(0);
        Some((texture, object, size))
    }

    fn destroy_texture(&self, texture: SurfaceTexture) -> Option<Surface> {
        self.device
            .destroy_surface_texture(&mut self.context.borrow_mut(), texture)
            .map_err(|(error, _)| error)
            .ok()
    }

    fn connection(&self) -> Option<Connection> {
        Some(self.device.connection())
    }
}
