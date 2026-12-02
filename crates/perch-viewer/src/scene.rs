//! Pure-Rust 3D scene graph, bounds, parts hierarchy, authored/radial explode, and orbit camera.

use std::collections::{HashMap, HashSet};
use std::f32::consts::{FRAC_PI_2, PI};

use glam::{Mat4, Quat, Vec3};
use perch_glb::{NodePerchMeta, ValidatedGlb};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewPreset {
    Iso,
    Top,
    Bottom,
    Front,
    Side,
}

impl ViewPreset {
    pub const ALL: [Self; 5] = [Self::Iso, Self::Top, Self::Bottom, Self::Front, Self::Side];

    pub fn label(self) -> &'static str {
        match self {
            Self::Iso => "Iso",
            Self::Top => "Top",
            Self::Bottom => "Bottom",
            Self::Front => "Front",
            Self::Side => "Side",
        }
    }

    pub fn direction(self) -> Vec3 {
        match self {
            Self::Iso => Vec3::new(1.1, 0.85, 1.1),
            Self::Top => Vec3::new(0.0, 1.0, 0.001),
            Self::Bottom => Vec3::new(0.0, -1.0, 0.001),
            Self::Front => Vec3::new(0.0, 0.15, 1.0),
            Self::Side => Vec3::new(1.0, 0.15, 0.0),
        }
        .normalize()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExplodeMode {
    None,
    Authored,
    Radial,
}

impl ExplodeMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Authored => "authored",
            Self::Radial => "radial",
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Aabb {
    pub min: Vec3,
    pub max: Vec3,
}

impl Aabb {
    pub const EMPTY: Self = Self {
        min: Vec3::splat(f32::INFINITY),
        max: Vec3::splat(f32::NEG_INFINITY),
    };

    pub fn is_empty(&self) -> bool {
        self.min.x > self.max.x || self.min.y > self.max.y || self.min.z > self.max.z
    }

    pub fn expand_point(&mut self, p: Vec3) {
        self.min = self.min.min(p);
        self.max = self.max.max(p);
    }

    pub fn union(&mut self, other: Aabb) {
        if !other.is_empty() {
            self.min = self.min.min(other.min);
            self.max = self.max.max(other.max);
        }
    }

    pub fn transformed(&self, m: Mat4) -> Aabb {
        if self.is_empty() {
            return Aabb::EMPTY;
        }
        let mut out = Aabb::EMPTY;
        let xs = [self.min.x, self.max.x];
        let ys = [self.min.y, self.max.y];
        let zs = [self.min.z, self.max.z];
        for x in xs {
            for y in ys {
                for z in zs {
                    out.expand_point(m.transform_point3(Vec3::new(x, y, z)));
                }
            }
        }
        out
    }

    pub fn center(&self) -> Vec3 {
        if self.is_empty() {
            Vec3::ZERO
        } else {
            (self.min + self.max) * 0.5
        }
    }

    pub fn size(&self) -> Vec3 {
        if self.is_empty() {
            Vec3::ZERO
        } else {
            (self.max - self.min).max(Vec3::ZERO)
        }
    }
}

/// Sanitize untrusted GLB metadata text by replacing control/format characters, trimming, and clamping length.
pub fn clean_text(raw: &str, max_chars: usize) -> Option<String> {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_control() || is_unicode_format(c) {
                ' '
            } else {
                c
            }
        })
        .collect();
    let trimmed: String = cleaned.trim().chars().take(max_chars).collect();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed)
    }
}

fn is_unicode_format(c: char) -> bool {
    matches!(
        c as u32,
        0x00AD
            | 0x0600..=0x0605
            | 0x061C
            | 0x06DD
            | 0x070F
            | 0x0890..=0x0891
            | 0x08E2
            | 0x180E
            | 0x200B..=0x200F
            | 0x202A..=0x202E
            | 0x2060..=0x2064
            | 0x2066..=0x206F
            | 0xFEFF
            | 0xFFF9..=0xFFFB
    )
}

fn linear_channel_to_srgb_u8(c: f32) -> u8 {
    let c = c.clamp(0.0, 1.0);
    let srgb = if c <= 0.0031308 {
        c * 12.92
    } else {
        1.055 * c.powf(1.0 / 2.4) - 0.055
    };
    (srgb * 255.0).round().clamp(0.0, 255.0) as u8
}

fn linear_rgb_hex(r: f32, g: f32, b: f32) -> String {
    format!(
        "#{:02x}{:02x}{:02x}",
        linear_channel_to_srgb_u8(r),
        linear_channel_to_srgb_u8(g),
        linear_channel_to_srgb_u8(b)
    )
}

fn mesh_swatch_color(bytes: &[u8], glb: &ValidatedGlb, mesh_idx: usize) -> String {
    let Some(prim) = glb.meshes.get(mesh_idx).and_then(|m| m.geometry.first()) else {
        return "#8e97a3".to_string();
    };
    if let Some(color_acc_idx) = prim.color {
        let acc = &glb.accessors[color_acc_idx];
        if acc.count > 0 && acc.width >= 3 {
            let off = acc.offset;
            let (r, g, b) = match acc.component {
                5126 => (
                    f32::from_le_bytes(bytes[off..off + 4].try_into().unwrap()),
                    f32::from_le_bytes(bytes[off + 4..off + 8].try_into().unwrap()),
                    f32::from_le_bytes(bytes[off + 8..off + 12].try_into().unwrap()),
                ),
                5123 => (
                    u16::from_le_bytes(bytes[off..off + 2].try_into().unwrap()) as f32 / 65535.0,
                    u16::from_le_bytes(bytes[off + 2..off + 4].try_into().unwrap()) as f32 / 65535.0,
                    u16::from_le_bytes(bytes[off + 4..off + 6].try_into().unwrap()) as f32 / 65535.0,
                ),
                _ => (
                    bytes[off] as f32 / 255.0,
                    bytes[off + 1] as f32 / 255.0,
                    bytes[off + 2] as f32 / 255.0,
                ),
            };
            return linear_rgb_hex(r, g, b);
        }
    }
    if let Some(mat_idx) = prim.material
        && let Some(mat) = glb.materials.get(mat_idx)
    {
        return linear_rgb_hex(mat.color[0] as f32, mat.color[1] as f32, mat.color[2] as f32);
    }
    "#ffffff".to_string()
}

#[derive(Debug, Clone)]
pub struct SceneNode {
    pub name: String,
    pub parent: Option<usize>,
    pub children: Vec<usize>,
    pub mesh: Option<usize>,
    pub perch: Option<NodePerchMeta>,
    pub translation: Vec3,
    pub rotation: Quat,
    pub scale: Vec3,
    pub world_matrix: Mat4,
    pub visible: bool,
}

#[derive(Debug, Clone)]
pub struct PartItem {
    pub id: String,
    pub label: String,
    pub group: Option<String>,
    pub color: String,
    pub node_indices: Vec<usize>,
}

#[derive(Debug, Clone)]
pub struct ExplodeEntry {
    pub node_idx: usize,
    pub base: Vec3,
    pub offset: Vec3,
}

#[derive(Debug, Clone)]
pub struct Camera {
    pub fov_deg: f32,
    pub aspect: f32,
    pub near: f32,
    pub far: f32,
    pub target: Vec3,
    pub radius: f32,
    pub theta: f32,
    pub phi: f32,
    pub min_distance: f32,
    pub max_distance: f32,
}

impl Default for Camera {
    fn default() -> Self {
        Self {
            fov_deg: 35.0,
            aspect: 1.0,
            near: 0.01,
            far: 1000.0,
            target: Vec3::ZERO,
            radius: 3.0,
            theta: 0.785,
            phi: 1.0,
            min_distance: 0.1,
            max_distance: 100.0,
        }
    }
}

impl Camera {
    pub fn position(&self) -> Vec3 {
        let sin_phi = self.phi.sin();
        self.target
            + Vec3::new(
                self.radius * sin_phi * self.theta.sin(),
                self.radius * self.phi.cos(),
                self.radius * sin_phi * self.theta.cos(),
            )
    }

    pub fn set_from_target_and_eye(&mut self, target: Vec3, eye: Vec3) {
        self.target = target;
        let offset = eye - target;
        let r = offset.length().max(1e-5);
        self.radius = r;
        self.phi = (offset.y / r).clamp(-1.0, 1.0).acos().clamp(0.001, PI - 0.001);
        self.theta = offset.x.atan2(offset.z);
    }

    pub fn view_matrix(&self) -> Mat4 {
        Mat4::look_at_rh(self.position(), self.target, Vec3::Y)
    }

    pub fn projection_matrix(&self) -> Mat4 {
        Mat4::perspective_rh_gl(
            self.fov_deg.to_radians(),
            self.aspect.max(1e-3),
            self.near,
            self.far,
        )
    }

    pub fn orbit_delta(&mut self, dx_px: f32, dy_px: f32, viewport_h: f32) {
        const ROTATE_SPEED: f32 = 0.85;
        let scale = (2.0 * PI * ROTATE_SPEED) / viewport_h.max(1.0);
        self.theta -= dx_px * scale;
        self.phi = (self.phi - dy_px * scale).clamp(0.001, PI - 0.001);
    }

    pub fn pan_delta(&mut self, dx_px: f32, dy_px: f32, viewport_h: f32) {
        let view = self.view_matrix();
        // Extract camera right and up axes in world space from view matrix rows
        let right = Vec3::new(view.x_axis.x, view.y_axis.x, view.z_axis.x);
        let up = Vec3::new(view.x_axis.y, view.y_axis.y, view.z_axis.y);
        let target_height = 2.0 * self.radius * (self.fov_deg.to_radians() * 0.5).tan();
        let unit = target_height / viewport_h.max(1.0);
        self.target -= right * (dx_px * unit);
        self.target += up * (dy_px * unit);
    }

    pub fn zoom_factor(&mut self, factor: f32) {
        if factor.is_finite() && factor > 0.0 {
            self.radius = (self.radius * factor).clamp(self.min_distance, self.max_distance);
        }
    }
}

pub struct SceneState {
    pub orient_translation: Vec3,
    pub orient_rotation: Quat,
    pub roots: Vec<usize>,
    pub nodes: Vec<SceneNode>,
    pub mesh_local_aabbs: Vec<Aabb>,
    pub model_radius: f32,
    pub max_dim: f32,
    pub parts: Vec<PartItem>,
    pub explode_entries: Vec<ExplodeEntry>,
    pub explode_mode: ExplodeMode,
    pub summary: String,
    pub camera: Camera,
}

impl SceneState {
    pub fn from_glb(bytes: &[u8], glb: &ValidatedGlb) -> Self {
        let mut mesh_local_aabbs = Vec::with_capacity(glb.meshes.len());
        for mesh in &glb.meshes {
            let mut aabb = Aabb::EMPTY;
            for prim in &mesh.geometry {
                let acc = &glb.accessors[prim.pos];
                if acc.min.len() == 3 && acc.max.len() == 3 {
                    aabb.expand_point(Vec3::new(acc.min[0] as f32, acc.min[1] as f32, acc.min[2] as f32));
                    aabb.expand_point(Vec3::new(acc.max[0] as f32, acc.max[1] as f32, acc.max[2] as f32));
                }
            }
            mesh_local_aabbs.push(aabb);
        }

        let mut nodes: Vec<SceneNode> = glb
            .nodes
            .iter()
            .map(|n| {
                let name = n
                    .name
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .or_else(|| {
                        n.mesh
                            .and_then(|mi| glb.meshes[mi].name.as_deref())
                            .filter(|s| !s.is_empty())
                    })
                    .unwrap_or("")
                    .to_string();
                let (scale, rotation, translation) = if let Some(m) = n.matrix {
                    let mf = m.map(|x| x as f32);
                    Mat4::from_cols_array(&mf).to_scale_rotation_translation()
                } else {
                    let t = n
                        .translation
                        .map(|v| Vec3::new(v[0] as f32, v[1] as f32, v[2] as f32))
                        .unwrap_or(Vec3::ZERO);
                    let r = n
                        .rotation
                        .map(|v| Quat::from_xyzw(v[0] as f32, v[1] as f32, v[2] as f32, v[3] as f32).normalize())
                        .unwrap_or(Quat::IDENTITY);
                    let s = n
                        .scale
                        .map(|v| Vec3::new(v[0] as f32, v[1] as f32, v[2] as f32))
                        .unwrap_or(Vec3::ONE);
                    (s, r, t)
                };
                SceneNode {
                    name,
                    parent: None,
                    children: n.children.clone(),
                    mesh: n.mesh,
                    perch: n.perch.clone(),
                    translation,
                    rotation,
                    scale,
                    world_matrix: Mat4::IDENTITY,
                    visible: true,
                }
            })
            .collect();

        for i in 0..nodes.len() {
            let children = nodes[i].children.clone();
            for c in children {
                nodes[c].parent = Some(i);
            }
        }

        let orient_rotation = if glb.z_up {
            Quat::from_rotation_x(-FRAC_PI_2)
        } else {
            Quat::IDENTITY
        };

        let mut scene = Self {
            orient_translation: Vec3::ZERO,
            orient_rotation,
            roots: glb.roots.clone(),
            nodes,
            mesh_local_aabbs,
            model_radius: 1.0,
            max_dim: 1.0,
            parts: Vec::new(),
            explode_entries: Vec::new(),
            explode_mode: ExplodeMode::None,
            summary: glb
                .summary
                .as_deref()
                .and_then(|s| clean_text(s, 200))
                .unwrap_or_default(),
            camera: Camera::default(),
        };

        scene.update_world_matrices();
        let initial_box = scene.compute_world_aabb(false);
        let dims = initial_box.size();
        scene.orient_translation = -initial_box.center();
        scene.update_world_matrices();

        scene.max_dim = dims.x.max(dims.y).max(dims.z).max(1e-3);
        scene.model_radius = (dims.length() * 0.5).max(1e-3);

        let (parts, authored) = scene.collect_parts(bytes, glb);
        let (explode_mode, explode_entries) = if !authored.is_empty() {
            (ExplodeMode::Authored, authored)
        } else {
            let radial = scene.build_radial_explode(&parts);
            if !radial.is_empty() {
                (ExplodeMode::Radial, radial)
            } else {
                (ExplodeMode::None, Vec::new())
            }
        };

        scene.parts = parts;
        scene.explode_mode = explode_mode;
        scene.explode_entries = explode_entries;
        scene
    }

    pub fn orient_matrix(&self) -> Mat4 {
        Mat4::from_translation(self.orient_translation) * Mat4::from_quat(self.orient_rotation)
    }

    pub fn update_world_matrices(&mut self) {
        let root_mat = self.orient_matrix();
        let roots = self.roots.clone();
        for r in roots {
            self.update_subtree(r, root_mat);
        }
    }

    fn update_subtree(&mut self, idx: usize, parent_world: Mat4) {
        let local = Mat4::from_scale_rotation_translation(
            self.nodes[idx].scale,
            self.nodes[idx].rotation,
            self.nodes[idx].translation,
        );
        let world = parent_world * local;
        self.nodes[idx].world_matrix = world;
        let children = self.nodes[idx].children.clone();
        for c in children {
            self.update_subtree(c, world);
        }
    }

    pub fn compute_world_aabb(&self, visible_only: bool) -> Aabb {
        let mut out = Aabb::EMPTY;
        for node in &self.nodes {
            if visible_only && !node.visible {
                continue;
            }
            if let Some(mi) = node.mesh {
                let local = self.mesh_local_aabbs[mi];
                out.union(local.transformed(node.world_matrix));
            }
        }
        out
    }

    fn collect_parts(&self, bytes: &[u8], glb: &ValidatedGlb) -> (Vec<PartItem>, Vec<ExplodeEntry>) {
        struct Collector<'a> {
            scene: &'a SceneState,
            bytes: &'a [u8],
            glb: &'a ValidatedGlb,
            by_id: HashMap<String, usize>,
            parts: Vec<PartItem>,
            authored: Vec<ExplodeEntry>,
            authored_seen: HashSet<usize>,
            fallback_index: usize,
        }

        impl Collector<'_> {
            fn walk(&mut self, idx: usize) {
                let node = &self.scene.nodes[idx];
                if let Some(ex) = node.perch.as_ref().and_then(|p| p.explode)
                    && self.authored_seen.insert(idx)
                {
                    self.authored.push(ExplodeEntry {
                        node_idx: idx,
                        base: node.translation,
                        offset: Vec3::new(ex[0] as f32, ex[1] as f32, ex[2] as f32),
                    });
                }
                if let Some(mesh_idx) = node.mesh {
                    let mut carrier = Some(idx);
                    let mut meta: Option<&NodePerchMeta> = None;
                    let mut fallback_name = "";
                    while let Some(ci) = carrier {
                        let cn = &self.scene.nodes[ci];
                        if meta.is_none() && cn.perch.is_some() {
                            meta = cn.perch.as_ref();
                        }
                        if fallback_name.is_empty()
                            && !cn.name.is_empty()
                            && !cn.name.eq_ignore_ascii_case("scene")
                        {
                            fallback_name = &cn.name;
                        }
                        carrier = cn.parent;
                    }

                    let part_key = meta
                        .and_then(|m| m.part.as_deref())
                        .and_then(|s| clean_text(s, 80))
                        .or_else(|| clean_text(fallback_name, 80))
                        .unwrap_or_else(|| {
                            self.fallback_index += 1;
                            format!("Part {}", self.fallback_index)
                        });
                    let label = meta
                        .and_then(|m| m.label.as_deref())
                        .and_then(|s| clean_text(s, 80))
                        .unwrap_or_else(|| part_key.replace('_', " "));
                    let group = meta
                        .and_then(|m| m.group.as_deref())
                        .and_then(|s| clean_text(s, 32));

                    if let Some(&pi) = self.by_id.get(&part_key) {
                        self.parts[pi].node_indices.push(idx);
                    } else {
                        let pi = self.parts.len();
                        self.by_id.insert(part_key.clone(), pi);
                        self.parts.push(PartItem {
                            id: part_key,
                            label,
                            group,
                            color: mesh_swatch_color(self.bytes, self.glb, mesh_idx),
                            node_indices: vec![idx],
                        });
                    }
                }

                for &child in &node.children {
                    self.walk(child);
                }
            }
        }

        let mut collector = Collector {
            scene: self,
            bytes,
            glb,
            by_id: HashMap::new(),
            parts: Vec::new(),
            authored: Vec::new(),
            authored_seen: HashSet::new(),
            fallback_index: 0,
        };
        for &root in &self.roots {
            collector.walk(root);
        }
        (collector.parts, collector.authored)
    }

    fn build_radial_explode(&self, parts: &[PartItem]) -> Vec<ExplodeEntry> {
        if parts.len() < 2 {
            return Vec::new();
        }
        let mut entries = Vec::new();
        let mut seen = HashSet::new();
        let dist = (self.max_dim * 0.42).max(1e-3);
        let orient_world = self.orient_matrix();

        for (idx, part) in parts.iter().enumerate() {
            let mut part_box = Aabb::EMPTY;
            for &ni in &part.node_indices {
                if let Some(mi) = self.nodes[ni].mesh {
                    part_box.union(self.mesh_local_aabbs[mi].transformed(self.nodes[ni].world_matrix));
                }
            }
            if part_box.is_empty() {
                continue;
            }
            let mut dir = part_box.center();
            if dir.length_squared() < 1e-8 {
                let angle = (idx as f32 / parts.len().max(1) as f32) * PI * 2.0;
                dir = Vec3::new(angle.cos() * 0.3, 1.0, angle.sin() * 0.3);
            }
            dir = dir.normalize() * dist;

            for &ni in &part.node_indices {
                if !seen.insert(ni) {
                    continue;
                }
                let parent_world = self.nodes[ni]
                    .parent
                    .map(|p| self.nodes[p].world_matrix)
                    .unwrap_or(orient_world);
                let (pscale, _, _) = parent_world.to_scale_rotation_translation();
                let avg_scale = (pscale.length() / 3.0_f32.sqrt()).max(1e-6);
                let inv_dir = parent_world.inverse().transform_vector3(dir).normalize_or_zero();
                let local_offset = inv_dir * (dir.length() / avg_scale);
                entries.push(ExplodeEntry {
                    node_idx: ni,
                    base: self.nodes[ni].translation,
                    offset: local_offset,
                });
            }
        }
        entries
    }

    pub fn set_explode(&mut self, value: f32) {
        let t = value.clamp(0.0, 1.0);
        for entry in &self.explode_entries {
            self.nodes[entry.node_idx].translation = entry.base + entry.offset * t;
        }
        self.update_world_matrices();
    }

    pub fn apply_visibility(&mut self, hidden: &HashSet<String>, isolated: Option<&str>) {
        for part in &self.parts {
            let show = match isolated {
                Some(iso) => part.id == iso,
                None => !hidden.contains(&part.id),
            };
            for &ni in &part.node_indices {
                self.nodes[ni].visible = show;
            }
        }
    }

    pub fn set_view(&mut self, preset: ViewPreset) {
        self.update_world_matrices();
        let cur_box = self.compute_world_aabb(true);
        let active_box = if cur_box.is_empty() {
            self.compute_world_aabb(false)
        } else {
            cur_box
        };
        let cur_center = active_box.center();
        let cur_radius = (active_box.size().length() * 0.5).max(1e-3);
        let dir = preset.direction();
        let v_fov = self.camera.fov_deg.to_radians();
        let h_fov = 2.0 * ((v_fov * 0.5).tan() * self.camera.aspect.max(0.15)).atan();
        let fit = cur_radius / (v_fov.min(h_fov) * 0.5).sin();

        self.camera.min_distance = self.model_radius.min(cur_radius) * 0.2;
        self.camera.max_distance = (fit * 1.2).max(cur_radius * 16.0);
        self.camera.near = (cur_radius * 0.005).max(1e-5);
        self.camera.far = (fit * 4.0).max(cur_radius * 180.0).max(10.0);
        let eye = cur_center + dir * (fit * 1.15);
        self.camera.set_from_target_and_eye(cur_center, eye);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use perch_glb::{GLB_CHUNK_BIN, GLB_CHUNK_JSON, GLB_MAGIC, GLB_VERSION, validate_glb_bytes};
    use serde_json::json;

    fn pad4(mut v: Vec<u8>, fill: u8) -> Vec<u8> {
        let rem = v.len() & 3;
        if rem != 0 {
            v.resize(v.len() + (4 - rem), fill);
        }
        v
    }

    fn make_two_part_glb(z_up: bool, authored_explode: bool) -> Vec<u8> {
        let positions: [f32; 9] = [0.0, 0.0, 0.0, 10.0, 0.0, 0.0, 0.0, 10.0, 0.0];
        let pos_bytes: Vec<u8> = positions.iter().flat_map(|f| f.to_le_bytes()).collect();
        let bin = pad4(pos_bytes, 0);

        let n0 = if authored_explode {
            json!({
                "name": "base",
                "mesh": 0,
                "translation": [0.0, 0.0, 0.0],
                "extras": { "perch": { "part": "base", "label": "Base <img src=x>", "group": "printed", "explode": [0, 0, 0] } }
            })
        } else {
            json!({ "name": "PCB_Board", "mesh": 0, "translation": [0.0, 0.0, 0.0] })
        };
        let n1 = if authored_explode {
            json!({
                "name": "lid",
                "mesh": 0,
                "translation": [0.0, 0.0, 20.0],
                "extras": { "perch": { "part": "lid", "label": "Top Lid", "group": "printed", "explode": [0, 0, 50] } }
            })
        } else {
            json!({ "name": "U1_MCU", "mesh": 0, "translation": [5.0, 2.0, 1.0] })
        };

        let mut scene = json!({ "name": "Scene", "nodes": [0, 1] });
        if z_up {
            scene["extras"] = json!({ "perch": { "up": "Z", "summary": "Z-up CAD <script>x</script>" } });
        }

        let gltf = json!({
            "asset": { "version": "2.0" },
            "scene": 0,
            "scenes": [scene],
            "nodes": [n0, n1],
            "meshes": [{
                "name": "tri",
                "primitives": [{ "attributes": { "POSITION": 0 }, "material": 0 }]
            }],
            "materials": [{ "pbrMetallicRoughness": { "baseColorFactor": [0.2, 0.4, 0.8, 1.0] } }],
            "accessors": [{ "bufferView": 0, "componentType": 5126, "count": 3, "type": "VEC3" }],
            "bufferViews": [{ "buffer": 0, "byteOffset": 0, "byteLength": 36 }],
            "buffers": [{ "byteLength": bin.len() }]
        });

        let json_chunk = pad4(serde_json::to_vec(&gltf).unwrap(), 0x20);
        let mut out = Vec::new();
        let total = (12 + 8 + json_chunk.len() + 8 + bin.len()) as u32;
        out.extend_from_slice(&GLB_MAGIC.to_le_bytes());
        out.extend_from_slice(&GLB_VERSION.to_le_bytes());
        out.extend_from_slice(&total.to_le_bytes());
        out.extend_from_slice(&(json_chunk.len() as u32).to_le_bytes());
        out.extend_from_slice(&GLB_CHUNK_JSON.to_le_bytes());
        out.extend_from_slice(&json_chunk);
        out.extend_from_slice(&(bin.len() as u32).to_le_bytes());
        out.extend_from_slice(&GLB_CHUNK_BIN.to_le_bytes());
        out.extend_from_slice(&bin);
        out
    }

    #[test]
    fn authored_explode_parts_visibility_and_presets() {
        let bytes = make_two_part_glb(true, true);
        let glb = validate_glb_bytes(&bytes).unwrap();
        let mut sc = SceneState::from_glb(&bytes, &glb);

        assert_eq!(sc.explode_mode, ExplodeMode::Authored);
        assert_eq!(sc.parts.len(), 2);
        assert_eq!(sc.parts[0].label, "Base <img src=x>");
        assert_eq!(sc.summary, "Z-up CAD <script>x</script>");
        assert!(sc.parts[0].color.starts_with('#') && sc.parts[0].color.len() == 7);

        let before = sc.nodes[1].world_matrix;
        sc.set_explode(0.8);
        assert_ne!(sc.nodes[1].world_matrix, before);
        assert!((sc.nodes[1].translation.z - 60.0).abs() < 1e-4);

        let mut hidden = HashSet::new();
        hidden.insert("lid".to_string());
        sc.apply_visibility(&hidden, None);
        assert!(sc.nodes[0].visible);
        assert!(!sc.nodes[1].visible);

        sc.apply_visibility(&hidden, Some("lid"));
        assert!(!sc.nodes[0].visible);
        assert!(sc.nodes[1].visible);

        for preset in ViewPreset::ALL {
            sc.set_view(preset);
            assert!(sc.camera.position().is_finite());
            assert!(sc.camera.view_matrix().is_finite());
            assert!(sc.camera.projection_matrix().is_finite());
        }
    }

    #[test]
    fn radial_explode_and_camera_controls() {
        let bytes = make_two_part_glb(false, false);
        let glb = validate_glb_bytes(&bytes).unwrap();
        let mut sc = SceneState::from_glb(&bytes, &glb);

        assert_eq!(sc.explode_mode, ExplodeMode::Radial);
        assert_eq!(sc.parts.len(), 2);
        assert_eq!(sc.explode_entries.len(), 2);

        let base1 = sc.nodes[1].translation;
        sc.set_explode(1.0);
        assert!((sc.nodes[1].translation - base1).length() > 1e-3);

        sc.set_view(ViewPreset::Iso);
        let pos0 = sc.camera.position();
        sc.camera.orbit_delta(40.0, 20.0, 400.0);
        assert_ne!(sc.camera.position(), pos0);

        let r0 = sc.camera.radius;
        sc.camera.zoom_factor(0.5);
        assert!(sc.camera.radius < r0);
        sc.camera.zoom_factor(1e-9);
        assert!(sc.camera.radius >= sc.camera.min_distance);
    }

    #[test]
    fn clean_text_strips_controls_and_preserves_literal_html() {
        assert_eq!(
            clean_text("  Hi\x00\u{202E}<b>test</b>\n", 80).as_deref(),
            Some("Hi  <b>test</b>")
        );
        assert_eq!(clean_text("\x00\t\n", 80), None);
    }
}
