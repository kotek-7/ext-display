//! 仮想ディスプレイのアプリ側状態管理。
//!
//! EVDI worker は別 thread で framebuffer を取得し、この module の dispatcher が
//! worker event を drain して UI preview 用 snapshot と配信用 latest frame に反映する。
//! 配信は egui の repaint に依存させず、`frame_source` から直接最新 frame を読む。

use crate::{
    evdi::{self, CapturedFrame, EvdiDisplay, EvdiEvent},
    profile,
};
use eframe::egui;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const PREVIEW_MAX_SIDE: usize = 960;
const PREVIEW_TARGET_FPS: u32 = 15;

/// UI と配信制御で扱う仮想ディスプレイの大まかな状態。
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

/// OS に提示する仮想ディスプレイの設定。
///
/// `width` / `height` / `refresh_rate` は EVDI の初期 buffer と
/// GStreamer pipeline の初期 caps に使う。実際の compositor 側 mode change が
/// 通知された場合は EVDI worker が capture buffer を作り直す。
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

/// EVDI 表示、preview texture、配信用 latest frame をまとめて管理する facade。
///
/// UI thread から直接 EVDI handle を触らない。`EvdiDisplay` は worker thread を持ち、
/// `VirtualDisplayTest` は dispatcher thread 経由で状態を同期する。
pub struct VirtualDisplayTest {
    pub state: DisplayState,
    pub config: VirtualDisplayConfig,
    pub last_error: Option<String>,
    pub status_message: String,
    pub capture_status: String,
    display: Arc<Mutex<Option<EvdiDisplay>>>,
    shared: Arc<Mutex<DisplaySnapshot>>,
    frame_source: Arc<Mutex<Option<CapturedFrame>>>,
    dispatcher_stop: Arc<AtomicBool>,
    dispatcher: Option<JoinHandle<()>>,
    current_frame: Option<CapturedFrame>,
    texture: Option<egui::TextureHandle>,
    last_texture_update_at: Option<Instant>,
    last_textured_frame_at: Option<Instant>,
    started_at: Option<Instant>,
    state_changed_at: Instant,
}

/// dispatcher が UI thread へ渡す軽量 snapshot。
///
/// `egui::TextureHandle` は UI thread 側の所有物なのでここには持たせず、
/// captured frame だけを渡して `sync_from_shared` で texture を更新する。
#[derive(Clone, Debug)]
struct DisplaySnapshot {
    state: DisplayState,
    last_error: Option<String>,
    status_message: String,
    capture_status: String,
    current_frame: Option<CapturedFrame>,
    started_at: Option<Instant>,
    state_changed_at: Option<Instant>,
}

impl Default for DisplaySnapshot {
    fn default() -> Self {
        Self {
            state: DisplayState::Stopped,
            last_error: None,
            status_message: "未接続".to_owned(),
            capture_status: "未開始".to_owned(),
            current_frame: None,
            started_at: None,
            state_changed_at: None,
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
            display: Arc::new(Mutex::new(None)),
            shared: Arc::new(Mutex::new(DisplaySnapshot::default())),
            frame_source: Arc::new(Mutex::new(None)),
            dispatcher_stop: Arc::new(AtomicBool::new(false)),
            dispatcher: None,
            current_frame: None,
            texture: None,
            last_texture_update_at: None,
            last_textured_frame_at: None,
            started_at: None,
            state_changed_at: now,
        }
    }
}

impl VirtualDisplayTest {
    /// EVDI device を接続し、event dispatcher を起動する。
    ///
    /// 成功すると OS からは外部モニタが接続されたように見える。停止時は
    /// `stop` または `Drop` により EVDI handle を閉じ、仮想モニタを切断する。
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
                self.last_texture_update_at = None;
                self.last_textured_frame_at = None;
                self.spawn_dispatcher(ctx.clone());
            }
            Err(message) => {
                self.fail(message);
                return;
            }
        }
    }

    /// EVDI display と dispatcher を停止する。
    ///
    /// module unload は行わない。仮想モニタの可視状態は EVDI handle の close と
    /// `evdi_disconnect` で制御する。
    pub fn stop(&mut self) {
        self.stop_dispatcher();
        if let Ok(mut slot) = self.display.lock() {
            *slot = None;
        }
        self.state = DisplayState::Stopped;
        self.status_message = "EVDI display を切断しました".to_owned();
        self.capture_status = "停止中".to_owned();
        self.current_frame = None;
        self.texture = None;
        self.last_texture_update_at = None;
        self.last_textured_frame_at = None;
        if let Ok(mut shared) = self.shared.lock() {
            *shared = DisplaySnapshot::default();
            shared.state = DisplayState::Stopped;
            shared.status_message = self.status_message.clone();
            shared.capture_status = self.capture_status.clone();
            shared.state_changed_at = Some(self.state_changed_at);
        }
        if let Ok(mut frame_source) = self.frame_source.lock() {
            *frame_source = None;
        }
        self.started_at = None;
        self.state_changed_at = Instant::now();
        self.last_error = None;
        log::info!("{}", self.status_message);
    }

    /// EVDI module と利用可能な card node の状態を確認する。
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

    /// UI tick ごとに background dispatcher の snapshot を取り込み、preview を更新する。
    ///
    /// capture と streaming の進行はここに依存しない。ここでは UI 表示と repaint 要求だけを扱う。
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

    /// WebRTC push worker が読む latest frame source を返す。
    ///
    /// `Arc<Mutex<Option<CapturedFrame>>>` には常に最新 frame だけを保持する。
    /// 古い frame を queue しないことで、配信遅延が積み上がらないようにする。
    pub fn frame_source_handle(&self) -> Arc<Mutex<Option<CapturedFrame>>> {
        Arc::clone(&self.frame_source)
    }

    pub fn frame_size(&self) -> Option<[usize; 2]> {
        self.current_frame.as_ref().map(|frame| frame.size)
    }

    fn sync_from_shared(&mut self, ctx: &egui::Context) {
        let _span = profile::span("display.sync_from_shared");
        let snapshot = self.shared.lock().ok().map(|shared| shared.clone());
        let Some(snapshot) = snapshot else {
            return;
        };

        self.state = snapshot.state;
        self.last_error = snapshot.last_error;
        self.status_message = snapshot.status_message;
        self.capture_status = snapshot.capture_status;
        self.started_at = snapshot.started_at;
        self.state_changed_at = snapshot.state_changed_at.unwrap_or_else(Instant::now);

        if self.current_frame.as_ref().map(|frame| frame.captured_at)
            != snapshot
                .current_frame
                .as_ref()
                .map(|frame| frame.captured_at)
        {
            self.current_frame = snapshot.current_frame;
        }

        if self.preview_update_due() {
            self.update_texture(ctx);
            if let Some(frame) = &self.current_frame {
                self.last_textured_frame_at = Some(frame.captured_at);
                self.last_texture_update_at = Some(Instant::now());
            }
            ctx.request_repaint();
        }
    }

    fn preview_update_due(&self) -> bool {
        let Some(frame) = &self.current_frame else {
            return false;
        };
        if self.last_textured_frame_at == Some(frame.captured_at) {
            return false;
        }
        let Some(updated_at) = self.last_texture_update_at else {
            return true;
        };
        updated_at.elapsed() >= Duration::from_secs_f32(1.0 / PREVIEW_TARGET_FPS as f32)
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
        let _span = profile::span("display.update_texture");
        let Some(frame) = &self.current_frame else {
            return;
        };
        let preview_size = preview_dimensions(frame.size, PREVIEW_MAX_SIDE);
        let image = if preview_size == frame.size {
            egui::ColorImage::from_rgba_unmultiplied(frame.size, &frame.rgba)
        } else {
            let _span = profile::span("display.downscale_preview");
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
    // EVDI worker の event queue は最新 frame 優先で間引かれる。
    // dispatcher も UI repaint の有無に関係なく一定周期で drain し、
    // stream worker が読む `frame_source` を更新し続ける。
    while !stop_flag.load(Ordering::Relaxed) {
        let now = Instant::now();
        let mut changed = false;
        let mut latest_frame = None;

        if let Ok(mut slot) = display.lock() {
            if let Some(display) = slot.as_mut() {
                let _span = profile::span("display.dispatcher.drain_events");
                for event in display.drain_events() {
                    match event {
                        EvdiEvent::Status(message) => {
                            if let Ok(mut snapshot) = shared.lock() {
                                snapshot.status_message = message;
                            }
                            changed = true;
                        }
                        EvdiEvent::Frame(frame) => {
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
                snapshot.current_frame = Some(frame);
                if let Ok(mut source) = frame_source.lock() {
                    let _span = profile::span("display.dispatcher.update_frame_source");
                    *source = snapshot.current_frame.clone();
                    profile::count("display.dispatcher.frame", 1);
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
