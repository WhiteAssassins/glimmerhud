//! Draws the one-line HUD into a swapchain image right before it is presented.
//!
//! Per device (shared by its swapchains): a render pass that loads the game's image and
//! a tiny glyph atlas (R8) per text size. Per swapchain: one host-visible buffer of
//! glyph quads per image and, per image, a command buffer that is recorded once. Per frame the present thread only submits that command
//! buffer; the quads of an image are rewritten only when the HUD text changes.

use ash::vk;
use ash::vk::Handle;
use std::io::Cursor;

use crate::config::{Config, Corner};

const FONT: &[u8] = include_bytes!("../assets/NotoSansMono-Medium-glimmer.ttf");
const VERT_SPV: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/overlay.vert.spv"));
const FRAG_SPV: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/overlay.frag.spv"));

/// Glyph quads per image (shadow + text, so half of this in characters).
const MAX_QUADS: usize = 128;
const SHADOW_RATIO: f32 = 0.62;
const EXTRA_CHARS: [char; 3] = ['·', '°', '•'];

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Quad {
    rect: [f32; 4],
    uv: [f32; 4],
    color: [f32; 4],
}

struct QuadBlock([Quad; MAX_QUADS]);

impl Default for QuadBlock {
    fn default() -> Self {
        QuadBlock([Quad::default(); MAX_QUADS])
    }
}

#[derive(Clone, Copy)]
struct Glyph {
    uv: [f32; 4],
    xmin: f32,
    ymin: f32,
    w: f32,
    h: f32,
    advance: f32,
}

fn glyph_slot(c: char) -> Option<usize> {
    match c {
        ' '..='~' => Some(c as usize - 32),
        _ => EXTRA_CHARS.iter().position(|&e| e == c).map(|i| 95 + i),
    }
}

#[derive(Default, Clone)]
struct Atlas {
    glyphs: Vec<Option<Glyph>>,
    px: f32,
    ascent: f32,
    descent: f32,
    width: u32,
    height: u32,
    pixels: Vec<u8>,
}

impl Atlas {
    /// Rasterizes the font at the size used on screen, so glyphs are pixel-exact.
    fn new(px: f32) -> Self {
        let font = fontdue::Font::from_bytes(
            FONT,
            fontdue::FontSettings {
                scale: px,
                ..Default::default()
            },
        )
        .expect("embedded font");
        let chars = (32u8..127).map(char::from).chain(EXTRA_CHARS);
        let rasters: Vec<_> = chars.map(|c| (c, font.rasterize(c, px))).collect();

        const PAD: u32 = 1;
        let width = rasters
            .iter()
            .map(|(_, (m, _))| m.width as u32 + 2 * PAD)
            .sum::<u32>();
        let height = rasters
            .iter()
            .map(|(_, (m, _))| m.height as u32)
            .max()
            .unwrap_or(1)
            + 2 * PAD;
        let mut pixels = vec![0u8; (width * height) as usize];
        let mut glyphs = vec![None; 95 + EXTRA_CHARS.len()];
        let mut x = 0;
        for (c, (m, bitmap)) in rasters {
            let (gx, gy) = (x + PAD, PAD);
            for row in 0..m.height {
                let dst = (gy as usize + row) * width as usize + gx as usize;
                pixels[dst..dst + m.width]
                    .copy_from_slice(&bitmap[row * m.width..(row + 1) * m.width]);
            }
            let (w, h) = (width as f32, height as f32);
            if let Some(slot) = glyph_slot(c) {
                glyphs[slot] = Some(Glyph {
                    uv: [
                        gx as f32 / w,
                        gy as f32 / h,
                        (gx as f32 + m.width as f32) / w,
                        (gy as f32 + m.height as f32) / h,
                    ],
                    xmin: m.xmin as f32,
                    ymin: m.ymin as f32,
                    w: m.width as f32,
                    h: m.height as f32,
                    advance: m.advance_width,
                });
            }
            x += m.width as u32 + 2 * PAD;
        }
        let (ascent, descent) = font
            .horizontal_line_metrics(px)
            .map_or((px, 0.0), |l| (l.ascent, l.descent));
        Self {
            glyphs,
            px,
            ascent,
            descent,
            width,
            height,
            pixels,
        }
    }

    fn margin(&self) -> f32 {
        (self.px * 0.9).round()
    }

    fn shadow(&self) -> f32 {
        (self.px / 14.0).round().max(1.0)
    }

    fn line_height(&self) -> f32 {
        self.ascent - self.descent
    }

    fn line_top(&self, extent: vk::Extent2D, corner: Corner) -> f32 {
        match corner {
            Corner::TopLeft | Corner::TopRight => self.margin(),
            Corner::BottomLeft | Corner::BottomRight => {
                extent.height as f32 - self.margin() - self.line_height()
            }
        }
    }

    /// Band of the image the text (and its shadow) can touch: only this part is drawn.
    fn text_band(&self, extent: vk::Extent2D, corner: Corner) -> vk::Rect2D {
        let top = (self.line_top(extent, corner) - 1.0).floor().max(0.0);
        let bottom = (top + self.line_height() + self.shadow() + 3.0)
            .ceil()
            .min(extent.height as f32);
        vk::Rect2D {
            offset: vk::Offset2D {
                x: 0,
                y: top as i32,
            },
            extent: vk::Extent2D {
                width: extent.width,
                height: (bottom - top).max(1.0) as u32,
            },
        }
    }

    /// Lays `text` out in the configured corner: a soft shadow pass, then the text.
    /// Always fills `out` with exactly MAX_QUADS quads (unused ones have zero size).
    fn layout(
        &self,
        text: &str,
        extent: vk::Extent2D,
        cfg: &Config,
        brightness: f32,
        out: &mut [Quad; MAX_QUADS],
    ) {
        const MAX_GLYPHS: usize = MAX_QUADS / 2;
        let mut rects = [([0.0f32; 4], [0.0f32; 4]); MAX_GLYPHS];
        let mut n = 0;
        let mut pen = 0.0;
        for c in text.chars() {
            let Some(g) = glyph_slot(c).and_then(|s| self.glyphs[s]) else {
                continue;
            };
            if g.w > 0.0 && g.h > 0.0 && n < MAX_GLYPHS {
                rects[n] = ([pen + g.xmin, -g.ymin - g.h, g.w, g.h], g.uv);
                n += 1;
            }
            pen += g.advance;
        }
        let x0 = match cfg.corner {
            Corner::TopLeft | Corner::BottomLeft => self.margin(),
            Corner::TopRight | Corner::BottomRight => extent.width as f32 - self.margin() - pen,
        };
        let baseline = self.line_top(extent, cfg.corner) + self.ascent;
        let shadow = self.shadow();
        let text_color = [brightness, brightness, brightness, cfg.opacity];
        let shadow_color = [0.0, 0.0, 0.0, cfg.opacity * SHADOW_RATIO];

        *out = [Quad::default(); MAX_QUADS];
        for (i, &([x, y, w, h], uv)) in rects[..n].iter().enumerate() {
            let (x, y) = ((x + x0).round(), (y + baseline).round());
            out[i] = Quad {
                rect: [x + shadow, y + shadow, w, h],
                uv,
                color: shadow_color,
            };
            out[n + i] = Quad {
                rect: [x, y, w, h],
                uv,
                color: text_color,
            };
        }
    }
}

#[derive(Default, Clone, Copy)]
struct Frame {
    view: vk::ImageView,
    framebuffer: vk::Framebuffer,
    cmd: vk::CommandBuffer,
    done: vk::Semaphore,
    /// Signalled by this image's last HUD submit.
    fence: vk::Fence,
    /// `fence` belongs to a submit that hasn't been waited on yet.
    in_flight: bool,
    /// HUD text generation currently written in this image's quads.
    generation: u64,
}

/// Device-wide objects that don't depend on a swapchain.
#[derive(Clone, Copy)]
struct Base {
    set_layout: vk::DescriptorSetLayout,
    pipeline_layout: vk::PipelineLayout,
    sampler: vk::Sampler,
}

/// Render pass and pipeline for one swapchain format.
#[derive(Clone, Copy)]
struct Pipe {
    format: vk::Format,
    render_pass: vk::RenderPass,
    pipeline: vk::Pipeline,
}

/// The glyph atlas at one text size, uploaded on one queue family.
#[derive(Default)]
struct Glyphs {
    family: u32,
    px: u32,
    atlas: Atlas,
    image: vk::Image,
    mem: vk::DeviceMemory,
    view: vk::ImageView,
    desc_pool: vk::DescriptorPool,
    desc_set: vk::DescriptorSet,
}

/// What every swapchain of a device can share. Building it (font raster, pipeline,
/// atlas upload with a CPU wait) is the slow part of a HUD, so a recreated swapchain
/// (resize, alt-tab, mode change) reuses it instead of stalling the present thread.
/// Lives until the device is destroyed; at most one atlas per text size and family.
#[derive(Default)]
pub struct Cache {
    base: Option<Base>,
    pipes: Vec<Pipe>,
    glyphs: Vec<Glyphs>,
    /// An atlas upload timed out (GPU hang?): never free anything it may touch.
    leak: bool,
}

#[derive(Default)]
pub struct Overlay {
    pub family: u32,
    extent: vk::Extent2D,
    brightness: f32,
    pool: vk::CommandPool,
    render_pass: vk::RenderPass,
    pipeline_layout: vk::PipelineLayout,
    pipeline: vk::Pipeline,
    desc_set: vk::DescriptorSet,
    quads: vk::Buffer,
    quads_mem: vk::DeviceMemory,
    /// Persistent mapping of `quads_mem` (stored as an address to stay `Send`).
    quads_ptr: usize,
    atlas: Atlas,
    frames: Vec<Frame>,
    scratch: Box<QuadBlock>,
    scratch_generation: u64,
    /// Wait-stage masks for the submit; grows to the largest semaphore count seen.
    wait_stages: Vec<vk::PipelineStageFlags>,
}

const QUADS_STRIDE: u64 = (MAX_QUADS * size_of::<Quad>()) as u64;

/// How long `destroy` waits for the last HUD submits before leaking them instead.
const DESTROY_TIMEOUT_NS: u64 = 2_000_000_000;
/// How long a present waits for the previous HUD submit on the same image.
const DRAW_TIMEOUT_NS: u64 = 1_000_000_000;

fn find_memory(
    props: &vk::PhysicalDeviceMemoryProperties,
    bits: u32,
    flags: vk::MemoryPropertyFlags,
) -> Option<u32> {
    (0..props.memory_type_count).find(|&i| {
        bits & (1 << i) != 0
            && props.memory_types[i as usize]
                .property_flags
                .contains(flags)
    })
}

unsafe fn alloc(
    dev: &ash::Device,
    props: &vk::PhysicalDeviceMemoryProperties,
    req: vk::MemoryRequirements,
    flags: &[vk::MemoryPropertyFlags],
) -> Result<vk::DeviceMemory, vk::Result> {
    let index = flags
        .iter()
        .find_map(|&f| find_memory(props, req.memory_type_bits, f))
        .ok_or(vk::Result::ERROR_OUT_OF_DEVICE_MEMORY)?;
    unsafe {
        dev.allocate_memory(
            &vk::MemoryAllocateInfo::default()
                .allocation_size(req.size)
                .memory_type_index(index),
            None,
        )
    }
}

/// Text brightness for the swapchain's color space: HDR outputs need a different
/// value to look like the ~200 nit white of an SDR screen.
fn brightness_for(color_space: vk::ColorSpaceKHR) -> f32 {
    match color_space {
        // PQ code value for ~200 nits.
        vk::ColorSpaceKHR::HDR10_ST2084_EXT => 0.58,
        // scRGB: 1.0 = 80 nits.
        vk::ColorSpaceKHR::EXTENDED_SRGB_LINEAR_EXT => 2.5,
        _ => 1.0,
    }
}

/// Text size follows the output height: ~15 px at 1080p.
fn text_px(height: u32, scale: f32) -> u32 {
    (height as f32 / 1080.0 * 15.0 * scale)
        .clamp(9.0, 96.0)
        .round() as u32
}

impl Cache {
    unsafe fn base(&mut self, dev: &ash::Device) -> Result<Base, vk::Result> {
        if let Some(b) = self.base {
            return Ok(b);
        }
        unsafe {
            let binding = [vk::DescriptorSetLayoutBinding::default()
                .binding(0)
                .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::FRAGMENT)];
            let set_layout = dev.create_descriptor_set_layout(
                &vk::DescriptorSetLayoutCreateInfo::default().bindings(&binding),
                None,
            )?;
            let push = [vk::PushConstantRange::default()
                .stage_flags(vk::ShaderStageFlags::VERTEX)
                .offset(0)
                .size(8)];
            let pipeline_layout = match dev.create_pipeline_layout(
                &vk::PipelineLayoutCreateInfo::default()
                    .set_layouts(std::slice::from_ref(&set_layout))
                    .push_constant_ranges(&push),
                None,
            ) {
                Ok(l) => l,
                Err(e) => {
                    dev.destroy_descriptor_set_layout(set_layout, None);
                    return Err(e);
                }
            };
            let sampler = match dev.create_sampler(
                &vk::SamplerCreateInfo::default()
                    .mag_filter(vk::Filter::NEAREST)
                    .min_filter(vk::Filter::NEAREST)
                    .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                    .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                    .address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE),
                None,
            ) {
                Ok(s) => s,
                Err(e) => {
                    dev.destroy_pipeline_layout(pipeline_layout, None);
                    dev.destroy_descriptor_set_layout(set_layout, None);
                    return Err(e);
                }
            };
            let b = Base {
                set_layout,
                pipeline_layout,
                sampler,
            };
            self.base = Some(b);
            Ok(b)
        }
    }

    unsafe fn pipe(
        &mut self,
        dev: &ash::Device,
        base: Base,
        format: vk::Format,
    ) -> Result<Pipe, vk::Result> {
        if let Some(p) = self.pipes.iter().find(|p| p.format == format) {
            return Ok(*p);
        }
        unsafe {
            let render_pass = create_render_pass(dev, format)?;
            match create_pipeline(dev, base.pipeline_layout, render_pass) {
                Ok(pipeline) => {
                    let p = Pipe {
                        format,
                        render_pass,
                        pipeline,
                    };
                    self.pipes.push(p);
                    Ok(p)
                }
                Err(e) => {
                    dev.destroy_render_pass(render_pass, None);
                    Err(e)
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn glyphs(
        &mut self,
        dev: &ash::Device,
        base: Base,
        set_loader_data: crate::SetDeviceLoaderData,
        mem_props: &vk::PhysicalDeviceMemoryProperties,
        family: u32,
        queue: vk::Queue,
        px: u32,
    ) -> Result<&Glyphs, vk::Result> {
        if let Some(i) = self
            .glyphs
            .iter()
            .position(|g| g.family == family && g.px == px)
        {
            return Ok(&self.glyphs[i]);
        }
        let mut g = Glyphs {
            family,
            px,
            atlas: Atlas::new(px as f32),
            ..Default::default()
        };
        match unsafe { g.init(dev, base, set_loader_data, mem_props, queue, &mut self.leak) } {
            Ok(()) => {
                self.glyphs.push(g);
                Ok(self.glyphs.last().unwrap())
            }
            Err(e) => {
                if !self.leak {
                    unsafe { g.destroy(dev) };
                }
                Err(e)
            }
        }
    }

    /// Frees everything, unless an upload never finished. Overlays using it must be gone.
    pub unsafe fn destroy(&mut self, dev: &ash::Device) {
        let c = std::mem::take(self);
        if c.leak {
            return;
        }
        unsafe {
            for mut g in c.glyphs {
                g.destroy(dev);
            }
            for p in c.pipes {
                dev.destroy_pipeline(p.pipeline, None);
                dev.destroy_render_pass(p.render_pass, None);
            }
            if let Some(b) = c.base {
                dev.destroy_sampler(b.sampler, None);
                dev.destroy_pipeline_layout(b.pipeline_layout, None);
                dev.destroy_descriptor_set_layout(b.set_layout, None);
            }
        }
    }

    /// Never free this device's shared objects (an overlay may still be using them).
    pub fn leak(&mut self) {
        self.leak = true;
    }
}

impl Glyphs {
    unsafe fn init(
        &mut self,
        dev: &ash::Device,
        base: Base,
        set_loader_data: crate::SetDeviceLoaderData,
        mem_props: &vk::PhysicalDeviceMemoryProperties,
        queue: vk::Queue,
        leak: &mut bool,
    ) -> Result<(), vk::Result> {
        unsafe {
            let (w, h) = (self.atlas.width, self.atlas.height);
            self.image = dev.create_image(
                &vk::ImageCreateInfo::default()
                    .image_type(vk::ImageType::TYPE_2D)
                    .format(vk::Format::R8_UNORM)
                    .extent(vk::Extent3D {
                        width: w,
                        height: h,
                        depth: 1,
                    })
                    .mip_levels(1)
                    .array_layers(1)
                    .samples(vk::SampleCountFlags::TYPE_1)
                    .tiling(vk::ImageTiling::OPTIMAL)
                    .usage(vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_DST)
                    .initial_layout(vk::ImageLayout::UNDEFINED),
                None,
            )?;
            self.mem = alloc(
                dev,
                mem_props,
                dev.get_image_memory_requirements(self.image),
                &[
                    vk::MemoryPropertyFlags::DEVICE_LOCAL,
                    vk::MemoryPropertyFlags::empty(),
                ],
            )?;
            dev.bind_image_memory(self.image, self.mem, 0)?;
            self.view = dev.create_image_view(
                &vk::ImageViewCreateInfo::default()
                    .image(self.image)
                    .view_type(vk::ImageViewType::TYPE_2D)
                    .format(vk::Format::R8_UNORM)
                    .subresource_range(color_range()),
                None,
            )?;

            let pool_size = [vk::DescriptorPoolSize {
                ty: vk::DescriptorType::COMBINED_IMAGE_SAMPLER,
                descriptor_count: 1,
            }];
            self.desc_pool = dev.create_descriptor_pool(
                &vk::DescriptorPoolCreateInfo::default()
                    .max_sets(1)
                    .pool_sizes(&pool_size),
                None,
            )?;
            self.desc_set = dev.allocate_descriptor_sets(
                &vk::DescriptorSetAllocateInfo::default()
                    .descriptor_pool(self.desc_pool)
                    .set_layouts(std::slice::from_ref(&base.set_layout)),
            )?[0];
            let image_info = [vk::DescriptorImageInfo {
                sampler: base.sampler,
                image_view: self.view,
                image_layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
            }];
            dev.update_descriptor_sets(
                &[vk::WriteDescriptorSet::default()
                    .dst_set(self.desc_set)
                    .dst_binding(0)
                    .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                    .image_info(&image_info)],
                &[],
            );

            let result = self.upload(dev, set_loader_data, mem_props, queue, leak);
            self.atlas.pixels = Vec::new();
            result
        }
    }

    /// One-time upload through a staging buffer, waited on here so every later frame
    /// on this family can sample it.
    unsafe fn upload(
        &mut self,
        dev: &ash::Device,
        set_loader_data: crate::SetDeviceLoaderData,
        mem_props: &vk::PhysicalDeviceMemoryProperties,
        queue: vk::Queue,
        leak: &mut bool,
    ) -> Result<(), vk::Result> {
        unsafe {
            let pool = dev.create_command_pool(
                &vk::CommandPoolCreateInfo::default().queue_family_index(self.family),
                None,
            )?;
            let size = self.atlas.pixels.len() as u64;
            let staging = match dev.create_buffer(
                &vk::BufferCreateInfo::default()
                    .size(size)
                    .usage(vk::BufferUsageFlags::TRANSFER_SRC),
                None,
            ) {
                Ok(b) => b,
                Err(e) => {
                    dev.destroy_command_pool(pool, None);
                    return Err(e);
                }
            };
            let host =
                vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
            let staging_mem = match alloc(
                dev,
                mem_props,
                dev.get_buffer_memory_requirements(staging),
                &[host],
            ) {
                Ok(m) => m,
                Err(e) => {
                    dev.destroy_buffer(staging, None);
                    dev.destroy_command_pool(pool, None);
                    return Err(e);
                }
            };
            let result = self.submit_upload(
                dev,
                set_loader_data,
                queue,
                pool,
                staging,
                staging_mem,
                size,
            );
            if result == Err(vk::Result::TIMEOUT) {
                // Still in flight: keep everything it touches alive.
                *leak = true;
            } else {
                dev.destroy_buffer(staging, None);
                dev.free_memory(staging_mem, None);
                dev.destroy_command_pool(pool, None);
            }
            result
        }
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn submit_upload(
        &self,
        dev: &ash::Device,
        set_loader_data: crate::SetDeviceLoaderData,
        queue: vk::Queue,
        pool: vk::CommandPool,
        staging: vk::Buffer,
        staging_mem: vk::DeviceMemory,
        size: u64,
    ) -> Result<(), vk::Result> {
        unsafe {
            dev.bind_buffer_memory(staging, staging_mem, 0)?;
            let ptr = dev.map_memory(staging_mem, 0, size, vk::MemoryMapFlags::empty())? as *mut u8;
            std::ptr::copy_nonoverlapping(self.atlas.pixels.as_ptr(), ptr, self.atlas.pixels.len());
            dev.unmap_memory(staging_mem);

            let cmd = dev.allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::default()
                    .command_pool(pool)
                    .level(vk::CommandBufferLevel::PRIMARY)
                    .command_buffer_count(1),
            )?[0];
            set_loader_data(dev.handle(), cmd.as_raw() as *mut std::ffi::c_void).result()?;
            dev.begin_command_buffer(
                cmd,
                &vk::CommandBufferBeginInfo::default()
                    .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
            )?;
            self.record_copy(dev, cmd, staging);
            dev.end_command_buffer(cmd)?;
            let fence = dev.create_fence(&vk::FenceCreateInfo::default(), None)?;
            let submit = vk::SubmitInfo::default().command_buffers(std::slice::from_ref(&cmd));
            if let Err(e) = dev.queue_submit(queue, &[submit], fence) {
                dev.destroy_fence(fence, None);
                return Err(e);
            }
            match dev.wait_for_fences(&[fence], true, DESTROY_TIMEOUT_NS) {
                Ok(()) => {
                    dev.destroy_fence(fence, None);
                    Ok(())
                }
                // Device lost or timeout: the copy may still be running.
                Err(_) => Err(vk::Result::TIMEOUT),
            }
        }
    }

    unsafe fn record_copy(&self, dev: &ash::Device, cmd: vk::CommandBuffer, staging: vk::Buffer) {
        let barrier = |old, new, src_access, dst_access| {
            vk::ImageMemoryBarrier::default()
                .old_layout(old)
                .new_layout(new)
                .src_access_mask(src_access)
                .dst_access_mask(dst_access)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .image(self.image)
                .subresource_range(color_range())
        };
        unsafe {
            dev.cmd_pipeline_barrier(
                cmd,
                vk::PipelineStageFlags::TOP_OF_PIPE,
                vk::PipelineStageFlags::TRANSFER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[barrier(
                    vk::ImageLayout::UNDEFINED,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    vk::AccessFlags::empty(),
                    vk::AccessFlags::TRANSFER_WRITE,
                )],
            );
            dev.cmd_copy_buffer_to_image(
                cmd,
                staging,
                self.image,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                &[vk::BufferImageCopy::default()
                    .image_subresource(vk::ImageSubresourceLayers {
                        aspect_mask: vk::ImageAspectFlags::COLOR,
                        mip_level: 0,
                        base_array_layer: 0,
                        layer_count: 1,
                    })
                    .image_extent(vk::Extent3D {
                        width: self.atlas.width,
                        height: self.atlas.height,
                        depth: 1,
                    })],
            );
            dev.cmd_pipeline_barrier(
                cmd,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::FRAGMENT_SHADER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[barrier(
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                    vk::AccessFlags::TRANSFER_WRITE,
                    vk::AccessFlags::SHADER_READ,
                )],
            );
        }
    }

    unsafe fn destroy(&mut self, dev: &ash::Device) {
        unsafe {
            dev.destroy_descriptor_pool(self.desc_pool, None);
            dev.destroy_image_view(self.view, None);
            dev.destroy_image(self.image, None);
            dev.free_memory(self.mem, None);
        }
    }
}

unsafe fn create_render_pass(
    dev: &ash::Device,
    format: vk::Format,
) -> Result<vk::RenderPass, vk::Result> {
    let attachment = [vk::AttachmentDescription::default()
        .format(format)
        .samples(vk::SampleCountFlags::TYPE_1)
        .load_op(vk::AttachmentLoadOp::LOAD)
        .store_op(vk::AttachmentStoreOp::STORE)
        .stencil_load_op(vk::AttachmentLoadOp::DONT_CARE)
        .stencil_store_op(vk::AttachmentStoreOp::DONT_CARE)
        .initial_layout(vk::ImageLayout::PRESENT_SRC_KHR)
        .final_layout(vk::ImageLayout::PRESENT_SRC_KHR)];
    let color_ref = [vk::AttachmentReference::default()
        .attachment(0)
        .layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)];
    let subpass = [vk::SubpassDescription::default()
        .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS)
        .color_attachments(&color_ref)];
    // Waits for all earlier work on the queue, not just color output: a present with no
    // wait semaphores relies on submission order, and the game's last write may be a
    // copy or a compute pass.
    let dependency = [vk::SubpassDependency::default()
        .src_subpass(vk::SUBPASS_EXTERNAL)
        .dst_subpass(0)
        .src_stage_mask(vk::PipelineStageFlags::ALL_COMMANDS)
        .src_access_mask(vk::AccessFlags::MEMORY_WRITE)
        .dst_stage_mask(vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT)
        .dst_access_mask(
            vk::AccessFlags::COLOR_ATTACHMENT_READ | vk::AccessFlags::COLOR_ATTACHMENT_WRITE,
        )];
    unsafe {
        dev.create_render_pass(
            &vk::RenderPassCreateInfo::default()
                .attachments(&attachment)
                .subpasses(&subpass)
                .dependencies(&dependency),
            None,
        )
    }
}

unsafe fn create_pipeline(
    dev: &ash::Device,
    layout: vk::PipelineLayout,
    render_pass: vk::RenderPass,
) -> Result<vk::Pipeline, vk::Result> {
    unsafe {
        let vert_code = ash::util::read_spv(&mut Cursor::new(VERT_SPV)).expect("vertex SPIR-V");
        let frag_code = ash::util::read_spv(&mut Cursor::new(FRAG_SPV)).expect("fragment SPIR-V");
        let vert = dev.create_shader_module(
            &vk::ShaderModuleCreateInfo::default().code(&vert_code),
            None,
        )?;
        let frag = match dev.create_shader_module(
            &vk::ShaderModuleCreateInfo::default().code(&frag_code),
            None,
        ) {
            Ok(m) => m,
            Err(e) => {
                dev.destroy_shader_module(vert, None);
                return Err(e);
            }
        };
        let stages = [
            vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::VERTEX)
                .module(vert)
                .name(c"main"),
            vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::FRAGMENT)
                .module(frag)
                .name(c"main"),
        ];
        let vb = [vk::VertexInputBindingDescription {
            binding: 0,
            stride: size_of::<Quad>() as u32,
            input_rate: vk::VertexInputRate::INSTANCE,
        }];
        let attrs: Vec<_> = (0..3)
            .map(|i| vk::VertexInputAttributeDescription {
                location: i,
                binding: 0,
                format: vk::Format::R32G32B32A32_SFLOAT,
                offset: i * 16,
            })
            .collect();
        let vertex_input = vk::PipelineVertexInputStateCreateInfo::default()
            .vertex_binding_descriptions(&vb)
            .vertex_attribute_descriptions(&attrs);
        let assembly = vk::PipelineInputAssemblyStateCreateInfo::default()
            .topology(vk::PrimitiveTopology::TRIANGLE_STRIP);
        let viewport = vk::PipelineViewportStateCreateInfo::default()
            .viewport_count(1)
            .scissor_count(1);
        let raster = vk::PipelineRasterizationStateCreateInfo::default()
            .polygon_mode(vk::PolygonMode::FILL)
            .cull_mode(vk::CullModeFlags::NONE)
            .line_width(1.0);
        let multisample = vk::PipelineMultisampleStateCreateInfo::default()
            .rasterization_samples(vk::SampleCountFlags::TYPE_1);
        let blend_attachment = [vk::PipelineColorBlendAttachmentState::default()
            .blend_enable(true)
            .src_color_blend_factor(vk::BlendFactor::SRC_ALPHA)
            .dst_color_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
            .color_blend_op(vk::BlendOp::ADD)
            .src_alpha_blend_factor(vk::BlendFactor::ZERO)
            .dst_alpha_blend_factor(vk::BlendFactor::ONE)
            .alpha_blend_op(vk::BlendOp::ADD)
            .color_write_mask(vk::ColorComponentFlags::RGBA)];
        let blend = vk::PipelineColorBlendStateCreateInfo::default().attachments(&blend_attachment);
        let dynamic_states = [vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR];
        let dynamic = vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&dynamic_states);
        let info = vk::GraphicsPipelineCreateInfo::default()
            .stages(&stages)
            .vertex_input_state(&vertex_input)
            .input_assembly_state(&assembly)
            .viewport_state(&viewport)
            .rasterization_state(&raster)
            .multisample_state(&multisample)
            .color_blend_state(&blend)
            .dynamic_state(&dynamic)
            .layout(layout)
            .render_pass(render_pass)
            .subpass(0);
        let result = dev.create_graphics_pipelines(vk::PipelineCache::null(), &[info], None);
        dev.destroy_shader_module(vert, None);
        dev.destroy_shader_module(frag, None);
        Ok(result.map_err(|(_, e)| e)?[0])
    }
}

impl Overlay {
    #[allow(clippy::too_many_arguments)]
    pub unsafe fn new(
        dev: &ash::Device,
        cache: &mut Cache,
        set_loader_data: crate::SetDeviceLoaderData,
        mem_props: &vk::PhysicalDeviceMemoryProperties,
        family: u32,
        queue: vk::Queue,
        format: vk::Format,
        color_space: vk::ColorSpaceKHR,
        extent: vk::Extent2D,
        images: &[vk::Image],
    ) -> Result<Self, vk::Result> {
        let mut o = Overlay {
            family,
            extent,
            brightness: brightness_for(color_space),
            scratch_generation: u64::MAX,
            wait_stages: vec![vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT; 8],
            ..Default::default()
        };
        let px = text_px(extent.height, crate::config::get().scale);
        let shared = unsafe {
            cache.base(dev).and_then(|base| {
                let pipe = cache.pipe(dev, base, format)?;
                let g = cache.glyphs(dev, base, set_loader_data, mem_props, family, queue, px)?;
                Ok((base, pipe, g.desc_set, g.atlas.clone()))
            })
        };
        let (base, pipe, desc_set, atlas) = shared?;
        o.render_pass = pipe.render_pass;
        o.pipeline = pipe.pipeline;
        o.pipeline_layout = base.pipeline_layout;
        o.desc_set = desc_set;
        o.atlas = atlas;
        match unsafe { o.init(dev, set_loader_data, mem_props, format, images) } {
            Ok(()) => Ok(o),
            Err(e) => {
                if !unsafe { o.destroy(dev) } {
                    cache.leak();
                }
                Err(e)
            }
        }
    }

    unsafe fn init(
        &mut self,
        dev: &ash::Device,
        set_loader_data: crate::SetDeviceLoaderData,
        mem_props: &vk::PhysicalDeviceMemoryProperties,
        format: vk::Format,
        images: &[vk::Image],
    ) -> Result<(), vk::Result> {
        unsafe {
            self.pool = dev.create_command_pool(
                &vk::CommandPoolCreateInfo::default().queue_family_index(self.family),
                None,
            )?;

            // All images' quads in one allocation (fewer BOs in every game submit on RADV).
            // Prefer VRAM the CPU can write (ReBAR), else system memory.
            let size = QUADS_STRIDE * images.len() as u64;
            self.quads = dev.create_buffer(
                &vk::BufferCreateInfo::default()
                    .size(size)
                    .usage(vk::BufferUsageFlags::VERTEX_BUFFER),
                None,
            )?;
            let host =
                vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
            self.quads_mem = alloc(
                dev,
                mem_props,
                dev.get_buffer_memory_requirements(self.quads),
                &[host | vk::MemoryPropertyFlags::DEVICE_LOCAL, host],
            )?;
            dev.bind_buffer_memory(self.quads, self.quads_mem, 0)?;
            self.quads_ptr = dev.map_memory(
                self.quads_mem,
                0,
                vk::WHOLE_SIZE,
                vk::MemoryMapFlags::empty(),
            )? as usize;

            let cmds = dev.allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::default()
                    .command_pool(self.pool)
                    .level(vk::CommandBufferLevel::PRIMARY)
                    .command_buffer_count(images.len() as u32),
            )?;
            for (i, (&image, cmd)) in images.iter().zip(cmds).enumerate() {
                // Command buffers are dispatchable: give them the loader's dispatch table.
                set_loader_data(dev.handle(), cmd.as_raw() as *mut std::ffi::c_void).result()?;
                self.frames.push(Frame {
                    cmd,
                    generation: u64::MAX,
                    ..Default::default()
                });
                let f = self.frames.last_mut().unwrap();
                // The swapchain may carry other usages (e.g. storage); our view only needs this one.
                let mut usage = vk::ImageViewUsageCreateInfo::default()
                    .usage(vk::ImageUsageFlags::COLOR_ATTACHMENT);
                f.view = dev.create_image_view(
                    &vk::ImageViewCreateInfo::default()
                        .image(image)
                        .view_type(vk::ImageViewType::TYPE_2D)
                        .format(format)
                        .subresource_range(color_range())
                        .push_next(&mut usage),
                    None,
                )?;
                f.framebuffer = dev.create_framebuffer(
                    &vk::FramebufferCreateInfo::default()
                        .render_pass(self.render_pass)
                        .attachments(std::slice::from_ref(&f.view))
                        .width(self.extent.width)
                        .height(self.extent.height)
                        .layers(1),
                    None,
                )?;
                f.done = dev.create_semaphore(&vk::SemaphoreCreateInfo::default(), None)?;
                f.fence = dev.create_fence(&vk::FenceCreateInfo::default(), None)?;
                let (framebuffer, cmd) = (f.framebuffer, f.cmd);
                self.record(dev, cmd, framebuffer, i as u64 * QUADS_STRIDE)?;
            }
            Ok(())
        }
    }

    pub fn text_area(&self) -> vk::Rect2D {
        self.atlas
            .text_band(self.extent, crate::config::get().corner)
    }

    /// Records the per-image command buffer once; it is reused for every frame.
    unsafe fn record(
        &self,
        dev: &ash::Device,
        cmd: vk::CommandBuffer,
        framebuffer: vk::Framebuffer,
        quads_offset: u64,
    ) -> Result<(), vk::Result> {
        unsafe {
            dev.begin_command_buffer(
                cmd,
                &vk::CommandBufferBeginInfo::default()
                    .flags(vk::CommandBufferUsageFlags::SIMULTANEOUS_USE),
            )?;
            let area = self.text_area();
            dev.cmd_begin_render_pass(
                cmd,
                &vk::RenderPassBeginInfo::default()
                    .render_pass(self.render_pass)
                    .framebuffer(framebuffer)
                    .render_area(area),
                vk::SubpassContents::INLINE,
            );
            dev.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::GRAPHICS, self.pipeline);
            dev.cmd_set_viewport(
                cmd,
                0,
                &[vk::Viewport {
                    x: 0.0,
                    y: 0.0,
                    width: self.extent.width as f32,
                    height: self.extent.height as f32,
                    min_depth: 0.0,
                    max_depth: 1.0,
                }],
            );
            dev.cmd_set_scissor(cmd, 0, &[area]);
            dev.cmd_bind_descriptor_sets(
                cmd,
                vk::PipelineBindPoint::GRAPHICS,
                self.pipeline_layout,
                0,
                &[self.desc_set],
                &[],
            );
            let screen = [self.extent.width as f32, self.extent.height as f32];
            let bytes: [u8; 8] = std::mem::transmute(screen);
            dev.cmd_push_constants(
                cmd,
                self.pipeline_layout,
                vk::ShaderStageFlags::VERTEX,
                0,
                &bytes,
            );
            dev.cmd_bind_vertex_buffers(cmd, 0, &[self.quads], &[quads_offset]);
            // Unused quads have zero size and are culled by the rasterizer.
            dev.cmd_draw(cmd, 4, MAX_QUADS as u32, 0, 0);
            dev.cmd_end_render_pass(cmd);
            dev.end_command_buffer(cmd)
        }
    }

    /// Submits the pre-recorded HUD for `image_index`, waiting on the game's present
    /// semaphores. Returns the semaphore the real present must wait on instead.
    ///
    /// The image's previous HUD submit is waited on first (its fence is normally long
    /// signalled: the image was presented and re-acquired since), so its quads can be
    /// rewritten and `destroy` always knows when the GPU is done.
    pub unsafe fn draw(
        &mut self,
        dev: &ash::Device,
        queue: vk::Queue,
        image_index: u32,
        wait: &[vk::Semaphore],
        text: &str,
        generation: u64,
    ) -> Result<vk::Semaphore, vk::Result> {
        let i = image_index as usize;
        let Some(&f) = self.frames.get(i) else {
            return Err(vk::Result::ERROR_UNKNOWN);
        };
        if f.in_flight {
            unsafe {
                dev.wait_for_fences(&[f.fence], true, DRAW_TIMEOUT_NS)?;
                dev.reset_fences(&[f.fence])?;
            }
            self.frames[i].in_flight = false;
        }
        if f.generation != generation {
            if self.scratch_generation != generation {
                let cfg = crate::config::get();
                self.atlas
                    .layout(text, self.extent, cfg, self.brightness, &mut self.scratch.0);
                self.scratch_generation = generation;
            }
            unsafe { write_quads(self.quads_ptr as *mut u8, i, &self.scratch) };
            self.frames[i].generation = generation;
        }

        let submit = vk::SubmitInfo::default()
            .wait_semaphores(wait)
            .wait_dst_stage_mask(wait_stages(&mut self.wait_stages, wait.len()))
            .command_buffers(std::slice::from_ref(&f.cmd))
            .signal_semaphores(std::slice::from_ref(&f.done));
        unsafe { dev.queue_submit(queue, &[submit], f.fence)? };
        self.frames[i].in_flight = true;
        Ok(f.done)
    }

    /// Waits for this overlay's last submits, then frees its own objects (null handles
    /// are skipped by Vulkan; the shared ones belong to the device's `Cache`).
    /// Returns false, freeing nothing, if the GPU didn't finish in time.
    pub unsafe fn destroy(&mut self, dev: &ash::Device) -> bool {
        let o = std::mem::take(self);
        let pending: Vec<vk::Fence> = o
            .frames
            .iter()
            .filter(|f| f.in_flight)
            .map(|f| f.fence)
            .collect();
        unsafe {
            if !pending.is_empty()
                && dev
                    .wait_for_fences(&pending, true, DESTROY_TIMEOUT_NS)
                    .is_err()
            {
                return false;
            }
            for f in &o.frames {
                dev.destroy_framebuffer(f.framebuffer, None);
                dev.destroy_image_view(f.view, None);
                dev.destroy_semaphore(f.done, None);
                dev.destroy_fence(f.fence, None);
            }
            dev.destroy_buffer(o.quads, None);
            dev.free_memory(o.quads_mem, None);
            dev.destroy_command_pool(o.pool, None);
        }
        true
    }
}

/// Safety: `base` must point to a mapping of at least `(index + 1) * QUADS_STRIDE` bytes,
/// aligned for `Quad` (Vulkan mappings are at least 64-byte aligned).
unsafe fn write_quads(base: *mut u8, index: usize, block: &QuadBlock) {
    unsafe {
        let dst = base.add(index * QUADS_STRIDE as usize) as *mut [Quad; MAX_QUADS];
        std::ptr::copy_nonoverlapping(&block.0, dst, 1);
    }
}

/// `n` COLOR_ATTACHMENT_OUTPUT masks, growing `buf` only past its largest size so far.
fn wait_stages(buf: &mut Vec<vk::PipelineStageFlags>, n: usize) -> &[vk::PipelineStageFlags] {
    let len = buf.len().max(n);
    buf.resize(len, vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT);
    &buf[..n]
}

fn color_range() -> vk::ImageSubresourceRange {
    vk::ImageSubresourceRange {
        aspect_mask: vk::ImageAspectFlags::COLOR,
        base_mip_level: 0,
        level_count: 1,
        base_array_layer: 0,
        layer_count: 1,
    }
}

#[cfg(any(test, kani))]
impl Atlas {
    fn synthetic(px: f32) -> Self {
        let g = Glyph {
            uv: [0.0, 0.0, 0.1, 0.1],
            xmin: 0.0,
            ymin: 0.0,
            w: 6.0,
            h: 10.0,
            advance: 8.0,
        };
        let mut glyphs = vec![Some(g); 95 + EXTRA_CHARS.len()];
        glyphs[0] = Some(Glyph {
            w: 0.0,
            h: 0.0,
            ..g
        }); // space: advance only
        Atlas {
            glyphs,
            px,
            ascent: 12.0,
            descent: -3.0,
            width: 1,
            height: 1,
            pixels: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wait_stages_grow_once_then_reuse() {
        let mut buf = vec![vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT; 8];
        assert_eq!(wait_stages(&mut buf, 0).len(), 0);
        assert_eq!(wait_stages(&mut buf, 3).len(), 3);
        let s = wait_stages(&mut buf, 12);
        assert_eq!(s.len(), 12);
        assert!(
            s.iter()
                .all(|&f| f == vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT)
        );
        let ptr = buf.as_ptr();
        assert_eq!(wait_stages(&mut buf, 10).len(), 10);
        assert_eq!(buf.as_ptr(), ptr, "no reallocation for smaller counts");
        assert_eq!(buf.len(), 12);
    }

    const CORNERS: [Corner; 4] = [
        Corner::TopLeft,
        Corner::TopRight,
        Corner::BottomLeft,
        Corner::BottomRight,
    ];

    fn cfg(corner: Corner) -> Config {
        Config {
            corner,
            ..Config::default()
        }
    }

    #[test]
    fn metrics() {
        let a = Atlas::synthetic(15.0);
        assert_eq!((a.margin(), a.shadow(), a.line_height()), (14.0, 1.0, 15.0));
        let a = Atlas::synthetic(28.0);
        assert_eq!((a.margin(), a.shadow()), (25.0, 2.0));
        let space = a.glyphs[glyph_slot(' ').unwrap()].unwrap();
        assert_eq!((space.w, space.h, space.advance), (0.0, 0.0, 8.0));
        let a = Atlas::synthetic(9.0);
        assert_eq!(a.shadow(), 1.0, "never thinner than a pixel");
        assert_eq!(a.line_top(EXTENT, Corner::TopRight), 8.0);
        assert_eq!(a.line_top(EXTENT, Corner::BottomLeft), 1080.0 - 8.0 - 15.0);
    }

    #[test]
    fn layout_exact_positions() {
        let a = Atlas::synthetic(15.0);
        let mut out = QuadBlock::default();
        a.layout("1 1", EXTENT, &cfg(Corner::TopLeft), 1.0, &mut out.0);
        let rects: Vec<[f32; 4]> = out.0[..4].iter().map(|q| q.rect).collect();
        assert_eq!(
            rects,
            [
                [15.0, 17.0, 6.0, 10.0],
                [31.0, 17.0, 6.0, 10.0],
                [14.0, 16.0, 6.0, 10.0],
                [30.0, 16.0, 6.0, 10.0]
            ]
        );
        assert_eq!(out.0[0].color, [0.0, 0.0, 0.0, 0.88 * SHADOW_RATIO]);
        assert_eq!(out.0[2].color, [1.0, 1.0, 1.0, 0.88]);
        assert_eq!(out.0[2].uv, [0.0, 0.0, 0.1, 0.1]);

        a.layout("1 1", EXTENT, &cfg(Corner::TopRight), 1.0, &mut out.0);
        assert_eq!(out.0[2].rect[0], 1920.0 - 14.0 - 24.0);
        a.layout("1 1", EXTENT, &cfg(Corner::BottomLeft), 1.0, &mut out.0);
        assert_eq!(out.0[2].rect[1], 1080.0 - 14.0 - 15.0 + 12.0 - 10.0);
    }

    #[test]
    fn layout_bearings_and_empty_glyphs() {
        let mut a = Atlas::synthetic(15.0);
        let base = a.glyphs[glyph_slot('1').unwrap()].unwrap();
        a.glyphs[glyph_slot('2').unwrap()] = Some(Glyph {
            xmin: 1.0,
            ymin: -2.0,
            ..base
        });
        a.glyphs[glyph_slot('a').unwrap()] = Some(Glyph { w: 0.0, ..base });
        a.glyphs[glyph_slot('b').unwrap()] = Some(Glyph { h: 0.0, ..base });
        let mut out = QuadBlock::default();
        a.layout("12", EXTENT, &cfg(Corner::TopLeft), 1.0, &mut out.0);
        assert_eq!(out.0[3].rect, [14.0 + 8.0 + 1.0, 16.0 + 2.0, 6.0, 10.0]);
        a.layout("ab1", EXTENT, &cfg(Corner::TopLeft), 1.0, &mut out.0);
        assert_eq!(
            out.0[1].rect,
            [30.0, 16.0, 6.0, 10.0],
            "only '1' is drawn, after two advances"
        );
        assert_eq!(out.0[2].rect, [0.0; 4]);
    }

    #[test]
    fn text_band_contains_all_quads() {
        let a = Atlas::synthetic(15.0);
        let b = a.text_band(EXTENT, Corner::TopLeft);
        assert_eq!(
            (b.offset.x, b.offset.y, b.extent.width, b.extent.height),
            (0, 13, 1920, 19)
        );
        let mut out = QuadBlock::default();
        for corner in CORNERS {
            let band = a.text_band(EXTENT, corner);
            a.layout("8g8", EXTENT, &cfg(corner), 1.0, &mut out.0);
            for q in out.0.iter().filter(|q| q.rect[2] > 0.0) {
                assert!(q.rect[1] >= band.offset.y as f32, "{corner:?}");
                assert!(
                    q.rect[1] + q.rect[3] <= (band.offset.y + band.extent.height as i32) as f32,
                    "{corner:?}"
                );
            }
        }
        let tiny = vk::Extent2D {
            width: 64,
            height: 8,
        };
        let band = a.text_band(tiny, Corner::BottomLeft);
        assert_eq!(
            (band.offset.y, band.extent.height),
            (0, 8),
            "clamped to the image"
        );
    }

    #[test]
    fn text_px_follows_height_and_scale() {
        assert_eq!(text_px(1080, 1.0), 15);
        assert_eq!(text_px(2160, 1.0), 30);
        assert_eq!(text_px(1440, 1.5), 30);
        assert_eq!(text_px(100, 1.0), 9, "clamped low");
        assert_eq!(text_px(8000, 4.0), 96, "clamped high");
    }

    #[test]
    fn brightness_per_color_space() {
        assert_eq!(brightness_for(vk::ColorSpaceKHR::HDR10_ST2084_EXT), 0.58);
        assert_eq!(
            brightness_for(vk::ColorSpaceKHR::EXTENDED_SRGB_LINEAR_EXT),
            2.5
        );
        assert_eq!(brightness_for(vk::ColorSpaceKHR::SRGB_NONLINEAR), 1.0);
    }

    #[test]
    fn picks_first_allowed_memory_type_with_flags() {
        let mut props = vk::PhysicalDeviceMemoryProperties {
            memory_type_count: 3,
            ..Default::default()
        };
        let (dl, hv) = (
            vk::MemoryPropertyFlags::DEVICE_LOCAL,
            vk::MemoryPropertyFlags::HOST_VISIBLE,
        );
        props.memory_types[0].property_flags = dl;
        props.memory_types[1].property_flags = hv;
        props.memory_types[2].property_flags = dl | hv;
        props.memory_types[3].property_flags = dl | hv; // beyond memory_type_count
        assert_eq!(find_memory(&props, 0b111, dl), Some(0));
        assert_eq!(find_memory(&props, 0b110, dl), Some(2));
        assert_eq!(find_memory(&props, 0b111, dl | hv), Some(2));
        assert_eq!(find_memory(&props, 0b011, dl | hv), None);
        assert_eq!(find_memory(&props, 0b1000, dl), None);
        assert_eq!(
            find_memory(&props, 0b111, vk::MemoryPropertyFlags::HOST_CACHED),
            None
        );
    }

    #[test]
    fn color_range_is_one_color_layer() {
        let r = color_range();
        assert!(r.aspect_mask == vk::ImageAspectFlags::COLOR);
        assert_eq!(
            (
                r.base_mip_level,
                r.level_count,
                r.base_array_layer,
                r.layer_count
            ),
            (0, 1, 0, 1)
        );
    }

    const EXTENT: vk::Extent2D = vk::Extent2D {
        width: 1920,
        height: 1080,
    };

    fn drawn(q: &[Quad]) -> usize {
        q.iter()
            .filter(|q| q.rect[2] > 0.0 && q.rect[3] > 0.0)
            .count()
    }

    #[test]
    fn glyph_slots_are_unique_and_in_range() {
        let mut seen = std::collections::HashSet::new();
        for c in (32u8..127).map(char::from).chain(EXTRA_CHARS) {
            let s = glyph_slot(c).unwrap();
            assert!(s < 95 + EXTRA_CHARS.len());
            assert!(seen.insert(s));
        }
        assert_eq!(glyph_slot('\n'), None);
        assert_eq!(glyph_slot('€'), None);
    }

    #[test]
    fn layout_shadow_then_text_and_padding() {
        let atlas = Atlas::synthetic(15.0);
        let mut out = QuadBlock::default();
        atlas.layout("60 fps", EXTENT, &Config::default(), 1.0, &mut out.0);
        assert_eq!(drawn(&out.0), 10);
        assert_eq!(out.0[0].color[..3], [0.0, 0.0, 0.0]);
        assert_eq!(out.0[5].color[..3], [1.0, 1.0, 1.0]);
        assert_eq!(out.0[0].rect[0], out.0[5].rect[0] + atlas.shadow());
        assert!(out.0[10..].iter().all(|q| q.rect == [0.0; 4]));
    }

    #[test]
    fn layout_truncates_long_text_and_ignores_unknown_chars() {
        let atlas = Atlas::synthetic(15.0);
        let mut out = QuadBlock::default();
        let long: String = std::iter::repeat_n('8', 500)
            .chain(['€', '\u{0}'])
            .collect();
        atlas.layout(&long, EXTENT, &Config::default(), 1.0, &mut out.0);
        assert_eq!(drawn(&out.0), MAX_QUADS);
    }

    #[test]
    fn layout_right_corner_stays_on_screen() {
        let atlas = Atlas::synthetic(15.0);
        let cfg = Config {
            corner: Corner::BottomRight,
            ..Config::default()
        };
        let mut out = QuadBlock::default();
        atlas.layout("240 fps · 4.2 ms", EXTENT, &cfg, 1.0, &mut out.0);
        for q in out.0.iter().filter(|q| q.rect[2] > 0.0) {
            assert!(
                q.rect[0] >= 0.0 && q.rect[0] + q.rect[2] <= EXTENT.width as f32 + atlas.shadow()
            );
            assert!(
                q.rect[1] >= 0.0 && q.rect[1] + q.rect[3] <= EXTENT.height as f32 + atlas.shadow()
            );
        }
    }

    #[test]
    fn hdr_brightness() {
        let atlas = Atlas::synthetic(15.0);
        let mut out = QuadBlock::default();
        atlas.layout(
            "1",
            EXTENT,
            &Config::default(),
            brightness_for(vk::ColorSpaceKHR::HDR10_ST2084_EXT),
            &mut out.0,
        );
        assert_eq!(out.0[1].color[0], 0.58);
    }

    #[test]
    fn write_quads_targets_its_slot() {
        let images = 3;
        let mut mapping = vec![Quad::default(); MAX_QUADS * images];
        let mut block = QuadBlock::default();
        block.0[0].rect = [1.0, 2.0, 3.0, 4.0];
        block.0[MAX_QUADS - 1].uv = [9.0; 4];
        unsafe { write_quads(mapping.as_mut_ptr() as *mut u8, 1, &block) };
        assert!(mapping[..MAX_QUADS].iter().all(|q| q.rect == [0.0; 4]));
        assert_eq!(mapping[MAX_QUADS].rect, [1.0, 2.0, 3.0, 4.0]);
        assert_eq!(mapping[2 * MAX_QUADS - 1].uv, [9.0; 4]);
        assert!(mapping[2 * MAX_QUADS..].iter().all(|q| q.rect == [0.0; 4]));
    }

    #[test]
    #[cfg_attr(miri, ignore = "font rasterization is too slow under Miri")]
    fn real_atlas_has_all_glyphs() {
        let atlas = Atlas::new(15.0);
        assert!(atlas.glyphs.iter().all(Option::is_some));
        assert_eq!(atlas.pixels.len(), (atlas.width * atlas.height) as usize);
    }
}

#[cfg(kani)]
mod proofs {
    use super::*;

    #[kani::proof]
    fn glyph_slot_in_range() {
        let c: char = kani::any();
        if let Some(s) = glyph_slot(c) {
            assert!(s < 95 + EXTRA_CHARS.len());
        }
    }

    #[kani::proof]
    #[kani::unwind(130)]
    fn layout_any_char_in_bounds() {
        let atlas = Atlas::synthetic(15.0);
        let c: char = kani::any();
        let mut buf = [0u8; 4];
        let text: &str = c.encode_utf8(&mut buf);
        let mut out = QuadBlock::default();
        atlas.layout(
            text,
            vk::Extent2D {
                width: 1920,
                height: 1080,
            },
            &Config::default(),
            1.0,
            &mut out.0,
        );
    }
}
