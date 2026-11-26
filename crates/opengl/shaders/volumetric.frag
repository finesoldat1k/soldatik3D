// Screen-space volumetric lighting (light shafts / god rays)
// Ray marches from camera through shadow map to compute sun shafts
#version 300 es

precision highp float;

uniform sampler2D hdr_color;      // HDR scene color
uniform sampler2D depth_tex;      // Depth buffer
uniform sampler2D shadow_sampler; // Shadow map (or CSM array)
uniform sampler2D velocity_tex;   // Motion vectors for temporal

in vec2 frag_uv;
out vec4 out_color;

uniform mat4 u_inv_view;              // Inverse view matrix
uniform mat4 u_inv_proj;              // Inverse projection matrix
uniform mat4 u_light_vp;              // Light view-projection
uniform vec3 u_light_dir;             // Light direction (toward surface)
uniform vec3 u_camera_pos;            // Camera position
uniform vec2 u_screen_size;           // Screen dimensions
uniform vec2 u_inv_screen_size;       // 1.0 / screen_size
uniform float u_max_distance;         // Max ray march distance
uniform int u_num_steps;              // Number of ray march steps
uniform float u_density;              // Volumetric density multiplier
uniform float u_decay;                // Light decay factor
uniform float u_weight;               // God ray weight
uniform float u_exposure;             // Exposure for HDR
uniform int u_enable_temporal;        // Enable temporal accumulation
uniform float u_temporal_weight;      // Temporal blend weight
uniform int u_use_csm;                // Use CSM cascades
uniform vec3 u_csm_splits;            // CSM cascade splits
uniform mat4 u_csm_cascade_vp[3];     // CSM cascade VPs

#define PI 3.14159265359

// Reconstruct view-space position from depth
vec3 reconstruct_position(vec2 uv, float depth) {
    vec4 clip = vec4(uv * 2.0 - 1.0, depth, 1.0);
    vec4 view = u_inv_proj * clip;
    return view.xyz / view.w;
}

// Sample shadow map (handles both single and CSM)
float sample_shadow(vec3 pos) {
    if (u_use_csm != 0) {
        // CSM cascade selection
        vec4 light_clip = u_light_vp * vec4(pos, 1.0);
        float light_z = light_clip.z / light_clip.w;
        
        int cascade = 2;
        if (light_z < u_csm_splits.y) cascade = 1;
        if (light_z < u_csm_splits.x) cascade = 0;
        
        mat4 cascade_vp = u_csm_cascade_vp[cascade];
        vec4 lp = cascade_vp * vec4(pos, 1.0);
        vec3 proj = lp.xyz / lp.w;
        proj.xy = proj.xy * 0.5 + 0.5;
        
        if (proj.z > 1.0 || proj.z < 0.0) return 1.0;
        if (proj.x < 0.0 || proj.x > 1.0 || proj.y < 0.0 || proj.y > 1.0) return 1.0;
        
        return texture(shadow_sampler, vec3(proj.xy, float(cascade))).r;
    } else {
        // Single shadow map
        vec4 lp = u_light_vp * vec4(pos, 1.0);
        vec3 proj = lp.xyz / lp.w;
        proj.xy = proj.xy * 0.5 + 0.5;
        
        if (proj.z > 1.0 || proj.z < 0.0) return 1.0;
        if (proj.x < 0.0 || proj.x > 1.0 || proj.y < 0.0 || proj.y > 1.0) return 1.0;
        
        return texture(shadow_sampler, proj.xy).r;
    }
}

void main() {
    // Read HDR color and depth
    vec3 color = texture(hdr_color, frag_uv).rgb;
    float depth = texture(depth_tex, frag_uv).r;
    
    // Skip if background (depth = 1.0)
    if (depth >= 1.0) {
        out_color = vec4(color * u_exposure, 1.0);
        return;
    }
    
    // Reconstruct view-space position
    vec3 view_pos = reconstruct_position(frag_uv, depth);
    
    // View direction
    vec3 view_dir = normalize(-view_pos);
    vec3 light_dir = normalize(u_light_dir);
    
    // Ray march from camera toward fragment
    // We march from camera to fragment position, sampling shadow at each step
    float step_size = u_max_distance / float(u_num_steps);
    float distance = 0.0;
    vec3 volumetric = vec3(0.0);
    
    // Start from camera
    vec3 ray_origin = u_camera_pos;
    vec3 ray_dir = normalize(view_pos - u_camera_pos);
    float total_dist = length(view_pos - u_camera_pos);
    
    // Limit march distance to fragment distance
    float max_dist = min(u_max_distance, total_dist);
    int steps = int(max_dist / step_size);
    steps = clamp(steps, 1, u_num_steps);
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
        
        // Exponential decay for aerial perspective
        float decay_factor = exp(-distance * u_decay);
        
        volumetric += light_contribution * decay_factor * step_size;
        
        distance += step_size;
    }
    
    // Apply density and weight
    volumetric *= u_density * u_weight;
    
    // Clamp
    volumetric = clamp(volumetric, 0.0, 10.0);
    
    // Sun color (warm)
    vec3 sun_color = vec3(1.0, 0.9, 0.7);
    volumetric *= sun_color;
    
    // Apply exposure
    vec3 result = (color + volumetric) * u_exposure;
    
    // Tone map
    vec3 ldr = vec3(1.0) - exp(-result);
    ldr = pow(ldr, vec3(1.0 / 2.2));
    
    out_color = vec4(ldr, 1.0);
}