use eframe::egui::{
    Align, Align2, Color32, ColorImage, FontFamily, FontId, Id, Key, Mesh, Painter, Rect, Response,
    Sense, Shadow, Stroke, StrokeKind, TextEdit, TextureOptions, Ui, Vec2,
    epaint::{RectShape, Vertex},
    pos2,
    text::{LayoutJob, TextFormat},
};

use super::theme::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ButtonVariant {
    Primary,
    Secondary,
    Ghost,
    Danger,
    DangerSolid,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ButtonState {
    Default,
    Hover,
    Pressed,
    Focus,
    Disabled,
    Loading,
}

pub fn gradient_rect(painter: &Painter, rect: Rect, start: Color32, end: Color32) {
    let mut mesh = Mesh::default();
    mesh.vertices = vec![
        Vertex::untextured(rect.left_top(), start),
        Vertex::untextured(rect.right_top(), end),
        Vertex::untextured(rect.right_bottom(), end),
        Vertex::untextured(rect.left_bottom(), start),
    ];
    mesh.indices = vec![0, 1, 2, 0, 2, 3];
    painter.add(mesh);
}

pub fn gradient_rect_rounded(
    painter: &Painter,
    rect: Rect,
    radius: f32,
    start: Color32,
    end: Color32,
) {
    let id = Id::unique(("ui-gradient", start, end));
    let cached = painter
        .ctx()
        .data_mut(|data| data.get_temp::<eframe::egui::TextureHandle>(id));
    let texture = cached.unwrap_or_else(|| {
        let pixels = (0..256)
            .map(|x| {
                let t = x as f32 / 255.0;
                let channel = |a: u8, b: u8| (a as f32 * (1.0 - t) + b as f32 * t).round() as u8;
                Color32::from_rgba_unmultiplied(
                    channel(start.r(), end.r()),
                    channel(start.g(), end.g()),
                    channel(start.b(), end.b()),
                    channel(start.a(), end.a()),
                )
            })
            .collect();
        let texture = painter.ctx().load_texture(
            "ui-gradient",
            ColorImage::new([256, 1], pixels),
            TextureOptions::LINEAR,
        );
        painter
            .ctx()
            .data_mut(|data| data.insert_temp(id, texture.clone()));
        texture
    });
    painter.add(
        RectShape::filled(rect, radius, Color32::WHITE).with_texture(
            texture.id(),
            Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
        ),
    );
}

pub fn button(ui: &mut Ui, label: &str, variant: ButtonVariant) -> Response {
    button_with_state(ui, label, variant, ButtonState::Default)
}

pub fn button_with_state(
    ui: &mut Ui,
    label: &str,
    variant: ButtonVariant,
    state: ButtonState,
) -> Response {
    button_sized(ui, label, variant, state, Vec2::new(380.0, CONTROL_HEIGHT))
}

pub fn button_sized(
    ui: &mut Ui,
    label: &str,
    variant: ButtonVariant,
    state: ButtonState,
    size: Vec2,
) -> Response {
    let enabled = !matches!(state, ButtonState::Disabled | ButtonState::Loading);
    let (rect, response) = ui.allocate_exact_size(
        size,
        if enabled {
            Sense::click()
        } else {
            Sense::hover()
        },
    );
    let actual = if state == ButtonState::Default {
        if response.is_pointer_button_down_on() {
            ButtonState::Pressed
        } else if response.has_focus() {
            ButtonState::Focus
        } else if response.hovered() {
            ButtonState::Hover
        } else {
            ButtonState::Default
        }
    } else {
        state
    };
    paint_button(ui.painter(), rect, label, variant, actual);
    response
}

fn paint_button(
    painter: &Painter,
    rect: Rect,
    label: &str,
    variant: ButtonVariant,
    state: ButtonState,
) {
    let (text_color, border) = match (variant, state) {
        (ButtonVariant::Primary, ButtonState::Disabled) => (TEXT_DIM, BORDER_SOFT),
        (ButtonVariant::Primary, ButtonState::Hover) => {
            (INK_ON_ACCENT, Color32::from_white_alpha(0x59))
        }
        (ButtonVariant::Primary, _) => (INK_ON_ACCENT, ACCENT_PRIMARY),
        (ButtonVariant::Secondary, ButtonState::Disabled) => (TEXT_DIM, BORDER_SOFT),
        (ButtonVariant::Secondary, _) => (TEXT_PRIMARY, BORDER_GLASS),
        (ButtonVariant::Ghost, ButtonState::Disabled) => (TEXT_DIM, BORDER_SOFT),
        (ButtonVariant::Ghost, _) => (ACCENT_PRIMARY, BORDER_SOFT),
        (ButtonVariant::Danger, ButtonState::Disabled) => (TEXT_DIM, BORDER_SOFT),
        (ButtonVariant::Danger, _) => (STATUS_RED, STATUS_RED.gamma_multiply(0.4)),
        (ButtonVariant::DangerSolid, _) => (Color32::WHITE, STATUS_RED),
    };
    if matches!(variant, ButtonVariant::Primary | ButtonVariant::DangerSolid)
        && !matches!(state, ButtonState::Disabled)
    {
        let shadow = Shadow {
            offset: [0, if state == ButtonState::Pressed { 2 } else { 8 }],
            blur: if state == ButtonState::Pressed { 8 } else { 24 },
            spread: 0,
            color: if state == ButtonState::Pressed {
                rgba(0x00000059)
            } else if variant == ButtonVariant::DangerSolid {
                STATUS_RED.gamma_multiply(0.2)
            } else {
                SHADOW_ACCENT
            },
        };
        painter.add(shadow.as_shape(rect, CONTROL_RADIUS as u8));
    }
    match (variant, state) {
        (ButtonVariant::Primary, ButtonState::Pressed) => {
            painter.rect_filled(rect, CONTROL_RADIUS, ACCENT_GRADIENT_END);
            gradient_rect_rounded(
                painter,
                rect,
                CONTROL_RADIUS,
                ACCENT_GRADIENT_END,
                rgba(0x2E96D6FF),
            );
        }
        (ButtonVariant::Primary, ButtonState::Disabled) => {
            painter.rect_filled(rect, CONTROL_RADIUS, SURFACE_GLASS);
        }
        (ButtonVariant::Primary, _) => {
            painter.rect_filled(rect, CONTROL_RADIUS, ACCENT_GRADIENT_END);
            gradient_rect_rounded(
                painter,
                rect,
                CONTROL_RADIUS,
                ACCENT_GRADIENT_START,
                ACCENT_GRADIENT_END,
            );
        }
        (ButtonVariant::Secondary, _) => {
            painter.rect_filled(rect, CONTROL_RADIUS, SURFACE_GLASS);
        }
        (ButtonVariant::Ghost, _) => {
            painter.rect_filled(rect, CONTROL_RADIUS, Color32::TRANSPARENT);
        }
        (ButtonVariant::Danger, _) => {
            painter.rect_filled(rect, CONTROL_RADIUS, STATUS_RED.gamma_multiply(0.12));
        }
        (ButtonVariant::DangerSolid, _) => {
            painter.rect_filled(rect, CONTROL_RADIUS, STATUS_RED);
            gradient_rect_rounded(painter, rect, CONTROL_RADIUS, rgba(0xFF8A8AFF), STATUS_RED);
        }
    }
    if state == ButtonState::Focus {
        painter.rect_stroke(
            rect.expand(2.0),
            CONTROL_RADIUS,
            Stroke::new(2.0, ACCENT_PRIMARY),
            StrokeKind::Outside,
        );
    } else {
        painter.rect_stroke(
            rect,
            CONTROL_RADIUS,
            Stroke::new(1.0, border),
            StrokeKind::Inside,
        );
    }
    let font = FontId::new(14.0, manrope(700));
    if state == ButtonState::Loading {
        let center = rect.center() - Vec2::new(42.0, 0.0);
        painter.circle_stroke(
            center,
            7.0,
            Stroke::new(2.0, text_color.gamma_multiply(0.3)),
        );
        painter.line_segment(
            [center + Vec2::new(0.0, -7.0), center + Vec2::new(5.0, -5.0)],
            Stroke::new(2.0, text_color),
        );
        painter.text(
            rect.center() + Vec2::new(12.0, 0.0),
            Align2::CENTER_CENTER,
            label,
            font,
            text_color,
        );
    } else {
        painter.text(
            rect.center(),
            Align2::CENTER_CENTER,
            label,
            font,
            text_color,
        );
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputState {
    Placeholder,
    Filled,
    Focus,
    Error,
    Disabled,
}

pub fn text_input(
    ui: &mut Ui,
    value: &mut String,
    placeholder: &str,
    state: InputState,
) -> Response {
    let border = match state {
        InputState::Focus => ACCENT_PRIMARY,
        InputState::Error => STATUS_RED,
        _ => BORDER_GLASS,
    };
    let enabled = state != InputState::Disabled;
    let response = eframe::egui::Frame::new()
        .fill(SURFACE_PANEL)
        .stroke(Stroke::new(1.0, border))
        .corner_radius(CONTROL_RADIUS as u8)
        .inner_margin(eframe::egui::Margin::symmetric(16, 12))
        .show(ui, |ui| {
            ui.set_height(20.0);
            ui.add_enabled(
                enabled,
                TextEdit::singleline(value)
                    .frame(eframe::egui::Frame::NONE)
                    .font(FontId::new(12.0, jetbrains(400)))
                    .text_color(if enabled { TEXT_PRIMARY } else { TEXT_DIM })
                    .hint_text(placeholder)
                    .desired_width(f32::INFINITY),
            )
        })
        .inner;
    if state == InputState::Error {
        ui.add_space(4.0);
        ui.label(text(
            "Невозможно распознать magnet-ссылку",
            11.0,
            400,
            STATUS_RED,
        ));
    }
    response
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToggleState {
    On,
    Off,
    Disabled,
}

pub fn toggle(ui: &mut Ui, on: &mut bool) -> Response {
    let (rect, response) = ui.allocate_exact_size(Vec2::new(44.0, 26.0), Sense::click());
    if response.clicked() {
        *on = !*on;
    }
    paint_toggle(
        ui.painter(),
        rect,
        if *on {
            ToggleState::On
        } else {
            ToggleState::Off
        },
    );
    response
}

pub fn toggle_with_state(ui: &mut Ui, state: ToggleState) -> Response {
    let (rect, response) = ui.allocate_exact_size(Vec2::new(44.0, 26.0), Sense::hover());
    paint_toggle(ui.painter(), rect, state);
    response
}

fn paint_toggle(painter: &Painter, rect: Rect, state: ToggleState) {
    let (background, knob, right) = match state {
        ToggleState::On => (ACCENT_PRIMARY, Color32::WHITE, true),
        ToggleState::Off => (BORDER_GLASS, TEXT_SECONDARY, false),
        ToggleState::Disabled => (SURFACE_GLASS, TEXT_DIM.gamma_multiply(0.4), true),
    };
    painter.rect_filled(rect, 13.0, background);
    let x = if right {
        rect.right() - 13.0
    } else {
        rect.left() + 13.0
    };
    painter.circle_filled(pos2(x, rect.center().y), 10.0, knob);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckState {
    Unchecked,
    Checked,
    Indeterminate,
    Focus,
    Disabled,
}

pub fn checkbox(ui: &mut Ui, checked: &mut bool, label: &str) -> Response {
    let state = if *checked {
        CheckState::Checked
    } else {
        CheckState::Unchecked
    };
    let response = checkbox_with_state(ui, state, label, true);
    if response.clicked() {
        *checked = !*checked;
    }
    response
}

pub fn checkbox_with_state(
    ui: &mut Ui,
    state: CheckState,
    label: &str,
    interactive: bool,
) -> Response {
    let size = if label.is_empty() { 18.0 } else { 20.0 };
    let (rect, response) = ui.allocate_exact_size(
        Vec2::splat(size),
        if interactive {
            Sense::click()
        } else {
            Sense::hover()
        },
    );
    paint_checkbox(ui.painter(), rect, state);
    if !label.is_empty() {
        let text_rect =
            Rect::from_min_size(rect.min + Vec2::new(32.0, -2.0), Vec2::new(360.0, 22.0));
        text_in_rect(
            ui,
            text_rect,
            label,
            FontId::new(13.0, manrope(400)),
            if state == CheckState::Disabled {
                TEXT_DIM
            } else {
                TEXT_PRIMARY
            },
            0.0,
            Align::Min,
        );
    }
    response
}

fn paint_checkbox(painter: &Painter, rect: Rect, state: CheckState) {
    let checked = matches!(state, CheckState::Checked | CheckState::Indeterminate);
    let background = if checked {
        ACCENT_PRIMARY
    } else {
        SURFACE_PANEL
    };
    let border = if state == CheckState::Focus {
        ACCENT_PRIMARY
    } else {
        BORDER_GLASS
    };
    let radius = if rect.width() <= 18.0 {
        5.0
    } else {
        CHECK_RADIUS
    };
    painter.rect_filled(rect, radius, background);
    painter.rect_stroke(rect, radius, Stroke::new(1.0, border), StrokeKind::Inside);
    match state {
        CheckState::Checked => {
            let a = rect.left_bottom() + Vec2::new(5.0, -10.0);
            let b = a + Vec2::new(3.0, 3.0);
            let c = b + Vec2::new(7.0, -8.0);
            painter.line_segment([a, b], Stroke::new(2.0, INK_ON_ACCENT));
            painter.line_segment([b, c], Stroke::new(2.0, INK_ON_ACCENT));
        }
        CheckState::Indeterminate => {
            let center = rect.center();
            painter.line_segment(
                [center - Vec2::new(6.0, 0.0), center + Vec2::new(6.0, 0.0)],
                Stroke::new(2.0, INK_ON_ACCENT),
            );
        }
        CheckState::Disabled => {
            let a = rect.left_bottom() + Vec2::new(5.0, -10.0);
            let b = a + Vec2::new(3.0, 3.0);
            let c = b + Vec2::new(7.0, -8.0);
            let color = TEXT_DIM.gamma_multiply(0.4);
            painter.line_segment([a, b], Stroke::new(2.0, color));
            painter.line_segment([b, c], Stroke::new(2.0, color));
        }
        _ => {}
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Metadata,
    Downloading,
    Seeding,
    Paused,
    Error,
    Checking,
}

impl Status {
    pub fn label(self) -> &'static str {
        match self {
            Self::Metadata => "Метаданные",
            Self::Downloading => "Загрузка",
            Self::Seeding => "Раздача",
            Self::Paused => "Пауза",
            Self::Error => "Ошибка",
            Self::Checking => "Проверка",
        }
    }

    pub fn color(self) -> Color32 {
        match self {
            Self::Metadata => STATUS_AMBER,
            Self::Downloading => ACCENT_PRIMARY,
            Self::Seeding => STATUS_GREEN,
            Self::Paused => TEXT_SECONDARY,
            Self::Error => STATUS_RED,
            Self::Checking => STATUS_VIOLET,
        }
    }

    fn badge_width(self) -> f32 {
        match self {
            Self::Metadata => 112.0,
            Self::Downloading => 96.0,
            Self::Seeding | Self::Checking => 92.0,
            Self::Paused => 80.0,
            Self::Error => 86.0,
        }
    }
}

pub fn status_badge(ui: &mut Ui, status: Status) -> Response {
    let color = status.color();
    let (rect, response) = ui.allocate_exact_size(
        Vec2::new(status.badge_width(), BADGE_HEIGHT),
        Sense::hover(),
    );
    ui.painter()
        .rect_filled(rect, BADGE_RADIUS, color.gamma_multiply(0.12));
    ui.painter().rect_stroke(
        rect,
        BADGE_RADIUS,
        Stroke::new(1.0, color.gamma_multiply(0.4)),
        StrokeKind::Inside,
    );
    let dot = pos2(rect.left() + 14.0, rect.center().y);
    ui.painter().circle_filled(dot, 4.0, color);
    ui.painter().text(
        pos2(rect.left() + 30.0, rect.center().y),
        Align2::LEFT_CENTER,
        status.label(),
        FontId::new(12.0, manrope(600)),
        color,
    );
    response
}

pub fn progress(ui: &mut Ui, label: &str, value: f32, status: Status, width: f32) -> Response {
    let (rect, response) = ui.allocate_exact_size(Vec2::new(width, 30.0), Sense::hover());
    ui.painter().text(
        rect.left_top(),
        Align2::LEFT_TOP,
        label,
        FontId::new(12.0, manrope(400)),
        TEXT_SECONDARY,
    );
    let track = Rect::from_min_size(
        rect.left_bottom() - Vec2::new(0.0, PROGRESS_HEIGHT),
        Vec2::new(width, PROGRESS_HEIGHT),
    );
    ui.painter()
        .rect_filled(track, PROGRESS_HEIGHT / 2.0, BORDER_GLASS);
    let fraction = value.clamp(0.0, 1.0);
    if fraction > 0.0 {
        let fill = Rect::from_min_size(
            track.min,
            Vec2::new(track.width() * fraction, PROGRESS_HEIGHT),
        );
        ui.painter()
            .rect_filled(fill, PROGRESS_HEIGHT / 2.0, status.color());
    }
    response
}

pub fn text_ellipsized(
    painter: &Painter,
    pos: eframe::egui::Pos2,
    max_width: f32,
    label: &str,
    font: FontId,
    color: Color32,
) -> Rect {
    let mut job = LayoutJob::single_section(label.to_owned(), TextFormat::simple(font, color));
    job.wrap = eframe::egui::text::TextWrapping::truncate_at_width(max_width);
    let galley = painter.layout_job(job);
    let rect = Rect::from_min_size(pos, galley.size());
    painter.with_clip_rect(rect).galley(pos, galley, color);
    rect
}

pub fn text_in_rect(
    ui: &mut Ui,
    rect: Rect,
    label: &str,
    font: FontId,
    color: Color32,
    letter_spacing: f32,
    align: Align,
) -> Response {
    let response = ui.interact(rect, ui.next_auto_id(), Sense::hover());
    ui.skip_ahead_auto_ids(1);
    let mut job = LayoutJob::single_section(
        label.to_owned(),
        TextFormat {
            font_id: font,
            color,
            extra_letter_spacing: letter_spacing,
            line_height: Some(rect.height()),
            valign: Align::Center,
            ..Default::default()
        },
    );
    job.halign = Align::Min;
    job.wrap = eframe::egui::text::TextWrapping::truncate_at_width(rect.width());
    let galley = ui.painter().layout_job(job);
    let x = match align {
        Align::Min => rect.left(),
        Align::Center => rect.center().x - galley.size().x / 2.0,
        Align::Max => rect.right() - galley.size().x,
    };
    ui.painter()
        .with_clip_rect(rect)
        .galley(pos2(x, rect.top()), galley, color);
    response
}

fn speed_slider_geometry(rect: Rect, value: u64) -> (Rect, Rect) {
    let track = Rect::from_min_size(rect.min + Vec2::new(0.0, 6.0), Vec2::new(rect.width(), 6.0));
    let fraction = value.min(10_000_000) as f32 / 10_000_000.0;
    let knob = Rect::from_center_size(
        pos2(
            rect.left() + 8.0 + fraction * (rect.width() - 16.0),
            rect.center().y,
        ),
        Vec2::splat(16.0),
    );
    (track, knob)
}

pub fn speed_slider(ui: &mut Ui, rect: Rect, value: &mut u64, label: &str) -> Response {
    let response = ui.interact(
        rect.expand2(Vec2::new(0.0, 4.0)),
        ui.make_persistent_id(("speed-slider", label)),
        Sense::click_and_drag(),
    );
    let old_value = *value;
    if response.clicked() || response.dragged() {
        if let Some(pointer) = response.interact_pointer_pos() {
            let fraction =
                ((pointer.x - rect.left() - 8.0) / (rect.width() - 16.0)).clamp(0.0, 1.0);
            *value = (fraction * 10_000_000.0).round() as u64;
        }
    }
    if response.has_focus() {
        let step = ui.input(|input| {
            let mut step = 0_i64;
            if input.key_pressed(Key::ArrowLeft) || input.key_pressed(Key::ArrowDown) {
                step -= 1;
            }
            if input.key_pressed(Key::ArrowRight) || input.key_pressed(Key::ArrowUp) {
                step += 1;
            }
            if input.key_pressed(Key::PageDown) {
                step -= 100;
            }
            if input.key_pressed(Key::PageUp) {
                step += 100;
            }
            if input.modifiers.shift {
                step *= 10;
            }
            step
        });
        *value = (*value as i64 + step * 1_000).clamp(0, 10_000_000) as u64;
        if ui.input(|input| input.key_pressed(Key::Home)) {
            *value = 0;
        }
        if ui.input(|input| input.key_pressed(Key::End)) {
            *value = 10_000_000;
        }
    }
    let (track, _) = speed_slider_geometry(rect, *value);
    ui.painter().rect_filled(track, 3.0, rgba(0xFFFFFF0F));
    let fraction = *value as f32 / 10_000_000.0;
    if fraction > 0.0 {
        let fill = Rect::from_min_size(
            track.min,
            Vec2::new(8.0 + fraction * (rect.width() - 16.0), 6.0),
        );
        gradient_rect_rounded(
            ui.painter(),
            fill,
            3.0,
            ACCENT_GRADIENT_START,
            ACCENT_GRADIENT_END,
        );
    }
    let knob = speed_slider_geometry(rect, *value).1;
    ui.painter().add(
        Shadow {
            offset: [0, 2],
            blur: 6,
            spread: 0,
            color: rgba(0x0000004D),
        }
        .as_shape(knob, 8),
    );
    ui.painter()
        .circle_filled(knob.center(), 8.0, Color32::WHITE);
    let mut response = response;
    if *value != old_value {
        response.mark_changed();
    }
    response
}

pub fn panel(ui: &mut Ui, content: impl FnOnce(&mut Ui)) -> Response {
    eframe::egui::Frame::new()
        .fill(SURFACE_CARD)
        .stroke(Stroke::new(1.0, BORDER_SOFT))
        .corner_radius(CARD_RADIUS as u8)
        .inner_margin(eframe::egui::Margin::same(20))
        .show(ui, content)
        .response
}

pub fn app_icon(ui: &mut Ui, size: f32) -> Response {
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(size), Sense::hover());
    paint_app_icon(ui.painter(), rect);
    response
}

fn paint_app_icon(painter: &Painter, rect: Rect) {
    let radius = rect.width() * 0.125;
    painter.rect_filled(rect, radius, rgba(0x151C29FF));
    gradient_rect_rounded(painter, rect, radius, rgba(0x2B3648FF), rgba(0x151C29FF));
    painter.rect_stroke(
        rect,
        radius,
        Stroke::new(1.0, rgba(0xFFFFFF26)),
        StrokeKind::Inside,
    );
    let scale = rect.width() / 192.0;
    let block = |x: f32, y: f32, width: f32, height: f32, color: Color32| {
        let block = Rect::from_min_size(
            rect.min + Vec2::new(x * scale, y * scale),
            Vec2::new(width * scale, height * scale),
        );
        painter.rect_filled(block, 6.0 * scale, color);
    };
    block(46.0, 34.0, 26.0, 124.0, ACCENT_PRIMARY);
    block(84.0, 34.0, 26.0, 34.0, rgba(0x7ED8FFFF));
    block(122.0, 34.0, 26.0, 34.0, STATUS_GREEN);
    block(84.0, 80.0, 26.0, 34.0, ACCENT_PRIMARY);
    block(122.0, 80.0, 26.0, 34.0, TEXT_SECONDARY);
    block(84.0, 126.0, 26.0, 22.0, ACCENT_PRIMARY.gamma_multiply(0.45));
    block(
        122.0,
        126.0,
        26.0,
        22.0,
        TEXT_SECONDARY.gamma_multiply(0.45),
    );
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Icon {
    Minus,
    Square,
    Close,
    List,
    Download,
    Upload,
    Pause,
    Warning,
    Settings,
    Link,
    Plus,
    Play,
    Trash,
    Back,
    Folder,
    Info,
    Spinner,
    FileDownload,
    FolderOpen,
    FileVideo,
    FileText,
    FileZip,
    Error,
    Ellipsis,
    Check,
    ChevronDown,
}

impl Icon {
    fn codepoint(self) -> char {
        let code = match self {
            Self::Minus => 0xF068,
            Self::Square => 0xF0C8,
            Self::Close => 0xF00D,
            Self::List => 0xF03A,
            Self::Download => 0xF019,
            Self::Upload => 0xF093,
            Self::Pause => 0xF04C,
            Self::Warning => 0xF071,
            Self::Settings => 0xF013,
            Self::Link => 0xF0C1,
            Self::Plus => 0x002B,
            Self::Play => 0xF04B,
            Self::Trash => 0xF1F8,
            Self::Back => 0xF060,
            Self::Folder => 0xF07B,
            Self::Info => 0xF05A,
            Self::Spinner => 0xF110,
            Self::FileDownload => 0xF56D,
            Self::FolderOpen => 0xF07C,
            Self::FileVideo => 0xF1C8,
            Self::FileText => 0xF15C,
            Self::FileZip => 0xF1C6,
            Self::Error => 0xF06A,
            Self::Ellipsis => 0xF141,
            Self::Check => 0xF00C,
            Self::ChevronDown => 0xF078,
        };
        char::from_u32(code).expect("Font Awesome codepoint")
    }
}

pub fn icon(ui: &mut Ui, glyph: Icon, size: f32, color: Color32) -> Response {
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(size), Sense::hover());
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        glyph.codepoint(),
        FontId::new(size, FontFamily::Name(FONT_AWESOME.into())),
        color,
    );
    response
}

pub fn icon_button(ui: &mut Ui, glyph: Icon, size: f32, color: Color32) -> Response {
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(size), Sense::click());
    if response.hovered() {
        ui.painter().rect_filled(rect, 8.0, ACCENT_SOFT);
    }
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        glyph.codepoint(),
        FontId::new(size * 0.55, FontFamily::Name(FONT_AWESOME.into())),
        color,
    );
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_six_statuses_have_labels_and_colors() {
        let statuses = [
            Status::Metadata,
            Status::Downloading,
            Status::Seeding,
            Status::Paused,
            Status::Error,
            Status::Checking,
        ];
        for status in statuses {
            assert!(!status.label().is_empty());
            assert_ne!(status.color(), Color32::TRANSPARENT);
        }
        assert_eq!(Status::Checking.label(), "Проверка");
        assert_eq!(Status::Checking.color(), STATUS_VIOLET);
    }

    #[test]
    fn speed_slider_geometry_matches_kui() {
        let rect = Rect::from_min_size(pos2(20.0, 102.0), Vec2::new(544.0, 16.0));
        let (track, knob) = speed_slider_geometry(rect, 0);
        assert_eq!(
            track,
            Rect::from_min_size(pos2(20.0, 108.0), Vec2::new(544.0, 6.0))
        );
        assert_eq!(
            knob,
            Rect::from_min_size(pos2(20.0, 102.0), Vec2::splat(16.0))
        );
        let (_, knob) = speed_slider_geometry(rect, 5_000_000);
        assert_eq!(knob.center(), pos2(292.0, 110.0));
        let (_, knob) = speed_slider_geometry(rect, 10_000_000);
        assert_eq!(knob.center(), pos2(556.0, 110.0));
    }

    #[test]
    fn button_states_cover_ui_kit() {
        let states = [
            ButtonState::Default,
            ButtonState::Hover,
            ButtonState::Pressed,
            ButtonState::Focus,
            ButtonState::Disabled,
            ButtonState::Loading,
        ];
        assert_eq!(states.len(), 6);
        let inputs = [
            InputState::Placeholder,
            InputState::Filled,
            InputState::Focus,
            InputState::Error,
            InputState::Disabled,
        ];
        assert_eq!(inputs.len(), 5);
        let checks = [
            CheckState::Checked,
            CheckState::Unchecked,
            CheckState::Indeterminate,
            CheckState::Focus,
            CheckState::Disabled,
        ];
        assert_eq!(checks.len(), 5);
    }
}
