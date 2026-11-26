// TAA fragment shader - temporal anti-aliasing with neighborhood clamping
#version 300 es

precision highp float;

uniform sampler2D current_color;    // Current frame color (composite target)
uniform sampler2D history_color;    // Previous frame TAA result
uniform sampler2D velocity;         // Motion vectors (RG16F)
uniform sampler2D depth;            // Depth for neighborhood clamping

in vec2 frag_uv;
out vec4 out_color;

uniform vec2 u_jitter;                // Current frame jitter offset
uniform vec2 u_inv_screen_size;       // 1.0 / screen_size
uniform vec2 u_screen_size;           // Screen dimensions
uniform float u_history_weight;       // Blend factor (0.9 typically)
uniform float u_clamp_strength;       // Neighborhood clamping strength (0.0-1.0)

#define PI 3.14159265359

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
            vec2 offset = vec2(x, y) * u_inv_screen_size;
            vec3 neighbor = texture(current_color, clamp(frag_uv + offset, vec2(0.0), vec2(1.0))).rgb;
            min_color = min(min_color, neighbor);
            max_color = max(max_color, neighbor);
        }
    }
    
    // Expand bounds slightly for temporal stability
    vec3 bounds_min = min_color - (max_color - min_color) * u_clamp_strength;
    vec3 bounds_max = max_color + (max_color - min_color) * u_clamp_strength;
    
    // Clamp history to neighborhood bounds
    history = clamp(history, bounds_min, bounds_max);
    
    // Temporal blend
    vec3 result = mix(current, history, u_history_weight);
    
    out_color = vec4(result, 1.0);
}