// SSR blur fragment shader - bilateral blur for denoising
#version 300 es

precision highp float;

uniform sampler2D ssr_color;       // SSR color
uniform sampler2D depth_tex;       // Depth for bilateral weight
uniform sampler2D normal_tex;      // Normal for bilateral weight

in vec2 frag_uv;
out vec4 out_color;

uniform vec2 u_direction;           // Blur direction (1,0) or (0,1)
uniform vec2 u_inv_screen_size;     // 1.0 / screen_size
uniform float u_depth_threshold;    // Depth difference threshold
uniform float u_normal_threshold;   // Normal difference threshold
uniform int u_radius;               // Blur radius

void main() {
    vec3 color = texture(ssr_color, frag_uv).rgb;
    float center_depth = texture(depth_tex, frag_uv).r;
    vec3 center_normal = texture(normal_tex, frag_uv).rgb * 2.0 - 1.0;
    
    float weight_sum = 1.0;
    vec3 color_sum = color;
    
    for (int i = 1; i <= u_radius; i++) {
        vec2 offset = u_direction * float(i) * u_inv_screen_size;
        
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
            if (depth_diff > u_depth_threshold) w *= 0.1;
            if (normal_diff > u_normal_threshold) w *= 0.1;
            
            // Gaussian falloff
            float dist = float(i) / float(u_radius);
            w *= exp(-dist * dist * 2.0);
            
            color_sum += sample_color * w;
            weight_sum += w;
        }
    }
    
    out_color = vec4(color_sum / weight_sum, 1.0);
}