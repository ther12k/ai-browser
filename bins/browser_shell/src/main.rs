mod compositor_pass;
mod headed_proof;
mod headless;
mod human_input;
mod panel_state;
mod startup_url;
mod ui_layout;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, OnceLock,
};
use std::time::{Duration, Instant};

use ai_bridge::adapters::anthropic::AnthropicProvider;
use ai_bridge::adapters::gemini::GeminiProvider;
use ai_bridge::adapters::openai_compat::OpenAiCompatProvider;
use ai_bridge::audit::{ConfirmationApprover, HumanInputContext};
use ai_bridge::dispatch::ModalPrompt;
use ai_bridge::identity::IdentityRegistry;
use ai_bridge::policy::{PolicyEngine, SessionPolicy};
use ai_bridge::provider::{ModelCapabilities, ModelTier};
use ai_bridge::router::{ModelEndpoint, ModelRouter};
use ai_bridge::session_restore::CommittedHistoryCapture;
use ai_bridge::subagent::{
    BrowserSubagent, BrowserSubagentTask, HandoffState, ProfileIsolation, SubagentArtifact,
    SubagentProgressEvent, SubagentTabHandle,
};
use ai_bridge::tab_client::GatedTabClient;
use compositor::shm::ShmFrameStore;
use compositor::som_overlay::{build_som_instances, SomBoxInstance};
use compositor::{SOM_OVERLAY_WGSL, VIEWPORT_WGSL};
use compositor_pass::ViewportRenderArgs;
use headed_proof::{HeadedProofArgs, HeadedProofLogger};
use ipc_proto::messages::{MouseButton, RendererToShell, ShellToRenderer};
use ipc_proto::types::{AgentNodeId, DomEpoch, Rect, ShmFrameDescriptor, TabId, TaintedText};
use owner_net::OwnerFetchClient;
use panel_state::{PanelPhase, PanelUiAction, TabSidePanelState};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch};
use winit::application::ApplicationHandler;
use winit::dpi::PhysicalPosition;
use winit::event::{DeviceId, ElementState, MouseButton as WinitMouseButton, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::window::{Window, WindowId};

/// Max Set-of-Mark badge instances uploaded per frame.
const MAX_SOM_INSTANCES: usize = 256;

/// Renderer viewport size in logical pixels (tab_renderer lays
/// out at 920x760; the shell stretches that frame over the egui
/// viewport rect, so human clicks are scaled back into this
/// space before forwarding — issue #56).
const RENDERER_VIEWPORT: (f32, f32) = (920.0, 760.0);

/// Pixels per wheel line for `MouseWheel` line deltas.
const WHEEL_LINE_PX: f32 = 40.0;

/// Async events pushed from Tokio IPC/subagent tasks into the non-blocking `winit` loop.
pub enum ShellWakeEvent {
    RendererStartupFailed(String),
    SubagentProgress(SubagentProgressEvent),
    /// Final artifact of a background `BrowserSubagent` run, delivered
    /// after its `Completed` progress event.
    SubagentCompleted(SubagentArtifact),
    ModalRequested(ModalPrompt),
    DomEpochAdvanced {
        tab_id: TabId,
        new_epoch: DomEpoch,
    },
    FramePresented {
        tab_id: TabId,
        frame: ShmFrameDescriptor,
    },
    NavigationCommitted {
        tab_id: TabId,
        url: String,
        title: TaintedText,
        epoch: DomEpoch,
    },
    /// Scroll/resize/reflow moved the layout/paint epoch
    /// only (ADR-0070): redraw, no DOM epoch change.
    LayoutPaintEpochAdvanced {
        tab_id: TabId,
    },
}

/// Bridge-side decision for a renderer startup failure: deliver the
/// reason to the side panel, unless the shell is already exiting —
/// a failure racing shutdown must not flip the panel into
/// `StartupFailed` after the user closed the window.
fn startup_failure_event(exiting: &AtomicBool, reason: String) -> Option<ShellWakeEvent> {
    if exiting.load(Ordering::SeqCst) {
        None
    } else {
        Some(ShellWakeEvent::RendererStartupFailed(reason))
    }
}

/// Wake event for a navigation the shell itself requested
/// over RPC (startup URL). `navigate()` consumes
/// `NavigationCommitted` as the RPC response, never as an
/// unsolicited push, so without this the shell's
/// session-capture handler (ADR-0125 slice 1) would never
/// see the initial commit. Sent exactly once per confirmed
/// startup navigation; the push forwarder cannot also
/// deliver it.
fn startup_navigation_committed_event(
    tab_id: TabId,
    url: String,
    title: TaintedText,
    epoch: DomEpoch,
) -> ShellWakeEvent {
    ShellWakeEvent::NavigationCommitted {
        tab_id,
        url,
        title,
        epoch,
    }
}

/// wgpu + egui state created once the window exists (`ApplicationHandler::resumed`).
struct GpuState {
    surface: wgpu::Surface<'static>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    config: wgpu::SurfaceConfiguration,
    egui_state: egui_winit::State,
    egui_renderer: egui_wgpu::Renderer,
    viewport_pipeline: wgpu::RenderPipeline,
    som_pipeline: wgpu::RenderPipeline,
    bind_group_layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    tab_texture: wgpu::Texture,
    tab_bind_group: wgpu::BindGroup,
    tab_texture_size: (u32, u32),
    som_instance_buffer: wgpu::Buffer,
    shm: ShmFrameStore,
    adapter_name: String,
    adapter_backend: String,
    adapter_device_type: String,
}

impl GpuState {
    /// Synchronous wrapper: wgpu adapter/device requests are async, so run
    /// them on a scratch current-thread runtime inside `resumed`.
    fn new(
        window: &Arc<Window>,
        egui_ctx: &egui::Context,
        shm_dir: PathBuf,
    ) -> Result<Self, String> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|err| format!("scratch tokio runtime: {err}"))?;
        rt.block_on(Self::new_async(window, egui_ctx, shm_dir))
    }

    async fn new_async(
        window: &Arc<Window>,
        egui_ctx: &egui::Context,
        shm_dir: PathBuf,
    ) -> Result<Self, String> {
        let size = window.inner_size();
        // wgpu 23: Instance::new takes the descriptor by value
        // (wgpu 24 changed it to a reference).
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: wgpu::Backends::all(),
            ..Default::default()
        });
        let surface = instance
            .create_surface(Arc::clone(window))
            .map_err(|err| format!("create_surface: {err}"))?;
        let adapter = instance
            .request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::HighPerformance,
                compatible_surface: Some(&surface),
                force_fallback_adapter: false,
            })
            .await
            .ok_or_else(|| "no suitable wgpu adapter found".to_string())?;
        let adapter_info = adapter.get_info();
        let (device, queue) = adapter
            .request_device(
                &wgpu::DeviceDescriptor {
                    label: Some("browser_shell"),
                    required_features: wgpu::Features::empty(),
                    required_limits: wgpu::Limits::default(),
                    memory_hints: wgpu::MemoryHints::default(),
                },
                None,
            )
            .await
            .map_err(|err| format!("request_device: {err}"))?;

        let caps = surface.get_capabilities(&adapter);
        let format = caps
            .formats
            .iter()
            .copied()
            .find(|f| *f == wgpu::TextureFormat::Bgra8UnormSrgb)
            .or_else(|| {
                caps.formats
                    .iter()
                    .copied()
                    .find(|f| *f == wgpu::TextureFormat::Rgba8UnormSrgb)
            })
            .unwrap_or(wgpu::TextureFormat::Bgra8UnormSrgb);
        let mut config = surface
            .get_default_config(&adapter, size.width.max(1), size.height.max(1))
            .ok_or_else(|| "surface has no default configuration".to_string())?;
        config.format = format;
        config.present_mode = wgpu::PresentMode::Fifo;
        if let Some(alpha) = caps.alpha_modes.first() {
            config.alpha_mode = *alpha;
        }
        surface.configure(&device, &config);

        let egui_state = egui_winit::State::new(
            egui_ctx.clone(),
            egui::ViewportId::ROOT,
            window.as_ref(),
            Some(window.scale_factor() as f32),
            None,
            None,
        );
        let egui_renderer = egui_wgpu::Renderer::new(&device, format, None, 1, false);

        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("tab_texture_bind_group_layout"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("shell_pipeline_layout"),
            bind_group_layouts: &[&bind_group_layout],
            push_constant_ranges: &[],
        });
        let viewport_pipeline = Self::make_pipeline(
            &device,
            "viewport_pipeline",
            VIEWPORT_WGSL,
            &pipeline_layout,
            &[],
            format,
            Some(wgpu::BlendState::REPLACE),
        );
        let som_pipeline = Self::make_pipeline(
            &device,
            "som_overlay_pipeline",
            SOM_OVERLAY_WGSL,
            &pipeline_layout,
            &[SomBoxInstance::vertex_layout()],
            format,
            Some(wgpu::BlendState::ALPHA_BLENDING),
        );

        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("tab_sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::FilterMode::Nearest,
            ..Default::default()
        });
        let (tab_texture, tab_bind_group) =
            Self::make_tab_texture(&device, &bind_group_layout, &sampler, 1, 1);
        let som_instance_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("som_instance_buffer"),
            size: (MAX_SOM_INSTANCES * std::mem::size_of::<SomBoxInstance>()) as u64,
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let shm = ShmFrameStore::new(shm_dir).map_err(|err| format!("shm store: {err}"))?;

        Ok(Self {
            surface,
            device,
            queue,
            config,
            egui_state,
            egui_renderer,
            viewport_pipeline,
            som_pipeline,
            bind_group_layout,
            sampler,
            tab_texture,
            tab_bind_group,
            tab_texture_size: (1, 1),
            som_instance_buffer,
            shm,
            adapter_name: adapter_info.name,
            adapter_backend: format!("{:?}", adapter_info.backend),
            adapter_device_type: format!("{:?}", adapter_info.device_type),
        })
    }

    fn make_pipeline(
        device: &wgpu::Device,
        label: &str,
        shader_src: &str,
        layout: &wgpu::PipelineLayout,
        vertex_buffers: &[wgpu::VertexBufferLayout<'_>],
        format: wgpu::TextureFormat,
        blend: Option<wgpu::BlendState>,
    ) -> wgpu::RenderPipeline {
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some(label),
            source: wgpu::ShaderSource::Wgsl(shader_src.into()),
        });
        device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some(label),
            layout: Some(layout),
            vertex: wgpu::VertexState {
                module: &module,
                entry_point: Some("vs_main"),
                buffers: vertex_buffers,
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &module,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleList,
                strip_index_format: None,
                front_face: wgpu::FrontFace::Ccw,
                cull_mode: None,
                polygon_mode: wgpu::PolygonMode::Fill,
                unclipped_depth: false,
                conservative: false,
            },
            depth_stencil: None,
            multisample: wgpu::MultisampleState {
                count: 1,
                mask: !0,
                alpha_to_coverage_enabled: false,
            },
            multiview: None,
            cache: None,
        })
    }

    fn make_tab_texture(
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        sampler: &wgpu::Sampler,
        width: u32,
        height: u32,
    ) -> (wgpu::Texture, wgpu::BindGroup) {
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("tab_texture"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8UnormSrgb,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("tab_texture_bind_group"),
            layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(sampler),
                },
            ],
        });
        (texture, bind_group)
    }

    fn resize(&mut self, width: u32, height: u32) {
        if width == 0 || height == 0 {
            return;
        }
        if self.config.width == width && self.config.height == height {
            return;
        }
        self.config.width = width;
        self.config.height = height;
        self.surface.configure(&self.device, &self.config);
    }

    fn configure(&mut self) {
        self.surface.configure(&self.device, &self.config);
    }

    /// Upload the latest shared-memory RGBA frame, recreating the tab
    /// texture + bind group when the frame size changed.
    fn upload_frame(
        &mut self,
        frame: &ShmFrameDescriptor,
    ) -> Result<(), compositor::shm::ShmError> {
        if frame.width == 0 || frame.height == 0 {
            return Ok(());
        }
        if (frame.width, frame.height) != self.tab_texture_size {
            let (texture, bind_group) = Self::make_tab_texture(
                &self.device,
                &self.bind_group_layout,
                &self.sampler,
                frame.width,
                frame.height,
            );
            self.tab_texture = texture;
            self.tab_bind_group = bind_group;
            self.tab_texture_size = (frame.width, frame.height);
        }
        self.shm
            .upload_to_wgpu_texture(&self.queue, &self.tab_texture, frame)
    }
}

fn cursor_in_egui_points(position: PhysicalPosition<f64>, pixels_per_point: f32) -> (f32, f32) {
    (
        position.x as f32 / pixels_per_point,
        position.y as f32 / pixels_per_point,
    )
}

/// Route viewport pointer input using the latest winit position, not egui's
/// hover position from the previous UI pass. Shell chrome and its hit margins
/// still own their input.
fn route_viewport_pointer(
    cursor_pos: Option<(f32, f32)>,
    viewport_rect: (f32, f32, f32, f32),
    resize_margin: f32,
    top_margin: f32,
    egui_owns_pointer: bool,
) -> Result<(f32, f32), &'static str> {
    let (x, y) = cursor_pos.ok_or("cursor_unknown")?;
    let (min_x, min_y, w, h) = viewport_rect;
    if w <= 0.0 || h <= 0.0 {
        return Err("empty_viewport");
    }
    if !(x >= min_x && x < min_x + w && y >= min_y && y < min_y + h) {
        return Err("outside_viewport");
    }
    if x >= min_x + w - resize_margin {
        return Err("panel_resize_edge");
    }
    // egui-winit's screen starts at y=0; only the handoff strip can
    // inset the top of this layout. Its near-hit area extends below it.
    if min_y > 0.0 && y <= min_y + top_margin {
        return Err("handoff_strip_edge");
    }
    if egui_owns_pointer {
        return Err("egui_pointer_owner");
    }
    // Scale from the stretched shell viewport to renderer space.
    Ok((
        min_x + (x - min_x) * RENDERER_VIEWPORT.0 / w,
        min_y + (y - min_y) * RENDERER_VIEWPORT.1 / h,
    ))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PointerOwner {
    Page,
    Chrome,
}

const EGUI_POINTER_BUTTONS: [egui::PointerButton; egui::NUM_POINTER_BUTTONS] = {
    use egui::PointerButton::{Extra1, Extra2, Middle, Primary, Secondary};
    [Primary, Secondary, Middle, Extra1, Extra2]
};

fn cancel_egui_pointer_on_blur(ctx: &egui::Context, queued: &mut Vec<egui::Event>) {
    let before = ctx.input(|input| EGUI_POINTER_BUTTONS.map(|b| input.pointer.button_down(b)));
    let mut down = before;
    let mut last_release = [None; egui::NUM_POINTER_BUTTONS];
    for (index, event) in queued.iter().enumerate() {
        if let egui::Event::PointerButton {
            button, pressed, ..
        } = *event
        {
            down[button as usize] = pressed;
            if !pressed {
                last_release[button as usize] = Some(index);
            }
        }
    }
    if !down.contains(&true) {
        return;
    }
    if before
        .iter()
        .zip(last_release)
        .all(|(&was_down, release)| !was_down || release.is_some())
    {
        // No unmatched press has reached egui yet. Drop only those presses,
        // leaving completed gestures (including emulated touch taps) intact.
        let mut index = 0;
        queued.retain(|event| {
            let keep = match *event {
                egui::Event::PointerButton {
                    button,
                    pressed: true,
                    ..
                } => last_release[button as usize].is_some_and(|release| index < release),
                _ => true,
            };
            index += 1;
            keep
        });
        return;
    }

    // Leave no release that could click a pre-blur widget. Reset both egui's
    // button state and the pending sequence, then clear its old hit target.
    ctx.input_mut(|input| input.pointer = Default::default());
    ctx.stop_dragging();
    queued.retain(|event| !matches!(event, egui::Event::PointerButton { .. }));
    // With nothing down this release clears the click target without clicking.
    queued.push(egui::Event::PointerButton {
        pos: egui::Pos2::ZERO,
        button: egui::PointerButton::Primary,
        pressed: false,
        modifiers: egui::Modifiers::NONE,
    });
    queued.push(egui::Event::PointerGone);
}

#[derive(Default)]
struct PointerOwnership {
    presses: HashMap<(DeviceId, WinitMouseButton), PointerOwner>,
    active_touches: HashSet<(DeviceId, u64)>,
}

impl PointerOwnership {
    fn cancel_egui_on_blur(&self, ctx: &egui::Context, queued: &mut Vec<egui::Event>) {
        // A live touch can own egui's emulated primary button. Native phases
        // include events that egui has not processed yet, including touch ends.
        if self.active_touches.is_empty() {
            cancel_egui_pointer_on_blur(ctx, queued);
        }
    }

    fn egui_has_pointer_capture(&self, ctx: &egui::Context, queued: &[egui::Event]) -> bool {
        // Native chrome ownership starts at enqueue, before egui can see the press.
        if self
            .presses
            .values()
            .any(|owner| *owner == PointerOwner::Chrome)
        {
            return true;
        }
        if !ctx.is_using_pointer() {
            return false;
        }
        let (touch_active, mut down) = ctx.input(|input| {
            let down = EGUI_POINTER_BUTTONS.map(|button| input.pointer.button_down(button));
            (input.any_touches(), down)
        });
        if touch_active {
            return true;
        }
        if !down.contains(&true) {
            // Blur already reset the button state; the old click target won't
            // clear until egui processes the cancellation release.
            return !queued.contains(&egui::Event::WindowFocused(false));
        }
        // Capture reflects the last egui pass. Ignore it only if the actual
        // queued input leaves no button down. A native release egui-winit
        // didn't translate (e.g. with no cursor position) can't clear it.
        for event in queued {
            match *event {
                egui::Event::PointerButton {
                    button, pressed, ..
                } => {
                    down[button as usize] = pressed;
                }
                // egui-winit also translates touch to primary button events.
                // A queued mouse release is not proof that a new touch ended.
                egui::Event::Touch {
                    phase: egui::TouchPhase::Start,
                    ..
                } => return true,
                _ => {}
            }
        }
        down.contains(&true)
    }

    /// Decide before enqueue: egui may resolve a batch at a later hover
    /// position. Motion still goes to egui for hover and chrome drags, but
    /// a page press and its release must never enter that batch.
    fn queue_for_egui(&mut self, event: &WindowEvent, page_target: bool) -> bool {
        match *event {
            WindowEvent::MouseInput {
                device_id,
                state,
                button,
            } => {
                let key = (device_id, button);
                match state {
                    ElementState::Pressed => {
                        let owner = if page_target {
                            PointerOwner::Page
                        } else {
                            PointerOwner::Chrome
                        };
                        self.presses.insert(key, owner);
                        owner == PointerOwner::Chrome
                    }
                    ElementState::Released => {
                        self.presses.remove(&key) == Some(PointerOwner::Chrome)
                    }
                }
            }
            WindowEvent::MouseWheel { .. } => !page_target,
            WindowEvent::Touch(touch) => {
                use winit::event::TouchPhase;
                let key = (touch.device_id, touch.id);
                match touch.phase {
                    TouchPhase::Started => {
                        self.active_touches.insert(key);
                    }
                    TouchPhase::Ended | TouchPhase::Cancelled => {
                        self.active_touches.remove(&key);
                    }
                    TouchPhase::Moved => {}
                }
                true
            }
            WindowEvent::Focused(false) => {
                // A release while unfocused may never reach this window.
                self.presses.clear();
                true
            }
            WindowEvent::CursorLeft { .. } => {
                // Forget page presses on exit. Their orphan releases are
                // ignored; a chrome drag may still need its own release.
                self.presses
                    .retain(|_, owner| *owner == PointerOwner::Chrome);
                true
            }
            _ => true,
        }
    }
}

const MAX_EGUI_REPAINT_DELAY: Duration = Duration::from_secs(3600);

fn repaint_deadline(now: Instant, delay: Duration) -> Option<Instant> {
    // egui uses MAX to mean no repaint. Cap actual delays before adding
    // them to an Instant or handing the timeout to the platform event loop.
    if delay == Duration::MAX {
        return None;
    }
    now.checked_add(delay.min(MAX_EGUI_REPAINT_DELAY))
}

fn take_due_repaint(deadline: &mut Option<Instant>, now: Instant) -> bool {
    deadline.take_if(|at| *at <= now).is_some()
}

struct BrowserShellApp {
    window: Option<Arc<Window>>,
    gpu: Option<GpuState>,
    panel_state: TabSidePanelState,
    egui_ctx: egui::Context,
    egui_repaint_at: Option<Instant>,
    tab_client: Arc<OnceLock<Arc<GatedTabClient>>>,
    subagent_req_tx: mpsc::Sender<SubagentRequest>,
    /// Forwarded Take Over viewport input for the Tokio bridge
    /// (issue #56); the bridge sends it via `GatedTabClient`.
    human_input_tx: mpsc::Sender<(ShellToRenderer, HumanInputContext)>,
    /// Latest winit cursor in physical pixels and the scale egui-winit
    /// used to cache that position. Absent when outside the window.
    cursor: Option<(PhysicalPosition<f64>, f32)>,
    pointer_ownership: PointerOwnership,
    /// Last egui viewport rect (min_x, min_y, width, height) and its scale.
    last_viewport_rect: (f32, f32, f32, f32),
    layout_pixels_per_point: f32,
    /// Modifier bits for forwarded keys: shift=1, ctrl=2,
    /// alt=4, meta=8.
    modifiers: u8,
    exiting: Arc<AtomicBool>,
    shutdown_tx: Option<tokio::sync::oneshot::Sender<()>>,
    shm_dir: PathBuf,
    pending_frame: Option<ShmFrameDescriptor>,
    proof_logger: Option<HeadedProofLogger>,
    proof_click_drops_logged: u8,
    surface_present_count: u64,
    /// First renderer frame already logged as proof evidence.
    /// The shell presents an (empty) surface immediately on
    /// window creation, before navigation, so gating frame
    /// evidence on surface_present_count == 0 loses it.
    proof_frame_logged: bool,
    /// Owner-side credentialed fetch + cookie jar (#141,
    /// ADR-0095/0100). Custody lives here in the shell process;
    /// the renderer never links `owner_net`. Navigation routing
    /// through this client is gated on #136/#146; until then the
    /// renderer fetch path stays credential-free.
    owner_fetch: Option<OwnerFetchClient>,
    /// In-memory committed-history capture (ADR-0125 slice 1):
    /// shell-observed `NavigationCommitted` metadata only. No
    /// persistence, binding, respawn, or restore navigation
    /// yet; cleared on window close.
    session_capture: CommittedHistoryCapture,
    _identity_registry: IdentityRegistry,
}

impl BrowserShellApp {
    #[allow(clippy::too_many_arguments)] // shell wiring: each arg is a distinct channel/handle
    fn new(
        tab_client: Arc<OnceLock<Arc<GatedTabClient>>>,
        subagent_req_tx: mpsc::Sender<SubagentRequest>,
        human_input_tx: mpsc::Sender<(ShellToRenderer, HumanInputContext)>,
        exiting: Arc<AtomicBool>,
        shutdown_tx: Option<tokio::sync::oneshot::Sender<()>>,
        shm_dir: PathBuf,
        proof_logger: Option<HeadedProofLogger>,
        identity_registry: IdentityRegistry,
        initial_tab: TabId,
    ) -> Self {
        Self {
            window: None,
            gpu: None,
            panel_state: TabSidePanelState::new(initial_tab),
            egui_ctx: egui::Context::default(),
            egui_repaint_at: None,
            tab_client,
            subagent_req_tx,
            human_input_tx,
            cursor: None,
            pointer_ownership: PointerOwnership::default(),
            last_viewport_rect: (0.0, 0.0, 0.0, 0.0),
            layout_pixels_per_point: 1.0,
            modifiers: 0,
            exiting,
            shutdown_tx,
            shm_dir,
            pending_frame: None,
            proof_logger,
            proof_click_drops_logged: 0,
            surface_present_count: 0,
            proof_frame_logged: false,
            owner_fetch: OwnerFetchClient::new("AiBrowser/0.1 (OwnerShell)").ok(),
            session_capture: CommittedHistoryCapture::new(),
            _identity_registry: identity_registry,
        }
    }

    /// Run one egui pass and return the viewport rect plus the full output.
    /// The side-panel state machine advances here, with or without a GPU.
    fn run_shell_ui(&mut self, raw_input: egui::RawInput) -> (egui::Rect, egui::FullOutput) {
        let mut viewport_rect = egui::Rect::NOTHING;
        let egui_ctx = self.egui_ctx.clone();
        let output = egui_ctx.run(raw_input, |ctx| {
            let layout = ui_layout::build_shell_ui(ctx, &mut self.panel_state);
            for action in layout.actions {
                // StartTask is the one action the panel cannot complete on
                // its own: it needs the background Tokio bridge (live
                // GatedTabClient + ModelRouter). Hand it over there.
                if let PanelUiAction::StartTask { goal, start_url } = &action {
                    // Do not clear a draft or enqueue work before IPC is ready,
                    // including while a startup failure event is in flight.
                    if self.tab_client.get().is_none()
                        || matches!(self.panel_state.phase, PanelPhase::StartupFailed { .. })
                    {
                        continue;
                    }
                    let goal = goal.clone();
                    let start_url = start_url.clone();
                    self.panel_state.handle_ui_action(action);
                    self.start_subagent(goal, start_url);
                    continue;
                }
                self.panel_state.handle_ui_action(action);
            }
            viewport_rect = layout.viewport_rect;
        });
        (viewport_rect, output)
    }

    /// Launch a live `BrowserSubagent` for the goal entered in the side
    /// panel: fresh handoff channel (attached to the panel so Take Over /
    /// Resume / Cancel work), then hand the request to the background
    /// Tokio bridge, which owns the live `Arc<GatedTabClient>` and the
    /// `Arc<ModelRouter>` built by `router_from_env()`. If the bridge is
    /// gone the request is dropped with a log line; the panel stays Idle.
    fn start_subagent(&mut self, goal: String, start_url: Option<String>) {
        // Custody stays owner-side: log presence/count only,
        // never cookie names or values.
        tracing::debug!(
            owner_jar_cookies = self.owner_fetch.as_ref().map_or(0, |c| c.jar().len()),
            "owner-side cookie jar present in shell"
        );
        let (handoff_tx, handoff_rx) = watch::channel(HandoffState::Running);
        self.panel_state.attach_handoff_channel(handoff_tx);
        let req = SubagentRequest {
            goal,
            start_url,
            handoff_rx,
        };
        if self.subagent_req_tx.try_send(req).is_err() {
            tracing::warn!("subagent request channel closed; cannot start task");
        }
    }

    fn log_proof_click_drop(&mut self, reason: &'static str) {
        // Bound synchronous proof-log writes; no pointer coordinates, keys,
        // widget text, or event payloads in rejection diagnostics.
        if let Some(logger) = &self.proof_logger {
            if self.proof_click_drops_logged < 16 {
                self.proof_click_drops_logged += 1;
                logger.event(
                    "human_input_dropped",
                    serde_json::json!({
                        "kind": "click", "reason": reason,
                    }),
                );
            }
        }
    }

    /// Forward one routed viewport input event. `human_input` still gates
    /// agent control and renderer-space bounds; the Tokio bridge sends IPC.
    fn forward_human_input(
        &mut self,
        viewport_rect: (f32, f32, f32, f32),
        input: human_input::ViewportInput,
    ) {
        let is_click = matches!(&input, human_input::ViewportInput::Click { .. });
        let allows_input = self.panel_state.allows_human_viewport_input();
        let Some(msg) =
            human_input::forward_viewport_input(allows_input, false, viewport_rect, input)
        else {
            if is_click {
                self.log_proof_click_drop(if allows_input {
                    "viewport_rejected"
                } else {
                    "panel_control"
                });
            }
            return;
        };
        let context = self.panel_state.human_input_context();
        let proof_fields = match &msg {
            ShellToRenderer::HumanPointerClick { x, y, button } => Some(serde_json::json!({
                "kind": "click",
                "x": x,
                "y": y,
                "button": format!("{button:?}"),
            })),
            ShellToRenderer::HumanKeyInput { key, modifiers } => Some(serde_json::json!({
                "kind": "key",
                // Never record the typed character itself.
                "key_class": if key == "Enter" || key == "Backspace" {
                    key.as_str()
                } else {
                    "character"
                },
                "modifiers": modifiers,
            })),
            ShellToRenderer::HumanScroll {
                x,
                y,
                delta_x,
                delta_y,
            } => Some(serde_json::json!({
                "kind": "scroll",
                "x": x,
                "y": y,
                "delta_x": delta_x,
                "delta_y": delta_y,
            })),
            _ => None,
        };
        if let Err(err) = self.human_input_tx.try_send((msg, context)) {
            tracing::warn!("human input channel closed/full; dropping viewport input");
            if is_click {
                let reason = match err {
                    mpsc::error::TrySendError::Full(_) => "channel_full",
                    mpsc::error::TrySendError::Closed(_) => "channel_closed",
                };
                self.log_proof_click_drop(reason);
            }
        } else if let (Some(logger), Some(fields)) = (&self.proof_logger, proof_fields) {
            logger.event("human_input_forwarded", fields);
        }
    }

    fn queue_egui_event(&mut self, event: &WindowEvent, pixels_per_point: f32) -> bool {
        let (Some(win), Some(gpu)) = (&self.window, self.gpu.as_mut()) else {
            return false;
        };
        // egui-winit caches button positions in points. If DPI or zoom
        // changed while the pointer stood still, refresh the cache first.
        if let WindowEvent::MouseInput { device_id, .. }
        | WindowEvent::MouseWheel { device_id, .. } = event
        {
            if let Some((position, scale)) = self
                .cursor
                .as_mut()
                .filter(|(_, scale)| *scale != pixels_per_point)
            {
                let _ = gpu.egui_state.on_window_event(
                    win,
                    &WindowEvent::CursorMoved {
                        device_id: *device_id,
                        position: *position,
                    },
                );
                *scale = pixels_per_point;
            }
        }
        if matches!(event, WindowEvent::Focused(false)) {
            self.pointer_ownership
                .cancel_egui_on_blur(&self.egui_ctx, &mut gpu.egui_state.egui_input_mut().events);
        }
        let response = gpu.egui_state.on_window_event(win, event);
        // Flush queued egui input even when the page is static.
        if response.repaint {
            win.request_redraw();
        }
        response.consumed
    }

    fn render_frame(&mut self, event_loop: &ActiveEventLoop) {
        let Some(win) = self.window.clone() else {
            return;
        };
        // --- egui input + UI pass (panel state advances even without a GPU) ---
        let (viewport_rect, mut full_output) = if let Some(gpu) = self.gpu.as_mut() {
            let raw_input = gpu.egui_state.take_egui_input(&win);
            self.run_shell_ui(raw_input)
        } else {
            self.run_shell_ui(egui::RawInput::default())
        };
        // This pass services the previous repaint request, even if input or
        // IPC woke us early. Use the root viewport's new delay for the next pass.
        let now = Instant::now();
        self.egui_repaint_at = full_output
            .viewport_output
            .get(&egui::ViewportId::ROOT)
            .and_then(|output| repaint_deadline(now, output.repaint_delay));
        if let Some(gpu) = self.gpu.as_mut() {
            let platform_output = std::mem::take(&mut full_output.platform_output);
            gpu.egui_state.handle_platform_output(&win, platform_output);
        }

        self.last_viewport_rect = (
            viewport_rect.min.x,
            viewport_rect.min.y,
            viewport_rect.width(),
            viewport_rect.height(),
        );
        let pixels_per_point = full_output.pixels_per_point;
        self.layout_pixels_per_point = pixels_per_point;

        let Some(gpu) = self.gpu.as_mut() else {
            return;
        };

        // --- Upload the latest tab frame, if one arrived since last paint. ---
        if let Some(frame) = self.pending_frame.take() {
            if let Err(err) = gpu.upload_frame(&frame) {
                tracing::warn!("tab frame upload failed: {err}");
            }
        }

        // --- Set-of-Mark instances from the live semantic snapshot. ---
        let mut som_instances: Vec<SomBoxInstance> = Vec::new();
        if let Some(client) = self.tab_client.get() {
            let snap = client.live_snapshot_receiver().borrow().clone();
            let boxes: Vec<(AgentNodeId, Rect)> = snap
                .nodes
                .iter()
                .filter(|n| n.interactive)
                .map(|n| (n.id, n.bounds))
                .collect();
            som_instances = build_som_instances(&boxes, snap.viewport.width, snap.viewport.height);
        }
        let som_count = som_instances.len().min(MAX_SOM_INSTANCES) as u32;
        if som_count > 0 {
            gpu.queue.write_buffer(
                &gpu.som_instance_buffer,
                0,
                bytemuck::cast_slice(&som_instances[..som_count as usize]),
            );
        }

        // Use the same DPI × zoom as the egui layout and input routing.
        let (surf_w, surf_h) = (gpu.config.width, gpu.config.height);
        let sx = ((viewport_rect.min.x * pixels_per_point).max(0.0) as u32).min(surf_w);
        let sy = ((viewport_rect.min.y * pixels_per_point).max(0.0) as u32).min(surf_h);
        let sw = ((viewport_rect.width() * pixels_per_point).max(0.0) as u32)
            .min(surf_w.saturating_sub(sx));
        let sh = ((viewport_rect.height() * pixels_per_point).max(0.0) as u32)
            .min(surf_h.saturating_sub(sy));

        // --- Acquire the surface texture (reconfigure on Lost/Outdated). ---
        let surface_texture = match gpu.surface.get_current_texture() {
            Ok(t) => t,
            Err(wgpu::SurfaceError::Lost | wgpu::SurfaceError::Outdated) => {
                gpu.configure();
                win.request_redraw();
                return;
            }
            Err(wgpu::SurfaceError::Timeout) => return,
            Err(wgpu::SurfaceError::OutOfMemory) => {
                tracing::error!("wgpu out of memory; exiting shell");
                event_loop.exit();
                return;
            }
        };

        // --- egui tessellation + texture deltas. ---
        let egui::FullOutput {
            shapes,
            textures_delta,
            ..
        } = full_output;
        let paint_jobs = self.egui_ctx.tessellate(shapes, pixels_per_point);
        for (id, delta) in &textures_delta.set {
            gpu.egui_renderer
                .update_texture(&gpu.device, &gpu.queue, *id, delta);
        }
        for id in &textures_delta.free {
            gpu.egui_renderer.free_texture(id);
        }

        // --- One encoder: Pass 1-2 (viewport + SOM), then Pass 3-4 (egui, Load). ---
        let view = surface_texture
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let screen_descriptor = egui_wgpu::ScreenDescriptor {
            size_in_pixels: [surf_w, surf_h],
            pixels_per_point,
        };
        let mut encoder = gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("shell_frame"),
            });
        let egui_cmd_buffers = gpu.egui_renderer.update_buffers(
            &gpu.device,
            &gpu.queue,
            &mut encoder,
            &paint_jobs,
            &screen_descriptor,
        );
        compositor_pass::encode_viewport_and_som_passes(
            &mut encoder,
            &ViewportRenderArgs {
                target_view: &view,
                tab_texture_bind_group: &gpu.tab_bind_group,
                viewport_pipeline: &gpu.viewport_pipeline,
                som_overlay_pipeline: &gpu.som_pipeline,
                scissor: (sx, sy, sw, sh),
                draw_som_badges: som_count > 0,
                som_instance_buffer: &gpu.som_instance_buffer,
                som_badge_count: som_count,
            },
        );
        {
            let pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("egui_pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Load,
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
            });
            let mut pass = pass.forget_lifetime();
            gpu.egui_renderer
                .render(&mut pass, &paint_jobs, &screen_descriptor);
        }
        gpu.queue.submit(
            egui_cmd_buffers
                .into_iter()
                .chain(std::iter::once(encoder.finish())),
        );
        surface_texture.present();
        self.surface_present_count += 1;
        if self.surface_present_count == 1 {
            if let Some(logger) = &self.proof_logger {
                logger.event(
                    "first_surface_presented",
                    serde_json::json!({
                        "surface_width": surf_w,
                        "surface_height": surf_h,
                        "scale_factor": win.scale_factor(),
                    }),
                );
            }
        }
    }
}

impl BrowserShellApp {
    /// Apply one bridge wake event to shell state. Split from
    /// `user_event` so delivery (e.g. renderer startup failure into
    /// the side panel) is testable without a winit event loop; the
    /// redraw request stays in `user_event`.
    fn handle_wake_event(&mut self, event: ShellWakeEvent) {
        match event {
            ShellWakeEvent::RendererStartupFailed(reason) => {
                self.panel_state.on_startup_failed(reason);
            }
            ShellWakeEvent::SubagentProgress(ev) => self.panel_state.on_progress_event(ev),
            ShellWakeEvent::SubagentCompleted(artifact) => {
                self.panel_state.on_subagent_completed(artifact)
            }
            ShellWakeEvent::ModalRequested(prompt) => self.panel_state.on_modal_prompt(prompt),
            ShellWakeEvent::DomEpochAdvanced { new_epoch, .. } => {
                self.panel_state.on_dom_epoch_advanced(new_epoch);
            }
            ShellWakeEvent::NavigationCommitted {
                tab_id,
                url,
                title,
                epoch,
            } => {
                self.panel_state.on_dom_epoch_advanced(epoch);
                // ADR-0125 slice 1: capture only metadata the
                // shell observed commit. A rejected commit
                // (unsafe URL, oversized title) mutates
                // nothing; log the reason kind only, never
                // the URL/title, which may carry query data.
                let title = title.as_untrusted_str();
                let title = (!title.is_empty()).then(|| title.to_string());
                match self.session_capture.record_committed(tab_id, &url, title) {
                    Ok(revision) => {
                        if let Some(logger) = &self.proof_logger {
                            logger.event(
                                "session_capture_recorded",
                                serde_json::json!({
                                    "revision": revision.get(),
                                    "tab_count": self.session_capture.tab_count(),
                                }),
                            );
                        }
                    }
                    Err(err) => {
                        tracing::warn!(?err, "session capture rejected committed navigation");
                    }
                }
                if let Some(logger) = &self.proof_logger {
                    logger.event(
                        "navigation_committed",
                        serde_json::json!({
                            "url": url,
                            "dom_epoch": epoch.0,
                        }),
                    );
                }
            }
            ShellWakeEvent::FramePresented { frame, .. } => {
                if !self.proof_frame_logged {
                    self.proof_frame_logged = true;
                    if let Some(logger) = &self.proof_logger {
                        logger.event(
                            "renderer_frame_received",
                            serde_json::json!({
                                "frame_width": frame.width,
                                "frame_height": frame.height,
                            }),
                        );
                    }
                }
                self.pending_frame = Some(frame);
            }
            ShellWakeEvent::LayoutPaintEpochAdvanced { .. } => {}
        }
    }
}

impl ApplicationHandler<ShellWakeEvent> for BrowserShellApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_none() {
            let title = if self.proof_logger.is_some() {
                "AI Browser Headed Proof #135 #143"
            } else {
                "AI-Native Rust Browser"
            };
            let attrs = Window::default_attributes()
                .with_title(title)
                .with_inner_size(winit::dpi::LogicalSize::new(1320.0, 840.0));
            let win = Arc::new(event_loop.create_window(attrs).expect("create window"));
            if let Some(logger) = &self.proof_logger {
                let size = win.inner_size();
                logger.event(
                    "window_created",
                    serde_json::json!({
                        "title": title,
                        "inner_width": size.width,
                        "inner_height": size.height,
                        "scale_factor": win.scale_factor(),
                    }),
                );
            }
            match GpuState::new(&win, &self.egui_ctx, self.shm_dir.clone()) {
                Ok(gpu) => {
                    tracing::info!("browser_shell wgpu pipeline initialized");
                    if let Some(logger) = &self.proof_logger {
                        logger.event(
                            "gpu_initialized",
                            serde_json::json!({
                                "adapter_name": gpu.adapter_name,
                                "adapter_backend": gpu.adapter_backend,
                                "adapter_device_type": gpu.adapter_device_type,
                            }),
                        );
                    }
                    self.gpu = Some(gpu);
                }
                Err(err) => {
                    tracing::error!(
                        "wgpu init failed ({err}); shell continues without GPU rendering"
                    );
                    if let Some(logger) = &self.proof_logger {
                        logger.event("gpu_failed", serde_json::json!({ "error": err }));
                    }
                }
            }
            self.window = Some(win);
            if let Some(win) = &self.window {
                win.request_redraw();
            }
        }
    }

    fn user_event(&mut self, _event_loop: &ActiveEventLoop, event: ShellWakeEvent) {
        self.handle_wake_event(event);
        if let Some(win) = &self.window {
            win.request_redraw();
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if take_due_repaint(&mut self.egui_repaint_at, Instant::now()) {
            if let Some(win) = &self.window {
                win.request_redraw();
            }
        }
        // Remove elapsed deadlines when queuing a redraw so we don't spin
        // while waiting for the window system to deliver RedrawRequested.
        event_loop.set_control_flow(
            self.egui_repaint_at
                .map_or(ControlFlow::Wait, ControlFlow::WaitUntil),
        );
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _window_id: WindowId,
        event: WindowEvent,
    ) {
        match event {
            WindowEvent::CloseRequested => {
                // Tell the IPC bridge to shut the tab_renderer down; `main`
                // waits (bounded) for the child to exit before returning,
                // so the child is never orphaned on the normal path.
                self.exiting.store(true, Ordering::SeqCst);
                // ADR-0125: captured history is in-memory only
                // and deleted on close; nothing is persisted.
                let _ = self.session_capture.clear();
                if let Some(logger) = &self.proof_logger {
                    logger.event(
                        "close_requested",
                        serde_json::json!({
                            "surface_present_count": self.surface_present_count,
                        }),
                    );
                }
                if let Some(tx) = self.shutdown_tx.take() {
                    let _ = tx.send(());
                }
                event_loop.exit();
            }
            WindowEvent::Resized(size) => {
                if let Some(gpu) = self.gpu.as_mut() {
                    gpu.resize(size.width, size.height);
                }
                if let Some(win) = &self.window {
                    win.request_redraw();
                }
            }
            WindowEvent::ScaleFactorChanged { .. } => {
                if let Some(win) = self.window.clone() {
                    let size = win.inner_size();
                    if let Some(gpu) = self.gpu.as_mut() {
                        gpu.resize(size.width, size.height);
                    }
                    win.request_redraw();
                }
            }
            WindowEvent::RedrawRequested => {
                self.render_frame(event_loop);
            }
            _ => {
                let input_pixels_per_point = self
                    .window
                    .as_ref()
                    .map_or(1.0, |win| egui_winit::pixels_per_point(&self.egui_ctx, win));
                match &event {
                    WindowEvent::CursorMoved { position, .. } => {
                        self.cursor = Some((*position, input_pixels_per_point));
                    }
                    WindowEvent::CursorLeft { .. } => self.cursor = None,
                    WindowEvent::ModifiersChanged(mods) => {
                        let state = mods.state();
                        self.modifiers = (state.shift_key() as u8)
                            | ((state.control_key() as u8) << 1)
                            | ((state.alt_key() as u8) << 2)
                            | ((state.super_key() as u8) << 3);
                    }
                    _ => {}
                }
                let is_click = matches!(
                    &event,
                    WindowEvent::MouseInput {
                        state: ElementState::Pressed,
                        ..
                    }
                );
                let is_viewport_pointer =
                    is_click || matches!(&event, WindowEvent::MouseWheel { .. });
                let pointer_route = if !is_viewport_pointer {
                    None
                } else if input_pixels_per_point != self.layout_pixels_per_point {
                    // A DPI change can reach winit before the new layout is
                    // available. Never hit-test new-scale input on old geometry.
                    Some(Err("viewport_scale_pending"))
                } else {
                    let cursor_pos = self.cursor.map(|(position, _)| {
                        cursor_in_egui_points(position, self.layout_pixels_per_point)
                    });
                    let owned = matches!(
                        self.panel_state.phase,
                        PanelPhase::WaitingForApproval { .. }
                    ) || self.pointer_ownership.egui_has_pointer_capture(
                        &self.egui_ctx,
                        self.gpu
                            .as_ref()
                            .map_or(&[], |gpu| gpu.egui_state.egui_input().events.as_slice()),
                    ) || cursor_pos.is_some_and(|(x, y)| {
                        self.egui_ctx
                            .layer_id_at(egui::pos2(x, y))
                            .is_some_and(|layer| layer.order != egui::Order::Background)
                    });
                    // SidePanel's resize hit box overlaps the page, and egui
                    // can grab near hits within its interaction radius.
                    let style = self.egui_ctx.style();
                    let interaction = &style.interaction;
                    Some(route_viewport_pointer(
                        cursor_pos,
                        self.last_viewport_rect,
                        interaction.resize_grab_radius_side + interaction.interact_radius,
                        interaction.interact_radius,
                        owned,
                    ))
                };
                if self
                    .pointer_ownership
                    .queue_for_egui(&event, matches!(pointer_route, Some(Ok(_))))
                {
                    let egui_consumed = self.queue_egui_event(&event, input_pixels_per_point);
                    match pointer_route {
                        Some(Err(reason)) if is_click => {
                            self.log_proof_click_drop(reason);
                            return;
                        }
                        // Chrome owns this pointer event regardless of egui's
                        // reported consumption. Keyboard keeps the old rule.
                        Some(_) => return,
                        None if egui_consumed => return,
                        None => {}
                    }
                }
                match event {
                    WindowEvent::MouseInput {
                        state: ElementState::Pressed,
                        button,
                        ..
                    } => {
                        let Some(Ok((x, y))) = pointer_route else {
                            return;
                        };
                        // Preserve click-away from a chrome text field without
                        // letting egui treat the page press as a widget click.
                        let clear_focus = self.egui_ctx.memory_mut(|memory| {
                            if let Some(id) = memory.focused() {
                                memory.surrender_focus(id);
                                true
                            } else {
                                false
                            }
                        });
                        // If human clicks inside the viewport while the subagent is running,
                        // immediately honor Take Over rather than racing synthetic actions.
                        // That click itself never reaches the page (issue #56 guard).
                        let takeover = !self.panel_state.allows_human_viewport_input()
                            && self.panel_state.shows_agent_control_ring();
                        if clear_focus || takeover {
                            if let Some(win) = &self.window {
                                win.request_redraw();
                            }
                        }
                        if takeover {
                            self.panel_state.handle_ui_action(PanelUiAction::TakeOver);
                            self.log_proof_click_drop("takeover_only");
                            return;
                        }
                        let button = match button {
                            WinitMouseButton::Left => MouseButton::Left,
                            WinitMouseButton::Right => MouseButton::Right,
                            WinitMouseButton::Middle => MouseButton::Middle,
                            _ => {
                                self.log_proof_click_drop("unsupported_button");
                                return;
                            }
                        };
                        let (min_x, min_y, _, _) = self.last_viewport_rect;
                        let input = human_input::ViewportInput::Click { x, y, button };
                        self.forward_human_input(
                            (min_x, min_y, RENDERER_VIEWPORT.0, RENDERER_VIEWPORT.1),
                            input,
                        );
                    }
                    WindowEvent::KeyboardInput {
                        event: key_event, ..
                    } if key_event.state == ElementState::Pressed => {
                        use winit::keyboard::{Key, NamedKey};
                        let key = match &key_event.logical_key {
                            Key::Named(NamedKey::Enter) => "Enter".to_string(),
                            Key::Named(NamedKey::Backspace) => "Backspace".to_string(),
                            Key::Character(text) if text.chars().count() == 1 => text.to_string(),
                            _ => return,
                        };
                        let input = human_input::ViewportInput::Key {
                            key,
                            modifiers: self.modifiers,
                        };
                        self.forward_human_input(self.last_viewport_rect, input);
                    }
                    WindowEvent::MouseWheel { delta, .. } => {
                        // winit wheel deltas are positive when
                        // scrolling up; the renderer adds deltas
                        // to its scroll offset (positive = down),
                        // so negate.
                        let (delta_x, delta_y) = match delta {
                            winit::event::MouseScrollDelta::LineDelta(x, y) => {
                                (-x * WHEEL_LINE_PX, -y * WHEEL_LINE_PX)
                            }
                            winit::event::MouseScrollDelta::PixelDelta(pos) => {
                                (-pos.x as f32, -pos.y as f32)
                            }
                        };
                        let (min_x, min_y, _, _) = self.last_viewport_rect;
                        let Some(Ok((x, y))) = pointer_route else {
                            return;
                        };
                        let input = human_input::ViewportInput::Scroll {
                            x,
                            y,
                            delta_x,
                            delta_y,
                        };
                        self.forward_human_input(
                            (min_x, min_y, RENDERER_VIEWPORT.0, RENDERER_VIEWPORT.1),
                            input,
                        );
                    }
                    _ => {}
                }
            }
        }
    }
}

/// Build a `ModelRouter` from the environment. Only the *presence* of a
/// key is ever inspected here — key values are passed straight to the
/// provider constructors and are never printed or logged.
fn router_from_env() -> Arc<ModelRouter> {
    let mut router = ModelRouter::new();
    let cloud_caps = ModelCapabilities {
        max_context_tokens: 128_000,
        supports_tools: true,
        supports_vision: true,
        supports_prompt_cache: false,
        supports_reasoning_effort: true,
        is_local: false,
    };
    if let Ok(key) = std::env::var("OPENAI_API_KEY") {
        if !key.is_empty() {
            let base_url = std::env::var("OPENAI_BASE_URL")
                .unwrap_or_else(|_| "https://api.openai.com/v1".to_string());
            for (tier, model) in [
                (ModelTier::Fast, "gpt-4o-mini"),
                (ModelTier::Reasoning, "gpt-4o"),
                (ModelTier::Vision, "gpt-4o"),
            ] {
                router.register(
                    tier,
                    ModelEndpoint {
                        provider: Arc::new(OpenAiCompatProvider::new(
                            "openai",
                            base_url.clone(),
                            Some(key.clone()),
                            cloud_caps,
                        )),
                        model_id: model.to_string(),
                        max_output_tokens: 4096,
                    },
                );
            }
        }
    }
    if let Ok(key) = std::env::var("ANTHROPIC_API_KEY") {
        if !key.is_empty() {
            for (tier, model) in [
                (ModelTier::Fast, "claude-sonnet-4-20250514"),
                (ModelTier::Reasoning, "claude-sonnet-4-20250514"),
                (ModelTier::Vision, "claude-sonnet-4-20250514"),
            ] {
                router.register(
                    tier,
                    ModelEndpoint {
                        provider: Arc::new(AnthropicProvider::new(
                            "anthropic",
                            "https://api.anthropic.com",
                            key.clone(),
                            cloud_caps,
                        )),
                        model_id: model.to_string(),
                        max_output_tokens: 4096,
                    },
                );
            }
        }
    }
    if let Ok(key) = std::env::var("GEMINI_API_KEY") {
        if !key.is_empty() {
            for (tier, model) in [
                (ModelTier::Fast, "gemini-2.0-flash"),
                (ModelTier::Reasoning, "gemini-2.5-pro"),
                (ModelTier::Vision, "gemini-2.5-pro"),
            ] {
                router.register(
                    tier,
                    ModelEndpoint {
                        provider: Arc::new(GeminiProvider::new("gemini", key.clone(), cloud_caps)),
                        model_id: model.to_string(),
                        max_output_tokens: 4096,
                    },
                );
            }
        }
    }
    if let Ok(base_url) = std::env::var("OLLAMA_BASE_URL") {
        if !base_url.is_empty() {
            let local_caps = ModelCapabilities {
                max_context_tokens: 32_768,
                supports_tools: true,
                supports_vision: false,
                supports_prompt_cache: false,
                supports_reasoning_effort: false,
                is_local: true,
            };
            router.register(
                ModelTier::LocalPrivate,
                ModelEndpoint {
                    provider: Arc::new(OpenAiCompatProvider::new(
                        "ollama", base_url, None, local_caps,
                    )),
                    model_id: "llama3.1".to_string(),
                    max_output_tokens: 4096,
                },
            );
        }
    }
    Arc::new(router)
}

/// One live subagent launch requested from the side panel. Sent from the
/// winit thread to the background Tokio bridge, which owns the runtime the
/// `BrowserSubagent` runs on.
struct SubagentRequest {
    goal: String,
    start_url: Option<String>,
    handoff_rx: watch::Receiver<HandoffState>,
}

/// Background Tokio task: bind an ephemeral loopback listener, spawn the
/// sibling `tab_renderer`, accept its connection, wrap it in a
/// `GatedTabClient`, and forward renderer pushes + modal prompts into the
/// winit event loop. Owns the child process until it exits or a shutdown
/// is requested, then reaps it (Shutdown, 2s grace, then kill).
/// Dispatcher for live side-panel tasks: for each `SubagentRequest` from
/// the winit thread, spawn a `BrowserSubagent` against the live tab client
/// and router. Progress events are forwarded into the winit event loop;
/// the final artifact arrives as `ShellWakeEvent::SubagentCompleted`.
async fn run_subagent_dispatcher(
    client_slot: Arc<OnceLock<Arc<GatedTabClient>>>,
    router: Arc<ModelRouter>,
    proxy: EventLoopProxy<ShellWakeEvent>,
    mut subagent_rx: mpsc::Receiver<SubagentRequest>,
) {
    let mut seq: u64 = 0;
    while let Some(req) = subagent_rx.recv().await {
        seq += 1;
        let Some(client) = client_slot.get().cloned() else {
            tracing::warn!("no live tab client yet; cannot start subagent task");
            continue;
        };
        let task_router = Arc::clone(&router);
        let task_proxy = proxy.clone();
        // Operator record (#138): the start URL came
        // from the user's own GUI panel input, so the
        // shell owner grants its origin separately in
        // the base policy. The task field itself
        // grants nothing (delegation attenuation).
        let mut base_policy = SessionPolicy::default();
        if let Some(start_url) = &req.start_url {
            base_policy.allow_operator_start_origin(start_url);
        }
        let task = BrowserSubagentTask {
            task_id: format!("shell-{seq}"),
            goal: req.goal,
            start_url: req.start_url,
            done_condition: "Goal achieved as described by the user".to_string(),
            allowed_domains: HashSet::new(),
            denied_domains: HashSet::new(),
            profile_isolation: ProfileIsolation::IsolatedEphemeral,
            max_steps: 25,
            timeout_secs: 600,
            record_keyframes: false,
        };
        tokio::spawn(async move {
            let (progress_tx, mut progress_rx) = mpsc::channel::<SubagentProgressEvent>(64);
            let fwd_proxy = task_proxy.clone();
            tokio::spawn(async move {
                while let Some(ev) = progress_rx.recv().await {
                    if fwd_proxy
                        .send_event(ShellWakeEvent::SubagentProgress(ev))
                        .is_err()
                    {
                        break;
                    }
                }
            });
            let mut agent =
                BrowserSubagent::spawn_new(task, base_policy, req.handoff_rx, progress_tx);
            let artifact = agent.run(&*client, &task_router).await;
            let _ = task_proxy.send_event(ShellWakeEvent::SubagentCompleted(artifact));
        });
    }
}

// ADR-0123: explicit --headed-proof mode asks for the
// isolated test-only declaration, but a shipped build
// still emits `required` and remains fail-closed on
// non-Linux. Only the non-shipped test-only feature build
// may declare it, for the loopback fixture inside a
// disposable isolated environment.
fn configure_renderer_command(
    command: &mut tokio::process::Command,
    addr: &str,
    tab_id: TabId,
    shm_dir: &std::path::Path,
    operator_origin: Option<&str>,
    test_only_proof: bool,
) {
    ai_bridge::sandbox::configure_renderer_command_with_isolated_test_only_proof(
        command,
        addr,
        tab_id.0,
        shm_dir,
        operator_origin,
        None,
        test_only_proof,
    );
}

#[allow(clippy::too_many_arguments)] // shell wiring: each arg is a distinct channel/handle
async fn run_ipc_bridge(
    proxy: EventLoopProxy<ShellWakeEvent>,
    tab_id: TabId,
    client_slot: Arc<OnceLock<Arc<GatedTabClient>>>,
    router: Arc<ModelRouter>,
    subagent_rx: mpsc::Receiver<SubagentRequest>,
    mut human_input_rx: mpsc::Receiver<(ShellToRenderer, HumanInputContext)>,
    exiting: Arc<AtomicBool>,
    mut shutdown_rx: tokio::sync::oneshot::Receiver<()>,
    done_tx: std::sync::mpsc::Sender<()>,
    shm_dir: PathBuf,
    proof: Option<(HeadedProofArgs, HeadedProofLogger)>,
    startup_url: Option<String>,
) {
    let report_startup_failure = |reason: String| {
        if let Some(event) = startup_failure_event(&exiting, reason) {
            let _ = proxy.send_event(event);
        }
    };
    let listener = match TcpListener::bind("127.0.0.1:0").await {
        Ok(l) => l,
        Err(err) => {
            tracing::error!("failed to bind IPC listener: {err}");
            report_startup_failure("Could not bind the local renderer IPC listener.".into());
            let _ = done_tx.send(());
            return;
        }
    };
    let addr = match listener.local_addr() {
        Ok(a) => a,
        Err(err) => {
            tracing::error!("IPC listener has no local addr: {err}");
            report_startup_failure("Could not get the local renderer IPC address.".into());
            let _ = done_tx.send(());
            return;
        }
    };
    tracing::info!("browser_shell IPC listener bound on {addr}");

    if exiting.load(Ordering::SeqCst) {
        let _ = done_tx.send(());
        return;
    }

    let renderer_exe = std::env::current_exe().ok().and_then(|p| {
        p.parent()
            .map(|d| d.join(format!("tab_renderer{}", std::env::consts::EXE_SUFFIX)))
    });
    let renderer_exe = match renderer_exe {
        Some(p) if p.exists() => p,
        Some(p) => {
            tracing::error!("tab_renderer binary not found at {}", p.display());
            report_startup_failure(
                "The tab_renderer executable is missing from the installation.".into(),
            );
            let _ = done_tx.send(());
            return;
        }
        None => {
            tracing::error!("cannot locate tab_renderer next to current exe");
            report_startup_failure("Could not locate the tab_renderer executable.".into());
            let _ = done_tx.send(());
            return;
        }
    };

    // Synthetic profile, partial hardening (ADR-0096): GUI browsing is restricted
    // to an operator-declared origin until owner-proxied networking
    // (#141). No declaration, no renderer launch.
    let operator_origin = if let Some((proof_args, _)) = &proof {
        // Headed proof is loopback-only and the operator named
        // the exact fixture URL on the CLI (ADR-0121).
        proof_args.operator_origin()
    } else {
        match std::env::var("AI_BROWSER_ALLOWED_ORIGIN") {
            Ok(origin) if !origin.is_empty() => origin,
            _ => {
                tracing::error!(
                    "AI_BROWSER_ALLOWED_ORIGIN must declare the operator origin; refusing renderer launch"
                );
                report_startup_failure(
                    "Set AI_BROWSER_ALLOWED_ORIGIN to a valid HTTP(S) origin.".into(),
                );
                let _ = done_tx.send(());
                return;
            }
        }
    };
    let mut command = tokio::process::Command::new(&renderer_exe);
    configure_renderer_command(
        &mut command,
        &addr.to_string(),
        tab_id,
        &shm_dir,
        Some(&operator_origin),
        proof.is_some(),
    );
    let mut child = match command.kill_on_drop(true).spawn() {
        Ok(c) => c,
        Err(err) => {
            tracing::error!("failed to spawn tab_renderer: {err}");
            report_startup_failure("Could not launch tab_renderer. See the shell log.".into());
            let _ = done_tx.send(());
            return;
        }
    };

    let log_renderer_exit = |renderer_status: Option<std::process::ExitStatus>| {
        if let Some((_, proof_logger)) = &proof {
            proof_logger.event(
                "renderer_exited",
                serde_json::json!({
                    "success": renderer_status.map(|status| status.success()),
                    "code": renderer_status.and_then(|status| status.code()),
                }),
            );
        }
    };
    let accepted = tokio::select! {
        biased;
        result = listener.accept() => result,
        // Child::wait is cancel-safe: if accept wins, we can wait again below.
        status = child.wait() => {
            tracing::error!(?status, "tab_renderer exited before connecting to IPC");
            let reason = match &status {
                Ok(status) => format!(
                    "tab_renderer exited before connecting ({status}). Check the \
                     AI_BROWSER_ALLOWED_ORIGIN declaration, sandbox requirements, and renderer stderr."
                ),
                Err(_) => "Could not wait for tab_renderer during startup. See the shell log.".into(),
            };
            log_renderer_exit(status.ok());
            report_startup_failure(reason);
            let _ = done_tx.send(());
            return;
        }
        _ = &mut shutdown_rx => {
            // Tokio's kill() waits for the child to exit after signaling it.
            if let Err(err) = child.kill().await {
                tracing::warn!("failed to kill/reap tab_renderer before IPC connect: {err}");
            }
            let _ = done_tx.send(());
            return;
        }
    };
    let (stream, peer) = match accepted {
        Ok(x) => x,
        Err(err) => {
            tracing::error!("IPC accept failed: {err}");
            report_startup_failure("Could not accept the renderer IPC connection.".into());
            let _ = child.kill().await;
            let _ = done_tx.send(());
            return;
        }
    };
    tracing::info!(%peer, "sandboxed tab_renderer connected");

    let (modal_tx, mut modal_rx) = mpsc::channel::<ModalPrompt>(8);
    let (push_tx, mut push_rx) = mpsc::channel::<RendererToShell>(32);

    let forward_proxy = proxy.clone();
    tokio::spawn(async move {
        while let Some(prompt) = modal_rx.recv().await {
            if forward_proxy
                .send_event(ShellWakeEvent::ModalRequested(prompt))
                .is_err()
            {
                break;
            }
        }
    });
    let push_proxy = proxy.clone();
    tokio::spawn(async move {
        while let Some(msg) = push_rx.recv().await {
            let event = match msg {
                RendererToShell::DomEpochAdvanced { new_epoch, .. } => {
                    Some(ShellWakeEvent::DomEpochAdvanced { tab_id, new_epoch })
                }
                RendererToShell::FramePresented { frame, .. } => {
                    Some(ShellWakeEvent::FramePresented { tab_id, frame })
                }
                RendererToShell::LayoutPaintEpochAdvanced { .. } => {
                    Some(ShellWakeEvent::LayoutPaintEpochAdvanced { tab_id })
                }
                RendererToShell::NavigationCommitted {
                    url, title, epoch, ..
                } => Some(ShellWakeEvent::NavigationCommitted {
                    tab_id,
                    url,
                    title,
                    epoch,
                }),
                _ => None,
            };
            if let Some(event) = event {
                if push_proxy.send_event(event).is_err() {
                    break;
                }
            }
        }
    });

    // Point the client at this process's shm dir so vision fallback
    // (capture_som_png_base64) can encode real PNGs from live frames.
    let client = Arc::new(
        GatedTabClient::new(stream, tab_id, modal_tx, Some(push_tx))
            .with_confirmation_approver(ConfirmationApprover::Human)
            .with_shm_dir(shm_dir.clone()),
    );
    let _ = client_slot.set(Arc::clone(&client));

    if let Some((proof_args, proof_logger)) = proof.clone() {
        let proof_client = Arc::clone(&client);
        tokio::spawn(async move {
            proof_logger.event(
                "navigation_started",
                serde_json::json!({ "url": proof_args.url }),
            );
            let mut session = SessionPolicy::default();
            session.allowed_origins.insert(proof_args.operator_origin());
            let mut policy = PolicyEngine::new(session);
            match proof_client.navigate(&mut policy, &proof_args.url).await {
                Ok(envelope) => {
                    // navigate() only returns Ok after the
                    // renderer answered NavigationCommitted
                    // (consumed as the RPC response, never a
                    // push), so log the commit here from the
                    // snapshot envelope identity.
                    proof_logger.event(
                        "navigation_committed",
                        serde_json::json!({
                            "url": envelope.url,
                            "dom_epoch": envelope.epochs().dom.0,
                        }),
                    );
                    proof_logger.event(
                        "navigation_snapshot",
                        serde_json::json!({
                            "dom_epoch": envelope.epochs().dom.0,
                            "layout_epoch": envelope.epochs().layout.0,
                        }),
                    );
                }
                Err(err) => {
                    proof_logger.event("navigation_failed", serde_json::json!({ "error": err }))
                }
            }
        });
    }

    // Normal headed startup URL (`browser_shell <url>`):
    // `main` already proved the URL origin matches the
    // operator-declared AI_BROWSER_ALLOWED_ORIGIN, so this
    // navigation stays inside the renderer's declared
    // network profile. Without it the positional URL was
    // silently ignored and the viewport stayed empty
    // (2026-12-25 real-display test).
    if proof.is_none() {
        if let Some(url) = startup_url {
            let nav_client = Arc::clone(&client);
            let nav_proxy = proxy.clone();
            tokio::spawn(async move {
                // Metadata-only logging (shell redaction
                // policy): the validated origin, never the
                // full URL, which may carry query data.
                let origin = startup_url::origin_of(&url).unwrap_or_default();
                let mut session = SessionPolicy::default();
                session.allowed_origins.insert(origin.clone());
                let mut policy = PolicyEngine::new(session);
                match nav_client.navigate(&mut policy, &url).await {
                    Ok(envelope) => {
                        tracing::info!(
                            origin = %origin,
                            "startup URL navigation committed"
                        );
                        // Route the confirmed commit into the
                        // same capture path as pushed commits,
                        // exactly once (see helper).
                        let event = startup_navigation_committed_event(
                            tab_id,
                            envelope.url.clone(),
                            envelope.title.clone(),
                            envelope.epochs().dom,
                        );
                        let _ = nav_proxy.send_event(event);
                    }
                    Err(_err) => tracing::error!(
                        origin = %origin,
                        "startup URL navigation failed"
                    ),
                }
            });
        }
    }

    // Take Over viewport input (issue #56): forward each
    // message the winit thread approved to the renderer.
    {
        let human_client = Arc::clone(&client);
        let human_proxy = proxy.clone();
        tokio::spawn(async move {
            // GUI human browsing owns policy for page requests.
            // The pump keeps the same-document PeekHistory binding, denies
            // RequireConfirmation, and caps chains (no fetch or modal).
            let mut policy = PolicyEngine::new(SessionPolicy::default());
            while let Some((msg, context)) = human_input_rx.recv().await {
                let pump = human_input::pumps_page_history(&msg);
                let result = match msg {
                    ShellToRenderer::HumanPointerClick { x, y, button } => {
                        human_client
                            .send_human_click_as(context, x, y, button)
                            .await
                    }
                    ShellToRenderer::HumanKeyInput { key, modifiers } => {
                        human_client
                            .send_human_key_as(context, key, modifiers)
                            .await
                    }
                    ShellToRenderer::HumanScroll {
                        x,
                        y,
                        delta_x,
                        delta_y,
                    } => human_client.send_human_scroll(x, y, delta_x, delta_y).await,
                    _ => Ok(()),
                };
                if let Err(err) = result {
                    tracing::warn!("human input forward failed: {err}");
                    continue;
                }
                if !pump {
                    continue;
                }
                // Human sends are fire-and-forget. The snapshot reply is
                // ordered after input processing and the page request push;
                // without this barrier the pump can see an empty queue.
                if let Err(err) = human_client.snapshot(false).await {
                    tracing::warn!("human input synchronization failed: {err}");
                    continue;
                }
                // Each human activation starts its own turn; do not drain
                // a single action budget across the life of the GUI.
                policy.reset_turn_budget();
                match human_client.pump_page_history_traversals(&mut policy).await {
                    Ok(Some(envelope)) => {
                        // The renderer already pushed the frame.
                        let _ = human_proxy.send_event(ShellWakeEvent::DomEpochAdvanced {
                            tab_id,
                            new_epoch: envelope.epochs().dom,
                        });
                    }
                    Ok(None) => {}
                    Err(err) => tracing::warn!("human input history pump failed: {err}"),
                }
            }
        });
    }

    // Live side-panel tasks run on this same Tokio runtime.
    tokio::spawn(run_subagent_dispatcher(
        Arc::clone(&client_slot),
        router,
        proxy.clone(),
        subagent_rx,
    ));

    let renderer_status = tokio::select! {
        status = child.wait() => {
            tracing::info!(?status, "tab_renderer exited");
            status.ok()
        }
        _ = &mut shutdown_rx => {
            let _ = client.shutdown().await;
            match tokio::time::timeout(Duration::from_secs(2), child.wait()).await {
                Ok(status) => {
                    tracing::info!(?status, "tab_renderer exited after Shutdown");
                    status.ok()
                }
                Err(_) => {
                    tracing::warn!("tab_renderer did not exit after Shutdown; killing");
                    let _ = child.kill().await;
                    child.wait().await.ok()
                }
            }
        }
    };
    log_renderer_exit(renderer_status);
    let _ = done_tx.send(());
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt::init();

    // Headless capture (PR #73) parses before any winit/GPU
    // setup so it runs on machines without a display.
    let cli_args: Vec<String> = std::env::args().skip(1).collect();
    match headless::parse_headless_command(&cli_args) {
        Ok(Some(command)) => {
            let runtime = tokio::runtime::Runtime::new()?;
            let result = match command {
                headless::HeadlessCommand::Capture(headless_args) => {
                    runtime.block_on(headless::run_headless(headless_args))
                }
                headless::HeadlessCommand::Benchmark(benchmark_args) => {
                    runtime.block_on(headless::run_benchmark(benchmark_args))
                }
            };
            match result {
                Ok(summary) => {
                    println!("{summary}");
                    return Ok(());
                }
                Err(err) => {
                    eprintln!("headless command failed: {err}");
                    std::process::exit(1);
                }
            }
        }
        Ok(None) => {}
        Err(err) => {
            eprintln!("{err}");
            std::process::exit(2);
        }
    }

    let proof = match headed_proof::parse_headed_proof_args(&cli_args) {
        Ok(Some(args)) => {
            let logger = match HeadedProofLogger::create(&args.evidence_log) {
                Ok(logger) => logger,
                Err(err) => {
                    eprintln!("{err}");
                    std::process::exit(2);
                }
            };
            logger.event(
                "proof_started",
                serde_json::json!({
                    "url": args.url,
                    "os": std::env::consts::OS,
                    "arch": std::env::consts::ARCH,
                    // ADR-0123: evidence must state build and
                    // sandbox mode explicitly; isolated
                    // test-only proof never proves sandbox/S1
                    // confinement, and a shipped non-Linux
                    // build remains fail-closed.
                    "build_kind": if cfg!(feature = "isolated-headed-proof-test-only") {
                        "isolated_headed_proof_test_only"
                    } else {
                        "shipped"
                    },
                    "sandbox_mode": if cfg!(target_os = "linux") {
                        "os_sandbox"
                    } else if cfg!(feature = "isolated-headed-proof-test-only") {
                        "isolated_test_only_no_os_sandbox"
                    } else {
                        "shipped_fail_closed_no_os_sandbox"
                    },
                    "sandbox_isolation_reason": if cfg!(target_os = "linux") {
                        serde_json::Value::Null
                    } else if cfg!(feature = "isolated-headed-proof-test-only") {
                        serde_json::json!(
                            "test-only build inside disposable isolated environment; renderer OS sandbox is Linux-only (ADR-0123)"
                        )
                    } else {
                        serde_json::json!(
                            "shipped renderer is fail-closed on non-Linux in every mode (ADR-0123)"
                        )
                    },
                }),
            );
            Some((args, logger))
        }
        Ok(None) => None,
        Err(err) => {
            eprintln!("{err}");
            std::process::exit(2);
        }
    };

    // Normal headed mode: an optional positional startup
    // URL. Unknown arguments are refused here instead of
    // being silently ignored. A startup URL must match the
    // operator-declared origin (fail-closed, ADR-0096);
    // proof mode already rejected extra arguments above.
    let startup_url = if proof.is_some() {
        None
    } else {
        match startup_url::parse_startup_args(&cli_args) {
            Ok(startup_url::StartupArgs::Help) => {
                println!("{}", startup_url::USAGE);
                return Ok(());
            }
            Ok(startup_url::StartupArgs::Run(url)) => {
                if let Some(url) = &url {
                    let declared = std::env::var("AI_BROWSER_ALLOWED_ORIGIN").ok();
                    if let Err(err) = startup_url::validate_startup_url(url, declared.as_deref()) {
                        eprintln!("{err}");
                        std::process::exit(2);
                    }
                }
                url
            }
            Err(err) => {
                eprintln!("{err}");
                std::process::exit(2);
            }
        }
    };

    let event_loop = EventLoop::<ShellWakeEvent>::with_user_event().build()?;
    let proxy = event_loop.create_proxy();

    // Per-process shared-memory dir, also handed to the tab_renderer child.
    let shm_dir = std::env::temp_dir().join(format!("ai_browser_shm_{}", std::process::id()));
    std::fs::create_dir_all(&shm_dir)?;

    let mut identity_registry = IdentityRegistry::new()
        .ok_or_else(|| "could not initialize shell identity registry".to_string())?;
    let (shell_agent, _) = identity_registry
        .register_agent()
        .ok_or_else(|| "could not register shell identity".to_string())?;
    let shell_session = identity_registry
        .connect(shell_agent)
        .ok_or_else(|| "could not create shell session".to_string())?;
    let initial_tab = identity_registry
        .issue_tab(shell_agent)
        .ok_or_else(|| "could not allocate shell tab".to_string())?;
    if !identity_registry.session_belongs_to(shell_session, shell_agent) {
        return Err("shell identity session validation failed".into());
    }
    let tab_client: Arc<OnceLock<Arc<GatedTabClient>>> = Arc::new(OnceLock::new());
    let exiting = Arc::new(AtomicBool::new(false));
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();

    // Model providers from the environment (no keys are logged here or
    // anywhere else); the router lives on the Tokio bridge thread.
    let router = router_from_env();
    let (subagent_req_tx, subagent_req_rx) = mpsc::channel::<SubagentRequest>(8);
    let (human_input_tx, human_input_rx) =
        mpsc::channel::<(ShellToRenderer, HumanInputContext)>(64);

    {
        let bridge_proxy = proxy.clone();
        let bridge_client = Arc::clone(&tab_client);
        let bridge_router = Arc::clone(&router);
        let bridge_exiting = Arc::clone(&exiting);
        let bridge_shm_dir = shm_dir.clone();
        let bridge_proof = proof.clone();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .expect("tokio runtime");
            rt.block_on(run_ipc_bridge(
                bridge_proxy,
                initial_tab,
                bridge_client,
                bridge_router,
                subagent_req_rx,
                human_input_rx,
                bridge_exiting,
                shutdown_rx,
                done_tx,
                bridge_shm_dir,
                bridge_proof,
                startup_url,
            ));
        });
    }
    let mut app = BrowserShellApp::new(
        tab_client,
        subagent_req_tx,
        human_input_tx,
        exiting,
        Some(shutdown_tx),
        shm_dir,
        proof.as_ref().map(|(_, logger)| logger.clone()),
        identity_registry,
        initial_tab,
    );
    event_loop.run_app(&mut app)?;
    // Best-effort bounded wait for the tab_renderer child to exit cleanly
    // before the process ends, so it is never orphaned on the normal path.
    let bridge_done = done_rx.recv_timeout(Duration::from_secs(3)).is_ok();
    if let Some((_, logger)) = &proof {
        logger.event(
            "proof_finished",
            serde_json::json!({ "bridge_done": bridge_done }),
        );
    }
    Ok(())
}

#[cfg(test)]
mod input_routing_tests {
    use super::{
        cursor_in_egui_points, route_viewport_pointer, DeviceId, ElementState, PhysicalPosition,
        PointerOwnership, TabId, TabSidePanelState, WindowEvent, WinitMouseButton,
    };
    use winit::event::{MouseScrollDelta, TouchPhase};

    const VIEWPORT: (f32, f32, f32, f32) = (10.0, 20.0, 900.0, 800.0);

    fn mouse_button(state: ElementState, button: WinitMouseButton) -> WindowEvent {
        WindowEvent::MouseInput {
            device_id: DeviceId::dummy(),
            state,
            button,
        }
    }

    fn cursor_move(x: f64, y: f64) -> WindowEvent {
        WindowEvent::CursorMoved {
            device_id: DeviceId::dummy(),
            position: PhysicalPosition::new(x, y),
        }
    }

    #[test]
    fn viewport_pointer_geometry_preserves_chrome_ownership() {
        let cursor = Some((240.0, 200.0));
        let route = |pos, owned| route_viewport_pointer(pos, VIEWPORT, 10.0, 5.0, owned);
        assert!(route(cursor, false).is_ok());
        assert_eq!(route(Some((910.0, 200.0)), false), Err("outside_viewport"));
        assert_eq!(route(Some((905.0, 200.0)), false), Err("panel_resize_edge"));
        assert_eq!(route(Some((240.0, 19.0)), false), Err("outside_viewport"));
        assert_eq!(route(cursor, true), Err("egui_pointer_owner"));
        assert_eq!(route(None, false), Err("cursor_unknown"));
        assert_eq!(
            route_viewport_pointer(cursor, (0.0, 0.0, 0.0, 800.0), 10.0, 5.0, false),
            Err("empty_viewport")
        );
    }

    #[test]
    fn queued_batch_cannot_turn_page_press_or_wheel_into_chrome_input() {
        use ElementState::{Pressed, Released};
        use WinitMouseButton::Left;
        let wheel = || WindowEvent::MouseWheel {
            device_id: DeviceId::dummy(),
            delta: MouseScrollDelta::LineDelta(0.0, -1.0),
            phase: TouchPhase::Moved,
        };
        let batch = [
            // Press 6pt below Resume; move 4pt toward it before releasing.
            (cursor_move(880.0, 26.0), true),
            (mouse_button(Pressed, Left), false),
            (cursor_move(880.0, 22.0), true),
            (mouse_button(Released, Left), false),
            // Wheel 15pt left of the panel; move onto the panel in this batch.
            (cursor_move(895.0, 200.0), true),
            (wheel(), false),
            (cursor_move(920.0, 200.0), true),
            (wheel(), true),
            // Chrome press and release still go to egui when crossing back.
            (mouse_button(Pressed, Left), true),
            (cursor_move(880.0, 26.0), true),
            (mouse_button(Released, Left), true),
        ];
        let mut ownership = PointerOwnership::default();
        let mut cursor = None;
        for (event, expect_egui) in batch {
            if let WindowEvent::CursorMoved { position, .. } = event {
                cursor = Some(cursor_in_egui_points(position, 1.0));
            }
            let page_target = route_viewport_pointer(cursor, VIEWPORT, 10.0, 5.0, false).is_ok();
            assert_eq!(
                ownership.queue_for_egui(&event, page_target),
                expect_egui,
                "{event:?}"
            );
        }
        assert!(ownership.presses.is_empty());
    }

    #[test]
    fn cursor_exit_drops_page_capture_but_keeps_chrome_release() {
        use ElementState::{Pressed, Released};
        use WinitMouseButton::{Left, Right};
        let mut ownership = PointerOwnership::default();
        assert!(!ownership.queue_for_egui(&mouse_button(Pressed, Left), true));
        assert!(ownership.queue_for_egui(&mouse_button(Pressed, Right), false));
        assert!(ownership.queue_for_egui(
            &WindowEvent::CursorLeft {
                device_id: DeviceId::dummy()
            },
            false
        ));
        assert_eq!(ownership.presses.len(), 1);
        // Re-enter over chrome before releasing the page-owned button.
        assert!(!ownership.queue_for_egui(&mouse_button(Released, Left), false));
        assert!(ownership.queue_for_egui(&mouse_button(Released, Right), false));
        assert!(ownership.presses.is_empty());
        assert!(ownership.queue_for_egui(&mouse_button(Pressed, Left), false));
        assert!(ownership.queue_for_egui(&mouse_button(Released, Left), false));
    }

    #[test]
    fn handoff_strip_near_hits_stay_in_shell_but_page_points_still_map() {
        let route = |y, min_y| {
            route_viewport_pointer(
                Some((460.0, y)),
                (10.0, min_y, 900.0, 760.0),
                10.0,
                5.0,
                false,
            )
        };
        // egui can activate Resume Agent from just below the visible strip.
        assert_eq!(route(23.0, 20.0), Err("handoff_strip_edge"));
        assert_eq!(route(25.0, 20.0), Err("handoff_strip_edge"));
        assert_eq!(route(26.0, 20.0), Ok((470.0, 26.0)));
        // Idle has no strip; no dead band at the top of its page.
        assert_eq!(route(3.0, 0.0), Ok((470.0, 3.0)));
    }

    #[test]
    fn zoomed_egui_layout_routes_physical_panel_and_page_points() {
        let ctx = egui::Context::default();
        let mut input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(880.0, 560.0),
            )),
            ..Default::default()
        };
        input
            .viewports
            .get_mut(&egui::ViewportId::ROOT)
            .unwrap()
            .native_pixels_per_point = Some(1.5);
        let _ = ctx.run(input.clone(), |_| {});
        ctx.set_zoom_factor(0.8);
        let mut panel = TabSidePanelState::new(TabId(1));
        let mut viewport = egui::Rect::NOTHING;
        let output = ctx.run(input, |ctx| {
            viewport = super::ui_layout::build_shell_ui(ctx, &mut panel).viewport_rect;
        });
        let scale = output.pixels_per_point;
        assert!((scale - 1.2).abs() < f32::EPSILON); // 1.5 DPI × 0.8 zoom
        let (min_x, min_y, w, h) = (
            viewport.min.x,
            viewport.min.y,
            viewport.width(),
            viewport.height(),
        );
        let route = |x, y| {
            route_viewport_pointer(
                Some(cursor_in_egui_points(PhysicalPosition::new(x, y), scale)),
                (min_x, min_y, w, h),
                10.0,
                5.0,
                false,
            )
        };
        // Forty physical pixels into the panel. Using native DPI alone
        // would put this pointer well inside the page.
        assert_eq!(
            route(f64::from((viewport.max.x + 40.0) * scale), 200.0),
            Err("outside_viewport")
        );
        let midpoint = viewport.center().to_vec2() * scale;
        let (x, y) = route(f64::from(midpoint.x), f64::from(midpoint.y)).unwrap();
        assert!((x - 460.0).abs() < 0.001, "renderer x={x}");
        assert!((y - 380.0).abs() < 0.001, "renderer y={y}");
    }
}

#[cfg(test)]
mod repaint_deadline_tests {
    use super::{repaint_deadline, take_due_repaint, Duration, Instant, MAX_EGUI_REPAINT_DELAY};

    #[test]
    fn timed_repaint_waits_until_deadline_and_fires_once() {
        let now = Instant::now();
        let delay = Duration::from_millis(50);
        let mut deadline = repaint_deadline(now, delay);
        assert!(!take_due_repaint(&mut deadline, now));
        assert_eq!(deadline, Some(now + delay));
        assert!(take_due_repaint(&mut deadline, now + delay));
        assert_eq!(deadline, None);
        assert!(!take_due_repaint(&mut deadline, now + delay));
    }

    #[test]
    fn zero_and_overdue_repaints_are_immediate() {
        let now = Instant::now();
        let mut immediate = repaint_deadline(now, Duration::ZERO);
        assert!(take_due_repaint(&mut immediate, now));
        let mut overdue = repaint_deadline(now, Duration::from_millis(1));
        assert!(take_due_repaint(
            &mut overdue,
            now + Duration::from_millis(2)
        ));
    }

    #[test]
    fn idle_delay_never_wakes_and_large_finite_delay_is_capped() {
        let now = Instant::now();
        assert_eq!(repaint_deadline(now, Duration::MAX), None);
        let large_delay = Duration::MAX - Duration::from_secs(1);
        assert_eq!(
            repaint_deadline(now, large_delay),
            Some(now + MAX_EGUI_REPAINT_DELAY)
        );
    }
}

#[cfg(test)]
mod queued_capture_tests {
    use super::{
        route_viewport_pointer, DeviceId, ElementState, PhysicalPosition, PointerOwnership,
        WindowEvent, WinitMouseButton,
    };
    use winit::event::{MouseScrollDelta, TouchPhase};

    #[test]
    fn page_input_resumes_after_last_chrome_release_without_an_egui_pass() {
        let chrome = egui::pos2(40.0, 40.0);
        let page = egui::pos2(200.0, 100.0);
        let widget = egui::Rect::from_min_size(egui::pos2(20.0, 20.0), egui::vec2(80.0, 80.0));
        let button_event = |button, state| WindowEvent::MouseInput {
            device_id: DeviceId::dummy(),
            state,
            button,
        };
        let egui_button = |pos, button, pressed| egui::Event::PointerButton {
            pos,
            button,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        let buttons = [
            (WinitMouseButton::Left, egui::PointerButton::Primary),
            (WinitMouseButton::Right, egui::PointerButton::Secondary),
        ];
        for held in [&buttons[..1], &buttons[..]] {
            let ctx = egui::Context::default();
            let mut ownership = PointerOwnership::default();
            let run = |events| {
                let _ = ctx.run(
                    egui::RawInput {
                        events,
                        ..Default::default()
                    },
                    |ctx| {
                        egui::CentralPanel::default().show(ctx, |ui| {
                            ui.allocate_rect(widget, egui::Sense::drag());
                        });
                    },
                );
            };
            run(vec![egui::Event::PointerMoved(chrome)]);
            let mut queued = Vec::new();
            for &(native, button) in held {
                assert!(
                    ownership.queue_for_egui(&button_event(native, ElementState::Pressed), false)
                );
                queued.push(egui_button(chrome, button, true));
            }
            run(std::mem::take(&mut queued));
            assert!(ctx.dragged_id().is_some());
            assert!(ctx.is_using_pointer());

            let route = |ownership: &PointerOwnership, queued: &[egui::Event]| {
                route_viewport_pointer(
                    Some((page.x, page.y)),
                    (100.0, 0.0, 500.0, 500.0),
                    10.0,
                    5.0,
                    ownership.egui_has_pointer_capture(&ctx, queued),
                )
            };
            queued.push(egui::Event::PointerMoved(page));
            for &(native, button) in held {
                assert_eq!(route(&ownership, &queued), Err("egui_pointer_owner"));
                assert!(
                    ownership.queue_for_egui(&button_event(native, ElementState::Released), false)
                );
                // The ownership map alone is not evidence that egui got a release.
                assert_eq!(route(&ownership, &queued), Err("egui_pointer_owner"));
                queued.push(egui_button(page, button, false));
            }

            // egui still reports capture, but the pending releases end it.
            // Both new page inputs must stay out of egui's pending batch.
            assert!(ctx.is_using_pointer());
            assert!(route(&ownership, &queued).is_ok());
            assert!(!ownership.queue_for_egui(
                &button_event(WinitMouseButton::Left, ElementState::Pressed),
                route(&ownership, &queued).is_ok(),
            ));
            let wheel = WindowEvent::MouseWheel {
                device_id: DeviceId::dummy(),
                delta: MouseScrollDelta::LineDelta(0.0, -1.0),
                phase: TouchPhase::Moved,
            };
            assert!(route(&ownership, &queued).is_ok());
            assert!(!ownership.queue_for_egui(&wheel, route(&ownership, &queued).is_ok()));
            run(queued);
            assert!(!ctx.is_using_pointer());
        }
    }

    #[test]
    fn pending_chrome_press_blocks_page_wheel_until_release_without_an_egui_pass() {
        let ctx = egui::Context::default();
        let _ = ctx.run(egui::RawInput::default(), |_| {});
        let mut ownership = PointerOwnership::default();
        let mut queued = Vec::new();
        let resize_edge = egui::pos2(495.0, 100.0);
        let page = egui::pos2(200.0, 100.0);
        let route = |pos: egui::Pos2, ownership: &PointerOwnership, queued: &[egui::Event]| {
            route_viewport_pointer(
                Some((pos.x, pos.y)),
                (0.0, 0.0, 500.0, 500.0),
                10.0,
                5.0,
                ownership.egui_has_pointer_capture(&ctx, queued),
            )
        };
        let mouse_input = |state| WindowEvent::MouseInput {
            device_id: DeviceId::dummy(),
            state,
            button: WinitMouseButton::Left,
        };
        let pointer_button = |pos, pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        let wheel = WindowEvent::MouseWheel {
            device_id: DeviceId::dummy(),
            delta: MouseScrollDelta::LineDelta(0.0, -1.0),
            phase: TouchPhase::Moved,
        };

        let press_route = route(resize_edge, &ownership, &queued);
        assert_eq!(press_route, Err("panel_resize_edge"));
        assert!(ownership.queue_for_egui(&mouse_input(ElementState::Pressed), press_route.is_ok()));
        queued.push(pointer_button(resize_edge, true));
        assert!(ownership.queue_for_egui(
            &WindowEvent::CursorLeft {
                device_id: DeviceId::dummy(),
            },
            false,
        ));
        queued.push(egui::Event::PointerGone);
        queued.push(egui::Event::PointerMoved(page));
        assert!(!ctx.is_using_pointer());
        let held_route = route(page, &ownership, &queued);
        assert_eq!(held_route, Err("egui_pointer_owner"));
        assert!(ownership.queue_for_egui(&wheel, held_route.is_ok()));

        assert!(ownership.queue_for_egui(&mouse_input(ElementState::Released), false));
        queued.push(pointer_button(page, false));
        let released_route = route(page, &ownership, &queued);
        assert!(released_route.is_ok());
        assert!(!ownership.queue_for_egui(&wheel, released_route.is_ok()));
    }

    #[test]
    fn focus_loss_cancels_chrome_and_page_without_button_releases() {
        let chrome = egui::pos2(40.0, 40.0);
        let page = egui::pos2(200.0, 100.0);
        let press = |button, state| WindowEvent::MouseInput {
            device_id: DeviceId::dummy(),
            state,
            button,
        };
        for (processed, drag) in [(false, false), (true, false), (true, true)] {
            let ctx = egui::Context::default();
            let sense = if drag {
                egui::Sense::drag()
            } else {
                egui::Sense::click()
            };
            let mut ownership = PointerOwnership::default();
            let run = |events| {
                let mut clicked = false;
                let _ = ctx.run(
                    egui::RawInput {
                        events,
                        ..Default::default()
                    },
                    |ctx| {
                        egui::CentralPanel::default().show(ctx, |ui| {
                            let rect = egui::Rect::from_center_size(chrome, egui::vec2(40.0, 40.0));
                            clicked |= ui.allocate_rect(rect, sense).clicked();
                        });
                    },
                );
                clicked
            };
            assert!(!run(vec![egui::Event::PointerMoved(chrome)]));
            assert!(!ownership
                .queue_for_egui(&press(WinitMouseButton::Right, ElementState::Pressed), true,));
            assert!(ownership
                .queue_for_egui(&press(WinitMouseButton::Left, ElementState::Pressed), false,));
            let mut queued = vec![egui::Event::PointerButton {
                pos: chrome,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            }];
            if processed {
                assert!(!run(std::mem::take(&mut queued)));
                assert!(ctx.is_using_pointer());
                assert_eq!(ctx.dragged_id().is_some(), drag);
            }
            assert!(ownership.egui_has_pointer_capture(&ctx, &queued));

            assert!(ownership.queue_for_egui(&WindowEvent::Focused(false), false));
            ownership.cancel_egui_on_blur(&ctx, &mut queued);
            queued.push(egui::Event::WindowFocused(false));
            assert!(ownership.queue_for_egui(&WindowEvent::Focused(true), false));
            queued.push(egui::Event::WindowFocused(true));
            queued.push(egui::Event::PointerMoved(page));

            assert!(ownership.presses.is_empty());
            let page_route = |queued: &[egui::Event]| {
                route_viewport_pointer(
                    Some((page.x, page.y)),
                    (100.0, 0.0, 500.0, 500.0),
                    10.0,
                    5.0,
                    ownership.egui_has_pointer_capture(&ctx, queued),
                )
            };
            assert!(page_route(&queued).is_ok());
            assert!(!run(queued)); // Cancellation must not activate the chrome widget.
            assert!(ctx.dragged_id().is_none());
            assert!(page_route(&[]).is_ok());
            assert!(!ctx.input(|input| input.pointer.any_down()));
            for button in [WinitMouseButton::Left, WinitMouseButton::Right] {
                assert!(!ownership.queue_for_egui(&press(button, ElementState::Released), false));
            }
        }
    }

    #[test]
    fn blur_distinguishes_completed_touch_from_active_touch_in_mixed_input() {
        use egui::PointerButton::{Primary, Secondary};
        let chrome = egui::pos2(40.0, 40.0);
        let device = DeviceId::dummy();
        let pointer = |button, pressed| egui::Event::PointerButton {
            pos: chrome,
            button,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        // Exercise a tap in one batch, an End after a processed Start,
        // a processed mouse press, and a still-active second contact.
        for (process_start, process_mouse, another_active) in [
            (false, false, false),
            (true, false, false),
            (false, true, false),
            (false, false, true),
        ] {
            let ctx = egui::Context::default();
            let run = |events| {
                let _ = ctx.run(
                    egui::RawInput {
                        events,
                        ..Default::default()
                    },
                    |ctx| {
                        egui::CentralPanel::default().show(ctx, |ui| {
                            let rect = egui::Rect::from_center_size(chrome, egui::vec2(40.0, 40.0));
                            ui.allocate_rect(rect, egui::Sense::click());
                        });
                    },
                );
            };
            let mut ownership = PointerOwnership::default();
            let mut queued = vec![egui::Event::PointerMoved(chrome)];
            let touch = |ownership: &mut PointerOwnership, id, phase, egui_phase| {
                assert!(ownership.queue_for_egui(
                    &WindowEvent::Touch(winit::event::Touch {
                        device_id: device,
                        phase,
                        location: PhysicalPosition::new(f64::from(chrome.x), f64::from(chrome.y)),
                        force: None,
                        id,
                    }),
                    false
                ));
                egui::Event::Touch {
                    device_id: egui::TouchDeviceId(0),
                    id: egui::TouchId(id),
                    phase: egui_phase,
                    pos: chrome,
                    force: None,
                }
            };
            run(queued.clone());
            queued.push(touch(
                &mut ownership,
                1,
                TouchPhase::Started,
                egui::TouchPhase::Start,
            ));
            queued.push(pointer(Primary, true));
            if process_start {
                run(std::mem::take(&mut queued));
                assert!(ctx.input(|input| input.any_touches()));
            }
            if another_active {
                queued.push(touch(
                    &mut ownership,
                    2,
                    TouchPhase::Started,
                    egui::TouchPhase::Start,
                ));
            }
            queued.push(touch(
                &mut ownership,
                1,
                TouchPhase::Ended,
                egui::TouchPhase::End,
            ));
            queued.push(pointer(Primary, false));
            queued.push(egui::Event::PointerGone);
            let complete_touch_batch = queued.clone();
            queued.push(egui::Event::PointerMoved(chrome));
            assert!(ownership.queue_for_egui(
                &WindowEvent::MouseInput {
                    device_id: device,
                    state: ElementState::Pressed,
                    button: WinitMouseButton::Right,
                },
                false
            ));
            queued.push(pointer(Secondary, true));
            if process_mouse {
                run(std::mem::take(&mut queued));
                assert!(ctx.input(|input| input.pointer.secondary_down()));
                assert!(ctx.is_using_pointer());
            }

            assert!(ownership.queue_for_egui(&WindowEvent::Focused(false), false));
            ownership.cancel_egui_on_blur(&ctx, &mut queued);
            if !process_mouse {
                assert_eq!(
                    queued.get(..complete_touch_batch.len()),
                    Some(complete_touch_batch.as_slice())
                );
            }
            assert_eq!(queued.contains(&pointer(Secondary, true)), another_active);
            assert!(ownership.presses.is_empty());
            if !another_active {
                queued.extend([
                    egui::Event::WindowFocused(false),
                    egui::Event::WindowFocused(true),
                ]);
                run(queued);
                assert!(!ctx.input(|input| input.pointer.any_down() || input.any_touches()));
                assert!(!ownership.egui_has_pointer_capture(&ctx, &[]));
            }
        }
    }
}

#[cfg(test)]
mod startup_failure_delivery_tests {
    use super::{
        mpsc, startup_failure_event, startup_navigation_committed_event, Arc, AtomicBool,
        BrowserShellApp, DomEpoch, OnceLock, PanelPhase, PathBuf, ShellWakeEvent, TaintedText,
    };

    fn shell_app(exiting: Arc<AtomicBool>) -> BrowserShellApp {
        let (subagent_req_tx, _subagent_req_rx) = mpsc::channel(1);
        let (human_input_tx, _human_input_rx) = mpsc::channel(1);
        let mut identity_registry = super::IdentityRegistry::new().expect("identity registry");
        let (agent, _) = identity_registry.register_agent().expect("agent");
        let _earlier_tab = identity_registry.issue_tab(agent).expect("earlier tab");
        let initial_tab = identity_registry.issue_tab(agent).expect("tab");
        BrowserShellApp::new(
            Arc::new(OnceLock::new()),
            subagent_req_tx,
            human_input_tx,
            exiting,
            None,
            PathBuf::from("startup-failure-delivery-test-shm"),
            None,
            identity_registry,
            initial_tab,
        )
    }

    #[test]
    fn bridge_startup_failure_event_delivers_reason_unless_exiting() {
        let exiting = AtomicBool::new(false);
        let event = startup_failure_event(&exiting, "Could not launch tab_renderer.".into());
        assert!(matches!(
            event,
            Some(ShellWakeEvent::RendererStartupFailed(reason))
                if reason == "Could not launch tab_renderer."
        ));

        // A failure racing shutdown is suppressed: no event reaches
        // the panel after the user closed the window.
        let exiting = AtomicBool::new(true);
        assert!(startup_failure_event(&exiting, "late failure".into()).is_none());
    }

    #[test]
    fn wake_event_delivery_moves_panel_to_startup_failed_and_keeps_draft() {
        let exiting = Arc::new(AtomicBool::new(false));
        let mut app = shell_app(exiting.clone());
        app.panel_state.goal_input = "Read the fixture".into();
        app.panel_state.url_input = "http://127.0.0.1:41000/".into();
        assert!(app.panel_state.allows_human_viewport_input());

        // The exact event the IPC bridge constructs, delivered through
        // the same handler `user_event` dispatches to.
        let event = startup_failure_event(
            &exiting,
            "The tab_renderer executable is missing from the installation.".into(),
        )
        .expect("not exiting, so the bridge must produce a wake event");
        app.handle_wake_event(event);

        assert!(matches!(
            &app.panel_state.phase,
            PanelPhase::StartupFailed { reason }
                if reason == "The tab_renderer executable is missing from the installation."
        ));
        assert_eq!(app.panel_state.goal_input, "Read the fixture");
        assert_eq!(app.panel_state.url_input, "http://127.0.0.1:41000/");
        assert!(!app.panel_state.allows_human_viewport_input());
        assert!(!app.panel_state.shows_agent_control_ring());
    }
    #[test]
    fn startup_navigation_commit_is_captured_exactly_once() {
        // Regression (Dot #239 R1 P2): RPC navigate consumes
        // NavigationCommitted as its response, so the bridge
        // must re-deliver the confirmed startup commit to
        // the capture handler itself — once.
        let mut app = shell_app(Arc::new(AtomicBool::new(false)));
        let allocated_tab_id = app.panel_state.tab_id;
        assert_ne!(allocated_tab_id, super::TabId(1));

        let mut command = tokio::process::Command::new("tab_renderer");
        super::configure_renderer_command(
            &mut command,
            "127.0.0.1:8765",
            allocated_tab_id,
            std::path::Path::new("fixture-shm"),
            Some("http://127.0.0.1:8765"),
            true,
        );
        let configured_tab_id: u64 = command
            .as_std()
            .get_envs()
            .find_map(|(key, value)| {
                (key == "AI_BROWSER_TAB_ID")
                    .then(|| {
                        value
                            .and_then(|value| value.to_str())
                            .and_then(|v| v.parse().ok())
                    })
                    .flatten()
            })
            .expect("renderer command must configure its tab ID");
        assert_eq!(configured_tab_id, allocated_tab_id.0);

        assert_eq!(app.session_capture.tab_count(), 0);
        app.handle_wake_event(startup_navigation_committed_event(
            allocated_tab_id,
            "http://127.0.0.1:8765/".to_string(),
            TaintedText::from_untrusted("Fixture".to_string()),
            DomEpoch(1),
        ));
        assert_eq!(app.session_capture.tab_count(), 1);
        assert_eq!(
            app.session_capture.captured_source_tabs(),
            vec![allocated_tab_id]
        );
    }
}
