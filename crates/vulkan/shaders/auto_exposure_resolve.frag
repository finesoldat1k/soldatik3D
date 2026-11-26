// Auto-exposure resolve shader - computes adapted exposure from 1x1 luminance
#version 450

layout(binding = 0) uniform sampler2D luminance_tex;  // 1x1 log luminance

layout(location = 0) out vec4 out_exposure;  // r = exposure, g = avg_log_lum, b = target_exposure, a = delta_time

layout(push_constant) uniform AutoExposureResolveConstants {
    float key;                  // Middle gray key value (0.18)
    float min_exposure;         // Minimum exposure clamp
    float max_exposure;         // Maximum exposure clamp
    float adapt_speed_up;       // Bright to dark adaptation speed
    float adapt_speed_down;     // Dark to bright adaptation speed
    float delta_time;           // Frame delta time
    float prev_exposure;        // Previous frame exposure
    float prev_avg_log_lum;     // Previous frame average log luminance
} pc;

void main() {
    // Read 1x1 log luminance
    float avg_log_lum = texture(luminance_tex, vec2(0.5)).r;
    
    // Compute target exposure
    float target_exposure = pc.key / exp(avg_log_lum);
    target_exposure = clamp(target_exposure, pc.min_exposure, pc.max_exposure);
    
    // Eye adaptation: smooth transition to target exposure
    float adapt_speed = (target_exposure > pc.prev_exposure) ? pc.adapt_speed_up : pc.adapt_speed_down;
    float exposure = pc.prev_exposure + (target_exposure - pc.prev_exposure) * (1.0 - exp(-adapt_speed * pc.delta_time));
    exposure = clamp(exposure, pc.min_exposure, pc.max_exposure);
    
    // Output exposure and debug info
    out_exposure = vec4(exposure, avg_log_lum, target_exposure, pc.delta_time);
}