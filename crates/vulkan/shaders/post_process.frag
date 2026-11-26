#version 450

layout(binding = 0) uniform sampler2D hdr_input;
layout(binding = 1) uniform sampler2D bloom_input;
layout(binding = 2) uniform sampler2D ssao_input;
layout(binding = 3) uniform sampler2D ssr_input;  // Screen-space reflections

layout(location = 0) in vec2 frag_uv;
layout(location = 0) out vec4 out_color;

layout(push_constant) uniform PostConstants {
    float exposure;         // Auto-exposure value
    float bloom_strength;   // Bloom intensity
    float ssao_strength;    // SSAO intensity
    float ssr_strength;     // SSR intensity
} pc;

vec3 ACESFilm(vec3 x) {
    float a = 2.51; float b = 0.03;
    float c = 2.43; float d = 0.59; float e = 0.14;
    return clamp((x * (a * x + b)) / (x * (c * x + d) + e), 0.0, 1.0);
}

void main() {
    vec3 hdr = texture(hdr_input, frag_uv).rgb;
    vec3 bloom = texture(bloom_input, frag_uv).rgb;
    float ao = texture(ssao_input, frag_uv).r;
    vec3 ssr = texture(ssr_input, frag_uv).rgb;

    // Apply exposure before tone mapping
    hdr *= pc.exposure;
    vec3 bloom_scaled = bloom * pc.bloom_strength;
    
    // SSAO attenuates the ambient-dominated image as a whole; the forward pass
    // does not split direct and ambient into separate targets yet.
    float ssao_factor = mix(1.0, ao, pc.ssao_strength);
    vec3 shaded = hdr * ssao_factor;
    vec3 with_bloom = shaded + bloom_scaled;
    // Add SSR (blended with reflection factor based on roughness/metallic)
    vec3 with_ssr = with_bloom + ssr * pc.ssr_strength;
    vec3 ldr = ACESFilm(with_ssr);
    ldr = pow(ldr, vec3(1.0 / 2.2));
    out_color = vec4(ldr, 1.0);
}
