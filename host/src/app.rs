//! egui/eframe の UI 層。
//!
//! UI は仮想ディスプレイの開始/停止、WebRTC 配信の開始/停止、状態表示だけを担当する。
//! capture と stream push は background thread で進むため、ウィンドウが隠れて repaint が減っても
//! 配信が止まらない構成にしている。

use crate::control::{ControlCommand, ControlEndpoint, ControlRequest, ControlStatus};
use crate::display::{DisplayState, VirtualDisplayTest};
use crate::preview::draw_display_output;
use crate::stream::StreamController;
use eframe::egui;
use std::env;
use std::time::Duration;

const STREAM_TARGET_FPS: u32 = 30;

/// アプリ全体の UI state。
///
/// `VirtualDisplayTest` が EVDI capture と preview を、`StreamController` が browser 配信を持つ。
/// どちらも `Drop` で停止処理を行うが、アプリ終了時の順序を明確にするため `HostApp::drop` でも
/// 明示的に stop する。
#[derive(Default)]
pub struct HostApp {
    test: VirtualDisplayTest,
    stream: StreamController,
    control: Option<ControlEndpoint>,
    control_checked: bool,
    auto_start_checked: bool,
}

impl eframe::App for HostApp {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.step(ctx);
    }

    #[allow(deprecated)]
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.step(ctx);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.step(ui.ctx());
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
                        settings_panel(ui, &mut self.test, &mut self.stream);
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

impl HostApp {
    fn step(&mut self, ctx: &egui::Context) {
        self.ensure_control(ctx);
        self.ensure_auto_start(ctx);
        if self.control.is_some() {
            ctx.request_repaint_of(egui::ViewportId::ROOT);
            ctx.request_repaint_after_for(Duration::from_millis(50), egui::ViewportId::ROOT);
        }
        self.test.tick(ctx);
        self.stream
            .set_source(Some(self.test.frame_source_handle()));
        self.handle_control_commands(ctx);
        self.test.tick(ctx);
        self.stream
            .set_source(Some(self.test.frame_source_handle()));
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
        if env_flag("EXT_DISPLAY_AUTOSTREAM")
            && matches!(
                self.test.state,
                DisplayState::Starting | DisplayState::Running
            )
            && !self.stream.is_active()
        {
            self.stream.start(&self.test.config);
        }
        self.update_control_status();
    }

    fn ensure_control(&mut self, ctx: &egui::Context) {
        if self.control_checked {
            return;
        }
        self.control_checked = true;
        self.control = ControlEndpoint::start(ctx.clone());
        if let Some(control) = &self.control {
            log::info!("control API ready: {}", control.url());
        }
    }

    fn ensure_auto_start(&mut self, ctx: &egui::Context) {
        if self.auto_start_checked {
            return;
        }
        self.auto_start_checked = true;
        if env_flag("EXT_DISPLAY_AUTOSTART")
            && matches!(
                self.test.state,
                DisplayState::Stopped | DisplayState::Failed
            )
        {
            self.test.start(ctx);
            ctx.request_repaint();
        }
    }

    fn handle_control_commands(&mut self, ctx: &egui::Context) {
        let mut requests = Vec::new();
        if let Some(control) = &self.control {
            while let Some(request) = control.try_recv() {
                requests.push(request);
            }
        }

        for request in requests {
            self.handle_control_request(ctx, request);
        }
    }

    fn handle_control_request(&mut self, ctx: &egui::Context, request: ControlRequest) {
        match request.command {
            ControlCommand::DisplayStart => {
                if matches!(
                    self.test.state,
                    DisplayState::Stopped | DisplayState::Failed
                ) {
                    self.test.start(ctx);
                }
            }
            ControlCommand::DisplayStop => {
                self.stream.stop();
                self.test.stop();
            }
            ControlCommand::StreamStart => {
                if matches!(
                    self.test.state,
                    DisplayState::Starting | DisplayState::Running
                ) && !self.stream.is_active()
                {
                    self.stream.start(&self.test.config);
                }
            }
            ControlCommand::StreamStop => {
                self.stream.stop();
            }
            ControlCommand::Shutdown => {
                self.stream.stop();
                if matches!(
                    self.test.state,
                    DisplayState::Starting | DisplayState::Running | DisplayState::Failed
                ) {
                    self.test.stop();
                }
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }
        self.test.tick(ctx);
        self.stream
            .set_source(Some(self.test.frame_source_handle()));
        let status = self.build_control_status();
        if let Some(control) = &self.control {
            control.update_status(status.clone());
        }
        request.complete(status);
    }

    fn update_control_status(&self) {
        let Some(control) = &self.control else {
            return;
        };
        control.update_status(self.build_control_status());
    }

    fn build_control_status(&self) -> ControlStatus {
        ControlStatus {
            display_state: self.test.state.label().to_owned(),
            display_status: self.test.status_message.clone(),
            capture_status: self.test.capture_status.clone(),
            display_error: self.test.last_error.clone(),
            stream_active: self.stream.is_active(),
            stream_status: self.stream.status(),
            stream_url: self.stream.url(),
            stream_error: self.stream.last_error().map(ToOwned::to_owned),
            frame_size: self.test.frame_size(),
        }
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

fn settings_panel(ui: &mut egui::Ui, test: &mut VirtualDisplayTest, stream: &mut StreamController) {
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
        let can_start_stream = matches!(test.state, DisplayState::Starting | DisplayState::Running)
            && !stream.is_active();
        if ui
            .add_enabled(can_start_stream, egui::Button::new("配信開始"))
            .clicked()
        {
            stream.start(&test.config);
        }

        if ui
            .add_enabled(stream.is_active(), egui::Button::new("配信停止"))
            .clicked()
        {
            stream.stop();
        }
    });

    ui.monospace(stream.status());
    if let Some(url) = stream.url() {
        ui.hyperlink_to(url.clone(), url);
    }
    if let Some(error) = stream.last_error() {
        ui.colored_label(egui::Color32::from_rgb(202, 70, 70), error);
    }

    ui.add_space(18.0);
    ui.separator();
    ui.add_space(12.0);
    stats_grid(ui, test);
}

fn env_flag(name: &str) -> bool {
    env::var(name)
        .ok()
        .is_some_and(|value| matches!(value.as_str(), "1" | "true" | "yes" | "on"))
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
