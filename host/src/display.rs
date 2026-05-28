use crate::evdi::{self, CapturedFrame, EvdiDisplay, EvdiEvent};
use eframe::egui;
use std::collections::VecDeque;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const PREVIEW_MAX_SIDE: usize = 1280;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DisplayState {
    Stopped,
    Starting,
    Running,
    Failed,
}

impl DisplayState {
    pub fn label(self) -> &'static str {
        match self {
            Self::Stopped => "停止中",
            Self::Starting => "起動中",
            Self::Running => "動作中",
            Self::Failed => "エラー",
        }
    }

    pub fn color(self) -> egui::Color32 {
        match self {
            Self::Stopped => egui::Color32::from_rgb(112, 118, 128),
            Self::Starting => egui::Color32::from_rgb(208, 140, 32),
            Self::Running => egui::Color32::from_rgb(46, 150, 86),
            Self::Failed => egui::Color32::from_rgb(202, 70, 70),
        }
    }
}

#[derive(Clone, Debug)]
pub struct VirtualDisplayConfig {
    pub width: u32,
    pub height: u32,
    pub refresh_rate: u32,
    pub scale: f32,
    pub name: String,
}

impl Default for VirtualDisplayConfig {
    fn default() -> Self {
        Self {
            width: 1920,
            height: 1080,
            refresh_rate: 60,
            scale: 1.0,
            name: "Browser Display 1".to_owned(),
        }
    }
}

pub struct VirtualDisplayTest {
    pub state: DisplayState,
    pub config: VirtualDisplayConfig,
    pub last_error: Option<String>,
    pub status_message: String,
    pub capture_status: String,
    pub capture_metrics: CaptureMetrics,
    display: Arc<Mutex<Option<EvdiDisplay>>>,
    shared: Arc<Mutex<DisplaySnapshot>>,
    frame_source: Arc<Mutex<Option<CapturedFrame>>>,
    dispatcher_stop: Arc<AtomicBool>,
    dispatcher: Option<JoinHandle<()>>,
    current_frame: Option<CapturedFrame>,
    texture: Option<egui::TextureHandle>,
    frame_times: VecDeque<Instant>,
    started_at: Option<Instant>,
    state_changed_at: Instant,
}

#[derive(Clone, Debug, Default)]
pub struct CaptureMetrics {
    pub total_frames: u64,
    pub dropped_frames: u64,
    pub fps: f32,
    pub request_latency: Duration,
    pub grab_duration: Duration,
    pub convert_duration: Duration,
    pub ui_latency: Duration,
}

#[derive(Clone, Debug)]
struct DisplaySnapshot {
    state: DisplayState,
    last_error: Option<String>,
    status_message: String,
    capture_status: String,
    capture_metrics: CaptureMetrics,
    current_frame: Option<CapturedFrame>,
    started_at: Option<Instant>,
    state_changed_at: Option<Instant>,
    frame_times: VecDeque<Instant>,
}

impl Default for DisplaySnapshot {
    fn default() -> Self {
        Self {
            state: DisplayState::Stopped,
            last_error: None,
            status_message: "未接続".to_owned(),
            capture_status: "未開始".to_owned(),
            capture_metrics: CaptureMetrics::default(),
            current_frame: None,
            started_at: None,
            state_changed_at: None,
            frame_times: VecDeque::new(),
        }
    }
}

impl Default for VirtualDisplayTest {
    fn default() -> Self {
        let now = Instant::now();
        Self {
            state: DisplayState::Stopped,
            config: VirtualDisplayConfig::default(),
            last_error: None,
            status_message: "未接続".to_owned(),
            capture_status: "未開始".to_owned(),
            capture_metrics: CaptureMetrics::default(),
            display: Arc::new(Mutex::new(None)),
            shared: Arc::new(Mutex::new(DisplaySnapshot::default())),
            frame_source: Arc::new(Mutex::new(None)),
            dispatcher_stop: Arc::new(AtomicBool::new(false)),
            dispatcher: None,
            current_frame: None,
            texture: None,
            frame_times: VecDeque::new(),
            started_at: None,
            state_changed_at: now,
        }
    }
}

impl VirtualDisplayTest {
    pub fn start(&mut self, ctx: &egui::Context) {
        if self.config.width < 640 || self.config.height < 360 {
            self.fail("解像度は 640x360 以上にしてください".to_owned());
            return;
        }

        self.stop_dispatcher();

        match EvdiDisplay::create(&self.config, Some(ctx.clone())) {
            Ok((display, message)) => {
                log::info!("{message}");
                if let Ok(mut slot) = self.display.lock() {
                    *slot = Some(display);
                }
                if let Ok(mut shared) = self.shared.lock() {
                    *shared = DisplaySnapshot::default();
                    shared.status_message = message;
                    shared.capture_status = "EVDI framebuffer 待機中".to_owned();
                    shared.state = DisplayState::Starting;
                    shared.state_changed_at = Some(Instant::now());
                }
                if let Ok(mut frame_source) = self.frame_source.lock() {
                    *frame_source = None;
                }
                self.texture = None;
                self.current_frame = None;
                self.frame_times.clear();
                self.spawn_dispatcher(ctx.clone());
            }
            Err(message) => {
                self.fail(message);
                return;
            }
        }
    }

    pub fn stop(&mut self) {
        self.stop_dispatcher();
        if let Ok(mut slot) = self.display.lock() {
            *slot = None;
        }
        self.state = DisplayState::Stopped;
        self.status_message = "EVDI display を切断しました".to_owned();
        self.capture_status = "停止中".to_owned();
        self.capture_metrics = CaptureMetrics::default();
        self.current_frame = None;
        self.texture = None;
        if let Ok(mut frame_source) = self.frame_source.lock() {
            *frame_source = None;
        }
        self.started_at = None;
        self.frame_times.clear();
        self.state_changed_at = Instant::now();
        self.last_error = None;
        log::info!("{}", self.status_message);
    }

    pub fn reset_stats(&mut self) {
        self.started_at = if self.state == DisplayState::Running {
            Some(Instant::now())
        } else {
            None
        };
    }

    pub fn probe_display(&mut self) {
        self.status_message = match evdi::probe() {
            Ok(message) => {
                log::info!("{message}");
                message
            }
            Err(message) => {
                log::error!("{message}");
                message
            }
        };
    }

    pub fn tick(&mut self, ctx: &egui::Context) {
        self.sync_from_shared(ctx);

        if self.state == DisplayState::Running {
            let frame_interval =
                Duration::from_secs_f32(1.0 / self.config.refresh_rate.max(1) as f32);
            ctx.request_repaint_after(frame_interval);
        } else if self.state == DisplayState::Starting {
            ctx.request_repaint_after(Duration::from_millis(16));
        }
    }

    pub fn uptime(&self) -> Duration {
        self.started_at
            .map(|started_at| Instant::now().duration_since(started_at))
            .unwrap_or_default()
    }

    pub fn texture(&self) -> Option<&egui::TextureHandle> {
        self.texture.as_ref()
    }

    pub fn current_frame(&self) -> Option<&CapturedFrame> {
        self.current_frame.as_ref()
    }

    pub fn frame_source_handle(&self) -> Arc<Mutex<Option<CapturedFrame>>> {
        Arc::clone(&self.frame_source)
    }

    pub fn frame_size(&self) -> Option<[usize; 2]> {
        self.current_frame.as_ref().map(|frame| frame.size)
    }

    fn sync_from_shared(&mut self, ctx: &egui::Context) {
        let snapshot = self.shared.lock().ok().map(|shared| shared.clone());
        let Some(snapshot) = snapshot else {
            return;
        };

        self.state = snapshot.state;
        self.last_error = snapshot.last_error;
        self.status_message = snapshot.status_message;
        self.capture_status = snapshot.capture_status;
        self.capture_metrics = snapshot.capture_metrics;
        self.started_at = snapshot.started_at;
        self.state_changed_at = snapshot.state_changed_at.unwrap_or_else(Instant::now);

        if self.current_frame.as_ref().map(|frame| frame.captured_at)
            != snapshot
                .current_frame
                .as_ref()
                .map(|frame| frame.captured_at)
        {
            self.current_frame = snapshot.current_frame;
            self.update_texture(ctx);
            ctx.request_repaint();
        }
    }

    fn spawn_dispatcher(&mut self, repaint_ctx: egui::Context) {
        let display = Arc::clone(&self.display);
        let shared = Arc::clone(&self.shared);
        let frame_source = Arc::clone(&self.frame_source);
        let stop_flag = Arc::clone(&self.dispatcher_stop);
        self.dispatcher = Some(thread::spawn(move || {
            run_display_dispatcher(display, shared, frame_source, stop_flag, repaint_ctx);
        }));
    }

    fn stop_dispatcher(&mut self) {
        self.dispatcher_stop.store(true, Ordering::Relaxed);
        if let Some(join) = self.dispatcher.take() {
            if let Err(error) = join.join() {
                log::warn!("display dispatcher join failed: {error:?}");
            }
        }
        self.dispatcher_stop.store(false, Ordering::Relaxed);
    }

    fn update_texture(&mut self, ctx: &egui::Context) {
        let Some(frame) = &self.current_frame else {
            return;
        };
        let preview_size = preview_dimensions(frame.size, PREVIEW_MAX_SIDE);
        let image = if preview_size == frame.size {
            egui::ColorImage::from_rgba_unmultiplied(frame.size, &frame.rgba)
        } else {
            let preview = downscale_rgba_nearest(&frame.rgba, frame.size, preview_size);
            egui::ColorImage::from_rgba_unmultiplied(preview_size, &preview)
        };
        if let Some(texture) = self.texture.as_mut() {
            texture.set(image, egui::TextureOptions::LINEAR);
        } else {
            self.texture =
                Some(ctx.load_texture("evdi-frame", image, egui::TextureOptions::LINEAR));
        }
    }

    fn fail(&mut self, message: String) {
        log::error!("{message}");
        self.state = DisplayState::Failed;
        self.last_error = Some(message);
        self.started_at = None;
        self.state_changed_at = Instant::now();
    }
}

impl Drop for VirtualDisplayTest {
    fn drop(&mut self) {
        self.stop_dispatcher();
        if let Ok(mut slot) = self.display.lock() {
            *slot = None;
        }
    }
}

fn run_display_dispatcher(
    display: Arc<Mutex<Option<EvdiDisplay>>>,
    shared: Arc<Mutex<DisplaySnapshot>>,
    frame_source: Arc<Mutex<Option<CapturedFrame>>>,
    stop_flag: Arc<AtomicBool>,
    repaint_ctx: egui::Context,
) {
    while !stop_flag.load(Ordering::Relaxed) {
        let now = Instant::now();
        let mut changed = false;
        let mut latest_frame = None;
        let mut frame_event_count = 0_u64;

        if let Ok(mut slot) = display.lock() {
            if let Some(display) = slot.as_mut() {
                for event in display.drain_events() {
                    match event {
                        EvdiEvent::Status(message) => {
                            if let Ok(mut snapshot) = shared.lock() {
                                snapshot.status_message = message;
                            }
                            changed = true;
                        }
                        EvdiEvent::Frame(frame) => {
                            frame_event_count += 1;
                            latest_frame = Some(frame);
                            changed = true;
                        }
                        EvdiEvent::Error(message) => {
                            if let Ok(mut snapshot) = shared.lock() {
                                snapshot.state = DisplayState::Failed;
                                snapshot.last_error = Some(message.clone());
                                snapshot.status_message = message.clone();
                                snapshot.started_at = None;
                                snapshot.state_changed_at = Some(Instant::now());
                            }
                            changed = true;
                        }
                        EvdiEvent::Stopped => {
                            if let Ok(mut snapshot) = shared.lock() {
                                snapshot.state = DisplayState::Stopped;
                                snapshot.status_message = "EVDI worker が停止しました".to_owned();
                                snapshot.started_at = None;
                                snapshot.state_changed_at = Some(Instant::now());
                            }
                            changed = true;
                        }
                    }
                }
            }
        }

        if let Ok(mut snapshot) = shared.lock() {
            if snapshot.state == DisplayState::Starting
                && snapshot.state_changed_at.is_some_and(|changed_at| {
                    now.duration_since(changed_at) >= Duration::from_millis(650)
                })
            {
                snapshot.state = DisplayState::Running;
                snapshot.started_at = Some(now);
                snapshot.state_changed_at = Some(now);
                changed = true;
            }

            if let Some(frame) = latest_frame {
                record_shared_frame_metrics(
                    &mut snapshot,
                    &frame,
                    frame_event_count.saturating_sub(1),
                );
                snapshot.current_frame = Some(frame);
                if let Ok(mut source) = frame_source.lock() {
                    *source = snapshot.current_frame.clone();
                }
                changed = true;
            }
        }

        if changed {
            repaint_ctx.request_repaint();
        }

        thread::sleep(Duration::from_millis(16));
    }
}

fn record_shared_frame_metrics(
    snapshot: &mut DisplaySnapshot,
    frame: &CapturedFrame,
    dropped_frames: u64,
) {
    let now = Instant::now();
    snapshot.capture_metrics.total_frames += 1;
    snapshot.capture_metrics.dropped_frames += dropped_frames;
    snapshot.capture_metrics.request_latency = frame.request_latency;
    snapshot.capture_metrics.grab_duration = frame.grab_duration;
    snapshot.capture_metrics.convert_duration = frame.convert_duration;
    snapshot.capture_metrics.ui_latency = now.duration_since(frame.captured_at);

    snapshot.frame_times.push_back(now);
    let window = Duration::from_secs(1);
    while snapshot
        .frame_times
        .front()
        .is_some_and(|frame_at| now.duration_since(*frame_at) > window)
    {
        snapshot.frame_times.pop_front();
    }
    snapshot.capture_metrics.fps = snapshot.frame_times.len() as f32 / window.as_secs_f32();
}

fn preview_dimensions(size: [usize; 2], max_side: usize) -> [usize; 2] {
    let width = size[0].max(1);
    let height = size[1].max(1);
    let longest_side = width.max(height);
    if longest_side <= max_side {
        return [width, height];
    }

    let scaled_width = width.saturating_mul(max_side) / longest_side;
    let scaled_height = height.saturating_mul(max_side) / longest_side;
    [scaled_width.max(1), scaled_height.max(1)]
}

fn downscale_rgba_nearest(source: &[u8], src_size: [usize; 2], dst_size: [usize; 2]) -> Vec<u8> {
    let src_width = src_size[0].max(1);
    let src_height = src_size[1].max(1);
    let dst_width = dst_size[0].max(1);
    let dst_height = dst_size[1].max(1);
    let mut rgba = vec![0_u8; dst_width * dst_height * 4];

    for y in 0..dst_height {
        let src_y = y.saturating_mul(src_height) / dst_height;
        for x in 0..dst_width {
            let src_x = x.saturating_mul(src_width) / dst_width;
            let src_index = (src_y * src_width + src_x) * 4;
            let dst_index = (y * dst_width + x) * 4;
            rgba[dst_index..dst_index + 4].copy_from_slice(&source[src_index..src_index + 4]);
        }
    }

    rgba
}
