// Screen-space volumetric lighting (light shafts / god rays)
// Ray marches from camera through shadow map to compute sun shafts
#version 450

layout(binding = 0) uniform sampler2D hdr_color;      // HDR scene color
layout(binding = 1) uniform sampler2D depth_tex;      // Depth buffer
layout(binding = 2) uniform sampler2DArray shadow_sampler; // Shadow map (or CSM array)
layout(binding = 3) uniform sampler2D velocity_tex;   // Motion vectors for temporal

layout(location = 0) in vec2 frag_uv;
layout(location = 0) out vec4 out_color;

layout(push_constant) uniform VolumetricConstants {
    mat4 inv_view;              // Inverse view matrix
    mat4 inv_proj;              // Inverse projection matrix
    mat4 light_view;            // Light view matrix (without projection)
    vec3 light_dir;             // Light direction (toward surface)
    float max_distance;         // Max ray march distance
    float density;              // Volumetric density multiplier
    vec3 csm_splits;            // CSM cascade splits
} pc;

// Constants (removed from push constants to fit in 256 bytes)
const float EXPOSURE = 1.0;
const int NUM_STEPS = 64;
const int ENABLE_TEMPORAL = 1;
const int USE_CSM = 1;

// Reconstruct view-space position from depth
vec3 reconstruct_position(vec2 uv, float depth) {
    vec4 clip = vec4(uv * 2.0 - 1.0, depth, 1.0);
    vec4 view = pc.inv_proj * clip;
    return view.xyz / view.w;
}

float sample_shadow(vec3 pos) {
    // CSM is always enabled
    {
        // CSM cascade selection
        vec4 light_clip = pc.light_view * vec4(pos, 1.0);
        float light_z = light_clip.z / light_clip.w;
        
        int cascade = 2;
        if (light_z < pc.csm_splits.y) cascade = 1;
        if (light_z < pc.csm_splits.x) cascade = 0;
        
        // Compute cascade projection matrix from csm_splits
        float cascade_half_extent = pc.csm_splits[cascade];
        float cascade_near = cascade == 0 ? pc.csm_splits.x : pc.csm_splits[cascade - 1];
        float cascade_far = pc.csm_splits[cascade];
        
        // Orthographic projection for this cascade
        mat4 cascade_proj = mat4(
            vec4(1.0 / cascade_half_extent, 0.0, 0.0, 0.0),
            vec4(0.0, 1.0 / cascade_half_extent, 0.0, 0.0),
            vec4(0.0, 0.0, -2.0 / (cascade_far - cascade_near), 0.0),
            vec4(0.0, 0.0, -(cascade_far + cascade_near) / (cascade_far - cascade_near), 1.0)
        );
        
        mat4 cascade_vp = cascade_proj * pc.light_view;
        vec4 lp = cascade_vp * vec4(pos, 1.0);
        vec3 proj = lp.xyz / lp.w;
        proj.xy = proj.xy * 0.5 + 0.5;
        
        if (proj.z > 1.0 || proj.z < 0.0) return 1.0;
        if (proj.x < 0.0 || proj.x > 1.0 || proj.y < 0.0 || proj.y > 1.0) return 1.0;
        
return texture(shadow_sampler, vec3(proj.xy, float(cascade))).r;
    }
}

void main() {
    // Read HDR color and depth
    vec3 color = texture(hdr_color, frag_uv).rgb;
    float depth = texture(depth_tex, frag_uv).r;
    
    // Skip if background (depth = 1.0)
    if (depth >= 1.0) {
        out_color = vec4(color * EXPOSURE, 1.0);
        return;
    }
    
    // Reconstruct view-space position
    vec3 view_pos = reconstruct_position(frag_uv, depth);
    
    // View direction
    vec3 view_dir = normalize(-view_pos);
    vec3 light_dir = normalize(pc.light_dir);
    
    // Ray march from camera toward fragment
    // We march from camera to fragment position, sampling shadow at each step
    float step_size = pc.max_distance / float(NUM_STEPS);
    float distance = 0.0;
    vec3 volumetric = vec3(0.0);
    
    // Start from camera (extract camera position from inverse view matrix)
    vec3 ray_origin = (pc.inv_view * vec4(0.0, 0.0, 0.0, 1.0)).xyz;
    vec3 ray_dir = normalize(view_pos - ray_origin);
    float total_dist = length(view_pos - ray_origin);
    
    // Limit march distance to fragment distance
    float max_dist = min(pc.max_distance, total_dist);
    int steps = int(max_dist / step_size);
    steps = clamp(steps, 1, NUM_STEPS);
    step_size = max_dist / float(steps);
    
    // Henyey-Greenstein phase function for Mie scattering (forward scattering)
    float g = 0.8; // Strong forward scattering for sun shafts
    vec3 light_dir_normalized = normalize(light_dir);
    
    for (int i = 0; i < steps; i++) {
        vec3 sample_pos = ray_origin + ray_dir * distance;
        
        // Sample shadow at this position
        float shadow = sample_shadow(sample_pos);
        
        // Phase function: (1 - g^2) / (1 + g^2 - 2g*cos(theta))^(3/2)
        float cos_theta = dot(-ray_dir, light_dir_normalized);
        float phase = (1.0 - g * g) / pow(1.0 + g * g - 2.0 * g * cos_theta, 1.5);
        
        // Only add volumetric lighting where there's light (shadow = 1)
        // This creates the god rays effect - light only where not in shadow
        float light_contribution = shadow * phase;
        
        volumetric += light_contribution * step_size;
        
        distance += step_size;
    }
    
// Apply density and weight
        volumetric *= pc.density;
        
        // Clamp
        volumetric = clamp(volumetric, 0.0, 10.0);
        
        // Sun color (warm)
        vec3 sun_color = vec3(1.0, 0.9, 0.7);
        volumetric *= sun_color;
        
        // Apply exposure
        vec3 result = (color + volumetric) * EXPOSURE;
    
    // Tone map
    vec3 ldr = vec3(1.0) - exp(-result);
    ldr = pow(ldr, vec3(1.0 / 2.2));
    
    out_color = vec4(ldr, 1.0);
}