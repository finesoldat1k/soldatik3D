// Auto-exposure fragment shader - computes average log luminance
#version 450

layout(binding = 0) uniform sampler2D hdr_color;      // HDR scene color

layout(location = 0) in vec2 frag_uv;
layout(location = 0) out float out_luminance;  // Single float output

layout(push_constant) uniform AutoExposureConstants {
    vec2 inv_screen_size;       // 1.0 / screen_size
    int sample_count;           // Number of samples for averaging
} pc;

#define PI 3.14159265359
#define EPSILON 1e-4

// Luminance coefficients (BT.709)
vec3 LUM_COEFF = vec3(0.2126, 0.7152, 0.0722);

void main() {
    // Sample HDR color at this pixel
    vec3 color = texture(hdr_color, frag_uv).rgb;
    
    // Compute luminance
    float luminance = dot(color, LUM_COEFF);
    
    // Log luminance with epsilon to avoid log(0)
    float log_lum = log(max(luminance, EPSILON));
    
    out_luminance = log_lum;
}