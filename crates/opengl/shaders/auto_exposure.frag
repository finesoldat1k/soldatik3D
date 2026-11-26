// Auto-exposure fragment shader - computes average log luminance
#version 300 es

precision highp float;

uniform sampler2D hdr_color;      // HDR scene color

in vec2 frag_uv;
out float out_luminance;  // Single float output

uniform vec2 u_inv_screen_size;       // 1.0 / screen_size
uniform int u_sample_count;           // Number of samples for averaging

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