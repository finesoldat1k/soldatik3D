#version 300 es

precision highp float;

uniform sampler2D hdr_input;
uniform sampler2D bloom_input;
uniform sampler2D ssao_input;
uniform sampler2D ssr_input;  // Screen-space reflections

in vec2 frag_uv;
out vec4 out_color;

uniform float u_exposure;         // Auto-exposure value
uniform float u_bloom_strength;   // Bloom intensity
uniform float u_ssao_strength;    // SSAO intensity
uniform float u_ssr_strength;     // SSR intensity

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
    hdr *= u_exposure;
    vec3 bloom_scaled = bloom * u_bloom_strength;
    
    // SSAO attenuates the ambient-dominated image as a whole; the forward pass
    // does not split direct and ambient into separate targets yet.
    float ssao_factor = mix(1.0, ao, u_ssao_strength);
    vec3 shaded = hdr * ssao_factor;
    vec3 with_bloom = shaded + bloom_scaled;
    // Add SSR (blended with reflection factor based on roughness/metallic)
    vec3 with_ssr = with_bloom + ssr * u_ssr_strength;
    vec3 ldr = ACESFilm(with_ssr);
    ldr = pow(ldr, vec3(1.0 / 2.2));
    out_color = vec4(ldr, 1.0);
}
