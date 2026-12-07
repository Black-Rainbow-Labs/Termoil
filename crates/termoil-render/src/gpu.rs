//! `VelloGpuRenderer`: draws frames with `vello_gpu` on wgpu 30. Renders into an offscreen texture
//! (tests, the M2 measurement) or, in the app, into a window surface's texture.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;

use termoil_font::FontGrid;
use vello_common::color::AlphaColor;
use vello_common::kurbo::{BezPath, Rect};
use vello_common::peniko::{FontData, ImageSampler};
use vello_gpu::{
    Image as PaintImage, ImageSource, RectU16, RenderSize, RenderTargetConfig, Resources, Scene, TextureBindings,
    TextureId,
};

use crate::draw::{Canvas, Layer, draw_layers, hint_enabled, image_paint_transform, image_rect, skew_transform};
use crate::frame::{Frame, GlyphRun, ImageRecord, Rgba};
use crate::images::ImageData;
use crate::shader::{ShaderInputs, ShaderPass, frame_texture};
use crate::{FrameStats, Image, RenderError, Renderer};

/// Where frames go: an offscreen texture (tests, measurements) or a window's surface.
enum Target {
    /// An offscreen texture that `read_pixels` copies back.
    Offscreen(wgpu::Texture),
    /// A window surface, presented after each frame.
    Surface { surface: wgpu::Surface<'static>, config: wgpu::SurfaceConfiguration },
    /// Not attached to a window yet (see `VelloGpuRenderer::new_detached_in`).
    Detached,
}

/// The format a detached renderer is built for: the first one `surface_config` picks when the
/// surface offers it, which DX12, Metal and most Vulkan drivers do.
const DETACHED_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;

/// The GPU renderer.
pub struct VelloGpuRenderer {
    device: wgpu::Device,
    queue: wgpu::Queue,
    adapter_info: wgpu::AdapterInfo,
    renderer: vello_gpu::Renderer,
    resources: Resources,
    scene: Scene,
    target: Target,
    depth: wgpu::TextureView,
    size: (u16, u16),
    atlas: bool,
    hint: bool,
    images: GpuImages,
    format: wgpu::TextureFormat,
    shader: Option<ShaderSlot>,
    cursor: Option<(f32, f32)>,
    /// What the shader's frame texture holds, while a shader is set (see `SceneKey`).
    drawn: Option<SceneKey>,
    /// Frames drawn by the shader pass alone over the last scene (for tests).
    reused: u64,
    /// The device's error count and lost flag, shared by every renderer on the device.
    health: Arc<DeviceHealth>,
    /// The device's error count when this renderer last looked.
    errors_seen: u64,
}

/// What the device reported outside an error scope: how many errors, and whether it was lost.
/// wgpu's own handler for such an error panics (`wgpu error: ...`), which ended the whole program
/// over one bad frame. This handler counts the error, prints it, and lets the renderer draw the
/// next frame in full; a lost device makes `render_layers` fail so the window can fall back to the
/// CPU renderer (task-3270).
#[derive(Default)]
pub struct DeviceHealth {
    errors: AtomicU64,
    lost: AtomicBool,
}

impl DeviceHealth {
    /// Installs the error and device lost handlers on `device` and returns what they record. A
    /// device has one handler of each kind, so this runs once, where the device is made.
    ///
    /// @param device - the device to watch
    pub fn watch(device: &wgpu::Device) -> Arc<DeviceHealth> {
        let health = Arc::new(DeviceHealth::default());
        let on_error = health.clone();
        device.on_uncaptured_error(Arc::new(move |e: wgpu::Error| {
            on_error.errors.fetch_add(1, Ordering::Relaxed);
            eprintln!("termoil: GPU error, the next frame is drawn in full: {e}");
        }));
        let on_lost = health.clone();
        device.set_device_lost_callback(move |reason, message| {
            on_lost.lost.store(true, Ordering::Relaxed);
            eprintln!("termoil: the GPU device was lost ({reason:?}): {message}");
        });
        health
    }

    /// How many errors the device reported outside an error scope.
    pub fn errors(&self) -> u64 {
        self.errors.load(Ordering::Relaxed)
    }

    /// True once the device was lost.
    pub fn is_lost(&self) -> bool {
        self.lost.load(Ordering::Relaxed)
    }
}

/// A copy of what vello last drew into the shader's frame texture: the background and every
/// layer. A frame that would draw the same thing again only runs the shader pass over that
/// texture. A shader that reads the time redraws at the display rate while nothing on screen
/// changes, and encoding and rendering the whole scene for each of those frames cost about 2 ms
/// of the UI thread at 120 Hz (task-2630).
///
/// `images` is the image textures' change count when the scene was drawn: an image uploaded or
/// dropped since then means the frame texture may show an image that is gone (task-3270).
#[derive(PartialEq)]
struct SceneKey {
    background: Rgba,
    layers: Vec<(f32, f32, Frame)>,
    images: u64,
}

impl SceneKey {
    /// The key for drawing `layers` over `background` with the image textures at `images` changes.
    fn of(background: Rgba, layers: &[Layer<'_>], images: u64) -> SceneKey {
        SceneKey { background, layers: layers.iter().map(|l| (l.x, l.y, l.frame.clone())).collect(), images }
    }

    /// True when drawing `layers` over `background` would draw what this key records.
    fn matches(&self, background: Rgba, layers: &[Layer<'_>], images: u64) -> bool {
        self.background == background
            && self.images == images
            && self.layers.len() == layers.len()
            && self.layers.iter().zip(layers).all(|((x, y, f), l)| *x == l.x && *y == l.y && f == l.frame)
    }
}

/// A compiled custom shader and the texture vello draws into before it runs.
struct ShaderSlot {
    pass: ShaderPass,
    frame: wgpu::TextureView,
}

/// Images uploaded as textures of their own, keyed by image id and generation. vello samples them
/// through the texture bindings passed with each render.
#[derive(Default)]
struct GpuImages {
    textures: HashMap<(u32, u64), (TextureId, wgpu::Texture)>,
    bindings: TextureBindings,
    next_id: u64,
    /// Counts every upload and every drop, so a reused frame can tell the textures changed.
    changes: u64,
}

impl GpuImages {
    /// The texture id of an image, uploading the pixels on first use. None when the image is empty
    /// or larger than the device's texture size limit.
    fn texture_for(&mut self, device: &wgpu::Device, queue: &wgpu::Queue, image: &ImageData) -> Option<TextureId> {
        let key = (image.id, image.generation);
        if let Some((id, _)) = self.textures.get(&key) {
            return Some(*id);
        }
        let limit = device.limits().max_texture_dimension_2d;
        let ok = image.width > 0 && image.height > 0 && image.width <= limit && image.height <= limit;
        if !ok || image.width > u16::MAX as u32 || image.height > u16::MAX as u32 {
            return None;
        }
        if image.rgba.len() != image.width as usize * image.height as usize * 4 {
            return None;
        }
        let texture = upload_image(device, queue, image);
        self.next_id += 1;
        let id = TextureId(self.next_id);
        self.bindings.insert(id, texture.create_view(&wgpu::TextureViewDescriptor::default()));
        self.textures.insert(key, (id, texture));
        self.changes += 1;
        Some(id)
    }

    /// Drops the textures of images the terminal no longer holds.
    fn retain(&mut self, live: &[(u32, u64)]) {
        let bindings = &mut self.bindings;
        let before = self.textures.len();
        self.textures.retain(|k, (id, _)| {
            let keep = live.contains(k);
            if !keep {
                bindings.remove(*id);
            }
            keep
        });
        self.changes += (before - self.textures.len()) as u64;
    }
}

/// Creates a texture holding the image premultiplied, the form vello blends.
fn upload_image(device: &wgpu::Device, queue: &wgpu::Queue, image: &ImageData) -> wgpu::Texture {
    let size = wgpu::Extent3d { width: image.width, height: image.height, depth_or_array_layers: 1 };
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("termoil image"),
        size,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    let mut pixels = image.rgba.as_ref().clone();
    vello_common::pixmap::premultiply_rgba8(&mut pixels);
    let layout = wgpu::TexelCopyBufferLayout {
        offset: 0,
        bytes_per_row: Some(image.width * 4),
        rows_per_image: Some(image.height),
    };
    queue.write_texture(texture.as_image_copy(), &pixels, layout, size);
    texture
}

/// The backends tried first for window surfaces. On Windows that is DX12: on the RTX 5090 here,
/// Vulkan and OpenGL surfaces reported every present as a success while the desktop went on showing
/// the window's first frame, at its first size and place, after the window was resized or moved
/// (task-2468, `docs/decisions/renderer.md`). DX12 swapchains are what the desktop compositor is
/// built around and showed every frame. Elsewhere it is the primary backends.
fn window_backends() -> wgpu::Backends {
    if cfg!(windows) { wgpu::Backends::DX12 } else { wgpu::Backends::PRIMARY }
}

/// A GPU device the windows share: the instance, the adapter and its device and queue.
#[derive(Clone)]
pub struct GpuContext {
    instance: wgpu::Instance,
    adapter: wgpu::Adapter,
    device: wgpu::Device,
    queue: wgpu::Queue,
    info: wgpu::AdapterInfo,
    health: Arc<DeviceHealth>,
}

impl GpuContext {
    /// Starts a device on the high performance adapter of the primary backends (Vulkan, DX12,
    /// Metal), for drawing offscreen. See `for_display` for windows.
    pub fn new() -> Result<GpuContext, RenderError> {
        Self::with_backends(wgpu::Backends::PRIMARY)
    }

    /// Starts a device for windows on `display` (a winit window or its event loop): the primary
    /// backends, and OpenGL when none of them has a usable adapter (a virtual machine or an old
    /// driver). OpenGL is not tried first because its start up alone costs about 170 ms here, and
    /// it needs the display to make window surfaces. `TERMOIL_GPU_BACKEND` set to `gl`, `vulkan` or
    /// `dx12` uses that backend only, to measure and test it. On Windows DX12 is tried first (see
    /// `window_backends`).
    pub fn for_display<D>(display: D) -> Result<GpuContext, RenderError>
    where
        D: wgpu::rwh::HasDisplayHandle + std::fmt::Debug + Send + Sync + Clone + 'static,
    {
        let gl = || {
            let desc = wgpu::InstanceDescriptor::new_with_display_handle(Box::new(display.clone()));
            Self::with_descriptor(wgpu::InstanceDescriptor { backends: wgpu::Backends::GL, ..desc })
        };
        match std::env::var("TERMOIL_GPU_BACKEND").map(|v| v.to_ascii_lowercase()).as_deref() {
            Ok("gl") => return gl(),
            Ok("vulkan") => return Self::with_backends(wgpu::Backends::VULKAN),
            Ok("dx12") => return Self::with_backends(wgpu::Backends::DX12),
            _ => {}
        }
        Self::with_backends(window_backends())
            .or_else(|_| Self::with_backends(wgpu::Backends::PRIMARY))
            .or_else(|_| gl())
    }

    /// Starts a device whose window surfaces can be translucent (`window.opacity` below 1). On
    /// Windows a swapchain made for a window ignores alpha, so this is DX12 presenting through
    /// DirectComposition, falling back to `for_display`. Elsewhere it is `for_display`.
    pub fn for_translucent_display<D>(display: D) -> Result<GpuContext, RenderError>
    where
        D: wgpu::rwh::HasDisplayHandle + std::fmt::Debug + Send + Sync + Clone + 'static,
    {
        if cfg!(windows) {
            let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
            desc.backends = wgpu::Backends::DX12;
            desc.backend_options.dx12.presentation_system = wgpu::Dx12SwapchainKind::DxgiFromVisual;
            if let Ok(ctx) = Self::with_descriptor(desc) {
                return Ok(ctx);
            }
        }
        Self::for_display(display)
    }

    /// Compiles a custom shader on this device, as a window would, and drops it. An error names what
    /// the device's own shader compiler refused, so a shader can be checked on every backend.
    pub fn check_shader(&self, source: &str) -> Result<(), RenderError> {
        crate::shader::ShaderPass::compile(&self.device, wgpu::TextureFormat::Bgra8Unorm, source).map(|_| ())
    }

    /// Starts a device on the high performance adapter of the given backends, with no display.
    pub fn with_backends(backends: wgpu::Backends) -> Result<GpuContext, RenderError> {
        Self::with_descriptor(wgpu::InstanceDescriptor {
            backends,
            ..wgpu::InstanceDescriptor::new_without_display_handle()
        })
    }

    /// Starts a device on the high performance adapter an instance made from `desc` offers.
    fn with_descriptor(desc: wgpu::InstanceDescriptor) -> Result<GpuContext, RenderError> {
        let backends = desc.backends;
        let instance = wgpu::Instance::new(desc);
        let (adapter, device, queue, info, health) = request_device_for(&instance, None, false)
            .ok_or_else(|| RenderError::Gpu(format!("no GPU adapter on {backends:?}")))?;
        Ok(GpuContext { instance, adapter, device, queue, info, health })
    }

    /// The adapter's description.
    pub fn info(&self) -> &wgpu::AdapterInfo {
        &self.info
    }

    /// True once the shared device was lost; every renderer on it then fails, and a new context is needed.
    pub fn is_lost(&self) -> bool {
        self.health.is_lost()
    }
}

/// Asks wgpu for an adapter and device, with [`DeviceHealth`] watching it. None when no adapter is usable.
pub fn request_device(fallback_adapter: bool) -> Option<(wgpu::Device, wgpu::Queue, wgpu::AdapterInfo)> {
    let instance = wgpu::Instance::default();
    let (_, device, queue, info, _) = request_device_for(&instance, None, fallback_adapter)?;
    Some((device, queue, info))
}

/// The adapter preference: the high performance GPU, or the integrated one when
/// `TERMOIL_GPU_POWER=low` (used to measure R4 on an integrated GPU).
fn power_preference() -> wgpu::PowerPreference {
    if std::env::var("TERMOIL_GPU_POWER").is_ok_and(|v| v == "low") {
        wgpu::PowerPreference::LowPower
    } else {
        wgpu::PowerPreference::HighPerformance
    }
}

/// The adapter, device, queue, adapter description and device health `request_device_for` returns.
type Started = (wgpu::Adapter, wgpu::Device, wgpu::Queue, wgpu::AdapterInfo, Arc<DeviceHealth>);

/// Asks an instance for an adapter (compatible with `surface` when given) and a device, and
/// installs [`DeviceHealth`] on the device so a GPU error never panics.
fn request_device_for(
    instance: &wgpu::Instance, surface: Option<&wgpu::Surface<'static>>, fallback_adapter: bool,
) -> Option<Started> {
    let opts = wgpu::RequestAdapterOptions {
        power_preference: power_preference(),
        force_fallback_adapter: fallback_adapter,
        compatible_surface: surface,
        apply_limit_buckets: false,
    };
    let adapter = pollster::block_on(instance.request_adapter(&opts)).ok()?;
    let info = adapter.get_info();
    let desc = wgpu::DeviceDescriptor {
        label: Some("termoil"),
        required_features: wgpu::Features::empty(),
        ..Default::default()
    };
    let (device, queue) = pollster::block_on(adapter.request_device(&desc)).ok()?;
    let health = DeviceHealth::watch(&device);
    Some((adapter, device, queue, info, health))
}

/// Creates the offscreen texture frames are drawn into.
fn target_texture(device: &wgpu::Device, width: u16, height: u16) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some("termoil frame"),
        size: wgpu::Extent3d { width: width.into(), height: height.into(), depth_or_array_layers: 1 },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    })
}

/// The compositing mode: for a translucent window premultiplied alpha (vello's output) when the
/// surface offers it, else postmultiplied; otherwise the surface's first, usually opaque.
fn alpha_mode(caps: &wgpu::SurfaceCapabilities, translucent: bool) -> wgpu::CompositeAlphaMode {
    let wanted = [wgpu::CompositeAlphaMode::PreMultiplied, wgpu::CompositeAlphaMode::PostMultiplied];
    let found = translucent.then(|| wanted.into_iter().find(|m| caps.alpha_modes.contains(m))).flatten();
    found.or_else(|| caps.alpha_modes.first().copied()).unwrap_or(wgpu::CompositeAlphaMode::Auto)
}

/// Picks the surface format (8 bit, not sRGB, because vello writes sRGB encoded values) and the
/// present mode (mailbox when offered, for the lowest latency without tearing, else FIFO).
fn surface_config(
    caps: &wgpu::SurfaceCapabilities, w: u16, h: u16, unpaced: bool, translucent: bool,
) -> Option<wgpu::SurfaceConfiguration> {
    let format = [wgpu::TextureFormat::Rgba8Unorm, wgpu::TextureFormat::Bgra8Unorm]
        .into_iter()
        .find(|f| caps.formats.contains(f))?;
    let present_mode = if unpaced && caps.present_modes.contains(&wgpu::PresentMode::Immediate) {
        wgpu::PresentMode::Immediate
    } else if caps.present_modes.contains(&wgpu::PresentMode::Mailbox) {
        wgpu::PresentMode::Mailbox
    } else {
        wgpu::PresentMode::Fifo
    };
    let alpha_mode = alpha_mode(caps, translucent);
    Some(wgpu::SurfaceConfiguration {
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
        format,
        width: w.into(),
        height: h.into(),
        present_mode,
        desired_maximum_frame_latency: 1,
        alpha_mode,
        view_formats: vec![],
        color_space: wgpu::SurfaceColorSpace::Auto,
    })
}

impl VelloGpuRenderer {
    /// A renderer with an offscreen target of `width` by `height`, or None without a GPU.
    pub fn new_offscreen(width: u32, height: u32, atlas: bool) -> Option<VelloGpuRenderer> {
        let instance = wgpu::Instance::default();
        let (_, device, queue, adapter_info, health) = request_device_for(&instance, None, false)?;
        let (w, h) = (clamp_dim(width), clamp_dim(height));
        let target = target_texture(&device, w, h);
        let started = (device, queue, adapter_info, health);
        Some(Self::assemble(started, Target::Offscreen(target), wgpu::TextureFormat::Rgba8Unorm, (w, h), atlas))
    }

    /// A renderer that presents into a window. `window` is anything wgpu can make a surface from
    /// (a winit window in an `Arc`). `unpaced` presents immediately instead of at the display rate
    /// (the latency benchmark). Errors name what failed, so the app can fall back to the CPU
    /// renderer and say why.
    pub fn new_for_window(
        window: impl Into<wgpu::SurfaceTarget<'static>>, width: u32, height: u32, atlas: bool, unpaced: bool,
    ) -> Result<VelloGpuRenderer, RenderError> {
        let ctx = GpuContext::new()?;
        Self::new_for_window_in(&ctx, window, width, height, atlas, unpaced)
    }

    /// A renderer for a window on a device that already exists. Starting a device takes most of a
    /// second on this machine, so the app makes one context and every window shares it.
    pub fn new_for_window_in(
        ctx: &GpuContext, window: impl Into<wgpu::SurfaceTarget<'static>>, width: u32, height: u32, atlas: bool,
        unpaced: bool,
    ) -> Result<VelloGpuRenderer, RenderError> {
        let mut r = Self::new_detached_in(ctx, width, height, atlas);
        r.attach_window(ctx, window, unpaced, false)?;
        Ok(r)
    }

    /// A renderer on `ctx` with no window yet. Building vello's pipelines is the slow part of
    /// starting the GPU renderer (tens to hundreds of milliseconds), and it needs no window, so it
    /// can run on any thread; `attach_window` then runs on the thread that owns the window, which
    /// winit requires on Windows and macOS.
    pub fn new_detached_in(ctx: &GpuContext, width: u32, height: u32, atlas: bool) -> VelloGpuRenderer {
        let (w, h) = (clamp_dim(width), clamp_dim(height));
        let started = (ctx.device.clone(), ctx.queue.clone(), ctx.info.clone(), ctx.health.clone());
        Self::assemble(started, Target::Detached, DETACHED_FORMAT, (w, h), atlas)
    }

    /// Makes `window` this renderer's target: creates and configures its surface on `ctx` (the
    /// context the renderer was built on), and rebuilds the pipelines only when the surface uses
    /// another format than the one they were built for. `unpaced` presents immediately instead of
    /// at the display rate (the latency benchmark).
    pub fn attach_window(
        &mut self, ctx: &GpuContext, window: impl Into<wgpu::SurfaceTarget<'static>>, unpaced: bool, translucent: bool,
    ) -> Result<(), RenderError> {
        let surface =
            ctx.instance.create_surface(window).map_err(|e| RenderError::Gpu(format!("create surface: {e}")))?;
        if !ctx.adapter.is_surface_supported(&surface) {
            return Err(RenderError::Gpu(format!("{} cannot draw to this window", ctx.info.name)));
        }
        let caps = surface.get_capabilities(&ctx.adapter);
        let config = surface_config(&caps, self.size.0, self.size.1, unpaced, translucent)
            .ok_or_else(|| RenderError::Gpu("the surface offers no 8 bit RGBA or BGRA format".into()))?;
        surface.configure(&self.device, &config);
        if config.format != self.format {
            let rc = RenderTargetConfig { format: config.format, width: self.size.0, height: self.size.1 };
            (self.renderer, self.resources) = vello_gpu::Renderer::new(&self.device, &rc);
            self.images = GpuImages::default();
            self.format = config.format;
            // The shader pipeline was built for the old format; the app sets the shader again.
            self.shader = None;
        }
        // A new surface, even of the same format: the next frame is drawn in full (task-3270).
        self.drawn = None;
        self.target = Target::Surface { surface, config };
        Ok(())
    }

    /// Configures the window surface again and draws the next frame in full. The window calls this
    /// when it becomes visible again or moves to another display, where macOS may have replaced the
    /// drawable behind the surface (task-3270). Without a surface it only drops the reused frame.
    pub fn reconfigure(&mut self) {
        if let Target::Surface { surface, config } = &self.target {
            surface.configure(&self.device, config);
        }
        self.drawn = None;
    }

    /// True once the device this renderer draws on was lost. Every frame then fails, and the window
    /// switches to the CPU renderer.
    pub fn device_lost(&self) -> bool {
        self.health.is_lost()
    }

    /// Builds the renderer around a device and a target.
    fn assemble(
        (device, queue, adapter_info, health): (wgpu::Device, wgpu::Queue, wgpu::AdapterInfo, Arc<DeviceHealth>),
        target: Target, format: wgpu::TextureFormat, (w, h): (u16, u16), atlas: bool,
    ) -> VelloGpuRenderer {
        let config = RenderTargetConfig { format, width: w, height: h };
        let (renderer, resources) = vello_gpu::Renderer::new(&device, &config);
        let depth = vello_gpu::Renderer::create_depth_texture_view(&device, &RenderSize { width: w, height: h });
        VelloGpuRenderer {
            device,
            queue,
            adapter_info,
            renderer,
            resources,
            scene: Scene::new(w, h),
            target,
            depth,
            size: (w, h),
            atlas,
            hint: hint_enabled(),
            images: GpuImages::default(),
            format,
            shader: None,
            cursor: None,
            drawn: None,
            reused: 0,
            errors_seen: health.errors(),
            health,
        }
    }

    /// How many frames were drawn by the shader pass alone, because vello's last scene was the
    /// same (for tests).
    pub fn reused_frames(&self) -> u64 {
        self.reused
    }

    /// How many image textures the renderer holds (for tests).
    pub fn cached_images(&self) -> usize {
        self.images.textures.len()
    }

    /// The adapter the renderer runs on.
    pub fn adapter(&self) -> &wgpu::AdapterInfo {
        &self.adapter_info
    }

    /// Waits until the GPU has finished every submitted frame.
    pub fn wait_idle(&self) {
        let _ = self.device.poll(wgpu::PollType::wait_indefinitely());
    }

    /// Compiles `source` (WGSL, see `docs/shaders.md`) as a pass over every frame, or removes the
    /// pass when `source` is None. A shader that does not compile leaves the renderer drawing
    /// without a pass and returns the error text.
    pub fn set_shader(&mut self, source: Option<&str>) -> Result<(), RenderError> {
        self.shader = None;
        self.drawn = None;
        let Some(source) = source else { return Ok(()) };
        let pass = ShaderPass::compile(&self.device, self.format, source)?;
        let frame = frame_texture(&self.device, self.format, self.size.0, self.size.1);
        self.shader = Some(ShaderSlot { pass, frame: frame.create_view(&wgpu::TextureViewDescriptor::default()) });
        Ok(())
    }

    /// True when a shader pass is active.
    pub fn has_shader(&self) -> bool {
        self.shader.is_some()
    }

    /// True when the active shader reads the time, so the window must redraw at the display rate.
    pub fn shader_animates(&self) -> bool {
        self.shader.as_ref().is_some_and(|s| s.pass.animated())
    }

    /// Sets the cursor position in pixels the shader reads, or None when no cursor is shown.
    pub fn set_shader_cursor(&mut self, px: Option<(f32, f32)>) {
        self.cursor = px;
    }

    /// Encodes the scene into `out` and submits it. With a shader pass, vello draws into the pass's
    /// frame texture and the pass draws that into `out`.
    fn submit(&mut self, out: &wgpu::TextureView) -> Result<(), RenderError> {
        let size = RenderSize { width: self.size.0, height: self.size.1 };
        let mut encoder =
            self.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("termoil frame") });
        let init = vello_gpu::TargetInit::Clear(vello_gpu::ClearSettings::default());
        let view = self.shader.as_ref().map_or(out, |s| &s.frame);
        self.renderer
            .render(
                &self.scene,
                &mut self.resources,
                &self.device,
                &self.queue,
                &mut encoder,
                &size,
                view,
                Some(&self.depth),
                &self.images.bindings,
                init,
            )
            .map_err(|e| RenderError::Gpu(format!("{e:?}")))?;
        if let Some(slot) = &self.shader {
            let (w, h) = (f32::from(self.size.0), f32::from(self.size.1));
            let inputs = ShaderInputs { size: (w, h), cursor: self.cursor.unwrap_or((-1.0, -1.0)) };
            slot.pass.run(&self.device, &self.queue, &mut encoder, &slot.frame, out, inputs);
        }
        self.queue.submit([encoder.finish()]);
        Ok(())
    }

    /// Runs only the shader pass, over the frame vello drew last (`drawn`), into `out`.
    fn submit_shader_only(&mut self, out: &wgpu::TextureView) {
        let Some(slot) = &self.shader else { return };
        let mut encoder =
            self.device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("termoil shader frame") });
        let (w, h) = (f32::from(self.size.0), f32::from(self.size.1));
        let inputs = ShaderInputs { size: (w, h), cursor: self.cursor.unwrap_or((-1.0, -1.0)) };
        slot.pass.run(&self.device, &self.queue, &mut encoder, &slot.frame, out, inputs);
        self.queue.submit([encoder.finish()]);
    }

    /// Encodes `layers` into the scene unless a shader is set and its frame texture already holds
    /// exactly them. Returns true when the scene was encoded and vello must render it.
    fn encode_if_changed(&mut self, background: Rgba, layers: &[Layer<'_>], grid: &FontGrid) -> bool {
        let images = self.images.changes;
        if self.shader.is_some() && self.drawn.as_ref().is_some_and(|k| k.matches(background, layers, images)) {
            return false;
        }
        self.drawn = None;
        self.scene.reset();
        let mut canvas = GpuCanvas {
            scene: &mut self.scene,
            resources: &mut self.resources,
            atlas: self.atlas,
            hint: self.hint,
            images: &mut self.images,
            device: &self.device,
            queue: &self.queue,
        };
        draw_layers(&mut canvas, (self.size.0.into(), self.size.1.into()), background, layers, grid);
        // Keyed after drawing, so the uploads this frame made are part of what the texture holds.
        self.drawn = self.shader.is_some().then(|| SceneKey::of(background, layers, self.images.changes));
        true
    }

    /// Drops the reused frame when the device reported an error since the last frame, and fails
    /// when the device was lost.
    fn check_health(&mut self) -> Result<(), RenderError> {
        if self.health.is_lost() {
            self.drawn = None;
            return Err(RenderError::Gpu("the GPU device was lost".into()));
        }
        let errors = self.health.errors();
        if errors != self.errors_seen {
            self.errors_seen = errors;
            self.drawn = None;
        }
        Ok(())
    }

    /// Draws the frame into `out`: vello and the shader when the scene was encoded, otherwise the
    /// shader alone over the frame vello drew last.
    fn submit_frame(&mut self, out: &wgpu::TextureView, encoded: bool) -> Result<(), RenderError> {
        if encoded {
            self.submit(out).inspect_err(|_| self.drawn = None)
        } else {
            self.submit_shader_only(out);
            self.reused += 1;
            Ok(())
        }
    }

    /// The surface texture for the next frame, or None when the window is occluded or the GPU timed
    /// out (skip the frame). Reconfigures and retries once when the surface is outdated, lost or
    /// suboptimal (after a resize or a display change). A suboptimal texture still has the old size,
    /// so it is dropped and a new one taken after the reconfigure; presenting it put a frame of the
    /// old size on a window that had grown (task-2468).
    ///
    /// The second value is true when the surface was configured again, and then the caller draws
    /// the frame in full (task-3270).
    fn acquire(&mut self) -> Result<(Option<wgpu::SurfaceTexture>, bool), RenderError> {
        let Target::Surface { surface, config } = &self.target else {
            return Err(RenderError::Gpu("not a surface".into()));
        };
        for attempt in 0..2 {
            let again = attempt == 1;
            match surface.get_current_texture() {
                wgpu::CurrentSurfaceTexture::Success(t) => return Ok((Some(t), again)),
                wgpu::CurrentSurfaceTexture::Suboptimal(t) if again => return Ok((Some(t), true)),
                wgpu::CurrentSurfaceTexture::Suboptimal(t) => {
                    drop(t);
                    surface.configure(&self.device, config);
                }
                wgpu::CurrentSurfaceTexture::Timeout | wgpu::CurrentSurfaceTexture::Occluded => {
                    return Ok((None, again));
                }
                _ if attempt == 0 => surface.configure(&self.device, config),
                _ => return Err(RenderError::Gpu("the window surface was lost".into())),
            }
        }
        Ok((None, true))
    }
}

/// A frame dimension clamped to what vello accepts.
fn clamp_dim(v: u32) -> u16 {
    v.clamp(1, 8192) as u16
}

/// Converts a frame colour to vello's.
fn color(c: Rgba) -> AlphaColor<vello_common::color::Srgb> {
    AlphaColor::from_rgba8(c.r, c.g, c.b, c.a)
}

/// The canvas over a GPU scene.
struct GpuCanvas<'a> {
    scene: &'a mut Scene,
    resources: &'a mut Resources,
    atlas: bool,
    hint: bool,
    images: &'a mut GpuImages,
    device: &'a wgpu::Device,
    queue: &'a wgpu::Queue,
}

impl Canvas for GpuCanvas<'_> {
    /// Sets the paint colour.
    fn paint(&mut self, c: Rgba) {
        self.scene.set_paint(color(c));
    }

    /// Fills a rectangle.
    fn rect(&mut self, r: Rect) {
        self.scene.fill_rect(&r);
    }

    /// Fills a path.
    fn path(&mut self, p: &BezPath) {
        self.scene.fill_path(p);
    }

    /// Draws glyphs through glifo.
    fn glyphs(&mut self, font: &FontData, coords: &[i16], run: &GlyphRun) {
        let glyphs = run.glyphs.iter().map(|g| glifo::Glyph { id: g.id, x: g.x, y: g.y });
        let mut b = self
            .scene
            .glyph_run(self.resources, font)
            .font_size(run.size)
            .hint(self.hint)
            .atlas_cache(self.atlas)
            .normalized_coords(coords)
            .glyph_transform(skew_transform(run));
        if run.embolden {
            b = b.font_embolden(glifo::FontEmbolden::new(vello_common::kurbo::Diagonal2 {
                xx: run.size as f64 / 40.0,
                yy: 0.0,
            }));
        }
        let _ = b.fill_glyphs(glyphs);
    }

    /// Sets the scene's transform.
    fn transform(&mut self, t: vello_common::kurbo::Affine) {
        self.scene.set_transform(t);
    }

    /// Fills the destination rectangle with the image's texture, uploading it on first use.
    fn image(&mut self, rec: &ImageRecord) {
        let Some(id) = self.images.texture_for(self.device, self.queue, &rec.image) else { return };
        let region = RectU16::new(0, 0, rec.image.width as u16, rec.image.height as u16);
        let image =
            PaintImage { image: ImageSource::external_texture(id, region, true), sampler: ImageSampler::default() };
        self.scene.set_paint(image);
        self.scene.set_paint_transform(image_paint_transform(rec));
        self.scene.fill_rect(&image_rect(rec));
        self.scene.reset_paint_transform();
    }

    /// Drops the textures of images the terminal no longer holds.
    fn retain_images(&mut self, live: &[(u32, u64)]) {
        self.images.retain(live);
    }
}

impl Renderer for VelloGpuRenderer {
    /// Recreates the depth buffer and scene at the new size, and the target or the surface
    /// configuration.
    fn resize(&mut self, width: u32, height: u32) {
        let (w, h) = (clamp_dim(width), clamp_dim(height));
        self.size = (w, h);
        match &mut self.target {
            Target::Offscreen(t) => *t = target_texture(&self.device, w, h),
            Target::Surface { surface, config } => {
                config.width = w.into();
                config.height = h.into();
                surface.configure(&self.device, config);
            }
            Target::Detached => {}
        }
        self.depth = vello_gpu::Renderer::create_depth_texture_view(&self.device, &RenderSize { width: w, height: h });
        self.scene = Scene::new(w, h);
        self.drawn = None;
        if let Some(slot) = &mut self.shader {
            let frame = frame_texture(&self.device, self.format, w, h);
            slot.frame = frame.create_view(&wgpu::TextureViewDescriptor::default());
        }
    }

    /// Encodes the layers and submits them. Offscreen, it waits for the GPU so the time measured
    /// is the whole frame; on a surface it presents and returns without waiting.
    fn render_layers(
        &mut self, background: Rgba, layers: &[Layer<'_>], grid: &FontGrid,
    ) -> Result<FrameStats, RenderError> {
        let start = Instant::now();
        self.check_health()?;
        let mut encoded = self.encode_if_changed(background, layers, grid);
        let encode = start.elapsed();
        let glyphs = layers.iter().map(|l| l.frame.glyph_count()).sum();
        if let Target::Offscreen(t) = &self.target {
            let view = t.create_view(&wgpu::TextureViewDescriptor::default());
            self.submit_frame(&view, encoded)?;
            self.wait_idle();
            return Ok(FrameStats { encode, total: start.elapsed(), glyphs, presented: true });
        }
        let (frame, reconfigured) = self.acquire().inspect_err(|_| self.drawn = None)?;
        let Some(frame) = frame else {
            // vello drew nothing this time (occluded, timed out or lost), so the shader's frame
            // texture holds the older scene.
            self.drawn = None;
            return Ok(FrameStats { encode, total: start.elapsed(), glyphs: 0, presented: false });
        };
        if reconfigured && !encoded {
            // The surface was configured again: draw this frame in full instead of reusing one.
            self.drawn = None;
            encoded = self.encode_if_changed(background, layers, grid);
        }
        let view = frame.texture.create_view(&wgpu::TextureViewDescriptor::default());
        self.submit_frame(&view, encoded)?;
        self.queue.present(frame);
        Ok(FrameStats { encode, total: start.elapsed(), glyphs, presented: true })
    }

    /// Copies the offscreen target back to memory. A window surface cannot be read back.
    fn read_pixels(&mut self) -> Result<Image, RenderError> {
        match &self.target {
            Target::Offscreen(t) => crate::readback::read_texture(&self.device, &self.queue, t),
            Target::Surface { .. } | Target::Detached => {
                Err(RenderError::Gpu("only an offscreen target can be read back".into()))
            }
        }
    }

    /// The renderer's name with the adapter.
    fn set_hinting(&mut self, on: bool) {
        self.hint = on;
        self.drawn = None;
    }

    fn name(&self) -> String {
        format!(
            "vello_gpu on {} ({:?}){}",
            self.adapter_info.name,
            self.adapter_info.backend,
            if self.atlas { " (glyph atlas)" } else { "" }
        )
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_gpu_error_outside_an_error_scope_is_counted_and_does_not_panic() {
        // task-3270: wgpu's own handler for such an error panics and ends the program.
        let instance = wgpu::Instance::default();
        let Some((_, device, _queue, _, health)) = super::request_device_for(&instance, None, false) else {
            eprintln!("gpu error test skipped: no GPU adapter");
            return;
        };
        let usage = wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::MAP_WRITE;
        let desc = wgpu::BufferDescriptor { label: None, size: 16, usage, mapped_at_creation: false };
        let _ = device.create_buffer(&desc);
        assert_eq!(health.errors(), 1, "the invalid buffer was counted");
        assert!(!health.is_lost());
    }
}
