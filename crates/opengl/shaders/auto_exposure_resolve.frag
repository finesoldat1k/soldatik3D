// Auto-exposure resolve shader - computes adapted exposure from 1x1 luminance
#version 300 es

precision highp float;

uniform sampler2D luminance_tex;  // 1x1 log luminance

in vec2 frag_uv;
out vec4 out_exposure;  // r = exposure, g = avg_log_lum, b = target_exposure, a = delta_time

uniform float u_key;                  // Middle gray key value (0.18)
uniform float u_min_exposure;         // Minimum exposure clamp
uniform float u_max_exposure;         // Maximum exposure clamp
uniform float u_adapt_speed_up;       // Bright to dark adaptation speed
uniform float u_adapt_speed_down;     // Dark to bright adaptation speed
uniform float u_delta_time;           // Frame delta time
uniform float u_prev_exposure;        // Previous frame exposure
uniform float u_prev_avg_log_lum;     // Previous frame average log luminance

void main() {
    // Read 1x1 log luminance
    float avg_log_lum = texture(luminance_tex, vec2(0.5)).r;
    
    // Compute target exposure
    float target_exposure = u_key / exp(avg_log_lum);
    target_exposure = clamp(target_exposure, u_min_exposure, u_max_exposure);
    
    // Eye adaptation: smooth transition to target exposure
    float adapt_speed = (target_exposure > u_prev_exposure) ? u_adapt_speed_up : u_adapt_speed_down;
    float exposure = u_prev_exposure + (target_exposure - u_prev_exposure) * (1.0 - exp(-adapt_speed * u_delta_time));
    exposure = clamp(exposure, u_min_exposure, u_max_exposure);
    
    // Output exposure and debug info
    out_exposure = vec4(exposure, avg_log_lum, target_exposure, u_delta_time);
}