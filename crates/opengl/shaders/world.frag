#version 330 core

uniform sampler2D world_sampler;
uniform sampler2DArray shadow_sampler;  // CSM texture array
uniform samplerCube irradiance_map;
uniform samplerCube prefiltered_map;

layout(std140) uniform LightBuffer {
    vec4 position_radius[8];
    vec4 color_intensity[8];
} lights;

uniform mat4 u_light_vp;
uniform vec4 u_light_dir_he;   // xyz = light direction (toward surface), w = ortho_half_extent
uniform vec4 u_light_color;    // rgb = color * intensity, a = sun_angular_diameter
uniform vec4 u_camera_pos;
uniform vec4 u_screen_and_debug;
uniform vec4 u_material;
uniform mat4 u_prev_mvp;       // Previous frame's MVP for velocity
// CSM data
uniform vec3 u_csm_splits;           // Cascade split distances (view-space Z)
uniform mat4 u_csm_cascade_vp[3];    // Cascade view-projection matrices

in vec3 frag_color;
in vec3 frag_normal;
in vec3 frag_pos;
in vec2 frag_uv;
in float frag_emission;
in vec2 frag_material;
in vec2 frag_velocity;  // Screen-space motion vector

out vec4 out_color;

#define PI 3.14159265359
#define INV_PI 0.31830988618
// PREFILTERED_MIP_LEVELS - 1 in crates/assets/src/environment.rs.
#define PREFILTERED_MAX_LOD 7.0

float D_GGX(vec3 N, vec3 H, float r) {
    float a = r * r;
    float a2 = a * a;
    float NdotH = max(dot(N, H), 0.0);
    float d = NdotH * NdotH * (a2 - 1.0) + 1.0;
    return a2 / (PI * d * d);
}

float G_SmithGGX(vec3 N, vec3 V, vec3 L, float r) {
    float a2 = r * r;
    float NdotV = max(dot(N, V), 0.0);
    float NdotL = max(dot(N, L), 0.0);
    float GV = NdotV / (NdotV * (1.0 - a2) + a2);
    float GL = NdotL / (NdotL * (1.0 - a2) + a2);
    return GV * GL;
}

vec3 F_Schlick(vec3 F0, float cosTheta) {
    return F0 + (1.0 - F0) * pow(1.0 - cosTheta, 5.0);
}

// Karis' split-sum environment BRDF approximation.
vec2 env_brdf(float roughness, float NdotV) {
    const vec4 c0 = vec4(-1.0, -0.0275, -0.572, 0.022);
    const vec4 c1 = vec4(1.0, 0.0425, 1.04, -0.04);
    vec4 r = roughness * c0 + c1;
    float a004 = min(r.x * r.x, exp2(-9.28 * NdotV)) * r.x + r.y;
    return vec2(-1.04, 1.04) * a004 + r.zw;
}

// PCSS (Percentage-Closer Soft Shadows) for realistic penumbra.
float calc_shadow(vec3 pos, vec3 normal, vec3 light_dir) {
    float NdotL = max(dot(normal, light_dir), 0.0);
    float shadow_size = float(textureSize(shadow_sampler, 0).x);
    float texel_world = 2.0 * max(u_light_dir_he.w, 1.0) / shadow_size;
    float slope = sqrt(max(1.0 - NdotL * NdotL, 0.0)) / max(NdotL, 0.15);
    vec3 sample_pos = pos + normal * min(slope, 4.0) * texel_world;

    vec4 lp = u_light_vp * vec4(sample_pos, 1.0);
    vec3 proj = lp.xyz / lp.w;
    proj.xy = proj.xy * 0.5 + 0.5;
    if (proj.z > 1.0 || proj.z < 0.0) return 1.0;
    if (proj.x < 0.0 || proj.x > 1.0 || proj.y < 0.0 || proj.y > 1.0) return 1.0;

    vec2 texel = 1.0 / vec2(textureSize(shadow_sampler, 0));
    float bias = max(0.003 * (1.0 - NdotL), 0.001);

    // Sun angular diameter in radians (passed via u_light_color.a)
    float sun_angular_diameter = u_light_color.a;
    // Light size in world units at the shadow map plane
    float light_size = sun_angular_diameter * u_light_dir_he.w;

    // Select cascade based on light-space Z
    vec4 light_clip = u_light_vp * vec4(pos, 1.0);
    float light_z = light_clip.z / light_clip.w;
    
    // Select cascade based on light-space Z (distance from camera)
    int cascade = 2; // Default to farthest
    if (light_z < u_csm_splits.y) cascade = 1;
    if (light_z < u_csm_splits.x) cascade = 0;
    
    // Get cascade-specific VP matrix
    mat4 cascade_vp = u_csm_cascade_vp[cascade];
    
    // --- Blocker search (7x7 kernel) ---
    float blocker_depth_sum = 0.0;
    int blocker_count = 0;
    const int BLOCKER_SEARCH_RADIUS = 3;
    for (int x = -BLOCKER_SEARCH_RADIUS; x <= BLOCKER_SEARCH_RADIUS; x++) {
        for (int y = -BLOCKER_SEARCH_RADIUS; y <= BLOCKER_SEARCH_RADIUS; y++) {
            vec2 offset = vec2(x, y) * texel;
            float depth = texture(shadow_sampler, vec3(proj.xy + offset, float(cascade))).r;
            if (depth < proj.z - bias) {
                blocker_depth_sum += depth;
                blocker_count++;
            }
        }
    }

    // No blockers found - fully lit
    if (blocker_count == 0) {
        return 1.0;
    }

    // Average blocker depth
    float avg_blocker_depth = blocker_depth_sum / float(blocker_count);

    // --- Penumbra calculation ---
    // penumbra = (receiver - blocker) * light_size / blocker
    float penumbra = (proj.z - avg_blocker_depth) * light_size / avg_blocker_depth;
    // Clamp penumbra to reasonable range (in shadow map texels)
    float penumbra_texels = clamp(penumbra / texel_world, 0.0, 16.0);

    // --- PCF with variable kernel size based on penumbra ---
    // Base kernel radius scales with penumbra
    int pcf_radius = int(ceil(penumbra_texels));
    pcf_radius = clamp(pcf_radius, 1, 5); // Clamp to 1-5 texels for performance

    float shadow = 0.0;
    int samples = 0;
    for (int x = -pcf_radius; x <= pcf_radius; x++) {
        for (int y = -pcf_radius; y <= pcf_radius; y++) {
            vec2 offset = vec2(x, y) * texel;
            float closest = texture(shadow_sampler, vec3(proj.xy + offset, float(cascade))).r;
            shadow += (proj.z - bias > closest) ? 0.0 : 1.0;
            samples++;
        }
    }
    return shadow / float(samples);
}

// Screen-space contact shadows for fine detail.
// Requires depth buffer bound as scene_depth_sampler.
// Ray marches from fragment towards light in screen space.
float calc_contact_shadow(vec3 pos, vec3 normal, vec3 light_dir, sampler2D scene_depth_sampler) {
    // Project fragment position to NDC
    mat4 mvp = u_light_vp; // Reuse light VP as approximation, or pass separately
    // For proper implementation, need camera MVP
    vec4 clip_pos = mvp * vec4(pos, 1.0);
    vec3 ndc = clip_pos.xyz / clip_pos.w;
    
    // Light direction in view space (approximate)
    vec4 light_view = mvp * vec4(light_dir, 0.0);
    vec3 light_ndc = normalize(light_view.xyz);
    
    // Step along light direction in NDC
    const int MAX_STEPS = 16;
    const float STEP_SIZE = 0.01;
    float contact_shadow = 1.0;
    
    vec3 current_ndc = ndc;
    for (int i = 0; i < MAX_STEPS; i++) {
        current_ndc += light_ndc * STEP_SIZE;
        
        // Convert NDC to texture coordinates
        vec2 uv = current_ndc.xy * 0.5 + 0.5;
        if (uv.x < 0.0 || uv.x > 1.0 || uv.y < 0.0 || uv.y > 1.0) break;
        
        // Sample scene depth
        float scene_depth = texture(scene_depth_sampler, uv).r;
        float ray_depth = current_ndc.z * 0.5 + 0.5;
        
        // If ray is behind scene geometry, we're in shadow
        if (ray_depth > scene_depth + 0.001) {
            contact_shadow = 0.0;
            break;
        }
        
        // Early exit if ray is far behind
        if (ray_depth > scene_depth + 0.01) {
            contact_shadow *= 0.5;
        }
    }
    
    return contact_shadow;
}

// Directional light (sun) with PCF shadow
vec3 compute_directional_light(vec3 N, vec3 V, vec3 albedo, vec3 F0,
                               float metallic, float roughness,
                               vec3 light_dir, vec3 light_color,
                               float sun_angular_diameter) {
    vec3 L = light_dir;
    float NdotL = max(dot(N, L), 0.0);
    if (NdotL <= 0.0) return vec3(0.0);

    vec3 H = normalize(V + L);
    float NDF = D_GGX(N, H, roughness);
    float G = G_SmithGGX(N, V, L, roughness);
    vec3 F = F_Schlick(F0, max(dot(H, V), 0.0));
    vec3 spec = (NDF * G * F) / (4.0 * max(dot(N, V), 0.0) * NdotL + 0.0001);
    vec3 kD = (vec3(1.0) - F) * (1.0 - metallic);

    float shadow = calc_shadow(frag_pos, N, L);

    vec3 radiance = light_color * NdotL * shadow;
    return (kD * albedo * INV_PI + spec) * radiance;
}

// Point/spot light (from UBO) without shadow
vec3 compute_extra_light(vec3 N, vec3 V, vec3 albedo, vec3 F0,
                         float metallic, float roughness,
                         vec3 light_pos, vec3 light_color, float radius) {
    vec3 delta = light_pos - frag_pos;
    float dist = length(delta);
    if (dist > radius) return vec3(0.0);

    vec3 L = delta / dist;
    float atten = pow(clamp(1.0 - dist / radius, 0.0, 1.0), 2.0);
    vec3 H = normalize(V + L);

    float NDF = D_GGX(N, H, roughness);
    float G = G_SmithGGX(N, V, L, roughness);
    vec3 F = F_Schlick(F0, max(dot(H, V), 0.0));
    vec3 spec = (NDF * G * F) / (4.0 * max(dot(N, V), 0.0) * max(dot(N, L), 0.0) + 0.0001);
    vec3 kD = (vec3(1.0) - F) * (1.0 - metallic);

    float NdotL = max(dot(N, L), 0.0);
    vec3 radiance = light_color * NdotL * atten * 4.0;
    return (kD * albedo * INV_PI + spec) * radiance;
}

void main() {
    int mode = int(u_screen_and_debug.z);
    vec3 albedo = frag_color * texture(world_sampler, frag_uv).rgb;

    if (frag_emission > 0.0) {
        out_color = vec4(albedo * frag_emission, 1.0);
        return;
    }
    if (mode == 2) { out_color = vec4(vec3(gl_FragCoord.z), 1.0); return; }
    if (mode == 1) { out_color = vec4(normalize(frag_normal) * 0.5 + 0.5, 1.0); return; }

    vec3 N = normalize(frag_normal);
    vec3 V = normalize(u_camera_pos.xyz - frag_pos);

    // Per-vertex overrides keep polished metal, rough concrete and painted
    // surfaces in one draw call. Negative components fall back to the scene.
    float metallic = clamp(frag_material.x < 0.0 ? u_material.x : frag_material.x, 0.0, 1.0);
    float roughness = clamp(frag_material.y < 0.0 ? u_material.y : frag_material.y, 0.045, 1.0);
    vec3 F0 = mix(vec3(0.04), albedo, metallic);

    // === DIRECTIONAL LIGHT (PrimaryLight / Sun) ===
    // u_light_dir_he.xyz = light direction (normalized, pointing toward surface)
    // u_light_dir_he.w = ortho_half_extent for shadow
    // u_light_color.rgb = light color * intensity
    // u_light_color.a = sun angular diameter (radians)
    vec3 light_dir = normalize(u_light_dir_he.xyz);
    vec3 light_color = u_light_color.rgb;
    float sun_angular_diameter = u_light_color.a;

    vec3 direct_light = compute_directional_light(N, V, albedo, F0, metallic, roughness,
                                                  light_dir, light_color, sun_angular_diameter);

    // === ADDITIONAL 8 LOCAL LIGHTS (point lights, no shadow) ===
    for (int i = 0; i < 8; i++) {
        if (lights.position_radius[i].w < 0.01) continue;
        vec3 lp = lights.position_radius[i].xyz;
        vec3 lc = lights.color_intensity[i].rgb * lights.color_intensity[i].a;
        float r = lights.position_radius[i].w;
        direct_light += compute_extra_light(N, V, albedo, F0, metallic, roughness, lp, lc, r);
    }

    // === IBL (ambient from sky cubemap only - NO SUN) ===
    float NdotV = max(dot(N, V), 0.0);
    vec3 F_env = F0 + (max(vec3(1.0 - roughness), F0) - F0) * pow(1.0 - NdotV, 5.0);
    vec3 kD_env = (vec3(1.0) - F_env) * (1.0 - metallic);
    vec3 irradiance = texture(irradiance_map, N).rgb;
    vec3 diffuse_ibl = kD_env * albedo * INV_PI * irradiance;
    vec3 R = reflect(-V, N);
    vec3 prefiltered = textureLod(prefiltered_map, R, roughness * PREFILTERED_MAX_LOD).rgb;
    vec2 brdf = env_brdf(roughness, NdotV);
    vec3 specular_ibl = prefiltered * (F0 * brdf.x + brdf.y);
    vec3 ambient = diffuse_ibl + specular_ibl;

    out_color = vec4(direct_light + ambient, 1.0);

    // Debug views
    if (mode == 3) { // SSR
        out_color = vec4(1.0, 0.0, 0.0, 1.0); // Placeholder
    } else if (mode == 4) { // TAA Velocity
        out_color = vec4(frag_velocity * 2.0 + 0.5, 0.0, 1.0);
    } else if (mode == 5) { // CSM Splits
        vec4 lp = u_light_vp * vec4(frag_pos, 1.0);
        float light_z = lp.z / lp.w;
        vec3 cascade_color = vec3(0.0);
        if (light_z < u_csm_splits.x) cascade_color = vec3(1.0, 0.0, 0.0);
        else if (light_z < u_csm_splits.y) cascade_color = vec3(0.0, 1.0, 0.0);
        else cascade_color = vec3(0.0, 0.0, 1.0);
        out_color = vec4(cascade_color, 1.0);
    } else if (mode == 6) { // Exposure Histogram
        float lum = dot(out_color.rgb, vec3(0.2126, 0.7152, 0.0722));
        out_color = vec4(vec3(lum), 1.0);
    } else if (mode == 7) { // Volumetric
        out_color = vec4(1.0, 0.5, 0.0, 1.0);
    } else if (mode == 8) { // Shadow Map
        vec4 lp = u_light_vp * vec4(frag_pos, 1.0);
        vec3 proj = lp.xyz / lp.w;
        proj.xy = proj.xy * 0.5 + 0.5;
        float shadow_depth = 1.0;
        if (proj.x >= 0.0 && proj.x <= 1.0 && proj.y >= 0.0 && proj.y <= 1.0 && proj.z >= 0.0 && proj.z <= 1.0) {
            shadow_depth = texture(shadow_sampler, vec3(proj.xy, 0.0)).r;
        }
        out_color = vec4(vec3(shadow_depth), 1.0);
    } else if (mode == 9) { // SSAO
        out_color = vec4(1.0, 0.0, 1.0, 1.0);
    } else if (mode == 10) { // Bloom
        out_color = vec4(1.0, 1.0, 0.0, 1.0);
    }
}