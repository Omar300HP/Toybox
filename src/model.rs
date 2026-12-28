//! CPU-side meshes: loading the embedded .glb toys and building the small
//! procedural meshes (confetti gem, shadow quad).
//!
//! The toys are three.js exports: several nodes, several primitives, colors
//! only through each material's `baseColorFactor` (no textures). Every
//! primitive is flattened into one vertex buffer with the node transform
//! applied and the material color baked into the vertices, so each toy is a
//! single draw call that keeps its eyes, cheeks and other colored parts.

use bytemuck::{Pod, Zeroable};
use glam::{Mat3, Mat4, Vec3};

/// Largest dimension of every toy after normalization (world units).
pub const TOY_SIZE: f32 = 1.9;

/// Vertex format shared by all scene meshes.
#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable, PartialEq)]
pub struct Vertex {
    /// Position.
    pub pos: [f32; 3],
    /// Unit normal.
    pub normal: [f32; 3],
    /// Linear RGB albedo.
    pub color: [f32; 3],
}

/// An indexed triangle mesh.
#[derive(Debug, Clone, Default)]
pub struct MeshData {
    /// Vertices.
    pub vertices: Vec<Vertex>,
    /// Triangle list indices.
    pub indices: Vec<u32>,
}

/// Loads a .glb, bakes materials into vertex colors and normalizes it:
/// centered in X/Z, resting on y = 0, largest side = [`TOY_SIZE`].
pub fn load_glb(bytes: &[u8]) -> Result<MeshData, String> {
    let gltf = gltf::Gltf::from_slice(bytes).map_err(|e| e.to_string())?;
    let blob = gltf.blob.as_deref();
    let doc = &gltf.document;
    let scene = doc
        .default_scene()
        .or_else(|| doc.scenes().next())
        .ok_or("no scene")?;
    let mut mesh = MeshData::default();
    for node in scene.nodes() {
        collect_node(&node, Mat4::IDENTITY, blob, &mut mesh);
    }
    if mesh.indices.is_empty() {
        return Err("model has no triangles".into());
    }
    normalize(&mut mesh);
    Ok(mesh)
}

fn collect_node(node: &gltf::Node, parent: Mat4, blob: Option<&[u8]>, out: &mut MeshData) {
    let world = parent * Mat4::from_cols_array_2d(&node.transform().matrix());
    let normal_mat = Mat3::from_mat4(world).inverse().transpose();
    let flip = world.determinant() < 0.0;
    if let Some(mesh) = node.mesh() {
        for prim in mesh.primitives() {
            if prim.mode() != gltf::mesh::Mode::Triangles {
                continue;
            }
            let reader = prim.reader(|b| match b.source() {
                gltf::buffer::Source::Bin => blob,
                gltf::buffer::Source::Uri(_) => None,
            });
            let Some(positions) = reader.read_positions() else {
                continue;
            };
            let positions: Vec<[f32; 3]> = positions.collect();
            let normals: Option<Vec<[f32; 3]>> = reader.read_normals().map(|n| n.collect());
            let colors: Option<Vec<[f32; 3]>> =
                reader.read_colors(0).map(|c| c.into_rgb_f32().collect());
            let base = prim.material().pbr_metallic_roughness().base_color_factor();
            let indices: Vec<u32> = match reader.read_indices() {
                Some(i) => i.into_u32().collect(),
                None => (0..positions.len() as u32).collect(),
            };

            let first = out.vertices.len() as u32;
            for (i, p) in positions.iter().enumerate() {
                let n = normals
                    .as_ref()
                    .and_then(|n| n.get(i))
                    .copied()
                    .unwrap_or([0.0, 1.0, 0.0]);
                let vc = colors
                    .as_ref()
                    .and_then(|c| c.get(i))
                    .copied()
                    .unwrap_or([1.0; 3]);
                out.vertices.push(Vertex {
                    pos: world.transform_point3(Vec3::from(*p)).to_array(),
                    normal: (normal_mat * Vec3::from(n)).normalize_or_zero().to_array(),
                    color: [base[0] * vc[0], base[1] * vc[1], base[2] * vc[2]],
                });
            }
            for tri in indices.chunks_exact(3) {
                if flip {
                    out.indices.extend_from_slice(&[
                        first + tri[0],
                        first + tri[2],
                        first + tri[1],
                    ]);
                } else {
                    out.indices.extend_from_slice(&[
                        first + tri[0],
                        first + tri[1],
                        first + tri[2],
                    ]);
                }
            }
            if normals.is_none() {
                compute_normals(out, first);
            }
        }
    }
    for child in node.children() {
        collect_node(&child, world, blob, out);
    }
}

/// Smooth normals for vertices `first..` from the triangles that use them.
fn compute_normals(mesh: &mut MeshData, first: u32) {
    let mut acc = vec![Vec3::ZERO; mesh.vertices.len() - first as usize];
    for tri in mesh.indices.chunks_exact(3) {
        if tri.iter().any(|&i| i < first) {
            continue;
        }
        let p = |i: u32| Vec3::from(mesh.vertices[i as usize].pos);
        let n = (p(tri[1]) - p(tri[0])).cross(p(tri[2]) - p(tri[0]));
        for &i in tri {
            acc[(i - first) as usize] += n;
        }
    }
    for (k, n) in acc.into_iter().enumerate() {
        let n = if n.length_squared() > 1e-20 {
            n.normalize()
        } else {
            Vec3::Y
        };
        mesh.vertices[first as usize + k].normal = n.to_array();
    }
}

fn bounds(mesh: &MeshData) -> (Vec3, Vec3) {
    let mut lo = Vec3::splat(f32::MAX);
    let mut hi = Vec3::splat(f32::MIN);
    for v in &mesh.vertices {
        lo = lo.min(Vec3::from(v.pos));
        hi = hi.max(Vec3::from(v.pos));
    }
    (lo, hi)
}

fn normalize(mesh: &mut MeshData) {
    let (lo, hi) = bounds(mesh);
    let size = (hi - lo).max_element().max(1e-6);
    let scale = TOY_SIZE / size;
    let offset = Vec3::new((lo.x + hi.x) * 0.5, lo.y, (lo.z + hi.z) * 0.5);
    for v in &mut mesh.vertices {
        v.pos = ((Vec3::from(v.pos) - offset) * scale).to_array();
    }
}

/// A flat-shaded octahedron "gem" (radius 0.16) for confetti and sparkles.
pub fn gem_mesh() -> MeshData {
    let r = 0.16;
    let pts = [
        Vec3::X * r,
        -Vec3::X * r,
        Vec3::Y * r,
        -Vec3::Y * r,
        Vec3::Z * r,
        -Vec3::Z * r,
    ];
    let faces = [
        [0, 2, 4],
        [4, 2, 1],
        [1, 2, 5],
        [5, 2, 0],
        [4, 3, 0],
        [1, 3, 4],
        [5, 3, 1],
        [0, 3, 5],
    ];
    let mut mesh = MeshData::default();
    for f in faces {
        let (a, b, c) = (pts[f[0]], pts[f[1]], pts[f[2]]);
        let n = (b - a).cross(c - a).normalize().to_array();
        for p in [a, b, c] {
            mesh.indices.push(mesh.vertices.len() as u32);
            mesh.vertices.push(Vertex {
                pos: p.to_array(),
                normal: n,
                color: [1.0; 3],
            });
        }
    }
    mesh
}

/// Unit quad on the floor (x/z in -1..1), used for blob shadows.
pub fn floor_quad() -> MeshData {
    let corners = [
        [-1.0, 0.0, -1.0],
        [1.0, 0.0, -1.0],
        [1.0, 0.0, 1.0],
        [-1.0, 0.0, 1.0],
    ];
    MeshData {
        vertices: corners
            .iter()
            .map(|&pos| Vertex {
                pos,
                normal: [0.0, 1.0, 0.0],
                color: [1.0; 3],
            })
            .collect(),
        indices: vec![0, 2, 1, 0, 3, 2],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::assets::model_glb;
    use crate::theme::Toy;

    #[test]
    fn every_toy_loads_normalized_and_multicolored() {
        for toy in Toy::ALL {
            let m = load_glb(model_glb(toy)).unwrap_or_else(|e| panic!("{toy:?}: {e}"));
            assert!(m.indices.len() >= 3 && m.indices.len() % 3 == 0);
            assert!(m.indices.iter().all(|&i| (i as usize) < m.vertices.len()));
            let (lo, hi) = bounds(&m);
            assert!(lo.y.abs() < 1e-3, "{toy:?} base {}", lo.y);
            assert!(((hi - lo).max_element() - TOY_SIZE).abs() < 1e-3);
            assert!((lo.x + hi.x).abs() < 1e-3 && (lo.z + hi.z).abs() < 1e-3);
            let mut colors: Vec<[u32; 3]> = m
                .vertices
                .iter()
                .map(|v| {
                    [
                        (v.color[0] * 100.0) as u32,
                        (v.color[1] * 100.0) as u32,
                        (v.color[2] * 100.0) as u32,
                    ]
                })
                .collect();
            colors.sort();
            colors.dedup();
            assert!(colors.len() >= 2, "{toy:?} has only one color");
        }
    }

    #[test]
    fn procedural_meshes_are_valid() {
        for m in [gem_mesh(), floor_quad()] {
            assert_eq!(m.indices.len() % 3, 0);
            assert!(m.indices.iter().all(|&i| (i as usize) < m.vertices.len()));
        }
    }
}
