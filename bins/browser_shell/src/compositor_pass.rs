use wgpu::{
    CommandEncoder, LoadOp, Operations, RenderPassColorAttachment, RenderPassDescriptor, StoreOp,
    TextureView,
};

pub struct ViewportRenderArgs<'a> {
    pub target_view: &'a TextureView,
    pub tab_texture_bind_group: &'a wgpu::BindGroup,
    pub viewport_pipeline: &'a wgpu::RenderPipeline,
    pub som_overlay_pipeline: &'a wgpu::RenderPipeline,
    /// Pixel coordinates computed by `build_shell_ui().viewport_rect * scale_factor`.
    pub scissor: (u32, u32, u32, u32),
    pub draw_som_badges: bool,
    pub som_instance_buffer: &'a wgpu::Buffer,
    pub som_badge_count: u32,
}

/// Executes Pass 1 (scissored web texture) and Pass 2 (GPU Set-of-Mark badges),
/// leaving the surface ready for Pass 3/4 (`egui-wgpu` chrome, side panel, and modal).
pub fn encode_viewport_and_som_passes(
    encoder: &mut CommandEncoder,
    args: &ViewportRenderArgs<'_>,
) {
    let (sx, sy, sw, sh) = args.scissor;
    let mut pass = encoder.begin_render_pass(&RenderPassDescriptor {
        label: Some("viewport_and_som_pass"),
        color_attachments: &[Some(RenderPassColorAttachment {
            view: args.target_view,
            resolve_target: None,
            ops: Operations {
                load: LoadOp::Clear(wgpu::Color {
                    r: 0.09,
                    g: 0.10,
                    b: 0.12,
                    a: 1.0,
                }),
                store: StoreOp::Store,
            },
        })],
        depth_stencil_attachment: None,
        timestamp_writes: None,
        occlusion_query_set: None,
    });

    if sw > 0 && sh > 0 {
        // Hardware scissor guarantees untrusted tab pixels never bleed into the side panel.
        pass.set_scissor_rect(sx, sy, sw, sh);
        pass.set_viewport(sx as f32, sy as f32, sw as f32, sh as f32, 0.0, 1.0);

        pass.set_pipeline(args.viewport_pipeline);
        pass.set_bind_group(0, args.tab_texture_bind_group, &[]);
        pass.draw(0..6, 0..1);

        if args.draw_som_badges && args.som_badge_count > 0 {
            pass.set_pipeline(args.som_overlay_pipeline);
            pass.set_vertex_buffer(0, args.som_instance_buffer.slice(..));
            pass.draw(0..6, 0..args.som_badge_count);
        }
    }
}
