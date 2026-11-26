#version 450

layout(location = 0) in vec3 in_position;
layout(location = 1) in vec3 in_color;
layout(location = 2) in vec3 in_normal;
layout(location = 3) in vec2 in_uv;
layout(location = 4) in float in_emission;
layout(location = 5) in vec2 in_material;

layout(location = 0) out vec3 frag_color;
layout(location = 1) out vec3 frag_normal;
layout(location = 2) out vec3 frag_pos;
layout(location = 3) out vec2 frag_uv;
layout(location = 4) out float frag_emission;
layout(location = 5) out vec2 frag_material;
layout(location = 6) out vec2 frag_velocity;  // Screen-space motion vector

layout(push_constant) uniform PushConstants {
    mat4 mvp;
    mat4 light_vp;
    vec4 light_dir_he;  // xyz = light direction (toward surface), w = ortho_half_extent
    vec4 light_color;   // rgb = color * intensity, a = sun_angular_diameter (radians)
    vec4 camera_pos;
    vec4 screen_and_debug;
    vec4 material;
} pc;

void main() {
    vec4 clip_pos = pc.mvp * vec4(in_position, 1.0);
    
    gl_Position = clip_pos;
    frag_color = in_color;
    frag_normal = in_normal;
    frag_pos = in_position;
    frag_uv = in_uv;
    frag_emission = in_emission;
    frag_material = in_material;
    
    // Velocity not available without prev_mvp - set to zero
    frag_velocity = vec2(0.0);
}
