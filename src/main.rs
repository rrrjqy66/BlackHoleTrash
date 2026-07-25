// Black Hole Trash - a compact gravitational Recycle Bin for Windows.
// Desktop captured via Windows.Graphics.Capture; our own window is excluded
// from capture so we don't feed back into ourselves. Falls back to a test
// pattern until the first frame.
//
// GUI subsystem in release: no console window. Debug builds keep the console
// so capture/overlay/gpu diagnostics are visible - build with plain
// `cargo build` and run the target/debug exe to troubleshoot.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::sync::{Arc, Mutex};
use winit::{
    dpi::{PhysicalPosition, PhysicalSize},
    event::{ElementState, Event, KeyEvent, WindowEvent},
    event_loop::{ControlFlow, EventLoop, EventLoopWindowTarget},
    keyboard::{Key, NamedKey},
    window::{Window, WindowBuilder, WindowLevel},
};

mod platform;

#[cfg(windows)]
#[path = "capture_windows.rs"]
mod capture;
#[cfg(target_os = "macos")]
#[path = "capture_macos.rs"]
mod capture;
#[cfg(windows)]
mod gpu_share;
#[cfg(windows)]
mod screenshot_fix;

/// Number of shared GPU textures in the zero-copy ring (Windows).
pub const GPU_BUFFERS: usize = 3;
#[cfg(windows)]
pub const CURSOR_TRAIL_SAMPLES: usize = platform::windows::TRAIL_SAMPLES;
#[cfg(not(windows))]
pub const CURSOR_TRAIL_SAMPLES: usize = 16;

// Platform-neutral shared frame state, filled by the capture thread and read
// by the render loop. Two delivery modes: CPU (data holds the frame bytes)
// and, on Windows, zero-copy GPU (gpu_index names a shared texture instead).
#[derive(Default)]
pub struct SharedFrame {
    pub data: Vec<u8>, // BGRA8, width*height*4, tightly packed (CPU mode)
    pub width: u32,
    pub height: u32,
    pub version: u64,
    /// Some(i): the newest frame lives in shared GPU texture i, not in data
    pub gpu_index: Option<usize>,
    /// NT handles for the shared textures, set by the render side once ready
    pub gpu_handles: Option<[isize; GPU_BUFFERS]>,
    pub gpu_size: (u32, u32),
    /// either side sets this on failure -> both stay on the CPU path
    pub gpu_disabled: bool,
    /// which monitor to capture (0-based); the capture thread restarts its
    /// session when this changes
    pub monitor_index: usize,
    /// bumped by the capture thread on every session (re)start so the render
    /// side knows to renegotiate GPU sharing
    pub epoch: u64,
}
pub type Shared = Arc<Mutex<SharedFrame>>;

#[repr(C)]
#[derive(Copy, Clone, bytemuck::Pod, bytemuck::Zeroable)]
pub struct Uniforms {
    pub resolution: [f32; 2],
    pub time: f32,
    pub has_desktop: f32,
    pub look: [f32; 14], // temp incl roll inner outer opac dopp beam gain contr wind speed expo star
    pub hole_radius: f32,
    pub center: [f32; 2], // hole centre in uv, computed on the CPU
    pub spin: f32,        // Kerr spin 0..0.99; 0 = Schwarzschild fast path
    pub _pad: [f32; 2],
    pub cursor: [f32; 4],        // pane-local x/y, strength, absorption
    pub cursor_motion: [f32; 4], // pane-local velocity x/y, active, unused
    pub cursor_trail: [[f32; 4]; CURSOR_TRAIL_SAMPLES], // x/y, age, valid
}

const MIN_TRASH_SIZE: f32 = 0.011;
const DEFAULT_SIZE: f32 = MIN_TRASH_SIZE;
const DEFAULT_FPS: u32 = 30;
const GROWTH_DURATION_SEC: f32 = 0.4;
const DEFAULT_DRIFT_SPEED: f32 = 1.0;
const DEFAULT_DRIFT_X: f32 = 0.20;
const DEFAULT_DRIFT_Y: f32 = 0.14;
const PRESET_FADE_SEC: f32 = 1.0; // crossfade time when switching looks
#[cfg(windows)]
const OCCLUSION_RADIUS_MULTIPLIER: f64 = 7.5;
#[cfg(windows)]
const OCCLUSION_CHECK_INTERVAL: std::time::Duration = std::time::Duration::from_millis(100);

#[derive(Clone, Copy, Debug, PartialEq)]
struct SizeTier {
    label: &'static str,
    threshold: usize,
    multiplier: f32,
}

const SIZE_TIERS: [SizeTier; 6] = [
    SizeTier {
        label: "图标大小（1.00 倍）",
        threshold: 0,
        multiplier: 1.0,
    },
    SizeTier {
        label: "吞噬 1 个（1.25 倍）",
        threshold: 1,
        multiplier: 1.25,
    },
    SizeTier {
        label: "吞噬 3 个（1.50 倍）",
        threshold: 3,
        multiplier: 1.5,
    },
    SizeTier {
        label: "吞噬 5 个（1.75 倍）",
        threshold: 5,
        multiplier: 1.75,
    },
    SizeTier {
        label: "吞噬 10 个（2.00 倍）",
        threshold: 10,
        multiplier: 2.0,
    },
    SizeTier {
        label: "吞噬 20 个（4.00 倍）",
        threshold: 20,
        multiplier: 4.0,
    },
];

fn size_level_for_total(total: usize) -> usize {
    match total {
        0 => 0,
        1..=2 => 1,
        3..=4 => 2,
        5..=9 => 3,
        10..=19 => 4,
        _ => 5,
    }
}

fn size_radius(level: usize) -> f32 {
    MIN_TRASH_SIZE * SIZE_TIERS[level.min(SIZE_TIERS.len() - 1)].multiplier
}

fn nearest_size_level(radius: f32) -> usize {
    SIZE_TIERS
        .iter()
        .enumerate()
        .min_by(|(left, _), (right, _)| {
            (size_radius(*left) - radius)
                .abs()
                .total_cmp(&(size_radius(*right) - radius).abs())
        })
        .map(|(level, _)| level)
        .unwrap_or(0)
}

fn animated_radius(from: f32, to: f32, elapsed: f32) -> f32 {
    let x = (elapsed / GROWTH_DURATION_SEC).clamp(0.0, 1.0);
    let eased = x * x * (3.0 - 2.0 * x);
    from + (to - from) * eased
}

fn swallowed_progress_after_success(current: usize, added: usize) -> (usize, usize) {
    let total = current.saturating_add(added).min(20);
    (total, size_level_for_total(total))
}

fn normalize_fps(value: Option<u32>) -> u32 {
    match value {
        Some(60) => 60,
        _ => DEFAULT_FPS,
    }
}

fn normalize_always_on_top(value: Option<u32>) -> bool {
    value == Some(1)
}

fn should_show_overlay(
    screensaver_wants_visible: bool,
    always_on_top: bool,
    black_hole_occluded: bool,
    pane_ready: bool,
) -> bool {
    pane_ready && screensaver_wants_visible && (always_on_top || !black_hole_occluded)
}

#[cfg(any(windows, target_os = "macos"))]
fn fps_option_index(fps: u32) -> usize {
    usize::from(fps != 30)
}

// The 8 looks from the original's tuner (ParamSpec.swift), resolved against
// its defaults:      temp     incl   roll   inner outer opac  dopp  beam gain contr wind speed expo  star
const PRESETS: [(&str, [f32; 14]); 8] = [
    (
        "炼狱",
        [
            5500.0, 1.50, 0.35, 1.8, 8.0, 0.90, 0.60, 2.5, 2.2, 1.6, 7.0, 5.0, 1.40, 0.0,
        ],
    ),
    (
        "卡冈图雅",
        [
            4500.0, 1.52, 0.10, 2.2, 7.0, 0.85, 0.35, 2.0, 1.4, 0.5, 7.0, 5.0, 1.20, 0.0,
        ],
    ),
    (
        "类星体",
        [
            15000.0, 1.30, 0.35, 3.0, 14.0, 0.35, 1.00, 4.0, 1.2, 1.3, 8.0, 5.0, 0.80, 0.0,
        ],
    ),
    (
        "M87* 环状",
        [
            3800.0, 0.55, -0.30, 2.2, 6.0, 0.45, 0.90, 3.5, 1.6, 0.4, 3.0, 2.5, 1.10, 0.0,
        ],
    ),
    (
        "耀变体",
        [
            18000.0, 1.05, 0.55, 3.0, 16.0, 0.30, 1.00, 5.0, 1.0, 1.5, 9.0, 6.0, 0.75, 0.0,
        ],
    ),
    (
        "正面余烬",
        [
            6500.0, 0.30, 0.00, 3.0, 10.0, 0.50, 0.80, 2.5, 1.0, 1.1, 7.0, 5.0, 1.00, 0.0,
        ],
    ),
    (
        "纯引力透镜",
        [
            5500.0, 1.50, 0.35, 1.8, 8.0, 0.00, 1.00, 2.5, 0.0, 1.6, 7.0, 5.0, 1.00, 0.6,
        ],
    ),
    (
        "禅",
        [
            7000.0, 1.45, 0.15, 3.5, 7.0, 0.40, 0.50, 2.0, 0.5, 0.3, 3.0, 1.5, 0.70, 0.0,
        ],
    ),
];
const DEFAULT_PRESET: usize = 1; // Gargantua

// config-file keys for the presets, in PRESETS order
const PRESET_KEYS: [&str; 8] = [
    "inferno",
    "gargantua",
    "quasar",
    "m87",
    "blazar",
    "ember",
    "lens",
    "zen",
];

/// Values parsed from black-hole-trash.toml; None = key absent/commented out.
#[derive(Clone, Copy, PartialEq, Default)]
struct FileCfg {
    preset: Option<usize>,
    size: Option<f32>,
    drift_speed: Option<f32>,
    drift_x: Option<f32>,
    drift_y: Option<f32>,
    fps: Option<Option<u32>>,
    always_on_top: Option<u32>,
    idle_minutes: Option<f32>,
    check_updates: Option<u32>,
    pin_x: Option<f32>,
    pin_y: Option<f32>,
    monitor: Option<usize>, // 0 = all, otherwise 1-based
    fix_screenshots: Option<u32>,
    spin: Option<f32>,
}

fn parse_config(text: &str) -> FileCfg {
    let mut cfg = FileCfg::default();
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let (k, v) = (k.trim(), v.trim());
        match k {
            "preset" => cfg.preset = PRESET_KEYS.iter().position(|p| p.eq_ignore_ascii_case(v)),
            "size" => cfg.size = v.parse().ok(),
            "drift_speed" => cfg.drift_speed = v.parse().ok(),
            "drift_x" => cfg.drift_x = v.parse().ok(),
            "drift_y" => cfg.drift_y = v.parse().ok(),
            "fps" => cfg.fps = Some(v.parse().ok()),
            "always_on_top" => cfg.always_on_top = v.parse().ok(),
            "idle_minutes" => cfg.idle_minutes = v.parse().ok(),
            "check_updates" => cfg.check_updates = v.parse().ok(),
            "pin_x" => cfg.pin_x = v.parse().ok(),
            "pin_y" => cfg.pin_y = v.parse().ok(),
            "monitor" => cfg.monitor = v.parse().ok(),
            "fix_screenshots" => cfg.fix_screenshots = v.parse().ok(),
            "spin" => cfg.spin = v.parse().ok(),
            _ => {}
        }
    }
    cfg
}

fn config_path() -> Option<std::path::PathBuf> {
    Some(
        std::env::current_exe()
            .ok()?
            .parent()?
            .join("black-hole-trash.toml"),
    )
}

// only written from the tray's "Open Config File", which Linux doesn't build
#[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
const DEFAULT_CONFIG: &str = "\
# Black Hole Trash settings. Saved changes apply within a second, no restart.
# Remove the leading # to activate a line; active values take priority
# over the tray menu until they change again.

# Disk look: inferno | gargantua | quasar | m87 | blazar | ember | lens | zen
#preset = gargantua

# Shadow radius as a fraction of screen height.
# Six size tiers = 0.011 / 0.01375 / 0.0165 / 0.01925 / 0.022 / 0.044
# Other values snap to the nearest tier.
#size = 0.011

# Wander speed multiplier and horizontal/vertical range (0 to 0.5).
#drift_speed = 1.0
#drift_x = 0.20
#drift_y = 0.14

# Frame rate cap: 30 or 60. Missing and other values fall back to 30.
#fps = 30

# Window mode: 0 = hide when an app covers the hole (default),
# 1 = keep the hole above ordinary windows.
#always_on_top = 0

# Screensaver mode: appear only after this many minutes without any
# keyboard/mouse input, and vanish on the first input. 0 = always visible.
#idle_minutes = 0

# Once a day, ask GitHub whether a newer release exists and show it in the
# tray menu. This is the only network access the app ever makes.
# 0 = never check. Takes effect on restart.
#check_updates = 1

# Placement: drag the black hole directly with the left mouse button.
# Double-tap Ctrl to move it to the pointer. Tray > Position > Auto drift
# resumes wandering.
# Or pin a fixed spot here (0 to 1, fraction of the combined desktop).
#pin_x = 0.5
#pin_y = 0.5

# Monitors: 0 = roam across all of them (default), N = stay on monitor N.
# Also in the tray menu.
#monitor = 0

# Black hole spin (Kerr metric): 0 = static, up to 0.98. A spinning hole
# drags spacetime around with it: the shadow shifts against the lensing
# and the background swirls around the hole (exact geometry plus a
# dramatized swirl, since the true twist is too subtle to see). Costs
# more GPU while nonzero.
#spin = 0

# Print Screen produces a hole-less image (the overlay must exclude itself
# from capture, or it would capture itself forever). When this is on, a
# full-screen screenshot landing on the clipboard right after PrtScn gets
# the hole composited back in. 0 = leave the clipboard alone.
#fix_screenshots = 1
";

#[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
fn ensure_config_file(path: &std::path::Path) {
    if !path.exists() {
        if let Err(e) = std::fs::write(path, DEFAULT_CONFIG) {
            eprintln!("config: cannot create {}: {e}", path.display());
        }
    }
}

/// One overlay window on one monitor: its surface, its capture session and
/// its share of the zero-copy machinery. The hole itself lives in State in
/// virtual-desktop coordinates; every pane renders it from its own viewpoint,
/// which is what lets it roam seamlessly across monitor boundaries.
struct Pane {
    window: Arc<Window>,
    surface: wgpu::Surface<'static>,
    config: wgpu::SurfaceConfiguration,
    #[cfg_attr(not(windows), allow(dead_code))]
    mon_index: usize,
    mon_pos: PhysicalPosition<i32>,
    mon_size: PhysicalSize<u32>,
    shared: Shared,
    uniform_buf: wgpu::Buffer,
    bind_group: wgpu::BindGroup,
    desktop_texture: wgpu::Texture,
    tex_size: (u32, u32),
    last_version: u64,
    has_desktop: bool,
    visible: bool,
    #[cfg(windows)]
    last_epoch: u64,
    #[cfg(windows)]
    gpu_share: Option<gpu_share::GpuShare>,
    #[cfg(windows)]
    gpu_bind_groups: Vec<wgpu::BindGroup>,
    #[cfg(windows)]
    gpu_attempted: bool,
    #[cfg_attr(not(windows), allow(dead_code))]
    gpu_current: Option<usize>,
}

struct State {
    instance: wgpu::Instance,
    _adapter: wgpu::Adapter,
    device: wgpu::Device,
    queue: wgpu::Queue,
    pipeline: wgpu::RenderPipeline,
    format: wgpu::TextureFormat,
    bind_group_layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    panes: Vec<Pane>,
    start: std::time::Instant,
    look_from: [f32; 14],
    look_to: [f32; 14],
    fade_start: std::time::Instant,
    hole_radius: f32,
    hole_radius_from: f32,
    size_transition_start: std::time::Instant,
    size_level: usize,
    swallowed_items: usize,
    drift_speed: f32,
    drift_x: f32,
    drift_y: f32,
    fps: u32,                                 // always 30 or 60
    spin: f32,                                // Kerr spin 0..0.99
    idle_minutes: f32, // 0 = always visible; >0 = appear after this much idle
    appear_start: Option<std::time::Instant>, // grow-in animation anchor
    // hole placement in virtual-desktop pixels: the roam box is the bounding
    // box of the selected monitors, the centre is smoothed toward its target
    roam_pos: [f64; 2],
    roam_size: [f64; 2],
    primary_h: f64, // hole size reference so it stays constant across panes
    center_px: [f64; 2],
    pinned_px: Option<[f64; 2]>,
    last_center_tick: std::time::Instant,
    #[cfg(windows)]
    cursor_snapshot: platform::windows::CursorSnapshot,
}

impl State {
    async fn new(
        target: &EventLoopWindowTarget<()>,
        monitors: &[winit::monitor::MonitorHandle],
        selection: Option<usize>, // None = every monitor
    ) -> Result<State, String> {
        // Windows must be DX12 (the zero-copy capture path shares D3D12
        // textures); macOS is Metal; elsewhere let Vulkan/GL race.
        #[cfg(windows)]
        let backends = wgpu::Backends::DX12;
        #[cfg(target_os = "macos")]
        let backends = wgpu::Backends::METAL;
        #[cfg(not(any(windows, target_os = "macos")))]
        let backends = wgpu::Backends::VULKAN | wgpu::Backends::GL;
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends,
            ..Default::default()
        });

        // hidden window + surface shells for every selected monitor
        let shells = make_shells(&instance, target, monitors, selection);

        // On hybrid-GPU laptops the capture's D3D11 device lives on the
        // DEFAULT adapter (usually the iGPU) while HighPerformance would pick
        // the dGPU, and shared textures cannot cross adapters. Prefer the
        // wgpu adapter whose LUID matches the default adapter so the
        // zero-copy path works; fall back to the normal request.
        #[cfg(windows)]
        let adapter = {
            let mut chosen = None;
            if let Some(luid) = default_adapter_luid() {
                for a in instance.enumerate_adapters(wgpu::Backends::DX12) {
                    if adapter_luid(&a) == Some(luid) {
                        eprintln!(
                            "render: using capture-matched adapter: {}",
                            a.get_info().name
                        );
                        chosen = Some(a);
                        break;
                    }
                }
            }
            match chosen {
                Some(a) => a,
                None => instance
                    .request_adapter(&wgpu::RequestAdapterOptions {
                        power_preference: wgpu::PowerPreference::HighPerformance,
                        compatible_surface: shells.first().map(|s| &s.surface),
                        force_fallback_adapter: false,
                    })
                    .await
                    .expect("no suitable GPU adapter"),
            }
        };
        #[cfg(not(windows))]
        let adapter = instance
            .request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::HighPerformance,
                compatible_surface: shells.first().map(|s| &s.surface),
                force_fallback_adapter: false,
            })
            .await
            .expect("no suitable GPU adapter");
        let (device, queue) = adapter
            .request_device(&wgpu::DeviceDescriptor::default(), None)
            .await
            .expect("failed to create device");

        // one pipeline for all panes; the format is the first surface's
        // preference (universally Bgra8UnormSrgb on Windows/macOS)
        let format = shells
            .first()
            .map(|s| {
                let caps = s.surface.get_capabilities(&adapter);
                caps.formats
                    .iter()
                    .copied()
                    .find(|f| f.is_srgb())
                    .unwrap_or(caps.formats[0])
            })
            .unwrap_or(wgpu::TextureFormat::Bgra8UnormSrgb);

        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::FilterMode::Nearest,
            ..Default::default()
        });

        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("bind group layout"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });

        let shader = device.create_shader_module(wgpu::include_wgsl!("black_hole_trash.wgsl"));
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("pipeline layout"),
            bind_group_layouts: &[&bind_group_layout],
            push_constant_ranges: &[],
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("pipeline"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: Some(wgpu::BlendState::REPLACE),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview: None,
            cache: None,
        });
        let primary_h = monitors
            .first()
            .map(|m| m.size().height as f64)
            .unwrap_or(1080.0);
        let mut state = State {
            instance,
            _adapter: adapter,
            device,
            queue,
            pipeline,
            format,
            bind_group_layout,
            sampler,
            panes: Vec::new(),
            start: std::time::Instant::now(),
            look_from: PRESETS[DEFAULT_PRESET].1,
            look_to: PRESETS[DEFAULT_PRESET].1,
            fade_start: std::time::Instant::now(),
            hole_radius: DEFAULT_SIZE,
            hole_radius_from: DEFAULT_SIZE,
            size_transition_start: std::time::Instant::now(),
            size_level: 0,
            swallowed_items: 0,
            drift_speed: DEFAULT_DRIFT_SPEED,
            drift_x: DEFAULT_DRIFT_X,
            drift_y: DEFAULT_DRIFT_Y,
            fps: DEFAULT_FPS,
            spin: 0.0,
            idle_minutes: 0.0,
            appear_start: None,
            roam_pos: [0.0, 0.0],
            roam_size: [1.0, 1.0],
            primary_h,
            center_px: [0.0, 0.0],
            pinned_px: None,
            last_center_tick: std::time::Instant::now(),
            #[cfg(windows)]
            cursor_snapshot: platform::windows::CursorSnapshot::default(),
        };
        state.finish_panes(shells, "initial setup")?;
        state.update_roam_box();
        state.center_px = [
            state.roam_pos[0] + state.roam_size[0] * 0.5,
            state.roam_pos[1] + state.roam_size[1] * 0.5,
        ];
        Ok(state)
    }

    /// Turn shells into full panes: configure the surface, create per-pane
    /// resources, start that monitor's capture, then apply the overlay styles
    /// (they must come after the swapchain exists, see main()).
    #[cfg_attr(not(windows), allow(unused_variables))]
    fn finish_panes(
        &mut self,
        shells: Vec<Shell>,
        exclusion_stage: &'static str,
    ) -> Result<(), String> {
        let mut new_panes = Vec::with_capacity(shells.len());
        for shell in shells {
            let Shell {
                window,
                surface,
                mon_index,
                mon_pos,
                mon_size,
            } = shell;
            let config = wgpu::SurfaceConfiguration {
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                format: self.format,
                width: mon_size.width.max(1),
                height: mon_size.height.max(1),
                present_mode: wgpu::PresentMode::AutoVsync,
                alpha_mode: wgpu::CompositeAlphaMode::Auto,
                view_formats: vec![],
                desired_maximum_frame_latency: 2,
            };
            surface.configure(&self.device, &config);

            let uniform_buf = self.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("uniforms"),
                size: std::mem::size_of::<Uniforms>() as u64,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            let desktop_texture = create_desktop_texture(&self.device, 1, 1);
            let bind_group = make_bind_group(
                &self.device,
                &self.bind_group_layout,
                &uniform_buf,
                &desktop_texture,
                &self.sampler,
            );

            let shared: Shared = Arc::new(Mutex::new(SharedFrame {
                monitor_index: mon_index,
                ..Default::default()
            }));

            // overlay styles only after the swapchain exists (layered-window
            // rule); the window is still hidden at this point
            let _ = window.set_cursor_hittest(false);
            #[cfg(windows)]
            {
                platform::windows::apply_taskbar_exclusion(&window)
                    .map_err(|error| error.to_string())?;
                platform::windows::apply_capture_exclusion(&window, exclusion_stage)
                    .map_err(|error| error.to_string())?;
            }
            #[cfg(target_os = "macos")]
            set_capture_exclusion(&window, true);

            new_panes.push(Pane {
                window,
                surface,
                config,
                mon_index,
                mon_pos,
                mon_size,
                shared,
                uniform_buf,
                bind_group,
                desktop_texture,
                tex_size: (1, 1),
                last_version: 0,
                has_desktop: false,
                visible: false,
                #[cfg(windows)]
                last_epoch: 0,
                #[cfg(windows)]
                gpu_share: None,
                #[cfg(windows)]
                gpu_bind_groups: Vec::new(),
                #[cfg(windows)]
                gpu_attempted: false,
                gpu_current: None,
            });
        }
        #[cfg(any(windows, target_os = "macos"))]
        for pane in &new_panes {
            capture::start(pane.shared.clone(), pane.mon_index);
        }
        self.panes.extend(new_panes);
        Ok(())
    }

    /// The union bounding box of the selected monitors, in virtual pixels.
    fn update_roam_box(&mut self) {
        let mut min = [f64::MAX, f64::MAX];
        let mut max = [f64::MIN, f64::MIN];
        for p in &self.panes {
            min[0] = min[0].min(p.mon_pos.x as f64);
            min[1] = min[1].min(p.mon_pos.y as f64);
            max[0] = max[0].max(p.mon_pos.x as f64 + p.mon_size.width as f64);
            max[1] = max[1].max(p.mon_pos.y as f64 + p.mon_size.height as f64);
        }
        if self.panes.is_empty() {
            min = [0.0, 0.0];
            max = [1920.0, 1080.0];
        }
        self.roam_pos = min;
        self.roam_size = [(max[0] - min[0]).max(1.0), (max[1] - min[1]).max(1.0)];
    }

    /// Tear the panes down and rebuild them for a new monitor selection.
    #[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
    fn set_selection(
        &mut self,
        target: &EventLoopWindowTarget<()>,
        monitors: &[winit::monitor::MonitorHandle],
        selection: Option<usize>,
    ) -> Result<(), String> {
        for p in &self.panes {
            // sentinel: tells that pane's capture thread to shut down
            p.shared.lock().unwrap().monitor_index = usize::MAX;
        }
        self.panes.clear();
        let shells = make_shells(&self.instance, target, monitors, selection);
        self.finish_panes(shells, "monitor rebuild")?;
        self.update_roam_box();
        self.center_px = [
            self.roam_pos[0] + self.roam_size[0] * 0.5,
            self.roam_pos[1] + self.roam_size[1] * 0.5,
        ];
        Ok(())
    }

    /// Current look: smoothstep crossfade from look_from to look_to.
    fn current_look(&self) -> [f32; 14] {
        let t = (self.fade_start.elapsed().as_secs_f32() / PRESET_FADE_SEC).min(1.0);
        let e = t * t * (3.0 - 2.0 * t);
        let mut out = [0.0f32; 14];
        for (i, value) in out.iter_mut().enumerate() {
            *value = self.look_from[i] + (self.look_to[i] - self.look_from[i]) * e;
        }
        out
    }

    /// Global cursor position in virtual-desktop pixels.
    #[cfg(windows)]
    fn cursor_px(&self) -> Option<[f64; 2]> {
        use windows::Win32::Foundation::POINT;
        use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;
        let mut p = POINT::default();
        unsafe { GetCursorPos(&mut p).ok()? };
        Some([p.x as f64, p.y as f64])
    }

    #[cfg(target_os = "macos")]
    fn cursor_px(&self) -> Option<[f64; 2]> {
        #[repr(C)]
        struct CGPoint {
            x: f64,
            y: f64,
        }
        #[link(name = "CoreGraphics", kind = "framework")]
        extern "C" {
            fn CGEventCreate(source: *const std::ffi::c_void) -> *mut std::ffi::c_void;
            fn CGEventGetLocation(event: *mut std::ffi::c_void) -> CGPoint;
        }
        #[link(name = "CoreFoundation", kind = "framework")]
        extern "C" {
            fn CFRelease(cf: *mut std::ffi::c_void);
        }
        unsafe {
            let ev = CGEventCreate(std::ptr::null());
            if ev.is_null() {
                return None;
            }
            let loc = CGEventGetLocation(ev); // global, top-left origin, points
            CFRelease(ev);
            let scale = self
                .panes
                .first()
                .map(|p| p.window.scale_factor())
                .unwrap_or(1.0);
            Some([loc.x * scale, loc.y * scale])
        }
    }

    #[cfg(not(any(windows, target_os = "macos")))]
    fn cursor_px(&self) -> Option<[f64; 2]> {
        None
    }

    fn clamp_roam(&self, p: [f64; 2]) -> [f64; 2] {
        let mx = self.roam_size[0] * 0.02;
        let my = self.roam_size[1] * 0.02;
        [
            p[0].clamp(
                self.roam_pos[0] + mx,
                self.roam_pos[0] + self.roam_size[0] - mx,
            ),
            p[1].clamp(
                self.roam_pos[1] + my,
                self.roam_pos[1] + self.roam_size[1] - my,
            ),
        ]
    }

    /// Advance the hole centre toward its pin or along the Lissajous drift
    /// path over the whole roam box.
    fn tick_center(&mut self) {
        let now = std::time::Instant::now();
        let dt = (now - self.last_center_tick).as_secs_f32().min(0.1);
        self.last_center_tick = now;

        let target = match self.pinned_px {
            Some(p) => p,
            None => {
                let t = self.start.elapsed().as_secs_f32() * 0.12 * self.drift_speed;
                let l = lissa(t);
                [
                    self.roam_pos[0]
                        + self.roam_size[0] * (0.5 + l[0] as f64 * self.drift_x as f64),
                    self.roam_pos[1]
                        + self.roam_size[1] * (0.5 + l[1] as f64 * self.drift_y as f64),
                ]
            }
        };
        let k = (1.0 - (-dt * 6.0).exp()) as f64;
        self.center_px[0] += (target[0] - self.center_px[0]) * k;
        self.center_px[1] += (target[1] - self.center_px[1]) * k;
    }

    /// Screensaver grow-in: 0 -> 1 over ~2 s after the overlay appears from
    /// idle, so the hole swells out of nothing instead of popping in.
    fn appear_factor(&self) -> f32 {
        match self.appear_start {
            Some(t0) => {
                let x = (t0.elapsed().as_secs_f32() / 2.0).min(1.0);
                x * x * (3.0 - 2.0 * x)
            }
            None => 1.0,
        }
    }

    // only reachable from the tray menu, which Linux doesn't build
    #[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
    fn set_preset(&mut self, idx: usize) {
        self.look_from = self.current_look();
        self.look_to = PRESETS[idx].1;
        self.fade_start = std::time::Instant::now();
    }

    fn current_hole_radius(&self) -> f32 {
        animated_radius(
            self.hole_radius_from,
            self.hole_radius,
            self.size_transition_start.elapsed().as_secs_f32(),
        )
    }

    fn start_size_transition(&mut self, level: usize) {
        let current = self.current_hole_radius();
        self.size_level = level.min(SIZE_TIERS.len() - 1);
        self.hole_radius_from = current;
        self.hole_radius = size_radius(self.size_level);
        self.size_transition_start = std::time::Instant::now();
    }

    fn set_size_level(&mut self, level: usize) {
        let level = level.min(SIZE_TIERS.len() - 1);
        self.swallowed_items = SIZE_TIERS[level].threshold;
        self.start_size_transition(level);
    }

    fn absorb_successful_items(&mut self, count: usize) -> Option<usize> {
        let (total, level) = swallowed_progress_after_success(self.swallowed_items, count);
        self.swallowed_items = total;
        if level == self.size_level {
            None
        } else {
            self.start_size_transition(level);
            Some(level)
        }
    }

    fn resize_pane(&mut self, i: usize, new_size: PhysicalSize<u32>) {
        // Skip no-op reconfigures: the window is layered after startup and a
        // DX12 swapchain rebuild on a layered window fails.
        let device = &self.device;
        let pane = &mut self.panes[i];
        if new_size.width > 0
            && new_size.height > 0
            && (new_size.width != pane.config.width || new_size.height != pane.config.height)
        {
            pane.config.width = new_size.width;
            pane.config.height = new_size.height;
            pane.surface.configure(device, &pane.config);
        }
    }

    /// Per-pane update: ingest the newest capture frame and write uniforms.
    fn update_pane(&mut self, i: usize) {
        // zero-copy maintenance wants disjoint borrows; do it via free fns
        #[cfg(windows)]
        {
            let device = &self.device;
            let layout = &self.bind_group_layout;
            let sampler = &self.sampler;
            let pane = &mut self.panes[i];
            pane_gpu_maintenance(device, layout, sampler, pane);
        }

        {
            let queue = &self.queue;
            let device = &self.device;
            let layout = &self.bind_group_layout;
            let sampler = &self.sampler;
            let pane = &mut self.panes[i];

            // pull the latest desktop frame for this pane
            let frame = {
                let g = pane.shared.lock().unwrap();
                if g.version != pane.last_version && g.width > 0 && g.height > 0 {
                    pane.last_version = g.version;
                    match g.gpu_index {
                        Some(gi) => {
                            pane.gpu_current = Some(gi);
                            pane.has_desktop = true;
                            None
                        }
                        None => {
                            pane.gpu_current = None;
                            Some((g.width, g.height, g.data.clone()))
                        }
                    }
                } else {
                    None
                }
            };
            if let Some((w, h, data)) = frame {
                if (w, h) != pane.tex_size {
                    pane.desktop_texture = create_desktop_texture(device, w, h);
                    pane.bind_group = make_bind_group(
                        device,
                        layout,
                        &pane.uniform_buf,
                        &pane.desktop_texture,
                        sampler,
                    );
                    pane.tex_size = (w, h);
                }
                queue.write_texture(
                    wgpu::ImageCopyTexture {
                        texture: &pane.desktop_texture,
                        mip_level: 0,
                        origin: wgpu::Origin3d::ZERO,
                        aspect: wgpu::TextureAspect::All,
                    },
                    &data,
                    wgpu::ImageDataLayout {
                        offset: 0,
                        bytes_per_row: Some(w * 4),
                        rows_per_image: Some(h),
                    },
                    wgpu::Extent3d {
                        width: w,
                        height: h,
                        depth_or_array_layers: 1,
                    },
                );
                pane.has_desktop = true;
            }
        } // release the pane borrow before the shared-self uniform math

        let u = self.pane_uniforms(i);
        self.queue
            .write_buffer(&self.panes[i].uniform_buf, 0, bytemuck::bytes_of(&u));
    }

    /// The uniform block for one pane at this instant. Also used by the
    /// screenshot compositor, which renders the same hole over a clipboard
    /// image instead of the live capture.
    fn pane_uniforms(&self, i: usize) -> Uniforms {
        let pane = &self.panes[i];
        #[cfg(windows)]
        let (cursor, cursor_motion, cursor_trail) = {
            let width = pane.mon_size.width.max(1) as f64;
            let height = pane.mon_size.height.max(1) as f64;
            let local_point = |point: [f64; 2]| {
                [
                    ((point[0] - pane.mon_pos.x as f64) / width) as f32,
                    ((point[1] - pane.mon_pos.y as f64) / height) as f32,
                ]
            };
            let point = local_point(self.cursor_snapshot.point);
            let trail = std::array::from_fn(|index| {
                let sample = self.cursor_snapshot.trail[index];
                let local = local_point(sample.point);
                [local[0], local[1], sample.age, 1.0]
            });
            (
                [
                    point[0],
                    point[1],
                    self.cursor_snapshot.strength,
                    self.cursor_snapshot.absorption,
                ],
                [
                    self.cursor_snapshot.velocity[0] / width as f32,
                    self.cursor_snapshot.velocity[1] / height as f32,
                    if self.cursor_snapshot.active {
                        1.0
                    } else {
                        0.0
                    },
                    0.0,
                ],
                trail,
            )
        };
        #[cfg(not(windows))]
        let (cursor, cursor_motion, cursor_trail) =
            ([0.0; 4], [0.0; 4], [[0.0; 4]; CURSOR_TRAIL_SAMPLES]);
        Uniforms {
            resolution: [pane.config.width as f32, pane.config.height as f32],
            time: self.start.elapsed().as_secs_f32(),
            has_desktop: if pane.has_desktop { 1.0 } else { 0.0 },
            look: self.current_look(),
            // the hole keeps one physical size everywhere: radius is relative
            // to the primary monitor's height, rescaled per pane
            hole_radius: self.current_hole_radius()
                * self.appear_factor()
                * (self.primary_h as f32 / pane.mon_size.height.max(1) as f32),
            center: [
                ((self.center_px[0] - pane.mon_pos.x as f64) / pane.mon_size.width.max(1) as f64)
                    as f32,
                ((self.center_px[1] - pane.mon_pos.y as f64) / pane.mon_size.height.max(1) as f64)
                    as f32,
            ],
            spin: self.spin,
            _pad: [0.0; 2],
            cursor,
            cursor_motion,
            cursor_trail,
        }
    }

    fn render_pane(&mut self, i: usize) -> Result<(), wgpu::SurfaceError> {
        let pipeline = &self.pipeline;
        let device = &self.device;
        let queue = &self.queue;
        let pane = &mut self.panes[i];
        let frame = pane.surface.get_current_texture()?;
        let view = frame
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("encoder"),
        });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("render pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
            });
            pass.set_pipeline(pipeline);
            // zero-copy mode samples the shared texture's bind group directly
            let bg: &wgpu::BindGroup;
            #[cfg(windows)]
            {
                bg = match pane.gpu_current {
                    Some(gi) if gi < pane.gpu_bind_groups.len() => &pane.gpu_bind_groups[gi],
                    _ => &pane.bind_group,
                };
            }
            #[cfg(not(windows))]
            {
                bg = &pane.bind_group;
            }
            pass.set_bind_group(0, bg, &[]);
            pass.draw(0..3, 0..1);
        }
        queue.submit(Some(encoder.finish()));
        frame.present();
        Ok(())
    }
}

/// A freshly created hidden window + surface on one monitor, not yet a Pane.
struct Shell {
    window: Arc<Window>,
    surface: wgpu::Surface<'static>,
    #[cfg_attr(not(windows), allow(dead_code))]
    mon_index: usize,
    mon_pos: PhysicalPosition<i32>,
    mon_size: PhysicalSize<u32>,
}

/// Manual borderless "fullscreen" per monitor: undecorated topmost windows
/// sized and placed by hand. winit's Fullscreen::Borderless state makes DXGI
/// swapchain creation fail with DXGI_ERROR_INVALID_CALL in compatibility
/// testing, while a manually monitor-sized window works.
fn make_shells(
    instance: &wgpu::Instance,
    target: &EventLoopWindowTarget<()>,
    monitors: &[winit::monitor::MonitorHandle],
    selection: Option<usize>,
) -> Vec<Shell> {
    let indices: Vec<usize> = match selection {
        Some(i) if i < monitors.len() => vec![i],
        _ => (0..monitors.len()).collect(),
    };
    let mut shells = Vec::new();
    for i in indices {
        let m = &monitors[i];
        let (pos, size) = (m.position(), m.size());
        let builder = WindowBuilder::new()
            .with_title("Black Hole Trash")
            .with_decorations(false)
            .with_window_level(WindowLevel::AlwaysOnTop)
            .with_inner_size(size)
            .with_position(pos)
            .with_visible(false); // hidden until its first frame is ready
        #[cfg(windows)]
        let builder = {
            use winit::platform::windows::WindowBuilderExtWindows;
            builder.with_skip_taskbar(true)
        };
        let window = Arc::new(builder.build(target).unwrap());
        let surface = instance.create_surface(window.clone()).unwrap();
        shells.push(Shell {
            window,
            surface,
            mon_index: i,
            mon_pos: pos,
            mon_size: size,
        });
    }
    shells
}

/// Zero-copy upkeep for one pane: renegotiate after a capture session restart
/// and set up the shared textures once the capture size is known.
#[cfg(windows)]
fn pane_gpu_maintenance(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    sampler: &wgpu::Sampler,
    pane: &mut Pane,
) {
    let ep = pane.shared.lock().unwrap().epoch;
    if ep != pane.last_epoch {
        pane.last_epoch = ep;
        pane.gpu_share = None;
        pane.gpu_bind_groups.clear();
        pane.gpu_attempted = false;
        pane.gpu_current = None;
        pane.has_desktop = false;
    }
    if pane.gpu_attempted {
        return;
    }
    let (w, h, already, disabled) = {
        let g = pane.shared.lock().unwrap();
        (g.width, g.height, g.gpu_handles.is_some(), g.gpu_disabled)
    };
    if disabled {
        pane.gpu_attempted = true;
        return;
    }
    if already || w == 0 || h == 0 {
        return; // no frame yet
    }
    pane.gpu_attempted = true;
    match gpu_share::create(device, w, h) {
        Ok(share) => {
            pane.gpu_bind_groups = share
                .textures
                .iter()
                .map(|t| make_bind_group(device, layout, &pane.uniform_buf, t, sampler))
                .collect();
            let mut g = pane.shared.lock().unwrap();
            g.gpu_size = (w, h);
            g.gpu_handles = Some(share.handles);
            pane.gpu_share = Some(share);
            eprintln!(
                "render: shared GPU textures ready for monitor {} ({w}x{h})",
                pane.mon_index + 1
            );
        }
        Err(e) => {
            eprintln!("render: GPU sharing unavailable ({e}); using CPU path");
            pane.shared.lock().unwrap().gpu_disabled = true;
        }
    }
}

fn create_desktop_texture(device: &wgpu::Device, w: u32, h: u32) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some("desktop"),
        size: wgpu::Extent3d {
            width: w.max(1),
            height: h.max(1),
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Bgra8UnormSrgb,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    })
}

fn make_bind_group(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    uniform_buf: &wgpu::Buffer,
    texture: &wgpu::Texture,
    sampler: &wgpu::Sampler,
) -> wgpu::BindGroup {
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("bind group"),
        layout,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: uniform_buf.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::TextureView(&view),
            },
            wgpu::BindGroupEntry {
                binding: 2,
                resource: wgpu::BindingResource::Sampler(sampler),
            },
        ],
    })
}

/// macOS equivalent: NSWindowSharingNone removes the window from all screen
/// capture (ScreenCaptureKit respects it), preventing self-capture feedback.
#[cfg(target_os = "macos")]
fn set_capture_exclusion(window: &Window, on: bool) {
    use objc2::msg_send;
    use objc2::runtime::AnyObject;
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let sharing: usize = if on { 0 } else { 1 }; // None / ReadOnly (default)
    if let Ok(handle) = window.window_handle() {
        if let RawWindowHandle::AppKit(h) = handle.as_raw() {
            unsafe {
                let view = h.ns_view.as_ptr() as *mut AnyObject;
                let ns_window: *mut AnyObject = msg_send![&*view, window];
                if !ns_window.is_null() {
                    let _: () = msg_send![&*ns_window, setSharingType: sharing];
                }
            }
        }
    }
}

/// Unit Lissajous wander, the same incommensurate sines the shader used.
fn lissa(t: f32) -> [f32; 2] {
    [
        0.75 * (t * 0.37).sin() + 0.25 * (t * 0.83 + 1.0).sin(),
        0.70 * (t * 0.54 + 2.1).sin() + 0.30 * (t * 1.07).sin(),
    ]
}

// ------------------------------ update check -------------------------------
// Once a day, ask the GitHub API for the latest release tag using the OS's
// bundled curl (no HTTP dependency in the app). If it is newer, the tray
// gains an "Update available" entry that opens the releases page. Opt out
// with check_updates = 0 in the config file.

#[cfg(any(windows, target_os = "macos"))]
const RELEASES_URL: &str = concat!(env!("CARGO_PKG_REPOSITORY"), "/releases/latest");

#[cfg(any(windows, target_os = "macos"))]
fn fetch_latest_version() -> Option<String> {
    const API: &str = "https://api.github.com/repos/rrrjqy66/BlackHoleTrash/releases/latest";
    let mut cmd = std::process::Command::new(if cfg!(windows) { "curl.exe" } else { "curl" });
    cmd.args([
        "-s",
        "--max-time",
        "10",
        "-H",
        "User-Agent: black-hole-trash",
        API,
    ]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let out = cmd.output().ok()?;
    let body = String::from_utf8_lossy(&out.stdout);
    // extract "tag_name": "x.y.z" without pulling in a JSON parser
    let rest = &body[body.find("\"tag_name\"")?..];
    let after = rest[rest.find(':')? + 1..].trim_start().strip_prefix('"')?;
    Some(
        after[..after.find('"')?]
            .trim_start_matches('v')
            .to_string(),
    )
}

#[cfg(any(windows, target_os = "macos"))]
fn is_newer(latest: &str, current: &str) -> bool {
    let parse = |s: &str| -> Vec<u64> { s.split('.').filter_map(|p| p.parse().ok()).collect() };
    let l = parse(latest);
    !l.is_empty() && l > parse(current)
}

#[cfg(any(windows, target_os = "macos"))]
fn start_update_check(found: Arc<Mutex<Option<String>>>) {
    std::thread::spawn(move || loop {
        if let Some(latest) = fetch_latest_version() {
            let current = env!("CARGO_PKG_VERSION");
            if is_newer(&latest, current) {
                eprintln!("update: {latest} available (running {current})");
                *found.lock().unwrap() = Some(latest);
                return; // one notification per run is enough
            }
            eprintln!("update: up to date ({current})");
        }
        std::thread::sleep(std::time::Duration::from_secs(24 * 60 * 60));
    });
}

#[cfg(windows)]
fn open_url(url: &str) {
    use std::os::windows::process::CommandExt;
    let _ = std::process::Command::new("cmd")
        .args(["/c", "start", "", url])
        .creation_flags(0x0800_0000)
        .spawn();
}

#[cfg(target_os = "macos")]
fn open_url(url: &str) {
    let _ = std::process::Command::new("open").arg(url).spawn();
}

/// LUID of the system default adapter: the one D3D11CreateDevice(None) and
/// therefore the capture uses. (LowPart, HighPart).
#[cfg(windows)]
fn default_adapter_luid() -> Option<(u32, i32)> {
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory2, IDXGIFactory4, DXGI_CREATE_FACTORY_FLAGS,
    };
    unsafe {
        let factory: IDXGIFactory4 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0)).ok()?;
        let adapter = factory.EnumAdapters1(0).ok()?;
        let desc = adapter.GetDesc1().ok()?;
        Some((desc.AdapterLuid.LowPart, desc.AdapterLuid.HighPart))
    }
}

/// LUID of a wgpu adapter (DX12 backend only).
#[cfg(windows)]
fn adapter_luid(adapter: &wgpu::Adapter) -> Option<(u32, i32)> {
    use windows::core::Interface;
    use windows::Win32::Graphics::Dxgi::IDXGIAdapter;
    unsafe {
        adapter.as_hal::<wgpu::hal::api::Dx12, _, _>(|hal| {
            let hal = hal?;
            // hal's adapter is a windows 0.58 wrapper; bridge via raw pointer
            let raw = windows_058::core::Interface::as_raw(&**hal.raw_adapter());
            let a = IDXGIAdapter::from_raw_borrowed(&raw)?;
            let desc = a.GetDesc().ok()?;
            Some((desc.AdapterLuid.LowPart, desc.AdapterLuid.HighPart))
        })
    }
}

/// Seconds since the last system-wide keyboard/mouse input, like a
/// screensaver would measure it.
#[cfg(windows)]
fn idle_seconds() -> f32 {
    #[repr(C)]
    struct LastInputInfo {
        cb_size: u32,
        dw_time: u32,
    }
    #[link(name = "user32")]
    extern "system" {
        fn GetLastInputInfo(plii: *mut LastInputInfo) -> i32;
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GetTickCount() -> u32;
    }
    let mut lii = LastInputInfo {
        cb_size: 8,
        dw_time: 0,
    };
    unsafe {
        if GetLastInputInfo(&mut lii) != 0 {
            GetTickCount().wrapping_sub(lii.dw_time) as f32 / 1000.0
        } else {
            0.0
        }
    }
}

#[cfg(target_os = "macos")]
fn idle_seconds() -> f32 {
    // kCGEventSourceStateCombinedSessionState = 0, kCGAnyInputEventType = !0
    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGEventSourceSecondsSinceLastEventType(state: i32, event_type: u32) -> f64;
    }
    unsafe { CGEventSourceSecondsSinceLastEventType(0, u32::MAX) as f32 }
}

#[cfg(not(any(windows, target_os = "macos")))]
fn idle_seconds() -> f32 {
    0.0
}

/// Programmatic tray icon: a black hole - dark disc with a warm ring.
#[cfg(any(windows, target_os = "macos"))]
fn tray_icon_rgba(size: u32) -> Vec<u8> {
    let mut px = Vec::with_capacity((size * size * 4) as usize);
    let c = (size as f32 - 1.0) / 2.0;
    for y in 0..size {
        for x in 0..size {
            let d = ((x as f32 - c).powi(2) + (y as f32 - c).powi(2)).sqrt() / c;
            let (r, g, b, a) = if d < 0.52 {
                (0u8, 0u8, 0u8, 255u8) // shadow
            } else if d < 0.80 {
                (255, 190, 110, 255) // photon ring / disk
            } else if d < 0.95 {
                (120, 70, 30, 160) // faint outer glow
            } else {
                (0, 0, 0, 0)
            };
            px.extend_from_slice(&[r, g, b, a]);
        }
    }
    px
}

// sub-option values, shared by the tray menu and its handler
#[cfg(any(windows, target_os = "macos"))]
const SPEEDS: [(&str, f32); 3] = [("慢速", 0.4), ("正常", 1.0), ("快速", 2.2)];
#[cfg(any(windows, target_os = "macos"))]
const FPS_OPTS: [(&str, u32); 2] = [("30 帧", 30), ("60 帧", 60)];
#[cfg(any(windows, target_os = "macos"))]
const IDLE_OPTS: [(&str, f32); 4] = [
    ("关闭", 0.0),
    ("1 分钟", 1.0),
    ("5 分钟", 5.0),
    ("10 分钟", 10.0),
];
#[cfg(any(windows, target_os = "macos"))]
const SPIN_OPTS: [(&str, f32); 4] = [("关闭", 0.0), ("中等", 0.6), ("高速", 0.9), ("极限", 0.98)];

#[cfg(any(windows, target_os = "macos"))]
struct Tray {
    _icon: tray_icon::TrayIcon,
    menu: tray_icon::menu::Menu,
    always_on_top: Option<tray_icon::menu::CheckMenuItem>,
    presets: Vec<tray_icon::menu::CheckMenuItem>,
    sizes: Vec<tray_icon::menu::CheckMenuItem>,
    speeds: Vec<tray_icon::menu::CheckMenuItem>,
    fps: Vec<tray_icon::menu::CheckMenuItem>,
    idles: Vec<tray_icon::menu::CheckMenuItem>,
    spins: Vec<tray_icon::menu::CheckMenuItem>,
    positions: Vec<tray_icon::menu::CheckMenuItem>,
    monitors: Vec<tray_icon::menu::CheckMenuItem>,
    open_cfg_id: tray_icon::menu::MenuId,
    quit_id: tray_icon::menu::MenuId,
}

/// Build the tray icon with the preset + options menu (Windows: taskbar
/// overflow area / macOS: menu bar).
///
/// Must be called AFTER the event loop has started (StartCause::Init): on
/// macOS an NSStatusItem created before NSApplication is fully up crashes
/// AppKit with NSCGSPanic (confirmed on Monterey), and winit only sets up
/// NSApplication when the loop runs.
#[cfg(any(windows, target_os = "macos"))]
fn build_tray(
    monitor_labels: &[String],
    current_monitor: usize,
    current_size: usize,
    current_fps: u32,
    pinned: bool,
    always_on_top: bool,
) -> Tray {
    use tray_icon::{
        menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem, Submenu},
        Icon, TrayIconBuilder,
    };
    let menu = Menu::new();
    let always_on_top = if cfg!(windows) {
        let item = CheckMenuItem::new("始终置顶", true, always_on_top, None);
        menu.append(&item).unwrap();
        menu.append(&PredefinedMenuItem::separator()).unwrap();
        Some(item)
    } else {
        None
    };
    let mut presets: Vec<CheckMenuItem> = Vec::new();
    for (i, (name, _)) in PRESETS.iter().enumerate() {
        let item = CheckMenuItem::new(*name, true, i == DEFAULT_PRESET, None);
        menu.append(&item).unwrap();
        presets.push(item);
    }
    menu.append(&PredefinedMenuItem::separator()).unwrap();
    // stepped option submenus; defaults are supplied by current state
    let sub = |title: &str, names: &[&str], default: usize| -> Vec<CheckMenuItem> {
        let submenu = Submenu::new(title, true);
        let items: Vec<CheckMenuItem> = names
            .iter()
            .enumerate()
            .map(|(i, n)| CheckMenuItem::new(*n, true, i == default, None))
            .collect();
        for it in &items {
            submenu.append(it).unwrap();
        }
        menu.append(&submenu).unwrap();
        items
    };
    let sizes = sub("大小", &SIZE_TIERS.map(|tier| tier.label), current_size);
    let speeds = sub("速度", &SPEEDS.map(|s| s.0), 1);
    let fps = sub(
        "帧率",
        &FPS_OPTS.map(|option| option.0),
        fps_option_index(current_fps),
    );
    let idles = sub("屏幕保护", &IDLE_OPTS.map(|s| s.0), 0);
    let spins = sub("旋转", &SPIN_OPTS.map(|s| s.0), 0);
    let positions = sub(
        "位置",
        &["自动漂移", "固定（双击 Ctrl 放置）"],
        if pinned { 1 } else { 0 },
    );
    let monitors = if monitor_labels.len() > 1 {
        let labels: Vec<&str> = monitor_labels.iter().map(|s| s.as_str()).collect();
        sub("显示器", &labels, current_monitor)
    } else {
        Vec::new()
    };
    menu.append(&PredefinedMenuItem::separator()).unwrap();
    let open_cfg = MenuItem::new("打开配置文件", true, None);
    menu.append(&open_cfg).unwrap();
    let quit = MenuItem::new("退出", true, None);
    menu.append(&quit).unwrap();
    let icon = Icon::from_rgba(tray_icon_rgba(32), 32, 32).unwrap();
    let tray = TrayIconBuilder::new()
        .with_menu(Box::new(menu.clone()))
        .with_tooltip(concat!(
            "Black Hole Trash ",
            env!("CARGO_PKG_VERSION"),
            " - 右键打开设置"
        ))
        .with_icon(icon)
        .build()
        .unwrap();
    Tray {
        _icon: tray,
        menu,
        always_on_top,
        presets,
        sizes,
        speeds,
        fps,
        idles,
        spins,
        positions,
        monitors,
        open_cfg_id: open_cfg.id().clone(),
        quit_id: quit.id().clone(),
    }
}

#[cfg(any(windows, target_os = "macos"))]
fn check_tray_option(items: &[tray_icon::menu::CheckMenuItem], selected: usize) {
    for (index, item) in items.iter().enumerate() {
        item.set_checked(index == selected);
    }
}

fn main() {
    env_logger::init();

    #[cfg(windows)]
    match platform::windows::is_process_elevated() {
        Ok(true) => {
            platform::windows::show_elevated_warning();
            return;
        }
        Ok(false) => {}
        Err(error) => {
            log::warn!("Failed to determine whether the process is elevated: {error}");
        }
    }

    // Single instance with takeover: a second copy would double every
    // overlay, so instead of just refusing to start, a relaunch asks the
    // running instance to quit (named event) and takes its place. That
    // makes "run the new exe" the natural way to apply an update.
    #[cfg(windows)]
    let quit_event: isize = {
        use windows::core::w;
        use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS};
        use windows::Win32::System::Threading::{CreateEventW, CreateMutexW, ResetEvent, SetEvent};
        let ev = unsafe { CreateEventW(None, true, false, w!("Local\\BlackHoleTrashQuit")) }
            .expect("event");
        let mut owned = false;
        for attempt in 0..28 {
            let h = unsafe { CreateMutexW(None, false, w!("Local\\BlackHoleTrashOverlay")) };
            if unsafe { GetLastError() } != ERROR_ALREADY_EXISTS {
                if let Ok(h) = h {
                    let _overlay_mutex = h; // raw handle remains open for this process
                }
                owned = true;
                break;
            }
            if let Ok(h) = h {
                let _ = unsafe { CloseHandle(h) };
            }
            if attempt == 0 {
                eprintln!("another instance is running; asking it to hand over");
                let _ = unsafe { SetEvent(ev) };
            }
            std::thread::sleep(std::time::Duration::from_millis(150));
        }
        if !owned {
            eprintln!(
                "the running instance did not quit (an older version?); \
                 close it from the tray and launch again"
            );
            return;
        }
        // we own the overlay now; clear any stale handover request
        let _ = unsafe { ResetEvent(ev) };
        ev.0 as isize
    };

    // config-file state; read once now for startup-only decisions
    let cfg_path = config_path();
    let startup_cfg = cfg_path
        .as_ref()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .map(|t| parse_config(&t))
        .unwrap_or_default();
    let mut always_on_top = normalize_always_on_top(startup_cfg.always_on_top);
    let mut cfg_mtime: Option<std::time::SystemTime> = None;
    let mut last_cfg_check = std::time::Instant::now();
    let mut next_frame = std::time::Instant::now();
    let mut boot_warned = false;

    let event_loop = EventLoop::new().unwrap();
    let monitors: Vec<_> = event_loop.available_monitors().collect();

    // monitor selection: 0 or absent = all monitors (the hole roams across
    // them), N = confined to monitor N
    let mon_count = monitors.len();
    let sel_from_cfg = move |m: Option<usize>| -> Option<usize> {
        match m {
            Some(0) | None => None,
            Some(n) => {
                let i = n - 1;
                if i < mon_count {
                    Some(i)
                } else {
                    None
                }
            }
        }
    };
    let mut current_sel = sel_from_cfg(startup_cfg.monitor);

    // daily update check (config: check_updates = 0 opts out, read at startup)
    #[cfg(any(windows, target_os = "macos"))]
    let update_available: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    #[cfg(any(windows, target_os = "macos"))]
    if startup_cfg.check_updates.unwrap_or(1) != 0 {
        start_update_check(update_available.clone());
    }
    #[cfg(any(windows, target_os = "macos"))]
    let mut update_item: Option<tray_icon::menu::MenuItem> = None;

    // created at StartCause::Init inside the event loop, see build_tray docs
    #[cfg(any(windows, target_os = "macos"))]
    let mut tray: Option<Tray> = None;

    let mut state = match pollster::block_on(State::new(&event_loop, &monitors, current_sel)) {
        Ok(state) => state,
        Err(message) => {
            #[cfg(windows)]
            platform::windows::show_capture_exclusion_failure_message(&message);
            #[cfg(not(windows))]
            eprintln!("overlay setup failed: {message}");
            return;
        }
    };

    // apply the rest of the startup config and make hot-reload diff from it
    if let Some(i) = startup_cfg.preset {
        state.set_preset(i);
    }
    if let Some(v) = startup_cfg.size {
        state.set_size_level(nearest_size_level(v));
    }
    if let Some(v) = startup_cfg.drift_speed {
        state.drift_speed = v;
    }
    if let Some(v) = startup_cfg.drift_x {
        state.drift_x = v;
    }
    if let Some(v) = startup_cfg.drift_y {
        state.drift_y = v;
    }
    state.fps = normalize_fps(startup_cfg.fps.flatten());
    if let Some(v) = startup_cfg.idle_minutes {
        state.idle_minutes = v;
    }
    if let Some(v) = startup_cfg.spin {
        state.spin = v.clamp(0.0, 0.98);
    }
    if let (Some(x), Some(y)) = (startup_cfg.pin_x, startup_cfg.pin_y) {
        // pin coordinates are fractions of the roam box
        state.pinned_px = Some([
            state.roam_pos[0] + state.roam_size[0] * x.clamp(0.0, 1.0) as f64,
            state.roam_pos[1] + state.roam_size[1] * y.clamp(0.0, 1.0) as f64,
        ]);
    }
    // A recycle target must stay under the pointer throughout an OLE drag.
    // Existing pin_x/pin_y configuration still wins; otherwise pin the
    // black hole at its initial centre instead of allowing it to drift away.
    if state.pinned_px.is_none() {
        state.pinned_px = Some(state.center_px);
    }
    let mut prev_cfg = startup_cfg;

    #[cfg(windows)]
    let (platform_sender, platform_events) = platform::windows::event_channel();
    #[cfg(windows)]
    let mut drop_window = match platform::windows::DropWindow::new(platform_sender.clone()) {
        Ok(window) => Some(window),
        Err(error) => {
            log::error!("OLE drop target unavailable: {error}");
            None
        }
    };
    #[cfg(windows)]
    let cursor_gravity = match platform::windows::CursorGravityController::new() {
        Ok(controller) => Some(controller),
        Err(error) => {
            log::error!("cursor gravity unavailable: {error}");
            None
        }
    };
    #[cfg(windows)]
    let ctrl_double_tap = match platform::windows::CtrlDoubleTapController::new() {
        Ok(controller) => Some(controller),
        Err(error) => {
            log::error!("double-Ctrl placement unavailable: {error}");
            None
        }
    };
    #[cfg(windows)]
    let mut active_generation = 0u64;
    #[cfg(windows)]
    let mut black_hole_occluded = false;
    #[cfg(windows)]
    let mut last_occlusion_check = std::time::Instant::now() - OCCLUSION_CHECK_INTERVAL;

    // ui-side trackers for the event loop
    #[cfg_attr(not(any(windows, target_os = "macos")), allow(unused))]
    let mut tray_pinned_ui = state.pinned_px.is_some();

    // PrtScn clipboard fix state
    #[cfg(windows)]
    let mut fix_screenshots = startup_cfg.fix_screenshots.unwrap_or(1) != 0;
    #[cfg(windows)]
    let mut last_prtscn: Option<std::time::Instant> = None;
    #[cfg(windows)]
    let mut last_clip_seq: u32 =
        unsafe { windows::Win32::System::DataExchange::GetClipboardSequenceNumber() };
    // full virtual desktop bounds (all monitors), what PrtScn captures
    #[cfg(windows)]
    let (virtual_origin, virtual_size) = {
        let mut min = (i32::MAX, i32::MAX);
        let mut max = (i32::MIN, i32::MIN);
        for m in &monitors {
            let p = m.position();
            let s = m.size();
            min.0 = min.0.min(p.x);
            min.1 = min.1.min(p.y);
            max.0 = max.0.max(p.x + s.width as i32);
            max.1 = max.1.max(p.y + s.height as i32);
        }
        if monitors.is_empty() {
            ((0, 0), (1920u32, 1080u32))
        } else {
            (min, ((max.0 - min.0) as u32, (max.1 - min.1) as u32))
        }
    };

    event_loop.set_control_flow(ControlFlow::Poll);
    let run_result = event_loop.run(move |event, elwt| match event {
        // NSStatusItem must be created after NSApplication is running on
        // macOS; StartCause::Init is the first moment that is true.
        Event::NewEvents(winit::event::StartCause::Init) => {
            #[cfg(any(windows, target_os = "macos"))]
            {
                let mut labels = vec!["所有显示器".to_string()];
                labels.extend(
                    monitors
                        .iter()
                        .enumerate()
                        .map(|(i, m)| format!("{}: {}x{}", i + 1, m.size().width, m.size().height)),
                );
                let checked = match current_sel {
                    None => 0,
                    Some(i) => i + 1,
                };
                tray = Some(build_tray(
                    &labels,
                    checked,
                    state.size_level,
                    state.fps,
                    state.pinned_px.is_some(),
                    always_on_top,
                ));
            }
        }
        Event::WindowEvent { event, window_id } => {
            let Some(i) = state.panes.iter().position(|p| p.window.id() == window_id) else {
                return;
            };
            match event {
                WindowEvent::CloseRequested => elwt.exit(),
                WindowEvent::KeyboardInput {
                    event:
                        KeyEvent {
                            logical_key: Key::Named(NamedKey::Escape),
                            state: ElementState::Pressed,
                            ..
                        },
                    ..
                } => elwt.exit(),
                WindowEvent::Resized(new_size) => state.resize_pane(i, new_size),
                WindowEvent::RedrawRequested => {
                    state.update_pane(i);
                    match state.render_pane(i) {
                        Ok(()) => {}
                        Err(wgpu::SurfaceError::Lost | wgpu::SurfaceError::Outdated) => {
                            let device = &state.device;
                            let pane = &state.panes[i];
                            pane.surface.configure(device, &pane.config);
                        }
                        Err(wgpu::SurfaceError::OutOfMemory) => elwt.exit(),
                        Err(e) => eprintln!("render error: {e:?}"),
                    }
                }
                _ => {}
            }
        }
        Event::AboutToWait => {
            // a newer launch asked us to hand over the overlay
            #[cfg(windows)]
            {
                use windows::Win32::Foundation::HANDLE;
                use windows::Win32::System::Threading::WaitForSingleObject;
                if unsafe { WaitForSingleObject(HANDLE(quit_event as *mut _), 0) }.0 == 0 {
                    eprintln!("handover requested by a newer launch; exiting");
                    elwt.exit();
                }
            }
            #[cfg(windows)]
            if ctrl_double_tap
                .as_ref()
                .is_some_and(|controller| controller.take_triggered())
            {
                if let Some(point) = state.cursor_px() {
                    let pinned = state.clamp_roam(point);
                    state.center_px = pinned;
                    state.pinned_px = Some(pinned);
                }
            }
            state.tick_center();

            #[cfg(windows)]
            {
                while let Ok(event) = platform_events.try_recv() {
                    use platform::windows::PlatformEvent;
                    match event {
                        PlatformEvent::MoveRequested { point } => {
                            let pinned = state.clamp_roam(point);
                            state.center_px = pinned;
                            state.pinned_px = Some(pinned);
                        }
                        PlatformEvent::Dropped {
                            generation, paths, ..
                        } => {
                            active_generation = generation;
                            platform::windows::recycle_async(
                                generation,
                                paths,
                                platform_sender.clone(),
                            );
                        }
                        PlatformEvent::RecycleFinished(result)
                            if result.generation == active_generation =>
                        {
                            if result.succeeded {
                                log::info!(
                                    "moved {} item(s) to the Recycle Bin",
                                    result.paths.len()
                                );
                                if let Some(level) =
                                    state.absorb_successful_items(result.paths.len())
                                {
                                    if let Some(t) = &tray {
                                        check_tray_option(&t.sizes, level);
                                    }
                                }
                            } else {
                                log::error!(
                                    "recycle rejected for {} item(s): {}",
                                    result.paths.len(),
                                    result
                                        .message
                                        .as_deref()
                                        .unwrap_or("Windows Shell aborted the operation")
                                );
                                platform::windows::show_recycle_failure(&result);
                            }
                        }
                        PlatformEvent::RecycleFinished(_) => {}
                        PlatformEvent::DragEntered { .. }
                        | PlatformEvent::DragMoved { .. }
                        | PlatformEvent::DragLeft { .. } => {}
                    }
                }
            }

            #[cfg(windows)]
            if always_on_top {
                black_hole_occluded = false;
            } else if last_occlusion_check.elapsed() >= OCCLUSION_CHECK_INTERVAL {
                last_occlusion_check = std::time::Instant::now();
                let visible_radius = state.current_hole_radius() as f64
                    * state.primary_h
                    * OCCLUSION_RADIUS_MULTIPLIER;
                black_hole_occluded = platform::windows::is_black_hole_occluded(
                    state.center_px,
                    visible_radius,
                )
                .unwrap_or_else(|error| {
                    log::error!("window occlusion check failed: {error}");
                    true
                });
            }

            // Visibility state machine, per pane. This must live HERE,
            // not in the render path: a hidden window gets no WM_PAINT,
            // so a render-side reveal would deadlock into invisibility.
            //
            // booted:  that pane's first capture frame arrived (or 3s)
            // wanted:  always, or only after idle_minutes without input
            let waited = state.start.elapsed().as_secs_f32();
            let idle_mode = state.idle_minutes > 0.0;
            let screensaver_wants_visible =
                !idle_mode || idle_seconds() >= state.idle_minutes * 60.0;
            #[cfg(windows)]
            let occluded = black_hole_occluded;
            #[cfg(not(windows))]
            let occluded = false;
            let any_visible = state.panes.iter().any(|p| p.visible);
            for i in 0..state.panes.len() {
                let ready = { state.panes[i].shared.lock().unwrap().width > 0 };
                let booted = ready || waited > 3.0;
                if booted && !ready && !boot_warned {
                    boot_warned = true;
                    eprintln!(
                        "warning: no capture frame after {waited:.1}s - \
                             showing test pattern; check 'capture:' messages above"
                    );
                }
                let show =
                    should_show_overlay(screensaver_wants_visible, always_on_top, occluded, booted);
                if show && !state.panes[i].visible {
                    if idle_mode && !any_visible {
                        // grow in from nothing when appearing out of idle
                        state.appear_start = Some(std::time::Instant::now());
                    }
                    state.update_pane(i);
                    let _ = state.render_pane(i); // pre-paint while hidden
                    {
                        let pane = &mut state.panes[i];
                        #[cfg(not(windows))]
                        pane.window.set_visible(true);
                        // re-assert overlay traits after the hidden start
                        pane.window.set_outer_position(pane.mon_pos);
                        let _ = pane.window.request_inner_size(pane.mon_size);
                        pane.window.set_window_level(WindowLevel::AlwaysOnTop);
                    }
                    #[cfg(windows)]
                    if let Err(error) = platform::windows::set_taskbar_excluded_visibility(
                        &state.panes[i].window,
                        true,
                    )
                    {
                        for pane in &mut state.panes {
                            pane.window.set_visible(false);
                            pane.visible = false;
                        }
                        platform::windows::show_taskbar_exclusion_failure(&error);
                        elwt.exit();
                        return;
                    }
                    #[cfg(windows)]
                    if let Err(error) = platform::windows::verify_capture_exclusion(
                        &state.panes[i].window,
                        "post-show verification",
                    ) {
                        for pane in &mut state.panes {
                            pane.window.set_visible(false);
                            pane.visible = false;
                        }
                        platform::windows::show_capture_exclusion_failure(&error);
                        elwt.exit();
                        return;
                    }
                    state.panes[i].visible = true;
                } else if !show && state.panes[i].visible {
                    // any input dismisses the screensaver instantly
                    #[cfg(windows)]
                    if let Err(error) = platform::windows::set_taskbar_excluded_visibility(
                        &state.panes[i].window,
                        false,
                    ) {
                        for pane in &mut state.panes {
                            pane.window.set_visible(false);
                            pane.visible = false;
                        }
                        platform::windows::show_taskbar_exclusion_failure(&error);
                        elwt.exit();
                        return;
                    }
                    #[cfg(not(windows))]
                    state.panes[i].window.set_visible(false);
                    state.panes[i].visible = false;
                }
            }

            #[cfg(windows)]
            {
                let overlay_visible = state.panes.iter().any(|pane| pane.visible);
                if let Some(controller) = &cursor_gravity {
                    controller.set_suspended(platform::windows::DropWindow::is_dragging());
                    controller.set_field(
                        state.center_px,
                        state.current_hole_radius() as f64 * state.primary_h,
                        overlay_visible && state.pinned_px.is_some(),
                    );
                    state.cursor_snapshot = controller.snapshot();
                }
                if let Some(window) = &mut drop_window {
                    window.set_center(state.center_px);
                    window.set_enabled(state.pinned_px.is_some() && overlay_visible);
                }
            }

            // PrtScn clipboard fix: when a full-screen screenshot lands
            // on the clipboard shortly after PrtScn, composite the hole
            // into it (the capture exclusion keeps it out of the original)
            #[cfg(windows)]
            {
                use windows::Win32::System::DataExchange::GetClipboardSequenceNumber;
                use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_SNAPSHOT};
                let down = unsafe { GetAsyncKeyState(VK_SNAPSHOT.0 as i32) } as u16;
                if down & 0x8001 != 0 {
                    last_prtscn = Some(std::time::Instant::now());
                }
                let seq = unsafe { GetClipboardSequenceNumber() };
                if seq != last_clip_seq {
                    last_clip_seq = seq;
                    let recent = last_prtscn.is_some_and(|t| t.elapsed().as_secs_f32() < 10.0);
                    if fix_screenshots && recent && state.panes.iter().any(|p| p.visible) {
                        let shots: Vec<screenshot_fix::PaneShot> = state
                            .panes
                            .iter()
                            .enumerate()
                            .filter(|(_, p)| p.visible)
                            .map(|(i, p)| screenshot_fix::PaneShot {
                                pos: (p.mon_pos.x, p.mon_pos.y),
                                size: (p.mon_size.width, p.mon_size.height),
                                uniforms: state.pane_uniforms(i),
                            })
                            .collect();
                        for sh in &shots {
                            eprintln!(
                                "screenshot: pane at ({},{}) {}x{} center=({:.3},{:.3}) r={:.3}",
                                sh.pos.0,
                                sh.pos.1,
                                sh.size.0,
                                sh.size.1,
                                sh.uniforms.center[0],
                                sh.uniforms.center[1],
                                sh.uniforms.hole_radius
                            );
                        }
                        match screenshot_fix::try_fix(
                            &state.device,
                            &state.queue,
                            &state.pipeline,
                            &state.bind_group_layout,
                            &state.sampler,
                            state.format,
                            virtual_origin,
                            virtual_size,
                            &shots,
                        ) {
                            Ok(true) => {
                                eprintln!("screenshot: hole composited into the clipboard image");
                                // our own write bumped the sequence
                                last_clip_seq = unsafe { GetClipboardSequenceNumber() };
                                last_prtscn = None;
                            }
                            Ok(false) => {}
                            Err(e) => eprintln!("screenshot: fix failed: {e}"),
                        }
                    }
                }
            }

            // update-check result: surface it as the first menu entry
            #[cfg(any(windows, target_os = "macos"))]
            if update_item.is_none() {
                if let (Some(t), Some(ver)) = (&tray, update_available.lock().unwrap().clone()) {
                    let item = tray_icon::menu::MenuItem::new(
                        format!("发现新版本：{ver}"),
                        true,
                        None,
                    );
                    let _ = t.menu.insert(&item, 0);
                    let _ = t
                        .menu
                        .insert(&tray_icon::menu::PredefinedMenuItem::separator(), 1);
                    update_item = Some(item);
                }
            }
            // tray menu events arrive on a global channel; poll each tick
            #[cfg(any(windows, target_os = "macos"))]
            if let Some(t) = &tray {
                while let Ok(ev) = tray_icon::menu::MenuEvent::receiver().try_recv() {
                    if let Some(ui) = &update_item {
                        if ev.id == ui.id() {
                            open_url(RELEASES_URL);
                            continue;
                        }
                    }
                    if ev.id == t.quit_id {
                        elwt.exit();
                    } else if t
                        .always_on_top
                        .as_ref()
                        .is_some_and(|item| item.id() == &ev.id)
                    {
                        always_on_top = !always_on_top;
                        if let Some(item) = &t.always_on_top {
                            item.set_checked(always_on_top);
                        }
                        #[cfg(windows)]
                        {
                            black_hole_occluded = false;
                            last_occlusion_check =
                                std::time::Instant::now() - OCCLUSION_CHECK_INTERVAL;
                        }
                    } else if ev.id == t.open_cfg_id {
                        if let Some(path) = &cfg_path {
                            ensure_config_file(path);
                            #[cfg(windows)]
                            let _ = std::process::Command::new("notepad").arg(path).spawn();
                            #[cfg(target_os = "macos")]
                            let _ = std::process::Command::new("open")
                                .arg("-t")
                                .arg(path)
                                .spawn();
                        }
                    } else if let Some(idx) = t.presets.iter().position(|it| it.id() == &ev.id) {
                        state.set_preset(idx);
                        check_tray_option(&t.presets, idx);
                    } else if let Some(idx) = t.sizes.iter().position(|it| it.id() == &ev.id) {
                        state.set_size_level(idx);
                        check_tray_option(&t.sizes, idx);
                    } else if let Some(idx) = t.speeds.iter().position(|it| it.id() == &ev.id) {
                        state.drift_speed = SPEEDS[idx].1;
                        check_tray_option(&t.speeds, idx);
                    } else if let Some(idx) = t.fps.iter().position(|it| it.id() == &ev.id) {
                        state.fps = FPS_OPTS[idx].1;
                        check_tray_option(&t.fps, idx);
                    } else if let Some(idx) = t.idles.iter().position(|it| it.id() == &ev.id) {
                        state.idle_minutes = IDLE_OPTS[idx].1;
                        check_tray_option(&t.idles, idx);
                    } else if let Some(idx) = t.spins.iter().position(|it| it.id() == &ev.id) {
                        state.spin = SPIN_OPTS[idx].1;
                        check_tray_option(&t.spins, idx);
                    } else if let Some(idx) = t.positions.iter().position(|it| it.id() == &ev.id) {
                        state.pinned_px = if idx == 1 {
                            Some(state.center_px)
                        } else {
                            None
                        };
                        check_tray_option(&t.positions, idx);
                    } else if let Some(idx) = t.monitors.iter().position(|it| it.id() == &ev.id) {
                        let sel = if idx == 0 { None } else { Some(idx - 1) };
                        if sel != current_sel {
                            if let Err(message) = state.set_selection(elwt, &monitors, sel) {
                                #[cfg(windows)]
                                platform::windows::show_capture_exclusion_failure_message(&message);
                                #[cfg(not(windows))]
                                eprintln!("overlay setup failed: {message}");
                                elwt.exit();
                                return;
                            }
                            current_sel = sel;
                        }
                        check_tray_option(&t.monitors, idx);
                    }
                }
                // The placement gesture pins the hole; mirror that in the menu.
                let now_pinned = state.pinned_px.is_some();
                if now_pinned != tray_pinned_ui {
                    tray_pinned_ui = now_pinned;
                    for (j, it) in t.positions.iter().enumerate() {
                        it.set_checked((j == 1) == now_pinned);
                    }
                }
            }

            // config-file hot-reload: poll mtime ~1/s, apply only fields
            // whose value changed since the last read (so the tray keeps
            // authority over anything the file doesn't change)
            if last_cfg_check.elapsed().as_secs_f32() > 1.0 {
                last_cfg_check = std::time::Instant::now();
                if let Some(path) = &cfg_path {
                    if let Ok(modified) = std::fs::metadata(path).and_then(|m| m.modified()) {
                        if cfg_mtime != Some(modified) {
                            cfg_mtime = Some(modified);
                            if let Ok(text) = std::fs::read_to_string(path) {
                                let cfg = parse_config(&text);
                                if cfg.preset != prev_cfg.preset {
                                    if let Some(i) = cfg.preset {
                                        state.set_preset(i);
                                        #[cfg(any(windows, target_os = "macos"))]
                                        if let Some(t) = &tray {
                                            for (j, it) in t.presets.iter().enumerate() {
                                                it.set_checked(j == i);
                                            }
                                        }
                                    }
                                }
                                if cfg.size != prev_cfg.size {
                                    let level =
                                        cfg.size.map(nearest_size_level).unwrap_or_default();
                                    state.set_size_level(level);
                                    #[cfg(any(windows, target_os = "macos"))]
                                    if let Some(t) = &tray {
                                        check_tray_option(&t.sizes, level);
                                    }
                                }
                                if cfg.drift_speed != prev_cfg.drift_speed {
                                    state.drift_speed =
                                        cfg.drift_speed.unwrap_or(DEFAULT_DRIFT_SPEED);
                                }
                                if cfg.drift_x != prev_cfg.drift_x {
                                    state.drift_x = cfg.drift_x.unwrap_or(DEFAULT_DRIFT_X);
                                }
                                if cfg.drift_y != prev_cfg.drift_y {
                                    state.drift_y = cfg.drift_y.unwrap_or(DEFAULT_DRIFT_Y);
                                }
                                if cfg.fps != prev_cfg.fps {
                                    state.fps = normalize_fps(cfg.fps.flatten());
                                    #[cfg(any(windows, target_os = "macos"))]
                                    if let Some(t) = &tray {
                                        check_tray_option(
                                            &t.fps,
                                            fps_option_index(state.fps),
                                        );
                                    }
                                }
                                if cfg.always_on_top != prev_cfg.always_on_top {
                                    always_on_top =
                                        normalize_always_on_top(cfg.always_on_top);
                                    #[cfg(any(windows, target_os = "macos"))]
                                    if let Some(item) =
                                        tray.as_ref().and_then(|t| t.always_on_top.as_ref())
                                    {
                                        item.set_checked(always_on_top);
                                    }
                                    #[cfg(windows)]
                                    {
                                        black_hole_occluded = false;
                                        last_occlusion_check = std::time::Instant::now()
                                            - OCCLUSION_CHECK_INTERVAL;
                                    }
                                }
                                if cfg.idle_minutes != prev_cfg.idle_minutes {
                                    state.idle_minutes = cfg.idle_minutes.unwrap_or(0.0);
                                }
                                if cfg.spin != prev_cfg.spin {
                                    state.spin = cfg.spin.unwrap_or(0.0).clamp(0.0, 0.98);
                                }
                                if cfg.pin_x != prev_cfg.pin_x || cfg.pin_y != prev_cfg.pin_y {
                                    state.pinned_px = match (cfg.pin_x, cfg.pin_y) {
                                        (Some(x), Some(y)) => Some([
                                            state.roam_pos[0]
                                                + state.roam_size[0] * x.clamp(0.0, 1.0) as f64,
                                            state.roam_pos[1]
                                                + state.roam_size[1] * y.clamp(0.0, 1.0) as f64,
                                        ]),
                                        _ => None,
                                    };
                                }
                                #[cfg(windows)]
                                if cfg.fix_screenshots != prev_cfg.fix_screenshots {
                                    fix_screenshots = cfg.fix_screenshots.unwrap_or(1) != 0;
                                }
                                if cfg.monitor != prev_cfg.monitor {
                                    let sel = sel_from_cfg(cfg.monitor);
                                    if sel != current_sel {
                                        if let Err(message) =
                                            state.set_selection(elwt, &monitors, sel)
                                        {
                                            #[cfg(windows)]
                                            platform::windows::show_capture_exclusion_failure_message(
                                                &message,
                                            );
                                            #[cfg(not(windows))]
                                            eprintln!("overlay setup failed: {message}");
                                            elwt.exit();
                                            return;
                                        }
                                        current_sel = sel;
                                        #[cfg(any(windows, target_os = "macos"))]
                                        if let Some(t) = &tray {
                                            let checked = match current_sel {
                                                None => 0,
                                                Some(i) => i + 1,
                                            };
                                            for (j, it) in t.monitors.iter().enumerate() {
                                                it.set_checked(j == checked);
                                            }
                                        }
                                    }
                                }
                                prev_cfg = cfg;
                            }
                        }
                    }
                }
            }

            // Frame pacing: hidden -> low-power 0.5s idle polling (no
            // rendering); visible -> wake at the next 30/60 FPS deadline.
            let visible = state.panes.iter().any(|p| p.visible);
            if !visible {
                #[cfg(windows)]
                let hidden_wait = OCCLUSION_CHECK_INTERVAL;
                #[cfg(not(windows))]
                let hidden_wait = std::time::Duration::from_millis(500);
                elwt.set_control_flow(ControlFlow::WaitUntil(
                    std::time::Instant::now() + hidden_wait,
                ));
            } else {
                let now = std::time::Instant::now();
                if now >= next_frame {
                    next_frame = now + std::time::Duration::from_secs_f64(1.0 / state.fps as f64);
                    for p in state.panes.iter().filter(|p| p.visible) {
                        p.window.request_redraw();
                    }
                }
                elwt.set_control_flow(ControlFlow::WaitUntil(next_frame));
            }
        }
        _ => {}
    });
    run_result.unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_close(actual: f32, expected: f32) {
        assert!(
            (actual - expected).abs() < 0.000_001,
            "expected {expected}, got {actual}"
        );
    }

    #[test]
    fn size_growth_uses_requested_swallowed_item_thresholds() {
        let cases = [
            (0, 0),
            (1, 1),
            (2, 1),
            (3, 2),
            (4, 2),
            (5, 3),
            (9, 3),
            (10, 4),
            (19, 4),
            (20, 5),
            (usize::MAX, 5),
        ];
        for (total, expected) in cases {
            assert_eq!(size_level_for_total(total), expected);
        }
    }

    #[test]
    fn size_growth_has_six_requested_radii() {
        assert_eq!(SIZE_TIERS.len(), 6);
        for (level, multiplier) in [1.0, 1.25, 1.5, 1.75, 2.0, 4.0].into_iter().enumerate() {
            assert_close(size_radius(level), MIN_TRASH_SIZE * multiplier);
        }
    }

    #[test]
    fn size_growth_snaps_legacy_config_to_nearest_tier() {
        assert_eq!(nearest_size_level(0.011), 0);
        assert_eq!(nearest_size_level(0.014), 1);
        assert_eq!(nearest_size_level(0.018), 3);
        assert_eq!(nearest_size_level(1.0), 5);
    }

    #[test]
    fn size_growth_animation_uses_smooth_four_tenths_transition() {
        assert_close(animated_radius(1.0, 2.0, 0.0), 1.0);
        assert_close(animated_radius(1.0, 2.0, 0.2), 1.5);
        assert_close(animated_radius(1.0, 2.0, 0.4), 2.0);
        assert_close(animated_radius(1.0, 2.0, 2.0), 2.0);
    }

    #[test]
    fn swallowed_progress_caps_at_twenty_without_overflow() {
        assert_eq!(swallowed_progress_after_success(5, 8), (13, 4));
        assert_eq!(swallowed_progress_after_success(19, usize::MAX), (20, 5));
    }

    #[test]
    fn swallowed_progress_crosses_multiple_tiers_directly() {
        assert_eq!(swallowed_progress_after_success(0, 20), (20, 5));
    }

    #[test]
    fn swallowed_progress_manual_tiers_have_matching_start_counts() {
        assert_eq!(SIZE_TIERS.map(|tier| tier.threshold), [0, 1, 3, 5, 10, 20]);
    }

    #[test]
    fn tray_labels_are_chinese() {
        let labels = PRESETS
            .iter()
            .map(|preset| preset.0)
            .chain(SIZE_TIERS.iter().map(|tier| tier.label))
            .chain(SPEEDS.iter().map(|option| option.0))
            .chain(FPS_OPTS.iter().map(|option| option.0))
            .chain(IDLE_OPTS.iter().map(|option| option.0))
            .chain(SPIN_OPTS.iter().map(|option| option.0));
        for label in labels {
            assert!(
                label
                    .chars()
                    .any(|ch| ('\u{4e00}'..='\u{9fff}').contains(&ch)),
                "tray label is not Chinese: {label}"
            );
        }
    }

    #[test]
    fn fps_policy_only_allows_thirty_or_sixty() {
        assert_eq!(FPS_OPTS, [("30 帧", 30), ("60 帧", 60)]);
        assert_eq!(DEFAULT_FPS, 30);
        assert_eq!(normalize_fps(None), 30);
        assert_eq!(normalize_fps(Some(0)), 30);
        assert_eq!(normalize_fps(Some(30)), 30);
        assert_eq!(normalize_fps(Some(60)), 60);
        assert_eq!(normalize_fps(Some(120)), 30);
        assert_eq!(fps_option_index(30), 0);
        assert_eq!(fps_option_index(60), 1);
    }

    #[test]
    fn fps_config_distinguishes_absent_invalid_and_valid_values() {
        assert_eq!(parse_config("").fps, None);
        assert_eq!(parse_config("fps = -1").fps, Some(None));
        assert_eq!(parse_config("fps = nope").fps, Some(None));
        assert_eq!(parse_config("fps = 30").fps, Some(Some(30)));
        assert_eq!(parse_config("fps = 60").fps, Some(Some(60)));
    }

    #[test]
    fn always_on_top_defaults_off_and_only_one_enables_it() {
        assert_eq!(parse_config("").always_on_top, None);
        assert_eq!(parse_config("always_on_top = 0").always_on_top, Some(0));
        assert_eq!(parse_config("always_on_top = 1").always_on_top, Some(1));
        assert_eq!(parse_config("always_on_top = nope").always_on_top, None);
        assert!(!normalize_always_on_top(None));
        assert!(!normalize_always_on_top(Some(0)));
        assert!(normalize_always_on_top(Some(1)));
        assert!(!normalize_always_on_top(Some(2)));
    }

    #[test]
    fn visibility_policy_respects_occlusion_unless_always_on_top() {
        assert!(should_show_overlay(true, false, false, true));
        assert!(!should_show_overlay(true, false, true, true));
        assert!(should_show_overlay(true, true, true, true));
        assert!(!should_show_overlay(false, true, false, true));
        assert!(!should_show_overlay(true, true, false, false));
    }
}
