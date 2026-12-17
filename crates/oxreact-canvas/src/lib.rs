// SPDX-License-Identifier: MIT
//! Decode and execute document-thread Canvas 2D commands on the render device.

mod batch;
mod hairline;
mod reads;
mod text;
pub mod timing;
mod wire;

use std::{
    collections::{HashMap, HashSet},
    fmt,
    sync::Arc,
};

use oxreact_types::{DocumentId, NodeId, fragment::Filter, render::FontInstanceId};
use skrifa::raw::{FileRef, TableProvider};
use vello::{
    Glyph, Scene,
    kurbo::{Affine, BezPath, Cap, Join, Rect, Shape, Stroke, Vec2},
    peniko::{
        Blob, Brush, Color, Compose, Fill, FontData, ImageAlphaType, ImageBrush, ImageData,
        ImageFormat, ImageQuality, ImageSampler,
    },
};

pub use batch::{BATCH_SIDE, BatchPacker};
pub use reads::{reads_canvas_pixels, stream_image_pixels};
pub use text::Colorize;
use text::TextMask;
use wire::{Command, Draw, Run};

pub type Error = Box<dyn std::error::Error + Send + Sync>;

/// The canvases `stream` draws from with `drawImage`, sorted and without
/// repeats. It checks only the record framing; [`Renderer::submit`] still
/// validates the whole stream.
pub fn canvas_sources(stream: &[u8]) -> Result<Vec<NodeId>, Error> {
    Ok(wire::canvas_sources(stream)?)
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Source {
    Canvas(NodeId),
    Decoded(u32),
}

/// GPU image at the ordered draw's source version. Decoded images may occupy
/// part of an atlas page, while canvas snapshots own their entire texture.
#[derive(Debug, PartialEq, Eq)]
pub struct Image {
    pub texture: wgpu::Texture,
    pub origin: [u32; 2],
    pub size: [u32; 2],
    pub premultiplied: bool,
}

#[derive(Clone, Debug)]
pub struct Font {
    data: FontData,
    size: f32,
    coords: Arc<[i16]>,
    /// Color glyphs already carry their own paint and bypass the grayscale correction.
    color: bool,
}

impl Font {
    pub fn new(bytes: Arc<[u8]>, index: u32, size: f32, coords: Arc<[i16]>) -> Result<Self, Error> {
        if !size.is_finite() || size <= 0.0 {
            return Err("invalid canvas font size".into());
        }
        let face = match FileRef::new(&bytes)? {
            FileRef::Collection(fonts) => fonts.get(index)?,
            FileRef::Font(font) if index == 0 => font,
            FileRef::Font(_) => return Err("canvas font index is outside its collection".into()),
        };
        let color = face.colr().is_ok() || face.sbix().is_ok() || face.cbdt().is_ok();
        Ok(Self {
            data: FontData::new(Blob::new(Arc::new(bytes)), index),
            size,
            coords,
            color,
        })
    }
}

#[derive(Debug)]
pub enum TextPaint {
    Solid([f32; 4]),
    Texture(wgpu::Texture),
}

pub trait Inputs: Colorize {
    fn image(&self, source: Source) -> Option<Image>;

    fn font(&self, id: FontInstanceId) -> Option<Font>;

    /// Apply the document renderer's grayscale coverage transfer to an
    /// isolated glyph mask, using the text paint's sRGB color per pixel.
    fn colorize_text(&self, mask: wgpu::Texture, paint: TextPaint) -> wgpu::Texture;

    /// A texture of `size` that a colour pass's cell is copied into later
    /// (see [`Colorize::colorize_cells`]).
    fn text_target(&self, size: [u32; 2]) -> wgpu::Texture;

    /// Filter an isolated drawing operation in bitmap coordinates. Texture
    /// input and output have straight RGBA8 alpha, as used by Vello.
    fn filter(&self, source: wgpu::Texture, filters: &[Filter]) -> wgpu::Texture;
}

/// The bitmap a submit draws over.
#[derive(Clone, Copy, Debug)]
pub enum Target<'a> {
    /// The canvas's current bitmap.
    Bitmap(&'a wgpu::Texture),
    /// A transparent bitmap of this size that has no texture yet, such as a
    /// canvas that was resized and not drawn since. Drawing over it needs no
    /// texture for the previous pixels.
    Blank([u32; 2]),
}

/// Mutable drawing context. The resident bitmap and draw state advance
/// together only after a validated submit finishes encoding.
#[derive(Clone, Debug, Default)]
pub struct Context {
    state: State,
    stack: Vec<State>,
    path: BezPath,
}

#[derive(Clone, Debug)]
struct State {
    matrix: Affine,
    fill: Brush,
    stroke: Brush,
    outline: Stroke,
    alpha: f32,
    compose: Compose,
    quality: ImageQuality,
    clips: Vec<(Arc<BezPath>, Fill)>,
    filters: Arc<[Filter]>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            matrix: Affine::IDENTITY,
            fill: Color::BLACK.into(),
            stroke: Color::BLACK.into(),
            outline: Stroke::new(1.0)
                .with_caps(Cap::Butt)
                .with_join(Join::Miter)
                .with_miter_limit(10.0),
            alpha: 1.0,
            compose: Compose::SrcOver,
            quality: ImageQuality::Medium,
            clips: Vec::new(),
            filters: Arc::new([]),
        }
    }
}

/// The canvas renderer of one window. It owns the window's only Vello
/// renderer, which also draws the document's vector paths (see
/// [`Renderer::vello_mut`]): Vello keeps about 165 MiB of working buffers per
/// renderer for as long as it lives, so every document and every route shares
/// this one and it is dropped while nothing draws ([`Renderer::release_vello`]).
pub struct Renderer {
    device: wgpu::Device,
    queue: wgpu::Queue,
    vello: Option<vello::Renderer>,
    documents: HashMap<DocumentId, DocumentState>,
    /// [`Pending`] replays not yet finished or discarded. While any exists,
    /// images they may sample stay registered with Vello.
    live: usize,
    /// Images forgotten while a [`Pending`] was live, unregistered when the
    /// last one ends.
    deferred: Vec<ImageData>,
    /// Bumped each time Vello is dropped, which drops every registration a
    /// [`Pending`] scene relies on.
    generation: u64,
}

/// What the renderer keeps for one document: its source images registered
/// with Vello, and the fonts already reported missing.
#[derive(Default)]
struct DocumentState {
    missing_fonts: HashSet<FontInstanceId>,
    cached_images: HashMap<Source, (Image, ImageData)>,
}

impl fmt::Debug for Renderer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CanvasRenderer").finish_non_exhaustive()
    }
}

/// Vello options for a renderer on `device`.
///
/// WARP, Direct3D 12's software adapter ("Microsoft Basic Render Driver", the
/// only D3D12 adapter in VMs without a D3D12 GPU driver), jumps to a null
/// address while executing Vello's `flatten` compute shader, with either the
/// FXC or the DXC shader compiler. On WARP, Vello therefore runs the stages
/// before fine rasterization on the CPU, which is where WARP runs them anyway.
///
/// On OpenGL/GLES, `wgpu-hal` serializes context activation behind a single
/// EGL context lock; initializing Vello shaders on one thread avoids cross-
/// thread `eglMakeCurrent` contention across drivers.
pub fn vello_options(device: &wgpu::Device) -> vello::RendererOptions {
    let info = device.adapter_info();
    let defaults = vello::RendererOptions::default();
    vello::RendererOptions {
        antialiasing_support: vello::AaSupport::area_only(),
        use_cpu: vello_stages_on_cpu(info.backend, info.device_type),
        num_init_threads: vello_init_threads(info.backend, defaults.num_init_threads),
        ..defaults
    }
}

fn vello_stages_on_cpu(backend: wgpu::Backend, device_type: wgpu::DeviceType) -> bool {
    backend == wgpu::Backend::Dx12 && device_type == wgpu::DeviceType::Cpu
}

fn vello_init_threads(
    backend: wgpu::Backend,
    default: Option<std::num::NonZeroUsize>,
) -> Option<std::num::NonZeroUsize> {
    if backend == wgpu::Backend::Gl {
        std::num::NonZeroUsize::new(1)
    } else {
        default
    }
}

impl Renderer {
    /// A renderer with its Vello renderer already built.
    pub fn new(device: &wgpu::Device, queue: &wgpu::Queue) -> Result<Self, Error> {
        let mut renderer = Self::lazy(device, queue);
        renderer.vello_mut()?;
        Ok(renderer)
    }

    /// A renderer that builds its Vello renderer when first needed.
    pub fn lazy(device: &wgpu::Device, queue: &wgpu::Queue) -> Self {
        Self {
            device: device.clone(),
            queue: queue.clone(),
            vello: None,
            documents: HashMap::new(),
            live: 0,
            deferred: Vec::new(),
            generation: 0,
        }
    }

    /// Use an already built Vello renderer, such as the one startup validated.
    pub fn install_vello(&mut self, vello: vello::Renderer) {
        self.vello = Some(vello);
    }

    /// The window's Vello renderer, built on first use.
    pub fn vello_mut(&mut self) -> Result<&mut vello::Renderer, Error> {
        if self.vello.is_none() {
            self.vello = Some(vello::Renderer::new(
                &self.device,
                vello_options(&self.device),
            )?);
        }
        Ok(self.vello.as_mut().expect("Vello is initialized"))
    }

    /// Whether a Vello renderer, and the buffers it pools, currently exists.
    pub fn has_vello(&self) -> bool {
        self.vello.is_some()
    }

    /// Drop the Vello renderer and everything registered with it. The next
    /// draw builds a new one; bitmaps live in the caller's textures, so no
    /// pixels are lost.
    pub fn release_vello(&mut self) {
        for document in self.documents.values_mut() {
            document.cached_images.clear();
        }
        self.vello = None;
        // Every pending scene sampled images registered with the dropped
        // renderer: it can only be discarded and replayed.
        self.live = 0;
        self.deferred.clear();
        self.generation += 1;
    }

    /// The generation of the current Vello renderer (see [`Pending::is_stale`]).
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Forget everything the renderer holds for a retired document.
    pub fn retire_document(&mut self, document: DocumentId) {
        if let Some(state) = self.documents.remove(&document) {
            for (_, image) in state.cached_images.into_values() {
                self.unregister(image);
            }
        }
    }

    /// Unregister `image` now, or once no [`Pending`] scene can sample it.
    fn unregister(&mut self, image: ImageData) {
        if self.live > 0 {
            self.deferred.push(image);
        } else if let Some(vello) = &mut self.vello {
            vello.unregister_texture(image);
        }
    }

    /// One [`Pending`] ended. The last one releases the deferred images.
    fn end_pending(&mut self, generation: u64) {
        if generation != self.generation {
            return;
        }
        self.live = self.live.saturating_sub(1);
        if self.live == 0 {
            for image in std::mem::take(&mut self.deferred) {
                if let Some(vello) = &mut self.vello {
                    vello.unregister_texture(image);
                }
            }
        }
    }

    /// Replay the stream into a fresh bitmap version. State-only submits
    /// return no replacement and keep the last bitmap version visible.
    pub fn submit(
        &mut self,
        document: DocumentId,
        id: NodeId,
        context: &mut Context,
        target: Target<'_>,
        stream: &[u8],
        inputs: &impl Inputs,
    ) -> Result<Option<wgpu::Texture>, Error> {
        let pending = self.play(document, id, context, Start::Fresh(target), stream, inputs)?;
        self.finish(pending, inputs)
    }

    /// Replay the stream but leave its last raster for [`Renderer::finish`].
    /// The returned [`Pending`] already owns the texture that raster fills
    /// ([`Pending::texture`]), so later replays can sample it, as long as
    /// they are finished after it. [`Start::Continue`] appends the stream to
    /// a pending replay of the same canvas, which then rasters once for both.
    pub fn play(
        &mut self,
        document: DocumentId,
        id: NodeId,
        context: &mut Context,
        start: Start<'_>,
        stream: &[u8],
        inputs: &impl Inputs,
    ) -> Result<Pending, Error> {
        // A continued replay stays live throughout, so images forgotten
        // since it sampled them stay registered until it ends.
        let continued = match &start {
            Start::Continue(pending) if pending.generation != self.generation => {
                return Err("a pending canvas replay outlived its Vello renderer".into());
            }
            Start::Continue(_) => true,
            Start::Fresh(_) => false,
        };
        let generation = self.generation;
        match self.replay(document, id, context, start, stream, inputs) {
            Ok(pending) => {
                if !continued {
                    self.live += 1;
                }
                Ok(pending)
            }
            Err(error) => {
                if continued {
                    self.end_pending(generation);
                }
                Err(error)
            }
        }
    }

    fn replay(
        &mut self,
        document: DocumentId,
        id: NodeId,
        context: &mut Context,
        start: Start<'_>,
        stream: &[u8],
        inputs: &impl Inputs,
    ) -> Result<Pending, Error> {
        let (bitmap, size, batch, overrides, changed, target, masks) = match start {
            Start::Fresh(target) => {
                let (bitmap, size) = match target {
                    Target::Bitmap(bitmap) => {
                        (Some(bitmap.clone()), [bitmap.width(), bitmap.height()])
                    }
                    Target::Blank(size) => (None, size),
                };
                (
                    bitmap,
                    size,
                    SceneBatch::default(),
                    Vec::new(),
                    false,
                    None,
                    Vec::new(),
                )
            }
            Start::Continue(pending) => {
                let Pending {
                    bitmap,
                    size,
                    batch,
                    overrides,
                    changed,
                    target,
                    masks,
                    ..
                } = *pending;
                (bitmap, size, batch, overrides, changed, target, masks)
            }
        };
        // From here the playback owns the overrides: dropping it on an
        // error unregisters them.
        let mut playback = Playback {
            renderer: self,
            document,
            inputs,
            id,
            size,
            bitmap,
            batch,
            overrides,
            images: HashMap::new(),
            changed,
            target,
            masks,
        };
        let commands = {
            let _decode = timing::span(timing::Stage::Decode);
            wire::decode(stream)?
        };
        playback.renderer.vello_mut()?;
        let mut next = context.clone();
        playback.play(commands, &mut next)?;
        let pending = playback.into_pending()?;
        *context = next;
        Ok(pending)
    }

    /// Run a pending replay's last raster. Returns the canvas's new bitmap,
    /// or none when the replays changed no pixels.
    pub fn finish(
        &mut self,
        mut pending: Pending,
        colorize: &dyn Colorize,
    ) -> Result<Option<wgpu::Texture>, Error> {
        if pending.generation != self.generation {
            return Err("a pending canvas replay outlived its Vello renderer".into());
        }
        let settled = self.settle(std::mem::take(&mut pending.masks), colorize);
        let result = match (&pending.target, pending.batch.pending) {
            _ if settled.is_err() => settled,
            (Some(target), true) => self.raster(&pending.batch.scene, pending.size, target),
            _ => Ok(()),
        };
        let Pending {
            bitmap,
            overrides,
            changed,
            target,
            generation,
            ..
        } = pending;
        for image in overrides {
            if let Some(vello) = &mut self.vello {
                vello.unregister_texture(image);
            }
        }
        self.end_pending(generation);
        result?;
        Ok(if target.is_some() {
            target
        } else {
            bitmap.filter(|_| changed)
        })
    }

    /// Drop a pending replay without its last raster, such as one whose
    /// Vello renderer is gone or whose canvas is replayed again from the
    /// start.
    pub fn discard(&mut self, pending: Pending) {
        if pending.generation != self.generation {
            return;
        }
        for image in pending.overrides {
            if let Some(vello) = &mut self.vello {
                vello.unregister_texture(image);
            }
        }
        self.end_pending(pending.generation);
    }

    /// Forget a source whose bitmap was replaced or freed by the queue.
    pub fn forget(&mut self, document: DocumentId, source: Source) {
        let cached = self
            .documents
            .get_mut(&document)
            .and_then(|state| state.cached_images.remove(&source));
        if let Some((_, image)) = cached {
            self.unregister(image);
        }
    }

    fn cached_image(&mut self, document: DocumentId, source: Source, pixels: Image) -> ImageData {
        if let Some((current, image)) = self
            .documents
            .get(&document)
            .and_then(|state| state.cached_images.get(&source))
            && *current == pixels
        {
            return image.clone();
        }
        self.forget(document, source);
        let image = self.register(&pixels);
        self.documents
            .entry(document)
            .or_default()
            .cached_images
            .insert(source, (pixels, image.clone()));
        image
    }

    /// The Vello renderer for a submit in progress, which built it first.
    fn vello(&mut self) -> &mut vello::Renderer {
        self.vello.as_mut().expect("a submit builds Vello first")
    }

    fn register(&mut self, image: &Image) -> ImageData {
        let [width, height] = image.size;
        let image_data = ImageData {
            data: Blob::new(Arc::new([])),
            format: ImageFormat::Rgba8,
            alpha_type: if image.premultiplied {
                ImageAlphaType::AlphaPremultiplied
            } else {
                ImageAlphaType::Alpha
            },
            width,
            height,
        };
        self.vello().override_image(
            &image_data,
            Some(wgpu::TexelCopyTextureInfoBase {
                texture: image.texture.clone(),
                mip_level: 0,
                origin: wgpu::Origin3d {
                    x: image.origin[0],
                    y: image.origin[1],
                    z: 0,
                },
                aspect: wgpu::TextureAspect::All,
            }),
        );
        image_data
    }

    fn render(&mut self, scene: &Scene, size: [u32; 2]) -> Result<wgpu::Texture, Error> {
        let texture = self.allocate(size);
        self.raster(scene, size, &texture)?;
        Ok(texture)
    }

    /// A new canvas bitmap texture of `size`.
    fn allocate(&self, [width, height]: [u32; 2]) -> wgpu::Texture {
        if timing::enabled() {
            let pixels = u64::from(width) * u64::from(height);
            timing::count(timing::Count::AllocBytes, pixels * 4);
        }
        let _alloc = timing::span(timing::Stage::Alloc);
        self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("oxreact canvas bitmap"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::STORAGE_BINDING
                | wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::COPY_SRC
                | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        })
    }

    /// Draw `scene` into all of `texture`, which is `size`.
    fn raster(
        &mut self,
        scene: &Scene,
        size: [u32; 2],
        texture: &wgpu::Texture,
    ) -> Result<(), Error> {
        let [width, height] = size;
        if timing::enabled() {
            let pixels = u64::from(width) * u64::from(height);
            timing::count(timing::Count::Rasters, 1);
            timing::count(timing::Count::RasterPixels, pixels);
            if scene.encoding().is_empty() {
                timing::count(timing::Count::EmptyRasters, 1);
            }
        }
        let Self {
            device,
            queue,
            vello,
            ..
        } = self;
        let vello = vello.as_mut().expect("a submit builds Vello first");
        // A scene without images (a cleared canvas, solid strokes) leaves
        // the image atlas and the overrides copied into it as they are: the
        // vendored vello_encoding reports the atlas unchanged instead of
        // 0x0 (vendor/vello_encoding/PATCHES.md).
        timing::gpu_wait(device, timing::Stage::SyncWait);
        let dropped = vello_encoding::dropped_images();
        let raster = timing::span(timing::Stage::Vello);
        vello.render_to_texture(
            device,
            queue,
            scene,
            &texture.create_view(&Default::default()),
            &vello::RenderParams {
                base_color: Color::TRANSPARENT,
                width,
                height,
                antialiasing_method: vello::AaConfig::Area,
            },
        )?;
        drop(raster);
        timing::count(
            timing::Count::DroppedImages,
            vello_encoding::dropped_images().saturating_sub(dropped),
        );
        timing::gpu_wait(device, timing::Stage::VelloGpu);
        Ok(())
    }
}

/// The most image pixels one deferred raster should sample: half of Vello's
/// largest image atlas (8192 x 8192), which leaves room for packing. Vello
/// leaves images out of a raster whose images do not fit its atlas, so
/// merged submits and batches stop short of this.
pub const RASTER_IMAGE_PIXELS: u64 = 8192 * 8192 / 2;

/// Where [`Renderer::play`] starts.
#[derive(Debug)]
pub enum Start<'a> {
    /// From the canvas's current bitmap.
    Fresh(Target<'a>),
    /// From a pending replay of the same canvas, whose scene the stream
    /// extends.
    Continue(Box<Pending>),
}

/// A canvas replay whose last raster has not run (see [`Renderer::play`]).
/// It must end in [`Renderer::finish`], [`Renderer::discard`] or a
/// [`Start::Continue`]; dropping it leaks its Vello registrations.
pub struct Pending {
    /// The pixels the scene starts from, `None` while transparent.
    bitmap: Option<wgpu::Texture>,
    size: [u32; 2],
    batch: SceneBatch,
    overrides: Vec<ImageData>,
    changed: bool,
    /// The texture the last raster fills; set when the scene has work.
    target: Option<wgpu::Texture>,
    /// Glyph masks the scene samples, rastered before it.
    masks: Vec<TextMask>,
    generation: u64,
}

impl Pending {
    /// The canvas's bitmap once this replay is finished, or `None` when it
    /// changed no pixels. A pending raster fills it in [`Renderer::finish`].
    pub fn texture(&self) -> Option<&wgpu::Texture> {
        self.target
            .as_ref()
            .or(self.bitmap.as_ref().filter(|_| self.changed))
    }

    /// The canvas bitmap size.
    pub fn size(&self) -> [u32; 2] {
        self.size
    }

    /// Pixels of the images the scene samples, repeats included: the most
    /// its raster copies into Vello's image atlas.
    pub fn image_pixels(&self) -> u64 {
        self.batch
            .scene
            .encoding()
            .resources
            .patches
            .iter()
            .map(|patch| match patch {
                vello_encoding::Patch::Image { image, .. } => {
                    u64::from(image.width) * u64::from(image.height)
                }
                _ => 0,
            })
            .sum()
    }

    /// Whether [`Renderer::finish`] still has to raster the scene.
    pub fn needs_raster(&self) -> bool {
        self.batch.pending && self.target.is_some()
    }

    /// Whether the Vello renderer it registered images with was dropped.
    pub fn is_stale(&self, renderer: &Renderer) -> bool {
        self.generation != renderer.generation
    }
}

impl fmt::Debug for Pending {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Pending")
            .field("size", &self.size)
            .field("needs_raster", &self.needs_raster())
            .field("changed", &self.changed)
            .finish_non_exhaustive()
    }
}

#[derive(Default)]
struct SceneBatch {
    scene: Scene,
    pending: bool,
}

impl SceneBatch {
    fn begin(&mut self, register_previous: impl FnOnce() -> ImageData) {
        if !self.pending {
            let bitmap = register_previous();
            self.scene.draw_image(
                image_brush(&bitmap, ImageQuality::Low, 1.0),
                Affine::IDENTITY,
            );
            self.pending = true;
        }
    }

    fn clear(
        &mut self,
        state: &State,
        rect: Rect,
        bounds: Rect,
        register_previous: impl FnOnce() -> ImageData,
    ) {
        if rect.width() == 0.0 || rect.height() == 0.0 {
            return;
        }
        if clear_covers_bounds(state, rect, bounds) {
            self.scene.reset();
            self.pending = true;
            return;
        }
        self.begin(register_previous);
        // Erase using the rasterized rectangle's alpha, including antialiasing
        // and the current clip. Vello's Clear operator covers its whole layer.
        push_composite(&mut self.scene, Compose::DestOut, Affine::IDENTITY, &bounds);
        push_clips(&mut self.scene, state);
        self.scene
            .fill(Fill::NonZero, state.matrix, Color::WHITE, None, &rect);
        pop_clips(&mut self.scene, state);
        self.scene.pop_layer();
    }
}

impl SceneBatch {
    /// Before an opaque fill of `rect` that replaces every pixel in
    /// `bounds`, drop the scene so far and the previous bitmap: the fill
    /// alone gives the same pixels. Without this, a page that paints an
    /// opaque background instead of clearing (Excalidraw's static canvas)
    /// registers the previous bitmap in Vello's image atlas every frame.
    fn replace_if_covered(&mut self, state: &State, rect: Rect, bounds: Rect) -> bool {
        let replaces = fill_replaces_bounds(state, rect, bounds);
        if replaces {
            self.scene.reset();
            self.pending = true;
        }
        replaces
    }
}

/// True when filling `rect` under `state` writes the same opaque colour to
/// every pixel in `bounds`. Source-over with an opaque colour at full alpha
/// and no filter or clip ignores the destination, and an axis-aligned
/// rectangle that covers the bitmap has full coverage at every pixel.
fn fill_replaces_bounds(state: &State, rect: Rect, bounds: Rect) -> bool {
    state.compose == Compose::SrcOver
        && state.filters.is_empty()
        && state.alpha == 1.0
        && matches!(&state.fill, Brush::Solid(color) if color.components[3] == 1.0)
        && clear_covers_bounds(state, rect, bounds)
}

/// True when clearing `rect` under `state` erases every pixel in `bounds`,
/// allowing the scene to reset without loading the previous bitmap.
///
/// Only unclipped axis-aligned (scale/translate/reflection) transforms qualify;
/// rotated, skewed, or clipped clears keep the DestOut path.
fn clear_covers_bounds(state: &State, rect: Rect, bounds: Rect) -> bool {
    if !state.clips.is_empty() || rect.width() == 0.0 || rect.height() == 0.0 {
        return false;
    }
    let [a, b, c, d, e, f] = state.matrix.as_coeffs();
    if b != 0.0 || c != 0.0 || a == 0.0 || d == 0.0 {
        return false;
    }
    let x0 = a * rect.x0 + e;
    let x1 = a * rect.x1 + e;
    let y0 = d * rect.y0 + f;
    let y1 = d * rect.y1 + f;
    x0.is_finite()
        && x1.is_finite()
        && y0.is_finite()
        && y1.is_finite()
        && bounds.x0 < bounds.x1
        && bounds.y0 < bounds.y1
        && x0.min(x1) <= bounds.x0
        && x0.max(x1) >= bounds.x1
        && y0.min(y1) <= bounds.y0
        && y0.max(y1) >= bounds.y1
}

/// Stands in for previous pixels that a pending batch never loads.
fn transparent_image() -> ImageData {
    ImageData {
        data: Blob::new(Arc::new([])),
        format: ImageFormat::Rgba8,
        alpha_type: ImageAlphaType::Alpha,
        width: 0,
        height: 0,
    }
}

fn register_override(
    renderer: &mut Renderer,
    overrides: &mut Vec<ImageData>,
    texture: wgpu::Texture,
) -> ImageData {
    let image = renderer.register(&Image {
        size: [texture.width(), texture.height()],
        texture,
        origin: [0, 0],
        premultiplied: false,
    });
    overrides.push(image.clone());
    image
}

struct Playback<'a, I> {
    renderer: &'a mut Renderer,
    document: DocumentId,
    inputs: &'a I,
    id: NodeId,
    /// The previous pixels; `None` while they are transparent and have no
    /// texture.
    bitmap: Option<wgpu::Texture>,
    size: [u32; 2],
    batch: SceneBatch,
    overrides: Vec<ImageData>,
    images: HashMap<Source, ImageData>,
    changed: bool,
    /// The texture a continued [`Pending`] already allocated for its raster.
    target: Option<wgpu::Texture>,
    /// Glyph masks recorded but not rastered yet.
    masks: Vec<TextMask>,
}

impl<I: Inputs> Playback<'_, I> {
    /// End the replay before its last raster. A scene with work gets the
    /// texture that raster will fill now, so the canvas has a bitmap to
    /// sample from this point on.
    fn into_pending(mut self) -> Result<Pending, Error> {
        if self.batch.pending && self.target.is_none() {
            self.target = Some(self.renderer.allocate(self.size));
        }
        Ok(Pending {
            bitmap: self.bitmap.take(),
            size: self.size,
            batch: std::mem::take(&mut self.batch),
            overrides: std::mem::take(&mut self.overrides),
            changed: self.changed,
            target: self.target.take(),
            masks: std::mem::take(&mut self.masks),
            generation: self.renderer.generation,
        })
    }

    fn play(&mut self, commands: Vec<Command<'_>>, context: &mut Context) -> Result<(), Error> {
        let mut paths = HashMap::new();
        let mut paints = HashMap::new();
        for command in commands {
            let state = &mut context.state;
            match command {
                Command::Save => context.stack.push(state.clone()),
                Command::Restore => {
                    if let Some(frame) = context.stack.pop() {
                        *state = frame;
                    }
                }
                Command::Begin => context.path.truncate(0),
                Command::Path(command) => command.append(&mut context.path, state.matrix),
                Command::Transform(matrix) => state.matrix = matrix,
                Command::DefinePath(id, path) => {
                    if paths.insert(id, path).is_some() {
                        return Err("duplicate JCV1 path ID".into());
                    }
                }
                Command::DefinePaint(id, paint) => {
                    if paints.insert(id, paint).is_some() {
                        return Err("duplicate JCV1 paint ID".into());
                    }
                }
                Command::SetPaint(stroke, id) => {
                    let paint = paints.get(&id).ok_or("undefined JCV1 paint")?;
                    if stroke {
                        state.stroke = paint.clone()
                    } else {
                        state.fill = paint.clone()
                    }
                }
                Command::DrawPath(draw, id, rule) => {
                    let path = if id == 0 {
                        &context.path
                    } else {
                        paths.get(&id).ok_or("undefined JCV1 path")?
                    };
                    if draw == Draw::Clip {
                        let clip = if id == 0 {
                            path.clone()
                        } else {
                            state.matrix * path
                        };
                        state.clips.push((Arc::new(clip), rule));
                    } else if state.invertible() {
                        // The default path stores points at creation time. Strokes
                        // use the active transform for line width and dash geometry.
                        if id == 0 {
                            self.shape(state, draw, rule, &(state.matrix.inverse() * path))?;
                        } else {
                            self.shape(state, draw, rule, path)?;
                        }
                    }
                }
                Command::DrawRect(draw, rect) if state.invertible() => {
                    if draw == Draw::Clear {
                        self.clear(state, rect);
                    } else if draw == Draw::Stroke && (rect.width() == 0.0 || rect.height() == 0.0)
                    {
                        let mut path = BezPath::new();
                        path.move_to((rect.x0, rect.y0));
                        path.line_to((rect.x1, rect.y1));
                        self.shape(state, draw, Fill::NonZero, &path)?;
                    } else {
                        if draw == Draw::Fill {
                            let bounds = self.bounds();
                            self.batch.replace_if_covered(state, rect, bounds);
                        }
                        self.shape(state, draw, Fill::NonZero, &rect)?;
                    }
                }
                Command::Sampling(alpha, compose, quality) => {
                    state.alpha = alpha;
                    state.compose = compose;
                    state.quality = quality;
                }
                Command::Stroke(outline) => state.outline = outline,
                Command::Image(source, src, dst) if state.invertible() => {
                    self.draw_image(state, source, src, dst)?
                }
                Command::Text(stroke, runs) if state.invertible() => {
                    self.text(state, stroke, runs)?
                }
                Command::Pixels(origin, size, rgba) => self.put_pixels(origin, size, rgba),
                Command::Filters(filters) => state.filters = filters.into(),
                Command::DrawRect(..)
                | Command::Image(..)
                | Command::Text(..)
                | Command::IgnoreFilter => {}
            }
        }
        Ok(())
    }

    fn size(&self) -> [u32; 2] {
        self.size
    }

    fn bounds(&self) -> Rect {
        let [w, h] = self.size().map(f64::from);
        Rect::new(0.0, 0.0, w, h)
    }

    fn register_bitmap(&mut self, texture: wgpu::Texture) -> ImageData {
        register_override(self.renderer, &mut self.overrides, texture)
    }

    fn begin_batch(&mut self) {
        let Some(bitmap) = &self.bitmap else {
            // Transparent previous pixels contribute nothing to the scene.
            self.batch.pending = true;
            return;
        };
        let renderer = &mut self.renderer;
        let overrides = &mut self.overrides;
        self.batch
            .begin(|| register_override(renderer, overrides, bitmap.clone()));
    }

    /// Raster the glyph masks recorded so far, before a raster that may
    /// sample them.
    fn settle_masks(&mut self) -> Result<(), Error> {
        let masks = std::mem::take(&mut self.masks);
        self.renderer.settle(masks, self.inputs)
    }

    fn finish_batch(&mut self) -> Result<(), Error> {
        if self.batch.pending {
            self.settle_masks()?;
            self.bitmap = Some(match self.target.take() {
                Some(target) => {
                    self.renderer
                        .raster(&self.batch.scene, self.size, &target)?;
                    target
                }
                None => self.renderer.render(&self.batch.scene, self.size())?,
            });
            self.batch.scene.reset();
            self.batch.pending = false;
            self.changed = true;
        }
        Ok(())
    }

    fn draw(&mut self, state: &State, operation: impl FnOnce(&mut Scene)) -> Result<(), Error> {
        self.begin_batch();
        let bounds = self.bounds();
        let scene = &mut self.batch.scene;
        push_clips(scene, state);
        if state.compose != Compose::SrcOver {
            push_composite(scene, state.compose, Affine::IDENTITY, &bounds);
        }
        if state.filters.is_empty() {
            operation(scene);
        } else {
            // No clip or destination participates in the filter input. The
            // resulting bitmap is clipped and composited as one draw below.
            let mut isolated = Scene::new();
            operation(&mut isolated);
            self.settle_masks()?;
            let pixels = self.renderer.render(&isolated, self.size())?;
            let filtered = self.inputs.filter(pixels, &state.filters);
            let image = self.register_bitmap(filtered);
            self.batch.scene.draw_image(
                image_brush(&image, ImageQuality::Low, 1.0),
                Affine::IDENTITY,
            );
        }
        if state.compose != Compose::SrcOver {
            self.batch.scene.pop_layer();
        }
        pop_clips(&mut self.batch.scene, state);
        Ok(())
    }

    fn shape(
        &mut self,
        state: &State,
        draw: Draw,
        rule: Fill,
        shape: &impl Shape,
    ) -> Result<(), Error> {
        if draw == Draw::Stroke
            && let Some((image, transform)) = hairline::rasterize(
                shape,
                &state.outline,
                state.matrix,
                &state.stroke,
                state.alpha,
                self.size(),
            )
        {
            timing::count(timing::Count::Hairlines, 1);
            return self.draw(state, |scene| {
                scene.draw_image(image_brush(&image, ImageQuality::Low, 1.0), transform);
            });
        }
        self.draw(state, |scene| {
            if draw == Draw::Stroke {
                scene.stroke(
                    &state.outline,
                    state.matrix,
                    &state.stroke.clone().multiply_alpha(state.alpha),
                    None,
                    shape,
                );
            } else {
                scene.fill(
                    rule,
                    state.matrix,
                    &state.fill.clone().multiply_alpha(state.alpha),
                    None,
                    shape,
                );
            }
        })
    }

    fn clear(&mut self, state: &State, rect: Rect) {
        let bounds = self.bounds();
        let Some(bitmap) = &self.bitmap else {
            // Clearing transparent pixels changes nothing, but the batch now
            // draws (a putImageData clears its rectangle first).
            if !self.batch.pending {
                self.batch.pending = true;
                return;
            }
            self.batch.clear(state, rect, bounds, transparent_image);
            return;
        };
        let renderer = &mut self.renderer;
        let overrides = &mut self.overrides;
        self.batch.clear(state, rect, bounds, || {
            register_override(renderer, overrides, bitmap.clone())
        });
    }

    fn draw_image(
        &mut self,
        state: &State,
        source: Source,
        src: Rect,
        dst: Rect,
    ) -> Result<(), Error> {
        if src.is_zero_area() || dst.is_zero_area() {
            return Ok(());
        }
        timing::count(timing::Count::DrawImages, 1);
        let image = if source == Source::Canvas(self.id) {
            self.finish_batch()?;
            let Some(bitmap) = self.bitmap.clone() else {
                return Ok(());
            };
            let image = self.register_bitmap(bitmap);
            count_image_pixels(&image);
            image
        } else if let Some(image) = self.images.get(&source) {
            image.clone()
        } else if let Some(data) = self.inputs.image(source) {
            let image = self.renderer.cached_image(self.document, source, data);
            count_image_pixels(&image);
            self.images.insert(source, image.clone());
            image
        } else {
            return Ok(());
        };
        let scale = (dst.width() / src.width(), dst.height() / src.height());
        let map = Affine::translate((dst.x0, dst.y0))
            * Affine::scale_non_uniform(scale.0, scale.1)
            * Affine::translate((-src.x0, -src.y0));
        let viable = src.intersect(Rect::new(
            0.0,
            0.0,
            f64::from(image.width),
            f64::from(image.height),
        ));
        if !viable.is_zero_area() {
            let geometry = map.transform_rect_bbox(viable);
            let brush = image_brush(&image, state.quality, state.alpha);
            self.draw(state, |scene| {
                scene.fill(Fill::NonZero, state.matrix, brush, Some(map), &geometry)
            })?;
        }
        Ok(())
    }

    fn text(&mut self, state: &State, stroke: bool, runs: Vec<Run>) -> Result<(), Error> {
        let runs: Vec<_> = runs
            .into_iter()
            .filter_map(|run| {
                if let Some(font) = self.inputs.font(run.font) {
                    Some((font, run.glyphs))
                } else {
                    if self
                        .renderer
                        .documents
                        .entry(self.document)
                        .or_default()
                        .missing_fonts
                        .insert(run.font)
                    {
                        eprintln!(
                            "oxreact-canvas: unavailable shaped font instance {}",
                            run.font.0
                        );
                    }
                    None
                }
            })
            .collect();
        if runs.is_empty() {
            return Ok(());
        }
        let brush = if stroke { &state.stroke } else { &state.fill };
        let mut text = Scene::new();
        for group in runs.chunk_by(|a, b| a.0.color == b.0.color) {
            if group[0].0.color {
                draw_glyphs(&mut text, state, stroke, brush, state.alpha, group);
                continue;
            }
            let mut coverage = Scene::new();
            let white = Brush::Solid(Color::WHITE);
            draw_glyphs(&mut coverage, state, stroke, &white, 1.0, group);
            if let Brush::Solid(color) = brush {
                // Rastered with the canvas (`text.rs`).
                let size = self.size();
                let output = {
                    let _alloc = timing::span(timing::Stage::Alloc);
                    self.inputs.text_target(size)
                };
                self.masks.push(TextMask {
                    scene: coverage,
                    size,
                    color: color.multiply_alpha(state.alpha).components,
                    output: output.clone(),
                });
                let image = self.register_bitmap(output);
                text.draw_image(
                    image_brush(&image, ImageQuality::Low, 1.0),
                    Affine::IDENTITY,
                );
                continue;
            }
            let mask = self.renderer.render(&coverage, self.size())?;
            let paint = match brush {
                Brush::Solid(color) => {
                    TextPaint::Solid(color.multiply_alpha(state.alpha).components)
                }
                _ => {
                    let mut layer = Scene::new();
                    let bounds = state.matrix.inverse().transform_rect_bbox(self.bounds());
                    let brush = brush.clone().multiply_alpha(state.alpha);
                    layer.fill(Fill::NonZero, state.matrix, &brush, None, &bounds);
                    TextPaint::Texture(self.renderer.render(&layer, self.size())?)
                }
            };
            let texture = self.inputs.colorize_text(mask, paint);
            let image = self.register_bitmap(texture);
            text.draw_image(
                image_brush(&image, ImageQuality::Low, 1.0),
                Affine::IDENTITY,
            );
        }
        self.draw(state, |scene| scene.append(&text, None))
    }

    fn put_pixels(&mut self, [x, y]: [i32; 2], [width, height]: [u32; 2], rgba: &[u8]) {
        if width == 0 || height == 0 {
            return;
        }
        let offset = Vec2::new(f64::from(x), f64::from(y));
        let rect = Rect::new(0.0, 0.0, f64::from(width), f64::from(height));
        let translation = Affine::translate(offset);
        let pixels = ImageData {
            data: Blob::new(Arc::new(rgba.to_vec())),
            format: ImageFormat::Rgba8,
            alpha_type: ImageAlphaType::Alpha,
            width,
            height,
        };
        self.clear(&State::default(), rect + offset);
        self.batch
            .scene
            .draw_image(image_brush(&pixels, ImageQuality::Low, 1.0), translation);
    }
}

impl<I> Drop for Playback<'_, I> {
    fn drop(&mut self) {
        for override_image in self.overrides.drain(..) {
            if let Some(vello) = &mut self.renderer.vello {
                vello.unregister_texture(override_image);
            }
        }
    }
}

impl State {
    fn invertible(&self) -> bool {
        self.matrix.determinant() != 0.0
    }
}

fn draw_glyphs(
    scene: &mut Scene,
    state: &State,
    stroke: bool,
    brush: &Brush,
    alpha: f32,
    runs: &[(Font, Vec<Glyph>)],
) {
    for (font, glyphs) in runs {
        let glyphs_builder = scene
            .draw_glyphs(&font.data)
            .font_size(font.size)
            .transform(state.matrix)
            .normalized_coords(&font.coords)
            .hint(true)
            .brush(brush)
            .brush_alpha(alpha);
        if stroke {
            glyphs_builder.draw(&state.outline, glyphs.iter().copied());
        } else {
            glyphs_builder.draw(Fill::NonZero, glyphs.iter().copied());
        }
    }
}

fn push_composite(scene: &mut Scene, compose: Compose, transform: Affine, clip: &Rect) {
    scene.push_layer(Fill::NonZero, compose, 1.0, transform, clip);
}

fn push_clips(scene: &mut Scene, state: &State) {
    for (path, rule) in &state.clips {
        scene.push_clip_layer(*rule, Affine::IDENTITY, path.as_ref());
    }
}

fn pop_clips(scene: &mut Scene, state: &State) {
    for _ in &state.clips {
        scene.pop_layer();
    }
}

/// Count an image a replay samples once: Vello copies it into its atlas.
fn count_image_pixels(image: &ImageData) {
    timing::count(
        timing::Count::ImagePixels,
        u64::from(image.width) * u64::from(image.height),
    );
}

fn image_brush(image: &ImageData, quality: ImageQuality, alpha: f32) -> ImageBrush<&ImageData> {
    ImageBrush {
        image,
        sampler: ImageSampler::new().with_quality(quality).with_alpha(alpha),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vello::peniko::Gradient;

    #[test]
    fn a_scene_without_images_keeps_the_image_atlas() {
        let pixels = ImageData {
            data: Blob::new(Arc::new(vec![255u8; 64 * 64 * 4])),
            format: ImageFormat::Rgba8,
            alpha_type: ImageAlphaType::Alpha,
            width: 64,
            height: 64,
        };
        let mut with_image = Scene::new();
        with_image.draw_image(
            image_brush(&pixels, ImageQuality::Low, 1.0),
            Affine::IDENTITY,
        );
        let mut solid = Scene::new();
        solid.fill(
            Fill::NonZero,
            Affine::IDENTITY,
            Color::WHITE,
            None,
            &Rect::new(0.0, 0.0, 10.0, 10.0),
        );
        let mut resolver = vello_encoding::Resolver::new();
        let mut packed = Vec::new();
        let size = {
            let (_, _, images) = resolver.resolve(with_image.encoding(), &mut packed);
            assert_eq!(images.images.len(), 1, "the image is uploaded");
            (images.width, images.height)
        };
        assert!(size.0 > 0 && size.1 > 0);
        {
            let (_, _, images) = resolver.resolve(solid.encoding(), &mut packed);
            assert_eq!(
                (images.width, images.height),
                size,
                "the atlas keeps its size"
            );
            assert!(images.images.is_empty());
        }
        let (_, _, images) = resolver.resolve(with_image.encoding(), &mut packed);
        assert_eq!((images.width, images.height), size);
        assert!(
            images.images.is_empty(),
            "the resident image is not uploaded again"
        );
    }

    #[test]
    fn vello_runs_its_pre_fine_stages_on_the_cpu_only_on_warp() {
        use wgpu::{Backend, DeviceType};
        assert!(vello_stages_on_cpu(Backend::Dx12, DeviceType::Cpu));
        for device_type in [
            DeviceType::IntegratedGpu,
            DeviceType::DiscreteGpu,
            DeviceType::VirtualGpu,
            DeviceType::Other,
        ] {
            assert!(!vello_stages_on_cpu(Backend::Dx12, device_type));
        }
        // Lavapipe and other software Vulkan or Metal adapters keep the GPU
        // stages, so Linux and macOS rendering is unchanged.
        for backend in [Backend::Vulkan, Backend::Metal] {
            assert!(!vello_stages_on_cpu(backend, DeviceType::Cpu));
            assert!(!vello_stages_on_cpu(backend, DeviceType::DiscreteGpu));
        }
    }

    #[test]
    fn vello_uses_single_init_thread_on_gl() {
        use std::num::NonZeroUsize;
        use wgpu::Backend;
        assert_eq!(vello_init_threads(Backend::Gl, None), NonZeroUsize::new(1));
        assert_eq!(
            vello_init_threads(Backend::Gl, NonZeroUsize::new(4)),
            NonZeroUsize::new(1)
        );
        assert_eq!(vello_init_threads(Backend::Vulkan, None), None);
        assert_eq!(
            vello_init_threads(Backend::Dx12, NonZeroUsize::new(4)),
            NonZeroUsize::new(4)
        );
    }

    fn dummy_bitmap(width: u32, height: u32) -> ImageData {
        ImageData {
            data: Blob::new(Arc::new([])),
            format: ImageFormat::Rgba8,
            alpha_type: ImageAlphaType::Alpha,
            width,
            height,
        }
    }

    #[test]
    fn axis_aligned_full_clear_resets_scene_without_registering_previous_bitmap() {
        let bounds = Rect::new(0.0, 0.0, 200.0, 100.0);
        let cases = [
            // Identity
            (Affine::IDENTITY, Rect::new(0.0, 0.0, 200.0, 100.0)),
            // HiDPI uniform scale (e.g. devicePixelRatio = 2)
            (Affine::scale(2.0), Rect::new(0.0, 0.0, 100.0, 50.0)),
            // Fractional scale
            (Affine::scale(1.25), Rect::new(0.0, 0.0, 160.0, 80.0)),
            // Non-uniform scale
            (
                Affine::scale_non_uniform(2.0, 4.0),
                Rect::new(0.0, 0.0, 100.0, 25.0),
            ),
            // Scale with translation
            (
                Affine::translate((20.0, 10.0)) * Affine::scale(2.0),
                Rect::new(-10.0, -5.0, 90.0, 45.0),
            ),
            // Negative scale (reflected axes)
            (
                Affine::new([-2.0, 0.0, 0.0, -2.0, 200.0, 100.0]),
                Rect::new(0.0, 0.0, 100.0, 50.0),
            ),
            // Unnormalized rect with negative width/height
            (Affine::scale(2.0), Rect::new(100.0, 50.0, 0.0, 0.0)),
            // Oversized rect
            (Affine::scale(2.0), Rect::new(-10.0, -5.0, 120.0, 60.0)),
        ];

        for (matrix, rect) in cases {
            let state = State {
                matrix,
                alpha: 0.25,
                compose: Compose::Xor,
                filters: Arc::from([Filter::Invert(1.0)]),
                ..State::default()
            };
            let mut batch = SceneBatch::default();
            let mut registered = 0usize;
            batch.clear(&state, rect, bounds, || {
                registered += 1;
                dummy_bitmap(200, 100)
            });
            assert_eq!(registered, 0, "matrix={matrix:?} rect={rect:?}");
            assert!(batch.pending, "matrix={matrix:?} rect={rect:?}");
            assert!(
                batch.scene.encoding().is_empty(),
                "matrix={matrix:?} rect={rect:?}"
            );
            assert!(
                batch.scene.encoding().resources.patches.is_empty(),
                "matrix={matrix:?} rect={rect:?}"
            );

            // A subsequent draw in the same batch must still avoid loading the previous bitmap.
            batch.begin(|| {
                registered += 1;
                dummy_bitmap(200, 100)
            });
            assert_eq!(registered, 0, "matrix={matrix:?} rect={rect:?}");
        }
    }

    #[test]
    fn scaled_full_clear_drops_earlier_commands_in_the_same_batch() {
        let bounds = Rect::new(0.0, 0.0, 200.0, 100.0);
        let mut batch = SceneBatch::default();
        let mut registered = 0usize;
        batch.begin(|| {
            registered += 1;
            dummy_bitmap(200, 100)
        });
        batch.scene.fill(
            Fill::NonZero,
            Affine::IDENTITY,
            Color::WHITE,
            None,
            &Rect::new(0.0, 0.0, 10.0, 10.0),
        );
        assert_eq!(registered, 1);
        assert_eq!(batch.scene.encoding().resources.patches.len(), 1);

        let state = State {
            matrix: Affine::scale(2.0),
            ..State::default()
        };
        batch.clear(&state, Rect::new(0.0, 0.0, 100.0, 50.0), bounds, || {
            registered += 1;
            dummy_bitmap(200, 100)
        });
        assert_eq!(registered, 1);
        assert!(batch.pending);
        assert!(batch.scene.encoding().is_empty());
        assert!(batch.scene.encoding().resources.patches.is_empty());
    }

    #[test]
    fn partial_clipped_rotated_and_skewed_clears_keep_previous_bitmap() {
        let bounds = Rect::new(0.0, 0.0, 200.0, 100.0);
        let clip_path = Arc::new(Rect::new(0.0, 0.0, 100.0, 100.0).to_path(0.1));
        let cases = [
            // Scaled partial clear (short on x1 by 0.5 device px)
            (
                State {
                    matrix: Affine::scale(2.0),
                    ..State::default()
                },
                Rect::new(0.0, 0.0, 99.75, 50.0),
            ),
            // Scaled and shifted so x0 > 0
            (
                State {
                    matrix: Affine::translate((1.0, 0.0)) * Affine::scale(2.0),
                    ..State::default()
                },
                Rect::new(0.0, 0.0, 100.0, 50.0),
            ),
            // Clipped full clear under identity
            (
                State {
                    clips: vec![(clip_path.clone(), Fill::NonZero)],
                    ..State::default()
                },
                bounds,
            ),
            // Clipped full clear under scale(2)
            (
                State {
                    matrix: Affine::scale(2.0),
                    clips: vec![(clip_path, Fill::NonZero)],
                    ..State::default()
                },
                Rect::new(0.0, 0.0, 100.0, 50.0),
            ),
            // Rotated clear covering the entire bitmap
            (
                State {
                    matrix: Affine::rotate(std::f64::consts::FRAC_PI_4),
                    ..State::default()
                },
                Rect::new(-500.0, -500.0, 500.0, 500.0),
            ),
            // Exact 90-degree rotation (non-zero b/c)
            (
                State {
                    matrix: Affine::new([0.0, 1.0, -1.0, 0.0, 200.0, 0.0]),
                    ..State::default()
                },
                Rect::new(0.0, 0.0, 100.0, 200.0),
            ),
            // Skewed clear covering the entire bitmap
            (
                State {
                    matrix: Affine::skew(0.5, 0.0),
                    ..State::default()
                },
                Rect::new(-500.0, -500.0, 500.0, 500.0),
            ),
        ];

        for (state, rect) in cases {
            let mut batch = SceneBatch::default();
            let mut registered = 0usize;
            batch.clear(&state, rect, bounds, || {
                registered += 1;
                dummy_bitmap(200, 100)
            });
            assert_eq!(registered, 1, "matrix={:?} rect={rect:?}", state.matrix);
            assert!(batch.pending, "matrix={:?} rect={rect:?}", state.matrix);
            assert!(
                !batch.scene.encoding().is_empty(),
                "matrix={:?} rect={rect:?}",
                state.matrix
            );
            assert_eq!(
                batch.scene.encoding().resources.patches.len(),
                1,
                "matrix={:?} rect={rect:?}",
                state.matrix
            );
        }
    }

    #[test]
    fn an_opaque_fill_over_the_whole_bitmap_replaces_the_scene() {
        let bounds = Rect::new(0.0, 0.0, 200.0, 100.0);
        let opaque = State {
            matrix: Affine::scale(2.0),
            fill: Color::from_rgba8(18, 18, 18, 255).into(),
            ..State::default()
        };
        let full = Rect::new(0.0, 0.0, 100.0, 50.0);
        let mut batch = SceneBatch::default();
        let mut registered = 0usize;
        batch.begin(|| {
            registered += 1;
            dummy_bitmap(200, 100)
        });
        assert!(batch.replace_if_covered(&opaque, full, bounds));
        assert!(batch.pending);
        assert!(batch.scene.encoding().is_empty());
        assert!(batch.scene.encoding().resources.patches.is_empty());
        // The fill that follows does not load the previous bitmap again.
        batch.begin(|| {
            registered += 1;
            dummy_bitmap(200, 100)
        });
        assert_eq!(registered, 1);

        let clip = Arc::new(Rect::new(0.0, 0.0, 100.0, 100.0).to_path(0.1));
        let keeps = [
            (
                State {
                    fill: Color::from_rgba8(18, 18, 18, 254).into(),
                    ..opaque.clone()
                },
                full,
            ),
            (
                State {
                    alpha: 0.5,
                    ..opaque.clone()
                },
                full,
            ),
            (
                State {
                    compose: Compose::Xor,
                    ..opaque.clone()
                },
                full,
            ),
            (
                State {
                    filters: Arc::from([Filter::Invert(1.0)]),
                    ..opaque.clone()
                },
                full,
            ),
            (
                State {
                    clips: vec![(clip, Fill::NonZero)],
                    ..opaque.clone()
                },
                full,
            ),
            (
                State {
                    fill: Gradient::new_linear((0.0, 0.0), (1.0, 0.0)).into(),
                    ..opaque.clone()
                },
                full,
            ),
            (opaque.clone(), Rect::new(0.0, 0.0, 99.5, 50.0)),
            (
                State {
                    matrix: Affine::rotate(0.1) * Affine::scale(2.0),
                    ..opaque.clone()
                },
                Rect::new(-500.0, -500.0, 500.0, 500.0),
            ),
        ];
        for (state, rect) in keeps {
            let mut batch = SceneBatch::default();
            assert!(
                !batch.replace_if_covered(&state, rect, bounds),
                "{state:?} {rect:?}"
            );
            assert!(!batch.pending);
        }
    }

    #[test]
    fn clear_ignores_zero_area_and_rejects_degenerate_inputs() {
        let bounds = Rect::new(0.0, 0.0, 200.0, 100.0);
        let scaled = State {
            matrix: Affine::scale(2.0),
            ..State::default()
        };
        let mut batch = SceneBatch::default();
        let mut registered = 0usize;
        batch.clear(&scaled, Rect::new(0.0, 0.0, 0.0, 50.0), bounds, || {
            registered += 1;
            dummy_bitmap(200, 100)
        });
        assert_eq!(registered, 0);
        assert!(!batch.pending);
        assert!(batch.scene.encoding().is_empty());

        let singular = State {
            matrix: Affine::scale_non_uniform(0.0, 2.0),
            ..State::default()
        };
        assert!(!clear_covers_bounds(
            &singular,
            Rect::new(-100.0, 0.0, 100.0, 50.0),
            bounds
        ));
        assert!(!clear_covers_bounds(
            &scaled,
            Rect::new(f64::NAN, 0.0, 100.0, 50.0),
            bounds
        ));
        assert!(!clear_covers_bounds(
            &scaled,
            Rect::new(f64::NEG_INFINITY, 0.0, f64::INFINITY, 50.0),
            bounds
        ));
        assert!(!clear_covers_bounds(
            &scaled,
            Rect::new(0.0, 0.0, 100.0, 50.0),
            Rect::ZERO
        ));
    }
}
