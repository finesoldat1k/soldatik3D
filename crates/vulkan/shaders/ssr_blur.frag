// SSR blur fragment shader - bilateral blur for denoising
#version 450

layout(binding = 0) uniform sampler2D ssr_color;       // SSR color
layout(binding = 1) uniform sampler2D depth_tex;       // Depth for bilateral weight
layout(binding = 2) uniform sampler2D normal_tex;      // Normal for bilateral weight

layout(location = 0) in vec2 frag_uv;
layout(location = 0) out vec4 out_color;

layout(push_constant) uniform SSRBlurConstants {
    vec2 direction;           // Blur direction (1,0) or (0,1)
    vec2 inv_screen_size;     // 1.0 / screen_size
    float depth_threshold;    // Depth difference threshold
    float normal_threshold;   // Normal difference threshold
    int radius;               // Blur radius
} pc;

void main() {
    vec3 color = texture(ssr_color, frag_uv).rgb;
    float center_depth = texture(depth_tex, frag_uv).r;
    vec3 center_normal = texture(normal_tex, frag_uv).rgb * 2.0 - 1.0;
    
    float weight_sum = 1.0;
    vec3 color_sum = color;
    
    for (int i = 1; i <= pc.radius; i++) {
        vec2 offset = pc.direction * float(i) * pc.inv_screen_size;
        
        // Sample both directions
        for (int dir = -1; dir <= 1; dir += 2) {
            vec2 sample_uv = frag_uv + offset * float(dir);
            sample_uv = clamp(sample_uv, vec2(0.0), vec2(1.0));
            
            float sample_depth = texture(depth_tex, sample_uv).r;
            vec3 sample_normal = texture(normal_tex, sample_uv).rgb * 2.0 - 1.0;
            vec3 sample_color = texture(ssr_color, sample_uv).rgb;
            
            // Bilateral weights
            float depth_diff = abs(sample_depth - center_depth);
            float normal_diff = 1.0 - dot(normalize(sample_normal), normalize(center_normal));
            
            float w = 1.0;
            if (depth_diff > pc.depth_threshold) w *= 0.1;
            if (normal_diff > pc.normal_threshold) w *= 0.1;
            
            // Gaussian falloff
            float dist = float(i) / float(pc.radius);
            w *= exp(-dist * dist * 2.0);
            
            color_sum += sample_color * w;
            weight_sum += w;
        }
    }
    
    out_color = vec4(color_sum / weight_sum, 1.0);
}