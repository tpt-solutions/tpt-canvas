//! GPU adapter for `tpt-canvas-webgpu` draw lists, on the tpt-prism Vulkan backend.
//!
//! Each fill is a stencil pass followed by a cover pass, as in the headless design:
//!
//! - The stencil pass adds one to the stencil for front-facing fan triangles and
//!   subtracts one for back-facing ones. The resulting value is the winding number.
//!   Nonzero paths are inside where it is not zero. Even-odd paths are inside where
//!   its low bit is set.
//! - The cover pass draws the path bounds with paint, reads the clip layer, and
//!   blends premultiplied source-over. A clear pass then resets the stencil.
//! - A clip is an RGBA8 layer whose red channel holds the coverage. It is cleared, then
//!   written with the parent layer's value wherever the clip path winds.
//! - A blended fill (a non-normal [`BlendMode`]) copies the canvas first. Its cover pass reads
//!   that copy and writes the blended result, so the fixed-function blend is not used.
//!
//! Every GPU pass is recorded and submitted on its own, so each pass sees the writes of the
//! passes before it. The renderer draws into an RGBA8 target and [`GpuRenderer::render`] reads
//! it back. Colour is quantised to 8 bits, so it is only expected to match the CPU reference to
//! within one level.
//!
//! This adapter needs a Vulkan device. It is not yet implemented on DX12 or Metal.
#![warn(missing_docs)]

mod shaders;

use std::collections::HashMap;
use std::rc::Rc;

use shaders::{
    FS_BLUR, FS_CLIP, FS_COMPOSITE, FS_EMPTY, FS_FILL, FS_FILL_BLEND, FS_MASK_FILL,
    FS_MASK_FILL_BLEND, VS_MAIN,
};
use tpt_canvas::color::srgb_to_linear;
use tpt_canvas::{
    Affine2, BlendMode, Color, ColorSpace, FillRule, ImageId, Paint, Rect, SpreadMode, Vec2,
};
use tpt_canvas_webgpu::{Command, DrawList, PaintEntry};
use tpt_prism_command::{CommandEncoder, ImageUsage};
use tpt_prism_gpu::vulkan::Device;
use tpt_prism_image::memory::{upload, Allocation, StorageBuffer};
use tpt_prism_image::{Format, SubresourceRange, Texture, TextureDesc};
use tpt_prism_pipeline::bindings::{
    BindGroup, BindGroupLayout, BindingEntry, BindingResource, BindingType,
};
use tpt_prism_pipeline::{
    with_render_pass, AttachmentDesc, BlendState, ColorBlendState, ColorWriteMask, CompareOp,
    DepthStencilState, GraphicsPipeline, GraphicsPipelineDesc, LoadOp, RasterizationState,
    RenderPassDesc, Scissor, Shader, StencilFaceState, StencilOp, StencilState, StoreOp,
    VertexAttribute, VertexBinding, VertexFormat, VertexInputState, Viewport,
};

/// Maximum gradient stops the shader can hold.
pub const MAX_STOPS: usize = 16;
/// Byte size of the `Paint` uniform in `canvas.hlsl`: 80 bytes of header and geometry, then 16
/// stops of offset and colour, then 32 bytes for a pattern's matrix and image size, then 16 bytes
/// for the source rectangle of a drawn image.
const PAINT_BYTES: usize = 640;
/// Byte alignment of every buffer, which is also the uniform offset alignment.
const ALIGN: u64 = 256;
/// Device memory for one renderer, in bytes, for each of the two memory blocks.
const MEMORY_BYTES: u64 = 256 << 20;

const COLOR: Format = Format::Rgba8Unorm;
const DEPTH: Format = Format::Depth24UnormStencil8;
const FLOAT: Format = Format::Rgba32Float;

/// Errors from GPU setup and rendering.
#[derive(Debug)]
pub enum GpuError {
    /// No suitable adapter: no Vulkan loader, or no device that can run the renderer.
    NoAdapter,
    /// Device creation, a pass or readback failed.
    Device(String),
    /// A gradient has more stops than the shader supports.
    TooManyStops(usize),
}

impl std::fmt::Display for GpuError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            GpuError::NoAdapter => write!(f, "no GPU adapter available"),
            GpuError::Device(m) => write!(f, "device error: {m}"),
            GpuError::TooManyStops(n) => {
                write!(f, "gradient has {n} stops; the shader supports {MAX_STOPS}")
            }
        }
    }
}

impl std::error::Error for GpuError {}

/// Maps a backend error to [`GpuError`]. A missing loader or adapter is [`GpuError::NoAdapter`].
fn gpu_err(e: tpt_prism_gpu::GpuError) -> GpuError {
    match e {
        tpt_prism_gpu::GpuError::Loader(_) | tpt_prism_gpu::GpuError::NoSuitableAdapter => {
            GpuError::NoAdapter
        }
        other => GpuError::Device(other.to_string()),
    }
}

/// Maps any other backend error to [`GpuError::Device`].
fn dev<E: std::fmt::Debug>(e: E) -> GpuError {
    GpuError::Device(format!("{e:?}"))
}

/// A rendered frame: pixels are premultiplied RGBA8.
#[derive(Clone, Debug, PartialEq)]
pub struct Frame {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Premultiplied RGBA8 pixels, row by row.
    pub pixels: Vec<u8>,
}

/// Runs draw lists on a GPU device.
pub struct GpuRenderer {
    device: Rc<Device>,
    /// One white texel, sampled where a fill has no clip.
    white: Texture,
    /// One transparent float texel, sampled where a paint has no pattern.
    dummy: Texture,
}

/// The pipelines a draw can bind. Each one is a fragment entry point with fixed state.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum Pipe {
    /// Front faces increment the stencil, back faces decrement it. No colour is written.
    Wind,
    /// Cover a nonzero path with paint.
    CoverNonzero,
    /// Cover an even-odd path with paint.
    CoverEvenodd,
    /// Write the clip coverage of a parent layer into a layer.
    ClipCover,
    /// Blended cover of a nonzero path. The canvas copy is read, and the blend is not fixed-function.
    BlendNonzero,
    /// Blended cover of an even-odd path.
    BlendEvenodd,
    /// Composite a group layer onto what is below it.
    Composite,
    /// One box-blur pass over a mask.
    Blur,
    /// Cover a blurred mask with paint.
    MaskFill,
    /// Blended cover of a blurred mask.
    MaskBlend,
    /// Reset the stencil under the quad to zero. No colour is written.
    Clear,
}

impl Pipe {
    fn fragment(self) -> Shader {
        match self {
            Pipe::Wind | Pipe::Clear => FS_EMPTY,
            Pipe::CoverNonzero | Pipe::CoverEvenodd => FS_FILL,
            Pipe::ClipCover => FS_CLIP,
            Pipe::BlendNonzero | Pipe::BlendEvenodd => FS_FILL_BLEND,
            Pipe::Composite => FS_COMPOSITE,
            Pipe::Blur => FS_BLUR,
            Pipe::MaskFill => FS_MASK_FILL,
            Pipe::MaskBlend => FS_MASK_FILL_BLEND,
        }
    }

    /// The bindings of set 0, in the order the draws list them. Each binding is a number and a
    /// kind, and it must match the register numbers in `canvas.hlsl`.
    fn bindings(self) -> &'static [(u32, BindingType)] {
        use BindingType::{SampledTexture as S, UniformBuffer as U};
        match self {
            Pipe::Wind | Pipe::Clear => &[],
            Pipe::CoverNonzero | Pipe::CoverEvenodd => &[(0, U), (1, S), (2, S)],
            Pipe::ClipCover => &[(1, S)],
            Pipe::BlendNonzero | Pipe::BlendEvenodd => &[(0, U), (1, S), (2, S), (3, U), (5, S)],
            Pipe::Composite => &[(6, S), (7, U)],
            Pipe::Blur => &[(6, S), (8, U)],
            Pipe::MaskFill => &[(0, U), (1, S), (2, S), (6, S)],
            Pipe::MaskBlend => &[(0, U), (1, S), (2, S), (3, U), (5, S), (6, S)],
        }
    }

    /// The stencil reference for this pipeline's draws. Even-odd tests the low bit against 1.
    fn reference(self) -> u32 {
        match self {
            Pipe::CoverEvenodd | Pipe::BlendEvenodd => 1,
            _ => 0,
        }
    }

    fn stencil(self) -> StencilState {
        let face = |compare: CompareOp, pass_op: StencilOp| StencilFaceState {
            compare,
            fail_op: StencilOp::Keep,
            pass_op,
            depth_fail_op: StencilOp::Keep,
        };
        match self {
            Pipe::Wind => StencilState {
                front: face(CompareOp::Always, StencilOp::IncrementWrap),
                back: face(CompareOp::Always, StencilOp::DecrementWrap),
                read_mask: 0xff,
                write_mask: 0xff,
            },
            Pipe::CoverNonzero | Pipe::ClipCover | Pipe::BlendNonzero => {
                let f = face(CompareOp::NotEqual, StencilOp::Keep);
                StencilState {
                    front: f,
                    back: f,
                    read_mask: 0xff,
                    write_mask: 0xff,
                }
            }
            Pipe::CoverEvenodd | Pipe::BlendEvenodd => {
                let f = face(CompareOp::Equal, StencilOp::Keep);
                StencilState {
                    front: f,
                    back: f,
                    read_mask: 0x01,
                    write_mask: 0xff,
                }
            }
            Pipe::Composite | Pipe::Blur | Pipe::MaskFill | Pipe::MaskBlend | Pipe::Clear => {
                let f = face(CompareOp::Always, StencilOp::Zero);
                StencilState {
                    front: f,
                    back: f,
                    read_mask: 0xff,
                    write_mask: 0xff,
                }
            }
        }
    }

    fn blend(self) -> BlendState {
        match self {
            Pipe::CoverNonzero | Pipe::CoverEvenodd | Pipe::Composite | Pipe::MaskFill => {
                BlendState::Premultiplied
            }
            _ => BlendState::Disabled,
        }
    }

    fn writes(self) -> ColorWriteMask {
        match self {
            Pipe::Wind | Pipe::Clear => ColorWriteMask::NONE,
            _ => ColorWriteMask::ALL,
        }
    }

    fn desc(self, width: u32, height: u32) -> Result<GraphicsPipelineDesc, GpuError> {
        let bind_group_layouts = if self.bindings().is_empty() {
            Vec::new()
        } else {
            vec![layout(self.bindings())?]
        };
        Ok(GraphicsPipelineDesc {
            vertex_shader: VS_MAIN,
            fragment_shader: self.fragment(),
            vertex_input: VertexInputState {
                bindings: vec![VertexBinding {
                    binding: 0,
                    stride: 8,
                }],
                attributes: vec![VertexAttribute {
                    location: 0,
                    binding: 0,
                    format: VertexFormat::Float32x2,
                    offset: 0,
                }],
            },
            rasterization: RasterizationState::default(),
            depth_stencil: Some(DepthStencilState {
                depth_test: false,
                depth_write: false,
                depth_compare: CompareOp::Always,
                stencil: Some(self.stencil()),
            }),
            color_blend: ColorBlendState {
                blend: self.blend(),
                write_mask: self.writes(),
            },
            viewport: Viewport {
                x: 0.0,
                y: 0.0,
                width: width as f32,
                height: height as f32,
                min_depth: 0.0,
                max_depth: 1.0,
            },
            scissor: Scissor {
                x: 0,
                y: 0,
                width,
                height,
            },
            subpass: 0,
            bind_group_layouts,
        })
    }
}

/// A bound resource: a uniform buffer, or a sampled texture.
enum Res<'t> {
    Uniform(Allocation),
    Texture(&'t Texture),
}

/// One step of a render pass.
enum Op<'t> {
    /// Switch to a pipeline, with its stencil reference.
    Pipe(Pipe),
    /// Bind set 0 with these resources, in the order of the pipeline's bindings.
    Bind(Vec<(u32, Res<'t>)>),
    /// Draw `count` non-indexed vertices from `first`.
    Draw { first: u32, count: u32 },
}

/// Buffers and textures that a frame allocated and must release when it ends.
#[derive(Default)]
struct Arena {
    textures: Vec<Texture>,
    buffers: Vec<StorageBuffer>,
}

fn layout(bindings: &[(u32, BindingType)]) -> Result<BindGroupLayout, GpuError> {
    let entries = bindings
        .iter()
        .map(|&(binding, ty)| BindingEntry { binding, ty })
        .collect();
    BindGroupLayout::new(entries).map_err(dev)
}

/// A full-size view of a single-layer, single-mip texture.
fn full_view(texture: &Texture) -> Result<tpt_prism_image::ImageView<'_>, GpuError> {
    texture
        .view(SubresourceRange {
            base_mip: 0,
            mip_count: 1,
            base_layer: 0,
            layer_count: 1,
        })
        .map_err(dev)
}

/// Allocates and registers a texture with no contents.
fn new_texture(
    device: &Device,
    width: u32,
    height: u32,
    format: Format,
) -> Result<Texture, GpuError> {
    let mut memory = device.texture_memory();
    let texture = Texture::new(
        &mut memory,
        TextureDesc {
            width,
            height,
            array_layers: 1,
            mip_levels: 1,
            format,
        },
    )
    .map_err(dev)?;
    device.register_texture(&texture).map_err(dev)?;
    Ok(texture)
}

/// Allocates a texture and fills it from `bytes`, tightly packed, ready for sampling.
fn sampled_texture(
    device: &Device,
    width: u32,
    height: u32,
    format: Format,
    bytes: &[u8],
) -> Result<Texture, GpuError> {
    let texture = new_texture(device, width, height, format)?;
    let mut host = device.memory();
    let staging = StorageBuffer::new(&mut host, padded(bytes.len() as u64), ALIGN).map_err(dev)?;
    upload(&mut host, &staging, 0, bytes).map_err(dev)?;
    device.register_buffer(&staging).map_err(dev)?;
    device.upload_texture(&texture, &staging).map_err(dev)?;
    device.release_buffer(&staging).map_err(dev)?;
    staging.free(&mut host);
    Ok(texture)
}

/// A size rounded up to the buffer alignment, and at least one alignment unit.
fn padded(bytes: u64) -> u64 {
    bytes.max(ALIGN).next_multiple_of(ALIGN)
}

/// Creates a host buffer holding `bytes`, registered with the device. The caller frees it.
fn staged(device: &Device, bytes: &[u8]) -> Result<StorageBuffer, GpuError> {
    let mut host = device.memory();
    let buffer = StorageBuffer::new(&mut host, padded(bytes.len() as u64), ALIGN).map_err(dev)?;
    if !bytes.is_empty() {
        upload(&mut host, &buffer, 0, bytes).map_err(dev)?;
    }
    device.register_buffer(&buffer).map_err(dev)?;
    Ok(buffer)
}

/// Creates a buffer holding `bytes` for one resource binding. The buffer is owned by `arena`.
fn buffer(device: &Device, bytes: &[u8], arena: &mut Arena) -> Result<Allocation, GpuError> {
    let buffer = staged(device, bytes)?;
    let allocation = buffer.allocation();
    arena.buffers.push(buffer);
    Ok(allocation)
}

/// Copies the top-left `width` x `height` of `src` into `dst`, between passes.
fn copy(
    device: &Device,
    src: &Texture,
    dst: &Texture,
    width: u32,
    height: u32,
) -> Result<(), GpuError> {
    let commands = CommandEncoder::new()
        .copy_texture(src, dst, width, height)
        .finish();
    device.execute(&commands).map_err(dev)
}

/// Runs one render pass. Colour and depth-stencil take their load ops from the arguments. The
/// textures the pass samples, and the attachments, are moved into the layouts it needs first.
/// The pass is executed and waited for before this returns, and its bindings are then reset.
#[allow(clippy::too_many_arguments)]
fn run_pass(
    device: &Device,
    vertices: &StorageBuffer,
    width: u32,
    height: u32,
    colour: &Texture,
    colour_load: LoadOp,
    depth: &Texture,
    depth_load: LoadOp,
    ops: &[Op<'_>],
) -> Result<(), GpuError> {
    let desc = RenderPassDesc {
        color_attachments: vec![AttachmentDesc {
            format: COLOR,
            load_op: colour_load,
            store_op: StoreOp::Store,
        }],
        depth_attachment: Some(AttachmentDesc {
            format: DEPTH,
            load_op: depth_load,
            store_op: StoreOp::Store,
        }),
        clear_depth: 1.0,
        ..Default::default()
    };
    with_render_pass(desc, |rp| -> Result<(), GpuError> {
        device.register_render_pass(&rp).map_err(dev)?;

        let mut pipelines: HashMap<Pipe, GraphicsPipeline<'_>> = HashMap::new();
        for op in ops {
            if let Op::Pipe(pipe) = op {
                if !pipelines.contains_key(pipe) {
                    let pipeline = rp
                        .create_graphics_pipeline(pipe.desc(width, height)?)
                        .map_err(dev)?;
                    device.register_pipeline(&pipeline).map_err(dev)?;
                    pipelines.insert(*pipe, pipeline);
                }
            }
        }

        let framebuffer = rp
            .create_framebuffer(vec![full_view(colour)?, full_view(depth)?])
            .map_err(dev)?;
        device
            .register_framebuffer(&framebuffer, &rp)
            .map_err(dev)?;

        // Layout transitions come before the pass begins.
        let mut idle = CommandEncoder::new().transition_texture(colour, ImageUsage::ColorTarget);
        idle = idle.transition_texture(depth, ImageUsage::DepthTarget);
        for op in ops {
            if let Op::Bind(resources) = op {
                for (_, resource) in resources {
                    if let Res::Texture(texture) = resource {
                        idle = idle.transition_texture(texture, ImageUsage::ShaderRead);
                    }
                }
            }
        }

        let mut enc = idle.begin_render_pass(&rp, &framebuffer);
        enc.bind_vertex_buffer(0, vertices);
        for op in ops {
            match op {
                Op::Pipe(pipe) => {
                    enc.bind_pipeline(&pipelines[pipe]);
                    enc.set_stencil_reference(pipe.reference());
                }
                Op::Bind(resources) => {
                    let entries: Vec<BindingEntry> = resources
                        .iter()
                        .map(|(binding, resource)| BindingEntry {
                            binding: *binding,
                            ty: match resource {
                                Res::Uniform(_) => BindingType::UniformBuffer,
                                Res::Texture(_) => BindingType::SampledTexture,
                            },
                        })
                        .collect();
                    let set_layout = BindGroupLayout::new(entries).map_err(dev)?;
                    let mut bound = Vec::with_capacity(resources.len());
                    for (binding, resource) in resources {
                        let resource = match resource {
                            Res::Uniform(allocation) => BindingResource::UniformBuffer(*allocation),
                            Res::Texture(texture) => {
                                BindingResource::SampledTexture(full_view(texture)?)
                            }
                        };
                        bound.push((*binding, resource));
                    }
                    let group = BindGroup::new(&set_layout, bound).map_err(dev)?;
                    device
                        .register_bind_group(&group, &set_layout)
                        .map_err(dev)?;
                    enc.bind_group(0, &group);
                }
                Op::Draw { first, count } => enc.draw_range(*first, *count),
            }
        }
        let commands = enc.end().finish();
        device.execute(&commands).map_err(dev)?;
        // Bind groups are per pass: their descriptor sets go back to the pool now.
        device.reset_bindings().map_err(dev)
    })
    .map_err(dev)?
}

impl GpuRenderer {
    /// Opens the Vulkan device and creates the 1x1 stand-in textures. Returns
    /// [`GpuError::NoAdapter`] when no Vulkan device is available.
    pub fn new() -> Result<Self, GpuError> {
        let device = Device::new_headless(MEMORY_BYTES).map_err(gpu_err)?;
        let white = sampled_texture(&device, 1, 1, COLOR, &[255, 255, 255, 255])?;
        let dummy = sampled_texture(&device, 1, 1, FLOAT, &[0; 16])?;
        Ok(GpuRenderer {
            device,
            white,
            dummy,
        })
    }

    /// Executes `list` on the GPU and returns the premultiplied RGBA8 frame.
    pub fn render(&self, list: &DrawList) -> Result<Frame, GpuError> {
        for paint in &list.paints {
            if let Paint::LinearGradient { stops, .. } | Paint::RadialGradient { stops, .. } =
                &paint.paint
            {
                if stops.len() > MAX_STOPS {
                    return Err(GpuError::TooManyStops(stops.len()));
                }
            }
        }
        let mut arena = Arena::default();
        let pixels = self.draw_all(list, &mut arena);
        // Release whatever the frame allocated, even when drawing failed.
        let released = self.release(&mut arena);
        let pixels = pixels?;
        released?;
        Ok(Frame {
            width: list.width,
            height: list.height,
            pixels,
        })
    }

    fn release(&self, arena: &mut Arena) -> Result<(), GpuError> {
        let mut texture_memory = self.device.texture_memory();
        let mut host = self.device.memory();
        for texture in arena.textures.drain(..) {
            self.device.release_texture(&texture).map_err(dev)?;
            texture.free(&mut texture_memory);
        }
        for buffer in arena.buffers.drain(..) {
            self.device.release_buffer(&buffer).map_err(dev)?;
            buffer.free(&mut host);
        }
        Ok(())
    }

    /// Draws every command of `list` and returns the target's premultiplied RGBA8 texels.
    fn draw_all(&self, list: &DrawList, arena: &mut Arena) -> Result<Vec<u8>, GpuError> {
        let device = &*self.device;
        let (w, h) = (list.width, list.height);
        // Vulkan clip space points y down, so row 0 is at NDC -1: no flip is needed.
        let to_ndc = |p: Vec2| [p.x / w as f32 * 2.0 - 1.0, p.y / h as f32 * 2.0 - 1.0];

        // Triangles, expanded from the index list so every draw is a range of one vertex buffer.
        // Triangle `k` of the index list is at vertices `3k..3k+3`, so index ranges are vertex
        // ranges. Each command's quad is six vertices appended after them.
        let mut verts: Vec<[f32; 2]> = list
            .indices
            .iter()
            .map(|&i| to_ndc(list.positions[i as usize]))
            .collect();
        let mut quad_first: Vec<u32> = Vec::with_capacity(list.commands.len());
        for cmd in &list.commands {
            let b = match *cmd {
                Command::ClipMask { bounds, .. }
                | Command::Fill { bounds, .. }
                | Command::BlurredFill { bounds, .. } => bounds,
                Command::BeginGroup | Command::EndGroup { .. } => Rect {
                    x: 0.0,
                    y: 0.0,
                    w: list.width as f32,
                    h: list.height as f32,
                },
            };
            let c = [
                to_ndc(Vec2::new(b.x, b.y)),
                to_ndc(Vec2::new(b.x + b.w, b.y)),
                to_ndc(Vec2::new(b.x + b.w, b.y + b.h)),
                to_ndc(Vec2::new(b.x, b.y + b.h)),
            ];
            quad_first.push(verts.len() as u32);
            verts.extend_from_slice(&[c[0], c[1], c[2], c[0], c[2], c[3]]);
        }
        let vertex_bytes = bytes_of_f32(verts.iter().flatten().copied());
        let vertices = staged(device, &vertex_bytes)?;

        // The target, the depth-stencil the passes share, and the canvas copy blends read.
        let target = new_texture(device, w, h, COLOR)?;
        let depth = new_texture(device, w, h, DEPTH)?;
        let dst_copy = new_texture(device, w, h, COLOR)?;
        let layers: Vec<Texture> = (0..list.clip_layers)
            .map(|_| new_texture(device, w, h, COLOR))
            .collect::<Result<_, _>>()?;
        // Each registered image becomes a float texture, so pattern samples match the reference.
        let mut images: Vec<(ImageId, u32, u32, Texture)> = Vec::with_capacity(list.images.len());
        for image in &list.images {
            let bytes: Vec<u8> = image
                .pixels
                .iter()
                .flat_map(|p| p.iter().flat_map(|c| c.to_le_bytes()))
                .collect();
            let texture = sampled_texture(device, image.width, image.height, FLOAT, &bytes)?;
            images.push((image.id, image.width, image.height, texture));
        }

        // Clear the target and the stencil. This pass draws nothing.
        run_pass(
            device,
            &vertices,
            w,
            h,
            &target,
            LoadOp::Clear,
            &depth,
            LoadOp::Clear,
            &[],
        )?;

        let mut groups: Vec<Texture> = Vec::new();
        for (cmd, &q) in list.commands.iter().zip(&quad_first) {
            match *cmd {
                Command::BeginGroup => {
                    let group = new_texture(device, w, h, COLOR)?;
                    // A pass with no draws clears the new layer to transparent.
                    run_pass(
                        device,
                        &vertices,
                        w,
                        h,
                        &group,
                        LoadOp::Clear,
                        &depth,
                        LoadOp::Load,
                        &[],
                    )?;
                    groups.push(group);
                }
                Command::EndGroup { alpha } => {
                    let group = groups
                        .pop()
                        .ok_or(GpuError::Device("EndGroup without a BeginGroup".into()))?;
                    let parent: &Texture = groups.last().unwrap_or(&target);
                    let alpha = buffer(
                        device,
                        &bytes_of_f32([alpha, 0.0, 0.0, 0.0].into_iter()),
                        arena,
                    )?;
                    run_pass(
                        device,
                        &vertices,
                        w,
                        h,
                        parent,
                        LoadOp::Load,
                        &depth,
                        LoadOp::Load,
                        &[
                            Op::Pipe(Pipe::Composite),
                            Op::Bind(vec![(6, Res::Texture(&group)), (7, Res::Uniform(alpha))]),
                            Op::Draw { first: q, count: 6 },
                        ],
                    )?;
                    arena.textures.push(group);
                }
                Command::ClipMask {
                    layer,
                    parent,
                    tris,
                    ..
                } => {
                    let parent_tex = parent.map_or(&self.white, |p| &layers[p as usize]);
                    run_pass(
                        device,
                        &vertices,
                        w,
                        h,
                        &layers[layer as usize],
                        LoadOp::Clear,
                        &depth,
                        LoadOp::Load,
                        &[
                            Op::Pipe(Pipe::Wind),
                            Op::Draw {
                                first: tris.first,
                                count: tris.count,
                            },
                            Op::Pipe(Pipe::ClipCover),
                            Op::Bind(vec![(1, Res::Texture(parent_tex))]),
                            Op::Draw { first: q, count: 6 },
                            Op::Pipe(Pipe::Clear),
                            Op::Draw { first: q, count: 6 },
                        ],
                    )?;
                }
                Command::BlurredFill {
                    tris,
                    rule,
                    mask_paint,
                    paint,
                    clip,
                    blend,
                    radii,
                    ..
                } => {
                    // The mask and a scratch texture, both the size of the canvas. Every pass
                    // clears its target, so pixels outside the blurred area stay transparent.
                    let mask = new_texture(device, w, h, COLOR)?;
                    let scratch = new_texture(device, w, h, COLOR)?;
                    let cover = match rule {
                        FillRule::NonZero => Pipe::CoverNonzero,
                        FillRule::EvenOdd => Pipe::CoverEvenodd,
                    };

                    // The shape goes into the mask as white coverage, by the same stencil-then-cover
                    // steps as an ordinary fill.
                    let mask_paint = buffer(
                        device,
                        &paint_bytes(&list.paints[mask_paint as usize], None)?,
                        arena,
                    )?;
                    run_pass(
                        device,
                        &vertices,
                        w,
                        h,
                        &mask,
                        LoadOp::Clear,
                        &depth,
                        LoadOp::Load,
                        &[
                            Op::Pipe(Pipe::Wind),
                            Op::Draw {
                                first: tris.first,
                                count: tris.count,
                            },
                            Op::Pipe(cover),
                            Op::Bind(vec![
                                (0, Res::Uniform(mask_paint)),
                                (1, Res::Texture(&self.white)),
                                (2, Res::Texture(&self.dummy)),
                            ]),
                            Op::Draw { first: q, count: 6 },
                            Op::Pipe(Pipe::Clear),
                            Op::Draw { first: q, count: 6 },
                        ],
                    )?;

                    // A horizontal then a vertical box pass for each radius. A zero radius does
                    // nothing, so it is skipped. Each pass reads one texture and writes the other.
                    for &r in radii.iter().filter(|&&r| r > 0) {
                        for (src, dst, dir) in
                            [(&mask, &scratch, [1u32, 0]), (&scratch, &mask, [0, 1])]
                        {
                            let params =
                                buffer(device, &bytes_of_u32(&[r, dir[0], dir[1], 0]), arena)?;
                            run_pass(
                                device,
                                &vertices,
                                w,
                                h,
                                dst,
                                LoadOp::Clear,
                                &depth,
                                LoadOp::Load,
                                &[
                                    Op::Pipe(Pipe::Blur),
                                    Op::Bind(vec![
                                        (6, Res::Texture(src)),
                                        (8, Res::Uniform(params)),
                                    ]),
                                    Op::Draw { first: q, count: 6 },
                                ],
                            )?;
                        }
                    }

                    // The paint, covered where the blurred mask is set and the clip allows.
                    let cur: &Texture = groups.last().unwrap_or(&target);
                    let pattern = pattern_texture(&list.paints[paint as usize].paint, &images);
                    let pattern_size = pattern.map(|(_, w, h)| (w, h));
                    let pat = pattern.map_or(&self.dummy, |(t, _, _)| t);
                    let paint_uniform = buffer(
                        device,
                        &paint_bytes(&list.paints[paint as usize], pattern_size)?,
                        arena,
                    )?;
                    let clip_tex = clip.map_or(&self.white, |c| &layers[c as usize]);
                    if blend == BlendMode::Normal {
                        run_pass(
                            device,
                            &vertices,
                            w,
                            h,
                            cur,
                            LoadOp::Load,
                            &depth,
                            LoadOp::Load,
                            &[
                                Op::Pipe(Pipe::MaskFill),
                                Op::Bind(vec![
                                    (0, Res::Uniform(paint_uniform)),
                                    (1, Res::Texture(clip_tex)),
                                    (2, Res::Texture(pat)),
                                    (6, Res::Texture(&mask)),
                                ]),
                                Op::Draw { first: q, count: 6 },
                            ],
                        )?;
                    } else {
                        let mode =
                            buffer(device, &bytes_of_u32(&[blend_index(blend), 0, 0, 0]), arena)?;
                        // The blend reads the canvas as it was before this shadow.
                        copy(device, cur, &dst_copy, w, h)?;
                        run_pass(
                            device,
                            &vertices,
                            w,
                            h,
                            cur,
                            LoadOp::Load,
                            &depth,
                            LoadOp::Load,
                            &[
                                Op::Pipe(Pipe::MaskBlend),
                                Op::Bind(vec![
                                    (0, Res::Uniform(paint_uniform)),
                                    (1, Res::Texture(clip_tex)),
                                    (2, Res::Texture(pat)),
                                    (3, Res::Uniform(mode)),
                                    (5, Res::Texture(&dst_copy)),
                                    (6, Res::Texture(&mask)),
                                ]),
                                Op::Draw { first: q, count: 6 },
                            ],
                        )?;
                    }
                    arena.textures.push(mask);
                    arena.textures.push(scratch);
                }
                Command::Fill {
                    tris,
                    rule,
                    paint,
                    clip,
                    blend,
                    ..
                } if blend != BlendMode::Normal => {
                    let cur: &Texture = groups.last().unwrap_or(&target);
                    let pattern = pattern_texture(&list.paints[paint as usize].paint, &images);
                    let pattern_size = pattern.map(|(_, w, h)| (w, h));
                    let pat = pattern.map_or(&self.dummy, |(t, _, _)| t);
                    let paint_uniform = buffer(
                        device,
                        &paint_bytes(&list.paints[paint as usize], pattern_size)?,
                        arena,
                    )?;
                    let clip_tex = clip.map_or(&self.white, |c| &layers[c as usize]);
                    let mode =
                        buffer(device, &bytes_of_u32(&[blend_index(blend), 0, 0, 0]), arena)?;
                    let pipe = match rule {
                        FillRule::NonZero => Pipe::BlendNonzero,
                        FillRule::EvenOdd => Pipe::BlendEvenodd,
                    };
                    // The stencil pass goes first, alone, so the copy sees the canvas as it was.
                    run_pass(
                        device,
                        &vertices,
                        w,
                        h,
                        cur,
                        LoadOp::Load,
                        &depth,
                        LoadOp::Load,
                        &[
                            Op::Pipe(Pipe::Wind),
                            Op::Draw {
                                first: tris.first,
                                count: tris.count,
                            },
                        ],
                    )?;
                    copy(device, cur, &dst_copy, w, h)?;
                    run_pass(
                        device,
                        &vertices,
                        w,
                        h,
                        cur,
                        LoadOp::Load,
                        &depth,
                        LoadOp::Load,
                        &[
                            Op::Pipe(pipe),
                            Op::Bind(vec![
                                (0, Res::Uniform(paint_uniform)),
                                (1, Res::Texture(clip_tex)),
                                (2, Res::Texture(pat)),
                                (3, Res::Uniform(mode)),
                                (5, Res::Texture(&dst_copy)),
                            ]),
                            Op::Draw { first: q, count: 6 },
                            Op::Pipe(Pipe::Clear),
                            Op::Draw { first: q, count: 6 },
                        ],
                    )?;
                }
                Command::Fill {
                    tris,
                    rule,
                    paint,
                    clip,
                    ..
                } => {
                    let cur: &Texture = groups.last().unwrap_or(&target);
                    let pattern = pattern_texture(&list.paints[paint as usize].paint, &images);
                    let pattern_size = pattern.map(|(_, w, h)| (w, h));
                    let pat = pattern.map_or(&self.dummy, |(t, _, _)| t);
                    let paint_uniform = buffer(
                        device,
                        &paint_bytes(&list.paints[paint as usize], pattern_size)?,
                        arena,
                    )?;
                    let clip_tex = clip.map_or(&self.white, |c| &layers[c as usize]);
                    let cover = match rule {
                        FillRule::NonZero => Pipe::CoverNonzero,
                        FillRule::EvenOdd => Pipe::CoverEvenodd,
                    };
                    run_pass(
                        device,
                        &vertices,
                        w,
                        h,
                        cur,
                        LoadOp::Load,
                        &depth,
                        LoadOp::Load,
                        &[
                            Op::Pipe(Pipe::Wind),
                            Op::Draw {
                                first: tris.first,
                                count: tris.count,
                            },
                            Op::Pipe(cover),
                            Op::Bind(vec![
                                (0, Res::Uniform(paint_uniform)),
                                (1, Res::Texture(clip_tex)),
                                (2, Res::Texture(pat)),
                            ]),
                            Op::Draw { first: q, count: 6 },
                            Op::Pipe(Pipe::Clear),
                            Op::Draw { first: q, count: 6 },
                        ],
                    )?;
                }
            }
        }

        // The target is read back once every pass has finished.
        let pixels = device.read_texture(&target).map_err(dev)?;

        arena.buffers.push(vertices);
        arena.textures.push(target);
        arena.textures.push(depth);
        arena.textures.push(dst_copy);
        arena.textures.extend(layers);
        arena
            .textures
            .extend(images.into_iter().map(|(_, _, _, t)| t));
        arena.textures.extend(groups);
        Ok(pixels)
    }
}

/// The view and size of the image a pattern paint samples, when `paint` is a pattern.
fn pattern_texture<'a>(
    paint: &Paint,
    images: &'a [(ImageId, u32, u32, Texture)],
) -> Option<(&'a Texture, u32, u32)> {
    let Paint::Pattern { image, .. } = paint else {
        return None;
    };
    let (_, w, h, texture) = images.iter().find(|(k, ..)| k == image)?;
    Some((texture, *w, *h))
}

/// Bytes of the `Paint` uniform for one fill. The layout must match `canvas.hlsl`.
fn paint_bytes(entry: &PaintEntry, pattern: Option<(u32, u32)>) -> Result<Vec<u8>, GpuError> {
    let mut b: Vec<u8> = Vec::with_capacity(PAINT_BYTES);
    let push_f = |b: &mut Vec<u8>, v: f32| b.extend_from_slice(&v.to_le_bytes());
    let push_u = |b: &mut Vec<u8>, v: u32| b.extend_from_slice(&v.to_le_bytes());
    let m: Affine2 = entry.device_to_user;
    // A pattern maps user space into its image: the inverse of its transform, and the size.
    let (pat_inv, pat_size) = match &entry.paint {
        Paint::Pattern { transform, .. } => {
            let (w, h) = pattern
                .ok_or_else(|| GpuError::Device("pattern image is not registered".into()))?;
            (
                transform.invert().unwrap_or(Affine2::IDENTITY),
                [w as f32, h as f32],
            )
        }
        _ => (Affine2::IDENTITY, [0.0, 0.0]),
    };
    let (kind, space, spread, count, color, geom, stops) = match &entry.paint {
        Paint::Solid(c) => (0u32, 0u32, 0u32, 0u32, *c, [0.0; 4], &[][..]),
        Paint::LinearGradient {
            start,
            end,
            stops,
            spread,
            space,
        } => (
            1,
            space_tag(*space),
            spread_tag(*spread),
            stops.len() as u32,
            Color::TRANSPARENT,
            [start.x, start.y, end.x, end.y],
            &stops[..],
        ),
        Paint::RadialGradient {
            center,
            radius,
            stops,
            spread,
            space,
        } => (
            2,
            space_tag(*space),
            spread_tag(*spread),
            stops.len() as u32,
            Color::TRANSPARENT,
            [center.x, center.y, *radius, 0.0],
            &stops[..],
        ),
        Paint::Pattern { .. } => (
            3u32,
            0u32,
            0u32,
            0u32,
            Color::TRANSPARENT,
            [0.0; 4],
            &[][..],
        ),
    };
    push_u(&mut b, kind);
    push_u(&mut b, space);
    push_u(&mut b, spread);
    push_u(&mut b, count);
    for v in [color.r, color.g, color.b, color.a] {
        push_f(&mut b, v);
    }
    for v in geom {
        push_f(&mut b, v);
    }
    for v in [m.a, m.b, m.c, m.d] {
        push_f(&mut b, v);
    }
    for v in [m.e, m.f, 0.0, 0.0] {
        push_f(&mut b, v);
    }
    // Stop offsets, then colours (decoded to linear when interpolating in linear space).
    let linear = space_tag(match &entry.paint {
        Paint::LinearGradient { space, .. } | Paint::RadialGradient { space, .. } => *space,
        _ => ColorSpace::Srgb,
    }) == 1;
    let mut offsets = [0.0f32; MAX_STOPS * 4];
    let mut colors = [0.0f32; MAX_STOPS * 4];
    for (i, s) in stops.iter().enumerate() {
        offsets[i * 4] = s.offset;
        let c = if linear {
            Color::rgba(
                srgb_to_linear(s.color.r),
                srgb_to_linear(s.color.g),
                srgb_to_linear(s.color.b),
                s.color.a,
            )
        } else {
            s.color
        };
        colors[i * 4..i * 4 + 4].copy_from_slice(&[c.r, c.g, c.b, c.a]);
    }
    for v in offsets.iter().chain(colors.iter()) {
        push_f(&mut b, *v);
    }
    for v in [pat_inv.a, pat_inv.b, pat_inv.c, pat_inv.d] {
        push_f(&mut b, v);
    }
    for v in [pat_inv.e, pat_inv.f, pat_size[0], pat_size[1]] {
        push_f(&mut b, v);
    }
    // A drawn image's source rectangle, in image pixels. Zero width means no crop.
    let crop = entry.clip_image.map_or([0.0; 4], |r| [r.x, r.y, r.w, r.h]);
    for v in crop {
        push_f(&mut b, v);
    }
    debug_assert_eq!(b.len(), PAINT_BYTES);
    Ok(b)
}

/// The index of a blend mode in `canvas.hlsl`, which follows the order of `BlendMode`.
fn blend_index(mode: BlendMode) -> u32 {
    match mode {
        BlendMode::Normal => 0,
        BlendMode::Multiply => 1,
        BlendMode::Screen => 2,
        BlendMode::Overlay => 3,
        BlendMode::Darken => 4,
        BlendMode::Lighten => 5,
        BlendMode::Difference => 6,
        BlendMode::Exclusion => 7,
        BlendMode::Hue => 8,
        BlendMode::Saturation => 9,
        BlendMode::Color => 10,
        BlendMode::Luminosity => 11,
    }
}

fn space_tag(s: ColorSpace) -> u32 {
    match s {
        ColorSpace::Srgb => 0,
        ColorSpace::LinearSrgb => 1,
    }
}

fn spread_tag(s: SpreadMode) -> u32 {
    match s {
        SpreadMode::Pad => 0,
        SpreadMode::Repeat => 1,
        SpreadMode::Reflect => 2,
    }
}

fn bytes_of_f32(values: impl Iterator<Item = f32>) -> Vec<u8> {
    values.flat_map(|v| v.to_le_bytes()).collect()
}

fn bytes_of_u32(values: &[u32]) -> Vec<u8> {
    values.iter().flat_map(|v| v.to_le_bytes()).collect()
}

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
mod readme_examples {}
