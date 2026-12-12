#version 450
// One instance per glyph quad: screen rect in pixels, atlas UVs and color.
layout(location = 0) in vec4 in_rect;
layout(location = 1) in vec4 in_uv;
layout(location = 2) in vec4 in_color;

layout(push_constant) uniform Push {
    vec2 screen;
} pc;

layout(location = 0) out vec2 out_uv;
layout(location = 1) out vec4 out_color;

void main() {
    // 4-vertex triangle strip: (0,0) (1,0) (0,1) (1,1)
    vec2 corner = vec2(gl_VertexIndex & 1, (gl_VertexIndex >> 1) & 1);
    vec2 pos = in_rect.xy + corner * in_rect.zw;
    out_uv = mix(in_uv.xy, in_uv.zw, corner);
    out_color = in_color;
    gl_Position = vec4(pos / pc.screen * 2.0 - 1.0, 0.0, 1.0);
}
