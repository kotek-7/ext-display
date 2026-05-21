use crate::evdi::{self, CapturedFrame, EvdiDisplay, EvdiEvent};
use eframe::egui;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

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
    display: Option<EvdiDisplay>,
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
            display: None,
            current_frame: None,
            texture: None,
            frame_times: VecDeque::new(),
            started_at: None,
            state_changed_at: now,
        }
    }
}

impl VirtualDisplayTest {
    pub fn start(&mut self) {
        if self.config.width < 640 || self.config.height < 360 {
            self.fail("解像度は 640x360 以上にしてください".to_owned());
            return;
        }

        match EvdiDisplay::create(&self.config) {
            Ok((display, message)) => {
                log::info!("{message}");
                self.status_message = message;
                self.capture_status = "EVDI framebuffer 待機中".to_owned();
                self.capture_metrics = CaptureMetrics::default();
                self.frame_times.clear();
                self.current_frame = None;
                self.texture = None;
                self.display = Some(display);
            }
            Err(message) => {
                self.fail(message);
                return;
            }
        }

        self.state = DisplayState::Starting;
        self.state_changed_at = Instant::now();
        self.last_error = None;
    }

    pub fn stop(&mut self) {
        self.display = None;
        self.status_message = "EVDI display を切断しました".to_owned();
        self.capture_status = "停止中".to_owned();
        self.capture_metrics = CaptureMetrics::default();
        self.frame_times.clear();
        log::info!("{}", self.status_message);

        self.state = DisplayState::Stopped;
        self.current_frame = None;
        self.texture = None;
        self.started_at = None;
        self.state_changed_at = Instant::now();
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
        let now = Instant::now();
        self.poll_display_events(ctx);

        if self.state == DisplayState::Starting
            && now.duration_since(self.state_changed_at) >= Duration::from_millis(650)
        {
            self.state = DisplayState::Running;
            self.started_at = Some(now);
            self.state_changed_at = now;
        }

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

    pub fn frame_size(&self) -> Option<[usize; 2]> {
        self.current_frame.as_ref().map(|frame| frame.size)
    }

    fn poll_display_events(&mut self, ctx: &egui::Context) {
        let Some(display) = self.display.as_mut() else {
            return;
        };

        let mut changed = false;
        let mut latest_frame = None;
        let mut frame_event_count = 0_u64;
        for event in display.drain_events() {
            match event {
                EvdiEvent::Status(message) => {
                    self.capture_status = message;
                    changed = true;
                }
                EvdiEvent::Frame(frame) => {
                    frame_event_count += 1;
                    latest_frame = Some(frame);
                    changed = true;
                }
                EvdiEvent::Error(message) => {
                    self.fail(message);
                    changed = true;
                }
                EvdiEvent::Stopped => {
                    if self.state != DisplayState::Stopped {
                        self.fail("EVDI worker が停止しました".to_owned());
                    }
                    changed = true;
                }
            }
        }

        if let Some(frame) = latest_frame {
            self.record_frame_metrics(&frame, frame_event_count.saturating_sub(1));
            self.current_frame = Some(frame);
            self.update_texture(ctx);
        }

        if changed {
            ctx.request_repaint();
        }
    }

    fn update_texture(&mut self, ctx: &egui::Context) {
        let Some(frame) = &self.current_frame else {
            return;
        };
        let image = egui::ColorImage::from_rgba_unmultiplied(frame.size, &frame.rgba);
        if let Some(texture) = self.texture.as_mut() {
            texture.set(image, egui::TextureOptions::LINEAR);
        } else {
            self.texture =
                Some(ctx.load_texture("evdi-frame", image, egui::TextureOptions::LINEAR));
        }
    }

    fn record_frame_metrics(&mut self, frame: &CapturedFrame, dropped_frames: u64) {
        let now = Instant::now();
        self.capture_metrics.total_frames += 1;
        self.capture_metrics.dropped_frames += dropped_frames;
        self.capture_metrics.request_latency = frame.request_latency;
        self.capture_metrics.grab_duration = frame.grab_duration;
        self.capture_metrics.convert_duration = frame.convert_duration;
        self.capture_metrics.ui_latency = now.duration_since(frame.captured_at);

        self.frame_times.push_back(now);
        let window = Duration::from_secs(1);
        while self
            .frame_times
            .front()
            .is_some_and(|frame_at| now.duration_since(*frame_at) > window)
        {
            self.frame_times.pop_front();
        }
        self.capture_metrics.fps = self.frame_times.len() as f32 / window.as_secs_f32();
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
        self.display = None;
    }
}
