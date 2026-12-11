use bytemuck::{Pod, Zeroable};
use ipc_proto::types::{AgentNodeId, Rect};

/// Per-instance GPU data for Set-of-Mark bounding box overlays.
#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
pub struct SomBoxInstance {
    /// Normalized NDC rect: [x_min, y_min, width, height] in [0..1] viewport space.
    pub rect_norm: [f32; 4],
    /// RGBA border/badge color.
    pub color: [f32; 4],
    /// AgentNodeId encoded for debugging / shader tinting.
    pub node_id: u32,
    pub _pad: [u32; 3],
}

impl SomBoxInstance {
    pub fn vertex_layout() -> wgpu::VertexBufferLayout<'static> {
        wgpu::VertexBufferLayout {
            array_stride: std::mem::size_of::<SomBoxInstance>() as wgpu::BufferAddress,
            step_mode: wgpu::VertexStepMode::Instance,
            attributes: &[
                wgpu::VertexAttribute {
                    offset: 0,
                    shader_location: 0,
                    format: wgpu::VertexFormat::Float32x4,
                },
                wgpu::VertexAttribute {
                    offset: 16,
                    shader_location: 1,
                    format: wgpu::VertexFormat::Float32x4,
                },
                wgpu::VertexAttribute {
                    offset: 32,
                    shader_location: 2,
                    format: wgpu::VertexFormat::Uint32,
                },
            ],
        }
    }
}

/// Converts renderer `(AgentNodeId, Rect)` tuples into normalized GPU instance data.
pub fn build_som_instances(
    boxes: &[(AgentNodeId, Rect)],
    viewport_width: f32,
    viewport_height: f32,
) -> Vec<SomBoxInstance> {
    let vw = viewport_width.max(1.0);
    let vh = viewport_height.max(1.0);
    boxes
        .iter()
        .map(|(id, r)| SomBoxInstance {
            rect_norm: [r.x / vw, r.y / vh, r.width / vw, r.height / vh],
            color: [0.22, 0.65, 1.0, 0.90],
            node_id: id.0,
            _pad: [0; 3],
        })
        .collect()
}
