//! Draws the one-line HUD into a swapchain image right before it is presented.
//!
//! Per swapchain: a render pass that loads the game's image, a tiny glyph atlas
//! (R8) and, per swapchain image, a command buffer + instance buffer + sync objects.

use ash::vk;
use std::collections::HashMap;
use std::io::Cursor;

const FONT: &[u8] = include_bytes!("../assets/NotoSansMono-Medium-glimmer.ttf");
const VERT_SPV: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/overlay.vert.spv"));
const FRAG_SPV: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/overlay.frag.spv"));

/// Glyph quads per frame (shadow + text, so half of this in characters).
const MAX_QUADS: usize = 128;

const TEXT_COLOR: [f32; 4] = [1.0, 1.0, 1.0, 0.88];
const SHADOW_COLOR: [f32; 4] = [0.0, 0.0, 0.0, 0.55];

#[repr(C)]
#[derive(Clone, Copy)]
struct Quad {
    rect: [f32; 4],
    uv: [f32; 4],
    color: [f32; 4],
}

struct Glyph {
    uv: [f32; 4],
    xmin: f32,
    ymin: f32,
    w: f32,
    h: f32,
    advance: f32,
}

#[derive(Default)]
struct Atlas {
    glyphs: HashMap<char, Glyph>,
    px: f32,
    ascent: f32,
    width: u32,
    height: u32,
    pixels: Vec<u8>,
}

impl Atlas {
    /// Rasterizes the font at the size used on screen, so glyphs are pixel-exact.
    fn new(px: f32) -> Self {
        let font = fontdue::Font::from_bytes(FONT, fontdue::FontSettings { scale: px, ..Default::default() })
            .expect("embedded font");
        let chars = (32u8..127).map(char::from).chain(['·', '°', '•']);
        let rasters: Vec<_> = chars.map(|c| (c, font.rasterize(c, px))).collect();

        const PAD: u32 = 1;
        let width = rasters.iter().map(|(_, (m, _))| m.width as u32 + 2 * PAD).sum::<u32>();
        let height = rasters.iter().map(|(_, (m, _))| m.height as u32).max().unwrap_or(1) + 2 * PAD;
        let mut pixels = vec![0u8; (width * height) as usize];
        let mut glyphs = HashMap::new();
        let mut x = 0;
        for (c, (m, bitmap)) in rasters {
            let (gx, gy) = (x + PAD, PAD);
            for row in 0..m.height {
                let dst = (gy as usize + row) * width as usize + gx as usize;
                pixels[dst..dst + m.width].copy_from_slice(&bitmap[row * m.width..(row + 1) * m.width]);
            }
            let (w, h) = (width as f32, height as f32);
            glyphs.insert(
                c,
                Glyph {
                    uv: [gx as f32 / w, gy as f32 / h, (gx as f32 + m.width as f32) / w, (gy as f32 + m.height as f32) / h],
                    xmin: m.xmin as f32,
                    ymin: m.ymin as f32,
                    w: m.width as f32,
                    h: m.height as f32,
                    advance: m.advance_width,
                },
            );
            x += m.width as u32 + 2 * PAD;
        }
        let ascent = font.horizontal_line_metrics(px).map_or(px, |l| l.ascent);
        Self { glyphs, px, ascent, width, height, pixels }
    }

    /// Lays `text` out in the top-left corner: a soft shadow pass, then the text.
    fn layout(&self, text: &str, out: &mut Vec<Quad>) {
        out.clear();
        let margin = (self.px * 0.9).round();
        let baseline = margin + self.ascent.round();
        let shadow = (self.px / 14.0).round().max(1.0);
        let mut pen = margin;
        let mut glyph_rects = Vec::with_capacity(text.len());
        for c in text.chars() {
            let Some(g) = self.glyphs.get(&c) else { continue };
            if g.w > 0.0 && g.h > 0.0 {
                let x = (pen + g.xmin).round();
                let y = (baseline - g.ymin - g.h).round();
                glyph_rects.push(([x, y, g.w, g.h], g.uv));
            }
            pen += g.advance;
        }
        let max = MAX_QUADS / 2;
        for &([x, y, w, h], uv) in glyph_rects.iter().take(max) {
            out.push(Quad { rect: [x + shadow, y + shadow, w, h], uv, color: SHADOW_COLOR });
        }
        for &(rect, uv) in glyph_rects.iter().take(max) {
            out.push(Quad { rect, uv, color: TEXT_COLOR });
        }
    }
}

#[derive(Default, Clone, Copy)]
struct Frame {
    view: vk::ImageView,
    framebuffer: vk::Framebuffer,
    cmd: vk::CommandBuffer,
    done: vk::Semaphore,
    fence: vk::Fence,
    quads: vk::Buffer,
    quads_mem: vk::DeviceMemory,
    /// Persistently mapped `[Quad; MAX_QUADS]` (stored as an address to stay `Send`).
    quads_ptr: usize,
}

#[derive(Default)]
pub struct Overlay {
    pub family: u32,
    extent: vk::Extent2D,
    pool: vk::CommandPool,
    render_pass: vk::RenderPass,
    set_layout: vk::DescriptorSetLayout,
    pipeline_layout: vk::PipelineLayout,
    pipeline: vk::Pipeline,
    desc_pool: vk::DescriptorPool,
    desc_set: vk::DescriptorSet,
    sampler: vk::Sampler,
    atlas_image: vk::Image,
    atlas_mem: vk::DeviceMemory,
    atlas_view: vk::ImageView,
    staging: vk::Buffer,
    staging_mem: vk::DeviceMemory,
    atlas_pending: bool,
    atlas: Atlas,
    frames: Vec<Frame>,
    scratch: Vec<Quad>,
}

fn find_memory(props: &vk::PhysicalDeviceMemoryProperties, bits: u32, flags: vk::MemoryPropertyFlags) -> Option<u32> {
    (0..props.memory_type_count)
        .find(|&i| bits & (1 << i) != 0 && props.memory_types[i as usize].property_flags.contains(flags))
}

unsafe fn alloc(
    dev: &ash::Device,
    props: &vk::PhysicalDeviceMemoryProperties,
    req: vk::MemoryRequirements,
    flags: vk::MemoryPropertyFlags,
) -> Result<vk::DeviceMemory, vk::Result> {
    let index = find_memory(props, req.memory_type_bits, flags).ok_or(vk::Result::ERROR_OUT_OF_DEVICE_MEMORY)?;
    unsafe { dev.allocate_memory(&vk::MemoryAllocateInfo::default().allocation_size(req.size).memory_type_index(index), None) }
}

impl Overlay {
    pub unsafe fn new(
        dev: &ash::Device,
        mem_props: &vk::PhysicalDeviceMemoryProperties,
        family: u32,
        format: vk::Format,
        extent: vk::Extent2D,
        images: &[vk::Image],
    ) -> Result<Self, vk::Result> {
        let mut o = Overlay { family, extent, ..Default::default() };
        match unsafe { o.init(dev, mem_props, format, images) } {
            Ok(()) => Ok(o),
            Err(e) => {
                unsafe { o.destroy(dev) };
                Err(e)
            }
        }
    }

    unsafe fn init(
        &mut self,
        dev: &ash::Device,
        mem_props: &vk::PhysicalDeviceMemoryProperties,
        format: vk::Format,
        images: &[vk::Image],
    ) -> Result<(), vk::Result> {
        unsafe {
            // Text size follows the output height: ~15 px at 1080p.
            let px = (self.extent.height as f32 / 1080.0 * 15.0).clamp(11.0, 48.0).round();
            self.atlas = Atlas::new(px);

            self.pool = dev.create_command_pool(
                &vk::CommandPoolCreateInfo::default()
                    .queue_family_index(self.family)
                    .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER),
                None,
            )?;

            // Render pass that keeps the game's image and leaves it ready to present.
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
            let dependency = [vk::SubpassDependency::default()
                .src_subpass(vk::SUBPASS_EXTERNAL)
                .dst_subpass(0)
                .src_stage_mask(vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT)
                .dst_stage_mask(vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT)
                .dst_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_READ | vk::AccessFlags::COLOR_ATTACHMENT_WRITE)];
            self.render_pass = dev.create_render_pass(
                &vk::RenderPassCreateInfo::default()
                    .attachments(&attachment)
                    .subpasses(&subpass)
                    .dependencies(&dependency),
                None,
            )?;

            self.create_atlas(dev, mem_props)?;
            self.create_pipeline(dev)?;

            let cmds = dev.allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::default()
                    .command_pool(self.pool)
                    .level(vk::CommandBufferLevel::PRIMARY)
                    .command_buffer_count(images.len() as u32),
            )?;
            for (&image, cmd) in images.iter().zip(cmds) {
                let mut f = Frame { cmd, ..Default::default() };
                f.view = dev.create_image_view(
                    &vk::ImageViewCreateInfo::default()
                        .image(image)
                        .view_type(vk::ImageViewType::TYPE_2D)
                        .format(format)
                        .subresource_range(color_range()),
                    None,
                )?;
                self.frames.push(f);
                let f = self.frames.last_mut().unwrap();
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
                f.fence = dev.create_fence(&vk::FenceCreateInfo::default().flags(vk::FenceCreateFlags::SIGNALED), None)?;

                let size = (MAX_QUADS * size_of::<Quad>()) as u64;
                f.quads = dev.create_buffer(
                    &vk::BufferCreateInfo::default().size(size).usage(vk::BufferUsageFlags::VERTEX_BUFFER),
                    None,
                )?;
                f.quads_mem = alloc(
                    dev,
                    mem_props,
                    dev.get_buffer_memory_requirements(f.quads),
                    vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
                )?;
                dev.bind_buffer_memory(f.quads, f.quads_mem, 0)?;
                f.quads_ptr = dev.map_memory(f.quads_mem, 0, size, vk::MemoryMapFlags::empty())? as usize;
            }
            Ok(())
        }
    }

    unsafe fn create_atlas(&mut self, dev: &ash::Device, mem_props: &vk::PhysicalDeviceMemoryProperties) -> Result<(), vk::Result> {
        unsafe {
            let (w, h) = (self.atlas.width, self.atlas.height);
            self.atlas_image = dev.create_image(
                &vk::ImageCreateInfo::default()
                    .image_type(vk::ImageType::TYPE_2D)
                    .format(vk::Format::R8_UNORM)
                    .extent(vk::Extent3D { width: w, height: h, depth: 1 })
                    .mip_levels(1)
                    .array_layers(1)
                    .samples(vk::SampleCountFlags::TYPE_1)
                    .tiling(vk::ImageTiling::OPTIMAL)
                    .usage(vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_DST)
                    .initial_layout(vk::ImageLayout::UNDEFINED),
                None,
            )?;
            self.atlas_mem = alloc(
                dev,
                mem_props,
                dev.get_image_memory_requirements(self.atlas_image),
                vk::MemoryPropertyFlags::DEVICE_LOCAL,
            )?;
            dev.bind_image_memory(self.atlas_image, self.atlas_mem, 0)?;
            self.atlas_view = dev.create_image_view(
                &vk::ImageViewCreateInfo::default()
                    .image(self.atlas_image)
                    .view_type(vk::ImageViewType::TYPE_2D)
                    .format(vk::Format::R8_UNORM)
                    .subresource_range(color_range()),
                None,
            )?;

            // Staging copy; uploaded inside the first overlay command buffer.
            let size = self.atlas.pixels.len() as u64;
            self.staging = dev.create_buffer(
                &vk::BufferCreateInfo::default().size(size).usage(vk::BufferUsageFlags::TRANSFER_SRC),
                None,
            )?;
            self.staging_mem = alloc(
                dev,
                mem_props,
                dev.get_buffer_memory_requirements(self.staging),
                vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
            )?;
            dev.bind_buffer_memory(self.staging, self.staging_mem, 0)?;
            let ptr = dev.map_memory(self.staging_mem, 0, size, vk::MemoryMapFlags::empty())? as *mut u8;
            std::ptr::copy_nonoverlapping(self.atlas.pixels.as_ptr(), ptr, self.atlas.pixels.len());
            dev.unmap_memory(self.staging_mem);
            self.atlas.pixels = Vec::new();
            self.atlas_pending = true;

            self.sampler = dev.create_sampler(
                &vk::SamplerCreateInfo::default()
                    .mag_filter(vk::Filter::LINEAR)
                    .min_filter(vk::Filter::LINEAR)
                    .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                    .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                    .address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE),
                None,
            )?;
            Ok(())
        }
    }

    unsafe fn create_pipeline(&mut self, dev: &ash::Device) -> Result<(), vk::Result> {
        unsafe {
            let binding = [vk::DescriptorSetLayoutBinding::default()
                .binding(0)
                .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::FRAGMENT)];
            self.set_layout =
                dev.create_descriptor_set_layout(&vk::DescriptorSetLayoutCreateInfo::default().bindings(&binding), None)?;
            let push = [vk::PushConstantRange::default()
                .stage_flags(vk::ShaderStageFlags::VERTEX)
                .offset(0)
                .size(8)];
            self.pipeline_layout = dev.create_pipeline_layout(
                &vk::PipelineLayoutCreateInfo::default()
                    .set_layouts(std::slice::from_ref(&self.set_layout))
                    .push_constant_ranges(&push),
                None,
            )?;

            let pool_size = [vk::DescriptorPoolSize { ty: vk::DescriptorType::COMBINED_IMAGE_SAMPLER, descriptor_count: 1 }];
            self.desc_pool =
                dev.create_descriptor_pool(&vk::DescriptorPoolCreateInfo::default().max_sets(1).pool_sizes(&pool_size), None)?;
            self.desc_set = dev.allocate_descriptor_sets(
                &vk::DescriptorSetAllocateInfo::default()
                    .descriptor_pool(self.desc_pool)
                    .set_layouts(std::slice::from_ref(&self.set_layout)),
            )?[0];
            let image_info = [vk::DescriptorImageInfo {
                sampler: self.sampler,
                image_view: self.atlas_view,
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

            let vert_code = ash::util::read_spv(&mut Cursor::new(VERT_SPV)).expect("vertex SPIR-V");
            let frag_code = ash::util::read_spv(&mut Cursor::new(FRAG_SPV)).expect("fragment SPIR-V");
            let vert = dev.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&vert_code), None)?;
            let frag = match dev.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&frag_code), None) {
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
            let assembly =
                vk::PipelineInputAssemblyStateCreateInfo::default().topology(vk::PrimitiveTopology::TRIANGLE_STRIP);
            let viewport = vk::PipelineViewportStateCreateInfo::default().viewport_count(1).scissor_count(1);
            let raster = vk::PipelineRasterizationStateCreateInfo::default()
                .polygon_mode(vk::PolygonMode::FILL)
                .cull_mode(vk::CullModeFlags::NONE)
                .line_width(1.0);
            let multisample =
                vk::PipelineMultisampleStateCreateInfo::default().rasterization_samples(vk::SampleCountFlags::TYPE_1);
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
                .layout(self.pipeline_layout)
                .render_pass(self.render_pass)
                .subpass(0);
            let result = dev.create_graphics_pipelines(vk::PipelineCache::null(), &[info], None);
            dev.destroy_shader_module(vert, None);
            dev.destroy_shader_module(frag, None);
            self.pipeline = result.map_err(|(_, e)| e)?[0];
            Ok(())
        }
    }

    /// Records and submits the HUD for `image_index`, waiting on the game's present
    /// semaphores. Returns the semaphore the real present must wait on instead.
    pub unsafe fn draw(
        &mut self,
        dev: &ash::Device,
        queue: vk::Queue,
        image_index: u32,
        wait: &[vk::Semaphore],
        text: &str,
    ) -> Result<vk::Semaphore, vk::Result> {
        let Some(&f) = self.frames.get(image_index as usize) else {
            return Err(vk::Result::ERROR_UNKNOWN);
        };
        unsafe {
            dev.wait_for_fences(&[f.fence], true, u64::MAX)?;

            self.atlas.layout(text, &mut self.scratch);
            std::ptr::copy_nonoverlapping(self.scratch.as_ptr(), f.quads_ptr as *mut Quad, self.scratch.len());

            let cmd = f.cmd;
            dev.reset_command_buffer(cmd, vk::CommandBufferResetFlags::empty())?;
            dev.begin_command_buffer(
                cmd,
                &vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
            )?;

            if self.atlas_pending {
                self.record_atlas_upload(dev, cmd);
            }

            let area = vk::Rect2D { offset: vk::Offset2D::default(), extent: self.extent };
            dev.cmd_begin_render_pass(
                cmd,
                &vk::RenderPassBeginInfo::default()
                    .render_pass(self.render_pass)
                    .framebuffer(f.framebuffer)
                    .render_area(area),
                vk::SubpassContents::INLINE,
            );
            if !self.scratch.is_empty() {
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
                dev.cmd_push_constants(cmd, self.pipeline_layout, vk::ShaderStageFlags::VERTEX, 0, &bytes);
                dev.cmd_bind_vertex_buffers(cmd, 0, &[f.quads], &[0]);
                dev.cmd_draw(cmd, 4, self.scratch.len() as u32, 0, 0);
            }
            dev.cmd_end_render_pass(cmd);
            dev.end_command_buffer(cmd)?;

            let stages = vec![vk::PipelineStageFlags::ALL_COMMANDS; wait.len()];
            let submit = vk::SubmitInfo::default()
                .wait_semaphores(wait)
                .wait_dst_stage_mask(&stages)
                .command_buffers(std::slice::from_ref(&cmd))
                .signal_semaphores(std::slice::from_ref(&f.done));
            dev.reset_fences(&[f.fence])?;
            dev.queue_submit(queue, &[submit], f.fence)?;
            Ok(f.done)
        }
    }

    unsafe fn record_atlas_upload(&mut self, dev: &ash::Device, cmd: vk::CommandBuffer) {
        let barrier = |old, new, src_access, dst_access| {
            vk::ImageMemoryBarrier::default()
                .old_layout(old)
                .new_layout(new)
                .src_access_mask(src_access)
                .dst_access_mask(dst_access)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .image(self.atlas_image)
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
                self.staging,
                self.atlas_image,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                &[vk::BufferImageCopy::default()
                    .image_subresource(vk::ImageSubresourceLayers {
                        aspect_mask: vk::ImageAspectFlags::COLOR,
                        mip_level: 0,
                        base_array_layer: 0,
                        layer_count: 1,
                    })
                    .image_extent(vk::Extent3D { width: self.atlas.width, height: self.atlas.height, depth: 1 })],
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
        self.atlas_pending = false;
    }

    /// Waits for in-flight overlay work and frees everything (null handles are skipped by Vulkan).
    pub unsafe fn destroy(&mut self, dev: &ash::Device) {
        unsafe {
            let fences: Vec<_> = self.frames.iter().map(|f| f.fence).filter(|f| *f != vk::Fence::null()).collect();
            if !fences.is_empty() {
                let _ = dev.wait_for_fences(&fences, true, 1_000_000_000);
            }
            for f in self.frames.drain(..) {
                dev.destroy_framebuffer(f.framebuffer, None);
                dev.destroy_image_view(f.view, None);
                dev.destroy_semaphore(f.done, None);
                dev.destroy_fence(f.fence, None);
                dev.destroy_buffer(f.quads, None);
                dev.free_memory(f.quads_mem, None);
            }
            dev.destroy_pipeline(self.pipeline, None);
            dev.destroy_pipeline_layout(self.pipeline_layout, None);
            dev.destroy_descriptor_pool(self.desc_pool, None);
            dev.destroy_descriptor_set_layout(self.set_layout, None);
            dev.destroy_sampler(self.sampler, None);
            dev.destroy_image_view(self.atlas_view, None);
            dev.destroy_image(self.atlas_image, None);
            dev.free_memory(self.atlas_mem, None);
            dev.destroy_buffer(self.staging, None);
            dev.free_memory(self.staging_mem, None);
            dev.destroy_render_pass(self.render_pass, None);
            dev.destroy_command_pool(self.pool, None);
        }
    }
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
