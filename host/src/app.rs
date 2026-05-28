use crate::display::{DisplayState, VirtualDisplayTest};
use crate::preview::draw_display_output;
use crate::stream::{StreamController, StreamMetrics, StreamMode};
use eframe::egui;
use std::time::{Duration, Instant};

const STREAM_TARGET_FPS: u32 = 30;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum PipelineStage {
    #[default]
    CaptureOnly,
    HandoffOnly,
    EncodeOnly,
    WebRtcOnly,
}

impl PipelineStage {
    fn label(self) -> &'static str {
        match self {
            Self::CaptureOnly => "1. capture only",
            Self::HandoffOnly => "2. latest handoff",
            Self::EncodeOnly => "3. encode only",
            Self::WebRtcOnly => "4. webrtc",
        }
    }
}

#[derive(Default)]
pub struct HostApp {
    test: VirtualDisplayTest,
    stream: StreamController,
    stage: PipelineStage,
    last_metrics_log_at: Option<Instant>,
}

impl eframe::App for HostApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.test.tick(&ctx);
        self.sync_stage(&ctx);
        self.log_runtime_metrics();
        if self.stream.is_active() {
            ctx.request_repaint_after(Duration::from_secs_f32(1.0 / STREAM_TARGET_FPS as f32));
        }
        if !matches!(
            self.test.state,
            DisplayState::Starting | DisplayState::Running
        ) && self.stream.is_active()
        {
            self.stream.stop();
        }

        egui::CentralPanel::default().show_inside(ui, |ui| {
            ui.horizontal(|ui| {
                ui.heading("Ext Display Host");
                ui.separator();
                status_badge(ui, self.test.state);
            });
            ui.separator();
            ui.add_space(8.0);

            ui.horizontal_top(|ui| {
                ui.allocate_ui_with_layout(
                    egui::vec2(310.0, ui.available_height()),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| {
                        settings_panel(ui, &mut self.test, &mut self.stream, &mut self.stage);
                    },
                );

                ui.separator();

                ui.allocate_ui_with_layout(
                    ui.available_size(),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| {
                        ui.heading("仮想出力");
                        ui.add_space(8.0);
                        draw_display_output(ui, &self.test);
                    },
                );
            });
        });
    }
}

impl Drop for HostApp {
    fn drop(&mut self) {
        self.stream.stop();
        if matches!(
            self.test.state,
            DisplayState::Starting | DisplayState::Running | DisplayState::Failed
        ) {
            self.test.stop();
        }
    }
}

impl HostApp {
    fn sync_stage(&mut self, _ctx: &egui::Context) {
        match self.stage {
            PipelineStage::CaptureOnly => {
                self.stream.set_source(None);
                if self.stream.is_active() {
                    self.stream.stop();
                }
            }
            PipelineStage::HandoffOnly => {
                self.stream.set_source(None);
                if self.stream.mode() != StreamMode::HandoffOnly {
                    self.stream.stop();
                    self.stream.start_handoff();
                }
            }
            PipelineStage::EncodeOnly => {
                self.stream
                    .set_source(Some(self.test.frame_source_handle()));
                if self.stream.mode() != StreamMode::EncodeOnly {
                    self.stream.stop();
                    self.stream.start_encode_only(&self.test.config);
                }
            }
            PipelineStage::WebRtcOnly => {
                self.stream
                    .set_source(Some(self.test.frame_source_handle()));
                if self.stream.mode() != StreamMode::Full {
                    self.stream.stop();
                    self.stream.start(&self.test.config);
                }
            }
        }
    }

    fn log_runtime_metrics(&mut self) {
        if !matches!(
            self.test.state,
            DisplayState::Starting | DisplayState::Running
        ) {
            self.last_metrics_log_at = None;
            return;
        }

        let now = Instant::now();
        if self
            .last_metrics_log_at
            .is_some_and(|logged_at| now.duration_since(logged_at) < Duration::from_secs(2))
        {
            return;
        }
        self.last_metrics_log_at = Some(now);

        let capture_age = self
            .test
            .current_frame()
            .map(|frame| now.duration_since(frame.captured_at));
        let stream_metrics = self.stream.metrics();
        let handoff_metrics = self.stream.handoff_metrics();
        let (stream_age, stream_fps, stream_frames, yuv_convert, push_total, stream_reused) =
            if let Some(metrics) = stream_metrics.as_ref() {
                (
                    metrics
                        .last_pushed_at
                        .map(|pushed_at| now.duration_since(pushed_at)),
                    metrics.push_fps,
                    metrics.pushed_frames,
                    metrics.convert_duration,
                    metrics.total_push_duration,
                    metrics.reused_frames,
                )
            } else if let Some(metrics) = handoff_metrics.as_ref() {
                (
                    metrics
                        .last_received_at
                        .map(|received_at| now.duration_since(received_at)),
                    metrics.received_fps,
                    metrics.received_frames,
                    Duration::ZERO,
                    Duration::ZERO,
                    0,
                )
            } else {
                (None, 0.0, 0, Duration::ZERO, Duration::ZERO, 0)
            };

        log::info!(
            "host metrics: state={} stage={} capture_frames={} capture_fps={:.1} capture_age={} stream_running={} stream_frames={} stream_fps={:.1} stream_age={} stream_target_fps={} stream_reused={} yuv_convert={} push_total={} capture_status={}",
            self.test.state.label(),
            self.stage.label(),
            self.test.capture_metrics.total_frames,
            self.test.capture_metrics.fps,
            format_optional_duration(capture_age),
            self.stream.is_active(),
            stream_frames,
            stream_fps,
            format_optional_duration(stream_age),
            STREAM_TARGET_FPS,
            stream_reused,
            format_duration_ms(yuv_convert),
            format_duration_ms(push_total),
            self.test.capture_status,
        );
    }
}

fn settings_panel(
    ui: &mut egui::Ui,
    test: &mut VirtualDisplayTest,
    stream: &mut StreamController,
    stage: &mut PipelineStage,
) {
    ui.heading("仮想ディスプレイテスト");
    ui.add_space(8.0);

    ui.label("表示名");
    ui.text_edit_singleline(&mut test.config.name);

    ui.add_space(10.0);
    ui.label("解像度");
    ui.horizontal(|ui| {
        ui.add(
            egui::DragValue::new(&mut test.config.width)
                .range(320..=7680)
                .speed(16),
        );
        ui.label("x");
        ui.add(
            egui::DragValue::new(&mut test.config.height)
                .range(180..=4320)
                .speed(16),
        );
    });

    ui.add(
        egui::Slider::new(&mut test.config.refresh_rate, 15..=144)
            .text("リフレッシュレート")
            .suffix(" Hz"),
    );
    ui.add(
        egui::Slider::new(&mut test.config.scale, 0.5..=3.0)
            .text("スケール")
            .step_by(0.25),
    );

    ui.add_space(10.0);
    ui.label("診断段階");
    egui::ComboBox::from_id_salt("pipeline-stage")
        .selected_text(stage.label())
        .show_ui(ui, |ui| {
            ui.selectable_value(
                stage,
                PipelineStage::CaptureOnly,
                PipelineStage::CaptureOnly.label(),
            );
            ui.selectable_value(
                stage,
                PipelineStage::HandoffOnly,
                PipelineStage::HandoffOnly.label(),
            );
            ui.selectable_value(
                stage,
                PipelineStage::EncodeOnly,
                PipelineStage::EncodeOnly.label(),
            );
            ui.selectable_value(
                stage,
                PipelineStage::WebRtcOnly,
                PipelineStage::WebRtcOnly.label(),
            );
        });

    if ui.button("環境チェック").clicked() {
        test.probe_display();
    }

    ui.add_space(16.0);
    ui.horizontal(|ui| {
        let can_start = matches!(test.state, DisplayState::Stopped | DisplayState::Failed);
        if ui
            .add_enabled(can_start, egui::Button::new("開始"))
            .clicked()
        {
            test.start(ui.ctx());
        }

        let can_stop = matches!(test.state, DisplayState::Starting | DisplayState::Running);
        if ui
            .add_enabled(can_stop, egui::Button::new("停止"))
            .clicked()
        {
            stream.stop();
            test.stop();
        }

        if ui.button("時間リセット").clicked() {
            test.reset_stats();
        }
    });

    if let Some(error) = &test.last_error {
        ui.add_space(10.0);
        ui.colored_label(egui::Color32::from_rgb(202, 70, 70), error);
    }

    ui.add_space(10.0);
    ui.label("状態詳細");
    ui.monospace(&test.status_message);
    ui.add_space(8.0);
    ui.label("キャプチャ");
    ui.monospace(&test.capture_status);

    ui.add_space(14.0);
    ui.separator();
    ui.add_space(10.0);
    ui.label("ブラウザ配信");
    ui.horizontal(|ui| {
        let can_start_stream = !matches!(stage, PipelineStage::CaptureOnly)
            && matches!(test.state, DisplayState::Starting | DisplayState::Running)
            && !stream.is_active();
        if ui
            .add_enabled(can_start_stream, egui::Button::new("配信開始"))
            .clicked()
        {
            match stage {
                PipelineStage::HandoffOnly => stream.start_handoff(),
                PipelineStage::EncodeOnly => stream.start_encode_only(&test.config),
                PipelineStage::WebRtcOnly => stream.start(&test.config),
                PipelineStage::CaptureOnly => {}
            }
        }

        if ui
            .add_enabled(stream.is_active(), egui::Button::new("配信停止"))
            .clicked()
        {
            stream.stop();
        }
    });

    if matches!(stage, PipelineStage::CaptureOnly) {
        ui.label("この段階では配信パスを無効化しています");
    } else if matches!(stage, PipelineStage::HandoffOnly) {
        ui.label("この段階では最新フレームの受け渡しだけを確認しています");
    } else if matches!(stage, PipelineStage::EncodeOnly) {
        ui.label("この段階ではエンコード負荷だけを確認しています");
    }
    ui.monospace(stream.status());
    if let Some(url) = stream.url() {
        ui.hyperlink_to(url.clone(), url);
    }
    if let Some(error) = stream.last_error() {
        ui.colored_label(egui::Color32::from_rgb(202, 70, 70), error);
    }
    if let Some(metrics) = stream.metrics() {
        ui.add_space(8.0);
        stream_stats_grid(ui, &metrics);
    }

    ui.add_space(18.0);
    ui.separator();
    ui.add_space(12.0);
    stats_grid(ui, test);
}

fn status_badge(ui: &mut egui::Ui, state: DisplayState) {
    let text = state.label();
    let color = state.color();
    egui::Frame::new()
        .fill(color.gamma_multiply(0.16))
        .stroke(egui::Stroke::new(1.0, color))
        .corner_radius(egui::CornerRadius::same(6))
        .inner_margin(egui::Margin::symmetric(8, 4))
        .show(ui, |ui| {
            ui.colored_label(color, text);
        });
}

fn stats_grid(ui: &mut egui::Ui, test: &VirtualDisplayTest) {
    egui::Grid::new("stats_grid")
        .num_columns(2)
        .spacing([16.0, 8.0])
        .show(ui, |ui| {
            stat_row(ui, "状態", test.state.label());
            stat_row(ui, "稼働時間", &format_duration(test.uptime()));
            if let Some(size) = test.frame_size() {
                stat_row(ui, "映像", &format!("{}x{}", size[0], size[1]));
            }
            if test.capture_metrics.total_frames > 0 {
                stat_row(
                    ui,
                    "capture fps",
                    &format!("{:.1}", test.capture_metrics.fps),
                );
                stat_row(
                    ui,
                    "request wait",
                    &format_millis(test.capture_metrics.request_latency),
                );
                stat_row(
                    ui,
                    "grab",
                    &format_millis(test.capture_metrics.grab_duration),
                );
                stat_row(
                    ui,
                    "rgba convert",
                    &format_millis(test.capture_metrics.convert_duration),
                );
                stat_row(
                    ui,
                    "UI latency",
                    &format_millis(test.capture_metrics.ui_latency),
                );
                stat_row(
                    ui,
                    "dropped",
                    &test.capture_metrics.dropped_frames.to_string(),
                );
            }
            stat_row(
                ui,
                "出力",
                &format!(
                    "{}x{} @ {}Hz",
                    test.config.width, test.config.height, test.config.refresh_rate
                ),
            );
        });
}

fn stream_stats_grid(ui: &mut egui::Ui, metrics: &StreamMetrics) {
    egui::Grid::new("stream_stats_grid")
        .num_columns(2)
        .spacing([16.0, 6.0])
        .show(ui, |ui| {
            stat_row(ui, "stream fps", &format!("{:.1}", metrics.push_fps));
            if let Some(size) = metrics.frame_size {
                stat_row(ui, "stream size", &format!("{}x{}", size[0], size[1]));
            }
            stat_row(ui, "stream frames", &metrics.pushed_frames.to_string());
            stat_row(ui, "yuv convert", &format_millis(metrics.convert_duration));
            stat_row(
                ui,
                "buffer copy",
                &format_millis(metrics.buffer_copy_duration),
            );
            stat_row(
                ui,
                "appsrc push",
                &format_millis(metrics.appsrc_push_duration),
            );
            stat_row(
                ui,
                "push total",
                &format_millis(metrics.total_push_duration),
            );
            if metrics.rebuilt_pipelines > 0 {
                stat_row(ui, "pipeline reset", &metrics.rebuilt_pipelines.to_string());
            }
            if metrics.reused_frames > 0 {
                stat_row(ui, "yuv reused", &metrics.reused_frames.to_string());
            }
        });
}

fn stat_row(ui: &mut egui::Ui, label: &str, value: &str) {
    ui.label(label);
    ui.monospace(value);
    ui.end_row();
}

fn format_duration(duration: Duration) -> String {
    let total_secs = duration.as_secs();
    let minutes = total_secs / 60;
    let seconds = total_secs % 60;
    format!("{minutes:02}:{seconds:02}")
}

fn format_millis(duration: Duration) -> String {
    format!("{:.1} ms", duration.as_secs_f64() * 1000.0)
}

fn format_duration_ms(duration: Duration) -> String {
    format!("{:.1}ms", duration.as_secs_f64() * 1000.0)
}

fn format_optional_duration(duration: Option<Duration>) -> String {
    duration
        .map(format_duration_ms)
        .unwrap_or_else(|| "none".to_owned())
}
