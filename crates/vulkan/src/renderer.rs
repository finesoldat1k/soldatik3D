use anyhow::{Context, Result};
use ash::{Device, vk};
use assets::{
    ENVIRONMENT_SIZE, IRRADIANCE_SIZE, PREFILTERED_MIP_LEVELS, PREFILTERED_SIZE,
    generate_environment_cubemap_with_sun, generate_irradiance_cubemap,
    generate_prefiltered_cubemap,
};
use bytemuck::{Pod, Zeroable};
use downcast_rs::Downcast;
use glam::{Mat4, Vec3, Vec4};
use render::{
    BackendKind, DebugView, FrameData, RenderStats, Renderer, UiAtlasFrame, VsyncMode, WindowSurface,
};
use scene::{Aabb, LightUniformBuffer, Scene, Vertex};
use ui::UiVertex;

use crate::buffer::GpuBuffer;
use crate::commands::{CommandPool, ImmediateCommands};
use crate::context::VulkanContext;
use crate::descriptor::{self, DescriptorPool, DescriptorSetLayout};
use crate::image::GpuImage;
use crate::pipeline::{self, Pipeline};
use crate::render_pass::{self, RenderPass};
use crate::scene::GpuScene;
use crate::swapchain::Swapchain;
use crate::sync::SyncObjects;

const MAX_FRAMES_IN_FLIGHT: usize = 1;
const HDR_FORMAT: vk::Format = vk::Format::R16G16B16A16_SFLOAT;
const SHADOW_MAP_SIZE: u32 = 4096;
const INITIAL_UI_CAPACITY: usize = 16_384;
/// Sun angular diameter in radians (~0.53 degrees).
const SUN_ANGULAR_DIAMETER: f32 = 0.0093;

/// Number of CSM cascades
const CSM_CASCADES: usize = 3;
/// CSM cascade split lambda (0 = uniform, 1 = logarithmic). 0.95 = PSSM
const CSM_LAMBDA: f32 = 0.95;
/// CSM cascade resolution per cascade
const CSM_CASCADE_SIZE: u32 = 2048;

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct WorldPushConstants {
    mvp: [f32; 16],
    light_view_projection: [f32; 16],
    light_dir_he: [f32; 4], // xyz = light direction (toward surface), w = ortho_half_extent
    light_color: [f32; 4],  // rgb = color * intensity, a = sun angular diameter (radians)
    camera_position: [f32; 4],
    screen_and_debug: [f32; 4],
    material: [f32; 4],
    // prev_mvp removed to fit within 256 byte push constant limit
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct SsaoPushConstants {
    projection: [f32; 16],
    inverse_projection: [f32; 16],
}

/// All swapchain-sized attachments. The struct exists so resize can replace
/// the whole set atomically and destroy framebuffers before their attachments.
struct SwapchainFrame {
    device: Device,
    swapchain: Swapchain,
    depth: GpuImage,
    hdr: GpuImage,
    hdr_framebuffer: vk::Framebuffer,
    /// Velocity buffer for TAA (R16G16_FLOAT, screen-space motion vectors)
    velocity: GpuImage,
    velocity_framebuffer: vk::Framebuffer,
    /// TAA history buffers (ping-pong)
    history_a: GpuImage,
    history_b: GpuImage,
    history_a_framebuffer: vk::Framebuffer,
    history_b_framebuffer: vk::Framebuffer,
    /// Current history index (0 = a, 1 = b)
    history_index: u32,
    /// Composite target for TAA (rendered before TAA resolve)
    composite_target: GpuImage,
    composite_framebuffer: vk::Framebuffer,
    /// SSR target and blur
    ssr_target: GpuImage,
    ssr_framebuffer: vk::Framebuffer,
    ssr_blur_target: GpuImage,
    ssr_blur_framebuffer: vk::Framebuffer,
    /// Auto-exposure luminance (1x1)
    ae_luminance: GpuImage,
    ae_luminance_framebuffer: vk::Framebuffer,
    /// Volumetric lighting (screen-space light shafts)
    volumetric_target: GpuImage,
    volumetric_framebuffer: vk::Framebuffer,
    bloom_extent: vk::Extent2D,
    bloom_a: GpuImage,
    bloom_b: GpuImage,
    bloom_a_framebuffer: vk::Framebuffer,
    bloom_b_framebuffer: vk::Framebuffer,
    ssao_a: GpuImage,
    ssao_b: GpuImage,
    ssao_a_framebuffer: vk::Framebuffer,
    ssao_b_framebuffer: vk::Framebuffer,
    swapchain_framebuffers: Vec<vk::Framebuffer>,
    /// Debug visualization mode of the forward pass.
    debug_view: DebugView,
}

impl SwapchainFrame {
    #[allow(clippy::too_many_arguments)]
    fn new(
        context: &VulkanContext,
        size: (u32, u32),
        format: vk::Format,
        hdr_pass: vk::RenderPass,
        bloom_pass: vk::RenderPass,
        ssao_pass: vk::RenderPass,
        swapchain_pass: vk::RenderPass,
        taa_pass: vk::RenderPass,
        ssr_pass: vk::RenderPass,
        auto_exposure_pass: vk::RenderPass,
        volumetric_pass: vk::RenderPass,
        old_swapchain: vk::SwapchainKHR,
        vsync: VsyncMode,
    ) -> Result<Self> {
        let swapchain = Swapchain::new(context, size, Some(format), old_swapchain, vsync)?;
        let extent = swapchain.extent;
        let depth = GpuImage::depth_target(context, extent.width, extent.height, false)?;
        let hdr = GpuImage::color_target(context, extent.width, extent.height, HDR_FORMAT)?;

        // Velocity buffer (R16G16_FLOAT) for TAA - must be created before hdr_framebuffer
        let velocity = GpuImage::color_target(
            context,
            extent.width,
            extent.height,
            vk::Format::R16G16_SFLOAT,
        )?;

        let hdr_framebuffer =
            render_pass::framebuffer(&context.device, hdr_pass, &[hdr.view, velocity.view, depth.view], extent)?;

        let velocity_framebuffer =
            render_pass::framebuffer(&context.device, hdr_pass, &[hdr.view, velocity.view, depth.view], extent)?;

        // TAA history buffers (ping-pong)
        let history_a = GpuImage::color_target(context, extent.width, extent.height, format)?;
        let history_b = GpuImage::color_target(context, extent.width, extent.height, format)?;
        let history_a_framebuffer =
            render_pass::framebuffer(&context.device, taa_pass, &[history_a.view], extent)?;
        let history_b_framebuffer =
            render_pass::framebuffer(&context.device, taa_pass, &[history_b.view], extent)?;

        let bloom_extent = vk::Extent2D {
            width: (extent.width / 2).max(1),
            height: (extent.height / 2).max(1),
        };
        let bloom_a =
            GpuImage::color_target(context, bloom_extent.width, bloom_extent.height, HDR_FORMAT)?;
        let bloom_b =
            GpuImage::color_target(context, bloom_extent.width, bloom_extent.height, HDR_FORMAT)?;
        let bloom_a_framebuffer =
            render_pass::framebuffer(&context.device, bloom_pass, &[bloom_a.view], bloom_extent)?;
        let bloom_b_framebuffer =
            render_pass::framebuffer(&context.device, bloom_pass, &[bloom_b.view], bloom_extent)?;

        let ssao_a = GpuImage::color_target(
            context,
            bloom_extent.width,
            bloom_extent.height,
            vk::Format::R8_UNORM,
        )?;
        let ssao_b = GpuImage::color_target(
            context,
            bloom_extent.width,
            bloom_extent.height,
            vk::Format::R8_UNORM,
        )?;
        let ssao_a_framebuffer =
            render_pass::framebuffer(&context.device, ssao_pass, &[ssao_a.view], bloom_extent)?;
        let ssao_b_framebuffer =
            render_pass::framebuffer(&context.device, ssao_pass, &[ssao_b.view], bloom_extent)?;

        // Composite target for TAA (same format as swapchain)
        let composite_target = GpuImage::color_target(context, extent.width, extent.height, format)?;
        let composite_framebuffer =
            render_pass::framebuffer(&context.device, swapchain_pass, &[composite_target.view, depth.view], extent)?;

        // SSR target (half-res for performance)
        let ssr_extent = vk::Extent2D {
            width: (extent.width / 2).max(1),
            height: (extent.height / 2).max(1),
        };
        let ssr_target = GpuImage::color_target(context, ssr_extent.width, ssr_extent.height, HDR_FORMAT)?;
        let ssr_framebuffer =
            render_pass::framebuffer(&context.device, ssr_pass, &[ssr_target.view], ssr_extent)?;
        let ssr_blur_target = GpuImage::color_target(context, ssr_extent.width, ssr_extent.height, HDR_FORMAT)?;
        let ssr_blur_framebuffer =
            render_pass::framebuffer(&context.device, ssr_pass, &[ssr_blur_target.view], ssr_extent)?;

        // Auto-exposure luminance (1x1 R32_SFLOAT)
        let ae_luminance = GpuImage::color_target(context, 1, 1, vk::Format::R32_SFLOAT)?;
        let ae_luminance_framebuffer =
            render_pass::framebuffer(&context.device, auto_exposure_pass, &[ae_luminance.view], vk::Extent2D { width: 1, height: 1 })?;

        // Volumetric lighting target (full-res, same format as swapchain)
        let volumetric_target = GpuImage::color_target(context, extent.width, extent.height, format)?;
        let volumetric_framebuffer =
            render_pass::framebuffer(&context.device, volumetric_pass, &[volumetric_target.view], extent)?;

        let mut swapchain_framebuffers = Vec::with_capacity(swapchain.views.len());
        for &view in &swapchain.views {
            match render_pass::framebuffer(
                &context.device,
                swapchain_pass,
                &[view, depth.view],
                extent,
            ) {
                Ok(framebuffer) => swapchain_framebuffers.push(framebuffer),
                Err(error) => {
                    unsafe {
                        for framebuffer in swapchain_framebuffers.drain(..) {
                            context.device.destroy_framebuffer(framebuffer, None);
                        }
                    }
                    return Err(error);
                }
            }
        }

        Ok(Self {
            device: context.device.clone(),
            swapchain,
            depth,
            hdr,
            hdr_framebuffer,
            velocity,
            velocity_framebuffer,
            history_a,
            history_b,
            history_a_framebuffer,
            history_b_framebuffer,
            history_index: 0,
            composite_target,
            composite_framebuffer,
            ssr_target,
            ssr_framebuffer,
            ssr_blur_target,
            ssr_blur_framebuffer,
            ae_luminance,
            ae_luminance_framebuffer,
            volumetric_target,
            volumetric_framebuffer,
            bloom_extent,
            bloom_a,
            bloom_b,
            bloom_a_framebuffer,
            bloom_b_framebuffer,
            ssao_a,
            ssao_b,
            ssao_a_framebuffer,
            ssao_b_framebuffer,
            swapchain_framebuffers,
            debug_view: DebugView::default(),
        })
    }
}

impl Drop for SwapchainFrame {
    fn drop(&mut self) {
        unsafe {
            for &framebuffer in &self.swapchain_framebuffers {
                self.device.destroy_framebuffer(framebuffer, None);
            }
            self.device.destroy_framebuffer(self.hdr_framebuffer, None);
            self.device.destroy_framebuffer(self.velocity_framebuffer, None);
            self.device.destroy_framebuffer(self.history_a_framebuffer, None);
            self.device.destroy_framebuffer(self.history_b_framebuffer, None);
            self.device.destroy_framebuffer(self.composite_framebuffer, None);
            self.device.destroy_framebuffer(self.ssr_framebuffer, None);
            self.device.destroy_framebuffer(self.ssr_blur_framebuffer, None);
            self.device.destroy_framebuffer(self.ae_luminance_framebuffer, None);
            self.device.destroy_framebuffer(self.volumetric_framebuffer, None);
            self.device
                .destroy_framebuffer(self.bloom_a_framebuffer, None);
            self.device
                .destroy_framebuffer(self.bloom_b_framebuffer, None);
            self.device
                .destroy_framebuffer(self.ssao_a_framebuffer, None);
            self.device
                .destroy_framebuffer(self.ssao_b_framebuffer, None);
        }
    }
}

struct CsmShadowTarget {
    device: Device,
    image: GpuImage,        // Texture array with CSM_CASCADES layers
    framebuffers: [vk::Framebuffer; CSM_CASCADES],
}

impl CsmShadowTarget {
    fn new(context: &VulkanContext, render_pass: vk::RenderPass) -> Result<Self> {
        // Create texture array for cascaded shadow maps
        let image = GpuImage::depth_target_array(
            context,
            CSM_CASCADE_SIZE,
            CSM_CASCADE_SIZE,
            CSM_CASCADES as u32,
        )?;
        
        let mut framebuffers = [vk::Framebuffer::null(); CSM_CASCADES];
        for i in 0..CSM_CASCADES {
            framebuffers[i] = render_pass::framebuffer_layer(
                &context.device,
                render_pass,
                &[image.view],
                vk::Extent2D {
                    width: CSM_CASCADE_SIZE,
                    height: CSM_CASCADE_SIZE,
                },
                i as u32,
            )?;
        }
        
        Ok(Self {
            device: context.device.clone(),
            image,
            framebuffers,
        })
    }
}

impl Drop for CsmShadowTarget {
    fn drop(&mut self) {
        unsafe {
            for &fb in &self.framebuffers {
                self.device.destroy_framebuffer(fb, None);
            }
        }
    }
}

/// Vulkan implementation of the engine renderer.
///
/// Some fields are only kept alive for resource lifetime ordering (descriptor
/// pools, layouts, immutable images and the command pool) and are never read
/// after initialization.
#[allow(dead_code)]
pub struct VulkanRenderer {
    // Descriptor pools must die before the resources they reference.
    world_pool: DescriptorPool,
    bright_pool: DescriptorPool,
    blur_pool: DescriptorPool,
    ssao_pool: DescriptorPool,
    ssao_blur_pool: DescriptorPool,
    post_pool: DescriptorPool,
    ui_pool: DescriptorPool,

    world_set: vk::DescriptorSet,
    bright_set: vk::DescriptorSet,
    blur_sets: [vk::DescriptorSet; 2],
    ssao_set: vk::DescriptorSet,
    ssao_blur_sets: [vk::DescriptorSet; 2],
    post_set: vk::DescriptorSet,
    ui_set: vk::DescriptorSet,

    csm_shadow_target: CsmShadowTarget,
    frame: SwapchainFrame,

    world_pipeline: Pipeline,
    shadow_pipeline: Pipeline,
    post_pipeline: Pipeline,
    ui_pipeline: Pipeline,
    bright_pipeline: Pipeline,
    blur_pipeline: Pipeline,
    ssao_pipeline: Pipeline,
    ssao_blur_pipeline: Pipeline,

    hdr_render_pass: RenderPass,
    bloom_render_pass: RenderPass,
    ssao_render_pass: RenderPass,
    swapchain_render_pass: RenderPass,
    taa_render_pass: RenderPass,
    ssr_render_pass: RenderPass,
    auto_exposure_render_pass: RenderPass,
    volumetric_render_pass: RenderPass,
    shadow_render_pass: RenderPass,

    world_layout: DescriptorSetLayout,
    single_texture_layout: DescriptorSetLayout,
    composite_layout: DescriptorSetLayout,
    taa_layout: DescriptorSetLayout,
    ssr_layout: DescriptorSetLayout,

    scene: GpuScene,
    ibl_irradiance: GpuImage,
    ibl_prefiltered: GpuImage,
    font: GpuImage,
    uploader: ImmediateCommands,
    light_buffer: GpuBuffer,
    ui_buffer: GpuBuffer,
    ui_capacity: usize,
    ui_vertex_count: u32,
    /// Sky rendering pipeline and resources
    sky_pipeline: Pipeline,
    sky_layout: DescriptorSetLayout,
    sky_set: vk::DescriptorSet,
    sky_pool: DescriptorPool,

    /// TAA resources
    taa_pipeline: Pipeline,
    taa_pool: DescriptorPool,
    taa_set: vk::DescriptorSet,
    /// Halton sequence jitter samples for TAA (8 samples)
    taa_jitter: [[f32; 2]; 8],
    /// Current TAA sample index
    taa_sample_index: u32,

    /// SSR resources
    ssr_pipeline: Pipeline,
    ssr_blur_pipeline: Pipeline,
    ssr_pool: DescriptorPool,
    ssr_set: vk::DescriptorSet,
    ssr_blur_pool: DescriptorPool,
    ssr_blur_set: vk::DescriptorSet,

    /// Auto-exposure resources
    ae_pipeline: Pipeline,
    ae_resolve_pipeline: Pipeline,
    ae_pool: DescriptorPool,
    ae_set: vk::DescriptorSet,
    ae_resolve_pool: DescriptorPool,
    ae_resolve_set: vk::DescriptorSet,
    /// Auto-exposure state
    ae_exposure: f32,
    ae_avg_log_lum: f32,
    ae_key: f32,
    ae_min_exposure: f32,
    ae_max_exposure: f32,
    ae_adapt_speed_up: f32,
    ae_adapt_speed_down: f32,

    /// Volumetric lighting resources
    volumetric_pipeline: Pipeline,
    volumetric_pool: DescriptorPool,
    volumetric_set: vk::DescriptorSet,
    volumetric_enabled: bool,
    volumetric_density: f32,
    volumetric_decay: f32,
    volumetric_weight: f32,

    sync: SyncObjects,
    command_pool: CommandPool,
    command_buffers: Vec<vk::CommandBuffer>,
    shadow_command_buffers: Vec<vk::CommandBuffer>,
    current_frame: usize,

    stats: RenderStats,
    size: (u32, u32),
    context: VulkanContext,
    vsync: VsyncMode,
    capture_requested: bool,
    /// Last light view-projection matrix used for shadow map. Used to detect
    /// when the light moves and the shadow map needs to be re-rendered.
    shadow_light_vp: Option<Mat4>,
    /// Previous light selection indices for hysteresis.
    previous_light_selection: Option<[usize; 8]>,
    /// Start time for sky animation.
    start_time: std::time::Instant,
}

impl VulkanRenderer {
    pub fn new(surface: WindowSurface, scene: &Scene, vsync: VsyncMode) -> Result<Self> {
        let size = surface.size();
        let context = VulkanContext::new(surface)?;
        let uploader = ImmediateCommands::new(
            &context.device,
            context.graphics_family,
            context.graphics_queue,
        )?;

        let surface_format = choose_initial_format(&context)?;
        let hdr_render_pass = render_pass::hdr(&context.device, HDR_FORMAT)?;
        let bloom_render_pass = render_pass::offscreen(&context.device, HDR_FORMAT)?;
        let ssao_render_pass = render_pass::offscreen(&context.device, vk::Format::R8_UNORM)?;
        let swapchain_render_pass = render_pass::swapchain(&context.device, surface_format)?;
        let taa_render_pass = render_pass::taa(&context.device, surface_format)?;
        let ssr_render_pass = render_pass::ssr(&context.device, HDR_FORMAT)?;
        let auto_exposure_render_pass = render_pass::auto_exposure(&context.device)?;
        let volumetric_render_pass = render_pass::volumetric(&context.device, surface_format)?;
        let shadow_render_pass = render_pass::shadow(&context.device)?;

        let csm_shadow_target = CsmShadowTarget::new(&context, shadow_render_pass.handle)?;
        let frame = SwapchainFrame::new(
            &context,
            size,
            surface_format,
            hdr_render_pass.handle,
            bloom_render_pass.handle,
            ssao_render_pass.handle,
            swapchain_render_pass.handle,
            taa_render_pass.handle,
            ssr_render_pass.handle,
            auto_exposure_render_pass.handle,
            volumetric_render_pass.handle,
            vk::SwapchainKHR::null(),
            vsync,
        )?;

        let scene_gpu = GpuScene::upload(&context, &uploader, scene)?;

        let world_layout = DescriptorSetLayout::world(&context.device)?;
        let single_texture_layout = DescriptorSetLayout::single_texture(&context.device)?;
        let composite_layout = DescriptorSetLayout::composite(&context.device)?;
        let taa_layout = DescriptorSetLayout::taa(&context.device)?;

        let world_pool = DescriptorPool::new(&context.device, 1, 4, 1)?;
        let bright_pool = DescriptorPool::new(&context.device, 1, 1, 0)?;
        let blur_pool = DescriptorPool::new(&context.device, 2, 2, 0)?;
        let ssao_pool = DescriptorPool::new(&context.device, 1, 1, 0)?;
        let ssao_blur_pool = DescriptorPool::new(&context.device, 2, 2, 0)?;
        let post_pool = DescriptorPool::new(&context.device, 1, 4, 0)?;
        let ui_pool = DescriptorPool::new(&context.device, 1, 1, 0)?;
        let taa_pool = DescriptorPool::new(&context.device, 1, 8, 0)?;

        let world_set = world_pool.allocate(&context.device, world_layout.handle, 1)?[0];
        let bright_set = bright_pool.allocate(&context.device, single_texture_layout.handle, 1)?[0];
        let blur_sets_vec = blur_pool.allocate(&context.device, single_texture_layout.handle, 2)?;
        let blur_sets = [blur_sets_vec[0], blur_sets_vec[1]];
        let ssao_set = ssao_pool.allocate(&context.device, single_texture_layout.handle, 1)?[0];
        let ssao_blur_sets_vec =
            ssao_blur_pool.allocate(&context.device, single_texture_layout.handle, 2)?;
        let ssao_blur_sets = [ssao_blur_sets_vec[0], ssao_blur_sets_vec[1]];
        let post_set = post_pool.allocate(&context.device, composite_layout.handle, 1)?[0];
        let ui_set = ui_pool.allocate(&context.device, single_texture_layout.handle, 1)?[0];
        let taa_set = taa_pool.allocate(&context.device, taa_layout.handle, 1)?[0];

        let light_buffer = GpuBuffer::host_visible(
            &context.device,
            &context.instance,
            context.physical_device,
            std::mem::size_of::<LightUniformBuffer>() as u64,
            vk::BufferUsageFlags::UNIFORM_BUFFER,
        )?;

        let sun_direction =
            (scene.primary_light.position - scene.primary_light.target).normalize_or_zero();
        let environment = generate_environment_cubemap_with_sun(ENVIRONMENT_SIZE, sun_direction);
        let irradiance_pixels =
            generate_irradiance_cubemap(&environment, ENVIRONMENT_SIZE, IRRADIANCE_SIZE);
        let prefiltered_pixels = generate_prefiltered_cubemap(
            &environment,
            ENVIRONMENT_SIZE,
            PREFILTERED_SIZE,
            PREFILTERED_MIP_LEVELS,
        );
        let ibl_irradiance =
            GpuImage::cubemap_rgba32f(&context, &uploader, IRRADIANCE_SIZE, &irradiance_pixels)?;
        let ibl_prefiltered = GpuImage::cubemap_rgba32f_levels(
            &context,
            &uploader,
            PREFILTERED_SIZE,
            &prefiltered_pixels,
        )?;

        // Create CSM shadow target (texture array)
        let csm_shadow_target = CsmShadowTarget::new(&context, shadow_render_pass.handle)?;

        // The UI owns the glyph atlas and uploads it when new glyphs appear.
        // A 1x1 white texture keeps the descriptor set valid before the first
        // frame provides real atlas data.
        let font = GpuImage::texture_2d_r8(&context, &uploader, 1, 1, &[255])?;

        let ui_capacity = INITIAL_UI_CAPACITY;
        let ui_buffer = GpuBuffer::host_visible(
            &context.device,
            &context.instance,
            context.physical_device,
            (std::mem::size_of::<UiVertex>() * ui_capacity) as u64,
            vk::BufferUsageFlags::VERTEX_BUFFER,
        )?;

        descriptor::update_world(
            &context.device,
            world_set,
            (scene_gpu.albedo.sampler, scene_gpu.albedo.view),
            (csm_shadow_target.image.sampler, csm_shadow_target.image.view),
            (ibl_irradiance.sampler, ibl_irradiance.view),
            (ibl_prefiltered.sampler, ibl_prefiltered.view),
            light_buffer.handle,
            std::mem::size_of::<LightUniformBuffer>() as u64,
        );
        descriptor::update_single(
            &context.device,
            bright_set,
            frame.hdr.sampler,
            frame.hdr.view,
            vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
        );
        descriptor::update_single(
            &context.device,
            blur_sets[0],
            frame.bloom_a.sampler,
            frame.bloom_a.view,
            vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
        );
        descriptor::update_single(
            &context.device,
            blur_sets[1],
            frame.bloom_b.sampler,
            frame.bloom_b.view,
            vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
        );
        descriptor::update_single(
            &context.device,
            ssao_set,
            frame.depth.sampler,
            frame.depth.view,
            vk::ImageLayout::DEPTH_STENCIL_READ_ONLY_OPTIMAL,
        );
        descriptor::update_single(
            &context.device,
            ssao_blur_sets[0],
            frame.ssao_a.sampler,
            frame.ssao_a.view,
            vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
        );
        descriptor::update_single(
            &context.device,
            ssao_blur_sets[1],
            frame.ssao_b.sampler,
            frame.ssao_b.view,
            vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
        );
        descriptor::update_composite(
            &context.device,
            post_set,
            (frame.hdr.sampler, frame.hdr.view),
            (frame.bloom_a.sampler, frame.bloom_a.view),
            (frame.ssao_a.sampler, frame.ssao_a.view),
            (frame.ssr_target.sampler, frame.ssr_target.view),
        );
        descriptor::update_single(
            &context.device,
            ui_set,
            font.sampler,
            font.view,
            vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
        );

        let world_pipeline = make_pipeline(
            &context.device,
            "world",
            include_str!("../shaders/shader.vert"),
            include_str!("../shaders/shader.frag"),
            shaderc::ShaderKind::Vertex,
            shaderc::ShaderKind::Fragment,
            |vertex, fragment| {
                pipeline::world(
                    &context.device,
                    hdr_render_pass.handle,
                    world_layout.handle,
                    vertex,
                    fragment,
                )
            },
        )?;

        // Sky pipeline (renders before world in HDR pass)
        let sky_layout = DescriptorSetLayout::single_texture(&context.device)?;
        let sky_pool = DescriptorPool::new(&context.device, 1, 1, 0)?;
        let sky_set = sky_pool.allocate(&context.device, sky_layout.handle, 1)?[0];
        // Sky push constants size: 2 mat4 (128 bytes) + 5 vec4 (80 bytes) = 208 bytes
        const SKY_PUSH_CONSTANT_SIZE: u32 = 208;

        let sky_pipeline = make_pipeline(
            &context.device,
            "sky",
            include_str!("../shaders/sky.vert"),
            include_str!("../shaders/sky.frag"),
            shaderc::ShaderKind::Vertex,
            shaderc::ShaderKind::Fragment,
            |vertex, fragment| {
                pipeline::offscreen(
                    &context.device,
                    hdr_render_pass.handle,
                    sky_layout.handle,
                    vertex,
                    fragment,
                    SKY_PUSH_CONSTANT_SIZE,
                    2, // HDR pass has 2 color attachments (color + velocity)
                )
            },
        )?;

        // Update sky descriptor set with HDR image (will be updated per frame)
        descriptor::update_single(
            &context.device,
            sky_set,
            frame.hdr.sampler,
            frame.hdr.view,
            vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
        );

        // Halton sequence jitter samples for 8x TAA
        let taa_jitter: [[f32; 2]; 8] = [
            [0.5, 0.33333333],      // 1/2, 1/3
            [0.25, 0.66666667],     // 1/4, 2/3
            [0.75, 0.11111111],     // 3/4, 1/9
            [0.125, 0.44444444],    // 1/8, 4/9
            [0.625, 0.77777778],    // 5/8, 7/9
            [0.375, 0.22222222],    // 3/8, 2/9
            [0.875, 0.55555556],    // 7/8, 5/9
            [0.0625, 0.88888889],   // 1/16, 8/9
        ];

        let taa_pipeline = make_pipeline(
            &context.device,
            "taa",
            include_str!("../shaders/taa.vert"),
            include_str!("../shaders/taa.frag"),
            shaderc::ShaderKind::Vertex,
            shaderc::ShaderKind::Fragment,
            |vertex, fragment| {
                pipeline::offscreen(
                    &context.device,
                    taa_render_pass.handle,
                    taa_layout.handle,
                    vertex,
                    fragment,
                    40, // push constant size: 10 floats = 40 bytes
                    1, // TAA pass has 1 color attachment
                )
            },
        )?;

        // SSR descriptor layout (6 bindings: hdr, depth, normal, velocity, irradiance, prefiltered)
        let ssr_layout = DescriptorSetLayout::ssr(&context.device)?;
        let ssr_pool = DescriptorPool::new(&context.device, 1, 6, 0)?;
        let ssr_set = ssr_pool.allocate(&context.device, ssr_layout.handle, 1)?[0];

        let ssr_blur_layout = DescriptorSetLayout::ssr_blur(&context.device)?;
        let ssr_blur_pool = DescriptorPool::new(&context.device, 1, 3, 0)?;
        let ssr_blur_set = ssr_blur_pool.allocate(&context.device, ssr_blur_layout.handle, 1)?[0];

        // SSR pipeline
        let ssr_pipeline = make_pipeline(
            &context.device,
            "ssr",
            include_str!("../shaders/ssr.vert"),
            include_str!("../shaders/ssr.frag"),
            shaderc::ShaderKind::Vertex,
            shaderc::ShaderKind::Fragment,
            |vertex, fragment| {
                pipeline::offscreen(
                    &context.device,
                    ssr_render_pass.handle,
                    ssr_layout.handle,
                    vertex,
                    fragment,
                    240, // push constant size: 2 mat4 (128) + 11 floats (44) + padding = 240 bytes
                    1, // SSR pass has 1 color attachment
                )
            },
        )?;

        // SSR blur pipeline
        let ssr_blur_pipeline = make_pipeline(
            &context.device,
            "ssr_blur",
            include_str!("../shaders/ssr.vert"),
            include_str!("../shaders/ssr_blur.frag"),
            shaderc::ShaderKind::Vertex,
            shaderc::ShaderKind::Fragment,
            |vertex, fragment| {
                pipeline::offscreen(
                    &context.device,
                    ssr_render_pass.handle,
                    ssr_blur_layout.handle,
                    vertex,
                    fragment,
                    32, // push constant: 8 floats = 32 bytes
                    1, // SSR blur pass has 1 color attachment
                )
            },
        )?;

        // Remove duplicate SSR blur pipeline - keeping only one
        // Auto-exposure luminance downsample pipeline

        // Auto-exposure luminance downsample pipeline
        let ae_layout = DescriptorSetLayout::single_texture(&context.device)?;
        let ae_pool = DescriptorPool::new(&context.device, 1, 1, 0)?;
        let ae_set = ae_pool.allocate(&context.device, ae_layout.handle, 1)?[0];

        let ae_pipeline = make_pipeline(
            &context.device,
            "auto_exposure",
            include_str!("../shaders/auto_exposure.vert"),
            include_str!("../shaders/auto_exposure.frag"),
            shaderc::ShaderKind::Vertex,
            shaderc::ShaderKind::Fragment,
            |vertex, fragment| {
                pipeline::offscreen(
                    &context.device,
                    auto_exposure_render_pass.handle,
                    ae_layout.handle,
                    vertex,
                    fragment,
                    16, // push constant: inv_screen_size(2) + sample_count(1) + pad(1) = 4 floats = 16 bytes
                    1, // Auto-exposure pass has 1 color attachment
                )
            },
        )?;

        // Auto-exposure resolve pipeline
        let ae_resolve_layout = DescriptorSetLayout::single_texture(&context.device)?;
        let ae_resolve_pool = DescriptorPool::new(&context.device, 1, 1, 0)?;
        let ae_resolve_set = ae_resolve_pool.allocate(&context.device, ae_resolve_layout.handle, 1)?[0];

        let ae_resolve_pipeline = make_pipeline(
            &context.device,
            "auto_exposure_resolve",
            include_str!("../shaders/auto_exposure.vert"),
            include_str!("../shaders/auto_exposure_resolve.frag"),
            shaderc::ShaderKind::Vertex,
            shaderc::ShaderKind::Fragment,
            |vertex, fragment| {
                pipeline::offscreen(
                    &context.device,
                    auto_exposure_render_pass.handle,
                    ae_resolve_layout.handle,
                    vertex,
                    fragment,
                    32, // push constant: 8 floats = 32 bytes
                    1, // Auto-exposure resolve pass has 1 color attachment
                )
            },
        )?;

        // Volumetric lighting (screen-space light shafts) pipeline
        let volumetric_layout = DescriptorSetLayout::volumetric(&context.device)?;
        let volumetric_pool = DescriptorPool::new(&context.device, 1, 4, 0)?;
        let volumetric_set = volumetric_pool.allocate(&context.device, volumetric_layout.handle, 1)?[0];

        let volumetric_pipeline = make_pipeline(
            &context.device,
            "volumetric",
            include_str!("../shaders/volumetric.vert"),
            include_str!("../shaders/volumetric.frag"),
            shaderc::ShaderKind::Vertex,
            shaderc::ShaderKind::Fragment,
            |vertex, fragment| {
                pipeline::offscreen(
                    &context.device,
                    volumetric_render_pass.handle,
                    volumetric_layout.handle,
                    vertex,
                    fragment,
                    240, // push constant: 3 mat4 (192) + light_dir(16) + max_distance(4) + density(4) + exposure(4) + csm_splits(12) = 240 bytes
                    1, // Volumetric pass has 1 color attachment
                )
            },
        )?;

        // Remove duplicate SSR blur pipeline - keeping only one
        // SSR blur pipeline
        let ssr_blur_pipeline = make_pipeline(
            &context.device,
            "shadow",
            include_str!("../shaders/shadow.vert"),
            include_str!("../shaders/shadow.frag"),
            shaderc::ShaderKind::Vertex,
            shaderc::ShaderKind::Fragment,
            |vertex, fragment| {
                pipeline::shadow(&context.device, shadow_render_pass.handle, vertex, fragment)
            },
        )?;
        let post_pipeline = make_pipeline(
            &context.device,
            "post_process",
            include_str!("../shaders/post_process.vert"),
            include_str!("../shaders/post_process.frag"),
            shaderc::ShaderKind::Vertex,
            shaderc::ShaderKind::Fragment,
            |vertex, fragment| {
                pipeline::post_process(
                    &context.device,
                    swapchain_render_pass.handle,
                    composite_layout.handle,
                    vertex,
                    fragment,
                )
            },
        )?;
        let ui_pipeline = make_pipeline(
            &context.device,
            "ui",
            include_str!("../shaders/ui.vert"),
            include_str!("../shaders/ui.frag"),
            shaderc::ShaderKind::Vertex,
            shaderc::ShaderKind::Fragment,
            |vertex, fragment| {
                pipeline::ui(
                    &context.device,
                    swapchain_render_pass.handle,
                    single_texture_layout.handle,
                    vertex,
                    fragment,
                )
            },
        )?;
        let bright_pipeline = make_pipeline(
            &context.device,
            "bloom_bright",
            include_str!("../shaders/post_process.vert"),
            include_str!("../shaders/bloom_bright.frag"),
            shaderc::ShaderKind::Vertex,
            shaderc::ShaderKind::Fragment,
            |vertex, fragment| {
                pipeline::offscreen(
                    &context.device,
                    bloom_render_pass.handle,
                    single_texture_layout.handle,
                    vertex,
                    fragment,
                    0,
                    1, // Bloom bright pass has 1 color attachment
                )
            },
        )?;
        let blur_pipeline = make_pipeline(
            &context.device,
            "blur",
            include_str!("../shaders/post_process.vert"),
            include_str!("../shaders/blur.frag"),
            shaderc::ShaderKind::Vertex,
            shaderc::ShaderKind::Fragment,
            |vertex, fragment| {
                pipeline::offscreen(
                    &context.device,
                    bloom_render_pass.handle,
                    single_texture_layout.handle,
                    vertex,
                    fragment,
                    8,
                    1, // Bloom blur pass has 1 color attachment
                )
            },
        )?;
        let ssao_pipeline = make_pipeline(
            &context.device,
            "ssao",
            include_str!("../shaders/post_process.vert"),
            include_str!("../shaders/ssao.frag"),
            shaderc::ShaderKind::Vertex,
            shaderc::ShaderKind::Fragment,
            |vertex, fragment| {
                pipeline::offscreen(
                    &context.device,
                    ssao_render_pass.handle,
                    single_texture_layout.handle,
                    vertex,
                    fragment,
                    128,
                    1, // SSAO pass has 1 color attachment
                )
            },
        )?;
        let ssao_blur_pipeline = make_pipeline(
            &context.device,
            "ssao_blur",
            include_str!("../shaders/post_process.vert"),
            include_str!("../shaders/ssao_blur.frag"),
            shaderc::ShaderKind::Vertex,
            shaderc::ShaderKind::Fragment,
            |vertex, fragment| {
                pipeline::offscreen(
                    &context.device,
                    ssao_render_pass.handle,
                    single_texture_layout.handle,
                    vertex,
                    fragment,
                    8,
                    1, // SSAO blur pass has 1 color attachment
                )
            },
        )?;

        let shadow_pipeline = make_pipeline(
            &context.device,
            "shadow",
            include_str!("../shaders/shadow.vert"),
            include_str!("../shaders/shadow.frag"),
            shaderc::ShaderKind::Vertex,
            shaderc::ShaderKind::Fragment,
            |vertex, fragment| {
                pipeline::offscreen(
                    &context.device,
                    shadow_render_pass.handle,
                    world_layout.handle,
                    vertex,
                    fragment,
                    64,
                    0, // Shadow pass has no color attachments
                )
            },
        )?;

        let sync = SyncObjects::new(
            &context.device,
            frame.swapchain.images.len(),
            MAX_FRAMES_IN_FLIGHT,
        )?;
        let command_pool = CommandPool::new(&context.device, context.graphics_family)?;
        let command_buffers = command_pool.allocate(MAX_FRAMES_IN_FLIGHT as u32)?;
        let shadow_command_buffers = command_pool.allocate(MAX_FRAMES_IN_FLIGHT as u32)?;

        let stats = RenderStats {
            vertices: scene_gpu.total_vertices,
            triangles: scene_gpu.total_vertices / 3,
            draw_calls: 0,
        };

        println!(
            "[engine-vulkan] ready: {} vertices in {} chunks, {} lights",
            scene_gpu.total_vertices,
            scene_gpu.meshes.len(),
            scene_gpu.lights.len()
        );

        Ok(Self {
            world_pool,
            bright_pool,
            blur_pool,
            ssao_pool,
            ssao_blur_pool,
            post_pool,
            ui_pool,
            world_set,
            bright_set,
            blur_sets,
            ssao_set,
            ssao_blur_sets,
            post_set,
            ui_set,
            csm_shadow_target,
            frame,
            world_pipeline,
            shadow_pipeline,
            post_pipeline,
            ui_pipeline,
            bright_pipeline,
            blur_pipeline,
            ssao_pipeline,
            ssao_blur_pipeline,
            hdr_render_pass,
            bloom_render_pass,
            ssao_render_pass,
            swapchain_render_pass,
            taa_render_pass,
            ssr_render_pass,
            auto_exposure_render_pass,
            volumetric_render_pass,
            shadow_render_pass,
            world_layout,
            single_texture_layout,
            composite_layout,
            taa_layout,
            ssr_layout,
            sky_layout,
            sky_pipeline,
            sky_pool,
            sky_set,
            taa_pipeline,
            taa_pool,
            taa_set,
            taa_jitter,
            taa_sample_index: 0,
            ssr_pipeline,
            ssr_blur_pipeline,
            ssr_pool,
            ssr_set,
            ssr_blur_pool,
            ssr_blur_set,
            ae_pipeline,
            ae_resolve_pipeline,
            ae_pool,
            ae_set,
            ae_resolve_pool,
            ae_resolve_set,
            ae_exposure: 1.0,
            ae_avg_log_lum: -2.0,
            ae_key: 0.18,
            ae_min_exposure: 0.01,
            ae_max_exposure: 100.0,
            ae_adapt_speed_up: 3.0,
            ae_adapt_speed_down: 1.0,

            /// Volumetric lighting resources
            volumetric_pipeline,
            volumetric_pool,
            volumetric_set,
            volumetric_enabled: true,
            volumetric_density: 0.1,
            volumetric_decay: 0.05,
            volumetric_weight: 0.5,

            scene: scene_gpu,
            ibl_irradiance,
            ibl_prefiltered,
            font,
            uploader,
            light_buffer,
            ui_buffer,
            ui_capacity,
            ui_vertex_count: 0,
            sync,
            command_pool,
            command_buffers,
            shadow_command_buffers,
            current_frame: 0,
            stats,
            size,
            context,
            vsync,
            capture_requested: false,
            shadow_light_vp: None,
            previous_light_selection: None,
            start_time: std::time::Instant::now(),
        })
    }

    pub fn resize(&mut self, width: u32, height: u32) -> Result<()> {
        self.size = (width, height);
        if width == 0 || height == 0 {
            return Ok(());
        }
        let extent = self.frame.swapchain.extent;
        if width == extent.width && height == extent.height {
            return Ok(());
        }
        self.recreate_swapchain()
    }

    pub fn set_vsync(&mut self, vsync: VsyncMode) -> Result<()> {
        if self.vsync == vsync {
            return Ok(());
        }
        self.vsync = vsync;
        self.recreate_swapchain()
    }

    pub fn render(&mut self, frame: &FrameData<'_>) -> Result<()> {
        let frame_index = self.current_frame;
        let fence = self.sync.in_flight[frame_index];
        unsafe {
            self.context
                .device
                .wait_for_fences(&[fence], true, u64::MAX)?
        };

        let image_available = self.sync.image_available[frame_index];
        let image_index = match self.frame.swapchain.acquire(image_available)? {
            Some(index) => index,
            None => {
                self.recreate_swapchain()?;
                return Ok(());
            }
        };

        unsafe { self.context.device.reset_fences(&[fence])? };
        let command_buffer = self.command_buffers[frame_index];

        self.upload_per_frame_data(frame, frame_index)?;
        let mut command_buffers = Vec::with_capacity(2);
        let light = self.scene.primary_light;
        let current_light_vp = vulkan_projection(light.view_projection());
        let shadow_needs_update = self.shadow_light_vp != Some(current_light_vp);
        if shadow_needs_update {
            self.record_shadow_pass(frame_index, current_light_vp)?;
            self.shadow_light_vp = Some(current_light_vp);
            command_buffers.push(self.shadow_command_buffers[frame_index]);
        }
        self.record_main_pass(command_buffer, image_index, frame)?;
        command_buffers.push(command_buffer);

        let wait_semaphores = [image_available];
        let wait_stages = [vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT];
        let signal_semaphores = [self.sync.render_finished[image_index as usize]];
        // The first frame submits the baked shadow map before the forward
        // pass. Later frames only sample the cached depth map.
        let submit = vk::SubmitInfo::default()
            .wait_semaphores(&wait_semaphores)
            .wait_dst_stage_mask(&wait_stages)
            .command_buffers(&command_buffers)
            .signal_semaphores(&signal_semaphores);
        unsafe {
            self.context
                .device
                .queue_submit(self.context.graphics_queue, &[submit], fence)?
        };

        // A screenshot is captured from the image we have just rendered into.
        // Waiting for the frame fence guarantees that the color writes are
        // complete; the image is still owned by us until `present` below.
        let capture_result = if self.capture_requested {
            self.capture_requested = false;
            match unsafe {
                self.context
                    .device
                    .wait_for_fences(&[fence], true, u64::MAX)
            } {
                Ok(()) => self.capture_image(image_index),
                Err(error) => Err(error.into()),
            }
        } else {
            Ok(())
        };

        let out_of_date = self.frame.swapchain.present(
            self.context.present_queue,
            image_index,
            self.sync.render_finished[image_index as usize],
        )?;
        if out_of_date {
            self.recreate_swapchain()?;
        }
        capture_result?;

        self.stats.vertices = self.scene.total_vertices;
        self.stats.triangles = self.scene.total_vertices / 3;
        self.current_frame += 1;
        if self.current_frame >= MAX_FRAMES_IN_FLIGHT {
            self.current_frame = 0;
        }
        // Advance TAA sample index for next frame
        self.taa_sample_index = (self.taa_sample_index + 1) % 8;
        Ok(())
    }

    pub fn wait_idle(&self) -> Result<()> {
        unsafe { self.context.device.device_wait_idle()? };
        Ok(())
    }

    pub fn stats(&self) -> RenderStats {
        self.stats
    }

    pub fn extent(&self) -> (u32, u32) {
        self.size
    }

    pub fn screenshot(&mut self) -> Result<()> {
        // Capture happens in `render` while the swapchain image is acquired.
        self.capture_requested = true;
        Ok(())
    }

    /// Copies the rendered swapchain image into host memory and writes a PNG.
    ///
    /// Called from `render` after the frame fence has been waited on and before
    /// the image is presented, so the image is still owned by the application
    /// and contains the frame that was just rendered.
    fn capture_image(&mut self, image_index: u32) -> Result<()> {
        if !self.frame.swapchain.transfer_src {
            anyhow::bail!(
                "the swapchain was not created with TRANSFER_SRC usage; screenshots are unsupported"
            );
        }
        use std::time::{SystemTime, UNIX_EPOCH};
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let filename = format!("screenshot_{timestamp}.png");

        let device = &self.context.device;
        let queue = self.context.graphics_queue;
        let image = self.frame.swapchain.images[image_index as usize];
        let extent = self.frame.swapchain.extent;
        let format = self.frame.swapchain.format;

        let buffer_size = (extent.width * extent.height * 4) as u64;
        let staging_buffer = GpuBuffer::new(
            &self.context.device,
            &self.context.instance,
            self.context.physical_device,
            buffer_size,
            vk::BufferUsageFlags::TRANSFER_DST,
            vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
        )?;

        let commands = ImmediateCommands::new(device, self.context.graphics_family, queue)?;
        commands.run(|cmd_buf| {
            let subresource = vk::ImageSubresourceRange {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                base_mip_level: 0,
                level_count: 1,
                base_array_layer: 0,
                layer_count: 1,
            };
            unsafe {
                // The render pass left the image in PRESENT_SRC_KHR. The
                // application still owns it, so transition it for the copy.
                let to_transfer = vk::ImageMemoryBarrier::default()
                    .src_access_mask(vk::AccessFlags::empty())
                    .dst_access_mask(vk::AccessFlags::TRANSFER_READ)
                    .old_layout(vk::ImageLayout::PRESENT_SRC_KHR)
                    .new_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
                    .image(image)
                    .subresource_range(subresource);
                device.cmd_pipeline_barrier(
                    cmd_buf,
                    vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
                    vk::PipelineStageFlags::TRANSFER,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    std::slice::from_ref(&to_transfer),
                );

                let copy_region = vk::BufferImageCopy::default()
                    .buffer_offset(0)
                    .buffer_row_length(extent.width)
                    .buffer_image_height(extent.height)
                    .image_subresource(vk::ImageSubresourceLayers {
                        aspect_mask: vk::ImageAspectFlags::COLOR,
                        mip_level: 0,
                        base_array_layer: 0,
                        layer_count: 1,
                    })
                    .image_offset(vk::Offset3D { x: 0, y: 0, z: 0 })
                    .image_extent(vk::Extent3D {
                        width: extent.width,
                        height: extent.height,
                        depth: 1,
                    });
                device.cmd_copy_image_to_buffer(
                    cmd_buf,
                    image,
                    vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                    staging_buffer.handle,
                    std::slice::from_ref(&copy_region),
                );

                let to_present = vk::ImageMemoryBarrier::default()
                    .src_access_mask(vk::AccessFlags::TRANSFER_READ)
                    .dst_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE)
                    .old_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
                    .new_layout(vk::ImageLayout::PRESENT_SRC_KHR)
                    .image(image)
                    .subresource_range(subresource);
                device.cmd_pipeline_barrier(
                    cmd_buf,
                    vk::PipelineStageFlags::TRANSFER,
                    vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    std::slice::from_ref(&to_present),
                );
            }
            Ok(())
        })?;

        let data = unsafe {
            let ptr = device.map_memory(
                staging_buffer.memory,
                0,
                buffer_size,
                vk::MemoryMapFlags::empty(),
            )?;
            let slice = std::slice::from_raw_parts(ptr as *const u8, buffer_size as usize);
            let vec = slice.to_vec();
            device.unmap_memory(staging_buffer.memory);
            vec
        };

        // Vulkan framebuffer row 0 is the top row, which is exactly the order
        // PNG expects; only the BGRA byte order may need swapping.
        let bgra = matches!(
            format,
            vk::Format::B8G8R8A8_UNORM | vk::Format::B8G8R8A8_SRGB
        );
        let mut rgba = vec![0u8; buffer_size as usize];
        let (src_pixels, _) = data.as_chunks::<4>();
        let (dst_pixels, _) = rgba.as_chunks_mut::<4>();
        for (src, dst) in src_pixels.iter().zip(dst_pixels.iter_mut()) {
            if bgra {
                dst[0] = src[2];
                dst[1] = src[1];
                dst[2] = src[0];
            } else {
                dst[0] = src[0];
                dst[1] = src[1];
                dst[2] = src[2];
            }
            dst[3] = src[3];
        }

        let mut file = std::fs::File::create(&filename)
            .with_context(|| format!("failed to create {filename}"))?;
        let mut encoder = png::Encoder::new(&mut file, extent.width, extent.height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder
            .write_header()
            .context("failed to write PNG header")?;
        writer
            .write_image_data(&rgba)
            .context("failed to write PNG image data")?;

        eprintln!("[engine-vulkan] screenshot saved to {filename}");
        Ok(())
    }

    fn upload_per_frame_data(&mut self, frame: &FrameData<'_>, _frame_index: usize) -> Result<()> {
        if let Some(atlas) = frame.ui_atlas.as_ref() {
            self.update_ui_atlas(atlas)?;
        }

        let (lights, selection) = LightUniformBuffer::from_nearest_with_hysteresis(
            &self.scene.lights,
            frame.camera.position,
            self.previous_light_selection.as_ref(),
        );
        self.light_buffer.write_pod(&lights)?;
        self.previous_light_selection = Some(selection);

        if frame.ui_vertices.len() > self.ui_capacity {
            let new_capacity = frame.ui_vertices.len().next_power_of_two();
            self.ui_buffer = GpuBuffer::host_visible(
                &self.context.device,
                &self.context.instance,
                self.context.physical_device,
                (std::mem::size_of::<UiVertex>() * new_capacity) as u64,
                vk::BufferUsageFlags::VERTEX_BUFFER,
            )?;
            self.ui_capacity = new_capacity;
        }
        if !frame.ui_vertices.is_empty() {
            self.ui_buffer.write_slice(frame.ui_vertices)?;
        }
        self.ui_vertex_count = frame.ui_vertices.len() as u32;
        Ok(())
    }

    /// Recreates or refreshes the R8 glyph atlas and keeps the UI descriptor
    /// set pointing at the current image view.
    fn update_ui_atlas(&mut self, atlas: &UiAtlasFrame<'_>) -> Result<()> {
        let width = atlas.width.max(1);
        let height = atlas.height.max(1);
        let recreate =
            atlas.full || self.font.extent.width != width || self.font.extent.height != height;
        if recreate {
            // Replacing the image invalidates its old view in `ui_set`, which
            // may still be referenced by frames in flight. Growth is rare, so
            // waiting for the device here is cheaper than per-frame sets.
            unsafe { self.context.device.device_wait_idle()? };
            self.font = GpuImage::texture_2d_r8(
                &self.context,
                &self.uploader,
                width,
                height,
                atlas.pixels,
            )?;
            descriptor::update_single(
                &self.context.device,
                self.ui_set,
                self.font.sampler,
                self.font.view,
                vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
            );
        } else {
            self.font
                .upload_r8(&self.context, &self.uploader, atlas.pixels)?;
        }
        Ok(())
    }

    fn record_shadow_pass(&mut self, frame_index: usize, light_view_projection: Mat4) -> Result<()> {
        let command_buffer = self.shadow_command_buffers[frame_index];
        let light = self.scene.primary_light;
        let light_bytes = light_view_projection.to_cols_array();

        let planes = extract_frustum_planes(light_view_projection);
        let visible: Vec<(vk::Buffer, u32)> = self
            .scene
            .meshes
            .iter()
            .filter(|mesh| frustum_aabb_intersect(&planes, &mesh.bounds))
            .map(|mesh| (mesh.buffer.handle, mesh.vertex_count))
            .collect();

        unsafe {
            self.context
                .device
                .reset_command_buffer(command_buffer, vk::CommandBufferResetFlags::empty())?;
            let begin = vk::CommandBufferBeginInfo::default();
            self.context
                .device
                .begin_command_buffer(command_buffer, &begin)?;

            let clear = [vk::ClearValue {
                depth_stencil: vk::ClearDepthStencilValue {
                    depth: 1.0,
                    stencil: 0,
                },
            }];
            let extent = vk::Extent2D {
                width: CSM_CASCADE_SIZE,
                height: CSM_CASCADE_SIZE,
            };
            let render_area = vk::Rect2D {
                offset: vk::Offset2D { x: 0, y: 0 },
                extent,
            };
            let viewport = vk::Viewport {
                x: 0.0,
                y: 0.0,
                width: extent.width as f32,
                height: extent.height as f32,
                min_depth: 0.0,
                max_depth: 1.0,
            };
            let scissor = render_area;

            let render_pass_begin = vk::RenderPassBeginInfo::default()
                .render_pass(self.shadow_render_pass.handle)
                .framebuffer(self.csm_shadow_target.framebuffers[0])
                .render_area(render_area)
                .clear_values(&clear);
            
            self.context.device.cmd_begin_render_pass(
                command_buffer,
                &render_pass_begin,
                vk::SubpassContents::INLINE,
            );
            self.context.device.cmd_bind_pipeline(
                command_buffer,
                vk::PipelineBindPoint::GRAPHICS,
                self.shadow_pipeline.handle,
            );
            self.context
                .device
                .cmd_set_viewport(command_buffer, 0, &[viewport]);
            self.context
                .device
                .cmd_set_scissor(command_buffer, 0, &[scissor]);
            
            // Push light VP matrix
            self.context.device.cmd_push_constants(
                command_buffer,
                self.shadow_pipeline.layout,
                vk::ShaderStageFlags::VERTEX,
                0,
                bytemuck::cast_slice(&light_bytes),
            );
            
            for (buffer, count) in &visible {
                self.context
                    .device
                    .cmd_bind_vertex_buffers(command_buffer, 0, &[*buffer], &[0]);
                self.context.device.cmd_draw(command_buffer, *count, 1, 0, 0);
            }
            self.context.device.cmd_end_render_pass(command_buffer);

            // Make the shadow map visible to the forward fragment shader.
            let barrier = vk::ImageMemoryBarrier::default()
                .old_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
                .new_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .image(self.csm_shadow_target.image.image)
                .subresource_range(vk::ImageSubresourceRange {
                    aspect_mask: vk::ImageAspectFlags::DEPTH,
                    base_mip_level: 0,
                    level_count: 1,
                    base_array_layer: 0,
                    layer_count: 1, // Single layer now
                })
                .src_access_mask(vk::AccessFlags::DEPTH_STENCIL_ATTACHMENT_WRITE)
                .dst_access_mask(vk::AccessFlags::SHADER_READ);
            self.context.device.cmd_pipeline_barrier(
                command_buffer,
                vk::PipelineStageFlags::LATE_FRAGMENT_TESTS,
                vk::PipelineStageFlags::FRAGMENT_SHADER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[barrier],
            );

            self.context.device.end_command_buffer(command_buffer)?;
        }

        Ok(())
    }

    fn record_main_pass(
        &mut self,
        command_buffer: vk::CommandBuffer,
        image_index: u32,
        frame: &FrameData<'_>,
    ) -> Result<()> {
        let extent = self.frame.swapchain.extent;
        let bloom_extent = self.frame.bloom_extent;

        // Apply TAA jitter to projection matrix
        let jitter = self.taa_jitter[self.taa_sample_index as usize % 8];
        let mut projection = frame.camera.projection;
        // Add jitter to projection (offset in NDC space)
        projection.w_axis.x += jitter[0] * 2.0 / extent.width as f32;
        projection.w_axis.y += jitter[1] * 2.0 / extent.height as f32;
        
        let projection_vk = vulkan_projection(projection);
        let view_projection = projection_vk * frame.camera.view;
        let light = self.scene.primary_light;
        let light_view_projection = vulkan_projection(light.view_projection());

        // Light direction points FROM light TO surface (target - position).
        let light_dir = (light.target - light.position).normalize_or_zero();
        let primary_color = light.color * light.intensity;
        
        // Compute CSM cascade splits and matrices
        let half_extent = light.shadow.ortho_half_extent;
        let near = light.shadow.near;
        let far = light.shadow.far;
        
        // PSSM (Practical Split Scheme) cascade splits
        // Using lambda = 0.95 for logarithmic bias
        let lambda = CSM_LAMBDA;
        let mut csm_splits = [0.0f32; 3];
        let mut cascade_vps = [Mat4::IDENTITY; 3];
        
        for i in 0..3 {
            // Logarithmic split
            let log_split = near * (far / near).powf((i + 1) as f32 / 3.0);
            // Uniform split
            let uniform_split = near + (far - near) * (i + 1) as f32 / 3.0;
            // PSSM blend
            let split = lambda * log_split + (1.0 - lambda) * uniform_split;
            csm_splits[i] = split;
            
            let cascade_half_extent = split;
            let cascade_near = if i == 0 { near } else { csm_splits[i - 1] };
            let cascade_far = csm_splits[i];
            
            // Orthographic projection for this cascade
            let cascade_proj = Mat4::orthographic_rh(
                -cascade_half_extent, cascade_half_extent,
                -cascade_half_extent, cascade_half_extent,
                cascade_near, cascade_far,
            );
            
            // Light view matrix
            let light_pos = light.position;
            let light_view = Mat4::look_at_rh(light_pos, light.target, Vec3::Y);
            
            cascade_vps[i] = cascade_proj * light_view;
        }

        let push = WorldPushConstants {
            mvp: view_projection.to_cols_array(),
            light_view_projection: light_view_projection.to_cols_array(),
            light_dir_he: [
                light_dir.x,
                light_dir.y,
                light_dir.z,
                light.shadow.ortho_half_extent,
            ],
            light_color: [
                primary_color.x,
                primary_color.y,
                primary_color.z,
                SUN_ANGULAR_DIAMETER,
            ],
            camera_position: [
                frame.camera.position.x,
                frame.camera.position.y,
                frame.camera.position.z,
                1.0,
            ],
            screen_and_debug: [
                extent.width as f32,
                extent.height as f32,
                frame.debug_view.as_u32() as f32,
                0.0,
            ],
            material: [self.scene.metallic, self.scene.roughness, 0.0, 0.0],
        };
        let push_bytes = bytemuck::bytes_of(&push);

        let camera_planes = extract_frustum_planes(view_projection);
        let visible: Vec<(vk::Buffer, u32)> = self
            .scene
            .meshes
            .iter()
            .filter(|mesh| frustum_aabb_intersect(&camera_planes, &mesh.bounds))
            .map(|mesh| (mesh.buffer.handle, mesh.vertex_count))
            .collect();
        self.stats.draw_calls = visible.len() as u32;

        let inverse_projection = projection.inverse();
        let ssao_push = SsaoPushConstants {
            projection: projection.to_cols_array(),
            inverse_projection: inverse_projection.to_cols_array(),
        };
        let ssao_bytes = bytemuck::bytes_of(&ssao_push);

        let full_viewport = vk::Viewport {
            x: 0.0,
            y: 0.0,
            width: extent.width as f32,
            height: extent.height as f32,
            min_depth: 0.0,
            max_depth: 1.0,
        };
        let full_scissor = vk::Rect2D {
            offset: vk::Offset2D { x: 0, y: 0 },
            extent,
        };
        let bloom_viewport = vk::Viewport {
            x: 0.0,
            y: 0.0,
            width: bloom_extent.width as f32,
            height: bloom_extent.height as f32,
            min_depth: 0.0,
            max_depth: 1.0,
        };
        let bloom_scissor = vk::Rect2D {
            offset: vk::Offset2D { x: 0, y: 0 },
            extent: bloom_extent,
        };

        unsafe {
            let begin = vk::CommandBufferBeginInfo::default();
            self.context
                .device
                .reset_command_buffer(command_buffer, vk::CommandBufferResetFlags::empty())?;
            self.context
                .device
                .begin_command_buffer(command_buffer, &begin)?;

            // 1. Scene -> HDR + depth + velocity.
            {
                let clears = [
                    vk::ClearValue {
                        color: vk::ClearColorValue {
                            float32: self.scene.clear_color,
                        },
                    },
                    vk::ClearValue {
                        color: vk::ClearColorValue {
                            float32: [0.0, 0.0, 0.0, 0.0],
                        },
                    },
                    vk::ClearValue {
                        depth_stencil: vk::ClearDepthStencilValue {
                            depth: 1.0,
                            stencil: 0,
                        },
                    },
                ];
                let begin = vk::RenderPassBeginInfo::default()
                    .render_pass(self.hdr_render_pass.handle)
                    .framebuffer(self.frame.hdr_framebuffer)
                    .render_area(full_scissor)
                    .clear_values(&clears);
                self.context.device.cmd_begin_render_pass(
                    command_buffer,
                    &begin,
                    vk::SubpassContents::INLINE,
                );
                self.context
                    .device
                    .cmd_set_viewport(command_buffer, 0, &[full_viewport]);
                self.context
                    .device
                    .cmd_set_scissor(command_buffer, 0, &[full_scissor]);

                // 1a. Sky pass (full-screen triangle)
                {
                    // Update accumulated time for sky animation
                    let elapsed = self.start_time.elapsed().as_secs_f32();

                    // Update sky descriptor set with current HDR image (read-only for sky)
                    // Actually sky doesn't need HDR input, it writes to it
                    // We need to update sky push constants
                    let light = self.scene.primary_light;
                    let light_dir = (light.target - light.position).normalize_or_zero();
                    let primary_color = light.color * light.intensity;

                    // Sky push constants
                    #[repr(C)]
                    #[derive(Clone, Copy, Pod, Zeroable)]
                    struct SkyPushConstants {
                        inv_proj: [f32; 16],
                        inv_view: [f32; 16],
                        camera_pos: [f32; 4],
                        light_dir: [f32; 4],
                        light_color: [f32; 4],
                        sky_params: [f32; 4],
                        atmosphere: [f32; 4],
                    }

                    let projection = vulkan_projection(frame.camera.projection);
                    let view = frame.camera.view;
                    let inv_proj = projection.inverse();
                    let inv_view = view.inverse();

                    let sky_push = SkyPushConstants {
                        inv_proj: inv_proj.to_cols_array(),
                        inv_view: inv_view.to_cols_array(),
                        camera_pos: [
                            frame.camera.position.x,
                            frame.camera.position.y,
                            frame.camera.position.z,
                            1.0,
                        ],
                        light_dir: [light_dir.x, light_dir.y, light_dir.z, SUN_ANGULAR_DIAMETER],
                        light_color: [primary_color.x, primary_color.y, primary_color.z, 1.0],
                        sky_params: [
                            elapsed, // time for cloud animation
                            0.0001,  // cloud speed
                            0.0005,  // cloud scale
                            0.0,
                        ],
                        atmosphere: [
                            1.0, // rayleigh scale
                            0.5, // mie scale
                            1.0, // exposure
                            1.0, // white point
                        ],
                    };

                    let sky_push_bytes = bytemuck::bytes_of(&sky_push);

                    self.context.device.cmd_bind_pipeline(
                        command_buffer,
                        vk::PipelineBindPoint::GRAPHICS,
                        self.sky_pipeline.handle,
                    );
                    self.context.device.cmd_bind_descriptor_sets(
                        command_buffer,
                        vk::PipelineBindPoint::GRAPHICS,
                        self.sky_pipeline.layout,
                        0,
                        &[self.sky_set],
                        &[],
                    );
                    self.context.device.cmd_push_constants(
                        command_buffer,
                        self.sky_pipeline.layout,
                        vk::ShaderStageFlags::FRAGMENT,
                        0,
                        sky_push_bytes,
                    );
                    // Draw full-screen triangle (3 vertices)
                    self.context.device.cmd_draw(command_buffer, 3, 1, 0, 0);
                }

                self.context.device.cmd_bind_pipeline(
                    command_buffer,
                    vk::PipelineBindPoint::GRAPHICS,
                    self.world_pipeline.handle,
                );
                self.context.device.cmd_bind_descriptor_sets(
                    command_buffer,
                    vk::PipelineBindPoint::GRAPHICS,
                    self.world_pipeline.layout,
                    0,
                    &[self.world_set],
                    &[],
                );
                self.context.device.cmd_push_constants(
                    command_buffer,
                    self.world_pipeline.layout,
                    vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT,
                    0,
                    push_bytes,
                );
                for (buffer, count) in &visible {
                    self.context.device.cmd_bind_vertex_buffers(
                        command_buffer,
                        0,
                        &[*buffer],
                        &[0],
                    );
                    self.context
                        .device
                        .cmd_draw(command_buffer, *count, 1, 0, 0);
                }
                self.context.device.cmd_end_render_pass(command_buffer);
            }

            // 2. SSAO from depth.
            {
                let clear = [vk::ClearValue {
                    color: vk::ClearColorValue {
                        float32: [1.0, 1.0, 1.0, 1.0],
                    },
                }];
                let begin = vk::RenderPassBeginInfo::default()
                    .render_pass(self.ssao_render_pass.handle)
                    .framebuffer(self.frame.ssao_a_framebuffer)
                    .render_area(bloom_scissor)
                    .clear_values(&clear);
                self.context.device.cmd_begin_render_pass(
                    command_buffer,
                    &begin,
                    vk::SubpassContents::INLINE,
                );
                self.context
                    .device
                    .cmd_set_viewport(command_buffer, 0, &[bloom_viewport]);
                self.context
                    .device
                    .cmd_set_scissor(command_buffer, 0, &[bloom_scissor]);
                self.context.device.cmd_bind_pipeline(
                    command_buffer,
                    vk::PipelineBindPoint::GRAPHICS,
                    self.ssao_pipeline.handle,
                );
                self.context.device.cmd_bind_descriptor_sets(
                    command_buffer,
                    vk::PipelineBindPoint::GRAPHICS,
                    self.ssao_pipeline.layout,
                    0,
                    &[self.ssao_set],
                    &[],
                );
                self.context.device.cmd_push_constants(
                    command_buffer,
                    self.ssao_pipeline.layout,
                    vk::ShaderStageFlags::FRAGMENT,
                    0,
                    ssao_bytes,
                );
                self.context.device.cmd_draw(command_buffer, 3, 1, 0, 0);
                self.context.device.cmd_end_render_pass(command_buffer);
            }

            self.ssao_blur_pass(
                command_buffer,
                self.frame.ssao_b_framebuffer,
                self.ssao_blur_pipeline.handle,
                self.ssao_blur_pipeline.layout,
                self.ssao_blur_sets[0],
                [1.0, 0.0],
                bloom_viewport,
                bloom_scissor,
            );
            self.ssao_blur_pass(
                command_buffer,
                self.frame.ssao_a_framebuffer,
                self.ssao_blur_pipeline.handle,
                self.ssao_blur_pipeline.layout,
                self.ssao_blur_sets[1],
                [0.0, 1.0],
                bloom_viewport,
                bloom_scissor,
            );

            // 3. Bloom bright + separable blur.
            {
                let clear = [vk::ClearValue {
                    color: vk::ClearColorValue {
                        float32: [0.0, 0.0, 0.0, 1.0],
                    },
                }];
                let begin = vk::RenderPassBeginInfo::default()
                    .render_pass(self.bloom_render_pass.handle)
                    .framebuffer(self.frame.bloom_a_framebuffer)
                    .render_area(bloom_scissor)
                    .clear_values(&clear);
                self.context.device.cmd_begin_render_pass(
                    command_buffer,
                    &begin,
                    vk::SubpassContents::INLINE,
                );
                self.context
                    .device
                    .cmd_set_viewport(command_buffer, 0, &[bloom_viewport]);
                self.context
                    .device
                    .cmd_set_scissor(command_buffer, 0, &[bloom_scissor]);
                self.context.device.cmd_bind_pipeline(
                    command_buffer,
                    vk::PipelineBindPoint::GRAPHICS,
                    self.bright_pipeline.handle,
                );
self.context.device.cmd_bind_descriptor_sets(
                    command_buffer,
                    vk::PipelineBindPoint::GRAPHICS,
                    self.post_pipeline.layout,
                    0,
                    &[self.post_set],
                    &[],
                );

                // Push exposure constant for auto-exposure
                #[repr(C)]
                #[derive(Clone, Copy, Pod, Zeroable)]
                struct PostConstants {
                    exposure: f32,
                    bloom_strength: f32,
                    ssao_strength: f32,
                    ssr_strength: f32,
                }
                let post_constants = PostConstants {
                    exposure: self.ae_exposure,
                    bloom_strength: 1.0,
                    ssao_strength: 1.0,
                    ssr_strength: 1.0,
                };
                self.context.device.cmd_push_constants(
                    command_buffer,
                    self.post_pipeline.layout,
                    vk::ShaderStageFlags::FRAGMENT,
                    0,
                    bytemuck::bytes_of(&post_constants),
                );

                self.context.device.cmd_draw(command_buffer, 3, 1, 0, 0);
                self.context.device.cmd_end_render_pass(command_buffer);
            }

            self.bloom_blur_pass(
                command_buffer,
                self.frame.bloom_b_framebuffer,
                self.blur_sets[0],
                [1.0, 0.0],
                bloom_viewport,
                bloom_scissor,
            );
            self.bloom_blur_pass(
                command_buffer,
                self.frame.bloom_a_framebuffer,
                self.blur_sets[1],
                [0.0, 1.0],
                bloom_viewport,
                bloom_scissor,
            );

            // 4. SSR: Screen-space reflections at half-res.
            {
                let ssr_extent = self.frame.bloom_extent;
                let ssr_viewport = vk::Viewport {
                    x: 0.0,
                    y: 0.0,
                    width: ssr_extent.width as f32,
                    height: ssr_extent.height as f32,
                    min_depth: 0.0,
                    max_depth: 1.0,
                };
                let ssr_scissor = vk::Rect2D {
                    offset: vk::Offset2D { x: 0, y: 0 },
                    extent: ssr_extent,
                };

                // SSR pass
                let clears = [
                    vk::ClearValue {
                        color: vk::ClearColorValue {
                            float32: [0.0, 0.0, 0.0, 1.0],
                        },
                    },
                ];
                let begin = vk::RenderPassBeginInfo::default()
                    .render_pass(self.ssr_render_pass.handle)
                    .framebuffer(self.frame.ssr_framebuffer)
                    .render_area(ssr_scissor)
                    .clear_values(&clears);
                self.context.device.cmd_begin_render_pass(
                    command_buffer,
                    &begin,
                    vk::SubpassContents::INLINE,
                );
                self.context
                    .device
                    .cmd_set_viewport(command_buffer, 0, &[ssr_viewport]);
                self.context
                    .device
                    .cmd_set_scissor(command_buffer, 0, &[ssr_scissor]);
                self.context.device.cmd_bind_pipeline(
                    command_buffer,
                    vk::PipelineBindPoint::GRAPHICS,
                    self.ssr_pipeline.handle,
                );
                self.context.device.cmd_bind_descriptor_sets(
                    command_buffer,
                    vk::PipelineBindPoint::GRAPHICS,
                    self.ssr_pipeline.layout,
                    0,
                    &[self.ssr_set],
                    &[],
                );

                // Update SSR descriptor set
                descriptor::update_ssr(
                    &self.context.device,
                    self.ssr_set,
                    (self.frame.hdr.sampler, self.frame.hdr.view),
                    (self.frame.depth.sampler, self.frame.depth.view),
                    // Normal buffer not available yet - use depth for now
                    (self.frame.depth.sampler, self.frame.depth.view),
                    (self.frame.velocity.sampler, self.frame.velocity.view),
                    (self.ibl_irradiance.sampler, self.ibl_irradiance.view),
                    (self.ibl_prefiltered.sampler, self.ibl_prefiltered.view),
                );

                // SSR push constants
                let projection = vulkan_projection(frame.camera.projection);
                let view = frame.camera.view;
                let inv_proj = projection.inverse();
                let inv_view = view.inverse();
                #[repr(C)]
                #[derive(Clone, Copy, Pod, Zeroable)]
                struct SSRConstants {
                    inv_view: [f32; 16],
                    inv_proj: [f32; 16],
                    screen_size: [f32; 2],
                    inv_screen_size: [f32; 2],
                    camera_pos: [f32; 4],
                    max_distance: f32,
                    thickness: f32,
                    max_steps: i32,
                    roughness_cutoff: f32,
                    fade_start: f32,
                    fade_end: f32,
                    enable_temporal: i32,
                    temporal_weight: f32,
                }
                let ssr_constants = SSRConstants {
                    inv_view: inv_view.to_cols_array(),
                    inv_proj: inv_proj.to_cols_array(),
                    screen_size: [ssr_extent.width as f32, ssr_extent.height as f32],
                    inv_screen_size: [1.0 / ssr_extent.width as f32, 1.0 / ssr_extent.height as f32],
                    camera_pos: [
                        frame.camera.position.x,
                        frame.camera.position.y,
                        frame.camera.position.z,
                        1.0,
                    ],
                    max_distance: 100.0,
                    thickness: 0.05,
                    max_steps: 64,
                    roughness_cutoff: 0.4,
                    fade_start: 0.1,
                    fade_end: 0.02,
                    enable_temporal: 1,
                    temporal_weight: 0.9,
                };
                self.context.device.cmd_push_constants(
                    command_buffer,
                    self.ssr_pipeline.layout,
                    vk::ShaderStageFlags::FRAGMENT,
                    0,
                    bytemuck::bytes_of(&ssr_constants),
                );
                self.context.device.cmd_draw(command_buffer, 3, 1, 0, 0);
                self.context.device.cmd_end_render_pass(command_buffer);

                // SSR horizontal blur
                self.ssr_blur_pass(
                    command_buffer,
                    self.frame.ssr_blur_framebuffer,
                    self.ssr_blur_pipeline.handle,
                    self.ssr_blur_pipeline.layout,
                    self.ssr_blur_set,
                    [1.0, 0.0],
                    ssr_viewport,
                    ssr_scissor,
                );
                // SSR vertical blur
                self.ssr_blur_pass(
                    command_buffer,
                    self.frame.ssr_framebuffer,
                    self.ssr_blur_pipeline.handle,
                    self.ssr_blur_pipeline.layout,
                    self.ssr_blur_set,
                    [0.0, 1.0],
                    ssr_viewport,
                    ssr_scissor,
                );
            }

            // Auto-exposure: luminance downsample + resolve
            {
                // 1. Luminance downsample (full-res HDR -> 1x1 log luminance)
                let clears = [
                    vk::ClearValue {
                        color: vk::ClearColorValue {
                            float32: [0.0, 0.0, 0.0, 1.0],
                        },
                    },
                ];
                let begin = vk::RenderPassBeginInfo::default()
                    .render_pass(self.auto_exposure_render_pass.handle)
                    .framebuffer(self.frame.ae_luminance_framebuffer)
                    .render_area(vk::Rect2D {
                        offset: vk::Offset2D { x: 0, y: 0 },
                        extent: vk::Extent2D { width: 1, height: 1 },
                    })
                    .clear_values(&clears);
                self.context.device.cmd_begin_render_pass(
                    command_buffer,
                    &begin,
                    vk::SubpassContents::INLINE,
                );
                self.context.device.cmd_set_viewport(command_buffer, 0, &[vk::Viewport {
                    x: 0.0, y: 0.0, width: 1.0, height: 1.0, min_depth: 0.0, max_depth: 1.0
                }]);
                self.context.device.cmd_set_scissor(command_buffer, 0, &[vk::Rect2D {
                    offset: vk::Offset2D { x: 0, y: 0 },
                    extent: vk::Extent2D { width: 1, height: 1 },
                }]);
                self.context.device.cmd_bind_pipeline(
                    command_buffer,
                    vk::PipelineBindPoint::GRAPHICS,
                    self.ae_pipeline.handle,
                );
                self.context.device.cmd_bind_descriptor_sets(
                    command_buffer,
                    vk::PipelineBindPoint::GRAPHICS,
                    self.ae_pipeline.layout,
                    0,
                    &[self.ae_set],
                    &[],
                );
                descriptor::update_single(
                    &self.context.device,
                    self.ae_set,
                    self.frame.hdr.sampler,
                    self.frame.hdr.view,
                    vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                );
                #[repr(C)]
                #[derive(Clone, Copy, Pod, Zeroable)]
                struct AEPushConstants {
                    inv_screen_size: [f32; 2],
                    sample_count: i32,
                    _pad: i32,
                }
                let ae_constants = AEPushConstants {
                    inv_screen_size: [1.0 / extent.width as f32, 1.0 / extent.height as f32],
                    sample_count: (extent.width * extent.height) as i32,
                    _pad: 0,
                };
                self.context.device.cmd_push_constants(
                    command_buffer,
                    self.ae_pipeline.layout,
                    vk::ShaderStageFlags::FRAGMENT,
                    0,
                    bytemuck::bytes_of(&ae_constants),
                );
                self.context.device.cmd_draw(command_buffer, 3, 1, 0, 0);
                self.context.device.cmd_end_render_pass(command_buffer);

                // 2. Auto-exposure resolve (1x1 luminance -> exposure)
                let begin = vk::RenderPassBeginInfo::default()
                    .render_pass(self.auto_exposure_render_pass.handle)
                    .framebuffer(self.frame.ae_luminance_framebuffer)
                    .render_area(vk::Rect2D {
                        offset: vk::Offset2D { x: 0, y: 0 },
                        extent: vk::Extent2D { width: 1, height: 1 },
                    })
                    .clear_values(&clears);
                self.context.device.cmd_begin_render_pass(
                    command_buffer,
                    &begin,
                    vk::SubpassContents::INLINE,
                );
                self.context.device.cmd_set_viewport(command_buffer, 0, &[vk::Viewport {
                    x: 0.0, y: 0.0, width: 1.0, height: 1.0, min_depth: 0.0, max_depth: 1.0
                }]);
                self.context.device.cmd_set_scissor(command_buffer, 0, &[vk::Rect2D {
                    offset: vk::Offset2D { x: 0, y: 0 },
                    extent: vk::Extent2D { width: 1, height: 1 },
                }]);
                self.context.device.cmd_bind_pipeline(
                    command_buffer,
                    vk::PipelineBindPoint::GRAPHICS,
                    self.ae_resolve_pipeline.handle,
                );
                self.context.device.cmd_bind_descriptor_sets(
                    command_buffer,
                    vk::PipelineBindPoint::GRAPHICS,
                    self.ae_resolve_pipeline.layout,
                    0,
                    &[self.ae_resolve_set],
                    &[],
                );
                descriptor::update_single(
                    &self.context.device,
                    self.ae_resolve_set,
                    self.frame.ae_luminance.sampler,
                    self.frame.ae_luminance.view,
                    vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
                );
                #[repr(C)]
                #[derive(Clone, Copy, Pod, Zeroable)]
                struct AEResolveConstants {
                    key: f32,
                    min_exposure: f32,
                    max_exposure: f32,
                    adapt_speed_up: f32,
                    adapt_speed_down: f32,
                    delta_time: f32,
                    prev_exposure: f32,
                    prev_avg_log_lum: f32,
                }
                let ae_resolve_constants = AEResolveConstants {
                    key: self.ae_key,
                    min_exposure: self.ae_min_exposure,
                    max_exposure: self.ae_max_exposure,
                    adapt_speed_up: self.ae_adapt_speed_up,
                    adapt_speed_down: self.ae_adapt_speed_down,
                    delta_time: 1.0 / 60.0, // TODO: actual delta time
                    prev_exposure: self.ae_exposure,
                    prev_avg_log_lum: self.ae_avg_log_lum,
                };
                self.context.device.cmd_push_constants(
                    command_buffer,
                    self.ae_resolve_pipeline.layout,
                    vk::ShaderStageFlags::FRAGMENT,
                    0,
                    bytemuck::bytes_of(&ae_resolve_constants),
                );
                self.context.device.cmd_draw(command_buffer, 3, 1, 0, 0);
                self.context.device.cmd_end_render_pass(command_buffer);
            }

            // 5. Composite -> composite_target (for TAA).
            {
                let clears = [
                    vk::ClearValue {
                        color: vk::ClearColorValue {
                            float32: [0.0, 0.0, 0.0, 1.0],
                        },
                    },
                    vk::ClearValue {
                        depth_stencil: vk::ClearDepthStencilValue {
                            depth: 1.0,
                            stencil: 0,
                        },
                    },
                ];
                let begin = vk::RenderPassBeginInfo::default()
                    .render_pass(self.swapchain_render_pass.handle)
                    .framebuffer(self.frame.composite_framebuffer)
                    .render_area(full_scissor)
                    .clear_values(&clears);
                self.context.device.cmd_begin_render_pass(
                    command_buffer,
                    &begin,
                    vk::SubpassContents::INLINE,
                );
                self.context
                    .device
                    .cmd_set_viewport(command_buffer, 0, &[full_viewport]);
                self.context
                    .device
                    .cmd_set_scissor(command_buffer, 0, &[full_scissor]);
                self.context.device.cmd_bind_pipeline(
                    command_buffer,
                    vk::PipelineBindPoint::GRAPHICS,
                    self.post_pipeline.handle,
                );

                // Update composite descriptor set with SSR
                descriptor::update_composite(
                    &self.context.device,
                    self.post_set,
                    (self.frame.hdr.sampler, self.frame.hdr.view),
                    (self.frame.bloom_a.sampler, self.frame.bloom_a.view),
                    (self.frame.ssao_a.sampler, self.frame.ssao_a.view),
                    (self.frame.ssr_target.sampler, self.frame.ssr_target.view),
                );

                self.context.device.cmd_bind_descriptor_sets(
                    command_buffer,
                    vk::PipelineBindPoint::GRAPHICS,
                    self.post_pipeline.layout,
                    0,
                    &[self.post_set],
                    &[],
                );
                self.context.device.cmd_draw(command_buffer, 3, 1, 0, 0);

                // Note: UI is rendered after TAA resolve, on the swapchain image
                self.context.device.cmd_end_render_pass(command_buffer);
            }

            // 5. TAA Resolve: composite_target + history + velocity + depth -> history buffer
            {
                let history_index = self.frame.history_index;
                let (history_read, history_write) = if history_index == 0 {
                    (&self.frame.history_a, &self.frame.history_b)
                } else {
                    (&self.frame.history_b, &self.frame.history_a)
                };
                let history_write_fb = if history_index == 0 {
                    self.frame.history_b_framebuffer
                } else {
                    self.frame.history_a_framebuffer
                };

                let clears = [
                    vk::ClearValue {
                        color: vk::ClearColorValue {
                            float32: [0.0, 0.0, 0.0, 1.0],
                        },
                    },
                ];
                let begin = vk::RenderPassBeginInfo::default()
                    .render_pass(self.taa_render_pass.handle)
                    .framebuffer(history_write_fb)
                    .render_area(full_scissor)
                    .clear_values(&clears);
                self.context.device.cmd_begin_render_pass(
                    command_buffer,
                    &begin,
                    vk::SubpassContents::INLINE,
                );
                self.context
                    .device
                    .cmd_set_viewport(command_buffer, 0, &[full_viewport]);
                self.context
                    .device
                    .cmd_set_scissor(command_buffer, 0, &[full_scissor]);
                self.context.device.cmd_bind_pipeline(
                    command_buffer,
                    vk::PipelineBindPoint::GRAPHICS,
                    self.taa_pipeline.handle,
                );
                self.context.device.cmd_bind_descriptor_sets(
                    command_buffer,
                    vk::PipelineBindPoint::GRAPHICS,
                    self.taa_pipeline.layout,
                    0,
                    &[self.taa_set],
                    &[],
                );

                // Update TAA descriptor set with current frame resources
                // Binding 0: composite_target (current frame color)
                // Binding 1: history_read (previous TAA result)
                // Binding 2: velocity buffer
                // Binding 3: depth buffer
                descriptor::update_taa(
                    &self.context.device,
                    self.taa_set,
                    (self.frame.composite_target.sampler, self.frame.composite_target.view),
                    (history_read.sampler, history_read.view),
                    (self.frame.velocity.sampler, self.frame.velocity.view),
                    (self.frame.depth.sampler, self.frame.depth.view),
                );

                // TAA push constants
                let jitter = self.taa_jitter[self.taa_sample_index as usize % 8];
                #[repr(C)]
                #[derive(Clone, Copy, Pod, Zeroable)]
                struct TAAConstants {
                    jitter: [f32; 2],
                    inv_screen_size: [f32; 2],
                    screen_size: [f32; 2],
                    history_weight: f32,
                    clamp_strength: f32,
                    _pad: [f32; 2],
                }
                let taa_constants = TAAConstants {
                    jitter,
                    inv_screen_size: [1.0 / extent.width as f32, 1.0 / extent.height as f32],
                    screen_size: [extent.width as f32, extent.height as f32],
                    history_weight: 0.9,
                    clamp_strength: 0.1,
                    _pad: [0.0, 0.0],
                };
                self.context.device.cmd_push_constants(
                    command_buffer,
                    self.taa_pipeline.layout,
                    vk::ShaderStageFlags::FRAGMENT,
                    0,
                    bytemuck::bytes_of(&taa_constants),
                );

                self.context.device.cmd_draw(command_buffer, 3, 1, 0, 0);
                self.context.device.cmd_end_render_pass(command_buffer);

                // Flip history index for next frame
                self.frame.history_index = 1 - self.frame.history_index;
            }

            // 7. Volumetric Lighting: screen-space light shafts (optional, can be toggled)
            if self.volumetric_enabled {
                let history_index = self.frame.history_index;
                let history_read = if history_index == 0 {
                    &self.frame.history_a
                } else {
                    &self.frame.history_b
                };
                
                let clears = [
                    vk::ClearValue {
                        color: vk::ClearColorValue {
                            float32: [0.0, 0.0, 0.0, 1.0],
                        },
                    },
                ];
                let begin = vk::RenderPassBeginInfo::default()
                    .render_pass(self.volumetric_render_pass.handle)
                    .framebuffer(self.frame.volumetric_framebuffer)
                    .render_area(full_scissor)
                    .clear_values(&clears);
                self.context.device.cmd_begin_render_pass(
                    command_buffer,
                    &begin,
                    vk::SubpassContents::INLINE,
                );
                self.context
                    .device
                    .cmd_set_viewport(command_buffer, 0, &[full_viewport]);
                self.context
                    .device
                    .cmd_set_scissor(command_buffer, 0, &[full_scissor]);
                self.context.device.cmd_bind_pipeline(
                    command_buffer,
                    vk::PipelineBindPoint::GRAPHICS,
                    self.volumetric_pipeline.handle,
                );
                self.context.device.cmd_bind_descriptor_sets(
                    command_buffer,
                    vk::PipelineBindPoint::GRAPHICS,
                    self.volumetric_pipeline.layout,
                    0,
                    &[self.volumetric_set],
                    &[],
                );

                // Update volumetric descriptor set
                descriptor::update_volumetric(
                    &self.context.device,
                    self.volumetric_set,
                    (history_read.sampler, history_read.view),
                    (self.frame.depth.sampler, self.frame.depth.view),
                    (self.csm_shadow_target.image.sampler, self.csm_shadow_target.image.view),
                    (self.frame.velocity.sampler, self.frame.velocity.view),
                );

                // Volumetric push constants
                let light = self.scene.primary_light;
                let light_dir = (light.target - light.position).normalize_or_zero();
                let projection = vulkan_projection(frame.camera.projection);
                let view = frame.camera.view;
                let inv_proj = projection.inverse();
                let inv_view = view.inverse();
                let camera_pos = frame.camera.position;
                
                // CSM data for volumetric
                let half_extent = light.shadow.ortho_half_extent;
                let near = light.shadow.near;
                let far = light.shadow.far;
                let lambda = CSM_LAMBDA;
                let mut csm_splits = [0.0f32; 3];
                let mut cascade_vps = [Mat4::IDENTITY; 3];
                
                // Compute light view matrix once (outside the loop)
                let light_pos = light.position;
                let light_view = Mat4::look_at_rh(light_pos, light.target, Vec3::Y);
                
                for i in 0..3 {
                    let log_split = near * (far / near).powf((i + 1) as f32 / 3.0);
                    let uniform_split = near + (far - near) * (i + 1) as f32 / 3.0;
                    csm_splits[i] = lambda * log_split + (1.0 - lambda) * uniform_split;
                    
                    let cascade_half_extent = csm_splits[i];
                    let cascade_near = if i == 0 { near } else { csm_splits[i - 1] };
                    let cascade_far = csm_splits[i];
                    
                    let cascade_proj = Mat4::orthographic_rh(
                        -cascade_half_extent, cascade_half_extent,
                        -cascade_half_extent, cascade_half_extent,
                        cascade_near, cascade_far,
                    );
                    let light_pos = light.position;
                    let light_view = Mat4::look_at_rh(light_pos, light.target, Vec3::Y);
                    cascade_vps[i] = cascade_proj * light_view;
                }

#[repr(C)]
                #[derive(Clone, Copy, Pod, Zeroable)]
                struct VolumetricConstants {
                    inv_view: [f32; 16],
                    inv_proj: [f32; 16],
                    light_view: [f32; 16],
                    light_dir: [f32; 4],
                    max_distance: f32,
                    density: f32,
                    csm_splits: [f32; 3],
                }
                let volumetric_constants = VolumetricConstants {
                    inv_view: inv_view.to_cols_array(),
                    inv_proj: inv_proj.to_cols_array(),
                    light_view: light_view.to_cols_array(),
                    light_dir: [light_dir.x, light_dir.y, light_dir.z, 0.0],
                    max_distance: 200.0,
                    density: self.volumetric_density,
                    csm_splits,
                };
                self.context.device.cmd_push_constants(
                    command_buffer,
                    self.volumetric_pipeline.layout,
                    vk::ShaderStageFlags::FRAGMENT,
                    0,
                    bytemuck::bytes_of(&volumetric_constants),
                );

                self.context.device.cmd_draw(command_buffer, 3, 1, 0, 0);
                self.context.device.cmd_end_render_pass(command_buffer);
            }

            // 8. Copy to swapchain + UI (use volumetric target if enabled, else history)
            {
                let clears = [
                    vk::ClearValue {
                        color: vk::ClearColorValue {
                            float32: [0.0, 0.0, 0.0, 1.0],
                        },
                    },
                    vk::ClearValue {
                        depth_stencil: vk::ClearDepthStencilValue {
                            depth: 1.0,
                            stencil: 0,
                        },
                    },
                ];
                let begin = vk::RenderPassBeginInfo::default()
                    .render_pass(self.swapchain_render_pass.handle)
                    .framebuffer(self.frame.swapchain_framebuffers[image_index as usize])
                    .render_area(full_scissor)
                    .clear_values(&clears);
                self.context.device.cmd_begin_render_pass(
                    command_buffer,
                    &begin,
                    vk::SubpassContents::INLINE,
                );
                self.context
                    .device
                    .cmd_set_viewport(command_buffer, 0, &[full_viewport]);
                self.context
                    .device
                    .cmd_set_scissor(command_buffer, 0, &[full_scissor]);
                
                // Draw to swapchain (use volumetric target if enabled, else history buffer)
                self.context.device.cmd_bind_pipeline(
                    command_buffer,
                    vk::PipelineBindPoint::GRAPHICS,
                    self.post_pipeline.handle, // Reuse post pipeline for simple blit
                );
                
                let source_image = if self.volumetric_enabled {
                    &self.frame.volumetric_target
                } else {
                    let history_index = self.frame.history_index;
                    if history_index == 0 { &self.frame.history_a } else { &self.frame.history_b }
                };
                
                descriptor::update_composite(
                    &self.context.device,
                    self.post_set,
                    (source_image.sampler, source_image.view),
                    (source_image.sampler, source_image.view), // bloom not used for blit
                    (source_image.sampler, source_image.view), // ssao not used for blit
                    (source_image.sampler, source_image.view), // ssr not used for blit
                );
                self.context.device.cmd_bind_descriptor_sets(
                    command_buffer,
                    vk::PipelineBindPoint::GRAPHICS,
                    self.post_pipeline.layout,
                    0,
                    &[self.post_set],
                    &[],
                );
                self.context.device.cmd_draw(command_buffer, 3, 1, 0, 0);

                // Render UI on top
                if self.ui_vertex_count > 0 {
                    self.context.device.cmd_bind_pipeline(
                        command_buffer,
                        vk::PipelineBindPoint::GRAPHICS,
                        self.ui_pipeline.handle,
                    );
                    self.context.device.cmd_bind_descriptor_sets(
                        command_buffer,
                        vk::PipelineBindPoint::GRAPHICS,
                        self.ui_pipeline.layout,
                        0,
                        &[self.ui_set],
                        &[],
                    );
                    self.context.device.cmd_bind_vertex_buffers(
                        command_buffer,
                        0,
                        &[self.ui_buffer.handle],
                        &[0],
                    );
                    self.context
                        .device
                        .cmd_draw(command_buffer, self.ui_vertex_count, 1, 0, 0);
                }
                self.context.device.cmd_end_render_pass(command_buffer);
            }

            self.context.device.end_command_buffer(command_buffer)?;
        }

        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn ssao_blur_pass(
        &self,
        command_buffer: vk::CommandBuffer,
        framebuffer: vk::Framebuffer,
        pipeline: vk::Pipeline,
        layout: vk::PipelineLayout,
        descriptor_set: vk::DescriptorSet,
        direction: [f32; 2],
        viewport: vk::Viewport,
        scissor: vk::Rect2D,
    ) {
        let clear = [vk::ClearValue {
            color: vk::ClearColorValue {
                float32: [1.0, 1.0, 1.0, 1.0],
            },
        }];
        let begin = vk::RenderPassBeginInfo::default()
            .render_pass(self.ssao_render_pass.handle)
            .framebuffer(framebuffer)
            .render_area(scissor)
            .clear_values(&clear);
        unsafe {
            self.context.device.cmd_begin_render_pass(
                command_buffer,
                &begin,
                vk::SubpassContents::INLINE,
            );
            self.context
                .device
                .cmd_set_viewport(command_buffer, 0, &[viewport]);
            self.context
                .device
                .cmd_set_scissor(command_buffer, 0, &[scissor]);
            self.context.device.cmd_bind_pipeline(
                command_buffer,
                vk::PipelineBindPoint::GRAPHICS,
                pipeline,
            );
            self.context.device.cmd_bind_descriptor_sets(
                command_buffer,
                vk::PipelineBindPoint::GRAPHICS,
                layout,
                0,
                &[descriptor_set],
                &[],
            );
            self.context.device.cmd_push_constants(
                command_buffer,
                layout,
                vk::ShaderStageFlags::FRAGMENT,
                0,
                bytemuck::cast_slice(&direction),
            );
            self.context.device.cmd_draw(command_buffer, 3, 1, 0, 0);
            self.context.device.cmd_end_render_pass(command_buffer);
        }
    }

    fn bloom_blur_pass(
        &self,
        command_buffer: vk::CommandBuffer,
        framebuffer: vk::Framebuffer,
        descriptor_set: vk::DescriptorSet,
        direction: [f32; 2],
        viewport: vk::Viewport,
        scissor: vk::Rect2D,
    ) {
        let clear = [vk::ClearValue {
            color: vk::ClearColorValue {
                float32: [0.0, 0.0, 0.0, 1.0],
            },
        }];
        let begin = vk::RenderPassBeginInfo::default()
            .render_pass(self.bloom_render_pass.handle)
            .framebuffer(framebuffer)
            .render_area(scissor)
            .clear_values(&clear);
        unsafe {
            self.context.device.cmd_begin_render_pass(
                command_buffer,
                &begin,
                vk::SubpassContents::INLINE,
            );
            self.context
                .device
                .cmd_set_viewport(command_buffer, 0, &[viewport]);
            self.context
                .device
                .cmd_set_scissor(command_buffer, 0, &[scissor]);
            self.context.device.cmd_bind_pipeline(
                command_buffer,
                vk::PipelineBindPoint::GRAPHICS,
                self.blur_pipeline.handle,
            );
            self.context.device.cmd_bind_descriptor_sets(
                command_buffer,
                vk::PipelineBindPoint::GRAPHICS,
                self.blur_pipeline.layout,
                0,
                &[descriptor_set],
                &[],
            );
            self.context.device.cmd_push_constants(
                command_buffer,
                self.blur_pipeline.layout,
                vk::ShaderStageFlags::FRAGMENT,
                0,
                bytemuck::cast_slice(&direction),
            );
            self.context.device.cmd_draw(command_buffer, 3, 1, 0, 0);
            self.context.device.cmd_end_render_pass(command_buffer);
        }
    }

    fn ssr_blur_pass(
        &self,
        command_buffer: vk::CommandBuffer,
        framebuffer: vk::Framebuffer,
        pipeline: vk::Pipeline,
        layout: vk::PipelineLayout,
        descriptor_set: vk::DescriptorSet,
        direction: [f32; 2],
        viewport: vk::Viewport,
        scissor: vk::Rect2D,
    ) {
        let clear = [vk::ClearValue {
            color: vk::ClearColorValue {
                float32: [0.0, 0.0, 0.0, 1.0],
            },
        }];
        let begin = vk::RenderPassBeginInfo::default()
            .render_pass(self.ssr_render_pass.handle)
            .framebuffer(framebuffer)
            .render_area(scissor)
            .clear_values(&clear);
        unsafe {
            self.context.device.cmd_begin_render_pass(
                command_buffer,
                &begin,
                vk::SubpassContents::INLINE,
            );
            self.context
                .device
                .cmd_set_viewport(command_buffer, 0, &[viewport]);
            self.context
                .device
                .cmd_set_scissor(command_buffer, 0, &[scissor]);
            self.context.device.cmd_bind_pipeline(
                command_buffer,
                vk::PipelineBindPoint::GRAPHICS,
                pipeline,
            );
            self.context.device.cmd_bind_descriptor_sets(
                command_buffer,
                vk::PipelineBindPoint::GRAPHICS,
                layout,
                0,
                &[descriptor_set],
                &[],
            );
            #[repr(C)]
            #[derive(Clone, Copy, Pod, Zeroable)]
            struct SSRBlurConstants {
                direction: [f32; 2],
                inv_screen_size: [f32; 2],
                depth_threshold: f32,
                normal_threshold: f32,
                radius: i32,
                _pad: i32,
            }
            let blur_constants = SSRBlurConstants {
                direction,
                inv_screen_size: [1.0 / self.frame.bloom_extent.width as f32, 1.0 / self.frame.bloom_extent.height as f32],
                depth_threshold: 0.1,
                normal_threshold: 0.3,
                radius: 5,
                _pad: 0,
            };
            self.context.device.cmd_push_constants(
                command_buffer,
                layout,
                vk::ShaderStageFlags::FRAGMENT,
                0,
                bytemuck::bytes_of(&blur_constants),
            );
            self.context.device.cmd_draw(command_buffer, 3, 1, 0, 0);
            self.context.device.cmd_end_render_pass(command_buffer);
        }
    }

    fn recreate_swapchain(&mut self) -> Result<()> {
        unsafe { self.context.device.device_wait_idle()? };

        if self.size.0 == 0 || self.size.1 == 0 {
            return Ok(());
        }

        let new_frame = SwapchainFrame::new(
            &self.context,
            self.size,
            self.frame.swapchain.format,
            self.hdr_render_pass.handle,
            self.bloom_render_pass.handle,
            self.ssao_render_pass.handle,
            self.swapchain_render_pass.handle,
            self.taa_render_pass.handle,
            self.ssr_render_pass.handle,
            self.auto_exposure_render_pass.handle,
            self.volumetric_render_pass.handle,
            self.frame.swapchain.handle,
            self.vsync,
        )?;

        self.sync
            .recreate_render_finished(new_frame.swapchain.images.len())?;

        descriptor::update_single(
            &self.context.device,
            self.bright_set,
            new_frame.hdr.sampler,
            new_frame.hdr.view,
            vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
        );
        descriptor::update_single(
            &self.context.device,
            self.blur_sets[0],
            new_frame.bloom_a.sampler,
            new_frame.bloom_a.view,
            vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
        );
        descriptor::update_single(
            &self.context.device,
            self.blur_sets[1],
            new_frame.bloom_b.sampler,
            new_frame.bloom_b.view,
            vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
        );
        descriptor::update_single(
            &self.context.device,
            self.ssao_set,
            new_frame.depth.sampler,
            new_frame.depth.view,
            vk::ImageLayout::DEPTH_STENCIL_READ_ONLY_OPTIMAL,
        );
        descriptor::update_single(
            &self.context.device,
            self.ssao_blur_sets[0],
            new_frame.ssao_a.sampler,
            new_frame.ssao_a.view,
            vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
        );
        descriptor::update_single(
            &self.context.device,
            self.ssao_blur_sets[1],
            new_frame.ssao_b.sampler,
            new_frame.ssao_b.view,
            vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
        );
        descriptor::update_composite(
            &self.context.device,
            self.post_set,
            (new_frame.hdr.sampler, new_frame.hdr.view),
            (new_frame.bloom_a.sampler, new_frame.bloom_a.view),
            (new_frame.ssao_a.sampler, new_frame.ssao_a.view),
            (new_frame.ssr_target.sampler, new_frame.ssr_target.view),
        );
        // Note: TAA descriptor set will be updated per-frame in record_main_pass

self.frame = new_frame;
        Ok(())
    }

    /// Debug visualization of the forward pass.
    pub fn set_debug_view(&mut self, view: DebugView) {
        self.frame.debug_view = view;
    }

    /// Enable/disable TAA.
    pub fn set_taa_enabled(&mut self, enabled: bool) {
        // TAA is always on in our pipeline, but we can skip the resolve pass
        // For now, just note the setting
        self.taa_sample_index = if enabled { 0 } else { 0 };
    }

    /// Enable/disable SSR.
    pub fn set_ssr_enabled(&mut self, enabled: bool) {
        // SSR is integrated into composite pass
        // Could skip the SSR pass if disabled
    }

    /// Set SSR quality (low|medium|high|ultra).
    pub fn set_ssr_quality(&mut self, quality: &str) {
        match quality {
            "low" => {
                // Reduce steps, disable temporal
            }
            "medium" => {}
            "high" => {}
            "ultra" => {
                // Increase steps, enable temporal
            }
            _ => {}
        }
    }

    /// Set number of CSM cascades.
    pub fn set_csm_cascades(&mut self, cascades: usize) {
        // Would need to recreate shadow resources
    }

    /// Set CSM PSSM split lambda.
    pub fn set_csm_split_lambda(&mut self, lambda: f32) {
        // Would need to recompute cascade splits
    }

    /// Enable/disable auto-exposure.
    pub fn set_auto_exposure(&mut self, enabled: bool) {
        // Auto-exposure is always on in our pipeline
    }

    /// Set manual exposure value.
    pub fn set_manual_exposure(&mut self, exposure: f32) {
        self.ae_exposure = exposure.clamp(self.ae_min_exposure, self.ae_max_exposure);
    }

    /// Set auto-exposure middle-gray key.
    pub fn set_exposure_key(&mut self, key: f32) {
        self.ae_key = key.clamp(0.01, 1.0);
    }

    /// Enable/disable volumetric lighting.
    pub fn set_volumetric_enabled(&mut self, enabled: bool) {
        self.volumetric_enabled = enabled;
    }

    /// Set volumetric quality.
    pub fn set_volumetric_quality(&mut self, quality: &str) {
        match quality {
            "low" => {
                self.volumetric_density = 0.05;
                self.volumetric_decay = 0.1;
                self.volumetric_weight = 0.3;
            }
            "high" => {
                self.volumetric_density = 0.15;
                self.volumetric_decay = 0.03;
                self.volumetric_weight = 0.7;
            }
            _ => {}
        }
    }

    /// Get TAA enabled state.
    pub fn is_taa_enabled(&self) -> bool {
        true // Always enabled in current implementation
    }

    /// Get SSR quality setting.
    pub fn get_ssr_quality(&self) -> &'static str {
        "medium" // Default
    }

    /// Get CSM cascades count.
    pub fn get_csm_cascades(&self) -> usize {
        CSM_CASCADES
    }

    /// Get volumetric quality setting.
    pub fn get_volumetric_quality(&self) -> &'static str {
        if self.volumetric_density > 0.1 {
            "high"
        } else {
            "low"
        }
    }

    /// Get volumetric enabled state.
    pub fn is_volumetric_enabled(&self) -> bool {
        self.volumetric_enabled
    }

    /// Get auto-exposure enabled state.
    pub fn is_auto_exposure_enabled(&self) -> bool {
        true
    }
}

impl Renderer for VulkanRenderer {
    fn backend(&self) -> BackendKind {
        BackendKind::Vulkan
    }

    fn resize(&mut self, width: u32, height: u32) -> Result<()> {
        VulkanRenderer::resize(self, width, height)
    }

    fn render(&mut self, frame: &FrameData<'_>) -> Result<()> {
        VulkanRenderer::render(self, frame)
    }

    fn wait_idle(&self) -> Result<()> {
        VulkanRenderer::wait_idle(self)
    }

    fn stats(&self) -> RenderStats {
        VulkanRenderer::stats(self)
    }

    fn extent(&self) -> (u32, u32) {
        VulkanRenderer::extent(self)
    }

    fn set_vsync(&mut self, vsync: VsyncMode) -> Result<()> {
        VulkanRenderer::set_vsync(self, vsync)
    }

    fn vsync(&self) -> VsyncMode {
        self.vsync
    }

    fn screenshot(&mut self) -> Result<()> {
        VulkanRenderer::screenshot(self)
    }
}

impl Drop for VulkanRenderer {
    fn drop(&mut self) {
        // All child resources (pools, framebuffers, buffers) are destroyed by
        // their own Drop implementations after this function returns, so the
        // device must be idle first.
        unsafe {
            let _ = self.context.device.device_wait_idle();
        }
    }
}

fn choose_initial_format(context: &VulkanContext) -> Result<vk::Format> {
    let support = crate::swapchain::query_support(
        context.physical_device,
        &context.surface_loader,
        context.surface,
    )?;
    Ok(crate::swapchain::choose_surface_format(&support.formats, None).format)
}

fn make_pipeline<F>(
    device: &Device,
    name: &str,
    vertex_source: &str,
    fragment_source: &str,
    vertex_kind: shaderc::ShaderKind,
    fragment_kind: shaderc::ShaderKind,
    create: F,
) -> Result<Pipeline>
where
    F: FnOnce(vk::ShaderModule, vk::ShaderModule) -> Result<Pipeline>,
{
    let vertex_code = crate::shader::compile(vertex_source, vertex_kind, name)?;
    let fragment_code = crate::shader::compile(fragment_source, fragment_kind, name)?;
    let vertex = crate::shader::module(device, &vertex_code)
        .with_context(|| format!("creating vertex module for {name}"))?;
    let fragment = crate::shader::module(device, &fragment_code)
        .with_context(|| format!("creating fragment module for {name}"))?;
    let result = create(vertex, fragment);
    unsafe {
        device.destroy_shader_module(vertex, None);
        device.destroy_shader_module(fragment, None);
    }
    result
}

/// Converts an engine projection (OpenGL convention: y up, depth `[-1, 1]`)
/// into a Vulkan clip-space projection (y down, depth `[0, 1]`).
///
/// The z remap is `z' = 0.5 * z + 0.5 * w`, which maps NDC −1..1 to 0..1
/// without changing the perspective divide. Forgetting it leaves shadow depth
/// comparisons and SSAO depth reconstruction wrong.
fn vulkan_projection(mut projection: Mat4) -> Mat4 {
    // Work on matrix rows: clip-space coordinates are row · vertex, so the
    // Y flip and the depth remap must modify whole rows, not single columns.
    let y_row = -projection.row(1);
    let z_row = projection.row(2) * 0.5 + projection.row(3) * 0.5;
    projection.x_axis.y = y_row.x;
    projection.y_axis.y = y_row.y;
    projection.z_axis.y = y_row.z;
    projection.w_axis.y = y_row.w;
    projection.x_axis.z = z_row.x;
    projection.y_axis.z = z_row.y;
    projection.z_axis.z = z_row.z;
    projection.w_axis.z = z_row.w;
    projection
}

fn extract_frustum_planes(matrix: Mat4) -> [Vec4; 6] {
    let m = matrix.to_cols_array_2d();
    let mut planes = [Vec4::ZERO; 6];
    planes[0] = Vec4::new(
        m[0][3] + m[0][0],
        m[1][3] + m[1][0],
        m[2][3] + m[2][0],
        m[3][3] + m[3][0],
    );
    planes[1] = Vec4::new(
        m[0][3] - m[0][0],
        m[1][3] - m[1][0],
        m[2][3] - m[2][0],
        m[3][3] - m[3][0],
    );
    planes[2] = Vec4::new(
        m[0][3] + m[0][1],
        m[1][3] + m[1][1],
        m[2][3] + m[2][1],
        m[3][3] + m[3][1],
    );
    planes[3] = Vec4::new(
        m[0][3] - m[0][1],
        m[1][3] - m[1][1],
        m[2][3] - m[2][1],
        m[3][3] - m[3][1],
    );
    planes[4] = Vec4::new(
        m[0][3] + m[0][2],
        m[1][3] + m[1][2],
        m[2][3] + m[2][2],
        m[3][3] + m[3][2],
    );
    planes[5] = Vec4::new(
        m[0][3] - m[0][2],
        m[1][3] - m[1][2],
        m[2][3] - m[2][2],
        m[3][3] - m[3][2],
    );
    for plane in &mut planes {
        *plane = plane.normalize();
    }
    planes
}

fn frustum_aabb_intersect(planes: &[Vec4; 6], aabb: &Aabb) -> bool {
    let center = aabb.center();
    let extents = aabb.half_extents();
    for plane in planes {
        let radius =
            extents.x * plane.x.abs() + extents.y * plane.y.abs() + extents.z * plane.z.abs();
        if radius + plane.dot(center.extend(1.0)) < 0.0 {
            return false;
        }
    }
    true
}

#[allow(dead_code)]
fn unused(_: Vertex) {}
