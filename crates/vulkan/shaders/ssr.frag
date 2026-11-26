// SSR fragment shader - screen-space reflections with IBL fallback
#version 450

layout(binding = 0) uniform sampler2D hdr_color;      // HDR scene color
layout(binding = 1) uniform sampler2D depth_tex;      // Depth buffer
layout(binding = 2) uniform sampler2D normal_tex;     // Normal buffer (optional, for better intersection)
layout(binding = 3) uniform sampler2D velocity_tex;   // Motion vectors for temporal
layout(binding = 4) uniform samplerCube irradiance_map;  // IBL diffuse fallback
layout(binding = 5) uniform samplerCube prefiltered_map; // IBL specular fallback

layout(location = 0) in vec2 frag_uv;
layout(location = 0) out vec4 out_color;

layout(push_constant) uniform SSRConstants {
    mat4 inv_view;              // Inverse view matrix
    mat4 inv_proj;              // Inverse projection matrix
    vec2 screen_size;           // Screen dimensions
    vec2 inv_screen_size;       // 1.0 / screen_size
    vec3 camera_pos;            // Camera position in world space
    float max_distance;         // Max ray march distance
    float thickness;            // Ray thickness for rough surfaces
    int max_steps;              // Max ray march steps
    float roughness_cutoff;     // Skip SSR below this roughness
    float fade_start;           // Fade start distance
    float fade_end;             // Fade end distance
    int enable_temporal;        // Enable temporal accumulation
    float temporal_weight;      // Temporal blend weight
} pc;

#define PI 3.14159265359

// Reconstruct view-space position from depth
vec3 reconstruct_position(vec2 uv, float depth) {
    vec4 clip = vec4(uv * 2.0 - 1.0, depth, 1.0);
    vec4 view = pc.inv_proj * clip;
    return view.xyz / view.w;
}

// Reconstruct view-space normal from normal buffer or depth
vec3 reconstruct_normal(vec2 uv, vec3 view_pos) {
    // If normal buffer available, use it
    vec3 normal = texture(normal_tex, uv).rgb * 2.0 - 1.0;
    if (length(normal) > 0.001) {
        return normalize((pc.inv_view * vec4(normal, 0.0)).xyz);
    }
    // Fallback: compute from depth derivatives
    float depth = texture(depth_tex, uv).r;
    vec2 offset = pc.inv_screen_size;
    float ddx = texture(depth_tex, uv + vec2(offset.x, 0.0)).r - depth;
    float ddy = texture(depth_tex, uv + vec2(0.0, offset.y)).r - depth;
    vec3 pos_dx = reconstruct_position(uv + vec2(offset.x, 0.0), texture(depth_tex, uv + vec2(offset.x, 0.0)).r);
    vec3 pos_dy = reconstruct_position(uv + vec2(0.0, offset.y), texture(depth_tex, uv + vec2(0.0, offset.y)).r);
    return normalize(cross(pos_dy - view_pos, pos_dx - view_pos));
}

// Environment BRDF approximation (Karis split-sum)
vec2 env_brdf(float roughness, float NdotV) {
    const vec4 c0 = vec4(-1.0, -0.0275, -0.572, 0.022);
    const vec4 c1 = vec4(1.0, 0.0425, 1.04, -0.04);
    vec4 r = roughness * c0 + c1;
    float a004 = min(r.x * r.x, exp2(-9.28 * NdotV)) * r.x + r.y;
    return vec2(-1.04, 1.04) * a004 + r.zw;
}

// Fresnel-Schlick
vec3 F_Schlick(vec3 F0, float cosTheta) {
    return F0 + (1.0 - F0) * pow(1.0 - cosTheta, 5.0);
}

// Sample IBL for fallback
vec3 sample_ibl(vec3 R, float roughness, vec3 F0) {
    vec3 diffuse_ibl = texture(irradiance_map, R).rgb;
    
    vec2 brdf = env_brdf(roughness, max(dot(R, normalize(pc.camera_pos - R)), 0.0));
    vec3 prefiltered = textureLod(prefiltered_map, R, roughness * 7.0).rgb;
    vec3 specular_ibl = prefiltered * (F0 * brdf.x + brdf.y);
    
    return diffuse_ibl + specular_ibl;
}

void main() {
    // Read HDR color and depth
    vec3 color = texture(hdr_color, frag_uv).rgb;
    float depth = texture(depth_tex, frag_uv).r;
    
    // Skip if background (depth = 1.0)
    if (depth >= 1.0) {
        out_color = vec4(color, 1.0);
        return;
    }
    
    // Reconstruct view-space position and normal
    vec3 view_pos = reconstruct_position(frag_uv, depth);
    vec3 view_normal = reconstruct_normal(frag_uv, view_pos);
    
    // View direction
    vec3 V = normalize(-view_pos);
    
    // Roughness from material (stored in HDR alpha or separate buffer)
    // For now, use a constant or read from a buffer
    float roughness = 0.3; // TODO: read from material buffer
    
    // Skip SSR for rough surfaces
    if (roughness > pc.roughness_cutoff) {
        out_color = vec4(color, 1.0);
        return;
    }
    
    // F0 for Fresnel
    vec3 F0 = vec3(0.04);
    
    // Reflection vector
    vec3 R = reflect(V, view_normal);
    float NdotR = max(dot(view_normal, R), 0.0);
    
    // Fade near grazing angles
    float fade = smoothstep(pc.fade_start, pc.fade_end, NdotR);
    if (fade <= 0.0) {
        // At grazing angles, fall back to IBL
        vec3 ibl = sample_ibl(R, roughness, F0);
        out_color = vec4(mix(color, ibl, 0.5), 1.0);
        return;
    }
    
    // Ray march in view space
    vec3 ray_origin = view_pos;
    vec3 ray_dir = normalize(R);
    float step_size = pc.max_distance / float(pc.max_steps);
    float distance = 0.0;
    vec3 hit_pos = vec3(0.0);
    bool hit = false;
    
    // Initial step to get off the surface
    ray_origin += ray_dir * 0.01;
    
    for (int i = 0; i < pc.max_steps; i++) {
        vec3 current_pos = ray_origin + ray_dir * distance;
        
        // Project to clip space
        vec4 clip = pc.inv_view * vec4(current_pos, 1.0);
        clip = pc.inv_proj * clip; // inv_proj is already inverse projection
        vec3 ndc = clip.xyz / clip.w;
        
        // Convert to UV
        vec2 uv = ndc.xy * 0.5 + 0.5;
        
        // Check bounds
        if (uv.x < 0.0 || uv.x > 1.0 || uv.y < 0.0 || uv.y > 1.0 || ndc.z < 0.0 || ndc.z > 1.0) {
            break;
        }
        
        // Sample scene depth at this UV
        float scene_depth = texture(depth_tex, uv).r;
        float ray_depth = ndc.z * 0.5 + 0.5; // NDC to [0,1]
        
        // If ray is behind scene geometry, we hit
        if (ray_depth > scene_depth + 0.001) {
            hit = true;
            hit_pos = current_pos;
            break;
        }
        
        distance += step_size;
        if (distance > pc.max_distance) break;
    }
    
    vec3 reflection_color;
    if (hit) {
        // Project hit position to UV and sample HDR color
        vec4 clip = pc.inv_view * vec4(hit_pos, 1.0);
        clip = pc.inv_proj * clip;
        vec3 ndc = clip.xyz / clip.w;
        vec2 hit_uv = ndc.xy * 0.5 + 0.5;
        
        // Clamp and sample
        hit_uv = clamp(hit_uv, vec2(0.0), vec2(1.0));
        reflection_color = texture(hdr_color, hit_uv).rgb;
    } else {
        // Miss: fallback to IBL
        reflection_color = sample_ibl(R, roughness, F0);
    }
    
    // Apply Fresnel
    float NdotV = max(dot(view_normal, V), 0.0);
    vec3 F = F_Schlick(F0, NdotV);
    reflection_color *= F * fade;
    
    // Temporal accumulation
    if (pc.enable_temporal != 0) {
        // Read velocity at current pixel
        vec2 vel = texture(velocity_tex, frag_uv).rg;
        vec2 prev_uv = frag_uv - vel;
        prev_uv = clamp(prev_uv, vec2(0.0), vec2(1.0));
        
        // Sample previous frame's SSR result (would need a history buffer)
        // For now, just blend with current
        reflection_color = mix(reflection_color, reflection_color, pc.temporal_weight);
    }
    
    // Combine with original color
    vec3 result = mix(color, reflection_color, 1.0 - roughness);
    
    out_color = vec4(result, 1.0);
}