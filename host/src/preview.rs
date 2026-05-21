use crate::display::{DisplayState, VirtualDisplayTest};
use eframe::egui;

pub fn draw_display_output(ui: &mut egui::Ui, test: &VirtualDisplayTest) {
    let available = ui.available_size_before_wrap();
    let aspect = test.config.width as f32 / test.config.height.max(1) as f32;
    let mut size = egui::vec2(available.x, available.x / aspect);

    if size.y > available.y {
        size.y = available.y;
        size.x = available.y * aspect;
    }

    size.x = size.x.max(320.0).min(available.x);
    size.y = size.y.max(180.0).min(available.y);

    let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
    let painter = ui.painter_at(rect);
    painter.rect_filled(
        rect,
        egui::CornerRadius::same(8),
        egui::Color32::from_rgb(18, 21, 25),
    );
    painter.rect_stroke(
        rect,
        egui::CornerRadius::same(8),
        egui::Stroke::new(1.0, border_color(test.state)),
        egui::StrokeKind::Inside,
    );

    if let Some(texture) = test.texture() {
        draw_texture(ui, rect, texture);
    } else {
        draw_status(&painter, rect.shrink(20.0), test);
    }
}

fn draw_texture(ui: &mut egui::Ui, rect: egui::Rect, texture: &egui::TextureHandle) {
    let painter = ui.painter_at(rect);
    let image_size = texture.size_vec2();
    let image_aspect = image_size.x / image_size.y.max(1.0);
    let rect_aspect = rect.width() / rect.height().max(1.0);

    let drawn = if image_aspect > rect_aspect {
        let height = rect.width() / image_aspect;
        egui::Rect::from_center_size(rect.center(), egui::vec2(rect.width(), height))
    } else {
        let width = rect.height() * image_aspect;
        egui::Rect::from_center_size(rect.center(), egui::vec2(width, rect.height()))
    };

    painter.image(
        texture.id(),
        drawn,
        egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0)),
        egui::Color32::WHITE,
    );
}

fn draw_status(painter: &egui::Painter, content: egui::Rect, test: &VirtualDisplayTest) {
    let title = match test.state {
        DisplayState::Stopped => "仮想出力は停止中",
        DisplayState::Starting => "仮想出力を準備中",
        DisplayState::Running => "キャプチャ待機中",
        DisplayState::Failed => "仮想出力の準備に失敗",
    };
    let detail = format!(
        "{}\n{}x{} @ {}Hz\n{}",
        test.config.name,
        test.config.width,
        test.config.height,
        test.config.refresh_rate,
        test.capture_status
    );

    painter.text(
        content.center_top() + egui::vec2(0.0, content.height() * 0.34),
        egui::Align2::CENTER_CENTER,
        title,
        egui::FontId::proportional(28.0),
        egui::Color32::from_rgb(232, 236, 240),
    );
    painter.text(
        content.center_top() + egui::vec2(0.0, content.height() * 0.52),
        egui::Align2::CENTER_CENTER,
        detail,
        egui::FontId::proportional(17.0),
        egui::Color32::from_rgb(176, 184, 194),
    );
}

fn border_color(state: DisplayState) -> egui::Color32 {
    match state {
        DisplayState::Stopped => egui::Color32::from_rgb(78, 86, 96),
        DisplayState::Starting => egui::Color32::from_rgb(208, 140, 32),
        DisplayState::Running => egui::Color32::from_rgb(46, 150, 86),
        DisplayState::Failed => egui::Color32::from_rgb(202, 70, 70),
    }
}
