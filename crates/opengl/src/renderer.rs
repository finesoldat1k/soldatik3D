//! OpenGL 3.3 core renderer backend.
//!
//! The pipeline mirrors the Vulkan backend: a shadow-map pass, an HDR forward
//! pass, half-resolution SSAO and bloom, an ACES composite and the UI pass.
//! The OpenGL backend consumes engine matrices directly because both use the
//! OpenGL clip-space convention (Y up, depth in `[-1, 1]`).

use anyhow::{Context, Result, anyhow, bail};
use assets::{
    ENVIRONMENT_SIZE, IRRADIANCE_SIZE, PREFILTERED_MIP_LEVELS, PREFILTERED_SIZE,
    generate_environment_cubemap_with_sun, generate_irradiance_cubemap,
    generate_prefiltered_cubemap,
};
use downcast_rs::Downcast;
use glam::{Mat4, Vec2, Vec3, Vec4};
use glow::HasContext;
use render::{BackendKind, DebugView, FrameData, RenderStats, Renderer, UiAtlasFrame, VsyncMode};
use scene::{Aabb, Light, LightUniformBuffer, PrimaryLight, Scene, Vertex};
use ui::UiVertex;

use crate::context::GlContext;
use crate::shader::ShaderProgram;

const SHADOW_MAP_SIZE: u32 = 4096;
/// Sun angular diameter in radians (~0.53 degrees).
const SUN_ANGULAR_DIAMETER: f32 = 0.0093;

/// Number of CSM cascades
const CSM_CASCADES: usize = 3;
/// CSM cascade resolution per cascade
const CSM_CASCADE_SIZE: u32 = 2048;

struct GpuMesh {
    vao: glow::VertexArray,
    vbo: glow::Buffer,
    vertex_count: u32,
    bounds: Aabb,
}

impl GpuMesh {
    unsafe fn upload(gl: &glow::Context, vertices: &[Vertex]) -> Result<Self> {
        let vao = unsafe { gl.create_vertex_array() }
            .map_err(|error| anyhow!("failed to create a vertex array: {error}"))?;
        let vbo = unsafe { gl.create_buffer() }
            .map_err(|error| anyhow!("failed to create a vertex buffer: {error}"))?;
        unsafe {
            gl.bind_vertex_array(Some(vao));
            gl.bind_buffer(glow::ARRAY_BUFFER, Some(vbo));
            gl.buffer_data_u8_slice(
                glow::ARRAY_BUFFER,
                bytemuck::cast_slice(vertices),
                glow::STATIC_DRAW,
            );

            let stride = Vertex::STRIDE as i32;
            gl.enable_vertex_attrib_array(0);
            gl.vertex_attrib_pointer_f32(
                0,
                3,
                glow::FLOAT,
                false,
                stride,
                Vertex::POSITION_OFFSET as i32,
            );
            gl.enable_vertex_attrib_array(1);
            gl.vertex_attrib_pointer_f32(
                1,
                3,
                glow::FLOAT,
                false,
                stride,
                Vertex::COLOR_OFFSET as i32,
            );
            gl.enable_vertex_attrib_array(2);
            gl.vertex_attrib_pointer_f32(
                2,
                3,
                glow::FLOAT,
                false,
                stride,
                Vertex::NORMAL_OFFSET as i32,
            );
            gl.enable_vertex_attrib_array(3);
            gl.vertex_attrib_pointer_f32(
                3,
                2,
                glow::FLOAT,
                false,
                stride,
                Vertex::UV_OFFSET as i32,
            );
            gl.enable_vertex_attrib_array(4);
            gl.vertex_attrib_pointer_f32(
                4,
                1,
                glow::FLOAT,
                false,
                stride,
                Vertex::EMISSION_OFFSET as i32,
            );
            gl.enable_vertex_attrib_array(5);
            gl.vertex_attrib_pointer_f32(
                5,
                2,
                glow::FLOAT,
                false,
                stride,
                Vertex::MATERIAL_OFFSET as i32,
            );

            gl.bind_vertex_array(None);
            gl.bind_buffer(glow::ARRAY_BUFFER, None);
        }
        Ok(Self {
            vao,
            vbo,
            vertex_count: vertices.len() as u32,
            bounds: Aabb::ZERO,
        })
    }

    unsafe fn destroy(&self, gl: &glow::Context) {
        unsafe {
            gl.delete_vertex_array(self.vao);
            gl.delete_buffer(self.vbo);
        }
    }
}

struct GpuScene {
    meshes: Vec<GpuMesh>,
    albedo: glow::Texture,
    lights: Vec<Light>,
    primary_light: PrimaryLight,
    metallic: f32,
    roughness: f32,
    clear_color: [f32; 4],
    total_vertices: u64,
}

impl GpuScene {
    unsafe fn upload(gl: &glow::Context, scene: &Scene) -> Result<Self> {
        let mut meshes = Vec::with_capacity(scene.meshes.len());
        let mut total_vertices = 0u64;
        for mesh in &scene.meshes {
            if mesh.vertices.is_empty() {
                continue;
            }
            let mut gpu = unsafe { GpuMesh::upload(gl, &mesh.vertices) }?;
            gpu.bounds = mesh.bounds;
            total_vertices += mesh.vertices.len() as u64;
            meshes.push(gpu);
        }

        let albedo = unsafe {
            texture_2d_rgba8(
                gl,
                scene.material.albedo.width,
                scene.material.albedo.height,
                &scene.material.albedo.pixels,
                false,
            )?
        };

        Ok(Self {
            meshes,
            albedo,
            lights: scene.lights.clone(),
            primary_light: scene.primary_light,
            metallic: scene.material.metallic.clamp(0.0, 1.0),
            roughness: scene.material.roughness.clamp(0.04, 1.0),
            clear_color: scene.clear_color,
            total_vertices,
        })
    }
}

/// Texture format used for the HDR intermediate targets.
///
/// Desktop GL supports RGBA16F color attachments directly. OpenGL ES 3.0 only
/// guarantees RGBA16F as a render target when `EXT_color_buffer_half_float`
/// (or `EXT_color_buffer_float`) is present; when neither extension exists the
/// renderer falls back to RGBA8 so that bloom and SSAO still run, albeit without
/// values above 1.0 in the HDR buffer.
#[derive(Clone, Copy)]
struct HdrFormat {
    internal: i32,
    format: u32,
    data_type: u32,
}

fn hdr_format(gl: &glow::Context) -> HdrFormat {
    #[cfg(target_os = "android")]
    {
        let extensions = gl.supported_extensions();
        if extensions.contains("EXT_color_buffer_half_float")
            || extensions.contains("EXT_color_buffer_float")
        {
            return HdrFormat {
                internal: glow::RGBA16F as i32,
                format: glow::RGBA,
                data_type: glow::FLOAT,
            };
        }
        println!(
            "[engine-opengl] EXT_color_buffer_half_float unavailable; using RGBA8 HDR targets"
        );
        return HdrFormat {
            internal: glow::RGBA8 as i32,
            format: glow::RGBA,
            data_type: glow::UNSIGNED_BYTE,
        };
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = gl;
        HdrFormat {
            internal: glow::RGBA16F as i32,
            format: glow::RGBA,
            data_type: glow::FLOAT,
        }
    }
}

/// Swapchain-sized attachments. Recreated atomically on resize.
struct Targets {
    width: u32,
    height: u32,
    half_width: u32,
    half_height: u32,
    hdr_fbo: glow::Framebuffer,
    hdr_color: glow::Texture,
    hdr_depth: glow::Texture,
    /// Velocity buffer for TAA (RG16F)
    velocity_fbo: glow::Framebuffer,
    velocity: glow::Texture,
    /// TAA history buffers (ping-pong)
    history_a_fbo: glow::Framebuffer,
    history_a: glow::Texture,
    history_b_fbo: glow::Framebuffer,
    history_b: glow::Texture,
    history_index: u32,
    /// Composite target for TAA
    composite_fbo: glow::Framebuffer,
    composite: glow::Texture,
    /// SSR target and blur (half-res)
    ssr_fbo: glow::Framebuffer,
    ssr: glow::Texture,
    ssr_blur_fbo: glow::Framebuffer,
    ssr_blur: glow::Texture,
    /// CSM shadow map texture array
    csm_shadow_fbo: [glow::Framebuffer; CSM_CASCADES],
    csm_shadow: glow::Texture,
    /// Auto-exposure luminance (1x1)
    ae_luminance_fbo: glow::Framebuffer,
    ae_luminance: glow::Texture,
    /// Volumetric lighting target (full-res)
    volumetric_fbo: glow::Framebuffer,
    volumetric: glow::Texture,
    /// Debug visualization mode
    debug_view: DebugView,
    bloom_a_fbo: glow::Framebuffer,
    bloom_a: glow::Texture,
    bloom_b_fbo: glow::Framebuffer,
    bloom_b: glow::Texture,
    ssao_a_fbo: glow::Framebuffer,
    ssao_a: glow::Texture,
    ssao_b_fbo: glow::Framebuffer,
    ssao_b: glow::Texture,
}

impl Targets {
    unsafe fn create(gl: &glow::Context, width: u32, height: u32, hdr: HdrFormat) -> Result<Self> {
        let width = width.max(1);
        let height = height.max(1);
        let half_width = (width / 2).max(1);
        let half_height = (height / 2).max(1);

        let hdr_color =
            unsafe { color_texture(gl, width, height, hdr.internal, hdr.format, hdr.data_type)? };
        let hdr_depth = unsafe { depth_texture(gl, width, height) }?;
        let hdr_fbo = unsafe { framebuffer(gl, Some(hdr_color), Some(hdr_depth)) }?;

        // Velocity buffer (RG16F) for TAA
        let velocity = unsafe { color_texture(gl, width, height, glow::RG16F as i32, glow::RG, glow::FLOAT)? };
        let velocity_fbo = unsafe { framebuffer(gl, Some(velocity), Some(hdr_depth)) }?;

        // TAA history buffers (ping-pong)
        let history_a = unsafe { color_texture(gl, width, height, hdr.internal, hdr.format, hdr.data_type)? };
        let history_b = unsafe { color_texture(gl, width, height, hdr.internal, hdr.format, hdr.data_type)? };
        let history_a_fbo = unsafe { framebuffer(gl, Some(history_a), None) }?;
        let history_b_fbo = unsafe { framebuffer(gl, Some(history_b), None) }?;

        // Composite target for TAA
        let composite = unsafe { color_texture(gl, width, height, hdr.internal, hdr.format, hdr.data_type)? };
        let composite_fbo = unsafe { framebuffer(gl, Some(composite), Some(hdr_depth)) }?;

        // SSR target and blur (half-res)
        let ssr = unsafe { color_texture(gl, half_width, half_height, hdr.internal, hdr.format, hdr.data_type)? };
        let ssr_fbo = unsafe { framebuffer(gl, Some(ssr), None) }?;
        let ssr_blur = unsafe { color_texture(gl, half_width, half_height, hdr.internal, hdr.format, hdr.data_type)? };
        let ssr_blur_fbo = unsafe { framebuffer(gl, Some(ssr_blur), None) }?;

        // CSM shadow map texture array (CSM_CASCADES layers)
        let csm_shadow = unsafe { depth_texture_array(gl, CSM_CASCADE_SIZE, CSM_CASCADE_SIZE, CSM_CASCADES as i32)? };
        let mut csm_shadow_fbo = std::array::from_fn(|i| unsafe { framebuffer_layer(gl, csm_shadow, i as u32).unwrap() });

        // Auto-exposure luminance (1x1 R32F)
        let ae_luminance = unsafe { color_texture(gl, 1, 1, glow::R32F as i32, glow::RED, glow::FLOAT)? };
        let ae_luminance_fbo = unsafe { framebuffer(gl, Some(ae_luminance), None) }?;

        // Volumetric lighting target (full-res, same format as swapchain)
        let volumetric = unsafe { color_texture(gl, width, height, hdr.internal, hdr.format, hdr.data_type)? };
        let volumetric_fbo = unsafe { framebuffer(gl, Some(volumetric), None) }?;

        let bloom_a = unsafe {
            color_texture(
                gl,
                half_width,
                half_height,
                hdr.internal,
                hdr.format,
                hdr.data_type,
            )?
        };
        let bloom_b = unsafe {
            color_texture(
                gl,
                half_width,
                half_height,
                hdr.internal,
                hdr.format,
                hdr.data_type,
            )?
        };
        let bloom_a_fbo = unsafe { framebuffer(gl, Some(bloom_a), None) }?;
        let bloom_b_fbo = unsafe { framebuffer(gl, Some(bloom_b), None) }?;

        let ssao_a = unsafe {
            color_texture(
                gl,
                half_width,
                half_height,
                glow::R8 as i32,
                glow::RED,
                glow::UNSIGNED_BYTE,
            )?
        };
        let ssao_b = unsafe {
            color_texture(
                gl,
                half_width,
                half_height,
                glow::R8 as i32,
                glow::RED,
                glow::UNSIGNED_BYTE,
            )?
        };
        let ssao_a_fbo = unsafe { framebuffer(gl, Some(ssao_a), None) }?;
        let ssao_b_fbo = unsafe { framebuffer(gl, Some(ssao_b), None) }?;

        Ok(Self {
            width,
            height,
            half_width,
            half_height,
            hdr_fbo,
            hdr_color,
            hdr_depth,
            velocity_fbo,
            velocity,
            history_a_fbo,
            history_a,
            history_b_fbo,
            history_b,
            history_index: 0,
            composite_fbo,
            composite,
            ssr_fbo,
            ssr,
            ssr_blur_fbo,
            ssr_blur,
            csm_shadow_fbo,
            csm_shadow,
            ae_luminance_fbo,
            ae_luminance,
            volumetric_fbo,
            volumetric,
            debug_view: DebugView::default(),
            bloom_a_fbo,
            bloom_a,
            bloom_b_fbo,
            bloom_b,
            ssao_a_fbo,
            ssao_a,
            ssao_b_fbo,
            ssao_b,
        })
    }

    unsafe fn destroy(&self, gl: &glow::Context) {
        unsafe {
            gl.delete_framebuffer(self.hdr_fbo);
            gl.delete_framebuffer(self.velocity_fbo);
            gl.delete_framebuffer(self.history_a_fbo);
            gl.delete_framebuffer(self.history_b_fbo);
            gl.delete_framebuffer(self.composite_fbo);
            gl.delete_framebuffer(self.ssr_fbo);
            gl.delete_framebuffer(self.ssr_blur_fbo);
            gl.delete_framebuffer(self.ae_luminance_fbo);
            gl.delete_framebuffer(self.volumetric_fbo);
            for &fbo in &self.csm_shadow_fbo {
                gl.delete_framebuffer(fbo);
            }
            gl.delete_framebuffer(self.bloom_a_fbo);
            gl.delete_framebuffer(self.bloom_b_fbo);
            gl.delete_framebuffer(self.ssao_a_fbo);
            gl.delete_framebuffer(self.ssao_b_fbo);
            gl.delete_texture(self.hdr_color);
            gl.delete_texture(self.hdr_depth);
            gl.delete_texture(self.velocity);
            gl.delete_texture(self.history_a);
            gl.delete_texture(self.history_b);
            gl.delete_texture(self.composite);
            gl.delete_texture(self.ssr);
            gl.delete_texture(self.ssr_blur);
            gl.delete_texture(self.csm_shadow);
            gl.delete_texture(self.ae_luminance);
            gl.delete_texture(self.volumetric);
            gl.delete_texture(self.bloom_a);
            gl.delete_texture(self.bloom_b);
            gl.delete_texture(self.ssao_a);
            gl.delete_texture(self.ssao_b);
        }
    }
}

/// OpenGL implementation of the engine renderer.
pub struct OpenGlRenderer {
    context: GlContext,
    scene: GpuScene,
    targets: Option<Targets>,

    csm_shadow_fbo: [glow::Framebuffer; CSM_CASCADES],
    csm_shadow: glow::Texture,
    /// Last light view-projection matrix used for shadow map. Used to detect
    /// when the light moves and the shadow map needs to be re-rendered.
    shadow_light_vp: Option<Mat4>,

    world_program: ShaderProgram,
    sky_program: ShaderProgram,
    shadow_program: ShaderProgram,
    bright_program: ShaderProgram,
    blur_program: ShaderProgram,
    ssao_program: ShaderProgram,
    ssao_blur_program: ShaderProgram,
    composite_program: ShaderProgram,
    ui_program: ShaderProgram,

    // TAA
    taa_program: ShaderProgram,
    taa_jitter: [[f32; 2]; 8],
    taa_sample_index: u32,

    // SSR
    ssr_program: ShaderProgram,
    ssr_blur_program: ShaderProgram,

    // CSM
    // (csm_shadow_fbo and csm_shadow are already in Targets)

    // Auto-exposure
    ae_program: ShaderProgram,
    ae_resolve_program: ShaderProgram,
    ae_exposure: f32,
    ae_avg_log_lum: f32,
    ae_key: f32,
    ae_min_exposure: f32,
    ae_max_exposure: f32,
    ae_adapt_speed_up: f32,
    ae_adapt_speed_down: f32,

    // Volumetric lighting
    volumetric_program: ShaderProgram,
    volumetric_enabled: bool,
    volumetric_density: f32,
    volumetric_decay: f32,
    volumetric_weight: f32,

    fullscreen_vao: glow::VertexArray,
    ui_vao: glow::VertexArray,
    ui_vbo: glow::Buffer,
    light_ubo: glow::Buffer,

    font: glow::Texture,
    font_size: (u32, u32),
    irradiance: glow::Texture,
    prefiltered: glow::Texture,

    stats: RenderStats,
    size: (u32, u32),
    vsync: VsyncMode,
    capture_requested: bool,
    /// Previous light selection indices for hysteresis.
    previous_light_selection: Option<[usize; 8]>,
    start_time: std::time::Instant,
}

impl OpenGlRenderer {
    pub fn new(surface: render::WindowSurface, scene: &Scene, vsync: VsyncMode) -> Result<Self> {
        let size = surface.size();
        let context = GlContext::new(surface)?;
        let gl = context.glow();

        // Apply vsync immediately
        let _ = context.set_vsync(vsync);

        unsafe { gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 1) };

        let scene = unsafe { GpuScene::upload(gl, scene) }?;

        let shadow_depth = unsafe { depth_texture(gl, SHADOW_MAP_SIZE, SHADOW_MAP_SIZE) }?;
        let shadow_fbo = unsafe { depth_only_framebuffer(gl, shadow_depth) }?;

        let targets = unsafe { Targets::create(gl, size.0, size.1, hdr_format(gl)) }?;

        let fullscreen_vao = unsafe { gl.create_vertex_array() }
            .map_err(|error| anyhow!("failed to create the fullscreen vertex array: {error}"))?;

        let ui_vao = unsafe { gl.create_vertex_array() }
            .map_err(|error| anyhow!("failed to create the UI vertex array: {error}"))?;
        let ui_vbo = unsafe { gl.create_buffer() }
            .map_err(|error| anyhow!("failed to create the UI vertex buffer: {error}"))?;
        unsafe {
            gl.bind_vertex_array(Some(ui_vao));
            gl.bind_buffer(glow::ARRAY_BUFFER, Some(ui_vbo));
            gl.buffer_data_u8_slice(glow::ARRAY_BUFFER, &[], glow::DYNAMIC_DRAW);
            let stride = UiVertex::STRIDE as i32;
            gl.enable_vertex_attrib_array(0);
            gl.vertex_attrib_pointer_f32(0, 2, glow::FLOAT, false, stride, 0);
            gl.enable_vertex_attrib_array(1);
            gl.vertex_attrib_pointer_f32(1, 4, glow::FLOAT, false, stride, 8);
            gl.enable_vertex_attrib_array(2);
            gl.vertex_attrib_pointer_f32(2, 2, glow::FLOAT, false, stride, 24);
            gl.bind_vertex_array(None);
            gl.bind_buffer(glow::ARRAY_BUFFER, None);
        }

        let light_ubo = unsafe { gl.create_buffer() }
            .map_err(|error| anyhow!("failed to create the light UBO: {error}"))?;
        unsafe {
            gl.bind_buffer(glow::UNIFORM_BUFFER, Some(light_ubo));
            gl.buffer_data_u8_slice(
                glow::UNIFORM_BUFFER,
                bytemuck::bytes_of(&LightUniformBuffer::default()),
                glow::DYNAMIC_DRAW,
            );
            gl.bind_buffer(glow::UNIFORM_BUFFER, None);
        }

        // The UI owns its glyph atlas and uploads it on demand. Start with a
        // 1x1 white placeholder so the sampler binding is always valid.
        let font_size = (1, 1);
        let font = unsafe { texture_2d_r8(gl, 1, 1, &[255]) }?;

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
        let irradiance = unsafe { cubemap_environment(gl, IRRADIANCE_SIZE, &[irradiance_pixels]) }?;
        let prefiltered =
            unsafe { cubemap_environment(gl, PREFILTERED_SIZE, &prefiltered_pixels) }?;

        let mut world_program = ShaderProgram::new(
            gl,
            "world",
            include_str!("../shaders/world.vert"),
            include_str!("../shaders/world.frag"),
        )?;
        let sky_program = ShaderProgram::new(
            gl,
            "sky",
            include_str!("../shaders/sky.vert"),
            include_str!("../shaders/sky.frag"),
        )?;
        let shadow_program = ShaderProgram::new(
            gl,
            "shadow",
            include_str!("../shaders/shadow.vert"),
            include_str!("../shaders/shadow.frag"),
        )?;
        let mut bright_program = ShaderProgram::new(
            gl,
            "bloom_bright",
            include_str!("../shaders/fullscreen.vert"),
            include_str!("../shaders/bloom_bright.frag"),
        )?;
        let mut blur_program = ShaderProgram::new(
            gl,
            "blur",
            include_str!("../shaders/fullscreen.vert"),
            include_str!("../shaders/blur.frag"),
        )?;
        let mut ssao_program = ShaderProgram::new(
            gl,
            "ssao",
            include_str!("../shaders/fullscreen.vert"),
            include_str!("../shaders/ssao.frag"),
        )?;
        let mut ssao_blur_program = ShaderProgram::new(
            gl,
            "ssao_blur",
            include_str!("../shaders/fullscreen.vert"),
            include_str!("../shaders/ssao_blur.frag"),
        )?;
        let mut composite_program = ShaderProgram::new(
            gl,
            "post_process",
            include_str!("../shaders/fullscreen.vert"),
            include_str!("../shaders/post_process.frag"),
        )?;
        let mut ui_program = ShaderProgram::new(
            gl,
            "ui",
            include_str!("../shaders/ui.vert"),
            include_str!("../shaders/ui.frag"),
        )?;

        // TAA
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
        let mut taa_program = ShaderProgram::new(
            gl,
            "taa",
            include_str!("../shaders/fullscreen.vert"),
            include_str!("../shaders/taa.frag"),
        )?;

        // SSR
        let mut ssr_program = ShaderProgram::new(
            gl,
            "ssr",
            include_str!("../shaders/fullscreen.vert"),
            include_str!("../shaders/ssr.frag"),
        )?;
        let mut ssr_blur_program = ShaderProgram::new(
            gl,
            "ssr_blur",
            include_str!("../shaders/fullscreen.vert"),
            include_str!("../shaders/ssr_blur.frag"),
        )?;

        // Auto-exposure
        let mut ae_program = ShaderProgram::new(
            gl,
            "auto_exposure",
            include_str!("../shaders/fullscreen.vert"),
            include_str!("../shaders/auto_exposure.frag"),
        )?;
        let mut ae_resolve_program = ShaderProgram::new(
            gl,
            "auto_exposure_resolve",
            include_str!("../shaders/fullscreen.vert"),
            include_str!("../shaders/auto_exposure_resolve.frag"),
        )?;

        // Volumetric lighting
        let mut volumetric_program = ShaderProgram::new(
            gl,
            "volumetric",
            include_str!("../shaders/fullscreen.vert"),
            include_str!("../shaders/volumetric.frag"),
        )?;

        unsafe {
            world_program.bind(gl);
            bind_sampler(gl, &mut world_program, "world_sampler", 0);
            bind_sampler(gl, &mut world_program, "shadow_sampler", 1);
            bind_sampler(gl, &mut world_program, "irradiance_map", 2);
            bind_sampler(gl, &mut world_program, "prefiltered_map", 3);
            if let Some(index) = gl.get_uniform_block_index(world_program.raw(), "LightBuffer") {
                gl.uniform_block_binding(world_program.raw(), index, 0);
            }

            bright_program.bind(gl);
            bind_sampler(gl, &mut bright_program, "hdr_input", 0);
            blur_program.bind(gl);
            bind_sampler(gl, &mut blur_program, "blur_input", 0);
            ssao_program.bind(gl);
            bind_sampler(gl, &mut ssao_program, "depth_input", 0);
            ssao_blur_program.bind(gl);
            bind_sampler(gl, &mut ssao_blur_program, "ssao_input", 0);
            composite_program.bind(gl);
            bind_sampler(gl, &mut composite_program, "hdr_input", 0);
            bind_sampler(gl, &mut composite_program, "bloom_input", 1);
            bind_sampler(gl, &mut composite_program, "ssao_input", 2);
            bind_sampler(gl, &mut composite_program, "ssr_input", 3);
            taa_program.bind(gl);
            bind_sampler(gl, &mut taa_program, "current_color", 0);
            bind_sampler(gl, &mut taa_program, "history_color", 1);
            bind_sampler(gl, &mut taa_program, "velocity", 2);
            bind_sampler(gl, &mut taa_program, "depth", 3);
            ssr_program.bind(gl);
            bind_sampler(gl, &mut ssr_program, "hdr_color", 0);
            bind_sampler(gl, &mut ssr_program, "depth_tex", 1);
            bind_sampler(gl, &mut ssr_program, "normal_tex", 2);
            bind_sampler(gl, &mut ssr_program, "velocity_tex", 3);
            bind_sampler(gl, &mut ssr_program, "irradiance_map", 4);
            bind_sampler(gl, &mut ssr_program, "prefiltered_map", 5);
            ssr_blur_program.bind(gl);
            bind_sampler(gl, &mut ssr_blur_program, "ssr_color", 0);
            bind_sampler(gl, &mut ssr_blur_program, "depth_tex", 1);
            bind_sampler(gl, &mut ssr_blur_program, "normal_tex", 2);
            ae_program.bind(gl);
            bind_sampler(gl, &mut ae_program, "hdr_color", 0);
            ae_resolve_program.bind(gl);
            bind_sampler(gl, &mut ae_resolve_program, "luminance_tex", 0);
            volumetric_program.bind(gl);
            bind_sampler(gl, &mut volumetric_program, "hdr_color", 0);
            bind_sampler(gl, &mut volumetric_program, "depth_tex", 1);
            bind_sampler(gl, &mut volumetric_program, "shadow_sampler", 2);
            bind_sampler(gl, &mut volumetric_program, "velocity_tex", 3);
            ui_program.bind(gl);
            bind_sampler(gl, &mut ui_program, "font_sampler", 0);

            gl.use_program(None);
            gl.bind_vertex_array(None);
            gl.bind_framebuffer(glow::FRAMEBUFFER, None);
        }

        let stats = RenderStats {
            vertices: scene.total_vertices,
            triangles: scene.total_vertices / 3,
            draw_calls: 0,
        };

        println!(
            "[engine-opengl] ready: {} vertices in {} chunks, {} lights, {}",
            scene.total_vertices,
            scene.meshes.len(),
            scene.lights.len(),
            context.version()
        );

        Ok(Self {
            context,
            scene,
            csm_shadow_fbo: targets.csm_shadow_fbo,
            csm_shadow: targets.csm_shadow,
            targets: Some(targets),
            shadow_light_vp: None,
            world_program,
            sky_program,
            shadow_program,
            bright_program,
            blur_program,
            ssao_program,
            ssao_blur_program,
            composite_program,
            ui_program,
            taa_program,
            taa_jitter,
            taa_sample_index: 0,
            ssr_program,
            ssr_blur_program,
            ae_program,
            ae_resolve_program,
            volumetric_program,
            ae_exposure: 1.0,
            ae_avg_log_lum: -2.0,
            ae_key: 0.18,
            ae_min_exposure: 0.01,
            ae_max_exposure: 100.0,
            ae_adapt_speed_up: 3.0,
            ae_adapt_speed_down: 1.0,
            volumetric_enabled: true,
            volumetric_density: 0.1,
            volumetric_decay: 0.05,
            volumetric_weight: 0.5,
            fullscreen_vao,
            ui_vao,
            ui_vbo,
            light_ubo,
            font,
            font_size,
            irradiance,
            prefiltered,
            stats,
            size,
            vsync,
            capture_requested: false,
            previous_light_selection: None,
            start_time: std::time::Instant::now(),
        })
    }

    pub fn resize(&mut self, width: u32, height: u32) -> Result<()> {
        self.size = (width, height);
        if width == 0 || height == 0 {
            return Ok(());
        }
        self.context.resize(width, height)?;
        let gl = self.context.glow();
        if let Some(targets) = self.targets.take() {
            unsafe { targets.destroy(gl) };
        }
        self.targets = Some(unsafe { Targets::create(gl, width, height, hdr_format(gl)) }?);
        Ok(())
    }

    pub fn render(&mut self, frame: &FrameData<'_>) -> Result<()> {
        if let Some(atlas) = frame.ui_atlas.as_ref() {
            self.upload_ui_atlas(atlas)?;
        }
        let gl = self.context.glow();
        let light = self.scene.primary_light;
        let light_view_projection = light.view_projection();
        let view_projection = frame.camera.view_projection();

        let (lights, selection) = LightUniformBuffer::from_nearest_with_hysteresis(
            &self.scene.lights,
            frame.camera.position,
            self.previous_light_selection.as_ref(),
        );
        self.previous_light_selection = Some(selection);
        unsafe {
            gl.bind_buffer(glow::UNIFORM_BUFFER, Some(self.light_ubo));
            gl.buffer_sub_data_u8_slice(glow::UNIFORM_BUFFER, 0, bytemuck::bytes_of(&lights));
            gl.bind_buffer(glow::UNIFORM_BUFFER, None);
        }

        let shadow_planes = extract_frustum_planes(light_view_projection);
        let camera_planes = extract_frustum_planes(view_projection);
        let shadow_visible = visible_meshes(&self.scene.meshes, &shadow_planes);
        let visible = visible_meshes(&self.scene.meshes, &camera_planes);
        self.stats.draw_calls = visible.len() as u32;

        // 1. CSM Shadow map (3 cascades). Re-render when light view-projection changes.
        let shadow_needs_update = self.shadow_light_vp != Some(light_view_projection);
        if shadow_needs_update {
            let light_dir = (light.target - light.position).normalize_or_zero();
            let light_pos = light.position;
            let half_extent = light.shadow.ortho_half_extent;
            let near = light.shadow.near;
            let far = light.shadow.far;
            let lambda = 0.95; // CSM_LAMBDA
            
            // Compute PSSM cascade splits
            let mut csm_splits = [0.0f32; 3];
            for i in 0..3 {
                let log_split = near * (far / near).powf((i + 1) as f32 / 3.0);
                let uniform_split = near + (far - near) * (i + 1) as f32 / 3.0;
                csm_splits[i] = lambda * log_split + (1.0 - lambda) * uniform_split;
            }
            
            unsafe {
                self.shadow_program.bind(gl);
                for i in 0..3 {
                    let cascade_half_extent = csm_splits[i];
                    let cascade_near = if i == 0 { near } else { csm_splits[i - 1] };
                    let cascade_far = csm_splits[i];
                    
                    // Orthographic projection for this cascade
                    let cascade_proj = Mat4::orthographic_rh(
                        -cascade_half_extent, cascade_half_extent,
                        -cascade_half_extent, cascade_half_extent,
                        cascade_near, cascade_far,
                    );
                    let light_view = Mat4::look_at_rh(light_pos, light.target, Vec3::Y);
                    let cascade_vp = cascade_proj * light_view;
                    
                    gl.bind_framebuffer(glow::FRAMEBUFFER, Some(self.csm_shadow_fbo[i]));
                    gl.viewport(0, 0, CSM_CASCADE_SIZE as i32, CSM_CASCADE_SIZE as i32);
                    gl.enable(glow::DEPTH_TEST);
                    gl.depth_mask(true);
                    gl.depth_func(glow::LESS);
                    gl.disable(glow::BLEND);
                    gl.disable(glow::CULL_FACE);
                    gl.clear(glow::DEPTH_BUFFER_BIT);
                    
                    self.shadow_program.set_mat4(gl, "u_light_vp", &cascade_vp);
                    for &index in &shadow_visible {
                        let mesh = &self.scene.meshes[index];
                        gl.bind_vertex_array(Some(mesh.vao));
                        gl.draw_arrays(glow::TRIANGLES, 0, mesh.vertex_count as i32);
                    }
                }
            }
            self.shadow_light_vp = Some(light_view_projection);
        }

        // 2. Forward pass into HDR + depth + velocity.
        // Apply TAA jitter to projection matrix
        let jitter = self.taa_jitter[self.taa_sample_index as usize % 8];
        let targets = self.targets.as_ref().unwrap();
        let mut history_index = targets.history_index;
        let mut projection = frame.camera.projection;
        projection.w_axis.x += jitter[0] * 2.0 / targets.width as f32;
        projection.w_axis.y += jitter[1] * 2.0 / targets.height as f32;
        
        let projection_vk = projection; // OpenGL uses same clip space
        let view_projection = projection_vk * frame.camera.view;
        let unjittered_view_proj = frame.camera.projection * frame.camera.view;
        
        let light_dir = (light.target - light.position).normalize_or_zero();
        let primary_color = light.color * light.intensity;
        let elapsed = self.start_time.elapsed().as_secs_f32();
        unsafe {
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(targets.hdr_fbo));
            gl.viewport(0, 0, targets.width as i32, targets.height as i32);
            // Bind velocity as second color attachment
            gl.framebuffer_texture_2d(
                glow::FRAMEBUFFER,
                glow::COLOR_ATTACHMENT1,
                glow::TEXTURE_2D,
                Some(targets.velocity),
                0,
            );
            gl.draw_buffers(&[glow::COLOR_ATTACHMENT0, glow::COLOR_ATTACHMENT1]);
            gl.enable(glow::DEPTH_TEST);
            gl.depth_mask(true);
            gl.depth_func(glow::LESS);
            gl.disable(glow::BLEND);
            gl.disable(glow::CULL_FACE);
            let clear = self.scene.clear_color;
            gl.clear_color(clear[0], clear[1], clear[2], clear[3]);
            gl.clear(glow::COLOR_BUFFER_BIT | glow::DEPTH_BUFFER_BIT);

            // 2a. Sky pass (full-screen triangle)
            {
                self.sky_program.bind(gl);
                self.sky_program
                    .set_mat4(gl, "u_inv_proj", &frame.camera.projection.inverse());
                self.sky_program
                    .set_mat4(gl, "u_inv_view", &frame.camera.view.inverse());
                self.sky_program
                    .set_vec4(gl, "u_camera_pos", frame.camera.position.extend(1.0));
                self.sky_program.set_vec4(
                    gl,
                    "u_light_dir",
                    light_dir.extend(SUN_ANGULAR_DIAMETER),
                );
                self.sky_program
                    .set_vec4(gl, "u_light_color", primary_color.extend(1.0));
                self.sky_program.set_vec4(
                    gl,
                    "u_sky_params",
                    Vec4::new(elapsed, 0.0001, 0.0005, 0.0),
                );
                self.sky_program
                    .set_vec4(gl, "u_atmosphere", Vec4::new(1.0, 0.5, 1.0, 1.0));
                gl.bind_vertex_array(Some(self.fullscreen_vao));
                gl.draw_arrays(glow::TRIANGLES, 0, 3);
            }

            self.world_program.bind(gl);
            self.world_program.set_mat4(gl, "u_mvp", &view_projection);
            self.world_program
                .set_mat4(gl, "u_light_vp", &light_view_projection);
            self.world_program.set_vec4(
                gl,
                "u_light_dir_he",
                light_dir.extend(light.shadow.ortho_half_extent),
            );
            self.world_program.set_vec4(
                gl,
                "u_light_color",
                primary_color.extend(SUN_ANGULAR_DIAMETER),
            );
            self.world_program
                .set_vec4(gl, "u_camera_pos", frame.camera.position.extend(1.0));
            self.world_program.set_vec4(
                gl,
                "u_screen_and_debug",
                Vec4::new(
                    targets.width as f32,
                    targets.height as f32,
                    frame.debug_view.as_u32() as f32,
                    0.0,
                ),
            );
            self.world_program.set_vec4(
                gl,
                "u_material",
                Vec4::new(self.scene.metallic, self.scene.roughness, 0.0, 0.0),
            );
            // CSM cascade data
            let half_extent = light.shadow.ortho_half_extent;
            let near = light.shadow.near;
            let far = light.shadow.far;
            let lambda = 0.95;
            let mut csm_splits = [0.0f32; 3];
            let mut cascade_vps = [Mat4::IDENTITY; 3];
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
            self.world_program.set_vec3(gl, "u_csm_splits", csm_splits.into());
            for i in 0..3 {
                self.world_program
                    .set_mat4(gl, &format!("u_csm_cascade_vp[{}]", i), &cascade_vps[i]);
            }

            gl.active_texture(glow::TEXTURE0);
            gl.bind_texture(glow::TEXTURE_2D, Some(self.scene.albedo));
            gl.active_texture(glow::TEXTURE1);
            gl.bind_texture(glow::TEXTURE_2D_ARRAY, Some(self.csm_shadow));
            gl.active_texture(glow::TEXTURE2);
            gl.bind_texture(glow::TEXTURE_CUBE_MAP, Some(self.irradiance));
            gl.active_texture(glow::TEXTURE3);
            gl.bind_texture(glow::TEXTURE_CUBE_MAP, Some(self.prefiltered));
            gl.bind_buffer_base(glow::UNIFORM_BUFFER, 0, Some(self.light_ubo));

            for &index in &visible {
                let mesh = &self.scene.meshes[index];
                gl.bind_vertex_array(Some(mesh.vao));
                gl.draw_arrays(glow::TRIANGLES, 0, mesh.vertex_count as i32);
            }
        }

        // 3. SSAO from the depth buffer, then separable blur.
        unsafe {
            begin_fullscreen_pass(
                gl,
                targets.ssao_a_fbo,
                targets.half_width,
                targets.half_height,
                [1.0, 1.0, 1.0, 1.0],
            );
            self.ssao_program.bind(gl);
            self.ssao_program
                .set_mat4(gl, "u_proj", &frame.camera.projection);
            self.ssao_program
                .set_mat4(gl, "u_inv_proj", &frame.camera.projection.inverse());
            gl.active_texture(glow::TEXTURE0);
            gl.bind_texture(glow::TEXTURE_2D, Some(targets.hdr_depth));
            draw_fullscreen(gl, self.fullscreen_vao);
        }
        unsafe {
            blur_pass(
                gl,
                targets.ssao_b_fbo,
                targets.ssao_a,
                targets.half_width,
                targets.half_height,
                Vec2::new(1.0, 0.0),
                [1.0, 1.0, 1.0, 1.0],
                &mut self.ssao_blur_program,
                self.fullscreen_vao,
            );
            blur_pass(
                gl,
                targets.ssao_a_fbo,
                targets.ssao_b,
                targets.half_width,
                targets.half_height,
                Vec2::new(0.0, 1.0),
                [1.0, 1.0, 1.0, 1.0],
                &mut self.ssao_blur_program,
                self.fullscreen_vao,
            );
        }

        // 4. Bloom bright pass and blur.
        unsafe {
            begin_fullscreen_pass(
                gl,
                targets.bloom_a_fbo,
                targets.half_width,
                targets.half_height,
                [0.0, 0.0, 0.0, 1.0],
            );
            self.bright_program.bind(gl);
            gl.active_texture(glow::TEXTURE0);
            gl.bind_texture(glow::TEXTURE_2D, Some(targets.hdr_color));
            draw_fullscreen(gl, self.fullscreen_vao);
        }
        unsafe {
            blur_pass(
                gl,
                targets.bloom_b_fbo,
                targets.bloom_a,
                targets.half_width,
                targets.half_height,
                Vec2::new(1.0, 0.0),
                [0.0, 0.0, 0.0, 1.0],
                &mut self.blur_program,
                self.fullscreen_vao,
            );
            blur_pass(
                gl,
                targets.bloom_a_fbo,
                targets.bloom_b,
                targets.half_width,
                targets.half_height,
                Vec2::new(0.0, 1.0),
                [0.0, 0.0, 0.0, 1.0],
                &mut self.blur_program,
                self.fullscreen_vao,
            );
        }

        // SSR: Screen-space reflections at half-res
        {
            let half_width = targets.half_width;
            let half_height = targets.half_height;
            
            unsafe {
                begin_fullscreen_pass(
                    gl,
                    targets.ssr_fbo,
                    half_width,
                    half_height,
                    [0.0, 0.0, 0.0, 1.0],
                );
                self.ssr_program.bind(gl);
                gl.active_texture(glow::TEXTURE0);
                gl.bind_texture(glow::TEXTURE_2D, Some(targets.hdr_color));
                gl.active_texture(glow::TEXTURE1);
                gl.bind_texture(glow::TEXTURE_2D, Some(targets.hdr_depth));
                gl.active_texture(glow::TEXTURE2);
                gl.bind_texture(glow::TEXTURE_2D, Some(targets.hdr_depth)); // normal from depth
                gl.active_texture(glow::TEXTURE3);
                gl.bind_texture(glow::TEXTURE_2D, Some(targets.velocity));
                gl.active_texture(glow::TEXTURE4);
                gl.bind_texture(glow::TEXTURE_CUBE_MAP, Some(self.irradiance));
                gl.active_texture(glow::TEXTURE5);
                gl.bind_texture(glow::TEXTURE_CUBE_MAP, Some(self.prefiltered));
                
                let projection = frame.camera.projection;
                let view = frame.camera.view;
                let inv_proj = projection.inverse();
                let inv_view = view.inverse();
                let camera_pos = frame.camera.position;
                
                self.ssr_program.set_mat4(gl, "u_inv_view", &inv_view);
                self.ssr_program.set_mat4(gl, "u_inv_proj", &inv_proj);
                self.ssr_program.set_vec2(gl, "u_screen_size", Vec2::new(targets.width as f32, targets.height as f32));
                self.ssr_program.set_vec2(gl, "u_inv_screen_size", Vec2::new(1.0 / targets.width as f32, 1.0 / targets.height as f32));
                self.ssr_program.set_vec4(gl, "u_camera_pos", camera_pos.extend(1.0));
                self.ssr_program.set_float(gl, "u_max_distance", 100.0);
                self.ssr_program.set_float(gl, "u_thickness", 0.05);
                self.ssr_program.set_int(gl, "u_max_steps", 64);
                self.ssr_program.set_float(gl, "u_roughness_cutoff", 0.4);
                self.ssr_program.set_float(gl, "u_fade_start", 0.1);
                self.ssr_program.set_float(gl, "u_fade_end", 0.02);
                self.ssr_program.set_int(gl, "u_enable_temporal", 1);
                self.ssr_program.set_float(gl, "u_temporal_weight", 0.9);
                
                draw_fullscreen(gl, self.fullscreen_vao);
            }
            
            // SSR horizontal blur
            unsafe {
                blur_pass(
                    gl,
                    targets.ssr_blur_fbo,
                    targets.ssr,
                    targets.half_width,
                    targets.half_height,
                    Vec2::new(1.0, 0.0),
                    [0.0, 0.0, 0.0, 1.0],
                    &mut self.ssr_blur_program,
                    self.fullscreen_vao,
                );
            }
            // SSR vertical blur
            unsafe {
                blur_pass(
                    gl,
                    targets.ssr_fbo,
                    targets.ssr_blur,
                    targets.half_width,
                targets.half_height,
                Vec2::new(0.0, 1.0),
                [0.0, 0.0, 0.0, 1.0],
                &mut self.ssr_blur_program,
                self.fullscreen_vao,
            );
        }

        // Auto-exposure: luminance downsample + resolve
        {
            // 1. Luminance downsample (full-res HDR -> 1x1 log luminance)
            unsafe {
                begin_fullscreen_pass(
                    gl,
                    targets.ae_luminance_fbo,
                    1,
                    1,
                    [0.0, 0.0, 0.0, 1.0],
                );
                self.ae_program.bind(gl);
                gl.active_texture(glow::TEXTURE0);
                gl.bind_texture(glow::TEXTURE_2D, Some(targets.hdr_color));
                self.ae_program.set_vec2(gl, "u_inv_screen_size", Vec2::new(1.0 / targets.width as f32, 1.0 / targets.height as f32));
                self.ae_program.set_int(gl, "u_sample_count", (targets.width * targets.height) as i32);
                draw_fullscreen(gl, self.fullscreen_vao);
            }
            
            // 2. Auto-exposure resolve (1x1 luminance -> exposure)
            unsafe {
                begin_fullscreen_pass(
                    gl,
                    targets.ae_luminance_fbo,
                    1,
                    1,
                    [0.0, 0.0, 0.0, 1.0],
                );
                self.ae_resolve_program.bind(gl);
                gl.active_texture(glow::TEXTURE0);
                gl.bind_texture(glow::TEXTURE_2D, Some(targets.ae_luminance));
                self.ae_resolve_program.set_float(gl, "u_key", self.ae_key);
                self.ae_resolve_program.set_float(gl, "u_min_exposure", self.ae_min_exposure);
                self.ae_resolve_program.set_float(gl, "u_max_exposure", self.ae_max_exposure);
                self.ae_resolve_program.set_float(gl, "u_adapt_speed_up", self.ae_adapt_speed_up);
                self.ae_resolve_program.set_float(gl, "u_adapt_speed_down", self.ae_adapt_speed_down);
                self.ae_resolve_program.set_float(gl, "u_delta_time", 1.0 / 60.0);
                self.ae_resolve_program.set_float(gl, "u_prev_exposure", self.ae_exposure);
                self.ae_resolve_program.set_float(gl, "u_prev_avg_log_lum", self.ae_avg_log_lum);
                draw_fullscreen(gl, self.fullscreen_vao);
            }
        }

        // 5. TAA Resolve: composite target + history + velocity + depth -> history buffer
        {
            let (history_read, history_write_fbo) = if history_index == 0 {
                (targets.history_a, targets.history_b_fbo)
            } else {
                (targets.history_b, targets.history_a_fbo)
            };
            
            unsafe {
                begin_fullscreen_pass(
                    gl,
                    history_write_fbo,
                    targets.width,
                    targets.height,
                    [0.0, 0.0, 0.0, 1.0],
                );
                self.taa_program.bind(gl);
                gl.active_texture(glow::TEXTURE0);
                gl.bind_texture(glow::TEXTURE_2D, Some(targets.composite));
                gl.active_texture(glow::TEXTURE1);
                gl.bind_texture(glow::TEXTURE_2D, Some(history_read));
                gl.active_texture(glow::TEXTURE2);
                gl.bind_texture(glow::TEXTURE_2D, Some(targets.velocity));
                gl.active_texture(glow::TEXTURE3);
                gl.bind_texture(glow::TEXTURE_2D, Some(targets.hdr_depth));
                
                let jitter = self.taa_jitter[self.taa_sample_index as usize % 8];
                self.taa_program.set_vec2(gl, "u_jitter", Vec2::new(jitter[0], jitter[1]));
                self.taa_program.set_vec2(gl, "u_inv_screen_size", Vec2::new(1.0 / targets.width as f32, 1.0 / targets.height as f32));
                self.taa_program.set_vec2(gl, "u_screen_size", Vec2::new(targets.width as f32, targets.height as f32));
                self.taa_program.set_float(gl, "u_history_weight", 0.9);
                self.taa_program.set_float(gl, "u_clamp_strength", 0.1);
                
draw_fullscreen(gl, self.fullscreen_vao);
            }
            
            // Flip history index for next frame (update local variable)
            history_index = 1 - history_index;
        }
        
        // Composite -> composite_target (for TAA).
        {
            unsafe {
                gl.bind_framebuffer(glow::FRAMEBUFFER, Some(targets.composite_fbo));
                gl.viewport(0, 0, targets.width as i32, targets.height as i32);
                gl.disable(glow::DEPTH_TEST);
                gl.depth_mask(false);
                gl.disable(glow::CULL_FACE);
                gl.disable(glow::BLEND);
                gl.clear_color(0.0, 0.0, 0.0, 1.0);
                gl.clear(glow::COLOR_BUFFER_BIT);
                
                self.composite_program.bind(gl);
                gl.active_texture(glow::TEXTURE0);
                gl.bind_texture(glow::TEXTURE_2D, Some(targets.hdr_color));
                gl.active_texture(glow::TEXTURE1);
                gl.bind_texture(glow::TEXTURE_2D, Some(targets.bloom_a));
                gl.active_texture(glow::TEXTURE2);
                gl.bind_texture(glow::TEXTURE_2D, Some(targets.ssao_a));
                gl.active_texture(glow::TEXTURE3);
                gl.bind_texture(glow::TEXTURE_2D, Some(targets.ssr));
                self.composite_program.set_float(gl, "u_exposure", self.ae_exposure);
                self.composite_program.set_float(gl, "u_bloom_strength", 1.0);
                self.composite_program.set_float(gl, "u_ssao_strength", 1.0);
                self.composite_program.set_float(gl, "u_ssr_strength", 1.0);
                draw_fullscreen(gl, self.fullscreen_vao);
            }
        }

        // TAA Resolve: composite_target + history + velocity + depth -> history buffer
        {
            let (history_read, history_write_fbo) = if history_index == 0 {
                (targets.history_a, targets.history_b_fbo)
            } else {
                (targets.history_b, targets.history_a_fbo)
            };
            
            unsafe {
                begin_fullscreen_pass(
                    gl,
                    history_write_fbo,
                    targets.width,
                    targets.height,
                    [0.0, 0.0, 0.0, 1.0],
                );
                self.taa_program.bind(gl);
                gl.active_texture(glow::TEXTURE0);
                gl.bind_texture(glow::TEXTURE_2D, Some(targets.composite));
                gl.active_texture(glow::TEXTURE1);
                gl.bind_texture(glow::TEXTURE_2D, Some(history_read));
                gl.active_texture(glow::TEXTURE2);
                gl.bind_texture(glow::TEXTURE_2D, Some(targets.velocity));
                gl.active_texture(glow::TEXTURE3);
                gl.bind_texture(glow::TEXTURE_2D, Some(targets.hdr_depth));
                
                let jitter = self.taa_jitter[self.taa_sample_index as usize % 8];
                self.taa_program.set_vec2(gl, "u_jitter", Vec2::new(jitter[0], jitter[1]));
                self.taa_program.set_vec2(gl, "u_inv_screen_size", Vec2::new(1.0 / targets.width as f32, 1.0 / targets.height as f32));
                self.taa_program.set_vec2(gl, "u_screen_size", Vec2::new(targets.width as f32, targets.height as f32));
                self.taa_program.set_float(gl, "u_history_weight", 0.9);
                self.taa_program.set_float(gl, "u_clamp_strength", 0.1);
                
draw_fullscreen(gl, self.fullscreen_vao);
            }
            
            // Flip history index for next frame (update local variable)
            history_index = 1 - history_index;
        }
        
        // Volumetric Lighting: screen-space light shafts (uses history_read as input)
        let history_read = if history_index == 0 {
            targets.history_a
        } else {
            targets.history_b
        };
        
        let source_for_final = if self.volumetric_enabled {
            // Render volumetric to volumetric target
            unsafe {
                begin_fullscreen_pass(
                    gl,
                    targets.volumetric_fbo,
                    targets.width,
                    targets.height,
                    [0.0, 0.0, 0.0, 1.0],
                );
                self.volumetric_program.bind(gl);
                gl.active_texture(glow::TEXTURE0);
                gl.bind_texture(glow::TEXTURE_2D, Some(history_read));
                gl.active_texture(glow::TEXTURE1);
                gl.bind_texture(glow::TEXTURE_2D, Some(targets.hdr_depth));
                gl.active_texture(glow::TEXTURE2);
                gl.bind_texture(glow::TEXTURE_2D_ARRAY, Some(self.csm_shadow));
                gl.active_texture(glow::TEXTURE3);
                gl.bind_texture(glow::TEXTURE_2D, Some(targets.velocity));
                
                let light = self.scene.primary_light;
                let light_dir = (light.target - light.position).normalize_or_zero();
                let projection = frame.camera.projection;
                let view = frame.camera.view;
                let inv_proj = projection.inverse();
                let inv_view = view.inverse();
                let camera_pos = frame.camera.position;
                
                // CSM data for volumetric
                let half_extent = light.shadow.ortho_half_extent;
                let near = light.shadow.near;
                let far = light.shadow.far;
                let lambda = 0.95;
                let mut csm_splits = [0.0f32; 3];
                let mut cascade_vps = [Mat4::IDENTITY; 3];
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
                
                self.volumetric_program.set_mat4(gl, "u_inv_view", &inv_view);
                self.volumetric_program.set_mat4(gl, "u_inv_proj", &inv_proj);
                self.volumetric_program.set_mat4(gl, "u_light_vp", &light_view_projection);
                self.volumetric_program.set_vec3(gl, "u_light_dir", light_dir);
                self.volumetric_program.set_vec3(gl, "u_camera_pos", camera_pos);
                self.volumetric_program.set_vec2(gl, "u_screen_size", Vec2::new(targets.width as f32, targets.height as f32));
                self.volumetric_program.set_vec2(gl, "u_inv_screen_size", Vec2::new(1.0 / targets.width as f32, 1.0 / targets.height as f32));
                self.volumetric_program.set_float(gl, "u_max_distance", 200.0);
                self.volumetric_program.set_int(gl, "u_num_steps", 64);
                self.volumetric_program.set_float(gl, "u_density", self.volumetric_density);
                self.volumetric_program.set_float(gl, "u_decay", self.volumetric_decay);
                self.volumetric_program.set_float(gl, "u_weight", self.volumetric_weight);
                self.volumetric_program.set_float(gl, "u_exposure", self.ae_exposure);
                self.volumetric_program.set_int(gl, "u_enable_temporal", 1);
                self.volumetric_program.set_float(gl, "u_temporal_weight", 0.9);
                self.volumetric_program.set_int(gl, "u_use_csm", 1);
                self.volumetric_program.set_vec3(gl, "u_csm_splits", csm_splits.into());
                for i in 0..3 {
                    self.volumetric_program.set_mat4(gl, &format!("u_csm_cascade_vp[{}]", i), &cascade_vps[i]);
                }
                
                draw_fullscreen(gl, self.fullscreen_vao);
            }
            targets.volumetric
        } else {
            history_read
        };

        // Final present: render to default framebuffer (with volumetric if enabled)
        {
            unsafe {
                gl.bind_framebuffer(glow::FRAMEBUFFER, None);
                gl.viewport(0, 0, targets.width as i32, targets.height as i32);
                gl.disable(glow::DEPTH_TEST);
                gl.depth_mask(false);
                gl.disable(glow::CULL_FACE);
                gl.disable(glow::BLEND);
                gl.clear_color(0.0, 0.0, 0.0, 1.0);
                gl.clear(glow::COLOR_BUFFER_BIT);
                
                self.composite_program.bind(gl);
                gl.active_texture(glow::TEXTURE0);
                gl.bind_texture(glow::TEXTURE_2D, Some(source_for_final));
                gl.active_texture(glow::TEXTURE1);
                gl.bind_texture(glow::TEXTURE_2D, Some(targets.bloom_a));
                gl.active_texture(glow::TEXTURE2);
                gl.bind_texture(glow::TEXTURE_2D, Some(targets.ssao_a));
                gl.active_texture(glow::TEXTURE3);
                gl.bind_texture(glow::TEXTURE_2D, Some(targets.ssr));
                self.composite_program.set_float(gl, "u_exposure", self.ae_exposure);
                self.composite_program.set_float(gl, "u_bloom_strength", 1.0);
                self.composite_program.set_float(gl, "u_ssao_strength", 1.0);
                self.composite_program.set_float(gl, "u_ssr_strength", 1.0);
                draw_fullscreen(gl, self.fullscreen_vao);
            }
}

        // Advance TAA sample index for next frame;
        self.taa_sample_index = (self.taa_sample_index + 1) % 8;
        
        if !frame.ui_vertices.is_empty() {
            unsafe {
                gl.enable(glow::BLEND);
                gl.blend_func(glow::SRC_ALPHA, glow::ONE_MINUS_SRC_ALPHA);
                gl.disable(glow::DEPTH_TEST);
                gl.depth_mask(false);

                self.ui_program.bind(gl);
                gl.active_texture(glow::TEXTURE0);
                gl.bind_texture(glow::TEXTURE_2D, Some(self.font));
                gl.bind_vertex_array(Some(self.ui_vao));
                gl.bind_buffer(glow::ARRAY_BUFFER, Some(self.ui_vbo));
                gl.buffer_data_u8_slice(
                    glow::ARRAY_BUFFER,
                    bytemuck::cast_slice(frame.ui_vertices),
                    glow::DYNAMIC_DRAW,
                );
                gl.draw_arrays(glow::TRIANGLES, 0, frame.ui_vertices.len() as i32);
                gl.disable(glow::BLEND);
                gl.bind_vertex_array(None);
            }
        }

        // Capture the back buffer before it is presented. The UI pass above has
        // already drawn into the default framebuffer, so the PNG matches the
        // frame the user is looking at.
        let capture_result = if self.capture_requested {
            self.capture_requested = false;
            self.capture_framebuffer()
        } else {
            Ok(())
        };

        self.context.swap_buffers()?;
        capture_result?;
        self.stats.vertices = self.scene.total_vertices;
        self.stats.triangles = self.scene.total_vertices / 3;
        // Update history index in self.targets for next frame
        if let Some(targets) = self.targets.as_mut() {
            targets.history_index = history_index;
        }
        Ok(())
    }
    }

    /// Uploads the R8 glyph atlas. The texture is recreated when its size
    /// changes; otherwise only the dirty sub-rectangles are copied.
    fn upload_ui_atlas(&mut self, atlas: &UiAtlasFrame<'_>) -> Result<()> {
        let gl = self.context.glow();
        let size = (atlas.width.max(1), atlas.height.max(1));
        if atlas.full || self.font_size != size {
            unsafe { gl.delete_texture(self.font) };
            self.font = unsafe { texture_2d_r8(gl, size.0, size.1, atlas.pixels) }?;
            self.font_size = size;
            return Ok(());
        }

        unsafe {
            gl.bind_texture(glow::TEXTURE_2D, Some(self.font));
            gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, size.0 as i32);
            for rect in atlas.dirty {
                if rect.w == 0 || rect.h == 0 {
                    continue;
                }
                let offset = (rect.y * size.0 + rect.x) as usize;
                let Some(slice) = atlas.pixels.get(offset..) else {
                    continue;
                };
                gl.tex_sub_image_2d(
                    glow::TEXTURE_2D,
                    0,
                    rect.x as i32,
                    rect.y as i32,
                    rect.w as i32,
                    rect.h as i32,
                    glow::RED,
                    glow::UNSIGNED_BYTE,
                    glow::PixelUnpackData::Slice(Some(slice)),
                );
            }
            gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, 0);
            gl.bind_texture(glow::TEXTURE_2D, None);
        }
        Ok(())
    }

    fn capture_framebuffer(&self) -> Result<()> {
        use std::time::{SystemTime, UNIX_EPOCH};
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let filename = format!("screenshot_{timestamp}.png");
        let gl = self.context.glow();
        let (width, height) = self.extent();
        if width == 0 || height == 0 {
            anyhow::bail!("cannot capture a zero-sized framebuffer");
        }
        let pixels = unsafe {
            let mut data = vec![0u8; (width * height * 4) as usize];
            gl.read_pixels(
                0,
                0,
                width as i32,
                height as i32,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                glow::PixelPackData::Slice(Some(&mut data)),
            );
            data
        };
        // Flip vertically because OpenGL origin is bottom-left.
        let mut flipped = vec![0u8; (width * height * 4) as usize];
        for y in 0..height {
            let src_row = &pixels[(y * width * 4) as usize..((y + 1) * width * 4) as usize];
            let dst_row = &mut flipped
                [((height - 1 - y) * width * 4) as usize..((height - y) * width * 4) as usize];
            dst_row.copy_from_slice(src_row);
        }
        let mut file = std::fs::File::create(&filename)
            .with_context(|| format!("failed to create {filename}"))?;
        let mut encoder = png::Encoder::new(&mut file, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder
            .write_header()
            .context("failed to write PNG header")?;
        writer
            .write_image_data(&flipped)
            .context("failed to write PNG image data")?;
        eprintln!("[engine-opengl] screenshot saved to {filename}");
        Ok(())
    }

    pub fn wait_idle(&self) -> Result<()> {
        unsafe { self.context.glow().finish() };
        Ok(())
    }

    /// Debug visualization of the forward pass.
    pub fn set_debug_view(&mut self, view: DebugView) {
        if let Some(targets) = &mut self.targets {
            targets.debug_view = view;
        }
    }

    /// Enable/disable TAA.
    pub fn set_taa_enabled(&mut self, _enabled: bool) {
        // TAA is always on in our pipeline
    }

    /// Enable/disable SSR.
    pub fn set_ssr_enabled(&mut self, _enabled: bool) {
        // SSR is integrated into composite pass
    }

    /// Set SSR quality (low|medium|high|ultra).
    pub fn set_ssr_quality(&mut self, quality: &str) {
        match quality {
            "low" => {}
            "medium" => {}
            "high" => {}
            "ultra" => {}
            _ => {}
        }
    }

    /// Set number of CSM cascades.
    pub fn set_csm_cascades(&mut self, _cascades: usize) {
        // Would need to recreate shadow resources
    }

    /// Set CSM PSSM split lambda.
    pub fn set_csm_split_lambda(&mut self, _lambda: f32) {
        // Would need to recompute cascade splits
    }

    /// Enable/disable auto-exposure.
    pub fn set_auto_exposure(&mut self, _enabled: bool) {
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

    pub fn stats(&self) -> RenderStats {
        self.stats
    }

    pub fn extent(&self) -> (u32, u32) {
        self.size
    }

    pub fn vsync(&self) -> VsyncMode {
        self.vsync
    }

    pub fn set_vsync(&mut self, vsync: VsyncMode) -> Result<()> {
        self.vsync = vsync;
        self.context.set_vsync(vsync)
    }
}

impl Renderer for OpenGlRenderer {
    fn backend(&self) -> BackendKind {
        BackendKind::OpenGl
    }

    fn resize(&mut self, width: u32, height: u32) -> Result<()> {
        OpenGlRenderer::resize(self, width, height)
    }

    fn render(&mut self, frame: &FrameData<'_>) -> Result<()> {
        OpenGlRenderer::render(self, frame)
    }

    fn wait_idle(&self) -> Result<()> {
        OpenGlRenderer::wait_idle(self)
    }

    fn stats(&self) -> RenderStats {
        OpenGlRenderer::stats(self)
    }

    fn extent(&self) -> (u32, u32) {
        OpenGlRenderer::extent(self)
    }

    fn set_vsync(&mut self, vsync: VsyncMode) -> Result<()> {
        OpenGlRenderer::set_vsync(self, vsync)
    }

    fn vsync(&self) -> VsyncMode {
        self.vsync
    }

    fn screenshot(&mut self) -> Result<()> {
        // The capture has to happen after the UI pass has drawn into the
        // default framebuffer. `render` performs it right before swapping.
        self.capture_requested = true;
        Ok(())
    }
}

impl Drop for OpenGlRenderer {
    fn drop(&mut self) {
        let gl = self.context.glow();
        unsafe {
            for mesh in &self.scene.meshes {
                mesh.destroy(gl);
            }
            gl.delete_texture(self.scene.albedo);
            for &fbo in &self.csm_shadow_fbo {
                gl.delete_framebuffer(fbo);
            }
            gl.delete_texture(self.csm_shadow);
            gl.delete_texture(self.font);
            gl.delete_texture(self.irradiance);
            gl.delete_texture(self.prefiltered);
            gl.delete_vertex_array(self.fullscreen_vao);
            gl.delete_vertex_array(self.ui_vao);
            gl.delete_buffer(self.ui_vbo);
            gl.delete_buffer(self.light_ubo);
            if let Some(targets) = self.targets.take() {
                targets.destroy(gl);
            }
        }
        for program in [
            &self.world_program,
            &self.shadow_program,
            &self.bright_program,
            &self.blur_program,
            &self.ssao_program,
            &self.ssao_blur_program,
            &self.composite_program,
            &self.ui_program,
        ] {
            program.destroy(gl);
        }
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn blur_pass(
    gl: &glow::Context,
    fbo: glow::Framebuffer,
    source: glow::Texture,
    width: u32,
    height: u32,
    direction: Vec2,
    clear: [f32; 4],
    program: &mut ShaderProgram,
    fullscreen_vao: glow::VertexArray,
) {
    unsafe {
        begin_fullscreen_pass(gl, fbo, width, height, clear);
        program.bind(gl);
        program.set_vec2(gl, "u_direction", direction);
        gl.active_texture(glow::TEXTURE0);
        gl.bind_texture(glow::TEXTURE_2D, Some(source));
        draw_fullscreen(gl, fullscreen_vao);
    }
}

unsafe fn bind_sampler(gl: &glow::Context, program: &mut ShaderProgram, name: &str, unit: i32) {
    if let Some(location) = program.uniform_location(gl, name) {
        unsafe { gl.uniform_1_i32(Some(&location), unit) };
    }
}

unsafe fn begin_fullscreen_pass(
    gl: &glow::Context,
    fbo: glow::Framebuffer,
    width: u32,
    height: u32,
    clear: [f32; 4],
) {
    unsafe {
        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(fbo));
        gl.viewport(0, 0, width as i32, height as i32);
        gl.disable(glow::DEPTH_TEST);
        gl.depth_mask(false);
        gl.disable(glow::CULL_FACE);
        gl.disable(glow::BLEND);
        gl.clear_color(clear[0], clear[1], clear[2], clear[3]);
        gl.clear(glow::COLOR_BUFFER_BIT);
    }
}

unsafe fn draw_fullscreen(gl: &glow::Context, vao: glow::VertexArray) {
    unsafe {
        gl.bind_vertex_array(Some(vao));
        gl.draw_arrays(glow::TRIANGLES, 0, 3);
    }
}

unsafe fn texture_2d_r8(
    gl: &glow::Context,
    width: u32,
    height: u32,
    pixels: &[u8],
) -> Result<glow::Texture> {
    let texture = unsafe { gl.create_texture() }
        .map_err(|error| anyhow!("failed to create the UI atlas texture: {error}"))?;
    unsafe {
        gl.bind_texture(glow::TEXTURE_2D, Some(texture));
        gl.tex_image_2d(
            glow::TEXTURE_2D,
            0,
            glow::R8 as i32,
            width as i32,
            height as i32,
            0,
            glow::RED,
            glow::UNSIGNED_BYTE,
            glow::PixelUnpackData::Slice(Some(pixels)),
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_WRAP_S,
            glow::CLAMP_TO_EDGE as i32,
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_WRAP_T,
            glow::CLAMP_TO_EDGE as i32,
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_MIN_FILTER,
            glow::LINEAR as i32,
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_MAG_FILTER,
            glow::LINEAR as i32,
        );
        gl.bind_texture(glow::TEXTURE_2D, None);
    }
    Ok(texture)
}

unsafe fn texture_2d_rgba8(
    gl: &glow::Context,
    width: u32,
    height: u32,
    pixels: &[u8],
    nearest_filter: bool,
) -> Result<glow::Texture> {
    let texture = unsafe { gl.create_texture() }
        .map_err(|error| anyhow!("failed to create a texture: {error}"))?;
    unsafe {
        gl.bind_texture(glow::TEXTURE_2D, Some(texture));
        gl.tex_image_2d(
            glow::TEXTURE_2D,
            0,
            glow::RGBA8 as i32,
            width as i32,
            height as i32,
            0,
            glow::RGBA,
            glow::UNSIGNED_BYTE,
            glow::PixelUnpackData::Slice(Some(pixels)),
        );
        // World UVs are tiled in world space and routinely exceed 1.0.
        // Repeat wrapping matches the Vulkan backend; clamping stretched the
        // last texel across entire walls and looked blurry.
        gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_S, glow::REPEAT as i32);
        gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_T, glow::REPEAT as i32);
        if nearest_filter {
            gl.tex_parameter_i32(
                glow::TEXTURE_2D,
                glow::TEXTURE_MIN_FILTER,
                glow::NEAREST as i32,
            );
            gl.tex_parameter_i32(
                glow::TEXTURE_2D,
                glow::TEXTURE_MAG_FILTER,
                glow::NEAREST as i32,
            );
        } else {
            gl.tex_parameter_i32(
                glow::TEXTURE_2D,
                glow::TEXTURE_MIN_FILTER,
                glow::LINEAR_MIPMAP_LINEAR as i32,
            );
            gl.tex_parameter_i32(
                glow::TEXTURE_2D,
                glow::TEXTURE_MAG_FILTER,
                glow::LINEAR as i32,
            );
            gl.generate_mipmap(glow::TEXTURE_2D);
        }
        gl.bind_texture(glow::TEXTURE_2D, None);
    }
    Ok(texture)
}

unsafe fn cubemap_environment(
    gl: &glow::Context,
    base_size: u32,
    levels: &[Vec<f32>],
) -> Result<glow::Texture> {
    let texture = unsafe { gl.create_texture() }
        .map_err(|error| anyhow!("failed to create a cubemap: {error}"))?;
    // RGBA32F is filterable on desktop but not guaranteed by OpenGL ES 3.0.
    // RGBA16F is core-filterable there and more than enough for the procedural
    // environment (values peak around 50).
    #[cfg(target_os = "android")]
    let internal_format = glow::RGBA16F as i32;
    #[cfg(not(target_os = "android"))]
    let internal_format = glow::RGBA32F as i32;
    unsafe {
        gl.bind_texture(glow::TEXTURE_CUBE_MAP, Some(texture));
        for (mip, pixels) in levels.iter().enumerate() {
            let size = (base_size >> mip).max(1);
            let bytes: &[u8] = bytemuck::cast_slice(pixels);
            let face_size = bytes.len() / 6;
            for face in 0..6 {
                let start = face * face_size;
                gl.tex_image_2d(
                    glow::TEXTURE_CUBE_MAP_POSITIVE_X + face as u32,
                    mip as i32,
                    internal_format,
                    size as i32,
                    size as i32,
                    0,
                    glow::RGBA,
                    glow::FLOAT,
                    glow::PixelUnpackData::Slice(Some(&bytes[start..start + face_size])),
                );
            }
        }
        let has_mips = levels.len() > 1;
        gl.tex_parameter_i32(
            glow::TEXTURE_CUBE_MAP,
            glow::TEXTURE_MIN_FILTER,
            if has_mips {
                glow::LINEAR_MIPMAP_LINEAR as i32
            } else {
                glow::LINEAR as i32
            },
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_CUBE_MAP,
            glow::TEXTURE_MAG_FILTER,
            glow::LINEAR as i32,
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_CUBE_MAP,
            glow::TEXTURE_MAX_LEVEL,
            (levels.len().saturating_sub(1)) as i32,
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_CUBE_MAP,
            glow::TEXTURE_WRAP_S,
            glow::CLAMP_TO_EDGE as i32,
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_CUBE_MAP,
            glow::TEXTURE_WRAP_T,
            glow::CLAMP_TO_EDGE as i32,
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_CUBE_MAP,
            glow::TEXTURE_WRAP_R,
            glow::CLAMP_TO_EDGE as i32,
        );
        gl.bind_texture(glow::TEXTURE_CUBE_MAP, None);
    }
    Ok(texture)
}

unsafe fn color_texture(
    gl: &glow::Context,
    width: u32,
    height: u32,
    internal_format: i32,
    format: u32,
    data_type: u32,
) -> Result<glow::Texture> {
    let texture = unsafe { gl.create_texture() }
        .map_err(|error| anyhow!("failed to create a color target: {error}"))?;
    unsafe {
        gl.bind_texture(glow::TEXTURE_2D, Some(texture));
        gl.tex_image_2d(
            glow::TEXTURE_2D,
            0,
            internal_format,
            width as i32,
            height as i32,
            0,
            format,
            data_type,
            glow::PixelUnpackData::Slice(None),
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_MIN_FILTER,
            glow::LINEAR as i32,
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_MAG_FILTER,
            glow::LINEAR as i32,
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_WRAP_S,
            glow::CLAMP_TO_EDGE as i32,
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_WRAP_T,
            glow::CLAMP_TO_EDGE as i32,
        );
        gl.bind_texture(glow::TEXTURE_2D, None);
    }
    Ok(texture)
}

unsafe fn depth_texture(gl: &glow::Context, width: u32, height: u32) -> Result<glow::Texture> {
    let texture = unsafe { gl.create_texture() }
        .map_err(|error| anyhow!("failed to create a depth target: {error}"))?;
    // CLAMP_TO_BORDER is core in desktop GL but not in OpenGL ES 3.0.
    #[cfg(target_os = "android")]
    let border_wrap = glow::CLAMP_TO_EDGE;
    #[cfg(not(target_os = "android"))]
    let border_wrap = glow::CLAMP_TO_BORDER;
    unsafe {
        gl.bind_texture(glow::TEXTURE_2D, Some(texture));
        gl.tex_image_2d(
            glow::TEXTURE_2D,
            0,
            glow::DEPTH_COMPONENT24 as i32,
            width as i32,
            height as i32,
            0,
            glow::DEPTH_COMPONENT,
            glow::UNSIGNED_INT,
            glow::PixelUnpackData::Slice(None),
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_MIN_FILTER,
            glow::NEAREST as i32,
        );
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_MAG_FILTER,
            glow::NEAREST as i32,
        );
        gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_S, border_wrap as i32);
        gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_T, border_wrap as i32);
        gl.tex_parameter_i32(
            glow::TEXTURE_2D,
            glow::TEXTURE_COMPARE_MODE,
            glow::NONE as i32,
        );
        gl.bind_texture(glow::TEXTURE_2D, None);
    }
    Ok(texture)
}

unsafe fn framebuffer(
    gl: &glow::Context,
    color: Option<glow::Texture>,
    depth: Option<glow::Texture>,
) -> Result<glow::Framebuffer> {
    let fbo = unsafe { gl.create_framebuffer() }
        .map_err(|error| anyhow!("failed to create a framebuffer: {error}"))?;
    unsafe {
        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(fbo));
        gl.framebuffer_texture_2d(
            glow::FRAMEBUFFER,
            glow::COLOR_ATTACHMENT0,
            glow::TEXTURE_2D,
            color,
            0,
        );
        if let Some(depth) = depth {
            gl.framebuffer_texture_2d(
                glow::FRAMEBUFFER,
                glow::DEPTH_ATTACHMENT,
                glow::TEXTURE_2D,
                Some(depth),
                0,
            );
        }
        let status = gl.check_framebuffer_status(glow::FRAMEBUFFER);
        gl.bind_framebuffer(glow::FRAMEBUFFER, None);
        if status != glow::FRAMEBUFFER_COMPLETE {
            gl.delete_framebuffer(fbo);
            bail!("OpenGL framebuffer is incomplete (status 0x{status:04X})");
        }
    }
    Ok(fbo)
}

unsafe fn depth_only_framebuffer(
    gl: &glow::Context,
    depth: glow::Texture,
) -> Result<glow::Framebuffer> {
    let fbo = unsafe { gl.create_framebuffer() }
        .map_err(|error| anyhow!("failed to create the shadow framebuffer: {error}"))?;
    unsafe {
        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(fbo));
        gl.framebuffer_texture_2d(
            glow::FRAMEBUFFER,
            glow::DEPTH_ATTACHMENT,
            glow::TEXTURE_2D,
            Some(depth),
            0,
        );
        // `glDrawBuffer` is desktop-only; OpenGL ES 3.0 uses `glDrawBuffers`.
        #[cfg(target_os = "android")]
        gl.draw_buffers(&[glow::NONE]);
        #[cfg(not(target_os = "android"))]
        gl.draw_buffer(glow::NONE);
        gl.read_buffer(glow::NONE);
        let status = gl.check_framebuffer_status(glow::FRAMEBUFFER);
        gl.bind_framebuffer(glow::FRAMEBUFFER, None);
        if status != glow::FRAMEBUFFER_COMPLETE {
            gl.delete_framebuffer(fbo);
            bail!("OpenGL shadow framebuffer is incomplete (status 0x{status:04X})");
        }
    }
    Ok(fbo)
}

unsafe fn depth_texture_array(
    gl: &glow::Context,
    width: u32,
    height: u32,
    layers: i32,
) -> Result<glow::Texture> {
    let texture = unsafe { gl.create_texture() }
        .map_err(|error| anyhow!("failed to create depth texture array: {error}"))?;
    unsafe {
        gl.bind_texture(glow::TEXTURE_2D_ARRAY, Some(texture));
        gl.tex_storage_3d(
            glow::TEXTURE_2D_ARRAY,
            1,
            glow::DEPTH_COMPONENT32F,
            width as i32,
            height as i32,
            layers,
        );
        gl.tex_parameter_i32(glow::TEXTURE_2D_ARRAY, glow::TEXTURE_MIN_FILTER, glow::LINEAR as i32);
        gl.tex_parameter_i32(glow::TEXTURE_2D_ARRAY, glow::TEXTURE_MAG_FILTER, glow::LINEAR as i32);
        gl.tex_parameter_i32(glow::TEXTURE_2D_ARRAY, glow::TEXTURE_WRAP_S, glow::CLAMP_TO_BORDER as i32);
        gl.tex_parameter_i32(glow::TEXTURE_2D_ARRAY, glow::TEXTURE_WRAP_T, glow::CLAMP_TO_BORDER as i32);
        gl.tex_parameter_i32(glow::TEXTURE_2D_ARRAY, glow::TEXTURE_COMPARE_MODE, glow::COMPARE_REF_TO_TEXTURE as i32);
        gl.tex_parameter_i32(glow::TEXTURE_2D_ARRAY, glow::TEXTURE_COMPARE_FUNC, glow::LEQUAL as i32);
        let border_color: [f32; 4] = [1.0, 1.0, 1.0, 1.0];
        gl.tex_parameter_f32_slice(glow::TEXTURE_2D_ARRAY, glow::TEXTURE_BORDER_COLOR, &border_color);
        gl.bind_texture(glow::TEXTURE_2D_ARRAY, None);
    }
    Ok(texture)
}

unsafe fn framebuffer_layer(
    gl: &glow::Context,
    depth: glow::Texture,
    layer: u32,
) -> Result<glow::Framebuffer> {
    let fbo = unsafe { gl.create_framebuffer() }
        .map_err(|error| anyhow!("failed to create CSM cascade framebuffer: {error}"))?;
    unsafe {
        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(fbo));
        gl.framebuffer_texture_layer(
            glow::FRAMEBUFFER,
            glow::DEPTH_ATTACHMENT,
            Some(depth),
            0,
            layer as i32,
        );
        #[cfg(target_os = "android")]
        gl.draw_buffers(&[glow::NONE]);
        #[cfg(not(target_os = "android"))]
        gl.draw_buffer(glow::NONE);
        gl.read_buffer(glow::NONE);
        let status = gl.check_framebuffer_status(glow::FRAMEBUFFER);
        gl.bind_framebuffer(glow::FRAMEBUFFER, None);
        if status != glow::FRAMEBUFFER_COMPLETE {
            gl.delete_framebuffer(fbo);
            bail!("OpenGL CSM cascade framebuffer is incomplete (status 0x{status:04X})");
        }
    }
    Ok(fbo)
}

fn visible_meshes(meshes: &[GpuMesh], planes: &[Vec4; 6]) -> Vec<usize> {
    meshes
        .iter()
        .enumerate()
        .filter(|(_, mesh)| frustum_aabb_intersect(planes, &mesh.bounds))
        .map(|(index, _)| index)
        .collect()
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
