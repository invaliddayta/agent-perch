//! Pure-Rust WebGL2 PBR metallic-roughness renderer for validated static GLB scenes.

use std::collections::HashMap;

use glam::{Mat3, Mat4, Vec3};
use perch_glb::{AlphaMode, GlbMaterial, ValidatedGlb};
use wasm_bindgen::prelude::*;
use web_sys::{
    WebGl2RenderingContext as Gl, WebGlBuffer, WebGlProgram, WebGlShader, WebGlUniformLocation,
    WebGlVertexArrayObject,
};

use crate::scene::SceneState;
use crate::stream::js_err_to_string;

#[wasm_bindgen]
extern "C" {
    type GlDrawExt;

    #[wasm_bindgen(catch, method, js_name = drawElements)]
    fn draw_elements_catch(
        this: &GlDrawExt,
        mode: u32,
        count: i32,
        type_: u32,
        offset: i32,
    ) -> Result<(), JsValue>;

    #[wasm_bindgen(catch, method, js_name = drawArrays)]
    fn draw_arrays_catch(this: &GlDrawExt, mode: u32, first: i32, count: i32) -> Result<(), JsValue>;
}

const VERT_SRC: &str = r#"#version 300 es
precision highp float;
precision highp int; // fragment ints default to mediump: uHasNormal must match the vertex shader

layout(location = 0) in vec3 aPosition;
layout(location = 1) in vec3 aNormal;
layout(location = 2) in vec4 aColor;

uniform mat4 modelViewMatrix;
uniform mat4 projectionMatrix;
uniform mat3 normalMatrix;
uniform int uHasNormal;
uniform int uHasVertexColor;

out vec3 vViewPos;
out vec3 vViewNormal;
out vec4 vColor;

void main() {
    vec4 viewPos = modelViewMatrix * vec4(aPosition, 1.0);
    vViewPos = viewPos.xyz;
    vViewNormal = (uHasNormal != 0) ? (normalMatrix * aNormal) : vec3(0.0, 0.0, 1.0);
    vColor = (uHasVertexColor != 0) ? aColor : vec4(1.0);
    gl_Position = projectionMatrix * viewPos;
}
"#;

const FRAG_SRC: &str = r#"#version 300 es
precision highp float;
precision highp int; // fragment ints default to mediump: uHasNormal must match the vertex shader

in vec3 vViewPos;
in vec3 vViewNormal;
in vec4 vColor;

uniform mat4 viewMatrix;
uniform vec4 uBaseColor;
uniform float uMetallic;
uniform float uRoughness;
uniform vec3 uEmissive;
uniform float uAlphaCutoff;
uniform int uAlphaMode;
uniform int uHasNormal;
uniform int uDoubleSided;
uniform float uExposure;

out vec4 fragColor;

// Lighting is three.js r17x MeshStandardMaterial (the TS viewer's renderer), term by term:
// RE_Direct_Physical, hemisphere RE_IndirectDiffuse, no environment map (so no indirect
// specular), roughness floor 0.0525 + geometry roughness, ACESFilmicToneMapping (exposure/0.6,
// RRT+ODT fit), sRGB OETF. Checked against the TS viewer on the same GLB and camera.
const float PI = 3.141592653589793;
const float RECIPROCAL_PI = 0.3183098861837907;
const float EPSILON = 1e-6;

float pow2(float x) { return x * x; }

vec3 F_Schlick(vec3 f0, float f90, float dotVH) {
    float fresnel = exp2((-5.55473 * dotVH - 6.98316) * dotVH);
    return f0 * (1.0 - fresnel) + (f90 * fresnel);
}

float V_GGX_SmithCorrelated(float alpha, float dotNL, float dotNV) {
    float a2 = pow2(alpha);
    float gv = dotNL * sqrt(a2 + (1.0 - a2) * pow2(dotNV));
    float gl = dotNV * sqrt(a2 + (1.0 - a2) * pow2(dotNL));
    return 0.5 / max(gv + gl, EPSILON);
}

float D_GGX(float alpha, float dotNH) {
    float a2 = pow2(alpha);
    float denom = pow2(dotNH) * (a2 - 1.0) + 1.0;
    return RECIPROCAL_PI * a2 / pow2(denom);
}

// irradiance * (BRDF_GGX + BRDF_Lambert), three's RE_Direct_Physical.
vec3 direct(vec3 lightDirView, vec3 color, vec3 N, vec3 V, vec3 diffColor, vec3 f0, float roughness) {
    vec3 L = normalize(lightDirView);
    float dotNL = clamp(dot(N, L), 0.0, 1.0);
    vec3 irradiance = dotNL * color;
    vec3 H = normalize(L + V);
    float dotNV = clamp(dot(N, V), 0.0, 1.0);
    float dotNH = clamp(dot(N, H), 0.0, 1.0);
    float dotVH = clamp(dot(V, H), 0.0, 1.0);
    float alpha = pow2(roughness);
    vec3 spec = F_Schlick(f0, 1.0, dotVH) * (V_GGX_SmithCorrelated(alpha, dotNL, dotNV) * D_GGX(alpha, dotNH));
    return irradiance * spec + irradiance * RECIPROCAL_PI * diffColor;
}

vec3 RRTAndODTFit(vec3 v) {
    vec3 a = v * (v + 0.0245786) - 0.000090537;
    vec3 b = v * (0.983729 * v + 0.4329510) + 0.238081;
    return a / b;
}

vec3 ACESFilmicToneMapping(vec3 color, float exposure) {
    const mat3 ACESInputMat = mat3(
        vec3(0.59719, 0.07600, 0.02840), vec3(0.35458, 0.90834, 0.13383), vec3(0.04823, 0.01566, 0.83777));
    const mat3 ACESOutputMat = mat3(
        vec3(1.60475, -0.10208, -0.00327), vec3(-0.53108, 1.10813, -0.07276), vec3(-0.07367, -0.00605, 1.07602));
    color *= exposure / 0.6;
    color = ACESInputMat * color;
    color = RRTAndODTFit(color);
    color = ACESOutputMat * color;
    return clamp(color, 0.0, 1.0);
}

vec3 sRGBTransferOETF(vec3 c) {
    return mix(pow(c, vec3(0.41666)) * 1.055 - vec3(0.055), c * 12.92, vec3(lessThanEqual(c, vec3(0.0031308))));
}

void main() {
    vec4 base = uBaseColor * vColor;
    float outAlpha = 1.0;
    if (uAlphaMode == 1) {
        if (base.a < uAlphaCutoff) discard;
    } else if (uAlphaMode == 2) {
        outAlpha = base.a;
    }

    // normal_fragment_begin: flat shading (no normals) from derivatives, never flipped;
    // smooth normals flipped on back faces of double-sided materials.
    vec3 N;
    bool isFlat = uHasNormal == 0 || length(vViewNormal) <= 1e-6;
    if (isFlat) {
        N = normalize(cross(dFdx(vViewPos), dFdy(vViewPos)));
    } else {
        N = normalize(vViewNormal);
        if (uDoubleSided != 0 && !gl_FrontFacing) N = -N;
    }

    vec3 V = normalize(-vViewPos);
    float metallic = clamp(uMetallic, 0.0, 1.0);
    vec3 diffColor = base.rgb * (1.0 - metallic);
    vec3 dxy = max(abs(dFdx(N)), abs(dFdy(N)));
    float geometryRoughness = max(max(dxy.x, dxy.y), dxy.z);
    float roughness = min(max(uRoughness, 0.0525) + geometryRoughness, 1.0);
    vec3 f0 = mix(vec3(0.04), base.rgb, metallic);

    mat3 viewRot = mat3(viewMatrix);
    // HemisphereLight(#f2f6fc, #45505e, 1.15), colours in linear sRGB.
    vec3 upView = normalize(viewRot * vec3(0.0, 1.0, 0.0));
    float hemiW = 0.5 * dot(N, upView) + 0.5;
    vec3 irradiance = mix(vec3(0.0595, 0.0802, 0.1119), vec3(0.8879, 0.9216, 0.9734), hemiW) * 1.15;
    vec3 color = irradiance * RECIPROCAL_PI * diffColor;

    // DirectionalLights (#ffffff 1.45 [4,6,5]), (#dce8f8 0.9 [-5,3,-4]), (#ffffff 0.7 [2,-6,3]).
    color += direct(viewRot * vec3(4.0, 6.0, 5.0), vec3(1.45), N, V, diffColor, f0, roughness);
    color += direct(viewRot * vec3(-5.0, 3.0, -4.0), vec3(0.7157, 0.8069, 0.9387) * 0.9, N, V, diffColor, f0, roughness);
    color += direct(viewRot * vec3(2.0, -6.0, 3.0), vec3(0.7), N, V, diffColor, f0, roughness);

    color += uEmissive;
    color = ACESFilmicToneMapping(color, uExposure);
    fragColor = vec4(sRGBTransferOETF(color), outAlpha);
}
"#;

#[derive(Clone, Copy)]
struct MaterialUniforms {
    base_color: [f32; 4],
    metallic: f32,
    roughness: f32,
    emissive: [f32; 3],
    alpha_mode: AlphaMode,
    cutoff: f32,
    double_sided: bool,
}

impl Default for MaterialUniforms {
    fn default() -> Self {
        Self {
            base_color: [1.0, 1.0, 1.0, 1.0],
            metallic: 1.0,
            roughness: 1.0,
            emissive: [0.0, 0.0, 0.0],
            alpha_mode: AlphaMode::Opaque,
            cutoff: 0.5,
            double_sided: false,
        }
    }
}

impl From<&GlbMaterial> for MaterialUniforms {
    fn from(m: &GlbMaterial) -> Self {
        Self {
            base_color: m.color.map(|x| x as f32),
            metallic: m.metallic as f32,
            roughness: m.roughness as f32,
            emissive: m.emissive.map(|x| x as f32),
            alpha_mode: m.alpha,
            cutoff: m.cutoff as f32,
            double_sided: m.double_sided,
        }
    }
}

struct GpuPrimitive {
    vao: WebGlVertexArrayObject,
    count: i32,
    index_type: Option<u32>,
    has_normal: bool,
    has_vertex_color: bool,
    material: MaterialUniforms,
    local_center: Vec3,
}

pub struct GlRenderer {
    gl: Gl,
    program: WebGlProgram,
    buffers: Vec<WebGlBuffer>,
    meshes: HashMap<usize, Vec<GpuPrimitive>>,
    u_model_view: Option<WebGlUniformLocation>,
    u_projection: Option<WebGlUniformLocation>,
    u_normal: Option<WebGlUniformLocation>,
    u_view: Option<WebGlUniformLocation>,
    u_base_color: Option<WebGlUniformLocation>,
    u_metallic: Option<WebGlUniformLocation>,
    u_roughness: Option<WebGlUniformLocation>,
    u_emissive: Option<WebGlUniformLocation>,
    u_alpha_cutoff: Option<WebGlUniformLocation>,
    u_alpha_mode: Option<WebGlUniformLocation>,
    u_has_normal: Option<WebGlUniformLocation>,
    u_has_vertex_color: Option<WebGlUniformLocation>,
    u_double_sided: Option<WebGlUniformLocation>,
    u_exposure: Option<WebGlUniformLocation>,
    disposed: bool,
}

fn compile_shader(gl: &Gl, ty: u32, src: &str) -> Result<WebGlShader, String> {
    let shader = gl
        .create_shader(ty)
        .ok_or_else(|| "Failed to allocate WebGL shader.".to_string())?;
    gl.shader_source(&shader, src);
    gl.compile_shader(&shader);
    if gl
        .get_shader_parameter(&shader, Gl::COMPILE_STATUS)
        .as_bool()
        .unwrap_or(false)
    {
        Ok(shader)
    } else {
        let log = gl.get_shader_info_log(&shader).unwrap_or_default();
        gl.delete_shader(Some(&shader));
        Err(format!("WebGL shader compile failed: {log}"))
    }
}

fn link_program(gl: &Gl) -> Result<WebGlProgram, String> {
    let vs = compile_shader(gl, Gl::VERTEX_SHADER, VERT_SRC)?;
    let fs = match compile_shader(gl, Gl::FRAGMENT_SHADER, FRAG_SRC) {
        Ok(s) => s,
        Err(e) => {
            gl.delete_shader(Some(&vs));
            return Err(e);
        }
    };
    let program = match gl.create_program() {
        Some(p) => p,
        None => {
            gl.delete_shader(Some(&vs));
            gl.delete_shader(Some(&fs));
            return Err("Failed to allocate WebGL program.".into());
        }
    };
    gl.attach_shader(&program, &vs);
    gl.attach_shader(&program, &fs);
    gl.link_program(&program);
    gl.delete_shader(Some(&vs));
    gl.delete_shader(Some(&fs));
    if gl
        .get_program_parameter(&program, Gl::LINK_STATUS)
        .as_bool()
        .unwrap_or(false)
    {
        Ok(program)
    } else {
        let log = gl.get_program_info_log(&program).unwrap_or_default();
        gl.delete_program(Some(&program));
        Err(format!("WebGL program link failed: {log}"))
    }
}

fn component_byte_size(component: u32) -> usize {
    match component {
        5126 | 5125 => 4,
        5123 => 2,
        _ => 1,
    }
}

impl GlRenderer {
    pub fn new(gl: Gl, bytes: &[u8], glb: &ValidatedGlb) -> Result<Self, String> {
        let program = link_program(&gl)?;

        let u_model_view = gl.get_uniform_location(&program, "modelViewMatrix");
        let u_projection = gl.get_uniform_location(&program, "projectionMatrix");
        let u_normal = gl.get_uniform_location(&program, "normalMatrix");
        let u_view = gl.get_uniform_location(&program, "viewMatrix");
        let u_base_color = gl.get_uniform_location(&program, "uBaseColor");
        let u_metallic = gl.get_uniform_location(&program, "uMetallic");
        let u_roughness = gl.get_uniform_location(&program, "uRoughness");
        let u_emissive = gl.get_uniform_location(&program, "uEmissive");
        let u_alpha_cutoff = gl.get_uniform_location(&program, "uAlphaCutoff");
        let u_alpha_mode = gl.get_uniform_location(&program, "uAlphaMode");
        let u_has_normal = gl.get_uniform_location(&program, "uHasNormal");
        let u_has_vertex_color = gl.get_uniform_location(&program, "uHasVertexColor");
        let u_double_sided = gl.get_uniform_location(&program, "uDoubleSided");
        let u_exposure = gl.get_uniform_location(&program, "uExposure");

        let mut uploaded_buffers: HashMap<(usize, u32), WebGlBuffer> = HashMap::new();
        let mut meshes: HashMap<usize, Vec<GpuPrimitive>> = HashMap::new();

        // Only allocate GPU buffers for meshes actually referenced by scene nodes.
        let mut referenced_meshes: Vec<usize> = glb
            .nodes
            .iter()
            .filter_map(|n| n.mesh)
            .collect();
        referenced_meshes.sort_unstable();
        referenced_meshes.dedup();

        let upload_accessor = |uploaded: &mut HashMap<(usize, u32), WebGlBuffer>,
                               acc_idx: usize,
                               target: u32|
         -> Result<WebGlBuffer, String> {
            if let Some(existing) = uploaded.get(&(acc_idx, target)) {
                return Ok(existing.clone());
            }
            let acc = &glb.accessors[acc_idx];
            let byte_len = acc.count * acc.width * component_byte_size(acc.component);
            let slice = &bytes[acc.offset..acc.offset + byte_len];
            let buf = gl
                .create_buffer()
                .ok_or_else(|| "Failed to allocate WebGL buffer.".to_string())?;
            gl.bind_buffer(target, Some(&buf));
            gl.buffer_data_with_u8_array(target, slice, Gl::STATIC_DRAW);
            uploaded.insert((acc_idx, target), buf.clone());
            Ok(buf)
        };

        let build_result: Result<(), String> = (|| {
            for mesh_idx in referenced_meshes {
                let mesh = &glb.meshes[mesh_idx];
                let mut gpu_prims = Vec::with_capacity(mesh.geometry.len());
                for prim in &mesh.geometry {
                    let vao = gl
                        .create_vertex_array()
                        .ok_or_else(|| "Failed to allocate WebGL VAO.".to_string())?;
                    gl.bind_vertex_array(Some(&vao));

                    let pos_acc = &glb.accessors[prim.pos];
                    let pos_buf = upload_accessor(&mut uploaded_buffers, prim.pos, Gl::ARRAY_BUFFER)?;
                    gl.bind_buffer(Gl::ARRAY_BUFFER, Some(&pos_buf));
                    gl.enable_vertex_attrib_array(0);
                    gl.vertex_attrib_pointer_with_i32(0, 3, Gl::FLOAT, false, 0, 0);

                    let has_normal = if let Some(n_idx) = prim.normal {
                        let n_buf = upload_accessor(&mut uploaded_buffers, n_idx, Gl::ARRAY_BUFFER)?;
                        gl.bind_buffer(Gl::ARRAY_BUFFER, Some(&n_buf));
                        gl.enable_vertex_attrib_array(1);
                        gl.vertex_attrib_pointer_with_i32(1, 3, Gl::FLOAT, false, 0, 0);
                        true
                    } else {
                        gl.disable_vertex_attrib_array(1);
                        gl.vertex_attrib3f(1, 0.0, 0.0, 1.0);
                        false
                    };

                    let has_vertex_color = if let Some(c_idx) = prim.color {
                        let c_acc = &glb.accessors[c_idx];
                        let c_buf = upload_accessor(&mut uploaded_buffers, c_idx, Gl::ARRAY_BUFFER)?;
                        gl.bind_buffer(Gl::ARRAY_BUFFER, Some(&c_buf));
                        gl.enable_vertex_attrib_array(2);
                        gl.vertex_attrib_pointer_with_i32(
                            2,
                            c_acc.width as i32,
                            c_acc.component,
                            c_acc.normalized,
                            0,
                            0,
                        );
                        true
                    } else {
                        gl.disable_vertex_attrib_array(2);
                        gl.vertex_attrib4f(2, 1.0, 1.0, 1.0, 1.0);
                        false
                    };

                    let (count, index_type) = if let Some(i_idx) = prim.index {
                        let i_acc = &glb.accessors[i_idx];
                        let i_buf = upload_accessor(
                            &mut uploaded_buffers,
                            i_idx,
                            Gl::ELEMENT_ARRAY_BUFFER,
                        )?;
                        gl.bind_buffer(Gl::ELEMENT_ARRAY_BUFFER, Some(&i_buf));
                        (i_acc.count as i32, Some(i_acc.component))
                    } else {
                        (pos_acc.count as i32, None)
                    };

                    gl.bind_vertex_array(None);
                    gl.bind_buffer(Gl::ARRAY_BUFFER, None);
                    gl.bind_buffer(Gl::ELEMENT_ARRAY_BUFFER, None);

                    let material = prim
                        .material
                        .and_then(|mi| glb.materials.get(mi))
                        .map(MaterialUniforms::from)
                        .unwrap_or_default();

                    let local_center = if pos_acc.min.len() == 3 && pos_acc.max.len() == 3 {
                        Vec3::new(
                            ((pos_acc.min[0] + pos_acc.max[0]) * 0.5) as f32,
                            ((pos_acc.min[1] + pos_acc.max[1]) * 0.5) as f32,
                            ((pos_acc.min[2] + pos_acc.max[2]) * 0.5) as f32,
                        )
                    } else {
                        Vec3::ZERO
                    };

                    gpu_prims.push(GpuPrimitive {
                        vao,
                        count,
                        index_type,
                        has_normal,
                        has_vertex_color,
                        material,
                        local_center,
                    });
                }
                meshes.insert(mesh_idx, gpu_prims);
            }
            Ok(())
        })();

        let buffers: Vec<WebGlBuffer> = uploaded_buffers.into_values().collect();
        if let Err(err) = build_result {
            for prims in meshes.values() {
                for p in prims {
                    gl.delete_vertex_array(Some(&p.vao));
                }
            }
            for buf in &buffers {
                gl.delete_buffer(Some(buf));
            }
            gl.delete_program(Some(&program));
            return Err(err);
        }

        // Background #131820
        gl.clear_color(19.0 / 255.0, 24.0 / 255.0, 32.0 / 255.0, 1.0);
        gl.enable(Gl::DEPTH_TEST);
        gl.depth_func(Gl::LEQUAL);

        Ok(Self {
            gl,
            program,
            buffers,
            meshes,
            u_model_view,
            u_projection,
            u_normal,
            u_view,
            u_base_color,
            u_metallic,
            u_roughness,
            u_emissive,
            u_alpha_cutoff,
            u_alpha_mode,
            u_has_normal,
            u_has_vertex_color,
            u_double_sided,
            u_exposure,
            disposed: false,
        })
    }

    pub fn set_viewport(&self, width: u32, height: u32) {
        if !self.disposed && !self.gl.is_context_lost() {
            self.gl.viewport(0, 0, width as i32, height as i32);
        }
    }

    pub fn render(&self, scene: &SceneState) -> Result<(), String> {
        if self.disposed {
            return Ok(());
        }
        let gl = &self.gl;
        if gl.is_context_lost() {
            return Err("WebGL context was lost. Close and reopen this file to reload.".into());
        }

        gl.depth_mask(true);
        gl.disable(Gl::BLEND);
        gl.clear(Gl::COLOR_BUFFER_BIT | Gl::DEPTH_BUFFER_BIT);
        gl.use_program(Some(&self.program));

        let view = scene.camera.view_matrix();
        let proj = scene.camera.projection_matrix();
        gl.uniform_matrix4fv_with_f32_array(self.u_projection.as_ref(), false, &proj.to_cols_array());
        gl.uniform_matrix4fv_with_f32_array(self.u_view.as_ref(), false, &view.to_cols_array());
        gl.uniform1f(self.u_exposure.as_ref(), 1.1);

        struct DrawItem<'a> {
            prim: &'a GpuPrimitive,
            model_view: Mat4,
            mirrored: bool,
            view_z: f32,
        }

        let mut opaque_items: Vec<DrawItem<'_>> = Vec::new();
        let mut blend_items: Vec<DrawItem<'_>> = Vec::new();

        for node in &scene.nodes {
            if !node.visible {
                continue;
            }
            let Some(mesh_idx) = node.mesh else {
                continue;
            };
            let Some(prims) = self.meshes.get(&mesh_idx) else {
                continue;
            };
            let model_view = view * node.world_matrix;
            let mirrored = node.world_matrix.determinant() < 0.0;
            for prim in prims {
                let view_z = model_view.transform_point3(prim.local_center).z;
                let item = DrawItem {
                    prim,
                    model_view,
                    mirrored,
                    view_z,
                };
                if prim.material.alpha_mode == AlphaMode::Blend {
                    blend_items.push(item);
                } else {
                    opaque_items.push(item);
                }
            }
        }

        // Pass 1: OPAQUE and MASK primitives
        gl.depth_mask(true);
        gl.disable(Gl::BLEND);
        for item in &opaque_items {
            self.bind_and_draw(item.prim, item.model_view, item.mirrored, None)?;
        }

        // Pass 2: BLEND primitives sorted back-to-front (more negative view_z first)
        if !blend_items.is_empty() {
            blend_items.sort_by(|a, b| a.view_z.total_cmp(&b.view_z));
            gl.depth_mask(false);
            gl.enable(Gl::BLEND);
            gl.blend_func(Gl::SRC_ALPHA, Gl::ONE_MINUS_SRC_ALPHA);
            for item in &blend_items {
                if item.prim.material.double_sided {
                    // Two passes matching profile budget: back faces first, then front faces.
                    self.bind_and_draw(item.prim, item.model_view, item.mirrored, Some(Gl::FRONT))?;
                    self.bind_and_draw(item.prim, item.model_view, item.mirrored, Some(Gl::BACK))?;
                } else {
                    self.bind_and_draw(item.prim, item.model_view, item.mirrored, Some(Gl::BACK))?;
                }
            }
            gl.depth_mask(true);
            gl.disable(Gl::BLEND);
        }

        gl.bind_vertex_array(None);
        Ok(())
    }

    fn bind_and_draw(
        &self,
        prim: &GpuPrimitive,
        model_view: Mat4,
        mirrored: bool,
        cull_override: Option<u32>,
    ) -> Result<(), String> {
        let gl = &self.gl;
        gl.front_face(if mirrored { Gl::CW } else { Gl::CCW });
        match cull_override {
            Some(face) => {
                gl.enable(Gl::CULL_FACE);
                gl.cull_face(face);
            }
            None => {
                if prim.material.double_sided {
                    gl.disable(Gl::CULL_FACE);
                } else {
                    gl.enable(Gl::CULL_FACE);
                    gl.cull_face(Gl::BACK);
                }
            }
        }

        gl.uniform_matrix4fv_with_f32_array(
            self.u_model_view.as_ref(),
            false,
            &model_view.to_cols_array(),
        );
        let upper = Mat3::from_mat4(model_view);
        let normal_mat = if upper.determinant().abs() > 1e-12 {
            upper.inverse().transpose()
        } else {
            Mat3::IDENTITY
        };
        gl.uniform_matrix3fv_with_f32_array(
            self.u_normal.as_ref(),
            false,
            &normal_mat.to_cols_array(),
        );

        let m = &prim.material;
        gl.uniform4f(
            self.u_base_color.as_ref(),
            m.base_color[0],
            m.base_color[1],
            m.base_color[2],
            m.base_color[3],
        );
        gl.uniform1f(self.u_metallic.as_ref(), m.metallic);
        gl.uniform1f(self.u_roughness.as_ref(), m.roughness);
        gl.uniform3f(self.u_emissive.as_ref(), m.emissive[0], m.emissive[1], m.emissive[2]);
        gl.uniform1f(self.u_alpha_cutoff.as_ref(), m.cutoff);
        gl.uniform1i(
            self.u_alpha_mode.as_ref(),
            match m.alpha_mode {
                AlphaMode::Opaque => 0,
                AlphaMode::Mask => 1,
                AlphaMode::Blend => 2,
            },
        );
        gl.uniform1i(self.u_has_normal.as_ref(), if prim.has_normal { 1 } else { 0 });
        gl.uniform1i(
            self.u_has_vertex_color.as_ref(),
            if prim.has_vertex_color { 1 } else { 0 },
        );
        gl.uniform1i(self.u_double_sided.as_ref(), if m.double_sided { 1 } else { 0 });

        gl.bind_vertex_array(Some(&prim.vao));
        let draw_ext: &GlDrawExt = gl.unchecked_ref();
        if let Some(index_type) = prim.index_type {
            draw_ext
                .draw_elements_catch(Gl::TRIANGLES, prim.count, index_type, 0)
                .map_err(js_err_to_string)?;
        } else {
            draw_ext
                .draw_arrays_catch(Gl::TRIANGLES, 0, prim.count)
                .map_err(js_err_to_string)?;
        }
        Ok(())
    }

    pub fn dispose(&mut self) {
        if self.disposed {
            return;
        }
        self.disposed = true;
        if self.gl.is_context_lost() {
            self.meshes.clear();
            self.buffers.clear();
            return;
        }
        for prims in self.meshes.values() {
            for p in prims {
                self.gl.delete_vertex_array(Some(&p.vao));
            }
        }
        self.meshes.clear();
        for buf in self.buffers.drain(..) {
            self.gl.delete_buffer(Some(&buf));
        }
        self.gl.delete_program(Some(&self.program));
    }
}
