// TAA fragment shader - temporal anti-aliasing with neighborhood clamping
#version 450

layout(binding = 0) uniform sampler2D current_color;    // Current frame HDR color
layout(binding = 1) uniform sampler2D history_color;    // Previous frame TAA result
layout(binding = 2) uniform sampler2D velocity;         // Motion vectors (R16G16_FLOAT)
layout(binding = 3) uniform sampler2D depth;            // Depth for neighborhood clamping

layout(location = 0) in vec2 frag_uv;
layout(location = 0) out vec4 out_color;

layout(push_constant) uniform TAAConstants {
    vec2 jitter;                // Current frame jitter offset
    vec2 inv_screen_size;       // 1.0 / screen_size
    vec2 screen_size;           // Screen dimensions
    float history_weight;       // Blend factor (0.9 typically)
    float clamp_strength;       // Neighborhood clamping strength (0.0-1.0)
    vec2 _pad;                  // Padding to match CPU struct
} pc;

#define PI 3.14159265359

// Halton sequence for 8x TAA jitter (precomputed)
// Base 2: 1/2, 1/4, 3/4, 1/8, 5/8, 3/8, 7/8, 1/16...
// Base 3: 1/3, 2/3, 1/9, 4/9, 7/9, 2/9, 5/9, 8/9...

void main() {
    // Current frame color (with jitter applied)
    vec3 current = texture(current_color, frag_uv).rgb;
    
    // Read velocity (motion vectors)
    vec2 vel = texture(velocity, frag_uv).rg;
    
    // Reproject UV to previous frame
    vec2 prev_uv = frag_uv - vel;
    
    // Clamp to screen bounds
    prev_uv = clamp(prev_uv, vec2(0.0), vec2(1.0));
    
    // Sample history
    vec3 history = texture(history_color, prev_uv).rgb;
    
    // Neighborhood clamping to prevent ghosting
    // Sample 3x3 neighborhood around current pixel in current frame
    vec3 min_color = current;
    vec3 max_color = current;
    
    for (int x = -1; x <= 1; x++) {
        for (int y = -1; y <= 1; y++) {
            vec2 offset = vec2(x, y) * pc.inv_screen_size;
            vec3 neighbor = texture(current_color, clamp(frag_uv + offset, vec2(0.0), vec2(1.0))).rgb;
            min_color = min(min_color, neighbor);
            max_color = max(max_color, neighbor);
        }
    }
    
    // Expand bounds slightly for temporal stability
    vec3 bounds_min = min_color - (max_color - min_color) * pc.clamp_strength;
    vec3 bounds_max = max_color + (max_color - min_color) * pc.clamp_strength;
    
    // Clamp history to neighborhood bounds
    history = clamp(history, bounds_min, bounds_max);
    
    // Temporal blend
    vec3 result = mix(current, history, pc.history_weight);
    
    // Optional: simple sharpening (CAS-like)
    // float sharpness = 0.2;
    // vec3 sharp = result - (texture(current_color, frag_uv + vec2(pc.inv_screen_size.x, 0.0)).rgb - 
    //                        2.0 * result + 
    //                        texture(current_color, frag_uv - vec2(pc.inv_screen_size.x, 0.0)).rgb) * sharpness;
    // result = mix(result, sharp, 0.5);
    
    out_color = vec4(result, 1.0);
}